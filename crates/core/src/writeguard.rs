//! Write allow-lists for the elevated backend.
//!
//! The agent runs elevated, but the journal it replays lives in a
//! user-writable folder. A tampered journal line must not become an elevated
//! write, so the backend asks [`check_write`] before every write or remove,
//! including the writes a recovery makes from journalled originals. A key that
//! is not on the lists is refused (the journal entry then stays pending and is
//! reported; nothing is executed).
//!
//! What is allowed:
//!
//! * `Registry`: only under [`HKLM_ALLOWED_PREFIXES`] / [`HKCU_ALLOWED_PREFIXES`]
//!   (the catalogue's value paths; a catalogue test keeps them in step).
//! * `IniKey`: only the exact `.wslconfig` the backend resolved from the
//!   user's profile folder (passed in as `wslconfig`).
//! * `ServiceRunning`: only services some catalogue tweak pauses.
//! * `ActivePowerScheme`: the value must be a GUID. `PowerSetting`: scheme
//!   (GUID or `SCHEME_CURRENT`), subgroup and setting must be GUIDs.
//! * `Shell`: ids are an allow-list already (checked here too).
//! * `NvDrs`, `NvScaling`, `Vibrance`, `DisplayMode`, `ProcSettings`: their
//!   backends keep their own guards.

use std::path::Path;

use crate::catalogue;
use crate::catalogue::network::SHELL_IDS;
use crate::state::{Hive, StateKey, SysError, SystemState};

/// The only places the catalogue may write under HKLM. A new HKLM path must
/// be added here on purpose, so the blast radius cannot widen silently.
pub const HKLM_ALLOWED_PREFIXES: [&str; 6] = [
    r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Multimedia\SystemProfile",
    r"SYSTEM\CurrentControlSet\Control\PriorityControl",
    r"SYSTEM\CurrentControlSet\Control\Session Manager\kernel",
    r"SYSTEM\CurrentControlSet\Control\GraphicsDrivers",
    r"SOFTWARE\Microsoft\Windows\Dwm",
    r"SYSTEM\CurrentControlSet\Services\Tcpip\Parameters\Interfaces\",
];

/// `Software\p0und-test` is the throwaway key of the (ignored) live tests: it
/// is our own key and holds nothing the system executes.
pub const HKCU_ALLOWED_PREFIXES: [&str; 5] = [
    r"Software\p0und-test",
    r"System\GameConfigStore",
    r"Software\Microsoft\Windows\CurrentVersion\GameDVR",
    r"Software\Microsoft\GameBar",
    r"Control Panel\Mouse",
];

/// True if `path` is at or below one of `prefixes` (case-insensitive, and a
/// prefix without a trailing backslash only matches at a path boundary).
pub fn under(path: &str, prefixes: &[&str]) -> bool {
    let p = path.to_lowercase();
    if p.contains("..") {
        return false;
    }
    prefixes.iter().any(|a| {
        let a = a.to_lowercase();
        if a.ends_with('\\') {
            p.starts_with(&a)
        } else {
            p == a || p.starts_with(&format!("{a}\\"))
        }
    })
}

fn is_guid(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

const DUMMY_ADAPTER: &str = "{00000000-0000-0000-0000-000000000000}";
const IFACE_PREFIX: &str = r"SYSTEM\CurrentControlSet\Services\Tcpip\Parameters\Interfaces\";

/// Lower-case `path|name` of an HKLM value, with the adapter GUID of a
/// per-interface key replaced by `{*}`. `None` if the path is under
/// `Interfaces\` but the rest is not exactly one braced GUID.
fn hklm_pair(path: &str, name: &str) -> Option<String> {
    let prefix = IFACE_PREFIX.to_lowercase();
    let lower = path.to_lowercase();
    let path = if lower.starts_with(&prefix) {
        if !catalogue::network::is_valid_interface_guid(&path[prefix.len()..]) {
            return None;
        }
        format!("{prefix}{{*}}")
    } else {
        lower
    };
    Some(format!("{path}|{}", name.to_lowercase()))
}

/// Every exact (path, value name) the catalogue writes under HKLM, with
/// per-interface keys templated (see `hklm_pair`).
pub fn catalogue_hklm_pairs() -> Vec<String> {
    let ctx = catalogue::CatalogueContext {
        adapter_guid: Some(DUMMY_ADAPTER),
        active_scheme: Some("00000000-0000-0000-0000-000000000000"),
        nic_name: Some("Realtek PCIe Description Only Controller"),
        portable: false,
    };
    let mut v = Vec::new();
    for s in catalogue::all_for(&ctx) {
        for (k, _) in &s.sets {
            if let StateKey::Registry {
                hive: Hive::Hklm,
                path,
                name,
            } = k
            {
                if let Some(p) = hklm_pair(path, name) {
                    v.push(p);
                }
            }
        }
    }
    v
}

/// Names of the services the catalogue pauses.
pub fn catalogue_services() -> Vec<String> {
    let mut v = Vec::new();
    for s in catalogue::all() {
        for (k, _) in &s.sets {
            if let StateKey::ServiceRunning { name } = k {
                v.push(name.to_lowercase());
            }
        }
    }
    v
}

fn refuse(what: &str) -> SysError {
    SysError::Unsupported(format!("refused by the write allow-list: {what}"))
}

/// Decide whether `k` may be written or removed. `wslconfig` is the one
/// `.wslconfig` path the backend resolved itself (`None`: no INI write at all).
pub fn check_write(k: &StateKey, wslconfig: Option<&Path>) -> Result<(), SysError> {
    match k {
        StateKey::Registry { hive, path, name } => {
            if name.contains('\\') {
                return Err(refuse(&format!("registry value name in {path}")));
            }
            match hive {
                Hive::Hkcu => {
                    if !under(path, &HKCU_ALLOWED_PREFIXES) {
                        return Err(refuse(&format!("registry path {path}")));
                    }
                }
                Hive::Hklm => {
                    // Exact (path, value name) pairs of the catalogue only,
                    // not whole prefixes.
                    let ok = under(path, &HKLM_ALLOWED_PREFIXES)
                        && hklm_pair(path, name)
                            .is_some_and(|p| catalogue_hklm_pairs().contains(&p));
                    if !ok {
                        return Err(refuse(&format!("registry value {path}\\{name}")));
                    }
                }
            }
            Ok(())
        }
        StateKey::IniKey { file, .. } => match wslconfig {
            Some(w) if same_path(file, w) => Ok(()),
            _ => Err(refuse(&format!("ini file {}", file.display()))),
        },
        StateKey::ServiceRunning { name } => {
            if catalogue_services().contains(&name.to_lowercase()) {
                Ok(())
            } else {
                Err(refuse(&format!("service {name}")))
            }
        }
        StateKey::PowerSetting {
            scheme,
            subgroup,
            setting,
            ..
        } => {
            if (is_guid(scheme) || scheme.eq_ignore_ascii_case("SCHEME_CURRENT"))
                && is_guid(subgroup)
                && is_guid(setting)
            {
                Ok(())
            } else {
                Err(refuse("power setting that is not made of GUIDs"))
            }
        }
        StateKey::Shell { id } => {
            if SHELL_IDS.contains(&id.as_str()) {
                Ok(())
            } else {
                Err(refuse(&format!("shell id {id}")))
            }
        }
        // ActivePowerScheme's VALUE is checked by `check_value`; the others
        // have their own guards in the backend.
        StateKey::ActivePowerScheme
        | StateKey::Vibrance { .. }
        | StateKey::DisplayMode { .. }
        | StateKey::NvScaling { .. }
        | StateKey::NvDrs { .. }
        | StateKey::ProcSettings { .. } => Ok(()),
    }
}

/// [`check_write`] plus the checks on the value being written.
pub fn check_write_value(k: &StateKey, v: &str, wslconfig: Option<&Path>) -> Result<(), SysError> {
    check_write(k, wslconfig)?;
    if matches!(k, StateKey::ActivePowerScheme) && !is_guid(v) {
        return Err(refuse("power scheme value that is not a GUID"));
    }
    Ok(())
}

fn same_path(a: &Path, b: &Path) -> bool {
    a.to_string_lossy()
        .eq_ignore_ascii_case(&b.to_string_lossy())
}

/// Wraps any [`SystemState`] and applies the allow-list to writes and
/// removes, as the Windows backend does. Used by tests to show that recovery
/// of a tampered journal is refused.
pub struct GuardedSystem<S> {
    pub inner: S,
    pub wslconfig: Option<std::path::PathBuf>,
}

impl<S: SystemState> SystemState for GuardedSystem<S> {
    fn read(&self, k: &StateKey) -> Result<Option<String>, SysError> {
        self.inner.read(k)
    }
    fn write(&mut self, k: &StateKey, v: &str) -> Result<(), SysError> {
        check_write_value(k, v, self.wslconfig.as_deref())?;
        self.inner.write(k, v)
    }
    fn remove(&mut self, k: &StateKey) -> Result<(), SysError> {
        check_write(k, self.wslconfig.as_deref())?;
        self.inner.remove(k)
    }
}
