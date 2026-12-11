//! The Tweaks page: the catalogue as a table, a verdict per game from the
//! bench results, per-game switches that edit the game profile, and the
//! "Test this tweak" A/B test.
//!
//! [`TweaksVm`] holds every rule and is tested without a window:
//!
//! - a Folklore tweak is never on by default (not even with a kept verdict);
//!   only a stored `Kept` verdict makes any tweak default-on;
//! - a `Worse` or `No effect` verdict disables the switch for that game until
//!   the user makes a separate, deliberate [`Interaction::OverrideBlocked`];
//! - a `Security trade-off` tweak is only switched on with `confirm = true`;
//! - standing network tweaks (the adapter and DSCP ones) are never in a game
//!   profile: the row shows an "apply manually" control instead, disabled
//!   while a game is active;
//! - every profile change is one `Request::SetProfile` with the whole
//!   profile, and a refusal puts the switch back.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;

use eframe::egui::{self, Color32, RichText};
use p0und_core::catalogue::{self, CatalogueContext, Entry};
use p0und_core::compare::Verdict;
use p0und_core::game::Game;
use p0und_core::ipc::{Request, Response};
use p0und_core::session::Profile;
use p0und_core::state::StateKey;
use p0und_core::tweak::{Cadence, Evidence, Risk, TweakSpec};
use p0und_core::verdicts::VerdictStore;

use super::{Outbox, PageView, Shared};
use crate::abtest::{
    spawn_job, AbEvent, AbHandle, AbJob, AbPhase, AbResult, FrameSource, PresentMonSource,
    RetryPolicy,
};
use crate::client::{AgentApi, ClientError, PipeApi, Reply};
use crate::vm::{clean_message, error_text, HwState, LoadState};

const GAMES: [Game; 2] = [Game::Fortnite, Game::Valorant];

/// Hover text for the Folklore label.
pub const FOLKLORE_TOOLTIP: &str = "Folklore: no good evidence for these games. It is off by default; turn it on only if you test it here and it helps.";

const OFFLINE_NOTE: &str =
    "The p0und agent is not running, so profile changes cannot be saved. Start the agent and try again.";
const REVERT_OWED: &str = "A previous test's tweak may still be switched on (switching it off failed). Try again, or run `p0und revert --all` in a terminal, before starting another test.";
const MANUAL_LABEL: &str = "Apply manually (brief link drop)";
const MANUAL_TIP: &str = "Changing a network adapter setting makes Windows restart the adapter, so the link drops for a few seconds. Do it when no game is running. These settings are never part of a game profile.";
const MANUAL_WORKING: &str = "Asked the agent to apply it. This can take a few seconds.";

/// A stored verdict, in words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerdictLabel {
    Kept,
    NoEffect,
    Worse,
    NotTested,
    Inconclusive,
}

impl VerdictLabel {
    pub fn from_verdict(v: Verdict) -> VerdictLabel {
        match v {
            Verdict::Better => VerdictLabel::Kept,
            Verdict::NoEffect => VerdictLabel::NoEffect,
            Verdict::Worse => VerdictLabel::Worse,
            Verdict::Inconclusive => VerdictLabel::Inconclusive,
        }
    }

    pub fn text(self) -> &'static str {
        match self {
            VerdictLabel::Kept => "Kept",
            VerdictLabel::NoEffect => "No effect",
            VerdictLabel::Worse => "Worse",
            VerdictLabel::NotTested => "Not tested",
            VerdictLabel::Inconclusive => "Inconclusive",
        }
    }

    pub fn tip(self) -> &'static str {
        match self {
            VerdictLabel::Kept => "Measured on this PC: the 1% low frame rate got better.",
            VerdictLabel::NoEffect => "Measured on this PC: no difference beyond the noise.",
            VerdictLabel::Worse => "Measured on this PC: the 1% low frame rate got worse.",
            VerdictLabel::NotTested => "Not measured on this PC yet.",
            VerdictLabel::Inconclusive => {
                "The test could not tell: too few runs, or the baseline was too noisy. Run it again."
            }
        }
    }
}

/// A verdict per (tweak id, game), as read from `verdicts.json`.
pub type VerdictMap = HashMap<(String, Game), Verdict>;

/// The verdicts in `store` as a plain map.
pub fn verdicts_from_store(store: &VerdictStore) -> VerdictMap {
    store
        .all()
        .into_iter()
        .map(|v| ((v.tweak_id.clone(), v.game), v.verdict))
        .collect()
}

/// What the user did in the table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Interaction {
    /// Switch a tweak on or off for one game. Switching a security
    /// trade-off ON needs a matching [`Interaction::Confirm`] first.
    Toggle {
        tweak_id: String,
        game: Game,
        on: bool,
    },
    /// The user confirmed a security trade-off for one action on one game.
    /// Sends nothing; arms the next matching `Toggle` (for
    /// [`ConfirmAction::Enable`]) or [`TweaksVm::start_test`] (for
    /// [`ConfirmAction::Test`]) once. Any other interaction withdraws it.
    Confirm {
        tweak_id: String,
        game: Game,
        action: ConfirmAction,
    },
    /// The second, deliberate action that unlocks a switch blocked by a
    /// `Worse` or `No effect` verdict. Sends nothing.
    OverrideBlocked { tweak_id: String, game: Game },
    /// Put the game's profile back to the defaults.
    ResetToDefaults { game: Game },
    /// "Apply manually" on a standing network tweak.
    ApplyManual { tweak_id: String },
    /// Apply the game's saved profile now instead of at the next game start.
    ApplyNow { game: Game },
}

/// A line under the table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub text: String,
    pub is_error: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManualControl {
    pub label: String,
    pub tip: String,
    pub enabled: bool,
    pub disabled_reason: Option<String>,
}

/// One tweak in one game's column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameCell {
    pub game: Game,
    pub verdict: VerdictLabel,
    /// False for standing network tweaks.
    pub has_toggle: bool,
    /// In the game's profile now.
    pub on: bool,
    /// Applied on the PC right now (the agent has it in its journal) and
    /// switched on in this game's profile.
    pub active: bool,
    /// Would be on in a reset profile.
    pub default_on: bool,
    pub toggle_enabled: bool,
    /// Why the switch is locked.
    pub blocked_reason: Option<String>,
    /// The user unlocked a blocked switch.
    pub override_armed: bool,
    /// Switching it on (or testing it) needs a confirm first.
    pub needs_confirm: bool,
    /// The confirm the user has given and not yet used, if it is for this
    /// tweak and game.
    pub confirm_armed: Option<ConfirmAction>,
}

/// What a confirm covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmAction {
    /// Switch the tweak on in the game's profile.
    Enable,
    /// Run an A/B test (the tweak is on for a few minutes).
    Test,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TweakRow {
    pub id: String,
    pub title: String,
    pub description: String,
    pub risk: Risk,
    pub risk_label: String,
    pub risk_tip: String,
    pub evidence: Evidence,
    pub evidence_label: String,
    pub evidence_tip: Option<String>,
    pub folklore: bool,
    pub cadence: Cadence,
    pub cadence_label: String,
    pub needs_reboot: bool,
    /// Titles of tweaks that must not be on together with this one.
    pub conflicts: Vec<String>,
    pub cells: Vec<GameCell>,
    pub manual: Option<ManualControl>,
    /// "Test this tweak" is offered.
    pub can_test: bool,
}

impl TweakRow {
    /// # Panics
    /// Never for the two supported games: every row has a cell for each.
    pub fn cell(&self, game: Game) -> &GameCell {
        self.cells
            .iter()
            .find(|c| c.game == game)
            .expect("every row has a cell per game")
    }
}

/// Where the A/B test is.
#[derive(Debug, Clone, PartialEq)]
pub enum AbState {
    Idle,
    /// Started; the first capture has not begun.
    Starting,
    CapturingA {
        done: usize,
        total: usize,
    },
    ApplyingB,
    CapturingB {
        done: usize,
        total: usize,
    },
    RevertingB,
    Comparing,
    Done(Verdict),
    Failed(String),
    /// Cancel was pressed; waiting for the capture in progress to end and the
    /// tweak to be reverted.
    Cancelling,
    Cancelled,
}

fn risk_texts(r: Risk) -> (&'static str, &'static str) {
    match r {
        Risk::None => (
            "None",
            "Nothing to lose: it only turns on something Windows already offers.",
        ),
        Risk::Low => ("Low", "Easy to undo and unlikely to cause trouble."),
        Risk::Medium => (
            "Medium",
            "Can change how something behaves; read the description first.",
        ),
        Risk::SecurityTradeoff => (
            "Security trade-off",
            "Trades some security for speed. You must confirm before it is switched on.",
        ),
    }
}

fn evidence_texts(e: Evidence) -> (&'static str, Option<&'static str>) {
    match e {
        Evidence::Proven => ("Proven", Some("Measured or documented to help.")),
        Evidence::Plausible => (
            "Plausible",
            Some("Makes sense on paper; the bench on this PC decides."),
        ),
        Evidence::Folklore => ("Folklore (unproven)", Some(FOLKLORE_TOOLTIP)),
    }
}

/// Standing tweaks that go through a shell command and restart the network
/// adapter or add a QoS policy: never part of a game profile.
fn is_standing_network(spec: &TweakSpec) -> bool {
    spec.cadence == Cadence::Standing
        && spec
            .sets
            .iter()
            .any(|(k, _)| matches!(k, StateKey::Shell { .. }))
}

fn blocks_toggle(v: Verdict) -> bool {
    matches!(v, Verdict::Worse | Verdict::NoEffect)
}

fn game_index(g: Game) -> usize {
    match g {
        Game::Fortnite => 0,
        Game::Valorant => 1,
        // These tool pages list the two built-in games only; nothing hands
        // them an added game.
        Game::Custom(_) => unreachable!("the tools pages list the built-in games only"),
    }
}

fn game_name(g: Game) -> &'static str {
    match g {
        Game::Fortnite => "Fortnite",
        Game::Valorant => "Valorant",
        Game::Custom(_) => "Added game",
    }
}

/// The Tweaks page without any drawing.
pub struct TweaksVm {
    /// Rebuild the catalogue when the adapter name changes (false for a
    /// fixed list given to [`TweaksVm::with_entries`]).
    from_catalogue: bool,
    nic: Option<String>,
    adapter_guid: Option<String>,
    active_scheme: Option<String>,
    entries: Vec<Entry>,
    rows: Vec<TweakRow>,
    profiles: [Profile; 2],
    saved: [Profile; 2],
    verdicts: VerdictMap,
    /// Unlocked switches, with the verdict that was blocking them.
    overrides: HashMap<(String, Game), Verdict>,
    /// A given confirm that has not been used yet (one slot).
    armed: Option<(String, Game, ConfirmAction)>,
    game_active: Option<Game>,
    online: bool,
    load: LoadState,
    verdict_error: Option<String>,
    message: Option<Message>,
    ab: AbState,
    ab_current: Option<(String, Game)>,
    ab_summary: Option<String>,
    /// A finished test's tweak may still be on (its revert failed).
    revert_owed: bool,
    /// Tweak ids the agent reports as applied now.
    active_ids: Vec<String>,
}

impl Default for TweaksVm {
    fn default() -> Self {
        TweaksVm::new()
    }
}

impl TweaksVm {
    /// The catalogue for this PC (the adapter-dependent tweaks appear once
    /// [`TweaksVm::set_nic_name`] is called).
    pub fn new() -> TweaksVm {
        let mut vm = TweaksVm::with_entries(catalogue::entries());
        vm.from_catalogue = true;
        vm
    }

    /// A fixed list of tweaks (tests).
    pub fn with_entries(entries: Vec<Entry>) -> TweaksVm {
        let mut vm = TweaksVm {
            from_catalogue: false,
            nic: None,
            adapter_guid: None,
            active_scheme: None,
            entries,
            rows: Vec::new(),
            profiles: [Profile::new(Game::Fortnite), Profile::new(Game::Valorant)],
            saved: [Profile::new(Game::Fortnite), Profile::new(Game::Valorant)],
            verdicts: HashMap::new(),
            overrides: HashMap::new(),
            armed: None,
            game_active: None,
            online: true,
            load: LoadState::Loading,
            verdict_error: None,
            message: None,
            ab: AbState::Idle,
            ab_current: None,
            ab_summary: None,
            revert_owed: false,
            active_ids: Vec::new(),
        };
        vm.rebuild();
        vm
    }

    // ------------------------------------------------ inputs

    /// The network adapter's description (from the hardware report). The NIC
    /// tweaks are offered only for a Realtek adapter.
    pub fn set_nic_name(&mut self, nic: Option<&str>) {
        let nic = nic.map(String::from);
        if nic == self.nic {
            return;
        }
        self.nic = nic;
        self.rebuild_catalogue();
    }

    /// The active network adapter's GUID and the active power scheme, from
    /// the agent's status. The TCP and power-plan tweaks are offered only
    /// once the agent has told us both.
    pub fn set_machine(&mut self, adapter_guid: Option<&str>, active_scheme: Option<&str>) {
        let (a, s) = (
            adapter_guid.map(String::from),
            active_scheme.map(String::from),
        );
        if a == self.adapter_guid && s == self.active_scheme {
            return;
        }
        self.adapter_guid = a;
        self.active_scheme = s;
        self.rebuild_catalogue();
    }

    fn rebuild_catalogue(&mut self) {
        if self.from_catalogue {
            let ctx = CatalogueContext {
                nic_name: self.nic.as_deref(),
                portable: false,
                adapter_guid: self.adapter_guid.as_deref(),
                active_scheme: self.active_scheme.as_deref(),
            };
            self.entries = catalogue::entries_for(&ctx);
            self.rebuild();
        }
    }

    /// Replace the verdicts (after reading `verdicts.json`). An unlock only
    /// survives while the same verdict still blocks the switch.
    pub fn set_verdicts(&mut self, verdicts: VerdictMap) {
        self.verdicts = verdicts;
        let current = &self.verdicts;
        self.overrides.retain(|k, v| current.get(k) == Some(v));
        self.rebuild();
    }

    pub fn set_profiles(&mut self, profiles: Vec<Profile>) {
        for game in GAMES {
            let p = profiles
                .iter()
                .find(|p| p.game == game)
                .cloned()
                .unwrap_or_else(|| Profile::new(game));
            self.profiles[game_index(game)] = p.clone();
            self.saved[game_index(game)] = p;
        }
        self.rebuild();
    }

    pub fn set_game_active(&mut self, game: Option<Game>) {
        if self.game_active != game {
            self.game_active = game;
            self.rebuild();
        }
    }

    /// The tweak ids the agent reports as applied now.
    pub fn set_active_tweaks(&mut self, ids: &[String]) {
        if self.active_ids != ids {
            self.active_ids = ids.to_vec();
            self.rebuild();
        }
    }

    pub fn set_agent_online(&mut self, online: bool) {
        if self.online != online {
            self.online = online;
            self.rebuild();
        }
    }

    pub fn offline_note(&self) -> Option<&'static str> {
        (!self.online).then_some(OFFLINE_NOTE)
    }

    pub fn set_verdict_error(&mut self, why: Option<&str>) {
        self.verdict_error = why.map(clean_message);
    }

    pub fn verdict_note(&self) -> Option<&str> {
        self.verdict_error.as_deref()
    }

    pub fn load_state(&self) -> &LoadState {
        &self.load
    }

    pub fn finish_load(&mut self) {
        self.load = LoadState::Ready;
    }

    pub fn fail_load(&mut self, why: &str) {
        self.load = LoadState::Failed(clean_message(why));
    }

    // ------------------------------------------------ outputs

    pub fn rows(&self) -> &[TweakRow] {
        &self.rows
    }

    pub fn row(&self, id: &str) -> Option<&TweakRow> {
        self.rows.iter().find(|r| r.id == id)
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn empty_note(&self) -> &'static str {
        "No tweaks apply to this PC."
    }

    pub fn message(&self) -> Option<&Message> {
        self.message.as_ref()
    }

    pub fn profile(&self, game: Game) -> &Profile {
        &self.profiles[game_index(game)]
    }

    fn verdict_of(&self, id: &str, game: Game) -> Option<Verdict> {
        self.verdicts.get(&(id.to_string(), game)).copied()
    }

    fn override_armed(&self, id: &str, game: Game) -> bool {
        self.overrides.contains_key(&(id.to_string(), game))
    }

    fn rebuild(&mut self) {
        let rows: Vec<TweakRow> = self.entries.iter().map(|e| self.build_row(e)).collect();
        self.rows = rows;
    }

    fn build_row(&self, e: &Entry) -> TweakRow {
        let s = &e.spec;
        let standing_net = is_standing_network(s);
        let folklore = s.evidence == Evidence::Folklore;
        let (risk_label, risk_tip) = risk_texts(s.risk);
        let (evidence_label, evidence_tip) = evidence_texts(s.evidence);
        let cells = GAMES
            .iter()
            .map(|&game| {
                let verdict = self.verdict_of(s.id, game);
                let on = !standing_net && self.profiles[game_index(game)].tweak_ids.iter().any(|t| t == s.id);
                let blocked = verdict.is_some_and(blocks_toggle) && !self.override_armed(s.id, game);
                let blocked_reason = blocked.then(|| match verdict {
                    Some(Verdict::Worse) => format!(
                        "Measured worse in {} on this PC. Use Override only if you mean to switch it on anyway.",
                        game_name(game)
                    ),
                    _ => format!(
                        "Measured with no effect in {} on this PC. Use Override only if you mean to switch it on anyway.",
                        game_name(game)
                    ),
                });
                GameCell {
                    game,
                    verdict: verdict.map_or(VerdictLabel::NotTested, VerdictLabel::from_verdict),
                    has_toggle: !standing_net,
                    on,
                    active: on && self.active_ids.iter().any(|a| a == s.id),
                    default_on: !standing_net
                        && !folklore
                        && s.risk != Risk::SecurityTradeoff
                        && verdict == Some(Verdict::Better),
                    // An already-on switch can always be turned off.
                    toggle_enabled: !standing_net && self.online && (on || !blocked),
                    blocked_reason,
                    override_armed: self.override_armed(s.id, game),
                    needs_confirm: s.risk == Risk::SecurityTradeoff && !on,
                    confirm_armed: self
                        .armed
                        .as_ref()
                        .filter(|(i, g, _)| i == s.id && *g == game)
                        .map(|(_, _, a)| *a),
                }
            })
            .collect();
        let manual = standing_net.then(|| {
            let (enabled, reason) = if !self.online {
                (false, Some("The agent is not running.".to_string()))
            } else if self.game_active.is_some() {
                (
                    false,
                    Some("A game is running: wait until it has closed.".to_string()),
                )
            } else {
                (true, None)
            };
            ManualControl {
                label: MANUAL_LABEL.to_string(),
                tip: MANUAL_TIP.to_string(),
                enabled,
                disabled_reason: reason,
            }
        });
        TweakRow {
            id: s.id.to_string(),
            title: s.title.to_string(),
            description: e.description.to_string(),
            risk: s.risk,
            risk_label: risk_label.to_string(),
            risk_tip: risk_tip.to_string(),
            evidence: s.evidence,
            evidence_label: evidence_label.to_string(),
            evidence_tip: evidence_tip.map(String::from),
            folklore,
            cadence: s.cadence,
            cadence_label: match s.cadence {
                Cadence::PerSession => "Each game session".to_string(),
                Cadence::Standing => "Standing (stays on)".to_string(),
            },
            needs_reboot: s.needs_reboot,
            conflicts: e
                .conflicts_with
                .iter()
                .filter_map(|id| self.entries.iter().find(|o| o.spec.id == *id))
                .map(|o| o.spec.title.to_string())
                .collect(),
            cells,
            manual,
            can_test: !standing_net,
        }
    }

    /// The game's profile with the tweak list reset to the defaults: tweaks
    /// with a stored `Kept` verdict, except Folklore, security trade-offs and
    /// standing network tweaks. Every other profile field is kept.
    pub fn default_profile(&self, game: Game) -> Profile {
        let mut p = self.profiles[game_index(game)].clone();
        p.tweak_ids = self.default_ids(game).0;
        p
    }

    /// The default tweak ids, and the pairs left out because they conflict.
    /// When two conflicting tweaks both measured better there is no
    /// magnitude to rank them by here, so NEITHER is switched on: the user
    /// picks one.
    fn default_ids(&self, game: Game) -> (Vec<String>, Vec<(String, String)>) {
        let wanted: Vec<&TweakRow> = self
            .rows
            .iter()
            .filter(|r| r.cell(game).default_on)
            .collect();
        let mut dropped = Vec::new();
        let mut ids = Vec::new();
        for r in &wanted {
            let clash = wanted.iter().find(|o| self.conflicting(&r.id, &o.id));
            match clash {
                None => ids.push(r.id.clone()),
                Some(o) if r.id < o.id => dropped.push((r.title.clone(), o.title.clone())),
                Some(_) => {}
            }
        }
        (ids, dropped)
    }

    // ------------------------------------------------ interactions

    fn say(&mut self, text: impl Into<String>, is_error: bool) {
        self.message = Some(Message {
            text: text.into(),
            is_error,
        });
    }

    /// Apply one interaction and return the requests it makes.
    pub fn requests_for(&mut self, interaction: Interaction) -> Vec<Request> {
        self.message = None;
        // A confirm only lives until the next thing the user does.
        if !matches!(
            interaction,
            Interaction::Toggle { .. } | Interaction::Confirm { .. }
        ) && self.armed.take().is_some()
        {
            self.rebuild();
        }
        match interaction {
            Interaction::Toggle { tweak_id, game, on } => self.toggle(&tweak_id, game, on),
            Interaction::Confirm {
                tweak_id,
                game,
                action,
            } => {
                self.arm_confirm(&tweak_id, game, action);
                Vec::new()
            }
            Interaction::OverrideBlocked { tweak_id, game } => {
                if let Some(v) = self.verdict_of(&tweak_id, game) {
                    if blocks_toggle(v) {
                        self.overrides.insert((tweak_id, game), v);
                        self.rebuild();
                    }
                }
                Vec::new()
            }
            Interaction::ResetToDefaults { game } => {
                if !self.online {
                    self.say(OFFLINE_NOTE, true);
                    return Vec::new();
                }
                let (ids, dropped) = self.default_ids(game);
                for (a, b) in &dropped {
                    self.say(
                        format!("{a} and {b} cannot be on together and both measured better, so neither was switched on: pick one yourself."),
                        false,
                    );
                }
                let mut p = self.profiles[game_index(game)].clone();
                p.tweak_ids = ids;
                if p == self.profiles[game_index(game)] {
                    return Vec::new();
                }
                self.send_profile(p)
            }
            Interaction::ApplyNow { game } => {
                if !self.online {
                    self.say(OFFLINE_NOTE, true);
                    return Vec::new();
                }
                self.say(format!("Applying the {} tweaks...", game_name(game)), false);
                vec![Request::ApplyProfileNow { game }]
            }
            Interaction::ApplyManual { tweak_id } => {
                let Some(row) = self.row(&tweak_id) else {
                    return Vec::new();
                };
                match &row.manual {
                    Some(m) if !m.enabled => {
                        let why = m.disabled_reason.clone().unwrap_or_default();
                        self.say(why, true);
                        Vec::new()
                    }
                    Some(_) => {
                        self.say(MANUAL_WORKING, false);
                        vec![Request::ApplyStandingTweak { tweak_id }]
                    }
                    None => Vec::new(),
                }
            }
        }
    }

    /// True if `a` and `b` must not be on together: declared by either entry
    /// or by the catalogue.
    fn conflicting(&self, a: &str, b: &str) -> bool {
        a != b
            && (self.entries.iter().any(|e| {
                (e.spec.id == a && e.conflicts_with.contains(&b))
                    || (e.spec.id == b && e.conflicts_with.contains(&a))
            }) || catalogue::conflicts(a, b))
    }

    /// The title of a tweak that is ON in `game`'s profile and conflicts with `id`.
    fn conflicting_on(&self, id: &str, game: Game) -> Option<String> {
        let current = &self.profiles[game_index(game)].tweak_ids;
        current.iter().find(|t| self.conflicting(id, t)).map(|t| {
            self.entries
                .iter()
                .find(|e| e.spec.id == t.as_str())
                .map_or_else(|| t.clone(), |e| e.spec.title.to_string())
        })
    }

    /// Give a confirm for a security trade-off. One slot: a new confirm
    /// replaces the old one. Tweaks that need no confirm arm nothing.
    pub fn arm_confirm(&mut self, id: &str, game: Game, action: ConfirmAction) {
        let needs = self
            .row(id)
            .is_some_and(|r| r.risk == Risk::SecurityTradeoff && r.manual.is_none());
        self.armed = needs.then(|| (id.to_string(), game, action));
        self.rebuild();
    }

    /// Use up the confirm if it is exactly this one.
    fn take_confirm(&mut self, id: &str, game: Game, action: ConfirmAction) -> bool {
        let hit = self
            .armed
            .as_ref()
            .is_some_and(|(i, g, a)| i == id && *g == game && *a == action);
        if hit {
            self.armed = None;
            self.rebuild();
        }
        hit
    }

    fn toggle(&mut self, id: &str, game: Game, on: bool) -> Vec<Request> {
        if !self.online {
            self.say(OFFLINE_NOTE, true);
            return Vec::new();
        }
        let Some(row) = self.row(id) else {
            return Vec::new();
        };
        if row.manual.is_some() {
            self.say(
                "This setting is never part of a game profile: apply it manually when no game is running.",
                true,
            );
            return Vec::new();
        }
        let title = row.title.clone();
        let cell = row.cell(game).clone();
        let risk = row.risk;
        if cell.on == on {
            return Vec::new();
        }
        if on {
            if !cell.toggle_enabled {
                let why = cell.blocked_reason.unwrap_or_default();
                self.say(why, true);
                return Vec::new();
            }
            if let Some(other) = self.conflicting_on(id, game) {
                let msg =
                    format!("{title} cannot be on together with {other}: turn that one off first.");
                self.say(msg, true);
                return Vec::new();
            }
            if risk == Risk::SecurityTradeoff && !self.take_confirm(id, game, ConfirmAction::Enable)
            {
                self.say(
                    format!("{title} trades security for speed. Confirm to switch it on."),
                    true,
                );
                return Vec::new();
            }
        }
        let mut p = self.profiles[game_index(game)].clone();
        p.tweak_ids.retain(|t| t != id);
        if on {
            p.tweak_ids.push(id.to_string());
        }
        self.send_profile(p)
    }

    fn send_profile(&mut self, p: Profile) -> Vec<Request> {
        let request = Request::SetProfile(p.clone());
        if let Err(e) = request.validate() {
            self.say(format!("The profile was not sent: {e}"), true);
            return Vec::new();
        }
        self.profiles[game_index(p.game)] = p.clone();
        self.rebuild();
        vec![request]
    }

    /// Take the agent's answer to a profile save. Other replies are ignored.
    pub fn apply_reply(&mut self, reply: &Reply) {
        if let Request::ApplyStandingTweak { tweak_id }
        | Request::RevertStandingTweak { tweak_id } = &reply.request
        {
            self.standing_reply(tweak_id, reply);
            return;
        }
        if let Request::ApplyProfileNow { game } = &reply.request {
            self.standing_reply(game.id(), reply);
            return;
        }
        let Request::SetProfile(sent) = &reply.request else {
            return;
        };
        let game = sent.game;
        if matches!(game, Game::Custom(_)) {
            // This page lists the two built-in games only.
            return;
        }
        let failure = match &reply.result {
            Ok(Response::Ok) => None,
            Ok(Response::Error(m)) => Some(format!(
                "The agent refused the change: {}",
                clean_message(m)
            )),
            Ok(_) => Some("The agent sent a reply this window could not use.".to_string()),
            Err(e) => Some(error_text(e)),
        };
        match failure {
            None => {
                self.saved[game_index(game)] = sent.clone();
                self.say(format!("Saved the {} profile.", game_name(game)), false);
            }
            Some(text) => {
                self.profiles[game_index(game)] = self.saved[game_index(game)].clone();
                self.say(text, true);
                self.rebuild();
            }
        }
    }

    /// The agent's answer to "Apply manually": its own sentence (it says when
    /// a restart is required), or the refusal.
    fn standing_reply(&mut self, tweak_id: &str, reply: &Reply) {
        match &reply.result {
            Ok(Response::Ok) => self.say(format!("Done: {tweak_id}."), false),
            Ok(Response::Json(v)) => {
                let text = v
                    .get("message")
                    .and_then(|m| m.as_str())
                    .map_or_else(|| format!("Done: {tweak_id}."), clean_message);
                self.say(text, false);
            }
            Ok(Response::Error(m)) => {
                self.say(format!("The agent refused: {}", clean_message(m)), true)
            }
            Ok(_) => self.say("The agent sent a reply this window could not use.", true),
            Err(e) => self.say(error_text(e), true),
        }
    }

    // ------------------------------------------------ A/B test

    pub fn ab_state(&self) -> &AbState {
        &self.ab
    }

    /// The page tells the view model whether the last test's tweak may still
    /// be switched on; while it may, no new test starts.
    pub fn set_revert_owed(&mut self, owed: bool) {
        self.revert_owed = owed;
    }

    pub fn ab_running(&self) -> bool {
        matches!(
            self.ab,
            AbState::Starting
                | AbState::CapturingA { .. }
                | AbState::ApplyingB
                | AbState::CapturingB { .. }
                | AbState::RevertingB
                | AbState::Comparing
                | AbState::Cancelling
        )
    }

    pub fn ab_summary(&self) -> Option<&str> {
        self.ab_summary.as_deref()
    }

    /// The tweak and game of the running (or just finished) test.
    pub fn ab_subject(&self) -> Option<&(String, Game)> {
        self.ab_current.as_ref()
    }

    /// Begin a test. `Ok(job)` means the caller must start the worker; the
    /// state is `Starting` until its first event. A refusal is returned and
    /// also shown as the page message. Rules: the agent is online, no test is
    /// running, the tweak can be tested, that game is running, the tweak is
    /// OFF in that game's profile (the baseline must be measured without it),
    /// no conflicting tweak is on, and a security trade-off has its
    /// [`ConfirmAction::Test`] confirm.
    pub fn start_test(&mut self, tweak_id: &str, game: Game) -> Result<AbJob, String> {
        self.message = None;
        match self.check_start(tweak_id, game) {
            Ok(job) => Ok(job),
            Err(e) => {
                self.say(e.clone(), true);
                Err(e)
            }
        }
    }

    fn check_start(&mut self, tweak_id: &str, game: Game) -> Result<AbJob, String> {
        if self.ab_running() {
            return Err("A test is already running.".to_string());
        }
        if self.revert_owed {
            return Err(REVERT_OWED.to_string());
        }
        if !self.online {
            return Err(OFFLINE_NOTE.to_string());
        }
        let Some(row) = self.row(tweak_id) else {
            return Err("That tweak is not in this PC's list.".to_string());
        };
        let (row_title, risk) = (row.title.clone(), row.risk);
        if !row.can_test {
            return Err(
                "Network adapter settings cannot be tested from here: they drop the link for a few seconds."
                    .to_string(),
            );
        }
        if self.game_active != Some(game) {
            return Err(format!(
                "Start the game first: open {} and load into the scene you want to measure, then run the test.",
                game_name(game)
            ));
        }
        let title = row_title.clone();
        if self.profiles[game_index(game)]
            .tweak_ids
            .iter()
            .any(|t| t == tweak_id)
        {
            return Err(format!(
                "{title} is switched on in the {} profile. Switch it off first: the baseline has to be measured without it.",
                game_name(game)
            ));
        }
        if let Some(other) = self.conflicting_on(tweak_id, game) {
            return Err(format!(
                "{title} cannot be tested while {other} is on in the {} profile: they cannot be on together. Switch {other} off first.",
                game_name(game)
            ));
        }
        if risk == Risk::SecurityTradeoff && !self.take_confirm(tweak_id, game, ConfirmAction::Test)
        {
            return Err(format!(
                "{title} trades security for speed. Confirm to test it: it is switched on for a few minutes."
            ));
        }
        self.ab = AbState::Starting;
        self.ab_current = Some((tweak_id.to_string(), game));
        self.ab_summary = None;
        Ok(AbJob::new(tweak_id, game))
    }

    /// Ask a running test to stop. False when none is running (or it is
    /// already stopping).
    pub fn request_cancel(&mut self) -> bool {
        if self.ab_running() && self.ab != AbState::Cancelling {
            self.ab = AbState::Cancelling;
            true
        } else {
            false
        }
    }

    pub fn apply_event(&mut self, event: AbEvent) {
        match event {
            AbEvent::Phase(p) => {
                if !self.ab_running() || self.ab == AbState::Cancelling {
                    return;
                }
                self.ab = match p {
                    AbPhase::CapturingA { done, total } => AbState::CapturingA { done, total },
                    AbPhase::ApplyingB => AbState::ApplyingB,
                    AbPhase::CapturingB { done, total } => AbState::CapturingB { done, total },
                    AbPhase::RevertingB => AbState::RevertingB,
                    AbPhase::Comparing => AbState::Comparing,
                };
            }
            AbEvent::Finished(result) => {
                let subject = self.ab_current.clone();
                match result {
                    AbResult::Done {
                        verdict,
                        baseline_low1,
                        candidate_low1,
                    } => {
                        self.ab = AbState::Done(verdict);
                        let change = if baseline_low1 > 0.0 {
                            format!(" ({:+.1}%)", (candidate_low1 / baseline_low1 - 1.0) * 100.0)
                        } else {
                            String::new()
                        };
                        self.ab_summary = Some(format!(
                            "{}. 1% low went from {baseline_low1:.1} to {candidate_low1:.1} fps{change}.",
                            VerdictLabel::from_verdict(verdict).text(),
                        ));
                        if let Some((id, game)) = subject {
                            self.overrides.remove(&(id.clone(), game));
                            self.verdicts.insert((id, game), verdict);
                        }
                    }
                    AbResult::Failed(m) => self.ab = AbState::Failed(m),
                    AbResult::Cancelled => self.ab = AbState::Cancelled,
                }
                self.rebuild();
            }
        }
    }

    /// One line for the test's progress.
    pub fn ab_line(&self) -> Option<String> {
        let what = self
            .ab_current
            .as_ref()
            .map(|(id, g)| {
                let title = self.row(id).map_or(id.as_str(), |r| r.title.as_str());
                format!("{title} in {}", game_name(*g))
            })
            .unwrap_or_default();
        Some(match &self.ab {
            AbState::Idle => return None,
            AbState::Starting => format!("Testing {what}: starting..."),
            AbState::CapturingA { done, total } => format!(
                "Testing {what}: measuring without the tweak (run {} of {total}, the first is a warm-up)...",
                done + 1
            ),
            AbState::ApplyingB => format!("Testing {what}: switching the tweak on..."),
            AbState::CapturingB { done, total } => format!(
                "Testing {what}: measuring with the tweak (run {} of {total}, the first is a warm-up)...",
                done + 1
            ),
            AbState::RevertingB => format!("Testing {what}: switching the tweak back off..."),
            AbState::Comparing => format!("Testing {what}: comparing..."),
            AbState::Done(_) => self.ab_summary.clone().unwrap_or_else(|| "Done.".to_string()),
            AbState::Failed(m) => format!("The test failed: {m}"),
            AbState::Cancelling => format!(
                "Testing {what}: stopping after the current run, then switching the tweak back off..."
            ),
            AbState::Cancelled => "The test was cancelled and the tweak is off again.".to_string(),
        })
    }
}

// ------------------------------------------------------------ loading

/// What the first-draw loader reads.
pub struct TweaksLoad {
    pub profiles: Vec<Profile>,
    pub verdicts: VerdictMap,
    /// Set when `verdicts.json` exists but cannot be read.
    pub verdict_error: Option<String>,
}

/// The saved profiles, read from the folder the agent writes them to
/// (`<app_dir>\profiles`). A game without a file is left out.
pub fn load_profiles(app_dir: &std::path::Path) -> Result<Vec<Profile>, String> {
    let dir = p0und_core::session::profiles_dir(app_dir);
    let mut profiles = Vec::new();
    for game in GAMES {
        match Profile::load(&dir, game) {
            Ok(Some(p)) => profiles.push(p),
            Ok(None) => {}
            Err(e) => return Err(format!("cannot read the {} profile: {e}", game.id())),
        }
    }
    Ok(profiles)
}

fn real_load() -> Result<TweaksLoad, String> {
    let app = p0und_win::paths::app_data_dir().map_err(|e| format!("no settings folder: {e}"))?;
    let local = p0und_win::paths::local_data_dir().map_err(|e| format!("no data folder: {e}"))?;
    let profiles = load_profiles(&app)?;
    let store = VerdictStore::open(&local.join("results"));
    Ok(TweaksLoad {
        profiles,
        verdicts: verdicts_from_store(&store),
        verdict_error: store.load_error().map(String::from),
    })
}

fn spawn_load(
    load: impl FnOnce() -> Result<TweaksLoad, String> + Send + 'static,
    wake: impl FnOnce() + Send + 'static,
) -> Receiver<Result<TweaksLoad, String>> {
    let (tx, rx) = mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("p0und-ui-tweaks-load".to_string())
        .spawn({
            let tx = tx.clone();
            move || {
                let _ = tx.send(load());
                wake();
            }
        });
    if let Err(e) = spawned {
        let _ = tx.send(Err(format!("cannot start the loader thread: {e}")));
    }
    rx
}

// ------------------------------------------------------------ page

const ERROR_COLOR: Color32 = Color32::from_rgb(240, 120, 110);
const OK_COLOR: Color32 = Color32::from_rgb(120, 200, 130);
const WARN_COLOR: Color32 = Color32::from_rgb(235, 190, 90);
const INFO_COLOR: Color32 = Color32::from_rgb(160, 170, 185);

/// Finds the frame source and the results folder for a test; fails with the
/// text to show (PresentMon not installed).
pub type SourceFactory =
    Arc<dyn Fn() -> Result<(Arc<dyn FrameSource>, PathBuf), String> + Send + Sync>;

fn presentmon_factory() -> SourceFactory {
    Arc::new(|| {
        let s = PresentMonSource::locate()?;
        let dir = s.results_dir().to_path_buf();
        let source: Arc<dyn FrameSource> = Arc::new(s);
        Ok((source, dir))
    })
}

pub struct TweaksPage {
    pub vm: TweaksVm,
    started: bool,
    rx: Option<Receiver<Result<TweaksLoad, String>>>,
    ab: Option<AbHandle>,
    /// A pending "Confirm" for a security trade-off switch or test.
    confirming: Option<(String, Game, ConfirmAction)>,
    api: Arc<dyn AgentApi>,
    source: SourceFactory,
    retry: RetryPolicy,
}

impl Default for TweaksPage {
    fn default() -> Self {
        TweaksPage::with_api(Arc::new(PipeApi::for_current_user()))
    }
}

impl TweaksPage {
    /// With the agent connection the A/B worker uses.
    pub fn with_api(api: Arc<dyn AgentApi>) -> TweaksPage {
        TweaksPage::with_parts(api, presentmon_factory(), RetryPolicy::default())
    }

    /// With everything the A/B worker uses given (tests give fakes).
    pub fn with_parts(
        api: Arc<dyn AgentApi>,
        source: SourceFactory,
        retry: RetryPolicy,
    ) -> TweaksPage {
        TweaksPage {
            vm: TweaksVm::new(),
            started: false,
            rx: None,
            ab: None,
            confirming: None,
            api,
            source,
            retry,
        }
    }

    fn poll_load(&mut self) {
        let Some(rx) = &self.rx else { return };
        match rx.try_recv() {
            Ok(Ok(load)) => {
                self.vm.set_profiles(load.profiles);
                self.vm.set_verdicts(load.verdicts);
                self.vm.set_verdict_error(load.verdict_error.as_deref());
                self.vm.finish_load();
                self.rx = None;
            }
            Ok(Err(e)) => {
                self.vm.fail_load(&e);
                self.rx = None;
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => {
                self.vm.fail_load("the loader stopped early");
                self.rx = None;
            }
        }
    }

    /// Read the worker's events. The handle is kept after the test ends for
    /// as long as a revert is owed, so closing the window can try it again.
    pub fn poll_test(&mut self) {
        if let Some(handle) = &self.ab {
            while let Some(e) = handle.try_recv() {
                self.vm.apply_event(e);
            }
        }
        if !self.vm.ab_running() && !self.revert_pending() {
            self.ab = None;
        }
        self.vm
            .set_revert_owed(!self.vm.ab_running() && self.revert_pending());
    }

    /// Show the red "the tweak may still be on" text: a revert is owed and no
    /// test is running normally. Never waits for the agent.
    pub fn revert_warning_visible(&self) -> bool {
        self.revert_pending() && !self.vm.ab_running()
    }

    /// A test ended but its tweak may still be on (the revert failed).
    pub fn revert_pending(&self) -> bool {
        self.ab.as_ref().is_some_and(AbHandle::revert_owed)
    }

    /// Start an A/B test if the view model allows it (the reason it does not
    /// is its message). `wake` runs on the worker thread after each event.
    pub fn begin_test(&mut self, wake: impl Fn() + Send + Sync + 'static, id: &str, game: Game) {
        // A finished test whose tweak may still be on keeps its handle. Try to
        // switch it off first; if that still fails, refuse (the view model
        // shows why) and never replace the handle.
        if !self.vm.ab_running() && self.revert_pending() {
            if let Some(handle) = &self.ab {
                let _ = handle.shutdown();
            }
            self.poll_test();
        }
        self.vm
            .set_revert_owed(!self.vm.ab_running() && self.revert_pending());
        let job = match self.vm.start_test(id, game) {
            Ok(j) => j,
            Err(_) => return,
        };
        let (source, results_dir) = match (self.source)() {
            Ok(s) => s,
            Err(e) => {
                self.vm
                    .apply_event(AbEvent::Finished(AbResult::Failed(clean_message(&e))));
                return;
            }
        };
        self.ab = Some(spawn_job(
            job,
            Arc::clone(&self.api),
            source,
            results_dir,
            self.retry,
            wake,
        ));
    }
}

impl PageView for TweaksPage {
    fn on_shared(&mut self, shared: &Shared) {
        let offline = matches!(shared.error, Some(ClientError::AgentOffline));
        self.vm.set_agent_online(!offline);
        self.vm
            .set_game_active(shared.status.as_ref().and_then(|s| s.active_game));
        if let HwState::Ready(hw) = &shared.hw {
            let nic = hw.nic.trim();
            self.vm.set_nic_name((!nic.is_empty()).then_some(nic));
        }
        if let Some(st) = &shared.status {
            self.vm.set_active_tweaks(&st.active_tweaks);
            self.vm
                .set_machine(st.adapter_guid.as_deref(), st.active_scheme.as_deref());
        }
    }

    fn on_reply(&mut self, reply: &Reply, _out: &mut Outbox) {
        self.vm.apply_reply(reply);
    }

    fn on_close(&mut self) {
        if let Some(handle) = &self.ab {
            // The worker cannot be interrupted mid-capture and the process is
            // about to exit, so undo the tweak here.
            let _ = handle.shutdown();
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, out: &mut Outbox) {
        if !self.started {
            self.started = true;
            let ctx = ui.ctx().clone();
            self.rx = Some(spawn_load(real_load, move || ctx.request_repaint()));
        }
        self.poll_load();
        self.poll_test();

        ui.heading("Tweaks");
        ui.add_space(4.0);
        ui.label(
            "Every tweak is off until you switch it on for a game, and only a tweak that measured better on this PC is suggested by default.",
        );
        ui.add_space(6.0);
        if let Some(note) = self.vm.offline_note() {
            ui.colored_label(ERROR_COLOR, note);
        }
        match self.vm.load_state().clone() {
            LoadState::Loading => {
                ui.label("Reading profiles and test results...");
            }
            LoadState::Failed(why) => {
                ui.colored_label(
                    ERROR_COLOR,
                    format!("Could not read saved profiles ({why}). Switches may not show what is saved."),
                );
            }
            LoadState::Ready => {}
        }
        if let Some(note) = self.vm.verdict_note() {
            ui.colored_label(
                WARN_COLOR,
                format!(
                    "Test results could not be read ({note}). Every tweak shows as not tested."
                ),
            );
        }
        if let Some(m) = self.vm.message() {
            ui.colored_label(if m.is_error { ERROR_COLOR } else { OK_COLOR }, &m.text);
        }
        self.draw_test_status(ui);
        ui.add_space(6.0);
        if self.vm.is_empty() {
            ui.label(self.vm.empty_note());
            return;
        }
        self.draw_table(ui, out);
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            for game in GAMES {
                if ui
                    .button(format!("Apply {} tweaks now", game_name(game)))
                    .on_hover_text("Applies this game's switched-on tweaks now instead of waiting for the game to start. They switch off again when the game closes, on Revert all, or when the agent restarts. A green dot beside a switch means it is applied.")
                    .clicked()
                {
                    out.extend(self.vm.requests_for(Interaction::ApplyNow { game }));
                }
            }
        });
        ui.horizontal(|ui| {
            for game in GAMES {
                if ui
                    .button(format!("Reset {} to defaults", game_name(game)))
                    .on_hover_text("Switch on only the tweaks that measured better on this PC.")
                    .clicked()
                {
                    out.extend(self.vm.requests_for(Interaction::ResetToDefaults { game }));
                }
            }
        });
    }
}

impl TweaksPage {
    fn draw_test_status(&mut self, ui: &mut egui::Ui) {
        let Some(line) = self.vm.ab_line() else {
            return;
        };
        let running = self.vm.ab_running();
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.set_width(ui.available_width());
            let colour = match self.vm.ab_state() {
                AbState::Failed(_) => ERROR_COLOR,
                AbState::Done(_) => OK_COLOR,
                _ => INFO_COLOR,
            };
            ui.colored_label(colour, line);
            if self.revert_warning_visible() {
                ui.colored_label(
                    ERROR_COLOR,
                    "The tweak may still be switched on. Closing this window tries to switch it off again; if that fails, run `p0und revert --all` in a terminal.",
                );
            }
            if running {
                ui.label("Stay in the same scene until it finishes. Closing this window switches the tweak off first.");
                if self.vm.ab_state() != &AbState::Cancelling && ui.button("Cancel test").clicked()
                {
                    self.vm.request_cancel();
                    if let Some(h) = &self.ab {
                        h.cancel();
                    }
                }
            }
        });
    }

    fn draw_table(&mut self, ui: &mut egui::Ui, out: &mut Outbox) {
        let ctx = ui.ctx().clone();
        let rows = self.vm.rows().to_vec();
        let busy = self.vm.ab_running();
        egui::Grid::new("tweaks_grid")
            .num_columns(6)
            .striped(true)
            .spacing([14.0, 8.0])
            .show(ui, |ui| {
                for h in ["Tweak", "Risk", "Evidence", "When", "Fortnite", "Valorant"] {
                    ui.label(RichText::new(h).strong());
                }
                ui.end_row();
                for row in &rows {
                    ui.vertical(|ui| {
                        ui.label(RichText::new(&row.title).strong())
                            .on_hover_text(&row.description);
                        ui.label(RichText::new(&row.description).small().color(INFO_COLOR));
                        if !row.conflicts.is_empty() {
                            ui.label(
                                RichText::new(format!(
                                    "Not together with: {}",
                                    row.conflicts.join(", ")
                                ))
                                .small()
                                .color(INFO_COLOR),
                            );
                        }
                        if row.needs_reboot {
                            ui.label(RichText::new("Needs a restart").small().color(INFO_COLOR));
                        }
                    });
                    let risk_colour = if row.risk == Risk::SecurityTradeoff {
                        WARN_COLOR
                    } else {
                        INFO_COLOR
                    };
                    ui.colored_label(risk_colour, &row.risk_label)
                        .on_hover_text(&row.risk_tip);
                    let ev = RichText::new(&row.evidence_label);
                    let label = if row.folklore {
                        ui.colored_label(WARN_COLOR, ev.italics())
                    } else {
                        ui.label(ev)
                    };
                    if let Some(tip) = &row.evidence_tip {
                        label.on_hover_text(tip);
                    }
                    ui.label(&row.cadence_label);
                    if let Some(m) = &row.manual {
                        ui.vertical(|ui| {
                            let b = ui
                                .add_enabled(m.enabled, egui::Button::new(&m.label))
                                .on_hover_text(&m.tip);
                            if b.clicked() {
                                out.extend(self.vm.requests_for(Interaction::ApplyManual {
                                    tweak_id: row.id.clone(),
                                }));
                            }
                            if let Some(why) = &m.disabled_reason {
                                ui.label(RichText::new(why).small().color(INFO_COLOR));
                            }
                        });
                        ui.label("");
                    } else {
                        for game in GAMES {
                            self.draw_cell(ui, &ctx, out, row, game, busy);
                        }
                    }
                    ui.end_row();
                }
            });
    }

    fn draw_cell(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        out: &mut Outbox,
        row: &TweakRow,
        game: Game,
        busy: bool,
    ) {
        let cell = row.cell(game).clone();
        ui.vertical(|ui| {
            let verdict_colour = match cell.verdict {
                VerdictLabel::Kept => OK_COLOR,
                VerdictLabel::Worse => ERROR_COLOR,
                VerdictLabel::NoEffect | VerdictLabel::Inconclusive => WARN_COLOR,
                VerdictLabel::NotTested => INFO_COLOR,
            };
            ui.colored_label(verdict_colour, cell.verdict.text())
                .on_hover_text(cell.verdict.tip());
            let mut on = cell.on;
            let (dot_colour, dot_tip) = if cell.active {
                (OK_COLOR, "Active: applied on this PC right now.")
            } else if cell.on {
                (WARN_COLOR, "Switched on in the profile but not applied yet: it applies when the game starts, or press Apply now.")
            } else {
                (INFO_COLOR, "Off.")
            };
            ui.colored_label(dot_colour, "●").on_hover_text(dot_tip);
            let r = ui.add_enabled(cell.toggle_enabled, egui::Checkbox::new(&mut on, "On"));
            if let Some(why) = &cell.blocked_reason {
                r.clone().on_disabled_hover_text(why);
                if ui
                    .small_button("Override...")
                    .on_hover_text(why)
                    .clicked()
                {
                    out.extend(self.vm.requests_for(Interaction::OverrideBlocked {
                        tweak_id: row.id.clone(),
                        game,
                    }));
                }
            }
            if r.changed() {
                if on && cell.needs_confirm {
                    self.confirming = Some((row.id.clone(), game, ConfirmAction::Enable));
                } else {
                    out.extend(self.vm.requests_for(Interaction::Toggle {
                        tweak_id: row.id.clone(),
                        game,
                        on,
                    }));
                }
            }
            let mine = self
                .confirming
                .as_ref()
                .filter(|(i, g, _)| *i == row.id && *g == game)
                .map(|(_, _, a)| *a);
            if let Some(action) = mine {
                ui.colored_label(
                    WARN_COLOR,
                    match action {
                        ConfirmAction::Enable => "This trades security for speed. Switch it on anyway?",
                        ConfirmAction::Test => "This trades security for speed while the test runs. Test it anyway?",
                    },
                );
                ui.horizontal(|ui| {
                    if ui.button("Confirm").clicked() {
                        self.confirming = None;
                        out.extend(self.vm.requests_for(Interaction::Confirm {
                            tweak_id: row.id.clone(),
                            game,
                            action,
                        }));
                        match action {
                            ConfirmAction::Enable => {
                                out.extend(self.vm.requests_for(Interaction::Toggle {
                                    tweak_id: row.id.clone(),
                                    game,
                                    on: true,
                                }));
                            }
                            ConfirmAction::Test => {
                                let ctx = ctx.clone();
                                self.begin_test(move || ctx.request_repaint(), &row.id, game);
                            }
                        }
                    }
                    if ui.button("Cancel").clicked() {
                        self.confirming = None;
                    }
                });
            }
            let test = ui.add_enabled(row.can_test && !busy, egui::Button::new("Test this tweak").small());
            let test = test.on_hover_text(
                "Measures the game without and then with this tweak (about 12 minutes), keeps or rejects it by the 1% low frame rate and always switches it back off. The game must be running.",
            );
            if test.clicked() {
                if row.risk == Risk::SecurityTradeoff {
                    self.confirming = Some((row.id.clone(), game, ConfirmAction::Test));
                } else {
                    let ctx = ctx.clone();
                    self.begin_test(move || ctx.request_repaint(), &row.id, game);
                }
            }
        });
    }
}

#[cfg(test)]
mod draw_tests {
    use super::*;
    use crate::pages::draw_headless;

    struct NoApi;

    impl AgentApi for NoApi {
        fn call(&self, _r: Request) -> Result<Response, ClientError> {
            Err(ClientError::AgentOffline)
        }
    }

    fn entry(id: &'static str, risk: Risk, evidence: Evidence, shell: bool) -> Entry {
        let key = if shell {
            StateKey::Shell { id: id.to_string() }
        } else {
            StateKey::Registry {
                hive: p0und_core::state::Hive::Hkcu,
                path: r"Software\p0und-test".to_string(),
                name: id.to_string(),
            }
        };
        Entry {
            spec: TweakSpec {
                id,
                title: id,
                risk,
                evidence,
                cadence: if shell {
                    Cadence::Standing
                } else {
                    Cadence::PerSession
                },
                sets: vec![(key, "1".to_string())],
                needs_reboot: false,
                source: "test",
                default_enabled: false,
                requires: vec![],
            },
            description: "A test tweak.",
            conflicts_with: &[],
        }
    }

    #[test]
    fn draws_in_every_state_without_panicking() {
        let mut page = TweaksPage::with_api(Arc::new(NoApi));
        page.started = true;
        page.vm = TweaksVm::with_entries(vec![]);
        draw_headless(&mut page); // loading, empty
        page.vm.finish_load();
        draw_headless(&mut page); // empty
        page.vm = TweaksVm::with_entries(vec![
            entry("plain", Risk::Low, Evidence::Plausible, false),
            entry("folk", Risk::Low, Evidence::Folklore, false),
            entry("sec", Risk::SecurityTradeoff, Evidence::Plausible, false),
            entry("nic", Risk::Low, Evidence::Folklore, true),
        ]);
        page.vm.finish_load();
        page.vm.set_verdicts(
            [
                (("plain".to_string(), Game::Fortnite), Verdict::Better),
                (("folk".to_string(), Game::Fortnite), Verdict::Worse),
                (("sec".to_string(), Game::Valorant), Verdict::Inconclusive),
            ]
            .into_iter()
            .collect(),
        );
        page.vm.set_verdict_error(Some("verdicts.json is damaged"));
        page.confirming = Some(("sec".to_string(), Game::Fortnite, ConfirmAction::Enable));
        draw_headless(&mut page);
        page.vm.set_game_active(Some(Game::Fortnite));
        let _ = page.vm.start_test("plain", Game::Fortnite);
        page.vm
            .apply_event(AbEvent::Phase(AbPhase::CapturingB { done: 1, total: 4 }));
        draw_headless(&mut page); // running test
        page.vm
            .apply_event(AbEvent::Finished(AbResult::Failed("boom".into())));
        draw_headless(&mut page);
    }
}
