//! Hardware report, requirement gating and plain-language advice.
//!
//! [`HardwareReport`] is a snapshot of the parts of this PC that decide which
//! tweaks apply. The live reader is `p0und_win::hwdetect::detect` (read-only,
//! run once on demand, never in a loop); everything here is pure so it can be
//! tested with synthetic reports and byte buffers. Nothing in a report is ever
//! sent anywhere.
//!
//! [`satisfied`] decides whether a tweak's [`Requirement`] holds. A field that
//! could not be read is the neutral value (empty text, 0, false, `Unknown`) and
//! is listed in `HardwareReport::unreadable`, so a requirement on it is simply
//! not met and the tweak stays hidden.
//!
//! [`advice`] never suggests turning off VBS/HVCI, Secure Boot, TPM, IOMMU,
//! Defender or Spectre mitigations. For VBS it says the opposite.

use serde::{Deserialize, Serialize};

use crate::ini::ini_get;
use crate::tweak::Requirement;

/// Who made the display adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum GpuVendor {
    Nvidia,
    Amd,
    Intel,
    Other,
    #[default]
    Unknown,
}

impl GpuVendor {
    /// The text form (also the serde form): the variant name.
    pub fn as_str(self) -> &'static str {
        match self {
            GpuVendor::Nvidia => "Nvidia",
            GpuVendor::Amd => "Amd",
            GpuVendor::Intel => "Intel",
            GpuVendor::Other => "Other",
            GpuVendor::Unknown => "Unknown",
        }
    }

    /// Inverse of [`GpuVendor::as_str`], ignoring case and surrounding space.
    pub fn from_text(text: &str) -> Option<GpuVendor> {
        let t = text.trim();
        [
            GpuVendor::Nvidia,
            GpuVendor::Amd,
            GpuVendor::Intel,
            GpuVendor::Other,
            GpuVendor::Unknown,
        ]
        .into_iter()
        .find(|v| v.as_str().eq_ignore_ascii_case(t))
    }

    /// From a PCI vendor id: 0x10DE NVIDIA, 0x1002 (and 0x1022) AMD, 0x8086
    /// Intel, 0 unknown, anything else other.
    pub fn from_pci_id(id: u32) -> GpuVendor {
        match id {
            0x10DE => GpuVendor::Nvidia,
            0x1002 | 0x1022 => GpuVendor::Amd,
            0x8086 => GpuVendor::Intel,
            0 => GpuVendor::Unknown,
            _ => GpuVendor::Other,
        }
    }
}

/// What this PC is. Fixed-size, no hardware serial numbers or identifiers
/// beyond product names.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HardwareReport {
    pub cpu: String,
    pub gpu_vendor: GpuVendor,
    /// Who made the adapter the screen is connected to; `Unknown` in a
    /// report from before this was detected.
    #[serde(default)]
    pub display_gpu_vendor: GpuVendor,
    pub gpu: String,
    /// Installed RAM, whole GB (rounded).
    pub ram_gb: u32,
    /// Speed the memory is running at, MT/s; 0 unknown.
    pub ram_mts: u32,
    /// Speed the memory is rated for, MT/s; 0 unknown. (Added to the brief's
    /// list for the "memory below its rated speed" advice.)
    pub ram_rated_mts: u32,
    /// Description of the primary wired network adapter.
    pub nic: String,
    pub free_disk_gb: u32,
    pub total_disk_gb: u32,
    /// As read from the firmware, e.g. `12/12/2024`.
    pub bios_date: String,
    pub windows_build: u32,
    /// Virtualization-based security is running.
    pub vbs_on: bool,
    /// A desktop chassis (needed by the `Desktop` requirement; added to the
    /// brief's list).
    pub desktop: bool,
    /// `%USERPROFILE%\.wslconfig` caps WSL2 memory or CPUs (added for the WSL
    /// advice).
    pub wsl_capped: bool,
    /// `YYYY-MM-DD` the report was taken. Stored so [`advice`] stays pure.
    pub detected_on: String,
    /// Names of fields that could not be read (left at their neutral value).
    pub unreadable: Vec<String>,
}

/// Whether `r` holds on this hardware. An unreadable field never satisfies a
/// requirement.
pub fn satisfied(r: &Requirement, hw: &HardwareReport) -> bool {
    match r {
        Requirement::NvidiaGpu => hw.gpu_vendor == GpuVendor::Nvidia,
        Requirement::NvidiaDisplay => match hw.display_gpu_vendor {
            GpuVendor::Unknown => hw.gpu_vendor == GpuVendor::Nvidia,
            vendor => vendor == GpuVendor::Nvidia,
        },
        Requirement::RealtekNic => is_realtek_nic(&hw.nic),
        Requirement::WindowsBuildAtLeast(n) => hw.windows_build >= *n,
        Requirement::Desktop => hw.desktop,
    }
}

/// Whether an adapter description names a Realtek NIC (case-insensitive).
pub fn is_realtek_nic(description: &str) -> bool {
    description.to_lowercase().contains("realtek")
}

/// Every requirement holds (an empty list always does).
pub fn satisfied_all(reqs: &[Requirement], hw: &HardwareReport) -> bool {
    reqs.iter().all(|r| satisfied(r, hw))
}

// ---------------------------------------------------------------- advice

/// Disk use above this percent earns a warning.
const DISK_FULL_PERCENT: u64 = 85;
/// Memory running at or below this percent of the module-reported top speed
/// earns a note.
const MEMORY_LOW_PERCENT: u64 = 90;
/// A BIOS older than this many months earns a note.
const BIOS_MAX_AGE_MONTHS: i32 = 18;

/// Advice for this hardware, as of the date stored in the report. Each item is
/// one sentence starting with a stable keyword: `Disk`, `BIOS`, `VBS`,
/// `Memory`, `WSL`, in that order. With no readable `detected_on` the BIOS
/// age check is skipped.
pub fn advice(hw: &HardwareReport) -> Vec<String> {
    advice_inner(hw, parse_bios_date(&hw.detected_on))
}

/// Like [`advice`] with an explicit `(year, month, day)` for today.
pub fn advice_at(hw: &HardwareReport, today: (i32, u32, u32)) -> Vec<String> {
    advice_inner(hw, Some(today))
}

fn advice_inner(hw: &HardwareReport, today: Option<(i32, u32, u32)>) -> Vec<String> {
    let mut out = Vec::new();

    let total = u64::from(hw.total_disk_gb);
    let used = total.saturating_sub(u64::from(hw.free_disk_gb));
    if total > 0 && used * 100 > DISK_FULL_PERCENT * total {
        out.push(format!(
            "Disk is over {}% full (about {}% used; {} GB free of {} GB): keep some room for game updates and shader caches, and remove things you no longer use.",
            DISK_FULL_PERCENT,
            (used * 100 + total / 2) / total,
            hw.free_disk_gb,
            hw.total_disk_gb
        ));
    }

    if let (Some(bios), Some(today)) = (parse_bios_date(&hw.bios_date), today) {
        if today > add_months(bios, BIOS_MAX_AGE_MONTHS) {
            out.push(format!(
                "BIOS is dated {} (more than {} months old): look for a newer version on the motherboard maker's site and read its release notes first. This app never flashes a BIOS.",
                hw.bios_date.trim(),
                BIOS_MAX_AGE_MONTHS
            ));
        }
    }

    if hw.vbs_on {
        out.push("VBS is on. Leave VBS on; this app never changes it.".to_string());
    }

    if hw.ram_mts > 0
        && hw.ram_rated_mts > 0
        && u64::from(hw.ram_mts) * 100 <= u64::from(hw.ram_rated_mts) * MEMORY_LOW_PERCENT
    {
        out.push(format!(
            "Memory runs at {} MT/s; its modules report {} as their top speed. If you expect {}, check the XMP/EXPO profile; some CPUs and boards cap speed.",
            hw.ram_mts, hw.ram_rated_mts, hw.ram_rated_mts
        ));
    }

    if hw.wsl_capped {
        out.push(
            "WSL has memory or CPU caps set in .wslconfig (informational): they limit WSL2 workloads such as Docker, and this app never restarts WSL."
                .to_string(),
        );
    }
    out
}

// ----------------------------------------------------------------- dates

fn is_leap(y: i32) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

fn days_in_month(y: i32, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap(y) => 29,
        2 => 28,
        _ => 0,
    }
}

fn valid_date(y: i32, m: u32, d: u32) -> Option<(i32, u32, u32)> {
    ((1980..=2200).contains(&y) && (1..=12).contains(&m) && d >= 1 && d <= days_in_month(y, m))
        .then_some((y, m, d))
}

/// `date` plus `months`, the day clamped to the length of the target month.
pub fn add_months((y, m, d): (i32, u32, u32), months: i32) -> (i32, u32, u32) {
    let idx = y * 12 + (m as i32 - 1) + months;
    let (ny, nm) = (idx.div_euclid(12), idx.rem_euclid(12) as u32 + 1);
    (ny, nm, d.min(days_in_month(ny, nm)))
}

fn all_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// Parse a firmware date into `(year, month, day)`. Accepts `YYYYMMDD`,
/// `YYYY-MM-DD`, `MM/DD/YYYY` (month first, 1 or 2 digits each) and the
/// 25-character CIM form `YYYYMMDDhhmmss.ffffff+zzz`. Anything else, an
/// impossible date or a year outside 1980..=2200 gives `None`.
pub fn parse_bios_date(text: &str) -> Option<(i32, u32, u32)> {
    let t = text.trim();
    if !t.is_ascii() {
        return None;
    }
    let num = |s: &str| s.parse::<u32>().ok();
    if all_digits(t) && t.len() == 8 {
        return valid_date(num(&t[..4])? as i32, num(&t[4..6])?, num(&t[6..8])?);
    }
    if t.len() == 25 && all_digits(&t[..14]) && t.as_bytes()[14] == b'.' {
        return valid_date(num(&t[..4])? as i32, num(&t[4..6])?, num(&t[6..8])?);
    }
    if t.len() == 10 && t.as_bytes()[4] == b'-' && t.as_bytes()[7] == b'-' {
        let (y, m, d) = (&t[..4], &t[5..7], &t[8..]);
        if all_digits(y) && all_digits(m) && all_digits(d) {
            return valid_date(num(y)? as i32, num(m)?, num(d)?);
        }
        return None;
    }
    let parts: Vec<&str> = t.split('/').collect();
    if let [m, d, y] = parts[..] {
        if all_digits(m) && all_digits(d) && all_digits(y) && m.len() <= 2 && d.len() <= 2 {
            if y.len() != 4 {
                return None;
            }
            return valid_date(num(y)? as i32, num(m)?, num(d)?);
        }
    }
    None
}

// -------------------------------------------------------------- rounding

/// KiB to whole GiB, rounded to nearest (0.5 up), saturating.
pub fn kib_to_gb_rounded(kib: u64) -> u32 {
    let gb = kib.saturating_add(512 * 1024) / (1024 * 1024);
    u32::try_from(gb).unwrap_or(u32::MAX)
}

/// Bytes to whole GiB, rounded to nearest, saturating.
pub fn bytes_to_gb_rounded(bytes: u64) -> u32 {
    u32::try_from(bytes.saturating_add(1 << 29) >> 30).unwrap_or(u32::MAX)
}

/// Bytes to whole GiB, rounded down, saturating.
pub fn bytes_to_gb_floor(bytes: u64) -> u32 {
    u32::try_from(bytes >> 30).unwrap_or(u32::MAX)
}

// ------------------------------------------------------- GPU and NIC pick

/// A display adapter as enumerated by the system.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuAdapter {
    pub name: String,
    pub vendor_id: u32,
    pub dedicated_bytes: u64,
    /// A software (WARP-style) adapter.
    pub software: bool,
    /// A screen is connected to this adapter.
    pub drives_display: bool,
}

/// PCI vendor id of Microsoft's Basic Render / Basic Display adapters.
const MICROSOFT_VENDOR_ID: u32 = 0x1414;

/// The adapter that matters for gaming: skips software adapters and the
/// Microsoft Basic Render adapter, then takes the one with the most dedicated
/// video memory (the first on a tie).
pub fn pick_gpu(adapters: &[GpuAdapter]) -> Option<&GpuAdapter> {
    let mut best: Option<&GpuAdapter> = None;
    for a in adapters
        .iter()
        .filter(|a| !a.software && a.vendor_id != MICROSOFT_VENDOR_ID)
    {
        if best.is_none_or(|b| a.dedicated_bytes > b.dedicated_bytes) {
            best = Some(a);
        }
    }
    best
}

/// The adapter the screen hangs off. On a desktop it is the gaming adapter;
/// on a laptop with two graphics chips the built-in screen is usually wired
/// to the small one while games render on the big one. When no adapter
/// reports a screen, the gaming adapter ([`pick_gpu`]) is assumed.
pub fn pick_display_gpu(adapters: &[GpuAdapter]) -> Option<&GpuAdapter> {
    adapters
        .iter()
        .find(|a| a.drives_display && !a.software && a.vendor_id != MICROSOFT_VENDOR_ID)
        .or_else(|| pick_gpu(adapters))
}

/// A network adapter as enumerated by the system.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NicCandidate {
    pub description: String,
    /// Ethernet (not Wi-Fi, loopback or tunnel).
    pub wired: bool,
    pub up: bool,
    pub has_gateway: bool,
    pub speed_bps: u64,
}

/// Virtual, tunnel and VM adapters, by description.
pub fn is_virtual_nic(description: &str) -> bool {
    let d = description.to_lowercase();
    [
        "virtual",
        "hyper-v",
        "vethernet",
        "vmware",
        "vbox",
        "loopback",
        "tap-",
        "wsl",
        "vpn",
        "tunnel",
        "pseudo",
        "bluetooth",
    ]
    .iter()
    .any(|k| d.contains(k))
}

/// The primary wired adapter: not virtual, wired; an adapter that is up beats
/// one that is down, then one with a default gateway, then the fastest.
pub fn pick_nic(candidates: &[NicCandidate]) -> Option<&NicCandidate> {
    candidates
        .iter()
        .filter(|c| c.wired && !is_virtual_nic(&c.description))
        .max_by_key(|c| (c.up, c.has_gateway, c.speed_bps))
}

// ---------------------------------------------------------------- SMBIOS

/// One populated memory slot (SMBIOS type 17).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryDevice {
    pub size_mb: u32,
    /// Rated speed, MT/s; 0 unknown.
    pub rated_mts: u32,
    /// Speed it is running at, MT/s; 0 unknown.
    pub configured_mts: u32,
}

/// What we read out of the SMBIOS structure table.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SmbiosInfo {
    pub memory: Vec<MemoryDevice>,
    /// Chassis type (SMBIOS type 3), lock bit removed.
    pub chassis_type: Option<u8>,
}

fn u16_at(b: &[u8], off: usize) -> u32 {
    u32::from(u16::from_le_bytes([b[off], b[off + 1]]))
}

fn u32_at(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn memory_device(f: &[u8]) -> Option<MemoryDevice> {
    if f.len() < 0x0E {
        return None;
    }
    let raw = u16_at(f, 0x0C);
    let size_mb = match raw {
        0 => return None, // empty slot
        0xFFFF => 0,      // populated, size unknown
        0x7FFF if f.len() >= 0x20 => u32_at(f, 0x1C),
        0x7FFF => 0,
        r if r & 0x8000 != 0 => (r & 0x7FFF) / 1024,
        r => r,
    };
    let speed = |off: usize, ext: usize| -> u32 {
        if f.len() < off + 2 {
            return 0;
        }
        match u16_at(f, off) {
            0xFFFF if f.len() >= ext + 4 => u32_at(f, ext),
            0xFFFF => 0,
            v => v,
        }
    };
    Some(MemoryDevice {
        size_mb,
        rated_mts: speed(0x15, 0x54),
        configured_mts: speed(0x20, 0x58),
    })
}

/// Parse an SMBIOS structure table (the bytes after the raw-firmware-table
/// header, see [`rsmb_table`]). Reads type 3 (chassis) and type 17 (memory
/// device); stops at the end marker (type 127) or at the first structure that
/// is malformed or cut short. Never panics.
pub fn parse_smbios(table: &[u8]) -> SmbiosInfo {
    let mut info = SmbiosInfo::default();
    let mut off = 0usize;
    while off + 4 <= table.len() {
        let typ = table[off];
        let len = usize::from(table[off + 1]);
        if len < 4 || off + len > table.len() {
            break;
        }
        // The text strings after the formatted area end with two NULs.
        let mut i = off + len;
        let next = loop {
            if i + 1 >= table.len() {
                break None;
            }
            if table[i] == 0 && table[i + 1] == 0 {
                break Some(i + 2);
            }
            i += 1;
        };
        let Some(next) = next else { break };
        let formatted = &table[off..off + len];
        match typ {
            127 => break,
            3 if formatted.len() > 5 && info.chassis_type.is_none() => {
                info.chassis_type = Some(formatted[5] & 0x7F);
            }
            17 => info.memory.extend(memory_device(formatted)),
            _ => {}
        }
        off = next;
    }
    info
}

/// The structure table inside a `GetSystemFirmwareTable('RSMB')` buffer: the
/// 8-byte header (calling method, SMBIOS major and minor, DMI revision, u32
/// table length) is removed and the length is clamped to the data present.
pub fn rsmb_table(raw: &[u8]) -> Option<&[u8]> {
    if raw.len() < 8 {
        return None;
    }
    let declared = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]) as usize;
    let body = &raw[8..];
    Some(&body[..declared.min(body.len())])
}

/// (running speed, rated speed) in MT/s across the populated slots: the
/// slowest non-zero of each, since mixed sticks run at the slowest. 0 unknown.
pub fn memory_speeds(devices: &[MemoryDevice]) -> (u32, u32) {
    let min_nonzero =
        |f: fn(&MemoryDevice) -> u32| devices.iter().map(f).filter(|&v| v > 0).min().unwrap_or(0);
    (
        min_nonzero(|d| d.configured_mts),
        min_nonzero(|d| d.rated_mts),
    )
}

/// SMBIOS chassis type to desktop (`true`) or portable (`false`); `None` for
/// "other", "unknown" and anything unlisted.
pub fn chassis_is_desktop(code: u8) -> Option<bool> {
    match code & 0x7F {
        // Desktop, low profile, pizza box, mini tower, tower, all in one,
        // space-saving, lunch box, rack mount, sealed-case PC, mini PC,
        // compute stick.
        3..=7 | 13 | 15 | 16 | 23 | 24 | 35 | 36 => Some(true),
        // Portable, laptop, notebook, hand held, sub notebook, tablet,
        // convertible, detachable.
        8..=11 | 14 | 30..=32 => Some(false),
        _ => None,
    }
}

// ------------------------------------------------------- other pure parts

/// Decode a text file's bytes: UTF-16 LE or BE when there is a BOM, else UTF-8
/// (a UTF-8 BOM is stripped; invalid sequences become U+FFFD).
pub fn decode_text_file(bytes: &[u8]) -> String {
    let utf16 = |rest: &[u8], le: bool| {
        let units: Vec<u16> = rest
            .chunks_exact(2)
            .map(|c| {
                if le {
                    u16::from_le_bytes([c[0], c[1]])
                } else {
                    u16::from_be_bytes([c[0], c[1]])
                }
            })
            .collect();
        String::from_utf16_lossy(&units)
    };
    match bytes {
        [0xFF, 0xFE, rest @ ..] => utf16(rest, true),
        [0xFE, 0xFF, rest @ ..] => utf16(rest, false),
        [0xEF, 0xBB, 0xBF, rest @ ..] => String::from_utf8_lossy(rest).into_owned(),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

/// `.wslconfig` text sets a memory or processors cap under `[wsl2]`.
pub fn wsl_has_caps(wslconfig: &str) -> bool {
    ["memory", "processors"]
        .iter()
        .any(|k| ini_get(wslconfig, "wsl2", k).is_some_and(|v| !v.is_empty()))
}

/// VBS running from the JSON of
/// `Get-CimInstance Win32_DeviceGuard | ConvertTo-Json`
/// (`VirtualizationBasedSecurityStatus` 2 means running). `None` when the
/// text is not that.
pub fn parse_deviceguard_json(text: &str) -> Option<bool> {
    let v: serde_json::Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    let obj = match &v {
        serde_json::Value::Array(a) => a.first()?,
        other => other,
    };
    let status = obj.get("VirtualizationBasedSecurityStatus")?.as_u64()?;
    Some(status == 2)
}
