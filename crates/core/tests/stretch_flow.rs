//! Stretch controller against `FakeSystem`, a scripted host and synthetic
//! config files in temp directories (never a real game file).

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use p0und_core::display::DisplayMode;
use p0und_core::engine::Engine;
use p0und_core::game::Game;
use p0und_core::gamecfg::{read_resolution, GameCfgError, FORTNITE_SECTION, VALORANT_SECTION};
use p0und_core::ini::ini_get;
use p0und_core::journal::{Journal, Scope};
use p0und_core::session::SessionManager;
use p0und_core::state::{FakeSystem, StateKey, SysError, SystemState};
use p0und_core::stretch::{
    preset_by_id, ArmReport, StretchController, StretchError, StretchHost, StretchKind,
    StretchStep, StretchWarning, MODE_TWEAK_ID, SCALING_TWEAK_ID,
};

const DEV: &str = r"\\.\DISPLAY1";
const NATIVE: DisplayMode = DisplayMode {
    w: 1920,
    h: 1080,
    hz: 200,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        static N: AtomicU32 = AtomicU32::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let p = std::env::temp_dir().join(format!(
            "p0und-stretch-it-{}-{}-{}",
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

fn mode_key() -> StateKey {
    StateKey::DisplayMode {
        device: DEV.to_string(),
    }
}

fn nv_key() -> StateKey {
    StateKey::NvScaling {
        device: DEV.to_string(),
    }
}

// ---- recording system: FakeSystem plus a write log and scripted failures ----

struct Rec {
    inner: FakeSystem,
    /// Successful changes in order: ("mode" | "nv", Some(value) | None for remove).
    log: Vec<(&'static str, Option<String>)>,
    /// Write/remove attempts so far.
    calls: usize,
    /// Zero-based attempt numbers that fail.
    fail_calls: HashSet<usize>,
}

impl Rec {
    fn new() -> Rec {
        Rec {
            inner: FakeSystem::new()
                .with(mode_key(), &NATIVE.to_text())
                .with(nv_key(), "1"),
            log: Vec::new(),
            calls: 0,
            fail_calls: HashSet::new(),
        }
    }
    fn failing(mut self, calls: &[usize]) -> Rec {
        self.fail_calls = calls.iter().copied().collect();
        self
    }
    fn kind(k: &StateKey) -> &'static str {
        match k {
            StateKey::DisplayMode { .. } => "mode",
            StateKey::NvScaling { .. } => "nv",
            _ => "other",
        }
    }
    fn attempt(&mut self) -> Result<(), SysError> {
        let n = self.calls;
        self.calls += 1;
        if self.fail_calls.contains(&n) {
            Err(SysError::Io(format!("scripted failure of call {n}")))
        } else {
            Ok(())
        }
    }
    fn kinds(&self) -> Vec<&'static str> {
        self.log.iter().map(|(k, _)| *k).collect()
    }
}

impl SystemState for Rec {
    fn read(&self, k: &StateKey) -> Result<Option<String>, SysError> {
        self.inner.read(k)
    }
    fn write(&mut self, k: &StateKey, v: &str) -> Result<(), SysError> {
        self.attempt()?;
        self.inner.write(k, v)?;
        self.log.push((Rec::kind(k), Some(v.to_string())));
        Ok(())
    }
    fn remove(&mut self, k: &StateKey) -> Result<(), SysError> {
        self.attempt()?;
        self.inner.remove(k)?;
        self.log.push((Rec::kind(k), None));
        Ok(())
    }
}

// ---- scripted host ----

struct FakeHost {
    device: Result<String, String>,
    native: DisplayMode,
    available: Vec<DisplayMode>,
    nv_supported: bool,
    /// Answers of successive `game_running` calls; empty means false.
    running: VecDeque<bool>,
    paths: HashMap<Game, PathBuf>,
}

impl FakeHost {
    fn new(paths: &[(Game, PathBuf)]) -> FakeHost {
        let mut available = vec![NATIVE];
        for p in p0und_core::stretch::PRESETS {
            available.push(DisplayMode {
                w: p.w,
                h: p.h,
                hz: 200,
            });
        }
        FakeHost {
            device: Ok(DEV.to_string()),
            native: NATIVE,
            available,
            nv_supported: true,
            running: VecDeque::new(),
            paths: paths.iter().cloned().collect(),
        }
    }
}

impl StretchHost for FakeHost {
    fn primary_device(&mut self) -> Result<String, String> {
        self.device.clone()
    }
    fn native_mode(&mut self, _device: &str) -> Result<DisplayMode, String> {
        Ok(self.native)
    }
    fn available_modes(&mut self, _device: &str) -> Result<Vec<DisplayMode>, String> {
        Ok(self.available.clone())
    }
    fn nv_scaling_supported(&mut self, _device: &str) -> bool {
        self.nv_supported
    }
    fn game_running(&mut self, _game: Game) -> bool {
        self.running.pop_front().unwrap_or(false)
    }
    fn config_path(&mut self, game: Game) -> Option<PathBuf> {
        self.paths.get(&game).cloned()
    }
}

// ---- world ----

const FORTNITE_INI: &str = "[/Script/FortniteGame.FortGameUserSettings]\r\nResolutionSizeX=1920\r\nResolutionSizeY=1080\r\nFullscreenMode=1\r\nSomeOtherKey=keep\r\n";
const VALORANT_INI: &str = "[/Script/ShooterGame.ShooterGameUserSettings]\r\nResolutionSizeX=1920\r\nResolutionSizeY=1080\r\nbShouldLetterbox=False\r\n";

struct World {
    dir: TempDir,
    fortnite: PathBuf,
    valorant: PathBuf,
}

impl World {
    fn new() -> World {
        let dir = TempDir::new();
        let fortnite = dir.path().join("fortnite").join("GameUserSettings.ini");
        let valorant = dir.path().join("valorant").join("RiotUserSettings.ini");
        for (p, text) in [(&fortnite, FORTNITE_INI), (&valorant, VALORANT_INI)] {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
        World {
            dir,
            fortnite,
            valorant,
        }
    }
    fn journal_dir(&self) -> PathBuf {
        let p = self.dir.path().join("journal");
        std::fs::create_dir_all(&p).unwrap();
        p
    }
    fn host(&self) -> FakeHost {
        FakeHost::new(&[
            (Game::Fortnite, self.fortnite.clone()),
            (Game::Valorant, self.valorant.clone()),
        ])
    }
}

fn bak(p: &Path) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(".p0und.bak");
    PathBuf::from(s)
}

fn preset(id: &str) -> p0und_core::stretch::StretchPreset {
    preset_by_id(id).unwrap()
}

fn applied(report: &ArmReport) -> (&Vec<StretchStep>, &Vec<StretchWarning>, &Vec<u64>) {
    match report {
        ArmReport::Applied {
            steps,
            warnings,
            journal_ids,
            ..
        } => (steps, warnings, journal_ids),
        other => panic!("expected Applied, got {other:?}"),
    }
}

// ---- tests ----

#[test]
fn arm_applies_mode_then_scaling_then_config_for_fortnite() {
    let w = World::new();
    let mut sys = Rec::new();
    let mut journal = Journal::open(&w.journal_dir()).unwrap();
    let mut host = w.host();
    let mut ctl = StretchController::new();
    let report = {
        let mut engine = Engine::new(&mut sys, &mut journal);
        ctl.arm(
            &mut engine,
            &mut host,
            Game::Fortnite,
            &preset("1440x1080"),
            StretchKind::Stretched,
        )
        .unwrap()
    };
    let (steps, warnings, ids) = applied(&report);
    assert!(warnings.is_empty());
    assert_eq!(ids.len(), 2);
    assert!(matches!(steps[0], StretchStep::SetMode(_)));
    assert!(matches!(steps[1], StretchStep::SetScaling(_)));
    assert!(matches!(
        steps[2],
        StretchStep::EditConfig(Game::Fortnite, ..)
    ));

    // Mode before scaling.
    assert_eq!(sys.kinds(), vec!["mode", "nv"]);
    assert_eq!(
        sys.read(&mode_key()).unwrap().as_deref(),
        Some("1440x1080@200")
    );
    // Stretched = NvScaling 2 (GPU full-screen).
    assert_eq!(sys.read(&nv_key()).unwrap().as_deref(), Some("2"));

    // Journalled as session entries of the game, originals recorded.
    let mut pending = journal.pending();
    pending.reverse(); // oldest first
    assert_eq!(pending.len(), 2);
    for e in &pending {
        assert_eq!(
            e.scope,
            Scope::Session {
                game: Game::Fortnite
            }
        );
    }
    assert_eq!(pending[0].tweak_id, MODE_TWEAK_ID);
    assert_eq!(pending[0].original.as_deref(), Some("1920x1080@200"));
    assert_eq!(pending[1].tweak_id, SCALING_TWEAK_ID);
    assert_eq!(pending[1].original.as_deref(), Some("1"));

    // Config edited, backup made, other keys untouched.
    let text = std::fs::read_to_string(&w.fortnite).unwrap();
    assert_eq!(read_resolution(&text, Game::Fortnite), Some((1440, 1080)));
    assert_eq!(
        ini_get(&text, FORTNITE_SECTION, "FullscreenMode").as_deref(),
        Some("0")
    );
    assert_eq!(
        ini_get(&text, FORTNITE_SECTION, "SomeOtherKey").as_deref(),
        Some("keep")
    );
    assert_eq!(
        std::fs::read_to_string(bak(&w.fortnite)).unwrap(),
        FORTNITE_INI
    );

    let engine = Engine::new(&mut sys, &mut journal);
    assert!(ctl.is_armed(&engine, Game::Fortnite));
    assert!(!ctl.is_armed(&engine, Game::Valorant));
    assert!(ctl.armed_since(&engine, Game::Fortnite).is_some());
    assert_eq!(ctl.armed_since(&engine, Game::Valorant), None);
}

#[test]
fn valorant_black_bars_uses_aspect_scaling_and_letterbox() {
    let w = World::new();
    let mut sys = Rec::new();
    let mut journal = Journal::open(&w.journal_dir()).unwrap();
    let mut host = w.host();
    let mut ctl = StretchController::new();
    let mut engine = Engine::new(&mut sys, &mut journal);
    ctl.arm(
        &mut engine,
        &mut host,
        Game::Valorant,
        &preset("1280x960"),
        StretchKind::BlackBars,
    )
    .unwrap();
    assert_eq!(engine.sys().read(&nv_key()).unwrap().as_deref(), Some("5"));
    assert_eq!(
        engine.sys().read(&mode_key()).unwrap().as_deref(),
        Some("1280x960@200")
    );
    let text = std::fs::read_to_string(&w.valorant).unwrap();
    assert_eq!(read_resolution(&text, Game::Valorant), Some((1280, 960)));
    assert_eq!(
        ini_get(&text, VALORANT_SECTION, "bShouldLetterbox").as_deref(),
        Some("True")
    );
    assert_eq!(
        ini_get(&text, VALORANT_SECTION, "FullscreenMode").as_deref(),
        Some("1")
    );
}

#[test]
fn stop_reverts_scaling_before_mode_and_keeps_the_config() {
    let w = World::new();
    let mut sys = Rec::new();
    let mut journal = Journal::open(&w.journal_dir()).unwrap();
    let mut host = w.host();
    let mut ctl = StretchController::new();
    let mut engine = Engine::new(&mut sys, &mut journal);
    ctl.arm(
        &mut engine,
        &mut host,
        Game::Fortnite,
        &preset("1440x1080"),
        StretchKind::Stretched,
    )
    .unwrap();
    let report = ctl.on_game_stopped(&mut engine, Game::Fortnite);

    assert!(report.is_clean(), "{report:?}");
    assert_eq!(report.reverted, 2);
    assert_eq!(
        report.plan,
        vec![StretchStep::RestoreScaling, StretchStep::RestoreMode]
    );
    assert!(!ctl.is_armed(&engine, Game::Fortnite));
    assert!(engine.journal().pending().is_empty());
    assert_eq!(
        engine.sys().read(&mode_key()).unwrap().as_deref(),
        Some("1920x1080@200")
    );
    assert_eq!(engine.sys().read(&nv_key()).unwrap().as_deref(), Some("1"));
    // Apply: mode, nv. Revert: nv first, then mode.
    assert_eq!(sys.kinds(), vec!["mode", "nv", "nv", "mode"]);

    // The config edit persists (the .p0und.bak is the undo).
    let text = std::fs::read_to_string(&w.fortnite).unwrap();
    assert_eq!(read_resolution(&text, Game::Fortnite), Some((1440, 1080)));
    assert!(bak(&w.fortnite).exists());
}

#[test]
fn stop_for_another_game_leaves_the_armed_game_alone() {
    let w = World::new();
    let mut sys = Rec::new();
    let mut journal = Journal::open(&w.journal_dir()).unwrap();
    let mut host = w.host();
    let mut ctl = StretchController::new();
    let mut engine = Engine::new(&mut sys, &mut journal);
    ctl.arm(
        &mut engine,
        &mut host,
        Game::Fortnite,
        &preset("1440x1080"),
        StretchKind::Stretched,
    )
    .unwrap();
    let report = ctl.on_game_stopped(&mut engine, Game::Valorant);
    assert_eq!(report.reverted, 0);
    assert!(report.failed.is_empty());
    assert!(report.plan.is_empty());
    assert!(ctl.is_armed(&engine, Game::Fortnite));
    assert_eq!(engine.journal().pending().len(), 2);
    assert_eq!(
        engine.sys().read(&mode_key()).unwrap().as_deref(),
        Some("1440x1080@200")
    );
}

#[test]
fn recover_after_a_crash_restores_native() {
    let w = World::new();
    let jdir = w.journal_dir();
    let mut sys = Rec::new();
    {
        let mut journal = Journal::open(&jdir).unwrap();
        let mut host = w.host();
        let mut ctl = StretchController::new();
        let mut engine = Engine::new(&mut sys, &mut journal);
        ctl.arm(
            &mut engine,
            &mut host,
            Game::Fortnite,
            &preset("1440x1080"),
            StretchKind::Stretched,
        )
        .unwrap();
        // The process is killed here: controller and journal handle vanish.
    }
    assert_eq!(
        sys.read(&mode_key()).unwrap().as_deref(),
        Some("1440x1080@200")
    );

    // Agent restart: a fresh session manager over the same journal.
    let mut sm = SessionManager::new(sys, Journal::open(&jdir).unwrap(), vec![]);
    let report = sm.recover();
    assert_eq!(report.reverted, 2);
    assert!(report.failed.is_empty());
    assert_eq!(
        sm.sys().read(&mode_key()).unwrap().as_deref(),
        Some("1920x1080@200")
    );
    assert_eq!(sm.sys().read(&nv_key()).unwrap().as_deref(), Some("1"));
    assert!(sm.journal().pending().is_empty());
}

#[test]
fn kill_right_after_set_mode_leaves_an_entry_that_recover_reverts() {
    let w = World::new();
    let jdir = w.journal_dir();
    let mut sys = Rec::new();
    {
        let mut journal = Journal::open(&jdir).unwrap();
        let mut engine = Engine::new(&mut sys, &mut journal);
        // Exactly what the controller's first step does, then death.
        engine
            .apply_value(
                MODE_TWEAK_ID,
                Scope::Session {
                    game: Game::Fortnite,
                },
                &mode_key(),
                "1440x1080@200",
                None,
            )
            .unwrap();
    }
    assert_eq!(
        sys.read(&mode_key()).unwrap().as_deref(),
        Some("1440x1080@200")
    );
    let mut sm = SessionManager::new(sys, Journal::open(&jdir).unwrap(), vec![]);
    assert_eq!(sm.journal().pending().len(), 1);
    let report = sm.recover();
    assert_eq!(report.reverted, 1);
    assert_eq!(
        sm.sys().read(&mode_key()).unwrap().as_deref(),
        Some("1920x1080@200")
    );
}

#[test]
fn a_failed_scaling_write_reverts_the_mode_and_writes_no_config() {
    let w = World::new();
    // Call 0 = mode write, call 1 = scaling write (fails), then the rollback.
    let mut sys = Rec::new().failing(&[1]);
    let mut journal = Journal::open(&w.journal_dir()).unwrap();
    let mut host = w.host();
    let mut ctl = StretchController::new();
    let mut engine = Engine::new(&mut sys, &mut journal);
    let err = ctl
        .arm(
            &mut engine,
            &mut host,
            Game::Fortnite,
            &preset("1440x1080"),
            StretchKind::Stretched,
        )
        .unwrap_err();
    assert!(matches!(err, StretchError::Apply(_)), "{err:?}");
    assert!(!ctl.is_armed(&engine, Game::Fortnite));
    assert!(engine.journal().pending().is_empty());
    assert_eq!(
        engine.sys().read(&mode_key()).unwrap().as_deref(),
        Some("1920x1080@200")
    );
    assert_eq!(engine.sys().read(&nv_key()).unwrap().as_deref(), Some("1"));
    // The game's files were never touched.
    assert_eq!(std::fs::read_to_string(&w.fortnite).unwrap(), FORTNITE_INI);
    assert!(!bak(&w.fortnite).exists());
}

#[test]
fn a_failed_mode_write_leaves_nothing_applied() {
    let w = World::new();
    let mut sys = Rec::new().failing(&[0]);
    let mut journal = Journal::open(&w.journal_dir()).unwrap();
    let mut host = w.host();
    let mut ctl = StretchController::new();
    let mut engine = Engine::new(&mut sys, &mut journal);
    let err = ctl
        .arm(
            &mut engine,
            &mut host,
            Game::Valorant,
            &preset("1024x768"),
            StretchKind::Stretched,
        )
        .unwrap_err();
    assert!(matches!(err, StretchError::Apply(_)), "{err:?}");
    assert!(engine.journal().pending().is_empty());
    assert_eq!(
        engine.sys().read(&mode_key()).unwrap().as_deref(),
        Some("1920x1080@200")
    );
    assert_eq!(std::fs::read_to_string(&w.valorant).unwrap(), VALORANT_INI);
}

#[test]
fn arm_is_refused_before_any_change_when_the_game_is_already_running() {
    let w = World::new();
    let mut sys = Rec::new();
    let mut journal = Journal::open(&w.journal_dir()).unwrap();
    let mut host = w.host();
    host.running = VecDeque::from([true]);
    let mut ctl = StretchController::new();
    let mut engine = Engine::new(&mut sys, &mut journal);
    let err = ctl
        .arm(
            &mut engine,
            &mut host,
            Game::Fortnite,
            &preset("1440x1080"),
            StretchKind::Stretched,
        )
        .unwrap_err();
    assert_eq!(err, StretchError::GameRunning(Game::Fortnite));
    assert!(engine.journal().pending().is_empty());
    assert_eq!(sys.calls, 0);
    assert_eq!(std::fs::read_to_string(&w.fortnite).unwrap(), FORTNITE_INI);
}

#[test]
fn a_game_that_starts_during_arm_reverts_the_display_changes() {
    let w = World::new();
    let mut sys = Rec::new();
    let mut journal = Journal::open(&w.journal_dir()).unwrap();
    let mut host = w.host();
    // Closed at the pre-check, running by the time the config is written.
    host.running = VecDeque::from([false, true]);
    let mut ctl = StretchController::new();
    let mut engine = Engine::new(&mut sys, &mut journal);
    let err = ctl
        .arm(
            &mut engine,
            &mut host,
            Game::Fortnite,
            &preset("1440x1080"),
            StretchKind::Stretched,
        )
        .unwrap_err();
    assert_eq!(err, StretchError::GameRunning(Game::Fortnite));
    assert!(!ctl.is_armed(&engine, Game::Fortnite));
    assert!(engine.journal().pending().is_empty());
    assert_eq!(
        engine.sys().read(&mode_key()).unwrap().as_deref(),
        Some("1920x1080@200")
    );
    assert_eq!(engine.sys().read(&nv_key()).unwrap().as_deref(), Some("1"));
    // Mode and scaling were applied, then reverted scaling-first.
    assert_eq!(sys.kinds(), vec!["mode", "nv", "nv", "mode"]);
    assert_eq!(std::fs::read_to_string(&w.fortnite).unwrap(), FORTNITE_INI);
    assert!(!bak(&w.fortnite).exists());
}

#[test]
fn a_read_only_config_reverts_the_display_changes() {
    let w = World::new();
    let mut perms = std::fs::metadata(&w.fortnite).unwrap().permissions();
    perms.set_readonly(true);
    std::fs::set_permissions(&w.fortnite, perms).unwrap();

    let mut sys = Rec::new();
    let mut journal = Journal::open(&w.journal_dir()).unwrap();
    let mut host = w.host();
    let mut ctl = StretchController::new();
    let mut engine = Engine::new(&mut sys, &mut journal);
    let err = ctl
        .arm(
            &mut engine,
            &mut host,
            Game::Fortnite,
            &preset("1440x1080"),
            StretchKind::Stretched,
        )
        .unwrap_err();
    assert!(
        matches!(err, StretchError::Config(GameCfgError::ReadOnly(_))),
        "{err:?}"
    );
    assert!(engine.journal().pending().is_empty());
    assert_eq!(
        engine.sys().read(&mode_key()).unwrap().as_deref(),
        Some("1920x1080@200")
    );
    // Let the temp dir clean up.
    let mut perms = std::fs::metadata(&w.fortnite).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perms.set_readonly(false);
    std::fs::set_permissions(&w.fortnite, perms).unwrap();
}

#[test]
fn a_failed_rollback_is_reported_and_left_for_recovery() {
    let w = World::new();
    let jdir = w.journal_dir();
    // 0 = mode write, 1 = scaling write (fails), 2 = scaling revert,
    // 3 = mode revert (fails too), 4+ = recovery.
    let mut sys = Rec::new().failing(&[1, 3]);
    let err;
    {
        let mut journal = Journal::open(&jdir).unwrap();
        let mut host = w.host();
        let mut ctl = StretchController::new();
        let mut engine = Engine::new(&mut sys, &mut journal);
        err = ctl
            .arm(
                &mut engine,
                &mut host,
                Game::Fortnite,
                &preset("1440x1080"),
                StretchKind::Stretched,
            )
            .unwrap_err();
        assert!(!ctl.is_armed(&engine, Game::Fortnite));
        assert_eq!(engine.journal().pending().len(), 1);
    }
    match &err {
        StretchError::RevertFailed { cause, failed } => {
            assert!(matches!(**cause, StretchError::Apply(_)), "{cause:?}");
            assert_eq!(failed.len(), 1);
        }
        other => panic!("{other:?}"),
    }
    // Still on the stretched mode; the journal entry is what fixes it.
    assert_eq!(
        sys.read(&mode_key()).unwrap().as_deref(),
        Some("1440x1080@200")
    );
    let mut sm = SessionManager::new(sys, Journal::open(&jdir).unwrap(), vec![]);
    let report = sm.recover();
    assert_eq!(report.reverted, 1);
    assert_eq!(
        sm.sys().read(&mode_key()).unwrap().as_deref(),
        Some("1920x1080@200")
    );
}

#[test]
fn stop_keeps_going_when_one_revert_fails() {
    let w = World::new();
    let mut sys = Rec::new().failing(&[2]); // the scaling revert fails
    let mut journal = Journal::open(&w.journal_dir()).unwrap();
    let mut host = w.host();
    let mut ctl = StretchController::new();
    let mut engine = Engine::new(&mut sys, &mut journal);
    ctl.arm(
        &mut engine,
        &mut host,
        Game::Fortnite,
        &preset("1440x1080"),
        StretchKind::Stretched,
    )
    .unwrap();
    let report = ctl.on_game_stopped(&mut engine, Game::Fortnite);
    assert!(!report.is_clean());
    assert_eq!(report.failed.len(), 1);
    // The mode was still restored.
    assert_eq!(report.reverted, 1);
    assert_eq!(
        engine.sys().read(&mode_key()).unwrap().as_deref(),
        Some("1920x1080@200")
    );
    // The scaling entry stays pending, and a retry finishes the job.
    assert_eq!(engine.journal().pending().len(), 1);
    let retry = ctl.on_game_stopped(&mut engine, Game::Fortnite);
    assert!(retry.is_clean());
    assert_eq!(retry.reverted, 1);
    assert!(engine.journal().pending().is_empty());
    assert_eq!(engine.sys().read(&nv_key()).unwrap().as_deref(), Some("1"));
}

#[test]
fn without_driver_scaling_the_mode_is_still_applied_with_a_warning() {
    let w = World::new();
    let mut sys = Rec::new();
    let mut journal = Journal::open(&w.journal_dir()).unwrap();
    let mut host = w.host();
    host.nv_supported = false;
    let mut ctl = StretchController::new();
    let mut engine = Engine::new(&mut sys, &mut journal);
    let report = ctl
        .arm(
            &mut engine,
            &mut host,
            Game::Valorant,
            &preset("1440x1080"),
            StretchKind::Stretched,
        )
        .unwrap();
    let (steps, warnings, ids) = applied(&report);
    assert_eq!(
        warnings,
        &vec![StretchWarning::DriverScalingUnavailable {
            device: DEV.to_string()
        }]
    );
    assert_eq!(ids.len(), 1);
    assert!(!steps
        .iter()
        .any(|s| matches!(s, StretchStep::SetScaling(_))));
    assert!(matches!(steps[0], StretchStep::SetMode(_)));
    assert!(matches!(steps[1], StretchStep::EditConfig(..)));
    assert_eq!(
        engine.sys().read(&mode_key()).unwrap().as_deref(),
        Some("1440x1080@200")
    );
    // NvScaling untouched.
    assert_eq!(engine.sys().read(&nv_key()).unwrap().as_deref(), Some("1"));
    let text = std::fs::read_to_string(&w.valorant).unwrap();
    assert_eq!(read_resolution(&text, Game::Valorant), Some((1440, 1080)));

    let stop = ctl.on_game_stopped(&mut engine, Game::Valorant);
    assert_eq!(stop.reverted, 1);
    assert_eq!(stop.plan, vec![StretchStep::RestoreMode]);
    assert_eq!(
        engine.sys().read(&mode_key()).unwrap().as_deref(),
        Some("1920x1080@200")
    );
}

#[test]
fn a_missing_mode_asks_for_a_custom_resolution_and_applies_nothing() {
    let w = World::new();
    let mut sys = Rec::new();
    let mut journal = Journal::open(&w.journal_dir()).unwrap();
    let mut host = w.host();
    host.available.retain(|m| !(m.w == 1750 && m.h == 1080));
    let mut ctl = StretchController::new();
    let mut engine = Engine::new(&mut sys, &mut journal);
    let report = ctl
        .arm(
            &mut engine,
            &mut host,
            Game::Fortnite,
            &preset("1750x1080"),
            StretchKind::Stretched,
        )
        .unwrap();
    assert_eq!(
        report,
        ArmReport::NeedsCustomResolution { w: 1750, h: 1080 }
    );
    assert!(!ctl.is_armed(&engine, Game::Fortnite));
    assert!(engine.journal().pending().is_empty());
    assert_eq!(sys.calls, 0);
    assert_eq!(std::fs::read_to_string(&w.fortnite).unwrap(), FORTNITE_INI);
    assert!(!bak(&w.fortnite).exists());
}

#[test]
fn the_1750_mode_is_applied_when_it_is_listed() {
    let w = World::new();
    let mut sys = Rec::new();
    let mut journal = Journal::open(&w.journal_dir()).unwrap();
    let mut host = w.host();
    let mut ctl = StretchController::new();
    let mut engine = Engine::new(&mut sys, &mut journal);
    let report = ctl
        .arm(
            &mut engine,
            &mut host,
            Game::Fortnite,
            &preset("1750x1080"),
            StretchKind::Stretched,
        )
        .unwrap();
    assert!(matches!(report, ArmReport::Applied { .. }));
    assert_eq!(
        engine.sys().read(&mode_key()).unwrap().as_deref(),
        Some("1750x1080@200")
    );
}

#[test]
fn native_equal_to_the_preset_does_nothing_at_all() {
    let w = World::new();
    let mut sys = Rec::new();
    let mut journal = Journal::open(&w.journal_dir()).unwrap();
    let mut host = w.host();
    host.native = DisplayMode {
        w: 1440,
        h: 1080,
        hz: 200,
    };
    let mut ctl = StretchController::new();
    let mut engine = Engine::new(&mut sys, &mut journal);
    let report = ctl
        .arm(
            &mut engine,
            &mut host,
            Game::Fortnite,
            &preset("1440x1080"),
            StretchKind::Stretched,
        )
        .unwrap();
    assert_eq!(report, ArmReport::NothingToDo);
    assert!(!ctl.is_armed(&engine, Game::Fortnite));
    assert!(engine.journal().pending().is_empty());
    assert_eq!(sys.calls, 0);
    assert_eq!(std::fs::read_to_string(&w.fortnite).unwrap(), FORTNITE_INI);
}

#[test]
fn a_second_arm_for_another_game_is_refused() {
    let w = World::new();
    let mut sys = Rec::new();
    let mut journal = Journal::open(&w.journal_dir()).unwrap();
    let mut host = w.host();
    let mut ctl = StretchController::new();
    let mut engine = Engine::new(&mut sys, &mut journal);
    ctl.arm(
        &mut engine,
        &mut host,
        Game::Fortnite,
        &preset("1440x1080"),
        StretchKind::Stretched,
    )
    .unwrap();
    let err = ctl
        .arm(
            &mut engine,
            &mut host,
            Game::Valorant,
            &preset("1280x960"),
            StretchKind::Stretched,
        )
        .unwrap_err();
    assert_eq!(err, StretchError::AlreadyArmed(Game::Fortnite));
    // A different preset for the same game is also a second stretched mode.
    let err = ctl
        .arm(
            &mut engine,
            &mut host,
            Game::Fortnite,
            &preset("1280x960"),
            StretchKind::Stretched,
        )
        .unwrap_err();
    assert_eq!(err, StretchError::AlreadyArmed(Game::Fortnite));
    // Nothing of the refused arms was applied.
    assert_eq!(engine.journal().pending().len(), 2);
    assert_eq!(
        engine.sys().read(&mode_key()).unwrap().as_deref(),
        Some("1440x1080@200")
    );
    assert_eq!(std::fs::read_to_string(&w.valorant).unwrap(), VALORANT_INI);
}

#[test]
fn re_arming_the_same_game_and_preset_is_a_no_op() {
    let w = World::new();
    let mut sys = Rec::new();
    let mut journal = Journal::open(&w.journal_dir()).unwrap();
    let mut host = w.host();
    let mut ctl = StretchController::new();
    let mut engine = Engine::new(&mut sys, &mut journal);
    let first = ctl
        .arm(
            &mut engine,
            &mut host,
            Game::Fortnite,
            &preset("1440x1080"),
            StretchKind::Stretched,
        )
        .unwrap();
    let since = ctl.armed_since(&engine, Game::Fortnite);
    let second = ctl
        .arm(
            &mut engine,
            &mut host,
            Game::Fortnite,
            &preset("1440x1080"),
            StretchKind::Stretched,
        )
        .unwrap();
    assert_eq!(first, second);
    assert_eq!(ctl.armed_since(&engine, Game::Fortnite), since);
    assert_eq!(engine.journal().pending().len(), 2);
    assert_eq!(sys.kinds(), vec!["mode", "nv"]);
}

#[test]
fn disarm_restores_and_allows_a_new_arm() {
    let w = World::new();
    let mut sys = Rec::new();
    let mut journal = Journal::open(&w.journal_dir()).unwrap();
    let mut host = w.host();
    let mut ctl = StretchController::new();
    let mut engine = Engine::new(&mut sys, &mut journal);
    ctl.arm(
        &mut engine,
        &mut host,
        Game::Fortnite,
        &preset("1440x1080"),
        StretchKind::Stretched,
    )
    .unwrap();
    let report = ctl.disarm(&mut engine, Game::Fortnite);
    assert!(report.is_clean());
    assert_eq!(report.reverted, 2);
    assert!(!ctl.is_armed(&engine, Game::Fortnite));
    assert_eq!(
        engine.sys().read(&mode_key()).unwrap().as_deref(),
        Some("1920x1080@200")
    );
    // Another game may now arm.
    ctl.arm(
        &mut engine,
        &mut host,
        Game::Valorant,
        &preset("1280x960"),
        StretchKind::BlackBars,
    )
    .unwrap();
    assert!(ctl.is_armed(&engine, Game::Valorant));
}

#[test]
fn a_restart_of_the_game_arms_and_restores_cleanly_each_time() {
    let w = World::new();
    let mut sys = Rec::new();
    let mut journal = Journal::open(&w.journal_dir()).unwrap();
    let mut host = w.host();
    let mut ctl = StretchController::new();
    let mut engine = Engine::new(&mut sys, &mut journal);
    for _ in 0..3 {
        ctl.arm(
            &mut engine,
            &mut host,
            Game::Fortnite,
            &preset("1440x1080"),
            StretchKind::Stretched,
        )
        .unwrap();
        assert!(ctl.on_game_stopped(&mut engine, Game::Fortnite).is_clean());
        assert!(engine.journal().pending().is_empty());
        assert_eq!(
            engine.sys().read(&mode_key()).unwrap().as_deref(),
            Some("1920x1080@200")
        );
    }
    // A stop with nothing armed is harmless.
    let report = ctl.on_game_stopped(&mut engine, Game::Fortnite);
    assert_eq!(report.reverted, 0);
}

#[test]
fn missing_config_path_or_file_applies_nothing() {
    let w = World::new();
    let mut sys = Rec::new();
    let mut journal = Journal::open(&w.journal_dir()).unwrap();
    let mut ctl = StretchController::new();
    let mut engine = Engine::new(&mut sys, &mut journal);

    let mut host = FakeHost::new(&[]);
    let err = ctl
        .arm(
            &mut engine,
            &mut host,
            Game::Fortnite,
            &preset("1440x1080"),
            StretchKind::Stretched,
        )
        .unwrap_err();
    assert_eq!(err, StretchError::NoConfigPath(Game::Fortnite));

    let mut host = FakeHost::new(&[(Game::Fortnite, w.dir.path().join("nope.ini"))]);
    let err = ctl
        .arm(
            &mut engine,
            &mut host,
            Game::Fortnite,
            &preset("1440x1080"),
            StretchKind::Stretched,
        )
        .unwrap_err();
    assert!(
        matches!(err, StretchError::Config(GameCfgError::Io(_))),
        "{err:?}"
    );
    assert!(engine.journal().pending().is_empty());
    assert_eq!(sys.calls, 0);
}

#[test]
fn a_host_that_cannot_name_the_primary_display_applies_nothing() {
    let w = World::new();
    let mut sys = Rec::new();
    let mut journal = Journal::open(&w.journal_dir()).unwrap();
    let mut host = w.host();
    host.device = Err("no primary display".to_string());
    let mut ctl = StretchController::new();
    let mut engine = Engine::new(&mut sys, &mut journal);
    let err = ctl
        .arm(
            &mut engine,
            &mut host,
            Game::Fortnite,
            &preset("1440x1080"),
            StretchKind::Stretched,
        )
        .unwrap_err();
    assert_eq!(err, StretchError::Host("no primary display".to_string()));
    assert_eq!(sys.calls, 0);
}

// ---- reconciliation with the journal ----

#[test]
fn an_orphan_sweep_of_another_game_stop_is_noticed_and_arming_works_again() {
    let w = World::new();
    let mut sm = SessionManager::new(Rec::new(), Journal::open(&w.journal_dir()).unwrap(), vec![]);
    let mut host = w.host();
    let mut ctl = StretchController::new();
    // Valorant is running; the user arms Fortnite from its launcher.
    sm.on_started(Game::Valorant).unwrap();
    ctl.arm(
        &mut sm.engine(),
        &mut host,
        Game::Fortnite,
        &preset("1440x1080"),
        StretchKind::Stretched,
    )
    .unwrap();
    assert!(ctl.is_armed(&sm.engine(), Game::Fortnite));

    // Valorant exits: the session manager sweeps every Session entry whose
    // game is not active, which includes the Fortnite stretch entries.
    let swept = sm.on_stopped(Game::Valorant);
    assert_eq!(swept.reverted, 2);
    assert_eq!(
        sm.sys().read(&mode_key()).unwrap().as_deref(),
        Some("1920x1080@200")
    );

    // The controller notices from the journal.
    assert!(!ctl.is_armed(&sm.engine(), Game::Fortnite));
    assert_eq!(ctl.armed_since(&sm.engine(), Game::Fortnite), None);

    // Re-arming applies again instead of returning the stale report.
    let report = ctl
        .arm(
            &mut sm.engine(),
            &mut host,
            Game::Fortnite,
            &preset("1440x1080"),
            StretchKind::Stretched,
        )
        .unwrap();
    let (_, _, ids) = applied(&report);
    assert_eq!(ids.len(), 2);
    assert_eq!(
        sm.sys().read(&mode_key()).unwrap().as_deref(),
        Some("1440x1080@200")
    );
    assert_eq!(sm.sys().read(&nv_key()).unwrap().as_deref(), Some("2"));
    assert_eq!(sm.journal().pending().len(), 2);
    assert!(ctl.is_armed(&sm.engine(), Game::Fortnite));
}

#[test]
fn after_an_orphan_sweep_another_game_can_arm() {
    let w = World::new();
    let mut sm = SessionManager::new(Rec::new(), Journal::open(&w.journal_dir()).unwrap(), vec![]);
    let mut host = w.host();
    let mut ctl = StretchController::new();
    sm.on_started(Game::Valorant).unwrap();
    ctl.arm(
        &mut sm.engine(),
        &mut host,
        Game::Fortnite,
        &preset("1440x1080"),
        StretchKind::Stretched,
    )
    .unwrap();
    sm.on_stopped(Game::Valorant);
    let report = ctl
        .arm(
            &mut sm.engine(),
            &mut host,
            Game::Valorant,
            &preset("1280x960"),
            StretchKind::BlackBars,
        )
        .unwrap();
    assert!(matches!(report, ArmReport::Applied { .. }));
    assert!(ctl.is_armed(&sm.engine(), Game::Valorant));
    assert!(!ctl.is_armed(&sm.engine(), Game::Fortnite));
    assert_eq!(
        sm.sys().read(&mode_key()).unwrap().as_deref(),
        Some("1280x960@200")
    );
}

#[test]
fn revert_everything_then_arming_another_game_works() {
    let w = World::new();
    let mut sm = SessionManager::new(Rec::new(), Journal::open(&w.journal_dir()).unwrap(), vec![]);
    let mut host = w.host();
    let mut ctl = StretchController::new();
    ctl.arm(
        &mut sm.engine(),
        &mut host,
        Game::Fortnite,
        &preset("1440x1080"),
        StretchKind::Stretched,
    )
    .unwrap();
    let all = sm.revert_everything();
    assert_eq!(all.reverted, 2);
    assert!(!ctl.is_armed(&sm.engine(), Game::Fortnite));
    let report = ctl
        .arm(
            &mut sm.engine(),
            &mut host,
            Game::Valorant,
            &preset("1024x768"),
            StretchKind::Stretched,
        )
        .unwrap();
    assert!(matches!(report, ArmReport::Applied { .. }));
    assert_eq!(
        sm.sys().read(&mode_key()).unwrap().as_deref(),
        Some("1024x768@200")
    );
    assert_eq!(sm.journal().pending().len(), 2);
}

#[test]
fn a_partly_swept_arm_is_finished_then_re_armed() {
    let w = World::new();
    let mut sys = Rec::new();
    let mut journal = Journal::open(&w.journal_dir()).unwrap();
    let mut host = w.host();
    let mut ctl = StretchController::new();
    let mut engine = Engine::new(&mut sys, &mut journal);
    let report = ctl
        .arm(
            &mut engine,
            &mut host,
            Game::Fortnite,
            &preset("1440x1080"),
            StretchKind::Stretched,
        )
        .unwrap();
    let (_, _, ids) = applied(&report);
    // Something reverted only the scaling entry (the newest).
    engine.revert_entry(ids[1]).unwrap();
    assert_eq!(engine.journal().pending().len(), 1);
    assert!(ctl.is_armed(&engine, Game::Fortnite));

    // Arming (even for another game) finishes the revert of the rest first.
    let report = ctl
        .arm(
            &mut engine,
            &mut host,
            Game::Valorant,
            &preset("1280x960"),
            StretchKind::Stretched,
        )
        .unwrap();
    assert!(matches!(report, ArmReport::Applied { .. }));
    assert!(!ctl.is_armed(&engine, Game::Fortnite));
    assert!(ctl.is_armed(&engine, Game::Valorant));
    // The Fortnite mode entry is reverted; only the two of Valorant are pending.
    assert_eq!(engine.journal().pending().len(), 2);
    for e in engine.journal().pending() {
        assert_eq!(
            e.scope,
            Scope::Session {
                game: Game::Valorant
            }
        );
    }
    assert_eq!(
        engine.sys().read(&mode_key()).unwrap().as_deref(),
        Some("1280x960@200")
    );
    // arm mode, arm nv, manual nv revert, reconcile mode revert, then Valorant.
    assert_eq!(sys.kinds(), vec!["mode", "nv", "nv", "mode", "mode", "nv"]);
}

#[test]
fn a_partly_swept_arm_whose_revert_fails_stays_armed_and_refuses() {
    let w = World::new();
    // 0 mode, 1 nv, 2 manual nv revert, 3 reconcile mode revert (fails).
    let mut sys = Rec::new().failing(&[3]);
    let mut journal = Journal::open(&w.journal_dir()).unwrap();
    let mut host = w.host();
    let mut ctl = StretchController::new();
    let mut engine = Engine::new(&mut sys, &mut journal);
    let report = ctl
        .arm(
            &mut engine,
            &mut host,
            Game::Fortnite,
            &preset("1440x1080"),
            StretchKind::Stretched,
        )
        .unwrap();
    let (_, _, ids) = applied(&report);
    engine.revert_entry(ids[1]).unwrap();

    let err = ctl
        .arm(
            &mut engine,
            &mut host,
            Game::Fortnite,
            &preset("1440x1080"),
            StretchKind::Stretched,
        )
        .unwrap_err();
    match err {
        StretchError::RevertFailed { cause, failed } => {
            assert_eq!(*cause, StretchError::AlreadyArmed(Game::Fortnite));
            assert_eq!(failed.len(), 1);
        }
        other => panic!("{other:?}"),
    }
    // Nothing new was applied and the arm is still on record.
    assert!(ctl.is_armed(&engine, Game::Fortnite));
    assert_eq!(engine.journal().pending().len(), 1);
    // A later stop finishes the job.
    assert!(ctl.on_game_stopped(&mut engine, Game::Fortnite).is_clean());
    assert!(engine.journal().pending().is_empty());
    assert_eq!(
        engine.sys().read(&mode_key()).unwrap().as_deref(),
        Some("1920x1080@200")
    );
}

#[test]
fn the_config_edited_is_the_config_checked() {
    // The host is asked for the config path once per arm (the pre-check);
    // the write uses that same path.
    struct CountingHost {
        inner: FakeHost,
        path_queries: usize,
    }
    impl StretchHost for CountingHost {
        fn primary_device(&mut self) -> Result<String, String> {
            self.inner.primary_device()
        }
        fn native_mode(&mut self, d: &str) -> Result<DisplayMode, String> {
            self.inner.native_mode(d)
        }
        fn available_modes(&mut self, d: &str) -> Result<Vec<DisplayMode>, String> {
            self.inner.available_modes(d)
        }
        fn nv_scaling_supported(&mut self, d: &str) -> bool {
            self.inner.nv_scaling_supported(d)
        }
        fn game_running(&mut self, g: Game) -> bool {
            self.inner.game_running(g)
        }
        fn config_path(&mut self, g: Game) -> Option<PathBuf> {
            self.path_queries += 1;
            self.inner.config_path(g)
        }
    }
    let w = World::new();
    let mut sys = Rec::new();
    let mut journal = Journal::open(&w.journal_dir()).unwrap();
    let mut host = CountingHost {
        inner: w.host(),
        path_queries: 0,
    };
    let mut ctl = StretchController::new();
    let mut engine = Engine::new(&mut sys, &mut journal);
    ctl.arm(
        &mut engine,
        &mut host,
        Game::Fortnite,
        &preset("1440x1080"),
        StretchKind::Stretched,
    )
    .unwrap();
    assert_eq!(host.path_queries, 1);
    let text = std::fs::read_to_string(&w.fortnite).unwrap();
    assert_eq!(read_resolution(&text, Game::Fortnite), Some((1440, 1080)));
}

#[test]
fn an_added_game_is_stretched_without_any_config_file_and_put_back() {
    let added = Game::Custom(p0und_core::game::CustomId::new(4).unwrap());
    let w = World::new();
    let mut sys = Rec::new();
    let mut journal = Journal::open(&w.journal_dir()).unwrap();
    // The host knows no config file for it (it has none).
    let mut host = w.host();
    assert_eq!(host.config_path(added), None);
    let mut ctl = StretchController::new();
    let mut engine = Engine::new(&mut sys, &mut journal);
    let report = ctl
        .arm(
            &mut engine,
            &mut host,
            added,
            &preset("1440x1080"),
            StretchKind::Stretched,
        )
        .unwrap();
    let (steps, _warnings, ids) = applied(&report);
    assert_eq!(steps.len(), 2, "{steps:?}");
    assert!(matches!(steps[0], StretchStep::SetMode(_)));
    assert!(matches!(steps[1], StretchStep::SetScaling(_)));
    assert_eq!(ids.len(), 2);
    assert!(ctl.is_armed(&engine, added));
    assert_eq!(
        engine.sys().read(&mode_key()).unwrap().as_deref(),
        Some("1440x1080@200")
    );

    let back = ctl.on_game_stopped(&mut engine, added);
    assert!(back.is_clean(), "{back:?}");
    assert_eq!(back.reverted, 2);
    assert!(engine.journal().pending().is_empty());
    assert_eq!(
        engine.sys().read(&mode_key()).unwrap().as_deref(),
        Some("1920x1080@200")
    );
    // Neither built-in game's file was touched.
    assert!(!bak(&w.fortnite).exists());
    assert_eq!(sys.kinds(), vec!["mode", "nv", "nv", "mode"]);
}

#[test]
fn a_built_in_game_without_its_config_file_is_still_refused_up_front() {
    let w = World::new();
    let mut sys = Rec::new();
    let mut journal = Journal::open(&w.journal_dir()).unwrap();
    let mut host = FakeHost::new(&[]);
    let mut ctl = StretchController::new();
    let mut engine = Engine::new(&mut sys, &mut journal);
    let err = ctl
        .arm(
            &mut engine,
            &mut host,
            Game::Fortnite,
            &preset("1440x1080"),
            StretchKind::Stretched,
        )
        .unwrap_err();
    assert!(
        matches!(err, StretchError::NoConfigPath(Game::Fortnite)),
        "{err:?}"
    );
    assert!(engine.journal().pending().is_empty());
    assert!(sys.kinds().is_empty());
}
