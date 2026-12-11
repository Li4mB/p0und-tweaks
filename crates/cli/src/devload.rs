//! `p0und devload --minutes N [--repo PATH]`: a fixed, repeatable dev-like
//! load for the dev-mode run sheet (`docs/run-sheets/dev-load-abc.md`).
//!
//! One iteration is:
//!
//! 1. `cargo build --offline --quiet` of a generated fixture crate (a few
//!    hundred functions; the source changes every iteration so it really
//!    recompiles) in a temp directory, with `CARGO_TARGET_DIR` inside it
//!    and `CARGO_INCREMENTAL=0`; its output goes to a log in the temp dir;
//! 2. a recursive file search (std only, in this process) over the temp
//!    directory and, if given, the repo (skipping `.git`, `target` and
//!    `node_modules`; capped in files, bytes per file and total bytes);
//! 3. `git status --porcelain` in `--repo`, if given;
//! 4. a Node script hashing a few MB repeatedly, if `node` is found.
//!
//! The external steps run as CHILD processes of this process, so when
//! devload is started from a VS Code integrated terminal they sit in the VS
//! Code process tree that dev mode confines. devload sets no priorities of
//! its own. A missing tool is skipped with a note; a failing step is counted
//! and the loop carries on. New iterations start until N minutes of wall
//! clock have passed.
//!
//! Every external step has a timeout: the time left until the deadline plus
//! a 30 s grace, at most 120 s. A step that runs over is killed (our own
//! child, through the std API) and counted as failed ("timed out"), so the
//! whole run ends within N minutes plus the grace (a step with no time left
//! is not started). When cargo fails or times out, the last 10 lines of its
//! log are printed once in the summary.
//!
//! Ctrl+C (or Ctrl+Break, or closing the console) sets a flag that is
//! checked between steps and while a step runs: the running child is
//! killed, the temp directory removed, the partial summary printed, and the
//! command exits 1 ("interrupted"). At start, temp directories of earlier
//! runs that died without cleaning up (`p0und-devload-<pid>-<n>`, the pid no
//! longer running, older than 10 minutes) are removed.
//!
//! At the end it prints the iterations completed, the mean, min and max
//! iteration time and the failures per step. The orchestration ([`devload`])
//! takes a [`CommandRunner`] and a [`Clock`] so tests run it with fakes.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use crate::command::CliError;

/// Minutes accepted by `devload --minutes`.
pub const DEVLOAD_MINUTES: std::ops::RangeInclusive<u32> = 1..=60;

/// Functions in the generated fixture crate.
const FIXTURE_FUNCTIONS: usize = 400;

/// Time a step may still take after the deadline.
pub const STEP_GRACE: Duration = Duration::from_secs(30);

/// Longest any single step may run.
pub const MAX_STEP: Duration = Duration::from_secs(120);

/// How often a running child is checked.
const POLL: Duration = Duration::from_millis(25);

/// Lines of the cargo log shown after a failed or timed-out build.
const LOG_TAIL_LINES: usize = 10;

/// Age after which a dead run's temp directory is swept.
pub const STALE_DIR_AGE: Duration = Duration::from_secs(10 * 60);

/// Prefix of devload's temp directories (`p0und-devload-<pid>-<n>`).
const WORK_DIR_PREFIX: &str = "p0und-devload-";

/// Limits of one file search.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchLimits {
    pub max_files: u64,
    pub max_file_bytes: u64,
    pub max_total_bytes: u64,
}

/// The limits devload uses: 50k files, 1 MB per file, 256 MB in total.
pub const SEARCH_LIMITS: SearchLimits = SearchLimits {
    max_files: 50_000,
    max_file_bytes: 1 << 20,
    max_total_bytes: 256 << 20,
};

/// What a file search visited.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SearchStats {
    pub files: u64,
    pub bytes: u64,
}

/// How one external step ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepOutcome {
    Succeeded,
    Failed,
    /// Ran past its timeout and was killed.
    TimedOut,
    /// The stop flag was set (Ctrl+C); the child was killed.
    Interrupted,
}

/// How to run one external step.
#[derive(Debug)]
pub struct RunOpts<'a> {
    /// Kill the child after this long.
    pub timeout: Duration,
    /// Send stdout and stderr here (else discarded).
    pub log: Option<&'a Path>,
    /// Kill the child as soon as this is set.
    pub stop: &'a AtomicBool,
}

/// Runs external programs (fake in tests).
pub trait CommandRunner {
    /// True if `program` can be started (found on PATH).
    fn available(&self, program: &str) -> bool;
    /// Run `program args...` in `dir` with extra environment `env`, as a
    /// child process, until it exits, `opts.timeout` passes or `opts.stop`
    /// is set (both kill it).
    fn run(
        &self,
        program: &str,
        args: &[String],
        dir: &Path,
        env: &[(String, String)],
        opts: &RunOpts<'_>,
    ) -> io::Result<StepOutcome>;
}

/// Monotonic time since some fixed origin (fake in tests).
pub trait Clock {
    fn now(&self) -> Duration;
}

/// The real runner: `std::process::Command`, spawned and polled.
#[derive(Debug, Default)]
pub struct RealRunner;

/// Kill and reap our own child (std API); errors are ignored, it may have
/// exited already.
fn kill_child(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// Wait for `child`, polling every 25 ms, killing it on timeout or stop.
fn wait_polled(mut child: Child, timeout: Duration, stop: &AtomicBool) -> io::Result<StepOutcome> {
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return Ok(if status.success() {
                    StepOutcome::Succeeded
                } else {
                    StepOutcome::Failed
                })
            }
            Ok(None) => {}
            Err(e) => {
                kill_child(&mut child);
                return Err(e);
            }
        }
        if stop.load(Ordering::SeqCst) {
            kill_child(&mut child);
            return Ok(StepOutcome::Interrupted);
        }
        if start.elapsed() >= timeout {
            kill_child(&mut child);
            return Ok(StepOutcome::TimedOut);
        }
        std::thread::sleep(POLL);
    }
}

/// Never set: for the availability probes.
static NEVER: AtomicBool = AtomicBool::new(false);

impl CommandRunner for RealRunner {
    fn available(&self, program: &str) -> bool {
        Command::new(program)
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .and_then(|c| wait_polled(c, STEP_GRACE, &NEVER))
            .is_ok_and(|o| o == StepOutcome::Succeeded)
    }

    fn run(
        &self,
        program: &str,
        args: &[String],
        dir: &Path,
        env: &[(String, String)],
        opts: &RunOpts<'_>,
    ) -> io::Result<StepOutcome> {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .current_dir(dir)
            .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .stdin(Stdio::null());
        match opts.log {
            Some(path) => {
                let file = std::fs::File::create(path)?;
                cmd.stdout(file.try_clone()?).stderr(file);
            }
            None => {
                cmd.stdout(Stdio::null()).stderr(Stdio::null());
            }
        }
        wait_polled(cmd.spawn()?, opts.timeout, opts.stop)
    }
}

/// The real clock.
#[derive(Debug)]
pub struct RealClock(Instant);

impl Default for RealClock {
    fn default() -> Self {
        RealClock(Instant::now())
    }
}

impl Clock for RealClock {
    fn now(&self) -> Duration {
        self.0.elapsed()
    }
}

/// One step of an iteration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    CargoBuild,
    FileSearch,
    GitStatus,
    NodeHash,
}

impl Step {
    pub fn label(self) -> &'static str {
        match self {
            Step::CargoBuild => "cargo build",
            Step::FileSearch => "file search",
            Step::GitStatus => "git status",
            Step::NodeHash => "node hash",
        }
    }
}

/// What to run.
#[derive(Debug, Clone)]
pub struct DevloadPlan<'a> {
    pub minutes: u32,
    pub repo: Option<&'a Path>,
    /// Where the temp directory is created (the system temp dir in real
    /// runs).
    pub temp_root: &'a Path,
    /// Set by Ctrl+C: stop now, clean up, report what was done.
    pub stop: &'a AtomicBool,
}

/// What happened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DevloadSummary {
    /// Iterations that ran to the end (an interrupted one is not counted).
    pub iterations: u32,
    pub mean: Duration,
    pub min: Duration,
    pub max: Duration,
    /// Failures per step that ran (skipped steps are not listed); timeouts
    /// included.
    pub failures: Vec<(Step, u32)>,
    /// Of those failures, the timeouts, per step.
    pub timeouts: Vec<(Step, u32)>,
    /// Notes such as skipped tools.
    pub notes: Vec<String>,
    /// Files visited by the file search, all iterations together.
    pub files_searched: u64,
    /// Stopped by the stop flag (Ctrl+C).
    pub interrupted: bool,
    /// Last lines of the cargo log after its latest failure or timeout.
    pub cargo_log_tail: Option<Vec<String>>,
}

/// The temp directory; removed (with retries) when dropped.
struct WorkDir(PathBuf);

impl WorkDir {
    fn create(root: &Path) -> io::Result<WorkDir> {
        let nanos = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = root.join(format!("{WORK_DIR_PREFIX}{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(dir.join("src"))?;
        Ok(WorkDir(dir))
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        for _ in 0..20 {
            if std::fs::remove_dir_all(&self.0).is_ok() || !self.0.exists() {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// The pid in a devload temp directory name `p0und-devload-<pid>-<digits>`;
/// `None` for any other name.
fn work_dir_pid(name: &str) -> Option<u32> {
    let rest = name.strip_prefix(WORK_DIR_PREFIX)?;
    let (pid, n) = rest.split_once('-')?;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if !digits(pid) || !digits(n) {
        return None;
    }
    pid.parse().ok()
}

/// Remove devload temp directories under `root` left by runs that died
/// without cleaning up: the name matches `p0und-devload-<pid>-<digits>`
/// exactly, it is a directory, `is_alive(pid)` is false (and it is not our
/// own pid), and it was last modified at least [`STALE_DIR_AGE`] before
/// `now`. Returns the directories removed. Anything unreadable is left.
pub fn sweep_stale_dirs(
    root: &Path,
    now: SystemTime,
    is_alive: &dyn Fn(u32) -> bool,
) -> Vec<PathBuf> {
    let mut removed = Vec::new();
    let Ok(entries) = std::fs::read_dir(root) else {
        return removed;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = work_dir_pid(&name.to_string_lossy()) else {
            continue;
        };
        if pid == std::process::id() || is_alive(pid) {
            continue;
        }
        let Ok(ty) = entry.file_type() else {
            continue;
        };
        if !ty.is_dir() {
            continue;
        }
        let old_enough = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|m| now.duration_since(m).ok())
            .is_some_and(|age| age >= STALE_DIR_AGE);
        if old_enough && std::fs::remove_dir_all(entry.path()).is_ok() {
            removed.push(entry.path());
        }
    }
    removed
}

const FIXTURE_MANIFEST: &str = "[package]\n\
name = \"p0und_devload_fixture\"\n\
version = \"0.1.0\"\n\
edition = \"2021\"\n\
publish = false\n\
\n\
[lib]\n\
path = \"src/lib.rs\"\n\
\n\
[workspace]\n";

const NODE_SCRIPT: &str = "\
const crypto = require('crypto');
const buf = Buffer.alloc(4 * 1024 * 1024, 7);
let h = '';
for (let i = 0; i < 25; i++) {
  h = crypto.createHash('sha256').update(buf).update(h).digest('hex');
}
console.log(h);
";

/// Source of the fixture library for iteration `n` (different every
/// iteration, so cargo rebuilds it).
fn fixture_source(n: u32) -> String {
    let mut s = format!("//! Generated by p0und devload.\n\npub const ITERATION: u32 = {n};\n\n");
    for i in 0..FIXTURE_FUNCTIONS {
        s.push_str(&format!(
            "pub fn f{i}(x: u64) -> u64 {{\n\
             \x20   let mut acc = x.wrapping_add({i});\n\
             \x20   for k in 0..(x % 17) {{\n\
             \x20       acc = match (acc ^ k) % 4 {{\n\
             \x20           0 => acc.rotate_left(3) ^ k,\n\
             \x20           1 => acc.wrapping_mul(31).wrapping_add(k),\n\
             \x20           2 => acc / 3 + k * {i},\n\
             \x20           _ => acc.wrapping_sub(k).rotate_right(5),\n\
             \x20       }};\n\
             \x20   }}\n\
             \x20   let v: Vec<String> = (0..(acc % 5)).map(|q| format!(\"{{q}}-{{acc}}\")).collect();\n\
             \x20   acc.wrapping_add(v.len() as u64)\n\
             }}\n\n"
        ));
    }
    s
}

/// Recursive search of `roots` (std only): visit every file (skipping
/// `.git`, `target`, `node_modules`), read files up to
/// `limits.max_file_bytes` and count lines containing `fn `. Stops at
/// `limits.max_files` files, before `limits.max_total_bytes` would be
/// exceeded, or when `stop` is set. A root that cannot be read is an error;
/// unreadable entries below it are skipped.
pub fn file_search(
    roots: &[&Path],
    limits: &SearchLimits,
    stop: &AtomicBool,
) -> io::Result<SearchStats> {
    let mut stats = SearchStats::default();
    let mut hits = 0u64;
    for root in roots {
        std::fs::metadata(root)?;
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                if stop.load(Ordering::SeqCst) {
                    return Ok(stats);
                }
                let Ok(ty) = entry.file_type() else {
                    continue;
                };
                let name = entry.file_name();
                if ty.is_dir() {
                    if !matches!(
                        name.to_string_lossy().as_ref(),
                        ".git" | "target" | "node_modules"
                    ) {
                        stack.push(entry.path());
                    }
                    continue;
                }
                if !ty.is_file() {
                    continue;
                }
                if stats.files >= limits.max_files {
                    return Ok(stats);
                }
                stats.files += 1;
                let len = entry.metadata().map(|m| m.len()).unwrap_or(u64::MAX);
                if len > limits.max_file_bytes {
                    continue;
                }
                if stats.bytes + len > limits.max_total_bytes {
                    return Ok(stats);
                }
                if let Ok(bytes) = std::fs::read(entry.path()) {
                    stats.bytes += bytes.len() as u64;
                    hits += String::from_utf8_lossy(&bytes)
                        .lines()
                        .filter(|l| l.contains("fn "))
                        .count() as u64;
                }
            }
        }
    }
    let _ = hits; // the work is the point; the count is not reported
    Ok(stats)
}

fn secs(d: Duration) -> String {
    format!("{:.1} s", d.as_secs_f64())
}

/// The last `n` lines of the file at `path` (empty if unreadable).
fn tail_lines(path: &Path, n: usize) -> Vec<String> {
    let text = std::fs::read(path)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(n)..]
        .iter()
        .map(|l| l.to_string())
        .collect()
}

/// Per-step counters.
struct StepState {
    step: Step,
    failures: u32,
    timeouts: u32,
}

/// Run the load loop. See the module docs.
pub fn devload(
    plan: &DevloadPlan<'_>,
    runner: &dyn CommandRunner,
    clock: &dyn Clock,
    out: &mut dyn Write,
) -> Result<DevloadSummary, CliError> {
    if !DEVLOAD_MINUTES.contains(&plan.minutes) {
        return Err(CliError::Usage(format!(
            "devload --minutes must be from {} to {}",
            DEVLOAD_MINUTES.start(),
            DEVLOAD_MINUTES.end()
        )));
    }
    let fail = |what: &str, e: io::Error| CliError::Failed(format!("p0und devload: {what}: {e}"));
    let work = WorkDir::create(plan.temp_root).map_err(|e| fail("creating the temp dir", e))?;
    let dir = work.0.clone();
    std::fs::write(dir.join("Cargo.toml"), FIXTURE_MANIFEST)
        .map_err(|e| fail("writing the fixture", e))?;
    std::fs::write(dir.join("src").join("lib.rs"), fixture_source(0))
        .map_err(|e| fail("writing the fixture", e))?;
    let script = dir.join("hash.js");
    std::fs::write(&script, NODE_SCRIPT).map_err(|e| fail("writing the node script", e))?;
    let cargo_log = dir.join("cargo.log");

    let mut notes = Vec::new();
    let cargo = runner.available("cargo");
    if !cargo {
        notes.push("cargo not found on PATH: the build step is skipped".to_string());
    }
    let git = match plan.repo {
        Some(_) if runner.available("git") => true,
        Some(_) => {
            notes.push("git not found on PATH: the git status step is skipped".to_string());
            false
        }
        None => false,
    };
    let node = runner.available("node");
    if !node {
        notes.push("node not found on PATH: the hashing step is skipped".to_string());
    }

    let mut steps = Vec::new();
    for (on, step) in [
        (cargo, Step::CargoBuild),
        (true, Step::FileSearch),
        (git, Step::GitStatus),
        (node, Step::NodeHash),
    ] {
        if on {
            steps.push(StepState {
                step,
                failures: 0,
                timeouts: 0,
            });
        }
    }
    let _ = writeln!(
        out,
        "p0und devload: {} minute(s) in {}; steps: {} (Ctrl+C stops and cleans up)",
        plan.minutes,
        dir.display(),
        steps
            .iter()
            .map(|s| s.step.label())
            .collect::<Vec<_>>()
            .join(", ")
    );
    for n in &notes {
        let _ = writeln!(out, "note: {n}");
    }

    let target = dir.join("target").to_string_lossy().into_owned();
    // Incremental compilation would reuse almost everything after the first
    // build; off, every iteration recompiles the whole fixture.
    let cargo_env = vec![
        ("CARGO_TARGET_DIR".to_string(), target),
        ("CARGO_INCREMENTAL".to_string(), "0".to_string()),
    ];
    let script_arg = vec![script.to_string_lossy().into_owned()];
    let cargo_args: Vec<String> = ["build", "--offline", "--quiet"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let git_args: Vec<String> = ["status", "--porcelain"]
        .iter()
        .map(|s| s.to_string())
        .collect();

    let start = clock.now();
    let deadline = start + Duration::from_secs(u64::from(plan.minutes) * 60);
    let hard_end = deadline + STEP_GRACE;
    let mut times: Vec<Duration> = Vec::new();
    let mut files_searched = 0u64;
    let mut cargo_log_tail = None;
    let mut interrupted = false;
    let mut iteration = 0u32;
    'run: loop {
        if plan.stop.load(Ordering::SeqCst) {
            interrupted = true;
            break;
        }
        let t0 = clock.now();
        if t0 >= deadline {
            break;
        }
        iteration += 1;
        for st in steps.iter_mut() {
            if plan.stop.load(Ordering::SeqCst) {
                interrupted = true;
                break 'run;
            }
            // External steps only: the time left until deadline + grace,
            // at most MAX_STEP.
            let timeout = match st.step {
                Step::FileSearch => Duration::ZERO,
                _ => hard_end.saturating_sub(clock.now()).min(MAX_STEP),
            };
            let outcome = if st.step == Step::FileSearch {
                let mut roots: Vec<&Path> = vec![&dir];
                if let Some(r) = plan.repo {
                    roots.push(r);
                }
                match file_search(&roots, &SEARCH_LIMITS, plan.stop) {
                    Ok(stats) => {
                        files_searched += stats.files;
                        StepOutcome::Succeeded
                    }
                    Err(_) => StepOutcome::Failed,
                }
            } else if timeout.is_zero() {
                // No time left before the hard end: not started.
                StepOutcome::TimedOut
            } else {
                let run = |program: &str,
                           args: &[String],
                           cwd: &Path,
                           env: &[(String, String)],
                           log: Option<&Path>| {
                    let opts = RunOpts {
                        timeout,
                        log,
                        stop: plan.stop,
                    };
                    runner
                        .run(program, args, cwd, env, &opts)
                        .unwrap_or(StepOutcome::Failed)
                };
                match st.step {
                    Step::CargoBuild => {
                        if std::fs::write(dir.join("src").join("lib.rs"), fixture_source(iteration))
                            .is_err()
                        {
                            StepOutcome::Failed
                        } else {
                            run("cargo", &cargo_args, &dir, &cargo_env, Some(&cargo_log))
                        }
                    }
                    Step::GitStatus => match plan.repo {
                        Some(r) => run("git", &git_args, r, &[], None),
                        None => StepOutcome::Succeeded,
                    },
                    Step::NodeHash => run("node", &script_arg, &dir, &[], None),
                    Step::FileSearch => StepOutcome::Succeeded,
                }
            };
            match outcome {
                StepOutcome::Succeeded => {}
                StepOutcome::Failed => st.failures += 1,
                StepOutcome::TimedOut => {
                    st.failures += 1;
                    st.timeouts += 1;
                }
                StepOutcome::Interrupted => {
                    interrupted = true;
                    break 'run;
                }
            }
            if st.step == Step::CargoBuild
                && matches!(outcome, StepOutcome::Failed | StepOutcome::TimedOut)
            {
                cargo_log_tail = Some(tail_lines(&cargo_log, LOG_TAIL_LINES));
            }
        }
        let took = clock.now().saturating_sub(t0);
        times.push(took);
        let _ = writeln!(out, "iteration {iteration}: {}", secs(took));
    }

    let iterations = times.len() as u32;
    let total: Duration = times.iter().sum();
    let mean = if iterations == 0 {
        Duration::ZERO
    } else {
        total / iterations
    };
    let summary = DevloadSummary {
        iterations,
        mean,
        min: times.iter().min().copied().unwrap_or_default(),
        max: times.iter().max().copied().unwrap_or_default(),
        failures: steps.iter().map(|s| (s.step, s.failures)).collect(),
        timeouts: steps.iter().map(|s| (s.step, s.timeouts)).collect(),
        notes,
        files_searched,
        interrupted,
        cargo_log_tail,
    };
    if summary.interrupted {
        let _ = writeln!(
            out,
            "devload interrupted: partial results (the running step was stopped)"
        );
    } else {
        let _ = writeln!(out, "devload finished");
    }
    let _ = writeln!(out, "iterations completed: {}", summary.iterations);
    let _ = writeln!(
        out,
        "iteration time: mean {}, min {}, max {}",
        secs(summary.mean),
        secs(summary.min),
        secs(summary.max)
    );
    let _ = writeln!(
        out,
        "failures: {}",
        steps
            .iter()
            .map(|s| if s.timeouts > 0 {
                format!(
                    "{}: {} failed ({} timed out)",
                    s.step.label(),
                    s.failures,
                    s.timeouts
                )
            } else {
                format!("{}: {} failed", s.step.label(), s.failures)
            })
            .collect::<Vec<_>>()
            .join(", ")
    );
    if let Some(tail) = &summary.cargo_log_tail {
        let _ = writeln!(out, "last cargo output (last {LOG_TAIL_LINES} lines):");
        for line in tail {
            let _ = writeln!(out, "  {line}");
        }
    }
    for n in &summary.notes {
        let _ = writeln!(out, "note: {n}");
    }
    drop(work);
    Ok(summary)
}

/// `p0und devload` with the real runner, clock, temp directory and Ctrl+C
/// handler. Exit code 1 when interrupted.
pub fn devload_command(
    minutes: u32,
    repo: Option<PathBuf>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let temp = std::env::temp_dir();
    let swept = sweep_stale_dirs(&temp, SystemTime::now(), &|pid| {
        // Only a pid the system reports as gone counts as dead; any doubt
        // keeps the directory.
        !matches!(
            p0und_win::proc::live_image_of(pid),
            Ok(p0und_win::proc::LiveImage::Gone)
        )
    });
    for d in &swept {
        let _ = writeln!(out, "removed a stale devload folder: {}", d.display());
    }
    let local_stop = AtomicBool::new(false);
    let flag = match p0und_win::ctrlc::install_ctrl_c_flag() {
        Ok(f) => Some(f),
        Err(e) => {
            let _ = writeln!(
                err,
                "p0und devload: Ctrl+C handling unavailable ({e}); Ctrl+C will not clean up"
            );
            None
        }
    };
    let stop: &AtomicBool = flag.as_deref().unwrap_or(&local_stop);
    let plan = DevloadPlan {
        minutes,
        repo: repo.as_deref(),
        temp_root: &temp,
        stop,
    };
    let result = devload(&plan, &RealRunner, &RealClock::default(), out);
    p0und_win::ctrlc::signal_cleanup_done();
    match result {
        Ok(s) if s.interrupted => {
            let _ = writeln!(err, "p0und devload: interrupted");
            1
        }
        Ok(_) => 0,
        Err(e) => {
            let _ = writeln!(err, "{e}");
            e.exit_code()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixture_changes_every_iteration_and_has_the_functions() {
        let a = fixture_source(1);
        let b = fixture_source(2);
        assert_ne!(a, b);
        assert_eq!(a.matches("pub fn f").count(), FIXTURE_FUNCTIONS);
        assert!(a.contains("pub const ITERATION: u32 = 1;"));
    }

    #[test]
    fn file_search_skips_vcs_and_build_dirs() {
        let root = std::env::temp_dir().join(format!("p0und-devload-unit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["a/b", ".git/objects", "target/debug", "node_modules/x"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        for f in [
            "a/one.rs",
            "a/b/two.rs",
            ".git/objects/x",
            "target/debug/y",
            "node_modules/x/z.js",
            "top.txt",
        ] {
            std::fs::write(root.join(f), "fn x() {}\n").unwrap();
        }
        let never = AtomicBool::new(false);
        assert_eq!(
            file_search(&[&root], &SEARCH_LIMITS, &never).unwrap().files,
            3
        );
        assert!(file_search(&[&root.join("missing")], &SEARCH_LIMITS, &never).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn work_dir_names_parse_exactly() {
        assert_eq!(work_dir_pid("p0und-devload-123-456"), Some(123));
        for bad in [
            "p0und-devload-123",
            "p0und-devload--456",
            "p0und-devload-12a-456",
            "p0und-devload-123-45x",
            "p0und-devload-123-",
            "p0und-devload-unit-123",
            "xp0und-devload-1-2",
            "p0und-devload-99999999999-1",
        ] {
            assert_eq!(work_dir_pid(bad), None, "{bad}");
        }
    }

    #[test]
    fn tail_keeps_the_last_lines() {
        let p = std::env::temp_dir().join(format!("p0und-devload-tail-{}.log", std::process::id()));
        let text: String = (1..=15).map(|i| format!("l{i}\n")).collect();
        std::fs::write(&p, text).unwrap();
        let t = tail_lines(&p, 10);
        assert_eq!(t.first().map(String::as_str), Some("l6"));
        assert_eq!(t.last().map(String::as_str), Some("l15"));
        assert!(tail_lines(&p.with_extension("missing"), 10).is_empty());
        let _ = std::fs::remove_file(&p);
    }
}
