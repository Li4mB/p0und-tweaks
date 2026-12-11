//! The tweak catalogue: every tweak the app can offer, as data.
//!
//! Nothing here applies anything. Each [`TweakSpec`] is run later through the
//! journal and engine (original value journalled first, reverted after a
//! crash), and each carries an honest [`Evidence`](crate::tweak::Evidence)
//! label and a `source`. The measured `verdict` lives in
//! [`crate::verdicts`], never here.
//!
//! Parts: [`registry`] (registry and power tweaks, Task 27), [`session`]
//! (service pauses, background-app demotion and the NVIDIA driver profile,
//! Task 28) and [`network`] (NIC properties and DSCP marking, Task 29).
//!
//! [`TweakSpec`] has no room for a one-line description or for "cannot be on
//! together" links, so each part returns [`Entry`] values that carry them next
//! to the spec. [`all`] is the plain list of specs.

use crate::tweak::TweakSpec;

pub mod network;
pub mod registry;
pub mod session;

pub use network::{dscp_tweaks, nic_tweaks_for};
pub use registry::{power_tweaks_for, tcp_interface_tweaks};
pub use session::{
    is_forbidden_service, nvidia_profile_tweak, nvidia_profile_tweak_for, nvidia_setting_tweak,
    nvidia_setting_tweak_for,
};

/// A catalogue spec plus the facts that do not fit in [`TweakSpec`].
#[derive(Debug, Clone)]
pub struct Entry {
    pub spec: TweakSpec,
    /// One line: WHAT it changes and WHY it might help.
    pub description: &'static str,
    /// Ids of tweaks that must not be on together with this one. Declared on
    /// both sides; [`conflicts`] also accepts a declaration on one side only.
    pub conflicts_with: &'static [&'static str],
}

/// Every part's entries, in catalogue order. Does not include the tweaks that
/// need the active network adapter (see [`entries_for`]).
pub fn entries() -> Vec<Entry> {
    let mut v = registry::entries();
    v.extend(session::entries());
    v.extend(network::dscp_entries());
    v
}

/// Machine facts that some tweaks need before they can be written as data.
/// A field left `None` (or malformed) adds nothing.
#[derive(Debug, Clone, Copy, Default)]
pub struct CatalogueContext<'a> {
    /// Interface GUID of the active network adapter, braces form (see
    /// [`tcp_interface_tweaks`]).
    pub adapter_guid: Option<&'a str>,
    /// GUID of the active power scheme, plain form (see [`power_tweaks_for`]).
    pub active_scheme: Option<&'a str>,
    /// Description of the primary wired adapter (what `HardwareReport::nic`
    /// holds, for example "Realtek PCIe ... Controller"). The NIC tweaks (see
    /// [`nic_tweaks_for`]) are added only when it names a Realtek adapter and
    /// is a plain description.
    pub nic_name: Option<&'a str>,
    /// The PC runs on a battery at times (a laptop or tablet). Power tweaks
    /// then change the mains settings only.
    pub portable: bool,
}

/// [`entries`] plus the context-dependent tweaks for `ctx`.
pub fn entries_for(ctx: &CatalogueContext) -> Vec<Entry> {
    let mut v = entries();
    if let Some(guid) = ctx.adapter_guid {
        v.extend(registry::tcp_entries(guid));
    }
    if let Some(scheme) = ctx.active_scheme {
        v.extend(registry::power_entries(scheme, ctx.portable));
    }
    if let Some(nic) = ctx.nic_name {
        v.extend(network::nic_entries(nic));
    }
    v
}

/// Every tweak that does not depend on the machine's network adapter.
pub fn all() -> Vec<TweakSpec> {
    entries().into_iter().map(|e| e.spec).collect()
}

/// [`all`] plus the tweaks that need machine facts: `tcp_ack_frequency` and
/// `tcp_no_delay` for `ctx.adapter_guid`, `usb_selective_suspend_off` and
/// `pcie_link_state_off` for `ctx.active_scheme`, and the three `nic_*`
/// tweaks when `ctx.nic_name` names a Realtek adapter.
pub fn all_for(ctx: &CatalogueContext) -> Vec<TweakSpec> {
    entries_for(ctx).into_iter().map(|e| e.spec).collect()
}

/// The spec with this id from [`all`]. The context-dependent tweaks are not
/// found here; build them with [`all_for`].
pub fn find(id: &str) -> Option<TweakSpec> {
    entries().into_iter().map(|e| e.spec).find(|s| s.id == id)
}

/// The one-line description of a catalogue tweak (including the
/// context-dependent ones, whose text does not depend on the context).
pub fn description(id: &str) -> Option<&'static str> {
    // Any valid GUIDs will do: the description is the same for every context.
    let ctx = CatalogueContext {
        adapter_guid: Some("{00000000-0000-0000-0000-000000000000}"),
        active_scheme: Some("00000000-0000-0000-0000-000000000000"),
        nic_name: Some("Realtek PCIe Description Only Controller"),
        portable: false,
    };
    entries_for(&ctx)
        .into_iter()
        .find(|e| e.spec.id == id)
        .map(|e| e.description)
}

/// True if tweaks `a` and `b` must not be on together. Symmetric; false for
/// unknown ids and for a tweak against itself.
pub fn conflicts(a: &str, b: &str) -> bool {
    if a == b {
        return false;
    }
    entries().iter().any(|e| {
        (e.spec.id == a && e.conflicts_with.contains(&b))
            || (e.spec.id == b && e.conflicts_with.contains(&a))
    })
}

/// The game a per-game tweak belongs to, read from its id:
/// `nvidia_<game>_*`, `nvidia_profile_<game>` and `dscp_game_traffic_<game>`.
/// `None` for a tweak that is not tied to one game.
///
/// A per-game tweak writes that game's own driver profile or traffic rule, so
/// it must never be applied on behalf of another game.
pub fn tweak_game(id: &str) -> Option<crate::game::Game> {
    use crate::game::Game;
    [Game::Fortnite, Game::Valorant].into_iter().find(|g| {
        let gid = g.id();
        id.strip_prefix("nvidia_profile_") == Some(gid)
            || id.strip_prefix("dscp_game_traffic_") == Some(gid)
            || id
                .strip_prefix("nvidia_")
                .and_then(|rest| rest.strip_prefix(gid))
                .is_some_and(|rest| rest.starts_with('_'))
    })
}
