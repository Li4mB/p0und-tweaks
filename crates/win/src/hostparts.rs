//! Small Windows pieces the agent's hosts are built from: the pointer
//! settings refresh, the power-scheme list and the network adapter GUID.
//!
//! Everything here is read-only, except [`notify_mouse_changed`], which tells
//! the running session to reload pointer settings the registry already
//! holds (the registry change itself is the journalled tweak).

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use p0und_core::state::{Hive, StateKey, SystemState};
use windows::Win32::UI::WindowsAndMessaging::{
    SystemParametersInfoW, SPIF_SENDCHANGE, SPI_SETMOUSE,
};

use crate::sysstate::WinSystem;

const MOUSE_KEY: &str = r"Control Panel\Mouse";

/// How long the adapter lookup may run.
const ADAPTER_TIMEOUT: Duration = Duration::from_secs(15);

/// Fixed script: print the interface GUID of the adapter whose description
/// is in `P0UND_NIC_DESC`. Nothing is changed.
const ADAPTER_GUID_SCRIPT: &str = "$ErrorActionPreference = 'Stop'; \
$d = [string]$env:P0UND_NIC_DESC; if ($d -eq '') { exit 3 }; \
try { $ad = @(Get-NetAdapter | Where-Object { $_.InterfaceDescription -eq $d }) } catch { exit 1 }; \
if ($ad.Count -ne 1) { exit 3 }; \
[Console]::Out.Write([string]$ad[0].InterfaceGuid)";

/// A mouse setting stored as registry text ("0", "6", ...): a non-negative
/// number.
pub fn parse_mouse_value(text: &str) -> Option<i32> {
    let t = text.trim();
    if t.is_empty() || t.len() > 6 || !t.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    t.parse().ok()
}

/// Tell the running session to use the pointer acceleration settings now in
/// the registry (`SystemParametersInfo(SPI_SETMOUSE)` with the thresholds
/// and the acceleration flag, no registry write of its own).
pub fn notify_mouse_changed() -> Result<(), String> {
    let sys = WinSystem::new();
    let read = |name: &str| -> Result<i32, String> {
        let key = StateKey::Registry {
            hive: Hive::Hkcu,
            path: MOUSE_KEY.to_string(),
            name: name.to_string(),
        };
        match sys.read(&key) {
            Ok(Some(t)) => parse_mouse_value(&t).ok_or_else(|| format!("{name} is {t:?}")),
            Ok(None) => Err(format!("{name} is not set")),
            Err(e) => Err(format!("{name}: {e}")),
        }
    };
    let mut values = [
        read("MouseThreshold1")?,
        read("MouseThreshold2")?,
        read("MouseSpeed")?,
    ];
    // SAFETY: `values` is the three-int array SPI_SETMOUSE reads, alive for
    // the call; no pointer is kept.
    unsafe {
        SystemParametersInfoW(
            SPI_SETMOUSE,
            0,
            Some(values.as_mut_ptr().cast()),
            SPIF_SENDCHANGE,
        )
    }
    .map_err(|e| format!("SystemParametersInfo: {e}"))
}

fn powercfg_path() -> PathBuf {
    crate::paths::system_exe("powercfg.exe").unwrap_or_else(|_| PathBuf::from("powercfg.exe"))
}

/// The text of `powercfg /list` (fixed arguments, no shell, no window).
pub fn power_scheme_list_text() -> Result<String, String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let out = Command::new(powercfg_path())
        .arg("/list")
        .stdin(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("could not run powercfg: {e}"))?;
    if !out.status.success() {
        return Err(format!("powercfg /list failed ({})", out.status));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// `{8-4-4-4-12}` hex, as `Get-NetAdapter` prints an interface GUID.
pub fn is_braced_guid(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 38
        && b[0] == b'{'
        && b[37] == b'}'
        && b[1..37].iter().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => *c == b'-',
            _ => c.is_ascii_hexdigit(),
        })
}

/// The braced interface GUID of the adapter whose description is
/// `description` (as stored in the hardware report), from one fixed
/// read-only PowerShell query. `None` when there is none or it is not
/// unique.
pub fn adapter_guid_for(description: &str) -> Option<String> {
    let d = description.trim();
    if d.is_empty() {
        return None;
    }
    let out = crate::pshell::run_script(
        ADAPTER_GUID_SCRIPT,
        &[("P0UND_NIC_DESC", d)],
        ADAPTER_TIMEOUT,
    )
    .ok()?;
    if !out.success() {
        return None;
    }
    let g = out.stdout.trim().to_string();
    is_braced_guid(&g).then_some(g)
}

/// The GUID of the active power scheme, plain (no braces), lower case.
pub fn active_power_scheme() -> Option<String> {
    let sys = WinSystem::new();
    sys.read(&StateKey::ActivePowerScheme)
        .ok()
        .flatten()
        .map(|g| {
            g.trim()
                .trim_matches(|c| c == '{' || c == '}')
                .to_ascii_lowercase()
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mouse_values_are_plain_numbers() {
        assert_eq!(parse_mouse_value("0"), Some(0));
        assert_eq!(parse_mouse_value(" 6 "), Some(6));
        for bad in ["", "-1", "1.5", "abc", "1234567", "٣"] {
            assert_eq!(parse_mouse_value(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn braced_guids_are_checked_strictly() {
        assert!(is_braced_guid("{11111111-2222-3333-4444-555555555555}"));
        assert!(is_braced_guid("{AbCdEf01-2222-3333-4444-555555555555}"));
        for bad in [
            "",
            "11111111-2222-3333-4444-555555555555",
            "{11111111-2222-3333-4444-55555555555}",
            "{11111111-2222-3333-4444-55555555555g}",
            "{1111111122223333444455555555555555}",
        ] {
            assert!(!is_braced_guid(bad), "{bad:?}");
        }
    }

    #[test]
    fn an_empty_description_has_no_adapter_and_runs_nothing() {
        assert_eq!(adapter_guid_for("  "), None);
    }
}
