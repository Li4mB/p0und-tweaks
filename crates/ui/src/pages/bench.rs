//! The Bench page: captured runs from the results folder, grouped into
//! conditions A, B and C, with a comparison table and the dev-mode pass rule.
//!
//! The rule (Phase 3, from the design spec): C passes only when (a) its 1% low
//! is NOT MORE THAN 5.0% BELOW A's (being faster than A is a pass) and (b) its
//! p99 frame time is not worse than A's by more than A's own noise bound. The
//! percentage is the change of the mean 1% low. It is JUDGED on the raw value
//! (a raw -5.04% fails) and SHOWN with one decimal, rounded half away from
//! zero; when one decimal would read as the opposite verdict (it would show
//! -5.0% for a Fail) it is shown with more decimals. If B already passes the same test against A,
//! confinement is unnecessary (C's result is still shown). A result the core calls
//! `Inconclusive` (too few runs, or a noisy A) is shown as Inconclusive and
//! never counts as a pass.

use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;

use eframe::egui::{self, Color32, RichText};
use p0und_core::compare::{noise_bound, phase3_verdict, RunSet, Verdict, PHASE3_PASS_WITHIN_PCT};
use p0und_core::game::Game;

use super::{Outbox, PageView};
use crate::results::{pretty_stamp, CaptureResult, FolderResults, Listing, ResultsSource};
use crate::vm::{clean_message, LoadState};

/// A C (or B) whose 1% low is at most this many percent BELOW A's passes the
/// 1% low part of the rule.
pub const PASS_WITHIN_PCT: f64 = PHASE3_PASS_WITHIN_PCT;

/// Shown on the page at all times.
pub const LATENCY_NOTE: &str = "PresentMon latency figures are a proxy, not click-to-photon latency: they time the game's frames, not the path from your mouse click to the photons leaving the screen.";

const GAMES: [Game; 2] = [Game::Fortnite, Game::Valorant];

/// Round a percentage to one decimal, half away from zero. Never returns a
/// negative zero. A tiny nudge away from zero keeps values such as 4.95,
/// which binary floating point stores a hair low, from rounding down.
pub fn pct_one_decimal(x: f64) -> f64 {
    if !x.is_finite() {
        return x;
    }
    let tenths = (x * 10.0 + x.signum() * 1e-9).round();
    tenths / 10.0 + 0.0
}

/// The change as text for a figure that was judged `ok` against the limit.
/// One decimal when that reads the same verdict as the raw figure; otherwise
/// the fewest decimals (2 to 4) that do, so a table that says Fail never
/// shows a figure like -5.0%.
fn pct_judged_text(raw: f64, ok: bool) -> String {
    let agrees = |shown: f64| (shown >= -PASS_WITHIN_PCT) == ok;
    let one = pct_one_decimal(raw);
    if agrees(one) {
        return pct_text(one);
    }
    for d in 2..=4 {
        let scale = 10f64.powi(d);
        let r = (raw * scale + raw.signum() * 1e-9).round() / scale + 0.0;
        if agrees(r) {
            return format!("{r:+.prec$}%", prec = d as usize);
        }
    }
    format!("{raw:+.4}%")
}

fn pct_text(rounded: f64) -> String {
    if rounded == 0.0 {
        "0.0%".to_string()
    } else {
        format!("{rounded:+.1}%")
    }
}

/// A group of runs compared as one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Condition {
    /// The game alone.
    A,
    /// The game plus the load, no confinement.
    B,
    /// The game plus the load, confined.
    C,
}

impl Condition {
    pub const ALL: [Condition; 3] = [Condition::A, Condition::B, Condition::C];

    pub fn name(self) -> &'static str {
        match self {
            Condition::A => "A",
            Condition::B => "B",
            Condition::C => "C",
        }
    }

    fn from_label(label: &str) -> Option<Condition> {
        let l = label.to_ascii_lowercase();
        if l.contains("warm") || l.contains("agent") {
            return None;
        }
        match l.split_once('-')?.0 {
            "a" => Some(Condition::A),
            "b" => Some(Condition::B),
            "c" => Some(Condition::C),
            _ => None,
        }
    }
}

/// Whether a condition meets the 5% rule against A.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleStatus {
    Pass,
    Fail,
    /// The numbers cannot be trusted. Never a pass.
    Inconclusive,
}

impl RuleStatus {
    pub fn text(self) -> &'static str {
        match self {
            RuleStatus::Pass => "Pass",
            RuleStatus::Fail => "Fail",
            RuleStatus::Inconclusive => "Inconclusive",
        }
    }

    pub fn is_pass(self) -> bool {
        self == RuleStatus::Pass
    }
}

/// The overall reading of the table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase3 {
    Pass,
    Fail,
    Inconclusive,
    /// B is already within 5% of A.
    ConfinementUnnecessary,
    /// Runs are missing; the text says which.
    Incomplete(String),
}

fn verdict_text(v: Verdict) -> &'static str {
    match v {
        Verdict::Better => "Better",
        Verdict::Worse => "Worse",
        Verdict::NoEffect => "No effect",
        Verdict::Inconclusive => "Inconclusive",
    }
}

/// One line of the comparison table.
#[derive(Debug, Clone, PartialEq)]
pub struct ConditionRow {
    pub condition: Condition,
    pub runs: usize,
    pub avg_text: String,
    pub low1_text: String,
    pub low01_text: String,
    pub p99_text: String,
    /// Spread of the runs' 1% lows, or "n/a" with fewer than two runs.
    pub noise_text: String,
    /// Change of the mean 1% low against A, one decimal, signed. `None` for A
    /// itself and when A is missing.
    pub vs_a_text: Option<String>,
    /// The core's verdict against A.
    pub verdict: Option<Verdict>,
    pub verdict_text: Option<String>,
    /// The Phase 3 rule: both criteria below must hold.
    pub rule: Option<RuleStatus>,
    /// The 1% low is not more than 5.0% below A's (faster is fine).
    pub low1_ok: Option<bool>,
    /// The p99 frame time is no worse than A's beyond A's noise bound.
    pub p99_ok: Option<bool>,
    pub p99_note: Option<String>,
    /// Which criteria failed, in words (empty unless the rule is Fail).
    pub failures: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Comparison {
    pub rows: Vec<ConditionRow>,
    pub phase3: Phase3,
    pub summary: String,
    /// C's own result, also when the overall reading is something else.
    pub c_status: Option<RuleStatus>,
}

/// One captured run in the list.
#[derive(Debug, Clone, PartialEq)]
pub struct ResultRow {
    pub file: String,
    pub label: String,
    pub when: String,
    pub low1_text: String,
    pub avg_text: String,
    pub condition: Option<Condition>,
}

struct Means {
    avg: f64,
    low1: f64,
    low01: f64,
    p99: f64,
}

fn means(set: &RunSet) -> Means {
    let n = set.runs.len() as f64;
    let sum =
        |f: fn(&p0und_core::stats::FrameStats) -> f64| set.runs.iter().map(f).sum::<f64>() / n;
    Means {
        avg: sum(|r| r.avg_fps),
        low1: sum(|r| r.low1_fps),
        low01: sum(|r| r.low01_fps),
        p99: sum(|r| r.p99_ms),
    }
}

fn noise_text(set: &RunSet) -> String {
    if set.runs.len() < 2 {
        return "n/a".to_string();
    }
    let n = noise_bound(set);
    if n.is_finite() {
        format!("{:.1}%", n * 100.0)
    } else {
        "n/a".to_string()
    }
}

/// The Bench page without any drawing.
pub struct BenchVm {
    results: Vec<CaptureResult>,
    assignments: HashMap<String, Condition>,
    game: Game,
    load: LoadState,
    skipped: usize,
    cmp: Comparison,
}

impl Default for BenchVm {
    fn default() -> Self {
        BenchVm::new()
    }
}

impl BenchVm {
    pub fn new() -> BenchVm {
        let mut vm = BenchVm {
            results: Vec::new(),
            assignments: HashMap::new(),
            game: Game::Fortnite,
            load: LoadState::Loading,
            skipped: 0,
            cmp: Comparison {
                rows: Vec::new(),
                phase3: Phase3::Incomplete(String::new()),
                summary: String::new(),
                c_status: None,
            },
        };
        vm.recompute();
        vm
    }

    pub fn latency_note(&self) -> &'static str {
        LATENCY_NOTE
    }

    pub fn load_state(&self) -> &LoadState {
        &self.load
    }

    /// Start reading again (the Refresh button).
    pub fn set_loading(&mut self) {
        self.load = LoadState::Loading;
    }

    /// Take the outcome of reading the results folder. Assignments of files
    /// that are still there are kept.
    pub fn set_results(&mut self, r: Result<Listing<CaptureResult>, String>) {
        match r {
            Ok(l) => {
                let mut items = l.items;
                items.sort_by(|a, b| b.stamp.cmp(&a.stamp).then_with(|| b.file.cmp(&a.file)));
                self.skipped = l.skipped;
                self.results = items;
                let files: Vec<&str> = self.results.iter().map(|r| r.file.as_str()).collect();
                self.assignments.retain(|f, _| files.contains(&f.as_str()));
                self.load = LoadState::Ready;
            }
            Err(e) => {
                self.results.clear();
                self.assignments.clear();
                self.skipped = 0;
                self.load = LoadState::Failed(clean_message(&e));
            }
        }
        self.recompute();
    }

    pub fn is_empty(&self) -> bool {
        self.results.is_empty()
    }

    pub fn empty_note(&self) -> &'static str {
        "No results yet. Capture runs with `p0und bench capture` (see the dev-load run sheet) or press \"Test this tweak\" on the Tweaks page, then press Refresh."
    }

    pub fn skipped_note(&self) -> Option<String> {
        (self.skipped > 0).then(|| {
            format!(
                "{} file(s) in the results folder could not be read and were skipped.",
                self.skipped
            )
        })
    }

    pub fn selected_game(&self) -> Game {
        self.game
    }

    pub fn select_game(&mut self, game: Game) {
        self.game = game;
        self.recompute();
    }

    /// The selected game's runs, newest first.
    pub fn results(&self) -> Vec<ResultRow> {
        self.results
            .iter()
            .filter(|r| r.game == self.game)
            .map(|r| ResultRow {
                file: r.file.clone(),
                label: r.label.clone(),
                when: pretty_stamp(&r.stamp),
                low1_text: format!("{:.1}", r.stats.low1_fps),
                avg_text: format!("{:.1}", r.stats.avg_fps),
                condition: self.assignments.get(&r.file).copied(),
            })
            .collect()
    }

    pub fn condition_of(&self, file: &str) -> Option<Condition> {
        self.assignments.get(file).copied()
    }

    /// Put a result in a condition (or none). Unknown files are ignored.
    pub fn assign(&mut self, file: &str, cond: Option<Condition>) {
        if !self.results.iter().any(|r| r.file == file) {
            return;
        }
        match cond {
            Some(c) => {
                self.assignments.insert(file.to_string(), c);
            }
            None => {
                self.assignments.remove(file);
            }
        }
        self.recompute();
    }

    /// Group by label, as the run sheet names them: `A-r1`, `B-r2`, `C-r3`.
    /// Warm-up runs and `agent` runs (the second pass) stay out.
    pub fn auto_assign(&mut self) {
        self.assignments.clear();
        for r in &self.results {
            if let Some(c) = Condition::from_label(&r.label) {
                self.assignments.insert(r.file.clone(), c);
            }
        }
        self.recompute();
    }

    pub fn comparison(&self) -> &Comparison {
        &self.cmp
    }

    fn set_for(&self, cond: Condition) -> RunSet {
        let mut picked: Vec<&CaptureResult> = self
            .results
            .iter()
            .filter(|r| r.game == self.game && self.assignments.get(&r.file) == Some(&cond))
            .collect();
        picked.sort_by(|a, b| a.stamp.cmp(&b.stamp).then_with(|| a.file.cmp(&b.file)));
        let mut set = RunSet::new(cond.name());
        for r in picked {
            set.push(r.stats.clone());
        }
        set
    }

    fn recompute(&mut self) {
        let sets: Vec<(Condition, RunSet)> = Condition::ALL
            .iter()
            .map(|&c| (c, self.set_for(c)))
            .filter(|(_, s)| !s.runs.is_empty())
            .collect();
        let a = sets
            .iter()
            .find(|(c, _)| *c == Condition::A)
            .map(|(_, s)| s);

        let mut rows = Vec::new();
        for (cond, set) in &sets {
            let m = means(set);
            let mut row = ConditionRow {
                condition: *cond,
                runs: set.runs.len(),
                avg_text: num_text(m.avg, 1, ""),
                low1_text: num_text(m.low1, 1, ""),
                low01_text: num_text(m.low01, 1, ""),
                p99_text: num_text(m.p99, 2, " ms"),
                noise_text: noise_text(set),
                vs_a_text: None,
                verdict: None,
                verdict_text: None,
                rule: None,
                low1_ok: None,
                p99_ok: None,
                p99_note: None,
                failures: Vec::new(),
            };
            if *cond != Condition::A {
                if let Some(a_set) = a {
                    rate(&mut row, a_set, set);
                }
            }
            rows.push(row);
        }

        let (phase3, summary) = self.judge(&rows);
        let c_status = rows
            .iter()
            .find(|r| r.condition == Condition::C)
            .and_then(|r| r.rule);
        self.cmp = Comparison {
            rows,
            phase3,
            summary,
            c_status,
        };
    }

    fn judge(&self, rows: &[ConditionRow]) -> (Phase3, String) {
        let find = |c: Condition| rows.iter().find(|r| r.condition == c);
        if find(Condition::A).is_none() {
            let why = "Assign at least one run to A (the game alone).".to_string();
            return (
                Phase3::Incomplete(why.clone()),
                format!("Not enough data: {why}"),
            );
        }
        let c_row = find(Condition::C);
        let c_failures = c_row.map(|r| r.failures.join("; ")).unwrap_or_default();
        let c_text = match c_row {
            None => "C: no runs assigned yet".to_string(),
            Some(r) => match r.rule {
                Some(RuleStatus::Pass) => "C: Pass".to_string(),
                Some(RuleStatus::Fail) => format!("C: Fail ({c_failures})"),
                Some(RuleStatus::Inconclusive) | None => "C: Inconclusive".to_string(),
            },
        };
        if find(Condition::B).and_then(|r| r.rule) == Some(RuleStatus::Pass) {
            let b_change = find(Condition::B)
                .and_then(|r| r.vs_a_text.clone())
                .unwrap_or_default();
            return (
                Phase3::ConfinementUnnecessary,
                format!(
                    "B already passes the same test against A ({b_change}): confinement is unnecessary for this load. {c_text}."
                ),
            );
        }
        match c_row.and_then(|r| r.rule) {
            None if c_row.is_none() => {
                let why = "Assign runs to C (the game plus the load, with dev mode on).".to_string();
                (
                    Phase3::Incomplete(why.clone()),
                    format!("Not enough data: {why}"),
                )
            }
            Some(RuleStatus::Pass) => (
                Phase3::Pass,
                format!(
                    "Pass: C's 1% low is {} against A (at most {PASS_WITHIN_PCT:.1}% below A is allowed) and its p99 frame time is within A's noise bound.",
                    c_row.and_then(|r| r.vs_a_text.clone()).unwrap_or_default()
                ),
            ),
            Some(RuleStatus::Fail) => (Phase3::Fail, format!("Fail (C): {c_failures}.")),
            _ => (
                Phase3::Inconclusive,
                "Inconclusive: the numbers cannot be trusted (A and C each need 3 or more runs, A must be steady, and every figure must be a real number). This does not count as passing."
                    .to_string(),
            ),
        }
    }
}

/// `1234.5` with `decimals`, or "n/a" for a number that is not finite.
fn num_text(x: f64, decimals: usize, unit: &str) -> String {
    if x.is_finite() {
        format!("{x:.decimals$}{unit}")
    } else {
        "n/a".to_string()
    }
}

/// Fill in a B or C row against A: the core's verdict and the Phase 3 rule.
///
/// Pass needs BOTH: the mean 1% low is not more than [`PASS_WITHIN_PCT`]
/// below A's, judged on the RAW percentage (faster than A is fine) AND the
/// mean p99 frame time is not worse than A's by more than A's own noise
/// bound. Anything that cannot be trusted is Inconclusive.
fn rate(row: &mut ConditionRow, a_set: &RunSet, set: &RunSet) {
    let p3 = phase3_verdict(a_set, set);
    let verdict = p3.verdict;
    row.verdict = Some(verdict);
    row.verdict_text = Some(verdict_text(verdict).to_string());
    row.vs_a_text = p3.low1_pct.map(|r| pct_text(pct_one_decimal(r)));

    let (Some(raw), Some(low1_ok), Some(p99_ok), Some(p99_raw)) =
        (p3.low1_pct, p3.low1_ok, p3.p99_ok, p3.p99_pct)
    else {
        row.rule = Some(RuleStatus::Inconclusive);
        return;
    };
    let a_noise = p3.a_noise;

    // The shown figure gets more decimals when one decimal would read as the
    // opposite verdict.
    let pct_shown = pct_judged_text(raw, low1_ok);
    row.vs_a_text = Some(pct_shown.clone());
    let p99_change = pct_one_decimal(p99_raw);
    row.low1_ok = Some(low1_ok);
    row.p99_ok = Some(p99_ok);
    row.p99_note = Some(format!(
        "p99 frame time {} vs A: {} the baseline noise ({:.1}%)",
        pct_text(p99_change),
        if p99_ok { "within" } else { "worse than" },
        a_noise * 100.0
    ));
    if !low1_ok {
        row.failures.push(format!(
            "1% low is {pct_shown} against A (at most {PASS_WITHIN_PCT:.1}% below A is allowed)"
        ));
    }
    if !p99_ok {
        row.failures.push(format!(
            "p99 frame time is {} against A, worse than A's noise bound of {:.1}%",
            pct_text(p99_change),
            a_noise * 100.0
        ));
    }
    row.rule = Some(if low1_ok && p99_ok {
        RuleStatus::Pass
    } else {
        RuleStatus::Fail
    });
}

// ------------------------------------------------------------ page

const ERROR_COLOR: Color32 = Color32::from_rgb(240, 120, 110);
const OK_COLOR: Color32 = Color32::from_rgb(120, 200, 130);
const WARN_COLOR: Color32 = Color32::from_rgb(235, 190, 90);
const INFO_COLOR: Color32 = Color32::from_rgb(160, 170, 185);

type Loaded = Result<Listing<CaptureResult>, String>;

pub struct BenchPage {
    pub vm: BenchVm,
    source: Arc<dyn ResultsSource>,
    rx: Option<Receiver<Loaded>>,
    started: bool,
}

impl Default for BenchPage {
    fn default() -> Self {
        let source: Arc<dyn ResultsSource> = match FolderResults::default_dir() {
            Ok(dir) => Arc::new(FolderResults::new(&dir)),
            Err(e) => Arc::new(Unavailable(format!("no data folder: {e}"))),
        };
        BenchPage::with_source(source)
    }
}

/// A results source that is not there (the data folder cannot be found).
pub struct Unavailable(pub String);

impl ResultsSource for Unavailable {
    fn captures(&self) -> Result<Listing<CaptureResult>, String> {
        Err(self.0.clone())
    }

    fn net_reports(&self) -> Result<Listing<crate::results::NetReport>, String> {
        Err(self.0.clone())
    }
}

impl BenchPage {
    pub fn with_source(source: Arc<dyn ResultsSource>) -> BenchPage {
        BenchPage {
            vm: BenchVm::new(),
            source,
            rx: None,
            started: false,
        }
    }

    fn start_load(&mut self, ctx: &egui::Context) {
        let (tx, rx) = mpsc::channel();
        let source = Arc::clone(&self.source);
        let ctx = ctx.clone();
        let spawned = std::thread::Builder::new()
            .name("p0und-ui-bench-load".to_string())
            .spawn({
                let tx = tx.clone();
                move || {
                    let _ = tx.send(source.captures());
                    ctx.request_repaint();
                }
            });
        if let Err(e) = spawned {
            let _ = tx.send(Err(format!("cannot start the loader thread: {e}")));
        }
        self.vm.set_loading();
        self.rx = Some(rx);
    }

    fn poll_load(&mut self) {
        let Some(rx) = &self.rx else { return };
        match rx.try_recv() {
            Ok(r) => {
                self.vm.set_results(r);
                self.vm.auto_assign_if_unassigned();
                self.rx = None;
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => {
                self.vm
                    .set_results(Err("the loader stopped early".to_string()));
                self.rx = None;
            }
        }
    }
}

impl BenchVm {
    /// After the first load, group by label so the table is filled in; later
    /// loads keep the user's choices.
    pub fn auto_assign_if_unassigned(&mut self) {
        if self.assignments.is_empty() {
            self.auto_assign();
        }
    }
}

impl PageView for BenchPage {
    fn ui(&mut self, ui: &mut egui::Ui, _out: &mut Outbox) {
        if !self.started {
            self.started = true;
            let ctx = ui.ctx().clone();
            self.start_load(&ctx);
        }
        self.poll_load();

        ui.heading("Bench");
        ui.add_space(4.0);
        ui.colored_label(WARN_COLOR, self.vm.latency_note());
        ui.add_space(6.0);

        match self.vm.load_state().clone() {
            LoadState::Loading => {
                ui.label("Reading the results folder...");
            }
            LoadState::Failed(why) => {
                ui.colored_label(ERROR_COLOR, format!("Could not read the results: {why}"));
            }
            LoadState::Ready => {}
        }
        if let Some(n) = self.vm.skipped_note() {
            ui.colored_label(INFO_COLOR, n);
        }
        ui.horizontal(|ui| {
            for game in GAMES {
                let name = match game {
                    Game::Fortnite => "Fortnite",
                    Game::Valorant => "Valorant",
                    Game::Custom(_) => "Added game",
                };
                if ui
                    .selectable_label(self.vm.selected_game() == game, name)
                    .clicked()
                {
                    self.vm.select_game(game);
                }
            }
            ui.separator();
            if ui.button("Refresh").clicked() {
                let ctx = ui.ctx().clone();
                self.start_load(&ctx);
            }
            if ui
                .button("Group by label")
                .on_hover_text("Put runs labelled A-..., B-... and C-... in conditions A, B and C. Warm-up and agent runs stay out.")
                .clicked()
            {
                self.vm.auto_assign();
            }
        });
        ui.add_space(8.0);

        if self.vm.is_empty() && *self.vm.load_state() == LoadState::Ready {
            ui.label(self.vm.empty_note());
            return;
        }

        self.draw_comparison(ui);
        ui.add_space(10.0);
        ui.separator();
        ui.label(RichText::new("Runs").strong());
        self.draw_runs(ui);
    }
}

impl BenchPage {
    fn draw_comparison(&self, ui: &mut egui::Ui) {
        let cmp = self.vm.comparison();
        let colour = match cmp.phase3 {
            Phase3::Pass | Phase3::ConfinementUnnecessary => OK_COLOR,
            Phase3::Fail => ERROR_COLOR,
            Phase3::Inconclusive | Phase3::Incomplete(_) => WARN_COLOR,
        };
        ui.colored_label(colour, &cmp.summary);
        if cmp.rows.is_empty() {
            return;
        }
        ui.add_space(6.0);
        egui::Grid::new("bench_compare")
            .num_columns(10)
            .striped(true)
            .spacing([12.0, 5.0])
            .show(ui, |ui| {
                for h in [
                    "", "Runs", "Avg FPS", "1% low", "0.1% low", "p99 frame time", "Noise", "1% low vs A",
                    "Verdict vs A", "Phase 3 rule",
                ] {
                    ui.label(RichText::new(h).strong());
                }
                ui.end_row();
                for r in &cmp.rows {
                    ui.label(RichText::new(r.condition.name()).strong());
                    ui.label(r.runs.to_string());
                    ui.label(&r.avg_text);
                    ui.label(&r.low1_text);
                    ui.label(&r.low01_text);
                    let p99 = ui.label(&r.p99_text);
                    if let Some(n) = &r.p99_note {
                        p99.on_hover_text(n);
                    }
                    ui.label(&r.noise_text).on_hover_text(
                        "How far apart the runs' 1% lows are, as a share of their mean. Over 10% on A means the test cannot judge anything.",
                    );
                    ui.label(r.vs_a_text.as_deref().unwrap_or("-"));
                    ui.label(r.verdict_text.as_deref().unwrap_or("baseline"));
                    match r.rule {
                        Some(RuleStatus::Pass) => ui.colored_label(OK_COLOR, "Pass"),
                        Some(RuleStatus::Fail) => ui.colored_label(ERROR_COLOR, "Fail"),
                        Some(RuleStatus::Inconclusive) => ui.colored_label(WARN_COLOR, "Inconclusive"),
                        None => ui.label("-"),
                    };
                    ui.end_row();
                }
            });
        for r in &self.vm.comparison().rows {
            if let Some(n) = &r.p99_note {
                ui.label(
                    RichText::new(format!("{}: {n}", r.condition.name()))
                        .small()
                        .color(INFO_COLOR),
                );
            }
            for f in &r.failures {
                ui.colored_label(ERROR_COLOR, format!("{}: {f}", r.condition.name()));
            }
        }
    }

    fn draw_runs(&mut self, ui: &mut egui::Ui) {
        let rows = self.vm.results();
        egui::ScrollArea::vertical()
            .max_height(260.0)
            .show(ui, |ui| {
                egui::Grid::new("bench_runs")
                    .num_columns(5)
                    .striped(true)
                    .spacing([12.0, 4.0])
                    .show(ui, |ui| {
                        for h in ["Label", "When", "Avg FPS", "1% low", "Condition"] {
                            ui.label(RichText::new(h).strong());
                        }
                        ui.end_row();
                        for r in &rows {
                            ui.label(&r.label);
                            ui.label(&r.when);
                            ui.label(&r.avg_text);
                            ui.label(&r.low1_text);
                            let mut cond = r.condition;
                            egui::ComboBox::from_id_salt(&r.file)
                                .selected_text(cond.map_or("none", Condition::name))
                                .width(60.0)
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(&mut cond, None, "none");
                                    for c in Condition::ALL {
                                        ui.selectable_value(&mut cond, Some(c), c.name());
                                    }
                                });
                            if cond != r.condition {
                                self.vm.assign(&r.file, cond);
                            }
                            ui.end_row();
                        }
                    });
            });
    }
}

#[cfg(test)]
mod draw_tests {
    use super::*;
    use crate::pages::draw_headless;
    use p0und_core::stats::FrameStats;

    fn result(label: &str, i: u32, low1: f64) -> CaptureResult {
        CaptureResult {
            file: format!("{label}-{i}.json"),
            label: label.to_string(),
            game: Game::Fortnite,
            stamp: format!("20261112-03000{i}"),
            seconds: 90,
            stats: FrameStats {
                avg_fps: low1 * 1.5,
                low1_fps: low1,
                low01_fps: low1 * 0.8,
                p99_ms: 1000.0 / low1,
                frames: 5000,
            },
        }
    }

    #[test]
    fn draws_in_every_state_without_panicking() {
        let mut page = BenchPage::with_source(Arc::new(Unavailable("none".into())));
        page.started = true;
        draw_headless(&mut page); // loading
        page.vm.set_results(Err("cannot read".into()));
        draw_headless(&mut page); // failed
        page.vm.set_results(Ok(Listing {
            items: vec![],
            skipped: 1,
        }));
        draw_headless(&mut page); // empty
        let mut items = Vec::new();
        for (label, low) in [("A", 100.0), ("B", 70.0), ("C", 98.0)] {
            for i in 1..=3 {
                items.push(result(&format!("{label}-r{i}"), i, low));
            }
        }
        page.vm.set_results(Ok(Listing { items, skipped: 0 }));
        page.vm.auto_assign();
        draw_headless(&mut page); // full table
    }
}
