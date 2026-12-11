//! Registry and power tweaks (catalogue part 1).
//!
//! Every value is the typed text of [`RegValue`] (`dword:..`, `sz:..`) or, for
//! power settings, a decimal index. The engine journals the original first, so
//! a value that did not exist before is removed again on revert.
//!
//! Notes that apply to several tweaks:
//!
//! * The two power settings (`usb_selective_suspend_off`,
//!   `pcie_link_state_off`) are keyed by the EXPLICIT GUID of the scheme that
//!   is active when the catalogue is built ([`power_tweaks_for`]), never by the
//!   `SCHEME_CURRENT` alias: the alias is resolved at write time and again at
//!   revert time, so a plan switch in between would send the revert into the
//!   wrong scheme.
//! * A power-plan switch to a scheme the PC does not have (the Ultimate
//!   Performance scheme on Home, the High performance scheme on a Modern
//!   Standby PC) makes `powercfg /setactive` fail. The engine has already
//!   journalled the original active scheme by then, so it returns
//!   `EngineError::Write` carrying that entry; reverting it writes the
//!   original (still active) scheme back, which changes nothing.
//! * Source texts name only what was checked: Microsoft Learn pages that were
//!   read, and "community tuning lists" for values Microsoft does not document.

use super::Entry;
use crate::regval::RegValue;
use crate::state::{Hive, StateKey};
use crate::tweak::{Cadence, Evidence, Requirement, Risk, TweakSpec};

const GAME_CONFIG_STORE: &str = r"System\GameConfigStore";
const GAME_DVR: &str = r"Software\Microsoft\Windows\CurrentVersion\GameDVR";
const GAME_BAR: &str = r"Software\Microsoft\GameBar";
const MOUSE: &str = r"Control Panel\Mouse";
const GRAPHICS_DRIVERS: &str = r"SYSTEM\CurrentControlSet\Control\GraphicsDrivers";
const SYSTEM_PROFILE: &str =
    r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Multimedia\SystemProfile";
const PRIORITY_CONTROL: &str = r"SYSTEM\CurrentControlSet\Control\PriorityControl";
const KERNEL: &str = r"SYSTEM\CurrentControlSet\Control\Session Manager\kernel";
const DWM: &str = r"SOFTWARE\Microsoft\Windows\Dwm";
const TCP_INTERFACES: &str = r"SYSTEM\CurrentControlSet\Services\Tcpip\Parameters\Interfaces";

const BALANCED: &str = "381b4222-f694-41f0-9685-ff5bb260df2e";
const HIGH_PERFORMANCE: &str = "8c5e7fda-e8bf-4a96-9a85-a6e23a8c635c";
const ULTIMATE_PERFORMANCE: &str = "e9a42b02-d5df-448d-aa00-03f14749eb61";

/// Power settings subgroup "USB settings" and setting "USB selective suspend".
const USB_SUBGROUP: &str = "2a737441-1930-4402-8d77-b2bebba308a3";
const USB_SUSPEND: &str = "48e6b7a6-50f5-4782-a5d4-53bb8f07e226";
/// Subgroup "PCI Express" and setting "Link State Power Management".
const PCIE_SUBGROUP: &str = "501a4d13-42af-4429-9fd1-a8218c268e20";
const PCIE_LINK_STATE: &str = "ee12f906-d277-404b-b6da-e5fa1a576df5";

fn key(hive: Hive, path: &str, name: &str) -> StateKey {
    StateKey::Registry {
        hive,
        path: path.to_string(),
        name: name.to_string(),
    }
}

fn dword(hive: Hive, path: &str, name: &str, v: u32) -> (StateKey, String) {
    (key(hive, path, name), RegValue::Dword(v).encode())
}

fn string(hive: Hive, path: &str, name: &str, v: &str) -> (StateKey, String) {
    (key(hive, path, name), RegValue::Sz(v.to_string()).encode())
}

/// One power setting on the scheme `scheme`: for mains and battery on a
/// desktop, for mains only on a `portable` PC (a laptop's battery settings
/// are what keep it alive unplugged; a gaming tweak has no business there).
fn power_ac_dc(
    scheme: &str,
    subgroup: &str,
    setting: &str,
    value: &str,
    portable: bool,
) -> Vec<(StateKey, String)> {
    let supplies: &[bool] = if portable { &[true] } else { &[true, false] };
    supplies
        .iter()
        .copied()
        .map(|ac| {
            (
                StateKey::PowerSetting {
                    scheme: scheme.to_string(),
                    subgroup: subgroup.to_string(),
                    setting: setting.to_string(),
                    ac,
                },
                value.to_string(),
            )
        })
        .collect()
}

const PLAN_SOURCE_COMMON: &str = "One of the built-in Windows power schemes (its GUID is what `powercfg /list` prints). Whether the plan changes frame times on this PC is unproven here: the three-way bench comparison measures it.";

/// A registry or power tweak with the fields every one of them shares.
#[allow(clippy::too_many_arguments)]
fn entry(
    id: &'static str,
    title: &'static str,
    risk: Risk,
    evidence: Evidence,
    cadence: Cadence,
    sets: Vec<(StateKey, String)>,
    needs_reboot: bool,
    requires: Vec<Requirement>,
    source: &'static str,
    description: &'static str,
    conflicts_with: &'static [&'static str],
) -> Entry {
    Entry {
        spec: TweakSpec {
            id,
            title,
            risk,
            evidence,
            cadence,
            sets,
            needs_reboot,
            source,
            default_enabled: false,
            requires,
        },
        description,
        conflicts_with,
    }
}

/// The registry and power-plan tweaks that need no machine facts. Every one
/// is off by default: none has a stored kept verdict yet.
pub(super) fn entries() -> Vec<Entry> {
    use Cadence::Standing;
    use Evidence::{Folklore, Plausible};
    vec![
        entry(
            "gamedvr_off",
            "Turn off Xbox Game DVR background recording",
            Risk::Low,
            Plausible,
            Standing,
            vec![
                dword(Hive::Hkcu, GAME_CONFIG_STORE, "GameDVR_Enabled", 0),
                dword(Hive::Hkcu, GAME_DVR, "AppCaptureEnabled", 0),
            ],
            false,
            vec![],
            "AppCaptureEnabled (GameDVR key) is the per-user switch behind Settings > Gaming > Captures background recording; GameDVR_Enabled (GameConfigStore key) is a separate, broader per-user Game DVR flag. Community tuning lists set both to 0; Microsoft does not document these two values. Background capture is an extra encode and disk workload while a game runs, but no measured benefit is cited here, so this is Plausible and the bench harness decides.",
            "Stops Windows from recording game video in the background (Game DVR), which can cost GPU encode time and disk writes while you play.",
            &[],
        ),
        entry(
            "game_mode_on",
            "Make sure Windows Game Mode is on",
            Risk::None,
            Plausible,
            Standing,
            vec![dword(Hive::Hkcu, GAME_BAR, "AutoGameModeEnabled", 1)],
            false,
            vec![],
            "Settings > Gaming > Game Mode; GameBar\\AutoGameModeEnabled is the per-user value known from community guides (not documented by Microsoft). Microsoft presents Game Mode as prioritising a game's resources, but the size of any gain is not documented and is unproven here.",
            "Turns Windows Game Mode on, which asks Windows to favour the game for CPU and GPU time while it runs.",
            &[],
        ),
        entry(
            "hags_on",
            "Hardware-accelerated GPU scheduling: on",
            Risk::Low,
            Plausible,
            Standing,
            vec![dword(Hive::Hklm, GRAPHICS_DRIVERS, "HwSchMode", 2)],
            true,
            vec![Requirement::WindowsBuildAtLeast(19041)],
            "The Microsoft DirectX Developer Blog post on hardware-accelerated GPU scheduling describes the feature (Windows 10 2004, build 19041+) and the Settings > System > Display > Graphics toggle, but not the registry values. HwSchMode 2 = on and 1 = off come from community guides (some also list 0 as driver default). Gain or loss varies by game and driver and is unproven here. The driver must support it; the build is the only check the app can make.",
            "Lets the GPU manage its own video-memory scheduling (HAGS), which can lower CPU overhead; needs a restart.",
            &["hags_off"],
        ),
        entry(
            "hags_off",
            "Hardware-accelerated GPU scheduling: off",
            Risk::Low,
            Plausible,
            Standing,
            vec![dword(Hive::Hklm, GRAPHICS_DRIVERS, "HwSchMode", 1)],
            true,
            vec![Requirement::WindowsBuildAtLeast(19041)],
            "The Microsoft DirectX Developer Blog post on hardware-accelerated GPU scheduling describes the feature (Windows 10 2004, build 19041+) but not the registry values. HwSchMode 2 = on and 1 = off come from community guides. Some players turn it off to avoid stutter or driver issues seen with certain GPU and driver pairs. It is the opposite choice to hags_on; which is faster on this PC is unproven until the bench harness measures it.",
            "Forces the classic driver-managed GPU scheduler (HAGS off), for PCs where the hardware scheduler stutters; needs a restart.",
            &["hags_on"],
        ),
        plan_entry(
            "power_plan_balanced",
            "Switch to the Balanced power plan",
            BALANCED,
            "Switches the active Windows power plan to Balanced, the default, as a baseline in the three-way power plan comparison.",
            PLAN_SOURCE_COMMON,
            &["power_plan_high_performance", "power_plan_current_ultimate"],
        ),
        plan_entry(
            "power_plan_high_performance",
            "Switch to the High performance power plan",
            HIGH_PERFORMANCE,
            "Switches the active Windows power plan to High performance (the scheme is hidden on some Modern Standby PCs; the switch then fails and nothing changes).",
            PLAN_SOURCE_COMMON,
            &["power_plan_balanced", "power_plan_current_ultimate"],
        ),
        plan_entry(
            "power_plan_current_ultimate",
            "Switch to the Ultimate Performance power plan, if present",
            ULTIMATE_PERFORMANCE,
            "Switches the active power plan to the Ultimate Performance scheme if present; on Home it only exists after `powercfg -duplicatescheme`, and if it is missing the switch fails and nothing changes.",
            "The Ultimate Performance scheme (e9a42b02-d5df-448d-aa00-03f14749eb61) is not present on every edition (commonly reported: built in on Pro for Workstations, created on other editions with powercfg -duplicatescheme). This tweak never creates it. If the scheme is missing, powercfg /setactive fails, the engine reports a write error and the revert is a no-op. Whether it beats Balanced here is unproven: the three-way bench comparison measures it.",
            &["power_plan_balanced", "power_plan_high_performance"],
        ),
        entry(
            "mouse_accel_off",
            "Turn off Windows pointer acceleration",
            Risk::Low,
            Folklore,
            Standing,
            vec![
                string(Hive::Hkcu, MOUSE, "MouseSpeed", "0"),
                string(Hive::Hkcu, MOUSE, "MouseThreshold1", "0"),
                string(Hive::Hkcu, MOUSE, "MouseThreshold2", "0"),
            ],
            false,
            vec![],
            "Microsoft Learn, SystemParametersInfo SPI_SETMOUSE: the three values are the two acceleration thresholds and the acceleration flag; all 0 is \"Enhance pointer precision\" off. Common in aim guides, but both games are reported to read the mouse as raw input, so this mostly changes the desktop and menus; the gain for these games is unproven. The registry values are read at sign-in; to apply or revert in the running session the app must also call SystemParametersInfo (SPI_SETMOUSE).",
            "Turns off Windows pointer acceleration so desktop and menu mouse movement is 1:1; the games are reported to ignore it in play, so the gain for them is doubtful.",
            &[],
        ),
        entry(
            "network_throttling_off",
            "Turn off multimedia network throttling",
            Risk::Low,
            Folklore,
            Standing,
            vec![dword(
                Hive::Hklm,
                SYSTEM_PROFILE,
                "NetworkThrottlingIndex",
                0xffff_ffff,
            )],
            true,
            vec![],
            "NetworkThrottlingIndex is undocumented by Microsoft (the MMCSS page on Microsoft Learn describes SystemResponsiveness and the task keys, not this value). Community tuning lists set 0xffffffff to turn the multimedia packet limit off. Gameplay traffic of both games is UDP and not a multimedia-scheduler task, so the gain is unproven. A restart is the safe way to be sure the value is read.",
            "Removes a packet-rate cap that community lists say applies while multimedia tasks run; popular in tuning lists, with no known effect on Fortnite or Valorant traffic. Restart to be sure.",
            &[],
        ),
        entry(
            "system_responsiveness",
            "Set SystemResponsiveness to 0 (likely no effect)",
            Risk::Low,
            Folklore,
            Standing,
            vec![dword(Hive::Hklm, SYSTEM_PROFILE, "SystemResponsiveness", 0)],
            false,
            vec![],
            "Microsoft Learn, \"Multimedia Class Scheduler Service\": SystemResponsiveness is the percentage of CPU guaranteed to low-priority tasks (example value 20); values not divisible by 10 are rounded down, and values below 10 and above 100 are clamped to 20. So 0 is likely treated as 20 and likely changes nothing. Community tuning lists recommend 0 anyway; any gain is unproven.",
            "Asks for 0% of CPU reserved for background work instead of 20%, but Microsoft documents that values below 10 are clamped to 20, so this likely has no effect.",
            &[],
        ),
        entry(
            "win32_priority_separation",
            "Short, variable CPU quanta with foreground boost (Win32PrioritySeparation 0x26)",
            Risk::Low,
            Folklore,
            Standing,
            vec![dword(
                Hive::Hklm,
                PRIORITY_CONTROL,
                "Win32PrioritySeparation",
                0x26,
            )],
            false,
            vec![],
            "0x26 is the value community gaming guides popularise; Microsoft does not document it as a tuning value. The Windows client default is commonly reported as 0x2, and community sources describe 0x2 and 0x26 as giving equivalent short, variable quanta with foreground boost, so this is usually a no-op and any gain is unproven. The engine journals the original value; the app should show \"already equal\" and skip the tweak when it already reads 0x26.",
            "Sets the CPU scheduler's foreground boost and time-slice flags to 0x26, which Windows 11 client largely uses already; usually no change.",
            &[],
        ),
        entry(
            "timer_resolution_requests",
            "Honour timer-resolution requests system-wide",
            Risk::Low,
            Folklore,
            Standing,
            vec![dword(Hive::Hklm, KERNEL, "GlobalTimerResolutionRequests", 1)],
            true,
            vec![],
            "Microsoft Learn, timeBeginPeriod remarks: before Windows 10 2004 a process's timer-resolution request was global; since 2004 it applies to the requesting process only, and since Windows 11 a fully occluded or minimised window-owning process is not guaranteed a finer resolution. GlobalTimerResolutionRequests itself is undocumented by Microsoft and comes from community sources, which describe it as restoring the old system-wide behaviour. Whether it helps these games is unproven; a finer timer costs a little power. Marked reboot to be safe.",
            "Community-reported switch to make one program's request for a finer system timer apply to every program again, which might steady frame pacing; marked as needing a restart.",
            &[],
        ),
        entry(
            "mpo_off",
            "Turn off Multiplane Overlay (MPO)",
            Risk::Medium,
            Folklore,
            Standing,
            vec![dword(Hive::Hklm, DWM, "OverlayTestMode", 5)],
            true,
            vec![Requirement::NvidiaDisplay],
            "OverlayTestMode = 5 under Windows\\Dwm is undocumented by Microsoft; it is a community-reported workaround for flicker, black screens and stutter, mostly reported on NVIDIA GPUs, and is reported ineffective on recent Windows 11 builds (24H2 and later). It is a diagnostic switch, not a performance setting: it changes how the desktop compositor presents windows. Any gain is unproven. Medium risk; off unless a display fault points at MPO. A restart is needed.",
            "Disables the Desktop Window Manager's multiplane overlay path, a community workaround for flicker and stutter on some NVIDIA setups; not a general speed-up, reported ineffective on newer Windows 11, and needs a restart.",
            &[],
        ),
    ]
}

/// A power-plan switch.
fn plan_entry(
    id: &'static str,
    title: &'static str,
    guid: &str,
    description: &'static str,
    source: &'static str,
    conflicts_with: &'static [&'static str],
) -> Entry {
    entry(
        id,
        title,
        Risk::Low,
        Evidence::Plausible,
        Cadence::PerSession,
        vec![(StateKey::ActivePowerScheme, guid.to_string())],
        false,
        vec![],
        source,
        description,
        conflicts_with,
    )
}

/// `xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx`, ASCII hex digits only.
fn is_plain_guid(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

/// Strict `{8-4-4-4-12}` hex GUID text; nothing before, after or inside.
pub(super) fn is_braced_guid(s: &str) -> bool {
    s.strip_prefix('{')
        .and_then(|r| r.strip_suffix('}'))
        .is_some_and(is_plain_guid)
}

/// The power-setting entries for the scheme `active_scheme` (plain GUID, any
/// hex case, stored lower-case); empty for anything else, so the alias
/// `SCHEME_CURRENT` or a malformed value can never reach a key.
pub(super) fn power_entries(active_scheme: &str, portable: bool) -> Vec<Entry> {
    if !is_plain_guid(active_scheme) {
        return Vec::new();
    }
    let scheme = active_scheme.to_ascii_lowercase();
    vec![
        entry(
            "usb_selective_suspend_off",
            "Never power down USB devices to save energy",
            Risk::Low,
            Evidence::Plausible,
            Cadence::PerSession,
            power_ac_dc(&scheme, USB_SUBGROUP, USB_SUSPEND, "0", portable),
            false,
            vec![],
            "The USB selective suspend setting (48e6b7a6-50f5-4782-a5d4-53bb8f07e226 in the USB settings subgroup 2a737441-1930-4402-8d77-b2bebba308a3, as `powercfg /query` lists it); index 0 = disabled. Turning it off for gaming is common advice in community tuning lists; the benefit is unmeasured and the saving it gives up matters mainly on batteries. Written to the scheme that was active when the catalogue was built.",
            "Stops Windows suspending idle USB ports, so a mouse or keyboard never has to wake up on first input; costs a little power, mostly on battery.",
            &[],
        ),
        entry(
            "pcie_link_state_off",
            "Keep PCI Express links at full power",
            Risk::Low,
            Evidence::Plausible,
            Cadence::PerSession,
            power_ac_dc(&scheme, PCIE_SUBGROUP, PCIE_LINK_STATE, "0", portable),
            false,
            vec![],
            "Link State Power Management (ee12f906-d277-404b-b6da-e5fa1a576df5 in the PCI Express subgroup 501a4d13-42af-4429-9fd1-a8218c268e20). Microsoft Learn lists it as a hidden setting, names index 0 \"None\", and warns that system administrators should not change the power plan personality settings. Community tuning lists set it to 0 to avoid link wake-up latency; the benefit is unmeasured. Written to the scheme that was active when the catalogue was built.",
            "Stops Windows lowering the power state of PCI Express links (GPU, NVMe) while you play, avoiding wake-up delays; Microsoft marks the setting hidden and advises against changing it; uses slightly more power.",
            &[],
        ),
    ]
}

/// `usb_selective_suspend_off` and `pcie_link_state_off` written to the power
/// scheme `active_scheme_guid` (a plain GUID such as
/// `381b4222-f694-41f0-9685-ff5bb260df2e`, as the active-scheme read returns
/// it), by explicit GUID rather than `SCHEME_CURRENT`. Anything else yields an
/// empty vector.
pub fn power_tweaks_for(active_scheme_guid: &str) -> Vec<TweakSpec> {
    // As on a desktop; `all_for` with a context handles a portable PC.
    power_entries(active_scheme_guid, false)
        .into_iter()
        .map(|e| e.spec)
        .collect()
}

/// The adapter-specific entries; empty unless `adapter_guid` is a braced GUID.
pub(super) fn tcp_entries(adapter_guid: &str) -> Vec<Entry> {
    if !is_braced_guid(adapter_guid) {
        return Vec::new();
    }
    let path = format!(r"{TCP_INTERFACES}\{adapter_guid}");
    vec![
        entry(
            "tcp_ack_frequency",
            "Acknowledge every TCP packet at once (TcpAckFrequency 1)",
            Risk::Low,
            Evidence::Folklore,
            Cadence::Standing,
            vec![dword(Hive::Hklm, &path, "TcpAckFrequency", 1)],
            false,
            vec![],
            "Microsoft KB 328890 documents TcpAckFrequency (REG_DWORD under the per-interface Tcpip key, default 2): the number of segments received before an acknowledgement is sent. A Microsoft support article also reports that changing it did not change ACK behaviour on Windows Vista, so the effect on Windows 11 is unverified. The gameplay traffic of both games is UDP, so this mostly affects TCP (launchers, downloads, chat); any gain for play is unproven. Applies to new connections.",
            "Makes the active network adapter acknowledge every incoming TCP segment immediately; gameplay is UDP, so it mostly affects launchers and downloads.",
            &[],
        ),
        entry(
            "tcp_no_delay",
            "Send small TCP packets immediately (TCPNoDelay 1)",
            Risk::Low,
            Evidence::Folklore,
            Cadence::Standing,
            vec![dword(Hive::Hklm, &path, "TCPNoDelay", 1)],
            false,
            vec![],
            "TCPNoDelay under the per-interface Tcpip key turns off Nagle's algorithm (waiting to batch small TCP sends). It is undocumented by Microsoft and spread through community tuning lists. The gameplay traffic of both games is UDP, which Nagle does not touch, so this mostly affects TCP and any gain is unproven. Applies to new connections.",
            "Turns off Nagle's algorithm so small TCP sends leave at once; gameplay is UDP, which it does not affect, so only TCP traffic changes.",
            &[],
        ),
    ]
}

/// The two adapter-specific tweaks (`tcp_ack_frequency`, `tcp_no_delay`) for
/// the adapter whose interface GUID is `adapter_guid`, written in the braces
/// form `{4D36E972-E325-11CE-BFC1-08002BE10318}`. Anything else (no braces,
/// wrong length, a non-hex digit, extra text such as a path) yields an empty
/// vector, so a bad GUID can never address another registry key.
pub fn tcp_interface_tweaks(adapter_guid: &str) -> Vec<TweakSpec> {
    tcp_entries(adapter_guid)
        .into_iter()
        .map(|e| e.spec)
        .collect()
}
