//! Foreground-window watcher.
//!
//! One dedicated thread installs an out-of-context WinEvent hook for
//! `EVENT_SYSTEM_FOREGROUND` and runs its own message loop. Out of context
//! means Windows queues the notification to THIS thread's message loop: no
//! code is loaded into any other process, and nothing is injected or hooked in
//! a game. The callback turns the window handle into a process id with
//! `GetWindowThreadProcessId` (a plain query on a window; no process handle is
//! opened) and sends a [`ForegroundEvent`] down the channel. Mapping the pid
//! to an image name is the caller's job, from its process table
//! (`p0und_core::vibrance::foreground_game`).
//!
//! Event driven only: no timer and no polling. The hook skips this process's
//! own windows (`WINEVENT_SKIPOWNPROCESS`). Once, right after the hook is
//! installed, one event for the window already in front is sent, so the
//! receiver does not have to wait for the next change to know the state.
//!
//! # Hook callback state
//!
//! A WinEvent callback is a bare `extern "system"` function with no user data.
//! The sender therefore lives in a THREAD-LOCAL of the hook thread. That is
//! sound for out-of-context hooks, whose callbacks only ever run on the
//! thread that installed the hook, inside its `GetMessageW`/dispatch calls.
//! It is set before the hook is installed and cleared after it is removed.

use std::cell::RefCell;
use std::io;
use std::sync::mpsc::{self, Sender};
use std::thread::{self, JoinHandle};

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetForegroundWindow, GetMessageW, GetWindowThreadProcessId, PeekMessageW,
    PostThreadMessageW, TranslateMessage, EVENT_SYSTEM_FOREGROUND, MSG, PM_NOREMOVE,
    WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_QUIT, WM_USER,
};

/// The window that came to the front belongs to this process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ForegroundEvent {
    pub pid: u32,
}

thread_local! {
    /// The channel of the hook thread (see the module docs).
    static SENDER: RefCell<Option<Sender<ForegroundEvent>>> = const { RefCell::new(None) };
}

/// Send `pid` to this thread's channel. Pid 0 (no real process) is dropped.
/// A closed channel is ignored: the receiver is gone, the watcher will be
/// stopped by its owner.
fn forward(pid: u32) {
    if pid == 0 {
        return;
    }
    SENDER.with(|s| {
        if let Some(tx) = s.borrow().as_ref() {
            let _ = tx.send(ForegroundEvent { pid });
        }
    });
}

/// The process id that owns `hwnd`, or 0 for no window.
fn pid_of_window(hwnd: HWND) -> u32 {
    if hwnd.0.is_null() {
        return 0;
    }
    let mut pid = 0u32;
    // SAFETY: plain query on a window handle; `pid` is a valid out pointer. A
    // stale handle just yields 0.
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    pid
}

unsafe extern "system" fn on_event(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    _event_thread: u32,
    _event_time: u32,
) {
    if event != EVENT_SYSTEM_FOREGROUND {
        return;
    }
    // A panic must not unwind into the system.
    let _ = std::panic::catch_unwind(|| forward(pid_of_window(hwnd)));
}

/// Owns the hook thread. Dropping (or [`stop`](Self::stop)) posts `WM_QUIT` to
/// it, which removes the hook and ends the thread, and waits for it.
pub struct ForegroundWatcher {
    thread_id: u32,
    handle: Option<JoinHandle<()>>,
}

impl ForegroundWatcher {
    /// Start the hook thread. Events go to `tx` until the watcher is stopped
    /// or dropped. Fails if the hook cannot be installed.
    pub fn start(tx: Sender<ForegroundEvent>) -> io::Result<ForegroundWatcher> {
        let (ready_tx, ready_rx) = mpsc::sync_channel::<io::Result<u32>>(1);
        let handle = thread::Builder::new()
            .name("p0und-foreground".to_string())
            .spawn(move || run(tx, ready_tx))?;
        match ready_rx.recv() {
            Ok(Ok(thread_id)) => Ok(ForegroundWatcher {
                thread_id,
                handle: Some(handle),
            }),
            Ok(Err(e)) => {
                let _ = handle.join();
                Err(e)
            }
            Err(_) => {
                let _ = handle.join();
                Err(io::Error::other(
                    "the foreground thread ended before it was ready",
                ))
            }
        }
    }

    /// Stop the watcher: remove the hook and join the thread.
    pub fn stop(self) {
        drop(self);
    }
}

impl Drop for ForegroundWatcher {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            // SAFETY: plain call. If the thread already ended the post fails,
            // which is fine: the join below returns at once.
            let _ = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
            let _ = handle.join();
        }
    }
}

/// The hook thread: queue, hook, message loop, unhook.
fn run(tx: Sender<ForegroundEvent>, ready: mpsc::SyncSender<io::Result<u32>>) {
    SENDER.with(|s| *s.borrow_mut() = Some(tx));

    // Make sure this thread has a message queue before `start` returns, so a
    // WM_QUIT posted right away is not lost.
    let mut msg = MSG::default();
    // SAFETY: `msg` is a valid MSG; PM_NOREMOVE only peeks (and creates the
    // queue).
    let _ = unsafe { PeekMessageW(&mut msg, None, WM_USER, WM_USER, PM_NOREMOVE) };

    // SAFETY: `on_event` has the WINEVENTPROC signature and lives for the
    // whole program. Out of context: delivered to this thread's message loop.
    let hook = unsafe {
        SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            None,
            Some(on_event),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        )
    };
    if hook.is_invalid() {
        let err = io::Error::last_os_error();
        SENDER.with(|s| *s.borrow_mut() = None);
        let _ = ready.send(Err(err));
        return;
    }
    // SAFETY: plain call.
    let thread_id = unsafe { GetCurrentThreadId() };
    let _ = ready.send(Ok(thread_id));

    // The window already in front (a one-time query, not polling).
    // SAFETY: plain call.
    forward(pid_of_window(unsafe { GetForegroundWindow() }));

    loop {
        // SAFETY: `msg` is a valid MSG to fill.
        let r = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        match r.0 {
            0 | -1 => break, // WM_QUIT, or a failing queue
            _ => {
                // SAFETY: `msg` was just filled by GetMessageW. Dispatching is
                // what runs `on_event`.
                unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        }
    }

    // SAFETY: `hook` came from SetWinEventHook on this thread.
    let _ = unsafe { UnhookWinEvent(hook) };
    SENDER.with(|s| *s.borrow_mut() = None);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forward_sends_a_pid_and_drops_zero() {
        let (tx, rx) = mpsc::channel();
        SENDER.with(|s| *s.borrow_mut() = Some(tx));
        forward(1234);
        forward(0);
        forward(5);
        SENDER.with(|s| *s.borrow_mut() = None);
        forward(99); // no sender: nothing, no panic
        let got: Vec<u32> = rx.try_iter().map(|e| e.pid).collect();
        assert_eq!(got, vec![1234, 5]);
    }

    #[test]
    fn forward_survives_a_closed_channel() {
        let (tx, rx) = mpsc::channel();
        drop(rx);
        SENDER.with(|s| *s.borrow_mut() = Some(tx));
        forward(7);
        SENDER.with(|s| *s.borrow_mut() = None);
    }

    #[test]
    fn a_null_window_has_no_pid() {
        assert_eq!(pid_of_window(HWND::default()), 0);
    }

    #[test]
    fn other_events_are_ignored() {
        let (tx, rx) = mpsc::channel();
        SENDER.with(|s| *s.borrow_mut() = Some(tx));
        // SAFETY: the callback only reads its arguments; a null window and a
        // different event code are both ignored.
        unsafe {
            on_event(
                HWINEVENTHOOK::default(),
                0x8000,
                HWND::default(),
                0,
                0,
                0,
                0,
            );
            on_event(
                HWINEVENTHOOK::default(),
                EVENT_SYSTEM_FOREGROUND,
                HWND::default(),
                0,
                0,
                0,
                0,
            );
        }
        SENDER.with(|s| *s.borrow_mut() = None);
        assert!(rx.try_recv().is_err());
    }
}
