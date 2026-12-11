//! Live display tests. Ignored by default and a no-op unless `P0UND_LIVE=1`.
//! Run ONE AT A TIME:
//!
//! ```text
//! P0UND_LIVE=1 cargo test -p p0und-win --test live_display -- --ignored --test-threads=1
//! ```
//!
//! They switch the PRIMARY monitor to a smaller listed mode temporarily and
//! back, so every monitor may flicker briefly. Nothing is persisted (no
//! registry-updating mode change, no CCD database save). Every test that
//! changes anything holds a [`SafetyNet`] armed BEFORE the first change: on
//! drop, also while unwinding from a failed assertion, it writes the
//! original mode text back through `WinSystem` and, if any monitor is still
//! out of place, re-applies the layout captured at the start.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use p0und_core::display::{aspect_ratio_label, DisplayMode, Scaling};
use p0und_core::engine::Engine;
use p0und_core::game::Game;
use p0und_core::journal::{Journal, Scope};
use p0und_core::session::SessionManager;
use p0und_core::state::{StateKey, SysError, SystemState};
use p0und_core::tweak::{Cadence, Evidence, Risk, TweakSpec};
use p0und_win::display::{
    current_mode, current_placements, current_scaling, current_scaling_raw, display_error,
    list_modes, placements_equal, primary_device, registry_mode, set_scaling, set_temporary_mode,
    DisplayError, LayoutSnapshot, MonitorPlacement, StretchGuard,
};
use p0und_win::sysstate::WinSystem;

/// The user's primary gaming monitor (Dell SE2725HG) at native.
const NATIVE: DisplayMode = DisplayMode {
    w: 1920,
    h: 1080,
    hz: 200,
};

const SETTLE: Duration = Duration::from_secs(2);
const SAFETY_SETTLE: Duration = Duration::from_secs(4);

fn live() -> bool {
    std::env::var("P0UND_LIVE").as_deref() == Ok("1")
}

/// Serialises the tests even if `--test-threads=1` is forgotten.
static LOCK: Mutex<()> = Mutex::new(());

fn lock() -> MutexGuard<'static, ()> {
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

fn key(device: &str) -> StateKey {
    StateKey::DisplayMode {
        device: device.to_string(),
    }
}

/// Poll until `device` shows `m` (true) or `limit` passes (false).
fn wait_for_mode(device: &str, m: DisplayMode, limit: Duration) -> bool {
    let end = Instant::now() + limit;
    loop {
        if current_mode(device).ok() == Some(m) {
            return true;
        }
        if Instant::now() >= end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Poll until the placements equal `want`; returns the last ones read.
fn wait_for_placements(want: &[MonitorPlacement], limit: Duration) -> Vec<MonitorPlacement> {
    let end = Instant::now() + limit;
    loop {
        let now = current_placements().unwrap_or_default();
        if placements_equal(&now, want) || Instant::now() >= end {
            return now;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn show(ps: &[MonitorPlacement]) -> String {
    ps.iter()
        .map(|p| {
            format!(
                "{} {}x{}@{} at ({},{}){}",
                p.device,
                p.w,
                p.h,
                p.hz,
                p.x,
                p.y,
                if p.primary { " primary" } else { "" }
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// Restores the primary's original mode (via `WinSystem`, as the journal
/// would) and the whole starting layout on drop, also during a panic.
struct SafetyNet {
    device: String,
    original: DisplayMode,
    scaling: i32,
    layout: LayoutSnapshot,
}

impl SafetyNet {
    /// Refuses (panics before any change) unless the primary is in its
    /// registry mode, so a test never starts from an already-switched state.
    fn arm() -> SafetyNet {
        let device = primary_device().expect("primary device");
        let original = current_mode(&device).expect("current mode");
        let reg = registry_mode(&device).expect("registry mode");
        assert_eq!(
            original, reg,
            "primary {device} is not in its registry mode before the test; refusing to start"
        );
        let scaling = current_scaling_raw(&device).expect("current scaling");
        let layout = LayoutSnapshot::capture().expect("capture layout");
        println!(
            "start: {device} {} scaling raw {scaling} | placements: {}",
            original.to_text(),
            show(layout.placements())
        );
        SafetyNet {
            device,
            original,
            scaling,
            layout,
        }
    }

    fn placements(&self) -> Vec<MonitorPlacement> {
        self.layout.placements().to_vec()
    }
}

impl Drop for SafetyNet {
    fn drop(&mut self) {
        if !wait_for_mode(&self.device, self.original, SAFETY_SETTLE) {
            eprintln!(
                "SAFETY NET: {} is {:?}; writing {} back",
                self.device,
                current_mode(&self.device).ok(),
                self.original.to_text()
            );
            let r = WinSystem::new().write(&key(&self.device), &self.original.to_text());
            eprintln!("SAFETY NET: write -> {r:?}");
            wait_for_mode(&self.device, self.original, SAFETY_SETTLE);
        }
        let now = wait_for_placements(self.layout.placements(), SAFETY_SETTLE);
        let scaling = current_scaling_raw(&self.device).ok();
        if !placements_equal(&now, self.layout.placements()) || scaling != Some(self.scaling) {
            eprintln!(
                "SAFETY NET: layout differs ({}; scaling raw {scaling:?}, want {}); re-applying the snapshot",
                show(&now),
                self.scaling
            );
            let r = self.layout.restore();
            eprintln!("SAFETY NET: layout restore -> {r:?}");
            let now = wait_for_placements(self.layout.placements(), SAFETY_SETTLE);
            eprintln!("SAFETY NET: placements now {}", show(&now));
        }
    }
}

/// The test mode: 1440x1080 at the current refresh if listed (the stretched
/// mode this feature exists for); else the first listed mode that is not
/// the current one, no larger than it, with aspect 4:3 or 5:4; else any
/// such smaller mode.
fn pick_test_mode(device: &str, current: DisplayMode) -> Option<DisplayMode> {
    let modes = list_modes(device).expect("list modes");
    let smaller: Vec<DisplayMode> = modes
        .into_iter()
        .filter(|m| *m != current && m.w <= current.w && m.h <= current.h)
        .collect();
    let preferred = DisplayMode {
        w: 1440,
        h: 1080,
        hz: current.hz,
    };
    if smaller.contains(&preferred) {
        return Some(preferred);
    }
    smaller
        .iter()
        .find(|m| matches!(aspect_ratio_label(m), "4:3" | "5:4"))
        .or_else(|| smaller.first())
        .copied()
}

fn test_mode_or_skip(net: &SafetyNet) -> Option<DisplayMode> {
    let m = pick_test_mode(&net.device, net.original);
    match m {
        Some(m) => println!("test mode: {} ({})", m.to_text(), aspect_ratio_label(&m)),
        None => println!(
            "SKIP: no smaller listed mode than {}",
            net.original.to_text()
        ),
    }
    m
}

/// After a restore: the primary is back at the original and every monitor
/// is where it was.
fn assert_back(net: &SafetyNet, what: &str) {
    assert!(
        wait_for_mode(&net.device, net.original, SETTLE),
        "{what}: primary is {:?}, want {}",
        current_mode(&net.device).ok(),
        net.original.to_text()
    );
    let want = net.placements();
    let now = wait_for_placements(&want, SETTLE);
    assert!(
        placements_equal(&now, &want),
        "{what}: placements differ\n before: {}\n after:  {}",
        show(&want),
        show(&now)
    );
    let fresh = LayoutSnapshot::capture().expect("capture");
    assert!(placements_equal(fresh.placements(), &want), "{what}");
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        static N: AtomicU32 = AtomicU32::new(0);
        let p = std::env::temp_dir().join(format!(
            "p0und-display-live-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).expect("create temp dir");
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

fn spec(device: &str, m: DisplayMode) -> TweakSpec {
    TweakSpec {
        id: "test-display-mode",
        title: "live display test",
        risk: Risk::Low,
        evidence: Evidence::Plausible,
        cadence: Cadence::PerSession,
        sets: vec![(key(device), m.to_text())],
        needs_reboot: false,
        source: "test",
        default_enabled: false,
        requires: vec![],
    }
}

// ----------------------------------------------------------------- tests

#[test]
#[ignore]
fn a_primary_lists_native_and_current_is_listed() {
    let _l = lock();
    if !live() {
        return;
    }
    let dev = primary_device().expect("primary device");
    let modes = list_modes(&dev).expect("list modes");
    let cur = current_mode(&dev).expect("current mode");
    println!(
        "primary: {dev}; current {}; registry {:?}",
        cur.to_text(),
        registry_mode(&dev).map(|m| m.to_text())
    );
    println!(
        "placements: {}",
        show(&current_placements().expect("placements"))
    );
    println!(
        "scaling: {:?} (raw {:?})",
        current_scaling(&dev),
        current_scaling_raw(&dev)
    );
    let listed: Vec<String> = modes.iter().map(DisplayMode::to_text).collect();
    println!("{} listed modes: {}", listed.len(), listed.join(" "));
    assert!(
        modes.contains(&NATIVE),
        "{} is not listed for the primary {dev}; listed: {}",
        NATIVE.to_text(),
        listed.join(" ")
    );
    assert!(
        modes.contains(&cur),
        "current {} is not listed",
        cur.to_text()
    );
    // WinSystem reads the same text.
    assert_eq!(WinSystem::new().read(&key(&dev)), Ok(Some(cur.to_text())));
}

#[test]
#[ignore]
fn b_switch_and_restore_five_times_keeps_every_monitor_in_place() {
    let _l = lock();
    if !live() {
        return;
    }
    let net = SafetyNet::arm();
    let Some(test) = test_mode_or_skip(&net) else {
        return;
    };
    for round in 1..=5 {
        let a = LayoutSnapshot::capture().expect("capture A");
        let g = set_temporary_mode(&net.device, test).expect("set temporary mode");
        assert_eq!(g.original(), net.original);
        assert!(
            wait_for_mode(&net.device, test, SETTLE),
            "round {round}: primary is {:?}, want {}",
            current_mode(&net.device).ok(),
            test.to_text()
        );
        println!(
            "round {round}: switched; placements {}",
            show(&current_placements().unwrap_or_default())
        );
        g.restore().expect("restore");
        assert_back(&net, &format!("round {round}"));
        assert!(placements_equal(
            &current_placements().expect("placements"),
            a.placements()
        ));
        println!("round {round}: restored");
    }
}

#[test]
#[ignore]
fn c_dropped_guard_restores() {
    let _l = lock();
    if !live() {
        return;
    }
    let net = SafetyNet::arm();
    let Some(test) = test_mode_or_skip(&net) else {
        return;
    };
    {
        let _g = set_temporary_mode(&net.device, test).expect("set temporary mode");
        assert!(wait_for_mode(&net.device, test, SETTLE), "not switched");
        // _g dropped here without restore()
    }
    assert_back(&net, "after drop");
}

#[test]
#[ignore]
fn d_unlisted_mode_is_refused_without_any_change() {
    let _l = lock();
    if !live() {
        return;
    }
    let net = SafetyNet::arm();
    let bogus = DisplayMode {
        w: 1234,
        h: 567,
        hz: 77,
    };
    assert!(!list_modes(&net.device).expect("list").contains(&bogus));
    let e = set_temporary_mode(&net.device, bogus).expect_err("must refuse");
    assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
    assert_eq!(display_error(&e), Some(&DisplayError::NotListed(bogus)));
    let r = WinSystem::new().write(&key(&net.device), &bogus.to_text());
    assert!(matches!(r, Err(SysError::Unsupported(_))), "{r:?}");
    assert_eq!(current_mode(&net.device).expect("current"), net.original);
    assert!(placements_equal(
        &current_placements().expect("placements"),
        &net.placements()
    ));
}

#[test]
#[ignore]
fn e_scaling_set_and_restored() {
    let _l = lock();
    if !live() {
        return;
    }
    let net = SafetyNet::arm();
    let before = current_scaling_raw(&net.device).expect("current scaling");
    let target = if before == 4 {
        Scaling::Stretched
    } else {
        Scaling::AspectCentered
    };
    println!(
        "scaling before: raw {before} ({:?}); setting {}",
        current_scaling(&net.device),
        target.to_text()
    );
    match set_scaling(&net.device, target) {
        Err(e) => {
            println!("SKIP: the driver refused a scaling change: {e}");
        }
        Ok(g) => {
            assert_eq!(g.previous_raw(), before);
            let now = current_scaling(&net.device).expect("scaling");
            if now == Some(target) {
                println!("scaling now {}", target.to_text());
            } else {
                println!(
                    "SKIP verification: Windows accepted but reports {now:?} (raw {:?})",
                    current_scaling_raw(&net.device)
                );
            }
            drop(g);
            let after = current_scaling_raw(&net.device).expect("scaling");
            println!("scaling after drop: raw {after}");
            assert_eq!(after, before, "scaling not restored");
        }
    }
    assert_eq!(current_mode(&net.device).expect("current"), net.original);
    let now = wait_for_placements(&net.placements(), SETTLE);
    assert!(placements_equal(&now, &net.placements()), "{}", show(&now));
}

#[test]
#[ignore]
/// The "crash" in step 3 drops the journal and backend but keeps THIS
/// process alive (a real crash ends the process, and Windows then restores
/// a temporary mode by itself, see `g_`). It proves the journal alone can
/// restore a mode that is still active.
fn f_journal_apply_revert_remove_and_recover_from_dropped_journal_in_process() {
    let _l = lock();
    if !live() {
        return;
    }
    let net = SafetyNet::arm();
    let Some(test) = test_mode_or_skip(&net) else {
        return;
    };
    let k = key(&net.device);
    let game = Scope::Session {
        game: Game::Fortnite,
    };

    // 1. apply + revert_where through the engine.
    {
        let d = TempDir::new();
        let mut sys = WinSystem::new();
        let mut j = Journal::open(d.path()).expect("journal");
        assert_eq!(sys.read(&k), Ok(Some(net.original.to_text())));
        let ids = Engine::new(&mut sys, &mut j)
            .apply(&spec(&net.device, test), game)
            .expect("apply");
        assert_eq!(ids.len(), 1);
        assert!(
            wait_for_mode(&net.device, test, SETTLE),
            "apply did not switch"
        );
        assert_eq!(sys.read(&k), Ok(Some(test.to_text())));
        let entry = j.entry(ids[0]).expect("entry");
        assert_eq!(
            entry.original.as_deref(),
            Some(net.original.to_text().as_str())
        );
        let rep = Engine::new(&mut sys, &mut j).revert_where(|_| true);
        println!("revert: {rep:?}");
        assert_eq!(rep.reverted, 1, "{rep:?}");
        assert!(rep.failed.is_empty(), "{rep:?}");
        assert_back(&net, "engine revert");
    }

    // 2. remove() resets to the registry mode.
    {
        let mut sys = WinSystem::new();
        sys.write(&k, &test.to_text()).expect("write");
        assert!(
            wait_for_mode(&net.device, test, SETTLE),
            "write did not switch"
        );
        sys.remove(&k).expect("remove");
        assert_back(&net, "remove");
    }

    // 3. simulated crash, same process: apply, drop journal + backend,
    //    recover from the journal file.
    let d = TempDir::new();
    {
        let mut sys = WinSystem::new();
        let mut j = Journal::open(d.path()).expect("journal");
        Engine::new(&mut sys, &mut j)
            .apply(&spec(&net.device, test), game)
            .expect("apply");
        assert!(
            wait_for_mode(&net.device, test, SETTLE),
            "apply did not switch"
        );
        drop(j);
        let _ = sys; // the backend holds no state
    }
    assert_eq!(
        current_mode(&net.device).expect("current"),
        test,
        "still switched after dropping the journal (process alive)"
    );
    let mut sm = SessionManager::new(
        WinSystem::new(),
        Journal::open(d.path()).expect("journal"),
        vec![],
    );
    let rep = sm.recover();
    println!("recover: {rep:?}");
    assert_eq!(rep.reverted, 1, "{rep:?}");
    assert!(rep.failed.is_empty(), "{rep:?}");
    assert!(sm.journal().pending().is_empty());
    assert_back(&net, "crash recovery");
}

/// Helper for `g_`: run as a CHILD process only (env
/// `P0UND_DISPLAY_HELPER=1`). Sets the mode through `WinSystem` (no guard)
/// and exits without restoring. A no-op in a normal run.
#[test]
#[ignore]
fn helper_child_sets_mode_and_exits() {
    if !live() || std::env::var("P0UND_DISPLAY_HELPER").as_deref() != Ok("1") {
        return;
    }
    let dev = primary_device().expect("primary");
    let text = std::env::var("P0UND_DISPLAY_HELPER_MODE").expect("mode");
    WinSystem::new()
        .write(&key(&dev), &text)
        .expect("child write");
    let m = DisplayMode::from_text(&text).expect("mode text");
    let switched = wait_for_mode(&dev, m, SETTLE);
    println!("child: set {text} (switched: {switched}) and exiting without restore");
}

/// Observation for Task 24 (no assertion on the outcome): when the process
/// that made the temporary change exits without restoring, does Windows
/// put the registry mode back by itself? The safety net restores either way.
#[test]
#[ignore]
fn g_observe_mode_after_the_owning_process_exits() {
    let _l = lock();
    if !live() {
        return;
    }
    let net = SafetyNet::arm();
    let Some(test) = test_mode_or_skip(&net) else {
        return;
    };
    let exe = std::env::current_exe().expect("current exe");
    let out = Command::new(exe)
        .args([
            "--ignored",
            "--exact",
            "helper_child_sets_mode_and_exits",
            "--test-threads=1",
            "--nocapture",
        ])
        .env("P0UND_LIVE", "1")
        .env("P0UND_DISPLAY_HELPER", "1")
        .env("P0UND_DISPLAY_HELPER_MODE", test.to_text())
        .output()
        .expect("run child");
    println!(
        "child exit {:?}: {}",
        out.status,
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| l.contains("child:"))
            .collect::<Vec<_>>()
            .join(" ")
    );
    if !String::from_utf8_lossy(&out.stdout).contains("(switched: true)") {
        println!("SKIP observation: the child did not switch the mode");
        return;
    }
    let restored = wait_for_mode(&net.device, net.original, Duration::from_secs(3));
    println!(
        "OBSERVATION: 3 s after the owning process exited the primary is {:?} ({})",
        current_mode(&net.device).ok().map(|m| m.to_text()),
        if restored {
            "Windows restored the registry mode by itself"
        } else {
            "the temporary mode outlived its process"
        }
    );
    // The safety net writes the original back if needed.
}

/// `StretchGuard`: mode AND scaling changed together and restored as one
/// unit from ONE snapshot. Tries `Stretched` then `AspectCentered` at the
/// test mode and prints what Windows reports (open Task 24 question).
#[test]
#[ignore]
fn h_stretch_guard_restores_mode_scaling_and_layout_together() {
    let _l = lock();
    if !live() {
        return;
    }
    let net = SafetyNet::arm();
    let Some(test) = test_mode_or_skip(&net) else {
        return;
    };
    for s in [Scaling::Stretched, Scaling::AspectCentered] {
        println!("stretch: {} + {}", test.to_text(), s.to_text());
        match StretchGuard::apply(&net.device, Some(test), Some(s)) {
            Ok(g) => {
                assert!(g.is_armed());
                assert!(
                    wait_for_mode(&net.device, test, SETTLE),
                    "not switched: {:?}",
                    current_mode(&net.device).ok()
                );
                let now = current_scaling(&net.device);
                let raw = current_scaling_raw(&net.device);
                println!(
                    "AT TEST MODE {}: asked {}, current_scaling reports {now:?} (raw {raw:?}); placements {}",
                    test.to_text(),
                    s.to_text(),
                    show(&current_placements().unwrap_or_default())
                );
                if now.as_ref().ok() != Some(&Some(s)) {
                    println!(
                        "SKIP scaling check: Windows reports {now:?} after asking {}",
                        s.to_text()
                    );
                }
                drop(g);
            }
            Err(e) => match display_error(&e) {
                Some(DisplayError::ScalingRejected(code)) => {
                    println!(
                        "SKIP: scaling {} rejected by validation (result {code})",
                        s.to_text()
                    );
                }
                _ => panic!("StretchGuard::apply failed: {e}"),
            },
        }
        assert_back(&net, &format!("stretch guard {}", s.to_text()));
        assert_eq!(
            current_scaling_raw(&net.device).expect("scaling"),
            net.scaling,
            "scaling not restored after {}",
            s.to_text()
        );
    }
    // Mode only, explicit restore.
    let g = StretchGuard::apply(&net.device, Some(test), None).expect("mode only");
    assert!(wait_for_mode(&net.device, test, SETTLE));
    g.restore().expect("restore");
    assert_back(&net, "stretch guard mode only");
    // Unlisted: refused before anything changes.
    let bogus = DisplayMode {
        w: 1234,
        h: 567,
        hz: 77,
    };
    let e = StretchGuard::apply(&net.device, Some(bogus), Some(Scaling::Stretched))
        .expect_err("unlisted");
    assert_eq!(display_error(&e), Some(&DisplayError::NotListed(bogus)));
    assert_eq!(current_mode(&net.device).expect("current"), net.original);
}
