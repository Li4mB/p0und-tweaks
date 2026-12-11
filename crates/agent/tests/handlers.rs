//! The answer to every request, the test-tweak rules, the deadlines and the
//! slow-tweak queue, against fakes. Nothing here touches the machine.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use p0und_agent::{Agent, AgentDeps, AgentParts, CatalogueInputs, Clock, Elevation, VibrancePart};
use p0und_core::devmode::{DevModeConfig, ProcInfo};
use p0und_core::display::DisplayMode;
use p0und_core::game::Game;
use p0und_core::hw::HardwareReport;
use p0und_core::ipc::{BenchSpec, Request, Response, StatusInfo};
use p0und_core::journal::Scope;
use p0und_core::session::Profile;
use p0und_core::state::{FakeSystem, Hive, StateKey, SysError, SystemState};
use p0und_core::stretch::StretchHost;
use p0und_core::tweak::{Cadence, Evidence, Risk, TweakSpec};
use p0und_core::vibrance::{VibranceDevice, VibranceSaved};

// ------------------------------------------------------------- fixtures

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        static N: AtomicU32 = AtomicU32::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let p = std::env::temp_dir().join(format!(
            "p0und-handlers-it-{}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst),
            nanos
        ));
        std::fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

type Shared<T> = Arc<Mutex<T>>;

fn shared<T>(v: T) -> Shared<T> {
    Arc::new(Mutex::new(v))
}

const DEV: &str = r"\\.\DISPLAY1";
const NATIVE: DisplayMode = DisplayMode {
    w: 1920,
    h: 1080,
    hz: 200,
};
const FN_EXE: &str = "FortniteClient-Win64-Shipping.exe";
const VAL_EXE: &str = "VALORANT-Win64-Shipping.exe";
const FORTNITE_INI: &str = "[/Script/FortniteGame.FortGameUserSettings]\r\nResolutionSizeX=1920\r\nResolutionSizeY=1080\r\nFullscreenMode=1\r\n";

fn reg(name: &str) -> StateKey {
    StateKey::Registry {
        hive: Hive::Hkcu,
        path: "Software\\p0und-test".to_string(),
        name: name.to_string(),
    }
}

fn svc(name: &str) -> StateKey {
    StateKey::ServiceRunning { name: name.into() }
}

fn spec(
    id: &'static str,
    cadence: Cadence,
    needs_reboot: bool,
    sets: Vec<(StateKey, &str)>,
) -> TweakSpec {
    TweakSpec {
        id,
        title: "test tweak",
        risk: Risk::None,
        evidence: Evidence::Proven,
        cadence,
        sets: sets.into_iter().map(|(k, v)| (k, v.to_string())).collect(),
        needs_reboot,
        source: "test",
        default_enabled: false,
        requires: vec![],
    }
}

fn specs() -> Vec<TweakSpec> {
    vec![
        spec("ta", Cadence::PerSession, false, vec![(reg("a"), "a1")]),
        spec("tb", Cadence::PerSession, false, vec![(reg("b"), "b1")]),
        spec(
            "svc1",
            Cadence::PerSession,
            false,
            vec![(svc("s1"), "stopped")],
        ),
        spec(
            "svc2",
            Cadence::PerSession,
            false,
            vec![(svc("s2"), "stopped")],
        ),
        spec("stand", Cadence::Standing, false, vec![(reg("st"), "st1")]),
        spec("reboot", Cadence::Standing, true, vec![(reg("rb"), "rb1")]),
        spec(
            "reboot_ps",
            Cadence::PerSession,
            true,
            vec![(reg("rp"), "rp1")],
        ),
    ]
}

fn p(pid: u32, image: &str) -> ProcInfo {
    ProcInfo {
        pid,
        ppid: 0,
        image: image.to_string(),
    }
}

#[derive(Clone, Default)]
struct Script(Shared<Vec<ProcInfo>>);

impl Script {
    fn set(&self, v: Vec<ProcInfo>) {
        *self.0.lock().unwrap() = v;
    }
    fn fortnite(&self) {
        self.set(vec![p(4, "System"), p(4242, FN_EXE)]);
    }
    fn valorant(&self) {
        self.set(vec![p(4, "System"), p(5000, VAL_EXE)]);
    }
    fn none(&self) {
        self.set(vec![p(4, "System")]);
    }
    fn source(&self) -> Box<dyn FnMut() -> io::Result<Vec<ProcInfo>> + Send> {
        let s = self.clone();
        Box::new(move || Ok(s.0.lock().unwrap().clone()))
    }
}

/// A system that is slow (and recorded) on service writes.
struct SlowSys {
    inner: FakeSystem,
    delay: Duration,
    service_writes: Shared<Vec<String>>,
}

impl SystemState for SlowSys {
    fn read(&self, k: &StateKey) -> Result<Option<String>, SysError> {
        self.inner.read(k)
    }
    fn write(&mut self, k: &StateKey, v: &str) -> Result<(), SysError> {
        if let StateKey::ServiceRunning { name } = k {
            if v == "stopped" {
                std::thread::sleep(self.delay);
            }
            self.service_writes
                .lock()
                .unwrap()
                .push(format!("{name}={v}"));
        }
        self.inner.write(k, v)
    }
    fn remove(&mut self, k: &StateKey) -> Result<(), SysError> {
        self.inner.remove(k)
    }
}

struct FakeDevice(Shared<i32>);

impl VibranceDevice for FakeDevice {
    fn get(&self) -> Result<i32, String> {
        Ok(*self.0.lock().unwrap())
    }
    fn set(&mut self, level: i32) -> Result<(), String> {
        *self.0.lock().unwrap() = level;
        Ok(())
    }
    fn range(&self) -> (i32, i32) {
        (0, 100)
    }
    fn default_level(&self) -> i32 {
        50
    }
}

struct FakeStretchHost(PathBuf);

impl StretchHost for FakeStretchHost {
    fn primary_device(&mut self) -> Result<String, String> {
        Ok(DEV.to_string())
    }
    fn native_mode(&mut self, _d: &str) -> Result<DisplayMode, String> {
        Ok(NATIVE)
    }
    fn available_modes(&mut self, _d: &str) -> Result<Vec<DisplayMode>, String> {
        let mut v = vec![NATIVE];
        for pr in p0und_core::stretch::PRESETS {
            v.push(DisplayMode {
                w: pr.w,
                h: pr.h,
                hz: 200,
            });
        }
        Ok(v)
    }
    fn nv_scaling_supported(&mut self, _d: &str) -> bool {
        true
    }
    fn game_running(&mut self, _g: Game) -> bool {
        false
    }
    fn config_path(&mut self, _g: Game) -> Option<PathBuf> {
        Some(self.0.clone())
    }
}

struct FakeElevation(bool);

impl Elevation for FakeElevation {
    fn is_elevated(&self) -> bool {
        self.0
    }
}

/// A clock the test moves by hand.
#[derive(Clone)]
struct FakeClock {
    base: Instant,
    offset: Shared<Duration>,
}

impl FakeClock {
    fn new() -> FakeClock {
        FakeClock {
            base: Instant::now(),
            offset: shared(Duration::ZERO),
        }
    }
    fn advance(&self, d: Duration) {
        *self.offset.lock().unwrap() += d;
    }
    fn clock(&self) -> Clock {
        let c = self.clone();
        Arc::new(move || c.base + *c.offset.lock().unwrap())
    }
}

struct Rig {
    d: TempDir,
    script: Script,
    clock: FakeClock,
    level: Shared<i32>,
    service_writes: Shared<Vec<String>>,
}

impl Rig {
    fn new() -> Rig {
        let d = TempDir::new();
        std::fs::write(d.path().join("fortnite.ini"), FORTNITE_INI).unwrap();
        Rig {
            d,
            script: Script::default(),
            clock: FakeClock::new(),
            level: shared(50),
            service_writes: shared(Vec::new()),
        }
    }

    fn sys(&self, delay: Duration) -> SlowSys {
        SlowSys {
            inner: FakeSystem::new()
                .with(reg("a"), "a0")
                .with(reg("b"), "b0")
                .with(reg("st"), "st0")
                .with(reg("rb"), "rb0")
                .with(reg("rp"), "rp0")
                .with(svc("s1"), "running")
                .with(svc("s2"), "running")
                .with(
                    StateKey::DisplayMode {
                        device: DEV.to_string(),
                    },
                    &NATIVE.to_text(),
                )
                .with(
                    StateKey::NvScaling {
                        device: DEV.to_string(),
                    },
                    "1",
                ),
            delay,
            service_writes: self.service_writes.clone(),
        }
    }

    fn deps(&self, delay: Duration, f: impl FnOnce(&mut AgentDeps<SlowSys>)) -> AgentDeps<SlowSys> {
        self.script.none();
        let mut deps = AgentDeps::new(
            self.sys(delay),
            self.d.path().join("journal"),
            self.d.path().join("profiles"),
            self.script.source(),
        );
        deps.settings_dir = self.d.path().join("settings");
        deps.specs = specs();
        let mut fortnite = Profile::new(Game::Fortnite);
        fortnite.tweak_ids = vec!["ta".into()];
        deps.profiles = vec![fortnite];
        deps.parts = AgentParts {
            stretch_host: Some(Box::new(FakeStretchHost(
                self.d.path().join("fortnite.ini"),
            ))),
            vibrance: Some(VibrancePart {
                device: Box::new(FakeDevice(self.level.clone())),
                display: DEV.to_string(),
                saved: VibranceSaved::default(),
            }),
            elevation: Box::new(FakeElevation(true)),
            clock: self.clock.clock(),
            ..AgentParts::default()
        };
        f(&mut deps);
        deps
    }

    fn start(&self) -> Agent<SlowSys> {
        Agent::start(self.deps(Duration::ZERO, |_| {})).unwrap()
    }

    fn start_with(&self, f: impl FnOnce(&mut AgentDeps<SlowSys>)) -> Agent<SlowSys> {
        Agent::start(self.deps(Duration::ZERO, f)).unwrap()
    }
}

fn val(a: &Agent<SlowSys>, name: &str) -> Option<String> {
    a.session().sys().inner.get(&reg(name)).cloned()
}

fn pending(a: &Agent<SlowSys>) -> usize {
    a.session().journal().pending().len()
}

fn status(a: &mut Agent<SlowSys>) -> StatusInfo {
    match a.handle_request(Request::Status) {
        Response::Status(s) => s,
        other => panic!("not a status: {other:?}"),
    }
}

fn is_error(r: &Response) -> bool {
    matches!(r, Response::Error(_))
}

fn error_text(r: Response) -> String {
    match r {
        Response::Error(m) => m,
        other => panic!("expected an error, got {other:?}"),
    }
}

fn apply_test(id: &str, game: Game) -> Request {
    Request::ApplyTweakTest {
        tweak_id: id.to_string(),
        game,
    }
}

fn revert_test(id: &str) -> Request {
    Request::RevertTweakTest {
        tweak_id: id.to_string(),
    }
}

fn start_fortnite(rig: &Rig, a: &mut Agent<SlowSys>) {
    rig.script.fortnite();
    a.poll_once();
    assert_eq!(a.session().active(), Some(Game::Fortnite));
}

// ======================================================= every variant

/// Adding a `Request` variant breaks this match until the table below covers
/// it.
fn variant_name(r: &Request) -> &'static str {
    match r {
        Request::Status => "Status",
        Request::RevertAll => "RevertAll",
        Request::SetVibrance { .. } => "SetVibrance",
        Request::PreviewVibrance { .. } => "PreviewVibrance",
        Request::SetProfile(_) => "SetProfile",
        Request::ApplyStretch { .. } => "ApplyStretch",
        Request::ApplyTweakTest { .. } => "ApplyTweakTest",
        Request::RevertTweakTest { .. } => "RevertTweakTest",
        Request::StartBench(_) => "StartBench",
        Request::GetDevMode => "GetDevMode",
        Request::SetDevMode(_) => "SetDevMode",
        Request::ApplyStandingTweak { .. } => "ApplyStandingTweak",
        Request::RevertStandingTweak { .. } => "RevertStandingTweak",
        Request::ApplyProfileNow { .. } => "ApplyProfileNow",
        Request::RestoreNative { .. } => "RestoreNative",
        Request::AddGame { .. } => "AddGame",
        Request::RemoveGame { .. } => "RemoveGame",
    }
}

fn one_of_each() -> Vec<Request> {
    vec![
        Request::Status,
        Request::RevertAll,
        Request::SetVibrance {
            game: Game::Fortnite,
            percent: 60,
        },
        Request::PreviewVibrance { percent: 70 },
        Request::SetProfile(Profile::new(Game::Valorant)),
        Request::ApplyStretch {
            game: Game::Fortnite,
            preset: "1440x1080-stretched".into(),
        },
        apply_test("ta", Game::Fortnite),
        revert_test("ta"),
        Request::StartBench(BenchSpec {
            game: Game::Fortnite,
            label: "x".into(),
            seconds: 30,
        }),
        Request::GetDevMode,
        Request::SetDevMode(DevModeConfig::default()),
        Request::ApplyStandingTweak {
            tweak_id: "stand".into(),
        },
        Request::RevertStandingTweak {
            tweak_id: "stand".into(),
        },
        Request::ApplyProfileNow {
            game: Game::Fortnite,
        },
        Request::RestoreNative {
            game: Game::Fortnite,
        },
        // Added, then removed again: the first added game is number 1.
        Request::AddGame {
            name: "Table".into(),
            path: r"D:\Games\Table\zz-it-table.exe".into(),
        },
        Request::RemoveGame {
            game: Game::Custom(p0und_core::game::CustomId::new(1).unwrap()),
        },
    ]
}

#[test]
fn every_request_variant_gets_a_response_and_failures_are_errors() {
    let reqs = one_of_each();
    let mut names: Vec<&str> = reqs.iter().map(variant_name).collect();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), 17, "one example per variant");

    let rig = Rig::new();
    let mut a = rig.start();
    // No game is running: the ones that need a game must be errors.
    let expect_error = ["ApplyTweakTest", "StartBench"];
    for req in reqs {
        let name = variant_name(&req);
        let r = a.handle_request(req);
        if expect_error.contains(&name) {
            assert!(is_error(&r), "{name}: {r:?}");
        } else {
            assert!(!is_error(&r), "{name}: {r:?}");
        }
    }
    // The same table with a game running and an agent without any host.
    let mut bare =
        Agent::start(rig.deps(Duration::ZERO, |d| d.parts = AgentParts::default())).unwrap();
    for req in one_of_each() {
        let name = variant_name(&req);
        let r = bare.handle_request(req);
        // Never a panic; vibrance/stretch without a host are errors.
        if matches!(name, "SetVibrance" | "PreviewVibrance" | "ApplyStretch") {
            assert!(is_error(&r), "{name}: {r:?}");
        }
    }
}

#[test]
fn invalid_requests_are_errors_and_a_bad_line_does_not_stop_the_agent() {
    let rig = Rig::new();
    let mut a = rig.start();
    let r = a.handle_request(Request::PreviewVibrance { percent: 200 });
    assert!(is_error(&r));
    let reply = a.handle_line("{not json");
    assert!(reply.contains("Error"), "{reply}");
    assert!(!is_error(&a.handle_request(Request::Status)));
}

#[test]
fn start_bench_points_at_the_client_side_flow() {
    let rig = Rig::new();
    let mut a = rig.start();
    let m = error_text(a.handle_request(Request::StartBench(BenchSpec {
        game: Game::Fortnite,
        label: "x".into(),
        seconds: 30,
    })));
    assert!(m.contains("p0und bench"), "{m}");
}

// ================================================================ status

#[test]
fn status_reports_the_new_fields() {
    let rig = Rig::new();
    let mut a = rig.start_with(|d| {
        d.parts.catalogue = Some(CatalogueInputs {
            adapter_guid: Some("{AAAA-BBBB}".into()),
            active_scheme: Some("381b4222-f694-41f0-9685-ff5bb260df2e".into()),
        });
    });
    let s = status(&mut a);
    assert!(s.elevated);
    assert_eq!(s.adapter_guid.as_deref(), Some("{AAAA-BBBB}"));
    assert_eq!(
        s.active_scheme.as_deref(),
        Some("381b4222-f694-41f0-9685-ff5bb260df2e")
    );
    assert!(s.capabilities.bench_tweak && s.capabilities.standing_apply);
    assert!(s.capabilities.stretch && s.capabilities.vibrance);
    assert!(!s.capabilities.dev_mode);
    assert!(s.test_tweak.is_none() && s.armed_stretch.is_none());

    start_fortnite(&rig, &mut a);
    assert_eq!(
        a.handle_request(apply_test("tb", Game::Fortnite)),
        Response::Ok
    );
    assert_eq!(status(&mut a).test_tweak.as_deref(), Some("tb"));
}

#[test]
fn status_names_the_armed_stretch_game() {
    let rig = Rig::new();
    let mut a = rig.start();
    assert_eq!(
        a.handle_request(Request::ApplyStretch {
            game: Game::Fortnite,
            preset: "1440x1080-stretched".into()
        }),
        Response::Ok
    );
    assert_eq!(status(&mut a).armed_stretch, Some(Game::Fortnite));
}

// ====================================================== revert all

#[test]
fn revert_all_clears_standing_entries_the_test_tweak_and_the_preview() {
    let rig = Rig::new();
    let mut a = rig.start();
    assert!(matches!(
        a.handle_request(Request::ApplyStandingTweak {
            tweak_id: "stand".into()
        }),
        Response::Json(_)
    ));
    start_fortnite(&rig, &mut a);
    assert_eq!(
        a.handle_request(apply_test("tb", Game::Fortnite)),
        Response::Ok
    );
    assert_eq!(
        a.handle_request(Request::PreviewVibrance { percent: 90 }),
        Response::Ok
    );
    assert_eq!(*rig.level.lock().unwrap(), 90);
    assert_eq!(a.handle_request(Request::RevertAll), Response::Ok);
    assert_eq!(pending(&a), 0);
    assert_eq!(val(&a, "st").as_deref(), Some("st0"));
    assert_eq!(val(&a, "b").as_deref(), Some("b0"));
    assert_eq!(*rig.level.lock().unwrap(), 50);
    let s = status(&mut a);
    assert!(s.test_tweak.is_none());
    assert!(a.wake_in().is_none(), "no timer once nothing is active");
}

// ============================================================ profiles

#[test]
fn set_profile_rejects_unknown_tweaks_and_bad_stretch_and_saves_atomically() {
    let rig = Rig::new();
    let mut a = rig.start();
    let mut p = Profile::new(Game::Valorant);
    p.tweak_ids = vec!["ta".into(), "no_such_tweak".into()];
    let m = error_text(a.handle_request(Request::SetProfile(p)));
    assert!(m.contains("no_such_tweak"), "{m}");
    assert!(!rig.d.path().join("profiles").join("valorant.toml").exists());

    let mut p = Profile::new(Game::Valorant);
    p.stretch = Some("banana".into());
    assert!(is_error(&a.handle_request(Request::SetProfile(p))));

    let mut p = Profile::new(Game::Valorant);
    p.tweak_ids = vec!["ta".into(), "demote_background_apps".into()];
    p.stretch = Some("1440x1080-blackbars".into());
    p.vibrance_percent = Some(65);
    assert_eq!(
        a.handle_request(Request::SetProfile(p.clone())),
        Response::Ok
    );
    let on_disk = Profile::load(&rig.d.path().join("profiles"), Game::Valorant)
        .unwrap()
        .unwrap();
    assert_eq!(on_disk, p);
    assert_eq!(a.session().profile(Game::Valorant), Some(&p));
    assert!(!rig
        .d
        .path()
        .join("profiles")
        .join("valorant.toml.tmp")
        .exists());

    // Applied at the next Started.
    rig.script.valorant();
    a.poll_once();
    assert_eq!(val(&a, "a").as_deref(), Some("a1"));
}

#[test]
fn set_vibrance_saves_the_percentage_in_the_profile() {
    let rig = Rig::new();
    let mut a = rig.start();
    assert_eq!(
        a.handle_request(Request::SetVibrance {
            game: Game::Valorant,
            percent: 72
        }),
        Response::Ok
    );
    let on_disk = Profile::load(&rig.d.path().join("profiles"), Game::Valorant)
        .unwrap()
        .unwrap();
    assert_eq!(on_disk.vibrance_percent, Some(72));
}

// =========================================================== preview

#[test]
fn a_preview_ends_after_thirty_seconds_without_a_refresh() {
    let rig = Rig::new();
    let mut a = rig.start();
    assert!(a.wake_in().is_none(), "idle: no deadline at all");
    assert_eq!(
        a.handle_request(Request::PreviewVibrance { percent: 80 }),
        Response::Ok
    );
    assert_eq!(*rig.level.lock().unwrap(), 80);
    assert_eq!(a.wake_in(), Some(Duration::from_secs(30)));

    rig.clock.advance(Duration::from_secs(20));
    // A refresh moves the deadline.
    assert_eq!(
        a.handle_request(Request::PreviewVibrance { percent: 85 }),
        Response::Ok
    );
    rig.clock.advance(Duration::from_secs(20));
    a.check_deadlines();
    assert_eq!(
        *rig.level.lock().unwrap(),
        85,
        "refreshed 20 s ago: still on"
    );

    rig.clock.advance(Duration::from_secs(11));
    a.check_deadlines();
    assert_eq!(*rig.level.lock().unwrap(), 50, "the level went back");
    assert!(a.wake_in().is_none(), "the timer is gone with the preview");
}

#[test]
fn set_vibrance_ends_a_preview() {
    let rig = Rig::new();
    let mut a = rig.start();
    a.handle_request(Request::PreviewVibrance { percent: 80 });
    a.handle_request(Request::SetVibrance {
        game: Game::Fortnite,
        percent: 60,
    });
    assert_eq!(*rig.level.lock().unwrap(), 50);
    assert!(a.wake_in().is_none());
}

// ============================================================ stretch

#[test]
fn apply_stretch_stores_the_choice_and_arms_when_the_game_is_closed() {
    let rig = Rig::new();
    let mut a = rig.start();
    assert_eq!(
        a.handle_request(Request::ApplyStretch {
            game: Game::Fortnite,
            preset: "1440x1080-stretched".into()
        }),
        Response::Ok
    );
    assert!(a.is_stretch_armed(Game::Fortnite));
    let p = a.session().profile(Game::Fortnite).unwrap();
    assert_eq!(p.stretch.as_deref(), Some("1440x1080-stretched"));
    // Game start applies the profile, and the stop undoes the mode.
    start_fortnite(&rig, &mut a);
    rig.script.none();
    a.poll_once();
    a.poll_once();
    assert!(!a.is_stretch_armed(Game::Fortnite));
    assert_eq!(pending(&a), 0);
}

#[test]
fn apply_stretch_refuses_a_running_game_and_a_bad_choice() {
    let rig = Rig::new();
    let mut a = rig.start();
    start_fortnite(&rig, &mut a);
    let m = error_text(a.handle_request(Request::ApplyStretch {
        game: Game::Fortnite,
        preset: "1440x1080-stretched".into(),
    }));
    assert!(m.contains("stretch needs the game closed"), "{m}");
    assert!(!a.is_stretch_armed(Game::Fortnite));
    // A different game that is not running is fine.
    let m = error_text(a.handle_request(Request::ApplyStretch {
        game: Game::Valorant,
        preset: "999x1".into(),
    }));
    assert!(m.contains("not a known stretch"), "{m}");
}

// ========================================================= dev mode

#[test]
fn dev_mode_round_trips_through_the_settings_file() {
    let rig = Rig::new();
    let mut a = rig.start();
    let Response::Json(v) = a.handle_request(Request::GetDevMode) else {
        panic!("not json");
    };
    let cfg: DevModeConfig = serde_json::from_value(v).unwrap();
    assert_eq!(cfg, DevModeConfig::default());

    let mut next = DevModeConfig {
        enabled: true,
        ..DevModeConfig::default()
    };
    next.limits.cpu_cap_percent = Some(40);
    assert_eq!(
        a.handle_request(Request::SetDevMode(next.clone())),
        Response::Ok
    );
    assert_eq!(a.dev_config(), &next);
    assert_eq!(
        DevModeConfig::load(&rig.d.path().join("settings")).unwrap(),
        next
    );

    // Invalid: refused, nothing changes.
    let mut bad = next.clone();
    bad.limits.cpu_cap_percent = Some(0);
    assert!(is_error(&a.handle_request(Request::SetDevMode(bad))));
    assert_eq!(a.dev_config(), &next);
}

// ====================================================== test tweaks

#[test]
fn apply_tweak_test_rules_table() {
    let rig = Rig::new();
    let mut a = rig.start();

    // 1. The game is not active.
    let m = error_text(a.handle_request(apply_test("tb", Game::Fortnite)));
    assert!(m.contains("not running"), "{m}");
    assert_eq!(pending(&a), 0);

    start_fortnite(&rig, &mut a);
    let base = pending(&a); // the profile's "ta"

    // 2. A different game than the active one.
    assert!(is_error(
        &a.handle_request(apply_test("tb", Game::Valorant))
    ));
    // 3. Unknown id.
    let m = error_text(a.handle_request(apply_test("nope", Game::Fortnite)));
    assert!(m.contains("unknown"), "{m}");
    // 4. Standing tweak.
    let m = error_text(a.handle_request(apply_test("stand", Game::Fortnite)));
    assert!(m.contains("standing"), "{m}");
    // 5. Needs a restart (standing and per-session).
    assert!(is_error(
        &a.handle_request(apply_test("reboot", Game::Fortnite))
    ));
    let m = error_text(a.handle_request(apply_test("reboot_ps", Game::Fortnite)));
    assert!(m.contains("restart"), "{m}");
    // 6. Controller-driven.
    assert!(is_error(&a.handle_request(apply_test(
        "demote_background_apps",
        Game::Fortnite
    ))));
    // 7. Already applied by the profile.
    let m = error_text(a.handle_request(apply_test("ta", Game::Fortnite)));
    assert!(m.contains("already applied"), "{m}");
    assert_eq!(pending(&a), base, "every refusal changed nothing");

    // 8. The happy path, journalled as a session entry of the game.
    assert_eq!(
        a.handle_request(apply_test("tb", Game::Fortnite)),
        Response::Ok
    );
    assert_eq!(val(&a, "b").as_deref(), Some("b1"));
    assert!(a
        .session()
        .journal()
        .pending()
        .iter()
        .any(|e| e.tweak_id == "tb"
            && e.scope
                == Scope::Session {
                    game: Game::Fortnite
                }));
    // 9. Only one at a time.
    let m = error_text(a.handle_request(apply_test("svc1", Game::Fortnite)));
    assert!(m.contains("another test tweak"), "{m}");
    // 10. Reverting another id reverts nothing.
    assert!(is_error(&a.handle_request(revert_test("ta"))));
    assert_eq!(val(&a, "a").as_deref(), Some("a1"));
    assert_eq!(val(&a, "b").as_deref(), Some("b1"));
    // 11. The right id reverts it; the profile's tweak stays.
    assert_eq!(a.handle_request(revert_test("tb")), Response::Ok);
    assert_eq!(val(&a, "b").as_deref(), Some("b0"));
    assert_eq!(val(&a, "a").as_deref(), Some("a1"));
    // 12. Reverting again is harmless, and cannot touch the profile's tweak.
    assert_eq!(a.handle_request(revert_test("tb")), Response::Ok);
    assert_eq!(a.handle_request(revert_test("ta")), Response::Ok);
    assert_eq!(val(&a, "a").as_deref(), Some("a1"));
}

#[test]
fn a_test_tweak_is_reverted_when_the_game_exits() {
    let rig = Rig::new();
    let mut a = rig.start();
    start_fortnite(&rig, &mut a);
    assert_eq!(
        a.handle_request(apply_test("tb", Game::Fortnite)),
        Response::Ok
    );
    rig.script.none();
    a.poll_once();
    a.poll_once();
    assert_eq!(val(&a, "b").as_deref(), Some("b0"));
    assert_eq!(pending(&a), 0);
    assert!(a.test_tweak().is_none());
    // The client's late revert is fine.
    assert_eq!(a.handle_request(revert_test("tb")), Response::Ok);
    // And a new test is possible in the next session.
    start_fortnite(&rig, &mut a);
    assert_eq!(
        a.handle_request(apply_test("tb", Game::Fortnite)),
        Response::Ok
    );
}

#[test]
fn a_test_tweak_is_reverted_after_fifteen_minutes_without_a_revert_request() {
    let rig = Rig::new();
    let mut a = rig.start();
    start_fortnite(&rig, &mut a);
    assert_eq!(
        a.handle_request(apply_test("tb", Game::Fortnite)),
        Response::Ok
    );
    assert_eq!(a.wake_in(), Some(Duration::from_secs(15 * 60)));

    rig.clock.advance(Duration::from_secs(14 * 60));
    a.check_deadlines();
    assert_eq!(val(&a, "b").as_deref(), Some("b1"), "not yet");
    assert_eq!(status(&mut a).test_tweak.as_deref(), Some("tb"));

    rig.clock.advance(Duration::from_secs(61));
    a.check_deadlines();
    assert_eq!(val(&a, "b").as_deref(), Some("b0"));
    assert_eq!(
        val(&a, "a").as_deref(),
        Some("a1"),
        "the profile's tweak stays"
    );
    assert!(status(&mut a).test_tweak.is_none());
    assert!(a.wake_in().is_none());
    assert!(a.notices().iter().any(|n| n.contains("deadline")));
}

#[test]
fn a_test_tweak_left_by_a_crash_is_recovered_from_the_journal() {
    let rig = Rig::new();
    let mut a = rig.start();
    start_fortnite(&rig, &mut a);
    assert_eq!(
        a.handle_request(apply_test("tb", Game::Fortnite)),
        Response::Ok
    );
    let sys = a.into_sys();
    let b = Agent::start({
        let mut d = rig.deps(Duration::ZERO, |_| {});
        d.sys = sys;
        d
    })
    .unwrap();
    assert_eq!(val(&b, "b").as_deref(), Some("b0"));
    assert_eq!(val(&b, "a").as_deref(), Some("a0"));
    assert_eq!(pending(&b), 0);
}

// ================================================ standing tweaks

#[test]
fn apply_standing_tweak_rules() {
    let rig = Rig::new();
    let mut a = rig.start();
    let apply = |a: &mut Agent<SlowSys>, id: &str| {
        a.handle_request(Request::ApplyStandingTweak {
            tweak_id: id.to_string(),
        })
    };
    // Unknown, and per-game tweaks, are refused.
    assert!(is_error(&apply(&mut a, "nope")));
    let m = error_text(apply(&mut a, "ta"));
    assert!(m.contains("per-game"), "{m}");

    // A standing tweak applies with Scope::Standing and survives a game.
    let Response::Json(v) = apply(&mut a, "stand") else {
        panic!("expected json");
    };
    assert_eq!(v["restart_required"], false);
    assert_eq!(val(&a, "st").as_deref(), Some("st1"));
    assert!(a
        .session()
        .journal()
        .pending()
        .iter()
        .any(|e| e.tweak_id == "stand" && e.scope == Scope::Standing));
    assert!(is_error(&apply(&mut a, "stand")), "already applied");

    // A restart tweak is allowed and says so.
    let Response::Json(v) = apply(&mut a, "reboot") else {
        panic!("expected json");
    };
    assert_eq!(v["restart_required"], true);
    assert!(v["message"].as_str().unwrap().contains("restart required"));

    // Refused while a game runs.
    start_fortnite(&rig, &mut a);
    let m = error_text(apply(&mut a, "reboot_ps"));
    assert!(m.contains("running"), "{m}");
    let m = error_text(a.handle_request(Request::RevertStandingTweak {
        tweak_id: "stand".into(),
    }));
    assert!(m.contains("running"), "{m}");
    rig.script.none();
    a.poll_once();
    a.poll_once();
    assert_eq!(
        val(&a, "st").as_deref(),
        Some("st1"),
        "standing outlives the game"
    );

    // Revert; reverting twice is harmless.
    let rv = |a: &mut Agent<SlowSys>, id: &str| {
        a.handle_request(Request::RevertStandingTweak {
            tweak_id: id.to_string(),
        })
    };
    assert_eq!(rv(&mut a, "stand"), Response::Ok);
    assert_eq!(val(&a, "st").as_deref(), Some("st0"));
    assert_eq!(rv(&mut a, "stand"), Response::Ok);
    let Response::Json(v) = rv(&mut a, "reboot") else {
        panic!("expected json");
    };
    assert_eq!(v["restart_required"], true);
    assert_eq!(pending(&a), 0);
}

#[test]
fn a_standing_service_or_hklm_tweak_needs_an_elevated_agent() {
    let rig = Rig::new();
    let mut a = rig.start_with(|d| {
        d.parts.elevation = Box::new(FakeElevation(false));
        d.specs.push(spec(
            "stand_svc",
            Cadence::Standing,
            false,
            vec![(svc("s1"), "stopped")],
        ));
    });
    let m = error_text(a.handle_request(Request::ApplyStandingTweak {
        tweak_id: "stand_svc".into(),
    }));
    assert!(m.contains("elevated"), "{m}");
    assert_eq!(pending(&a), 0);
}

// ================================================= machine detection

#[test]
fn the_catalogue_is_rebuilt_when_the_hardware_arrives() {
    let rig = Rig::new();
    let mut a = rig.start_with(|d| {
        d.specs.clear();
        d.parts.catalogue = Some(CatalogueInputs::default());
    });
    // The catalogue exists before hardware detection finishes, without the
    // adapter-specific tweaks.
    let profile_with = |id: &str| {
        let mut p = Profile::new(Game::Fortnite);
        p.tweak_ids = vec![id.to_string()];
        Request::SetProfile(p)
    };
    assert_eq!(a.handle_request(profile_with("hags_on")), Response::Ok);
    assert!(is_error(&a.handle_request(profile_with("tcp_no_delay"))));

    let hw = HardwareReport {
        nic: "Realtek PCIe 2.5GbE Family Controller".into(),
        desktop: true,
        ..HardwareReport::default()
    };
    a.on_machine(
        hw,
        CatalogueInputs {
            adapter_guid: Some("{11111111-2222-3333-4444-555555555555}".into()),
            active_scheme: Some("381b4222-f694-41f0-9685-ff5bb260df2e".into()),
        },
    );
    let s = status(&mut a);
    assert_eq!(
        s.adapter_guid.as_deref(),
        Some("{11111111-2222-3333-4444-555555555555}")
    );
    assert_eq!(a.handle_request(profile_with("tcp_no_delay")), Response::Ok);
}

// ============================================== the slow-tweak queue

fn slow_agent(rig: &Rig, delay: Duration) -> Agent<SlowSys> {
    Agent::start(rig.deps(delay, |d| {
        d.parts.defer_slow = true;
        let mut p = Profile::new(Game::Fortnite);
        p.tweak_ids = vec!["svc1".into(), "ta".into(), "svc2".into()];
        d.profiles = vec![p];
    }))
    .unwrap()
}

#[test]
fn slow_tweaks_wait_for_their_turn_and_fast_ones_apply_at_once() {
    let rig = Rig::new();
    let mut a = slow_agent(&rig, Duration::from_millis(150));
    rig.script.fortnite();
    a.poll_once();
    // The poll ran no slow operation: both are still waiting and no service
    // was written. (This used to be shown by timing the poll against the
    // 150 ms a slow write takes; a busy PC can stall a poll that long
    // without any slow write having run, so the direct evidence is used.)
    assert_eq!(a.slow_pending(), 2);
    assert!(rig.service_writes.lock().unwrap().is_empty());
    assert_eq!(val(&a, "a").as_deref(), Some("a1"), "the fast tweak is on");

    assert!(a.step_slow());
    assert_eq!(*rig.service_writes.lock().unwrap(), ["s1=stopped"]);
    assert_eq!(a.slow_pending(), 1);
    assert!(a.step_slow());
    assert_eq!(a.slow_pending(), 0);
    assert!(!a.step_slow());
    assert_eq!(pending(&a), 3);
}

#[test]
fn a_stop_has_priority_and_drops_the_waiting_slow_tweaks() {
    let rig = Rig::new();
    let mut a = slow_agent(&rig, Duration::from_millis(200));
    rig.script.fortnite();
    a.poll_once();
    assert!(a.step_slow()); // svc1 applied (slow)
    assert_eq!(a.slow_pending(), 1);

    rig.script.none();
    a.poll_once(); // first absent poll
    let t0 = Instant::now();
    a.poll_once(); // Stopped
    let took = t0.elapsed();
    assert_eq!(a.slow_pending(), 0, "the queue is dropped by the stop");
    assert!(!a.step_slow());
    // Only the revert of the one applied service ran: svc2 was never
    // written, so the stop was not delayed behind it.
    let writes = rig.service_writes.lock().unwrap().clone();
    assert_eq!(writes, ["s1=stopped", "s1=running"], "{writes:?}");
    assert!(took < Duration::from_millis(400), "{took:?}");
    assert_eq!(pending(&a), 0);
    assert_eq!(val(&a, "a").as_deref(), Some("a0"));
}

#[test]
fn revert_all_drops_waiting_slow_tweaks_too() {
    let rig = Rig::new();
    let mut a = slow_agent(&rig, Duration::ZERO);
    rig.script.fortnite();
    a.poll_once();
    assert_eq!(a.slow_pending(), 2);
    assert_eq!(a.handle_request(Request::RevertAll), Response::Ok);
    assert_eq!(a.slow_pending(), 0);
    assert!(rig.service_writes.lock().unwrap().is_empty());
    assert_eq!(pending(&a), 0);
}

#[test]
fn a_slow_tweak_whose_game_is_gone_is_dropped_not_applied() {
    let rig = Rig::new();
    let mut a = slow_agent(&rig, Duration::ZERO);
    rig.script.fortnite();
    a.poll_once();
    // The game's profile is replaced... and the game stops with jobs queued.
    rig.script.none();
    a.poll_once();
    a.poll_once();
    assert!(!a.step_slow());
    assert!(rig.service_writes.lock().unwrap().is_empty());
}

// ======================================================== the loop

#[test]
fn the_loop_wakes_for_a_preview_deadline_and_quit_reverts_standing_too() {
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc;

    let rig = Rig::new();
    let mut a = rig.start_with(|d| {
        d.parts.clock = Arc::new(Instant::now);
        d.parts.preview_timeout = Duration::from_millis(300);
    });
    assert!(matches!(
        a.handle_request(Request::ApplyStandingTweak {
            tweak_id: "stand".into()
        }),
        Response::Json(_)
    ));
    a.preview_vibrance(95).unwrap();
    assert_eq!(*rig.level.lock().unwrap(), 95);

    let (tx, rx) = mpsc::channel::<p0und_agent::Event>();
    let shutdown = Arc::new(AtomicBool::new(false));
    let level = rig.level.clone();
    let quit_tx = tx.clone();
    let watcher = std::thread::spawn(move || {
        // The preview must be over well before the 8 s idle poll.
        let t0 = Instant::now();
        while *level.lock().unwrap() != 50 {
            assert!(
                t0.elapsed() < Duration::from_secs(3),
                "the preview never ended"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        quit_tx
            .send(p0und_agent::Event::Command(
                p0und_win::tray::TrayCommand::Quit,
            ))
            .unwrap();
    });
    p0und_agent::run_agent_loop(&mut a, &shutdown, &rx);
    watcher.join().unwrap();
    drop(tx);
    assert_eq!(pending(&a), 0, "quit reverted the standing tweak too");
    assert_eq!(val(&a, "st").as_deref(), Some("st0"));
}

// ============================================ hardware gating (review)

use p0und_agent::DrsTarget;
use p0und_core::hw::GpuVendor;
use p0und_core::tweak::Requirement;

fn gated_spec() -> TweakSpec {
    let mut s = spec("gated", Cadence::PerSession, false, vec![(reg("a"), "g1")]);
    s.requires = vec![Requirement::NvidiaGpu];
    s
}

fn nvidia_hw() -> HardwareReport {
    HardwareReport {
        gpu_vendor: GpuVendor::Nvidia,
        desktop: true,
        ..HardwareReport::default()
    }
}

fn gated_agent(rig: &Rig) -> Agent<SlowSys> {
    rig.start_with(|d| {
        d.specs.push(gated_spec());
        let mut p = Profile::new(Game::Fortnite);
        p.tweak_ids = vec!["gated".into()];
        d.profiles = vec![p];
    })
}

#[test]
fn a_tweak_with_requirements_waits_for_the_hardware_report_then_applies() {
    let rig = Rig::new();
    let mut a = gated_agent(&rig);
    start_fortnite(&rig, &mut a);
    assert_eq!(val(&a, "a").as_deref(), Some("a0"), "not applied blind");
    assert!(a
        .notices()
        .iter()
        .any(|n| n.contains("hardware not detected yet")));
    assert!(!status(&mut a).hardware_ready);

    a.on_machine(nvidia_hw(), CatalogueInputs::default());
    assert_eq!(val(&a, "a").as_deref(), Some("g1"), "retried on arrival");
    assert!(status(&mut a).hardware_ready);
    assert_eq!(pending(&a), 1);
    // The stop still reverts it.
    rig.script.none();
    a.poll_once();
    a.poll_once();
    assert_eq!(val(&a, "a").as_deref(), Some("a0"));
}

#[test]
fn a_report_that_does_not_meet_the_requirement_keeps_it_skipped() {
    let rig = Rig::new();
    let mut a = gated_agent(&rig);
    start_fortnite(&rig, &mut a);
    a.on_machine(
        HardwareReport {
            gpu_vendor: GpuVendor::Amd,
            ..HardwareReport::default()
        },
        CatalogueInputs::default(),
    );
    assert_eq!(val(&a, "a").as_deref(), Some("a0"));
}

#[test]
fn a_failed_detection_keeps_gated_tweaks_skipped_with_that_reason() {
    let rig = Rig::new();
    let mut a = gated_agent(&rig);
    start_fortnite(&rig, &mut a);
    a.on_machine_failed("the query broke".to_string());
    assert_eq!(val(&a, "a").as_deref(), Some("a0"));
    let s = status(&mut a);
    assert!(!s.hardware_ready);
    assert_eq!(s.hardware_error.as_deref(), Some("the query broke"));
    // A new session is skipped for the new reason.
    rig.script.none();
    a.poll_once();
    a.poll_once();
    start_fortnite(&rig, &mut a);
    assert!(a
        .notices()
        .iter()
        .any(|n| n.contains("hardware detection failed")));
    assert_eq!(val(&a, "a").as_deref(), Some("a0"));
}

#[test]
fn an_explicit_standing_apply_and_a_queued_job_are_gated_too() {
    let rig = Rig::new();
    let mut a = rig.start_with(|d| {
        d.parts.defer_slow = true;
        let mut s = spec(
            "gated_stand",
            Cadence::Standing,
            false,
            vec![(reg("st"), "x")],
        );
        s.requires = vec![Requirement::NvidiaGpu];
        d.specs.push(s);
        let mut s = spec(
            "gated_slow",
            Cadence::PerSession,
            false,
            vec![(svc("s1"), "stopped")],
        );
        s.requires = vec![Requirement::NvidiaGpu];
        d.specs.push(s);
        let mut p = Profile::new(Game::Fortnite);
        p.tweak_ids = vec!["gated_slow".into()];
        d.profiles = vec![p];
    });
    let m = error_text(a.handle_request(Request::ApplyStandingTweak {
        tweak_id: "gated_stand".into(),
    }));
    assert!(m.contains("hardware not detected yet"), "{m}");
    start_fortnite(&rig, &mut a);
    assert!(a.step_slow());
    assert!(rig.service_writes.lock().unwrap().is_empty());
    a.on_machine(nvidia_hw(), CatalogueInputs::default());
    while a.step_slow() {}
    assert_eq!(*rig.service_writes.lock().unwrap(), ["s1=stopped"]);
}

// ============================================ driver profile owner (review)

struct FakeDrsTarget(Result<Option<String>, String>);

impl DrsTarget for FakeDrsTarget {
    fn owner(&mut self, _game: Game) -> Result<Option<String>, String> {
        self.0.clone()
    }
}

fn setting_id() -> u32 {
    p0und_core::nvprofile::all_settings().next().unwrap().id
}

fn drs_spec() -> TweakSpec {
    use p0und_core::nvprofile::nvdrs_key;
    spec(
        "drs_t",
        Cadence::PerSession,
        false,
        vec![
            (nvdrs_key("p0und-fortnite", 0).unwrap(), "1"),
            (nvdrs_key("p0und-fortnite", setting_id()).unwrap(), "5"),
        ],
    )
}

fn drs_agent(rig: &Rig, target: Result<Option<String>, String>, defer: bool) -> Agent<SlowSys> {
    rig.start_with(|d| {
        d.parts.defer_slow = defer;
        d.parts.drs_target = Box::new(FakeDrsTarget(target));
        d.specs.push(drs_spec());
        let mut p = Profile::new(Game::Fortnite);
        p.tweak_ids = vec!["drs_t".into()];
        d.profiles = vec![p];
    })
}

fn drs_profiles(a: &Agent<SlowSys>) -> Vec<(String, u32)> {
    a.session()
        .journal()
        .pending()
        .iter()
        .filter_map(|e| match StateKey::from_text(&e.key)? {
            StateKey::NvDrs { profile, setting } => Some((profile, setting)),
            _ => None,
        })
        .collect()
}

#[test]
fn a_driver_tweak_targets_the_profile_that_owns_the_game_exe() {
    let rig = Rig::new();
    let mut a = drs_agent(&rig, Ok(Some("Fortnite".to_string())), false);
    start_fortnite(&rig, &mut a);
    assert_eq!(drs_profiles(&a), [("Fortnite".to_string(), setting_id())]);
    assert!(a.notices().iter().any(|n| n.contains("'Fortnite'")));
}

#[test]
fn without_an_owner_the_tweak_targets_our_own_profile_with_its_marker() {
    let rig = Rig::new();
    let mut a = drs_agent(&rig, Ok(Some("p0und-fortnite".to_string())), false);
    start_fortnite(&rig, &mut a);
    let mut got = drs_profiles(&a);
    got.sort();
    assert_eq!(
        got,
        [
            ("p0und-fortnite".to_string(), 0),
            ("p0und-fortnite".to_string(), setting_id())
        ]
    );
}

#[test]
fn a_failed_owner_lookup_skips_the_driver_tweak_with_a_reason() {
    let rig = Rig::new();
    let mut a = drs_agent(&rig, Err("no NVIDIA driver".to_string()), false);
    start_fortnite(&rig, &mut a);
    assert!(drs_profiles(&a).is_empty());
    assert!(a
        .notices()
        .iter()
        .any(|n| n.contains("drs_t") && n.contains("no NVIDIA driver")));
}

#[test]
fn the_owner_is_resolved_when_the_queued_job_runs_not_at_start() {
    let rig = Rig::new();
    let mut a = drs_agent(&rig, Ok(Some("Fortnite".to_string())), true);
    start_fortnite(&rig, &mut a);
    assert!(drs_profiles(&a).is_empty(), "nothing at Started");
    assert_eq!(a.slow_pending(), 1);
    assert!(a.step_slow());
    assert_eq!(drs_profiles(&a), [("Fortnite".to_string(), setting_id())]);
}

// =================================================== minor review items

#[test]
fn standing_apply_is_refused_when_a_game_is_loading() {
    let rig = Rig::new();
    let mut a = rig.start();
    // The poll has not seen the game yet, but a fresh snapshot does.
    rig.script.fortnite();
    let m = error_text(a.handle_request(Request::ApplyStandingTweak {
        tweak_id: "stand".into(),
    }));
    assert!(m.contains("loading"), "{m}");
    assert_eq!(val(&a, "st").as_deref(), Some("st0"));
}

#[test]
fn a_test_tweak_that_is_still_queued_is_refused() {
    let rig = Rig::new();
    let mut a = slow_agent(&rig, Duration::ZERO);
    rig.script.fortnite();
    a.poll_once();
    let m = error_text(a.handle_request(apply_test("svc1", Game::Fortnite)));
    assert!(m.contains("queued"), "{m}");
}

#[test]
fn status_reads_the_active_scheme_fresh() {
    let rig = Rig::new();
    let mut a = rig.start_with(|d| {
        d.parts.catalogue = Some(CatalogueInputs::default());
        d.sys.inner = std::mem::take(&mut d.sys.inner).with(
            StateKey::ActivePowerScheme,
            "{8C5E7FDA-E8BF-4A96-9A85-A6E23A8C635C}",
        );
    });
    assert_eq!(
        status(&mut a).active_scheme.as_deref(),
        Some("8c5e7fda-e8bf-4a96-9a85-a6e23a8c635c")
    );
}

#[test]
fn a_failed_revert_all_is_kept_in_status() {
    let rig = Rig::new();
    let mut a = rig.start();
    assert!(matches!(
        a.handle_request(Request::ApplyStandingTweak {
            tweak_id: "stand".into()
        }),
        Response::Json(_)
    ));
    a.session_mut().sys_mut().inner.fail_next_write();
    assert!(is_error(&a.handle_request(Request::RevertAll)));
    let e = status(&mut a).last_error.expect("kept");
    assert!(e.contains("revert all"), "{e}");
    // A later clean revert clears it.
    // The failed entry is still pending; the retry succeeds.
    assert_eq!(a.handle_request(Request::RevertAll), Response::Ok);
    assert!(status(&mut a).last_error.is_none());
}

#[test]
fn a_stop_arriving_in_the_loop_is_not_delayed_behind_waiting_jobs() {
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc;

    let rig = Rig::new();
    let mut a = Agent::start(rig.deps(Duration::from_millis(500), |d| {
        d.parts.defer_slow = true;
        d.idle_poll_ms = 2000;
        d.active_poll_ms = 2000;
        let mut ids: Vec<String> = vec!["svc1".into(), "svc2".into()];
        for n in 3..=10 {
            let id: &'static str = Box::leak(format!("svc{n}").into_boxed_str());
            let name: &'static str = Box::leak(format!("s{n}").into_boxed_str());
            d.specs.push(spec(
                id,
                Cadence::PerSession,
                false,
                vec![(svc(name), "stopped")],
            ));
            d.sys.inner = std::mem::take(&mut d.sys.inner).with(svc(name), "running");
            ids.push(id.to_string());
        }
        let mut p = Profile::new(Game::Fortnite);
        p.tweak_ids = ids;
        d.profiles = vec![p];
    }))
    .unwrap();
    rig.script.fortnite();
    let (tx, rx) = mpsc::channel::<p0und_agent::Event>();
    let shutdown = Arc::new(AtomicBool::new(false));
    let script = rig.script.clone();
    let quit = tx.clone();
    let writes = rig.service_writes.clone();
    let driver = std::thread::spawn(move || {
        // The game goes away at once; ten jobs of half a second outlast the
        // two polls a stop needs, so the stop arrives with jobs waiting.
        std::thread::sleep(Duration::from_millis(100));
        script.none();
        std::thread::sleep(Duration::from_millis(4700));
        quit.send(p0und_agent::Event::Command(
            p0und_win::tray::TrayCommand::Quit,
        ))
        .unwrap();
    });
    p0und_agent::run_agent_loop(&mut a, &shutdown, &rx);
    driver.join().unwrap();
    drop(tx);
    assert_eq!(a.slow_pending(), 0);
    assert_eq!(pending(&a), 0);
    let w = writes.lock().unwrap().clone();
    let applied = w.iter().filter(|x| x.ends_with("=stopped")).count();
    assert!(applied < 10, "the stop dropped the waiting jobs: {w:?}");
    assert!(!w.iter().any(|x| x == "s10=stopped"), "{w:?}");
}

// ============================================ starting snapshot (Task 35)

#[test]
fn the_first_standing_apply_stores_the_starting_snapshot_once() {
    let rig = Rig::new();
    let snap_dir = rig.d.path().join("snap");
    let dir = snap_dir.clone();
    let mut a = rig.start_with(move |d| d.snapshot_dir = Some(dir));
    let apply = |a: &mut Agent<SlowSys>, id: &str| {
        a.handle_request(Request::ApplyStandingTweak {
            tweak_id: id.to_string(),
        })
    };
    // A refused request stores nothing.
    assert!(is_error(&apply(&mut a, "nope")));
    assert!(p0und_core::snapshot::load(&snap_dir).unwrap().is_none());

    assert!(matches!(apply(&mut a, "stand"), Response::Json(_)));
    assert_eq!(val(&a, "st").as_deref(), Some("st1"));
    let s = p0und_core::snapshot::load(&snap_dir).unwrap().unwrap();
    // The snapshot holds the value from BEFORE the change.
    let kv = &s.tweaks["stand"][0];
    assert_eq!(kv.value.as_deref(), Some("st0"));

    // A later apply does not replace it.
    assert!(matches!(apply(&mut a, "reboot"), Response::Json(_)));
    let again = p0und_core::snapshot::load(&snap_dir).unwrap().unwrap();
    assert_eq!(again, s);
    assert_eq!(again.tweaks["stand"][0].value.as_deref(), Some("st0"));
}

#[test]
fn no_snapshot_dir_means_no_snapshot_and_the_apply_still_works() {
    let rig = Rig::new();
    let mut a = rig.start();
    let r = a.handle_request(Request::ApplyStandingTweak {
        tweak_id: "stand".into(),
    });
    assert!(matches!(r, Response::Json(_)));
}

// ============================================= apply now, active, native

#[test]
fn apply_profile_now_applies_once_reports_active_and_reverts() {
    let rig = Rig::new();
    let mut a = rig.start();
    let mut p = Profile::new(Game::Fortnite);
    p.tweak_ids = vec!["ta".into(), "stand".into()];
    assert_eq!(a.handle_request(Request::SetProfile(p)), Response::Ok);
    assert!(status(&mut a).active_tweaks.is_empty());

    let r = a.handle_request(Request::ApplyProfileNow {
        game: Game::Fortnite,
    });
    let Response::Json(v) = r else {
        panic!("expected json, got {r:?}");
    };
    assert_eq!(v["applied"], 1, "the Standing tweak is not applied: {v}");
    assert_eq!(val(&a, "a").as_deref(), Some("a1"));
    assert_eq!(
        val(&a, "st").as_deref(),
        Some("st0"),
        "standing tweak untouched"
    );
    assert_eq!(status(&mut a).active_tweaks, vec!["ta".to_string()]);

    // A second press changes nothing and journals nothing more.
    let before = pending(&a);
    let r = a.handle_request(Request::ApplyProfileNow {
        game: Game::Fortnite,
    });
    let Response::Json(v) = r else {
        panic!("expected json");
    };
    assert_eq!(v["applied"], 0);
    assert_eq!(pending(&a), before);

    assert_eq!(a.handle_request(Request::RevertAll), Response::Ok);
    assert_eq!(val(&a, "a").as_deref(), Some("a0"));
    assert!(status(&mut a).active_tweaks.is_empty());
}

#[test]
fn restore_native_clears_the_saved_stretch_and_is_refused_while_the_game_runs() {
    let rig = Rig::new();
    let mut a = rig.start();
    let mut p = Profile::new(Game::Fortnite);
    p.stretch = Some("1440x1080-blackbars".into());
    assert_eq!(a.handle_request(Request::SetProfile(p)), Response::Ok);

    start_fortnite(&rig, &mut a);
    let m = error_text(a.handle_request(Request::RestoreNative {
        game: Game::Fortnite,
    }));
    assert!(m.contains("close the game"), "{m}");
    rig.script.none();
    a.poll_once();
    a.poll_once();

    assert_eq!(
        a.handle_request(Request::RestoreNative {
            game: Game::Fortnite
        }),
        Response::Ok
    );
    assert_eq!(a.session().profile(Game::Fortnite).unwrap().stretch, None);
    // Nothing armed: doing it again is harmless.
    assert_eq!(
        a.handle_request(Request::RestoreNative {
            game: Game::Fortnite
        }),
        Response::Ok
    );
}
