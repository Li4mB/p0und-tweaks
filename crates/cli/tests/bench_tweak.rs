//! `p0und bench tweak`: the whole flow against a fake `Capturer` that writes
//! CSVs, a recording switch or a fake agent on a private pipe, and a temp
//! results folder. No PresentMon, game or real agent is involved.

use std::cell::RefCell;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};

use p0und_cli::{
    agent_status_check, bench_tweak, game_is_running, verdict_word, CaptureRunner, Capturer,
    IpcSwitch, TweakBenchArgs, TWEAK_RUN_SECONDS,
};
use p0und_core::bench::{AbOptions, BenchError, Runner, TweakSwitch};
use p0und_core::compare::Verdict;
use p0und_core::game::Game;
use p0und_core::ipc::{decode, encode, Request, Response, StatusInfo};
use p0und_core::verdicts::VerdictStore;
use p0und_win::pipe::PipeServer;
use p0und_win::presentmon::PresentMonError;

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        static N: AtomicU32 = AtomicU32::new(0);
        let p = std::env::temp_dir().join(format!(
            "p0und-tweak-it-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }
    fn results(&self) -> PathBuf {
        self.0.join("results")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `n` identical frames of `ms`: the 1% low is then exactly `1000 / ms`.
fn csv_of(ms: f64, n: usize) -> String {
    let mut s = String::from("Application,MsBetweenPresents\r\n");
    for _ in 0..n {
        s.push_str(&format!("a.exe,{ms}\r\n"));
    }
    s
}

type Script = Box<dyn Fn(&str) -> Result<f64, PresentMonError>>;

/// Writes a CSV whose frame time `script` picks from the file stem (the run
/// label plus a timestamp), or fails.
struct Fake {
    script: Script,
    calls: RefCell<Vec<(String, u32, String)>>,
}

impl Fake {
    fn new(script: impl Fn(&str) -> Result<f64, PresentMonError> + 'static) -> Fake {
        Fake {
            script: Box::new(script),
            calls: RefCell::new(Vec::new()),
        }
    }

    fn labels(&self) -> Vec<String> {
        self.calls.borrow().iter().map(|c| c.2.clone()).collect()
    }
}

/// Run label inside a result file name `<label>-<yyyymmdd>-<hhmmss>.csv`.
fn label_of(path: &Path) -> String {
    let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
    let mut parts: Vec<&str> = stem.rsplitn(3, '-').collect();
    parts.reverse();
    parts[0].to_string()
}

impl Capturer for Fake {
    fn capture(
        &self,
        process_name: &str,
        seconds: u32,
        out_csv: &Path,
    ) -> Result<(), PresentMonError> {
        let label = label_of(out_csv);
        self.calls
            .borrow_mut()
            .push((process_name.to_string(), seconds, label.clone()));
        let ms = (self.script)(&label)?;
        std::fs::write(out_csv, csv_of(ms, 200)).unwrap();
        Ok(())
    }
}

/// Baseline about 100 FPS, candidate `cand_ms` for every run.
fn script_with(cand_ms: f64) -> impl Fn(&str) -> Result<f64, PresentMonError> {
    move |label: &str| {
        Ok(if label.contains("-baseline-") {
            // Run 1 (the warm-up) is 10.0 ms; the kept runs 9.9, 9.8, 9.7 ms give
            // lows of about 101.0, 102.0 and 103.1 FPS.
            let i: f64 = label.rsplit('-').next().unwrap().parse().unwrap();
            10.0 - 0.1 * (i - 1.0)
        } else {
            cand_ms
        })
    }
}

type Log = Rc<RefCell<Vec<String>>>;

struct RecSwitch {
    log: Log,
    fail_apply: Option<String>,
    fail_revert: Option<String>,
}

impl RecSwitch {
    fn new() -> (RecSwitch, Log) {
        let log: Log = Rc::new(RefCell::new(Vec::new()));
        (
            RecSwitch {
                log: log.clone(),
                fail_apply: None,
                fail_revert: None,
            },
            log,
        )
    }
}

impl TweakSwitch for RecSwitch {
    fn apply(&mut self) -> Result<(), String> {
        self.log.borrow_mut().push("apply".to_string());
        self.fail_apply.clone().map_or(Ok(()), Err)
    }
    fn revert(&mut self) -> Result<(), String> {
        self.log.borrow_mut().push("revert".to_string());
        self.fail_revert.clone().map_or(Ok(()), Err)
    }
}

struct Outcome {
    code: i32,
    out: String,
    err: String,
}

fn images(names: &[&str]) -> impl FnOnce() -> io::Result<Vec<String>> {
    let v: Vec<String> = names.iter().map(|s| s.to_string()).collect();
    move || Ok(v)
}

const FORTNITE_RUNNING: &[&str] = &["explorer.exe", "fortniteclient-win64-shipping.exe"];

fn args<'a>(fake: &'a Fake, results: &'a Path, runs: usize) -> TweakBenchArgs<'a> {
    TweakBenchArgs {
        capturer: fake,
        results_dir: results,
        tweak_id: "t1",
        game: Game::Fortnite,
        runs,
        now_unix: 1_800_000_000,
    }
}

fn run_flow<W: TweakSwitch>(
    a: &TweakBenchArgs<'_>,
    switch: &mut W,
    imgs: impl FnOnce() -> io::Result<Vec<String>>,
    agent_check: impl FnOnce() -> Result<(), String>,
) -> Outcome {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = bench_tweak(a, switch, imgs, agent_check, &mut out, &mut err);
    Outcome {
        code,
        out: String::from_utf8(out).unwrap(),
        err: String::from_utf8(err).unwrap(),
    }
}

fn ok_agent() -> Result<(), String> {
    Ok(())
}

// ------------------------------------------------------------ full flow

#[test]
fn improving_tweak_is_kept_and_the_result_block_is_complete() {
    let d = TempDir::new();
    let fake = Fake::new(script_with(9.0));
    let (mut sw, log) = RecSwitch::new();
    let r = run_flow(
        &args(&fake, &d.results(), 3),
        &mut sw,
        images(FORTNITE_RUNNING),
        ok_agent,
    );
    assert_eq!(r.code, 0, "{}", r.err);

    // 1 warm-up + 3 kept per set, each asked for the game's image and 90 s.
    let want: Vec<String> = ["baseline", "candidate"]
        .iter()
        .flat_map(|p| (1..=4).map(move |i| format!("t1-{p}-{i}")))
        .collect();
    assert_eq!(fake.labels(), want);
    for c in fake.calls.borrow().iter() {
        assert_eq!(c.0, "FortniteClient-Win64-Shipping.exe");
        assert_eq!(c.1, TWEAK_RUN_SECONDS);
    }
    assert_eq!(TWEAK_RUN_SECONDS, 90);
    assert_eq!(*log.borrow(), ["apply", "revert"]);

    // Every run left its CSV and summary in the results folder.
    let files: Vec<String> = std::fs::read_dir(d.results())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    for label in &want {
        assert!(
            files
                .iter()
                .any(|f| f.starts_with(label.as_str()) && f.ends_with(".csv")),
            "no csv for {label}: {files:?}"
        );
        assert!(
            files
                .iter()
                .any(|f| f.starts_with(label.as_str()) && f.ends_with(".json")),
            "no json for {label}: {files:?}"
        );
    }

    // Result block.
    for line in [
        "t1",
        "fortnite",
        "KEPT",
        "baseline 1% low FPS: 101.0, 102.0, 103.1",
        "candidate 1% low FPS: 111.1, 111.1, 111.1",
        "baseline noise: 2.0%",
    ] {
        assert!(r.out.contains(line), "missing {line:?} in:\n{}", r.out);
    }
    assert!(!r.out.contains("NOT KEPT"), "{}", r.out);
    assert!(r.out.contains("verdicts.json"), "{}", r.out);

    // The verdict is on disk and says Better.
    let store = VerdictStore::open(&d.results());
    let v = store.get("t1", Game::Fortnite).unwrap();
    assert_eq!(v.verdict, Verdict::Better);
    assert_eq!(v.decided_at_unix, 1_800_000_000);
}

#[test]
fn verdict_words_for_each_outcome() {
    // No effect: the candidate sits inside the baseline range.
    let d = TempDir::new();
    let fake = Fake::new(script_with(9.85));
    let (mut sw, _) = RecSwitch::new();
    let r = run_flow(
        &args(&fake, &d.results(), 3),
        &mut sw,
        images(FORTNITE_RUNNING),
        ok_agent,
    );
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(
        r.out.contains("NOT KEPT: no measurable effect"),
        "{}",
        r.out
    );

    // Worse.
    let d = TempDir::new();
    let fake = Fake::new(script_with(12.0));
    let (mut sw, _) = RecSwitch::new();
    let r = run_flow(
        &args(&fake, &d.results(), 3),
        &mut sw,
        images(FORTNITE_RUNNING),
        ok_agent,
    );
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(r.out.contains("NOT KEPT: worse"), "{}", r.out);

    // Noisy baseline.
    let d = TempDir::new();
    let fake = Fake::new(|label: &str| {
        Ok(if label.contains("-baseline-") {
            let i: f64 = label.rsplit('-').next().unwrap().parse().unwrap();
            10.0 - 0.6 * (i - 1.0)
        } else {
            5.0
        })
    });
    let (mut sw, _) = RecSwitch::new();
    let r = run_flow(
        &args(&fake, &d.results(), 3),
        &mut sw,
        images(FORTNITE_RUNNING),
        ok_agent,
    );
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(
        r.out
            .contains("INCONCLUSIVE: noisy baseline or too few runs"),
        "{}",
        r.out
    );
}

#[test]
fn verdict_word_maps_every_verdict() {
    assert_eq!(verdict_word(Verdict::Better), "KEPT");
    assert_eq!(
        verdict_word(Verdict::NoEffect),
        "NOT KEPT: no measurable effect"
    );
    assert_eq!(verdict_word(Verdict::Worse), "NOT KEPT: worse");
    assert_eq!(
        verdict_word(Verdict::Inconclusive),
        "INCONCLUSIVE: noisy baseline or too few runs"
    );
}

#[test]
fn runs_option_sets_the_kept_runs_per_set() {
    let d = TempDir::new();
    let fake = Fake::new(script_with(9.0));
    let (mut sw, _) = RecSwitch::new();
    // Baseline ms keep falling by 0.1: five runs spread 10.0..9.6 -> noise
    // above the limit is not the point here; only the counts are.
    let r = run_flow(
        &args(&fake, &d.results(), 5),
        &mut sw,
        images(FORTNITE_RUNNING),
        ok_agent,
    );
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(fake.labels().len(), 12, "(1 warm-up + 5 kept) x 2 sets");
    let v = VerdictStore::open(&d.results())
        .get("t1", Game::Fortnite)
        .unwrap()
        .clone();
    assert_eq!(v.baseline.runs.len(), 5);
    assert_eq!(v.candidate.runs.len(), 5);
}

#[test]
fn runs_below_the_minimum_are_refused_by_the_flow_too() {
    let d = TempDir::new();
    let fake = Fake::new(script_with(9.0));
    let (mut sw, log) = RecSwitch::new();
    let r = run_flow(
        &args(&fake, &d.results(), 2),
        &mut sw,
        images(FORTNITE_RUNNING),
        ok_agent,
    );
    assert_eq!(r.code, 1);
    assert!(fake.calls.borrow().is_empty());
    assert!(log.borrow().is_empty());
    // And the library default is what the CLI defaults to.
    assert_eq!(AbOptions::default().runs, 3);
}

// ------------------------------------------------------------ refusals

#[test]
fn game_not_running_is_refused_before_anything_else() {
    let d = TempDir::new();
    let fake = Fake::new(script_with(9.0));
    let (mut sw, log) = RecSwitch::new();
    let agent_asked = Rc::new(RefCell::new(false));
    let flag = agent_asked.clone();
    let r = run_flow(
        &args(&fake, &d.results(), 3),
        &mut sw,
        images(&[
            "explorer.exe",
            "FortniteLauncher.exe",
            "FortniteClient-Win64-Shipping_BE.exe",
        ]),
        move || {
            *flag.borrow_mut() = true;
            Ok(())
        },
    );
    assert_eq!(r.code, 1);
    assert!(r.out.is_empty(), "{}", r.out);
    assert!(
        r.err
            .contains("start the game first and load into the scene")
            && r.err.contains("docs/run-sheets/baseline-ab.md"),
        "{}",
        r.err
    );
    assert!(fake.calls.borrow().is_empty());
    assert!(log.borrow().is_empty());
    assert!(!*agent_asked.borrow(), "the agent is not contacted");
    assert!(!d.results().exists());
}

#[test]
fn process_list_failure_is_a_clear_failure() {
    let d = TempDir::new();
    let fake = Fake::new(script_with(9.0));
    let (mut sw, log) = RecSwitch::new();
    let r = run_flow(
        &args(&fake, &d.results(), 3),
        &mut sw,
        || Err(io::Error::other("snapshot failed")),
        ok_agent,
    );
    assert_eq!(r.code, 1);
    assert!(r.err.contains("snapshot failed"), "{}", r.err);
    assert!(fake.calls.borrow().is_empty() && log.borrow().is_empty());
}

#[test]
fn agent_not_reachable_is_refused_before_any_capture() {
    let d = TempDir::new();
    let fake = Fake::new(script_with(9.0));
    let (mut sw, log) = RecSwitch::new();
    let r = run_flow(
        &args(&fake, &d.results(), 3),
        &mut sw,
        images(FORTNITE_RUNNING),
        || Err("the agent is not running".to_string()),
    );
    assert_eq!(r.code, 1);
    assert!(r.err.contains("the agent is not running"), "{}", r.err);
    assert!(fake.calls.borrow().is_empty() && log.borrow().is_empty());
}

#[test]
fn game_match_is_case_insensitive_and_exact() {
    let list = |names: &[&str]| names.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert!(game_is_running(
        &list(&["FORTNITECLIENT-WIN64-SHIPPING.EXE"]),
        Game::Fortnite
    ));
    assert!(game_is_running(
        &list(&["valorant-win64-shipping.exe"]),
        Game::Valorant
    ));
    assert!(!game_is_running(
        &list(&["valorant-win64-shipping.exe"]),
        Game::Fortnite
    ));
    for near_miss in [
        "FortniteLauncher.exe",
        "FortniteClient-Win64-Shipping_BE.exe",
        "FortniteClient-Win64-Shipping",
        "EpicGamesLauncher.exe",
        "",
    ] {
        assert!(
            !game_is_running(&list(&[near_miss]), Game::Fortnite),
            "{near_miss}"
        );
    }
    assert!(!game_is_running(&[], Game::Fortnite));
}

// ------------------------------------------- failures while the tweak is on

#[test]
fn capture_failure_in_the_candidate_set_reverts_and_stores_nothing() {
    let d = TempDir::new();
    let fake = Fake::new(|label: &str| {
        if label == "t1-candidate-2" {
            Err(PresentMonError::NoData)
        } else {
            Ok(10.0)
        }
    });
    let (mut sw, log) = RecSwitch::new();
    let r = run_flow(
        &args(&fake, &d.results(), 3),
        &mut sw,
        images(FORTNITE_RUNNING),
        ok_agent,
    );
    assert_eq!(r.code, 1);
    assert!(r.err.contains("no frames captured"), "{}", r.err);
    assert_eq!(*log.borrow(), ["apply", "revert"]);
    assert!(!d.results().join("verdicts.json").exists());
    assert!(!r.out.contains("KEPT"), "{}", r.out);
}

#[test]
fn baseline_failure_never_touches_the_tweak() {
    let d = TempDir::new();
    let fake = Fake::new(|_: &str| Err(PresentMonError::NeedsElevation));
    let (mut sw, log) = RecSwitch::new();
    let r = run_flow(
        &args(&fake, &d.results(), 3),
        &mut sw,
        images(FORTNITE_RUNNING),
        ok_agent,
    );
    assert_eq!(r.code, 1);
    assert!(r.err.contains("elevated terminal"), "{}", r.err);
    assert!(log.borrow().is_empty());
}

#[test]
fn csv_that_cannot_be_summarised_is_a_runner_failure_and_still_reverts() {
    let d = TempDir::new();
    // Only 40 frames: below the minimum for statistics.
    struct Short;
    impl Capturer for Short {
        fn capture(&self, _: &str, _: u32, out: &Path) -> Result<(), PresentMonError> {
            let label = label_of(out);
            let n = if label.contains("candidate-1") {
                40
            } else {
                200
            };
            std::fs::write(out, csv_of(10.0, n)).unwrap();
            Ok(())
        }
    }
    let results = d.results();
    let a = TweakBenchArgs {
        capturer: &Short,
        results_dir: &results,
        tweak_id: "t1",
        game: Game::Fortnite,
        runs: 3,
        now_unix: 1,
    };
    let (mut sw, log) = RecSwitch::new();
    let r = run_flow(&a, &mut sw, images(FORTNITE_RUNNING), ok_agent);
    assert_eq!(r.code, 1);
    assert!(r.err.contains("40") && r.err.contains("100"), "{}", r.err);
    assert_eq!(*log.borrow(), ["apply", "revert"]);
}

#[test]
fn revert_failure_exits_one_and_points_to_revert_all() {
    let d = TempDir::new();
    let fake = Fake::new(script_with(9.0));
    let (mut sw, _) = RecSwitch::new();
    sw.fail_revert = Some("pipe closed".to_string());
    let r = run_flow(
        &args(&fake, &d.results(), 3),
        &mut sw,
        images(FORTNITE_RUNNING),
        ok_agent,
    );
    assert_eq!(r.code, 1);
    assert!(r.err.contains("p0und revert --all"), "{}", r.err);
    assert!(!d.results().join("verdicts.json").exists());
}

#[test]
fn unreadable_verdicts_file_is_refused_before_any_capture() {
    let d = TempDir::new();
    std::fs::create_dir_all(d.results()).unwrap();
    std::fs::write(d.results().join("verdicts.json"), "{ torn").unwrap();
    let fake = Fake::new(script_with(9.0));
    let (mut sw, log) = RecSwitch::new();
    let r = run_flow(
        &args(&fake, &d.results(), 3),
        &mut sw,
        images(FORTNITE_RUNNING),
        ok_agent,
    );
    assert_eq!(r.code, 1);
    assert!(r.err.contains("verdicts.json"), "{}", r.err);
    assert!(fake.calls.borrow().is_empty() && log.borrow().is_empty());
    assert_eq!(
        std::fs::read_to_string(d.results().join("verdicts.json")).unwrap(),
        "{ torn"
    );
}

#[test]
fn unsafe_tweak_id_is_refused_before_capturing() {
    let d = TempDir::new();
    let fake = Fake::new(script_with(9.0));
    let (mut sw, log) = RecSwitch::new();
    let results = d.results();
    let a = TweakBenchArgs {
        capturer: &fake,
        results_dir: &results,
        tweak_id: "../evil",
        game: Game::Fortnite,
        runs: 3,
        now_unix: 1,
    };
    let r = run_flow(&a, &mut sw, images(FORTNITE_RUNNING), ok_agent);
    assert_eq!(r.code, 1);
    assert!(fake.calls.borrow().is_empty() && log.borrow().is_empty());
}

// ----------------------------------------------------- IPC switch + agent

static PIPE_N: AtomicU32 = AtomicU32::new(0);

/// A private pipe name, so the real agent pipe is never involved.
fn test_pipe() -> String {
    format!(
        r"\\.\pipe\p0und-cli-tweak-test-{}-{}",
        std::process::id(),
        PIPE_N.fetch_add(1, Ordering::SeqCst)
    )
}

/// Answers `replies.len()` requests, one fresh connection each, on a pipe
/// bound before this returns. Yields the requests it saw.
fn fake_agent(pipe: &str, replies: Vec<Response>) -> std::thread::JoinHandle<Vec<Request>> {
    let mut server = PipeServer::bind(pipe).unwrap();
    std::thread::spawn(move || {
        let mut seen = Vec::new();
        for reply in replies {
            let mut conn = server
                .accept_timeout(5000)
                .unwrap()
                .expect("no client connected");
            let line = conn
                .recv_line_timeout(5000)
                .unwrap()
                .expect("no request line");
            seen.push(decode::<Request>(&line).unwrap());
            conn.send_line(&encode(&reply)).unwrap();
        }
        seen
    })
}

#[test]
fn ipc_switch_sends_apply_then_revert_with_fresh_connections() {
    let pipe = test_pipe();
    let agent = fake_agent(&pipe, vec![Response::Ok, Response::Ok]);
    let mut sw = IpcSwitch::new(&pipe, "timer.res", Game::Valorant);
    sw.apply().unwrap();
    sw.revert().unwrap();
    assert_eq!(
        agent.join().unwrap(),
        [
            Request::ApplyTweakTest {
                tweak_id: "timer.res".to_string(),
                game: Game::Valorant
            },
            Request::RevertTweakTest {
                tweak_id: "timer.res".to_string()
            }
        ]
    );
}

#[test]
fn ipc_switch_surfaces_agent_errors() {
    let pipe = test_pipe();
    let agent = fake_agent(
        &pipe,
        vec![Response::Error("no such tweak".to_string()), Response::Ok],
    );
    let mut sw = IpcSwitch::new(&pipe, "x", Game::Fortnite);
    assert_eq!(sw.apply().unwrap_err(), "no such tweak");
    // A refused apply still gets a revert request (the agent may have
    // applied part of it).
    sw.revert().unwrap();
    assert_eq!(agent.join().unwrap().len(), 2);
}

#[test]
fn ipc_switch_without_an_agent_says_so() {
    let pipe = test_pipe();
    let mut sw = IpcSwitch::new(&pipe, "x", Game::Fortnite);
    let e = sw.apply().unwrap_err();
    assert!(e.contains("agent is not running"), "{e}");
    let e = sw.revert().unwrap_err();
    assert!(e.contains("agent is not running"), "{e}");
}

#[test]
fn ipc_switch_unexpected_reply_is_an_error() {
    let pipe = test_pipe();
    let agent = fake_agent(&pipe, vec![Response::Json(serde_json::json!({"x": 1}))]);
    let mut sw = IpcSwitch::new(&pipe, "x", Game::Fortnite);
    let e = sw.apply().unwrap_err();
    assert!(e.contains("unexpected reply"), "{e}");
    agent.join().unwrap();
}

#[test]
fn old_agent_answering_not_implemented_fails_clearly_with_no_candidate_captures() {
    let d = TempDir::new();
    let pipe = test_pipe();
    // Today's agent answers "not implemented yet" to ApplyTweakTest. Only
    // ONE request is served: a revert that was sent anyway would find no
    // agent and change the message below.
    let agent = fake_agent(
        &pipe,
        vec![Response::Error("not implemented yet".to_string())],
    );
    let fake = Fake::new(script_with(9.0));
    let mut sw = IpcSwitch::new(&pipe, "t1", Game::Fortnite);
    let r = run_flow(
        &args(&fake, &d.results(), 3),
        &mut sw,
        images(FORTNITE_RUNNING),
        ok_agent,
    );
    assert_eq!(r.code, 1);
    assert!(
        r.err
            .contains("the running agent does not support tweak tests yet (update the agent)"),
        "{}",
        r.err
    );
    assert!(
        !r.err.contains("revert --all"),
        "nothing was applied: {}",
        r.err
    );
    assert!(
        fake.labels().iter().all(|l| l.contains("baseline")),
        "no candidate capture: {:?}",
        fake.labels()
    );
    assert_eq!(
        agent.join().unwrap(),
        [Request::ApplyTweakTest {
            tweak_id: "t1".to_string(),
            game: Game::Fortnite
        }]
    );
    assert!(!d.results().join("verdicts.json").exists());
}

#[test]
fn full_flow_through_the_pipe_applies_between_the_sets() {
    let d = TempDir::new();
    let pipe = test_pipe();
    let agent = fake_agent(&pipe, vec![Response::Ok, Response::Ok]);
    let fake = Fake::new(script_with(9.0));
    let mut sw = IpcSwitch::new(&pipe, "t1", Game::Fortnite);
    let r = run_flow(
        &args(&fake, &d.results(), 3),
        &mut sw,
        images(FORTNITE_RUNNING),
        ok_agent,
    );
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(r.out.contains("KEPT"), "{}", r.out);
    assert_eq!(agent.join().unwrap().len(), 2);
}

#[test]
fn status_preflight_maps_replies() {
    // No agent.
    let pipe = test_pipe();
    let e = agent_status_check(&pipe).unwrap_err();
    assert!(e.contains("agent is not running"), "{e}");

    // A healthy agent says it can apply test tweaks.
    let pipe = test_pipe();
    let agent = fake_agent(
        &pipe,
        vec![Response::Status(StatusInfo {
            agent_version: "1.0.0".to_string(),
            active_game: None,
            pending_entries: 0,
            capabilities: p0und_core::ipc::Capabilities {
                bench_tweak: true,
                ..Default::default()
            },
            ..Default::default()
        })],
    );
    agent_status_check(&pipe).unwrap();
    assert_eq!(agent.join().unwrap(), [Request::Status]);

    // An older agent (no capability flag) is refused before any capture.
    let pipe = test_pipe();
    let agent = fake_agent(
        &pipe,
        vec![Response::Status(StatusInfo {
            agent_version: "0.0.1".to_string(),
            ..Default::default()
        })],
    );
    let e = agent_status_check(&pipe).unwrap_err();
    assert!(e.contains("too old"), "{e}");
    agent.join().unwrap();

    // An agent that reports an error.
    let pipe = test_pipe();
    let agent = fake_agent(&pipe, vec![Response::Error("sick".to_string())]);
    let e = agent_status_check(&pipe).unwrap_err();
    assert!(e.contains("sick"), "{e}");
    agent.join().unwrap();

    // Something other than Status.
    let pipe = test_pipe();
    let agent = fake_agent(&pipe, vec![Response::Ok]);
    assert!(agent_status_check(&pipe).is_err());
    agent.join().unwrap();
}

// ------------------------------------------------------------ CaptureRunner

#[test]
fn capture_runner_returns_stats_and_reports_progress() {
    let d = TempDir::new();
    let fake = Fake::new(|_: &str| Ok(8.0));
    let mut progress = Vec::new();
    let mut runner = CaptureRunner::new(&fake, &d.results(), Game::Valorant, 90, &mut progress);
    let s = runner.run_once("abc-baseline-1").unwrap();
    assert!((s.low1_fps - 125.0).abs() < 1e-6, "{s:?}");
    assert_eq!(s.frames, 200);
    drop(runner);
    let text = String::from_utf8(progress).unwrap();
    assert!(
        text.contains("abc-baseline-1") && text.contains("90"),
        "{text}"
    );
    assert_eq!(fake.calls.borrow()[0].0, "VALORANT-Win64-Shipping.exe");
}

#[test]
fn capture_runner_maps_errors_to_runner_errors() {
    let d = TempDir::new();
    let fake = Fake::new(|_: &str| Err(PresentMonError::NoData));
    let mut sink = Vec::new();
    let mut runner = CaptureRunner::new(&fake, &d.results(), Game::Fortnite, 90, &mut sink);
    let e = runner.run_once("x-baseline-1").unwrap_err();
    assert!(
        matches!(&e, BenchError::Runner(m) if m.contains("no frames captured")),
        "{e:?}"
    );
    // An unsafe label never reaches the capturer.
    let e = runner.run_once("../evil").unwrap_err();
    assert!(matches!(e, BenchError::Runner(_)), "{e:?}");
    assert_eq!(fake.calls.borrow().len(), 1);
}

// ------------------------------------------- what the user is told, and when

const NOTE: &str = "Note: if this run is interrupted while the tweak is applied, run \
                    `p0und revert --all` (the agent also reverts it when the game exits).";

/// Byte position of `needle` in `hay`; panics with the whole text if absent.
fn at(hay: &str, needle: &str) -> usize {
    hay.find(needle)
        .unwrap_or_else(|| panic!("{needle:?} missing from:\n{hay}"))
}

#[test]
fn interruption_note_comes_before_any_capture() {
    let d = TempDir::new();
    let fake = Fake::new(script_with(9.0));
    let (mut sw, _) = RecSwitch::new();
    let r = run_flow(
        &args(&fake, &d.results(), 3),
        &mut sw,
        images(FORTNITE_RUNNING),
        ok_agent,
    );
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.out.matches(NOTE).count(), 1, "{}", r.out);
    assert!(
        at(&r.out, NOTE) < at(&r.out, "capturing t1-baseline-1"),
        "{}",
        r.out
    );
}

#[test]
fn applying_and_reverted_lines_bracket_the_candidate_set() {
    let d = TempDir::new();
    let fake = Fake::new(script_with(9.0));
    let (mut sw, _) = RecSwitch::new();
    let r = run_flow(
        &args(&fake, &d.results(), 3),
        &mut sw,
        images(FORTNITE_RUNNING),
        ok_agent,
    );
    assert_eq!(r.code, 0, "{}", r.err);
    let out = &r.out;
    let applying = at(out, "Applying t1 ...");
    assert!(at(out, "capturing t1-baseline-4") < applying, "{out}");
    assert!(applying < at(out, "capturing t1-candidate-1"), "{out}");
    let reverted = at(out, "Reverted t1.");
    assert!(at(out, "capturing t1-candidate-4") < reverted, "{out}");
    assert!(reverted < at(out, "verdict: KEPT"), "{out}");
    assert_eq!(out.matches("Reverted t1.").count(), 1, "{out}");
}

#[test]
fn reverted_is_printed_when_the_candidate_set_fails() {
    let d = TempDir::new();
    let fake = Fake::new(|label: &str| {
        if label == "t1-candidate-2" {
            Err(PresentMonError::NoData)
        } else {
            Ok(10.0)
        }
    });
    let (mut sw, log) = RecSwitch::new();
    let r = run_flow(
        &args(&fake, &d.results(), 3),
        &mut sw,
        images(FORTNITE_RUNNING),
        ok_agent,
    );
    assert_eq!(r.code, 1);
    assert_eq!(*log.borrow(), ["apply", "revert"]);
    assert!(
        at(&r.out, "Applying t1 ...") < at(&r.out, "Reverted t1."),
        "{}",
        r.out
    );
    assert!(at(&r.out, NOTE) < at(&r.out, "capturing"), "{}", r.out);
}

#[test]
fn reverted_is_printed_after_a_failed_apply() {
    let d = TempDir::new();
    let fake = Fake::new(script_with(9.0));
    let (mut sw, log) = RecSwitch::new();
    sw.fail_apply = Some("refused".to_string());
    let r = run_flow(
        &args(&fake, &d.results(), 3),
        &mut sw,
        images(FORTNITE_RUNNING),
        ok_agent,
    );
    assert_eq!(r.code, 1);
    assert_eq!(*log.borrow(), ["apply", "revert"]);
    assert!(r.out.contains("Applying t1 ..."), "{}", r.out);
    assert!(r.out.contains("Reverted t1."), "{}", r.out);
    assert!(r.err.contains("refused"), "{}", r.err);
}

#[test]
fn reverted_is_not_claimed_when_the_revert_failed() {
    let d = TempDir::new();
    let fake = Fake::new(script_with(9.0));
    let (mut sw, _) = RecSwitch::new();
    sw.fail_revert = Some("pipe closed".to_string());
    let r = run_flow(
        &args(&fake, &d.results(), 3),
        &mut sw,
        images(FORTNITE_RUNNING),
        ok_agent,
    );
    assert_eq!(r.code, 1);
    assert!(r.out.contains("Applying t1 ..."), "{}", r.out);
    assert!(!r.out.contains("Reverted"), "{}", r.out);
}

#[test]
fn baseline_failure_prints_the_note_but_never_applying() {
    let d = TempDir::new();
    let fake = Fake::new(|_: &str| Err(PresentMonError::NoData));
    let (mut sw, _) = RecSwitch::new();
    let r = run_flow(
        &args(&fake, &d.results(), 3),
        &mut sw,
        images(FORTNITE_RUNNING),
        ok_agent,
    );
    assert_eq!(r.code, 1);
    assert!(r.out.contains(NOTE), "{}", r.out);
    assert!(
        !r.out.contains("Applying") && !r.out.contains("Reverted"),
        "{}",
        r.out
    );
}
