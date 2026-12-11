//! Agent logic against `FakeSystem`: crash recovery at start, game start and
//! stop through scripted process snapshots, IPC requests and the loop.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

use std::time::{Duration, Instant};

use p0und_agent::{
    append_log, run_agent_loop, run_supervised, Agent, AgentDeps, Event, LoopExit, ACTIVE_POLL_MS,
    IDLE_POLL_MS, LOG_FILE, LOG_OLD_FILE, LOG_ROTATE_BYTES, MIN_POLL_MS,
};
use p0und_core::devmode::ProcInfo;
use p0und_core::engine::Engine;
use p0und_core::game::Game;
use p0und_core::ipc::{decode, encode, Request, Response, StatusInfo};
use p0und_core::journal::{Journal, Scope};
use p0und_core::session::{GameEvent, Profile};
use p0und_core::state::{FakeSystem, Hive, StateKey};
use p0und_core::tweak::{Cadence, Evidence, Risk, TweakSpec};
use p0und_win::tray::TrayCommand;

// ------------------------------------------------------------- fixtures

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        static N: AtomicU32 = AtomicU32::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let p = std::env::temp_dir().join(format!(
            "p0und-agent-it-{}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst),
            nanos
        ));
        std::fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }
    fn path(&self) -> &Path {
        &self.0
    }
    fn journal(&self) -> PathBuf {
        self.0.join("journal")
    }
    fn profiles(&self) -> PathBuf {
        self.0.join("profiles")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn reg(name: &str) -> StateKey {
    StateKey::Registry {
        hive: Hive::Hkcu,
        path: "Software\\p0und-test".to_string(),
        name: name.to_string(),
    }
}

fn spec(id: &'static str, cadence: Cadence, sets: Vec<(StateKey, &str)>) -> TweakSpec {
    TweakSpec {
        id,
        title: "test tweak",
        risk: Risk::None,
        evidence: Evidence::Proven,
        cadence,
        sets: sets.into_iter().map(|(k, v)| (k, v.to_string())).collect(),
        needs_reboot: false,
        source: "test",
        default_enabled: false,
        requires: vec![],
    }
}

fn profile(game: Game, ids: &[&str]) -> Profile {
    let mut pr = Profile::new(game);
    pr.tweak_ids = ids.iter().map(|s| s.to_string()).collect();
    pr
}

const FN_EXE: &str = "FortniteClient-Win64-Shipping.exe";

/// Scripted process source: what the next `procs()` call returns, plus a
/// call counter. `None` means the snapshot fails.
#[derive(Clone, Default)]
struct Script {
    next: Arc<Mutex<Option<Vec<ProcInfo>>>>,
    calls: Arc<AtomicUsize>,
}

impl Script {
    fn new() -> Script {
        let s = Script::default();
        s.absent();
        s
    }
    fn set(&self, v: Option<Vec<ProcInfo>>) {
        *self.next.lock().unwrap() = v;
    }
    fn fortnite(&self) {
        self.set(Some(vec![
            ProcInfo {
                pid: 4,
                ppid: 0,
                image: "System".into(),
            },
            ProcInfo {
                pid: 4242,
                ppid: 1,
                image: FN_EXE.into(),
            },
        ]));
    }
    fn absent(&self) {
        self.set(Some(vec![ProcInfo {
            pid: 4,
            ppid: 0,
            image: "System".into(),
        }]));
    }
    fn error(&self) {
        self.set(None);
    }
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
    fn source(&self) -> Box<dyn FnMut() -> io::Result<Vec<ProcInfo>> + Send> {
        let s = self.clone();
        Box::new(move || {
            s.calls.fetch_add(1, Ordering::SeqCst);
            s.next
                .lock()
                .unwrap()
                .clone()
                .ok_or_else(|| io::Error::other("injected snapshot failure"))
        })
    }
}

fn deps(d: &TempDir, sys: FakeSystem, script: &Script) -> AgentDeps<FakeSystem> {
    AgentDeps::new(sys, d.journal(), d.profiles(), script.source())
}

/// Agent with one per-session tweak "ta" (a: a0 -> a1) in Fortnite's profile.
fn fortnite_agent(d: &TempDir, script: &Script) -> Agent<FakeSystem> {
    let mut deps = deps(d, FakeSystem::new().with(reg("a"), "a0"), script);
    deps.specs = vec![spec("ta", Cadence::PerSession, vec![(reg("a"), "a1")])];
    deps.profiles = vec![profile(Game::Fortnite, &["ta"])];
    Agent::start(deps).unwrap()
}

fn val(a: &Agent<FakeSystem>, name: &str) -> Option<String> {
    a.session().sys().get(&reg(name)).cloned()
}

fn pending(a: &Agent<FakeSystem>) -> usize {
    a.session().journal().pending().len()
}

/// Journal one entry in `dir` as if a previous agent run had applied it.
fn journal_entry(dir: &Path, sys: &mut FakeSystem, t: &TweakSpec, scope: Scope) {
    let mut j = Journal::open(dir).unwrap();
    Engine::new(sys, &mut j).apply(t, scope).unwrap();
}

// ------------------------------------------------- brief: four scenarios

#[test]
fn a_pending_session_entry_is_reverted_by_start_before_first_poll() {
    let d = TempDir::new();
    let script = Script::new();
    // A previous run applied "ta" for Fortnite and a Standing tweak, then
    // crashed. The machine still holds the applied values.
    let mut sys = FakeSystem::new().with(reg("a"), "a0").with(reg("s"), "s0");
    journal_entry(
        &d.journal(),
        &mut sys,
        &spec("ta", Cadence::PerSession, vec![(reg("a"), "a1")]),
        Scope::Session {
            game: Game::Fortnite,
        },
    );
    journal_entry(
        &d.journal(),
        &mut sys,
        &spec("ts", Cadence::Standing, vec![(reg("s"), "s1")]),
        Scope::Standing,
    );
    assert_eq!(sys.get(&reg("a")).map(String::as_str), Some("a1"));

    let agent = Agent::start(deps(&d, sys, &script)).unwrap();
    assert_eq!(script.calls(), 0, "no poll before recovery is done");
    assert_eq!(agent.recovered().reverted, 1, "{:?}", agent.recovered());
    assert!(agent.recovered().failed.is_empty());
    assert_eq!(val(&agent, "a").as_deref(), Some("a0"));
    assert_eq!(val(&agent, "s").as_deref(), Some("s1"), "standing kept");
    assert_eq!(pending(&agent), 1);
    assert_eq!(agent.session().active(), None);
}

#[test]
fn b_game_start_applies_and_two_absent_polls_revert() {
    let d = TempDir::new();
    let script = Script::new();
    let mut agent = fortnite_agent(&d, &script);

    script.fortnite();
    assert_eq!(agent.poll_once(), vec![GameEvent::Started(Game::Fortnite)]);
    assert_eq!(val(&agent, "a").as_deref(), Some("a1"));
    assert_eq!(pending(&agent), 1);

    script.absent();
    assert!(
        agent.poll_once().is_empty(),
        "one absent poll is not a stop"
    );
    assert_eq!(val(&agent, "a").as_deref(), Some("a1"));
    assert_eq!(agent.poll_once(), vec![GameEvent::Stopped(Game::Fortnite)]);
    assert_eq!(val(&agent, "a").as_deref(), Some("a0"));
    assert_eq!(pending(&agent), 0);
    assert_eq!(agent.session().active(), None);
}

#[test]
fn c_quick_restarts_end_with_one_active_session_and_no_revert() {
    let d = TempDir::new();
    let script = Script::new();
    let mut agent = fortnite_agent(&d, &script);

    let mut events = Vec::new();
    for present in [true, false, true, false, true] {
        if present {
            script.fortnite();
        } else {
            script.absent();
        }
        events.extend(agent.poll_once());
    }
    assert_eq!(events, vec![GameEvent::Started(Game::Fortnite)]);
    assert_eq!(agent.session().active_games(), vec![Game::Fortnite]);
    assert_eq!(pending(&agent), 1, "applied exactly once");
    assert_eq!(
        agent.session().sys().writes(),
        1,
        "no double apply, no revert"
    );
    assert_eq!(val(&agent, "a").as_deref(), Some("a1"));
}

#[test]
fn d_revert_all_request_reverts_session_and_standing() {
    let d = TempDir::new();
    let script = Script::new();
    let mut sys = FakeSystem::new().with(reg("a"), "a0").with(reg("s"), "s0");
    journal_entry(
        &d.journal(),
        &mut sys,
        &spec("ts", Cadence::Standing, vec![(reg("s"), "s1")]),
        Scope::Standing,
    );
    let mut deps = deps(&d, sys, &script);
    deps.specs = vec![spec("ta", Cadence::PerSession, vec![(reg("a"), "a1")])];
    deps.profiles = vec![profile(Game::Fortnite, &["ta"])];
    let mut agent = Agent::start(deps).unwrap();

    script.fortnite();
    agent.poll_once();
    assert_eq!(pending(&agent), 2);

    assert_eq!(agent.handle_request(Request::RevertAll), Response::Ok);
    assert_eq!(val(&agent, "a").as_deref(), Some("a0"));
    assert_eq!(val(&agent, "s").as_deref(), Some("s0"));
    assert_eq!(pending(&agent), 0);
    // The game keeps running untweaked; nothing is re-applied while it runs.
    assert!(agent.poll_once().is_empty());
    assert_eq!(val(&agent, "a").as_deref(), Some("a0"));
    assert_eq!(agent.session().active(), Some(Game::Fortnite));
}

// ------------------------------------------------------------- the rest

#[test]
fn snapshot_errors_never_revert_and_are_counted() {
    let d = TempDir::new();
    let script = Script::new();
    let mut agent = fortnite_agent(&d, &script);

    script.fortnite();
    agent.poll_once();
    script.error();
    for _ in 0..5 {
        assert!(agent.poll_once().is_empty());
    }
    assert_eq!(agent.snapshot_errors(), 5);
    assert_eq!(val(&agent, "a").as_deref(), Some("a1"), "not reverted");
    assert_eq!(agent.session().active(), Some(Game::Fortnite));

    // Errors are not "absent": one real absent poll after them is still not
    // a stop.
    script.absent();
    assert!(agent.poll_once().is_empty());
    script.fortnite();
    assert!(agent.poll_once().is_empty(), "no second Started");
    assert_eq!(agent.session().sys().writes(), 1);
}

#[test]
fn snapshot_error_between_absent_polls_does_not_complete_a_stop() {
    let d = TempDir::new();
    let script = Script::new();
    let mut agent = fortnite_agent(&d, &script);
    script.fortnite();
    agent.poll_once();
    script.absent();
    agent.poll_once();
    script.error();
    agent.poll_once();
    assert_eq!(val(&agent, "a").as_deref(), Some("a1"));
    script.absent();
    assert_eq!(
        agent.poll_once(),
        vec![GameEvent::Stopped(Game::Fortnite)],
        "only the second real absent poll stops"
    );
    assert_eq!(val(&agent, "a").as_deref(), Some("a0"));
}

#[test]
fn status_reports_version_active_game_and_pending_count() {
    let d = TempDir::new();
    let script = Script::new();
    let mut agent = fortnite_agent(&d, &script);
    assert_eq!(
        agent.handle_request(Request::Status),
        Response::Status(StatusInfo {
            agent_version: env!("CARGO_PKG_VERSION").to_string(),
            active_game: None,
            pending_entries: 0,
            capabilities: caps(),
            idle_mode: "etw".to_string(),
            ..Default::default()
        })
    );
    script.fortnite();
    agent.poll_once();
    assert_eq!(
        agent.handle_request(Request::Status),
        Response::Status(StatusInfo {
            agent_version: env!("CARGO_PKG_VERSION").to_string(),
            active_game: Some(Game::Fortnite),
            pending_entries: 1,
            capabilities: caps(),
            idle_mode: "etw".to_string(),
            active_tweaks: vec!["ta".to_string()],
            ..Default::default()
        })
    );
}

#[test]
fn status_says_so_when_the_process_source_is_the_polling_fallback() {
    let d = TempDir::new();
    let script = Script::new();
    let mut agent = fortnite_agent(&d, &script);
    match agent.handle_request(Request::Status) {
        Response::Status(s) => {
            assert_eq!(s.idle_mode, "etw");
            assert!(!s.idle_over_budget);
        }
        other => panic!("{other:?}"),
    }
    agent
        .polling_fallback_flag()
        .store(true, std::sync::atomic::Ordering::Relaxed);
    match agent.handle_request(Request::Status) {
        Response::Status(s) => {
            assert_eq!(s.idle_mode, "polling");
            assert!(s.idle_over_budget);
        }
        other => panic!("{other:?}"),
    }
}

/// An agent without controllers: only the request handling flags are on.
fn caps() -> p0und_core::ipc::Capabilities {
    p0und_core::ipc::Capabilities {
        bench_tweak: true,
        standing_apply: true,
        ..Default::default()
    }
}

#[test]
fn set_profile_persists_and_applies_on_next_game_start() {
    let d = TempDir::new();
    let script = Script::new();
    let mut deps = deps(&d, FakeSystem::new().with(reg("v"), "v0"), &script);
    deps.specs = vec![spec("tv", Cadence::PerSession, vec![(reg("v"), "v1")])];
    let mut agent = Agent::start(deps).unwrap();

    let pr = profile(Game::Fortnite, &["tv"]);
    assert_eq!(
        agent.handle_request(Request::SetProfile(pr.clone())),
        Response::Ok
    );
    assert_eq!(
        Profile::load(&d.profiles(), Game::Fortnite).unwrap(),
        Some(pr)
    );

    script.fortnite();
    agent.poll_once();
    assert_eq!(val(&agent, "v").as_deref(), Some("v1"));
    script.absent();
    agent.poll_once();
    agent.poll_once();
    assert_eq!(val(&agent, "v").as_deref(), Some("v0"));
}

#[test]
fn set_profile_that_cannot_be_saved_is_an_error_and_changes_nothing() {
    let d = TempDir::new();
    let script = Script::new();
    // The profiles "directory" is a file, so saving fails.
    std::fs::write(d.profiles(), b"not a dir").unwrap();
    let mut deps = deps(&d, FakeSystem::new().with(reg("v"), "v0"), &script);
    deps.specs = vec![spec("tv", Cadence::PerSession, vec![(reg("v"), "v1")])];
    let mut agent = Agent::start(deps).unwrap();

    let r = agent.handle_request(Request::SetProfile(profile(Game::Fortnite, &["tv"])));
    assert!(matches!(r, Response::Error(_)), "{r:?}");
    script.fortnite();
    agent.poll_once();
    assert_eq!(
        val(&agent, "v").as_deref(),
        Some("v0"),
        "profile not in effect"
    );
}

#[test]
fn apply_failure_on_start_does_not_stop_the_agent_and_exit_reverts() {
    let d = TempDir::new();
    let script = Script::new();
    let mut deps = deps(
        &d,
        FakeSystem::new().with(reg("a"), "a0").with(reg("b"), "b0"),
        &script,
    );
    deps.specs = vec![
        spec("ta", Cadence::PerSession, vec![(reg("a"), "a1")]),
        spec("tb", Cadence::PerSession, vec![(reg("b"), "b1")]),
    ];
    deps.profiles = vec![profile(Game::Fortnite, &["ta", "tb"])];
    let mut agent = Agent::start(deps).unwrap();
    // First write succeeds, the second fails.
    agent.session_mut().sys_mut().fail_write_after(1);

    script.fortnite();
    assert_eq!(agent.poll_once(), vec![GameEvent::Started(Game::Fortnite)]);
    assert_eq!(val(&agent, "a").as_deref(), Some("a1"));
    assert_eq!(val(&agent, "b").as_deref(), Some("b0"));
    // The failed tweak's journal entry was undone at once (Task 36 applier);
    // only the tweak that worked stays pending until the game exits.
    assert_eq!(pending(&agent), 1);
    assert!(
        agent.notices().iter().any(|n| n.contains("tb failed")),
        "{:?}",
        agent.notices()
    );
    assert_eq!(agent.session().active(), Some(Game::Fortnite));

    // The agent keeps polling.
    assert!(agent.poll_once().is_empty());
    script.absent();
    agent.poll_once();
    assert_eq!(agent.poll_once(), vec![GameEvent::Stopped(Game::Fortnite)]);
    assert_eq!(val(&agent, "a").as_deref(), Some("a0"));
    assert_eq!(val(&agent, "b").as_deref(), Some("b0"));
    assert_eq!(pending(&agent), 0);
}

#[test]
fn revert_all_with_a_failure_is_an_error_listing_it() {
    let d = TempDir::new();
    let script = Script::new();
    let mut agent = fortnite_agent(&d, &script);
    script.fortnite();
    agent.poll_once();
    agent.session_mut().sys_mut().fail_next_write();
    match agent.handle_request(Request::RevertAll) {
        Response::Error(msg) => assert!(msg.contains("1 failed"), "{msg}"),
        other => panic!("expected an error, got {other:?}"),
    }
    assert_eq!(pending(&agent), 1, "failed entry stays pending");
    // A retry succeeds.
    assert_eq!(agent.handle_request(Request::RevertAll), Response::Ok);
    assert_eq!(val(&agent, "a").as_deref(), Some("a0"));
}

#[test]
fn poll_interval_is_eight_seconds_idle_and_five_in_game() {
    let d = TempDir::new();
    let script = Script::new();
    let mut agent = fortnite_agent(&d, &script);
    assert_eq!(IDLE_POLL_MS, 8000);
    assert_eq!(ACTIVE_POLL_MS, 5000);
    assert_eq!(agent.poll_interval().as_millis(), 8000);
    script.fortnite();
    agent.poll_once();
    assert_eq!(agent.poll_interval().as_millis(), 5000);
    script.absent();
    agent.poll_once();
    assert_eq!(agent.poll_interval().as_millis(), 5000, "still active");
    agent.poll_once();
    assert_eq!(agent.poll_interval().as_millis(), 8000);
}

#[test]
fn poll_interval_overrides_have_a_two_second_floor() {
    let d = TempDir::new();
    let script = Script::new();
    let mut dp = deps(&d, FakeSystem::new(), &script);
    dp.idle_poll_ms = 10_000;
    dp.active_poll_ms = 100;
    let mut agent = Agent::start(dp).unwrap();
    assert_eq!(agent.poll_interval().as_millis(), 10_000);
    script.fortnite();
    agent.poll_once();
    assert_eq!(agent.poll_interval().as_millis(), u128::from(MIN_POLL_MS));

    let d2 = TempDir::new();
    let mut dp = deps(&d2, FakeSystem::new(), &script);
    dp.idle_poll_ms = 0;
    let agent = Agent::start(dp).unwrap();
    assert_eq!(agent.poll_interval().as_millis(), 2000);
}

// ---------------------------------------------------------------- lines

fn response(line: &str) -> Response {
    decode(line).unwrap()
}

#[test]
fn handle_line_answers_a_valid_request() {
    let d = TempDir::new();
    let script = Script::new();
    let mut agent = fortnite_agent(&d, &script);
    let out = agent.handle_line(&encode(&Request::Status));
    assert!(!out.contains('\n'));
    assert!(matches!(response(&out), Response::Status(_)), "{out}");
}

#[test]
fn handle_line_rejects_malformed_json() {
    let d = TempDir::new();
    let script = Script::new();
    let mut agent = fortnite_agent(&d, &script);
    for line in [
        "",
        "not json",
        "{\"type\":\"Nope\"}",
        "{\"type\":\"Status\"} x",
    ] {
        match response(&agent.handle_line(line)) {
            Response::Error(msg) => assert!(msg.contains("malformed"), "{line:?}: {msg}"),
            other => panic!("{line:?}: {other:?}"),
        }
    }
}

#[test]
fn handle_line_rejects_requests_that_fail_validation() {
    let d = TempDir::new();
    let script = Script::new();
    let mut agent = fortnite_agent(&d, &script);
    let mut bad = profile(Game::Fortnite, &["../../evil"]);
    bad.vibrance_percent = Some(50);
    let line = encode(&Request::SetProfile(bad));
    match response(&agent.handle_line(&line)) {
        Response::Error(msg) => assert!(msg.contains("invalid"), "{msg}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(
        Profile::load(&d.profiles(), Game::Fortnite).unwrap(),
        None,
        "nothing saved"
    );
}

// ----------------------------------------------------------------- loop

fn quit(tx: &mpsc::Sender<Event>) {
    tx.send(Event::Command(TrayCommand::Quit)).unwrap();
}

#[test]
fn loop_polls_then_handles_tray_commands_and_quits() {
    let d = TempDir::new();
    let script = Script::new();
    let mut agent = fortnite_agent(&d, &script);
    script.fortnite();
    let (tx, rx) = mpsc::channel();
    quit(&tx);
    let shutdown = AtomicBool::new(false);

    run_agent_loop(&mut agent, &shutdown, &rx);
    assert!(shutdown.load(Ordering::SeqCst));
    assert_eq!(script.calls(), 1, "exactly one poll before quitting");
    // Session tweaks are not left behind on a clean exit.
    assert_eq!(val(&agent, "a").as_deref(), Some("a0"));
    assert_eq!(pending(&agent), 0);
}

#[test]
fn loop_revert_all_command_reverts_standing_too() {
    let d = TempDir::new();
    let script = Script::new();
    let mut sys = FakeSystem::new().with(reg("s"), "s0");
    journal_entry(
        &d.journal(),
        &mut sys,
        &spec("ts", Cadence::Standing, vec![(reg("s"), "s1")]),
        Scope::Standing,
    );
    let mut agent = Agent::start(deps(&d, sys, &script)).unwrap();
    let (tx, rx) = mpsc::channel();
    tx.send(Event::Command(TrayCommand::RevertAll)).unwrap();
    tx.send(Event::Command(TrayCommand::OpenUi)).unwrap();
    quit(&tx);
    let shutdown = AtomicBool::new(false);
    run_agent_loop(&mut agent, &shutdown, &rx);
    assert_eq!(val(&agent, "s").as_deref(), Some("s0"));
    assert_eq!(pending(&agent), 0);
}

#[test]
fn loop_with_shutdown_already_set_does_not_poll_but_cleans_up() {
    let d = TempDir::new();
    let script = Script::new();
    let mut agent = fortnite_agent(&d, &script);
    script.fortnite();
    agent.poll_once();
    let (_tx, rx) = mpsc::channel();
    let shutdown = AtomicBool::new(true);
    run_agent_loop(&mut agent, &shutdown, &rx);
    assert_eq!(script.calls(), 1);
    assert_eq!(val(&agent, "a").as_deref(), Some("a0"));
}

#[test]
fn loop_wakes_only_for_events_or_the_poll_deadline() {
    // Events arriving between polls are handled at once and cause no extra
    // polls; the next poll happens at the deadline (2 s here).
    let d = TempDir::new();
    let script = Script::new();
    let mut dp = deps(&d, FakeSystem::new(), &script);
    dp.idle_poll_ms = 2000;
    let mut agent = Agent::start(dp).unwrap();
    let (tx, rx) = mpsc::channel();
    let shutdown = AtomicBool::new(false);
    let sender = std::thread::spawn(move || {
        for _ in 0..5 {
            std::thread::sleep(Duration::from_millis(50));
            tx.send(Event::Command(TrayCommand::OpenUi)).unwrap();
        }
        std::thread::sleep(Duration::from_millis(2300));
        quit(&tx);
    });
    let t0 = Instant::now();
    run_agent_loop(&mut agent, &shutdown, &rx);
    sender.join().unwrap();
    let took = t0.elapsed();
    assert!(took < Duration::from_secs(4), "{took:?}");
    assert_eq!(
        script.calls(),
        2,
        "one poll at start, one at the 2 s deadline"
    );
}

#[test]
fn loop_with_a_closed_channel_sleeps_to_the_deadline_without_spinning() {
    let d = TempDir::new();
    let script = Script::new();
    let mut dp = deps(&d, FakeSystem::new(), &script);
    dp.idle_poll_ms = 2000;
    let mut agent = Agent::start(dp).unwrap();
    let (tx, rx) = mpsc::channel::<Event>();
    drop(tx);
    let shutdown = Arc::new(AtomicBool::new(false));
    let flag = shutdown.clone();
    let setter = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        flag.store(true, Ordering::SeqCst);
    });
    let t0 = Instant::now();
    run_agent_loop(&mut agent, &shutdown, &rx);
    setter.join().unwrap();
    let took = t0.elapsed();
    assert!(
        took >= Duration::from_millis(1900) && took < Duration::from_secs(3),
        "{took:?}"
    );
    assert_eq!(script.calls(), 1, "no extra polls");
}

// ------------------------------------------------------------ supervision

#[test]
fn a_panicking_loop_is_caught_and_everything_is_reverted() {
    let d = TempDir::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let c = calls.clone();
    let procs: Box<dyn FnMut() -> io::Result<Vec<ProcInfo>> + Send> = Box::new(move || {
        if c.fetch_add(1, Ordering::SeqCst) + 1 >= 2 {
            panic!("injected snapshot panic");
        }
        Ok(vec![ProcInfo {
            pid: 4242,
            ppid: 1,
            image: FN_EXE.into(),
        }])
    });
    let mut dp = AgentDeps::new(
        FakeSystem::new().with(reg("a"), "a0"),
        d.journal(),
        d.profiles(),
        procs,
    );
    dp.specs = vec![spec("ta", Cadence::PerSession, vec![(reg("a"), "a1")])];
    dp.profiles = vec![profile(Game::Fortnite, &["ta"])];
    let mut agent = Agent::start(dp).unwrap();
    agent.poll_once(); // call 1: Fortnite starts, "ta" applied
    assert_eq!(pending(&agent), 1);

    let (_tx, rx) = mpsc::channel();
    let shutdown = AtomicBool::new(false);
    let exit = run_supervised(&mut agent, &shutdown, &rx); // call 2 panics
    match &exit {
        LoopExit::Panicked(msg) => assert!(msg.contains("injected snapshot panic"), "{msg}"),
        other => panic!("expected a panic exit, got {other:?}"),
    }
    assert_ne!(exit.exit_code(), 0);
    assert_eq!(pending(&agent), 0, "emergency revert ran");
    assert_eq!(val(&agent, "a").as_deref(), Some("a0"));
}

#[test]
fn supervised_clean_quit_is_exit_code_zero() {
    let d = TempDir::new();
    let script = Script::new();
    let mut agent = fortnite_agent(&d, &script);
    let (tx, rx) = mpsc::channel();
    quit(&tx);
    let shutdown = AtomicBool::new(false);
    let exit = run_supervised(&mut agent, &shutdown, &rx);
    assert_eq!(exit, LoopExit::Clean);
    assert_eq!(exit.exit_code(), 0);
}

#[test]
fn emergency_revert_reverts_session_and_standing() {
    let d = TempDir::new();
    let script = Script::new();
    let mut sys = FakeSystem::new().with(reg("s"), "s0").with(reg("a"), "a0");
    journal_entry(
        &d.journal(),
        &mut sys,
        &spec("ts", Cadence::Standing, vec![(reg("s"), "s1")]),
        Scope::Standing,
    );
    let mut dp = deps(&d, sys, &script);
    dp.specs = vec![spec("ta", Cadence::PerSession, vec![(reg("a"), "a1")])];
    dp.profiles = vec![profile(Game::Fortnite, &["ta"])];
    let mut agent = Agent::start(dp).unwrap();
    script.fortnite();
    agent.poll_once();
    let r = agent.emergency_revert();
    assert_eq!(r.reverted, 2, "{r:?}");
    assert_eq!(pending(&agent), 0);
}

// ------------------------------------------------- restart (review focus)

#[test]
fn real_restart_reverts_once_then_reapplies_once() {
    let d = TempDir::new();
    let script = Script::new();
    let mut dp = deps(
        &d,
        FakeSystem::new().with(reg("a"), "a0").with(reg("b"), "b0"),
        &script,
    );
    dp.specs = vec![spec(
        "tab",
        Cadence::PerSession,
        vec![(reg("a"), "a1"), (reg("b"), "b1")],
    )];
    dp.profiles = vec![profile(Game::Fortnite, &["tab"])];
    let mut agent = Agent::start(dp).unwrap();

    script.fortnite();
    assert_eq!(agent.poll_once(), vec![GameEvent::Started(Game::Fortnite)]);
    assert_eq!(agent.session().sys().writes(), 2);
    script.absent();
    assert!(agent.poll_once().is_empty());
    assert_eq!(
        agent.session().sys().writes(),
        2,
        "no revert after one absent poll"
    );
    assert_eq!(agent.poll_once(), vec![GameEvent::Stopped(Game::Fortnite)]);
    assert_eq!(agent.session().sys().writes(), 4, "one revert of both keys");
    assert_eq!(val(&agent, "a").as_deref(), Some("a0"));
    assert_eq!(val(&agent, "b").as_deref(), Some("b0"));
    assert_eq!(pending(&agent), 0);
    script.fortnite();
    assert_eq!(agent.poll_once(), vec![GameEvent::Started(Game::Fortnite)]);
    assert_eq!(agent.session().sys().writes(), 6, "one re-apply");
    assert_eq!(val(&agent, "a").as_deref(), Some("a1"));

    let keys: Vec<String> = agent
        .session()
        .journal()
        .pending()
        .iter()
        .map(|e| e.key.clone())
        .collect();
    assert_eq!(keys.len(), 2, "one pending entry per applied key: {keys:?}");
    assert_ne!(keys[0], keys[1]);
}

// ------------------------------------------------------------------ log

#[test]
fn log_appends_lines_and_rotates_at_the_limit() {
    let d = TempDir::new();
    let dir = d.path().join("logs");
    append_log(&dir, "first");
    append_log(&dir, "second");
    let text = std::fs::read_to_string(dir.join(LOG_FILE)).unwrap();
    assert!(text.lines().count() == 2 && text.contains("first") && text.contains("second"));

    std::fs::write(dir.join(LOG_FILE), vec![b'x'; LOG_ROTATE_BYTES as usize]).unwrap();
    append_log(&dir, "after rotation");
    assert_eq!(
        std::fs::metadata(dir.join(LOG_OLD_FILE)).unwrap().len(),
        LOG_ROTATE_BYTES
    );
    let text = std::fs::read_to_string(dir.join(LOG_FILE)).unwrap();
    assert_eq!(text.lines().count(), 1);
    assert!(text.contains("after rotation"));
}

#[test]
fn log_failures_are_ignored() {
    let d = TempDir::new();
    // The log "directory" is a file: appending must silently do nothing.
    let not_dir = d.path().join("file");
    std::fs::write(&not_dir, b"x").unwrap();
    append_log(&not_dir, "lost");
}

#[test]
fn agent_logs_start_and_game_events_to_its_log_dir() {
    let d = TempDir::new();
    let script = Script::new();
    let mut deps = deps(&d, FakeSystem::new().with(reg("a"), "a0"), &script);
    deps.specs = vec![spec("ta", Cadence::PerSession, vec![(reg("a"), "a1")])];
    deps.profiles = vec![profile(Game::Fortnite, &["ta"])];
    deps.log_dir = Some(d.path().join("logs"));
    let mut agent = Agent::start(deps).unwrap();
    script.fortnite();
    agent.poll_once();
    script.error();
    agent.poll_once();
    agent.poll_once();
    let text = std::fs::read_to_string(d.path().join("logs").join(LOG_FILE)).unwrap();
    assert!(text.contains("recovery"), "{text}");
    assert!(text.contains("fortnite started"), "{text}");
    assert_eq!(
        text.matches("snapshot failed").count(),
        1,
        "only the first of a run of errors is logged: {text}"
    );
}
