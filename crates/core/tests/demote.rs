//! Background-app demotion against `FakeSystem` and a scripted host.
//!
//! The controller reuses the dev-mode machinery (`DevHost::identify`,
//! `StateKey::ProcSettings`, `Engine::apply_value`), so these tests pin what
//! is different: a list the user edits, protected names refused, no
//! affinity change, very low I/O priority, low memory priority.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use p0und_core::demote::{
    select_demotable, DemoteConfig, DemoteController, DemoteError, DemoteEvent, DemoteReport,
    DEMOTE_TWEAK_ID,
};
use p0und_core::devctl::DevHost;
use p0und_core::devmode::{DevLimits, PriorityClass, ProcInfo};
use p0und_core::engine::Engine;
use p0und_core::game::Game;
use p0und_core::journal::{Journal, Scope};
use p0und_core::procsettings::{ProcKey, ProcSettings};
use p0und_core::session::SessionManager;
use p0und_core::state::FakeSystem;

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        static N: AtomicU32 = AtomicU32::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let p = std::env::temp_dir().join(format!(
            "p0und-demote-it-{}-{}-{}",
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

// ---- fake host: only `identify` is used by the demote controller ----

#[derive(Default)]
struct FakeHost {
    fail_identify: HashSet<u32>,
    lie_image: HashMap<u32, String>,
    calls: Vec<String>,
}

impl FakeHost {
    fn created_of(&self, pid: u32) -> u64 {
        1000 + pid as u64
    }
}

impl DevHost for FakeHost {
    fn identify(&mut self, p: &ProcInfo) -> Result<ProcKey, String> {
        self.calls.push(format!("identify {}", p.pid));
        if self.fail_identify.contains(&p.pid) {
            return Err("access denied".into());
        }
        Ok(ProcKey {
            pid: p.pid,
            created: self.created_of(p.pid),
            image: self
                .lie_image
                .get(&p.pid)
                .cloned()
                .unwrap_or_else(|| p.image.clone()),
        })
    }
    fn allowed_affinity(&mut self, _k: &ProcKey) -> Result<u64, String> {
        self.calls.push("allowed_affinity".into());
        Ok(0xFFFF)
    }
    fn caps_assign(&mut self, _k: &ProcKey) -> Result<(), String> {
        self.calls.push("caps_assign".into());
        Ok(())
    }
    fn caps_apply(&mut self, _l: &DevLimits) -> Result<Vec<String>, String> {
        self.calls.push("caps_apply".into());
        Ok(vec![])
    }
    fn caps_lift(&mut self) -> Result<(), String> {
        self.calls.push("caps_lift".into());
        Ok(())
    }
}

// ---- fixtures ----

const OWN: u32 = 9000;
const FN: Game = Game::Fortnite;
const VAL: Game = Game::Valorant;

fn p(pid: u32, ppid: u32, image: &str) -> ProcInfo {
    ProcInfo {
        pid,
        ppid,
        image: image.to_string(),
    }
}

fn normal() -> ProcSettings {
    ProcSettings {
        priority_class: 0x20,
        affinity: 0x00FF,
        io_priority: Some(2),
        memory_priority: Some(5),
    }
}

/// What the default config writes to a normal process: idle class, the
/// SAME affinity, very low I/O, low memory priority.
fn demoted_from_normal() -> ProcSettings {
    ProcSettings {
        priority_class: 0x40,
        affinity: 0x00FF,
        io_priority: Some(0),
        memory_priority: Some(2),
    }
}

fn images(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

fn cfg() -> DemoteConfig {
    DemoteConfig {
        enabled: true,
        images: images(&["OneDrive.exe", "SearchIndexer.exe"]),
        priority: PriorityClass::Idle,
    }
}

struct World {
    d: TempDir,
    sys: FakeSystem,
    j: Option<Journal>,
    ctl: DemoteController<FakeHost>,
}

impl World {
    fn new() -> World {
        let d = TempDir::new();
        let j = Journal::open(d.path()).unwrap();
        World {
            d,
            sys: FakeSystem::new(),
            j: Some(j),
            ctl: DemoteController::new(FakeHost::default()),
        }
    }

    fn key(&self, pr: &ProcInfo) -> ProcKey {
        ProcKey {
            pid: pr.pid,
            created: self.ctl.host().created_of(pr.pid),
            image: pr.image.clone(),
        }
    }

    fn seed(&mut self, procs: &[ProcInfo], s: &ProcSettings) {
        for pr in procs {
            let k = self.key(pr);
            self.sys.set_proc(&k, s);
        }
    }

    fn settings(&self, pr: &ProcInfo) -> Option<ProcSettings> {
        self.sys.proc(&self.key(pr))
    }

    fn start(&mut self, g: Game, procs: &[ProcInfo], c: &DemoteConfig) -> DemoteReport {
        let j = self.j.as_mut().unwrap();
        let mut e = Engine::new(&mut self.sys, j);
        self.ctl.on_game_started(&mut e, g, procs, c, OWN)
    }

    fn tick(&mut self, procs: &[ProcInfo], c: &DemoteConfig) -> DemoteReport {
        let j = self.j.as_mut().unwrap();
        let mut e = Engine::new(&mut self.sys, j);
        self.ctl.on_tick(&mut e, procs, c, OWN)
    }

    fn stop(&mut self, g: Game) -> DemoteReport {
        let j = self.j.as_mut().unwrap();
        let mut e = Engine::new(&mut self.sys, j);
        self.ctl.on_game_stopped(&mut e, g)
    }

    fn journal(&self) -> &Journal {
        self.j.as_ref().unwrap()
    }
}

/// OneDrive (100) with a child (101); SearchIndexer (110); notepad (200).
fn tree() -> Vec<ProcInfo> {
    vec![
        p(1, 0, "explorer.exe"),
        p(100, 1, "OneDrive.exe"),
        p(101, 100, "FileSyncHelper.exe"),
        p(110, 1, "SearchIndexer.exe"),
        p(200, 1, "notepad.exe"),
    ]
}

// ---- select_demotable: pure ----

const PROTECTED_NAMES: &[&str] = &[
    "valorant.exe",
    "FortniteClient-Win64-Shipping.exe",
    "vgc.exe",
    "vgtray.exe",
    "EasyAntiCheat.exe",
    "EasyAntiCheat_EOS.exe",
    "RiotClientServices.exe",
    "EpicGamesLauncher.exe",
    "BEService.exe",
    "VALORANT-Win64-Shipping.exe",
];

#[test]
fn a_list_naming_a_protected_image_is_rejected_and_nothing_is_selected() {
    let procs = vec![p(1, 0, "System"), p(100, 1, "OneDrive.exe")];
    for bad in PROTECTED_NAMES {
        let list = images(&["OneDrive.exe", bad]);
        let r = select_demotable(&procs, &list, OWN);
        assert!(
            matches!(r, Err(DemoteError::Protected(ref n)) if n.as_str() == *bad),
            "{bad}: {r:?}"
        );
    }
    // Case and a leading path do not hide it either.
    for bad in ["VALORANT.EXE", r"C:\Riot Games\VALORANT\x.exe", "Vgc.Exe"] {
        let r = select_demotable(&procs, &images(&[bad]), OWN);
        assert!(r.is_err(), "{bad}: {r:?}");
    }
}

#[test]
fn system_critical_and_malformed_entries_are_rejected_too() {
    let procs = vec![p(100, 1, "OneDrive.exe")];
    for crit in [
        "csrss.exe",
        "wininit.exe",
        "winlogon.exe",
        "services.exe",
        "lsass.exe",
        "smss.exe",
        "dwm.exe",
        "explorer.exe",
        "svchost.exe",
        "System",
        "p0und-agent.exe",
    ] {
        let r = select_demotable(&procs, &images(&[crit]), OWN);
        assert!(
            matches!(r, Err(DemoteError::SystemCritical(_))),
            "{crit}: {r:?}"
        );
    }
    for bad in [
        "",
        "OneDrive",
        "  OneDrive.exe",
        "a/b.exe",
        "x*.exe",
        ".exe",
    ] {
        let r = select_demotable(&procs, &images(&[bad]), OWN);
        assert!(matches!(r, Err(DemoteError::Invalid(_))), "{bad:?}: {r:?}");
    }
}

#[test]
fn selection_is_case_insensitive_and_includes_descendants() {
    let procs = tree();
    let got = select_demotable(&procs, &images(&["onedrive.EXE"]), OWN).unwrap();
    let pids: Vec<u32> = got.iter().map(|r| r.pid).collect();
    assert_eq!(pids, vec![100, 101]);
    assert_eq!(got[0], procs[1]);
    let none = select_demotable(&procs, &[], OWN).unwrap();
    assert!(none.is_empty());
}

#[test]
fn own_pid_and_its_ancestors_are_never_selected() {
    let procs = vec![
        p(1, 0, "System"),
        p(100, 1, "OneDrive.exe"),
        p(OWN, 100, "x.exe"),
    ];
    let got = select_demotable(&procs, &images(&["OneDrive.exe", "x.exe"]), OWN).unwrap();
    assert!(got.is_empty(), "{got:?}");
}

#[test]
fn protected_processes_and_their_subtrees_are_dropped_from_the_selection() {
    // OneDrive is also listed by name but runs under a game: it belongs to
    // the game, and a game process itself is never a target.
    let procs = vec![
        p(1, 0, "System"),
        p(300, 1, "FortniteClient-Win64-Shipping.exe"),
        p(301, 300, "OneDrive.exe"),
        p(100, 1, "OneDrive.exe"),
        p(400, 1, "vgc.exe"),
        p(401, 400, "SearchIndexer.exe"),
    ];
    let got =
        select_demotable(&procs, &images(&["OneDrive.exe", "SearchIndexer.exe"]), OWN).unwrap();
    let pids: Vec<u32> = got.iter().map(|r| r.pid).collect();
    assert_eq!(pids, vec![100]);
    // A row whose image carries a protected PATH is dropped as well.
    let procs = vec![p(
        100,
        1,
        r"C:\Program Files\Epic Games\Fortnite\x\OneDrive.exe",
    )];
    assert!(select_demotable(&procs, &images(&["OneDrive.exe"]), OWN)
        .unwrap()
        .is_empty());
}

#[test]
fn streaming_and_recording_apps_are_never_selected() {
    let procs = vec![p(100, 1, "obs64.exe"), p(101, 1, "OneDrive.exe")];
    let got = select_demotable(&procs, &images(&["obs64.exe", "OneDrive.exe"]), OWN).unwrap();
    let pids: Vec<u32> = got.iter().map(|r| r.pid).collect();
    assert_eq!(pids, vec![101]);
}

#[test]
fn default_config_is_off_conservative_and_valid() {
    let c = DemoteConfig::default();
    assert!(!c.enabled);
    assert!(!c.images.is_empty());
    assert_eq!(c.priority, PriorityClass::Idle);
    c.validate().unwrap();
    assert!(select_demotable(&tree(), &c.images, OWN).is_ok());
}

#[test]
fn config_saves_loads_and_refuses_protected_names() {
    let d = TempDir::new();
    // Missing file = default.
    assert_eq!(
        DemoteConfig::load(d.path()).unwrap(),
        DemoteConfig::default()
    );
    let c = cfg();
    c.save(d.path()).unwrap();
    assert_eq!(DemoteConfig::load(d.path()).unwrap(), c);

    let mut bad = cfg();
    bad.images.push("valorant.exe".into());
    assert!(bad.save(d.path()).is_err());
    // A hand-edited file with a protected name fails to load.
    std::fs::write(
        d.path().join("demote.toml"),
        "enabled = true\nimages = [\"vgc.exe\"]\n",
    )
    .unwrap();
    let e = DemoteConfig::load(d.path()).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::InvalidData);
}

// ---- the controller ----

#[test]
fn originals_are_journalled_and_restored_on_stop() {
    let mut w = World::new();
    let procs = tree();
    w.seed(&procs, &normal());

    let r = w.start(FN, &procs, &cfg());
    assert_eq!(r.confined, 3, "{r:?}");
    assert!(r.skipped.is_empty() && r.rejected.is_none(), "{r:?}");
    for pr in [&procs[1], &procs[2], &procs[3]] {
        assert_eq!(w.settings(pr), Some(demoted_from_normal()), "{pr:?}");
    }
    for pr in [&procs[0], &procs[4]] {
        assert_eq!(w.settings(pr), Some(normal()), "{pr:?}");
    }
    let pending = w.journal().pending();
    assert_eq!(pending.len(), 3);
    for e in &pending {
        assert_eq!(e.tweak_id, DEMOTE_TWEAK_ID);
        assert_eq!(e.scope, Scope::Session { game: FN });
        assert_eq!(
            e.original.as_deref().and_then(ProcSettings::from_text),
            Some(normal())
        );
    }
    // No caps, no affinity query: only identify was asked of the host.
    assert!(w.ctl.host().calls.iter().all(|c| c.starts_with("identify")));

    let r = w.stop(FN);
    assert_eq!(r.restored, 3, "{r:?}");
    for pr in &procs {
        assert_eq!(w.settings(pr), Some(normal()), "{pr:?}");
    }
    assert!(w.journal().pending().is_empty());
    assert!(w.ctl.confined_pids().is_empty());
    let ev = w.ctl.events();
    assert!(ev.contains(&DemoteEvent::Confined { pid: 100 }));
    assert!(ev.contains(&DemoteEvent::Restored { pid: 100 }));
}

#[test]
fn affinity_is_never_changed_and_nothing_is_ever_raised() {
    let mut w = World::new();
    let procs = vec![
        p(1, 0, "System"),
        p(100, 1, "OneDrive.exe"),
        p(110, 1, "SearchIndexer.exe"),
    ];
    // OneDrive: already idle and very-low I/O, memory normal. Indexer: odd
    // affinity, I/O priority unreadable.
    let a = ProcSettings {
        priority_class: 0x40,
        affinity: 0x0003,
        io_priority: Some(0),
        memory_priority: Some(5),
    };
    let b = ProcSettings {
        priority_class: 0x20,
        affinity: 0x0A0A,
        io_priority: None,
        memory_priority: Some(1),
    };
    w.sys.set_proc(&w.key(&procs[1]), &a);
    w.sys.set_proc(&w.key(&procs[2]), &b);
    let r = w.start(FN, &procs, &cfg());
    assert_eq!(r.confined, 2, "{r:?}");
    assert_eq!(
        w.settings(&procs[1]),
        Some(ProcSettings {
            memory_priority: Some(2),
            ..a.clone()
        })
    );
    assert_eq!(
        w.settings(&procs[2]),
        Some(ProcSettings {
            priority_class: 0x40,
            affinity: 0x0A0A,
            io_priority: None,
            memory_priority: Some(1),
        })
    );
    w.stop(FN);
    assert_eq!(w.settings(&procs[1]), Some(a));
    assert_eq!(w.settings(&procs[2]), Some(b));
}

#[test]
fn below_normal_is_written_when_configured() {
    let mut w = World::new();
    let procs = tree();
    w.seed(&procs, &normal());
    let mut c = cfg();
    c.priority = PriorityClass::BelowNormal;
    w.start(FN, &procs, &c);
    assert_eq!(w.settings(&procs[1]).unwrap().priority_class, 0x4000);
}

#[test]
fn a_protected_name_in_the_list_demotes_nothing_at_all() {
    let mut w = World::new();
    let procs = tree();
    w.seed(&procs, &normal());
    let mut c = cfg();
    c.images.push("RiotClientServices.exe".into());
    let r = w.start(FN, &procs, &c);
    assert_eq!(r.confined, 0);
    assert!(
        matches!(r.rejected, Some(DemoteError::Protected(_))),
        "{r:?}"
    );
    assert_eq!(w.sys.writes(), 0);
    assert!(w.journal().pending().is_empty());
    assert!(w.ctl.host().calls.is_empty());
    assert!(w
        .ctl
        .events()
        .iter()
        .any(|e| matches!(e, DemoteEvent::Rejected(_))));
    for pr in &procs {
        assert_eq!(w.settings(pr), Some(normal()));
    }
}

#[test]
fn disabled_config_confines_nothing_and_never_calls_the_host() {
    let mut w = World::new();
    let procs = tree();
    w.seed(&procs, &normal());
    let mut off = cfg();
    off.enabled = false;
    assert_eq!(w.start(FN, &procs, &off), DemoteReport::default());
    assert_eq!(w.tick(&procs, &off), DemoteReport::default());
    assert!(w.ctl.host().calls.is_empty());
    assert_eq!(w.sys.writes(), 0);
    assert_eq!(w.stop(FN), DemoteReport::default());
}

#[test]
fn one_failing_pid_does_not_abort_the_others() {
    let mut w = World::new();
    let procs = tree();
    w.seed(&procs, &normal());
    w.ctl.host_mut().fail_identify.insert(100);
    let r = w.start(FN, &procs, &cfg());
    assert_eq!(r.confined, 1, "{r:?}");
    assert!(r.skipped.iter().any(|(pid, _)| *pid == 100), "{r:?}");
    assert_eq!(w.settings(&procs[1]), Some(normal()));
    assert_eq!(w.settings(&procs[3]), Some(demoted_from_normal()));
    // The child of the failed one is held back (its parent is not confined).
    assert_eq!(w.settings(&procs[2]), Some(normal()));
}

#[test]
fn a_failing_write_is_journalled_and_the_rest_carry_on() {
    let mut w = World::new();
    let procs = tree();
    w.seed(&procs, &normal());
    w.sys.fail_next_write();
    let r = w.start(FN, &procs, &cfg());
    // The first write (parents first, ascending: 100) failed; the others
    // were demoted.
    assert!(r.skipped.iter().any(|(pid, _)| *pid == 100), "{r:?}");
    assert_eq!(w.settings(&procs[3]), Some(demoted_from_normal()));
    // The failed write was journalled first, so stop restores it.
    assert!(w.journal().pending().len() >= 2);
    w.stop(FN);
    assert!(w.journal().pending().is_empty());
    for pr in &procs {
        assert_eq!(w.settings(pr), Some(normal()), "{pr:?}");
    }
}

#[test]
fn a_host_that_lies_about_the_image_is_refused() {
    let mut w = World::new();
    let procs = tree();
    w.seed(&procs, &normal());
    w.ctl
        .host_mut()
        .lie_image
        .insert(110, "FortniteClient-Win64-Shipping.exe".into());
    let r = w.start(FN, &procs, &cfg());
    assert_eq!(r.confined, 2, "{r:?}");
    assert_eq!(w.settings(&procs[3]), Some(normal()));
}

#[test]
fn an_unrestorable_original_is_never_demoted() {
    let mut w = World::new();
    let procs = tree();
    w.seed(&procs, &normal());
    let realtime = ProcSettings {
        priority_class: 0x100,
        ..normal()
    };
    w.sys.set_proc(&w.key(&procs[3]), &realtime);
    let r = w.start(FN, &procs, &cfg());
    assert_eq!(r.confined, 2, "{r:?}");
    assert_eq!(w.settings(&procs[3]), Some(realtime));
}

#[test]
fn a_process_with_a_high_original_is_not_confined_and_gets_a_reason() {
    for class in [0x80, 0x8000] {
        let mut w = World::new();
        let procs = tree();
        w.seed(&procs, &normal());
        let high = ProcSettings {
            priority_class: class,
            ..normal()
        };
        w.sys.set_proc(&w.key(&procs[3]), &high);
        let r = w.start(FN, &procs, &cfg());
        assert_eq!(r.confined, 2, "{r:?}");
        assert!(
            r.skipped
                .iter()
                .any(|(_, why)| why.contains("cannot be restored safely")),
            "{r:?}"
        );
        assert_eq!(w.settings(&procs[3]), Some(high));
    }
}

#[test]
fn a_child_that_inherited_the_demotion_restores_to_its_parents_original() {
    let mut w = World::new();
    let mut procs = vec![p(1, 0, "System"), p(100, 1, "OneDrive.exe")];
    let orig = ProcSettings {
        priority_class: 0x20,
        ..normal()
    };
    w.seed(&procs, &orig);
    w.start(FN, &procs, &cfg());
    // A helper appears later and inherited the parent's demoted settings.
    procs.push(p(150, 100, "Helper.exe"));
    let parent_applied = w.settings(&procs[1]).unwrap();
    w.sys.set_proc(&w.key(&procs[2]), &parent_applied);
    let r = w.tick(&procs, &cfg());
    assert_eq!(r.confined, 1, "{r:?}");
    w.stop(FN);
    assert_eq!(w.settings(&procs[1]), Some(orig.clone()));
    assert_eq!(w.settings(&procs[2]), Some(orig));
}

#[test]
fn a_game_descending_from_a_demoted_process_lifts_everything() {
    let mut w = World::new();
    let mut procs = tree();
    w.seed(&procs, &normal());
    w.start(FN, &procs, &cfg());
    assert_eq!(w.journal().pending().len(), 3);
    procs.push(p(500, 100, "FortniteClient-Win64-Shipping.exe"));
    w.seed(&procs[5..], &normal());
    let r = w.tick(&procs, &cfg());
    assert!(r.lifted, "{r:?}");
    assert_eq!(r.restored, 3);
    assert!(w.ctl.is_lifted());
    for pr in &procs {
        assert_eq!(w.settings(pr), Some(normal()), "{pr:?}");
    }
    // Stays off for the rest of the session, and the game was never touched.
    assert_eq!(w.tick(&procs, &cfg()), DemoteReport::default());
    assert!(w.journal().pending().is_empty());
    assert!(w
        .ctl
        .events()
        .contains(&DemoteEvent::LiftedProtectedDescendant { pid: 500 }));
    w.stop(FN);
    assert!(!w.ctl.is_lifted());
}

#[test]
fn started_twice_is_a_no_op_and_overlapping_games_keep_the_demotion() {
    let mut w = World::new();
    let procs = tree();
    w.seed(&procs, &normal());
    assert_eq!(w.start(FN, &procs, &cfg()).confined, 3);
    assert_eq!(w.start(FN, &procs, &cfg()), DemoteReport::default());
    assert_eq!(w.start(VAL, &procs, &cfg()), DemoteReport::default());
    // One game stops: nothing is restored while the other runs.
    assert_eq!(w.stop(FN), DemoteReport::default());
    assert_eq!(w.settings(&procs[1]), Some(demoted_from_normal()));
    let r = w.stop(VAL);
    assert_eq!(r.restored, 3);
    assert_eq!(w.settings(&procs[1]), Some(normal()));
}

#[test]
fn crash_recovery_restores_the_originals_through_the_session_manager() {
    let mut w = World::new();
    let procs = tree();
    let orig = ProcSettings {
        priority_class: 0x20,
        ..normal()
    };
    w.seed(&procs, &orig);
    w.start(FN, &procs, &cfg());
    assert_eq!(w.journal().pending().len(), 3);

    // Crash: the controller and the journal handle go away without a stop.
    let World { d, sys, j, ctl } = w;
    drop(ctl);
    drop(j);

    let mut sm = SessionManager::new(sys, Journal::open(d.path()).unwrap(), vec![]);
    let rep = sm.recover();
    assert_eq!(rep.reverted, 3, "{rep:?}");
    assert!(rep.failed.is_empty());
    let host = FakeHost::default();
    for pr in [&procs[1], &procs[2], &procs[3]] {
        let k = ProcKey {
            pid: pr.pid,
            created: host.created_of(pr.pid),
            image: pr.image.clone(),
        };
        assert_eq!(sm.sys().proc(&k), Some(orig.clone()), "{pr:?}");
    }
    assert!(sm.journal().pending().is_empty());
}

#[test]
fn stop_does_not_touch_dev_mode_entries() {
    // The demote entries have their own tweak id, so the dev-mode
    // controller's revert (which matches "dev-mode") cannot undo them, and
    // this controller does not undo dev mode's.
    assert_ne!(DEMOTE_TWEAK_ID, p0und_core::devctl::DEV_TWEAK_ID);
}
