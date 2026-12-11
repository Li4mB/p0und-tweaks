//! Choose tweaks: tick what the big switch turns on.
//!
//! A short list of plain names, one tick each, and one button that picks a
//! sensible set. Anything risky, or that needs a restart, is folded away
//! under EXPERT TWEAKS so the simple list stays short and safe.

use eframe::egui::{RichText, Ui};

use super::{page, Shown};
use crate::theme::{S2, S3, S4, TEXT, TEXT_DIM};
use crate::widgets::{self, Tone};

/// The one sentence at the top.
pub const INTRO: &str = "Tick what the big switch turns on.";
/// The button that picks a sensible set.
pub const RECOMMENDED: &str = "USE RECOMMENDED";
/// The one sentence above the expert tweaks.
pub const EXPERT_NOTE: &str = "These change more. Some need a restart.";

/// One tweak in the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TweakItem {
    pub id: String,
    /// What it does, in plain words: `Stop Windows updating while you play`.
    pub name: String,
    /// A word or two of caution, shown as a tag: `Needs a restart`.
    pub hint: Option<String>,
    pub on: bool,
    /// Folded away under EXPERT TWEAKS.
    pub expert: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TweaksModel {
    pub items: Vec<TweakItem>,
    /// The expert fold is open.
    pub expert_open: bool,
}

impl TweaksModel {
    /// How many tweaks are ticked, of how many: `3 of 11 picked`. ("On" would
    /// be untrue while the switch is off.)
    pub fn summary(&self) -> String {
        let on = self.items.iter().filter(|i| i.on).count();
        format!("{on} of {} picked", self.items.len())
    }

    pub fn expert_count(&self) -> usize {
        self.items.iter().filter(|i| i.expert).count()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TweaksAction {
    Back,
    /// Tick (`on`) or untick the tweak with this id.
    Set {
        id: String,
        on: bool,
    },
    UseRecommended,
    /// Open or close the expert fold.
    ToggleExpert,
}

pub fn tweaks(ui: &mut Ui, model: &TweaksModel) -> Shown<TweaksAction> {
    page(ui, "CHOOSE TWEAKS", TweaksAction::Back, |ui, shown| {
        ui.label(RichText::new(INTRO).color(TEXT));
        ui.add_space(S3);
        ui.horizontal(|ui| {
            let recommended = widgets::button(ui, RECOMMENDED);
            shown.mark("recommended", &recommended);
            if recommended.clicked() {
                shown.action = Some(TweaksAction::UseRecommended);
            }
            ui.add_space(S2);
            ui.label(RichText::new(model.summary()).color(TEXT_DIM));
        });
        ui.add_space(S4);
        for item in model.items.iter().filter(|i| !i.expert) {
            row(ui, item, shown);
        }
        let experts = model.expert_count();
        if experts > 0 {
            ui.add_space(S4);
            let verb = if model.expert_open { "HIDE" } else { "SHOW" };
            let fold = widgets::link(ui, &format!("{verb} EXPERT TWEAKS ({experts})"));
            shown.mark("expert", &fold);
            if fold.clicked() {
                shown.action = Some(TweaksAction::ToggleExpert);
            }
            if model.expert_open {
                ui.add_space(S2);
                ui.label(RichText::new(EXPERT_NOTE).color(TEXT_DIM));
                ui.add_space(S3);
                for item in model.items.iter().filter(|i| i.expert) {
                    row(ui, item, shown);
                }
            }
        }
    })
}

fn row(ui: &mut Ui, item: &TweakItem, shown: &mut Shown<TweaksAction>) {
    ui.horizontal(|ui| {
        let mut on = item.on;
        let tick = widgets::checkbox(ui, &mut on, &item.name);
        shown.mark(format!("tweak:{}", item.id), &tick);
        if tick.changed() {
            shown.action = Some(TweaksAction::Set {
                id: item.id.clone(),
                on,
            });
        }
        if let Some(hint) = &item.hint {
            widgets::badge(ui, &hint.to_uppercase(), Tone::Warn);
        }
    });
    ui.add_space(S2);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{assert_plain, click, input_sized, themed};
    use crate::MIN_WINDOW_SIZE;
    use eframe::egui::Rect;

    const SIZE: [f32; 2] = [960.0, 640.0];

    /// Click the control named `key` and return the actions reported.
    fn click_on(m: &TweaksModel, key: &str) -> Vec<TweaksAction> {
        let ctx = themed();
        let mut actions = Vec::new();
        click(&ctx, SIZE, |ui| {
            let shown = tweaks(ui, m);
            actions.extend(shown.action.clone());
            shown.hit(key)
        });
        actions
    }

    /// Draw once and return everything that was laid out.
    fn layout(m: &TweaksModel, size: [f32; 2]) -> Shown<TweaksAction> {
        let ctx = themed();
        let mut shown = Shown::default();
        for _ in 0..2 {
            let _ = ctx.run_ui(input_sized(size, vec![]), |ui| shown = tweaks(ui, m));
        }
        shown
    }

    fn screen(size: [f32; 2]) -> Rect {
        Rect::from_min_size(
            eframe::egui::Pos2::ZERO,
            eframe::egui::vec2(size[0], size[1]),
        )
    }

    fn item(id: &str, name: &str, on: bool, expert: bool) -> TweakItem {
        TweakItem {
            id: id.to_string(),
            name: name.to_string(),
            hint: expert.then(|| "Needs a restart".to_string()),
            on,
            expert,
        }
    }

    fn model(expert_open: bool) -> TweaksModel {
        TweaksModel {
            items: vec![
                item("rec", "Stop background game recording", true, false),
                item("mouse", "Turn off mouse acceleration", false, false),
                item("hags", "Faster graphics scheduling", false, true),
            ],
            expert_open,
        }
    }

    #[test]
    fn the_words_on_the_screen_are_short_and_plain() {
        assert_plain(INTRO, 48);
        assert_plain(EXPERT_NOTE, 48);
        assert_plain(RECOMMENDED, 24);
    }

    #[test]
    fn ticking_a_tweak_asks_for_the_opposite_of_what_it_is() {
        assert_eq!(
            click_on(&model(false), "tweak:mouse"),
            vec![TweaksAction::Set {
                id: "mouse".to_string(),
                on: true
            }]
        );
        assert_eq!(
            click_on(&model(false), "tweak:rec"),
            vec![TweaksAction::Set {
                id: "rec".to_string(),
                on: false
            }]
        );
    }

    #[test]
    fn one_button_picks_the_recommended_set() {
        assert_eq!(
            click_on(&model(false), "recommended"),
            vec![TweaksAction::UseRecommended]
        );
    }

    #[test]
    fn expert_tweaks_stay_folded_away_until_asked_for() {
        let closed = layout(&model(false), SIZE);
        assert!(closed.hit("tweak:rec").is_some());
        assert!(
            closed.hit("tweak:hags").is_none(),
            "an expert tweak is not shown up front"
        );
        assert_eq!(
            click_on(&model(false), "expert"),
            vec![TweaksAction::ToggleExpert]
        );

        let open = layout(&model(true), SIZE);
        assert!(open.hit("tweak:hags").is_some());
        assert_eq!(
            click_on(&model(true), "tweak:hags"),
            vec![TweaksAction::Set {
                id: "hags".to_string(),
                on: true
            }]
        );
    }

    #[test]
    fn with_no_expert_tweaks_there_is_no_fold() {
        let mut m = model(false);
        m.items.retain(|i| !i.expert);
        assert!(layout(&m, SIZE).hit("expert").is_none());
    }

    #[test]
    fn back_goes_back() {
        assert_eq!(click_on(&model(false), "back"), vec![TweaksAction::Back]);
    }

    #[test]
    fn the_summary_counts_what_is_on() {
        assert_eq!(model(false).summary(), "1 of 3 picked");
        assert_eq!(model(false).expert_count(), 1);
    }

    #[test]
    fn the_first_tweaks_and_the_button_fit_the_smallest_window() {
        let shown = layout(&model(false), MIN_WINDOW_SIZE);
        for key in ["back", "recommended", "tweak:rec", "tweak:mouse"] {
            let r = shown.hit(key).unwrap_or_else(|| panic!("{key} is missing"));
            assert!(screen(MIN_WINDOW_SIZE).contains_rect(r), "{key} at {r:?}");
        }
    }

    #[test]
    fn it_draws_with_no_tweaks_and_with_a_great_many() {
        for n in [0usize, 60] {
            let m = TweaksModel {
                items: (0..n)
                    .map(|i| {
                        item(
                            &format!("t{i}"),
                            &"A VERY LONG TWEAK NAME ".repeat(6),
                            i % 2 == 0,
                            i % 3 == 0,
                        )
                    })
                    .collect(),
                expert_open: true,
            };
            layout(&m, MIN_WINDOW_SIZE);
        }
    }
}
