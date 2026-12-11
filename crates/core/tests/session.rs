//! Game tracker, profiles and session manager against `FakeSystem`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use p0und_core::devmode::ProcInfo;
use p0und_core::engine::{Engine, EngineError};
use p0und_core::game::Game;
use p0und_core::journal::{Journal, Scope};
use p0und_core::session::{GameEvent, GameTracker, Profile, SessionManager};
use p0und_core::state::{FakeSystem, Hive, StateKey};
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
            "p0und-session-it-{}-{}-{}",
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

fn spec(id: &'static str, cadence: Cadence, sets: Vec<(StateKey, &str)>) -> TweakSpec {
    TweakSpec {
        id,
        title: "test tweak",
        risk: Risk::None,
        evidence: Evidence::Proven,
        cadence,
        sets: sets.into_iter().map(|(k, v)| (k, v.to_string())).collect(),
        needs_reboot: false,
        source: "test",
        default_enabled: false,
        requires: vec![],
    }
}

fn p(pid: u32, image: &str) -> ProcInfo {
    ProcInfo {
        pid,
        ppid: 1,
        image: image.to_string(),
    }
}

const FN_EXE: &str = "FortniteClient-Win64-Shipping.exe";
const VAL_EXE: &str = "VALORANT-Win64-Shipping.exe";

fn profile(game: Game, ids: &[&str]) -> Profile {
    let mut pr = Profile::new(game);
    pr.tweak_ids = ids.iter().map(|s| s.to_string()).collect();
    pr
}

// ---------------------------------------------------------------- tracker

#[test]
fn launcher_alone_yields_no_event() {
    let mut t = GameTracker::new();
    for _ in 0..4 {
        assert!(t.update(&[p(10, "RiotClientServices.exe")]).is_empty());
    }
}

#[test]
fn launcher_and_anticheat_images_never_produce_events() {
    let mut t = GameTracker::new();
    let procs: Vec<ProcInfo> = [
        "RiotClientServices.exe",
        "RiotClientUx.exe",
        "FortniteLauncher.exe",
        "EasyAntiCheat_EOS.exe",
        "vgtray.exe",
        "vgc.exe",
        "FortniteClient-Win64-Shipping_BE.exe",
        "VALORANT.exe",
    ]
    .iter()
    .enumerate()
    .map(|(i, n)| p(100 + i as u32, n))
    .collect();
    for _ in 0..3 {
        assert!(t.update(&procs).is_empty());
    }
}

#[test]
fn shipping_exe_yields_started_exactly_once() {
    let mut t = GameTracker::new();
    let procs = [p(5, "explorer.exe"), p(42, FN_EXE)];
    assert_eq!(t.update(&procs), vec![GameEvent::Started(Game::Fortnite)]);
    assert!(t.update(&procs).is_empty());
    assert!(t.update(&procs).is_empty());
}

#[test]
fn stopped_only_after_two_consecutive_absent_updates() {
    let mut t = GameTracker::new();
    assert_eq!(
        t.update(&[p(42, FN_EXE)]),
        vec![GameEvent::Started(Game::Fortnite)]
    );
    assert!(t.update(&[]).is_empty(), "one absent update is not enough");
    assert_eq!(t.update(&[]), vec![GameEvent::Stopped(Game::Fortnite)]);
    assert!(t.update(&[]).is_empty(), "no repeat Stopped");
}

#[test]
fn start_stop_start_within_three_updates_has_no_stopped() {
    let mut t = GameTracker::new();
    assert_eq!(
        t.update(&[p(42, FN_EXE)]),
        vec![GameEvent::Started(Game::Fortnite)]
    );
    assert!(t.update(&[]).is_empty());
    assert!(t.update(&[p(77, FN_EXE)]).is_empty(), "no second Started");
    // The absence counter was reset: one more absent update is still silent.
    assert!(t.update(&[]).is_empty());
    assert_eq!(t.update(&[]), vec![GameEvent::Stopped(Game::Fortnite)]);
}

#[test]
fn pid_change_while_present_is_silent() {
    let mut t = GameTracker::new();
    t.update(&[p(42, FN_EXE)]);
    assert!(t.update(&[p(43, FN_EXE)]).is_empty());
    assert!(t.update(&[p(44, FN_EXE)]).is_empty());
}

#[test]
fn restart_after_stopped_is_a_fresh_started() {
    let mut t = GameTracker::new();
    t.update(&[p(1, VAL_EXE)]);
    t.update(&[]);
    t.update(&[]);
    assert_eq!(
        t.update(&[p(2, VAL_EXE)]),
        vec![GameEvent::Started(Game::Valorant)]
    );
}

#[test]
fn both_games_are_tracked_independently_and_ordered() {
    let mut t = GameTracker::new();
    // Valorant listed first in the snapshot; Fortnite still comes first.
    let both = [p(2, VAL_EXE), p(1, FN_EXE)];
    assert_eq!(
        t.update(&both),
        vec![
            GameEvent::Started(Game::Fortnite),
            GameEvent::Started(Game::Valorant)
        ]
    );
    // Fortnite goes away, Valorant stays.
    let only_val = [p(2, VAL_EXE)];
    assert!(t.update(&only_val).is_empty());
    assert_eq!(
        t.update(&only_val),
        vec![GameEvent::Stopped(Game::Fortnite)]
    );
    // Both gone: Valorant stops after its own two absent updates.
    assert!(t.update(&[]).is_empty());
    assert_eq!(t.update(&[]), vec![GameEvent::Stopped(Game::Valorant)]);
}

#[test]
fn both_stop_in_one_update_fortnite_first() {
    let mut t = GameTracker::new();
    t.update(&[p(1, FN_EXE), p(2, VAL_EXE)]);
    t.update(&[]);
    assert_eq!(
        t.update(&[]),
        vec![
            GameEvent::Stopped(Game::Fortnite),
            GameEvent::Stopped(Game::Valorant)
        ]
    );
}

#[test]
fn odd_image_shapes_do_not_panic_or_false_start() {
    let mut t = GameTracker::new();
    let procs = [
        p(1, ""),
        p(2, " "),
        p(3, r"C:\"),
        p(4, ".exe"),
        p(5, "\u{0}"),
        p(6, "FortniteClient-Win64-Shipping.exe.bak"),
    ];
    assert!(t.update(&procs).is_empty());
    // Full path / mixed case / missing extension still count.
    let ok = [p(7, r"C:\Games\FORTNITECLIENT-WIN64-SHIPPING")];
    assert_eq!(t.update(&ok), vec![GameEvent::Started(Game::Fortnite)]);
}

// ---------------------------------------------------------------- profile

#[test]
fn profile_defaults_are_empty() {
    let pr = Profile::new(Game::Valorant);
    assert_eq!(pr.game, Game::Valorant);
    assert!(pr.tweak_ids.is_empty());
    assert_eq!(pr.vibrance_percent, None);
    assert_eq!(pr.stretch, None);
    assert!(!pr.dev_mode);
}

#[test]
fn profile_toml_round_trip_and_creates_directory() {
    let d = TempDir::new();
    let dir = d.path().join("nested").join("profiles");
    let pr = Profile {
        game: Game::Fortnite,
        tweak_ids: vec!["a".into(), "b".into()],
        vibrance_percent: Some(60),
        stretch: Some("1440x1080".into()),
        dev_mode: true,
    };
    pr.save(&dir).unwrap();
    assert!(dir.join("fortnite.toml").is_file());
    assert_eq!(Profile::load(&dir, Game::Fortnite).unwrap(), Some(pr));
}

#[test]
fn profile_round_trip_with_none_fields() {
    let d = TempDir::new();
    let pr = profile(Game::Valorant, &["x"]);
    pr.save(d.path()).unwrap();
    assert_eq!(Profile::load(d.path(), Game::Valorant).unwrap(), Some(pr));
}

#[test]
fn profile_missing_file_is_none() {
    let d = TempDir::new();
    assert_eq!(Profile::load(d.path(), Game::Fortnite).unwrap(), None);
    // Missing directory too.
    assert_eq!(
        Profile::load(&d.path().join("nope"), Game::Fortnite).unwrap(),
        None
    );
}

#[test]
fn profile_malformed_toml_is_invalid_data_naming_the_file() {
    let d = TempDir::new();
    std::fs::write(d.path().join("fortnite.toml"), "game = = nonsense [").unwrap();
    let err = Profile::load(d.path(), Game::Fortnite).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert!(err.to_string().contains("fortnite.toml"), "{err}");
}

#[test]
fn profile_save_is_atomic_leaves_no_temp_and_overwrites() {
    let d = TempDir::new();
    let mut pr = profile(Game::Fortnite, &["one"]);
    pr.save(d.path()).unwrap();
    pr.tweak_ids = vec!["two".into()];
    pr.save(d.path()).unwrap();
    let names: Vec<String> = std::fs::read_dir(d.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, vec!["fortnite.toml".to_string()]);
    assert_eq!(
        Profile::load(d.path(), Game::Fortnite)
            .unwrap()
            .unwrap()
            .tweak_ids,
        vec!["two".to_string()]
    );
}

// ---------------------------------------------------------- session manager

fn manager(d: &TempDir, sys: FakeSystem, specs: Vec<TweakSpec>) -> SessionManager<FakeSystem> {
    SessionManager::new(sys, Journal::open(d.path()).unwrap(), specs)
}

fn val(m: &SessionManager<FakeSystem>, name: &str) -> Option<String> {
    m.sys().get(&reg(name)).cloned()
}

#[test]
fn on_started_twice_applies_once() {
    let d = TempDir::new();
    let mut m = manager(
        &d,
        FakeSystem::new().with(reg("a"), "old"),
        vec![spec("t", Cadence::PerSession, vec![(reg("a"), "new")])],
    );
    m.set_profile(profile(Game::Fortnite, &["t"]));
    m.on_started(Game::Fortnite).unwrap();
    let writes = m.sys().writes();
    m.on_started(Game::Fortnite).unwrap();
    assert_eq!(m.sys().writes(), writes, "no second apply");
    assert_eq!(m.journal().pending().len(), 1);
    assert_eq!(m.active(), Some(Game::Fortnite));
    assert_eq!(val(&m, "a").as_deref(), Some("new"));
}

#[test]
fn on_stopped_reverts_only_that_games_session_entries() {
    let d = TempDir::new();
    let mut m = manager(
        &d,
        FakeSystem::new().with(reg("a"), "a0").with(reg("b"), "b0"),
        vec![
            spec("ta", Cadence::PerSession, vec![(reg("a"), "a1")]),
            spec("tb", Cadence::PerSession, vec![(reg("b"), "b1")]),
        ],
    );
    m.set_profile(profile(Game::Fortnite, &["ta"]));
    m.set_profile(profile(Game::Valorant, &["tb"]));
    m.on_started(Game::Fortnite).unwrap();
    m.on_started(Game::Valorant).unwrap();
    assert_eq!(m.journal().pending().len(), 2);
    for e in m.journal().pending() {
        match e.tweak_id.as_str() {
            "ta" => assert_eq!(
                e.scope,
                Scope::Session {
                    game: Game::Fortnite
                }
            ),
            "tb" => assert_eq!(
                e.scope,
                Scope::Session {
                    game: Game::Valorant
                }
            ),
            other => panic!("unexpected {other}"),
        }
    }

    let report = m.on_stopped(Game::Fortnite);
    assert_eq!(report.reverted, 1);
    assert!(report.failed.is_empty());
    assert_eq!(val(&m, "a").as_deref(), Some("a0"));
    assert_eq!(val(&m, "b").as_deref(), Some("b1"), "valorant untouched");
    assert_eq!(m.journal().pending().len(), 1);
    assert_eq!(m.active(), Some(Game::Valorant));
    assert_eq!(m.active_games(), vec![Game::Valorant]);

    let report = m.on_stopped(Game::Valorant);
    assert_eq!(report.reverted, 1);
    assert_eq!(val(&m, "b").as_deref(), Some("b0"));
    assert_eq!(m.active(), None);
}

#[test]
fn standing_entries_survive_on_stopped_and_recover() {
    let d = TempDir::new();
    let mut journal = Journal::open(d.path()).unwrap();
    let mut sys = FakeSystem::new().with(reg("s"), "s0").with(reg("a"), "a0");
    Engine::new(&mut sys, &mut journal)
        .apply(
            &spec("ts", Cadence::Standing, vec![(reg("s"), "s1")]),
            Scope::Standing,
        )
        .unwrap();
    let mut m = SessionManager::new(
        sys,
        journal,
        vec![spec("ta", Cadence::PerSession, vec![(reg("a"), "a1")])],
    );
    m.set_profile(profile(Game::Fortnite, &["ta"]));
    m.on_started(Game::Fortnite).unwrap();
    let report = m.on_stopped(Game::Fortnite);
    assert_eq!(report.reverted, 1);
    assert_eq!(val(&m, "s").as_deref(), Some("s1"));
    assert_eq!(m.journal().pending().len(), 1);
    assert_eq!(m.journal().pending()[0].scope, Scope::Standing);

    m.on_started(Game::Fortnite).unwrap();
    let report = m.recover();
    assert_eq!(report.reverted, 1);
    assert_eq!(
        val(&m, "s").as_deref(),
        Some("s1"),
        "recover keeps standing"
    );
    assert_eq!(val(&m, "a").as_deref(), Some("a0"));
    assert_eq!(m.journal().pending().len(), 1);
}

#[test]
fn recover_after_dropping_manager_mid_session_restores_originals() {
    let d = TempDir::new();
    let specs = || {
        vec![
            spec("ta", Cadence::PerSession, vec![(reg("a"), "a1")]),
            spec("tb", Cadence::PerSession, vec![(reg("b"), "b1")]),
        ]
    };
    {
        let mut m = manager(&d, FakeSystem::new().with(reg("a"), "a0"), specs());
        m.set_profile(profile(Game::Fortnite, &["ta"]));
        m.set_profile(profile(Game::Valorant, &["tb"]));
        m.on_started(Game::Fortnite).unwrap();
        m.on_started(Game::Valorant).unwrap();
        assert_eq!(m.journal().pending().len(), 2);
        // Dropped here: the agent "crashed" mid-session.
    }
    // The real machine still has the tweaked values.
    let sys = FakeSystem::new().with(reg("a"), "a1").with(reg("b"), "b1");
    let mut m = SessionManager::new(sys, Journal::open(d.path()).unwrap(), specs());
    assert_eq!(m.active(), None);
    let report = m.recover();
    assert_eq!(report.reverted, 2);
    assert!(report.failed.is_empty());
    assert_eq!(val(&m, "a").as_deref(), Some("a0"));
    assert_eq!(val(&m, "b"), None, "absent originally, removed again");
    assert!(m.journal().pending().is_empty());
    assert_eq!(m.active(), None);
}

#[test]
fn recover_clears_active_set() {
    let d = TempDir::new();
    let mut m = manager(
        &d,
        FakeSystem::new().with(reg("a"), "a0"),
        vec![spec("ta", Cadence::PerSession, vec![(reg("a"), "a1")])],
    );
    m.set_profile(profile(Game::Fortnite, &["ta"]));
    m.on_started(Game::Fortnite).unwrap();
    m.recover();
    assert_eq!(m.active(), None);
    assert!(m.active_games().is_empty());
    assert_eq!(val(&m, "a").as_deref(), Some("a0"));
}

#[test]
fn two_games_at_once_keep_separate_scopes() {
    let d = TempDir::new();
    let mut m = manager(
        &d,
        FakeSystem::new(),
        vec![
            spec("ta", Cadence::PerSession, vec![(reg("a"), "a1")]),
            spec("tb", Cadence::PerSession, vec![(reg("b"), "b1")]),
        ],
    );
    m.set_profile(profile(Game::Fortnite, &["ta"]));
    m.set_profile(profile(Game::Valorant, &["tb"]));
    m.on_started(Game::Fortnite).unwrap();
    m.on_started(Game::Valorant).unwrap();
    assert_eq!(m.active_games(), vec![Game::Fortnite, Game::Valorant]);
    assert_eq!(m.active(), Some(Game::Valorant), "most recently started");

    m.on_stopped(Game::Fortnite);
    let pending = m.journal().pending();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].tweak_id, "tb");
    assert_eq!(
        pending[0].scope,
        Scope::Session {
            game: Game::Valorant
        }
    );
}

#[test]
fn unknown_tweak_id_is_skipped_with_warning_and_rest_apply() {
    let d = TempDir::new();
    let mut m = manager(
        &d,
        FakeSystem::new().with(reg("a"), "a0"),
        vec![spec("ta", Cadence::PerSession, vec![(reg("a"), "a1")])],
    );
    m.set_profile(profile(Game::Fortnite, &["ghost", "ta"]));
    m.on_started(Game::Fortnite).unwrap();
    assert_eq!(val(&m, "a").as_deref(), Some("a1"));
    assert_eq!(m.warnings().len(), 1);
    assert!(m.warnings()[0].contains("ghost"), "{:?}", m.warnings());
}

#[test]
fn no_profile_means_no_tweaks_but_game_is_active() {
    let d = TempDir::new();
    let mut m = manager(&d, FakeSystem::new(), vec![]);
    m.on_started(Game::Valorant).unwrap();
    assert_eq!(m.active(), Some(Game::Valorant));
    assert!(m.journal().pending().is_empty());
    let report = m.on_stopped(Game::Valorant);
    assert_eq!(report.reverted, 0);
    assert_eq!(m.active(), None);
}

#[test]
fn apply_failure_keeps_game_active_and_on_stopped_reverts() {
    let d = TempDir::new();
    let mut m = manager(
        &d,
        FakeSystem::new().with(reg("a"), "a0").with(reg("b"), "b0"),
        vec![
            spec("ta", Cadence::PerSession, vec![(reg("a"), "a1")]),
            spec("tb", Cadence::PerSession, vec![(reg("b"), "b1")]),
        ],
    );
    m.set_profile(profile(Game::Fortnite, &["ta", "tb"]));
    // First write succeeds, second fails.
    m.sys_mut().fail_write_after(1);
    let err = m.on_started(Game::Fortnite).unwrap_err();
    assert!(matches!(err, EngineError::Write { .. }), "{err:?}");
    assert_eq!(m.active(), Some(Game::Fortnite), "still active");
    assert_eq!(m.journal().pending().len(), 2, "both intents journalled");
    assert_eq!(val(&m, "a").as_deref(), Some("a1"));
    assert_eq!(val(&m, "b").as_deref(), Some("b0"));

    let report = m.on_stopped(Game::Fortnite);
    assert_eq!(report.reverted, 2);
    assert!(report.failed.is_empty());
    assert_eq!(val(&m, "a").as_deref(), Some("a0"));
    assert_eq!(val(&m, "b").as_deref(), Some("b0"));
    assert!(m.journal().pending().is_empty());
    assert_eq!(m.active(), None);
}

#[test]
fn on_stopped_for_non_active_game_is_empty_and_changes_nothing() {
    let d = TempDir::new();
    let mut m = manager(
        &d,
        FakeSystem::new().with(reg("a"), "a0"),
        vec![spec("ta", Cadence::PerSession, vec![(reg("a"), "a1")])],
    );
    m.set_profile(profile(Game::Fortnite, &["ta"]));
    m.on_started(Game::Fortnite).unwrap();
    let report = m.on_stopped(Game::Valorant);
    assert_eq!(report.reverted, 0);
    assert!(report.failed.is_empty());
    assert_eq!(val(&m, "a").as_deref(), Some("a1"));
    assert_eq!(m.journal().pending().len(), 1);
    assert_eq!(m.active(), Some(Game::Fortnite));
}

#[test]
fn start_stop_start_applies_twice_with_full_revert_between() {
    let d = TempDir::new();
    let mut m = manager(
        &d,
        FakeSystem::new().with(reg("a"), "a0"),
        vec![spec("ta", Cadence::PerSession, vec![(reg("a"), "a1")])],
    );
    m.set_profile(profile(Game::Fortnite, &["ta"]));
    m.on_started(Game::Fortnite).unwrap();
    m.on_stopped(Game::Fortnite);
    assert_eq!(val(&m, "a").as_deref(), Some("a0"));
    m.on_started(Game::Fortnite).unwrap();
    assert_eq!(val(&m, "a").as_deref(), Some("a1"));
    assert_eq!(m.journal().pending().len(), 1);
    m.on_stopped(Game::Fortnite);
    assert_eq!(val(&m, "a").as_deref(), Some("a0"));
    assert!(m.journal().pending().is_empty());
}

// ------------------------------------------- shared keys across two games

fn shared_specs() -> Vec<TweakSpec> {
    vec![
        spec("tf", Cadence::PerSession, vec![(reg("k"), "fortnite-val")]),
        spec("tv", Cadence::PerSession, vec![(reg("k"), "valorant-val")]),
    ]
}

fn shared_manager(d: &TempDir) -> SessionManager<FakeSystem> {
    let mut m = manager(d, FakeSystem::new().with(reg("k"), "a0"), shared_specs());
    m.set_profile(profile(Game::Fortnite, &["tf"]));
    m.set_profile(profile(Game::Valorant, &["tv"]));
    m.on_started(Game::Fortnite).unwrap();
    m.on_started(Game::Valorant).unwrap();
    assert_eq!(val(&m, "k").as_deref(), Some("valorant-val"));
    m
}

fn pending_session_entries(m: &SessionManager<FakeSystem>) -> usize {
    m.journal()
        .pending()
        .iter()
        .filter(|e| matches!(e.scope, Scope::Session { .. }))
        .count()
}

#[test]
fn shared_key_fortnite_stops_first_then_valorant_ends_at_true_original() {
    let d = TempDir::new();
    let mut m = shared_manager(&d);

    let report = m.on_stopped(Game::Fortnite);
    // Fortnite's entry is blocked by Valorant's newer one for the same key.
    assert_eq!(report.reverted, 0);
    assert_eq!(report.failed.len(), 1, "{report:?}");
    assert!(report.failed[0].1.contains("blocked"), "{report:?}");
    assert_eq!(val(&m, "k").as_deref(), Some("valorant-val"));
    assert_eq!(pending_session_entries(&m), 2);
    assert_eq!(m.active_games(), vec![Game::Valorant]);

    // Valorant's stop also retries Fortnite's orphaned entry.
    let report = m.on_stopped(Game::Valorant);
    assert_eq!(report.reverted, 2, "{report:?}");
    assert!(report.failed.is_empty(), "{report:?}");
    assert_eq!(val(&m, "k").as_deref(), Some("a0"), "true original");
    assert_eq!(pending_session_entries(&m), 0);
    assert_eq!(m.active(), None);
}

#[test]
fn shared_key_valorant_stops_first_then_fortnite_ends_at_true_original() {
    let d = TempDir::new();
    let mut m = shared_manager(&d);

    let report = m.on_stopped(Game::Valorant);
    assert_eq!(report.reverted, 1, "{report:?}");
    assert!(report.failed.is_empty());
    assert_eq!(val(&m, "k").as_deref(), Some("fortnite-val"));

    let report = m.on_stopped(Game::Fortnite);
    assert_eq!(report.reverted, 1, "{report:?}");
    assert!(report.failed.is_empty());
    assert_eq!(val(&m, "k").as_deref(), Some("a0"));
    assert_eq!(pending_session_entries(&m), 0);
}

fn two_key_manager(d: &TempDir) -> SessionManager<FakeSystem> {
    let mut m = manager(
        d,
        FakeSystem::new().with(reg("a"), "a0").with(reg("b"), "b0"),
        vec![
            spec("ta", Cadence::PerSession, vec![(reg("a"), "a1")]),
            spec("tb", Cadence::PerSession, vec![(reg("b"), "b1")]),
        ],
    );
    m.set_profile(profile(Game::Fortnite, &["ta"]));
    m.set_profile(profile(Game::Valorant, &["tb"]));
    m.on_started(Game::Fortnite).unwrap();
    m.on_started(Game::Valorant).unwrap();
    m
}

#[test]
fn failed_revert_leaves_entry_pending_and_next_on_stopped_retries_it() {
    let d = TempDir::new();
    let mut m = two_key_manager(&d);

    m.sys_mut().fail_next_write();
    let report = m.on_stopped(Game::Fortnite);
    assert_eq!(report.reverted, 0);
    assert_eq!(report.failed.len(), 1, "{report:?}");
    assert_eq!(m.active_games(), vec![Game::Valorant], "marked inactive");
    assert_eq!(val(&m, "a").as_deref(), Some("a1"));
    assert_eq!(pending_session_entries(&m), 2);

    // Another game's stop retries the orphaned Fortnite entry.
    let report = m.on_stopped(Game::Valorant);
    assert_eq!(report.reverted, 2, "{report:?}");
    assert!(report.failed.is_empty(), "{report:?}");
    assert_eq!(val(&m, "a").as_deref(), Some("a0"));
    assert_eq!(val(&m, "b").as_deref(), Some("b0"));
    assert_eq!(pending_session_entries(&m), 0);
}

#[test]
fn failed_revert_is_also_cleaned_up_by_recover() {
    let d = TempDir::new();
    let mut m = two_key_manager(&d);

    m.sys_mut().fail_next_write();
    let report = m.on_stopped(Game::Fortnite);
    assert_eq!(report.failed.len(), 1, "{report:?}");
    assert_eq!(pending_session_entries(&m), 2);

    let report = m.recover();
    assert_eq!(report.reverted, 2, "{report:?}");
    assert!(report.failed.is_empty(), "{report:?}");
    assert_eq!(val(&m, "a").as_deref(), Some("a0"));
    assert_eq!(val(&m, "b").as_deref(), Some("b0"));
    assert_eq!(pending_session_entries(&m), 0);
    assert_eq!(m.active(), None);
}

// ------------------------------------------------------- revert_everything

#[test]
fn revert_everything_reverts_session_and_standing_newest_first() {
    let d = TempDir::new();
    let mut journal = Journal::open(d.path()).unwrap();
    let mut sys = FakeSystem::new()
        .with(reg("s"), "s0")
        .with(reg("k"), "k0")
        .with(reg("a"), "a0");
    // Standing entry on "s" and on the shared key "k" (older), then session
    // entries on "k" (newer) and "a".
    Engine::new(&mut sys, &mut journal)
        .apply(
            &spec(
                "ts",
                Cadence::Standing,
                vec![(reg("s"), "s1"), (reg("k"), "k-standing")],
            ),
            Scope::Standing,
        )
        .unwrap();
    let mut m = SessionManager::new(
        sys,
        journal,
        vec![spec(
            "tf",
            Cadence::PerSession,
            vec![(reg("k"), "k-session"), (reg("a"), "a1")],
        )],
    );
    m.set_profile(profile(Game::Fortnite, &["tf"]));
    m.on_started(Game::Fortnite).unwrap();
    assert_eq!(val(&m, "k").as_deref(), Some("k-session"));
    assert_eq!(m.journal().pending().len(), 4);

    let report = m.revert_everything();
    assert_eq!(report.reverted, 4, "{report:?}");
    assert!(report.failed.is_empty(), "{report:?}");
    assert_eq!(val(&m, "s").as_deref(), Some("s0"));
    assert_eq!(val(&m, "a").as_deref(), Some("a0"));
    assert_eq!(
        val(&m, "k").as_deref(),
        Some("k0"),
        "true original of the shared key"
    );
    assert!(m.journal().pending().is_empty());
    // The active set is unchanged: the game still runs, untweaked.
    assert_eq!(m.active_games(), vec![Game::Fortnite]);
    // A later stop has nothing left to do.
    let report = m.on_stopped(Game::Fortnite);
    assert_eq!(report.reverted, 0);
    assert!(report.failed.is_empty());
}

#[test]
fn revert_everything_on_empty_journal_is_empty_report() {
    let d = TempDir::new();
    let mut m = manager(&d, FakeSystem::new(), vec![]);
    let report = m.revert_everything();
    assert_eq!(report.reverted, 0);
    assert!(report.failed.is_empty());
}

#[test]
fn on_stopped_for_inactive_game_does_not_retry_orphans() {
    let d = TempDir::new();
    let mut m = two_key_manager(&d);
    m.sys_mut().fail_next_write();
    m.on_stopped(Game::Fortnite);
    // Fortnite is now an orphan; a stop for a game that is not active is
    // still a pure no-op.
    let report = m.on_stopped(Game::Fortnite);
    assert_eq!(report.reverted, 0);
    assert!(report.failed.is_empty());
    assert_eq!(val(&m, "a").as_deref(), Some("a1"));
}

// ---- hooks for a caller that applies the profile itself (the agent) ----

#[test]
fn activate_marks_active_once_without_applying_and_on_stopped_reverts_its_entries() {
    let d = TempDir::new();
    let j = Journal::open(d.path()).unwrap();
    let ta = spec("ta", Cadence::PerSession, vec![(reg("a"), "a1")]);
    let mut sm = SessionManager::new(FakeSystem::new().with(reg("a"), "a0"), j, vec![ta.clone()]);
    let mut p = Profile::new(Game::Fortnite);
    p.tweak_ids = vec!["ta".to_string()];
    sm.set_profile(p);

    assert!(sm.activate(Game::Fortnite));
    assert!(!sm.activate(Game::Fortnite), "second activate is a no-op");
    assert_eq!(sm.active(), Some(Game::Fortnite));
    assert_eq!(sm.sys().get(&reg("a")).map(String::as_str), Some("a0"));
    assert_eq!(sm.profile(Game::Fortnite).unwrap().tweak_ids, ["ta"]);
    assert!(sm.profile(Game::Valorant).is_none());
    assert_eq!(sm.specs().len(), 1);

    // The caller journals through the engine, scoped to the game.
    sm.engine()
        .apply(
            &ta,
            Scope::Session {
                game: Game::Fortnite,
            },
        )
        .unwrap();
    assert_eq!(sm.sys().get(&reg("a")).map(String::as_str), Some("a1"));
    let r = sm.on_stopped(Game::Fortnite);
    assert_eq!(r.reverted, 1);
    assert_eq!(sm.sys().get(&reg("a")).map(String::as_str), Some("a0"));

    sm.set_specs(Vec::new());
    assert!(sm.specs().is_empty());
    sm.warn("note".to_string());
    assert_eq!(sm.warnings(), ["note"]);
}

#[test]
fn into_sys_gives_the_backend_back_without_reverting() {
    let d = TempDir::new();
    let j = Journal::open(d.path()).unwrap();
    let ta = spec("ta", Cadence::PerSession, vec![(reg("a"), "a1")]);
    let mut sm = SessionManager::new(FakeSystem::new().with(reg("a"), "a0"), j, vec![ta.clone()]);
    sm.engine()
        .apply(
            &ta,
            Scope::Session {
                game: Game::Fortnite,
            },
        )
        .unwrap();
    let sys = sm.into_sys();
    assert_eq!(sys.get(&reg("a")).map(String::as_str), Some("a1"));
    // The journal on disk still holds the pending entry.
    assert_eq!(Journal::open(d.path()).unwrap().pending().len(), 1);
}

#[test]
fn profiles_dir_is_the_profiles_subfolder() {
    assert_eq!(
        p0und_core::session::profiles_dir(Path::new("x")),
        Path::new("x").join("profiles")
    );
}
