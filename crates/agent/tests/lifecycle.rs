//! Agent lifecycle wiring against fakes: every controller (dev mode, demote,
//! stretch, vibrance), the applier's preflight checks and crash recovery.
//! Nothing here touches the machine: the system is a `FakeSystem` (plus a
//! shared vibrance "driver"), every host is scripted.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use p0und_agent::{
    run_agent_loop, run_supervised, Agent, AgentDeps, AgentParts, CatalogueInputs, DrsBackup,
    Elevation, Event, LoopExit, PowerSchemes, SettingsNotifier, VibrancePart, ACTIVE_POLL_MS,
    IDLE_POLL_MS,
};
use p0und_core::devctl::DevHost;
use p0und_core::devmode::{DevLimits, DevModeConfig, ProcInfo};
use p0und_core::display::DisplayMode;
use p0und_core::game::Game;
use p0und_core::ipc::{Request, Response};
use p0und_core::procsettings::{ProcKey, ProcSettings};
use p0und_core::session::{GameEvent, Profile};
use p0und_core::state::{FakeSystem, Hive, StateKey, SysError, SystemState};
use p0und_core::stretch::StretchHost;
use p0und_core::tweak::{Cadence, Evidence, Risk, TweakSpec};
use p0und_core::vibrance::{VibranceDevice, VibranceSaved};
use p0und_win::tray::TrayCommand;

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
            "p0und-lifecycle-it-{}-{}-{}",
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
const VIB_DISPLAY: &str = r"\\.\DISPLAY2";
const NATIVE: DisplayMode = DisplayMode {
    w: 1920,
    h: 1080,
    hz: 200,
};

const FN_PID: u32 = 4242;
const VAL_PID: u32 = 5000;
const CODE_PID: u32 = 100;
const NODE_PID: u32 = 101;
const CARGO_PID: u32 = 102;
const EPIC_PID: u32 = 300;
const RIOT_PID: u32 = 301;
const ONEDRIVE_PID: u32 = 200;
const OWN_PID: u32 = 9000;

const FN_EXE: &str = "FortniteClient-Win64-Shipping.exe";
const VAL_EXE: &str = "VALORANT-Win64-Shipping.exe";
const VALORANT_INI: &str = "[/Script/ShooterGame.ShooterGameUserSettings]\r\nResolutionSizeX=1920\r\nResolutionSizeY=1080\r\nbShouldLetterbox=False\r\n";
const FORTNITE_INI: &str = "[/Script/FortniteGame.FortGameUserSettings]\r\nResolutionSizeX=1920\r\nResolutionSizeY=1080\r\nFullscreenMode=1\r\n";

fn svc(name: &str) -> StateKey {
    StateKey::ServiceRunning { name: name.into() }
}

fn reg(name: &str) -> StateKey {
    StateKey::Registry {
        hive: Hive::Hkcu,
        path: "Software\\p0und-test".to_string(),
        name: name.to_string(),
    }
}

fn mode_key() -> StateKey {
    StateKey::DisplayMode {
        device: DEV.to_string(),
    }
}

fn nv_key() -> StateKey {
    StateKey::NvScaling {
        device: DEV.to_string(),
    }
}

fn spec(id: &'static str, cadence: Cadence, sets: Vec<(StateKey, &str)>) -> TweakSpec {
    TweakSpec {
        id,
        title: "test tweak",
        risk: Risk::None,
        evidence: Evidence::Proven,
        cadence,
        sets: sets.into_iter().map(|(k, v)| (k, v.to_string())).collect(),
        needs_reboot: false,
        source: "test",
        default_enabled: false,
        requires: vec![],
    }
}

fn profile(game: Game, ids: &[&str]) -> Profile {
    let mut p = Profile::new(game);
    p.tweak_ids = ids.iter().map(|s| s.to_string()).collect();
    p
}

fn p(pid: u32, ppid: u32, image: &str) -> ProcInfo {
    ProcInfo {
        pid,
        ppid,
        image: image.to_string(),
    }
}

fn normal() -> ProcSettings {
    ProcSettings {
        priority_class: 0x20,
        affinity: 0xFFFF,
        io_priority: Some(2),
        memory_priority: Some(5),
    }
}

fn pkey(pid: u32, image: &str) -> ProcKey {
    ProcKey {
        pid,
        created: 1000 + u64::from(pid),
        image: image.to_string(),
    }
}

// ----------------------------------------------------- scripted process list

#[derive(Clone, Default)]
struct Script {
    procs: Shared<Vec<ProcInfo>>,
    fail: Shared<bool>,
}

impl Script {
    fn new() -> Script {
        let s = Script::default();
        s.set(vec![p(4, 0, "System")]);
        s
    }
    fn set(&self, v: Vec<ProcInfo>) {
        *self.procs.lock().unwrap() = v;
    }
    fn add(&self, pid: u32, ppid: u32, image: &str) {
        self.procs.lock().unwrap().push(p(pid, ppid, image));
    }
    fn remove(&self, pid: u32) {
        self.procs.lock().unwrap().retain(|x| x.pid != pid);
    }
    fn source(&self) -> Box<dyn FnMut() -> io::Result<Vec<ProcInfo>> + Send> {
        let s = self.clone();
        Box::new(move || {
            if *s.fail.lock().unwrap() {
                return Err(io::Error::other("injected snapshot failure"));
            }
            Ok(s.procs.lock().unwrap().clone())
        })
    }
}

// ------------------------------------------------ shared "hardware" and fakes

/// The vibrance driver: the system backend and the device see one level.
struct Driver {
    level: i32,
    default: i32,
    range: (i32, i32),
    fail_set: bool,
    fail_sys_write: bool,
    panic_set: bool,
    device_sets: usize,
    /// Every level the driver held, in order (the first is the start level).
    history: Vec<i32>,
}

struct TestSys {
    inner: FakeSystem,
    driver: Shared<Driver>,
    /// Changes to the display mode ("mode") and driver scaling ("nv"), in order.
    log: Shared<Vec<&'static str>>,
}

impl TestSys {
    fn record(&self, k: &StateKey) {
        match k {
            StateKey::DisplayMode { .. } => self.log.lock().unwrap().push("mode"),
            StateKey::NvScaling { .. } => self.log.lock().unwrap().push("nv"),
            _ => {}
        }
    }
}

impl SystemState for TestSys {
    fn read(&self, k: &StateKey) -> Result<Option<String>, SysError> {
        if matches!(k, StateKey::Vibrance { .. }) {
            return Ok(Some(self.driver.lock().unwrap().level.to_string()));
        }
        self.inner.read(k)
    }
    fn write(&mut self, k: &StateKey, v: &str) -> Result<(), SysError> {
        if matches!(k, StateKey::Vibrance { .. }) {
            let mut d = self.driver.lock().unwrap();
            if d.fail_sys_write {
                return Err(SysError::Io("injected vibrance write failure".into()));
            }
            d.level = v.parse().map_err(|_| SysError::Other("bad level".into()))?;
            let l = d.level;
            d.history.push(l);
            return Ok(());
        }
        self.record(k);
        self.inner.write(k, v)
    }
    fn remove(&mut self, k: &StateKey) -> Result<(), SysError> {
        if matches!(k, StateKey::Vibrance { .. }) {
            let mut d = self.driver.lock().unwrap();
            d.level = d.default;
            let l = d.level;
            d.history.push(l);
            return Ok(());
        }
        self.record(k);
        self.inner.remove(k)
    }
}

struct FakeDevice(Shared<Driver>);

impl VibranceDevice for FakeDevice {
    fn get(&self) -> Result<i32, String> {
        Ok(self.0.lock().unwrap().level)
    }
    fn set(&mut self, level: i32) -> Result<(), String> {
        let mut d = self.0.lock().unwrap();
        if d.panic_set {
            drop(d);
            panic!("the vibrance device blew up");
        }
        if d.fail_set {
            return Err("injected device failure".into());
        }
        d.level = level;
        d.device_sets += 1;
        d.history.push(level);
        Ok(())
    }
    fn range(&self) -> (i32, i32) {
        self.0.lock().unwrap().range
    }
    fn default_level(&self) -> i32 {
        self.0.lock().unwrap().default
    }
}

#[derive(Default)]
struct HostState {
    identified: Vec<u32>,
    fail_identify: HashSet<u32>,
    caps_lifts: usize,
    panic_identify: bool,
    panic_caps_lift: bool,
}

struct FakeDevHost(Shared<HostState>);

impl DevHost for FakeDevHost {
    fn identify(&mut self, pr: &ProcInfo) -> Result<ProcKey, String> {
        let mut s = self.0.lock().unwrap();
        s.identified.push(pr.pid);
        if s.panic_identify {
            drop(s);
            panic!("the dev host blew up");
        }
        if s.fail_identify.contains(&pr.pid) {
            return Err("access denied".into());
        }
        Ok(pkey(pr.pid, &pr.image))
    }
    fn allowed_affinity(&mut self, _k: &ProcKey) -> Result<u64, String> {
        Ok(0xFFFF)
    }
    fn caps_assign(&mut self, _k: &ProcKey) -> Result<(), String> {
        Ok(())
    }
    fn caps_apply(&mut self, _l: &DevLimits) -> Result<Vec<String>, String> {
        Ok(Vec::new())
    }
    fn caps_lift(&mut self) -> Result<(), String> {
        let mut s = self.0.lock().unwrap();
        s.caps_lifts += 1;
        if s.panic_caps_lift {
            drop(s);
            panic!("the caps lift blew up");
        }
        Ok(())
    }
}

#[derive(Default)]
struct StretchState {
    primary_calls: usize,
    fail_primary: bool,
    configs: std::collections::HashMap<Game, PathBuf>,
}

struct FakeStretchHost(Shared<StretchState>);

impl StretchHost for FakeStretchHost {
    fn primary_device(&mut self) -> Result<String, String> {
        let mut s = self.0.lock().unwrap();
        s.primary_calls += 1;
        if s.fail_primary {
            Err("no display".into())
        } else {
            Ok(DEV.to_string())
        }
    }
    fn native_mode(&mut self, _device: &str) -> Result<DisplayMode, String> {
        Ok(NATIVE)
    }
    fn available_modes(&mut self, _device: &str) -> Result<Vec<DisplayMode>, String> {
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
    fn nv_scaling_supported(&mut self, _device: &str) -> bool {
        true
    }
    fn game_running(&mut self, _game: Game) -> bool {
        false
    }
    fn config_path(&mut self, game: Game) -> Option<PathBuf> {
        self.0.lock().unwrap().configs.get(&game).cloned()
    }
}

struct FakePower(Shared<Result<Vec<String>, String>>);

impl PowerSchemes for FakePower {
    fn list(&mut self) -> Result<Vec<String>, String> {
        self.0.lock().unwrap().clone()
    }
}

struct FakeNotifier(Shared<usize>);

impl SettingsNotifier for FakeNotifier {
    fn notify_mouse_changed(&mut self) -> Result<(), String> {
        *self.0.lock().unwrap() += 1;
        Ok(())
    }
}

struct FakeElevation(Shared<bool>);

impl Elevation for FakeElevation {
    fn is_elevated(&self) -> bool {
        *self.0.lock().unwrap()
    }
}

struct FakeDrs(Shared<usize>);

impl DrsBackup for FakeDrs {
    fn session_reset(&mut self) {
        *self.0.lock().unwrap() += 1;
    }
}

// ----------------------------------------------------------------- the rig

const BALANCED: &str = "381b4222-f694-41f0-9685-ff5bb260df2e";
const HIGH_PERF: &str = "8c5e7fda-e8bf-4a96-9a85-a6e23a8c635c";

struct Rig {
    d: TempDir,
    script: Script,
    driver: Shared<Driver>,
    dev: Shared<HostState>,
    demote: Shared<HostState>,
    stretch: Shared<StretchState>,
    power: Shared<Result<Vec<String>, String>>,
    mouse: Shared<usize>,
    elevated: Shared<bool>,
    drs: Shared<usize>,
    log: Shared<Vec<&'static str>>,
}

impl Rig {
    fn new() -> Rig {
        let d = TempDir::new();
        let ini = d.path().join("fortnite.ini");
        std::fs::write(&ini, FORTNITE_INI).unwrap();
        let vini = d.path().join("valorant.ini");
        std::fs::write(&vini, VALORANT_INI).unwrap();
        Rig {
            script: Script::new(),
            driver: shared(Driver {
                level: 50,
                default: 50,
                range: (0, 100),
                fail_set: false,
                fail_sys_write: false,
                panic_set: false,
                device_sets: 0,
                history: vec![50],
            }),
            dev: shared(HostState::default()),
            demote: shared(HostState::default()),
            stretch: shared(StretchState {
                configs: [(Game::Fortnite, ini), (Game::Valorant, vini)]
                    .into_iter()
                    .collect(),
                ..StretchState::default()
            }),
            power: shared(Ok(vec![BALANCED.to_string()])),
            mouse: shared(0),
            elevated: shared(true),
            drs: shared(0),
            log: shared(Vec::new()),
            d,
        }
    }

    fn sys(&self) -> TestSys {
        TestSys {
            inner: FakeSystem::new()
                .with(reg("a"), "a0")
                .with(reg("b"), "b0")
                .with(mode_key(), &NATIVE.to_text())
                .with(nv_key(), "1")
                .with(StateKey::ActivePowerScheme, BALANCED),
            driver: self.driver.clone(),
            log: self.log.clone(),
        }
    }

    fn level(&self) -> i32 {
        self.driver.lock().unwrap().level
    }

    fn deps(&self, sys: TestSys) -> AgentDeps<TestSys> {
        let mut deps = AgentDeps::new(
            sys,
            self.d.path().join("journal"),
            self.d.path().join("profiles"),
            self.script.source(),
        );
        deps.specs = vec![
            spec("ta", Cadence::PerSession, vec![(reg("a"), "a1")]),
            spec("tb", Cadence::PerSession, vec![(reg("b"), "b1")]),
        ];
        let mut fortnite = profile(Game::Fortnite, &["ta"]);
        fortnite.stretch = Some("1440x1080-stretched".to_string());
        fortnite.dev_mode = true;
        let mut valorant = profile(Game::Valorant, &["tb"]);
        valorant.stretch = Some("1440x1080-stretched".to_string());
        valorant.dev_mode = true;
        deps.profiles = vec![fortnite, valorant];
        deps.parts = AgentParts {
            dev_host: Some(Box::new(FakeDevHost(self.dev.clone()))),
            dev_config: DevModeConfig {
                enabled: true,
                limits: DevLimits {
                    cpu_cap_percent: Some(50),
                    ..DevLimits::default()
                },
                ..DevModeConfig::default()
            },
            demote_host: Some(Box::new(FakeDevHost(self.demote.clone()))),
            stretch_host: Some(Box::new(FakeStretchHost(self.stretch.clone()))),
            vibrance: Some(VibrancePart {
                device: Box::new(FakeDevice(self.driver.clone())),
                display: VIB_DISPLAY.to_string(),
                saved: VibranceSaved {
                    fortnite: Some(80),
                    valorant: Some(30),
                    desktop_percent: None,
                    added: Default::default(),
                },
            }),
            drs: Box::new(FakeDrs(self.drs.clone())),
            power: Box::new(FakePower(self.power.clone())),
            notifier: Box::new(FakeNotifier(self.mouse.clone())),
            elevation: Box::new(FakeElevation(self.elevated.clone())),
            own_pid: OWN_PID,
            ..AgentParts::default()
        };
        deps
    }

    fn start(&self) -> Agent<TestSys> {
        Agent::start(self.deps(self.sys())).unwrap()
    }

    fn start_with(&self, f: impl FnOnce(&mut AgentDeps<TestSys>)) -> Agent<TestSys> {
        let mut deps = self.deps(self.sys());
        f(&mut deps);
        Agent::start(deps).unwrap()
    }
}

fn val(a: &Agent<TestSys>, name: &str) -> Option<String> {
    a.session().sys().inner.get(&reg(name)).cloned()
}

fn raw(a: &Agent<TestSys>, k: &StateKey) -> Option<String> {
    a.session().sys().inner.get(k).cloned()
}

fn pending(a: &Agent<TestSys>) -> usize {
    a.session().journal().pending().len()
}

fn settings_of(a: &Agent<TestSys>, pid: u32, image: &str) -> Option<ProcSettings> {
    a.session().sys().inner.proc(&pkey(pid, image))
}

/// A dev process the fake system knows (it has normal settings).
fn seed_proc(a: &mut Agent<TestSys>, pid: u32, image: &str) {
    a.session_mut()
        .sys_mut()
        .inner
        .set_proc(&pkey(pid, image), &normal());
}

fn notices(a: &Agent<TestSys>) -> String {
    a.notices().join("\n")
}

fn stop_game(rig: &Rig, a: &mut Agent<TestSys>, game_pid: u32) -> Vec<GameEvent> {
    rig.script.remove(game_pid);
    let mut evs = a.poll_once();
    evs.extend(a.poll_once());
    evs
}

// ======================================================== the full session

#[test]
fn full_session_with_every_controller_leaves_the_journal_empty() {
    let rig = Rig::new();
    rig.script.add(CODE_PID, 1, "Code.exe");
    rig.script.add(NODE_PID, CODE_PID, "node.exe");
    let mut a = rig.start();
    seed_proc(&mut a, CODE_PID, "Code.exe");
    seed_proc(&mut a, NODE_PID, "node.exe");
    assert!(a.poll_once().is_empty());
    assert_eq!(pending(&a), 0);

    // The launcher shows up: the stretch is armed before any game window.
    rig.script.add(EPIC_PID, 1, "VALORANT.exe");
    a.poll_once();
    assert!(a.is_stretch_armed(Game::Valorant));
    assert_eq!(
        raw(&a, &mode_key()).unwrap(),
        DisplayMode {
            w: 1440,
            h: 1080,
            hz: 200
        }
        .to_text()
    );

    // The game starts: profile applied, dev processes confined, no re-arm.
    rig.script.add(VAL_PID, EPIC_PID, VAL_EXE);
    let evs = a.poll_once();
    assert_eq!(evs, vec![GameEvent::Started(Game::Valorant)]);
    assert_eq!(
        rig.stretch.lock().unwrap().primary_calls,
        1,
        "no double arm"
    );
    assert_eq!(val(&a, "b").as_deref(), Some("b1"));
    assert_ne!(settings_of(&a, CODE_PID, "Code.exe"), Some(normal()));
    assert_ne!(settings_of(&a, NODE_PID, "node.exe"), Some(normal()));

    // The game window comes to the front: vibrance.
    a.on_foreground(VAL_PID);
    assert_eq!(rig.level(), 30);

    // A new dev process shows up during play.
    rig.script.add(CARGO_PID, CODE_PID, "cargo.exe");
    seed_proc(&mut a, CARGO_PID, "cargo.exe");
    a.poll_once();
    assert_ne!(settings_of(&a, CARGO_PID, "cargo.exe"), Some(normal()));

    // Alt-tab to the editor and back.
    a.on_foreground(CODE_PID);
    assert_eq!(rig.level(), 50);
    a.on_foreground(VAL_PID);
    assert_eq!(rig.level(), 30);

    // The game exits.
    let evs = stop_game(&rig, &mut a, VAL_PID);
    assert_eq!(evs, vec![GameEvent::Stopped(Game::Valorant)]);
    assert_eq!(pending(&a), 0, "{:?}", a.session().journal().pending());
    assert_eq!(val(&a, "b").as_deref(), Some("b0"));
    assert_eq!(rig.level(), 50);
    assert_eq!(raw(&a, &mode_key()).unwrap(), NATIVE.to_text());
    assert_eq!(raw(&a, &nv_key()).as_deref(), Some("1"));
    for (pid, img) in [
        (CODE_PID, "Code.exe"),
        (NODE_PID, "node.exe"),
        (CARGO_PID, "cargo.exe"),
    ] {
        assert_eq!(settings_of(&a, pid, img), Some(normal()), "{img}");
    }
    assert!(!a.is_stretch_armed(Game::Valorant));
}

// ============================================================ stretch/launch

#[test]
fn launcher_then_started_arms_once_and_started_does_not_arm_again() {
    let rig = Rig::new();
    let mut a = rig.start();
    a.poll_once();
    rig.script.add(EPIC_PID, 1, "VALORANT.exe");
    a.poll_once();
    a.poll_once(); // the launcher is still there: no second trigger
    assert_eq!(rig.stretch.lock().unwrap().primary_calls, 1);
    rig.script.add(VAL_PID, EPIC_PID, VAL_EXE);
    a.poll_once();
    assert_eq!(rig.stretch.lock().unwrap().primary_calls, 1);
    assert!(a.is_stretch_armed(Game::Valorant));
    assert!(
        !notices(&a).contains("stretch not applied"),
        "{}",
        notices(&a)
    );
}

#[test]
fn launcher_already_running_when_the_agent_starts_does_not_arm() {
    let rig = Rig::new();
    rig.script.add(EPIC_PID, 1, "VALORANT.exe");
    let mut a = rig.start();
    a.poll_once();
    a.poll_once();
    assert_eq!(rig.stretch.lock().unwrap().primary_calls, 0);
    assert!(!a.is_stretch_armed(Game::Valorant));
}

#[test]
fn launcher_of_a_game_without_a_stretch_choice_arms_nothing() {
    let rig = Rig::new();
    let mut a = rig.start_with(|d| d.profiles[1].stretch = None);
    a.poll_once();
    rig.script.add(RIOT_PID, 1, "VALORANT.exe");
    a.poll_once();
    assert_eq!(rig.stretch.lock().unwrap().primary_calls, 0);
    assert_eq!(raw(&a, &mode_key()).unwrap(), NATIVE.to_text());
}

#[test]
fn launcher_seen_but_the_game_never_starts_times_out_and_disarms() {
    let rig = Rig::new();
    let mut a = rig.start_with(|d| d.parts.stretch_arm_timeout = Duration::ZERO);
    a.poll_once();
    rig.script.add(EPIC_PID, 1, "VALORANT.exe");
    a.poll_once();
    assert!(a.is_stretch_armed(Game::Valorant));
    assert_ne!(raw(&a, &mode_key()).unwrap(), NATIVE.to_text());
    a.poll_once(); // the timeout passed without Started
    assert!(!a.is_stretch_armed(Game::Valorant));
    assert_eq!(raw(&a, &mode_key()).unwrap(), NATIVE.to_text());
    assert_eq!(raw(&a, &nv_key()).as_deref(), Some("1"));
    assert_eq!(pending(&a), 0);
    assert!(notices(&a).contains("never started"), "{}", notices(&a));
    // The launcher staying open does not arm again.
    a.poll_once();
    assert_eq!(rig.stretch.lock().unwrap().primary_calls, 1);
}

#[test]
fn a_game_started_without_an_earlier_arm_gets_a_warning_and_no_display_change() {
    let rig = Rig::new();
    let mut a = rig.start();
    a.poll_once();
    rig.script.add(FN_PID, 1, FN_EXE);
    a.poll_once();
    assert_eq!(rig.stretch.lock().unwrap().primary_calls, 0);
    assert_eq!(raw(&a, &mode_key()).unwrap(), NATIVE.to_text());
    let n = notices(&a);
    assert!(n.contains("stretch not applied"), "{n}");
    assert_eq!(
        val(&a, "a").as_deref(),
        Some("a1"),
        "the rest still applies"
    );
}

#[test]
fn a_failing_stretch_host_is_reported_and_the_loop_goes_on() {
    let rig = Rig::new();
    rig.stretch.lock().unwrap().fail_primary = true;
    let mut a = rig.start();
    a.poll_once();
    rig.script.add(EPIC_PID, 1, "VALORANT.exe");
    a.poll_once();
    assert!(!a.is_stretch_armed(Game::Valorant));
    assert!(notices(&a).contains("could not arm"), "{}", notices(&a));
    rig.script.add(VAL_PID, EPIC_PID, VAL_EXE);
    a.poll_once();
    assert_eq!(val(&a, "b").as_deref(), Some("b1"));
}

// ======================================================= vibrance foreground

#[test]
fn foreground_event_for_a_pid_not_yet_in_the_table_is_reevaluated_on_started() {
    let rig = Rig::new();
    let mut a = rig.start();
    a.poll_once();
    // The window comes to the front before the process list shows the game.
    a.on_foreground(FN_PID);
    assert_eq!(rig.level(), 50);
    rig.script.add(FN_PID, 1, FN_EXE);
    a.poll_once(); // Started: the last foreground pid is looked at again
    assert_eq!(rig.level(), 80);
    stop_game(&rig, &mut a, FN_PID);
    assert_eq!(rig.level(), 50);
    assert_eq!(pending(&a), 0);
}

#[test]
fn foreground_of_a_launcher_or_unknown_pid_is_the_desktop_level() {
    let rig = Rig::new();
    rig.script.add(FN_PID, 1, FN_EXE);
    let mut a = rig.start();
    a.poll_once();
    a.on_foreground(FN_PID);
    assert_eq!(rig.level(), 80);
    a.on_foreground(777_777);
    assert_eq!(rig.level(), 50);
    a.on_foreground(0);
    assert_eq!(rig.level(), 50);
}

#[test]
fn a_failing_vibrance_device_is_reported_and_never_panics() {
    let rig = Rig::new();
    rig.script.add(FN_PID, 1, FN_EXE);
    let mut a = rig.start();
    a.poll_once();
    rig.driver.lock().unwrap().fail_sys_write = true;
    a.on_foreground(FN_PID);
    assert_eq!(rig.level(), 50);
    assert!(notices(&a).contains("vibrance"), "{}", notices(&a));
    // The Fortnite tweak, and the vibrance entry whose undo failed too (it
    // stays pending for the next call or for recovery).
    assert_eq!(pending(&a), 2);
    rig.driver.lock().unwrap().fail_sys_write = false;
    a.on_foreground(FN_PID);
    assert_eq!(rig.level(), 80);
    stop_game(&rig, &mut a, FN_PID);
    assert_eq!(pending(&a), 0);
    assert_eq!(rig.level(), 50);
}

// ===================================================================== dev

#[test]
fn stop_passes_the_current_process_list_so_a_late_inheriting_child_is_restored() {
    let rig = Rig::new();
    rig.script.add(CODE_PID, 1, "Code.exe");
    let mut a = rig.start();
    seed_proc(&mut a, CODE_PID, "Code.exe");
    rig.script.add(FN_PID, 1, FN_EXE);
    a.poll_once();
    let demoted = settings_of(&a, CODE_PID, "Code.exe").unwrap();
    assert_ne!(demoted, normal());

    rig.script.remove(FN_PID);
    a.poll_once(); // first absent poll: the game is not stopped yet
                   // A child is born after the last tick and inherits the demotion; it is
                   // first seen in the very poll that finds the game gone.
    rig.script.add(NODE_PID, CODE_PID, "node.exe");
    a.session_mut()
        .sys_mut()
        .inner
        .set_proc(&pkey(NODE_PID, "node.exe"), &demoted);
    let evs = a.poll_once();
    assert_eq!(evs, vec![GameEvent::Stopped(Game::Fortnite)]);
    assert_eq!(settings_of(&a, NODE_PID, "node.exe"), Some(normal()));
    assert_eq!(settings_of(&a, CODE_PID, "Code.exe"), Some(normal()));
    assert_eq!(pending(&a), 0);
}

#[test]
fn dev_mode_needs_the_profile_flag() {
    let rig = Rig::new();
    rig.script.add(CODE_PID, 1, "Code.exe");
    let mut a = rig.start_with(|d| {
        for p in &mut d.profiles {
            p.dev_mode = false;
        }
    });
    seed_proc(&mut a, CODE_PID, "Code.exe");
    rig.script.add(FN_PID, 1, FN_EXE);
    a.poll_once();
    assert_eq!(settings_of(&a, CODE_PID, "Code.exe"), Some(normal()));
    assert!(rig.dev.lock().unwrap().identified.is_empty());
}

#[test]
fn a_failing_dev_host_is_logged_and_the_session_still_applies_and_reverts() {
    let rig = Rig::new();
    rig.script.add(CODE_PID, 1, "Code.exe");
    rig.dev.lock().unwrap().fail_identify.insert(CODE_PID);
    let mut a = rig.start();
    seed_proc(&mut a, CODE_PID, "Code.exe");
    rig.script.add(FN_PID, 1, FN_EXE);
    a.poll_once();
    a.poll_once();
    assert_eq!(settings_of(&a, CODE_PID, "Code.exe"), Some(normal()));
    assert!(notices(&a).contains("access denied"), "{}", notices(&a));
    stop_game(&rig, &mut a, FN_PID);
    assert_eq!(pending(&a), 0);
    assert_eq!(val(&a, "a").as_deref(), Some("a0"));
}

#[test]
fn switching_dev_mode_off_mid_game_lifts_it_at_once() {
    let rig = Rig::new();
    rig.script.add(CODE_PID, 1, "Code.exe");
    let mut a = rig.start();
    seed_proc(&mut a, CODE_PID, "Code.exe");
    rig.script.add(FN_PID, 1, FN_EXE);
    a.poll_once();
    assert_ne!(settings_of(&a, CODE_PID, "Code.exe"), Some(normal()));
    let cfg = DevModeConfig {
        enabled: false,
        ..DevModeConfig::default()
    };
    a.set_dev_config(cfg).unwrap();
    assert_eq!(settings_of(&a, CODE_PID, "Code.exe"), Some(normal()));
    a.poll_once();
    assert_eq!(
        settings_of(&a, CODE_PID, "Code.exe"),
        Some(normal()),
        "stays off"
    );
    // An invalid config is refused and changes nothing.
    let bad = DevModeConfig {
        limits: DevLimits {
            affinity_mask: 0,
            ..DevLimits::default()
        },
        ..DevModeConfig::default()
    };
    assert!(a.set_dev_config(bad).is_err());
}

#[test]
fn revert_all_lifts_dev_mode_and_keeps_vibrance_off_until_the_next_change() {
    let rig = Rig::new();
    rig.script.add(CODE_PID, 1, "Code.exe");
    let mut a = rig.start();
    seed_proc(&mut a, CODE_PID, "Code.exe");
    rig.script.add(FN_PID, 1, FN_EXE);
    a.poll_once();
    a.on_foreground(FN_PID);
    assert_eq!(rig.level(), 80);
    assert_eq!(a.handle_request(Request::RevertAll), Response::Ok);
    assert_eq!(pending(&a), 0);
    assert_eq!(rig.level(), 50);
    assert_eq!(val(&a, "a").as_deref(), Some("a0"));
    assert_eq!(settings_of(&a, CODE_PID, "Code.exe"), Some(normal()));
    assert!(rig.dev.lock().unwrap().caps_lifts >= 1);
    // The panic button is not undone by the next tick.
    a.poll_once();
    a.poll_once();
    assert_eq!(rig.level(), 50);
    assert_eq!(settings_of(&a, CODE_PID, "Code.exe"), Some(normal()));
    assert_eq!(pending(&a), 0);
    // A new foreground change brings vibrance back (the user's own action).
    a.on_foreground(CODE_PID);
    a.on_foreground(FN_PID);
    assert_eq!(rig.level(), 80);
    stop_game(&rig, &mut a, FN_PID);
    assert_eq!(pending(&a), 0);
    assert_eq!(rig.level(), 50);
}

// ================================================================== demote

#[test]
fn demote_runs_only_when_the_profile_lists_it_and_gets_a_final_tick_before_stop() {
    let rig = Rig::new();
    rig.script.add(ONEDRIVE_PID, 1, "OneDrive.exe");
    let mut a = rig.start_with(|d| {
        d.profiles[0]
            .tweak_ids
            .push("demote_background_apps".into());
        d.profiles[0].dev_mode = false;
    });
    seed_proc(&mut a, ONEDRIVE_PID, "OneDrive.exe");
    rig.script.add(FN_PID, 1, FN_EXE);
    a.poll_once();
    assert_ne!(
        settings_of(&a, ONEDRIVE_PID, "OneDrive.exe"),
        Some(normal())
    );
    assert_eq!(val(&a, "a").as_deref(), Some("a1"));

    // A second matching process appears right before the stop.
    rig.script.add(201, 1, "OneDrive.exe");
    seed_proc(&mut a, 201, "OneDrive.exe");
    rig.script.remove(FN_PID);
    a.poll_once();
    rig.demote.lock().unwrap().identified.clear();
    // Make the pid appear only in the poll that detects the stop.
    rig.script.add(202, 1, "OneDrive.exe");
    seed_proc(&mut a, 202, "OneDrive.exe");
    let evs = a.poll_once();
    assert_eq!(evs, vec![GameEvent::Stopped(Game::Fortnite)]);
    assert!(
        rig.demote.lock().unwrap().identified.contains(&202),
        "the final demote tick saw the late process"
    );
    for pid in [ONEDRIVE_PID, 201, 202] {
        assert_eq!(
            settings_of(&a, pid, "OneDrive.exe"),
            Some(normal()),
            "{pid}"
        );
    }
    assert_eq!(pending(&a), 0);
}

#[test]
fn demote_does_nothing_when_the_profile_does_not_list_it() {
    let rig = Rig::new();
    rig.script.add(ONEDRIVE_PID, 1, "OneDrive.exe");
    let mut a = rig.start();
    seed_proc(&mut a, ONEDRIVE_PID, "OneDrive.exe");
    rig.script.add(FN_PID, 1, FN_EXE);
    a.poll_once();
    assert_eq!(
        settings_of(&a, ONEDRIVE_PID, "OneDrive.exe"),
        Some(normal())
    );
    assert!(rig.demote.lock().unwrap().identified.is_empty());
}

// ============================================================ two games

#[test]
fn stopping_one_game_leaves_the_other_games_tweaks_vibrance_and_dev_mode_on() {
    let rig = Rig::new();
    rig.script.add(CODE_PID, 1, "Code.exe");
    let mut a = rig.start();
    seed_proc(&mut a, CODE_PID, "Code.exe");
    rig.script.add(FN_PID, 1, FN_EXE);
    a.poll_once();
    rig.script.add(VAL_PID, 1, VAL_EXE);
    a.poll_once();
    assert_eq!(val(&a, "a").as_deref(), Some("a1"));
    assert_eq!(val(&a, "b").as_deref(), Some("b1"));
    a.on_foreground(VAL_PID);
    assert_eq!(rig.level(), 30);

    let evs = stop_game(&rig, &mut a, FN_PID);
    assert_eq!(evs, vec![GameEvent::Stopped(Game::Fortnite)]);
    assert_eq!(val(&a, "a").as_deref(), Some("a0"));
    assert_eq!(
        val(&a, "b").as_deref(),
        Some("b1"),
        "Valorant keeps its tweak"
    );
    assert_eq!(a.session().active(), Some(Game::Valorant));
    assert_eq!(rig.level(), 30, "Valorant is still in front");
    // Dev mode confines again under the game still running.
    assert_ne!(settings_of(&a, CODE_PID, "Code.exe"), Some(normal()));

    stop_game(&rig, &mut a, VAL_PID);
    assert_eq!(pending(&a), 0);
    assert_eq!(val(&a, "b").as_deref(), Some("b0"));
    assert_eq!(rig.level(), 50);
    assert_eq!(settings_of(&a, CODE_PID, "Code.exe"), Some(normal()));
}

#[test]
fn two_open_games_sharing_a_tweak_keep_it_until_the_last_one_closes() {
    let rig = Rig::new();
    let mut a = rig.start_with(|d| {
        // The switch puts the same in-game tweaks in every game's list.
        for p in &mut d.profiles {
            p.tweak_ids = vec!["ta".into()];
            p.stretch = None;
        }
    });
    rig.script.add(FN_PID, 1, FN_EXE);
    a.poll_once();
    assert_eq!(val(&a, "a").as_deref(), Some("a1"));
    rig.script.add(VAL_PID, 1, VAL_EXE);
    a.poll_once();
    assert_eq!(val(&a, "a").as_deref(), Some("a1"));

    stop_game(&rig, &mut a, FN_PID);
    assert_eq!(a.session().active(), Some(Game::Valorant));
    assert_eq!(
        val(&a, "a").as_deref(),
        Some("a1"),
        "Valorant is still open and keeps the tweak"
    );

    stop_game(&rig, &mut a, VAL_PID);
    assert_eq!(val(&a, "a").as_deref(), Some("a0"));
    assert_eq!(pending(&a), 0);
}

// ================================================================ applier

#[test]
fn a_write_failure_on_a_plan_switch_reverts_what_was_journalled_and_the_rest_still_applies() {
    let rig = Rig::new();
    rig.power
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .push(HIGH_PERF.into());
    let mut a = rig.start_with(|d| {
        d.parts.catalogue = Some(CatalogueInputs::default());
        d.profiles[0].tweak_ids = vec!["power_plan_high_performance".into(), "ta".into()];
        d.profiles[0].stretch = None;
    });
    a.session_mut().sys_mut().inner.fail_next_write();
    rig.script.add(FN_PID, 1, FN_EXE);
    a.poll_once();
    // The failed switch was undone at once; the next tweak went on.
    assert_eq!(
        raw(&a, &StateKey::ActivePowerScheme).as_deref(),
        Some(BALANCED)
    );
    assert_eq!(val(&a, "a").as_deref(), Some("a1"));
    assert_eq!(pending(&a), 1, "{:?}", a.session().journal().pending());
    assert!(
        notices(&a).contains("power_plan_high_performance"),
        "{}",
        notices(&a)
    );
    stop_game(&rig, &mut a, FN_PID);
    assert_eq!(pending(&a), 0);
}

#[test]
fn a_power_scheme_that_is_not_installed_is_skipped_with_a_reason() {
    let rig = Rig::new(); // only Balanced is listed
    let mut a = rig.start_with(|d| {
        d.parts.catalogue = Some(CatalogueInputs::default());
        d.profiles[0].tweak_ids = vec!["power_plan_current_ultimate".into(), "ta".into()];
        d.profiles[0].stretch = None;
    });
    rig.script.add(FN_PID, 1, FN_EXE);
    a.poll_once();
    assert_eq!(
        raw(&a, &StateKey::ActivePowerScheme).as_deref(),
        Some(BALANCED)
    );
    let n = notices(&a);
    assert!(
        n.contains("power_plan_current_ultimate") && n.contains("not installed"),
        "{n}"
    );
    assert_eq!(val(&a, "a").as_deref(), Some("a1"));
}

#[test]
fn a_failing_power_scheme_probe_skips_plan_tweaks_and_an_installed_scheme_applies() {
    let rig = Rig::new();
    *rig.power.lock().unwrap() = Err("powercfg missing".into());
    let mut a = rig.start_with(|d| {
        d.parts.catalogue = Some(CatalogueInputs::default());
        d.profiles[0].tweak_ids = vec!["power_plan_high_performance".into()];
        d.profiles[0].stretch = None;
    });
    rig.script.add(FN_PID, 1, FN_EXE);
    a.poll_once();
    assert!(notices(&a).contains("powercfg missing"), "{}", notices(&a));
    assert_eq!(
        raw(&a, &StateKey::ActivePowerScheme).as_deref(),
        Some(BALANCED)
    );
    stop_game(&rig, &mut a, FN_PID);

    // Installed: switched for the session and put back.
    *rig.power.lock().unwrap() = Ok(vec![BALANCED.into(), HIGH_PERF.to_uppercase()]);
    rig.script.add(FN_PID, 1, FN_EXE);
    a.poll_once();
    assert_eq!(
        raw(&a, &StateKey::ActivePowerScheme).as_deref(),
        Some(HIGH_PERF)
    );
    stop_game(&rig, &mut a, FN_PID);
    assert_eq!(
        raw(&a, &StateKey::ActivePowerScheme).as_deref(),
        Some(BALANCED)
    );
    assert_eq!(pending(&a), 0);
}

#[test]
fn service_tweaks_are_skipped_when_not_elevated_absent_or_not_restorable() {
    let svc = |name: &str| StateKey::ServiceRunning { name: name.into() };
    let rig = Rig::new();
    *rig.elevated.lock().unwrap() = false;
    let mut a = rig.start_with(|d| {
        d.specs.push(spec(
            "pause_present",
            Cadence::PerSession,
            vec![(svc("Present"), "stop")],
        ));
        d.specs.push(spec(
            "pause_absent",
            Cadence::PerSession,
            vec![(svc("Absent"), "stop")],
        ));
        d.specs.push(spec(
            "pause_paused",
            Cadence::PerSession,
            vec![(svc("Paused"), "stop")],
        ));
        d.profiles[0].tweak_ids = vec![
            "pause_present".into(),
            "pause_absent".into(),
            "pause_paused".into(),
            "ta".into(),
        ];
        d.profiles[0].stretch = None;
    });
    {
        let inner = &mut a.session_mut().sys_mut().inner;
        inner.write(&svc("Present"), "running").unwrap();
        inner.write(&svc("Paused"), "paused").unwrap();
    }
    rig.script.add(FN_PID, 1, FN_EXE);
    a.poll_once();
    let n = notices(&a);
    assert!(n.contains("pause_present") && n.contains("elevated"), "{n}");
    assert_eq!(
        raw(&a, &svc("Present")).as_deref(),
        Some("running"),
        "untouched"
    );
    assert_eq!(val(&a, "a").as_deref(), Some("a1"), "other tweaks go on");
    stop_game(&rig, &mut a, FN_PID);

    // Elevated now: the present service is paused; the absent and the
    // paused-original ones are still skipped with their own reasons.
    *rig.elevated.lock().unwrap() = true;
    rig.script.add(FN_PID, 1, FN_EXE);
    a.poll_once();
    assert_eq!(raw(&a, &svc("Present")).as_deref(), Some("stop"));
    assert_eq!(raw(&a, &svc("Absent")), None, "never written");
    assert_eq!(raw(&a, &svc("Paused")).as_deref(), Some("paused"));
    let n = notices(&a);
    assert!(
        n.contains("pause_absent") && n.contains("not installed"),
        "{n}"
    );
    assert!(n.contains("pause_paused") && n.contains("paused"), "{n}");
    stop_game(&rig, &mut a, FN_PID);
    assert_eq!(raw(&a, &svc("Present")).as_deref(), Some("running"));
    assert_eq!(pending(&a), 0);
}

#[test]
fn standing_and_reboot_tweaks_are_never_applied_by_a_game_start() {
    let rig = Rig::new();
    let mut reboot = spec("needs_reboot", Cadence::PerSession, vec![(reg("c"), "c1")]);
    reboot.needs_reboot = true;
    let standing = [
        "hags_on",                    // Standing, HKLM, needs a restart
        "system_responsiveness",      // Standing HKLM registry
        "mouse_accel_off",            // Standing HKCU registry
        "win32_priority_separation",  // Standing HKLM registry
        "nic_eee_off",                // Standing network
        "dscp_game_traffic_fortnite", // Standing network
    ];
    let mut a = rig.start_with(|d| {
        d.parts.catalogue = Some(CatalogueInputs::default());
        d.parts.hardware = Some(p0und_core::hw::HardwareReport {
            nic: "Realtek PCIe 2.5GbE Family Controller".into(),
            windows_build: 26200,
            ..Default::default()
        });
        d.specs.push(reboot);
        let mut ids: Vec<String> = standing.iter().map(|s| s.to_string()).collect();
        ids.push("needs_reboot".into());
        ids.push("ta".into());
        d.profiles[0].tweak_ids = ids;
        d.profiles[0].stretch = None;
    });
    let writes_before = a.session().sys().inner.writes();
    rig.script.add(FN_PID, 1, FN_EXE);
    a.poll_once();
    assert_eq!(
        val(&a, "a").as_deref(),
        Some("a1"),
        "the per-session tweak applies"
    );
    assert_eq!(val(&a, "c"), None);
    assert_eq!(
        a.session().sys().inner.writes(),
        writes_before + 1,
        "only ta wrote"
    );
    assert_eq!(pending(&a), 1, "{:?}", a.session().journal().pending());
    let n = notices(&a);
    for id in standing.iter().chain(["needs_reboot"].iter()) {
        assert!(
            n.lines()
                .any(|l| l.contains(&format!("tweak {id} skipped")) && l.contains("apply manually")),
            "{id}: {n}"
        );
    }
    assert_eq!(*rig.mouse.lock().unwrap(), 0, "no pointer change was made");
    stop_game(&rig, &mut a, FN_PID);
    assert_eq!(pending(&a), 0);
}

#[test]
fn mouse_accel_left_by_a_crash_is_reverted_and_notified_at_start() {
    let rig = Rig::new();
    // A previous agent applied the pointer tweak (an explicit request) and
    // died: its entries are in the journal.
    {
        let mut sys = rig.sys();
        let mut j = p0und_core::journal::Journal::open(&rig.d.path().join("journal")).unwrap();
        let spec = p0und_core::catalogue::find("mouse_accel_off").unwrap();
        p0und_core::engine::Engine::new(&mut sys, &mut j)
            .apply(
                &spec,
                p0und_core::journal::Scope::Session {
                    game: Game::Fortnite,
                },
            )
            .unwrap();
        assert_eq!(j.pending().len(), 3);
    }
    let a = rig.start();
    assert_eq!(pending(&a), 0);
    assert_eq!(*rig.mouse.lock().unwrap(), 1, "recovery told the session");
    assert_eq!(a.recovered().reverted, 3, "the three pointer values");
}

#[test]
fn the_catalogue_is_rebuilt_when_the_active_scheme_changed_since_startup() {
    let rig = Rig::new();
    let other = "11111111-2222-3333-4444-555555555555";
    let mut a = rig.start_with(|d| {
        d.parts.catalogue = Some(CatalogueInputs {
            active_scheme: Some(BALANCED.to_string()),
            ..CatalogueInputs::default()
        });
        d.profiles[0].tweak_ids = vec!["usb_selective_suspend_off".into()];
        d.profiles[0].stretch = None;
    });
    // The user switched plans after the agent started.
    a.session_mut()
        .sys_mut()
        .inner
        .write(&StateKey::ActivePowerScheme, other)
        .unwrap();
    rig.script.add(FN_PID, 1, FN_EXE);
    a.poll_once();
    let pend = a.session().journal().pending();
    assert!(!pend.is_empty(), "{}", notices(&a));
    for e in &pend {
        assert!(e.key.contains(other), "{}", e.key);
        assert!(!e.key.contains(BALANCED), "{}", e.key);
    }
    assert!(notices(&a).contains("catalogue rebuilt"), "{}", notices(&a));
}

#[test]
fn the_driver_backup_is_re_armed_only_for_sessions_with_driver_tweaks() {
    let rig = Rig::new();
    let drs_key = StateKey::NvDrs {
        profile: "p0und-fortnite".into(),
        setting: 0x1000_0001,
    };
    let mut a = rig.start_with(|d| {
        d.specs.push(spec(
            "nv_test",
            Cadence::PerSession,
            vec![(drs_key.clone(), "1")],
        ));
        d.profiles[0].tweak_ids = vec!["nv_test".into()];
        d.profiles[0].stretch = None;
        d.profiles[1].tweak_ids = vec!["tb".into()];
    });
    rig.script.add(FN_PID, 1, FN_EXE);
    a.poll_once();
    assert_eq!(*rig.drs.lock().unwrap(), 1);
    assert_eq!(raw(&a, &drs_key).as_deref(), Some("1"));
    stop_game(&rig, &mut a, FN_PID);
    assert_eq!(raw(&a, &drs_key), None);
    // No driver tweak in Valorant's profile: no re-arm.
    rig.script.add(VAL_PID, 1, VAL_EXE);
    a.poll_once();
    assert_eq!(*rig.drs.lock().unwrap(), 1);
    // Next Fortnite session re-arms again.
    stop_game(&rig, &mut a, VAL_PID);
    rig.script.add(FN_PID, 1, FN_EXE);
    a.poll_once();
    assert_eq!(*rig.drs.lock().unwrap(), 2);
}

#[test]
fn unknown_tweak_ids_and_reboot_tweaks_are_skipped_with_reasons() {
    let rig = Rig::new();
    let mut reboot = spec("needs_reboot", Cadence::PerSession, vec![(reg("c"), "c1")]);
    reboot.needs_reboot = true;
    let mut a = rig.start_with(|d| {
        d.specs.push(reboot);
        d.profiles[0].tweak_ids = vec!["nope".into(), "needs_reboot".into(), "ta".into()];
        d.profiles[0].stretch = None;
    });
    rig.script.add(FN_PID, 1, FN_EXE);
    a.poll_once();
    let n = notices(&a);
    assert!(n.contains("nope") && n.contains("unknown"), "{n}");
    assert!(
        n.contains("needs_reboot") && n.contains("apply manually"),
        "{n}"
    );
    assert_eq!(val(&a, "c"), None);
    assert_eq!(val(&a, "a").as_deref(), Some("a1"));
}

// ============================================================== recovery

/// Start a second agent over the first one's machine and journal.
trait RestartWith {
    fn restart_with(
        &self,
        old: Agent<TestSys>,
        f: impl FnOnce(&mut AgentDeps<TestSys>),
    ) -> Agent<TestSys>;
}

impl RestartWith for Rig {
    fn restart_with(
        &self,
        old: Agent<TestSys>,
        f: impl FnOnce(&mut AgentDeps<TestSys>),
    ) -> Agent<TestSys> {
        let sys = old.into_sys();
        let mut deps = self.deps(sys);
        f(&mut deps);
        Agent::start(deps).unwrap()
    }
}

#[test]
fn a_crash_mid_session_is_recovered_for_every_kind_of_state() {
    let rig = Rig::new();
    let drs_key = StateKey::NvDrs {
        profile: "p0und-fortnite".into(),
        setting: 0x1000_0001,
    };
    let setup = |d: &mut AgentDeps<TestSys>| {
        d.specs.push(spec(
            "nv_test",
            Cadence::PerSession,
            vec![(drs_key.clone(), "1")],
        ));
        d.specs.push(spec(
            "svc_test",
            Cadence::PerSession,
            vec![(svc("Present"), "stop")],
        ));
        d.specs.push(spec(
            "plan_test",
            Cadence::PerSession,
            vec![(StateKey::ActivePowerScheme, HIGH_PERF)],
        ));
        d.specs.push(spec(
            "shell_test",
            Cadence::PerSession,
            vec![(
                StateKey::Shell {
                    id: "gamemode".into(),
                },
                "1",
            )],
        ));
        d.profiles[1].tweak_ids = ["tb", "nv_test", "svc_test", "plan_test", "shell_test"]
            .map(String::from)
            .to_vec();
    };
    rig.power
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .push(HIGH_PERF.into());
    rig.script.add(CODE_PID, 1, "Code.exe");
    let mut a = rig.start_with(setup);
    seed_proc(&mut a, CODE_PID, "Code.exe");
    a.session_mut()
        .sys_mut()
        .inner
        .write(&svc("Present"), "running")
        .unwrap();
    a.poll_once();
    rig.script.add(EPIC_PID, 1, "VALORANT.exe");
    a.poll_once();
    rig.script.add(VAL_PID, EPIC_PID, VAL_EXE);
    a.poll_once();
    a.on_foreground(VAL_PID);
    // Everything is applied: tweak, driver setting, display mode + scaling,
    // vibrance, dev-mode process settings.
    assert_eq!(val(&a, "b").as_deref(), Some("b1"));
    assert_eq!(raw(&a, &drs_key).as_deref(), Some("1"));
    assert_ne!(raw(&a, &mode_key()).unwrap(), NATIVE.to_text());
    assert_eq!(rig.level(), 30);
    assert_ne!(settings_of(&a, CODE_PID, "Code.exe"), Some(normal()));
    assert_eq!(raw(&a, &svc("Present")).as_deref(), Some("stop"));
    assert_eq!(
        raw(&a, &StateKey::ActivePowerScheme).as_deref(),
        Some(HIGH_PERF)
    );
    assert_eq!(
        raw(
            &a,
            &StateKey::Shell {
                id: "gamemode".into()
            }
        )
        .as_deref(),
        Some("1")
    );
    let before = pending(&a);
    assert!(before >= 9, "{before}");
    // While the agent is dead the pid of Code.exe is reused by another
    // process instance (other creation time): recovery must not touch it.
    let reused = ProcKey {
        pid: CODE_PID,
        created: 9999,
        image: "Code.exe".into(),
    };
    let foreign = ProcSettings {
        priority_class: 0x80,
        ..normal()
    };
    a.session_mut().sys_mut().inner.set_proc(&reused, &foreign);

    // The agent dies. The machine is as it was left.
    let mut a2 = rig.restart_with(a, setup);
    let r = a2.recovered().clone();
    assert!(r.failed.is_empty(), "{r:?}");
    assert_eq!(r.reverted, before);
    assert_eq!(pending(&a2), 0);
    assert_eq!(val(&a2, "b").as_deref(), Some("b0"));
    assert_eq!(raw(&a2, &drs_key), None);
    assert_eq!(raw(&a2, &mode_key()).unwrap(), NATIVE.to_text());
    assert_eq!(raw(&a2, &nv_key()).as_deref(), Some("1"));
    assert_eq!(rig.level(), 50);
    assert_eq!(settings_of(&a2, CODE_PID, "Code.exe"), Some(normal()));
    assert_eq!(raw(&a2, &svc("Present")).as_deref(), Some("running"));
    assert_eq!(
        raw(&a2, &StateKey::ActivePowerScheme).as_deref(),
        Some(BALANCED)
    );
    assert_eq!(
        raw(
            &a2,
            &StateKey::Shell {
                id: "gamemode".into()
            }
        ),
        None
    );
    assert_eq!(
        a2.session().sys().inner.proc(&reused),
        Some(foreign),
        "the reused pid's new instance is untouched"
    );

    // The game is still running: the new agent sees it start, re-applies the
    // profile and re-attaches dev mode; vibrance re-attaches at the next
    // foreground event; the stretch is lost for this session (documented).
    let evs = a2.poll_once();
    assert_eq!(evs, vec![GameEvent::Started(Game::Valorant)]);
    assert_eq!(val(&a2, "b").as_deref(), Some("b1"));
    assert_ne!(settings_of(&a2, CODE_PID, "Code.exe"), Some(normal()));
    assert_eq!(raw(&a2, &mode_key()).unwrap(), NATIVE.to_text());
    assert!(!a2.is_stretch_armed(Game::Valorant));
    assert!(
        notices(&a2).contains("stretch not applied"),
        "{}",
        notices(&a2)
    );
    a2.on_foreground(VAL_PID);
    assert_eq!(rig.level(), 30);
    stop_game(&rig, &mut a2, VAL_PID);
    assert_eq!(pending(&a2), 0);
    assert_eq!(rig.level(), 50);
}

// ============================================================ supervision

#[test]
fn emergency_revert_covers_the_stretch_vibrance_and_dev_mode() {
    let rig = Rig::new();
    rig.script.add(CODE_PID, 1, "Code.exe");
    let mut a = rig.start();
    seed_proc(&mut a, CODE_PID, "Code.exe");
    a.poll_once();
    rig.script.add(EPIC_PID, 1, "VALORANT.exe");
    a.poll_once();
    rig.script.add(VAL_PID, EPIC_PID, VAL_EXE);
    a.poll_once();
    a.on_foreground(VAL_PID);
    assert!(pending(&a) > 0);
    assert_ne!(raw(&a, &mode_key()).unwrap(), NATIVE.to_text());
    assert_eq!(rig.level(), 30);
    let r = a.emergency_revert();
    assert!(r.failed.is_empty(), "{r:?}");
    assert_eq!(pending(&a), 0);
    assert_eq!(raw(&a, &mode_key()).unwrap(), NATIVE.to_text());
    assert_eq!(rig.level(), 50);
    assert_eq!(settings_of(&a, CODE_PID, "Code.exe"), Some(normal()));
    assert_eq!(val(&a, "b").as_deref(), Some("b0"));
    assert!(rig.dev.lock().unwrap().caps_lifts >= 1);
}

#[test]
fn finish_reverts_the_session_and_ends_a_preview() {
    let rig = Rig::new();
    let mut a = rig.start();
    rig.script.add(FN_PID, 1, FN_EXE);
    a.poll_once();
    a.on_foreground(FN_PID);
    a.finish();
    assert_eq!(pending(&a), 0);
    assert_eq!(rig.level(), 50);
}

#[test]
fn ending_a_preview_restores_the_level() {
    let rig = Rig::new();
    let mut a = rig.start();
    a.preview_vibrance(95).unwrap();
    assert_ne!(rig.level(), 50);
    a.end_vibrance_preview();
    assert_eq!(rig.level(), 50);
    assert_eq!(pending(&a), 0);
}

#[test]
fn a_failed_snapshot_changes_nothing_in_any_controller() {
    let rig = Rig::new();
    rig.script.add(CODE_PID, 1, "Code.exe");
    let mut a = rig.start();
    seed_proc(&mut a, CODE_PID, "Code.exe");
    rig.script.add(FN_PID, 1, FN_EXE);
    a.poll_once();
    *rig.script.fail.lock().unwrap() = true;
    for _ in 0..4 {
        assert!(a.poll_once().is_empty());
    }
    assert_eq!(a.session().active(), Some(Game::Fortnite));
    assert_ne!(settings_of(&a, CODE_PID, "Code.exe"), Some(normal()));
}

#[test]
fn an_agent_with_no_controllers_behaves_as_before() {
    let rig = Rig::new();
    let mut a = rig.start_with(|d| d.parts = AgentParts::default());
    rig.script.add(FN_PID, 1, FN_EXE);
    a.poll_once();
    a.on_foreground(FN_PID); // nothing to drive; must not panic
    assert_eq!(val(&a, "a").as_deref(), Some("a1"));
    stop_game(&rig, &mut a, FN_PID);
    assert_eq!(pending(&a), 0);
}

// ======================================================== loop and events

#[test]
fn the_loop_drives_vibrance_from_foreground_events_on_the_one_channel() {
    let rig = Rig::new();
    rig.script.add(FN_PID, 1, FN_EXE);
    let mut a = rig.start();
    let (tx, rx) = mpsc::channel::<Event>();
    tx.send(Event::Foreground(FN_PID)).unwrap();
    tx.send(Event::Command(TrayCommand::Quit)).unwrap();
    let shutdown = AtomicBool::new(false);
    run_agent_loop(&mut a, &shutdown, &rx);
    assert!(
        rig.driver.lock().unwrap().history.contains(&80),
        "{:?}",
        rig.driver.lock().unwrap().history
    );
    // The clean exit put everything back.
    assert_eq!(rig.level(), 50);
    assert_eq!(pending(&a), 0);
}

#[test]
fn poll_intervals_are_unchanged_by_the_controllers_so_nothing_new_runs_while_idle() {
    let rig = Rig::new();
    let mut a = rig.start();
    assert_eq!(a.poll_interval(), Duration::from_millis(IDLE_POLL_MS));
    rig.script.add(FN_PID, 1, FN_EXE);
    a.poll_once();
    assert_eq!(a.poll_interval(), Duration::from_millis(ACTIVE_POLL_MS));
}

#[test]
fn a_panic_in_a_controller_host_reverts_everything_and_is_reported() {
    let rig = Rig::new();
    rig.script.add(CODE_PID, 1, "Code.exe");
    let mut a = rig.start();
    seed_proc(&mut a, CODE_PID, "Code.exe");
    a.on_foreground(0);
    rig.script.add(FN_PID, 1, FN_EXE);
    a.poll_once(); // dev mode confines Code.exe
    a.on_foreground(FN_PID);
    assert_eq!(rig.level(), 80);
    assert!(pending(&a) >= 3);
    // The next sweep meets a new process and the host panics.
    rig.dev.lock().unwrap().panic_identify = true;
    rig.script.add(NODE_PID, CODE_PID, "node.exe");
    seed_proc(&mut a, NODE_PID, "node.exe");
    let (tx, rx) = mpsc::channel::<Event>();
    let shutdown = AtomicBool::new(false);
    let exit = run_supervised(&mut a, &shutdown, &rx);
    drop(tx);
    assert!(
        matches!(exit, LoopExit::Panicked(ref m) if m.contains("blew up")),
        "{exit:?}"
    );
    assert_eq!(pending(&a), 0, "{:?}", a.session().journal().pending());
    assert_eq!(rig.level(), 50);
    assert_eq!(val(&a, "a").as_deref(), Some("a0"));
    assert_eq!(settings_of(&a, CODE_PID, "Code.exe"), Some(normal()));
}

#[test]
fn the_valorant_launch_stub_arms_its_stretch_choice() {
    let rig = Rig::new();
    let mut a = rig.start_with(|d| {
        d.profiles[1].stretch = Some("1280x960-blackbars".to_string());
    });
    a.poll_once();
    rig.script.add(RIOT_PID, 1, "VALORANT.exe");
    a.poll_once();
    assert_eq!(rig.stretch.lock().unwrap().primary_calls, 1);
}

#[test]
fn configs_load_from_the_settings_directory_and_a_bad_file_is_refused() {
    let d = TempDir::new();
    let mut parts = AgentParts::default();
    parts.load_configs(d.path()).unwrap();
    assert!(!parts.dev_config.enabled && !parts.demote_config.enabled);
    std::fs::write(
        d.path().join("devmode.toml"),
        "enabled = true
roots = [\"code.exe\"]
",
    )
    .unwrap();
    std::fs::write(
        d.path().join("demote.toml"),
        "enabled = true
images = [\"OneDrive.exe\"]
",
    )
    .unwrap();
    parts.load_configs(d.path()).unwrap();
    assert!(parts.dev_config.enabled);
    assert_eq!(parts.dev_config.roots, ["code.exe"]);
    assert_eq!(parts.demote_config.images, ["OneDrive.exe"]);
    std::fs::write(
        d.path().join("demote.toml"),
        "images = [\"vgc.exe\"]
",
    )
    .unwrap();
    assert!(parts.load_configs(d.path()).is_err());
    assert_eq!(parts.demote_config.images, ["OneDrive.exe"], "unchanged");
}

#[test]
fn all_day_launchers_and_fortnites_stub_never_arm_a_stretch() {
    let rig = Rig::new();
    let mut a = rig.start();
    a.poll_once();
    for (pid, image) in [
        (310, "EpicGamesLauncher.exe"),
        (311, "RiotClientServices.exe"),
        (312, "RiotClientUx.exe"),
        (313, "FortniteLauncher.exe"),
    ] {
        rig.script.add(pid, 1, image);
        a.poll_once();
    }
    assert_eq!(rig.stretch.lock().unwrap().primary_calls, 0);
    assert_eq!(raw(&a, &mode_key()).unwrap(), NATIVE.to_text());
    assert_eq!(pending(&a), 0);
    assert!(!a.is_stretch_armed(Game::Fortnite) && !a.is_stretch_armed(Game::Valorant));
}

#[test]
fn a_launch_stub_that_stays_running_past_the_timeout_is_disarmed_once() {
    let rig = Rig::new();
    let mut a = rig.start_with(|d| d.parts.stretch_arm_timeout = Duration::ZERO);
    a.poll_once();
    rig.script.add(EPIC_PID, 1, "VALORANT.exe");
    a.poll_once();
    assert!(a.is_stretch_armed(Game::Valorant));
    for _ in 0..3 {
        a.poll_once(); // the stub is still there
    }
    assert!(!a.is_stretch_armed(Game::Valorant));
    assert_eq!(raw(&a, &mode_key()).unwrap(), NATIVE.to_text());
    assert_eq!(rig.stretch.lock().unwrap().primary_calls, 1, "armed once");
}

// ================================================== review round (Part A)

#[test]
fn emergency_revert_reverts_everything_even_when_earlier_steps_panic() {
    let rig = Rig::new();
    rig.script.add(CODE_PID, 1, "Code.exe");
    let mut a = rig.start();
    seed_proc(&mut a, CODE_PID, "Code.exe");
    rig.script.add(VAL_PID, 1, VAL_EXE);
    a.poll_once();
    a.on_foreground(VAL_PID);
    a.preview_vibrance(95).unwrap();
    assert!(pending(&a) >= 3);
    // The caps lift and the preview end both panic.
    rig.dev.lock().unwrap().panic_caps_lift = true;
    rig.driver.lock().unwrap().panic_set = true;
    let r = a.emergency_revert();
    assert!(r.failed.is_empty(), "{r:?}");
    assert_eq!(pending(&a), 0, "{:?}", a.session().journal().pending());
    assert_eq!(rig.level(), 50);
    assert_eq!(val(&a, "b").as_deref(), Some("b0"));
    assert_eq!(raw(&a, &mode_key()).unwrap(), NATIVE.to_text());
    assert_eq!(settings_of(&a, CODE_PID, "Code.exe"), Some(normal()));
    let n = notices(&a);
    assert!(n.contains("blew up"), "{n}");
}

#[test]
fn a_started_game_disarms_a_stretch_armed_for_the_other_game() {
    let rig = Rig::new();
    let mut a = rig.start();
    a.poll_once();
    rig.script.add(EPIC_PID, 1, "VALORANT.exe");
    a.poll_once();
    assert!(a.is_stretch_armed(Game::Valorant));
    assert_ne!(raw(&a, &mode_key()).unwrap(), NATIVE.to_text());
    // The user starts Fortnite instead (the stub never became a game).
    rig.script.add(FN_PID, 1, FN_EXE);
    a.poll_once();
    assert!(!a.is_stretch_armed(Game::Valorant));
    assert_eq!(raw(&a, &mode_key()).unwrap(), NATIVE.to_text());
    assert_eq!(raw(&a, &nv_key()).as_deref(), Some("1"));
    assert_eq!(val(&a, "a").as_deref(), Some("a1"));
    assert!(notices(&a).contains("other game"), "{}", notices(&a));
    stop_game(&rig, &mut a, FN_PID);
    assert_eq!(pending(&a), 0);
}

#[test]
fn a_running_games_own_stretch_is_not_disarmed_by_the_other_game_starting() {
    let rig = Rig::new();
    let mut a = rig.start();
    a.poll_once();
    rig.script.add(EPIC_PID, 1, "VALORANT.exe");
    a.poll_once();
    rig.script.add(VAL_PID, EPIC_PID, VAL_EXE);
    a.poll_once();
    assert!(a.is_stretch_armed(Game::Valorant));
    rig.script.add(FN_PID, 1, FN_EXE);
    a.poll_once();
    assert!(a.is_stretch_armed(Game::Valorant), "Valorant is running");
}

#[test]
fn the_arm_timeout_never_disarms_while_a_game_is_active_or_starting() {
    let rig = Rig::new();
    let mut a = rig.start_with(|d| d.parts.stretch_arm_timeout = Duration::ZERO);
    a.poll_once();
    rig.script.add(EPIC_PID, 1, "VALORANT.exe");
    a.poll_once();
    assert!(a.is_stretch_armed(Game::Valorant));
    // The timeout has long passed, but the game starts in this very poll:
    // Started is handled first, so nothing is disarmed.
    rig.script.add(VAL_PID, EPIC_PID, VAL_EXE);
    let evs = a.poll_once();
    assert_eq!(evs, vec![GameEvent::Started(Game::Valorant)]);
    assert!(a.is_stretch_armed(Game::Valorant));
    for _ in 0..3 {
        a.poll_once();
        assert!(a.is_stretch_armed(Game::Valorant), "a game is active");
    }
    assert_ne!(raw(&a, &mode_key()).unwrap(), NATIVE.to_text());
    stop_game(&rig, &mut a, VAL_PID);
    assert_eq!(raw(&a, &mode_key()).unwrap(), NATIVE.to_text());
    assert_eq!(pending(&a), 0);
}

#[test]
fn plan_switches_go_first_and_later_power_tweaks_target_the_new_scheme() {
    let rig = Rig::new();
    rig.power
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .push(HIGH_PERF.into());
    let mut a = rig.start_with(|d| {
        d.parts.catalogue = Some(CatalogueInputs {
            active_scheme: Some(BALANCED.to_string()),
            ..CatalogueInputs::default()
        });
        // The scheme-dependent tweak is listed BEFORE the switch.
        d.profiles[0].tweak_ids = vec![
            "usb_selective_suspend_off".into(),
            "power_plan_high_performance".into(),
        ];
        d.profiles[0].stretch = None;
    });
    rig.script.add(FN_PID, 1, FN_EXE);
    a.poll_once();
    assert_eq!(
        raw(&a, &StateKey::ActivePowerScheme).as_deref(),
        Some(HIGH_PERF)
    );
    let pend = a.session().journal().pending();
    let usb: Vec<_> = pend
        .iter()
        .filter(|e| e.tweak_id == "usb_selective_suspend_off")
        .collect();
    assert!(!usb.is_empty(), "{}", notices(&a));
    for e in usb {
        assert!(e.key.contains(HIGH_PERF), "{}", e.key);
        assert!(!e.key.contains(BALANCED), "{}", e.key);
    }
    stop_game(&rig, &mut a, FN_PID);
    assert_eq!(pending(&a), 0);
    assert_eq!(
        raw(&a, &StateKey::ActivePowerScheme).as_deref(),
        Some(BALANCED)
    );
}

#[test]
fn the_stretch_is_undone_scaling_first_then_mode() {
    let rig = Rig::new();
    let mut a = rig.start();
    a.poll_once();
    rig.script.add(EPIC_PID, 1, "VALORANT.exe");
    a.poll_once();
    rig.script.add(VAL_PID, EPIC_PID, VAL_EXE);
    a.poll_once();
    stop_game(&rig, &mut a, VAL_PID);
    assert_eq!(
        *rig.log.lock().unwrap(),
        ["mode", "nv", "nv", "mode"],
        "applied mode then scaling, reverted scaling then mode"
    );
}

// ================================================= no double journalling

fn pending_of(a: &Agent<TestSys>, tweak_id: &str) -> usize {
    a.session()
        .journal()
        .pending()
        .iter()
        .filter(|e| e.tweak_id == tweak_id)
        .count()
}

#[test]
fn apply_now_then_game_start_journals_each_tweak_once() {
    let rig = Rig::new();
    let mut a = rig.start();
    let r = a.handle_request(Request::ApplyProfileNow {
        game: Game::Fortnite,
    });
    assert!(matches!(r, Response::Json(_)), "got {r:?}");
    assert_eq!(val(&a, "a").as_deref(), Some("a1"));
    assert_eq!(pending_of(&a, "ta"), 1);

    rig.script.add(FN_PID, 1, FN_EXE);
    a.poll_once();
    assert_eq!(
        pending_of(&a, "ta"),
        1,
        "the game start must not journal an already applied tweak again"
    );

    stop_game(&rig, &mut a, FN_PID);
    assert_eq!(pending_of(&a, "ta"), 0);
    assert_eq!(val(&a, "a").as_deref(), Some("a0"));
}

// ============================================ per-game tweaks stay per game

#[test]
fn another_games_driver_tweak_is_skipped_at_game_start() {
    let rig = Rig::new();
    let mut a = rig.start_with(|deps| {
        deps.specs = vec![
            spec("ta", Cadence::PerSession, vec![(reg("a"), "a1")]),
            spec(
                "nvidia_valorant_low_latency_mode",
                Cadence::PerSession,
                vec![(reg("b"), "b1")],
            ),
        ];
        deps.profiles = vec![profile(
            Game::Fortnite,
            &["nvidia_valorant_low_latency_mode", "ta"],
        )];
    });

    rig.script.add(FN_PID, 1, FN_EXE);
    a.poll_once();

    assert_eq!(
        val(&a, "a").as_deref(),
        Some("a1"),
        "the neutral tweak applies"
    );
    assert_eq!(
        val(&a, "b").as_deref(),
        Some("b0"),
        "Valorant's tweak must not be applied to Fortnite"
    );
    assert_eq!(pending_of(&a, "nvidia_valorant_low_latency_mode"), 0);
    assert_eq!(pending_of(&a, "ta"), 1);
    assert!(
        notices(&a).contains("belongs to valorant"),
        "the skip is explained: {}",
        notices(&a)
    );
}
