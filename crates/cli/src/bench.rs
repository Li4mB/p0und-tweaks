//! `p0und bench capture` and `p0und bench tweak`.
//!
//! `bench capture` runs PresentMon for a game, then summarises the CSV. The
//! flow is [`bench_capture`], which takes a [`Capturer`] so tests can use a
//! fake that writes a CSV. [`bench_capture_command`] is the real wiring:
//! locate PresentMon in the tools folder, capture into the results folder,
//! timestamp the file name.
//!
//! `bench tweak` is the A/B test of one tweak. The long PresentMon captures
//! run here, in the CLI process ([`CaptureRunner`]); the agent owns the
//! journal and only applies and reverts the tweak through two short IPC
//! requests ([`IpcSwitch`]). [`bench_tweak`] is the testable flow and
//! [`bench_tweak_command`] the real wiring.

use std::cell::RefCell;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use p0und_core::bench::{
    is_safe_file_stem, latency_columns, parse_frames_detailed, run_ab, utc_stamp, AbOptions,
    BenchError, Runner, TweakSwitch,
};
use p0und_core::compare::{RunSet, Verdict};
use p0und_core::game::Game;
use p0und_core::ipc::{Request, Response};
use p0und_core::stats::{frame_stats, FrameStats, MIN_FRAMES};
use p0und_core::verdicts::VerdictStore;
use p0und_win::paths::local_data_dir;
use p0und_win::presentmon::{PresentMon, PresentMonError};

use crate::agent::request;

/// Something that can capture frames of a process into a CSV file.
pub trait Capturer {
    fn capture(
        &self,
        process_name: &str,
        seconds: u32,
        out_csv: &Path,
    ) -> Result<(), PresentMonError>;
}

impl Capturer for PresentMon {
    fn capture(
        &self,
        process_name: &str,
        seconds: u32,
        out_csv: &Path,
    ) -> Result<(), PresentMonError> {
        PresentMon::capture(self, process_name, seconds, out_csv)
    }
}

/// Shown when no PresentMon console exe is in the tools folder.
pub fn missing_presentmon_message(tools_dir: &Path) -> String {
    format!(
        "p0und: PresentMon was not found.\n\
         Put the PresentMon console exe (a file named PresentMon*.exe) in:\n  {}\n\
         (that is %LOCALAPPDATA%\\p0und\\tools unless P0UND_DATA_DIR is set).\n\
         p0und never downloads it.",
        tools_dir.display()
    )
}

/// Real `p0und bench capture`; returns the exit code.
pub fn bench_capture_command(
    game: Game,
    seconds: u32,
    label: &str,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let local = match local_data_dir() {
        Ok(d) => d,
        Err(e) => {
            let _ = writeln!(err, "p0und: cannot find the data folder: {e}");
            return 1;
        }
    };
    let Some(pm) = PresentMon::locate() else {
        let _ = writeln!(err, "{}", missing_presentmon_message(&local.join("tools")));
        return 1;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    bench_capture(
        &pm,
        &local.join("results"),
        game,
        seconds,
        label,
        &utc_stamp(now),
        out,
        err,
    )
}

/// Everything one successful capture produced.
#[derive(Debug, Clone)]
pub struct CaptureSummary {
    pub stats: FrameStats,
    /// Data rows that gave no frame.
    pub skipped: usize,
    pub latency_columns: Vec<String>,
    pub csv_path: PathBuf,
    pub json_path: PathBuf,
}

/// Capture, parse and summarise one run into `<label>-<stamp>.csv` and
/// `.json` in `results_dir` (which is created). The error is the text to show
/// the user (without the `p0und: ` prefix); a CSV that cannot be summarised
/// is kept.
pub fn capture_run(
    capturer: &dyn Capturer,
    results_dir: &Path,
    game: Game,
    seconds: u32,
    label: &str,
    stamp: &str,
) -> Result<CaptureSummary, String> {
    // The parser checks this too; repeating it here keeps the file name safe
    // for every caller.
    if !is_safe_file_stem(label) {
        return Err(format!("label {label:?} is not usable in a file name"));
    }
    if let Err(e) = std::fs::create_dir_all(results_dir) {
        return Err(format!("cannot create {}: {e}", results_dir.display()));
    }
    let stem = format!("{label}-{stamp}");
    let csv_path = results_dir.join(format!("{stem}.csv"));
    let json_path = results_dir.join(format!("{stem}.json"));

    capturer
        .capture(&game.process_image(), seconds, &csv_path)
        .map_err(|e| e.to_string())?;

    let bytes =
        std::fs::read(&csv_path).map_err(|e| format!("cannot read {}: {e}", csv_path.display()))?;
    let csv = String::from_utf8_lossy(&bytes);
    let parsed = match parse_frames_detailed(&csv, None) {
        Ok(p) => p,
        Err(e) => {
            let mut text = format!(
                "{e}\nThe CSV was kept for inspection: {}",
                csv_path.display()
            );
            if matches!(e, BenchError::MissingColumn(_)) {
                text.push_str(
                    "\nIts header may use a column name this version of p0und does not know.",
                );
            }
            return Err(text);
        }
    };
    let Some(stats) = frame_stats(&parsed.frames_ms) else {
        return Err(format!(
            "only {} valid frames were captured (at least {MIN_FRAMES} are needed). \
             Is the game running and presenting, and is --seconds long enough?\n\
             The CSV was kept: {}",
            parsed.frames_ms.len(),
            csv_path.display()
        ));
    };
    let latency = latency_columns(csv.lines().next().unwrap_or_default());

    let summary = serde_json::json!({
        "label": label,
        "game": game.id(),
        "seconds": seconds,
        "csv": format!("{stem}.csv"),
        "stats": stats,
        "latency_columns": latency,
    });
    let json = serde_json::to_string_pretty(&summary).unwrap_or_default();
    std::fs::write(&json_path, json)
        .map_err(|e| format!("cannot write {}: {e}", json_path.display()))?;
    Ok(CaptureSummary {
        stats,
        skipped: parsed.skipped,
        latency_columns: latency,
        csv_path,
        json_path,
    })
}

/// Capture, parse and summarise one run; returns the exit code (0 success,
/// 1 failure). Files are `<label>-<stamp>.csv` and `.json` in `results_dir`,
/// which is created. A CSV that cannot be summarised is kept.
#[allow(clippy::too_many_arguments)]
pub fn bench_capture(
    capturer: &dyn Capturer,
    results_dir: &Path,
    game: Game,
    seconds: u32,
    label: &str,
    stamp: &str,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let run = match capture_run(capturer, results_dir, game, seconds, label, stamp) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "p0und: {e}");
            return 1;
        }
    };
    let stats = &run.stats;
    let latency_text = if run.latency_columns.is_empty() {
        "none".to_string()
    } else {
        run.latency_columns.join(", ")
    };
    let _ = writeln!(
        out,
        "bench capture: {} \"{label}\", {seconds} s\n\
         frames: {}\n\
         skipped rows: {}\n\
         avg FPS: {:.1}\n\
         1% low FPS: {:.1}\n\
         0.1% low FPS: {:.1}\n\
         p99 frame time: {:.2} ms\n\
         latency columns: {latency_text}\n\
         csv: {}\n\
         json: {}",
        game.id(),
        stats.frames,
        run.skipped,
        stats.avg_fps,
        stats.low1_fps,
        stats.low01_fps,
        stats.p99_ms,
        run.csv_path.display(),
        run.json_path.display(),
    );
    0
}

// ------------------------------------------------------------ bench tweak

/// Length of each `bench tweak` capture.
pub const TWEAK_RUN_SECONDS: u32 = 90;
/// Discarded warm-up captures per set.
const TWEAK_WARMUP_RUNS: usize = 1;
/// How long to wait for the agent to answer a Status request.
const STATUS_WAIT_MS: u32 = 5_000;
/// How long to wait for the agent to apply or revert a tweak.
const SWITCH_WAIT_MS: u32 = 15_000;
/// What today's agent answers to requests it has no handler for.
const NOT_IMPLEMENTED: &str = "not implemented yet";

const AGENT_NOT_RUNNING: &str = "the agent is not running: start p0und-agent (the logon task, or \
     an elevated terminal) so the tweak can be switched on and off for the test";
const AGENT_TOO_OLD: &str = "the running agent does not support tweak tests yet (update the agent)";

/// [`Runner`] that captures `seconds` of the game with a [`Capturer`] into the
/// results folder, using the same flow as `bench capture` (CSV and summary
/// named after the run label).
pub struct CaptureRunner<'a> {
    capturer: &'a dyn Capturer,
    results_dir: PathBuf,
    game: Game,
    seconds: u32,
    progress: &'a mut dyn Write,
}

impl<'a> CaptureRunner<'a> {
    pub fn new(
        capturer: &'a dyn Capturer,
        results_dir: &Path,
        game: Game,
        seconds: u32,
        progress: &'a mut dyn Write,
    ) -> Self {
        CaptureRunner {
            capturer,
            results_dir: results_dir.to_path_buf(),
            game,
            seconds,
            progress,
        }
    }
}

impl Runner for CaptureRunner<'_> {
    fn run_once(&mut self, label: &str) -> Result<FrameStats, BenchError> {
        let _ = writeln!(self.progress, "capturing {label} ({} s) ...", self.seconds);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        capture_run(
            self.capturer,
            &self.results_dir,
            self.game,
            self.seconds,
            label,
            &utc_stamp(now),
        )
        .map(|r| r.stats)
        .map_err(BenchError::Runner)
    }
}

/// [`TweakSwitch`] over the agent's pipe: `ApplyTweakTest` and
/// `RevertTweakTest`, each on its own short-lived connection with bounded
/// timeouts.
pub struct IpcSwitch {
    pipe: String,
    tweak_id: String,
    game: Game,
    /// The agent answered "not implemented yet" to the apply: nothing was
    /// applied, so the revert has nothing to undo and is not sent.
    apply_unsupported: bool,
}

impl IpcSwitch {
    pub fn new(pipe: &str, tweak_id: &str, game: Game) -> Self {
        IpcSwitch {
            pipe: pipe.to_string(),
            tweak_id: tweak_id.to_string(),
            game,
            apply_unsupported: false,
        }
    }

    fn send(&mut self, req: &Request) -> Result<(), String> {
        match request(&self.pipe, req, SWITCH_WAIT_MS) {
            Ok(Response::Ok) => Ok(()),
            Ok(Response::Error(m)) if m == NOT_IMPLEMENTED => {
                self.apply_unsupported = true;
                Err(AGENT_TOO_OLD.to_string())
            }
            Ok(Response::Error(m)) => Err(m),
            Ok(_) => Err("unexpected reply from the agent".to_string()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Err(AGENT_NOT_RUNNING.to_string()),
            Err(e) => Err(format!("cannot talk to the agent: {e}")),
        }
    }
}

impl TweakSwitch for IpcSwitch {
    fn apply(&mut self) -> Result<(), String> {
        let req = Request::ApplyTweakTest {
            tweak_id: self.tweak_id.clone(),
            game: self.game,
        };
        self.send(&req)
    }

    fn revert(&mut self) -> Result<(), String> {
        if self.apply_unsupported {
            return Ok(());
        }
        let req = Request::RevertTweakTest {
            tweak_id: self.tweak_id.clone(),
        };
        self.send(&req)
    }
}

/// `Ok` when an agent answers a Status request; the error says why not.
pub fn agent_status_check(pipe: &str) -> Result<(), String> {
    match request(pipe, &Request::Status, STATUS_WAIT_MS) {
        Ok(Response::Status(st)) if st.capabilities.bench_tweak => Ok(()),
        Ok(Response::Status(_)) => Err(
            "the running agent is too old to apply tweaks for a test: quit it from its tray icon and start the new p0und-agent"
                .to_string(),
        ),
        Ok(Response::Error(m)) => Err(format!("the agent reported an error: {m}")),
        Ok(_) => Err("unexpected reply from the agent".to_string()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Err(AGENT_NOT_RUNNING.to_string()),
        Err(e) => Err(format!("cannot talk to the agent: {e}")),
    }
}

/// Whether `game`'s shipping executable is among the process image names
/// (compared case-insensitively, whole name).
pub fn game_is_running(images: &[String], game: Game) -> bool {
    images
        .iter()
        .any(|i| i.eq_ignore_ascii_case(&game.process_image()))
}

/// The headline word for a verdict.
pub fn verdict_word(v: Verdict) -> &'static str {
    match v {
        Verdict::Better => "KEPT",
        Verdict::NoEffect => "NOT KEPT: no measurable effect",
        Verdict::Worse => "NOT KEPT: worse",
        Verdict::Inconclusive => "INCONCLUSIVE: noisy baseline or too few runs",
    }
}

/// Printed once before the first capture: the only protection against a
/// killed process leaving the tweak on.
const INTERRUPTION_NOTE: &str = "Note: if this run is interrupted while the tweak is applied, \
     run `p0und revert --all` (the agent also reverts it when the game exits).";

/// One output stream that the runner's progress lines and the switch
/// announcements both write to, in order.
struct SharedOut<'a>(Rc<RefCell<&'a mut dyn Write>>);

impl Write for SharedOut<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.borrow_mut().write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.borrow_mut().flush()
    }
}

/// [`TweakSwitch`] that says what it is doing, so the user can see whether
/// the tweak is on.
struct Announce<'a, W: TweakSwitch> {
    inner: &'a mut W,
    tweak_id: &'a str,
    out: SharedOut<'a>,
}

impl<W: TweakSwitch> TweakSwitch for Announce<'_, W> {
    fn apply(&mut self) -> Result<(), String> {
        let _ = writeln!(self.out, "Applying {} ...", self.tweak_id);
        self.inner.apply()
    }

    fn revert(&mut self) -> Result<(), String> {
        let r = self.inner.revert();
        if r.is_ok() {
            let _ = writeln!(self.out, "Reverted {}.", self.tweak_id);
        }
        r
    }
}

/// What [`bench_tweak`] needs besides the switch and the checks.
pub struct TweakBenchArgs<'a> {
    pub capturer: &'a dyn Capturer,
    pub results_dir: &'a Path,
    pub tweak_id: &'a str,
    pub game: Game,
    /// Kept runs per set (a warm-up run per set is added).
    pub runs: usize,
    pub now_unix: i64,
}

fn lows_text(set: &RunSet) -> String {
    let lows: Vec<String> = set
        .runs
        .iter()
        .map(|r| format!("{:.1}", r.low1_fps))
        .collect();
    lows.join(", ")
}

/// The A/B test of one tweak; returns the exit code (0 when a verdict was
/// reached, whatever it is; 1 on any failure).
///
/// In order: the tweak id and run count are checked; `running_images` must
/// list the game (else "start the game first"); `agent_check` must pass; then
/// [`run_ab`] captures the baseline, applies the tweak through `switch`,
/// captures the candidate, reverts and stores the verdict in
/// `<results_dir>/verdicts.json`. Nothing is captured or switched when an
/// earlier step fails.
pub fn bench_tweak<W: TweakSwitch>(
    a: &TweakBenchArgs<'_>,
    switch: &mut W,
    running_images: impl FnOnce() -> io::Result<Vec<String>>,
    agent_check: impl FnOnce() -> Result<(), String>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let opts = AbOptions {
        runs: a.runs,
        warmup_runs: TWEAK_WARMUP_RUNS,
    };
    if let Err(e) = opts.validate() {
        let _ = writeln!(err, "p0und: {e}");
        return 1;
    }
    // The id goes to the agent and into result file names.
    let id_check = Request::RevertTweakTest {
        tweak_id: a.tweak_id.to_string(),
    }
    .validate();
    if let Err(e) = id_check {
        let _ = writeln!(err, "p0und: {e}");
        return 1;
    }
    let longest_label = format!("{}-candidate-{}", a.tweak_id, opts.warmup_runs + opts.runs);
    if !is_safe_file_stem(&longest_label) {
        let _ = writeln!(
            err,
            "p0und: tweak id {:?} cannot be used in result file names",
            a.tweak_id
        );
        return 1;
    }

    match running_images() {
        Ok(images) if game_is_running(&images, a.game) => {}
        Ok(_) => {
            let _ = writeln!(
                err,
                "p0und: {} is not running: start the game first and load into the scene \
                 (see docs/run-sheets/baseline-ab.md).",
                a.game.process_image()
            );
            return 1;
        }
        Err(e) => {
            let _ = writeln!(err, "p0und: cannot list the running processes: {e}");
            return 1;
        }
    }
    if let Err(e) = agent_check() {
        let _ = writeln!(err, "p0und: {e}");
        return 1;
    }

    let captures = 2 * (opts.warmup_runs + opts.runs);
    let minutes = (captures as u32 * TWEAK_RUN_SECONDS).div_ceil(60);
    let _ = writeln!(
        out,
        "bench tweak: {} on {}\n\
         {captures} captures of {TWEAK_RUN_SECONDS} s each (the first of each set is a discarded \
         warm-up), about {minutes} minutes. Stay in the same scene until it finishes.",
        a.tweak_id,
        a.game.id()
    );

    let _ = writeln!(out, "{INTERRUPTION_NOTE}");

    let mut store = VerdictStore::open(a.results_dir);
    let result = {
        let shared = SharedOut(Rc::new(RefCell::new(&mut *out)));
        let mut announced = Announce {
            inner: switch,
            tweak_id: a.tweak_id,
            out: SharedOut(Rc::clone(&shared.0)),
        };
        let mut progress = shared;
        let mut runner = CaptureRunner::new(
            a.capturer,
            a.results_dir,
            a.game,
            TWEAK_RUN_SECONDS,
            &mut progress,
        );
        run_ab(
            &mut announced,
            a.tweak_id,
            a.game,
            &mut runner,
            opts,
            &mut store,
            a.now_unix,
        )
    };
    let v = match result {
        Ok(v) => v,
        Err(e) => {
            let _ = writeln!(err, "p0und: {e}");
            return 1;
        }
    };

    let noise = if v.baseline_noise.is_finite() {
        format!("{:.1}%", v.baseline_noise * 100.0)
    } else {
        "not measurable".to_string()
    };
    let _ = writeln!(
        out,
        "\ntweak: {}\n\
         game: {}\n\
         verdict: {}\n\
         baseline 1% low FPS: {}\n\
         candidate 1% low FPS: {}\n\
         baseline noise: {noise}\n\
         stored: {}",
        v.tweak_id,
        v.game.id(),
        verdict_word(v.verdict),
        lows_text(&v.baseline),
        lows_text(&v.candidate),
        store.path().display()
    );
    0
}

/// Real `p0und bench tweak`; returns the exit code.
pub fn bench_tweak_command(
    tweak_id: &str,
    game: Game,
    runs: usize,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let local = match local_data_dir() {
        Ok(d) => d,
        Err(e) => {
            let _ = writeln!(err, "p0und: cannot find the data folder: {e}");
            return 1;
        }
    };
    let Some(pm) = PresentMon::locate() else {
        let _ = writeln!(err, "{}", missing_presentmon_message(&local.join("tools")));
        return 1;
    };
    let pipe = p0und_win::pipe::default_pipe_name();
    let mut switch = IpcSwitch::new(&pipe, tweak_id, game);
    let results_dir = local.join("results");
    let now_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0));
    let args = TweakBenchArgs {
        capturer: &pm,
        results_dir: &results_dir,
        tweak_id,
        game,
        runs,
        now_unix,
    };
    bench_tweak(
        &args,
        &mut switch,
        || p0und_win::proc::snapshot().map(|all| all.into_iter().map(|p| p.image).collect()),
        || agent_status_check(&pipe),
        out,
        err,
    )
}
