//! Safe file writes for the elevated agent.
//!
//! The folders the agent writes into (`%LOCALAPPDATA%\p0und`, a game's config
//! folder, the user's profile folder) are writable by a non-elevated process.
//! A predictable temp name there can be pre-created as a link, so that an
//! elevated `File::create` or `fs::copy` follows it and overwrites a file the
//! user could not touch. So:
//!
//! * temp files are created with `create_new` (fail if the name exists) under
//!   a unique name (pid, counter, time) and never reuse a name;
//! * a target or parent directory that is a reparse point (symbolic link or
//!   junction) is refused;
//! * the final `rename` replaces the directory entry itself, never the
//!   contents of whatever an entry points to.
//!
//! Hard links to a target cannot be detected portably with std (the link
//! count is unstable); the rename replaces the entry, so a hard-linked file's
//! other names keep their old content and are never written through.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

/// True if Windows file attributes mark a reparse point.
pub fn is_reparse_attr(attrs: u32) -> bool {
    attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

/// True if `meta` (from `symlink_metadata`) describes a link or reparse point.
pub fn is_link_meta(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        is_reparse_attr(meta.file_attributes())
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn refuse(path: &Path, what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("{} is {what}; refusing to write through it", path.display()),
    )
}

/// Refuse `target` if it, or its parent directory, is a link or reparse
/// point. A missing target is fine.
pub fn refuse_links(target: &Path) -> io::Result<()> {
    match fs::symlink_metadata(target) {
        Ok(m) if is_link_meta(&m) => return Err(refuse(target, "a link")),
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty()) {
        let m = fs::symlink_metadata(parent)?;
        if is_link_meta(&m) {
            return Err(refuse(parent, "a link (reparse point)"));
        }
    }
    Ok(())
}

/// Create a brand-new temp file next to `target` under a unique name.
/// Never opens an existing name. Returns the open file and its path.
pub fn create_temp_new(target: &Path) -> io::Result<(File, PathBuf)> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut last = None;
    for _ in 0..8 {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let mut name = target.as_os_str().to_owned();
        name.push(format!(
            ".p0und-{}-{}-{nanos:x}.tmp",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let path = PathBuf::from(name);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(f) => return Ok((f, path)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => last = Some(e),
            Err(e) => return Err(e),
        }
    }
    Err(last.unwrap_or_else(|| io::Error::other("no unique temp name")))
}

/// Write `bytes` to a new unique temp file (synced), then rename it over
/// `target`. Links are refused (see [`refuse_links`]); the temp file is
/// removed on any failure.
pub fn write_atomic(target: &Path, bytes: &[u8]) -> io::Result<()> {
    refuse_links(target)?;
    let (mut f, tmp) = create_temp_new(target)?;
    let done = (|| {
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, target)
    })();
    if done.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    done
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "p0und-safefile-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn reparse_attribute_is_recognised() {
        assert!(is_reparse_attr(0x400));
        assert!(is_reparse_attr(0x410));
        assert!(!is_reparse_attr(0x20));
        assert!(!is_reparse_attr(0));
    }

    #[test]
    fn temp_names_are_new_and_unique() {
        let d = dir("tmp");
        let target = d.join("x.ini");
        let (_f1, p1) = create_temp_new(&target).unwrap();
        let (_f2, p2) = create_temp_new(&target).unwrap();
        assert_ne!(p1, p2);
        assert!(p1.exists() && p2.exists());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_pre_planted_predictable_temp_is_not_followed_or_truncated() {
        let d = dir("planted");
        let target = d.join("x.ini");
        fs::write(&target, "old").unwrap();
        let planted = ["x.ini.p0und.tmp", "x.ini.tmp", "x.ini.p0und.bak.tmp"];
        for p in planted {
            fs::write(d.join(p), "VICTIM").unwrap();
        }
        write_atomic(&target, b"new").unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "new");
        for p in planted {
            assert_eq!(fs::read_to_string(d.join(p)).unwrap(), "VICTIM");
        }
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn write_atomic_failure_removes_its_temp() {
        let d = dir("fail");
        let target = d.join("x.ini");
        fs::create_dir(&target).unwrap(); // rename onto a directory fails
        assert!(write_atomic(&target, b"new").is_err());
        let left: Vec<_> = fs::read_dir(&d).unwrap().flatten().collect();
        assert_eq!(left.len(), 1, "{left:?}");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_symlinked_target_or_parent_is_refused_when_links_can_be_made() {
        let d = dir("link");
        let real = d.join("real.ini");
        fs::write(&real, "keep").unwrap();
        let link = d.join("link.ini");
        if std::os::windows::fs::symlink_file(&real, &link).is_ok() {
            let e = write_atomic(&link, b"evil").unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
            assert_eq!(fs::read_to_string(&real).unwrap(), "keep");
        }
        let realdir = d.join("realdir");
        fs::create_dir(&realdir).unwrap();
        let linkdir = d.join("linkdir");
        if std::os::windows::fs::symlink_dir(&realdir, &linkdir).is_ok() {
            let e = write_atomic(&linkdir.join("f.ini"), b"evil").unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
            assert!(!realdir.join("f.ini").exists());
        }
        let _ = fs::remove_dir_all(&d);
    }
}
