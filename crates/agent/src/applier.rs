//! Applies a game's profile tweaks at session start, with the checks the
//! plain `SessionManager::on_started` loop does not do.
//!
//! For every tweak id of the profile, in order, the applier decides whether
//! to apply it and says why not when it skips:
//!
//! - an id the catalogue does not know is skipped (noted as a warning);
//! - `demote_background_apps` is skipped here: it is run by the demote
//!   controller, not by the engine;
//! - only `Cadence::PerSession` tweaks that do not need a restart are ever
//!   applied by a game start ([`ApplyMode::Auto`]). A `Standing` tweak (HAGS,
//!   HKLM and pointer registry tweaks, NIC and DSCP network tweaks that
//!   briefly drop the link) or a tweak that needs a restart named by a
//!   profile is skipped with the reason "apply manually"; those are applied
//!   only by an explicit request ([`ApplyMode::Explicit`], Part B);
//! - hardware requirements that the cached hardware report does not meet;
//! - service pauses and HKLM registry writes need an elevated agent;
//! - a service pause needs the service to exist and to read `running` or
//!   `stopped` (any other original could not be written back);
//! - a power-plan switch needs the scheme to be installed (probed with
//!   `powercfg /list`, see [`PowerSchemes`]);
//! - `win32_priority_separation` and plan switches are skipped when the
//!   system already reads the wanted value.
//!
//! Before the first driver-profile (DRS) tweak of a session the driver
//! backup is re-armed ([`DrsBackup`]). Each applied tweak is its own unit: a
//! failure reverts that tweak's journal entries at once (a plan switch whose
//! `/setactive` failed, a half-written multi-key tweak) and the next tweak
//! still runs. The mouse acceleration tweak tells the running session
//! ([`SettingsNotifier`]) after it is applied and after it is reverted.
//!
//! The catalogue is built once from the cached hardware report
//! (`CatalogueInputs`), never by re-running hardware detection, and rebuilt
//! when the active power scheme changed since it was built, so the usb/pcie
//! tweaks always address the scheme that is active now.

use std::collections::HashSet;

use p0und_core::catalogue::session::CONTROLLER_DRIVEN;
use p0und_core::catalogue::{all_for, CatalogueContext};
use p0und_core::engine::EngineError;
use p0und_core::game::Game;
use p0und_core::hw::{satisfied_all, HardwareReport};
use p0und_core::journal::{Journal, Scope};
use p0und_core::nvprofile::{is_our_profile, nvdrs_key, profile_name, PROFILE_MARKER};
use p0und_core::session::SessionManager;
use p0und_core::state::{Hive, StateKey, SystemState};
use p0und_core::tweak::{Cadence, TweakSpec};
use p0und_core::verdicts::VerdictStore;

/// Journal id of the pointer-acceleration tweak (its registry values are
/// only read at sign-in, so the session is told about every change).
pub const MOUSE_TWEAK_ID: &str = "mouse_accel_off";
/// The tweak that is skipped when the system already reads its value.
const PRIORITY_SEPARATION_ID: &str = "win32_priority_separation";

/// The installed power schemes (`powercfg /list`).
pub trait PowerSchemes: Send {
    /// Scheme GUIDs in any case, with or without braces.
    fn list(&mut self) -> Result<Vec<String>, String>;
}

/// Tells the running Windows session that pointer settings changed
/// (`SystemParametersInfo(SPI_SETMOUSE)` on Windows).
pub trait SettingsNotifier: Send {
    fn notify_mouse_changed(&mut self) -> Result<(), String>;
}

/// Whether the agent runs with an administrator token.
pub trait Elevation: Send {
    fn is_elevated(&self) -> bool;
}

/// The NVIDIA driver-database backup that precedes the first write of a
/// session (`p0und_win::nvdrsstate::backup_session_reset` on Windows).
pub trait DrsBackup: Send {
    fn session_reset(&mut self);
}

/// Finds the NVIDIA driver profile that owns a game's executable
/// (`p0und_win::nvdrs::game_profile` on Windows). Driver tweaks are built
/// for that profile when they run, never for a guess.
pub trait DrsTarget: Send {
    /// `Ok(Some(name))`: the profile to edit (NVIDIA's built-in one, or our
    /// own `p0und-<game>` when none owns the executable). `Ok(None)`: no
    /// lookup is available and the tweak is used as the catalogue built it.
    /// `Err`: the lookup failed (no driver, no access): the tweak is skipped.
    fn owner(&mut self, game: Game) -> Result<Option<String>, String>;
}

/// Default [`DrsTarget`]: no lookup, tweaks keep their catalogue target.
pub struct NoDrsTarget;

impl DrsTarget for NoDrsTarget {
    fn owner(&mut self, _game: Game) -> Result<Option<String>, String> {
        Ok(None)
    }
}

/// Skip reason while the startup hardware report has not arrived.
pub(crate) const HW_PENDING: &str = "hardware not detected yet";

/// Default [`PowerSchemes`]: no probe is available, so plan switches are
/// skipped.
pub struct NoPowerSchemes;

impl PowerSchemes for NoPowerSchemes {
    fn list(&mut self) -> Result<Vec<String>, String> {
        Err("no power scheme probe is available".to_string())
    }
}

/// Default [`SettingsNotifier`]: does nothing.
pub struct NoNotifier;

impl SettingsNotifier for NoNotifier {
    fn notify_mouse_changed(&mut self) -> Result<(), String> {
        Ok(())
    }
}

/// Default [`Elevation`]: not elevated, the safe answer.
pub struct NotElevated;

impl Elevation for NotElevated {
    fn is_elevated(&self) -> bool {
        false
    }
}

/// Default [`DrsBackup`]: does nothing.
pub struct NoDrsBackup;

impl DrsBackup for NoDrsBackup {
    fn session_reset(&mut self) {}
}

/// Machine facts the catalogue is built from. The hardware report itself is
/// `AgentParts::hardware` (detected once at startup, never in the loop).
#[derive(Debug, Clone, Default)]
pub struct CatalogueInputs {
    /// Braced interface GUID of the active network adapter.
    pub adapter_guid: Option<String>,
    /// Plain GUID of the active power scheme.
    pub active_scheme: Option<String>,
}

/// The GUIDs in `powercfg /list` output, lower-cased. Finds every
/// `8-4-4-4-12` hex group, so it does not depend on the Windows display
/// language of the surrounding text.
pub fn parse_powercfg_list(text: &str) -> Vec<String> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i + 36 <= b.len() {
        let w = &b[i..i + 36];
        let is_guid = w.iter().enumerate().all(|(k, c)| match k {
            8 | 13 | 18 | 23 => *c == b'-',
            _ => c.is_ascii_hexdigit(),
        });
        let bounded = (i == 0 || !b[i - 1].is_ascii_hexdigit())
            && (i + 36 == b.len() || !b[i + 36].is_ascii_hexdigit());
        if is_guid && bounded {
            out.push(text[i..i + 36].to_ascii_lowercase());
            i += 36;
        } else {
            i += 1;
        }
    }
    out
}

/// A GUID without braces, lower-case.
fn plain_guid(s: &str) -> String {
    s.trim()
        .trim_matches(|c| c == '{' || c == '}')
        .to_ascii_lowercase()
}

/// Who is asking for the tweaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ApplyMode {
    /// A game start applying the profile: per-session tweaks only.
    Auto,
    /// An explicit user request: Standing and restart tweaks are allowed.
    /// Used by the request handlers (`ApplyStandingTweak`).
    Explicit,
}

/// What [`Applier::apply_profile`] did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ApplyOutcome {
    /// Tweak ids applied.
    pub applied: Vec<String>,
    /// Tweak ids not applied and why.
    pub skipped: Vec<(String, String)>,
    /// Tweaks that failed (already cleaned up) and why.
    pub failed: Vec<(String, String)>,
    /// The profile lists `demote_background_apps`.
    pub wants_demote: bool,
}

/// A tweak whose decision and write are left for later because they can
/// block for a long time (see [`is_slow`]); run one at a time by
/// [`Applier::run_job`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SlowJob {
    pub(crate) tweak_id: String,
    pub(crate) scope: Scope,
    pub(crate) mode: ApplyMode,
    /// The driver-database backup runs before this job's write.
    pub(crate) drs_reset: bool,
}

enum Decision {
    Apply(Box<TweakSpec>),
    Skip(String),
}

/// See the module docs.
pub struct Applier {
    power: Box<dyn PowerSchemes>,
    notifier: Box<dyn SettingsNotifier>,
    elevation: Box<dyn Elevation>,
    drs: Box<dyn DrsBackup>,
    drs_target: Box<dyn DrsTarget>,
    hardware: Option<HardwareReport>,
    /// Why the startup detection failed, if it did.
    hw_failed: Option<String>,
    inputs: Option<CatalogueInputs>,
    extra_specs: Vec<TweakSpec>,
    verdicts: Option<VerdictStore>,
}

impl Applier {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        power: Box<dyn PowerSchemes>,
        notifier: Box<dyn SettingsNotifier>,
        elevation: Box<dyn Elevation>,
        drs: Box<dyn DrsBackup>,
        drs_target: Box<dyn DrsTarget>,
        hardware: Option<HardwareReport>,
        inputs: Option<CatalogueInputs>,
        extra_specs: Vec<TweakSpec>,
        verdicts: Option<VerdictStore>,
    ) -> Applier {
        Applier {
            power,
            notifier,
            elevation,
            drs,
            drs_target,
            hardware,
            hw_failed: None,
            inputs,
            extra_specs,
            verdicts,
        }
    }

    /// The known specs: the catalogue for the current inputs (if any) with
    /// the injected specs on top (an injected spec replaces a catalogue spec
    /// of the same id).
    pub fn specs(&self) -> Vec<TweakSpec> {
        let mut v = match &self.inputs {
            Some(i) => {
                let nic = self
                    .hardware
                    .as_ref()
                    .map(|h| h.nic.as_str())
                    .filter(|n| !n.is_empty());
                let ctx = CatalogueContext {
                    adapter_guid: i.adapter_guid.as_deref(),
                    active_scheme: i.active_scheme.as_deref(),
                    nic_name: nic,
                    portable: self.hardware.as_ref().is_some_and(|h| !h.desktop),
                };
                all_for(&ctx)
            }
            None => Vec::new(),
        };
        for e in &self.extra_specs {
            v.retain(|s| s.id != e.id);
            v.push(e.clone());
        }
        v
    }

    /// Rebuild the specs when the active power scheme differs from the one
    /// the catalogue was built for. `None` when nothing changed (or there is
    /// no catalogue, or the scheme cannot be read).
    pub(crate) fn refresh_for_scheme<S: SystemState>(&mut self, sys: &S) -> Option<Vec<TweakSpec>> {
        let inputs = self.inputs.as_mut()?;
        let now = match sys.read(&StateKey::ActivePowerScheme) {
            Ok(Some(s)) => plain_guid(&s),
            _ => return None,
        };
        if inputs.active_scheme.as_deref().map(plain_guid).as_deref() == Some(now.as_str()) {
            return None;
        }
        inputs.active_scheme = Some(now);
        Some(self.specs())
    }

    pub(crate) fn is_elevated(&self) -> bool {
        self.elevation.is_elevated()
    }

    /// Whether any pending journal entry belongs to the mouse tweak.
    pub(crate) fn mouse_pending(journal: &Journal) -> bool {
        journal
            .pending()
            .iter()
            .any(|e| e.tweak_id == MOUSE_TWEAK_ID)
    }

    /// Tell the session that pointer settings changed; failures are noted.
    pub(crate) fn notify_mouse(&mut self, notes: &mut Vec<String>) {
        if let Err(e) = self.notifier.notify_mouse_changed() {
            notes.push(format!(
                "could not tell Windows the pointer settings changed: {e}"
            ));
        }
    }

    /// `ids` without those that already have a pending journal entry in
    /// `scope`. An entry in another scope does not count: a second game that
    /// is open at the same time needs an entry of its own, or the first game
    /// closing would take the tweak away from it.
    pub(crate) fn not_yet_applied(
        journal: &Journal,
        scope: Scope,
        ids: Vec<String>,
    ) -> Vec<String> {
        let pending = journal.pending();
        ids.into_iter()
            .filter(|id| {
                !pending
                    .iter()
                    .any(|e| e.tweak_id == *id && e.scope == scope)
            })
            .collect()
    }

    /// Apply the profile of `game` (see the module docs). The game must
    /// already be active in `sm`. Every decision is appended to `notes`.
    /// With `defer`, slow tweaks are queued instead (see
    /// [`apply_scoped`](Self::apply_scoped)).
    pub(crate) fn apply_profile<S: SystemState>(
        &mut self,
        sm: &mut SessionManager<S>,
        game: Game,
        defer: Option<&mut Vec<SlowJob>>,
        notes: &mut Vec<String>,
    ) -> ApplyOutcome {
        let ids: Vec<String> = sm
            .profile(game)
            .map(|p| p.tweak_ids.clone())
            .unwrap_or_default();
        // "Apply now" before the game started already journalled some of
        // these; journalling them again would record the tweaked value as
        // the one to restore.
        let ids = Self::not_yet_applied(sm.journal(), Scope::Session { game }, ids);
        self.apply_scoped(
            sm,
            Scope::Session { game },
            &ids,
            ApplyMode::Auto,
            defer,
            notes,
        )
    }

    /// Apply `ids` with `Scope::Session { game }` (see the module docs).
    #[cfg(test)]
    pub(crate) fn apply_ids<S: SystemState>(
        &mut self,
        sm: &mut SessionManager<S>,
        game: Game,
        ids: &[String],
        mode: ApplyMode,
        notes: &mut Vec<String>,
    ) -> ApplyOutcome {
        self.apply_scoped(sm, Scope::Session { game }, ids, mode, None, notes)
    }

    /// Apply `ids` with `scope`. With `defer`, a slow tweak ([`is_slow`]) is
    /// not decided or written here: a [`SlowJob`] is pushed instead (plan
    /// switches first) and run later by [`run_job`](Self::run_job), one per
    /// loop round, so a game stop is never queued behind them.
    pub(crate) fn apply_scoped<S: SystemState>(
        &mut self,
        sm: &mut SessionManager<S>,
        scope: Scope,
        ids: &[String],
        mode: ApplyMode,
        defer: Option<&mut Vec<SlowJob>>,
        notes: &mut Vec<String>,
    ) -> ApplyOutcome {
        let mut out = ApplyOutcome::default();
        if ids.is_empty() {
            return out;
        }
        let label = scope_label(scope);
        if defer.is_none() {
            if let Some(specs) = self.refresh_for_scheme(sm.sys()) {
                sm.set_specs(specs);
                notes.push(format!(
                    "{label}: the active power scheme changed since startup; catalogue rebuilt"
                ));
            }
        }

        let mut probe = Probe::default();
        let mut plan: Vec<TweakSpec> = Vec::new();
        let mut jobs: Vec<(bool, SlowJob)> = Vec::new();
        for id in ids {
            if CONTROLLER_DRIVEN.contains(&id.as_str()) {
                out.wants_demote = true;
                continue;
            }
            if defer.is_some() {
                if let Some(spec) = sm.specs().iter().find(|s| s.id == id.as_str()) {
                    if is_slow(spec) {
                        jobs.push((
                            has_plan_key(spec),
                            SlowJob {
                                tweak_id: id.clone(),
                                scope,
                                mode,
                                drs_reset: false,
                            },
                        ));
                        continue;
                    }
                }
            }
            match self.decide(sm, id, mode, scope, &mut probe, notes) {
                Decision::Apply(spec) => plan.push(*spec),
                Decision::Skip(why) => {
                    if why.starts_with("unknown tweak") {
                        sm.warn(format!(
                            "profile for {label} names unknown tweak '{id}'; skipped"
                        ));
                    }
                    notes.push(format!("{label}: tweak {id} skipped: {why}"));
                    out.skipped.push((id.clone(), why));
                }
            }
        }

        if let Some(queue) = defer {
            // Plan switches first, so scheme-dependent tweaks (usb, pcie) are
            // decided against the scheme that is active by then.
            jobs.sort_by_key(|(plan_switch, _)| !*plan_switch);
            let mut drs_noted = false;
            for (_, mut job) in jobs {
                let driver = sm
                    .specs()
                    .iter()
                    .find(|s| s.id == job.tweak_id.as_str())
                    .is_some_and(has_driver_key);
                if driver && !drs_noted {
                    job.drs_reset = true;
                    drs_noted = true;
                    notes.push(format!(
                        "{label}: driver profile tweaks edit the NVIDIA profile that owns the game's executable (NVIDIA's built-in one on most PCs); the driver database is backed up before the first write"
                    ));
                }
                notes.push(format!(
                    "{label}: tweak {} queued (it can take a while); it runs between polls",
                    job.tweak_id
                ));
                queue.push(job);
            }
        }

        if plan.iter().any(has_driver_key) {
            self.drs.session_reset();
            notes.push(format!(
                "{label}: driver profile tweaks edit the NVIDIA profile that owns the game's executable (NVIDIA's built-in one on most PCs); the driver database is backed up before the first write"
            ));
        }

        // Plan switches first, so scheme-dependent tweaks (usb, pcie) are
        // resolved against the scheme that is active when they are applied.
        plan.sort_by_key(|s| !has_plan_key(s));
        self.run_plan(sm, scope, plan, notes, &mut out);
        if !out.applied.is_empty() {
            notes.push(format!("{label}: applied {}", out.applied.join(", ")));
        }
        out
    }

    /// Run one deferred job: decide against the state as it is NOW, then
    /// apply. Everything it does is appended to `notes`.
    pub(crate) fn run_job<S: SystemState>(
        &mut self,
        sm: &mut SessionManager<S>,
        job: &SlowJob,
        notes: &mut Vec<String>,
    ) -> ApplyOutcome {
        let label = scope_label(job.scope);
        let mut out = ApplyOutcome::default();
        if let Some(specs) = self.refresh_for_scheme(sm.sys()) {
            sm.set_specs(specs);
            notes.push(format!(
                "{label}: the active power scheme changed; catalogue rebuilt"
            ));
        }
        let mut probe = Probe::default();
        match self.decide(sm, &job.tweak_id, job.mode, job.scope, &mut probe, notes) {
            Decision::Skip(why) => {
                notes.push(format!("{label}: tweak {} skipped: {why}", job.tweak_id));
                out.skipped.push((job.tweak_id.clone(), why));
            }
            Decision::Apply(spec) => {
                if job.drs_reset {
                    self.drs.session_reset();
                }
                self.run_plan(sm, job.scope, vec![*spec], notes, &mut out);
                if !out.applied.is_empty() {
                    notes.push(format!("{label}: applied {}", out.applied.join(", ")));
                }
            }
        }
        out
    }

    /// Write the planned specs one by one; a failing tweak is undone at once
    /// and the next one still runs.
    fn run_plan<S: SystemState>(
        &mut self,
        sm: &mut SessionManager<S>,
        scope: Scope,
        plan: Vec<TweakSpec>,
        notes: &mut Vec<String>,
        out: &mut ApplyOutcome,
    ) {
        let label = scope_label(scope);
        let mut mouse_applied = false;
        let mut queue: std::collections::VecDeque<TweakSpec> = plan.into();
        while let Some(mut spec) = queue.pop_front() {
            if !has_plan_key(&spec) && !has_driver_key(&spec) {
                // Re-resolve by id: the catalogue may have been rebuilt.
                if let Some(fresh) = sm.specs().iter().find(|x| x.id == spec.id) {
                    spec = fresh.clone();
                }
            }
            let before: HashSet<u64> = sm.journal().pending().iter().map(|e| e.id).collect();
            let r = sm.engine().apply(&spec, scope);
            match r {
                Ok(_) => {
                    if spec.id == MOUSE_TWEAK_ID {
                        mouse_applied = true;
                    }
                    if let Scope::Session { game } = scope {
                        self.note_verdict(game, &spec, notes);
                    }
                    out.applied.push(spec.id.to_string());
                    if has_plan_key(&spec) {
                        if let Some(specs) = self.refresh_for_scheme(sm.sys()) {
                            sm.set_specs(specs);
                            notes.push(format!(
                                "{label}: the power scheme was switched; catalogue rebuilt for it"
                            ));
                        }
                    }
                }
                Err(e) => {
                    // Undo what this attempt journalled, whatever the error:
                    // the write that failed (a plan switch whose /setactive
                    // failed) and any key written before it.
                    let own = |j: &Journal| -> Vec<u64> {
                        j.pending()
                            .iter()
                            .filter(|x| x.tweak_id == spec.id && !before.contains(&x.id))
                            .map(|x| x.id)
                            .collect()
                    };
                    let mut ids = own(sm.journal());
                    if let EngineError::Write { applied, .. } = &e {
                        for i in applied {
                            if !ids.contains(i) {
                                ids.push(*i);
                            }
                        }
                    }
                    let rep = sm.engine().revert_where(|x| ids.contains(&x.id));
                    let mut msg = format!("{e}; undone: {} reverted", rep.reverted);
                    if !rep.failed.is_empty() {
                        msg.push_str(&format!(
                            ", {} left pending until the game exits",
                            rep.failed.len()
                        ));
                    }
                    notes.push(format!("{label}: tweak {} failed: {msg}", spec.id));
                    if spec.id == MOUSE_TWEAK_ID {
                        mouse_applied = true; // a partial write may have landed
                    }
                    out.failed.push((spec.id.to_string(), msg));
                }
            }
        }
        if mouse_applied {
            self.notify_mouse(notes);
        }
    }

    /// Replace the machine facts (the hardware report and the catalogue
    /// inputs) once the startup detection has finished; returns the rebuilt
    /// specs.
    pub(crate) fn set_machine(
        &mut self,
        hardware: Option<HardwareReport>,
        inputs: Option<CatalogueInputs>,
    ) -> Vec<TweakSpec> {
        self.hardware = hardware;
        self.hw_failed = None;
        self.inputs = inputs;
        self.specs()
    }

    /// The startup detection failed: tweaks with requirements stay skipped,
    /// with this reason.
    pub(crate) fn set_machine_failed(&mut self, why: String) {
        self.hw_failed = Some(why);
    }

    pub(crate) fn hardware(&self) -> Option<&HardwareReport> {
        self.hardware.as_ref()
    }

    pub(crate) fn hardware_ready(&self) -> bool {
        self.hardware.is_some()
    }

    pub(crate) fn hardware_error(&self) -> Option<&str> {
        self.hw_failed.as_deref()
    }

    /// The catalogue inputs in use.
    pub(crate) fn inputs(&self) -> Option<&CatalogueInputs> {
        self.inputs.as_ref()
    }

    fn note_verdict(&self, game: Game, spec: &TweakSpec, notes: &mut Vec<String>) {
        use p0und_core::verdicts::is_kept;
        if let Some(v) = self
            .verdicts
            .as_ref()
            .and_then(|s| s.get(spec.id, game))
            .filter(|v| !is_kept(&v.verdict))
        {
            notes.push(format!(
                "{}: tweak {} applied because the profile lists it, although its last bench verdict is {:?}",
                game.id(),
                spec.id,
                v.verdict
            ));
        }
    }

    fn decide<S: SystemState>(
        &mut self,
        sm: &SessionManager<S>,
        id: &str,
        mode: ApplyMode,
        scope: Scope,
        probe: &mut Probe,
        notes: &mut Vec<String>,
    ) -> Decision {
        let Some(spec) = sm.specs().iter().find(|s| s.id == id) else {
            return Decision::Skip("unknown tweak (not in the catalogue)".to_string());
        };
        // A per-game tweak writes that game's own driver profile or traffic
        // rule. Applied for another game it would be re-keyed onto the wrong
        // profile, so it is refused here, for queued (slow) tweaks too.
        if let Scope::Session { game } = scope {
            if let Some(owner) = p0und_core::catalogue::tweak_game(spec.id) {
                if owner != game {
                    return Decision::Skip(format!("belongs to {}", owner.id()));
                }
            }
        }
        if mode == ApplyMode::Auto {
            if is_standing_network(spec) {
                return Decision::Skip(
                    "a network tweak that briefly drops the link; apply manually (explicit request only)"
                        .to_string(),
                );
            }
            if spec.cadence != Cadence::PerSession {
                return Decision::Skip(
                    "a standing tweak is not applied by a game start; apply manually".to_string(),
                );
            }
            if spec.needs_reboot {
                return Decision::Skip(
                    "needs a restart to take effect; apply manually".to_string(),
                );
            }
        }
        match &self.hardware {
            Some(hw) => {
                if !satisfied_all(&spec.requires, hw) {
                    return Decision::Skip("this PC does not meet its requirements".to_string());
                }
            }
            // No report: a tweak with requirements must not be applied blind.
            None if !spec.requires.is_empty() => {
                return Decision::Skip(match &self.hw_failed {
                    Some(e) => format!(
                        "hardware detection failed ({e}); its requirements cannot be checked"
                    ),
                    None => HW_PENDING.to_string(),
                });
            }
            None => {}
        }
        if needs_elevation(spec) && !probe.elevated(self.elevation.as_ref()) {
            return Decision::Skip(
                "needs an elevated agent (service and HKLM changes); run the agent as administrator"
                    .to_string(),
            );
        }
        for (key, value) in &spec.sets {
            match key {
                StateKey::ServiceRunning { name } => match sm.sys().read(key) {
                    Ok(None) => return Decision::Skip(format!("service {name} is not installed")),
                    Err(e) => return Decision::Skip(format!("could not read service {name}: {e}")),
                    Ok(Some(state)) if state != "running" && state != "stopped" => {
                        return Decision::Skip(format!(
                            "service {name} is {state}; that state could not be restored afterwards"
                        ))
                    }
                    Ok(Some(_)) => {}
                },
                StateKey::ActivePowerScheme => match probe.schemes(self.power.as_mut()) {
                    Err(e) => {
                        return Decision::Skip(format!(
                            "could not list the power schemes (powercfg /list): {e}"
                        ))
                    }
                    Ok(list) if !list.contains(&plain_guid(value)) => {
                        return Decision::Skip(format!(
                            "power scheme {} is not installed on this PC",
                            plain_guid(value)
                        ))
                    }
                    Ok(_) => {}
                },
                _ => {}
            }
        }
        if (spec.id == PRIORITY_SEPARATION_ID
            || spec
                .sets
                .iter()
                .any(|(k, _)| matches!(k, StateKey::ActivePowerScheme)))
            && spec.sets.iter().all(|(k, v)| {
                sm.sys()
                    .read(k)
                    .ok()
                    .flatten()
                    .is_some_and(|cur| equal_value(k, &cur, v))
            })
        {
            return Decision::Skip("already equal; nothing to change".to_string());
        }
        let mut spec = spec.clone();
        if has_driver_key(&spec) {
            let Scope::Session { game } = scope else {
                return Decision::Skip("driver profile tweaks belong to one game".to_string());
            };
            match self.drs_target.owner(game) {
                Err(e) => {
                    return Decision::Skip(format!(
                        "could not find the NVIDIA profile that owns the game's executable: {e}"
                    ))
                }
                Ok(None) => {}
                Ok(Some(name)) => match retarget(&spec, game, &name) {
                    Ok(sets) => {
                        spec.sets = sets;
                        notes.push(format!(
                            "{}: driver tweak {} targets the NVIDIA profile '{name}' (the one that owns the game's executable)",
                            game.id(),
                            spec.id
                        ));
                    }
                    Err(why) => return Decision::Skip(why),
                },
            }
        }
        Decision::Apply(Box::new(spec))
    }
}

/// The keys of a driver tweak aimed at the profile `name`: the profile
/// marker only for our own `p0und-<game>`, never for a built-in profile.
fn retarget(spec: &TweakSpec, game: Game, name: &str) -> Result<Vec<(StateKey, String)>, String> {
    if is_our_profile(name) && name != profile_name(game) {
        return Err(format!("'{name}' is the other game's profile"));
    }
    let mut sets = Vec::with_capacity(spec.sets.len());
    if is_our_profile(name) {
        let key = nvdrs_key(name, PROFILE_MARKER).map_err(|e| e.to_string())?;
        sets.push((key, "1".to_string()));
    }
    for (k, v) in &spec.sets {
        if let StateKey::NvDrs { setting, .. } = k {
            if *setting == PROFILE_MARKER {
                continue;
            }
            let key = nvdrs_key(name, *setting).map_err(|e| e.to_string())?;
            sets.push((key, v.clone()));
        } else {
            sets.push((k.clone(), v.clone()));
        }
    }
    Ok(sets)
}

/// Lazily computed answers shared by the decisions of one session start.
#[derive(Default)]
struct Probe {
    elevated: Option<bool>,
    schemes: Option<Result<Vec<String>, String>>,
}

impl Probe {
    fn elevated(&mut self, e: &dyn Elevation) -> bool {
        *self.elevated.get_or_insert_with(|| e.is_elevated())
    }

    fn schemes(&mut self, p: &mut dyn PowerSchemes) -> Result<&Vec<String>, String> {
        self.schemes
            .get_or_insert_with(|| {
                p.list()
                    .map(|v| v.iter().map(|g| plain_guid(g)).collect::<Vec<_>>())
            })
            .as_ref()
            .map_err(Clone::clone)
    }
}

fn equal_value(key: &StateKey, current: &str, wanted: &str) -> bool {
    match key {
        StateKey::ActivePowerScheme => plain_guid(current) == plain_guid(wanted),
        _ => current == wanted,
    }
}

fn has_plan_key(spec: &TweakSpec) -> bool {
    spec.sets
        .iter()
        .any(|(k, _)| matches!(k, StateKey::ActivePowerScheme))
}

/// A tweak whose write can block for long: a service stop or start (up to
/// 10 s each), a power-scheme or power-setting change (`powercfg`), a driver
/// database write, or a PowerShell helper (adapter and DSCP tweaks).
pub(crate) fn is_slow(spec: &TweakSpec) -> bool {
    spec.sets.iter().any(|(k, _)| {
        matches!(
            k,
            StateKey::ServiceRunning { .. }
                | StateKey::ActivePowerScheme
                | StateKey::PowerSetting { .. }
                | StateKey::NvDrs { .. }
                | StateKey::Shell { .. }
        )
    })
}

fn scope_label(scope: Scope) -> String {
    match scope {
        Scope::Session { game } => game.id().to_string(),
        Scope::Standing => "standing".to_string(),
    }
}

fn has_driver_key(spec: &TweakSpec) -> bool {
    spec.sets
        .iter()
        .any(|(k, _)| matches!(k, StateKey::NvDrs { .. }))
}

/// NIC property and DSCP tweaks: `Standing`, applied through the shell
/// helper, and they briefly drop the link.
fn is_standing_network(spec: &TweakSpec) -> bool {
    spec.id.starts_with("nic_")
        || spec.id.starts_with("dscp_")
        || (spec.cadence == Cadence::Standing
            && spec
                .sets
                .iter()
                .any(|(k, _)| matches!(k, StateKey::Shell { .. })))
}

fn needs_elevation(spec: &TweakSpec) -> bool {
    spec.sets.iter().any(|(k, _)| {
        matches!(
            k,
            StateKey::ServiceRunning { .. }
                | StateKey::Registry {
                    hive: Hive::Hklm,
                    ..
                }
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn powercfg_list_guids_are_found_in_any_language() {
        let text = "Existing Power Schemes (* Active)\n-----------------------------------\n\
            Power Scheme GUID: 381b4222-f694-41f0-9685-ff5bb260df2e  (Balanced) *\n\
            Power Scheme GUID: 8C5E7FDA-E8BF-4A96-9A85-A6E23A8C635C  (High performance)\n\
            Schema d'alimentation GUID : e9a42b02-d5df-448d-aa00-03f14749eb61  (Ultimate)\n";
        assert_eq!(
            parse_powercfg_list(text),
            [
                "381b4222-f694-41f0-9685-ff5bb260df2e",
                "8c5e7fda-e8bf-4a96-9a85-a6e23a8c635c",
                "e9a42b02-d5df-448d-aa00-03f14749eb61"
            ]
        );
    }

    #[test]
    fn powercfg_list_ignores_junk_and_never_panics() {
        for t in [
            "",
            "no guids here",
            "381b4222-f694-41f0-9685-ff5bb260df2", // one short
            "381b4222-f694-41f0-9685-ff5bb260df2e0", // one long (hex runs on)
            "381b4222_f694_41f0_9685_ff5bb260df2e", // wrong separators
            "é381b4222-f694-41f0-9685-ff5bb260df2", // multibyte at the edge
            "\u{0}\u{0}",
        ] {
            assert!(parse_powercfg_list(t).is_empty(), "{t:?}");
        }
        assert_eq!(
            parse_powercfg_list("x{381b4222-f694-41f0-9685-ff5bb260df2e}y").len(),
            1
        );
    }

    #[test]
    fn plain_guid_strips_braces_and_case() {
        assert_eq!(plain_guid(" {ABC-1} "), "abc-1");
    }

    // ---- the explicit-request path (Part B calls it; pinned here)

    use std::sync::{Arc, Mutex};

    use p0und_core::catalogue::find;
    use p0und_core::regval::RegValue;
    use p0und_core::state::FakeSystem;

    struct Count(Arc<Mutex<usize>>);

    impl SettingsNotifier for Count {
        fn notify_mouse_changed(&mut self) -> Result<(), String> {
            *self.0.lock().unwrap() += 1;
            Ok(())
        }
    }

    struct Elevated;

    impl Elevation for Elevated {
        fn is_elevated(&self) -> bool {
            true
        }
    }

    fn rig(
        name: &str,
    ) -> (
        std::path::PathBuf,
        SessionManager<FakeSystem>,
        Applier,
        Arc<Mutex<usize>>,
    ) {
        let dir = std::env::temp_dir().join(format!(
            "p0und-applier-ut-{}-{name}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let journal = Journal::open(&dir).unwrap();
        let calls = Arc::new(Mutex::new(0));
        let applier = Applier::new(
            Box::new(NoPowerSchemes),
            Box::new(Count(calls.clone())),
            Box::new(Elevated),
            Box::new(NoDrsBackup),
            Box::new(NoDrsTarget),
            None,
            Some(CatalogueInputs::default()),
            Vec::new(),
            None,
        );
        let sm = SessionManager::new(FakeSystem::new(), journal, applier.specs());
        (dir, sm, applier, calls)
    }

    fn ids(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn explicit_mode_applies_a_standing_tweak_and_tells_the_session_about_the_pointer() {
        let (dir, mut sm, mut ap, calls) = rig("mouse");
        sm.activate(Game::Fortnite);
        let mut notes = Vec::new();

        // Auto refuses it; Explicit applies it.
        let out = ap.apply_ids(
            &mut sm,
            Game::Fortnite,
            &ids(&["mouse_accel_off"]),
            ApplyMode::Auto,
            &mut notes,
        );
        assert!(out.applied.is_empty() && out.skipped.len() == 1, "{out:?}");
        assert_eq!(*calls.lock().unwrap(), 0);
        let out = ap.apply_ids(
            &mut sm,
            Game::Fortnite,
            &ids(&["mouse_accel_off"]),
            ApplyMode::Explicit,
            &mut notes,
        );
        assert_eq!(out.applied, ["mouse_accel_off"], "{out:?} {notes:?}");
        assert_eq!(*calls.lock().unwrap(), 1, "told after the apply");
        assert!(Applier::mouse_pending(sm.journal()));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn explicit_win32_priority_separation_that_already_reads_the_target_is_skipped() {
        let (dir, mut sm, mut ap, _calls) = rig("prio");
        sm.activate(Game::Fortnite);
        let key = find("win32_priority_separation").unwrap().sets[0].0.clone();
        let mut notes = Vec::new();
        sm.sys_mut()
            .write(&key, &RegValue::Dword(0x26).encode())
            .unwrap();
        let out = ap.apply_ids(
            &mut sm,
            Game::Fortnite,
            &ids(&["win32_priority_separation"]),
            ApplyMode::Explicit,
            &mut notes,
        );
        assert!(out.applied.is_empty(), "{out:?}");
        assert!(out.skipped[0].1.contains("already equal"), "{out:?}");
        assert!(sm.journal().pending().is_empty());

        sm.sys_mut()
            .write(&key, &RegValue::Dword(0x2).encode())
            .unwrap();
        let out = ap.apply_ids(
            &mut sm,
            Game::Fortnite,
            &ids(&["win32_priority_separation"]),
            ApplyMode::Explicit,
            &mut notes,
        );
        assert_eq!(out.applied, ["win32_priority_separation"], "{out:?}");
        assert_eq!(
            sm.sys().read(&key).unwrap(),
            Some(RegValue::Dword(0x26).encode())
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
