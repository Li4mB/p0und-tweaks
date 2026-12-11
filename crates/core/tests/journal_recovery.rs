//! Crash-recovery behaviour of the journal: torn and corrupt lines.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use p0und_core::game::Game;
use p0und_core::journal::{Journal, NewEntry, Scope};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        static N: AtomicU32 = AtomicU32::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let p = std::env::temp_dir().join(format!(
            "p0und-journal-it-{}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst),
            nanos
        ));
        std::fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }
    fn path(&self) -> &Path {
        &self.0
    }
    fn file(&self) -> PathBuf {
        self.0.join("journal.jsonl")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn entry(tweak: &str) -> NewEntry {
    NewEntry {
        tweak_id: tweak.to_string(),
        scope: Scope::Session {
            game: Game::Fortnite,
        },
        key: format!("key-{tweak}"),
        original: Some("old".to_string()),
        applied: "new".to_string(),
    }
}

fn append_raw(path: &Path, bytes: &[u8]) {
    let mut f = std::fs::OpenOptions::new().append(true).open(path).unwrap();
    f.write_all(bytes).unwrap();
}

fn tweak_ids(j: &Journal) -> Vec<String> {
    j.pending().iter().map(|e| e.tweak_id.clone()).collect()
}

#[test]
fn torn_tail_is_repaired_and_never_glued_to_a_new_record() {
    let d = TempDir::new();
    {
        let mut j = Journal::open(d.path()).unwrap();
        j.record_intent(entry("one")).unwrap();
        j.record_intent(entry("two")).unwrap();
    }
    // Power loss mid-write: half a record, no newline.
    append_raw(&d.file(), br#"{"id":3,"tweak_id":"torn","scope":{"Sess"#);

    {
        let mut j = Journal::open(d.path()).unwrap();
        assert_eq!(tweak_ids(&j), vec!["two", "one"]);
        assert_eq!(j.skipped_lines(), 1, "the torn fragment is counted once");
        let id = j.record_intent(entry("three")).unwrap();
        assert_eq!(id, 3, "the unacknowledged torn id is free to reuse");
    }

    let j = Journal::open(d.path()).unwrap();
    assert_eq!(tweak_ids(&j), vec!["three", "two", "one"]);
    assert_eq!(j.skipped_lines(), 0, "the fragment was truncated away");
    let text = std::fs::read_to_string(d.file()).unwrap();
    assert!(!text.contains("torn"));
    assert!(text.ends_with('\n'));
}

#[test]
fn file_that_is_only_a_torn_fragment_is_emptied() {
    let d = TempDir::new();
    std::fs::write(d.file(), br#"{"id":1,"tweak_id":"x""#).unwrap();
    let mut j = Journal::open(d.path()).unwrap();
    assert!(j.pending().is_empty());
    assert_eq!(j.skipped_lines(), 1);
    assert_eq!(j.record_intent(entry("a")).unwrap(), 1);
    drop(j);
    let j = Journal::open(d.path()).unwrap();
    assert_eq!(tweak_ids(&j), vec!["a"]);
    assert_eq!(j.skipped_lines(), 0);
}

#[test]
fn torn_tail_cut_inside_a_multibyte_character_is_handled() {
    let d = TempDir::new();
    {
        let mut j = Journal::open(d.path()).unwrap();
        j.record_intent(entry("one")).unwrap();
    }
    // 0xE2 0x82 is the start of a three-byte character, cut short.
    append_raw(&d.file(), b"{\"id\":2,\"tweak_id\":\"\xE2\x82");
    let j = Journal::open(d.path()).unwrap();
    assert_eq!(tweak_ids(&j), vec!["one"]);
    assert_eq!(j.skipped_lines(), 1);
}

#[test]
fn torn_revert_record_leaves_the_entry_pending() {
    let d = TempDir::new();
    {
        let mut j = Journal::open(d.path()).unwrap();
        j.record_intent(entry("one")).unwrap();
    }
    append_raw(&d.file(), b"{\"reve");
    let j = Journal::open(d.path()).unwrap();
    assert_eq!(
        tweak_ids(&j),
        vec!["one"],
        "unconfirmed revert: still pending"
    );
}

#[test]
fn corrupt_line_in_the_middle_is_skipped_and_later_entries_load() {
    let d = TempDir::new();
    {
        let mut j = Journal::open(d.path()).unwrap();
        j.record_intent(entry("one")).unwrap();
    }
    append_raw(&d.file(), b"this is not json\n");
    {
        let mut j = Journal::open(d.path()).unwrap();
        assert_eq!(j.skipped_lines(), 1);
        j.record_intent(entry("two")).unwrap();
    }
    let j = Journal::open(d.path()).unwrap();
    assert_eq!(tweak_ids(&j), vec!["two", "one"]);
    assert_eq!(
        j.skipped_lines(),
        1,
        "a mid-file bad line stays and is recounted"
    );
}

#[test]
fn blank_lines_are_ignored_not_counted() {
    let d = TempDir::new();
    {
        let mut j = Journal::open(d.path()).unwrap();
        j.record_intent(entry("one")).unwrap();
    }
    append_raw(&d.file(), b"\n\n");
    let j = Journal::open(d.path()).unwrap();
    assert_eq!(tweak_ids(&j), vec!["one"]);
    assert_eq!(j.skipped_lines(), 0);
}

#[test]
fn ids_continue_from_the_highest_seen_when_a_middle_line_is_corrupt() {
    let d = TempDir::new();
    {
        let mut j = Journal::open(d.path()).unwrap();
        j.record_intent(entry("one")).unwrap();
        j.record_intent(entry("two")).unwrap();
    }
    let text = std::fs::read_to_string(d.file()).unwrap();
    let mut lines: Vec<&str> = text.lines().collect();
    lines[0] = "garbage";
    std::fs::write(d.file(), lines.join("\n") + "\n").unwrap();
    let mut j = Journal::open(d.path()).unwrap();
    assert_eq!(tweak_ids(&j), vec!["two"]);
    assert_eq!(j.record_intent(entry("three")).unwrap(), 3);
}

#[test]
fn stale_revert_for_a_corrupted_highest_entry_cannot_revert_a_reused_id() {
    let d = TempDir::new();
    {
        let mut j = Journal::open(d.path()).unwrap();
        j.record_intent(entry("one")).unwrap();
        j.record_intent(entry("two")).unwrap();
        let three = j.record_intent(entry("three")).unwrap();
        assert_eq!(three, 3);
        j.mark_reverted(three).unwrap();
    }
    // Corrupt the line of entry 3 (the revert record for 3 stays after it).
    let text = std::fs::read_to_string(d.file()).unwrap();
    let mut lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 4);
    lines[2] = "garbage";
    std::fs::write(d.file(), lines.join("\n") + "\n").unwrap();

    let new_id = {
        let mut j = Journal::open(d.path()).unwrap();
        assert_eq!(j.skipped_lines(), 1);
        j.record_intent(entry("four")).unwrap()
    };
    assert_eq!(
        new_id, 4,
        "ids must clear every id seen, including revert records"
    );

    let j = Journal::open(d.path()).unwrap();
    assert!(!j.entry(4).unwrap().reverted);
    assert_eq!(tweak_ids(&j), vec!["four", "two", "one"]);
}
