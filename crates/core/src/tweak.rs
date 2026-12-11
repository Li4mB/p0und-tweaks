//! Tweak model: what a tweak is, how risky, how well evidenced.

use serde::{Deserialize, Serialize};

use crate::state::StateKey;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Risk {
    None,
    Low,
    Medium,
    SecurityTradeoff,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Evidence {
    Proven,
    Plausible,
    Folklore,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Cadence {
    PerSession,
    Standing,
}

/// Hardware or OS a tweak needs. The check itself (`satisfied`) is added
/// where the machine can be probed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Requirement {
    /// Games render on an NVIDIA adapter.
    NvidiaGpu,
    /// The screen is connected to an NVIDIA adapter (on a laptop with two
    /// graphics chips it often is not, even with an NVIDIA chip inside).
    NvidiaDisplay,
    RealtekNic,
    WindowsBuildAtLeast(u32),
    Desktop,
}

/// A tweak: an ordered list of state changes plus its labels.
#[derive(Debug, Clone)]
pub struct TweakSpec {
    pub id: &'static str,
    pub title: &'static str,
    pub risk: Risk,
    pub evidence: Evidence,
    pub cadence: Cadence,
    pub sets: Vec<(StateKey, String)>,
    pub needs_reboot: bool,
    pub source: &'static str,
    pub default_enabled: bool,
    pub requires: Vec<Requirement>,
}
