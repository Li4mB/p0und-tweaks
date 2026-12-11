//! View-model and app-loop tests. No window is created and nothing is
//! rendered; the agent is a fake.

use std::io;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use p0und_core::game::Game;
use p0und_core::hw::{advice, GpuVendor, HardwareReport};
use p0und_core::ipc::{Request, Response, StatusInfo};

use p0und_ui::app::{AppState, POLL_INTERVAL};
use p0und_ui::client::{map_io_error, AgentApi, AgentClient, ClientError};
use p0und_ui::pages::Page;
use p0und_ui::vm::{AgentState, DashboardVm, HwState, RevertConfirm};

fn status(pending: usize, game: Option<Game>) -> StatusInfo {
    StatusInfo {
        agent_version: "0.1.0".to_string(),
        active_game: game,
        pending_entries: pending,
        ..Default::default()
    }
}

fn report() -> HardwareReport {
    HardwareReport {
        cpu: "AMD Ryzen 7 7800X3D 8-Core Processor".to_string(),
        gpu_vendor: GpuVendor::Nvidia,
        display_gpu_vendor: Default::default(),
        gpu: "NVIDIA GeForce RTX 4070 SUPER".to_string(),
        ram_gb: 32,
        ram_mts: 4800,
        ram_rated_mts: 6000,
        nic: "Realtek Gaming 2.5GbE Family Controller".to_string(),
        free_disk_gb: 40,
        total_disk_gb: 1000,
        bios_date: "12/12/2024".to_string(),
        windows_build: 26200,
        vbs_on: true,
        desktop: true,
        wsl_capped: true,
        detected_on: "2026-11-12".to_string(),
        unreadable: vec!["nic speed".to_string()],
    }
}

// ------------------------------------------------------------ dashboard

#[test]
fn no_status_means_agent_offline_with_revert_disabled_and_a_banner() {
    let vm = DashboardVm::from_status(None, &report());
    assert_eq!(vm.agent, AgentState::Offline);
    assert!(!vm.revert_enabled);
    assert_eq!(vm.active_game, None);
    assert_eq!(vm.pending_entries, 0);
    let banner = vm.banner.expect("offline shows a banner");
    assert!(banner.contains("not running"), "{banner}");
    // Hardware is still shown without an agent: it is read locally.
    assert!(!vm.hardware_lines.is_empty());
}

#[test]
fn online_status_fills_agent_game_and_pending() {
    let s = status(3, Some(Game::Valorant));
    let vm = DashboardVm::from_status(Some(&s), &report());
    assert_eq!(
        vm.agent,
        AgentState::Online {
            version: "0.1.0".to_string()
        }
    );
    assert_eq!(vm.active_game, Some(Game::Valorant));
    assert_eq!(vm.pending_entries, 3);
    assert!(vm.revert_enabled);
    assert!(vm.banner.is_none());
}

#[test]
fn revert_is_disabled_when_nothing_is_pending() {
    let s = status(0, None);
    let mut vm = DashboardVm::from_status(Some(&s), &report());
    assert!(!vm.revert_enabled);
    // Clicking a disabled button does nothing and does not arm it.
    assert_eq!(vm.click_revert(), None);
    assert_eq!(vm.revert_confirm, RevertConfirm::Idle);
}

#[test]
fn advice_keeps_input_order_and_may_be_empty() {
    let hw = report();
    let expected = advice(&hw);
    assert!(expected.len() >= 2, "fixture should produce advice");
    let vm = DashboardVm::from_status(Some(&status(1, None)), &hw);
    assert_eq!(vm.advice, expected);

    let quiet = HardwareReport::default();
    assert!(advice(&quiet).is_empty());
    let vm = DashboardVm::from_status(Some(&status(1, None)), &quiet);
    assert!(vm.advice.is_empty());
}

#[test]
fn hardware_lines_contain_the_report_fields() {
    let hw = report();
    let vm = DashboardVm::from_status(None, &hw);
    let all: String = vm
        .hardware_lines
        .iter()
        .map(|(k, v)| format!("{k}={v}\n"))
        .collect();
    for needle in [
        hw.cpu.as_str(),
        hw.gpu.as_str(),
        "Nvidia",
        "32 GB",
        "4800",
        "6000",
        hw.nic.as_str(),
        "40 GB free of 1000 GB",
        "12/12/2024",
        "26200",
        "2026-11-12",
        "nic speed",
    ] {
        assert!(all.contains(needle), "missing {needle:?} in:\n{all}");
    }
    let get = |k: &str| {
        vm.hardware_lines
            .iter()
            .find(|(key, _)| key == k)
            .map(|(_, v)| v.as_str())
    };
    assert_eq!(get("CPU"), Some(hw.cpu.as_str()));
    assert_eq!(get("Virtualization-based security"), Some("On"));
    assert_eq!(get("Chassis"), Some("Desktop"));
}

#[test]
fn unknown_hardware_values_read_unknown_not_blank() {
    let vm = DashboardVm::from_status(None, &HardwareReport::default());
    for (k, v) in &vm.hardware_lines {
        assert!(!v.trim().is_empty(), "{k} is blank");
    }
}

#[test]
fn hardware_still_detecting_has_no_lines_and_a_note() {
    let vm = DashboardVm::build(None, &HwState::Pending);
    assert!(vm.hardware_lines.is_empty());
    assert!(vm.advice.is_empty());
    assert!(vm.hardware_note.unwrap().contains("Detecting"));

    let vm = DashboardVm::build(None, &HwState::Failed("access denied".to_string()));
    assert!(vm.hardware_lines.is_empty());
    assert!(vm.hardware_note.unwrap().contains("access denied"));
}

#[test]
fn two_step_revert_sends_exactly_one_revert_all_on_the_second_confirm() {
    let s = status(2, None);
    let mut vm = DashboardVm::from_status(Some(&s), &report());
    assert_eq!(vm.revert_confirm, RevertConfirm::Idle);

    // First click only arms.
    assert_eq!(vm.click_revert(), None);
    assert_eq!(vm.revert_confirm, RevertConfirm::Armed);
    assert!(
        vm.revert_label().contains("confirm"),
        "{}",
        vm.revert_label()
    );

    // Second click sends and resets.
    assert_eq!(vm.click_revert(), Some(Request::RevertAll));
    assert_eq!(vm.revert_confirm, RevertConfirm::Idle);

    // Reset: the next click arms again instead of sending.
    assert_eq!(vm.click_revert(), None);
    assert_eq!(vm.revert_confirm, RevertConfirm::Armed);
}

#[test]
fn cancelling_disarms_without_sending() {
    let s = status(2, None);
    let mut vm = DashboardVm::from_status(Some(&s), &report());
    assert_eq!(vm.click_revert(), None);
    vm.cancel_revert();
    assert_eq!(vm.revert_confirm, RevertConfirm::Idle);
    assert_eq!(vm.click_revert(), None, "needs two fresh clicks again");
}

#[test]
fn a_refresh_keeps_the_arm_unless_revert_became_unavailable() {
    let s = status(2, None);
    let mut vm = DashboardVm::from_status(Some(&s), &report());
    assert_eq!(vm.click_revert(), None);

    // A status poll with the same pending count keeps the arm.
    let again = DashboardVm::from_status(Some(&s), &report()).carry_over(&vm);
    assert_eq!(again.revert_confirm, RevertConfirm::Armed);

    // The agent went away: disarmed, nothing can be sent.
    let mut offline = DashboardVm::from_status(None, &report()).carry_over(&vm);
    assert_eq!(offline.revert_confirm, RevertConfirm::Idle);
    assert_eq!(offline.click_revert(), None);

    // Everything was reverted meanwhile: disarmed too.
    let none_left = DashboardVm::from_status(Some(&status(0, None)), &report()).carry_over(&vm);
    assert_eq!(none_left.revert_confirm, RevertConfirm::Idle);
}

#[test]
fn client_errors_map_to_readable_banner_text() {
    let s = status(1, None);
    let vm = DashboardVm::from_status(Some(&s), &report()).with_error(&ClientError::Timeout);
    let t = vm.banner.unwrap();
    assert!(t.contains("did not answer"), "{t}");

    let vm = DashboardVm::from_status(None, &report()).with_error(&ClientError::AgentOffline);
    let t = vm.banner.unwrap();
    assert!(t.contains("not running"), "{t}");

    let vm = DashboardVm::from_status(None, &report())
        .with_error(&ClientError::Protocol("bad line".to_string()));
    let t = vm.banner.unwrap();
    assert!(t.contains("bad line"), "{t}");
}

#[test]
fn io_errors_map_to_client_errors() {
    assert_eq!(
        map_io_error(&io::Error::from(io::ErrorKind::NotFound)),
        ClientError::AgentOffline
    );
    assert_eq!(
        map_io_error(&io::Error::from(io::ErrorKind::TimedOut)),
        ClientError::Timeout
    );
    // ERROR_PIPE_BUSY after the connect wait: the agent exists but is busy.
    assert_eq!(
        map_io_error(&io::Error::from_raw_os_error(231)),
        ClientError::Timeout
    );
    assert!(matches!(
        map_io_error(&io::Error::new(io::ErrorKind::InvalidData, "garbage")),
        ClientError::Protocol(m) if m.contains("garbage")
    ));
}

#[test]
fn agent_error_text_is_cleaned_before_display() {
    let nasty = format!("boom\n\u{1b}[31m{}", "x".repeat(1000));
    let mut vm = DashboardVm::from_status(Some(&status(1, None)), &report());
    vm.apply_revert_reply(&Ok(Response::Error(nasty)));
    let t = vm.action_error.unwrap();
    assert!(!t.contains('\n') && !t.contains('\u{1b}'));
    assert!(t.chars().count() < 400, "{}", t.chars().count());
}

#[test]
fn revert_reply_sets_a_notice() {
    let mut vm = DashboardVm::from_status(Some(&status(1, None)), &report());
    vm.apply_revert_reply(&Ok(Response::Ok));
    assert!(vm.notice.unwrap().contains("Reverted"));
    assert!(vm.action_error.is_none());
}

// ---------------------------------------------------------------- pages

#[test]
fn pages_list_has_dashboard_first_and_all_six() {
    assert_eq!(Page::ALL[0], Page::Dashboard);
    assert_eq!(Page::ALL.len(), 6);
    assert_eq!(Page::Dashboard.title(), "Dashboard");
    let mut titles: Vec<_> = Page::ALL.iter().map(|p| p.title()).collect();
    titles.sort_unstable();
    titles.dedup();
    assert_eq!(titles.len(), 6, "titles are unique");
}

// -------------------------------------------------------------- app loop

type Script = Box<dyn Fn(&Request) -> Result<Response, ClientError> + Send + Sync>;

struct FakeAgent {
    seen: Mutex<Vec<Request>>,
    script: Script,
}

impl FakeAgent {
    fn new(
        script: impl Fn(&Request) -> Result<Response, ClientError> + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(FakeAgent {
            seen: Mutex::new(Vec::new()),
            script: Box::new(script),
        })
    }
    fn seen(&self) -> Vec<Request> {
        self.seen.lock().unwrap().clone()
    }
}

impl AgentApi for FakeAgent {
    fn call(&self, r: Request) -> Result<Response, ClientError> {
        self.seen.lock().unwrap().push(r.clone());
        (self.script)(&r)
    }
}

fn app(agent: &Arc<FakeAgent>, hw: HwState) -> AppState {
    let api: Arc<dyn AgentApi> = agent.clone();
    AppState::new(AgentClient::spawn(api, || {}), hw)
}

/// Tick until `done` holds (bounded), like the event loop does when a reply
/// wakes it.
fn tick_until(app: &mut AppState, done: impl Fn(&AppState) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        app.tick(Instant::now(), true);
        if done(app) {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("condition not reached");
}

#[test]
fn first_tick_asks_for_status_and_the_reply_reaches_the_dashboard() {
    let agent = FakeAgent::new(|r| match r {
        Request::Status => Ok(Response::Status(status(4, Some(Game::Fortnite)))),
        _ => Ok(Response::Ok),
    });
    let mut app = app(&agent, HwState::Ready(Box::new(report())));
    assert_eq!(app.selected(), Page::Dashboard);
    // Before any reply the agent counts as offline.
    assert_eq!(app.dashboard().agent, AgentState::Offline);

    tick_until(&mut app, |a| a.dashboard().pending_entries == 4);
    let vm = app.dashboard();
    assert_eq!(vm.active_game, Some(Game::Fortnite));
    assert!(vm.revert_enabled);
    assert!(vm.banner.is_none());
    assert_eq!(agent.seen(), vec![Request::Status]);
}

#[test]
fn offline_agent_gives_offline_dashboard_with_banner() {
    let agent = FakeAgent::new(|_| Err(ClientError::AgentOffline));
    let mut app = app(&agent, HwState::Ready(Box::new(report())));
    tick_until(&mut app, |a| a.dashboard().banner.is_some());
    let vm = app.dashboard();
    assert_eq!(vm.agent, AgentState::Offline);
    assert!(!vm.revert_enabled);
    assert!(vm.banner.as_deref().unwrap().contains("not running"));
}

#[test]
fn timeout_keeps_the_last_status_and_shows_the_error() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let calls = Arc::new(AtomicUsize::new(0));
    let c = calls.clone();
    let agent = FakeAgent::new(move |_| {
        if c.fetch_add(1, Ordering::SeqCst) == 0 {
            Ok(Response::Status(status(2, None)))
        } else {
            Err(ClientError::Timeout)
        }
    });
    let mut app = app(&agent, HwState::Ready(Box::new(report())));
    tick_until(&mut app, |a| a.dashboard().pending_entries == 2);

    // Past the poll interval the next tick polls again, and it times out.
    let later = Instant::now() + POLL_INTERVAL + Duration::from_secs(1);
    let deadline = Instant::now() + Duration::from_secs(5);
    while app.dashboard().banner.is_none() && Instant::now() < deadline {
        app.tick(later, true);
        std::thread::sleep(Duration::from_millis(5));
    }
    let vm = app.dashboard();
    assert_eq!(vm.pending_entries, 2, "last known status is kept");
    assert!(vm.banner.as_deref().unwrap().contains("did not answer"));
}

#[test]
fn polling_waits_for_the_interval_and_only_while_allowed() {
    let agent = FakeAgent::new(|_| Ok(Response::Status(status(1, None))));
    let mut app = app(&agent, HwState::Pending);
    let t0 = Instant::now();
    tick_until(&mut app, |a| a.dashboard().pending_entries == 1);
    assert_eq!(agent.seen().len(), 1);

    // Too early: nothing sent, and the caller is told when to come back.
    let next = app.tick(t0 + Duration::from_secs(1), true);
    assert!(next.is_some());
    assert!(next.unwrap() <= POLL_INTERVAL);
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(agent.seen().len(), 1);

    // Due but the window is hidden/unfocused: no poll, no repaint timer.
    let far = Instant::now() + POLL_INTERVAL * 3;
    assert_eq!(app.tick(far, false), None);
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(agent.seen().len(), 1);

    // Due and allowed: one poll.
    app.tick(far, true);
    let deadline = Instant::now() + Duration::from_secs(5);
    while agent.seen().len() < 2 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(agent.seen(), vec![Request::Status, Request::Status]);
}

#[test]
fn revert_flow_sends_one_revert_all_then_refreshes_status() {
    let agent = FakeAgent::new(|r| match r {
        Request::Status => Ok(Response::Status(status(2, None))),
        Request::RevertAll => Ok(Response::Ok),
        _ => Ok(Response::Ok),
    });
    let mut app = app(&agent, HwState::Ready(Box::new(report())));
    tick_until(&mut app, |a| a.dashboard().pending_entries == 2);

    app.click_revert(); // arms
    assert_eq!(app.dashboard().revert_confirm, RevertConfirm::Armed);
    assert!(!agent.seen().contains(&Request::RevertAll));

    app.click_revert(); // sends
    assert_eq!(app.dashboard().revert_confirm, RevertConfirm::Idle);
    tick_until(&mut app, |a| a.dashboard().notice.is_some());
    assert!(app
        .dashboard()
        .notice
        .as_deref()
        .unwrap()
        .contains("Reverted"));

    // A status refresh follows the revert.
    let deadline = Instant::now() + Duration::from_secs(5);
    while agent
        .seen()
        .iter()
        .filter(|r| **r == Request::Status)
        .count()
        < 2
        && Instant::now() < deadline
    {
        app.tick(Instant::now(), false);
        std::thread::sleep(Duration::from_millis(5));
    }
    let seen = agent.seen();
    assert_eq!(seen.iter().filter(|r| **r == Request::RevertAll).count(), 1);
    assert_eq!(seen.iter().filter(|r| **r == Request::Status).count(), 2);
}

#[test]
fn hardware_report_arrives_from_the_worker_and_fills_the_dashboard() {
    let agent = FakeAgent::new(|_| Err(ClientError::AgentOffline));
    let api: Arc<dyn AgentApi> = agent.clone();
    let rx = p0und_ui::app::spawn_hardware_detect(|| Ok(report()), || {});
    let mut app = AppState::with_hardware_receiver(AgentClient::spawn(api, || {}), rx);
    assert!(app.dashboard().hardware_lines.is_empty());
    tick_until(&mut app, |a| !a.dashboard().hardware_lines.is_empty());
    assert!(app.dashboard().advice.len() >= 2);
}

#[test]
fn failed_hardware_detection_is_a_note_not_a_crash() {
    let agent = FakeAgent::new(|_| Err(ClientError::AgentOffline));
    let api: Arc<dyn AgentApi> = agent.clone();
    let rx =
        p0und_ui::app::spawn_hardware_detect(|| Err(io::Error::other("wmi unavailable")), || {});
    let mut app = AppState::with_hardware_receiver(AgentClient::spawn(api, || {}), rx);
    tick_until(&mut app, |a| {
        a.dashboard()
            .hardware_note
            .as_deref()
            .is_some_and(|n| n.contains("wmi unavailable"))
    });
}

#[test]
fn the_dashboard_banner_warns_only_in_the_polling_fallback() {
    let hw = HwState::Ready(Box::new(report()));
    let etw = StatusInfo {
        idle_mode: "etw".to_string(),
        ..status(0, None)
    };
    assert_eq!(DashboardVm::build(Some(&etw), &hw).idle_banner, None);
    let polling = StatusInfo {
        idle_mode: "polling".to_string(),
        idle_over_budget: true,
        active_tweaks: Vec::new(),
        ..status(0, None)
    };
    let text = DashboardVm::build(Some(&polling), &hw).idle_banner.unwrap();
    assert!(text.contains("polling fallback"), "{text}");
    assert!(
        text.contains("run the elevated agent so ETW starts"),
        "{text}"
    );
    assert_eq!(DashboardVm::build(None, &hw).idle_banner, None);
}
