//! The look of the app: colours, pixel fonts, sizes and spacing.
//!
//! Every page and widget takes its colours and sizes from here. Nothing else
//! in the crate names a colour or a font size.
//!
//! # Crisp pixels at any Windows scaling
//!
//! A pixel font only looks right when each of its pixels covers a whole
//! number of screen pixels. Windows scaling of 125% or 150% would break that,
//! so the app does not follow it exactly: [`sync_scale`] keeps egui at a whole
//! number of screen pixels per point ([`art_scale`]). All sizes below are in
//! points and sit on each font's own grid (8 for the heading font, 11 for the
//! body font), so text and 1-point lines are sharp on every screen.

use std::sync::Arc;

use eframe::egui::{
    self, style::HandleShape, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId,
    FontTweak, Shadow, Stroke, TextStyle, Visuals,
};

// ------------------------------------------------------------ colours

/// Window background.
pub const BG: Color32 = Color32::from_rgb(0x05, 0x07, 0x05);
/// Panels, cards and resting controls.
pub const PANEL: Color32 = Color32::from_rgb(0x0B, 0x10, 0x0B);
/// A control under the pointer.
pub const PANEL_HI: Color32 = Color32::from_rgb(0x12, 0x1A, 0x12);
/// Rules and the frames of cards: quiet structure, not something to click.
pub const LINE: Color32 = Color32::from_rgb(0x1F, 0x2E, 0x1F);
/// The outline of a control at rest. Bright enough to find (3 to 1 against
/// every surface), which [`LINE`] is not.
pub const EDGE: Color32 = Color32::from_rgb(0x37, 0x7A, 0x50);
/// The accent: what is on, selected, hovered or pressed.
pub const GREEN: Color32 = Color32::from_rgb(0x39, 0xFF, 0x6A);
/// A quieter accent for small titles and links; still readable as text on
/// every surface.
pub const GREEN_DIM: Color32 = Color32::from_rgb(0x20, 0x96, 0x42);
/// Fill behind something selected or pressed.
pub const GREEN_DARK: Color32 = Color32::from_rgb(0x0F, 0x3D, 0x1C);
/// Body text.
pub const TEXT: Color32 = Color32::from_rgb(0xC9, 0xF5, 0xD3);
/// Secondary text.
pub const TEXT_DIM: Color32 = Color32::from_rgb(0x6E, 0x8F, 0x76);
/// Risk and warnings. Never decoration.
pub const AMBER: Color32 = Color32::from_rgb(0xFF, 0xB6, 0x27);
/// Errors and destructive actions. Never decoration.
pub const RED: Color32 = Color32::from_rgb(0xFF, 0x5A, 0x4D);

// ------------------------------------------------------------ sizes

/// Small capitals: buttons, tags, column titles (heading font, 1x).
pub const LABEL: f32 = 8.0;
/// Running text (body font, 1x).
pub const BODY: f32 = 11.0;
/// Page and card titles (heading font, 2x).
pub const HEAD: f32 = 16.0;
/// The one big thing on a screen (heading font, 3x).
pub const HERO: f32 = 24.0;

/// Spacing steps, in points, on a 4-point grid.
pub const S1: f32 = 4.0;
pub const S2: f32 = 8.0;
pub const S3: f32 = 12.0;
pub const S4: f32 = 16.0;
pub const S6: f32 = 24.0;

/// Width of a control's border.
pub const BORDER: f32 = 2.0;

// ------------------------------------------------------------ fonts

const PIXEL_FAMILY: &str = "pixel";
const BODY_FAMILY: &str = "body";
const PRESS_START: &str = "press-start-2p";
const DEPARTURE: &str = "departure-mono";

/// The heading font (Press Start 2P) at `size`, which should be a multiple
/// of 8: [`LABEL`], [`HEAD`] or [`HERO`].
pub fn pixel(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(PIXEL_FAMILY.into()))
}

/// The body font (Departure Mono) at [`BODY`].
pub fn body() -> FontId {
    FontId::new(BODY, FontFamily::Name(BODY_FAMILY.into()))
}

/// A bundled pixel font. Hinting and sub-pixel placement are for smooth
/// outline fonts; on a pixel font they only blur the edges.
fn pixel_font(bytes: &'static [u8]) -> Arc<FontData> {
    Arc::new(FontData::from_static(bytes).tweak(FontTweak {
        hinting: Some(false),
        subpixel_binning: Some(false),
        ..FontTweak::default()
    }))
}

fn font_definitions() -> FontDefinitions {
    let mut defs = FontDefinitions::default();
    defs.font_data.insert(
        PRESS_START.to_string(),
        pixel_font(include_bytes!("../assets/fonts/PressStart2P-Regular.ttf")),
    );
    defs.font_data.insert(
        DEPARTURE.to_string(),
        pixel_font(include_bytes!("../assets/fonts/DepartureMono-Regular.otf")),
    );

    // egui's own fonts stay as the last resort for a character neither pixel
    // font has (an unusual symbol in a hardware or adapter name).
    let fallback = defs
        .families
        .get(&FontFamily::Proportional)
        .cloned()
        .unwrap_or_default();
    let with_fallback = |first: &[&str]| -> Vec<String> {
        first
            .iter()
            .map(|s| s.to_string())
            .chain(fallback.iter().cloned())
            .collect()
    };

    defs.families.insert(
        FontFamily::Name(PIXEL_FAMILY.into()),
        with_fallback(&[PRESS_START, DEPARTURE]),
    );
    defs.families.insert(
        FontFamily::Name(BODY_FAMILY.into()),
        with_fallback(&[DEPARTURE]),
    );
    // Stock egui widgets ask for these two families by name.
    for family in [FontFamily::Proportional, FontFamily::Monospace] {
        defs.families
            .entry(family)
            .or_default()
            .insert(0, DEPARTURE.to_string());
    }
    defs
}

// ------------------------------------------------------------ visuals

fn visuals() -> Visuals {
    let mut v = Visuals::dark();
    v.panel_fill = BG;
    v.window_fill = PANEL;
    v.extreme_bg_color = BG;
    v.faint_bg_color = PANEL;
    v.code_bg_color = PANEL;
    v.weak_text_color = Some(TEXT_DIM);
    v.hyperlink_color = GREEN;
    v.warn_fg_color = AMBER;
    v.error_fg_color = RED;

    v.window_corner_radius = CornerRadius::ZERO;
    v.menu_corner_radius = CornerRadius::ZERO;
    v.window_shadow = Shadow::NONE;
    v.popup_shadow = Shadow::NONE;
    v.window_stroke = Stroke::new(BORDER, LINE);

    v.selection.bg_fill = GREEN_DARK;
    v.selection.stroke = Stroke::new(1.0, GREEN);
    v.text_cursor.stroke = Stroke::new(BORDER, GREEN);

    v.slider_trailing_fill = true;
    v.handle_shape = HandleShape::Rect { aspect_ratio: 0.5 };

    // (fill, border colour, border width, text colour) per widget state.
    let states = [
        (&mut v.widgets.noninteractive, PANEL, LINE, 1.0, TEXT),
        (&mut v.widgets.inactive, PANEL, EDGE, BORDER, TEXT),
        (&mut v.widgets.hovered, PANEL_HI, GREEN, BORDER, GREEN),
        (&mut v.widgets.active, GREEN_DARK, GREEN, BORDER, GREEN),
        (&mut v.widgets.open, PANEL_HI, GREEN, BORDER, GREEN),
    ];
    for (w, fill, border, width, text) in states {
        w.bg_fill = fill;
        w.weak_bg_fill = fill;
        w.bg_stroke = Stroke::new(width, border);
        w.fg_stroke = Stroke::new(1.0, text);
        w.corner_radius = CornerRadius::ZERO;
        // Controls must not grow when hovered: on a pixel grid that reads as
        // a jitter.
        w.expansion = 0.0;
    }
    v
}

/// How strongly two colours differ in brightness, from 1 (the same) to 21
/// (black on white), by the usual accessibility formula. Text wants at least
/// 4.5; the outline of a control at least 3.
pub fn contrast(a: Color32, b: Color32) -> f32 {
    fn luminance(c: Color32) -> f32 {
        let lin = |v: u8| {
            let s = f32::from(v) / 255.0;
            if s <= 0.04045 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * lin(c.r()) + 0.7152 * lin(c.g()) + 0.0722 * lin(c.b())
    }
    let (la, lb) = (luminance(a), luminance(b));
    (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
}

/// The colours of the window's own frame: black title bar, green title,
/// a quiet line around it.
pub fn frame_colors() -> p0und_win::windowframe::FrameColors {
    use p0und_win::windowframe::colorref;
    let pack = |c: Color32| colorref(c.r(), c.g(), c.b());
    p0und_win::windowframe::FrameColors {
        caption: pack(BG),
        text: pack(GREEN),
        border: pack(LINE),
    }
}

// ------------------------------------------------------------ install

/// Give `ctx` the app's fonts, text styles, colours and spacing. Call once,
/// before the first frame.
pub fn install(ctx: &egui::Context) {
    ctx.set_fonts(font_definitions());
    ctx.set_theme(egui::ThemePreference::Dark);
    // Both of egui's built-in themes get the same look, so the Windows
    // light/dark setting never changes the app.
    ctx.all_styles_mut(|style| {
        style.visuals = visuals();
        style.text_styles = [
            (TextStyle::Small, pixel(LABEL)),
            (TextStyle::Body, body()),
            (TextStyle::Monospace, body()),
            (TextStyle::Button, pixel(LABEL)),
            (TextStyle::Heading, pixel(HEAD)),
        ]
        .into();
        style.spacing.item_spacing = egui::vec2(S2, S2);
        style.spacing.button_padding = egui::vec2(S3, S2);
        style.spacing.indent = S4;
        style.spacing.interact_size.y = S6;
        // A solid scrollbar has its own strip beside the content. egui's
        // default floats over the content and hides its right edge.
        style.spacing.scroll = egui::style::ScrollStyle::solid();
        style.spacing.scroll.bar_width = S2;
        style.spacing.scroll.bar_inner_margin = S2;
        style.spacing.scroll.bar_outer_margin = 0.0;
    });
    // Hard edges. egui normally smooths the edge of every shape, which
    // softens the pixel look and fades a one-pixel shape (a thin rule, the
    // slash in a small zero) almost to nothing.
    ctx.tessellation_options_mut(|o| {
        o.feathering = false;
        o.round_rects_to_pixels = true;
    });
    // Ctrl +/- would set a fractional zoom and blur every pixel.
    ctx.options_mut(|o| o.zoom_with_keyboard = false);
}

// ------------------------------------------------------------ scaling

/// Screen pixels per point for a screen with this Windows scaling: always a
/// whole number, the nearest to the real scaling, halves rounding up
/// (100% and 125% give 1, 150% to 225% give 2, 250% and more give 3).
pub fn art_scale(native_pixels_per_point: f32) -> f32 {
    // Written so that NaN, zero and negative values fall through to 1.
    if native_pixels_per_point >= 2.5 {
        3.0
    } else if native_pixels_per_point >= 1.5 {
        2.0
    } else {
        1.0
    }
}

fn scaling_override_id() -> egui::Id {
    egui::Id::new("p0und-scaling-override")
}

fn window_fitted_id() -> egui::Id {
    egui::Id::new("p0und-window-fitted-at")
}

/// Behave as if Windows scaling were `windows_scaling` (1.5 for 150%)
/// whatever the screen says; `None` follows the screen again.
pub fn set_scaling_override(ctx: &egui::Context, windows_scaling: Option<f32>) {
    ctx.data_mut(|d| {
        match windows_scaling {
            Some(s) => {
                d.insert_temp(scaling_override_id(), s);
            }
            None => d.remove::<f32>(scaling_override_id()),
        };
    });
}

/// The scale the app should be at: from the override if there is one, else
/// from the screen the window is on. `None` before the screen is known.
fn target_scale(ctx: &egui::Context) -> Option<f32> {
    ctx.data(|d| d.get_temp::<f32>(scaling_override_id()))
        .or_else(|| ctx.native_pixels_per_point())
        .map(art_scale)
}

/// Keep `ctx` at a whole number of screen pixels per point. Call every pass;
/// it does nothing (and asks for no repaint) once the scale is right, and
/// follows the window when it moves to a screen with another scaling.
pub fn sync_scale(ctx: &egui::Context) {
    if let Some(scale) = target_scale(ctx) {
        ctx.set_pixels_per_point(scale);
    }
}

/// What [`sync_window`] should send this pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WindowFit {
    /// The scale is still changing: sizes sent now would be wrong.
    Wait,
    /// First fit: set the minimum size and the opening size.
    MinAndSize,
    /// The scale changed after the first fit: only the minimum follows.
    MinOnly,
    /// Already fitted at this scale.
    Done,
}

pub(crate) fn window_fit(current: f32, target: f32, fitted_at: Option<f32>) -> WindowFit {
    let same = |a: f32, b: f32| (a - b).abs() < 1e-3;
    if !same(current, target) {
        WindowFit::Wait
    } else {
        match fitted_at {
            None => WindowFit::MinAndSize,
            Some(at) if same(at, target) => WindowFit::Done,
            Some(_) => WindowFit::MinOnly,
        }
    }
}

/// Give the window its sizes in the app's own points. Call every pass, after
/// [`sync_scale`].
///
/// Windows measures a window in its own scaled units, which stop matching
/// the app's points once the scale is rounded to a whole number: at 150% a
/// "720 wide" minimum would hold only 540 points. So the sizes are sent
/// again, in points, once the scale has settled: the minimum and the opening
/// size the first time, and only the minimum when the window later moves to
/// a screen with another scale (the size the user chose is theirs).
pub fn sync_window(ctx: &egui::Context, size: [f32; 2], min_size: [f32; 2]) {
    let Some(target) = target_scale(ctx) else {
        return;
    };
    let fitted_at = ctx.data(|d| d.get_temp::<f32>(window_fitted_id()));
    let fit = window_fit(ctx.pixels_per_point(), target, fitted_at);
    if matches!(fit, WindowFit::Wait | WindowFit::Done) {
        return;
    }
    ctx.send_viewport_cmd(egui::ViewportCommand::MinInnerSize(min_size.into()));
    if fit == WindowFit::MinAndSize {
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(size.into()));
    }
    ctx.data_mut(|d| d.insert_temp(window_fitted_id(), target));
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{self, TextStyle};

    /// A frame of input from a screen with this Windows scaling.
    fn input_at(native_pixels_per_point: f32) -> egui::RawInput {
        let mut input = egui::RawInput::default();
        input
            .viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .native_pixels_per_point = Some(native_pixels_per_point);
        input
    }

    #[test]
    fn art_scale_is_a_whole_number_for_every_windows_scaling() {
        let cases = [
            (1.0, 1.0),
            (1.25, 1.0),
            (1.5, 2.0),
            (1.75, 2.0),
            (2.0, 2.0),
            (2.25, 2.0),
            (2.5, 3.0),
            (3.0, 3.0),
        ];
        for (native, want) in cases {
            assert_eq!(art_scale(native), want, "Windows scaling {native}");
        }
    }

    #[test]
    fn art_scale_survives_nonsense_input() {
        for bad in [0.0, -1.0, f32::NAN, f32::INFINITY] {
            let s = art_scale(bad);
            assert!((1.0..=3.0).contains(&s), "{bad} gave {s}");
        }
    }

    #[test]
    fn install_sets_the_pixel_fonts_and_dark_visuals() {
        let ctx = egui::Context::default();
        install(&ctx);
        let style = ctx.global_style();
        assert_eq!(style.visuals.panel_fill, BG);
        assert!(style.visuals.dark_mode);
        assert_eq!(style.text_styles[&TextStyle::Body], body());
        assert_eq!(style.text_styles[&TextStyle::Monospace], body());
        assert_eq!(style.text_styles[&TextStyle::Heading], pixel(HEAD));
        assert_eq!(style.text_styles[&TextStyle::Button], pixel(LABEL));
        assert_eq!(style.text_styles[&TextStyle::Small], pixel(LABEL));
        assert!(!ctx.options(|o| o.zoom_with_keyboard));
    }

    #[test]
    fn install_leaves_no_rounded_corners_or_shadows() {
        let ctx = egui::Context::default();
        install(&ctx);
        let v = &ctx.global_style().visuals;
        let zero = egui::CornerRadius::ZERO;
        for w in [
            &v.widgets.noninteractive,
            &v.widgets.inactive,
            &v.widgets.hovered,
            &v.widgets.active,
            &v.widgets.open,
        ] {
            assert_eq!(w.corner_radius, zero);
        }
        assert_eq!(v.window_corner_radius, zero);
        assert_eq!(v.menu_corner_radius, zero);
        assert_eq!(v.window_shadow, egui::Shadow::NONE);
        assert_eq!(v.popup_shadow, egui::Shadow::NONE);
    }

    /// Each bundled font has a cell size no other font in the list has, so
    /// these numbers prove the right file loaded and answered. If the heading
    /// font were missing the body font would stand in (about 5.1 wide at
    /// size 8, not 8); if the body font were missing egui's proportional
    /// font would (uneven widths).
    #[test]
    fn each_pixel_font_answers_with_its_own_cell_size() {
        let ctx = egui::Context::default();
        install(&ctx);
        let _ = ctx.run_ui(input_at(1.0), |_| {});
        ctx.fonts_mut(|f| {
            // Press Start 2P: every character is a square of the font size.
            for size in [LABEL, HEAD, HERO] {
                let font = pixel(size);
                for c in ['i', 'W', '0', '>'] {
                    assert_eq!(
                        f.glyph_width(&font, c),
                        size,
                        "heading font, '{c}' at {size}"
                    );
                }
                assert_eq!(f.row_height(&font), size, "heading font row at {size}");
            }
            // Departure Mono at 11: a 7 x 14 cell, whole points both ways.
            for c in ['i', 'W', '0', '>'] {
                assert_eq!(f.glyph_width(&body(), c), 7.0, "body font, '{c}'");
            }
            assert_eq!(f.row_height(&body()), 14.0);
            for font in [body(), pixel(LABEL)] {
                assert!(
                    f.has_glyphs(&font, "P0UND tweaks >_ 0123456789 [x] %:/.-"),
                    "{font:?} is missing basic characters"
                );
            }
        });
    }

    /// Stock egui widgets ask for the proportional and monospace families;
    /// both must give the body font, not egui's default.
    #[test]
    fn stock_widget_text_uses_the_body_font() {
        let ctx = egui::Context::default();
        install(&ctx);
        let _ = ctx.run_ui(input_at(1.0), |_| {});
        ctx.fonts_mut(|f| {
            for font in [FontId::proportional(BODY), FontId::monospace(BODY)] {
                assert_eq!(f.glyph_width(&font, 'i'), 7.0, "{font:?}");
                assert_eq!(f.glyph_width(&font, 'W'), 7.0, "{font:?}");
            }
        });
    }

    #[test]
    fn sync_scale_makes_pixels_per_point_whole() {
        for (native, want) in [(1.0, 1.0), (1.25, 1.0), (1.5, 2.0), (1.75, 2.0), (2.5, 3.0)] {
            let ctx = egui::Context::default();
            install(&ctx);
            let _ = ctx.run_ui(input_at(native), |_| {});
            sync_scale(&ctx);
            let _ = ctx.run_ui(input_at(native), |_| {});
            let got = ctx.pixels_per_point();
            assert!(
                (got - want).abs() < 1e-4,
                "Windows scaling {native}: {got} pixels per point, wanted {want}"
            );
        }
    }

    #[test]
    fn sync_scale_settles_and_stops_asking_for_repaints() {
        let ctx = egui::Context::default();
        install(&ctx);
        let _ = ctx.run_ui(input_at(1.25), |_| {});
        sync_scale(&ctx);
        let _ = ctx.run_ui(input_at(1.25), |_| {});
        let settled = ctx.zoom_factor();
        // Already at the right scale: calling again must change nothing.
        sync_scale(&ctx);
        let _ = ctx.run_ui(input_at(1.25), |_| {});
        assert_eq!(ctx.zoom_factor(), settled);
    }

    #[test]
    fn a_scaling_override_wins_over_the_screens_own_scaling() {
        let ctx = egui::Context::default();
        install(&ctx);
        let settle = |ctx: &egui::Context| {
            let _ = ctx.run_ui(input_at(1.0), |_| {});
            sync_scale(ctx);
            let _ = ctx.run_ui(input_at(1.0), |_| {});
            ctx.pixels_per_point()
        };
        assert!(
            (settle(&ctx) - 1.0).abs() < 1e-4,
            "no override: the screen's 100%"
        );

        set_scaling_override(&ctx, Some(1.5));
        assert!(
            (settle(&ctx) - 2.0).abs() < 1e-4,
            "as if Windows were at 150%"
        );

        set_scaling_override(&ctx, Some(3.0));
        assert!((settle(&ctx) - 3.0).abs() < 1e-4);

        set_scaling_override(&ctx, None);
        assert!((settle(&ctx) - 1.0).abs() < 1e-4, "override removed");
    }

    // -------------------------------------------------------- window fit

    #[test]
    fn the_window_is_fitted_once_the_scale_has_settled() {
        // Still on the way to the target scale: sizes sent now would be
        // converted with the wrong scale.
        assert_eq!(window_fit(1.25, 1.0, None), WindowFit::Wait);
        // Settled and never fitted: set the minimum and the opening size.
        assert_eq!(window_fit(1.0, 1.0, None), WindowFit::MinAndSize);
        // Fitted at this scale already: nothing more to send, ever.
        assert_eq!(window_fit(1.0, 1.0, Some(1.0)), WindowFit::Done);
        // Moved to a screen with another scale: the minimum must follow, but
        // the size the user chose is theirs.
        assert_eq!(window_fit(2.0, 2.0, Some(1.0)), WindowFit::MinOnly);
        // Tiny float error in the settled scale still counts as settled.
        assert_eq!(window_fit(2.000_000_2, 2.0, None), WindowFit::MinAndSize);
    }

    /// The window commands `ctx` asked for in a pass.
    fn commands(out: &egui::FullOutput) -> Vec<egui::ViewportCommand> {
        out.viewport_output
            .get(&egui::ViewportId::ROOT)
            .map(|v| v.commands.clone())
            .unwrap_or_default()
    }

    /// Run passes the way the app does (`sync_scale`, then `sync_window`,
    /// then draw) and collect every window command sent.
    fn fit_passes(ctx: &egui::Context, native: f32, passes: usize) -> Vec<egui::ViewportCommand> {
        let mut sent = Vec::new();
        for _ in 0..passes {
            let out = ctx.run_ui(input_at(native), |ui| {
                sync_scale(ui.ctx());
                sync_window(ui.ctx(), [960.0, 640.0], [720.0, 480.0]);
            });
            sent.extend(commands(&out));
        }
        sent
    }

    #[test]
    fn at_150_percent_the_window_is_sized_in_points_after_the_scale_settles() {
        let ctx = egui::Context::default();
        install(&ctx);
        let sent = fit_passes(&ctx, 1.5, 4);
        assert!((ctx.pixels_per_point() - 2.0).abs() < 1e-4);
        let min = egui::ViewportCommand::MinInnerSize(egui::vec2(720.0, 480.0));
        let size = egui::ViewportCommand::InnerSize(egui::vec2(960.0, 640.0));
        assert_eq!(sent.iter().filter(|c| **c == min).count(), 1, "{sent:?}");
        assert_eq!(sent.iter().filter(|c| **c == size).count(), 1, "{sent:?}");
        // And nothing more on later passes.
        assert!(fit_passes(&ctx, 1.5, 3).is_empty());
    }

    #[test]
    fn moving_to_a_screen_with_another_scale_updates_only_the_minimum() {
        let ctx = egui::Context::default();
        install(&ctx);
        fit_passes(&ctx, 1.0, 3);
        let sent = fit_passes(&ctx, 2.0, 4);
        assert_eq!(
            sent,
            vec![egui::ViewportCommand::MinInnerSize(egui::vec2(
                720.0, 480.0
            ))],
            "the user's window size is left alone"
        );
    }

    // -------------------------------------------------------- contrast

    #[test]
    fn contrast_matches_known_values() {
        assert!((contrast(Color32::WHITE, Color32::BLACK) - 21.0).abs() < 0.01);
        assert!((contrast(Color32::BLACK, Color32::WHITE) - 21.0).abs() < 0.01);
        assert!((contrast(GREEN, GREEN) - 1.0).abs() < 1e-6);
    }

    /// Every text colour on every surface it can sit on: at least 4.5 to 1,
    /// the usual bar for small text.
    #[test]
    fn text_is_readable_on_every_surface() {
        for (surface, name) in [(BG, "BG"), (PANEL, "PANEL"), (PANEL_HI, "PANEL_HI")] {
            for (ink, ink_name) in [
                (TEXT, "TEXT"),
                (TEXT_DIM, "TEXT_DIM"),
                (GREEN, "GREEN"),
                (GREEN_DIM, "GREEN_DIM"),
                (AMBER, "AMBER"),
                (RED, "RED"),
            ] {
                let c = contrast(ink, surface);
                assert!(c >= 4.5, "{ink_name} on {name} is only {c:.2} to 1");
            }
        }
        // The solid green button carries dark text.
        assert!(contrast(BG, GREEN) >= 4.5);
    }

    /// The outline of a control that is not being touched must still be easy
    /// to see (3 to 1), and must change clearly when hovered.
    #[test]
    fn control_outlines_stand_out_and_hover_is_a_clear_change() {
        for (surface, name) in [(BG, "BG"), (PANEL, "PANEL"), (PANEL_HI, "PANEL_HI")] {
            let c = contrast(EDGE, surface);
            assert!(c >= 3.0, "EDGE on {name} is only {c:.2} to 1");
        }
        assert!(
            contrast(GREEN, EDGE) >= 3.0,
            "hover (GREEN) against idle (EDGE)"
        );
        let style_ctx = egui::Context::default();
        install(&style_ctx);
        let v = &style_ctx.global_style().visuals;
        assert_eq!(v.widgets.inactive.bg_stroke.color, EDGE);
        assert_eq!(v.widgets.hovered.bg_stroke.color, GREEN);
    }

    /// Edge smoothing fades a one-pixel shape almost to nothing, and softens
    /// every edge. Pixel art wants neither.
    #[test]
    fn shapes_are_drawn_with_hard_edges() {
        let ctx = egui::Context::default();
        assert!(
            ctx.tessellation_options(|o| o.feathering),
            "egui smooths by default"
        );
        install(&ctx);
        assert!(!ctx.tessellation_options(|o| o.feathering));
        assert!(ctx.tessellation_options(|o| o.round_rects_to_pixels));
    }

    #[test]
    fn the_window_frame_wears_the_same_colours_as_the_inside() {
        use p0und_win::windowframe::colorref;
        let f = frame_colors();
        assert_eq!(f.caption, colorref(BG.r(), BG.g(), BG.b()));
        assert_eq!(f.text, colorref(GREEN.r(), GREEN.g(), GREEN.b()));
        assert_eq!(f.border, colorref(LINE.r(), LINE.g(), LINE.b()));
    }

    #[test]
    fn scrollbars_take_their_own_space_instead_of_covering_content() {
        let ctx = egui::Context::default();
        install(&ctx);
        assert!(!ctx.global_style().spacing.scroll.floating);
    }

    #[test]
    fn text_sizes_sit_on_each_fonts_pixel_grid() {
        // Press Start 2P is drawn on an 8 px grid, Departure Mono on 11 px.
        for size in [LABEL, HEAD, HERO] {
            assert_eq!(size % 8.0, 0.0, "pixel font size {size}");
        }
        assert_eq!(BODY % 11.0, 0.0);
    }
}
