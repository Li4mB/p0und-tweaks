//! Bench harness helpers: PresentMon CSV parsing, safe result file names and
//! the timestamp used in result file names.
//!
//! # Frame-time column
//!
//! PresentMon has renamed its frame-time column between generations, so the
//! parser looks for the first present of, in order, `MsBetweenPresents`
//! (PresentMon 1.x and 2.0 to 2.2) and `FrameTime` (later 2.x). Header
//! matching is case-insensitive (which also covers the old `msBetweenPresents`
//! spelling), ignores surrounding whitespace and a UTF-8 byte order mark.
//! Callers can pass an explicit column name to override the candidates.
//!
//! # CSV dialect
//!
//! One record per line (LF or CRLF), RFC 4180 quoting (`"a,b"`, `""` for a
//! quote). PresentMon never writes a newline inside a field, so records
//! spanning lines are not supported. A malformed row never aborts the parse;
//! it is skipped and counted.
//!
//! # A/B runs
//!
//! [`Runner`] captures one run, [`AbOptions`] says how many; [`run_ab`] (in
//! the `ab` module, re-exported here) drives a baseline set, a tweak switch
//! and a candidate set and stores the verdict.

use crate::compare::MIN_RUNS;
use crate::stats::FrameStats;

pub use crate::ab::{run_ab, EngineSwitch, TweakSwitch};

/// Header names tried, in order, when no explicit column is given.
const FRAME_COLUMN_CANDIDATES: [&str; 2] = ["MsBetweenPresents", "FrameTime"];

/// Longest accepted file stem (see [`is_safe_file_stem`]).
const STEM_MAX: usize = 64;

/// Why a PresentMon CSV could not be used.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BenchError {
    /// The frame-time column is not in the header. The text names what was
    /// looked for.
    #[error("the CSV has no frame-time column (looked for {0})")]
    MissingColumn(String),
    /// The header was fine but no data row held a valid frame time.
    #[error("the CSV has no valid frame rows")]
    Empty,
    /// One run could not be captured or summarised.
    #[error("{0}")]
    Runner(String),
    /// The tweak could not be applied or reverted. The text says what to do
    /// when the tweak may still be on.
    #[error("{0}")]
    Switch(String),
    /// The verdict store could not be read or written.
    #[error("{0}")]
    Store(String),
    /// [`AbOptions`] are out of range.
    #[error("{0}")]
    Options(String),
}

/// Captures one benchmark run of the game, however that is done.
pub trait Runner {
    /// Capture one run named `label` and return its statistics.
    fn run_once(&mut self, label: &str) -> Result<FrameStats, BenchError>;
}

/// How many runs an A/B test takes per set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AbOptions {
    /// Runs kept per set; at least [`crate::compare::MIN_RUNS`].
    pub runs: usize,
    /// Captures discarded at the start of each set (caches and shaders are
    /// cold on the first run).
    pub warmup_runs: usize,
}

impl Default for AbOptions {
    fn default() -> Self {
        AbOptions {
            runs: 3,
            warmup_runs: 1,
        }
    }
}

impl AbOptions {
    /// `Err(BenchError::Options)` when `runs` is below the minimum a verdict
    /// needs.
    pub fn validate(&self) -> Result<(), BenchError> {
        if self.runs < MIN_RUNS {
            return Err(BenchError::Options(format!(
                "{} runs per set is too few; at least {MIN_RUNS} are needed for a verdict",
                self.runs
            )));
        }
        Ok(())
    }
}

/// Frame times from a CSV plus how many data rows were skipped.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedFrames {
    /// Valid frame times in milliseconds, in file order.
    pub frames_ms: Vec<f64>,
    /// Non-blank data rows that gave no frame: short rows and rows whose
    /// frame value is empty, `NA`, non-numeric, non-finite or `<= 0`.
    pub skipped: usize,
}

/// Splits one CSV record into fields (RFC 4180 quoting).
///
/// A quote only opens a quoted section at the start of a field; inside one,
/// `""` is a literal quote. An unterminated quote swallows the rest of the
/// line. Fields are returned verbatim (not trimmed).
fn split_csv_line(line: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut cur = String::new();
    let mut chars = line.chars().peekable();
    let mut in_quotes = false;
    let mut at_field_start = true;
    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    cur.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                cur.push(c);
            }
        } else if c == ',' {
            fields.push(std::mem::take(&mut cur));
            at_field_start = true;
            continue;
        } else if c == '"' && at_field_start {
            in_quotes = true;
        } else {
            cur.push(c);
        }
        at_field_start = false;
    }
    fields.push(cur);
    fields
}

fn clean_name(s: &str) -> &str {
    s.trim_start_matches('\u{feff}').trim()
}

/// Frame times of a PresentMon CSV, using the default column candidates.
/// `Err(Empty)` when no row is valid. See [`parse_frames_with`].
pub fn parse_frames(csv: &str) -> Result<Vec<f64>, BenchError> {
    parse_frames_with(csv, None)
}

/// Frame times from `column` (or the default candidates when `None`).
/// `Err(Empty)` when no row is valid.
pub fn parse_frames_with(csv: &str, column: Option<&str>) -> Result<Vec<f64>, BenchError> {
    let parsed = parse_frames_detailed(csv, column)?;
    if parsed.frames_ms.is_empty() {
        return Err(BenchError::Empty);
    }
    Ok(parsed.frames_ms)
}

/// Like [`parse_frames_with`] but also reports the skipped row count, and
/// returns `Ok` with no frames when the header is fine but no row is valid.
/// An input with no header at all is `Err(Empty)`.
pub fn parse_frames_detailed(csv: &str, column: Option<&str>) -> Result<ParsedFrames, BenchError> {
    let mut lines = csv.lines().filter(|l| !l.trim().is_empty());
    let Some(header_line) = lines.next() else {
        return Err(BenchError::Empty);
    };
    let header: Vec<String> = split_csv_line(header_line)
        .iter()
        .map(|h| clean_name(h).to_lowercase())
        .collect();
    let wanted: Vec<&str> = match column {
        Some(c) => vec![c],
        None => FRAME_COLUMN_CANDIDATES.to_vec(),
    };
    let index = wanted
        .iter()
        .find_map(|w| {
            header
                .iter()
                .position(|h| *h == clean_name(w).to_lowercase())
        })
        .ok_or_else(|| BenchError::MissingColumn(wanted.join(", ")))?;

    let mut frames_ms = Vec::new();
    let mut skipped = 0;
    for line in lines {
        let fields = split_csv_line(line);
        // A row shorter than the header is a truncated write, not data.
        let value = if fields.len() < header.len() {
            None
        } else {
            fields[index].trim().parse::<f64>().ok()
        };
        match value {
            Some(v) if v.is_finite() && v > 0.0 => frames_ms.push(v),
            _ => skipped += 1,
        }
    }
    Ok(ParsedFrames { frames_ms, skipped })
}

/// Header names that contain `Latency` (any case), in header order.
///
/// PresentMon's latency columns are a software estimate; which ones exist
/// depends on the version and on the game, so the bench reports what it found.
pub fn latency_columns(csv_header: &str) -> Vec<String> {
    let first = csv_header.lines().next().unwrap_or_default();
    split_csv_line(first)
        .iter()
        .map(|h| clean_name(h))
        .filter(|h| h.to_lowercase().contains("latency"))
        .map(str::to_string)
        .collect()
}

/// Whether `label` is safe to use as the stem of a result file name on
/// Windows.
///
/// Non-empty, at most 64 characters, only `A-Z a-z 0-9 _ - .`, no leading or
/// trailing dot (so never `.` or `..`), and not a reserved device name
/// (`CON PRN AUX NUL COM1-9 LPT1-9`), also when followed by an extension
/// (`NUL.txt`). That rules out separators, `..` traversal, alternate data
/// streams and names Windows would treat as a device.
pub fn is_safe_file_stem(label: &str) -> bool {
    if label.is_empty() || label.len() > STEM_MAX {
        return false;
    }
    if label.starts_with('.') || label.ends_with('.') {
        return false;
    }
    if !label
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return false;
    }
    // Windows ignores everything after the first dot when matching devices.
    let base = label
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    !is_reserved_device(&base)
}

fn is_reserved_device(upper: &str) -> bool {
    if matches!(upper, "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    let numbered = upper
        .strip_prefix("COM")
        .or_else(|| upper.strip_prefix("LPT"));
    matches!(numbered, Some(d) if d.len() == 1 && matches!(d.as_bytes()[0], b'1'..=b'9'))
}

/// `yyyyMMdd-HHmmss` in UTC for a Unix time in seconds.
///
/// Used in result file names, so it is sortable. UTC rather than local time
/// keeps it pure and independent of the machine's zone settings.
pub fn utc_stamp(unix_secs: u64) -> String {
    let days = (unix_secs / 86_400) as i64;
    let rem = unix_secs % 86_400;
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}{m:02}{d:02}-{:02}{:02}{:02}",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// Proleptic Gregorian date for days since 1970-01-01 (Howard Hinnant's
/// `civil_from_days`).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097); // [0, 146096]
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_stems_accepted() {
        for s in [
            r"ab",
            "pm-check-fortnite",
            "run_1",
            "v1.2.3",
            "A.b-C_d",
            "x.y",
            "console",
            "nulx",
            "com10",
            "lpt0",
            &"a".repeat(64),
        ] {
            assert!(is_safe_file_stem(s), "{s:?} should be accepted");
        }
    }

    #[test]
    fn unsafe_stems_rejected() {
        let long = "a".repeat(65);
        for s in [
            "",
            ".",
            "..",
            "...",
            "a.",
            ".a",
            "a b",
            "a/b",
            r"a\b",
            "a:b",
            "a*",
            "a?",
            "é",
            "a\u{0}",
            "a\n",
            "nul",
            "NUL",
            "Con",
            "prn",
            "AUX",
            "com1",
            "COM9",
            "lpt1",
            "LPT9",
            "NUL.txt",
            "COM1.x",
            "aux.tar.gz",
            long.as_str(),
        ] {
            assert!(!is_safe_file_stem(s), "{s:?} should be rejected");
        }
    }

    #[test]
    fn utc_stamp_known_values() {
        assert_eq!(utc_stamp(0), "19700101-000000");
        assert_eq!(utc_stamp(951_782_400), "20000229-000000"); // leap day
        assert_eq!(utc_stamp(1_709_164_799), "20240228-235959");
        assert_eq!(utc_stamp(1_709_164_800), "20240229-000000");
        assert_eq!(utc_stamp(1_709_251_200), "20240301-000000");
        assert_eq!(utc_stamp(4_102_444_799), "20991231-235959");
        assert_eq!(utc_stamp(1_700_000_000), "20231114-221320");
        // 1900 is not a leap year; 2100 is not either (checked via 2100-03-01).
        assert_eq!(utc_stamp(4_107_542_400), "21000301-000000");
    }
}
