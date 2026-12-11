//! The tweaks as the app offers them: a short list in plain words.
//!
//! The catalogue (`p0und_core::catalogue`) has about forty entries with
//! technical titles, several of them per game or mutually exclusive. This
//! table is the curated face of it: each line here is one tick on the
//! CHOOSE TWEAKS screen and stands for one or more catalogue tweaks.
//!
//! What is left out on purpose: the alternatives of a choice already made
//! here (the other power plans, scheduling "off", the whole-profile NVIDIA
//! tweak) and anything that needs a number typed in.

use p0und_core::catalogue::Entry;
use p0und_core::hw::{satisfied_all, HardwareReport};
use p0und_core::tweak::Requirement;

/// One line of the CHOOSE TWEAKS screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlainTweak {
    /// Stable name of the line; this is what is saved when it is ticked.
    pub key: &'static str,
    /// What it does, in plain words.
    pub name: &'static str,
    /// The catalogue tweaks it stands for.
    pub ids: &'static [&'static str],
    /// Shown under EXPERT TWEAKS, and never part of USE RECOMMENDED.
    pub expert: bool,
    /// A word of caution shown beside it.
    pub hint: Option<&'static str>,
}

const RESTART: Option<&str> = Some("Needs a restart");
/// For the lines that only reach the two built-in games.
const BUILT_IN_ONLY: Option<&str> = Some("Fortnite and Valorant");

const fn simple(key: &'static str, name: &'static str, ids: &'static [&'static str]) -> PlainTweak {
    PlainTweak {
        key,
        name,
        ids,
        expert: false,
        hint: None,
    }
}

const fn expert(
    key: &'static str,
    name: &'static str,
    hint: Option<&'static str>,
    ids: &'static [&'static str],
) -> PlainTweak {
    PlainTweak {
        key,
        name,
        ids,
        expert: true,
        hint,
    }
}

/// Every line the app can offer, in the order it is shown. The simple list
/// first: low risk, backed by more than folklore, no restart, no network
/// interruption (a test holds the table to that).
pub const TWEAKS: &[PlainTweak] = &[
    simple(
        "recording",
        "Stop background game recording",
        &["gamedvr_off"],
    ),
    simple("game-mode", "Use Windows Game Mode", &["game_mode_on"]),
    simple(
        "updates",
        "Stop Windows updating while you play",
        &["pause_windows_update"],
    ),
    simple(
        "update-sharing",
        "Stop update sharing while you play",
        &["pause_delivery_optimization"],
    ),
    simple(
        "full-power",
        "Use full power while you play",
        &["power_plan_high_performance"],
    ),
    simple(
        "full-power-parts",
        "Keep USB and PC parts at full power",
        &["usb_selective_suspend_off", "pcie_link_state_off"],
    ),
    simple(
        "background-apps",
        "Slow background apps while you play",
        &["demote_background_apps"],
    ),
    simple(
        "nvidia-speed",
        "NVIDIA: speed in Fortnite and Valorant",
        &[
            "nvidia_fortnite_power_management_mode",
            "nvidia_fortnite_shader_cache_size",
            "nvidia_valorant_power_management_mode",
            "nvidia_valorant_shader_cache_size",
        ],
    ),
    expert(
        "mouse",
        "Turn off mouse acceleration",
        None,
        &["mouse_accel_off"],
    ),
    expert(
        "file-search",
        "Pause file searching while you play",
        None,
        &["pause_search_indexing"],
    ),
    expert(
        "cpu-time",
        "Give games more CPU time",
        None,
        &["system_responsiveness", "win32_priority_separation"],
    ),
    expert(
        "nvidia-extra",
        "NVIDIA: extra speed settings",
        BUILT_IN_ONLY,
        &[
            "nvidia_fortnite_threaded_optimization",
            "nvidia_fortnite_texture_filtering_quality",
            "nvidia_fortnite_low_latency_mode",
            "nvidia_valorant_threaded_optimization",
            "nvidia_valorant_texture_filtering_quality",
            "nvidia_valorant_low_latency_mode",
        ],
    ),
    expert(
        "net-fast",
        "Send network data without waiting",
        None,
        &["tcp_ack_frequency", "tcp_no_delay"],
    ),
    expert(
        "net-priority",
        "Put game traffic first on the network",
        BUILT_IN_ONLY,
        &["dscp_game_traffic_fortnite", "dscp_game_traffic_valorant"],
    ),
    expert(
        "gpu-schedule",
        "Faster graphics scheduling",
        RESTART,
        &["hags_on"],
    ),
    expert(
        "net-throttle",
        "Stop Windows slowing the network",
        RESTART,
        &["network_throttling_off"],
    ),
    expert(
        "timing",
        "Sharper game timing",
        RESTART,
        &["timer_resolution_requests"],
    ),
    expert(
        "overlays",
        "Draw the screen the older, simpler way",
        RESTART,
        &["mpo_off"],
    ),
    expert(
        "adapter",
        "Tune the network adapter",
        Some("Drops the network briefly"),
        &[
            "nic_interrupt_moderation_off",
            "nic_eee_off",
            "nic_flow_control_off",
        ],
    ),
];

/// Whether a tweak with these requirements fits this PC. Until the PC is
/// known, only a tweak with no requirements does.
fn fits(requires: &[Requirement], hw: Option<&HardwareReport>) -> bool {
    requires.is_empty() || hw.is_some_and(|h| satisfied_all(requires, h))
}

/// The catalogue ids of `line` that exist in `entries` and fit this PC.
fn usable(line: &PlainTweak, entries: &[Entry], hw: Option<&HardwareReport>) -> Vec<&'static str> {
    line.ids
        .iter()
        .copied()
        .filter(|id| {
            entries
                .iter()
                .any(|e| e.spec.id == *id && fits(&e.spec.requires, hw))
        })
        .collect()
}

/// The lines to show on this PC: a line none of whose tweaks can be used
/// here is left out, not greyed out.
pub fn shown(entries: &[Entry], hw: Option<&HardwareReport>) -> Vec<&'static PlainTweak> {
    TWEAKS
        .iter()
        .filter(|line| !usable(line, entries, hw).is_empty())
        .collect()
}

/// What USE RECOMMENDED ticks: every simple line shown on this PC.
pub fn recommended(entries: &[Entry], hw: Option<&HardwareReport>) -> Vec<String> {
    shown(entries, hw)
        .into_iter()
        .filter(|line| !line.expert)
        .map(|line| line.key.to_string())
        .collect()
}

/// The catalogue ids behind the ticked `keys`, as far as they can be used
/// on this PC, in table order.
pub fn ids_of(keys: &[String], entries: &[Entry], hw: Option<&HardwareReport>) -> Vec<String> {
    TWEAKS
        .iter()
        .filter(|line| keys.iter().any(|k| k == line.key))
        .flat_map(|line| usable(line, entries, hw))
        .map(String::from)
        .collect()
}

/// The catalogue ids behind the ticked `keys` that exist in `entries`,
/// whether or not they fit this PC, in table order.
pub fn ticked_ids(keys: &[String], entries: &[Entry]) -> Vec<String> {
    TWEAKS
        .iter()
        .filter(|line| keys.iter().any(|k| k == line.key))
        .flat_map(|line| line.ids.iter().copied())
        .filter(|id| entries.iter().any(|e| e.spec.id == *id))
        .map(String::from)
        .collect()
}

/// Every catalogue id any line stands for: what the switch manages, and so
/// what it may undo.
pub fn managed_ids() -> Vec<String> {
    TWEAKS
        .iter()
        .flat_map(|line| line.ids.iter().copied())
        .map(String::from)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::assert_plain;
    use p0und_core::catalogue::{self, CatalogueContext, Entry};
    use p0und_core::hw::{GpuVendor, HardwareReport};
    use p0und_core::state::StateKey;
    use p0und_core::tweak::{Evidence, Risk};
    use std::collections::BTreeSet;

    /// Every tweak the catalogue can offer, as on a fully supported PC.
    fn full() -> Vec<Entry> {
        catalogue::entries_for(&CatalogueContext {
            adapter_guid: Some("{00000000-0000-0000-0000-000000000001}"),
            active_scheme: Some("00000000-0000-0000-0000-000000000002"),
            nic_name: Some("Realtek PCIe Description Only Controller"),
            portable: false,
        })
    }

    fn pc(gpu: GpuVendor) -> HardwareReport {
        HardwareReport {
            gpu_vendor: gpu,
            windows_build: 26200,
            nic: "Realtek PCIe 2.5GbE Family Controller".to_string(),
            desktop: true,
            ..HardwareReport::default()
        }
    }

    #[test]
    fn every_line_stands_for_real_catalogue_tweaks() {
        let known: BTreeSet<&str> = full().iter().map(|e| e.spec.id).collect();
        for t in TWEAKS {
            assert!(!t.ids.is_empty(), "{} stands for nothing", t.key);
            for id in t.ids {
                assert!(
                    known.contains(id),
                    "{}: '{id}' is not in the catalogue",
                    t.key
                );
            }
        }
    }

    #[test]
    fn keys_are_unique_and_no_catalogue_tweak_is_on_two_lines() {
        let mut keys = BTreeSet::new();
        let mut ids = BTreeSet::new();
        for t in TWEAKS {
            assert!(keys.insert(t.key), "key {} twice", t.key);
            for id in t.ids {
                assert!(ids.insert(*id), "'{id}' is on two lines");
            }
        }
    }

    #[test]
    fn names_and_hints_are_short_and_plain() {
        for t in TWEAKS {
            assert_plain(t.name, 40);
            if let Some(hint) = t.hint {
                assert_plain(hint, 28);
            }
        }
    }

    /// Any set of ticks must be safe to switch on together.
    #[test]
    fn no_two_tweaks_in_the_table_conflict() {
        let ids: Vec<&str> = TWEAKS.iter().flat_map(|t| t.ids.iter().copied()).collect();
        for (i, a) in ids.iter().enumerate() {
            for b in &ids[i + 1..] {
                assert!(
                    !catalogue::conflicts(a, b),
                    "'{a}' and '{b}' cannot be on together"
                );
            }
        }
    }

    /// The simple list (what USE RECOMMENDED ticks) holds only tweaks that
    /// are low risk, not folklore, need no restart and never drop the
    /// network. Everything else must be under EXPERT TWEAKS.
    #[test]
    fn the_simple_list_is_only_safe_proven_no_restart_tweaks() {
        let entries = full();
        for t in TWEAKS.iter().filter(|t| !t.expert) {
            for id in t.ids {
                let spec = &entries.iter().find(|e| e.spec.id == *id).unwrap().spec;
                assert!(
                    matches!(spec.risk, Risk::None | Risk::Low),
                    "{id}: {:?}",
                    spec.risk
                );
                assert_ne!(spec.evidence, Evidence::Folklore, "{id} is folklore");
                assert!(!spec.needs_reboot, "{id} needs a restart");
                let shell = spec
                    .sets
                    .iter()
                    .any(|(k, _)| matches!(k, StateKey::Shell { .. }));
                assert!(!shell, "{id} runs a network command");
            }
            assert_eq!(t.hint, None, "{}: a simple tweak carries no warning", t.key);
        }
    }

    #[test]
    fn a_tweak_that_needs_a_restart_says_so() {
        let entries = full();
        for t in TWEAKS {
            let restart = t.ids.iter().any(|id| {
                entries
                    .iter()
                    .any(|e| e.spec.id == *id && e.spec.needs_reboot)
            });
            if restart {
                assert_eq!(t.hint, Some("Needs a restart"), "{}", t.key);
            }
        }
    }

    #[test]
    fn tweaks_that_do_not_fit_the_pc_are_left_out() {
        let entries = full();
        let nvidia: Vec<&str> = shown(&entries, Some(&pc(GpuVendor::Nvidia)))
            .iter()
            .map(|t| t.key)
            .collect();
        let amd: Vec<&str> = shown(&entries, Some(&pc(GpuVendor::Amd)))
            .iter()
            .map(|t| t.key)
            .collect();
        assert!(nvidia.contains(&"nvidia-speed"));
        assert!(
            !amd.contains(&"nvidia-speed"),
            "an NVIDIA tweak on an AMD PC"
        );
        assert!(
            amd.contains(&"recording"),
            "tweaks with no requirement are always there"
        );
        assert_eq!(nvidia.len(), TWEAKS.len(), "this PC fits everything");
    }

    #[test]
    fn until_the_pc_is_known_only_tweaks_that_fit_every_pc_are_shown() {
        let entries = full();
        let unknown: Vec<&str> = shown(&entries, None).iter().map(|t| t.key).collect();
        assert!(unknown.contains(&"recording"));
        assert!(!unknown.contains(&"nvidia-speed"));
    }

    #[test]
    fn a_tweak_the_catalogue_cannot_build_here_is_left_out() {
        // No network adapter or power scheme known: those entries do not exist.
        let bare = catalogue::entries();
        let keys: Vec<&str> = shown(&bare, Some(&pc(GpuVendor::Nvidia)))
            .iter()
            .map(|t| t.key)
            .collect();
        assert!(!keys.contains(&"adapter"));
        assert!(!keys.contains(&"full-power-parts"));
        assert!(keys.contains(&"recording"));
    }

    #[test]
    fn recommended_is_the_whole_simple_list_and_nothing_expert() {
        let entries = full();
        let hw = pc(GpuVendor::Nvidia);
        let rec = recommended(&entries, Some(&hw));
        for t in TWEAKS {
            assert_eq!(rec.contains(&t.key.to_string()), !t.expert, "{}", t.key);
        }
    }

    #[test]
    fn ids_of_expands_ticked_keys_to_catalogue_ids_that_exist_here() {
        let entries = full();
        let hw = pc(GpuVendor::Amd);
        let ids = ids_of(
            &[
                "recording".to_string(),
                "nvidia-speed".to_string(),
                "no-such-key".to_string(),
            ],
            &entries,
            Some(&hw),
        );
        assert_eq!(
            ids,
            vec!["gamedvr_off".to_string()],
            "the NVIDIA line does not fit an AMD PC"
        );
    }
}
