//! Catalogue part 1 (registry and power tweaks): data-only guardrails.
//!
//! Nothing here touches a machine. The tests pin the exact keys and values,
//! the evidence labels, and the safety rules: no key under the excluded areas
//! (VBS/HVCI, Defender, Secure Boot, TPM, IOMMU, mitigations), and no HKLM
//! path outside an explicit allowlist.

use std::collections::HashSet;

use p0und_core::catalogue::session::CONTROLLER_DRIVEN;
use p0und_core::catalogue::{
    all, all_for, conflicts, description, entries, find, is_forbidden_service,
    nvidia_profile_tweak, nvidia_profile_tweak_for, nvidia_setting_tweak, nvidia_setting_tweak_for,
    power_tweaks_for, tcp_interface_tweaks, CatalogueContext,
};
use p0und_core::engine::Engine;
use p0und_core::game::Game;
use p0und_core::journal::{Journal, Scope};
use p0und_core::nvprofile::{
    exe_for_profile, is_our_profile, is_plausible_profile_name, nvdrs_key, profile_name,
    NvKeyError, NvProfileConfig, MAX_PROFILE_NAME_UNITS, NV_LOW_LATENCY, NV_SETTINGS,
    PROFILE_MARKER,
};
use p0und_core::regval::{is_forbidden_registry_path, RegValue};
use p0und_core::state::{FakeSystem, Hive, StateKey, SystemState};
use p0und_core::tweak::{Cadence, Evidence, Requirement, Risk, TweakSpec};

const ADAPTER: &str = "{4D36E972-E325-11CE-BFC1-08002BE10318}";
/// The scheme the fully populated catalogue is built for.
const ACTIVE: &str = "381b4222-f694-41f0-9685-ff5bb260df2e";
/// The NIC description the fully populated catalogue is built for.
const NIC: &str = "Realtek PCIe Test Controller";

const BALANCED: &str = "381b4222-f694-41f0-9685-ff5bb260df2e";
const HIGH_PERF: &str = "8c5e7fda-e8bf-4a96-9a85-a6e23a8c635c";
const ULTIMATE: &str = "e9a42b02-d5df-448d-aa00-03f14749eb61";

const USB_SUBGROUP: &str = "2a737441-1930-4402-8d77-b2bebba308a3";
const USB_SETTING: &str = "48e6b7a6-50f5-4782-a5d4-53bb8f07e226";
const PCIE_SUBGROUP: &str = "501a4d13-42af-4429-9fd1-a8218c268e20";
const PCIE_SETTING: &str = "ee12f906-d277-404b-b6da-e5fa1a576df5";

fn ctx<'a>(adapter: Option<&'a str>, scheme: Option<&'a str>) -> CatalogueContext<'a> {
    CatalogueContext {
        adapter_guid: adapter,
        active_scheme: scheme,
        nic_name: None,
        portable: false,
    }
}

/// Every tweak the catalogue can produce: the plain list plus the adapter,
/// power-scheme and NIC dependent ones.
fn full() -> Vec<TweakSpec> {
    let mut v = all_for(&CatalogueContext {
        nic_name: Some(NIC),
        portable: false,
        ..ctx(Some(ADAPTER), Some(ACTIVE))
    });
    // The frame-cap tweaks need a configured cap, so they are built here.
    v.extend(frame_cap_tweaks());
    v
}

const CAP: u32 = 237;

fn cap_cfg() -> NvProfileConfig {
    NvProfileConfig {
        frame_cap: CAP,
        include_low_latency: false,
    }
}

fn frame_cap_tweaks() -> Vec<TweakSpec> {
    [Game::Fortnite, Game::Valorant]
        .into_iter()
        .map(|g| nvidia_setting_tweak(g, "max_frame_rate", &cap_cfg()).expect("frame cap"))
        .collect()
}

fn spec(id: &str) -> TweakSpec {
    full()
        .into_iter()
        .find(|s| s.id == id)
        .unwrap_or_else(|| panic!("no spec {id}"))
}

fn reg(hive: Hive, path: &str, name: &str) -> StateKey {
    StateKey::Registry {
        hive,
        path: path.to_string(),
        name: name.to_string(),
    }
}

fn power(subgroup: &str, setting: &str, ac: bool) -> StateKey {
    StateKey::PowerSetting {
        scheme: ACTIVE.to_string(),
        subgroup: subgroup.to_string(),
        setting: setting.to_string(),
        ac,
    }
}

/// Every text a key addresses (registry path and value name, power GUIDs,
/// shell id, ini file/section/key, service name, ...).
fn key_texts(k: &StateKey) -> Vec<String> {
    match k {
        StateKey::Registry { path, name, .. } => vec![path.clone(), name.clone()],
        StateKey::PowerSetting {
            scheme,
            subgroup,
            setting,
            ..
        } => vec![scheme.clone(), subgroup.clone(), setting.clone()],
        StateKey::ActivePowerScheme => vec![],
        StateKey::Shell { id } => vec![id.clone()],
        StateKey::IniKey { file, section, key } => {
            vec![file.display().to_string(), section.clone(), key.clone()]
        }
        StateKey::ServiceRunning { name } => vec![name.clone()],
        StateKey::NvDrs { profile, setting } => vec![profile.clone(), format!("{setting:#x}")],
        other => vec![format!("{other:?}")],
    }
}

// ------------------------------------------------------------ identity

#[test]
fn ids_are_unique_and_labelled() {
    let specs = full();
    let mut seen = HashSet::new();
    for s in &specs {
        assert!(seen.insert(s.id), "duplicate id {}", s.id);
        assert!(!s.id.is_empty() && s.id == s.id.trim(), "{}", s.id);
        assert!(!s.title.trim().is_empty(), "{} has no title", s.id);
        assert!(!s.source.trim().is_empty(), "{} has no source", s.id);
        assert!(
            !s.sets.is_empty() || CONTROLLER_DRIVEN.contains(&s.id),
            "{} sets nothing",
            s.id
        );
    }
}

#[test]
fn every_entry_has_a_description_and_matches_all() {
    let es = entries();
    let specs = all();
    assert_eq!(es.len(), specs.len());
    for (e, s) in es.iter().zip(&specs) {
        assert_eq!(e.spec.id, s.id);
        assert!(
            e.description.trim().len() > 20,
            "{} needs a real description",
            s.id
        );
        assert_eq!(description(s.id), Some(e.description));
    }
    assert_eq!(description("no_such_tweak"), None);
    // The context-dependent tweaks have descriptions too.
    for id in [
        "tcp_ack_frequency",
        "tcp_no_delay",
        "usb_selective_suspend_off",
        "pcie_link_state_off",
        "nic_interrupt_moderation_off",
        "nic_eee_off",
        "nic_flow_control_off",
    ] {
        assert!(description(id).is_some_and(|d| d.len() > 20), "{id}");
    }
}

#[test]
fn find_returns_a_spec_by_id() {
    assert_eq!(find("gamedvr_off").map(|s| s.id), Some("gamedvr_off"));
    assert!(find("no_such_tweak").is_none());
    assert!(find("").is_none());
    // The context-dependent tweaks are not in the plain catalogue.
    for id in [
        "tcp_ack_frequency",
        "tcp_no_delay",
        "usb_selective_suspend_off",
        "pcie_link_state_off",
        "nic_interrupt_moderation_off",
        "nic_eee_off",
        "nic_flow_control_off",
    ] {
        assert!(find(id).is_none(), "{id}");
    }
}

#[test]
fn every_id_in_all_is_findable() {
    for s in all() {
        assert_eq!(find(s.id).map(|f| f.id), Some(s.id));
    }
}

// ------------------------------------------------------------ labels

#[test]
fn folklore_is_never_default_enabled_and_nothing_is_default_enabled() {
    for s in full() {
        if s.evidence == Evidence::Folklore {
            assert!(!s.default_enabled, "{} is Folklore but default on", s.id);
        }
        // A tweak is on by default only with a stored kept verdict, which
        // this task does not have.
        assert!(!s.default_enabled, "{} is default on", s.id);
    }
}

#[test]
fn evidence_counts_match_the_brief() {
    let count = |specs: &[TweakSpec], e: Evidence| specs.iter().filter(|s| s.evidence == e).count();
    // No spec is Proven: nothing here cites a measured benefit.
    let plain = all();
    // Part 1: 13 (7 Plausible, 6 Folklore). Part 2: 3 service tweaks, the
    // demote tweak, 2 profiles and 10 single-setting tweaks = 16 (9 Plausible,
    // 7 Folklore). Part 3: the 2 DSCP tweaks (Folklore) = 31.
    assert_eq!(plain.len(), 31);
    assert_eq!(count(&plain, Evidence::Proven), 0);
    assert_eq!(count(&plain, Evidence::Plausible), 16);
    assert_eq!(count(&plain, Evidence::Folklore), 15);
    // Plus the 4 machine-dependent tweaks, the 2 frame-cap tweaks and the 3
    // Realtek NIC tweaks (2 Plausible, 1 Folklore).
    let populated = full();
    assert_eq!(populated.len(), 40);
    assert_eq!(count(&populated, Evidence::Proven), 0);
    assert_eq!(count(&populated, Evidence::Plausible), 22);
    assert_eq!(count(&populated, Evidence::Folklore), 18);
}

#[test]
fn evidence_per_id() {
    use Evidence::*;
    let table = [
        ("gamedvr_off", Plausible),
        ("game_mode_on", Plausible),
        ("hags_on", Plausible),
        ("hags_off", Plausible),
        ("usb_selective_suspend_off", Plausible),
        ("pcie_link_state_off", Plausible),
        ("power_plan_balanced", Plausible),
        ("power_plan_high_performance", Plausible),
        ("power_plan_current_ultimate", Plausible),
        ("mouse_accel_off", Folklore),
        ("network_throttling_off", Folklore),
        ("system_responsiveness", Folklore),
        ("win32_priority_separation", Folklore),
        ("timer_resolution_requests", Folklore),
        ("mpo_off", Folklore),
        ("tcp_ack_frequency", Folklore),
        ("tcp_no_delay", Folklore),
        ("pause_windows_update", Plausible),
        ("pause_search_indexing", Folklore),
        ("pause_delivery_optimization", Plausible),
        ("demote_background_apps", Plausible),
        ("nvidia_profile_fortnite", Plausible),
        ("nvidia_profile_valorant", Plausible),
        ("nvidia_fortnite_power_management_mode", Plausible),
        ("nvidia_fortnite_max_frame_rate", Plausible),
        ("nvidia_fortnite_shader_cache_size", Plausible),
        ("nvidia_fortnite_threaded_optimization", Folklore),
        ("nvidia_fortnite_texture_filtering_quality", Folklore),
        ("nvidia_fortnite_low_latency_mode", Folklore),
        ("nvidia_valorant_power_management_mode", Plausible),
        ("nvidia_valorant_max_frame_rate", Plausible),
        ("nvidia_valorant_shader_cache_size", Plausible),
        ("nvidia_valorant_threaded_optimization", Folklore),
        ("nvidia_valorant_texture_filtering_quality", Folklore),
        ("nvidia_valorant_low_latency_mode", Folklore),
        ("nic_interrupt_moderation_off", Plausible),
        ("nic_eee_off", Plausible),
        ("nic_flow_control_off", Folklore),
        ("dscp_game_traffic_fortnite", Folklore),
        ("dscp_game_traffic_valorant", Folklore),
    ];
    assert_eq!(table.len(), full().len());
    for (id, ev) in table {
        assert_eq!(spec(id).evidence, ev, "{id}");
    }
}

#[test]
fn only_mpo_off_is_medium_risk_and_nothing_is_security_tradeoff() {
    for s in full() {
        assert_ne!(s.risk, Risk::SecurityTradeoff, "{}", s.id);
        if s.risk == Risk::Medium {
            assert_eq!(s.id, "mpo_off");
        }
    }
    let m = spec("mpo_off");
    assert_eq!(m.risk, Risk::Medium);
    assert_eq!(m.evidence, Evidence::Folklore);
    assert!(!m.default_enabled);
    assert!(m.needs_reboot);
}

#[test]
fn sources_do_not_claim_measurements_or_name_unverified_tools() {
    // A verdict comes from the bench harness, never from the catalogue text,
    // and a source names only what was checked: "community tuning lists", not
    // named tools.
    for s in full() {
        let lower = s.source.to_lowercase();
        assert!(
            !lower.contains("we measured") && !lower.contains("our benchmark"),
            "{}",
            s.id
        );
        for tool in ["winutil", "chris titus", "razer", "cortex"] {
            assert!(!lower.contains(tool), "{} names {tool}", s.id);
        }
    }
}

#[test]
fn every_folklore_source_says_the_gain_is_unproven_or_undocumented() {
    for s in full() {
        if s.evidence == Evidence::Folklore {
            let lower = s.source.to_lowercase();
            assert!(
                lower.contains("unproven")
                    || lower.contains("undocumented")
                    || lower.contains("not documented"),
                "{} (Folklore) source does not say the gain is unproven or undocumented",
                s.id
            );
        }
    }
}

#[test]
fn honest_wording_of_the_corrected_claims() {
    let src = |id: &str| spec(id).source.to_lowercase();
    // MMCSS clamps SystemResponsiveness below 10 to 20: 0 likely does nothing.
    assert!(src("system_responsiveness").contains("clamped to 20"));
    assert!(spec("system_responsiveness")
        .title
        .contains("likely no effect"));
    // NetworkThrottlingIndex, GlobalTimerResolutionRequests and OverlayTestMode
    // are not documented by Microsoft.
    for id in [
        "network_throttling_off",
        "timer_resolution_requests",
        "mpo_off",
    ] {
        assert!(src(id).contains("undocumented by microsoft"), "{id}");
    }
    assert!(src("mpo_off").contains("24h2"));
    assert!(src("tcp_ack_frequency").contains("kb 328890"));
    assert!(src("tcp_no_delay").contains("undocumented by microsoft"));
    assert!(src("hags_on").contains("not the registry values"));
    assert!(src("mouse_accel_off").contains("spi_setmouse"));
    assert!(src("win32_priority_separation").contains("already equal"));
    let pcie = src("pcie_link_state_off");
    assert!(pcie.contains("hidden") && pcie.contains("should not change"));
}

// ------------------------------------------------------------ cadence, reboot, hardware

#[test]
fn cadence_and_reboot_rules() {
    for s in full() {
        if s.cadence == Cadence::PerSession {
            assert!(
                !s.needs_reboot,
                "{} is per-session but needs a reboot",
                s.id
            );
        }
    }
    for id in ["hags_on", "hags_off"] {
        let s = spec(id);
        assert!(s.needs_reboot, "{id}");
        assert_eq!(s.cadence, Cadence::Standing, "{id}");
    }
    for id in [
        "power_plan_balanced",
        "power_plan_high_performance",
        "power_plan_current_ultimate",
        "usb_selective_suspend_off",
        "pcie_link_state_off",
    ] {
        assert_eq!(spec(id).cadence, Cadence::PerSession, "{id}");
    }
    for id in ["gamedvr_off", "game_mode_on", "mpo_off", "mouse_accel_off"] {
        assert_eq!(spec(id).cadence, Cadence::Standing, "{id}");
    }
    assert!(spec("timer_resolution_requests").needs_reboot);
    // network_throttling_off says "restart to be sure", so it is flagged;
    // win32_priority_separation is not known to need one.
    assert!(spec("network_throttling_off").needs_reboot);
    assert!(!spec("win32_priority_separation").needs_reboot);
}

#[test]
fn hardware_requirements() {
    for id in ["hags_on", "hags_off"] {
        assert_eq!(
            spec(id).requires,
            vec![Requirement::WindowsBuildAtLeast(19041)],
            "{id}"
        );
    }
    // The overlay tweak changes how the screen is driven, so it depends on
    // which adapter the screen hangs off, not on which one renders.
    assert_eq!(spec("mpo_off").requires, vec![Requirement::NvidiaDisplay]);
    // Nothing else is gated: no invented requirement. Every NVIDIA driver
    // profile tweak needs the NVIDIA GPU.
    for s in full() {
        if s.id.starts_with("nvidia_") {
            assert_eq!(s.requires, vec![Requirement::NvidiaGpu], "{}", s.id);
        } else if s.id.starts_with("nic_") {
            assert_eq!(s.requires, vec![Requirement::RealtekNic], "{}", s.id);
        } else if !matches!(s.id, "hags_on" | "hags_off" | "mpo_off") {
            assert!(s.requires.is_empty(), "{}", s.id);
        }
    }
}

// ------------------------------------------------------------ exact keys and values

fn expect_sets(id: &str, want: Vec<(StateKey, &str)>) {
    let got = spec(id).sets;
    let want: Vec<(StateKey, String)> = want.into_iter().map(|(k, v)| (k, v.to_string())).collect();
    assert_eq!(got, want, "{id}");
}

#[test]
fn per_user_game_settings_are_exact() {
    expect_sets(
        "gamedvr_off",
        vec![
            (
                reg(Hive::Hkcu, r"System\GameConfigStore", "GameDVR_Enabled"),
                "dword:0",
            ),
            (
                reg(
                    Hive::Hkcu,
                    r"Software\Microsoft\Windows\CurrentVersion\GameDVR",
                    "AppCaptureEnabled",
                ),
                "dword:0",
            ),
        ],
    );
    expect_sets(
        "game_mode_on",
        vec![(
            reg(
                Hive::Hkcu,
                r"Software\Microsoft\GameBar",
                "AutoGameModeEnabled",
            ),
            "dword:1",
        )],
    );
}

#[test]
fn mouse_values_are_strings_zero() {
    let want: Vec<(StateKey, &str)> = ["MouseSpeed", "MouseThreshold1", "MouseThreshold2"]
        .into_iter()
        .map(|n| (reg(Hive::Hkcu, r"Control Panel\Mouse", n), "sz:0"))
        .collect();
    expect_sets("mouse_accel_off", want);
    for (_, v) in spec("mouse_accel_off").sets {
        assert_eq!(RegValue::decode(&v), Some(RegValue::Sz("0".to_string())));
    }
}

#[test]
fn hags_values() {
    let key = reg(
        Hive::Hklm,
        r"SYSTEM\CurrentControlSet\Control\GraphicsDrivers",
        "HwSchMode",
    );
    expect_sets("hags_on", vec![(key.clone(), "dword:2")]);
    expect_sets("hags_off", vec![(key, "dword:1")]);
}

#[test]
fn system_wide_registry_values() {
    let sysprofile = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Multimedia\SystemProfile";
    expect_sets(
        "network_throttling_off",
        vec![(
            reg(Hive::Hklm, sysprofile, "NetworkThrottlingIndex"),
            "dword:4294967295",
        )],
    );
    expect_sets(
        "system_responsiveness",
        vec![(
            reg(Hive::Hklm, sysprofile, "SystemResponsiveness"),
            "dword:0",
        )],
    );
    expect_sets(
        "win32_priority_separation",
        vec![(
            reg(
                Hive::Hklm,
                r"SYSTEM\CurrentControlSet\Control\PriorityControl",
                "Win32PrioritySeparation",
            ),
            "dword:38",
        )],
    );
    expect_sets(
        "timer_resolution_requests",
        vec![(
            reg(
                Hive::Hklm,
                r"SYSTEM\CurrentControlSet\Control\Session Manager\kernel",
                "GlobalTimerResolutionRequests",
            ),
            "dword:1",
        )],
    );
    expect_sets(
        "mpo_off",
        vec![(
            reg(
                Hive::Hklm,
                r"SOFTWARE\Microsoft\Windows\Dwm",
                "OverlayTestMode",
            ),
            "dword:5",
        )],
    );
}

#[test]
fn power_settings_pin_the_explicit_scheme_guid_for_ac_and_dc() {
    expect_sets(
        "usb_selective_suspend_off",
        vec![
            (power(USB_SUBGROUP, USB_SETTING, true), "0"),
            (power(USB_SUBGROUP, USB_SETTING, false), "0"),
        ],
    );
    expect_sets(
        "pcie_link_state_off",
        vec![
            (power(PCIE_SUBGROUP, PCIE_SETTING, true), "0"),
            (power(PCIE_SUBGROUP, PCIE_SETTING, false), "0"),
        ],
    );
}

#[test]
fn power_plan_switches_use_the_known_scheme_guids() {
    expect_sets(
        "power_plan_balanced",
        vec![(StateKey::ActivePowerScheme, BALANCED)],
    );
    expect_sets(
        "power_plan_high_performance",
        vec![(StateKey::ActivePowerScheme, HIGH_PERF)],
    );
    expect_sets(
        "power_plan_current_ultimate",
        vec![(StateKey::ActivePowerScheme, ULTIMATE)],
    );
}

#[test]
fn tcp_tweaks_target_the_given_adapter_only() {
    expect_sets(
        "tcp_ack_frequency",
        vec![(
            reg(
                Hive::Hklm,
                &format!(
                    r"SYSTEM\CurrentControlSet\Services\Tcpip\Parameters\Interfaces\{ADAPTER}"
                ),
                "TcpAckFrequency",
            ),
            "dword:1",
        )],
    );
    expect_sets(
        "tcp_no_delay",
        vec![(
            reg(
                Hive::Hklm,
                &format!(
                    r"SYSTEM\CurrentControlSet\Services\Tcpip\Parameters\Interfaces\{ADAPTER}"
                ),
                "TCPNoDelay",
            ),
            "dword:1",
        )],
    );
    for id in ["tcp_ack_frequency", "tcp_no_delay"] {
        let s = spec(id);
        assert_eq!(s.cadence, Cadence::Standing);
        assert!(s.source.to_lowercase().contains("udp"), "{id} source");
    }
}

// ------------------------------------------------------------ adapter GUID handling

#[test]
fn adapter_guid_must_be_strict_braces_form() {
    let ok = [
        "{4D36E972-E325-11CE-BFC1-08002BE10318}",
        "{4d36e972-e325-11ce-bfc1-08002be10318}",
    ];
    for g in ok {
        let t = tcp_interface_tweaks(g);
        assert_eq!(t.len(), 2, "{g}");
        assert_eq!(all_for(&ctx(Some(g), None)).len(), all().len() + 2);
    }
    let bad = [
        "",
        " ",
        "{}",
        "4D36E972-E325-11CE-BFC1-08002BE10318",
        "{4D36E972-E325-11CE-BFC1-08002BE10318",
        "4D36E972-E325-11CE-BFC1-08002BE10318}",
        " {4D36E972-E325-11CE-BFC1-08002BE10318}",
        "{4D36E972-E325-11CE-BFC1-08002BE10318} ",
        "{4D36E972-E325-11CE-BFC1-08002BE1031}",
        "{4D36E972-E325-11CE-BFC1-08002BE103188}",
        "{4D36E972E325-11CE-BFC1-08002BE10318-}",
        "{4D36E972-E325-11CE-BFC1-08002BE1031G}",
        r"{4D36E972-E325-11CE-BFC1-08002BE10318}\..\Other",
        r"{4D36E972-E325-11CE-BFC1-08002BE10318}\x",
        "{4D36E972-E325-11CE-BFC1-08002BE10318}\n",
        "{\u{ff14}D36E972-E325-11CE-BFC1-08002BE10318}",
        "((4D36E972-E325-11CE-BFC1-08002BE10318))",
    ];
    for g in bad {
        assert!(tcp_interface_tweaks(g).is_empty(), "{g:?}");
        assert_eq!(all_for(&ctx(Some(g), None)).len(), all().len(), "{g:?}");
    }
    assert_eq!(all_for(&ctx(None, None)).len(), all().len());
    assert_eq!(all_for(&CatalogueContext::default()).len(), all().len());
}

#[test]
fn plain_all_never_contains_context_dependent_tweaks() {
    for s in all() {
        assert!(!s.id.starts_with("tcp_"), "{}", s.id);
        assert!(!s.id.starts_with("nic_"), "{}", s.id);
        assert!(
            !matches!(s.id, "usb_selective_suspend_off" | "pcie_link_state_off"),
            "{}",
            s.id
        );
    }
}

#[test]
fn power_tweaks_are_keyed_by_the_explicit_scheme_guid_never_the_alias() {
    // Any scheme GUID is used verbatim (lower-cased), for AC then DC.
    for scheme in [
        BALANCED,
        HIGH_PERF,
        ULTIMATE,
        "381B4222-F694-41F0-9685-FF5BB260DF2E",
    ] {
        let t = power_tweaks_for(scheme);
        let ids: Vec<&str> = t.iter().map(|s| s.id).collect();
        assert_eq!(ids, ["usb_selective_suspend_off", "pcie_link_state_off"]);
        for s in &t {
            assert_eq!(s.sets.len(), 2, "{}", s.id);
            let acs: Vec<bool> = s
                .sets
                .iter()
                .map(|(k, _)| match k {
                    StateKey::PowerSetting { scheme: sc, ac, .. } => {
                        assert_eq!(sc, &scheme.to_lowercase(), "{}", s.id);
                        *ac
                    }
                    other => panic!("{} {other:?}", s.id),
                })
                .collect();
            assert_eq!(acs, [true, false], "{}", s.id);
        }
    }
    // The alias and malformed text produce nothing.
    for bad in [
        "",
        "SCHEME_CURRENT",
        "scheme_current",
        "{381b4222-f694-41f0-9685-ff5bb260df2e}",
        " 381b4222-f694-41f0-9685-ff5bb260df2e",
        "381b4222-f694-41f0-9685-ff5bb260df2e ",
        "381b4222-f694-41f0-9685-ff5bb260df2e\n",
        "381b4222-f694-41f0-9685-ff5bb260df2",
        "381b4222-f694-41f0-9685-ff5bb260df2e0",
        "381b4222-f694-41f0-9685-ff5bb260df2g",
        "381b4222f694-41f0-9685-ff5bb260df2e-",
        "381b4222-f694-41f0-9685-ff5bb260df2e & calc",
        "\u{ff13}81b4222-f694-41f0-9685-ff5bb260df2e",
    ] {
        assert!(power_tweaks_for(bad).is_empty(), "{bad:?}");
        assert_eq!(all_for(&ctx(None, Some(bad))).len(), all().len(), "{bad:?}");
    }
    assert_eq!(all_for(&ctx(None, Some(BALANCED))).len(), all().len() + 2);
}

#[test]
fn scheme_alias_appears_in_no_key() {
    for s in full() {
        for (k, _) in &s.sets {
            for t in key_texts(k) {
                assert!(
                    !t.to_lowercase().contains("scheme_"),
                    "{} uses the alias {t:?}",
                    s.id
                );
            }
        }
    }
}

// ------------------------------------------------------------ conflicts

#[test]
fn hags_on_and_off_conflict_symmetrically() {
    assert!(conflicts("hags_on", "hags_off"));
    assert!(conflicts("hags_off", "hags_on"));
}

#[test]
fn power_plans_conflict_pairwise() {
    let plans = [
        "power_plan_balanced",
        "power_plan_high_performance",
        "power_plan_current_ultimate",
    ];
    for a in plans {
        for b in plans {
            if a != b {
                assert!(conflicts(a, b), "{a} vs {b}");
            }
        }
    }
}

#[test]
fn unrelated_tweaks_do_not_conflict() {
    assert!(!conflicts("hags_on", "gamedvr_off"));
    assert!(!conflicts("power_plan_balanced", "hags_on"));
    assert!(!conflicts(
        "power_plan_balanced",
        "usb_selective_suspend_off"
    ));
    assert!(!conflicts("mouse_accel_off", "mpo_off"));
    // A tweak does not conflict with itself, and unknown ids never conflict.
    assert!(!conflicts("hags_on", "hags_on"));
    assert!(!conflicts("hags_on", "nope"));
    assert!(!conflicts("nope", "also_nope"));
    assert!(!conflicts("", ""));
}

#[test]
fn conflicts_are_symmetric_for_every_pair() {
    let ids: Vec<&str> = full().iter().map(|s| s.id).collect();
    for a in &ids {
        for b in &ids {
            assert_eq!(conflicts(a, b), conflicts(b, a), "{a} / {b}");
        }
    }
}

#[test]
fn declared_conflicts_name_real_tweaks_and_never_themselves() {
    let ids: HashSet<&str> = full().iter().map(|s| s.id).collect();
    for e in entries() {
        for other in e.conflicts_with {
            assert!(
                ids.contains(other),
                "{} conflicts with unknown {other}",
                e.spec.id
            );
            assert_ne!(*other, e.spec.id);
        }
    }
}

#[test]
fn two_tweaks_sharing_a_key_must_conflict() {
    let specs = full();
    for (i, a) in specs.iter().enumerate() {
        for b in &specs[i + 1..] {
            // The profile-existence marker is shared on purpose: applying it
            // twice is idempotent and only the first writer's revert removes
            // the profile (see `nvprofile`).
            let shared = a
                .sets
                .iter()
                .any(|(ka, _)| !is_marker(ka) && b.sets.iter().any(|(kb, _)| ka == kb));
            if shared {
                assert!(conflicts(a.id, b.id), "{} and {} share a key", a.id, b.id);
            }
        }
    }
}

#[test]
fn no_key_repeats_within_one_spec() {
    for s in full() {
        let mut seen = HashSet::new();
        for (k, _) in &s.sets {
            assert!(seen.insert(k.clone()), "{} repeats {k:?}", s.id);
        }
    }
}

fn is_marker(k: &StateKey) -> bool {
    matches!(k, StateKey::NvDrs { setting, .. } if *setting == PROFILE_MARKER)
}

// ------------------------------------------------------------ round trips

#[test]
fn every_registry_value_round_trips_through_the_codec() {
    for s in full() {
        for (k, v) in &s.sets {
            if matches!(k, StateKey::Registry { .. }) {
                let decoded = RegValue::decode(v)
                    .unwrap_or_else(|| panic!("{} value {v:?} does not decode", s.id));
                assert_eq!(&decoded.encode(), v, "{}", s.id);
            }
        }
    }
}

#[test]
fn every_state_key_round_trips_through_its_text_form() {
    for s in full() {
        for (k, _) in &s.sets {
            let text = k
                .try_to_text()
                .unwrap_or_else(|| panic!("{} has an unserialisable key", s.id));
            assert_eq!(StateKey::from_text(&text).as_ref(), Some(k), "{}", s.id);
        }
    }
}

#[test]
fn power_values_are_decimal_u32_and_scheme_values_are_lowercase_guids() {
    for s in full() {
        for (k, v) in &s.sets {
            match k {
                StateKey::PowerSetting { .. } => {
                    assert!(
                        !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()),
                        "{} {v:?}",
                        s.id
                    );
                    assert!(v.parse::<u32>().is_ok(), "{} {v:?}", s.id);
                }
                StateKey::ActivePowerScheme => {
                    assert_eq!(v.len(), 36, "{}", s.id);
                    assert_eq!(v, &v.to_lowercase(), "{}", s.id);
                    assert!(
                        v.bytes().enumerate().all(|(i, b)| match i {
                            8 | 13 | 18 | 23 => b == b'-',
                            _ => b.is_ascii_hexdigit(),
                        }),
                        "{} {v:?}",
                        s.id
                    );
                }
                _ => {}
            }
        }
    }
}

// ------------------------------------------------------------ safety guardrails

const EXCLUDED: [&str; 10] = [
    "deviceguard",
    "hypervisorenforcedcodeintegrity",
    "defender",
    "secureboot",
    "secure boot",
    "tpm",
    "iommu",
    "hypervisorlaunchtype",
    "mitigation",
    "vbs",
];

#[test]
fn no_key_touches_vbs_defender_secure_boot_tpm_iommu_or_mitigations() {
    for s in full() {
        for (k, _) in &s.sets {
            for text in key_texts(k) {
                let lower = text.to_lowercase();
                for bad in EXCLUDED {
                    assert!(
                        !lower.contains(bad),
                        "{}: {text:?} contains excluded {bad:?}",
                        s.id
                    );
                }
            }
            if let StateKey::Registry { path, name, .. } = k {
                assert!(!is_forbidden_registry_path(path), "{}: {path}", s.id);
                assert!(
                    !is_forbidden_registry_path(&format!(r"{path}\{name}")),
                    "{}: {path}\\{name}",
                    s.id
                );
            }
        }
    }
}

use p0und_core::writeguard::{under, HKCU_ALLOWED_PREFIXES, HKLM_ALLOWED_PREFIXES};

#[test]
fn hklm_and_hkcu_paths_stay_on_the_allowlists() {
    for s in full() {
        for (k, _) in &s.sets {
            if let StateKey::Registry { hive, path, .. } = k {
                let (allowed, name): (&[&str], &str) = match hive {
                    Hive::Hklm => (&HKLM_ALLOWED_PREFIXES, "HKLM"),
                    Hive::Hkcu => (&HKCU_ALLOWED_PREFIXES, "HKCU"),
                };
                assert!(under(path, allowed), "{}: {name}\\{path} not allowed", s.id);
            }
        }
    }
}

#[test]
fn only_registry_power_keys_are_used_and_power_guids_are_allowlisted() {
    let power_ok: [(&str, &str); 2] = [(USB_SUBGROUP, USB_SETTING), (PCIE_SUBGROUP, PCIE_SETTING)];
    let schemes = [BALANCED, HIGH_PERF, ULTIMATE];
    for s in full() {
        for (k, v) in &s.sets {
            match k {
                StateKey::Registry { .. } | StateKey::ActivePowerScheme => {}
                StateKey::PowerSetting {
                    scheme,
                    subgroup,
                    setting,
                    ..
                } => {
                    assert_eq!(scheme, ACTIVE, "{}", s.id);
                    assert!(
                        power_ok.contains(&(subgroup.as_str(), setting.as_str())),
                        "{}",
                        s.id
                    );
                }
                // Part 2 key kinds have their own tests below.
                StateKey::ServiceRunning { .. } | StateKey::NvDrs { .. } => {}
                // Part 3 key kind: ids are an allowlist, see tests/netadvice.rs.
                StateKey::Shell { id } => {
                    assert!(
                        p0und_core::catalogue::network::SHELL_IDS.contains(&id.as_str()),
                        "{} uses shell id {id}",
                        s.id
                    );
                }
                other => panic!("{} uses an unexpected key kind {other:?}", s.id),
            }
            if matches!(k, StateKey::ActivePowerScheme) {
                assert!(schemes.contains(&v.as_str()), "{} {v}", s.id);
            }
        }
    }
}

// ============================================================ part 2: sessions, services, demote, NVIDIA profile

const SERVICE_TWEAKS: [(&str, &str, Evidence); 3] = [
    ("pause_windows_update", "wuauserv", Evidence::Plausible),
    ("pause_search_indexing", "WSearch", Evidence::Folklore),
    ("pause_delivery_optimization", "DoSvc", Evidence::Plausible),
];

#[test]
fn service_tweaks_stop_exactly_one_named_service_and_are_per_session_off_by_default() {
    for (id, service, evidence) in SERVICE_TWEAKS {
        let s = spec(id);
        assert_eq!(
            s.sets,
            vec![(
                StateKey::ServiceRunning {
                    name: service.to_string()
                },
                "stop".to_string()
            )],
            "{id}"
        );
        assert_eq!(s.cadence, Cadence::PerSession, "{id}");
        assert_eq!(s.risk, Risk::Low, "{id}");
        assert_eq!(s.evidence, evidence, "{id}");
        assert!(!s.default_enabled && !s.needs_reboot, "{id}");
        assert!(s.requires.is_empty(), "{id}");
        let lower = s.source.to_lowercase();
        assert!(
            lower.contains("unproven"),
            "{id}: the source must say the benefit is unproven"
        );
        // Windows can start these services again: the description says so.
        let d = description(id).unwrap().to_lowercase();
        assert!(
            d.contains("start") && (d.contains("trigger") || d.contains("again")),
            "{id}: {d}"
        );
        assert!(d.contains("restor"), "{id}: says the state is restored");
    }
}

/// Services that no tweak may ever name: anti-cheat and game services, and
/// Windows security and core services.
const FORBIDDEN_SERVICES: [&str; 22] = [
    "vgc",
    "vgk",
    "EasyAntiCheat",
    "EasyAntiCheat_EOS",
    "BEService",
    "BattlEye",
    "BEDaisy",
    "RiotClientServices",
    "EpicOnlineServices",
    "WinDefend",
    "WdNisSvc",
    "Sense",
    "SecurityHealthService",
    "wscsvc",
    "mpssvc",
    "BFE",
    "EventLog",
    "RpcSs",
    "DcomLaunch",
    "Winmgmt",
    "TrustedInstaller",
    "W32Time",
];

#[test]
fn is_forbidden_service_covers_the_deny_list_case_insensitively_with_wildcards() {
    for n in FORBIDDEN_SERVICES {
        for v in [
            n.to_string(),
            n.to_uppercase(),
            n.to_lowercase(),
            format!(" {n} "),
        ] {
            assert!(is_forbidden_service(&v), "{v:?}");
        }
    }
    for wildcard in [
        "EasyAntiCheatFoo",
        "EasyAntiCheat_Anything",
        "BattlEyeAnything",
        "RiotVanguard",
        "RiotClientUx",
        "EpicOnlineServicesFoo",
        "vgtray",
        "vgcFoo",
    ] {
        assert!(is_forbidden_service(wildcard), "{wildcard}");
    }
    // Blank fails closed; ordinary services are fine.
    assert!(is_forbidden_service(""));
    for ok in [
        "wuauserv", "WSearch", "DoSvc", "Spooler", "SysMain", "Audiosrv",
    ] {
        assert!(!is_forbidden_service(ok), "{ok}");
    }
}

#[test]
fn no_service_key_anywhere_in_the_catalogue_names_a_forbidden_service() {
    let mut service_keys = 0;
    for s in full() {
        for (k, _) in &s.sets {
            if let StateKey::ServiceRunning { name } = k {
                service_keys += 1;
                assert!(
                    !is_forbidden_service(name),
                    "{} names forbidden service {name:?}",
                    s.id
                );
                for bad in FORBIDDEN_SERVICES {
                    assert!(!name.eq_ignore_ascii_case(bad), "{} names {name:?}", s.id);
                }
            }
        }
    }
    assert_eq!(
        service_keys, 3,
        "only the three service tweaks stop services"
    );
}

#[test]
fn service_sources_name_no_third_party_tool_and_cite_no_unverified_page() {
    for (id, _, _) in SERVICE_TWEAKS {
        let lower = spec(id).source.to_lowercase();
        for tool in [
            "winutil",
            "chris titus",
            "razer",
            "cortex",
            "tronscript",
            "ccleaner",
            "bleachbit",
            "optimizer",
            "learn.microsoft.com",
        ] {
            assert!(!lower.contains(tool), "{id} mentions {tool}");
        }
    }
}

#[test]
fn demote_background_apps_is_controller_driven_and_never_a_process_key() {
    let s = spec("demote_background_apps");
    assert!(CONTROLLER_DRIVEN.contains(&"demote_background_apps"));
    assert!(s.sets.is_empty(), "per-process keys are built at run time");
    assert_eq!(s.cadence, Cadence::PerSession);
    assert!(!s.default_enabled && !s.needs_reboot);
    assert_eq!(s.risk, Risk::Low);
    assert_eq!(s.evidence, Evidence::Plausible);
    let src = s.source.to_lowercase();
    assert!(src.contains("unproven"));
    let d = description("demote_background_apps")
        .unwrap()
        .to_lowercase();
    assert!(d.contains("priority"));
    // Nothing else is controller-driven.
    assert_eq!(CONTROLLER_DRIVEN, ["demote_background_apps"]);
    for s in full() {
        for (k, _) in &s.sets {
            assert!(!matches!(k, StateKey::ProcSettings { .. }), "{}", s.id);
        }
    }
}

// ------------------------------------------------------------ NVIDIA driver settings table

#[test]
fn settings_table_has_the_five_entries_with_labels_and_the_verified_ids() {
    let got: Vec<(&str, &str, u32)> = NV_SETTINGS
        .iter()
        .map(|s| (s.slug, s.label, s.id))
        .collect();
    assert_eq!(
        got,
        vec![
            (
                "power_management_mode",
                "Power management mode",
                0x1057_EB71
            ),
            ("max_frame_rate", "Max frame rate", 0x1083_5002),
            ("shader_cache_size", "Shader cache size", 0x00AC_8497),
            (
                "threaded_optimization",
                "Threaded optimization",
                0x20C1_221E
            ),
            (
                "texture_filtering_quality",
                "Texture filtering quality",
                0x00CE_2691
            ),
        ]
    );
    // Header constant names, as printed in NvApiDriverSettings.h.
    let names: Vec<&str> = NV_SETTINGS.iter().map(|s| s.header_name).collect();
    assert_eq!(
        names,
        [
            "PREFERRED_PSTATE_ID",
            "FRL_FPS_ID",
            "PS_SHADERDISKCACHE_MAX_SIZE_ID",
            "OGL_THREAD_CONTROL_ID",
            "QUALITY_ENHANCEMENTS_ID",
        ]
    );
    // The extra Folklore entry: the pre-rendered-frames limit.
    assert_eq!(NV_LOW_LATENCY.slug, "low_latency_mode");
    assert_eq!(NV_LOW_LATENCY.id, 0x007B_A09E);
    assert_eq!(NV_LOW_LATENCY.header_name, "PRERENDERLIMIT_ID");
    assert_eq!(NV_LOW_LATENCY.evidence, Evidence::Folklore);
    assert!(!NV_LOW_LATENCY.in_default_profile);
    assert!(NV_LOW_LATENCY.citation.to_lowercase().contains("reflex"));
}

#[test]
fn every_setting_carries_a_citation_and_ids_are_unique_and_nonzero() {
    let mut seen = HashSet::new();
    for s in NV_SETTINGS.iter().chain([&NV_LOW_LATENCY]) {
        assert!(seen.insert(s.id), "{}", s.slug);
        assert_ne!(s.id, PROFILE_MARKER);
        assert!(
            s.citation.contains("NvApiDriverSettings.h")
                && s.citation.contains("github.com/NVIDIA/nvapi")
                && s.citation.contains(s.header_name),
            "{} needs a header citation: {}",
            s.slug,
            s.citation
        );
        assert!(!s.label.is_empty() && !s.value_note.is_empty());
    }
}

#[test]
fn only_plausible_settings_are_in_the_default_profile() {
    for s in NV_SETTINGS.iter().chain([&NV_LOW_LATENCY]) {
        assert_eq!(
            s.in_default_profile,
            s.evidence != Evidence::Folklore,
            "{}",
            s.slug
        );
    }
}

// ------------------------------------------------------------ NVIDIA profile key and names

#[test]
fn our_profile_names_are_p0und_game_only() {
    assert_eq!(profile_name(Game::Fortnite), "p0und-fortnite");
    assert_eq!(profile_name(Game::Valorant), "p0und-valorant");
    for ok in ["p0und-fortnite", "p0und-valorant"] {
        assert!(is_our_profile(ok), "{ok}");
        assert!(nvdrs_key(ok, PROFILE_MARKER).is_ok());
        assert!(nvdrs_key(ok, NV_SETTINGS[0].id).is_ok());
    }
    for not_ours in [
        "Fortnite",
        "Valorant",
        "Base Profile",
        "",
        "p0und-",
        "p0und-selftest",
        "p0und-fortnite ",
        "P0UND-FORTNITE",
        "p0und-fortnite-extra",
        "p0und_fortnite",
        "xp0und-fortnite",
    ] {
        assert!(!is_our_profile(not_ours), "{not_ours:?}");
    }
}

#[test]
fn the_base_and_global_profiles_and_malformed_names_can_never_be_keyed() {
    for bad in [
        "Base Profile",
        "base profile",
        "BASE PROFILE",
        "Global",
        "global",
        "Global Profile",
        "_GLOBAL_DRIVER_PROFILE (UserSpecified)",
        "_global_driver_profile",
        "",
        " ",
        " Fortnite",
        "Fortnite ",
        "Fort\0nite",
        "Fort\nnite",
    ] {
        assert!(!is_plausible_profile_name(bad), "{bad:?}");
        for setting in [NV_SETTINGS[0].id, PROFILE_MARKER] {
            assert!(
                matches!(nvdrs_key(bad, setting), Err(NvKeyError::ProfileName(_))),
                "{bad:?}"
            );
        }
    }
    // The driver's own limit: 2047 UTF-16 units.
    let longest = "a".repeat(MAX_PROFILE_NAME_UNITS);
    assert!(nvdrs_key(&longest, NV_SETTINGS[0].id).is_ok());
    let too_long = "a".repeat(MAX_PROFILE_NAME_UNITS + 1);
    assert!(nvdrs_key(&too_long, NV_SETTINGS[0].id).is_err());
}

#[test]
fn a_builtin_game_profile_can_be_keyed_for_table_settings_but_never_for_the_marker() {
    for builtin in ["Fortnite", "Valorant", "Some Other Name 2"] {
        for id in NV_SETTINGS.iter().map(|s| s.id).chain([NV_LOW_LATENCY.id]) {
            assert_eq!(
                nvdrs_key(builtin, id),
                Ok(StateKey::NvDrs {
                    profile: builtin.to_string(),
                    setting: id
                })
            );
        }
        // Creating, unbinding or deleting a built-in profile is not a thing.
        assert_eq!(
            nvdrs_key(builtin, PROFILE_MARKER),
            Err(NvKeyError::Marker(builtin.to_string()))
        );
        // Only the table's settings, whatever the profile.
        assert!(matches!(
            nvdrs_key(builtin, 0x1234),
            Err(NvKeyError::Setting(0x1234))
        ));
    }
}

#[test]
fn a_tweak_aimed_at_a_builtin_profile_has_no_marker_and_names_that_profile() {
    let cfg = NvProfileConfig {
        frame_cap: 237,
        include_low_latency: true,
    };
    for (game, builtin) in [(Game::Fortnite, "Fortnite"), (Game::Valorant, "Valorant")] {
        let whole = nvidia_profile_tweak_for(game, builtin, &cfg).unwrap();
        assert_eq!(whole.id, format!("nvidia_profile_{}", game.id()));
        assert_eq!(
            whole.sets,
            vec![
                (nvdrs_key(builtin, 0x1057_EB71).unwrap(), "1".to_string()),
                (nvdrs_key(builtin, 0x1083_5002).unwrap(), "237".to_string()),
                (
                    nvdrs_key(builtin, 0x00AC_8497).unwrap(),
                    "4294967295".to_string()
                ),
                (nvdrs_key(builtin, 0x007B_A09E).unwrap(), "1".to_string()),
            ]
        );
        assert_eq!(whole.requires, vec![Requirement::NvidiaGpu]);
        assert!(!whole.default_enabled);
        for (k, _) in &whole.sets {
            assert!(!is_marker(k), "{builtin}: no marker for a built-in profile");
        }
        let single = nvidia_setting_tweak_for(game, builtin, "shader_cache_size", &cfg).unwrap();
        assert_eq!(
            single.sets,
            vec![(
                nvdrs_key(builtin, 0x00AC_8497).unwrap(),
                "4294967295".to_string()
            )]
        );
        // The same id as the catalogue entry, so a verdict and a profile
        // entry still find it.
        assert_eq!(
            single.id,
            nvidia_setting_tweak(game, "shader_cache_size", &cfg)
                .unwrap()
                .id
        );
        // The catalogue entry for the own profile is unchanged.
        assert!(is_marker(&nvidia_profile_tweak(game, &cfg).sets[0].0));
    }
    // Targets that cannot be used.
    let cfg = NvProfileConfig::default();
    for bad in [
        "Base Profile",
        "Global",
        "",
        "p0und-valorant", // the other game's own profile
    ] {
        assert!(
            nvidia_profile_tweak_for(Game::Fortnite, bad, &cfg).is_err(),
            "{bad:?}"
        );
        assert!(
            nvidia_setting_tweak_for(Game::Fortnite, bad, "power_management_mode", &cfg).is_none(),
            "{bad:?}"
        );
    }
    // Its own profile name is the own-profile form (marker first).
    let own = nvidia_profile_tweak_for(Game::Fortnite, "p0und-fortnite", &cfg).unwrap();
    assert!(is_marker(&own.sets[0].0));
}

#[test]
fn only_known_setting_ids_and_the_marker_can_be_keyed() {
    for id in NV_SETTINGS
        .iter()
        .map(|s| s.id)
        .chain([NV_LOW_LATENCY.id, PROFILE_MARKER])
    {
        assert!(nvdrs_key("p0und-fortnite", id).is_ok(), "{id:#x}");
    }
    for id in [1, 0x1234, 0xFFFF_FFFF, 0x1057_EB70] {
        assert!(
            matches!(nvdrs_key("p0und-fortnite", id), Err(NvKeyError::Setting(_))),
            "{id:#x}"
        );
    }
}

#[test]
fn nvdrs_keys_round_trip_through_their_text_form() {
    for g in [Game::Fortnite, Game::Valorant] {
        for id in NV_SETTINGS
            .iter()
            .map(|s| s.id)
            .chain([NV_LOW_LATENCY.id, PROFILE_MARKER])
        {
            let k = nvdrs_key(&profile_name(g), id).unwrap();
            assert_eq!(
                k,
                StateKey::NvDrs {
                    profile: profile_name(g),
                    setting: id
                }
            );
            let text = k.try_to_text().unwrap();
            assert!(text.contains("NvDrs"), "{text}");
            assert_eq!(StateKey::from_text(&text), Some(k));
        }
    }
}

#[test]
fn profiles_bind_the_game_shipping_executable_file_name() {
    assert_eq!(
        exe_for_profile("p0und-fortnite").as_deref(),
        Some("FortniteClient-Win64-Shipping.exe")
    );
    assert_eq!(
        exe_for_profile("p0und-valorant").as_deref(),
        Some("VALORANT-Win64-Shipping.exe")
    );
    assert_eq!(exe_for_profile("Base Profile"), None);
    assert_eq!(exe_for_profile("p0und-selftest"), None);
    for g in [Game::Fortnite, Game::Valorant] {
        assert_eq!(exe_for_profile(&profile_name(g)), Some(g.process_image()));
    }
}

// ------------------------------------------------------------ NVIDIA profile tweaks

fn key_of(g: Game, id: u32) -> StateKey {
    nvdrs_key(&profile_name(g), id).unwrap()
}

#[test]
fn nvidia_profile_tweak_writes_the_marker_first_then_the_plausible_settings() {
    for (id, g) in [
        ("nvidia_profile_fortnite", Game::Fortnite),
        ("nvidia_profile_valorant", Game::Valorant),
    ] {
        let s = spec(id);
        assert_eq!(
            s.sets,
            vec![
                (key_of(g, PROFILE_MARKER), "1".to_string()),
                // PREFERRED_PSTATE_PREFER_MAX
                (key_of(g, 0x1057_EB71), "1".to_string()),
                // PS_SHADERDISKCACHE_MAX_SIZE_MAX
                (key_of(g, 0x00AC_8497), "4294967295".to_string()),
            ],
            "{id}: no frame cap is configured, no Folklore setting is included"
        );
        assert_eq!(s.evidence, Evidence::Plausible);
        assert_eq!(s.risk, Risk::Low);
        assert_eq!(s.cadence, Cadence::PerSession);
        assert!(!s.default_enabled && !s.needs_reboot);
        assert_eq!(s.requires, vec![Requirement::NvidiaGpu]);
        let src = s.source.to_lowercase();
        assert!(src.contains("nvapidriversettings.h") && src.contains("unproven"));
        assert!(src.contains("p0und-"), "says it is its own profile");
    }
}

#[test]
fn a_configured_frame_cap_and_low_latency_extend_the_profile_in_table_order() {
    let cfg = NvProfileConfig {
        frame_cap: 237,
        include_low_latency: true,
    };
    let s = nvidia_profile_tweak(Game::Valorant, &cfg);
    assert_eq!(s.id, "nvidia_profile_valorant");
    let g = Game::Valorant;
    assert_eq!(
        s.sets,
        vec![
            (key_of(g, PROFILE_MARKER), "1".to_string()),
            (key_of(g, 0x1057_EB71), "1".to_string()),
            (key_of(g, 0x1083_5002), "237".to_string()),
            (key_of(g, 0x00AC_8497), "4294967295".to_string()),
            (key_of(g, 0x007B_A09E), "1".to_string()),
        ]
    );
    // Zero means "no limit": nothing is written for it.
    let off = NvProfileConfig::default();
    assert_eq!(off.frame_cap, 0);
    assert!(nvidia_profile_tweak(g, &off)
        .sets
        .iter()
        .all(|(k, _)| *k != key_of(g, 0x1083_5002)));
    assert!(nvidia_setting_tweak(g, "max_frame_rate", &off).is_none());
    // A cap above the header's maximum (0x3ff) is not valid.
    let cap = |n| NvProfileConfig {
        frame_cap: n,
        include_low_latency: false,
    };
    assert!(cap(1024).validate().is_err());
    assert!(cap(1023).validate().is_ok());
    assert!(cap(0).validate().is_ok());
}

#[test]
fn each_setting_has_its_own_single_setting_tweak_for_the_bench_harness() {
    let expected: [(&str, u32, &str, Evidence); 6] = [
        (
            "power_management_mode",
            0x1057_EB71,
            "1",
            Evidence::Plausible,
        ),
        ("max_frame_rate", 0x1083_5002, "237", Evidence::Plausible),
        (
            "shader_cache_size",
            0x00AC_8497,
            "4294967295",
            Evidence::Plausible,
        ),
        (
            "threaded_optimization",
            0x20C1_221E,
            "1",
            Evidence::Folklore,
        ),
        // QUALITY_ENHANCEMENTS_HIGHPERFORMANCE
        (
            "texture_filtering_quality",
            0x00CE_2691,
            "20",
            Evidence::Folklore,
        ),
        ("low_latency_mode", 0x007B_A09E, "1", Evidence::Folklore),
    ];
    for g in [Game::Fortnite, Game::Valorant] {
        for (slug, id, value, evidence) in expected {
            let tid = format!("nvidia_{}_{}", g.id(), slug);
            let s = spec(&tid);
            assert_eq!(
                s.sets,
                vec![
                    (key_of(g, PROFILE_MARKER), "1".to_string()),
                    (key_of(g, id), value.to_string()),
                ],
                "{tid}"
            );
            assert_eq!(s.evidence, evidence, "{tid}");
            assert_eq!(s.requires, vec![Requirement::NvidiaGpu], "{tid}");
            assert_eq!(s.cadence, Cadence::PerSession);
            assert!(!s.default_enabled, "{tid}");
            let again = nvidia_setting_tweak(g, slug, &cap_cfg()).unwrap();
            assert_eq!(again.id, s.id);
        }
        assert!(nvidia_setting_tweak(g, "no_such_setting", &cap_cfg()).is_none());
    }
    // A single setting tweak conflicts with its game's whole profile, not
    // with the other game's.
    assert!(conflicts(
        "nvidia_profile_fortnite",
        "nvidia_fortnite_power_management_mode"
    ));
    assert!(conflicts(
        "nvidia_fortnite_shader_cache_size",
        "nvidia_profile_fortnite"
    ));
    assert!(!conflicts(
        "nvidia_profile_valorant",
        "nvidia_fortnite_power_management_mode"
    ));
    assert!(!conflicts(
        "nvidia_fortnite_power_management_mode",
        "nvidia_fortnite_shader_cache_size"
    ));
}

#[test]
fn low_latency_is_folklore_off_by_default_and_says_reflex_overrides_it() {
    for g in ["fortnite", "valorant"] {
        let id = format!("nvidia_{g}_low_latency_mode");
        let s = spec(&id);
        assert_eq!(s.evidence, Evidence::Folklore);
        assert!(!s.default_enabled);
        let lower = s.source.to_lowercase();
        assert!(
            lower.contains("reflex") && lower.contains("unproven"),
            "{id}"
        );
    }
}

#[test]
fn the_profile_marker_applies_and_reverts_through_the_engine() {
    // The journal model on a fake system: no profile -> the marker's original
    // is absent, so the revert removes it (the real backend then deletes the
    // profile). A profile that already existed stays.
    let dir = std::env::temp_dir().join(format!("p0und-cat-nv-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut j = Journal::open(&dir).unwrap();
    let mut sys = FakeSystem::new();
    let s = spec("nvidia_profile_fortnite");
    let marker = key_of(Game::Fortnite, PROFILE_MARKER);
    let scope = Scope::Session {
        game: Game::Fortnite,
    };
    let ids = Engine::new(&mut sys, &mut j).apply(&s, scope).unwrap();
    assert_eq!(ids.len(), 3);
    assert_eq!(sys.read(&marker).unwrap().as_deref(), Some("1"));
    let rep = Engine::new(&mut sys, &mut j).revert_where(|_| true);
    assert_eq!((rep.reverted, rep.failed.len()), (3, 0));
    for (k, _) in &s.sets {
        assert_eq!(sys.read(k).unwrap(), None, "{k:?} is gone again");
    }

    // The profile already exists with a driver value of our own setting.
    let mut sys = FakeSystem::new()
        .with(marker.clone(), "1")
        .with(key_of(Game::Fortnite, 0x1057_EB71), "0");
    Engine::new(&mut sys, &mut j).apply(&s, scope).unwrap();
    Engine::new(&mut sys, &mut j).revert_where(|_| true);
    assert_eq!(sys.read(&marker).unwrap().as_deref(), Some("1"));
    assert_eq!(
        sys.read(&key_of(Game::Fortnite, 0x1057_EB71))
            .unwrap()
            .as_deref(),
        Some("0")
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn nvidia_keys_touch_only_our_own_profiles_and_known_settings() {
    for s in full() {
        for (k, v) in &s.sets {
            if let StateKey::NvDrs { profile, setting } = k {
                assert!(s.id.starts_with("nvidia_"), "{}", s.id);
                assert!(is_our_profile(profile), "{}: {profile}", s.id);
                assert!(nvdrs_key(profile, *setting).is_ok(), "{}", s.id);
                assert!(
                    s.id.contains(&profile["p0und-".len()..]),
                    "{} writes the other game's profile",
                    s.id
                );
                assert!(v.parse::<u32>().is_ok(), "{} {v:?}", s.id);
            }
        }
        if s.id.starts_with("nvidia_") {
            assert!(
                matches!(&s.sets[0].0, StateKey::NvDrs { setting, .. } if *setting == PROFILE_MARKER),
                "{}: the marker comes first",
                s.id
            );
        }
    }
}

#[test]
fn nvidia_values_stay_inside_what_the_header_allows() {
    for s in full() {
        for (k, v) in &s.sets {
            let StateKey::NvDrs { setting, .. } = k else {
                continue;
            };
            let n: u32 = v.parse().unwrap();
            match *setting {
                0 => assert_eq!(n, 1),
                0x1057_EB71 => assert!(n <= 5, "PREFERRED_PSTATE_MAX is 5"),
                0x1083_5002 => assert!((1..=0x3ff).contains(&n), "FRL_FPS_MAX is 0x3ff"),
                _ => {}
            }
        }
    }
}

// ------------------------------------------------- per-game tweak ownership

#[test]
fn per_game_ids_name_their_game() {
    use p0und_core::catalogue::tweak_game;
    assert_eq!(
        tweak_game("nvidia_valorant_low_latency_mode"),
        Some(Game::Valorant)
    );
    assert_eq!(tweak_game("nvidia_profile_fortnite"), Some(Game::Fortnite));
    assert_eq!(
        tweak_game("dscp_game_traffic_valorant"),
        Some(Game::Valorant)
    );
    assert_eq!(tweak_game("gamedvr_off"), None);
    assert_eq!(tweak_game("pause_windows_update"), None);
    assert_eq!(tweak_game(""), None);
}

#[test]
fn every_catalogue_id_that_names_a_game_maps_to_that_game() {
    use p0und_core::catalogue::tweak_game;
    let mut per_game = 0;
    for spec in full() {
        let names: Vec<Game> = [Game::Fortnite, Game::Valorant]
            .into_iter()
            .filter(|g| spec.id.contains(g.id()))
            .collect();
        match names.as_slice() {
            [] => assert_eq!(tweak_game(spec.id), None, "{} names no game", spec.id),
            [g] => {
                per_game += 1;
                assert_eq!(tweak_game(spec.id), Some(*g), "{}", spec.id);
            }
            _ => panic!("{} names more than one game", spec.id),
        }
    }
    assert!(
        per_game >= 14,
        "expected the per-game NVIDIA and DSCP tweaks, got {per_game}"
    );
}

// ------------------------------------------------------------ laptops

/// Whether each power-setting key of the USB and PCI Express tweaks is for
/// mains power (`true`) or battery (`false`).
fn power_keys(portable: bool) -> Vec<bool> {
    all_for(&CatalogueContext {
        portable,
        ..ctx(Some(ADAPTER), Some(ACTIVE))
    })
    .iter()
    .filter(|s| s.id == "usb_selective_suspend_off" || s.id == "pcie_link_state_off")
    .flat_map(|s| s.sets.iter())
    .filter_map(|(k, _)| match k {
        StateKey::PowerSetting { ac, .. } => Some(*ac),
        _ => None,
    })
    .collect()
}

#[test]
fn on_a_desktop_power_tweaks_set_mains_and_battery_alike() {
    let keys = power_keys(false);
    assert!(keys.contains(&true) && keys.contains(&false), "{keys:?}");
}

#[test]
fn on_a_laptop_power_tweaks_leave_the_battery_settings_alone() {
    let keys = power_keys(true);
    assert!(!keys.is_empty(), "the tweaks still exist on a laptop");
    assert!(keys.iter().all(|ac| *ac), "only mains settings: {keys:?}");
}

#[test]
fn the_overlay_tweak_depends_on_what_drives_the_screen() {
    let mpo = find("mpo_off").unwrap();
    assert_eq!(mpo.requires, vec![Requirement::NvidiaDisplay]);
}
