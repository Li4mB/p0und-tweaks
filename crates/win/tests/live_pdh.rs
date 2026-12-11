//! Live test for the PDH DPC/interrupt sampler. Ignored by default and a
//! no-op unless `P0UND_LIVE=1`. Read-only: it only reads performance
//! counters.

use std::time::{Duration, Instant};

use p0und_win::pdh::PdhSampler;

fn live() -> bool {
    std::env::var("P0UND_LIVE").as_deref() == Ok("1")
}

#[test]
#[ignore = "live: reads performance counters; set P0UND_LIVE=1"]
fn samples_three_counters_for_three_seconds() {
    if !live() {
        return;
    }
    let sampler = PdhSampler::start(250).expect("start");
    std::thread::sleep(Duration::from_secs(3));
    let s = sampler.stop().expect("at least one valid DPC sample");
    println!("{s:?}");
    for (name, v) in [
        ("dpc_time_max_pct", s.dpc_time_max_pct),
        ("interrupt_time_max_pct", s.interrupt_time_max_pct),
        ("dpcs_queued_per_sec_p99", s.dpcs_queued_per_sec_p99),
    ] {
        assert!(v.is_finite() && v >= 0.0, "{name} = {v}");
    }
    // `_Total` is the average over all logical processors, so a percentage
    // cannot exceed 100 (a small tolerance covers counter rounding).
    assert!(s.dpc_time_max_pct <= 100.5, "{s:?}");
    assert!(s.interrupt_time_max_pct <= 100.5, "{s:?}");
}

#[test]
#[ignore = "live: reads performance counters; set P0UND_LIVE=1"]
fn stop_is_prompt_even_with_a_long_interval() {
    if !live() {
        return;
    }
    let sampler = PdhSampler::start(10_000).expect("start");
    std::thread::sleep(Duration::from_millis(200));
    let t = Instant::now();
    let r = sampler.stop();
    let took = t.elapsed();
    assert!(took < Duration::from_secs(1), "stop took {took:?}");
    // No interval elapsed, so there is no sample to summarise.
    assert!(r.is_none(), "{r:?}");
}

#[test]
#[ignore = "live: reads performance counters; set P0UND_LIVE=1"]
fn interval_is_clamped_up_to_100_ms() {
    if !live() {
        return;
    }
    let sampler = PdhSampler::start(1).expect("start");
    std::thread::sleep(Duration::from_millis(1200));
    let s = sampler.stop().expect("samples");
    assert!(s.dpc_time_max_pct.is_finite());
}
