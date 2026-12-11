//! The app's own controls, drawn in the pixel style of [`crate::theme`].
//!
//! Pages use these instead of egui's stock widgets. Each one takes its
//! colours and sizes from the theme, keeps to whole points, and animates only
//! while something is changing.
//!
//! Everything is painted from axis-aligned rectangles on whole points. A
//! diagonal or a half-point edge would be smoothed by the renderer, which is
//! exactly the blur a pixel look must not have.

use std::sync::Arc;

use eframe::egui::{
    self, pos2, vec2, Color32, CursorIcon, FontId, Galley, Margin, Painter, Pos2, Rect, Response,
    RichText, Sense, Shape, Ui, Vec2, WidgetInfo, WidgetType,
};

use crate::theme::{
    self, AMBER, BG, BORDER, EDGE, GREEN, GREEN_DARK, GREEN_DIM, LABEL, LINE, PANEL, PANEL_HI, RED,
    S1, S2, S3, TEXT, TEXT_DIM,
};

/// How long a hover or press takes to show, in seconds.
pub const FAST: f32 = 0.08;
/// How long a switch, a selection or a page change takes, in seconds.
pub const SLOW: f32 = 0.14;

// "Smooth" means quick: nothing here is something the user waits for.
const _: () = assert!(FAST > 0.0 && FAST <= 0.1 && SLOW > FAST && SLOW <= 0.2);

/// Height of a button and of a tab's clickable area, in points.
const CONTROL_H: f32 = 24.0;
/// Narrowest a button gets, so a two-letter label is still easy to hit.
const MIN_BUTTON_W: f32 = 48.0;

// ------------------------------------------------------------ geometry

/// The rectangles a bordered box is painted from. No two of them overlap, so
/// a faded (disabled) box never shows a darker patch.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Notched {
    /// Everything inside the border.
    pub fill: Rect,
    /// The border: top, bottom, left, right.
    pub border: [Rect; 4],
}

/// Split `rect` into a fill and four border strips `border` points wide.
///
/// With `notch`, each corner loses one `border`-sized cell, which is the
/// one-step rounded corner of pixel art. Without it the box is a plain frame.
/// The rect is snapped to whole points first, and the border is clamped to
/// what a small rect can hold.
pub(crate) fn notched(rect: Rect, notch: bool, border: f32) -> Notched {
    let empty = Rect::from_min_size(Pos2::ZERO, Vec2::ZERO);
    if !rect.is_finite() || !border.is_finite() || rect.width() <= 0.0 || rect.height() <= 0.0 {
        return Notched {
            fill: empty,
            border: [empty; 4],
        };
    }
    let (x0, y0) = (rect.left().round(), rect.top().round());
    let (x1, y1) = (rect.right().round(), rect.bottom().round());
    let room = ((x1 - x0).min(y1 - y0) / 2.0).floor().max(0.0);
    let b = border.round().clamp(0.0, room);
    // The top and bottom strips give up the corner cells when notched, and
    // own them when not; the side strips always run between the two.
    let s = if notch { b } else { 0.0 };
    Notched {
        fill: Rect::from_min_max(pos2(x0 + b, y0 + b), pos2(x1 - b, y1 - b)),
        border: [
            Rect::from_min_max(pos2(x0 + s, y0), pos2(x1 - s, y0 + b)),
            Rect::from_min_max(pos2(x0 + s, y1 - b), pos2(x1 - s, y1)),
            Rect::from_min_max(pos2(x0, y0 + b), pos2(x0 + b, y1 - b)),
            Rect::from_min_max(pos2(x1 - b, y0 + b), pos2(x1, y1 - b)),
        ],
    }
}

/// The shapes of a box, for painting now or into a reserved slot later.
fn box_shapes(rect: Rect, notch: bool, border: f32, fill: Color32, edge: Color32) -> Vec<Shape> {
    let n = notched(rect, notch, border);
    let mut shapes = Vec::with_capacity(5);
    shapes.push(Shape::rect_filled(n.fill, 0.0, fill));
    shapes.extend(n.border.map(|r| Shape::rect_filled(r, 0.0, edge)));
    shapes
}

fn paint_box(painter: &Painter, rect: Rect, notch: bool, fill: Color32, edge: Color32) {
    painter.extend(box_shapes(rect, notch, BORDER, fill, edge));
}

/// The rectangles of a pixel circle: a box whose corners are cut in two
/// steps. Used for the radio button, so it cannot be mistaken for a tick box.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct RoundBox {
    /// Everything inside the outline.
    pub fill: [Rect; 3],
    /// The outline: four sides and four corner cells.
    pub border: [Rect; 8],
}

/// Cut `rect` (a square) into an 8 x 8 grid of cells and return the cell
/// `(x0, y0)..(x1, y1)` as a rectangle on whole points.
fn cells(rect: Rect, x0: f32, y0: f32, x1: f32, y1: f32) -> Rect {
    let (x, y) = (rect.left().round(), rect.top().round());
    let u = (rect.width().min(rect.height()) / 8.0).floor().max(0.0);
    Rect::from_min_max(pos2(x + x0 * u, y + y0 * u), pos2(x + x1 * u, y + y1 * u))
}

pub(crate) fn round_box(rect: Rect) -> RoundBox {
    let c = |x0, y0, x1, y1| cells(rect, x0, y0, x1, y1);
    RoundBox {
        fill: [
            c(2.0, 1.0, 6.0, 2.0),
            c(1.0, 2.0, 7.0, 6.0),
            c(2.0, 6.0, 6.0, 7.0),
        ],
        border: [
            c(2.0, 0.0, 6.0, 1.0),
            c(2.0, 7.0, 6.0, 8.0),
            c(0.0, 2.0, 1.0, 6.0),
            c(7.0, 2.0, 8.0, 6.0),
            c(1.0, 1.0, 2.0, 2.0),
            c(6.0, 1.0, 7.0, 2.0),
            c(1.0, 6.0, 2.0, 7.0),
            c(6.0, 6.0, 7.0, 7.0),
        ],
    }
}

/// The round dot in the middle of a selected radio button.
fn round_dot(rect: Rect) -> [Rect; 3] {
    let c = |x0, y0, x1, y1| cells(rect, x0, y0, x1, y1);
    [
        c(3.0, 2.0, 5.0, 3.0),
        c(2.0, 3.0, 6.0, 5.0),
        c(3.0, 5.0, 5.0, 6.0),
    ]
}

// ------------------------------------------------------------ text

/// Lay `text` out on one line. The colour is chosen when it is painted, so
/// an animated colour does not cost a new layout.
fn one_line(ui: &Ui, text: &str, font: FontId) -> Arc<Galley> {
    ui.painter()
        .layout_no_wrap(text.to_owned(), font, Color32::PLACEHOLDER)
}

/// Paint `galley` with its top-left at `pos`, snapped to whole points and
/// cut off at `clip` (an over-long label never spills out of its control).
/// Zeros set in the heading font get a slash, so `1080` never reads `1O8O`.
fn paint_text(painter: &Painter, clip: Rect, pos: Pos2, galley: Arc<Galley>, color: Color32) {
    let painter = painter.with_clip_rect(clip.intersect(painter.clip_rect()));
    let pos = pos.round();
    let slashes = zero_blocks(&galley, pos);
    painter.galley(pos, galley, color);
    for block in slashes {
        painter.rect_filled(block, 0.0, color);
    }
}

/// The slash blocks for every zero of `galley` that is set in the heading
/// font, for a galley painted at `pos`.
///
/// The heading font is recognised by its square character cell (as wide as
/// the line is tall); the body font, which has its own slashed zero, is not
/// square.
pub(crate) fn zero_blocks(galley: &Galley, pos: Pos2) -> Vec<Rect> {
    let mut blocks = Vec::new();
    for placed in &galley.rows {
        for glyph in &placed.row.glyphs {
            let cell = glyph.logical_rect();
            let square = (cell.width() - cell.height()).abs() < 0.01 && cell.width() >= 8.0;
            if glyph.chr == '0' && square {
                let origin = pos + placed.pos.to_vec2() + cell.min.to_vec2();
                blocks.extend(zero_slash(origin, cell.width()));
            }
        }
    }
    blocks
}

/// 0 to 1 as the pointer comes to rest on (or keyboard focus reaches) a
/// control.
fn hot(ui: &Ui, response: &Response) -> f32 {
    ui.ctx().animate_bool_with_time(
        response.id.with("hot"),
        response.hovered() || response.has_focus(),
        FAST,
    )
}

// ------------------------------------------------------------ buttons

#[derive(Clone, Copy)]
enum ButtonKind {
    Plain,
    Primary,
    Danger,
}

impl ButtonKind {
    /// (fill, border, text) for a button `hot` of the way to hovered.
    fn colours(self, hot: f32, down: bool) -> (Color32, Color32, Color32) {
        let mix = |a: Color32, b: Color32| a.lerp_to_gamma(b, hot);
        match (self, down) {
            (ButtonKind::Plain, true) => (GREEN_DARK, GREEN, GREEN),
            (ButtonKind::Plain, false) => {
                (mix(PANEL, PANEL_HI), mix(EDGE, GREEN), mix(TEXT, GREEN))
            }
            (ButtonKind::Primary, true) => (GREEN_DIM, GREEN_DIM, BG),
            (ButtonKind::Primary, false) => (mix(GREEN, TEXT), mix(GREEN, TEXT), BG),
            (ButtonKind::Danger, true) => (RED, RED, BG),
            (ButtonKind::Danger, false) => (mix(PANEL, PANEL.lerp_to_gamma(RED, 0.25)), RED, RED),
        }
    }
}

fn any_button(ui: &mut Ui, text: &str, kind: ButtonKind) -> Response {
    let galley = one_line(ui, text, theme::pixel(LABEL));
    let widest = ui.available_width().max(MIN_BUTTON_W);
    let width = (galley.size().x + 2.0 * S3)
        .clamp(MIN_BUTTON_W, widest)
        .ceil();
    let (rect, response) = ui.allocate_exact_size(vec2(width, CONTROL_H), Sense::click());
    let enabled = ui.is_enabled();
    response.widget_info(|| WidgetInfo::labeled(WidgetType::Button, enabled, text));

    if ui.is_rect_visible(rect) {
        let down = response.is_pointer_button_down_on();
        let (fill, edge, ink) = kind.colours(hot(ui, &response), down);
        paint_box(ui.painter(), rect, true, fill, edge);
        // A pressed button sits one point lower, like a key going down.
        let nudge = if down { 1.0 } else { 0.0 };
        let pos = rect.center() - galley.size() / 2.0 + vec2(0.0, nudge);
        paint_text(ui.painter(), rect.shrink(BORDER), pos, galley, ink);
    }
    response.on_hover_cursor(CursorIcon::PointingHand)
}

/// An ordinary action.
pub fn button(ui: &mut Ui, text: &str) -> Response {
    any_button(ui, text, ButtonKind::Plain)
}

/// The one action a screen is for (PLAY). Solid green.
pub fn button_primary(ui: &mut Ui, text: &str) -> Response {
    any_button(ui, text, ButtonKind::Primary)
}

/// An action that undoes or removes something. Red outline.
pub fn button_danger(ui: &mut Ui, text: &str) -> Response {
    any_button(ui, text, ButtonKind::Danger)
}

/// A quiet text action, shown as `> TEXT`.
pub fn link(ui: &mut Ui, text: &str) -> Response {
    let galley = one_line(ui, &format!("> {text}"), theme::pixel(LABEL));
    let size = vec2(galley.size().x.ceil(), LABEL + 2.0 * S1);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    let enabled = ui.is_enabled();
    response.widget_info(|| WidgetInfo::labeled(WidgetType::Link, enabled, text));
    if ui.is_rect_visible(rect) {
        let ink = GREEN_DIM.lerp_to_gamma(GREEN, hot(ui, &response));
        paint_text(ui.painter(), rect, rect.min + vec2(0.0, S1), galley, ink);
    }
    response.on_hover_cursor(CursorIcon::PointingHand)
}

/// The big green button of a game tile: 48 points tall, as wide as the room
/// it is given, with its word in the heading size.
pub fn button_big(ui: &mut Ui, text: &str) -> Response {
    const HEIGHT: f32 = 48.0;
    let galley = one_line(ui, text, theme::pixel(theme::HEAD));
    let room = ui.available_width();
    let width = if room.is_finite() && room >= MIN_BUTTON_W {
        room.round()
    } else {
        (galley.size().x + 2.0 * theme::S6).ceil()
    };
    let (rect, response) = ui.allocate_exact_size(vec2(width, HEIGHT), Sense::click());
    let enabled = ui.is_enabled();
    response.widget_info(|| WidgetInfo::labeled(WidgetType::Button, enabled, text));
    if ui.is_rect_visible(rect) {
        let down = response.is_pointer_button_down_on();
        let (fill, edge, ink) = ButtonKind::Primary.colours(hot(ui, &response), down);
        ui.painter()
            .extend(box_shapes(rect, true, 2.0 * BORDER, fill, edge));
        let nudge = if down { 2.0 } else { 0.0 };
        let pos = rect.center() - galley.size() / 2.0 + vec2(0.0, nudge);
        paint_text(ui.painter(), rect.shrink(2.0 * BORDER), pos, galley, ink);
    }
    response.on_hover_cursor(CursorIcon::PointingHand)
}

/// One option of a small set, as a wide button that is lit when it is the
/// current one. The caller changes the set when it is `clicked()`.
pub fn choice(ui: &mut Ui, selected: bool, text: &str) -> Response {
    const HEIGHT: f32 = 32.0;
    let galley = one_line(ui, text, theme::pixel(LABEL));
    let width = (galley.size().x + 2.0 * theme::S4).max(MIN_BUTTON_W).ceil();
    let (rect, response) = ui.allocate_exact_size(vec2(width, HEIGHT), Sense::click());
    let enabled = ui.is_enabled();
    response.widget_info(|| WidgetInfo::selected(WidgetType::RadioButton, enabled, selected, text));
    if ui.is_rect_visible(rect) {
        let sel = ui
            .ctx()
            .animate_bool_with_time(response.id.with("sel"), selected, FAST);
        let lit = hot(ui, &response).max(sel);
        let fill = PANEL.lerp_to_gamma(GREEN_DARK, sel);
        paint_box(
            ui.painter(),
            rect,
            true,
            fill,
            EDGE.lerp_to_gamma(GREEN, lit),
        );
        let pos = rect.center() - galley.size() / 2.0;
        paint_text(
            ui.painter(),
            rect.shrink(BORDER),
            pos,
            galley,
            TEXT.lerp_to_gamma(GREEN, lit),
        );
    }
    response.on_hover_cursor(CursorIcon::PointingHand)
}

/// The way back to the home screen, at the top-left of every other screen.
pub fn back(ui: &mut Ui) -> Response {
    let galley = one_line(ui, "< BACK", theme::pixel(LABEL));
    // Taller than its text: an easy target in the corner.
    let size = vec2(galley.size().x.ceil(), LABEL + 2.0 * S2);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    let enabled = ui.is_enabled();
    response.widget_info(|| WidgetInfo::labeled(WidgetType::Link, enabled, "Back"));
    if ui.is_rect_visible(rect) {
        let ink = GREEN_DIM.lerp_to_gamma(GREEN, hot(ui, &response));
        paint_text(ui.painter(), rect, rect.min + vec2(0.0, S2), galley, ink);
    }
    response.on_hover_cursor(CursorIcon::PointingHand)
}

// ------------------------------------------------------------ wordmark

/// The app's name as it is written everywhere.
pub const WORDMARK: &str = "p0undUI";

/// The blocks of a slash through a zero of the heading font, whose own zero
/// looks like the letter O. `glyph_origin` is the top-left of the character
/// and `size` the font size; the font is drawn on an 8 x 8 grid.
pub(crate) fn zero_slash(glyph_origin: Pos2, size: f32) -> [Rect; 3] {
    let u = size / 8.0;
    [(2.0, 4.0), (3.0, 3.0), (4.0, 2.0)]
        .map(|(cx, cy)| Rect::from_min_size(glyph_origin + vec2(cx * u, cy * u), vec2(u, u)))
}

/// The app's name in the heading font, with its zero slashed.
pub fn wordmark(ui: &mut Ui) -> Response {
    let size = theme::HEAD;
    let galley = one_line(ui, WORDMARK, theme::pixel(size));
    let (rect, response) =
        ui.allocate_exact_size(vec2(galley.size().x.ceil(), size), Sense::hover());
    response.widget_info(|| WidgetInfo::labeled(WidgetType::Image, true, WORDMARK));
    if ui.is_rect_visible(rect) {
        paint_text(ui.painter(), rect, rect.min, galley, GREEN);
    }
    response
}

// ------------------------------------------------------------ switch

/// An ON/OFF switch: 64 x 28 points, with a thumb that slides across. With
/// `enabled` false it shows its state, dimmed, and ignores clicks.
pub fn switch(ui: &mut Ui, on: &mut bool, enabled: bool) -> Response {
    switch_at(ui, on, enabled, 1.0)
}

/// The one giant switch of the home screen: the same switch three times the
/// size (192 x 84 points), so nobody has to look for it.
pub fn switch_big(ui: &mut Ui, on: &mut bool, enabled: bool) -> Response {
    switch_at(ui, on, enabled, 3.0)
}

/// A switch `k` times the standard size. `k` is a whole number, so every
/// edge and the label's font stay on whole points.
fn switch_at(ui: &mut Ui, on: &mut bool, enabled: bool, k: f32) -> Response {
    let size = vec2(64.0, 28.0) * k;
    let thumb_w = 24.0 * k;
    let border = BORDER * k;
    let active = enabled && ui.is_enabled();
    let sense = if active {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, mut response) = ui.allocate_exact_size(size, sense);
    if active && response.clicked() {
        *on = !*on;
        response.mark_changed();
    }
    let state = *on;
    response.widget_info(|| {
        WidgetInfo::selected(
            WidgetType::Checkbox,
            active,
            state,
            if state { "On" } else { "Off" },
        )
    });

    if ui.is_rect_visible(rect) {
        let t = ui
            .ctx()
            .animate_bool_with_time(response.id.with("on"), state, SLOW);
        let hot = if active { hot(ui, &response) } else { 0.0 };
        // A locked switch keeps a readable word, but its frame and thumb go
        // quiet so it does not look like something to press.
        let (fill, edge, thumb, ink) = if active {
            (
                PANEL.lerp_to_gamma(GREEN_DARK, t),
                EDGE.lerp_to_gamma(GREEN, hot.max(t)),
                TEXT_DIM.lerp_to_gamma(GREEN, t),
                TEXT_DIM.lerp_to_gamma(GREEN, t),
            )
        } else {
            (
                PANEL,
                LINE,
                LINE.lerp_to_gamma(GREEN_DIM, t * 0.6),
                TEXT_DIM,
            )
        };
        ui.painter()
            .extend(box_shapes(rect, true, border, fill, edge));

        let inner = rect.shrink(border + 2.0 * k);
        let free = inner.width() - thumb_w;
        // The word sits in the half the thumb is not in. It is painted first
        // so the thumb passes over it while sliding.
        let (word, centre_x) = if state {
            ("ON", inner.left() + free / 2.0)
        } else {
            ("OFF", inner.right() - free / 2.0)
        };
        let galley = one_line(ui, word, theme::pixel(LABEL * k));
        let pos = pos2(centre_x, rect.center().y) - galley.size() / 2.0;
        paint_text(ui.painter(), inner, pos, galley, ink);

        // The thumb moves in whole font pixels, not a smooth glide.
        let x = inner.left() + ((free * t) / k).round() * k;
        let thumb_rect = Rect::from_min_size(pos2(x, inner.top()), vec2(thumb_w, inner.height()));
        ui.painter().rect_filled(thumb_rect, 0.0, thumb);
    }
    if active {
        response.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        response
    }
}

// ------------------------------------------------------------ check, radio

/// A tick box with its label. The whole row is clickable.
pub fn checkbox(ui: &mut Ui, checked: &mut bool, text: &str) -> Response {
    check_row(ui, checked, true, text, false)
}

/// One choice of a set where only one can be on. It does not change anything
/// itself: the caller switches the set when it is `clicked()`.
pub fn radio(ui: &mut Ui, selected: bool, text: &str) -> Response {
    let mut state = selected;
    check_row(ui, &mut state, false, text, true)
}

fn check_row(ui: &mut Ui, state: &mut bool, toggles: bool, text: &str, round: bool) -> Response {
    const BOX: f32 = 16.0;
    const ROW_H: f32 = 20.0;
    let galley = one_line(ui, text, theme::body());
    let widest = ui.available_width().max(BOX);
    let width = (BOX + S2 + galley.size().x).clamp(BOX, widest).ceil();
    let (rect, mut response) = ui.allocate_exact_size(vec2(width, ROW_H), Sense::click());
    if toggles && response.clicked() {
        *state = !*state;
        response.mark_changed();
    }
    let (on, enabled) = (*state, ui.is_enabled());
    let kind = if round {
        WidgetType::RadioButton
    } else {
        WidgetType::Checkbox
    };
    response.widget_info(|| WidgetInfo::selected(kind, enabled, on, text));

    if ui.is_rect_visible(rect) {
        let t = ui
            .ctx()
            .animate_bool_with_time(response.id.with("on"), on, FAST);
        let hot = hot(ui, &response);
        let top = (rect.center().y - BOX / 2.0).round();
        let mark_box = Rect::from_min_size(pos2(rect.left(), top), vec2(BOX, BOX));
        let fill = PANEL.lerp_to_gamma(PANEL_HI, hot);
        let edge = EDGE.lerp_to_gamma(GREEN, hot.max(t));
        // The mark is solid; it fades in from the box's own fill.
        let mark = fill.lerp_to_gamma(GREEN, t);
        let painter = ui.painter();
        if round {
            let shape = round_box(mark_box);
            for piece in shape.fill {
                painter.rect_filled(piece, 0.0, fill);
            }
            for piece in shape.border {
                painter.rect_filled(piece, 0.0, edge);
            }
            if t > 0.0 {
                for piece in round_dot(mark_box) {
                    painter.rect_filled(piece, 0.0, mark);
                }
            }
        } else {
            paint_box(painter, mark_box, false, fill, edge);
            if t > 0.0 {
                painter.rect_filled(mark_box.shrink(BORDER + 2.0), 0.0, mark);
            }
        }
        let pos = pos2(
            mark_box.right() + S2,
            rect.center().y - galley.size().y / 2.0,
        );
        paint_text(ui.painter(), rect, pos, galley, TEXT);
    }
    response.on_hover_cursor(CursorIcon::PointingHand)
}

// ------------------------------------------------------------ containers

/// A card: a bordered box the full width of its row, with an optional small
/// title. Returns what `add` returns.
pub fn panel<R>(ui: &mut Ui, title: Option<&str>, add: impl FnOnce(&mut Ui) -> R) -> R {
    // The box is painted behind its content, but its size is only known
    // after the content is laid out: reserve the paint slot now.
    let slot = ui.painter().add(Shape::Noop);
    let inner = egui::Frame::new()
        .inner_margin(Margin::same(theme::S4 as i8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            if let Some(title) = title.filter(|t| !t.is_empty()) {
                ui.label(
                    RichText::new(title)
                        .font(theme::pixel(LABEL))
                        .color(GREEN_DIM),
                );
                ui.add_space(S1);
            }
            add(ui)
        });
    ui.painter().set(
        slot,
        Shape::Vec(box_shapes(inner.response.rect, true, BORDER, PANEL, LINE)),
    );
    inner.inner
}

/// A group title inside a page: small dim capitals and a rule to the edge.
pub fn section(ui: &mut Ui, title: &str) {
    ui.add_space(S2);
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(title)
                .font(theme::pixel(LABEL))
                .color(GREEN_DIM),
        );
        let rest = ui.available_width();
        if rest.is_finite() && rest >= 1.0 {
            let (rect, _) = ui.allocate_exact_size(vec2(rest, LABEL), Sense::hover());
            let y = rect.center().y.round();
            let rule = Rect::from_min_max(
                pos2(rect.left().round(), y),
                pos2(rect.right().round(), y + 1.0),
            );
            ui.painter().rect_filled(rule, 0.0, LINE);
        }
    });
    ui.add_space(S1);
}

/// The title at the top of a screen: one line in the heading size.
pub fn page_title(ui: &mut Ui, text: &str) {
    let size = theme::HEAD;
    let galley = one_line(ui, text, theme::pixel(size));
    let width = galley.size().x.min(ui.available_width().max(0.0)).ceil();
    let (rect, response) = ui.allocate_exact_size(vec2(width, size), Sense::hover());
    response.widget_info(|| WidgetInfo::labeled(WidgetType::Label, true, text));
    if ui.is_rect_visible(rect) {
        paint_text(ui.painter(), rect, rect.min, galley, GREEN);
    }
    ui.add_space(S3);
}

// ------------------------------------------------------------ status

/// What a badge or a note is saying. Colour is never decoration: amber and
/// red appear only for these.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// Neutral information.
    Info,
    /// Something is on or went well.
    Ok,
    /// Needs attention or carries a risk.
    Warn,
    /// An error or a destructive consequence.
    Bad,
}

impl Tone {
    pub fn color(self) -> Color32 {
        match self {
            Tone::Info => TEXT_DIM,
            Tone::Ok => GREEN,
            Tone::Warn => AMBER,
            Tone::Bad => RED,
        }
    }
}

/// A small tag: `IN GAME`, `RESTART`, `! MEDIUM`. Hover text can be attached
/// to the returned response.
pub fn badge(ui: &mut Ui, text: &str, tone: Tone) -> Response {
    const PAD: f32 = 6.0;
    let galley = one_line(ui, text, theme::pixel(LABEL));
    let size = vec2((galley.size().x + 2.0 * PAD).ceil(), LABEL + 2.0 * S1);
    let (rect, response) = ui.allocate_exact_size(size, Sense::hover());
    let enabled = ui.is_enabled();
    response.widget_info(|| WidgetInfo::labeled(WidgetType::Button, enabled, text));
    if ui.is_rect_visible(rect) {
        let color = tone.color();
        // A thin frame in a quieter shade of the same colour, no fill.
        let frame = notched(rect, false, 1.0);
        for strip in frame.border {
            ui.painter()
                .rect_filled(strip, 0.0, BG.lerp_to_gamma(color, 0.5));
        }
        paint_text(ui.painter(), rect, rect.min + vec2(PAD, S1), galley, color);
    }
    response
}

/// A message across the page: a coloured bar on the left and wrapped text.
pub fn note(ui: &mut Ui, text: &str, tone: Tone) {
    const BAR: f32 = 4.0;
    let slot = ui.painter().add(Shape::Noop);
    let inner = egui::Frame::new()
        .inner_margin(Margin {
            left: (BAR + S3) as i8,
            right: S3 as i8,
            top: S2 as i8,
            bottom: S2 as i8,
        })
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(text).color(TEXT));
        });
    let r = inner.response.rect;
    if r.is_finite() && r.width() > BAR + 2.0 && r.height() > 2.0 {
        let (x0, y0) = (r.left().round(), r.top().round());
        let (x1, y1) = (r.right().round(), r.bottom().round());
        let at =
            |ax: f32, ay: f32, bx: f32, by: f32| Rect::from_min_max(pos2(ax, ay), pos2(bx, by));
        // Bar, then a 1-point frame around the rest; none of these overlap.
        ui.painter().set(
            slot,
            Shape::Vec(vec![
                Shape::rect_filled(at(x0, y0, x0 + BAR, y1), 0.0, tone.color()),
                Shape::rect_filled(at(x0 + BAR, y0 + 1.0, x1 - 1.0, y1 - 1.0), 0.0, PANEL),
                Shape::rect_filled(at(x0 + BAR, y0, x1, y0 + 1.0), 0.0, LINE),
                Shape::rect_filled(at(x0 + BAR, y1 - 1.0, x1, y1), 0.0, LINE),
                Shape::rect_filled(at(x1 - 1.0, y0 + 1.0, x1, y1 - 1.0), 0.0, LINE),
            ]),
        );
    }
}

// ------------------------------------------------------------ navigation

/// A row of tabs. Sets `current` and returns true when another tab is
/// chosen.
pub fn tabs<T: Copy + PartialEq>(ui: &mut Ui, current: &mut T, items: &[(T, &str)]) -> bool {
    const RULE: f32 = 2.0;
    let row_h = CONTROL_H + S1;
    let mut changed = false;
    let row = ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        for (value, text) in items {
            let galley = one_line(ui, text, theme::pixel(LABEL));
            let width = (galley.size().x + 2.0 * S3).ceil();
            let (rect, response) = ui.allocate_exact_size(vec2(width, row_h), Sense::click());
            if response.clicked() && *current != *value {
                *current = *value;
                changed = true;
            }
            let (selected, enabled) = (*current == *value, ui.is_enabled());
            response.widget_info(|| {
                WidgetInfo::selected(WidgetType::SelectableLabel, enabled, selected, *text)
            });
            if ui.is_rect_visible(rect) {
                let sel = ui
                    .ctx()
                    .animate_bool_with_time(response.id.with("sel"), selected, FAST);
                let ink = TEXT_DIM
                    .lerp_to_gamma(TEXT, hot(ui, &response))
                    .lerp_to_gamma(GREEN, sel);
                let under = Rect::from_min_max(
                    pos2(rect.left(), rect.bottom() - RULE),
                    rect.right_bottom(),
                );
                ui.painter()
                    .rect_filled(under, 0.0, LINE.lerp_to_gamma(GREEN, sel));
                let text_area = Rect::from_min_max(rect.min, pos2(rect.right(), under.top()));
                let pos = text_area.center() - galley.size() / 2.0;
                paint_text(ui.painter(), text_area, pos, galley, ink);
            }
            response.on_hover_cursor(CursorIcon::PointingHand);
        }
    });
    // Carry the rule on to the edge of the page. Painted only, so the row
    // takes no more room than its tabs.
    let (from, to) = (row.response.rect.right().round(), ui.max_rect().right());
    if to.is_finite() && to > from {
        let y = row.response.rect.bottom().round();
        let rest = Rect::from_min_max(pos2(from, y - RULE), pos2(to.round(), y));
        ui.painter().rect_filled(rest, 0.0, LINE);
    }
    changed
}

/// One entry of the sidebar: the full width of the sidebar, with a `>`
/// cursor that slides in when it is the current screen.
pub fn nav_item(ui: &mut Ui, selected: bool, text: &str) -> Response {
    const ROW_H: f32 = 28.0;
    const BAR: f32 = 2.0;
    let width = ui.available_width().max(0.0);
    let (rect, response) = ui.allocate_exact_size(vec2(width, ROW_H), Sense::click());
    let enabled = ui.is_enabled();
    response
        .widget_info(|| WidgetInfo::selected(WidgetType::SelectableLabel, enabled, selected, text));

    if ui.is_rect_visible(rect) {
        let sel = ui
            .ctx()
            .animate_bool_with_time(response.id.with("sel"), selected, SLOW);
        let hot = hot(ui, &response);
        let lit = sel.max(hot);
        if lit > 0.0 {
            // The sidebar is PANEL, so the row brightens from that.
            let body = Rect::from_min_max(pos2(rect.left() + BAR, rect.top()), rect.max);
            ui.painter()
                .rect_filled(body, 0.0, PANEL.lerp_to_gamma(PANEL_HI, lit));
        }
        let font = theme::pixel(LABEL);
        let text_top = rect.center().y - LABEL / 2.0;
        if sel > 0.0 {
            let bar = Rect::from_min_size(rect.min, vec2(BAR, rect.height()));
            ui.painter()
                .rect_filled(bar, 0.0, PANEL.lerp_to_gamma(GREEN, sel));
            let cursor = one_line(ui, ">", font.clone());
            let x = rect.left() + S1 + (S1 * sel).round();
            let ink = PANEL_HI.lerp_to_gamma(GREEN, sel);
            paint_text(ui.painter(), rect, pos2(x, text_top), cursor, ink);
        }
        // The label never moves: it always leaves room for the cursor.
        let galley = one_line(ui, text, font);
        let ink = TEXT_DIM.lerp_to_gamma(TEXT, hot).lerp_to_gamma(GREEN, sel);
        let pos = pos2(rect.left() + S2 + LABEL + S2, text_top);
        paint_text(ui.painter(), rect, pos, galley, ink);
    }
    response.on_hover_cursor(CursorIcon::PointingHand)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme;
    use eframe::egui::{self, pos2, vec2, Pos2, Rect};

    fn themed() -> egui::Context {
        let ctx = egui::Context::default();
        theme::install(&ctx);
        ctx
    }

    fn input(events: Vec<egui::Event>) -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(480.0, 360.0))),
            events,
            ..egui::RawInput::default()
        }
    }

    /// Draw `add` over several passes with one primary click at the centre of
    /// the rectangle it returns: learn the rect, move there, press, release.
    fn click_on(ctx: &egui::Context, mut add: impl FnMut(&mut egui::Ui) -> Rect) {
        let mut rect = Rect::NOTHING;
        let _ = ctx.run_ui(input(vec![]), |ui| rect = add(ui));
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
            let _ = ctx.run_ui(input(events), |ui| {
                add(ui);
            });
        }
    }

    // -------------------------------------------------------- geometry

    fn rect(x0: f32, y0: f32, x1: f32, y1: f32) -> Rect {
        Rect::from_min_max(pos2(x0, y0), pos2(x1, y1))
    }

    /// The four corner cells of `r`, each `step` square.
    fn corner_cells(r: Rect, step: f32) -> [Rect; 4] {
        let s = vec2(step, step);
        [
            Rect::from_min_size(r.left_top(), s),
            Rect::from_min_size(pos2(r.right() - step, r.top()), s),
            Rect::from_min_size(pos2(r.left(), r.bottom() - step), s),
            Rect::from_min_size(pos2(r.right() - step, r.bottom() - step), s),
        ]
    }

    fn pieces(n: &Notched) -> Vec<Rect> {
        std::iter::once(n.fill).chain(n.border).collect()
    }

    fn area(r: Rect) -> f32 {
        r.width().max(0.0) * r.height().max(0.0)
    }

    #[test]
    fn a_notched_box_is_built_from_these_rectangles() {
        let n = notched(rect(0.0, 0.0, 10.0, 6.0), true, 2.0);
        assert_eq!(
            n.fill,
            rect(2.0, 2.0, 8.0, 4.0),
            "the fill sits inside the border"
        );
        // Border: top, bottom, left, right; each stops short of the corners.
        assert_eq!(
            n.border,
            [
                rect(2.0, 0.0, 8.0, 2.0),
                rect(2.0, 4.0, 8.0, 6.0),
                rect(0.0, 2.0, 2.0, 4.0),
                rect(8.0, 2.0, 10.0, 4.0),
            ]
        );
    }

    #[test]
    fn a_notched_box_never_paints_its_corner_cells() {
        let r = rect(3.0, 5.0, 67.0, 33.0);
        let n = notched(r, true, 2.0);
        for cell in corner_cells(r, 2.0) {
            for piece in pieces(&n) {
                assert_eq!(
                    area(piece.intersect(cell)),
                    0.0,
                    "{piece:?} paints into the corner cell {cell:?}"
                );
            }
        }
    }

    /// egui fades a disabled control by lowering each shape's opacity, so two
    /// shapes that overlap would show a darker patch where they do.
    #[test]
    fn no_two_pieces_of_a_box_overlap() {
        for notch in [true, false] {
            let all = pieces(&notched(rect(0.0, 0.0, 64.0, 28.0), notch, 2.0));
            for (i, a) in all.iter().enumerate() {
                for b in &all[i + 1..] {
                    assert_eq!(
                        area(a.intersect(*b)),
                        0.0,
                        "notch {notch}: {a:?} overlaps {b:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_pieces_cover_the_whole_box_except_its_corner_cells() {
        let r = rect(0.0, 0.0, 64.0, 28.0);
        let covered = |notch| {
            pieces(&notched(r, notch, 2.0))
                .into_iter()
                .map(area)
                .sum::<f32>()
        };
        assert_eq!(covered(false), 64.0 * 28.0, "a plain box has no gaps");
        assert_eq!(
            covered(true),
            64.0 * 28.0 - 4.0 * (2.0 * 2.0),
            "four 2 x 2 corner cells left out"
        );
    }

    #[test]
    fn a_border_wider_than_a_small_box_allows_is_clamped() {
        // Every piece stays inside the box and none has a negative size.
        let r = rect(0.0, 0.0, 4.0, 2.0);
        let n = notched(r, true, 9.0);
        for piece in pieces(&n) {
            assert!(piece.width() >= 0.0 && piece.height() >= 0.0, "{piece:?}");
            assert!(r.contains_rect(piece), "{piece:?} is outside {r:?}");
        }
        assert_eq!(n.border[0], rect(1.0, 0.0, 3.0, 1.0), "border clamped to 1");
    }

    #[test]
    fn a_box_with_no_notch_is_a_plain_frame() {
        let n = notched(rect(1.0, 1.0, 9.0, 7.0), false, 2.0);
        assert_eq!(n.fill, rect(3.0, 3.0, 7.0, 5.0));
        assert_eq!(
            n.border[0],
            rect(1.0, 1.0, 9.0, 3.0),
            "the top edge owns its corners"
        );
        assert_eq!(
            n.border[2],
            rect(1.0, 3.0, 3.0, 5.0),
            "the left edge runs between them"
        );
    }

    #[test]
    fn every_piece_of_a_box_sits_on_whole_points() {
        // Fractional input (a layout that landed between points) is snapped,
        // so no edge is ever drawn half-way across a screen pixel.
        let n = notched(rect(0.4, 0.6, 20.3, 12.7), true, 2.0);
        for piece in pieces(&n) {
            for v in [piece.left(), piece.top(), piece.right(), piece.bottom()] {
                assert_eq!(v, v.round(), "{piece:?}");
            }
        }
    }

    #[test]
    fn a_degenerate_box_gives_empty_pieces_not_a_panic() {
        for r in [
            Rect::NOTHING,
            Rect::from_min_size(pos2(5.0, 5.0), vec2(0.0, 0.0)),
        ] {
            for piece in pieces(&notched(r, true, 2.0)) {
                assert_eq!(area(piece), 0.0, "{piece:?}");
            }
        }
    }

    // -------------------------------------------------------- drawing

    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Tab {
        A,
        B,
    }

    #[test]
    fn every_widget_draws_headless() {
        let ctx = themed();
        for _ in 0..2 {
            let _ = ctx.run_ui(input(vec![]), |ui| {
                page_title(ui, "TWEAKS");
                section(ui, "SYSTEM");
                button(ui, "APPLY");
                button_primary(ui, "PLAY");
                button_danger(ui, "REVERT EVERYTHING");
                link(ui, "EDIT IN TWEAKS TAB");
                for (mut on, enabled) in
                    [(true, true), (false, true), (true, false), (false, false)]
                {
                    switch(ui, &mut on, enabled);
                }
                for mut checked in [true, false] {
                    checkbox(ui, &mut checked, "GAME DVR OFF");
                }
                radio(ui, true, "BALANCED");
                radio(ui, false, "HIGH PERFORMANCE");
                let answer = panel(ui, Some("FORTNITE"), |ui| {
                    ui.label("COMP");
                    42
                });
                assert_eq!(answer, 42, "panel returns what its body returns");
                panel(ui, None, |ui| {
                    ui.label("untitled");
                });
                for tone in [Tone::Info, Tone::Ok, Tone::Warn, Tone::Bad] {
                    badge(ui, "IN GAME", tone);
                    note(ui, "The agent is not running.", tone);
                }
                let mut tab = Tab::A;
                tabs(ui, &mut tab, &[(Tab::A, "BENCH"), (Tab::B, "NETWORK")]);
                nav_item(ui, true, "HOME");
                nav_item(ui, false, "LAUNCH");
            });
        }
    }

    #[test]
    fn widgets_survive_empty_and_very_long_text() {
        let ctx = themed();
        let long = "A VERY LONG TWEAK TITLE THAT GOES ON AND ON ".repeat(8);
        for text in ["", long.as_str()] {
            let _ = ctx.run_ui(input(vec![]), |ui| {
                page_title(ui, text);
                section(ui, text);
                button(ui, text);
                let mut c = false;
                checkbox(ui, &mut c, text);
                badge(ui, text, Tone::Warn);
                note(ui, text, Tone::Bad);
                nav_item(ui, false, text);
                panel(ui, Some(text), |_| {});
            });
        }
    }

    // -------------------------------------------------------- behaviour

    #[test]
    fn the_switch_is_64_by_28_points() {
        let ctx = themed();
        let mut rect = Rect::NOTHING;
        let _ = ctx.run_ui(input(vec![]), |ui| {
            let mut on = false;
            rect = switch(ui, &mut on, true).rect;
        });
        assert_eq!(rect.size(), vec2(64.0, 28.0));
    }

    #[test]
    fn clicking_an_enabled_switch_flips_it() {
        let ctx = themed();
        let mut on = false;
        click_on(&ctx, |ui| switch(ui, &mut on, true).rect);
        assert!(on, "one click turns it on");
        click_on(&ctx, |ui| switch(ui, &mut on, true).rect);
        assert!(!on, "a second click turns it off");
    }

    #[test]
    fn a_disabled_switch_does_not_change() {
        let ctx = themed();
        for start in [false, true] {
            let mut on = start;
            click_on(&ctx, |ui| switch(ui, &mut on, false).rect);
            assert_eq!(on, start, "a disabled switch ignores clicks");
        }
    }

    #[test]
    fn the_switch_reports_a_change_only_on_the_click() {
        let ctx = themed();
        let mut on = false;
        let mut changes = 0;
        click_on(&ctx, |ui| {
            let r = switch(ui, &mut on, true);
            if r.changed() {
                changes += 1;
            }
            r.rect
        });
        assert_eq!(changes, 1);
    }

    #[test]
    fn clicking_a_checkbox_toggles_it() {
        let ctx = themed();
        let mut checked = false;
        click_on(&ctx, |ui| checkbox(ui, &mut checked, "GAME DVR OFF").rect);
        assert!(checked);
        click_on(&ctx, |ui| checkbox(ui, &mut checked, "GAME DVR OFF").rect);
        assert!(!checked);
    }

    #[test]
    fn a_checkbox_inside_a_disabled_area_does_not_change() {
        let ctx = themed();
        let mut checked = false;
        click_on(&ctx, |ui| {
            let mut rect = Rect::NOTHING;
            ui.add_enabled_ui(false, |ui| {
                rect = checkbox(ui, &mut checked, "GAME DVR OFF").rect;
            });
            rect
        });
        assert!(!checked);
    }

    #[test]
    fn a_button_reports_its_click() {
        let ctx = themed();
        let mut clicks = 0;
        click_on(&ctx, |ui| {
            let r = button_primary(ui, "PLAY");
            if r.clicked() {
                clicks += 1;
            }
            r.rect
        });
        assert_eq!(clicks, 1);
    }

    #[test]
    fn clicking_another_tab_selects_it_and_reports_the_change() {
        let ctx = themed();
        let mut tab = Tab::A;
        let mut changed = 0;
        // Click in the right half of the tab row, where the second tab is.
        click_on(&ctx, |ui| {
            let before = ui.cursor().min;
            if tabs(ui, &mut tab, &[(Tab::A, "BENCH"), (Tab::B, "NETWORK")]) {
                changed += 1;
            }
            let used = Rect::from_min_max(before, ui.min_rect().max);
            // Aim at the last quarter of the row: inside the second tab.
            Rect::from_center_size(
                pos2(used.left() + used.width() * 0.75, used.center().y),
                vec2(2.0, 2.0),
            )
        });
        assert_eq!(tab, Tab::B);
        assert_eq!(changed, 1);
    }

    // -------------------------------------------------------- round box

    #[test]
    fn a_round_box_is_symmetric_gapless_and_leaves_its_corners_empty() {
        let r = rect(0.0, 0.0, 16.0, 16.0);
        let b = round_box(r);
        let all: Vec<Rect> = b.fill.into_iter().chain(b.border).collect();
        for (i, a) in all.iter().enumerate() {
            assert!(r.contains_rect(*a), "{a:?} is outside");
            for other in &all[i + 1..] {
                assert_eq!(area(a.intersect(*other)), 0.0, "{a:?} overlaps {other:?}");
            }
        }
        // Three 2 x 2 cells are left out of each corner: a pixel circle.
        let covered: f32 = all.iter().copied().map(area).sum();
        assert_eq!(covered, 16.0 * 16.0 - 4.0 * 3.0 * 4.0);
        // The very corner cell and its two neighbours are empty.
        for cell in [
            rect(0.0, 0.0, 2.0, 2.0),
            rect(2.0, 0.0, 4.0, 2.0),
            rect(0.0, 2.0, 2.0, 4.0),
        ] {
            for piece in &all {
                assert_eq!(area(piece.intersect(cell)), 0.0, "{piece:?} is in {cell:?}");
            }
        }
        // Mirror image, left to right and top to bottom, is the same shape.
        let key = |q: &Rect| {
            (
                q.left() as i32,
                q.top() as i32,
                q.right() as i32,
                q.bottom() as i32,
            )
        };
        let mut plain: Vec<_> = b.border.iter().map(key).collect();
        let mut flipped: Vec<_> = b
            .border
            .iter()
            .map(|q| {
                rect(
                    16.0 - q.right(),
                    16.0 - q.bottom(),
                    16.0 - q.left(),
                    16.0 - q.top(),
                )
            })
            .map(|q| key(&q))
            .collect();
        plain.sort();
        flipped.sort();
        assert_eq!(plain, flipped);
    }

    // -------------------------------------------------------- wordmark

    #[test]
    fn the_zero_gets_a_slash_of_three_blocks_inside_its_hollow() {
        // At the heading size one font pixel is 2 points.
        assert_eq!(
            zero_slash(pos2(0.0, 0.0), 16.0),
            [
                rect(4.0, 8.0, 6.0, 10.0),
                rect(6.0, 6.0, 8.0, 8.0),
                rect(8.0, 4.0, 10.0, 6.0)
            ]
        );
        // At the label size it is 1 point, from wherever the glyph starts.
        assert_eq!(
            zero_slash(pos2(10.0, 20.0), 8.0),
            [
                rect(12.0, 24.0, 13.0, 25.0),
                rect(13.0, 23.0, 14.0, 24.0),
                rect(14.0, 22.0, 15.0, 23.0)
            ]
        );
    }

    #[test]
    fn the_wordmark_is_seven_heading_characters_wide() {
        let ctx = themed();
        let mut size = vec2(0.0, 0.0);
        let _ = ctx.run_ui(input(vec![]), |ui| size = wordmark(ui).rect.size());
        assert_eq!(size, vec2(7.0 * 16.0, 16.0));
        assert_eq!(WORDMARK, "p0undUI");
    }

    // -------------------------------------------------------- big controls

    #[test]
    fn the_big_switch_is_three_times_the_small_one() {
        let ctx = themed();
        let mut size = vec2(0.0, 0.0);
        let _ = ctx.run_ui(input(vec![]), |ui| {
            let mut on = true;
            size = switch_big(ui, &mut on, true).rect.size();
        });
        assert_eq!(size, vec2(192.0, 84.0));
    }

    #[test]
    fn the_big_switch_flips_on_a_click_and_ignores_one_when_locked() {
        let ctx = themed();
        let mut on = false;
        click_on(&ctx, |ui| switch_big(ui, &mut on, true).rect);
        assert!(on);
        click_on(&ctx, |ui| switch_big(ui, &mut on, false).rect);
        assert!(on, "locked: unchanged");
    }

    #[test]
    fn the_big_button_is_48_tall_and_reports_its_click() {
        let ctx = themed();
        let (mut clicks, mut height) = (0, 0.0);
        click_on(&ctx, |ui| {
            let r = button_big(ui, "PLAY");
            if r.clicked() {
                clicks += 1;
            }
            height = r.rect.height();
            r.rect
        });
        assert_eq!(height, 48.0);
        assert_eq!(clicks, 1);
    }

    #[test]
    fn the_big_button_fills_the_width_it_is_given() {
        let ctx = themed();
        let (mut got, mut room) = (0.0, 0.0);
        let _ = ctx.run_ui(input(vec![]), |ui| {
            ui.allocate_ui(vec2(200.0, 60.0), |ui| {
                room = ui.available_width();
                got = button_big(ui, "PLAY").rect.width();
            });
        });
        assert_eq!(got, room);
    }

    // -------------------------------------------------------- choice, back

    #[test]
    fn a_choice_is_32_tall_and_reports_its_click() {
        let ctx = themed();
        let (mut clicks, mut height) = (0, 0.0);
        click_on(&ctx, |ui| {
            let r = choice(ui, false, "STRETCHED");
            if r.clicked() {
                clicks += 1;
            }
            height = r.rect.height();
            r.rect
        });
        assert_eq!(height, 32.0);
        assert_eq!(clicks, 1);
    }

    #[test]
    fn back_reports_its_click() {
        let ctx = themed();
        let mut clicks = 0;
        click_on(&ctx, |ui| {
            let r = back(ui);
            if r.clicked() {
                clicks += 1;
            }
            r.rect
        });
        assert_eq!(clicks, 1);
    }

    // -------------------------------------------------------- slashed zeros

    #[test]
    fn zeros_in_heading_font_labels_are_slashed_wherever_they_are() {
        let ctx = themed();
        let _ = ctx.run_ui(input(vec![]), |ui| {
            let at = pos2(100.0, 50.0);
            let size = theme::LABEL;
            let galley = one_line(ui, "1440 x 1080", theme::pixel(size));
            let blocks = zero_blocks(&galley, at);
            // Zeros are the 4th, 9th and 11th characters; three blocks each.
            assert_eq!(blocks.len(), 9);
            for (n, index) in [3.0, 8.0, 10.0].into_iter().enumerate() {
                let want = zero_slash(at + vec2(index * size, 0.0), size);
                assert_eq!(blocks[n * 3..n * 3 + 3], want, "zero number {n}");
            }
            // No zero, no slash.
            assert!(zero_blocks(&one_line(ui, "PLAY", theme::pixel(size)), at).is_empty());
            // The body font draws its own slashed zero: leave it alone.
            assert!(zero_blocks(&one_line(ui, "1080", theme::body()), at).is_empty());
        });
    }

    #[test]
    fn the_slash_scales_with_the_heading_size() {
        let ctx = themed();
        let _ = ctx.run_ui(input(vec![]), |ui| {
            let galley = one_line(ui, "0", theme::pixel(theme::HEAD));
            assert_eq!(
                zero_blocks(&galley, pos2(0.0, 0.0)),
                zero_slash(pos2(0.0, 0.0), theme::HEAD).to_vec()
            );
        });
    }
}
