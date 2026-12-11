//! `WinSystem` backend for [`StateKey::ProcSettings`]: the dev-mode settings
//! (priority class, affinity, I/O and memory priority) of ONE process
//! instance, addressed by pid + creation time + image.
//!
//! Every access re-verifies the instance before touching it. A malformed
//! key (empty or path-like image) is refused first. The key's image then
//! goes through the guard (`authorize`). After that,
//! `proc::open_dev_process_verified` checks the pid's live name without a
//! handle (gone, another image or a protected name are refused before any
//! open). Next it checks the full path's file name, the directory rules and
//! the creation time against the key, and only then opens the kept handle
//! with `DEV_RIGHTS`. Nothing here opens a process itself.
//!
//! - `read`: the current settings as [`ProcSettings`] text. A protected key
//!   is `SysError::Unsupported`; a process that is gone, or a pid that now
//!   belongs to another instance, is `SysError::NotFound` (never `Ok(None)`,
//!   which would mean "absent original" to the engine).
//! - `write`: parse the value (garbage: `SysError::Other`), validate it with
//!   `check_restorable` (invalid: `SysError::Io`, nothing opened), then the
//!   verified open and `DevProcess::restore_settings` (priority class,
//!   affinity intersected with what the process may use now, an empty
//!   intersection being an error, I/O and memory priority when `Some`).
//!   CONTRACT: if the process has exited, its pid now belongs to another
//!   instance (pid reuse: other creation time or image), or to a protected
//!   process, the write is a SUCCESSFUL NO-OP: nothing is touched, the call
//!   returns `Ok(())` and [`stale_writes`] is incremented. Journal entries
//!   for vanished processes therefore do not stay pending forever.
//!   [`stale_demotes`] counts the subset that were demotes. A malformed key
//!   is also a no-op, counted in [`corrupt_keys`] instead. Any other
//!   failure (for example access denied on a live, matching process) is
//!   `SysError::Io` with the OS error.
//! - `remove`: `SysError::Unsupported` (a process's settings always exist).

use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use p0und_core::guard::{authorize, ProcessTarget};
use p0und_core::procsettings::{check_restorable, ProcKey, ProcSettings};
use p0und_core::state::SysError;

use crate::proc::{open_dev_process_verified, refusal_of, DevProcess, Refusal};

/// Writes that were successful no-ops because the target instance was gone,
/// replaced (pid reuse) or protected.
static STALE_WRITES: AtomicU64 = AtomicU64::new(0);

/// Number of [`StateKey::ProcSettings`](p0und_core::state::StateKey) writes
/// in this process that were no-ops because the process had exited, its pid
/// belonged to another instance, or to a protected process. For logging and
/// tests.
pub fn stale_writes() -> u64 {
    STALE_WRITES.load(Ordering::Relaxed)
}

/// Stale no-op writes that were DEMOTES (a subset of [`stale_writes`]).
static STALE_DEMOTES: AtomicU64 = AtomicU64::new(0);

/// Number of stale no-op writes that were the dev-mode controller's
/// demotion (the process vanished between its read and its write), as
/// opposed to restores. The backend cannot see the caller's intent, so a
/// demote is recognised as the first write to a key after a successful
/// read of it in this process (the controller always reads right before it
/// demotes; restores are written without a read). A subset of
/// [`stale_writes`].
pub fn stale_demotes() -> u64 {
    STALE_DEMOTES.load(Ordering::Relaxed)
}

/// Writes refused because the journal key itself is malformed: its image is
/// empty or a path (keys always carry a bare snapshot name), so the guard
/// refuses it for a reason other than a protected name. Such a write is a
/// no-op (nothing could ever be restored under that key) but is counted
/// here, NOT in [`stale_writes`].
static CORRUPT_KEYS: AtomicU64 = AtomicU64::new(0);

/// Number of writes to malformed `ProcSettings` keys (see above).
pub fn corrupt_keys() -> u64 {
    CORRUPT_KEYS.load(Ordering::Relaxed)
}

/// Keys read successfully and not written since (bounded, oldest dropped):
/// the next write to one of them is a demote. See [`stale_demotes`].
#[derive(Debug, Default)]
pub(crate) struct RecentReads(Vec<ProcKey>);

/// Most keys remembered by [`RecentReads`].
const RECENT_READS_CAP: usize = 256;

impl RecentReads {
    pub(crate) const fn new() -> RecentReads {
        RecentReads(Vec::new())
    }

    pub(crate) fn note_read(&mut self, k: &ProcKey) {
        self.0.retain(|x| x != k);
        if self.0.len() >= RECENT_READS_CAP {
            self.0.remove(0);
        }
        self.0.push(k.clone());
    }

    /// True (and forgotten) if `k` was read and not written since.
    pub(crate) fn take(&mut self, k: &ProcKey) -> bool {
        let before = self.0.len();
        self.0.retain(|x| x != k);
        self.0.len() != before
    }
}

static RECENT_READS: Mutex<RecentReads> = Mutex::new(RecentReads::new());

fn recent_reads() -> std::sync::MutexGuard<'static, RecentReads> {
    RECENT_READS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Why the instance a key names could not be accessed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AccessError {
    /// The key's image, or the process now at the pid, is protected.
    Protected(String),
    /// No such process now (exited).
    Gone(String),
    /// The pid belongs to another instance (creation time or image differ).
    Mismatch(String),
    /// A real failure on the live, matching process (or before the identity
    /// could be established), with the OS error.
    Failed(String),
    /// The key's image is empty or a path: a malformed journal key.
    CorruptKey(String),
}

/// Access to the process instance a key names. [`WinProcAccess`] is the
/// real one; unit tests use fakes.
pub(crate) trait ProcAccess {
    fn read(&self, key: &ProcKey) -> Result<ProcSettings, AccessError>;
    /// Restore `s` (already validated) on the instance `key`.
    fn restore(&self, key: &ProcKey, s: &ProcSettings) -> Result<(), AccessError>;
}

/// What a write did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WriteOutcome {
    Applied,
    /// Successful no-op: the instance is gone, replaced or protected.
    Stale(String),
    /// Successful no-op: the key is malformed ([`AccessError::CorruptKey`]).
    Corrupt(String),
}

/// True if a key's image cannot be a snapshot name: empty, blank or a path.
fn malformed_image(image: &str) -> bool {
    image.trim().is_empty() || image.contains(['\\', '/'])
}

/// What a refusal of a KEY means: a malformed key (empty or path-like
/// image; keys carry bare snapshot names) or a protected name.
pub(crate) fn refused_key(image: &str, why: String) -> AccessError {
    if malformed_image(image) {
        AccessError::CorruptKey(why)
    } else {
        AccessError::Protected(why)
    }
}

/// Classify an error of the proc.rs open functions or of a settings call.
fn classify(e: io::Error) -> AccessError {
    let msg = e.to_string();
    match refusal_of(&e) {
        Some(Refusal::Gone) => AccessError::Gone(msg),
        Some(Refusal::Mismatch) => AccessError::Mismatch(msg),
        Some(Refusal::Protected) => AccessError::Protected(msg),
        None => AccessError::Failed(msg),
    }
}

/// The real access: guard, verified open (no snapshot), then the settings
/// calls on the `DEV_RIGHTS` handle, which is closed before returning.
pub(crate) struct WinProcAccess;

impl WinProcAccess {
    fn open(key: &ProcKey) -> Result<DevProcess, AccessError> {
        // A malformed key is refused before the guard and before any query.
        if malformed_image(&key.image) {
            return Err(AccessError::CorruptKey(format!(
                "malformed key: image {:?} is not a bare file name",
                key.image
            )));
        }
        let allowed = authorize(ProcessTarget {
            pid: key.pid,
            image: key.image.clone(),
        })
        .map_err(|e| refused_key(&key.image, e.to_string()))?;
        open_dev_process_verified(&allowed, key).map_err(classify)
    }

    /// A failed settings call on an open handle: if the process has exited
    /// meanwhile it is gone, otherwise a real failure.
    fn after_open(p: &DevProcess, e: io::Error) -> AccessError {
        if p.has_exited() {
            AccessError::Gone(format!("pid {} exited during the call: {e}", p.pid()))
        } else {
            classify(e)
        }
    }
}

impl ProcAccess for WinProcAccess {
    fn read(&self, key: &ProcKey) -> Result<ProcSettings, AccessError> {
        let p = Self::open(key)?;
        p.read_settings().map_err(|e| Self::after_open(&p, e))
    }

    fn restore(&self, key: &ProcKey, s: &ProcSettings) -> Result<(), AccessError> {
        let p = Self::open(key)?;
        p.restore_settings(s).map_err(|e| Self::after_open(&p, e))
    }
}

/// `SystemState::read` for a `ProcSettings` key.
pub(crate) fn read_with<A: ProcAccess>(a: &A, key: &ProcKey) -> Result<Option<String>, SysError> {
    match a.read(key) {
        Ok(s) => Ok(Some(s.to_text())),
        Err(AccessError::Protected(m)) | Err(AccessError::CorruptKey(m)) => {
            Err(SysError::Unsupported(m))
        }
        Err(AccessError::Gone(m)) | Err(AccessError::Mismatch(m)) => Err(SysError::NotFound(m)),
        Err(AccessError::Failed(m)) => Err(SysError::Io(m)),
    }
}

/// `SystemState::write` for a `ProcSettings` key, without the counter.
pub(crate) fn write_with<A: ProcAccess>(
    a: &A,
    key: &ProcKey,
    value: &str,
) -> Result<WriteOutcome, SysError> {
    let s = ProcSettings::from_text(value).ok_or_else(|| {
        SysError::Other(format!(
            "not process settings text: {:?}",
            value.chars().take(80).collect::<String>()
        ))
    })?;
    check_restorable(&s)
        .map_err(|e| SysError::Io(format!("settings refused, nothing changed: {e}")))?;
    match a.restore(key, &s) {
        Ok(()) => Ok(WriteOutcome::Applied),
        Err(AccessError::Protected(m))
        | Err(AccessError::Gone(m))
        | Err(AccessError::Mismatch(m)) => Ok(WriteOutcome::Stale(m)),
        Err(AccessError::CorruptKey(m)) => Ok(WriteOutcome::Corrupt(m)),
        Err(AccessError::Failed(m)) => Err(SysError::Io(format!(
            "restoring settings of pid {}: {m}",
            key.pid
        ))),
    }
}

fn key_of(pid: u32, created: u64, image: &str) -> ProcKey {
    ProcKey {
        pid,
        created,
        image: image.to_string(),
    }
}

/// `WinSystem::read` for `StateKey::ProcSettings { pid, created, image }`.
pub(crate) fn read(pid: u32, created: u64, image: &str) -> Result<Option<String>, SysError> {
    let key = key_of(pid, created, image);
    let r = read_with(&WinProcAccess, &key);
    if matches!(r, Ok(Some(_))) {
        recent_reads().note_read(&key);
    }
    r
}

/// `WinSystem::write` for `StateKey::ProcSettings { pid, created, image }`.
pub(crate) fn write(pid: u32, created: u64, image: &str, value: &str) -> Result<(), SysError> {
    let key = key_of(pid, created, image);
    let demote = recent_reads().take(&key);
    match write_with(&WinProcAccess, &key, value)? {
        WriteOutcome::Applied => {}
        WriteOutcome::Stale(_) => {
            STALE_WRITES.fetch_add(1, Ordering::Relaxed);
            if demote {
                STALE_DEMOTES.fetch_add(1, Ordering::Relaxed);
            }
        }
        WriteOutcome::Corrupt(_) => {
            CORRUPT_KEYS.fetch_add(1, Ordering::Relaxed);
        }
    }
    Ok(())
}

/// `WinSystem::remove` for a `ProcSettings` key.
pub(crate) fn remove() -> Result<(), SysError> {
    Err(SysError::Unsupported(
        "process settings cannot be removed".to_string(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn key() -> ProcKey {
        key_of(42, 1234, "node.exe")
    }

    fn normal() -> ProcSettings {
        ProcSettings {
            priority_class: 0x20,
            affinity: 0xFFFF,
            io_priority: Some(2),
            memory_priority: Some(5),
        }
    }

    /// Scripted access: one answer for every call, calls recorded.
    struct Fake {
        answer: Result<ProcSettings, AccessError>,
        restored: RefCell<Vec<ProcSettings>>,
        reads: RefCell<usize>,
    }

    impl Fake {
        fn ok() -> Fake {
            Fake::with(Ok(normal()))
        }
        fn err(e: AccessError) -> Fake {
            Fake::with(Err(e))
        }
        fn with(answer: Result<ProcSettings, AccessError>) -> Fake {
            Fake {
                answer,
                restored: RefCell::new(Vec::new()),
                reads: RefCell::new(0),
            }
        }
        fn calls(&self) -> usize {
            *self.reads.borrow() + self.restored.borrow().len()
        }
    }

    impl ProcAccess for Fake {
        fn read(&self, _k: &ProcKey) -> Result<ProcSettings, AccessError> {
            *self.reads.borrow_mut() += 1;
            self.answer.clone()
        }
        fn restore(&self, _k: &ProcKey, s: &ProcSettings) -> Result<(), AccessError> {
            match &self.answer {
                Ok(_) => {
                    self.restored.borrow_mut().push(s.clone());
                    Ok(())
                }
                Err(e) => Err(e.clone()),
            }
        }
    }

    #[test]
    fn read_returns_settings_text() {
        let f = Fake::ok();
        let text = read_with(&f, &key()).unwrap().unwrap();
        assert_eq!(ProcSettings::from_text(&text), Some(normal()));
    }

    #[test]
    fn read_errors_map_gone_and_mismatch_to_not_found() {
        let cases = [
            (
                AccessError::Gone("g".into()),
                SysError::NotFound("g".into()),
            ),
            (
                AccessError::Mismatch("m".into()),
                SysError::NotFound("m".into()),
            ),
            (
                AccessError::Protected("p".into()),
                SysError::Unsupported("p".into()),
            ),
            (AccessError::Failed("f".into()), SysError::Io("f".into())),
        ];
        for (e, want) in cases {
            assert_eq!(read_with(&Fake::err(e), &key()), Err(want));
        }
    }

    #[test]
    fn write_applies_parsed_settings() {
        let f = Fake::ok();
        let s = ProcSettings {
            priority_class: 0x4000,
            affinity: 0x1,
            io_priority: Some(1),
            memory_priority: None,
        };
        assert_eq!(
            write_with(&f, &key(), &s.to_text()),
            Ok(WriteOutcome::Applied)
        );
        assert_eq!(*f.restored.borrow(), vec![s]);
    }

    #[test]
    fn garbage_value_is_other_and_touches_nothing() {
        for v in ["", "{", "null", "0x20", r#"{"priority_class":32}"#] {
            let f = Fake::ok();
            let e = write_with(&f, &key(), v).unwrap_err();
            assert!(matches!(e, SysError::Other(_)), "{v:?}: {e:?}");
            assert_eq!(f.calls(), 0, "{v:?}");
        }
    }

    #[test]
    fn unrestorable_value_is_io_and_touches_nothing() {
        for s in [
            ProcSettings {
                priority_class: 0x100, // realtime
                ..normal()
            },
            ProcSettings {
                affinity: 0,
                ..normal()
            },
            ProcSettings {
                io_priority: Some(3),
                ..normal()
            },
            ProcSettings {
                memory_priority: Some(9),
                ..normal()
            },
        ] {
            let f = Fake::ok();
            let e = write_with(&f, &key(), &s.to_text()).unwrap_err();
            assert!(matches!(e, SysError::Io(_)), "{s:?}: {e:?}");
            assert_eq!(f.calls(), 0, "{s:?}");
        }
    }

    #[test]
    fn vanished_replaced_or_protected_target_is_a_successful_no_op() {
        for e in [
            AccessError::Gone("exited".into()),
            AccessError::Mismatch("process identity changed".into()),
            AccessError::Protected("protected".into()),
        ] {
            let f = Fake::err(e.clone());
            let out = write_with(&f, &key(), &normal().to_text()).unwrap();
            assert!(matches!(out, WriteOutcome::Stale(_)), "{e:?}");
            assert!(f.restored.borrow().is_empty());
        }
    }

    #[test]
    fn any_other_failure_is_io() {
        let f = Fake::err(AccessError::Failed("Access is denied. (0x80070005)".into()));
        match write_with(&f, &key(), &normal().to_text()) {
            Err(SysError::Io(m)) => assert!(m.contains("Access is denied"), "{m}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn refusals_from_proc_rs_are_classified_and_plain_errors_are_failures() {
        // A plain access-denied OS error is a real failure, never a no-op.
        assert!(matches!(
            classify(io::Error::from_raw_os_error(5)),
            AccessError::Failed(_)
        ));
        assert!(matches!(
            classify(io::Error::new(io::ErrorKind::NotFound, "plain")),
            AccessError::Failed(_)
        ));
    }

    #[test]
    fn malformed_key_images_are_corrupt_not_protected() {
        for image in ["", " ", r"C:\x\node.exe", "a/b.exe", r"C:\Riot Games\x.exe"] {
            assert!(
                matches!(refused_key(image, "x".into()), AccessError::CorruptKey(_)),
                "{image:?}"
            );
        }
        for image in ["vgc.exe", "FortniteClient-Win64-Shipping.exe"] {
            assert!(matches!(
                refused_key(image, "x".into()),
                AccessError::Protected(_)
            ));
        }
        let f = Fake::err(AccessError::CorruptKey("bad key".into()));
        assert_eq!(
            write_with(&f, &key(), &normal().to_text()),
            Ok(WriteOutcome::Corrupt("bad key".into()))
        );
        assert!(matches!(
            read_with(&f, &key()),
            Err(SysError::Unsupported(_))
        ));
    }

    #[test]
    fn first_write_after_a_read_is_a_demote() {
        let mut r = RecentReads::new();
        let a = key();
        let b = key_of(43, 1, "git.exe");
        assert!(!r.take(&a), "never read");
        r.note_read(&a);
        r.note_read(&a);
        assert!(r.take(&a), "read, then the first write");
        assert!(!r.take(&a), "a second write is not");
        // Bounded: the oldest reads are forgotten.
        r.note_read(&b);
        for pid in 0..RECENT_READS_CAP as u32 {
            r.note_read(&key_of(1000 + pid, 1, "x.exe"));
        }
        assert!(!r.take(&b));
        assert!(r.0.len() <= RECENT_READS_CAP);
    }

    #[test]
    fn remove_is_unsupported() {
        assert!(matches!(remove(), Err(SysError::Unsupported(_))));
    }

    /// The real access refuses a protected key image in the guard, before
    /// any handle could be opened (so this unit test touches no process).
    #[test]
    fn protected_key_is_refused_by_the_guard_before_any_open() {
        for image in ["vgc.exe", "FortniteClient-Win64-Shipping.exe"] {
            let r = read(4, 1, image);
            assert!(matches!(r, Err(SysError::Unsupported(_))), "{image}: {r:?}");
            let before = stale_writes();
            assert_eq!(write(4, 1, image, &normal().to_text()), Ok(()), "{image}");
            assert!(stale_writes() > before, "{image}");
        }
        // Malformed keys (empty or path-like images) are counted apart.
        for image in ["", "  ", r"C:\Riot Games\x.exe", "dir/x.exe"] {
            let r = read(4, 1, image);
            assert!(matches!(r, Err(SysError::Unsupported(_))), "{image}: {r:?}");
            let before = corrupt_keys();
            assert_eq!(write(4, 1, image, &normal().to_text()), Ok(()), "{image}");
            assert!(corrupt_keys() > before, "{image}");
        }
    }
}
