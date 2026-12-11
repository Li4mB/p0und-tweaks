//! `p0und hw`: parsing and the report printer with a fake detector. The real
//! detector is never called here.

use std::io;

use p0und_cli::{hw_command, parse_args, usage, CliError, Command};
use p0und_core::hw::{GpuVendor, HardwareReport};

fn args(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

fn fake() -> HardwareReport {
    HardwareReport {
        cpu: "Example 8-core CPU".into(),
        gpu_vendor: GpuVendor::Nvidia,
        display_gpu_vendor: Default::default(),
        gpu: "Example NVIDIA GPU".into(),
        ram_gb: 32,
        ram_mts: 6000,
        ram_rated_mts: 6000,
        nic: "Example Ethernet Controller".into(),
        free_disk_gb: 90,
        total_disk_gb: 1000,
        bios_date: "2024-12-12".into(),
        windows_build: 26200,
        vbs_on: true,
        desktop: true,
        wsl_capped: false,
        detected_on: "2026-11-12".into(),
        unreadable: vec!["ram_rated_mts".into()],
    }
}

#[test]
fn hw_parses() {
    assert_eq!(
        parse_args(&args(&["hw"])).unwrap(),
        Command::Hw { json: false }
    );
    assert_eq!(
        parse_args(&args(&["hw", "--json"])).unwrap(),
        Command::Hw { json: true }
    );
}

#[test]
fn hw_rejects_other_arguments_with_usage() {
    for bad in [
        &["hw", "--yes"][..],
        &["hw", "--json", "--json"],
        &["hw", "x"],
    ] {
        let e = parse_args(&args(bad)).unwrap_err();
        assert!(matches!(e, CliError::Usage(_)), "{bad:?}");
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("hw"), "{e}");
    }
}

#[test]
fn usage_lists_hw() {
    assert!(usage().contains("p0und hw [--json]"));
}

#[test]
fn text_output_shows_report_unreadable_and_advice() {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = hw_command(|| Ok(fake()), false, &mut out, &mut err);
    assert_eq!(code, 0);
    assert!(err.is_empty());
    let text = String::from_utf8(out).unwrap();
    for want in [
        "Example 8-core CPU",
        "Example NVIDIA GPU",
        "Nvidia",
        "32 GB",
        "6000 MT/s",
        "Example Ethernet Controller",
        "90 GB free of 1000 GB",
        "2024-12-12",
        "26200",
        "VBS:     on",
        "unreadable: ram_rated_mts",
        "Advice:",
        "Disk is over 85% full",
        "about 91% used",
        "Leave VBS on",
    ] {
        assert!(text.contains(want), "{want:?} missing from:\n{text}");
    }
}

#[test]
fn json_output_is_the_report_and_the_advice() {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = hw_command(|| Ok(fake()), true, &mut out, &mut err);
    assert_eq!(code, 0);
    let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
    let report: HardwareReport = serde_json::from_value(v["report"].clone()).unwrap();
    assert_eq!(report, fake());
    let advice = v["advice"].as_array().unwrap();
    assert!(advice
        .iter()
        .any(|a| a.as_str().unwrap().starts_with("Disk")));
}

#[test]
fn detector_failure_is_exit_1_with_message() {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = hw_command(|| Err(io::Error::other("boom")), false, &mut out, &mut err);
    assert_eq!(code, 1);
    assert!(out.is_empty());
    let e = String::from_utf8(err).unwrap();
    assert!(e.contains("boom"), "{e}");
}
