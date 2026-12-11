//! IPC protocol: line-delimited JSON encode/decode and request validation.

use std::time::{Duration, Instant};

use p0und_core::devmode::{DevLimits, PriorityClass};
use p0und_core::game::Game;
use p0und_core::ipc::{
    decode, decode_request, encode, BenchSpec, Capabilities, DevModeConfig, IpcError, Request,
    Response, StatusInfo, MAX_LINE_BYTES,
};
use p0und_core::session::Profile;
use serde_json::json;

fn bench(label: &str, seconds: u32) -> BenchSpec {
    BenchSpec {
        game: Game::Valorant,
        label: label.to_string(),
        seconds,
    }
}

fn all_requests() -> Vec<Request> {
    let mut profile = Profile::new(Game::Fortnite);
    profile.tweak_ids = vec!["timer.res".to_string(), "net_nagle-off".to_string()];
    profile.vibrance_percent = Some(80);
    profile.stretch = Some("1440x1080".to_string());
    profile.dev_mode = true;
    vec![
        Request::Status,
        Request::RevertAll,
        Request::SetVibrance {
            game: Game::Valorant,
            percent: 75,
        },
        Request::PreviewVibrance { percent: 100 },
        Request::SetProfile(profile),
        Request::ApplyStretch {
            game: Game::Fortnite,
            preset: "1440x1080".to_string(),
        },
        Request::ApplyTweakTest {
            tweak_id: "timer.res".to_string(),
            game: Game::Fortnite,
        },
        Request::RevertTweakTest {
            tweak_id: "timer.res".to_string(),
        },
        Request::ApplyStandingTweak {
            tweak_id: "nic.eee".to_string(),
        },
        Request::RevertStandingTweak {
            tweak_id: "nic.eee".to_string(),
        },
        Request::StartBench(bench("baseline-1", 60)),
        Request::GetDevMode,
        Request::SetDevMode(DevModeConfig {
            roots: vec!["cursor.exe".to_string()],
            extra_images: vec!["node.exe".to_string(), "Git.exe".to_string()],
            exclude_images: vec!["obs64.exe".to_string()],
            limits: DevLimits {
                affinity_mask: 0x0F00,
                priority: PriorityClass::Idle,
                cpu_cap_percent: Some(40),
                net_cap_bytes_per_sec: Some(250_000),
                io_priority_low: false,
                memory_priority_low: true,
            },
            enabled: true,
        }),
    ]
}

fn all_responses() -> Vec<Response> {
    vec![
        Response::Ok,
        Response::Error("something\nfailed".to_string()),
        Response::Status(StatusInfo {
            agent_version: "0.1.0".to_string(),
            active_game: Some(Game::Valorant),
            pending_entries: 3,
            elevated: true,
            adapter_guid: Some("{AAAA}".to_string()),
            active_scheme: Some("381b4222-f694-41f0-9685-ff5bb260df2e".to_string()),
            capabilities: Capabilities {
                bench_tweak: true,
                standing_apply: true,
                stretch: true,
                vibrance: false,
                dev_mode: true,
            },
            test_tweak: Some("timer.res".to_string()),
            armed_stretch: Some(Game::Fortnite),
            hardware_ready: false,
            hardware_error: Some("query failed".to_string()),
            last_error: Some("revert all: 1 failed".to_string()),
            idle_mode: "polling".to_string(),
            idle_over_budget: true,
            active_tweaks: Vec::new(),
            added_games: Vec::new(),
        }),
        Response::Status(StatusInfo {
            agent_version: "0.1.0".to_string(),
            active_game: None,
            pending_entries: 0,
            ..Default::default()
        }),
        Response::Json(json!({"a": [1, 2, 3], "b": null})),
    ]
}

#[test]
fn every_request_round_trips() {
    let reqs = all_requests();
    assert_eq!(reqs.len(), 13, "one example per variant");
    for r in reqs {
        let line = encode(&r);
        assert!(!line.contains('\n'), "{line}");
        let back: Request = decode(&line).unwrap();
        assert_eq!(back, r, "{line}");
        assert_eq!(decode_request(&line).unwrap(), r, "{line}");
    }
}

#[test]
fn every_response_round_trips() {
    for r in all_responses() {
        let line = encode(&r);
        assert!(!line.contains('\n'), "{line}");
        let back: Response = decode(&line).unwrap();
        assert_eq!(back, r, "{line}");
    }
}

#[test]
fn encoding_is_readable_adjacent_tagging() {
    assert_eq!(encode(&Request::Status), r#"{"type":"Status"}"#);
    assert_eq!(
        encode(&Request::PreviewVibrance { percent: 5 }),
        r#"{"type":"PreviewVibrance","data":{"percent":5}}"#
    );
}

#[test]
fn encode_never_contains_raw_newline() {
    let r = Response::Error("line1\nline2\r\nline3".to_string());
    let line = encode(&r);
    assert!(!line.contains('\n') && !line.contains('\r'), "{line}");
    assert_eq!(decode::<Response>(&line).unwrap(), r);
}

#[test]
fn trailing_newline_and_crlf_are_stripped() {
    let line = encode(&Request::RevertAll);
    assert_eq!(
        decode::<Request>(&format!("{line}\n")).unwrap(),
        Request::RevertAll
    );
    assert_eq!(
        decode::<Request>(&format!("{line}\r\n")).unwrap(),
        Request::RevertAll
    );
}

#[test]
fn malformed_input_is_err_not_panic() {
    for bad in [
        "",
        "\n",
        "\r\n",
        "{",
        "not json",
        "null",
        "[]",
        r#"{"type":"NoSuchVariant"}"#,
        r#"{"type":"SetVibrance","data":{"game":"fortnite"}}"#,
        r#"{"type":"SetVibrance","data":{"game":"fortnite","percent":300}}"#,
        r#"{"type":"Status"} garbage"#,
        r#"{"type":"Status"}{"type":"Status"}"#,
        "\u{0}",
    ] {
        match decode::<Request>(bad) {
            Err(IpcError::Malformed(_)) => {}
            other => panic!("{bad:?} -> {other:?}"),
        }
        assert!(decode_request(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn over_long_line_is_rejected_before_parsing() {
    // Not valid JSON: if it were parsed, the error would be Malformed.
    let line = "x".repeat(MAX_LINE_BYTES + 1);
    let t = Instant::now();
    match decode::<Request>(&line) {
        Err(IpcError::TooLong(n)) => assert_eq!(n, MAX_LINE_BYTES + 1),
        other => panic!("{other:?}"),
    }
    assert!(
        t.elapsed() < Duration::from_millis(200),
        "{:?}",
        t.elapsed()
    );
    assert!(matches!(decode_request(&line), Err(IpcError::TooLong(_))));
}

#[test]
fn line_of_exactly_max_bytes_is_not_rejected_for_length() {
    // Valid JSON padded with trailing spaces to exactly MAX_LINE_BYTES.
    let base = encode(&Request::Status);
    let line = format!("{base}{}", " ".repeat(MAX_LINE_BYTES - base.len()));
    assert_eq!(line.len(), MAX_LINE_BYTES);
    assert_eq!(decode::<Request>(&line).unwrap(), Request::Status);
}

// ---- validation ----

fn valid(r: Request) {
    assert!(r.validate().is_ok(), "{r:?}");
    assert_eq!(decode_request(&encode(&r)).unwrap(), r);
}

fn invalid(r: Request) {
    match r.validate() {
        Err(IpcError::Invalid(_)) => {}
        other => panic!("{r:?} -> {other:?}"),
    }
    assert!(
        matches!(decode_request(&encode(&r)), Err(IpcError::Invalid(_))),
        "{r:?}"
    );
}

#[test]
fn vibrance_percent_at_most_100() {
    for p in [0, 50, 100] {
        valid(Request::SetVibrance {
            game: Game::Fortnite,
            percent: p,
        });
        valid(Request::PreviewVibrance { percent: p });
    }
    for p in [101, 255] {
        invalid(Request::SetVibrance {
            game: Game::Fortnite,
            percent: p,
        });
        invalid(Request::PreviewVibrance { percent: p });
    }
}

fn stretch(preset: &str) -> Request {
    Request::ApplyStretch {
        game: Game::Fortnite,
        preset: preset.to_string(),
    }
}

#[test]
fn stretch_preset_rules() {
    for ok in ["1440x1080", "a", "A_b-9", &"p".repeat(64)] {
        valid(stretch(ok));
    }
    for bad in [
        "",
        "1440.1080",
        "../x",
        "a/b",
        r"a\b",
        "a b",
        "é",
        &"p".repeat(65),
    ] {
        invalid(stretch(bad));
    }
}

fn apply_test(id: &str) -> Request {
    Request::ApplyTweakTest {
        tweak_id: id.to_string(),
        game: Game::Valorant,
    }
}

fn revert_test(id: &str) -> Request {
    Request::RevertTweakTest {
        tweak_id: id.to_string(),
    }
}

#[test]
fn tweak_id_rules() {
    fn apply_standing(id: &str) -> Request {
        Request::ApplyStandingTweak {
            tweak_id: id.to_string(),
        }
    }
    fn revert_standing(id: &str) -> Request {
        Request::RevertStandingTweak {
            tweak_id: id.to_string(),
        }
    }
    for make in [apply_test, revert_test, apply_standing, revert_standing] {
        for ok in ["timer.res", "net_nagle-off", "X", &"t".repeat(128)] {
            valid(make(ok));
        }
        for bad in ["", "a/b", r"a\b", "a b", "a:b", "ü", &"t".repeat(129)] {
            invalid(make(bad));
        }
    }
}

#[test]
fn old_run_tweak_test_request_is_gone() {
    let line = r#"{"type":"RunTweakTest","data":{"tweak_id":"x","game":"fortnite"}}"#;
    assert!(decode_request(line).is_err());
}

#[test]
fn bench_label_rules() {
    for ok in [
        "baseline",
        "run.2",
        "a_b-c",
        "v1.2.3",
        "console",
        &"l".repeat(64),
    ] {
        valid(Request::StartBench(bench(ok, 60)));
    }
    for bad in [
        "",
        ".",
        "..",
        "../x",
        "a/b",
        r"a\b",
        r"..\x",
        "a b",
        "C:x",
        "...",
        "a.",
        ".a",
        "...x",
        "nul",
        "NUL.txt",
        "Con",
        "COM1.x",
        "lpt9",
        &"l".repeat(65),
    ] {
        invalid(Request::StartBench(bench(bad, 60)));
    }
}

#[test]
fn bench_seconds_in_10_to_600() {
    for ok in [10, 60, 600] {
        valid(Request::StartBench(bench("x", ok)));
    }
    for bad in [0, 9, 601, u32::MAX] {
        invalid(Request::StartBench(bench("x", bad)));
    }
}

#[test]
fn profile_rules() {
    let base = Profile::new(Game::Valorant);
    valid(Request::SetProfile(base.clone()));

    let mut p = base.clone();
    p.tweak_ids = vec!["ok.id".into(), "also_ok-2".into()];
    p.vibrance_percent = Some(100);
    p.stretch = Some("1280x960".into());
    valid(Request::SetProfile(p));

    let mut p = base.clone();
    p.tweak_ids = vec!["ok".into(), "../evil".into()];
    invalid(Request::SetProfile(p));

    let mut p = base.clone();
    p.tweak_ids = vec![String::new()];
    invalid(Request::SetProfile(p));

    let mut p = base.clone();
    p.vibrance_percent = Some(101);
    invalid(Request::SetProfile(p));

    let mut p = base.clone();
    p.stretch = Some("a.b".into());
    invalid(Request::SetProfile(p));

    let mut p = base;
    p.stretch = Some(String::new());
    invalid(Request::SetProfile(p));
}

#[test]
fn dev_mode_empty_object_fills_defaults() {
    let line = r#"{"type":"SetDevMode","data":{}}"#;
    assert_eq!(
        decode_request(line).unwrap(),
        Request::SetDevMode(DevModeConfig::default())
    );
    let line = r#"{"type":"SetDevMode","data":{"enabled":true,"limits":{"priority":"idle"}}}"#;
    match decode_request(line).unwrap() {
        Request::SetDevMode(c) => {
            assert!(c.enabled);
            assert_eq!(c.limits.priority, PriorityClass::Idle);
            assert_eq!(c.limits.affinity_mask, 0xF000);
            assert_eq!(c.roots, DevModeConfig::default().roots);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn dev_mode_non_objects_are_malformed() {
    for bad in ["null", "[1]", "\"s\"", "3", "true"] {
        let line = format!(r#"{{"type":"SetDevMode","data":{bad}}}"#);
        assert!(
            matches!(decode_request(&line), Err(IpcError::Malformed(_))),
            "{line}"
        );
    }
}

fn dev(f: impl FnOnce(&mut DevModeConfig)) -> Request {
    let mut c = DevModeConfig::default();
    f(&mut c);
    Request::SetDevMode(c)
}

#[test]
fn dev_mode_config_rules() {
    valid(dev(|_| {}));
    valid(dev(|c| c.roots.clear()));
    valid(dev(|c| c.limits.cpu_cap_percent = Some(100)));
    valid(dev(|c| c.limits.net_cap_bytes_per_sec = Some(1)));

    invalid(dev(|c| c.limits.affinity_mask = 0));
    invalid(dev(|c| c.limits.cpu_cap_percent = Some(0)));
    invalid(dev(|c| c.limits.cpu_cap_percent = Some(101)));
    invalid(dev(|c| c.limits.net_cap_bytes_per_sec = Some(0)));
    invalid(dev(|c| {
        c.roots = vec![r"C:\Program Files\Microsoft VS Code\Code.exe".to_string()]
    }));
    invalid(dev(|c| c.roots = vec!["code".to_string()]));
    invalid(dev(|c| c.extra_images = vec!["vgc.exe".to_string()]));
    invalid(dev(|c| {
        c.roots = vec!["VALORANT-Win64-Shipping.exe".to_string()]
    }));
    invalid(dev(|c| c.roots = vec!["explorer.exe".to_string()]));
    invalid(dev(|c| {
        c.extra_images = vec!["p0und-agent.exe".to_string()]
    }));
    invalid(dev(|c| {
        c.extra_images = (0..33).map(|i| format!("t{i}.exe")).collect()
    }));

    match dev(|c| c.limits.affinity_mask = 0).validate() {
        Err(IpcError::Invalid(m)) => assert!(m.contains("affinity_mask"), "{m}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn other_variants_are_valid() {
    valid(Request::Status);
    valid(Request::RevertAll);
    valid(Request::GetDevMode);
}

#[test]
fn an_old_agents_status_reply_still_decodes_with_defaults() {
    let line = r#"{"type":"Status","data":{"agent_version":"0.1.0","active_game":null,"pending_entries":2}}"#;
    let Response::Status(s) = decode::<Response>(line).unwrap() else {
        panic!("not a status");
    };
    assert_eq!(s.pending_entries, 2);
    assert!(!s.elevated);
    assert!(s.adapter_guid.is_none() && s.active_scheme.is_none());
    assert!(!s.capabilities.bench_tweak);
    assert!(s.test_tweak.is_none() && s.armed_stretch.is_none());
}

#[test]
fn standing_tweak_requests_use_adjacent_tagging() {
    assert_eq!(
        encode(&Request::ApplyStandingTweak {
            tweak_id: "nic.eee".to_string()
        }),
        r#"{"type":"ApplyStandingTweak","data":{"tweak_id":"nic.eee"}}"#
    );
}

#[test]
fn an_old_status_reply_without_the_idle_fields_still_decodes() {
    let line = r#"{"type":"Status","data":{"agent_version":"0.1.0","active_game":null,"pending_entries":0}}"#;
    let back: Response = decode(line).unwrap();
    match back {
        Response::Status(s) => {
            assert_eq!(s.idle_mode, "");
            assert!(!s.idle_over_budget);
        }
        other => panic!("{other:?}"),
    }
}
