//! Stretched-resolution planner and controller.
//!
//! "Stretched" gameplay (a 4:3 or 5:4 mode on a 16:9 panel, filled or with
//! black bars) needs the DESKTOP mode switched before the game starts and the
//! game's own config set to the same resolution. This module has three parts:
//!
//! - the pure planner ([`plan_stretch`], [`restore_plan`]);
//! - [`StretchHost`], everything the plan needs that is not journalled state
//!   (which display, its native and available modes, whether the driver can
//!   scale, whether the game runs, where its config lives);
//! - [`StretchController`], which applies a plan through the [`Engine`] so
//!   every display change is journalled (fsynced) BEFORE it is made, as a
//!   `Scope::Session { game }` entry. A crash therefore leaves entries that
//!   `SessionManager::recover` reverts at the next agent start.
//!
//! Order matters. Applying is mode first, then scaling, then (only when both
//! worked) the game's config. Reverting is the reverse for the display
//! (scaling, then mode), which newest-first journal reverting gives for free.
//!
//! Only temporary display modes are used (the backend never writes the
//! registry). The game config edit is NOT undone when the game stops: the
//! one-time `<file>.p0und.bak` that [`edit_and_write`] keeps is its undo.
//! True stretch (disabling or cloning monitors) is not implemented; no plan
//! contains such a step.
//!
//! Limitation: one stretched mode at a time. Arming while another game is
//! armed fails with [`StretchError::AlreadyArmed`].
//!
//! Nothing here touches a game process; whether the game runs is a flag the
//! host reports.

use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::display::{same_mode, DisplayMode, NvScaling, Scaling};
use crate::engine::{Engine, EngineError};
use crate::game::Game;
use crate::gamecfg::{edit_and_write, GameCfgError, ResolutionEdit};
use crate::journal::Scope;
use crate::state::{StateKey, SystemState};

/// One stretched resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StretchPreset {
    /// Stable id, also the profile's `stretch` value: `"<w>x<h>"`.
    pub id: &'static str,
    pub w: u32,
    pub h: u32,
}

/// The presets offered, in menu order.
pub const PRESETS: [StretchPreset; 7] = [
    StretchPreset {
        id: "1280x960",
        w: 1280,
        h: 960,
    },
    StretchPreset {
        id: "1440x1080",
        w: 1440,
        h: 1080,
    },
    StretchPreset {
        id: "1024x768",
        w: 1024,
        h: 768,
    },
    StretchPreset {
        id: "1280x1024",
        w: 1280,
        h: 1024,
    },
    StretchPreset {
        id: "1680x1050",
        w: 1680,
        h: 1050,
    },
    StretchPreset {
        id: "1750x1080",
        w: 1750,
        h: 1080,
    },
    StretchPreset {
        id: "1650x1080",
        w: 1650,
        h: 1080,
    },
];

/// The preset with this id (as stored in a profile), if any.
pub fn preset_by_id(id: &str) -> Option<StretchPreset> {
    PRESETS.iter().find(|p| p.id == id).copied()
}

/// How the stretched image fills the panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StretchKind {
    /// Fill the panel (aspect ratio not kept).
    Stretched,
    /// Keep the aspect ratio with black bars at the sides.
    BlackBars,
}

impl StretchKind {
    /// The kind's word in [`StretchChoice::to_wire`].
    pub fn wire_name(self) -> &'static str {
        match self {
            StretchKind::Stretched => "stretched",
            StretchKind::BlackBars => "blackbars",
        }
    }

    fn from_wire_name(s: &str) -> Option<StretchKind> {
        match s {
            "stretched" => Some(StretchKind::Stretched),
            "blackbars" => Some(StretchKind::BlackBars),
            _ => None,
        }
    }
}

/// A resolution preset together with how it fills the panel: what the user
/// picks, and the one value `Request::ApplyStretch { preset }` carries.
///
/// # Wire text
///
/// `"<preset id>-<kind>"`, for example `"1440x1080-stretched"` or
/// `"1280x960-blackbars"` ([`StretchChoice::to_wire`] and
/// [`StretchChoice::from_wire`], the only places that build or parse it).
/// A hyphen separates the two parts because `Request::validate` accepts only
/// `A-Z a-z 0-9 _ -` in a preset name, so a colon would be refused. Preset
/// ids hold no hyphen, so the first hyphen splits unambiguously.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StretchChoice {
    pub preset: StretchPreset,
    pub kind: StretchKind,
}

impl StretchChoice {
    /// The choice for a known preset id, or `None` for an unknown id.
    pub fn new(preset_id: &str, kind: StretchKind) -> Option<StretchChoice> {
        preset_by_id(preset_id).map(|preset| StretchChoice { preset, kind })
    }

    /// The text sent as `ApplyStretch { preset }`.
    pub fn to_wire(&self) -> String {
        format!("{}-{}", self.preset.id, self.kind.wire_name())
    }

    /// Parse [`StretchChoice::to_wire`] text. Strict: the preset must be one
    /// of [`PRESETS`], the kind one of the two words (lowercase), nothing
    /// else around them.
    pub fn from_wire(s: &str) -> Option<StretchChoice> {
        let (id, kind) = s.split_once('-')?;
        StretchChoice::new(id, StretchKind::from_wire_name(kind)?)
    }
}

/// One step of a stretch plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StretchStep {
    /// Switch the primary display to this mode (temporary).
    SetMode(DisplayMode),
    /// Set the GPU scaling of the primary display.
    SetScaling(Scaling),
    /// Set the game's resolution in its config. The `bool` is Valorant's
    /// letterbox flag (`true` = black bars); Fortnite ignores it.
    EditConfig(Game, ResolutionEdit, bool),
    /// Restore the display mode journalled by `SetMode`.
    RestoreMode,
    /// Restore the scaling journalled by `SetScaling`.
    RestoreScaling,
    /// The wanted mode is not offered by the display; the user must add a
    /// custom resolution (NVIDIA Control Panel). Nothing else is planned.
    NeedsCustomResolution(u32, u32),
}

/// The NVIDIA driver scaling that gives `s`.
///
/// `Stretched` is "Force GPU, full-screen" (`NV_SCALING` 2), `AspectCentered`
/// is "Force GPU, aspect ratio" (5), `Centered` is "Force GPU, centered" (3).
/// `Identity` is `Default` (0, "no change"). Plans only use the first two.
pub fn nv_scaling_for(s: Scaling) -> NvScaling {
    match s {
        Scaling::Stretched => NvScaling::GpuScalingToNative,
        Scaling::AspectCentered => NvScaling::GpuScalingToAspectScanoutToNative,
        Scaling::Centered => NvScaling::GpuScanoutToNative,
        Scaling::Identity => NvScaling::Default,
    }
}

/// Unreal fullscreen mode written for Fortnite: exclusive fullscreen, which
/// is what stretching needs.
const FORTNITE_FULLSCREEN: u8 = 0;
/// Unreal fullscreen mode written for Valorant: windowed fullscreen, which
/// fills the (already switched) desktop mode.
const VALORANT_FULLSCREEN: u8 = 1;

/// The steps that stretch `game` to `preset`.
///
/// The wanted mode is the preset's width and height at the native refresh
/// rate. Results:
///
/// - the native mode already is the preset ([`same_mode`]): empty, nothing to
///   change (the game config is not touched either);
/// - the mode is not in `available` (compared with [`same_mode`]):
///   `[NeedsCustomResolution(w, h)]` only;
/// - otherwise `[SetMode, SetScaling, EditConfig]`. The mode used is the
///   listed one (an exact refresh-rate match preferred), so the backend is
///   only ever asked for a mode the display lists. `Stretched` uses
///   [`Scaling::Stretched`], `BlackBars` [`Scaling::AspectCentered`]. The
///   config edit is last so a failed display change never rewrites game
///   files. Valorant uses the supported method only: desktop mode plus its
///   letterbox flag (off for `Stretched`, on for `BlackBars`).
pub fn plan_stretch(
    game: Game,
    preset: &StretchPreset,
    kind: StretchKind,
    native: DisplayMode,
    available: &[DisplayMode],
) -> Vec<StretchStep> {
    let wanted = DisplayMode {
        w: preset.w,
        h: preset.h,
        hz: native.hz,
    };
    if same_mode(&native, &wanted) {
        return Vec::new();
    }
    let listed = available
        .iter()
        .find(|m| **m == wanted)
        .or_else(|| available.iter().find(|m| same_mode(m, &wanted)));
    let Some(mode) = listed else {
        return vec![StretchStep::NeedsCustomResolution(preset.w, preset.h)];
    };
    let scaling = match kind {
        StretchKind::Stretched => Scaling::Stretched,
        StretchKind::BlackBars => Scaling::AspectCentered,
    };
    let mut steps = vec![
        StretchStep::SetMode(*mode),
        StretchStep::SetScaling(scaling),
    ];
    let fullscreen_mode = match game {
        Game::Fortnite => FORTNITE_FULLSCREEN,
        Game::Valorant => VALORANT_FULLSCREEN,
        // An added game's files are never edited: the screen changes, and
        // the size inside the game is set once in the game's own menu.
        Game::Custom(_) => return steps,
    };
    steps.push(StretchStep::EditConfig(
        game,
        ResolutionEdit {
            w: preset.w,
            h: preset.h,
            fullscreen_mode: Some(fullscreen_mode),
        },
        kind == StretchKind::BlackBars,
    ));
    steps
}

/// The steps that undo what `applied` did, in reverse order: scaling, then
/// mode. The config edit is not reverted (its `.p0und.bak` is the undo), and
/// steps that changed nothing contribute nothing.
pub fn restore_plan(applied: &[StretchStep]) -> Vec<StretchStep> {
    applied
        .iter()
        .rev()
        .filter_map(|s| match s {
            StretchStep::SetScaling(_) => Some(StretchStep::RestoreScaling),
            StretchStep::SetMode(_) => Some(StretchStep::RestoreMode),
            _ => None,
        })
        .collect()
}

/// Everything a stretch needs that is not journalled state. The Windows
/// implementation lives in the agent; tests script it.
pub trait StretchHost {
    /// Device name of the primary display (`\\.\DISPLAYn`).
    fn primary_device(&mut self) -> Result<String, String>;
    /// The display's native (registry) mode.
    fn native_mode(&mut self, device: &str) -> Result<DisplayMode, String>;
    /// Every mode the display lists.
    fn available_modes(&mut self, device: &str) -> Result<Vec<DisplayMode>, String>;
    /// Whether the NVIDIA driver can set (and read back) this display's
    /// scaling.
    fn nv_scaling_supported(&mut self, device: &str) -> bool;
    /// Whether the game is running now (by process name only).
    fn game_running(&mut self, game: Game) -> bool;
    /// The game's `GameUserSettings.ini`, if known.
    fn config_path(&mut self, game: Game) -> Option<PathBuf>;
}

/// Journal `tweak_id` of the display-mode entries.
pub const MODE_TWEAK_ID: &str = "stretch.display-mode";
/// Journal `tweak_id` of the driver-scaling entries.
pub const SCALING_TWEAK_ID: &str = "stretch.nv-scaling";

/// A non-fatal problem during [`StretchController::arm`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StretchWarning {
    /// The driver cannot scale this display: the mode was switched but no
    /// scaling was set. The UI shows the manual step: NVIDIA Control Panel,
    /// Adjust desktop size and position, "Perform scaling on: GPU", scaling
    /// mode "Full-screen".
    DriverScalingUnavailable { device: String },
}

/// What [`StretchController::arm`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArmReport {
    /// The display and the game config were changed.
    Applied {
        device: String,
        /// The mode switched to.
        mode: DisplayMode,
        /// The steps that ran, in order.
        steps: Vec<StretchStep>,
        warnings: Vec<StretchWarning>,
        /// Journal ids written, in order.
        journal_ids: Vec<u64>,
    },
    /// The native mode already is the preset; nothing was changed.
    NothingToDo,
    /// The mode is not offered; nothing was changed. The user must add a
    /// custom resolution of this size first.
    NeedsCustomResolution { w: u32, h: u32 },
}

/// Why [`StretchController::arm`] failed. Whatever was applied before the
/// failure has been reverted unless the error is [`RevertFailed`].
///
/// [`RevertFailed`]: StretchError::RevertFailed
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StretchError {
    /// Already armed for this game (with another preset or kind) or for
    /// another game. One stretched mode at a time.
    #[error("a stretched mode is already armed for {0:?}")]
    AlreadyArmed(Game),
    /// The game is running; its config cannot be edited and the display is
    /// not switched under it.
    #[error("{0:?} is running; close it first")]
    GameRunning(Game),
    #[error("the config file of {0:?} is not known")]
    NoConfigPath(Game),
    /// The host could not answer a query.
    #[error("display query failed: {0}")]
    Host(String),
    /// A journalled display change failed.
    #[error("display change failed: {0}")]
    Apply(String),
    #[error("game config: {0}")]
    Config(GameCfgError),
    /// `cause` happened and undoing the earlier steps failed too. The
    /// journal entries in `failed` stay pending; `on_game_stopped`,
    /// `disarm` and `SessionManager::recover` retry them.
    #[error("{cause}; and reverting the earlier steps failed: {failed:?}")]
    RevertFailed {
        cause: Box<StretchError>,
        failed: Vec<(u64, String)>,
    },
}

/// What [`StretchController::on_game_stopped`] / [`StretchController::disarm`]
/// did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreReport {
    /// Journal entries reverted.
    pub reverted: usize,
    /// Entries that could not be reverted (they stay pending).
    pub failed: Vec<(u64, String)>,
    /// The restore steps for what this controller had applied (empty when
    /// it was not armed for the game).
    pub plan: Vec<StretchStep>,
}

impl RestoreReport {
    pub fn is_clean(&self) -> bool {
        self.failed.is_empty()
    }
}

#[derive(Debug)]
struct Armed {
    game: Game,
    preset: StretchPreset,
    kind: StretchKind,
    since: Instant,
    report: ArmReport,
    /// The steps that ran (for [`restore_plan`]).
    steps: Vec<StretchStep>,
    /// The journal ids written by the arm, to tell from the journal whether
    /// the arm still stands (see [`StretchController::arm`]).
    ids: Vec<u64>,
}

impl Armed {
    /// How many of this arm's journal entries are still pending.
    fn pending<S: SystemState>(&self, engine: &Engine<'_, S>) -> usize {
        self.ids
            .iter()
            .filter(|id| engine.journal().entry(**id).is_some_and(|e| !e.reverted))
            .count()
    }
}

/// Applies a stretch before a game starts and undoes it when the game stops.
///
/// Holds no system state of its own: every call is handed the [`Engine`]
/// (and so the journal). It only remembers which game is armed, with what,
/// and since when; the journal is the source of truth for reverting.
pub struct StretchController<S: SystemState> {
    armed: Option<Armed>,
    _s: PhantomData<fn() -> S>,
}

impl<S: SystemState> Default for StretchController<S> {
    fn default() -> Self {
        Self::new()
    }
}

impl<S: SystemState> StretchController<S> {
    pub fn new() -> Self {
        StretchController {
            armed: None,
            _s: PhantomData,
        }
    }

    /// Stretch the primary display for `game`. Call BEFORE the game window
    /// exists (from a launcher trigger or an explicit "arm" action).
    ///
    /// - First the controller's record is reconciled with the journal, because
    ///   the session manager's orphan sweep (`on_stopped` of another game) or
    ///   "revert everything" can revert this controller's entries behind its
    ///   back. If none of the armed arm's entries is still pending the record
    ///   is dropped. If only SOME are pending (partial sweep) the rest are
    ///   reverted through the normal restore path ([`on_game_stopped`]) and
    ///   the record is dropped; if that revert fails the arm is kept and
    ///   refused with [`StretchError::RevertFailed`] (cause `AlreadyArmed`).
    /// - Still armed with the same game, preset and kind: no-op, the
    ///   earlier report is returned. Any other arm while armed:
    ///   [`StretchError::AlreadyArmed`].
    /// - Nothing is changed when the plan is empty ([`ArmReport::NothingToDo`])
    ///   or needs a custom resolution ([`ArmReport::NeedsCustomResolution`]).
    ///   "Empty" compares the preset with the display's native (registry) mode
    ///   as the host reports it, so a desktop that is currently in some other
    ///   temporary mode is not detected.
    /// - Refused up front (nothing changed) when the game is running, or,
    ///   for a plan that edits the game's config, when its config path is
    ///   unknown or not a file.
    /// - Then: mode, driver scaling (skipped with a warning when the driver
    ///   cannot scale), and the config edit LAST. Mode and scaling are
    ///   journalled as session entries before they are made. If any step
    ///   fails, the steps already applied are reverted newest first and the
    ///   error is returned; if that revert fails too, the error is
    ///   [`StretchError::RevertFailed`] and the entries stay pending.
    pub fn arm(
        &mut self,
        engine: &mut Engine<'_, S>,
        host: &mut dyn StretchHost,
        game: Game,
        preset: &StretchPreset,
        kind: StretchKind,
    ) -> Result<ArmReport, StretchError> {
        let state = self
            .armed
            .as_ref()
            .map(|a| (a.game, a.pending(engine), a.ids.len()));
        match state {
            Some((_, 0, _)) => self.armed = None,
            Some((armed_game, pending, total)) if pending < total => {
                let saved = self.armed.take();
                let r = self.on_game_stopped(engine, armed_game);
                if !r.is_clean() {
                    self.armed = saved;
                    return Err(StretchError::RevertFailed {
                        cause: Box::new(StretchError::AlreadyArmed(armed_game)),
                        failed: r.failed,
                    });
                }
            }
            _ => {}
        }
        if let Some(a) = &self.armed {
            return if a.game == game && a.preset == *preset && a.kind == kind {
                Ok(a.report.clone())
            } else {
                Err(StretchError::AlreadyArmed(a.game))
            };
        }

        let device = host.primary_device().map_err(StretchError::Host)?;
        let native = host.native_mode(&device).map_err(StretchError::Host)?;
        let available = host.available_modes(&device).map_err(StretchError::Host)?;
        let plan = plan_stretch(game, preset, kind, native, &available);
        match plan.as_slice() {
            [] => return Ok(ArmReport::NothingToDo),
            [StretchStep::NeedsCustomResolution(w, h)] => {
                return Ok(ArmReport::NeedsCustomResolution { w: *w, h: *h });
            }
            _ => {}
        }

        // Refuse before touching the display.
        if host.game_running(game) {
            return Err(StretchError::GameRunning(game));
        }
        // The config file is only needed when the plan edits it (an added
        // game's files are never edited).
        let edits_config = plan
            .iter()
            .any(|step| matches!(step, StretchStep::EditConfig(..)));
        let path = if edits_config {
            let path = host
                .config_path(game)
                .ok_or(StretchError::NoConfigPath(game))?;
            if !path.is_file() {
                return Err(StretchError::Config(GameCfgError::Io(format!(
                    "{} does not exist",
                    path.display()
                ))));
            }
            Some(path)
        } else {
            None
        };

        let scope = Scope::Session { game };
        let mut ids: Vec<u64> = Vec::new();
        let mut steps: Vec<StretchStep> = Vec::new();
        let mut warnings: Vec<StretchWarning> = Vec::new();
        let mut mode = native;
        for step in plan {
            let done = match &step {
                StretchStep::SetMode(m) => {
                    mode = *m;
                    let key = StateKey::DisplayMode {
                        device: device.clone(),
                    };
                    journal_apply(engine, MODE_TWEAK_ID, scope, &key, &m.to_text(), &mut ids)
                        .map(|()| true)
                }
                StretchStep::SetScaling(s) => {
                    if host.nv_scaling_supported(&device) {
                        let key = StateKey::NvScaling {
                            device: device.clone(),
                        };
                        let value = nv_scaling_for(*s).to_raw().to_string();
                        journal_apply(engine, SCALING_TWEAK_ID, scope, &key, &value, &mut ids)
                            .map(|()| true)
                    } else {
                        warnings.push(StretchWarning::DriverScalingUnavailable {
                            device: device.clone(),
                        });
                        Ok(false)
                    }
                }
                StretchStep::EditConfig(g, edit, letterbox) => {
                    match &path {
                        Some(path) => edit_config(host, path, *g, edit, *letterbox).map(|()| true),
                        // Unreachable: a plan with this step had its path
                        // checked above.
                        None => Err(StretchError::NoConfigPath(*g)),
                    }
                }
                // Never planned; nothing to run.
                StretchStep::RestoreMode
                | StretchStep::RestoreScaling
                | StretchStep::NeedsCustomResolution(..) => Ok(false),
            };
            match done {
                Ok(true) => steps.push(step),
                Ok(false) => {}
                Err(cause) => return Err(rollback(engine, &ids, cause)),
            }
        }

        let report = ArmReport::Applied {
            device,
            mode,
            steps: steps.clone(),
            warnings,
            journal_ids: ids.clone(),
        };
        self.armed = Some(Armed {
            game,
            preset: *preset,
            kind,
            since: Instant::now(),
            report: report.clone(),
            steps,
            ids,
        });
        Ok(report)
    }

    /// The game stopped: revert this controller's journal entries for it,
    /// scaling before mode (newest first), and forget the arm.
    ///
    /// Works from the journal, not from memory, so it also finishes entries
    /// left by a failed rollback or an earlier failed stop. Never stops at a
    /// failure: every revert is tried and the failures are reported (those
    /// entries stay pending). Entries of other games, and of other tweaks,
    /// are never touched.
    pub fn on_game_stopped(&mut self, engine: &mut Engine<'_, S>, game: Game) -> RestoreReport {
        let plan = match &self.armed {
            Some(a) if a.game == game => restore_plan(&a.steps),
            _ => Vec::new(),
        };
        if self.armed.as_ref().is_some_and(|a| a.game == game) {
            self.armed = None;
        }
        let r = engine.revert_where(|e| {
            (e.tweak_id == MODE_TWEAK_ID || e.tweak_id == SCALING_TWEAK_ID)
                && e.scope == Scope::Session { game }
        });
        RestoreReport {
            reverted: r.reverted,
            failed: r.failed,
            plan,
        }
    }

    /// Cancel an arm whose game never started (the caller owns the timeout,
    /// see [`armed_since`](Self::armed_since)). Same as
    /// [`on_game_stopped`](Self::on_game_stopped).
    pub fn disarm(&mut self, engine: &mut Engine<'_, S>, game: Game) -> RestoreReport {
        self.on_game_stopped(engine, game)
    }

    /// Whether a stretch is armed for `game`: the controller's record says
    /// so AND at least one of its journal entries is still pending. Reads
    /// the journal through `engine`, so a sweep by the session manager is
    /// seen immediately.
    pub fn is_armed(&self, engine: &Engine<'_, S>, game: Game) -> bool {
        self.live(engine, game).is_some()
    }

    /// When the arm for `game` was made, if it is still armed (see
    /// [`is_armed`](Self::is_armed)); for the caller's timeout.
    pub fn armed_since(&self, engine: &Engine<'_, S>, game: Game) -> Option<Instant> {
        self.live(engine, game).map(|a| a.since)
    }

    fn live(&self, engine: &Engine<'_, S>, game: Game) -> Option<&Armed> {
        self.armed
            .as_ref()
            .filter(|a| a.game == game && a.pending(engine) > 0)
    }
}

/// Journal and apply one value; every id journalled (even by a failed
/// write) is pushed to `ids` so a rollback can revert it.
fn journal_apply<S: SystemState>(
    engine: &mut Engine<'_, S>,
    tweak_id: &str,
    scope: Scope,
    key: &StateKey,
    value: &str,
    ids: &mut Vec<u64>,
) -> Result<(), StretchError> {
    match engine.apply_value(tweak_id, scope, key, value, None) {
        Ok(id) => {
            ids.push(id);
            Ok(())
        }
        Err(EngineError::Write { applied, source }) => {
            ids.extend(applied);
            Err(StretchError::Apply(source.to_string()))
        }
        Err(e) => Err(StretchError::Apply(e.to_string())),
    }
}

/// The config edit of `path` (the file `arm` checked), with the host's
/// current view of whether the game runs.
fn edit_config(
    host: &mut dyn StretchHost,
    path: &Path,
    game: Game,
    edit: &ResolutionEdit,
    letterbox: bool,
) -> Result<(), StretchError> {
    let running = host.game_running(game);
    edit_and_write(path, game, edit, letterbox, running)
        .map(|_| ())
        .map_err(|e| match e {
            GameCfgError::GameRunning => StretchError::GameRunning(game),
            other => StretchError::Config(other),
        })
}

/// Revert `ids` newest first after `cause`. `cause` is returned as is when
/// the revert is clean, else wrapped with what could not be reverted.
fn rollback<S: SystemState>(
    engine: &mut Engine<'_, S>,
    ids: &[u64],
    cause: StretchError,
) -> StretchError {
    if ids.is_empty() {
        return cause;
    }
    let report = engine.revert_where(|e| ids.contains(&e.id));
    if report.failed.is_empty() {
        cause
    } else {
        StretchError::RevertFailed {
            cause: Box::new(cause),
            failed: report.failed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(w: u32, h: u32, hz: u32) -> DisplayMode {
        DisplayMode { w, h, hz }
    }

    const NATIVE: DisplayMode = DisplayMode {
        w: 1920,
        h: 1080,
        hz: 200,
    };

    /// Native plus every preset at 200 Hz.
    fn all_modes() -> Vec<DisplayMode> {
        let mut v = vec![NATIVE];
        v.extend(PRESETS.iter().map(|p| m(p.w, p.h, 200)));
        v
    }

    fn is_disable_step(step: &StretchStep) -> bool {
        // Exhaustive on purpose: adding a variant forces a decision here.
        match step {
            StretchStep::SetMode(_)
            | StretchStep::SetScaling(_)
            | StretchStep::EditConfig(..)
            | StretchStep::RestoreMode
            | StretchStep::RestoreScaling
            | StretchStep::NeedsCustomResolution(..) => false,
        }
    }

    #[test]
    fn presets_are_the_seven_from_the_brief() {
        let got: Vec<(&str, u32, u32)> = PRESETS.iter().map(|p| (p.id, p.w, p.h)).collect();
        assert_eq!(
            got,
            vec![
                ("1280x960", 1280, 960),
                ("1440x1080", 1440, 1080),
                ("1024x768", 1024, 768),
                ("1280x1024", 1280, 1024),
                ("1680x1050", 1680, 1050),
                ("1750x1080", 1750, 1080),
                ("1650x1080", 1650, 1080),
            ]
        );
        for p in PRESETS {
            assert_eq!(p.id, format!("{}x{}", p.w, p.h));
            assert_eq!(preset_by_id(p.id), Some(p));
        }
        assert_eq!(preset_by_id("1920x1080"), None);
        assert_eq!(preset_by_id(""), None);
    }

    #[test]
    fn every_preset_kind_game_plan_is_mode_scaling_config() {
        for p in &PRESETS {
            for kind in [StretchKind::Stretched, StretchKind::BlackBars] {
                let scaling = match kind {
                    StretchKind::Stretched => Scaling::Stretched,
                    StretchKind::BlackBars => Scaling::AspectCentered,
                };
                let letterbox = kind == StretchKind::BlackBars;
                for (game, fs) in [(Game::Fortnite, 0u8), (Game::Valorant, 1u8)] {
                    let plan = plan_stretch(game, p, kind, NATIVE, &all_modes());
                    let want = vec![
                        StretchStep::SetMode(m(p.w, p.h, 200)),
                        StretchStep::SetScaling(scaling),
                        StretchStep::EditConfig(
                            game,
                            ResolutionEdit {
                                w: p.w,
                                h: p.h,
                                fullscreen_mode: Some(fs),
                            },
                            letterbox,
                        ),
                    ];
                    assert_eq!(plan, want, "{} {kind:?} {game:?}", p.id);
                }
            }
        }
    }

    #[test]
    fn plans_never_contain_restore_or_disable_steps() {
        for p in &PRESETS {
            for kind in [StretchKind::Stretched, StretchKind::BlackBars] {
                for game in [Game::Fortnite, Game::Valorant] {
                    for step in plan_stretch(game, p, kind, NATIVE, &all_modes()) {
                        assert!(!is_disable_step(&step), "{step:?}");
                        assert!(!matches!(
                            step,
                            StretchStep::RestoreMode | StretchStep::RestoreScaling
                        ));
                    }
                }
            }
        }
    }

    #[test]
    fn config_edit_is_the_last_step() {
        for p in &PRESETS {
            let plan = plan_stretch(
                Game::Valorant,
                p,
                StretchKind::Stretched,
                NATIVE,
                &all_modes(),
            );
            assert!(matches!(plan.last(), Some(StretchStep::EditConfig(..))));
            assert!(matches!(plan.first(), Some(StretchStep::SetMode(_))));
        }
    }

    #[test]
    fn stretched_and_black_bars_choose_different_scaling() {
        let p = preset_by_id("1440x1080").unwrap();
        let find = |kind| {
            plan_stretch(Game::Fortnite, &p, kind, NATIVE, &all_modes())
                .into_iter()
                .find_map(|s| match s {
                    StretchStep::SetScaling(sc) => Some(sc),
                    _ => None,
                })
        };
        assert_eq!(find(StretchKind::Stretched), Some(Scaling::Stretched));
        assert_eq!(find(StretchKind::BlackBars), Some(Scaling::AspectCentered));
    }

    #[test]
    fn valorant_letterbox_follows_the_kind_and_fortnite_ignores_it() {
        let p = preset_by_id("1280x960").unwrap();
        for (kind, want) in [
            (StretchKind::Stretched, false),
            (StretchKind::BlackBars, true),
        ] {
            let plan = plan_stretch(Game::Valorant, &p, kind, NATIVE, &all_modes());
            let Some(StretchStep::EditConfig(Game::Valorant, edit, lb)) = plan.last() else {
                panic!("{plan:?}");
            };
            assert_eq!(*lb, want);
            assert_eq!(edit.fullscreen_mode, Some(1));
        }
        let plan = plan_stretch(
            Game::Fortnite,
            &p,
            StretchKind::Stretched,
            NATIVE,
            &all_modes(),
        );
        let Some(StretchStep::EditConfig(Game::Fortnite, edit, _)) = plan.last() else {
            panic!("{plan:?}");
        };
        // Exclusive fullscreen is what stretching needs in Fortnite.
        assert_eq!(edit.fullscreen_mode, Some(0));
    }

    #[test]
    fn an_unlisted_mode_asks_for_a_custom_resolution_only() {
        for p in &PRESETS {
            for game in [Game::Fortnite, Game::Valorant] {
                let plan = plan_stretch(game, p, StretchKind::Stretched, NATIVE, &[NATIVE]);
                assert_eq!(
                    plan,
                    vec![StretchStep::NeedsCustomResolution(p.w, p.h)],
                    "{}",
                    p.id
                );
            }
        }
        // Empty available list: same answer.
        let p = preset_by_id("1024x768").unwrap();
        assert_eq!(
            plan_stretch(Game::Fortnite, &p, StretchKind::BlackBars, NATIVE, &[]),
            vec![StretchStep::NeedsCustomResolution(1024, 768)]
        );
    }

    #[test]
    fn the_1750_mode_at_200_hz_is_asked_for_only_when_absent() {
        let p = preset_by_id("1750x1080").unwrap();
        let ask = vec![StretchStep::NeedsCustomResolution(1750, 1080)];
        // Absent.
        assert_eq!(
            plan_stretch(
                Game::Fortnite,
                &p,
                StretchKind::Stretched,
                NATIVE,
                &[NATIVE, m(1440, 1080, 200)]
            ),
            ask
        );
        // Present at other refresh rates only: still absent.
        assert_eq!(
            plan_stretch(
                Game::Fortnite,
                &p,
                StretchKind::Stretched,
                NATIVE,
                &[NATIVE, m(1750, 1080, 144), m(1750, 1080, 60)]
            ),
            ask
        );
        // Present at 200: a real plan.
        let plan = plan_stretch(
            Game::Fortnite,
            &p,
            StretchKind::Stretched,
            NATIVE,
            &[NATIVE, m(1750, 1080, 200)],
        );
        assert_eq!(plan.len(), 3);
        assert_eq!(plan[0], StretchStep::SetMode(m(1750, 1080, 200)));
    }

    #[test]
    fn a_mode_within_one_hz_counts_as_listed_and_the_listed_mode_is_used() {
        let p = preset_by_id("1440x1080").unwrap();
        let plan = plan_stretch(
            Game::Fortnite,
            &p,
            StretchKind::Stretched,
            NATIVE,
            &[NATIVE, m(1440, 1080, 199)],
        );
        assert_eq!(plan[0], StretchStep::SetMode(m(1440, 1080, 199)));
        // An exact match wins over a near one.
        let plan = plan_stretch(
            Game::Fortnite,
            &p,
            StretchKind::Stretched,
            NATIVE,
            &[NATIVE, m(1440, 1080, 199), m(1440, 1080, 200)],
        );
        assert_eq!(plan[0], StretchStep::SetMode(m(1440, 1080, 200)));
    }

    #[test]
    fn native_matching_the_preset_gives_an_empty_plan() {
        for p in &PRESETS {
            for kind in [StretchKind::Stretched, StretchKind::BlackBars] {
                for game in [Game::Fortnite, Game::Valorant] {
                    for hz in [200, 199, 201] {
                        let native = m(p.w, p.h, hz);
                        let plan = plan_stretch(game, p, kind, native, &[native]);
                        assert!(plan.is_empty(), "{} {hz}: {plan:?}", p.id);
                    }
                }
            }
        }
    }

    #[test]
    fn restore_plan_is_scaling_then_mode_for_every_preset() {
        for p in &PRESETS {
            for kind in [StretchKind::Stretched, StretchKind::BlackBars] {
                for game in [Game::Fortnite, Game::Valorant] {
                    let plan = plan_stretch(game, p, kind, NATIVE, &all_modes());
                    let restore = restore_plan(&plan);
                    assert_eq!(
                        restore,
                        vec![StretchStep::RestoreScaling, StretchStep::RestoreMode],
                        "{}",
                        p.id
                    );
                    assert_eq!(restore.last(), Some(&StretchStep::RestoreMode));
                    // The config edit is never reverted.
                    assert!(!restore
                        .iter()
                        .any(|s| matches!(s, StretchStep::EditConfig(..))));
                }
            }
        }
    }

    #[test]
    fn restore_plan_handles_partial_and_empty_applications() {
        assert!(restore_plan(&[]).is_empty());
        assert_eq!(
            restore_plan(&[StretchStep::SetMode(m(1440, 1080, 200))]),
            vec![StretchStep::RestoreMode]
        );
        assert!(restore_plan(&[StretchStep::NeedsCustomResolution(1, 2)]).is_empty());
    }

    #[test]
    fn scaling_maps_to_the_nvidia_values() {
        assert_eq!(
            nv_scaling_for(Scaling::Stretched),
            NvScaling::GpuScalingToNative
        );
        assert_eq!(nv_scaling_for(Scaling::Stretched).to_raw(), 2);
        assert_eq!(
            nv_scaling_for(Scaling::AspectCentered),
            NvScaling::GpuScalingToAspectScanoutToNative
        );
        assert_eq!(nv_scaling_for(Scaling::AspectCentered).to_raw(), 5);
        assert_eq!(
            nv_scaling_for(Scaling::Centered),
            NvScaling::GpuScanoutToNative
        );
        assert_eq!(nv_scaling_for(Scaling::Identity), NvScaling::Default);
    }
}

/// Where to switch on GPU scaling when the app cannot do it itself, for
/// whichever graphics card the PC has.
pub fn scaling_hint() -> &'static str {
    "in your graphics settings set scaling to full-screen, done by the graphics card \
     (NVIDIA Control Panel: Adjust desktop size and position; AMD Software: Display, GPU Scaling; \
     Intel Graphics Command Center: Display, Scale)"
}

/// Where to add a resolution the display does not offer.
pub fn custom_resolution_hint() -> &'static str {
    "add it as a custom resolution in your graphics settings \
     (NVIDIA Control Panel: Change resolution, Customize; AMD Software: Display, Custom Resolutions; \
     Intel Graphics Command Center: Display, Custom Resolutions)"
}

#[cfg(test)]
mod hint_tests {
    use super::*;

    #[test]
    fn the_hints_do_not_assume_one_make_of_graphics_card() {
        for hint in [scaling_hint(), custom_resolution_hint()] {
            assert!(hint.contains("graphics"), "{hint}");
            for make in ["NVIDIA", "AMD", "Intel"] {
                assert!(
                    hint.contains(make),
                    "{hint} does not say where to look on {make}"
                );
            }
        }
    }
}
