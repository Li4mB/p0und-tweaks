//! Live digital vibrance per game.
//!
//! When a game window comes to the front its saved vibrance is applied; when
//! any other window does, the desktop level is restored. Everything here is
//! decided from a foreground process id mapped to an image NAME
//! ([`foreground_game`]); no process is ever opened.
//!
//! # Crash safety
//!
//! The first time a game raises the level above the desktop level, the
//! desktop level is journalled through the [`Engine`] as a `Scope::Session`
//! entry on [`StateKey::Vibrance`] (tweak id [`TWEAK_ID`]); the entry's
//! ORIGINAL is the live read-back, so `SessionManager::recover` puts the
//! desktop level back after a crash. Restoring is `Engine::revert`, never a
//! bare `set`, so the journal is cleaned.
//!
//! The controller keeps no copy of the journal. Every call re-reads it, the
//! way [`StretchController`](crate::stretch::StretchController) reconciles
//! its armed state:
//!
//! - a pending vibrance entry for this display means "a game level is
//!   applied", and its ORIGINAL (oldest such entry) is the desktop level. An
//!   elevated level read from the device is never taken for the desktop level;
//! - no pending entry means the device's current level IS the desktop level
//!   (this includes the case where `recover`, `revert_everything` or another
//!   game's sweep reverted the entry behind this controller's back).
//!
//! While an entry is pending, game-to-game switches and percent changes only
//! call [`VibranceDevice::set`]: one journal entry, one true original.
//!
//! The entry is scoped to the game that applied first. If the session
//! manager stops THAT game while another one is in front, it reverts the
//! entry (the level drops to the desktop level); the controller sees the
//! clean journal and applies afresh at the next foreground change or
//! [`VibranceController::set_saved`].
//!
//! # Previews
//!
//! [`VibranceController::preview`] sets a level on the device only: nothing
//! is saved and nothing is journalled. The level before the first preview is
//! remembered and put back by [`VibranceController::end_preview`], which
//! every foreground change, stop and saved-value change calls first, so a
//! preview level is never mistaken for the desktop level.
//!
//! # Percentages
//!
//! Saved values are percentages, mapped with
//! [`percent_to_level_with_default`]: 0 % is the driver minimum, 50 % the
//! driver's neutral (default) level, 100 % the maximum. The user's desktop
//! level need not be the default.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use crate::display::percent_to_level_with_default;
use crate::engine::{Engine, EngineError};
use crate::game::Game;
use crate::journal::Scope;
use crate::state::{StateKey, SystemState};

/// Journal `tweak_id` of the vibrance entries.
pub const TWEAK_ID: &str = "vibrance";

/// The digital vibrance of one display, in raw driver levels.
///
/// The Windows implementation talks to NVAPI; tests script it. `range` and
/// `default_level` are the driver's limits and neutral level. The brief's
/// `range() -> (min, max)` is kept; `default_level` is the one addition, needed
/// so 50 % can mean the driver default (the default is generally not the
/// midpoint of the range).
pub trait VibranceDevice {
    /// The current level.
    fn get(&self) -> Result<i32, String>;
    /// Set the level.
    fn set(&mut self, level: i32) -> Result<(), String>;
    /// `(min, max)` the driver accepts. `max <= min` means "unusable".
    fn range(&self) -> (i32, i32);
    /// The driver's neutral level (NVIDIA Control Panel's 50 %).
    fn default_level(&self) -> i32;
}

/// Saved vibrance percentages (0..=100, 50 = driver default) per game.
///
/// Plain data: reading and writing the settings file is the caller's job.
/// `desktop_percent` is for display in the UI only; the controller never
/// uses it (the desktop level always comes from the live device or the
/// journal).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VibranceSaved {
    #[serde(default)]
    pub fortnite: Option<u8>,
    #[serde(default)]
    pub valorant: Option<u8>,
    #[serde(default)]
    pub desktop_percent: Option<u8>,
    /// The added games that have one, by game id (`custom-3`). Left out of
    /// the file while empty, so the file reads as it always did.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub added: BTreeMap<String, u8>,
}

impl VibranceSaved {
    /// The saved percentage of `game`.
    pub fn get(&self, game: Game) -> Option<u8> {
        match game {
            Game::Fortnite => self.fortnite,
            Game::Valorant => self.valorant,
            Game::Custom(_) => self.added.get(game.id()).copied(),
        }
    }

    /// Set (or clear) the saved percentage of `game`, clamped to 0..=100.
    pub fn set(&mut self, game: Game, percent: Option<u8>) {
        let percent = percent.map(|p| p.min(100));
        match game {
            Game::Fortnite => self.fortnite = percent,
            Game::Valorant => self.valorant = percent,
            Game::Custom(_) => match percent {
                Some(p) => {
                    self.added.insert(game.id().to_string(), p);
                }
                None => {
                    self.added.remove(game.id());
                }
            },
        }
    }

    /// The same data with every percentage clamped to 0..=100, and without
    /// entries that do not name an added game.
    pub fn clamped(self) -> VibranceSaved {
        VibranceSaved {
            fortnite: self.fortnite.map(|p| p.min(100)),
            valorant: self.valorant.map(|p| p.min(100)),
            desktop_percent: self.desktop_percent.map(|p| p.min(100)),
            added: self
                .added
                .into_iter()
                .filter(|(id, _)| matches!(Game::from_id(id), Some(Game::Custom(_))))
                .map(|(id, p)| (id, p.min(100)))
                .collect(),
        }
    }
}

/// What a controller call did to the live level.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VibranceAction {
    /// Nothing changed.
    Unchanged,
    /// A game level was set. `journal_id` is `Some` only for the first
    /// apply (the call that journalled the desktop level).
    Applied { level: i32, journal_id: Option<u64> },
    /// The desktop level was restored by reverting `reverted` entries.
    Restored { reverted: usize },
    /// A preview level was set (not journalled).
    Previewed { level: i32 },
    /// A preview ended; the level is back at `level`.
    PreviewEnded { level: i32 },
}

/// The outcome of a controller call: what changed and what went wrong. Errors
/// never panic and never leave an unrecorded change: a failed journalled
/// apply stays revertible (see [`VibranceController::on_foreground`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VibranceReport {
    pub action: VibranceAction,
    pub errors: Vec<String>,
}

impl VibranceReport {
    fn unchanged() -> Self {
        VibranceReport {
            action: VibranceAction::Unchanged,
            errors: Vec::new(),
        }
    }

    fn error(msg: impl Into<String>) -> Self {
        VibranceReport {
            action: VibranceAction::Unchanged,
            errors: vec![msg.into()],
        }
    }

    pub fn is_clean(&self) -> bool {
        self.errors.is_empty()
    }

    /// `self` followed by `later`: errors joined, `later`'s action wins
    /// unless it did nothing.
    fn then(mut self, later: VibranceReport) -> VibranceReport {
        self.errors.extend(later.errors);
        if later.action != VibranceAction::Unchanged {
            self.action = later.action;
        }
        self
    }
}

/// The game whose window is in front, by the process image name of the
/// foreground pid (`image_for_pid` is the process table). Only a name is
/// compared; nothing is opened. `None` for pid 0, an unknown pid, a launcher
/// or any other program.
pub fn foreground_game(image_for_pid: impl Fn(u32) -> Option<String>, pid: u32) -> Option<Game> {
    if pid == 0 {
        return None;
    }
    image_for_pid(pid).and_then(|image| Game::from_image(&image))
}

/// Applies the saved vibrance of the game in front and restores the desktop
/// level otherwise. See the module docs.
pub struct VibranceController<D: VibranceDevice> {
    device: D,
    display: String,
    saved: VibranceSaved,
    /// The game in front now (`None`: any other window).
    foreground: Option<Game>,
    /// The level before the first preview, while previewing.
    preview_before: Option<i32>,
}

impl<D: VibranceDevice> VibranceController<D> {
    /// A controller for `display_name` (the Windows device name, the
    /// `display` of [`StateKey::Vibrance`]) with no saved values.
    pub fn new(device: D, display_name: String) -> Self {
        VibranceController {
            device,
            display: display_name,
            saved: VibranceSaved::default(),
            foreground: None,
            preview_before: None,
        }
    }

    pub fn device(&self) -> &D {
        &self.device
    }

    pub fn display(&self) -> &str {
        &self.display
    }

    /// Replace the saved values (clamped). Applies nothing; the next
    /// foreground change does.
    pub fn load_saved(&mut self, saved: VibranceSaved) {
        self.saved = saved.clamped();
    }

    /// The saved values, for the caller to persist.
    pub fn saved_data(&self) -> &VibranceSaved {
        &self.saved
    }

    /// The saved percentage of `game`.
    pub fn saved(&self, game: Game) -> Option<u8> {
        self.saved.get(game)
    }

    /// The game in front, as last reported.
    pub fn foreground(&self) -> Option<Game> {
        self.foreground
    }

    pub fn is_previewing(&self) -> bool {
        self.preview_before.is_some()
    }

    /// Whether a game level is applied: a vibrance entry for this display is
    /// still pending in the journal.
    pub fn is_applied<S: SystemState>(&self, engine: &Engine<'_, S>) -> bool {
        !self.pending(engine).is_empty()
    }

    /// The foreground window changed. `game` is `Some` when it belongs to a
    /// game ([`foreground_game`]), `None` for anything else.
    ///
    /// Ends a preview first. A game with a saved percentage gets that level;
    /// every other window gets the desktop level back (a game without a
    /// saved value counts as desktop and journals nothing).
    ///
    /// The first apply journals the desktop level as the entry's original
    /// BEFORE writing (the engine's write-ahead); if the write fails the
    /// entry is reverted at once, and if that fails too it stays pending and
    /// the next call (or `recover`) finishes it. Errors are in the report.
    pub fn on_foreground<S: SystemState>(
        &mut self,
        engine: &mut Engine<'_, S>,
        game: Option<Game>,
    ) -> VibranceReport {
        self.foreground = game;
        self.sync(engine)
    }

    /// Set the saved percentage of `game` (clamped to 100). Applied at once
    /// when `game` is in front, otherwise only remembered.
    pub fn set_saved<S: SystemState>(
        &mut self,
        engine: &mut Engine<'_, S>,
        game: Game,
        percent: u8,
    ) -> VibranceReport {
        self.saved.set(game, Some(percent));
        self.resync_if_in_front(engine, game)
    }

    /// Forget the saved percentage of `game`. If it is in front the desktop
    /// level comes back at once.
    pub fn clear_saved<S: SystemState>(
        &mut self,
        engine: &mut Engine<'_, S>,
        game: Game,
    ) -> VibranceReport {
        self.saved.set(game, None);
        self.resync_if_in_front(engine, game)
    }

    /// `game` stopped: restore the desktop level (through the journal). If a
    /// different game is in front its own saved level is kept or applied.
    pub fn on_game_stopped<S: SystemState>(
        &mut self,
        engine: &mut Engine<'_, S>,
        game: Game,
    ) -> VibranceReport {
        if self.foreground == Some(game) {
            self.foreground = None;
        }
        self.sync(engine)
    }

    /// Show `percent` on the display now: no saving, no journal entry. The
    /// level before the first preview is remembered for [`end_preview`].
    ///
    /// [`end_preview`]: Self::end_preview
    pub fn preview(&mut self, percent: u8) -> VibranceReport {
        let level = match self.level_for(percent) {
            Ok(l) => l,
            Err(e) => return VibranceReport::error(e),
        };
        let before = match self.preview_before {
            Some(b) => b,
            None => match self.device.get() {
                Ok(l) => l,
                Err(e) => return VibranceReport::error(format!("could not read vibrance: {e}")),
            },
        };
        if let Err(e) = self.device.set(level) {
            return VibranceReport::error(format!("could not set vibrance: {e}"));
        }
        self.preview_before = Some(before);
        VibranceReport {
            action: VibranceAction::Previewed { level },
            errors: Vec::new(),
        }
    }

    /// Put the level back to what it was before the first preview. Nothing
    /// to do when not previewing. If the device refuses, the preview stays
    /// open so a later call can retry.
    pub fn end_preview(&mut self) -> VibranceReport {
        let Some(before) = self.preview_before else {
            return VibranceReport::unchanged();
        };
        match self.device.set(before) {
            Ok(()) => {
                self.preview_before = None;
                VibranceReport {
                    action: VibranceAction::PreviewEnded { level: before },
                    errors: Vec::new(),
                }
            }
            Err(e) => VibranceReport::error(format!("could not end the vibrance preview: {e}")),
        }
    }

    // ------------------------------------------------------------ internals

    fn resync_if_in_front<S: SystemState>(
        &mut self,
        engine: &mut Engine<'_, S>,
        game: Game,
    ) -> VibranceReport {
        if self.foreground == Some(game) {
            self.sync(engine)
        } else {
            VibranceReport::unchanged()
        }
    }

    /// Make the live level match the game in front.
    fn sync<S: SystemState>(&mut self, engine: &mut Engine<'_, S>) -> VibranceReport {
        let ended = self.end_preview();
        let wanted = self
            .foreground
            .and_then(|g| self.saved.get(g).map(|pct| (g, pct)));
        let main = match wanted {
            None => self.restore(engine),
            Some((game, pct)) => self.apply(engine, game, pct),
        };
        ended.then(main)
    }

    fn key(&self) -> StateKey {
        StateKey::Vibrance {
            display: self.display.clone(),
        }
    }

    /// Pending vibrance entries of this display, oldest first, as (id,
    /// parsed original).
    fn pending<S: SystemState>(&self, engine: &Engine<'_, S>) -> Vec<(u64, Option<i32>)> {
        let Some(key) = self.key().try_to_text() else {
            return Vec::new();
        };
        let mut v: Vec<(u64, Option<i32>)> = engine
            .journal()
            .pending()
            .into_iter()
            .filter(|e| e.tweak_id == TWEAK_ID && e.key == key)
            .map(|e| (e.id, e.original.as_deref().and_then(|t| t.parse().ok())))
            .collect();
        v.sort_unstable_by_key(|(id, _)| *id);
        v
    }

    fn level_for(&self, percent: u8) -> Result<i32, String> {
        let (min, max) = self.device.range();
        if max <= min {
            return Err(format!(
                "vibrance range {min}..={max} is unusable; nothing was changed"
            ));
        }
        Ok(percent_to_level_with_default(
            min,
            max,
            self.device.default_level(),
            percent,
        ))
    }

    /// Revert this display's pending entries (newest first): the desktop
    /// level comes back and the journal is clean. No pending entry: nothing.
    fn restore<S: SystemState>(&mut self, engine: &mut Engine<'_, S>) -> VibranceReport {
        if self.pending(engine).is_empty() {
            return VibranceReport::unchanged();
        }
        let Some(key) = self.key().try_to_text() else {
            return VibranceReport::error("vibrance key has no text form");
        };
        let r = engine.revert_where(|e| e.tweak_id == TWEAK_ID && e.key == key);
        if r.reverted > 0 {
            // The level is authoritative again.
            self.preview_before = None;
        }
        VibranceReport {
            action: VibranceAction::Restored {
                reverted: r.reverted,
            },
            errors: r
                .failed
                .into_iter()
                .map(|(id, why)| format!("could not restore vibrance (entry {id}): {why}"))
                .collect(),
        }
    }

    fn apply<S: SystemState>(
        &mut self,
        engine: &mut Engine<'_, S>,
        game: Game,
        percent: u8,
    ) -> VibranceReport {
        let level = match self.level_for(percent) {
            Ok(l) => l,
            Err(e) => return VibranceReport::error(e),
        };
        let pending = self.pending(engine);
        if let Some(&(_, desktop)) = pending.first() {
            // A game level is applied; the desktop level is the entry's
            // original, whatever the device reads now.
            if desktop == Some(level) {
                return self.restore(engine);
            }
            if self.device.get() == Ok(level) {
                self.preview_before = None;
                return VibranceReport::unchanged();
            }
            return match self.device.set(level) {
                Ok(()) => {
                    self.preview_before = None;
                    VibranceReport {
                        action: VibranceAction::Applied {
                            level,
                            journal_id: None,
                        },
                        errors: Vec::new(),
                    }
                }
                Err(e) => VibranceReport::error(format!("could not set vibrance: {e}")),
            };
        }

        // Nothing applied: the device's level is the desktop level, unless a
        // preview whose end failed is still open (then it is not).
        if self.preview_before.is_some() {
            return VibranceReport::error(
                "a vibrance preview could not be ended; the level was left unchanged",
            );
        }
        let desktop = match self.device.get() {
            Ok(l) => l,
            Err(e) => return VibranceReport::error(format!("could not read vibrance: {e}")),
        };
        if desktop == level {
            return VibranceReport::unchanged();
        }
        match engine.apply_value(
            TWEAK_ID,
            Scope::Session { game },
            &self.key(),
            &level.to_string(),
            None,
        ) {
            Ok(id) => VibranceReport {
                action: VibranceAction::Applied {
                    level,
                    journal_id: Some(id),
                },
                errors: Vec::new(),
            },
            Err(EngineError::Write { applied, source }) => {
                // Journalled, then the write failed: undo the intent now.
                // If that fails too the entry stays pending and is finished
                // by the next call or by `recover`.
                let r = engine.revert_where(|e| applied.contains(&e.id));
                let mut errors = vec![format!("could not set vibrance: {source}")];
                errors.extend(r.failed.into_iter().map(|(id, why)| {
                    format!("could not undo journalled vibrance entry {id}: {why}")
                }));
                VibranceReport {
                    action: VibranceAction::Unchanged,
                    errors,
                }
            }
            Err(e) => VibranceReport::error(format!("could not set vibrance: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn foreground_game_ignores_pid_zero_and_unknown_pids() {
        let all = |_pid: u32| Some("FortniteClient-Win64-Shipping.exe".to_string());
        assert_eq!(foreground_game(all, 0), None);
        assert_eq!(foreground_game(all, 4), Some(Game::Fortnite));
        assert_eq!(foreground_game(|_| None, 4), None);
    }

    #[test]
    fn saved_set_clamps_and_clears() {
        let mut s = VibranceSaved::default();
        s.set(Game::Fortnite, Some(200));
        assert_eq!(s.get(Game::Fortnite), Some(100));
        s.set(Game::Fortnite, None);
        assert_eq!(s.get(Game::Fortnite), None);
        assert_eq!(s.get(Game::Valorant), None);
    }
}
