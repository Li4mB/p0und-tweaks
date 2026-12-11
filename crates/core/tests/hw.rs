//! Hardware report, requirement gating and advice. All fixtures are
//! synthetic: no real hardware identifiers.

use p0und_core::hw::*;
use p0und_core::tweak::Requirement;

const TODAY: (i32, u32, u32) = (2026, 11, 12);

/// Shaped like the author's PC (91% full disk, BIOS 2024-12-12, build 26200,
/// VBS on) with made-up names.
fn pc() -> HardwareReport {
    HardwareReport {
        cpu: "Example 8-core CPU".into(),
        gpu_vendor: GpuVendor::Nvidia,
        display_gpu_vendor: Default::default(),
        gpu: "Example NVIDIA GPU".into(),
        ram_gb: 32,
        ram_mts: 6000,
        ram_rated_mts: 6000,
        nic: "Example Ethernet Controller".into(),
        free_disk_gb: 90,
        total_disk_gb: 1000,
        bios_date: "2024-12-12".into(),
        windows_build: 26200,
        vbs_on: true,
        desktop: true,
        wsl_capped: false,
        detected_on: "2026-11-12".into(),
        unreadable: vec![],
    }
}

fn starting(a: &[String], kw: &str) -> Vec<String> {
    a.iter().filter(|s| s.starts_with(kw)).cloned().collect()
}

// ------------------------------------------------------------ advice

#[test]
fn pc_advice_has_disk_bios_and_vbs_keep_on() {
    let a = advice(&pc());
    assert_eq!(starting(&a, "Disk").len(), 1, "{a:?}");
    assert_eq!(starting(&a, "BIOS").len(), 1, "{a:?}");
    let vbs = starting(&a, "VBS");
    assert_eq!(vbs.len(), 1, "{a:?}");
    assert!(vbs[0].contains("Leave VBS on"), "{vbs:?}");
    for banned in ["Vanguard", "memory integrity"] {
        assert!(!vbs[0].contains(banned), "{vbs:?}");
    }
    assert!(starting(&a, "Memory").is_empty(), "{a:?}");
    assert!(starting(&a, "WSL").is_empty(), "{a:?}");
    assert_eq!(a.len(), 3);
    assert!(a[0].contains("about 91% used"), "{}", a[0]);
    assert!(a[0].contains("over 85%"), "{}", a[0]);
}

#[test]
fn advice_never_suggests_turning_security_features_off() {
    let mut hw = pc();
    hw.wsl_capped = true;
    hw.ram_mts = 4800;
    for a in advice(&hw) {
        let l = a.to_lowercase();
        for bad in [
            "disable",
            "turn off",
            "switch off",
            "uninstall",
            "secure boot",
            "tpm",
            "iommu",
            "defender",
            "mitigation",
        ] {
            assert!(!l.contains(bad), "{a:?} contains {bad:?}");
        }
    }
    let vbs = starting(&advice(&hw), "VBS");
    assert_eq!(vbs.len(), 1);
}

#[test]
fn vbs_off_gives_no_vbs_advice() {
    let mut hw = pc();
    hw.vbs_on = false;
    assert!(starting(&advice(&hw), "VBS").is_empty());
}

#[test]
fn disk_boundary_is_strictly_over_85_percent() {
    let mut hw = pc();
    hw.total_disk_gb = 1000;
    hw.free_disk_gb = 150; // exactly 85% used
    assert!(starting(&advice(&hw), "Disk").is_empty());
    hw.free_disk_gb = 149; // 85.1%
    assert_eq!(starting(&advice(&hw), "Disk").len(), 1);
    hw.free_disk_gb = 0;
    assert_eq!(starting(&advice(&hw), "Disk").len(), 1);
    hw.free_disk_gb = 1000; // empty
    assert!(starting(&advice(&hw), "Disk").is_empty());
}

#[test]
fn disk_total_zero_or_free_above_total_is_no_advice_and_no_panic() {
    let mut hw = pc();
    hw.total_disk_gb = 0;
    hw.free_disk_gb = 0;
    assert!(starting(&advice(&hw), "Disk").is_empty());
    hw.free_disk_gb = 50;
    assert!(starting(&advice(&hw), "Disk").is_empty());
    hw.total_disk_gb = 100;
    hw.free_disk_gb = 500;
    assert!(starting(&advice(&hw), "Disk").is_empty());
    hw.total_disk_gb = u32::MAX;
    hw.free_disk_gb = 0;
    assert_eq!(starting(&advice(&hw), "Disk").len(), 1);
}

#[test]
fn bios_boundary_is_exactly_18_months() {
    let hw = pc(); // 2024-12-12 plus 18 months is 2026-06-12
    assert!(starting(&advice_at(&hw, (2026, 6, 12)), "BIOS").is_empty());
    assert!(starting(&advice_at(&hw, (2026, 6, 11)), "BIOS").is_empty());
    assert_eq!(starting(&advice_at(&hw, (2026, 6, 13)), "BIOS").len(), 1);
    assert_eq!(starting(&advice_at(&hw, TODAY), "BIOS").len(), 1);
}

#[test]
fn bios_boundary_clamps_the_day_to_the_month_length() {
    let mut hw = pc();
    hw.bios_date = "20240831".into(); // +18 months: 2026-02-31 -> 2026-02-28
    assert!(starting(&advice_at(&hw, (2026, 2, 28)), "BIOS").is_empty());
    assert_eq!(starting(&advice_at(&hw, (2026, 3, 1)), "BIOS").len(), 1);
}

#[test]
fn fresh_bios_gets_no_bios_advice() {
    let mut hw = pc();
    hw.bios_date = "2026-05-01".into();
    assert!(starting(&advice(&hw), "BIOS").is_empty());
    hw.bios_date = "2030-01-01".into(); // from the future
    assert!(starting(&advice(&hw), "BIOS").is_empty());
}

#[test]
fn unparsable_bios_or_unknown_today_gives_no_bios_advice() {
    let mut hw = pc();
    for bad in ["", "garbage", "13/45/2024", "2024-13-01", "2024-02-30"] {
        hw.bios_date = bad.into();
        assert!(starting(&advice(&hw), "BIOS").is_empty(), "{bad:?}");
    }
    let mut hw = pc();
    hw.detected_on = String::new();
    assert!(starting(&advice(&hw), "BIOS").is_empty());
    hw.detected_on = "last tuesday".into();
    assert!(starting(&advice(&hw), "BIOS").is_empty());
}

#[test]
fn advice_uses_the_date_stored_in_the_report() {
    let mut hw = pc();
    hw.detected_on = "2025-01-01".into();
    assert!(starting(&advice(&hw), "BIOS").is_empty());
    assert_eq!(advice(&hw), advice_at(&hw, (2025, 1, 1)));
}

#[test]
fn memory_below_rated_vs_equal_vs_unknown() {
    let mut hw = pc();
    hw.ram_mts = 4800;
    hw.ram_rated_mts = 6000;
    let m = starting(&advice(&hw), "Memory");
    assert_eq!(m.len(), 1, "{m:?}");
    assert!(m[0].contains("4800") && m[0].contains("6000"), "{m:?}");
    hw.ram_mts = 6000;
    assert!(starting(&advice(&hw), "Memory").is_empty());
    hw.ram_mts = 6400; // above rated
    assert!(starting(&advice(&hw), "Memory").is_empty());
    hw.ram_rated_mts = 0; // rated speed unknown
    hw.ram_mts = 4800;
    assert!(starting(&advice(&hw), "Memory").is_empty());
    hw.ram_rated_mts = 6000;
    hw.ram_mts = 0; // running speed unknown
    assert!(starting(&advice(&hw), "Memory").is_empty());
}

#[test]
fn memory_advice_boundary_is_90_percent_of_the_module_speed() {
    let mut hw = pc();
    hw.ram_rated_mts = 6000;
    hw.ram_mts = 5400; // exactly 90%
    let m = starting(&advice(&hw), "Memory");
    assert_eq!(m.len(), 1, "{m:?}");
    assert!(m[0].contains("5400") && m[0].contains("6000"), "{m:?}");
    assert!(m[0].contains("XMP/EXPO"), "{m:?}");
    hw.ram_mts = 5401;
    assert!(starting(&advice(&hw), "Memory").is_empty());
    hw.ram_mts = 5999; // a small shortfall is not worth a note
    assert!(starting(&advice(&hw), "Memory").is_empty());
}

#[test]
fn disk_percentage_is_rounded_and_never_reads_as_85_full() {
    let mut hw = pc();
    hw.total_disk_gb = 1000;
    hw.free_disk_gb = 141; // 85.9% used
    let d = starting(&advice(&hw), "Disk");
    assert_eq!(d.len(), 1);
    assert!(d[0].contains("over 85%"), "{d:?}");
    assert!(d[0].contains("about 86% used"), "{d:?}");
    assert!(!d[0].contains("is 85% full"), "{d:?}");
    hw.free_disk_gb = 149; // 85.1% used
    assert!(starting(&advice(&hw), "Disk")[0].contains("about 85% used"));
}

#[test]
fn text_files_decode_utf8_and_both_utf16_forms() {
    let text = "[wsl2]
memory=8GB
";
    let mut le = vec![0xFF, 0xFE];
    le.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
    let mut be = vec![0xFE, 0xFF];
    be.extend(text.encode_utf16().flat_map(u16::to_be_bytes));
    let mut utf8_bom = vec![0xEF, 0xBB, 0xBF];
    utf8_bom.extend_from_slice(text.as_bytes());
    for bytes in [&le[..], &be[..], &utf8_bom[..], text.as_bytes()] {
        assert_eq!(decode_text_file(bytes), text);
        assert!(wsl_has_caps(&decode_text_file(bytes)));
    }
    assert_eq!(decode_text_file(&[]), "");
    assert_eq!(decode_text_file(&[0xFF, 0xFE]), "");
    // An odd trailing byte in UTF-16 is dropped, not a panic.
    assert_eq!(decode_text_file(&[0xFF, 0xFE, b'a', 0, b'b']), "a");
}

#[test]
fn wsl_caps_are_informational() {
    let mut hw = pc();
    hw.wsl_capped = true;
    let w = starting(&advice(&hw), "WSL");
    assert_eq!(w.len(), 1);
    assert!(w[0].contains("informational"), "{w:?}");
}

#[test]
fn advice_order_is_stable() {
    let mut hw = pc();
    hw.ram_mts = 4800;
    hw.wsl_capped = true;
    let kinds: Vec<String> = advice(&hw)
        .iter()
        .map(|s| s.split_whitespace().next().unwrap().to_string())
        .collect();
    assert_eq!(kinds, ["Disk", "BIOS", "VBS", "Memory", "WSL"]);
}

#[test]
fn quiet_pc_has_no_advice() {
    let mut hw = pc();
    hw.free_disk_gb = 500;
    hw.bios_date = "2026-09-01".into();
    hw.vbs_on = false;
    assert!(advice(&hw).is_empty());
}

// ------------------------------------------------------- date parsing

#[test]
fn bios_date_parsing_table() {
    let ok: &[(&str, (i32, u32, u32))] = &[
        ("20241212", (2024, 12, 12)),
        ("2024-12-12", (2024, 12, 12)),
        ("12/12/2024", (2024, 12, 12)),
        ("01/31/2023", (2023, 1, 31)),
        ("1/5/2023", (2023, 1, 5)),
        ("  2024-02-29  ", (2024, 2, 29)),
        ("20240229", (2024, 2, 29)),
        ("20240229000000.000000+000", (2024, 2, 29)),
    ];
    for (text, want) in ok {
        assert_eq!(parse_bios_date(text), Some(*want), "{text:?}");
    }
    for bad in [
        "",
        " ",
        "garbage",
        "2023-02-29",
        "02/29/2023",
        "31/12/2024",
        "00/10/2024",
        "12/00/2024",
        "2024-00-10",
        "2024/12/12",
        "2024-1-1x",
        "99999999",
        "12/12/24",
        "12-12-2024",
        "\u{661}\u{662}/12/2024",
        "1800-01-01",
    ] {
        assert_eq!(parse_bios_date(bad), None, "{bad:?}");
    }
}

// ----------------------------------------------------------- gating

#[test]
fn satisfied_table_for_every_requirement() {
    let ok = pc();
    let mut realtek = pc();
    realtek.nic = "Realtek Gaming 2.5GbE Family Controller".into();
    let mut amd = pc();
    amd.gpu_vendor = GpuVendor::Amd;
    amd.gpu = "Example AMD GPU".into();
    let mut laptop = pc();
    laptop.desktop = false;
    let mut old = pc();
    old.windows_build = 19044;
    let blank = HardwareReport::default();

    let table: Vec<(Requirement, &HardwareReport, bool)> = vec![
        (Requirement::NvidiaGpu, &ok, true),
        (Requirement::NvidiaGpu, &amd, false),
        (Requirement::NvidiaGpu, &blank, false),
        (Requirement::RealtekNic, &realtek, true),
        (Requirement::RealtekNic, &ok, false),
        (Requirement::RealtekNic, &blank, false),
        (Requirement::WindowsBuildAtLeast(22000), &ok, true),
        (Requirement::WindowsBuildAtLeast(26200), &ok, true),
        (Requirement::WindowsBuildAtLeast(26201), &ok, false),
        (Requirement::WindowsBuildAtLeast(22000), &old, false),
        (Requirement::WindowsBuildAtLeast(1), &blank, false),
        (Requirement::Desktop, &ok, true),
        (Requirement::Desktop, &laptop, false),
        (Requirement::Desktop, &blank, false),
    ];
    for (req, hw, want) in table {
        assert_eq!(satisfied(&req, hw), want, "{req:?} on {:?}", hw.gpu);
    }
}

#[test]
fn realtek_match_ignores_case() {
    let mut hw = pc();
    hw.nic = "REALTEK PCIe GbE Family Controller".into();
    assert!(satisfied(&Requirement::RealtekNic, &hw));
    hw.nic = "realtek".into();
    assert!(satisfied(&Requirement::RealtekNic, &hw));
}

#[test]
fn every_requirement_variant_is_covered() {
    // Exhaustive match: adding a variant breaks the build here until
    // `satisfied` and the table above are updated.
    for r in [
        Requirement::NvidiaGpu,
        Requirement::NvidiaDisplay,
        Requirement::RealtekNic,
        Requirement::WindowsBuildAtLeast(0),
        Requirement::Desktop,
    ] {
        match r {
            Requirement::NvidiaGpu
            | Requirement::NvidiaDisplay
            | Requirement::RealtekNic
            | Requirement::WindowsBuildAtLeast(_)
            | Requirement::Desktop => {}
        }
    }
}

#[test]
fn all_requirements_hold_together() {
    let hw = pc();
    assert!(satisfied_all(&[], &hw));
    assert!(satisfied_all(
        &[Requirement::NvidiaGpu, Requirement::Desktop],
        &hw
    ));
    assert!(!satisfied_all(
        &[Requirement::NvidiaGpu, Requirement::RealtekNic],
        &hw
    ));
}

// ------------------------------------------------------- GpuVendor

#[test]
fn gpu_vendor_text_codec() {
    for v in [
        GpuVendor::Nvidia,
        GpuVendor::Amd,
        GpuVendor::Intel,
        GpuVendor::Other,
        GpuVendor::Unknown,
    ] {
        assert_eq!(GpuVendor::from_text(v.as_str()), Some(v));
        assert_eq!(GpuVendor::from_text(&v.as_str().to_uppercase()), Some(v));
    }
    assert_eq!(GpuVendor::from_text("nvidia"), Some(GpuVendor::Nvidia));
    assert_eq!(GpuVendor::from_text(" Amd "), Some(GpuVendor::Amd));
    assert_eq!(GpuVendor::from_text("3dfx"), None);
    assert_eq!(GpuVendor::from_text(""), None);
}

#[test]
fn gpu_vendor_from_pci_id() {
    assert_eq!(GpuVendor::from_pci_id(0x10DE), GpuVendor::Nvidia);
    assert_eq!(GpuVendor::from_pci_id(0x1002), GpuVendor::Amd);
    assert_eq!(GpuVendor::from_pci_id(0x1022), GpuVendor::Amd);
    assert_eq!(GpuVendor::from_pci_id(0x8086), GpuVendor::Intel);
    assert_eq!(GpuVendor::from_pci_id(0x1414), GpuVendor::Other);
    assert_eq!(GpuVendor::from_pci_id(0), GpuVendor::Unknown);
}

#[test]
fn gpu_pick_skips_software_adapters_and_prefers_most_video_memory() {
    let a = |name: &str, vendor_id: u32, mb: u64, software: bool| GpuAdapter {
        name: name.into(),
        vendor_id,
        dedicated_bytes: mb << 20,
        software,
        drives_display: false,
    };
    let list = vec![
        a("Example Basic Render", 0x1414, 0, true),
        a("Example iGPU", 0x1002, 512, false),
        a("Example NVIDIA GPU", 0x10DE, 12288, false),
    ];
    let g = pick_gpu(&list).unwrap();
    assert_eq!(g.name, "Example NVIDIA GPU");
    // Basic render by vendor id even without the software flag.
    let only_basic = vec![a("Example Basic Render", 0x1414, 0, false)];
    assert!(pick_gpu(&only_basic).is_none());
    assert!(pick_gpu(&[]).is_none());
    // A lone integrated adapter is still chosen.
    let igpu = vec![a("Example iGPU", 0x8086, 128, false)];
    assert_eq!(pick_gpu(&igpu).unwrap().name, "Example iGPU");
}

// -------------------------------------------------------------- NIC

fn nic(d: &str, wired: bool, up: bool, gw: bool, mbps: u64) -> NicCandidate {
    NicCandidate {
        description: d.into(),
        wired,
        up,
        has_gateway: gw,
        speed_bps: mbps * 1_000_000,
    }
}

#[test]
fn nic_pick_prefers_gateway_then_speed_and_skips_virtual_and_down() {
    let list = vec![
        nic("Example Wi-Fi Adapter", false, true, true, 1200),
        nic("Hyper-V Virtual Ethernet Adapter", true, true, true, 10000),
        nic("Example 1GbE Controller", true, true, false, 1000),
        nic("Example 2.5GbE Controller", true, true, true, 2500),
        nic("Example Down Ethernet", true, false, false, 10000),
    ];
    assert_eq!(
        pick_nic(&list).unwrap().description,
        "Example 2.5GbE Controller"
    );
    let no_gw = vec![
        nic("Example 1GbE Controller", true, true, false, 1000),
        nic("Example 2.5GbE Controller", true, true, false, 2500),
    ];
    assert_eq!(
        pick_nic(&no_gw).unwrap().description,
        "Example 2.5GbE Controller"
    );
}

#[test]
fn nic_pick_falls_back_to_a_down_wired_adapter_and_never_to_virtual() {
    let list = vec![
        nic("Example Wi-Fi Adapter", false, true, true, 600),
        nic("VMware Virtual Ethernet Adapter", true, true, false, 1000),
        nic("Example 1GbE Controller", true, false, false, 0),
    ];
    assert_eq!(
        pick_nic(&list).unwrap().description,
        "Example 1GbE Controller"
    );
    let only_virtual = vec![
        nic("WSL Virtual Ethernet", true, true, true, 10000),
        nic("TAP-Windows Adapter V9", true, true, false, 1000),
        nic("Example Wi-Fi Adapter", false, true, true, 600),
    ];
    assert!(pick_nic(&only_virtual).is_none());
    assert!(pick_nic(&[]).is_none());
}

// ------------------------------------------------------------ SMBIOS

fn structure(typ: u8, len: usize, set: &[(usize, &[u8])], strings: &[&str]) -> Vec<u8> {
    let mut s = vec![0u8; len];
    s[0] = typ;
    s[1] = len as u8;
    s[2] = 1;
    for (off, bytes) in set {
        s[*off..*off + bytes.len()].copy_from_slice(bytes);
    }
    if strings.is_empty() {
        s.extend_from_slice(&[0, 0]);
    } else {
        for t in strings {
            s.extend_from_slice(t.as_bytes());
            s.push(0);
        }
        s.push(0);
    }
    s
}

fn dimm(size: u16, speed: u16, configured: u16) -> Vec<u8> {
    structure(
        17,
        0x22,
        &[
            (0x0C, &size.to_le_bytes()),
            (0x15, &speed.to_le_bytes()),
            (0x20, &configured.to_le_bytes()),
        ],
        &["Example DIMM", "Example Vendor"],
    )
}

fn end_marker() -> Vec<u8> {
    structure(127, 4, &[], &[])
}

#[test]
fn smbios_type17_speeds_and_sizes() {
    let mut t = structure(1, 8, &[], &["Example Maker"]);
    t.extend(dimm(16384, 6400, 6000));
    t.extend(dimm(16384, 6400, 6000));
    t.extend(dimm(0, 0, 0)); // empty slot
    t.extend(end_marker());
    t.extend(dimm(8192, 3200, 3200)); // after the end marker: ignored
    let info = parse_smbios(&t);
    assert_eq!(info.memory.len(), 2);
    assert_eq!(
        info.memory[0],
        MemoryDevice {
            size_mb: 16384,
            rated_mts: 6400,
            configured_mts: 6000
        }
    );
    assert_eq!(memory_speeds(&info.memory), (6000, 6400));
}

#[test]
fn smbios_mixed_sticks_use_the_slowest() {
    let mut t = dimm(8192, 3600, 3200);
    t.extend(dimm(8192, 3200, 2133));
    t.extend(end_marker());
    let info = parse_smbios(&t);
    assert_eq!(memory_speeds(&info.memory), (2133, 3200));
}

#[test]
fn smbios_extended_size_and_speed_fields() {
    let mut s = vec![0u8; 0x5C];
    s[0] = 17;
    s[1] = 0x5C;
    s[0x0C..0x0E].copy_from_slice(&0x7FFFu16.to_le_bytes());
    s[0x1C..0x20].copy_from_slice(&32768u32.to_le_bytes());
    s[0x15..0x17].copy_from_slice(&0xFFFFu16.to_le_bytes());
    s[0x20..0x22].copy_from_slice(&0xFFFFu16.to_le_bytes());
    s[0x54..0x58].copy_from_slice(&8400u32.to_le_bytes());
    s[0x58..0x5C].copy_from_slice(&8000u32.to_le_bytes());
    s.extend_from_slice(&[0, 0]);
    let info = parse_smbios(&s);
    assert_eq!(
        info.memory,
        vec![MemoryDevice {
            size_mb: 32768,
            rated_mts: 8400,
            configured_mts: 8000
        }]
    );
}

#[test]
fn smbios_short_type17_has_no_configured_speed() {
    // SMBIOS before 2.7: length 0x1C, no configured speed field.
    let s = structure(
        17,
        0x1C,
        &[
            (0x0C, &4096u16.to_le_bytes()),
            (0x15, &1333u16.to_le_bytes()),
        ],
        &[],
    );
    let info = parse_smbios(&s);
    assert_eq!(info.memory.len(), 1);
    assert_eq!(info.memory[0].configured_mts, 0);
    assert_eq!(info.memory[0].rated_mts, 1333);
    assert_eq!(memory_speeds(&info.memory), (0, 1333));
}

#[test]
fn smbios_chassis_type_masks_the_lock_bit() {
    let mut t = structure(3, 0x16, &[(0x05, &[0x80 | 3])], &["Example Chassis"]);
    t.extend(end_marker());
    assert_eq!(parse_smbios(&t).chassis_type, Some(3));
    let t = structure(3, 0x16, &[(0x05, &[10])], &[]);
    assert_eq!(parse_smbios(&t).chassis_type, Some(10));
    assert_eq!(parse_smbios(&dimm(1, 1, 1)).chassis_type, None);
}

#[test]
fn smbios_garbage_never_panics() {
    let good = {
        let mut t = dimm(16384, 6400, 6000);
        t.extend(end_marker());
        t
    };
    // Every truncation of a good table, plus junk, must not panic.
    for n in 0..good.len() {
        let _ = parse_smbios(&good[..n]);
    }
    let _ = parse_smbios(&[]);
    let _ = parse_smbios(&[17]);
    let _ = parse_smbios(&[17, 0, 0, 0]);
    let _ = parse_smbios(&[17, 3, 0, 0, 0, 0]);
    let _ = parse_smbios(&[17, 0xFF, 0, 0, 1, 2, 3]);
    let junk: Vec<u8> = (0..4096u32).map(|i| (i * 31 + 7) as u8).collect();
    let _ = parse_smbios(&junk);
    // A structure without a string terminator is dropped.
    let mut cut = dimm(1024, 3200, 3200);
    cut.truncate(0x22 + 3);
    let _ = parse_smbios(&cut);
}

#[test]
fn rsmb_header_is_stripped_and_checked() {
    let body = {
        let mut t = dimm(16384, 6400, 6000);
        t.extend(end_marker());
        t
    };
    let mut raw = vec![0u8, 3, 6, 0];
    raw.extend_from_slice(&(body.len() as u32).to_le_bytes());
    raw.extend_from_slice(&body);
    assert_eq!(rsmb_table(&raw), Some(&body[..]));
    // A length larger than the data is clamped to what exists.
    let mut long = raw.clone();
    long[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
    assert_eq!(rsmb_table(&long), Some(&body[..]));
    // Shorter length wins.
    let mut short = raw.clone();
    short[4..8].copy_from_slice(&4u32.to_le_bytes());
    assert_eq!(rsmb_table(&short).map(<[u8]>::len), Some(4));
    assert_eq!(rsmb_table(&raw[..7]), None);
    assert_eq!(rsmb_table(&[]), None);
}

#[test]
fn chassis_desktop_table() {
    for desktop in [3u8, 4, 5, 6, 7, 13, 15, 16, 23, 24, 35, 36] {
        assert_eq!(chassis_is_desktop(desktop), Some(true), "{desktop}");
    }
    for portable in [8u8, 9, 10, 11, 14, 30, 31, 32] {
        assert_eq!(chassis_is_desktop(portable), Some(false), "{portable}");
    }
    for unknown in [0u8, 1, 2, 12, 99, 255] {
        assert_eq!(chassis_is_desktop(unknown), None, "{unknown}");
    }
}

// -------------------------------------------------- other pure helpers

#[test]
fn wsl_caps_detection_from_wslconfig_text() {
    assert!(wsl_has_caps("[wsl2]\nmemory=8GB\nswap=8GB\nprocessors=4\n"));
    assert!(wsl_has_caps("[wsl2]\nmemory=8GB\n"));
    assert!(wsl_has_caps("[WSL2]\r\nProcessors = 4\r\n"));
    assert!(!wsl_has_caps(""));
    assert!(!wsl_has_caps("[wsl2]\nswap=8GB\n"));
    assert!(!wsl_has_caps("[experimental]\nmemory=8GB\n"));
    assert!(!wsl_has_caps("[wsl2]\nmemory=\nprocessors=\n"));
}

#[test]
fn deviceguard_json_parsing() {
    let running = r#"{"VirtualizationBasedSecurityStatus":2,"SecurityServicesRunning":[1,2]}"#;
    assert_eq!(parse_deviceguard_json(running), Some(true));
    let enabled_not_running = r#"{"VirtualizationBasedSecurityStatus":1}"#;
    assert_eq!(parse_deviceguard_json(enabled_not_running), Some(false));
    let off = r#"{"VirtualizationBasedSecurityStatus":0,"SecurityServicesRunning":[0]}"#;
    assert_eq!(parse_deviceguard_json(off), Some(false));
    assert_eq!(
        parse_deviceguard_json(r#"[{"VirtualizationBasedSecurityStatus":2}]"#),
        Some(true)
    );
    assert_eq!(
        parse_deviceguard_json("\u{feff}{\"VirtualizationBasedSecurityStatus\":2}"),
        Some(true)
    );
    for bad in [
        "",
        "null",
        "{}",
        "[]",
        "nope",
        r#"{"VirtualizationBasedSecurityStatus":"x"}"#,
    ] {
        assert_eq!(parse_deviceguard_json(bad), None, "{bad:?}");
    }
}

#[test]
fn gb_rounding_helpers() {
    assert_eq!(kib_to_gb_rounded(32 * 1024 * 1024), 32);
    assert_eq!(kib_to_gb_rounded(0), 0);
    assert_eq!(
        bytes_to_gb_rounded(31 * 1024 * 1024 * 1024 + 700 * 1024 * 1024),
        32
    );
    assert_eq!(bytes_to_gb_floor(1024 * 1024 * 1024 * 3 + 5), 3);
    assert_eq!(bytes_to_gb_floor(u64::MAX), u32::MAX);
}

// ---------------------------------------------------------- JSON

#[test]
fn json_round_trip() {
    let mut hw = pc();
    hw.unreadable = vec!["nic".into(), "ram_rated_mts".into()];
    hw.wsl_capped = true;
    let text = serde_json::to_string_pretty(&hw).unwrap();
    let back: HardwareReport = serde_json::from_str(&text).unwrap();
    assert_eq!(back, hw);
    assert!(text.contains("\"Nvidia\""), "{text}");
}

#[test]
fn json_ignores_unknown_fields_and_defaults_missing_ones() {
    let back: HardwareReport = serde_json::from_str(
        r#"{"cpu":"Example 8-core CPU","gpu_vendor":"Amd","future_field":{"x":1},"windows_build":26200}"#,
    )
    .unwrap();
    assert_eq!(back.cpu, "Example 8-core CPU");
    assert_eq!(back.gpu_vendor, GpuVendor::Amd);
    assert_eq!(back.windows_build, 26200);
    assert_eq!(back.ram_gb, 0);
    assert!(!back.vbs_on);
    assert!(back.unreadable.is_empty());
    let empty: HardwareReport = serde_json::from_str("{}").unwrap();
    assert_eq!(empty, HardwareReport::default());
    assert_eq!(empty.gpu_vendor, GpuVendor::Unknown);
}

#[test]
fn unknown_gpu_vendor_text_is_an_error_not_a_panic() {
    assert!(serde_json::from_str::<HardwareReport>(r#"{"gpu_vendor":"3dfx"}"#).is_err());
}

#[test]
fn amd_report_fails_nvidia_gate() {
    let mut hw = pc();
    hw.gpu_vendor = GpuVendor::Amd;
    assert!(!satisfied(&Requirement::NvidiaGpu, &hw));
}

// ------------------------------------------------- which chip drives the screen

fn adapter(name: &str, vendor_id: u32, mb: u64, drives_display: bool) -> GpuAdapter {
    GpuAdapter {
        name: name.into(),
        vendor_id,
        dedicated_bytes: mb << 20,
        software: false,
        drives_display,
    }
}

const INTEL: u32 = 0x8086;
const NVIDIA: u32 = 0x10DE;

#[test]
fn on_a_hybrid_laptop_the_chip_wired_to_the_screen_is_not_the_one_that_renders() {
    let list = vec![
        adapter("Example Intel graphics", INTEL, 128, true),
        adapter("Example NVIDIA laptop GPU", NVIDIA, 8192, false),
    ];
    assert_eq!(
        pick_gpu(&list).unwrap().vendor_id,
        NVIDIA,
        "games render on the big one"
    );
    assert_eq!(
        pick_display_gpu(&list).unwrap().vendor_id,
        INTEL,
        "the screen hangs off the small one"
    );
}

#[test]
fn on_a_desktop_the_same_chip_does_both() {
    let list = vec![adapter("Example NVIDIA GPU", NVIDIA, 12288, true)];
    assert_eq!(pick_display_gpu(&list).unwrap().vendor_id, NVIDIA);
}

#[test]
fn when_no_chip_reports_a_screen_the_rendering_chip_is_assumed() {
    let list = vec![
        adapter("Example Intel graphics", INTEL, 128, false),
        adapter("Example NVIDIA GPU", NVIDIA, 8192, false),
    ];
    assert_eq!(pick_display_gpu(&list).unwrap().vendor_id, NVIDIA);
    assert!(pick_display_gpu(&[]).is_none());
}

#[test]
fn a_software_adapter_never_counts_as_driving_the_screen() {
    let mut basic = adapter("Example Basic Render", 0x1414, 0, true);
    basic.software = true;
    let list = vec![basic, adapter("Example NVIDIA GPU", NVIDIA, 8192, false)];
    assert_eq!(pick_display_gpu(&list).unwrap().vendor_id, NVIDIA);
}

#[test]
fn a_display_tweak_for_nvidia_needs_nvidia_to_drive_the_screen() {
    let with = |gpu, display| HardwareReport {
        gpu_vendor: gpu,
        display_gpu_vendor: display,
        ..HardwareReport::default()
    };
    let r = Requirement::NvidiaDisplay;
    assert!(satisfied(&r, &with(GpuVendor::Nvidia, GpuVendor::Nvidia)));
    assert!(
        !satisfied(&r, &with(GpuVendor::Nvidia, GpuVendor::Intel)),
        "hybrid laptop"
    );
    assert!(!satisfied(&r, &with(GpuVendor::Amd, GpuVendor::Amd)));
    // A report from before this was detected: go by the rendering chip.
    assert!(satisfied(&r, &with(GpuVendor::Nvidia, GpuVendor::Unknown)));
    assert!(!satisfied(&r, &with(GpuVendor::Amd, GpuVendor::Unknown)));
    // The rendering requirement is unchanged.
    assert!(satisfied(
        &Requirement::NvidiaGpu,
        &with(GpuVendor::Nvidia, GpuVendor::Intel)
    ));
}

#[test]
fn a_report_saved_before_this_was_detected_still_loads() {
    let old = serde_json::to_value(HardwareReport::default()).unwrap();
    let mut old = old.as_object().unwrap().clone();
    old.remove("display_gpu_vendor");
    let loaded: HardwareReport = serde_json::from_value(serde_json::Value::Object(old)).unwrap();
    assert_eq!(loaded.display_gpu_vendor, GpuVendor::Unknown);
}
