//! The colours of the app window's own frame.
//!
//! The window keeps its normal Windows frame, so snapping, resizing and the
//! caption buttons work as everywhere else. Windows 11 lets an app colour
//! that frame and square its corners, which is what makes it match the
//! black and green inside. On a Windows that cannot (older builds), each
//! request is ignored and the frame stays as it is.

use std::ffi::c_void;
use std::io;

use windows::core::BOOL;
use windows::Win32::Foundation::{HWND, LPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWA_BORDER_COLOR, DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR,
    DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND,
    DWMWINDOWATTRIBUTE,
};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowTextW, GetWindowThreadProcessId,
};

/// A colour as Windows wants it for a frame: `0x00BBGGRR`.
pub const fn colorref(r: u8, g: u8, b: u8) -> u32 {
    ((b as u32) << 16) | ((g as u32) << 8) | r as u32
}

/// The three colours of a window frame, each from [`colorref`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameColors {
    /// The title bar.
    pub caption: u32,
    /// The title text.
    pub text: u32,
    /// The thin line around the window.
    pub border: u32,
}

fn set(hwnd: HWND, attribute: DWMWINDOWATTRIBUTE, value: u32) -> windows::core::Result<()> {
    // SAFETY: `value` lives for the call and its size is passed with it; a
    // handle that is not a window makes the call fail, nothing more.
    unsafe {
        DwmSetWindowAttribute(
            hwnd,
            attribute,
            (&raw const value).cast::<c_void>(),
            size_of::<u32>() as u32,
        )
    }
}

/// Colour the frame of the window `hwnd` and square its corners.
///
/// Fails only when `hwnd` is not a window. A Windows that does not know one
/// of the settings ignores it, and the rest still apply.
pub fn apply(hwnd: isize, colors: FrameColors) -> io::Result<()> {
    let hwnd = HWND(hwnd as *mut c_void);
    // Dark mode first: every Windows that has any of these has this one, so
    // its failure means the handle is no window.
    set(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, 1).map_err(|e| io::Error::other(e.to_string()))?;
    let _ = set(hwnd, DWMWA_CAPTION_COLOR, colors.caption);
    let _ = set(hwnd, DWMWA_TEXT_COLOR, colors.text);
    let _ = set(hwnd, DWMWA_BORDER_COLOR, colors.border);
    let _ = set(
        hwnd,
        DWMWA_WINDOW_CORNER_PREFERENCE,
        DWMWCP_DONOTROUND.0 as u32,
    );
    Ok(())
}

struct Search {
    title: Vec<u16>,
    pid: u32,
    found: Option<isize>,
}

unsafe extern "system" fn visit(hwnd: HWND, param: LPARAM) -> BOOL {
    // SAFETY: `param` is the `Search` that `own_window` passes and keeps
    // alive for the whole enumeration.
    let search = unsafe { &mut *(param.0 as *mut Search) };
    let mut pid = 0u32;
    // SAFETY: plain queries on a handle the system just handed over.
    unsafe { GetWindowThreadProcessId(hwnd, Some(&raw mut pid)) };
    if pid == search.pid {
        let mut text = [0u16; 128];
        // SAFETY: the buffer is passed with its length.
        let len = unsafe { GetWindowTextW(hwnd, &mut text) }.max(0) as usize;
        if text[..len.min(text.len())] == search.title[..] {
            search.found = Some(hwnd.0 as isize);
            return BOOL(0);
        }
    }
    BOOL(1)
}

/// The top-level window of this process with exactly this title.
pub fn own_window(title: &str) -> Option<isize> {
    let mut search = Search {
        title: title.encode_utf16().collect(),
        // SAFETY: no arguments, cannot fail.
        pid: unsafe { GetCurrentProcessId() },
        found: None,
    };
    // SAFETY: `search` outlives the call; `visit` only touches it. The call
    // reports an error when the callback stops it early, which is expected.
    let _ = unsafe { EnumWindows(Some(visit), LPARAM(&raw mut search as isize)) };
    search.found
}

/// Colour the frame of this process's window titled `title`. Returns false
/// when there is no such window (yet).
pub fn apply_to_own_window(title: &str, colors: FrameColors) -> bool {
    own_window(title).is_some_and(|hwnd| apply(hwnd, colors).is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_colour_is_packed_blue_first() {
        assert_eq!(colorref(0x39, 0xFF, 0x6A), 0x006A_FF39);
        assert_eq!(colorref(0, 0, 0), 0);
        assert_eq!(colorref(0xFF, 0, 0), 0x0000_00FF);
    }

    fn colors() -> FrameColors {
        FrameColors {
            caption: colorref(5, 7, 5),
            text: colorref(0x39, 0xFF, 0x6A),
            border: colorref(0x1F, 0x2E, 0x1F),
        }
    }

    #[test]
    fn a_window_that_does_not_exist_is_an_error_not_a_crash() {
        assert!(apply(0, colors()).is_err());
        assert!(apply(0x7FFF_FFF0, colors()).is_err());
    }

    #[test]
    fn this_process_has_no_window_with_a_made_up_title() {
        assert_eq!(own_window("p0und-test-no-such-window-title"), None);
        assert!(!apply_to_own_window(
            "p0und-test-no-such-window-title",
            colors()
        ));
    }
}
