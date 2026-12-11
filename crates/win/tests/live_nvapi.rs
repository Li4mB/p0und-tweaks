//! Live NVAPI tests: digital vibrance and NVIDIA driver scaling on the
//! PRIMARY display. Ignored by default and a no-op unless `P0UND_LIVE=1`.
//! Run ONE AT A TIME:
//!
//! ```text
//! P0UND_LIVE=1 cargo test -p p0und-win --test live_nvapi -- --ignored --test-threads=1 --nocapture
//! ```
//!
//! Every change is live only (nothing persisted) and restored. Each test
//! that changes anything arms a safety net BEFORE the first change; on drop
//! (also while unwinding from a failed assertion) it writes the original
//! vibrance level, NVIDIA scaling, display mode and layout back if they
//! differ. A machine without an NVIDIA driver prints SKIP.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use p0und_core::display::{
    aspect_ratio_label, level_to_percent_with_default, DisplayMode, NvScaling,
};
use p0und_core::engine::Engine;
use p0und_core::game::Game;
use p0und_core::journal::{Journal, Scope};
use p0und_core::session::SessionManager;
use p0und_core::state::{StateKey, SystemState};
use p0und_core::tweak::{Cadence, Evidence, Risk, TweakSpec};
use p0und_win::display::{
    current_mode, current_placements, list_modes, placements_equal, primary_device, registry_mode,
    LayoutSnapshot, MonitorPlacement, StretchGuard,
};
use p0und_win::nvapi::{NvConfigApi, NvDisplay, Nvapi, NvapiError, ScalingSnapshot};
use p0und_win::sysstate::WinSystem;

const SETTLE: Duration = Duration::from_secs(2);

fn live() -> bool {
    std::env::var("P0UND_LIVE").as_deref() == Ok("1")
}

static LOCK: Mutex<()> = Mutex::new(());

fn lock() -> MutexGuard<'static, ()> {
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// NVAPI and the primary's NVIDIA display, or None (printed SKIP).
fn setup() -> Option<(Nvapi, NvDisplay)> {
    let nv = match Nvapi::load() {
        Ok(nv) => nv,
        Err(NvapiError::NotSupported(why)) => {
            println!("SKIP: NVAPI not supported here: {why}");
            return None;
        }
        Err(e) => panic!("Nvapi::load: {e}"),
    };
    let dev = primary_device().expect("primary device");
    match nv.display_for_device(&dev) {
        Ok(d) => Some((nv, d)),
        Err(NvapiError::NotFound(why)) => {
            println!("SKIP: the primary {dev} is not on the NVIDIA GPU: {why}");
            None
        }
        Err(e) => panic!("display_for_device({dev}): {e}"),
    }
}

fn vib_key(d: &NvDisplay) -> StateKey {
    StateKey::Vibrance {
        display: d.name.clone(),
    }
}

/// Writes the original vibrance level back on drop if it differs.
struct VibranceNet<'a> {
    nv: &'a Nvapi,
    d: NvDisplay,
    original: i32,
}

impl<'a> VibranceNet<'a> {
    fn arm(nv: &'a Nvapi, d: &NvDisplay) -> VibranceNet<'a> {
        let original = nv.vibrance(d).expect("vibrance").current;
        VibranceNet {
            nv,
            d: d.clone(),
            original,
        }
    }
}

impl Drop for VibranceNet<'_> {
    fn drop(&mut self) {
        let now = self.nv.vibrance(&self.d).map(|i| i.current);
        if now != Ok(self.original) {
            eprintln!(
                "SAFETY NET: vibrance of {} is {now:?}; writing {} back",
                self.d.name, self.original
            );
            let r = self.nv.set_vibrance(&self.d, self.original);
            eprintln!(
                "SAFETY NET: set -> {r:?}; now {:?}",
                self.nv.vibrance(&self.d).map(|i| i.current)
            );
        }
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        static N: AtomicU32 = AtomicU32::new(0);
        let p = std::env::temp_dir().join(format!(
            "p0und-nvapi-live-{}-{}",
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

fn spec(d: &NvDisplay, level: i32) -> TweakSpec {
    TweakSpec {
        id: "test-vibrance",
        title: "live vibrance test",
        risk: Risk::Low,
        evidence: Evidence::Plausible,
        cadence: Cadence::PerSession,
        sets: vec![(vib_key(d), level.to_string())],
        needs_reboot: false,
        source: "test",
        default_enabled: false,
        requires: vec![],
    }
}

/// A level clearly different from `current`: one tenth of the range up
/// (at least 1), or down if already at the top.
fn other_level(min: i32, max: i32, current: i32) -> i32 {
    let step = ((max - min) / 10).max(1);
    if current < max {
        (current + step).min(max)
    } else {
        (current - step).max(min)
    }
}

// ----------------------------------------------------------------- tests

#[test]
#[ignore]
fn a_load_and_map_the_primary() {
    let _l = lock();
    if !live() {
        return;
    }
    let Some((nv, d)) = setup() else {
        return;
    };
    println!(
        "primary: {} -> NVAPI display id {:#010x} (primary {})",
        d.name, d.display_id, d.is_primary
    );
    assert!(d.is_primary);
    println!("extended DVC calls present: {}", nv.has_dvc_ex());
    // Read-only state print (also used after the suite to prove the
    // desktop is as found).
    println!(
        "vibrance: {:?}; mode {:?} (registry {:?}); NV scaling raw {:?}",
        nv.vibrance(&d),
        current_mode(&d.name).map(|m| m.to_text()),
        registry_mode(&d.name).map(|m| m.to_text()),
        nv.scaling_raw(&d)
    );
    let all = nv.displays().expect("displays");
    for x in &all {
        println!(
            "  nvidia display {} id {:#010x}{}",
            x.name,
            x.display_id,
            if x.is_primary { " primary" } else { "" }
        );
    }
    assert!(all.iter().any(|x| x == &d), "primary not in displays()");
    let cfg = nv.get_config().expect("display config");
    println!("display config (id, NV_SCALING): {:?}", cfg.summary());
    // Bad names are refused before any driver call.
    assert!(matches!(
        nv.display_for_device("DISPLAY1"),
        Err(NvapiError::InvalidDevice(_))
    ));
}

#[test]
#[ignore]
fn b_vibrance_read_set_and_restore() {
    let _l = lock();
    if !live() {
        return;
    }
    let Some((nv, d)) = setup() else {
        return;
    };
    let info = nv.vibrance(&d).expect("vibrance");
    println!(
        "RAW VIBRANCE RANGE {}: min {} max {} current {} default {} (current = {}% with the default at 50%)",
        d.name,
        info.min,
        info.max,
        info.current,
        info.default,
        level_to_percent_with_default(info.min, info.max, info.default, info.current)
    );
    let net = VibranceNet::arm(&nv, &d);
    nv.set_vibrance(&d, info.current).expect("set to current");
    assert_eq!(nv.vibrance(&d).unwrap().current, info.current);
    let target = other_level(info.min, info.max, info.current);
    nv.set_vibrance(&d, target).expect("set other level");
    let now = nv.vibrance(&d).unwrap().current;
    println!("set {target}: reads back {now}");
    assert_eq!(now, target);
    // Out of range: refused before the call, nothing changes.
    assert!(matches!(
        nv.set_vibrance(&d, info.max.saturating_add(1)),
        Err(NvapiError::OutOfRange { .. })
    ));
    assert_eq!(nv.vibrance(&d).unwrap().current, target);
    nv.set_vibrance(&d, net.original).expect("restore");
    let back = nv.vibrance(&d).unwrap().current;
    println!("restored: reads back {back}");
    assert_eq!(back, net.original);
}

#[test]
#[ignore]
fn c_vibrance_through_the_journal_revert_and_crash_recovery() {
    let _l = lock();
    if !live() {
        return;
    }
    let Some((nv, d)) = setup() else {
        return;
    };
    let net = VibranceNet::arm(&nv, &d);
    let info = nv.vibrance(&d).expect("vibrance");
    let target = other_level(info.min, info.max, info.current);
    let k = vib_key(&d);
    let game = Scope::Session {
        game: Game::Fortnite,
    };

    // 1. read/write/remove through WinSystem.
    {
        let mut sys = WinSystem::new();
        assert_eq!(sys.read(&k), Ok(Some(net.original.to_string())));
        sys.write(&k, &target.to_string()).expect("write");
        assert_eq!(sys.read(&k), Ok(Some(target.to_string())));
        assert!(sys.write(&k, "lots").is_err());
        assert!(sys.write(&k, &(info.max as i64 + 1).to_string()).is_err());
        assert_eq!(sys.read(&k), Ok(Some(target.to_string())));
        sys.remove(&k).expect("remove");
        assert_eq!(sys.read(&k), Ok(Some(info.default.to_string())));
        println!("WinSystem remove -> default {}", info.default);
        sys.write(&k, &net.original.to_string())
            .expect("write back");
        assert_eq!(nv.vibrance(&d).unwrap().current, net.original);
    }

    // 2. Engine apply + revert_where.
    {
        let dir = TempDir::new();
        let mut sys = WinSystem::new();
        let mut j = Journal::open(dir.path()).expect("journal");
        let ids = Engine::new(&mut sys, &mut j)
            .apply(&spec(&d, target), game)
            .expect("apply");
        assert_eq!(ids.len(), 1);
        assert_eq!(nv.vibrance(&d).unwrap().current, target);
        let entry = j.entry(ids[0]).expect("entry");
        assert_eq!(
            entry.original.as_deref(),
            Some(net.original.to_string().as_str())
        );
        let rep = Engine::new(&mut sys, &mut j).revert_where(|_| true);
        println!("revert: {rep:?}");
        assert_eq!(rep.reverted, 1, "{rep:?}");
        assert!(rep.failed.is_empty(), "{rep:?}");
        assert_eq!(nv.vibrance(&d).unwrap().current, net.original);
    }

    // 3. Simulated crash: apply, drop journal and backend, recover from the
    //    journal file with a fresh SessionManager.
    let dir = TempDir::new();
    {
        let mut sys = WinSystem::new();
        let mut j = Journal::open(dir.path()).expect("journal");
        Engine::new(&mut sys, &mut j)
            .apply(&spec(&d, target), game)
            .expect("apply");
        drop(j);
    }
    assert_eq!(nv.vibrance(&d).unwrap().current, target, "still changed");
    let mut sm = SessionManager::new(
        WinSystem::new(),
        Journal::open(dir.path()).expect("journal"),
        vec![],
    );
    let rep = sm.recover();
    println!("recover: {rep:?}");
    assert_eq!(rep.reverted, 1, "{rep:?}");
    assert!(rep.failed.is_empty(), "{rep:?}");
    assert!(sm.journal().pending().is_empty());
    assert_eq!(nv.vibrance(&d).unwrap().current, net.original);
}

// ---------------------------------------------------------------- scaling

/// Restores the NVIDIA scaling (faithfully, from a full snapshot), the
/// primary's mode and the layout on drop if any differs from the start.
struct ScalingNet<'a> {
    nv: &'a Nvapi,
    d: NvDisplay,
    snapshot: ScalingSnapshot,
    mode: DisplayMode,
    registry: DisplayMode,
    layout: LayoutSnapshot,
}

impl<'a> ScalingNet<'a> {
    fn arm(nv: &'a Nvapi, d: &NvDisplay) -> ScalingNet<'a> {
        let mode = current_mode(&d.name).expect("current mode");
        let registry = registry_mode(&d.name).expect("registry mode");
        assert_eq!(
            mode, registry,
            "primary is not in its registry mode before the test; refusing to start"
        );
        let snapshot = nv.scaling_snapshot(d).expect("scaling snapshot");
        let layout = LayoutSnapshot::capture().expect("layout");
        let raw = snapshot.scaling_raw().unwrap_or(u32::MAX);
        println!(
            "start: {} {} NV scaling raw {raw} ({:?}) | placements {}",
            d.name,
            mode.to_text(),
            NvScaling::from_raw(raw).map(NvScaling::to_text),
            show(layout.placements())
        );
        ScalingNet {
            nv,
            d: d.clone(),
            snapshot,
            mode,
            registry,
            layout,
        }
    }

    fn fix_scaling(&self, when: &str) {
        if self.nv.snapshot_matches(&self.snapshot) != Ok(true) {
            eprintln!(
                "SAFETY NET ({when}): NV scaling state differs (raw now {:?}); restoring the snapshot",
                self.nv.scaling_raw(&self.d)
            );
            let r = self.nv.restore_scaling_snapshot(&self.snapshot);
            eprintln!("SAFETY NET: scaling restore -> {r:?}");
        }
    }
}

impl Drop for ScalingNet<'_> {
    fn drop(&mut self) {
        // Scaling first (rule: before the mode), then the mode, then once
        // more in case the mode restore changed the target details.
        self.fix_scaling("before mode");
        if !wait_for_mode(&self.d.name, self.mode, SETTLE) {
            eprintln!(
                "SAFETY NET: {} is {:?}; writing {} back",
                self.d.name,
                current_mode(&self.d.name).ok(),
                self.mode.to_text()
            );
            let k = StateKey::DisplayMode {
                device: self.d.name.clone(),
            };
            let r = WinSystem::new().write(&k, &self.mode.to_text());
            eprintln!("SAFETY NET: mode write -> {r:?}");
            wait_for_mode(&self.d.name, self.mode, SETTLE);
        }
        self.fix_scaling("after mode");
        let now = wait_for_placements(self.layout.placements(), SETTLE);
        if !placements_equal(&now, self.layout.placements()) {
            eprintln!("SAFETY NET: layout differs ({}); re-applying", show(&now));
            let r = self.layout.restore();
            eprintln!("SAFETY NET: layout restore -> {r:?}");
        }
        let reg = registry_mode(&self.d.name);
        if reg.as_ref().ok() != Some(&self.registry) {
            eprintln!(
                "SAFETY NET: REGISTRY MODE CHANGED to {reg:?} (was {}); needs a manual fix",
                self.registry.to_text()
            );
        }
    }
}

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

/// Same picker as live_display: 1440x1080 at the current refresh if listed,
/// else the first smaller 4:3 / 5:4 mode, else any smaller mode.
fn pick_test_mode(device: &str, current: DisplayMode) -> Option<DisplayMode> {
    let smaller: Vec<DisplayMode> = list_modes(device)
        .expect("list modes")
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

/// Every value the header defines except Default (0, "no change") and
/// Customized (255, "for future use"): 1, 2, 3, 5, 6, 7, 8.
const PROBE: [NvScaling; 7] = [
    NvScaling::GpuScalingToClosest,
    NvScaling::GpuScalingToNative,
    NvScaling::GpuScanoutToNative,
    NvScaling::GpuScalingToAspectScanoutToNative,
    NvScaling::GpuScalingToAspectScanoutToClosest,
    NvScaling::GpuScanoutToClosest,
    NvScaling::GpuIntegerAspectScaling,
];

/// For each probe value: set (echoing timing) -> read back -> restore via
/// the guard -> check the full snapshot is back. Prints a table.
fn probe_table(nv: &Nvapi, d: &NvDisplay, label: &str) {
    let start = nv.scaling_snapshot(d).expect("snapshot");
    println!("PROBE {label}: initial raw {:?}", start.scaling_raw());
    println!("  requested | read_back | matches | restored");
    for s in PROBE {
        match nv.set_scaling(d, s) {
            Ok((g, out)) => {
                g.restore().expect("guard restore");
                let back = nv.snapshot_matches(&start).expect("compare");
                println!(
                    "  {:>9} | {:>9} | {:>7} | {back}   ({} -> {:?})",
                    s.to_raw(),
                    out.read_back_raw,
                    out.matches,
                    s.to_text(),
                    out.read_back.map(NvScaling::to_text)
                );
                assert!(
                    back,
                    "{label}: full snapshot not restored after {}",
                    s.to_text()
                );
            }
            Err(e) => println!("  {:>9} | REFUSED: {e}", s.to_raw()),
        }
    }
}

#[test]
#[ignore]
fn d_driver_scaling_at_a_stretched_mode_is_probed_and_restored() {
    let _l = lock();
    if !live() {
        return;
    }
    let Some((nv, d)) = setup() else {
        return;
    };
    let net = ScalingNet::arm(&nv, &d);
    let Some(test) = pick_test_mode(&d.name, net.mode) else {
        println!("SKIP: no smaller listed mode than {}", net.mode.to_text());
        return;
    };
    println!(
        "test mode: {} ({})",
        test.to_text(),
        aspect_ratio_label(&test)
    );
    let stretch = StretchGuard::apply(&d.name, Some(test), None).expect("stretch guard");
    assert!(
        wait_for_mode(&d.name, test, SETTLE),
        "not switched: {:?}",
        current_mode(&d.name).ok()
    );
    probe_table(&nv, &d, &format!("at {}", test.to_text()));
    assert!(
        wait_for_mode(&d.name, test, SETTLE),
        "the probes changed the mode: {:?}",
        current_mode(&d.name).ok()
    );
    // Scaling guards are all restored; now the mode (order rule).
    stretch.restore().expect("stretch guard restore");
    assert!(
        wait_for_mode(&d.name, net.mode, SETTLE),
        "mode not restored: {:?}",
        current_mode(&d.name).ok()
    );
    let now = wait_for_placements(net.layout.placements(), SETTLE);
    assert!(
        placements_equal(&now, net.layout.placements()),
        "placements differ\n before: {}\n after:  {}",
        show(net.layout.placements()),
        show(&now)
    );
    assert!(
        nv.snapshot_matches(&net.snapshot).expect("compare"),
        "NV scaling state not back: raw {:?}",
        nv.scaling_raw(&d)
    );
    assert_eq!(registry_mode(&d.name).expect("registry"), net.registry);
}

#[test]
#[ignore]
fn e_driver_scaling_probe_at_native() {
    let _l = lock();
    if !live() {
        return;
    }
    let Some((nv, d)) = setup() else {
        return;
    };
    let net = ScalingNet::arm(&nv, &d);
    probe_table(&nv, &d, &format!("at native {}", net.mode.to_text()));
    assert_eq!(current_mode(&d.name).expect("mode"), net.mode);
    assert!(nv.snapshot_matches(&net.snapshot).expect("compare"));
    let now = wait_for_placements(net.layout.placements(), SETTLE);
    assert!(
        placements_equal(&now, net.layout.placements()),
        "{}",
        show(&now)
    );
}

fn nvs_spec(d: &NvDisplay, s: NvScaling) -> TweakSpec {
    TweakSpec {
        id: "test-nv-scaling",
        title: "live NVIDIA scaling test",
        risk: Risk::Low,
        evidence: Evidence::Plausible,
        cadence: Cadence::PerSession,
        sets: vec![(
            StateKey::NvScaling {
                device: d.name.clone(),
            },
            s.to_raw().to_string(),
        )],
        needs_reboot: false,
        source: "test",
        default_enabled: false,
        requires: vec![],
    }
}

/// `StateKey::NvScaling` through the journal at native: apply, read back,
/// revert; then a simulated crash and `SessionManager::recover`.
#[test]
#[ignore]
fn f_nv_scaling_through_the_journal_revert_and_crash_recovery() {
    let _l = lock();
    if !live() {
        return;
    }
    let Some((nv, d)) = setup() else {
        return;
    };
    let net = ScalingNet::arm(&nv, &d);
    let k = StateKey::NvScaling {
        device: d.name.clone(),
    };
    let original = nv.scaling_raw(&d).expect("scaling");
    // A value in the other read-back group than the current one.
    let target = if original == 3 {
        NvScaling::GpuScanoutToClosest
    } else {
        NvScaling::GpuScalingToNative
    };
    let game = Scope::Session {
        game: Game::Fortnite,
    };
    {
        let dir = TempDir::new();
        let mut sys = WinSystem::new();
        assert_eq!(sys.read(&k), Ok(Some(original.to_string())));
        assert!(sys.write(&k, "4").is_err(), "undefined value refused");
        assert!(sys.remove(&k).is_err(), "remove unsupported");
        let mut j = Journal::open(dir.path()).expect("journal");
        let ids = Engine::new(&mut sys, &mut j)
            .apply(&nvs_spec(&d, target), game)
            .expect("apply");
        let now = nv.scaling_raw(&d).expect("scaling");
        println!(
            "journal: original {original}, wrote {} ({}), driver reads back {now}",
            target.to_raw(),
            target.to_text()
        );
        assert_ne!(now, original, "the write had no visible effect");
        assert_eq!(
            j.entry(ids[0]).expect("entry").original.as_deref(),
            Some(original.to_string().as_str())
        );
        let rep = Engine::new(&mut sys, &mut j).revert_where(|_| true);
        println!("revert: {rep:?}");
        assert_eq!(rep.reverted, 1, "{rep:?}");
        assert_eq!(nv.scaling_raw(&d).expect("scaling"), original);
    }
    let dir = TempDir::new();
    {
        let mut sys = WinSystem::new();
        let mut j = Journal::open(dir.path()).expect("journal");
        Engine::new(&mut sys, &mut j)
            .apply(&nvs_spec(&d, target), game)
            .expect("apply");
        drop(j);
    }
    assert_ne!(
        nv.scaling_raw(&d).expect("scaling"),
        original,
        "still changed"
    );
    let mut sm = SessionManager::new(
        WinSystem::new(),
        Journal::open(dir.path()).expect("journal"),
        vec![],
    );
    let rep = sm.recover();
    println!("recover: {rep:?}");
    assert_eq!(rep.reverted, 1, "{rep:?}");
    assert!(rep.failed.is_empty(), "{rep:?}");
    assert_eq!(nv.scaling_raw(&d).expect("scaling"), original);
    println!(
        "full snapshot back after the journal restores: {:?}",
        nv.snapshot_matches(&net.snapshot)
    );
}
