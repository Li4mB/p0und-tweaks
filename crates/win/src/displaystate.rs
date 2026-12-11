//! `WinSystem` backend for [`StateKey::DisplayMode`]: the mode of one GDI
//! display device as `"WxH@Hz"` text.
//!
//! The device name is validated (`\\.\DISPLAY<digits>`) before anything
//! else, and the value is parsed before any display call.
//!
//! - `read`: the current mode, `Ok(Some("1920x1080@200"))`.
//! - `write`: parse (garbage: `SysError::Other`), then [`plan_write`]:
//!   - the value equals the device's REGISTRY mode (the user's native mode,
//!     which is what a revert or recovery writes): reset EVERY display
//!     device to its registry settings (`ChangeDisplaySettingsExW` with no
//!     device name, no DEVMODE, flags 0);
//!   - any other value: switch to exactly that mode temporarily
//!     (`CDS_FULLSCREEN`, never the registry) WITHOUT a guard; the journal
//!     is the recovery mechanism. The mode must be listed for the device
//!     (else `SysError::Unsupported`).
//! - `remove`: reset every display device to its registry settings.
//!
//! Why reset ALL devices: the journal records only the primary's mode text,
//! not the other monitors' positions. Shrinking the primary can shift
//! monitors that sit to its RIGHT or BELOW it; resetting only the primary
//! would leave them shifted. The registry settings are the user's saved
//! layout (modes and positions of every monitor), and returning to them is
//! the intended recovery target.
//!
//! NOT LIVE-TESTED: the development machine's side monitors sit left of and
//! above the primary, so a temporary shrink never shifted them. The
//! shifted-monitor case (monitors right of / below the primary) must be
//! verified manually before shipping Task 24.
//!
//! [`StateKey::DisplayMode`]: p0und_core::state::StateKey::DisplayMode

use std::io;

use p0und_core::display::DisplayMode;
use p0und_core::state::SysError;

use crate::display::{
    apply_mode_unguarded, current_mode, display_error, is_valid_device_name, registry_mode,
    reset_all_to_registry, DisplayError,
};

fn check_device(device: &str) -> Result<(), SysError> {
    if is_valid_device_name(device) {
        Ok(())
    } else {
        Err(SysError::Unsupported(format!(
            "not a display device name: {device:?}"
        )))
    }
}

fn parse(value: &str) -> Result<DisplayMode, SysError> {
    DisplayMode::from_text(value).ok_or_else(|| {
        SysError::Other(format!(
            "not a display mode (WxH@Hz): {:?}",
            value.chars().take(40).collect::<String>()
        ))
    })
}

fn to_sys(e: io::Error) -> SysError {
    match display_error(&e) {
        Some(DisplayError::NotListed(_)) | Some(DisplayError::InvalidDevice(_)) => {
            SysError::Unsupported(e.to_string())
        }
        Some(DisplayError::NoPrimary) | Some(DisplayError::NoPath(_)) => {
            SysError::NotFound(e.to_string())
        }
        _ if e.kind() == io::ErrorKind::NotFound => SysError::NotFound(e.to_string()),
        _ => SysError::Io(e.to_string()),
    }
}

/// `WinSystem::read` for `StateKey::DisplayMode { device }`.
pub(crate) fn read(device: &str) -> Result<Option<String>, SysError> {
    check_device(device)?;
    current_mode(device)
        .map(|m| Some(m.to_text()))
        .map_err(to_sys)
}

/// Which Win32 change a journal write or remove makes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Plan {
    /// Every device back to its registry settings.
    ResetAll,
    /// Exactly this (listed) mode, temporarily.
    Apply(DisplayMode),
}

/// The plan for writing `value`: garbage is an error BEFORE `registry` is
/// asked; the registry mode means [`Plan::ResetAll`]; anything else is
/// [`Plan::Apply`].
pub(crate) fn plan_write(
    value: &str,
    registry: impl FnOnce() -> Result<DisplayMode, SysError>,
) -> Result<Plan, SysError> {
    let m = parse(value)?;
    Ok(if registry()? == m {
        Plan::ResetAll
    } else {
        Plan::Apply(m)
    })
}

/// The plan for `remove`: always [`Plan::ResetAll`].
pub(crate) fn plan_remove() -> Plan {
    Plan::ResetAll
}

fn execute(device: &str, plan: Plan) -> Result<(), SysError> {
    match plan {
        Plan::ResetAll => reset_all_to_registry(),
        Plan::Apply(m) => apply_mode_unguarded(device, m),
    }
    .map_err(to_sys)
}

/// `WinSystem::write` for `StateKey::DisplayMode { device }`.
pub(crate) fn write(device: &str, value: &str) -> Result<(), SysError> {
    check_device(device)?;
    let plan = plan_write(value, || registry_mode(device).map_err(to_sys))?;
    execute(device, plan)
}

/// `WinSystem::remove` for `StateKey::DisplayMode { device }`.
pub(crate) fn remove(device: &str) -> Result<(), SysError> {
    check_device(device)?;
    execute(device, plan_remove())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_device_names_are_refused_before_any_call() {
        for bad in [
            "",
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
                matches!(write(bad, "1920x1080@60"), Err(SysError::Unsupported(_))),
                "{bad:?}"
            );
            assert!(
                matches!(remove(bad), Err(SysError::Unsupported(_))),
                "{bad:?}"
            );
        }
    }

    /// The value is parsed before any display call, so this touches no
    /// display even though the device name is well formed.
    #[test]
    fn garbage_value_is_other() {
        for v in [
            "",
            "1920x1080",
            "1920x1080@0",
            "big",
            "1920x1080@60 ",
            "0x0@0",
        ] {
            match write(r"\\.\DISPLAY1", v) {
                Err(SysError::Other(msg)) => assert!(msg.contains("WxH@Hz"), "{msg}"),
                other => panic!("{v:?}: {other:?}"),
            }
        }
    }

    fn native() -> DisplayMode {
        DisplayMode {
            w: 1920,
            h: 1080,
            hz: 200,
        }
    }

    #[test]
    fn plan_registry_mode_resets_all_devices() {
        assert_eq!(
            plan_write("1920x1080@200", || Ok(native())),
            Ok(Plan::ResetAll)
        );
        assert_eq!(plan_remove(), Plan::ResetAll);
    }

    #[test]
    fn plan_other_mode_applies_exactly_that_mode() {
        let stretched = DisplayMode {
            w: 1440,
            h: 1080,
            hz: 200,
        };
        assert_eq!(
            plan_write("1440x1080@200", || Ok(native())),
            Ok(Plan::Apply(stretched))
        );
        // Same resolution, other refresh: not the registry mode.
        assert_eq!(
            plan_write("1920x1080@60", || Ok(native())),
            Ok(Plan::Apply(DisplayMode { hz: 60, ..native() }))
        );
    }

    #[test]
    fn plan_garbage_is_an_error_before_the_registry_is_read() {
        for v in ["", "1920x1080", "junk", "1920x1080@200 "] {
            let r = plan_write(v, || panic!("registry read for garbage {v:?}"));
            assert!(matches!(r, Err(SysError::Other(_))), "{v:?}: {r:?}");
        }
        // A registry read failure is passed on.
        let r = plan_write("1920x1080@200", || Err(SysError::Io("x".into())));
        assert_eq!(r, Err(SysError::Io("x".into())));
    }

    #[test]
    fn errors_map_to_sys_errors() {
        let m = DisplayMode {
            w: 1234,
            h: 567,
            hz: 77,
        };
        assert!(matches!(
            to_sys(DisplayError::NotListed(m).into()),
            SysError::Unsupported(_)
        ));
        assert!(matches!(
            to_sys(DisplayError::NoPath("x".into()).into()),
            SysError::NotFound(_)
        ));
        assert!(matches!(
            to_sys(io::Error::new(io::ErrorKind::NotFound, "gone")),
            SysError::NotFound(_)
        ));
        assert!(matches!(
            to_sys(DisplayError::Change(crate::display::DispChange::BadMode).into()),
            SysError::Io(_)
        ));
        assert!(matches!(to_sys(io::Error::other("x")), SysError::Io(_)));
    }
}
