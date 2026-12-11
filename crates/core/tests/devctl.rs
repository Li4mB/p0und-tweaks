//! Dev-mode controller against `FakeSystem` and a scripted `FakeHost`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use p0und_core::devctl::{DevController, DevEvent, DevHost, DevReport, DEV_TWEAK_ID};
use p0und_core::devmode::{DevLimits, DevModeConfig, PriorityClass, ProcInfo};
use p0und_core::engine::Engine;
use p0und_core::game::Game;
use p0und_core::journal::{Journal, Scope};
use p0und_core::procsettings::{ProcKey, ProcSettings};
use p0und_core::session::SessionManager;
use p0und_core::state::{FakeSystem, StateKey, SystemState};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        static N: AtomicU32 = AtomicU32::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let p = std::env::temp_dir().join(format!(
            "p0und-devctl-it-{}-{}-{}",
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

// ---- fake host ----

#[derive(Default)]
struct FakeHost {
    /// pid -> creation time; default `1000 + pid`.
    created: HashMap<u32, u64>,
    /// pid -> allowed mask; default 0xFFFF (16 logical processors).
    allowed: HashMap<u32, u64>,
    fail_identify: HashSet<u32>,
    fail_assign: HashSet<u32>,
    apply_warnings: Vec<String>,
    /// pid -> image `identify` claims instead of the row's (a lying host).
    lie_image: HashMap<u32, String>,
    calls: Vec<String>,
}

impl FakeHost {
    fn created_of(&self, pid: u32) -> u64 {
        self.created.get(&pid).copied().unwrap_or(1000 + pid as u64)
    }
    fn identify_calls(&self) -> usize {
        self.calls
            .iter()
            .filter(|c| c.starts_with("identify"))
            .count()
    }
    fn caps_calls(&self) -> Vec<String> {
        self.calls
            .iter()
            .filter(|c| c.starts_with("caps"))
            .cloned()
            .collect()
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
    fn allowed_affinity(&mut self, k: &ProcKey) -> Result<u64, String> {
        self.calls.push(format!("allowed {}", k.pid));
        Ok(self.allowed.get(&k.pid).copied().unwrap_or(0xFFFF))
    }
    fn caps_assign(&mut self, k: &ProcKey) -> Result<(), String> {
        self.calls.push(format!("caps_assign {}", k.pid));
        if self.fail_assign.contains(&k.pid) {
            return Err("assign refused".into());
        }
        Ok(())
    }
    fn caps_apply(&mut self, _l: &DevLimits) -> Result<Vec<String>, String> {
        self.calls.push("caps_apply".into());
        Ok(self.apply_warnings.clone())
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
        affinity: 0xFFFF,
        io_priority: Some(2),
        memory_priority: Some(5),
    }
}

/// What the default profile writes on a 16-LP machine.
fn demoted16() -> ProcSettings {
    ProcSettings {
        priority_class: 0x4000,
        affinity: 0xF000,
        io_priority: Some(1),
        memory_priority: Some(2),
    }
}

fn cfg() -> DevModeConfig {
    DevModeConfig {
        enabled: true,
        ..DevModeConfig::default()
    }
}

fn caps_cfg() -> DevModeConfig {
    let mut c = cfg();
    c.limits.cpu_cap_percent = Some(50);
    c
}

/// A temp journal, a fake system and a controller over a fake host.
struct World {
    d: TempDir,
    sys: FakeSystem,
    j: Option<Journal>,
    ctl: DevController<FakeHost>,
}

impl World {
    fn new() -> World {
        let d = TempDir::new();
        let j = Journal::open(d.path()).unwrap();
        World {
            d,
            sys: FakeSystem::new(),
            j: Some(j),
            ctl: DevController::new(FakeHost::default()),
        }
    }

    fn key(&self, pr: &ProcInfo) -> ProcKey {
        ProcKey {
            pid: pr.pid,
            created: self.ctl.host().created_of(pr.pid),
            image: pr.image.clone(),
        }
    }

    /// Give every process in `procs` the settings `s` in the fake system.
    fn seed(&mut self, procs: &[ProcInfo], s: &ProcSettings) {
        for pr in procs {
            let k = self.key(pr);
            self.sys.set_proc(&k, s);
        }
    }

    fn settings(&self, pr: &ProcInfo) -> Option<ProcSettings> {
        self.sys.proc(&self.key(pr))
    }

    fn start(&mut self, g: Game, procs: &[ProcInfo], c: &DevModeConfig) -> DevReport {
        let j = self.j.as_mut().unwrap();
        let mut e = Engine::new(&mut self.sys, j);
        self.ctl.on_game_started(&mut e, g, procs, c, OWN)
    }

    fn tick(&mut self, procs: &[ProcInfo], c: &DevModeConfig) -> DevReport {
        let j = self.j.as_mut().unwrap();
        let mut e = Engine::new(&mut self.sys, j);
        self.ctl.on_tick(&mut e, procs, c, OWN)
    }

    /// Stop without a final process list.
    fn stop(&mut self, g: Game) -> DevReport {
        let j = self.j.as_mut().unwrap();
        let mut e = Engine::new(&mut self.sys, j);
        self.ctl.on_game_stopped(&mut e, g, None, &cfg(), OWN)
    }

    /// Stop with the current process list (final sweep first).
    fn stop_with(&mut self, g: Game, procs: &[ProcInfo], c: &DevModeConfig) -> DevReport {
        let j = self.j.as_mut().unwrap();
        let mut e = Engine::new(&mut self.sys, j);
        self.ctl.on_game_stopped(&mut e, g, Some(procs), c, OWN)
    }

    fn journal(&self) -> &Journal {
        self.j.as_ref().unwrap()
    }

    fn pending_for(&self, k: &ProcKey) -> Vec<(Scope, Option<ProcSettings>, ProcSettings)> {
        let text = k.state_key().to_text();
        self.journal()
            .pending()
            .into_iter()
            .filter(|e| e.key == text)
            .map(|e| {
                (
                    e.scope,
                    e.original.as_deref().and_then(ProcSettings::from_text),
                    ProcSettings::from_text(&e.applied).unwrap(),
                )
            })
            .collect()
    }
}

/// Code (100) -> Code helper (101) -> node (102); notepad (200) is not dev.
fn tree() -> Vec<ProcInfo> {
    vec![
        p(1, 0, "explorer.exe"),
        p(100, 1, "Code.exe"),
        p(101, 100, "Code.exe"),
        p(102, 101, "node.exe"),
        p(200, 1, "notepad.exe"),
    ]
}

fn skipped_pids(r: &DevReport) -> Vec<u32> {
    r.skipped.iter().map(|(p, _)| *p).collect()
}

// ---- basic confine and restore ----

#[test]
fn originals_are_journalled_and_restored_on_stop() {
    let mut w = World::new();
    let procs = tree();
    w.seed(&procs, &normal());

    let r = w.start(FN, &procs, &cfg());
    assert_eq!(r.confined, 3, "{r:?}");
    assert!(r.skipped.is_empty(), "{r:?}");
    assert!(!r.lifted);
    for pr in &procs[1..4] {
        assert_eq!(w.settings(pr), Some(demoted16()), "{pr:?}");
        let k = w.key(pr);
        let pending = w.pending_for(&k);
        assert_eq!(
            pending,
            vec![(Scope::Session { game: FN }, Some(normal()), demoted16())]
        );
    }
    assert!(w
        .journal()
        .pending()
        .iter()
        .all(|e| e.tweak_id == DEV_TWEAK_ID));
    // Not selected: untouched.
    assert_eq!(w.settings(&procs[0]), Some(normal()));
    assert_eq!(w.settings(&procs[4]), Some(normal()));
    let ev = w.ctl.events();
    for pid in [100, 101, 102] {
        assert!(ev.contains(&DevEvent::Confined { pid }), "{ev:?}");
    }
    assert!(w.ctl.events().is_empty(), "events are drained");

    let r = w.stop(FN);
    assert_eq!(r.restored, 3, "{r:?}");
    assert!(r.skipped.is_empty(), "{r:?}");
    for pr in &procs {
        assert_eq!(w.settings(pr), Some(normal()), "{pr:?}");
    }
    assert!(w.journal().pending().is_empty());
    let ev = w.ctl.events();
    for pid in [100, 101, 102] {
        assert!(ev.contains(&DevEvent::Restored { pid }), "{ev:?}");
    }
    assert!(w.ctl.confined_pids().is_empty());
}

#[test]
fn disabled_config_confines_nothing_and_never_calls_the_host() {
    let mut w = World::new();
    let procs = tree();
    w.seed(&procs, &normal());
    let off = DevModeConfig::default();
    assert!(!off.enabled);
    assert_eq!(w.start(FN, &procs, &off), DevReport::default());
    assert_eq!(w.tick(&procs, &off), DevReport::default());
    assert!(w.ctl.host().calls.is_empty());
    assert!(w.journal().pending().is_empty());
    assert_eq!(w.sys.writes(), 0);
    assert_eq!(w.stop(FN), DevReport::default());
}

#[test]
fn started_twice_for_the_same_game_is_a_no_op() {
    let mut w = World::new();
    let procs = tree();
    w.seed(&procs, &normal());
    w.start(FN, &procs, &cfg());
    let calls = w.ctl.host().calls.len();
    let writes = w.sys.writes();
    assert_eq!(w.start(FN, &procs, &cfg()), DevReport::default());
    assert_eq!(w.ctl.host().calls.len(), calls);
    assert_eq!(w.sys.writes(), writes);
    assert_eq!(w.journal().pending().len(), 3);
}

#[test]
fn tick_without_changes_adds_nothing() {
    let mut w = World::new();
    let procs = tree();
    w.seed(&procs, &normal());
    w.start(FN, &procs, &cfg());
    let writes = w.sys.writes();
    let r = w.tick(&procs, &cfg());
    assert_eq!(r, DevReport::default());
    assert_eq!(w.sys.writes(), writes);
    assert_eq!(w.journal().pending().len(), 3);
}

#[test]
fn tick_without_an_active_game_does_nothing() {
    let mut w = World::new();
    let procs = tree();
    w.seed(&procs, &normal());
    assert_eq!(w.tick(&procs, &cfg()), DevReport::default());
    assert!(w.ctl.host().calls.is_empty());
    assert!(w.journal().pending().is_empty());
}

// ---- baseline rule ----

#[test]
fn inherited_child_is_journalled_with_the_nearest_confined_ancestors_original() {
    let mut w = World::new();
    let mut procs = tree();
    // Code's real original (normal; a raised class is never restored).
    let code_original = ProcSettings {
        priority_class: 0x20,
        ..normal()
    };
    w.seed(&procs, &code_original);
    w.start(FN, &procs, &cfg());

    // A new child of node (102) and a grandchild of it appear; both inherit
    // the demotion.
    procs.push(p(103, 102, "cargo-helper.exe"));
    procs.push(p(104, 103, "rustc-helper.exe"));
    w.seed(&procs[5..], &demoted16());
    let r = w.tick(&procs, &cfg());
    assert_eq!(r.confined, 2, "{r:?}");
    for pr in &procs[5..] {
        let k = w.key(pr);
        let pending = w.pending_for(&k);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].1, Some(code_original.clone()), "{pr:?}");
    }

    w.stop(FN);
    for pr in &procs[1..] {
        if pr.pid == 200 {
            continue;
        }
        assert_eq!(w.settings(pr), Some(code_original.clone()), "{pr:?}");
    }
}

#[test]
fn child_that_does_not_look_like_the_profile_journals_its_own_read_back() {
    let mut w = World::new();
    let mut procs = tree();
    w.seed(&procs, &normal());
    w.start(FN, &procs, &cfg());

    // Started by something else with its own settings (for example its
    // own affinity outside the profile mask).
    let own = ProcSettings {
        priority_class: 0x4000,
        affinity: 0x00FF,
        io_priority: Some(2),
        memory_priority: Some(5),
    };
    procs.push(p(105, 102, "tsc.exe"));
    w.seed(&procs[5..], &own);
    w.tick(&procs, &cfg());
    let k = w.key(&procs[5]);
    assert_eq!(w.pending_for(&k)[0].1, Some(own.clone()));
    w.stop(FN);
    assert_eq!(w.settings(&procs[5]), Some(own));
}

#[test]
fn demoted_looking_process_without_a_confined_ancestor_journals_its_read_back() {
    let mut w = World::new();
    let procs = vec![p(300, 1, "node.exe")];
    w.seed(&procs, &demoted16());
    w.start(FN, &procs, &cfg());
    let k = w.key(&procs[0]);
    assert_eq!(w.pending_for(&k)[0].1, Some(demoted16()));
}

// ---- identity and lifecycle ----

#[test]
fn pid_reuse_is_detected_by_creation_time_and_re_confined() {
    let mut w = World::new();
    let procs = vec![p(300, 1, "node.exe")];
    w.seed(&procs, &normal());
    w.start(FN, &procs, &cfg());
    let old = w.key(&procs[0]);

    // The process exits; a new node.exe gets the same pid under another
    // parent (the row changed, so it is identified again).
    w.sys.vanish(&old.state_key());
    w.ctl.host_mut().created.insert(300, 777_777);
    let procs = vec![p(300, 2, "node.exe")];
    let new = w.key(&procs[0]);
    assert_ne!(old, new);
    w.seed(&procs, &normal());
    let r = w.tick(&procs, &cfg());
    assert_eq!(r.confined, 1, "{r:?}");
    assert_eq!(w.sys.proc(&new), Some(demoted16()));
    assert_eq!(w.pending_for(&new).len(), 1);

    let r = w.stop(FN);
    assert_eq!(r.restored, 1, "{r:?}");
    assert_eq!(skipped_pids(&r), vec![300], "the gone instance: {r:?}");
    assert_eq!(w.sys.proc(&new), Some(normal()));
    assert_eq!(
        w.sys.proc(&old),
        Some(demoted16()),
        "the gone instance was never written again"
    );
}

#[test]
fn vanished_pid_is_forgotten_and_stop_reverts_the_rest() {
    let mut w = World::new();
    let mut procs = tree();
    w.seed(&procs, &normal());
    w.start(FN, &procs, &cfg());
    let gone = procs.remove(3); // node 102
    let gone_key = w.key(&gone).state_key();
    w.sys.vanish(&gone_key);
    let r = w.tick(&procs, &cfg());
    assert_eq!(r, DevReport::default());
    assert_eq!(w.ctl.confined_pids(), vec![100, 101]);

    let r = w.stop(FN);
    assert_eq!(r.restored, 2, "{r:?}");
    assert_eq!(skipped_pids(&r), vec![102], "{r:?}");
    assert!(r.skipped[0].1.contains("restore failed"), "{r:?}");
    assert_eq!(w.settings(&procs[1]), Some(normal()));
    assert_eq!(w.settings(&procs[2]), Some(normal()));
    let ev = w.ctl.events();
    assert!(
        ev.iter()
            .any(|e| matches!(e, DevEvent::Skipped { pid: 102, .. })),
        "{ev:?}"
    );
}

#[test]
fn image_change_under_the_same_pid_is_forgotten() {
    let mut w = World::new();
    let procs = vec![p(300, 1, "node.exe")];
    w.seed(&procs, &normal());
    w.start(FN, &procs, &cfg());
    // Same pid, now a different (non-dev) image.
    let r = w.tick(&[p(300, 1, "notepad.exe")], &cfg());
    assert_eq!(r, DevReport::default());
    assert!(w.ctl.confined_pids().is_empty());
}

#[test]
fn second_game_while_confined_adds_no_duplicates() {
    let mut w = World::new();
    let procs = tree();
    w.seed(&procs, &normal());
    w.start(FN, &procs, &cfg());
    let r = w.start(VAL, &procs, &cfg());
    assert_eq!(r.confined, 0, "{r:?}");
    assert_eq!(w.journal().pending().len(), 3);

    // The first game stops: the other is still running, nothing changes.
    assert_eq!(w.stop(FN), DevReport::default());
    assert_eq!(w.journal().pending().len(), 3);
    assert_eq!(w.settings(&procs[1]), Some(demoted16()));

    let r = w.stop(VAL);
    assert_eq!(r.restored, 3);
    assert_eq!(w.settings(&procs[1]), Some(normal()));
    // Stop of a game that is not active: nothing.
    assert_eq!(w.stop(VAL), DevReport::default());
}

#[test]
fn overlapping_games_with_the_session_manager_re_confine_under_the_remaining_game() {
    // Documented limitation: dev entries are scoped to the FIRST game. When
    // it stops while the other runs, SessionManager::on_stopped reverts them;
    // the next tick re-confines under the remaining game.
    let d = TempDir::new();
    let procs = tree();
    let mut sys = FakeSystem::new();
    let host = FakeHost::default();
    for pr in &procs {
        sys.set_proc(
            &ProcKey {
                pid: pr.pid,
                created: host.created_of(pr.pid),
                image: pr.image.clone(),
            },
            &normal(),
        );
    }
    let mut sm = SessionManager::new(sys, Journal::open(d.path()).unwrap(), vec![]);
    let mut ctl = DevController::new(host);
    let key = |pid: u32, image: &str| ProcKey {
        pid,
        created: 1000 + pid as u64,
        image: image.into(),
    };

    sm.on_started(FN).unwrap();
    ctl.on_game_started(&mut sm.engine(), FN, &procs, &cfg(), OWN);
    sm.on_started(VAL).unwrap();
    let r = ctl.on_game_started(&mut sm.engine(), VAL, &procs, &cfg(), OWN);
    assert_eq!(r.confined, 0);
    assert_eq!(sm.journal().pending().len(), 3);

    // Fortnite stops first: the session manager reverts its entries,
    // including dev mode's (scoped to Fortnite).
    let rep = sm.on_stopped(FN);
    assert_eq!(rep.reverted, 3);
    assert_eq!(
        ctl.on_game_stopped(&mut sm.engine(), FN, None, &cfg(), OWN),
        DevReport::default()
    );
    assert_eq!(sm.sys().proc(&key(100, "Code.exe")), Some(normal()));

    // Next tick: reverted behind its back -> re-confined under Valorant.
    let r = ctl.on_tick(&mut sm.engine(), &procs, &cfg(), OWN);
    assert_eq!(r.confined, 3, "{r:?}");
    assert_eq!(sm.sys().proc(&key(100, "Code.exe")), Some(demoted16()));
    let pending = sm.journal().pending();
    assert_eq!(pending.len(), 3);
    assert!(pending
        .iter()
        .all(|e| e.scope == Scope::Session { game: VAL }));
    assert!(pending
        .iter()
        .all(|e| e.original.as_deref() == Some(normal().to_text().as_str())));

    sm.on_stopped(VAL);
    ctl.on_game_stopped(&mut sm.engine(), VAL, None, &cfg(), OWN);
    assert_eq!(sm.sys().proc(&key(100, "Code.exe")), Some(normal()));
    assert!(sm.journal().pending().is_empty());
}

#[test]
fn reverted_behind_its_back_is_re_confined() {
    let mut w = World::new();
    let procs = tree();
    w.seed(&procs, &normal());
    w.start(FN, &procs, &cfg());
    // Something else (the panic button, a recover) reverts everything.
    {
        let j = w.j.as_mut().unwrap();
        let rep = Engine::new(&mut w.sys, j).revert_where(|_| true);
        assert_eq!(rep.reverted, 3);
    }
    assert_eq!(w.settings(&procs[1]), Some(normal()));
    let r = w.tick(&procs, &cfg());
    assert_eq!(r.confined, 3, "{r:?}");
    assert_eq!(w.settings(&procs[1]), Some(demoted16()));
    let r = w.stop(FN);
    assert_eq!(r.restored, 3);
    assert_eq!(w.settings(&procs[1]), Some(normal()));
}

#[test]
fn lift_for_session_reverts_and_stays_lifted_until_stop() {
    let mut w = World::new();
    let procs = tree();
    w.seed(&procs, &normal());
    w.start(FN, &procs, &caps_cfg());
    let r = {
        let j = w.j.as_mut().unwrap();
        w.ctl.lift_for_session(&mut Engine::new(&mut w.sys, j))
    };
    assert!(r.lifted);
    assert_eq!(r.restored, 3);
    assert!(w.ctl.is_lifted());
    assert_eq!(w.settings(&procs[1]), Some(normal()));
    assert_eq!(w.tick(&procs, &caps_cfg()).confined, 0);
    assert_eq!(
        w.ctl.host().caps_calls(),
        vec![
            "caps_assign 100",
            "caps_apply",
            "caps_assign 101",
            "caps_assign 102",
            "caps_lift"
        ]
    );
    w.stop(FN);
    assert!(!w.ctl.is_lifted());
    assert_eq!(w.start(FN, &procs, &caps_cfg()).confined, 3);
}

// ---- protected descendants ----

#[test]
fn protected_descendant_found_on_a_later_tick_lifts_and_stays_lifted() {
    let mut w = World::new();
    let mut procs = tree();
    w.seed(&procs, &normal());
    w.start(FN, &procs, &cfg());

    // The game is started from a VS Code terminal: it is a descendant of a
    // confined process.
    procs.push(p(400, 101, "powershell.exe"));
    procs.push(p(401, 400, "FortniteClient-Win64-Shipping.exe"));
    let r = w.tick(&procs, &cfg());
    assert!(r.lifted, "{r:?}");
    assert_eq!(r.confined, 0);
    assert_eq!(r.restored, 3);
    for pr in &procs[1..4] {
        assert_eq!(w.settings(pr), Some(normal()), "{pr:?}");
    }
    assert!(w.journal().pending().is_empty());
    let ev = w.ctl.events();
    assert!(
        ev.contains(&DevEvent::LiftedProtectedDescendant { pid: 401 }),
        "{ev:?}"
    );
    assert!(w.ctl.host().caps_calls().is_empty(), "no caps configured");

    // Stays lifted: new dev processes are not confined.
    procs.push(p(500, 1, "node.exe"));
    let calls = w.ctl.host().calls.len();
    assert_eq!(w.tick(&procs, &cfg()), DevReport::default());
    assert_eq!(
        w.ctl.host().calls.len(),
        calls,
        "no host calls while lifted"
    );
    assert!(w.journal().pending().is_empty());

    // Reset only when the game session ends.
    w.stop(FN);
    procs.retain(|pr| pr.pid != 401);
    w.seed(&procs, &normal());
    let r = w.start(FN, &procs, &cfg());
    assert!(!r.lifted);
    assert!(r.confined > 0, "{r:?}");
}

#[test]
fn protected_descendant_at_start_confines_nothing() {
    let mut w = World::new();
    let mut procs = tree();
    procs.push(p(401, 102, "VALORANT-Win64-Shipping.exe"));
    w.seed(&procs, &normal());
    let r = w.start(VAL, &procs, &caps_cfg());
    assert!(r.lifted, "{r:?}");
    assert_eq!(r.confined, 0);
    assert_eq!(w.sys.writes(), 0, "nothing written");
    assert!(w.journal().pending().is_empty());
    assert!(w.ctl.host().calls.is_empty(), "{:?}", w.ctl.host().calls);
    assert!(w
        .ctl
        .events()
        .contains(&DevEvent::LiftedProtectedDescendant { pid: 401 }));
}

#[test]
fn protected_process_elsewhere_does_not_lift() {
    let mut w = World::new();
    let mut procs = tree();
    procs.push(p(600, 1, "EpicGamesLauncher.exe"));
    procs.push(p(601, 600, "FortniteClient-Win64-Shipping.exe"));
    procs.push(p(602, 601, "node.exe")); // under the game: never selected
    w.seed(&procs, &normal());
    let r = w.start(FN, &procs, &cfg());
    assert!(!r.lifted);
    assert_eq!(r.confined, 3);
    assert_eq!(w.settings(&procs[7]), Some(normal()));
}

#[test]
fn odd_process_tables_terminate_without_panicking() {
    let mut w = World::new();
    let procs = vec![
        p(100, 101, "Code.exe"),
        p(101, 100, "node.exe"),
        p(102, 102, "vgc.exe"),      // self-parent, protected
        p(103, 104, "VALORANT.exe"), // cycle of protected
        p(104, 103, "RiotClientServices.exe"),
        p(105, 99_999, "BEService.exe"), // missing parent
        p(100, 1, "Code.exe"),           // duplicate pid row
        p(0, 0, "System Idle Process"),
        p(4, 0, "System"),
    ];
    w.seed(&procs, &normal());
    let r = w.start(FN, &procs, &cfg());
    assert!(!r.lifted, "{r:?}");
    assert_eq!(r.confined, 2, "{r:?}");
    let r = w.tick(&procs, &cfg());
    assert_eq!(r, DevReport::default());
    // A protected process inside the confined cycle lifts.
    let mut cyc = procs.clone();
    cyc.push(p(106, 101, "vgc.exe"));
    assert!(w.tick(&cyc, &cfg()).lifted);
    w.stop(FN);
}

// ---- per-pid failures ----

#[test]
fn identify_error_skips_only_that_pid() {
    let mut w = World::new();
    let procs = tree();
    w.seed(&procs, &normal());
    w.ctl.host_mut().fail_identify.insert(101);
    let r = w.start(FN, &procs, &cfg());
    assert_eq!(r.confined, 2);
    assert_eq!(skipped_pids(&r), vec![101]);
    assert!(r.skipped[0].1.contains("identify"), "{r:?}");
    assert_eq!(w.settings(&procs[2]), Some(normal()));
    assert_eq!(w.settings(&procs[3]), Some(demoted16()));
    assert!(w
        .ctl
        .events()
        .iter()
        .any(|e| matches!(e, DevEvent::Skipped { pid: 101, .. })));
}

#[test]
fn allowed_mask_zero_is_skipped_with_reason() {
    let mut w = World::new();
    let procs = tree();
    w.seed(&procs, &normal());
    w.ctl.host_mut().allowed.insert(101, 0);
    let r = w.start(FN, &procs, &cfg());
    assert_eq!(r.confined, 2);
    assert_eq!(skipped_pids(&r), vec![101]);
    assert!(
        r.skipped[0].1.contains("affinity unknown or multi-group"),
        "{r:?}"
    );
    assert!(w.pending_for(&w.key(&procs[2])).is_empty());
    assert_eq!(w.settings(&procs[2]), Some(normal()));
}

#[test]
fn twelve_lp_machine_gets_the_fallback_mask() {
    let mut w = World::new();
    let procs = vec![p(300, 1, "node.exe")];
    let twelve = ProcSettings {
        affinity: 0xFFF,
        ..normal()
    };
    w.seed(&procs, &twelve);
    w.ctl.host_mut().allowed.insert(300, 0xFFF);
    let r = w.start(FN, &procs, &cfg());
    assert_eq!(r.confined, 1);
    let got = w.settings(&procs[0]).unwrap();
    assert_eq!(got.affinity, 0xE00, "highest 3 of 12");
    assert_eq!(got.priority_class, 0x4000);

    // An inherited child on that machine is recognised with the effective
    // mask (0xE00 is not inside the configured 0xF000).
    let mut procs = procs;
    procs.push(p(301, 300, "esbuild-child.exe"));
    w.ctl.host_mut().allowed.insert(301, 0xFFF);
    w.seed(&procs[1..], &got);
    w.tick(&procs, &cfg());
    let k = w.key(&procs[1]);
    assert_eq!(w.pending_for(&k)[0].1, Some(twelve.clone()));
    w.stop(FN);
    assert_eq!(w.settings(&procs[0]), Some(twelve.clone()));
    assert_eq!(w.settings(&procs[1]), Some(twelve));
}

#[test]
fn non_restorable_original_is_skipped_and_never_written() {
    let mut w = World::new();
    let procs = tree();
    w.seed(&procs, &normal());
    let realtime = ProcSettings {
        priority_class: 0x100,
        ..normal()
    };
    let k = w.key(&procs[2]);
    w.sys.set_proc(&k, &realtime);
    let writes = w.sys.writes();
    let r = w.start(FN, &procs, &cfg());
    assert_eq!(r.confined, 2);
    assert_eq!(skipped_pids(&r), vec![101]);
    assert!(
        r.skipped[0].1.contains("cannot be restored safely"),
        "{r:?}"
    );
    assert_eq!(w.sys.proc(&k), Some(realtime));
    assert!(w.pending_for(&k).is_empty());
    assert_eq!(w.sys.writes(), writes + 2);
}

#[test]
fn a_high_priority_original_is_skipped_with_a_reason_and_never_written() {
    let mut w = World::new();
    let procs = tree();
    w.seed(&procs, &normal());
    let high = ProcSettings {
        priority_class: 0x80,
        ..normal()
    };
    let k = w.key(&procs[2]);
    w.sys.set_proc(&k, &high);
    let r = w.start(FN, &procs, &cfg());
    assert_eq!(skipped_pids(&r), vec![101]);
    assert!(
        r.skipped[0].1.contains("cannot be restored safely"),
        "{r:?}"
    );
    assert_eq!(w.sys.proc(&k), Some(high));
    assert!(w.pending_for(&k).is_empty());
}

#[test]
fn unreadable_or_garbage_settings_are_skipped() {
    let mut w = World::new();
    let procs = tree();
    w.seed(&procs, &normal());
    // 100: no value at all; 101: garbage text; 102: read error.
    let k100 = w.key(&procs[1]);
    let k101 = w.key(&procs[2]);
    let k102 = w.key(&procs[3]);
    w.sys.remove(&k100.state_key()).unwrap();
    w.sys = std::mem::take(&mut w.sys).with(k101.state_key(), "{\"priority_class\":");
    w.sys.vanish(&k102.state_key());
    let r = w.start(FN, &procs, &cfg());
    assert_eq!(r.confined, 0);
    assert_eq!(skipped_pids(&r), vec![100, 101, 102]);
    assert!(w.journal().pending().is_empty());
}

#[test]
fn write_failure_is_reported_journalled_and_restored_at_stop() {
    let mut w = World::new();
    let procs = vec![p(300, 1, "node.exe"), p(301, 1, "git.exe")];
    w.seed(&procs, &normal());
    w.sys.fail_next_write();
    let r = w.start(FN, &procs, &cfg());
    assert_eq!(r.confined, 1, "{r:?}");
    assert_eq!(skipped_pids(&r), vec![300]);
    assert!(r.skipped[0].1.contains("write failed"), "{r:?}");
    assert_eq!(w.settings(&procs[1]), Some(demoted16()));
    // The failed one is journalled and not retried every tick.
    let pending = w.journal().pending().len();
    assert_eq!(pending, 2);
    w.tick(&procs, &cfg());
    assert_eq!(w.journal().pending().len(), pending, "no retry spam");
    let r = w.stop(FN);
    assert_eq!(r.restored, 2);
    assert_eq!(w.settings(&procs[0]), Some(normal()));
}

// ---- crash recovery ----

#[test]
fn crash_recovery_restores_originals_through_the_session_manager() {
    let mut w = World::new();
    let mut procs = tree();
    let code_original = ProcSettings {
        priority_class: 0x20,
        ..normal()
    };
    w.seed(&procs, &code_original);
    w.start(FN, &procs, &cfg());
    procs.push(p(103, 102, "child.exe"));
    w.seed(&procs[5..], &demoted16());
    w.tick(&procs, &cfg());
    assert_eq!(w.journal().pending().len(), 4);

    // Crash: the controller and journal handle go away without a stop.
    let World { d, sys, j, ctl } = w;
    drop(ctl);
    drop(j);

    let mut sm = SessionManager::new(sys, Journal::open(d.path()).unwrap(), vec![]);
    let rep = sm.recover();
    assert_eq!(rep.reverted, 4, "{rep:?}");
    assert!(rep.failed.is_empty());
    let host = FakeHost::default();
    for pr in &procs[1..] {
        if pr.pid == 200 {
            continue;
        }
        let k = ProcKey {
            pid: pr.pid,
            created: host.created_of(pr.pid),
            image: pr.image.clone(),
        };
        assert_eq!(sm.sys().proc(&k), Some(code_original.clone()), "{pr:?}");
    }
    assert!(sm.journal().pending().is_empty());
}

// ---- caps ----

#[test]
fn caps_are_never_called_without_caps_configured() {
    let mut w = World::new();
    let procs = tree();
    w.seed(&procs, &normal());
    w.start(FN, &procs, &cfg());
    w.tick(&procs, &cfg());
    w.stop(FN);
    assert!(w.ctl.host().caps_calls().is_empty());
    let ev = w.ctl.events();
    assert!(!ev.contains(&DevEvent::CapsApplied));
    assert!(!ev.contains(&DevEvent::CapsLifted));
}

#[test]
fn caps_apply_once_for_several_pids_and_lift_on_stop() {
    let mut w = World::new();
    let mut procs = tree();
    w.seed(&procs, &normal());
    w.ctl.host_mut().apply_warnings = vec!["net cap not supported".into()];
    let mut c = cfg();
    c.limits.net_cap_bytes_per_sec = Some(1_000_000);
    w.start(FN, &procs, &c);
    procs.push(p(103, 102, "child.exe"));
    w.seed(&procs[5..], &demoted16());
    w.tick(&procs, &c);
    w.tick(&procs, &c);
    assert_eq!(
        w.ctl.host().caps_calls(),
        vec![
            "caps_assign 100",
            "caps_apply",
            "caps_assign 101",
            "caps_assign 102",
            "caps_assign 103"
        ]
    );
    let ev = w.ctl.events();
    assert!(ev.contains(&DevEvent::CapsApplied));
    assert!(ev.contains(&DevEvent::Warning("net cap not supported".into())));

    w.stop(FN);
    let caps = w.ctl.host().caps_calls();
    assert_eq!(caps.last().map(String::as_str), Some("caps_lift"));
    assert_eq!(caps.iter().filter(|c| *c == "caps_lift").count(), 1);
    assert!(w.ctl.events().contains(&DevEvent::CapsLifted));

    // A new session applies again, once.
    w.start(VAL, &procs, &c);
    let caps = w.ctl.host().caps_calls();
    assert_eq!(caps.iter().filter(|c| *c == "caps_apply").count(), 2);
}

#[test]
fn caps_assign_failure_keeps_the_per_process_confinement() {
    let mut w = World::new();
    let procs = tree();
    w.seed(&procs, &normal());
    w.ctl.host_mut().fail_assign.insert(100);
    let r = w.start(FN, &procs, &caps_cfg());
    assert_eq!(r.confined, 3);
    assert_eq!(w.settings(&procs[1]), Some(demoted16()));
    assert_eq!(
        w.ctl.host().caps_calls(),
        vec![
            "caps_assign 100",
            "caps_assign 101",
            "caps_apply",
            "caps_assign 102"
        ]
    );
    let ev = w.ctl.events();
    assert!(
        ev.iter()
            .any(|e| matches!(e, DevEvent::Warning(m) if m.contains("pid 100"))),
        "{ev:?}"
    );
}

#[test]
fn protected_lift_also_lifts_caps() {
    let mut w = World::new();
    let mut procs = tree();
    w.seed(&procs, &normal());
    w.start(FN, &procs, &caps_cfg());
    procs.push(p(401, 102, "FortniteClient-Win64-Shipping.exe"));
    assert!(w.tick(&procs, &caps_cfg()).lifted);
    let caps = w.ctl.host().caps_calls();
    assert_eq!(caps.last().map(String::as_str), Some("caps_lift"));
    // Stop does not lift a second time.
    w.stop(FN);
    let caps = w.ctl.host().caps_calls();
    assert_eq!(caps.iter().filter(|c| *c == "caps_lift").count(), 1);
}

// ---- idle-priority profile ----

#[test]
fn idle_profile_without_io_or_memory_lowering() {
    let mut w = World::new();
    let procs = vec![p(300, 1, "node.exe")];
    w.seed(&procs, &normal());
    let mut c = cfg();
    c.limits.priority = PriorityClass::Idle;
    c.limits.io_priority_low = false;
    c.limits.memory_priority_low = false;
    w.start(FN, &procs, &c);
    assert_eq!(
        w.settings(&procs[0]),
        Some(ProcSettings {
            priority_class: 0x40,
            affinity: 0xF000,
            io_priority: Some(2),
            memory_priority: Some(5),
        })
    );
    w.stop(FN);
    assert_eq!(w.settings(&procs[0]), Some(normal()));
}

#[test]
fn journal_keys_are_proc_settings_keys() {
    let mut w = World::new();
    let procs = vec![p(300, 1, "node.exe")];
    w.seed(&procs, &normal());
    w.start(FN, &procs, &cfg());
    let e = w.journal().pending()[0].clone();
    assert_eq!(
        StateKey::from_text(&e.key),
        Some(StateKey::ProcSettings {
            pid: 300,
            created: 1300,
            image: "node.exe".into()
        })
    );
}

#[test]
fn a_failing_pid_is_cached_and_retried_after_twelve_ticks_or_a_row_change() {
    let mut w = World::new();
    let mut procs = tree();
    w.seed(&procs, &normal());
    w.ctl.host_mut().fail_identify.insert(101);
    let r = w.start(FN, &procs, &cfg());
    assert_eq!(skipped_pids(&r), vec![101]);
    assert_eq!(r.identified, 3);
    // Cached: no host calls, nothing reported, for 11 ticks.
    for _ in 0..11 {
        let r = w.tick(&procs, &cfg());
        assert_eq!(r, DevReport::default());
    }
    assert_eq!(w.ctl.host().identify_calls(), 3);
    // The 12th tick retries.
    let r = w.tick(&procs, &cfg());
    assert_eq!(skipped_pids(&r), vec![101]);
    assert_eq!(r.identified, 1);
    // A changed row retries at once.
    procs[2].ppid = 1;
    let r = w.tick(&procs, &cfg());
    assert_eq!(r.identified, 1);
    // The event is logged once per session.
    let skipped_events = w
        .ctl
        .events()
        .into_iter()
        .filter(|e| matches!(e, DevEvent::Skipped { .. }))
        .count();
    assert_eq!(skipped_events, 1);
    // Once identify works, it is confined on the next retry.
    w.ctl.host_mut().fail_identify.clear();
    procs[2].ppid = 100;
    assert_eq!(w.tick(&procs, &cfg()).confined, 1);
}

#[test]
fn identify_failing_later_for_a_confined_pid_keeps_it_confined() {
    let mut w = World::new();
    let procs = tree();
    w.seed(&procs, &normal());
    w.start(FN, &procs, &cfg());
    w.ctl.host_mut().fail_identify.insert(101);
    let r = w.tick(&procs, &cfg());
    assert_eq!(r, DevReport::default());
    assert_eq!(w.ctl.confined_pids(), vec![100, 101, 102]);
    assert_eq!(w.stop(FN).restored, 3);
    assert_eq!(w.settings(&procs[2]), Some(normal()));
}

#[test]
fn protected_child_of_an_exited_confined_process_still_lifts() {
    // A confined shell launches the game and exits before the next tick:
    // the game's parent pid is gone, but the game may have inherited the
    // demotion.
    let mut w = World::new();
    let mut procs = tree();
    procs.push(p(400, 101, "powershell.exe"));
    w.seed(&procs, &normal());
    w.start(FN, &procs, &cfg());
    assert!(w.ctl.confined_pids().contains(&400));
    procs.retain(|pr| pr.pid != 400);
    assert!(!w.tick(&procs, &cfg()).lifted);
    procs.push(p(401, 400, "FortniteClient-Win64-Shipping.exe"));
    let r = w.tick(&procs, &cfg());
    assert!(r.lifted, "{r:?}");
    assert!(w
        .ctl
        .events()
        .contains(&DevEvent::LiftedProtectedDescendant { pid: 401 }));
}

// ---- fix round 1 ----

#[test]
fn stable_pids_are_identified_once_over_many_ticks() {
    let mut w = World::new();
    let procs = tree();
    w.seed(&procs, &normal());
    let mut identified = w.start(FN, &procs, &cfg()).identified;
    for _ in 0..20 {
        identified += w.tick(&procs, &cfg()).identified;
    }
    assert_eq!(identified, 3, "3 stable pids over 20 ticks");
    assert_eq!(w.ctl.host().identify_calls(), 3);
    assert_eq!(
        w.ctl.host().calls.len(),
        6,
        "identify + allowed once each: {:?}",
        w.ctl.host().calls
    );
}

#[test]
fn pid_reused_under_the_same_row_within_a_tick_is_not_re_identified() {
    // Documented residual risk: same pid, same parent, same image.
    let mut w = World::new();
    let procs = vec![p(300, 1, "node.exe")];
    w.seed(&procs, &normal());
    w.start(FN, &procs, &cfg());
    w.ctl.host_mut().created.insert(300, 5);
    assert_eq!(w.tick(&procs, &cfg()), DevReport::default());
    assert_eq!(w.ctl.host().identify_calls(), 1);
}

#[test]
fn orphaned_inherited_child_is_journalled_with_its_exited_parents_original() {
    let mut w = World::new();
    let mut procs = tree();
    let node_original = ProcSettings {
        priority_class: 0x20,
        ..normal()
    };
    w.seed(&procs, &normal());
    let node_key = w.key(&procs[3]);
    w.sys.set_proc(&node_key, &node_original);
    w.start(FN, &procs, &cfg());

    // node (102) spawns a child, then exits before the next tick.
    let node = procs.remove(3);
    let node_state = w.key(&node).state_key();
    w.sys.vanish(&node_state);
    procs.push(p(103, 102, "worker.exe"));
    w.seed(&procs[4..], &demoted16());
    let r = w.tick(&procs, &cfg());
    assert_eq!(r.confined, 1, "{r:?}");
    let k = w.key(&procs[4]);
    assert_eq!(w.pending_for(&k)[0].1, Some(node_original.clone()));
    w.stop(FN);
    assert_eq!(w.settings(&procs[4]), Some(node_original));
}

#[test]
fn unselected_child_of_a_confined_non_root_is_journalled() {
    // node.exe is an extra (not a root); its later children inherit.
    let mut w = World::new();
    let mut procs = vec![p(1, 0, "explorer.exe"), p(300, 1, "node.exe")];
    let node_original = ProcSettings {
        priority_class: 0x20,
        ..normal()
    };
    w.seed(&procs, &node_original);
    w.start(FN, &procs, &cfg());
    procs.push(p(301, 300, "esbuild.exe"));
    procs.push(p(302, 301, "esbuild-worker.exe"));
    w.seed(&procs[2..], &demoted16());
    let r = w.tick(&procs, &cfg());
    assert_eq!(r.confined, 2, "{r:?}");
    w.stop(FN);
    assert_eq!(w.settings(&procs[2]), Some(node_original.clone()));
    assert_eq!(w.settings(&procs[3]), Some(node_original));
}

#[test]
fn final_sweep_at_stop_journals_children_born_after_the_last_tick() {
    let mut w = World::new();
    let mut procs = tree();
    let code_original = ProcSettings {
        priority_class: 0x20,
        ..normal()
    };
    w.seed(&procs, &code_original);
    w.start(FN, &procs, &cfg());
    procs.push(p(103, 102, "late-child.exe"));
    w.seed(&procs[5..], &demoted16());
    let r = w.stop_with(FN, &procs, &cfg());
    assert_eq!(r.confined, 1, "{r:?}");
    assert_eq!(r.restored, 4, "{r:?}");
    assert_eq!(w.settings(&procs[5]), Some(code_original));
    assert!(w.journal().pending().is_empty());

    // Without a list (Task 36 must pass one), the late child is left as is.
    let mut w = World::new();
    let mut procs = tree();
    w.seed(&procs, &normal());
    w.start(FN, &procs, &cfg());
    procs.push(p(103, 102, "late-child.exe"));
    w.seed(&procs[5..], &demoted16());
    w.stop(FN);
    assert_eq!(w.settings(&procs[5]), Some(demoted16()));
}

#[test]
fn final_sweep_is_skipped_when_lifted_and_when_other_games_remain() {
    let mut w = World::new();
    let mut procs = tree();
    w.seed(&procs, &normal());
    w.start(FN, &procs, &cfg());
    w.start(VAL, &procs, &cfg());
    procs.push(p(103, 102, "late-child.exe"));
    w.seed(&procs[5..], &demoted16());
    assert_eq!(w.stop_with(FN, &procs, &cfg()), DevReport::default());
    let r = {
        let j = w.j.as_mut().unwrap();
        w.ctl.lift_for_session(&mut Engine::new(&mut w.sys, j))
    };
    assert!(r.lifted);
    let calls = w.ctl.host().calls.len();
    let r = w.stop_with(VAL, &procs, &cfg());
    assert_eq!(r.confined, 0);
    assert_eq!(w.ctl.host().calls.len(), calls);
}

#[test]
fn lift_while_idle_is_a_no_op_and_the_next_session_confines() {
    let mut w = World::new();
    let procs = tree();
    w.seed(&procs, &normal());
    let r = {
        let j = w.j.as_mut().unwrap();
        w.ctl.lift_for_session(&mut Engine::new(&mut w.sys, j))
    };
    assert_eq!(r, DevReport::default());
    assert!(!w.ctl.is_lifted());
    assert_eq!(w.start(FN, &procs, &cfg()).confined, 3);
}

#[test]
fn ticks_after_a_gone_based_lift_do_not_repeat_the_event() {
    let mut w = World::new();
    let mut procs = tree();
    procs.push(p(400, 101, "powershell.exe"));
    w.seed(&procs, &normal());
    w.start(FN, &procs, &cfg());
    procs.retain(|pr| pr.pid != 400);
    procs.push(p(401, 400, "FortniteClient-Win64-Shipping.exe"));
    assert!(w.tick(&procs, &cfg()).lifted);
    for _ in 0..5 {
        assert_eq!(w.tick(&procs, &cfg()), DevReport::default());
    }
    let lifts = w
        .ctl
        .events()
        .into_iter()
        .filter(|e| matches!(e, DevEvent::LiftedProtectedDescendant { .. }))
        .count();
    assert_eq!(lifts, 1);
}

#[test]
fn gone_pid_now_a_live_unrelated_process_does_not_lift() {
    let mut w = World::new();
    let mut procs = tree();
    procs.push(p(400, 101, "powershell.exe"));
    w.seed(&procs, &normal());
    w.start(FN, &procs, &cfg());
    // powershell exits and its pid is reused by notepad under explorer,
    // which then has the game as a child.
    procs.retain(|pr| pr.pid != 400);
    procs.push(p(400, 1, "notepad.exe"));
    procs.push(p(401, 400, "FortniteClient-Win64-Shipping.exe"));
    let r = w.tick(&procs, &cfg());
    assert!(!r.lifted, "{r:?}");
    assert_eq!(w.ctl.confined_pids(), vec![100, 101, 102]);
}

#[test]
fn lying_host_identity_is_refused() {
    let mut w = World::new();
    let procs = tree();
    w.seed(&procs, &normal());
    w.ctl.host_mut().lie_image.insert(100, "vgc.exe".into());
    w.ctl
        .host_mut()
        .lie_image
        .insert(101, "explorer.exe".into());
    w.ctl.host_mut().lie_image.insert(102, "other.exe".into());
    let r = w.start(FN, &procs, &cfg());
    assert_eq!(r.confined, 0, "{r:?}");
    assert_eq!(skipped_pids(&r), vec![100, 101, 102]);
    assert!(r.skipped[0].1.contains("protected or critical"), "{r:?}");
    assert!(r.skipped[1].1.contains("protected or critical"), "{r:?}");
    assert!(r.skipped[2].1.contains("the snapshot says"), "{r:?}");
    assert!(w.journal().pending().is_empty());
    assert_eq!(w.ctl.host().calls.len(), 3, "nothing after identify");
}

#[test]
fn very_low_and_idle_originals_are_never_raised() {
    let mut w = World::new();
    let procs = vec![p(300, 1, "node.exe"), p(301, 1, "git.exe")];
    let idle_low = ProcSettings {
        priority_class: 0x40,
        affinity: 0xFFFF,
        io_priority: Some(0),
        memory_priority: Some(1),
    };
    w.seed(&procs[..1], &idle_low);
    w.seed(&procs[1..], &normal());
    w.start(FN, &procs, &cfg());
    assert_eq!(
        w.settings(&procs[0]),
        Some(ProcSettings {
            affinity: 0xF000,
            ..idle_low.clone()
        })
    );
    assert_eq!(w.settings(&procs[1]), Some(demoted16()));
    w.stop(FN);
    assert_eq!(w.settings(&procs[0]), Some(idle_low));
}

#[test]
fn child_inheriting_an_idle_parent_uses_the_parents_original() {
    // The parent stays idle (never raised), so the child's read-back does
    // not "look like" the below-normal profile; it equals what was applied
    // to the parent, which counts as inherited.
    let mut w = World::new();
    let mut procs = vec![p(300, 1, "node.exe")];
    let idle = ProcSettings {
        priority_class: 0x40,
        ..normal()
    };
    w.seed(&procs, &idle);
    w.start(FN, &procs, &cfg());
    let applied = w.settings(&procs[0]).unwrap();
    procs.push(p(301, 300, "child.exe"));
    w.seed(&procs[1..], &applied);
    w.tick(&procs, &cfg());
    let k = w.key(&procs[1]);
    assert_eq!(w.pending_for(&k)[0].1, Some(idle.clone()));
    w.stop(FN);
    assert_eq!(w.settings(&procs[1]), Some(idle));
}

// ---- fix round 2 ----

fn identify_calls_for(w: &World, pid: u32) -> usize {
    let needle = format!("identify {pid}");
    w.ctl.host().calls.iter().filter(|c| **c == needle).count()
}

#[test]
fn stale_parent_link_does_not_demote_an_older_unrelated_process() {
    // A browser started long ago by an updater that exited: its ppid (650)
    // dangles. A short-lived rustc.exe gets pid 650.
    let mut w = World::new();
    let mut procs = vec![
        p(1, 0, "explorer.exe"),
        p(700, 650, "browser.exe"),
        p(701, 700, "browser-tab.exe"),
        p(650, 1, "rustc.exe"),
    ];
    w.ctl.host_mut().created.insert(700, 10);
    w.ctl.host_mut().created.insert(701, 11);
    w.seed(&procs, &normal());
    let r = w.start(FN, &procs, &cfg());
    assert_eq!(r.confined, 1, "only rustc: {r:?}");
    let why = &r.skipped.iter().find(|(p, _)| *p == 700).unwrap().1;
    assert!(why.contains("stale parent link"), "{why}");
    assert!(
        r.skipped
            .iter()
            .any(|(p, why)| *p == 701 && why.contains("parent not confined")),
        "{r:?}"
    );
    assert_eq!(identify_calls_for(&w, 701), 0, "never identified");

    // rustc exits: its pid is a dangling parent of the browser now.
    let rustc = procs.pop().unwrap();
    let rustc_key = w.key(&rustc).state_key();
    w.sys.vanish(&rustc_key);
    for _ in 0..14 {
        w.tick(&procs, &cfg());
    }
    assert_eq!(w.settings(&procs[1]), Some(normal()));
    assert_eq!(w.settings(&procs[2]), Some(normal()));
    assert_eq!(w.ctl.confined_pids(), Vec::<u32>::new());
}

#[test]
fn child_created_after_its_confined_parent_is_confined_one_predating_it_is_skipped() {
    let mut w = World::new();
    let mut procs = tree();
    w.seed(&procs, &normal());
    w.start(FN, &procs, &cfg());
    procs.push(p(103, 102, "stale.exe"));
    procs.push(p(104, 102, "fresh.exe"));
    w.ctl.host_mut().created.insert(103, 5); // before node (1102)
    w.seed(&procs[5..], &demoted16());
    let r = w.tick(&procs, &cfg());
    assert_eq!(r.confined, 1, "{r:?}");
    assert_eq!(skipped_pids(&r), vec![103]);
    assert!(
        r.skipped[0].1.contains("predates its apparent parent"),
        "{r:?}"
    );
    assert_eq!(w.ctl.confined_pids(), vec![100, 101, 102, 104]);
}

#[test]
fn children_are_processed_after_their_parents_whatever_the_row_order() {
    let mut w = World::new();
    // Child listed first and with the lower pid.
    let procs = vec![p(300, 500, "worker.exe"), p(500, 1, "node.exe")];
    w.ctl.host_mut().created.insert(300, 2000);
    w.seed(&procs, &normal());
    let r = w.start(FN, &procs, &cfg());
    assert_eq!(r.confined, 2, "{r:?}");
    let ids: Vec<&String> = w
        .ctl
        .host()
        .calls
        .iter()
        .filter(|c| c.starts_with("identify"))
        .collect();
    assert_eq!(ids, ["identify 500", "identify 300"]);
    assert_eq!(w.tick(&procs, &cfg()), DevReport::default());
}

#[test]
fn children_of_a_parent_that_failed_this_sweep_wait_for_it() {
    let mut w = World::new();
    let procs = vec![p(500, 1, "node.exe"), p(501, 500, "worker.exe")];
    w.seed(&procs, &normal());
    w.ctl.host_mut().fail_identify.insert(500);
    let r = w.start(FN, &procs, &cfg());
    assert_eq!(r.confined, 0);
    assert!(
        r.skipped
            .iter()
            .any(|(p, why)| *p == 501 && why.contains("parent not confined")),
        "{r:?}"
    );
    assert_eq!(identify_calls_for(&w, 501), 0);
}

#[test]
fn reused_gone_pid_whose_reuser_exits_creates_no_orphans() {
    let mut w = World::new();
    let mut procs = vec![p(1, 0, "explorer.exe"), p(400, 1, "node.exe")];
    w.seed(&procs, &normal());
    w.start(FN, &procs, &cfg());
    // node exits.
    procs.pop();
    w.tick(&procs, &cfg());
    // Its pid is reused by notepad, which starts a worker, then exits.
    procs.push(p(400, 1, "notepad.exe"));
    w.tick(&procs, &cfg());
    procs.push(p(401, 400, "worker.exe"));
    w.ctl.host_mut().created.insert(401, 99_999);
    w.seed(&procs[2..], &normal());
    w.tick(&procs, &cfg());
    procs.retain(|pr| pr.pid != 400);
    for _ in 0..3 {
        assert_eq!(w.tick(&procs, &cfg()), DevReport::default());
    }
    assert_eq!(identify_calls_for(&w, 401), 0);
    assert_eq!(w.settings(&procs[1]), Some(normal()));
}

#[test]
fn critical_child_of_an_exited_confined_parent_is_excluded() {
    let mut w = World::new();
    let mut procs = tree();
    w.seed(&procs, &normal());
    w.start(FN, &procs, &cfg());
    let node = procs.remove(3);
    let node_key = w.key(&node).state_key();
    w.sys.vanish(&node_key);
    procs.push(p(103, 102, "explorer.exe"));
    procs.push(p(104, 102, "worker.exe"));
    procs.push(p(105, 102, "obs64.exe"));
    w.seed(&procs[4..], &demoted16());
    let r = w.tick(&procs, &cfg());
    assert_eq!(r.confined, 1, "{r:?}");
    assert_eq!(w.ctl.confined_pids(), vec![100, 101, 104]);
    assert_eq!(identify_calls_for(&w, 103), 0);
    assert_eq!(identify_calls_for(&w, 105), 0);
}

#[test]
fn game_started_after_the_last_tick_lifts_at_stop_and_is_never_touched() {
    let mut w = World::new();
    let mut procs = tree();
    w.seed(&procs, &normal());
    w.start(FN, &procs, &cfg());
    procs.push(p(401, 102, "FortniteClient-Win64-Shipping.exe"));
    procs.push(p(402, 401, "helper.exe"));
    let r = w.stop_with(FN, &procs, &cfg());
    assert!(r.lifted, "{r:?}");
    assert_eq!(r.confined, 0);
    assert_eq!(r.restored, 3);
    assert!(w
        .ctl
        .events()
        .contains(&DevEvent::LiftedProtectedDescendant { pid: 401 }));
    for pid in [401, 402] {
        assert!(
            !w.ctl
                .host()
                .calls
                .iter()
                .any(|c| c.ends_with(&pid.to_string())),
            "{:?}",
            w.ctl.host().calls
        );
    }
    assert!(w.journal().pending().is_empty());
    assert!(!w.ctl.is_lifted(), "reset by the stop");
}

#[test]
fn obs_launched_from_vs_code_is_never_confined() {
    let mut w = World::new();
    let mut procs = tree();
    procs.push(p(600, 101, "obs64.exe"));
    procs.push(p(601, 600, "obs-ffmpeg-mux.exe"));
    w.seed(&procs, &normal());
    let r = w.start(FN, &procs, &cfg());
    assert_eq!(r.confined, 3);
    assert_eq!(identify_calls_for(&w, 600), 0);
    assert_eq!(identify_calls_for(&w, 601), 0);
    assert_eq!(w.settings(&procs[5]), Some(normal()));
}

#[test]
fn name_matched_process_with_a_stale_parent_link_keeps_its_own_original() {
    // node.exe is selected by name, so the stale link does not skip it, but
    // a younger "parent" must not lend it a baseline.
    let mut w = World::new();
    let mut procs = tree();
    let code_original = ProcSettings {
        priority_class: 0x20,
        ..normal()
    };
    w.seed(&procs, &code_original);
    w.start(FN, &procs, &cfg());
    procs.push(p(103, 102, "node.exe"));
    w.ctl.host_mut().created.insert(103, 7);
    w.seed(&procs[5..], &demoted16());
    let r = w.tick(&procs, &cfg());
    assert_eq!(r.confined, 1, "{r:?}");
    let k = w.key(&procs[5]);
    assert_eq!(w.pending_for(&k)[0].1, Some(demoted16()));
}

// ---- fix round 3 ----

#[test]
fn children_of_a_confined_orphan_are_journalled_after_its_gone_parent_pid_is_reused() {
    let mut w = World::new();
    let mut procs = tree();
    let node_original = ProcSettings {
        priority_class: 0x20,
        ..normal()
    };
    w.seed(&procs, &normal());
    let node_key = w.key(&procs[3]);
    w.sys.set_proc(&node_key, &node_original);
    w.start(FN, &procs, &cfg());

    // node (102) spawns W (103) and exits; W is confined as an orphan.
    procs.remove(3);
    w.sys.vanish(&node_key.state_key());
    procs.push(p(103, 102, "worker.exe"));
    w.seed(&procs[4..], &demoted16());
    assert_eq!(w.tick(&procs, &cfg()).confined, 1);

    // 102 is reused by an unrelated live process: the gone entry is dropped.
    procs.push(p(102, 1, "notepad.exe"));
    w.ctl.host_mut().created.insert(102, 50_000);
    w.tick(&procs, &cfg());
    assert!(w.ctl.confined_pids().contains(&103));

    // W spawns a child (inherits) and a stale-link "child" appears.
    procs.push(p(104, 103, "uvicorn-worker.exe"));
    procs.push(p(105, 103, "older.exe"));
    w.ctl.host_mut().created.insert(105, 5);
    w.seed(&procs[6..], &demoted16());
    let r = w.tick(&procs, &cfg());
    assert_eq!(r.confined, 1, "{r:?}");
    assert_eq!(skipped_pids(&r), vec![105]);
    assert!(r.skipped[0].1.contains("stale parent link"), "{r:?}");
    let k = w.key(&procs[6]);
    assert_eq!(w.pending_for(&k)[0].1, Some(node_original.clone()));

    w.stop(FN);
    assert_eq!(w.settings(&procs[6]), Some(node_original.clone()));
    assert_eq!(w.settings(&procs[4]), Some(node_original));
    assert_eq!(w.settings(&procs[5]), None, "notepad never written");
    assert_eq!(identify_calls_for(&w, 102), 1, "only node, at start");
}
