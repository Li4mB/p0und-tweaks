//! `p0und bench net`: ping probe and the opt-in bufferbloat test.
//!
//! [`bench_net`] is the testable flow. It takes the [`Pinger`], the gateway
//! provider, the bufferbloat runner and the confirmation reader as
//! parameters, so tests run it without any network traffic.
//! [`bench_net_command`] is the real wiring: ICMP pings, the routing-table
//! gateway, the WinHTTP uploader and stdin.
//!
//! Network use, in full: ICMP echoes to the gateway, `1.1.1.1`, `8.8.8.8`
//! and the hosts in `network.toml`; and, only after the user types `yes`
//! for `--bufferbloat`, zero-filled upload traffic to the configured
//! endpoint. Nothing else is sent anywhere.

use std::io::{self, BufRead, Write};
use std::path::Path;

use p0und_core::bench::utc_stamp;
use p0und_core::netcfg::{redact_url, NetworkConfig, PING_COUNT_RANGE};
use p0und_core::netstats::{bloat_ms, summarize, BufferbloatResult, PingSummary};
use p0und_win::bloat::bufferbloat_test;
use p0und_win::icmp::{default_gateway, IcmpPinger, Pinger};
use p0und_win::paths::{app_data_dir, local_data_dir};

/// Gap between pings in the plain probe.
const PROBE_INTERVAL_MS: u32 = 200;
/// Pings per second at that gap.
const PINGS_PER_SECOND: u32 = 1000 / PROBE_INTERVAL_MS;
/// Load-phase length when `--seconds` is not given.
const DEFAULT_LOAD_SECONDS: u32 = 30;
/// The idle phase of the bufferbloat test is at most this long (seconds).
const IDLE_SECONDS: u32 = p0und_win::bloat::IDLE_SECONDS;

/// Runs the bufferbloat test: pinger, endpoint, target, seconds.
pub type BloatRunner<'a> =
    &'a dyn Fn(&dyn Pinger, &str, &str, u32) -> io::Result<BufferbloatResult>;

/// What [`bench_net`] needs besides the runner and the reader.
pub struct NetBenchArgs<'a> {
    pub pinger: &'a dyn Pinger,
    /// Folder holding `network.toml` (`%APPDATA%\p0und`).
    pub config_dir: &'a Path,
    /// Folder for the JSON report (`%LOCALAPPDATA%\p0und\results`).
    pub results_dir: &'a Path,
    /// Looks up the default gateway; called once, after the config loads.
    pub gateway: &'a dyn Fn() -> Option<String>,
    /// `--seconds`: when given, sets the pings per target to `seconds * 5`
    /// (overriding `ping_count` from the file) and the length of the
    /// bufferbloat load phase; otherwise the file's `ping_count` and a
    /// 30 s load phase apply.
    pub seconds: Option<u32>,
    pub bufferbloat: bool,
    pub now_unix: u64,
}

/// Plain-language reading of the extra latency under load (`bloat_ms`).
pub fn bloat_grade(ms: f64) -> &'static str {
    if ms < 5.0 {
        "no bufferbloat detected"
    } else if ms < 30.0 {
        "mild"
    } else if ms <= 100.0 {
        "significant: enable SQM/fq_codel/CAKE on the router"
    } else {
        "severe: enable SQM"
    }
}

/// One table row's worth of result for one target.
struct TargetResult {
    target: String,
    outcome: Result<PingSummary, String>,
}

fn ms_text(summary: &PingSummary, v: f64) -> String {
    if summary.sent == summary.lost {
        "n/a".to_string()
    } else {
        format!("{v:.1} ms")
    }
}

fn print_table(out: &mut dyn Write, rows: &[TargetResult]) {
    let width = rows
        .iter()
        .map(|r| r.target.len())
        .max()
        .unwrap_or(0)
        .max("target".len());
    let _ = writeln!(
        out,
        "{:<width$}  {:>5}  {:>5}  {:>10}  {:>10}  {:>10}",
        "target", "sent", "lost", "median", "p99", "jitter"
    );
    for r in rows {
        match &r.outcome {
            Ok(s) => {
                let _ = writeln!(
                    out,
                    "{:<width$}  {:>5}  {:>5}  {:>10}  {:>10}  {:>10}",
                    r.target,
                    s.sent,
                    s.lost,
                    ms_text(s, s.median_ms),
                    ms_text(s, s.p99_ms),
                    ms_text(s, s.jitter_ms),
                );
            }
            Err(e) => {
                let _ = writeln!(out, "{:<width$}  error: {e}", r.target);
            }
        }
    }
}

fn write_report(
    results_dir: &Path,
    stamp: &str,
    value: &serde_json::Value,
) -> Result<std::path::PathBuf, String> {
    std::fs::create_dir_all(results_dir)
        .map_err(|e| format!("cannot create {}: {e}", results_dir.display()))?;
    let path = results_dir.join(format!("net-{stamp}.json"));
    let text = serde_json::to_string_pretty(value).map_err(|e| e.to_string())?;
    std::fs::write(&path, text).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    Ok(path)
}

/// `p0und bench net`; returns the exit code (0 done, 1 failure or abort).
///
/// Order: the config is loaded (an invalid file is an error before anything
/// is sent); with `bufferbloat`, what will be sent is printed and one line
/// is read from `input`, and anything but `yes` aborts with nothing sent;
/// then each target is pinged in turn, the table is printed and the JSON
/// report written; finally the bufferbloat test runs and its result is
/// printed and added to the report. The exit code is 1 when every target
/// failed or the bufferbloat test failed (the probe report is still kept).
pub fn bench_net(
    a: &NetBenchArgs<'_>,
    bloat: BloatRunner<'_>,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let cfg = match NetworkConfig::load(a.config_dir) {
        Ok(c) => c,
        Err(e) => {
            let _ = writeln!(err, "p0und: network settings: {e}");
            return 1;
        }
    };
    bench_net_with_config(a, cfg, bloat, input, out, err)
}

/// [`bench_net`] with the settings given instead of read from
/// `a.config_dir`. The window uses this so the probe runs with exactly the
/// settings the user agreed to, with no second read of the file in between.
pub fn bench_net_with_config(
    a: &NetBenchArgs<'_>,
    cfg: NetworkConfig,
    bloat: BloatRunner<'_>,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let load_secs = a.seconds.unwrap_or(DEFAULT_LOAD_SECONDS);
    let pings = match a.seconds {
        Some(s) => (s * PINGS_PER_SECOND).clamp(*PING_COUNT_RANGE.start(), *PING_COUNT_RANGE.end()),
        None => cfg.ping_count,
    };
    // Validation already rejects user info; redacting is defence in depth so
    // credentials can never reach the screen or the report.
    let endpoint_shown = redact_url(&cfg.bufferbloat_endpoint);
    let mut cfg_shown = cfg.clone();
    cfg_shown.bufferbloat_endpoint = endpoint_shown.clone();

    if a.bufferbloat {
        let _ = writeln!(
            out,
            "This sends zero-filled upload traffic to {endpoint_shown} for {load_secs} seconds. \
             Continue? (type yes)",
        );
        let _ = out.flush();
        let mut line = String::new();
        let answer = input.read_line(&mut line).map(|_| line.trim().to_string());
        if !matches!(answer.as_deref(), Ok("yes")) {
            let _ = writeln!(err, "p0und: aborted: nothing was sent.");
            return 1;
        }
    }

    let gateway = (a.gateway)();
    let targets = cfg.effective_targets(gateway.clone());
    let probe_s = (targets.len() as f64 * f64::from(pings) * f64::from(PROBE_INTERVAL_MS) / 1000.0)
        .ceil() as u64;
    let idle_s = u64::from(load_secs.min(IDLE_SECONDS));
    let mut plan = format!(
        "bench net: {} targets x {pings} pings at {PROBE_INTERVAL_MS} ms = about {probe_s} s",
        targets.len(),
    );
    if a.bufferbloat {
        plan.push_str(&format!(
            "; bufferbloat adds {idle_s} s idle + {load_secs} s under load; total about {} s",
            probe_s + idle_s + u64::from(load_secs)
        ));
    }
    let _ = writeln!(out, "{plan} (more if replies are lost)");
    let _ = out.flush();

    let mut rows = Vec::with_capacity(targets.len());
    for t in &targets {
        let outcome = a
            .pinger
            .ping(t, pings, PROBE_INTERVAL_MS)
            .map(|rtts| summarize(&rtts))
            .map_err(|e| e.to_string());
        rows.push(TargetResult {
            target: t.clone(),
            outcome,
        });
    }
    print_table(out, &rows);
    let all_failed = rows.iter().all(|r| r.outcome.is_err());
    if all_failed {
        let _ = writeln!(
            err,
            "p0und: no target could be pinged (is the network connected?)"
        );
    }

    let mut code = i32::from(all_failed);
    let mut bloat_json = serde_json::Value::Null;
    let mut bloat_error = None;
    if a.bufferbloat {
        let _ = writeln!(
            out,
            "\nbufferbloat: pinging {} idle, then while uploading for {load_secs} s ...",
            cfg.bufferbloat_target
        );
        let _ = out.flush();
        match bloat(
            a.pinger,
            &cfg.bufferbloat_endpoint,
            &cfg.bufferbloat_target,
            load_secs,
        ) {
            Ok(r) => {
                let ms = bloat_ms(&r);
                let grade = bloat_grade(ms);
                let _ = writeln!(
                    out,
                    "idle p99: {:.1} ms (lost {} of {})\n\
                     loaded p99: {:.1} ms (lost {} of {})\n\
                     uploaded: {} bytes\n\
                     bufferbloat: {ms:+.1} ms: {grade}",
                    r.idle.p99_ms,
                    r.idle.lost,
                    r.idle.sent,
                    r.loaded.p99_ms,
                    r.loaded.lost,
                    r.loaded.sent,
                    r.upload_bytes,
                );
                bloat_json = serde_json::json!({
                    "endpoint": endpoint_shown,
                    "target": cfg.bufferbloat_target,
                    "idle": r.idle,
                    "loaded": r.loaded,
                    "upload_bytes": r.upload_bytes,
                    "seconds": r.seconds,
                    "bloat_ms": ms,
                    "grade": grade,
                });
            }
            Err(e) => {
                let _ = writeln!(err, "p0und: the bufferbloat test failed: {e}");
                bloat_error = Some(e.to_string());
                code = 1;
            }
        }
    }

    let stamp = format!("{}Z", utc_stamp(a.now_unix));
    let report = serde_json::json!({
        "utc": stamp,
        "unix": a.now_unix,
        "gateway": gateway,
        "config": cfg_shown,
        "pings_per_target": pings,
        "targets": rows.iter().map(|r| match &r.outcome {
            Ok(s) => serde_json::json!({"target": r.target, "summary": s, "error": null}),
            Err(e) => serde_json::json!({"target": r.target, "summary": null, "error": e}),
        }).collect::<Vec<_>>(),
        "bufferbloat": bloat_json,
        "bufferbloat_error": bloat_error,
    });
    match write_report(a.results_dir, &stamp, &report) {
        Ok(path) => {
            let _ = writeln!(out, "\nreport: {}", path.display());
        }
        Err(m) => {
            let _ = writeln!(err, "p0und: {m}");
            code = 1;
        }
    }
    code
}

/// Real `p0und bench net`; returns the exit code.
pub fn bench_net_command(
    seconds: Option<u32>,
    bufferbloat: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let (config_dir, local) = match (app_data_dir(), local_data_dir()) {
        (Ok(a), Ok(l)) => (a, l),
        (Err(e), _) | (_, Err(e)) => {
            let _ = writeln!(err, "p0und: cannot find the data folder: {e}");
            return 1;
        }
    };
    let results_dir = local.join("results");
    let now_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let args = NetBenchArgs {
        pinger: &IcmpPinger,
        config_dir: &config_dir,
        results_dir: &results_dir,
        gateway: &default_gateway,
        seconds,
        bufferbloat,
        now_unix,
    };
    let stdin = io::stdin();
    let mut input = stdin.lock();
    bench_net(&args, &bufferbloat_test, &mut input, out, err)
}
