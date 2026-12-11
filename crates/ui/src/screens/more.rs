//! More: undo everything, and the way to the expert tools.

use eframe::egui::{RichText, Ui};

use super::{heading, page, Shown};
use crate::theme::{S2, S6, TEXT, TEXT_DIM};
use crate::widgets;

pub const TOOLS_NOTE: &str = "Speed tests and details about this PC.";
/// Asked before everything is undone.
pub const SURE: &str = "Are you sure? Every tweak will be turned off.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoreModel {
    /// How many changes the app has made to this PC that are still in place.
    pub changes: usize,
    /// UNDO EVERYTHING was pressed and is waiting for yes or no.
    pub undo_armed: bool,
    /// The background part is not running, so what is in place is unknown.
    pub offline: bool,
    pub version: String,
}

impl MoreModel {
    /// What undoing would do, with how much there is to undo.
    pub fn undo_sentence(&self) -> String {
        if self.offline {
            return "p0undUI is not running in the background.".to_string();
        }
        match self.changes {
            0 => "Nothing to undo.".to_string(),
            1 => "Puts 1 change back the way it was.".to_string(),
            n => format!("Puts all {n} changes back the way they were."),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoreAction {
    Back,
    /// UNDO EVERYTHING was pressed: ask "are you sure?".
    ArmUndo,
    CancelUndo,
    /// The person said yes.
    UndoEverything,
    /// Open the expert tools.
    Tools,
}

pub fn more(ui: &mut Ui, model: &MoreModel) -> Shown<MoreAction> {
    page(ui, "MORE", MoreAction::Back, |ui, shown| {
        heading(ui, "UNDO", &model.undo_sentence());
        if model.undo_armed {
            ui.label(RichText::new(SURE).color(TEXT));
            ui.add_space(S2);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = S2;
                let yes = widgets::button_danger(ui, "YES, UNDO");
                shown.mark("yes", &yes);
                if yes.clicked() {
                    shown.action = Some(MoreAction::UndoEverything);
                }
                let no = widgets::button(ui, "NO");
                shown.mark("no", &no);
                if no.clicked() {
                    shown.action = Some(MoreAction::CancelUndo);
                }
            });
        } else {
            let undo = ui
                .add_enabled_ui(model.changes > 0, |ui| {
                    widgets::button_danger(ui, "UNDO EVERYTHING")
                })
                .inner;
            shown.mark("undo", &undo);
            if undo.clicked() {
                shown.action = Some(MoreAction::ArmUndo);
            }
        }

        ui.add_space(S6);
        heading(ui, "EXPERT TOOLS", TOOLS_NOTE);
        let tools = widgets::link(ui, "OPEN TOOLS");
        shown.mark("tools", &tools);
        if tools.clicked() {
            shown.action = Some(MoreAction::Tools);
        }

        ui.add_space(S6);
        ui.label(RichText::new(format!("{} {}", widgets::WORDMARK, model.version)).color(TEXT_DIM));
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
    fn click_on(m: &MoreModel, key: &str) -> Vec<MoreAction> {
        let ctx = themed();
        let mut actions = Vec::new();
        click(&ctx, SIZE, |ui| {
            let shown = more(ui, m);
            actions.extend(shown.action);
            shown.hit(key)
        });
        actions
    }

    /// Draw once and return everything that was laid out.
    fn layout(m: &MoreModel, size: [f32; 2]) -> Shown<MoreAction> {
        let ctx = themed();
        let mut shown = Shown::default();
        for _ in 0..2 {
            let _ = ctx.run_ui(input_sized(size, vec![]), |ui| shown = more(ui, m));
        }
        shown
    }

    fn screen(size: [f32; 2]) -> Rect {
        Rect::from_min_size(
            eframe::egui::Pos2::ZERO,
            eframe::egui::vec2(size[0], size[1]),
        )
    }

    fn model(changes: usize, undo_armed: bool) -> MoreModel {
        MoreModel {
            changes,
            undo_armed,
            offline: false,
            version: "1.0.0".to_string(),
        }
    }

    #[test]
    fn the_words_on_the_screen_are_short_and_plain() {
        assert_plain(TOOLS_NOTE, 48);
        assert_plain(SURE, 48);
        for changes in [0, 1, 6, 250] {
            assert_plain(&model(changes, false).undo_sentence(), 48);
        }
    }

    #[test]
    fn the_undo_sentence_says_how_much_there_is_to_undo() {
        assert_eq!(model(0, false).undo_sentence(), "Nothing to undo.");
        assert_eq!(
            model(1, false).undo_sentence(),
            "Puts 1 change back the way it was."
        );
        assert_eq!(
            model(6, false).undo_sentence(),
            "Puts all 6 changes back the way they were."
        );
    }

    #[test]
    fn undo_asks_first_and_only_then_undoes() {
        assert_eq!(
            click_on(&model(6, false), "undo"),
            vec![MoreAction::ArmUndo]
        );
        let armed = model(6, true);
        assert!(
            layout(&armed, SIZE).hit("undo").is_none(),
            "the first button gives way to yes and no"
        );
        assert_eq!(click_on(&armed, "yes"), vec![MoreAction::UndoEverything]);
        assert_eq!(click_on(&armed, "no"), vec![MoreAction::CancelUndo]);
    }

    #[test]
    fn with_nothing_to_undo_the_button_does_nothing() {
        assert!(click_on(&model(0, false), "undo").is_empty());
    }

    #[test]
    fn the_expert_tools_are_one_link_away() {
        assert_eq!(click_on(&model(6, false), "tools"), vec![MoreAction::Tools]);
    }

    #[test]
    fn back_goes_back() {
        assert_eq!(click_on(&model(0, false), "back"), vec![MoreAction::Back]);
    }

    #[test]
    fn everything_fits_the_smallest_window() {
        for m in [model(6, false), model(6, true)] {
            let shown = layout(&m, MIN_WINDOW_SIZE);
            for (key, rect) in &shown.hits {
                assert!(
                    screen(MIN_WINDOW_SIZE).contains_rect(*rect),
                    "{key} at {rect:?}"
                );
            }
        }
    }

    #[test]
    fn with_no_helper_running_it_does_not_claim_there_is_nothing_to_undo() {
        let m = MoreModel {
            offline: true,
            ..model(0, false)
        };
        assert_eq!(
            m.undo_sentence(),
            "p0undUI is not running in the background."
        );
    }
}
