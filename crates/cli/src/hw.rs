//! `p0und hw`: print what this PC is and what the hardware advice says.
//!
//! One read-only detection per run (`p0und_win::hwdetect::detect`); nothing is
//! stored or sent anywhere.

use std::io::{self, Write};

use p0und_core::hw::{advice, HardwareReport};

fn or_dash(s: &str) -> &str {
    if s.is_empty() {
        "-"
    } else {
        s
    }
}

fn speed(mts: u32) -> String {
    if mts == 0 {
        "-".to_string()
    } else {
        format!("{mts} MT/s")
    }
}

/// The report as plain text, advice included.
pub fn format_hw(hw: &HardwareReport) -> String {
    let mut s = String::new();
    let mut line = |k: &str, v: String| s.push_str(&format!("{k:<9}{v}\n"));
    line("CPU:", or_dash(&hw.cpu).to_string());
    line(
        "GPU:",
        format!("{} ({})", or_dash(&hw.gpu), hw.gpu_vendor.as_str()),
    );
    line(
        "RAM:",
        format!(
            "{} GB, running {}, module-reported {}",
            hw.ram_gb,
            speed(hw.ram_mts),
            speed(hw.ram_rated_mts)
        ),
    );
    line("NIC:", or_dash(&hw.nic).to_string());
    line(
        "Disk:",
        format!(
            "{} GB free of {} GB (system drive)",
            hw.free_disk_gb, hw.total_disk_gb
        ),
    );
    line("BIOS:", or_dash(&hw.bios_date).to_string());
    line("Windows:", format!("build {}", hw.windows_build));
    line("VBS:", (if hw.vbs_on { "on" } else { "off" }).to_string());
    line(
        "Chassis:",
        (if hw.desktop {
            "desktop"
        } else {
            "not a desktop"
        })
        .to_string(),
    );
    line(
        "WSL:",
        (if hw.wsl_capped { "capped" } else { "no caps" }).to_string(),
    );
    line("Taken:", or_dash(&hw.detected_on).to_string());
    if !hw.unreadable.is_empty() {
        s.push_str(&format!("unreadable: {}\n", hw.unreadable.join(", ")));
    }
    let tips = advice(hw);
    if tips.is_empty() {
        s.push_str("\nAdvice: nothing to flag.\n");
    } else {
        s.push_str("\nAdvice:\n");
        for t in tips {
            s.push_str(&format!("  - {t}\n"));
        }
    }
    s
}

/// Run `detect`, print the report (`json`: `{"report":..,"advice":[..]}`).
/// Exit code 0, or 1 when detection itself failed.
pub fn hw_command(
    detect: impl FnOnce() -> io::Result<HardwareReport>,
    json: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let hw = match detect() {
        Ok(hw) => hw,
        Err(e) => {
            let _ = writeln!(err, "p0und: hardware detection failed: {e}");
            return 1;
        }
    };
    if json {
        let doc = serde_json::json!({ "report": hw, "advice": advice(&hw) });
        match serde_json::to_string_pretty(&doc) {
            Ok(text) => {
                let _ = writeln!(out, "{text}");
                0
            }
            Err(e) => {
                let _ = writeln!(err, "p0und: cannot encode the report: {e}");
                1
            }
        }
    } else {
        let _ = write!(out, "{}", format_hw(&hw));
        0
    }
}
