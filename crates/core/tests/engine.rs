//! Engine behaviour against `FakeSystem`: apply, write-ahead, revert.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use p0und_core::engine::{Engine, EngineError, RevertReport};
use p0und_core::game::Game;
use p0und_core::journal::{Journal, NewEntry, Scope};
use p0und_core::state::{FakeSystem, Hive, StateKey, SysError, SystemState};
use p0und_core::tweak::{Cadence, Evidence, Risk, TweakSpec};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        static N: AtomicU32 = AtomicU32::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let p = std::env::temp_dir().join(format!(
            "p0und-engine-it-{}-{}-{}",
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
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn reg(name: &str) -> StateKey {
    StateKey::Registry {
        hive: Hive::Hkcu,
        path: "Software\\p0und-test".to_string(),
        name: name.to_string(),
    }
}

fn spec(id: &'static str, sets: Vec<(StateKey, &str)>) -> TweakSpec {
    TweakSpec {
        id,
        title: "test tweak",
        risk: Risk::None,
        evidence: Evidence::Proven,
        cadence: Cadence::PerSession,
        sets: sets.into_iter().map(|(k, v)| (k, v.to_string())).collect(),
        needs_reboot: false,
        source: "test",
        default_enabled: false,
        requires: vec![],
    }
}

const FORTNITE: Scope = Scope::Session {
    game: Game::Fortnite,
};

#[test]
fn apply_then_revert_restores_existing_value() {
    let d = TempDir::new();
    let mut j = Journal::open(d.path()).unwrap();
    let mut sys = FakeSystem::new().with(reg("a"), "old");
    let ids = Engine::new(&mut sys, &mut j)
        .apply(&spec("t", vec![(reg("a"), "new")]), FORTNITE)
        .unwrap();
    assert_eq!(ids.len(), 1);
    assert_eq!(sys.get(&reg("a")).map(String::as_str), Some("new"));

    let report = Engine::new(&mut sys, &mut j).revert_where(|_| true);
    assert_eq!(
        report,
        RevertReport {
            reverted: 1,
            failed: vec![]
        }
    );
    assert_eq!(sys.get(&reg("a")).map(String::as_str), Some("old"));
    assert!(j.pending().is_empty());
}

#[test]
fn apply_then_revert_restores_absence() {
    let d = TempDir::new();
    let mut j = Journal::open(d.path()).unwrap();
    let mut sys = FakeSystem::new();
    Engine::new(&mut sys, &mut j)
        .apply(&spec("t", vec![(reg("a"), "new")]), Scope::Standing)
        .unwrap();
    assert!(sys.get(&reg("a")).is_some());
    assert_eq!(j.pending()[0].original, None);

    let report = Engine::new(&mut sys, &mut j).revert_where(|_| true);
    assert_eq!(report.reverted, 1);
    assert!(sys.get(&reg("a")).is_none(), "key removed again");
}

#[test]
fn write_failure_leaves_entry_pending_and_revert_restores_original() {
    let d = TempDir::new();
    let mut j = Journal::open(d.path()).unwrap();
    let mut sys = FakeSystem::new().with(reg("a"), "old");
    sys.fail_next_write();
    let err = Engine::new(&mut sys, &mut j)
        .apply(&spec("t", vec![(reg("a"), "new")]), FORTNITE)
        .unwrap_err();
    let EngineError::Write { applied, source } = err else {
        panic!("expected Write error, got {err:?}");
    };
    assert_eq!(applied.len(), 1);
    assert!(matches!(source, SysError::Io(_)));
    assert_eq!(
        sys.get(&reg("a")).map(String::as_str),
        Some("old"),
        "failed write changed nothing"
    );
    assert_eq!(j.pending().len(), 1, "intent was journalled first");

    let report = Engine::new(&mut sys, &mut j).revert_where(|_| true);
    assert_eq!(report.reverted, 1);
    assert_eq!(sys.get(&reg("a")).map(String::as_str), Some("old"));
    assert!(j.pending().is_empty());
}

#[test]
fn spec_of_three_keys_journals_three_entries() {
    let d = TempDir::new();
    let mut j = Journal::open(d.path()).unwrap();
    let mut sys = FakeSystem::new();
    let ids = Engine::new(&mut sys, &mut j)
        .apply(
            &spec("t", vec![(reg("a"), "1"), (reg("b"), "2"), (reg("c"), "3")]),
            FORTNITE,
        )
        .unwrap();
    assert_eq!(ids.len(), 3);
    assert_eq!(j.pending().len(), 3);
    assert_eq!(sys.writes(), 3);
    for id in &ids {
        let e = j.entry(*id).unwrap();
        assert_eq!(e.tweak_id, "t");
        assert_eq!(e.scope, FORTNITE);
        assert_eq!(e.original, None);
    }
    assert_eq!(j.entry(ids[1]).unwrap().key, reg("b").to_text());
    assert_eq!(j.entry(ids[1]).unwrap().applied, "2");
}

#[test]
fn newest_first_revert_restores_oldest_original_when_key_set_twice() {
    let d = TempDir::new();
    let mut j = Journal::open(d.path()).unwrap();
    let mut sys = FakeSystem::new().with(reg("a"), "orig");
    {
        let mut e = Engine::new(&mut sys, &mut j);
        e.apply(&spec("t1", vec![(reg("a"), "first")]), Scope::Standing)
            .unwrap();
        e.apply(&spec("t2", vec![(reg("a"), "second")]), Scope::Standing)
            .unwrap();
    }
    assert_eq!(sys.get(&reg("a")).map(String::as_str), Some("second"));
    let report = Engine::new(&mut sys, &mut j).revert_where(|_| true);
    assert_eq!(report.reverted, 2);
    assert_eq!(sys.get(&reg("a")).map(String::as_str), Some("orig"));
}

#[test]
fn state_key_text_round_trips_for_every_variant() {
    let keys = vec![
        StateKey::Registry {
            hive: Hive::Hklm,
            path: "SOFTWARE\\Micro\"soft\\\u{00fc}ber \u{1F3AE}".to_string(),
            name: "Na\"me\\with\u{4e2d}\u{6587}".to_string(),
        },
        StateKey::Registry {
            hive: Hive::Hkcu,
            path: String::new(),
            name: String::new(),
        },
        StateKey::PowerSetting {
            scheme: "381b4222-f694-41f0-9685-ff5bb260df2e".to_string(),
            subgroup: "sub\"group".to_string(),
            setting: "set\\ting".to_string(),
            ac: true,
        },
        StateKey::PowerSetting {
            scheme: "s".to_string(),
            subgroup: "g".to_string(),
            setting: "x".to_string(),
            ac: false,
        },
        StateKey::ActivePowerScheme,
        StateKey::IniKey {
            file: PathBuf::from("C:\\Users\\J\u{00f6}e \"Q\"\\AppData\\Local\\Game\\Saved.ini"),
            section: "[/Script/Engine.\"Foo\"]".to_string(),
            key: "r.\\Key=\u{1F600}".to_string(),
        },
        StateKey::ServiceRunning {
            name: "Wlan\"Auto\\Config\u{00e9}".to_string(),
        },
        StateKey::Shell {
            id: "taskbar\"\\\u{2603}".to_string(),
        },
        StateKey::Vibrance {
            display: "\\\\.\\DISPLAY1 \"\u{00e4}\"".to_string(),
        },
        StateKey::DisplayMode {
            device: "\\\\.\\DISPLAY2\u{1F5A5}".to_string(),
        },
        StateKey::NvScaling {
            device: "\\\\.\\DISPLAY3 \"\u{00e9}\"".to_string(),
        },
        StateKey::ProcSettings {
            pid: u32::MAX,
            created: u64::MAX,
            image: "we\"ird\\ n\u{00e4}me \u{540d}\u{1F680}.exe".to_string(),
        },
        StateKey::ProcSettings {
            pid: 0,
            created: 0,
            image: String::new(),
        },
    ];
    for k in keys {
        let text = k.to_text();
        assert_eq!(StateKey::from_text(&text), Some(k.clone()), "text: {text}");
    }
}

#[test]
fn state_key_from_text_rejects_garbage() {
    assert_eq!(StateKey::from_text(""), None);
    assert_eq!(StateKey::from_text("not json"), None);
    assert_eq!(StateKey::from_text("{\"t\":\"Nope\"}"), None);
    assert_eq!(StateKey::from_text("{}"), None);
}

#[test]
fn midway_write_failure_leaves_journalled_entries_pending_and_revert_restores_all() {
    let d = TempDir::new();
    let mut j = Journal::open(d.path()).unwrap();
    let mut sys = FakeSystem::new().with(reg("a"), "oa").with(reg("b"), "ob");
    // First write succeeds, second fails, third is never attempted.
    sys.fail_write_after(1);
    let err = Engine::new(&mut sys, &mut j)
        .apply(
            &spec("t", vec![(reg("a"), "1"), (reg("b"), "2"), (reg("c"), "3")]),
            FORTNITE,
        )
        .unwrap_err();
    let EngineError::Write { applied, .. } = err else {
        panic!("expected Write error, got {err:?}");
    };
    assert_eq!(applied.len(), 2, "first key plus the failed second key");
    assert_eq!(j.pending().len(), 2, "third key was never journalled");
    assert_eq!(sys.get(&reg("a")).map(String::as_str), Some("1"));
    assert_eq!(sys.get(&reg("b")).map(String::as_str), Some("ob"));
    assert!(sys.get(&reg("c")).is_none());

    let report = Engine::new(&mut sys, &mut j).revert_where(|_| true);
    assert_eq!(report.reverted, 2);
    assert!(report.failed.is_empty());
    assert_eq!(sys.get(&reg("a")).map(String::as_str), Some("oa"));
    assert_eq!(sys.get(&reg("b")).map(String::as_str), Some("ob"));
    assert!(sys.get(&reg("c")).is_none());
    assert!(j.pending().is_empty());
}

#[test]
fn revert_is_unconditional_even_if_value_changed_externally() {
    let d = TempDir::new();
    let mut j = Journal::open(d.path()).unwrap();
    let mut sys = FakeSystem::new().with(reg("a"), "old");
    Engine::new(&mut sys, &mut j)
        .apply(&spec("t", vec![(reg("a"), "new")]), Scope::Standing)
        .unwrap();
    sys.write(&reg("a"), "someone-else").unwrap();
    let report = Engine::new(&mut sys, &mut j).revert_where(|_| true);
    assert_eq!(report.reverted, 1);
    assert_eq!(sys.get(&reg("a")).map(String::as_str), Some("old"));
}

#[test]
fn revert_where_filter_selects_by_scope() {
    let d = TempDir::new();
    let mut j = Journal::open(d.path()).unwrap();
    let mut sys = FakeSystem::new().with(reg("s"), "s0").with(reg("p"), "p0");
    {
        let mut e = Engine::new(&mut sys, &mut j);
        e.apply(&spec("standing", vec![(reg("s"), "s1")]), Scope::Standing)
            .unwrap();
        e.apply(&spec("session", vec![(reg("p"), "p1")]), FORTNITE)
            .unwrap();
    }
    let report = Engine::new(&mut sys, &mut j).revert_where(|e| e.scope == FORTNITE);
    assert_eq!(report.reverted, 1);
    assert_eq!(sys.get(&reg("p")).map(String::as_str), Some("p0"));
    assert_eq!(sys.get(&reg("s")).map(String::as_str), Some("s1"));
    let pending = j.pending();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].scope, Scope::Standing);
}

#[test]
fn bad_key_text_stays_pending_and_is_reported() {
    let d = TempDir::new();
    let mut j = Journal::open(d.path()).unwrap();
    let bad = j
        .record_intent(NewEntry {
            tweak_id: "bad".to_string(),
            scope: Scope::Standing,
            key: "this is not a state key".to_string(),
            original: Some("x".to_string()),
            applied: "y".to_string(),
        })
        .unwrap();
    let mut sys = FakeSystem::new().with(reg("a"), "old");
    Engine::new(&mut sys, &mut j)
        .apply(&spec("t", vec![(reg("a"), "new")]), Scope::Standing)
        .unwrap();

    let report = Engine::new(&mut sys, &mut j).revert_where(|_| true);
    assert_eq!(report.reverted, 1, "the good entry is still reverted");
    assert_eq!(report.failed.len(), 1);
    assert_eq!(report.failed[0].0, bad);
    assert_eq!(sys.get(&reg("a")).map(String::as_str), Some("old"));
    let pending = j.pending();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].id, bad);

    let err = Engine::new(&mut sys, &mut j).revert_entry(bad).unwrap_err();
    assert!(matches!(err, EngineError::BadKey(id, _) if id == bad));
}

#[test]
fn revert_of_already_reverted_or_unknown_id() {
    let d = TempDir::new();
    let mut j = Journal::open(d.path()).unwrap();
    let mut sys = FakeSystem::new().with(reg("a"), "old");
    let ids = Engine::new(&mut sys, &mut j)
        .apply(&spec("t", vec![(reg("a"), "new")]), Scope::Standing)
        .unwrap();
    {
        let mut e = Engine::new(&mut sys, &mut j);
        e.revert_entry(ids[0]).unwrap();
        e.revert_entry(ids[0]).unwrap();
        assert!(matches!(
            e.revert_entry(999),
            Err(EngineError::UnknownEntry(999))
        ));
    }
    assert_eq!(sys.get(&reg("a")).map(String::as_str), Some("old"));
    assert_eq!(sys.writes(), 2, "apply plus one restore; no second restore");
}

#[test]
fn apply_twice_for_same_key_then_revert_all_restores_first_original() {
    let d = TempDir::new();
    let mut j = Journal::open(d.path()).unwrap();
    let mut sys = FakeSystem::new().with(reg("a"), "first-original");
    let s = spec("t", vec![(reg("a"), "v")]);
    {
        let mut e = Engine::new(&mut sys, &mut j);
        e.apply(&s, FORTNITE).unwrap();
        e.apply(&s, FORTNITE).unwrap();
    }
    assert_eq!(j.pending().len(), 2);
    assert_eq!(j.pending()[0].original.as_deref(), Some("v"));
    let report = Engine::new(&mut sys, &mut j).revert_where(|_| true);
    assert_eq!(report.reverted, 2);
    assert_eq!(
        sys.get(&reg("a")).map(String::as_str),
        Some("first-original")
    );
}

#[cfg(windows)]
#[test]
fn unserialisable_key_is_rejected_before_any_change() {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;

    let d = TempDir::new();
    let mut j = Journal::open(d.path()).unwrap();
    let mut sys = FakeSystem::new();
    // An unpaired surrogate is valid in a Windows path but not in Unicode.
    let bad_path = PathBuf::from(OsString::from_wide(&[0x41, 0xD800, 0x42]));
    let bad = StateKey::IniKey {
        file: bad_path,
        section: "s".to_string(),
        key: "k".to_string(),
    };
    let err = Engine::new(&mut sys, &mut j)
        .apply(&spec("t", vec![(reg("a"), "1"), (bad, "2")]), FORTNITE)
        .unwrap_err();
    assert!(matches!(err, EngineError::UnserialisableKey(_)), "{err:?}");
    assert!(j.pending().is_empty());
    assert!(j.entry(1).is_none(), "no journal entry at all");
    assert_eq!(sys.writes(), 0);
    assert!(sys.get(&reg("a")).is_none(), "the good key was not applied");
}

/// Key `a` is `orig`, then set to `v1` (entry 1) and `v2` (entry 2).
fn twice_applied(j: &mut Journal, sys: &mut FakeSystem) -> (u64, u64) {
    let mut e = Engine::new(sys, j);
    let one = e
        .apply(&spec("t1", vec![(reg("a"), "v1")]), Scope::Standing)
        .unwrap()[0];
    let two = e
        .apply(&spec("t2", vec![(reg("a"), "v2")]), Scope::Standing)
        .unwrap()[0];
    (one, two)
}

#[test]
fn failed_newer_revert_blocks_older_entry_for_same_key() {
    let d = TempDir::new();
    let mut j = Journal::open(d.path()).unwrap();
    let mut sys = FakeSystem::new().with(reg("a"), "orig");
    let (one, two) = twice_applied(&mut j, &mut sys);

    sys.fail_next_write();
    let report = Engine::new(&mut sys, &mut j).revert_where(|_| true);
    assert_eq!(report.reverted, 0);
    let failed_ids: Vec<u64> = report.failed.iter().map(|f| f.0).collect();
    assert_eq!(failed_ids, vec![two, one], "newest first");
    assert!(
        report.failed[1].1.contains(&format!("newer entry {two}")),
        "{}",
        report.failed[1].1
    );
    assert_eq!(sys.get(&reg("a")).map(String::as_str), Some("v2"));
    assert_eq!(j.pending().len(), 2);

    let report = Engine::new(&mut sys, &mut j).revert_where(|_| true);
    assert_eq!(report.reverted, 2);
    assert!(report.failed.is_empty());
    assert_eq!(sys.get(&reg("a")).map(String::as_str), Some("orig"));
    assert!(j.pending().is_empty());
}

#[test]
fn failed_revert_does_not_block_other_keys() {
    let d = TempDir::new();
    let mut j = Journal::open(d.path()).unwrap();
    let mut sys = FakeSystem::new().with(reg("a"), "oa").with(reg("b"), "ob");
    Engine::new(&mut sys, &mut j)
        .apply(
            &spec("t", vec![(reg("a"), "1"), (reg("b"), "2")]),
            Scope::Standing,
        )
        .unwrap();
    sys.fail_next_write(); // newest entry (b) fails
    let report = Engine::new(&mut sys, &mut j).revert_where(|_| true);
    assert_eq!(report.reverted, 1);
    assert_eq!(report.failed.len(), 1);
    assert_eq!(sys.get(&reg("a")).map(String::as_str), Some("oa"));
    assert_eq!(sys.get(&reg("b")).map(String::as_str), Some("2"));
}

#[test]
fn revert_entry_refuses_while_newer_pending_entry_exists() {
    let d = TempDir::new();
    let mut j = Journal::open(d.path()).unwrap();
    let mut sys = FakeSystem::new().with(reg("a"), "orig");
    let (one, two) = twice_applied(&mut j, &mut sys);
    let writes = sys.writes();

    let mut e = Engine::new(&mut sys, &mut j);
    let err = e.revert_entry(one).unwrap_err();
    assert!(
        matches!(err, EngineError::BlockedByNewer { id, newer } if id == one && newer == two),
        "{err:?}"
    );
    assert_eq!(sys.writes(), writes, "nothing was written");
    assert_eq!(j.pending().len(), 2);

    let mut e = Engine::new(&mut sys, &mut j);
    e.revert_entry(two).unwrap();
    e.revert_entry(one).unwrap();
    assert_eq!(sys.get(&reg("a")).map(String::as_str), Some("orig"));
}

#[test]
fn restore_failure_keeps_entry_pending_and_retry_succeeds() {
    let d = TempDir::new();
    let mut j = Journal::open(d.path()).unwrap();
    let mut sys = FakeSystem::new().with(reg("a"), "old");
    let ids = Engine::new(&mut sys, &mut j)
        .apply(&spec("t", vec![(reg("a"), "new")]), Scope::Standing)
        .unwrap();

    sys.fail_next_write();
    let err = Engine::new(&mut sys, &mut j)
        .revert_entry(ids[0])
        .unwrap_err();
    assert!(
        matches!(err, EngineError::Restore { id, .. } if id == ids[0]),
        "{err:?}"
    );
    assert_eq!(j.pending().len(), 1);
    assert_eq!(sys.get(&reg("a")).map(String::as_str), Some("new"));

    Engine::new(&mut sys, &mut j).revert_entry(ids[0]).unwrap();
    assert_eq!(sys.get(&reg("a")).map(String::as_str), Some("old"));
    assert!(j.pending().is_empty());
}

#[test]
fn read_failure_aborts_before_anything_is_journalled() {
    let d = TempDir::new();
    let mut j = Journal::open(d.path()).unwrap();
    let mut sys = FakeSystem::new();
    sys.fail_next_read();
    let err = Engine::new(&mut sys, &mut j)
        .apply(
            &spec("t", vec![(reg("a"), "1"), (reg("b"), "2")]),
            Scope::Standing,
        )
        .unwrap_err();
    assert!(matches!(err, EngineError::Read(SysError::Io(_))), "{err:?}");
    assert!(j.entry(1).is_none());
    assert_eq!(sys.writes(), 0);
}

// ---- apply_value ----

#[test]
fn apply_value_journals_a_supplied_original_and_revert_restores_it() {
    let d = TempDir::new();
    let mut j = Journal::open(d.path()).unwrap();
    let mut sys = FakeSystem::new().with(reg("a"), "live");
    let id = Engine::new(&mut sys, &mut j)
        .apply_value(
            "dev-mode",
            FORTNITE,
            &reg("a"),
            "demoted",
            Some(Some("baseline".to_string())),
        )
        .unwrap();
    let e = j.entry(id).unwrap();
    assert_eq!(e.tweak_id, "dev-mode");
    assert_eq!(e.scope, FORTNITE);
    assert_eq!(e.key, reg("a").to_text());
    assert_eq!(e.original.as_deref(), Some("baseline"));
    assert_eq!(e.applied, "demoted");
    assert_eq!(sys.get(&reg("a")).map(String::as_str), Some("demoted"));

    let report = Engine::new(&mut sys, &mut j).revert_where(|_| true);
    assert_eq!(report.reverted, 1);
    assert_eq!(
        sys.get(&reg("a")).map(String::as_str),
        Some("baseline"),
        "the supplied original, not the live value"
    );
}

#[test]
fn apply_value_supplied_absent_original_removes_on_revert() {
    let d = TempDir::new();
    let mut j = Journal::open(d.path()).unwrap();
    let mut sys = FakeSystem::new().with(reg("a"), "live");
    let id = Engine::new(&mut sys, &mut j)
        .apply_value("t", Scope::Standing, &reg("a"), "x", Some(None))
        .unwrap();
    assert_eq!(j.entry(id).unwrap().original, None);
    Engine::new(&mut sys, &mut j).revert_entry(id).unwrap();
    assert!(sys.get(&reg("a")).is_none());
}

#[test]
fn apply_value_without_original_reads_the_system_like_apply() {
    let d = TempDir::new();
    let mut j = Journal::open(d.path()).unwrap();
    let mut sys = FakeSystem::new().with(reg("a"), "old");
    let id = Engine::new(&mut sys, &mut j)
        .apply_value("t", FORTNITE, &reg("a"), "new", None)
        .unwrap();
    assert_eq!(j.entry(id).unwrap().original.as_deref(), Some("old"));
    assert_eq!(sys.get(&reg("a")).map(String::as_str), Some("new"));
    Engine::new(&mut sys, &mut j).revert_where(|_| true);
    assert_eq!(sys.get(&reg("a")).map(String::as_str), Some("old"));

    // Read failure: nothing journalled, nothing written.
    sys.fail_next_read();
    let err = Engine::new(&mut sys, &mut j)
        .apply_value("t", FORTNITE, &reg("b"), "new", None)
        .unwrap_err();
    assert!(matches!(err, EngineError::Read(_)), "{err:?}");
    assert!(j.pending().is_empty());
    assert!(sys.get(&reg("b")).is_none());
}

#[test]
fn apply_value_write_failure_leaves_entry_pending_and_revert_restores() {
    let d = TempDir::new();
    let mut j = Journal::open(d.path()).unwrap();
    let mut sys = FakeSystem::new().with(reg("a"), "old");
    sys.fail_next_write();
    let err = Engine::new(&mut sys, &mut j)
        .apply_value("t", FORTNITE, &reg("a"), "new", Some(Some("base".into())))
        .unwrap_err();
    let EngineError::Write { applied, .. } = err else {
        panic!("expected Write, got {err:?}");
    };
    assert_eq!(applied.len(), 1);
    assert_eq!(j.pending().len(), 1);
    assert_eq!(sys.get(&reg("a")).map(String::as_str), Some("old"));
    let report = Engine::new(&mut sys, &mut j).revert_where(|_| true);
    assert_eq!(report.reverted, 1);
    assert_eq!(sys.get(&reg("a")).map(String::as_str), Some("base"));
}

/// Records how many journal lines were on disk at each write.
struct Recording {
    inner: FakeSystem,
    journal_file: PathBuf,
    lines_at_write: Vec<usize>,
}

impl SystemState for Recording {
    fn read(&self, k: &StateKey) -> Result<Option<String>, SysError> {
        self.inner.read(k)
    }
    fn write(&mut self, k: &StateKey, v: &str) -> Result<(), SysError> {
        let text = std::fs::read_to_string(&self.journal_file).unwrap_or_default();
        self.lines_at_write.push(text.lines().count());
        self.inner.write(k, v)
    }
    fn remove(&mut self, k: &StateKey) -> Result<(), SysError> {
        self.inner.remove(k)
    }
}

#[test]
fn apply_value_journals_before_it_writes() {
    let d = TempDir::new();
    let mut j = Journal::open(d.path()).unwrap();
    let mut sys = Recording {
        inner: FakeSystem::new(),
        journal_file: d.path().join("journal.jsonl"),
        lines_at_write: vec![],
    };
    Engine::new(&mut sys, &mut j)
        .apply_value("t", FORTNITE, &reg("a"), "1", Some(Some("0".into())))
        .unwrap();
    Engine::new(&mut sys, &mut j)
        .apply_value("t", FORTNITE, &reg("b"), "1", None)
        .unwrap();
    assert_eq!(
        sys.lines_at_write,
        vec![1, 2],
        "each intent is on disk before its write"
    );
}

#[cfg(windows)]
#[test]
fn apply_value_refuses_an_unserialisable_key_with_nothing_changed() {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;

    let d = TempDir::new();
    let mut j = Journal::open(d.path()).unwrap();
    let mut sys = FakeSystem::new();
    let bad = StateKey::IniKey {
        file: PathBuf::from(OsString::from_wide(&[0x41, 0xD800, 0x42])),
        section: "s".to_string(),
        key: "k".to_string(),
    };
    for original in [None, Some(Some("0".to_string()))] {
        let err = Engine::new(&mut sys, &mut j)
            .apply_value("t", FORTNITE, &bad, "1", original)
            .unwrap_err();
        assert!(matches!(err, EngineError::UnserialisableKey(_)), "{err:?}");
    }
    assert!(j.entry(1).is_none());
    assert_eq!(sys.writes(), 0);
}

#[test]
fn engine_exposes_read_only_views() {
    let d = TempDir::new();
    let mut j = Journal::open(d.path()).unwrap();
    let mut sys = FakeSystem::new().with(reg("a"), "v");
    let mut e = Engine::new(&mut sys, &mut j);
    let id = e.apply_value("t", FORTNITE, &reg("b"), "1", None).unwrap();
    assert_eq!(e.sys().read(&reg("a")).unwrap().as_deref(), Some("v"));
    assert!(!e.journal().entry(id).unwrap().reverted);
}
