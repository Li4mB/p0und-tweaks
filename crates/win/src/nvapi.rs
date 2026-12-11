//! NVIDIA driver API (NVAPI): digital vibrance and driver display scaling.
//!
//! NVAPI is NVIDIA's public driver API, the interface NVIDIA Control Panel
//! and tools such as VibranceGUI use. `nvapi64.dll` is loaded BY NAME FROM
//! THE SYSTEM FOLDER only (`LOAD_LIBRARY_SEARCH_SYSTEM32`), and every entry
//! point is fetched through its exported `nvapi_QueryInterface(id)`. Nothing
//! here touches any other process.
//!
//! - [`Nvapi::load`]: load + `NvAPI_Initialize`; no NVIDIA driver (or one too
//!   old) is [`NvapiError::NotSupported`]. `Drop` calls `NvAPI_Unload` and
//!   frees the library.
//! - Displays: [`Nvapi::displays`], [`Nvapi::display_for_device`]
//!   (Windows device name `\\.\DISPLAYn` -> NVAPI display id).
//! - Vibrance: [`Nvapi::vibrance`] / [`Nvapi::set_vibrance`], the
//!   "Digital Vibrance" slider of NVIDIA Control Panel
//!   (`NvAPI_GetDVCInfoEx` / `NvAPI_SetDVCLevelEx`, falling back to the
//!   older `NvAPI_GetDVCInfo` / `NvAPI_SetDVCLevel`). The change is live and
//!   NOT persisted by us; the journal restores it.
//! - Scaling: [`Nvapi::scaling`] / [`Nvapi::set_scaling`] through
//!   `NvAPI_DISP_GetDisplayConfig` / `NvAPI_DISP_SetDisplayConfig`: get the
//!   current configuration, change ONLY the `scaling` field of the matching
//!   target, set it back. Applied with flags `0`: the save-to-persistence
//!   flag (`0x2` in `NV_DISPLAYCONFIG_FLAGS`) is never set, so nothing is
//!   written to the driver's persistent store by us. The returned
//!   [`NvScalingGuard`] replays the driver's OWN reported configuration
//!   (the whole advanced target info it read before the change). The
//!   driver groups several settings under one reported value (2/3/5/8 read
//!   back as 3, 1/6/7 as 7 on driver 617.14), so neither the read-back nor
//!   the restore proves the user's real setting; the user's eye check
//!   ("1440x1080 fills the screen", Task 24) is the verification.
//!
//! THREADING: [`Nvapi`] is `Send` but NOT `Sync` and NOT thread-safe; use it
//! from one thread at a time (for example behind a `Mutex`).
//!
//! # Interface IDs (provenance)
//!
//! NVAPI functions are not exported by name; `nvapi_QueryInterface` maps a
//! 32-bit ID to a function pointer. Every ID below is copied from a public
//! source cited next to it:
//!
//! - `[NV]`: NVIDIA's open-source NVAPI SDK, `nvapi_interface.h`
//!   (<https://github.com/NVIDIA/nvapi/blob/main/nvapi_interface.h>, commit
//!   51e5aae4bc40c3ccd3fb7d4dfd94256e7bfc496e); struct layouts and status
//!   codes from `nvapi.h` / `nvapi_lite_common.h` of the same commit.
//! - `[RS]`: nvapi-rs, `sys/src/nvid.rs`
//!   (<https://github.com/arcnmx/nvapi-rs/blob/master/sys/src/nvid.rs>).
//! - `[AHK]`: jNizM/NVIDIA_NvAPI, `src/Class_NvAPI.ahk`
//!   (<https://github.com/jNizM/NVIDIA_NvAPI/blob/master/src/Class_NvAPI.ahk>),
//!   which also documents the DVC call signatures and struct layouts
//!   (`NV_DISPLAY_DVC_INFO` 16 bytes, `NV_DISPLAY_DVC_INFO_EX` 20 bytes,
//!   version `size | 0x10000`, arguments `(display handle, output id 0,
//!   info*)`).
//!
//! The DVC functions are not in NVIDIA's public header; their IDs come from
//! the two independent open-source projects `[RS]` and `[AHK]`, which agree.

use std::ffi::{c_char, c_void, CStr, CString};
use std::ptr::null_mut;
use std::sync::{Mutex, OnceLock};

use p0und_core::display::NvScaling;

use windows::core::{s, w};
use windows::Win32::Foundation::{FreeLibrary, HMODULE};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
};

use crate::display::{is_valid_device_name, primary_device};

// ------------------------------------------------------------- interface IDs

/// `NvAPI_Initialize` `[NV]` (also `[AHK]`).
const ID_INITIALIZE: u32 = 0x0150_e828;
/// `NvAPI_Unload` `[NV]` (also `[AHK]`).
const ID_UNLOAD: u32 = 0xd22b_dd7e;
/// `NvAPI_EnumNvidiaDisplayHandle` `[NV]`.
const ID_ENUM_NVIDIA_DISPLAY_HANDLE: u32 = 0x9abd_d40d;
/// `NvAPI_GetAssociatedNvidiaDisplayHandle` `[NV]`.
const ID_GET_ASSOCIATED_NVIDIA_DISPLAY_HANDLE: u32 = 0x35c2_9134;
/// `NvAPI_GetAssociatedNvidiaDisplayName` `[NV]`.
const ID_GET_ASSOCIATED_NVIDIA_DISPLAY_NAME: u32 = 0x22a7_8b05;
/// `NvAPI_DISP_GetDisplayIdByDisplayName` `[NV]`.
const ID_DISP_GET_DISPLAY_ID_BY_DISPLAY_NAME: u32 = 0xae45_7190;
/// `NvAPI_DISP_GetDisplayConfig` `[NV]`.
const ID_DISP_GET_DISPLAY_CONFIG: u32 = 0x11ab_ccf8;
/// `NvAPI_DISP_SetDisplayConfig` `[NV]`.
const ID_DISP_SET_DISPLAY_CONFIG: u32 = 0x5d8c_f8de;
/// `NvAPI_GetDVCInfoEx` `[RS]` `[AHK]` (not in NVIDIA's public header).
const ID_GET_DVC_INFO_EX: u32 = 0x0e45_002d;
/// `NvAPI_SetDVCLevelEx` `[RS]` `[AHK]` (not in NVIDIA's public header).
const ID_SET_DVC_LEVEL_EX: u32 = 0x4a82_c2b1;
/// `NvAPI_GetDVCInfo` `[RS]` `[AHK]` (not in NVIDIA's public header).
const ID_GET_DVC_INFO: u32 = 0x4085_de45;
/// `NvAPI_SetDVCLevel` `[RS]` `[AHK]` (not in NVIDIA's public header).
const ID_SET_DVC_LEVEL: u32 = 0x1724_09b4;

// ------------------------------------------------------------ status codes

/// `NvAPI_Status` values used here (`nvapi_lite_common.h` `[NV]`).
mod status {
    pub const OK: i32 = 0;
    pub const ERROR: i32 = -1;
    pub const LIBRARY_NOT_FOUND: i32 = -2;
    pub const NO_IMPLEMENTATION: i32 = -3;
    pub const API_NOT_INITIALIZED: i32 = -4;
    pub const INVALID_ARGUMENT: i32 = -5;
    pub const NVIDIA_DEVICE_NOT_FOUND: i32 = -6;
    pub const END_ENUMERATION: i32 = -7;
    pub const INVALID_HANDLE: i32 = -8;
    pub const INCOMPATIBLE_STRUCT_VERSION: i32 = -9;
    pub const EXPECTED_DISPLAY_HANDLE: i32 = -102;
    pub const NOT_SUPPORTED: i32 = -104;
    pub const DEVICE_BUSY: i32 = -108;
    pub const FUNCTION_NOT_FOUND: i32 = -136;
}

/// Header name of an `NvAPI_Status` (for messages).
pub fn status_name(code: i32) -> &'static str {
    match code {
        status::OK => "NVAPI_OK",
        status::ERROR => "NVAPI_ERROR",
        status::LIBRARY_NOT_FOUND => "NVAPI_LIBRARY_NOT_FOUND",
        status::NO_IMPLEMENTATION => "NVAPI_NO_IMPLEMENTATION",
        status::API_NOT_INITIALIZED => "NVAPI_API_NOT_INITIALIZED",
        status::INVALID_ARGUMENT => "NVAPI_INVALID_ARGUMENT",
        status::NVIDIA_DEVICE_NOT_FOUND => "NVAPI_NVIDIA_DEVICE_NOT_FOUND",
        status::END_ENUMERATION => "NVAPI_END_ENUMERATION",
        status::INVALID_HANDLE => "NVAPI_INVALID_HANDLE",
        status::INCOMPATIBLE_STRUCT_VERSION => "NVAPI_INCOMPATIBLE_STRUCT_VERSION",
        status::EXPECTED_DISPLAY_HANDLE => "NVAPI_EXPECTED_DISPLAY_HANDLE",
        status::NOT_SUPPORTED => "NVAPI_NOT_SUPPORTED",
        status::DEVICE_BUSY => "NVAPI_DEVICE_BUSY",
        status::FUNCTION_NOT_FOUND => "NVAPI_FUNCTION_NOT_FOUND",
        _ => "NVAPI status",
    }
}

// ------------------------------------------------------------------ errors

/// What went wrong in an NVAPI call.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NvapiError {
    /// No NVIDIA driver, the driver lacks the function, or a structure
    /// version it does not accept. The feature is unavailable; fall back to
    /// the guided NVIDIA Control Panel step.
    #[error("NVAPI feature not supported: {0}")]
    NotSupported(String),
    /// The device name is not `\\.\DISPLAY<digits>`.
    #[error("not a display device name: {0:?}")]
    InvalidDevice(String),
    /// The display is not driven by the NVIDIA GPU, or no such target.
    #[error("display not found: {0}")]
    NotFound(String),
    /// A vibrance level outside the driver's range; nothing was changed.
    #[error("vibrance level {level} is outside the driver range {min}..={max}")]
    OutOfRange { level: i32, min: i32, max: i32 },
    /// A scaling that may not be requested (`Default` = "no change",
    /// `Customized` = "for future use"); nothing was changed.
    #[error("NV_SCALING {0:?} cannot be requested")]
    InvalidScaling(NvScaling),
    /// A step after the apply failed; the message names the best-effort
    /// restore's outcome. The display state may have changed.
    #[error("{0}")]
    AfterApply(String),
    /// The driver reported an `NV_SCALING` value the header does not define.
    #[error("the driver reports NV_SCALING value {0}, which nvapi.h does not define")]
    UnknownValue(u32),
    /// Any other failing status.
    #[error("{call} failed: {} ({status})", status_name(*status))]
    Status { call: &'static str, status: i32 },
}

pub type NvResult<T> = Result<T, NvapiError>;

/// `Ok` for `NVAPI_OK`; "the driver cannot do this" statuses become
/// [`NvapiError::NotSupported`], the rest [`NvapiError::Status`].
pub(crate) fn check(code: i32, call: &'static str) -> NvResult<()> {
    match code {
        status::OK => Ok(()),
        status::LIBRARY_NOT_FOUND
        | status::NO_IMPLEMENTATION
        | status::NVIDIA_DEVICE_NOT_FOUND
        | status::INCOMPATIBLE_STRUCT_VERSION
        | status::NOT_SUPPORTED
        | status::FUNCTION_NOT_FOUND => Err(NvapiError::NotSupported(format!(
            "{call}: {} ({code})",
            status_name(code)
        ))),
        _ => Err(NvapiError::Status { call, status: code }),
    }
}

// ----------------------------------------------------------- FFI structures

/// `MAKE_NVAPI_VERSION(type, ver)` = `sizeof(type) | (ver << 16)`
/// (`nvapi_lite_common.h` `[NV]`).
pub(crate) const fn make_version(size: usize, ver: u32) -> u32 {
    size as u32 | (ver << 16)
}

/// `NvDisplayHandle` (an opaque pointer).
type NvDisplayHandle = *mut c_void;

/// `NV_DISPLAY_DVC_INFO_EX`, 20 bytes `[AHK]`: version, current, min, max,
/// default (all 32-bit; signed, the range may be negative).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct DvcInfoEx {
    version: u32,
    current: i32,
    min: i32,
    max: i32,
    default: i32,
}
const DVC_INFO_EX_VER: u32 = make_version(std::mem::size_of::<DvcInfoEx>(), 1);

/// `NV_DISPLAY_DVC_INFO`, 16 bytes `[AHK]`: version, current, min, max.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct DvcInfo {
    version: u32,
    current: i32,
    min: i32,
    max: i32,
}
const DVC_INFO_VER: u32 = make_version(std::mem::size_of::<DvcInfo>(), 1);

/// `NV_TIMINGEXT` (`nvapi.h` `[NV]`).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TimingExt {
    flag: u32,
    rr: u16,
    rrx1k: u32,
    aspect: u32,
    rep: u16,
    status: u32,
    name: [u8; 40],
}

/// `NV_TIMING` (`nvapi.h` `[NV]`).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Timing {
    h_visible: u16,
    h_border: u16,
    h_front_porch: u16,
    h_sync_width: u16,
    h_total: u16,
    h_sync_pol: u8,
    v_visible: u16,
    v_border: u16,
    v_front_porch: u16,
    v_sync_width: u16,
    v_total: u16,
    v_sync_pol: u8,
    interlaced: u16,
    pclk: u32,
    etc: TimingExt,
}

/// `NV_DISPLAYCONFIG_PATH_ADVANCED_TARGET_INFO_V1` (`nvapi.h` `[NV]`). The
/// C enums (`NV_ROTATE`, `NV_SCALING`, ...) are 32-bit; `flags` holds the
/// bit fields `interlaced:1, primary:1, ...`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AdvancedTargetInfo {
    version: u32,
    rotation: u32,
    scaling: u32,
    refresh_rate_1k: u32,
    flags: u32,
    connector: u32,
    tv_format: u32,
    timing_override: u32,
    timing: Timing,
}
const ADVANCED_TARGET_INFO_VER: u32 = make_version(std::mem::size_of::<AdvancedTargetInfo>(), 1);

/// `NV_DISPLAYCONFIG_PATH_TARGET_INFO_V2` (`nvapi.h` `[NV]`).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct PathTargetInfo {
    display_id: u32,
    details: *mut AdvancedTargetInfo,
    target_id: u32,
}

/// `NV_DISPLAYCONFIG_SOURCE_MODE_INFO_V1` (`nvapi.h` `[NV]`):
/// `NV_RESOLUTION`, `NV_FORMAT`, `NV_POSITION`, spanning, bit fields.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct SourceModeInfo {
    width: u32,
    height: u32,
    color_depth: u32,
    color_format: u32,
    x: i32,
    y: i32,
    spanning_orientation: u32,
    flags: u32,
}

/// `NV_DISPLAYCONFIG_PATH_INFO_V2` (`nvapi.h` `[NV]`).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct PathInfo {
    version: u32,
    source_id: u32,
    target_info_count: u32,
    target_info: *mut PathTargetInfo,
    source_mode_info: *mut SourceModeInfo,
    flags: u32,
    os_adapter_id: *mut c_void,
}
const PATH_INFO_VER: u32 = make_version(std::mem::size_of::<PathInfo>(), 2);

// Layouts as the 64-bit MSVC compiler lays out the header's structs
// (`#pragma pack(push,8)`, natural alignment).
#[cfg(target_pointer_width = "64")]
const _: () = {
    use std::mem::size_of;
    assert!(size_of::<DvcInfoEx>() == 20);
    assert!(size_of::<DvcInfo>() == 16);
    assert!(size_of::<TimingExt>() == 64);
    assert!(size_of::<Timing>() == 96);
    assert!(size_of::<AdvancedTargetInfo>() == 128);
    assert!(size_of::<PathTargetInfo>() == 24);
    assert!(size_of::<SourceModeInfo>() == 32);
    assert!(size_of::<PathInfo>() == 48);
};

impl AdvancedTargetInfo {
    fn zeroed() -> AdvancedTargetInfo {
        // SAFETY: plain-old-data (integers and a byte array); all-zero is a
        // valid value of every field.
        let mut d: AdvancedTargetInfo = unsafe { std::mem::zeroed() };
        d.version = ADVANCED_TARGET_INFO_VER;
        d
    }
}

// ------------------------------------------------------- display configuration

/// `NV_DISPLAYCONFIG_FLAGS` value `NV_DISPLAYCONFIG_VALIDATE_ONLY` `[NV]`.
const VALIDATE_ONLY: u32 = 0x1;

/// Flags for checking a configuration without applying it.
pub(crate) const fn validate_flags() -> u32 {
    VALIDATE_ONLY
}

/// Flags for applying a configuration: none. In particular NOT the
/// save-to-persistence flag (`0x2`), so the change lives until the next
/// mode set / reboot / restore, never in the driver's saved settings.
pub(crate) const fn apply_flags() -> u32 {
    0
}

/// A display configuration as returned by `NvAPI_DISP_GetDisplayConfig`,
/// with the buffers it points into owned here (the caller allocates every
/// buffer in this API, nothing is allocated by the driver, so nothing has
/// to be freed through NVAPI). The raw pointers inside are re-linked
/// ([`DisplayConfig::link`]) before every driver call, so moving the value
/// is harmless.
pub struct DisplayConfig {
    paths: Vec<PathInfo>,
    sources: Vec<SourceModeInfo>,
    targets: Vec<Vec<PathTargetInfo>>,
    details: Vec<Vec<AdvancedTargetInfo>>,
}

impl std::fmt::Debug for DisplayConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DisplayConfig")
            .field("targets", &self.summary())
            .finish()
    }
}

impl DisplayConfig {
    /// Second pass: `n` paths with their version set and one source mode
    /// each; no targets yet.
    pub(crate) fn with_paths(n: usize) -> DisplayConfig {
        let path = PathInfo {
            version: PATH_INFO_VER,
            source_id: 0,
            target_info_count: 0,
            target_info: null_mut(),
            source_mode_info: null_mut(),
            flags: 0,
            os_adapter_id: null_mut(),
        };
        let mut c = DisplayConfig {
            paths: vec![path; n],
            sources: vec![SourceModeInfo::default(); n],
            targets: vec![Vec::new(); n],
            details: vec![Vec::new(); n],
        };
        c.link();
        c
    }

    /// Third pass: allocate `target_info_count` targets per path, each with
    /// an advanced-info block whose version is set.
    pub(crate) fn alloc_targets(&mut self) {
        for (i, p) in self.paths.iter().enumerate() {
            let n = p.target_info_count as usize;
            self.targets[i] = vec![
                PathTargetInfo {
                    display_id: 0,
                    details: null_mut(),
                    target_id: 0,
                };
                n
            ];
            self.details[i] = vec![AdvancedTargetInfo::zeroed(); n];
        }
        self.link();
    }

    /// Point every path at its own source mode and target array, and every
    /// target at its own advanced-info block. A path without allocated
    /// targets keeps a null target pointer.
    pub(crate) fn link(&mut self) {
        let n = self.paths.len();
        self.sources.resize(n, SourceModeInfo::default());
        self.targets.resize(n, Vec::new());
        self.details.resize(n, Vec::new());
        for i in 0..n {
            self.paths[i].source_mode_info = &mut self.sources[i];
            if self.targets[i].is_empty() {
                self.paths[i].target_info = null_mut();
            } else {
                self.paths[i].target_info_count = self.targets[i].len() as u32;
                for (t, d) in self.targets[i].iter_mut().zip(self.details[i].iter_mut()) {
                    t.details = d;
                }
                self.paths[i].target_info = self.targets[i].as_mut_ptr();
            }
        }
    }

    /// True if every path's reported target count fits what was allocated
    /// (after the third pass).
    fn counts_fit(&self) -> bool {
        self.paths
            .iter()
            .zip(&self.targets)
            .all(|(p, t)| p.target_info_count as usize <= t.len())
    }

    /// Drop allocated targets beyond each path's reported count (the
    /// driver filled fewer than allocated), then re-link.
    pub(crate) fn truncate_to_counts(&mut self) {
        for (i, p) in self.paths.iter().enumerate() {
            let n = (p.target_info_count as usize).min(self.targets[i].len());
            self.targets[i].truncate(n);
            self.details[i].truncate(n);
        }
        self.link();
    }

    /// `(display id, raw NV_SCALING)` of every target, in order.
    pub fn summary(&self) -> Vec<(u32, u32)> {
        self.targets
            .iter()
            .zip(&self.details)
            .flat_map(|(ts, ds)| ts.iter().zip(ds).map(|(t, d)| (t.display_id, d.scaling)))
            .collect()
    }

    /// The raw scaling of the first target showing `display_id`.
    pub fn scaling_of(&self, display_id: u32) -> Option<u32> {
        self.summary()
            .into_iter()
            .find(|(id, _)| *id == display_id)
            .map(|(_, s)| s)
    }

    /// Set the scaling of EVERY target showing `display_id` (a display in
    /// a clone group can appear once per path) and nothing else. Returns
    /// the previous raw value of the first one, `None` if no target shows
    /// it (then nothing changed).
    pub(crate) fn set_scaling_of(&mut self, display_id: u32, raw: u32) -> Option<u32> {
        let mut previous = None;
        for (ts, ds) in self.targets.iter().zip(self.details.iter_mut()) {
            for (t, d) in ts.iter().zip(ds.iter_mut()) {
                if t.display_id == display_id {
                    previous.get_or_insert(d.scaling);
                    d.scaling = raw;
                }
            }
        }
        previous
    }

    /// Copies of the whole advanced-info block of every target showing
    /// `display_id`, in order.
    pub(crate) fn details_of(&self, display_id: u32) -> Vec<AdvancedTargetInfo> {
        self.targets
            .iter()
            .zip(&self.details)
            .flat_map(|(ts, ds)| ts.iter().zip(ds))
            .filter(|(t, _)| t.display_id == display_id)
            .map(|(_, d)| *d)
            .collect()
    }

    /// Put `saved` back, in order, into the targets showing `display_id`
    /// (the k-th matching target gets `saved[k]`; extra targets on either
    /// side are left alone). False if no target shows it.
    pub(crate) fn put_details_of(&mut self, display_id: u32, saved: &[AdvancedTargetInfo]) -> bool {
        let mut k = 0;
        for (ts, ds) in self.targets.iter().zip(self.details.iter_mut()) {
            for (t, d) in ts.iter().zip(ds.iter_mut()) {
                if t.display_id == display_id {
                    if let Some(s) = saved.get(k) {
                        *d = *s;
                    }
                    k += 1;
                }
            }
        }
        k > 0
    }

    /// The source resolution `(width, height)` of the first path showing
    /// `display_id`.
    pub(crate) fn source_of(&self, display_id: u32) -> Option<(u32, u32)> {
        self.targets
            .iter()
            .zip(&self.sources)
            .find(|(ts, _)| ts.iter().any(|t| t.display_id == display_id))
            .map(|(_, s)| (s.width, s.height))
    }

    /// Test constructor: one path per inner slice of `(display id, raw
    /// scaling)` targets, linked.
    #[cfg(test)]
    pub(crate) fn fake(paths: &[&[(u32, u32)]]) -> DisplayConfig {
        let mut c = DisplayConfig::with_paths(paths.len());
        for (i, ts) in paths.iter().enumerate() {
            c.paths[i].target_info_count = ts.len() as u32;
        }
        c.alloc_targets();
        for (i, ts) in paths.iter().enumerate() {
            for (j, (id, s)) in ts.iter().enumerate() {
                c.targets[i][j].display_id = *id;
                c.details[i][j].scaling = *s;
            }
        }
        c
    }
}

/// The display-configuration calls, as a seam so the scaling logic and the
/// guard can be tested without a GPU.
pub trait NvConfigApi {
    /// The current configuration, every buffer filled (three-pass protocol).
    fn get_config(&self) -> NvResult<DisplayConfig>;
    /// `NvAPI_DISP_SetDisplayConfig(paths, flags)`.
    fn set_config(&self, cfg: &mut DisplayConfig, flags: u32) -> NvResult<()>;
}

/// What the driver reports right after a scaling change.
///
/// The driver may report a DIFFERENT value than requested: on the
/// development machine (driver 617.14) every "...to native" request read
/// back as 3 and every "...to closest" request as 7 (see the Task 22
/// report). `matches == false` therefore means "accepted, read back as
/// something else", NOT success. The real check of a stretched mode is the
/// user's eye ("1440x1080 fills the screen"), which Task 24 asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScalingOutcome {
    pub requested: NvScaling,
    /// The raw value read back (may be a value the header does not define).
    pub read_back_raw: u32,
    /// `read_back_raw` as a known value, if it is one.
    pub read_back: Option<NvScaling>,
    /// `read_back_raw == requested.to_raw()`.
    pub matches: bool,
}

impl ScalingOutcome {
    pub(crate) fn new(requested: NvScaling, read_back_raw: u32) -> ScalingOutcome {
        ScalingOutcome {
            requested,
            read_back_raw,
            read_back: NvScaling::from_raw(read_back_raw),
            matches: read_back_raw == requested.to_raw(),
        }
    }
}

/// Everything needed to put a display's NVIDIA scaling back FAITHFULLY:
/// a copy of the whole `NV_DISPLAYCONFIG_PATH_ADVANCED_TARGET_INFO` of each
/// target showing the display (scaling, rotation, refresh rate, timing
/// override and timing) and the source resolution at the time.
///
/// It replays what the DRIVER REPORTED. If the driver groups several user
/// settings under one reported value, the replay is only as faithful as
/// the report; it never writes a value the driver did not report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScalingSnapshot {
    display_id: u32,
    details: Vec<AdvancedTargetInfo>,
    source: Option<(u32, u32)>,
}

impl ScalingSnapshot {
    /// The reported raw scaling of the first target.
    pub fn scaling_raw(&self) -> Option<u32> {
        self.details.first().map(|d| d.scaling)
    }

    /// The display this snapshot is of.
    pub fn display_id(&self) -> u32 {
        self.display_id
    }
}

fn not_in_config(display_id: u32) -> NvapiError {
    NvapiError::NotFound(format!("display id {display_id:#x} in the configuration"))
}

/// Snapshot of `display_id` from a fresh configuration.
pub(crate) fn take_snapshot<A: NvConfigApi + ?Sized>(
    api: &A,
    display_id: u32,
) -> NvResult<ScalingSnapshot> {
    let cfg = api.get_config()?;
    snapshot_of(&cfg, display_id)
}

fn snapshot_of(cfg: &DisplayConfig, display_id: u32) -> NvResult<ScalingSnapshot> {
    let details = cfg.details_of(display_id);
    if details.is_empty() {
        return Err(not_in_config(display_id));
    }
    Ok(ScalingSnapshot {
        display_id,
        details,
        source: cfg.source_of(display_id),
    })
}

/// `Default` (0, "no change") and `Customized` (255, "for future use")
/// are not values a caller may request through the guarded path.
pub(crate) fn check_requestable(s: NvScaling) -> NvResult<()> {
    match s {
        NvScaling::Default | NvScaling::Customized => Err(NvapiError::InvalidScaling(s)),
        _ => Ok(()),
    }
}

/// The error for a step that failed AFTER the driver may already have
/// changed state, with the outcome of the best-effort restore.
fn after_apply<A: NvConfigApi + ?Sized>(
    api: &A,
    snapshot: &ScalingSnapshot,
    step: &str,
    e: NvapiError,
) -> NvapiError {
    let restore = match restore_snapshot(api, snapshot) {
        Ok(()) => "restore of the previous state: ok".to_string(),
        Err(r) => format!("restore of the previous state FAILED: {r}"),
    };
    NvapiError::AfterApply(format!(
        "{step} failed: {e}; {restore}; the display state may have changed"
    ))
}

/// Get, save a snapshot, change only `display_id`'s scaling (every other
/// field is echoed exactly as the driver reported it), validate, apply,
/// read back. Already at `raw`: no set call at all. Not found:
/// [`NvapiError::NotFound`] and nothing set. A failed validation applies
/// nothing. A failed APPLY or a failed READ-BACK after the apply gets one
/// best-effort restore of the snapshot, and the returned
/// [`NvapiError::AfterApply`] names both outcomes.
pub(crate) fn change_scaling<A: NvConfigApi + ?Sized>(
    api: &A,
    display_id: u32,
    s: NvScaling,
) -> NvResult<(ScalingSnapshot, ScalingOutcome)> {
    let raw = s.to_raw();
    let mut cfg = api.get_config()?;
    let snapshot = snapshot_of(&cfg, display_id)?;
    if snapshot.details.iter().all(|d| d.scaling == raw) {
        return Ok((snapshot, ScalingOutcome::new(s, raw)));
    }
    cfg.set_scaling_of(display_id, raw);
    api.set_config(&mut cfg, validate_flags())?;
    if let Err(e) = api.set_config(&mut cfg, apply_flags()) {
        return Err(after_apply(api, &snapshot, "the scaling apply", e));
    }
    let read_back = api.get_config().and_then(|c| {
        c.scaling_of(display_id)
            .ok_or_else(|| not_in_config(display_id))
    });
    match read_back {
        Ok(read_back_raw) => Ok((snapshot, ScalingOutcome::new(s, read_back_raw))),
        Err(e) => Err(after_apply(
            api,
            &snapshot,
            "the read-back after the scaling apply",
            e,
        )),
    }
}

/// Set `display_id`'s scaling with NO guard (the journal path): only the
/// scaling field, validated first, applied without persistence. Already at
/// the value: no set call. `Customized` (255) is refused; `Default` (0) is
/// accepted so a reported original of 0 can be restored. An
/// [`NvapiError::AfterApply`] error means the state may have changed (the
/// journal entry stays pending, so recovery retries).
pub(crate) fn write_scaling_unguarded<A: NvConfigApi + ?Sized>(
    api: &A,
    display_id: u32,
    s: NvScaling,
) -> NvResult<ScalingOutcome> {
    if s == NvScaling::Customized {
        return Err(NvapiError::InvalidScaling(s));
    }
    change_scaling(api, display_id, s).map(|(_, o)| o)
}

/// Put a snapshot back on a FRESH configuration. If the fresh details of
/// the display already equal the snapshot, nothing is set. If the source
/// resolution is the one the snapshot was taken at, the whole saved
/// advanced-info blocks are put back; if it changed (the mode was switched
/// since), only the saved SCALING is put back, so a stale refresh rate or
/// timing is never replayed onto another mode. Validated first; a refused
/// validation is logged and the apply is attempted anyway (a restore must
/// not give up on a validation opinion).
pub(crate) fn restore_snapshot<A: NvConfigApi + ?Sized>(
    api: &A,
    snap: &ScalingSnapshot,
) -> NvResult<()> {
    let mut cfg = api.get_config()?;
    let now = cfg.details_of(snap.display_id);
    if now.is_empty() {
        return Err(not_in_config(snap.display_id));
    }
    if now == snap.details {
        return Ok(());
    }
    if cfg.source_of(snap.display_id) == snap.source {
        cfg.put_details_of(snap.display_id, &snap.details);
    } else if let Some(raw) = snap.scaling_raw() {
        if now.iter().all(|d| d.scaling == raw) {
            return Ok(());
        }
        cfg.set_scaling_of(snap.display_id, raw);
    }
    if let Err(e) = api.set_config(&mut cfg, validate_flags()) {
        eprintln!("nvapi: scaling restore validation refused ({e}); applying anyway");
    }
    api.set_config(&mut cfg, apply_flags())
}

/// Restores a display's NVIDIA scaling faithfully (the whole saved
/// advanced-info, see [`ScalingSnapshot`]) on [`restore`](Self::restore) or
/// drop. Best effort, never panics; a failed explicit restore gets one more
/// attempt on drop; after a success it does nothing more.
///
/// LIMITATION: the snapshot is what the driver REPORTED, which may group
/// several NVIDIA Control Panel settings under one value. ORDER (Task 24):
/// restore this guard BEFORE the `StretchGuard` restores the mode.
pub struct ScalingGuard<'a, A: NvConfigApi + ?Sized> {
    api: &'a A,
    snapshot: ScalingSnapshot,
    done: bool,
}

/// The guard returned by [`Nvapi::set_scaling`].
pub type NvScalingGuard<'a> = ScalingGuard<'a, Nvapi>;

impl<A: NvConfigApi + ?Sized> ScalingGuard<'_, A> {
    /// The reported raw `NV_SCALING` value that will be restored.
    pub fn previous_raw(&self) -> u32 {
        self.snapshot.scaling_raw().unwrap_or(0)
    }

    /// The saved state this guard restores.
    pub fn snapshot(&self) -> &ScalingSnapshot {
        &self.snapshot
    }

    fn restore_inner(&mut self) -> NvResult<()> {
        if self.done {
            return Ok(());
        }
        let r = restore_snapshot(self.api, &self.snapshot);
        if r.is_ok() {
            self.done = true;
        }
        r
    }

    /// Restore now and report the result.
    pub fn restore(mut self) -> NvResult<()> {
        self.restore_inner()
    }
}

impl<A: NvConfigApi + ?Sized> Drop for ScalingGuard<'_, A> {
    fn drop(&mut self) {
        if let Err(e) = self.restore_inner() {
            eprintln!(
                "nvapi: could not restore scaling {:?} on display {:#x}: {e}",
                self.snapshot.scaling_raw(),
                self.snapshot.display_id
            );
        }
    }
}

pub(crate) fn guard_scaling<A: NvConfigApi + ?Sized>(
    api: &A,
    display_id: u32,
    s: NvScaling,
) -> NvResult<(ScalingGuard<'_, A>, ScalingOutcome)> {
    check_requestable(s)?;
    let (snapshot, outcome) = change_scaling(api, display_id, s)?;
    Ok((
        ScalingGuard {
            api,
            snapshot,
            done: false,
        },
        outcome,
    ))
}

// ------------------------------------------------------------ public types

/// A display driven by the NVIDIA GPU.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NvDisplay {
    /// NVAPI display id.
    pub display_id: u32,
    /// Windows GDI device name, `\\.\DISPLAYn`.
    pub name: String,
    /// The Windows primary display.
    pub is_primary: bool,
}

/// The digital vibrance of a display, in raw driver levels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VibranceInfo {
    pub min: i32,
    pub max: i32,
    pub current: i32,
    /// The neutral level (NVIDIA Control Panel's 50 %).
    pub default: i32,
    /// Which call family reported this range; a level is only ever set
    /// through the same family (the two use different scales).
    pub(crate) source: DvcSource,
}

impl VibranceInfo {
    /// True if the range came from the extended (`...Ex`) calls.
    pub fn is_extended(&self) -> bool {
        self.source == DvcSource::Ex
    }
}

/// The DVC call family a [`VibranceInfo`] came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DvcSource {
    /// `NvAPI_GetDVCInfoEx` / `NvAPI_SetDVCLevelEx`.
    Ex,
    /// `NvAPI_GetDVCInfo` / `NvAPI_SetDVCLevel` (default reported as min).
    Legacy,
}

/// The four DVC calls for one display, as a seam. `None`: the driver does
/// not provide that function.
pub(crate) trait DvcApi {
    fn get_ex(&self) -> Option<NvResult<VibranceInfo>>;
    fn set_ex(&self, level: i32) -> Option<NvResult<()>>;
    fn get_legacy(&self) -> Option<NvResult<VibranceInfo>>;
    fn set_legacy(&self, level: i32) -> Option<NvResult<()>>;
}

/// The extended info if the extended get works; on a missing function or a
/// "not supported" status, the legacy info; any other error is returned.
pub(crate) fn read_dvc<A: DvcApi + ?Sized>(api: &A) -> NvResult<VibranceInfo> {
    match api.get_ex() {
        Some(Ok(info)) => return Ok(info),
        Some(Err(NvapiError::NotSupported(_))) | None => {}
        Some(Err(e)) => return Err(e),
    }
    api.get_legacy().unwrap_or_else(|| {
        Err(NvapiError::NotSupported(
            "no DVC calls in the driver".into(),
        ))
    })
}

/// Read the range, refuse an out-of-range level BEFORE any set call, then
/// set through the SAME family the range came from. The extended get
/// worked but the extended set is missing or not supported:
/// [`NvapiError::NotSupported`] (never a legacy set on the extended scale).
pub(crate) fn write_dvc<A: DvcApi + ?Sized>(api: &A, level: i32) -> NvResult<()> {
    let info = read_dvc(api)?;
    check_level(&info, level)?;
    let (r, name) = match info.source {
        DvcSource::Ex => (api.set_ex(level), "NvAPI_SetDVCLevelEx"),
        DvcSource::Legacy => (api.set_legacy(level), "NvAPI_SetDVCLevel"),
    };
    r.unwrap_or_else(|| {
        Err(NvapiError::NotSupported(format!(
            "the driver does not provide {name}"
        )))
    })
}

/// Refuses a level outside `[min, max]` before any driver call.
pub(crate) fn check_level(info: &VibranceInfo, level: i32) -> NvResult<()> {
    if (info.min..=info.max).contains(&level) {
        Ok(())
    } else {
        Err(NvapiError::OutOfRange {
            level,
            min: info.min,
            max: info.max,
        })
    }
}

/// The device name as a C string, or `InvalidDevice`.
pub(crate) fn device_cstring(device: &str) -> NvResult<CString> {
    if !is_valid_device_name(device) {
        return Err(NvapiError::InvalidDevice(device.to_string()));
    }
    CString::new(device).map_err(|_| NvapiError::InvalidDevice(device.to_string()))
}

// ------------------------------------------------------------- the library

type QueryInterfaceFn = unsafe extern "C" fn(id: u32) -> *mut c_void;
type VoidFn = unsafe extern "C" fn() -> i32;
type EnumDisplayHandleFn = unsafe extern "C" fn(index: u32, h: *mut NvDisplayHandle) -> i32;
type HandleByNameFn = unsafe extern "C" fn(name: *const c_char, h: *mut NvDisplayHandle) -> i32;
type NameByHandleFn = unsafe extern "C" fn(h: NvDisplayHandle, name: *mut c_char) -> i32;
type IdByNameFn = unsafe extern "C" fn(name: *const c_char, id: *mut u32) -> i32;
type DvcInfoExFn = unsafe extern "C" fn(h: NvDisplayHandle, output: u32, i: *mut DvcInfoEx) -> i32;
type DvcInfoFn = unsafe extern "C" fn(h: NvDisplayHandle, output: u32, i: *mut DvcInfo) -> i32;
type SetDvcLevelFn = unsafe extern "C" fn(h: NvDisplayHandle, output: u32, level: i32) -> i32;
type GetConfigFn = unsafe extern "C" fn(count: *mut u32, paths: *mut PathInfo) -> i32;
type SetConfigFn = unsafe extern "C" fn(count: u32, paths: *mut PathInfo, flags: u32) -> i32;

/// `NvAPI_ShortString`: 64 chars.
const SHORT_STRING: usize = 64;

/// The loaded module; freed on drop.
struct Library(HMODULE);

// SAFETY: a module handle is a process-wide value (the module's base
// address); loading, using and freeing it is allowed from any thread.
unsafe impl Send for Library {}

impl Drop for Library {
    fn drop(&mut self) {
        // SAFETY: the handle came from LoadLibraryExW and is freed once.
        let _ = unsafe { FreeLibrary(self.0) };
    }
}

#[derive(Clone, Copy)]
struct Fns {
    unload: Option<VoidFn>,
    enum_display_handle: Option<EnumDisplayHandleFn>,
    handle_by_name: Option<HandleByNameFn>,
    name_by_handle: Option<NameByHandleFn>,
    id_by_name: Option<IdByNameFn>,
    get_dvc_ex: Option<DvcInfoExFn>,
    set_dvc_ex: Option<DvcInfoExFn>,
    get_dvc: Option<DvcInfoFn>,
    set_dvc: Option<SetDvcLevelFn>,
    get_config: Option<GetConfigFn>,
    set_config: Option<SetConfigFn>,
}

/// A loaded and initialised NVAPI. `Send`, not `Sync`: use it from one
/// thread at a time.
pub struct Nvapi {
    fns: Fns,
    /// `nvapi_QueryInterface`, kept so other modules (the DRS profile API in
    /// `nvdrs`) can resolve their own functions through the same mechanism.
    qi: QueryInterfaceFn,
    // Dropped (freed) after `Drop::drop` has called NvAPI_Unload.
    _lib: Library,
}

/// Resolve `id` through `nvapi_QueryInterface` as a function of type `F`.
///
/// # Safety
/// `F` must be the `extern "C"` function pointer type matching the NVAPI
/// function that `id` names, and `qi` must be the loaded library's
/// `nvapi_QueryInterface`.
unsafe fn resolve<F: Copy>(qi: QueryInterfaceFn, id: u32) -> Option<F> {
    const { assert!(std::mem::size_of::<F>() == std::mem::size_of::<*mut c_void>()) };
    // SAFETY: the caller guarantees `qi` is nvapi_QueryInterface.
    let p = unsafe { qi(id) };
    if p.is_null() {
        None
    } else {
        // SAFETY: same size (checked above); the caller guarantees `F` is
        // the signature of the function behind `id`.
        Some(unsafe { std::mem::transmute_copy::<*mut c_void, F>(&p) })
    }
}

pub(crate) fn need<F>(f: Option<F>, name: &str) -> NvResult<F> {
    f.ok_or_else(|| NvapiError::NotSupported(format!("the driver does not provide {name}")))
}

impl Nvapi {
    /// Load `nvapi64.dll` from the system folder and initialise it. No
    /// NVIDIA driver, no `nvapi_QueryInterface` or a failing
    /// `NvAPI_Initialize` is [`NvapiError::NotSupported`].
    pub fn load() -> NvResult<Nvapi> {
        #[cfg(target_pointer_width = "64")]
        let name = w!("nvapi64.dll");
        #[cfg(not(target_pointer_width = "64"))]
        let name = w!("nvapi.dll");
        // SAFETY: a constant NUL-terminated name; the search is limited to
        // System32, so no planted DLL in the current directory is loaded.
        let module =
            unsafe { LoadLibraryExW(name, None, LOAD_LIBRARY_SEARCH_SYSTEM32) }.map_err(|e| {
                NvapiError::NotSupported(format!("cannot load the NVIDIA driver library: {e}"))
            })?;
        let lib = Library(module);
        // SAFETY: valid module handle and a constant NUL-terminated name.
        let qi = unsafe { GetProcAddress(lib.0, s!("nvapi_QueryInterface")) }.ok_or_else(|| {
            NvapiError::NotSupported("nvapi_QueryInterface is not exported".to_string())
        })?;
        // SAFETY: nvapi_QueryInterface is `void* __cdecl (unsigned int)`
        // (the documented NVAPI loader entry, `[AHK]` calls it the same way);
        // on x64 cdecl is the C ABI. Both are plain function pointers.
        let qi: QueryInterfaceFn = unsafe {
            std::mem::transmute::<unsafe extern "system" fn() -> isize, QueryInterfaceFn>(qi)
        };
        // SAFETY (all resolves): each type alias matches the prototype in
        // nvapi.h `[NV]` or the DVC signatures documented by `[AHK]`.
        let init: Option<VoidFn> = unsafe { resolve(qi, ID_INITIALIZE) };
        let init = need(init, "NvAPI_Initialize")?;
        // SAFETY: NvAPI_Initialize takes no arguments.
        check(unsafe { init() }, "NvAPI_Initialize").map_err(|e| match e {
            NvapiError::NotSupported(m) => NvapiError::NotSupported(m),
            other => NvapiError::NotSupported(other.to_string()),
        })?;
        // SAFETY: as above; each field's type alias is the prototype of the
        // function its cited ID names (nvapi.h `[NV]`; DVC: `[AHK]`).
        let fns = unsafe {
            Fns {
                unload: resolve(qi, ID_UNLOAD),
                enum_display_handle: resolve(qi, ID_ENUM_NVIDIA_DISPLAY_HANDLE),
                handle_by_name: resolve(qi, ID_GET_ASSOCIATED_NVIDIA_DISPLAY_HANDLE),
                name_by_handle: resolve(qi, ID_GET_ASSOCIATED_NVIDIA_DISPLAY_NAME),
                id_by_name: resolve(qi, ID_DISP_GET_DISPLAY_ID_BY_DISPLAY_NAME),
                get_dvc_ex: resolve(qi, ID_GET_DVC_INFO_EX),
                set_dvc_ex: resolve(qi, ID_SET_DVC_LEVEL_EX),
                get_dvc: resolve(qi, ID_GET_DVC_INFO),
                set_dvc: resolve(qi, ID_SET_DVC_LEVEL),
                get_config: resolve(qi, ID_DISP_GET_DISPLAY_CONFIG),
                set_config: resolve(qi, ID_DISP_SET_DISPLAY_CONFIG),
            }
        };
        Ok(Nvapi { fns, qi, _lib: lib })
    }

    /// Resolve the NVAPI function with interface id `id` as type `F`; `None`
    /// if the driver does not provide it.
    ///
    /// # Safety
    /// `F` must be the `extern "C"` function pointer type of the prototype
    /// that `id` names in NVIDIA's `nvapi.h`.
    pub(crate) unsafe fn resolve_fn<F: Copy>(&self, id: u32) -> Option<F> {
        // SAFETY: `self.qi` is this library's nvapi_QueryInterface; the
        // caller guarantees the prototype.
        unsafe { resolve(self.qi, id) }
    }

    /// Whether the extended DVC calls (with a default level) are present.
    pub fn has_dvc_ex(&self) -> bool {
        self.fns.get_dvc_ex.is_some() && self.fns.set_dvc_ex.is_some()
    }

    fn display_id_of(&self, name: &CStr) -> NvResult<u32> {
        let f = need(self.fns.id_by_name, "NvAPI_DISP_GetDisplayIdByDisplayName")?;
        let mut id = 0u32;
        // SAFETY: NUL-terminated name and a valid out pointer.
        let st = unsafe { f(name.as_ptr(), &mut id) };
        match st {
            status::INVALID_ARGUMENT | status::NVIDIA_DEVICE_NOT_FOUND => {
                Err(NvapiError::NotFound(format!(
                    "{} is not driven by the NVIDIA GPU ({})",
                    name.to_string_lossy(),
                    status_name(st)
                )))
            }
            _ => check(st, "NvAPI_DISP_GetDisplayIdByDisplayName").map(|_| id),
        }
    }

    fn handle_of(&self, d: &NvDisplay) -> NvResult<NvDisplayHandle> {
        let name = device_cstring(&d.name)?;
        let f = need(
            self.fns.handle_by_name,
            "NvAPI_GetAssociatedNvidiaDisplayHandle",
        )?;
        let mut h: NvDisplayHandle = null_mut();
        // SAFETY: NUL-terminated name and a valid out pointer.
        let st = unsafe { f(name.as_ptr(), &mut h) };
        match st {
            status::INVALID_ARGUMENT | status::NVIDIA_DEVICE_NOT_FOUND => {
                Err(NvapiError::NotFound(format!(
                    "{} has no NVIDIA display handle ({})",
                    d.name,
                    status_name(st)
                )))
            }
            _ => check(st, "NvAPI_GetAssociatedNvidiaDisplayHandle").map(|_| h),
        }
    }

    /// The NVIDIA display for a Windows device name (`\\.\DISPLAYn`,
    /// validated first). Not on the NVIDIA GPU: [`NvapiError::NotFound`].
    pub fn display_for_device(&self, device: &str) -> NvResult<NvDisplay> {
        let name = device_cstring(device)?;
        let display_id = self.display_id_of(&name)?;
        Ok(NvDisplay {
            display_id,
            name: device.to_string(),
            is_primary: primary_device().ok().as_deref() == Some(device),
        })
    }

    /// Every display the NVIDIA GPU drives that Windows shows as a GDI
    /// device. A display whose name or id lookup fails is skipped (logged
    /// to stderr; [`Nvapi::displays_with_notes`] returns the notes).
    pub fn displays(&self) -> NvResult<Vec<NvDisplay>> {
        let (out, notes) = self.displays_with_notes()?;
        for n in notes {
            eprintln!("nvapi: skipped a display: {n}");
        }
        Ok(out)
    }

    /// [`Nvapi::displays`] plus one note per skipped display.
    pub fn displays_with_notes(&self) -> NvResult<(Vec<NvDisplay>, Vec<String>)> {
        let enumerate = need(
            self.fns.enum_display_handle,
            "NvAPI_EnumNvidiaDisplayHandle",
        )?;
        let name_of = need(
            self.fns.name_by_handle,
            "NvAPI_GetAssociatedNvidiaDisplayName",
        )?;
        let primary = primary_device().ok();
        let mut out = Vec::new();
        let mut notes = Vec::new();
        for index in 0..64u32 {
            let mut h: NvDisplayHandle = null_mut();
            // SAFETY: valid out pointer.
            let st = unsafe { enumerate(index, &mut h) };
            if st == status::END_ENUMERATION {
                break;
            }
            check(st, "NvAPI_EnumNvidiaDisplayHandle")?;
            let mut buf = [0 as c_char; SHORT_STRING];
            // SAFETY: a handle just enumerated and a 64-char buffer
            // (NvAPI_ShortString).
            let st = unsafe { name_of(h, buf.as_mut_ptr()) };
            if let Err(e) = check(st, "NvAPI_GetAssociatedNvidiaDisplayName") {
                notes.push(format!("display handle #{index}: {e}"));
                continue;
            }
            buf[SHORT_STRING - 1] = 0;
            // SAFETY: NUL-terminated (forced above), within the buffer.
            let cname = unsafe { CStr::from_ptr(buf.as_ptr()) };
            let name = cname.to_string_lossy().into_owned();
            if !is_valid_device_name(&name) {
                notes.push(format!("display handle #{index}: unexpected name {name:?}"));
                continue;
            }
            match self.display_id_of(cname) {
                Ok(display_id) => out.push(NvDisplay {
                    display_id,
                    is_primary: primary.as_deref() == Some(name.as_str()),
                    name,
                }),
                Err(e) => notes.push(format!("{name}: {e}")),
            }
        }
        Ok((out, notes))
    }

    /// The digital vibrance range and current level of `d`. With the
    /// extended call the driver reports a default; with the old one the
    /// default is `min` (the old range starts at the neutral level).
    pub fn vibrance(&self, d: &NvDisplay) -> NvResult<VibranceInfo> {
        read_dvc(&RealDvc {
            nv: self,
            h: self.handle_of(d)?,
        })
    }

    /// Set the digital vibrance of `d` (live; we never persist it). A level
    /// outside the driver range is refused before the call, and the level
    /// is set through the same call family that reported the range.
    pub fn set_vibrance(&self, d: &NvDisplay, level: i32) -> NvResult<()> {
        write_dvc(
            &RealDvc {
                nv: self,
                h: self.handle_of(d)?,
            },
            level,
        )
    }

    /// The NVIDIA driver scaling of `d` as REPORTED by the driver. A raw
    /// value the header does not define is [`NvapiError::UnknownValue`]
    /// (use [`Nvapi::scaling_raw`]).
    pub fn scaling(&self, d: &NvDisplay) -> NvResult<NvScaling> {
        let raw = self.scaling_raw(d)?;
        NvScaling::from_raw(raw).ok_or(NvapiError::UnknownValue(raw))
    }

    /// The raw `NV_SCALING` value of `d` as reported by the driver.
    pub fn scaling_raw(&self, d: &NvDisplay) -> NvResult<u32> {
        self.get_config()?
            .scaling_of(d.display_id)
            .ok_or_else(|| NvapiError::NotFound(format!("{} in the display configuration", d.name)))
    }

    /// Set the NVIDIA driver scaling of `d`: snapshot the whole advanced
    /// target info, change only `scaling`, validate, apply WITHOUT
    /// persistence, read back.
    ///
    /// The [`ScalingOutcome`] says what the driver reports afterwards; it
    /// may differ from the request (`matches == false`: accepted but
    /// reported as another value, e.g. 2 reads back as 3 on driver 617.14).
    /// Such a set is NOT verified; Task 24's user check ("1440x1080 fills
    /// the screen") is the real verification. The guard restores the
    /// snapshot faithfully (see [`ScalingGuard`]); restore it BEFORE
    /// restoring the display mode.
    pub fn set_scaling(
        &self,
        d: &NvDisplay,
        s: NvScaling,
    ) -> NvResult<(NvScalingGuard<'_>, ScalingOutcome)> {
        guard_scaling(self, d.display_id, s)
    }

    /// A faithful snapshot of `d`'s scaling state (safety nets).
    pub fn scaling_snapshot(&self, d: &NvDisplay) -> NvResult<ScalingSnapshot> {
        take_snapshot(self, d.display_id)
    }

    /// True if the display's current advanced target info equals the
    /// snapshot.
    pub fn snapshot_matches(&self, snap: &ScalingSnapshot) -> NvResult<bool> {
        Ok(self.get_config()?.details_of(snap.display_id) == snap.details)
    }

    /// Put a snapshot back WITHOUT a guard (safety nets); see
    /// [`restore_snapshot`] for what is restored.
    pub fn restore_scaling_snapshot(&self, snap: &ScalingSnapshot) -> NvResult<()> {
        restore_snapshot(self, snap)
    }

    /// Set `d`'s scaling with NO guard (the journal backend): only the
    /// scaling field, validated first, applied without persistence.
    pub fn write_scaling_unguarded(&self, d: &NvDisplay, s: NvScaling) -> NvResult<ScalingOutcome> {
        write_scaling_unguarded(self, d.display_id, s)
    }

    fn get_config_fn(&self) -> NvResult<GetConfigFn> {
        need(self.fns.get_config, "NvAPI_DISP_GetDisplayConfig")
    }
}

/// The real DVC calls for one display handle.
struct RealDvc<'a> {
    nv: &'a Nvapi,
    h: NvDisplayHandle,
}

impl DvcApi for RealDvc<'_> {
    fn get_ex(&self) -> Option<NvResult<VibranceInfo>> {
        let get = self.nv.fns.get_dvc_ex?;
        let mut info = DvcInfoEx {
            version: DVC_INFO_EX_VER,
            ..DvcInfoEx::default()
        };
        // SAFETY: handle from the driver, output id 0 (the display's own
        // output, as `[AHK]`), versioned 20-byte struct.
        let st = unsafe { get(self.h, 0, &mut info) };
        Some(check(st, "NvAPI_GetDVCInfoEx").map(|_| VibranceInfo {
            min: info.min,
            max: info.max,
            current: info.current,
            default: info.default,
            source: DvcSource::Ex,
        }))
    }

    fn set_ex(&self, level: i32) -> Option<NvResult<()>> {
        let set = self.nv.fns.set_dvc_ex?;
        // As `[AHK]`: version and the level, the rest zero.
        let mut req = DvcInfoEx {
            version: DVC_INFO_EX_VER,
            current: level,
            ..DvcInfoEx::default()
        };
        // SAFETY: handle from the driver, output 0, versioned struct.
        Some(check(
            unsafe { set(self.h, 0, &mut req) },
            "NvAPI_SetDVCLevelEx",
        ))
    }

    fn get_legacy(&self) -> Option<NvResult<VibranceInfo>> {
        let get = self.nv.fns.get_dvc?;
        let mut info = DvcInfo {
            version: DVC_INFO_VER,
            ..DvcInfo::default()
        };
        // SAFETY: handle from the driver, output 0, versioned 16-byte struct.
        let st = unsafe { get(self.h, 0, &mut info) };
        Some(check(st, "NvAPI_GetDVCInfo").map(|_| VibranceInfo {
            min: info.min,
            max: info.max,
            current: info.current,
            default: info.min,
            source: DvcSource::Legacy,
        }))
    }

    fn set_legacy(&self, level: i32) -> Option<NvResult<()>> {
        let set = self.nv.fns.set_dvc?;
        // SAFETY: handle from the driver, output 0, level by value.
        Some(check(unsafe { set(self.h, 0, level) }, "NvAPI_SetDVCLevel"))
    }
}

static SHARED: OnceLock<Mutex<Option<Nvapi>>> = OnceLock::new();

/// Run `f` with the process-wide cached [`Nvapi`] (loaded on first use; a
/// failed load is not cached and is retried next time). The Mutex
/// serialises every call made THROUGH THIS CACHE (the `WinSystem`
/// backends). A second `Nvapi` loaded elsewhere (e.g. a controller's own
/// instance) and used at the same time is NOT serialised with it; callers
/// that hold their own instance must not use it concurrently with the
/// journal backends.
pub(crate) fn with_shared<T, E: From<NvapiError>>(
    f: impl FnOnce(&Nvapi) -> Result<T, E>,
) -> Result<T, E> {
    let cell = SHARED.get_or_init(|| Mutex::new(None));
    let mut slot = cell.lock().unwrap_or_else(|e| e.into_inner());
    if slot.is_none() {
        *slot = Some(Nvapi::load()?);
    }
    match slot.as_ref() {
        Some(nv) => f(nv),
        None => Err(NvapiError::NotSupported("NVAPI not loaded".to_string()).into()),
    }
}

impl NvConfigApi for Nvapi {
    /// The documented three passes (`nvapi.h` `[NV]`): count; paths (with
    /// source modes) to learn each path's target count; targets with their
    /// advanced info. Every buffer is ours. If the configuration changes
    /// between passes (counts differ) the whole read is retried.
    fn get_config(&self) -> NvResult<DisplayConfig> {
        let get = self.get_config_fn()?;
        for _ in 0..4 {
            let mut count = 0u32;
            // SAFETY: valid count pointer; a null path array asks for the
            // count only.
            let st = unsafe { get(&mut count, null_mut()) };
            if st == status::DEVICE_BUSY {
                std::thread::sleep(std::time::Duration::from_millis(100));
                continue;
            }
            check(st, "NvAPI_DISP_GetDisplayConfig (count)")?;
            if count == 0 || count > 64 {
                return Err(NvapiError::NotFound(format!("{count} display paths")));
            }
            let mut cfg = DisplayConfig::with_paths(count as usize);
            let mut n = count;
            // SAFETY: `n` paths allocated, versions set, each pointing at
            // its own source mode, no targets yet (null).
            let st = unsafe { get(&mut n, cfg.paths.as_mut_ptr()) };
            if st == status::DEVICE_BUSY || n != count {
                std::thread::sleep(std::time::Duration::from_millis(100));
                continue;
            }
            check(st, "NvAPI_DISP_GetDisplayConfig (paths)")?;
            if cfg.paths.iter().any(|p| p.target_info_count > 16) {
                return Err(NvapiError::Status {
                    call: "NvAPI_DISP_GetDisplayConfig (paths)",
                    status: status::ERROR,
                });
            }
            cfg.alloc_targets();
            let mut n = count;
            // SAFETY: as above, now every path points at
            // `target_info_count` targets, each with its own versioned
            // advanced-info block.
            let st = unsafe { get(&mut n, cfg.paths.as_mut_ptr()) };
            if st == status::DEVICE_BUSY || n != count || !cfg.counts_fit() {
                std::thread::sleep(std::time::Duration::from_millis(100));
                continue;
            }
            check(st, "NvAPI_DISP_GetDisplayConfig (targets)")?;
            cfg.truncate_to_counts();
            return Ok(cfg);
        }
        Err(NvapiError::Status {
            call: "NvAPI_DISP_GetDisplayConfig (configuration kept changing)",
            status: status::DEVICE_BUSY,
        })
    }

    fn set_config(&self, cfg: &mut DisplayConfig, flags: u32) -> NvResult<()> {
        let set = need(self.fns.set_config, "NvAPI_DISP_SetDisplayConfig")?;
        cfg.link();
        let call = if flags & VALIDATE_ONLY != 0 {
            "NvAPI_DISP_SetDisplayConfig (validate)"
        } else {
            "NvAPI_DISP_SetDisplayConfig"
        };
        // SAFETY: the configuration read by get_config, re-linked so every
        // pointer refers to a live buffer owned by `cfg`.
        check(
            unsafe { set(cfg.paths.len() as u32, cfg.paths.as_mut_ptr(), flags) },
            call,
        )
    }
}

impl Drop for Nvapi {
    fn drop(&mut self) {
        if let Some(unload) = self.fns.unload {
            // SAFETY: NvAPI_Unload takes no arguments; called once, before
            // the library is freed (field drop order).
            let _ = unsafe { unload() };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn versions_are_size_or_version_shifted() {
        assert_eq!(make_version(20, 1), 0x0001_0014);
        assert_eq!(DVC_INFO_EX_VER, 0x0001_0014);
        assert_eq!(DVC_INFO_VER, 0x0001_0010);
        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(ADVANCED_TARGET_INFO_VER, 0x0001_0080);
            assert_eq!(PATH_INFO_VER, 0x0002_0030);
        }
    }

    #[test]
    fn field_offsets_match_the_header_layout() {
        use std::mem::offset_of;
        assert_eq!(offset_of!(DvcInfoEx, default), 16);
        assert_eq!(offset_of!(AdvancedTargetInfo, scaling), 8);
        assert_eq!(offset_of!(AdvancedTargetInfo, timing), 32);
        assert_eq!(offset_of!(Timing, v_visible), 12);
        assert_eq!(offset_of!(Timing, pclk), 28);
        assert_eq!(offset_of!(TimingExt, rrx1k), 8);
        assert_eq!(offset_of!(TimingExt, name), 24);
        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(offset_of!(PathTargetInfo, details), 8);
            assert_eq!(offset_of!(PathTargetInfo, target_id), 16);
            assert_eq!(offset_of!(PathInfo, target_info), 16);
            assert_eq!(offset_of!(PathInfo, source_mode_info), 24);
            assert_eq!(offset_of!(PathInfo, flags), 32);
            assert_eq!(offset_of!(PathInfo, os_adapter_id), 40);
        }
        assert_eq!(offset_of!(SourceModeInfo, x), 16);
    }

    #[test]
    fn status_mapping() {
        assert_eq!(check(0, "x"), Ok(()));
        for code in [-2, -3, -6, -9, -104, -136] {
            assert!(
                matches!(check(code, "x"), Err(NvapiError::NotSupported(_))),
                "{code}"
            );
        }
        for code in [-1, -4, -5, -7, -8, -108, -999] {
            assert_eq!(
                check(code, "x"),
                Err(NvapiError::Status {
                    call: "x",
                    status: code
                })
            );
        }
        assert_eq!(status_name(-104), "NVAPI_NOT_SUPPORTED");
        let e = check(-5, "NvAPI_X").unwrap_err().to_string();
        assert!(
            e.contains("NvAPI_X") && e.contains("NVAPI_INVALID_ARGUMENT"),
            "{e}"
        );
    }

    #[test]
    fn device_names_are_validated_like_task_21() {
        assert_eq!(
            device_cstring(r"\\.\DISPLAY1").unwrap().as_bytes(),
            br"\\.\DISPLAY1"
        );
        for bad in [
            "",
            "DISPLAY1",
            r"\\.\DISPLAY",
            r"\\.\DISPLAY1234",
            r"\\.\DISPLAY1\Monitor0",
            "\\\\.\\DISPLAY1\0",
        ] {
            assert_eq!(
                device_cstring(bad),
                Err(NvapiError::InvalidDevice(bad.to_string())),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn levels_outside_the_range_are_refused() {
        let info = VibranceInfo {
            min: 0,
            max: 63,
            current: 0,
            default: 0,
            source: DvcSource::Legacy,
        };
        assert_eq!(check_level(&info, 0), Ok(()));
        assert_eq!(check_level(&info, 63), Ok(()));
        assert_eq!(
            check_level(&info, 64),
            Err(NvapiError::OutOfRange {
                level: 64,
                min: 0,
                max: 63
            })
        );
        assert!(check_level(&info, -1).is_err());
        assert!(check_level(&info, i32::MIN).is_err());
    }

    #[test]
    fn buffers_are_owned_versioned_and_linked() {
        let mut c = DisplayConfig::with_paths(3);
        for (i, p) in c.paths.iter().enumerate() {
            assert_eq!(p.version, PATH_INFO_VER);
            assert!(p.target_info.is_null());
            assert_eq!(p.source_mode_info, &mut c.sources[i] as *mut _);
        }
        c.paths[0].target_info_count = 1;
        c.paths[1].target_info_count = 2;
        c.paths[2].target_info_count = 0;
        c.alloc_targets();
        assert_eq!(c.targets[1].len(), 2);
        for i in 0..3 {
            let want = if c.targets[i].is_empty() {
                null_mut()
            } else {
                c.targets[i].as_mut_ptr()
            };
            assert_eq!(c.paths[i].target_info, want);
            for j in 0..c.targets[i].len() {
                assert_eq!(c.details[i][j].version, ADVANCED_TARGET_INFO_VER);
                assert_eq!(c.targets[i][j].details, &mut c.details[i][j] as *mut _);
            }
        }
        assert!(c.counts_fit());
        c.paths[1].target_info_count = 3;
        assert!(!c.counts_fit());
        // Moving the value and re-linking points at the new owner's buffers.
        let mut moved = DisplayConfig::fake(&[&[(7, 0)]]);
        moved.link();
        assert_eq!(
            moved.targets[0][0].details,
            &mut moved.details[0][0] as *mut _
        );
    }

    #[test]
    fn set_scaling_of_changes_only_matching_targets() {
        let mut c = DisplayConfig::fake(&[&[(1, 0)], &[(2, 3), (1, 5)], &[(3, 2)]]);
        assert_eq!(c.scaling_of(1), Some(0));
        assert_eq!(c.set_scaling_of(1, 2), Some(0));
        assert_eq!(c.summary(), vec![(1, 2), (2, 3), (1, 2), (3, 2)]);
        assert_eq!(c.set_scaling_of(9, 2), None);
        assert_eq!(c.summary(), vec![(1, 2), (2, 3), (1, 2), (3, 2)]);
        // Other advanced fields are untouched.
        assert_eq!(c.details[1][0].version, ADVANCED_TARGET_INFO_VER);
    }

    /// A target's advanced info with a scaling and a refresh rate (the
    /// refresh stands for every non-scaling field).
    fn det(scaling: u32, refresh_1k: u32) -> AdvancedTargetInfo {
        let mut d = AdvancedTargetInfo::zeroed();
        d.scaling = scaling;
        d.refresh_rate_1k = refresh_1k;
        d.timing_override = 1;
        d
    }

    /// One fake path: source width and its targets.
    type FakePath = (u32, Vec<(u32, AdvancedTargetInfo)>);

    /// Fake driver: a configuration, a log of calls, failure switches and a
    /// "report" function mapping what is stored to what is read back.
    struct Fake {
        cfg: RefCell<Vec<FakePath>>,
        log: RefCell<Vec<String>>,
        fail_validate: RefCell<bool>,
        /// Apply calls that fail without storing anything.
        fail_apply: RefCell<u32>,
        /// Apply calls that store, then report an error.
        store_then_fail: RefCell<u32>,
        report: fn(u32) -> u32,
        /// 1-based numbers of the get calls that fail.
        get_fail_at: RefCell<Vec<usize>>,
        gets: RefCell<usize>,
    }

    fn identity(raw: u32) -> u32 {
        raw
    }

    /// The grouping seen live on driver 617.14.
    fn grouped(raw: u32) -> u32 {
        match raw {
            2 | 3 | 5 | 8 => 3,
            1 | 6 | 7 => 7,
            other => other,
        }
    }

    impl Fake {
        fn new(paths: &[(u32, &[(u32, u32)])]) -> Fake {
            let cfg = paths
                .iter()
                .map(|(w, ts)| {
                    (
                        *w,
                        ts.iter().map(|(id, s)| (*id, det(*s, 200_000))).collect(),
                    )
                })
                .collect();
            Fake {
                cfg: RefCell::new(cfg),
                log: RefCell::new(Vec::new()),
                fail_validate: RefCell::new(false),
                fail_apply: RefCell::new(0),
                store_then_fail: RefCell::new(0),
                report: identity,
                get_fail_at: RefCell::new(Vec::new()),
                gets: RefCell::new(0),
            }
        }
        fn log(&self) -> Vec<String> {
            self.log.borrow().clone()
        }
        fn target(&self, id: u32) -> AdvancedTargetInfo {
            self.cfg
                .borrow()
                .iter()
                .flat_map(|(_, ts)| ts.iter())
                .find(|(i, _)| *i == id)
                .unwrap()
                .1
        }
        fn scaling(&self, id: u32) -> u32 {
            self.target(id).scaling
        }
        fn store(&self, cfg: &DisplayConfig) {
            let mut new = Vec::new();
            for (i, ts) in cfg.targets.iter().enumerate() {
                let w = cfg.sources[i].width;
                let mut v = Vec::new();
                for (j, t) in ts.iter().enumerate() {
                    let mut d = cfg.details[i][j];
                    d.scaling = (self.report)(d.scaling);
                    v.push((t.display_id, d));
                }
                new.push((w, v));
            }
            *self.cfg.borrow_mut() = new;
        }
    }

    impl NvConfigApi for Fake {
        fn get_config(&self) -> NvResult<DisplayConfig> {
            self.log.borrow_mut().push("get".into());
            *self.gets.borrow_mut() += 1;
            if self.get_fail_at.borrow().contains(&*self.gets.borrow()) {
                return Err(NvapiError::Status {
                    call: "get",
                    status: -108,
                });
            }
            let paths = self.cfg.borrow().clone();
            let mut c = DisplayConfig::with_paths(paths.len());
            for (i, (_, ts)) in paths.iter().enumerate() {
                c.paths[i].target_info_count = ts.len() as u32;
            }
            c.alloc_targets();
            for (i, (w, ts)) in paths.iter().enumerate() {
                c.sources[i].width = *w;
                c.sources[i].height = 1080;
                for (j, (id, d)) in ts.iter().enumerate() {
                    c.targets[i][j].display_id = *id;
                    c.details[i][j] = *d;
                }
            }
            Ok(c)
        }
        fn set_config(&self, cfg: &mut DisplayConfig, flags: u32) -> NvResult<()> {
            let s = cfg.summary();
            self.log.borrow_mut().push(format!("set {flags} {s:?}"));
            if flags & VALIDATE_ONLY != 0 {
                return if *self.fail_validate.borrow() {
                    Err(NvapiError::Status {
                        call: "validate",
                        status: -5,
                    })
                } else {
                    Ok(())
                };
            }
            if *self.fail_apply.borrow() > 0 {
                *self.fail_apply.borrow_mut() -= 1;
                return Err(NvapiError::Status {
                    call: "apply",
                    status: -1,
                });
            }
            self.store(cfg);
            if *self.store_then_fail.borrow() > 0 {
                *self.store_then_fail.borrow_mut() -= 1;
                return Err(NvapiError::Status {
                    call: "apply",
                    status: -1,
                });
            }
            Ok(())
        }
    }

    #[test]
    fn set_scaling_gets_validates_applies_reads_back_and_restores() {
        let f = Fake::new(&[(1920, &[(1, 7)]), (1920, &[(2, 6)])]);
        let before = f.target(1);
        let (g, out) = guard_scaling(&f, 1, NvScaling::GpuScalingToNative).unwrap();
        assert_eq!(g.previous_raw(), 7);
        assert_eq!(out, ScalingOutcome::new(NvScaling::GpuScalingToNative, 2));
        assert!(out.matches);
        assert_eq!(
            f.log(),
            vec![
                "get",
                "set 1 [(1, 2), (2, 6)]",
                "set 0 [(1, 2), (2, 6)]",
                "get"
            ]
        );
        assert_eq!(f.target(1).refresh_rate_1k, 200_000, "timing echoed");
        assert_eq!(f.scaling(2), 6, "other display untouched");
        drop(g);
        assert_eq!(f.target(1), before, "restored on drop");
        // Restore: fresh read, validate, apply.
        assert_eq!(
            f.log()[4..],
            ["get", "set 1 [(1, 7), (2, 6)]", "set 0 [(1, 7), (2, 6)]"]
        );
    }

    #[test]
    fn a_grouped_read_back_is_reported_as_not_matching() {
        let mut f = Fake::new(&[(1920, &[(1, 7)])]);
        f.report = grouped;
        let (g, out) = guard_scaling(&f, 1, NvScaling::GpuScalingToNative).unwrap();
        assert!(!out.matches);
        assert_eq!(out.read_back_raw, 3);
        assert_eq!(out.read_back, Some(NvScaling::GpuScanoutToNative));
        assert_eq!(out.requested, NvScaling::GpuScalingToNative);
        drop(g);
        assert_eq!(f.scaling(1), 7);
        // An undefined read-back value is carried raw.
        let o = ScalingOutcome::new(NvScaling::Default, 4);
        assert_eq!((o.read_back, o.matches), (None, false));
    }

    #[test]
    fn restore_replays_the_whole_saved_details() {
        let f = Fake::new(&[(1920, &[(1, 7)])]);
        let before = f.target(1);
        let (g, _) = guard_scaling(&f, 1, NvScaling::GpuScalingToNative).unwrap();
        let during = f.target(1);
        assert_eq!(during.scaling, 2);
        assert_eq!(during.refresh_rate_1k, 200_000, "timing echoed");
        // The driver changed other fields of the same mode meanwhile.
        {
            let mut cfg = f.cfg.borrow_mut();
            cfg[0].1[0].1.refresh_rate_1k = 60_000;
            cfg[0].1[0].1.timing_override = 0;
        }
        g.restore().unwrap();
        assert_eq!(f.target(1), before, "refresh and override replayed too");
    }

    #[test]
    fn restore_after_a_mode_change_puts_back_only_the_scaling() {
        let f = Fake::new(&[(1440, &[(1, 7)])]);
        let (g, _) = guard_scaling(&f, 1, NvScaling::GpuScalingToNative).unwrap();
        // The mode was switched under the guard: new source, new refresh.
        {
            let mut cfg = f.cfg.borrow_mut();
            cfg[0].0 = 1920;
            cfg[0].1[0].1.refresh_rate_1k = 165_000;
        }
        drop(g);
        let t = f.target(1);
        assert_eq!(t.scaling, 7);
        assert_eq!(t.refresh_rate_1k, 165_000, "no stale timing replayed");
    }

    #[test]
    fn restore_applies_even_when_validation_refuses() {
        let f = Fake::new(&[(1920, &[(1, 7)])]);
        let (g, _) = guard_scaling(&f, 1, NvScaling::GpuScalingToNative).unwrap();
        *f.fail_validate.borrow_mut() = true;
        g.restore().unwrap();
        assert_eq!(f.scaling(1), 7);
    }

    #[test]
    fn flags_never_persist() {
        assert_eq!(apply_flags(), 0);
        assert_eq!(validate_flags(), 1);
        // 0x2 is NV_DISPLAYCONFIG_SAVE_TO_PERSISTENCE in nvapi.h.
        assert_eq!((apply_flags() | validate_flags()) & 0x2, 0);
    }

    #[test]
    fn source_never_names_the_persistence_flag() {
        let src = include_str!("nvapi.rs");
        let body = src.split("#[cfg(test)]\nmod tests").next().unwrap();
        let body = body.split("#[cfg(test)]\r\nmod tests").next().unwrap();
        assert!(!body.contains(&["SAVE_TO", "_PERSISTENCE"].concat()));
        assert!(!body.contains(&["DRIVER_RELOAD", "_ALLOWED"].concat()));
    }

    #[test]
    fn same_value_makes_no_set_call() {
        let f = Fake::new(&[(1920, &[(1, 2)])]);
        let (g, out) = guard_scaling(&f, 1, NvScaling::GpuScalingToNative).unwrap();
        assert!(out.matches);
        assert_eq!(f.log(), vec!["get"]);
        drop(g);
        // The restore reads, sees the details already in place, sets nothing.
        assert_eq!(f.log(), vec!["get", "get"]);
    }

    #[test]
    fn unknown_display_and_failed_validation_apply_nothing() {
        let f = Fake::new(&[(1920, &[(1, 0)])]);
        assert!(matches!(
            guard_scaling(&f, 9, NvScaling::GpuScalingToNative),
            Err(NvapiError::NotFound(_))
        ));
        assert_eq!(f.log(), vec!["get"]);
        let f = Fake::new(&[(1920, &[(1, 0)])]);
        *f.fail_validate.borrow_mut() = true;
        assert!(guard_scaling(&f, 1, NvScaling::GpuScalingToNative).is_err());
        assert_eq!(f.log(), vec!["get", "set 1 [(1, 2)]"]);
        assert_eq!(f.scaling(1), 0);
    }

    #[test]
    fn a_failed_apply_gets_one_best_effort_restore() {
        // The driver stored the change but reported an error.
        let f = Fake::new(&[(1920, &[(1, 7)])]);
        let before = f.target(1);
        *f.store_then_fail.borrow_mut() = 1;
        assert!(guard_scaling(&f, 1, NvScaling::GpuScalingToNative).is_err());
        assert_eq!(f.target(1), before, "restored in the error path");
        // Applies: the failing one and the restore.
        let applies = f.log().iter().filter(|l| l.starts_with("set 0")).count();
        assert_eq!(applies, 2, "{:?}", f.log());
    }

    #[test]
    fn restore_is_idempotent_and_retried_once_on_drop_after_a_failure() {
        let f = Fake::new(&[(1920, &[(1, 0)])]);
        let (g, _) = guard_scaling(&f, 1, NvScaling::GpuScalingToAspectScanoutToNative).unwrap();
        assert_eq!(f.scaling(1), 5);
        *f.fail_apply.borrow_mut() = 1;
        // Explicit restore fails, Drop (inside restore's `self`) retries
        // once and succeeds.
        assert!(g.restore().is_err());
        assert_eq!(f.scaling(1), 0);
        let sets = f.log().iter().filter(|l| l.starts_with("set 0")).count();
        assert_eq!(sets, 3, "{:?}", f.log());

        // A successful restore is final: drop does nothing more.
        let f = Fake::new(&[(1920, &[(1, 0)])]);
        let (g, _) = guard_scaling(&f, 1, NvScaling::GpuScalingToNative).unwrap();
        g.restore().unwrap();
        let n = f.log().len();
        assert_eq!(f.scaling(1), 0);
        assert_eq!(f.log().len(), n);
    }

    #[test]
    fn restore_failing_twice_never_panics() {
        let f = Fake::new(&[(1920, &[(1, 0)])]);
        let (g, _) = guard_scaling(&f, 1, NvScaling::GpuScalingToNative).unwrap();
        *f.fail_apply.borrow_mut() = 5;
        assert!(g.restore().is_err());
        assert_eq!(f.scaling(1), 2, "still changed; reported, no panic");
    }

    #[test]
    fn restore_uses_a_fresh_configuration() {
        // Another path appeared under the guard; the restore re-reads and
        // keeps it.
        let f = Fake::new(&[(1920, &[(1, 0)])]);
        let (g, _) = guard_scaling(&f, 1, NvScaling::GpuScalingToNative).unwrap();
        f.cfg.borrow_mut().push((1920, vec![(4, det(7, 1))]));
        drop(g);
        assert_eq!(f.scaling(1), 0);
        assert_eq!(f.scaling(4), 7);
        assert_eq!(f.log().last().unwrap(), "set 0 [(1, 0), (4, 7)]");
    }

    #[test]
    fn unguarded_write_changes_only_the_scaling_and_keeps_no_guard() {
        let f = Fake::new(&[(1920, &[(1, 7)]), (1920, &[(2, 6)])]);
        let out = write_scaling_unguarded(&f, 1, NvScaling::GpuScalingToNative).unwrap();
        assert!(out.matches);
        assert_eq!(f.scaling(1), 2);
        assert_eq!(f.target(1).refresh_rate_1k, 200_000);
        assert_eq!(f.scaling(2), 6);
        let n = f.log().len();
        assert_eq!(f.scaling(1), 2, "nothing restores it");
        assert_eq!(f.log().len(), n);
    }

    #[test]
    fn snapshot_helpers() {
        let f = Fake::new(&[(1920, &[(1, 7)])]);
        let snap = take_snapshot(&f, 1).unwrap();
        assert_eq!(snap.scaling_raw(), Some(7));
        assert_eq!(snap.display_id(), 1);
        assert!(matches!(take_snapshot(&f, 3), Err(NvapiError::NotFound(_))));
        write_scaling_unguarded(&f, 1, NvScaling::GpuScalingToNative).unwrap();
        restore_snapshot(&f, &snap).unwrap();
        assert_eq!(f.scaling(1), 7);
    }

    // ------------------------------------------------------------ DVC fakes

    fn info(min: i32, max: i32, current: i32, default: i32, source: DvcSource) -> VibranceInfo {
        VibranceInfo {
            min,
            max,
            current,
            default,
            source,
        }
    }

    struct FakeDvc {
        ex_get: Option<NvResult<VibranceInfo>>,
        ex_set: Option<NvResult<()>>,
        legacy_get: Option<NvResult<VibranceInfo>>,
        legacy_set: Option<NvResult<()>>,
        log: RefCell<Vec<String>>,
    }

    impl FakeDvc {
        fn ex() -> FakeDvc {
            FakeDvc {
                ex_get: Some(Ok(info(0, 100, 74, 50, DvcSource::Ex))),
                ex_set: Some(Ok(())),
                legacy_get: Some(Ok(info(0, 63, 10, 0, DvcSource::Legacy))),
                legacy_set: Some(Ok(())),
                log: RefCell::new(Vec::new()),
            }
        }
        fn log(&self) -> Vec<String> {
            self.log.borrow().clone()
        }
    }

    impl DvcApi for FakeDvc {
        fn get_ex(&self) -> Option<NvResult<VibranceInfo>> {
            self.log.borrow_mut().push("get_ex".into());
            self.ex_get.clone()
        }
        fn set_ex(&self, level: i32) -> Option<NvResult<()>> {
            self.log.borrow_mut().push(format!("set_ex {level}"));
            self.ex_set.clone()
        }
        fn get_legacy(&self) -> Option<NvResult<VibranceInfo>> {
            self.log.borrow_mut().push("get_legacy".into());
            self.legacy_get.clone()
        }
        fn set_legacy(&self, level: i32) -> Option<NvResult<()>> {
            self.log.borrow_mut().push(format!("set_legacy {level}"));
            self.legacy_set.clone()
        }
    }

    fn not_supported() -> NvapiError {
        NvapiError::NotSupported("x".into())
    }

    #[test]
    fn ex_range_is_only_ever_set_through_ex() {
        let f = FakeDvc::ex();
        assert!(read_dvc(&f).unwrap().is_extended());
        write_dvc(&f, 80).unwrap();
        assert_eq!(f.log(), vec!["get_ex", "get_ex", "set_ex 80"]);

        // Ex get works, Ex set missing: NotSupported, no legacy call.
        let mut f = FakeDvc::ex();
        f.ex_set = None;
        assert!(matches!(
            write_dvc(&f, 80),
            Err(NvapiError::NotSupported(_))
        ));
        assert!(
            !f.log().iter().any(|l| l.contains("legacy")),
            "{:?}",
            f.log()
        );

        // Ex get works, Ex set reports not supported: same.
        let mut f = FakeDvc::ex();
        f.ex_set = Some(Err(not_supported()));
        assert!(matches!(
            write_dvc(&f, 80),
            Err(NvapiError::NotSupported(_))
        ));
        assert!(
            !f.log().iter().any(|l| l.contains("legacy")),
            "{:?}",
            f.log()
        );
    }

    #[test]
    fn legacy_range_is_set_through_legacy() {
        for ex_get in [None, Some(Err(not_supported()))] {
            let mut f = FakeDvc::ex();
            f.ex_get = ex_get;
            let i = read_dvc(&f).unwrap();
            assert!(!i.is_extended());
            assert_eq!((i.min, i.max, i.default), (0, 63, 0));
            write_dvc(&f, 63).unwrap();
            assert!(f.log().contains(&"set_legacy 63".to_string()));
            assert!(!f.log().iter().any(|l| l.starts_with("set_ex")));
        }
        // Legacy get but no legacy set: NotSupported.
        let mut f = FakeDvc::ex();
        f.ex_get = None;
        f.legacy_set = None;
        assert!(matches!(write_dvc(&f, 5), Err(NvapiError::NotSupported(_))));
        // Nothing at all.
        let mut f = FakeDvc::ex();
        f.ex_get = None;
        f.legacy_get = None;
        assert!(matches!(read_dvc(&f), Err(NvapiError::NotSupported(_))));
    }

    #[test]
    fn an_ex_get_error_is_returned_without_falling_back() {
        let mut f = FakeDvc::ex();
        f.ex_get = Some(Err(NvapiError::Status {
            call: "x",
            status: -8,
        }));
        assert!(matches!(read_dvc(&f), Err(NvapiError::Status { .. })));
        assert_eq!(f.log(), vec!["get_ex"]);
    }

    #[test]
    fn out_of_range_is_refused_before_any_set_on_both_paths() {
        let f = FakeDvc::ex();
        assert!(matches!(
            write_dvc(&f, 101),
            Err(NvapiError::OutOfRange { max: 100, .. })
        ));
        assert!(matches!(
            write_dvc(&f, -1),
            Err(NvapiError::OutOfRange { .. })
        ));
        assert!(
            !f.log().iter().any(|l| l.starts_with("set")),
            "{:?}",
            f.log()
        );
        let mut f = FakeDvc::ex();
        f.ex_get = None;
        // 64 is inside the Ex range but outside the legacy one.
        assert!(matches!(
            write_dvc(&f, 64),
            Err(NvapiError::OutOfRange { max: 63, .. })
        ));
        assert!(
            !f.log().iter().any(|l| l.starts_with("set")),
            "{:?}",
            f.log()
        );
    }

    #[test]
    fn a_failed_read_back_after_the_apply_restores_and_reports_both() {
        // Get #2 (the read-back) fails; get #3 (the restore) works.
        let f = Fake::new(&[(1920, &[(1, 7)])]);
        let before = f.target(1);
        *f.get_fail_at.borrow_mut() = vec![2];
        let r = guard_scaling(&f, 1, NvScaling::GpuScalingToNative);
        let Err(NvapiError::AfterApply(m)) = r.map(|_| ()) else {
            panic!("expected AfterApply");
        };
        assert!(
            m.contains("read-back") && m.contains("NVAPI_DEVICE_BUSY"),
            "{m}"
        );
        assert!(m.contains("restore of the previous state: ok"), "{m}");
        assert!(m.contains("may have changed"), "{m}");
        assert_eq!(f.target(1), before, "restored, no guard needed");
        let applies = f.log().iter().filter(|l| l.starts_with("set 0")).count();
        assert_eq!(applies, 2, "{:?}", f.log());

        // The restore fails too: both errors in the message.
        let f = Fake::new(&[(1920, &[(1, 7)])]);
        *f.get_fail_at.borrow_mut() = vec![2, 3];
        let r = write_scaling_unguarded(&f, 1, NvScaling::GpuScalingToNative);
        let Err(NvapiError::AfterApply(m)) = r else {
            panic!("expected AfterApply");
        };
        assert!(m.contains("read-back"), "{m}");
        assert!(m.contains("restore of the previous state FAILED"), "{m}");
        assert_eq!(m.matches("NVAPI_DEVICE_BUSY").count(), 2, "{m}");
        assert_eq!(f.scaling(1), 2, "left changed and reported");
    }

    #[test]
    fn default_and_customized_cannot_be_requested() {
        for s in [NvScaling::Default, NvScaling::Customized] {
            let f = Fake::new(&[(1920, &[(1, 7)])]);
            assert_eq!(
                guard_scaling(&f, 1, s).map(|_| ()),
                Err(NvapiError::InvalidScaling(s))
            );
            assert!(f.log().is_empty(), "nothing read or set");
        }
        // The journal path restores a reported 0 but refuses 255.
        let f = Fake::new(&[(1920, &[(1, 7)])]);
        assert!(write_scaling_unguarded(&f, 1, NvScaling::Default).is_ok());
        assert_eq!(f.scaling(1), 0);
        assert_eq!(
            write_scaling_unguarded(&f, 1, NvScaling::Customized),
            Err(NvapiError::InvalidScaling(NvScaling::Customized))
        );
    }

    /// No production code path can submit timing fields other than the
    /// ones the driver reported (or a snapshot of them): the non-test
    /// source never assigns them, and the zeroed-timing probe is gone.
    #[test]
    fn source_never_writes_timing_fields() {
        for (name, src) in [
            ("nvapi.rs", include_str!("nvapi.rs")),
            ("nvscalingstate.rs", include_str!("nvscalingstate.rs")),
        ] {
            let body = src
                .split(
                    "#[cfg(test)]
mod tests",
                )
                .next()
                .unwrap();
            let body = body
                .split(
                    "#[cfg(test)]
mod tests",
                )
                .next()
                .unwrap();
            for needle in [
                "timing_override =",
                "refresh_rate_1k =",
                ".timing =",
                "timing: Timing {",
                "TimingFields",
                "set_scaling_with",
                "default_timing",
            ] {
                assert!(!body.contains(needle), "{name} contains {needle:?}");
            }
        }
    }
}
