//! Helpers for tests that draw without a window and click with a fake mouse.

use eframe::egui::{self, vec2, Pos2, Rect};

/// A context with the app's theme installed.
pub(crate) fn themed() -> egui::Context {
    let ctx = egui::Context::default();
    crate::theme::install(&ctx);
    ctx
}

/// One frame of input for a screen of `size` points.
pub(crate) fn input_sized(size: [f32; 2], events: Vec<egui::Event>) -> egui::RawInput {
    egui::RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(size[0], size[1]))),
        events,
        ..egui::RawInput::default()
    }
}

/// Draw with `draw` over several passes with one primary click at the centre
/// of the rectangle it returns: learn the rect, move there, press, release.
/// A draw that returns `None` (nothing to click) is drawn once and left.
pub(crate) fn click(
    ctx: &egui::Context,
    size: [f32; 2],
    mut draw: impl FnMut(&mut egui::Ui) -> Option<Rect>,
) {
    let mut target = None;
    let _ = ctx.run_ui(input_sized(size, vec![]), |ui| target = draw(ui));
    let Some(rect) = target else { return };
    let at = rect.center();
    let button = |pressed| egui::Event::PointerButton {
        pos: at,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::default(),
    };
    for events in [
        vec![egui::Event::PointerMoved(at)],
        vec![button(true)],
        vec![button(false)],
        vec![],
    ] {
        let _ = ctx.run_ui(input_sized(size, events), |ui| {
            draw(ui);
        });
    }
}

/// Assert that a sentence shown to the person is short and uses none of the
/// builder's words.
pub(crate) fn assert_plain(text: &str, max_chars: usize) {
    assert!(
        text.chars().count() <= max_chars,
        "too long to take in at a glance ({} > {max_chars}): {text}",
        text.chars().count()
    );
    for word in crate::screens::JARGON {
        assert!(
            !text.to_lowercase().contains(word),
            "{text:?} uses the word {word:?}"
        );
    }
}
