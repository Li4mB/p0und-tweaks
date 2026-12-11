//! Vibrance controller against `FakeSystem` and a fake device. The device and
//! the system backend share one level (as NVAPI does on a real machine), so
//! the journalled write and the controller's own `set` are seen together.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};

use p0und_core::engine::Engine;
use p0und_core::game::Game;
use p0und_core::journal::{Journal, Scope};
use p0und_core::session::SessionManager;
use p0und_core::state::{FakeSystem, StateKey, SysError, SystemState};
use p0und_core::vibrance::{
    foreground_game, VibranceAction, VibranceController, VibranceDevice, VibranceSaved, TWEAK_ID,
};

const DISPLAY: &str = r"\\.\DISPLAY2";

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        static N: AtomicU32 = AtomicU32::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let p = std::env::temp_dir().join(format!(
            "p0und-vibrance-it-{}-{}-{}",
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

fn key() -> StateKey {
    StateKey::Vibrance {
        display: DISPLAY.to_string(),
    }
}

// ---- the shared "driver" ----

struct Driver {
    level: Cell<i32>,
    range: (i32, i32),
    default: i32,
    set_calls: Cell<usize>,
    fail_set: Cell<bool>,
    fail_get: Cell<bool>,
    /// Writes through the system backend (journal apply / revert) fail.
    fail_sys_write: Cell<bool>,
    /// The next write through the system backend fails (once).
    fail_next_sys_write: Cell<bool>,
    sys_writes: Cell<usize>,
}

impl Driver {
    fn new(level: i32, range: (i32, i32), default: i32) -> Rc<Driver> {
        Rc::new(Driver {
            level: Cell::new(level),
            range,
            default,
            set_calls: Cell::new(0),
            fail_set: Cell::new(false),
            fail_get: Cell::new(false),
            fail_sys_write: Cell::new(false),
            fail_next_sys_write: Cell::new(false),
            sys_writes: Cell::new(0),
        })
    }
}

struct FakeDevice(Rc<Driver>);

impl VibranceDevice for FakeDevice {
    fn get(&self) -> Result<i32, String> {
        if self.0.fail_get.get() {
            return Err("injected get failure".to_string());
        }
        Ok(self.0.level.get())
    }
    fn set(&mut self, level: i32) -> Result<(), String> {
        self.0.set_calls.set(self.0.set_calls.get() + 1);
        if self.0.fail_set.get() {
            return Err("injected set failure".to_string());
        }
        self.0.level.set(level);
        Ok(())
    }
    fn range(&self) -> (i32, i32) {
        self.0.range
    }
    fn default_level(&self) -> i32 {
        self.0.default
    }
}

/// `FakeSystem` whose Vibrance key is backed by the shared driver level.
struct VibSys {
    inner: FakeSystem,
    drv: Rc<Driver>,
}

impl SystemState for VibSys {
    fn read(&self, k: &StateKey) -> Result<Option<String>, SysError> {
        if *k == key() {
            return Ok(Some(self.drv.level.get().to_string()));
        }
        self.inner.read(k)
    }
    fn write(&mut self, k: &StateKey, v: &str) -> Result<(), SysError> {
        if *k == key() {
            if self.drv.fail_sys_write.get() || self.drv.fail_next_sys_write.replace(false) {
                return Err(SysError::Io("injected write failure".to_string()));
            }
            self.drv.sys_writes.set(self.drv.sys_writes.get() + 1);
            self.drv.level.set(v.parse().unwrap());
            return Ok(());
        }
        self.inner.write(k, v)
    }
    fn remove(&mut self, k: &StateKey) -> Result<(), SysError> {
        if *k == key() {
            self.drv.level.set(self.drv.default);
            return Ok(());
        }
        self.inner.remove(k)
    }
}

// ---- world ----

struct World {
    dir: TempDir,
    drv: Rc<Driver>,
    sys: VibSys,
    journal: Journal,
    ctl: VibranceController<FakeDevice>,
}

impl World {
    /// Desktop level 40 on a 0..=100 scale whose driver default is 50 (the
    /// user's desktop value differs from the default).
    fn new() -> World {
        World::with(Driver::new(40, (0, 100), 50))
    }

    fn with(drv: Rc<Driver>) -> World {
        let dir = TempDir::new();
        let journal = Journal::open(&dir.path().join("journal")).unwrap();
        let sys = VibSys {
            inner: FakeSystem::new(),
            drv: drv.clone(),
        };
        let ctl = VibranceController::new(FakeDevice(drv.clone()), DISPLAY.to_string());
        World {
            dir,
            drv,
            sys,
            journal,
            ctl,
        }
    }

    fn saved(mut self, game: Game, pct: u8) -> World {
        let mut s = self.ctl.saved_data().clone();
        s.set(game, Some(pct));
        self.ctl.load_saved(s);
        self
    }

    fn fg(&mut self, g: Option<Game>) -> p0und_core::vibrance::VibranceReport {
        let mut e = Engine::new(&mut self.sys, &mut self.journal);
        self.ctl.on_foreground(&mut e, g)
    }

    fn set_saved(&mut self, g: Game, pct: u8) -> p0und_core::vibrance::VibranceReport {
        let mut e = Engine::new(&mut self.sys, &mut self.journal);
        self.ctl.set_saved(&mut e, g, pct)
    }

    fn stopped(&mut self, g: Game) -> p0und_core::vibrance::VibranceReport {
        let mut e = Engine::new(&mut self.sys, &mut self.journal);
        self.ctl.on_game_stopped(&mut e, g)
    }

    fn level(&self) -> i32 {
        self.drv.level.get()
    }

    fn pending(&self) -> usize {
        self.journal.pending().len()
    }
}

const F: Game = Game::Fortnite;
const V: Game = Game::Valorant;

// ---- tests ----

#[test]
fn foreground_game_applies_its_saved_percent_and_journals_the_desktop_level() {
    let mut w = World::new().saved(F, 75);
    let r = w.fg(Some(F));
    assert!(r.errors.is_empty(), "{r:?}");
    assert_eq!(w.level(), 75);
    match r.action {
        VibranceAction::Applied {
            level,
            journal_id: Some(_),
        } => assert_eq!(level, 75),
        other => panic!("{other:?}"),
    }
    let pending = w.journal.pending();
    assert_eq!(pending.len(), 1);
    let e = pending[0];
    assert_eq!(e.tweak_id, TWEAK_ID);
    assert_eq!(e.scope, Scope::Session { game: F });
    assert_eq!(e.key, key().to_text());
    // The ORIGINAL is the live read-back of the desktop level, not the
    // driver default.
    assert_eq!(e.original.as_deref(), Some("40"));
    assert_eq!(e.applied, "75");
}

#[test]
fn alt_tab_restores_the_desktop_level_through_the_journal() {
    let mut w = World::new().saved(F, 75);
    w.fg(Some(F));
    assert_eq!(w.level(), 75);

    let r = w.fg(None);
    assert!(r.errors.is_empty(), "{r:?}");
    assert_eq!(r.action, VibranceAction::Restored { reverted: 1 });
    assert_eq!(w.level(), 40);
    assert_eq!(w.pending(), 0);

    // Back into the game: applied again, desktop still 40.
    w.fg(Some(F));
    assert_eq!(w.level(), 75);
    let pending = w.journal.pending();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].original.as_deref(), Some("40"));
}

#[test]
fn a_non_game_to_non_game_switch_does_nothing() {
    let mut w = World::new().saved(F, 75);
    let r = w.fg(None);
    assert_eq!(r.action, VibranceAction::Unchanged);
    assert!(r.errors.is_empty());
    assert_eq!(w.drv.set_calls.get(), 0);
    assert_eq!(w.drv.sys_writes.get(), 0);
    assert_eq!(w.level(), 40);
}

#[test]
fn preview_applies_at_once_without_saving_or_journalling() {
    let mut w = World::new();
    let r = w.ctl.preview(80);
    assert!(r.errors.is_empty(), "{r:?}");
    assert_eq!(r.action, VibranceAction::Previewed { level: 80 });
    assert_eq!(w.level(), 80);
    assert_eq!(w.pending(), 0);
    assert_eq!(
        w.drv.sys_writes.get(),
        0,
        "preview must not go through the engine"
    );
    assert_eq!(w.ctl.saved(F), None);
    assert_eq!(w.ctl.saved(V), None);
    assert!(w.ctl.is_previewing());
}

#[test]
fn end_preview_returns_to_the_level_before_the_first_preview() {
    let mut w = World::new();
    w.ctl.preview(80);
    w.ctl.preview(20);
    assert_eq!(w.level(), 20);
    let r = w.ctl.end_preview();
    assert!(r.errors.is_empty());
    assert_eq!(r.action, VibranceAction::PreviewEnded { level: 40 });
    assert_eq!(w.level(), 40);
    assert!(!w.ctl.is_previewing());
    // Nothing to end: no device call.
    let calls = w.drv.set_calls.get();
    assert_eq!(w.ctl.end_preview().action, VibranceAction::Unchanged);
    assert_eq!(w.drv.set_calls.get(), calls);
}

#[test]
fn a_foreground_change_ends_the_preview_first() {
    // Preview on the desktop, then a game comes up: the preview level must
    // not be taken for the desktop level.
    let mut w = World::new().saved(F, 75);
    w.ctl.preview(10);
    assert_eq!(w.level(), 10);
    let r = w.fg(Some(F));
    assert!(r.errors.is_empty(), "{r:?}");
    assert_eq!(w.level(), 75);
    assert_eq!(w.journal.pending()[0].original.as_deref(), Some("40"));
    assert!(!w.ctl.is_previewing());

    w.fg(None);
    assert_eq!(w.level(), 40);
    assert_eq!(w.pending(), 0);
}

#[test]
fn a_preview_over_a_game_level_ends_at_the_game_level() {
    let mut w = World::new().saved(F, 75);
    w.fg(Some(F));
    w.ctl.preview(90);
    assert_eq!(w.level(), 90);
    w.ctl.end_preview();
    assert_eq!(w.level(), 75);
    assert_eq!(w.pending(), 1);
    // And alt-tab while previewing restores the true desktop level.
    w.ctl.preview(90);
    w.fg(None);
    assert_eq!(w.level(), 40);
    assert_eq!(w.pending(), 0);
}

#[test]
fn two_games_keep_separate_saved_values() {
    let mut w = World::new().saved(F, 70).saved(V, 30);
    assert_eq!(w.ctl.saved(F), Some(70));
    assert_eq!(w.ctl.saved(V), Some(30));
    w.fg(Some(F));
    assert_eq!(w.level(), 70);
    w.fg(None);
    w.fg(Some(V));
    assert_eq!(w.level(), 30);
    // Changing one leaves the other.
    w.set_saved(F, 90);
    assert_eq!(w.ctl.saved(F), Some(90));
    assert_eq!(w.ctl.saved(V), Some(30));
    assert_eq!(w.level(), 30, "the game in the foreground is Valorant");
}

#[test]
fn game_to_game_keeps_one_journal_entry_with_the_true_original() {
    let mut w = World::new().saved(F, 70).saved(V, 30);
    w.fg(Some(F));
    let id = w.journal.pending()[0].id;
    let sys_writes = w.drv.sys_writes.get();

    let r = w.fg(Some(V));
    assert!(r.errors.is_empty());
    assert_eq!(
        r.action,
        VibranceAction::Applied {
            level: 30,
            journal_id: None
        }
    );
    assert_eq!(w.level(), 30);
    let pending = w.journal.pending();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].id, id);
    assert_eq!(pending[0].original.as_deref(), Some("40"));
    assert_eq!(
        w.drv.sys_writes.get(),
        sys_writes,
        "a switch only calls device.set"
    );

    w.fg(Some(F));
    assert_eq!(w.level(), 70);
    assert_eq!(w.pending(), 1);

    w.fg(None);
    assert_eq!(w.level(), 40);
    assert_eq!(w.pending(), 0);
}

#[test]
fn a_percent_change_while_applied_only_calls_the_device() {
    let mut w = World::new().saved(F, 70);
    w.fg(Some(F));
    let sys_writes = w.drv.sys_writes.get();
    let r = w.set_saved(F, 85);
    assert!(r.errors.is_empty());
    assert_eq!(w.level(), 85);
    assert_eq!(w.drv.sys_writes.get(), sys_writes);
    assert_eq!(w.pending(), 1);
    assert_eq!(w.journal.pending()[0].original.as_deref(), Some("40"));
}

#[test]
fn set_saved_for_a_background_game_changes_nothing_live() {
    let mut w = World::new();
    let r = w.set_saved(F, 85);
    assert_eq!(r.action, VibranceAction::Unchanged);
    assert_eq!(w.level(), 40);
    assert_eq!(w.drv.set_calls.get(), 0);
    assert_eq!(w.ctl.saved(F), Some(85));
}

#[test]
fn set_saved_for_the_foreground_game_applies_at_once() {
    let mut w = World::new();
    w.fg(Some(F)); // no saved value yet
    assert_eq!(w.pending(), 0);
    w.set_saved(F, 85);
    assert_eq!(w.level(), 85);
    assert_eq!(w.pending(), 1);
}

#[test]
fn set_saved_to_the_desktop_level_restores_and_cleans_the_journal() {
    let mut w = World::new().saved(F, 70);
    w.fg(Some(F));
    w.set_saved(F, 40); // 40 is the desktop level
    assert_eq!(w.level(), 40);
    assert_eq!(w.pending(), 0);
}

#[test]
fn a_saved_value_equal_to_the_desktop_level_journals_nothing() {
    let mut w = World::new().saved(F, 40);
    let r = w.fg(Some(F));
    assert_eq!(r.action, VibranceAction::Unchanged);
    assert_eq!(w.pending(), 0);
    assert_eq!(w.drv.set_calls.get(), 0);
    assert_eq!(w.drv.sys_writes.get(), 0);
}

#[test]
fn a_game_with_no_saved_value_journals_nothing() {
    let mut w = World::new().saved(V, 30);
    let r = w.fg(Some(F));
    assert_eq!(r.action, VibranceAction::Unchanged);
    assert_eq!(w.pending(), 0);
    assert_eq!(w.drv.set_calls.get(), 0);
    assert_eq!(w.drv.sys_writes.get(), 0);
    assert_eq!(w.level(), 40);

    // Coming from a game that did apply: back to desktop.
    w.fg(Some(V));
    assert_eq!(w.level(), 30);
    w.fg(Some(F));
    assert_eq!(w.level(), 40);
    assert_eq!(w.pending(), 0);
}

#[test]
fn fifty_percent_is_the_driver_default() {
    // 0..=63 with a default of 10; desktop 20.
    let mut w = World::with(Driver::new(20, (0, 63), 10)).saved(F, 50);
    w.fg(Some(F));
    assert_eq!(w.level(), 10);
    assert_eq!(w.journal.pending()[0].original.as_deref(), Some("20"));
    assert_eq!(w.journal.pending()[0].applied, "10");
    // The ends of the scale.
    w.set_saved(F, 0);
    assert_eq!(w.level(), 0);
    w.set_saved(F, 100);
    assert_eq!(w.level(), 63);
    // Out-of-range percentages are clamped.
    w.set_saved(F, 250);
    assert_eq!(w.ctl.saved(F), Some(100));
    assert_eq!(w.level(), 63);
}

#[test]
fn fifty_percent_on_a_default_50_scale_is_level_50() {
    let mut w = World::new().saved(F, 50);
    w.fg(Some(F));
    assert_eq!(w.level(), 50);
    assert_eq!(w.journal.pending()[0].original.as_deref(), Some("40"));
}

#[test]
fn crash_then_recover_restores_the_desktop_level_and_a_new_controller_trusts_it() {
    let w = World::new().saved(F, 75);
    let World {
        dir,
        drv,
        sys,
        journal,
        mut ctl,
    } = w;
    let mut sys = sys;
    let mut journal = journal;
    {
        let mut e = Engine::new(&mut sys, &mut journal);
        ctl.on_foreground(&mut e, Some(F));
    }
    assert_eq!(drv.level.get(), 75);
    // "Crash": everything but the journal directory and the driver is lost.
    drop(ctl);
    drop(journal);

    let jdir = dir.path().join("journal");
    let mut sm = SessionManager::new(sys, Journal::open(&jdir).unwrap(), vec![]);
    assert_eq!(sm.journal().pending().len(), 1, "the entry survived");
    let report = sm.recover();
    assert!(report.failed.is_empty(), "{report:?}");
    assert_eq!(report.reverted, 1);
    assert_eq!(drv.level.get(), 40, "recover restored the desktop level");
    assert!(sm.journal().pending().is_empty());

    // A fresh controller reads 40 as the desktop level.
    let mut ctl2 = VibranceController::new(FakeDevice(drv.clone()), DISPLAY.to_string());
    ctl2.load_saved(VibranceSaved {
        fortnite: Some(75),
        ..VibranceSaved::default()
    });
    {
        let mut e = sm.engine();
        let r = ctl2.on_foreground(&mut e, Some(F));
        assert!(r.errors.is_empty(), "{r:?}");
    }
    assert_eq!(drv.level.get(), 75);
    let pending = sm.journal().pending();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].original.as_deref(), Some("40"));
    {
        let mut e = sm.engine();
        ctl2.on_foreground(&mut e, None);
    }
    assert_eq!(drv.level.get(), 40);
}

#[test]
fn an_elevated_level_is_never_taken_for_the_desktop_level() {
    // The agent restarted WITHOUT recover having run (or recover failed):
    // the journal still holds the entry and the driver is at the game level.
    let w = World::new().saved(F, 75).saved(V, 30);
    let World {
        dir,
        drv,
        sys,
        journal,
        ctl,
    } = w;
    let (mut sys, mut journal, mut ctl) = (sys, journal, ctl);
    {
        let mut e = Engine::new(&mut sys, &mut journal);
        ctl.on_foreground(&mut e, Some(F));
    }
    assert_eq!(drv.level.get(), 75);
    drop(ctl);
    drop(journal);

    let mut journal = Journal::open(&dir.path().join("journal")).unwrap();
    let mut ctl2 = VibranceController::new(FakeDevice(drv.clone()), DISPLAY.to_string());
    ctl2.load_saved(VibranceSaved {
        fortnite: Some(75),
        valorant: Some(30),
        desktop_percent: None,
        added: Default::default(),
    });
    // Another game comes up: no second entry, the original stays 40.
    {
        let mut e = Engine::new(&mut sys, &mut journal);
        let r = ctl2.on_foreground(&mut e, Some(V));
        assert!(r.errors.is_empty(), "{r:?}");
    }
    assert_eq!(drv.level.get(), 30);
    assert_eq!(journal.pending().len(), 1);
    assert_eq!(journal.pending()[0].original.as_deref(), Some("40"));
    // And the desktop restore goes to 40, not 75 or 30.
    {
        let mut e = Engine::new(&mut sys, &mut journal);
        ctl2.on_foreground(&mut e, None);
    }
    assert_eq!(drv.level.get(), 40);
    assert!(journal.pending().is_empty());
}

#[test]
fn a_saved_value_equal_to_the_journalled_desktop_level_restores() {
    // Pending entry (original 40), driver at 75; the new controller's game
    // wants 40: that is the desktop level, so the entry is reverted.
    let w = World::new().saved(F, 75);
    let World {
        dir,
        drv,
        sys,
        journal,
        ctl,
    } = w;
    let (mut sys, mut journal, mut ctl) = (sys, journal, ctl);
    {
        let mut e = Engine::new(&mut sys, &mut journal);
        ctl.on_foreground(&mut e, Some(F));
    }
    drop(ctl);
    drop(journal);
    let mut journal = Journal::open(&dir.path().join("journal")).unwrap();
    let mut ctl2 = VibranceController::new(FakeDevice(drv.clone()), DISPLAY.to_string());
    ctl2.load_saved(VibranceSaved {
        valorant: Some(40),
        ..VibranceSaved::default()
    });
    let mut e = Engine::new(&mut sys, &mut journal);
    ctl2.on_foreground(&mut e, Some(V));
    assert_eq!(drv.level.get(), 40);
    assert!(e.journal().pending().is_empty());
}

#[test]
fn on_game_stopped_restores_the_desktop_level_and_leaves_the_journal_clean() {
    let mut w = World::new().saved(F, 75);
    w.fg(Some(F));
    let r = w.stopped(F);
    assert!(r.errors.is_empty(), "{r:?}");
    assert_eq!(r.action, VibranceAction::Restored { reverted: 1 });
    assert_eq!(w.level(), 40);
    assert_eq!(w.pending(), 0);
    assert_eq!(w.ctl.foreground(), None);
    // Stopping again changes nothing.
    let calls = (w.drv.set_calls.get(), w.drv.sys_writes.get());
    let r = w.stopped(F);
    assert_eq!(r.action, VibranceAction::Unchanged);
    assert_eq!((w.drv.set_calls.get(), w.drv.sys_writes.get()), calls);
}

#[test]
fn a_game_stopping_behind_another_foreground_game_keeps_the_other_applied() {
    let mut w = World::new().saved(F, 70).saved(V, 30);
    w.fg(Some(F));
    w.fg(Some(V));
    let r = w.stopped(F); // Fortnite exits while Valorant is in front
    assert!(r.errors.is_empty());
    assert_eq!(w.level(), 30);
    assert_eq!(w.pending(), 1);
    w.stopped(V);
    assert_eq!(w.level(), 40);
    assert_eq!(w.pending(), 0);
}

#[test]
fn on_game_stopped_ends_a_preview_first() {
    let mut w = World::new().saved(F, 75);
    w.fg(Some(F));
    w.ctl.preview(5);
    w.stopped(F);
    assert_eq!(w.level(), 40);
    assert_eq!(w.pending(), 0);
    assert!(!w.ctl.is_previewing());
}

#[test]
fn a_failed_first_apply_stays_revertible_when_the_undo_fails_too() {
    let mut w = World::new().saved(F, 75);
    w.drv.fail_sys_write.set(true);
    // The apply write fails, and so does the immediate undo.
    let r = w.fg(Some(F));
    assert!(!r.errors.is_empty(), "{r:?}");
    assert_eq!(w.level(), 40, "nothing was changed");
    // The journalled intent is still pending, so it is revertible.
    assert_eq!(w.pending(), 1);
    assert_eq!(w.journal.pending()[0].original.as_deref(), Some("40"));

    // The driver recovers; the next foreground change finishes the job:
    // the pending entry's original (40) is the desktop level.
    w.drv.fail_sys_write.set(false);
    w.fg(Some(F));
    assert_eq!(w.level(), 75);
    assert_eq!(w.pending(), 1);
    w.fg(None);
    assert_eq!(w.level(), 40);
    assert_eq!(w.pending(), 0);
}

#[test]
fn a_failed_first_apply_is_undone_at_once_when_the_driver_allows() {
    let mut w = World::new().saved(F, 75);
    w.drv.fail_next_sys_write.set(true);
    let r = w.fg(Some(F));
    assert_eq!(r.errors.len(), 1, "{r:?}");
    assert_eq!(w.level(), 40);
    assert_eq!(w.pending(), 0, "the intent was reverted again");
    // The next switch is a clean first apply.
    w.fg(Some(F));
    assert_eq!(w.level(), 75);
    assert_eq!(w.journal.pending()[0].original.as_deref(), Some("40"));
}

#[test]
fn a_failed_set_after_a_journalled_apply_is_still_revertible() {
    let mut w = World::new().saved(F, 70).saved(V, 30);
    w.fg(Some(F));
    assert_eq!(w.level(), 70);
    w.drv.fail_set.set(true);
    let r = w.fg(Some(V));
    assert_eq!(r.errors.len(), 1, "{r:?}");
    assert!(r.errors[0].contains("injected set failure"), "{r:?}");
    assert_eq!(w.level(), 70, "the failed set changed nothing");
    assert_eq!(w.pending(), 1, "the entry stays pending");

    // Reverting works through the engine, independent of the device `set`.
    let r = w.stopped(V);
    assert!(r.errors.is_empty(), "{r:?}");
    assert_eq!(w.level(), 40);
    assert_eq!(w.pending(), 0);
}

#[test]
fn a_failing_revert_is_reported_and_stays_pending() {
    let mut w = World::new().saved(F, 70);
    w.fg(Some(F));
    w.drv.fail_sys_write.set(true);
    let r = w.fg(None);
    assert_eq!(r.errors.len(), 1, "{r:?}");
    assert_eq!(w.pending(), 1);
    assert_eq!(w.level(), 70);
    w.drv.fail_sys_write.set(false);
    let r = w.fg(None);
    assert!(r.errors.is_empty());
    assert_eq!(w.level(), 40);
    assert_eq!(w.pending(), 0);
}

#[test]
fn device_read_failure_is_reported_without_a_change() {
    let mut w = World::new().saved(F, 70);
    w.drv.fail_get.set(true);
    let r = w.fg(Some(F));
    assert_eq!(r.errors.len(), 1, "{r:?}");
    assert_eq!(w.level(), 40);
    assert_eq!(w.pending(), 0);
    assert_eq!(w.drv.sys_writes.get(), 0);
}

#[test]
fn preview_failure_is_reported_and_keeps_no_preview() {
    let mut w = World::new();
    w.drv.fail_set.set(true);
    let r = w.ctl.preview(80);
    assert_eq!(r.errors.len(), 1, "{r:?}");
    assert_eq!(w.level(), 40);
    assert!(!w.ctl.is_previewing());
    // A failing get also fails the preview cleanly.
    w.drv.fail_set.set(false);
    w.drv.fail_get.set(true);
    assert_eq!(w.ctl.preview(80).errors.len(), 1);
    assert_eq!(w.level(), 40);
}

#[test]
fn a_failed_end_preview_blocks_a_game_apply_instead_of_journalling_the_preview_level() {
    let mut w = World::new().saved(F, 75);
    w.ctl.preview(10);
    w.drv.fail_set.set(true);
    let r = w.fg(Some(F));
    assert!(!r.errors.is_empty());
    assert_eq!(w.pending(), 0, "the preview level must not be journalled");
    // Once the device works again the preview ends and the game applies.
    w.drv.fail_set.set(false);
    w.fg(Some(F));
    assert_eq!(w.level(), 75);
    assert_eq!(w.journal.pending()[0].original.as_deref(), Some("40"));
}

#[test]
fn an_unusable_range_changes_nothing() {
    let mut w = World::with(Driver::new(0, (0, 0), 0)).saved(F, 75);
    let r = w.fg(Some(F));
    assert_eq!(r.errors.len(), 1, "{r:?}");
    assert_eq!(w.pending(), 0);
    assert_eq!(w.drv.set_calls.get(), 0);
    let r = w.ctl.preview(75);
    assert_eq!(r.errors.len(), 1);
    assert_eq!(w.drv.set_calls.get(), 0);
}

// ---- reconciliation with the journal ----

#[test]
fn revert_everything_behind_the_controllers_back_resyncs() {
    let mut w = World::new().saved(F, 70).saved(V, 30);
    w.fg(Some(F));
    assert_eq!(w.level(), 70);
    // "Revert all" (or another game's sweep) reverts the entry.
    {
        let mut e = Engine::new(&mut w.sys, &mut w.journal);
        let r = e.revert_where(|_| true);
        assert_eq!(r.reverted, 1);
    }
    assert_eq!(w.level(), 40);
    assert_eq!(w.pending(), 0);

    // Alt-tab afterwards: nothing to restore, no device call, no error.
    let calls = (w.drv.set_calls.get(), w.drv.sys_writes.get());
    let r = w.fg(None);
    assert_eq!(r.action, VibranceAction::Unchanged);
    assert!(r.errors.is_empty());
    assert_eq!((w.drv.set_calls.get(), w.drv.sys_writes.get()), calls);

    // Another game: a NEW entry whose original is the true desktop level 40
    // (not the 70 the controller last applied).
    let r = w.fg(Some(V));
    assert!(r.errors.is_empty());
    assert_eq!(w.level(), 30);
    let pending = w.journal.pending();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].original.as_deref(), Some("40"));
    assert_eq!(pending[0].scope, Scope::Session { game: V });
}

#[test]
fn a_session_sweep_of_the_first_games_entry_is_recovered_from() {
    // Fortnite applied, Valorant took over (one entry, scoped to Fortnite).
    // The session manager's stop of Fortnite reverts that entry while
    // Valorant is still in front.
    let drv = Driver::new(40, (0, 100), 50);
    let dir = TempDir::new();
    let jdir = dir.path().join("journal");
    let sys = VibSys {
        inner: FakeSystem::new(),
        drv: drv.clone(),
    };
    let mut sm = SessionManager::new(sys, Journal::open(&jdir).unwrap(), vec![]);
    let mut ctl = VibranceController::new(FakeDevice(drv.clone()), DISPLAY.to_string());
    ctl.load_saved(VibranceSaved {
        fortnite: Some(70),
        valorant: Some(30),
        desktop_percent: None,
        added: Default::default(),
    });
    sm.on_started(F).unwrap();
    sm.on_started(V).unwrap();
    ctl.on_foreground(&mut sm.engine(), Some(F));
    ctl.on_foreground(&mut sm.engine(), Some(V));
    assert_eq!(drv.level.get(), 30);

    let r = sm.on_stopped(F);
    assert_eq!(r.reverted, 1);
    assert_eq!(drv.level.get(), 40);
    assert!(sm.journal().pending().is_empty());

    // The controller sees the journal is clean and does not think it is
    // still applied: the next Valorant foreground applies afresh.
    assert!(!ctl.is_applied(&sm.engine()));
    ctl.on_foreground(&mut sm.engine(), Some(V));
    assert_eq!(drv.level.get(), 30);
    assert_eq!(sm.journal().pending().len(), 1);
    assert_eq!(sm.journal().pending()[0].original.as_deref(), Some("40"));
    assert_eq!(sm.journal().pending()[0].scope, Scope::Session { game: V });
}

#[test]
fn is_applied_follows_the_journal() {
    let mut w = World::new().saved(F, 70);
    {
        let e = Engine::new(&mut w.sys, &mut w.journal);
        assert!(!w.ctl.is_applied(&e));
    }
    w.fg(Some(F));
    {
        let e = Engine::new(&mut w.sys, &mut w.journal);
        assert!(w.ctl.is_applied(&e));
    }
    w.fg(None);
    let e = Engine::new(&mut w.sys, &mut w.journal);
    assert!(!w.ctl.is_applied(&e));
}

#[test]
fn entries_of_other_keys_and_tweaks_are_never_touched() {
    let mut w = World::new().saved(F, 70);
    let other = StateKey::Shell {
        id: "x".to_string(),
    };
    {
        let mut e = Engine::new(&mut w.sys, &mut w.journal);
        e.apply_value("other.tweak", Scope::Session { game: F }, &other, "1", None)
            .unwrap();
    }
    w.fg(Some(F));
    w.fg(None);
    // Only the other entry remains.
    let pending = w.journal.pending();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].tweak_id, "other.tweak");
}

// ---- data ----

#[test]
fn saved_data_defaults_empty_and_round_trips_as_json() {
    let s = VibranceSaved::default();
    assert_eq!(s.fortnite, None);
    assert_eq!(s.valorant, None);
    assert_eq!(s.desktop_percent, None);
    let s = VibranceSaved {
        fortnite: Some(70),
        valorant: None,
        desktop_percent: Some(40),
        added: Default::default(),
    };
    let j = serde_json::to_string(&s).unwrap();
    assert_eq!(serde_json::from_str::<VibranceSaved>(&j).unwrap(), s);
    // Missing fields default.
    assert_eq!(
        serde_json::from_str::<VibranceSaved>("{}").unwrap(),
        VibranceSaved::default()
    );
}

#[test]
fn load_saved_clamps_and_does_not_apply() {
    let mut w = World::new();
    w.ctl.load_saved(VibranceSaved {
        fortnite: Some(200),
        valorant: Some(10),
        desktop_percent: Some(150),
        added: Default::default(),
    });
    assert_eq!(w.ctl.saved(F), Some(100));
    assert_eq!(w.ctl.saved(V), Some(10));
    assert_eq!(w.ctl.saved_data().desktop_percent, Some(100));
    assert_eq!(w.drv.set_calls.get(), 0);
}

#[test]
fn clear_saved_restores_when_that_game_is_in_front() {
    let mut w = World::new().saved(F, 70);
    w.fg(Some(F));
    let r = {
        let mut e = Engine::new(&mut w.sys, &mut w.journal);
        w.ctl.clear_saved(&mut e, F)
    };
    assert!(r.errors.is_empty());
    assert_eq!(w.ctl.saved(F), None);
    assert_eq!(w.level(), 40);
    assert_eq!(w.pending(), 0);
}

// ---- foreground_game ----

#[test]
fn foreground_game_maps_a_pid_through_the_image_name_only() {
    let table = |pid: u32| -> Option<String> {
        match pid {
            10 => Some("FortniteClient-Win64-Shipping.exe".to_string()),
            11 => Some(r"C:\Riot Games\VALORANT\live\ShooterGame\Binaries\Win64\VALORANT-Win64-Shipping.exe".to_string()),
            12 => Some("chrome.exe".to_string()),
            13 => Some("FortniteLauncher.exe".to_string()),
            14 => Some("RiotClientServices.exe".to_string()),
            15 => Some(String::new()),
            _ => None,
        }
    };
    assert_eq!(foreground_game(table, 10), Some(F));
    assert_eq!(foreground_game(table, 11), Some(V));
    for pid in [12, 13, 14, 15, 16, 0, u32::MAX] {
        assert_eq!(foreground_game(table, pid), None, "{pid}");
    }
}

#[test]
fn foreground_game_works_on_a_process_table() {
    use p0und_core::devmode::ProcInfo;
    use p0und_core::proctable::{ProcEvent, ProcTable};
    let mut t = ProcTable::new();
    for (pid, image) in [(10, "VALORANT-Win64-Shipping.exe"), (11, "explorer.exe")] {
        t.apply(ProcEvent::Started(ProcInfo {
            pid,
            ppid: 1,
            image: image.to_string(),
        }));
    }
    let lookup = |pid: u32| t.get(pid).map(|r| r.image.clone());
    assert_eq!(foreground_game(lookup, 10), Some(V));
    assert_eq!(foreground_game(lookup, 11), None);
    assert_eq!(foreground_game(lookup, 12), None);
}
