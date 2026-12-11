//! Task 29: network tweaks (NIC properties, DSCP) and network advice.
//!
//! Data-only: nothing here touches a machine or runs PowerShell.

use std::collections::HashSet;

use p0und_core::catalogue::network::{
    adapter_allowed, dscp_shell_id, format_nic_value, is_valid_adapter_description,
    is_valid_interface_guid, is_valid_shell_value, parse_nic_value, qos_policy_name, shell_target,
    ShellTarget, DSCP_GAME_TRAFFIC, ID_NIC_EEE, ID_NIC_FLOW_CONTROL, ID_NIC_INTERRUPT_MODERATION,
    SHELL_IDS,
};
use p0und_core::catalogue::{all, all_for, conflicts, description, find, CatalogueContext};
use p0und_core::game::Game;
use p0und_core::netadvice::{driver_advice, router_guidance};
use p0und_core::netstats::{BufferbloatResult, PingSummary};
use p0und_core::state::StateKey;
use p0und_core::tweak::{Cadence, Evidence, Requirement, Risk, TweakSpec};

const REALTEK: &str = "Realtek PCIe Test Controller";
const NOT_REALTEK: &str = "Intel(R) Test Ethernet Controller";

const NIC_IDS: [&str; 3] = [
    "nic_interrupt_moderation_off",
    "nic_eee_off",
    "nic_flow_control_off",
];
const DSCP_IDS: [&str; 2] = ["dscp_game_traffic_fortnite", "dscp_game_traffic_valorant"];

fn ctx(nic: Option<&str>) -> CatalogueContext<'_> {
    CatalogueContext {
        nic_name: nic,
        portable: false,
        ..CatalogueContext::default()
    }
}

fn with_realtek() -> Vec<TweakSpec> {
    all_for(&ctx(Some(REALTEK)))
}

fn spec(id: &str) -> TweakSpec {
    with_realtek()
        .into_iter()
        .find(|s| s.id == id)
        .unwrap_or_else(|| panic!("no spec {id}"))
}

fn shell_ids_of(s: &TweakSpec) -> Vec<String> {
    s.sets
        .iter()
        .map(|(k, _)| match k {
            StateKey::Shell { id } => id.clone(),
            other => panic!("{} uses {other:?}", s.id),
        })
        .collect()
}

// ------------------------------------------------------------ router_guidance

fn ping(sent: u32, lost: u32, p99: f64) -> PingSummary {
    PingSummary {
        sent,
        lost,
        median_ms: p99 / 2.0,
        p99_ms: p99,
        jitter_ms: 1.0,
    }
}

fn bloat(idle_p99: f64, loaded_p99: f64) -> BufferbloatResult {
    BufferbloatResult {
        idle: ping(20, 0, idle_p99),
        loaded: ping(20, 0, loaded_p99),
        upload_bytes: 10_000_000,
        seconds: 10,
    }
}

#[test]
fn router_guidance_is_empty_for_ten_ms_and_present_for_eighty() {
    assert!(router_guidance(&bloat(20.0, 30.0)).is_empty());
    let g = router_guidance(&bloat(20.0, 100.0));
    assert!(!g.is_empty());
}

#[test]
fn router_guidance_boundary_is_strictly_greater_than_thirty() {
    assert!(router_guidance(&bloat(10.0, 40.0)).is_empty(), "exactly 30");
    assert!(
        router_guidance(&bloat(10.0, 40.5)).len() == 1,
        "30.5 is over"
    );
    assert!(router_guidance(&bloat(10.0, 39.999)).is_empty());
    // A negative increase (loaded faster than idle) is no bloat.
    assert!(router_guidance(&bloat(50.0, 20.0)).is_empty());
}

#[test]
fn router_guidance_names_the_numbers_sqm_and_the_users_router() {
    let g = router_guidance(&bloat(12.0, 95.0));
    assert_eq!(g.len(), 1);
    let t = &g[0];
    for want in ["12", "95", "83"] {
        assert!(t.contains(want), "{want} missing from {t}");
    }
    let lower = t.to_lowercase();
    assert!(lower.contains("sqm") && lower.contains("cake"), "{t}");
    assert!(lower.contains("router supports sqm"), "{t}");
    // Informational: the app changes nothing on the router.
    assert!(lower.contains("does not change"), "{t}");
}

#[test]
fn router_guidance_never_panics_and_is_empty_for_bad_numbers() {
    for (i, l) in [
        (f64::NAN, 100.0),
        (10.0, f64::NAN),
        (f64::INFINITY, 100.0),
        (10.0, f64::INFINITY),
        (f64::NEG_INFINITY, 100.0),
        (10.0, f64::NEG_INFINITY),
        (-5.0, 100.0),
        (10.0, -100.0),
        (f64::MAX, f64::MAX),
        (f64::MIN, f64::MAX),
    ] {
        assert!(router_guidance(&bloat(i, l)).is_empty(), "{i} {l}");
    }
    // Missing: nothing sent or every probe lost on either side.
    let mut b = bloat(10.0, 200.0);
    b.idle = ping(0, 0, 0.0);
    assert!(router_guidance(&b).is_empty());
    let mut b = bloat(10.0, 200.0);
    b.loaded = ping(20, 20, 0.0);
    assert!(router_guidance(&b).is_empty());
    let mut b = bloat(10.0, 200.0);
    b.idle = ping(20, 20, 0.0);
    assert!(router_guidance(&b).is_empty());
    assert!(router_guidance(&BufferbloatResult {
        idle: PingSummary::default(),
        loaded: PingSummary::default(),
        upload_bytes: 0,
        seconds: 0,
    })
    .is_empty());
}

// ------------------------------------------------------------ driver_advice

const TODAY: (i32, u32, u32) = (2026, 11, 12);

#[test]
fn driver_advice_flags_a_2024_date_for_a_fixed_today() {
    let a = driver_advice(REALTEK, "2024-07-15", TODAY).expect("flagged");
    assert!(a.contains(REALTEK) && a.contains("2024-07-15"), "{a}");
    assert!(a.contains("18"), "{a}");
    assert!(a.to_lowercase().contains("never installs"), "{a}");
}

#[test]
fn driver_advice_accepts_the_three_date_forms() {
    for d in ["2024-07-15", "20240715", "7/15/2024", "07/15/2024"] {
        assert!(driver_advice(REALTEK, d, TODAY).is_some(), "{d}");
    }
    // Trailing time of day, as Get-NetAdapter prints it.
    for d in [
        "7/15/2024 12:00:00 AM",
        "2024-07-15T00:00:00",
        "  2024-07-15  ",
    ] {
        assert!(driver_advice(REALTEK, d, TODAY).is_some(), "{d}");
    }
}

#[test]
fn driver_advice_boundary_is_strictly_older_than_eighteen_months() {
    // 2025-05-12 + 18 months = 2026-11-12 = today: not older.
    assert!(driver_advice(REALTEK, "2025-05-12", TODAY).is_none());
    assert!(driver_advice(REALTEK, "2025-05-11", TODAY).is_some());
    assert!(driver_advice(REALTEK, "2026-01-01", TODAY).is_none());
    // A driver dated in the future is not old.
    assert!(driver_advice(REALTEK, "2027-01-01", TODAY).is_none());
}

#[test]
fn driver_advice_is_none_for_unparsable_dates() {
    for d in [
        "",
        " ",
        "yesterday",
        "2024-13-40",
        "13/40/2024",
        "2024/07/15",
        "7/15/24",
        "\u{0}",
        "99999999",
        "0/0/0000",
    ] {
        assert_eq!(driver_advice(REALTEK, d, TODAY), None, "{d:?}");
    }
}

#[test]
fn driver_advice_cleans_odd_nic_text() {
    let a = driver_advice("Evil\n\u{1b}[31mNIC\u{0}", "2020-01-01", TODAY).expect("flagged");
    assert!(!a.chars().any(|c| c.is_control()), "{a:?}");
}

// ------------------------------------------------------------ catalogue: NIC tweaks

#[test]
fn nic_tweaks_exist_only_for_a_realtek_nic() {
    let base = all().len();
    assert_eq!(with_realtek().len(), base + 3);
    for id in NIC_IDS {
        assert!(find(id).is_none(), "{id} must not be in the plain list");
        assert!(with_realtek().iter().any(|s| s.id == id), "{id}");
        assert!(description(id).is_some_and(|d| d.len() > 20), "{id}");
    }
    for nic in [Some(NOT_REALTEK), Some(""), None, Some("   ")] {
        let ids: Vec<&str> = all_for(&ctx(nic)).iter().map(|s| s.id).collect();
        for id in NIC_IDS {
            assert!(!ids.contains(&id), "{id} offered for {nic:?}");
        }
    }
    // Case-insensitive, as `hw::satisfied` is.
    assert_eq!(
        all_for(&ctx(Some("REALTEK PCIe test controller"))).len(),
        base + 3
    );
}

#[test]
fn a_realtek_name_that_fails_the_adapter_check_adds_nothing() {
    for bad in [
        "Realtek 'x'",
        "Realtek\nController",
        "Realtek $(calc)",
        "Realtek; calc",
        "Realtek|calc",
    ] {
        assert_eq!(all_for(&ctx(Some(bad))).len(), all().len(), "{bad:?}");
    }
}

#[test]
fn nic_tweaks_require_realtek_nic_and_are_standing_low_risk_off() {
    for id in NIC_IDS {
        let s = spec(id);
        assert_eq!(s.requires, vec![Requirement::RealtekNic], "{id}");
        assert_eq!(s.cadence, Cadence::Standing, "{id}");
        assert_eq!(s.risk, Risk::Low, "{id}");
        assert!(!s.default_enabled && !s.needs_reboot, "{id}");
        assert_eq!(s.sets.len(), 1, "{id}");
        let src = s.source.to_lowercase();
        let desc = description(id).unwrap().to_lowercase();
        for (what, t) in [("source", &src), ("description", &desc)] {
            assert!(t.contains("never"), "{id} {what}: {t}");
            assert!(t.contains("game start"), "{id} {what}: {t}");
        }
        assert!(desc.contains("link"), "{id}: says the link drops");
    }
}

#[test]
fn nic_tweak_keys_and_values_are_pinned() {
    let want = [
        ("nic_interrupt_moderation_off", ID_NIC_INTERRUPT_MODERATION),
        ("nic_eee_off", ID_NIC_EEE),
        ("nic_flow_control_off", ID_NIC_FLOW_CONTROL),
    ];
    assert_eq!(ID_NIC_INTERRUPT_MODERATION, "nic.interrupt_moderation");
    assert_eq!(ID_NIC_EEE, "nic.eee");
    assert_eq!(ID_NIC_FLOW_CONTROL, "nic.flow_control");
    for (tweak, shell) in want {
        assert_eq!(
            spec(tweak).sets,
            vec![(
                StateKey::Shell {
                    id: shell.to_string()
                },
                "0".to_string()
            )],
            "{tweak}"
        );
    }
}

#[test]
fn nic_evidence_labels_are_honest() {
    assert_eq!(
        spec("nic_interrupt_moderation_off").evidence,
        Evidence::Plausible
    );
    assert_eq!(spec("nic_eee_off").evidence, Evidence::Plausible);
    let fc = spec("nic_flow_control_off");
    assert_eq!(fc.evidence, Evidence::Folklore);
    let s = fc.source.to_lowercase();
    assert!(s.contains("unproven") || s.contains("undocumented"));
    for id in NIC_IDS {
        let s = spec(id).source.to_lowercase();
        assert!(!s.contains("we measured"), "{id}");
    }
}

// ------------------------------------------------------------ catalogue: DSCP

#[test]
fn dscp_value_is_pinned_to_46() {
    assert_eq!(DSCP_GAME_TRAFFIC, 46);
    for (id, game) in [
        ("dscp_game_traffic_fortnite", Game::Fortnite),
        ("dscp_game_traffic_valorant", Game::Valorant),
    ] {
        let s = find(id).unwrap_or_else(|| panic!("{id} is a plain-list tweak"));
        assert_eq!(
            s.sets,
            vec![(
                StateKey::Shell {
                    id: dscp_shell_id(game).to_string()
                },
                "46".to_string()
            )],
            "{id}"
        );
    }
    assert_eq!(dscp_shell_id(Game::Fortnite), "qos.dscp.fortnite");
    assert_eq!(dscp_shell_id(Game::Valorant), "qos.dscp.valorant");
    assert_eq!(qos_policy_name(Game::Fortnite), "p0und-fortnite");
    assert_eq!(qos_policy_name(Game::Valorant), "p0und-valorant");
}

#[test]
fn dscp_specs_never_contain_a_game_executable_path() {
    for id in DSCP_IDS {
        let s = find(id).unwrap();
        // Prose (title, source, description): no separators, no launcher
        // directories.
        let prose = [s.title, s.source, description(id).unwrap()];
        // Structured text (ids, keys, values): additionally no colon at all,
        // so no drive letter.
        let mut structured = vec![s.id.to_string()];
        for (k, v) in &s.sets {
            structured.push(v.clone());
            structured.push(k.to_text());
            match k {
                StateKey::Shell { id } => structured.push(id.clone()),
                other => panic!("{id}: {other:?}"),
            }
        }
        for t in prose
            .iter()
            .map(|t| t.to_string())
            .chain(structured.clone())
        {
            assert!(!t.contains('\\'), "{id} has a backslash: {t}");
            assert!(!t.contains('/'), "{id} has a slash: {t}");
            assert!(!t.to_lowercase().contains("riot games"), "{id}: {t}");
            assert!(!t.to_lowercase().contains("epic games"), "{id}: {t}");
        }
        for t in &structured {
            // The key's JSON text has ':' after its field names; strip that
            // wrapper by checking the id and value texts, and the JSON for a
            // letter-colon-separator drive pattern.
            assert!(!t.contains(":\\") && !t.contains(":/"), "{id}: {t}");
            if !t.starts_with('{') {
                assert!(!t.contains(':'), "{id}: {t}");
            }
        }
    }
    // The key and value carry no executable name either: only the table does.
    for g in [Game::Fortnite, Game::Valorant] {
        assert!(!dscp_shell_id(g).to_lowercase().contains(".exe"));
        assert!(!qos_policy_name(g).to_lowercase().contains(".exe"));
    }
}

#[test]
fn dscp_tweaks_are_standing_low_risk_folklore_off_by_default() {
    for id in DSCP_IDS {
        let s = find(id).unwrap();
        assert_eq!(s.cadence, Cadence::Standing, "{id}");
        assert_eq!(s.risk, Risk::Low, "{id}");
        assert_eq!(s.evidence, Evidence::Folklore, "{id}");
        assert!(!s.default_enabled && !s.needs_reboot, "{id}");
        assert!(s.requires.is_empty(), "{id}");
        let src = s.source.to_lowercase();
        assert!(
            src.contains("router") && src.contains("unproven"),
            "{id}: {src}"
        );
        // Only the executable FILE NAME is named.
        let game = if id.ends_with("fortnite") {
            Game::Fortnite
        } else {
            Game::Valorant
        };
        assert!(
            description(id).unwrap().contains(&game.process_image()),
            "{id}"
        );
        // Both tweaks may be on together (separate policies).
        for other in DSCP_IDS {
            assert!(!conflicts(id, other));
        }
    }
}

// ------------------------------------------------------------ shell id allowlist

#[test]
fn shell_ids_are_a_fixed_allowlist() {
    assert_eq!(
        SHELL_IDS,
        [
            "nic.interrupt_moderation",
            "nic.eee",
            "nic.flow_control",
            "qos.dscp.fortnite",
            "qos.dscp.valorant",
        ]
    );
    for id in SHELL_IDS {
        assert!(shell_target(id).is_some(), "{id}");
    }
    match shell_target("nic.eee") {
        Some(ShellTarget::NicProperty { keyword, values }) => {
            assert_eq!(keyword, "*EEE");
            assert_eq!(values, ["0", "1"]);
        }
        other => panic!("{other:?}"),
    }
    match shell_target("nic.flow_control") {
        Some(ShellTarget::NicProperty { keyword, values }) => {
            assert_eq!(keyword, "*FlowControl");
            assert_eq!(values, ["0", "1", "2", "3", "4"]);
        }
        other => panic!("{other:?}"),
    }
    match shell_target("nic.interrupt_moderation") {
        Some(ShellTarget::NicProperty { keyword, values }) => {
            assert_eq!(keyword, "*InterruptModeration");
            assert_eq!(values, ["0", "1"]);
        }
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        shell_target("qos.dscp.fortnite"),
        Some(ShellTarget::QosDscp {
            game: Game::Fortnite
        })
    ));
}

#[test]
fn unknown_or_tampered_shell_ids_have_no_target() {
    for bad in [
        "",
        " ",
        "x",
        "NIC.EEE",
        "nic.eee ",
        " nic.eee",
        "nic.eee\n",
        "nic.",
        "nic.eee; calc",
        "nic.eee'",
        "qos.dscp.",
        "qos.dscp.other",
        "qos.dscp.fortnite.exe",
        r"qos.dscp.C:\Games\Fortnite\FortniteClient-Win64-Shipping.exe",
        "qos.dscp.FortniteClient-Win64-Shipping.exe",
        "nic.*",
        "nic.eee\u{0}",
        "Get-Process",
    ] {
        assert!(shell_target(bad).is_none(), "{bad:?}");
    }
}

#[test]
fn every_shell_key_in_the_populated_catalogue_is_on_the_allowlist() {
    let mut seen = HashSet::new();
    let mut count = 0;
    for s in with_realtek() {
        for (k, v) in &s.sets {
            if let StateKey::Shell { id } = k {
                count += 1;
                assert!(SHELL_IDS.contains(&id.as_str()), "{}: {id}", s.id);
                assert!(is_valid_shell_value(id, v), "{}: {id}={v}", s.id);
                assert!(seen.insert(id.clone()), "{id} used twice");
            }
        }
    }
    assert_eq!(count, 5);
}

#[test]
fn ids_are_unique_across_the_populated_catalogue() {
    let specs = with_realtek();
    let mut seen = HashSet::new();
    for s in &specs {
        assert!(seen.insert(s.id), "duplicate {}", s.id);
    }
    for id in NIC_IDS.iter().chain(&DSCP_IDS) {
        assert!(seen.contains(id), "{id}");
        let s = specs.iter().find(|s| s.id == *id).unwrap();
        assert!(shell_ids_of(s).len() == 1);
    }
}

// ------------------------------------------------------------ validators

#[test]
fn adapter_description_validator_accepts_ordinary_names() {
    for ok in [
        "Realtek Gaming 2.5GbE Family Controller",
        "Realtek PCIe 2.5GbE Family Controller #2",
        "Intel(R) Ethernet Controller I225-V",
        "Ethernet_1",
        "A",
        "Realtek PCIe GbE Family Controller",
    ] {
        assert!(is_valid_adapter_description(ok), "{ok}");
    }
    assert!(is_valid_adapter_description(&"a".repeat(120)));
}

#[test]
fn adapter_description_validator_rejects_injection_and_oddities() {
    let long = "a".repeat(121);
    let cases: Vec<&str> = vec![
        "",
        " ",
        "  Ethernet",
        "Ethernet  ",
        "Eth'ernet",
        "Eth\"ernet",
        "Eth`ernet",
        "Eth$ernet",
        "$(calc)",
        "$env:P0UND_ARG1",
        "Eth;ernet",
        "Eth|ernet",
        "Eth&ernet",
        "Eth>out",
        "Eth<in",
        "Eth\nernet",
        "Eth\rernet",
        "Eth\ternet",
        "Eth\u{0}ernet",
        "Eth{ernet}",
        "Eth[0]",
        "Eth*",
        "Eth?",
        "Eth%ernet%",
        "Eth,ernet",
        "Eth=ernet",
        "Eth\\ernet",
        "Eth/ernet",
        "Eth:ernet",
        "Eth@ernet",
        "Eth!ernet",
        "Eth~ernet",
        "Eth^ernet",
        "\u{201c}Ethernet\u{201d}",
        "\u{2018}Ethernet\u{2019}",
        "\u{ff1b}Ethernet",
        "\u{e9}thernet",
        "Ethernet -Name x",
        "'; calc; '",
        "\"; calc; \"",
        &long,
    ];
    // "Ethernet -Name x" is plain letters, hyphen and spaces: allowed by the
    // character set (it is only ever passed as data), so it is not a reject.
    for bad in cases.iter().filter(|c| **c != "Ethernet -Name x") {
        assert!(!is_valid_adapter_description(bad), "{bad:?}");
    }
    assert!(is_valid_adapter_description("Ethernet -Name x"));
}

#[test]
fn shell_values_come_from_a_closed_set_per_id() {
    for (id, ok, bad) in [
        (
            "nic.interrupt_moderation",
            vec!["0", "1"],
            vec!["2", "-1", "", "01", " 0", "0 ", "Disabled", "0;calc", "1\n"],
        ),
        (
            "nic.eee",
            vec!["0", "1"],
            vec!["2", "-1", "", "00", "true", "$true"],
        ),
        (
            "nic.flow_control",
            vec!["0", "1", "2", "3", "4"],
            vec!["5", "-1", "", "03", "Rx", "3 "],
        ),
        (
            "qos.dscp.fortnite",
            vec!["0", "46", "63", "8"],
            vec![
                "64", "-1", "", "046", "+46", "46.0", "0x2e", "255", "46;calc", " 46",
            ],
        ),
        ("qos.dscp.valorant", vec!["46"], vec!["99", "abc", "4 6"]),
    ] {
        for v in ok {
            assert!(is_valid_shell_value(id, v), "{id}={v}");
        }
        for v in bad {
            assert!(!is_valid_shell_value(id, v), "{id}={v:?}");
        }
    }
    // An unknown id never accepts any value.
    assert!(!is_valid_shell_value("nic.other", "0"));
    assert!(!is_valid_shell_value("", ""));
}

// ------------------------------------------------------------ safety rules extended to Shell ids

#[test]
fn shell_ids_name_no_excluded_area_and_no_anticheat_or_game_file() {
    let excluded = [
        "deviceguard",
        "hypervisorenforcedcodeintegrity",
        "defender",
        "secureboot",
        "secure boot",
        "tpm",
        "iommu",
        "mitigation",
        "vbs",
        "easyanticheat",
        "battleye",
        "vgc",
        "vgk",
        "riot",
        "epic",
    ];
    for id in SHELL_IDS {
        let lower = id.to_lowercase();
        for bad in excluded {
            assert!(!lower.contains(bad), "{id} contains {bad}");
        }
        assert!(
            id.bytes()
                .all(|b| b.is_ascii_lowercase() || b == b'.' || b == b'_'),
            "{id}"
        );
    }
}

#[test]
fn shell_tweaks_use_only_shell_keys() {
    for s in with_realtek() {
        if NIC_IDS.contains(&s.id) || DSCP_IDS.contains(&s.id) {
            assert!(
                s.sets
                    .iter()
                    .all(|(k, _)| matches!(k, StateKey::Shell { .. })),
                "{}",
                s.id
            );
        } else {
            assert!(
                s.sets
                    .iter()
                    .all(|(k, _)| !matches!(k, StateKey::Shell { .. })),
                "{} unexpectedly uses a Shell key",
                s.id
            );
        }
    }
}

// ------------------------------------------------------------ adapter identity (fix round 1)

const GUID: &str = "{4D36E972-E325-11CE-BFC1-08002BE10318}";

#[test]
fn interface_guid_validator_is_strict_braced_hex() {
    for ok in [
        GUID,
        "{4d36e972-e325-11ce-bfc1-08002be10318}",
        "{00000000-0000-0000-0000-000000000000}",
    ] {
        assert!(is_valid_interface_guid(ok), "{ok}");
    }
    for bad in [
        "",
        "{}",
        "4D36E972-E325-11CE-BFC1-08002BE10318",
        "{4D36E972-E325-11CE-BFC1-08002BE10318",
        "4D36E972-E325-11CE-BFC1-08002BE10318}",
        " {4D36E972-E325-11CE-BFC1-08002BE10318}",
        "{4D36E972-E325-11CE-BFC1-08002BE10318} ",
        "{4D36E972-E325-11CE-BFC1-08002BE10318}\n",
        "{4D36E972-E325-11CE-BFC1-08002BE1031G}",
        "{4D36E972-E325-11CE-BFC1-08002BE103188}",
        "{4D36E972-E325-11CE-BFC1-08002BE1031}",
        "{4D36E972E325-11CE-BFC1-08002BE10318-}",
        "{4D36E972-E325-11CE-BFC1-08002BE10318}'; calc; '",
        "{4D36E972-E325-11CE-BFC1-08002BE10318};calc",
        "{4D36E972-E325-11CE-BFC1-08002BE10318}|{4D36E972-E325-11CE-BFC1-08002BE10318}",
        "{$(calc)6E972-E325-11CE-BFC1-08002BE10318}",
        "{`4D36E972-E325-11CE-BFC1-08002BE10318}",
        "{\u{ff14}D36E972-E325-11CE-BFC1-08002BE10318}",
        "{4D36E972-E325-11CE-BFC1-08002BE10318}\u{0}",
        "{*}",
    ] {
        assert!(!is_valid_interface_guid(bad), "{bad:?}");
    }
}

#[test]
fn nic_value_parser_accepts_bare_and_guid_forms_only() {
    assert_eq!(parse_nic_value("0"), Some(("0", None)));
    assert_eq!(parse_nic_value("4"), Some(("4", None)));
    let t = format!("1|{GUID}");
    assert_eq!(parse_nic_value(&t), Some(("1", Some(GUID))));
    assert_eq!(format_nic_value("1", GUID), t);
    for bad in [
        "",
        "|",
        "0|",
        "|{4D36E972-E325-11CE-BFC1-08002BE10318}",
        "0|garbage",
        "0|{4D36E972-E325-11CE-BFC1-08002BE1031}",
        "0||{4D36E972-E325-11CE-BFC1-08002BE10318}",
        "0|{4D36E972-E325-11CE-BFC1-08002BE10318}|x",
        "0|{4D36E972-E325-11CE-BFC1-08002BE10318} ",
        " 0|{4D36E972-E325-11CE-BFC1-08002BE10318}",
        "x|{4D36E972-E325-11CE-BFC1-08002BE10318}",
        "0;calc|{4D36E972-E325-11CE-BFC1-08002BE10318}",
        "0|{4D36E972-E325-11CE-BFC1-08002BE10318};calc",
        "garbage",
        "0 1",
        "-1",
        "1234",
    ] {
        assert_eq!(parse_nic_value(bad), None, "{bad:?}");
    }
}

#[test]
fn nic_shell_values_may_carry_a_guid_but_dscp_values_may_not() {
    let t0 = format!("0|{GUID}");
    let t1 = format!("1|{GUID}");
    let t5 = format!("5|{GUID}");
    for id in ["nic.interrupt_moderation", "nic.eee", "nic.flow_control"] {
        assert!(is_valid_shell_value(id, "0"), "{id}");
        assert!(is_valid_shell_value(id, &t0), "{id}");
        assert!(is_valid_shell_value(id, &t1), "{id}");
        assert!(!is_valid_shell_value(id, &t5), "{id}: 5 is not a value");
        assert!(!is_valid_shell_value(id, "0|nope"), "{id}");
    }
    assert!(!is_valid_shell_value("nic.eee", &format!("2|{GUID}")));
    assert!(is_valid_shell_value(
        "nic.flow_control",
        &format!("4|{GUID}")
    ));
    assert!(!is_valid_shell_value(
        "qos.dscp.fortnite",
        &format!("46|{GUID}")
    ));
}

#[test]
fn only_a_realtek_adapter_may_be_written() {
    assert!(adapter_allowed("Realtek PCIe Test Controller"));
    assert!(adapter_allowed(
        "REALTEK Gaming 2.5GbE Family Controller #2"
    ));
    for no in [
        "",
        "Intel(R) Test Ethernet Controller",
        "Killer E3100",
        "Realtek\n",
        "Realtek 'x'",
        "Realtek $(calc)",
        "Microsoft Hyper-V Network Adapter",
    ] {
        assert!(!adapter_allowed(no), "{no:?}");
    }
}
