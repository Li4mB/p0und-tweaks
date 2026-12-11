//! `WinSystem` backend for [`StateKey::NvScaling`]: the NVIDIA driver
//! scaling of one display as the raw `NV_SCALING` number in decimal text.
//!
//! `device` is the Windows device name (`\\.\DISPLAYn`), validated before
//! anything else (bad name: `SysError::Unsupported`).
//!
//! - `read`: the raw value the driver REPORTS, e.g. `Ok(Some("7"))`.
//! - `write(v)`: `v` is parsed first (not a decimal u32, or not a value
//!   `nvapi.h` defines: `SysError::Other`, no driver call, NVAPI not even
//!   loaded), then set through the same get/modify/set path as
//!   `Nvapi::set_scaling` (ONLY the scaling field of the matching targets,
//!   validated first, applied WITHOUT persistence) but WITHOUT keeping a
//!   guard: the journal is the recovery.
//! - `remove`: `SysError::Unsupported` (a display always has a scaling).
//!
//! READ-BACK CAVEAT: the driver may report a different value than was set
//! (on driver 617.14 a set of 2 reads back as 3). The journalled ORIGINAL
//! is therefore the REPORTED value, and a revert writes that value back,
//! which is only as faithful as the report. On the normal path the
//! controller should restore through the `NvScalingGuard` (it replays the
//! whole saved advanced target info) and use this journal key only for
//! crash recovery. A successful `Engine::apply` of an `NvScaling` key is
//! NOT verified when the read-back differs from the written value (the
//! mismatch is only logged). A write whose read-back fails after the
//! driver applied it gets a best-effort restore and returns an error that
//! says the state may have changed; the journal entry stays pending.
//!
//! ORDER (Task 24): restore NVIDIA scaling BEFORE the `StretchGuard` (or
//! the `DisplayMode` key) restores the mode, so the scaling restore is
//! applied to the mode it was taken at.
//!
//! [`StateKey::NvScaling`]: p0und_core::state::StateKey::NvScaling

use p0und_core::display::NvScaling;
use p0und_core::state::SysError;

use crate::display::is_valid_device_name;
use crate::vibrancestate::{to_sys, with_nvapi};

fn check_device(device: &str) -> Result<(), SysError> {
    if is_valid_device_name(device) {
        Ok(())
    } else {
        Err(SysError::Unsupported(format!(
            "not a display device name: {device:?}"
        )))
    }
}

/// Strict decimal u32 (1 to 10 ASCII digits, in range) that `nvapi.h`
/// defines as an `NV_SCALING` value.
pub(crate) fn parse_scaling(value: &str) -> Result<NvScaling, SysError> {
    let well_formed =
        !value.is_empty() && value.len() <= 10 && value.bytes().all(|b| b.is_ascii_digit());
    let raw = well_formed
        .then(|| value.parse::<u32>().ok())
        .flatten()
        .ok_or_else(|| {
            SysError::Other(format!(
                "not an NV_SCALING number: {:?}",
                value.chars().take(40).collect::<String>()
            ))
        })?;
    match NvScaling::from_raw(raw) {
        // "For future use": never written. 0 ("no change") stays accepted
        // so a reported original of 0 can be restored.
        Some(NvScaling::Customized) => Err(SysError::Other(
            "NV_SCALING 255 (customized) cannot be written".to_string(),
        )),
        Some(s) => Ok(s),
        None => Err(SysError::Other(format!(
            "NV_SCALING value {raw} is not defined by nvapi.h"
        ))),
    }
}

/// `WinSystem::read` for `StateKey::NvScaling { device }`.
pub(crate) fn read(device: &str) -> Result<Option<String>, SysError> {
    check_device(device)?;
    with_nvapi(|nv| {
        let d = nv.display_for_device(device).map_err(to_sys)?;
        Ok(Some(nv.scaling_raw(&d).map_err(to_sys)?.to_string()))
    })
}

/// `WinSystem::write` for `StateKey::NvScaling { device }`.
pub(crate) fn write(device: &str, value: &str) -> Result<(), SysError> {
    check_device(device)?;
    let s = parse_scaling(value)?;
    with_nvapi(|nv| {
        let d = nv.display_for_device(device).map_err(to_sys)?;
        let outcome = nv.write_scaling_unguarded(&d, s).map_err(to_sys)?;
        if !outcome.matches {
            eprintln!(
                "nvscaling: {device}: set {} ({}), driver reports {}",
                s.to_text(),
                s.to_raw(),
                outcome.read_back_raw
            );
        }
        Ok(())
    })
}

/// `WinSystem::remove` for `StateKey::NvScaling { device }`.
pub(crate) fn remove(device: &str) -> Result<(), SysError> {
    check_device(device)?;
    Err(SysError::Unsupported(
        "NVIDIA scaling cannot be removed".to_string(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_device_names_are_refused_before_any_call() {
        for bad in [
            "",
            "x",
            r"\\.\DISPLAY",
            r"\\.\DISPLAY1\Monitor0",
            "\\\\.\\DISPLAY1\0",
        ] {
            assert!(
                matches!(read(bad), Err(SysError::Unsupported(_))),
                "{bad:?}"
            );
            assert!(
                matches!(write(bad, "2"), Err(SysError::Unsupported(_))),
                "{bad:?}"
            );
            assert!(
                matches!(remove(bad), Err(SysError::Unsupported(_))),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn remove_is_unsupported() {
        assert!(matches!(
            remove(r"\\.\DISPLAY1"),
            Err(SysError::Unsupported(_))
        ));
    }

    #[test]
    fn value_parsing_is_strict_and_known_values_only() {
        for (t, want) in [
            ("0", NvScaling::Default),
            ("2", NvScaling::GpuScalingToNative),
            ("03", NvScaling::GpuScanoutToNative),
            ("7", NvScaling::GpuScanoutToClosest),
            ("8", NvScaling::GpuIntegerAspectScaling),
        ] {
            assert_eq!(parse_scaling(t), Ok(want), "{t:?}");
        }
        for bad in [
            "",
            "4",
            "9",
            "255",
            "256",
            "-1",
            "+2",
            " 2",
            "2 ",
            "0x2",
            "two",
            "99999999999",
        ] {
            assert!(
                matches!(parse_scaling(bad), Err(SysError::Other(_))),
                "{bad:?}"
            );
        }
    }

    /// Garbage and unknown values are refused before NVAPI is touched.
    #[test]
    fn garbage_value_is_other_without_a_driver_call() {
        for v in ["", "stretch", "4", "1.0"] {
            assert!(
                matches!(write(r"\\.\DISPLAY1", v), Err(SysError::Other(_))),
                "{v:?}"
            );
        }
    }
}
