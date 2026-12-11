//! Per-game setting presets, each tagged with the game version it was
//! verified on.
//!
//! A preset is one *alternative* the bench harness can A/B test ("Performance
//! mode vs DX12", "Reflex On vs On + Boost"): a small set of keys written to
//! the game's own config file. Nothing is applied by default. Game menus and
//! patches change often, so a preset records the game version and date it was
//! verified on and [`freshness`] says whether the installed version still
//! matches.
//!
//! Only keys that (a) exist in the real local config files and (b) the in-game
//! menu also writes are allowed; see [`allowed_keys`]. [`preset_edit`] refuses
//! everything else, then writes through [`crate::ini::ini_set`], so every
//! other byte of the file (line endings, BOM, comments, unrelated keys) stays
//! as it was. Writing the file itself, with its backup and the game-closed
//! guard, is [`crate::gamecfg::write_when_closed`]'s job.
//!
//! What the dev PC showed (read-only inspection on 2026-11-12, Fortnite build
//! 43.00):
//!
//! - Fortnite's rendering mode lives in `[D3DRHIPreference]`. The game log
//!   reports `PreferredFeatureLevel: es31` as "RHI D3D12 with Feature Level
//!   ES3_1" (Performance mode) and says `PreferredRHI` is ignored, so only
//!   `PreferredFeatureLevel` is allowed.
//! - Reflex is `LatencyTweak2`; the log prints "Reflex Low Latency mode:
//!   On+Boost" for the file value `2`.
//! - `FrameRateLimit` (Fortnite section) and `sg.ViewDistanceQuality`
//!   (`[ScalabilityGroups]`) are menu options.
//! - Valorant: its `GameUserSettings.ini` holds no Reflex, raw-input-buffer or
//!   multithreaded-rendering key and `RiotUserSettings.ini` holds none of the
//!   video options, so those presets are dropped. `FrameRateLimit` exists in
//!   Valorant's file but no source confirms it is what the menu writes, so it
//!   is dropped too. [`allowed_keys`] for Valorant is empty.

use serde::Serialize;
use thiserror::Error;

use crate::game::Game;
use crate::gamecfg::FORTNITE_SECTION;
use crate::ini::{ini_set, validate_ini_parts};
use crate::tweak::Evidence;

/// Section holding Fortnite's rendering-mode keys.
pub const D3D_SECTION: &str = "D3DRHIPreference";
/// Section holding the scalability (quality) groups.
pub const SCALABILITY_SECTION: &str = "ScalabilityGroups";

/// In a preset option value: replaced by the number given to
/// [`preset_with_value`]. [`preset_edit`] refuses a value that still has it.
pub const VALUE_PLACEHOLDER: &str = "{value}";

const FRAME_CAP_KEY: &str = "FrameRateLimit";
const VIEW_DISTANCE_KEY: &str = "sg.ViewDistanceQuality";
const FEATURE_LEVEL_KEY: &str = "PreferredFeatureLevel";
const REFLEX_KEY: &str = "LatencyTweak2";

const FORTNITE_KEYS: [&str; 4] = [
    FEATURE_LEVEL_KEY,
    REFLEX_KEY,
    FRAME_CAP_KEY,
    VIEW_DISTANCE_KEY,
];

/// Frame caps: 0 (uncapped) or 30..=1000.
const FRAME_CAP_MIN: u32 = 30;
const FRAME_CAP_MAX: u32 = 1000;
/// `sg.ViewDistanceQuality`: Near, Medium, Far, Epic.
const VIEW_DISTANCE_MAX: u32 = 3;

/// Which of a game's config files a preset edits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
pub enum PresetFile {
    GameUserSettings,
    RiotUserSettings,
}

/// Whether a preset's verification still matches the installed game.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
pub enum Freshness {
    /// Verified on exactly the installed version.
    Current,
    /// Verified on a different version: the key or its meaning may have moved.
    Stale,
    /// Never verified, or the installed version is unknown.
    Unverified,
}

/// One alternative setting set for one game.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GamePreset {
    pub game: Game,
    pub id: &'static str,
    pub title: &'static str,
    /// Key/value pairs, written in order. A value may be [`VALUE_PLACEHOLDER`].
    pub options: Vec<(String, String)>,
    /// Game version the options were verified on, if they were.
    pub verified_version: Option<String>,
    /// `YYYY-MM-DD` of that verification.
    pub verified_on: Option<String>,
    pub evidence: Evidence,
    /// The config file the options belong to.
    pub file: PresetFile,
    /// The ini section every option is written to.
    pub section: &'static str,
    /// Caveats shown next to the preset (empty if none).
    pub note: &'static str,
}

/// Why a preset was refused or could not be built.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PresetError {
    #[error("key {0:?} is not on the allow-list for this game")]
    KeyNotAllowed(String),
    #[error("key {key:?} belongs in section {expected:?}, not {found:?}")]
    WrongSection {
        key: String,
        expected: &'static str,
        found: &'static str,
    },
    #[error("this preset's keys live in GameUserSettings.ini, not the file it names")]
    WrongFile,
    #[error("option {0:?} still has an unresolved value")]
    UnresolvedValue(String),
    #[error("invalid ini text: {0}")]
    InvalidIni(String),
    #[error("preset has no options")]
    Empty,
    #[error("value {value:?} is not valid for key {key:?}")]
    InvalidValue { key: String, value: String },
    #[error("unknown preset {0:?}")]
    UnknownPreset(String),
    #[error("preset {0:?} takes no value")]
    NoValueSlot(String),
    #[error("{what} {value} is outside {allowed}")]
    ValueOutOfRange {
        what: &'static str,
        value: u32,
        allowed: &'static str,
    },
}

fn opts(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// A Fortnite preset; the verification fields are filled in by the caller.
fn fortnite(
    id: &'static str,
    title: &'static str,
    section: &'static str,
    options: &[(&str, &str)],
    note: &'static str,
) -> GamePreset {
    GamePreset {
        game: Game::Fortnite,
        id,
        title,
        options: opts(options),
        verified_version: None,
        verified_on: None,
        evidence: Evidence::Plausible,
        file: PresetFile::GameUserSettings,
        section,
        note,
    }
}

/// Every preset. None is applied by default.
pub fn all() -> Vec<GamePreset> {
    vec![
        fortnite(
            "fortnite_performance_mode",
            "Fortnite: Performance mode (ES3.1 renderer)",
            D3D_SECTION,
            &[(FEATURE_LEVEL_KEY, "es31")],
            "Rendering mode is read at start-up, so it needs a game restart. Seen (not exercised by this app) on build 43.00: the file value es31 matches the game log's \"Feature Level ES3_1\". PreferredRHI is left alone because the game ignores it.",
        ),
        fortnite(
            "fortnite_dx12",
            "Fortnite: DirectX 12 (SM6)",
            D3D_SECTION,
            &[(FEATURE_LEVEL_KEY, "sm6")],
            "The value sm6 comes from Epic's documented launch option (-d3d12 -sm6); it has not been seen in the file on this PC yet. Needs a game restart.",
        ),
        fortnite(
            "fortnite_reflex_on",
            "Fortnite: NVIDIA Reflex On",
            FORTNITE_SECTION,
            &[(REFLEX_KEY, "1")],
            "Sources disagree on Reflex: the value 1 for On comes from community guides only and has not been seen in the game log.",
        ),
        fortnite(
            "fortnite_reflex_on_boost",
            "Fortnite: NVIDIA Reflex On + Boost",
            FORTNITE_SECTION,
            &[(REFLEX_KEY, "2")],
            "Sources disagree on whether Boost helps or hurts frame pacing; measure it. The value 2 was seen as On+Boost in the game log on build 43.00 (not exercised by this app).",
        ),
        fortnite(
            "fortnite_frame_cap",
            "Fortnite: frame rate cap",
            FORTNITE_SECTION,
            &[(FRAME_CAP_KEY, VALUE_PLACEHOLDER)],
            "Give the cap with preset_with_value: 0 for uncapped, or 30 to 1000.",
        ),
        fortnite(
            "fortnite_view_distance",
            "Fortnite: view distance",
            SCALABILITY_SECTION,
            &[(VIEW_DISTANCE_KEY, VALUE_PLACEHOLDER)],
            "Give the level with preset_with_value: 0 Near, 1 Medium, 2 Far, 3 Epic.",
        ),
    ]
}

/// The presets for one game.
pub fn for_game(game: Game) -> Vec<GamePreset> {
    all().into_iter().filter(|p| p.game == game).collect()
}

/// The preset with this id.
pub fn find(id: &str) -> Option<GamePreset> {
    all().into_iter().find(|p| p.id == id)
}

/// Keys a preset may write for `game`. Every one exists in the dev PC's real
/// config file and is also written by the in-game menu (see the module docs).
pub fn allowed_keys(game: Game) -> &'static [&'static str] {
    match game {
        Game::Fortnite => &FORTNITE_KEYS,
        Game::Valorant | Game::Custom(_) => &[],
    }
}

/// The section an allowed key must be written to.
fn expected_section(key: &str) -> &'static str {
    match key {
        FEATURE_LEVEL_KEY => D3D_SECTION,
        VIEW_DISTANCE_KEY => SCALABILITY_SECTION,
        _ => FORTNITE_SECTION,
    }
}

fn normalise(v: &str) -> String {
    v.trim().to_lowercase()
}

/// Compare the version `p` was verified on with the installed one (trimmed,
/// case-insensitive). No verification, or an empty installed version, is
/// [`Freshness::Unverified`].
pub fn freshness(p: &GamePreset, installed: &str) -> Freshness {
    let installed = normalise(installed);
    let verified = p.verified_version.as_deref().map(normalise);
    match verified {
        Some(v) if !v.is_empty() && !installed.is_empty() => {
            if v == installed {
                Freshness::Current
            } else {
                Freshness::Stale
            }
        }
        _ => Freshness::Unverified,
    }
}

/// The text a placeholder becomes for `key`, after checking the bounds.
fn resolve_value(key: &str, v: u32) -> Result<String, PresetError> {
    match key {
        FRAME_CAP_KEY => {
            if v == 0 || (FRAME_CAP_MIN..=FRAME_CAP_MAX).contains(&v) {
                Ok(format!("{v}.000000"))
            } else {
                Err(PresetError::ValueOutOfRange {
                    what: "frame cap",
                    value: v,
                    allowed: "0 or 30..=1000",
                })
            }
        }
        VIEW_DISTANCE_KEY => {
            if v <= VIEW_DISTANCE_MAX {
                Ok(v.to_string())
            } else {
                Err(PresetError::ValueOutOfRange {
                    what: "view distance",
                    value: v,
                    allowed: "0..=3",
                })
            }
        }
        other => Err(PresetError::NoValueSlot(other.to_string())),
    }
}

/// The preset `id` with its value placeholder filled in: a frame cap (0 or
/// 30..=1000, written as `144.000000`) or a view distance (0..=3).
pub fn preset_with_value(id: &str, value: u32) -> Result<GamePreset, PresetError> {
    let mut p = find(id).ok_or_else(|| PresetError::UnknownPreset(id.to_string()))?;
    if !p.options.iter().any(|(_, v)| v == VALUE_PLACEHOLDER) {
        return Err(PresetError::NoValueSlot(id.to_string()));
    }
    for (k, v) in &mut p.options {
        if v == VALUE_PLACEHOLDER {
            *v = resolve_value(k, value)?;
        }
    }
    Ok(p)
}

/// True if `v` is an allowed value for `key`. Defence in depth: presets built
/// by this module always pass, a hand-built one must too.
fn value_in_domain(key: &str, v: &str) -> bool {
    let digits = |t: &str| !t.is_empty() && t.len() <= 6 && t.bytes().all(|b| b.is_ascii_digit());
    match key {
        FEATURE_LEVEL_KEY => matches!(v, "es31" | "sm6"),
        REFLEX_KEY => matches!(v, "0" | "1" | "2"),
        VIEW_DISTANCE_KEY => matches!(v, "0" | "1" | "2" | "3"),
        // The game's own spelling is `144.000000`: digits, then optionally a
        // point and zeros only. The whole number must be 0 or 30..=1000.
        FRAME_CAP_KEY => {
            let (whole, frac) = v.split_once('.').map_or((v, None), |(w, f)| (w, Some(f)));
            digits(whole)
                && frac.is_none_or(|f| !f.is_empty() && f.bytes().all(|b| b == b'0'))
                && whole
                    .parse::<u32>()
                    .is_ok_and(|n| n == 0 || (FRAME_CAP_MIN..=FRAME_CAP_MAX).contains(&n))
        }
        _ => false,
    }
}

/// Apply `p`'s options to the config text `text`.
///
/// Every option is checked first (allow-list, file, section, no unresolved
/// value, safe ini text); on any refusal nothing is applied. Existing keys
/// keep their spelling and spacing, missing keys are added to the preset's
/// section (which is created at the end if absent), and every other byte is
/// left alone. Applying the same preset twice gives the same text.
pub fn preset_edit(text: &str, p: &GamePreset) -> Result<String, PresetError> {
    if p.options.is_empty() {
        return Err(PresetError::Empty);
    }
    let allowed = allowed_keys(p.game);
    for (k, v) in &p.options {
        if !allowed.contains(&k.as_str()) {
            return Err(PresetError::KeyNotAllowed(k.clone()));
        }
        if p.file != PresetFile::GameUserSettings {
            return Err(PresetError::WrongFile);
        }
        let expected = expected_section(k);
        if p.section != expected {
            return Err(PresetError::WrongSection {
                key: k.clone(),
                expected,
                found: p.section,
            });
        }
        if v.contains(VALUE_PLACEHOLDER) {
            return Err(PresetError::UnresolvedValue(k.clone()));
        }
        validate_ini_parts(p.section, k, v).map_err(PresetError::InvalidIni)?;
        if !value_in_domain(k, v) {
            return Err(PresetError::InvalidValue {
                key: k.clone(),
                value: v.clone(),
            });
        }
    }
    let mut out = text.to_string();
    for (k, v) in &p.options {
        out = ini_set(&out, p.section, k, v);
    }
    Ok(out)
}
