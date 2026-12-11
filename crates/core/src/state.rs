//! System state abstraction.
//!
//! Everything the app can change is addressed by a [`StateKey`] and read or
//! written as text through [`SystemState`]. The engine only ever talks to this
//! trait, so tests run against [`FakeSystem`] and never touch the machine.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Registry hive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Hive {
    Hkcu,
    Hklm,
}

/// Address of one piece of system state.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "t")]
pub enum StateKey {
    Registry {
        hive: Hive,
        path: String,
        name: String,
    },
    PowerSetting {
        scheme: String,
        subgroup: String,
        setting: String,
        ac: bool,
    },
    ActivePowerScheme,
    IniKey {
        file: PathBuf,
        section: String,
        key: String,
    },
    ServiceRunning {
        name: String,
    },
    Shell {
        id: String,
    },
    /// Value is the driver level as text.
    Vibrance {
        display: String,
    },
    /// Value is `"WxH@Hz"`.
    DisplayMode {
        device: String,
    },
    /// NVIDIA driver scaling of one display (`device` is the Windows device
    /// name `\\.\DISPLAYn`). Value is the raw `NV_SCALING` number as decimal
    /// text, as the driver READS IT BACK, which may group several settings
    /// (see `p0und_win::nvapi`).
    NvScaling {
        device: String,
    },
    /// Dev-mode settings of ONE process instance: pid plus creation time
    /// (64-bit FILETIME; a reused pid has a different one) and image name,
    /// the fields of [`crate::procsettings::ProcKey`]. Value is
    /// [`crate::procsettings::ProcSettings`] text. The backend must refuse
    /// any process whose identity no longer matches.
    ProcSettings {
        pid: u32,
        created: u64,
        image: String,
    },
    /// One NVIDIA driver (DRS) setting of a game's driver profile: the
    /// profile that owns the game's executable (NVIDIA's built-in one, or our
    /// own `p0und-<game>`). For `setting == 0` it is instead the existence of
    /// our own profile (the "marker"). Build it with
    /// [`crate::nvprofile::nvdrs_key`]; the backend refuses the base and
    /// global profiles and any profile that does not own a game executable.
    ///
    /// - A setting: value is the decimal `u32` the driver stores. Absent
    ///   (`None`) means the profile has no user value for it (not set, or only
    ///   a predefined or default value); reverting an absent original DELETES
    ///   the setting from the profile, which also puts a predefined value
    ///   back. A user value is restored by setting it.
    /// - The marker (`setting == 0`, only for `p0und-<game>`): value `"1"` =
    ///   the profile exists and is bound to the game's executable file name;
    ///   absent = no such profile. Writing `"1"` creates the profile and the
    ///   binding if missing; reverting an absent original REMOVES the binding
    ///   and the profile. It is the first key of a tweak aimed at our own
    ///   profile, so it is journalled before any setting and reverted after
    ///   all of them. A built-in profile is never created, unbound or
    ///   deleted.
    NvDrs {
        profile: String,
        setting: u32,
    },
}

impl StateKey {
    /// Stable text form stored in the journal (JSON with a `t` tag), or
    /// `None` if the key cannot be serialised (an `IniKey` path that is not
    /// valid Unicode). Anything that journals a key must use this and refuse
    /// `None`, because a key with no text form can never be reverted.
    pub fn try_to_text(&self) -> Option<String> {
        serde_json::to_string(self).ok()
    }

    /// Display text for a key. For a key that cannot be serialised this is a
    /// debug string that [`StateKey::from_text`] rejects: it is for messages
    /// only and is NOT safe to journal; use [`StateKey::try_to_text`] for that.
    pub fn to_text(&self) -> String {
        self.try_to_text()
            .unwrap_or_else(|| format!("unserialisable:{self:?}"))
    }

    /// Inverse of [`StateKey::to_text`]; `None` on any parse failure.
    pub fn from_text(text: &str) -> Option<StateKey> {
        serde_json::from_str(text).ok()
    }
}

/// Failure talking to the system.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SysError {
    #[error("unsupported: {0}")]
    Unsupported(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("io error: {0}")]
    Io(String),
    #[error("{0}")]
    Other(String),
}

/// Read, write and remove system state by key.
pub trait SystemState {
    /// Current value; `Ok(None)` means the key does not exist.
    fn read(&self, k: &StateKey) -> Result<Option<String>, SysError>;
    fn write(&mut self, k: &StateKey, v: &str) -> Result<(), SysError>;
    /// Remove the key; removing a key that is already absent is `Ok`.
    fn remove(&mut self, k: &StateKey) -> Result<(), SysError>;
}

#[cfg(any(test, feature = "testing"))]
pub use fake::FakeSystem;

#[cfg(any(test, feature = "testing"))]
mod fake {
    use std::cell::Cell;
    use std::collections::{HashMap, HashSet};

    use super::{StateKey, SysError, SystemState};
    use crate::procsettings::{ProcKey, ProcSettings};

    /// In-memory [`SystemState`] with write-failure injection.
    #[derive(Debug, Default)]
    pub struct FakeSystem {
        map: HashMap<StateKey, String>,
        writes: usize,
        /// Successful writes still allowed before the next one fails.
        fail_after: Option<usize>,
        /// Fail the next `read` (once).
        fail_read: Cell<bool>,
        /// Keys whose reads and writes always fail with `NotFound` (a
        /// process that has exited).
        vanished: HashSet<StateKey>,
    }

    impl FakeSystem {
        pub fn new() -> FakeSystem {
            FakeSystem::default()
        }

        /// Builder: start with `key` set to `value`.
        pub fn with(mut self, key: StateKey, value: &str) -> FakeSystem {
            self.map.insert(key, value.to_string());
            self
        }

        pub fn get(&self, key: &StateKey) -> Option<&String> {
            self.map.get(key)
        }

        /// Builder: start with process `key`'s dev settings set to `s`
        /// (stored as [`ProcSettings`] text under its
        /// [`StateKey::ProcSettings`]).
        pub fn with_proc(self, key: &ProcKey, s: &ProcSettings) -> FakeSystem {
            self.with(key.state_key(), &s.to_text())
        }

        /// Set process `key`'s dev settings to `s` (outside any journal, as
        /// inheritance or another program would).
        pub fn set_proc(&mut self, key: &ProcKey, s: &ProcSettings) {
            self.map.insert(key.state_key(), s.to_text());
        }

        /// Process `key`'s current dev settings, parsed.
        pub fn proc(&self, key: &ProcKey) -> Option<ProcSettings> {
            self.map
                .get(&key.state_key())
                .and_then(|t| ProcSettings::from_text(t))
        }

        /// From now on every `read` and `write` of `key` fails with
        /// `SysError::NotFound` (the process it names has exited). The value
        /// is kept so a test can see it was never changed.
        pub fn vanish(&mut self, key: &StateKey) {
            self.vanished.insert(key.clone());
        }

        /// The next `write` returns `SysError::Io` and changes nothing.
        pub fn fail_next_write(&mut self) {
            self.fail_write_after(0);
        }

        /// Let `n` more writes succeed, then fail the one after (once).
        pub fn fail_write_after(&mut self, n: usize) {
            self.fail_after = Some(n);
        }

        /// The next `read` returns `SysError::Io` (once).
        pub fn fail_next_read(&mut self) {
            self.fail_read.set(true);
        }

        /// Number of successful writes so far.
        pub fn writes(&self) -> usize {
            self.writes
        }
    }

    impl SystemState for FakeSystem {
        fn read(&self, k: &StateKey) -> Result<Option<String>, SysError> {
            if self.fail_read.replace(false) {
                return Err(SysError::Io("injected read failure".to_string()));
            }
            if self.vanished.contains(k) {
                return Err(SysError::NotFound("vanished".to_string()));
            }
            Ok(self.map.get(k).cloned())
        }

        fn write(&mut self, k: &StateKey, v: &str) -> Result<(), SysError> {
            if self.vanished.contains(k) {
                return Err(SysError::NotFound("vanished".to_string()));
            }
            match self.fail_after {
                Some(0) => {
                    self.fail_after = None;
                    return Err(SysError::Io("injected write failure".to_string()));
                }
                Some(n) => self.fail_after = Some(n - 1),
                None => {}
            }
            self.map.insert(k.clone(), v.to_string());
            self.writes += 1;
            Ok(())
        }

        fn remove(&mut self, k: &StateKey) -> Result<(), SysError> {
            self.map.remove(k);
            Ok(())
        }
    }
}
