//! Live tests for the `Shell` backend and the PowerShell helper. Ignored by
//! default and a no-op unless `P0UND_LIVE=1`.
//!
//! READ-ONLY: only `Get-` cmdlets and the PowerShell parser run. Nothing here
//! calls `write` or `remove`, creates a QoS policy or changes an adapter.

use std::time::{Duration, Instant};

use p0und_core::catalogue::network::{
    adapter_allowed, dscp_shell_id, is_valid_interface_guid, parse_nic_value, SHELL_IDS,
};
use p0und_core::game::Game;
use p0und_core::state::{StateKey, SysError, SystemState};
use p0und_win::pshell::{run_script, PsError};
use p0und_win::shellstate::SCRIPTS;
use p0und_win::sysstate::WinSystem;

fn live() -> bool {
    std::env::var("P0UND_LIVE").as_deref() == Ok("1")
}

fn shell(id: &str) -> StateKey {
    StateKey::Shell { id: id.to_string() }
}

/// Every template parses as PowerShell (the parser only reads the text; it
/// runs nothing).
#[test]
#[ignore = "live: starts PowerShell to PARSE the fixed scripts; set P0UND_LIVE=1"]
fn every_fixed_script_parses() {
    if !live() {
        return;
    }
    const PARSE: &str = "$e = $null; $t = $null; \
        [void][System.Management.Automation.Language.Parser]::ParseInput($env:P0UND_ARG1, [ref]$t, [ref]$e); \
        [Console]::Out.Write(@($e).Count)";
    for s in SCRIPTS {
        let out = run_script(PARSE, &[("P0UND_ARG1", s)], Duration::from_secs(10)).unwrap();
        assert!(out.success(), "{}", out.stderr);
        assert_eq!(out.stdout.trim(), "0", "parse errors in: {s}");
    }
}

/// Reads the three NIC properties and the two QoS policies. A property the
/// driver does not expose is NotFound (not applicable), which is fine.
#[test]
#[ignore = "live: read-only Get-NetAdapterAdvancedProperty / Get-NetQosPolicy; set P0UND_LIVE=1"]
fn read_only_nic_properties_and_qos_policies() {
    if !live() {
        return;
    }
    let sys = WinSystem::new();
    for id in SHELL_IDS {
        match sys.read(&shell(id)) {
            Ok(Some(v)) if id.starts_with("nic.") => {
                // "<registry value>|{InterfaceGuid}": print the value only.
                let (value, guid) = parse_nic_value(&v).expect("value|guid");
                assert!(is_valid_interface_guid(guid.expect("guid")));
                println!("{id} = {value} (adapter guid returned)");
            }
            Ok(v) => println!("{id} = {v:?}"),
            Err(SysError::NotFound(m)) | Err(SysError::Unsupported(m)) => {
                println!("{id}: not applicable on this PC ({m})")
            }
            Err(e) => panic!("{id}: {e}"),
        }
    }
    // With nothing created by this app, both policies are absent.
    for g in [Game::Fortnite, Game::Valorant] {
        let v = sys.read(&shell(dscp_shell_id(g))).unwrap();
        println!("{} policy: {v:?}", g.id());
        if let Some(d) = v {
            assert!(d.parse::<u8>().unwrap() <= 63);
        }
    }
}

/// An unknown id is refused before any script runs, for all three calls.
#[test]
#[ignore = "live: set P0UND_LIVE=1"]
fn unknown_shell_ids_are_refused() {
    if !live() {
        return;
    }
    let mut sys = WinSystem::new();
    let k = shell("nic.not_on_the_list");
    assert!(matches!(sys.read(&k), Err(SysError::Unsupported(_))));
    assert!(matches!(sys.write(&k, "0"), Err(SysError::Unsupported(_))));
    assert!(matches!(sys.remove(&k), Err(SysError::Unsupported(_))));
}

/// The helper ends its own child after the limit and reports a timeout.
#[test]
#[ignore = "live: starts and ends a throwaway PowerShell child; set P0UND_LIVE=1"]
fn a_runaway_script_is_ended_after_the_limit() {
    if !live() {
        return;
    }
    let started = Instant::now();
    let r = run_script("Start-Sleep -Seconds 30", &[], Duration::from_millis(1500));
    assert!(matches!(r, Err(PsError::TimedOut)), "{r:?}");
    assert!(started.elapsed() < Duration::from_secs(10));
}

/// Environment variables arrive intact, including quotes and `$`, which is
/// the reason the dynamic inputs travel that way.
#[test]
#[ignore = "live: starts a PowerShell child that only echoes; set P0UND_LIVE=1"]
fn environment_values_arrive_verbatim() {
    if !live() {
        return;
    }
    let nasty = "a'b\"c$d`e;f|g (h) #i";
    let out = run_script(
        "[Console]::Out.Write($env:P0UND_ARG1)",
        &[("P0UND_ARG1", nasty)],
        Duration::from_secs(10),
    )
    .unwrap();
    assert!(out.success(), "{}", out.stderr);
    assert_eq!(out.stdout, nasty);
}

/// The read-only resolve script finds the primary adapter by description and
/// again by its GUID, with the same answer, and the Realtek decision is made
/// on its description.
#[test]
#[ignore = "live: read-only Get-NetAdapter; set P0UND_LIVE=1"]
fn the_adapter_resolves_by_description_and_by_guid() {
    if !live() {
        return;
    }
    let Some(desc) = p0und_win::hwdetect::primary_nic_description() else {
        println!("no wired adapter found; nothing to resolve");
        return;
    };
    let resolve = SCRIPTS[0];
    let by_desc = run_script(
        resolve,
        &[("P0UND_ARG1", &desc), ("P0UND_ARG4", "")],
        Duration::from_secs(10),
    )
    .unwrap();
    assert!(by_desc.success(), "{}", by_desc.stderr);
    let (guid, found_desc) = by_desc.stdout.split_once('|').expect("guid|description");
    assert!(is_valid_interface_guid(guid));
    assert_eq!(found_desc, desc);
    let by_guid = run_script(
        resolve,
        &[("P0UND_ARG1", ""), ("P0UND_ARG4", guid)],
        Duration::from_secs(10),
    )
    .unwrap();
    assert!(by_guid.success(), "{}", by_guid.stderr);
    assert_eq!(by_guid.stdout, by_desc.stdout);
    // A GUID that does not exist is "not found" (exit 3), not an error.
    let none = run_script(
        resolve,
        &[
            ("P0UND_ARG1", ""),
            ("P0UND_ARG4", "{00000000-0000-0000-0000-000000000000}"),
        ],
        Duration::from_secs(10),
    )
    .unwrap();
    assert_eq!(none.code, Some(3));
    println!("adapter allowed for writes: {}", adapter_allowed(&desc));
}
