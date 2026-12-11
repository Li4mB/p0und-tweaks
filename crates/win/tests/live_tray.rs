//! Live test for the tray. Ignored by default and a no-op unless
//! `P0UND_LIVE=1`. It shows the p0und tray icon for a moment, then posts
//! `WM_QUIT` to the tray thread and checks that `run_tray` returns.

use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use p0und_win::tray::{current_thread_id, post_quit, run_tray};

fn live() -> bool {
    std::env::var("P0UND_LIVE").as_deref() == Ok("1")
}

#[test]
#[ignore = "live: shows a tray icon; run with P0UND_LIVE=1"]
fn tray_starts_and_quits_on_wm_quit() {
    if !live() {
        return;
    }
    let (tid_tx, tid_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    thread::spawn(move || {
        tid_tx.send(current_thread_id()).unwrap();
        let r = run_tray(|_| {});
        let _ = done_tx.send(r);
    });
    let tid = tid_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    // Let the tray create its window and icon, then post WM_QUIT. Posting
    // fails until the thread has a message queue, so retry for a while.
    thread::sleep(Duration::from_millis(300));
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if post_quit(tid).is_ok() {
            break;
        }
        assert!(Instant::now() < deadline, "could not post WM_QUIT");
        thread::sleep(Duration::from_millis(50));
    }
    let r = done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("run_tray did not return after WM_QUIT");
    r.expect("run_tray returned an error");
}
