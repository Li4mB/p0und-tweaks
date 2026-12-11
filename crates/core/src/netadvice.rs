//! Plain-text advice from network measurements and the network driver date.
//!
//! Informational only: nothing here changes the router, the adapter or the
//! driver. Both functions are pure and never panic.

use crate::hw::{add_months, parse_bios_date};
use crate::netstats::{bloat_ms, BufferbloatResult, PingSummary};

/// Extra latency under load (loaded p99 minus idle p99, ms) above which the
/// router gets advice. Strictly greater: exactly 30 ms earns nothing.
pub const BLOAT_ADVICE_MS: f64 = 30.0;

/// A driver dated more than this many months before today earns a note.
pub const DRIVER_MAX_AGE_MONTHS: i32 = 18;

/// A ping run is usable when probes were sent, at least one came back, and
/// the p99 is a finite non-negative number.
fn usable(p: &PingSummary) -> bool {
    p.sent > 0 && p.lost < p.sent && p.p99_ms.is_finite() && p.p99_ms >= 0.0
}

/// Advice from a bufferbloat result. Empty unless the loaded p99 exceeds the
/// idle p99 by MORE than [`BLOAT_ADVICE_MS`]; also empty when either run has
/// no usable numbers (nothing sent, everything lost, NaN or infinite).
pub fn router_guidance(b: &BufferbloatResult) -> Vec<String> {
    if !usable(&b.idle) || !usable(&b.loaded) {
        return Vec::new();
    }
    let extra = bloat_ms(b);
    if !extra.is_finite() || extra <= BLOAT_ADVICE_MS {
        return Vec::new();
    }
    vec![format!(
        "Latency under load is {:.0} ms higher than when idle (99th percentile {:.0} ms idle, {:.0} ms while uploading for {} s). That points to bufferbloat: the router's queue fills up when the upload is busy. You said your router supports SQM, so turn on SQM (CAKE if it offers a choice) and set its upload and download rates a little below your real line speeds, then run the test again. This is informational: the app does not change your router.",
        extra, b.idle.p99_ms, b.loaded.p99_ms, b.seconds
    )]
}

/// The first date-looking token of a driver date as Windows prints it: cut at
/// the first whitespace or `T` (so a trailing time of day is ignored).
fn date_token(text: &str) -> &str {
    let t = text.trim();
    let end = t
        .find(|c: char| c.is_whitespace() || c == 'T')
        .unwrap_or(t.len());
    &t[..end]
}

/// Keep printable ASCII only, at most 80 characters, so odd adapter text
/// cannot put control characters into a message.
fn clean_label(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii() && !c.is_control())
        .take(80)
        .collect::<String>()
        .trim()
        .to_string()
}

/// A note when the network driver is dated more than
/// [`DRIVER_MAX_AGE_MONTHS`] months before `today` (year, month, day). Accepts
/// `YYYY-MM-DD`, `YYYYMMDD` and `M/D/YYYY`, optionally followed by a time of
/// day. `None` when the date is newer, in the future or cannot be parsed.
///
/// `today` is a parameter so the function stays pure.
pub fn driver_advice(nic: &str, driver_date: &str, today: (i32, u32, u32)) -> Option<String> {
    let date = parse_bios_date(date_token(driver_date))?;
    if today <= add_months(date, DRIVER_MAX_AGE_MONTHS) {
        return None;
    }
    Some(format!(
        "The network driver for {} is dated {} (more than {} months old): look for a newer driver on the adapter maker's or motherboard maker's site, read its release notes, and note your current version so you can go back. This app never installs drivers.",
        clean_label(nic),
        date_token(driver_date),
        DRIVER_MAX_AGE_MONTHS
    ))
}
