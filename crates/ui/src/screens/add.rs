//! Add a game: pick its program, give it a name.

use eframe::egui::{self, pos2, Rect, RichText, Ui};

use super::{heading, page, Shown};
use crate::theme::{GREEN, S2, S3, S4, S6, TEXT};
use crate::widgets::{self, Tone};

pub const INTRO: &str = "Pick the game's program. It ends in .exe.";
pub const NAME_NOTE: &str = "The name shown on its card.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddModel {
    /// The program that was picked, once one has been.
    pub path: Option<String>,
    pub name: String,
    /// Why the game cannot be added, in plain words.
    pub problem: Option<String>,
}

impl AddModel {
    pub fn can_add(&self) -> bool {
        self.path.is_some() && !self.name.trim().is_empty()
    }

    /// The picked program without its folders: `rocket.exe`.
    pub fn file_name(&self) -> Option<&str> {
        self.path
            .as_deref()
            .and_then(|p| p.rsplit(['\\', '/']).next())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AddAction {
    Back,
    /// Open the file picker.
    ChooseFile,
    /// The name was edited to this.
    Name(String),
    Add,
}

pub fn add(ui: &mut Ui, model: &AddModel) -> Shown<AddAction> {
    page(ui, "ADD A GAME", AddAction::Back, |ui, shown| {
        ui.label(RichText::new(INTRO).color(TEXT));
        ui.add_space(S3);
        ui.horizontal(|ui| {
            let choose = if model.path.is_none() {
                widgets::button_primary(ui, "CHOOSE FILE")
            } else {
                widgets::button(ui, "CHANGE FILE")
            };
            shown.mark("choose", &choose);
            if choose.clicked() {
                shown.action = Some(AddAction::ChooseFile);
            }
            if let Some(file) = model.file_name() {
                ui.add_space(S2);
                ui.label(RichText::new(file).color(GREEN));
            }
        });

        // The name and the ADD button appear once there is a file: one
        // thing to do at a time.
        if model.path.is_some() {
            ui.add_space(S6);
            heading(ui, "NAME", NAME_NOTE);
            let mut name = model.name.clone();
            let field = ui.add(
                egui::TextEdit::singleline(&mut name)
                    .desired_width(280.0)
                    .char_limit(p0und_core::games::MAX_NAME),
            );
            shown.mark("name", &field);
            if field.changed() {
                shown.action = Some(AddAction::Name(name));
            }
            ui.add_space(S4);
            let add = ui
                .add_enabled_ui(model.can_add(), |ui| {
                    widgets::button_primary(ui, "ADD GAME")
                })
                .inner;
            shown.mark("add", &add);
            if add.clicked() {
                shown.action = Some(AddAction::Add);
            }
        }

        if let Some(problem) = &model.problem {
            ui.add_space(S4);
            let top = ui.cursor().top();
            widgets::note(ui, problem, Tone::Bad);
            let drawn = Rect::from_min_max(
                pos2(ui.min_rect().left(), top),
                pos2(ui.min_rect().right(), ui.cursor().top()),
            );
            shown.hits.push(("problem".to_string(), drawn));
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
    fn click_on(m: &AddModel, key: &str) -> Vec<AddAction> {
        let ctx = themed();
        let mut actions = Vec::new();
        click(&ctx, SIZE, |ui| {
            let shown = add(ui, m);
            actions.extend(shown.action.clone());
            shown.hit(key)
        });
        actions
    }

    /// Draw once and return everything that was laid out.
    fn layout(m: &AddModel, size: [f32; 2]) -> Shown<AddAction> {
        let ctx = themed();
        let mut shown = Shown::default();
        for _ in 0..2 {
            let _ = ctx.run_ui(input_sized(size, vec![]), |ui| shown = add(ui, m));
        }
        shown
    }

    fn screen(size: [f32; 2]) -> Rect {
        Rect::from_min_size(
            eframe::egui::Pos2::ZERO,
            eframe::egui::vec2(size[0], size[1]),
        )
    }

    fn empty() -> AddModel {
        AddModel {
            path: None,
            name: String::new(),
            problem: None,
        }
    }

    fn chosen() -> AddModel {
        AddModel {
            path: Some(r"D:\Games\Rocket\rocket.exe".to_string()),
            name: "ROCKET".to_string(),
            problem: None,
        }
    }

    #[test]
    fn the_words_on_the_screen_are_short_and_plain() {
        assert_plain(INTRO, 48);
        assert_plain(NAME_NOTE, 48);
    }

    #[test]
    fn at_first_there_is_one_thing_to_do_choose_the_file() {
        let shown = layout(&empty(), SIZE);
        assert!(shown.hit("choose").is_some());
        assert!(shown.hit("name").is_none(), "the name comes after the file");
        assert!(shown.hit("add").is_none());
        assert_eq!(click_on(&empty(), "choose"), vec![AddAction::ChooseFile]);
    }

    #[test]
    fn with_a_file_and_a_name_the_game_can_be_added() {
        assert!(chosen().can_add());
        assert_eq!(click_on(&chosen(), "add"), vec![AddAction::Add]);
    }

    #[test]
    fn a_game_without_a_name_cannot_be_added() {
        let mut m = chosen();
        m.name = "   ".to_string();
        assert!(!m.can_add());
        assert!(click_on(&m, "add").is_empty());
    }

    #[test]
    fn the_file_is_shown_by_its_name_not_its_whole_path() {
        assert_eq!(chosen().file_name(), Some("rocket.exe"));
        assert_eq!(empty().file_name(), None);
    }

    #[test]
    fn typing_in_the_name_reports_the_new_name() {
        let ctx = themed();
        let m = chosen();
        let mut actions = Vec::new();
        // Click the field to put the cursor in it, then type one letter.
        click(&ctx, SIZE, |ui| add(ui, &m).hit("name"));
        let typed = vec![eframe::egui::Event::Text("S".to_string())];
        let _ = ctx.run_ui(input_sized(SIZE, typed), |ui| {
            actions.extend(add(ui, &m).action)
        });
        assert_eq!(actions.len(), 1, "{actions:?}");
        let AddAction::Name(new) = &actions[0] else {
            panic!("expected a new name, got {actions:?}");
        };
        assert!(new.contains('S') && new.len() == m.name.len() + 1, "{new}");
    }

    #[test]
    fn a_problem_is_shown_in_plain_sight() {
        let mut m = chosen();
        m.problem = Some("That file is not a program.".to_string());
        assert!(layout(&m, SIZE).hit("problem").is_some());
        assert!(layout(&chosen(), SIZE).hit("problem").is_none());
    }

    #[test]
    fn back_goes_back() {
        assert_eq!(click_on(&empty(), "back"), vec![AddAction::Back]);
    }

    #[test]
    fn everything_fits_the_smallest_window() {
        let shown = layout(&chosen(), MIN_WINDOW_SIZE);
        for key in ["choose", "name", "add"] {
            let r = shown.hit(key).unwrap_or_else(|| panic!("{key} is missing"));
            assert!(screen(MIN_WINDOW_SIZE).contains_rect(r), "{key} at {r:?}");
        }
    }
}
