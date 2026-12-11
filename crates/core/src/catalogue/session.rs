//! Per-session tweaks (catalogue part 2): service pauses, background-app
//! demotion and the NVIDIA driver profile.
//!
//! All of them are `Cadence::PerSession` (applied when a game starts,
//! reverted when it stops or after a crash) and off by default.
//!
//! * Service pauses use `StateKey::ServiceRunning` with the command `"stop"`.
//!   The engine journals the service's run state first (`"running"`,
//!   `"stopped"`, ...) and the revert writes that text back: an original
//!   `"running"` starts the service again; an original `"stopped"` means the
//!   tweak changed nothing, so the revert leaves the service as it is (it is
//!   not stopped again if Windows started it meanwhile). Windows can start
//!   these services on its own during the session (they have start
//!   triggers); the tweak does not fight that. [`is_forbidden_service`] is
//!   asserted for every service name when the spec is built, and the tests
//!   check it over the whole catalogue.
//! * `demote_background_apps` has no static keys: the processes are found at
//!   run time and its journal entries are written by
//!   [`crate::demote::DemoteController`] (tweak id = the catalogue id). It is
//!   listed in [`CONTROLLER_DRIVEN`] so generic code does not treat its empty
//!   `sets` as a mistake.
//! * The NVIDIA profile tweaks write the settings of [`crate::nvprofile`] to
//!   the game's driver profile: the profile that already owns the game's
//!   executable (NVIDIA's built-in "Fortnite" / "Valorant" on most PCs), or our
//!   own `p0und-<game>` when none does. The catalogue entries are built for
//!   the own profile (with its profile-existence marker); when the owner
//!   lookup names a built-in profile, build the tweak for it with
//!   [`nvidia_profile_tweak_for`] / [`nvidia_setting_tweak_for`] (no marker:
//!   a built-in profile is never created, unbound or deleted). Besides the
//!   whole-profile tweak `nvidia_profile_<game>` each setting has a
//!   single-setting tweak `nvidia_<game>_<setting>` so the bench harness can
//!   A/B one. The profile tweaks need `Requirement::NvidiaGpu`.

use super::Entry;
use crate::game::Game;
use crate::nvprofile::{
    all_settings, is_our_profile, nvdrs_key, profile_name, NvKeyError, NvProfileConfig, NvSetting,
    PROFILE_MARKER,
};
use crate::state::StateKey;
use crate::tweak::{Cadence, Evidence, Requirement, Risk, TweakSpec};

pub use crate::regval::is_forbidden_service;

/// Catalogue ids whose changes are made by a controller at run time, so their
/// `TweakSpec::sets` is empty by design.
pub const CONTROLLER_DRIVEN: [&str; 1] = ["demote_background_apps"];

#[allow(clippy::too_many_arguments)]
fn entry(
    id: &'static str,
    title: &'static str,
    risk: Risk,
    evidence: Evidence,
    sets: Vec<(StateKey, String)>,
    requires: Vec<Requirement>,
    source: &'static str,
    description: &'static str,
    conflicts_with: &'static [&'static str],
) -> Entry {
    Entry {
        spec: TweakSpec {
            id,
            title,
            risk,
            evidence,
            cadence: Cadence::PerSession,
            sets,
            needs_reboot: false,
            source,
            default_enabled: false,
            requires,
        },
        description,
        conflicts_with,
    }
}

/// A tweak that stops one service for the session.
///
/// # Panics
/// If `service` is on the deny list: a spec that could touch an anti-cheat or
/// Windows security service must never exist.
fn service_entry(
    id: &'static str,
    title: &'static str,
    service: &str,
    evidence: Evidence,
    source: &'static str,
    description: &'static str,
) -> Entry {
    assert!(
        !is_forbidden_service(service),
        "catalogue tweak {id} names forbidden service {service:?}"
    );
    entry(
        id,
        title,
        Risk::Low,
        evidence,
        vec![(
            StateKey::ServiceRunning {
                name: service.to_string(),
            },
            "stop".to_string(),
        )],
        vec![],
        source,
        description,
        &[],
    )
}

// ------------------------------------------------------------ NVIDIA texts

/// Texts of one per-game tweak that cannot be built from the table alone
/// (`concat!` needs literals).
struct Single {
    id: &'static str,
    title: &'static str,
    description: &'static str,
}

/// The six single-setting tweaks of one game, in the order of
/// [`all_settings`] (the five table entries, then low latency).
macro_rules! singles {
    ($gid:literal, $glabel:literal) => {
        [
            Single {
                id: concat!("nvidia_", $gid, "_power_management_mode"),
                title: concat!("NVIDIA profile, ", $glabel, ": prefer maximum performance"),
                description: concat!("Sets the NVIDIA driver power management mode to prefer maximum performance for ", $glabel, " in the p0und profile, so the GPU does not clock down mid-game; uses more power while playing."),
            },
            Single {
                id: concat!("nvidia_", $gid, "_max_frame_rate"),
                title: concat!("NVIDIA profile, ", $glabel, ": frame rate cap"),
                description: concat!("Caps ", $glabel, " at the frame rate set in the profile config through the NVIDIA driver, which can steady frame pacing and cut queued-frame latency; off when no cap is configured."),
            },
            Single {
                id: concat!("nvidia_", $gid, "_shader_cache_size"),
                title: concat!("NVIDIA profile, ", $glabel, ": largest shader cache"),
                description: concat!("Raises the NVIDIA shader cache size limit for ", $glabel, " to the driver maximum so compiled shaders are less likely to be thrown away and rebuilt."),
            },
            Single {
                id: concat!("nvidia_", $gid, "_threaded_optimization"),
                title: concat!("NVIDIA profile, ", $glabel, ": threaded optimization on"),
                description: concat!("Turns the NVIDIA threaded optimization setting on for ", $glabel, "; the driver names it for OpenGL, so a Direct3D game may not change."),
            },
            Single {
                id: concat!("nvidia_", $gid, "_texture_filtering_quality"),
                title: concat!("NVIDIA profile, ", $glabel, ": texture filtering for performance"),
                description: concat!("Sets NVIDIA texture filtering quality to high performance for ", $glabel, ", trading a little image quality for speed that is unlikely to show on a modern GPU."),
            },
            Single {
                id: concat!("nvidia_", $gid, "_low_latency_mode"),
                title: concat!("NVIDIA profile, ", $glabel, ": low latency (one pre-rendered frame)"),
                description: concat!("Limits the NVIDIA driver to one pre-rendered frame for ", $glabel, "; a game that uses NVIDIA Reflex manages its own queue, so this is expected to add nothing there."),
            },
        ]
    };
}

/// The ids of the six single tweaks of one game (for the conflict lists).
macro_rules! single_ids {
    ($gid:literal) => {
        [
            concat!("nvidia_", $gid, "_power_management_mode"),
            concat!("nvidia_", $gid, "_max_frame_rate"),
            concat!("nvidia_", $gid, "_shader_cache_size"),
            concat!("nvidia_", $gid, "_threaded_optimization"),
            concat!("nvidia_", $gid, "_texture_filtering_quality"),
            concat!("nvidia_", $gid, "_low_latency_mode"),
        ]
    };
}

const FORTNITE_SINGLES: [Single; 6] = singles!("fortnite", "Fortnite");
const VALORANT_SINGLES: [Single; 6] = singles!("valorant", "Valorant");
const FORTNITE_SINGLE_IDS: [&str; 6] = single_ids!("fortnite");
const VALORANT_SINGLE_IDS: [&str; 6] = single_ids!("valorant");

/// The texts of the single-setting tweaks of a built-in game. An added game
/// has no driver tweaks.
fn singles_of(game: Game) -> Option<&'static [Single; 6]> {
    match game {
        Game::Fortnite => Some(&FORTNITE_SINGLES),
        Game::Valorant => Some(&VALORANT_SINGLES),
        Game::Custom(_) => None,
    }
}

const PROFILE_SOURCE: &str = "Writes NVIDIA driver (DRS) settings to the game's driver profile, the one that owns the game's executable file name in the driver database (the profile NVIDIA Control Panel and NVIDIA Profile Inspector edit); if no profile owns it, a profile of our own, p0und-<game>, is created and bound to it and removed again afterwards. The base and global profiles are never touched, only the settings of the table below are written, each one journalled and put back exactly (a built-in profile's predefined values included), and nothing touches a game process. Setting ids and values are quoted from NVIDIA's open-source NvApiDriverSettings.h (github.com/NVIDIA/nvapi). Only the settings with Plausible evidence are included; whether any of them helps on this PC is unproven, so the bench harness decides. The driver database is backed up before the first write of a session.";

const FORTNITE_PROFILE_CONFLICTS: &[&str] = &FORTNITE_SINGLE_IDS;
const VALORANT_PROFILE_CONFLICTS: &[&str] = &VALORANT_SINGLE_IDS;
const FORTNITE_SINGLE_CONFLICTS: &[&str] = &["nvidia_profile_fortnite"];
const VALORANT_SINGLE_CONFLICTS: &[&str] = &["nvidia_profile_valorant"];

/// The whole-profile tweak id for `game`.
fn profile_id(game: Game) -> &'static str {
    match game {
        Game::Fortnite => "nvidia_profile_fortnite",
        Game::Valorant => "nvidia_profile_valorant",
        // Never built: `nvidia_profile_entry` refuses an added game.
        Game::Custom(_) => "nvidia_profile_none",
    }
}

fn profile_title(game: Game) -> &'static str {
    match game {
        Game::Fortnite => "NVIDIA driver profile for Fortnite (performance settings)",
        Game::Valorant => "NVIDIA driver profile for Valorant (performance settings)",
        Game::Custom(_) => "NVIDIA driver profile (not offered for an added game)",
    }
}

fn profile_description(game: Game) -> &'static str {
    match game {
        Game::Fortnite => "Sets maximum-performance power mode and a large shader cache (and a frame cap if configured) in Fortnite's NVIDIA driver profile, the one that owns its executable (a p0und-fortnite profile is created if none does); every value is put back exactly when the session ends.",
        Game::Valorant => "Sets maximum-performance power mode and a large shader cache (and a frame cap if configured) in Valorant's NVIDIA driver profile, the one that owns its executable (a p0und-valorant profile is created if none does); every value is put back exactly when the session ends.",
        Game::Custom(_) => "Not offered for an added game.",
    }
}

/// The keys of a tweak aimed at `profile`: the profile-existence marker first
/// when `profile` is our own `p0und-<game>`, none for a built-in profile (it
/// is never created, unbound or deleted), then one key per `(id, value)`.
fn nvidia_sets(
    game: Game,
    profile: &str,
    settings: &[(u32, u32)],
) -> Result<Vec<(StateKey, String)>, NvKeyError> {
    if matches!(game, Game::Custom(_)) {
        // An added game has no driver tweaks: nothing may be aimed at any
        // profile on its behalf.
        return Err(NvKeyError::ProfileName(profile.to_string()));
    }
    if is_our_profile(profile) && profile != profile_name(game) {
        // The other game's own profile is not a target for this game.
        return Err(NvKeyError::ProfileName(profile.to_string()));
    }
    let mut sets = Vec::with_capacity(settings.len() + 1);
    if is_our_profile(profile) {
        sets.push((nvdrs_key(profile, PROFILE_MARKER)?, "1".to_string()));
    }
    for &(id, v) in settings {
        sets.push((nvdrs_key(profile, id)?, v.to_string()));
    }
    Ok(sets)
}

/// The whole-profile tweak for `game` aimed at its own profile `p0und-<game>`
/// (marker first). See [`nvidia_profile_tweak_for`] for a built-in target.
///
/// # Panics
/// For an added game, which has no driver tweaks; use
/// [`nvidia_profile_tweak_for`], which refuses it with an error.
pub fn nvidia_profile_tweak(game: Game, cfg: &NvProfileConfig) -> TweakSpec {
    nvidia_profile_tweak_for(game, &profile_name(game), cfg).expect("own profile name")
}

/// The whole-profile tweak for `game` aimed at `profile`, the profile that
/// owns the game's executable: the default-profile settings that have a value
/// under `cfg` (a frame cap of 0 writes nothing), then low latency when
/// `cfg.include_low_latency`. For the game's own `p0und-<game>` profile the
/// profile marker comes first; for a built-in profile there is none. `Err`
/// for the base/global profile, a malformed name or the other game's own
/// profile.
pub fn nvidia_profile_tweak_for(
    game: Game,
    profile: &str,
    cfg: &NvProfileConfig,
) -> Result<TweakSpec, NvKeyError> {
    nvidia_profile_entry(game, profile, cfg).map(|e| e.spec)
}

fn nvidia_profile_entry(
    game: Game,
    profile: &str,
    cfg: &NvProfileConfig,
) -> Result<Entry, NvKeyError> {
    let sets = nvidia_sets(game, profile, &cfg.profile_settings())?;
    Ok(entry(
        profile_id(game),
        profile_title(game),
        Risk::Low,
        Evidence::Plausible,
        sets,
        vec![Requirement::NvidiaGpu],
        PROFILE_SOURCE,
        profile_description(game),
        match game {
            Game::Fortnite => FORTNITE_PROFILE_CONFLICTS,
            Game::Valorant => VALORANT_PROFILE_CONFLICTS,
            Game::Custom(_) => &[],
        },
    ))
}

/// The single-setting tweak for `slug` (a table slug such as
/// `shader_cache_size`, or `low_latency_mode`) in `game`'s own profile, so the
/// bench harness can test one setting alone. `None` for an unknown slug and
/// for `max_frame_rate` while `cfg.frame_cap` is 0 (there is nothing to
/// write).
pub fn nvidia_setting_tweak(game: Game, slug: &str, cfg: &NvProfileConfig) -> Option<TweakSpec> {
    nvidia_setting_tweak_for(game, &profile_name(game), slug, cfg)
}

/// [`nvidia_setting_tweak`] aimed at `profile` (see
/// [`nvidia_profile_tweak_for`]); `None` also for a profile name that cannot
/// be a target.
pub fn nvidia_setting_tweak_for(
    game: Game,
    profile: &str,
    slug: &str,
    cfg: &NvProfileConfig,
) -> Option<TweakSpec> {
    all_settings()
        .position(|s| s.slug == slug)
        .and_then(|i| single_entry(game, profile, i, cfg))
        .map(|e| e.spec)
}

fn single_entry(game: Game, profile: &str, index: usize, cfg: &NvProfileConfig) -> Option<Entry> {
    let setting: &'static NvSetting = all_settings().nth(index)?;
    let value = setting.value_for(cfg)?;
    let text = singles_of(game)?.get(index)?;
    let sets = nvidia_sets(game, profile, &[(setting.id, value)]).ok()?;
    Some(entry(
        text.id,
        text.title,
        Risk::Low,
        setting.evidence,
        sets,
        vec![Requirement::NvidiaGpu],
        setting.citation,
        text.description,
        match game {
            Game::Fortnite => FORTNITE_SINGLE_CONFLICTS,
            Game::Valorant => VALORANT_SINGLE_CONFLICTS,
            Game::Custom(_) => &[],
        },
    ))
}

/// Everything in this part that needs no machine facts.
pub(super) fn entries() -> Vec<Entry> {
    use Evidence::{Folklore, Plausible};
    let mut v = vec![
        service_entry(
            "pause_windows_update",
            "Pause the Windows Update service while playing",
            "wuauserv",
            Plausible,
            "Stops the wuauserv service (Windows Update) through the Service Control Manager and writes its previous run state back when the session ends. Background update scanning and downloads use CPU, disk and network, so pausing them during a game is plausible, but the benefit is unproven here and the bench harness decides. Windows can start the service again by itself (it has start triggers); the tweak does not fight that.",
            "Stops the Windows Update service for the game session so it does not scan or download in the background; Windows can start it again by itself, and its previous state is restored when the session ends.",
        ),
        service_entry(
            "pause_search_indexing",
            "Pause Windows Search indexing while playing",
            "WSearch",
            Folklore,
            "Stops the WSearch service (Windows Search indexer) through the Service Control Manager and writes its previous run state back when the session ends. Pausing the indexer during a game is common advice in community tuning lists; the benefit is unproven and may be nil. Windows can start the service again by itself (start trigger); the tweak does not fight that.",
            "Stops the Windows Search indexer for the game session; Windows can start it again by itself, and its previous state is restored when the session ends. Search results may be stale until then.",
        ),
        service_entry(
            "pause_delivery_optimization",
            "Pause Delivery Optimization while playing",
            "DoSvc",
            Plausible,
            "Stops the DoSvc service (Delivery Optimization, which shares and fetches update content) through the Service Control Manager and writes its previous run state back when the session ends. Background update traffic can add load to the connection during a game, so pausing it is plausible, but the benefit is unproven here and the bench harness decides. Windows can start the service again by itself (start trigger); the tweak does not fight that.",
            "Stops Delivery Optimization for the game session so Windows does not send or fetch update content in the background; Windows can start it again by itself, and its previous state is restored when the session ends.",
        ),
        entry(
            "demote_background_apps",
            "Lower the priority of listed background apps while playing",
            Risk::Low,
            Plausible,
            vec![],
            vec![],
            "Lowers the priority class, I/O priority and memory priority of the apps on a user-edited list (cloud sync, the search indexer, ...) while a game runs, using the same journalled per-process settings as developer mode, and puts every value back afterwards or after a crash. Affinity is left as it is; no job object, no cap and nothing is ended. A list that names a game, launcher, anti-cheat or system-critical image is refused as a whole. Whether it helps a game is unproven here; the bench harness decides.",
            "Gives the background apps on your list (OneDrive and similar) lower CPU, disk and memory priority while a game runs, then restores them; never touches games, anti-cheat or Windows system processes.",
            &[],
        ),
    ];
    for game in [Game::Fortnite, Game::Valorant] {
        let own = profile_name(game);
        let cfg = NvProfileConfig::default();
        v.extend(nvidia_profile_entry(game, &own, &cfg));
        for i in 0..singles_of(game).map_or(0, |s| s.len()) {
            // The frame-cap tweak needs a configured cap; it is built with
            // `nvidia_setting_tweak`.
            v.extend(single_entry(game, &own, i, &cfg));
        }
    }
    v
}
