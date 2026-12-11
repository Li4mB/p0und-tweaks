//! Stored A/B verdicts: the results of measuring a tweak on this PC.
//!
//! The project rule is "a tweak is enabled by default only with a stored kept
//! verdict": [`default_enabled_from_store`] is that rule.
//!
//! # File
//!
//! `verdicts.json` in the results folder, `{"version":1,"verdicts":[...]}`,
//! one entry per `(tweak id, game)`. It is written atomically (temp file in
//! the same folder, fsync, rename), so a crash leaves the old file or the new
//! one, never half of one. Every write re-reads the file first and merges, so
//! a verdict stored meanwhile by another process (a multi-minute run is long
//! enough for that) is not lost.
//!
//! # A file that cannot be read
//!
//! A missing file is an empty store. A file that exists but cannot be read or
//! parsed (or is from a newer version) is NOT discarded: the store reads as
//! empty, [`VerdictStore::load_error`] says why, and [`VerdictStore::put`]
//! refuses until [`VerdictStore::quarantine_corrupt`] has moved the file aside
//! to `verdicts.json.corrupt-<unix time>`, where the user can inspect it.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::compare::{RunSet, Verdict};
use crate::game::Game;
use crate::tweak::TweakSpec;

/// File name inside the results folder.
const FILE_NAME: &str = "verdicts.json";
/// Format version written by this build.
const FORMAT_VERSION: u32 = 1;

/// One measured result for a `(tweak, game)` pair.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoredVerdict {
    pub tweak_id: String,
    pub game: Game,
    pub verdict: Verdict,
    pub baseline: RunSet,
    pub candidate: RunSet,
    /// [`crate::compare::noise_bound`] of the baseline set.
    pub baseline_noise: f64,
    pub decided_at_unix: i64,
    /// Version of p0und that wrote this verdict.
    pub app_version: String,
}

impl StoredVerdict {
    /// App version recorded in new verdicts.
    pub fn current_app_version() -> String {
        env!("CARGO_PKG_VERSION").to_string()
    }
}

#[derive(Serialize)]
struct FileOut<'a> {
    version: u32,
    verdicts: Vec<&'a StoredVerdict>,
}

#[derive(Deserialize)]
struct FileIn {
    version: u32,
    verdicts: Vec<StoredVerdict>,
}

type Key = (String, &'static str);

fn key(tweak_id: &str, game: Game) -> Key {
    (tweak_id.to_string(), game.id())
}

/// Parses file text into a map (a later duplicate replaces an earlier one).
fn parse(text: &str) -> Result<BTreeMap<Key, StoredVerdict>, String> {
    let file: FileIn = serde_json::from_str(text).map_err(|e| e.to_string())?;
    if file.version != FORMAT_VERSION {
        return Err(format!(
            "it is format version {}, this p0und reads version {FORMAT_VERSION}",
            file.version
        ));
    }
    Ok(file
        .verdicts
        .into_iter()
        .map(|v| (key(&v.tweak_id, v.game), v))
        .collect())
}

/// Reads `path`: `Ok(empty)` when missing, `Err(why)` when unusable.
fn read_file(path: &Path) -> Result<BTreeMap<Key, StoredVerdict>, String> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(e.to_string()),
    };
    let text = String::from_utf8(bytes).map_err(|_| "it is not valid UTF-8".to_string())?;
    parse(&text)
}

/// The persisted set of verdicts. See the module docs for the file rules.
pub struct VerdictStore {
    dir: PathBuf,
    map: BTreeMap<Key, StoredVerdict>,
    open_error: Option<String>,
}

impl VerdictStore {
    /// Opens the store in `dir` (not created until the first `put`).
    pub fn open(dir: &Path) -> Self {
        let path = dir.join(FILE_NAME);
        let (map, open_error) = match read_file(&path) {
            Ok(map) => (map, None),
            Err(why) => (
                BTreeMap::new(),
                Some(format!("cannot use {}: {why}", path.display())),
            ),
        };
        VerdictStore {
            dir: dir.to_path_buf(),
            map,
            open_error,
        }
    }

    /// Path of `verdicts.json`.
    pub fn path(&self) -> PathBuf {
        self.dir.join(FILE_NAME)
    }

    /// Why the file could not be used when the store was opened, if so.
    pub fn load_error(&self) -> Option<&str> {
        self.open_error.as_deref()
    }

    pub fn get(&self, tweak_id: &str, game: Game) -> Option<&StoredVerdict> {
        self.map.get(&key(tweak_id, game))
    }

    /// Every verdict, sorted by tweak id then game.
    pub fn all(&self) -> Vec<&StoredVerdict> {
        self.map.values().collect()
    }

    /// Stores `v`, replacing the entry for the same `(tweak_id, game)`.
    ///
    /// Refuses (`InvalidInput`, before anything else) a verdict holding a
    /// NaN or infinite number: JSON has no such value, so it would be written
    /// as `null` and make the whole file unloadable. Refuses while
    /// [`load_error`](Self::load_error) is set. Re-reads the file and merges
    /// first (see the module docs). On any error nothing changes, on disk or
    /// in memory.
    pub fn put(&mut self, v: StoredVerdict) -> io::Result<()> {
        if let Err(what) = check_finite(&v) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("refusing to store a verdict with a non-finite {what}"),
            ));
        }
        if let Some(why) = &self.open_error {
            return Err(io::Error::other(format!(
                "refusing to overwrite an unreadable verdicts file ({why}); \
                 move it aside with quarantine_corrupt first"
            )));
        }
        let path = self.path();
        let mut merged = read_file(&path).map_err(|why| {
            io::Error::other(format!(
                "refusing to overwrite {}: it became unreadable ({why})",
                path.display()
            ))
        })?;
        merged.insert(key(&v.tweak_id, v.game), v);
        write_atomic(&self.dir, &path, &merged)?;
        self.map = merged;
        Ok(())
    }

    /// Moves an unreadable `verdicts.json` aside to
    /// `verdicts.json.corrupt-<now>` and clears the load error, so `put`
    /// works again. Returns the new path, or `None` when there was no load
    /// error (nothing is moved then).
    pub fn quarantine_corrupt(&mut self) -> io::Result<Option<PathBuf>> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        self.quarantine_corrupt_at(now)
    }

    /// [`quarantine_corrupt`](Self::quarantine_corrupt) with an explicit
    /// time. An existing quarantine file is never replaced: a counter is
    /// appended to the name instead.
    pub fn quarantine_corrupt_at(&mut self, unix: u64) -> io::Result<Option<PathBuf>> {
        if self.open_error.is_none() {
            return Ok(None);
        }
        let from = self.path();
        let mut target = self.dir.join(format!("{FILE_NAME}.corrupt-{unix}"));
        let mut n = 1;
        while target.exists() {
            target = self.dir.join(format!("{FILE_NAME}.corrupt-{unix}-{n}"));
            n += 1;
            if n > 1000 {
                return Err(io::Error::other("too many quarantine files already exist"));
            }
        }
        match std::fs::rename(&from, &target) {
            Ok(()) => {}
            // Gone meanwhile: nothing left to protect.
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.open_error = None;
                return Ok(None);
            }
            Err(e) => return Err(e),
        }
        self.open_error = None;
        Ok(Some(target))
    }
}

/// `Err(name of the first non-finite number)` in `v`.
fn check_finite(v: &StoredVerdict) -> Result<(), &'static str> {
    if !v.baseline_noise.is_finite() {
        return Err("baseline noise");
    }
    for (set, name) in [
        (&v.baseline, "baseline run"),
        (&v.candidate, "candidate run"),
    ] {
        for r in &set.runs {
            if ![r.avg_fps, r.low1_fps, r.low01_fps, r.p99_ms]
                .iter()
                .all(|x| x.is_finite())
            {
                return Err(name);
            }
        }
    }
    Ok(())
}

/// Writes the map to `path` through a temp file in `dir` and a rename.
fn write_atomic(dir: &Path, path: &Path, map: &BTreeMap<Key, StoredVerdict>) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let out = FileOut {
        version: FORMAT_VERSION,
        verdicts: map.values().collect(),
    };
    let json = serde_json::to_string_pretty(&out).map_err(io::Error::other)?;
    crate::safefile::write_atomic(path, json.as_bytes())
}

/// Whether a verdict means the tweak is kept. Only `Better` does: `Worse`,
/// `NoEffect` and `Inconclusive` all mean "not kept".
pub fn is_kept(v: &Verdict) -> bool {
    matches!(v, Verdict::Better)
}

/// The project rule "enabled by default only with a stored kept verdict".
///
/// True only when `store` holds a `Better` verdict for `(spec.id, game)`.
/// The spec's own `default_enabled` flag and its evidence label do not matter:
/// without a measurement it is false, and a measured `Better` overrides a
/// `Folklore` label.
pub fn default_enabled_from_store(spec: &TweakSpec, game: Game, store: &VerdictStore) -> bool {
    store
        .get(spec.id, game)
        .is_some_and(|v| is_kept(&v.verdict))
}
