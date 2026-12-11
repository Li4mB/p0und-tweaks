//! Agent IPC protocol: one JSON value per line over the named pipe.
//!
//! Every message is a single line of compact JSON terminated by `\n`. Enums
//! use adjacent tagging (`{"type":"SetVibrance","data":{...}}`) so lines stay
//! readable in logs. Requests arrive from a less trusted process (the UI or
//! CLI), so [`decode_request`] both parses and validates them; some fields
//! end up in file names, which makes path traversal a real concern.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::bench::is_safe_file_stem;
use crate::game::Game;
use crate::session::Profile;

/// Longest accepted line in bytes, excluding the trailing newline.
pub const MAX_LINE_BYTES: usize = 1_048_576;

pub use crate::devmode::DevModeConfig;

/// What this agent can do, so a client can pre-check before it starts a long
/// job. Every flag defaults to `false` (an older agent sends none).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Capabilities {
    /// `ApplyTweakTest` / `RevertTweakTest` are handled (`bench tweak`).
    pub bench_tweak: bool,
    /// `ApplyStandingTweak` / `RevertStandingTweak` are handled.
    pub standing_apply: bool,
    /// The agent can switch the stretched display mode (`ApplyStretch`).
    pub stretch: bool,
    /// The agent can change digital vibrance.
    pub vibrance: bool,
    /// The agent can confine dev processes.
    pub dev_mode: bool,
}

/// What `p0und status` and the dashboard banner say in the polling fallback.
pub const POLLING_FALLBACK_TEXT: &str =
    "polling fallback: idle CPU may exceed the budget; run the elevated agent so ETW starts";

/// Agent state reported by [`Request::Status`]. Fields after
/// `pending_entries` were added later: each has a serde default, so an old
/// agent's reply still decodes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusInfo {
    pub agent_version: String,
    pub active_game: Option<Game>,
    /// Journal entries not yet reverted.
    pub pending_entries: usize,
    /// The agent runs with an administrator token.
    #[serde(default)]
    pub elevated: bool,
    /// Braced interface GUID of the active network adapter, once known.
    #[serde(default)]
    pub adapter_guid: Option<String>,
    /// GUID of the active power scheme, once known.
    #[serde(default)]
    pub active_scheme: Option<String>,
    #[serde(default)]
    pub capabilities: Capabilities,
    /// The tweak currently applied for an A/B test, if any.
    #[serde(default)]
    pub test_tweak: Option<String>,
    /// The game whose stretched display mode is armed, if any.
    #[serde(default)]
    pub armed_stretch: Option<Game>,
    /// The startup hardware report has arrived (tweaks with hardware
    /// requirements are skipped until it has).
    #[serde(default)]
    pub hardware_ready: bool,
    /// Why the startup hardware detection failed, if it did.
    #[serde(default)]
    pub hardware_error: Option<String>,
    /// The last failure the agent kept for the user (a revert-all that left
    /// entries pending); cleared by the next clean revert-all.
    #[serde(default)]
    pub last_error: Option<String>,
    /// How the agent learns about game processes: `"etw"` (event session,
    /// near-zero idle cost) or `"polling"` (the fallback when the ETW
    /// session cannot start, for example a non-elevated agent). Empty from an
    /// older agent.
    #[serde(default)]
    pub idle_mode: String,
    /// True in the polling fallback: idle CPU may exceed the budget.
    #[serde(default)]
    pub idle_over_budget: bool,
    /// Ids of the tweaks that are applied right now (pending journal
    /// entries), sorted and without duplicates. Empty from an older agent.
    #[serde(default)]
    pub active_tweaks: Vec<String>,
    /// The games the user added, by number.
    #[serde(default)]
    pub added_games: Vec<crate::games::CustomGame>,
}

/// A benchmark run request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BenchSpec {
    pub game: Game,
    /// Used in result file names; see [`Request::validate`].
    pub label: String,
    pub seconds: u32,
}

/// UI/CLI to agent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data")]
pub enum Request {
    Status,
    RevertAll,
    SetVibrance {
        game: Game,
        percent: u8,
    },
    PreviewVibrance {
        percent: u8,
    },
    SetProfile(Profile),
    ApplyStretch {
        game: Game,
        preset: String,
    },
    /// Apply a tweak for an A/B test (short: the caller runs the long
    /// captures itself). Reverted by [`Request::RevertTweakTest`].
    ApplyTweakTest {
        tweak_id: String,
        game: Game,
    },
    /// Revert the tweak applied by [`Request::ApplyTweakTest`].
    RevertTweakTest {
        tweak_id: String,
    },
    StartBench(BenchSpec),
    GetDevMode,
    SetDevMode(DevModeConfig),
    /// Apply a Standing (or restart-needing) catalogue tweak once, on the
    /// user's explicit request. Refused while a game is active.
    ApplyStandingTweak {
        tweak_id: String,
    },
    /// Undo [`Request::ApplyStandingTweak`].
    RevertStandingTweak {
        tweak_id: String,
    },
    /// Apply the tweaks in `game`'s saved profile now instead of waiting for
    /// the game to start. They are per-session entries: they revert when the
    /// game exits, on `RevertAll`, or when the agent restarts.
    ApplyProfileNow {
        game: Game,
    },
    /// Switch `game`'s stretched display mode off now (native resolution and
    /// scaling come back) and forget the saved stretch choice so it does not
    /// arm again. Refused while the game runs.
    RestoreNative {
        game: Game,
    },
    /// Add a game by its program. `path` is only ever compared by file name
    /// against the process list: the agent never opens or runs it. Answers
    /// with the new entry (`Response::Json` of a `CustomGame`).
    AddGame {
        name: String,
        path: String,
    },
    /// Take an added game off the list. Refused while that game is open.
    RemoveGame {
        game: Game,
    },
}

/// Agent to UI/CLI.
// One answer exists per request and is never kept in bulk, so the size of
// the status variant costs nothing worth boxing it for.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data")]
pub enum Response {
    Ok,
    Error(String),
    Status(StatusInfo),
    Json(serde_json::Value),
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum IpcError {
    #[error("line of {0} bytes exceeds the {MAX_LINE_BYTES}-byte limit")]
    TooLong(usize),
    #[error("malformed message: {0}")]
    Malformed(String),
    #[error("invalid request: {0}")]
    Invalid(String),
}

/// Compact JSON for one line, without the trailing newline.
///
/// Never contains a raw newline: JSON escapes control characters inside
/// strings and compact output has no layout whitespace. Serialisation of the
/// protocol types cannot fail (all map keys are strings); should some other
/// `T` fail, the result is an encoded [`Response::Error`] rather than a panic.
pub fn encode<T: Serialize>(v: &T) -> String {
    serde_json::to_string(v).unwrap_or_else(|e| {
        serde_json::to_string(&Response::Error(format!("encode failed: {e}")))
            .unwrap_or_else(|_| r#"{"type":"Error","data":"encode failed"}"#.to_string())
    })
}

/// Parse one line. One trailing `\n` or `\r\n` is stripped first; the
/// length limit is checked before any parsing. Empty, malformed or trailing
/// garbage is [`IpcError::Malformed`]. Never panics.
pub fn decode<T: DeserializeOwned>(line: &str) -> Result<T, IpcError> {
    let line = line.strip_suffix('\n').unwrap_or(line);
    let line = line.strip_suffix('\r').unwrap_or(line);
    if line.len() > MAX_LINE_BYTES {
        return Err(IpcError::TooLong(line.len()));
    }
    serde_json::from_str(line).map_err(|e| IpcError::Malformed(e.to_string()))
}

/// [`decode`] then [`Request::validate`]. Use this for every line the agent
/// receives.
pub fn decode_request(line: &str) -> Result<Request, IpcError> {
    let r: Request = decode(line)?;
    r.validate()?;
    Ok(r)
}

const PRESET_MAX: usize = 64;
const TWEAK_ID_MAX: usize = 128;
const BENCH_SECONDS: std::ops::RangeInclusive<u32> = 10..=600;

/// Non-empty, at most `max` bytes, only ASCII alphanumerics, `_`, `-` and,
/// if `dot`, `.`.
fn check_name(what: &str, s: &str, max: usize, dot: bool) -> Result<(), IpcError> {
    if s.is_empty() {
        return Err(IpcError::Invalid(format!("{what} is empty")));
    }
    if s.len() > max {
        return Err(IpcError::Invalid(format!(
            "{what} is {} bytes; at most {max} allowed",
            s.len()
        )));
    }
    let ok = s
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || (dot && b == b'.'));
    if !ok {
        let allowed = if dot {
            "A-Z a-z 0-9 _ - ."
        } else {
            "A-Z a-z 0-9 _ -"
        };
        return Err(IpcError::Invalid(format!(
            "{what} {s:?} has characters outside {allowed}"
        )));
    }
    Ok(())
}

/// Bench labels become result file names, so they must be safe Windows file
/// stems; see [`is_safe_file_stem`].
fn check_label(s: &str) -> Result<(), IpcError> {
    if is_safe_file_stem(s) {
        Ok(())
    } else {
        Err(IpcError::Invalid(format!(
            "bench label {s:?} is not a safe file name: use 1 to 64 characters of \
             A-Z a-z 0-9 _ - . with no leading or trailing dot and no Windows \
             device name such as NUL or COM1"
        )))
    }
}

fn check_percent(p: u8) -> Result<(), IpcError> {
    if p > 100 {
        return Err(IpcError::Invalid(format!("vibrance {p}% is over 100")));
    }
    Ok(())
}

fn check_preset(s: &str) -> Result<(), IpcError> {
    check_name("stretch preset", s, PRESET_MAX, false)
}

fn check_tweak_id(s: &str) -> Result<(), IpcError> {
    check_name("tweak id", s, TWEAK_ID_MAX, true)
}

impl Request {
    /// Reject values the agent must never act on. Bench labels and preset
    /// names end up in file names, so they are limited to a safe character
    /// set and can never be `.`, `..`, contain a separator or name a Windows
    /// device.
    pub fn validate(&self) -> Result<(), IpcError> {
        match self {
            Request::SetVibrance { percent, .. } | Request::PreviewVibrance { percent } => {
                check_percent(*percent)
            }
            Request::ApplyStretch { preset, .. } => check_preset(preset),
            Request::ApplyTweakTest { tweak_id, .. }
            | Request::RevertTweakTest { tweak_id }
            | Request::ApplyStandingTweak { tweak_id }
            | Request::RevertStandingTweak { tweak_id } => check_tweak_id(tweak_id),
            Request::StartBench(spec) => {
                check_label(&spec.label)?;
                if !BENCH_SECONDS.contains(&spec.seconds) {
                    return Err(IpcError::Invalid(format!(
                        "bench length {} s is outside {}..={}",
                        spec.seconds,
                        BENCH_SECONDS.start(),
                        BENCH_SECONDS.end()
                    )));
                }
                Ok(())
            }
            Request::SetProfile(p) => {
                for id in &p.tweak_ids {
                    check_tweak_id(id)?;
                }
                if let Some(v) = p.vibrance_percent {
                    check_percent(v)?;
                }
                if let Some(s) = &p.stretch {
                    check_preset(s)?;
                }
                Ok(())
            }
            Request::SetDevMode(cfg) => cfg.validate().map_err(IpcError::Invalid),
            Request::AddGame { name, path } => {
                crate::games::check_name(name).map_err(IpcError::Invalid)?;
                crate::games::check_path(path).map_err(IpcError::Invalid)?;
                Ok(())
            }
            Request::RemoveGame { game } => match game {
                Game::Custom(_) => Ok(()),
                _ => Err(IpcError::Invalid(format!(
                    "{} is built in and cannot be removed",
                    game.id()
                ))),
            },
            Request::Status
            | Request::RevertAll
            | Request::GetDevMode
            | Request::ApplyProfileNow { .. }
            | Request::RestoreNative { .. } => Ok(()),
        }
    }
}
