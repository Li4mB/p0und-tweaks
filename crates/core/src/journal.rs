//! Write-ahead journal.
//!
//! Every change the app makes is recorded here, and fsynced, before the
//! change happens. After a crash or power loss the journal is the source of
//! truth for what must be reverted.
//!
//! Storage is append-only JSON Lines in `journal.jsonl`. There are two record
//! kinds: an entry record (a serialised [`JournalEntry`]) and a revert record
//! `{"revert": <id>}`. The file is never rewritten during normal operation.
//! The `reverted` flag on an entry is computed from revert records on load.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::game::Game;

/// Serialised state key. Task 5 defines the structured key and stores its
/// text form here.
pub type KeyText = String;

/// How long a change is meant to last.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Scope {
    /// Applied for the duration of a game session, reverted when it ends.
    Session { game: Game },
    /// Applied until the user turns the tweak off.
    Standing,
}

/// One journaled change, as loaded from disk.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JournalEntry {
    pub id: u64,
    pub tweak_id: String,
    pub scope: Scope,
    pub key: KeyText,
    /// Value before the change; `None` means the key did not exist.
    pub original: Option<String>,
    pub applied: String,
    /// Seconds since the Unix epoch when the intent was recorded.
    pub ts_unix: i64,
    /// Derived from revert records on load; never trusted from an entry line.
    #[serde(default)]
    pub reverted: bool,
}

/// What a caller supplies to record an intent; the journal adds id and time.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewEntry {
    pub tweak_id: String,
    pub scope: Scope,
    pub key: KeyText,
    pub original: Option<String>,
    pub applied: String,
}

/// A line in `journal.jsonl`. Revert is tried first; an entry line has no
/// `revert` field so it falls through to `Entry`.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Record {
    Revert { revert: u64 },
    Entry(JournalEntry),
}

const JOURNAL_FILE: &str = "journal.jsonl";

/// Parse complete journal lines: entries (with `reverted` applied), the ids
/// of all revert records, and the number of unparseable non-blank lines.
fn parse_lines(bytes: &[u8]) -> (Vec<JournalEntry>, Vec<u64>, usize) {
    let mut entries = Vec::new();
    let mut reverts = Vec::new();
    let mut skipped = 0;
    for line in bytes.split(|b| *b == b'\n') {
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        match serde_json::from_slice::<Record>(line) {
            Ok(Record::Entry(mut e)) => {
                e.reverted = false;
                entries.push(e);
            }
            Ok(Record::Revert { revert }) => reverts.push(revert),
            Err(_) => skipped += 1,
        }
    }
    for &id in &reverts {
        if let Some(e) = entries.iter_mut().find(|e| e.id == id) {
            e.reverted = true;
        }
    }
    (entries, reverts, skipped)
}

/// The journal. Not `Clone`: there is one writer per directory.
pub struct Journal {
    file: File,
    entries: Vec<JournalEntry>,
    next_id: u64,
    skipped: usize,
    /// Set when a failed append could not be rolled back; see `append_with`.
    broken: bool,
}

impl Journal {
    /// Open (creating the directory and file if missing) and load the journal.
    ///
    /// Loading is tolerant: a line that does not parse is skipped, never
    /// fatal, wherever it is in the file. If the file does not end in `\n`
    /// the last line is torn (power loss mid-write); it was never
    /// acknowledged to a caller, so the file is truncated to just after the
    /// last `\n` before anything else is appended. A new record can therefore
    /// never be glued onto a torn fragment.
    pub fn open(dir: &Path) -> io::Result<Journal> {
        std::fs::create_dir_all(dir)?;
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join(JOURNAL_FILE))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;

        let mut skipped = 0;
        let mut complete_len = bytes.len();
        if bytes.last().is_some_and(|b| *b != b'\n') {
            complete_len = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
            // The torn fragment is a bad line; count it, then drop it.
            skipped += 1;
            file.set_len(complete_len as u64)?;
            file.sync_all()?;
        }

        let (entries, reverts, bad) = parse_lines(&bytes[..complete_len]);
        skipped += bad;
        // Clear every id seen, in entry AND revert records, so a stale revert
        // for a corrupted entry can never apply to a reused id.
        let next_id = entries
            .iter()
            .map(|e| e.id)
            .chain(reverts.iter().copied())
            .max()
            .map_or(1, |m| m + 1);

        Ok(Journal {
            file,
            entries,
            next_id,
            skipped,
            broken: false,
        })
    }

    /// The entries not yet reverted in `dir`'s journal, read WITHOUT opening
    /// it for writing: a torn last line is ignored, not repaired, and nothing
    /// is created. Safe while an agent is appending. A missing journal is no
    /// entries. Newest (highest id) first, like [`Journal::pending`].
    pub fn read_pending(dir: &Path) -> io::Result<Vec<JournalEntry>> {
        let bytes = match std::fs::read(dir.join(JOURNAL_FILE)) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let complete = if bytes.last().is_some_and(|b| *b != b'\n') {
            bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1)
        } else {
            bytes.len()
        };
        let (entries, _, _) = parse_lines(&bytes[..complete]);
        let mut v: Vec<JournalEntry> = entries.into_iter().filter(|e| !e.reverted).collect();
        v.sort_by(|a, b| b.id.cmp(&a.id));
        Ok(v)
    }

    /// Number of non-blank lines that could not be parsed when this journal
    /// was opened, counting a torn tail that was truncated. A corrupt line in
    /// the middle stays in the file and is counted on every open; a torn tail
    /// is removed on open, so it is counted once.
    pub fn skipped_lines(&self) -> usize {
        self.skipped
    }

    /// Append an entry and fsync before returning its id. Call this before
    /// making the change it describes.
    pub fn record_intent(&mut self, e: NewEntry) -> io::Result<u64> {
        let entry = JournalEntry {
            id: self.next_id,
            tweak_id: e.tweak_id,
            scope: e.scope,
            key: e.key,
            original: e.original,
            applied: e.applied,
            ts_unix: now_unix(),
            reverted: false,
        };
        self.append(&entry)?;
        self.next_id = entry.id + 1;
        let id = entry.id;
        self.entries.push(entry);
        Ok(id)
    }

    /// Record that entry `id` has been undone. Unknown id: `NotFound`.
    /// Already reverted: no-op `Ok`.
    pub fn mark_reverted(&mut self, id: u64) -> io::Result<()> {
        let Some(pos) = self.entries.iter().position(|e| e.id == id) else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("no journal entry with id {id}"),
            ));
        };
        if self.entries[pos].reverted {
            return Ok(());
        }
        self.append(&Record::Revert { revert: id })?;
        self.entries[pos].reverted = true;
        Ok(())
    }

    /// Look up an entry by id.
    pub fn entry(&self, id: u64) -> Option<&JournalEntry> {
        self.entries.iter().find(|e| e.id == id)
    }

    /// Entries not yet reverted, newest (highest id) first.
    pub fn pending(&self) -> Vec<&JournalEntry> {
        let mut v: Vec<&JournalEntry> = self.entries.iter().filter(|e| !e.reverted).collect();
        v.sort_by(|a, b| b.id.cmp(&a.id));
        v
    }

    /// The game of the newest pending session-scoped entry, if any.
    pub fn has_open_session(&self) -> Option<Game> {
        self.pending().into_iter().find_map(|e| match e.scope {
            Scope::Session { game } => Some(game),
            Scope::Standing => None,
        })
    }

    /// True once an append failed and the file could not be cut back to its
    /// previous length. A partial line may then be on disk, so every later
    /// `record_intent` and `mark_reverted` fails without touching the file.
    /// Reopening the directory repairs the tail (see `open`).
    pub fn is_poisoned(&self) -> bool {
        self.broken
    }

    /// Write one record as a single `write_all` of `json + "\n"`, then fsync.
    fn append<T: Serialize>(&mut self, record: &T) -> io::Result<()> {
        let mut line = serde_json::to_vec(record)?;
        line.push(b'\n');
        self.append_with(&line, |f, l| f.write_all(l), |f, start| f.set_len(start))
    }

    /// Append `line` using `write`, then fsync. If either step fails, call
    /// `rollback` to cut the file back to its length before the write so a
    /// partial line cannot be followed by a later record. If the rollback
    /// also fails, the journal is poisoned and refuses all further appends.
    /// The caller always gets the original write error. `write` and
    /// `rollback` are parameters only so tests can inject failures.
    fn append_with(
        &mut self,
        line: &[u8],
        write: impl FnOnce(&mut File, &[u8]) -> io::Result<()>,
        rollback: impl FnOnce(&File, u64) -> io::Result<()>,
    ) -> io::Result<()> {
        if self.broken {
            return Err(io::Error::other(
                "journal is poisoned after a failed write; reopen it to repair the tail",
            ));
        }
        let start = self.file.seek(SeekFrom::End(0))?;
        let result = write(&mut self.file, line).and_then(|()| self.file.sync_all());
        if result.is_err() && rollback(&self.file, start).is_err() {
            self.broken = true;
        }
        result
    }
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// Unique temp directory, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> TempDir {
            static N: AtomicU32 = AtomicU32::new(0);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let p = std::env::temp_dir().join(format!(
                "p0und-journal-unit-{}-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::SeqCst),
                nanos
            ));
            TempDir(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn new_entry(tweak: &str, scope: Scope) -> NewEntry {
        NewEntry {
            tweak_id: tweak.to_string(),
            scope,
            key: format!("key-{tweak}"),
            original: Some("0".to_string()),
            applied: "1".to_string(),
        }
    }

    fn standing(tweak: &str) -> NewEntry {
        new_entry(tweak, Scope::Standing)
    }

    fn session(tweak: &str, game: Game) -> NewEntry {
        new_entry(tweak, Scope::Session { game })
    }

    #[test]
    fn read_pending_is_read_only_and_ignores_a_torn_tail() {
        let d = TempDir::new();
        // A missing journal is empty and creates nothing.
        assert!(Journal::read_pending(d.path()).unwrap().is_empty());
        assert!(!d.path().exists());
        let (a, b) = {
            let mut j = Journal::open(d.path()).unwrap();
            let a = j.record_intent(standing("a")).unwrap();
            let b = j.record_intent(session("b", Game::Fortnite)).unwrap();
            j.mark_reverted(a).unwrap();
            (a, b)
        };
        let file = d.path().join(JOURNAL_FILE);
        let mut bytes = std::fs::read(&file).unwrap();
        bytes.extend_from_slice(b"{\"id\":9,\"tw");
        std::fs::write(&file, &bytes).unwrap();
        let p = Journal::read_pending(d.path()).unwrap();
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].id, b);
        assert_ne!(p[0].id, a);
        assert_eq!(std::fs::read(&file).unwrap(), bytes, "file not repaired");
    }

    #[test]
    fn empty_directory_opens_cleanly() {
        let d = TempDir::new();
        std::fs::create_dir_all(d.path()).unwrap();
        let j = Journal::open(d.path()).unwrap();
        assert!(j.pending().is_empty());
        assert_eq!(j.skipped_lines(), 0);
        assert_eq!(j.has_open_session(), None);
    }

    #[test]
    fn open_creates_missing_directory() {
        let d = TempDir::new();
        let nested = d.path().join("a").join("b");
        let j = Journal::open(&nested).unwrap();
        assert!(j.pending().is_empty());
        assert!(nested.is_dir());
    }

    #[test]
    fn records_survive_reopen() {
        let d = TempDir::new();
        let id = {
            let mut j = Journal::open(d.path()).unwrap();
            j.record_intent(standing("t1")).unwrap()
        };
        let j = Journal::open(d.path()).unwrap();
        let p = j.pending();
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].id, id);
        assert_eq!(p[0].tweak_id, "t1");
        assert_eq!(p[0].scope, Scope::Standing);
        assert_eq!(p[0].key, "key-t1");
        assert_eq!(p[0].original.as_deref(), Some("0"));
        assert_eq!(p[0].applied, "1");
        assert!(!p[0].reverted);
        assert!(p[0].ts_unix > 1_600_000_000);
    }

    #[test]
    fn none_original_round_trips() {
        let d = TempDir::new();
        let mut e = standing("t1");
        e.original = None;
        {
            let mut j = Journal::open(d.path()).unwrap();
            j.record_intent(e).unwrap();
        }
        let j = Journal::open(d.path()).unwrap();
        assert_eq!(j.pending()[0].original, None);
    }

    #[test]
    fn pending_is_newest_first() {
        let d = TempDir::new();
        let mut j = Journal::open(d.path()).unwrap();
        let a = j.record_intent(standing("a")).unwrap();
        let b = j.record_intent(standing("b")).unwrap();
        let c = j.record_intent(standing("c")).unwrap();
        let ids: Vec<u64> = j.pending().iter().map(|e| e.id).collect();
        assert_eq!(ids, vec![c, b, a]);
        drop(j);
        let j = Journal::open(d.path()).unwrap();
        let ids: Vec<u64> = j.pending().iter().map(|e| e.id).collect();
        assert_eq!(ids, vec![c, b, a]);
    }

    #[test]
    fn mark_reverted_removes_from_pending_after_reopen() {
        let d = TempDir::new();
        let (a, b) = {
            let mut j = Journal::open(d.path()).unwrap();
            let a = j.record_intent(standing("a")).unwrap();
            let b = j.record_intent(standing("b")).unwrap();
            j.mark_reverted(a).unwrap();
            assert_eq!(j.pending().len(), 1);
            (a, b)
        };
        let j = Journal::open(d.path()).unwrap();
        let ids: Vec<u64> = j.pending().iter().map(|e| e.id).collect();
        assert_eq!(ids, vec![b]);
        assert!(j.entry(a).unwrap().reverted);
        assert!(!j.entry(b).unwrap().reverted);
    }

    #[test]
    fn mark_reverted_twice_is_ok() {
        let d = TempDir::new();
        let mut j = Journal::open(d.path()).unwrap();
        let a = j.record_intent(standing("a")).unwrap();
        j.mark_reverted(a).unwrap();
        j.mark_reverted(a).unwrap();
        assert!(j.pending().is_empty());
    }

    #[test]
    fn mark_reverted_unknown_id_is_not_found() {
        let d = TempDir::new();
        let mut j = Journal::open(d.path()).unwrap();
        let err = j.mark_reverted(42).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn ids_strictly_increase_across_reopen_even_when_all_reverted() {
        let d = TempDir::new();
        let mut last = 0;
        for round in 0..3 {
            let mut j = Journal::open(d.path()).unwrap();
            let a = j.record_intent(standing("a")).unwrap();
            let b = j.record_intent(standing("b")).unwrap();
            assert!(a > last, "round {round}: {a} should exceed {last}");
            assert!(b > a);
            j.mark_reverted(a).unwrap();
            j.mark_reverted(b).unwrap();
            last = b;
        }
        assert_eq!(last, 6);
    }

    #[test]
    fn first_id_is_one() {
        let d = TempDir::new();
        let mut j = Journal::open(d.path()).unwrap();
        assert_eq!(j.record_intent(standing("a")).unwrap(), 1);
    }

    #[test]
    fn entry_lookup_by_id() {
        let d = TempDir::new();
        let mut j = Journal::open(d.path()).unwrap();
        let a = j.record_intent(standing("a")).unwrap();
        assert_eq!(j.entry(a).unwrap().tweak_id, "a");
        assert!(j.entry(a + 1).is_none());
    }

    #[test]
    fn has_open_session_cases() {
        let d = TempDir::new();
        let mut j = Journal::open(d.path()).unwrap();
        assert_eq!(j.has_open_session(), None);

        j.record_intent(standing("s")).unwrap();
        assert_eq!(j.has_open_session(), None, "standing only is not a session");

        j.record_intent(session("v", Game::Valorant)).unwrap();
        let f = j.record_intent(session("f", Game::Fortnite)).unwrap();
        assert_eq!(
            j.has_open_session(),
            Some(Game::Fortnite),
            "newest session entry wins"
        );

        j.mark_reverted(f).unwrap();
        assert_eq!(j.has_open_session(), Some(Game::Valorant));
    }

    #[test]
    fn record_line_is_newline_terminated_single_line() {
        let d = TempDir::new();
        let mut j = Journal::open(d.path()).unwrap();
        j.record_intent(standing("a")).unwrap();
        let a = j.record_intent(standing("b")).unwrap();
        j.mark_reverted(a).unwrap();
        let text = std::fs::read_to_string(d.path().join("journal.jsonl")).unwrap();
        assert!(text.ends_with('\n'));
        assert_eq!(text.lines().count(), 3);
        assert_eq!(text.matches('\n').count(), 3);
        assert!(text.lines().last().unwrap().contains("\"revert\""));
    }

    #[test]
    fn two_instances_see_each_others_writes() {
        let d = TempDir::new();
        {
            let mut j1 = Journal::open(d.path()).unwrap();
            j1.record_intent(standing("a")).unwrap();
        }
        let mut j2 = Journal::open(d.path()).unwrap();
        assert_eq!(j2.pending().len(), 1);
        let b = j2.record_intent(standing("b")).unwrap();
        assert_eq!(b, 2);
        drop(j2);
        let j3 = Journal::open(d.path()).unwrap();
        assert_eq!(j3.pending().len(), 2);
    }

    fn line_of(id: u64) -> Vec<u8> {
        format!("{{\"revert\":{id}}}\n").into_bytes()
    }

    fn write_half_then_fail(f: &mut File, line: &[u8]) -> io::Result<()> {
        f.write_all(&line[..line.len() / 2])?;
        Err(io::Error::other("injected write failure"))
    }

    fn file_bytes(d: &TempDir) -> Vec<u8> {
        std::fs::read(d.path().join("journal.jsonl")).unwrap()
    }

    #[test]
    fn failed_write_with_successful_rollback_leaves_journal_usable() {
        let d = TempDir::new();
        let mut j = Journal::open(d.path()).unwrap();
        j.record_intent(standing("a")).unwrap();
        let before = file_bytes(&d);

        let err = j
            .append_with(&line_of(1), write_half_then_fail, |f, start| {
                f.set_len(start)
            })
            .unwrap_err();
        assert!(err.to_string().contains("injected write failure"));
        assert!(!j.is_poisoned());
        assert_eq!(file_bytes(&d), before, "no fragment left on disk");

        let b = j.record_intent(standing("b")).unwrap();
        assert_eq!(b, 2);
        drop(j);
        let j = Journal::open(d.path()).unwrap();
        assert_eq!(j.pending().len(), 2);
        assert_eq!(j.skipped_lines(), 0);
    }

    #[test]
    fn failed_write_with_failed_rollback_poisons_the_journal() {
        let d = TempDir::new();
        let mut j = Journal::open(d.path()).unwrap();
        let a = j.record_intent(standing("a")).unwrap();
        let before = file_bytes(&d);

        let err = j
            .append_with(&line_of(a), write_half_then_fail, |_, _| {
                Err(io::Error::other("injected rollback failure"))
            })
            .unwrap_err();
        assert!(
            err.to_string().contains("injected write failure"),
            "caller gets the original write error, got: {err}"
        );
        assert!(j.is_poisoned());

        let fragment = file_bytes(&d);
        assert!(fragment.len() > before.len(), "the fragment is on disk");
        assert!(!fragment.ends_with(b"\n"));

        assert!(j.record_intent(standing("b")).is_err());
        assert!(j.mark_reverted(a).is_err());
        assert_eq!(
            file_bytes(&d),
            fragment,
            "poisoned journal never touches the file"
        );
        assert_eq!(j.pending().len(), 1, "in-memory state unchanged");
    }

    #[test]
    fn reopening_a_poisoned_journal_repairs_the_tail() {
        let d = TempDir::new();
        let mut j = Journal::open(d.path()).unwrap();
        let a = j.record_intent(standing("a")).unwrap();
        let _ = j.append_with(&line_of(a), write_half_then_fail, |_, _| {
            Err(io::Error::other("injected rollback failure"))
        });
        assert!(j.is_poisoned());
        drop(j);

        let mut j = Journal::open(d.path()).unwrap();
        assert!(!j.is_poisoned());
        assert_eq!(
            j.skipped_lines(),
            1,
            "the fragment is counted and truncated"
        );
        assert_eq!(j.pending().len(), 1);
        let b = j.record_intent(standing("b")).unwrap();
        assert_eq!(b, 2);
        drop(j);
        let j = Journal::open(d.path()).unwrap();
        assert_eq!(j.pending().len(), 2);
        assert_eq!(j.skipped_lines(), 0);
    }
}
