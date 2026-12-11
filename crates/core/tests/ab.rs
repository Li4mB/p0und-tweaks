//! A/B orchestration and the verdict store, against scripted runners,
//! `FakeSystem` and recording switches.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};

use p0und_core::bench::{run_ab, AbOptions, BenchError, EngineSwitch, Runner, TweakSwitch};
use p0und_core::compare::{noise_bound, RunSet, Verdict};
use p0und_core::engine::Engine;
use p0und_core::game::Game;
use p0und_core::journal::Journal;
use p0und_core::state::{FakeSystem, Hive, StateKey};
use p0und_core::stats::FrameStats;
use p0und_core::tweak::{Cadence, Evidence, Risk, TweakSpec};
use p0und_core::verdicts::{default_enabled_from_store, is_kept, StoredVerdict, VerdictStore};

const NOW: i64 = 1_800_000_000;

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        static N: AtomicU32 = AtomicU32::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let p = std::env::temp_dir().join(format!(
            "p0und-ab-it-{}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst),
            nanos
        ));
        std::fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }
    fn path(&self) -> &Path {
        &self.0
    }
    fn sub(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn stats(low1: f64) -> FrameStats {
    FrameStats {
        avg_fps: low1 * 1.5,
        low1_fps: low1,
        low01_fps: low1 * 0.9,
        p99_ms: 1000.0 / low1,
        frames: 1000,
    }
}

fn reg(name: &str) -> StateKey {
    StateKey::Registry {
        hive: Hive::Hkcu,
        path: "Software\\p0und-test".to_string(),
        name: name.to_string(),
    }
}

fn spec(id: &'static str, evidence: Evidence, default_enabled: bool) -> TweakSpec {
    TweakSpec {
        id,
        title: "test tweak",
        risk: Risk::None,
        evidence,
        cadence: Cadence::PerSession,
        sets: vec![
            (reg("a"), "new-a".to_string()),
            (reg("b"), "new-b".to_string()),
        ],
        needs_reboot: false,
        source: "test",
        default_enabled,
        requires: vec![],
    }
}

/// Shared, ordered log of everything that happened.
type Log = Rc<RefCell<Vec<String>>>;

fn new_log() -> Log {
    Rc::new(RefCell::new(Vec::new()))
}

fn events(log: &Log) -> Vec<String> {
    log.borrow().clone()
}

fn count(log: &Log, what: &str) -> usize {
    log.borrow().iter().filter(|e| *e == what).count()
}

/// Runner whose answer is computed from the label.
struct FnRunner<F: FnMut(&str) -> Result<FrameStats, BenchError>> {
    log: Option<Log>,
    f: F,
}

impl<F: FnMut(&str) -> Result<FrameStats, BenchError>> Runner for FnRunner<F> {
    fn run_once(&mut self, label: &str) -> Result<FrameStats, BenchError> {
        if let Some(log) = &self.log {
            log.borrow_mut().push(format!("run:{label}"));
        }
        (self.f)(label)
    }
}

fn runner<F: FnMut(&str) -> Result<FrameStats, BenchError>>(log: &Log, f: F) -> FnRunner<F> {
    FnRunner {
        log: Some(log.clone()),
        f,
    }
}

/// Baseline lows 100/101/102, candidate lows from `cand`, warm-ups from
/// `warm_base` / `warm_cand` (the first run of each set).
fn scripted(
    base: [f64; 3],
    cand: [f64; 3],
    warm_base: f64,
    warm_cand: f64,
) -> impl FnMut(&str) -> Result<FrameStats, BenchError> {
    move |label: &str| {
        let (set, n) = label.rsplit_once('-').unwrap();
        let n: usize = n.parse().unwrap();
        let (warm, vals) = if set.ends_with("baseline") {
            (warm_base, base)
        } else {
            (warm_cand, cand)
        };
        Ok(stats(if n == 1 { warm } else { vals[n - 2] }))
    }
}

fn plain(base: [f64; 3], cand: [f64; 3]) -> impl FnMut(&str) -> Result<FrameStats, BenchError> {
    scripted(base, cand, 50.0, 50.0)
}

/// Switch that records into the shared log and can be told to fail or panic.
struct RecSwitch {
    log: Log,
    fail_apply: Option<String>,
    fail_revert: Option<String>,
    panic_apply: bool,
    panic_revert: bool,
}

impl RecSwitch {
    fn new(log: &Log) -> RecSwitch {
        RecSwitch {
            log: log.clone(),
            fail_apply: None,
            fail_revert: None,
            panic_apply: false,
            panic_revert: false,
        }
    }
}

impl TweakSwitch for RecSwitch {
    fn apply(&mut self) -> Result<(), String> {
        self.log.borrow_mut().push("apply".to_string());
        if self.panic_apply {
            panic!("apply exploded");
        }
        self.fail_apply.clone().map_or(Ok(()), Err)
    }
    fn revert(&mut self) -> Result<(), String> {
        self.log.borrow_mut().push("revert".to_string());
        if self.panic_revert {
            panic!("revert exploded");
        }
        self.fail_revert.clone().map_or(Ok(()), Err)
    }
}

fn labels(phase: &str, n: usize) -> Vec<String> {
    (1..=n).map(|i| format!("run:t1-{phase}-{i}")).collect()
}

fn ab(
    switch: &mut RecSwitch,
    runner: &mut impl Runner,
    store: &mut VerdictStore,
) -> Result<StoredVerdict, BenchError> {
    run_ab(
        switch,
        "t1",
        Game::Fortnite,
        runner,
        AbOptions::default(),
        store,
        NOW,
    )
}

// ------------------------------------------------------------ run_ab flow

#[test]
fn improving_candidate_is_better_and_enables_by_default() {
    let d = TempDir::new();
    let log = new_log();
    let mut store = VerdictStore::open(d.path());
    let mut sw = RecSwitch::new(&log);
    let mut r = runner(&log, plain([100.0, 101.0, 102.0], [110.0, 111.0, 112.0]));
    let v = ab(&mut sw, &mut r, &mut store).unwrap();

    assert_eq!(v.verdict, Verdict::Better);
    assert_eq!(v.tweak_id, "t1");
    assert_eq!(v.game, Game::Fortnite);
    assert_eq!(v.decided_at_unix, NOW);
    assert_eq!(v.app_version, env!("CARGO_PKG_VERSION"));
    assert_eq!(v.baseline.runs.len(), 3);
    assert_eq!(v.candidate.runs.len(), 3);
    assert_eq!(v.baseline_noise, noise_bound(&v.baseline));
    assert_eq!(store.get("t1", Game::Fortnite), Some(&v));

    // Even a folklore spec with default_enabled = false is on once measured.
    let folklore = spec("t1", Evidence::Folklore, false);
    assert!(default_enabled_from_store(
        &folklore,
        Game::Fortnite,
        &store
    ));
    assert!(!default_enabled_from_store(
        &folklore,
        Game::Valorant,
        &store
    ));
}

#[test]
fn order_of_events_is_baseline_apply_candidate_revert() {
    let d = TempDir::new();
    let log = new_log();
    let mut store = VerdictStore::open(d.path());
    let mut sw = RecSwitch::new(&log);
    let mut r = runner(&log, plain([100.0, 101.0, 102.0], [110.0, 111.0, 112.0]));
    ab(&mut sw, &mut r, &mut store).unwrap();

    // Default options: 1 warm-up + 3 kept per set, labels count from 1
    // including the warm-up.
    let mut want = labels("baseline", 4);
    want.push("apply".to_string());
    want.extend(labels("candidate", 4));
    want.push("revert".to_string());
    assert_eq!(events(&log), want);
}

#[test]
fn warmup_runs_are_discarded_and_do_not_affect_the_verdict() {
    let d = TempDir::new();
    let log = new_log();
    let mut store = VerdictStore::open(d.path());
    let mut sw = RecSwitch::new(&log);
    // The baseline warm-up is a wild outlier that would make the baseline
    // noisy; the candidate warm-up is absurdly high. Neither may count.
    let mut r = runner(
        &log,
        scripted([100.0, 101.0, 102.0], [100.0, 101.0, 102.0], 1.0, 9999.0),
    );
    let v = ab(&mut sw, &mut r, &mut store).unwrap();
    assert_eq!(v.verdict, Verdict::NoEffect);
    let lows = |s: &RunSet| s.runs.iter().map(|r| r.low1_fps).collect::<Vec<_>>();
    assert_eq!(lows(&v.baseline), [100.0, 101.0, 102.0]);
    assert_eq!(lows(&v.candidate), [100.0, 101.0, 102.0]);
}

#[test]
fn custom_options_set_run_and_warmup_counts() {
    let d = TempDir::new();
    let log = new_log();
    let mut store = VerdictStore::open(d.path());
    let mut sw = RecSwitch::new(&log);
    let mut r = runner(&log, |_: &str| Ok(stats(100.0)));
    let opts = AbOptions {
        runs: 4,
        warmup_runs: 0,
    };
    let v = run_ab(&mut sw, "t1", Game::Valorant, &mut r, opts, &mut store, NOW).unwrap();
    assert_eq!(v.baseline.runs.len(), 4);
    assert_eq!(v.candidate.runs.len(), 4);
    assert_eq!(
        events(&log)
            .iter()
            .filter(|e| e.starts_with("run:"))
            .count(),
        8
    );
    assert_eq!(events(&log)[0], "run:t1-baseline-1");
}

#[test]
fn invalid_options_fail_before_anything_happens() {
    let d = TempDir::new();
    let log = new_log();
    let mut store = VerdictStore::open(d.path());
    let mut sw = RecSwitch::new(&log);
    let mut r = runner(&log, |_: &str| Ok(stats(100.0)));
    let opts = AbOptions {
        runs: 2,
        warmup_runs: 1,
    };
    let e = run_ab(&mut sw, "t1", Game::Fortnite, &mut r, opts, &mut store, NOW).unwrap_err();
    assert!(matches!(e, BenchError::Options(_)), "{e:?}");
    assert!(events(&log).is_empty());
    assert!(AbOptions::default().validate().is_ok());
    assert_eq!(
        AbOptions::default(),
        AbOptions {
            runs: 3,
            warmup_runs: 1
        }
    );
    assert!(AbOptions {
        runs: 3,
        warmup_runs: 0
    }
    .validate()
    .is_ok());
    assert!(AbOptions {
        runs: 0,
        warmup_runs: 0
    }
    .validate()
    .is_err());
}

#[test]
fn worse_candidate_is_stored_and_not_kept() {
    let d = TempDir::new();
    let log = new_log();
    let mut store = VerdictStore::open(d.path());
    let mut sw = RecSwitch::new(&log);
    let mut r = runner(&log, plain([100.0, 101.0, 102.0], [80.0, 81.0, 82.0]));
    let v = ab(&mut sw, &mut r, &mut store).unwrap();
    assert_eq!(v.verdict, Verdict::Worse);
    assert!(!is_kept(&v.verdict));
    let s = spec("t1", Evidence::Proven, true);
    assert!(!default_enabled_from_store(&s, Game::Fortnite, &store));
}

#[test]
fn no_effect_persists_across_reopen() {
    let d = TempDir::new();
    let log = new_log();
    let stored = {
        let mut store = VerdictStore::open(d.path());
        let mut sw = RecSwitch::new(&log);
        let mut r = runner(&log, plain([100.0, 101.0, 102.0], [101.0, 102.0, 103.0]));
        ab(&mut sw, &mut r, &mut store).unwrap()
    };
    assert_eq!(stored.verdict, Verdict::NoEffect);
    let reopened = VerdictStore::open(d.path());
    assert!(reopened.load_error().is_none());
    assert_eq!(reopened.get("t1", Game::Fortnite), Some(&stored));
    let s = spec("t1", Evidence::Proven, true);
    assert!(!default_enabled_from_store(&s, Game::Fortnite, &reopened));
}

#[test]
fn noisy_baseline_is_inconclusive_and_stored() {
    let d = TempDir::new();
    let log = new_log();
    let mut store = VerdictStore::open(d.path());
    let mut sw = RecSwitch::new(&log);
    let mut r = runner(&log, plain([90.0, 100.0, 110.0], [150.0, 151.0, 152.0]));
    let v = ab(&mut sw, &mut r, &mut store).unwrap();
    assert_eq!(v.verdict, Verdict::Inconclusive);
    assert!(v.baseline_noise > 0.10);
    assert_eq!(store.get("t1", Game::Fortnite), Some(&v));
    assert!(!default_enabled_from_store(
        &spec("t1", Evidence::Proven, true),
        Game::Fortnite,
        &store
    ));
}

/// `stats(100.0)` with field `which` (0 avg, 1 low1, 2 low01, 3 p99) set to `bad`.
fn stats_with_bad(which: usize, bad: f64) -> FrameStats {
    let mut s = stats(100.0);
    match which {
        0 => s.avg_fps = bad,
        1 => s.low1_fps = bad,
        2 => s.low01_fps = bad,
        _ => s.p99_ms = bad,
    }
    s
}

/// A store holding one good verdict, so "nothing changed" is checkable.
fn seeded_store(d: &TempDir) -> (VerdictStore, Vec<u8>) {
    let mut store = VerdictStore::open(d.path());
    store
        .put(sv("old", Game::Valorant, Verdict::Better))
        .unwrap();
    let bytes = std::fs::read(d.sub("verdicts.json")).unwrap();
    (store, bytes)
}

fn assert_store_intact(d: &TempDir, store: &VerdictStore, bytes: &[u8]) {
    assert_eq!(std::fs::read(d.sub("verdicts.json")).unwrap(), bytes);
    assert_eq!(store.all().len(), 1);
    assert!(store.get("old", Game::Valorant).is_some());
    let reopened = VerdictStore::open(d.path());
    assert!(reopened.load_error().is_none());
    assert_eq!(reopened.all().len(), 1);
}

#[test]
fn non_finite_stats_in_the_baseline_phase_fail_before_apply_and_store_nothing() {
    for which in 0..4 {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let d = TempDir::new();
            let (mut store, bytes) = seeded_store(&d);
            let log = new_log();
            let mut sw = RecSwitch::new(&log);
            let mut r = runner(&log, move |label: &str| {
                Ok(if label == "t1-baseline-3" {
                    stats_with_bad(which, bad)
                } else {
                    stats(100.0)
                })
            });
            let e = ab(&mut sw, &mut r, &mut store).unwrap_err();
            assert_eq!(
                e,
                BenchError::Runner("non-finite statistics from the capture".to_string()),
                "field {which} {bad}"
            );
            assert_eq!(count(&log, "apply"), 0);
            assert_eq!(count(&log, "revert"), 0);
            assert_store_intact(&d, &store, &bytes);
        }
    }
}

#[test]
fn non_finite_stats_in_the_candidate_phase_revert_once_and_store_nothing() {
    for which in 0..4 {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let d = TempDir::new();
            let (mut store, bytes) = seeded_store(&d);
            let log = new_log();
            let mut sw = RecSwitch::new(&log);
            let mut r = runner(&log, move |label: &str| {
                Ok(if label == "t1-candidate-3" {
                    stats_with_bad(which, bad)
                } else {
                    stats(100.0)
                })
            });
            let e = ab(&mut sw, &mut r, &mut store).unwrap_err();
            assert_eq!(
                e,
                BenchError::Runner("non-finite statistics from the capture".to_string()),
                "field {which} {bad}"
            );
            assert_eq!(count(&log, "apply"), 1);
            assert_eq!(count(&log, "revert"), 1);
            assert_eq!(events(&log).last().unwrap(), "revert");
            assert_store_intact(&d, &store, &bytes);
        }
    }
}

#[test]
fn non_finite_warmup_stats_are_rejected_too() {
    let d = TempDir::new();
    let log = new_log();
    let mut store = VerdictStore::open(d.path());
    let mut sw = RecSwitch::new(&log);
    let mut r = runner(&log, |label: &str| {
        Ok(if label == "t1-baseline-1" {
            stats_with_bad(1, f64::NAN)
        } else {
            stats(100.0)
        })
    });
    let e = ab(&mut sw, &mut r, &mut store).unwrap_err();
    assert!(matches!(e, BenchError::Runner(_)), "{e:?}");
    assert_eq!(count(&log, "apply"), 0);
}

// ------------------------------------------------------- always-revert paths

#[test]
fn baseline_error_never_applies_or_reverts() {
    let d = TempDir::new();
    let log = new_log();
    let mut store = VerdictStore::open(d.path());
    let mut sw = RecSwitch::new(&log);
    let mut r = runner(&log, |label: &str| {
        if label == "t1-baseline-3" {
            Err(BenchError::Runner("capture failed".to_string()))
        } else {
            Ok(stats(100.0))
        }
    });
    let e = ab(&mut sw, &mut r, &mut store).unwrap_err();
    assert_eq!(e, BenchError::Runner("capture failed".to_string()));
    assert_eq!(count(&log, "apply"), 0);
    assert_eq!(count(&log, "revert"), 0);
    assert!(store.all().is_empty());
}

#[test]
fn baseline_panic_is_an_error_and_never_applies_or_reverts() {
    let d = TempDir::new();
    let log = new_log();
    let mut store = VerdictStore::open(d.path());
    let mut sw = RecSwitch::new(&log);
    let mut r = runner(&log, |_: &str| -> Result<FrameStats, BenchError> {
        panic!("runner exploded")
    });
    let e = ab(&mut sw, &mut r, &mut store).unwrap_err();
    assert!(e.to_string().contains("runner exploded"), "{e}");
    assert_eq!(count(&log, "apply"), 0);
    assert_eq!(count(&log, "revert"), 0);
}

#[test]
fn candidate_error_reverts_once_and_stores_nothing() {
    let d = TempDir::new();
    let log = new_log();
    let mut store = VerdictStore::open(d.path());
    let mut sw = RecSwitch::new(&log);
    let mut r = runner(&log, |label: &str| {
        if label == "t1-candidate-2" {
            Err(BenchError::Runner("game closed".to_string()))
        } else {
            Ok(stats(100.0))
        }
    });
    let e = ab(&mut sw, &mut r, &mut store).unwrap_err();
    assert_eq!(e, BenchError::Runner("game closed".to_string()));
    assert_eq!(count(&log, "apply"), 1);
    assert_eq!(count(&log, "revert"), 1);
    assert_eq!(events(&log).last().unwrap(), "revert");
    assert!(store.all().is_empty());
    assert!(!store.path().exists());
}

#[test]
fn candidate_panic_reverts_once_and_is_an_error() {
    let d = TempDir::new();
    let log = new_log();
    let mut store = VerdictStore::open(d.path());
    let mut sw = RecSwitch::new(&log);
    let mut r = runner(&log, |label: &str| {
        if label == "t1-candidate-3" {
            panic!("runner exploded");
        }
        Ok(stats(100.0))
    });
    let e = ab(&mut sw, &mut r, &mut store).unwrap_err();
    assert!(matches!(e, BenchError::Runner(_)), "{e:?}");
    assert!(e.to_string().contains("runner exploded"), "{e}");
    assert_eq!(count(&log, "apply"), 1);
    assert_eq!(count(&log, "revert"), 1);
    assert!(store.all().is_empty());
}

#[test]
fn apply_failure_reverts_once_and_runs_no_candidates() {
    let d = TempDir::new();
    let log = new_log();
    let mut store = VerdictStore::open(d.path());
    let mut sw = RecSwitch::new(&log);
    sw.fail_apply = Some("the agent said no".to_string());
    let mut r = runner(&log, plain([100.0, 101.0, 102.0], [110.0, 111.0, 112.0]));
    let e = ab(&mut sw, &mut r, &mut store).unwrap_err();
    let BenchError::Switch(text) = &e else {
        panic!("{e:?}")
    };
    assert!(text.contains("could not apply"), "{text}");
    assert!(text.contains("the agent said no"), "{text}");
    let ev = events(&log);
    assert_eq!(count(&log, "apply"), 1);
    assert_eq!(count(&log, "revert"), 1);
    assert!(!ev.iter().any(|e| e.contains("candidate")), "{ev:?}");
    assert_eq!(ev.last().unwrap(), "revert");
    assert!(store.all().is_empty());
}

#[test]
fn apply_panic_still_reverts_once() {
    let d = TempDir::new();
    let log = new_log();
    let mut store = VerdictStore::open(d.path());
    let mut sw = RecSwitch::new(&log);
    sw.panic_apply = true;
    let mut r = runner(&log, plain([100.0, 101.0, 102.0], [110.0, 111.0, 112.0]));
    let e = ab(&mut sw, &mut r, &mut store).unwrap_err();
    assert!(e.to_string().contains("apply exploded"), "{e}");
    assert_eq!(count(&log, "apply"), 1);
    assert_eq!(count(&log, "revert"), 1);
    assert!(store.all().is_empty());
}

#[test]
fn revert_panic_is_a_switch_error_telling_the_user_to_revert_all() {
    let d = TempDir::new();
    let log = new_log();
    let mut store = VerdictStore::open(d.path());
    let mut sw = RecSwitch::new(&log);
    sw.panic_revert = true;
    let mut r = runner(&log, plain([100.0, 101.0, 102.0], [110.0, 111.0, 112.0]));
    let e = ab(&mut sw, &mut r, &mut store).unwrap_err();
    let BenchError::Switch(text) = &e else {
        panic!("{e:?}")
    };
    assert!(text.contains("p0und revert --all"), "{text}");
    assert!(text.contains("revert exploded"), "{text}");
    assert_eq!(count(&log, "apply"), 1);
    assert_eq!(count(&log, "revert"), 1);
    assert!(store.all().is_empty());
    assert!(!store.path().exists());
}

#[test]
fn revert_failure_stores_nothing_and_tells_the_user_to_revert_all() {
    let d = TempDir::new();
    let log = new_log();
    let mut store = VerdictStore::open(d.path());
    let mut sw = RecSwitch::new(&log);
    sw.fail_revert = Some("pipe closed".to_string());
    let mut r = runner(&log, plain([100.0, 101.0, 102.0], [110.0, 111.0, 112.0]));
    let e = ab(&mut sw, &mut r, &mut store).unwrap_err();
    let BenchError::Switch(text) = &e else {
        panic!("{e:?}")
    };
    assert!(text.contains("p0und revert --all"), "{text}");
    assert!(text.contains("pipe closed"), "{text}");
    assert_eq!(count(&log, "revert"), 1);
    assert!(store.all().is_empty());
    assert!(!store.path().exists());
}

#[test]
fn candidate_error_plus_revert_failure_reports_both() {
    let d = TempDir::new();
    let log = new_log();
    let mut store = VerdictStore::open(d.path());
    let mut sw = RecSwitch::new(&log);
    sw.fail_revert = Some("pipe closed".to_string());
    let mut r = runner(&log, |label: &str| {
        if label.contains("candidate") {
            Err(BenchError::Runner("game closed".to_string()))
        } else {
            Ok(stats(100.0))
        }
    });
    let e = ab(&mut sw, &mut r, &mut store).unwrap_err();
    let text = e.to_string();
    assert!(matches!(e, BenchError::Switch(_)));
    assert!(text.contains("game closed"), "{text}");
    assert!(text.contains("pipe closed"), "{text}");
    assert!(text.contains("p0und revert --all"), "{text}");
    assert_eq!(count(&log, "revert"), 1);
}

#[test]
fn store_failure_after_the_runs_is_a_store_error_with_one_revert() {
    let d = TempDir::new();
    let log = new_log();
    // The results directory path is a regular file, so `put` cannot create it.
    let blocked = d.sub("results");
    let mut store = VerdictStore::open(&blocked);
    std::fs::write(&blocked, b"not a directory").unwrap();
    let mut sw = RecSwitch::new(&log);
    let mut r = runner(&log, plain([100.0, 101.0, 102.0], [110.0, 111.0, 112.0]));
    let e = ab(&mut sw, &mut r, &mut store).unwrap_err();
    assert!(matches!(e, BenchError::Store(_)), "{e:?}");
    assert_eq!(count(&log, "apply"), 1);
    assert_eq!(count(&log, "revert"), 1);
    assert!(store.all().is_empty());
}

#[test]
fn unreadable_store_fails_before_any_capture_or_apply() {
    let d = TempDir::new();
    std::fs::write(d.sub("verdicts.json"), b"{ not json").unwrap();
    let log = new_log();
    let mut store = VerdictStore::open(d.path());
    let mut sw = RecSwitch::new(&log);
    let mut r = runner(&log, plain([100.0, 101.0, 102.0], [110.0, 111.0, 112.0]));
    let e = ab(&mut sw, &mut r, &mut store).unwrap_err();
    assert!(matches!(e, BenchError::Store(_)), "{e:?}");
    assert!(
        events(&log).is_empty(),
        "nothing may run: {:?}",
        events(&log)
    );
    assert_eq!(
        std::fs::read(d.sub("verdicts.json")).unwrap(),
        b"{ not json"
    );
}

// ------------------------------------------------------------ EngineSwitch

struct World {
    sys: FakeSystem,
    journal: Journal,
    _dir: TempDir,
}

fn world() -> World {
    let dir = TempDir::new();
    let journal = Journal::open(&dir.sub("journal")).unwrap();
    let sys = FakeSystem::new().with(reg("a"), "old-a");
    World {
        sys,
        journal,
        _dir: dir,
    }
}

#[test]
fn engine_switch_improving_run_restores_system_and_journal() {
    let d = TempDir::new();
    let mut w = world();
    let s = spec("t1", Evidence::Plausible, false);
    let log = new_log();
    let mut store = VerdictStore::open(d.path());
    let mut r = runner(&log, plain([100.0, 101.0, 102.0], [110.0, 111.0, 112.0]));
    {
        let mut engine = Engine::new(&mut w.sys, &mut w.journal);
        let mut sw = EngineSwitch::new(&mut engine, &s, Game::Fortnite);
        let v = run_ab(
            &mut sw,
            "t1",
            Game::Fortnite,
            &mut r,
            AbOptions::default(),
            &mut store,
            NOW,
        )
        .unwrap();
        assert_eq!(v.verdict, Verdict::Better);
    }
    assert_eq!(w.sys.get(&reg("a")).map(String::as_str), Some("old-a"));
    assert_eq!(
        w.sys.get(&reg("b")),
        None,
        "key that did not exist is removed"
    );
    assert!(w.journal.pending().is_empty());
    assert!(default_enabled_from_store(&s, Game::Fortnite, &store));
}

#[test]
fn engine_switch_candidate_error_still_restores_the_system() {
    let d = TempDir::new();
    let mut w = world();
    let s = spec("t1", Evidence::Plausible, false);
    let log = new_log();
    let mut store = VerdictStore::open(d.path());
    let mut r = runner(&log, |label: &str| {
        if label == "t1-candidate-2" {
            Err(BenchError::Runner("game crashed".to_string()))
        } else {
            Ok(stats(100.0))
        }
    });
    {
        let mut engine = Engine::new(&mut w.sys, &mut w.journal);
        let mut sw = EngineSwitch::new(&mut engine, &s, Game::Fortnite);
        let e = run_ab(
            &mut sw,
            "t1",
            Game::Fortnite,
            &mut r,
            AbOptions::default(),
            &mut store,
            NOW,
        )
        .unwrap_err();
        assert_eq!(e, BenchError::Runner("game crashed".to_string()));
    }
    assert_eq!(w.sys.get(&reg("a")).map(String::as_str), Some("old-a"));
    assert_eq!(w.sys.get(&reg("b")), None);
    assert!(w.journal.pending().is_empty(), "no pending journal entries");
    assert!(store.all().is_empty());
    assert!(!store.path().exists());
}

#[test]
fn engine_switch_partial_apply_failure_is_fully_reverted() {
    let d = TempDir::new();
    let mut w = world();
    // The first write (a) succeeds, the second (b) fails.
    w.sys.fail_write_after(1);
    let s = spec("t1", Evidence::Plausible, false);
    let log = new_log();
    let mut store = VerdictStore::open(d.path());
    let mut r = runner(&log, plain([100.0, 101.0, 102.0], [110.0, 111.0, 112.0]));
    {
        let mut engine = Engine::new(&mut w.sys, &mut w.journal);
        let mut sw = EngineSwitch::new(&mut engine, &s, Game::Fortnite);
        let e = run_ab(
            &mut sw,
            "t1",
            Game::Fortnite,
            &mut r,
            AbOptions::default(),
            &mut store,
            NOW,
        )
        .unwrap_err();
        assert!(matches!(e, BenchError::Switch(_)), "{e:?}");
        assert!(!events(&log).iter().any(|e| e.contains("candidate")));
    }
    assert_eq!(w.sys.get(&reg("a")).map(String::as_str), Some("old-a"));
    assert_eq!(w.sys.get(&reg("b")), None);
    assert!(w.journal.pending().is_empty());
    assert!(store.all().is_empty());
}

#[test]
fn engine_switch_failed_revert_keeps_entries_pending_and_can_be_retried() {
    let mut w = world();
    // Two applying writes succeed, then the next write (restoring `a`) fails.
    w.sys.fail_write_after(2);
    let s = spec("t1", Evidence::Plausible, false);
    let mut engine = Engine::new(&mut w.sys, &mut w.journal);
    let mut sw = EngineSwitch::new(&mut engine, &s, Game::Fortnite);
    sw.apply().unwrap();
    let err = sw.revert().unwrap_err();
    assert!(err.contains("injected write failure"), "{err}");
    // The retry reverts what is left, and a further revert is a no-op.
    sw.revert().unwrap();
    sw.revert().unwrap();
    drop(sw);
    assert!(w.journal.pending().is_empty());
    assert_eq!(w.sys.get(&reg("a")).map(String::as_str), Some("old-a"));
    assert_eq!(w.sys.get(&reg("b")), None);
}

// ------------------------------------------------------------ verdict store

fn sv(tweak: &str, game: Game, verdict: Verdict) -> StoredVerdict {
    let mut base = RunSet::new(format!("{tweak}-baseline"));
    let mut cand = RunSet::new(format!("{tweak}-candidate"));
    for l in [100.0, 101.0, 102.0] {
        base.push(stats(l));
        cand.push(stats(l + 10.0));
    }
    StoredVerdict {
        tweak_id: tweak.to_string(),
        game,
        verdict,
        baseline: base,
        candidate: cand,
        baseline_noise: 0.02,
        decided_at_unix: NOW,
        app_version: "0.0.0-test".to_string(),
    }
}

fn dir_names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

#[test]
fn missing_file_is_an_empty_store_and_put_creates_the_directory() {
    let d = TempDir::new();
    let dir = d.sub("nested").join("results");
    let mut store = VerdictStore::open(&dir);
    assert!(store.load_error().is_none());
    assert!(store.all().is_empty());
    assert!(store.get("x", Game::Fortnite).is_none());
    store.put(sv("x", Game::Fortnite, Verdict::Better)).unwrap();
    assert!(dir.join("verdicts.json").is_file());
}

#[test]
fn put_replaces_the_entry_for_the_same_tweak_and_game_only() {
    let d = TempDir::new();
    let mut store = VerdictStore::open(d.path());
    store.put(sv("x", Game::Fortnite, Verdict::Better)).unwrap();
    store.put(sv("x", Game::Valorant, Verdict::Worse)).unwrap();
    store
        .put(sv("x", Game::Fortnite, Verdict::NoEffect))
        .unwrap();
    assert_eq!(
        store.get("x", Game::Fortnite).unwrap().verdict,
        Verdict::NoEffect
    );
    assert_eq!(
        store.get("x", Game::Valorant).unwrap().verdict,
        Verdict::Worse
    );
    assert_eq!(store.all().len(), 2);
    let reopened = VerdictStore::open(d.path());
    assert_eq!(reopened.all().len(), 2);
    assert_eq!(
        reopened.get("x", Game::Fortnite).unwrap().verdict,
        Verdict::NoEffect
    );
}

#[test]
fn all_is_sorted_by_tweak_id_then_game() {
    let d = TempDir::new();
    let mut store = VerdictStore::open(d.path());
    for (t, g) in [
        ("zeta", Game::Fortnite),
        ("alpha", Game::Valorant),
        ("mid", Game::Valorant),
        ("alpha", Game::Fortnite),
        ("mid", Game::Fortnite),
    ] {
        store.put(sv(t, g, Verdict::Better)).unwrap();
    }
    let order = |s: &VerdictStore| {
        s.all()
            .iter()
            .map(|v| format!("{}/{}", v.tweak_id, v.game.id()))
            .collect::<Vec<_>>()
    };
    let want = [
        "alpha/fortnite",
        "alpha/valorant",
        "mid/fortnite",
        "mid/valorant",
        "zeta/fortnite",
    ];
    assert_eq!(order(&store), want);
    assert_eq!(order(&VerdictStore::open(d.path())), want);
}

#[test]
fn put_is_atomic_and_leaves_no_temp_file() {
    let d = TempDir::new();
    let mut store = VerdictStore::open(d.path());
    for i in 0..3 {
        store
            .put(sv(&format!("t{i}"), Game::Fortnite, Verdict::Better))
            .unwrap();
    }
    assert_eq!(dir_names(d.path()), ["verdicts.json"]);
    // The file is complete, valid JSON after every put.
    let text = std::fs::read_to_string(d.sub("verdicts.json")).unwrap();
    let json: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(json["verdicts"].as_array().unwrap().len(), 3);
}

fn temp_path(d: &TempDir) -> PathBuf {
    d.sub(&format!("verdicts.json.tmp-{}", std::process::id()))
}

fn assert_put_failed_cleanly(d: &TempDir, store: &VerdictStore, before: &[u8]) {
    assert_eq!(std::fs::read(d.sub("verdicts.json")).unwrap(), before);
    assert!(store.get("y", Game::Fortnite).is_none());
    assert_eq!(store.all().len(), 1);
    assert!(store.get("x", Game::Fortnite).is_some());
}

#[test]
fn put_failing_at_the_rename_leaves_file_memory_and_dir_untouched() {
    let d = TempDir::new();
    let mut store = VerdictStore::open(d.path());
    store.put(sv("x", Game::Fortnite, Verdict::Better)).unwrap();
    let before = std::fs::read(d.sub("verdicts.json")).unwrap();
    // A read-only final file: reading and merging work, the temp file is
    // written, then the rename over it fails.
    let path = d.sub("verdicts.json");
    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    perms.set_readonly(true);
    std::fs::set_permissions(&path, perms).unwrap();

    let result = store.put(sv("y", Game::Fortnite, Verdict::Worse));

    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perms.set_readonly(false);
    std::fs::set_permissions(&path, perms).unwrap();

    assert!(result.is_err(), "rename over a read-only file must fail");
    assert_put_failed_cleanly(&d, &store, &before);
    assert!(!temp_path(&d).exists(), "temp file removed");
    assert_eq!(dir_names(d.path()), ["verdicts.json"]);
}

#[test]
fn a_planted_predictable_temp_name_neither_blocks_nor_is_touched() {
    let d = TempDir::new();
    let mut store = VerdictStore::open(d.path());
    store.put(sv("x", Game::Fortnite, Verdict::Better)).unwrap();
    // The old predictable temp name taken by a directory: the store uses a
    // fresh unique name (create_new) and leaves the planted entry alone.
    std::fs::create_dir(temp_path(&d)).unwrap();
    store.put(sv("y", Game::Fortnite, Verdict::Worse)).unwrap();
    assert!(temp_path(&d).is_dir(), "the planted directory is untouched");
    assert_eq!(VerdictStore::open(d.path()).all().len(), 2);
}

#[test]
fn put_rejects_non_finite_numbers_before_touching_the_disk() {
    let d = TempDir::new();
    let mut store = VerdictStore::open(d.path());
    store.put(sv("x", Game::Fortnite, Verdict::Better)).unwrap();
    let before = std::fs::read(d.sub("verdicts.json")).unwrap();

    let mut cases = Vec::new();
    for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let mut v = sv("y", Game::Fortnite, Verdict::Worse);
        v.baseline_noise = bad;
        cases.push(v);
        for which in 0..4 {
            let mut v = sv("y", Game::Fortnite, Verdict::Worse);
            v.baseline.runs[1] = stats_with_bad(which, bad);
            cases.push(v);
            let mut v = sv("y", Game::Fortnite, Verdict::Worse);
            v.candidate.runs[2] = stats_with_bad(which, bad);
            cases.push(v);
        }
    }
    for v in cases {
        let e = store.put(v).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput, "{e}");
        assert_put_failed_cleanly(&d, &store, &before);
        assert_eq!(dir_names(d.path()), ["verdicts.json"]);
    }
    let reopened = VerdictStore::open(d.path());
    assert!(reopened.load_error().is_none());
    assert_eq!(reopened.all().len(), 1);
    // A finite verdict is still accepted afterwards.
    store.put(sv("y", Game::Fortnite, Verdict::Worse)).unwrap();
}

#[test]
fn put_merges_a_verdict_stored_by_another_writer_meanwhile() {
    let d = TempDir::new();
    let mut a = VerdictStore::open(d.path());
    let mut b = VerdictStore::open(d.path());
    a.put(sv("from-a", Game::Fortnite, Verdict::Better))
        .unwrap();
    b.put(sv("from-b", Game::Fortnite, Verdict::Worse)).unwrap();
    let all = VerdictStore::open(d.path());
    assert!(
        all.get("from-a", Game::Fortnite).is_some(),
        "a's verdict kept"
    );
    assert!(all.get("from-b", Game::Fortnite).is_some());
    assert_eq!(b.all().len(), 2, "b's memory reflects the merge");
}

#[test]
fn corrupt_file_is_kept_flagged_and_blocks_put_until_quarantined() {
    let d = TempDir::new();
    let bytes: &[u8] = b"{\"version\":1,\"verdicts\":[ torn \xff\xfe";
    std::fs::write(d.sub("verdicts.json"), bytes).unwrap();
    let mut store = VerdictStore::open(d.path());
    assert!(store.load_error().is_some());
    assert!(store.all().is_empty(), "reads as empty");
    assert!(store.get("x", Game::Fortnite).is_none());

    let err = store
        .put(sv("x", Game::Fortnite, Verdict::Better))
        .unwrap_err();
    assert!(err.to_string().contains("quarantine"), "{err}");
    assert_eq!(std::fs::read(d.sub("verdicts.json")).unwrap(), bytes);

    let moved = store.quarantine_corrupt_at(1234).unwrap().unwrap();
    assert_eq!(moved, d.sub("verdicts.json.corrupt-1234"));
    assert_eq!(std::fs::read(&moved).unwrap(), bytes, "bytes preserved");
    assert!(!d.sub("verdicts.json").exists());
    assert!(store.load_error().is_none());

    store.put(sv("x", Game::Fortnite, Verdict::Better)).unwrap();
    assert!(VerdictStore::open(d.path())
        .get("x", Game::Fortnite)
        .is_some());
    assert_eq!(std::fs::read(&moved).unwrap(), bytes, "still preserved");
}

#[test]
fn quarantine_never_replaces_an_earlier_quarantine_file() {
    let d = TempDir::new();
    std::fs::write(d.sub("verdicts.json.corrupt-77"), b"older").unwrap();
    std::fs::write(d.sub("verdicts.json"), b"newer garbage").unwrap();
    let mut store = VerdictStore::open(d.path());
    let moved = store.quarantine_corrupt_at(77).unwrap().unwrap();
    assert_ne!(moved, d.sub("verdicts.json.corrupt-77"));
    assert_eq!(
        std::fs::read(d.sub("verdicts.json.corrupt-77")).unwrap(),
        b"older"
    );
    assert_eq!(std::fs::read(&moved).unwrap(), b"newer garbage");
}

#[test]
fn quarantine_without_a_load_error_moves_nothing() {
    let d = TempDir::new();
    let mut store = VerdictStore::open(d.path());
    store.put(sv("x", Game::Fortnite, Verdict::Better)).unwrap();
    assert_eq!(store.quarantine_corrupt().unwrap(), None);
    assert!(d.sub("verdicts.json").is_file());
}

#[test]
fn quarantine_corrupt_uses_the_current_time_in_the_name() {
    let d = TempDir::new();
    std::fs::write(d.sub("verdicts.json"), b"garbage").unwrap();
    let mut store = VerdictStore::open(d.path());
    let moved = store.quarantine_corrupt().unwrap().unwrap();
    let name = moved.file_name().unwrap().to_string_lossy().into_owned();
    let ts = name.strip_prefix("verdicts.json.corrupt-").unwrap();
    assert!(ts.parse::<u64>().unwrap() > 1_700_000_000, "{name}");
}

#[test]
fn valid_json_of_the_wrong_shape_or_version_is_a_load_error() {
    for text in [
        "[]",
        "{}",
        r#"{"version":2,"verdicts":[]}"#,
        r#"{"version":1,"verdicts":[{"tweak_id":"x"}]}"#,
        "",
    ] {
        let d = TempDir::new();
        std::fs::write(d.sub("verdicts.json"), text).unwrap();
        let store = VerdictStore::open(d.path());
        assert!(store.load_error().is_some(), "{text:?}");
    }
}

#[test]
fn a_directory_in_place_of_the_file_is_a_load_error_not_an_empty_store() {
    let d = TempDir::new();
    std::fs::create_dir(d.sub("verdicts.json")).unwrap();
    let mut store = VerdictStore::open(d.path());
    assert!(store.load_error().is_some());
    assert!(store.put(sv("x", Game::Fortnite, Verdict::Better)).is_err());
}

// ---------------------------------------------------- default_enabled rule

#[test]
fn is_kept_is_true_only_for_better() {
    assert!(is_kept(&Verdict::Better));
    assert!(!is_kept(&Verdict::Worse));
    assert!(!is_kept(&Verdict::NoEffect));
    assert!(!is_kept(&Verdict::Inconclusive));
}

#[test]
fn default_enabled_from_store_covers_every_branch() {
    let d = TempDir::new();
    let mut store = VerdictStore::open(d.path());
    // No verdict: false whatever the spec says.
    for evidence in [Evidence::Proven, Evidence::Plausible, Evidence::Folklore] {
        for flag in [true, false] {
            assert!(
                !default_enabled_from_store(&spec("x", evidence, flag), Game::Fortnite, &store),
                "{evidence:?} {flag}"
            );
        }
    }
    // Each verdict for Fortnite.
    for (verdict, want) in [
        (Verdict::Better, true),
        (Verdict::Worse, false),
        (Verdict::NoEffect, false),
        (Verdict::Inconclusive, false),
    ] {
        store.put(sv("x", Game::Fortnite, verdict)).unwrap();
        for evidence in [Evidence::Proven, Evidence::Plausible, Evidence::Folklore] {
            for flag in [true, false] {
                assert_eq!(
                    default_enabled_from_store(&spec("x", evidence, flag), Game::Fortnite, &store),
                    want,
                    "{verdict:?} {evidence:?} {flag}"
                );
            }
        }
        // Another game or another tweak is unaffected.
        let s = spec("x", Evidence::Proven, true);
        assert!(!default_enabled_from_store(&s, Game::Valorant, &store));
        let other = spec("y", Evidence::Proven, true);
        assert!(!default_enabled_from_store(&other, Game::Fortnite, &store));
    }
}
