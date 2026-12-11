//! The answer to every [`Request`] variant.
//!
//! Every handler returns a [`Response`]; failures are `Response::Error` with
//! a sentence the UI can show, never a panic ([`Agent::handle_request`]
//! additionally catches one). A request that is refused changes nothing.
//!
//! # Request semantics
//!
//! - `Status`: the version, the active game, pending journal entries, whether
//!   the agent is elevated, the adapter GUID and active power scheme once
//!   known, capability flags (`bench_tweak` lets `bench tweak` pre-check
//!   before its baseline run), the test tweak now applied and the game whose
//!   stretched mode is armed.
//! - `RevertAll`: reverts every journal entry, Session and Standing, ends a
//!   preview and drops the test tweak.
//! - `SetVibrance`: saves the percentage in the game's profile (atomically)
//!   and tells the controller (applied at once when the game is in front).
//! - `PreviewVibrance`: shows the level without saving. The preview ends
//!   after [`DEFAULT_PREVIEW_TIMEOUT`](crate::DEFAULT_PREVIEW_TIMEOUT)
//!   without a refresh (an agent-side deadline that exists only while a
//!   preview is active), on `RevertAll`, `SetVibrance`, and at exit. The UI
//!   asks once per connection, so the deadline, not the connection close, is
//!   what ends a forgotten preview.
//! - `SetProfile`: unknown tweak ids and unusable stretch values are refused;
//!   the profile is saved atomically first and takes effect at the next game
//!   start.
//! - `ApplyStretch`: parses the wire text, refuses while the game runs
//!   ("stretch needs the game closed"), stores the choice in the profile and
//!   arms the stretched mode now (the only way to arm Fortnite's, which has
//!   no launch-only process).
//! - `ApplyTweakTest` / `RevertTweakTest`: see [`Agent::apply_tweak_test`].
//! - `StartBench`: refused; captures run in the client (CLI or UI).
//! - `GetDevMode` / `SetDevMode`: the dev-mode settings file, validated and
//!   written atomically before they take effect on the next tick.
//! - `ApplyStandingTweak` / `RevertStandingTweak`: see
//!   [`Agent::apply_standing`].

use std::time::{Duration, Instant};

use p0und_core::catalogue::session::CONTROLLER_DRIVEN;
use p0und_core::game::Game;
use p0und_core::ipc::{BenchSpec, Capabilities, DevModeConfig, Request, Response, StatusInfo};
use p0und_core::journal::Scope;
use p0und_core::session::Profile;
use p0und_core::state::{StateKey, SystemState};
use p0und_core::tweak::Cadence;

use crate::applier::Applier;
use crate::lifecycle::parse_stretch;
use crate::Agent;

/// How long to wait before trying again when ending a preview or a test
/// tweak failed.
const RETRY_AFTER: Duration = Duration::from_secs(30);

/// The tweak applied for an A/B test.
#[derive(Debug, Clone)]
pub(crate) struct TestTweak {
    pub(crate) id: String,
    pub(crate) game: Game,
    pub(crate) deadline: Instant,
}

impl<S: SystemState> Agent<S> {
    /// Route one validated request.
    pub(crate) fn dispatch(&mut self, req: Request) -> Response {
        if let Some(Game::Custom(id)) = game_of(&req) {
            // A game number means something only while it is on the list.
            if !self.games.games.iter().any(|g| g.id == id) {
                return Response::Error("That game is not on the list.".to_string());
            }
        }
        match req {
            Request::Status => Response::Status(self.status()),
            Request::RevertAll => {
                self.test = None;
                self.preview_until = None;
                let r = self.revert_all();
                self.last_error = match &r {
                    Response::Error(e) => Some(e.clone()),
                    _ => None,
                };
                r
            }
            Request::SetVibrance { game, percent } => self.set_vibrance(game, percent),
            Request::PreviewVibrance { percent } => self.preview(percent),
            Request::SetProfile(p) => self.set_profile(p),
            Request::ApplyStretch { game, preset } => self.apply_stretch(game, &preset),
            Request::ApplyTweakTest { tweak_id, game } => self.apply_tweak_test(&tweak_id, game),
            Request::RevertTweakTest { tweak_id } => self.revert_tweak_test(&tweak_id),
            Request::StartBench(spec) => start_bench(&spec),
            Request::GetDevMode => match serde_json::to_value(self.dev_config()) {
                Ok(v) => Response::Json(v),
                Err(e) => Response::Error(format!("could not encode the dev mode settings: {e}")),
            },
            Request::SetDevMode(cfg) => self.set_dev_mode(cfg),
            Request::ApplyStandingTweak { tweak_id } => self.apply_standing(&tweak_id),
            Request::RevertStandingTweak { tweak_id } => self.revert_standing(&tweak_id),
            Request::ApplyProfileNow { game } => self.apply_profile_now(game),
            Request::RestoreNative { game } => self.restore_native(game),
            Request::AddGame { name, path } => self.add_game(&name, &path),
            Request::RemoveGame { game } => self.remove_game(game),
        }
    }

    fn status(&mut self) -> StatusInfo {
        let inputs = self.life.inputs().cloned();
        // Read fresh: the user may have switched plans since the agent
        // started (one `powercfg` call).
        let scheme_now = match self.session.sys().read(&StateKey::ActivePowerScheme) {
            Ok(Some(s)) => Some(
                s.trim()
                    .trim_matches(|c| c == '{' || c == '}')
                    .to_ascii_lowercase(),
            ),
            _ => None,
        };
        let armed_stretch = p0und_core::game::all()
            .into_iter()
            .find(|g| self.life.is_stretch_armed(&mut self.session, *g));
        let polling = self
            .polling_fallback
            .load(std::sync::atomic::Ordering::Relaxed);
        StatusInfo {
            agent_version: env!("CARGO_PKG_VERSION").to_string(),
            active_game: self.session.active(),
            pending_entries: self.session.journal().pending().len(),
            elevated: self.life.is_elevated(),
            adapter_guid: inputs.as_ref().and_then(|i| i.adapter_guid.clone()),
            active_scheme: scheme_now
                .or_else(|| inputs.as_ref().and_then(|i| i.active_scheme.clone())),
            capabilities: Capabilities {
                bench_tweak: true,
                standing_apply: true,
                stretch: self.life.has_stretch(),
                vibrance: self.life.vibrance_working(),
                dev_mode: self.life.has_dev(),
            },
            test_tweak: self.test.as_ref().map(|t| t.id.clone()),
            armed_stretch,
            hardware_ready: self.life.hardware_ready(),
            hardware_error: self.life.hardware_error().map(String::from),
            last_error: self.last_error.clone(),
            idle_mode: if polling { "polling" } else { "etw" }.to_string(),
            idle_over_budget: polling,
            active_tweaks: {
                let mut ids: Vec<String> = self
                    .session
                    .journal()
                    .pending()
                    .iter()
                    .map(|e| e.tweak_id.clone())
                    .collect();
                ids.sort();
                ids.dedup();
                ids
            },
            added_games: self.games.games.clone(),
        }
    }

    // ---------------------------------------------------------- added games

    /// Add a game to the list (see [`Request::AddGame`]). The path is
    /// checked and stored; it is never opened or run here.
    fn add_game(&mut self, name: &str, path: &str) -> Response {
        // Not in the middle of a game: the new program becomes protected at
        // once, and quiet mode may be holding that very program down, which
        // could then not be put back until it closes.
        if self.session.active().is_some() {
            return Response::Error("Close your game first, then add the new one.".to_string());
        }
        let mut list = self.games.clone();
        let added = match list.add(name, path) {
            Ok(g) => g,
            Err(e) => return Response::Error(e),
        };
        if let Err(e) = list.save(&self.settings_dir) {
            let msg = format!("could not save the list of games: {e}");
            self.log(&msg);
            return Response::Error(msg);
        }
        // A game that had this number before must not hand its choices on.
        self.forget(added.game());
        self.games = list;
        p0und_core::games::activate(&self.games.games);
        self.log(&format!(
            "game added: {} is {}",
            added.game().id(),
            added.exe()
        ));
        match serde_json::to_value(&added) {
            Ok(v) => Response::Json(v),
            Err(e) => Response::Error(e.to_string()),
        }
    }

    /// Take an added game off the list (see [`Request::RemoveGame`]).
    ///
    /// Also while its program is open: a program added by mistake (a
    /// launcher that never closes) must not be stuck on the list. From then
    /// on that program is no game, so the next looks at the process list
    /// read it as closed and put back everything of its session. For a game
    /// that is not open, whatever was applied for it ahead of time is put
    /// back here.
    fn remove_game(&mut self, game: Game) -> Response {
        let Game::Custom(id) = game else {
            return Response::Error(format!("{} is built in and cannot be removed", game.id()));
        };
        if !self.session.active_games().contains(&game) {
            // A screen change waiting for this game must not outlive it.
            let disarmed = self.life.disarm_explicit(&mut self.session, game);
            let swept = self.life.revert_notify(&mut self.session, |s| {
                s.engine()
                    .revert_where(|e| e.scope == Scope::Session { game })
            });
            self.flush_notes();
            if let Err(e) = disarmed {
                return Response::Error(format!("the screen could not be put back: {e}"));
            }
            if !swept.failed.is_empty() {
                return Response::Error(format!(
                    "{} change(s) made for the game could not be undone",
                    swept.failed.len()
                ));
            }
        }
        let mut list = self.games.clone();
        list.remove(id);
        if let Err(e) = list.save(&self.settings_dir) {
            let msg = format!("could not save the list of games: {e}");
            self.log(&msg);
            return Response::Error(msg);
        }
        self.games = list;
        p0und_core::games::activate(&self.games.games);
        self.forget(game);
        self.log(&format!("game removed: {}", game.id()));
        Response::Ok
    }

    /// Drop everything saved for `game`: its profile (file and memory) and
    /// its colour setting.
    fn forget(&mut self, game: Game) {
        let file = self.profiles_dir.join(format!("{}.toml", game.id()));
        match std::fs::remove_file(&file) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => self.log(&format!("could not delete {}: {e}", file.display())),
        }
        self.session.set_profile(Profile::new(game));
        if self.life.has_vibrance() {
            if let Err(e) = self.life.set_saved(&mut self.session, game, None) {
                self.log(&format!("vibrance: {e}"));
            }
            self.flush_notes();
        }
    }

    /// Replace `game`'s profile after saving it.
    fn save_profile(&mut self, p: Profile) -> Result<(), String> {
        match p.save(&self.profiles_dir) {
            Ok(()) => {
                self.log(&format!("profile for {} updated", p.game.id()));
                self.session.set_profile(p);
                Ok(())
            }
            Err(e) => {
                let msg = format!("could not save the {} profile: {e}", p.game.id());
                self.log(&msg);
                Err(msg)
            }
        }
    }

    fn profile_of(&self, game: Game) -> Profile {
        self.session
            .profile(game)
            .cloned()
            .unwrap_or_else(|| Profile::new(game))
    }

    // -------------------------------------------------------------- profile

    fn set_profile(&mut self, p: Profile) -> Response {
        for id in &p.tweak_ids {
            if !CONTROLLER_DRIVEN.contains(&id.as_str())
                && !self.session.specs().iter().any(|s| s.id == id.as_str())
            {
                return Response::Error(format!(
                    "unknown tweak '{id}': it is not in the catalogue"
                ));
            }
        }
        if let Some(raw) = &p.stretch {
            if parse_stretch(raw).is_none() {
                return Response::Error(format!("'{raw}' is not a known stretch choice"));
            }
        }
        let game = p.game;
        let new_percent = p.vibrance_percent;
        let old_percent = self.session.profile(game).and_then(|x| x.vibrance_percent);
        if let Err(e) = self.save_profile(p) {
            return Response::Error(e);
        }
        if new_percent != old_percent && self.life.has_vibrance() {
            if let Err(e) = self.life.set_saved(&mut self.session, game, new_percent) {
                self.log(&format!("vibrance: {e}"));
            }
            self.flush_notes();
        }
        Response::Ok
    }

    /// Back to the native resolution and scaling (see
    /// [`Request::RestoreNative`]). The saved choice is cleared first so a
    /// failed undo cannot be re-armed by the next launch.
    fn restore_native(&mut self, game: Game) -> Response {
        if self.session.active_games().contains(&game) || self.life.game_running(game) {
            return Response::Error("close the game first, then go back to native".to_string());
        }
        let mut p = self.profile_of(game);
        if p.stretch.take().is_some() {
            if let Err(e) = self.save_profile(p) {
                return Response::Error(e);
            }
        }
        let r = self.life.disarm_explicit(&mut self.session, game);
        self.flush_notes();
        match r {
            Ok(_) => Response::Ok,
            Err(e) => Response::Error(format!(
                "{e}; run `p0und revert --all` if the screen is still stretched"
            )),
        }
    }

    // ------------------------------------------------------------- vibrance

    fn set_vibrance(&mut self, game: Game, percent: u8) -> Response {
        if !self.life.has_vibrance() {
            return Response::Error("vibrance is not available on this PC".to_string());
        }
        let mut p = self.profile_of(game);
        p.vibrance_percent = Some(percent);
        if let Err(e) = self.save_profile(p) {
            return Response::Error(e);
        }
        // A saved value replaces whatever was being previewed.
        self.preview_until = None;
        self.life.end_preview();
        let r = self.life.set_saved(&mut self.session, game, Some(percent));
        self.flush_notes();
        match r {
            Ok(()) => Response::Ok,
            Err(e) => Response::Error(format!("saved, but the level could not be set now: {e}")),
        }
    }

    fn preview(&mut self, percent: u8) -> Response {
        match self.life.preview_vibrance(percent) {
            Ok(()) => {
                self.preview_until = Some((self.life.clock)() + self.life.preview_timeout);
                Response::Ok
            }
            Err(e) => Response::Error(e),
        }
    }

    // -------------------------------------------------------------- stretch

    fn apply_stretch(&mut self, game: Game, preset: &str) -> Response {
        let Some(choice) = parse_stretch(preset) else {
            return Response::Error(format!("'{preset}' is not a known stretch choice"));
        };
        if self.session.active_games().contains(&game) || self.life.game_running(game) {
            return Response::Error("stretch needs the game closed".to_string());
        }
        let mut p = self.profile_of(game);
        p.stretch = Some(choice.to_wire());
        if let Err(e) = self.save_profile(p) {
            return Response::Error(e);
        }
        let r = self.life.arm_explicit(&mut self.session, game, &choice);
        self.flush_notes();
        match r {
            Ok(_) => Response::Ok,
            Err(e) => Response::Error(format!("saved the choice, but it is not armed: {e}")),
        }
    }

    // ------------------------------------------------------------- dev mode

    fn set_dev_mode(&mut self, cfg: DevModeConfig) -> Response {
        if let Err(e) = cfg.validate() {
            return Response::Error(e);
        }
        if let Err(e) = cfg.save(&self.settings_dir) {
            let msg = format!("could not save the dev mode settings: {e}");
            self.log(&msg);
            return Response::Error(msg);
        }
        match self.set_dev_config(cfg) {
            Ok(()) => Response::Ok,
            Err(e) => Response::Error(e),
        }
    }

    // ---------------------------------------------------------- test tweaks

    /// Apply a catalogue tweak for an A/B test, with `Scope::Session { game }`
    /// so that the game's exit, the deadline or crash recovery reverts it.
    ///
    /// Refused when: the named game is not active; another test tweak is
    /// applied; the id is unknown, a Standing tweak, one that needs a restart
    /// or one run by a controller; the game's profile already applied it
    /// (the baseline must be measured without it); or the applier skips or
    /// fails it (hardware, elevation, a missing service). Once applied the
    /// agent reverts it by itself after the test deadline (15 minutes) if the
    /// client never sends `RevertTweakTest`.
    pub(crate) fn apply_tweak_test(&mut self, id: &str, game: Game) -> Response {
        if !self.session.active_games().contains(&game) {
            return Response::Error(format!(
                "{} is not running: a tweak can only be tested while the game runs",
                game.id()
            ));
        }
        if let Some(t) = &self.test {
            return Response::Error(format!(
                "another test tweak ({}) is still applied: revert it first",
                t.id
            ));
        }
        let Some(spec) = self.session.specs().iter().find(|s| s.id == id).cloned() else {
            return Response::Error(format!("unknown tweak '{id}'"));
        };
        if CONTROLLER_DRIVEN.contains(&id) {
            return Response::Error(format!(
                "'{id}' is run by a controller and cannot be tested this way"
            ));
        }
        if spec.cadence == Cadence::Standing {
            return Response::Error(format!(
                "'{id}' is a standing tweak: it is not applied for a test"
            ));
        }
        if spec.needs_reboot {
            return Response::Error(format!("'{id}' needs a restart and cannot be tested"));
        }
        if self.life.slow_has(id) {
            return Response::Error(format!(
                "'{id}' is still queued by the game's profile: wait until it has been applied, or switch it off first"
            ));
        }
        let already = self
            .session
            .journal()
            .pending()
            .iter()
            .any(|e| e.tweak_id == id);
        if already {
            return Response::Error(format!(
                "'{id}' is already applied (by the game's profile): switch it off first"
            ));
        }
        let out = self
            .life
            .apply_auto(&mut self.session, game, &[id.to_string()]);
        self.flush_notes();
        if out.applied.iter().any(|a| a == id) {
            self.test = Some(TestTweak {
                id: id.to_string(),
                game,
                deadline: (self.life.clock)() + self.life.test_deadline,
            });
            return Response::Ok;
        }
        let why = out
            .skipped
            .iter()
            .chain(out.failed.iter())
            .find(|(t, _)| t == id)
            .map_or_else(|| "it could not be applied".to_string(), |(_, w)| w.clone());
        Response::Error(format!("'{id}' was not applied: {why}"))
    }

    /// Revert the test tweak. Nothing applied (already reverted by the
    /// game's exit or the deadline) is `Ok`; a different tweak under test is
    /// refused and left alone. A revert that fails keeps the test tweak
    /// recorded, so the deadline retries it.
    pub(crate) fn revert_tweak_test(&mut self, id: &str) -> Response {
        let Some(t) = self.test.clone() else {
            return Response::Ok;
        };
        if t.id != id {
            return Response::Error(format!(
                "the tweak under test is '{}', not '{id}'; nothing was reverted",
                t.id
            ));
        }
        match self.revert_test_entries(&t) {
            Ok(()) => {
                self.test = None;
                Response::Ok
            }
            Err(e) => Response::Error(e),
        }
    }

    fn revert_test_entries(&mut self, t: &TestTweak) -> Result<(), String> {
        let (id, scope) = (t.id.clone(), Scope::Session { game: t.game });
        let report = self.life.revert_notify(&mut self.session, |s| {
            s.engine()
                .revert_where(|e| e.tweak_id == id && e.scope == scope)
        });
        self.flush_notes();
        if report.failed.is_empty() {
            Ok(())
        } else {
            let details: Vec<String> = report
                .failed
                .iter()
                .map(|(i, why)| format!("entry {i}: {why}"))
                .collect();
            Err(format!(
                "could not revert '{}': {}; it will be retried and reverted when the game exits",
                t.id,
                details.join("; ")
            ))
        }
    }

    // -------------------------------------------------------- apply now

    /// Apply the saved profile's per-game tweaks now (see
    /// [`Request::ApplyProfileNow`]). Same rules as at game start (the
    /// automatic ones: no Standing or restart-needing tweaks, no controller
    /// tweaks), minus anything already applied or under test. Entries are
    /// `Scope::Session { game }`, so the game's exit, `RevertAll` and a
    /// restart of the agent all undo them.
    pub(crate) fn apply_profile_now(&mut self, game: Game) -> Response {
        let test_id = self.test.as_ref().map(|t| t.id.clone());
        let fresh = Applier::not_yet_applied(
            self.session.journal(),
            Scope::Session { game },
            self.profile_of(game).tweak_ids,
        );
        let ids: Vec<String> = fresh
            .into_iter()
            .filter(|id| {
                !CONTROLLER_DRIVEN.contains(&id.as_str())
                    && test_id.as_deref() != Some(id.as_str())
                    && !self.life.slow_has(id)
            })
            .collect();
        if ids.is_empty() {
            return Response::Json(serde_json::json!({
                "applied": 0,
                "message": "Nothing new to apply: the profile's tweaks are already on, or none are switched on.",
            }));
        }
        let out = self.life.apply_auto(&mut self.session, game, &ids);
        self.flush_notes();
        let problems: Vec<String> = out
            .skipped
            .iter()
            .chain(out.failed.iter())
            .map(|(t, w)| format!("{t}: {w}"))
            .collect();
        let mut message = format!("Applied {} tweak(s).", out.applied.len());
        if !problems.is_empty() {
            message.push_str(&format!(" Not applied: {}.", problems.join("; ")));
        }
        Response::Json(serde_json::json!({
            "applied": out.applied.len(),
            "message": message,
        }))
    }

    // ------------------------------------------------------ standing tweaks

    /// Apply a Standing (or restart-needing) catalogue tweak once, because
    /// the user asked. Refused while any game is active (adapter changes
    /// drop the link), for an unknown or per-game tweak, or when it is
    /// already applied. The response says when a restart is required.
    pub(crate) fn apply_standing(&mut self, id: &str) -> Response {
        if let Some(g) = self.session.active() {
            return Response::Error(format!(
                "{} is running: apply standing changes when no game is running",
                g.id()
            ));
        }
        // A game that is loading is not in the session yet: look now.
        if let Ok(list) = (self.procs)() {
            if let Some(g) = list.iter().find_map(|p| Game::from_image(&p.image)) {
                return Response::Error(format!(
                    "{} is loading: apply standing changes when no game is running",
                    g.id()
                ));
            }
        }
        if CONTROLLER_DRIVEN.contains(&id) {
            return Response::Error(format!("'{id}' is run by a controller"));
        }
        let Some(spec) = self.session.specs().iter().find(|s| s.id == id).cloned() else {
            return Response::Error(format!("unknown tweak '{id}'"));
        };
        if spec.cadence != Cadence::Standing && !spec.needs_reboot {
            return Response::Error(format!(
                "'{id}' is a per-game tweak: switch it on in a game's profile instead"
            ));
        }
        if self
            .session
            .journal()
            .pending()
            .iter()
            .any(|e| e.tweak_id == id)
        {
            return Response::Error(format!("'{id}' is already applied"));
        }
        self.store_start_snapshot();
        let out = self
            .life
            .apply_explicit(&mut self.session, Scope::Standing, &[id.to_string()]);
        self.flush_notes();
        if out.applied.iter().any(|a| a == id) {
            let message = if spec.needs_reboot {
                format!("'{id}' applied; restart required for it to take effect")
            } else {
                format!("'{id}' applied")
            };
            return Response::Json(serde_json::json!({
                "applied": true,
                "restart_required": spec.needs_reboot,
                "message": message,
            }));
        }
        let why = out
            .skipped
            .iter()
            .chain(out.failed.iter())
            .find(|(t, _)| t == id)
            .map_or_else(|| "it could not be applied".to_string(), |(_, w)| w.clone());
        Response::Error(format!("'{id}' was not applied: {why}"))
    }

    /// Undo [`apply_standing`](Self::apply_standing). Not applied is `Ok`.
    pub(crate) fn revert_standing(&mut self, id: &str) -> Response {
        if let Some(g) = self.session.active() {
            return Response::Error(format!(
                "{} is running: change standing settings when no game is running",
                g.id()
            ));
        }
        let id_owned = id.to_string();
        let report = self.life.revert_notify(&mut self.session, |s| {
            s.engine()
                .revert_where(|e| e.tweak_id == id_owned && e.scope == Scope::Standing)
        });
        self.flush_notes();
        if !report.failed.is_empty() {
            let details: Vec<String> = report
                .failed
                .iter()
                .map(|(i, why)| format!("entry {i}: {why}"))
                .collect();
            return Response::Error(format!("could not revert '{id}': {}", details.join("; ")));
        }
        let restart = self
            .session
            .specs()
            .iter()
            .any(|s| s.id == id && s.needs_reboot)
            && report.reverted > 0;
        if restart {
            return Response::Json(serde_json::json!({
                "reverted": true,
                "restart_required": true,
                "message": format!("'{id}' reverted; restart required for it to take effect"),
            }));
        }
        Response::Ok
    }

    // ------------------------------------------------------------ deadlines

    /// How long until the earliest deadline (preview, test tweak), by the
    /// agent's clock; `None` when nothing is active (so the loop has no
    /// timer at all then).
    pub fn wake_in(&self) -> Option<Duration> {
        let now = (self.life.clock)();
        [self.preview_until, self.test.as_ref().map(|t| t.deadline)]
            .into_iter()
            .flatten()
            .min()
            .map(|d| d.saturating_duration_since(now))
    }

    /// End the preview and revert the test tweak when their deadlines have
    /// passed. A failure is noted and retried later.
    pub fn check_deadlines(&mut self) {
        let now = (self.life.clock)();
        if self.preview_until.is_some_and(|d| d <= now) {
            self.life.end_preview();
            self.preview_until = if self.life.preview_active() {
                Some(now + RETRY_AFTER)
            } else {
                None
            };
            self.flush_notes();
        }
        let expired = self.test.clone().filter(|t| t.deadline <= now);
        if let Some(t) = expired {
            match self.revert_test_entries(&t) {
                Ok(()) => {
                    self.life.push_note(format!(
                        "test tweak '{}' reverted: its {} s deadline passed without a revert request",
                        t.id,
                        self.life.test_deadline.as_secs()
                    ));
                    self.test = None;
                }
                Err(e) => {
                    self.life.push_note(e);
                    if let Some(cur) = self.test.as_mut() {
                        cur.deadline = now + RETRY_AFTER;
                    }
                }
            }
            self.flush_notes();
        }
    }
}

fn start_bench(_spec: &BenchSpec) -> Response {
    Response::Error(
        "the agent does not run captures: use `p0und bench` in a terminal or the Bench page in the p0und window, which call the agent only to apply a tweak"
            .to_string(),
    )
}

/// The game a request is about, if it names one.
fn game_of(req: &Request) -> Option<Game> {
    match req {
        Request::SetVibrance { game, .. }
        | Request::ApplyStretch { game, .. }
        | Request::ApplyTweakTest { game, .. }
        | Request::ApplyProfileNow { game }
        | Request::RestoreNative { game }
        | Request::RemoveGame { game } => Some(*game),
        Request::SetProfile(p) => Some(p.game),
        Request::StartBench(spec) => Some(spec.game),
        Request::Status
        | Request::RevertAll
        | Request::PreviewVibrance { .. }
        | Request::RevertTweakTest { .. }
        | Request::GetDevMode
        | Request::SetDevMode(_)
        | Request::ApplyStandingTweak { .. }
        | Request::RevertStandingTweak { .. }
        | Request::AddGame { .. } => None,
    }
}
