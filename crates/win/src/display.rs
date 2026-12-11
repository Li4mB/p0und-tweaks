//! Display modes, temporary mode switching, layout snapshots and scaling.
//!
//! NOTHING here is ever persisted:
//!
//! - Modes are changed with `ChangeDisplaySettingsExW(.., CDS_FULLSCREEN)`,
//!   which makes the change temporary and never writes the registry. The
//!   registry-updating and global flags are never passed. Restoring is
//!   `ChangeDisplaySettingsExW(device, NULL, .., 0, ..)`, which returns the
//!   device to the mode stored in the registry (the user's own setting).
//! - Layouts and scaling are applied with `SetDisplayConfig` WITHOUT the
//!   save-to-database flag, so the CCD persistence database is untouched.
//!
//! Every device name is validated (`\\.\DISPLAY<digits>`) before any call.
//! Errors are `io::Error`s; the display-specific ones carry a
//! [`DisplayError`] (see [`display_error`]).

use std::fmt;
use std::io;
use std::mem::size_of;

use p0und_core::display::{DisplayMode, Scaling};

use windows::core::PCWSTR;
use windows::Win32::Devices::Display::{
    DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QueryDisplayConfig, SetDisplayConfig,
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
    DISPLAYCONFIG_SCALING, DISPLAYCONFIG_SCALING_ASPECTRATIOCENTEREDMAX,
    DISPLAYCONFIG_SCALING_CENTERED, DISPLAYCONFIG_SCALING_IDENTITY,
    DISPLAYCONFIG_SCALING_STRETCHED, DISPLAYCONFIG_SOURCE_DEVICE_NAME, QDC_ONLY_ACTIVE_PATHS,
    SDC_ALLOW_CHANGES, SDC_APPLY, SDC_NO_OPTIMIZATION, SDC_USE_SUPPLIED_DISPLAY_CONFIG,
    SDC_VALIDATE, SET_DISPLAY_CONFIG_FLAGS,
};
use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, POINT};
use windows::Win32::Graphics::Gdi::{
    ChangeDisplaySettingsExW, EnumDisplayDevicesW, EnumDisplaySettingsExW, GetMonitorInfoW,
    MonitorFromPoint, CDS_FULLSCREEN, CDS_TEST, CDS_TYPE, DEVMODEW, DEVMODE_FIELD_FLAGS,
    DISPLAY_DEVICEW, DISPLAY_DEVICE_ATTACHED_TO_DESKTOP, DISPLAY_DEVICE_PRIMARY_DEVICE,
    DMDO_DEFAULT, DM_DISPLAYORIENTATION, DM_INTERLACED, DM_POSITION, ENUM_CURRENT_SETTINGS,
    ENUM_DISPLAY_SETTINGS_FLAGS, ENUM_DISPLAY_SETTINGS_MODE, ENUM_REGISTRY_SETTINGS, MONITORINFO,
    MONITORINFOEXW, MONITOR_DEFAULTTOPRIMARY,
};

// ------------------------------------------------------------------ errors

/// A `DISP_CHANGE_*` failure of `ChangeDisplaySettingsExW`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispChange {
    /// `DISP_CHANGE_RESTART`: the change needs a reboot (it was NOT made).
    Restart,
    /// `DISP_CHANGE_FAILED`
    Failed,
    /// `DISP_CHANGE_BADMODE`: the mode is not supported.
    BadMode,
    /// `DISP_CHANGE_NOTUPDATED`
    NotUpdated,
    /// `DISP_CHANGE_BADFLAGS`
    BadFlags,
    /// `DISP_CHANGE_BADPARAM`
    BadParam,
    /// `DISP_CHANGE_BADDUALVIEW`
    BadDualView,
    /// Any other code.
    Unknown(i32),
}

impl fmt::Display for DispChange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DispChange::Restart => write!(f, "a restart would be required (not applied)"),
            DispChange::Failed => write!(f, "the driver failed the mode"),
            DispChange::BadMode => write!(f, "the mode is not supported"),
            DispChange::NotUpdated => write!(f, "settings not updated"),
            DispChange::BadFlags => write!(f, "invalid flags"),
            DispChange::BadParam => write!(f, "invalid parameter"),
            DispChange::BadDualView => write!(f, "DualView-capable system"),
            DispChange::Unknown(c) => write!(f, "unknown result {c}"),
        }
    }
}

/// Display-specific failures, carried inside the `io::Error`s of this
/// module (see [`display_error`]).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DisplayError {
    /// The mode is not in [`list_modes`] for the device (kind
    /// `InvalidInput`). Creating custom resolutions is out of scope.
    #[error("display mode {} is not listed for this device", .0.to_text())]
    NotListed(DisplayMode),
    /// Not `\\.\DISPLAY<digits>` (kind `InvalidInput`).
    #[error("not a display device name: {0:?}")]
    InvalidDevice(String),
    /// No primary display device was found (kind `NotFound`).
    #[error("no primary display device found")]
    NoPrimary,
    /// The device has no active display path (kind `NotFound`).
    #[error("no active display path for {0}")]
    NoPath(String),
    /// `ChangeDisplaySettingsExW` refused (kind `Other`).
    #[error("display change refused: {0}")]
    Change(DispChange),
    /// `SetDisplayConfig(SDC_VALIDATE ..)` refused a configuration change
    /// (raw result); nothing was applied (kind `Other`).
    #[error("display configuration refused by validation (result {0}); nothing applied")]
    ScalingRejected(i32),
    /// After a restore the device does not show the original mode (kind
    /// `Other`).
    #[error("display mode not restored: want {}, got {}", .want.to_text(), .got.to_text())]
    ModeNotRestored { want: DisplayMode, got: DisplayMode },
}

impl DisplayError {
    fn kind(&self) -> io::ErrorKind {
        match self {
            DisplayError::NotListed(_) | DisplayError::InvalidDevice(_) => {
                io::ErrorKind::InvalidInput
            }
            DisplayError::NoPrimary | DisplayError::NoPath(_) => io::ErrorKind::NotFound,
            DisplayError::Change(_)
            | DisplayError::ScalingRejected(_)
            | DisplayError::ModeNotRestored { .. } => io::ErrorKind::Other,
        }
    }
}

impl From<DisplayError> for io::Error {
    fn from(e: DisplayError) -> io::Error {
        io::Error::new(e.kind(), e)
    }
}

/// The [`DisplayError`] inside `e`, if it carries one.
pub fn display_error(e: &io::Error) -> Option<&DisplayError> {
    e.get_ref()
        .and_then(|inner| inner.downcast_ref::<DisplayError>())
}

/// Map a `DISP_CHANGE_*` code to a result.
pub(crate) fn disp_change_result(code: i32) -> Result<(), DispChange> {
    match code {
        0 => Ok(()),
        1 => Err(DispChange::Restart),
        -1 => Err(DispChange::Failed),
        -2 => Err(DispChange::BadMode),
        -3 => Err(DispChange::NotUpdated),
        -4 => Err(DispChange::BadFlags),
        -5 => Err(DispChange::BadParam),
        -6 => Err(DispChange::BadDualView),
        other => Err(DispChange::Unknown(other)),
    }
}

fn win32_err(what: &str, code: u32) -> io::Error {
    let os = io::Error::from_raw_os_error(code as i32);
    io::Error::new(os.kind(), format!("{what}: {os}"))
}

// ----------------------------------------------------------- device names

/// True for `\\.\DISPLAY` followed by 1 to 3 ASCII digits, nothing else.
pub fn is_valid_device_name(s: &str) -> bool {
    match s.strip_prefix(r"\\.\DISPLAY") {
        Some(n) => (1..=3).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit()),
        None => false,
    }
}

/// The device name as NUL-terminated UTF-16, or `InvalidDevice`.
fn device_wide(device: &str) -> io::Result<Vec<u16>> {
    if !is_valid_device_name(device) {
        return Err(DisplayError::InvalidDevice(device.to_string()).into());
    }
    Ok(device.encode_utf16().chain(Some(0)).collect())
}

/// UTF-16 up to the first NUL.
fn from_wide(units: &[u16]) -> String {
    let end = units.iter().position(|&u| u == 0).unwrap_or(units.len());
    String::from_utf16_lossy(&units[..end])
}

// ------------------------------------------------------------ devmode helpers

fn devmode_new() -> DEVMODEW {
    DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    }
}

/// The DEVMODEW to switch to for `m`: a copy of the FIRST enumerated entry
/// that is listable and describes `m`, so the driver's own frequency, flags
/// and timing details are kept (nothing hand-built). Its position field is
/// dropped from `dmFields` (a mode change must not move the monitor).
pub(crate) fn pick_devmode(enumerated: &[DEVMODEW], m: DisplayMode) -> Option<DEVMODEW> {
    let mut dm = *enumerated
        .iter()
        .find(|d| listable(d) && mode_of(d) == Some(m))?;
    dm.dmFields = DEVMODE_FIELD_FLAGS(dm.dmFields.0 & !DM_POSITION.0);
    Some(dm)
}

/// The mode a DEVMODEW describes, if its fields are in range.
pub(crate) fn mode_of(dm: &DEVMODEW) -> Option<DisplayMode> {
    DisplayMode::checked(dm.dmPelsWidth, dm.dmPelsHeight, dm.dmDisplayFrequency)
}

/// True for a 32-bit colour, non-interlaced mode in the default
/// orientation (the only modes [`list_modes`] offers).
pub(crate) fn listable(dm: &DEVMODEW) -> bool {
    // SAFETY: both unions hold plain integers in every arm, so any bits are
    // a valid value; for a display DEVMODEW these are the arms in use.
    let (flags, orientation) = unsafe {
        (
            dm.Anonymous2.dmDisplayFlags,
            dm.Anonymous1.Anonymous2.dmDisplayOrientation,
        )
    };
    let upright = (dm.dmFields & DM_DISPLAYORIENTATION).0 == 0 || orientation == DMDO_DEFAULT;
    dm.dmBitsPerPel == 32 && flags & DM_INTERLACED.0 == 0 && upright
}

/// Sorted by (w, h, hz) without duplicates.
pub(crate) fn sorted_unique(mut modes: Vec<DisplayMode>) -> Vec<DisplayMode> {
    modes.sort_by_key(|m| (m.w, m.h, m.hz));
    modes.dedup();
    modes
}

fn enum_settings(device: &[u16], which: ENUM_DISPLAY_SETTINGS_MODE) -> Option<DEVMODEW> {
    let mut dm = devmode_new();
    let ok = unsafe {
        EnumDisplaySettingsExW(
            PCWSTR(device.as_ptr()),
            which,
            &mut dm,
            ENUM_DISPLAY_SETTINGS_FLAGS(0),
        )
    };
    ok.as_bool().then_some(dm)
}

// ------------------------------------------------------------------ queries

/// Upper bound on mode indexes probed (a real driver lists a few hundred).
const MAX_MODE_INDEX: u32 = 65_536;
/// Upper bound on display device indexes probed.
const MAX_DEVICES: u32 = 64;

/// One display device known to GDI.
struct DeviceInfo {
    name: String,
    flags: u32,
}

/// The GDI display devices with valid `\\.\DISPLAYn` names.
fn display_devices() -> Vec<DeviceInfo> {
    let mut out = Vec::new();
    for i in 0..MAX_DEVICES {
        let mut dd = DISPLAY_DEVICEW {
            cb: size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        if !unsafe { EnumDisplayDevicesW(PCWSTR::null(), i, &mut dd, 0) }.as_bool() {
            break;
        }
        let name = from_wide(&dd.DeviceName);
        if is_valid_device_name(&name) {
            out.push(DeviceInfo {
                name,
                flags: dd.StateFlags.0,
            });
        }
    }
    out
}

/// The GDI device name (`\\.\DISPLAYn`) of the primary monitor: the device
/// flagged primary by `EnumDisplayDevicesW`, else the device of the monitor
/// at (0,0) if `GetMonitorInfoW` flags it primary.
pub fn primary_device() -> io::Result<String> {
    if let Some(d) = display_devices()
        .into_iter()
        .find(|d| d.flags & DISPLAY_DEVICE_PRIMARY_DEVICE.0 != 0)
    {
        return Ok(d.name);
    }
    const MONITORINFOF_PRIMARY: u32 = 1;
    let hmon = unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) };
    let mut mi = MONITORINFOEXW::default();
    mi.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    let ok = unsafe { GetMonitorInfoW(hmon, &mut mi as *mut MONITORINFOEXW as *mut MONITORINFO) };
    if ok.as_bool() && mi.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0 {
        let name = from_wide(&mi.szDevice);
        if is_valid_device_name(&name) {
            return Ok(name);
        }
    }
    Err(DisplayError::NoPrimary.into())
}

/// Every 32-bit colour, non-interlaced, default-orientation mode the driver
/// lists for `device`, sorted by (w, h, hz) without duplicates.
pub fn list_modes(device: &str) -> io::Result<Vec<DisplayMode>> {
    let wdev = device_wide(device)?;
    let out: Vec<DisplayMode> = enumerate_devmodes(&wdev)
        .iter()
        .filter(|dm| listable(dm))
        .filter_map(mode_of)
        .collect();
    if out.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("no display modes listed for {device}"),
        ));
    }
    Ok(sorted_unique(out))
}

/// Every DEVMODEW the driver enumerates for the device (wide name).
fn enumerate_devmodes(wdev: &[u16]) -> Vec<DEVMODEW> {
    let mut out = Vec::new();
    for i in 0..MAX_MODE_INDEX {
        let Some(dm) = enum_settings(wdev, ENUM_DISPLAY_SETTINGS_MODE(i)) else {
            break;
        };
        out.push(dm);
    }
    out
}

/// The enumerated DEVMODEW for `m` (see [`pick_devmode`]), or `NotListed`.
fn listed_devmode(wdev: &[u16], m: DisplayMode) -> io::Result<DEVMODEW> {
    pick_devmode(&enumerate_devmodes(wdev), m).ok_or_else(|| DisplayError::NotListed(m).into())
}

fn mode_at(device: &str, which: ENUM_DISPLAY_SETTINGS_MODE, what: &str) -> io::Result<DisplayMode> {
    let wdev = device_wide(device)?;
    let dm = enum_settings(&wdev, which).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("no {what} display mode for {device}"),
        )
    })?;
    mode_of(&dm).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{what} display mode of {device} is out of range: {}x{}@{}",
                dm.dmPelsWidth, dm.dmPelsHeight, dm.dmDisplayFrequency
            ),
        )
    })
}

/// The mode `device` is showing now.
pub fn current_mode(device: &str) -> io::Result<DisplayMode> {
    mode_at(device, ENUM_CURRENT_SETTINGS, "current")
}

/// The mode stored in the registry for `device` (the user's own setting,
/// which a reset returns to).
pub fn registry_mode(device: &str) -> io::Result<DisplayMode> {
    mode_at(device, ENUM_REGISTRY_SETTINGS, "registry")
}

// --------------------------------------------------------------- placements

/// Where one active monitor sits on the desktop, and its mode.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MonitorPlacement {
    pub device: String,
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub hz: u32,
    pub primary: bool,
}

/// Placement of every device attached to the desktop, sorted by device.
pub fn current_placements() -> io::Result<Vec<MonitorPlacement>> {
    let mut out = Vec::new();
    for d in display_devices() {
        if d.flags & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP.0 == 0 {
            continue;
        }
        let wdev = device_wide(&d.name)?;
        let Some(dm) = enum_settings(&wdev, ENUM_CURRENT_SETTINGS) else {
            continue;
        };
        // SAFETY: for a display DEVMODEW the second union arm is the one
        // in use; both arms are plain integers, so any bits are valid.
        let pos = unsafe { dm.Anonymous1.Anonymous2.dmPosition };
        out.push(MonitorPlacement {
            device: d.name,
            x: pos.x,
            y: pos.y,
            w: dm.dmPelsWidth,
            h: dm.dmPelsHeight,
            hz: dm.dmDisplayFrequency,
            primary: d.flags & DISPLAY_DEVICE_PRIMARY_DEVICE.0 != 0,
        });
    }
    if out.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "no display attached to the desktop",
        ));
    }
    out.sort();
    Ok(out)
}

/// Same monitors with the same positions, modes and primary flag, in any
/// order.
pub fn placements_equal(a: &[MonitorPlacement], b: &[MonitorPlacement]) -> bool {
    let mut a = a.to_vec();
    let mut b = b.to_vec();
    a.sort();
    b.sort();
    a == b
}

// ----------------------------------------------------------- layout (CCD)

/// Attempts at sizing the CCD buffers (the configuration can change between
/// the size query and the query itself).
const QUERY_ATTEMPTS: usize = 8;

/// The active display paths and modes (`QDC_ONLY_ACTIVE_PATHS`).
fn query_active_config() -> io::Result<(Vec<DISPLAYCONFIG_PATH_INFO>, Vec<DISPLAYCONFIG_MODE_INFO>)>
{
    for _ in 0..QUERY_ATTEMPTS {
        let (mut np, mut nm) = (0u32, 0u32);
        let rc = unsafe { GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut np, &mut nm) };
        if rc != ERROR_SUCCESS {
            return Err(win32_err("GetDisplayConfigBufferSizes", rc.0));
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
        let rc = unsafe {
            QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &mut np,
                paths.as_mut_ptr(),
                &mut nm,
                modes.as_mut_ptr(),
                None,
            )
        };
        if rc == ERROR_SUCCESS {
            // The counts come back as the number of elements written.
            paths.truncate(np as usize);
            modes.truncate(nm as usize);
            return Ok((paths, modes));
        }
        if rc != ERROR_INSUFFICIENT_BUFFER {
            return Err(win32_err("QueryDisplayConfig", rc.0));
        }
    }
    Err(io::Error::other(
        "display configuration kept changing size while being queried",
    ))
}

// `SetDisplayConfig` flag sets. Never the save-to-database flag: nothing may
// be persisted (a source-scan unit test enforces it).

/// Check a supplied configuration without applying it.
pub(crate) fn validate_flags() -> SET_DISPLAY_CONFIG_FLAGS {
    SDC_VALIDATE | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES
}

/// Apply a scaling change:
///
/// - `SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG`: apply exactly the paths
///   and modes given (the current ones with one path's scaling changed).
/// - `SDC_ALLOW_CHANGES`: let Windows adjust details it must.
pub(crate) fn scaling_flags() -> SET_DISPLAY_CONFIG_FLAGS {
    SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES
}

/// Re-apply a captured layout: the scaling flags plus `SDC_NO_OPTIMIZATION`,
/// which forces Windows to really program every path of the snapshot even
/// when it believes the current state already matches. The cost is a full
/// mode set (a flicker on every monitor) on each restore; the benefit is
/// that a restore can never be skipped on a stale belief.
pub(crate) fn layout_restore_flags() -> SET_DISPLAY_CONFIG_FLAGS {
    scaling_flags() | SDC_NO_OPTIMIZATION
}

type Paths = [DISPLAYCONFIG_PATH_INFO];
type Modes = [DISPLAYCONFIG_MODE_INFO];

/// The `SetDisplayConfig` call behind a seam, so the validate-then-apply
/// ordering is unit-testable with fakes.
pub(crate) trait CcdApi {
    /// `SetDisplayConfig` with the supplied arrays; the raw result (0 =
    /// success).
    fn set_config(&self, paths: &Paths, modes: &Modes, flags: SET_DISPLAY_CONFIG_FLAGS) -> i32;
}

/// The real `SetDisplayConfig`.
pub(crate) struct WinCcd;

impl CcdApi for WinCcd {
    fn set_config(&self, paths: &Paths, modes: &Modes, flags: SET_DISPLAY_CONFIG_FLAGS) -> i32 {
        unsafe { SetDisplayConfig(Some(paths), Some(modes), flags) }
    }
}

/// Validate the supplied configuration (no change); a refusal is
/// `ScalingRejected(code)`.
pub(crate) fn validate_config<A: CcdApi>(api: &A, paths: &Paths, modes: &Modes) -> io::Result<()> {
    match api.set_config(paths, modes, validate_flags()) {
        0 => Ok(()),
        code => Err(DisplayError::ScalingRejected(code).into()),
    }
}

/// Apply the supplied configuration with `flags`.
pub(crate) fn apply_config<A: CcdApi>(
    api: &A,
    paths: &Paths,
    modes: &Modes,
    flags: SET_DISPLAY_CONFIG_FLAGS,
) -> io::Result<()> {
    match api.set_config(paths, modes, flags) {
        0 => Ok(()),
        code => Err(win32_err("SetDisplayConfig", code as u32)),
    }
}

/// A change (not a recovery): validate first; if Windows refuses, nothing is
/// applied and the error is `ScalingRejected(code)`.
pub(crate) fn apply_validated<A: CcdApi>(
    api: &A,
    paths: &Paths,
    modes: &Modes,
    flags: SET_DISPLAY_CONFIG_FLAGS,
) -> io::Result<()> {
    validate_config(api, paths, modes)?;
    apply_config(api, paths, modes, flags)
}

/// A RECOVERY (restoring what was there): validate first, but apply even if
/// validation fails, because restoring must always be attempted. Asymmetric
/// with [`apply_validated`] on purpose. Returns `Ok(Some(code))` when the
/// validation refused but the apply succeeded; if the apply fails the error
/// names both results.
pub(crate) fn apply_for_recovery<A: CcdApi>(
    api: &A,
    paths: &Paths,
    modes: &Modes,
    flags: SET_DISPLAY_CONFIG_FLAGS,
) -> io::Result<Option<i32>> {
    let validated = api.set_config(paths, modes, validate_flags());
    match api.set_config(paths, modes, flags) {
        0 => Ok((validated != 0).then_some(validated)),
        code => {
            let os = io::Error::from_raw_os_error(code);
            Err(io::Error::new(
                os.kind(),
                format!("SetDisplayConfig restore: {os} (validation result {validated})"),
            ))
        }
    }
}

/// Recovery apply that logs a refused-but-applied validation to stderr
/// (the only place this module logs: the restore worked, but the refusal is
/// worth seeing).
fn recover_config(paths: &Paths, modes: &Modes, flags: SET_DISPLAY_CONFIG_FLAGS) -> io::Result<()> {
    if let Some(code) = apply_for_recovery(&WinCcd, paths, modes, flags)? {
        eprintln!(
            "p0und display: SetDisplayConfig validation refused the restore (result {code}); applied anyway"
        );
    }
    Ok(())
}

/// The GDI device name (`\\.\DISPLAYn`) of a path's source.
fn source_name(path: &DISPLAYCONFIG_PATH_INFO) -> io::Result<String> {
    let mut req = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
    req.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
    req.header.size = size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
    req.header.adapterId = path.sourceInfo.adapterId;
    req.header.id = path.sourceInfo.id;
    let rc = unsafe { DisplayConfigGetDeviceInfo(&mut req.header) };
    if rc != 0 {
        return Err(win32_err("DisplayConfigGetDeviceInfo", rc as u32));
    }
    Ok(from_wide(&req.viewGdiDeviceName))
}

/// Indexes of the active paths whose source is `device`.
fn paths_of(device: &str, paths: &[DISPLAYCONFIG_PATH_INFO]) -> io::Result<Vec<usize>> {
    let mut out = Vec::new();
    for (i, p) in paths.iter().enumerate() {
        if source_name(p)?.eq_ignore_ascii_case(device) {
            out.push(i);
        }
    }
    if out.is_empty() {
        return Err(DisplayError::NoPath(device.to_string()).into());
    }
    Ok(out)
}

/// The whole active desktop layout: the CCD paths and modes of every
/// active monitor (including each path's scaling), plus a plain record of
/// each monitor's placement.
pub struct LayoutSnapshot {
    paths: Vec<DISPLAYCONFIG_PATH_INFO>,
    modes: Vec<DISPLAYCONFIG_MODE_INFO>,
    placements: Vec<MonitorPlacement>,
}

impl fmt::Debug for LayoutSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LayoutSnapshot")
            .field("paths", &self.paths.len())
            .field("modes", &self.modes.len())
            .field("placements", &self.placements)
            .finish()
    }
}

impl LayoutSnapshot {
    /// Capture the active layout (`QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS)`)
    /// and every monitor's placement.
    pub fn capture() -> io::Result<LayoutSnapshot> {
        let (paths, modes) = query_active_config()?;
        let placements = current_placements()?;
        Ok(LayoutSnapshot {
            paths,
            modes,
            placements,
        })
    }

    /// Each active monitor's position, resolution and refresh at capture.
    pub fn placements(&self) -> &[MonitorPlacement] {
        &self.placements
    }

    /// Re-apply the captured layout (positions, modes and scaling of every
    /// path) with [`layout_restore_flags`]. Validated first, but applied even
    /// if the validation refuses (see [`apply_for_recovery`]).
    pub fn restore(&self) -> io::Result<()> {
        if self.paths.is_empty() {
            return Ok(());
        }
        recover_config(&self.paths, &self.modes, layout_restore_flags())
    }
}

// ------------------------------------------------------------ mode switching

fn change(device: &[u16], dm: Option<&DEVMODEW>, flags: CDS_TYPE) -> io::Result<()> {
    let rc = unsafe {
        ChangeDisplaySettingsExW(
            PCWSTR(device.as_ptr()),
            dm.map(|d| d as *const DEVMODEW),
            None,
            flags,
            None,
        )
    };
    disp_change_result(rc.0).map_err(|c| DisplayError::Change(c).into())
}

/// Switch `device` to `m` temporarily (`CDS_FULLSCREEN`, never the
/// registry) WITHOUT any guard: the caller (the journal) is responsible for
/// restoring. `m` must be listed. The change is tested (`CDS_TEST`) first.
pub(crate) fn apply_mode_unguarded(device: &str, m: DisplayMode) -> io::Result<()> {
    let wdev = device_wide(device)?;
    let dm = listed_devmode(&wdev, m)?;
    change(&wdev, Some(&dm), CDS_TEST)?;
    change(&wdev, Some(&dm), CDS_FULLSCREEN)
}

/// Return `device` to the mode stored in the registry (flags 0, no
/// DEVMODE: the documented way back from a dynamic mode change).
pub(crate) fn reset_to_registry(device: &str) -> io::Result<()> {
    let wdev = device_wide(device)?;
    change(&wdev, None, CDS_TYPE(0))
}

/// Return EVERY display device to its registry settings: no device name,
/// no DEVMODE, flags 0. The registry settings are the user's saved layout
/// (modes AND positions of all monitors), so this also puts back side
/// monitors that a temporary change of the primary shifted. Used by the
/// journal path, whose only record is the primary's mode text.
pub(crate) fn reset_all_to_registry() -> io::Result<()> {
    let rc = unsafe { ChangeDisplaySettingsExW(PCWSTR::null(), None, None, CDS_TYPE(0), None) };
    disp_change_result(rc.0).map_err(|c| DisplayError::Change(c).into())
}

/// The restore steps of a mode guard, behind a seam so their order is
/// unit-testable.
pub(crate) trait RestoreOps {
    /// Device-level reset to the registry mode.
    fn reset_mode(&mut self) -> io::Result<()>;
    /// Re-apply the layout snapshot (positions, modes, scaling).
    fn restore_layout(&mut self) -> io::Result<()>;
    fn current_mode(&mut self) -> io::Result<DisplayMode>;
}

/// Reset the mode, then restore the layout (both always run; the first
/// error is reported), then check ONCE (no loop) that the device shows
/// `original` again, else `ModeNotRestored`.
pub(crate) fn run_restore<R: RestoreOps>(ops: &mut R, original: DisplayMode) -> io::Result<()> {
    let mode = ops.reset_mode();
    let layout = ops.restore_layout();
    mode.and(layout)?;
    let now = ops.current_mode()?;
    if now != original {
        return Err(DisplayError::ModeNotRestored {
            want: original,
            got: now,
        }
        .into());
    }
    Ok(())
}

struct WinRestore<'a> {
    device: &'a str,
    layout: &'a LayoutSnapshot,
}

impl RestoreOps for WinRestore<'_> {
    fn reset_mode(&mut self) -> io::Result<()> {
        reset_to_registry(self.device)
    }
    fn restore_layout(&mut self) -> io::Result<()> {
        self.layout.restore()
    }
    fn current_mode(&mut self) -> io::Result<DisplayMode> {
        current_mode(self.device)
    }
}

/// Shared state of [`ModeGuard`] and [`StretchGuard`]: restores on drop
/// once armed. Never panics (all errors are values). A restore that fails
/// leaves it armed, so `Drop` tries exactly once more.
#[derive(Debug)]
struct Restorer {
    device: String,
    original: DisplayMode,
    layout: LayoutSnapshot,
    armed: bool,
}

impl Restorer {
    fn new(device: &str, original: DisplayMode, layout: LayoutSnapshot) -> Restorer {
        Restorer {
            device: device.to_string(),
            original,
            layout,
            armed: false,
        }
    }

    fn restore_now(&mut self) -> io::Result<()> {
        if !self.armed {
            return Ok(());
        }
        let mut ops = WinRestore {
            device: &self.device,
            layout: &self.layout,
        };
        run_restore(&mut ops, self.original)?;
        self.armed = false;
        Ok(())
    }
}

impl Drop for Restorer {
    fn drop(&mut self) {
        let _ = self.restore_now();
    }
}

/// Restores a temporary mode (and the whole layout) when dropped.
///
/// Do NOT nest this with a standalone [`ScalingGuard`]: each captures its
/// own snapshot, so dropping them in the wrong order puts a changed value
/// back. To change mode and scaling together use [`StretchGuard`] (Task 24
/// does).
#[derive(Debug)]
pub struct ModeGuard(Restorer);

impl ModeGuard {
    pub fn device(&self) -> &str {
        &self.0.device
    }

    /// The mode the device showed before the switch.
    pub fn original(&self) -> DisplayMode {
        self.0.original
    }

    /// The layout captured before the switch.
    pub fn layout(&self) -> &LayoutSnapshot {
        &self.0.layout
    }

    /// Reset the device's registry mode, re-apply the captured layout, then
    /// check the device shows the original mode again. If this fails,
    /// `Drop` tries once more.
    pub fn restore(mut self) -> io::Result<()> {
        self.0.restore_now()
    }
}

/// Switch `device` to the listed mode `m` temporarily.
///
/// Refuses an unlisted mode with `NotListed` before anything changes. Then
/// captures the layout, tests the change (`CDS_TEST`), arms the guard and
/// switches with `CDS_FULLSCREEN` (temporary, the registry is never
/// written). A change refused by the test leaves nothing to restore (no
/// flicker). The guard restores on `restore()` or drop (also in a panic).
pub fn set_temporary_mode(device: &str, m: DisplayMode) -> io::Result<ModeGuard> {
    let wdev = device_wide(device)?;
    let dm = listed_devmode(&wdev, m)?;
    let original = current_mode(device)?;
    let mut guard = ModeGuard(Restorer::new(device, original, LayoutSnapshot::capture()?));
    change(&wdev, Some(&dm), CDS_TEST)?;
    guard.0.armed = true;
    change(&wdev, Some(&dm), CDS_FULLSCREEN)?;
    Ok(guard)
}

// ----------------------------------------------------------------- scaling

/// The Windows `DISPLAYCONFIG_SCALING` value for `s`.
pub(crate) fn scaling_to_raw(s: Scaling) -> i32 {
    match s {
        Scaling::Identity => DISPLAYCONFIG_SCALING_IDENTITY.0,
        Scaling::Centered => DISPLAYCONFIG_SCALING_CENTERED.0,
        Scaling::Stretched => DISPLAYCONFIG_SCALING_STRETCHED.0,
        Scaling::AspectCentered => DISPLAYCONFIG_SCALING_ASPECTRATIOCENTEREDMAX.0,
    }
}

/// Our [`Scaling`] for a Windows value; `None` for `PREFERRED` (128),
/// `CUSTOM` (5) and anything unknown.
pub(crate) fn scaling_from_raw(raw: i32) -> Option<Scaling> {
    Scaling::ALL.into_iter().find(|&s| scaling_to_raw(s) == raw)
}

/// The raw `DISPLAYCONFIG_SCALING` of the first active path of `device`.
pub fn current_scaling_raw(device: &str) -> io::Result<i32> {
    device_wide(device)?;
    let (paths, _) = query_active_config()?;
    let idx = paths_of(device, &paths)?;
    Ok(paths[idx[0]].targetInfo.scaling.0)
}

/// The Windows-level scaling of `device`'s active path; `None` when Windows
/// reports a value outside [`Scaling`] (preferred, custom).
pub fn current_scaling(device: &str) -> io::Result<Option<Scaling>> {
    current_scaling_raw(device).map(scaling_from_raw)
}

/// The current configuration with every active path of `device` set to
/// `raw`, and the previous value (of the first path). `None` for the
/// configuration if nothing would change.
struct ScalingChange {
    paths: Vec<DISPLAYCONFIG_PATH_INFO>,
    modes: Vec<DISPLAYCONFIG_MODE_INFO>,
    previous: i32,
    needed: bool,
}

fn scaling_change(device: &str, raw: i32) -> io::Result<ScalingChange> {
    device_wide(device)?;
    let (mut paths, modes) = query_active_config()?;
    let idx = paths_of(device, &paths)?;
    let previous = paths[idx[0]].targetInfo.scaling.0;
    let needed = !idx.iter().all(|&i| paths[i].targetInfo.scaling.0 == raw);
    for &i in &idx {
        paths[i].targetInfo.scaling = DISPLAYCONFIG_SCALING(raw);
    }
    Ok(ScalingChange {
        paths,
        modes,
        previous,
        needed,
    })
}

/// Restores the previous scaling when dropped.
///
/// Do NOT nest this with a standalone [`ModeGuard`] (see there); Task 24
/// uses [`StretchGuard`].
#[derive(Debug)]
pub struct ScalingGuard {
    device: String,
    previous: i32,
    done: bool,
}

impl ScalingGuard {
    /// The raw `DISPLAYCONFIG_SCALING` value that will be restored.
    pub fn previous_raw(&self) -> i32 {
        self.previous
    }

    /// Restore the previous scaling (a recovery: applied even if the
    /// validation refuses). If this fails, `Drop` tries once more.
    pub fn restore(mut self) -> io::Result<()> {
        self.restore_now()
    }

    fn restore_now(&mut self) -> io::Result<()> {
        if self.done {
            return Ok(());
        }
        let c = scaling_change(&self.device, self.previous)?;
        if c.needed {
            recover_config(&c.paths, &c.modes, scaling_flags())?;
        }
        self.done = true;
        Ok(())
    }
}

impl Drop for ScalingGuard {
    fn drop(&mut self) {
        let _ = self.restore_now();
    }
}

/// Set the Windows-level scaling intent of `device`'s active path(s)
/// (`DISPLAYCONFIG_PATH_TARGET_INFO.scaling`) via `SetDisplayConfig` with
/// the supplied configuration and WITHOUT saving to the database. The
/// configuration is validated first (`SDC_VALIDATE`); a refusal is
/// `ScalingRejected(code)` and nothing is applied. The guard restores the
/// previous value on `restore()` or drop.
///
/// With NVIDIA drivers the "perform scaling on: GPU / display" choice and
/// the driver's own scaling mode live in the driver, not here; that is a
/// Task 22/24 concern. This sets only what Windows asks the driver for, and
/// a driver may ignore it (notably at the native resolution).
pub fn set_scaling(device: &str, s: Scaling) -> io::Result<ScalingGuard> {
    let c = scaling_change(device, scaling_to_raw(s))?;
    if c.needed {
        apply_validated(&WinCcd, &c.paths, &c.modes, scaling_flags())?;
    }
    Ok(ScalingGuard {
        device: device.to_string(),
        previous: c.previous,
        done: false,
    })
}

// ------------------------------------------------------------ stretch guard

/// A temporary mode and/or scaling change of one device, restored as ONE
/// unit. This is what Task 24 uses (not nested [`ModeGuard`] and
/// [`ScalingGuard`]).
///
/// ONE [`LayoutSnapshot`] is captured before any change; it holds the
/// original positions, modes and scaling of every monitor. Restore (on
/// `restore()` or drop, best effort, idempotent, never panics): reset the
/// device to its registry mode, then re-apply the snapshot (which also puts
/// the original scaling back), then check the original mode once. The first
/// error is reported.
#[derive(Debug)]
pub struct StretchGuard(Restorer);

impl StretchGuard {
    /// Capture the layout, then (optionally) switch `device` to the listed
    /// `mode` (`CDS_TEST`, then `CDS_FULLSCREEN`; unlisted is `NotListed`
    /// before anything changes), then (optionally) set `scaling` on its
    /// path(s) in the configuration that is current AFTER the mode change
    /// (validated first; a refusal is `ScalingRejected` and, if the mode was
    /// already switched, the guard restores it as it drops).
    ///
    /// The guard is armed only right before the first real change, so a
    /// refusal before that leaves the desktop untouched.
    pub fn apply(
        device: &str,
        mode: Option<DisplayMode>,
        scaling: Option<Scaling>,
    ) -> io::Result<StretchGuard> {
        let wdev = device_wide(device)?;
        let dm = match mode {
            Some(m) => Some(listed_devmode(&wdev, m)?),
            None => None,
        };
        let original = current_mode(device)?;
        let mut guard = StretchGuard(Restorer::new(device, original, LayoutSnapshot::capture()?));
        if let Some(dm) = dm {
            change(&wdev, Some(&dm), CDS_TEST)?;
            guard.0.armed = true;
            change(&wdev, Some(&dm), CDS_FULLSCREEN)?;
        }
        if let Some(s) = scaling {
            let c = scaling_change(device, scaling_to_raw(s))?;
            if c.needed {
                validate_config(&WinCcd, &c.paths, &c.modes)?;
                guard.0.armed = true;
                apply_config(&WinCcd, &c.paths, &c.modes, scaling_flags())?;
            }
        }
        Ok(guard)
    }

    pub fn device(&self) -> &str {
        &self.0.device
    }

    /// The mode the device showed before.
    pub fn original(&self) -> DisplayMode {
        self.0.original
    }

    /// The single layout captured before any change.
    pub fn layout(&self) -> &LayoutSnapshot {
        &self.0.layout
    }

    /// True if anything was changed (and so will be restored).
    pub fn is_armed(&self) -> bool {
        self.0.armed
    }

    /// Restore now (see the type docs). If this fails, `Drop` tries once
    /// more.
    pub fn restore(mut self) -> io::Result<()> {
        self.0.restore_now()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(w: u32, h: u32, hz: u32) -> DisplayMode {
        DisplayMode { w, h, hz }
    }

    #[test]
    fn device_name_validation() {
        for good in [
            r"\\.\DISPLAY1",
            r"\\.\DISPLAY2",
            r"\\.\DISPLAY12",
            r"\\.\DISPLAY999",
        ] {
            assert!(is_valid_device_name(good), "{good}");
        }
        for bad in [
            "",
            r"\\.\DISPLAY",
            r"\\.\DISPLAY1000",
            r"\\.\display1",
            r"\\.\DISPLAY1 ",
            r" \\.\DISPLAY1",
            r"\\.\DISPLAY1\Monitor0",
            r"\\.\DISPLAYx",
            r"\\.\DISPLAY-1",
            r"\\?\DISPLAY1",
            r"\\.\DISPLAY1\0",
            "\\\\.\\DISPLAY1\0",
            "DISPLAY1",
            r"C:\Windows",
            r"\\.\DISPLAY１",
        ] {
            assert!(!is_valid_device_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn invalid_device_is_refused_with_a_typed_error_before_any_call() {
        for bad in ["", "DISPLAY1", r"\\.\PhysicalDrive0"] {
            let e = list_modes(bad).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
            assert_eq!(
                display_error(&e),
                Some(&DisplayError::InvalidDevice(bad.to_string()))
            );
            assert!(current_mode(bad).is_err());
            assert!(set_temporary_mode(bad, m(1440, 1080, 60)).is_err());
            assert!(set_scaling(bad, Scaling::Stretched).is_err());
            assert!(reset_to_registry(bad).is_err());
            assert!(apply_mode_unguarded(bad, m(1440, 1080, 60)).is_err());
        }
    }

    #[test]
    fn not_listed_is_invalid_input_and_downcastable() {
        let e: io::Error = DisplayError::NotListed(m(1234, 567, 77)).into();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(
            display_error(&e),
            Some(&DisplayError::NotListed(m(1234, 567, 77)))
        );
        assert!(e.to_string().contains("1234x567@77"), "{e}");
        assert_eq!(display_error(&io::Error::other("plain")), None);
    }

    #[test]
    fn disp_change_codes() {
        assert_eq!(disp_change_result(0), Ok(()));
        for (code, want) in [
            (1, DispChange::Restart),
            (-1, DispChange::Failed),
            (-2, DispChange::BadMode),
            (-3, DispChange::NotUpdated),
            (-4, DispChange::BadFlags),
            (-5, DispChange::BadParam),
            (-6, DispChange::BadDualView),
            (-7, DispChange::Unknown(-7)),
            (2, DispChange::Unknown(2)),
        ] {
            assert_eq!(disp_change_result(code), Err(want), "{code}");
        }
    }

    #[test]
    fn scaling_constants_map_both_ways() {
        for (s, raw) in [
            (Scaling::Identity, 1),
            (Scaling::Centered, 2),
            (Scaling::Stretched, 3),
            (Scaling::AspectCentered, 4),
        ] {
            assert_eq!(scaling_to_raw(s), raw);
            assert_eq!(scaling_from_raw(raw), Some(s));
        }
        assert_eq!(
            scaling_to_raw(Scaling::Identity),
            DISPLAYCONFIG_SCALING_IDENTITY.0
        );
        assert_eq!(
            scaling_to_raw(Scaling::Centered),
            DISPLAYCONFIG_SCALING_CENTERED.0
        );
        assert_eq!(
            scaling_to_raw(Scaling::Stretched),
            DISPLAYCONFIG_SCALING_STRETCHED.0
        );
        assert_eq!(
            scaling_to_raw(Scaling::AspectCentered),
            DISPLAYCONFIG_SCALING_ASPECTRATIOCENTEREDMAX.0
        );
        for raw in [0, 5, 128, -1, 6] {
            assert_eq!(scaling_from_raw(raw), None, "{raw}");
        }
    }

    use windows::Win32::Graphics::Gdi::{
        DM_BITSPERPEL, DM_DISPLAYFLAGS, DM_DISPLAYFREQUENCY, DM_PELSHEIGHT, DM_PELSWIDTH,
    };

    /// A fabricated enumerated DEVMODEW; `tag` goes in `dmDriverVersion` so
    /// tests can tell entries apart.
    fn fake_dm(w: u32, h: u32, hz: u32, tag: u16) -> DEVMODEW {
        DEVMODEW {
            dmDriverVersion: tag,
            dmFields: DM_PELSWIDTH
                | DM_PELSHEIGHT
                | DM_DISPLAYFREQUENCY
                | DM_BITSPERPEL
                | DM_DISPLAYFLAGS
                | DM_POSITION,
            dmBitsPerPel: 32,
            dmPelsWidth: w,
            dmPelsHeight: h,
            dmDisplayFrequency: hz,
            ..devmode_new()
        }
    }

    #[test]
    fn devmode_plumbing() {
        let dm = fake_dm(1440, 1080, 200, 0);
        assert_eq!(dm.dmSize as usize, size_of::<DEVMODEW>());
        assert_eq!(mode_of(&dm), Some(m(1440, 1080, 200)));
        assert!(listable(&dm));

        let mut low = dm;
        low.dmBitsPerPel = 16;
        assert!(!listable(&low));

        let mut inter = dm;
        inter.Anonymous2.dmDisplayFlags = DM_INTERLACED.0;
        assert!(!listable(&inter));

        let mut rotated = dm;
        rotated.dmFields |= DM_DISPLAYORIENTATION;
        rotated.Anonymous1.Anonymous2.dmDisplayOrientation.0 = 1;
        assert!(!listable(&rotated));
        let mut upright = dm;
        upright.dmFields |= DM_DISPLAYORIENTATION;
        upright.Anonymous1.Anonymous2.dmDisplayOrientation = DMDO_DEFAULT;
        assert!(listable(&upright));

        let mut zero_hz = dm;
        zero_hz.dmDisplayFrequency = 0;
        assert_eq!(mode_of(&zero_hz), None);
        let mut huge = dm;
        huge.dmPelsWidth = 100_000;
        assert_eq!(mode_of(&huge), None);
    }

    #[test]
    fn pick_devmode_copies_the_first_listable_enumerated_entry() {
        let mut interlaced = fake_dm(1440, 1080, 200, 1);
        interlaced.Anonymous2.dmDisplayFlags = DM_INTERLACED.0;
        let mut low_bpp = fake_dm(1440, 1080, 200, 2);
        low_bpp.dmBitsPerPel = 16;
        let good = fake_dm(1440, 1080, 200, 3);
        let later = fake_dm(1440, 1080, 200, 4);
        let other = fake_dm(1920, 1080, 200, 5);
        let list = [other, interlaced, low_bpp, good, later];

        let got = pick_devmode(&list, m(1440, 1080, 200)).expect("picked");
        assert_eq!(got.dmDriverVersion, 3, "first non-interlaced 32 bpp entry");
        // Copied, not rebuilt: the enumerated fields stay, except position.
        assert_eq!(got.dmFields.0, good.dmFields.0 & !DM_POSITION.0);
        assert_eq!(got.dmFields & DM_DISPLAYFLAGS, DM_DISPLAYFLAGS);
        assert_eq!(
            (
                got.dmPelsWidth,
                got.dmPelsHeight,
                got.dmDisplayFrequency,
                got.dmBitsPerPel
            ),
            (1440, 1080, 200, 32)
        );
        assert_eq!(
            pick_devmode(&list, m(1920, 1080, 200)).map(|d| d.dmDriverVersion),
            Some(5)
        );
        assert!(pick_devmode(&list, m(1440, 1080, 60)).is_none());
        assert!(pick_devmode(&[interlaced, low_bpp], m(1440, 1080, 200)).is_none());
        assert!(pick_devmode(&[], m(1440, 1080, 200)).is_none());
    }

    #[test]
    fn modes_are_sorted_and_deduplicated() {
        let got = sorted_unique(vec![
            m(1920, 1080, 200),
            m(1440, 1080, 60),
            m(1920, 1080, 60),
            m(1440, 1080, 60),
            m(1280, 1024, 75),
            m(1920, 1080, 200),
        ]);
        assert_eq!(
            got,
            vec![
                m(1280, 1024, 75),
                m(1440, 1080, 60),
                m(1920, 1080, 60),
                m(1920, 1080, 200)
            ]
        );
    }

    fn p(device: &str, x: i32, w: u32, primary: bool) -> MonitorPlacement {
        MonitorPlacement {
            device: device.to_string(),
            x,
            y: 0,
            w,
            h: 1080,
            hz: 60,
            primary,
        }
    }

    #[test]
    fn placement_equality_ignores_order_only() {
        let a = vec![
            p(r"\\.\DISPLAY1", 0, 1920, true),
            p(r"\\.\DISPLAY2", 1920, 1920, false),
            p(r"\\.\DISPLAY3", -1920, 1920, false),
        ];
        let mut b = a.clone();
        b.reverse();
        assert!(placements_equal(&a, &b));
        let mut moved = a.clone();
        moved[1].x = 1440;
        assert!(!placements_equal(&a, &moved));
        let mut resized = a.clone();
        resized[0].w = 1440;
        assert!(!placements_equal(&a, &resized));
        let mut hz = a.clone();
        hz[2].hz = 144;
        assert!(!placements_equal(&a, &hz));
        let mut prim = a.clone();
        prim[0].primary = false;
        assert!(!placements_equal(&a, &prim));
        assert!(!placements_equal(&a, &a[..2]));
        let mut dup = a.clone();
        dup[2] = dup[1].clone();
        assert!(!placements_equal(&a, &dup));
        assert!(placements_equal(&[], &[]));
    }

    /// The non-test source of the display backends never names a flag that
    /// persists anything.
    #[test]
    fn source_never_names_persisting_flags() {
        for (file, src) in [
            ("display.rs", include_str!("display.rs")),
            ("displaystate.rs", include_str!("displaystate.rs")),
        ] {
            let code = src.split("#[cfg(test)]").next().unwrap_or(src);
            for needle in [
                "UPDATEREGISTRY",
                "CDS_GLOBAL",
                "SAVE_TO_DATABASE",
                "CDS_SET_PRIMARY",
            ] {
                assert!(!code.contains(needle), "{file} names {needle}");
            }
        }
    }

    #[test]
    fn flag_sets_are_exact_and_never_persist() {
        use windows::Win32::Devices::Display::SDC_SAVE_TO_DATABASE;
        assert_eq!(
            layout_restore_flags(),
            SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES | SDC_NO_OPTIMIZATION
        );
        assert_eq!(
            scaling_flags(),
            SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES
        );
        assert_eq!(
            validate_flags(),
            SDC_VALIDATE | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES
        );
        assert_eq!(
            validate_flags().0 & SDC_APPLY.0,
            0,
            "validate never applies"
        );
        for f in [layout_restore_flags(), scaling_flags(), validate_flags()] {
            assert_eq!(f.0 & SDC_SAVE_TO_DATABASE.0, 0);
        }
    }

    /// Scripted `SetDisplayConfig`: answers by flag kind, records every call.
    struct FakeCcd {
        validate_rc: i32,
        apply_rc: i32,
        calls: std::cell::RefCell<Vec<SET_DISPLAY_CONFIG_FLAGS>>,
    }

    impl FakeCcd {
        fn new(validate_rc: i32, apply_rc: i32) -> FakeCcd {
            FakeCcd {
                validate_rc,
                apply_rc,
                calls: Default::default(),
            }
        }
        fn calls(&self) -> Vec<SET_DISPLAY_CONFIG_FLAGS> {
            self.calls.borrow().clone()
        }
    }

    impl CcdApi for FakeCcd {
        fn set_config(&self, _p: &Paths, _m: &Modes, flags: SET_DISPLAY_CONFIG_FLAGS) -> i32 {
            self.calls.borrow_mut().push(flags);
            if flags.0 & SDC_VALIDATE.0 != 0 {
                self.validate_rc
            } else {
                self.apply_rc
            }
        }
    }

    fn cfg() -> (Vec<DISPLAYCONFIG_PATH_INFO>, Vec<DISPLAYCONFIG_MODE_INFO>) {
        (
            vec![DISPLAYCONFIG_PATH_INFO::default()],
            vec![DISPLAYCONFIG_MODE_INFO::default(); 2],
        )
    }

    #[test]
    fn scaling_change_validates_before_applying() {
        let (p, md) = cfg();
        let api = FakeCcd::new(0, 0);
        apply_validated(&api, &p, &md, scaling_flags()).expect("ok");
        assert_eq!(api.calls(), vec![validate_flags(), scaling_flags()]);
    }

    #[test]
    fn rejected_scaling_validation_applies_nothing() {
        let (p, md) = cfg();
        let api = FakeCcd::new(87, 0); // ERROR_INVALID_PARAMETER
        let e = apply_validated(&api, &p, &md, scaling_flags()).unwrap_err();
        assert_eq!(display_error(&e), Some(&DisplayError::ScalingRejected(87)));
        assert_eq!(
            api.calls(),
            vec![validate_flags()],
            "no apply after a refusal"
        );
    }

    #[test]
    fn restore_applies_even_when_validation_fails() {
        let (p, md) = cfg();
        let api = FakeCcd::new(87, 0);
        let r = apply_for_recovery(&api, &p, &md, layout_restore_flags()).expect("applied");
        assert_eq!(r, Some(87), "validation failure is reported");
        assert_eq!(api.calls(), vec![validate_flags(), layout_restore_flags()]);

        let api = FakeCcd::new(0, 0);
        assert_eq!(
            apply_for_recovery(&api, &p, &md, layout_restore_flags()).expect("ok"),
            None
        );
        assert_eq!(api.calls(), vec![validate_flags(), layout_restore_flags()]);

        let api = FakeCcd::new(87, 31);
        let e = apply_for_recovery(&api, &p, &md, layout_restore_flags()).unwrap_err();
        assert!(e.to_string().contains("validation result 87"), "{e}");
    }

    /// Scripted restore steps recording their order.
    struct FakeRestore {
        log: Vec<&'static str>,
        reset: io::Result<()>,
        layout: io::Result<()>,
        now: DisplayMode,
    }

    impl FakeRestore {
        fn ok(now: DisplayMode) -> FakeRestore {
            FakeRestore {
                log: vec![],
                reset: Ok(()),
                layout: Ok(()),
                now,
            }
        }
    }

    impl RestoreOps for FakeRestore {
        fn reset_mode(&mut self) -> io::Result<()> {
            self.log.push("reset_mode");
            std::mem::replace(&mut self.reset, Ok(()))
        }
        fn restore_layout(&mut self) -> io::Result<()> {
            self.log.push("restore_layout");
            std::mem::replace(&mut self.layout, Ok(()))
        }
        fn current_mode(&mut self) -> io::Result<DisplayMode> {
            self.log.push("current_mode");
            Ok(self.now)
        }
    }

    #[test]
    fn restore_resets_mode_then_layout_then_checks_once() {
        let native = m(1920, 1080, 200);
        let mut ops = FakeRestore::ok(native);
        run_restore(&mut ops, native).expect("ok");
        assert_eq!(
            ops.log,
            vec!["reset_mode", "restore_layout", "current_mode"]
        );
    }

    #[test]
    fn restore_reports_the_first_error_but_runs_both_steps() {
        let native = m(1920, 1080, 200);
        let mut ops = FakeRestore::ok(native);
        ops.reset = Err(DisplayError::Change(DispChange::Failed).into());
        ops.layout = Err(io::Error::other("layout"));
        let e = run_restore(&mut ops, native).unwrap_err();
        assert_eq!(
            display_error(&e),
            Some(&DisplayError::Change(DispChange::Failed))
        );
        assert_eq!(ops.log, vec!["reset_mode", "restore_layout"]);
    }

    #[test]
    fn restore_to_a_wrong_mode_is_an_error_not_a_loop() {
        let native = m(1920, 1080, 200);
        let mut ops = FakeRestore::ok(m(1440, 1080, 200));
        let e = run_restore(&mut ops, native).unwrap_err();
        assert_eq!(
            display_error(&e),
            Some(&DisplayError::ModeNotRestored {
                want: native,
                got: m(1440, 1080, 200)
            })
        );
        assert_eq!(ops.log.iter().filter(|s| **s == "current_mode").count(), 1);
    }
}
