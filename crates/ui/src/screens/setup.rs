//! Game setup: how one game starts.
//!
//! Three plain choices: the screen (normal or stretched, and how wide),
//! the colours, and whether other apps are slowed down while playing.

use eframe::egui::{vec2, Ui};

use super::{heading, page, Shown};
use crate::theme::{S2, S6};
use crate::widgets;

pub const SCREEN_NOTE: &str = "Stretched is wider. Black bars keep the shape.";
pub const COLOUR_NOTE: &str = "Vivid makes colours stronger in this game.";
pub const QUIET_NOTE: &str = "Slows coding apps down while you play.";

/// How the game fills the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenMode {
    /// The screen's own size.
    Normal,
    /// A narrower picture pulled out to fill the screen.
    Stretched,
    /// A narrower picture in the middle, with black bars either side.
    BlackBars,
}

impl ScreenMode {
    pub const ALL: [ScreenMode; 3] = [
        ScreenMode::Normal,
        ScreenMode::Stretched,
        ScreenMode::BlackBars,
    ];

    fn key(self) -> &'static str {
        match self {
            ScreenMode::Normal => "screen:normal",
            ScreenMode::Stretched => "screen:stretched",
            ScreenMode::BlackBars => "screen:bars",
        }
    }

    fn label(self) -> &'static str {
        match self {
            ScreenMode::Normal => "NORMAL",
            ScreenMode::Stretched => "STRETCHED",
            ScreenMode::BlackBars => "BLACK BARS",
        }
    }
}

/// How strong the colours are while this game is in front.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Colour {
    Normal,
    Vivid,
    Max,
}

impl Colour {
    pub const ALL: [Colour; 3] = [Colour::Normal, Colour::Vivid, Colour::Max];

    fn key(self) -> &'static str {
        match self {
            Colour::Normal => "normal",
            Colour::Vivid => "vivid",
            Colour::Max => "max",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Colour::Normal => "NORMAL",
            Colour::Vivid => "VIVID",
            Colour::Max => "MAX",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupModel {
    pub game_id: String,
    /// As shown, in capitals: `FORTNITE`.
    pub name: String,
    pub screen: ScreenMode,
    /// The widths this screen can stretch to, as shown: `1440 x 1080`.
    pub sizes: Vec<String>,
    pub size: Option<String>,
    /// `None` when this PC cannot change colours: the choice is left out.
    pub colour: Option<Colour>,
    pub quiet: bool,
    /// The person added this game, so they can remove it.
    pub removable: bool,
    /// This PC can switch to a stretched screen.
    pub can_stretch: bool,
    /// This PC can slow other apps down while playing.
    pub can_quiet: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetupAction {
    Back,
    /// Choose how the game fills the screen.
    Screen(ScreenMode),
    Size(String),
    Colour(Colour),
    Quiet(bool),
    Remove,
}

pub fn setup(ui: &mut Ui, model: &SetupModel) -> Shown<SetupAction> {
    page(ui, &model.name, SetupAction::Back, |ui, shown| {
        if model.can_stretch {
            heading(ui, "SCREEN", SCREEN_NOTE);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = S2;
                for mode in ScreenMode::ALL {
                    let selected = model.screen == mode;
                    let pick = widgets::choice(ui, selected, mode.label());
                    shown.mark(mode.key(), &pick);
                    if pick.clicked() && !selected {
                        shown.action = Some(SetupAction::Screen(mode));
                    }
                }
            });
            if model.screen != ScreenMode::Normal && !model.sizes.is_empty() {
                ui.add_space(S2);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(S2, S2);
                    for size in &model.sizes {
                        let selected = model.size.as_ref() == Some(size);
                        let pick = widgets::choice(ui, selected, size);
                        shown.mark(format!("size:{size}"), &pick);
                        if pick.clicked() && !selected {
                            shown.action = Some(SetupAction::Size(size.clone()));
                        }
                    }
                });
            }
        }

        if let Some(current) = model.colour {
            if model.can_stretch {
                ui.add_space(S6);
            }
            heading(ui, "COLOURS", COLOUR_NOTE);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = S2;
                for colour in Colour::ALL {
                    let selected = current == colour;
                    let pick = widgets::choice(ui, selected, colour.label());
                    shown.mark(format!("colour:{}", colour.key()), &pick);
                    if pick.clicked() && !selected {
                        shown.action = Some(SetupAction::Colour(colour));
                    }
                }
            });
        }

        if model.can_quiet {
            ui.add_space(S6);
            heading(ui, "QUIET MODE", QUIET_NOTE);
            let mut quiet = model.quiet;
            let toggle = widgets::switch(ui, &mut quiet, true);
            shown.mark("quiet", &toggle);
            if toggle.changed() {
                shown.action = Some(SetupAction::Quiet(quiet));
            }
        }

        if model.removable {
            ui.add_space(S6);
            let remove = widgets::button_danger(ui, "REMOVE THIS GAME");
            shown.mark("remove", &remove);
            if remove.clicked() {
                shown.action = Some(SetupAction::Remove);
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{assert_plain, click, input_sized, themed};
    use crate::MIN_WINDOW_SIZE;
    use eframe::egui::Rect;

    const SIZE: [f32; 2] = [960.0, 640.0];

    /// Click the control named `key` and return the actions reported.
    fn click_on(m: &SetupModel, key: &str) -> Vec<SetupAction> {
        let ctx = themed();
        let mut actions = Vec::new();
        click(&ctx, SIZE, |ui| {
            let shown = setup(ui, m);
            actions.extend(shown.action.clone());
            shown.hit(key)
        });
        actions
    }

    /// Draw once and return everything that was laid out.
    fn layout(m: &SetupModel, size: [f32; 2]) -> Shown<SetupAction> {
        let ctx = themed();
        let mut shown = Shown::default();
        for _ in 0..2 {
            let _ = ctx.run_ui(input_sized(size, vec![]), |ui| shown = setup(ui, m));
        }
        shown
    }

    fn screen(size: [f32; 2]) -> Rect {
        Rect::from_min_size(
            eframe::egui::Pos2::ZERO,
            eframe::egui::vec2(size[0], size[1]),
        )
    }

    fn model() -> SetupModel {
        SetupModel {
            game_id: "fortnite".to_string(),
            name: "FORTNITE".to_string(),
            screen: ScreenMode::Stretched,
            sizes: vec!["1440 x 1080".to_string(), "1280 x 960".to_string()],
            size: Some("1440 x 1080".to_string()),
            colour: Some(Colour::Normal),
            quiet: false,
            removable: false,
            can_stretch: true,
            can_quiet: true,
        }
    }

    #[test]
    fn what_this_pc_cannot_do_is_left_off_the_screen() {
        let mut m = model();
        m.can_stretch = false;
        m.can_quiet = false;
        let shown = layout(&m, SIZE);
        for key in [
            "screen:normal",
            "screen:stretched",
            "size:1440 x 1080",
            "quiet",
        ] {
            assert!(
                shown.hit(key).is_none(),
                "{key} is shown though it cannot be used"
            );
        }
        assert!(shown.hit("colour:vivid").is_some());
    }

    #[test]
    fn the_words_on_the_screen_are_short_and_plain() {
        for s in [SCREEN_NOTE, COLOUR_NOTE, QUIET_NOTE] {
            assert_plain(s, 48);
        }
    }

    #[test]
    fn the_screen_choice_switches_between_normal_and_stretched() {
        assert_eq!(
            click_on(&model(), "screen:normal"),
            vec![SetupAction::Screen(ScreenMode::Normal)]
        );
        let mut m = model();
        m.screen = ScreenMode::Normal;
        assert_eq!(
            click_on(&m, "screen:stretched"),
            vec![SetupAction::Screen(ScreenMode::Stretched)]
        );
    }

    #[test]
    fn black_bars_is_a_third_way_to_fill_the_screen_and_it_has_sizes_too() {
        let mut m = model();
        assert_eq!(
            click_on(&m, "screen:bars"),
            vec![SetupAction::Screen(ScreenMode::BlackBars)]
        );
        m.screen = ScreenMode::BlackBars;
        assert!(layout(&m, SIZE).hit("size:1280 x 960").is_some());
        assert!(click_on(&m, "screen:bars").is_empty());
        assert_eq!(
            click_on(&m, "screen:stretched"),
            vec![SetupAction::Screen(ScreenMode::Stretched)]
        );
    }

    #[test]
    fn choosing_what_is_already_chosen_asks_for_nothing() {
        assert!(click_on(&model(), "screen:stretched").is_empty());
        assert!(click_on(&model(), "size:1440 x 1080").is_empty());
        assert!(click_on(&model(), "colour:normal").is_empty());
    }

    #[test]
    fn sizes_are_offered_only_for_a_stretched_screen() {
        assert_eq!(
            click_on(&model(), "size:1280 x 960"),
            vec![SetupAction::Size("1280 x 960".to_string())]
        );
        let mut m = model();
        m.screen = ScreenMode::Normal;
        assert!(layout(&m, SIZE).hit("size:1280 x 960").is_none());
    }

    #[test]
    fn colours_are_three_choices_and_only_where_the_pc_can_do_it() {
        assert_eq!(
            click_on(&model(), "colour:vivid"),
            vec![SetupAction::Colour(Colour::Vivid)]
        );
        assert_eq!(
            click_on(&model(), "colour:max"),
            vec![SetupAction::Colour(Colour::Max)]
        );
        let mut m = model();
        m.colour = None;
        let shown = layout(&m, SIZE);
        for key in ["colour:normal", "colour:vivid", "colour:max"] {
            assert!(
                shown.hit(key).is_none(),
                "{key} is shown though it cannot be used"
            );
        }
    }

    #[test]
    fn quiet_mode_is_a_switch() {
        assert_eq!(click_on(&model(), "quiet"), vec![SetupAction::Quiet(true)]);
        let mut m = model();
        m.quiet = true;
        assert_eq!(click_on(&m, "quiet"), vec![SetupAction::Quiet(false)]);
    }

    #[test]
    fn only_a_game_the_person_added_can_be_removed() {
        assert!(layout(&model(), SIZE).hit("remove").is_none());
        let mut m = model();
        m.removable = true;
        assert_eq!(click_on(&m, "remove"), vec![SetupAction::Remove]);
    }

    #[test]
    fn back_goes_back() {
        assert_eq!(click_on(&model(), "back"), vec![SetupAction::Back]);
    }

    #[test]
    fn every_choice_fits_the_smallest_window() {
        let shown = layout(&model(), MIN_WINDOW_SIZE);
        for key in [
            "screen:normal",
            "screen:stretched",
            "size:1440 x 1080",
            "colour:vivid",
            "quiet",
        ] {
            let r = shown.hit(key).unwrap_or_else(|| panic!("{key} is missing"));
            assert!(screen(MIN_WINDOW_SIZE).contains_rect(r), "{key} at {r:?}");
        }
    }

    #[test]
    fn it_draws_with_no_sizes_and_with_many() {
        for n in [0usize, 14] {
            let mut m = model();
            m.sizes = (0..n)
                .map(|i| format!("{} x 1080", 1000 + i * 40))
                .collect();
            m.size = None;
            layout(&m, MIN_WINDOW_SIZE);
        }
    }
}
