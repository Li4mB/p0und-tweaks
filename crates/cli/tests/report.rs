//! `p0und report`: parsing, the pure rendering, and the command over a
//! temporary data folder with a `FakeSystem`. Nothing here touches the real
//! data folder or the machine.

use std::path::{Path, PathBuf};

use p0und_cli::report::{
    gather, is_fail, parse_idle, render, render_json, report_command, RUN_SHEETS,
};
use p0und_cli::{parse_args, usage, CliError, Command};
use p0und_core::compare::{RunSet, Verdict};
use p0und_core::game::Game;
use p0und_core::hw::HardwareReport;
use p0und_core::journal::{Journal, NewEntry, Scope};
use p0und_core::snapshot;
use p0und_core::state::{FakeSystem, Hive, StateKey};
use p0und_core::tweak::{Cadence, Evidence, Risk, TweakSpec};
use p0und_core::verdicts::{StoredVerdict, VerdictStore};

const DATE: &str = "2026-11-12";

static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        let p = std::env::temp_dir().join(format!(
            "p0und-report-test-{}-{}-{}",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::SeqCst),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&p).unwrap();
        TempDir(p)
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

fn args(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

fn reg(name: &str) -> StateKey {
    StateKey::Registry {
        hive: Hive::Hkcu,
        path: "Software\\p0und-test".into(),
        name: name.into(),
    }
}

fn spec(id: &'static str, key: &str) -> TweakSpec {
    TweakSpec {
        id,
        title: "t",
        risk: Risk::None,
        evidence: Evidence::Proven,
        cadence: Cadence::Standing,
        sets: vec![(reg(key), "1".into())],
        needs_reboot: false,
        source: "test",
        default_enabled: false,
        requires: vec![],
    }
}

fn hw() -> HardwareReport {
    HardwareReport {
        cpu: "Example 8-core CPU".into(),
        gpu: "Example GPU".into(),
        ram_gb: 32,
        windows_build: 26200,
        ..HardwareReport::default()
    }
}

fn run_report(local: &Path, sys: &FakeSystem, extra: &[&str]) -> (i32, String, String, String) {
    let mut out = Vec::new();
    let mut err = Vec::new();
    let mut a = vec!["report"];
    a.extend_from_slice(extra);
    let Command::Report { out: path, json } = parse_args(&args(&a)).unwrap() else {
        panic!("not a report command");
    };
    let code = report_command(
        local,
        sys,
        || Ok(hw()),
        DATE,
        path.as_deref(),
        json,
        &mut out,
        &mut err,
    );
    let md = std::fs::read_to_string(
        extra
            .iter()
            .position(|a| *a == "--out")
            .map(|i| PathBuf::from(extra[i + 1]))
            .unwrap_or_else(|| local.join("results").join(format!("report-{DATE}.md"))),
    )
    .unwrap_or_default();
    (
        code,
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
        md,
    )
}

fn put_verdict(local: &Path, tweak: &str, game: Game, verdict: Verdict) {
    let mut store = VerdictStore::open(&local.join("results"));
    store
        .put(StoredVerdict {
            tweak_id: tweak.into(),
            game,
            verdict,
            baseline: RunSet::new("baseline"),
            candidate: RunSet::new("candidate"),
            baseline_noise: 0.02,
            decided_at_unix: 1_700_000_000,
            app_version: "0.1.0".into(),
        })
        .unwrap();
}

fn pending_entry(local: &Path, tweak: &str, scope: Scope) {
    let mut j = Journal::open(&local.join("journal")).unwrap();
    j.record_intent(NewEntry {
        tweak_id: tweak.into(),
        scope,
        key: reg("raw_key_text_marker").to_text(),
        original: Some("0".into()),
        applied: "1".into(),
    })
    .unwrap();
}

// ---------------------------------------------------------------- parsing

#[test]
fn report_parses() {
    assert_eq!(
        parse_args(&args(&["report"])).unwrap(),
        Command::Report {
            out: None,
            json: false
        }
    );
    assert_eq!(
        parse_args(&args(&["report", "--json", "--out", "r.md"])).unwrap(),
        Command::Report {
            out: Some(PathBuf::from("r.md")),
            json: true
        }
    );
}

#[test]
fn report_rejects_bad_arguments_with_usage() {
    for bad in [
        &["report", "--out"][..],
        &["report", "--json", "--json"],
        &["report", "--out", "a", "--out", "b"],
        &["report", "x"],
    ] {
        let e = parse_args(&args(bad)).unwrap_err();
        assert!(matches!(e, CliError::Usage(_)), "{bad:?}");
        assert_eq!(e.exit_code(), 2);
    }
    assert!(usage().contains("p0und report"));
}

// ------------------------------------------------------------ the content

#[test]
fn lists_every_tweak_with_a_stored_verdict() {
    let d = TempDir::new();
    put_verdict(d.path(), "alpha_tweak", Game::Fortnite, Verdict::Better);
    put_verdict(d.path(), "alpha_tweak", Game::Valorant, Verdict::NoEffect);
    put_verdict(d.path(), "beta_tweak", Game::Valorant, Verdict::Worse);
    let (code, _, _, md) = run_report(d.path(), &FakeSystem::new(), &[]);
    assert_eq!(code, 0);
    assert!(md.contains("alpha_tweak"), "{md}");
    assert!(md.contains("beta_tweak"), "{md}");
    assert!(md.contains("fortnite: KEPT"), "{md}");
    assert!(
        md.contains("valorant: NOT KEPT: no measurable effect"),
        "{md}"
    );
    assert!(md.contains("valorant: NOT KEPT: worse"), "{md}");
    // Catalogue tweaks without a verdict are listed too, as not measured.
    assert!(md.contains("not measured"), "{md}");
}

#[test]
fn lists_unrun_run_sheets_as_pending_live_verification() {
    let d = TempDir::new();
    let (_, _, _, md) = run_report(d.path(), &FakeSystem::new(), &[]);
    assert!(md.contains("pending live verification"), "{md}");
    for (file, _) in RUN_SHEETS {
        assert!(md.contains(file), "{file} missing from\n{md}");
    }
    // A sheet marked done (one name per line) drops out.
    std::fs::write(
        d.path().join("results").join("run-sheets-done.txt"),
        "network-baseline.md\n",
    )
    .unwrap();
    let (_, _, _, md) = run_report(d.path(), &FakeSystem::new(), &[]);
    let section = md.split("## Pending live verification").nth(1).unwrap();
    let section = section.split("\n## ").next().unwrap();
    assert!(!section.contains("network-baseline.md"), "{section}");
    assert!(section.contains("baseline-ab.md"), "{section}");
}

#[test]
fn every_run_sheet_in_the_repo_is_covered_by_the_list() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/run-sheets");
    let mut found = 0;
    for e in std::fs::read_dir(&dir).unwrap().filter_map(Result::ok) {
        let name = e.file_name().to_string_lossy().to_string();
        if name.ends_with(".md") {
            found += 1;
            assert!(
                RUN_SHEETS.iter().any(|(f, _)| *f == name),
                "{name} is not in RUN_SHEETS"
            );
        }
    }
    assert!(found >= 7);
    for (f, _) in RUN_SHEETS {
        assert!(dir.join(f).exists(), "{f} listed but missing");
    }
}

#[test]
fn a_pending_session_entry_makes_the_headline_fail_in_plain_words() {
    let d = TempDir::new();
    pending_entry(
        d.path(),
        "tcp_no_delay",
        Scope::Session {
            game: Game::Fortnite,
        },
    );
    let (code, stdout, _, md) = run_report(d.path(), &FakeSystem::new(), &[]);
    assert_eq!(code, 1);
    let headline = md.lines().find(|l| l.contains("Result")).unwrap();
    assert!(headline.contains("FAIL"), "{headline}");
    assert!(stdout.contains("FAIL"), "{stdout}");
    assert!(md.contains("tcp_no_delay"), "{md}");
    assert!(md.contains("Fortnite"), "{md}");
    assert!(md.contains("p0und revert --all"), "{md}");
    assert!(
        !md.contains("raw_key_text_marker"),
        "raw journal text leaked"
    );
    assert!(
        !md.contains("\"t\":\"Registry\""),
        "raw journal text leaked"
    );
}

#[test]
fn nothing_pending_is_a_pass_and_a_standing_entry_is_listed_but_not_a_failure() {
    let d = TempDir::new();
    let (code, _, _, md) = run_report(d.path(), &FakeSystem::new(), &[]);
    assert_eq!(code, 0);
    assert!(md
        .lines()
        .any(|l| l.contains("Result") && l.contains("PASS")));

    pending_entry(d.path(), "standing_one", Scope::Standing);
    let (code, _, _, md) = run_report(d.path(), &FakeSystem::new(), &[]);
    assert_eq!(code, 0);
    assert!(md.contains("standing_one"), "{md}");
    assert!(md
        .lines()
        .any(|l| l.contains("Result") && l.contains("PASS")));
}

#[test]
fn a_missing_snapshot_is_reported_not_an_error() {
    let d = TempDir::new();
    let (code, _, err, md) = run_report(d.path(), &FakeSystem::new(), &[]);
    assert_eq!(code, 0);
    assert!(err.is_empty(), "{err}");
    assert!(md.contains("no starting snapshot yet"), "{md}");
}

#[test]
fn compares_the_starting_snapshot_with_the_current_state() {
    let d = TempDir::new();
    let before = FakeSystem::new()
        .with(reg("same"), "5")
        .with(reg("moved"), "5");
    let snap = snapshot::capture(
        &before,
        &[spec("t_same", "same"), spec("t_moved", "moved")],
        &hw(),
        "2026-11-01",
    );
    assert!(snapshot::store_once(d.path(), &snap).unwrap());
    let now = FakeSystem::new()
        .with(reg("same"), "5")
        .with(reg("moved"), "9");
    let (code, _, _, md) = run_report(d.path(), &now, &[]);
    assert_eq!(code, 0);
    assert!(md.contains("2026-11-01"), "{md}");
    let same = md.lines().find(|l| l.contains("t_same")).unwrap();
    assert!(same.contains("unchanged"), "{same}");
    let moved = md.lines().find(|l| l.contains("t_moved")).unwrap();
    assert!(moved.contains("changed"), "{moved}");
    assert!(moved.contains('5') && moved.contains('9'), "{moved}");
    assert!(!moved.contains("unchanged"), "{moved}");
}

#[test]
fn idle_numbers_come_from_the_newest_csv_or_say_not_measured() {
    let d = TempDir::new();
    let (_, _, _, md) = run_report(d.path(), &FakeSystem::new(), &[]);
    assert!(md.contains("Idle footprint: not measured"), "{md}");

    let res = d.path().join("results");
    std::fs::create_dir_all(&res).unwrap();
    let csv = |mb: u64, cpu_end: &str| {
        format!(
            "timestamp,private_bytes,working_set,cpu_seconds_total\n\
             2026-11-12T10:00:00.0000000+11:00,{},9000000,1.000\n\
             2026-11-12T10:30:00.0000000+11:00,{},9000000,{cpu_end}\n",
            mb * 1_048_576,
            mb * 1_048_576
        )
    };
    std::fs::write(res.join("idle-20261110-100000.csv"), csv(50, "99.000")).unwrap();
    std::fs::write(res.join("idle-20261112-100000.csv"), csv(6, "1.100")).unwrap();
    let (_, _, _, md) = run_report(d.path(), &FakeSystem::new(), &[]);
    assert!(md.contains("idle-20261112-100000.csv"), "{md}");
    assert!(md.contains("6.00 MB"), "{md}");
    // 0.1 s over half an hour = 0.2 s per hour.
    assert!(md.contains("0.20 s per hour"), "{md}");
}

#[test]
fn parse_idle_handles_junk() {
    assert!(parse_idle("").is_none());
    assert!(parse_idle("timestamp,private_bytes\nnonsense").is_none());
}

fn capture_json(label: &str, low1: f64) -> String {
    format!(
        "{{\"label\":\"{label}\",\"game\":\"fortnite\",\"seconds\":90,\
         \"stats\":{{\"avg_fps\":200.0,\"low1_fps\":{low1},\"low01_fps\":80.0,\
         \"p99_ms\":9.0,\"frames\":18000}}}}"
    )
}

#[test]
fn the_abc_table_comes_from_stored_capture_results() {
    let d = TempDir::new();
    let (_, _, _, md) = run_report(d.path(), &FakeSystem::new(), &[]);
    assert!(md.contains("no A/B/C bench results"), "{md}");

    let res = d.path().join("results");
    std::fs::create_dir_all(&res).unwrap();
    for (i, (label, low)) in [
        ("A-r1", 100.0),
        ("A-r2", 101.0),
        ("A-r3", 99.0),
        ("B-r1", 70.0),
        ("B-r2", 71.0),
        ("B-r3", 69.0),
        ("C-r1", 98.0),
        ("C-r2", 99.0),
        ("C-r3", 97.0),
        ("A-warm", 1.0),
        ("B-agent-r1", 1.0),
    ]
    .iter()
    .enumerate()
    {
        std::fs::write(
            res.join(format!("{label}-20261112-0301{i:02}.json")),
            capture_json(label, *low),
        )
        .unwrap();
    }
    let (_, _, _, md) = run_report(d.path(), &FakeSystem::new(), &[]);
    assert!(!md.contains("no A/B/C bench results"), "{md}");
    assert!(md.contains("fortnite"), "{md}");
    // The warm-up run is not counted; B is 30% below A, C is 2% below.
    let b = md.lines().find(|l| l.starts_with("| B ")).unwrap();
    assert!(b.contains("-30.0%"), "{b}");
    assert!(b.contains("FAIL (1% low"), "{b}");
    let c = md.lines().find(|l| l.starts_with("| C ")).unwrap();
    assert!(c.contains("-2.0%"), "{c}");
    assert!(c.contains("PASS"), "{c}");
    assert!(md.contains("B-agent"), "{md}");
}

// ------------------------------------------------------- output and files

#[test]
fn output_is_deterministic_and_sorted_for_fixed_inputs() {
    let d = TempDir::new();
    put_verdict(d.path(), "zeta", Game::Fortnite, Verdict::Better);
    put_verdict(d.path(), "alpha", Game::Valorant, Verdict::Worse);
    pending_entry(d.path(), "standing_b", Scope::Standing);
    pending_entry(d.path(), "standing_a", Scope::Standing);
    let sys = FakeSystem::new();
    let i1 = gather(d.path(), &sys, Some(hw()), DATE);
    let i2 = gather(d.path(), &sys, Some(hw()), DATE);
    assert_eq!(render(&i1), render(&i2));
    assert_eq!(render_json(&i1), render_json(&i2));
    let md = render(&i1);
    assert!(md.find("| alpha ").unwrap() < md.find("| zeta ").unwrap());
    assert!(md.find("standing_a").unwrap() < md.find("standing_b").unwrap());
    assert!(!is_fail(&i1));
}

#[test]
fn writes_the_default_file_and_the_out_path_and_json() {
    let d = TempDir::new();
    let (code, stdout, _, md) = run_report(d.path(), &FakeSystem::new(), &[]);
    assert_eq!(code, 0);
    assert!(md.starts_with("# p0und report"), "{md}");
    assert!(stdout.contains(&format!("report-{DATE}.md")), "{stdout}");
    assert!(md.contains("PresentMon latency is a proxy"), "{md}");
    assert!(md.contains("Reflex"), "{md}");
    assert!(md.contains("Folklore"), "{md}");
    assert!(md.contains("Example 8-core CPU"), "{md}");

    let custom = d.path().join("elsewhere").join("r.md");
    let (code, _, _, md2) = run_report(
        d.path(),
        &FakeSystem::new(),
        &["--out", custom.to_str().unwrap()],
    );
    assert_eq!(code, 0);
    assert_eq!(md2, md);

    let (code, stdout, _, _) = run_report(d.path(), &FakeSystem::new(), &["--json"]);
    assert_eq!(code, 0);
    let v: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(v["result"], "PASS");
    assert!(v["pending_live_verification"].is_array());
}
