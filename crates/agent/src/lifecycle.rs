//! Session lifecycle: what happens to every controller when a game starts,
//! when the process list is polled, when the foreground window changes and
//! when a game stops. The agent loop in `lib.rs` delegates here.
//!
//! The controllers (dev mode, background demotion, stretch, vibrance) and the
//! applier are injected through [`AgentParts`], every host behind a trait, so
//! the whole lifecycle runs against fakes. Nothing here opens a handle to
//! any process: game and launcher detection are by process NAME in the list
//! the agent already reads.
//!
//! # Order of events
//!
//! Poll (one process list, event driven by the poll deadline only; no timer
//! of its own):
//!
//! 1. the game tracker turns the list into `Started` / `Stopped` events;
//! 2. an armed stretch whose game never started within the arm timeout is
//!    disarmed ([`AgentParts::stretch_arm_timeout`]);
//! 3. a launch-only process that newly appeared (`launcher_images`: only
//!    `VALORANT.exe`; the all-day Epic and Riot launchers and Fortnite's stub
//!    are NOT triggers, and Fortnite's stretch is armed only by an explicit
//!    request) arms the stretch of its game (when the profile has a stretch
//!    choice, no game runs and the game is not already in the list), so the
//!    mode is set before the game window exists. A stub that stays running
//!    past the arm timeout is disarmed and does not arm again;
//! 4. `Started`: activate the game, apply the profile through the applier,
//!    note a missing stretch, start dev mode and demotion with the current
//!    list, re-check the last foreground window for vibrance;
//! 5. `Stopped`: dev mode (final sweep with the CURRENT list, then restore),
//!    demotion (one last tick, then restore), stretch, the session manager's
//!    revert, and last the vibrance resync, so a game still in front keeps
//!    its level;
//! 6. tick: dev mode and demotion re-sweep while a game is active; vibrance
//!    is re-synced with the journal (a stretch or vibrance entry reverted
//!    behind the controller's back by another game's stop is noticed).
//!
//! # Stretch on `Started`
//!
//! A stretch is NOT armed when the game starts. `StretchController::arm`
//! refuses a running game on purpose (its config cannot be edited and the
//! display must not be switched under it), and Valorant's supported method
//! needs the mode set before its window exists. If the profile asks for a
//! stretch and none is armed at `Started` (the launcher was not seen, or the
//! agent started late) a warning is logged and nothing is changed.
//!
//! # Agent restarted while a game runs
//!
//! Startup recovery reverts the stretch under the running game (the display
//! returns to its native mode) and it is not re-armed for that session. Dev
//! mode and demotion re-attach at the first poll (the fresh tracker emits
//! `Started`), vibrance at the next foreground event.

use std::sync::Arc;
use std::time::{Duration, Instant};

use p0und_core::demote::{
    DemoteConfig, DemoteController, DemoteEvent, DemoteReport, DEMOTE_TWEAK_ID,
};
use p0und_core::devctl::{DevController, DevEvent, DevHost, DevReport};
use p0und_core::devmode::{DevLimits, DevModeConfig, ProcInfo};
use p0und_core::engine::RevertReport;
use p0und_core::game::Game;
use p0und_core::hw::HardwareReport;
use p0und_core::journal::Scope;
use p0und_core::procsettings::ProcKey;
use p0und_core::session::{GameEvent, GameTracker, SessionManager};
use p0und_core::state::SystemState;
use p0und_core::stretch::{
    preset_by_id, ArmReport, StretchChoice, StretchController, StretchHost, StretchKind,
    StretchWarning,
};
use p0und_core::tweak::TweakSpec;
use p0und_core::verdicts::VerdictStore;
use p0und_core::vibrance::{
    foreground_game, VibranceController, VibranceDevice, VibranceReport, VibranceSaved,
};

use crate::applier::{
    Applier, ApplyMode, ApplyOutcome, CatalogueInputs, DrsBackup, DrsTarget, Elevation,
    NoDrsBackup, NoDrsTarget, NoNotifier, NoPowerSchemes, NotElevated, PowerSchemes,
    SettingsNotifier, SlowJob, HW_PENDING,
};
use crate::launchers::LauncherWatch;

/// A stretch armed by a launcher is disarmed when the game has not started
/// after this long.
pub const DEFAULT_ARM_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// A test tweak (an A/B test) is reverted by the agent when its client has
/// not reverted it after this long.
pub const DEFAULT_TEST_DEADLINE: Duration = Duration::from_secs(15 * 60);

/// A vibrance preview ends by itself when it is not refreshed within this
/// long.
pub const DEFAULT_PREVIEW_TIMEOUT: Duration = Duration::from_secs(30);

/// The agent's clock for the deadlines of previews and test tweaks (a fake
/// one in tests). Elapsed-time checks inside the controllers use their own.
pub type Clock = Arc<dyn Fn() -> Instant + Send + Sync>;

/// At most this many notes are kept in memory ([`crate::Agent::notices`]).
pub const MAX_NOTICES: usize = 256;

/// The vibrance controller's device and starting data.
pub struct VibrancePart {
    pub device: Box<dyn VibranceDevice + Send>,
    /// Windows device name of the gaming display (`\\.\DISPLAYn`), the
    /// `display` of the journalled `StateKey::Vibrance`.
    pub display: String,
    /// Saved percentages per game (loaded from the settings file).
    pub saved: VibranceSaved,
}

/// Everything the lifecycle needs besides the system, journal and profiles.
/// Every host is injected; the defaults do nothing (no controller), so an
/// agent built from `AgentParts::default()` behaves as the plain
/// profile-applying agent did.
pub struct AgentParts {
    /// Dev mode host; `None` disables dev mode.
    pub dev_host: Option<Box<dyn DevHost + Send>>,
    pub dev_config: DevModeConfig,
    /// Host for background-app demotion (the same host type as dev mode; its
    /// caps methods are unused); `None` disables demotion.
    pub demote_host: Option<Box<dyn DevHost + Send>>,
    pub demote_config: DemoteConfig,
    /// Display/config host for the stretch; `None` disables it.
    pub stretch_host: Option<Box<dyn StretchHost + Send>>,
    /// Vibrance device; `None` disables vibrance.
    pub vibrance: Option<VibrancePart>,
    pub drs: Box<dyn DrsBackup>,
    /// Finds the driver profile that owns a game's executable.
    pub drs_target: Box<dyn DrsTarget>,
    pub power: Box<dyn PowerSchemes>,
    pub notifier: Box<dyn SettingsNotifier>,
    pub elevation: Box<dyn Elevation>,
    /// Machine facts the catalogue is built from; `None` means only the
    /// specs injected through `AgentDeps::specs` exist.
    pub catalogue: Option<CatalogueInputs>,
    /// The hardware report taken once at startup (never re-run in the loop).
    pub hardware: Option<HardwareReport>,
    /// Bench verdicts, only used to note when a listed tweak has a verdict
    /// other than "kept".
    pub verdicts: Option<VerdictStore>,
    /// The agent's own process id, never touched by dev mode.
    pub own_pid: u32,
    /// How long a launcher-armed stretch waits for its game.
    pub stretch_arm_timeout: Duration,
    /// Queue slow tweaks (services, power, driver, adapter) and run one per
    /// loop round instead of inside the poll (see the crate docs). Off by
    /// default so a poll applies everything before it returns.
    pub defer_slow: bool,
    pub clock: Clock,
    pub test_deadline: Duration,
    pub preview_timeout: Duration,
}

impl Default for AgentParts {
    fn default() -> Self {
        AgentParts {
            dev_host: None,
            dev_config: DevModeConfig::default(),
            demote_host: None,
            demote_config: DemoteConfig::default(),
            stretch_host: None,
            vibrance: None,
            drs: Box::new(NoDrsBackup),
            drs_target: Box::new(NoDrsTarget),
            power: Box::new(NoPowerSchemes),
            notifier: Box::new(NoNotifier),
            elevation: Box::new(NotElevated),
            catalogue: None,
            hardware: None,
            verdicts: None,
            own_pid: std::process::id(),
            stretch_arm_timeout: DEFAULT_ARM_TIMEOUT,
            defer_slow: false,
            clock: Arc::new(Instant::now),
            test_deadline: DEFAULT_TEST_DEADLINE,
            preview_timeout: DEFAULT_PREVIEW_TIMEOUT,
        }
    }
}

impl AgentParts {
    /// Load `devmode.toml` and `demote.toml` from the settings directory
    /// (a missing file is the default). A malformed file is an error that
    /// names it; nothing is changed then.
    pub fn load_configs(&mut self, dir: &std::path::Path) -> std::io::Result<()> {
        let dev = DevModeConfig::load(dir)?;
        let demote = DemoteConfig::load(dir)?;
        self.dev_config = dev;
        self.demote_config = demote;
        Ok(())
    }
}

/// Forwards [`DevHost`] to a boxed host.
pub(crate) struct DynDevHost(Box<dyn DevHost + Send>);

impl DevHost for DynDevHost {
    fn identify(&mut self, p: &ProcInfo) -> Result<ProcKey, String> {
        self.0.identify(p)
    }
    fn allowed_affinity(&mut self, k: &ProcKey) -> Result<u64, String> {
        self.0.allowed_affinity(k)
    }
    fn caps_assign(&mut self, k: &ProcKey) -> Result<(), String> {
        self.0.caps_assign(k)
    }
    fn caps_apply(&mut self, l: &DevLimits) -> Result<Vec<String>, String> {
        self.0.caps_apply(l)
    }
    fn caps_lift(&mut self) -> Result<(), String> {
        self.0.caps_lift()
    }
}

/// Forwards [`VibranceDevice`] to a boxed device.
pub(crate) struct DynVibrance(Box<dyn VibranceDevice + Send>);

impl VibranceDevice for DynVibrance {
    fn get(&self) -> Result<i32, String> {
        self.0.get()
    }
    fn set(&mut self, level: i32) -> Result<(), String> {
        self.0.set(level)
    }
    fn range(&self) -> (i32, i32) {
        self.0.range()
    }
    fn default_level(&self) -> i32 {
        self.0.default_level()
    }
}

/// The controllers and per-session state. Owned by the agent next to the
/// session manager; every method is handed the manager.
pub(crate) struct Lifecycle<S: SystemState> {
    pub(crate) applier: Applier,
    dev: Option<DevController<DynDevHost>>,
    dev_cfg: DevModeConfig,
    demote: Option<DemoteController<DynDevHost>>,
    demote_cfg: DemoteConfig,
    stretch: StretchController<S>,
    stretch_host: Option<Box<dyn StretchHost + Send>>,
    vibrance: Option<VibranceController<DynVibrance>>,
    /// Set by the panic button: the tick does not re-apply vibrance until the
    /// next foreground change or game start.
    vibrance_paused: bool,
    last_vibrance_error: Option<String>,
    launchers: LauncherWatch,
    own_pid: u32,
    arm_timeout: Duration,
    /// The last process list (for foreground lookups between polls).
    procs: Vec<ProcInfo>,
    last_fg_pid: Option<u32>,
    notes: Vec<String>,
    defer_slow: bool,
    /// Slow tweaks of the running game(s), waiting for their turn.
    slow: Vec<SlowJob>,
    /// Tweaks of running games skipped only because the hardware report had
    /// not arrived; retried when it does.
    hw_wait: Vec<(Scope, String)>,
    /// Games in the last process list (by name).
    running: Vec<Game>,
    pub(crate) clock: Clock,
    pub(crate) test_deadline: Duration,
    pub(crate) preview_timeout: Duration,
}

impl<S: SystemState> Lifecycle<S> {
    /// Build from the injected parts; also returns the initial spec list
    /// (catalogue plus `extra`) for the session manager.
    pub(crate) fn new(parts: AgentParts, extra: Vec<TweakSpec>) -> (Lifecycle<S>, Vec<TweakSpec>) {
        let applier = Applier::new(
            parts.power,
            parts.notifier,
            parts.elevation,
            parts.drs,
            parts.drs_target,
            parts.hardware,
            parts.catalogue,
            extra,
            parts.verdicts,
        );
        let specs = applier.specs();
        let vibrance = parts.vibrance.map(|v| {
            let mut c = VibranceController::new(DynVibrance(v.device), v.display);
            c.load_saved(v.saved);
            c
        });
        let life = Lifecycle {
            applier,
            dev: parts.dev_host.map(|h| DevController::new(DynDevHost(h))),
            dev_cfg: parts.dev_config,
            demote: parts
                .demote_host
                .map(|h| DemoteController::new(DynDevHost(h))),
            demote_cfg: parts.demote_config,
            stretch: StretchController::new(),
            stretch_host: parts.stretch_host,
            vibrance,
            vibrance_paused: false,
            last_vibrance_error: None,
            launchers: LauncherWatch::new(),
            own_pid: parts.own_pid,
            arm_timeout: parts.stretch_arm_timeout,
            procs: Vec::new(),
            last_fg_pid: None,
            notes: Vec::new(),
            defer_slow: parts.defer_slow,
            slow: Vec::new(),
            hw_wait: Vec::new(),
            running: Vec::new(),
            clock: parts.clock,
            test_deadline: parts.test_deadline,
            preview_timeout: parts.preview_timeout,
        };
        (life, specs)
    }

    /// Drain the notes made since the last call.
    pub(crate) fn take_notes(&mut self) -> Vec<String> {
        std::mem::take(&mut self.notes)
    }

    pub(crate) fn has_vibrance(&self) -> bool {
        self.vibrance.is_some()
    }

    pub(crate) fn has_dev(&self) -> bool {
        self.dev.is_some()
    }

    pub(crate) fn has_stretch(&self) -> bool {
        self.stretch_host.is_some()
    }

    pub(crate) fn is_elevated(&self) -> bool {
        self.applier.is_elevated()
    }

    pub(crate) fn inputs(&self) -> Option<&CatalogueInputs> {
        self.applier.inputs()
    }

    /// Whether `g` was in the last process list (by name).
    pub(crate) fn game_running(&self, g: Game) -> bool {
        self.running.contains(&g)
    }

    /// Slow tweaks still waiting for their turn.
    pub(crate) fn has_slow_work(&self) -> bool {
        !self.slow.is_empty()
    }

    pub(crate) fn slow_pending(&self) -> usize {
        self.slow.len()
    }

    /// The hardware report and catalogue inputs arrived from the startup
    /// worker: rebuild the catalogue.
    pub(crate) fn set_machine(
        &mut self,
        sm: &mut SessionManager<S>,
        hardware: Option<HardwareReport>,
        inputs: Option<CatalogueInputs>,
    ) {
        let specs = self.applier.set_machine(hardware, inputs);
        sm.set_specs(specs);
        self.notes
            .push("hardware detected; the tweak catalogue was built for this PC".to_string());
        // Tweaks that only waited for the report get their turn now.
        for (scope, id) in std::mem::take(&mut self.hw_wait) {
            let Scope::Session { game } = scope else {
                continue;
            };
            if !sm.active_games().contains(&game) {
                continue;
            }
            let defer = self.defer_slow.then_some(&mut self.slow);
            self.applier.apply_scoped(
                sm,
                scope,
                std::slice::from_ref(&id),
                ApplyMode::Auto,
                defer,
                &mut self.notes,
            );
        }
    }

    /// The startup hardware detection failed.
    pub(crate) fn set_machine_failed(&mut self, why: String) {
        self.notes.push(format!(
            "hardware detection failed ({why}); tweaks that need hardware facts stay off"
        ));
        self.hw_wait.clear();
        self.applier.set_machine_failed(why);
    }

    pub(crate) fn hardware(&self) -> Option<&HardwareReport> {
        self.applier.hardware()
    }

    pub(crate) fn hardware_ready(&self) -> bool {
        self.applier.hardware_ready()
    }

    pub(crate) fn hardware_error(&self) -> Option<&str> {
        self.applier.hardware_error()
    }

    /// Whether a slow job for `id` is waiting.
    pub(crate) fn slow_has(&self, id: &str) -> bool {
        self.slow.iter().any(|j| j.tweak_id == id)
    }

    /// Vibrance is configured and its last call worked.
    pub(crate) fn vibrance_working(&self) -> bool {
        self.vibrance.is_some() && self.last_vibrance_error.is_none()
    }

    fn remember_hw_skips(&mut self, scope: Scope, out: &ApplyOutcome) {
        for (id, why) in &out.skipped {
            if why == HW_PENDING && !self.hw_wait.iter().any(|(s, i)| *s == scope && i == id) {
                self.hw_wait.push((scope, id.clone()));
            }
        }
    }

    /// Run the next waiting slow tweak, if its game is still active. One per
    /// call: the loop checks events and the poll deadline in between.
    pub(crate) fn step_slow(&mut self, sm: &mut SessionManager<S>) -> Option<ApplyOutcome> {
        if self.slow.is_empty() {
            return None;
        }
        let job = self.slow.remove(0);
        if let Scope::Session { game } = job.scope {
            if !sm.active_games().contains(&game) {
                self.notes.push(format!(
                    "{}: tweak {} dropped: the game is no longer running",
                    game.id(),
                    job.tweak_id
                ));
                return Some(ApplyOutcome::default());
            }
        }
        let out = self.applier.run_job(sm, &job, &mut self.notes);
        self.remember_hw_skips(job.scope, &out);
        Some(out)
    }

    /// Drop the waiting slow tweaks of `game` (all when `None`).
    pub(crate) fn clear_slow(&mut self, game: Option<Game>) {
        match game {
            None => self.slow.clear(),
            Some(g) => self
                .slow
                .retain(|j| j.scope != (Scope::Session { game: g })),
        }
    }

    /// Apply `ids` on an explicit request, never deferred.
    pub(crate) fn apply_explicit(
        &mut self,
        sm: &mut SessionManager<S>,
        scope: Scope,
        ids: &[String],
    ) -> ApplyOutcome {
        self.applier
            .apply_scoped(sm, scope, ids, ApplyMode::Explicit, None, &mut self.notes)
    }

    /// Apply `ids` as a test tweak: the automatic rules (per-session,
    /// no restart) hold.
    pub(crate) fn apply_auto(
        &mut self,
        sm: &mut SessionManager<S>,
        game: Game,
        ids: &[String],
    ) -> ApplyOutcome {
        self.applier.apply_scoped(
            sm,
            Scope::Session { game },
            ids,
            ApplyMode::Auto,
            None,
            &mut self.notes,
        )
    }

    pub(crate) fn push_note(&mut self, s: String) {
        self.notes.push(s);
    }

    pub(crate) fn set_saved(
        &mut self,
        sm: &mut SessionManager<S>,
        game: Game,
        percent: Option<u8>,
    ) -> Result<(), String> {
        let Some(v) = self.vibrance.as_mut() else {
            return Err("vibrance is not available on this PC".to_string());
        };
        let r = match percent {
            Some(p) => v.set_saved(&mut sm.engine(), game, p),
            None => v.clear_saved(&mut sm.engine(), game),
        };
        if r.errors.is_empty() {
            self.last_vibrance_error = None;
            Ok(())
        } else {
            Err(r.errors.join("; "))
        }
    }

    pub(crate) fn is_stretch_armed(&self, sm: &mut SessionManager<S>, game: Game) -> bool {
        let e = sm.engine();
        self.stretch.is_armed(&e, game)
    }

    pub(crate) fn dev_config(&self) -> &DevModeConfig {
        &self.dev_cfg
    }

    // ------------------------------------------------------------ reverting

    /// Run a session-manager revert and, if it changed the pointer tweak,
    /// tell the running session. `recover`, `on_stopped` and
    /// `revert_everything` all go through here.
    pub(crate) fn revert_notify(
        &mut self,
        sm: &mut SessionManager<S>,
        f: impl FnOnce(&mut SessionManager<S>) -> RevertReport,
    ) -> RevertReport {
        let had_mouse = Applier::mouse_pending(sm.journal());
        let report = f(sm);
        if had_mouse && !Applier::mouse_pending(sm.journal()) {
            self.applier.notify_mouse(&mut self.notes);
        }
        report
    }

    /// Revert everything, as the panic button does: dev mode and demotion
    /// are lifted for the rest of the session, a vibrance preview ends, every
    /// journalled entry (session and standing, stretch and vibrance
    /// included) is reverted, and vibrance stays off until the next
    /// foreground change.
    ///
    /// Every lifting step runs in its own `catch_unwind`, so a host that
    /// panics (a caps lift, a vibrance device) cannot keep the journal
    /// revert, which always runs last, from happening.
    pub(crate) fn revert_all(&mut self, sm: &mut SessionManager<S>) -> RevertReport {
        self.clear_slow(None);
        self.lift_controllers(sm);
        self.vibrance_paused = true;
        self.revert_notify(sm, |s| s.revert_everything())
    }

    /// Lift dev mode and demotion (a no-op without an active game) and end a
    /// vibrance preview. A panic in any step is caught, noted, and does not
    /// stop the next step.
    pub(crate) fn lift_controllers(&mut self, sm: &mut SessionManager<S>) {
        if let Some(dev) = self.dev.as_mut() {
            let got = guarded("dev mode lift", &mut self.notes, || {
                let r = dev.lift_for_session(&mut sm.engine());
                (r, dev.events())
            });
            if let Some((r, ev)) = got {
                describe_dev("dev mode lifted", &r, ev, &mut self.notes);
            }
        }
        if let Some(d) = self.demote.as_mut() {
            let got = guarded("demotion lift", &mut self.notes, || {
                let r = d.lift_for_session(&mut sm.engine());
                (r, d.events())
            });
            if let Some((r, ev)) = got {
                describe_demote("demotion lifted", &r, ev, &mut self.notes);
            }
        }
        if let Some(v) = self.vibrance.as_mut() {
            if let Some(r) = guarded("vibrance preview end", &mut self.notes, || v.end_preview()) {
                self.note_vibrance(r);
            }
        }
    }

    pub(crate) fn preview_active(&self) -> bool {
        self.vibrance.as_ref().is_some_and(|v| v.is_previewing())
    }

    pub(crate) fn end_preview(&mut self) {
        if let Some(v) = self.vibrance.as_mut() {
            let r = v.end_preview();
            self.note_vibrance(r);
        }
    }

    pub(crate) fn preview_vibrance(&mut self, percent: u8) -> Result<(), String> {
        let Some(v) = self.vibrance.as_mut() else {
            return Err("vibrance is not available on this PC".to_string());
        };
        let r = v.preview(percent.min(100));
        if r.errors.is_empty() {
            Ok(())
        } else {
            Err(r.errors.join("; "))
        }
    }

    /// Replace the dev-mode config (already validated by the caller). Turning
    /// it off while a game runs lifts the confinement at once.
    pub(crate) fn set_dev_config(&mut self, sm: &mut SessionManager<S>, cfg: DevModeConfig) {
        let turned_off = self.dev_cfg.enabled && !cfg.enabled;
        self.dev_cfg = cfg;
        if turned_off {
            if let Some(dev) = self.dev.as_mut() {
                let r = dev.lift_for_session(&mut sm.engine());
                let ev = dev.events();
                describe_dev("dev mode switched off", &r, ev, &mut self.notes);
            }
        }
    }

    // ----------------------------------------------------------------- poll

    /// One poll with a fresh process list. See the module docs for the order.
    pub(crate) fn poll(
        &mut self,
        sm: &mut SessionManager<S>,
        tracker: &mut GameTracker,
        procs: Vec<ProcInfo>,
    ) -> Vec<GameEvent> {
        self.running = p0und_core::game::all()
            .into_iter()
            .filter(|g| procs.iter().any(|p| Game::from_image(&p.image) == Some(*g)))
            .collect();
        let events = tracker.update(&procs);
        for ev in &events {
            match *ev {
                GameEvent::Started(g) => self.on_started(sm, g, &procs),
                GameEvent::Stopped(g) => {
                    let report = self.on_stopped(sm, g, &procs);
                    self.note_report(&format!("{} stopped", g.id()), &report);
                }
            }
        }
        // After Started/Stopped of this poll: a game that just started must
        // never lose its arm to a timeout that elapsed while it was loading.
        self.check_arm_timeout(sm, &procs);
        self.launcher_triggers(sm, &procs);
        self.tick(sm, &procs);
        // Kept only for foreground lookups, which need vibrance.
        if self.vibrance.is_some() {
            self.procs = procs;
        }
        events
    }

    fn note_report(&mut self, what: &str, r: &RevertReport) {
        self.notes.push(format!(
            "{what}: {} reverted, {} failed",
            r.reverted,
            r.failed.len()
        ));
        for (id, why) in &r.failed {
            self.notes
                .push(format!("{what}: entry {id} not reverted: {why}"));
        }
    }

    // -------------------------------------------------------------- stretch

    /// Disarm an arm whose game never started. Never while ANY game is
    /// active, and never for a game whose image is in the current list.
    fn check_arm_timeout(&mut self, sm: &mut SessionManager<S>, procs: &[ProcInfo]) {
        if sm.active().is_some() {
            return;
        }
        for g in p0und_core::game::all() {
            if procs.iter().any(|p| Game::from_image(&p.image) == Some(g)) {
                continue;
            }
            let since = {
                let e = sm.engine();
                self.stretch.armed_since(&e, g)
            };
            let Some(since) = since else { continue };
            if since.elapsed() < self.arm_timeout {
                continue;
            }
            let r = self.stretch.disarm(&mut sm.engine(), g);
            self.notes.push(format!(
                "{}: the launcher was seen but the game never started within {} s; stretch disarmed ({} reverted, {} failed)",
                g.id(),
                self.arm_timeout.as_secs(),
                r.reverted,
                r.failed.len()
            ));
            for (id, why) in &r.failed {
                self.notes.push(format!(
                    "{}: stretch entry {id} not reverted: {why}",
                    g.id()
                ));
            }
        }
    }

    fn launcher_triggers(&mut self, sm: &mut SessionManager<S>, procs: &[ProcInfo]) {
        let wanted = p0und_core::game::all()
            .into_iter()
            .any(|g| sm.profile(g).is_some_and(|p| p.stretch.is_some()));
        if !wanted {
            return;
        }
        for g in self.launchers.update(procs) {
            let Some(raw) = sm.profile(g).and_then(|p| p.stretch.clone()) else {
                continue;
            };
            if sm.active().is_some() {
                self.notes.push(format!(
                    "{}: launcher seen while a game is running; stretch not armed",
                    g.id()
                ));
                continue;
            }
            if procs.iter().any(|p| Game::from_image(&p.image) == Some(g)) {
                continue; // the game is already up; Started will note it
            }
            let Some(choice) = parse_stretch(&raw) else {
                self.notes.push(format!(
                    "{}: the profile's stretch value '{raw}' is not a known preset; not armed",
                    g.id()
                ));
                continue;
            };
            self.arm(sm, g, choice);
        }
    }

    fn arm(&mut self, sm: &mut SessionManager<S>, g: Game, choice: StretchChoice) {
        let line = match self.arm_inner(sm, g, &choice, "launcher seen; ") {
            Ok(l) | Err(l) => l,
        };
        self.notes.push(line);
    }

    /// Arm the stretch now on an explicit request (nothing about a launcher
    /// is assumed). `Ok` carries the summary, `Err` the reason it did not
    /// happen.
    pub(crate) fn arm_explicit(
        &mut self,
        sm: &mut SessionManager<S>,
        g: Game,
        choice: &StretchChoice,
    ) -> Result<String, String> {
        let r = self.arm_inner(sm, g, choice, "");
        let line = match &r {
            Ok(l) | Err(l) => l.clone(),
        };
        self.notes.push(line);
        r
    }

    /// Disarm the stretch of `g` now; `Err` lists what could not be undone.
    pub(crate) fn disarm_explicit(
        &mut self,
        sm: &mut SessionManager<S>,
        g: Game,
    ) -> Result<usize, String> {
        let r = self.stretch.disarm(&mut sm.engine(), g);
        self.notes.push(format!(
            "{}: stretch switched off on request ({} reverted, {} failed)",
            g.id(),
            r.reverted,
            r.failed.len()
        ));
        if r.failed.is_empty() {
            Ok(r.reverted)
        } else {
            Err(format!("{} change(s) could not be undone", r.failed.len()))
        }
    }

    fn arm_inner(
        &mut self,
        sm: &mut SessionManager<S>,
        g: Game,
        choice: &StretchChoice,
        prefix: &str,
    ) -> Result<String, String> {
        let Some(host) = self.stretch_host.as_mut() else {
            return Err(format!(
                "{}: stretch not armed: no display host is available",
                g.id()
            ));
        };
        let r = self.stretch.arm(
            &mut sm.engine(),
            host.as_mut(),
            g,
            &choice.preset,
            choice.kind,
        );
        match r {
            Ok(ArmReport::Applied { mode, warnings, .. }) => {
                let mut s = format!(
                    "{}: {prefix}stretch armed at {}x{}@{}",
                    g.id(),
                    mode.w,
                    mode.h,
                    mode.hz
                );
                for w in warnings {
                    match w {
                        StretchWarning::DriverScalingUnavailable { device } => {
                            s.push_str(&format!(
                                "; the driver cannot scale {device}: {}",
                                p0und_core::stretch::scaling_hint()
                            ))
                        }
                    }
                }
                Ok(s)
            }
            Ok(ArmReport::NothingToDo) => Ok(format!(
                "{}: the display already runs {}; nothing to arm",
                g.id(),
                choice.preset.id
            )),
            Ok(ArmReport::NeedsCustomResolution { w, h }) => Err(format!(
                "{}: the display does not offer {w}x{h}; {} (nothing was changed)",
                g.id(),
                p0und_core::stretch::custom_resolution_hint()
            )),
            Err(e) => Err(format!("{}: could not arm the stretch: {e}", g.id())),
        }
    }

    // -------------------------------------------------------------- started

    fn on_started(&mut self, sm: &mut SessionManager<S>, g: Game, procs: &[ProcInfo]) {
        if !sm.activate(g) {
            return;
        }
        self.notes.push(format!("{} started", g.id()));
        // A stretch armed for the OTHER game (its launch stub was seen, but
        // this game was started instead) must not stay on. A running game's
        // own stretch is never touched.
        for other in p0und_core::game::all() {
            if other == g || sm.active_games().contains(&other) {
                continue;
            }
            if self.is_stretch_armed(sm, other) {
                let r = self.stretch.disarm(&mut sm.engine(), other);
                self.notes.push(format!(
                    "{}: stretch armed for the other game ({}) disarmed ({} reverted, {} failed)",
                    g.id(),
                    other.id(),
                    r.reverted,
                    r.failed.len()
                ));
            }
        }
        let defer = self.defer_slow.then_some(&mut self.slow);
        let out = self.applier.apply_profile(sm, g, defer, &mut self.notes);
        self.remember_hw_skips(Scope::Session { game: g }, &out);
        if out.wants_demote {
            self.notes.push(format!(
                "{}: background-app demotion is on for this session",
                g.id()
            ));
        }
        if sm.profile(g).is_some_and(|p| p.stretch.is_some()) && !self.is_stretch_armed(sm, g) {
            self.notes.push(format!(
                "{}: stretch not applied: the game started before it could be armed (launcher not seen, or the agent started late). Start the game from its launcher while the agent runs; Valorant needs the mode set before its window exists",
                g.id()
            ));
        }

        let cfg = self.dev_config_now(sm);
        let own = self.own_pid;
        if let Some(dev) = self.dev.as_mut() {
            let r = dev.on_game_started(&mut sm.engine(), g, procs, &cfg, own);
            let ev = dev.events();
            describe_dev("dev mode", &r, ev, &mut self.notes);
        }
        let dcfg = self.demote_config_now(sm);
        if let Some(d) = self.demote.as_mut() {
            let r = d.on_game_started(&mut sm.engine(), g, procs, &dcfg, own);
            let ev = d.events();
            describe_demote("demotion", &r, ev, &mut self.notes);
        }

        // The foreground pid may not have been in the list when its event
        // arrived; look at it again now.
        self.vibrance_paused = false;
        if let Some(pid) = self.last_fg_pid {
            self.apply_foreground(sm, pid, procs);
        }
    }

    // -------------------------------------------------------------- stopped

    fn on_stopped(
        &mut self,
        sm: &mut SessionManager<S>,
        g: Game,
        procs: &[ProcInfo],
    ) -> RevertReport {
        // A stop has priority: tweaks still waiting for their turn are
        // dropped before anything else, so nothing is applied after it.
        self.clear_slow(Some(g));
        self.hw_wait
            .retain(|(s, _)| *s != Scope::Session { game: g });
        if !sm.active_games().contains(&g) {
            return RevertReport {
                reverted: 0,
                failed: Vec::new(),
            };
        }
        let own = self.own_pid;
        let cfg = self.dev_config_now(sm);
        if let Some(dev) = self.dev.as_mut() {
            let r = dev.on_game_stopped(&mut sm.engine(), g, Some(procs), &cfg, own);
            let ev = dev.events();
            describe_dev("dev mode stopped", &r, ev, &mut self.notes);
        }
        let dcfg = self.demote_config_now(sm);
        if let Some(d) = self.demote.as_mut() {
            // Children born since the last tick are journalled first.
            let r = d.on_tick(&mut sm.engine(), procs, &dcfg, own);
            describe_demote("demotion (final sweep)", &r, d.events(), &mut self.notes);
            let r = d.on_game_stopped(&mut sm.engine(), g);
            describe_demote("demotion stopped", &r, d.events(), &mut self.notes);
        }
        let r = self.stretch.on_game_stopped(&mut sm.engine(), g);
        if r.reverted > 0 || !r.failed.is_empty() {
            self.notes.push(format!(
                "{}: stretch undone ({} reverted, {} failed)",
                g.id(),
                r.reverted,
                r.failed.len()
            ));
            for (id, why) in &r.failed {
                self.notes.push(format!(
                    "{}: stretch entry {id} not reverted: {why}",
                    g.id()
                ));
            }
        }
        let report = self.revert_notify(sm, |s| s.on_stopped(g));
        // After the session revert, so a game still in front keeps its level.
        if let Some(v) = self.vibrance.as_mut() {
            let r = v.on_game_stopped(&mut sm.engine(), g);
            self.note_vibrance(r);
        }
        report
    }

    // ----------------------------------------------------------------- tick

    fn tick(&mut self, sm: &mut SessionManager<S>, procs: &[ProcInfo]) {
        let own = self.own_pid;
        if sm.active().is_some() {
            let cfg = self.dev_config_now(sm);
            if let Some(dev) = self.dev.as_mut() {
                let r = dev.on_tick(&mut sm.engine(), procs, &cfg, own);
                let ev = dev.events();
                describe_dev("dev mode", &r, ev, &mut self.notes);
            }
            let dcfg = self.demote_config_now(sm);
            if let Some(d) = self.demote.as_mut() {
                let r = d.on_tick(&mut sm.engine(), procs, &dcfg, own);
                let ev = d.events();
                describe_demote("demotion", &r, ev, &mut self.notes);
            }
        }
        if self.vibrance_paused {
            return;
        }
        if let Some(v) = self.vibrance.as_mut() {
            let need = {
                let e = sm.engine();
                v.foreground().is_some() || v.is_applied(&e)
            };
            if need {
                // Same call as a foreground change with the same window:
                // makes the level match the journal again if an entry was
                // reverted behind the controller's back.
                let fg = v.foreground();
                let r = v.on_foreground(&mut sm.engine(), fg);
                self.note_vibrance(r);
            }
        }
    }

    // ----------------------------------------------------------- foreground

    /// The window of process `pid` came to the front. `refresh` takes a
    /// fresh process list when `pid` is not in the last one (a process that
    /// just started).
    pub(crate) fn on_foreground(
        &mut self,
        sm: &mut SessionManager<S>,
        pid: u32,
        refresh: &mut dyn FnMut() -> std::io::Result<Vec<ProcInfo>>,
    ) {
        if self.vibrance.is_none() {
            return;
        }
        self.last_fg_pid = Some(pid);
        self.vibrance_paused = false;
        if pid != 0 && !self.procs.iter().any(|p| p.pid == pid) {
            if let Ok(list) = refresh() {
                self.procs = list;
            }
        }
        let procs = std::mem::take(&mut self.procs);
        self.apply_foreground(sm, pid, &procs);
        self.procs = procs;
    }

    fn apply_foreground(&mut self, sm: &mut SessionManager<S>, pid: u32, procs: &[ProcInfo]) {
        let Some(v) = self.vibrance.as_mut() else {
            return;
        };
        let game = foreground_game(
            |p| procs.iter().find(|x| x.pid == p).map(|x| x.image.clone()),
            pid,
        );
        let r = v.on_foreground(&mut sm.engine(), game);
        self.note_vibrance(r);
    }

    fn note_vibrance(&mut self, r: VibranceReport) {
        if r.errors.is_empty() {
            self.last_vibrance_error = None;
            return;
        }
        let text = r.errors.join("; ");
        // The tick repeats a failing call every poll: say it once.
        if self.last_vibrance_error.as_deref() != Some(text.as_str()) {
            self.notes.push(format!("vibrance: {text}"));
            self.last_vibrance_error = Some(text);
        }
    }

    // --------------------------------------------------------------- config

    /// Dev-mode config in effect now: on only when the master switch is on
    /// and some active game's profile has `dev_mode`.
    fn dev_config_now(&self, sm: &SessionManager<S>) -> DevModeConfig {
        let mut c = self.dev_cfg.clone();
        c.enabled = c.enabled
            && sm
                .active_games()
                .iter()
                .any(|g| sm.profile(*g).is_some_and(|p| p.dev_mode));
        c
    }

    /// Demotion config in effect now: on only when some active game's
    /// profile lists the demotion tweak (the per-game switch); the config
    /// supplies the image list and the priority.
    fn demote_config_now(&self, sm: &SessionManager<S>) -> DemoteConfig {
        let mut c = self.demote_cfg.clone();
        c.enabled = sm.active_games().iter().any(|g| {
            sm.profile(*g)
                .is_some_and(|p| p.tweak_ids.iter().any(|t| t == DEMOTE_TWEAK_ID))
        });
        c
    }
}

/// Run `f`, catching a panic: it is noted (with `what`) and `None` returned.
fn guarded<T>(what: &str, notes: &mut Vec<String>, f: impl FnOnce() -> T) -> Option<T> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(v) => Some(v),
        Err(payload) => {
            let msg = if let Some(s) = payload.downcast_ref::<&str>() {
                (*s).to_string()
            } else if let Some(s) = payload.downcast_ref::<String>() {
                s.clone()
            } else {
                "unknown panic payload".to_string()
            };
            notes.push(format!("{what} panicked: {msg}"));
            None
        }
    }
}

/// A profile's stretch value: the wire text (`1440x1080-stretched`), or a
/// bare preset id (stretched).
pub(crate) fn parse_stretch(raw: &str) -> Option<StretchChoice> {
    StretchChoice::from_wire(raw).or_else(|| {
        preset_by_id(raw).map(|preset| StretchChoice {
            preset,
            kind: StretchKind::Stretched,
        })
    })
}

fn describe_dev(what: &str, r: &DevReport, events: Vec<DevEvent>, notes: &mut Vec<String>) {
    for e in events {
        match e {
            DevEvent::Warning(w) => notes.push(format!("{what}: warning: {w}")),
            DevEvent::LiftedProtectedDescendant { pid } => notes.push(format!(
                "{what}: lifted for the session: protected process {pid} descends from a confined process"
            )),
            _ => {}
        }
    }
    if r.confined > 0 || r.restored > 0 || !r.skipped.is_empty() || r.lifted {
        let mut s = format!(
            "{what}: {} confined, {} restored, {} skipped",
            r.confined,
            r.restored,
            r.skipped.len()
        );
        for (pid, why) in r.skipped.iter().take(3) {
            s.push_str(&format!("; pid {pid}: {why}"));
        }
        notes.push(s);
    }
}

fn describe_demote(
    what: &str,
    r: &DemoteReport,
    events: Vec<DemoteEvent>,
    notes: &mut Vec<String>,
) {
    for e in events {
        match e {
            DemoteEvent::Rejected(w) => notes.push(format!("{what}: list refused: {w}")),
            DemoteEvent::LiftedProtectedDescendant { pid } => notes.push(format!(
                "{what}: lifted for the session: protected process {pid} descends from a demoted process"
            )),
            _ => {}
        }
    }
    if r.confined > 0 || r.restored > 0 || !r.skipped.is_empty() || r.lifted {
        let mut s = format!(
            "{what}: {} demoted, {} restored, {} skipped",
            r.confined,
            r.restored,
            r.skipped.len()
        );
        for (pid, why) in r.skipped.iter().take(3) {
            s.push_str(&format!("; pid {pid}: {why}"));
        }
        notes.push(s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stretch_values_parse_as_wire_text_or_a_bare_preset_id() {
        let c = parse_stretch("1440x1080-blackbars").unwrap();
        assert_eq!(c.preset.id, "1440x1080");
        assert_eq!(c.kind, StretchKind::BlackBars);
        let c = parse_stretch("1280x960").unwrap();
        assert_eq!(c.kind, StretchKind::Stretched);
        for bad in [
            "",
            "banana",
            "1440x1080-wide",
            "1440x1080-stretched-x",
            "999x1",
        ] {
            assert!(parse_stretch(bad).is_none(), "{bad}");
        }
    }
}
