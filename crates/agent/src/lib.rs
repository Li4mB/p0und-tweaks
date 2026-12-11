//! The background agent: detects games by process snapshot, applies each
//! game's profile while it runs, reverts it when it exits, and repairs
//! everything left over from a crash before doing anything else.
//!
//! Anti-cheat safety: the agent only ever reads process NAMES from a
//! snapshot (`p0und_win::proc::snapshot`). It never opens a handle to any
//! process, game or otherwise.
//!
//! Idle footprint: the process wakes only for a poll deadline or a real
//! event. The loop thread blocks in one `recv_timeout` on a single event
//! channel until the next poll is due; pipe clients reach that channel
//! through a dedicated accept thread that blocks in the kernel with no
//! timeout at all, and tray commands through the tray callback. There is no
//! timer anywhere faster than the poll interval.
//!
//! Poll intervals: [`IDLE_POLL_MS`] (8 s) while no game runs,
//! [`ACTIVE_POLL_MS`] (5 s) while one does, never below [`MIN_POLL_MS`].
//! Game start detection may therefore be a few seconds late, which is
//! harmless (the player is still in menus). A stop needs two consecutive
//! absent polls, so tweaks are reverted about 10 s after a game exits, and a
//! transient gap shorter than that (a quick restart) is ignored.
//!
//! Process source ([`choose_process_source`], logged once at start): when
//! the ETW session can be created (elevated agent), a poll reads the live
//! table that `p0und_win::etw::ProcWatcher` keeps from process start/stop
//! events, which costs a table clone (microseconds), with a full snapshot
//! reconcile every [`RECONCILE_EVERY`]. Otherwise each poll takes a Toolhelp
//! snapshot (measured at about 9 ms, which is 3.9 CPU s/hour at the 8 s
//! idle poll: over the 1 s/hour budget, hence the event table). Neither
//! opens a handle to any process.
//!
//! Controllers: dev mode, background demotion, stretch and vibrance are
//! driven by [`lifecycle`] (injected through [`AgentParts`], all hosts
//! behind traits); the profile's tweaks are applied by [`applier`]; launcher
//! processes are recognised by [`launchers`]. The foreground window arrives
//! as [`Event::Foreground`] on the same single event channel.

pub mod applier;
mod handlers;
pub mod launchers;
pub mod lifecycle;
pub mod prod;

pub use applier::{
    parse_powercfg_list, CatalogueInputs, DrsBackup, DrsTarget, Elevation, NoDrsBackup,
    NoDrsTarget, NoNotifier, NoPowerSchemes, NotElevated, PowerSchemes, SettingsNotifier,
};
pub use lifecycle::{
    AgentParts, Clock, VibrancePart, DEFAULT_ARM_TIMEOUT, DEFAULT_PREVIEW_TIMEOUT,
    DEFAULT_TEST_DEADLINE, MAX_NOTICES,
};

use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use p0und_core::devmode::{DevModeConfig, ProcInfo};
use p0und_core::engine::RevertReport;
use p0und_core::game::Game;
use p0und_core::hw::HardwareReport;
use p0und_core::ipc::{decode_request, encode, Request, Response};
use p0und_core::journal::Journal;
use p0und_core::session::{GameEvent, GameTracker, Profile, SessionManager};
use p0und_core::state::SystemState;
use p0und_core::tweak::TweakSpec;
use p0und_win::pipe::{connect, default_pipe_name, PipeConn, PipeServer};
use p0und_win::tray::{
    attach_parent_console, current_thread_id, launch_ui, post_quit, run_tray, TrayCommand,
};

use crate::lifecycle::Lifecycle;

/// Poll interval while no game is running. Start detection may lag by up to
/// this much, which is harmless: the player is still in menus.
pub const IDLE_POLL_MS: u64 = 8000;
/// Poll interval while a game is running. A stop needs two consecutive
/// absent polls, so tweaks are reverted about 10 s after the game exits and
/// a shorter gap (a quick restart) is ignored.
pub const ACTIVE_POLL_MS: u64 = 5000;
/// No poll interval is ever shorter than this (idle budget: no timer faster
/// than 2 s).
pub const MIN_POLL_MS: u64 = 2000;
/// How long `--smoke` waits for a running agent's Status reply.
pub const SMOKE_STATUS_WAIT_MS: u32 = 3000;
/// A pipe connection is closed after this much silence from the client.
pub const CONN_IDLE_MS: u32 = 1000;
/// A pipe connection is closed after this long in total, so a chatty client
/// can never keep the agent from polling for long. Clients reconnect.
pub const CONN_MAX_MS: u64 = 5000;

/// Log file name inside the log directory.
pub const LOG_FILE: &str = "agent.log";
/// The previous log, replaced at each rotation.
pub const LOG_OLD_FILE: &str = "agent.log.old";
/// The log is rotated once it reaches this size (256 KiB).
pub const LOG_ROTATE_BYTES: u64 = 256 * 1024;

/// A failed snapshot is logged at the start of a run of failures and then
/// every this many consecutive failures.
const SNAPSHOT_ERROR_LOG_EVERY: u64 = 30;

/// Process source: one complete snapshot per call, or an error.
pub type ProcSource = Box<dyn FnMut() -> io::Result<Vec<ProcInfo>> + Send>;

/// Everything the agent needs, injected so tests run against `FakeSystem`.
pub struct AgentDeps<S: SystemState> {
    pub sys: S,
    pub journal_dir: PathBuf,
    pub procs: ProcSource,
    pub specs: Vec<TweakSpec>,
    pub profiles: Vec<Profile>,
    /// Where `SetProfile` persists profiles.
    pub profiles_dir: PathBuf,
    /// Where `SetDevMode` persists `devmode.toml` (the settings directory).
    pub settings_dir: PathBuf,
    /// The games the user added, as read from `settings_dir`.
    pub games: p0und_core::games::GameList,
    /// Poll interval with no game running; raised to [`MIN_POLL_MS`] if lower.
    pub idle_poll_ms: u64,
    /// Poll interval with a game running; raised to [`MIN_POLL_MS`] if lower.
    pub active_poll_ms: u64,
    /// Directory for `agent.log`; `None` disables logging (tests).
    pub log_dir: Option<PathBuf>,
    /// Where the first standing apply stores `snapshot-start.json` (the local
    /// data folder); `None` disables it (tests).
    pub snapshot_dir: Option<PathBuf>,
    /// The controllers and their hosts (all optional; see [`AgentParts`]).
    pub parts: AgentParts,
    /// Set to true by [`choose_process_source_flagged`] when the process
    /// source is (or has fallen back to) snapshot polling instead of ETW.
    /// Reported in Status as `idle_mode` / `idle_over_budget`.
    pub polling_fallback: Arc<AtomicBool>,
}

impl<S: SystemState> AgentDeps<S> {
    /// Defaults: no specs, no profiles, default poll intervals, no log.
    pub fn new(sys: S, journal_dir: PathBuf, profiles_dir: PathBuf, procs: ProcSource) -> Self {
        AgentDeps {
            sys,
            journal_dir,
            procs,
            specs: Vec::new(),
            profiles: Vec::new(),
            settings_dir: profiles_dir.clone(),
            profiles_dir,
            games: p0und_core::games::GameList::default(),
            idle_poll_ms: IDLE_POLL_MS,
            active_poll_ms: ACTIVE_POLL_MS,
            log_dir: None,
            snapshot_dir: None,
            parts: AgentParts::default(),
            polling_fallback: Arc::new(AtomicBool::new(false)),
        }
    }
}

/// The agent state machine. Single-threaded: the loop owns it.
pub struct Agent<S: SystemState> {
    pub(crate) session: SessionManager<S>,
    pub(crate) life: Lifecycle<S>,
    /// The tweak applied for an A/B test, if any.
    pub(crate) test: Option<handlers::TestTweak>,
    /// When the running vibrance preview ends if it is not refreshed.
    pub(crate) preview_until: Option<Instant>,
    /// The last failure kept for Status (see `StatusInfo::last_error`).
    pub(crate) last_error: Option<String>,
    pub(crate) settings_dir: PathBuf,
    /// The most recent notes (decisions, skips, controller reports), also
    /// written to the log; oldest dropped past [`MAX_NOTICES`].
    notices: Vec<String>,
    tracker: GameTracker,
    pub(crate) procs: ProcSource,
    /// Shared with the process source (see [`AgentDeps::polling_fallback`]).
    pub(crate) polling_fallback: Arc<AtomicBool>,
    pub(crate) profiles_dir: PathBuf,
    /// The games the user added. Also the list in use
    /// (`p0und_core::games::activate`), which is what recognises them.
    pub(crate) games: p0und_core::games::GameList,
    recovered: RevertReport,
    snapshot_errors: u64,
    /// Consecutive failed snapshots (for log throttling).
    snapshot_error_run: u64,
    idle_poll: Duration,
    active_poll: Duration,
    log_dir: Option<PathBuf>,
    snapshot_dir: Option<PathBuf>,
    /// Session warnings already logged.
    warnings_logged: usize,
}

impl<S: SystemState> Agent<S> {
    /// Open the journal, build the session manager, load the profiles, then
    /// revert every pending session entry (crash recovery) BEFORE returning,
    /// so no poll can ever run first. The report is kept in
    /// [`recovered`](Self::recovered).
    pub fn start(deps: AgentDeps<S>) -> io::Result<Agent<S>> {
        let journal = Journal::open(&deps.journal_dir)?;
        let skipped = journal.skipped_lines();
        let (life, specs) = Lifecycle::new(deps.parts, deps.specs);
        let mut session = SessionManager::new(deps.sys, journal, specs);
        for p in deps.profiles {
            session.set_profile(p);
        }
        // From here on an added game's program counts as a game, and is
        // protected from process control like the built-in ones.
        p0und_core::games::activate(&deps.games.games);
        let mut agent = Agent {
            games: deps.games,
            session,
            life,
            test: None,
            preview_until: None,
            last_error: None,
            settings_dir: deps.settings_dir,
            notices: Vec::new(),
            tracker: GameTracker::new(),
            procs: deps.procs,
            polling_fallback: deps.polling_fallback,
            profiles_dir: deps.profiles_dir,
            recovered: RevertReport {
                reverted: 0,
                failed: Vec::new(),
            },
            snapshot_errors: 0,
            snapshot_error_run: 0,
            idle_poll: Duration::from_millis(deps.idle_poll_ms.max(MIN_POLL_MS)),
            active_poll: Duration::from_millis(deps.active_poll_ms.max(MIN_POLL_MS)),
            log_dir: deps.log_dir,
            snapshot_dir: deps.snapshot_dir,
            warnings_logged: 0,
        };
        agent.log(&format!(
            "agent {} starting (journal: {} unreadable lines skipped)",
            env!("CARGO_PKG_VERSION"),
            skipped
        ));
        // Crash recovery first: nothing else runs before the journal is clean.
        agent.recovered = agent
            .life
            .revert_notify(&mut agent.session, |s| s.recover());
        agent.log_report("crash recovery", &agent.recovered.clone());
        agent.flush_notes();
        Ok(agent)
    }

    /// What startup recovery reverted.
    /// The flag [`choose_process_source_flagged`] sets (tests flip it).
    pub fn polling_fallback_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.polling_fallback)
    }

    pub fn recovered(&self) -> &RevertReport {
        &self.recovered
    }

    pub fn session(&self) -> &SessionManager<S> {
        &self.session
    }

    pub fn session_mut(&mut self) -> &mut SessionManager<S> {
        &mut self.session
    }

    /// Give the system backend back without reverting anything. Tests use it
    /// to simulate an agent that died mid-session; a new agent started over
    /// the same journal and system then recovers.
    pub fn into_sys(self) -> S {
        self.session.into_sys()
    }

    /// The latest notes: tweaks skipped and why, controller reports,
    /// warnings (at most [`MAX_NOTICES`], oldest first). Each was also
    /// written to the log.
    pub fn notices(&self) -> &[String] {
        &self.notices
    }

    /// Whether a stretched display mode is armed for `game` (read from the
    /// journal, so another game's stop sweeping it is seen).
    pub fn is_stretch_armed(&mut self, game: Game) -> bool {
        self.life.is_stretch_armed(&mut self.session, game)
    }

    /// Replace the dev-mode config. An invalid config is refused and changes
    /// nothing. Switching it off while a game runs lifts the confinement at
    /// once.
    pub fn set_dev_config(&mut self, cfg: DevModeConfig) -> Result<(), String> {
        cfg.validate()?;
        self.life.set_dev_config(&mut self.session, cfg);
        self.flush_notes();
        Ok(())
    }

    /// The dev-mode config in effect.
    pub fn dev_config(&self) -> &DevModeConfig {
        self.life.dev_config()
    }

    /// The window of process `pid` came to the front (an
    /// [`Event::Foreground`]): drives vibrance. A pid missing from the last
    /// process list triggers one fresh list.
    pub fn on_foreground(&mut self, pid: u32) {
        if !self.life.has_vibrance() {
            return;
        }
        self.life
            .on_foreground(&mut self.session, pid, &mut *self.procs);
        self.flush_notes();
    }

    /// Show `percent` vibrance now without saving it (a UI preview).
    pub fn preview_vibrance(&mut self, percent: u8) -> Result<(), String> {
        self.life.preview_vibrance(percent)?;
        self.preview_until = Some((self.life.clock)() + self.life.preview_timeout);
        Ok(())
    }

    /// End a vibrance preview (also call it when the UI's pipe closes: a
    /// crash during a preview is not journalled by design).
    pub fn end_vibrance_preview(&mut self) {
        self.life.end_preview();
        self.preview_until = None;
        self.flush_notes();
    }

    /// The hardware report and catalogue inputs from the startup worker:
    /// the tweak catalogue is rebuilt for this PC.
    pub fn on_machine(&mut self, hardware: HardwareReport, inputs: CatalogueInputs) {
        self.life
            .set_machine(&mut self.session, Some(hardware), Some(inputs));
        self.flush_notes();
    }

    /// The startup hardware detection failed: tweaks that need hardware
    /// facts stay off, with this reason.
    pub fn on_machine_failed(&mut self, why: String) {
        self.log(&format!("hardware detection failed: {why}"));
        self.life.set_machine_failed(why);
        self.flush_notes();
    }

    /// Vibrance is configured (the foreground watcher is worth running).
    pub fn has_vibrance(&self) -> bool {
        self.life.has_vibrance()
    }

    /// Whether slow tweaks (services, power, driver) wait for their turn.
    pub fn has_slow_work(&self) -> bool {
        self.life.has_slow_work()
    }

    /// Run the next waiting slow tweak (one per call). Returns whether one
    /// ran. The loop calls this between events; a game stop drops the queue.
    pub fn step_slow(&mut self) -> bool {
        let ran = self.life.step_slow(&mut self.session).is_some();
        self.log_new_warnings();
        self.flush_notes();
        ran
    }

    /// Slow tweaks still waiting.
    pub fn slow_pending(&self) -> usize {
        self.life.slow_pending()
    }

    /// The tweak applied for an A/B test now.
    pub fn test_tweak(&self) -> Option<&str> {
        self.test.as_ref().map(|t| t.id.as_str())
    }

    /// Total failed snapshots since start.
    pub fn snapshot_errors(&self) -> u64 {
        self.snapshot_errors
    }

    /// Time until the next poll: [`IDLE_POLL_MS`] with no game active,
    /// [`ACTIVE_POLL_MS`] while any game is (or the configured overrides,
    /// never below [`MIN_POLL_MS`]).
    pub fn poll_interval(&self) -> Duration {
        if self.session.active().is_some() {
            self.active_poll
        } else {
            self.idle_poll
        }
    }

    /// Take one snapshot and act on the events it causes.
    ///
    /// A FAILED snapshot is counted and otherwise ignored: the tracker is not
    /// touched, because feeding it an empty list would look like "every game
    /// exited" and two of those revert a running game's tweaks. Errors while
    /// applying or reverting are logged; this never panics on them.
    pub fn poll_once(&mut self) -> Vec<GameEvent> {
        let procs = match (self.procs)() {
            Ok(p) => p,
            Err(e) => {
                self.snapshot_errors += 1;
                self.snapshot_error_run += 1;
                let run = self.snapshot_error_run;
                if run == 1 || run.is_multiple_of(SNAPSHOT_ERROR_LOG_EVERY) {
                    self.log(&format!(
                        "process snapshot failed ({run} in a row, {} total): {e}; games left as they were",
                        self.snapshot_errors
                    ));
                }
                return Vec::new();
            }
        };
        if self.snapshot_error_run > 0 {
            self.log(&format!(
                "process snapshots working again after {} failures",
                self.snapshot_error_run
            ));
            self.snapshot_error_run = 0;
        }

        let events = self.life.poll(&mut self.session, &mut self.tracker, procs);
        for ev in &events {
            match *ev {
                GameEvent::Started(g) => self.log(&format!("{} started", g.id())),
                GameEvent::Stopped(g) => {
                    // The stop reverted every Session entry of the game,
                    // the test tweak's included.
                    if self.test.as_ref().is_some_and(|t| t.game == g) {
                        self.test = None;
                    }
                }
            }
        }
        self.log_new_warnings();
        self.flush_notes();
        events
    }

    /// Answer one request. `RevertAll` reverts every pending entry (Session
    /// and Standing); tweaks then stay off until the next game start.
    /// `SetProfile` saves the profile first and only puts it in effect once
    /// it is on disk, so a failed save changes nothing.
    pub fn handle_request(&mut self, req: Request) -> Response {
        if let Err(e) = req.validate() {
            return Response::Error(e.to_string());
        }
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.dispatch(req)));
        match r {
            Ok(resp) => resp,
            Err(payload) => {
                let msg = format!("internal error: {}", panic_message(payload.as_ref()));
                self.log(&msg);
                Response::Error(msg)
            }
        }
    }

    pub(crate) fn revert_all(&mut self) -> Response {
        let report = self.life.revert_all(&mut self.session);
        self.log_report("revert all", &report);
        self.flush_notes();
        if report.failed.is_empty() {
            return Response::Ok;
        }
        let details: Vec<String> = report
            .failed
            .iter()
            .map(|(id, why)| format!("entry {id}: {why}"))
            .collect();
        Response::Error(format!(
            "revert all: {} reverted, {} failed: {}",
            report.reverted,
            report.failed.len(),
            details.join("; ")
        ))
    }

    /// Decode, validate and answer one request line; returns the encoded
    /// response line (no newline). Bad input yields an encoded
    /// `Response::Error`, never a panic.
    pub fn handle_line(&mut self, line: &str) -> String {
        match decode_request(line) {
            Ok(req) => encode(&self.handle_request(req)),
            Err(e) => encode(&Response::Error(e.to_string())),
        }
    }

    /// Serve one client: answer lines until it closes, is silent for
    /// [`CONN_IDLE_MS`], or [`CONN_MAX_MS`] have passed. A line that is not
    /// valid UTF-8 gets an error reply and the connection continues; a line
    /// over the size limit kills the connection (pipe contract). Every wait
    /// here is bounded (reads by the timeouts above, writes by the pipe's
    /// own 10 s write timeout).
    pub fn serve_connection(&mut self, conn: &mut PipeConn) {
        let deadline = Instant::now() + Duration::from_millis(CONN_MAX_MS);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            let wait = (left.as_millis() as u64).clamp(1, u64::from(CONN_IDLE_MS)) as u32;
            let reply = match conn.recv_line_timeout(wait) {
                Ok(Some(line)) => self.handle_line(&line),
                Ok(None) => return, // silence
                Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                    // Not UTF-8 (connection still usable) or over-long (the
                    // connection is dead and the send below fails).
                    encode(&Response::Error(e.to_string()))
                }
                Err(_) => return, // closed or broken
            };
            if conn.send_line(&reply).is_err() {
                return;
            }
        }
    }

    /// Clean exit: revert every pending session entry (like startup
    /// recovery) so nothing session-scoped outlives the agent. Standing
    /// entries stay.
    pub fn finish(&mut self) -> RevertReport {
        self.life.lift_controllers(&mut self.session);
        let report = self.life.revert_notify(&mut self.session, |s| s.recover());
        self.log_report("agent exiting", &report);
        self.flush_notes();
        report
    }

    /// Last resort after a panic: revert EVERY pending entry (Session and
    /// Standing). Never panics itself; a panic inside the revert is caught
    /// and reported as a failure.
    pub fn emergency_revert(&mut self) -> RevertReport {
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.life.revert_all(&mut self.session)
        }));
        let report = match r {
            Ok(report) => report,
            Err(payload) => RevertReport {
                reverted: 0,
                failed: vec![(
                    0,
                    format!("revert panicked: {}", panic_message(payload.as_ref())),
                )],
            },
        };
        self.log_report("emergency revert", &report);
        self.flush_notes();
        report
    }

    /// Log the lifecycle's notes and keep the latest in [`notices`](Self::notices).
    pub(crate) fn flush_notes(&mut self) {
        for n in self.life.take_notes() {
            self.log(&n);
            self.notices.push(n);
        }
        let over = self.notices.len().saturating_sub(MAX_NOTICES);
        if over > 0 {
            self.notices.drain(..over);
        }
    }

    /// Store the starting snapshot (see [`p0und_core::snapshot`]) unless one
    /// exists. Read-only on the system; a failure is logged and never blocks
    /// the apply.
    pub(crate) fn store_start_snapshot(&mut self) {
        let Some(dir) = self.snapshot_dir.clone() else {
            return;
        };
        if p0und_core::snapshot::path_in(&dir).exists() {
            return;
        }
        let mut hw = self.life.hardware().cloned().unwrap_or_default();
        if !self.life.hardware_ready() {
            hw.unreadable.push("hardware report not ready".to_string());
        }
        let today = if hw.detected_on.is_empty() {
            let stamp = p0und_core::bench::utc_stamp(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs()),
            );
            format!("{}-{}-{}", &stamp[..4], &stamp[4..6], &stamp[6..8])
        } else {
            hw.detected_on.clone()
        };
        let specs = self.session.specs().to_vec();
        let snap = p0und_core::snapshot::capture(self.session.sys(), &specs, &hw, &today);
        match p0und_core::snapshot::store_once(&dir, &snap) {
            Ok(true) => self.log("starting snapshot stored"),
            Ok(false) => {}
            Err(e) => self.log(&format!("starting snapshot not stored: {e}")),
        }
    }

    pub(crate) fn log(&self, line: &str) {
        if let Some(dir) = &self.log_dir {
            append_log(dir, line);
        }
    }

    fn log_report(&self, what: &str, r: &RevertReport) {
        self.log(&format!(
            "{what}: {} reverted, {} failed",
            r.reverted,
            r.failed.len()
        ));
        for (id, why) in &r.failed {
            self.log(&format!("{what}: entry {id} not reverted: {why}"));
        }
    }

    fn log_new_warnings(&mut self) {
        let warnings = self.session.warnings();
        for w in &warnings[self.warnings_logged.min(warnings.len())..] {
            self.log(&format!("warning: {w}"));
        }
        self.warnings_logged = warnings.len();
    }
}

/// Something that needs the agent loop's attention between polls.
pub enum Event {
    /// A pipe client connected (from the accept thread).
    Client(PipeConn),
    /// The user picked a tray menu item.
    Command(TrayCommand),
    /// The window of this process id came to the front (from the foreground
    /// watcher thread); drives vibrance.
    Foreground(u32),
    /// The startup hardware detection finished (from its worker thread).
    Machine(Box<(HardwareReport, CatalogueInputs)>),
    /// The startup hardware detection failed.
    MachineFailed(String),
}

/// Run the agent until `shutdown` is set or a `Quit` command arrives.
///
/// Each round: one [`Agent::poll_once`], then `recv_timeout` on `events`
/// until the next poll deadline (from [`Agent::poll_interval`], measured
/// with `Instant`). Clients are served right away (bounded by
/// [`CONN_MAX_MS`]); `RevertAll` is handled as the request; `Quit` sets
/// `shutdown`; `OpenUi` is the binary's job and ignored here. The thread is
/// otherwise asleep in that one kernel wait: it wakes only for a real event
/// or the poll deadline. If every sender is gone it sleeps to the deadline.
/// On exit, session tweaks are reverted ([`Agent::finish`]).
pub fn run_agent_loop<S: SystemState>(
    agent: &mut Agent<S>,
    shutdown: &AtomicBool,
    events: &Receiver<Event>,
) {
    'rounds: while !shutdown.load(Ordering::SeqCst) {
        agent.poll_once();
        let next_poll = Instant::now() + agent.poll_interval();
        loop {
            if shutdown.load(Ordering::SeqCst) {
                break 'rounds;
            }
            let left = next_poll.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            // Slow tweaks wait their turn between events: look at the
            // channel without waiting, then run ONE of them. Otherwise sleep
            // until the poll, or the earliest preview/test deadline (which
            // exists only while one is active).
            let slow = agent.has_slow_work();
            let wait = if slow {
                Duration::ZERO
            } else {
                agent.wake_in().map_or(left, |w| w.min(left))
            };
            match events.recv_timeout(wait) {
                Ok(Event::Client(mut conn)) => agent.serve_connection(&mut conn),
                Ok(Event::Command(TrayCommand::RevertAll)) => {
                    if let Response::Error(e) = agent.handle_request(Request::RevertAll) {
                        agent.log(&format!("tray revert all: {e}"));
                    }
                }
                Ok(Event::Command(TrayCommand::Quit)) => {
                    // Quit reverts everything, standing changes included. A
                    // failure stays in the log and in Status (`last_error`).
                    if let Response::Error(e) = agent.handle_request(Request::RevertAll) {
                        agent.log(&format!("quit: revert all: {e}"));
                    }
                    shutdown.store(true, Ordering::SeqCst);
                }
                Ok(Event::Command(TrayCommand::OpenUi)) => {}
                Ok(Event::Foreground(pid)) => agent.on_foreground(pid),
                Ok(Event::Machine(m)) => {
                    let (hardware, inputs) = *m;
                    agent.on_machine(hardware, inputs);
                }
                Ok(Event::MachineFailed(why)) => agent.on_machine_failed(why),
                Err(RecvTimeoutError::Timeout) => {
                    agent.check_deadlines();
                    if slow {
                        agent.step_slow();
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    agent.check_deadlines();
                    if slow {
                        agent.step_slow();
                    } else {
                        std::thread::sleep(wait);
                    }
                }
            }
        }
    }
    agent.finish();
}

/// How the supervised loop ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoopExit {
    Clean,
    /// The loop panicked; the panic message. Everything was reverted.
    Panicked(String),
}

impl LoopExit {
    /// Process exit code: 0 for a clean exit, 3 after a panic (so a
    /// restart-on-failure policy restarts the agent).
    pub fn exit_code(&self) -> i32 {
        match self {
            LoopExit::Clean => 0,
            LoopExit::Panicked(_) => 3,
        }
    }
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic payload".to_string()
    }
}

/// [`run_agent_loop`] with a safety net: if it panics, the panic is logged
/// and [`Agent::emergency_revert`] restores everything, so a bug can never
/// leave tweaks applied after the agent stops working.
pub fn run_supervised<S: SystemState>(
    agent: &mut Agent<S>,
    shutdown: &AtomicBool,
    events: &Receiver<Event>,
) -> LoopExit {
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run_agent_loop(agent, shutdown, events)
    }));
    match r {
        Ok(()) => LoopExit::Clean,
        Err(payload) => {
            let msg = panic_message(payload.as_ref());
            agent.log(&format!("agent loop panicked: {msg}; reverting everything"));
            agent.emergency_revert();
            LoopExit::Panicked(msg)
        }
    }
}

/// Accept pipe clients until `shutdown` is set, forwarding each one as
/// [`Event::Client`]. Blocks in the kernel with no timeout, so it costs no
/// wake-ups; to stop it, set `shutdown` and connect once to the pipe.
fn accept_clients(mut server: PipeServer, tx: Sender<Event>, shutdown: Arc<AtomicBool>) {
    let mut failing = false;
    while !shutdown.load(Ordering::SeqCst) {
        match server.accept_timeout(u32::MAX) {
            Ok(Some(conn)) => {
                failing = false;
                if shutdown.load(Ordering::SeqCst) || tx.send(Event::Client(conn)).is_err() {
                    return;
                }
            }
            Ok(None) => {}
            Err(e) => {
                if !failing {
                    log(&format!("pipe accept failed: {e}"));
                    failing = true;
                }
                // Never retry in a tight loop.
                std::thread::sleep(Duration::from_millis(ACCEPT_RETRY_MS));
            }
        }
    }
}

/// Pause before retrying after a failed accept.
const ACCEPT_RETRY_MS: u64 = 5000;

// ------------------------------------------------------------------- log

/// Append one timestamped line to `<dir>/agent.log`, first rotating it to
/// `agent.log.old` (replacing any older one) once it has reached
/// [`LOG_ROTATE_BYTES`]. Creates `dir`. Every failure is ignored: logging
/// must never take the agent down.
pub fn append_log(dir: &Path, line: &str) {
    let _ = std::fs::create_dir_all(dir);
    let path = dir.join(LOG_FILE);
    if std::fs::metadata(&path).is_ok_and(|m| m.len() >= LOG_ROTATE_BYTES) {
        let _ = std::fs::rename(&path, dir.join(LOG_OLD_FILE));
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "{} {}", utc_timestamp(SystemTime::now()), line);
    }
}

/// [`append_log`] into the real agent log directory (`local_data_dir()`).
pub fn log(line: &str) {
    if let Ok(dir) = p0und_win::paths::local_data_dir() {
        append_log(&dir, line);
    }
}

/// `YYYY-MM-DDTHH:MM:SSZ`.
fn utc_timestamp(t: SystemTime) -> String {
    let secs = t
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (days, rem) = (secs / 86_400, secs % 86_400);
    // Civil-from-days (Howard Hinnant's algorithm), days since 1970-01-01.
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

// ------------------------------------------------------------------ main

const USAGE: &str = "usage: p0und-agent [--no-tray | --smoke]
  (default)  tray icon on the main thread, agent loop on a worker thread
  --no-tray  run the agent loop on the main thread without a tray icon
  --smoke    print the agent's Status as JSON and exit: asks the running
             agent if there is one, else recovers, polls once, reverts
             session tweaks again and exits (no pipe served, no tray)";

/// The binary's entry point. Returns the process exit code.
///
/// The binary uses the Windows GUI subsystem (no console window at login);
/// paths that print attach to the parent's console first, best effort.
pub fn main_entry(args: Vec<String>) -> i32 {
    let mut no_tray = false;
    let mut smoke = false;
    for a in args.iter().skip(1) {
        match a.as_str() {
            "--no-tray" => no_tray = true,
            "--smoke" => smoke = true,
            "--help" | "-h" => {
                attach_parent_console();
                println!("{USAGE}");
                return 0;
            }
            other => {
                attach_parent_console();
                eprintln!("unknown argument {other:?}\n{USAGE}");
                return 2;
            }
        }
    }
    install_panic_log_hook();
    if smoke {
        attach_parent_console();
        let code = run_smoke(&default_pipe_name(), real_deps, &mut io::stdout());
        let _ = io::stdout().flush();
        code
    } else {
        if no_tray {
            attach_parent_console();
        }
        run_default(no_tray)
    }
}

/// Log every panic with its location before the default hook runs.
fn install_panic_log_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        log(&format!("panic: {info}"));
        previous(info);
    }));
}

/// How often an event-fed process table is reconciled with a full snapshot.
pub const RECONCILE_EVERY: Duration = Duration::from_secs(300);

/// A live process table (the ETW [`p0und_win::etw::ProcWatcher`]; faked in
/// tests).
pub trait LiveProcs: Send {
    fn processes(&self) -> Vec<ProcInfo>;
    fn reconcile(&self) -> io::Result<usize>;
    fn lost_events(&self) -> u64;
    fn is_running(&self) -> bool;
    fn consumer_exit_code(&self) -> Option<u32>;
}

impl LiveProcs for p0und_win::etw::ProcWatcher {
    fn processes(&self) -> Vec<ProcInfo> {
        p0und_win::etw::ProcWatcher::processes(self)
    }
    fn reconcile(&self) -> io::Result<usize> {
        p0und_win::etw::ProcWatcher::reconcile(self)
    }
    fn lost_events(&self) -> u64 {
        p0und_win::etw::ProcWatcher::lost_events(self)
    }
    fn is_running(&self) -> bool {
        p0und_win::etw::ProcWatcher::is_running(self)
    }
    fn consumer_exit_code(&self) -> Option<u32> {
        p0und_win::etw::ProcWatcher::consumer_exit_code(self)
    }
}

/// Choose the process source once, at start, and log the choice.
///
/// If `start` gives a live table: logs "process source: etw" and returns a
/// source that answers from the table (a clone, microseconds) and, once
/// `reconcile_every` has passed since the last time, first reconciles it
/// with a full snapshot (also the only time the lost-event counters are
/// read; a rise is logged). A failed reconcile is logged once per run of
/// failures and the table is still returned. If the table's consumer ever
/// stops, the watcher is dropped (its session stopped) and the source
/// switches to `poll` for good, logged once.
///
/// If `start` fails: logs "process source: polling (<error>)" and returns
/// `poll` unchanged.
pub fn choose_process_source<W: LiveProcs + 'static>(
    start: impl FnOnce() -> io::Result<W>,
    poll: ProcSource,
    reconcile_every: Duration,
    log: impl Fn(&str) + Send + 'static,
) -> ProcSource {
    choose_process_source_flagged(start, poll, reconcile_every, log, Arc::default())
}

/// [`choose_process_source`] that also sets `polling` to true when the source
/// is, or becomes, snapshot polling (the ETW session could not start, or its
/// consumer stopped), so Status can tell the user the idle budget may be
/// exceeded. The reason is logged both times.
pub fn choose_process_source_flagged<W: LiveProcs + 'static>(
    start: impl FnOnce() -> io::Result<W>,
    mut poll: ProcSource,
    reconcile_every: Duration,
    log: impl Fn(&str) + Send + 'static,
    polling: Arc<AtomicBool>,
) -> ProcSource {
    let watcher = match start() {
        Ok(w) => w,
        Err(e) => {
            polling.store(true, Ordering::Relaxed);
            log(&format!(
                "process source: polling ({e}); idle CPU may exceed the budget, run the elevated agent so ETW starts"
            ));
            return poll;
        }
    };
    log("process source: etw");
    let mut watcher = Some(watcher);
    let mut last_reconcile = Instant::now();
    let mut reconcile_failing = false;
    let mut lost_seen = 0u64;
    Box::new(move || {
        if let Some(w) = &watcher {
            if w.is_running() {
                if last_reconcile.elapsed() >= reconcile_every {
                    last_reconcile = Instant::now();
                    let lost = w.lost_events();
                    if lost > lost_seen {
                        log(&format!(
                            "process events lost: {} since the last check ({lost} total); reconciling",
                            lost - lost_seen
                        ));
                        lost_seen = lost;
                    }
                    match w.reconcile() {
                        Ok(_) if reconcile_failing => {
                            log("process table reconcile working again");
                            reconcile_failing = false;
                        }
                        Ok(_) => {}
                        Err(e) if !reconcile_failing => {
                            log(&format!(
                                "process table reconcile failed: {e}; using the event table"
                            ));
                            reconcile_failing = true;
                        }
                        Err(_) => {}
                    }
                }
                return Ok(w.processes());
            }
            let code = w
                .consumer_exit_code()
                .map_or_else(|| "unknown".to_string(), |c| c.to_string());
            polling.store(true, Ordering::Relaxed);
            log(&format!(
                "process source: polling (event consumer stopped, code {code})"
            ));
            watcher = None; // stops the session
        }
        poll()
    })
}

/// Real dependencies ([`prod::build_parts`] for the hosts): `WinSystem`, the journal in `local_data_dir()\journal`,
/// profiles in `app_data_dir()\profiles` (malformed ones logged and
/// skipped), logging to `local_data_dir()`, and the process source from
/// [`choose_process_source`]: the ETW table when the session can be created
/// (elevated), else names-only snapshot polling.
fn real_deps() -> io::Result<AgentDeps<p0und_win::sysstate::WinSystem>> {
    let local = p0und_win::paths::local_data_dir()?;
    let app_dir = p0und_win::paths::app_data_dir()?;
    let profiles_dir = p0und_core::session::profiles_dir(&app_dir);
    let mut profiles = Vec::new();
    let (games, notes) = p0und_core::games::GameList::load_or_set_aside(&app_dir);
    for line in notes {
        append_log(&local, &format!("added games: {line}"));
    }
    let every_game = p0und_core::game::BUILT_IN
        .into_iter()
        .chain(games.games.iter().map(|g| g.game()));
    for game in every_game {
        match Profile::load(&profiles_dir, game) {
            Ok(Some(p)) => profiles.push(p),
            Ok(None) => {}
            Err(e) => append_log(&local, &format!("{} profile skipped: {e}", game.id())),
        }
    }
    let log_dir = local.clone();
    let polling_fallback = Arc::new(AtomicBool::new(false));
    let procs = choose_process_source_flagged(
        p0und_win::etw::ProcWatcher::start,
        Box::new(p0und_win::proc::snapshot),
        RECONCILE_EVERY,
        move |line| append_log(&log_dir, line),
        Arc::clone(&polling_fallback),
    );
    let mut deps = AgentDeps::new(
        p0und_win::sysstate::WinSystem::new(),
        local.join("journal"),
        profiles_dir,
        procs,
    );
    deps.polling_fallback = polling_fallback;
    deps.parts = prod::build_parts(&app_dir, &local, &profiles);
    deps.profiles = profiles;
    deps.games = games;
    deps.settings_dir = app_dir;
    deps.log_dir = Some(local.clone());
    deps.snapshot_dir = Some(local);
    Ok(deps)
}

/// `--smoke`, with the pipe and dependencies injectable for tests.
///
/// Takes the single-instance guard FIRST by binding `pipe_path` (never
/// served). If another agent owns it, the journal is not touched at all:
/// the running agent is asked for its Status, which is printed (or
/// "agent running (status unavailable)"). Otherwise: build the agent (crash
/// recovery), poll once, print Status, then [`Agent::finish`] so smoke never
/// leaves a session tweak applied, and release the guard. Writes one line to
/// `out`; returns the exit code.
pub fn run_smoke<S: SystemState>(
    pipe_path: &str,
    make_deps: impl FnOnce() -> io::Result<AgentDeps<S>>,
    out: &mut dyn Write,
) -> i32 {
    let guard = match PipeServer::bind(pipe_path) {
        Ok(g) => g,
        Err(e) if e.kind() == io::ErrorKind::AddrInUse => {
            let line = query_running_agent(pipe_path)
                .unwrap_or_else(|| "agent running (status unavailable)".to_string());
            let _ = writeln!(out, "{line}");
            return 0;
        }
        Err(e) => {
            eprintln!("p0und-agent: cannot create pipe {pipe_path}: {e}");
            return 1;
        }
    };
    let mut agent = match make_deps().and_then(Agent::start) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("p0und-agent: cannot start: {e}");
            return 1;
        }
    };
    let r = agent.recovered().clone();
    eprintln!(
        "recovery: {} reverted, {} failed",
        r.reverted,
        r.failed.len()
    );
    agent.poll_once();
    let _ = writeln!(out, "{}", encode(&agent.handle_request(Request::Status)));
    agent.finish();
    drop(agent);
    drop(guard);
    0
}

/// Ask the agent owning `pipe_path` for its Status; the reply line if it is
/// a Status, else `None`.
fn query_running_agent(pipe_path: &str) -> Option<String> {
    let mut c = connect(pipe_path).ok()?;
    c.send_line(&encode(&Request::Status)).ok()?;
    let line = c.recv_line_timeout(SMOKE_STATUS_WAIT_MS).ok()??;
    match p0und_core::ipc::decode::<Response>(&line) {
        Ok(Response::Status(_)) => Some(line),
        _ => None,
    }
}

fn run_default(no_tray: bool) -> i32 {
    // Single instance: the pipe name is per user and only one process can
    // own it, so bind it before anything else.
    let pipe_name = default_pipe_name();
    let server = match PipeServer::bind(&pipe_name) {
        Ok(s) => s,
        Err(e) if e.kind() == io::ErrorKind::AddrInUse => {
            log("another p0und agent is already running; exiting");
            return 0;
        }
        Err(e) => {
            log(&format!("cannot create pipe {pipe_name}: {e}; exiting"));
            return 1;
        }
    };
    let mut agent = match real_deps().and_then(Agent::start) {
        Ok(a) => a,
        Err(e) => {
            log(&format!("cannot start: {e}"));
            return 1;
        }
    };
    let shutdown = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel::<Event>();
    // The foreground watcher and the one-shot hardware detection, on their
    // own threads; kept until this function returns.
    let _background = prod::start_background(
        tx.clone(),
        agent.has_vibrance(),
        p0und_win::paths::local_data_dir().ok(),
    );

    let accept_thread = {
        let (tx, shutdown) = (tx.clone(), Arc::clone(&shutdown));
        std::thread::Builder::new()
            .name("p0und-pipe-accept".into())
            .spawn(move || accept_clients(server, tx, shutdown))
    };
    let accept_thread = match accept_thread {
        Ok(h) => h,
        Err(e) => {
            log(&format!("cannot start the pipe thread: {e}"));
            agent.finish();
            return 1;
        }
    };
    let stop_accepting = |shutdown: &AtomicBool| {
        shutdown.store(true, Ordering::SeqCst);
        // Wake the accept thread; join only if that worked, never hang.
        match connect(&pipe_name) {
            Ok(c) => {
                let _ = accept_thread.join();
                drop(c);
            }
            Err(e) => log(&format!("could not wake the pipe thread: {e}")),
        }
    };

    if no_tray {
        let exit = run_supervised(&mut agent, &shutdown, &rx);
        stop_accepting(&shutdown);
        return exit.exit_code();
    }

    let main_thread = current_thread_id();
    let worker_shutdown = Arc::clone(&shutdown);
    let worker = std::thread::Builder::new()
        .name("p0und-agent-loop".into())
        .spawn(move || {
            let exit = run_supervised(&mut agent, &worker_shutdown, &rx);
            if exit != LoopExit::Clean {
                // End the tray so the process exits with a failure code.
                for _ in 0..50 {
                    if post_quit(main_thread).is_ok() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
            exit
        });
    let worker = match worker {
        Ok(h) => h,
        Err(e) => {
            log(&format!("cannot start the agent thread: {e}"));
            stop_accepting(&shutdown);
            return 1;
        }
    };

    let exe = std::env::current_exe().ok();
    let tray_tx = tx.clone();
    let tray = run_tray(move |cmd| match cmd {
        TrayCommand::OpenUi => match &exe {
            Some(exe) => {
                if let Err(e) = launch_ui(exe) {
                    log(&e.to_string());
                }
            }
            None => log("cannot open the UI: agent path unknown"),
        },
        other => {
            if tray_tx.send(Event::Command(other)).is_err() {
                // The agent loop is gone: nothing left to drive, so quit.
                log("agent loop is not running; closing the tray");
                let _ = post_quit(current_thread_id());
            }
        }
    });
    if let Err(e) = tray {
        // Keep protecting the machine without a tray; the loop runs until
        // the process ends or the loop itself fails.
        log(&format!("tray unavailable ({e}); running without it"));
        let exit = worker.join().unwrap_or(LoopExit::Panicked("join".into()));
        stop_accepting(&shutdown);
        return exit.exit_code();
    }
    // Quit reverts everything and sets `shutdown` itself; the flag is set
    // here only if the loop is already gone.
    let _ = tx.send(Event::Command(TrayCommand::Quit));
    let exit = worker
        .join()
        .unwrap_or_else(|_| LoopExit::Panicked("agent thread".into()));
    stop_accepting(&shutdown);
    exit.exit_code()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_timestamp_formats_known_instants() {
        assert_eq!(utc_timestamp(UNIX_EPOCH), "1970-01-01T00:00:00Z");
        let t = UNIX_EPOCH + Duration::from_secs(951_782_400 + 3_661); // 2000-02-29
        assert_eq!(utc_timestamp(t), "2000-02-29T01:01:01Z");
        let t = UNIX_EPOCH + Duration::from_secs(1_794_441_599); // 2026-11-11
        assert_eq!(utc_timestamp(t), "2026-11-11T23:59:59Z");
    }

    // ------------------------------------------------ process source choice

    use std::sync::atomic::AtomicUsize;
    use std::sync::Mutex;

    fn info(pid: u32) -> ProcInfo {
        ProcInfo {
            pid,
            ppid: 0,
            image: format!("p{pid}.exe"),
        }
    }

    #[derive(Clone, Default)]
    struct FakeWatcher {
        reconciles: Arc<AtomicUsize>,
        reconcile_fails: Arc<AtomicBool>,
        stopped: Arc<AtomicBool>,
        lost: Arc<AtomicUsize>,
        dropped: Arc<AtomicBool>,
    }

    struct FakeHandle(FakeWatcher);

    impl Drop for FakeHandle {
        fn drop(&mut self) {
            self.0.dropped.store(true, Ordering::SeqCst);
        }
    }

    impl LiveProcs for FakeHandle {
        fn processes(&self) -> Vec<ProcInfo> {
            vec![info(1)]
        }
        fn reconcile(&self) -> io::Result<usize> {
            self.0.reconciles.fetch_add(1, Ordering::SeqCst);
            if self.0.reconcile_fails.load(Ordering::SeqCst) {
                Err(io::Error::other("snapshot broke"))
            } else {
                Ok(0)
            }
        }
        fn lost_events(&self) -> u64 {
            self.0.lost.load(Ordering::SeqCst) as u64
        }
        fn is_running(&self) -> bool {
            !self.0.stopped.load(Ordering::SeqCst)
        }
        fn consumer_exit_code(&self) -> Option<u32> {
            self.0.stopped.load(Ordering::SeqCst).then_some(1223)
        }
    }

    type Lines = Arc<Mutex<Vec<String>>>;

    fn logger() -> (Lines, impl Fn(&str) + Send + 'static) {
        let lines: Lines = Arc::default();
        let l = Arc::clone(&lines);
        (lines, move |s: &str| l.lock().unwrap().push(s.to_string()))
    }

    fn polling(count: Arc<AtomicUsize>) -> ProcSource {
        Box::new(move || {
            count.fetch_add(1, Ordering::SeqCst);
            Ok(vec![info(999)])
        })
    }

    #[test]
    fn etw_source_is_used_when_the_watcher_starts() {
        let fake = FakeWatcher::default();
        let polls = Arc::new(AtomicUsize::new(0));
        let (lines, log) = logger();
        let f = fake.clone();
        let mut src = choose_process_source(
            move || Ok(FakeHandle(f)),
            polling(Arc::clone(&polls)),
            Duration::from_secs(3600),
            log,
        );
        assert_eq!(
            *lines.lock().unwrap(),
            vec!["process source: etw".to_string()]
        );
        for _ in 0..3 {
            assert_eq!(src().unwrap(), vec![info(1)]);
        }
        assert_eq!(polls.load(Ordering::SeqCst), 0, "no snapshot polling");
        assert_eq!(fake.reconciles.load(Ordering::SeqCst), 0, "not due yet");
        drop(src);
        assert!(
            fake.dropped.load(Ordering::SeqCst),
            "watcher dropped with the source"
        );
    }

    #[test]
    fn polling_is_used_and_logged_with_the_reason_when_start_fails() {
        let polls = Arc::new(AtomicUsize::new(0));
        let (lines, log) = logger();
        let mut src = choose_process_source(
            || -> io::Result<FakeHandle> { Err(p0und_win::etw::etw_error("StartTraceW", 5)) },
            polling(Arc::clone(&polls)),
            Duration::from_secs(300),
            log,
        );
        let l = lines.lock().unwrap().clone();
        assert_eq!(l.len(), 1, "{l:?}");
        assert!(l[0].starts_with("process source: polling ("), "{l:?}");
        assert!(l[0].contains("os error 5"), "{l:?}");
        assert_eq!(src().unwrap(), vec![info(999)]);
        assert_eq!(polls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn the_polling_flag_is_set_with_a_logged_reason_when_etw_cannot_start() {
        let flag = Arc::new(AtomicBool::new(false));
        let (lines, log) = logger();
        let _src = choose_process_source_flagged(
            || -> io::Result<FakeHandle> { Err(p0und_win::etw::etw_error("StartTraceW", 5)) },
            polling(Arc::default()),
            Duration::from_secs(300),
            log,
            Arc::clone(&flag),
        );
        assert!(flag.load(Ordering::SeqCst));
        let l = lines.lock().unwrap().clone();
        assert!(l[0].contains("may exceed the budget"), "{l:?}");
        assert!(l[0].contains("os error 5"), "{l:?}");
    }

    #[test]
    fn the_polling_flag_stays_clear_while_etw_runs() {
        let fake = FakeWatcher::default();
        let flag = Arc::new(AtomicBool::new(false));
        let (_lines, log) = logger();
        let f = fake.clone();
        let mut src = choose_process_source_flagged(
            move || Ok(FakeHandle(f)),
            polling(Arc::default()),
            Duration::from_secs(300),
            log,
            Arc::clone(&flag),
        );
        let _ = src();
        assert!(!flag.load(Ordering::SeqCst));
    }

    #[test]
    fn reconcile_runs_when_due_and_its_failure_is_logged_once() {
        let fake = FakeWatcher::default();
        fake.reconcile_fails.store(true, Ordering::SeqCst);
        let (lines, log) = logger();
        let f = fake.clone();
        let mut src = choose_process_source(
            move || Ok(FakeHandle(f)),
            polling(Arc::default()),
            Duration::ZERO, // due on every call
            log,
        );
        for _ in 0..3 {
            // The table is still returned when the reconcile fails.
            assert_eq!(src().unwrap(), vec![info(1)]);
        }
        assert_eq!(fake.reconciles.load(Ordering::SeqCst), 3);
        let l = lines.lock().unwrap().clone();
        let failures = l.iter().filter(|s| s.contains("reconcile failed")).count();
        assert_eq!(failures, 1, "{l:?}");
        // Recovery is logged once too.
        fake.reconcile_fails.store(false, Ordering::SeqCst);
        src().unwrap();
        src().unwrap();
        let l = lines.lock().unwrap().clone();
        assert_eq!(
            l.iter().filter(|s| s.contains("working again")).count(),
            1,
            "{l:?}"
        );
    }

    #[test]
    fn lost_events_are_logged_on_the_reconcile_tick() {
        let fake = FakeWatcher::default();
        let (lines, log) = logger();
        let f = fake.clone();
        let mut src = choose_process_source(
            move || Ok(FakeHandle(f)),
            polling(Arc::default()),
            Duration::ZERO,
            log,
        );
        src().unwrap();
        fake.lost.store(7, Ordering::SeqCst);
        src().unwrap();
        src().unwrap();
        let l = lines.lock().unwrap().clone();
        let lost: Vec<_> = l.iter().filter(|s| s.contains("lost")).collect();
        assert_eq!(lost.len(), 1, "{l:?}");
        assert!(lost[0].contains('7'), "{l:?}");
    }

    #[test]
    fn a_stopped_consumer_falls_back_to_polling_for_good() {
        let fake = FakeWatcher::default();
        let polls = Arc::new(AtomicUsize::new(0));
        let (lines, log) = logger();
        let f = fake.clone();
        let mut src = choose_process_source(
            move || Ok(FakeHandle(f)),
            polling(Arc::clone(&polls)),
            Duration::from_secs(3600),
            log,
        );
        assert_eq!(src().unwrap(), vec![info(1)]);
        fake.stopped.store(true, Ordering::SeqCst);
        assert_eq!(src().unwrap(), vec![info(999)]);
        assert_eq!(src().unwrap(), vec![info(999)]);
        assert_eq!(polls.load(Ordering::SeqCst), 2);
        assert!(fake.dropped.load(Ordering::SeqCst), "watcher released");
        let l = lines.lock().unwrap().clone();
        assert_eq!(
            l.iter()
                .filter(|s| s.starts_with("process source: polling"))
                .count(),
            1,
            "{l:?}"
        );
        assert!(l.last().unwrap().contains("1223"), "{l:?}");
    }

    #[test]
    fn unknown_arguments_are_rejected() {
        assert_eq!(main_entry(vec!["agent".into(), "--bogus".into()]), 2);
        assert_eq!(main_entry(vec!["agent".into(), "--help".into()]), 0);
    }
}
