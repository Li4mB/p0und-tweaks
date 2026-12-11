//! Network tweaks (catalogue part 3): NIC advanced properties and DSCP
//! marking of game traffic. All are `StateKey::Shell` keys, run through
//! PowerShell by the Windows backend (`p0und_win::shellstate`).
//!
//! * Every one is `Cadence::Standing`, off by default, and is NEVER applied
//!   automatically at game start: changing a NIC property makes Windows
//!   restart the adapter, which drops the link for a few seconds. The user
//!   switches them on from the app, not from a profile.
//! * The `id` of a `StateKey::Shell` is looked up in the fixed list
//!   [`SHELL_IDS`]; an unknown id is an error and is never executed. The
//!   shell text itself is a fixed template in the backend, so nothing a user
//!   or a game controls ever becomes script text. The only dynamic inputs are
//!   the adapter description (validated by [`is_valid_adapter_description`])
//!   and the value (validated by [`is_valid_shell_value`]); both reach
//!   PowerShell through environment variables, never through the command
//!   line.
//! * NIC tweaks need a Realtek NIC (`Requirement::RealtekNic`) and are only
//!   produced by [`super::all_for`] when the detected NIC description names
//!   Realtek (see [`nic_tweaks_for`]). The adapter itself is found by the
//!   backend at run time from the same detection.
//! * A NIC read returns `"<registry value>|{InterfaceGuid}"` (see
//!   [`parse_nic_value`]), so the journalled original names the adapter it
//!   came from and a revert goes to that same adapter (by GUID), never to
//!   whichever adapter detection finds later. If that adapter is gone the
//!   revert fails with a clear `NotFound` and the entry stays pending. The
//!   backend also refuses to write to an adapter that is not Realtek
//!   ([`adapter_allowed`]).
//! * The DSCP tweaks (one per game) create a QoS policy named `p0und-<game>`
//!   that matches the game's executable FILE NAME only (never a path) and
//!   marks its outgoing packets DSCP 46. Nothing in a spec, key or value
//!   holds a path; the executable name comes from [`Game::process_image`].

use super::Entry;
use crate::game::Game;
use crate::hw::is_realtek_nic;
use crate::state::StateKey;
use crate::tweak::{Cadence, Evidence, Requirement, Risk, TweakSpec};

pub const ID_NIC_INTERRUPT_MODERATION: &str = "nic.interrupt_moderation";
pub const ID_NIC_EEE: &str = "nic.eee";
pub const ID_NIC_FLOW_CONTROL: &str = "nic.flow_control";

/// DSCP value for game traffic: 46 is Expedited Forwarding.
pub const DSCP_GAME_TRAFFIC: u8 = 46;

/// Every `StateKey::Shell` id the app understands. Nothing else is run.
pub const SHELL_IDS: [&str; 5] = [
    ID_NIC_INTERRUPT_MODERATION,
    ID_NIC_EEE,
    ID_NIC_FLOW_CONTROL,
    "qos.dscp.fortnite",
    "qos.dscp.valorant",
];

/// The shell id of a game's DSCP policy.
pub fn dscp_shell_id(game: Game) -> &'static str {
    match game {
        Game::Fortnite => "qos.dscp.fortnite",
        Game::Valorant => "qos.dscp.valorant",
        // There is no policy for an added game. This id is not a shell
        // target, so a write under it is refused.
        Game::Custom(_) => "qos.dscp.none",
    }
}

/// Name of the QoS policy created for `game`.
pub fn qos_policy_name(game: Game) -> String {
    format!("p0und-{}", game.id())
}

/// What a shell id stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellTarget {
    /// One advanced property of the primary NIC. `keyword` is the standard
    /// NDIS registry keyword; `values` are the registry values the tweak may
    /// write (decimal text).
    NicProperty {
        keyword: &'static str,
        values: &'static [&'static str],
    },
    /// The DSCP QoS policy of a game; the value is the DSCP number 0..=63.
    QosDscp { game: Game },
}

/// Allowlist lookup: `None` for any id that is not in [`SHELL_IDS`].
pub fn shell_target(id: &str) -> Option<ShellTarget> {
    // *InterruptModeration: 0 disabled, 1 enabled. *EEE: 0 off, 1 on.
    // *FlowControl: 0 disabled, 1 Tx, 2 Rx, 3 Rx and Tx, 4 auto.
    match id {
        ID_NIC_INTERRUPT_MODERATION => Some(ShellTarget::NicProperty {
            keyword: "*InterruptModeration",
            values: &["0", "1"],
        }),
        ID_NIC_EEE => Some(ShellTarget::NicProperty {
            keyword: "*EEE",
            values: &["0", "1"],
        }),
        ID_NIC_FLOW_CONTROL => Some(ShellTarget::NicProperty {
            keyword: "*FlowControl",
            values: &["0", "1", "2", "3", "4"],
        }),
        "qos.dscp.fortnite" => Some(ShellTarget::QosDscp {
            game: Game::Fortnite,
        }),
        "qos.dscp.valorant" => Some(ShellTarget::QosDscp {
            game: Game::Valorant,
        }),
        _ => None,
    }
}

/// Longest adapter description the backend accepts.
pub const MAX_ADAPTER_DESCRIPTION_LEN: usize = 120;

/// A plain adapter description as Windows prints it: ASCII letters, digits,
/// space, hyphen, underscore, dot, parentheses and `#`, 1 to
/// [`MAX_ADAPTER_DESCRIPTION_LEN`] characters, no leading or trailing space.
/// (The dot is allowed on top of the bare minimum because real descriptions
/// say "2.5GbE"; it is harmless because the text only travels in an
/// environment variable.) Quotes, `$`, backtick, `;`, pipes, wildcards,
/// newlines and every other character are rejected.
pub fn is_valid_adapter_description(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_ADAPTER_DESCRIPTION_LEN
        && s == s.trim_matches(' ')
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b' ' | b'-' | b'_' | b'.' | b'(' | b')' | b'#')
        })
}

/// Strict braced `{8-4-4-4-12}` hex GUID, the form of a network interface's
/// `InterfaceGuid`; nothing before, after or inside.
pub fn is_valid_interface_guid(s: &str) -> bool {
    super::registry::is_braced_guid(s)
}

/// Split a NIC value into its registry value and optional adapter GUID:
/// `"0"` or `"0|{GUID}"`. The registry value is 1 to 3 ASCII digits; the GUID
/// must pass [`is_valid_interface_guid`]. Anything else (empty parts, extra
/// separators, spaces, garbage) is `None`. Whether the value is one the shell
/// id allows is [`is_valid_shell_value`]'s job.
pub fn parse_nic_value(text: &str) -> Option<(&str, Option<&str>)> {
    let (value, guid) = match text.split_once('|') {
        Some((v, g)) => (v, Some(g)),
        None => (text, None),
    };
    if value.is_empty() || value.len() > 3 || !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    match guid {
        Some(g) if !is_valid_interface_guid(g) => None,
        _ => Some((value, guid)),
    }
}

/// `"<value>|<guid>"`: the text a NIC read returns, so the journalled original
/// names the adapter it was read from and a revert goes to the same adapter.
pub fn format_nic_value(value: &str, guid: &str) -> String {
    format!("{value}|{guid}")
}

/// Whether the backend may write to an adapter with this description: it must
/// name Realtek (the same test as `Requirement::RealtekNic`) and be a plain
/// description. Fails closed for anything else.
pub fn adapter_allowed(description: &str) -> bool {
    is_realtek_nic(description) && is_valid_adapter_description(description)
}

/// Whether `value` is one the shell id `id` may be given. NIC properties take
/// one of their listed registry values, optionally followed by `|{adapter
/// GUID}` (see [`parse_nic_value`]); a DSCP policy takes a canonical decimal
/// 0..=63 (no sign, no leading zeros). Unknown ids accept nothing.
pub fn is_valid_shell_value(id: &str, value: &str) -> bool {
    match shell_target(id) {
        Some(ShellTarget::NicProperty { values, .. }) => {
            parse_nic_value(value).is_some_and(|(v, _)| values.contains(&v))
        }
        Some(ShellTarget::QosDscp { .. }) => value
            .parse::<u8>()
            .is_ok_and(|n| n <= 63 && n.to_string() == value),
        None => false,
    }
}

fn shell(id: &str, value: &str) -> (StateKey, String) {
    (StateKey::Shell { id: id.to_string() }, value.to_string())
}

#[allow(clippy::too_many_arguments)]
fn entry(
    id: &'static str,
    title: &'static str,
    evidence: Evidence,
    sets: Vec<(StateKey, String)>,
    requires: Vec<Requirement>,
    source: &'static str,
    description: &'static str,
) -> Entry {
    Entry {
        spec: TweakSpec {
            id,
            title,
            risk: Risk::Low,
            evidence,
            cadence: Cadence::Standing,
            sets,
            needs_reboot: false,
            source,
            default_enabled: false,
            requires,
        },
        description,
        conflicts_with: &[],
    }
}

/// The NIC tweaks, for a NIC whose description is `nic`: nothing unless the
/// description names Realtek and passes [`is_valid_adapter_description`]
/// (the backend would refuse it anyway).
pub(super) fn nic_entries(nic: &str) -> Vec<Entry> {
    if !is_realtek_nic(nic) || !is_valid_adapter_description(nic) {
        return Vec::new();
    }
    vec![
        entry(
            "nic_interrupt_moderation_off",
            "Network adapter: interrupt moderation off",
            Evidence::Plausible,
            vec![shell(ID_NIC_INTERRUPT_MODERATION, "0")],
            vec![Requirement::RealtekNic],
            "The *InterruptModeration advanced property (a standard NDIS keyword, 0 = disabled, 1 = enabled; Microsoft Learn, enumeration keywords). With moderation on, the adapter batches incoming packets before raising an interrupt, which saves CPU time but can add a little delay; off, each packet is handled at once. The size of the gain on this PC is unproven here, so the bench harness decides. Changing it makes Windows restart the adapter and drops the link for a few seconds, so this is a standing tweak that is NEVER applied automatically at game start. The original value is journalled and put back on revert.",
            "Turns off the network adapter's interrupt moderation so packets are handed to the CPU as they arrive (slightly more CPU use). It briefly drops the network link when it is switched, so it is never applied automatically at game start.",
        ),
        entry(
            "nic_eee_off",
            "Network adapter: Energy-Efficient Ethernet off",
            Evidence::Plausible,
            vec![shell(ID_NIC_EEE, "0")],
            vec![Requirement::RealtekNic],
            "The *EEE advanced property (IEEE 802.3az Energy-Efficient Ethernet; a standard NDIS keyword, 0 = disabled, 1 = enabled; Microsoft Learn, standardized INF keywords for power management). EEE lets the link sleep between bursts of traffic; waking it takes time, which community tuning lists blame for latency spikes. Whether it matters on this PC is unproven here and the bench harness decides. Changing it makes Windows restart the adapter and drops the link for a few seconds, so this is a standing tweak that is NEVER applied automatically at game start. The original value is journalled and put back on revert.",
            "Turns off Energy-Efficient Ethernet on the network adapter so the link does not sleep between packets. It briefly drops the network link when it is switched, so it is never applied automatically at game start.",
        ),
        entry(
            "nic_flow_control_off",
            "Network adapter: flow control off",
            Evidence::Folklore,
            vec![shell(ID_NIC_FLOW_CONTROL, "0")],
            vec![Requirement::RealtekNic],
            "The *FlowControl advanced property (a standard NDIS keyword; 0 = Tx and Rx disabled, 1 = Tx, 2 = Rx, 3 = Rx and Tx, 4 = auto; Microsoft Learn, enumeration keywords). Flow control lets a link partner pause the adapter; community tuning lists switch it off to avoid pauses, but the gain is undocumented and unproven for a single PC on a home network. Changing it makes Windows restart the adapter and drops the link for a few seconds, so this is a standing tweak that is NEVER applied automatically at game start. The original value is journalled and put back on revert.",
            "Turns off Ethernet flow control (pause frames) on the network adapter. It briefly drops the network link when it is switched, so it is never applied automatically at game start.",
        ),
    ]
}

/// The DSCP tweaks: one per game, no machine facts needed.
pub(super) fn dscp_entries() -> Vec<Entry> {
    vec![
        dscp_entry(
            "dscp_game_traffic_fortnite",
            "Mark Fortnite network traffic with DSCP 46",
            Game::Fortnite,
            "Creates a Windows QoS policy named p0und-fortnite that matches the executable file name FortniteClient-Win64-Shipping.exe (New-NetQosPolicy -AppPathNameMatchCondition, -DSCPAction 46; Microsoft Learn: NetQos module) and removes it again with Remove-NetQosPolicy. DSCP 46 (Expedited Forwarding) only helps if your router, and not just Windows, honours the mark; most internet providers ignore or clear it, so the benefit is unproven and may be nil. Whether Windows tags the packets on this network is also unproven. The policy sits in the persistent policy store until reverted. Standing tweak: it is never applied automatically at game start.",
            "Tags Fortnite's outgoing network packets with DSCP 46 (matched by the program file name FortniteClient-Win64-Shipping.exe) so a router that honours it can send them first. It does nothing if your router ignores the mark, and it is never applied automatically at game start.",
        ),
        dscp_entry(
            "dscp_game_traffic_valorant",
            "Mark Valorant network traffic with DSCP 46",
            Game::Valorant,
            "Creates a Windows QoS policy named p0und-valorant that matches the executable file name VALORANT-Win64-Shipping.exe (New-NetQosPolicy -AppPathNameMatchCondition, -DSCPAction 46; Microsoft Learn: NetQos module) and removes it again with Remove-NetQosPolicy. DSCP 46 (Expedited Forwarding) only helps if your router, and not just Windows, honours the mark; most internet providers ignore or clear it, so the benefit is unproven and may be nil. Whether Windows tags the packets on this network is also unproven. The policy sits in the persistent policy store until reverted. Standing tweak: it is never applied automatically at game start.",
            "Tags Valorant's outgoing network packets with DSCP 46 (matched by the program file name VALORANT-Win64-Shipping.exe) so a router that honours it can send them first. It does nothing if your router ignores the mark, and it is never applied automatically at game start.",
        ),
    ]
}

fn dscp_entry(
    id: &'static str,
    title: &'static str,
    game: Game,
    source: &'static str,
    description: &'static str,
) -> Entry {
    entry(
        id,
        title,
        Evidence::Folklore,
        vec![shell(dscp_shell_id(game), &DSCP_GAME_TRAFFIC.to_string())],
        vec![],
        source,
        description,
    )
}

/// The NIC tweaks for a NIC whose description is `nic` (empty unless it names
/// Realtek and is a plain description).
pub fn nic_tweaks_for(nic: &str) -> Vec<TweakSpec> {
    nic_entries(nic).into_iter().map(|e| e.spec).collect()
}

/// The two DSCP tweaks (they are also part of [`super::all`]).
pub fn dscp_tweaks() -> Vec<TweakSpec> {
    dscp_entries().into_iter().map(|e| e.spec).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sources_name_the_exe_file_names_from_core_game() {
        for e in dscp_entries() {
            let game = if e.spec.id.ends_with("fortnite") {
                Game::Fortnite
            } else {
                Game::Valorant
            };
            assert!(e.spec.source.contains(&game.process_image()));
            assert!(e.description.contains(&game.process_image()));
        }
    }

    #[test]
    fn the_dscp_value_text_is_canonical() {
        assert!(is_valid_shell_value(
            "qos.dscp.fortnite",
            &DSCP_GAME_TRAFFIC.to_string()
        ));
    }
}
