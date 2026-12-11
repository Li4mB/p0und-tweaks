//! The Games page: per game a vibrance slider, a stretch choice and the
//! list of setting presets with freshness badges.
//!
//! [`GamesVm`] holds every decision (what request each interaction makes,
//! how previews are throttled, what the badges say) and is tested without a
//! window; [`GamesPage`] only draws it.
//!
//! Requests this page can make: `PreviewVibrance` while a slider is dragged
//! (at most one per [`PREVIEW_INTERVAL_MS`] of VM time, the latest value
//! wins), one `SetVibrance` when the slider is released and one
//! `ApplyStretch` when a stretch option is chosen. Nothing else, for either
//! game.

use std::sync::mpsc::{self, Receiver};

use eframe::egui::{self, Color32, RichText};
use p0und_core::game::Game;
use p0und_core::ipc::{Request, Response};
use p0und_core::presets::{self, Freshness, GamePreset};
use p0und_core::session::Profile;
use p0und_core::stretch::{StretchChoice, StretchKind, PRESETS};
use p0und_core::vibrance::VibranceSaved;

use super::{Outbox, PageView, Shared};
use crate::client::{ClientError, Reply};
pub use crate::vm::LoadState;
use crate::vm::{clean_message, error_text};

/// Shortest gap between two `PreviewVibrance` requests, in milliseconds of
/// the time the caller passes in.
pub const PREVIEW_INTERVAL_MS: u64 = 50;
/// The driver's neutral vibrance (NVIDIA Control Panel's 50 %).
pub const DEFAULT_PERCENT: u8 = 50;

const GAMES: [Game; 2] = [Game::Fortnite, Game::Valorant];

const FORTNITE_METHOD: &str = "Fortnite: applies a temporary desktop mode while the game runs and restores native afterwards. Nothing is written to the registry and your side monitors keep their positions.";
const VALORANT_METHOD: &str = "Valorant: supported method: desktop resolution + GPU scaling + in-game Fill aspect. Set the in-game aspect to Fill yourself; this app cannot change it.";
const TRUE_STRETCH_NOTE: &str = "True stretch (turning off or cloning monitors to force a stretched picture): not implemented; may break or be patched; not offered.";
const EYE_CHECK_NOTICE: &str = "Check by eye the first time. A stretched picture only works if the NVIDIA driver scales it to the whole screen, and the Windows-level scaling setting is ignored on NVIDIA cards. After choosing a stretched mode, look at the screen: stretch only works if the picture really fills the screen. If it does not, choose Black bars or pick another size.";
const VALORANT_NO_PRESETS: &str = "Valorant has no file-editable presets. Its in-game options such as Reflex are not stored in a settings file this app can safely edit, so change them in Valorant's own settings menu.";
const OFFLINE_NOTE: &str =
    "The p0und agent is not running, so changes cannot be sent. Start the agent and try again.";

/// What the user did on the page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Interaction {
    /// The slider moved while held (or by a click or key). Any integer is
    /// accepted and clamped to 0..=100.
    VibranceDrag { game: Game, percent: i32 },
    /// The slider was let go.
    VibranceRelease { game: Game, percent: i32 },
    /// A stretch size and fill mode was picked.
    ChooseStretch { game: Game, choice: StretchChoice },
    /// "Back to native": switch the stretched mode off now.
    RestoreNative { game: Game },
    /// "I checked": the stretched picture fills the screen. Sends nothing.
    AcknowledgeEyeCheck,
}

/// How loudly a badge is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BadgeKind {
    /// Verified for the installed version.
    Ok,
    /// Nothing wrong, nothing proven.
    Info,
    /// Verified for another version: check before trusting it.
    Warning,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Badge {
    pub kind: BadgeKind,
    pub text: String,
}

/// One preset row. Presets are shown for information and for the bench
/// tests; this page does not apply them.
#[derive(Debug, Clone, PartialEq)]
pub struct PresetRow {
    pub id: String,
    pub title: String,
    pub freshness: Freshness,
    pub badge: Badge,
    pub note: String,
    /// "key = value" lines the preset would write.
    pub options: Vec<String>,
}

/// One stretch option: a size and how it fills the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StretchOption {
    pub choice: StretchChoice,
}

impl StretchOption {
    /// "1440x1080" (the size part of the label).
    pub fn size_label(&self) -> &'static str {
        self.choice.preset.id
    }

    /// "Stretched" or "Black bars".
    pub fn kind_label(&self) -> &'static str {
        kind_label(self.choice.kind)
    }
}

fn kind_label(kind: StretchKind) -> &'static str {
    match kind {
        StretchKind::Stretched => "Stretched",
        StretchKind::BlackBars => "Black bars",
    }
}

/// Everything shown for one game.
#[derive(Debug, Clone, PartialEq)]
pub struct GameSection {
    pub game: Game,
    pub vibrance_percent: u8,
    /// "50% (default)" or "63%".
    pub vibrance_label: String,
    pub stretch_options: Vec<StretchOption>,
    pub selected: Option<StretchChoice>,
    pub stretch_method: String,
    pub true_stretch_note: String,
    pub presets: Vec<PresetRow>,
    /// Why there are no presets (Valorant); `None` when there are some.
    pub presets_empty_reason: Option<String>,
    /// Failure of the last action for this game.
    pub error: Option<String>,
    /// Success of the last action for this game.
    pub notice: Option<String>,
}

fn vibrance_label(percent: u8) -> String {
    if percent == DEFAULT_PERCENT {
        format!("{percent}% (default)")
    } else {
        format!("{percent}%")
    }
}

fn clamp_percent(p: i32) -> u8 {
    p.clamp(0, 100) as u8
}

fn badge_for(freshness: Freshness, p: &GamePreset) -> Badge {
    match freshness {
        Freshness::Current => Badge {
            kind: BadgeKind::Ok,
            text: "Checked on the installed version".to_string(),
        },
        Freshness::Stale => Badge {
            kind: BadgeKind::Warning,
            text: format!(
                "Checked on a different version ({}): the setting may have moved, check it before trusting it",
                p.verified_version.as_deref().unwrap_or("unknown")
            ),
        },
        Freshness::Unverified => Badge {
            kind: BadgeKind::Info,
            text: "Not checked against a game version yet".to_string(),
        },
    }
}

fn preset_row(p: &GamePreset, installed: Option<&str>) -> PresetRow {
    let freshness = presets::freshness(p, installed.unwrap_or(""));
    PresetRow {
        id: p.id.to_string(),
        title: p.title.to_string(),
        freshness,
        badge: badge_for(freshness, p),
        note: p.note.to_string(),
        options: p
            .options
            .iter()
            .map(|(k, v)| format!("{k} = {v}"))
            .collect(),
    }
}

/// Per-game state that is not displayed.
#[derive(Debug, Clone, Default)]
struct PreviewState {
    last_sent_ms: Option<u64>,
    /// The latest value held back by the throttle.
    pending: Option<u8>,
}

/// The Games page without any drawing.
pub struct GamesVm {
    presets: Vec<GamePreset>,
    installed: [Option<String>; 2],
    sections: Vec<GameSection>,
    preview: [PreviewState; 2],
    eye_checked: bool,
    online: bool,
    load: LoadState,
}

fn idx(game: Game) -> usize {
    match game {
        Game::Fortnite => 0,
        Game::Valorant => 1,
        // These tool pages list the two built-in games only; nothing hands
        // them an added game.
        Game::Custom(_) => unreachable!("the tools pages list the built-in games only"),
    }
}

impl Default for GamesVm {
    fn default() -> Self {
        GamesVm::new()
    }
}

impl GamesVm {
    /// With the shipped presets.
    pub fn new() -> GamesVm {
        GamesVm::with_presets(presets::all())
    }

    /// With a given preset list (tests use this to get verified presets).
    pub fn with_presets(presets: Vec<GamePreset>) -> GamesVm {
        let mut vm = GamesVm {
            presets,
            installed: [None, None],
            sections: Vec::new(),
            preview: [PreviewState::default(), PreviewState::default()],
            eye_checked: false,
            online: true,
            load: LoadState::Loading,
        };
        vm.sections = GAMES.iter().map(|g| vm.build_section(*g)).collect();
        vm
    }

    fn build_section(&self, game: Game) -> GameSection {
        let rows: Vec<PresetRow> = self
            .presets
            .iter()
            .filter(|p| p.game == game)
            .map(|p| preset_row(p, self.installed[idx(game)].as_deref()))
            .collect();
        let presets_empty_reason = if rows.is_empty() {
            Some(match game {
                Game::Valorant => VALORANT_NO_PRESETS.to_string(),
                Game::Fortnite | Game::Custom(_) => {
                    "There are no presets for this game.".to_string()
                }
            })
        } else {
            None
        };
        let mut stretch_options = Vec::with_capacity(PRESETS.len() * 2);
        for preset in PRESETS {
            for kind in [StretchKind::Stretched, StretchKind::BlackBars] {
                stretch_options.push(StretchOption {
                    choice: StretchChoice { preset, kind },
                });
            }
        }
        GameSection {
            game,
            vibrance_percent: DEFAULT_PERCENT,
            vibrance_label: vibrance_label(DEFAULT_PERCENT),
            stretch_options,
            selected: None,
            stretch_method: match game {
                Game::Fortnite => FORTNITE_METHOD.to_string(),
                Game::Valorant => VALORANT_METHOD.to_string(),
                Game::Custom(_) => String::new(),
            },
            true_stretch_note: TRUE_STRETCH_NOTE.to_string(),
            presets: rows,
            presets_empty_reason,
            error: None,
            notice: None,
        }
    }

    fn section_mut(&mut self, game: Game) -> &mut GameSection {
        &mut self.sections[idx(game)]
    }

    pub fn section(&self, game: Game) -> &GameSection {
        &self.sections[idx(game)]
    }

    /// Both sections, Fortnite first.
    pub fn sections(&self) -> &[GameSection] {
        &self.sections
    }

    /// The installed game version (`None`: unknown, so every preset reads
    /// "not checked").
    pub fn set_installed_version(&mut self, game: Game, version: Option<&str>) {
        self.installed[idx(game)] = version.map(String::from);
        let rebuilt = self.build_section(game);
        let section = self.section_mut(game);
        section.presets = rebuilt.presets;
        section.presets_empty_reason = rebuilt.presets_empty_reason;
    }

    /// Set the sliders from saved values (50 for a game with none).
    pub fn set_saved(&mut self, saved: VibranceSaved) {
        for game in GAMES {
            let p = saved.get(game).map_or(DEFAULT_PERCENT, |p| p.min(100));
            let s = self.section_mut(game);
            s.vibrance_percent = p;
            s.vibrance_label = vibrance_label(p);
        }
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

    /// Whether the agent is reachable. Offline, no interaction sends
    /// anything.
    pub fn set_agent_online(&mut self, online: bool) {
        self.online = online;
    }

    pub fn controls_enabled(&self) -> bool {
        self.online
    }

    pub fn offline_note(&self) -> Option<&'static str> {
        (!self.online).then_some(OFFLINE_NOTE)
    }

    pub fn eye_check_acknowledged(&self) -> bool {
        self.eye_checked
    }

    pub fn eye_check_notice(&self) -> &'static str {
        EYE_CHECK_NOTICE
    }

    /// Apply one interaction and return the requests it makes, in order.
    /// `now_ms` is the caller's clock in milliseconds (any origin); it only
    /// drives the preview throttle.
    pub fn requests_for(&mut self, interaction: Interaction, now_ms: u64) -> Vec<Request> {
        match interaction {
            Interaction::AcknowledgeEyeCheck => {
                self.eye_checked = true;
                Vec::new()
            }
            Interaction::VibranceDrag { game, percent } => {
                let p = clamp_percent(percent);
                self.show_percent(game, p);
                if !self.online {
                    return Vec::new();
                }
                let st = &mut self.preview[idx(game)];
                let due = st
                    .last_sent_ms
                    .is_none_or(|t| now_ms.saturating_sub(t) >= PREVIEW_INTERVAL_MS);
                if due {
                    st.last_sent_ms = Some(now_ms);
                    st.pending = None;
                    vec![Request::PreviewVibrance { percent: p }]
                } else {
                    st.pending = Some(p);
                    Vec::new()
                }
            }
            Interaction::VibranceRelease { game, percent } => {
                let p = clamp_percent(percent);
                self.show_percent(game, p);
                // The release supersedes any held-back preview.
                self.preview[idx(game)] = PreviewState::default();
                if !self.online {
                    return Vec::new();
                }
                let s = self.section_mut(game);
                s.error = None;
                s.notice = None;
                vec![Request::SetVibrance { game, percent: p }]
            }
            Interaction::RestoreNative { game } => {
                let s = self.section_mut(game);
                s.selected = None;
                if !self.online {
                    return Vec::new();
                }
                let s = self.section_mut(game);
                s.error = None;
                s.notice = None;
                vec![Request::RestoreNative { game }]
            }
            Interaction::ChooseStretch { game, choice } => {
                let s = self.section_mut(game);
                s.selected = Some(choice);
                if !self.online {
                    return Vec::new();
                }
                let s = self.section_mut(game);
                s.error = None;
                s.notice = None;
                vec![Request::ApplyStretch {
                    game,
                    preset: choice.to_wire(),
                }]
            }
        }
    }

    /// Send a held-back preview once its window has passed. Call it every
    /// frame; it costs nothing when nothing is held.
    pub fn tick(&mut self, now_ms: u64) -> Vec<Request> {
        if !self.online {
            return Vec::new();
        }
        let mut out = Vec::new();
        for game in GAMES {
            let st = &mut self.preview[idx(game)];
            if let Some(p) = st.pending {
                let due = st
                    .last_sent_ms
                    .is_none_or(|t| now_ms.saturating_sub(t) >= PREVIEW_INTERVAL_MS);
                if due {
                    st.pending = None;
                    st.last_sent_ms = Some(now_ms);
                    out.push(Request::PreviewVibrance { percent: p });
                }
            }
        }
        out
    }

    fn show_percent(&mut self, game: Game, p: u8) {
        let s = self.section_mut(game);
        s.vibrance_percent = p;
        s.vibrance_label = vibrance_label(p);
    }

    /// Take the agent's answer to a request this page made. Replies to other
    /// requests (and to previews, which come many per second) are ignored.
    pub fn apply_reply(&mut self, reply: &Reply) {
        let (game, done) = match &reply.request {
            Request::SetVibrance { game, percent } => {
                (*game, format!("Vibrance set to {percent}%."))
            }
            Request::ApplyStretch { game, .. } => {
                (*game, "The agent accepted the stretch choice.".to_string())
            }
            Request::RestoreNative { game } => {
                (*game, "Back to the native resolution.".to_string())
            }
            _ => return,
        };
        if matches!(game, Game::Custom(_)) {
            // This page lists the two built-in games only.
            return;
        }
        let s = self.section_mut(game);
        match &reply.result {
            Ok(Response::Ok) => {
                s.error = None;
                s.notice = Some(done);
            }
            Ok(Response::Error(m)) => {
                s.notice = None;
                s.error = Some(format!("The agent refused: {}", clean_message(m)));
            }
            Ok(_) => {
                s.notice = None;
                s.error = Some("The agent sent a reply this window could not use.".to_string());
            }
            Err(e) => {
                s.notice = None;
                s.error = Some(error_text(e));
            }
        }
    }
}

// ------------------------------------------------------------ loading

/// What the first-draw loader reads.
pub struct GamesLoad {
    pub versions: [Option<String>; 2],
    pub saved: VibranceSaved,
}

/// Read the installed game versions and the saved vibrance. Read-only file
/// reads, run once on a worker thread.
fn real_load() -> Result<GamesLoad, String> {
    let versions = [
        p0und_win::gameversion::installed_version(Game::Fortnite),
        p0und_win::gameversion::installed_version(Game::Valorant),
    ];
    let dir = p0und_win::paths::app_data_dir().map_err(|e| format!("no settings folder: {e}"))?;
    let saved = load_saved_vibrance(&dir)?;
    Ok(GamesLoad { versions, saved })
}

/// The vibrance saved in each game's profile, read from the folder the agent
/// writes profiles to (`<app_dir>\profiles`).
pub fn load_saved_vibrance(app_dir: &std::path::Path) -> Result<VibranceSaved, String> {
    let dir = p0und_core::session::profiles_dir(app_dir);
    let mut saved = VibranceSaved::default();
    for game in GAMES {
        match Profile::load(&dir, game) {
            Ok(Some(p)) => saved.set(game, p.vibrance_percent),
            Ok(None) => {}
            Err(e) => return Err(format!("cannot read the {} profile: {e}", game.id())),
        }
    }
    Ok(saved)
}

/// Run `load` once on a thread and wake the UI after the result is queued.
pub fn spawn_load(
    load: impl FnOnce() -> Result<GamesLoad, String> + Send + 'static,
    wake: impl FnOnce() + Send + 'static,
) -> Receiver<Result<GamesLoad, String>> {
    let (tx, rx) = mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("p0und-ui-games-load".to_string())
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

#[derive(Default)]
pub struct GamesPage {
    pub vm: GamesVm,
    started: bool,
    rx: Option<Receiver<Result<GamesLoad, String>>>,
}

impl GamesPage {
    fn poll_load(&mut self) {
        let Some(rx) = &self.rx else { return };
        match rx.try_recv() {
            Ok(Ok(load)) => {
                self.vm.set_saved(load.saved);
                for (game, v) in GAMES.iter().zip(load.versions.iter()) {
                    self.vm.set_installed_version(*game, v.as_deref());
                }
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
}

impl PageView for GamesPage {
    fn on_shared(&mut self, shared: &Shared) {
        let offline = matches!(shared.error, Some(ClientError::AgentOffline));
        self.vm.set_agent_online(!offline);
    }

    fn on_reply(&mut self, reply: &Reply, _out: &mut Outbox) {
        self.vm.apply_reply(reply);
    }

    fn ui(&mut self, ui: &mut egui::Ui, out: &mut Outbox) {
        if !self.started {
            self.started = true;
            let ctx = ui.ctx().clone();
            self.rx = Some(spawn_load(real_load, move || ctx.request_repaint()));
        }
        self.poll_load();
        let now_ms = (ui.input(|i| i.time) * 1000.0) as u64;
        out.extend(self.vm.tick(now_ms));

        ui.heading("Games");
        ui.add_space(8.0);
        if let Some(note) = self.vm.offline_note() {
            ui.colored_label(ERROR_COLOR, note);
            ui.add_space(6.0);
        }
        match self.vm.load_state().clone() {
            LoadState::Loading => {
                ui.label("Reading saved settings and game versions...");
            }
            LoadState::Failed(why) => {
                ui.colored_label(
                    ERROR_COLOR,
                    format!("Could not read saved settings ({why}). Defaults are shown."),
                );
            }
            LoadState::Ready => {}
        }
        ui.add_space(6.0);
        draw_eye_check(ui, &mut self.vm, out, now_ms);

        for i in 0..self.vm.sections().len() {
            ui.add_space(10.0);
            ui.separator();
            draw_section(ui, &mut self.vm, i, out, now_ms);
        }
    }
}

fn draw_eye_check(ui: &mut egui::Ui, vm: &mut GamesVm, out: &mut Outbox, now_ms: u64) {
    if vm.eye_check_acknowledged() {
        ui.colored_label(
            OK_COLOR,
            "You checked that a stretched picture fills the screen.",
        );
        return;
    }
    egui::Frame::group(ui.style())
        .stroke(egui::Stroke::new(1.5, WARN_COLOR))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new("Needs an eye check")
                    .strong()
                    .color(WARN_COLOR),
            );
            ui.label(vm.eye_check_notice());
            if ui.button("I checked").clicked() {
                out.extend(vm.requests_for(Interaction::AcknowledgeEyeCheck, now_ms));
            }
        });
}

fn draw_section(ui: &mut egui::Ui, vm: &mut GamesVm, i: usize, out: &mut Outbox, now_ms: u64) {
    let enabled = vm.controls_enabled();
    let s = vm.sections()[i].clone();
    let game = s.game;
    let name = match game {
        Game::Fortnite => "Fortnite",
        Game::Valorant => "Valorant",
        Game::Custom(_) => "Added game",
    };
    ui.label(RichText::new(name).heading());
    if let Some(e) = &s.error {
        ui.colored_label(ERROR_COLOR, e);
    }
    if let Some(n) = &s.notice {
        ui.colored_label(OK_COLOR, n);
    }

    ui.add_space(4.0);
    ui.label(RichText::new("Digital vibrance").strong())
        .on_hover_text(
            "Colour saturation of the NVIDIA driver while this game is in front. 50% is the driver's own default.",
        );
    let mut value = i32::from(s.vibrance_percent);
    let r = ui.add_enabled(enabled, egui::Slider::new(&mut value, 0..=100).suffix("%"));
    ui.label(format!("Now: {}", s.vibrance_label));
    if r.changed() {
        out.extend(vm.requests_for(
            Interaction::VibranceDrag {
                game,
                percent: value,
            },
            now_ms,
        ));
    }
    if r.drag_stopped() || (r.changed() && !r.dragged()) {
        out.extend(vm.requests_for(
            Interaction::VibranceRelease {
                game,
                percent: value,
            },
            now_ms,
        ));
    }

    ui.add_space(8.0);
    ui.label(RichText::new("Stretched resolution").strong());
    ui.label(&s.stretch_method);
    ui.label(RichText::new(&s.true_stretch_note).color(INFO_COLOR));
    if ui
        .add_enabled(enabled, egui::Button::new("Back to native resolution"))
        .on_hover_text("Switches the stretched mode off now (resolution and scaling return to normal) and clears the saved stretch choice. The game must be closed.")
        .clicked()
    {
        out.extend(vm.requests_for(Interaction::RestoreNative { game }, now_ms));
    }
    egui::Grid::new(format!("stretch_{}", game.id()))
        .num_columns(3)
        .spacing([12.0, 4.0])
        .show(ui, |ui| {
            for pair in s.stretch_options.chunks(2) {
                ui.label(pair[0].size_label());
                for opt in pair {
                    let picked = s.selected == Some(opt.choice);
                    let b =
                        ui.add_enabled(enabled, egui::Button::selectable(picked, opt.kind_label()));
                    if b.clicked() {
                        out.extend(vm.requests_for(
                            Interaction::ChooseStretch {
                                game,
                                choice: opt.choice,
                            },
                            now_ms,
                        ));
                    }
                }
                ui.end_row();
            }
        });

    ui.add_space(8.0);
    ui.label(RichText::new("Setting presets").strong())
        .on_hover_text(
            "Alternative in-game settings that can be measured against each other in Bench. Nothing here is applied automatically.",
        );
    if let Some(why) = &s.presets_empty_reason {
        ui.label(why);
    }
    for p in &s.presets {
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(&p.title).strong());
                let colour = match p.badge.kind {
                    BadgeKind::Ok => OK_COLOR,
                    BadgeKind::Info => INFO_COLOR,
                    BadgeKind::Warning => WARN_COLOR,
                };
                let prefix = if p.badge.kind == BadgeKind::Warning {
                    "Warning: "
                } else {
                    ""
                };
                ui.colored_label(colour, format!("{prefix}{}", p.badge.text));
            });
            for o in &p.options {
                ui.label(o);
            }
            if !p.note.is_empty() {
                ui.label(RichText::new(&p.note).color(INFO_COLOR));
            }
        });
    }
}

#[cfg(test)]
mod draw_tests {
    use super::*;
    use crate::pages::draw_headless;

    #[test]
    fn draws_in_every_state_without_panicking() {
        let mut page = GamesPage {
            started: true,
            ..GamesPage::default()
        };
        // Loading.
        assert!(draw_headless(&mut page).is_empty());
        // Ready, offline, with an eye-check acknowledged and a choice made.
        page.vm.finish_load();
        page.vm.set_agent_online(false);
        draw_headless(&mut page);
        page.vm.set_agent_online(true);
        page.vm.requests_for(Interaction::AcknowledgeEyeCheck, 0);
        page.vm.requests_for(
            Interaction::ChooseStretch {
                game: Game::Valorant,
                choice: StretchChoice::new("1440x1080", StretchKind::BlackBars).unwrap(),
            },
            0,
        );
        draw_headless(&mut page);
        page.vm.fail_load("could not read the game folders");
        draw_headless(&mut page);
    }
}
