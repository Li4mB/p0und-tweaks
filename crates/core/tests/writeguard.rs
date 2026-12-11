//! The write allow-list: tampered journal entries are refused, left pending
//! and reported; legitimate catalogue writes pass.

use std::path::{Path, PathBuf};

use p0und_core::catalogue;
use p0und_core::engine::Engine;
use p0und_core::journal::{Journal, NewEntry, Scope};
use p0und_core::state::{FakeSystem, Hive, StateKey, SysError, SystemState};
use p0und_core::writeguard::{check_write, check_write_value, GuardedSystem};

const WSL: &str = r"C:\Users\testuser\.wslconfig";

fn temp(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "p0und-wg-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn reg(hive: Hive, path: &str) -> StateKey {
    StateKey::Registry {
        hive,
        path: path.into(),
        name: "x".into(),
    }
}

#[test]
fn every_catalogue_write_passes_the_guard() {
    let wsl = Path::new(WSL);
    let ctx = catalogue::CatalogueContext {
        adapter_guid: Some("{00000000-0000-0000-0000-000000000000}"),
        active_scheme: Some("00000000-0000-0000-0000-000000000000"),
        nic_name: Some("Realtek PCIe Description Only Controller"),
        portable: false,
    };
    for s in catalogue::all_for(&ctx) {
        for (k, v) in &s.sets {
            check_write_value(k, v, Some(wsl))
                .unwrap_or_else(|e| panic!("{}: {k:?} refused: {e}", s.id));
        }
    }
}

#[test]
fn run_key_arbitrary_ini_and_unknown_service_are_refused() {
    let wsl = Path::new(WSL);
    for k in [
        reg(Hive::Hklm, r"SOFTWARE\Microsoft\Windows\CurrentVersion\Run"),
        reg(Hive::Hkcu, r"Software\Microsoft\Windows\CurrentVersion\Run"),
        reg(
            Hive::Hklm,
            r"SYSTEM\CurrentControlSet\Control\PriorityControl\..\..\Services",
        ),
        StateKey::IniKey {
            file: PathBuf::from(r"C:\Windows\win.ini"),
            section: "a".into(),
            key: "b".into(),
        },
        StateKey::ServiceRunning { name: "x".into() },
        StateKey::Shell { id: "evil".into() },
        StateKey::PowerSetting {
            scheme: "SCHEME_CURRENT /x".into(),
            subgroup: "1".into(),
            setting: "2".into(),
            ac: true,
        },
    ] {
        assert!(check_write(&k, Some(wsl)).is_err(), "{k:?}");
    }
    // No resolved .wslconfig: no INI write at all.
    let ini = StateKey::IniKey {
        file: PathBuf::from(WSL),
        section: "wsl2".into(),
        key: "memory".into(),
    };
    assert!(check_write(&ini, None).is_err());
    assert!(check_write(&ini, Some(wsl)).is_ok());
    assert!(check_write_value(&StateKey::ActivePowerScheme, "not a guid", Some(wsl)).is_err());
}

#[test]
fn recovery_refuses_tampered_entries_and_leaves_them_pending() {
    let dir = temp("recover");
    let mut j = Journal::open(&dir).unwrap();
    let bad: Vec<StateKey> = vec![
        reg(Hive::Hklm, r"SOFTWARE\Microsoft\Windows\CurrentVersion\Run"),
        StateKey::IniKey {
            file: PathBuf::from(r"C:\evil\x.ini"),
            section: "s".into(),
            key: "k".into(),
        },
        StateKey::ServiceRunning { name: "x".into() },
    ];
    for k in &bad {
        j.record_intent(NewEntry {
            tweak_id: "tampered".into(),
            scope: Scope::Standing,
            key: k.to_text(),
            original: Some("evil".into()),
            applied: "a".into(),
        })
        .unwrap();
    }
    let mut sys = GuardedSystem {
        inner: FakeSystem::new(),
        wslconfig: Some(PathBuf::from(WSL)),
    };
    let report = Engine::new(&mut sys, &mut j).revert_where(|_| true);
    assert_eq!(report.reverted, 0);
    assert_eq!(report.failed.len(), 3, "{report:?}");
    assert_eq!(j.pending().len(), 3);
    for k in &bad {
        assert!(sys.inner.get(k).is_none(), "{k:?} was written");
    }
    // The wrapper itself also refuses a direct write and remove.
    assert!(matches!(
        sys.write(&bad[0], "1"),
        Err(SysError::Unsupported(_))
    ));
    assert!(sys.remove(&bad[2]).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}
