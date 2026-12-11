//! `p0und bench net`: argument parsing, and the whole flow against a fake
//! `Pinger`, a fake bufferbloat runner and a scripted confirmation reader, so
//! nothing here sends any network traffic.

use std::cell::RefCell;
use std::io::{self, Cursor};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use p0und_cli::{bench_net, bloat_grade, parse_args, usage, CliError, Command, NetBenchArgs};
use p0und_core::netstats::{BufferbloatResult, PingSummary};
use p0und_win::icmp::Pinger;

fn args(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        static N: AtomicU32 = AtomicU32::new(0);
        let p = std::env::temp_dir().join(format!(
            "p0und-net-it-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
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

// ------------------------------------------------------------- parsing

#[test]
fn bench_net_parses_with_defaults_and_flags_in_any_order() {
    let plain = Command::BenchNet {
        seconds: None,
        bufferbloat: false,
    };
    assert_eq!(parse_args(&args(&["bench", "net"])).unwrap(), plain);
    assert_eq!(
        parse_args(&args(&["bench", "net", "--seconds", "60"])).unwrap(),
        Command::BenchNet {
            seconds: Some(60),
            bufferbloat: false
        }
    );
    let want = Command::BenchNet {
        seconds: Some(10),
        bufferbloat: true,
    };
    for a in [
        ["bench", "net", "--bufferbloat", "--seconds", "10"],
        ["bench", "net", "--seconds", "10", "--bufferbloat"],
    ] {
        assert_eq!(parse_args(&args(&a)).unwrap(), want, "{a:?}");
    }
    assert_eq!(
        parse_args(&args(&["bench", "net", "--bufferbloat"])).unwrap(),
        Command::BenchNet {
            seconds: None,
            bufferbloat: true
        }
    );
    for (s, n) in [("10", 10), ("120", 120)] {
        assert_eq!(
            parse_args(&args(&["bench", "net", "--seconds", s])).unwrap(),
            Command::BenchNet {
                seconds: Some(n),
                bufferbloat: false
            }
        );
    }
}

#[test]
fn bench_net_rejects_bad_command_lines_with_usage() {
    let bad: &[&[&str]] = &[
        &["bench", "net", "--seconds", "9"],
        &["bench", "net", "--seconds", "121"],
        &["bench", "net", "--seconds", "abc"],
        &["bench", "net", "--seconds", "-5"],
        &["bench", "net", "--seconds"],
        &["bench", "net", "--seconds", "30", "--seconds", "40"],
        &["bench", "net", "--bufferbloat", "--bufferbloat"],
        &["bench", "net", "--extra"],
        &["bench", "net", "stray"],
    ];
    for a in bad {
        let e = parse_args(&args(a)).unwrap_err();
        let CliError::Usage(text) = &e else {
            panic!("args {a:?}: expected usage error, got {e:?}");
        };
        assert!(text.contains("bench net"), "args {a:?}: {text}");
        assert_eq!(e.exit_code(), 2);
    }
}

#[test]
fn usage_lists_bench_net() {
    let u = usage();
    assert!(u.contains("p0und bench net [--seconds N]"), "{u}");
    assert!(
        u.contains("p0und bench net --bufferbloat [--seconds N]"),
        "{u}"
    );
}

#[test]
fn grades_follow_the_documented_bands() {
    assert_eq!(bloat_grade(-3.0), "no bufferbloat detected");
    assert_eq!(bloat_grade(0.0), "no bufferbloat detected");
    assert_eq!(bloat_grade(4.99), "no bufferbloat detected");
    assert_eq!(bloat_grade(5.0), "mild");
    assert_eq!(bloat_grade(29.9), "mild");
    assert_eq!(
        bloat_grade(30.0),
        "significant: enable SQM/fq_codel/CAKE on the router"
    );
    assert_eq!(
        bloat_grade(100.0),
        "significant: enable SQM/fq_codel/CAKE on the router"
    );
    assert_eq!(bloat_grade(100.1), "severe: enable SQM");
}

// ---------------------------------------------------------------- flow

type PingFn = Box<dyn Fn(&str, u32) -> io::Result<Vec<Option<f64>>>>;

struct FakePinger {
    script: PingFn,
    calls: RefCell<Vec<(String, u32, u32)>>,
}

impl FakePinger {
    fn new(script: impl Fn(&str, u32) -> io::Result<Vec<Option<f64>>> + 'static) -> FakePinger {
        FakePinger {
            script: Box::new(script),
            calls: RefCell::new(Vec::new()),
        }
    }

    /// Every host answers `ms` every time.
    fn constant(ms: f64) -> FakePinger {
        FakePinger::new(move |_, n| Ok(vec![Some(ms); n as usize]))
    }
}

impl Pinger for FakePinger {
    fn ping(&self, host: &str, count: u32, interval_ms: u32) -> io::Result<Vec<Option<f64>>> {
        self.calls
            .borrow_mut()
            .push((host.to_string(), count, interval_ms));
        (self.script)(host, count)
    }
}

type BloatCall = (String, String, u32);

struct BloatFake {
    calls: RefCell<Vec<BloatCall>>,
    result: fn() -> io::Result<BufferbloatResult>,
}

fn summary(p99: f64) -> PingSummary {
    PingSummary {
        sent: 100,
        lost: 1,
        median_ms: p99 / 2.0,
        p99_ms: p99,
        jitter_ms: 1.5,
    }
}

fn bloat_ok() -> io::Result<BufferbloatResult> {
    Ok(BufferbloatResult {
        idle: summary(12.0),
        loaded: summary(52.0),
        upload_bytes: 123_456_789,
        seconds: 20,
    })
}

impl BloatFake {
    fn new(result: fn() -> io::Result<BufferbloatResult>) -> BloatFake {
        BloatFake {
            calls: RefCell::new(Vec::new()),
            result,
        }
    }
    fn run(
        &self,
        _pinger: &dyn Pinger,
        endpoint: &str,
        target: &str,
        secs: u32,
    ) -> io::Result<BufferbloatResult> {
        self.calls
            .borrow_mut()
            .push((endpoint.to_string(), target.to_string(), secs));
        (self.result)()
    }
}

struct Run {
    code: i32,
    out: String,
    err: String,
}

fn run_flow(
    pinger: &FakePinger,
    bloat: &BloatFake,
    config_dir: &Path,
    results_dir: &Path,
    seconds: Option<u32>,
    bufferbloat: bool,
    stdin: &str,
) -> Run {
    let a = NetBenchArgs {
        pinger,
        config_dir,
        results_dir,
        gateway: &|| Some("192.0.2.1".to_string()),
        seconds,
        bufferbloat,
        now_unix: 1_700_000_000,
    };
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let mut input = Cursor::new(stdin.as_bytes().to_vec());
    let code = bench_net(
        &a,
        &|p, e, t, s| bloat.run(p, e, t, s),
        &mut input,
        &mut out,
        &mut err,
    );
    Run {
        code,
        out: String::from_utf8(out).unwrap(),
        err: String::from_utf8(err).unwrap(),
    }
}

fn read_json(results: &Path) -> (PathBuf, serde_json::Value) {
    let files: Vec<_> = std::fs::read_dir(results)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(files.len(), 1, "{files:?}");
    let text = std::fs::read_to_string(&files[0]).unwrap();
    (files[0].clone(), serde_json::from_str(&text).unwrap())
}

#[test]
fn plain_run_pings_gateway_and_public_resolvers_and_writes_the_report() {
    let cfg = TempDir::new();
    let res = TempDir::new();
    let results = res.path().join("results");
    // The gateway is fast, the others slower and lossy.
    let pinger = FakePinger::new(|host, n| {
        Ok((0..n)
            .map(|i| match host {
                "192.0.2.1" => Some(1.0),
                "1.1.1.1" => Some(12.0 + (i % 2) as f64 * 2.0),
                _ => (i % 10 != 0).then_some(15.0),
            })
            .collect())
    });
    let bloat = BloatFake::new(bloat_ok);
    let r = run_flow(&pinger, &bloat, cfg.path(), &results, None, false, "");
    assert_eq!(r.code, 0, "{}", r.err);

    assert_eq!(
        *pinger.calls.borrow(),
        vec![
            ("192.0.2.1".to_string(), 50, 200),
            ("1.1.1.1".to_string(), 50, 200),
            ("8.8.8.8".to_string(), 50, 200),
        ]
    );
    assert!(bloat.calls.borrow().is_empty());

    // One plan line before the table: 3 targets x 50 pings x 0.2 s = 30 s.
    assert!(r.out.contains("3 targets"), "{}", r.out);
    assert!(r.out.contains("50 pings"), "{}", r.out);
    assert!(r.out.contains("30 s"), "{}", r.out);
    for col in ["target", "sent", "lost", "median", "p99", "jitter"] {
        assert!(r.out.contains(col), "no column {col}: {}", r.out);
    }
    let gateway_row = r.out.lines().find(|l| l.starts_with("192.0.2.1")).unwrap();
    assert!(gateway_row.contains("50"), "{gateway_row}");
    assert!(gateway_row.contains("1.0 ms"), "{gateway_row}");
    let lossy = r.out.lines().find(|l| l.starts_with("8.8.8.8")).unwrap();
    assert!(lossy.contains("15.0 ms"), "{lossy}");
    // 5 of 50 are lost on 8.8.8.8.
    assert!(lossy.split_whitespace().any(|w| w == "5"), "{lossy}");
    assert!(!r.out.to_lowercase().contains("nan"), "{}", r.out);

    let (path, json) = read_json(&results);
    assert_eq!(path.file_name().unwrap(), "net-20231114-221320Z.json");
    assert!(r.out.contains(&path.display().to_string()), "{}", r.out);
    assert_eq!(json["utc"], "20231114-221320Z");
    assert_eq!(json["unix"], 1_700_000_000u64);
    assert_eq!(json["gateway"], "192.0.2.1");
    assert_eq!(json["config"]["ping_count"], 50);
    assert_eq!(
        json["config"]["bufferbloat_endpoint"],
        "https://speed.cloudflare.com/__up"
    );
    let targets = json["targets"].as_array().unwrap();
    assert_eq!(targets.len(), 3);
    assert_eq!(targets[0]["target"], "192.0.2.1");
    assert_eq!(targets[0]["summary"]["sent"], 50);
    assert_eq!(targets[0]["summary"]["median_ms"], 1.0);
    assert_eq!(targets[2]["summary"]["lost"], 5);
    assert!(json["bufferbloat"].is_null());
}

#[test]
fn config_extras_and_ping_count_are_used() {
    let cfg = TempDir::new();
    std::fs::write(
        cfg.path().join("network.toml"),
        "targets = [\"syd.example.net\", \"8.8.8.8\"]\nping_count = 5\n",
    )
    .unwrap();
    let res = TempDir::new();
    let pinger = FakePinger::constant(9.0);
    let bloat = BloatFake::new(bloat_ok);
    let r = run_flow(&pinger, &bloat, cfg.path(), res.path(), None, false, "");
    assert_eq!(r.code, 0, "{}", r.err);
    let hosts: Vec<(String, u32)> = pinger
        .calls
        .borrow()
        .iter()
        .map(|(h, n, i)| {
            assert_eq!(*i, 200);
            (h.clone(), *n)
        })
        .collect();
    assert_eq!(
        hosts,
        vec![
            ("192.0.2.1".to_string(), 5),
            ("1.1.1.1".to_string(), 5),
            ("8.8.8.8".to_string(), 5),
            ("syd.example.net".to_string(), 5),
        ]
    );
    assert!(r.out.contains("4 targets"), "{}", r.out);
}

#[test]
fn invalid_config_exits_1_before_sending_anything() {
    for bad in [
        "targets = [unterminated\n",
        "targets = [\"https://evil.example\"]\n",
        "targets = [\"has space\"]\n",
    ] {
        let cfg = TempDir::new();
        std::fs::write(cfg.path().join("network.toml"), bad).unwrap();
        let res = TempDir::new();
        let results = res.path().join("results");
        let pinger = FakePinger::constant(1.0);
        let bloat = BloatFake::new(bloat_ok);
        let r = run_flow(&pinger, &bloat, cfg.path(), &results, None, true, "yes\n");
        assert_eq!(r.code, 1, "{bad}");
        assert!(r.err.contains("network.toml"), "{bad}: {}", r.err);
        assert!(pinger.calls.borrow().is_empty());
        assert!(bloat.calls.borrow().is_empty());
        assert!(!results.exists(), "nothing may be written");
    }
}

#[test]
fn unreachable_target_is_reported_and_the_rest_continue() {
    let cfg = TempDir::new();
    let res = TempDir::new();
    let pinger = FakePinger::new(|host, n| {
        if host == "8.8.8.8" {
            Err(io::Error::other("cannot resolve 8.8.8.8: boom"))
        } else {
            Ok(vec![Some(3.0); n as usize])
        }
    });
    let bloat = BloatFake::new(bloat_ok);
    let r = run_flow(&pinger, &bloat, cfg.path(), res.path(), None, false, "");
    assert_eq!(r.code, 0, "{}", r.err);
    let row = r.out.lines().find(|l| l.starts_with("8.8.8.8")).unwrap();
    assert!(row.contains("error") && row.contains("boom"), "{row}");
    let (_, json) = read_json(res.path());
    assert_eq!(json["targets"][2]["error"], "cannot resolve 8.8.8.8: boom");
    assert!(json["targets"][2]["summary"].is_null());
}

#[test]
fn every_target_failing_is_exit_1() {
    let cfg = TempDir::new();
    let res = TempDir::new();
    let pinger = FakePinger::new(|_, _| Err(io::Error::other("no network")));
    let bloat = BloatFake::new(bloat_ok);
    let r = run_flow(&pinger, &bloat, cfg.path(), res.path(), None, false, "");
    assert_eq!(r.code, 1);
    assert!(r.err.contains("no network") || r.out.contains("no network"));
}

#[test]
fn bufferbloat_without_yes_sends_nothing() {
    for answer in ["no\n", "y\n", "YES\n", "yes please\n", "\n", ""] {
        let cfg = TempDir::new();
        let res = TempDir::new();
        let results = res.path().join("results");
        let pinger = FakePinger::constant(1.0);
        let bloat = BloatFake::new(bloat_ok);
        let r = run_flow(
            &pinger,
            &bloat,
            cfg.path(),
            &results,
            Some(20),
            true,
            answer,
        );
        assert_eq!(r.code, 1, "answer {answer:?}");
        assert!(
            r.out.contains(
                "This sends zero-filled upload traffic to https://speed.cloudflare.com/__up \
                 for 20 seconds. Continue? (type yes)"
            ),
            "{}",
            r.out
        );
        assert!(pinger.calls.borrow().is_empty(), "answer {answer:?}");
        assert!(bloat.calls.borrow().is_empty(), "answer {answer:?}");
        assert!(!results.exists(), "answer {answer:?}");
        assert!(r.err.contains("aborted"), "{}", r.err);
    }
}

#[test]
fn bufferbloat_with_yes_runs_and_reports() {
    let cfg = TempDir::new();
    std::fs::write(
        cfg.path().join("network.toml"),
        "bufferbloat_endpoint = \"http://upload.example.net/up\"\n\
         bufferbloat_target = \"9.9.9.9\"\nping_count = 5\n",
    )
    .unwrap();
    let res = TempDir::new();
    let pinger = FakePinger::constant(2.0);
    let bloat = BloatFake::new(bloat_ok);
    let r = run_flow(
        &pinger,
        &bloat,
        cfg.path(),
        res.path(),
        Some(20),
        true,
        "yes\n",
    );
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(
        *bloat.calls.borrow(),
        vec![(
            "http://upload.example.net/up".to_string(),
            "9.9.9.9".to_string(),
            20
        )]
    );
    assert!(
        r.out
            .contains("zero-filled upload traffic to http://upload.example.net/up for 20 seconds"),
        "{}",
        r.out
    );
    // idle 12 ms vs loaded 52 ms p99: 40 ms of bloat.
    assert!(r.out.contains("idle p99: 12.0 ms"), "{}", r.out);
    assert!(r.out.contains("loaded p99: 52.0 ms"), "{}", r.out);
    assert!(r.out.contains("bufferbloat: +40.0 ms"), "{}", r.out);
    assert!(
        r.out
            .contains("significant: enable SQM/fq_codel/CAKE on the router"),
        "{}",
        r.out
    );
    let (_, json) = read_json(res.path());
    let b = &json["bufferbloat"];
    assert_eq!(b["idle"]["p99_ms"], 12.0);
    assert_eq!(b["loaded"]["p99_ms"], 52.0);
    assert_eq!(b["upload_bytes"], 123_456_789u64);
    assert_eq!(b["bloat_ms"], 40.0);
    assert_eq!(
        b["grade"],
        "significant: enable SQM/fq_codel/CAKE on the router"
    );
    assert_eq!(b["target"], "9.9.9.9");
    assert_eq!(b["endpoint"], "http://upload.example.net/up");
}

#[test]
fn bufferbloat_failure_is_exit_1_but_the_probe_report_is_kept() {
    let cfg = TempDir::new();
    let res = TempDir::new();
    let pinger = FakePinger::constant(2.0);
    let bloat = BloatFake::new(|| {
        Err(io::Error::other(
            "the upload test could not start: cannot connect to host:443",
        ))
    });
    let r = run_flow(
        &pinger,
        &bloat,
        cfg.path(),
        res.path(),
        Some(20),
        true,
        "yes\n",
    );
    assert_eq!(r.code, 1);
    assert!(r.err.contains("cannot connect"), "{}", r.err);
    let (_, json) = read_json(res.path());
    assert_eq!(json["targets"].as_array().unwrap().len(), 3);
    assert!(json["bufferbloat"].is_null());
    assert!(json["bufferbloat_error"]
        .as_str()
        .unwrap()
        .contains("cannot connect"));
}

#[test]
fn seconds_sets_pings_per_target_and_overrides_the_file() {
    let cfg = TempDir::new();
    std::fs::write(cfg.path().join("network.toml"), "ping_count = 7\n").unwrap();
    // (--seconds, expected pings per target at 5 per second, clamped to 1000)
    for (seconds, want) in [(None, 7), (Some(10), 50), (Some(30), 150), (Some(120), 600)] {
        let res = TempDir::new();
        let pinger = FakePinger::constant(2.0);
        let bloat = BloatFake::new(bloat_ok);
        let r = run_flow(&pinger, &bloat, cfg.path(), res.path(), seconds, false, "");
        assert_eq!(r.code, 0, "{}", r.err);
        let counts: Vec<u32> = pinger.calls.borrow().iter().map(|c| c.1).collect();
        assert_eq!(counts, vec![want; 3], "--seconds {seconds:?}");
        let (_, json) = read_json(res.path());
        assert_eq!(json["pings_per_target"], want);
    }
}

#[test]
fn plan_line_shows_the_total_runtime_including_bufferbloat_phases() {
    let cfg = TempDir::new();
    let res = TempDir::new();
    let pinger = FakePinger::constant(2.0);
    let bloat = BloatFake::new(bloat_ok);
    // --seconds 20: 100 pings x 3 targets x 0.2 s = 60 s, plus 10 s idle
    // and 20 s loaded = 90 s.
    let r = run_flow(
        &pinger,
        &bloat,
        cfg.path(),
        res.path(),
        Some(20),
        true,
        "yes\n",
    );
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(r.out.contains("3 targets x 100 pings"), "{}", r.out);
    assert!(r.out.contains("60 s"), "{}", r.out);
    assert!(r.out.contains("10 s idle + 20 s under load"), "{}", r.out);
    assert!(r.out.contains("total about 90 s"), "{}", r.out);

    // Without --seconds: the file's 50 pings, and a 30 s load phase.
    let res2 = TempDir::new();
    let pinger2 = FakePinger::constant(2.0);
    let bloat2 = BloatFake::new(bloat_ok);
    let r2 = run_flow(
        &pinger2,
        &bloat2,
        cfg.path(),
        res2.path(),
        None,
        true,
        "yes\n",
    );
    assert_eq!(r2.code, 0, "{}", r2.err);
    assert!(
        r2.out.contains("for 30 seconds. Continue? (type yes)"),
        "{}",
        r2.out
    );
    assert!(r2.out.contains("total about 70 s"), "{}", r2.out);
    assert_eq!(bloat2.calls.borrow()[0].2, 30);
}
