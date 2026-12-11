//! The Windows "open file" window, for picking a game's program.
//!
//! Only the path of the picked file comes back. Nothing here opens, reads or
//! runs the file.

use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;

use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Controls::Dialogs::{
    GetOpenFileNameW, OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_HIDEREADONLY, OFN_NOCHANGEDIR,
    OFN_PATHMUSTEXIST, OPENFILENAMEW,
};

/// Room for the longest path the window can hand back, in UTF-16 units.
const PATH_UNITS: usize = 1024;

/// The path in a buffer the window filled: everything up to the first NUL.
/// `None` for an empty one.
fn path_from(buffer: &[u16]) -> Option<PathBuf> {
    let len = buffer.iter().position(|c| *c == 0).unwrap_or(buffer.len());
    (len > 0).then(|| PathBuf::from(OsString::from_wide(&buffer[..len])))
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Show the window and wait for the person to pick a program (`.exe`).
/// `None` when they close it without picking. The window belongs to this
/// process's window titled `owner_title`, if there is one, so it stays in
/// front of it.
///
/// A shortcut that is picked comes back as the program it points to.
pub fn pick_program(owner_title: &str) -> Option<PathBuf> {
    let owner = crate::windowframe::own_window(owner_title);
    let mut file = [0u16; PATH_UNITS];
    // Pairs of "what is shown" and "what matches", closed by an empty one.
    let filter: Vec<u16> = "Programs (*.exe)\0*.exe\0\0".encode_utf16().collect();
    let title = wide("Pick the game's program");
    let mut ofn = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: HWND(owner.unwrap_or(0) as *mut core::ffi::c_void),
        lpstrFilter: PCWSTR(filter.as_ptr()),
        lpstrFile: PWSTR(file.as_mut_ptr()),
        nMaxFile: PATH_UNITS as u32,
        lpstrTitle: PCWSTR(title.as_ptr()),
        // An existing file only; the app's working folder stays as it is.
        Flags: OFN_EXPLORER
            | OFN_FILEMUSTEXIST
            | OFN_PATHMUSTEXIST
            | OFN_NOCHANGEDIR
            | OFN_HIDEREADONLY,
        ..Default::default()
    };
    // SAFETY: `ofn` is fully initialised with its own size; `filter`,
    // `title` and `file` outlive the call, and `nMaxFile` is the real length
    // of `file`, the only buffer the call writes to.
    let picked = unsafe { GetOpenFileNameW(&mut ofn) }.as_bool();
    if picked {
        path_from(&file)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_path_is_what_comes_before_the_first_nul() {
        let mut buffer: Vec<u16> = r"D:\Games\Rocket\rocket.exe".encode_utf16().collect();
        buffer.extend([0, b'x' as u16, 0, 0]);
        assert_eq!(
            path_from(&buffer),
            Some(PathBuf::from(r"D:\Games\Rocket\rocket.exe"))
        );
        assert_eq!(path_from(&[0, 0, 0]), None);
        assert_eq!(path_from(&[]), None);
        // A buffer filled to the brim has no NUL.
        let full: Vec<u16> = "ab".encode_utf16().collect();
        assert_eq!(path_from(&full), Some(PathBuf::from("ab")));
    }
}
