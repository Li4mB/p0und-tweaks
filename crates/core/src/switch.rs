//! The saved state of the big switch: whether it is on, and what is ticked.
//!
//! Stored as `switch.toml` in the app's settings folder. The app writes it;
//! it holds the keys of the lines ticked on the CHOOSE TWEAKS screen, not
//! catalogue ids, so the list of tweaks behind a line can change without
//! touching anyone's saved choice.

use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

fn current_version() -> u32 {
    1
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwitchConfig {
    #[serde(default = "current_version")]
    pub version: u32,
    /// The switch is on.
    #[serde(default)]
    pub on: bool,
    /// Keys of the ticked lines.
    #[serde(default)]
    pub keys: Vec<String>,
    /// The switch has been used at least once, so it now decides what is
    /// applied. Until then the app leaves the PC exactly as it found it
    /// (tweaks an older version applied stay applied).
    #[serde(default)]
    pub managing: bool,
}

impl Default for SwitchConfig {
    fn default() -> Self {
        SwitchConfig {
            version: current_version(),
            on: false,
            keys: Vec::new(),
            managing: false,
        }
    }
}

impl SwitchConfig {
    /// File name inside the settings folder.
    pub const FILE: &'static str = "switch.toml";

    /// Read `<dir>/switch.toml`. A missing file is the default (off, nothing
    /// ticked); a damaged one is an `InvalidData` error that names the file.
    pub fn load(dir: &Path) -> io::Result<SwitchConfig> {
        let path = dir.join(Self::FILE);
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(SwitchConfig::default()),
            Err(e) => return Err(e),
        };
        toml::from_str(&text).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: {e}", path.display()),
            )
        })
    }

    /// Write `<dir>/switch.toml`, creating `dir` if needed. Atomic: a crash
    /// leaves the old file or the new one, never a torn one.
    pub fn save(&self, dir: &Path) -> io::Result<()> {
        let text = toml::to_string_pretty(self)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        std::fs::create_dir_all(dir)?;
        crate::safefile::write_atomic(&dir.join(Self::FILE), text.as_bytes())
    }
}
