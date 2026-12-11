//! Windows backend for [`SystemState`].
//!
//! Handles registry values (typed through [`RegValue`] text), the active power
//! scheme and individual power settings (via `powercfg`), INI keys (with a
//! one-time `.p0und.bak` backup) and service run state (Service Control
//! Manager). Dev-mode process settings (`ProcSettings`) are delegated to
//! [`crate::procstate`], display modes (`DisplayMode`) to
//! [`crate::displaystate`], NVIDIA digital vibrance (`Vibrance`) to
//! [`crate::vibrancestate`], NVIDIA driver scaling (`NvScaling`) to
//! [`crate::nvscalingstate`], NVIDIA driver profile settings (`NvDrs`) to
//! [`crate::nvdrsstate`], and `Shell` (NIC properties, DSCP policies) to
//! [`crate::shellstate`].

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use p0und_core::ini::{ini_get, ini_remove, ini_set, validate_ini_parts};
use p0und_core::regval::{is_forbidden_registry_path, is_forbidden_service, RegValue};
use p0und_core::state::{Hive, StateKey, SysError, SystemState};
use p0und_core::writeguard;

use crate::{displaystate, nvdrsstate, nvscalingstate, procstate, shellstate, vibrancestate};

use windows::core::{Error as WinError, HRESULT, PCWSTR};
use windows::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_PATH_NOT_FOUND, ERROR_SERVICE_ALREADY_RUNNING,
    ERROR_SERVICE_DOES_NOT_EXIST, ERROR_SERVICE_NOT_ACTIVE, ERROR_SUCCESS, WIN32_ERROR,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_SET_VALUE, KEY_WRITE, REG_DWORD,
    REG_EXPAND_SZ, REG_OPTION_NON_VOLATILE, REG_QWORD, REG_SZ, REG_VALUE_TYPE,
};
use windows::Win32::System::Services::{
    CloseServiceHandle, ControlService, OpenSCManagerW, OpenServiceW, QueryServiceStatus,
    StartServiceW, SC_HANDLE, SC_MANAGER_CONNECT, SERVICE_CONTROL_STOP, SERVICE_QUERY_STATUS,
    SERVICE_START, SERVICE_STATUS, SERVICE_STOP,
};

/// Reads and writes real Windows state.
#[derive(Debug, Default)]
pub struct WinSystem;

impl WinSystem {
    pub fn new() -> WinSystem {
        WinSystem
    }
}

impl SystemState for WinSystem {
    fn read(&self, k: &StateKey) -> Result<Option<String>, SysError> {
        match k {
            StateKey::Registry { hive, path, name } => {
                check_registry_target(path, name)?;
                registry_read(*hive, path, name)
            }
            StateKey::ActivePowerScheme => active_scheme().map(Some),
            StateKey::PowerSetting {
                scheme,
                subgroup,
                setting,
                ac,
            } => power_setting_read(scheme, subgroup, setting, *ac),
            StateKey::IniKey { file, section, key } => ini_read(file, section, key),
            StateKey::ServiceRunning { name } => service_read(name),
            StateKey::ProcSettings {
                pid,
                created,
                image,
            } => procstate::read(*pid, *created, image),
            StateKey::DisplayMode { device } => displaystate::read(device),
            StateKey::Vibrance { display } => vibrancestate::read(display),
            StateKey::NvScaling { device } => nvscalingstate::read(device),
            StateKey::NvDrs { profile, setting } => nvdrsstate::read(profile, *setting),
            StateKey::Shell { id } => shellstate::read(id),
        }
    }

    fn write(&mut self, k: &StateKey, v: &str) -> Result<(), SysError> {
        guard_write(k, Some(v))?;
        match k {
            StateKey::Registry { hive, path, name } => {
                check_registry_target(path, name)?;
                registry_write(*hive, path, name, v)
            }
            StateKey::ActivePowerScheme => {
                run_powercfg(&set_active_args(v)?)?;
                Ok(())
            }
            StateKey::PowerSetting {
                scheme,
                subgroup,
                setting,
                ac,
            } => power_setting_write(scheme, subgroup, setting, *ac, v),
            StateKey::IniKey { file, section, key } => ini_write(file, section, key, v),
            StateKey::ServiceRunning { name } => service_write(name, v),
            StateKey::ProcSettings {
                pid,
                created,
                image,
            } => procstate::write(*pid, *created, image, v),
            StateKey::DisplayMode { device } => displaystate::write(device, v),
            StateKey::Vibrance { display } => vibrancestate::write(display, v),
            StateKey::NvScaling { device } => nvscalingstate::write(device, v),
            StateKey::NvDrs { profile, setting } => nvdrsstate::write(profile, *setting, v),
            StateKey::Shell { id } => shellstate::write(id, v),
        }
    }

    fn remove(&mut self, k: &StateKey) -> Result<(), SysError> {
        guard_write(k, None)?;
        match k {
            StateKey::Registry { hive, path, name } => {
                check_registry_target(path, name)?;
                registry_remove(*hive, path, name)
            }
            StateKey::ActivePowerScheme => Err(SysError::Unsupported(
                "the active power scheme cannot be removed".to_string(),
            )),
            StateKey::PowerSetting { .. } => Err(SysError::Unsupported(
                "a power setting cannot be removed".to_string(),
            )),
            StateKey::IniKey { file, section, key } => ini_remove_key(file, section, key),
            StateKey::ServiceRunning { .. } => Err(SysError::Unsupported(
                "a service cannot be removed".to_string(),
            )),
            StateKey::ProcSettings { .. } => procstate::remove(),
            StateKey::DisplayMode { device } => displaystate::remove(device),
            StateKey::Vibrance { display } => vibrancestate::remove(display),
            StateKey::NvScaling { device } => nvscalingstate::remove(device),
            StateKey::NvDrs { profile, setting } => nvdrsstate::remove(profile, *setting),
            StateKey::Shell { id } => shellstate::remove(id),
        }
    }
}

/// The write allow-list (see [`p0und_core::writeguard`]), applied to every
/// write and remove, recovery writes included. The `.wslconfig` path comes
/// from the known-folder API, not from the environment.
fn guard_write(k: &StateKey, v: Option<&str>) -> Result<(), SysError> {
    // The deny lists come first so their (more specific) errors win.
    match k {
        StateKey::Registry { path, name, .. } => check_registry_target(path, name)?,
        StateKey::ServiceRunning { name } => refuse_protected_service(name)?,
        _ => {}
    }
    let wsl = if matches!(k, StateKey::IniKey { .. }) {
        crate::paths::wslconfig_file().ok()
    } else {
        None
    };
    match v {
        Some(v) => writeguard::check_write_value(k, v, wsl.as_deref()),
        None => writeguard::check_write(k, wsl.as_deref()),
    }
}

fn io_err(what: &str, e: impl std::fmt::Display) -> SysError {
    SysError::Io(format!("{what}: {e}"))
}

// ---------------------------------------------------------------- registry

/// Refuses deny-listed locations. Runs before any registry call, for reads,
/// writes and removes alike. The value name is checked too (joined onto the
/// path) so that e.g. `...\Control\Lsa` + `LsaCfgFlags` is caught.
fn check_registry_target(path: &str, name: &str) -> Result<(), SysError> {
    if is_forbidden_registry_path(path) || is_forbidden_registry_path(&format!("{path}\\{name}")) {
        return Err(SysError::Unsupported("forbidden registry path".to_string()));
    }
    Ok(())
}

fn win32_err(what: &str, code: WIN32_ERROR) -> SysError {
    io_err(what, WinError::from(HRESULT::from_win32(code.0)))
}

/// NUL-terminated UTF-16 for the Win32 API; text with an interior NUL is
/// refused rather than silently truncated.
fn wide(s: &str) -> Result<Vec<u16>, SysError> {
    if s.contains('\0') {
        return Err(SysError::Other("text contains a NUL character".to_string()));
    }
    Ok(s.encode_utf16().chain(Some(0)).collect())
}

fn root(hive: Hive) -> HKEY {
    match hive {
        Hive::Hkcu => HKEY_CURRENT_USER,
        Hive::Hklm => HKEY_LOCAL_MACHINE,
    }
}

/// Open registry key, closed on drop.
struct OpenKey(HKEY);

impl Drop for OpenKey {
    fn drop(&mut self) {
        // Nothing useful to do if closing fails.
        let _ = unsafe { RegCloseKey(self.0) };
    }
}

fn not_found(code: WIN32_ERROR) -> bool {
    code == ERROR_FILE_NOT_FOUND || code == ERROR_PATH_NOT_FOUND
}

/// Open an existing key; `Ok(None)` if it does not exist.
fn open_key(
    hive: Hive,
    path: &str,
    access: windows::Win32::System::Registry::REG_SAM_FLAGS,
) -> Result<Option<OpenKey>, SysError> {
    let wpath = wide(path)?;
    let mut h = HKEY::default();
    let rc = unsafe { RegOpenKeyExW(root(hive), PCWSTR(wpath.as_ptr()), None, access, &mut h) };
    if rc == ERROR_SUCCESS {
        Ok(Some(OpenKey(h)))
    } else if not_found(rc) {
        Ok(None)
    } else {
        Err(win32_err("open registry key", rc))
    }
}

fn registry_read(hive: Hive, path: &str, name: &str) -> Result<Option<String>, SysError> {
    let Some(key) = open_key(hive, path, KEY_READ)? else {
        return Ok(None);
    };
    let wname = wide(name)?;
    let mut buf = vec![0u8; 256];
    let mut ty = REG_VALUE_TYPE(0);

    // The value can grow between calls, so retry a few times on ERROR_MORE_DATA.
    for _ in 0..8 {
        let mut size = buf.len() as u32;
        let rc = unsafe {
            RegQueryValueExW(
                key.0,
                PCWSTR(wname.as_ptr()),
                None,
                Some(&mut ty),
                Some(buf.as_mut_ptr()),
                Some(&mut size),
            )
        };
        if rc == ERROR_SUCCESS {
            buf.truncate(size as usize);
            return decode_registry_data(ty, &buf).map(Some);
        }
        if rc == ERROR_MORE_DATA {
            buf.resize((size as usize).max(buf.len() * 2), 0);
        } else if not_found(rc) {
            return Ok(None);
        } else {
            return Err(win32_err("read registry value", rc));
        }
    }
    Err(SysError::Io(
        "registry value kept changing size".to_string(),
    ))
}

fn decode_registry_data(ty: REG_VALUE_TYPE, data: &[u8]) -> Result<String, SysError> {
    let value = if ty == REG_DWORD {
        let b: [u8; 4] = data
            .try_into()
            .map_err(|_| SysError::Io("malformed REG_DWORD data".to_string()))?;
        RegValue::Dword(u32::from_le_bytes(b))
    } else if ty == REG_QWORD {
        let b: [u8; 8] = data
            .try_into()
            .map_err(|_| SysError::Io("malformed REG_QWORD data".to_string()))?;
        RegValue::Qword(u64::from_le_bytes(b))
    } else if ty == REG_SZ || ty == REG_EXPAND_SZ {
        let units: Vec<u16> = data
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .take_while(|&u| u != 0)
            .collect();
        let s = String::from_utf16(&units)
            .map_err(|_| SysError::Io("registry string is not valid UTF-16".to_string()))?;
        if ty == REG_SZ {
            RegValue::Sz(s)
        } else {
            RegValue::ExpandSz(s)
        }
    } else {
        return Err(SysError::Unsupported(format!(
            "unsupported registry value type {}",
            ty.0
        )));
    };
    Ok(value.encode())
}

fn registry_write(hive: Hive, path: &str, name: &str, text: &str) -> Result<(), SysError> {
    if path.trim_matches('\\').is_empty() {
        return Err(SysError::Other("empty registry path".to_string()));
    }
    let value = RegValue::decode(text)
        .ok_or_else(|| SysError::Other(format!("not a typed registry value: {text:?}")))?;
    let (ty, data): (REG_VALUE_TYPE, Vec<u8>) = match &value {
        RegValue::Dword(v) => (REG_DWORD, v.to_le_bytes().to_vec()),
        RegValue::Qword(v) => (REG_QWORD, v.to_le_bytes().to_vec()),
        RegValue::Sz(s) | RegValue::ExpandSz(s) => {
            let bytes = wide(s)?.iter().flat_map(|u| u.to_le_bytes()).collect();
            let ty = if matches!(value, RegValue::Sz(_)) {
                REG_SZ
            } else {
                REG_EXPAND_SZ
            };
            (ty, bytes)
        }
    };
    let wpath = wide(path)?;
    let wname = wide(name)?;
    let mut h = HKEY::default();
    let rc = unsafe {
        RegCreateKeyExW(
            root(hive),
            PCWSTR(wpath.as_ptr()),
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut h,
            None,
        )
    };
    if rc != ERROR_SUCCESS {
        return Err(win32_err("create registry key", rc));
    }
    let key = OpenKey(h);
    let rc = unsafe { RegSetValueExW(key.0, PCWSTR(wname.as_ptr()), None, ty, Some(&data)) };
    if rc != ERROR_SUCCESS {
        return Err(win32_err("write registry value", rc));
    }
    Ok(())
}

fn registry_remove(hive: Hive, path: &str, name: &str) -> Result<(), SysError> {
    let Some(key) = open_key(hive, path, KEY_SET_VALUE)? else {
        return Ok(());
    };
    let wname = wide(name)?;
    let rc = unsafe { RegDeleteValueW(key.0, PCWSTR(wname.as_ptr())) };
    if rc == ERROR_SUCCESS || not_found(rc) {
        Ok(())
    } else {
        Err(win32_err("delete registry value", rc))
    }
}

// ---------------------------------------------------------------- powercfg

/// `xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx` with ASCII hex digits.
pub(crate) fn is_guid(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

const SCHEME_CURRENT: &str = "SCHEME_CURRENT";

/// A GUID or the alias `SCHEME_CURRENT`.
pub(crate) fn is_power_id(s: &str) -> bool {
    is_guid(s) || s.eq_ignore_ascii_case(SCHEME_CURRENT)
}

fn require_power_id(s: &str) -> Result<(), SysError> {
    if is_power_id(s) {
        Ok(())
    } else {
        Err(SysError::Other(format!("not a power GUID or alias: {s:?}")))
    }
}

/// The first GUID in `powercfg /getactivescheme` output, lower-cased. The
/// label text is localised, so only the GUID token is looked for.
pub(crate) fn parse_active_scheme(out: &str) -> Option<String> {
    out.split(|c: char| c.is_whitespace() || c == '(' || c == ')')
        .find(|t| is_guid(t))
        .map(str::to_ascii_lowercase)
}

/// Decimal text of the AC or DC power setting index in `powercfg /query
/// <scheme> <subgroup> <setting>` output.
///
/// The labels are localised, so they are not used. For one setting the output
/// ends with the AC then the DC index, each as the last token of its line in
/// the form `0x00000064`; the last two such values are taken. Anything that
/// does not fit (fewer than two values, or a `0x` value that is not a u32) is
/// an error rather than "absent", so a format change can never be mistaken for
/// a setting that does not exist.
pub(crate) fn parse_power_index(out: &str, ac: bool) -> Result<String, SysError> {
    let bad = || SysError::Other("could not parse powercfg output".to_string());
    let mut values = Vec::new();
    for line in out.lines() {
        let Some(token) = line.split_whitespace().last() else {
            continue;
        };
        if let Some(hex) = token.strip_prefix("0x") {
            values.push(u32::from_str_radix(hex, 16).map_err(|_| bad())?);
        }
    }
    match values.as_slice() {
        [.., a, d] => Ok((if ac { a } else { d }).to_string()),
        _ => Err(bad()),
    }
}

pub(crate) fn query_args(
    scheme: &str,
    subgroup: &str,
    setting: &str,
) -> Result<Vec<String>, SysError> {
    for id in [scheme, subgroup, setting] {
        require_power_id(id)?;
    }
    Ok(vec![
        "/query".into(),
        scheme.into(),
        subgroup.into(),
        setting.into(),
    ])
}

pub(crate) fn set_value_args(
    scheme: &str,
    subgroup: &str,
    setting: &str,
    ac: bool,
    value: &str,
) -> Result<Vec<String>, SysError> {
    for id in [scheme, subgroup, setting] {
        require_power_id(id)?;
    }
    let digits_only = !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit());
    if !digits_only || value.parse::<u32>().is_err() {
        return Err(SysError::Other(format!(
            "power setting value must be a decimal number: {value:?}"
        )));
    }
    let verb = if ac {
        "/setacvalueindex"
    } else {
        "/setdcvalueindex"
    };
    Ok(vec![
        verb.into(),
        scheme.into(),
        subgroup.into(),
        setting.into(),
        value.into(),
    ])
}

/// `/setactive` takes a real GUID only (the alias would be meaningless there).
pub(crate) fn set_active_args(scheme: &str) -> Result<Vec<String>, SysError> {
    if !is_guid(scheme) {
        return Err(SysError::Other(format!(
            "not a power scheme GUID: {scheme:?}"
        )));
    }
    Ok(vec!["/setactive".into(), scheme.into()])
}

/// True if `scheme` (GUID or `SCHEME_CURRENT`) is the scheme `active`.
pub(crate) fn is_active_scheme(scheme: &str, active: &str) -> bool {
    scheme.eq_ignore_ascii_case(SCHEME_CURRENT) || scheme.eq_ignore_ascii_case(active)
}

fn powercfg_path() -> PathBuf {
    crate::paths::system_exe("powercfg.exe").unwrap_or_else(|_| PathBuf::from("powercfg.exe"))
}

/// Run `powercfg` with exactly these arguments (never through a shell), no
/// console window, and return its stdout. A non-zero exit is `SysError::Io`.
fn run_powercfg(args: &[String]) -> Result<String, SysError> {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let output = Command::new(powercfg_path())
        .args(args)
        .stdin(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| io_err("run powercfg", e))?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(SysError::Io(format!(
            "powercfg {} failed ({}): {} {}",
            args.first().map(String::as_str).unwrap_or(""),
            output.status,
            stdout.trim(),
            stderr.trim()
        )));
    }
    Ok(stdout)
}

fn active_scheme() -> Result<String, SysError> {
    let out = run_powercfg(&["/getactivescheme".to_string()])?;
    parse_active_scheme(&out)
        .ok_or_else(|| SysError::Other("could not find the active power scheme GUID".to_string()))
}

fn power_setting_read(
    scheme: &str,
    subgroup: &str,
    setting: &str,
    ac: bool,
) -> Result<Option<String>, SysError> {
    let args = query_args(scheme, subgroup, setting)?;
    let out = run_powercfg(&args)?;
    parse_power_index(&out, ac).map(Some)
}

/// Sets the AC or DC value index. If `scheme` is the currently active scheme
/// the scheme is re-activated afterwards (`/setactive`, same GUID), because
/// Windows only applies an edited value to the running system that way. For
/// any other scheme the value is stored and nothing is activated.
fn power_setting_write(
    scheme: &str,
    subgroup: &str,
    setting: &str,
    ac: bool,
    value: &str,
) -> Result<(), SysError> {
    let args = set_value_args(scheme, subgroup, setting, ac, value)?;
    let active = active_scheme()?;
    run_powercfg(&args)?;
    if is_active_scheme(scheme, &active) {
        run_powercfg(&set_active_args(&active)?)?;
    }
    Ok(())
}

// --------------------------------------------------------------------- INI

fn read_ini_text(file: &Path) -> Result<Option<String>, SysError> {
    match std::fs::read(file) {
        Ok(bytes) => String::from_utf8(bytes)
            .map(Some)
            .map_err(|_| SysError::Io(format!("{} is not valid UTF-8", file.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io_err(&format!("read {}", file.display()), e)),
    }
}

fn ini_read(file: &Path, section: &str, key: &str) -> Result<Option<String>, SysError> {
    Ok(read_ini_text(file)?.and_then(|t| ini_get(&t, section, key)))
}

/// `<file>.p0und.bak`
fn backup_path(file: &Path) -> PathBuf {
    let mut s = file.as_os_str().to_owned();
    s.push(".p0und.bak");
    PathBuf::from(s)
}

/// Copy `file` to its backup path unless a backup already exists (an existing
/// backup is never overwritten). The copy goes to a temp name first and is
/// renamed into place, so a failed copy never leaves a truncated backup that
/// would block a later retry.
fn ensure_backup(file: &Path) -> Result<(), SysError> {
    let bak = backup_path(file);
    if bak.exists() {
        return Ok(());
    }
    use p0und_core::safefile;
    use std::io::Write;
    safefile::refuse_links(file).map_err(|e| io_err(&format!("back up {}", file.display()), e))?;
    safefile::refuse_links(&bak).map_err(|e| io_err(&format!("create {}", bak.display()), e))?;
    let bytes = std::fs::read(file).map_err(|e| io_err(&format!("read {}", file.display()), e))?;
    let (mut f, tmp) = safefile::create_temp_new(&bak)
        .map_err(|e| io_err(&format!("create {}", bak.display()), e))?;
    let done = (|| {
        f.write_all(&bytes)?;
        f.sync_all()?;
        drop(f);
        // A hard link fails if the name appeared meanwhile: never replaced.
        match std::fs::hard_link(&tmp, &bak) {
            Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => Err(e),
            _ => Ok(()),
        }
    })();
    let _ = std::fs::remove_file(&tmp);
    done.map_err(|e| io_err(&format!("create {}", bak.display()), e))
}

/// Refuse section, key or value text that would change the file's structure
/// (line breaks, `=` in a key, `]` in a section, ...). Runs before the file is
/// read or touched.
fn check_ini_parts(section: &str, key: &str, value: &str) -> Result<(), SysError> {
    validate_ini_parts(section, key, value)
        .map_err(|why| SysError::Unsupported(format!("invalid ini text: {why}")))
}

fn ini_write(file: &Path, section: &str, key: &str, value: &str) -> Result<(), SysError> {
    check_ini_parts(section, key, value)?;
    let old = read_ini_text(file)?;
    let new = ini_set(old.as_deref().unwrap_or(""), section, key, value);
    commit_ini(file, old.as_deref(), &new)
}

fn ini_remove_key(file: &Path, section: &str, key: &str) -> Result<(), SysError> {
    check_ini_parts(section, key, "")?;
    let Some(old) = read_ini_text(file)? else {
        return Ok(());
    };
    let new = ini_remove(&old, section, key);
    commit_ini(file, Some(&old), &new)
}

/// Write `new` over `file` (backing it up first if it exists), skipping the
/// write entirely when nothing would change.
fn commit_ini(file: &Path, old: Option<&str>, new: &str) -> Result<(), SysError> {
    if old == Some(new) {
        return Ok(());
    }
    if old.is_some() {
        ensure_backup(file)?;
    } else if let Some(parent) = file.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .map_err(|e| io_err(&format!("create {}", parent.display()), e))?;
    }
    atomic_write_text(file, new)
}

/// Write `text` to a new unique temp file in the same folder (created with
/// `create_new`, never a predictable name), flush it, then rename it over
/// `file`. A link or reparse point as the file or its folder is refused. The
/// temp file is removed if anything fails.
fn atomic_write_text(file: &Path, text: &str) -> Result<(), SysError> {
    p0und_core::safefile::write_atomic(file, text.as_bytes())
        .map_err(|e| io_err(&format!("write {}", file.display()), e))
}

// ---------------------------------------------------------------- services

pub(crate) fn service_state_text(state: u32) -> String {
    match state {
        1 => "stopped".to_string(),
        2 => "start_pending".to_string(),
        3 => "stop_pending".to_string(),
        4 => "running".to_string(),
        5 => "continue_pending".to_string(),
        6 => "pause_pending".to_string(),
        7 => "paused".to_string(),
        n => format!("state_{n}"),
    }
}

fn refuse_protected_service(name: &str) -> Result<(), SysError> {
    if is_forbidden_service(name) {
        Err(SysError::Unsupported("protected service".to_string()))
    } else {
        Ok(())
    }
}

/// Open service-control-manager or service handle, closed on drop.
struct ScHandle(SC_HANDLE);

impl Drop for ScHandle {
    fn drop(&mut self) {
        let _ = unsafe { CloseServiceHandle(self.0) };
    }
}

fn has_code(e: &WinError, code: WIN32_ERROR) -> bool {
    e.code() == HRESULT::from_win32(code.0)
}

/// Open `name` with `access`; `Ok(None)` if no such service exists.
fn open_service(name: &str, access: u32) -> Result<Option<(ScHandle, ScHandle)>, SysError> {
    let wname = wide(name)?;
    let scm = unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) }
        .map_err(|e| io_err("open service manager", e))?;
    let scm = ScHandle(scm);
    match unsafe { OpenServiceW(scm.0, PCWSTR(wname.as_ptr()), access) } {
        Ok(svc) => Ok(Some((scm, ScHandle(svc)))),
        Err(e) if has_code(&e, ERROR_SERVICE_DOES_NOT_EXIST) => Ok(None),
        Err(e) => Err(io_err("open service", e)),
    }
}

fn query_state(svc: &ScHandle) -> Result<u32, SysError> {
    let mut st = SERVICE_STATUS::default();
    unsafe { QueryServiceStatus(svc.0, &mut st) }.map_err(|e| io_err("query service", e))?;
    Ok(st.dwCurrentState.0)
}

fn service_read(name: &str) -> Result<Option<String>, SysError> {
    refuse_protected_service(name)?;
    let Some((_scm, svc)) = open_service(name, SERVICE_QUERY_STATUS)? else {
        return Ok(None);
    };
    Ok(Some(service_state_text(query_state(&svc)?)))
}

const SERVICE_WAIT: Duration = Duration::from_secs(10);

/// What a write to a service key means.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ServicePlan {
    /// `"stop"`: the tweak's command to stop the service now.
    Stop,
    /// A restored original that was running (or heading there): start it.
    Start,
    /// A restored original that was `stopped` (or stopping): the tweak changed
    /// nothing, so the revert changes nothing. In particular a service that
    /// Windows started again during the session is NOT stopped again.
    Leave,
    /// The state cannot be restored (paused, unknown number): leave it, say
    /// so, and let the journal entry complete instead of failing for ever.
    Skip(String),
}

/// Map a written text to a plan. The command `stop` (used by the pause
/// tweaks) stops the service; the texts `service_read` produces are restores:
/// `running`, `start_pending` and `continue_pending` start the service;
/// `stopped` and `stop_pending` leave it as it is; `paused`, `pause_pending`
/// and `state_<n>` are skipped. Anything else is not text the backend
/// produces and is an error.
fn service_plan(state: &str) -> Result<ServicePlan, SysError> {
    match state {
        "stop" => Ok(ServicePlan::Stop),
        "running" | "start_pending" | "continue_pending" => Ok(ServicePlan::Start),
        "stopped" | "stop_pending" => Ok(ServicePlan::Leave),
        "paused" | "pause_pending" => Ok(ServicePlan::Skip(format!(
            "service state {state:?} cannot be restored; left as it is"
        ))),
        s if s
            .strip_prefix("state_")
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())) =>
        {
            Ok(ServicePlan::Skip(format!(
                "service state {state:?} cannot be restored; left as it is"
            )))
        }
        other => Err(SysError::Other(format!(
            "not a service state or command the backend knows: {other:?}"
        ))),
    }
}

/// Restores of a service state that were skipped (see [`ServicePlan::Skip`]).
static SKIPPED_SERVICE_RESTORES: AtomicU64 = AtomicU64::new(0);

/// How many service restores in this process were skipped because the
/// journalled original (paused, an unknown state number) cannot be written.
/// Each skip is also printed to stderr.
pub fn skipped_service_restores() -> u64 {
    SKIPPED_SERVICE_RESTORES.load(Ordering::Relaxed)
}

/// `SERVICE_STATUS.dwCurrentState` values.
const SS_STOPPED: u32 = 1;
const SS_START_PENDING: u32 = 2;
const SS_STOP_PENDING: u32 = 3;
const SS_RUNNING: u32 = 4;
const SS_CONTINUE_PENDING: u32 = 5;

/// True if a service in state `current` has to be told to change to reach
/// `target` (running or stopped). A service already in the target state, or
/// on its way there (start or continue pending for running, stop pending for
/// stopped), needs no control right at all.
fn needs_change(current: u32, target: u32) -> bool {
    match target {
        SS_RUNNING => !matches!(current, SS_RUNNING | SS_START_PENDING | SS_CONTINUE_PENDING),
        _ => !matches!(current, SS_STOPPED | SS_STOP_PENDING),
    }
}

/// The two things the service writer needs from the service manager, behind a
/// trait so the decision logic is tested without one.
trait ServiceOps {
    /// The service's current state; `None` if there is no such service.
    /// Needs only the right to query.
    fn query(&mut self, name: &str) -> Result<Option<u32>, SysError>;
    /// Start (`target == 4`) or stop the service. Needs the control right,
    /// which can be denied.
    fn control(&mut self, name: &str, target: u32) -> Result<(), SysError>;
}

/// Bring `name` to `target` (4 running, 1 stopped) and wait up to `wait` for
/// it. The state is read with the query right FIRST: a service already in
/// (or heading to) the target state succeeds without ever asking for a
/// control right, so a denied open (not elevated, or the service refuses
/// control) cannot leave a revert pending when nothing needs to change.
fn service_apply<O: ServiceOps>(
    ops: &mut O,
    name: &str,
    target: u32,
    wait: Duration,
) -> Result<(), SysError> {
    let Some(current) = ops.query(name)? else {
        return Err(SysError::NotFound(format!("service {name}")));
    };
    if needs_change(current, target) {
        ops.control(name, target)?;
    }
    let deadline = Instant::now() + wait;
    loop {
        match ops.query(name)? {
            Some(s) if s == target => return Ok(()),
            Some(_) => {}
            None => return Err(SysError::NotFound(format!("service {name}"))),
        }
        if Instant::now() >= deadline {
            return Err(SysError::Io(format!(
                "service {name} did not reach state {target} within {} ms",
                wait.as_millis()
            )));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The real service manager.
struct ScmOps;

impl ServiceOps for ScmOps {
    fn query(&mut self, name: &str) -> Result<Option<u32>, SysError> {
        let Some((_scm, svc)) = open_service(name, SERVICE_QUERY_STATUS)? else {
            return Ok(None);
        };
        query_state(&svc).map(Some)
    }

    fn control(&mut self, name: &str, target: u32) -> Result<(), SysError> {
        let access = if target == SS_RUNNING {
            SERVICE_QUERY_STATUS | SERVICE_START
        } else {
            SERVICE_QUERY_STATUS | SERVICE_STOP
        };
        let Some((_scm, svc)) = open_service(name, access)? else {
            return Err(SysError::NotFound(format!("service {name}")));
        };
        if target == SS_RUNNING {
            match unsafe { StartServiceW(svc.0, None) } {
                Ok(()) => Ok(()),
                Err(e) if has_code(&e, ERROR_SERVICE_ALREADY_RUNNING) => Ok(()),
                Err(e) => Err(io_err("start service", e)),
            }
        } else {
            let mut st = SERVICE_STATUS::default();
            match unsafe { ControlService(svc.0, SERVICE_CONTROL_STOP, &mut st) } {
                Ok(()) => Ok(()),
                Err(e) if has_code(&e, ERROR_SERVICE_NOT_ACTIVE) => Ok(()),
                Err(e) => Err(io_err("stop service", e)),
            }
        }
    }
}

/// Write a service key.
///
/// - `"stop"` stops the service (the pause tweaks apply this);
/// - the restore texts are what `service_read` returned before: `"running"`
///   (and start/continue pending) starts it; `"stopped"` (and stop pending)
///   means the tweak changed nothing, so the revert LEAVES the service alone;
///   paused and unknown states are skipped, reported and counted.
///
/// A stop or start waits up to ten seconds for the state. The current state is
/// read with the query right first and control rights are requested only when
/// a change is needed (see [`service_apply`]). A leave or a skip touches
/// nothing (no SCM call at all).
fn service_write(name: &str, state: &str) -> Result<(), SysError> {
    refuse_protected_service(name)?;
    match service_plan(state)? {
        ServicePlan::Start => service_apply(&mut ScmOps, name, SS_RUNNING, SERVICE_WAIT),
        ServicePlan::Stop => service_apply(&mut ScmOps, name, SS_STOPPED, SERVICE_WAIT),
        ServicePlan::Leave => Ok(()),
        ServicePlan::Skip(why) => {
            SKIPPED_SERVICE_RESTORES.fetch_add(1, Ordering::Relaxed);
            eprintln!("sysstate: service {name}: {why}");
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BALANCED: &str = "381b4222-f694-41f0-9685-ff5bb260df2e";

    #[test]
    fn guid_validation() {
        assert!(is_guid(BALANCED));
        assert!(is_guid("381B4222-F694-41F0-9685-FF5BB260DF2E"));
        for bad in [
            "",
            "381b4222-f694-41f0-9685-ff5bb260df2",
            "381b4222-f694-41f0-9685-ff5bb260df2e0",
            "381b4222f694-41f0-9685-ff5bb260df2e-",
            "381b4222-f694-41f0-9685-ff5bb260df2g",
            "{381b4222-f694-41f0-9685-ff5bb260df2e}",
            "381b4222-f694-41f0-9685-ff5bb260df2e & calc",
            " 381b4222-f694-41f0-9685-ff5bb260df2e",
            "SCHEME_CURRENT",
            "\u{ff11}81b4222-f694-41f0-9685-ff5bb260df2e",
        ] {
            assert!(!is_guid(bad), "{bad:?}");
        }
    }

    #[test]
    fn power_id_accepts_guid_or_scheme_current_alias() {
        assert!(is_power_id(BALANCED));
        assert!(is_power_id("SCHEME_CURRENT"));
        assert!(is_power_id("scheme_current"));
        for bad in [
            "",
            "SCHEME_MIN",
            "-h",
            "/setactive",
            "SCHEME_CURRENT x",
            BALANCED.trim_end_matches('e'),
        ] {
            assert!(!is_power_id(bad), "{bad:?}");
        }
    }

    #[test]
    fn parses_active_scheme_from_fixture() {
        let out = "Power Scheme GUID: 381b4222-f694-41f0-9685-ff5bb260df2e  (Balanced)\r\n";
        assert_eq!(parse_active_scheme(out), Some(BALANCED.to_string()));
        let out2 = "Power Scheme GUID: 8C5E7FDA-E8BF-4A96-9A85-A6E23A8C635C  (High performance)\n";
        assert_eq!(
            parse_active_scheme(out2),
            Some("8c5e7fda-e8bf-4a96-9a85-a6e23a8c635c".to_string())
        );
        // Label text can be localised; the GUID is what matters.
        let out3 = "Gruppenrichtlinie GUID des Energieschemas: 381b4222-f694-41f0-9685-ff5bb260df2e  (Ausbalanciert)";
        assert_eq!(parse_active_scheme(out3), Some(BALANCED.to_string()));
        assert_eq!(parse_active_scheme(""), None);
        assert_eq!(
            parse_active_scheme("The power scheme was not found.\r\n"),
            None
        );
    }

    const QUERY_RANGE: &str = "\
Power Scheme GUID: 381b4222-f694-41f0-9685-ff5bb260df2e  (Balanced)\r
  Subgroup GUID: 54533251-82be-4824-96c1-47b60b740d00  (Processor power management)\r
    Power Setting GUID: 893dee8e-2bef-41e0-89c6-b55d0929964c  (Minimum processor state)\r
      Minimum Possible Setting: 0x00000000\r
      Maximum Possible Setting: 0x00000064\r
      Possible Settings increment: 0x00000001\r
      Possible Settings units: %\r
    Current AC Power Setting Index: 0x00000064\r
    Current DC Power Setting Index: 0x0000000a\r
";

    const QUERY_ENUM: &str = "\
Power Scheme GUID: 381b4222-f694-41f0-9685-ff5bb260df2e  (Balanced)
  Subgroup GUID: 54533251-82be-4824-96c1-47b60b740d00  (Processor power management)
    Power Setting GUID: be337238-0d82-4146-a960-4f3749d470c7  (Processor performance boost mode)
      Possible Setting Index: 000
      Possible Setting Friendly Name: Disabled
      Possible Setting Index: 002
      Possible Setting Friendly Name: Aggressive

    Current AC Power Setting Index: 0x00000002
    Current DC Power Setting Index: 0x00000000
";

    // Same query output with German labels: only the 0x values are language
    // independent, and the last two are the AC then DC index.
    const QUERY_GERMAN: &str = "\
Gruppenrichtlinienobjekt-GUID des Energieschemas: 381b4222-f694-41f0-9685-ff5bb260df2e  (Ausbalanciert)\r
  GUID der Untergruppe: 54533251-82be-4824-96c1-47b60b740d00  (Prozessorenergieverwaltung)\r
    GUID der Energieeinstellung: 893dee8e-2bef-41e0-89c6-b55d0929964c  (Minimaler Prozessorzustand)\r
      Minimal moegliche Einstellung: 0x00000000\r
      Maximal moegliche Einstellung: 0x00000064\r
      Inkrement moeglicher Einstellungen: 0x00000001\r
      Einheiten moeglicher Einstellungen: %\r
    Aktuelle Wechselstromeinstellung: 0x00000001\r
    Aktuelle Gleichstromeinstellung: 0x00000000\r
";

    #[test]
    fn parses_ac_and_dc_index_to_decimal() {
        let get = |out, ac| parse_power_index(out, ac).unwrap();
        assert_eq!(get(QUERY_RANGE, true), "100");
        assert_eq!(get(QUERY_RANGE, false), "10");
        assert_eq!(get(QUERY_ENUM, true), "2");
        assert_eq!(get(QUERY_ENUM, false), "0");
    }

    #[test]
    fn parses_ac_and_dc_index_from_localised_output() {
        assert_eq!(parse_power_index(QUERY_GERMAN, true).unwrap(), "1");
        assert_eq!(parse_power_index(QUERY_GERMAN, false).unwrap(), "0");
    }

    #[test]
    fn unparseable_power_output_is_an_error_not_absent() {
        for bad in [
            "",
            "Power Scheme GUID: 381b4222-f694-41f0-9685-ff5bb260df2e  (Balanced)\r\n",
            "Current AC Power Setting Index: zz\n",
            "Current AC Power Setting Index: 0x\n",
            "Current AC Power Setting Index: 0x1ffffffff\nCurrent DC Power Setting Index: 0x00000001\n",
            "Current DC Power Setting Index: 0x00000001\n",
            "Invalid Parameters -- try \"/?\" for help\n",
        ] {
            assert_eq!(
                parse_power_index(bad, true),
                Err(SysError::Other("could not parse powercfg output".to_string())),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn query_args_are_exact_and_validated() {
        let sub = "54533251-82be-4824-96c1-47b60b740d00";
        let set = "be337238-0d82-4146-a960-4f3749d470c7";
        assert_eq!(
            query_args("SCHEME_CURRENT", sub, set).unwrap(),
            vec!["/query", "SCHEME_CURRENT", sub, set]
        );
        assert_eq!(query_args(BALANCED, sub, set).unwrap()[1], BALANCED);
        assert!(query_args("x & calc", sub, set).is_err());
        assert!(query_args(BALANCED, "-h", set).is_err());
        assert!(query_args(BALANCED, sub, "").is_err());
    }

    #[test]
    fn set_value_args_pick_ac_or_dc_and_validate_value() {
        let sub = "54533251-82be-4824-96c1-47b60b740d00";
        let set = "be337238-0d82-4146-a960-4f3749d470c7";
        assert_eq!(
            set_value_args(BALANCED, sub, set, true, "2").unwrap(),
            vec!["/setacvalueindex", BALANCED, sub, set, "2"]
        );
        assert_eq!(
            set_value_args(BALANCED, sub, set, false, "100").unwrap(),
            vec!["/setdcvalueindex", BALANCED, sub, set, "100"]
        );
        for bad in ["", "-1", "0x10", "1 2", "abc", "4294967296", "1; calc"] {
            assert!(
                set_value_args(BALANCED, sub, set, true, bad).is_err(),
                "{bad:?}"
            );
        }
        assert!(set_value_args("nope", sub, set, true, "1").is_err());
    }

    #[test]
    fn set_active_args_require_a_real_guid() {
        assert_eq!(
            set_active_args(BALANCED).unwrap(),
            vec!["/setactive", BALANCED]
        );
        assert!(set_active_args("SCHEME_CURRENT").is_err());
        assert!(set_active_args("").is_err());
        assert!(set_active_args("381b4222-f694-41f0-9685-ff5bb260df2e /x").is_err());
    }

    #[test]
    fn active_scheme_comparison() {
        assert!(is_active_scheme("SCHEME_CURRENT", BALANCED));
        assert!(is_active_scheme(BALANCED, BALANCED));
        assert!(is_active_scheme(&BALANCED.to_uppercase(), BALANCED));
        assert!(!is_active_scheme(
            "8c5e7fda-e8bf-4a96-9a85-a6e23a8c635c",
            BALANCED
        ));
    }

    #[test]
    fn winsystem_refuses_forbidden_registry_paths_before_any_registry_call() {
        let mut sys = WinSystem::new();
        let unsupported = SysError::Unsupported("forbidden registry path".to_string());
        for (hive, path, name) in [
            (
                Hive::Hklm,
                r"SYSTEM\CurrentControlSet\Control\DeviceGuard",
                "EnableVirtualizationBasedSecurity",
            ),
            (
                Hive::Hklm,
                r"SOFTWARE\Policies\Microsoft\Windows Defender",
                "DisableAntiSpyware",
            ),
            (
                Hive::Hklm,
                r"SYSTEM\CurrentControlSet\Services\WinDefend",
                "Start",
            ),
            (
                Hive::Hklm,
                r"SYSTEM\CurrentControlSet\Control\Lsa",
                "LsaCfgFlags",
            ),
            (
                Hive::Hkcu,
                r"Software\Microsoft\Windows Security Health\State",
                "x",
            ),
        ] {
            let k = StateKey::Registry {
                hive,
                path: path.to_string(),
                name: name.to_string(),
            };
            assert_eq!(sys.read(&k), Err(unsupported.clone()), "{path}");
            assert_eq!(sys.write(&k, "dword:0"), Err(unsupported.clone()), "{path}");
            assert_eq!(sys.remove(&k), Err(unsupported.clone()), "{path}");
        }
    }

    #[test]
    fn winsystem_refuses_forbidden_services_before_any_scm_call() {
        let mut sys = WinSystem::new();
        let unsupported = SysError::Unsupported("protected service".to_string());
        for name in [
            "WinDefend",
            "wdnissvc",
            "Sense",
            "BEDaisy",
            "BEService",
            "VGK",
            "EasyAntiCheat",
        ] {
            let k = StateKey::ServiceRunning {
                name: name.to_string(),
            };
            assert_eq!(sys.read(&k), Err(unsupported.clone()), "{name}");
            assert_eq!(sys.write(&k, "stopped"), Err(unsupported.clone()), "{name}");
        }
    }

    fn missing_temp_ini() -> PathBuf {
        std::env::temp_dir()
            .join(format!("p0und-unit-{}-no-such-dir", std::process::id()))
            .join("GameUserSettings.ini")
    }

    #[test]
    fn ini_injection_is_rejected_without_creating_the_file() {
        // A temp path that does not exist: invalid text is refused before the
        // file or its folder is touched. (Never the real .wslconfig.)
        let file = missing_temp_ini();
        let invalid = |r: Result<(), SysError>| match r {
            Err(SysError::Unsupported(m)) => assert!(m.starts_with("invalid ini text"), "{m}"),
            other => panic!("expected invalid ini text, got {other:?}"),
        };
        invalid(ini_write(
            &file,
            "s",
            "k",
            "1
[Other]
x=y",
        ));
        invalid(ini_write(
            &file, "s", "k", "1
x=y",
        ));
        invalid(ini_write(&file, "s", "k", "a b"));
        invalid(ini_write(&file, "s", "a=b", "1"));
        invalid(ini_write(&file, "s", "", "1"));
        invalid(ini_write(&file, "", "k", "1"));
        invalid(ini_write(&file, "a]b", "k", "1"));
        invalid(ini_write(
            &file, "a
[b", "k", "1",
        ));
        invalid(ini_remove_key(
            &file, "s", "k
x",
        ));
        invalid(ini_remove_key(&file, "a]b", "k"));
        assert!(!file.exists());
        assert!(!file.parent().unwrap().exists());
    }

    #[test]
    fn atomic_write_text_replaces_the_file_and_leaves_no_temp() {
        let dir = std::env::temp_dir().join(format!("p0und-atomic-ok-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("x.ini");
        std::fs::write(&f, "old").unwrap();
        atomic_write_text(&f, "new").unwrap();
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "new");
        let names: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().collect();
        assert_eq!(names.len(), 1, "{names:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_write_text_failure_removes_its_temp_file() {
        let dir = std::env::temp_dir().join(format!("p0und-atomic-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // A directory in the file's place makes the rename fail after the
        // temp file was fully written.
        let f = dir.join("x.ini");
        std::fs::create_dir(&f).unwrap();
        assert!(atomic_write_text(&f, "new").is_err());
        assert!(f.is_dir());
        let names: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().collect();
        assert_eq!(names.len(), 1, "temp file left behind: {names:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn winsystem_refuses_writes_outside_the_allowlists_before_any_call() {
        let mut sys = WinSystem::new();
        let file = missing_temp_ini();
        let ini = StateKey::IniKey {
            file: file.clone(),
            section: "s".to_string(),
            key: "k".to_string(),
        };
        assert!(matches!(
            sys.write(&ini, "1"),
            Err(SysError::Unsupported(_))
        ));
        assert!(matches!(sys.remove(&ini), Err(SysError::Unsupported(_))));
        assert!(!file.parent().unwrap().exists());
        for (hive, path) in [
            (Hive::Hklm, r"SOFTWARE\Microsoft\Windows\CurrentVersion\Run"),
            (Hive::Hkcu, r"Software\Microsoft\Windows\CurrentVersion\Run"),
        ] {
            let k = StateKey::Registry {
                hive,
                path: path.to_string(),
                name: "p0und-should-never-exist".to_string(),
            };
            assert!(matches!(
                sys.write(&k, "sz:x"),
                Err(SysError::Unsupported(_))
            ));
            assert!(matches!(sys.remove(&k), Err(SysError::Unsupported(_))));
        }
        let svc = StateKey::ServiceRunning {
            name: "x".to_string(),
        };
        assert!(matches!(
            sys.write(&svc, "stop"),
            Err(SysError::Unsupported(_))
        ));
        assert!(matches!(
            sys.write(&StateKey::ActivePowerScheme, "not a guid"),
            Err(SysError::Unsupported(_))
        ));
    }

    #[test]
    fn service_state_names() {
        assert_eq!(service_state_text(1), "stopped");
        assert_eq!(service_state_text(4), "running");
        assert_eq!(service_state_text(2), "start_pending");
        assert_eq!(service_state_text(3), "stop_pending");
        assert_eq!(service_state_text(5), "continue_pending");
        assert_eq!(service_state_text(6), "pause_pending");
        assert_eq!(service_state_text(7), "paused");
        assert_eq!(service_state_text(99), "state_99");
    }

    #[test]
    fn every_state_the_backend_can_read_has_a_plan_and_apply_is_a_separate_command() {
        // Apply writes the command "stop". A journalled original is written
        // back on revert: running (and the transitional states heading there)
        // start the service; "stopped" means we changed nothing, so the revert
        // LEAVES the service as it is; paused and unknown numbers are skipped
        // (reported, counted) instead of failing for ever.
        for (text, want) in [
            ("stop", ServicePlan::Stop),
            ("running", ServicePlan::Start),
            ("start_pending", ServicePlan::Start),
            ("continue_pending", ServicePlan::Start),
            ("stopped", ServicePlan::Leave),
            ("stop_pending", ServicePlan::Leave),
        ] {
            assert_eq!(service_plan(text).unwrap(), want, "{text}");
        }
        for text in ["paused", "pause_pending", "state_0", "state_99"] {
            assert!(
                matches!(service_plan(text), Ok(ServicePlan::Skip(ref why)) if why.contains(text)),
                "{text}"
            );
        }
        // Text the backend never produces is still an error.
        for text in [
            "", "true", "false", "Running", "state_", "state_x", "banana",
        ] {
            assert!(
                matches!(service_plan(text), Err(SysError::Other(_))),
                "{text:?}"
            );
        }
        // Every number `service_state_text` can produce has a plan.
        for n in 0..=20u32 {
            assert!(service_plan(&service_state_text(n)).is_ok(), "{n}");
        }
    }

    #[test]
    fn needs_change_knows_the_pending_states() {
        const STOPPED: u32 = 1;
        const START_PENDING: u32 = 2;
        const STOP_PENDING: u32 = 3;
        const RUNNING: u32 = 4;
        const CONTINUE_PENDING: u32 = 5;
        const PAUSE_PENDING: u32 = 6;
        const PAUSED: u32 = 7;
        // Target running: a service already running or on its way needs no
        // control right.
        for cur in [RUNNING, START_PENDING, CONTINUE_PENDING] {
            assert!(!needs_change(cur, RUNNING), "{cur}");
        }
        for cur in [STOPPED, STOP_PENDING, PAUSED, PAUSE_PENDING, 99] {
            assert!(needs_change(cur, RUNNING), "{cur}");
        }
        // Target stopped.
        for cur in [STOPPED, STOP_PENDING] {
            assert!(!needs_change(cur, STOPPED), "{cur}");
        }
        for cur in [
            RUNNING,
            START_PENDING,
            CONTINUE_PENDING,
            PAUSED,
            PAUSE_PENDING,
        ] {
            assert!(needs_change(cur, STOPPED), "{cur}");
        }
    }

    /// A scripted service manager: the states `query` returns in order (the
    /// last one repeats), and whether the control open is denied.
    struct FakeOps {
        states: Vec<Option<u32>>,
        denied: bool,
        queries: usize,
        controls: Vec<u32>,
    }

    impl FakeOps {
        fn new(states: &[Option<u32>], denied: bool) -> FakeOps {
            FakeOps {
                states: states.to_vec(),
                denied,
                queries: 0,
                controls: vec![],
            }
        }
    }

    impl ServiceOps for FakeOps {
        fn query(&mut self, _name: &str) -> Result<Option<u32>, SysError> {
            let i = self.queries.min(self.states.len() - 1);
            self.queries += 1;
            Ok(self.states[i])
        }
        fn control(&mut self, _name: &str, target: u32) -> Result<(), SysError> {
            self.controls.push(target);
            if self.denied {
                Err(SysError::Io("open service: access denied".into()))
            } else {
                Ok(())
            }
        }
    }

    const WAIT: Duration = Duration::from_millis(300);

    #[test]
    fn a_service_already_in_the_target_state_needs_no_control_rights() {
        // Denied control open (not elevated, or the service refuses), service
        // already running: the restore still succeeds and never asks.
        let mut ops = FakeOps::new(&[Some(4)], true);
        service_apply(&mut ops, "wuauserv", 4, WAIT).unwrap();
        assert!(ops.controls.is_empty());
        // Already stopped and the target is stopped: same.
        let mut ops = FakeOps::new(&[Some(1)], true);
        service_apply(&mut ops, "DoSvc", 1, WAIT).unwrap();
        assert!(ops.controls.is_empty());
        // Start-pending counts as heading to running: no control, and the
        // wait sees it arrive.
        let mut ops = FakeOps::new(&[Some(2), Some(2), Some(4)], true);
        service_apply(&mut ops, "WSearch", 4, WAIT).unwrap();
        assert!(ops.controls.is_empty());
    }

    #[test]
    fn a_change_asks_for_control_once_and_a_denied_open_is_an_error() {
        let mut ops = FakeOps::new(&[Some(4), Some(4), Some(3), Some(1)], false);
        service_apply(&mut ops, "wuauserv", 1, WAIT).unwrap();
        assert_eq!(ops.controls, vec![1]);
        // Needs a change and is denied: the error surfaces (the entry stays
        // pending to retry, which is right: the state is NOT the target).
        let mut ops = FakeOps::new(&[Some(1)], true);
        let e = service_apply(&mut ops, "wuauserv", 4, WAIT).unwrap_err();
        assert!(
            matches!(e, SysError::Io(ref m) if m.contains("denied")),
            "{e:?}"
        );
        assert_eq!(ops.controls, vec![4]);
    }

    #[test]
    fn a_missing_service_is_not_found_and_a_stuck_one_times_out() {
        let mut ops = FakeOps::new(&[None], false);
        assert!(matches!(
            service_apply(&mut ops, "nope", 4, WAIT),
            Err(SysError::NotFound(_))
        ));
        assert!(ops.controls.is_empty());
        let mut ops = FakeOps::new(&[Some(1)], false);
        let e = service_apply(&mut ops, "wuauserv", 4, Duration::from_millis(250)).unwrap_err();
        assert!(
            matches!(e, SysError::Io(ref m) if m.contains("did not reach")),
            "{e:?}"
        );
    }

    #[test]
    fn a_skipped_restore_is_a_successful_no_op_that_is_counted_and_forbidden_names_still_refuse() {
        // No SCM call is made for a skip, so this is safe to run anywhere.
        // (The counter is process-wide and other tests may skip too, so only
        // lower bounds are asserted.)
        let before = skipped_service_restores();
        service_write("wuauserv", "paused").unwrap();
        service_write("wuauserv", "state_99").unwrap();
        assert!(skipped_service_restores() >= before + 2);
        // An original "stopped" means nothing was changed: the revert leaves
        // the service alone (no SCM call, not even a query, so this is safe
        // anywhere) and is not a "skip".
        let skips = skipped_service_restores();
        service_write("wuauserv", "stopped").unwrap();
        service_write("DoSvc", "stop_pending").unwrap();
        assert_eq!(skipped_service_restores(), skips);
        assert!(matches!(
            service_write("vgc", "paused"),
            Err(SysError::Unsupported(_))
        ));
        assert!(matches!(
            service_write("WinDefend", "state_5"),
            Err(SysError::Unsupported(_))
        ));
    }
}
