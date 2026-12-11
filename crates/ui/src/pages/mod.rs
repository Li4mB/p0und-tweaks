//! Pages and the navigation sidebar.
//!
//! To add a page, implement [`PageView`] in its own module under `pages/`
//! (`pub mod games;`) and add `(Page::Games, Box::new(games::GamesPage::default()))`
//! to [`registry`].
//! The shell, the sidebar and the reply routing need no change.

use std::any::Any;

use p0und_core::ipc::{Request, StatusInfo};

use crate::client::{ClientError, Reply};
use crate::vm::HwState;

pub mod bench;
pub mod dashboard;
pub mod devmode;
pub mod games;
pub mod network;
pub mod tweaks;

/// Every page, in sidebar order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Page {
    Dashboard,
    Games,
    DevMode,
    Tweaks,
    Bench,
    Network,
}

impl Page {
    pub const ALL: [Page; 6] = [
        Page::Dashboard,
        Page::Games,
        Page::DevMode,
        Page::Tweaks,
        Page::Bench,
        Page::Network,
    ];

    /// Sidebar and heading text.
    pub fn title(self) -> &'static str {
        match self {
            Page::Dashboard => "Dashboard",
            Page::Games => "Games",
            Page::DevMode => "Dev mode",
            Page::Tweaks => "Tweaks",
            Page::Bench => "Bench",
            Page::Network => "Network",
        }
    }
}

/// Requests a page wants sent to the agent. The shell submits them after the
/// page returns, so a page never touches the client directly.
pub type Outbox = Vec<Request>;

/// State every page may read. Owned by the shell.
#[derive(Debug, Clone, PartialEq)]
pub struct Shared {
    /// Last good status; `None` while the agent is offline or before the
    /// first reply.
    pub status: Option<StatusInfo>,
    /// Why the last status request failed, if it did.
    pub error: Option<ClientError>,
    pub hw: HwState,
}

/// One page's content and state.
///
/// `Any` is a supertrait so the shell and tests can reach a concrete page.
pub trait PageView: Any {
    /// Draw the page body (the shell draws the sidebar).
    fn ui(&mut self, ui: &mut eframe::egui::Ui, out: &mut Outbox);

    /// The shared state changed: a new status, a status error, or the
    /// hardware report arrived.
    fn on_shared(&mut self, _shared: &Shared) {}

    /// A reply to any request other than the shell's own `Status` polling.
    /// Every page sees every such reply; match `reply.request` to pick out
    /// your own.
    fn on_reply(&mut self, _reply: &Reply, _out: &mut Outbox) {}

    /// The window is closing. Undo anything a running operation changed and
    /// that must not outlive the window. Must not block for long.
    fn on_close(&mut self) {}
}

/// All pages, in sidebar order. Registration point for new pages.
pub fn registry() -> Vec<(Page, Box<dyn PageView>)> {
    vec![
        (
            Page::Dashboard,
            Box::new(dashboard::DashboardPage::default()),
        ),
        (Page::Games, Box::new(games::GamesPage::default())),
        (Page::DevMode, Box::new(devmode::DevModePage::default())),
        (Page::Tweaks, Box::new(tweaks::TweaksPage::default())),
        (Page::Bench, Box::new(bench::BenchPage::default())),
        (Page::Network, Box::new(network::NetworkPage::default())),
    ]
}

/// The older pages kept as expert tools, in sidebar order. The Tweaks and
/// Games pages are left out: they change the same settings as the new
/// screens, which would then no longer know what is set.
pub const TOOL_PAGES: [Page; 4] = [Page::Dashboard, Page::DevMode, Page::Bench, Page::Network];

/// The sidebar of the expert tools: the way back, then one row per tool.
/// Returns true when back was clicked.
pub fn tools_nav(ui: &mut eframe::egui::Ui, selected: &mut Page) -> bool {
    use crate::theme::{S3, S4};
    ui.spacing_mut().item_spacing.y = 0.0;
    ui.add_space(S4);
    let mut back = false;
    ui.horizontal(|ui| {
        ui.add_space(S3);
        back = crate::widgets::back(ui).clicked();
    });
    ui.add_space(S4);
    for page in TOOL_PAGES {
        let title = page.title().to_uppercase();
        if crate::widgets::nav_item(ui, *selected == page, &title).clicked() {
            *selected = page;
        }
    }
    back
}

/// The sidebar: one selectable row per page.
pub fn nav(ui: &mut eframe::egui::Ui, selected: &mut Page) {
    ui.add_space(4.0);
    for page in Page::ALL {
        if ui
            .selectable_label(*selected == page, page.title())
            .clicked()
        {
            *selected = page;
        }
    }
}

/// Test helper: draw `page` headless for two passes (the second pass lays out
/// with the sizes the first one measured) and return what it asked to send.
/// Catches panics in drawing code without opening a window.
#[cfg(test)]
pub(crate) fn draw_headless(page: &mut dyn PageView) -> Outbox {
    let ctx = eframe::egui::Context::default();
    let mut out = Outbox::new();
    for _ in 0..2 {
        let _ = ctx.run_ui(eframe::egui::RawInput::default(), |ui| {
            page.ui(ui, &mut out);
        });
    }
    out
}

#[cfg(test)]
mod tool_tests {
    use super::*;

    #[test]
    fn the_tools_are_the_measuring_pages_not_the_ones_the_new_screens_replace() {
        assert!(TOOL_PAGES.contains(&Page::Bench));
        assert!(TOOL_PAGES.contains(&Page::Network));
        // These would change the same settings as the new screens, behind
        // their back.
        assert!(!TOOL_PAGES.contains(&Page::Tweaks));
        assert!(!TOOL_PAGES.contains(&Page::Games));
    }

    #[test]
    fn the_tools_sidebar_draws_and_reports_no_back_unasked() {
        let ctx = eframe::egui::Context::default();
        crate::theme::install(&ctx);
        let mut selected = TOOL_PAGES[0];
        let mut back = true;
        let _ = ctx.run_ui(eframe::egui::RawInput::default(), |ui| {
            back = tools_nav(ui, &mut selected)
        });
        assert!(!back);
        assert_eq!(selected, TOOL_PAGES[0]);
    }
}
