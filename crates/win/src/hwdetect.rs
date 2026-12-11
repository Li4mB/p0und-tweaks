//! Read-only hardware detection: fills a [`HardwareReport`] once, on demand.
//!
//! Nothing here writes to the registry or the system, runs in a loop, or
//! looks at any other process. Nothing detected leaves the machine.
//!
//! Sources (cheap and native first):
//!
//! | field | source |
//! |---|---|
//! | `cpu` | registry `HKLM\HARDWARE\DESCRIPTION\System\CentralProcessor\0` `ProcessorNameString` |
//! | `bios_date` | registry `HKLM\HARDWARE\DESCRIPTION\System\BIOS` `BIOSReleaseDate` |
//! | `windows_build` | registry `HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion` `CurrentBuild` |
//! | `ram_gb` | `GetPhysicallyInstalledSystemMemory`, else `GlobalMemoryStatusEx` |
//! | `ram_mts`, `ram_rated_mts` | SMBIOS type 17 from `GetSystemFirmwareTable('RSMB')` |
//! | `desktop` | SMBIOS type 3 chassis type, else `GetSystemPowerStatus` (no battery) |
//! | `gpu`, `gpu_vendor` | DXGI adapter enumeration (software and Microsoft Basic Render skipped) |
//! | `nic` | `GetAdaptersAddresses`: primary wired, non-virtual adapter |
//! | `free_disk_gb`, `total_disk_gb` | `GetDiskFreeSpaceExW` on the system drive |
//! | `wsl_capped` | `%USERPROFILE%\.wslconfig` read as text |
//! | `detected_on` | `GetLocalTime` |
//! | `vbs_on` | one read-only PowerShell `Get-CimInstance Win32_DeviceGuard` query (see [`vbs_running`]) |
//!
//! A field that cannot be read keeps its neutral value and its name is added
//! to `HardwareReport::unreadable`; one failure never fails the whole report.

use std::ffi::c_void;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

use p0und_core::hw::{
    bytes_to_gb_floor, bytes_to_gb_rounded, chassis_is_desktop, decode_text_file,
    kib_to_gb_rounded, memory_speeds, parse_deviceguard_json, parse_smbios, pick_display_gpu,
    pick_gpu, pick_nic, rsmb_table, wsl_has_caps, GpuAdapter, GpuVendor, HardwareReport,
    NicCandidate, SmbiosInfo,
};
use windows::core::PCWSTR;
use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE,
};
use windows::Win32::NetworkManagement::IpHelper::{
    GetAdaptersAddresses, GAA_FLAG_INCLUDE_GATEWAYS, GAA_FLAG_SKIP_ANYCAST,
    GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, IF_TYPE_ETHERNET_CSMACD,
    IP_ADAPTER_ADDRESSES_LH,
};
use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows::Win32::Networking::WinSock::AF_UNSPEC;
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
use windows::Win32::System::Registry::{
    RegGetValueW, HKEY_LOCAL_MACHINE, REG_VALUE_TYPE, RRF_RT_REG_SZ,
};
use windows::Win32::System::SystemInformation::{
    GetLocalTime, GetPhysicallyInstalledSystemMemory, GetSystemFirmwareTable, GlobalMemoryStatusEx,
    FIRMWARE_TABLE_PROVIDER, MEMORYSTATUSEX,
};

/// How long the one PowerShell query may run.
const POWERSHELL_TIMEOUT: Duration = Duration::from_secs(10);

/// `'RSMB'`, the raw SMBIOS firmware table provider.
const RSMB: u32 = 0x5253_4D42;

/// The read-only query used for `vbs_on`. `Win32_DeviceGuard` is only exposed
/// through WMI/CIM; there is no registry value for "VBS is running".
const DEVICEGUARD_SCRIPT: &str = "Get-CimInstance -Namespace root/Microsoft/Windows/DeviceGuard -ClassName Win32_DeviceGuard | Select-Object -Property VirtualizationBasedSecurityStatus | ConvertTo-Json -Compress";

/// Take a hardware report. Read-only; call it when the user asks (CLI
/// `p0und hw`, the UI's hardware page), not on a timer. Always `Ok`: a field
/// that cannot be read is left neutral and named in `unreadable`.
pub fn detect() -> io::Result<HardwareReport> {
    let mut hw = HardwareReport::default();
    let mut missing: Vec<&str> = Vec::new();

    match reg_string(
        r"HARDWARE\DESCRIPTION\System\CentralProcessor\0",
        "ProcessorNameString",
    ) {
        Some(s) if !s.is_empty() => hw.cpu = s,
        _ => missing.push("cpu"),
    }
    match reg_string(r"HARDWARE\DESCRIPTION\System\BIOS", "BIOSReleaseDate") {
        Some(s) if !s.is_empty() => hw.bios_date = s,
        _ => missing.push("bios_date"),
    }
    let build = reg_string(
        r"SOFTWARE\Microsoft\Windows NT\CurrentVersion",
        "CurrentBuild",
    )
    .or_else(|| {
        reg_string(
            r"SOFTWARE\Microsoft\Windows NT\CurrentVersion",
            "CurrentBuildNumber",
        )
    })
    .and_then(|s| s.trim().parse::<u32>().ok());
    match build {
        Some(b) => hw.windows_build = b,
        None => missing.push("windows_build"),
    }

    match installed_ram_gb() {
        Some(g) => hw.ram_gb = g,
        None => missing.push("ram_gb"),
    }

    let smbios = read_smbios();
    match &smbios {
        Some(info) => {
            let (running, rated) = memory_speeds(&info.memory);
            hw.ram_mts = running;
            hw.ram_rated_mts = rated;
            if running == 0 {
                missing.push("ram_mts");
            }
            if rated == 0 {
                missing.push("ram_rated_mts");
            }
        }
        None => {
            missing.push("ram_mts");
            missing.push("ram_rated_mts");
        }
    }
    match smbios
        .as_ref()
        .and_then(|i| i.chassis_type)
        .and_then(chassis_is_desktop)
        .or_else(desktop_from_battery)
    {
        Some(d) => hw.desktop = d,
        None => missing.push("desktop"),
    }

    let adapters = gpu_adapters();
    if let Some(d) = adapters.as_deref().and_then(pick_display_gpu) {
        hw.display_gpu_vendor = GpuVendor::from_pci_id(d.vendor_id);
    }
    match adapters.and_then(|list| pick_gpu(&list).cloned()) {
        Some(g) => {
            hw.gpu_vendor = GpuVendor::from_pci_id(g.vendor_id);
            hw.gpu = g.name;
        }
        None => {
            missing.push("gpu");
            missing.push("gpu_vendor");
        }
    }

    match nic_candidates() {
        Some(list) => {
            // pick_nic prefers an adapter that is up, but may return a wired
            // adapter that is down while Wi-Fi is the live connection.
            match pick_nic(&list) {
                Some(n) => hw.nic = n.description.clone(),
                None => missing.push("nic"),
            }
        }
        None => missing.push("nic"),
    }

    match system_drive_space() {
        Some((free, total)) => {
            hw.free_disk_gb = bytes_to_gb_floor(free);
            hw.total_disk_gb = bytes_to_gb_floor(total);
        }
        None => {
            missing.push("free_disk_gb");
            missing.push("total_disk_gb");
        }
    }

    match wsl_capped() {
        Some(c) => hw.wsl_capped = c,
        None => missing.push("wsl_capped"),
    }

    hw.detected_on = today();

    match vbs_running() {
        Some(on) => hw.vbs_on = on,
        None => missing.push("vbs_on"),
    }

    hw.unreadable = missing.into_iter().map(str::to_string).collect();
    Ok(hw)
}

// -------------------------------------------------------------- registry

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// A `REG_SZ` value under `HKLM`, read-only. `None` when absent or not text.
fn reg_string(path: &str, name: &str) -> Option<String> {
    let (wpath, wname) = (wide(path), wide(name));
    let mut size = 0u32;
    // SAFETY: both strings are NUL-terminated and outlive the call; only the
    // required size is requested.
    let rc = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(wpath.as_ptr()),
            PCWSTR(wname.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut size),
        )
    };
    if rc != ERROR_SUCCESS || size == 0 {
        return None;
    }
    for _ in 0..4 {
        let mut buf = vec![0u16; (size as usize).div_ceil(2) + 1];
        let mut cb = (buf.len() * 2) as u32;
        let mut ty = REG_VALUE_TYPE(0);
        // SAFETY: `buf` has `cb` writable bytes; the strings are as above.
        let rc = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                PCWSTR(wpath.as_ptr()),
                PCWSTR(wname.as_ptr()),
                RRF_RT_REG_SZ,
                Some(&mut ty),
                Some(buf.as_mut_ptr().cast::<c_void>()),
                Some(&mut cb),
            )
        };
        if rc == ERROR_SUCCESS {
            let units = &buf[..(cb as usize / 2).min(buf.len())];
            let end = units.iter().position(|&u| u == 0).unwrap_or(units.len());
            return Some(String::from_utf16_lossy(&units[..end]).trim().to_string());
        }
        // The value grew between the two calls: ask again.
        size = cb.max(size * 2);
    }
    None
}

// ---------------------------------------------------------------- memory

fn installed_ram_gb() -> Option<u32> {
    let mut kib = 0u64;
    // SAFETY: valid out pointer.
    if unsafe { GetPhysicallyInstalledSystemMemory(&mut kib) }.is_ok() && kib > 0 {
        return Some(kib_to_gb_rounded(kib));
    }
    let mut st = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: `st.dwLength` is set; valid out pointer.
    if unsafe { GlobalMemoryStatusEx(&mut st) }.is_ok() && st.ullTotalPhys > 0 {
        return Some(bytes_to_gb_rounded(st.ullTotalPhys));
    }
    None
}

/// The raw SMBIOS table, parsed. `None` when the firmware table is not
/// readable.
fn read_smbios() -> Option<SmbiosInfo> {
    let provider = FIRMWARE_TABLE_PROVIDER(RSMB);
    // SAFETY: a size query with no buffer.
    let need = unsafe { GetSystemFirmwareTable(provider, 0, None) } as usize;
    if need == 0 {
        return None;
    }
    let mut buf = vec![0u8; need];
    // SAFETY: `buf` is writable for its whole length.
    let got = unsafe { GetSystemFirmwareTable(provider, 0, Some(&mut buf)) } as usize;
    if got == 0 || got > buf.len() {
        return None;
    }
    rsmb_table(&buf[..got]).map(parse_smbios)
}

/// No system battery means a desktop; used when the chassis type is not
/// usable.
fn desktop_from_battery() -> Option<bool> {
    let mut st = SYSTEM_POWER_STATUS::default();
    // SAFETY: valid out pointer.
    unsafe { GetSystemPowerStatus(&mut st) }.ok()?;
    match st.BatteryFlag {
        128 => Some(true),
        255 => None,
        _ => Some(false),
    }
}

// ------------------------------------------------------------------- GPU

fn gpu_adapters() -> Option<Vec<GpuAdapter>> {
    // SAFETY: plain COM-free factory creation; the interface is released on
    // drop.
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.ok()?;
    let mut out = Vec::new();
    for i in 0..32u32 {
        // SAFETY: valid factory; enumeration ends with an error.
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(i) }) else {
            break;
        };
        // SAFETY: valid adapter.
        let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
            continue;
        };
        let end = desc
            .Description
            .iter()
            .position(|&u| u == 0)
            .unwrap_or(desc.Description.len());
        out.push(GpuAdapter {
            name: String::from_utf16_lossy(&desc.Description[..end])
                .trim()
                .to_string(),
            vendor_id: desc.VendorId,
            dedicated_bytes: desc.DedicatedVideoMemory as u64,
            software: desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0,
            // SAFETY: valid adapter; an adapter with no screen attached
            // reports an error for output 0.
            drives_display: unsafe { adapter.EnumOutputs(0) }.is_ok(),
        });
    }
    Some(out)
}

// ------------------------------------------------------------------- NIC

fn nic_candidates() -> Option<Vec<NicCandidate>> {
    const ERROR_BUFFER_OVERFLOW: u32 = 111;
    let flags = GAA_FLAG_INCLUDE_GATEWAYS
        | GAA_FLAG_SKIP_ANYCAST
        | GAA_FLAG_SKIP_MULTICAST
        | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size = 16 * 1024u32;
    for _ in 0..4 {
        // u64 elements keep the buffer 8-byte aligned for the structs.
        let mut buf = vec![0u64; (size as usize).div_ceil(8)];
        let first = buf.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        // SAFETY: `first` points to `size` writable bytes; `size` is updated
        // with the needed length on overflow.
        let status = unsafe {
            GetAdaptersAddresses(u32::from(AF_UNSPEC.0), flags, None, Some(first), &mut size)
        };
        if status == ERROR_BUFFER_OVERFLOW {
            continue;
        }
        if status != 0 {
            return None;
        }
        let mut out = Vec::new();
        let mut cur = first as *const IP_ADAPTER_ADDRESSES_LH;
        while !cur.is_null() {
            // SAFETY: the call succeeded, so the list is valid inside `buf`,
            // which stays alive for the walk.
            let a = unsafe { &*cur };
            let description = if a.Description.is_null() {
                String::new()
            } else {
                // SAFETY: a non-null Description is a NUL-terminated wide
                // string inside the buffer.
                unsafe { a.Description.to_string() }.unwrap_or_default()
            };
            out.push(NicCandidate {
                description,
                wired: a.IfType == IF_TYPE_ETHERNET_CSMACD,
                up: a.OperStatus == IfOperStatusUp,
                has_gateway: !a.FirstGatewayAddress.is_null(),
                speed_bps: a.TransmitLinkSpeed,
            });
            cur = a.Next;
        }
        return Some(out);
    }
    None
}

// ------------------------------------------------------------------ disk

/// (free bytes available to this user, total bytes) of the system drive.
fn system_drive_space() -> Option<(u64, u64)> {
    let drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".to_string());
    let root = wide(&format!("{}\\", drive.trim_end_matches(['\\', '/'])));
    let (mut free, mut total) = (0u64, 0u64);
    // SAFETY: NUL-terminated path; valid out pointers.
    unsafe {
        GetDiskFreeSpaceExW(
            PCWSTR(root.as_ptr()),
            Some(&mut free),
            Some(&mut total),
            None,
        )
    }
    .ok()?;
    (total > 0).then_some((free, total))
}

// ------------------------------------------------------------------- WSL

/// `Some(false)` when there is no `.wslconfig`; `None` when it exists but
/// cannot be read.
fn wsl_capped() -> Option<bool> {
    let home = std::env::var_os("USERPROFILE")?;
    let path = PathBuf::from(home).join(".wslconfig");
    match std::fs::read(&path) {
        Ok(bytes) => Some(wsl_has_caps(&decode_text_file(&bytes))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Some(false),
        Err(_) => None,
    }
}

// ------------------------------------------------------------------ date

/// Today's local date as `YYYY-MM-DD`.
fn today() -> String {
    // SAFETY: no arguments.
    let t = unsafe { GetLocalTime() };
    format!("{:04}-{:02}-{:02}", t.wYear, t.wMonth, t.wDay)
}

// ------------------------------------------------------------------- VBS

/// Whether virtualization-based security is running, from one read-only
/// PowerShell `Get-CimInstance Win32_DeviceGuard` query (10 s timeout, no
/// profile, no window). This is the only place a child process is started;
/// there is no registry value that says VBS is actually running. `None` when
/// PowerShell is missing, times out or prints something unexpected.
pub fn vbs_running() -> Option<bool> {
    // The shared, fixed-script PowerShell helper (see `crate::pshell`).
    let out = crate::pshell::run_script(DEVICEGUARD_SCRIPT, &[], POWERSHELL_TIMEOUT).ok()?;
    if !out.success() {
        return None;
    }
    parse_deviceguard_json(&out.stdout)
}

/// Description of the primary wired adapter, as `detect` stores it in
/// `HardwareReport::nic` (for example "Realtek PCIe ... Controller"). Used by
/// the shell backend to find the adapter its fixed scripts act on. `None`
/// when no suitable adapter is found.
pub fn primary_nic_description() -> Option<String> {
    let list = nic_candidates()?;
    pick_nic(&list)
        .map(|n| n.description.clone())
        .filter(|d| !d.is_empty())
}
