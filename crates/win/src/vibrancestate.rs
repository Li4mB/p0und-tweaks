//! `WinSystem` backend for [`StateKey::Vibrance`]: the NVIDIA digital
//! vibrance of one display as the raw driver level in decimal text
//! (`"0"`, `"-12"`, `"40"`).
//!
//! `display` is the Windows device name (`\\.\DISPLAYn`), validated before
//! anything else (bad name: `SysError::Unsupported`).
//!
//! - `read`: the current level, `Ok(Some("0"))`.
//! - `write(v)`: `v` is parsed first (not a decimal i32: `SysError::Other`,
//!   no driver call, NVAPI not even loaded), then checked against the
//!   driver's range (outside: `SysError::Other`, nothing changed), then set.
//! - `remove`: write the driver's DEFAULT (neutral) level.
//!
//! NVAPI is loaded lazily on first use and cached for the process
//! (`nvapi::with_shared`, a `OnceLock<Mutex<Option<Nvapi>>>` that also
//! serialises every call made through it, as NVAPI is not thread-safe). A machine without an NVIDIA driver gives
//! `SysError::Unsupported`, and the load is retried on the next call.
//! This is how the vibrance controller journals the desktop level and
//! restores it after a crash.
//!
//! [`StateKey::Vibrance`]: p0und_core::state::StateKey::Vibrance

use p0und_core::state::SysError;
use p0und_core::vibrance::VibranceDevice;

use crate::display::is_valid_device_name;
use crate::nvapi::{check_level, Nvapi, NvapiError, VibranceInfo};

/// Run `f` with the process-wide cached NVAPI (shared with the
/// NvScaling backend), loading it if needed.
pub(crate) fn with_nvapi<T>(f: impl FnOnce(&Nvapi) -> Result<T, SysError>) -> Result<T, SysError> {
    crate::nvapi::with_shared(f)
}

impl From<NvapiError> for SysError {
    fn from(e: NvapiError) -> SysError {
        to_sys(e)
    }
}

/// NotSupported and InvalidDevice: Unsupported; NotFound: NotFound;
/// OutOfRange: Other (a bad value); a failing driver status: Io.
pub(crate) fn to_sys(e: NvapiError) -> SysError {
    match e {
        NvapiError::NotSupported(_) | NvapiError::InvalidDevice(_) => {
            SysError::Unsupported(e.to_string())
        }
        NvapiError::NotFound(_) => SysError::NotFound(e.to_string()),
        NvapiError::OutOfRange { .. }
        | NvapiError::UnknownValue(_)
        | NvapiError::InvalidScaling(_) => SysError::Other(e.to_string()),
        NvapiError::Status { .. } | NvapiError::AfterApply(_) => SysError::Io(e.to_string()),
    }
}

fn check_device(display: &str) -> Result<(), SysError> {
    if is_valid_device_name(display) {
        Ok(())
    } else {
        Err(SysError::Unsupported(format!(
            "not a display device name: {display:?}"
        )))
    }
}

/// Strict decimal i32: optional `-`, 1 to 10 ASCII digits, in range. No
/// `+`, spaces or other text.
pub(crate) fn parse_level(value: &str) -> Result<i32, SysError> {
    let digits = value.strip_prefix('-').unwrap_or(value);
    let well_formed =
        !digits.is_empty() && digits.len() <= 10 && digits.bytes().all(|b| b.is_ascii_digit());
    well_formed
        .then(|| value.parse::<i32>().ok())
        .flatten()
        .ok_or_else(|| {
            SysError::Other(format!(
                "not a vibrance level (decimal integer): {:?}",
                value.chars().take(40).collect::<String>()
            ))
        })
}

/// The level a write sets: parsed, then range-checked against `info`, which
/// is asked only after the parse succeeded.
pub(crate) fn plan_write(
    value: &str,
    info: impl FnOnce() -> Result<VibranceInfo, SysError>,
) -> Result<i32, SysError> {
    let level = parse_level(value)?;
    check_level(&info()?, level).map_err(to_sys)?;
    Ok(level)
}

/// `WinSystem::read` for `StateKey::Vibrance { display }`.
pub(crate) fn read(display: &str) -> Result<Option<String>, SysError> {
    check_device(display)?;
    with_nvapi(|nv| {
        let d = nv.display_for_device(display).map_err(to_sys)?;
        let info = nv.vibrance(&d).map_err(to_sys)?;
        Ok(Some(info.current.to_string()))
    })
}

/// `WinSystem::write` for `StateKey::Vibrance { display }`.
pub(crate) fn write(display: &str, value: &str) -> Result<(), SysError> {
    check_device(display)?;
    // Garbage is refused before NVAPI is loaded.
    parse_level(value)?;
    with_nvapi(|nv| {
        let d = nv.display_for_device(display).map_err(to_sys)?;
        let level = plan_write(value, || nv.vibrance(&d).map_err(to_sys))?;
        nv.set_vibrance(&d, level).map_err(to_sys)
    })
}

/// `WinSystem::remove` for `StateKey::Vibrance { display }`: the driver's
/// default level.
pub(crate) fn remove(display: &str) -> Result<(), SysError> {
    check_device(display)?;
    with_nvapi(|nv| {
        let d = nv.display_for_device(display).map_err(to_sys)?;
        let info = nv.vibrance(&d).map_err(to_sys)?;
        nv.set_vibrance(&d, info.default).map_err(to_sys)
    })
}

/// The live vibrance of one display for
/// [`p0und_core::vibrance::VibranceController`].
///
/// Reads and writes go through the same cached NVAPI as the `StateKey`
/// backend above (so levels are range-checked and calls are serialised). The
/// driver's range and neutral level are read once, by [`open`](Self::open).
#[derive(Debug, Clone)]
pub struct WinVibranceDevice {
    display: String,
    min: i32,
    max: i32,
    default: i32,
}

impl WinVibranceDevice {
    /// The device for `display` (`\\.\DISPLAYn`). Fails with
    /// `SysError::Unsupported` for a bad name or a machine without an NVIDIA
    /// driver.
    pub fn open(display: &str) -> Result<WinVibranceDevice, SysError> {
        check_device(display)?;
        let info = with_nvapi(|nv| {
            let d = nv.display_for_device(display).map_err(to_sys)?;
            nv.vibrance(&d).map_err(to_sys)
        })?;
        Ok(WinVibranceDevice {
            display: display.to_string(),
            min: info.min,
            max: info.max,
            default: info.default,
        })
    }

    pub fn display(&self) -> &str {
        &self.display
    }
}

impl VibranceDevice for WinVibranceDevice {
    fn get(&self) -> Result<i32, String> {
        let text = read(&self.display)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "no vibrance level".to_string())?;
        parse_level(&text).map_err(|e| e.to_string())
    }

    fn set(&mut self, level: i32) -> Result<(), String> {
        write(&self.display, &level.to_string()).map_err(|e| e.to_string())
    }

    fn range(&self) -> (i32, i32) {
        (self.min, self.max)
    }

    fn default_level(&self) -> i32 {
        self.default
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_device_refuses_a_bad_display_name_before_any_driver_call() {
        for bad in ["", "x", r"\\.\DISPLAY", r"\\.\PhysicalDrive0"] {
            assert!(
                matches!(WinVibranceDevice::open(bad), Err(SysError::Unsupported(_))),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn invalid_device_names_are_refused_before_any_call() {
        for bad in [
            "",
            "x",
            "DISPLAY1",
            r"\\.\DISPLAY",
            r"\\.\DISPLAY1\Monitor0",
            r"\\.\PhysicalDrive0",
            "\\\\.\\DISPLAY1\0",
        ] {
            assert!(
                matches!(read(bad), Err(SysError::Unsupported(_))),
                "{bad:?}"
            );
            assert!(
                matches!(write(bad, "0"), Err(SysError::Unsupported(_))),
                "{bad:?}"
            );
            assert!(
                matches!(remove(bad), Err(SysError::Unsupported(_))),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn level_text_parsing_is_strict() {
        for (text, want) in [
            ("0", 0),
            ("63", 63),
            ("-50", -50),
            ("007", 7),
            ("2147483647", i32::MAX),
            ("-2147483648", i32::MIN),
        ] {
            assert_eq!(parse_level(text), Ok(want), "{text:?}");
        }
        for bad in [
            "",
            "-",
            "+5",
            " 5",
            "5 ",
            "5.0",
            "0x10",
            "1e3",
            "--5",
            "2147483648",
            "-2147483649",
            "99999999999",
            "５",
            "abc",
        ] {
            assert!(
                matches!(parse_level(bad), Err(SysError::Other(_))),
                "{bad:?}"
            );
        }
    }

    /// Garbage is refused before NVAPI is touched (the device name is well
    /// formed, so only the value check can stop it).
    #[test]
    fn garbage_value_is_other_without_a_driver_call() {
        for v in ["", "high", "1.5", " 3"] {
            assert!(
                matches!(write(r"\\.\DISPLAY1", v), Err(SysError::Other(_))),
                "{v:?}"
            );
        }
    }

    const INFO: VibranceInfo = VibranceInfo {
        min: 0,
        max: 63,
        current: 10,
        default: 0,
        source: crate::nvapi::DvcSource::Legacy,
    };

    #[test]
    fn plan_write_parses_then_range_checks() {
        assert_eq!(plan_write("63", || Ok(INFO)), Ok(63));
        assert_eq!(plan_write("0", || Ok(INFO)), Ok(0));
        assert!(matches!(
            plan_write("64", || Ok(INFO)),
            Err(SysError::Other(m)) if m.contains("outside")
        ));
        assert!(matches!(
            plan_write("-1", || Ok(INFO)),
            Err(SysError::Other(_))
        ));
        // Garbage never asks the driver.
        let r = plan_write("junk", || panic!("driver asked for garbage"));
        assert!(matches!(r, Err(SysError::Other(_))));
        // A driver error is passed on.
        assert_eq!(
            plan_write("5", || Err(SysError::Io("x".into()))),
            Err(SysError::Io("x".into()))
        );
    }

    #[test]
    fn errors_map_to_sys_errors() {
        assert!(matches!(
            to_sys(NvapiError::NotSupported("no driver".into())),
            SysError::Unsupported(_)
        ));
        assert!(matches!(
            to_sys(NvapiError::InvalidDevice("x".into())),
            SysError::Unsupported(_)
        ));
        assert!(matches!(
            to_sys(NvapiError::NotFound("x".into())),
            SysError::NotFound(_)
        ));
        assert!(matches!(
            to_sys(NvapiError::OutOfRange {
                level: 99,
                min: 0,
                max: 63
            }),
            SysError::Other(_)
        ));
        assert!(matches!(
            to_sys(NvapiError::Status {
                call: "x",
                status: -1
            }),
            SysError::Io(_)
        ));
    }
}
