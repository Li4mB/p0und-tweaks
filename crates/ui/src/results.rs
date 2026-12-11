//! The results folder (`%LOCALAPPDATA%\p0und\results`) as the pages see it.
//!
//! [`ResultsSource`] is the seam: the real one, [`FolderResults`], reads the
//! JSON files the CLI and the A/B test write; tests use fakes. Reading is
//! tolerant: a file that cannot be parsed is counted in
//! [`Listing::skipped`] and never stops the rest from loading.
//!
//! Files read:
//!
//! - capture summaries `<label>-<yyyyMMdd-HHmmss>.json` (written by
//!   `p0und bench capture` and by the A/B test): label, game, seconds,
//!   frame statistics;
//! - network reports `net-<stamp>Z.json` (written by `p0und bench net`).
//!
//! `verdicts.json` and `.csv` files are not read here.

use std::io;
use std::path::{Path, PathBuf};

use p0und_core::game::Game;
use p0und_core::netstats::{BufferbloatResult, PingSummary};
use p0und_core::stats::FrameStats;
use serde_json::Value;

/// Newest files read per kind; older ones are ignored.
const MAX_FILES: usize = 400;
/// A summary larger than this is not one of ours.
const MAX_FILE_BYTES: u64 = 1 << 20;
/// `yyyyMMdd-HHmmss`.
const STAMP_LEN: usize = 15;

/// Items read, and how many files could not be used.
#[derive(Debug, Clone, PartialEq)]
pub struct Listing<T> {
    pub items: Vec<T>,
    pub skipped: usize,
}

/// One captured run.
#[derive(Debug, Clone, PartialEq)]
pub struct CaptureResult {
    /// File name inside the results folder (unique key).
    pub file: String,
    pub label: String,
    pub game: Game,
    /// `yyyyMMdd-HHmmss` (UTC), from the file name.
    pub stamp: String,
    pub seconds: u32,
    pub stats: FrameStats,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NetTarget {
    pub target: String,
    pub outcome: Result<PingSummary, String>,
}

/// One `p0und bench net` report.
#[derive(Debug, Clone, PartialEq)]
pub struct NetReport {
    pub file: String,
    /// `yyyyMMdd-HHmmssZ`.
    pub utc: String,
    pub unix: i64,
    /// The router's address as the report stores it. Pages must not show it.
    pub gateway: Option<String>,
    pub targets: Vec<NetTarget>,
    pub bloat: Option<BufferbloatResult>,
    pub bloat_error: Option<String>,
}

/// Where results come from.
pub trait ResultsSource: Send + Sync {
    fn captures(&self) -> Result<Listing<CaptureResult>, String>;
    fn net_reports(&self) -> Result<Listing<NetReport>, String>;
}

/// The real results folder.
pub struct FolderResults {
    dir: PathBuf,
}

impl FolderResults {
    pub fn new(dir: &Path) -> FolderResults {
        FolderResults {
            dir: dir.to_path_buf(),
        }
    }

    /// `%LOCALAPPDATA%\p0und\results`.
    pub fn default_dir() -> io::Result<PathBuf> {
        Ok(p0und_win::paths::local_data_dir()?.join("results"))
    }

    /// File names that pass `keep`, newest (by name) first, at most
    /// [`MAX_FILES`]. A missing folder is an empty list.
    fn names(&self, keep: impl Fn(&str) -> bool) -> Result<Vec<String>, String> {
        let rd = match std::fs::read_dir(&self.dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(format!("cannot read the results folder: {e}")),
        };
        let mut names: Vec<String> = rd
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| keep(n))
            .collect();
        names.sort_by(|a, b| b.cmp(a));
        names.truncate(MAX_FILES);
        Ok(names)
    }

    fn read(&self, name: &str) -> Option<String> {
        let path = self.dir.join(name);
        let meta = std::fs::metadata(&path).ok()?;
        if meta.len() > MAX_FILE_BYTES {
            return None;
        }
        std::fs::read_to_string(path).ok()
    }
}

fn is_json(name: &str) -> bool {
    name.to_ascii_lowercase().ends_with(".json")
}

fn is_net(name: &str) -> bool {
    name.to_ascii_lowercase().starts_with("net-")
}

impl ResultsSource for FolderResults {
    fn captures(&self) -> Result<Listing<CaptureResult>, String> {
        let names =
            self.names(|n| is_json(n) && !is_net(n) && !n.eq_ignore_ascii_case("verdicts.json"))?;
        let mut items = Vec::new();
        let mut skipped = 0;
        for name in names {
            match self.read(&name).map(|t| parse_capture(&name, &t)) {
                Some(Ok(c)) => items.push(c),
                _ => skipped += 1,
            }
        }
        Ok(Listing { items, skipped })
    }

    fn net_reports(&self) -> Result<Listing<NetReport>, String> {
        let names = self.names(|n| is_json(n) && is_net(n))?;
        let mut items = Vec::new();
        let mut skipped = 0;
        for name in names {
            match self.read(&name).map(|t| parse_net_report(&name, &t)) {
                Some(Ok(r)) => items.push(r),
                _ => skipped += 1,
            }
        }
        Ok(Listing { items, skipped })
    }
}

fn finite(s: &FrameStats) -> bool {
    [s.avg_fps, s.low1_fps, s.low01_fps, s.p99_ms]
        .iter()
        .all(|x| x.is_finite())
}

/// The `yyyyMMdd-HHmmss` at the end of a capture file's stem.
fn stamp_of(file_name: &str) -> Option<String> {
    let stem = file_name
        .strip_suffix(".json")
        .or_else(|| file_name.strip_suffix(".JSON"))?;
    let tail = stem.get(stem.len().checked_sub(STAMP_LEN)?..)?;
    let b = tail.as_bytes();
    let ok = b.len() == STAMP_LEN
        && b[8] == b'-'
        && b.iter()
            .enumerate()
            .all(|(i, c)| i == 8 || c.is_ascii_digit());
    ok.then(|| tail.to_string())
}

/// Parse one capture summary. The error says what was wrong.
pub fn parse_capture(file_name: &str, text: &str) -> Result<CaptureResult, String> {
    let v: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let label = v
        .get("label")
        .and_then(Value::as_str)
        .ok_or("no label")?
        .to_string();
    let game: Game = serde_json::from_value(v.get("game").cloned().ok_or("no game")?)
        .map_err(|e| e.to_string())?;
    let seconds = v
        .get("seconds")
        .and_then(Value::as_u64)
        .and_then(|s| u32::try_from(s).ok())
        .ok_or("no length in seconds")?;
    let stats: FrameStats = serde_json::from_value(v.get("stats").cloned().ok_or("no stats")?)
        .map_err(|e| e.to_string())?;
    if !finite(&stats) {
        return Err("the statistics are not finite numbers".to_string());
    }
    let stamp = stamp_of(file_name).ok_or("the file name has no time stamp")?;
    Ok(CaptureResult {
        file: file_name.to_string(),
        label,
        game,
        stamp,
        seconds,
        stats,
    })
}

/// Parse one network report.
pub fn parse_net_report(file_name: &str, text: &str) -> Result<NetReport, String> {
    let v: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let utc = v
        .get("utc")
        .and_then(Value::as_str)
        .ok_or("no time")?
        .to_string();
    let unix = v.get("unix").and_then(Value::as_i64).unwrap_or(0);
    let gateway = v.get("gateway").and_then(Value::as_str).map(String::from);
    let mut targets = Vec::new();
    for t in v
        .get("targets")
        .and_then(Value::as_array)
        .ok_or("no targets")?
    {
        let target = t
            .get("target")
            .and_then(Value::as_str)
            .ok_or("a target has no name")?
            .to_string();
        let outcome = match t.get("summary") {
            Some(s) if !s.is_null() => Ok(serde_json::from_value::<PingSummary>(s.clone())
                .map_err(|e| format!("a ping summary is unreadable: {e}"))?),
            _ => Err(t
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("no reply")
                .to_string()),
        };
        targets.push(NetTarget { target, outcome });
    }
    let bloat = match v.get("bufferbloat") {
        Some(b) if b.is_object() => Some(
            serde_json::from_value::<BufferbloatResult>(b.clone())
                .map_err(|e| format!("the bufferbloat result is unreadable: {e}"))?,
        ),
        _ => None,
    };
    let bloat_error = v
        .get("bufferbloat_error")
        .and_then(Value::as_str)
        .map(String::from);
    Ok(NetReport {
        file: file_name.to_string(),
        utc,
        unix,
        gateway,
        targets,
        bloat,
        bloat_error,
    })
}

/// `20261112-031500` or `20261112-031500Z` as `2026-11-12 03:15:00 UTC`. Text
/// in any other shape is returned unchanged.
pub fn pretty_stamp(stamp: &str) -> String {
    let s = stamp.strip_suffix('Z').unwrap_or(stamp);
    let b = s.as_bytes();
    let ok = b.len() == STAMP_LEN
        && b[8] == b'-'
        && b.iter()
            .enumerate()
            .all(|(i, c)| i == 8 || c.is_ascii_digit());
    if !ok {
        return stamp.to_string();
    }
    format!(
        "{}-{}-{} {}:{}:{} UTC",
        &s[0..4],
        &s[4..6],
        &s[6..8],
        &s[9..11],
        &s[11..13],
        &s[13..15]
    )
}
