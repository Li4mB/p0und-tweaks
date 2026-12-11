//! Console Ctrl+C / Ctrl+Break / close handling for long-running CLI loops
//! (`p0und devload`), so they can stop their own children, clean up and
//! print a partial summary instead of dying mid-step.
//!
//! [`install_ctrl_c_flag`] registers a console control handler once per
//! process and returns a shared flag. The handler sets it for Ctrl+C,
//! Ctrl+Break and console close, and returns TRUE so the default handler
//! (which ends the process) does not run. For a close, Windows ends the
//! process when the handler returns, so the handler waits up to 4.5 s for
//! [`signal_cleanup_done`] before returning.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use windows::core::BOOL;
use windows::Win32::System::Console::{
    SetConsoleCtrlHandler, CTRL_BREAK_EVENT, CTRL_CLOSE_EVENT, CTRL_C_EVENT,
};

static FLAG: OnceLock<Arc<AtomicBool>> = OnceLock::new();
static INSTALLED: AtomicBool = AtomicBool::new(false);
static CLEANED_UP: AtomicBool = AtomicBool::new(false);

/// Longest a console-close event waits for [`signal_cleanup_done`].
const CLOSE_WAIT: Duration = Duration::from_millis(4500);

fn flag() -> &'static Arc<AtomicBool> {
    FLAG.get_or_init(|| Arc::new(AtomicBool::new(false)))
}

/// Install the handler (once per process) and return the flag it sets.
pub fn install_ctrl_c_flag() -> io::Result<Arc<AtomicBool>> {
    let f = flag().clone();
    if !INSTALLED.swap(true, Ordering::SeqCst) {
        // SAFETY: `handler` matches PHANDLER_ROUTINE and, being a plain
        // function, stays valid for the life of the process.
        if let Err(e) = unsafe { SetConsoleCtrlHandler(Some(handler), true) } {
            INSTALLED.store(false, Ordering::SeqCst);
            return Err(io::Error::other(e));
        }
    }
    Ok(f)
}

/// Tell a waiting console-close event that cleanup is finished.
pub fn signal_cleanup_done() {
    CLEANED_UP.store(true, Ordering::SeqCst);
}

/// What the handler does for `ctrl`; true if it was handled.
fn on_ctrl(ctrl: u32) -> bool {
    match ctrl {
        CTRL_C_EVENT | CTRL_BREAK_EVENT => {
            flag().store(true, Ordering::SeqCst);
            true
        }
        CTRL_CLOSE_EVENT => {
            flag().store(true, Ordering::SeqCst);
            let start = Instant::now();
            while !CLEANED_UP.load(Ordering::SeqCst) && start.elapsed() < CLOSE_WAIT {
                std::thread::sleep(Duration::from_millis(25));
            }
            true
        }
        _ => false,
    }
}

unsafe extern "system" fn handler(ctrl: u32) -> BOOL {
    BOOL::from(on_ctrl(ctrl))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ctrl_c_break_and_close_set_the_flag_others_are_passed_on() {
        let f = flag().clone();
        f.store(false, Ordering::SeqCst);
        assert!(!on_ctrl(5), "logoff is not ours");
        assert!(!on_ctrl(6), "shutdown is not ours");
        assert!(!f.load(Ordering::SeqCst));
        assert!(on_ctrl(CTRL_C_EVENT));
        assert!(f.load(Ordering::SeqCst));
        f.store(false, Ordering::SeqCst);
        assert!(on_ctrl(CTRL_BREAK_EVENT));
        assert!(f.load(Ordering::SeqCst));
        f.store(false, Ordering::SeqCst);
        signal_cleanup_done();
        let t = Instant::now();
        assert!(on_ctrl(CTRL_CLOSE_EVENT));
        assert!(t.elapsed() < Duration::from_secs(1), "cleanup already done");
        assert!(f.load(Ordering::SeqCst));
        f.store(false, Ordering::SeqCst);
    }

    #[test]
    fn install_returns_the_same_shared_flag() {
        let a = install_ctrl_c_flag().unwrap();
        let b = install_ctrl_c_flag().unwrap();
        assert!(Arc::ptr_eq(&a, &b));
    }
}
