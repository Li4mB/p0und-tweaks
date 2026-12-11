//! Bench and Network page tests. No window and no network: the results
//! folder is a fake or a throw-away temp folder, pings and the bufferbloat
//! upload are scripted.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use p0und_core::compare::Verdict;
use p0und_core::game::Game;
use p0und_core::netadvice::router_guidance;
use p0und_core::netstats::{summarize, BufferbloatResult, PingSummary};
use p0und_core::stats::FrameStats;
use p0und_win::icmp::Pinger;

use p0und_ui::pages::bench::{
    pct_one_decimal, BenchVm, Condition, Phase3, RuleStatus, LATENCY_NOTE, PASS_WITHIN_PCT,
};
use p0und_ui::pages::network::{
    run_bench_net, run_probe, NetProbe, NetState, NetVm, ProbeJob, REPORT_DIR_NAME,
};
use p0und_ui::results::{
    parse_capture, parse_net_report, CaptureResult, FolderResults, Listing, NetReport, NetTarget,
    ResultsSource,
};
use p0und_ui::vm::LoadState;

// ------------------------------------------------------------ fixtures

fn stats(low1: f64) -> FrameStats {
    FrameStats {
        avg_fps: low1 * 1.5,
        low1_fps: low1,
        low01_fps: low1 * 0.8,
        p99_ms: 10.0,
        frames: 6000,
    }
}

fn capture(label: &str, game: Game, stamp: &str, low1: f64) -> CaptureResult {
    CaptureResult {
        file: format!("{label}-{stamp}.json"),
        label: label.to_string(),
        game,
        stamp: stamp.to_string(),
        seconds: 90,
        stats: stats(low1),
    }
}

fn listing(items: Vec<CaptureResult>) -> Result<Listing<CaptureResult>, String> {
    Ok(Listing { items, skipped: 0 })
}

/// Three runs of one condition, each with the given 1% low.
fn runs(label: &str, game: Game, lows: [f64; 3]) -> Vec<CaptureResult> {
    lows.iter()
        .enumerate()
        .map(|(i, low)| {
            capture(
                &format!("{label}-r{}", i + 1),
                game,
                &format!("20261112-0300{:02}", i),
                *low,
            )
        })
        .collect()
}

fn vm_with_abc(a: [f64; 3], b: [f64; 3], c: [f64; 3]) -> BenchVm {
    let mut all = runs("A", Game::Fortnite, a);
    all.extend(runs("B", Game::Fortnite, b));
    all.extend(runs("C", Game::Fortnite, c));
    let mut vm = BenchVm::new();
    vm.set_results(listing(all));
    vm.auto_assign();
    vm
}

fn row(vm: &BenchVm, c: Condition) -> &p0und_ui::pages::bench::ConditionRow {
    vm.comparison()
        .rows
        .iter()
        .find(|r| r.condition == c)
        .unwrap_or_else(|| panic!("no row for {c:?}"))
}

// ------------------------------------------------------------ percentages

#[test]
fn percentages_use_one_decimal_rounded_half_away_from_zero() {
    assert_eq!(pct_one_decimal(4.95), 5.0);
    assert_eq!(pct_one_decimal(-4.95), -5.0);
    assert_eq!(pct_one_decimal(5.04), 5.0);
    assert_eq!(pct_one_decimal(-5.04), -5.0);
    assert_eq!(pct_one_decimal(5.05), 5.1);
    assert_eq!(pct_one_decimal(-5.05), -5.1);
    assert_eq!(pct_one_decimal(0.04), 0.0);
    assert_eq!(pct_one_decimal(-0.04), 0.0);
    assert!(
        pct_one_decimal(-0.04).is_sign_positive(),
        "no negative zero"
    );
    assert_eq!(pct_one_decimal(12.34), 12.3);
}

#[test]
fn the_rule_passes_at_exactly_5_and_the_boundary_cases_round_as_shown() {
    assert_eq!(PASS_WITHIN_PCT, 5.0);
    // (C's 1% low against an A of 100; the signed change and the verdict.)
    for (c, text, pass) in [
        (95.05, "-5.0%", true),   // -4.95 rounds to -5.0
        (95.0, "-5.0%", true),    // exactly 5
        (94.96, "-5.04%", false), // -5.04 is beyond -5.0 and shows two decimals
        (94.95, "-5.1%", false),  // -5.05 rounds to -5.1
        (96.0, "-4.0%", true),
        (100.0, "0.0%", true),
        (104.96, "+5.0%", true),
        (105.04, "+5.0%", true),
        (105.05, "+5.1%", true),
        (90.0, "-10.0%", false),
    ] {
        let vm = vm_with_abc([100.0; 3], [50.0; 3], [c; 3]);
        let r = row(&vm, Condition::C);
        assert_eq!(r.vs_a_text.as_deref(), Some(text), "C = {c}");
        let want = if pass {
            RuleStatus::Pass
        } else {
            RuleStatus::Fail
        };
        assert_eq!(r.rule, Some(want), "C = {c}");
    }
}

#[test]
fn the_percentage_is_of_the_mean_1_percent_low_of_the_runs() {
    let vm = vm_with_abc([100.0, 100.0, 100.0], [100.0; 3], [93.0, 96.0, 96.0]);
    // Mean 95.0 against 100.0.
    assert_eq!(row(&vm, Condition::C).vs_a_text.as_deref(), Some("-5.0%"));
    assert_eq!(row(&vm, Condition::C).rule, Some(RuleStatus::Pass));
}

// ------------------------------------------------------------ table

#[test]
fn the_table_shows_the_means_noise_and_verdict_per_condition() {
    let vm = vm_with_abc(
        [100.0, 101.0, 102.0],
        [60.0, 61.0, 62.0],
        [100.0, 101.0, 100.0],
    );
    let a = row(&vm, Condition::A);
    assert_eq!(a.runs, 3);
    assert_eq!(a.low1_text, "101.0");
    assert_eq!(a.avg_text, "151.5");
    assert_eq!(a.low01_text, "80.8");
    assert_eq!(a.p99_text, "10.00 ms");
    // (102 - 100) / 101 = 2.0%
    assert_eq!(a.noise_text, "2.0%");
    assert_eq!(a.verdict, None, "A is the baseline");
    assert_eq!(a.rule, None);

    let b = row(&vm, Condition::B);
    assert_eq!(b.verdict, Some(Verdict::Worse));
    assert_eq!(b.verdict_text.as_deref(), Some("Worse"));
    assert_eq!(b.rule, Some(RuleStatus::Fail));
    assert_eq!(b.vs_a_text.as_deref(), Some("-39.6%"));

    let c = row(&vm, Condition::C);
    assert_eq!(c.verdict, Some(Verdict::NoEffect));
    assert_eq!(c.verdict_text.as_deref(), Some("No effect"));
    assert_eq!(c.rule, Some(RuleStatus::Pass));
    assert_eq!(vm.comparison().phase3, Phase3::Pass);
}

#[test]
fn a_three_condition_run_with_c_within_5_percent_of_a_passes_phase_3() {
    let vm = vm_with_abc([100.0; 3], [70.0; 3], [96.0; 3]);
    assert_eq!(vm.comparison().phase3, Phase3::Pass);
    assert!(
        vm.comparison().summary.contains("Pass"),
        "{}",
        vm.comparison().summary
    );
}

#[test]
fn a_c_further_than_5_percent_below_a_fails() {
    let vm = vm_with_abc([100.0; 3], [70.0; 3], [90.0; 3]);
    assert_eq!(vm.comparison().phase3, Phase3::Fail);
    assert!(vm.comparison().summary.contains("Fail"));
}

#[test]
fn when_b_is_already_within_5_percent_confinement_is_unnecessary() {
    let vm = vm_with_abc([100.0; 3], [97.0; 3], [80.0; 3]);
    assert_eq!(vm.comparison().phase3, Phase3::ConfinementUnnecessary);
    assert!(vm.comparison().summary.contains("unnecessary"));
}

#[test]
fn inconclusive_is_shown_as_inconclusive_never_as_pass() {
    // A has only two runs: the core says it cannot judge.
    let mut all = runs("A", Game::Fortnite, [100.0; 3]);
    all.truncate(2);
    all.extend(runs("C", Game::Fortnite, [100.0; 3]));
    let mut vm = BenchVm::new();
    vm.set_results(listing(all));
    vm.auto_assign();
    let c = row(&vm, Condition::C);
    assert_eq!(c.verdict, Some(Verdict::Inconclusive));
    assert_eq!(c.verdict_text.as_deref(), Some("Inconclusive"));
    assert_eq!(c.rule, Some(RuleStatus::Inconclusive));
    assert!(!c.rule.unwrap().is_pass());
    assert_eq!(c.rule.unwrap().text(), "Inconclusive");
    assert_eq!(vm.comparison().phase3, Phase3::Inconclusive);
    assert!(vm.comparison().summary.contains("Inconclusive"));
    assert!(!vm.comparison().summary.contains("Pass"));
}

#[test]
fn a_noisy_baseline_is_inconclusive_even_if_the_numbers_match() {
    // Spread of A's 1% lows is far above 10 %.
    let vm = vm_with_abc([60.0, 100.0, 140.0], [100.0; 3], [100.0; 3]);
    assert!(row(&vm, Condition::A).noise_text.starts_with("80."));
    assert_eq!(row(&vm, Condition::C).rule, Some(RuleStatus::Inconclusive));
    assert_eq!(row(&vm, Condition::B).rule, Some(RuleStatus::Inconclusive));
    assert_eq!(vm.comparison().phase3, Phase3::Inconclusive);
}

#[test]
fn too_few_runs_in_c_is_inconclusive() {
    let mut all = runs("A", Game::Fortnite, [100.0; 3]);
    let mut c = runs("C", Game::Fortnite, [100.0; 3]);
    c.truncate(1);
    all.extend(c);
    let mut vm = BenchVm::new();
    vm.set_results(listing(all));
    vm.auto_assign();
    assert_eq!(row(&vm, Condition::C).rule, Some(RuleStatus::Inconclusive));
    assert_eq!(row(&vm, Condition::C).noise_text, "n/a");
}

#[test]
fn without_a_the_table_says_what_is_missing() {
    let mut all = runs("B", Game::Fortnite, [100.0; 3]);
    all.extend(runs("C", Game::Fortnite, [100.0; 3]));
    let mut vm = BenchVm::new();
    vm.set_results(listing(all));
    vm.auto_assign();
    assert!(matches!(vm.comparison().phase3, Phase3::Incomplete(_)));
    assert!(vm.comparison().summary.contains("A"));
    assert!(row(&vm, Condition::C).vs_a_text.is_none());
    // Without C (but with a good A and a bad B) it is also incomplete.
    let mut all = runs("A", Game::Fortnite, [100.0; 3]);
    all.extend(runs("B", Game::Fortnite, [70.0; 3]));
    vm.set_results(listing(all));
    vm.auto_assign();
    assert!(matches!(vm.comparison().phase3, Phase3::Incomplete(_)));
}

#[test]
fn the_latency_note_is_permanent_and_honest() {
    assert!(LATENCY_NOTE.contains("PresentMon latency figures are a proxy"));
    assert!(LATENCY_NOTE.contains("not click-to-photon latency"));
    let vm = BenchVm::new();
    assert_eq!(vm.latency_note(), LATENCY_NOTE);
    let mut vm = vm;
    vm.set_results(Err("boom".into()));
    assert_eq!(vm.latency_note(), LATENCY_NOTE);
}

// ------------------------------------------------------------ list and assignment

#[test]
fn auto_assign_reads_the_run_sheet_labels_and_skips_warm_ups_and_agent_runs() {
    let mut all = vec![
        capture("A-warm", Game::Fortnite, "20261112-030000", 100.0),
        capture("A-r1", Game::Fortnite, "20261112-030100", 100.0),
        capture("b-r1", Game::Fortnite, "20261112-030200", 100.0),
        capture("C-r1", Game::Fortnite, "20261112-030300", 100.0),
        capture("C-agent-r1", Game::Fortnite, "20261112-030400", 100.0),
        capture("something-else", Game::Fortnite, "20261112-030500", 100.0),
        capture("A-r1", Game::Valorant, "20261112-030600", 100.0),
    ];
    all[6].file = "A-r1-valorant.json".to_string();
    let mut vm = BenchVm::new();
    vm.set_results(listing(all));
    vm.auto_assign();
    let cond = |file: &str| vm.condition_of(file);
    assert_eq!(cond("A-warm-20261112-030000.json"), None);
    assert_eq!(cond("A-r1-20261112-030100.json"), Some(Condition::A));
    assert_eq!(cond("b-r1-20261112-030200.json"), Some(Condition::B));
    assert_eq!(cond("C-r1-20261112-030300.json"), Some(Condition::C));
    assert_eq!(cond("C-agent-r1-20261112-030400.json"), None);
    assert_eq!(cond("something-else-20261112-030500.json"), None);
}

#[test]
fn the_table_is_per_game() {
    let mut all = runs("A", Game::Fortnite, [100.0; 3]);
    let mut v = runs("A", Game::Valorant, [200.0; 3]);
    for (i, r) in v.iter_mut().enumerate() {
        r.file = format!("A-r{}-valorant.json", i + 1);
    }
    all.extend(v);
    let mut vm = BenchVm::new();
    vm.set_results(listing(all));
    vm.auto_assign();
    assert_eq!(vm.selected_game(), Game::Fortnite);
    assert_eq!(row(&vm, Condition::A).low1_text, "100.0");
    vm.select_game(Game::Valorant);
    assert_eq!(row(&vm, Condition::A).low1_text, "200.0");
    assert_eq!(vm.results().len(), 3);
}

#[test]
fn manual_assignment_moves_a_result_between_conditions() {
    let mut vm = BenchVm::new();
    vm.set_results(listing(runs("x", Game::Fortnite, [100.0; 3])));
    let files: Vec<String> = vm.results().iter().map(|r| r.file.clone()).collect();
    for f in &files {
        vm.assign(f, Some(Condition::A));
    }
    assert_eq!(row(&vm, Condition::A).runs, 3);
    vm.assign(&files[0], Some(Condition::C));
    assert_eq!(row(&vm, Condition::A).runs, 2);
    assert_eq!(row(&vm, Condition::C).runs, 1);
    vm.assign(&files[0], None);
    assert_eq!(vm.condition_of(&files[0]), None);
    // Unknown files are ignored.
    vm.assign("nope.json", Some(Condition::B));
    assert_eq!(vm.condition_of("nope.json"), None);
}

#[test]
fn results_are_listed_newest_first() {
    let mut vm = BenchVm::new();
    vm.set_results(listing(vec![
        capture("one", Game::Fortnite, "20261110-100000", 100.0),
        capture("three", Game::Fortnite, "20261112-100000", 100.0),
        capture("two", Game::Fortnite, "20261111-100000", 100.0),
    ]));
    let rows = vm.results();
    let labels: Vec<&str> = rows.iter().map(|r| r.label.as_str()).collect();
    assert_eq!(labels, ["three", "two", "one"]);
}

#[test]
fn new_results_keep_existing_assignments_for_files_that_remain() {
    let mut vm = BenchVm::new();
    let list = runs("A", Game::Fortnite, [100.0; 3]);
    vm.set_results(listing(list.clone()));
    vm.auto_assign();
    vm.set_results(listing(list));
    assert_eq!(row(&vm, Condition::A).runs, 3);
}

// ------------------------------------------------------------ states

#[test]
fn loading_empty_error_and_skipped_states() {
    let mut vm = BenchVm::new();
    assert_eq!(vm.load_state(), &LoadState::Loading);
    vm.set_results(listing(vec![]));
    assert_eq!(vm.load_state(), &LoadState::Ready);
    assert!(vm.is_empty());
    assert!(vm.empty_note().contains("No results yet"));
    assert!(vm.empty_note().contains("p0und bench capture"));

    vm.set_results(Err("cannot read the results folder".into()));
    assert!(matches!(vm.load_state(), LoadState::Failed(m) if m.contains("results folder")));

    vm.set_results(Ok(Listing {
        items: runs("A", Game::Fortnite, [100.0; 3]),
        skipped: 2,
    }));
    assert!(!vm.is_empty());
    assert!(vm.skipped_note().unwrap().contains('2'));
}

// ------------------------------------------------------------ results files

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> TempDir {
        static N: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "p0und-ui-bench-{}-{}-{tag}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Writes a plausible PresentMon CSV.
struct CsvCapturer;

impl p0und_cli::Capturer for CsvCapturer {
    fn capture(
        &self,
        _process: &str,
        _seconds: u32,
        out_csv: &Path,
    ) -> Result<(), p0und_win::presentmon::PresentMonError> {
        let mut text = String::from("Application,MsBetweenPresents\n");
        for i in 0..400 {
            text.push_str(&format!("game.exe,{}\n", 6.0 + f64::from(i % 5) * 0.5));
        }
        std::fs::write(out_csv, text).unwrap();
        Ok(())
    }
}

#[test]
fn the_folder_reader_reads_what_bench_capture_writes() {
    let dir = TempDir::new("capture");
    let summary = p0und_cli::capture_run(
        &CsvCapturer,
        dir.path(),
        Game::Valorant,
        90,
        "C-r1",
        "20261112-031500",
    )
    .unwrap();
    // Files that are not captures sit in the same folder.
    std::fs::write(
        dir.path().join("verdicts.json"),
        "{\"version\":1,\"verdicts\":[]}",
    )
    .unwrap();
    std::fs::write(dir.path().join("garbage.json"), "not json").unwrap();
    std::fs::write(dir.path().join("net-20261112-031500Z.json"), "{}").unwrap();

    let listing = FolderResults::new(dir.path()).captures().unwrap();
    assert_eq!(listing.items.len(), 1);
    assert_eq!(listing.skipped, 1, "garbage.json is counted, not fatal");
    let r = &listing.items[0];
    assert_eq!(r.label, "C-r1");
    assert_eq!(r.game, Game::Valorant);
    assert_eq!(r.stamp, "20261112-031500");
    assert_eq!(r.seconds, 90);
    assert_eq!(r.stats, summary.stats);
    assert_eq!(r.file, "C-r1-20261112-031500.json");
}

#[test]
fn a_missing_results_folder_is_an_empty_list_not_an_error() {
    let dir = TempDir::new("missing");
    let r = FolderResults::new(&dir.path().join("nothing-here"));
    assert_eq!(r.captures().unwrap().items.len(), 0);
    assert_eq!(r.net_reports().unwrap().items.len(), 0);
}

#[test]
fn capture_json_that_is_wrong_is_refused() {
    assert!(parse_capture("x-20261112-000000.json", "[]").is_err());
    assert!(parse_capture("x-20261112-000000.json", "{\"label\":\"x\"}").is_err());
    let bad_game = r#"{"label":"x","game":"chess","seconds":90,"stats":{"avg_fps":1.0,"low1_fps":1.0,"low01_fps":1.0,"p99_ms":1.0,"frames":5}}"#;
    assert!(parse_capture("x-20261112-000000.json", bad_game).is_err());
    // NaN cannot be in JSON; infinity-like strings are not numbers.
    let text = r#"{"label":"x","game":"fortnite","seconds":90,"stats":{"avg_fps":"inf","low1_fps":1.0,"low01_fps":1.0,"p99_ms":1.0,"frames":5}}"#;
    assert!(parse_capture("x-20261112-000000.json", text).is_err());
}

// ------------------------------------------------------------ network history

struct ScriptedPinger {
    /// host -> rtts
    script: Mutex<Vec<(String, Vec<Option<f64>>)>>,
    fail_hosts: Vec<String>,
}

impl Pinger for ScriptedPinger {
    fn ping(&self, host: &str, count: u32, _interval_ms: u32) -> io::Result<Vec<Option<f64>>> {
        if self.fail_hosts.iter().any(|h| h == host) {
            return Err(io::Error::other("no route"));
        }
        let found = self
            .script
            .lock()
            .unwrap()
            .iter()
            .find(|(h, _)| h == host)
            .map(|(_, v)| v.clone());
        Ok(found.unwrap_or_else(|| {
            let mut v = vec![Some(12.0); count as usize];
            if let Some(slot) = v.get_mut(1) {
                *slot = None;
            }
            v
        }))
    }
}

fn pinger() -> ScriptedPinger {
    ScriptedPinger {
        script: Mutex::new(Vec::new()),
        fail_hosts: Vec::new(),
    }
}

fn never_bloat(
    _p: &dyn Pinger,
    _endpoint: &str,
    _target: &str,
    _secs: u32,
) -> io::Result<BufferbloatResult> {
    panic!("the bufferbloat test must not run");
}

fn ping(median: f64, p99: f64, jitter: f64, sent: u32, lost: u32) -> PingSummary {
    PingSummary {
        sent,
        lost,
        median_ms: median,
        p99_ms: p99,
        jitter_ms: jitter,
    }
}

fn bloat(idle_p99: f64, loaded_p99: f64) -> BufferbloatResult {
    BufferbloatResult {
        idle: ping(10.0, idle_p99, 1.0, 50, 0),
        loaded: ping(20.0, loaded_p99, 5.0, 150, 3),
        upload_bytes: 100_000_000,
        seconds: 30,
    }
}

fn report(unix: i64, gateway: Option<&str>, bloat: Option<BufferbloatResult>) -> NetReport {
    NetReport {
        file: format!("net-{unix}.json"),
        utc: "20261112-031500Z".to_string(),
        unix,
        gateway: gateway.map(String::from),
        targets: vec![
            NetTarget {
                target: gateway.unwrap_or("192.0.2.1").to_string(),
                outcome: Ok(ping(1.2, 3.4, 0.5, 50, 0)),
            },
            NetTarget {
                target: "1.1.1.1".to_string(),
                outcome: Ok(ping(11.0, 20.0, 2.0, 50, 1)),
            },
            NetTarget {
                target: "8.8.8.8".to_string(),
                outcome: Err("no route".to_string()),
            },
        ],
        bloat,
        bloat_error: None,
    }
}

fn net_listing(items: Vec<NetReport>) -> Result<Listing<NetReport>, String> {
    Ok(Listing { items, skipped: 0 })
}

#[test]
fn history_rows_show_median_p99_jitter_and_loss() {
    let mut vm = NetVm::new();
    vm.set_history(net_listing(vec![report(100, Some("192.0.2.1"), None)]));
    let h = &vm.history()[0];
    let by = |name: &str| h.targets.iter().find(|t| t.label == name).unwrap();
    let cloud = by("1.1.1.1");
    assert_eq!(cloud.median_text, "11.0 ms");
    assert_eq!(cloud.p99_text, "20.0 ms");
    assert_eq!(cloud.jitter_text, "2.0 ms");
    assert_eq!(cloud.loss_text, "1 of 50 lost (2.0%)");
    let dead = by("8.8.8.8");
    assert!(dead.error.as_deref().unwrap().contains("no route"));
    assert_eq!(h.when, "2026-11-12 03:15:00 UTC");
}

#[test]
fn the_router_address_is_never_shown() {
    let mut vm = NetVm::new();
    vm.set_history(net_listing(vec![report(100, Some("192.0.2.1"), None)]));
    let h = &vm.history()[0];
    assert!(h.targets.iter().any(|t| t.label == "Your router"));
    let text = format!("{h:?}");
    assert!(!text.contains("192.0.2.1"), "{text}");
}

#[test]
fn all_lost_shows_n_a_not_zero() {
    let mut r = report(100, None, None);
    r.targets[0].outcome = Ok(ping(0.0, 0.0, 0.0, 50, 50));
    let mut vm = NetVm::new();
    vm.set_history(net_listing(vec![r]));
    let t = &vm.history()[0].targets[0];
    assert_eq!(t.median_text, "n/a");
    assert_eq!(t.p99_text, "n/a");
    assert_eq!(t.loss_text, "50 of 50 lost (100.0%)");
}

#[test]
fn history_is_newest_first_and_the_latest_bloat_comes_from_the_newest_report_that_has_one() {
    let mut vm = NetVm::new();
    vm.set_history(net_listing(vec![
        report(100, None, Some(bloat(10.0, 20.0))),
        report(300, None, None),
        report(200, None, Some(bloat(12.0, 80.0))),
    ]));
    let whens: Vec<&str> = vm.history().iter().map(|h| h.file.as_str()).collect();
    assert_eq!(whens, ["net-300.json", "net-200.json", "net-100.json"]);
    let b = vm.latest_bloat().unwrap();
    assert_eq!(b.idle_p99_text, "12.0 ms");
    assert_eq!(b.loaded_p99_text, "80.0 ms");
    assert_eq!(b.extra_text, "+68.0 ms");
}

#[test]
fn bufferbloat_guidance_is_the_core_router_guidance() {
    let b = bloat(10.0, 90.0);
    let mut vm = NetVm::new();
    vm.set_history(net_listing(vec![report(1, None, Some(b.clone()))]));
    let shown = vm.latest_bloat().unwrap();
    assert_eq!(shown.guidance, router_guidance(&b));
    assert!(!shown.guidance.is_empty());
    assert!(shown.grade.contains("significant"));

    // Small difference: no guidance, and the grade says so.
    let b = bloat(10.0, 12.0);
    vm.set_history(net_listing(vec![report(1, None, Some(b))]));
    let shown = vm.latest_bloat().unwrap();
    assert!(shown.guidance.is_empty());
    assert!(shown.grade.contains("no bufferbloat"));
}

#[test]
fn a_negative_difference_is_shown_with_its_sign() {
    let mut vm = NetVm::new();
    vm.set_history(net_listing(vec![report(1, None, Some(bloat(20.0, 15.0)))]));
    assert_eq!(vm.latest_bloat().unwrap().extra_text, "-5.0 ms");
}

#[test]
fn a_failed_bufferbloat_run_is_shown() {
    let mut r = report(1, None, None);
    r.bloat_error = Some("the endpoint did not answer".into());
    let mut vm = NetVm::new();
    vm.set_history(net_listing(vec![r]));
    assert!(vm.history()[0]
        .bloat_error
        .as_deref()
        .unwrap()
        .contains("did not answer"));
    assert!(vm.latest_bloat().is_none());
}

#[test]
fn network_history_loading_empty_and_error_states() {
    let mut vm = NetVm::new();
    assert_eq!(vm.load_state(), &LoadState::Loading);
    vm.set_history(net_listing(vec![]));
    assert_eq!(vm.load_state(), &LoadState::Ready);
    assert!(vm.history().is_empty());
    assert!(vm.empty_note().contains("No network checks yet"));
    vm.set_history(Err("cannot read the results folder".into()));
    assert!(matches!(vm.load_state(), LoadState::Failed(_)));
}

#[test]
fn net_reports_written_by_bench_net_are_read_back_intact() {
    // The real writer (`p0und bench net`), a scripted pinger, a temp folder.
    let cfg = TempDir::new("net-cfg");
    let results = TempDir::new("net-results");
    let p = pinger();
    let job = {
        let mut vm = NetVm::new();
        vm.start_probe().unwrap()
    };
    run_bench_net(
        &p,
        &never_bloat,
        cfg.path(),
        results.path(),
        &job,
        1_700_000_000,
        &|| Some("192.0.2.1".to_string()),
    )
    .unwrap();

    let listing = FolderResults::new(results.path()).net_reports().unwrap();
    assert_eq!(listing.items.len(), 1);
    let r = &listing.items[0];
    assert_eq!(r.gateway.as_deref(), Some("192.0.2.1"));
    assert!(r.targets.len() >= 3);
    assert!(r.bloat.is_none());
    let first = r.targets[0].outcome.as_ref().unwrap();
    assert_eq!(first.sent, 50);
    assert_eq!(first.lost, 1);
    assert_eq!(
        *first,
        summarize(&{
            let mut v = vec![Some(12.0); 50];
            v[1] = None;
            v
        })
    );
    // The page reads the same file.
    assert!(parse_net_report(
        &r.file,
        &std::fs::read_to_string(results.path().join(&r.file)).unwrap()
    )
    .is_ok());
}

// ------------------------------------------------------------ consent

struct CountingProbe {
    runs: AtomicUsize,
    bloat_runs: AtomicUsize,
}

impl CountingProbe {
    fn new() -> CountingProbe {
        CountingProbe {
            runs: AtomicUsize::new(0),
            bloat_runs: AtomicUsize::new(0),
        }
    }
}

impl NetProbe for CountingProbe {
    fn run(&self, job: &ProbeJob) -> Result<(), String> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        if job.bufferbloat() {
            self.bloat_runs.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    }
}

fn vm_ready() -> NetVm {
    let mut vm = NetVm::new();
    vm.set_history(net_listing(vec![]));
    vm.set_settings(Some(p0und_ui::pages::network::NetSettings {
        endpoint: "https://speed.example.net/__up".to_string(),
        load_seconds: 30,
        target: "1.1.1.1".to_string(),
    }));
    vm
}

#[test]
fn a_bufferbloat_test_does_not_start_without_consent() {
    let mut vm = vm_ready();
    let probe = CountingProbe::new();
    vm.request_bufferbloat().unwrap();
    assert_eq!(vm.state(), &NetState::AwaitingConsent);
    // Nothing has been handed to the probe: there is no job to run.
    assert_eq!(probe.runs.load(Ordering::SeqCst), 0);
    // Asking again, or starting a plain probe, does not skip the question.
    assert!(vm.start_probe().is_err() || vm.state() == &NetState::AwaitingConsent);
    assert_eq!(probe.runs.load(Ordering::SeqCst), 0);
}

#[test]
fn the_consent_text_says_what_is_sent_where_and_for_how_long() {
    let mut vm = vm_ready();
    assert!(vm.consent_text().is_none());
    vm.request_bufferbloat().unwrap();
    let t = vm.consent_text().unwrap();
    assert!(t.contains("https://speed.example.net/__up"), "{t}");
    assert!(t.contains("30 seconds"), "{t}");
    assert!(t.contains("zero-filled"), "{t}");
    assert!(t.to_lowercase().contains("nothing else"), "{t}");
}

#[test]
fn the_consent_text_never_shows_credentials_in_the_endpoint() {
    let mut vm = NetVm::new();
    vm.set_history(net_listing(vec![]));
    vm.set_settings(Some(p0und_ui::pages::network::NetSettings {
        endpoint: p0und_core::netcfg::redact_url("https://user:secret@speed.example.net/up"),
        load_seconds: 30,
        target: "1.1.1.1".to_string(),
    }));
    vm.request_bufferbloat().unwrap();
    let t = vm.consent_text().unwrap();
    assert!(!t.contains("secret"), "{t}");
    assert!(!t.contains("user:"), "{t}");
}

#[test]
fn declining_runs_nothing_and_goes_back_to_idle() {
    let mut vm = vm_ready();
    let probe = CountingProbe::new();
    vm.request_bufferbloat().unwrap();
    vm.decline_consent();
    assert_eq!(vm.state(), &NetState::Idle);
    assert!(vm.consent_text().is_none());
    assert!(vm.give_consent().is_none(), "consent was withdrawn");
    assert_eq!(probe.runs.load(Ordering::SeqCst), 0);
}

#[test]
fn giving_consent_returns_the_one_job_and_it_runs_once() {
    let mut vm = vm_ready();
    let probe = CountingProbe::new();
    vm.request_bufferbloat().unwrap();
    let job = vm.give_consent().expect("a job after consent");
    assert!(job.bufferbloat());
    assert_eq!(vm.state(), &NetState::Running { bufferbloat: true });
    run_probe(&probe, &job).unwrap();
    assert_eq!(probe.bloat_runs.load(Ordering::SeqCst), 1);
    // The consent is spent: no second job without asking again.
    assert!(vm.give_consent().is_none());
    vm.finish_probe(Ok(()));
    assert_eq!(vm.state(), &NetState::Idle);
    assert!(vm.notice().is_some());
    assert!(vm.give_consent().is_none());
}

#[test]
fn giving_consent_without_being_asked_gives_nothing() {
    let mut vm = vm_ready();
    assert!(vm.give_consent().is_none());
    assert_eq!(vm.state(), &NetState::Idle);
}

#[test]
fn a_plain_probe_needs_no_consent_and_never_runs_the_upload() {
    let mut vm = vm_ready();
    let job = vm.start_probe().unwrap();
    assert!(!job.bufferbloat());
    assert_eq!(vm.state(), &NetState::Running { bufferbloat: false });
    // The lowest layer never reaches the bufferbloat runner for it.
    let cfg = TempDir::new("plain-cfg");
    let results = TempDir::new("plain-results");
    run_bench_net(
        &pinger(),
        &never_bloat,
        cfg.path(),
        results.path(),
        &job,
        1_700_000_000,
        &|| None,
    )
    .unwrap();
    assert!(
        results.path().read_dir().unwrap().next().is_some(),
        "a report was written"
    );
}

#[test]
fn with_consent_the_lowest_layer_runs_the_upload_exactly_once() {
    let mut vm = vm_ready();
    vm.request_bufferbloat().unwrap();
    let job = vm.give_consent().unwrap();
    let calls = AtomicUsize::new(0);
    let seen_endpoint = Mutex::new(String::new());
    let runner = |_p: &dyn Pinger, endpoint: &str, target: &str, secs: u32| {
        calls.fetch_add(1, Ordering::SeqCst);
        *seen_endpoint.lock().unwrap() = format!("{endpoint}|{target}|{secs}");
        Ok(bloat(10.0, 60.0))
    };
    let cfg = TempDir::new("bloat-cfg");
    write_net_toml(cfg.path(), "https://speed.example.net/__up", "1.1.1.1");
    let results = TempDir::new("bloat-results");
    run_bench_net(
        &pinger(),
        &runner,
        cfg.path(),
        results.path(),
        &job,
        1_700_000_000,
        &|| Some("192.0.2.1".to_string()),
    )
    .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(seen_endpoint.lock().unwrap().starts_with("https://"));
    let listing = FolderResults::new(results.path()).net_reports().unwrap();
    let r = &listing.items[0];
    assert_eq!(r.bloat.as_ref().unwrap().loaded.p99_ms, 60.0);
}

#[test]
fn a_probe_that_fails_everywhere_is_an_error_with_the_reason() {
    let mut vm = vm_ready();
    let job = vm.start_probe().unwrap();
    let mut p = pinger();
    p.fail_hosts = vec!["1.1.1.1".into(), "8.8.8.8".into()];
    let cfg = TempDir::new("fail-cfg");
    let results = TempDir::new("fail-results");
    let e = run_bench_net(
        &p,
        &never_bloat,
        cfg.path(),
        results.path(),
        &job,
        1,
        &|| None,
    )
    .unwrap_err();
    assert!(e.contains("no target could be pinged"), "{e}");
    vm.finish_probe(Err(e));
    assert!(matches!(vm.state(), NetState::Failed(m) if m.contains("no target")));
}

#[test]
fn only_one_probe_at_a_time_and_settings_are_needed_for_bufferbloat() {
    let mut vm = vm_ready();
    vm.start_probe().unwrap();
    assert!(vm.start_probe().is_err());
    assert!(vm.request_bufferbloat().is_err());
    vm.finish_probe(Ok(()));

    let mut vm = NetVm::new();
    vm.set_history(net_listing(vec![]));
    let e = vm.request_bufferbloat().unwrap_err();
    assert!(e.to_lowercase().contains("settings"), "{e}");
    assert_eq!(vm.state(), &NetState::Idle);
    // A plain probe does not need the settings.
    assert!(vm.start_probe().is_ok());
}

#[test]
fn the_results_dir_name_is_the_one_the_cli_uses() {
    assert_eq!(REPORT_DIR_NAME, "results");
}

// ------------------------------------------------------------ fix round 1: the Phase 3 rule

/// Three runs per condition; every run of a condition has the same p99.
fn vm_abc_p99(a: ([f64; 3], f64), b: ([f64; 3], f64), c: ([f64; 3], f64)) -> BenchVm {
    let mut all = Vec::new();
    for (label, (lows, p99)) in [("A", a), ("B", b), ("C", c)] {
        for mut r in runs(label, Game::Fortnite, lows) {
            r.stats.p99_ms = p99;
            all.push(r);
        }
    }
    let mut vm = BenchVm::new();
    vm.set_results(listing(all));
    vm.auto_assign();
    vm
}

#[test]
fn being_faster_than_a_is_a_pass_not_a_fail() {
    for (c, text) in [(105.05, "+5.1%"), (110.0, "+10.0%"), (200.0, "+100.0%")] {
        let vm = vm_with_abc([100.0; 3], [50.0; 3], [c; 3]);
        let r = row(&vm, Condition::C);
        assert_eq!(r.vs_a_text.as_deref(), Some(text));
        assert_eq!(r.rule, Some(RuleStatus::Pass), "C = {c}");
        assert_eq!(vm.comparison().phase3, Phase3::Pass, "C = {c}");
    }
}

#[test]
fn the_boundary_is_not_more_than_5_point_0_below_a() {
    for (c, pass) in [
        (95.05, true),  // -4.95 shows -5.0%
        (95.0, true),   // -5.0
        (94.96, false), // raw -5.04 fails even though one decimal reads -5.0
        (94.95, false), // -5.05 shows -5.1%
        (94.0, false),
    ] {
        let vm = vm_with_abc([100.0; 3], [50.0; 3], [c; 3]);
        let want = if pass {
            RuleStatus::Pass
        } else {
            RuleStatus::Fail
        };
        assert_eq!(row(&vm, Condition::C).rule, Some(want), "C = {c}");
    }
}

#[test]
fn p99_worse_than_the_noise_fails_even_when_the_1_percent_low_passes() {
    // A: p99 10 ms and no noise. C: 1% low fine (99), p99 10.5 ms: +5.0%.
    let vm = vm_abc_p99(([100.0; 3], 10.0), ([60.0; 3], 10.0), ([99.0; 3], 10.5));
    let c = row(&vm, Condition::C);
    assert_eq!(c.low1_ok, Some(true));
    assert_eq!(c.p99_ok, Some(false));
    assert_eq!(c.rule, Some(RuleStatus::Fail));
    assert!(c.p99_note.as_deref().unwrap().contains("worse"));
    assert_eq!(vm.comparison().phase3, Phase3::Fail);
    let s = &vm.comparison().summary;
    assert!(s.contains("Fail"), "{s}");
    assert!(s.contains("p99"), "{s}");
    assert!(
        !s.contains("1% low is"),
        "only the failing criterion is named: {s}"
    );
}

#[test]
fn the_summary_names_the_1_percent_low_when_that_is_what_failed() {
    let vm = vm_abc_p99(([100.0; 3], 10.0), ([60.0; 3], 10.0), ([90.0; 3], 10.0));
    let s = &vm.comparison().summary;
    assert!(s.contains("Fail"), "{s}");
    assert!(s.contains("1% low"), "{s}");
    assert!(s.contains("-10.0%"), "{s}");
    assert!(!s.contains("p99"), "{s}");
}

#[test]
fn the_summary_names_both_criteria_when_both_fail() {
    let vm = vm_abc_p99(([100.0; 3], 10.0), ([60.0; 3], 10.0), ([90.0; 3], 12.0));
    let s = &vm.comparison().summary;
    assert!(s.contains("1% low") && s.contains("p99"), "{s}");
}

#[test]
fn p99_within_the_noise_of_a_is_fine() {
    // A's 1% lows spread 8% (96..104 of mean 100): a p99 up to +8% passes.
    let vm = vm_abc_p99(
        ([96.0, 100.0, 104.0], 10.0),
        ([60.0; 3], 10.0),
        ([100.0; 3], 10.7),
    );
    let c = row(&vm, Condition::C);
    assert_eq!(c.p99_ok, Some(true));
    assert!(c.p99_note.as_deref().unwrap().contains("within"));
    assert_eq!(c.rule, Some(RuleStatus::Pass));
    let vm = vm_abc_p99(
        ([96.0, 100.0, 104.0], 10.0),
        ([60.0; 3], 10.0),
        ([100.0; 3], 10.9),
    );
    assert_eq!(row(&vm, Condition::C).p99_ok, Some(false));
}

#[test]
fn confinement_unnecessary_still_shows_cs_own_result() {
    // B passes the same test as C would.
    let vm = vm_abc_p99(([100.0; 3], 10.0), ([97.0; 3], 10.0), ([80.0; 3], 10.0));
    assert_eq!(vm.comparison().phase3, Phase3::ConfinementUnnecessary);
    assert_eq!(vm.comparison().c_status, Some(RuleStatus::Fail));
    let s = &vm.comparison().summary;
    assert!(s.contains("unnecessary"), "{s}");
    assert!(s.contains("C: Fail"), "{s}");

    let vm = vm_abc_p99(([100.0; 3], 10.0), ([97.0; 3], 10.0), ([99.0; 3], 10.0));
    assert_eq!(vm.comparison().phase3, Phase3::ConfinementUnnecessary);
    assert!(vm.comparison().summary.contains("C: Pass"));

    // C not assigned at all.
    let mut all = runs("A", Game::Fortnite, [100.0; 3]);
    all.extend(runs("B", Game::Fortnite, [97.0; 3]));
    let mut vm = BenchVm::new();
    vm.set_results(listing(all));
    vm.auto_assign();
    assert_eq!(vm.comparison().phase3, Phase3::ConfinementUnnecessary);
    assert_eq!(vm.comparison().c_status, None);
    assert!(vm.comparison().summary.contains("C: no runs"));
}

#[test]
fn b_failing_on_p99_alone_is_not_confinement_unnecessary() {
    let vm = vm_abc_p99(([100.0; 3], 10.0), ([100.0; 3], 20.0), ([100.0; 3], 10.0));
    assert_eq!(row(&vm, Condition::B).rule, Some(RuleStatus::Fail));
    assert_eq!(vm.comparison().phase3, Phase3::Pass);
}

#[test]
fn a_with_a_zero_1_percent_low_is_inconclusive_without_dividing_by_zero() {
    let vm = vm_with_abc([0.0; 3], [100.0; 3], [100.0; 3]);
    let c = row(&vm, Condition::C);
    assert_eq!(c.vs_a_text, None);
    assert_eq!(c.rule, Some(RuleStatus::Inconclusive));
    assert_eq!(vm.comparison().phase3, Phase3::Inconclusive);
    assert!(!vm.comparison().summary.contains("NaN"));
    assert!(!vm.comparison().summary.contains("inf"));
}

#[test]
fn non_finite_numbers_are_inconclusive_and_never_printed_as_pass() {
    for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        // In A's 1% low.
        let vm = vm_with_abc([bad, 100.0, 100.0], [100.0; 3], [100.0; 3]);
        assert_eq!(
            row(&vm, Condition::C).rule,
            Some(RuleStatus::Inconclusive),
            "A has {bad}"
        );
        assert_eq!(vm.comparison().phase3, Phase3::Inconclusive);
        // In C's 1% low.
        let vm = vm_with_abc([100.0; 3], [100.0; 3], [bad, 100.0, 100.0]);
        assert_eq!(
            row(&vm, Condition::C).rule,
            Some(RuleStatus::Inconclusive),
            "C has {bad}"
        );
        // In C's p99 only.
        let vm = vm_abc_p99(([100.0; 3], 10.0), ([60.0; 3], 10.0), ([100.0; 3], bad));
        assert_eq!(
            row(&vm, Condition::C).rule,
            Some(RuleStatus::Inconclusive),
            "C p99 {bad}"
        );
        let s = &vm.comparison().summary;
        assert!(!s.contains("Pass"), "{s}");
    }
}

// ------------------------------------------------------------ fix round 1: the consented endpoint

fn write_net_toml(dir: &Path, endpoint: &str, target: &str) {
    std::fs::write(
        dir.join(p0und_core::netcfg::FILE_NAME),
        format!("bufferbloat_endpoint = \"{endpoint}\"\nbufferbloat_target = \"{target}\"\n"),
    )
    .unwrap();
}

#[test]
fn the_upload_goes_to_the_endpoint_the_user_agreed_to() {
    let mut vm = vm_ready(); // asks about https://speed.example.net/__up -> 1.1.1.1
    vm.request_bufferbloat().unwrap();
    let job = vm.give_consent().unwrap();
    let cfg = TempDir::new("agreed-cfg");
    let results = TempDir::new("agreed-results");
    write_net_toml(cfg.path(), "https://speed.example.net/__up", "1.1.1.1");
    let seen = Mutex::new(String::new());
    let runner = |_p: &dyn Pinger, endpoint: &str, target: &str, _secs: u32| {
        *seen.lock().unwrap() = format!("{endpoint}|{target}");
        Ok(bloat(10.0, 20.0))
    };
    run_bench_net(
        &pinger(),
        &runner,
        cfg.path(),
        results.path(),
        &job,
        1,
        &|| None,
    )
    .unwrap();
    assert_eq!(
        *seen.lock().unwrap(),
        "https://speed.example.net/__up|1.1.1.1"
    );
}

#[test]
fn if_the_endpoint_changed_after_consent_nothing_is_sent() {
    let mut vm = vm_ready();
    vm.request_bufferbloat().unwrap();
    let job = vm.give_consent().unwrap();
    let cfg = TempDir::new("changed-cfg");
    let results = TempDir::new("changed-results");
    write_net_toml(cfg.path(), "https://other.example.org/up", "1.1.1.1");
    let e = run_bench_net(
        &pinger(),
        &never_bloat,
        cfg.path(),
        results.path(),
        &job,
        1,
        &|| None,
    )
    .unwrap_err();
    assert!(e.contains("changed"), "{e}");
    assert!(e.to_lowercase().contains("ask"), "{e}");
    assert!(
        results.path().read_dir().unwrap().next().is_none(),
        "no pings and no report either"
    );
}

#[test]
fn if_the_ping_target_changed_after_consent_nothing_is_sent() {
    let mut vm = vm_ready();
    vm.request_bufferbloat().unwrap();
    let job = vm.give_consent().unwrap();
    let cfg = TempDir::new("target-cfg");
    let results = TempDir::new("target-results");
    write_net_toml(cfg.path(), "https://speed.example.net/__up", "8.8.8.8");
    let e = run_bench_net(
        &pinger(),
        &never_bloat,
        cfg.path(),
        results.path(),
        &job,
        1,
        &|| None,
    )
    .unwrap_err();
    assert!(e.contains("changed"), "{e}");
}

#[test]
fn an_unreadable_config_after_consent_also_stops_the_upload() {
    let mut vm = vm_ready();
    vm.request_bufferbloat().unwrap();
    let job = vm.give_consent().unwrap();
    let cfg = TempDir::new("broken-cfg");
    let results = TempDir::new("broken-results");
    std::fs::write(
        cfg.path().join(p0und_core::netcfg::FILE_NAME),
        "not = [valid",
    )
    .unwrap();
    assert!(run_bench_net(
        &pinger(),
        &never_bloat,
        cfg.path(),
        results.path(),
        &job,
        1,
        &|| None
    )
    .is_err());
}

#[test]
fn a_plain_probe_does_not_care_about_the_upload_settings() {
    let mut vm = vm_ready();
    let job = vm.start_probe().unwrap();
    let cfg = TempDir::new("plain2-cfg");
    let results = TempDir::new("plain2-results");
    write_net_toml(cfg.path(), "https://other.example.org/up", "8.8.8.8");
    run_bench_net(
        &pinger(),
        &never_bloat,
        cfg.path(),
        results.path(),
        &job,
        1,
        &|| None,
    )
    .unwrap();
}

// ------------------------------------------------------------ fix round 2: the raw percentage decides

#[test]
fn the_raw_percentage_decides_and_a_boundary_figure_that_disagrees_shows_more_decimals() {
    // (C's 1% low against an A of 100, shown figure, passes)
    for (c, text, pass) in [
        (95.0, "-5.0%", true),
        (95.05, "-5.0%", true), // raw -4.95: one decimal reads -5.0 and agrees
        (94.96, "-5.04%", false), // raw -5.04: one decimal would read -5.0 but it fails
        (94.951, "-5.05%", false),
        (94.95, "-5.1%", false), // one decimal already shows it is beyond
        (94.0, "-6.0%", false),
    ] {
        let vm = vm_with_abc([100.0; 3], [50.0; 3], [c; 3]);
        let r = row(&vm, Condition::C);
        assert_eq!(r.vs_a_text.as_deref(), Some(text), "C = {c}");
        let want = if pass {
            RuleStatus::Pass
        } else {
            RuleStatus::Fail
        };
        assert_eq!(r.rule, Some(want), "C = {c}");
        assert_eq!(r.low1_ok, Some(pass), "C = {c}");
    }
}

#[test]
fn the_failure_text_uses_the_same_figure_as_the_table() {
    let vm = vm_with_abc([100.0; 3], [50.0; 3], [94.96; 3]);
    assert_eq!(vm.comparison().phase3, Phase3::Fail);
    assert!(
        vm.comparison().summary.contains("-5.04%"),
        "{}",
        vm.comparison().summary
    );
}

// ------------------------------------------------------------ fix round 2: the probe uses what was consented to

#[test]
fn the_probe_gets_the_consented_config_not_a_second_read_of_the_file() {
    // The file says Y; the config handed in says X (what was checked).
    let cfg_dir = TempDir::new("handed-cfg");
    let results = TempDir::new("handed-results");
    write_net_toml(cfg_dir.path(), "https://other.example.org/up", "8.8.8.8");
    let cfg = p0und_core::netcfg::NetworkConfig {
        bufferbloat_endpoint: "https://speed.example.net/__up".to_string(),
        bufferbloat_target: "1.1.1.1".to_string(),
        ..Default::default()
    };
    let seen = Mutex::new(String::new());
    let runner = |_p: &dyn Pinger, endpoint: &str, target: &str, _secs: u32| {
        *seen.lock().unwrap() = format!("{endpoint}|{target}");
        Ok(bloat(10.0, 20.0))
    };
    let p = pinger();
    let args = p0und_cli::NetBenchArgs {
        pinger: &p,
        config_dir: cfg_dir.path(),
        results_dir: results.path(),
        gateway: &|| None,
        seconds: None,
        bufferbloat: true,
        now_unix: 1,
    };
    let mut input = std::io::Cursor::new(&b"yes\n"[..]);
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code =
        p0und_cli::bench_net_with_config(&args, cfg, &runner, &mut input, &mut out, &mut err);
    assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
    assert_eq!(
        *seen.lock().unwrap(),
        "https://speed.example.net/__up|1.1.1.1"
    );
}

#[test]
fn the_cli_path_still_reads_the_file_itself() {
    let cfg_dir = TempDir::new("cli-cfg");
    let results = TempDir::new("cli-results");
    write_net_toml(cfg_dir.path(), "https://file.example.org/up", "8.8.8.8");
    let seen = Mutex::new(String::new());
    let runner = |_p: &dyn Pinger, endpoint: &str, target: &str, _secs: u32| {
        *seen.lock().unwrap() = format!("{endpoint}|{target}");
        Ok(bloat(10.0, 20.0))
    };
    let p = pinger();
    let args = p0und_cli::NetBenchArgs {
        pinger: &p,
        config_dir: cfg_dir.path(),
        results_dir: results.path(),
        gateway: &|| None,
        seconds: None,
        bufferbloat: true,
        now_unix: 1,
    };
    let mut input = std::io::Cursor::new(&b"yes\n"[..]);
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = p0und_cli::bench_net(&args, &runner, &mut input, &mut out, &mut err);
    assert_eq!(code, 0);
    assert_eq!(*seen.lock().unwrap(), "https://file.example.org/up|8.8.8.8");
}
