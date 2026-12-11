//! Live tests for the ETW process watcher. Ignored by default and a no-op
//! unless `P0UND_LIVE=1`. The watcher needs an elevated terminal (or
//! Performance Log Users membership); without it these tests check the
//! clean-failure path and print SKIPPED for the event path. They only
//! spawn a throwaway `cmd /c ping` child and observe it; no handle to any
//! process is opened.

use std::io;
use std::process::Command;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use p0und_win::etw::{os_error_code, session_exists, EtwError, ProcWatcher, SESSION_NAME};

fn live() -> bool {
    std::env::var("P0UND_LIVE").as_deref() == Ok("1")
}

/// Both tests use the one machine-wide `p0und-proc` session, and each
/// `start()` stops any existing one first, so they must never overlap
/// (the default test runner is parallel).
static SESSION_LOCK: Mutex<()> = Mutex::new(());

fn serialise() -> MutexGuard<'static, ()> {
    SESSION_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// `logman query -ets` lists the session (only visible when elevated).
fn logman_lists_session() -> bool {
    Command::new("logman")
        .args(["query", "-ets"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).contains(SESSION_NAME))
        .unwrap_or(false)
}

/// The session must not exist: ControlTraceW query says not found, or (when
/// not permitted to query) logman does not list it.
fn assert_session_gone() {
    match session_exists() {
        Ok(exists) => assert!(!exists, "session {SESSION_NAME} still exists"),
        Err(e) => {
            println!("session query not permitted ({e}); checking logman instead");
            assert!(!logman_lists_session(), "logman lists {SESSION_NAME}");
        }
    }
}

fn not_permitted(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::PermissionDenied
}

#[test]
#[ignore]
fn start_fails_cleanly_or_runs_and_stops_cleanly() {
    if !live() {
        return;
    }
    let _serial = serialise();
    match ProcWatcher::start() {
        Err(e) => {
            println!("ProcWatcher::start() -> Err: {e} (kind {:?})", e.kind());
            let code = os_error_code(&e).expect("the error carries the OS error code");
            assert_ne!(code, 0);
            if not_permitted(&e) {
                assert_eq!(code, 5, "ERROR_ACCESS_DENIED");
                let etw = e
                    .get_ref()
                    .and_then(|x| x.downcast_ref::<EtwError>())
                    .expect("an EtwError");
                // It failed at the first step that creates anything, so no
                // session, consumer or thread was ever made.
                assert_eq!(etw.stage, "StartTraceW");
            }
            assert_session_gone();
            println!("clean failure verified: no {SESSION_NAME} session left");
        }
        Ok(w) => {
            assert!(w.is_running());
            assert!(w.processes().len() > 5, "table seeded from a snapshot");
            drop(w);
            assert_session_gone();
            println!("started and dropped: session gone");
        }
    }
}

#[test]
#[ignore]
fn sees_a_child_process_start_and_stop() {
    if !live() {
        return;
    }
    let _serial = serialise();
    let w = match ProcWatcher::start() {
        Ok(w) => w,
        Err(e) if not_permitted(&e) => {
            println!(
                "SKIPPED: ETW session not permitted here ({e}); run from an elevated terminal"
            );
            return;
        }
        Err(e) => panic!("ProcWatcher::start failed: {e}"),
    };
    let me = std::process::id();
    let mut child = Command::new("cmd")
        .args(["/c", "ping", "-n", "3", "127.0.0.1"])
        .stdout(std::process::Stdio::null())
        .spawn()
        .expect("spawn cmd");
    let pid = child.id();

    let t0 = Instant::now();
    let seen = loop {
        if let Some(p) = w.processes().into_iter().find(|p| p.pid == pid) {
            break Some(p);
        }
        if t0.elapsed() > Duration::from_secs(3) {
            break None;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let seen = seen.expect("Started within 3 s");
    assert_eq!(seen.image.to_lowercase(), "cmd.exe");
    assert_eq!(seen.ppid, me);
    println!("start seen after {:?}: {seen:?}", t0.elapsed());

    child.wait().expect("wait for cmd");
    let t1 = Instant::now();
    loop {
        if !w.processes().iter().any(|p| p.pid == pid) {
            break;
        }
        assert!(t1.elapsed() < Duration::from_secs(6), "Stopped within 6 s");
        std::thread::sleep(Duration::from_millis(50));
    }
    println!(
        "stop seen after {:?}; lost events: {}",
        t1.elapsed(),
        w.lost_events()
    );
    assert!(w.is_running());
    drop(w);
    assert_session_gone();
}
