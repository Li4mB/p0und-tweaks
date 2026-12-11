//! A/B test of one tweak, run from the UI process.
//!
//! The long frame captures run here, on a worker thread; the agent only
//! applies and reverts the tweak (`ApplyTweakTest`, `RevertTweakTest`), the
//! same split `p0und bench tweak` uses. The flow is core's `run_ab`: capture
//! the baseline set (A), apply the tweak, capture the tweak set (B), revert,
//! compare, store the verdict in `verdicts.json`.
//!
//! # Always revert
//!
//! [`RevertLatch`] is the one place that sends `ApplyTweakTest` and
//! `RevertTweakTest`. It sends the revert at most once per successful revert,
//! and at least once whatever happens after an apply was attempted:
//!
//! - `run_ab` reverts on every way out (success, capture error, cancel, a
//!   panic in the capture, a failed apply);
//! - a revert that failed is retried by the worker ([`RetryPolicy`]) and,
//!   because it stays owed, again when the window closes: the page keeps the
//!   [`AbHandle`] while [`AbHandle::revert_owed`] is true;
//! - closing the window calls [`AbHandle::shutdown`], which closes the latch
//!   (no apply can start after that) and reverts through it, so the worker's
//!   own revert later is a no-op. The worker cannot be interrupted in the
//!   middle of a 90 s capture and the process is about to exit.
//!   Worst case this waits for an apply that is in flight (up to 5 s) and
//!   then for the revert (up to 5 s): about 10 s;
//! - nothing reverts in a `Drop` on the UI thread. (The worker thread reverts
//!   if it panics.)
//!
//! A cancel, or a closed window, before the tweak was applied sends nothing:
//! nothing was changed. A cancel during the last capture discards that
//! result: no verdict is stored.
//!
//! If the whole UI process ends abnormally mid-test the tweak stays on until the
//! game exits (the agent reverts a test tweak then) or `p0und revert --all`
//! is run.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;

use p0und_cli::{capture_run, missing_presentmon_message};
use p0und_core::bench::{run_ab, utc_stamp, AbOptions, BenchError, Runner, TweakSwitch};
use p0und_core::compare::{RunSet, Verdict};
use p0und_core::game::Game;
use p0und_core::ipc::{Request, Response};
use p0und_core::stats::FrameStats;
use p0und_core::verdicts::VerdictStore;
use p0und_win::paths::local_data_dir;
use p0und_win::presentmon::PresentMon;

use crate::client::AgentApi;
use crate::vm::clean_message;

/// Length of each capture, as in `p0und bench tweak`.
pub const RUN_SECONDS: u32 = p0und_cli::TWEAK_RUN_SECONDS;

const CANCELLED: &str = "cancelled";
const CLOSING: &str = "the window is closing";
const RECOVERED: &str = "The test could not finish and its result was lost, but the tweak was switched back off after trying again. Please run it again.";

/// What to test.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AbJob {
    pub tweak_id: String,
    pub game: Game,
    pub opts: AbOptions,
    /// Length of each capture.
    pub seconds: u32,
}

impl AbJob {
    pub fn new(tweak_id: &str, game: Game) -> AbJob {
        AbJob {
            tweak_id: tweak_id.to_string(),
            game,
            opts: AbOptions::default(),
            seconds: RUN_SECONDS,
        }
    }

    /// Captures per set, warm-up included.
    pub fn captures_per_set(&self) -> usize {
        self.opts.warmup_runs + self.opts.runs
    }
}

/// Where the test is. `done` counts captures finished in the current set
/// (warm-up included).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbPhase {
    CapturingA { done: usize, total: usize },
    ApplyingB,
    CapturingB { done: usize, total: usize },
    RevertingB,
    Comparing,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AbResult {
    Done {
        verdict: Verdict,
        /// Mean of the baseline runs' 1% lows, fps.
        baseline_low1: f64,
        /// Mean of the tweak runs' 1% lows, fps.
        candidate_low1: f64,
    },
    /// The text is for the user and says what to do when the tweak may still
    /// be on.
    Failed(String),
    Cancelled,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AbEvent {
    Phase(AbPhase),
    Finished(AbResult),
}

/// Where events go. Called from the worker thread.
pub type SinkFn = Arc<dyn Fn(AbEvent) + Send + Sync>;

/// One frame capture of a running game.
pub trait FrameSource: Send + Sync {
    fn capture(&self, game: Game, seconds: u32, label: &str) -> Result<FrameStats, String>;
}

// ------------------------------------------------------------ the latch

#[derive(Default)]
struct LatchState {
    applied: bool,
    reverted: bool,
    /// The window is closing: no apply may start any more.
    closed: bool,
}

/// How often the worker retries a revert that failed, and how long it waits
/// before each try. Runs on the worker thread only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    pub tries: usize,
    pub gap: std::time::Duration,
}

impl RetryPolicy {
    /// No retries (tests).
    pub fn none() -> RetryPolicy {
        RetryPolicy {
            tries: 0,
            gap: std::time::Duration::ZERO,
        }
    }
}

impl Default for RetryPolicy {
    fn default() -> Self {
        RetryPolicy {
            tries: 3,
            gap: std::time::Duration::from_secs(2),
        }
    }
}

/// Sends `ApplyTweakTest` and `RevertTweakTest`, and remembers whether a
/// revert is owed. See the module docs.
pub struct RevertLatch {
    api: Arc<dyn AgentApi>,
    tweak_id: String,
    game: Game,
    state: Mutex<LatchState>,
    /// Mirror of `applied && !reverted`, written under the lock and read
    /// without it: the UI asks every frame and the lock is held across the
    /// agent call (up to 5 s), which must never freeze drawing.
    owed: AtomicBool,
}

fn reply_to_result(r: Result<Response, crate::client::ClientError>) -> Result<(), String> {
    match r {
        Ok(Response::Ok) => Ok(()),
        Ok(Response::Error(m)) => Err(clean_message(&m)),
        Ok(_) => Err("the agent sent a reply this window could not use".to_string()),
        Err(e) => Err(clean_message(&e.to_string())),
    }
}

impl RevertLatch {
    pub fn new(api: Arc<dyn AgentApi>, tweak_id: &str, game: Game) -> RevertLatch {
        RevertLatch {
            api,
            tweak_id: tweak_id.to_string(),
            game,
            state: Mutex::new(LatchState::default()),
            owed: AtomicBool::new(false),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, LatchState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Ask the agent to apply the tweak. From the moment this is called a
    /// revert is owed, even if the call fails (a timeout may hide an apply
    /// that landed).
    pub fn apply(&self) -> Result<(), String> {
        let mut s = self.lock();
        if s.closed {
            return Err(CLOSING.to_string());
        }
        s.applied = true;
        s.reverted = false;
        self.owed.store(true, Ordering::SeqCst);
        reply_to_result(self.api.call(Request::ApplyTweakTest {
            tweak_id: self.tweak_id.clone(),
            game: self.game,
        }))
    }

    /// Revert if an apply was attempted and no revert has succeeded yet.
    /// Otherwise a no-op that returns `Ok`. A failed revert stays owed.
    pub fn revert_once(&self) -> Result<(), String> {
        let mut s = self.lock();
        if !s.applied || s.reverted {
            return Ok(());
        }
        let r = reply_to_result(self.api.call(Request::RevertTweakTest {
            tweak_id: self.tweak_id.clone(),
        }));
        if r.is_ok() {
            s.reverted = true;
            self.owed.store(false, Ordering::SeqCst);
        }
        r
    }

    /// The window is closing: refuse every later apply, then revert if one
    /// is owed. The close is recorded first (under the lock), so an apply
    /// that was waiting for the lock is refused rather than sent after this
    /// revert.
    pub fn shutdown(&self) -> Result<(), String> {
        self.lock().closed = true;
        self.revert_once()
    }

    /// True once [`RevertLatch::shutdown`] has been called.
    pub fn is_closed(&self) -> bool {
        self.lock().closed
    }

    /// An apply was attempted and no revert has succeeded since. Never waits
    /// for the agent.
    pub fn revert_owed(&self) -> bool {
        self.owed.load(Ordering::SeqCst)
    }
}

/// Try a failed revert again, up to `retry.tries` times; true when nothing
/// is owed any more.
fn retry_revert(latch: &RevertLatch, retry: RetryPolicy) -> bool {
    for _ in 0..retry.tries {
        if !latch.revert_owed() {
            break;
        }
        if !retry.gap.is_zero() {
            thread::sleep(retry.gap);
        }
        let _ = latch.revert_once();
    }
    !latch.revert_owed()
}

// ------------------------------------------------------------ the flow

struct AgentSwitch<'a> {
    latch: &'a RevertLatch,
    cancel: &'a AtomicBool,
    sink: &'a SinkFn,
}

impl TweakSwitch for AgentSwitch<'_> {
    fn apply(&mut self) -> Result<(), String> {
        // A cancel that arrived while the last baseline capture was running
        // must not start an apply/revert cycle for nothing.
        if self.cancel.load(Ordering::SeqCst) || self.latch.is_closed() {
            return Err(CANCELLED.to_string());
        }
        (self.sink)(AbEvent::Phase(AbPhase::ApplyingB));
        self.latch.apply()
    }

    fn revert(&mut self) -> Result<(), String> {
        (self.sink)(AbEvent::Phase(AbPhase::RevertingB));
        let r = self.latch.revert_once();
        if r.is_ok() {
            (self.sink)(AbEvent::Phase(AbPhase::Comparing));
        }
        r
    }
}

struct UiRunner<'a> {
    source: &'a dyn FrameSource,
    job: &'a AbJob,
    cancel: &'a AtomicBool,
    latch: &'a RevertLatch,
    sink: &'a SinkFn,
    calls: usize,
}

impl UiRunner<'_> {
    fn stopped(&self) -> bool {
        self.cancel.load(Ordering::SeqCst) || self.latch.is_closed()
    }
}

impl Runner for UiRunner<'_> {
    fn run_once(&mut self, label: &str) -> Result<FrameStats, BenchError> {
        if self.stopped() {
            return Err(BenchError::Runner(CANCELLED.to_string()));
        }
        let total = self.job.captures_per_set();
        let (set, done) = (self.calls / total, self.calls % total);
        self.calls += 1;
        let phase = if set == 0 {
            AbPhase::CapturingA { done, total }
        } else {
            AbPhase::CapturingB { done, total }
        };
        (self.sink)(AbEvent::Phase(phase));
        let stats = self
            .source
            .capture(self.job.game, self.job.seconds, label)
            .map_err(BenchError::Runner)?;
        // A cancel during this capture throws its result away, so a stopped
        // test never stores a verdict (and never applies a tweak after the
        // last baseline capture).
        if self.stopped() {
            return Err(BenchError::Runner(CANCELLED.to_string()));
        }
        Ok(stats)
    }
}

fn mean_low1(set: &RunSet) -> f64 {
    if set.runs.is_empty() {
        return 0.0;
    }
    set.runs.iter().map(|r| r.low1_fps).sum::<f64>() / set.runs.len() as f64
}

/// Run the whole test on the calling thread, sending progress to `sink`, and
/// finish with exactly one `Finished` event. Never panics out.
#[allow(clippy::too_many_arguments)]
pub fn run_job(
    job: &AbJob,
    latch: &RevertLatch,
    source: &dyn FrameSource,
    results_dir: &Path,
    cancel: &AtomicBool,
    now_unix: i64,
    retry: RetryPolicy,
    sink: &SinkFn,
) {
    let mut store = VerdictStore::open(results_dir);
    let mut switch = AgentSwitch {
        latch,
        cancel,
        sink,
    };
    let mut runner = UiRunner {
        source,
        job,
        cancel,
        latch,
        sink,
        calls: 0,
    };
    let result = run_ab(
        &mut switch,
        &job.tweak_id,
        job.game,
        &mut runner,
        job.opts,
        &mut store,
        now_unix,
    );
    let outcome = match result {
        Ok(v) => AbResult::Done {
            verdict: v.verdict,
            baseline_low1: mean_low1(&v.baseline),
            candidate_low1: mean_low1(&v.candidate),
        },
        Err(e) => {
            // A revert that failed is tried again before the user is told.
            let owed = latch.revert_owed();
            let recovered = owed && retry_revert(latch, retry);
            let cancelled = cancel.load(Ordering::SeqCst) || latch.is_closed();
            match e {
                // Still owed: the text says how to undo the tweak by hand.
                BenchError::Switch(_) if latch.revert_owed() => AbResult::Failed(clean_failure(&e)),
                BenchError::Switch(_) if recovered => AbResult::Failed(RECOVERED.to_string()),
                _ if cancelled => AbResult::Cancelled,
                _ => AbResult::Failed(clean_failure(&e)),
            }
        }
    };
    sink(AbEvent::Finished(outcome));
}

fn clean_failure(e: &BenchError) -> String {
    // `clean_message` caps at 200 characters, which would cut the manual
    // recovery hint at the end of a revert failure, so only control
    // characters are removed here.
    e.to_string()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

// ------------------------------------------------------------ the worker

/// Lives on the worker thread: if that thread panics, undo the tweak from
/// there (never from the UI thread). In the normal case `run_job` has
/// already done everything and this does nothing.
struct PanicRevert(Arc<RevertLatch>);

impl Drop for PanicRevert {
    fn drop(&mut self) {
        if thread::panicking() {
            // A panic inside a drop that runs during unwinding would abort the
            // process, so this one is caught.
            let latch = &self.0;
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = latch.revert_once();
            }));
        }
    }
}

/// A running test: events to read, a cancel switch and the shutdown path.
pub struct AbHandle {
    cancel: Arc<AtomicBool>,
    latch: Arc<RevertLatch>,
    rx: Receiver<AbEvent>,
    /// A `Finished` event has been handed out.
    finished: AtomicBool,
}

impl AbHandle {
    /// Stop after the capture in progress (it cannot be interrupted) and
    /// revert the tweak.
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
    }

    /// The next event. If the worker is gone without ever sending `Finished`
    /// (it panicked outside the guards), that is reported once as a failure,
    /// with the manual recovery text when the tweak may still be on.
    pub fn try_recv(&self) -> Option<AbEvent> {
        match self.rx.try_recv() {
            Ok(e) => {
                if matches!(e, AbEvent::Finished(_)) {
                    self.finished.store(true, Ordering::SeqCst);
                }
                Some(e)
            }
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                if self.finished.swap(true, Ordering::SeqCst) {
                    return None;
                }
                let mut text = "The test stopped unexpectedly.".to_string();
                if self.revert_owed() {
                    text.push_str(" The tweak may still be on: run `p0und revert --all` in a terminal to switch it off.");
                }
                Some(AbEvent::Finished(AbResult::Failed(text)))
            }
        }
    }

    /// For closing the window (and for trying a revert again): cancel, close
    /// the latch so no apply can start, and revert the tweak now if it is on.
    /// Blocks for at most an in-flight apply plus the revert, each bounded by
    /// the agent reply wait (5 s): about 10 s in the worst case.
    pub fn shutdown(&self) -> Result<(), String> {
        self.cancel.store(true, Ordering::SeqCst);
        self.latch.shutdown()
    }

    /// A revert is still owed: the tweak may be on. The page keeps the handle
    /// while this is true so closing the window can try again.
    pub fn revert_owed(&self) -> bool {
        self.latch.revert_owed()
    }
}

/// Start `job` on its own thread. `wake` runs after each event is queued.
pub fn spawn_job(
    job: AbJob,
    api: Arc<dyn AgentApi>,
    source: Arc<dyn FrameSource>,
    results_dir: PathBuf,
    retry: RetryPolicy,
    wake: impl Fn() + Send + Sync + 'static,
) -> AbHandle {
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let latch = Arc::new(RevertLatch::new(api, &job.tweak_id, job.game));
    let wake = Arc::new(wake);
    let sink: SinkFn = {
        let tx = tx.clone();
        let wake = Arc::clone(&wake);
        Arc::new(move |e| {
            let _ = tx.send(e);
            wake();
        })
    };
    let spawned = thread::Builder::new()
        .name("p0und-ui-ab-test".to_string())
        .spawn({
            let (latch, cancel, sink) =
                (Arc::clone(&latch), Arc::clone(&cancel), Arc::clone(&sink));
            move || {
                let _guard = PanicRevert(Arc::clone(&latch));
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0));
                run_job(
                    &job,
                    &latch,
                    source.as_ref(),
                    &results_dir,
                    &cancel,
                    now,
                    retry,
                    &sink,
                );
            }
        });
    if let Err(e) = spawned {
        sink(AbEvent::Finished(AbResult::Failed(format!(
            "cannot start the test thread: {e}"
        ))));
    }
    AbHandle {
        cancel,
        latch,
        rx,
        finished: AtomicBool::new(false),
    }
}

// ------------------------------------------------------------ real capture

/// PresentMon captures into the results folder, through the same function
/// `p0und bench capture` uses.
pub struct PresentMonSource {
    pm: PresentMon,
    results_dir: PathBuf,
}

impl PresentMonSource {
    /// Find PresentMon in the tools folder. The error is the text to show.
    pub fn locate() -> Result<PresentMonSource, String> {
        let local = local_data_dir().map_err(|e| format!("cannot find the data folder: {e}"))?;
        match PresentMon::locate() {
            Some(pm) => Ok(PresentMonSource {
                pm,
                results_dir: local.join("results"),
            }),
            None => Err(missing_presentmon_message(&local.join("tools")).replace("p0und: ", "")),
        }
    }

    pub fn results_dir(&self) -> &Path {
        &self.results_dir
    }
}

impl FrameSource for PresentMonSource {
    fn capture(&self, game: Game, seconds: u32, label: &str) -> Result<FrameStats, String> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        capture_run(
            &self.pm,
            &self.results_dir,
            game,
            seconds,
            label,
            &utc_stamp(now),
        )
        .map(|r| r.stats)
    }
}
