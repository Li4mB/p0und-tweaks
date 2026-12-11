//! The Network page: history of ping checks (median, 99th percentile,
//! jitter, loss), the latest bufferbloat result with the router advice, and
//! two buttons that run the same probe as `p0und bench net`.
//!
//! Probes run in this process on a worker thread (ICMP pings; nothing goes
//! through the agent, so `Request::StartBench`, which is for frame captures,
//! is not used here). The bufferbloat test uploads zero-filled data to the
//! configured HTTPS endpoint, so [`NetVm`] asks first and hands out a
//! [`ProbeJob`] for it only after [`NetVm::give_consent`]; there is no other
//! way to build one. Consent covers one run.
//!
//! Network use, in full: ICMP echoes to the router, `1.1.1.1`, `8.8.8.8` and
//! the hosts in `network.toml`; and, after consent, the upload. Nothing about
//! this PC or its owner is sent.

use std::io::Cursor;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;

use eframe::egui::{self, Color32, RichText};
use p0und_cli::{bench_net, bench_net_with_config, bloat_grade, BloatRunner, NetBenchArgs};
use p0und_core::netadvice::router_guidance;
use p0und_core::netcfg::{redact_url, NetworkConfig};
use p0und_core::netstats::{bloat_ms, BufferbloatResult, PingSummary};
use p0und_win::bloat::bufferbloat_test;
use p0und_win::icmp::{default_gateway, IcmpPinger, Pinger};

use super::bench::Unavailable;
use super::{Outbox, PageView};
use crate::results::{pretty_stamp, FolderResults, Listing, NetReport, ResultsSource};
use crate::vm::{clean_message, LoadState};

/// Folder (inside the local data folder) that holds the reports.
pub const REPORT_DIR_NAME: &str = "results";

/// Length of the load phase `p0und bench net` uses when none is given.
const LOAD_SECONDS: u32 = 30;

const ROUTER_LABEL: &str = "Your router";

/// What the bufferbloat consent text needs, from `network.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetSettings {
    /// Already redacted (no credentials).
    pub endpoint: String,
    pub load_seconds: u32,
    /// The host pinged while the upload runs.
    pub target: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetState {
    Idle,
    /// The user asked for the bufferbloat test and has not answered yet.
    AwaitingConsent,
    Running {
        bufferbloat: bool,
    },
    Failed(String),
}

/// Proof that the user said yes, and to what: the (redacted) endpoint and the
/// ping target that were shown. Only [`NetVm::give_consent`] makes one.
struct Consent {
    endpoint: String,
    target: String,
}

/// A probe to run. A bufferbloat job carries the user's consent.
pub struct ProbeJob {
    consent: Option<Consent>,
}

impl ProbeJob {
    /// True when the job includes the upload test.
    pub fn bufferbloat(&self) -> bool {
        self.consent.is_some()
    }

    fn plain() -> ProbeJob {
        ProbeJob { consent: None }
    }
}

/// Runs a probe. The real one is [`CliNetProbe`].
pub trait NetProbe: Send + Sync {
    fn run(&self, job: &ProbeJob) -> Result<(), String>;
}

/// Run `job`, turning a panic into an error.
pub fn run_probe(probe: &dyn NetProbe, job: &ProbeJob) -> Result<(), String> {
    catch_unwind(AssertUnwindSafe(|| probe.run(job)))
        .unwrap_or_else(|_| Err("the network check stopped unexpectedly".to_string()))
}

/// The probe of `p0und bench net`, with its pinger, bufferbloat runner and
/// folders as parameters (so tests run it with fakes). Writes the same
/// `net-<stamp>Z.json` report. The bufferbloat runner is only reached when
/// `job` carries consent; the CLI's confirmation line is answered from that.
pub fn run_bench_net(
    pinger: &dyn Pinger,
    bloat: BloatRunner<'_>,
    config_dir: &Path,
    results_dir: &Path,
    job: &ProbeJob,
    now_unix: u64,
    gateway: &dyn Fn() -> Option<String>,
) -> Result<(), String> {
    // The upload goes to what network.toml says NOW. If that is not what the
    // user agreed to, send nothing. The settings read here are the ones the
    // probe then uses: the file is not read a second time.
    let consented = match &job.consent {
        Some(consent) => {
            let cfg = NetworkConfig::load(config_dir)
                .map_err(|e| clean_message(&format!("network settings: {e}")))?;
            if redact_url(&cfg.bufferbloat_endpoint) != consent.endpoint
                || cfg.bufferbloat_target != consent.target
            {
                return Err("The upload settings in network.toml changed after you agreed, so nothing was sent. Press the button again to be asked about the new settings."
                .to_string());
            }
            Some(cfg)
        }
        None => None,
    };
    let args = NetBenchArgs {
        pinger,
        config_dir,
        results_dir,
        gateway,
        seconds: None,
        bufferbloat: job.bufferbloat(),
        now_unix,
    };
    let mut input = Cursor::new(if job.bufferbloat() {
        &b"yes\n"[..]
    } else {
        &b""[..]
    });
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = match consented {
        Some(cfg) => bench_net_with_config(&args, cfg, bloat, &mut input, &mut out, &mut err),
        None => bench_net(&args, bloat, &mut input, &mut out, &mut err),
    };
    if code == 0 {
        return Ok(());
    }
    let text = String::from_utf8_lossy(&err);
    let first = text
        .lines()
        .map(|l| l.trim().trim_start_matches("p0und: "))
        .find(|l| !l.is_empty())
        .unwrap_or("the network check failed");
    Err(clean_message(first))
}

/// The real probe: ICMP from this PC, the WinHTTP upload.
pub struct CliNetProbe;

impl NetProbe for CliNetProbe {
    fn run(&self, job: &ProbeJob) -> Result<(), String> {
        let config_dir = p0und_win::paths::app_data_dir()
            .map_err(|e| format!("cannot find the settings folder: {e}"))?;
        let local = p0und_win::paths::local_data_dir()
            .map_err(|e| format!("cannot find the data folder: {e}"))?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        run_bench_net(
            &IcmpPinger,
            &bufferbloat_test,
            &config_dir,
            &local.join(REPORT_DIR_NAME),
            job,
            now,
            &default_gateway,
        )
    }
}

// ------------------------------------------------------------ views

#[derive(Debug, Clone, PartialEq)]
pub struct TargetView {
    pub label: String,
    pub median_text: String,
    pub p99_text: String,
    pub jitter_text: String,
    pub loss_text: String,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BloatView {
    pub idle_p99_text: String,
    pub loaded_p99_text: String,
    /// Loaded minus idle p99, signed.
    pub extra_text: String,
    pub grade: String,
    /// The core's router advice; empty when there is nothing to advise.
    pub guidance: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ReportView {
    pub file: String,
    pub when: String,
    pub targets: Vec<TargetView>,
    pub bloat: Option<BloatView>,
    pub bloat_error: Option<String>,
}

fn ms_or_na(s: &PingSummary, v: f64) -> String {
    if s.sent == s.lost {
        "n/a".to_string()
    } else {
        format!("{v:.1} ms")
    }
}

fn target_view(label: String, outcome: &Result<PingSummary, String>) -> TargetView {
    match outcome {
        Ok(s) => TargetView {
            label,
            median_text: ms_or_na(s, s.median_ms),
            p99_text: ms_or_na(s, s.p99_ms),
            jitter_text: ms_or_na(s, s.jitter_ms),
            loss_text: if s.sent == 0 {
                "no probes sent".to_string()
            } else {
                format!(
                    "{} of {} lost ({:.1}%)",
                    s.lost,
                    s.sent,
                    f64::from(s.lost) / f64::from(s.sent) * 100.0
                )
            },
            error: None,
        },
        Err(e) => TargetView {
            label,
            median_text: "n/a".to_string(),
            p99_text: "n/a".to_string(),
            jitter_text: "n/a".to_string(),
            loss_text: "n/a".to_string(),
            error: Some(clean_message(e)),
        },
    }
}

fn bloat_view(b: &BufferbloatResult) -> BloatView {
    let extra = bloat_ms(b);
    BloatView {
        idle_p99_text: ms_or_na(&b.idle, b.idle.p99_ms),
        loaded_p99_text: ms_or_na(&b.loaded, b.loaded.p99_ms),
        extra_text: format!("{:+.1} ms", extra + 0.0),
        grade: if extra.is_finite() {
            bloat_grade(extra).to_string()
        } else {
            "unknown".to_string()
        },
        guidance: router_guidance(b),
    }
}

fn report_view(r: &NetReport) -> ReportView {
    ReportView {
        file: r.file.clone(),
        when: pretty_stamp(&r.utc),
        targets: r
            .targets
            .iter()
            .map(|t| {
                let is_router = r
                    .gateway
                    .as_deref()
                    .is_some_and(|g| g.eq_ignore_ascii_case(&t.target));
                let label = if is_router {
                    ROUTER_LABEL.to_string()
                } else {
                    clean_message(&t.target)
                };
                target_view(label, &t.outcome)
            })
            .collect(),
        bloat: r.bloat.as_ref().map(bloat_view),
        bloat_error: r.bloat_error.as_deref().map(clean_message),
    }
}

/// The Network page without any drawing.
pub struct NetVm {
    history: Vec<ReportView>,
    load: LoadState,
    skipped: usize,
    settings: Option<NetSettings>,
    state: NetState,
    notice: Option<String>,
}

impl Default for NetVm {
    fn default() -> Self {
        NetVm::new()
    }
}

impl NetVm {
    pub fn new() -> NetVm {
        NetVm {
            history: Vec::new(),
            load: LoadState::Loading,
            skipped: 0,
            settings: None,
            state: NetState::Idle,
            notice: None,
        }
    }

    pub fn load_state(&self) -> &LoadState {
        &self.load
    }

    pub fn set_loading(&mut self) {
        self.load = LoadState::Loading;
    }

    /// Take the outcome of reading the reports, newest first.
    pub fn set_history(&mut self, r: Result<Listing<NetReport>, String>) {
        match r {
            Ok(l) => {
                let mut items = l.items;
                items.sort_by(|a, b| b.unix.cmp(&a.unix).then_with(|| b.file.cmp(&a.file)));
                self.history = items.iter().map(report_view).collect();
                self.skipped = l.skipped;
                self.load = LoadState::Ready;
            }
            Err(e) => {
                self.history.clear();
                self.skipped = 0;
                self.load = LoadState::Failed(clean_message(&e));
            }
        }
    }

    pub fn history(&self) -> &[ReportView] {
        &self.history
    }

    pub fn empty_note(&self) -> &'static str {
        "No network checks yet. Press \"Run quick check\" to ping your router and two public servers."
    }

    pub fn skipped_note(&self) -> Option<String> {
        (self.skipped > 0).then(|| {
            format!(
                "{} report file(s) could not be read and were skipped.",
                self.skipped
            )
        })
    }

    /// The bufferbloat result of the newest report that has one.
    pub fn latest_bloat(&self) -> Option<&BloatView> {
        self.history.iter().find_map(|h| h.bloat.as_ref())
    }

    pub fn set_settings(&mut self, settings: Option<NetSettings>) {
        self.settings = settings;
    }

    pub fn state(&self) -> &NetState {
        &self.state
    }

    pub fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    fn busy(&self) -> bool {
        matches!(
            self.state,
            NetState::Running { .. } | NetState::AwaitingConsent
        )
    }

    /// Begin the ping check (no upload, no consent needed).
    pub fn start_probe(&mut self) -> Result<ProbeJob, String> {
        match self.state {
            NetState::Running { .. } => return Err("A network check is already running.".into()),
            NetState::AwaitingConsent => {
                return Err("Answer the question about the upload test first.".into())
            }
            _ => {}
        }
        self.notice = None;
        self.state = NetState::Running { bufferbloat: false };
        Ok(ProbeJob::plain())
    }

    /// The user pressed "Run bufferbloat test". Nothing runs until
    /// [`NetVm::give_consent`].
    pub fn request_bufferbloat(&mut self) -> Result<(), String> {
        if matches!(self.state, NetState::Running { .. }) {
            return Err("A network check is already running.".into());
        }
        if self.settings.is_none() {
            return Err(
                "The network settings (network.toml) could not be read, so the upload test cannot start."
                    .into(),
            );
        }
        self.notice = None;
        self.state = NetState::AwaitingConsent;
        Ok(())
    }

    /// What the user is asked, while a question is open.
    pub fn consent_text(&self) -> Option<String> {
        if self.state != NetState::AwaitingConsent {
            return None;
        }
        let s = self.settings.as_ref()?;
        Some(format!(
            "This sends zero-filled upload traffic to {} for {} seconds, and measures the delay to {} while it does. Nothing else is sent: no personal or hardware details. Continue?",
            s.endpoint, s.load_seconds, s.target
        ))
    }

    /// The user said yes: the one job that includes the upload. `None` when
    /// no question was open.
    pub fn give_consent(&mut self) -> Option<ProbeJob> {
        if self.state != NetState::AwaitingConsent {
            return None;
        }
        let s = self.settings.clone()?;
        self.state = NetState::Running { bufferbloat: true };
        Some(ProbeJob {
            consent: Some(Consent {
                endpoint: s.endpoint,
                target: s.target,
            }),
        })
    }

    pub fn decline_consent(&mut self) {
        if self.state == NetState::AwaitingConsent {
            self.state = NetState::Idle;
        }
    }

    /// The probe ended.
    pub fn finish_probe(&mut self, result: Result<(), String>) {
        if !matches!(self.state, NetState::Running { .. }) {
            return;
        }
        match result {
            Ok(()) => {
                self.state = NetState::Idle;
                self.notice = Some("Finished. The result is in the list below.".to_string());
            }
            Err(e) => self.state = NetState::Failed(clean_message(&e)),
        }
    }

    /// True while the buttons should be disabled.
    pub fn is_busy(&self) -> bool {
        self.busy()
    }
}

// ------------------------------------------------------------ loading

struct NetLoad {
    history: Result<Listing<NetReport>, String>,
    settings: Result<NetSettings, String>,
}

fn load_settings() -> Result<NetSettings, String> {
    let dir = p0und_win::paths::app_data_dir().map_err(|e| format!("no settings folder: {e}"))?;
    let cfg = NetworkConfig::load(&dir).map_err(|e| e.to_string())?;
    Ok(NetSettings {
        endpoint: redact_url(&cfg.bufferbloat_endpoint),
        load_seconds: LOAD_SECONDS,
        target: cfg.bufferbloat_target,
    })
}

// ------------------------------------------------------------ page

const ERROR_COLOR: Color32 = Color32::from_rgb(240, 120, 110);
const OK_COLOR: Color32 = Color32::from_rgb(120, 200, 130);
const WARN_COLOR: Color32 = Color32::from_rgb(235, 190, 90);
const INFO_COLOR: Color32 = Color32::from_rgb(160, 170, 185);

pub struct NetworkPage {
    pub vm: NetVm,
    source: Arc<dyn ResultsSource>,
    probe: Arc<dyn NetProbe>,
    load_rx: Option<Receiver<NetLoad>>,
    probe_rx: Option<Receiver<Result<(), String>>>,
    started: bool,
    settings_error: Option<String>,
}

impl Default for NetworkPage {
    fn default() -> Self {
        let source: Arc<dyn ResultsSource> = match FolderResults::default_dir() {
            Ok(dir) => Arc::new(FolderResults::new(&dir)),
            Err(e) => Arc::new(Unavailable(format!("no data folder: {e}"))),
        };
        NetworkPage::with(source, Arc::new(CliNetProbe))
    }
}

impl NetworkPage {
    pub fn with(source: Arc<dyn ResultsSource>, probe: Arc<dyn NetProbe>) -> NetworkPage {
        NetworkPage {
            vm: NetVm::new(),
            source,
            probe,
            load_rx: None,
            probe_rx: None,
            started: false,
            settings_error: None,
        }
    }

    fn start_load(&mut self, ctx: &egui::Context) {
        let (tx, rx) = mpsc::channel();
        let source = Arc::clone(&self.source);
        let ctx = ctx.clone();
        let spawned = std::thread::Builder::new()
            .name("p0und-ui-net-load".to_string())
            .spawn({
                let tx = tx.clone();
                move || {
                    let _ = tx.send(NetLoad {
                        history: source.net_reports(),
                        settings: load_settings(),
                    });
                    ctx.request_repaint();
                }
            });
        if let Err(e) = spawned {
            let _ = tx.send(NetLoad {
                history: Err(format!("cannot start the loader thread: {e}")),
                settings: Err("not loaded".to_string()),
            });
        }
        self.vm.set_loading();
        self.load_rx = Some(rx);
    }

    fn start_probe_thread(&mut self, ctx: &egui::Context, job: ProbeJob) {
        let (tx, rx) = mpsc::channel();
        let probe = Arc::clone(&self.probe);
        let ctx = ctx.clone();
        let spawned = std::thread::Builder::new()
            .name("p0und-ui-net-probe".to_string())
            .spawn({
                let tx = tx.clone();
                move || {
                    let _ = tx.send(run_probe(probe.as_ref(), &job));
                    ctx.request_repaint();
                }
            });
        if let Err(e) = spawned {
            let _ = tx.send(Err(format!("cannot start the probe thread: {e}")));
        }
        self.probe_rx = Some(rx);
    }

    fn poll(&mut self, ctx: &egui::Context) {
        if let Some(rx) = &self.load_rx {
            match rx.try_recv() {
                Ok(load) => {
                    self.vm.set_history(load.history);
                    match load.settings {
                        Ok(s) => {
                            self.vm.set_settings(Some(s));
                            self.settings_error = None;
                        }
                        Err(e) => {
                            self.vm.set_settings(None);
                            self.settings_error = Some(clean_message(&e));
                        }
                    }
                    self.load_rx = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.vm
                        .set_history(Err("the loader stopped early".to_string()));
                    self.load_rx = None;
                }
            }
        }
        if let Some(rx) = &self.probe_rx {
            let done = match rx.try_recv() {
                Ok(r) => Some(r),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => {
                    Some(Err("the network check stopped unexpectedly".to_string()))
                }
            };
            if let Some(r) = done {
                self.probe_rx = None;
                self.vm.finish_probe(r);
                let ctx = ctx.clone();
                self.start_load(&ctx);
            }
        }
    }
}

impl PageView for NetworkPage {
    fn ui(&mut self, ui: &mut egui::Ui, _out: &mut Outbox) {
        let ctx = ui.ctx().clone();
        if !self.started {
            self.started = true;
            self.start_load(&ctx);
        }
        self.poll(&ctx);

        ui.heading("Network");
        ui.add_space(4.0);
        ui.label(
            "Checks use ping only: your router, 1.1.1.1 and 8.8.8.8 (and any hosts in network.toml). Nothing about this PC is sent anywhere.",
        );
        ui.add_space(6.0);
        self.draw_controls(ui, &ctx);

        match self.vm.state().clone() {
            NetState::Failed(e) => {
                ui.colored_label(ERROR_COLOR, format!("The check failed: {e}"));
            }
            NetState::Running { bufferbloat } => {
                ui.colored_label(
                    INFO_COLOR,
                    if bufferbloat {
                        "Running the bufferbloat test: about a minute and a half. You can leave this page."
                    } else {
                        "Running the quick check: about half a minute. You can leave this page."
                    },
                );
            }
            _ => {}
        }
        if let Some(n) = self.vm.notice() {
            ui.colored_label(OK_COLOR, n);
        }
        if let Some(e) = &self.settings_error {
            ui.colored_label(
                WARN_COLOR,
                format!(
                    "Network settings could not be read ({e}). The upload test is unavailable."
                ),
            );
        }

        ui.add_space(8.0);
        ui.separator();
        match self.vm.load_state().clone() {
            LoadState::Loading => {
                ui.label("Reading earlier checks...");
            }
            LoadState::Failed(why) => {
                ui.colored_label(ERROR_COLOR, format!("Could not read earlier checks: {why}"));
            }
            LoadState::Ready => {
                if self.vm.history().is_empty() {
                    ui.label(self.vm.empty_note());
                }
            }
        }
        if let Some(n) = self.vm.skipped_note() {
            ui.colored_label(INFO_COLOR, n);
        }
        self.draw_bloat(ui);
        self.draw_history(ui);
    }
}

impl NetworkPage {
    fn draw_controls(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let busy = self.vm.is_busy();
        ui.horizontal(|ui| {
            if ui
                .add_enabled(!busy, egui::Button::new("Run quick check"))
                .on_hover_text("Pings your router and two public servers about 50 times each and records the delay, jitter and loss.")
                .clicked()
            {
                match self.vm.start_probe() {
                    Ok(job) => self.start_probe_thread(ctx, job),
                    Err(e) => self.vm.finish_probe(Err(e)),
                }
            }
            if ui
                .add_enabled(!busy, egui::Button::new("Run bufferbloat test..."))
                .on_hover_text("Bufferbloat is delay that builds up in your router when the connection is busy. This test uploads data for a while and watches the delay. It asks first.")
                .clicked()
            {
                if let Err(e) = self.vm.request_bufferbloat() {
                    self.settings_error = Some(e);
                }
            }
            if ui.button("Refresh").clicked() {
                self.start_load(ctx);
            }
        });
        if let Some(text) = self.vm.consent_text() {
            egui::Frame::group(ui.style())
                .stroke(egui::Stroke::new(1.5, WARN_COLOR))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(text);
                    ui.horizontal(|ui| {
                        if ui.button("Yes, run it").clicked() {
                            if let Some(job) = self.vm.give_consent() {
                                self.start_probe_thread(ctx, job);
                            }
                        }
                        if ui.button("No").clicked() {
                            self.vm.decline_consent();
                        }
                    });
                });
        }
    }

    fn draw_bloat(&self, ui: &mut egui::Ui) {
        let Some(b) = self.vm.latest_bloat() else {
            return;
        };
        ui.add_space(8.0);
        ui.label(RichText::new("Latest bufferbloat result").strong());
        egui::Grid::new("net_bloat")
            .num_columns(2)
            .spacing([14.0, 4.0])
            .show(ui, |ui| {
                ui.label("Delay when idle (99th percentile)");
                ui.label(&b.idle_p99_text);
                ui.end_row();
                ui.label("Delay while uploading (99th percentile)");
                ui.label(&b.loaded_p99_text);
                ui.end_row();
                ui.label("Extra delay under load");
                ui.label(&b.extra_text);
                ui.end_row();
                ui.label("Reading");
                ui.label(&b.grade);
                ui.end_row();
            });
        for g in &b.guidance {
            ui.add_space(4.0);
            ui.label(g);
        }
    }

    fn draw_history(&self, ui: &mut egui::Ui) {
        if self.vm.history().is_empty() {
            return;
        }
        ui.add_space(8.0);
        ui.label(RichText::new("Earlier checks").strong());
        for h in self.vm.history() {
            egui::CollapsingHeader::new(&h.when)
                .id_salt(&h.file)
                .default_open(false)
                .show(ui, |ui| {
                    egui::Grid::new(format!("net_{}", h.file))
                        .num_columns(5)
                        .striped(true)
                        .spacing([12.0, 4.0])
                        .show(ui, |ui| {
                            for head in ["Target", "Median", "99th percentile", "Jitter", "Loss"] {
                                ui.label(RichText::new(head).strong());
                            }
                            ui.end_row();
                            for t in &h.targets {
                                ui.label(&t.label);
                                if let Some(e) = &t.error {
                                    ui.colored_label(ERROR_COLOR, format!("could not ping: {e}"));
                                    ui.end_row();
                                    continue;
                                }
                                ui.label(&t.median_text);
                                ui.label(&t.p99_text);
                                ui.label(&t.jitter_text);
                                ui.label(&t.loss_text);
                                ui.end_row();
                            }
                        });
                    if let Some(e) = &h.bloat_error {
                        ui.colored_label(ERROR_COLOR, format!("The bufferbloat test failed: {e}"));
                    }
                    if let Some(b) = &h.bloat {
                        ui.label(format!(
                            "Bufferbloat: {} idle, {} loaded ({}): {}",
                            b.idle_p99_text, b.loaded_p99_text, b.extra_text, b.grade
                        ));
                    }
                });
        }
    }
}

#[cfg(test)]
mod draw_tests {
    use super::*;
    use crate::pages::draw_headless;
    use crate::results::NetTarget;

    struct NoProbe;

    impl NetProbe for NoProbe {
        fn run(&self, _job: &ProbeJob) -> Result<(), String> {
            Err("not in a draw test".to_string())
        }
    }

    fn ping(p99: f64) -> PingSummary {
        PingSummary {
            sent: 50,
            lost: 1,
            median_ms: 10.0,
            p99_ms: p99,
            jitter_ms: 1.0,
        }
    }

    #[test]
    fn draws_in_every_state_without_panicking() {
        let mut page = NetworkPage::with(Arc::new(Unavailable("none".into())), Arc::new(NoProbe));
        page.started = true;
        draw_headless(&mut page); // loading
        page.vm.set_history(Err("cannot read".into()));
        draw_headless(&mut page); // failed
        page.vm.set_history(Ok(Listing {
            items: vec![],
            skipped: 0,
        }));
        draw_headless(&mut page); // empty
        let report = NetReport {
            file: "net-1.json".into(),
            utc: "20261112-031500Z".into(),
            unix: 1,
            gateway: Some("192.0.2.1".into()),
            targets: vec![
                NetTarget {
                    target: "192.0.2.1".into(),
                    outcome: Ok(ping(3.0)),
                },
                NetTarget {
                    target: "8.8.8.8".into(),
                    outcome: Err("no route".into()),
                },
            ],
            bloat: Some(BufferbloatResult {
                idle: ping(10.0),
                loaded: ping(90.0),
                upload_bytes: 1,
                seconds: 30,
            }),
            bloat_error: None,
        };
        page.vm.set_history(Ok(Listing {
            items: vec![report],
            skipped: 0,
        }));
        page.vm.set_settings(Some(NetSettings {
            endpoint: "https://speed.example.net/up".into(),
            load_seconds: 30,
            target: "1.1.1.1".into(),
        }));
        draw_headless(&mut page); // with history and a bufferbloat result
        page.vm.request_bufferbloat().unwrap();
        draw_headless(&mut page); // consent question
        page.vm.decline_consent();
        page.vm.start_probe().unwrap();
        draw_headless(&mut page); // running
        page.vm.finish_probe(Err("boom".into()));
        draw_headless(&mut page); // failed
    }
}
