//! The application: [`AppState`] holds everything that is not drawing (so
//! it is testable without a window) and [`P0undApp`] is the thin `eframe`
//! wrapper that draws it.
//!
//! Idle behaviour: the app repaints only on input, when a worker thread
//! delivers a result (it calls `request_repaint`), and, while the window is
//! visible and focused, once per [`POLL_INTERVAL`] for a status refresh.
//! There are no other timers or threads: the client worker blocks on its
//! channel and the hardware thread ends after one detection.

use std::any::Any;
use std::io;
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui;
use p0und_core::hw::HardwareReport;
use p0und_core::ipc::{Request, Response};

use crate::client::{AgentApi, AgentClient, ClientError, PipeApi, Reply};
use crate::controller::{Controller, DiskStore, Nothing, ShellLauncher, Store};
use crate::pages::dashboard::DashboardPage;
use crate::pages::{self, Outbox, Page, PageView, Shared};
use crate::screens::Screen;
use crate::vm::{DashboardVm, HwState};

/// How often the status is refreshed while the window is visible and focused.
pub const POLL_INTERVAL: Duration = Duration::from_secs(5);

/// Result of the one-off hardware detection.
pub type HwResult = io::Result<HardwareReport>;

/// Run `detect` once on its own thread and deliver the result; `wake` runs
/// after the result is queued. The thread ends right after.
pub fn spawn_hardware_detect(
    detect: impl FnOnce() -> HwResult + Send + 'static,
    wake: impl FnOnce() + Send + 'static,
) -> Receiver<HwResult> {
    let (tx, rx) = mpsc::channel();
    let spawned = thread::Builder::new()
        .name("p0und-ui-hwdetect".to_string())
        .spawn({
            let tx = tx.clone();
            move || {
                let _ = tx.send(detect());
                wake();
            }
        });
    if let Err(e) = spawned {
        let _ = tx.send(Err(io::Error::other(format!(
            "cannot start the detection thread: {e}"
        ))));
    }
    rx
}

/// Everything the window shows, without any drawing.
pub struct AppState {
    client: AgentClient,
    pages: Vec<(Page, Box<dyn PageView>)>,
    selected: Page,
    shared: Shared,
    hw_rx: Option<Receiver<HwResult>>,
    /// A `Status` request is queued or running.
    status_in_flight: bool,
    /// Ask for a status as soon as none is in flight (after an action).
    status_dirty: bool,
    last_status_sent: Option<Instant>,
    /// The first status reply (of any kind) has arrived.
    answered: bool,
    /// Builds what the screens show and acts on what they ask for.
    controller: Controller,
}

impl AppState {
    /// With a hardware state that is already known.
    pub fn new(client: AgentClient, hw: HwState) -> AppState {
        let shared = Shared {
            status: None,
            error: None,
            hw,
        };
        let mut state = AppState {
            client,
            pages: pages::registry(),
            selected: Page::Dashboard,
            shared,
            hw_rx: None,
            status_in_flight: false,
            status_dirty: false,
            last_status_sent: None,
            answered: false,
            controller: Controller::new(Box::new(Nothing), Box::new(Nothing)),
        };
        state.tell_controller_hardware(&mut Outbox::new());
        state.notify_shared();
        state
    }

    /// Use `controller` (the real one keeps its state on disk and starts
    /// real games; the default one does neither).
    pub fn with_controller(mut self, controller: Controller) -> AppState {
        self.controller = controller;
        self.tell_controller_hardware(&mut Outbox::new());
        self
    }

    pub fn controller(&self) -> &Controller {
        &self.controller
    }

    pub fn controller_mut(&mut self) -> &mut Controller {
        &mut self.controller
    }

    /// Pass the hardware report on once it is known (or known to be
    /// unavailable).
    fn tell_controller_hardware(&mut self, out: &mut Outbox) {
        match &self.shared.hw {
            HwState::Ready(report) => self.controller.on_hw(Some(report), out),
            HwState::Failed(_) => self.controller.on_hw(None, out),
            HwState::Pending => {}
        }
    }

    /// Hardware arrives later on `rx` (see [`spawn_hardware_detect`]).
    pub fn with_hardware_receiver(client: AgentClient, rx: Receiver<HwResult>) -> AppState {
        let mut state = AppState::new(client, HwState::Pending);
        state.hw_rx = Some(rx);
        state
    }

    pub fn selected(&self) -> Page {
        self.selected
    }

    pub fn select(&mut self, page: Page) {
        self.selected = page;
    }

    /// True once the agent has answered (or failed to answer) at least once;
    /// the window shows "Connecting" until then rather than flashing an
    /// offline banner.
    pub fn answered(&self) -> bool {
        self.answered
    }

    pub fn shared(&self) -> &Shared {
        &self.shared
    }

    fn dashboard_page(&self) -> Option<&DashboardPage> {
        self.pages
            .iter()
            .find(|(p, _)| *p == Page::Dashboard)
            .and_then(|(_, v)| {
                let any: &dyn Any = &**v;
                any.downcast_ref::<DashboardPage>()
            })
    }

    fn dashboard_page_mut(&mut self) -> Option<&mut DashboardPage> {
        self.pages
            .iter_mut()
            .find(|(p, _)| *p == Page::Dashboard)
            .and_then(|(_, v)| {
                let any: &mut dyn Any = &mut **v;
                any.downcast_mut::<DashboardPage>()
            })
    }

    /// The dashboard's view model.
    ///
    /// # Panics
    /// Never in practice: [`pages::registry`] always registers the dashboard
    /// page. A registry without it is a programming error.
    pub fn dashboard(&self) -> &DashboardVm {
        &self
            .dashboard_page()
            .expect("the dashboard page is registered")
            .vm
    }

    /// A click on "Revert everything": the first arms, the second sends.
    pub fn click_revert(&mut self) {
        let mut out = Outbox::new();
        if let Some(page) = self.dashboard_page_mut() {
            page.click_revert(&mut out);
        }
        self.submit_all(out);
    }

    fn submit_all(&mut self, out: Outbox) {
        for request in out {
            self.client.submit(request);
        }
    }

    fn notify_shared(&mut self) {
        for (_, page) in &mut self.pages {
            page.on_shared(&self.shared);
        }
    }

    /// Apply finished work and decide whether to ask the agent for status.
    /// Call once per `logic` pass; never blocks.
    ///
    /// `polling` says the window is visible and focused, which is the only
    /// time the periodic refresh runs. Returns how long until the next
    /// refresh is due when the caller should schedule a repaint (polling and
    /// no request in flight), else `None`: nothing is scheduled and the app
    /// sleeps until input or a reply.
    pub fn tick(&mut self, now: Instant, polling: bool) -> Option<Duration> {
        let mut changed = false;

        if let Some(rx) = &self.hw_rx {
            match rx.try_recv() {
                Ok(result) => {
                    self.shared.hw = match result {
                        Ok(report) => HwState::Ready(Box::new(report)),
                        Err(e) => HwState::Failed(e.to_string()),
                    };
                    self.hw_rx = None;
                    changed = true;
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.shared.hw =
                        HwState::Failed("the detection thread stopped early".to_string());
                    self.hw_rx = None;
                    changed = true;
                }
            }
        }

        let mut out = Outbox::new();
        if changed {
            self.tell_controller_hardware(&mut out);
        }
        while let Some(reply) = self.client.try_recv() {
            changed |= self.apply_reply(reply, &mut out);
        }
        if changed {
            self.notify_shared();
        }
        self.submit_all(out);

        let due = match self.last_status_sent {
            None => true,
            Some(t) => polling && now.saturating_duration_since(t) >= POLL_INTERVAL,
        };
        if !self.status_in_flight && (due || self.status_dirty) {
            if due {
                self.controller.on_poll();
            }
            self.client.submit(Request::Status);
            self.status_in_flight = true;
            self.status_dirty = false;
            self.last_status_sent = Some(now);
        }

        if polling && !self.status_in_flight {
            let last = self.last_status_sent.unwrap_or(now);
            let elapsed = now.saturating_duration_since(last);
            Some(POLL_INTERVAL.saturating_sub(elapsed))
        } else {
            None
        }
    }

    /// Returns true when the shared state changed.
    fn apply_reply(&mut self, reply: Reply, out: &mut Outbox) -> bool {
        if reply.request == Request::Status {
            self.status_in_flight = false;
            self.answered = true;
            match reply.result {
                Ok(Response::Status(info)) => {
                    self.shared.status = Some(info);
                    self.shared.error = None;
                }
                Ok(Response::Error(m)) => self.shared.error = Some(ClientError::Protocol(m)),
                Ok(_) => {
                    self.shared.error = Some(ClientError::Protocol(
                        "unexpected reply to a status request".to_string(),
                    ));
                }
                Err(ClientError::AgentOffline) => {
                    self.shared.status = None;
                    self.shared.error = Some(ClientError::AgentOffline);
                }
                // The agent is there but silent or garbled: keep the last
                // known status and say what went wrong.
                Err(e) => self.shared.error = Some(e),
            }
            // `shared.status` is `None` exactly when the agent is not
            // running; a slow or garbled answer keeps the last good one.
            let status = self.shared.status.clone();
            self.controller.on_status(status.as_ref(), out);
            true
        } else {
            self.controller.on_reply(&reply, out);
            // Only the pages that can be opened get answers. The old Games
            // and Tweaks pages are not shown any more and know nothing of
            // added games.
            for (page, view) in &mut self.pages {
                if pages::TOOL_PAGES.contains(page) {
                    view.on_reply(&reply, out);
                }
            }
            // Whatever the action did, the pending count may have changed.
            // A vibrance preview changes nothing the status shows and a drag
            // makes many of them, so they do not trigger a refresh.
            if !matches!(reply.request, Request::PreviewVibrance { .. }) {
                self.status_dirty = true;
            }
            false
        }
    }

    /// The window is closing: let every page undo what must not outlive it
    /// (an A/B test reverts its tweak here).
    pub fn shutdown(&mut self) {
        for (_, page) in &mut self.pages {
            page.on_close();
        }
    }

    /// Draw the current screen, or the expert tools. Requests made while
    /// drawing are submitted before returning.
    pub fn show(&mut self, ui: &mut egui::Ui) {
        let mut out = Outbox::new();
        if self.controller.tools() {
            self.show_tools(ui, &mut out);
        } else {
            self.show_screen(ui, &mut out);
        }
        self.submit_all(out);
    }

    /// One of the app's own screens, drawn from the controller's model.
    fn show_screen(&mut self, ui: &mut egui::Ui, out: &mut Outbox) {
        use crate::screens::{add, home, more, setup, tweaks};
        match self.controller.screen().clone() {
            Screen::Home => {
                let model = self.controller.home_model();
                if let Some(action) = home::home(ui, &model).action {
                    self.controller.on_home(action, out);
                }
            }
            Screen::Tweaks => {
                let model = self.controller.tweaks_model();
                if let Some(action) = tweaks::tweaks(ui, &model).action {
                    self.controller.on_tweaks(action, out);
                }
            }
            Screen::Setup(id) => match self.controller.setup_model(&id) {
                Some(model) => {
                    if let Some(action) = setup::setup(ui, &model).action {
                        self.controller.on_setup(&id, action, out);
                    }
                }
                // Not a game the app knows: there is nothing to set up.
                None => self.controller.on_setup(&id, setup::SetupAction::Back, out),
            },
            Screen::More => {
                let model = self.controller.more_model();
                if let Some(action) = more::more(ui, &model).action {
                    self.controller.on_more(action, out);
                }
            }
            Screen::Add => {
                let model = self.controller.add_model();
                if let Some(action) = add::add(ui, &model).action {
                    self.controller.on_add(action, out);
                }
            }
        }
    }

    /// The expert tools: the older pages, with a sidebar and a way back.
    fn show_tools(&mut self, ui: &mut egui::Ui, out: &mut Outbox) {
        if !pages::TOOL_PAGES.contains(&self.selected) {
            self.selected = pages::TOOL_PAGES[0];
        }
        let mut selected = self.selected;
        let mut back = false;
        egui::Panel::left("tools-nav")
            .resizable(false)
            .exact_size(168.0)
            .show_separator_line(false)
            .frame(egui::Frame::new().fill(crate::theme::PANEL))
            .show(ui, |ui| back = pages::tools_nav(ui, &mut selected));
        self.selected = selected;
        let current = self.selected;
        egui::CentralPanel::default_margins().show(ui, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                if let Some((_, page)) = self.pages.iter_mut().find(|(p, _)| *p == current) {
                    page.ui(ui, out);
                }
            });
        });
        if back {
            self.controller.leave_tools();
        }
    }
}

/// The `eframe` wrapper.
pub struct P0undApp {
    state: AppState,
    /// Close the window after this long (smoke test only).
    exit_at: Option<Instant>,
    /// The size the window opens at, in the app's points.
    window_size: [f32; 2],
    /// Passes left in which to colour the window's frame (it can only be
    /// done once the window exists); 0 when done or given up.
    frame_tries: u8,
    #[cfg(feature = "demo")]
    demo: Option<crate::demo::DemoRun>,
}

impl P0undApp {
    pub fn new(state: AppState, exit_after: Option<Duration>) -> P0undApp {
        P0undApp {
            state,
            exit_at: exit_after.map(|d| Instant::now() + d),
            window_size: crate::WINDOW_SIZE,
            frame_tries: 30,
            #[cfg(feature = "demo")]
            demo: None,
        }
    }

    /// Run as a demo: its gallery, window size and picture taking.
    #[cfg(feature = "demo")]
    pub fn with_demo(mut self, demo: crate::demo::DemoRun) -> P0undApp {
        if let Some(size) = demo.size() {
            self.window_size = size;
        }
        self.demo = Some(demo);
        self
    }
}

/// Whether the window is one the user can see and is using. egui reports
/// `focused` and `minimized` per viewport; either may be unknown (`None`),
/// in which case focus counts as unknown (no polling) and minimized as not
/// minimized.
fn user_is_looking(ctx: &egui::Context) -> bool {
    ctx.input(|i| {
        let v = i.viewport();
        v.focused == Some(true) && v.minimized != Some(true)
    })
}

impl eframe::App for P0undApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Stay on whole screen pixels, also after the window moves to a
        // monitor with another Windows scaling. A no-op once it is right.
        crate::theme::sync_scale(ctx);
        // Windows sizes the window in its own scaled units; once the scale
        // is settled, give it the sizes in the app's points.
        crate::theme::sync_window(ctx, self.window_size, crate::MIN_WINDOW_SIZE);
        if self.frame_tries > 0 {
            let done = p0und_win::windowframe::apply_to_own_window(
                crate::TITLE,
                crate::theme::frame_colors(),
            );
            self.frame_tries = if done { 0 } else { self.frame_tries - 1 };
        }
        #[cfg(feature = "demo")]
        if let Some(demo) = &mut self.demo {
            demo.logic(ctx);
        }
        let polling = user_is_looking(ctx);
        if let Some(next) = self.state.tick(Instant::now(), polling) {
            ctx.request_repaint_after(next.max(Duration::from_millis(50)));
        }
        if let Some(at) = self.exit_at {
            let left = at.saturating_duration_since(Instant::now());
            if left.is_zero() {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            } else {
                ctx.request_repaint_after(left);
            }
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        #[cfg(feature = "demo")]
        if let Some(demo) = &mut self.demo {
            if demo.draw(ui) {
                return;
            }
        }
        self.state.show(ui);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.state.shutdown();
    }

    /// What the window is cleared to before anything is drawn: the theme's
    /// black, so no other colour shows through while a frame is building.
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        crate::theme::BG.to_normalized_gamma_f32()
    }
}

/// Options for [`crate::run`].
#[derive(Debug, Clone, Default)]
pub struct RunOptions {
    /// Close the window after this long. For the smoke test only.
    pub exit_after: Option<Duration>,
    /// Run against a made-up agent (see [`crate::demo`]).
    #[cfg(feature = "demo")]
    pub demo: Option<crate::demo::DemoOptions>,
}

/// A client and state for demo mode: a made-up agent, no pipe, and no
/// hardware detection (nothing is read from this PC; the PC is made up too).
#[cfg(feature = "demo")]
pub fn demo_state(ctx: &egui::Context, state: crate::demo::DemoState) -> AppState {
    let api: Arc<dyn AgentApi> = Arc::new(crate::demo::DemoApi::new(state));
    let wake = {
        let ctx = ctx.clone();
        move || ctx.request_repaint()
    };
    // A made-up PC, so the switch does not wait for a look at the real one.
    let pc = p0und_core::hw::HardwareReport {
        gpu_vendor: p0und_core::hw::GpuVendor::Nvidia,
        desktop: true,
        ..Default::default()
    };
    AppState::new(AgentClient::spawn(api, wake), HwState::Ready(Box::new(pc)))
}

/// Build the real client and hardware worker around an egui context.
pub fn real_state(ctx: &egui::Context) -> AppState {
    let api: Arc<dyn AgentApi> = Arc::new(PipeApi::for_current_user());
    let wake = {
        let ctx = ctx.clone();
        move || ctx.request_repaint()
    };
    let client = AgentClient::spawn(api, wake.clone());
    // Detection takes a few hundred milliseconds; once, off the UI thread.
    let rx = spawn_hardware_detect(p0und_win::hwdetect::detect, wake);
    // The real controller keeps the switch on disk and starts real games.
    let store: Box<dyn Store> = match p0und_win::paths::app_data_dir() {
        Ok(dir) => Box::new(DiskStore::new(dir)),
        Err(_) => Box::new(Nothing),
    };
    AppState::with_hardware_receiver(client, rx)
        .with_controller(Controller::new(store, Box::new(ShellLauncher)))
}

#[cfg(test)]
mod shell_tests {
    use super::*;
    use crate::controller::Controller;
    use crate::screens::home::{self, HomeAction, Power};
    use crate::screens::more::MoreAction;
    use crate::screens::Screen;
    use crate::testkit::{click, input_sized, themed};
    use p0und_core::ipc::{Capabilities, StatusInfo};
    use std::sync::Mutex;

    const SIZE: [f32; 2] = [960.0, 640.0];

    /// An agent that records what it is asked and says yes to everything.
    #[derive(Default)]
    struct Recorder {
        calls: Mutex<Vec<Request>>,
    }

    impl AgentApi for Recorder {
        fn call(&self, r: Request) -> Result<Response, ClientError> {
            self.calls.lock().unwrap().push(r.clone());
            Ok(match r {
                Request::Status => Response::Status(online()),
                _ => Response::Ok,
            })
        }
    }

    fn online() -> StatusInfo {
        StatusInfo {
            agent_version: "test".to_string(),
            elevated: true,
            capabilities: Capabilities {
                bench_tweak: true,
                standing_apply: true,
                stretch: true,
                vibrance: true,
                dev_mode: true,
            },
            hardware_ready: true,
            ..StatusInfo::default()
        }
    }

    /// A window whose look at the hardware is over (it found nothing, which
    /// is all these tests need).
    fn state() -> (AppState, Arc<Recorder>) {
        state_with(HwState::Failed("not looked at in tests".to_string()))
    }

    fn state_with(hw: HwState) -> (AppState, Arc<Recorder>) {
        let api = Arc::new(Recorder::default());
        let client = AgentClient::spawn(api.clone(), || {});
        (AppState::new(client, hw), api)
    }

    /// Hand the shell a status answer, as the client thread would.
    fn answer_status(state: &mut AppState, result: Result<Response, ClientError>) {
        let mut out = Outbox::new();
        state.apply_reply(
            Reply {
                request: Request::Status,
                result,
            },
            &mut out,
        );
        state.submit_all(out);
    }

    fn wait_for(api: &Recorder, wanted: impl Fn(&Request) -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if api.calls.lock().unwrap().iter().any(&wanted) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }

    #[test]
    fn the_window_opens_on_the_home_screen_and_waits_for_the_first_answer() {
        let (mut state, _api) = state();
        assert_eq!(*state.controller().screen(), Screen::Home);
        assert_eq!(
            state.controller().home_model().power,
            Power::Changing(false)
        );
        let ctx = themed();
        let _ = ctx.run_ui(input_sized(SIZE, vec![]), |ui| state.show(ui));
    }

    #[test]
    fn an_agent_that_is_not_running_gives_the_locked_switch() {
        let (mut state, _api) = state();
        answer_status(&mut state, Err(ClientError::AgentOffline));
        assert_eq!(state.controller().home_model().power, Power::NotRunning);
    }

    #[test]
    fn the_switch_waits_until_the_hardware_has_been_looked_at() {
        let (mut state, _api) = state_with(HwState::Pending);
        answer_status(&mut state, Ok(Response::Status(online())));
        assert_eq!(
            state.controller().home_model().power,
            Power::Changing(false)
        );
        state.shared.hw = HwState::Failed("no answer".to_string());
        state.tell_controller_hardware(&mut Outbox::new());
        assert_eq!(state.controller().home_model().power, Power::Off);
    }

    #[test]
    fn a_slow_answer_does_not_make_the_app_think_the_agent_is_gone() {
        let (mut state, _api) = state();
        answer_status(&mut state, Ok(Response::Status(online())));
        answer_status(&mut state, Err(ClientError::Timeout));
        assert_eq!(state.controller().home_model().power, Power::Off);
    }

    #[test]
    fn a_click_on_the_big_switch_reaches_the_agent() {
        let (mut state, api) = state();
        answer_status(&mut state, Ok(Response::Status(online())));
        assert_eq!(state.controller().home_model().power, Power::Off);
        let ctx = themed();
        // Where the switch is: lay the same model out the same way.
        let model = state.controller().home_model();
        click(&ctx, SIZE, |ui| {
            state.show(ui);
            None
        });
        let layout_ctx = themed();
        let mut switch = None;
        let _ = layout_ctx.run_ui(input_sized(SIZE, vec![]), |ui| {
            switch = home::home(ui, &model).switch
        });
        let switch = switch.expect("the switch is on the home screen");
        click(&ctx, SIZE, |ui| {
            state.show(ui);
            Some(switch)
        });
        assert!(
            wait_for(
                &api,
                |r| matches!(r, Request::ApplyStandingTweak { tweak_id } if tweak_id == "gamedvr_off")
            ),
            "asked: {:?}",
            api.calls.lock().unwrap()
        );
    }

    #[test]
    fn every_screen_and_the_tools_draw_in_the_real_shell() {
        let (mut state, _api) = state();
        answer_status(&mut state, Ok(Response::Status(online())));
        let ctx = themed();
        let draw = |state: &mut AppState| {
            for _ in 0..2 {
                let _ = ctx.run_ui(input_sized(crate::MIN_WINDOW_SIZE, vec![]), |ui| {
                    state.show(ui)
                });
            }
        };
        let mut out = Outbox::new();
        for action in [
            HomeAction::ChooseTweaks,
            HomeAction::Setup("fortnite".to_string()),
            HomeAction::Setup("no-such-game".to_string()),
            HomeAction::More,
        ] {
            state.controller_mut().on_home(action, &mut out);
            draw(&mut state);
        }
        assert_eq!(*state.controller().screen(), Screen::More);
        state.controller_mut().on_more(MoreAction::Tools, &mut out);
        assert!(state.controller().tools());
        for page in pages::TOOL_PAGES {
            state.select(page);
            draw(&mut state);
        }
        // A page that is not a tool is never shown there.
        state.select(Page::Tweaks);
        draw(&mut state);
        assert!(pages::TOOL_PAGES.contains(&state.selected()));
        state.controller_mut().leave_tools();
        draw(&mut state);
    }

    #[test]
    fn a_game_with_no_setup_sends_the_person_back_home() {
        let (mut state, _api) = state();
        answer_status(&mut state, Ok(Response::Status(online())));
        let mut out = Outbox::new();
        state
            .controller_mut()
            .on_home(HomeAction::Setup("no-such-game".to_string()), &mut out);
        let ctx = themed();
        let _ = ctx.run_ui(input_sized(SIZE, vec![]), |ui| state.show(ui));
        assert_eq!(*state.controller().screen(), Screen::Home);
    }

    #[test]
    fn a_controller_can_be_swapped_in() {
        let (state, _api) = state();
        let state = state.with_controller(Controller::new(
            Box::new(crate::controller::Nothing),
            Box::new(crate::controller::Nothing),
        ));
        assert_eq!(*state.controller().screen(), Screen::Home);
    }

    #[test]
    fn answers_about_an_added_game_are_safe_for_every_page() {
        use p0und_core::game::{CustomId, Game};
        use p0und_core::games::CustomGame;
        use p0und_core::session::Profile;
        let (mut state, _api) = state();
        let id = CustomId::new(1).unwrap();
        let added = Game::Custom(id);
        let mut status = online();
        status.added_games = vec![CustomGame {
            id,
            name: "Rocket".to_string(),
            path: r"D:\Games\Rocket\rocket.exe".to_string(),
        }];
        answer_status(&mut state, Ok(Response::Status(status)));
        let refused = || Ok(Response::Error("no".to_string()));
        let replies: Vec<(Request, Result<Response, ClientError>)> = vec![
            (Request::SetProfile(Profile::new(added)), Ok(Response::Ok)),
            (Request::SetProfile(Profile::new(added)), refused()),
            (
                Request::SetVibrance {
                    game: added,
                    percent: 70,
                },
                Ok(Response::Ok),
            ),
            (
                Request::SetVibrance {
                    game: added,
                    percent: 70,
                },
                refused(),
            ),
            (
                Request::ApplyStretch {
                    game: added,
                    preset: "1440x1080-stretched".to_string(),
                },
                Ok(Response::Ok),
            ),
            (Request::RestoreNative { game: added }, Ok(Response::Ok)),
            (
                Request::ApplyProfileNow { game: added },
                Ok(Response::Json(serde_json::json!({ "applied": 1 }))),
            ),
            (Request::RemoveGame { game: added }, Ok(Response::Ok)),
        ];
        for (request, result) in replies {
            let mut out = Outbox::new();
            state.apply_reply(Reply { request, result }, &mut out);
        }
        // The older pages that are still shown keep getting their answers.
        assert!(state.pages.iter().any(|(p, _)| *p == Page::Bench));
    }
}
