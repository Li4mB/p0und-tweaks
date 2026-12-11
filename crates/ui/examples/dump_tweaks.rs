//! Prints every line of the CHOOSE TWEAKS screen with the exact settings
//! behind it, as JSON. The website's "every setting it can change" page is
//! made from this, so that page cannot drift from what the app really does:
//!
//! `cargo run -q -p p0und-ui --example dump_tweaks > site/data/tweaks.json`
//!
//! Nothing on this PC is read or changed. The adapter and power plan that a
//! real PC would fill in are stand-ins (all zeros).

use p0und_core::catalogue::{self, CatalogueContext};
use p0und_ui::plain;
use serde_json::json;

/// Stands for "your network adapter" in adapter-specific settings.
const ADAPTER: &str = "{00000000-0000-0000-0000-000000000000}";
/// Stands for "your current power plan".
const PLAN: &str = "00000000-0000-0000-0000-000000000000";
/// A network adapter of the one family the adapter tweaks exist for.
const NIC: &str = "Realtek PCIe 2.5GbE Family Controller";

fn main() {
    let entries = catalogue::entries_for(&CatalogueContext {
        adapter_guid: Some(ADAPTER),
        active_scheme: Some(PLAN),
        nic_name: Some(NIC),
        portable: false,
    });
    let lines: Vec<serde_json::Value> = plain::TWEAKS
        .iter()
        .map(|line| {
            let tweaks: Vec<serde_json::Value> = line
                .ids
                .iter()
                .filter_map(|id| entries.iter().find(|e| e.spec.id == *id))
                .map(|e| {
                    let sets: Vec<serde_json::Value> = e
                        .spec
                        .sets
                        .iter()
                        .map(|(key, value)| json!({ "key": key, "value": value }))
                        .collect();
                    json!({
                        "id": e.spec.id,
                        "title": e.spec.title,
                        "description": e.description,
                        "risk": format!("{:?}", e.spec.risk),
                        "when": format!("{:?}", e.spec.cadence),
                        "needs_restart": e.spec.needs_reboot,
                        "requires": e.spec.requires.iter().map(|r| format!("{r:?}")).collect::<Vec<_>>(),
                        "sets": sets,
                    })
                })
                .collect();
            json!({
                "key": line.key,
                "name": line.name,
                "expert": line.expert,
                "hint": line.hint,
                "tweaks": tweaks,
            })
        })
        .collect();
    let out = json!({ "adapter": ADAPTER, "plan": PLAN, "lines": lines });
    println!(
        "{}",
        serde_json::to_string_pretty(&out).expect("plain data")
    );
}
