//! NVIDIA driver profile data: the settings table, profile naming and the
//! journal key.
//!
//! The driver keeps per-application settings in its DRS database (what the
//! NVIDIA Control Panel and NVIDIA Profile Inspector edit). A profile there is
//! a named set of settings plus the executable FILE NAMES it applies to, and
//! the driver allows one profile per executable. NVIDIA ships profiles named
//! after both games, so the TARGET profile of a game is:
//!
//! 1. the profile that already OWNS the game's executable file name (found
//!    with `NvAPI_DRS_FindApplicationByName`), built-in or ours; or, if none
//!    does,
//! 2. our own profile `p0und-<game>`, created and bound to the executable.
//!
//! Absolute guardrails (enforced here and again in the Windows backend): the
//! base and global profiles are never a target; only the settings of
//! [`NV_SETTINGS`] and [`NV_LOW_LATENCY`] are ever written, each journalled
//! per setting; a built-in profile is never created, unbound or deleted;
//! nothing touches a game process (the binding is a database row). This
//! module is pure data; the Windows backend is `p0und_win::nvdrs` /
//! `nvdrsstate`.
//!
//! # Journal model
//!
//! Every setting is one [`StateKey::NvDrs`] `{ profile, setting: <id> }` where
//! `profile` is the ACTUAL target profile name and the value is the decimal
//! `u32` the driver stores. "Absent" means the profile has no USER value for
//! the setting: it does not set it, or the value is a predefined or default
//! one (the backend reads those back as absent, never as a number). Reverting
//! an absent original deletes the setting, which in the driver also puts a
//! predefined profile's own predefined value back
//! (`NvAPI_DRS_DeleteProfileSetting`: "deletes a setting or sets it back to
//! predefined value"). A user value is restored by setting it again.
//!
//! The pseudo-setting [`PROFILE_MARKER`] (id 0) exists ONLY for our own
//! `p0und-<game>` profile (the key constructor refuses it for any other) and
//! stands for "the profile exists and is bound to the game's executable". It
//! is the FIRST key of a tweak whose target is our own profile, so:
//!
//! - apply: the marker's original is read first (`None` when we are about to
//!   create the profile), journalled, then written (`"1"` = create the profile
//!   and the binding if missing); the settings follow;
//! - revert (newest first): the settings are deleted/restored, then the
//!   marker's original is restored. `None` removes the binding and the
//!   profile, and only because we created it; if the profile already existed
//!   the original is `"1"` and the revert leaves it alone;
//! - crash: the journal holds the marker entry, so recovery deletes a profile
//!   that was created and never cleaned up.
//!
//! A tweak whose target is a built-in profile has no marker: that profile is
//! never created, unbound or deleted.
//!
//! Two tweaks of one game share the marker key on purpose (it is idempotent);
//! they never share a setting key without declaring a conflict.
//!
//! # Provenance of the setting ids
//!
//! Every id below was read from NVIDIA's open-source `NvApiDriverSettings.h`
//! (<https://github.com/NVIDIA/nvapi>, file `NvApiDriverSettings.h`, commit
//! `51e5aae4bc40c3ccd3fb7d4dfd94256e7bfc496e`) on 2026-11-12, together with
//! the value constants quoted in each entry. The DRS function ids are cited in
//! `p0und_win::nvdrs`.

use serde::{Deserialize, Serialize};

use crate::game::Game;
use crate::state::StateKey;
use crate::tweak::Evidence;

/// The pseudo-setting id that stands for "the profile exists" (see the module
/// docs). No driver setting has id 0.
pub const PROFILE_MARKER: u32 = 0;

/// Every profile we create starts with this.
pub const PROFILE_PREFIX: &str = "p0und-";

/// How many `nvdrs-<timestamp>.nvdrs` backups are kept.
pub const BACKUPS_KEPT: usize = 5;

/// `FRL_FPS_MAX` in `NvApiDriverSettings.h`: the largest frame limit value.
pub const FRL_FPS_MAX: u32 = 0x3ff;

/// How a setting's value is chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NvValue {
    /// Always this value.
    Fixed(u32),
    /// The per-game frame cap from [`NvProfileConfig::frame_cap`].
    FrameCap,
}

/// One driver setting we can write.
#[derive(Debug, Clone, Copy)]
pub struct NvSetting {
    /// Stable short name, used in tweak ids.
    pub slug: &'static str,
    /// Label shown to the user (the NVIDIA Control Panel wording).
    pub label: &'static str,
    /// The setting id (`..._ID` in `NvApiDriverSettings.h`).
    pub id: u32,
    /// The header constant that names the id.
    pub header_name: &'static str,
    pub value: NvValue,
    /// What the value means, quoting the header's constant.
    pub value_note: &'static str,
    pub evidence: Evidence,
    /// True if the whole-profile tweak includes it. Only settings that are
    /// not Folklore are.
    pub in_default_profile: bool,
    /// Header citation plus the honest status of the claim.
    pub citation: &'static str,
}

impl NvSetting {
    /// The value to write, or `None` when nothing is to be written (a frame
    /// cap of 0 means "no limit": the setting is left unset).
    pub fn value_for(&self, cfg: &NvProfileConfig) -> Option<u32> {
        match self.value {
            NvValue::Fixed(v) => Some(v),
            NvValue::FrameCap => (cfg.frame_cap > 0).then_some(cfg.frame_cap),
        }
    }
}

/// The five settings of the profile, in write order.
pub static NV_SETTINGS: [NvSetting; 5] = [
    NvSetting {
        slug: "power_management_mode",
        label: "Power management mode",
        id: 0x1057_EB71,
        header_name: "PREFERRED_PSTATE_ID",
        value: NvValue::Fixed(1),
        value_note: "1 = PREFERRED_PSTATE_PREFER_MAX (prefer maximum performance); the header's default is 5 (PREFERRED_PSTATE_OPTIMAL_POWER)",
        evidence: Evidence::Plausible,
        in_default_profile: true,
        citation: "NvApiDriverSettings.h, github.com/NVIDIA/nvapi (commit 51e5aae4bc40c3ccd3fb7d4dfd94256e7bfc496e): PREFERRED_PSTATE_ID = 0x1057EB71, string \"Power management mode\"; value PREFERRED_PSTATE_PREFER_MAX = 1. Keeping the GPU at its highest clocks while the game runs can cut clock-up delays, but the gain is unproven here: the bench harness decides. Costs power while the game runs.",
    },
    NvSetting {
        slug: "max_frame_rate",
        label: "Max frame rate",
        id: 0x1083_5002,
        header_name: "FRL_FPS_ID",
        value: NvValue::FrameCap,
        value_note: "frames per second; 0 = FRL_FPS_DISABLED; the header's maximum is FRL_FPS_MAX = 0x3ff (1023)",
        evidence: Evidence::Plausible,
        in_default_profile: true,
        citation: "NvApiDriverSettings.h, github.com/NVIDIA/nvapi (commit 51e5aae4bc40c3ccd3fb7d4dfd94256e7bfc496e): FRL_FPS_ID = 0x10835002, string \"Frame Rate Limiter\"; FRL_FPS_DISABLED = 0, FRL_FPS_MAX = 0x3ff. The value is the per-game cap from the profile config. A cap just under the monitor's refresh rate is a common latency and pacing choice; whether it helps on this PC is unproven.",
    },
    NvSetting {
        slug: "shader_cache_size",
        label: "Shader cache size",
        id: 0x00AC_8497,
        header_name: "PS_SHADERDISKCACHE_MAX_SIZE_ID",
        value: NvValue::Fixed(0xFFFF_FFFF),
        value_note: "0xFFFFFFFF = PS_SHADERDISKCACHE_MAX_SIZE_MAX; the header's default is 0x4000 and it does not state the unit",
        evidence: Evidence::Plausible,
        in_default_profile: true,
        citation: "NvApiDriverSettings.h, github.com/NVIDIA/nvapi (commit 51e5aae4bc40c3ccd3fb7d4dfd94256e7bfc496e): PS_SHADERDISKCACHE_MAX_SIZE_ID = 0x00AC8497, string \"Shader disk cache maximum size\"; PS_SHADERDISKCACHE_MAX_SIZE_MAX = 0xffffffff. A larger cache can keep compiled shaders from being rebuilt (less stutter after the first run); the effect on these games is unproven.",
    },
    NvSetting {
        slug: "threaded_optimization",
        label: "Threaded optimization",
        id: 0x20C1_221E,
        header_name: "OGL_THREAD_CONTROL_ID",
        value: NvValue::Fixed(1),
        value_note: "1 = OGL_THREAD_CONTROL_ENABLE",
        evidence: Evidence::Folklore,
        in_default_profile: false,
        citation: "NvApiDriverSettings.h, github.com/NVIDIA/nvapi (commit 51e5aae4bc40c3ccd3fb7d4dfd94256e7bfc496e): OGL_THREAD_CONTROL_ID = 0x20C1221E, string \"Threaded optimization\"; OGL_THREAD_CONTROL_ENABLE = 1. The header names it for OpenGL (OGL_), and both games use Direct3D, so any gain is unproven.",
    },
    NvSetting {
        slug: "texture_filtering_quality",
        label: "Texture filtering quality",
        id: 0x00CE_2691,
        header_name: "QUALITY_ENHANCEMENTS_ID",
        value: NvValue::Fixed(20),
        value_note: "20 (0x14) = QUALITY_ENHANCEMENTS_HIGHPERFORMANCE; the header's default is QUALITY_ENHANCEMENTS_QUALITY = 0",
        evidence: Evidence::Folklore,
        in_default_profile: false,
        citation: "NvApiDriverSettings.h, github.com/NVIDIA/nvapi (commit 51e5aae4bc40c3ccd3fb7d4dfd94256e7bfc496e): QUALITY_ENHANCEMENTS_ID = 0x00CE2691, string \"Texture filtering - Quality\"; QUALITY_ENHANCEMENTS_HIGHPERFORMANCE = 0x14. Trades some texture filtering quality for speed; on a modern GPU the speed gain is unproven and may be nil.",
    },
];

/// The pre-rendered frames limit, catalogued as Folklore and left out of the
/// default profile.
pub static NV_LOW_LATENCY: NvSetting = NvSetting {
    slug: "low_latency_mode",
    label: "Low latency mode (maximum pre-rendered frames)",
    id: 0x007B_A09E,
    header_name: "PRERENDERLIMIT_ID",
    value: NvValue::Fixed(1),
    value_note: "1 = at most one pre-rendered frame; 0 = PRERENDERLIMIT_APP_CONTROLLED, the default",
    evidence: Evidence::Folklore,
    in_default_profile: false,
    citation: "NvApiDriverSettings.h, github.com/NVIDIA/nvapi (commit 51e5aae4bc40c3ccd3fb7d4dfd94256e7bfc496e): PRERENDERLIMIT_ID = 0x007BA09E, string \"Maximum pre-rendered frames\"; PRERENDERLIMIT_MAX = 0xff, PRERENDERLIMIT_APP_CONTROLLED = 0. The header has no setting named low latency; this is the one behind that control. Games that use NVIDIA Reflex manage their own render queue, so Reflex is expected to override it; any gain is unproven.",
};

/// All six settings: [`NV_SETTINGS`] then [`NV_LOW_LATENCY`].
pub fn all_settings() -> impl Iterator<Item = &'static NvSetting> {
    NV_SETTINGS.iter().chain(std::iter::once(&NV_LOW_LATENCY))
}

/// The setting with this id.
pub fn setting_by_id(id: u32) -> Option<&'static NvSetting> {
    all_settings().find(|s| s.id == id)
}

/// Per-game choices the user can make. Stored by the app next to the game
/// profile; `Default` is "no frame cap, no low latency".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct NvProfileConfig {
    /// Frame cap in frames per second; 0 = no cap (nothing is written).
    pub frame_cap: u32,
    /// Add the Folklore pre-rendered-frames limit to the whole-profile tweak.
    pub include_low_latency: bool,
}

impl NvProfileConfig {
    /// `Err` with a message when `frame_cap` is above the header's maximum.
    pub fn validate(&self) -> Result<(), String> {
        if self.frame_cap > FRL_FPS_MAX {
            return Err(format!(
                "frame_cap {} is above the driver maximum {FRL_FPS_MAX}",
                self.frame_cap
            ));
        }
        Ok(())
    }

    /// `(setting id, value)` pairs the whole-profile tweak writes, in table
    /// order: the default-profile settings that have a value, then the low
    /// latency limit when asked.
    pub fn profile_settings(&self) -> Vec<(u32, u32)> {
        let mut v: Vec<(u32, u32)> = NV_SETTINGS
            .iter()
            .filter(|s| s.in_default_profile)
            .filter_map(|s| s.value_for(self).map(|val| (s.id, val)))
            .collect();
        if self.include_low_latency {
            if let Some(val) = NV_LOW_LATENCY.value_for(self) {
                v.push((NV_LOW_LATENCY.id, val));
            }
        }
        v
    }
}

/// The name of the driver profile we own for `game`: `p0und-fortnite`,
/// `p0und-valorant`.
pub fn profile_name(game: Game) -> String {
    format!("{PROFILE_PREFIX}{}", game.id())
}

/// The game whose profile is called `name` (exact match, case-sensitive).
pub fn game_of_profile(name: &str) -> Option<Game> {
    [Game::Fortnite, Game::Valorant]
        .into_iter()
        .find(|g| profile_name(*g) == name)
}

/// True only for `p0und-fortnite` and `p0und-valorant`. NVIDIA's own profile
/// names ("Base Profile", game names, ...) can never match.
pub fn is_our_profile(name: &str) -> bool {
    game_of_profile(name).is_some()
}

/// The executable FILE NAME the profile `name` is bound to, if it is one of
/// ours.
pub fn exe_for_profile(name: &str) -> Option<String> {
    game_of_profile(name).map(|g| g.process_image())
}

/// Longest profile name the driver takes: `NvAPI_UnicodeString` is 2048
/// UTF-16 units including the terminating NUL.
pub const MAX_PROFILE_NAME_UNITS: usize = 2047;

/// Names that are never a target: the base profile and the global profile
/// (case-insensitive, trimmed). The backend additionally resolves the real
/// base and global profile names from the driver and refuses those.
pub fn is_reserved_profile_name(name: &str) -> bool {
    let l = name.trim().to_lowercase();
    l == "base profile"
        || l == "global"
        || l == "global profile"
        || l.starts_with("_global_driver_profile")
}

/// A name that may be looked up in the driver at all: non-empty, no
/// surrounding whitespace, no control characters, within the driver's limit
/// and not reserved.
pub fn is_plausible_profile_name(name: &str) -> bool {
    !name.is_empty()
        && name == name.trim()
        && !name.chars().any(char::is_control)
        && name.encode_utf16().count() <= MAX_PROFILE_NAME_UNITS
        && !is_reserved_profile_name(name)
}

/// Why a key could not be built.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NvKeyError {
    #[error("{0:?} cannot be a driver profile target (empty, malformed, too long, or the base/global profile)")]
    ProfileName(String),
    #[error("{0:#x} is not a setting of the NVIDIA profile table")]
    Setting(u32),
    #[error("the profile marker exists only for our own p0und-<game> profiles, not {0:?}")]
    Marker(String),
}

/// The journal key for `setting` of `profile`. The profile may be the game's
/// built-in profile (its name comes from the owner lookup of the executable;
/// the backend verifies at write time that it is not the base or global
/// profile and that it owns a game executable). Refuses the base/global
/// names and malformed names, every setting that is not in the table (or the
/// marker), and the marker for any profile that is not ours.
pub fn nvdrs_key(profile: &str, setting: u32) -> Result<StateKey, NvKeyError> {
    if !is_plausible_profile_name(profile) {
        return Err(NvKeyError::ProfileName(profile.to_string()));
    }
    if setting == PROFILE_MARKER {
        if !is_our_profile(profile) {
            return Err(NvKeyError::Marker(profile.to_string()));
        }
    } else if setting_by_id(setting).is_none() {
        return Err(NvKeyError::Setting(setting));
    }
    Ok(StateKey::NvDrs {
        profile: profile.to_string(),
        setting,
    })
}

/// Strict decimal `u32` (1 to 10 ASCII digits) as the backend reads and
/// writes values.
pub fn parse_value(text: &str) -> Option<u32> {
    (!text.is_empty() && text.len() <= 10 && text.bytes().all(|b| b.is_ascii_digit()))
        .then(|| text.parse().ok())
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_value_is_strict() {
        assert_eq!(parse_value("0"), Some(0));
        assert_eq!(parse_value("4294967295"), Some(u32::MAX));
        for bad in [
            "",
            "-1",
            "+1",
            " 1",
            "1 ",
            "4294967296",
            "0x10",
            "1e3",
            "１",
        ] {
            assert_eq!(parse_value(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn frame_cap_zero_writes_nothing() {
        let cfg = NvProfileConfig::default();
        assert!(NV_SETTINGS[1].value_for(&cfg).is_none());
        assert_eq!(cfg.profile_settings().len(), 2);
    }
}
