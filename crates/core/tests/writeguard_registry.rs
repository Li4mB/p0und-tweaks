//! HKLM writes are limited to the catalogue's exact (path, value) pairs.

use std::path::PathBuf;

use p0und_core::engine::Engine;
use p0und_core::journal::{Journal, NewEntry, Scope};
use p0und_core::state::{FakeSystem, Hive, StateKey, SystemState};
use p0und_core::writeguard::{check_write, check_write_value, GuardedSystem};

fn hklm(path: &str, name: &str) -> StateKey {
    StateKey::Registry {
        hive: Hive::Hklm,
        path: path.into(),
        name: name.into(),
    }
}

const IFACES: &str = r"SYSTEM\CurrentControlSet\Services\Tcpip\Parameters\Interfaces";
const GUID: &str = "{4D36E972-E325-11CE-BFC1-08002BE10318}";
const KERNEL: &str = r"SYSTEM\CurrentControlSet\Control\Session Manager\kernel";

fn tampered() -> Vec<StateKey> {
    vec![
        hklm(&format!(r"{IFACES}\{GUID}"), "NameServer"),
        hklm(KERNEL, "DisableExceptionChainValidation"),
        // Right prefix, wrong shape of the interface segment.
        hklm(&format!(r"{IFACES}\{GUID}\Sub"), "TcpAckFrequency"),
        hklm(&format!(r"{IFACES}\notaguid"), "TcpAckFrequency"),
        hklm(IFACES, "TcpAckFrequency"),
    ]
}

#[test]
fn unlisted_hklm_values_are_refused_for_write_and_remove() {
    for k in tampered() {
        assert!(check_write(&k, None).is_err(), "remove {k:?}");
        assert!(
            check_write_value(&k, "dword:1", None).is_err(),
            "write {k:?}"
        );
    }
}

#[test]
fn the_catalogue_interface_values_pass_for_any_strict_guid() {
    for name in ["TcpAckFrequency", "TCPNoDelay"] {
        let k = hklm(&format!(r"{IFACES}\{GUID}"), name);
        assert!(check_write_value(&k, "dword:1", None).is_ok(), "{name}");
        assert!(check_write(&k, None).is_ok(), "{name}");
    }
}

#[test]
fn recovery_refuses_tampered_hklm_entries_and_leaves_them_pending() {
    let dir = std::env::temp_dir().join(format!(
        "p0und-wgreg-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let mut j = Journal::open(&dir).unwrap();
    let bad = tampered();
    for k in &bad {
        j.record_intent(NewEntry {
            tweak_id: "tampered".into(),
            scope: Scope::Standing,
            key: k.to_text(),
            original: Some("sz:evil".into()),
            applied: "dword:1".into(),
        })
        .unwrap();
    }
    // One with an absent original (a remove).
    j.record_intent(NewEntry {
        tweak_id: "tampered".into(),
        scope: Scope::Standing,
        key: hklm(KERNEL, "DisableExceptionChainValidation").to_text(),
        original: None,
        applied: "dword:1".into(),
    })
    .unwrap();
    let mut sys = GuardedSystem {
        inner: FakeSystem::new(),
        wslconfig: Some(PathBuf::from(r"C:\Users\testuser\.wslconfig")),
    };
    let report = Engine::new(&mut sys, &mut j).revert_where(|_| true);
    assert_eq!(report.reverted, 0);
    assert_eq!(report.failed.len(), bad.len() + 1, "{report:?}");
    assert_eq!(j.pending().len(), bad.len() + 1);
    for k in &bad {
        assert!(sys.inner.get(k).is_none());
        assert!(sys.read(k).unwrap().is_none());
    }
    let _ = std::fs::remove_dir_all(&dir);
}
