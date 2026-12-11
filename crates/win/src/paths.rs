//! Per-user data folders: `%APPDATA%\p0und` and `%LOCALAPPDATA%\p0und`.
//!
//! Settings and profiles live under the roaming folder; the journal, results
//! and tools live under the local one. These functions only compute the path;
//! callers create the directories when they first write.
//!
//! For development and tests, a non-empty environment variable
//! [`DATA_DIR_ENV`] (`P0UND_DATA_DIR`) redirects both, but ONLY in a debug
//! build or one built with the cargo feature `dev-data-dir`. A normal release
//! build ignores the variable, because the elevated agent must not take its
//! journal location from an environment a non-elevated process can set.
//! With the override, [`app_data_dir`]
//! becomes `<dir>\app` and [`local_data_dir`] becomes `<dir>\local`, so a
//! manual run never touches the real per-user folders.

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;

use windows::core::GUID;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows::Win32::UI::Shell::{
    FOLDERID_CommonPrograms, FOLDERID_Desktop, FOLDERID_LocalAppData, FOLDERID_Profile,
    FOLDERID_Programs, FOLDERID_PublicDesktop, FOLDERID_RoamingAppData, SHGetKnownFolderPath,
    KF_FLAG_DEFAULT,
};

const APP_DIR: &str = "p0und";

/// Environment variable that redirects both data folders (see module docs).
pub const DATA_DIR_ENV: &str = "P0UND_DATA_DIR";

fn known_folder(id: &GUID) -> io::Result<PathBuf> {
    // SAFETY: `id` is a valid GUID; on success the returned string is owned by
    // us and must be released with CoTaskMemFree, which is done below.
    let pwstr =
        unsafe { SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None) }.map_err(io::Error::other)?;
    // SAFETY: on success `pwstr` is a valid NUL-terminated wide string.
    let path = PathBuf::from(OsString::from_wide(unsafe { pwstr.as_wide() }));
    // SAFETY: allocated by the shell via CoTaskMemAlloc; freed exactly once.
    unsafe { CoTaskMemFree(Some(pwstr.0 as *const _)) };
    Ok(path)
}

/// `<override>\<sub>` when `override_root` is set and non-empty, else `None`.
/// Pure, so it can be tested without touching the process environment.
fn overridden(override_root: Option<&OsStr>, sub: &str) -> Option<PathBuf> {
    override_root
        .filter(|v| !v.is_empty())
        .map(|v| PathBuf::from(v).join(sub))
}

/// True when this build honours [`DATA_DIR_ENV`] (debug builds and builds
/// with the `dev-data-dir` feature).
pub const DATA_DIR_OVERRIDE_ENABLED: bool = cfg!(any(debug_assertions, feature = "dev-data-dir"));

fn env_override(sub: &str) -> Option<PathBuf> {
    if !DATA_DIR_OVERRIDE_ENABLED {
        return None;
    }
    overridden(std::env::var_os(DATA_DIR_ENV).as_deref(), sub)
}

fn known_app_data_dir() -> io::Result<PathBuf> {
    Ok(known_folder(&FOLDERID_RoamingAppData)?.join(APP_DIR))
}

fn known_local_data_dir() -> io::Result<PathBuf> {
    Ok(known_folder(&FOLDERID_LocalAppData)?.join(APP_DIR))
}

/// The Windows system folder (`C:\Windows\System32`) from
/// `GetSystemDirectoryW`, never from the `SystemRoot` environment variable
/// (a non-elevated process can change that, and the elevated agent runs the
/// tools found under it).
pub fn system_directory() -> io::Result<PathBuf> {
    let mut buf = [0u16; 520];
    // SAFETY: `buf` is a valid writable buffer; the call reports how many
    // UTF-16 units it wrote (0 on failure; more than `buf.len()` if too small).
    let n = unsafe { GetSystemDirectoryW(Some(&mut buf)) } as usize;
    if n == 0 || n >= buf.len() {
        return Err(io::Error::other("GetSystemDirectoryW failed"));
    }
    Ok(PathBuf::from(OsString::from_wide(&buf[..n])))
}

/// `System32\<exe>` resolved through [`system_directory`].
pub fn system_exe(exe: &str) -> io::Result<PathBuf> {
    Ok(system_directory()?.join(exe))
}

/// The user's profile folder from the known-folder API (never from the
/// environment, which a non-elevated process can change).
pub fn user_profile_dir() -> io::Result<PathBuf> {
    known_folder(&FOLDERID_Profile)
}

/// The one `.wslconfig` the elevated backend may write.
pub fn wslconfig_file() -> io::Result<PathBuf> {
    Ok(p0und_core::wsl::wslconfig_path(&user_profile_dir()?))
}

/// The folders where a game's launcher puts its shortcut, most trusted
/// first: the Start menu for all users (only an administrator can write
/// there), this user's Start menu, the shared desktop, this user's desktop
/// (wherever it is, a OneDrive desktop included). Folders that cannot be
/// named are left out.
pub fn shortcut_dirs() -> Vec<PathBuf> {
    [
        &FOLDERID_CommonPrograms,
        &FOLDERID_Programs,
        &FOLDERID_PublicDesktop,
        &FOLDERID_Desktop,
    ]
    .into_iter()
    .filter_map(|id| known_folder(id).ok())
    .collect()
}

/// `%APPDATA%\p0und` (roaming), or `<P0UND_DATA_DIR>\app`. Not created here.
pub fn app_data_dir() -> io::Result<PathBuf> {
    match env_override("app") {
        Some(p) => Ok(p),
        None => known_app_data_dir(),
    }
}

/// `%LOCALAPPDATA%\p0und`, or `<P0UND_DATA_DIR>\local`. Not created here.
pub fn local_data_dir() -> io::Result<PathBuf> {
    match env_override("local") {
        Some(p) => Ok(p),
        None => known_local_data_dir(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_known_dirs_are_absolute_and_end_with_p0und() {
        // The known-folder paths directly, so a P0UND_DATA_DIR set in the
        // developer's shell cannot affect this test.
        let a = known_app_data_dir().unwrap();
        let l = known_local_data_dir().unwrap();
        for d in [&a, &l] {
            assert!(d.is_absolute(), "{d:?}");
            assert_eq!(d.file_name().unwrap(), "p0und", "{d:?}");
        }
        assert_ne!(a, l, "roaming and local differ");
    }

    #[test]
    fn system_directory_is_absolute_and_exists() {
        let d = system_directory().unwrap();
        assert!(d.is_absolute(), "{d:?}");
        assert!(d.is_dir(), "{d:?}");
        assert!(system_exe("cmd.exe").unwrap().is_file());
    }

    #[test]
    fn override_maps_to_app_and_local_subfolders() {
        let root = OsStr::new(r"C:\tmp\p0und-dev");
        assert_eq!(
            overridden(Some(root), "app"),
            Some(PathBuf::from(r"C:\tmp\p0und-dev\app"))
        );
        assert_eq!(
            overridden(Some(root), "local"),
            Some(PathBuf::from(r"C:\tmp\p0und-dev\local"))
        );
    }

    #[test]
    fn unset_or_empty_override_is_ignored() {
        assert_eq!(overridden(None, "app"), None);
        assert_eq!(overridden(Some(OsStr::new("")), "local"), None);
    }

    #[test]
    fn public_functions_agree_with_the_environment() {
        // Whatever the environment says, the public functions follow it; this
        // reads the variable but never sets it (tests run in parallel).
        match std::env::var_os(DATA_DIR_ENV)
            .filter(|v| !v.is_empty())
            .filter(|_| DATA_DIR_OVERRIDE_ENABLED)
        {
            Some(root) => {
                assert_eq!(app_data_dir().unwrap(), PathBuf::from(&root).join("app"));
                assert_eq!(
                    local_data_dir().unwrap(),
                    PathBuf::from(&root).join("local")
                );
            }
            None => {
                assert_eq!(app_data_dir().unwrap(), known_app_data_dir().unwrap());
                assert_eq!(local_data_dir().unwrap(), known_local_data_dir().unwrap());
            }
        }
    }
}
