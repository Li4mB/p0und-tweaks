//! A named mutex that keeps one instance of a program per Windows session
//! (the UI uses it so the tray's "Open" does not stack windows).
//!
//! No process is opened or inspected: the mutex name is the only link
//! between instances.

use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, HWND};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, IsIconic, SetForegroundWindow, ShowWindow, SW_RESTORE,
};

/// Holds the mutex until dropped.
pub struct InstanceGuard(HANDLE);

// SAFETY: a mutex handle can be closed from any thread, and the guard only
// closes it.
unsafe impl Send for InstanceGuard {}

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        // SAFETY: the handle came from CreateMutexW and is closed once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Result of [`acquire`].
pub enum Instance {
    /// This process is the only one; keep the guard alive.
    First(InstanceGuard),
    /// Another instance already holds the name.
    AlreadyRunning,
    /// The mutex could not be created (the caller just carries on).
    Unavailable(String),
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Take the mutex `name` (a plain name; it lives in the session's local
/// namespace as `Local\<name>`).
pub fn acquire(name: &str) -> Instance {
    let full = wide(&format!("Local\\{name}"));
    // SAFETY: `full` is a NUL-terminated wide string alive for the call.
    let created = unsafe { CreateMutexW(None, false, PCWSTR(full.as_ptr())) };
    match created {
        Ok(h) => {
            // SAFETY: plain call, right after CreateMutexW on this thread.
            if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
                // SAFETY: the extra handle to the existing mutex is ours.
                let _ = unsafe { CloseHandle(h) };
                Instance::AlreadyRunning
            } else {
                Instance::First(InstanceGuard(h))
            }
        }
        Err(e) => Instance::Unavailable(e.to_string()),
    }
}

/// Best effort: bring the top-level window titled `title` to the front.
/// Returns whether a window was found.
pub fn bring_window_to_front(title: &str) -> bool {
    let t = wide(title);
    // SAFETY: `t` is a NUL-terminated wide string alive for the call.
    let hwnd: HWND = match unsafe { FindWindowW(PCWSTR::null(), PCWSTR(t.as_ptr())) } {
        Ok(h) => h,
        Err(_) => return false,
    };
    // SAFETY: plain calls on a window handle just returned by the system; a
    // stale handle makes them fail harmlessly.
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        let _ = SetForegroundWindow(hwnd);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_second_holder_of_a_name_is_told_so_until_the_first_lets_go() {
        let name = format!("p0und-test-instance-{}", std::process::id());
        let first = acquire(&name);
        assert!(matches!(first, Instance::First(_)));
        assert!(matches!(acquire(&name), Instance::AlreadyRunning));
        drop(first);
        assert!(matches!(acquire(&name), Instance::First(_)));
    }

    #[test]
    fn looking_for_a_window_that_does_not_exist_is_false() {
        assert!(!bring_window_to_front("p0und no such window title 7f3a"));
    }
}
