//! Live test for hardware detection. Ignored by default and a no-op unless
//! `P0UND_LIVE=1`. Read-only; checks sanity only. Run with `--nocapture` to
//! see the report.

use p0und_core::hw::{advice, HardwareReport};
use p0und_win::hwdetect::detect;

fn live() -> bool {
    std::env::var("P0UND_LIVE").as_deref() == Ok("1")
}

#[test]
#[ignore = "live: reads the registry, firmware tables and runs one read-only PowerShell query; set P0UND_LIVE=1"]
fn detect_gives_a_sane_report() {
    if !live() {
        return;
    }
    let hw: HardwareReport = detect().unwrap();
    println!("{}", serde_json::to_string_pretty(&hw).unwrap());
    for a in advice(&hw) {
        println!("advice: {a}");
    }
    assert!(!hw.cpu.is_empty(), "cpu name");
    assert!(hw.ram_gb > 0, "ram_gb");
    assert!(hw.windows_build >= 19041, "build {}", hw.windows_build);
    assert!(hw.total_disk_gb >= hw.free_disk_gb);
    assert!(hw.total_disk_gb > 0);
    assert_eq!(hw.detected_on.len(), 10, "{}", hw.detected_on);
    assert!(!hw.bios_date.is_empty() || hw.unreadable.contains(&"bios_date".to_string()));
}
