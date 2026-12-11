//! `ProcTable`: the live process table fed by start/stop events and
//! reconciled with full snapshots.

use p0und_core::devmode::ProcInfo;
use p0und_core::proctable::{ProcEvent, ProcTable};

fn p(pid: u32, ppid: u32, image: &str) -> ProcInfo {
    ProcInfo {
        pid,
        ppid,
        image: image.to_string(),
    }
}

#[test]
fn new_table_is_empty() {
    let t = ProcTable::new();
    assert_eq!(t.len(), 0);
    assert!(t.is_empty());
    assert!(t.snapshot().is_empty());
}

#[test]
fn started_then_stopped_in_order() {
    let mut t = ProcTable::new();
    t.apply(ProcEvent::Started(p(10, 1, "a.exe")));
    t.apply(ProcEvent::Started(p(20, 10, "b.exe")));
    assert_eq!(t.len(), 2);
    t.apply(ProcEvent::Stopped { pid: 10 });
    assert_eq!(t.snapshot(), vec![p(20, 10, "b.exe")]);
    t.apply(ProcEvent::Stopped { pid: 20 });
    assert!(t.is_empty());
}

#[test]
fn started_replaces_an_existing_pid_on_reuse() {
    let mut t = ProcTable::new();
    t.apply(ProcEvent::Started(p(42, 1, "old.exe")));
    // Stop lost, pid reused: the new start wins.
    t.apply(ProcEvent::Started(p(
        42,
        7,
        "FortniteClient-Win64-Shipping.exe",
    )));
    assert_eq!(
        t.snapshot(),
        vec![p(42, 7, "FortniteClient-Win64-Shipping.exe")]
    );
    assert_eq!(t.len(), 1);
}

#[test]
fn stop_of_an_unknown_pid_is_ignored() {
    let mut t = ProcTable::new();
    t.apply(ProcEvent::Stopped { pid: 99 });
    assert!(t.is_empty());
    t.apply(ProcEvent::Started(p(5, 1, "x.exe")));
    t.apply(ProcEvent::Stopped { pid: 6 });
    assert_eq!(t.snapshot(), vec![p(5, 1, "x.exe")]);
}

#[test]
fn snapshot_is_sorted_by_pid() {
    let mut t = ProcTable::new();
    for pid in [300, 4, 1200, 8, 52] {
        t.apply(ProcEvent::Started(p(pid, 0, "x.exe")));
    }
    let pids: Vec<u32> = t.snapshot().iter().map(|p| p.pid).collect();
    assert_eq!(pids, vec![4, 8, 52, 300, 1200]);
}

#[test]
fn replace_all_counts_added_removed_and_changed() {
    let mut t = ProcTable::new();
    t.apply(ProcEvent::Started(p(1, 0, "keep.exe")));
    t.apply(ProcEvent::Started(p(2, 0, "gone.exe")));
    t.apply(ProcEvent::Started(p(3, 0, "old.exe")));
    // 1 unchanged, 2 removed, 3 changed (pid reuse), 4 added.
    let changed = t.replace_all(vec![
        p(4, 1, "new.exe"),
        p(3, 1, "reused.exe"),
        p(1, 0, "keep.exe"),
    ]);
    assert_eq!(changed, 3);
    assert_eq!(
        t.snapshot(),
        vec![
            p(1, 0, "keep.exe"),
            p(3, 1, "reused.exe"),
            p(4, 1, "new.exe")
        ]
    );
}

#[test]
fn replace_all_with_identical_set_changes_nothing() {
    let mut t = ProcTable::new();
    let set = vec![p(1, 0, "a.exe"), p(2, 1, "b.exe")];
    assert_eq!(t.replace_all(set.clone()), 2);
    assert_eq!(t.replace_all(set.clone()), 0);
    assert_eq!(t.replace_all(set.into_iter().rev().collect()), 0);
}

#[test]
fn replace_all_with_duplicate_pids_keeps_the_last() {
    let mut t = ProcTable::new();
    let changed = t.replace_all(vec![p(1, 0, "first.exe"), p(1, 0, "second.exe")]);
    assert_eq!(changed, 1);
    assert_eq!(t.snapshot(), vec![p(1, 0, "second.exe")]);
}

#[test]
fn replace_all_with_empty_clears() {
    let mut t = ProcTable::new();
    t.apply(ProcEvent::Started(p(1, 0, "a.exe")));
    t.apply(ProcEvent::Started(p(2, 0, "b.exe")));
    assert_eq!(t.replace_all(Vec::new()), 2);
    assert!(t.is_empty());
}

#[test]
fn events_after_a_reconcile_apply_on_top_of_it() {
    // Seeding order used by the watcher: events buffered while the snapshot
    // was taken are re-applied after replace_all.
    let mut t = ProcTable::new();
    t.replace_all(vec![p(10, 1, "a.exe"), p(11, 1, "b.exe")]);
    for ev in [
        ProcEvent::Started(p(10, 1, "a.exe")), // already in the snapshot
        ProcEvent::Stopped { pid: 9 },         // exited before the snapshot
        ProcEvent::Stopped { pid: 11 },        // exited after it
        ProcEvent::Started(p(12, 10, "c.exe")),
    ] {
        t.apply(ev);
    }
    assert_eq!(t.snapshot(), vec![p(10, 1, "a.exe"), p(12, 10, "c.exe")]);
}

#[test]
fn get_finds_a_row_by_pid() {
    let mut t = ProcTable::new();
    t.apply(ProcEvent::Started(p(10, 1, "a.exe")));
    assert_eq!(t.get(10).map(|r| r.image.as_str()), Some("a.exe"));
    assert_eq!(t.get(11), None);
    t.apply(ProcEvent::Stopped { pid: 10 });
    assert_eq!(t.get(10), None);
}
