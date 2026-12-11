//! NVIDIA driver settings (DRS): the per-game driver profile.
//!
//! DRS is the database behind NVIDIA Control Panel's "Manage 3D settings" and
//! NVIDIA Profile Inspector. A profile there is a named set of settings plus
//! the executable FILE NAMES it applies to, and the driver allows one profile
//! per executable. NVIDIA ships profiles for both games, so the TARGET of a
//! game is the profile that OWNS the game's executable file name
//! ([`resolve_target`], `NvAPI_DRS_FindApplicationByName`), built-in or ours;
//! only when none owns it is our own `p0und-<game>` created and bound
//! (`p0und_core::nvprofile` has the journal model).
//!
//! Guardrails that stay absolute:
//!
//! - the base and global profiles are never a target: their names are
//!   resolved from the driver (`NvAPI_DRS_GetBaseProfile`,
//!   `NvAPI_DRS_GetCurrentGlobalProfile`) and refused, with the names "Base
//!   Profile" and "Global", at every level ([`check_target`], and again in
//!   [`DrsSession::set_setting`] / [`DrsSession::delete_setting`]);
//! - a non-own profile is a target only while it owns one of the two game
//!   executables, and only the settings of the p0und table are written;
//! - a built-in profile is never created, unbound or deleted
//!   ([`DrsStore::delete_profile`] refuses anything but `p0und-*`);
//! - nothing touches a game process (the binding is a database row).
//!
//! # Concurrent writers
//!
//! A session is `Load` (copy the database into memory), changes, `Save`
//! (write it back). NVIDIA's own tools (the NVIDIA App, the Control Panel)
//! write the same database, and a `Save` can overwrite a change they made
//! between our `Load` and our `Save`. There is no lock to take, so the
//! window is kept as short as the work allows: a session is opened per
//! operation and holds only the reads and writes of that one operation; the
//! database backup (a file write) is taken BEFORE the session is opened, never
//! inside it; nothing waits on anything while a session is open. A change
//! lost to such a race is the other tool's setting, written in those few
//! milliseconds, not ours; the journalled revert only ever restores our own
//! settings and never replaces the whole database.
//!
//! The functions are NVAPI's `NvAPI_DRS_*`, loaded through
//! `nvapi_QueryInterface` like the rest of [`crate::nvapi`].
//!
//! - [`backup`] / [`restore`]: the whole database to / from a `.nvdrs` file
//!   (`NvAPI_DRS_SaveSettingsToFile` / `NvAPI_DRS_LoadSettingsFromFile`).
//!   [`backup_now`] writes `%LOCALAPPDATA%\p0und\backups\nvdrs-<unix ms>.nvdrs`
//!   (honouring `P0UND_DATA_DIR`) and keeps the newest five.
//! - [`set_for_exe`]: set settings in the profile that owns a game executable
//!   (or in our own, created for it), persistently and WITHOUT a journal; the
//!   journalled path is `StateKey::NvDrs` through `nvdrsstate`.
//! - [`game_profile`]: which profile is the target of a game right now.
//! - [`DrsSession`]: one open session (create + load); read-only unless a
//!   mutating method and [`DrsStore::save`] are called. Dropping it destroys
//!   the session without saving.
//!
//! # Interface ids (provenance)
//!
//! Every id is copied from NVIDIA's open-source NVAPI SDK,
//! `nvapi_interface.h` (<https://github.com/NVIDIA/nvapi/blob/main/nvapi_interface.h>,
//! commit `51e5aae4bc40c3ccd3fb7d4dfd94256e7bfc496e`, lines 510 to 542 of
//! the `NVAPI_INTERFACE_TABLE`), and the prototypes, the structures
//! (`NVDRS_SETTING_V1`, `NVDRS_APPLICATION_V4`, `NVDRS_PROFILE_V1`,
//! `NvAPI_UnicodeString` = `NvU16[2048]`) and the status codes from `nvapi.h`
//! and `nvapi_lite_common.h` of the same commit.

use std::ffi::c_void;
use std::io;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::ptr::null_mut;

use p0und_core::game::Game;
use p0und_core::nvprofile::{
    exe_for_profile, is_our_profile, is_plausible_profile_name, profile_name, setting_by_id,
    BACKUPS_KEPT, FRL_FPS_MAX, PROFILE_MARKER,
};

use crate::nvapi::{check, make_version, need, with_shared, Nvapi, NvapiError};

// ------------------------------------------------------------- interface ids

const ID_CREATE_SESSION: u32 = 0x0694_d52e;
const ID_DESTROY_SESSION: u32 = 0xdad9_cff8;
const ID_LOAD_SETTINGS: u32 = 0x375d_bd6b;
const ID_SAVE_SETTINGS: u32 = 0xfcbc_7e14;
const ID_LOAD_SETTINGS_FROM_FILE: u32 = 0xd3ed_e889;
const ID_SAVE_SETTINGS_TO_FILE: u32 = 0x2be2_5df8;
const ID_CREATE_PROFILE: u32 = 0xcc17_6068;
const ID_DELETE_PROFILE: u32 = 0x1709_3206;
const ID_GET_PROFILE_INFO: u32 = 0x61cd_6fd6;
const ID_FIND_PROFILE_BY_NAME: u32 = 0x7e4a_9a0b;
const ID_ENUM_PROFILES: u32 = 0xbc37_1ee0;
const ID_GET_NUM_PROFILES: u32 = 0x1dae_4fbc;
const ID_CREATE_APPLICATION: u32 = 0x4347_a9de;
const ID_DELETE_APPLICATION: u32 = 0x2c69_4bc6;
const ID_FIND_APPLICATION_BY_NAME: u32 = 0xeee5_66b2;
const ID_SET_SETTING: u32 = 0x577d_d202;
const ID_GET_SETTING: u32 = 0x73bf_8338;
const ID_DELETE_PROFILE_SETTING: u32 = 0xe4a2_6362;
const ID_GET_CURRENT_GLOBAL_PROFILE: u32 = 0x617b_ff9f;
const ID_GET_BASE_PROFILE: u32 = 0xda84_66a0;

/// `NvAPI_Status` values of the DRS functions (`nvapi_lite_common.h`).
mod status {
    pub const END_ENUMERATION: i32 = -7;
    pub const SETTING_NOT_FOUND: i32 = -160;
    pub const PROFILE_NOT_FOUND: i32 = -163;
    pub const EXECUTABLE_NOT_FOUND: i32 = -166;
    pub const EXECUTABLE_ALREADY_IN_USE: i32 = -167;
}

// ------------------------------------------------------------ FFI structures

/// `NvAPI_UnicodeString`: `NvU16[NVAPI_UNICODE_STRING_MAX]`.
const UNICODE_MAX: usize = 2048;
/// `NVAPI_BINARY_DATA_MAX` plus the length field of `NVDRS_BINARY_SETTING`,
/// in 32-bit words: the size of each value union of `NVDRS_SETTING_V1`
/// (4 + 4096 bytes).
const VALUE_WORDS: usize = 1025;

type Handle = *mut c_void;

/// `NVDRS_SETTING_TYPE` `NVDRS_DWORD_TYPE`.
const DWORD_TYPE: u32 = 0;
/// `NVDRS_SETTING_LOCATION` `NVDRS_CURRENT_PROFILE_LOCATION`.
const CURRENT_PROFILE_LOCATION: u32 = 0;

/// `NVDRS_SETTING_V1` (`nvapi.h`, `#pragma pack(push, 4)`; every member is
/// at most 4-byte aligned here, so the natural layout is the packed one):
/// 12320 bytes. The two value unions are modelled as 1025 words; the DWORD
/// value is the first.
#[repr(C)]
struct NvdrsSetting {
    version: u32,
    setting_name: [u16; UNICODE_MAX],
    setting_id: u32,
    setting_type: u32,
    setting_location: u32,
    is_current_predefined: u32,
    is_predefined_valid: u32,
    predefined: [u32; VALUE_WORDS],
    current: [u32; VALUE_WORDS],
}
const SETTING_VER: u32 = make_version(std::mem::size_of::<NvdrsSetting>(), 1);

/// `NVDRS_APPLICATION_V4` (`nvapi.h`): 20492 bytes.
#[repr(C)]
struct NvdrsApplication {
    version: u32,
    is_predefined: u32,
    app_name: [u16; UNICODE_MAX],
    user_friendly_name: [u16; UNICODE_MAX],
    launcher: [u16; UNICODE_MAX],
    file_in_folder: [u16; UNICODE_MAX],
    /// `isMetro:1, isCommandLine:1, reserved:30`.
    flags: u32,
    command_line: [u16; UNICODE_MAX],
}
const APPLICATION_VER: u32 = make_version(std::mem::size_of::<NvdrsApplication>(), 4);

/// `NVDRS_PROFILE_V1` (`nvapi.h`): 4116 bytes. `gpu_support` is the
/// `NVDRS_GPU_SUPPORT` bit field (bit 0 = GeForce).
#[repr(C)]
struct NvdrsProfile {
    version: u32,
    profile_name: [u16; UNICODE_MAX],
    gpu_support: u32,
    is_predefined: u32,
    num_of_apps: u32,
    num_of_settings: u32,
}
const PROFILE_VER: u32 = make_version(std::mem::size_of::<NvdrsProfile>(), 1);

#[cfg(target_pointer_width = "64")]
const _: () = {
    use std::mem::size_of;
    assert!(size_of::<NvdrsSetting>() == 12320);
    assert!(size_of::<NvdrsApplication>() == 20492);
    assert!(size_of::<NvdrsProfile>() == 4116);
};

fn boxed_zeroed<T>() -> Box<T> {
    // SAFETY: only used for the plain-old-data structures above (integers
    // and integer arrays); all-zero is a valid value of each.
    Box::new(unsafe { std::mem::zeroed() })
}

fn new_setting(id: u32) -> Box<NvdrsSetting> {
    let mut s: Box<NvdrsSetting> = boxed_zeroed();
    s.version = SETTING_VER;
    s.setting_id = id;
    s
}

fn new_application() -> Box<NvdrsApplication> {
    let mut a: Box<NvdrsApplication> = boxed_zeroed();
    a.version = APPLICATION_VER;
    a
}

fn new_profile() -> Box<NvdrsProfile> {
    let mut p: Box<NvdrsProfile> = boxed_zeroed();
    p.version = PROFILE_VER;
    p
}

/// `s` as a fixed `NvAPI_UnicodeString` buffer (UTF-16, NUL padded), or
/// `None` if it has an interior NUL or does not fit.
fn unicode(s: &str) -> Option<Box<[u16; UNICODE_MAX]>> {
    if s.contains('\0') {
        return None;
    }
    let mut buf = Box::new([0u16; UNICODE_MAX]);
    for (n, u) in s.encode_utf16().enumerate() {
        if n >= UNICODE_MAX - 1 {
            return None;
        }
        buf[n] = u;
    }
    Some(buf)
}

/// The text of a NUL-terminated UTF-16 buffer.
fn from_unicode(buf: &[u16]) -> String {
    let end = buf.iter().position(|&u| u == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

fn set_unicode(dst: &mut [u16; UNICODE_MAX], s: &str) -> Result<(), DrsError> {
    let src = unicode(s).ok_or_else(|| DrsError::BadText(s.chars().take(40).collect()))?;
    *dst = *src;
    Ok(())
}

// ------------------------------------------------------------------- errors

/// What went wrong with the driver profile database.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DrsError {
    /// The NVAPI call failed or the driver cannot do it (no NVIDIA driver).
    #[error(transparent)]
    Nvapi(#[from] NvapiError),
    /// The profile name is not one of ours; nothing was touched.
    #[error("{0:?} is not one of our driver profiles; nothing was changed")]
    NotOurProfile(String),
    /// The profile exists in the driver as a built-in one.
    #[error("driver profile {0:?} is a built-in NVIDIA profile; it is never modified")]
    Predefined(String),
    /// The base or global profile (or a malformed name): never a target.
    #[error(
        "{0:?} is the base or global profile, or not a usable profile name; it is never a target"
    )]
    Reserved(String),
    /// A profile that does not own a game executable.
    #[error("driver profile {0:?} does not own a game executable, so it is not a target")]
    NotGameProfile(String),
    /// The executable is owned by a profile that cannot be the target: the
    /// base or global profile (impossible in practice), or, when creating our
    /// own profile, another profile appeared as the owner since the tweak was
    /// built (rebuild the tweak for the current owner).
    #[error("{exe} is already bound to the NVIDIA profile {profile:?}, which is not the profile this change was built for; nothing was changed")]
    ExeBoundElsewhere { exe: String, profile: String },
    #[error("driver profile {0:?} does not exist")]
    ProfileMissing(String),
    /// A setting that is not in the p0und table, or a value the header does
    /// not allow.
    #[error("{0}")]
    BadSetting(String),
    /// Text with an interior NUL or longer than the driver's strings.
    #[error("unusable text for the driver: {0:?}")]
    BadText(String),
    /// A game executable we know no profile for.
    #[error("{0:?} is not a game executable with a p0und profile")]
    UnknownExe(String),
    /// The database backup before the first write failed; nothing was written.
    #[error("backup of the driver database failed, nothing was changed: {0}")]
    Backup(String),
}

impl From<DrsError> for io::Error {
    fn from(e: DrsError) -> io::Error {
        let kind = match &e {
            DrsError::Nvapi(NvapiError::NotSupported(_)) => io::ErrorKind::Unsupported,
            DrsError::Nvapi(_) => io::ErrorKind::Other,
            DrsError::NotOurProfile(_)
            | DrsError::Reserved(_)
            | DrsError::NotGameProfile(_)
            | DrsError::BadSetting(_)
            | DrsError::BadText(_)
            | DrsError::UnknownExe(_) => io::ErrorKind::InvalidInput,
            DrsError::Predefined(_) => io::ErrorKind::PermissionDenied,
            DrsError::ExeBoundElsewhere { .. } => io::ErrorKind::AlreadyExists,
            DrsError::ProfileMissing(_) => io::ErrorKind::NotFound,
            DrsError::Backup(_) => io::ErrorKind::Other,
        };
        io::Error::new(kind, e)
    }
}

// ------------------------------------------------------------------ the store

/// A profile as the database reports it (read-only data).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrsProfile {
    pub name: String,
    /// True for NVIDIA's built-in profiles.
    pub is_predefined: bool,
    /// Executables bound to the profile.
    pub app_count: u32,
    /// Settings the profile sets.
    pub setting_count: u32,
}

/// An open driver settings database. [`DrsSession`] is the real one; tests
/// use a fake. Mutations are not persistent until [`DrsStore::save`].
pub trait DrsStore {
    /// The profile called `name`, if there is one.
    fn profile_info(&self, name: &str) -> Result<Option<DrsProfile>, DrsError>;
    /// Every profile (read-only).
    fn list_profiles(&self) -> Result<Vec<DrsProfile>, DrsError>;
    /// The name of the profile `exe` (a file name) is bound to, if any.
    fn exe_owner(&self, exe: &str) -> Result<Option<String>, DrsError>;
    /// Create a new, empty, user-defined profile.
    fn create_profile(&mut self, name: &str) -> Result<(), DrsError>;
    /// Bind the executable file name `exe` to `profile`.
    fn bind_exe(&mut self, profile: &str, exe: &str) -> Result<(), DrsError>;
    /// Remove the binding of `exe` from `profile` and delete the profile.
    fn delete_profile(&mut self, name: &str, exe: &str) -> Result<(), DrsError>;
    /// The names of the base profile and the current global profile.
    fn reserved_profile_names(&self) -> Result<Vec<String>, DrsError>;
    /// True if `name` is the base or global profile, or not a usable name.
    /// The default compares names; [`DrsSession`] also compares the profile
    /// HANDLES (a profile that is the base or global one under another name
    /// has the same handle).
    fn is_reserved_profile(&self, name: &str) -> Result<bool, DrsError> {
        Ok(!is_plausible_profile_name(name)
            || self.reserved_profile_names()?.iter().any(|r| r == name))
    }
    /// The USER value `profile` itself sets for `id`; `None` if it has none:
    /// not set, inherited from the base or global profile, or only a
    /// predefined or driver-default value (see [`user_value`]).
    fn get_setting(&self, profile: &str, id: u32) -> Result<Option<u32>, DrsError>;
    fn set_setting(&mut self, profile: &str, id: u32, value: u32) -> Result<(), DrsError>;
    /// Remove `id` from `profile`; already absent is fine.
    fn delete_setting(&mut self, profile: &str, id: u32) -> Result<(), DrsError>;
    /// Persist every change made in this session.
    fn save(&mut self) -> Result<(), DrsError>;
}

/// The resolved `NvAPI_DRS_*` functions.
#[derive(Clone, Copy)]
struct DrsFns {
    create_session: unsafe extern "C" fn(*mut Handle) -> i32,
    destroy_session: unsafe extern "C" fn(Handle) -> i32,
    load_settings: unsafe extern "C" fn(Handle) -> i32,
    save_settings: unsafe extern "C" fn(Handle) -> i32,
    load_from_file: unsafe extern "C" fn(Handle, *const u16) -> i32,
    save_to_file: unsafe extern "C" fn(Handle, *const u16) -> i32,
    create_profile: unsafe extern "C" fn(Handle, *mut NvdrsProfile, *mut Handle) -> i32,
    delete_profile: unsafe extern "C" fn(Handle, Handle) -> i32,
    get_profile_info: unsafe extern "C" fn(Handle, Handle, *mut NvdrsProfile) -> i32,
    find_profile: unsafe extern "C" fn(Handle, *const u16, *mut Handle) -> i32,
    enum_profiles: unsafe extern "C" fn(Handle, u32, *mut Handle) -> i32,
    get_num_profiles: unsafe extern "C" fn(Handle, *mut u32) -> i32,
    create_application: unsafe extern "C" fn(Handle, Handle, *mut NvdrsApplication) -> i32,
    delete_application: unsafe extern "C" fn(Handle, Handle, *const u16) -> i32,
    find_application:
        unsafe extern "C" fn(Handle, *const u16, *mut Handle, *mut NvdrsApplication) -> i32,
    set_setting: unsafe extern "C" fn(Handle, Handle, *mut NvdrsSetting) -> i32,
    get_setting: unsafe extern "C" fn(Handle, Handle, u32, *mut NvdrsSetting) -> i32,
    delete_setting: unsafe extern "C" fn(Handle, Handle, u32) -> i32,
    get_base_profile: unsafe extern "C" fn(Handle, *mut Handle) -> i32,
    get_global_profile: unsafe extern "C" fn(Handle, *mut Handle) -> i32,
}

impl DrsFns {
    fn resolve(nv: &Nvapi) -> Result<DrsFns, NvapiError> {
        // SAFETY (all resolves): each field's type is the prototype of the
        // function its id names in nvapi.h (see the module docs).
        unsafe {
            Ok(DrsFns {
                create_session: need(nv.resolve_fn(ID_CREATE_SESSION), "NvAPI_DRS_CreateSession")?,
                destroy_session: need(
                    nv.resolve_fn(ID_DESTROY_SESSION),
                    "NvAPI_DRS_DestroySession",
                )?,
                load_settings: need(nv.resolve_fn(ID_LOAD_SETTINGS), "NvAPI_DRS_LoadSettings")?,
                save_settings: need(nv.resolve_fn(ID_SAVE_SETTINGS), "NvAPI_DRS_SaveSettings")?,
                load_from_file: need(
                    nv.resolve_fn(ID_LOAD_SETTINGS_FROM_FILE),
                    "NvAPI_DRS_LoadSettingsFromFile",
                )?,
                save_to_file: need(
                    nv.resolve_fn(ID_SAVE_SETTINGS_TO_FILE),
                    "NvAPI_DRS_SaveSettingsToFile",
                )?,
                create_profile: need(nv.resolve_fn(ID_CREATE_PROFILE), "NvAPI_DRS_CreateProfile")?,
                delete_profile: need(nv.resolve_fn(ID_DELETE_PROFILE), "NvAPI_DRS_DeleteProfile")?,
                get_profile_info: need(
                    nv.resolve_fn(ID_GET_PROFILE_INFO),
                    "NvAPI_DRS_GetProfileInfo",
                )?,
                find_profile: need(
                    nv.resolve_fn(ID_FIND_PROFILE_BY_NAME),
                    "NvAPI_DRS_FindProfileByName",
                )?,
                enum_profiles: need(nv.resolve_fn(ID_ENUM_PROFILES), "NvAPI_DRS_EnumProfiles")?,
                get_num_profiles: need(
                    nv.resolve_fn(ID_GET_NUM_PROFILES),
                    "NvAPI_DRS_GetNumProfiles",
                )?,
                create_application: need(
                    nv.resolve_fn(ID_CREATE_APPLICATION),
                    "NvAPI_DRS_CreateApplication",
                )?,
                delete_application: need(
                    nv.resolve_fn(ID_DELETE_APPLICATION),
                    "NvAPI_DRS_DeleteApplication",
                )?,
                find_application: need(
                    nv.resolve_fn(ID_FIND_APPLICATION_BY_NAME),
                    "NvAPI_DRS_FindApplicationByName",
                )?,
                set_setting: need(nv.resolve_fn(ID_SET_SETTING), "NvAPI_DRS_SetSetting")?,
                get_setting: need(nv.resolve_fn(ID_GET_SETTING), "NvAPI_DRS_GetSetting")?,
                delete_setting: need(
                    nv.resolve_fn(ID_DELETE_PROFILE_SETTING),
                    "NvAPI_DRS_DeleteProfileSetting",
                )?,
                get_base_profile: need(
                    nv.resolve_fn(ID_GET_BASE_PROFILE),
                    "NvAPI_DRS_GetBaseProfile",
                )?,
                get_global_profile: need(
                    nv.resolve_fn(ID_GET_CURRENT_GLOBAL_PROFILE),
                    "NvAPI_DRS_GetCurrentGlobalProfile",
                )?,
            })
        }
    }
}

/// One open DRS session with the settings loaded. Dropping it destroys the
/// session; unsaved changes are discarded.
pub struct DrsSession<'a> {
    fns: DrsFns,
    h: Handle,
    _nv: PhantomData<&'a Nvapi>,
}

/// `Ok(())` for `NVAPI_OK`, else the mapped error.
fn st(code: i32, call: &'static str) -> Result<(), DrsError> {
    check(code, call).map_err(DrsError::from)
}

impl<'a> DrsSession<'a> {
    /// Create a session and load the settings (`NvAPI_DRS_CreateSession`,
    /// `NvAPI_DRS_LoadSettings`). A machine without the NVIDIA driver is
    /// `DrsError::Nvapi(NvapiError::NotSupported)`.
    pub fn open(nv: &'a Nvapi) -> Result<DrsSession<'a>, DrsError> {
        let fns = DrsFns::resolve(nv)?;
        let mut h: Handle = null_mut();
        // SAFETY: `h` is a valid out pointer.
        st(
            unsafe { (fns.create_session)(&mut h) },
            "NvAPI_DRS_CreateSession",
        )?;
        let s = DrsSession {
            fns,
            h,
            _nv: PhantomData,
        };
        // On error `s` is dropped, which destroys the session.
        // SAFETY: valid session handle.
        st(
            unsafe { (s.fns.load_settings)(s.h) },
            "NvAPI_DRS_LoadSettings",
        )?;
        Ok(s)
    }

    /// Number of profiles (`NvAPI_DRS_GetNumProfiles`).
    pub fn profile_count(&self) -> Result<u32, DrsError> {
        let mut n = 0u32;
        // SAFETY: valid session and out pointer.
        st(
            unsafe { (self.fns.get_num_profiles)(self.h, &mut n) },
            "NvAPI_DRS_GetNumProfiles",
        )?;
        Ok(n)
    }

    /// Save the whole database to `path` (`NvAPI_DRS_SaveSettingsToFile`).
    fn save_to_file(&self, path: &Path) -> Result<(), DrsError> {
        let w = path_text(path)?;
        // SAFETY: valid session; `w` is a NUL-terminated buffer of the
        // documented NvAPI_UnicodeString size.
        st(
            unsafe { (self.fns.save_to_file)(self.h, w.as_ptr()) },
            "NvAPI_DRS_SaveSettingsToFile",
        )
    }

    /// Load the whole database from `path` into this session
    /// (`NvAPI_DRS_LoadSettingsFromFile`); [`DrsStore::save`] commits it.
    fn load_from_file(&mut self, path: &Path) -> Result<(), DrsError> {
        let w = path_text(path)?;
        // SAFETY: as in `save_to_file`.
        st(
            unsafe { (self.fns.load_from_file)(self.h, w.as_ptr()) },
            "NvAPI_DRS_LoadSettingsFromFile",
        )
    }

    /// The handle of the profile called `name`.
    fn handle_of(&self, name: &str) -> Result<Option<Handle>, DrsError> {
        let w = unicode(name).ok_or_else(|| DrsError::BadText(name.chars().take(40).collect()))?;
        let mut h: Handle = null_mut();
        // SAFETY: valid session, NUL-terminated name buffer, out pointer.
        let code = unsafe { (self.fns.find_profile)(self.h, w.as_ptr(), &mut h) };
        if code == status::PROFILE_NOT_FOUND {
            return Ok(None);
        }
        st(code, "NvAPI_DRS_FindProfileByName")?;
        Ok(Some(h))
    }

    fn info_of(&self, h: Handle) -> Result<DrsProfile, DrsError> {
        let mut p = new_profile();
        // SAFETY: valid session and profile handle; `p` is a versioned
        // NVDRS_PROFILE_V1.
        st(
            unsafe { (self.fns.get_profile_info)(self.h, h, &mut *p) },
            "NvAPI_DRS_GetProfileInfo",
        )?;
        Ok(DrsProfile {
            name: from_unicode(&p.profile_name),
            is_predefined: p.is_predefined != 0,
            app_count: p.num_of_apps,
            setting_count: p.num_of_settings,
        })
    }

    /// How `profile` holds setting `id`, if it is known to the profile at
    /// all; read-only.
    pub fn setting_info(&self, profile: &str, id: u32) -> Result<Option<SettingInfo>, DrsError> {
        let Some(h) = self.handle_of(profile)? else {
            return Ok(None);
        };
        let mut s = new_setting(id);
        // SAFETY: valid session and profile handle; versioned setting.
        let code = unsafe { (self.fns.get_setting)(self.h, h, id, &mut *s) };
        if code == status::SETTING_NOT_FOUND {
            return Ok(None);
        }
        st(code, "NvAPI_DRS_GetSetting")?;
        Ok(Some(SettingInfo {
            location: s.setting_location,
            is_predefined: s.is_current_predefined != 0,
            is_dword: s.setting_type == DWORD_TYPE,
            value: s.current[0],
        }))
    }

    /// Refuse the base and global profiles, by their fixed names and by the
    /// names the driver reports for them.
    fn refuse_reserved(&self, profile: &str) -> Result<(), DrsError> {
        if self.is_reserved_profile(profile)? {
            return Err(DrsError::Reserved(profile.to_string()));
        }
        Ok(())
    }

    /// The base and the current global profile: (name, handle).
    fn reserved_profiles(&self) -> Result<Vec<(String, Handle)>, DrsError> {
        let mut out = Vec::new();
        for (f, call) in [
            (self.fns.get_base_profile, "NvAPI_DRS_GetBaseProfile"),
            (
                self.fns.get_global_profile,
                "NvAPI_DRS_GetCurrentGlobalProfile",
            ),
        ] {
            let mut h: Handle = null_mut();
            // SAFETY: valid session and out pointer.
            st(unsafe { f(self.h, &mut h) }, call)?;
            out.push((self.info_of(h)?.name, h));
        }
        Ok(out)
    }

    fn handle_required(&self, name: &str) -> Result<Handle, DrsError> {
        self.handle_of(name)?
            .ok_or_else(|| DrsError::ProfileMissing(name.to_string()))
    }
}

/// True if `name` (whose profile handle is `handle`, if it exists) is one of
/// the `reserved` (name, handle) pairs, by name OR by handle, or not a usable
/// name at all.
pub(crate) fn is_reserved_by<H: PartialEq>(
    name: &str,
    handle: Option<&H>,
    reserved: &[(String, H)],
) -> bool {
    !is_plausible_profile_name(name)
        || reserved
            .iter()
            .any(|(n, h)| n == name || handle.is_some_and(|x| x == h))
}

/// How a profile holds one DWORD setting (`NVDRS_SETTING`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettingInfo {
    /// `NVDRS_SETTING_LOCATION`: 0 current profile, 1 global, 2 base, 3 default.
    pub location: u32,
    /// `isCurrentPredefined`: the value is NVIDIA's predefined one, not a
    /// user value.
    pub is_predefined: bool,
    pub is_dword: bool,
    pub value: u32,
}

impl SettingInfo {
    /// The value, only if it is a USER value of the profile itself.
    pub fn user_value(&self) -> Option<u32> {
        user_value(self.location, self.is_predefined, self.is_dword, self.value)
    }
}

/// The mapping the journal relies on: a setting reads as a number only when
/// the profile itself holds a USER value (current-profile location, not
/// predefined, a DWORD). A value inherited from the global or base profile, a
/// driver default, or a predefined value of a built-in profile reads as
/// absent, so that reverting an "absent" original deletes the override and
/// the driver falls back to exactly what it used before.
pub fn user_value(location: u32, is_predefined: bool, is_dword: bool, value: u32) -> Option<u32> {
    (location == CURRENT_PROFILE_LOCATION && !is_predefined && is_dword).then_some(value)
}

impl Drop for DrsSession<'_> {
    fn drop(&mut self) {
        // SAFETY: the handle came from NvAPI_DRS_CreateSession and is
        // destroyed once. Nothing useful can be done if it fails.
        let _ = unsafe { (self.fns.destroy_session)(self.h) };
    }
}

/// `path` as a driver string.
fn path_text(path: &Path) -> Result<Box<[u16; UNICODE_MAX]>, DrsError> {
    let s = path
        .to_str()
        .ok_or_else(|| DrsError::BadText(path.display().to_string()))?;
    unicode(s).ok_or_else(|| DrsError::BadText(s.chars().take(60).collect()))
}

impl DrsStore for DrsSession<'_> {
    fn profile_info(&self, name: &str) -> Result<Option<DrsProfile>, DrsError> {
        match self.handle_of(name)? {
            Some(h) => self.info_of(h).map(Some),
            None => Ok(None),
        }
    }

    fn list_profiles(&self) -> Result<Vec<DrsProfile>, DrsError> {
        let mut out = Vec::new();
        for index in 0..100_000u32 {
            let mut h: Handle = null_mut();
            // SAFETY: valid session and out pointer.
            let code = unsafe { (self.fns.enum_profiles)(self.h, index, &mut h) };
            if code == status::END_ENUMERATION {
                break;
            }
            st(code, "NvAPI_DRS_EnumProfiles")?;
            out.push(self.info_of(h)?);
        }
        Ok(out)
    }

    fn exe_owner(&self, exe: &str) -> Result<Option<String>, DrsError> {
        let w = unicode(exe).ok_or_else(|| DrsError::BadText(exe.chars().take(40).collect()))?;
        let mut h: Handle = null_mut();
        let mut app = new_application();
        // SAFETY: valid session, NUL-terminated name, out handle, and a
        // versioned NVDRS_APPLICATION_V4.
        let code = unsafe { (self.fns.find_application)(self.h, w.as_ptr(), &mut h, &mut *app) };
        if code == status::EXECUTABLE_NOT_FOUND || code == status::PROFILE_NOT_FOUND {
            return Ok(None);
        }
        st(code, "NvAPI_DRS_FindApplicationByName")?;
        Ok(Some(self.info_of(h)?.name))
    }

    fn create_profile(&mut self, name: &str) -> Result<(), DrsError> {
        if !is_p0und_name(name) {
            return Err(DrsError::NotOurProfile(name.to_string()));
        }
        let mut p = new_profile();
        set_unicode(&mut p.profile_name, name)?;
        p.gpu_support = 1; // GeForce
        let mut h: Handle = null_mut();
        // SAFETY: valid session, versioned profile, out handle.
        st(
            unsafe { (self.fns.create_profile)(self.h, &mut *p, &mut h) },
            "NvAPI_DRS_CreateProfile",
        )
    }

    fn bind_exe(&mut self, profile: &str, exe: &str) -> Result<(), DrsError> {
        if !is_p0und_name(profile) {
            return Err(DrsError::NotOurProfile(profile.to_string()));
        }
        let h = self.handle_required(profile)?;
        let mut app = new_application();
        set_unicode(&mut app.app_name, exe)?;
        set_unicode(&mut app.user_friendly_name, exe)?;
        // SAFETY: valid session and profile handle; versioned application.
        let code = unsafe { (self.fns.create_application)(self.h, h, &mut *app) };
        if code == status::EXECUTABLE_ALREADY_IN_USE {
            let owner = self.exe_owner(exe)?.unwrap_or_default();
            return Err(DrsError::ExeBoundElsewhere {
                exe: exe.to_string(),
                profile: owner,
            });
        }
        st(code, "NvAPI_DRS_CreateApplication")
    }

    fn delete_profile(&mut self, name: &str, exe: &str) -> Result<(), DrsError> {
        if !is_p0und_name(name) {
            return Err(DrsError::NotOurProfile(name.to_string()));
        }
        let Some(h) = self.handle_of(name)? else {
            return Ok(());
        };
        let info = self.info_of(h)?;
        if info.is_predefined {
            return Err(DrsError::Predefined(name.to_string()));
        }
        if info.name != name {
            return Err(DrsError::NotOurProfile(info.name));
        }
        let w = unicode(exe).ok_or_else(|| DrsError::BadText(exe.chars().take(40).collect()))?;
        // SAFETY: valid session and profile handle, NUL-terminated name.
        let code = unsafe { (self.fns.delete_application)(self.h, h, w.as_ptr()) };
        if code != status::EXECUTABLE_NOT_FOUND {
            st(code, "NvAPI_DRS_DeleteApplication")?;
        }
        // SAFETY: valid session and profile handle; the profile is ours
        // (checked above), user-defined, and now has no binding we made.
        st(
            unsafe { (self.fns.delete_profile)(self.h, h) },
            "NvAPI_DRS_DeleteProfile",
        )
    }

    fn reserved_profile_names(&self) -> Result<Vec<String>, DrsError> {
        Ok(self
            .reserved_profiles()?
            .into_iter()
            .map(|(n, _)| n)
            .collect())
    }

    fn is_reserved_profile(&self, name: &str) -> Result<bool, DrsError> {
        if !is_plausible_profile_name(name) {
            return Ok(true);
        }
        let handle = self.handle_of(name)?;
        Ok(is_reserved_by(
            name,
            handle.as_ref(),
            &self.reserved_profiles()?,
        ))
    }

    fn get_setting(&self, profile: &str, id: u32) -> Result<Option<u32>, DrsError> {
        Ok(self.setting_info(profile, id)?.and_then(|i| i.user_value()))
    }

    fn set_setting(&mut self, profile: &str, id: u32, value: u32) -> Result<(), DrsError> {
        self.refuse_reserved(profile)?;
        if setting_by_id(id).is_none() {
            return Err(DrsError::BadSetting(format!(
                "setting {id:#x} is not in the p0und table"
            )));
        }
        let h = self.handle_required(profile)?;
        let mut s = new_setting(id);
        s.setting_type = DWORD_TYPE;
        s.setting_location = CURRENT_PROFILE_LOCATION;
        s.current[0] = value;
        // SAFETY: valid session and profile handle; versioned DWORD setting.
        st(
            unsafe { (self.fns.set_setting)(self.h, h, &mut *s) },
            "NvAPI_DRS_SetSetting",
        )
    }

    fn delete_setting(&mut self, profile: &str, id: u32) -> Result<(), DrsError> {
        self.refuse_reserved(profile)?;
        if setting_by_id(id).is_none() {
            return Err(DrsError::BadSetting(format!(
                "setting {id:#x} is not in the p0und table"
            )));
        }
        let Some(h) = self.handle_of(profile)? else {
            return Ok(());
        };
        // SAFETY: valid session and profile handle.
        let code = unsafe { (self.fns.delete_setting)(self.h, h, id) };
        if code == status::SETTING_NOT_FOUND {
            return Ok(());
        }
        st(code, "NvAPI_DRS_DeleteProfileSetting")
    }

    fn save(&mut self) -> Result<(), DrsError> {
        // SAFETY: valid session.
        st(
            unsafe { (self.fns.save_settings)(self.h) },
            "NvAPI_DRS_SaveSettings",
        )
    }
}

/// A name this module may create or change: `p0und-` and at least one more
/// character, printable ASCII without separators. (The state backend is
/// stricter: `p0und_core::nvprofile::is_our_profile`.) No built-in NVIDIA
/// profile starts with `p0und-`.
fn is_p0und_name(name: &str) -> bool {
    name.strip_prefix(p0und_core::nvprofile::PROFILE_PREFIX)
        .is_some_and(|rest| {
            !rest.is_empty()
                && rest.len() <= 32
                && rest
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

// ------------------------------------------------------------ shared logic

/// Refuse values the header does not allow for the settings that have a
/// range (`PREFERRED_PSTATE_MAX` = 5, `FRL_FPS_MAX` = 0x3ff).
pub(crate) fn check_value(id: u32, value: u32) -> Result<(), DrsError> {
    let setting = setting_by_id(id).ok_or_else(|| {
        DrsError::BadSetting(format!("setting {id:#x} is not in the p0und table"))
    })?;
    let max = match setting.slug {
        "power_management_mode" => Some(5),
        "max_frame_rate" => Some(FRL_FPS_MAX),
        _ => None,
    };
    match max {
        Some(m) if value > m => Err(DrsError::BadSetting(format!(
            "{} {value} is above the driver maximum {m}",
            setting.label
        ))),
        _ => Ok(()),
    }
}

/// Make sure our profile `name` exists and is bound to `exe`; create both if
/// not (after `backup` succeeded: a failing backup refuses the write), then
/// persist. Refuses a built-in profile and an executable that another
/// profile owns.
pub(crate) fn ensure_profile<S: DrsStore + ?Sized>(
    s: &mut S,
    name: &str,
    exe: &str,
    backup: &mut dyn FnMut() -> Result<(), String>,
) -> Result<(), DrsError> {
    match s.profile_info(name)? {
        Some(p) => {
            if p.is_predefined {
                return Err(DrsError::Predefined(name.to_string()));
            }
            match s.exe_owner(exe)? {
                Some(owner) if owner == name => return Ok(()),
                Some(owner) => {
                    return Err(DrsError::ExeBoundElsewhere {
                        exe: exe.to_string(),
                        profile: owner,
                    })
                }
                None => s.bind_exe(name, exe)?,
            }
        }
        None => {
            if let Some(owner) = s.exe_owner(exe)? {
                return Err(DrsError::ExeBoundElsewhere {
                    exe: exe.to_string(),
                    profile: owner,
                });
            }
            // The first write of the session: back the database up first.
            backup().map_err(DrsError::Backup)?;
            s.create_profile(name)?;
            if let Err(e) = s.bind_exe(name, exe) {
                let _ = s.delete_profile(name, exe);
                return Err(e);
            }
        }
    }
    s.save()
}

/// The profile a write for `profile` may go to: not the base or global
/// profile (fixed names and the names the driver reports), and either one of
/// our own `p0und-<game>` profiles or a profile that currently owns one of
/// the two game executables.
pub fn check_target<S: DrsStore + ?Sized>(s: &S, profile: &str) -> Result<(), DrsError> {
    if s.is_reserved_profile(profile)? {
        return Err(DrsError::Reserved(profile.to_string()));
    }
    if is_our_profile(profile) {
        return Ok(());
    }
    for game in [Game::Fortnite, Game::Valorant] {
        if s.exe_owner(&game.process_image())?.as_deref() == Some(profile) {
            return Ok(());
        }
    }
    Err(DrsError::NotGameProfile(profile.to_string()))
}

/// The profile that is the target of a game's settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// A profile that already owns the game's executable: NVIDIA's built-in
    /// one, or our own `p0und-<game>` from an earlier run.
    Owner(String),
    /// Nothing owns the executable: our own `p0und-<game>` is to be created
    /// and bound (`exists` when it exists but is not bound yet).
    CreateOwn { name: String, exists: bool },
}

impl Target {
    pub fn profile(&self) -> &str {
        match self {
            Target::Owner(n) => n,
            Target::CreateOwn { name, .. } => name,
        }
    }
}

/// Find the target of `game`: the owner of its executable, else our own
/// profile name. An owner that is the base or global profile (impossible in
/// practice) is refused with [`DrsError::ExeBoundElsewhere`].
///
/// An added game has no driver tweaks: it is refused before the driver is
/// asked anything.
pub fn resolve_target<S: DrsStore + ?Sized>(s: &S, game: Game) -> Result<Target, DrsError> {
    let exe = game.process_image();
    if matches!(game, Game::Custom(_)) {
        return Err(DrsError::UnknownExe(exe));
    }
    match s.exe_owner(&exe)? {
        Some(owner) => {
            if s.is_reserved_profile(&owner)? {
                return Err(DrsError::ExeBoundElsewhere {
                    exe: exe.to_string(),
                    profile: owner,
                });
            }
            Ok(Target::Owner(owner))
        }
        None => {
            let name = profile_name(game);
            let exists = s.profile_info(&name)?.is_some();
            Ok(Target::CreateOwn { name, exists })
        }
    }
}

/// What [`game_profile`] reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameProfile {
    /// The profile to build the tweaks for (`nvidia_profile_tweak_for`).
    pub name: String,
    /// True when it is one of NVIDIA's (or the user's) profiles rather than
    /// our own `p0und-<game>`: tweaks for it have no profile marker.
    pub foreign: bool,
    /// False when our own profile still has to be created.
    pub exists: bool,
}

/// The target profile of `game` right now (read-only). Fails with
/// `ErrorKind::Unsupported` when there is no NVIDIA driver.
pub fn game_profile(game: Game) -> io::Result<GameProfile> {
    let t = with_shared(|nv| -> Result<Target, DrsError> {
        resolve_target(&DrsSession::open(nv)?, game)
    })?;
    let name = t.profile().to_string();
    Ok(GameProfile {
        foreign: !is_our_profile(&name),
        exists: !matches!(t, Target::CreateOwn { exists: false, .. }),
        name,
    })
}

// ------------------------------------------------------------- public API

/// Save the whole database to `path` through a session of its own (never
/// through [`with_shared`], so it can run inside a closure that already holds
/// the shared NVAPI).
fn backup_to(nv: &Nvapi, path: &Path) -> io::Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    DrsSession::open(nv)?.save_to_file(path)?;
    match std::fs::metadata(path) {
        Ok(m) if m.len() > 0 => Ok(()),
        _ => Err(io::Error::other(format!(
            "the driver reported success but {} is missing or empty",
            path.display()
        ))),
    }
}

/// Save the whole driver profile database to `path`
/// (`NvAPI_DRS_SaveSettingsToFile`). Read-only for the database. Fails with
/// `ErrorKind::Unsupported` when there is no NVIDIA driver.
pub fn backup(path: &Path) -> io::Result<()> {
    with_shared(|nv| Ok::<_, DrsError>(backup_to(nv, path))).map_err(io::Error::from)?
}

/// Replace the whole driver profile database with the one in `path` (a file
/// written by [`backup`]) and persist it. This undoes EVERY change made to
/// the database since the backup, not only ours; it is the disaster-recovery
/// path.
pub fn restore(path: &Path) -> io::Result<()> {
    if !path.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("no backup file at {}", path.display()),
        ));
    }
    with_shared(|nv| -> Result<(), DrsError> {
        let mut s = DrsSession::open(nv)?;
        s.load_from_file(path)?;
        s.save()
    })?;
    Ok(())
}

/// Set `settings` (`(setting id, value)` pairs from the p0und table) in the
/// profile that owns the game executable `exe_name`
/// (`FortniteClient-Win64-Shipping.exe`, `VALORANT-Win64-Shipping.exe`), or,
/// if no profile owns it, in our own `p0und-<game>`, created and bound first.
/// Persistent and NOT journalled: use `StateKey::NvDrs` for reversible
/// changes. Every setting and value is checked before anything is written;
/// the database is backed up first.
pub fn set_for_exe(exe_name: &str, settings: &[(u32, u32)]) -> io::Result<()> {
    // The two built-in games only: a game the user added is recognised by
    // name too, and its driver profile is never written.
    let game = Game::from_image(exe_name)
        .filter(|g| !matches!(g, Game::Custom(_)))
        .filter(|g| g.process_image().eq_ignore_ascii_case(exe_name.trim()))
        .ok_or_else(|| DrsError::UnknownExe(exe_name.to_string()))?;
    for &(id, value) in settings {
        if id == PROFILE_MARKER {
            return Err(DrsError::BadSetting("setting 0 is the profile marker".into()).into());
        }
        check_value(id, value)?;
    }
    let exe = game.process_image();
    with_shared(|nv| -> Result<(), DrsError> {
        let mut s = DrsSession::open(nv)?;
        let profile = match resolve_target(&s, game)? {
            Target::Owner(name) => {
                check_target(&s, &name)?;
                backup_now_with(nv).map_err(|e| DrsError::Backup(e.to_string()))?;
                name
            }
            Target::CreateOwn { name, .. } => {
                ensure_profile(&mut s, &name, &exe, &mut || {
                    backup_now_with(nv).map(|_| ()).map_err(|e| e.to_string())
                })?;
                name
            }
        };
        for &(id, value) in settings {
            s.set_setting(&profile, id, value)?;
        }
        s.save()
    })?;
    Ok(())
}

/// The executable file name our profile `name` is bound to.
pub(crate) fn exe_of(name: &str) -> Result<String, DrsError> {
    if !is_our_profile(name) {
        return Err(DrsError::NotOurProfile(name.to_string()));
    }
    exe_for_profile(name).ok_or_else(|| DrsError::NotOurProfile(name.to_string()))
}

// ---------------------------------------------------------------- backups

/// `nvdrs-<unix ms>.nvdrs`.
pub fn backup_file_name(unix_millis: u128) -> String {
    format!("nvdrs-{unix_millis}.nvdrs")
}

/// The timestamp in a name made by [`backup_file_name`].
fn backup_stamp(file_name: &str) -> Option<u128> {
    let digits = file_name.strip_prefix("nvdrs-")?.strip_suffix(".nvdrs")?;
    (!digits.is_empty() && digits.len() <= 20 && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| digits.parse().ok())
        .flatten()
}

/// `%LOCALAPPDATA%\p0und\backups` (or `<P0UND_DATA_DIR>\local\backups`).
pub fn backups_dir() -> io::Result<PathBuf> {
    Ok(crate::paths::local_data_dir()?.join("backups"))
}

/// Delete all but the newest `keep` files named like [`backup_file_name`] in
/// `dir`; returns how many were deleted. Other files are never touched.
pub fn prune_backups(dir: &Path, keep: usize) -> io::Result<usize> {
    let mut found: Vec<(u128, PathBuf)> = Vec::new();
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        let name = e.file_name();
        if let Some(stamp) = name.to_str().and_then(backup_stamp) {
            if e.file_type().is_ok_and(|t| t.is_file()) {
                found.push((stamp, e.path()));
            }
        }
    }
    found.sort_by(|a, b| b.0.cmp(&a.0));
    let mut deleted = 0;
    for (_, path) in found.into_iter().skip(keep) {
        if std::fs::remove_file(&path).is_ok() {
            deleted += 1;
        }
    }
    Ok(deleted)
}

/// [`backup_now`] on an already loaded NVAPI.
pub(crate) fn backup_now_with(nv: &Nvapi) -> io::Result<PathBuf> {
    let dir = backups_dir()?;
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let path = dir.join(backup_file_name(millis));
    backup_to(nv, &path)?;
    let _ = prune_backups(&dir, BACKUPS_KEPT);
    Ok(path)
}

/// Back the database up to a new `nvdrs-<unix ms>.nvdrs` in [`backups_dir`]
/// and keep only the newest [`BACKUPS_KEPT`]. Returns the new file's path.
pub fn backup_now() -> io::Result<PathBuf> {
    with_shared(|nv| Ok::<_, DrsError>(backup_now_with(nv))).map_err(io::Error::from)?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interface_ids_match_nvapi_interface_h() {
        // This test PINS the ids against later edits: the literals below were
        // copied from nvapi_interface.h (commit 51e5aae4, lines 510 to 542) at
        // the time of writing, independently of the constants under test. A
        // change to either side must be re-checked against the header.
        let table: [(&str, u32); 18] = [
            ("CreateSession", ID_CREATE_SESSION),
            ("DestroySession", ID_DESTROY_SESSION),
            ("LoadSettings", ID_LOAD_SETTINGS),
            ("SaveSettings", ID_SAVE_SETTINGS),
            ("LoadSettingsFromFile", ID_LOAD_SETTINGS_FROM_FILE),
            ("SaveSettingsToFile", ID_SAVE_SETTINGS_TO_FILE),
            ("CreateProfile", ID_CREATE_PROFILE),
            ("DeleteProfile", ID_DELETE_PROFILE),
            ("GetProfileInfo", ID_GET_PROFILE_INFO),
            ("FindProfileByName", ID_FIND_PROFILE_BY_NAME),
            ("EnumProfiles", ID_ENUM_PROFILES),
            ("GetNumProfiles", ID_GET_NUM_PROFILES),
            ("CreateApplication", ID_CREATE_APPLICATION),
            ("DeleteApplication", ID_DELETE_APPLICATION),
            ("FindApplicationByName", ID_FIND_APPLICATION_BY_NAME),
            ("SetSetting", ID_SET_SETTING),
            ("GetSetting", ID_GET_SETTING),
            ("DeleteProfileSetting", ID_DELETE_PROFILE_SETTING),
        ];
        let want: [u32; 18] = [
            0x0694d52e, 0xdad9cff8, 0x375dbd6b, 0xfcbc7e14, 0xd3ede889, 0x2be25df8, 0xcc176068,
            0x17093206, 0x61cd6fd6, 0x7e4a9a0b, 0xbc371ee0, 0x1dae4fbc, 0x4347a9de, 0x2c694bc6,
            0xeee566b2, 0x577dd202, 0x73bf8338, 0xe4a26362,
        ];
        for ((name, got), want) in table.iter().zip(want) {
            assert_eq!(*got, want, "{name}");
        }
    }

    #[test]
    fn structure_sizes_and_versions_follow_nvapi_h() {
        assert_eq!(std::mem::size_of::<NvdrsSetting>(), 12320);
        assert_eq!(std::mem::size_of::<NvdrsApplication>(), 20492);
        assert_eq!(std::mem::size_of::<NvdrsProfile>(), 4116);
        // MAKE_NVAPI_VERSION(type, ver) = sizeof(type) | (ver << 16)
        assert_eq!(SETTING_VER, 12320 | (1 << 16));
        assert_eq!(APPLICATION_VER, 20492 | (4 << 16));
        assert_eq!(PROFILE_VER, 4116 | (1 << 16));
        // Field offsets of NVDRS_SETTING_V1 (pack 4): name at 4, id after
        // 2048 UTF-16 units, the value unions after the five u32 fields.
        let s = new_setting(7);
        let base = &*s as *const NvdrsSetting as usize;
        let off = |p: usize| p - base;
        assert_eq!(off(std::ptr::addr_of!(s.setting_name) as usize), 4);
        assert_eq!(off(std::ptr::addr_of!(s.setting_id) as usize), 4100);
        assert_eq!(off(std::ptr::addr_of!(s.setting_location) as usize), 4108);
        assert_eq!(off(std::ptr::addr_of!(s.predefined) as usize), 4120);
        assert_eq!(off(std::ptr::addr_of!(s.current) as usize), 8220);
        assert_eq!({ s.version }, SETTING_VER);
        assert_eq!({ s.setting_id }, 7);
        // NVDRS_APPLICATION_V4: commandLine follows the bit-field word.
        let a = new_application();
        let base = &*a as *const NvdrsApplication as usize;
        assert_eq!(std::ptr::addr_of!(a.flags) as usize - base, 16392);
        assert_eq!(std::ptr::addr_of!(a.command_line) as usize - base, 16396);
    }

    #[test]
    fn unicode_buffers_are_nul_terminated_and_refuse_bad_text() {
        let b = unicode("p0und-fortnite").unwrap();
        assert_eq!(from_unicode(&b[..]), "p0und-fortnite");
        assert_eq!(b[14], 0);
        assert_eq!(b.len(), 2048);
        assert!(unicode("a\0b").is_none());
        assert!(unicode(&"x".repeat(2048)).is_none());
        assert!(unicode(&"x".repeat(2047)).is_some());
        assert_eq!(from_unicode(&[0x48, 0x69, 0, 0x21]), "Hi");
    }

    #[test]
    fn only_p0und_names_can_be_created_or_changed() {
        for ok in ["p0und-fortnite", "p0und-valorant", "p0und-selftest"] {
            assert!(is_p0und_name(ok), "{ok}");
        }
        for bad in [
            "",
            "p0und-",
            "Base Profile",
            "Global",
            "Fortnite",
            "P0UND-selftest",
            "p0und-a b",
            "p0und-a\\b",
            "p0und-é",
            "xp0und-a",
            &format!("p0und-{}", "a".repeat(33)),
        ] {
            assert!(!is_p0und_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn values_are_checked_against_the_header_ranges() {
        assert!(check_value(0x1057_EB71, 5).is_ok());
        assert!(check_value(0x1057_EB71, 6).is_err());
        assert!(check_value(0x1083_5002, 0x3ff).is_ok());
        assert!(check_value(0x1083_5002, 0x400).is_err());
        assert!(check_value(0x00AC_8497, u32::MAX).is_ok());
        assert!(check_value(0x1234, 1).is_err());
        assert!(check_value(PROFILE_MARKER, 1).is_err());
    }

    #[test]
    fn backup_names_sort_by_time_and_unrelated_names_are_ignored() {
        assert_eq!(backup_file_name(1700000000123), "nvdrs-1700000000123.nvdrs");
        assert_eq!(
            backup_stamp("nvdrs-1700000000123.nvdrs"),
            Some(1700000000123)
        );
        for bad in [
            "nvdrs-.nvdrs",
            "nvdrs-12.bak",
            "nvdrs-1x2.nvdrs",
            "xnvdrs-12.nvdrs",
            "nvdrs-12.nvdrs.old",
            "nvdrs--1.nvdrs",
            "",
        ] {
            assert_eq!(backup_stamp(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn pruning_keeps_the_newest_five_and_nothing_else_is_deleted() {
        let dir = std::env::temp_dir().join(format!("p0und-nvdrs-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for stamp in [5u128, 100, 7, 99, 3, 1000, 20, 8] {
            std::fs::write(dir.join(backup_file_name(stamp)), b"x").unwrap();
        }
        for other in ["notes.txt", "nvdrs-9.bak", "nvdrs-abc.nvdrs"] {
            std::fs::write(dir.join(other), b"keep").unwrap();
        }
        std::fs::create_dir_all(dir.join("nvdrs-1.nvdrs")).unwrap();
        assert_eq!(prune_backups(&dir, BACKUPS_KEPT).unwrap(), 3);
        let mut left: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        let mut want: Vec<String> = [1000u128, 100, 99, 20, 8]
            .iter()
            .map(|s| backup_file_name(*s))
            .chain(
                [
                    "notes.txt",
                    "nvdrs-9.bak",
                    "nvdrs-abc.nvdrs",
                    "nvdrs-1.nvdrs",
                ]
                .map(String::from),
            )
            .collect();
        want.sort();
        assert_eq!(left, want);
        // Fewer than the limit: nothing happens.
        assert_eq!(prune_backups(&dir, 50).unwrap(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn set_for_exe_refuses_unknown_executables_and_bad_settings_before_any_driver_call() {
        for bad in [
            "notepad.exe",
            "",
            "FortniteLauncher.exe",
            "FortniteClient-Win64-Shipping_BE.exe",
            r"C:\x\FortniteClient-Win64-Shipping.exe",
        ] {
            let e = set_for_exe(bad, &[(0x1057_EB71, 1)]).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{bad:?}: {e}");
        }
        let exe = "FortniteClient-Win64-Shipping.exe";
        for bad in [
            vec![(0x1234, 1)],
            vec![(PROFILE_MARKER, 1)],
            vec![(0x1057_EB71, 9)],
        ] {
            let e = set_for_exe(exe, &bad).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{bad:?}: {e}");
        }
    }

    // Written after the check it pins, on purpose: without that check this
    // test would reach the real driver database.
    #[test]
    fn a_game_the_user_added_is_refused_before_any_driver_call() {
        use p0und_core::game::CustomId;
        use p0und_core::games::{activate, CustomGame};
        let _turn = crate::ADDED_GAMES_TURN
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let id = CustomId::new(21).unwrap();
        activate(&[CustomGame {
            id,
            name: "Added".to_string(),
            path: r"D:\T21\p0und-test-nv.exe".to_string(),
        }]);
        assert_eq!(
            Game::from_image("p0und-test-nv.exe"),
            Some(Game::Custom(id))
        );
        let e = set_for_exe("p0und-test-nv.exe", &[]).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{e}");
        assert!(e.to_string().contains("p0und-test-nv.exe"), "{e}");
        activate(&[]);
    }

    #[test]
    fn base_and_global_profile_ids_match_nvapi_interface_h() {
        // Pins the two ids against later edits; literals copied from
        // nvapi_interface.h (commit 51e5aae4) at the time of writing:
        // GetCurrentGlobalProfile and GetBaseProfile.
        assert_eq!(ID_GET_CURRENT_GLOBAL_PROFILE, 0x617bff9f);
        assert_eq!(ID_GET_BASE_PROFILE, 0xda8466a0);
    }

    #[test]
    fn only_a_user_value_of_the_profile_itself_reads_as_a_number() {
        // (location, predefined, dword, value)
        let loc_current = CURRENT_PROFILE_LOCATION;
        assert_eq!(user_value(loc_current, false, true, 7), Some(7));
        assert_eq!(user_value(loc_current, false, true, 0), Some(0));
        // NVIDIA's predefined value in a built-in profile: absent.
        assert_eq!(user_value(loc_current, true, true, 4), None);
        // Inherited from the global (1), base (2) or default (3) profile.
        for loc in [1, 2, 3, 99] {
            assert_eq!(user_value(loc, false, true, 7), None, "location {loc}");
            assert_eq!(user_value(loc, true, true, 7), None, "location {loc}");
        }
        // Not a DWORD.
        assert_eq!(user_value(loc_current, false, false, 7), None);
        let info = SettingInfo {
            location: loc_current,
            is_predefined: true,
            is_dword: true,
            value: 4,
        };
        assert_eq!(info.user_value(), None);
        assert_eq!(
            SettingInfo {
                is_predefined: false,
                ..info
            }
            .user_value(),
            Some(4)
        );
    }

    #[test]
    fn a_profile_is_reserved_by_name_or_by_handle() {
        let reserved = vec![
            ("Base Profile".to_string(), 1u32),
            ("Global".to_string(), 2),
        ];
        // By name, whatever the handle.
        assert!(is_reserved_by("Base Profile", Some(&9), &reserved));
        assert!(is_reserved_by("Global", None, &reserved));
        // A different name that resolves to the same handle.
        assert!(is_reserved_by("Renamed Base", Some(&1), &reserved));
        assert!(is_reserved_by("Alias Of Global", Some(&2), &reserved));
        // Unrelated profile, unknown profile.
        assert!(!is_reserved_by("Fortnite", Some(&3), &reserved));
        assert!(!is_reserved_by("Fortnite", None, &reserved));
        // Malformed names are never usable.
        assert!(is_reserved_by("", Some(&3), &reserved));
        assert!(is_reserved_by(" Fortnite", None, &reserved));
    }

    #[test]
    fn restore_of_a_missing_file_is_not_found() {
        let e = restore(Path::new(r"C:\definitely\not\here.nvdrs")).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn errors_map_to_io_kinds() {
        let k = |e: DrsError| io::Error::from(e).kind();
        assert_eq!(
            k(DrsError::Nvapi(NvapiError::NotSupported("x".into()))),
            io::ErrorKind::Unsupported
        );
        assert_eq!(
            k(DrsError::ExeBoundElsewhere {
                exe: "a.exe".into(),
                profile: "Fortnite".into()
            }),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(
            k(DrsError::NotOurProfile("Base Profile".into())),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            k(DrsError::ProfileMissing("p0und-x".into())),
            io::ErrorKind::NotFound
        );
    }
}
