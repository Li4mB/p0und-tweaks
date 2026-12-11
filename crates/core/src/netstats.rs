//! System and network latency statistics.
//!
//! This module is pure: it turns raw sample series (from the PDH sampler in
//! `p0und-win`, and later ICMP round-trip times) into small summaries. All
//! percentile arithmetic is nearest-rank with integer rank math, and invalid
//! samples (non-finite or negative) are dropped before anything is computed,
//! so no NaN can come out.

use serde::{Deserialize, Serialize};

/// Raw DPC and interrupt samples, one entry per sampling interval.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SysLatencySeries {
    /// `\Processor Information(_Total)\% DPC Time`
    pub dpc_time_pct: Vec<f64>,
    /// `\Processor Information(_Total)\% Interrupt Time`
    pub interrupt_time_pct: Vec<f64>,
    /// `\Processor Information(_Total)\DPCs Queued/sec`
    pub dpcs_queued_per_sec: Vec<f64>,
}

/// What a DPC/interrupt sampling run boils down to. A coarse proxy: it says
/// that deferred work or interrupts were heavy, never which driver caused it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SysLatencySummary {
    pub dpc_time_max_pct: f64,
    pub interrupt_time_max_pct: f64,
    /// Nearest-rank 99th percentile of the DPCs queued per second.
    pub dpcs_queued_per_sec_p99: f64,
}

fn valid_sorted(v: &[f64]) -> Vec<f64> {
    let mut out: Vec<f64> = v
        .iter()
        .copied()
        .filter(|x| x.is_finite() && *x >= 0.0)
        .collect();
    out.sort_by(f64::total_cmp);
    out
}

/// Nearest-rank 99th percentile of an ascending, non-empty slice: 1-based
/// rank `ceil(99 * n / 100)` in integer arithmetic.
fn p99_sorted(sorted: &[f64]) -> f64 {
    let n = sorted.len();
    if n == 0 {
        return 0.0;
    }
    let rank = (99 * n).div_ceil(100);
    sorted[rank - 1]
}

fn max_or_zero(sorted: &[f64]) -> f64 {
    sorted.last().copied().unwrap_or(0.0)
}

/// Summarise a series. Non-finite and negative values are dropped; `None`
/// when the DPC series has no valid sample (nothing was measured). The
/// interrupt maximum and the DPC-rate p99 are `0.0` when their own series is
/// empty.
pub fn summarize_sys_latency(s: &SysLatencySeries) -> Option<SysLatencySummary> {
    let dpc = valid_sorted(&s.dpc_time_pct);
    if dpc.is_empty() {
        return None;
    }
    let int = valid_sorted(&s.interrupt_time_pct);
    let rate = valid_sorted(&s.dpcs_queued_per_sec);
    Some(SysLatencySummary {
        dpc_time_max_pct: max_or_zero(&dpc),
        interrupt_time_max_pct: max_or_zero(&int),
        dpcs_queued_per_sec_p99: p99_sorted(&rate),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ramp(n: usize) -> Vec<f64> {
        (1..=n).map(|i| i as f64).collect()
    }

    #[test]
    fn max_of_the_percent_series() {
        let s = SysLatencySeries {
            dpc_time_pct: vec![0.5, 3.25, 1.0],
            interrupt_time_pct: vec![0.1, 0.2, 0.05],
            dpcs_queued_per_sec: vec![100.0],
        };
        let r = summarize_sys_latency(&s).unwrap();
        assert_eq!(r.dpc_time_max_pct, 3.25);
        assert_eq!(r.interrupt_time_max_pct, 0.2);
        assert_eq!(r.dpcs_queued_per_sec_p99, 100.0);
    }

    #[test]
    fn p99_for_100_samples_is_the_99th_smallest() {
        // Rank (99 * 100).div_ceil(100) = 99.
        let s = SysLatencySeries {
            dpc_time_pct: vec![1.0],
            interrupt_time_pct: vec![],
            dpcs_queued_per_sec: ramp(100),
        };
        assert_eq!(
            summarize_sys_latency(&s).unwrap().dpcs_queued_per_sec_p99,
            99.0
        );
    }

    #[test]
    fn p99_for_101_samples_is_the_100th_smallest() {
        // Rank (99 * 101).div_ceil(100) = 9999.div_ceil(100) = 100.
        let mut v = ramp(101);
        v.reverse(); // input order must not matter
        let s = SysLatencySeries {
            dpc_time_pct: vec![1.0],
            interrupt_time_pct: vec![],
            dpcs_queued_per_sec: v,
        };
        assert_eq!(
            summarize_sys_latency(&s).unwrap().dpcs_queued_per_sec_p99,
            100.0
        );
    }

    #[test]
    fn junk_values_are_dropped() {
        let s = SysLatencySeries {
            dpc_time_pct: vec![f64::NAN, 2.0, f64::INFINITY, -1.0, f64::NEG_INFINITY],
            interrupt_time_pct: vec![f64::NAN, -0.5],
            dpcs_queued_per_sec: vec![-5.0, f64::INFINITY, 7.0],
        };
        let r = summarize_sys_latency(&s).unwrap();
        assert_eq!(r.dpc_time_max_pct, 2.0);
        assert_eq!(r.interrupt_time_max_pct, 0.0, "all junk is like empty");
        assert_eq!(r.dpcs_queued_per_sec_p99, 7.0);
    }

    #[test]
    fn empty_or_all_junk_dpc_series_is_none() {
        assert!(summarize_sys_latency(&SysLatencySeries::default()).is_none());
        let s = SysLatencySeries {
            dpc_time_pct: vec![f64::NAN, -1.0],
            interrupt_time_pct: vec![1.0],
            dpcs_queued_per_sec: vec![1.0],
        };
        assert!(summarize_sys_latency(&s).is_none());
    }

    #[test]
    fn empty_other_series_give_zero_not_nan() {
        let s = SysLatencySeries {
            dpc_time_pct: vec![4.0],
            ..Default::default()
        };
        let r = summarize_sys_latency(&s).unwrap();
        assert_eq!(r.interrupt_time_max_pct, 0.0);
        assert_eq!(r.dpcs_queued_per_sec_p99, 0.0);
    }

    #[test]
    fn summary_round_trips_through_json() {
        let r = SysLatencySummary {
            dpc_time_max_pct: 1.5,
            interrupt_time_max_pct: 0.25,
            dpcs_queued_per_sec_p99: 900.0,
        };
        let text = serde_json::to_string(&r).unwrap();
        assert_eq!(serde_json::from_str::<SysLatencySummary>(&text).unwrap(), r);
    }

    // ------------------------------------------------------------ ping

    fn some(v: &[f64]) -> Vec<Option<f64>> {
        v.iter().map(|x| Some(*x)).collect()
    }

    #[test]
    fn hundred_equal_rtts() {
        let s = summarize(&some(&[10.0; 100]));
        assert_eq!((s.sent, s.lost), (100, 0));
        assert_eq!(s.median_ms, 10.0);
        assert_eq!(s.p99_ms, 10.0);
        assert_eq!(s.jitter_ms, 0.0);
    }

    #[test]
    fn alternating_10_and_20_has_jitter_10() {
        let v: Vec<f64> = (0..100)
            .map(|i| if i % 2 == 0 { 10.0 } else { 20.0 })
            .collect();
        let s = summarize(&some(&v));
        assert_eq!(s.jitter_ms, 10.0);
        assert_eq!(s.median_ms, 15.0, "even count: mean of the middle two");
    }

    #[test]
    fn five_none_of_hundred_are_lost() {
        let mut v = some(&[12.0; 100]);
        for i in [3, 17, 40, 41, 99] {
            v[i] = None;
        }
        let s = summarize(&v);
        assert_eq!((s.sent, s.lost), (100, 5));
        assert_eq!(s.median_ms, 12.0);
        assert_eq!(s.jitter_ms, 0.0);
    }

    #[test]
    fn empty_input_is_all_zero_without_nan() {
        let s = summarize(&[]);
        assert_eq!(s, PingSummary::default());
        assert_eq!(s.sent, 0);
        for x in [s.median_ms, s.p99_ms, s.jitter_ms] {
            assert!(x.is_finite());
        }
    }

    #[test]
    fn all_lost_is_zero_stats() {
        let s = summarize(&[None, None, None]);
        assert_eq!((s.sent, s.lost), (3, 3));
        assert_eq!((s.median_ms, s.p99_ms, s.jitter_ms), (0.0, 0.0, 0.0));
    }

    #[test]
    fn odd_median_is_the_middle_value() {
        let s = summarize(&some(&[30.0, 10.0, 20.0]));
        assert_eq!(s.median_ms, 20.0);
        // Jitter follows arrival order: |10-30| and |20-10| average to 15.
        assert_eq!(s.jitter_ms, 15.0);
    }

    #[test]
    fn even_median_is_the_mean_of_the_middle_two() {
        let s = summarize(&some(&[1.0, 4.0, 2.0, 9.0]));
        assert_eq!(s.median_ms, 3.0);
    }

    #[test]
    fn p99_on_101_values_is_the_100th_smallest() {
        let v: Vec<f64> = (1..=101).rev().map(|i| i as f64).collect();
        let s = summarize(&some(&v));
        assert_eq!(s.p99_ms, 100.0);
        let s100 = summarize(&some(&ramp(100)));
        assert_eq!(s100.p99_ms, 99.0);
    }

    #[test]
    fn junk_rtts_count_as_lost() {
        let v = vec![
            Some(10.0),
            Some(f64::NAN),
            Some(-1.0),
            Some(f64::INFINITY),
            None,
            Some(20.0),
        ];
        let s = summarize(&v);
        assert_eq!((s.sent, s.lost), (6, 4));
        assert_eq!(s.median_ms, 15.0);
        assert_eq!(s.jitter_ms, 10.0);
    }

    #[test]
    fn single_reply_has_zero_jitter() {
        let s = summarize(&[None, Some(7.5), None]);
        assert_eq!((s.sent, s.lost), (3, 2));
        assert_eq!((s.median_ms, s.p99_ms, s.jitter_ms), (7.5, 7.5, 0.0));
    }

    #[test]
    fn bloat_is_loaded_minus_idle_p99_and_may_be_negative() {
        let mk = |p99| PingSummary {
            sent: 10,
            p99_ms: p99,
            ..PingSummary::default()
        };
        let r = BufferbloatResult {
            idle: mk(10.0),
            loaded: mk(45.5),
            upload_bytes: 1,
            seconds: 5,
        };
        assert_eq!(bloat_ms(&r), 35.5);
        let r2 = BufferbloatResult {
            idle: mk(20.0),
            loaded: mk(12.0),
            ..r
        };
        assert_eq!(bloat_ms(&r2), -8.0);
    }
}

// ------------------------------------------------------------ ping stats

/// Summary of one ping run to one target.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PingSummary {
    /// Echo requests sent (the length of the input).
    pub sent: u32,
    /// Requests with no valid reply (timeouts and junk values).
    pub lost: u32,
    /// Median round-trip time over received replies, ms (`0.0` if none).
    pub median_ms: f64,
    /// Nearest-rank 99th percentile round-trip time, ms (`0.0` if none).
    pub p99_ms: f64,
    /// Mean absolute difference of consecutive received RTTs, ms (`0.0`
    /// for fewer than two received).
    pub jitter_ms: f64,
}

/// Summarise round-trip times in milliseconds, `None` meaning no reply.
///
/// `sent` is the slice length. A value that is not finite or is negative
/// cannot be a real measurement and counts as lost. Median, p99 and jitter
/// use received replies only; jitter follows their arrival order. An empty
/// or all-lost input gives zeros, never NaN.
pub fn summarize(rtts_ms: &[Option<f64>]) -> PingSummary {
    let sent = u32::try_from(rtts_ms.len()).unwrap_or(u32::MAX);
    let received: Vec<f64> = rtts_ms
        .iter()
        .filter_map(|r| *r)
        .filter(|x| x.is_finite() && *x >= 0.0)
        .collect();
    let lost = sent.saturating_sub(u32::try_from(received.len()).unwrap_or(u32::MAX));
    if received.is_empty() {
        return PingSummary {
            sent,
            lost,
            ..PingSummary::default()
        };
    }
    let mut sorted = received.clone();
    sorted.sort_by(f64::total_cmp);
    let n = sorted.len();
    let median_ms = if n % 2 == 1 {
        sorted[n / 2]
    } else {
        (sorted[n / 2 - 1] + sorted[n / 2]) / 2.0
    };
    let jitter_ms = if n < 2 {
        0.0
    } else {
        received
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .sum::<f64>()
            / (n - 1) as f64
    };
    PingSummary {
        sent,
        lost,
        median_ms,
        p99_ms: p99_sorted(&sorted),
        jitter_ms,
    }
}

/// Idle versus loaded ping to the same target, for the bufferbloat test.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BufferbloatResult {
    pub idle: PingSummary,
    pub loaded: PingSummary,
    /// Bytes of upload traffic sent during the loaded phase.
    pub upload_bytes: u64,
    /// Length of the loaded phase in seconds.
    pub seconds: u32,
}

/// Extra latency under load: `loaded.p99_ms - idle.p99_ms`. Not clamped, so
/// it can be negative when the loaded run happened to be quicker (noise);
/// read a small negative value as "no bloat".
pub fn bloat_ms(r: &BufferbloatResult) -> f64 {
    r.loaded.p99_ms - r.idle.p99_ms
}
