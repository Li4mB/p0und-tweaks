//! The home screen: one switch and the games.
//!
//! This is the whole app for most people, so it follows three rules:
//!
//! * two jobs only: turn the tweaks on or off, and play a game;
//! * one short sentence in plain words under the switch, nothing else to
//!   read;
//! * everything else (choosing tweaks, setting a game up, tools) is one
//!   step away behind a link, never on this screen.
//!
//! The screen is a pure view: it draws a [`HomeModel`] and reports what the
//! person asked for as a [`HomeAction`]. It never talks to the agent itself.

use eframe::egui::{self, vec2, Align, Layout, Margin, Rect, RichText, Ui};

use crate::theme::{self, BG, GREEN, HEAD, LABEL, S1, S2, S3, S4, S6, TEXT, TEXT_DIM};
use crate::widgets;

/// Whether the tweaks are on, as far as the home screen needs to know.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Power {
    Off,
    On,
    /// Being switched to this state; the switch is locked until it is done.
    Changing(bool),
    /// The background part of the app is not running, so nothing can be
    /// switched.
    NotRunning,
}

/// One game on the home screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameTile {
    pub id: String,
    /// As shown, in capitals: `FORTNITE`.
    pub name: String,
    /// How it will start, in a few plain words: `Stretched 1440 x 1080`.
    pub setup: String,
    /// It is running right now.
    pub playing: bool,
}

/// One more thing worth knowing while the switch is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HomeNote {
    #[default]
    None,
    /// Some tweaks only take effect after a restart.
    Restart,
    /// A game is running; the tweaks that stay on are applied (switch on)
    /// or put back (switch off) when it ends.
    AfterGame,
    /// This many ticked tweaks could not be turned on.
    SomeFailed(usize),
    /// The switch is on, but nothing is ticked.
    NothingPicked,
}

/// Everything the home screen shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HomeModel {
    pub power: Power,
    pub games: Vec<GameTile>,
    pub note: HomeNote,
    /// Games can be added: ADD A GAME is shown.
    pub can_add: bool,
    /// Something that went wrong, in plain words.
    pub notice: Option<String>,
}

impl HomeModel {
    /// The one sentence under the switch.
    pub fn sentence(&self) -> String {
        let fixed = match (self.power, self.note) {
            (Power::Off, HomeNote::AfterGame) => "Off. The rest stops after your game.",
            (Power::Off, _) => "Turn on to set your PC up for games.",
            (Power::Changing(_), _) => "One moment...",
            (Power::NotRunning, _) => "p0undUI is not running in the background.",
            (Power::On, HomeNote::None) => "On. Your PC is tuned for games.",
            (Power::On, HomeNote::NothingPicked) => "On, but no tweaks are picked.",
            (Power::On, HomeNote::Restart) => "On. Restart your PC to finish.",
            (Power::On, HomeNote::AfterGame) => "On. The rest starts after your game.",
            (Power::On, HomeNote::SomeFailed(1)) => "On, but 1 tweak could not be turned on.",
            (Power::On, HomeNote::SomeFailed(n)) => {
                return format!("On, but {n} tweaks could not be turned on.");
            }
        };
        fixed.to_string()
    }
}

/// What the person asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HomeAction {
    /// Turn the tweaks on (`true`) or off.
    TurnTweaks(bool),
    /// Start the game with this id.
    Play(String),
    /// Open the setup of the game with this id.
    Setup(String),
    /// Open the list of tweaks.
    ChooseTweaks,
    AddGame,
    /// Open everything else.
    More,
    /// Start the background part of the app.
    StartHelper,
}

/// What one pass of the screen produced: the request, if any, and where the
/// controls ended up (used by tests, and by anything that needs to point at
/// one).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HomeResponse {
    pub action: Option<HomeAction>,
    pub switch: Option<Rect>,
    pub start: Option<Rect>,
    pub choose: Option<Rect>,
    pub more: Option<Rect>,
    pub add: Option<Rect>,
    pub notice: Option<Rect>,
    /// (game id, its PLAY button), for games that are not being played.
    pub play: Vec<(String, Rect)>,
    /// (game id, its SETUP link).
    pub setup: Vec<(String, Rect)>,
}

/// Width of a game's card.
const TILE_W: f32 = 200.0;

fn caption(ui: &mut Ui, text: &str) {
    ui.label(
        RichText::new(text)
            .font(theme::pixel(LABEL))
            .color(TEXT_DIM),
    );
}

/// Draw the home screen over the whole window.
pub fn home(ui: &mut Ui, model: &HomeModel) -> HomeResponse {
    let mut out = HomeResponse::default();
    egui::CentralPanel::default_margins()
        .frame(
            egui::Frame::new()
                .fill(BG)
                .inner_margin(Margin::same(S6 as i8)),
        )
        .show(ui, |ui| {
            // Every gap on this screen is chosen here, not left to defaults.
            ui.spacing_mut().item_spacing.y = 0.0;
            ui.horizontal(|ui| {
                widgets::wordmark(ui);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let more = widgets::link(ui, "MORE");
                    out.more = Some(more.rect);
                    if more.clicked() {
                        out.action = Some(HomeAction::More);
                    }
                });
            });
            // With room to spare the content sits in the middle of the
            // window instead of hugging the top. Its height is only known
            // after it is drawn, so last pass's height is used.
            let height_id = egui::Id::new("p0und-home-content-height");
            let view = ui.available_height();
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let last = ui.ctx().data(|d| d.get_temp::<f32>(height_id));
                    if let Some(last) = last {
                        ui.add_space(((view - last) / 2.0).floor().max(0.0));
                    }
                    let top = ui.cursor().top();
                    power(ui, model, &mut out);
                    games(ui, model, &mut out);
                    let used = ui.cursor().top() - top;
                    if last.is_none_or(|l| (l - used).abs() > 0.5) {
                        ui.ctx().data_mut(|d| d.insert_temp(height_id, used));
                        // Redo this pass with the height known, so the content never
                        // shows at the top first and then jumps.
                        ui.ctx().request_discard("home content height");
                    }
                });
        });
    out
}

/// The switch, its sentence and the one link under it.
fn power(ui: &mut Ui, model: &HomeModel, out: &mut HomeResponse) {
    ui.add_space(S2);
    ui.vertical_centered(|ui| {
        caption(ui, "TWEAKS");
        ui.add_space(S2);
        let (mut on, usable) = match model.power {
            Power::Off => (false, true),
            Power::On => (true, true),
            Power::Changing(to) => (to, false),
            Power::NotRunning => (false, false),
        };
        let switch = widgets::switch_big(ui, &mut on, usable);
        out.switch = Some(switch.rect);
        if switch.changed() {
            out.action = Some(HomeAction::TurnTweaks(on));
        }
        ui.add_space(S3);
        ui.label(RichText::new(model.sentence()).color(TEXT));
        ui.add_space(S2);
        if model.power == Power::NotRunning {
            let start = widgets::button_primary(ui, "START IT");
            out.start = Some(start.rect);
            if start.clicked() {
                out.action = Some(HomeAction::StartHelper);
            }
        } else {
            let choose = widgets::link(ui, "CHOOSE TWEAKS");
            out.choose = Some(choose.rect);
            if choose.clicked() {
                out.action = Some(HomeAction::ChooseTweaks);
            }
        }
    });
}

/// The games, as a centred row of cards that wraps when there are many.
fn games(ui: &mut Ui, model: &HomeModel, out: &mut HomeResponse) {
    ui.add_space(S6);
    let room = ui.available_width();
    let per_row = (((room + S4) / (TILE_W + S4)).floor() as usize).max(1);
    for row in model.games.chunks(per_row) {
        let row_w = row.len() as f32 * TILE_W + (row.len() - 1) as f32 * S4;
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = S4;
            let pad = ((room - row_w) / 2.0).floor();
            if pad > 0.0 {
                ui.add_space(pad);
            }
            for game in row {
                ui.allocate_ui_with_layout(vec2(TILE_W, 0.0), Layout::top_down(Align::Min), |ui| {
                    ui.set_width(TILE_W);
                    game_tile(ui, game, out);
                });
            }
        });
        ui.add_space(S4);
    }
    if model.can_add {
        ui.vertical_centered(|ui| {
            let add = widgets::link(ui, "ADD A GAME");
            out.add = Some(add.rect);
            if add.clicked() {
                out.action = Some(HomeAction::AddGame);
            }
        });
        ui.add_space(S4);
    }
    if let Some(notice) = &model.notice {
        let top = ui.cursor().top();
        widgets::note(ui, notice, widgets::Tone::Warn);
        out.notice = Some(Rect::from_min_max(
            egui::pos2(ui.min_rect().left(), top),
            egui::pos2(ui.min_rect().right(), ui.cursor().top()),
        ));
        ui.add_space(S4);
    }
}

fn game_tile(ui: &mut Ui, game: &GameTile, out: &mut HomeResponse) {
    widgets::panel(ui, None, |ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        ui.label(
            RichText::new(&game.name)
                .font(theme::pixel(HEAD))
                .color(TEXT),
        );
        ui.add_space(S1 + S1);
        ui.label(RichText::new(&game.setup).color(TEXT_DIM));
        ui.add_space(S3);
        if game.playing {
            // Same height as the button it replaces, so the card keeps its
            // shape.
            ui.allocate_ui_with_layout(
                vec2(ui.available_width(), 48.0),
                Layout::centered_and_justified(egui::Direction::LeftToRight),
                |ui| {
                    ui.label(
                        RichText::new("PLAYING")
                            .font(theme::pixel(HEAD))
                            .color(GREEN),
                    );
                },
            );
        } else {
            let play = widgets::button_big(ui, "PLAY");
            out.play.push((game.id.clone(), play.rect));
            if play.clicked() {
                out.action = Some(HomeAction::Play(game.id.clone()));
            }
        }
        ui.add_space(S2);
        let setup = widgets::link(ui, "SETUP");
        out.setup.push((game.id.clone(), setup.rect));
        if setup.clicked() {
            out.action = Some(HomeAction::Setup(game.id.clone()));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{click, input_sized, themed};
    use crate::MIN_WINDOW_SIZE;

    const SIZE: [f32; 2] = [960.0, 640.0];

    fn tile(id: &str, name: &str) -> GameTile {
        GameTile {
            id: id.to_string(),
            name: name.to_string(),
            setup: "Normal screen".to_string(),
            playing: false,
        }
    }

    fn model(power: Power) -> HomeModel {
        HomeModel {
            power,
            games: vec![tile("fortnite", "FORTNITE"), tile("valorant", "VALORANT")],
            note: HomeNote::None,
            can_add: true,
            notice: None,
        }
    }

    /// Click whatever `pick` chooses from the screen's layout and return the
    /// actions the screen reported.
    fn click_and_collect(
        m: &HomeModel,
        pick: impl Fn(&HomeResponse) -> Option<eframe::egui::Rect>,
    ) -> Vec<HomeAction> {
        let ctx = themed();
        let mut actions = Vec::new();
        click(&ctx, SIZE, |ui| {
            let r = home(ui, m);
            actions.extend(r.action.clone());
            pick(&r)
        });
        actions
    }

    // -------------------------------------------------------- words

    #[test]
    fn the_sentence_under_the_switch_says_what_is_going_on() {
        assert_eq!(
            model(Power::Off).sentence(),
            "Turn on to set your PC up for games."
        );
        assert_eq!(
            model(Power::On).sentence(),
            "On. Your PC is tuned for games."
        );
        assert_eq!(model(Power::Changing(true)).sentence(), "One moment...");
        assert_eq!(
            model(Power::NotRunning).sentence(),
            "p0undUI is not running in the background."
        );
    }

    #[test]
    fn every_sentence_is_short_and_in_plain_words() {
        // Words that mean something only to whoever built the app.
        let jargon = [
            "agent", "journal", "elevat", "standing", "session", "pipe", "revert",
        ];
        for power in [
            Power::Off,
            Power::On,
            Power::Changing(true),
            Power::NotRunning,
        ] {
            let s = model(power).sentence();
            assert!(
                s.chars().count() <= 48,
                "too long to take in at a glance: {s}"
            );
            for word in jargon {
                assert!(!s.to_lowercase().contains(word), "{s:?} uses {word:?}");
            }
        }
    }

    #[test]
    fn while_on_the_sentence_can_carry_one_more_thing_to_know() {
        let with = |note| {
            HomeModel {
                note,
                ..model(Power::On)
            }
            .sentence()
        };
        assert_eq!(with(HomeNote::Restart), "On. Restart your PC to finish.");
        assert_eq!(
            with(HomeNote::AfterGame),
            "On. The rest starts after your game."
        );
        assert_eq!(
            with(HomeNote::SomeFailed(1)),
            "On, but 1 tweak could not be turned on."
        );
        assert_eq!(
            with(HomeNote::SomeFailed(3)),
            "On, but 3 tweaks could not be turned on."
        );
        for note in [
            HomeNote::Restart,
            HomeNote::AfterGame,
            HomeNote::SomeFailed(12),
        ] {
            crate::testkit::assert_plain(&with(note), 48);
        }
        // Off is off, whatever else is going on.
        let off = HomeModel {
            note: HomeNote::Restart,
            ..model(Power::Off)
        }
        .sentence();
        assert_eq!(off, "Turn on to set your PC up for games.");
    }

    #[test]
    fn add_a_game_is_offered_only_when_games_can_be_added() {
        let ctx = themed();
        let mut m = model(Power::On);
        let mut add = None;
        let _ = ctx.run_ui(input_sized(SIZE, vec![]), |ui| add = home(ui, &m).add);
        assert!(add.is_some());
        m.can_add = false;
        let _ = ctx.run_ui(input_sized(SIZE, vec![]), |ui| add = home(ui, &m).add);
        assert!(add.is_none(), "a link that leads nowhere is not shown");
    }

    #[test]
    fn something_that_went_wrong_is_said_under_the_games() {
        let ctx = themed();
        let mut m = model(Power::On);
        let mut notice = None;
        let _ = ctx.run_ui(input_sized(SIZE, vec![]), |ui| notice = home(ui, &m).notice);
        assert!(notice.is_none());
        m.notice = Some("Fortnite's shortcut was not found.".to_string());
        for _ in 0..2 {
            let _ = ctx.run_ui(input_sized(SIZE, vec![]), |ui| notice = home(ui, &m).notice);
        }
        assert!(notice.is_some());
    }

    // -------------------------------------------------------- the switch

    #[test]
    fn clicking_the_switch_asks_for_the_opposite_state() {
        let on = click_and_collect(&model(Power::Off), |r| r.switch);
        assert_eq!(on, vec![HomeAction::TurnTweaks(true)]);
        let off = click_and_collect(&model(Power::On), |r| r.switch);
        assert_eq!(off, vec![HomeAction::TurnTweaks(false)]);
    }

    #[test]
    fn the_switch_cannot_be_used_while_changing_or_when_nothing_is_running() {
        for power in [Power::Changing(true), Power::NotRunning] {
            let got = click_and_collect(&model(power), |r| r.switch);
            assert!(got.is_empty(), "{power:?}: {got:?}");
        }
    }

    #[test]
    fn when_nothing_is_running_one_button_offers_to_start_it() {
        let got = click_and_collect(&model(Power::NotRunning), |r| r.start);
        assert_eq!(got, vec![HomeAction::StartHelper]);
        // And that button exists only then.
        let ctx = themed();
        let mut start = None;
        let _ = ctx.run_ui(input_sized(SIZE, vec![]), |ui| {
            start = home(ui, &model(Power::On)).start
        });
        assert!(start.is_none());
    }

    // -------------------------------------------------------- the games

    #[test]
    fn play_starts_that_game() {
        let got = click_and_collect(&model(Power::On), |r| {
            r.play
                .iter()
                .find(|(id, _)| id == "valorant")
                .map(|(_, rect)| *rect)
        });
        assert_eq!(got, vec![HomeAction::Play("valorant".to_string())]);
    }

    #[test]
    fn a_game_that_is_being_played_has_no_play_button() {
        let mut m = model(Power::On);
        m.games[0].playing = true;
        let ctx = themed();
        let mut plays = Vec::new();
        let _ = ctx.run_ui(input_sized(SIZE, vec![]), |ui| plays = home(ui, &m).play);
        let ids: Vec<&str> = plays.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, vec!["valorant"]);
    }

    #[test]
    fn the_links_lead_to_the_three_places_one_step_away() {
        let m = model(Power::On);
        assert_eq!(
            click_and_collect(&m, |r| r.choose),
            vec![HomeAction::ChooseTweaks]
        );
        assert_eq!(click_and_collect(&m, |r| r.more), vec![HomeAction::More]);
        assert_eq!(click_and_collect(&m, |r| r.add), vec![HomeAction::AddGame]);
        let setup = click_and_collect(&m, |r| {
            r.setup
                .iter()
                .find(|(id, _)| id == "fortnite")
                .map(|(_, rect)| *rect)
        });
        assert_eq!(setup, vec![HomeAction::Setup("fortnite".to_string())]);
    }

    // -------------------------------------------------------- fit

    #[test]
    fn nothing_is_reported_when_nothing_is_clicked() {
        let ctx = themed();
        for _ in 0..3 {
            let mut action = None;
            let _ = ctx.run_ui(input_sized(SIZE, vec![]), |ui| {
                action = home(ui, &model(Power::On)).action
            });
            assert_eq!(action, None);
        }
    }

    #[test]
    fn the_switch_and_every_play_button_fit_in_the_smallest_window() {
        let ctx = themed();
        let screen = eframe::egui::Rect::from_min_size(
            eframe::egui::Pos2::ZERO,
            eframe::egui::vec2(MIN_WINDOW_SIZE[0], MIN_WINDOW_SIZE[1]),
        );
        let mut r = HomeResponse::default();
        for _ in 0..2 {
            let _ = ctx.run_ui(input_sized(MIN_WINDOW_SIZE, vec![]), |ui| {
                r = home(ui, &model(Power::On))
            });
        }
        assert!(
            screen.contains_rect(r.switch.unwrap()),
            "switch at {:?}",
            r.switch
        );
        assert_eq!(r.play.len(), 2);
        for (id, rect) in &r.play {
            assert!(screen.contains_rect(*rect), "{id} PLAY at {rect:?}");
        }
    }

    #[test]
    fn with_room_to_spare_the_content_sits_in_the_middle_of_the_window() {
        let ctx = themed();
        let mut r = HomeResponse::default();
        for _ in 0..4 {
            let _ = ctx.run_ui(input_sized(SIZE, vec![]), |ui| {
                r = home(ui, &model(Power::On))
            });
        }
        // From the top of the switch to the bottom of the last link.
        let (top, bottom) = (r.switch.unwrap().top(), r.add.unwrap().bottom());
        let above = top;
        let below = SIZE[1] - bottom;
        assert!(
            (above - below).abs() <= 48.0,
            "space above the switch {above}, below the last link {below}"
        );
        assert!(
            above >= 120.0,
            "the content is no longer pinned to the top: {above}"
        );
    }

    #[test]
    fn it_draws_with_no_games_one_game_and_a_great_many() {
        let ctx = themed();
        for n in [0usize, 1, 3, 12] {
            let m = HomeModel {
                note: HomeNote::None,
                can_add: true,
                notice: None,
                power: Power::Off,
                games: (0..n)
                    .map(|i| {
                        tile(
                            &format!("g{i}"),
                            &format!("GAME NUMBER {i} WITH A LONG NAME"),
                        )
                    })
                    .collect(),
            };
            for size in [SIZE, MIN_WINDOW_SIZE] {
                let _ = ctx.run_ui(input_sized(size, vec![]), |ui| {
                    home(ui, &m);
                });
            }
        }
    }

    #[test]
    fn a_long_name_stays_inside_its_card() {
        let ctx = themed();
        // The longest name a game can be given, with and without spaces.
        let m = HomeModel {
            games: vec![
                tile("custom-1", &"W".repeat(24)),
                tile("custom-2", "COUNTER STRIKE GLOBAL OF"),
                tile("fortnite", "FORTNITE"),
            ],
            ..model(Power::Off)
        };
        let mut r = HomeResponse::default();
        for _ in 0..2 {
            let _ = ctx.run_ui(input_sized(SIZE, vec![]), |ui| r = home(ui, &m));
        }
        assert_eq!(r.play.len(), 3);
        for (id, rect) in &r.play {
            assert!(
                rect.width() <= TILE_W,
                "{id}: PLAY is {} wide",
                rect.width()
            );
        }
        // Side by side, in order, a gap apart: no card pushed into the next.
        for pair in r.play.windows(2) {
            let (left, right) = (pair[0].1, pair[1].1);
            assert!(
                left.right() < right.left(),
                "{} at {left:?} runs into {} at {right:?}",
                pair[0].0,
                pair[1].0
            );
            assert_eq!(right.left() - left.left(), TILE_W + S4);
        }
    }

    #[test]
    fn off_and_on_each_have_one_more_thing_they_can_say() {
        let with = |power, note| {
            HomeModel {
                note,
                ..model(power)
            }
            .sentence()
        };
        let waiting = with(Power::Off, HomeNote::AfterGame);
        assert_eq!(waiting, "Off. The rest stops after your game.");
        let empty = with(Power::On, HomeNote::NothingPicked);
        assert_eq!(empty, "On, but no tweaks are picked.");
        for s in [waiting, empty] {
            crate::testkit::assert_plain(&s, 48);
        }
    }
}
