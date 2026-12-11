//! Game start/stop tracking, per-game profiles and the session manager.
//!
//! Everything here works from process names in snapshots; nothing opens a
//! handle to a process. Recognising a game never grants any right to touch it.

use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::devmode::ProcInfo;
use crate::engine::{Engine, EngineError, RevertReport};
use crate::game::Game;
use crate::journal::{Journal, Scope};
use crate::state::SystemState;
use crate::tweak::TweakSpec;

/// A game appearing or disappearing, as decided by [`GameTracker`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GameEvent {
    Started(Game),
    Stopped(Game),
}

/// Consecutive absent updates after which a tracked game counts as stopped.
const ABSENT_UPDATES_FOR_STOP: u8 = 2;

#[derive(Debug, Default, Clone, Copy)]
struct Slot {
    tracked: bool,
    /// Consecutive updates in which the game was not seen.
    absent: u8,
}

/// Turns a stream of process snapshots into start/stop events.
///
/// A game is present when any process image maps to it via
/// [`Game::from_image`]; launchers and anti-cheat helpers are not games there,
/// so they never produce events. `Stopped` needs two consecutive absent
/// updates so a game that restarts within seconds does not flap.
#[derive(Debug, Default)]
pub struct GameTracker {
    /// One slot per game that is on the list or still counted as open.
    slots: Vec<(Game, Slot)>,
}

impl GameTracker {
    pub fn new() -> GameTracker {
        GameTracker::default()
    }

    /// Feed one snapshot; returns the events it causes: the built-in games
    /// first (Fortnite before Valorant), then the added games by number.
    ///
    /// A game taken off the list while it is open no longer matches any
    /// process, so it reads as closed and still gets its `Stopped`.
    pub fn update(&mut self, procs: &[ProcInfo]) -> Vec<GameEvent> {
        let games = crate::game::all();
        for game in &games {
            if !self.slots.iter().any(|(g, _)| g == game) {
                self.slots.push((*game, Slot::default()));
            }
        }
        self.slots
            .sort_by_key(|(g, _)| games.iter().position(|x| x == g).unwrap_or(usize::MAX));
        let mut events = Vec::new();
        for (game, slot) in self.slots.iter_mut() {
            let game = *game;
            let present = procs
                .iter()
                .any(|p| Game::from_image(&p.image) == Some(game));
            if present {
                slot.absent = 0;
                if !slot.tracked {
                    slot.tracked = true;
                    events.push(GameEvent::Started(game));
                }
            } else if slot.tracked {
                slot.absent += 1;
                if slot.absent >= ABSENT_UPDATES_FOR_STOP {
                    *slot = Slot::default();
                    events.push(GameEvent::Stopped(game));
                }
            }
        }
        self.slots
            .retain(|(g, slot)| slot.tracked || games.contains(g));
        events
    }
}

/// The folder profiles live in, given the app's settings folder
/// (`%APPDATA%\p0und`). The agent writes there; every reader must use this
/// too.
pub fn profiles_dir(app_dir: &Path) -> std::path::PathBuf {
    app_dir.join("profiles")
}

/// What to switch on for one game. Stored as `<game>.toml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Profile {
    pub game: Game,
    /// Tweak ids applied, in order, when the game starts.
    #[serde(default)]
    pub tweak_ids: Vec<String>,
    #[serde(default)]
    pub vibrance_percent: Option<u8>,
    /// Stretched-resolution preset id.
    #[serde(default)]
    pub stretch: Option<String>,
    #[serde(default)]
    pub dev_mode: bool,
}

impl Profile {
    pub fn new(game: Game) -> Profile {
        Profile {
            game,
            tweak_ids: Vec::new(),
            vibrance_percent: None,
            stretch: None,
            dev_mode: false,
        }
    }

    /// Write `<dir>/<game id>.toml`, creating `dir` if needed.
    ///
    /// Atomic: the text goes to a temp file in the same directory, is synced,
    /// then renamed over the target, so a crash leaves the old file or the new
    /// one, never a torn one.
    pub fn save(&self, dir: &Path) -> io::Result<()> {
        let text = toml::to_string_pretty(self)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        std::fs::create_dir_all(dir)?;
        let name = format!("{}.toml", self.game.id());
        let target = dir.join(&name);
        crate::safefile::write_atomic(&target, text.as_bytes())
    }

    /// Read `<dir>/<game id>.toml`. A missing file is `Ok(None)`; malformed
    /// content is an `InvalidData` error that names the file.
    pub fn load(dir: &Path, game: Game) -> io::Result<Option<Profile>> {
        let path = dir.join(format!("{}.toml", game.id()));
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        toml::from_str::<Profile>(&text).map(Some).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: {e}", path.display()),
            )
        })
    }
}

/// Applies a game's profile when it starts and reverts it when it stops.
///
/// Owns the system backend, the journal and the known tweak specs. All
/// changes go through [`Engine`], so each is journalled before it is made.
pub struct SessionManager<S: SystemState> {
    sys: S,
    journal: Journal,
    specs: Vec<TweakSpec>,
    profiles: Vec<Profile>,
    /// Active games, oldest start first.
    active: Vec<Game>,
    warnings: Vec<String>,
}

impl<S: SystemState> SessionManager<S> {
    pub fn new(sys: S, journal: Journal, specs: Vec<TweakSpec>) -> Self {
        SessionManager {
            sys,
            journal,
            specs,
            profiles: Vec::new(),
            active: Vec::new(),
            warnings: Vec::new(),
        }
    }

    pub fn sys(&self) -> &S {
        &self.sys
    }

    pub fn sys_mut(&mut self) -> &mut S {
        &mut self.sys
    }

    pub fn journal(&self) -> &Journal {
        &self.journal
    }

    /// The tweak specs this manager knows.
    pub fn specs(&self) -> &[TweakSpec] {
        &self.specs
    }

    /// Replace the known specs (the agent rebuilds the catalogue when the
    /// active power scheme changed). Takes effect on the next start.
    pub fn set_specs(&mut self, specs: Vec<TweakSpec>) {
        self.specs = specs;
    }

    /// The profile set for `g`, if any.
    pub fn profile(&self, g: Game) -> Option<&Profile> {
        self.profiles.iter().find(|p| p.game == g)
    }

    /// Mark `g` active WITHOUT applying its profile. Returns false when it
    /// already was (the caller then does nothing, like `on_started`).
    ///
    /// For a caller that applies the profile itself with extra checks (the
    /// agent's applier); [`SessionManager::on_stopped`] and `recover` revert
    /// whatever it journalled as `Scope::Session { game: g }`.
    pub fn activate(&mut self, g: Game) -> bool {
        if self.active.contains(&g) {
            return false;
        }
        self.active.push(g);
        true
    }

    /// Record a non-fatal problem (shown with [`warnings`](Self::warnings)).
    pub fn warn(&mut self, msg: String) {
        self.warnings.push(msg);
    }

    /// Give the system backend back, dropping the manager without reverting
    /// anything (tests use it to simulate an agent that died mid-session).
    pub fn into_sys(self) -> S {
        self.sys
    }

    /// An [`Engine`] over this manager's system and journal, for components
    /// that journal their own changes (the dev-mode controller). Its
    /// entries are reverted by `on_stopped`, `recover` and
    /// `revert_everything` like any other.
    pub fn engine(&mut self) -> Engine<'_, S> {
        Engine::new(&mut self.sys, &mut self.journal)
    }

    /// Set (replace) the profile for `p.game`. Takes effect on the next start.
    pub fn set_profile(&mut self, p: Profile) {
        self.profiles.retain(|x| x.game != p.game);
        self.profiles.push(p);
    }

    /// A game started: apply its profile's tweaks with `Scope::Session`.
    ///
    /// Already active: no-op. Otherwise the game is marked active first, so a
    /// failure part-way still leaves it active and `on_stopped` reverts the
    /// entries that were journalled. Unknown tweak ids are skipped and noted
    /// in [`warnings`](Self::warnings); the first apply error aborts the rest
    /// and is returned.
    pub fn on_started(&mut self, g: Game) -> Result<(), EngineError> {
        if self.active.contains(&g) {
            return Ok(());
        }
        self.active.push(g);

        let ids: Vec<String> = self
            .profiles
            .iter()
            .find(|p| p.game == g)
            .map(|p| p.tweak_ids.clone())
            .unwrap_or_default();
        for id in ids {
            let Some(spec) = self.specs.iter().find(|s| s.id == id) else {
                self.warnings.push(format!(
                    "profile for {} names unknown tweak '{id}'; skipped",
                    g.id()
                ));
                continue;
            };
            Engine::new(&mut self.sys, &mut self.journal)
                .apply(spec, Scope::Session { game: g })?;
        }
        Ok(())
    }

    /// A game stopped: revert its pending session entries, plus any orphans.
    ///
    /// Not active: empty report, nothing touched. Otherwise the game is
    /// marked inactive first, then every pending `Session` entry is reverted
    /// whose game is `g` OR is no longer active. The second part matters when
    /// two games tweak the same key: the older game's entry is blocked while
    /// the newer game's is pending, so it is left behind when it stops first;
    /// the newer game's later stop then reverts both, newest first, ending at
    /// the true original. It also retries entries whose earlier revert failed
    /// (their game is inactive). Entries of games that are still active are
    /// never touched. Failures are reported, not hidden; entries that fail stay
    /// pending for a later `on_stopped` or `recover` to retry.
    pub fn on_stopped(&mut self, g: Game) -> RevertReport {
        if !self.active.contains(&g) {
            return RevertReport {
                reverted: 0,
                failed: Vec::new(),
            };
        }
        self.active.retain(|x| *x != g);
        let active = &self.active;
        Engine::new(&mut self.sys, &mut self.journal).revert_where(
            |e| matches!(e.scope, Scope::Session { game } if game == g || !active.contains(&game)),
        )
    }

    /// Agent start: revert every pending session entry of any game and forget
    /// all active games. `Standing` entries are left alone.
    ///
    /// If the agent restarts while a game is running, the fresh tracker emits
    /// `Started` for it on its first update and the tweaks are applied again
    /// (after this revert). That is intended.
    pub fn recover(&mut self) -> RevertReport {
        let report = Engine::new(&mut self.sys, &mut self.journal)
            .revert_where(|e| matches!(e.scope, Scope::Session { .. }));
        self.active.clear();
        report
    }

    /// Revert ALL pending entries, `Session` and `Standing` alike, newest
    /// first through the [`Engine`] (so a key set twice ends at its true
    /// original). Used by the "Revert all" panic button.
    ///
    /// The active set is NOT changed: a running game stays active, but its
    /// tweaks stay off until the next time a game starts (its later stop then
    /// finds nothing to revert). Failed entries stay pending and are listed
    /// in the report.
    pub fn revert_everything(&mut self) -> RevertReport {
        Engine::new(&mut self.sys, &mut self.journal).revert_where(|_| true)
    }

    /// The most recently started game that is still active.
    pub fn active(&self) -> Option<Game> {
        self.active.last().copied()
    }

    /// All active games, oldest start first.
    pub fn active_games(&self) -> Vec<Game> {
        self.active.clone()
    }

    /// Non-fatal problems noticed so far (for example unknown tweak ids).
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }
}
