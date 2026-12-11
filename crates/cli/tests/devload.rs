//! `p0und devload`: argument parsing and the load loop against a fake
//! command runner and a fake clock (no real cargo, git or node runs here).

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, SystemTime};

use p0und_cli::devload::{
    devload, file_search, sweep_stale_dirs, Clock, CommandRunner, DevloadPlan, RunOpts,
    SearchLimits, Step, StepOutcome,
};
use p0und_cli::{parse_args, CliError, Command};

fn args(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        static N: AtomicU32 = AtomicU32::new(0);
        let p = std::env::temp_dir().join(format!(
            "p0und-devload-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }
    fn path(&self) -> &Path {
        &self.0
    }
    fn repo(&self) -> PathBuf {
        let r = self.0.join("repo");
        std::fs::create_dir_all(r.join(".git")).unwrap();
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::write(r.join("src").join("main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(r.join("README.md"), "hello\n").unwrap();
        r
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// ------------------------------------------------------------- parsing

#[test]
fn minutes_is_required_and_parsed() {
    assert_eq!(
        parse_args(&args(&["devload", "--minutes", "12"])).unwrap(),
        Command::DevLoad {
            minutes: 12,
            repo: None
        }
    );
    for m in ["1", "60"] {
        assert!(
            parse_args(&args(&["devload", "--minutes", m])).is_ok(),
            "{m}"
        );
    }
}

#[test]
fn bad_minutes_are_usage_errors() {
    for a in [
        vec!["devload"],
        vec!["devload", "--minutes"],
        vec!["devload", "--minutes", "0"],
        vec!["devload", "--minutes", "61"],
        vec!["devload", "--minutes", "-3"],
        vec!["devload", "--minutes", "ten"],
        vec!["devload", "--minutes", "5", "--minutes", "6"],
        vec!["devload", "--minutes", "5", "--fast"],
        vec!["devload", "5"],
    ] {
        let e = parse_args(&args(&a)).unwrap_err();
        assert!(matches!(e, CliError::Usage(_)), "{a:?}: {e:?}");
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("devload"), "{a:?}: {e}");
    }
}

#[test]
fn repo_must_be_an_existing_git_directory() {
    let d = TempDir::new();
    let repo = d.repo();
    let cmd = parse_args(&args(&[
        "devload",
        "--repo",
        repo.to_str().unwrap(),
        "--minutes",
        "3",
    ]))
    .unwrap();
    assert_eq!(
        cmd,
        Command::DevLoad {
            minutes: 3,
            repo: Some(repo.clone())
        }
    );

    let plain = d.path().join("plain");
    std::fs::create_dir_all(&plain).unwrap();
    let file = d.path().join("file.txt");
    std::fs::write(&file, "x").unwrap();
    for bad in [
        plain.to_str().unwrap().to_string(),
        file.to_str().unwrap().to_string(),
        d.path().join("missing").to_str().unwrap().to_string(),
    ] {
        let e = parse_args(&args(&["devload", "--minutes", "3", "--repo", &bad])).unwrap_err();
        assert!(matches!(e, CliError::Usage(_)), "{bad}: {e:?}");
        assert!(e.to_string().contains(".git"), "{bad}: {e}");
    }
    let e = parse_args(&args(&["devload", "--minutes", "3", "--repo"])).unwrap_err();
    assert!(matches!(e, CliError::Usage(_)));
}

#[test]
fn usage_mentions_devload() {
    assert!(p0und_cli::usage().contains("p0und devload --minutes N [--repo PATH]"));
}

// ------------------------------------------------------------- the loop

/// Time moves only when the fake says so: each run advances the clock by
/// the program's cost, and every `now()` by `tick` (so even a loop with no
/// tools ends).
struct FakeClock {
    now: Cell<Duration>,
    tick: Duration,
}

impl Clock for FakeClock {
    fn now(&self) -> Duration {
        let t = self.now.get();
        self.now.set(t + self.tick);
        t
    }
}

#[derive(Debug, Clone)]
struct Call {
    at: Duration,
    program: String,
    args: Vec<String>,
    dir: PathBuf,
    env: Vec<(String, String)>,
    fixture_present: bool,
    timeout: Duration,
    log: Option<PathBuf>,
}

struct FakeRunner<'c> {
    clock: &'c FakeClock,
    missing: HashSet<&'static str>,
    failing: HashSet<&'static str>,
    /// Programs that never finish on their own.
    hanging: HashSet<&'static str>,
    /// Set this flag during the n-th run (1-based), which then reports
    /// itself interrupted, as a Ctrl+C would.
    interrupt_at: Option<(usize, &'c AtomicBool)>,
    calls: RefCell<Vec<Call>>,
}

impl<'c> FakeRunner<'c> {
    fn new(clock: &'c FakeClock) -> FakeRunner<'c> {
        FakeRunner {
            clock,
            missing: HashSet::new(),
            failing: HashSet::new(),
            hanging: HashSet::new(),
            interrupt_at: None,
            calls: RefCell::new(Vec::new()),
        }
    }
    fn cost(program: &str) -> Duration {
        match program {
            "cargo" => Duration::from_secs(10),
            "node" => Duration::from_secs(5),
            "git" => Duration::from_secs(1),
            _ => Duration::ZERO,
        }
    }
    fn calls_of(&self, program: &str) -> Vec<Call> {
        self.calls
            .borrow()
            .iter()
            .filter(|c| c.program == program)
            .cloned()
            .collect()
    }
}

impl CommandRunner for FakeRunner<'_> {
    fn available(&self, program: &str) -> bool {
        !self.missing.contains(program)
    }

    fn run(
        &self,
        program: &str,
        args: &[String],
        dir: &Path,
        env: &[(String, String)],
        opts: &RunOpts<'_>,
    ) -> io::Result<StepOutcome> {
        assert!(!self.missing.contains(program), "ran missing {program}");
        assert!(
            opts.timeout > Duration::ZERO,
            "a step never runs without time"
        );
        self.calls.borrow_mut().push(Call {
            at: self.clock.now.get(),
            program: program.to_string(),
            args: args.to_vec(),
            dir: dir.to_path_buf(),
            env: env.to_vec(),
            fixture_present: dir.join("Cargo.toml").is_file(),
            timeout: opts.timeout,
            log: opts.log.map(Path::to_path_buf),
        });
        if let Some(log) = opts.log {
            let lines: String = (1..=15).map(|i| format!("{program} line {i}\n")).collect();
            std::fs::write(log, lines).unwrap();
        }
        if let Some((n, flag)) = self.interrupt_at {
            if self.calls.borrow().len() == n {
                flag.store(true, Ordering::SeqCst);
                self.clock
                    .now
                    .set(self.clock.now.get() + Duration::from_secs(1));
                assert!(opts.stop.load(Ordering::SeqCst), "the runner sees the flag");
                return Ok(StepOutcome::Interrupted);
            }
        }
        let cost = if self.hanging.contains(program) {
            Duration::from_secs(10 * 3600)
        } else {
            Self::cost(program)
        };
        if cost > opts.timeout {
            self.clock.now.set(self.clock.now.get() + opts.timeout);
            return Ok(StepOutcome::TimedOut);
        }
        self.clock.now.set(self.clock.now.get() + cost);
        if self.failing.contains(program) {
            return Ok(StepOutcome::Failed);
        }
        Ok(StepOutcome::Succeeded)
    }
}

fn clock() -> FakeClock {
    FakeClock {
        now: Cell::new(Duration::ZERO),
        tick: Duration::from_millis(1),
    }
}

/// Never set: plans that are not interrupted.
static NO_STOP: AtomicBool = AtomicBool::new(false);

fn plan<'a>(root: &'a Path, repo: Option<&'a Path>) -> DevloadPlan<'a> {
    DevloadPlan {
        minutes: 1,
        repo,
        temp_root: root,
        stop: &NO_STOP,
    }
}

fn leftovers(root: &Path) -> Vec<String> {
    std::fs::read_dir(root)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("p0und-devload-"))
        .collect()
}

#[test]
fn iterations_are_counted_until_the_deadline() {
    let d = TempDir::new();
    let repo = d.repo();
    let c = clock();
    let r = FakeRunner::new(&c);
    let mut out = Vec::new();
    let s = devload(&plan(d.path(), Some(&repo)), &r, &c, &mut out).unwrap();
    // 10 s cargo + 1 s git + 5 s node (+ a few fake ms) per iteration: they
    // start at about 0, 16, 32 and 48 s; the fifth would start after 60 s.
    assert_eq!(s.iterations, 4, "{s:?}");
    assert!(s.mean >= Duration::from_secs(16) && s.mean < Duration::from_secs(17));
    assert!(s.min <= s.mean && s.mean <= s.max);
    for program in ["cargo", "git", "node"] {
        assert_eq!(r.calls_of(program).len(), 4, "{program}");
    }
    // No iteration starts at or after the deadline.
    for call in r.calls_of("cargo") {
        assert!(call.at < Duration::from_secs(60), "{call:?}");
    }
    assert!(s.failures.iter().all(|(_, n)| *n == 0), "{s:?}");
    let text = String::from_utf8(out).unwrap();
    println!("{text}");
    assert!(text.contains("iterations completed: 4"), "{text}");
    assert!(text.contains("mean"), "{text}");
    assert!(text.contains("min") && text.contains("max"), "{text}");
}

#[test]
fn the_deadline_is_wall_clock_minutes() {
    let d = TempDir::new();
    let c = clock();
    let r = FakeRunner::new(&c);
    let p = DevloadPlan {
        minutes: 3,
        repo: None,
        temp_root: d.path(),
        stop: &NO_STOP,
    };
    let s = devload(&p, &r, &c, &mut Vec::new()).unwrap();
    // 15 s per iteration without git: starts at 0, 15, ..., 165 s.
    assert_eq!(s.iterations, 12, "{s:?}");
    let last = r.calls_of("cargo").last().unwrap().at;
    assert!(last < Duration::from_secs(180), "{last:?}");
}

#[test]
fn steps_run_as_children_in_the_right_places() {
    let d = TempDir::new();
    let repo = d.repo();
    let c = clock();
    let r = FakeRunner::new(&c);
    devload(&plan(d.path(), Some(&repo)), &r, &c, &mut Vec::new()).unwrap();

    let cargo = &r.calls_of("cargo")[0];
    assert_eq!(cargo.args, vec!["build", "--offline", "--quiet"]);
    assert!(
        cargo.fixture_present,
        "the fixture crate exists while cargo runs"
    );
    let target = cargo
        .env
        .iter()
        .find(|(k, _)| k == "CARGO_TARGET_DIR")
        .map(|(_, v)| PathBuf::from(v))
        .expect("CARGO_TARGET_DIR set");
    assert!(
        target.starts_with(&cargo.dir),
        "{target:?} inside {:?}",
        cargo.dir
    );
    let no_incremental = ("CARGO_INCREMENTAL".to_string(), "0".to_string());
    assert!(cargo.env.contains(&no_incremental), "{:?}", cargo.env);
    assert!(cargo.dir.starts_with(d.path()));

    let git = &r.calls_of("git")[0];
    assert_eq!(git.args, vec!["status", "--porcelain"]);
    assert_eq!(git.dir, repo);

    let node = &r.calls_of("node")[0];
    assert_eq!(node.args.len(), 1);
    assert!(Path::new(&node.args[0]).starts_with(d.path()), "{node:?}");
}

#[test]
fn a_failing_step_does_not_abort_the_loop() {
    let d = TempDir::new();
    let repo = d.repo();
    let c = clock();
    let mut r = FakeRunner::new(&c);
    r.failing.insert("cargo");
    r.failing.insert("git");
    let mut out = Vec::new();
    let s = devload(&plan(d.path(), Some(&repo)), &r, &c, &mut out).unwrap();
    assert_eq!(s.iterations, 4);
    assert_eq!(r.calls_of("node").len(), 4, "later steps still run");
    let failures: Vec<(Step, u32)> = s.failures.clone();
    assert!(failures.contains(&(Step::CargoBuild, 4)), "{failures:?}");
    assert!(failures.contains(&(Step::GitStatus, 4)), "{failures:?}");
    assert!(failures.contains(&(Step::NodeHash, 0)), "{failures:?}");
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("cargo build: 4 failed"), "{text}");
}

#[test]
fn missing_tools_are_skipped_and_noted() {
    let d = TempDir::new();
    let repo = d.repo();
    // Nothing advances the clock but `now()` itself here.
    let c = FakeClock {
        tick: Duration::from_secs(1),
        ..clock()
    };
    let mut r = FakeRunner::new(&c);
    r.missing.extend(["cargo", "git", "node"]);
    let mut out = Vec::new();
    let s = devload(&plan(d.path(), Some(&repo)), &r, &c, &mut out).unwrap();
    assert!(r.calls.borrow().is_empty());
    // Two clock reads per iteration, 1 s each: 30 iterations in 60 s.
    assert_eq!(s.iterations, 30, "the file search still runs: {s:?}");
    assert_eq!(s.failures, vec![(Step::FileSearch, 0)]);
    let text = String::from_utf8(out).unwrap();
    for tool in ["cargo", "git", "node"] {
        assert!(
            s.notes
                .iter()
                .any(|n| n.contains(tool) && n.contains("skipped")),
            "{tool}: {:?}",
            s.notes
        );
        assert!(text.contains(&format!("{tool} not found")), "{text}");
    }
}

#[test]
fn git_is_not_run_without_a_repo() {
    let d = TempDir::new();
    let c = clock();
    let r = FakeRunner::new(&c);
    let s = devload(&plan(d.path(), None), &r, &c, &mut Vec::new()).unwrap();
    assert!(r.calls_of("git").is_empty());
    assert!(!s.failures.iter().any(|(st, _)| *st == Step::GitStatus));
}

#[test]
fn the_temp_dir_is_removed_afterwards() {
    let d = TempDir::new();
    let c = clock();
    let r = FakeRunner::new(&c);
    devload(&plan(d.path(), None), &r, &c, &mut Vec::new()).unwrap();
    let dir = r.calls_of("cargo")[0].dir.clone();
    assert!(!dir.exists(), "{dir:?} left behind");
    assert!(leftovers(d.path()).is_empty(), "{:?}", leftovers(d.path()));
}

#[test]
fn file_search_covers_the_repo() {
    let d = TempDir::new();
    let repo = d.repo();
    let c = clock();
    let r = FakeRunner::new(&c);
    let s = devload(&plan(d.path(), Some(&repo)), &r, &c, &mut Vec::new()).unwrap();
    // The fixture (Cargo.toml, lib.rs, hash.js) plus the repo's two files
    // (.git is skipped), per iteration.
    assert!(s.files_searched >= 5 * s.iterations as u64, "{s:?}");
}

// ------------------------------------------------- timeouts (Fix round 1)

#[test]
fn a_step_that_never_finishes_is_cut_at_its_timeout() {
    let d = TempDir::new();
    let c = clock();
    let mut r = FakeRunner::new(&c);
    r.hanging.insert("cargo");
    let p = DevloadPlan {
        minutes: 5,
        repo: None,
        temp_root: d.path(),
        stop: &NO_STOP,
    };
    let mut out = Vec::new();
    let s = devload(&p, &r, &c, &mut out).unwrap();
    let cargo = r.calls_of("cargo");
    // Per step at most 120 s, and never past deadline + 30 s.
    assert_eq!(cargo[0].timeout, Duration::from_secs(120));
    assert!(cargo[1].at >= Duration::from_secs(120), "{:?}", cargo[1]);
    // (The fake clock ticks 1 ms per read, so allow a few ticks of slack.)
    let slack = Duration::from_millis(10);
    for call in &cargo {
        let limit = (Duration::from_secs(330) - call.at.min(Duration::from_secs(330)))
            .min(Duration::from_secs(120));
        assert!(call.timeout <= limit + slack, "{call:?}");
        assert!(
            call.at + call.timeout <= Duration::from_secs(330) + slack,
            "{call:?}"
        );
    }
    assert!(
        s.timeouts.contains(&(Step::CargoBuild, cargo.len() as u32)),
        "{s:?}"
    );
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("timed out"), "{text}");
    // The cargo log tail is shown once, with the last 10 lines.
    assert_eq!(text.matches("last cargo output").count(), 1, "{text}");
    assert!(
        text.contains("cargo line 15") && text.contains("cargo line 6"),
        "{text}"
    );
    assert!(!text.contains("cargo line 5\n"), "{text}");
    assert!(cargo[0].log.is_some());
}

#[test]
fn the_overshoot_past_the_deadline_is_bounded() {
    let d = TempDir::new();
    let c = clock();
    let mut r = FakeRunner::new(&c);
    r.hanging.extend(["cargo", "node"]);
    devload(&plan(d.path(), None), &r, &c, &mut Vec::new()).unwrap();
    let end = c.now.get();
    // 1 minute plus the 30 s grace (plus fake clock ticks): well within the
    // promised "minutes + 1 minute".
    assert!(end <= Duration::from_secs(91), "{end:?}");
    // No step was started without time left.
    for call in r.calls.borrow().iter() {
        assert!(call.at < Duration::from_secs(90), "{call:?}");
    }
}

#[test]
fn a_failing_cargo_build_shows_its_log_tail_once() {
    let d = TempDir::new();
    let c = clock();
    let mut r = FakeRunner::new(&c);
    r.failing.insert("cargo");
    let mut out = Vec::new();
    devload(&plan(d.path(), None), &r, &c, &mut out).unwrap();
    let text = String::from_utf8(out).unwrap();
    assert_eq!(text.matches("last cargo output").count(), 1, "{text}");
    assert_eq!(text.matches("cargo line 15").count(), 1, "{text}");
}

// ---------------------------------------------- interruption (Fix round 1)

#[test]
fn ctrl_c_stops_the_running_step_cleans_up_and_reports_partial_results() {
    let d = TempDir::new();
    let c = clock();
    let flag = AtomicBool::new(false);
    let mut r = FakeRunner::new(&c);
    // cargo, node, cargo, node, cargo(interrupted): 2 full iterations.
    r.interrupt_at = Some((5, &flag));
    let p = DevloadPlan {
        minutes: 10,
        repo: None,
        temp_root: d.path(),
        stop: &flag,
    };
    let mut out = Vec::new();
    let s = devload(&p, &r, &c, &mut out).unwrap();
    assert!(s.interrupted);
    assert_eq!(s.iterations, 2, "only completed iterations count: {s:?}");
    assert_eq!(r.calls.borrow().len(), 5, "nothing runs after the flag");
    assert!(leftovers(d.path()).is_empty(), "{:?}", leftovers(d.path()));
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("interrupted"), "{text}");
    assert!(text.contains("iterations completed: 2"), "{text}");
}

#[test]
fn a_flag_set_before_the_start_runs_nothing() {
    let d = TempDir::new();
    let c = clock();
    let flag = AtomicBool::new(true);
    let r = FakeRunner::new(&c);
    let p = DevloadPlan {
        minutes: 1,
        repo: None,
        temp_root: d.path(),
        stop: &flag,
    };
    let s = devload(&p, &r, &c, &mut Vec::new()).unwrap();
    assert!(s.interrupted);
    assert_eq!(s.iterations, 0);
    assert!(r.calls.borrow().is_empty());
    assert!(leftovers(d.path()).is_empty());
}

// ------------------------------------------- stale temp dirs (Fix round 1)

#[test]
fn stale_dirs_of_dead_runs_are_swept_and_nothing_else() {
    let d = TempDir::new();
    let own = std::process::id();
    let names = [
        format!("p0und-devload-{own}-123"),     // live pid: kept
        "p0und-devload-999999-456".to_string(), // dead pid: removed
        "p0und-devload-888888-1".to_string(),   // dead pid: removed
        "p0und-devload-777777".to_string(),     // no suffix: kept
        "p0und-devload-abc-123".to_string(),    // not a pid: kept
        "p0und-devload-777777-12x".to_string(), // bad suffix: kept
        "xp0und-devload-777777-1".to_string(),  // prefix: kept
        "other".to_string(),                    // kept
    ];
    for n in &names {
        std::fs::create_dir_all(d.path().join(n).join("src")).unwrap();
    }
    std::fs::write(d.path().join("p0und-devload-666666-1"), "a file").unwrap();
    let alive = |pid: u32| pid == own;

    // Too young (now): nothing is removed.
    assert!(sweep_stale_dirs(d.path(), SystemTime::now(), &alive).is_empty());
    // Eleven minutes later: only the dead-pid directories.
    let later = SystemTime::now() + Duration::from_secs(11 * 60);
    let mut removed: Vec<String> = sweep_stale_dirs(d.path(), later, &alive)
        .into_iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    removed.sort();
    assert_eq!(
        removed,
        vec!["p0und-devload-888888-1", "p0und-devload-999999-456"]
    );
    for n in &names[..1] {
        assert!(d.path().join(n).exists(), "{n}");
    }
    for n in &names[3..] {
        assert!(d.path().join(n).exists(), "{n}");
    }
    assert!(
        d.path().join("p0und-devload-666666-1").is_file(),
        "files are left"
    );
}

// ------------------------------------------------- byte budget (minor c)

#[test]
fn file_search_stops_at_the_byte_budget() {
    let d = TempDir::new();
    for i in 0..5 {
        std::fs::write(d.path().join(format!("f{i}.rs")), [b'x'; 100]).unwrap();
    }
    let limits = SearchLimits {
        max_files: 1000,
        max_file_bytes: 1 << 20,
        max_total_bytes: 250,
    };
    let s = file_search(&[d.path()], &limits, &NO_STOP).unwrap();
    assert!(s.bytes <= 250, "{s:?}");
    assert_eq!(s.bytes, 200, "{s:?}");
    let all = SearchLimits {
        max_total_bytes: 10_000,
        ..limits
    };
    assert_eq!(file_search(&[d.path()], &all, &NO_STOP).unwrap().bytes, 500);
    // A set stop flag ends the search at once.
    let stop = AtomicBool::new(true);
    assert_eq!(file_search(&[d.path()], &all, &stop).unwrap().files, 0);
}
