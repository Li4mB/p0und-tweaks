//! Start-up failures of the release window.
//!
//! The release build uses the Windows GUI subsystem, so a failure to start
//! (an unknown argument, a window that cannot open, a panic) would be
//! invisible. Each one is written to `ui-error.log` in the local data
//! directory instead, replacing the previous file. Std only: nothing here can
//! fail in a way that needs the UI to report it.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// File name of the log.
pub const FILE_NAME: &str = "ui-error.log";

/// `<dir>\ui-error.log`.
pub fn log_path(dir: &Path) -> PathBuf {
    dir.join(FILE_NAME)
}

/// Replace `<dir>\ui-error.log` with one line: the time (seconds since the
/// Unix epoch), then `text`. Creates `dir`. Every failure is ignored.
pub fn write_error_log(dir: &Path, text: &str) {
    let _ = std::fs::create_dir_all(dir);
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let line = format!("{secs} {}\n", text.replace(['\r', '\n'], " "));
    let _ = std::fs::write(log_path(dir), line);
}

/// Write every panic to the log (then run the previous hook).
pub fn install_panic_hook(dir: PathBuf) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        write_error_log(&dir, &format!("panic: {info}"));
        previous(info);
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp() -> PathBuf {
        std::env::temp_dir().join(format!("p0und-uierr-{}", std::process::id()))
    }

    #[test]
    fn the_log_is_replaced_not_appended_and_stays_one_line() {
        let dir = temp().join("a");
        let _ = std::fs::remove_dir_all(&dir);
        write_error_log(&dir, "first\nfailure");
        write_error_log(&dir, "second failure");
        let text = std::fs::read_to_string(log_path(&dir)).unwrap();
        assert!(text.ends_with("second failure\n"), "{text:?}");
        assert!(!text.contains("first"));
        assert_eq!(text.lines().count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unwritable_directory_is_ignored() {
        // A file where the directory should be.
        let dir = temp().join("b");
        let _ = std::fs::remove_dir_all(temp().join("b"));
        std::fs::create_dir_all(temp()).unwrap();
        std::fs::write(&dir, "x").unwrap();
        write_error_log(&dir, "nothing happens");
        let _ = std::fs::remove_file(&dir);
    }
}
