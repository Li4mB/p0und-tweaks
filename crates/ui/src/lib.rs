//! The p0undUI window.
//!
//! A normal window opened from the agent's tray. It talks to the agent over
//! the named pipe with the fixed command set in `p0und_core::ipc`, exits when
//! it is closed and holds nothing while closed. It never touches games or
//! anti-cheat and has no overlay.
//!
//! Modules: [`abtest`] (A/B test of a tweak), [`client`] (pipe client on a worker thread), [`vm`] (view
//! models), [`pages`] (the pages and the sidebar), [`app`] (state and the
//! `eframe` wrapper).

pub mod abtest;
pub mod app;
pub mod client;
pub mod controller;
#[cfg(feature = "demo")]
pub mod demo;
pub mod errorlog;
pub mod pages;
pub mod plain;
pub mod results;
pub mod screens;
pub mod switchplan;
#[cfg(test)]
pub(crate) mod testkit;
pub mod theme;
pub mod vm;
pub mod widgets;

use eframe::egui;

pub use app::RunOptions;

/// Window title.
/// The same name the app writes on its own screens.
pub const TITLE: &str = widgets::WORDMARK;

/// Size the window opens at, in points.
pub const WINDOW_SIZE: [f32; 2] = [960.0, 640.0];

/// Smallest size the window can be dragged to, in points. Every page is
/// tested to draw inside it.
pub const MIN_WINDOW_SIZE: [f32; 2] = [720.0, 480.0];

// The window must never open smaller than it can be dragged to.
const _: () = assert!(WINDOW_SIZE[0] >= MIN_WINDOW_SIZE[0] && WINDOW_SIZE[1] >= MIN_WINDOW_SIZE[1]);

/// The icon in the window's title bar and on the taskbar: the app's drawing
/// at twice its size.
pub fn window_icon() -> egui::IconData {
    const SCALE: usize = 2;
    let side = (p0und_icon::SIZE * SCALE) as u32;
    egui::IconData {
        rgba: p0und_icon::rgba(SCALE),
        width: side,
        height: side,
    }
}

/// How the window is created.
fn viewport(opts: &RunOptions) -> egui::ViewportBuilder {
    let builder = egui::ViewportBuilder::default()
        .with_title(TITLE)
        .with_icon(window_icon())
        .with_inner_size(WINDOW_SIZE)
        .with_min_inner_size(MIN_WINDOW_SIZE);
    // A window opened only to take its picture must not take the keyboard
    // and mouse away from whatever is in front (a game, for one).
    #[cfg(feature = "demo")]
    if let Some(demo) = &opts.demo {
        if let Some(pos) = demo.pos {
            return builder.with_position(pos).with_active(false);
        }
        if demo.shot.is_some() {
            return builder.with_active(false);
        }
    }
    let _ = opts;
    builder
}

/// Open the window and run until it is closed.
pub fn run(opts: RunOptions) -> eframe::Result {
    let native = eframe::NativeOptions {
        viewport: viewport(&opts),
        renderer: eframe::Renderer::Glow,
        // No settings file: window size and position are not remembered.
        persist_window: false,
        ..Default::default()
    };
    eframe::run_native(
        TITLE,
        native,
        Box::new(move |cc| {
            theme::install(&cc.egui_ctx);
            #[cfg(feature = "demo")]
            if let Some(demo) = opts.demo.clone() {
                theme::set_scaling_override(&cc.egui_ctx, demo.scaling);
                let state = app::demo_state(&cc.egui_ctx, demo.state);
                let app = app::P0undApp::new(state, opts.exit_after);
                return Ok(Box::new(app.with_demo(demo::DemoRun::new(demo))));
            }
            let state = app::real_state(&cc.egui_ctx);
            Ok(Box::new(app::P0undApp::new(state, opts.exit_after)))
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The sizes the design fixes. Pages are drawn headless at
    /// `MIN_WINDOW_SIZE` in their own tests, so it lives in one place.
    #[test]
    fn the_window_carries_the_apps_name() {
        assert_eq!(TITLE, "p0undUI");
        assert_eq!(TITLE, widgets::WORDMARK, "one name, written one way");
    }

    #[test]
    fn the_window_icon_is_the_apps_drawing_in_the_apps_colours() {
        let icon = window_icon();
        assert_eq!((icon.width, icon.height), (32, 32));
        assert_eq!(icon.rgba.len(), 32 * 32 * 4);
        // The icon and the theme must not drift apart.
        let rgb = |c: egui::Color32| [c.r(), c.g(), c.b()];
        assert_eq!(p0und_icon::BACKGROUND, rgb(theme::BG));
        assert_eq!(p0und_icon::ACCENT, rgb(theme::GREEN));
        assert_eq!(p0und_icon::INSIDE, rgb(theme::GREEN_DARK));
        assert_eq!(p0und_icon::PRODUCT, TITLE);
    }

    #[test]
    fn the_window_opens_at_the_designed_size() {
        assert_eq!(WINDOW_SIZE, [960.0, 640.0]);
        assert_eq!(MIN_WINDOW_SIZE, [720.0, 480.0]);
    }
}
