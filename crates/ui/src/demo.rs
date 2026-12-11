//! Demo mode: the real window with a made-up agent behind it.
//!
//! Built only with the `demo` cargo feature, so none of it is in the app
//! people install. It exists to look at every screen and control, and to
//! save pictures of them, without an agent running and without touching the
//! system: it never opens the agent's pipe and changes nothing.
//!
//! ```text
//! cargo run -p p0und-ui --features demo -- --demo --gallery
//! cargo run -p p0und-ui --features demo -- --demo --gallery --scale 1.5 --shot out.png
//! ```

use std::path::PathBuf;
use std::time::{Duration, Instant};

use eframe::egui::{self, ColorImage, Margin, RichText};

use p0und_core::game::Game;
use p0und_core::ipc::{Capabilities, DevModeConfig, Request, Response, StatusInfo};

use crate::client::{AgentApi, ClientError};
use crate::screens::add::{self, AddAction, AddModel};
use crate::screens::home::{GameTile, HomeAction, HomeModel, HomeNote, Power};
use crate::screens::more::{self, MoreAction, MoreModel};
use crate::screens::setup::{self, Colour, ScreenMode, SetupAction, SetupModel};
use crate::screens::tweaks::{self, TweakItem, TweaksAction, TweaksModel};
use crate::screens::Screen;
use crate::theme::{self, BG, GREEN, HEAD, HERO, LABEL, PANEL, S1, S2, S3, S4, S6, TEXT, TEXT_DIM};
use crate::widgets::{self, Tone};

// ------------------------------------------------------------ the agent

/// Which made-up situation the demo shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DemoState {
    /// A healthy, elevated agent and no game running.
    #[default]
    Online,
    /// No agent at all.
    Offline,
    /// A healthy agent with Fortnite running.
    InGame,
}

impl DemoState {
    fn parse(text: &str) -> Option<DemoState> {
        match text {
            "online" => Some(DemoState::Online),
            "offline" => Some(DemoState::Offline),
            "ingame" => Some(DemoState::InGame),
            _ => None,
        }
    }
}

/// What the made-up agent reports; `None` when there is no agent.
pub fn status(state: DemoState) -> Option<StatusInfo> {
    let in_game = match state {
        DemoState::Offline => return None,
        DemoState::Online => false,
        DemoState::InGame => true,
    };
    let mut active_tweaks = vec!["gamedvr_off".to_string(), "mouse_accel_off".to_string()];
    if in_game {
        active_tweaks.push("pause_windows_update".to_string());
    }
    Some(StatusInfo {
        agent_version: format!("{} demo", env!("CARGO_PKG_VERSION")),
        active_game: in_game.then_some(Game::Fortnite),
        pending_entries: 6,
        elevated: true,
        // Placeholders with the right shape; they name nothing real.
        adapter_guid: Some("{00000000-0000-0000-0000-000000000001}".to_string()),
        active_scheme: Some("00000000-0000-0000-0000-000000000002".to_string()),
        capabilities: Capabilities {
            bench_tweak: true,
            standing_apply: true,
            stretch: true,
            vibrance: true,
            dev_mode: true,
        },
        test_tweak: None,
        armed_stretch: None,
        hardware_ready: true,
        hardware_error: None,
        last_error: None,
        idle_mode: "etw".to_string(),
        idle_over_budget: false,
        active_tweaks,
        added_games: Vec::new(),
    })
}

/// A stand-in for the agent that answers from memory. It opens no pipe and
/// changes nothing on the PC.
pub struct DemoApi {
    state: DemoState,
}

impl DemoApi {
    pub fn new(state: DemoState) -> DemoApi {
        DemoApi { state }
    }
}

impl AgentApi for DemoApi {
    fn call(&self, r: Request) -> Result<Response, ClientError> {
        let Some(info) = status(self.state) else {
            return Err(ClientError::AgentOffline);
        };
        Ok(match r {
            Request::Status => Response::Status(info),
            Request::GetDevMode => match serde_json::to_value(DevModeConfig::default()) {
                Ok(v) => Response::Json(v),
                Err(e) => Response::Error(e.to_string()),
            },
            Request::ApplyProfileNow { .. } => Response::Json(serde_json::json!({
                "applied": 3,
                "message": "Applied 3 tweak(s).",
            })),
            Request::ApplyStandingTweak { .. } => Response::Json(serde_json::json!({
                "applied": true,
                "restart_required": false,
                "message": "Applied.",
            })),
            // The real agent always refuses this one too.
            Request::StartBench(_) => {
                Response::Error("benchmarks are started from the Bench page".to_string())
            }
            Request::RevertAll
            | Request::SetVibrance { .. }
            | Request::PreviewVibrance { .. }
            | Request::SetProfile(_)
            | Request::ApplyStretch { .. }
            | Request::ApplyTweakTest { .. }
            | Request::RevertTweakTest { .. }
            | Request::SetDevMode(_)
            | Request::RevertStandingTweak { .. }
            | Request::RestoreNative { .. }
            | Request::RemoveGame { .. } => Response::Ok,
            // The demo keeps no list of games.
            Request::AddGame { .. } => {
                Response::Error("Games cannot be added in the demo.".to_string())
            }
        })
    }
}

// ------------------------------------------------------------ arguments

/// What the `--demo` arguments asked for.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DemoOptions {
    pub state: DemoState,
    /// Show the widget gallery instead of the app's screens.
    pub gallery: bool,
    /// Show the app's new screens, working against made-up games.
    pub home: bool,
    /// The screen the flow starts on.
    pub start: Screen,
    /// Where to open the window (top-left corner, in screen coordinates).
    /// A window opened at a given place does not take the focus.
    pub pos: Option<[f32; 2]>,
    /// Pretend Windows scaling is this (1.5 for 150%).
    pub scaling: Option<f32>,
    /// Window size in the app's points.
    pub size: Option<[f32; 2]>,
    /// Save one picture of the window here, then close.
    pub shot: Option<PathBuf>,
}

impl DemoOptions {
    /// Pick the demo arguments out of `args`. Returns the options (`None`
    /// without `--demo`) and the arguments that are not the demo's.
    pub fn from_args(args: &[String]) -> Result<(Option<DemoOptions>, Vec<String>), String> {
        let mut opts = DemoOptions::default();
        let mut demo = false;
        let mut demo_only: Option<&str> = None;
        let mut rest = Vec::new();
        let mut it = args.iter();
        while let Some(arg) = it.next() {
            match arg.as_str() {
                "--demo" => demo = true,
                "--gallery" => {
                    opts.gallery = true;
                    demo_only.get_or_insert("--gallery");
                }
                "--home" => {
                    opts.home = true;
                    demo_only.get_or_insert("--home");
                }
                "--screen" => {
                    let name = it.next().map(String::as_str).unwrap_or("");
                    opts.start = match name {
                        "home" => Screen::Home,
                        "tweaks" => Screen::Tweaks,
                        "setup" => Screen::Setup("fortnite".to_string()),
                        "add" => Screen::Add,
                        "more" => Screen::More,
                        _ => {
                            return Err(
                                "--screen needs one of: home, tweaks, setup, add, more".to_string()
                            )
                        }
                    };
                    opts.home = true;
                    demo_only.get_or_insert("--screen");
                }
                "--pos" => {
                    let pos = it
                        .next()
                        .and_then(|v| {
                            let (x, y) = v.split_once(',')?;
                            Some([x.parse::<f32>().ok()?, y.parse::<f32>().ok()?])
                        })
                        .ok_or("--pos needs X,Y in screen coordinates, such as -79,-880")?;
                    opts.pos = Some(pos);
                    demo_only.get_or_insert("--pos");
                }
                "--scale" => {
                    let scaling = it
                        .next()
                        .and_then(|v| v.parse::<f32>().ok())
                        .filter(|s| (1.0..=4.0).contains(s))
                        .ok_or("--scale needs a Windows scaling between 1 and 4 (1.5 is 150%)")?;
                    opts.scaling = Some(scaling);
                    demo_only.get_or_insert("--scale");
                }
                "--size" => {
                    let size = it
                        .next()
                        .and_then(|v| parse_size(v))
                        .ok_or("--size needs WIDTHxHEIGHT in points, each 200 to 4000")?;
                    opts.size = Some(size);
                    demo_only.get_or_insert("--size");
                }
                "--shot" => {
                    let path = it
                        .next()
                        .ok_or("--shot needs a file to save the picture to")?;
                    opts.shot = Some(PathBuf::from(path));
                    demo_only.get_or_insert("--shot");
                }
                other => match other.strip_prefix("--demo=") {
                    Some(name) => {
                        opts.state = DemoState::parse(name).ok_or_else(|| {
                            format!("--demo={name}: use online, offline or ingame")
                        })?;
                        demo = true;
                    }
                    None => rest.push(arg.clone()),
                },
            }
        }
        match (demo, demo_only) {
            (true, _) => Ok((Some(opts), rest)),
            (false, Some(flag)) => Err(format!("{flag} only works together with --demo")),
            (false, None) => Ok((None, rest)),
        }
    }
}

fn parse_size(text: &str) -> Option<[f32; 2]> {
    let (w, h) = text.split_once('x')?;
    let ok = |v: &str| {
        v.parse::<f32>()
            .ok()
            .filter(|n| (200.0..=4000.0).contains(n))
    };
    Some([ok(w)?, ok(h)?])
}

// ------------------------------------------------------------ pictures

/// Encode a screenshot as a PNG file.
pub fn png_bytes(image: &ColorImage) -> Result<Vec<u8>, String> {
    let [w, h] = image.size;
    if w == 0 || h == 0 {
        return Err("the screenshot is empty".to_string());
    }
    let width = u32::try_from(w).map_err(|_| "the screenshot is too wide".to_string())?;
    let height = u32::try_from(h).map_err(|_| "the screenshot is too tall".to_string())?;
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
    writer
        .write_image_data(image.as_raw())
        .map_err(|e| e.to_string())?;
    writer.finish().map_err(|e| e.to_string())?;
    Ok(out)
}

/// How long the window is left to settle (scale, animations) before its
/// picture is taken.
const SETTLE: Duration = Duration::from_millis(700);

/// The demo's part of a running window: the gallery and the picture taking.
pub struct DemoRun {
    options: DemoOptions,
    gallery: GalleryState,
    /// The screen of the flow that is showing.
    pub screen: Screen,
    pub home: HomeModel,
    pub tweaks: TweaksModel,
    /// One setup per game on the home screen.
    pub setups: Vec<SetupModel>,
    pub add: AddModel,
    pub more: MoreModel,
    /// Numbers the ids of games added in the demo.
    added: u32,
    started: Option<Instant>,
    requested: bool,
}

impl DemoRun {
    pub fn new(options: DemoOptions) -> DemoRun {
        DemoRun {
            screen: options.start.clone(),
            home: home_model(options.state),
            tweaks: tweaks_model(),
            setups: setup_models(),
            add: empty_add(),
            more: MoreModel {
                changes: 6,
                undo_armed: false,
                offline: false,
                version: env!("CARGO_PKG_VERSION").to_string(),
            },
            added: 0,
            options,
            gallery: GalleryState::default(),
            started: None,
            requested: false,
        }
    }

    /// Once per pass, before drawing: take the picture when one was asked
    /// for, save it and close the window.
    pub fn logic(&mut self, ctx: &egui::Context) {
        let Some(path) = self.options.shot.clone() else {
            return;
        };
        let taken = ctx.input(|i| {
            i.events.iter().find_map(|e| match e {
                egui::Event::Screenshot { image, .. } => Some(image.clone()),
                _ => None,
            })
        });
        if let Some(image) = taken {
            let saved = png_bytes(&image)
                .and_then(|bytes| std::fs::write(&path, bytes).map_err(|e| e.to_string()));
            match saved {
                Ok(()) => {
                    eprintln!(
                        "p0und-ui demo: saved {} ({} x {} pixels)",
                        path.display(),
                        image.size[0],
                        image.size[1]
                    );
                    self.options.shot = None;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                Err(e) => {
                    eprintln!("p0und-ui demo: could not save {}: {e}", path.display());
                    std::process::exit(3);
                }
            }
            return;
        }
        let started = *self.started.get_or_insert_with(Instant::now);
        if !self.requested && started.elapsed() >= SETTLE {
            self.requested = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(Default::default()));
        }
        // Keep frames coming until the picture arrives.
        ctx.request_repaint();
    }

    /// Draw the gallery or the flow's current screen when one was asked for.
    /// Returns false when the app's own (old) screens should be drawn.
    pub fn draw(&mut self, ui: &mut egui::Ui) -> bool {
        if self.options.gallery {
            gallery(ui, &mut self.gallery);
            return true;
        }
        if !self.options.home {
            return false;
        }
        match self.screen.clone() {
            Screen::Home => {
                if let Some(action) = crate::screens::home::home(ui, &self.home).action {
                    self.apply(action);
                }
            }
            Screen::Tweaks => {
                if let Some(action) = tweaks::tweaks(ui, &self.tweaks).action {
                    self.on_tweaks(action);
                }
            }
            Screen::Setup(id) => match self.setups.iter().find(|m| m.game_id == id) {
                Some(model) => {
                    if let Some(action) = setup::setup(ui, model).action {
                        self.on_setup(&id, action);
                    }
                }
                // The game is gone: there is nothing to set up.
                None => self.screen = Screen::Home,
            },
            Screen::Add => {
                if let Some(action) = add::add(ui, &self.add).action {
                    self.on_add(action);
                }
            }
            Screen::More => {
                if let Some(action) = more::more(ui, &self.more).action {
                    self.on_more(action);
                }
            }
        }
        true
    }

    /// Do, in memory only, what the person asked the home screen for.
    pub fn apply(&mut self, action: HomeAction) {
        match action {
            HomeAction::TurnTweaks(on) => {
                self.home.power = if on { Power::On } else { Power::Off };
                self.more.changes = if on { 6 } else { 0 };
            }
            HomeAction::Play(id) => {
                for game in &mut self.home.games {
                    game.playing = game.id == id;
                }
            }
            HomeAction::StartHelper => self.home.power = Power::Off,
            HomeAction::ChooseTweaks => self.screen = Screen::Tweaks,
            HomeAction::Setup(id) => self.screen = Screen::Setup(id),
            HomeAction::AddGame => self.screen = Screen::Add,
            HomeAction::More => self.screen = Screen::More,
        }
    }

    pub fn on_tweaks(&mut self, action: TweaksAction) {
        match action {
            TweaksAction::Back => self.screen = Screen::Home,
            TweaksAction::Set { id, on } => {
                if let Some(item) = self.tweaks.items.iter_mut().find(|i| i.id == id) {
                    item.on = on;
                }
            }
            TweaksAction::UseRecommended => {
                for item in &mut self.tweaks.items {
                    item.on = !item.expert;
                }
            }
            TweaksAction::ToggleExpert => self.tweaks.expert_open = !self.tweaks.expert_open,
        }
    }

    pub fn on_setup(&mut self, game_id: &str, action: SetupAction) {
        if action == SetupAction::Back {
            self.screen = Screen::Home;
            return;
        }
        if action == SetupAction::Remove {
            self.setups.retain(|m| m.game_id != game_id);
            self.home.games.retain(|g| g.id != game_id);
            self.screen = Screen::Home;
            return;
        }
        let Some(model) = self.setups.iter_mut().find(|m| m.game_id == game_id) else {
            return;
        };
        match action {
            SetupAction::Screen(mode) => {
                model.screen = mode;
                if mode != ScreenMode::Normal && model.size.is_none() {
                    model.size = model.sizes.first().cloned();
                }
            }
            SetupAction::Size(size) => model.size = Some(size),
            SetupAction::Colour(colour) => model.colour = Some(colour),
            SetupAction::Quiet(on) => model.quiet = on,
            SetupAction::Back | SetupAction::Remove => {}
        }
        let line = setup_line(model);
        if let Some(card) = self.home.games.iter_mut().find(|g| g.id == game_id) {
            card.setup = line;
        }
    }

    pub fn on_add(&mut self, action: AddAction) {
        match action {
            AddAction::Back => self.screen = Screen::Home,
            // A real file picker opens here; the demo pretends one was used.
            AddAction::ChooseFile => {
                self.add.path = Some(r"D:\Games\Rocket Racer\rocket.exe".to_string());
                if self.add.name.trim().is_empty() {
                    self.add.name = "ROCKET RACER".to_string();
                }
            }
            AddAction::Name(name) => self.add.name = name,
            AddAction::Add => {
                if !self.add.can_add() {
                    return;
                }
                self.added += 1;
                let id = format!("custom-{}", self.added);
                let name = self.add.name.trim().to_uppercase();
                let model = SetupModel {
                    game_id: id.clone(),
                    name: name.clone(),
                    screen: ScreenMode::Normal,
                    sizes: stretch_sizes(),
                    size: None,
                    colour: Some(Colour::Normal),
                    quiet: false,
                    removable: true,
                    can_stretch: true,
                    can_quiet: true,
                };
                self.home.games.push(GameTile {
                    id,
                    name,
                    setup: setup_line(&model),
                    playing: false,
                });
                self.setups.push(model);
                self.add = empty_add();
                self.screen = Screen::Home;
            }
        }
    }

    pub fn on_more(&mut self, action: MoreAction) {
        match action {
            MoreAction::Back => {
                self.more.undo_armed = false;
                self.screen = Screen::Home;
            }
            MoreAction::ArmUndo => self.more.undo_armed = true,
            MoreAction::CancelUndo => self.more.undo_armed = false,
            MoreAction::UndoEverything => {
                self.more.undo_armed = false;
                self.more.changes = 0;
                self.home.power = Power::Off;
            }
            // The expert tools are the app's old pages; not part of the demo.
            MoreAction::Tools => {}
        }
    }

    /// The window size the demo asked for, if any.
    pub fn size(&self) -> Option<[f32; 2]> {
        self.options.size
    }
}

/// The words on a game's card for how it will start.
fn setup_line(model: &SetupModel) -> String {
    match (&model.size, model.screen) {
        (Some(size), ScreenMode::Stretched) => format!("Stretched {size}"),
        (Some(size), ScreenMode::BlackBars) => format!("Black bars {size}"),
        _ => "Normal screen".to_string(),
    }
}

fn stretch_sizes() -> Vec<String> {
    ["1440 x 1080", "1280 x 960", "1680 x 1050", "1024 x 768"]
        .map(String::from)
        .to_vec()
}

fn empty_add() -> AddModel {
    AddModel {
        path: None,
        name: String::new(),
        problem: None,
    }
}

/// The made-up setups of the two built-in games.
fn setup_models() -> Vec<SetupModel> {
    let game = |id: &str, name: &str, size: Option<&str>| SetupModel {
        game_id: id.to_string(),
        name: name.to_string(),
        screen: if size.is_some() {
            ScreenMode::Stretched
        } else {
            ScreenMode::Normal
        },
        sizes: stretch_sizes(),
        size: size.map(String::from),
        colour: Some(Colour::Normal),
        quiet: false,
        removable: false,
        can_stretch: true,
        can_quiet: true,
    };
    vec![
        game("fortnite", "FORTNITE", Some("1440 x 1080")),
        game("valorant", "VALORANT", None),
    ]
}

/// The made-up games and switch state the home screen starts with.
fn home_model(state: DemoState) -> HomeModel {
    let in_game = state == DemoState::InGame;
    HomeModel {
        power: match state {
            DemoState::Offline => Power::NotRunning,
            DemoState::Online | DemoState::InGame => Power::On,
        },
        note: HomeNote::None,
        can_add: true,
        notice: None,
        games: setup_models()
            .iter()
            .map(|m| GameTile {
                id: m.game_id.clone(),
                name: m.name.clone(),
                setup: setup_line(m),
                playing: in_game && m.game_id == "fortnite",
            })
            .collect(),
    }
}

/// A made-up list of tweaks, in the plain words the real list will use.
fn tweaks_model() -> TweaksModel {
    let item = |id: &str, name: &str, on: bool, hint: Option<&str>| TweakItem {
        id: id.to_string(),
        name: name.to_string(),
        hint: hint.map(String::from),
        on,
        expert: hint.is_some(),
    };
    TweaksModel {
        items: vec![
            item("recording", "Stop background game recording", true, None),
            item("game-mode", "Use Windows Game Mode", true, None),
            item("mouse", "Turn off mouse acceleration", true, None),
            item(
                "updates",
                "Stop Windows updating while you play",
                true,
                None,
            ),
            item(
                "indexing",
                "Pause file searching while you play",
                false,
                None,
            ),
            item("power", "Use full power while you play", false, None),
            item(
                "gpu-schedule",
                "Faster graphics scheduling",
                false,
                Some("Needs a restart"),
            ),
            item(
                "net-throttle",
                "Stop Windows slowing the network",
                false,
                Some("Needs a restart"),
            ),
            item(
                "overlays",
                "Turn off screen overlays",
                false,
                Some("Needs a restart"),
            ),
            item(
                "net-drop",
                "Tune the network adapter",
                false,
                Some("Drops the network briefly"),
            ),
        ],
        expert_open: false,
    }
}

// ------------------------------------------------------------ the gallery

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GalleryTab {
    #[default]
    Bench,
    Network,
    Hardware,
}

/// What the gallery's live controls are set to.
#[derive(Debug, Clone, PartialEq)]
pub struct GalleryState {
    pub master: bool,
    pub checks: [bool; 3],
    pub plan: usize,
    pub tab: GalleryTab,
    pub nav: usize,
}

impl Default for GalleryState {
    fn default() -> Self {
        GalleryState {
            master: true,
            checks: [true, true, false],
            plan: 0,
            tab: GalleryTab::Bench,
            nav: 0,
        }
    }
}

fn caption(ui: &mut egui::Ui, text: &str) {
    ui.label(
        RichText::new(text)
            .font(theme::pixel(LABEL))
            .color(TEXT_DIM),
    );
}

/// Every control of the app in every state, on one screen: a sidebar like
/// the app's, and the controls on the page beside it.
pub fn gallery(ui: &mut egui::Ui, s: &mut GalleryState) {
    egui::Panel::left("gallery-nav")
        .resizable(false)
        .exact_size(168.0)
        .show_separator_line(false)
        .frame(egui::Frame::new().fill(PANEL))
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            ui.add_space(S4);
            ui.horizontal(|ui| {
                ui.add_space(S3);
                widgets::wordmark(ui);
            });
            ui.add_space(S4);
            for (i, name) in ["HOME", "LAUNCH", "TWEAKS", "SETTINGS"]
                .into_iter()
                .enumerate()
            {
                if widgets::nav_item(ui, s.nav == i, name).clicked() {
                    s.nav = i;
                }
            }
            ui.add_space(S4);
            if widgets::nav_item(ui, s.nav == 4, "TOOLS").clicked() {
                s.nav = 4;
            }
            ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                ui.add_space(S3);
                ui.horizontal(|ui| {
                    ui.add_space(S3);
                    ui.label(RichText::new("v1.0.0").color(TEXT_DIM));
                });
                ui.add_space(S2);
                ui.horizontal(|ui| {
                    ui.add_space(S3);
                    widgets::badge(ui, "AGENT OK", Tone::Ok);
                });
            });
        });

    egui::CentralPanel::default_margins()
        .frame(
            egui::Frame::new()
                .fill(BG)
                .inner_margin(Margin::same(S6 as i8)),
        )
        .show(ui, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| gallery_page(ui, s));
        });
}

fn gallery_page(ui: &mut egui::Ui, s: &mut GalleryState) {
    widgets::page_title(ui, "GALLERY");

    widgets::section(ui, "SWITCH");
    ui.horizontal(|ui| {
        widgets::switch(ui, &mut s.master, true);
        ui.add_space(S2);
        ui.label(
            RichText::new(if s.master { "14 ON" } else { "OFF" })
                .font(theme::pixel(HERO))
                .color(if s.master { GREEN } else { TEXT_DIM }),
        );
    });
    ui.horizontal(|ui| {
        for (mut on, enabled, name) in [
            (true, true, "ON"),
            (false, true, "OFF"),
            (true, false, "ON, LOCKED"),
            (false, false, "OFF, LOCKED"),
        ] {
            ui.vertical(|ui| {
                widgets::switch(ui, &mut on, enabled);
                caption(ui, name);
            });
            ui.add_space(S3);
        }
    });

    widgets::section(ui, "BUTTONS");
    ui.horizontal(|ui| {
        widgets::button_primary(ui, "PLAY");
        widgets::button(ui, "SAFE PRESET");
        widgets::button_danger(ui, "REVERT EVERYTHING");
        widgets::link(ui, "EDIT IN TWEAKS TAB");
    });
    ui.add_enabled_ui(false, |ui| {
        ui.horizontal(|ui| {
            widgets::button_primary(ui, "PLAY");
            widgets::button(ui, "SAFE PRESET");
            widgets::button_danger(ui, "REVERT EVERYTHING");
            caption(ui, "DISABLED");
        });
    });

    widgets::section(ui, "CHECKS");
    let names = [
        "Game DVR off",
        "Pause Windows Update",
        "Multiplane overlay off",
    ];
    for (checked, name) in s.checks.iter_mut().zip(names) {
        ui.horizontal(|ui| {
            widgets::checkbox(ui, checked, name);
            widgets::badge(ui, "ALWAYS", Tone::Info);
        });
    }
    ui.horizontal(|ui| {
        for (i, name) in ["Balanced", "High performance", "Ultimate"]
            .into_iter()
            .enumerate()
        {
            if widgets::radio(ui, s.plan == i, name).clicked() {
                s.plan = i;
            }
            ui.add_space(S2);
        }
    });

    widgets::section(ui, "STATUS");
    ui.horizontal(|ui| {
        widgets::badge(ui, "ALWAYS", Tone::Info);
        widgets::badge(ui, "IN GAME", Tone::Ok);
        widgets::badge(ui, "RESTART", Tone::Warn);
        widgets::badge(ui, "! MEDIUM", Tone::Warn);
        widgets::badge(ui, "FAILED", Tone::Bad);
    });
    widgets::note(
        ui,
        "Fortnite is running. Stretch is armed at 1440 x 1080.",
        Tone::Ok,
    );
    widgets::note(ui, "Five tweaks take effect after a restart.", Tone::Warn);
    widgets::note(
        ui,
        "The agent is not running. Start it to change anything.",
        Tone::Bad,
    );

    widgets::section(ui, "TABS");
    widgets::tabs(
        ui,
        &mut s.tab,
        &[
            (GalleryTab::Bench, "BENCH"),
            (GalleryTab::Network, "NETWORK"),
            (GalleryTab::Hardware, "HARDWARE"),
        ],
    );

    widgets::section(ui, "PANELS AND TEXT");
    ui.columns(2, |cols| {
        for (col, (game, profile, detail)) in cols.iter_mut().zip([
            ("FORTNITE", "COMP", "1440 x 1080 stretched, dev mode off"),
            ("VALORANT", "DEFAULT", "Native resolution, dev mode on"),
        ]) {
            widgets::panel(col, Some(game), |ui| {
                ui.label(RichText::new(profile).font(theme::pixel(HEAD)).color(TEXT));
                ui.add_space(S1);
                ui.label(detail);
                ui.add_space(S2);
                widgets::button_primary(ui, "PLAY");
            });
        }
    });
    ui.add_space(S2);
    ui.label(
        "Body text is set in Departure Mono at 11 points. It carries every \
         explanation in the app: what a tweak does, why it is unavailable on \
         this PC, what happens when the switch is turned on.",
    );
    ui.add_space(S4);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{AgentApi, ClientError};
    use eframe::egui::{Color32, ColorImage};
    use p0und_core::game::Game;
    use p0und_core::ipc::{DevModeConfig, Request, Response};
    use p0und_core::session::Profile;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    // -------------------------------------------------------- the agent

    #[test]
    fn the_demo_agent_reports_a_healthy_elevated_agent() {
        let api = DemoApi::new(DemoState::Online);
        let Ok(Response::Status(info)) = api.call(Request::Status) else {
            panic!("expected a status");
        };
        assert!(info.elevated);
        assert_eq!(info.active_game, None);
        assert_eq!(info.pending_entries, 6);
        assert_eq!(info.idle_mode, "etw");
        assert!(info.hardware_ready);
        assert!(!info.agent_version.is_empty());
    }

    #[test]
    fn the_in_game_demo_has_fortnite_running() {
        let api = DemoApi::new(DemoState::InGame);
        let Ok(Response::Status(info)) = api.call(Request::Status) else {
            panic!("expected a status");
        };
        assert_eq!(info.active_game, Some(Game::Fortnite));
        assert!(!info.active_tweaks.is_empty());
    }

    #[test]
    fn the_offline_demo_reports_agent_offline_for_everything() {
        let api = DemoApi::new(DemoState::Offline);
        for r in [Request::Status, Request::RevertAll, Request::GetDevMode] {
            assert_eq!(api.call(r), Err(ClientError::AgentOffline));
        }
    }

    #[test]
    fn the_demo_agent_answers_every_request_the_ui_sends() {
        let api = DemoApi::new(DemoState::Online);
        let game = Game::Fortnite;
        let sent = [
            Request::Status,
            Request::RevertAll,
            Request::SetProfile(Profile::new(game)),
            Request::ApplyProfileNow { game },
            Request::ApplyStandingTweak {
                tweak_id: "gamedvr_off".into(),
            },
            Request::ApplyTweakTest {
                tweak_id: "gamedvr_off".into(),
                game,
            },
            Request::RevertTweakTest {
                tweak_id: "gamedvr_off".into(),
            },
            Request::PreviewVibrance { percent: 70 },
            Request::SetVibrance { game, percent: 70 },
            Request::ApplyStretch {
                game,
                preset: "1440x1080-stretched".into(),
            },
            Request::RestoreNative { game },
            Request::GetDevMode,
            Request::SetDevMode(DevModeConfig::default()),
        ];
        for r in sent {
            let reply = api.call(r.clone());
            assert!(
                matches!(
                    reply,
                    Ok(Response::Ok | Response::Status(_) | Response::Json(_))
                ),
                "{r:?} got {reply:?}"
            );
        }
    }

    #[test]
    fn the_demo_dev_mode_reply_decodes_as_a_config() {
        let api = DemoApi::new(DemoState::Online);
        let Ok(Response::Json(v)) = api.call(Request::GetDevMode) else {
            panic!("expected json");
        };
        let cfg: DevModeConfig = serde_json::from_value(v).expect("a dev-mode config");
        assert!(!cfg.roots.is_empty());
    }

    // -------------------------------------------------------- arguments

    #[test]
    fn without_demo_there_are_no_demo_options_and_nothing_is_consumed() {
        let all = args(&["--smoke-exit-after-ms", "500"]);
        let (demo, rest) = DemoOptions::from_args(&all).unwrap();
        assert_eq!(demo, None);
        assert_eq!(rest, all);
    }

    #[test]
    fn demo_arguments_are_parsed_and_the_rest_handed_back() {
        let (demo, rest) = DemoOptions::from_args(&args(&[
            "--demo=ingame",
            "--gallery",
            "--scale",
            "1.5",
            "--size",
            "720x480",
            "--shot",
            "out.png",
            "--smoke-exit-after-ms",
            "900",
        ]))
        .unwrap();
        assert_eq!(
            demo,
            Some(DemoOptions {
                state: DemoState::InGame,
                gallery: true,
                scaling: Some(1.5),
                size: Some([720.0, 480.0]),
                shot: Some("out.png".into()),
                home: false,
                start: Screen::Home,
                pos: None,
            })
        );
        assert_eq!(rest, args(&["--smoke-exit-after-ms", "900"]));
    }

    #[test]
    fn plain_demo_is_the_online_state_with_defaults() {
        let (demo, rest) = DemoOptions::from_args(&args(&["--demo"])).unwrap();
        assert_eq!(demo, Some(DemoOptions::default()));
        assert_eq!(DemoOptions::default().state, DemoState::Online);
        assert!(rest.is_empty());
    }

    #[test]
    fn bad_demo_arguments_are_refused_with_the_reason() {
        for (bad, why) in [
            (vec!["--demo=asleep"], "asleep"),
            (vec!["--demo", "--scale"], "--scale"),
            (vec!["--demo", "--scale", "big"], "--scale"),
            (vec!["--demo", "--scale", "0"], "--scale"),
            (vec!["--demo", "--scale", "9"], "--scale"),
            (vec!["--demo", "--size", "720"], "--size"),
            (vec!["--demo", "--size", "0x480"], "--size"),
            (vec!["--demo", "--shot"], "--shot"),
        ] {
            let err = DemoOptions::from_args(&args(&bad)).expect_err(&format!("{bad:?}"));
            assert!(err.contains(why), "{bad:?}: {err}");
        }
    }

    #[test]
    fn demo_only_arguments_without_demo_are_refused() {
        // A picture of the real app, or a fake scaling on it, is never what
        // was meant: these only make sense in a demo.
        for bad in [
            vec!["--gallery"],
            vec!["--shot", "x.png"],
            vec!["--scale", "2"],
        ] {
            let err = DemoOptions::from_args(&args(&bad)).expect_err(&format!("{bad:?}"));
            assert!(err.contains("--demo"), "{bad:?}: {err}");
        }
    }

    // -------------------------------------------------------- the home mock

    #[test]
    fn the_home_flag_is_a_demo_argument() {
        let (demo, _) = DemoOptions::from_args(&args(&["--demo", "--home"])).unwrap();
        assert!(demo.unwrap().home);
        assert!(DemoOptions::from_args(&args(&["--home"])).is_err());
    }

    #[test]
    fn the_demo_home_starts_in_the_state_asked_for() {
        use crate::screens::home::Power;
        let m = |state| {
            DemoRun::new(DemoOptions {
                state,
                ..DemoOptions::default()
            })
            .home
        };
        assert_eq!(m(DemoState::Online).power, Power::On);
        assert_eq!(m(DemoState::Offline).power, Power::NotRunning);
        let in_game = m(DemoState::InGame);
        assert!(in_game.games.iter().any(|g| g.playing));
        assert!(!m(DemoState::Online).games.iter().any(|g| g.playing));
    }

    #[test]
    fn the_demo_home_reacts_to_the_switch_play_and_start() {
        use crate::screens::home::{HomeAction, Power};
        let mut run = DemoRun::new(DemoOptions::default());
        run.apply(HomeAction::TurnTweaks(false));
        assert_eq!(run.home.power, Power::Off);
        run.apply(HomeAction::TurnTweaks(true));
        assert_eq!(run.home.power, Power::On);
        run.apply(HomeAction::Play("valorant".to_string()));
        let playing: Vec<&str> = run
            .home
            .games
            .iter()
            .filter(|g| g.playing)
            .map(|g| g.id.as_str())
            .collect();
        assert_eq!(playing, vec!["valorant"]);

        let mut offline = DemoRun::new(DemoOptions {
            state: DemoState::Offline,
            ..DemoOptions::default()
        });
        offline.apply(HomeAction::StartHelper);
        assert_eq!(offline.home.power, Power::Off);
    }

    #[test]
    fn a_position_can_be_given_also_left_of_or_above_the_main_screen() {
        let (demo, _) = DemoOptions::from_args(&args(&["--demo", "--pos", "-79,-880"])).unwrap();
        assert_eq!(demo.unwrap().pos, Some([-79.0, -880.0]));
        for bad in [
            vec!["--demo", "--pos"],
            vec!["--demo", "--pos", "12"],
            vec!["--demo", "--pos", "a,b"],
            vec!["--pos", "1,2"],
        ] {
            assert!(DemoOptions::from_args(&args(&bad)).is_err(), "{bad:?}");
        }
    }

    // -------------------------------------------------------- the flow

    fn flow() -> DemoRun {
        DemoRun::new(DemoOptions::default())
    }

    #[test]
    fn a_start_screen_can_be_named_and_implies_the_flow() {
        for (name, want) in [
            ("home", Screen::Home),
            ("tweaks", Screen::Tweaks),
            ("setup", Screen::Setup("fortnite".to_string())),
            ("add", Screen::Add),
            ("more", Screen::More),
        ] {
            let (demo, _) = DemoOptions::from_args(&args(&["--demo", "--screen", name])).unwrap();
            let demo = demo.unwrap();
            assert!(demo.home, "{name}");
            assert_eq!(demo.start, want);
            assert_eq!(DemoRun::new(demo).screen, want);
        }
        assert!(DemoOptions::from_args(&args(&["--demo", "--screen", "nowhere"])).is_err());
        assert!(DemoOptions::from_args(&args(&["--demo", "--screen"])).is_err());
        assert!(DemoOptions::from_args(&args(&["--screen", "more"])).is_err());
    }

    #[test]
    fn each_link_on_home_leads_to_its_screen_and_back_returns() {
        use crate::screens::{
            add::AddAction, more::MoreAction, setup::SetupAction, tweaks::TweaksAction,
        };
        let mut run = flow();
        run.apply(HomeAction::ChooseTweaks);
        assert_eq!(run.screen, Screen::Tweaks);
        run.on_tweaks(TweaksAction::Back);
        assert_eq!(run.screen, Screen::Home);

        run.apply(HomeAction::Setup("valorant".to_string()));
        assert_eq!(run.screen, Screen::Setup("valorant".to_string()));
        run.on_setup("valorant", SetupAction::Back);
        assert_eq!(run.screen, Screen::Home);

        run.apply(HomeAction::AddGame);
        assert_eq!(run.screen, Screen::Add);
        run.on_add(AddAction::Back);
        assert_eq!(run.screen, Screen::Home);

        run.apply(HomeAction::More);
        assert_eq!(run.screen, Screen::More);
        run.on_more(MoreAction::Back);
        assert_eq!(run.screen, Screen::Home);
    }

    #[test]
    fn ticking_and_the_recommended_button_change_the_list() {
        use crate::screens::tweaks::TweaksAction;
        let mut run = flow();
        let id = run
            .tweaks
            .items
            .iter()
            .find(|i| !i.on && !i.expert)
            .unwrap()
            .id
            .clone();
        run.on_tweaks(TweaksAction::Set {
            id: id.clone(),
            on: true,
        });
        assert!(run.tweaks.items.iter().find(|i| i.id == id).unwrap().on);

        run.on_tweaks(TweaksAction::UseRecommended);
        for item in &run.tweaks.items {
            assert_eq!(
                item.on, !item.expert,
                "{}: recommended is every simple tweak and no expert one",
                item.name
            );
        }
        assert!(!run.tweaks.expert_open);
        run.on_tweaks(TweaksAction::ToggleExpert);
        assert!(run.tweaks.expert_open);
    }

    #[test]
    fn a_games_setup_changes_what_its_card_says() {
        use crate::screens::setup::{Colour, SetupAction};
        let mut run = flow();
        let card = |run: &DemoRun| {
            run.home
                .games
                .iter()
                .find(|g| g.id == "valorant")
                .unwrap()
                .setup
                .clone()
        };
        assert_eq!(card(&run), "Normal screen");
        run.on_setup("valorant", SetupAction::Screen(ScreenMode::Stretched));
        run.on_setup("valorant", SetupAction::Size("1280 x 960".to_string()));
        assert_eq!(card(&run), "Stretched 1280 x 960");
        run.on_setup("valorant", SetupAction::Colour(Colour::Vivid));
        run.on_setup("valorant", SetupAction::Quiet(true));
        let m = run.setups.iter().find(|m| m.game_id == "valorant").unwrap();
        assert_eq!((m.colour, m.quiet), (Some(Colour::Vivid), true));
        run.on_setup("valorant", SetupAction::Screen(ScreenMode::Normal));
        assert_eq!(card(&run), "Normal screen");
    }

    #[test]
    fn adding_a_game_puts_a_new_card_on_home_and_it_can_be_removed() {
        use crate::screens::{add::AddAction, setup::SetupAction};
        let mut run = flow();
        let before = run.home.games.len();
        run.apply(HomeAction::AddGame);
        run.on_add(AddAction::ChooseFile);
        assert!(run.add.path.is_some());
        run.on_add(AddAction::Name("ROCKET".to_string()));
        run.on_add(AddAction::Add);
        assert_eq!(run.screen, Screen::Home);
        assert_eq!(run.home.games.len(), before + 1);
        let new = run.home.games.last().unwrap().clone();
        assert_eq!(new.name, "ROCKET");
        assert!(run
            .setups
            .iter()
            .any(|m| m.game_id == new.id && m.removable));
        assert_eq!(run.add.path, None, "the form is empty for the next game");

        run.on_setup(&new.id, SetupAction::Remove);
        assert_eq!(run.home.games.len(), before);
        assert_eq!(run.screen, Screen::Home);
    }

    #[test]
    fn a_game_without_a_name_is_not_added() {
        use crate::screens::add::AddAction;
        let mut run = flow();
        let before = run.home.games.len();
        run.on_add(AddAction::ChooseFile);
        run.on_add(AddAction::Name("  ".to_string()));
        run.on_add(AddAction::Add);
        assert_eq!(run.home.games.len(), before);
    }

    #[test]
    fn undo_everything_asks_first_then_turns_the_switch_off() {
        use crate::screens::home::Power;
        use crate::screens::more::MoreAction;
        let mut run = flow();
        assert!(run.more.changes > 0);
        run.on_more(MoreAction::ArmUndo);
        assert!(run.more.undo_armed);
        run.on_more(MoreAction::CancelUndo);
        assert!(!run.more.undo_armed);
        assert_eq!(run.home.power, Power::On, "cancelled: nothing changed");
        run.on_more(MoreAction::ArmUndo);
        run.on_more(MoreAction::UndoEverything);
        assert_eq!((run.more.changes, run.more.undo_armed), (0, false));
        assert_eq!(run.home.power, Power::Off);
    }

    #[test]
    fn every_screen_of_the_flow_draws_headless() {
        for name in ["home", "tweaks", "setup", "add", "more"] {
            let (demo, _) = DemoOptions::from_args(&args(&["--demo", "--screen", name])).unwrap();
            let mut run = DemoRun::new(demo.unwrap());
            let ctx = eframe::egui::Context::default();
            crate::theme::install(&ctx);
            for _ in 0..2 {
                let _ = ctx.run_ui(eframe::egui::RawInput::default(), |ui| {
                    assert!(run.draw(ui), "{name} draws itself");
                });
            }
        }
    }

    // -------------------------------------------------------- pictures

    #[test]
    fn a_screenshot_is_saved_as_a_png_that_reads_back_identically() {
        let pixels = vec![
            Color32::from_rgb(0x39, 0xFF, 0x6A),
            Color32::from_rgb(0x05, 0x07, 0x05),
            Color32::from_rgb(0xFF, 0xB6, 0x27),
            Color32::from_rgb(0xFF, 0x5A, 0x4D),
            Color32::BLACK,
            Color32::WHITE,
        ];
        let image = ColorImage::new([3, 2], pixels.clone());
        let bytes = png_bytes(&image).unwrap();
        assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n", "PNG signature");

        let mut reader = png::Decoder::new(std::io::Cursor::new(&bytes))
            .read_info()
            .unwrap();
        let mut buf = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut buf).unwrap();
        assert_eq!((info.width, info.height), (3, 2));
        let back: Vec<Color32> = buf[..info.buffer_size()]
            .chunks_exact(4)
            .map(|p| Color32::from_rgba_unmultiplied(p[0], p[1], p[2], p[3]))
            .collect();
        assert_eq!(back, pixels);
    }

    #[test]
    fn an_empty_screenshot_is_an_error_not_a_broken_file() {
        let image = ColorImage::new([0, 0], vec![]);
        assert!(png_bytes(&image).is_err());
    }

    // -------------------------------------------------------- the gallery

    #[test]
    fn the_gallery_draws_headless_at_every_scale() {
        for scaling in [1.0, 1.5, 2.5] {
            let ctx = eframe::egui::Context::default();
            crate::theme::install(&ctx);
            crate::theme::set_scaling_override(&ctx, Some(scaling));
            let mut state = GalleryState::default();
            for _ in 0..3 {
                crate::theme::sync_scale(&ctx);
                let _ = ctx.run_ui(eframe::egui::RawInput::default(), |ui| {
                    gallery(ui, &mut state);
                });
            }
        }
    }
}
