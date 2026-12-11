//! Editing the games' own `GameUserSettings.ini`.
//!
//! The app only ever changes keys that the in-game menus also control
//! (resolution, fullscreen mode, and Valorant's aspect-ratio method), only in
//! the official config file, only while the game is closed and only after a
//! one-time backup. This module has two halves:
//!
//! - pure text edits ([`fortnite_edit`], [`valorant_edit`]) built on
//!   [`crate::ini`], which leave every other byte of the file alone (line
//!   endings, BOM, comments, unrelated keys and sections);
//! - the guarded write ([`write_when_closed`], [`edit_and_write`]).
//!
//! Nothing here touches a game process; whether the game runs is a flag the
//! caller passes in.
//!
//! Keys written, per game (the fullscreen keys only when the edit carries a
//! `fullscreen_mode`):
//!
//! - Fortnite, section [`FORTNITE_SECTION`]: `ResolutionSizeX`,
//!   `ResolutionSizeY`, `LastUserConfirmedResolutionSizeX`,
//!   `LastUserConfirmedResolutionSizeY`; `PreferredFullscreenMode`,
//!   `LastConfirmedFullscreenMode`, `FullscreenMode`.
//! - Valorant, section [`VALORANT_SECTION`]: the same keys, plus
//!   `bShouldLetterbox` and `bLastConfirmedShouldLetterbox`.

use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::game::Game;
use crate::ini::{ini_get, ini_set};

/// Section holding Fortnite's video settings.
pub const FORTNITE_SECTION: &str = "/Script/FortniteGame.FortGameUserSettings";
/// Section holding Valorant's video settings.
pub const VALORANT_SECTION: &str = "/Script/ShooterGame.ShooterGameUserSettings";

/// Inclusive bounds for a width or height.
const MIN_DIM: u32 = 320;
const MAX_DIM: u32 = 16384;
/// Highest Unreal fullscreen mode (0 = Fullscreen, 1 = Windowed Fullscreen,
/// 2 = Windowed).
const MAX_MODE: u8 = 2;

const WIDTH_KEYS: [&str; 2] = ["ResolutionSizeX", "LastUserConfirmedResolutionSizeX"];
const HEIGHT_KEYS: [&str; 2] = ["ResolutionSizeY", "LastUserConfirmedResolutionSizeY"];
const MODE_KEYS: [&str; 3] = [
    "PreferredFullscreenMode",
    "LastConfirmedFullscreenMode",
    "FullscreenMode",
];
const LETTERBOX_KEYS: [&str; 2] = ["bShouldLetterbox", "bLastConfirmedShouldLetterbox"];

/// Why a config edit or write was refused or failed.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum GameCfgError {
    #[error("invalid edit: {0}")]
    InvalidEdit(String),
    /// The game is running; nothing was written.
    #[error("the game is running; close it before changing its config")]
    GameRunning,
    /// The file carries the read-only attribute. It is never cleared here.
    #[error("{} is read-only", .0.display())]
    ReadOnly(PathBuf),
    #[error("{} is not valid UTF-8", .0.display())]
    NotUtf8(PathBuf),
    /// There is no `<file>.p0und.bak` to restore from.
    #[error("there is no backup ({}) to restore", .0.display())]
    NoBackup(PathBuf),
    #[error("{0}")]
    Io(String),
}

/// A new resolution, and optionally a fullscreen mode, for one game.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolutionEdit {
    pub w: u32,
    pub h: u32,
    /// Unreal fullscreen mode: 0 = Fullscreen, 1 = Windowed Fullscreen,
    /// 2 = Windowed. `None` leaves the mode keys alone.
    pub fullscreen_mode: Option<u8>,
}

impl ResolutionEdit {
    /// Width and height must be 320..=16384 and the mode, if any, 0..=2.
    pub fn validate(&self) -> Result<(), GameCfgError> {
        for (name, v) in [("width", self.w), ("height", self.h)] {
            if !(MIN_DIM..=MAX_DIM).contains(&v) {
                return Err(GameCfgError::InvalidEdit(format!(
                    "{name} {v} is outside {MIN_DIM}..={MAX_DIM}"
                )));
            }
        }
        if let Some(m) = self.fullscreen_mode {
            if m > MAX_MODE {
                return Err(GameCfgError::InvalidEdit(format!(
                    "fullscreen mode {m} is outside 0..={MAX_MODE}"
                )));
            }
        }
        Ok(())
    }
}

/// What [`edit_and_write`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditReport {
    /// The file's bytes changed (false when the edit was already in place).
    pub changed: bool,
    /// A `.p0und.bak` was created by this call.
    pub backup_created: bool,
    /// Resolution found in the file before the edit, if it had one.
    pub before: Option<(u32, u32)>,
    /// Resolution requested.
    pub after: (u32, u32),
}

/// The section of the config file that holds a built-in game's resolution.
/// An added game has no config file this program reads or edits.
fn section_of(game: Game) -> Option<&'static str> {
    match game {
        Game::Fortnite => Some(FORTNITE_SECTION),
        Game::Valorant => Some(VALORANT_SECTION),
        Game::Custom(_) => None,
    }
}

/// Set the resolution keys (and the fullscreen keys when requested) in `section`.
fn apply_resolution(text: &str, section: &str, e: &ResolutionEdit) -> String {
    let mut out = text.to_string();
    for (keys, v) in [(WIDTH_KEYS, e.w), (HEIGHT_KEYS, e.h)] {
        for key in keys {
            out = ini_set(&out, section, key, &v.to_string());
        }
    }
    if let Some(m) = e.fullscreen_mode {
        for key in MODE_KEYS {
            out = ini_set(&out, section, key, &m.to_string());
        }
    }
    out
}

/// Fortnite: set the resolution (and fullscreen mode) keys in
/// [`FORTNITE_SECTION`]. Missing keys are added to that section; everything
/// else is byte-identical.
pub fn fortnite_edit(text: &str, e: &ResolutionEdit) -> Result<String, GameCfgError> {
    e.validate()?;
    Ok(apply_resolution(text, FORTNITE_SECTION, e))
}

/// Valorant: like [`fortnite_edit`] in [`VALORANT_SECTION`], plus
/// `bShouldLetterbox` and `bLastConfirmedShouldLetterbox` (`True` = black
/// bars, `False` = fill/stretch).
pub fn valorant_edit(
    text: &str,
    e: &ResolutionEdit,
    letterbox: bool,
) -> Result<String, GameCfgError> {
    e.validate()?;
    let mut out = apply_resolution(text, VALORANT_SECTION, e);
    let v = if letterbox { "True" } else { "False" };
    for key in LETTERBOX_KEYS {
        out = ini_set(&out, VALORANT_SECTION, key, v);
    }
    Ok(out)
}

/// `ResolutionSizeX/Y` of `game`'s section, if both are present and numeric.
pub fn read_resolution(text: &str, game: Game) -> Option<(u32, u32)> {
    let section = section_of(game)?;
    let get = |k: &str| ini_get(text, section, k)?.parse::<u32>().ok();
    Some((get("ResolutionSizeX")?, get("ResolutionSizeY")?))
}

fn io_err(what: &str, path: &Path, e: std::io::Error) -> GameCfgError {
    GameCfgError::Io(format!("{what} {}: {e}", path.display()))
}

/// `<file><suffix>`, next to `file`.
fn sibling(file: &Path, suffix: &str) -> PathBuf {
    let mut s: OsString = file.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

/// Atomic replace: a reader sees either the old file or the complete new one.
fn atomic_write(target: &Path, bytes: &[u8]) -> Result<(), GameCfgError> {
    crate::safefile::write_atomic(target, bytes).map_err(|e| io_err("write", target, e))
}

/// The file's bytes; `None` if it does not exist.
fn read_current(path: &Path) -> Result<Option<Vec<u8>>, GameCfgError> {
    match fs::read(path) {
        Ok(b) => Ok(Some(b)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io_err("read", path, e)),
    }
}

/// Make sure `<file>.p0und.bak` holds a backup, creating it from `old` only
/// if none exists. Returns whether this call created it.
///
/// The backup is written to a temp file and then published with a hard link,
/// which fails if the name is taken: an existing backup can never be replaced,
/// even if one appears between the check and the publish. A failed or crashed
/// attempt leaves at most a stale temp file (overwritten next time), never a
/// truncated backup. A backup path that is not a regular file is an error.
fn ensure_backup(path: &Path, old: &[u8]) -> Result<bool, GameCfgError> {
    let bak = sibling(path, ".p0und.bak");
    match fs::symlink_metadata(&bak) {
        Ok(m) if m.is_file() => return Ok(false),
        Ok(_) => {
            return Err(GameCfgError::Io(format!(
                "{} exists and is not a regular file",
                bak.display()
            )))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(io_err("stat", &bak, e)),
    }
    publish_backup(&bak, old)
}

/// Write `old` to a new unique temp file, then hard-link it to `bak`. `Ok(false)` if a
/// regular file already sits at `bak` (it is left untouched).
fn publish_backup(bak: &Path, old: &[u8]) -> Result<bool, GameCfgError> {
    crate::safefile::refuse_links(bak).map_err(|e| io_err("back up to", bak, e))?;
    let (mut f, tmp) =
        crate::safefile::create_temp_new(bak).map_err(|e| io_err("back up to", bak, e))?;
    let published = (|| {
        f.write_all(old)?;
        f.sync_all()?;
        drop(f);
        fs::hard_link(&tmp, bak)
    })();
    let _ = fs::remove_file(&tmp);
    match published {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let regular = fs::symlink_metadata(bak).is_ok_and(|m| m.is_file());
            if regular {
                Ok(false)
            } else {
                Err(io_err("back up to", bak, e))
            }
        }
        Err(e) => Err(io_err("back up to", bak, e)),
    }
}

/// Outcome of a guarded write.
struct Committed {
    changed: bool,
    backup_created: bool,
}

/// Write `new_text` over `path`, whose current bytes are `current`.
///
/// In order: no-op if the bytes are identical; refuse a read-only file; keep
/// a `.p0und.bak` copy of `current` unless one already exists (never
/// overwritten); atomic replace.
fn commit(path: &Path, current: Option<&[u8]>, new_text: &str) -> Result<Committed, GameCfgError> {
    if current == Some(new_text.as_bytes()) {
        return Ok(Committed {
            changed: false,
            backup_created: false,
        });
    }
    let mut backup_created = false;
    if let Some(old) = current {
        let meta = fs::metadata(path).map_err(|e| io_err("stat", path, e))?;
        if meta.permissions().readonly() {
            return Err(GameCfgError::ReadOnly(path.to_path_buf()));
        }
        backup_created = ensure_backup(path, old)?;
    }
    atomic_write(path, new_text.as_bytes())?;
    Ok(Committed {
        changed: true,
        backup_created,
    })
}

/// Replace the config file's content with `new_text`, but only while the game
/// is closed.
///
/// - `game_running`: [`GameCfgError::GameRunning`], nothing is touched.
/// - Identical content: success, nothing is written and no backup is made.
/// - A read-only file: [`GameCfgError::ReadOnly`]; the attribute is never cleared.
/// - `<file>.p0und.bak` is created from the current file only if no backup
///   exists yet; an existing backup is never overwritten. (If the user deletes
///   the backup, the next write backs up the then-current, possibly already
///   edited, file.) A backup that cannot be made aborts the write.
/// - The write is atomic (temp file in the same folder, synced, renamed over
///   the target; the temp file is removed on failure).
pub fn write_when_closed(
    path: &Path,
    new_text: &str,
    game_running: bool,
) -> Result<(), GameCfgError> {
    if game_running {
        return Err(GameCfgError::GameRunning);
    }
    let current = read_current(path)?;
    commit(path, current.as_deref(), new_text).map(|_| ())
}

/// One difference between the current config and its backup, in plain words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyDiff {
    pub section: String,
    pub key: String,
    /// Value now (`None`: the key is not in the current file).
    pub current: Option<String>,
    /// Value in the backup (`None`: the key is not in the backup).
    pub backup: Option<String>,
}

impl KeyDiff {
    /// One line, for example `[Section] Key: now "1" -> backup "2"`.
    pub fn describe(&self) -> String {
        let q = |v: &Option<String>| match v {
            Some(v) => format!("\"{v}\""),
            None => "(not present)".to_string(),
        };
        format!(
            "[{}] {}: now {} -> backup {}",
            self.section,
            self.key,
            q(&self.current),
            q(&self.backup)
        )
    }
}

/// Every `section / key = value` of an INI text, in file order (a repeated
/// key keeps its last value, as the game reads it).
fn ini_entries(text: &str) -> Vec<(String, String, String)> {
    let mut section = String::new();
    let mut out: Vec<(String, String, String)> = Vec::new();
    for line in text.trim_start_matches('\u{feff}').lines() {
        let l = line.trim();
        if let Some(name) = l.strip_prefix('[').and_then(|r| r.strip_suffix(']')) {
            section = name.to_string();
        } else if let Some((k, v)) = l.split_once('=') {
            if l.starts_with(';') || l.starts_with('#') {
                continue;
            }
            let (k, v) = (k.trim().to_string(), v.trim().to_string());
            match out.iter_mut().find(|(s, kk, _)| *s == section && *kk == k) {
                Some(e) => e.2 = v,
                None => out.push((section.clone(), k, v)),
            }
        }
    }
    out
}

/// The keys whose values differ between `current` and `backup`.
pub fn diff_keys(current: &str, backup: &str) -> Vec<KeyDiff> {
    let (cur, bak) = (ini_entries(current), ini_entries(backup));
    let mut diffs = Vec::new();
    for (s, k, v) in &cur {
        let other = bak.iter().find(|(bs, bk, _)| bs == s && bk == k);
        if other.map(|o| &o.2) != Some(v) {
            diffs.push(KeyDiff {
                section: s.clone(),
                key: k.clone(),
                current: Some(v.clone()),
                backup: other.map(|o| o.2.clone()),
            });
        }
    }
    for (s, k, v) in &bak {
        if !cur.iter().any(|(cs, ck, _)| cs == s && ck == k) {
            diffs.push(KeyDiff {
                section: s.clone(),
                key: k.clone(),
                current: None,
                backup: Some(v.clone()),
            });
        }
    }
    diffs
}

/// The backup next to a config: `<file>.p0und.bak`.
pub fn backup_path(path: &Path) -> PathBuf {
    sibling(path, ".p0und.bak")
}

/// True if `path` and its backup hold exactly the same bytes (false if either
/// cannot be read).
pub fn bytes_identical(path: &Path) -> bool {
    match (fs::read(path), fs::read(backup_path(path))) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// What restoring the backup over `path` would change, without writing.
///
/// Refuses (nothing touched) when the game is running, when there is no
/// regular-file backup, or when the backup is not valid UTF-8. A missing or
/// non-UTF-8 current file counts as "everything differs".
pub fn plan_restore(path: &Path, game_running: bool) -> Result<Vec<KeyDiff>, GameCfgError> {
    restore_inputs(path, game_running).map(|(cur, bak, _)| diff_keys(&cur, &bak))
}

/// Shared checks of [`plan_restore`] and [`restore_backup`]; returns the
/// current text (empty if missing or unreadable as text), the backup text and
/// the backup bytes.
fn restore_inputs(
    path: &Path,
    game_running: bool,
) -> Result<(String, String, Vec<u8>), GameCfgError> {
    if game_running {
        return Err(GameCfgError::GameRunning);
    }
    let bak = backup_path(path);
    match fs::symlink_metadata(&bak) {
        Ok(m) if m.is_file() => {}
        Ok(_) => {
            return Err(GameCfgError::Io(format!(
                "{} is not a regular file",
                bak.display()
            )))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(GameCfgError::NoBackup(bak))
        }
        Err(e) => return Err(io_err("stat", &bak, e)),
    }
    let bak_bytes = fs::read(&bak).map_err(|e| io_err("read", &bak, e))?;
    let bak_text = std::str::from_utf8(&bak_bytes)
        .map_err(|_| GameCfgError::NotUtf8(bak.clone()))?
        .to_string();
    let cur_text = read_current(path)?
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
    Ok((cur_text, bak_text, bak_bytes))
}

/// Put `<file>.p0und.bak` back over the config with the same atomic swap as
/// every other config write (temp file in the folder, synced, renamed).
/// The backup is kept. Returns the keys that differed (empty: the file was
/// already identical and nothing was written).
///
/// Refuses: the game running, no backup, a backup that is not valid UTF-8,
/// a read-only config.
pub fn restore_backup(path: &Path, game_running: bool) -> Result<Vec<KeyDiff>, GameCfgError> {
    let (cur_text, bak_text, bak_bytes) = restore_inputs(path, game_running)?;
    let current = read_current(path)?;
    if current.as_deref() == Some(bak_bytes.as_slice()) {
        return Ok(Vec::new());
    }
    if current.is_some() {
        let meta = fs::metadata(path).map_err(|e| io_err("stat", path, e))?;
        if meta.permissions().readonly() {
            return Err(GameCfgError::ReadOnly(path.to_path_buf()));
        }
    }
    let diffs = diff_keys(&cur_text, &bak_text);
    atomic_write(path, &bak_bytes)?;
    Ok(diffs)
}

/// Read `path` (must be UTF-8), apply the resolution edit for `game`, and
/// write it back with [`write_when_closed`]'s guarantees.
///
/// `letterbox_for_valorant` is ignored for Fortnite. A missing file is an
/// error: the game creates it, this app does not.
pub fn edit_and_write(
    path: &Path,
    game: Game,
    edit: &ResolutionEdit,
    letterbox_for_valorant: bool,
    game_running: bool,
) -> Result<EditReport, GameCfgError> {
    if game_running {
        return Err(GameCfgError::GameRunning);
    }
    edit.validate()?;
    let bytes = read_current(path)?
        .ok_or_else(|| GameCfgError::Io(format!("{} does not exist", path.display())))?;
    let old = std::str::from_utf8(&bytes).map_err(|_| GameCfgError::NotUtf8(path.to_path_buf()))?;
    let new = match game {
        Game::Fortnite => fortnite_edit(old, edit)?,
        Game::Valorant => valorant_edit(old, edit, letterbox_for_valorant)?,
        Game::Custom(_) => {
            return Err(GameCfgError::InvalidEdit(
                "an added game's config file is never edited".to_string(),
            ))
        }
    };
    let done = commit(path, Some(&bytes), &new)?;
    Ok(EditReport {
        changed: done.changed,
        backup_created: done.backup_created,
        before: read_resolution(old, game),
        after: (edit.w, edit.h),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("p0und-gamecfg-unit-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn atomic_write_removes_its_temp_file_when_the_rename_fails() {
        let dir = scratch("rename-fail");
        // A directory in the target's place makes the rename fail after the
        // temp file was fully written.
        let target = dir.join("GameUserSettings.ini");
        fs::create_dir(&target).unwrap();
        let r = atomic_write(&target, b"data");
        assert!(matches!(r, Err(GameCfgError::Io(_))), "{r:?}");
        assert!(!sibling(&target, ".p0und.tmp").exists());
        assert!(target.is_dir());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_write_replaces_the_target_and_leaves_no_temp() {
        let dir = scratch("replace");
        let target = dir.join("f.ini");
        fs::write(&target, b"old").unwrap();
        atomic_write(&target, b"new").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert!(!sibling(&target, ".p0und.tmp").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn publishing_a_backup_never_replaces_an_existing_one() {
        let dir = scratch("publish");
        let bak = dir.join("f.ini.p0und.bak");
        fs::write(&bak, b"FIRST").unwrap();
        assert_eq!(publish_backup(&bak, b"SECOND"), Ok(false));
        assert_eq!(fs::read(&bak).unwrap(), b"FIRST");
        assert!(!sibling(&bak, ".tmp").exists());
        let fresh = dir.join("g.ini.p0und.bak");
        assert_eq!(publish_backup(&fresh, b"DATA"), Ok(true));
        assert_eq!(fs::read(&fresh).unwrap(), b"DATA");
        assert!(!sibling(&fresh, ".tmp").exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
