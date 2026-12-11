//! Live test for the foreground watcher. Ignored by default and a no-op unless
//! `P0UND_LIVE=1`. It touches no display state, no registry and no other
//! process: it installs the hook, checks the one-time event for the window
//! that is in front now, and stops the watcher.
//!
//! Provoking a real foreground change from a test (creating and activating a
//! window of the test's own process) is brittle: Windows refuses
//! `SetForegroundWindow` from a background process, and the hook skips the
//! test's own process anyway. So a later change is not asserted; the
//! automated part is start, the initial event, stop and the thread joining.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use p0und_win::foreground::ForegroundWatcher;
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

fn live() -> bool {
    std::env::var("P0UND_LIVE").as_deref() == Ok("1")
}

#[test]
#[ignore = "live: installs a WinEvent hook; run with P0UND_LIVE=1"]
fn watcher_starts_reports_the_front_window_and_stops() {
    if !live() {
        return;
    }
    let front_pid = {
        let mut pid = 0u32;
        // SAFETY: plain queries.
        unsafe { GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut pid)) };
        pid
    };

    let (tx, rx) = mpsc::channel();
    let watcher = ForegroundWatcher::start(tx).expect("hook installs");

    if front_pid != 0 {
        // The initial event, or a change that happened meanwhile: one event
        // must arrive within 3 s.
        let ev = rx
            .recv_timeout(Duration::from_secs(3))
            .expect("no foreground event within 3 s");
        assert_ne!(ev.pid, 0);
    } else {
        eprintln!("no foreground window (locked session?); only start/stop checked");
    }

    // Stop must return promptly (the thread joined) and close the channel.
    let t = Instant::now();
    watcher.stop();
    assert!(
        t.elapsed() < Duration::from_secs(3),
        "stop took {:?}",
        t.elapsed()
    );
    // Drain what arrived; then the sender must be gone (thread ended).
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) | Ok(_) => {
                assert!(Instant::now() < deadline, "channel still open after stop");
            }
        }
    }
}

#[test]
#[ignore = "live: installs a WinEvent hook; run with P0UND_LIVE=1"]
fn dropping_the_watcher_twice_over_start_stop_cycles_is_clean() {
    if !live() {
        return;
    }
    for _ in 0..5 {
        let (tx, _rx) = mpsc::channel();
        let w = ForegroundWatcher::start(tx).expect("hook installs");
        drop(w);
    }
}
