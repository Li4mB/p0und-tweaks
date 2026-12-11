//! The starting snapshot: what every catalogue tweak's keys held before p0und
//! made its first standing change.
//!
//! [`capture`] only READS through [`SystemState`]. [`store_once`] writes the
//! result to `snapshot-start.json` in the local data folder, atomically, and
//! never replaces a file that already exists, so the file stays the true
//! "before" picture for the final report.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::hw::HardwareReport;
use crate::state::SystemState;
use crate::tweak::TweakSpec;

/// File name inside the local data folder.
pub const FILE_NAME: &str = "snapshot-start.json";
const FORMAT_VERSION: u32 = 1;

/// One key and the value it held (`None`: the key did not exist).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyValue {
    /// [`crate::state::StateKey::to_text`] of the key.
    pub key: String,
    pub value: Option<String>,
}

/// The starting state. `tweaks` maps tweak id to its readable keys, sorted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub version: u32,
    /// `YYYY-MM-DD` the snapshot was taken.
    pub date: String,
    pub hardware: HardwareReport,
    pub tweaks: BTreeMap<String, Vec<KeyValue>>,
}

/// Read the current value of every key of every spec. A key that cannot be
/// read (or has no text form) is left out; a tweak with no readable key is
/// left out. Nothing is written to `state`.
pub fn capture(
    state: &dyn SystemState,
    specs: &[TweakSpec],
    hw: &HardwareReport,
    today: &str,
) -> Snapshot {
    let mut tweaks = BTreeMap::new();
    for spec in specs {
        let mut keys = Vec::new();
        for (k, _) in &spec.sets {
            let (Some(text), Ok(value)) = (k.try_to_text(), state.read(k)) else {
                continue;
            };
            if keys.iter().any(|kv: &KeyValue| kv.key == text) {
                continue;
            }
            keys.push(KeyValue { key: text, value });
        }
        if !keys.is_empty() {
            tweaks.insert(spec.id.to_string(), keys);
        }
    }
    Snapshot {
        version: FORMAT_VERSION,
        date: today.to_string(),
        hardware: hw.clone(),
        tweaks,
    }
}

/// Path of the snapshot file in `dir`.
pub fn path_in(dir: &Path) -> PathBuf {
    dir.join(FILE_NAME)
}

/// Write `snap` to `dir` unless a snapshot is already there. Returns whether
/// it was written. The write goes to a temp file first (fsync), then is
/// linked into place, which fails if the target exists, so an existing
/// snapshot is never replaced, even by a racing writer.
pub fn store_once(dir: &Path, snap: &Snapshot) -> io::Result<bool> {
    std::fs::create_dir_all(dir)?;
    let path = path_in(dir);
    if path.exists() {
        return Ok(false);
    }
    let json = serde_json::to_string_pretty(snap).map_err(io::Error::other)?;
    crate::safefile::refuse_links(&path)?;
    let (mut f, tmp) = crate::safefile::create_temp_new(&path)?;
    let result = (|| {
        f.write_all(json.as_bytes())?;
        f.sync_all()?;
        drop(f);
        match std::fs::hard_link(&tmp, &path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
            Err(e) => Err(e),
        }
    })();
    let _ = std::fs::remove_file(&tmp);
    result
}

/// Read the snapshot in `dir`: `Ok(None)` when there is none, `Err(why)` when
/// the file exists but cannot be used.
pub fn load(dir: &Path) -> Result<Option<Snapshot>, String> {
    let path = path_in(dir);
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    let snap: Snapshot = serde_json::from_slice(&bytes)
        .map_err(|e| format!("cannot use {}: {e}", path.display()))?;
    if snap.version != FORMAT_VERSION {
        return Err(format!(
            "{} is format version {}, this p0und reads version {FORMAT_VERSION}",
            path.display(),
            snap.version
        ));
    }
    Ok(Some(snap))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{FakeSystem, Hive, StateKey};
    use crate::tweak::{Cadence, Evidence, Risk};

    fn reg(name: &str) -> StateKey {
        StateKey::Registry {
            hive: Hive::Hkcu,
            path: "Software\\p0und-test".to_string(),
            name: name.to_string(),
        }
    }

    fn spec(id: &'static str, keys: &[&str]) -> TweakSpec {
        TweakSpec {
            id,
            title: "t",
            risk: Risk::None,
            evidence: Evidence::Proven,
            cadence: Cadence::Standing,
            sets: keys.iter().map(|k| (reg(k), "1".to_string())).collect(),
            needs_reboot: false,
            source: "test",
            default_enabled: false,
            requires: vec![],
        }
    }

    fn tmp(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "p0und-snap-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn captures_values_absent_keys_hardware_and_date() {
        let sys = FakeSystem::new().with(reg("a"), "5");
        let hw = HardwareReport {
            cpu: "Example CPU".into(),
            ..HardwareReport::default()
        };
        let snap = capture(&sys, &[spec("t1", &["a", "gone"])], &hw, "2026-11-12");
        assert_eq!(snap.date, "2026-11-12");
        assert_eq!(snap.hardware.cpu, "Example CPU");
        let t1 = &snap.tweaks["t1"];
        assert_eq!(t1.len(), 2);
        assert_eq!(t1[0].value.as_deref(), Some("5"));
        assert_eq!(t1[1].value, None);
        assert_eq!(sys.writes(), 0);
    }

    #[test]
    fn unreadable_keys_and_tweaks_are_left_out() {
        let mut sys = FakeSystem::new().with(reg("a"), "1");
        sys.vanish(&reg("v"));
        let snap = capture(
            &sys,
            &[spec("ok", &["a", "v"]), spec("none", &["v"])],
            &HardwareReport::default(),
            "2026-11-12",
        );
        assert_eq!(snap.tweaks["ok"].len(), 1);
        assert!(!snap.tweaks.contains_key("none"));
    }

    #[test]
    fn store_once_never_overwrites() {
        let dir = tmp("once");
        let sys = FakeSystem::new().with(reg("a"), "1");
        let s1 = capture(&sys, &[spec("t", &["a"])], &HardwareReport::default(), "d1");
        let s2 = capture(&sys, &[spec("t", &["a"])], &HardwareReport::default(), "d2");
        assert!(store_once(&dir, &s1).unwrap());
        assert!(!store_once(&dir, &s2).unwrap());
        let loaded = load(&dir).unwrap().unwrap();
        assert_eq!(loaded.date, "d1");
        assert_eq!(loaded, s1);
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_missing_is_none_and_garbage_is_an_error() {
        let dir = tmp("load");
        assert_eq!(load(&dir).unwrap(), None);
        std::fs::write(path_in(&dir), "not json").unwrap();
        assert!(load(&dir).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
