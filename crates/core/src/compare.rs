//! Run comparison and keep/revert verdicts.
//!
//! A [`RunSet`] holds the per-run [`FrameStats`] of several repeated runs of
//! one configuration. [`compare`] decides whether a candidate configuration is
//! better, worse or no different from a baseline by comparing the 1% low of
//! each run. The rule is deliberately strict: a tweak is only `Better` or
//! `Worse` when the whole range of the candidate's runs lies beyond the whole
//! range of the baseline's runs.

use crate::stats::FrameStats;
use serde::{Deserialize, Serialize};

/// Fewest runs per set for a verdict other than `Inconclusive`.
pub const MIN_RUNS: usize = 3;

/// A baseline whose own [`noise_bound`] exceeds this fraction is too noisy to
/// judge anything against.
pub const MAX_BASELINE_NOISE: f64 = 0.10;

/// Repeated runs of one configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunSet {
    pub label: String,
    pub runs: Vec<FrameStats>,
}

impl RunSet {
    pub fn new(label: impl Into<String>) -> Self {
        RunSet {
            label: label.into(),
            runs: Vec::new(),
        }
    }

    pub fn push(&mut self, stats: FrameStats) {
        self.runs.push(stats);
    }

    fn lows(&self) -> impl Iterator<Item = f64> + '_ {
        self.runs.iter().map(|r| r.low1_fps)
    }

    /// Whether every run's 1% low is a finite number.
    fn all_finite(&self) -> bool {
        self.lows().all(f64::is_finite)
    }
}

/// Outcome of comparing a candidate against a baseline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Verdict {
    Better,
    Worse,
    NoEffect,
    Inconclusive,
}

/// Spread of the per-run 1% lows: `(max - min) / mean`.
///
/// Returns `f64::INFINITY` when any run's 1% low is not finite (NaN or
/// infinite): such a set cannot be trusted, and "infinitely noisy" fails
/// closed in every comparison against [`MAX_BASELINE_NOISE`]. Otherwise 0.0
/// for zero or one runs (no spread can be measured) and whenever the result
/// would not be a finite number, so it never returns NaN.
pub fn noise_bound(rs: &RunSet) -> f64 {
    if !rs.all_finite() {
        return f64::INFINITY;
    }
    if rs.runs.len() < 2 {
        return 0.0;
    }
    let (min, max, sum) = rs
        .lows()
        .fold((f64::INFINITY, f64::NEG_INFINITY, 0.0), |(mn, mx, s), x| {
            (mn.min(x), mx.max(x), s + x)
        });
    let mean = sum / rs.runs.len() as f64;
    let bound = (max - min) / mean;
    if bound.is_finite() {
        bound
    } else {
        0.0
    }
}

/// Min and max of the per-run 1% lows. Only called on non-empty sets.
fn low1_range(rs: &RunSet) -> (f64, f64) {
    rs.lows()
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(mn, mx), x| {
            (mn.min(x), mx.max(x))
        })
}

/// Compares the candidate's per-run 1% lows with the baseline's, in order:
///
/// 0. Any run's 1% low in either set is not finite: `Inconclusive` (fail
///    closed; a NaN must never be read as "no spread" or "no effect").
/// 1. Either set has fewer than [`MIN_RUNS`] runs: `Inconclusive`.
/// 2. The baseline's own [`noise_bound`] exceeds [`MAX_BASELINE_NOISE`]:
///    `Inconclusive` (the baseline is too noisy to judge against).
/// 3. Candidate minimum above baseline maximum: `Better`.
/// 4. Candidate maximum below baseline minimum: `Worse`.
/// 5. Otherwise the ranges overlap (touching counts): `NoEffect`.
pub fn compare(baseline: &RunSet, candidate: &RunSet) -> Verdict {
    if !baseline.all_finite() || !candidate.all_finite() {
        return Verdict::Inconclusive;
    }
    if baseline.runs.len() < MIN_RUNS || candidate.runs.len() < MIN_RUNS {
        return Verdict::Inconclusive;
    }
    if noise_bound(baseline) > MAX_BASELINE_NOISE {
        return Verdict::Inconclusive;
    }
    let (b_min, b_max) = low1_range(baseline);
    let (c_min, c_max) = low1_range(candidate);
    if c_min > b_max {
        Verdict::Better
    } else if c_max < b_min {
        Verdict::Worse
    } else {
        Verdict::NoEffect
    }
}

/// A condition whose mean 1% low is at most this many percent BELOW A's
/// passes the 1% low part of the Phase 3 rule.
pub const PHASE3_PASS_WITHIN_PCT: f64 = 5.0;

/// Outcome of the Phase 3 rule for one condition against A.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase3Status {
    Pass,
    Fail,
    /// The numbers cannot be trusted. Never a pass.
    Inconclusive,
}

/// The Phase 3 rule with its working figures.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Phase3 {
    /// [`compare`] of A against the condition (its 1% low).
    pub verdict: Verdict,
    pub status: Phase3Status,
    /// Mean 1% low against A's, percent (raw, not rounded).
    pub low1_pct: Option<f64>,
    /// Mean p99 frame time against A's, percent (raw).
    pub p99_pct: Option<f64>,
    /// [`noise_bound`] of A.
    pub a_noise: f64,
    pub low1_ok: Option<bool>,
    pub p99_ok: Option<bool>,
}

fn mean_of(set: &RunSet, f: fn(&FrameStats) -> f64) -> f64 {
    set.runs.iter().map(f).sum::<f64>() / set.runs.len() as f64
}

/// The Phase 3 rule: `other` (B or C) passes against `a` when (a) its mean
/// 1% low is not more than [`PHASE3_PASS_WITHIN_PCT`] below A's (judged on the
/// raw percentage; faster than A passes) AND (b) its mean p99 frame time is
/// not worse than A's by more than A's own [`noise_bound`]. Empty sets,
/// non-finite figures, a zero baseline or an `Inconclusive` [`compare`] give
/// `Inconclusive`.
pub fn phase3_verdict(a: &RunSet, other: &RunSet) -> Phase3 {
    let verdict = compare(a, other);
    let a_noise = noise_bound(a);
    let mut out = Phase3 {
        verdict,
        status: Phase3Status::Inconclusive,
        low1_pct: None,
        p99_pct: None,
        a_noise,
        low1_ok: None,
        p99_ok: None,
    };
    if a.runs.is_empty() || other.runs.is_empty() {
        return out;
    }
    let (a_low, o_low) = (mean_of(a, |r| r.low1_fps), mean_of(other, |r| r.low1_fps));
    let (a_p99, o_p99) = (mean_of(a, |r| r.p99_ms), mean_of(other, |r| r.p99_ms));
    if a_low > 0.0 && a_low.is_finite() && o_low.is_finite() {
        out.low1_pct = Some((o_low / a_low - 1.0) * 100.0);
    }
    let p99_usable = a_p99 > 0.0 && a_p99.is_finite() && o_p99.is_finite() && a_noise.is_finite();
    if p99_usable {
        out.p99_pct = Some((o_p99 / a_p99 - 1.0) * 100.0);
    }
    let (Some(raw), true, false) = (out.low1_pct, p99_usable, verdict == Verdict::Inconclusive)
    else {
        return out;
    };
    // A tiny slack absorbs floating point noise, so exactly 5.0 below passes.
    let low1_ok = raw >= -PHASE3_PASS_WITHIN_PCT - 1e-9;
    let p99_ok = o_p99 <= a_p99 * (1.0 + a_noise) + 1e-9;
    out.low1_ok = Some(low1_ok);
    out.p99_ok = Some(p99_ok);
    out.status = if low1_ok && p99_ok {
        Phase3Status::Pass
    } else {
        Phase3Status::Fail
    };
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stats(low1: f64) -> FrameStats {
        FrameStats {
            avg_fps: low1 * 1.5,
            low1_fps: low1,
            low01_fps: low1 * 0.9,
            p99_ms: 1000.0 / low1,
            frames: 1000,
        }
    }

    fn set(label: &str, lows: &[f64]) -> RunSet {
        let mut rs = RunSet::new(label);
        for &l in lows {
            rs.push(stats(l));
        }
        rs
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    const BASE: [f64; 3] = [100.0, 101.0, 102.0];

    #[test]
    fn better_when_candidate_range_is_above() {
        let v = compare(&set("a", &BASE), &set("b", &[110.0, 111.0, 112.0]));
        assert_eq!(v, Verdict::Better);
    }

    #[test]
    fn worse_when_candidate_range_is_below() {
        let v = compare(&set("a", &BASE), &set("b", &[90.0, 91.0, 92.0]));
        assert_eq!(v, Verdict::Worse);
    }

    #[test]
    fn no_effect_when_ranges_overlap() {
        let v = compare(&set("a", &BASE), &set("b", &[101.0, 103.0, 105.0]));
        assert_eq!(v, Verdict::NoEffect);
    }

    #[test]
    fn touching_ranges_are_no_effect() {
        let base = set("a", &BASE);
        // Candidate min equals baseline max.
        assert_eq!(
            compare(&base, &set("b", &[102.0, 103.0, 104.0])),
            Verdict::NoEffect
        );
        // Candidate max equals baseline min.
        assert_eq!(
            compare(&base, &set("b", &[98.0, 99.0, 100.0])),
            Verdict::NoEffect
        );
    }

    #[test]
    fn fewer_than_three_runs_is_inconclusive_on_either_side() {
        let good = set("a", &BASE);
        let two = set("b", &[200.0, 201.0]);
        assert_eq!(compare(&good, &two), Verdict::Inconclusive);
        assert_eq!(compare(&two, &good), Verdict::Inconclusive);
        assert_eq!(compare(&good, &RunSet::new("empty")), Verdict::Inconclusive);
        assert_eq!(compare(&RunSet::new("empty"), &good), Verdict::Inconclusive);
    }

    #[test]
    fn noisy_baseline_is_inconclusive_even_when_candidate_is_far_higher() {
        // Range 12 over mean 100 = 12%.
        let noisy = set("a", &[94.0, 100.0, 106.0]);
        assert!(close(noise_bound(&noisy), 0.12));
        let v = compare(&noisy, &set("b", &[150.0, 151.0, 152.0]));
        assert_eq!(v, Verdict::Inconclusive);
    }

    #[test]
    fn baseline_noise_of_exactly_ten_percent_is_still_judged() {
        let edge = set("a", &[95.0, 100.0, 105.0]);
        assert_eq!(
            compare(&edge, &set("b", &[150.0, 151.0, 152.0])),
            Verdict::Better
        );
    }

    #[test]
    fn noisy_candidate_with_quiet_baseline_uses_the_range_rule() {
        let base = set("a", &BASE);
        // Wide spread overlapping the baseline range.
        assert_eq!(
            compare(&base, &set("b", &[80.0, 120.0, 130.0])),
            Verdict::NoEffect
        );
        // Wide spread but entirely above.
        assert_eq!(
            compare(&base, &set("b", &[105.0, 130.0, 160.0])),
            Verdict::Better
        );
        // Wide spread but entirely below.
        assert_eq!(
            compare(&base, &set("b", &[40.0, 60.0, 99.0])),
            Verdict::Worse
        );
    }

    #[test]
    fn noise_bound_known_values() {
        // (110 - 90) / mean(90, 100, 110) = 20 / 100.
        assert!(close(noise_bound(&set("a", &[90.0, 100.0, 110.0])), 0.2));
        // (103 - 97) / mean(100, 100, 103, 97) = 6 / 100.
        assert!(close(
            noise_bound(&set("a", &[100.0, 100.0, 103.0, 97.0])),
            0.06
        ));
    }

    #[test]
    fn noise_bound_is_zero_for_zero_or_one_run() {
        assert_eq!(noise_bound(&RunSet::new("e")), 0.0);
        assert_eq!(noise_bound(&set("a", &[123.0])), 0.0);
    }

    #[test]
    fn noise_bound_is_zero_for_identical_runs() {
        assert_eq!(noise_bound(&set("a", &[144.0, 144.0, 144.0])), 0.0);
    }

    #[test]
    fn noise_bound_never_nan() {
        // All-zero lows: no spread can be measured, so 0.0 (not NaN).
        assert_eq!(noise_bound(&set("a", &[0.0, 0.0, 0.0])), 0.0);
    }

    #[test]
    fn noise_bound_is_infinite_when_any_low_is_not_finite() {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let rs = set("a", &[100.0, bad, 101.0]);
            assert_eq!(noise_bound(&rs), f64::INFINITY, "{bad}");
        }
    }

    #[test]
    fn non_finite_low_in_either_set_is_inconclusive() {
        let good = set("a", &BASE);
        let better = set("b", &[110.0, 111.0, 112.0]);
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let poisoned = set("p", &[110.0, bad, 112.0]);
            assert_eq!(
                compare(&good, &poisoned),
                Verdict::Inconclusive,
                "cand {bad}"
            );
            assert_eq!(
                compare(&poisoned, &better),
                Verdict::Inconclusive,
                "base {bad}"
            );
            // A non-finite value that would otherwise sit outside the range.
            let hi = set("p", &[200.0, 201.0, bad]);
            assert_eq!(compare(&good, &hi), Verdict::Inconclusive, "cand-hi {bad}");
        }
        // Control: the same shapes with finite values are judged.
        assert_eq!(compare(&good, &better), Verdict::Better);
    }

    #[test]
    fn run_set_serde_round_trip() {
        let rs = set("baseline", &[100.0, 101.5, 99.25]);
        let json = serde_json::to_string(&rs).unwrap();
        let back: RunSet = serde_json::from_str(&json).unwrap();
        assert_eq!(back, rs);
    }

    #[test]
    fn verdict_serde_round_trip() {
        for v in [
            Verdict::Better,
            Verdict::Worse,
            Verdict::NoEffect,
            Verdict::Inconclusive,
        ] {
            let json = serde_json::to_string(&v).unwrap();
            assert_eq!(serde_json::from_str::<Verdict>(&json).unwrap(), v);
        }
    }

    fn full(low1: f64, p99: f64) -> FrameStats {
        FrameStats {
            avg_fps: 200.0,
            low1_fps: low1,
            low01_fps: 80.0,
            p99_ms: p99,
            frames: 1000,
        }
    }

    fn fset(rows: &[(f64, f64)]) -> RunSet {
        let mut rs = RunSet::new("x");
        for &(l, p) in rows {
            rs.push(full(l, p));
        }
        rs
    }

    #[test]
    fn phase3_pass_fail_and_faster() {
        let a = fset(&[(100.0, 10.0), (101.0, 10.0), (99.0, 10.0)]);
        let ok = phase3_verdict(&a, &fset(&[(96.0, 10.0); 3]));
        assert_eq!(ok.status, Phase3Status::Pass);
        let edge = phase3_verdict(&a, &fset(&[(95.0, 10.0); 3]));
        assert_eq!(edge.status, Phase3Status::Pass, "exactly 5.0% below passes");
        let low = phase3_verdict(&a, &fset(&[(94.0, 10.0); 3]));
        assert_eq!(low.status, Phase3Status::Fail);
        assert_eq!(low.low1_ok, Some(false));
        assert_eq!(low.p99_ok, Some(true));
        let faster = phase3_verdict(&a, &fset(&[(130.0, 9.0); 3]));
        assert_eq!(faster.status, Phase3Status::Pass);
    }

    #[test]
    fn phase3_p99_uses_the_baseline_noise_bound() {
        // A's noise = (101-99)/100 = 2%.
        let a = fset(&[(100.0, 10.0), (101.0, 10.0), (99.0, 10.0)]);
        let within = phase3_verdict(&a, &fset(&[(100.0, 10.19); 3]));
        assert_eq!(within.status, Phase3Status::Pass);
        let over = phase3_verdict(&a, &fset(&[(100.0, 10.5); 3]));
        assert_eq!(over.status, Phase3Status::Fail);
        assert_eq!(over.p99_ok, Some(false));
        assert_eq!(over.low1_ok, Some(true));
    }

    #[test]
    fn phase3_untrustworthy_numbers_are_inconclusive() {
        let a = fset(&[(100.0, 10.0); 3]);
        assert_eq!(
            phase3_verdict(&RunSet::new("e"), &a).status,
            Phase3Status::Inconclusive
        );
        assert_eq!(
            phase3_verdict(&a, &RunSet::new("e")).status,
            Phase3Status::Inconclusive
        );
        for bad in [f64::NAN, f64::INFINITY] {
            let c = fset(&[(bad, 10.0), (100.0, 10.0), (100.0, 10.0)]);
            assert_eq!(phase3_verdict(&a, &c).status, Phase3Status::Inconclusive);
            let c = fset(&[(100.0, bad), (100.0, 10.0), (100.0, 10.0)]);
            assert_eq!(phase3_verdict(&a, &c).status, Phase3Status::Inconclusive);
        }
        let zero = fset(&[(0.0, 10.0); 3]);
        assert_eq!(phase3_verdict(&zero, &a).status, Phase3Status::Inconclusive);
    }
}
