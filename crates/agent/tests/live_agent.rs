//! Live test: the agent answers over a real named pipe. Ignored by default
//! and a no-op unless `P0UND_LIVE=1`. It uses `FakeSystem`, temp dirs passed
//! through `AgentDeps` (no environment changes) and a uniquely named pipe
//! (`\\.\pipe\p0und-test-<pid>-agent`) that vanishes with its handles.

use std::io;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use p0und_agent::{run_smoke, Agent, AgentDeps};
use p0und_core::devmode::ProcInfo;
use p0und_core::engine::Engine;
use p0und_core::game::Game;
use p0und_core::ipc::{decode, encode, Request, Response, StatusInfo};
use p0und_core::journal::{Journal, Scope};
use p0und_core::session::Profile;
use p0und_core::state::{FakeSystem, Hive, StateKey};
use p0und_core::tweak::{Cadence, Evidence, Risk, TweakSpec};
use p0und_win::pipe::{connect, PipeConn, PipeServer};

fn live() -> bool {
    std::env::var("P0UND_LIVE").as_deref() == Ok("1")
}

const WAIT_MS: u32 = 5_000;

fn accept_bounded(server: &mut PipeServer) -> PipeConn {
    let deadline = Instant::now() + Duration::from_millis(WAIT_MS.into());
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(!left.is_zero(), "timed out waiting for client");
        if let Some(c) = server
            .accept_timeout(left.as_millis().max(1) as u32)
            .unwrap()
        {
            return c;
        }
    }
}

fn recv_bounded(conn: &mut PipeConn) -> Response {
    let line = conn
        .recv_line_timeout(WAIT_MS)
        .unwrap()
        .expect("timed out waiting for a reply");
    decode(&line).unwrap()
}

#[test]
#[ignore = "live: creates a named pipe; run with P0UND_LIVE=1"]
fn status_over_a_real_pipe_and_bad_lines_do_not_kill_the_connection() {
    if !live() {
        return;
    }
    let root: PathBuf = std::env::temp_dir().join(format!(
        "p0und-agent-live-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let deps = AgentDeps::new(
        FakeSystem::new(),
        root.join("journal"),
        root.join("profiles"),
        Box::new(|| -> io::Result<_> { Ok(Vec::new()) }),
    );
    let mut agent = Agent::start(deps).unwrap();

    let pipe = format!(r"\\.\pipe\p0und-test-{}-agent", std::process::id());
    let mut server = PipeServer::bind(&pipe).unwrap();

    let client = thread::spawn({
        let pipe = pipe.clone();
        move || {
            let mut c = connect(&pipe).unwrap();
            c.send_line("this is not json").unwrap();
            let bad = recv_bounded(&mut c);
            c.send_line(&encode(&Request::Status)).unwrap();
            let status = recv_bounded(&mut c);
            (bad, status)
            // Dropping `c` closes the pipe; the server returns.
        }
    });

    let mut conn = accept_bounded(&mut server);
    let t0 = Instant::now();
    agent.serve_connection(&mut conn);
    assert!(t0.elapsed() < Duration::from_secs(6), "{:?}", t0.elapsed());

    let (bad, status) = client.join().unwrap();
    assert!(
        matches!(bad, Response::Error(ref m) if m.contains("malformed")),
        "{bad:?}"
    );
    assert_eq!(
        status,
        Response::Status(StatusInfo {
            agent_version: env!("CARGO_PKG_VERSION").to_string(),
            active_game: None,
            pending_entries: 0,
            ..Default::default()
        })
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "live: creates a named pipe; run with P0UND_LIVE=1"]
fn a_silent_client_is_dropped_after_about_a_second() {
    if !live() {
        return;
    }
    let root: PathBuf =
        std::env::temp_dir().join(format!("p0und-agent-live-silent-{}", std::process::id()));
    let mut agent = Agent::start(AgentDeps::new(
        FakeSystem::new(),
        root.join("journal"),
        root.join("profiles"),
        Box::new(|| -> io::Result<_> { Ok(Vec::new()) }),
    ))
    .unwrap();
    let pipe = format!(r"\\.\pipe\p0und-test-{}-silent", std::process::id());
    let mut server = PipeServer::bind(&pipe).unwrap();
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let client = thread::spawn({
        let pipe = pipe.clone();
        move || {
            let c = connect(&pipe).unwrap();
            // Hold the connection open, saying nothing, until told to stop.
            let _ = rx.recv_timeout(Duration::from_secs(10));
            drop(c);
        }
    });
    let mut conn = accept_bounded(&mut server);
    let t0 = Instant::now();
    agent.serve_connection(&mut conn);
    let took = t0.elapsed();
    let _ = tx.send(());
    client.join().unwrap();
    assert!(
        took >= Duration::from_millis(900) && took < Duration::from_secs(3),
        "{took:?}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

// ------------------------------------------------------------------ smoke

fn temp_root(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "p0und-smoke-live-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn reg(name: &str) -> StateKey {
    StateKey::Registry {
        hive: Hive::Hkcu,
        path: "Software\\p0und-test".to_string(),
        name: name.to_string(),
    }
}

fn ta() -> TweakSpec {
    TweakSpec {
        id: "ta",
        title: "test tweak",
        risk: Risk::None,
        evidence: Evidence::Proven,
        cadence: Cadence::PerSession,
        sets: vec![(reg("a"), "a1".to_string())],
        needs_reboot: false,
        source: "test",
        default_enabled: false,
        requires: vec![],
    }
}

/// A journal in `dir` with one pending Fortnite session entry for "ta".
fn journal_with_pending_session(dir: &std::path::Path) {
    let mut sys = FakeSystem::new().with(reg("a"), "a0");
    let mut j = Journal::open(dir).unwrap();
    Engine::new(&mut sys, &mut j)
        .apply(
            &ta(),
            Scope::Session {
                game: Game::Fortnite,
            },
        )
        .unwrap();
}

#[test]
#[ignore = "live: creates a named pipe; run with P0UND_LIVE=1"]
fn smoke_next_to_a_running_agent_asks_it_and_leaves_the_journal_alone() {
    if !live() {
        return;
    }
    let root = temp_root("running");
    let journal_dir = root.join("journal");
    journal_with_pending_session(&journal_dir);
    let journal_file = journal_dir.join("journal.jsonl");
    let before = std::fs::read(&journal_file).unwrap();

    // A "running agent": owns the pipe and answers one Status.
    let pipe = format!(r"\\.\pipe\p0und-test-{}-smoke-running", std::process::id());
    let mut server = PipeServer::bind(&pipe).unwrap();
    let agent_thread = thread::spawn(move || {
        let mut conn = accept_bounded(&mut server);
        let line = conn.recv_line_timeout(WAIT_MS).unwrap().unwrap();
        assert_eq!(decode::<Request>(&line).unwrap(), Request::Status);
        conn.send_line(&encode(&Response::Status(StatusInfo {
            agent_version: "9.9.9".into(),
            active_game: Some(Game::Fortnite),
            pending_entries: 1,
            ..Default::default()
        })))
        .unwrap();
        // Keep the pipe owned until the client has read the reply.
        let _ = conn.recv_line_timeout(WAIT_MS);
    });

    let mut out = Vec::new();
    let code = run_smoke(
        &pipe,
        || -> io::Result<AgentDeps<FakeSystem>> {
            panic!("smoke must not build an agent while another one runs")
        },
        &mut out,
    );
    agent_thread.join().unwrap();
    let out = String::from_utf8(out).unwrap();
    assert_eq!(code, 0);
    assert!(out.contains(r#""agent_version":"9.9.9""#), "{out}");
    assert!(out.contains(r#""active_game":"fortnite""#), "{out}");
    assert_eq!(
        std::fs::read(&journal_file).unwrap(),
        before,
        "journal untouched"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "live: creates a named pipe; run with P0UND_LIVE=1"]
fn smoke_next_to_a_silent_agent_reports_status_unavailable() {
    if !live() {
        return;
    }
    let pipe = format!(r"\\.\pipe\p0und-test-{}-smoke-silent", std::process::id());
    let _server = PipeServer::bind(&pipe).unwrap(); // owns the name, never answers
    let mut out = Vec::new();
    let code = run_smoke(
        &pipe,
        || -> io::Result<AgentDeps<FakeSystem>> { panic!("must not build an agent") },
        &mut out,
    );
    assert_eq!(code, 0);
    assert_eq!(
        String::from_utf8(out).unwrap().trim(),
        "agent running (status unavailable)"
    );
}

#[test]
#[ignore = "live: creates a named pipe; run with P0UND_LIVE=1"]
fn smoke_without_an_agent_recovers_polls_prints_and_leaves_nothing_applied() {
    if !live() {
        return;
    }
    let root = temp_root("alone");
    let journal_dir = root.join("journal");
    journal_with_pending_session(&journal_dir);
    let pipe = format!(r"\\.\pipe\p0und-test-{}-smoke-alone", std::process::id());
    let (jd, pd) = (journal_dir.clone(), root.join("profiles"));
    let mut out = Vec::new();
    let code = run_smoke(
        &pipe,
        move || {
            let mut deps = AgentDeps::new(
                FakeSystem::new().with(reg("a"), "a1"),
                jd,
                pd,
                Box::new(|| {
                    Ok(vec![ProcInfo {
                        pid: 4242,
                        ppid: 1,
                        image: "FortniteClient-Win64-Shipping.exe".into(),
                    }])
                }),
            );
            deps.specs = vec![ta()];
            let mut pr = Profile::new(Game::Fortnite);
            pr.tweak_ids = vec!["ta".into()];
            deps.profiles = vec![pr];
            Ok(deps)
        },
        &mut out,
    );
    assert_eq!(code, 0);
    let out = String::from_utf8(out).unwrap();
    let status: Response = decode(out.trim()).unwrap();
    assert_eq!(
        status,
        Response::Status(StatusInfo {
            agent_version: env!("CARGO_PKG_VERSION").to_string(),
            active_game: Some(Game::Fortnite),
            pending_entries: 1,
            ..Default::default()
        }),
        "the poll saw the game and applied its profile"
    );
    assert!(
        Journal::open(&journal_dir).unwrap().pending().is_empty(),
        "smoke left nothing applied"
    );
    // The pipe guard was released: the name can be bound again.
    drop(PipeServer::bind(&pipe).unwrap());
    let _ = std::fs::remove_dir_all(&root);
}
