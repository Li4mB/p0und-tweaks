//! Typed text codec for registry values, plus the registry deny list.
//!
//! [`SystemState`](crate::state::SystemState) moves everything as text. A
//! registry value also has a type, and a revert must restore that type, so the
//! type travels in the text: `dword:1`, `qword:5`, `sz:some text`,
//! `expand:%SystemRoot%\x`. The catalogue writes values with
//! [`RegValue::encode`] and the Windows backend returns reads in the same form.

/// A registry value the app can read and write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegValue {
    Dword(u32),
    Qword(u64),
    /// `REG_SZ`.
    Sz(String),
    /// `REG_EXPAND_SZ` (environment references are stored unexpanded).
    ExpandSz(String),
}

impl RegValue {
    /// Text form: `dword:<decimal>`, `qword:<decimal>`, `sz:<text>`,
    /// `expand:<text>`. The text after `sz:`/`expand:` is verbatim.
    pub fn encode(&self) -> String {
        match self {
            RegValue::Dword(v) => format!("dword:{v}"),
            RegValue::Qword(v) => format!("qword:{v}"),
            RegValue::Sz(s) => format!("sz:{s}"),
            RegValue::ExpandSz(s) => format!("expand:{s}"),
        }
    }

    /// Inverse of [`RegValue::encode`]; `None` for an unknown prefix or a
    /// number that is not plain decimal digits or does not fit its type.
    pub fn decode(text: &str) -> Option<RegValue> {
        let (kind, rest) = text.split_once(':')?;
        match kind {
            "dword" => plain_digits(rest)?.parse().ok().map(RegValue::Dword),
            "qword" => plain_digits(rest)?.parse().ok().map(RegValue::Qword),
            "sz" => Some(RegValue::Sz(rest.to_string())),
            "expand" => Some(RegValue::ExpandSz(rest.to_string())),
            _ => None,
        }
    }
}

/// `s` if it is one or more ASCII digits (no sign, spaces or prefix).
fn plain_digits(s: &str) -> Option<&str> {
    (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())).then_some(s)
}

const FORBIDDEN_FRAGMENTS: [&str; 17] = [
    "DeviceGuard",
    "HypervisorEnforcedCodeIntegrity",
    "Windows Defender",
    "SecureBoot",
    "\\TPM",
    "CredentialGuard",
    "LsaCfgFlags",
    "Policies\\Microsoft\\Windows Defender",
    "Services\\WinDefend",
    "Services\\WdFilter",
    "Services\\WdBoot",
    "Services\\WdNisSvc",
    "Services\\WdNisDrv",
    "Services\\Sense",
    "Services\\SecurityHealthService",
    "Microsoft Antimalware",
    "Windows Security Health",
];

/// Registry paths the app must never read, write or remove: VBS/HVCI and
/// Credential Guard, Defender (settings and its service keys), Security
/// Center health, Secure Boot and TPM. Case-insensitive substring
/// match (`/` is treated as `\`).
pub fn is_forbidden_registry_path(path: &str) -> bool {
    let p = path.replace('/', "\\").to_lowercase();
    FORBIDDEN_FRAGMENTS
        .iter()
        .any(|f| p.contains(&f.to_lowercase()))
}

/// Safety deny list for service control: true for services the app must
/// never read, start or stop. Case-insensitive, name trimmed. Covers Defender
/// and Security Center services, the Windows security and core services
/// (Security Center `wscsvc`, Firewall `mpssvc` and `BFE`, `EventLog`,
/// `RpcSs`, `DcomLaunch`, `Winmgmt`, `TrustedInstaller`, `W32Time`),
/// BattlEye/EasyAntiCheat/Vanguard/Epic Online Services services, anything
/// `guard::is_protected` refuses (so every `Riot*` name), any name starting
/// with `vg` or `epiconlineservices`, containing `easyanticheat` or
/// `battleye`, and (fail closed) a blank name. A trailing-`*` wildcard in the
/// brief ("EasyAntiCheat*") is covered by the prefix and substring rules.
pub fn is_forbidden_service(name: &str) -> bool {
    const EXACT: [&str; 18] = [
        "windefend",
        "wdfilter",
        "wdboot",
        "wdnissvc",
        "wdnisdrv",
        "sense",
        "securityhealthservice",
        "bedaisy",
        "beservice",
        "wscsvc",
        "mpssvc",
        "bfe",
        "eventlog",
        "rpcss",
        "dcomlaunch",
        "winmgmt",
        "trustedinstaller",
        "w32time",
    ];
    let lower = name.trim().to_lowercase();
    lower.is_empty()
        || EXACT.contains(&lower.as_str())
        || crate::guard::is_protected(name)
        || lower.starts_with("vg")
        || lower.starts_with("epiconlineservices")
        || lower.contains("easyanticheat")
        || lower.contains("battleye")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forbidden_services_in_several_cases() {
        for n in [
            "windefend",
            "WinDefend",
            "WINDEFEND",
            "wdfilter",
            "WdFilter",
            "wdboot",
            "WdBoot",
            "wdnissvc",
            "WdNisSvc",
            "WDNISDRV",
            "wdnisdrv",
            "sense",
            "Sense",
            "SecurityHealthService",
            "securityhealthservice",
            "bedaisy",
            "BEDaisy",
            "BEDAISY",
            "beservice",
            "BEService",
            "vgc",
            "VGC",
            "vgk",
            "VGK",
            "vgtray",
            "vgAnything",
            "EasyAntiCheat",
            "EasyAntiCheat_EOS",
            "xeasyanticheatx",
            "BattlEye",
            "xbattleyex",
            "FortniteClient",
            "RiotClientServices",
            // Windows security and core services (Task 28).
            "wscsvc",
            "WSCSVC",
            "mpssvc",
            "BFE",
            "bfe",
            "EventLog",
            "RpcSs",
            "DcomLaunch",
            "Winmgmt",
            "TrustedInstaller",
            "W32Time",
            "EpicOnlineServices",
            "EpicOnlineServicesFoo",
            "  WinDefend  ",
            "",
            "   ",
        ] {
            assert!(is_forbidden_service(n), "{n:?}");
        }
    }

    #[test]
    fn benign_services_are_not_forbidden() {
        for n in [
            "Spooler",
            "wuauserv",
            "WSearch",
            "DoSvc",
            "SysMain",
            "DiagTrack",
            "Audiosrv",
        ] {
            assert!(!is_forbidden_service(n), "{n:?}");
        }
    }

    #[test]
    fn defender_and_security_service_registry_paths_are_forbidden() {
        for p in [
            r"SYSTEM\CurrentControlSet\Services\WinDefend",
            r"system\currentcontrolset\services\windefend\parameters",
            r"SYSTEM\CurrentControlSet\Services\WdFilter",
            r"SYSTEM\CurrentControlSet\Services\WdBoot",
            r"SYSTEM\CurrentControlSet\Services\WdNisSvc",
            r"SYSTEM\CurrentControlSet\Services\WdNisDrv",
            r"SYSTEM\CurrentControlSet\Services\Sense",
            r"SYSTEM\CurrentControlSet\Services\SecurityHealthService",
            r"SOFTWARE\Microsoft\Microsoft Antimalware\Exclusions",
            r"SOFTWARE\Microsoft\Windows Security Health\State",
            r"SYSTEM/CurrentControlSet/Services/WinDefend",
        ] {
            assert!(is_forbidden_registry_path(p), "{p}");
        }
        for p in [
            r"SYSTEM\CurrentControlSet\Services\Spooler",
            r"SYSTEM\CurrentControlSet\Services\wuauserv",
            r"SYSTEM\CurrentControlSet\Services\Tcpip\Parameters",
        ] {
            assert!(!is_forbidden_registry_path(p), "{p}");
        }
    }

    #[test]
    fn encode_forms() {
        assert_eq!(RegValue::Dword(1).encode(), "dword:1");
        assert_eq!(RegValue::Dword(u32::MAX).encode(), "dword:4294967295");
        assert_eq!(RegValue::Qword(5).encode(), "qword:5");
        assert_eq!(
            RegValue::Qword(u64::MAX).encode(),
            "qword:18446744073709551615"
        );
        assert_eq!(RegValue::Sz("text".into()).encode(), "sz:text");
        assert_eq!(RegValue::ExpandSz("%X%".into()).encode(), "expand:%X%");
    }

    #[test]
    fn round_trip_all_variants() {
        let cases = [
            RegValue::Dword(0),
            RegValue::Dword(u32::MAX),
            RegValue::Qword(0),
            RegValue::Qword(u64::MAX),
            RegValue::Sz(String::new()),
            RegValue::Sz("plain".into()),
            RegValue::Sz("has:colons:and sz: prefix".into()),
            RegValue::Sz("multi\nline\r\n and \u{e9}\u{1f600}".into()),
            RegValue::ExpandSz(String::new()),
            RegValue::ExpandSz("%SystemRoot%\\System32:x".into()),
        ];
        for v in cases {
            assert_eq!(RegValue::decode(&v.encode()), Some(v.clone()), "{v:?}");
        }
    }

    #[test]
    fn decode_rejects_garbage() {
        for bad in [
            "",
            "dword",
            "dword:",
            "dword:abc",
            "dword:-1",
            "dword:+1",
            "dword:1.5",
            "dword:4294967296",
            "dword: 1",
            "qword:",
            "qword:18446744073709551616",
            "qword:0x5",
            "str:hi",
            "SZ:upper",
            "1",
            ":",
        ] {
            assert_eq!(RegValue::decode(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn decode_known_forms() {
        assert_eq!(RegValue::decode("dword:42"), Some(RegValue::Dword(42)));
        assert_eq!(RegValue::decode("sz:"), Some(RegValue::Sz(String::new())));
        assert_eq!(
            RegValue::decode("expand:%A%:%B%"),
            Some(RegValue::ExpandSz("%A%:%B%".into()))
        );
    }

    #[test]
    fn forbidden_paths_are_detected_case_insensitively() {
        for p in [
            r"SYSTEM\CurrentControlSet\Control\DeviceGuard",
            r"system\currentcontrolset\control\deviceguard\scenarios",
            r"SYSTEM\CurrentControlSet\Control\DeviceGuard\Scenarios\HypervisorEnforcedCodeIntegrity",
            r"SOFTWARE\Microsoft\Windows Defender\Real-Time Protection",
            r"SOFTWARE\Policies\Microsoft\Windows Defender",
            r"SYSTEM\CurrentControlSet\Control\SecureBoot\State",
            r"SYSTEM\CurrentControlSet\Services\TPM",
            r"SYSTEM\CurrentControlSet\Control\CredentialGuard",
            r"SYSTEM\CurrentControlSet\Control\Lsa\LsaCfgFlags",
            r"SYSTEM/CurrentControlSet/Services/TPM",
        ] {
            assert!(is_forbidden_registry_path(p), "{p}");
        }
    }

    #[test]
    fn ordinary_paths_are_allowed() {
        for p in [
            "",
            r"Software\p0und-test",
            r"Software\Microsoft\Windows\CurrentVersion\GameDVR",
            r"SYSTEM\CurrentControlSet\Control\PriorityControl",
            r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Multimedia\SystemProfile",
            r"System\GameConfigStore",
        ] {
            assert!(!is_forbidden_registry_path(p), "{p}");
        }
    }
}
