//! The app's screens.
//!
//! [`home`] is the whole app for most people. The others are each one step
//! away from it and each do one thing: [`tweaks`] (choose what the switch
//! turns on), [`setup`] (how one game starts), [`add`] (add a game) and
//! [`more`] (undo everything, expert tools).
//!
//! Every screen is a pure view: it draws a model and reports what the person
//! asked for. None of them talks to the background part of the app.
//!
//! # Rules every screen follows
//!
//! * one job per screen (home has two), and little to look at;
//! * one short sentence in plain words per control, with none of the words
//!   in [`JARGON`];
//! * nothing is shown that the person cannot act on;
//! * details and expert options are folded away, never up front.

use eframe::egui::{self, vec2, Align, Layout, Margin, Rect, Response, RichText, Ui};

use crate::theme::{self, BG, GREEN_DIM, LABEL, S1, S2, S4, S6, TEXT_DIM};
use crate::widgets;

pub mod add;
pub mod home;
pub mod more;
pub mod setup;
pub mod tweaks;

/// Which screen is showing.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Screen {
    #[default]
    Home,
    Tweaks,
    /// The setup of the game with this id.
    Setup(String),
    Add,
    More,
}

/// Words that mean something only to whoever built the app. No screen says
/// them.
pub const JARGON: [&str; 9] = [
    "agent", "journal", "elevat", "standing", "session", "pipe", "revert", "registry", "driver",
];

/// Width of the single column the screens other than home are laid out in:
/// narrow enough to read at a glance, with empty space either side.
pub const COLUMN_W: f32 = 520.0;

/// What one pass of a screen produced: the request, if any, and where its
/// controls ended up, by name.
#[derive(Debug, Clone, PartialEq)]
pub struct Shown<A> {
    pub action: Option<A>,
    pub hits: Vec<(String, Rect)>,
}

impl<A> Default for Shown<A> {
    fn default() -> Self {
        Shown {
            action: None,
            hits: Vec::new(),
        }
    }
}

impl<A> Shown<A> {
    /// Where the control called `key` was drawn, if it was.
    pub fn hit(&self, key: &str) -> Option<Rect> {
        self.hits.iter().find(|(k, _)| k == key).map(|(_, r)| *r)
    }

    /// Remember where a control was drawn.
    pub(crate) fn mark(&mut self, key: impl Into<String>, response: &Response) {
        self.hits.push((key.into(), response.rect));
    }
}

/// The frame of every screen but home: `< BACK` in the corner, the title,
/// and `body` in one centred column that scrolls if it must. A click on
/// back reports `back`.
pub(crate) fn page<A>(
    ui: &mut Ui,
    title: &str,
    back: A,
    body: impl FnOnce(&mut Ui, &mut Shown<A>),
) -> Shown<A> {
    let mut shown = Shown::default();
    egui::CentralPanel::default_margins()
        .frame(
            egui::Frame::new()
                .fill(BG)
                .inner_margin(Margin::same(S6 as i8)),
        )
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            let back_link = widgets::back(ui);
            shown.mark("back", &back_link);
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let room = ui.available_width();
                    let width = room.min(COLUMN_W);
                    let pad = ((room - width) / 2.0).floor();
                    ui.horizontal_top(|ui| {
                        if pad > 0.0 {
                            ui.add_space(pad);
                        }
                        ui.allocate_ui_with_layout(
                            vec2(width, 0.0),
                            Layout::top_down(Align::Min),
                            |ui| {
                                ui.set_width(width);
                                ui.add_space(S4);
                                widgets::page_title(ui, title);
                                body(ui, &mut shown);
                                ui.add_space(S6);
                            },
                        );
                    });
                });
            if back_link.clicked() {
                shown.action = Some(back);
            }
        });
    shown
}

/// The start of one group of controls: a small title and, under it, one
/// sentence saying what the group is for.
pub(crate) fn heading(ui: &mut Ui, title: &str, note: &str) {
    ui.label(
        RichText::new(title)
            .font(theme::pixel(LABEL))
            .color(GREEN_DIM),
    );
    ui.add_space(S1 + 2.0);
    ui.label(RichText::new(note).color(TEXT_DIM));
    ui.add_space(S2);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{click, input_sized, themed};

    const SIZE: [f32; 2] = [960.0, 640.0];

    #[test]
    fn a_page_reports_back_and_runs_its_body_in_a_centred_column() {
        let ctx = themed();
        let mut got = Vec::new();
        let mut column = Rect::NOTHING;
        click(&ctx, SIZE, |ui| {
            let shown = page(ui, "MORE", "went back", |ui, _| column = ui.max_rect());
            got.extend(shown.action);
            shown.hit("back")
        });
        assert_eq!(got, vec!["went back"]);
        assert_eq!(column.width(), COLUMN_W);
        let middle = SIZE[0] / 2.0;
        assert!((column.center().x - middle).abs() <= 1.0, "{column:?}");
    }

    #[test]
    fn a_page_narrower_than_the_column_uses_the_width_it_has() {
        let ctx = themed();
        let mut width = 0.0;
        let _ = ctx.run_ui(input_sized([400.0, 480.0], vec![]), |ui| {
            page(ui, "MORE", (), |ui, _| width = ui.max_rect().width());
        });
        assert!(width > 0.0 && width < COLUMN_W, "{width}");
    }

    #[test]
    fn hits_are_looked_up_by_name() {
        let mut shown: Shown<()> = Shown::default();
        assert_eq!(shown.hit("x"), None);
        let r = Rect::from_min_size(egui::pos2(1.0, 2.0), vec2(3.0, 4.0));
        shown.hits.push(("x".to_string(), r));
        assert_eq!(shown.hit("x"), Some(r));
    }
}
