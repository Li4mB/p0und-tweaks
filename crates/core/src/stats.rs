//! Frame-time statistics for the bench harness.
//!
//! Input is a list of frame times in milliseconds. Values that are not finite
//! or are `<= 0.0` are invalid and dropped before anything is computed, so no
//! division by zero or NaN can occur. Fewer than [`MIN_FRAMES`] valid frames
//! gives `None`.

use serde::{Deserialize, Serialize};

/// Minimum number of valid frames needed to produce statistics.
pub const MIN_FRAMES: usize = 100;

/// Summary of one benchmark run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FrameStats {
    /// `1000 / mean(frame_ms)`.
    pub avg_fps: f64,
    /// `1000 / mean(slowest k frames)` with `k = max(1, ceil(n * 0.01))`.
    pub low1_fps: f64,
    /// Same as `low1_fps` with `k = max(1, ceil(n * 0.001))`.
    pub low01_fps: f64,
    /// Nearest-rank 99th percentile frame time in ms (1-based rank `ceil(0.99 * n)`).
    pub p99_ms: f64,
    /// Number of valid frames used.
    pub frames: usize,
}

impl FrameStats {
    /// This run's 1% low as a percentage of `other`'s 1% low.
    pub fn low1_pct_of(&self, other: &FrameStats) -> f64 {
        self.low1_fps / other.low1_fps * 100.0
    }
}

/// Computes [`FrameStats`] from frame times in milliseconds.
///
/// Non-finite and non-positive values are dropped first; `frames` counts the
/// valid ones. Returns `None` when fewer than [`MIN_FRAMES`] remain.
pub fn frame_stats(frame_ms: &[f64]) -> Option<FrameStats> {
    let mut v: Vec<f64> = frame_ms
        .iter()
        .copied()
        .filter(|x| x.is_finite() && *x > 0.0)
        .collect();
    let n = v.len();
    if n < MIN_FRAMES {
        return None;
    }
    // Descending: the slowest frames come first.
    v.sort_by(|a, b| b.total_cmp(a));

    let mean_of = |s: &[f64]| s.iter().sum::<f64>() / s.len() as f64;
    // Integer arithmetic avoids float rounding in the ceilings.
    let k1 = n.div_ceil(100).max(1);
    let k01 = n.div_ceil(1000).max(1);
    // Ascending 1-based rank ceil(0.99 * n) is descending index n - rank.
    let rank = (99 * n).div_ceil(100);

    Some(FrameStats {
        avg_fps: 1000.0 / mean_of(&v),
        low1_fps: 1000.0 / mean_of(&v[..k1]),
        low01_fps: 1000.0 / mean_of(&v[..k01]),
        p99_ms: v[n - rank],
        frames: n,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    fn series(parts: &[(usize, f64)]) -> Vec<f64> {
        parts
            .iter()
            .flat_map(|&(c, v)| std::iter::repeat_n(v, c))
            .collect()
    }

    #[test]
    fn uniform_frames() {
        let s = frame_stats(&vec![5.0; 1000]).unwrap();
        assert!(close(s.avg_fps, 200.0));
        assert!(close(s.low1_fps, 200.0));
        assert!(close(s.low01_fps, 200.0));
        assert!(close(s.p99_ms, 5.0));
        assert_eq!(s.frames, 1000);
    }

    #[test]
    fn ten_slow_frames_in_a_thousand() {
        let s = frame_stats(&series(&[(990, 5.0), (10, 50.0)])).unwrap();
        // k = 10 for 1%: mean of ten 50 ms frames = 50 -> 20 fps.
        assert!(close(s.low1_fps, 20.0));
        // Rank 990 of 1000 is still a 5 ms frame.
        assert!(close(s.p99_ms, 5.0));
        // k = 1 for 0.1%: a single 50 ms frame -> 20 fps.
        assert!(close(s.low01_fps, 20.0));
    }

    #[test]
    fn fewer_than_100_frames_is_none() {
        assert!(frame_stats(&vec![5.0; 99]).is_none());
        assert!(frame_stats(&[]).is_none());
    }

    #[test]
    fn exactly_100_frames_works() {
        let s = frame_stats(&vec![8.0; 100]).unwrap();
        assert_eq!(s.frames, 100);
        assert!(close(s.avg_fps, 125.0));
        assert!(close(s.low1_fps, 125.0));
        assert!(close(s.low01_fps, 125.0));
        assert!(close(s.p99_ms, 8.0));
    }

    #[test]
    fn invalid_values_are_dropped() {
        let good = vec![5.0; 100];
        let mut dirty = good.clone();
        dirty.extend([f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -3.0, 0.0]);
        let s = frame_stats(&dirty).unwrap();
        assert_eq!(s.frames, 100);
        assert_eq!(s, frame_stats(&good).unwrap());
    }

    #[test]
    fn too_few_valid_frames_after_dropping_is_none() {
        let mut dirty = vec![5.0; 98];
        dirty.extend([f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -3.0, 0.0]);
        assert!(frame_stats(&dirty).is_none());
    }

    #[test]
    fn negative_zero_is_dropped() {
        let mut dirty = vec![5.0; 100];
        dirty.push(-0.0);
        assert_eq!(frame_stats(&dirty).unwrap().frames, 100);
    }

    #[test]
    fn k_is_two_for_150_frames() {
        // n = 150: 1% -> ceil(1.5) = 2 slowest frames (40 and 20, mean 30);
        // 0.1% -> ceil(0.15) = 1 frame (40); p99 rank ceil(148.5) = 149.
        let s = frame_stats(&series(&[(148, 10.0), (1, 20.0), (1, 40.0)])).unwrap();
        assert!(close(s.low1_fps, 1000.0 / 30.0));
        assert!(close(s.low01_fps, 25.0));
        // Ascending: 148 x 10, then 20 at rank 149, then 40 at rank 150.
        assert!(close(s.p99_ms, 20.0));
    }

    /// n = 200: 150 x 8, 40 x 10, 6 x 20, 3 x 40, 1 x 100.
    fn uneven() -> Vec<f64> {
        series(&[(150, 8.0), (40, 10.0), (6, 20.0), (3, 40.0), (1, 100.0)])
    }

    #[test]
    fn uneven_series_matches_hand_computation() {
        // sum  = 1200 + 400 + 120 + 120 + 100 = 1940; mean = 9.7 ms
        //   avg_fps   = 1000 / 9.7 = 103.0927835...
        // 1%: k = ceil(200/100) = 2 -> slowest are 100 and 40, mean 70
        //   low1_fps  = 1000 / 70 = 14.2857142...
        // 0.1%: k = ceil(200/1000) = 1 -> 100 ms
        //   low01_fps = 10.0
        // p99: rank ceil(0.99 * 200) = 198. Ascending: ranks 1-150 are 8,
        //   151-190 are 10, 191-196 are 20, 197-199 are 40, 200 is 100.
        //   p99_ms = 40.0
        let s = frame_stats(&uneven()).unwrap();
        assert_eq!(s.frames, 200);
        assert!(close(s.avg_fps, 1000.0 / 9.7));
        assert!(close(s.low1_fps, 1000.0 / 70.0));
        assert!(close(s.low01_fps, 10.0));
        assert!(close(s.p99_ms, 40.0));
    }

    #[test]
    fn result_is_order_independent() {
        let base = uneven();
        let expected = frame_stats(&base).unwrap();

        let mut reversed = base.clone();
        reversed.reverse();
        assert_eq!(frame_stats(&reversed).unwrap(), expected);

        // Fixed permutation: index i -> (i * 7) mod 200 (7 is coprime to 200).
        let n = base.len();
        let mut shuffled = vec![0.0; n];
        for (i, v) in base.iter().enumerate() {
            shuffled[(i * 7) % n] = *v;
        }
        assert_ne!(shuffled, base);
        assert_eq!(frame_stats(&shuffled).unwrap(), expected);
    }

    #[test]
    fn low1_pct_of_compares_one_percent_lows() {
        let a = frame_stats(&vec![5.0; 100]).unwrap(); // low1 200
        let c = frame_stats(&vec![5.25; 100]).unwrap(); // low1 190.476...
        let pct = c.low1_pct_of(&a);
        assert!(close(pct, 1000.0 / 5.25 / 200.0 * 100.0));
        assert!(pct > 95.0 && pct < 96.0);
        assert!(close(a.low1_pct_of(&a), 100.0));
    }
}
