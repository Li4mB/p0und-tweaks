//! Live tests for `WinSystem`. Ignored by default and a no-op unless the env
//! var `P0UND_LIVE=1` is set. They write only under `HKCU\Software\p0und-test`
//! and inside a unique temp directory. They never call powercfg writes and
//! never start or stop services.

use std::path::PathBuf;

use p0und_core::regval::RegValue;
use p0und_core::state::{Hive, StateKey, SysError, SystemState};
use p0und_win::sysstate::WinSystem;

use windows::core::PCWSTR;
use windows::Win32::System::Registry::{
    RegCloseKey, RegDeleteKeyW, RegDeleteTreeW, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER, KEY_READ,
};

const TEST_KEY: &str = r"Software\p0und-test";

fn live() -> bool {
    std::env::var("P0UND_LIVE").as_deref() == Ok("1")
}

fn reg_key(name: &str) -> StateKey {
    StateKey::Registry {
        hive: Hive::Hkcu,
        path: TEST_KEY.to_string(),
        name: name.to_string(),
    }
}

/// Delete `HKCU\Software\p0und-test` with everything under it. Safe to call
/// when it does not exist. The path is the constant above, never user input.
fn purge_test_key() {
    let wide: Vec<u16> = TEST_KEY.encode_utf16().chain(Some(0)).collect();
    unsafe {
        let _ = RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(wide.as_ptr()));
        let _ = RegDeleteKeyW(HKEY_CURRENT_USER, PCWSTR(wide.as_ptr()));
    }
}

fn test_key_exists() -> bool {
    let wide: Vec<u16> = TEST_KEY.encode_utf16().chain(Some(0)).collect();
    let mut h = HKEY::default();
    let rc = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(wide.as_ptr()),
            None,
            KEY_READ,
            &mut h,
        )
    };
    if rc.0 == 0 {
        let _ = unsafe { RegCloseKey(h) };
        true
    } else {
        false
    }
}

/// Removes the test registry key on drop, even if an assertion panics.
struct RegistryCleanup;

impl Drop for RegistryCleanup {
    fn drop(&mut self) {
        purge_test_key();
    }
}

/// Unique temp directory, removed on drop, even if an assertion panics.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("p0und-live-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
#[ignore]
fn registry_round_trip_all_types_under_hkcu_p0und_test() {
    if !live() {
        return;
    }
    // Clear any leftover from an earlier failed run, and guarantee cleanup
    // even if an assertion below panics (guard is created before any write).
    purge_test_key();
    let _cleanup = RegistryCleanup;
    let mut sys = WinSystem::new();
    let cases = [
        ("dword_v", RegValue::Dword(0xDEAD_BEEF)),
        ("qword_v", RegValue::Qword(0x1_0000_0005)),
        ("sz_v", RegValue::Sz("hello: world; \u{e9}".to_string())),
        ("sz_empty", RegValue::Sz(String::new())),
        (
            "expand_v",
            RegValue::ExpandSz(r"%SystemRoot%\p0und".to_string()),
        ),
    ];
    for (name, value) in &cases {
        let k = reg_key(name);
        assert_eq!(sys.read(&k).unwrap(), None, "{name} should start absent");
        sys.write(&k, &value.encode()).unwrap();
        assert_eq!(sys.read(&k).unwrap(), Some(value.encode()), "{name}");
        sys.remove(&k).unwrap();
        assert_eq!(sys.read(&k).unwrap(), None, "{name} removed");
        // Removing an absent value is fine.
        sys.remove(&k).unwrap();
    }
    // Overwrite changes the value and the type.
    let k = reg_key("retype");
    sys.write(&k, "dword:1").unwrap();
    sys.write(&k, "sz:one").unwrap();
    assert_eq!(sys.read(&k).unwrap(), Some("sz:one".to_string()));
    sys.remove(&k).unwrap();

    // A missing key is Ok(None) for read and Ok for remove.
    let missing = StateKey::Registry {
        hive: Hive::Hkcu,
        path: r"Software\p0und-test\does\not\exist".to_string(),
        name: "x".to_string(),
    };
    assert_eq!(sys.read(&missing).unwrap(), None);
    sys.remove(&missing).unwrap();

    // Bad value text is rejected without writing.
    assert!(sys.write(&reg_key("bad"), "not-typed").is_err());
    assert_eq!(sys.read(&reg_key("bad")).unwrap(), None);

    purge_test_key();
    assert!(
        !test_key_exists(),
        "HKCU\\{TEST_KEY} must not exist after the test"
    );
}

#[test]
#[ignore]
fn forbidden_registry_paths_are_rejected_without_touching_registry() {
    if !live() {
        return;
    }
    let mut sys = WinSystem::new();
    let k = StateKey::Registry {
        hive: Hive::Hklm,
        path: r"SYSTEM\CurrentControlSet\Control\DeviceGuard".to_string(),
        name: "EnableVirtualizationBasedSecurity".to_string(),
    };
    let unsupported = SysError::Unsupported("forbidden registry path".to_string());
    assert_eq!(sys.read(&k), Err(unsupported.clone()));
    assert_eq!(sys.write(&k, "dword:0"), Err(unsupported.clone()));
    assert_eq!(sys.remove(&k), Err(unsupported.clone()));

    let defender = StateKey::Registry {
        hive: Hive::Hklm,
        path: r"SOFTWARE\Policies\Microsoft\Windows Defender".to_string(),
        name: "DisableAntiSpyware".to_string(),
    };
    assert_eq!(sys.read(&defender), Err(unsupported.clone()));
    assert_eq!(sys.write(&defender, "dword:1"), Err(unsupported.clone()));

    // The forbidden check also covers the value name.
    let lsa = StateKey::Registry {
        hive: Hive::Hklm,
        path: r"SYSTEM\CurrentControlSet\Control\Lsa".to_string(),
        name: "LsaCfgFlags".to_string(),
    };
    assert_eq!(sys.write(&lsa, "dword:0"), Err(unsupported));
}

#[test]
#[ignore]
fn ini_round_trip_with_backup_in_temp_dir() {
    if !live() {
        return;
    }
    let tmp = TempDir::new();
    let dir = tmp.0.clone();
    let file = dir.join("nested").join("GameUserSettings.ini");
    let bak = dir.join("nested").join("GameUserSettings.ini.p0und.bak");
    let key = StateKey::IniKey {
        file: file.clone(),
        section: "/Script/FortniteGame.FortGameUserSettings".to_string(),
        key: "FrameRateLimit".to_string(),
    };
    let mut sys = WinSystem::new();

    // Missing file reads as None; removing from it is fine and creates nothing.
    assert_eq!(sys.read(&key).unwrap(), None);
    sys.remove(&key).unwrap();
    assert!(!file.exists());

    // First write creates the file (and parent dirs); there is nothing to back up.
    sys.write(&key, "120.000000").unwrap();
    assert_eq!(sys.read(&key).unwrap(), Some("120.000000".to_string()));
    assert!(!bak.exists());

    // Replace the file with a CRLF original that has comments and a BOM.
    let original = "\u{feff}; keep me\r\n[/Script/FortniteGame.FortGameUserSettings]\r\nframeratelimit = 60.000000\r\nOther=1\r\n\r\n[Other]\r\nz=1\r\n";
    std::fs::write(&file, original).unwrap();

    sys.write(&key, "144.000000").unwrap();
    assert!(bak.exists(), "backup created before first write");
    assert_eq!(std::fs::read_to_string(&bak).unwrap(), original);
    let after = std::fs::read_to_string(&file).unwrap();
    assert_eq!(
        after,
        original.replace("60.000000", "144.000000"),
        "only the value changed"
    );

    // A second write never overwrites the existing backup.
    sys.write(&key, "165.000000").unwrap();
    assert_eq!(std::fs::read_to_string(&bak).unwrap(), original);
    assert_eq!(sys.read(&key).unwrap(), Some("165.000000".to_string()));

    // Remove the key; the rest is untouched.
    sys.remove(&key).unwrap();
    assert_eq!(sys.read(&key).unwrap(), None);
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        original.replace("frameratelimit = 60.000000\r\n", "")
    );

    // Injected text is refused and the existing file is left byte-identical.
    let before = std::fs::read(&file).unwrap();
    for bad in ["1\r\n[Other]\r\nx=y", "1\nx=y"] {
        assert!(matches!(
            sys.write(&key, bad),
            Err(SysError::Unsupported(m)) if m.starts_with("invalid ini text")
        ));
    }
    assert_eq!(std::fs::read(&file).unwrap(), before);

    // A file that is not valid UTF-8 is an Io error and is left alone.
    std::fs::write(&file, [0xff, 0xfe, b'[', 0, b'a', 0]).unwrap();
    assert!(matches!(sys.read(&key), Err(SysError::Io(_))));
    assert!(matches!(sys.write(&key, "1"), Err(SysError::Io(_))));
    assert_eq!(
        std::fs::read(&file).unwrap(),
        [0xff, 0xfe, b'[', 0, b'a', 0]
    );

    drop(tmp);
    assert!(!dir.exists(), "temp dir cleaned up");
}

#[test]
#[ignore]
fn unimplemented_keys_and_protected_services_are_refused() {
    if !live() {
        return;
    }
    let mut sys = WinSystem::new();
    let k = StateKey::Shell { id: "x".into() };
    // Shell (Task 29): an id that is not on the allowlist is refused before
    // any script runs.
    assert!(matches!(sys.read(&k), Err(SysError::Unsupported(_))));
    assert!(matches!(sys.write(&k, "1"), Err(SysError::Unsupported(_))));
    assert!(matches!(sys.remove(&k), Err(SysError::Unsupported(_))));
    // Vibrance (Task 22) and DisplayMode (Task 21) are implemented; a bad
    // device name is refused before any driver or display call.
    for k in [
        StateKey::Vibrance {
            display: "x".into(),
        },
        StateKey::DisplayMode { device: "x".into() },
    ] {
        assert!(matches!(sys.read(&k), Err(SysError::Unsupported(_))));
        assert!(matches!(sys.write(&k, "1"), Err(SysError::Unsupported(_))));
    }
    // ProcSettings (Task 38): a protected image is refused by the guard
    // before any handle; garbage text is refused before anything is opened;
    // remove is unsupported. The live path is tested in live_devhost.rs.
    let k = StateKey::ProcSettings {
        pid: 4,
        created: 0,
        image: "vgc.exe".into(),
    };
    assert!(matches!(sys.read(&k), Err(SysError::Unsupported(_))));
    assert!(matches!(sys.write(&k, "1"), Err(SysError::Other(_))));
    assert!(matches!(sys.remove(&k), Err(SysError::Unsupported(_))));
    // Read-only checks: no service is started or stopped here.
    for name in [
        "vgc",
        "EasyAntiCheat",
        "BEService",
        "BEDaisy",
        "VGK",
        "BattlEye",
        "WinDefend",
        "WdFilter",
        "Sense",
    ] {
        let k = StateKey::ServiceRunning {
            name: name.to_string(),
        };
        assert_eq!(
            sys.read(&k),
            Err(SysError::Unsupported("protected service".to_string())),
            "{name}"
        );
        assert_eq!(
            sys.write(&k, "stopped"),
            Err(SysError::Unsupported("protected service".to_string())),
            "{name}"
        );
    }
    // A harmless read-only query of a normal service.
    let spooler = StateKey::ServiceRunning {
        name: "Spooler".to_string(),
    };
    let state = sys.read(&spooler).unwrap();
    eprintln!("Spooler state: {state:?}");
    let missing = StateKey::ServiceRunning {
        name: "p0und-no-such-service".to_string(),
    };
    assert_eq!(sys.read(&missing).unwrap(), None);
    // Registry-only keys that are not removable.
    assert!(matches!(
        sys.remove(&StateKey::ActivePowerScheme),
        Err(SysError::Unsupported(_))
    ));
}

#[test]
#[ignore]
fn power_reads_only() {
    if !live() {
        return;
    }
    let sys = WinSystem::new();
    let active = sys.read(&StateKey::ActivePowerScheme).unwrap().unwrap();
    eprintln!("active scheme: {active}");
    assert_eq!(active.len(), 36);
    // Minimum processor state on the current scheme (read only).
    let k = StateKey::PowerSetting {
        scheme: "SCHEME_CURRENT".to_string(),
        subgroup: "54533251-82be-4824-96c1-47b60b740d00".to_string(),
        setting: "893dee8e-2bef-41e0-89c6-b55d0929964c".to_string(),
        ac: true,
    };
    let v = sys.read(&k).unwrap();
    eprintln!("min processor state AC: {v:?}");
    let v = v.expect("min processor state exists on every scheme");
    assert!(v.parse::<u32>().unwrap() <= 100);
}
