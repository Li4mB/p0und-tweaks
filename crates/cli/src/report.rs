//! `p0und report`: the end-to-end report for the final evening test.
//!
//! It compares the starting snapshot (stored by the first standing apply, see
//! [`p0und_core::snapshot`]) with the CURRENT state, lists every tweak with
//! its stored verdict, says plainly whether anything is still applied, and
//! carries the idle footprint, the A/B/C table and the open run sheets.
//!
//! [`gather`] reads (the system only through [`SystemState::read`], the
//! journal without opening it for writing) and [`render`] is pure over a
//! [`ReportInputs`], so the text is the same for the same inputs.
//!
//! # Run sheets
//!
//! [`RUN_SHEETS`] is the list of every file in `docs/run-sheets` (a test keeps
//! it complete). A sheet is "pending live verification" until its file name
//! is written, one per line, in `results\run-sheets-done.txt`.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

use p0und_core::catalogue::{self, CatalogueContext};
use p0und_core::compare::{phase3_verdict, Phase3, Phase3Status, RunSet, PHASE3_PASS_WITHIN_PCT};
use p0und_core::game::Game;
use p0und_core::hw::HardwareReport;
use p0und_core::journal::{Journal, JournalEntry, Scope};
use p0und_core::snapshot::{self, Snapshot};
use p0und_core::state::{StateKey, SystemState};
use p0und_core::stats::FrameStats;
use p0und_core::verdicts::VerdictStore;

use crate::bench::verdict_word;

/// Every run sheet: file name in `docs/run-sheets` and what it proves.
pub const RUN_SHEETS: &[(&str, &str)] = &[
    (
        "presentmon-capture.md",
        "PresentMon captures both games with anti-cheat active, no warnings",
    ),
    (
        "baseline-ab.md",
        "baseline (condition A) and the noise floor in both games",
    ),
    (
        "fortnite-stretch.md",
        "Fortnite stretched and black-bar modes at 200 Hz, native returns on exit",
    ),
    (
        "valorant-stretch.md",
        "Valorant supported stretch (part 1) and true-stretch tests (part 2)",
    ),
    (
        "network-baseline.md",
        "Network baseline, bufferbloat, before and after router SQM",
    ),
    (
        "dev-load-abc.md",
        "dev mode keeps frame times intact: A game alone, B load, C load confined",
    ),
    (
        "final-evening-test.md",
        "the full evening test (and the first-time checks it walks through)",
    ),
];

/// Live checks that have no run sheet of their own; they are the stages of
/// `final-evening-test.md`.
pub const LIVE_CHECKS: &[&str] = &[
    "first real `p0und install --yes` from an elevated terminal",
    "elevated ETW live test and the 8-minute idle measurement (scripts/measure-idle.ps1)",
    "look at the screen at a stretched mode with NVIDIA scaling set to full-screen",
    "real `p0und bench net` and `--bufferbloat` against your game endpoints",
    "dev mode with VS Code open during a real game",
    "VS Code profile import and the .wslconfig change",
    "NVIDIA driver-profile and NIC write round trips (apply, check, revert, check)",
];

const IDLE_MEMORY_BUDGET_MB: f64 = 10.0;
const IDLE_CPU_BUDGET: f64 = 1.0;
const MAX_CELL: usize = 60;

// ------------------------------------------------------------------ inputs

/// How one tweak's snapshot keys compare with the current state.
#[derive(Debug, Clone, PartialEq)]
pub enum ChangeState {
    Unchanged,
    /// The keys that differ.
    Changed(Vec<KeyChange>),
    /// No key differed, but some could not be read now.
    Unreadable,
}

#[derive(Debug, Clone, PartialEq)]
pub struct KeyChange {
    pub label: String,
    pub start: String,
    pub now: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChangeRow {
    pub id: String,
    pub state: ChangeState,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TweakRow {
    pub id: String,
    pub title: String,
    pub risk: String,
    pub evidence: String,
    /// `fortnite: KEPT`, one per stored verdict; empty = not measured.
    pub verdicts: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PendingRow {
    pub id: String,
    pub title: String,
    /// `Some("Fortnite")` for a session change; `None` for a standing one.
    pub game: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct IdleSummary {
    pub file: String,
    pub samples: usize,
    pub minutes: f64,
    pub max_private_mb: f64,
    pub cpu_per_hour: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AbcRow {
    pub condition: char,
    pub runs: usize,
    pub avg_fps: f64,
    pub low1_fps: f64,
    pub low01_fps: f64,
    pub p99_ms: f64,
    /// 1% low against condition A, in percent; `None` for A or without A.
    pub low1_vs_a: Option<f64>,
    /// The Phase 3 rule against A in words: PASS, FAIL (the criterion) or inconclusive.
    pub rule: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AbcGame {
    pub game: String,
    pub rows: Vec<AbcRow>,
}

/// Everything the report shows.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ReportInputs {
    pub date: String,
    pub hardware: Option<HardwareReport>,
    pub snapshot_date: Option<String>,
    pub snapshot_error: Option<String>,
    pub changes: Vec<ChangeRow>,
    pub tweaks: Vec<TweakRow>,
    pub pending: Vec<PendingRow>,
    pub pending_error: Option<String>,
    pub verdict_error: Option<String>,
    pub idle: Option<IdleSummary>,
    pub abc: Vec<AbcGame>,
    pub done_sheets: Vec<String>,
}

/// True when the report must say FAIL: a session change is still applied, or
/// the journal could not be read.
pub fn is_fail(i: &ReportInputs) -> bool {
    i.pending_error.is_some() || i.pending.iter().any(|p| p.game.is_some())
}

// ---------------------------------------------------------------- gathering

fn lookup_ctx() -> CatalogueContext<'static> {
    CatalogueContext {
        adapter_guid: Some("{00000000-0000-0000-0000-000000000000}"),
        active_scheme: Some("00000000-0000-0000-0000-000000000000"),
        nic_name: Some("Realtek PCIe Description Only Controller"),
        portable: false,
    }
}

fn game_name(g: Game) -> &'static str {
    match g {
        Game::Fortnite => "Fortnite",
        Game::Valorant => "Valorant",
        // The terminal names the two built-in games only.
        Game::Custom(_) => "an added game",
    }
}

/// A short human label for a key.
fn key_label(k: &StateKey) -> String {
    match k {
        StateKey::Registry { name, .. } => name.clone(),
        StateKey::PowerSetting { setting, .. } => format!("power setting {setting}"),
        StateKey::ActivePowerScheme => "active power plan".into(),
        StateKey::IniKey { key, .. } => key.clone(),
        StateKey::ServiceRunning { name } => format!("service {name}"),
        StateKey::Shell { id } => id.clone(),
        StateKey::Vibrance { .. } => "vibrance".into(),
        StateKey::DisplayMode { .. } => "display mode".into(),
        StateKey::NvScaling { .. } => "NVIDIA scaling".into(),
        StateKey::ProcSettings { image, .. } => format!("process settings of {image}"),
        StateKey::NvDrs { setting, .. } => format!("driver setting {setting}"),
    }
}

fn show(v: &Option<String>) -> String {
    match v {
        None => "(not set)".to_string(),
        Some(s) => cell(s),
    }
}

/// One-line, table-safe, shortened text.
fn cell(s: &str) -> String {
    let flat: String = s
        .chars()
        .map(|c| if c == '|' || c.is_control() { ' ' } else { c })
        .collect();
    if flat.chars().count() > MAX_CELL {
        let head: String = flat.chars().take(MAX_CELL).collect();
        format!("{head}...")
    } else {
        flat
    }
}

/// Compare a snapshot with `sys`. Reads only.
pub fn compare_snapshot(snap: &Snapshot, sys: &dyn SystemState) -> Vec<ChangeRow> {
    let mut rows = Vec::new();
    for (id, kvs) in &snap.tweaks {
        let mut changed = Vec::new();
        let mut unreadable = false;
        for kv in kvs {
            let Some(key) = StateKey::from_text(&kv.key) else {
                unreadable = true;
                continue;
            };
            match sys.read(&key) {
                Ok(now) if now == kv.value => {}
                Ok(now) => changed.push(KeyChange {
                    label: key_label(&key),
                    start: show(&kv.value),
                    now: show(&now),
                }),
                Err(_) => unreadable = true,
            }
        }
        let state = if !changed.is_empty() {
            ChangeState::Changed(changed)
        } else if unreadable {
            ChangeState::Unreadable
        } else {
            ChangeState::Unchanged
        };
        rows.push(ChangeRow {
            id: id.clone(),
            state,
        });
    }
    rows
}

/// Days since 1970-01-01 for a proleptic Gregorian date.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// `2026-11-12T10:00:00.123+11:00` as seconds (the zone offset is ignored:
/// only differences within one file matter).
fn timestamp_secs(t: &str) -> Option<f64> {
    let head = t.get(..19)?;
    let b = head.as_bytes();
    if b[4] != b'-' || b[7] != b'-' || !(b[10] == b'T' || b[10] == b' ') {
        return None;
    }
    let n = |r: std::ops::Range<usize>| head.get(r)?.parse::<i64>().ok();
    let days = days_from_civil(n(0..4)?, n(5..7)?, n(8..10)?);
    Some((days * 86_400 + n(11..13)? * 3600 + n(14..16)? * 60 + n(17..19)?) as f64)
}

/// Parse a `measure-idle.ps1` CSV. `None` when it has fewer than two usable
/// samples. `file` is only carried into the summary.
pub fn parse_idle(text: &str) -> Option<IdleSummary> {
    parse_idle_named("", text)
}

fn parse_idle_named(file: &str, text: &str) -> Option<IdleSummary> {
    let mut lines = text.lines();
    if !lines.next()?.trim().starts_with("timestamp,private_bytes") {
        return None;
    }
    let mut samples: Vec<(f64, f64, f64)> = Vec::new();
    for line in lines {
        let c: Vec<&str> = line.trim().split(',').collect();
        if c.len() < 4 {
            continue;
        }
        let (Some(t), Ok(p), Ok(cpu)) = (
            timestamp_secs(c[0]),
            c[1].parse::<f64>(),
            c[3].parse::<f64>(),
        ) else {
            continue;
        };
        if p.is_finite() && cpu.is_finite() {
            samples.push((t, p, cpu));
        }
    }
    let (first, last) = (samples.first()?, samples.last()?);
    if samples.len() < 2 || last.0 <= first.0 {
        return None;
    }
    let hours = (last.0 - first.0) / 3600.0;
    Some(IdleSummary {
        file: file.to_string(),
        samples: samples.len(),
        minutes: hours * 60.0,
        max_private_mb: samples.iter().map(|s| s.1).fold(0.0, f64::max) / 1_048_576.0,
        cpu_per_hour: ((last.2 - first.2) / hours).max(0.0),
    })
}

fn file_names(dir: &Path, keep: impl Fn(&str) -> bool) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut v: Vec<String> = rd
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| keep(n))
        .collect();
    v.sort();
    v
}

/// `A-r1` style label: condition letter and run number.
fn condition_of(label: &str) -> Option<char> {
    let (c, rest) = label.split_once("-r")?;
    let mut cs = c.chars();
    let letter = cs.next()?;
    (cs.next().is_none()
        && matches!(letter, 'A' | 'B' | 'C')
        && !rest.is_empty()
        && rest.bytes().all(|b| b.is_ascii_digit()))
    .then_some(letter)
}

fn read_abc(results: &Path) -> Vec<AbcGame> {
    let names = file_names(results, |n| {
        let l = n.to_ascii_lowercase();
        l.ends_with(".json") && !l.starts_with("net-") && l != "verdicts.json"
    });
    // (game, condition, label) -> stats of the NEWEST file (names sort by stamp).
    let mut latest: BTreeMap<(String, char, String), FrameStats> = BTreeMap::new();
    for name in names {
        let Ok(text) = std::fs::read_to_string(results.join(&name)) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        let (Some(label), Some(game), Some(stats)) = (
            v.get("label").and_then(|x| x.as_str()),
            v.get("game")
                .and_then(|g| serde_json::from_value::<Game>(g.clone()).ok()),
            v.get("stats")
                .and_then(|s| serde_json::from_value::<FrameStats>(s.clone()).ok()),
        ) else {
            continue;
        };
        let Some(cond) = condition_of(label) else {
            continue;
        };
        if ![stats.avg_fps, stats.low1_fps, stats.low01_fps, stats.p99_ms]
            .iter()
            .all(|x| x.is_finite())
        {
            continue;
        }
        latest.insert((game.id().to_string(), cond, label.to_string()), stats);
    }
    let mut games: BTreeMap<String, BTreeMap<char, RunSet>> = BTreeMap::new();
    for ((game, cond, _), s) in latest {
        games
            .entry(game)
            .or_default()
            .entry(cond)
            .or_insert_with(|| RunSet::new(cond.to_string()))
            .push(s);
    }
    games
        .into_iter()
        .map(|(game, conds)| {
            let mean = |s: &RunSet, f: fn(&FrameStats) -> f64| {
                s.runs.iter().map(f).sum::<f64>() / s.runs.len() as f64
            };
            let rows = conds
                .iter()
                .map(|(c, set)| {
                    let p3 = (*c != 'A')
                        .then(|| conds.get(&'A'))
                        .flatten()
                        .map(|a| phase3_verdict(a, set));
                    AbcRow {
                        condition: *c,
                        runs: set.runs.len(),
                        avg_fps: mean(set, |s| s.avg_fps),
                        low1_fps: mean(set, |s| s.low1_fps),
                        low01_fps: mean(set, |s| s.low01_fps),
                        p99_ms: mean(set, |s| s.p99_ms),
                        low1_vs_a: p3.and_then(|p| p.low1_pct),
                        rule: p3.map_or_else(|| "-".to_string(), |p| rule_text(&p)),
                    }
                })
                .collect();
            AbcGame { game, rows }
        })
        .collect()
}

/// Read everything the report needs from the data folder `local` (the
/// `%LOCALAPPDATA%\p0und` folder) and `sys`. Read-only.
pub fn gather(
    local: &Path,
    sys: &dyn SystemState,
    hardware: Option<HardwareReport>,
    date: &str,
) -> ReportInputs {
    let results = local.join("results");
    let mut inputs = ReportInputs {
        date: date.to_string(),
        hardware,
        ..ReportInputs::default()
    };

    let mut ids: BTreeMap<String, TweakRow> = BTreeMap::new();
    let nic = inputs
        .hardware
        .as_ref()
        .map(|h| h.nic.clone())
        .filter(|n| !n.is_empty());
    let ctx = CatalogueContext {
        adapter_guid: None,
        active_scheme: None,
        nic_name: nic.as_deref(),
        portable: false,
    };
    let titles: BTreeMap<&str, (String, String, String)> = catalogue::entries_for(&lookup_ctx())
        .into_iter()
        .map(|e| {
            (
                e.spec.id,
                (
                    e.spec.title.to_string(),
                    format!("{:?}", e.spec.risk),
                    format!("{:?}", e.spec.evidence),
                ),
            )
        })
        .collect();
    let row = |id: &str| {
        let (title, risk, evidence) = titles
            .get(id)
            .cloned()
            .unwrap_or_else(|| ("-".into(), "-".into(), "-".into()));
        TweakRow {
            id: id.to_string(),
            title,
            risk,
            evidence,
            verdicts: Vec::new(),
        }
    };
    for e in catalogue::entries_for(&ctx) {
        ids.insert(e.spec.id.to_string(), row(e.spec.id));
    }

    match snapshot::load(local) {
        Ok(Some(snap)) => {
            inputs.snapshot_date = Some(snap.date.clone());
            inputs.changes = compare_snapshot(&snap, sys);
            if inputs.hardware.is_none() {
                inputs.hardware = Some(snap.hardware.clone());
            }
            for id in snap.tweaks.keys() {
                ids.entry(id.clone()).or_insert_with(|| row(id));
            }
        }
        Ok(None) => {}
        Err(e) => inputs.snapshot_error = Some(e),
    }

    let store = VerdictStore::open(&results);
    inputs.verdict_error = store.load_error().map(String::from);
    for v in store.all() {
        let r = ids
            .entry(v.tweak_id.clone())
            .or_insert_with(|| row(&v.tweak_id));
        r.verdicts
            .push(format!("{}: {}", v.game.id(), verdict_word(v.verdict)));
    }
    inputs.tweaks = ids.into_values().collect();

    match Journal::read_pending(&local.join("journal")) {
        Ok(entries) => inputs.pending = pending_rows(&entries, &titles),
        Err(e) => inputs.pending_error = Some(format!("the journal could not be read: {e}")),
    }

    inputs.idle = file_names(&results, |n| {
        n.starts_with("idle-") && n.to_ascii_lowercase().ends_with(".csv")
    })
    .iter()
    .rev()
    .find_map(|n| {
        let text = std::fs::read_to_string(results.join(n)).ok()?;
        parse_idle_named(n, &text)
    });

    inputs.abc = read_abc(&results);
    inputs.done_sheets = std::fs::read_to_string(results.join("run-sheets-done.txt"))
        .map(|t| {
            let mut v: Vec<String> = t
                .lines()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .collect();
            v.sort();
            v
        })
        .unwrap_or_default();
    inputs
}

fn pending_rows(
    entries: &[JournalEntry],
    titles: &BTreeMap<&str, (String, String, String)>,
) -> Vec<PendingRow> {
    let mut seen = std::collections::BTreeSet::new();
    let mut rows: Vec<PendingRow> = entries
        .iter()
        .filter_map(|e| {
            let game = match e.scope {
                Scope::Session { game } => Some(game_name(game).to_string()),
                Scope::Standing => None,
            };
            seen.insert((game.clone(), e.tweak_id.clone()))
                .then(|| PendingRow {
                    id: e.tweak_id.clone(),
                    title: titles
                        .get(e.tweak_id.as_str())
                        .map_or_else(|| e.tweak_id.clone(), |t| t.0.clone()),
                    game,
                })
        })
        .collect();
    rows.sort_by(|a, b| (&a.game, &a.id).cmp(&(&b.game, &b.id)));
    rows
}

// ---------------------------------------------------------------- rendering

fn pending_sheets(i: &ReportInputs) -> Vec<&'static (&'static str, &'static str)> {
    RUN_SHEETS
        .iter()
        .filter(|(f, _)| !i.done_sheets.iter().any(|d| d == f))
        .collect()
}

fn headline(i: &ReportInputs) -> String {
    if let Some(e) = &i.pending_error {
        return format!("**Result: FAIL** - {e}");
    }
    let n = i.pending.iter().filter(|p| p.game.is_some()).count();
    if n > 0 {
        format!(
            "**Result: FAIL** - {n} change(s) from a game session are still applied. \
             Nothing should be left once the game has closed."
        )
    } else {
        "**Result: PASS** - nothing from a game session is left applied.".to_string()
    }
}

/// The report as Markdown. Pure: the same inputs give the same text.
pub fn render(i: &ReportInputs) -> String {
    let mut s = format!("# p0und report - {}\n\n{}\n", i.date, headline(i));

    s.push_str("\n## Hardware\n\n");
    match &i.hardware {
        None => s.push_str("Not available.\n"),
        Some(h) => {
            let dash = |t: &str| {
                if t.is_empty() {
                    "-".to_string()
                } else {
                    cell(t)
                }
            };
            s.push_str(&format!(
                "- CPU: {}\n- GPU: {}\n- RAM: {} GB\n- Network adapter: {}\n- Windows build: {}\n",
                dash(&h.cpu),
                dash(&h.gpu),
                h.ram_gb,
                dash(&h.nic),
                h.windows_build
            ));
        }
    }

    s.push_str("\n## Starting state vs now\n\n");
    if let Some(e) = &i.snapshot_error {
        s.push_str(&format!("The starting snapshot could not be used: {e}\n"));
    } else if let Some(d) = &i.snapshot_date {
        s.push_str(&format!(
            "Starting snapshot taken {d} (before the first standing change).\n\n\
             | Tweak | Now | Details |\n|---|---|---|\n"
        ));
        for c in &i.changes {
            let (word, detail) = match &c.state {
                ChangeState::Unchanged => ("unchanged", String::new()),
                ChangeState::Unreadable => ("cannot read now", String::new()),
                ChangeState::Changed(ks) => (
                    "changed",
                    ks.iter()
                        .map(|k| format!("{}: {} -> {}", k.label, k.start, k.now))
                        .collect::<Vec<_>>()
                        .join("; "),
                ),
            };
            s.push_str(&format!("| {} | {word} | {detail} |\n", c.id));
        }
    } else {
        s.push_str(
            "no starting snapshot yet. It is stored the first time you apply a \
             standing tweak, so the comparison starts after that.\n",
        );
    }

    s.push_str("\n## Tweaks and verdicts\n\n");
    if let Some(e) = &i.verdict_error {
        s.push_str(&format!("Stored verdicts could not be read: {e}\n\n"));
    }
    s.push_str("| Tweak | Title | Risk | Evidence | Verdict |\n|---|---|---|---|---|\n");
    for t in &i.tweaks {
        let verdict = if t.verdicts.is_empty() {
            "not measured".to_string()
        } else {
            t.verdicts.join("; ")
        };
        s.push_str(&format!(
            "| {} | {} | {} | {} | {verdict} |\n",
            t.id,
            cell(&t.title),
            t.risk,
            t.evidence
        ));
    }

    s.push_str("\n## Still applied\n\n");
    if let Some(e) = &i.pending_error {
        s.push_str(&format!("{e}\n"));
    } else if i.pending.is_empty() {
        s.push_str("Nothing.\n");
    } else {
        for p in i.pending.iter().filter(|p| p.game.is_some()) {
            s.push_str(&format!(
                "- FAIL: {} session change still applied: {} ({})\n",
                p.game.as_deref().unwrap_or(""),
                cell(&p.title),
                p.id
            ));
        }
        if is_fail(i) {
            s.push_str(
                "\nClose the game, then run `p0und revert --all` and `p0und status`. \
                 If it stays, keep this report.\n",
            );
        }
        let standing: Vec<_> = i.pending.iter().filter(|p| p.game.is_none()).collect();
        if !standing.is_empty() {
            s.push_str(
                "\nStanding tweaks you applied on purpose (they stay until you turn them off):\n",
            );
            for p in standing {
                s.push_str(&format!("- {} ({})\n", cell(&p.title), p.id));
            }
        }
    }

    s.push_str("\n## Idle footprint\n\n");
    match &i.idle {
        None => s.push_str(
            "Idle footprint: not measured (run scripts/measure-idle.ps1 while the agent is running).\n",
        ),
        Some(m) => s.push_str(&format!(
            "Idle footprint: {}: {} samples over {:.1} min. Max private memory {:.2} MB \
             (budget under {IDLE_MEMORY_BUDGET_MB} MB), CPU {:.2} s per hour \
             (budget under {IDLE_CPU_BUDGET} s).\n",
            m.file, m.samples, m.minutes, m.max_private_mb, m.cpu_per_hour
        )),
    }

    s.push_str("\n## A/B/C frame-time table\n\n");
    s.push_str(
        "Rule: C passes when its 1% low is not more than 5.0% below A and its p99 is within \
         A's noise bound. Only the A-rN, B-rN and C-rN runs count; the second-pass B-agent and \
         C-agent runs and the warm-up runs are excluded.\n\n",
    );
    if i.abc.is_empty() {
        s.push_str(
            "no A/B/C bench results found in the results folder (see docs/run-sheets/dev-load-abc.md).\n",
        );
    }
    for g in &i.abc {
        s.push_str(&format!(
            "### {}\n\n| Condition | Runs | Avg FPS | 1% low | 0.1% low | p99 (ms) | 1% low vs A | Phase 3 rule |\n\
             |---|---|---|---|---|---|---|---|\n",
            g.game
        ));
        for r in &g.rows {
            let vs = r.low1_vs_a.map_or("-".to_string(), |v| format!("{v:+.1}%"));
            s.push_str(&format!(
                "| {} | {} | {:.1} | {:.1} | {:.1} | {:.2} | {vs} | {} |\n",
                r.condition, r.runs, r.avg_fps, r.low1_fps, r.low01_fps, r.p99_ms, r.rule
            ));
        }
        s.push('\n');
    }

    s.push_str("\n## Pending live verification\n\n");
    let pending = pending_sheets(i);
    if pending.is_empty() {
        s.push_str("Every run sheet is marked done.\n");
    }
    for (file, what) in pending {
        s.push_str(&format!("- {file}: {what} - pending live verification\n"));
        if *file == "final-evening-test.md" {
            for c in LIVE_CHECKS {
                s.push_str(&format!("  - {c}\n"));
            }
        }
    }

    s.push_str(
        "\n## Honest limits\n\n\
         - PresentMon latency is a proxy: it measures frame pacing and the present-to-display \
         path, not click-to-photon. True latency needs hardware such as a Reflex Analyzer monitor.\n\
         - Valorant in-game options such as NVIDIA Reflex cannot be set from a file here; change \
         them in the game's own menu.\n\
         - Evidence labels are honest: Proven (measured or documented), Plausible (sound reasoning, \
         unmeasured here), Folklore (repeated online, no evidence). Folklore tweaks are off by \
         default and only turn on with a stored kept verdict.\n\
         - A verdict holds for this PC, these settings and the scene you tested.\n",
    );
    s
}

/// The same facts as JSON.
pub fn render_json(i: &ReportInputs) -> serde_json::Value {
    let changes: Vec<_> = i
        .changes
        .iter()
        .map(|c| match &c.state {
            ChangeState::Unchanged => serde_json::json!({"tweak": c.id, "state": "unchanged"}),
            ChangeState::Unreadable => {
                serde_json::json!({"tweak": c.id, "state": "unreadable"})
            }
            ChangeState::Changed(ks) => serde_json::json!({
                "tweak": c.id, "state": "changed",
                "keys": ks.iter().map(|k| serde_json::json!(
                    {"key": k.label, "start": k.start, "now": k.now})).collect::<Vec<_>>(),
            }),
        })
        .collect();
    serde_json::json!({
        "date": i.date,
        "result": if is_fail(i) { "FAIL" } else { "PASS" },
        "hardware": i.hardware,
        "starting_snapshot": i.snapshot_date,
        "snapshot_error": i.snapshot_error,
        "changes": changes,
        "tweaks": i.tweaks.iter().map(|t| serde_json::json!({
            "id": t.id, "title": t.title, "risk": t.risk,
            "evidence": t.evidence, "verdicts": t.verdicts})).collect::<Vec<_>>(),
        "still_applied": i.pending.iter().map(|p| serde_json::json!({
            "tweak": p.id, "title": p.title, "game": p.game})).collect::<Vec<_>>(),
        "journal_error": i.pending_error,
        "idle": i.idle.as_ref().map(|m| serde_json::json!({
            "file": m.file, "samples": m.samples, "minutes": m.minutes,
            "max_private_mb": m.max_private_mb, "cpu_seconds_per_hour": m.cpu_per_hour})),
        "abc": i.abc.iter().map(|g| serde_json::json!({
            "game": g.game,
            "rows": g.rows.iter().map(|r| serde_json::json!({
                "condition": r.condition.to_string(), "runs": r.runs,
                "avg_fps": r.avg_fps, "low1_fps": r.low1_fps, "low01_fps": r.low01_fps,
                "p99_ms": r.p99_ms, "low1_vs_a_percent": r.low1_vs_a, "rule": r.rule})).collect::<Vec<_>>()
        })).collect::<Vec<_>>(),
        "pending_live_verification": pending_sheets(i).iter()
            .map(|(f, w)| serde_json::json!({"sheet": f, "what": w})).collect::<Vec<_>>(),
    })
}

// ------------------------------------------------------------------ command

/// Today's UTC date as `YYYY-MM-DD`.
pub fn today_utc() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let stamp = p0und_core::bench::utc_stamp(secs);
    format!("{}-{}-{}", &stamp[..4], &stamp[4..6], &stamp[6..8])
}

/// Build the report from `local`, write it to `out_path` (default
/// `<local>\results\report-<date>.md`) and print a summary, or the JSON with
/// `json`. Exit code 1 for FAIL or when the file cannot be written.
#[allow(clippy::too_many_arguments)]
pub fn report_command(
    local: &Path,
    sys: &dyn SystemState,
    detect: impl FnOnce() -> std::io::Result<HardwareReport>,
    date: &str,
    out_path: Option<&Path>,
    json: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let hardware = match detect() {
        Ok(h) => Some(h),
        Err(e) => {
            let _ = writeln!(err, "p0und: hardware detection failed (continuing): {e}");
            None
        }
    };
    let inputs = gather(local, sys, hardware, date);
    let md = render(&inputs);
    let path = out_path.map_or_else(
        || local.join("results").join(format!("report-{date}.md")),
        Path::to_path_buf,
    );
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        if let Err(e) = std::fs::create_dir_all(parent) {
            let _ = writeln!(err, "p0und: cannot create {}: {e}", parent.display());
            return 1;
        }
    }
    if let Err(e) = std::fs::write(&path, &md) {
        let _ = writeln!(err, "p0und: cannot write {}: {e}", path.display());
        return 1;
    }
    if json {
        let mut v = render_json(&inputs);
        v["written_to"] = serde_json::json!(path.display().to_string());
        match serde_json::to_string_pretty(&v) {
            Ok(t) => {
                let _ = writeln!(out, "{t}");
            }
            Err(e) => {
                let _ = writeln!(err, "p0und: cannot encode the report: {e}");
                return 1;
            }
        }
    } else {
        let line = headline(&inputs).replace("**", "");
        let _ = writeln!(out, "{line}\nreport written to {}", path.display());
    }
    i32::from(is_fail(&inputs))
}

/// The Phase 3 rule outcome in words, naming the failing criterion.
fn rule_text(p: &Phase3) -> String {
    match p.status {
        Phase3Status::Pass => "PASS".to_string(),
        Phase3Status::Inconclusive => "inconclusive".to_string(),
        Phase3Status::Fail => {
            let mut why = Vec::new();
            if p.low1_ok == Some(false) {
                why.push(format!(
                    "1% low more than {PHASE3_PASS_WITHIN_PCT:.1}% below A"
                ));
            }
            if p.p99_ok == Some(false) {
                why.push("p99 worse than A's noise bound".to_string());
            }
            format!("FAIL ({})", why.join("; "))
        }
    }
}
