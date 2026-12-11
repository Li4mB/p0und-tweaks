//! The brain between the screens and the background part of the app.
//!
//! The screens only draw models and report what was asked for. The
//! controller builds those models from what the agent reports and what is
//! saved, and turns each request from a screen into requests to the agent
//! (through the [`Outbox`]), a saved file, or a started game. It holds no
//! window code, so all of it is tested with a made-up agent.
//!
//! The big switch is kept here, not in the agent: [`crate::switchplan`]
//! compares what the switch wants with what the agent reports after every
//! status, and the controller sends whatever is still missing. That makes it
//! self-healing: a tweak that had to wait for a game to close, or an app
//! closed half-way through switching, is finished the next time a status
//! arrives.

use std::collections::BTreeSet;
use std::path::PathBuf;

use p0und_core::catalogue::{self, CatalogueContext, Entry};
use p0und_core::game::{Game, MAX_CUSTOM_GAMES};
use p0und_core::games::{check_name, check_path, CustomGame};
use p0und_core::hw::HardwareReport;
use p0und_core::ipc::{DevModeConfig, Request, Response, StatusInfo};
use p0und_core::session::Profile;
use p0und_core::stretch::{StretchChoice, StretchKind, PRESETS};
use p0und_core::switch::SwitchConfig;
use p0und_core::tweak::{Cadence, TweakSpec};

use crate::client::Reply;
use crate::pages::Outbox;
use crate::plain;
use crate::screens::add::{AddAction, AddModel};
use crate::screens::home::{GameTile, HomeAction, HomeModel, HomeNote, Power};
use crate::screens::more::{MoreAction, MoreModel};
use crate::screens::setup::{Colour, ScreenMode, SetupAction, SetupModel};
use crate::screens::tweaks::{TweakItem, TweaksAction, TweaksModel};
use crate::screens::Screen;
use crate::switchplan::{self, apply_key, apply_now_key, profile_key, revert_key, World, GAMES};

/// Where the switch and the games' profiles are kept.
pub trait Store {
    /// The saved switch; `None` if the app has never saved one on this PC.
    fn load_switch(&self) -> Option<SwitchConfig>;
    fn save_switch(&self, config: &SwitchConfig) -> Result<(), String>;
    /// The built-in games' profiles.
    fn load_profiles(&self) -> Vec<Profile>;
    /// One game's saved profile (used for the games that were added).
    fn load_profile(&self, _game: Game) -> Option<Profile> {
        None
    }
}

/// What starts things outside the app.
pub trait Launcher {
    /// The game can be started from this PC.
    fn can_start(&self, game: Game) -> bool;
    fn start(&self, game: Game) -> Result<(), String>;
    /// Start the background part of the app.
    fn start_helper(&self) -> Result<(), String>;
    /// The sizes (width, height) the main screen can switch to at its usual
    /// refresh rate; `None` when that cannot be told.
    fn stretch_sizes(&self) -> Option<Vec<(u32, u32)>>;
    /// Let the person pick a game's program in a file window. `None` when
    /// they close it without picking.
    fn pick_program(&self) -> Option<String> {
        None
    }
    /// The games that were added, so the ones among them can be started.
    fn use_games(&self, _games: &[CustomGame]) {}
}

/// The size a screen is stretched to when none has been chosen yet.
const DEFAULT_SIZE: &str = "1440x1080";

const STRETCH_FAILED: &str = "The screen could not be stretched. The game started normally.";
const START_FAILED: &str = "The game could not be started. Its shortcut was not found.";
const PROGRAM_GONE: &str = "The game could not be started. Its program has moved.";
const ALREADY_ADDED: &str = "That game was added already.";
const ADD_FAILED: &str = "That game could not be added. Try again.";
const REMOVE_FAILED: &str = "That game could not be removed. Try again.";
/// How the agent starts the answer to a request it would not take.
const REFUSAL_PREFIX: &str = "invalid request: ";
const HELPER_FAILED: &str = "It could not be started. Restarting the PC will start it.";
const SAVE_FAILED: &str = "That setting could not be saved.";
const UNDO_FAILED: &str = "Not everything could be undone. Try again after closing your game.";
const TURNED_OFF_OUTSIDE: &str = "Your tweaks were turned off from outside the app.";

/// Colour strength, as a percentage for the graphics card.
fn colour_percent(colour: Colour) -> u8 {
    match colour {
        Colour::Normal => 50,
        Colour::Vivid => 75,
        Colour::Max => 100,
    }
}

fn colour_of(percent: Option<u8>) -> Colour {
    match percent {
        Some(p) if p >= 90 => Colour::Max,
        Some(p) if p > 60 => Colour::Vivid,
        _ => Colour::Normal,
    }
}

/// `1440x1080` as shown: `1440 x 1080`.
fn size_label(preset_id: &str) -> String {
    preset_id.replace('x', " x ")
}

/// The agent's reason for a refusal, if it is one of the plain sentences
/// about what may be added (they hold no punctuation a log line would).
fn plain_reason(message: &str) -> Option<&str> {
    let text = message.strip_prefix(REFUSAL_PREFIX).unwrap_or(message);
    let plain = text.chars().count() <= 60 && !text.contains([':', '`', '(', ';']);
    plain.then_some(text)
}

/// Whether the background part is new enough to keep a list of added games
/// (the 0.x ones are not).
fn adds_games(agent_version: &str) -> bool {
    !agent_version.starts_with("0.")
}

/// The program's file name without `.exe`, in lower case: two paths with
/// the same one are the same game.
fn program_stem(path: &str) -> String {
    let file = path.rsplit(['\\', '/']).next().unwrap_or_default();
    let lower = file.trim().to_lowercase();
    lower.strip_suffix(".exe").unwrap_or(&lower).to_string()
}

/// Older choices that are not lines of their own any more, and the line
/// that is closest to each.
const OLD_CHOICES: [(&str, &str); 3] = [
    ("power_plan_current_ultimate", "full-power"),
    ("nvidia_profile_fortnite", "nvidia-speed"),
    ("nvidia_profile_valorant", "nvidia-speed"),
];

/// Tick every line of the table that stands for one of `ids` (or is the
/// closest line to one), keeping the table's order.
fn carry_over(keys: &mut Vec<String>, ids: &[String]) {
    let has = |id: &str| ids.iter().any(|x| x == id);
    let ticked: Vec<String> = plain::TWEAKS
        .iter()
        .filter(|line| {
            keys.iter().any(|k| k == line.key)
                || line.ids.iter().any(|id| has(id))
                || OLD_CHOICES
                    .iter()
                    .any(|(old, key)| *key == line.key && has(old))
        })
        .map(|line| line.key.to_string())
        .collect();
    *keys = ticked;
}

pub struct Controller {
    store: Box<dyn Store>,
    launcher: Box<dyn Launcher>,
    screen: Screen,
    /// The expert tools (the app's older pages) are showing.
    tools: bool,
    switch: SwitchConfig,
    profiles: Vec<Profile>,
    /// The agent's last report; `None` when it is not running.
    status: Option<StatusInfo>,
    /// A first answer (a report, or "not running") has arrived.
    answered: bool,
    /// Nothing has been saved yet: ticks are still being carried over from
    /// what an older version left applied.
    first_run: bool,
    hw: Option<HardwareReport>,
    /// The look at this PC's hardware has finished (with a report or
    /// without). Until then nothing is asked of the agent: half the facts
    /// would read as "this tweak does not fit" and undo it.
    hw_answered: bool,
    /// The catalogue as it applies to this PC.
    entries: Vec<Entry>,
    /// The games that can be started here.
    startable: Vec<Game>,
    /// The sizes the main screen offers; `None` when unknown.
    screen_sizes: Option<Vec<(u32, u32)>>,
    /// Requests the agent refused; counted on the home screen and not
    /// repeated until the person changes something.
    failed: BTreeSet<String>,
    /// Requests that need no repeating though nothing shows as applied (a
    /// setting that already had the wanted value, a game's tweaks applied
    /// once this session).
    settled: BTreeSet<String>,
    in_flight: BTreeSet<String>,
    /// Tweaks the switch wanted that the agent has shown as applied. If one
    /// of them stops being applied without the app asking, someone undid it
    /// from outside.
    confirmed: BTreeSet<String>,
    restart_needed: bool,
    notice: Option<String>,
    expert_open: bool,
    undo_armed: bool,
    /// A game waiting for its screen to be stretched before it is started.
    pending_play: Option<Game>,
    dev: Option<DevModeConfig>,
    dev_asked: bool,
    /// The games the person added, as the agent lists them.
    added: Vec<CustomGame>,
    /// What is on the "add a game" screen.
    add: AddModel,
    /// The name on that screen came from the picked file, not from typing.
    add_prefilled: bool,
    /// An "add this game" request is on its way.
    adding: bool,
    /// Requests the agent said must wait for a game that is starting but
    /// does not show as open yet. Not repeated until the next regular look
    /// (see [`on_poll`](Self::on_poll)) or until a game opens or closes.
    waiting: BTreeSet<String>,
}

impl Controller {
    pub fn new(store: Box<dyn Store>, launcher: Box<dyn Launcher>) -> Controller {
        let profiles = store.load_profiles();
        let saved = store.load_switch();
        let first_run = saved.is_none();
        let mut switch = saved.unwrap_or_default();
        if first_run {
            // Never run here before: what an older version had in the games'
            // lists becomes the ticks, and nothing on the PC is changed.
            let listed: Vec<String> = profiles.iter().flat_map(|p| p.tweak_ids.clone()).collect();
            carry_over(&mut switch.keys, &listed);
        }
        let startable = GAMES
            .into_iter()
            .filter(|g| launcher.can_start(*g))
            .collect();
        let screen_sizes = launcher.stretch_sizes();
        let mut controller = Controller {
            store,
            launcher,
            screen: Screen::Home,
            tools: false,
            switch,
            profiles,
            status: None,
            answered: false,
            first_run,
            hw: None,
            hw_answered: false,
            entries: Vec::new(),
            startable,
            screen_sizes,
            failed: BTreeSet::new(),
            settled: BTreeSet::new(),
            in_flight: BTreeSet::new(),
            confirmed: BTreeSet::new(),
            restart_needed: false,
            notice: None,
            expert_open: false,
            undo_armed: false,
            pending_play: None,
            dev: None,
            dev_asked: false,
            added: Vec::new(),
            add: AddModel {
                path: None,
                name: String::new(),
                problem: None,
            },
            add_prefilled: false,
            adding: false,
            waiting: BTreeSet::new(),
        };
        controller.rebuild_entries();
        controller
    }

    pub fn screen(&self) -> &Screen {
        &self.screen
    }

    /// The expert tools are showing instead of the app's own screens.
    pub fn tools(&self) -> bool {
        self.tools
    }

    /// Ask again which sizes the screen offers (a monitor may have been
    /// swapped).
    pub fn refresh_screen_sizes(&mut self) {
        self.screen_sizes = self.launcher.stretch_sizes();
    }

    /// The stretch sizes to offer, as preset ids: the known sizes the screen
    /// can switch to (all of them when the screen cannot be asked).
    fn offered_sizes(&self) -> Vec<&'static str> {
        PRESETS
            .iter()
            .filter(|p| {
                self.screen_sizes
                    .as_ref()
                    .is_none_or(|sizes| sizes.contains(&(p.w, p.h)))
            })
            .map(|p| p.id)
            .collect()
    }

    /// Back from the expert tools. They can change a game's profile, so the
    /// profiles are read again.
    pub fn leave_tools(&mut self) {
        self.tools = false;
        self.reload_profiles();
    }

    /// Read every game's profile again: the built-in games' and the added
    /// games'.
    fn reload_profiles(&mut self) {
        self.profiles = self.store.load_profiles();
        for game in &self.added {
            if let Some(profile) = self.store.load_profile(game.game()) {
                self.profiles.retain(|p| p.game != profile.game);
                self.profiles.push(profile);
            }
        }
    }

    /// The game a card or screen id stands for: a built-in one, or one that
    /// is on the list of added games.
    fn game_of(&self, id: &str) -> Option<Game> {
        Game::from_id(id).filter(|game| match game {
            Game::Custom(c) => self.added.iter().any(|g| g.id == *c),
            _ => true,
        })
    }

    /// Every game with a profile: the built-in ones, then the added ones.
    fn every_game(&self) -> Vec<Game> {
        GAMES
            .into_iter()
            .chain(self.added.iter().map(CustomGame::game))
            .collect()
    }

    fn name_of(&self, game: Game) -> String {
        match game {
            Game::Custom(c) => self
                .added
                .iter()
                .find(|g| g.id == c)
                .map_or_else(|| game.id().to_uppercase(), |g| g.name.to_uppercase()),
            _ => game.id().to_uppercase(),
        }
    }

    /// The list of added games changed (the agent's report, or an answer).
    fn set_added(&mut self, games: Vec<CustomGame>) {
        if self.added == games {
            return;
        }
        // What was refused or answered for a number belongs to the game that
        // had it then, not to whichever game has it next.
        let changed: Vec<Game> = self
            .added
            .iter()
            .filter(|old| !games.contains(old))
            .chain(games.iter().filter(|new| !self.added.contains(new)))
            .map(CustomGame::game)
            .collect();
        for game in changed {
            for key in [profile_key(game), apply_now_key(game)] {
                self.failed.remove(&key);
                self.settled.remove(&key);
                self.in_flight.remove(&key);
            }
        }
        // A game that is new here may have a profile from an earlier run.
        for game in &games {
            let known = self.added.iter().any(|g| g.id == game.id);
            let loaded = self.profiles.iter().any(|p| p.game == game.game());
            if !known && !loaded {
                if let Some(profile) = self.store.load_profile(game.game()) {
                    self.profiles.push(profile);
                }
            }
        }
        self.added = games;
        // Nothing is kept for a game that is gone.
        let added = &self.added;
        self.profiles.retain(|p| match p.game {
            Game::Custom(c) => added.iter().any(|g| g.id == c),
            _ => true,
        });
        if let Screen::Setup(id) = &self.screen {
            if self.game_of(id).is_none() {
                self.screen = Screen::Home;
            }
        }
        self.launcher.use_games(&self.added);
    }

    // -------------------------------------------------------- what is known

    fn rebuild_entries(&mut self) {
        let status = self.status.as_ref();
        let nic = self
            .hw
            .as_ref()
            .map(|h| h.nic.as_str())
            .filter(|n| !n.is_empty());
        self.entries = catalogue::entries_for(&CatalogueContext {
            adapter_guid: status.and_then(|s| s.adapter_guid.as_deref()),
            active_scheme: status.and_then(|s| s.active_scheme.as_deref()),
            nic_name: nic,
            portable: self.hw.as_ref().is_some_and(|h| !h.desktop),
        });
    }

    fn profile(&self, game: Game) -> Profile {
        self.profiles
            .iter()
            .find(|p| p.game == game)
            .cloned()
            .unwrap_or_else(|| Profile::new(game))
    }

    fn put_profile(&mut self, profile: Profile) {
        self.profiles.retain(|p| p.game != profile.game);
        self.profiles.push(profile);
    }

    /// Catalogue ids of everything ticked that can be used on this PC.
    ///
    /// On a PC whose hardware could not be looked at, a ticked tweak that
    /// needs looking stays as it is: wanted if it is in effect, left off if
    /// it is not.
    fn wanted_ids(&self) -> Vec<String> {
        let fitting = plain::ids_of(&self.switch.keys, &self.entries, self.hw.as_ref());
        if self.hw.is_some() {
            return fitting;
        }
        let in_effect = |id: &String| {
            self.status
                .as_ref()
                .is_some_and(|s| s.active_tweaks.contains(id))
                || self.profiles.iter().any(|p| p.tweak_ids.contains(id))
        };
        plain::ticked_ids(&self.switch.keys, &self.entries)
            .into_iter()
            .filter(|id| fitting.contains(id) || in_effect(id))
            .collect()
    }

    /// Both sides know the PC: the app's own look at the hardware is over,
    /// and the agent has finished (or given up on) its own. Before that the
    /// agent refuses tweaks that depend on the hardware, and the app would
    /// take them for tweaks that do not fit.
    fn ready(&self) -> bool {
        self.hw_answered
            && self
                .status
                .as_ref()
                .is_some_and(|s| s.hardware_ready || s.hardware_error.is_some())
    }

    fn cadence(&self, id: &str) -> Option<Cadence> {
        self.entries
            .iter()
            .find(|e| e.spec.id == id)
            .map(|e| e.spec.cadence)
    }

    fn save_switch(&mut self) {
        self.first_run = false;
        if self.store.save_switch(&self.switch).is_err() {
            self.notice = Some(SAVE_FAILED.to_string());
        }
    }

    // -------------------------------------------------------- from outside

    /// The regular look at the agent (every few seconds) is about to
    /// happen: whatever was waiting for a starting game may be asked again.
    pub fn on_poll(&mut self) {
        self.waiting.clear();
    }

    /// The hardware report arrived (or failed: `None`).
    pub fn on_hw(&mut self, hw: Option<&HardwareReport>, out: &mut Outbox) {
        self.hw = hw.cloned();
        self.hw_answered = true;
        self.rebuild_entries();
        self.reconcile(out);
    }

    /// A status arrived; `None` means the agent is not running.
    pub fn on_status(&mut self, status: Option<&StatusInfo>, out: &mut Outbox) {
        self.answered = true;
        let game_before = self.status.as_ref().and_then(|s| s.active_game);
        if self.status.is_none() && status.is_some() {
            // A helper that has just (re)started knows nothing of what an
            // earlier one refused or answered.
            self.failed.clear();
            self.settled.clear();
        }
        self.status = status.cloned();
        let Some(status) = status else {
            // Nothing sent before can still be answered.
            self.in_flight.clear();
            self.pending_play = None;
            return;
        };
        if status.active_game != game_before {
            // A new game session: its tweaks may be applied once again.
            self.settled.retain(|k| !k.starts_with("now:"));
            // And whatever waited for a game to finish starting can go.
            self.waiting.clear();
        }
        self.set_added(status.added_games.clone());
        self.rebuild_entries();
        if self.first_run {
            carry_over(&mut self.switch.keys, &status.active_tweaks);
        }
        self.notice_outside_undo();
        self.reconcile(out);
    }

    /// Tweaks that stay on and that the switch wants.
    fn wanted_standing(&self) -> Vec<String> {
        self.wanted_ids()
            .into_iter()
            .filter(|id| self.cadence(id) == Some(Cadence::Standing))
            .collect()
    }

    /// If a tweak the agent had shown as applied is no longer applied, and
    /// the app did not ask for that, it was undone from outside (the tray
    /// menu's "Revert all", for one). The switch then goes off rather than
    /// turning everything back on against the person's wish.
    fn notice_outside_undo(&mut self) {
        let Some(status) = &self.status else {
            return;
        };
        if !self.switch.on {
            self.confirmed.clear();
            return;
        }
        let wanted = self.wanted_standing();
        let undone = wanted.iter().any(|id| {
            self.confirmed.contains(id)
                && !status.active_tweaks.contains(id)
                && !self.in_flight.contains(id)
        });
        if undone {
            self.switch.on = false;
            self.confirmed.clear();
            self.settled.clear();
            self.failed.clear();
            self.save_switch();
            self.notice = Some(TURNED_OFF_OUTSIDE.to_string());
            return;
        }
        for id in wanted {
            // A report from before a change that is still on its way says
            // nothing about how that change will end.
            if status.active_tweaks.contains(&id) && !self.in_flight.contains(&id) {
                self.confirmed.insert(id);
            }
        }
    }

    /// Ask the agent for whatever still separates the PC from what the
    /// switch says.
    fn reconcile(&mut self, out: &mut Outbox) {
        // Until the switch has been used the PC is left as it was found.
        if !self.switch.managing || !self.ready() {
            return;
        }
        let Some(status) = &self.status else {
            return;
        };
        let wanted = self.wanted_ids();
        let specs: Vec<TweakSpec> = self.entries.iter().map(|e| e.spec.clone()).collect();
        let held: BTreeSet<String> = self
            .failed
            .iter()
            .chain(&self.settled)
            .chain(&self.waiting)
            .cloned()
            .collect();
        let games = self.every_game();
        let requests = switchplan::plan(
            self.switch.on,
            &wanted,
            &plain::managed_ids(),
            &World {
                specs: &specs,
                active: &status.active_tweaks,
                games: &games,
                profiles: &self.profiles,
                game: status.active_game,
                failed: &held,
                in_flight: &self.in_flight,
            },
        );
        for request in requests {
            self.send(request, out);
        }
    }

    fn send(&mut self, request: Request, out: &mut Outbox) {
        match &request {
            Request::ApplyStandingTweak { tweak_id }
            | Request::RevertStandingTweak { tweak_id } => {
                self.in_flight.insert(tweak_id.clone());
            }
            Request::SetProfile(profile) => {
                self.in_flight.insert(profile_key(profile.game));
                // Assume it will be accepted; a refusal reads the file again.
                self.put_profile(profile.clone());
            }
            Request::ApplyProfileNow { game } => {
                self.in_flight.insert(apply_now_key(*game));
            }
            _ => {}
        }
        out.push(request);
    }

    /// The agent said no to a request tracked under `key`. Returns true when
    /// it only has to wait (a game is running), so it is asked again later.
    fn refused(&mut self, key: &str, message: &str) -> bool {
        if message.contains("is running") {
            return true;
        }
        let harmless = message.contains("already applied")
            || message.contains("already equal")
            || message.contains("nothing to change");
        if !harmless {
            self.failed.insert(key.to_string());
        }
        false
    }

    /// An answer to a request the controller (or the old pages) sent.
    pub fn on_reply(&mut self, reply: &Reply, _out: &mut Outbox) {
        let refusal = match &reply.result {
            Ok(Response::Error(message)) => Some(message.as_str()),
            _ => None,
        };
        let wants_restart = matches!(
            &reply.result,
            Ok(Response::Json(v)) if v["restart_required"] == serde_json::Value::Bool(true)
        );
        match &reply.request {
            Request::ApplyStandingTweak { tweak_id }
            | Request::RevertStandingTweak { tweak_id } => {
                self.in_flight.remove(tweak_id);
                self.restart_needed |= wants_restart;
                // On and off are remembered apart: the answer to an undo
                // must never hold back turning the tweak on again.
                let key = match &reply.request {
                    Request::ApplyStandingTweak { .. } => apply_key(tweak_id),
                    _ => revert_key(tweak_id),
                };
                let waits = refusal.is_some_and(|message| self.refused(&key, message));
                if waits
                    && self
                        .status
                        .as_ref()
                        .is_some_and(|s| s.active_game.is_none())
                {
                    // The agent sees a game starting that its report does
                    // not show as open yet. Asking again at once would only
                    // get the same answer, over and over.
                    self.waiting.insert(key.clone());
                }
                // Asked and answered: not again until the person changes
                // something, whatever the next status shows. (An agent that
                // says "done" without showing it must not be asked forever.)
                if !waits && reply.result.is_ok() {
                    self.settled.insert(key);
                }
            }
            Request::SetProfile(profile) => {
                let key = profile_key(profile.game);
                self.in_flight.remove(&key);
                if refusal.is_some() {
                    self.failed.insert(key);
                    self.reload_profiles();
                    self.notice = Some(SAVE_FAILED.to_string());
                } else if !matches!(reply.result, Ok(Response::Ok)) {
                    // It never arrived (or the answer was lost): what is on
                    // disk is the truth again, and the next report sends
                    // whatever is still missing.
                    self.reload_profiles();
                }
            }
            Request::ApplyProfileNow { game } => {
                let key = apply_now_key(*game);
                self.in_flight.remove(&key);
                // Once per game session is enough: the agent decides which of
                // the game's tweaks fit, and reports nothing for the rest.
                self.settled.insert(key);
            }
            Request::ApplyStretch { game, .. } if self.pending_play == Some(*game) => {
                self.pending_play = None;
                // Refused, or no answer at all: either way it is not stretched.
                if !matches!(reply.result, Ok(Response::Ok)) {
                    self.notice = Some(STRETCH_FAILED.to_string());
                }
                self.start(*game);
            }
            Request::SetVibrance { .. } if refusal.is_some() => {
                self.notice = Some(SAVE_FAILED.to_string());
                self.reload_profiles();
            }
            Request::AddGame { .. } => {
                self.adding = false;
                match &reply.result {
                    Ok(Response::Json(v)) => {
                        if let Ok(game) = serde_json::from_value::<CustomGame>(v.clone()) {
                            // Its card is there at once; the next report from
                            // the agent says the same.
                            let mut games = self.added.clone();
                            games.retain(|g| g.id != game.id);
                            games.push(game);
                            games.sort_by_key(|g| g.id);
                            self.set_added(games);
                        }
                        // Back to the cards, unless the person has already
                        // gone somewhere else.
                        if self.screen == Screen::Add {
                            self.clear_add();
                            self.screen = Screen::Home;
                        }
                    }
                    Ok(Response::Error(message)) => {
                        self.add.problem =
                            Some(plain_reason(message).unwrap_or(ADD_FAILED).to_string());
                    }
                    _ => self.add.problem = Some(ADD_FAILED.to_string()),
                }
            }
            Request::RemoveGame { game } => match &reply.result {
                Ok(Response::Ok) => {
                    let mut games = self.added.clone();
                    games.retain(|g| g.game() != *game);
                    // Leaves the game's own SETUP screen; any other screen
                    // the person has moved to stays.
                    self.set_added(games);
                }
                // Whatever the agent's reason, it is not one a person can
                // act on from here.
                _ => {
                    self.notice = Some(REMOVE_FAILED.to_string());
                    self.screen = Screen::Home;
                }
            },
            Request::GetDevMode => {
                if let Ok(Response::Json(v)) = &reply.result {
                    self.dev = serde_json::from_value(v.clone()).ok();
                }
            }
            Request::SetDevMode(config) if refusal.is_none() && reply.result.is_ok() => {
                self.dev = Some(config.clone());
            }
            Request::RevertAll if refusal.is_some() => {
                self.notice = Some(UNDO_FAILED.to_string());
            }
            _ => {}
        }
    }

    fn start(&mut self, game: Game) {
        if self.launcher.start(game).is_err() {
            let why = match game {
                Game::Custom(_) => PROGRAM_GONE,
                _ => START_FAILED,
            };
            self.notice = Some(why.to_string());
        }
    }

    // -------------------------------------------------------- home

    /// How the game will start, for its card.
    fn setup_line(&self, game: Game) -> String {
        match self
            .profile(game)
            .stretch
            .as_deref()
            .and_then(StretchChoice::from_wire)
        {
            Some(choice) => {
                let kind = match choice.kind {
                    StretchKind::Stretched => "Stretched",
                    StretchKind::BlackBars => "Black bars",
                };
                format!("{kind} {}", size_label(choice.preset.id))
            }
            None => "Normal screen".to_string(),
        }
    }

    fn note(&self) -> HomeNote {
        let Some(status) = &self.status else {
            return HomeNote::None;
        };
        if !self.switch.on {
            // Off, but what stays on cannot be undone while a game is open.
            let lingering = status.active_game.is_some()
                && plain::managed_ids().iter().any(|id| {
                    self.cadence(id) == Some(Cadence::Standing) && status.active_tweaks.contains(id)
                });
            return if lingering {
                HomeNote::AfterGame
            } else {
                HomeNote::None
            };
        }
        if self.switch.keys.is_empty() {
            return HomeNote::NothingPicked;
        }
        let wanted = self.wanted_ids();
        let failed_lines = plain::shown(&self.entries, self.hw.as_ref())
            .into_iter()
            .filter(|line| self.switch.keys.iter().any(|k| k == line.key))
            .filter(|line| {
                line.ids
                    .iter()
                    .any(|id| self.failed.contains(&apply_key(id)))
            })
            .count();
        let other_failures = self.failed.iter().any(|k| k.starts_with("profile:"));
        if failed_lines > 0 || other_failures {
            return HomeNote::SomeFailed(failed_lines.max(1));
        }
        if self.restart_needed {
            return HomeNote::Restart;
        }
        let waiting = wanted.iter().any(|id| {
            self.cadence(id) == Some(Cadence::Standing)
                && !status.active_tweaks.contains(id)
                && !self.settled.contains(&apply_key(id))
        });
        if status.active_game.is_some() && waiting {
            return HomeNote::AfterGame;
        }
        HomeNote::None
    }

    pub fn home_model(&self) -> HomeModel {
        let power = if !self.answered {
            Power::Changing(self.switch.on)
        } else if self.status.is_none() {
            Power::NotRunning
        } else if !self.ready() || !self.in_flight.is_empty() {
            Power::Changing(self.switch.on)
        } else if self.switch.on {
            Power::On
        } else {
            Power::Off
        };
        let playing = self.status.as_ref().and_then(|s| s.active_game);
        HomeModel {
            power,
            note: self.note(),
            // The built-in games that are installed here, then every added
            // game (whether its program is still there shows when it is
            // started).
            games: self
                .startable
                .iter()
                .copied()
                .chain(self.added.iter().map(CustomGame::game))
                .map(|game| GameTile {
                    id: game.id().to_string(),
                    name: self.name_of(game),
                    setup: self.setup_line(game),
                    playing: playing == Some(game),
                })
                .collect(),
            // Adding is the agent's job: no agent (or an older one), no link.
            can_add: self
                .status
                .as_ref()
                .is_some_and(|s| adds_games(&s.agent_version))
                && self.added.len() < usize::from(MAX_CUSTOM_GAMES),
            notice: self.notice.clone(),
        }
    }

    pub fn on_home(&mut self, action: HomeAction, out: &mut Outbox) {
        self.notice = None;
        match action {
            HomeAction::TurnTweaks(on) => {
                if !self.ready() {
                    return;
                }
                if on && self.switch.keys.is_empty() {
                    // The first time, switching on means "the recommended
                    // ones": nobody has to visit the list first.
                    self.switch.keys = plain::recommended(&self.entries, self.hw.as_ref());
                }
                self.switch.on = on;
                self.switch.managing = true;
                self.failed.clear();
                self.settled.clear();
                self.waiting.clear();
                self.confirmed.clear();
                self.restart_needed = false;
                self.save_switch();
                self.reconcile(out);
            }
            HomeAction::Play(id) => {
                let Some(game) = self.game_of(&id) else {
                    return;
                };
                if self.pending_play.is_some() {
                    // One game at a time: the first is still being started.
                    return;
                }
                let stretch = self.profile(game).stretch;
                match (stretch, self.status.is_some()) {
                    // The screen is stretched before the game exists; the
                    // game is started when the agent has answered.
                    // Only for a game that can be started: a stretched
                    // screen with no game is hard to get out of.
                    (Some(preset), true) if self.launcher.can_start(game) => {
                        self.pending_play = Some(game);
                        out.push(Request::ApplyStretch { game, preset });
                    }
                    _ => self.start(game),
                }
            }
            HomeAction::Setup(id) => {
                // Quiet mode's own on/off is only needed on that screen.
                if !self.dev_asked && self.status.is_some() {
                    self.dev_asked = true;
                    out.push(Request::GetDevMode);
                }
                // The monitor may have been swapped since the app opened.
                self.refresh_screen_sizes();
                self.screen = Screen::Setup(id);
            }
            HomeAction::ChooseTweaks => self.screen = Screen::Tweaks,
            HomeAction::More => self.screen = Screen::More,
            HomeAction::AddGame => {
                self.clear_add();
                self.screen = Screen::Add;
            }
            HomeAction::StartHelper => {
                if self.launcher.start_helper().is_err() {
                    self.notice = Some(HELPER_FAILED.to_string());
                }
            }
        }
    }

    // -------------------------------------------------------- add a game

    fn clear_add(&mut self) {
        self.add = AddModel {
            path: None,
            name: String::new(),
            problem: None,
        };
        self.add_prefilled = false;
    }

    pub fn add_model(&self) -> AddModel {
        self.add.clone()
    }

    /// Why the picked program cannot be added, in plain words.
    fn path_problem(&self, path: &str) -> Option<String> {
        if let Err(why) = check_path(path) {
            return Some(why);
        }
        let stem = program_stem(path);
        self.added
            .iter()
            .any(|g| program_stem(&g.path) == stem)
            .then(|| ALREADY_ADDED.to_string())
    }

    pub fn on_add(&mut self, action: AddAction, out: &mut Outbox) {
        match action {
            AddAction::Back => {
                self.clear_add();
                self.screen = Screen::Home;
            }
            AddAction::ChooseFile => {
                let Some(path) = self.launcher.pick_program() else {
                    return;
                };
                self.add.problem = self.path_problem(&path);
                if self.add.name.trim().is_empty() || self.add_prefilled {
                    self.add_prefilled = true;
                    // The file's own name is a start; it can be typed over.
                    let file = path.rsplit(['\\', '/']).next().unwrap_or_default();
                    let stem = file.rsplit_once('.').map_or(file, |(stem, _)| stem);
                    self.add.name = stem.chars().take(p0und_core::games::MAX_NAME).collect();
                }
                self.add.path = Some(path);
            }
            AddAction::Name(name) => {
                self.add.name = name;
                self.add_prefilled = false;
                // A problem with the name is gone; one with the file stays.
                self.add.problem = self
                    .add
                    .path
                    .as_deref()
                    .and_then(|path| self.path_problem(path));
            }
            AddAction::Add => {
                if self.adding {
                    // A second press while the first is on its way.
                    return;
                }
                let Some(path) = self.add.path.clone() else {
                    return;
                };
                if let Some(problem) = self.path_problem(&path) {
                    self.add.problem = Some(problem);
                    return;
                }
                match check_name(&self.add.name) {
                    Ok(name) => {
                        self.add.problem = None;
                        self.adding = true;
                        out.push(Request::AddGame { name, path });
                    }
                    Err(why) => self.add.problem = Some(why),
                }
            }
        }
    }

    // -------------------------------------------------------- tweaks

    pub fn tweaks_model(&self) -> TweaksModel {
        TweaksModel {
            items: plain::shown(&self.entries, self.hw.as_ref())
                .into_iter()
                .map(|line| TweakItem {
                    id: line.key.to_string(),
                    name: line.name.to_string(),
                    hint: line.hint.map(String::from),
                    on: self.switch.keys.iter().any(|k| k == line.key),
                    expert: line.expert,
                })
                .collect(),
            expert_open: self.expert_open,
        }
    }

    pub fn on_tweaks(&mut self, action: TweaksAction, out: &mut Outbox) {
        match action {
            TweaksAction::Back => self.screen = Screen::Home,
            TweaksAction::ToggleExpert => self.expert_open = !self.expert_open,
            TweaksAction::Set { id, on } => {
                self.switch.keys.retain(|k| *k != id);
                if on {
                    self.switch.keys.push(id);
                }
                self.selection_changed(out);
            }
            TweaksAction::UseRecommended => {
                if !self.hw_answered {
                    // Which lines fit is not known yet.
                    return;
                }
                self.switch.keys = plain::recommended(&self.entries, self.hw.as_ref());
                self.selection_changed(out);
            }
        }
    }

    fn selection_changed(&mut self, out: &mut Outbox) {
        self.failed.clear();
        self.settled.clear();
        self.waiting.clear();
        self.confirmed.clear();
        self.save_switch();
        self.reconcile(out);
    }

    // -------------------------------------------------------- setup

    pub fn setup_model(&self, game_id: &str) -> Option<SetupModel> {
        let game = self.game_of(game_id)?;
        let profile = self.profile(game);
        let caps = self.status.as_ref().map(|s| s.capabilities);
        let choice = profile
            .stretch
            .as_deref()
            .and_then(StretchChoice::from_wire);
        let offered = self.offered_sizes();
        Some(SetupModel {
            game_id: game_id.to_string(),
            name: self.name_of(game),
            screen: match choice.as_ref().map(|c| c.kind) {
                None => ScreenMode::Normal,
                Some(StretchKind::Stretched) => ScreenMode::Stretched,
                Some(StretchKind::BlackBars) => ScreenMode::BlackBars,
            },
            // What the screen offers, plus the size already chosen (it stays
            // visible even if the screen has changed since).
            sizes: PRESETS
                .iter()
                .filter(|p| {
                    offered.contains(&p.id) || choice.as_ref().is_some_and(|c| c.preset.id == p.id)
                })
                .map(|p| size_label(p.id))
                .collect(),
            size: choice.as_ref().map(|c| size_label(c.preset.id)),
            colour: caps
                .is_some_and(|c| c.vibrance)
                .then(|| colour_of(profile.vibrance_percent)),
            quiet: profile.dev_mode,
            removable: matches!(game, Game::Custom(_)),
            can_stretch: caps.is_some_and(|c| c.stretch)
                && (!offered.is_empty() || choice.is_some()),
            can_quiet: caps.is_some_and(|c| c.dev_mode),
        })
    }

    pub fn on_setup(&mut self, game_id: &str, action: SetupAction, out: &mut Outbox) {
        if action == SetupAction::Back {
            self.screen = Screen::Home;
            return;
        }
        let Some(game) = self.game_of(game_id) else {
            return;
        };
        self.notice = None;
        if action == SetupAction::Remove {
            // Only a game that was added can go; the agent takes it off the
            // list (and refuses while the game is open).
            if matches!(game, Game::Custom(_)) {
                out.push(Request::RemoveGame { game });
            }
            return;
        }
        let mut profile = self.profile(game);
        let current = profile
            .stretch
            .as_deref()
            .and_then(StretchChoice::from_wire);
        let kind = current.as_ref().map_or(StretchKind::Stretched, |c| c.kind);
        // A new stretch starts at the usual size if the screen offers it,
        // else at the first size it does offer.
        let offered = self.offered_sizes();
        let first = if offered.contains(&DEFAULT_SIZE) {
            DEFAULT_SIZE
        } else {
            offered.first().copied().unwrap_or(DEFAULT_SIZE)
        };
        let size = current.as_ref().map_or(first, |c| c.preset.id);
        let wire = |preset_id: &str, kind| StretchChoice::new(preset_id, kind).map(|c| c.to_wire());
        match action {
            SetupAction::Screen(ScreenMode::Normal) => {
                profile.stretch = None;
                // A stretch already waiting for this game is put back now,
                // not when the agent gives up waiting.
                let waiting = self.status.as_ref().and_then(|s| s.armed_stretch);
                if waiting == Some(game) {
                    out.push(Request::RestoreNative { game });
                }
            }
            // The size already chosen is kept; only how it is shown changes.
            SetupAction::Screen(ScreenMode::Stretched) => {
                profile.stretch = wire(size, StretchKind::Stretched);
            }
            SetupAction::Screen(ScreenMode::BlackBars) => {
                profile.stretch = wire(size, StretchKind::BlackBars);
            }
            SetupAction::Size(label) => {
                if let Some(preset) = wire(&label.replace(' ', ""), kind) {
                    profile.stretch = Some(preset);
                }
            }
            SetupAction::Colour(colour) => {
                let percent = colour_percent(colour);
                profile.vibrance_percent = Some(percent);
                self.put_profile(profile);
                out.push(Request::SetVibrance { game, percent });
                return;
            }
            SetupAction::Quiet(on) => {
                profile.dev_mode = on;
                // Quiet mode has one switch for the whole app as well; it
                // has to be on for a game's own setting to do anything.
                if let Some(config) = self.dev.clone().filter(|c| on && !c.enabled) {
                    out.push(Request::SetDevMode(DevModeConfig {
                        enabled: true,
                        ..config
                    }));
                }
            }
            SetupAction::Back | SetupAction::Remove => return,
        }
        self.failed.remove(&profile_key(game));
        self.send(Request::SetProfile(profile), out);
    }

    // -------------------------------------------------------- more

    pub fn more_model(&self) -> MoreModel {
        MoreModel {
            changes: self.status.as_ref().map_or(0, |s| s.pending_entries),
            undo_armed: self.undo_armed,
            offline: self.status.is_none(),
            version: env!("CARGO_PKG_VERSION").to_string(),
        }
    }

    pub fn on_more(&mut self, action: MoreAction, out: &mut Outbox) {
        match action {
            MoreAction::Back => {
                self.undo_armed = false;
                self.screen = Screen::Home;
            }
            MoreAction::ArmUndo => self.undo_armed = true,
            MoreAction::CancelUndo => self.undo_armed = false,
            MoreAction::UndoEverything => {
                self.undo_armed = false;
                // Off first, and saved: otherwise the switch would turn
                // everything back on at the next status.
                self.switch.on = false;
                self.switch.managing = true;
                self.failed.clear();
                self.settled.clear();
                self.confirmed.clear();
                self.restart_needed = false;
                self.save_switch();
                out.push(Request::RevertAll);
            }
            MoreAction::Tools => self.tools = true,
        }
    }
}

// ------------------------------------------------------------ the real ones

/// The switch and profiles in the app's settings folder.
pub struct DiskStore {
    dir: PathBuf,
}

impl DiskStore {
    pub fn new(app_dir: PathBuf) -> DiskStore {
        DiskStore { dir: app_dir }
    }
}

impl Store for DiskStore {
    fn load_switch(&self) -> Option<SwitchConfig> {
        // A file that cannot be read counts as none: the app then leaves
        // the PC alone instead of acting on a guess.
        if !self.dir.join(SwitchConfig::FILE).is_file() {
            return None;
        }
        SwitchConfig::load(&self.dir).ok()
    }

    fn save_switch(&self, config: &SwitchConfig) -> Result<(), String> {
        config.save(&self.dir).map_err(|e| e.to_string())
    }

    fn load_profiles(&self) -> Vec<Profile> {
        // Game by game: one file that cannot be read costs that game its
        // setup, not the other game's as well.
        GAMES
            .into_iter()
            .filter_map(|game| self.load_profile(game))
            .collect()
    }

    fn load_profile(&self, game: Game) -> Option<Profile> {
        let dir = p0und_core::session::profiles_dir(&self.dir);
        Profile::load(&dir, game).ok().flatten()
    }
}

/// Starts games through their own shortcuts, and the agent through the task
/// that normally starts it at logon.
pub struct ShellLauncher;

impl Launcher for ShellLauncher {
    fn can_start(&self, game: Game) -> bool {
        p0und_win::launch::can_start(game)
    }

    fn start(&self, game: Game) -> Result<(), String> {
        p0und_win::launch::start(game).map_err(|e| e.to_string())
    }

    fn stretch_sizes(&self) -> Option<Vec<(u32, u32)>> {
        // The agent stretches at the screen's usual refresh rate, so only
        // sizes offered at that rate count.
        let device = p0und_win::display::primary_device().ok()?;
        let usual = p0und_win::display::registry_mode(&device).ok()?;
        let modes = p0und_win::display::list_modes(&device).ok()?;
        let mut sizes: Vec<(u32, u32)> = modes
            .iter()
            .filter(|m| m.hz == usual.hz)
            .map(|m| (m.w, m.h))
            .collect();
        sizes.sort_unstable();
        sizes.dedup();
        Some(sizes)
    }

    fn pick_program(&self) -> Option<String> {
        p0und_win::filepick::pick_program(crate::TITLE)
            .map(|path| path.to_string_lossy().into_owned())
    }

    fn use_games(&self, games: &[CustomGame]) {
        // Starting an added game looks its program up in this list.
        p0und_core::games::activate(games);
    }

    fn start_helper(&self) -> Result<(), String> {
        use std::os::windows::process::CommandExt;
        /// No console window flashes up.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let schtasks = p0und_win::paths::system_exe("schtasks.exe").map_err(|e| e.to_string())?;
        std::process::Command::new(schtasks)
            .args(["/Run", "/TN", p0und_cli::task::TASK_NAME])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map(drop)
            .map_err(|e| e.to_string())
    }
}

/// Keeps nothing and starts nothing: for a window built without a PC behind
/// it (tests of the shell).
pub struct Nothing;

impl Store for Nothing {
    fn load_switch(&self) -> Option<SwitchConfig> {
        None
    }
    fn save_switch(&self, _config: &SwitchConfig) -> Result<(), String> {
        Ok(())
    }
    fn load_profiles(&self) -> Vec<Profile> {
        Vec::new()
    }
}

impl Launcher for Nothing {
    fn can_start(&self, _game: Game) -> bool {
        true
    }
    fn start(&self, _game: Game) -> Result<(), String> {
        Ok(())
    }
    fn start_helper(&self) -> Result<(), String> {
        Ok(())
    }
    fn stretch_sizes(&self) -> Option<Vec<(u32, u32)>> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::Reply;
    use crate::screens::home::{HomeAction, HomeNote, Power};
    use crate::screens::more::MoreAction;
    use crate::screens::setup::{Colour, ScreenMode, SetupAction};
    use crate::screens::tweaks::TweaksAction;
    use crate::screens::Screen;
    use p0und_core::game::Game;
    use p0und_core::games::CustomGame;
    use p0und_core::hw::{GpuVendor, HardwareReport};
    use p0und_core::ipc::{Capabilities, DevModeConfig, Request, Response, StatusInfo};
    use p0und_core::session::Profile;
    use p0und_core::switch::SwitchConfig;
    use std::sync::{Arc, Mutex};

    // -------------------------------------------------------- fakes

    #[derive(Clone, Default)]
    struct Mem {
        /// `None` until something is saved: a PC the new app has never run on.
        switch: Arc<Mutex<Option<SwitchConfig>>>,
        profiles: Arc<Mutex<Vec<Profile>>>,
    }

    impl Mem {
        /// What is saved; the default if nothing ever was.
        fn saved(&self) -> SwitchConfig {
            self.switch.lock().unwrap().clone().unwrap_or_default()
        }
    }

    impl Store for Mem {
        fn load_switch(&self) -> Option<SwitchConfig> {
            self.switch.lock().unwrap().clone()
        }
        fn save_switch(&self, config: &SwitchConfig) -> Result<(), String> {
            *self.switch.lock().unwrap() = Some(config.clone());
            Ok(())
        }
        fn load_profiles(&self) -> Vec<Profile> {
            self.profiles
                .lock()
                .unwrap()
                .iter()
                .filter(|p| !matches!(p.game, Game::Custom(_)))
                .cloned()
                .collect()
        }
        fn load_profile(&self, game: Game) -> Option<Profile> {
            let profiles = self.profiles.lock().unwrap();
            profiles.iter().find(|p| p.game == game).cloned()
        }
    }

    /// The sizes a screen offers; `None` when that cannot be told.
    type Sizes = Option<Vec<(u32, u32)>>;

    #[derive(Clone, Default)]
    struct Launch {
        started: Arc<Mutex<Vec<Game>>>,
        helper_starts: Arc<Mutex<usize>>,
        missing: Arc<Mutex<Vec<Game>>>,
        /// The sizes the screen offers; `None` when that cannot be told.
        sizes: Arc<Mutex<Sizes>>,
        /// What the file window will hand back; `None` is "cancelled".
        picked: Arc<Mutex<Option<String>>>,
        /// The added games as last told.
        games: Arc<Mutex<Vec<CustomGame>>>,
    }

    impl Launcher for Launch {
        fn can_start(&self, game: Game) -> bool {
            !self.missing.lock().unwrap().contains(&game)
        }
        fn start(&self, game: Game) -> Result<(), String> {
            if self.can_start(game) {
                self.started.lock().unwrap().push(game);
                Ok(())
            } else {
                Err("not found".to_string())
            }
        }
        fn start_helper(&self) -> Result<(), String> {
            *self.helper_starts.lock().unwrap() += 1;
            Ok(())
        }
        fn stretch_sizes(&self) -> Option<Vec<(u32, u32)>> {
            self.sizes.lock().unwrap().clone()
        }
        fn pick_program(&self) -> Option<String> {
            self.picked.lock().unwrap().clone()
        }
        fn use_games(&self, games: &[CustomGame]) {
            *self.games.lock().unwrap() = games.to_vec();
        }
    }

    /// A stand-in agent with the rules of the real one that matter here.
    #[derive(Default)]
    struct Agent {
        active: Vec<String>,
        profiles: Vec<Profile>,
        game: Option<Game>,
        /// Tweaks it refuses to apply.
        refuse: Vec<String>,
        /// Tweaks that need a restart.
        restart: Vec<String>,
        /// Tweaks it claims to apply without ever showing them as applied.
        ghost: Vec<String>,
        stretch_fails: bool,
        /// The games that were added.
        added: p0und_core::games::GameList,
        /// What it says instead of adding a game.
        refuse_add: Option<String>,
        /// What it says instead of removing a game.
        refuse_remove: Option<String>,
        /// Games whose list it will not take.
        refuse_profile: Vec<Game>,
        /// A game that has been started but is not counted as open yet.
        loading: Option<Game>,
        log: Vec<Request>,
    }

    impl Agent {
        fn status(&self) -> StatusInfo {
            let mut active = self.active.clone();
            active.sort();
            active.dedup();
            StatusInfo {
                agent_version: "test".to_string(),
                active_game: self.game,
                pending_entries: active.len(),
                elevated: true,
                adapter_guid: Some("{00000000-0000-0000-0000-000000000001}".to_string()),
                active_scheme: Some("00000000-0000-0000-0000-000000000002".to_string()),
                capabilities: Capabilities {
                    bench_tweak: true,
                    standing_apply: true,
                    stretch: true,
                    vibrance: true,
                    dev_mode: true,
                },
                hardware_ready: true,
                idle_mode: "etw".to_string(),
                active_tweaks: active,
                added_games: self.added.games.clone(),
                ..StatusInfo::default()
            }
        }

        fn answer(&mut self, r: &Request) -> Response {
            self.log.push(r.clone());
            if let (
                Some(g),
                Request::ApplyStandingTweak { .. } | Request::RevertStandingTweak { .. },
            ) = (self.loading, r)
            {
                return Response::Error(format!(
                    "{} is loading: apply standing changes when no game is running",
                    g.id()
                ));
            }
            match r {
                Request::ApplyStandingTweak { tweak_id } => {
                    if let Some(g) = self.game {
                        return Response::Error(format!(
                            "{} is running: apply standing changes when no game is running",
                            g.id()
                        ));
                    }
                    if self.refuse.contains(tweak_id) {
                        return Response::Error(format!("'{tweak_id}' was not applied: refused"));
                    }
                    if !self.ghost.contains(tweak_id) {
                        self.active.push(tweak_id.clone());
                    }
                    Response::Json(serde_json::json!({
                        "applied": true,
                        "restart_required": self.restart.contains(tweak_id),
                    }))
                }
                Request::RevertStandingTweak { tweak_id } => {
                    if let Some(g) = self.game {
                        return Response::Error(format!(
                            "{} is running: change standing settings when no game is running",
                            g.id()
                        ));
                    }
                    self.active.retain(|a| a != tweak_id);
                    Response::Ok
                }
                Request::SetProfile(p) => {
                    if self.refuse_profile.contains(&p.game) {
                        return Response::Error("could not save the profile".to_string());
                    }
                    self.profiles.retain(|x| x.game != p.game);
                    self.profiles.push(p.clone());
                    Response::Ok
                }
                Request::AddGame { name, path } => {
                    if self.game.is_some() {
                        return Response::Error(
                            "Close your game first, then add the new one.".to_string(),
                        );
                    }
                    if let Some(why) = &self.refuse_add {
                        return Response::Error(why.clone());
                    }
                    match self.added.add(name, path) {
                        Ok(game) => Response::Json(serde_json::to_value(game).unwrap()),
                        Err(why) => Response::Error(why),
                    }
                }
                Request::RemoveGame { game } => {
                    if let Some(why) = &self.refuse_remove {
                        return Response::Error(why.clone());
                    }
                    // Its program stops counting as a game, open or not.
                    if self.game == Some(*game) {
                        self.game = None;
                    }
                    if let Game::Custom(id) = game {
                        self.added.remove(*id);
                    }
                    self.profiles.retain(|p| p.game != *game);
                    Response::Ok
                }
                Request::ApplyProfileNow { game } => {
                    let ids = self
                        .profiles
                        .iter()
                        .find(|p| p.game == *game)
                        .map(|p| p.tweak_ids.clone())
                        .unwrap_or_default();
                    for id in ids {
                        if !self.refuse.contains(&id) {
                            self.active.push(id);
                        }
                    }
                    Response::Json(serde_json::json!({ "applied": 1 }))
                }
                Request::ApplyStretch { .. } if self.stretch_fails => {
                    Response::Error("the display does not offer this mode".to_string())
                }
                Request::RevertAll => {
                    self.active.clear();
                    Response::Ok
                }
                Request::GetDevMode => {
                    Response::Json(serde_json::to_value(DevModeConfig::default()).unwrap())
                }
                _ => Response::Ok,
            }
        }

        fn sent(&self, wanted: impl Fn(&Request) -> bool) -> usize {
            self.log.iter().filter(|r| wanted(r)).count()
        }
    }

    fn pc(gpu: GpuVendor) -> HardwareReport {
        HardwareReport {
            gpu_vendor: gpu,
            windows_build: 26200,
            nic: "Realtek PCIe 2.5GbE Family Controller".to_string(),
            desktop: true,
            ..HardwareReport::default()
        }
    }

    struct Rig {
        c: Controller,
        agent: Agent,
        mem: Mem,
        launch: Launch,
    }

    impl Rig {
        fn new() -> Rig {
            Rig::with(Mem::default(), Launch::default())
        }

        fn with(mem: Mem, launch: Launch) -> Rig {
            let c = Controller::new(Box::new(mem.clone()), Box::new(launch.clone()));
            let mut rig = Rig {
                c,
                agent: Agent {
                    profiles: mem.load_profiles(),
                    ..Agent::default()
                },
                mem,
                launch,
            };
            let mut out = Outbox::new();
            rig.c.on_hw(Some(&pc(GpuVendor::Nvidia)), &mut out);
            rig.c.on_status(Some(&rig.agent.status()), &mut out);
            rig.settle(out);
            rig
        }

        /// Let the agent answer everything, with a status after each round,
        /// until the controller has nothing more to ask. Fails if it never
        /// settles (the same request asked for over and over).
        fn settle(&mut self, mut out: Outbox) {
            for _ in 0..12 {
                let mut next = Outbox::new();
                for request in out.drain(..) {
                    let result = Ok(self.agent.answer(&request));
                    self.c.on_reply(&Reply { request, result }, &mut next);
                }
                self.c.on_status(Some(&self.agent.status()), &mut next);
                if next.is_empty() {
                    return;
                }
                out = next;
            }
            panic!("the controller never settled; last requests: {out:?}");
        }

        fn home(&mut self, a: HomeAction) {
            let mut out = Outbox::new();
            self.c.on_home(a, &mut out);
            self.settle(out);
        }

        fn tweaks(&mut self, a: TweaksAction) {
            let mut out = Outbox::new();
            self.c.on_tweaks(a, &mut out);
            self.settle(out);
        }

        fn setup(&mut self, game: &str, a: SetupAction) {
            let mut out = Outbox::new();
            self.c.on_setup(game, a, &mut out);
            self.settle(out);
        }

        fn add(&mut self, a: AddAction) {
            let mut out = Outbox::new();
            self.c.on_add(a, &mut out);
            self.settle(out);
        }

        /// Add a game the whole way: pick the file, name it, add it.
        fn add_game(&mut self, name: &str, path: &str) {
            *self.launch.picked.lock().unwrap() = Some(path.to_string());
            self.home(HomeAction::AddGame);
            self.add(AddAction::ChooseFile);
            self.add(AddAction::Name(name.to_string()));
            self.add(AddAction::Add);
        }

        fn more(&mut self, a: MoreAction) {
            let mut out = Outbox::new();
            self.c.on_more(a, &mut out);
            self.settle(out);
        }

        fn game_starts(&mut self, game: Game) {
            self.agent.game = Some(game);
            self.settle(Outbox::new());
        }

        fn game_ends(&mut self) {
            // The agent undoes a game's own tweaks when it closes.
            let own: Vec<String> = self
                .agent
                .profiles
                .iter()
                .flat_map(|p| p.tweak_ids.clone())
                .collect();
            self.agent.active.retain(|a| !own.contains(a));
            self.agent.game = None;
            self.settle(Outbox::new());
        }

        fn profile(&self, game: Game) -> Profile {
            self.agent
                .profiles
                .iter()
                .find(|p| p.game == game)
                .cloned()
                .unwrap_or_else(|| Profile::new(game))
        }
    }

    // -------------------------------------------------------- the switch

    #[test]
    fn before_anything_is_known_the_switch_waits() {
        let c = Controller::new(Box::new(Mem::default()), Box::new(Launch::default()));
        assert_eq!(c.home_model().power, Power::Changing(false));
    }

    #[test]
    fn a_fresh_install_is_off_with_nothing_asked_of_the_agent_but_its_settings() {
        let rig = Rig::new();
        assert_eq!(rig.c.home_model().power, Power::Off);
        assert!(rig.agent.log.is_empty(), "{:?}", rig.agent.log);
    }

    #[test]
    fn the_first_switch_on_ticks_the_recommended_tweaks_and_applies_them() {
        let mut rig = Rig::new();
        rig.home(HomeAction::TurnTweaks(true));
        let m = rig.c.home_model();
        assert_eq!((m.power, m.note), (Power::On, HomeNote::None));
        // What stays on is on now.
        assert!(rig.agent.active.contains(&"gamedvr_off".to_string()));
        assert!(rig.agent.active.contains(&"game_mode_on".to_string()));
        // What belongs to a game is in each game's own list, per game.
        let fortnite = rig.profile(Game::Fortnite).tweak_ids;
        let valorant = rig.profile(Game::Valorant).tweak_ids;
        assert!(fortnite.contains(&"pause_windows_update".to_string()));
        assert!(fortnite.contains(&"nvidia_fortnite_power_management_mode".to_string()));
        assert!(
            !fortnite.iter().any(|id| id.contains("valorant")),
            "{fortnite:?}"
        );
        assert!(valorant.contains(&"nvidia_valorant_power_management_mode".to_string()));
        // Saved, so it is still on after the app is closed.
        let saved = rig.mem.saved();
        assert!(saved.on);
        assert!(saved.keys.contains(&"recording".to_string()));
        assert!(
            !saved.keys.contains(&"mouse".to_string()),
            "expert tweaks are never ticked for you"
        );
        assert_eq!(rig.c.tweaks_model().summary().split(' ').next(), Some("8"));
    }

    #[test]
    fn switching_off_undoes_what_the_switch_turned_on() {
        let mut rig = Rig::new();
        rig.home(HomeAction::TurnTweaks(true));
        rig.home(HomeAction::TurnTweaks(false));
        assert_eq!(rig.c.home_model().power, Power::Off);
        assert!(rig.agent.active.is_empty(), "{:?}", rig.agent.active);
        assert!(rig.profile(Game::Fortnite).tweak_ids.is_empty());
        assert!(!rig.mem.saved().on);
        // The ticks are remembered for next time.
        assert!(!rig.mem.saved().keys.is_empty());
    }

    #[test]
    fn an_app_reopened_with_the_switch_on_finishes_what_is_missing() {
        let mem = Mem::default();
        *mem.switch.lock().unwrap() = Some(SwitchConfig {
            on: true,
            managing: true,
            keys: vec!["recording".to_string(), "game-mode".to_string()],
            ..SwitchConfig::default()
        });
        let rig = Rig::with(mem, Launch::default());
        assert_eq!(rig.c.home_model().power, Power::On);
        assert_eq!(rig.agent.active.len(), 2, "{:?}", rig.agent.active);
    }

    #[test]
    fn with_no_agent_the_switch_is_locked_and_start_it_starts_it() {
        let launch = Launch::default();
        let mut c = Controller::new(Box::new(Mem::default()), Box::new(launch.clone()));
        let mut out = Outbox::new();
        c.on_status(None, &mut out);
        assert_eq!(c.home_model().power, Power::NotRunning);
        c.on_home(HomeAction::TurnTweaks(true), &mut out);
        assert!(
            out.is_empty(),
            "nothing can be asked of an agent that is not there"
        );
        c.on_home(HomeAction::StartHelper, &mut out);
        assert_eq!(*launch.helper_starts.lock().unwrap(), 1);
    }

    #[test]
    fn switched_on_during_a_game_the_rest_follows_when_the_game_closes() {
        let mut rig = Rig::new();
        rig.game_starts(Game::Fortnite);
        rig.home(HomeAction::TurnTweaks(true));
        let m = rig.c.home_model();
        assert_eq!((m.power, m.note), (Power::On, HomeNote::AfterGame));
        assert!(
            !rig.agent.active.contains(&"gamedvr_off".to_string()),
            "waits for the game"
        );
        assert!(
            rig.agent
                .active
                .contains(&"pause_windows_update".to_string()),
            "the game's own tweaks are on now"
        );
        assert_eq!(
            rig.agent
                .sent(|r| matches!(r, Request::ApplyStandingTweak { .. })),
            0
        );

        rig.game_ends();
        assert!(rig.agent.active.contains(&"gamedvr_off".to_string()));
        assert_eq!(rig.c.home_model().note, HomeNote::None);
    }

    #[test]
    fn a_tweak_the_agent_refuses_is_reported_once_and_not_asked_for_again() {
        let mut rig = Rig::new();
        rig.agent.refuse.push("game_mode_on".to_string());
        rig.home(HomeAction::TurnTweaks(true));
        assert_eq!(rig.c.home_model().note, HomeNote::SomeFailed(1));
        let asked = |a: &Agent| {
            a.sent(|r| matches!(r, Request::ApplyStandingTweak { tweak_id } if tweak_id == "game_mode_on"))
        };
        assert_eq!(asked(&rig.agent), 1);
        // More statuses do not bring it back...
        rig.settle(Outbox::new());
        assert_eq!(asked(&rig.agent), 1);
        // ...but the person trying again does.
        rig.agent.refuse.clear();
        rig.home(HomeAction::TurnTweaks(false));
        rig.home(HomeAction::TurnTweaks(true));
        assert_eq!(rig.c.home_model().note, HomeNote::None);
        assert!(rig.agent.active.contains(&"game_mode_on".to_string()));
    }

    #[test]
    fn a_tweak_that_needs_a_restart_says_so_on_the_home_screen() {
        let mut rig = Rig::new();
        rig.agent.restart.push("hags_on".to_string());
        rig.tweaks(TweaksAction::Set {
            id: "gpu-schedule".to_string(),
            on: true,
        });
        rig.home(HomeAction::TurnTweaks(true));
        assert!(rig.agent.active.contains(&"hags_on".to_string()));
        assert_eq!(rig.c.home_model().note, HomeNote::Restart);
    }

    #[test]
    fn a_tweak_that_never_shows_as_applied_is_asked_for_once_not_forever() {
        let mut rig = Rig::new();
        rig.agent.ghost.push("gamedvr_off".to_string());
        // `settle` fails the test if the controller keeps asking.
        rig.home(HomeAction::TurnTweaks(true));
        let asked = rig.agent.sent(
            |r| matches!(r, Request::ApplyStandingTweak { tweak_id } if tweak_id == "gamedvr_off"),
        );
        assert_eq!(asked, 1);
        assert_eq!(rig.c.home_model().power, Power::On);
    }

    #[test]
    fn a_setting_the_pc_already_had_is_neither_a_failure_nor_asked_for_again() {
        let mut rig = Rig::new();
        let mut out = Outbox::new();
        rig.c.on_tweaks(
            TweaksAction::Set {
                id: "game-mode".to_string(),
                on: true,
            },
            &mut out,
        );
        rig.c.on_home(HomeAction::TurnTweaks(true), &mut out);
        // Answer by hand, the way the real agent words it.
        let request = out.pop().unwrap();
        assert_eq!(
            request,
            Request::ApplyStandingTweak {
                tweak_id: "game_mode_on".to_string()
            }
        );
        let reply = Reply {
            request,
            result: Ok(Response::Error(
                "'game_mode_on' was not applied: already equal; nothing to change".to_string(),
            )),
        };
        rig.c.on_reply(&reply, &mut out);
        rig.settle(out);
        let m = rig.c.home_model();
        assert_eq!((m.power, m.note), (Power::On, HomeNote::None));
        assert_eq!(
            rig.agent
                .sent(|r| matches!(r, Request::ApplyStandingTweak { .. })),
            0
        );
    }

    #[test]
    fn if_everything_is_undone_from_outside_the_switch_goes_off_and_stays_off() {
        let mut rig = Rig::new();
        rig.home(HomeAction::TurnTweaks(true));
        assert!(rig.agent.active.contains(&"gamedvr_off".to_string()));
        // "Revert all" from the tray menu, say.
        rig.agent.active.clear();
        let applies = |a: &Agent| a.sent(|r| matches!(r, Request::ApplyStandingTweak { .. }));
        let before = applies(&rig.agent);
        rig.settle(Outbox::new());
        assert_eq!(rig.c.home_model().power, Power::Off);
        assert!(!rig.mem.saved().on);
        assert_eq!(applies(&rig.agent), before, "it does not fight the undo");
        assert!(
            rig.c.home_model().notice.is_some(),
            "the person is told why it is off"
        );
    }

    #[test]
    fn a_game_closing_is_not_mistaken_for_an_undo_from_outside() {
        let mut rig = Rig::new();
        rig.home(HomeAction::TurnTweaks(true));
        rig.game_starts(Game::Fortnite);
        rig.game_ends();
        assert_eq!(rig.c.home_model().power, Power::On);
        assert!(rig.mem.saved().on);
    }

    /// Found in real use: a tweak unticked and ticked again before the agent
    /// had answered the undo stayed off, though it showed as ticked.
    #[test]
    fn a_tweak_unticked_and_ticked_again_before_the_agent_answers_ends_up_on() {
        let mut rig = Rig::new();
        rig.tweaks(TweaksAction::Set {
            id: "mouse".to_string(),
            on: true,
        });
        rig.home(HomeAction::TurnTweaks(true));
        assert!(rig.agent.active.contains(&"mouse_accel_off".to_string()));

        let mut out = Outbox::new();
        rig.c.on_tweaks(
            TweaksAction::Set {
                id: "mouse".to_string(),
                on: false,
            },
            &mut out,
        );
        // The undo is on its way, unanswered, when the tick comes back.
        let mut again = Outbox::new();
        rig.c.on_tweaks(
            TweaksAction::Set {
                id: "mouse".to_string(),
                on: true,
            },
            &mut again,
        );
        out.extend(again);
        rig.settle(out);
        assert!(
            rig.agent.active.contains(&"mouse_accel_off".to_string()),
            "ticked means on: {:?}",
            rig.agent.active
        );
        assert_eq!(rig.c.home_model().note, HomeNote::None);
    }

    #[test]
    fn a_tweak_ticked_and_unticked_again_before_the_agent_answers_ends_up_off() {
        let mut rig = Rig::new();
        rig.home(HomeAction::TurnTweaks(true));
        let mut out = Outbox::new();
        for on in [true, false] {
            let mut step = Outbox::new();
            rig.c.on_tweaks(
                TweaksAction::Set {
                    id: "mouse".to_string(),
                    on,
                },
                &mut step,
            );
            out.extend(step);
        }
        rig.settle(out);
        assert!(!rig.agent.active.contains(&"mouse_accel_off".to_string()));
    }

    // -------------------------------------------------------- first run

    /// A PC set up with the old app: tweaks applied, lists per game, and no
    /// saved switch.
    fn old_setup() -> (Mem, Vec<String>) {
        let mem = Mem::default();
        let lists = |game| Profile {
            game,
            tweak_ids: vec![
                "gamedvr_off".to_string(),
                "pause_windows_update".to_string(),
                "nvidia_valorant_low_latency_mode".to_string(),
            ],
            vibrance_percent: Some(70),
            stretch: Some("1440x1080-stretched".to_string()),
            dev_mode: true,
        };
        *mem.profiles.lock().unwrap() = vec![lists(Game::Fortnite), lists(Game::Valorant)];
        let applied = vec!["gamedvr_off".to_string(), "mouse_accel_off".to_string()];
        (mem, applied)
    }

    fn rig_on_old_setup() -> Rig {
        let (mem, applied) = old_setup();
        let c = Controller::new(Box::new(mem.clone()), Box::new(Launch::default()));
        let mut rig = Rig {
            c,
            agent: Agent {
                profiles: mem.load_profiles(),
                active: applied,
                ..Agent::default()
            },
            mem,
            launch: Launch::default(),
        };
        let mut out = Outbox::new();
        rig.c.on_hw(Some(&pc(GpuVendor::Nvidia)), &mut out);
        rig.c.on_status(Some(&rig.agent.status()), &mut out);
        rig.settle(out);
        rig
    }

    #[test]
    fn opening_the_new_app_on_an_old_setup_changes_nothing() {
        let rig = rig_on_old_setup();
        assert!(
            rig.agent.log.is_empty(),
            "nothing is asked of the agent: {:?}",
            rig.agent.log
        );
        assert_eq!(rig.agent.active.len(), 2, "what was applied stays applied");
        assert_eq!(
            rig.profile(Game::Fortnite).tweak_ids.len(),
            3,
            "the games' lists are untouched"
        );
        assert!(
            rig.mem.load_switch().is_none(),
            "and nothing is saved until the person acts"
        );
    }

    #[test]
    fn what_the_old_setup_had_on_is_carried_over_as_ticks() {
        let rig = rig_on_old_setup();
        let ticked: Vec<String> = rig
            .c
            .tweaks_model()
            .items
            .into_iter()
            .filter(|i| i.on)
            .map(|i| i.id)
            .collect();
        // From what is applied, and from the games' own lists.
        for key in ["recording", "mouse", "updates", "nvidia-extra"] {
            assert!(
                ticked.contains(&key.to_string()),
                "{key} missing from {ticked:?}"
            );
        }
        assert!(
            !ticked.contains(&"game-mode".to_string()),
            "never chosen before, so not ticked"
        );
        assert_eq!(rig.c.home_model().power, Power::Off);
    }

    #[test]
    fn an_old_choice_the_simple_list_no_longer_offers_ticks_its_closest_line() {
        let mut keys = Vec::new();
        // The Ultimate power plan and the whole-profile NVIDIA tweak are not
        // lines of their own any more.
        carry_over(
            &mut keys,
            &[
                "power_plan_current_ultimate".to_string(),
                "nvidia_profile_valorant".to_string(),
            ],
        );
        assert_eq!(
            keys,
            vec!["full-power".to_string(), "nvidia-speed".to_string()]
        );
        // Something with no counterpart ticks nothing.
        let mut none = Vec::new();
        carry_over(&mut none, &["hags_off".to_string(), "made_up".to_string()]);
        assert!(none.is_empty());
    }

    #[test]
    fn the_first_touch_of_the_switch_takes_over_from_the_old_setup() {
        let mut rig = rig_on_old_setup();
        rig.home(HomeAction::TurnTweaks(true));
        assert!(rig.mem.saved().on);
        // The carried-over ticks are what is on; nothing else was added.
        assert!(!rig.agent.active.contains(&"game_mode_on".to_string()));
        assert!(rig.agent.active.contains(&"mouse_accel_off".to_string()));
        // The games' lists are now each game's own, without what stays on.
        let fortnite = rig.profile(Game::Fortnite);
        assert!(fortnite
            .tweak_ids
            .contains(&"pause_windows_update".to_string()));
        assert!(!fortnite
            .tweak_ids
            .iter()
            .any(|id| id == "gamedvr_off" || id.contains("valorant")));
        assert_eq!(
            fortnite.stretch.as_deref(),
            Some("1440x1080-stretched"),
            "its setup is kept"
        );

        rig.home(HomeAction::TurnTweaks(false));
        assert!(
            rig.agent.active.is_empty(),
            "off now undoes the old setup's tweaks too"
        );
    }

    #[test]
    fn ticking_a_tweak_on_an_old_setup_takes_over_but_leaves_the_switch_off() {
        let mut rig = rig_on_old_setup();
        rig.tweaks(TweaksAction::Set {
            id: "game-mode".to_string(),
            on: true,
        });
        let saved = rig.mem.load_switch().expect("saved now");
        assert!(!saved.on);
        assert!(
            rig.agent.log.is_empty(),
            "a tick alone changes nothing on the PC: {:?}",
            rig.agent.log
        );
        assert_eq!(rig.agent.active.len(), 2);
        assert!(saved.keys.contains(&"game-mode".to_string()));
        assert!(
            saved.keys.contains(&"recording".to_string()),
            "the carried-over ticks are saved with it"
        );
    }

    // -------------------------------------------------------- the list

    #[test]
    fn ticking_while_on_applies_at_once_and_unticking_undoes_just_that() {
        let mut rig = Rig::new();
        rig.home(HomeAction::TurnTweaks(true));
        rig.tweaks(TweaksAction::Set {
            id: "mouse".to_string(),
            on: true,
        });
        assert!(rig.agent.active.contains(&"mouse_accel_off".to_string()));
        rig.tweaks(TweaksAction::Set {
            id: "mouse".to_string(),
            on: false,
        });
        assert!(!rig.agent.active.contains(&"mouse_accel_off".to_string()));
        assert!(
            rig.agent.active.contains(&"gamedvr_off".to_string()),
            "the others stay"
        );
    }

    #[test]
    fn ticking_while_off_only_remembers_the_choice() {
        let mut rig = Rig::new();
        rig.tweaks(TweaksAction::Set {
            id: "recording".to_string(),
            on: true,
        });
        assert!(rig.agent.active.is_empty());
        assert_eq!(rig.mem.saved().keys, vec!["recording".to_string()]);
        assert!(
            rig.c
                .tweaks_model()
                .items
                .iter()
                .find(|i| i.id == "recording")
                .unwrap()
                .on
        );
    }

    #[test]
    fn the_list_leaves_out_what_does_not_fit_this_pc() {
        let mut rig = Rig::new();
        assert!(rig
            .c
            .tweaks_model()
            .items
            .iter()
            .any(|i| i.id == "nvidia-speed"));
        let mut out = Outbox::new();
        rig.c.on_hw(Some(&pc(GpuVendor::Amd)), &mut out);
        assert!(!rig
            .c
            .tweaks_model()
            .items
            .iter()
            .any(|i| i.id.starts_with("nvidia")));
    }

    #[test]
    fn use_recommended_and_the_expert_fold() {
        let mut rig = Rig::new();
        rig.tweaks(TweaksAction::Set {
            id: "mouse".to_string(),
            on: true,
        });
        rig.tweaks(TweaksAction::UseRecommended);
        let m = rig.c.tweaks_model();
        for item in &m.items {
            assert_eq!(item.on, !item.expert, "{}", item.name);
        }
        assert!(!m.expert_open);
        rig.tweaks(TweaksAction::ToggleExpert);
        assert!(rig.c.tweaks_model().expert_open);
        rig.tweaks(TweaksAction::Back);
        assert_eq!(*rig.c.screen(), Screen::Home);
    }

    // -------------------------------------------------------- games

    #[test]
    fn a_game_shows_only_if_it_can_be_started_here_and_says_when_it_is_playing() {
        let launch = Launch::default();
        launch.missing.lock().unwrap().push(Game::Valorant);
        let mut rig = Rig::with(Mem::default(), launch);
        let ids: Vec<String> = rig
            .c
            .home_model()
            .games
            .iter()
            .map(|g| g.id.clone())
            .collect();
        assert_eq!(ids, vec!["fortnite".to_string()]);
        assert!(rig.c.home_model().can_add);
        rig.game_starts(Game::Fortnite);
        assert!(rig.c.home_model().games[0].playing);
    }

    #[test]
    fn play_starts_the_game_and_stretches_the_screen_first_when_set() {
        let mut rig = Rig::new();
        rig.home(HomeAction::Play("valorant".to_string()));
        assert_eq!(*rig.launch.started.lock().unwrap(), vec![Game::Valorant]);
        assert_eq!(
            rig.agent
                .sent(|r| matches!(r, Request::ApplyStretch { .. })),
            0
        );

        rig.setup("fortnite", SetupAction::Screen(ScreenMode::Stretched));
        rig.home(HomeAction::Play("fortnite".to_string()));
        assert_eq!(
            rig.agent.sent(|r| *r
                == Request::ApplyStretch {
                    game: Game::Fortnite,
                    preset: "1440x1080-stretched".to_string()
                }),
            1
        );
        assert_eq!(
            *rig.launch.started.lock().unwrap(),
            vec![Game::Valorant, Game::Fortnite]
        );
        assert_eq!(rig.c.home_model().notice, None);
    }

    #[test]
    fn if_the_screen_cannot_stretch_the_game_still_starts_and_the_person_is_told() {
        let mut rig = Rig::new();
        rig.setup("fortnite", SetupAction::Screen(ScreenMode::Stretched));
        rig.agent.stretch_fails = true;
        rig.home(HomeAction::Play("fortnite".to_string()));
        assert_eq!(*rig.launch.started.lock().unwrap(), vec![Game::Fortnite]);
        let notice = rig.c.home_model().notice.expect("a notice");
        crate::testkit::assert_plain(&notice, 80);
    }

    #[test]
    fn with_no_agent_play_still_starts_the_game() {
        let launch = Launch::default();
        let mut c = Controller::new(Box::new(Mem::default()), Box::new(launch.clone()));
        let mut out = Outbox::new();
        c.on_status(None, &mut out);
        c.on_home(HomeAction::Play("fortnite".to_string()), &mut out);
        assert_eq!(*launch.started.lock().unwrap(), vec![Game::Fortnite]);
        assert!(out.is_empty());
    }

    // -------------------------------------------------------- setup

    #[test]
    fn a_games_setup_is_saved_in_its_profile_and_shown_on_its_card() {
        let mut rig = Rig::new();
        let card = |rig: &Rig| {
            rig.c
                .home_model()
                .games
                .iter()
                .find(|g| g.id == "fortnite")
                .unwrap()
                .setup
                .clone()
        };
        assert_eq!(card(&rig), "Normal screen");
        rig.setup("fortnite", SetupAction::Screen(ScreenMode::Stretched));
        assert_eq!(
            rig.profile(Game::Fortnite).stretch.as_deref(),
            Some("1440x1080-stretched")
        );
        rig.setup("fortnite", SetupAction::Size("1280 x 960".to_string()));
        assert_eq!(
            rig.profile(Game::Fortnite).stretch.as_deref(),
            Some("1280x960-stretched")
        );
        assert_eq!(card(&rig), "Stretched 1280 x 960");
        let m = rig.c.setup_model("fortnite").unwrap();
        assert_eq!(m.screen, ScreenMode::Stretched);
        assert_eq!(m.size.as_deref(), Some("1280 x 960"));
        assert!(m.sizes.contains(&"1440 x 1080".to_string()));
        rig.setup("fortnite", SetupAction::Screen(ScreenMode::Normal));
        assert_eq!(rig.profile(Game::Fortnite).stretch, None);
        assert_eq!(card(&rig), "Normal screen");
    }

    #[test]
    fn black_bars_keeps_the_chosen_size_and_only_changes_how_it_is_shown() {
        let mut rig = Rig::new();
        rig.setup("fortnite", SetupAction::Screen(ScreenMode::Stretched));
        rig.setup("fortnite", SetupAction::Size("1280 x 960".to_string()));
        rig.setup("fortnite", SetupAction::Screen(ScreenMode::BlackBars));
        assert_eq!(
            rig.profile(Game::Fortnite).stretch.as_deref(),
            Some("1280x960-blackbars")
        );
        assert_eq!(
            rig.c.setup_model("fortnite").unwrap().screen,
            ScreenMode::BlackBars
        );
        assert_eq!(rig.c.home_model().games[0].setup, "Black bars 1280 x 960");
        rig.setup("fortnite", SetupAction::Size("1440 x 1080".to_string()));
        assert_eq!(
            rig.profile(Game::Fortnite).stretch.as_deref(),
            Some("1440x1080-blackbars"),
            "a new size keeps black bars"
        );
        rig.setup("fortnite", SetupAction::Screen(ScreenMode::Stretched));
        assert_eq!(
            rig.profile(Game::Fortnite).stretch.as_deref(),
            Some("1440x1080-stretched")
        );
    }

    #[test]
    fn black_bars_chosen_first_starts_at_the_usual_size() {
        let mut rig = Rig::new();
        rig.setup("valorant", SetupAction::Screen(ScreenMode::BlackBars));
        assert_eq!(
            rig.profile(Game::Valorant).stretch.as_deref(),
            Some("1440x1080-blackbars")
        );
    }

    fn rig_with_sizes(sizes: Option<Vec<(u32, u32)>>) -> Rig {
        let launch = Launch::default();
        *launch.sizes.lock().unwrap() = sizes;
        Rig::with(Mem::default(), launch)
    }

    #[test]
    fn only_sizes_the_screen_offers_are_shown() {
        let rig = rig_with_sizes(Some(vec![(1280, 960), (1680, 1050), (800, 600)]));
        let m = rig.c.setup_model("fortnite").unwrap();
        assert_eq!(
            m.sizes,
            vec!["1280 x 960".to_string(), "1680 x 1050".to_string()]
        );
        assert!(m.can_stretch);
    }

    #[test]
    fn when_the_screen_cannot_be_asked_every_known_size_is_shown() {
        let rig = rig_with_sizes(None);
        assert_eq!(rig.c.setup_model("fortnite").unwrap().sizes.len(), 7);
    }

    #[test]
    fn stretching_starts_at_a_size_the_screen_offers() {
        let mut rig = rig_with_sizes(Some(vec![(1280, 960), (1024, 768)]));
        rig.setup("fortnite", SetupAction::Screen(ScreenMode::Stretched));
        assert_eq!(
            rig.profile(Game::Fortnite).stretch.as_deref(),
            Some("1280x960-stretched"),
            "1440 x 1080 is not offered here, so the first offered size is used"
        );
        let mut usual = rig_with_sizes(Some(vec![(1280, 960), (1440, 1080)]));
        usual.setup("fortnite", SetupAction::Screen(ScreenMode::Stretched));
        assert_eq!(
            usual.profile(Game::Fortnite).stretch.as_deref(),
            Some("1440x1080-stretched")
        );
    }

    #[test]
    fn a_size_already_chosen_stays_on_the_list_even_if_the_screen_changed() {
        let mut rig = rig_with_sizes(None);
        rig.setup("fortnite", SetupAction::Screen(ScreenMode::Stretched));
        rig.setup("fortnite", SetupAction::Size("1024 x 768".to_string()));
        *rig.launch.sizes.lock().unwrap() = Some(vec![(1280, 960)]);
        rig.c.refresh_screen_sizes();
        let m = rig.c.setup_model("fortnite").unwrap();
        assert_eq!(m.size.as_deref(), Some("1024 x 768"));
        assert!(m.sizes.contains(&"1024 x 768".to_string()), "{:?}", m.sizes);
        assert!(m.sizes.contains(&"1280 x 960".to_string()));
    }

    #[test]
    fn a_screen_that_offers_no_stretch_size_gets_no_stretch_choice() {
        let rig = rig_with_sizes(Some(vec![(1920, 1080), (800, 600)]));
        let m = rig.c.setup_model("fortnite").unwrap();
        assert!(!m.can_stretch);
        assert!(m.sizes.is_empty());
    }

    #[test]
    fn changing_a_games_setup_keeps_the_tweaks_the_switch_gave_it() {
        let mut rig = Rig::new();
        rig.home(HomeAction::TurnTweaks(true));
        let before = rig.profile(Game::Fortnite).tweak_ids;
        assert!(!before.is_empty());
        rig.setup("fortnite", SetupAction::Quiet(true));
        let after = rig.profile(Game::Fortnite);
        assert!(after.dev_mode);
        assert_eq!(after.tweak_ids, before);
    }

    #[test]
    fn colours_and_quiet_mode_reach_the_agent() {
        let mut rig = Rig::new();
        rig.home(HomeAction::Setup("valorant".to_string()));
        rig.setup("valorant", SetupAction::Colour(Colour::Vivid));
        assert_eq!(
            rig.agent.sent(|r| *r
                == Request::SetVibrance {
                    game: Game::Valorant,
                    percent: 75
                }),
            1
        );
        assert_eq!(
            rig.c.setup_model("valorant").unwrap().colour,
            Some(Colour::Vivid)
        );
        rig.setup("valorant", SetupAction::Quiet(true));
        assert!(rig.c.setup_model("valorant").unwrap().quiet);
        // Quiet mode only does anything when it is switched on as a whole.
        assert_eq!(
            rig.agent
                .sent(|r| matches!(r, Request::SetDevMode(cfg) if cfg.enabled)),
            1
        );
        rig.setup("valorant", SetupAction::Back);
        assert_eq!(*rig.c.screen(), Screen::Home);
    }

    #[test]
    fn a_game_that_is_not_one_of_ours_has_no_setup() {
        let rig = Rig::new();
        assert!(rig.c.setup_model("nope").is_none());
    }

    // -------------------------------------------------------- more

    #[test]
    fn undo_everything_turns_the_switch_off_and_tells_the_agent_to_undo_all() {
        let mut rig = Rig::new();
        rig.home(HomeAction::TurnTweaks(true));
        assert!(rig.c.more_model().changes > 0);
        rig.more(MoreAction::ArmUndo);
        assert!(rig.c.more_model().undo_armed);
        rig.more(MoreAction::CancelUndo);
        assert_eq!(rig.agent.sent(|r| *r == Request::RevertAll), 0);
        rig.more(MoreAction::ArmUndo);
        rig.more(MoreAction::UndoEverything);
        assert_eq!(rig.agent.sent(|r| *r == Request::RevertAll), 1);
        assert!(rig.agent.active.is_empty());
        assert_eq!(rig.c.home_model().power, Power::Off);
        assert!(!rig.mem.saved().on, "it must not switch itself back on");
        assert_eq!(rig.c.more_model().changes, 0);
        assert!(!rig.c.more_model().undo_armed);
    }

    #[test]
    fn the_links_move_between_screens_and_tools_is_a_place_of_its_own() {
        let mut rig = Rig::new();
        rig.home(HomeAction::ChooseTweaks);
        assert_eq!(*rig.c.screen(), Screen::Tweaks);
        rig.tweaks(TweaksAction::Back);
        rig.home(HomeAction::Setup("valorant".to_string()));
        assert_eq!(*rig.c.screen(), Screen::Setup("valorant".to_string()));
        rig.setup("valorant", SetupAction::Back);
        rig.home(HomeAction::More);
        assert_eq!(*rig.c.screen(), Screen::More);
        assert!(!rig.c.tools());
        rig.more(MoreAction::Tools);
        assert!(rig.c.tools());
        rig.c.leave_tools();
        assert!(!rig.c.tools());
        rig.more(MoreAction::Back);
        assert_eq!(*rig.c.screen(), Screen::Home);
    }

    // ----------------------------------------------------------- added games

    const ROCKET: &str = r"D:\Games\Rocket\rocket.exe";

    fn added(n: u8) -> Game {
        Game::Custom(p0und_core::game::CustomId::new(n).unwrap())
    }

    fn tiles(rig: &Rig) -> Vec<(String, String)> {
        rig.c
            .home_model()
            .games
            .iter()
            .map(|g| (g.id.clone(), g.name.clone()))
            .collect()
    }

    #[test]
    fn adding_a_game_goes_from_a_picked_file_to_a_card() {
        let mut rig = Rig::new();
        assert!(rig.c.home_model().can_add);
        rig.home(HomeAction::AddGame);
        assert_eq!(*rig.c.screen(), Screen::Add);
        let m = rig.c.add_model();
        assert_eq!(
            (m.path.clone(), m.name.as_str(), m.problem.clone()),
            (None, "", None)
        );

        // Closing the file window without picking changes nothing.
        rig.add(AddAction::ChooseFile);
        assert_eq!(rig.c.add_model().path, None);

        *rig.launch.picked.lock().unwrap() = Some(ROCKET.to_string());
        rig.add(AddAction::ChooseFile);
        let m = rig.c.add_model();
        assert_eq!(m.path.as_deref(), Some(ROCKET));
        assert_eq!(m.name, "rocket", "the file's name is offered as the name");
        assert_eq!(m.problem, None);

        rig.add(AddAction::Name("Rocket League".to_string()));
        rig.add(AddAction::Add);
        assert_eq!(
            rig.agent.sent(|r| matches!(r, Request::AddGame { name, path } if name == "Rocket League" && path == ROCKET)),
            1
        );
        assert_eq!(*rig.c.screen(), Screen::Home);
        assert_eq!(
            tiles(&rig),
            vec![
                ("fortnite".to_string(), "FORTNITE".to_string()),
                ("valorant".to_string(), "VALORANT".to_string()),
                ("custom-1".to_string(), "ROCKET LEAGUE".to_string()),
            ]
        );
        // The part that starts games knows where the program is.
        let told = rig.launch.games.lock().unwrap().clone();
        assert_eq!(told.len(), 1);
        assert_eq!(told[0].path, ROCKET);

        // The next visit to the screen starts empty.
        rig.home(HomeAction::AddGame);
        assert_eq!(rig.c.add_model().path, None);
        assert_eq!(rig.c.add_model().name, "");
    }

    #[test]
    fn a_file_that_cannot_be_a_game_is_said_plainly_and_never_sent() {
        let mut rig = Rig::new();
        rig.home(HomeAction::AddGame);
        *rig.launch.picked.lock().unwrap() = Some(r"C:\Windows\explorer.exe".to_string());
        rig.add(AddAction::ChooseFile);
        let m = rig.c.add_model();
        assert_eq!(
            m.problem.as_deref(),
            Some("That is part of Windows, not a game.")
        );
        crate::testkit::assert_plain(m.problem.as_deref().unwrap(), 80);
        rig.add(AddAction::Add);
        assert_eq!(rig.agent.sent(|r| matches!(r, Request::AddGame { .. })), 0);
        assert_eq!(*rig.c.screen(), Screen::Add);

        // A good file clears the problem.
        *rig.launch.picked.lock().unwrap() = Some(ROCKET.to_string());
        rig.add(AddAction::ChooseFile);
        assert_eq!(rig.c.add_model().problem, None);

        // The same game twice is caught before it is sent.
        rig.add(AddAction::Add);
        assert_eq!(tiles(&rig).len(), 3);
        rig.home(HomeAction::AddGame);
        *rig.launch.picked.lock().unwrap() = Some(r"E:\Copy\ROCKET.exe".to_string());
        rig.add(AddAction::ChooseFile);
        assert_eq!(
            rig.c.add_model().problem.as_deref(),
            Some("That game was added already.")
        );
        rig.add(AddAction::Add);
        assert_eq!(rig.agent.sent(|r| matches!(r, Request::AddGame { .. })), 1);
    }

    #[test]
    fn a_name_is_needed_and_what_the_agent_refuses_is_shown() {
        let mut rig = Rig::new();
        rig.home(HomeAction::AddGame);
        *rig.launch.picked.lock().unwrap() = Some(ROCKET.to_string());
        rig.add(AddAction::ChooseFile);
        rig.add(AddAction::Name("   ".to_string()));
        rig.add(AddAction::Add);
        assert_eq!(rig.agent.sent(|r| matches!(r, Request::AddGame { .. })), 0);
        assert_eq!(
            rig.c.add_model().problem.as_deref(),
            Some("Give the game a name.")
        );

        rig.agent.refuse_add =
            Some("invalid request: 32 games is the most. Remove one first.".to_string());
        rig.add(AddAction::Name("Rocket".to_string()));
        assert_eq!(rig.c.add_model().problem, None, "typing clears the problem");
        rig.add(AddAction::Add);
        assert_eq!(*rig.c.screen(), Screen::Add);
        assert_eq!(
            rig.c.add_model().problem.as_deref(),
            Some("32 games is the most. Remove one first.")
        );
        assert_eq!(tiles(&rig).len(), 2);

        rig.add(AddAction::Back);
        assert_eq!(*rig.c.screen(), Screen::Home);
    }

    #[test]
    fn games_cannot_be_added_while_the_helper_is_not_running() {
        let mut c = Controller::new(Box::new(Mem::default()), Box::new(Launch::default()));
        let mut out = Outbox::new();
        c.on_status(None, &mut out);
        assert!(!c.home_model().can_add);
        // An older helper does not know how.
        let old = StatusInfo {
            agent_version: "0.1.0".to_string(),
            ..Agent::default().status()
        };
        c.on_status(Some(&old), &mut out);
        assert!(!c.home_model().can_add);
    }

    #[test]
    fn an_added_game_gets_the_switch_and_plays_like_the_others() {
        let mut rig = Rig::new();
        rig.add_game("Rocket", ROCKET);
        let rocket = added(1);
        rig.home(HomeAction::TurnTweaks(true));
        let ids = rig.profile(rocket).tweak_ids;
        assert!(!ids.is_empty(), "the in-game tweaks are in its list");
        assert!(
            !ids.iter()
                .any(|id| id.contains("fortnite") || id.contains("valorant")),
            "{ids:?}"
        );

        rig.home(HomeAction::Play("custom-1".to_string()));
        assert_eq!(*rig.launch.started.lock().unwrap(), vec![rocket]);
        assert_eq!(
            rig.agent
                .sent(|r| matches!(r, Request::ApplyStretch { .. })),
            0
        );

        // With a stretched screen chosen, the screen is asked for first.
        rig.home(HomeAction::Setup("custom-1".to_string()));
        let m = rig.c.setup_model("custom-1").unwrap();
        assert_eq!(m.name, "ROCKET");
        assert!(m.removable);
        assert!(!rig.c.setup_model("fortnite").unwrap().removable);
        rig.setup("custom-1", SetupAction::Screen(ScreenMode::Stretched));
        rig.setup("custom-1", SetupAction::Back);
        rig.home(HomeAction::Play("custom-1".to_string()));
        assert_eq!(
            rig.agent
                .sent(|r| matches!(r, Request::ApplyStretch { game, .. } if *game == rocket)),
            1
        );
        assert_eq!(*rig.launch.started.lock().unwrap(), vec![rocket, rocket]);

        rig.game_starts(rocket);
        assert!(rig.c.home_model().games[2].playing);
    }

    #[test]
    fn a_program_that_has_gone_is_said_in_plain_words() {
        let mut rig = Rig::new();
        rig.add_game("Rocket", ROCKET);
        rig.launch.missing.lock().unwrap().push(added(1));
        // Its card stays: only starting it can fail.
        assert_eq!(tiles(&rig).len(), 3);
        rig.home(HomeAction::Play("custom-1".to_string()));
        let notice = rig.c.home_model().notice.unwrap();
        assert!(notice.contains("program"), "{notice}");
        crate::testkit::assert_plain(&notice, 80);
    }

    #[test]
    fn removing_a_game_takes_its_card_away_even_while_it_is_open() {
        let mut rig = Rig::new();
        rig.add_game("Rocket", ROCKET);
        let rocket = added(1);
        rig.game_starts(rocket);
        rig.home(HomeAction::Setup("custom-1".to_string()));
        rig.setup("custom-1", SetupAction::Remove);
        assert_eq!(
            rig.agent
                .sent(|r| matches!(r, Request::RemoveGame { game } if *game == rocket)),
            1
        );
        assert_eq!(tiles(&rig).len(), 2);
        assert_eq!(*rig.c.screen(), Screen::Home);
        assert!(rig.c.setup_model("custom-1").is_none());
        assert!(rig.launch.games.lock().unwrap().is_empty());
        assert_eq!(rig.c.home_model().notice, None);

        // A built-in game cannot be removed.
        rig.setup("fortnite", SetupAction::Remove);
        assert_eq!(
            rig.agent.sent(|r| matches!(r, Request::RemoveGame { .. })),
            1
        );
    }

    #[test]
    fn what_the_agent_says_reaches_the_screen_only_in_plain_words() {
        let mut rig = Rig::new();
        rig.add_game("Rocket", ROCKET);
        rig.agent.refuse_remove =
            Some("the screen could not be put back: 2 change(s) could not be undone".to_string());
        rig.home(HomeAction::Setup("custom-1".to_string()));
        rig.setup("custom-1", SetupAction::Remove);
        assert_eq!(tiles(&rig).len(), 3, "still there");
        let notice = rig.c.home_model().notice.unwrap();
        assert_eq!(notice, "That game could not be removed. Try again.");

        rig.agent.refuse_add =
            Some("could not save the list of games: Access is denied. (os error 5)".to_string());
        *rig.launch.picked.lock().unwrap() = Some(r"D:\Games\Chess\chess.exe".to_string());
        rig.home(HomeAction::AddGame);
        rig.add(AddAction::ChooseFile);
        rig.add(AddAction::Add);
        assert_eq!(
            rig.c.add_model().problem.as_deref(),
            Some("That game could not be added. Try again.")
        );
    }

    #[test]
    fn a_list_that_did_not_reach_the_agent_is_sent_again() {
        let mut rig = Rig::new();
        let mut out = Outbox::new();
        rig.c.on_home(HomeAction::TurnTweaks(true), &mut out);
        assert!(out.iter().any(|r| matches!(r, Request::SetProfile(_))));
        // The games' lists get no answer in time; everything else does.
        let mut next = Outbox::new();
        for request in out.drain(..) {
            let result = if matches!(request, Request::SetProfile(_)) {
                Err(crate::client::ClientError::Timeout)
            } else {
                Ok(rig.agent.answer(&request))
            };
            rig.c.on_reply(&Reply { request, result }, &mut next);
        }
        assert!(rig.profile(Game::Fortnite).tweak_ids.is_empty());
        rig.settle(next);
        assert!(
            !rig.profile(Game::Fortnite).tweak_ids.is_empty(),
            "asked again once the agent answers"
        );
        assert!(!rig.profile(Game::Valorant).tweak_ids.is_empty());
        assert_eq!(rig.c.home_model().power, Power::On);
    }

    #[test]
    fn the_screen_is_not_stretched_for_a_game_that_cannot_be_started() {
        let mut rig = Rig::new();
        rig.setup("fortnite", SetupAction::Screen(ScreenMode::Stretched));
        // Its shortcut was deleted while the app was open.
        rig.launch.missing.lock().unwrap().push(Game::Fortnite);
        rig.home(HomeAction::Play("fortnite".to_string()));
        assert_eq!(
            rig.agent
                .sent(|r| matches!(r, Request::ApplyStretch { .. })),
            0
        );
        assert!(rig.launch.started.lock().unwrap().is_empty());
        assert_eq!(rig.c.home_model().notice.as_deref(), Some(START_FAILED));
    }

    #[test]
    fn going_back_to_a_normal_screen_also_puts_a_waiting_stretch_back() {
        let mut rig = Rig::new();
        rig.setup("fortnite", SetupAction::Screen(ScreenMode::Stretched));
        // The screen is already stretched, waiting for the game.
        let waiting = StatusInfo {
            armed_stretch: Some(Game::Fortnite),
            ..rig.agent.status()
        };
        let mut out = Outbox::new();
        rig.c.on_status(Some(&waiting), &mut out);
        rig.c.on_setup(
            "fortnite",
            SetupAction::Screen(ScreenMode::Normal),
            &mut out,
        );
        assert!(
            out.contains(&Request::RestoreNative {
                game: Game::Fortnite
            }),
            "{out:?}"
        );
        // Not when nothing is waiting, and not for another game's stretch.
        let mut out = Outbox::new();
        rig.c.on_setup(
            "valorant",
            SetupAction::Screen(ScreenMode::Normal),
            &mut out,
        );
        assert!(
            !out.iter()
                .any(|r| matches!(r, Request::RestoreNative { .. })),
            "{out:?}"
        );
    }

    #[test]
    fn an_added_games_saved_setup_is_there_when_the_app_opens() {
        let mem = Mem::default();
        mem.profiles.lock().unwrap().push(Profile {
            stretch: Some("1440x1080-stretched".to_string()),
            dev_mode: true,
            ..Profile::new(added(1))
        });
        let mut rig = Rig::with(mem, Launch::default());
        assert_eq!(tiles(&rig).len(), 2, "the agent has not listed it yet");
        rig.agent.added.add("Rocket", ROCKET).unwrap();
        rig.settle(Outbox::new());
        assert_eq!(tiles(&rig).len(), 3);
        let m = rig.c.setup_model("custom-1").unwrap();
        assert_eq!(m.screen, ScreenMode::Stretched);
        assert!(m.quiet);
        // Coming back from the expert tools keeps it.
        rig.more(MoreAction::Tools);
        rig.c.leave_tools();
        assert_eq!(
            rig.c.setup_model("custom-1").unwrap().screen,
            ScreenMode::Stretched
        );
    }

    // ------------------------------------------- the order things arrive in

    fn tick(id: &str, on: bool) -> TweaksAction {
        TweaksAction::Set {
            id: id.to_string(),
            on,
        }
    }

    /// A PC with the switch on and two expert lines ticked: one that fits
    /// any PC (mouse) and one that needs the right graphics card (overlays).
    fn managed_pc() -> Rig {
        let mut rig = Rig::new();
        rig.tweaks(tick("mouse", true));
        rig.tweaks(tick("overlays", true));
        rig.home(HomeAction::TurnTweaks(true));
        for id in ["mouse_accel_off", "mpo_off"] {
            assert!(rig.agent.active.contains(&id.to_string()), "{id}");
        }
        // What the agent holds is what is on disk when the app opens again.
        *rig.mem.profiles.lock().unwrap() = rig.agent.profiles.clone();
        rig
    }

    /// The app opened again on `rig`'s PC: same saved files, nothing heard
    /// from the agent or about the hardware yet.
    fn opened_again(rig: &Rig) -> Controller {
        Controller::new(Box::new(rig.mem.clone()), Box::new(rig.launch.clone()))
    }

    #[test]
    fn opening_the_app_undoes_nothing_while_the_pc_is_still_being_looked_at() {
        let rig = managed_pc();
        let mut c = opened_again(&rig);
        let mut out = Outbox::new();
        // The agent answers long before the hardware is known.
        c.on_status(Some(&rig.agent.status()), &mut out);
        c.on_status(Some(&rig.agent.status()), &mut out);
        assert!(out.is_empty(), "sent before the PC was known: {out:?}");
        let m = c.home_model();
        assert_eq!(m.power, Power::Changing(true), "the switch waits");
        // It cannot be flipped or re-picked on half the facts either.
        c.on_home(HomeAction::TurnTweaks(false), &mut out);
        c.on_tweaks(TweaksAction::UseRecommended, &mut out);
        assert!(out.is_empty(), "{out:?}");
        assert!(rig.mem.saved().on);
        assert!(rig.mem.saved().keys.contains(&"overlays".to_string()));

        c.on_hw(Some(&pc(GpuVendor::Nvidia)), &mut out);
        assert!(out.is_empty(), "everything is already as wanted: {out:?}");
        assert_eq!(c.home_model().power, Power::On);
    }

    #[test]
    fn a_pc_that_cannot_be_looked_at_keeps_what_needs_looking() {
        let rig = managed_pc();
        let mut c = opened_again(&rig);
        let mut out = Outbox::new();
        c.on_status(Some(&rig.agent.status()), &mut out);
        // Looking at the hardware failed.
        c.on_hw(None, &mut out);
        assert!(
            !out.iter().any(|r| matches!(
                r,
                Request::RevertStandingTweak { tweak_id } if tweak_id == "mpo_off"
            )),
            "undone only because the PC could not be looked at: {out:?}"
        );
        assert!(
            !out.iter()
                .any(|r| matches!(r, Request::RevertStandingTweak { .. })),
            "{out:?}"
        );
        assert_eq!(c.home_model().power, Power::On);

        // Unticking a line that fits any PC is still carried out.
        let mut out = Outbox::new();
        c.on_tweaks(tick("mouse", false), &mut out);
        assert!(
            out.contains(&Request::RevertStandingTweak {
                tweak_id: "mouse_accel_off".to_string()
            }),
            "{out:?}"
        );
    }

    #[test]
    fn nothing_is_asked_while_the_helper_is_still_looking_at_the_pc() {
        let mut rig = Rig::new();
        rig.tweaks(tick("mouse", true));
        let mut c = opened_again(&rig);
        let mut out = Outbox::new();
        c.on_hw(Some(&pc(GpuVendor::Nvidia)), &mut out);
        // The helper has just started and does not know the PC yet.
        let starting = StatusInfo {
            hardware_ready: false,
            hardware_error: None,
            ..rig.agent.status()
        };
        c.on_status(Some(&starting), &mut out);
        c.on_home(HomeAction::TurnTweaks(true), &mut out);
        assert!(out.is_empty(), "{out:?}");
        assert_eq!(c.home_model().power, Power::Changing(false));

        c.on_status(Some(&rig.agent.status()), &mut out);
        assert_eq!(c.home_model().power, Power::Off);
        c.on_home(HomeAction::TurnTweaks(true), &mut out);
        assert!(
            out.contains(&Request::ApplyStandingTweak {
                tweak_id: "mouse_accel_off".to_string()
            }),
            "{out:?}"
        );

        // A helper that could not look at the PC at all still takes requests.
        let mut c = opened_again(&rig);
        let mut out = Outbox::new();
        c.on_hw(Some(&pc(GpuVendor::Nvidia)), &mut out);
        let blind = StatusInfo {
            hardware_ready: false,
            hardware_error: Some("no answer".to_string()),
            ..rig.agent.status()
        };
        c.on_status(Some(&blind), &mut out);
        assert!(
            out.contains(&Request::ApplyStandingTweak {
                tweak_id: "mouse_accel_off".to_string()
            }),
            "{out:?}"
        );
    }

    #[test]
    fn an_old_report_between_an_untick_and_its_answer_is_not_an_outside_undo() {
        let mut rig = managed_pc();
        // Asked for before the untick, answered after it.
        let old_report = rig.agent.status();
        let mut untick = Outbox::new();
        rig.c.on_tweaks(tick("mouse", false), &mut untick);
        let mut retick = Outbox::new();
        rig.c.on_tweaks(tick("mouse", true), &mut retick);
        rig.c.on_status(Some(&old_report), &mut retick);
        untick.extend(retick);
        rig.settle(untick);

        assert!(rig.mem.saved().on, "the switch stays on");
        assert_eq!(rig.c.home_model().notice, None);
        assert_eq!(rig.c.home_model().power, Power::On);
        assert!(rig.agent.active.contains(&"mouse_accel_off".to_string()));
        assert!(rig.agent.active.contains(&"mpo_off".to_string()));
    }

    // ------------------------------------------------------- small things

    #[test]
    fn switching_off_during_a_game_says_the_rest_stops_after_it() {
        let mut rig = managed_pc();
        rig.game_starts(Game::Fortnite);
        rig.home(HomeAction::TurnTweaks(false));
        let m = rig.c.home_model();
        assert_eq!((m.power, m.note), (Power::Off, HomeNote::AfterGame));
        assert!(rig.agent.active.contains(&"mouse_accel_off".to_string()));
        rig.game_ends();
        let m = rig.c.home_model();
        assert_eq!((m.power, m.note), (Power::Off, HomeNote::None));
        assert!(!rig.agent.active.contains(&"mouse_accel_off".to_string()));
    }

    #[test]
    fn on_with_nothing_picked_says_so() {
        let mem = Mem::default();
        *mem.switch.lock().unwrap() = Some(SwitchConfig {
            on: true,
            managing: true,
            ..SwitchConfig::default()
        });
        let rig = Rig::with(mem, Launch::default());
        let m = rig.c.home_model();
        assert_eq!((m.power, m.note), (Power::On, HomeNote::NothingPicked));
    }

    #[test]
    fn the_more_screen_knows_when_the_helper_is_not_running() {
        let mut c = Controller::new(Box::new(Mem::default()), Box::new(Launch::default()));
        let mut out = Outbox::new();
        c.on_status(None, &mut out);
        assert!(c.more_model().offline);
        let rig = Rig::new();
        assert!(!rig.c.more_model().offline);
    }

    #[test]
    fn another_file_brings_its_own_name_unless_one_was_typed() {
        let mut rig = Rig::new();
        rig.home(HomeAction::AddGame);
        *rig.launch.picked.lock().unwrap() = Some(ROCKET.to_string());
        rig.add(AddAction::ChooseFile);
        assert_eq!(rig.c.add_model().name, "rocket");
        *rig.launch.picked.lock().unwrap() = Some(r"D:\Games\Chess\chess.exe".to_string());
        rig.add(AddAction::ChooseFile);
        assert_eq!(rig.c.add_model().name, "chess");
        // A typed name is the person's own and stays.
        rig.add(AddAction::Name("My game".to_string()));
        *rig.launch.picked.lock().unwrap() = Some(ROCKET.to_string());
        rig.add(AddAction::ChooseFile);
        assert_eq!(rig.c.add_model().name, "My game");
    }

    #[test]
    fn pressing_add_twice_adds_once() {
        let mut rig = Rig::new();
        rig.home(HomeAction::AddGame);
        *rig.launch.picked.lock().unwrap() = Some(ROCKET.to_string());
        rig.add(AddAction::ChooseFile);
        let mut out = Outbox::new();
        rig.c.on_add(AddAction::Add, &mut out);
        rig.c.on_add(AddAction::Add, &mut out);
        assert_eq!(out.len(), 1, "{out:?}");
        rig.settle(out);
        assert_eq!(tiles(&rig).len(), 3);
        // A refusal lets the person try again.
        rig.agent.refuse_add = Some("no".to_string());
        rig.home(HomeAction::AddGame);
        *rig.launch.picked.lock().unwrap() = Some(r"D:\Games\Chess\chess.exe".to_string());
        rig.add(AddAction::ChooseFile);
        rig.add(AddAction::Add);
        rig.agent.refuse_add = None;
        rig.add(AddAction::Add);
        assert_eq!(tiles(&rig).len(), 4);
    }

    #[test]
    fn an_answer_that_comes_late_does_not_pull_the_person_off_their_screen() {
        let mut rig = Rig::new();
        rig.home(HomeAction::AddGame);
        *rig.launch.picked.lock().unwrap() = Some(ROCKET.to_string());
        rig.add(AddAction::ChooseFile);
        let mut pending = Outbox::new();
        rig.c.on_add(AddAction::Add, &mut pending);
        // Meanwhile the person has gone somewhere else.
        let mut other = Outbox::new();
        rig.c.on_add(AddAction::Back, &mut other);
        rig.c.on_home(HomeAction::More, &mut other);
        pending.extend(other);
        rig.settle(pending);
        assert_eq!(*rig.c.screen(), Screen::More);
        assert_eq!(tiles(&rig).len(), 3, "the game was added all the same");

        // The same for removing: asked from SETUP, answered on another screen.
        rig.more(MoreAction::Back);
        rig.home(HomeAction::Setup("custom-1".to_string()));
        let mut pending = Outbox::new();
        rig.c
            .on_setup("custom-1", SetupAction::Remove, &mut pending);
        let mut other = Outbox::new();
        rig.c.on_setup("custom-1", SetupAction::Back, &mut other);
        rig.c.on_home(HomeAction::ChooseTweaks, &mut other);
        pending.extend(other);
        rig.settle(pending);
        assert_eq!(*rig.c.screen(), Screen::Tweaks);
        assert_eq!(tiles(&rig).len(), 2);
    }

    #[test]
    fn play_on_a_second_game_waits_for_the_first() {
        let mut rig = Rig::new();
        rig.setup("fortnite", SetupAction::Screen(ScreenMode::Stretched));
        rig.setup("valorant", SetupAction::Screen(ScreenMode::Stretched));
        let mut out = Outbox::new();
        rig.c
            .on_home(HomeAction::Play("fortnite".to_string()), &mut out);
        rig.c
            .on_home(HomeAction::Play("valorant".to_string()), &mut out);
        assert_eq!(
            out.iter()
                .filter(|r| matches!(r, Request::ApplyStretch { .. }))
                .count(),
            1,
            "{out:?}"
        );
        rig.settle(out);
        assert_eq!(*rig.launch.started.lock().unwrap(), vec![Game::Fortnite]);
    }

    #[test]
    fn a_stretch_that_got_no_answer_is_said_and_the_game_still_starts() {
        let mut rig = Rig::new();
        rig.setup("fortnite", SetupAction::Screen(ScreenMode::Stretched));
        let mut out = Outbox::new();
        rig.c
            .on_home(HomeAction::Play("fortnite".to_string()), &mut out);
        let request = out.pop().unwrap();
        assert!(matches!(request, Request::ApplyStretch { .. }));
        let mut next = Outbox::new();
        rig.c.on_reply(
            &Reply {
                request,
                result: Err(crate::client::ClientError::Timeout),
            },
            &mut next,
        );
        assert_eq!(*rig.launch.started.lock().unwrap(), vec![Game::Fortnite]);
        assert_eq!(rig.c.home_model().notice.as_deref(), Some(STRETCH_FAILED));
    }

    #[test]
    fn opening_setup_looks_at_the_screen_again() {
        let mut rig = Rig::new();
        assert_eq!(rig.c.setup_model("fortnite").unwrap().sizes.len(), 7);
        // Another monitor was plugged in while the app was open.
        *rig.launch.sizes.lock().unwrap() = Some(vec![(1280, 960)]);
        rig.home(HomeAction::Setup("fortnite".to_string()));
        assert_eq!(
            rig.c.setup_model("fortnite").unwrap().sizes,
            vec!["1280 x 960".to_string()]
        );
    }

    #[test]
    fn a_new_game_does_not_inherit_the_trouble_of_the_one_before_it() {
        let mut rig = Rig::new();
        rig.home(HomeAction::TurnTweaks(true));
        rig.agent.refuse_profile.push(added(1));
        rig.add_game("Rocket", ROCKET);
        assert!(rig.profile(added(1)).tweak_ids.is_empty(), "refused");
        rig.home(HomeAction::Setup("custom-1".to_string()));
        rig.setup("custom-1", SetupAction::Remove);
        assert_eq!(tiles(&rig).len(), 2);

        rig.agent.refuse_profile.clear();
        rig.add_game("Chess", r"D:\Games\Chess\chess.exe");
        assert_eq!(tiles(&rig)[2].0, "custom-1");
        assert!(
            !rig.profile(added(1)).tweak_ids.is_empty(),
            "the new game under the old number gets its list"
        );
    }

    #[test]
    fn a_tweak_waiting_for_a_loading_game_is_not_asked_for_in_a_loop() {
        let mut rig = Rig::new();
        rig.home(HomeAction::TurnTweaks(true));
        let asked = |rig: &Rig| {
            rig.agent.sent(|r| {
                matches!(r, Request::ApplyStandingTweak { tweak_id } if tweak_id == "mouse_accel_off")
            })
        };
        // A game has been started but does not count as open yet.
        rig.agent.loading = Some(Game::Fortnite);
        rig.tweaks(tick("mouse", true));
        assert_eq!(asked(&rig), 1, "asked once, then it waits");
        rig.settle(Outbox::new());
        assert_eq!(asked(&rig), 1);
        // The regular look every few seconds tries again.
        rig.c.on_poll();
        rig.settle(Outbox::new());
        assert_eq!(asked(&rig), 2);
        // Once the way is clear it goes through.
        rig.agent.loading = None;
        rig.c.on_poll();
        rig.settle(Outbox::new());
        assert!(rig.agent.active.contains(&"mouse_accel_off".to_string()));
        assert_eq!(rig.c.home_model().note, HomeNote::None);
    }

    #[test]
    fn one_unreadable_setup_file_does_not_take_the_other_game_with_it() {
        let dir = std::env::temp_dir().join(format!("p0und-ui-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let profiles = p0und_core::session::profiles_dir(&dir);
        let good = Profile {
            stretch: Some("1440x1080-stretched".to_string()),
            ..Profile::new(Game::Fortnite)
        };
        good.save(&profiles).unwrap();
        std::fs::write(profiles.join("valorant.toml"), "this is not a profile").unwrap();
        let loaded = DiskStore::new(dir.clone()).load_profiles();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(loaded, vec![good]);
    }

    #[test]
    fn adding_while_a_game_is_open_says_to_close_it_first() {
        let mut rig = Rig::new();
        rig.game_starts(Game::Fortnite);
        rig.add_game("Rocket", ROCKET);
        assert_eq!(*rig.c.screen(), Screen::Add);
        let problem = rig.c.add_model().problem.unwrap();
        assert_eq!(problem, "Close your game first, then add the new one.");
        crate::testkit::assert_plain(&problem, 80);
        rig.game_ends();
        rig.add(AddAction::Add);
        assert_eq!(tiles(&rig).len(), 3);
    }
}
