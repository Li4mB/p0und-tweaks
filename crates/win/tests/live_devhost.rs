//! Live tests for the Windows dev host and the `ProcSettings` backend, end
//! to end with the real controller, engine, journal and `WinSystem`.
//! Ignored by default and a no-op unless `P0UND_LIVE=1`.
//!
//! They act ONLY on throwaway `ping` children spawned here: the process list
//! handed to the controller is built from those children alone (never from
//! a snapshot of the machine), and caps go only on the anonymous job the
//! host creates. The journal lives in a temp directory. A guard kills and
//! reaps the children at the end of every test, even when an assertion
//! fails.

use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use p0und_core::devctl::{DevController, DevEvent, DEV_TWEAK_ID};
use p0und_core::devmode::{DevLimits, DevModeConfig, PriorityClass, ProcInfo};
use p0und_core::engine::Engine;
use p0und_core::game::Game;
use p0und_core::journal::{Journal, Scope};
use p0und_core::procsettings::{ProcKey, ProcSettings};
use p0und_core::session::SessionManager;
use p0und_core::state::{SysError, SystemState};
use p0und_win::devhost::WinDevHost;
use p0und_win::procstate::{stale_demotes, stale_writes};
use p0und_win::sysstate::WinSystem;

use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Threading::{
    GetPriorityClass, GetProcessAffinityMask, BELOW_NORMAL_PRIORITY_CLASS, NORMAL_PRIORITY_CLASS,
};

fn live() -> bool {
    std::env::var("P0UND_LIVE").as_deref() == Ok("1")
}

/// Serialises the live tests (the stale-write counter is process-wide).
static LOCK: Mutex<()> = Mutex::new(());

const GAME: Game = Game::Fortnite;

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        static N: AtomicU32 = AtomicU32::new(0);
        let p = std::env::temp_dir().join(format!(
            "p0und-devhost-live-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&p);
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

fn system32(exe: &str) -> PathBuf {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    PathBuf::from(root).join("System32").join(exe)
}

/// Throwaway `ping` children; killed and reaped on drop.
struct Kids(Vec<Child>);

impl Kids {
    fn ping(n: usize) -> Kids {
        let kids = Kids(
            (0..n)
                .map(|_| {
                    Command::new(system32("PING.EXE"))
                        .args(["-n", "60", "127.0.0.1"])
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .spawn()
                        .expect("spawn ping")
                })
                .collect(),
        );
        std::thread::sleep(Duration::from_millis(200));
        kids
    }

    /// The process list for the controller: ONLY these children, with their
    /// real pids, our pid as parent, image "ping.exe".
    fn procs(&self) -> Vec<ProcInfo> {
        self.0
            .iter()
            .map(|c| ProcInfo {
                pid: c.id(),
                ppid: std::process::id(),
                image: "ping.exe".into(),
            })
            .collect()
    }

    /// The child's own handle (from process creation), for read-back only.
    fn handle(&self, i: usize) -> HANDLE {
        HANDLE(self.0[i].as_raw_handle())
    }

    fn class(&self, i: usize) -> u32 {
        unsafe { GetPriorityClass(self.handle(i)) }
    }

    fn affinity(&self, i: usize) -> u64 {
        let (mut p, mut s) = (0usize, 0usize);
        unsafe { GetProcessAffinityMask(self.handle(i), &mut p, &mut s) }.unwrap();
        p as u64
    }

    /// Kill and reap every child; true if all have exited afterwards.
    fn kill_all(&mut self) -> bool {
        for c in &mut self.0 {
            let _ = c.kill();
            let _ = c.wait();
        }
        self.0
            .iter_mut()
            .all(|c| matches!(c.try_wait(), Ok(Some(_))))
    }
}

impl Drop for Kids {
    fn drop(&mut self) {
        self.kill_all();
    }
}

fn limits(cpu: Option<u8>) -> DevLimits {
    DevLimits {
        affinity_mask: 0x1,
        priority: PriorityClass::BelowNormal,
        cpu_cap_percent: cpu,
        net_cap_bytes_per_sec: None,
        io_priority_low: true,
        memory_priority_low: true,
    }
}

fn cfg(cpu: Option<u8>) -> DevModeConfig {
    DevModeConfig {
        roots: vec![],
        extra_images: vec!["ping.exe".into()],
        limits: limits(cpu),
        enabled: true,
        ..DevModeConfig::default()
    }
}

/// Settings of a key read through `WinSystem` (the verified path).
fn settings(sys: &WinSystem, k: &ProcKey) -> ProcSettings {
    let text = sys.read(&k.state_key()).unwrap().unwrap();
    ProcSettings::from_text(&text).unwrap()
}

/// The keys the controller journalled, by pid.
fn journalled_keys(j: &Journal) -> Vec<ProcKey> {
    j.pending()
        .into_iter()
        .filter(|e| e.tweak_id == DEV_TWEAK_ID)
        .filter_map(|e| {
            p0und_core::state::StateKey::from_text(&e.key).and_then(|k| ProcKey::from_state_key(&k))
        })
        .collect()
}

#[test]
#[ignore]
fn confine_then_crash_and_recover_restores_the_originals() {
    if !live() {
        return;
    }
    let _l = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut kids = Kids::ping(2);
    let procs = kids.procs();
    let own = std::process::id();
    let d = TempDir::new();

    let originals: Vec<(u32, u64)> = (0..2).map(|i| (kids.class(i), kids.affinity(i))).collect();
    println!("live originals (class, affinity): {originals:?}");
    assert!(originals.iter().all(|(c, _)| *c == NORMAL_PRIORITY_CLASS.0));

    // (1) Game starts: the children are confined.
    let mut sys = WinSystem::new();
    let mut journal = Journal::open(d.path()).unwrap();
    let mut ctl = DevController::new(WinDevHost::new());
    {
        let mut engine = Engine::new(&mut sys, &mut journal);
        let r = ctl.on_game_started(&mut engine, GAME, &procs, &cfg(None), own);
        println!("live start report: {r:?}");
        assert_eq!(r.confined, 2, "{r:?}");
        assert_eq!(r.identified, 2);
        assert!(r.skipped.is_empty(), "{r:?}");
    }
    for i in 0..2 {
        assert_eq!(kids.class(i), BELOW_NORMAL_PRIORITY_CLASS.0, "child {i}");
        assert_eq!(kids.affinity(i), 0x1, "child {i}");
    }
    let keys = journalled_keys(&journal);
    assert_eq!(keys.len(), 2);
    let mut original_settings = Vec::new();
    for k in &keys {
        let now = settings(&sys, k);
        println!("live confined {}: {now:?}", k.pid);
        assert_eq!(now.io_priority, Some(1));
        assert_eq!(now.memory_priority, Some(2));
        let entry = journal
            .pending()
            .into_iter()
            .find(|e| e.key == k.state_key().to_text())
            .unwrap();
        assert!(matches!(entry.scope, Scope::Session { game: GAME }));
        let orig = ProcSettings::from_text(entry.original.as_deref().unwrap()).unwrap();
        original_settings.push((k.clone(), orig));
    }
    // A tick with nothing new does no host work at all.
    {
        let mut engine = Engine::new(&mut sys, &mut journal);
        let r = ctl.on_tick(&mut engine, &procs, &cfg(None), own);
        assert_eq!((r.confined, r.identified), (0, 0), "{r:?}");
    }

    // (2) Simulated crash: controller, engine and journal handles go away
    // without a stop.
    drop(ctl);
    drop(journal);
    let _ = sys; // the system backend holds no state
    for i in 0..2 {
        assert_eq!(
            kids.class(i),
            BELOW_NORMAL_PRIORITY_CLASS.0,
            "still demoted"
        );
    }

    let mut sm = SessionManager::new(WinSystem::new(), Journal::open(d.path()).unwrap(), vec![]);
    let rep = sm.recover();
    println!("live recover: {rep:?}");
    assert_eq!(rep.reverted, 2, "{rep:?}");
    assert!(rep.failed.is_empty(), "{rep:?}");
    assert!(sm.journal().pending().is_empty());
    for (i, (class, affinity)) in originals.iter().enumerate() {
        assert_eq!(kids.class(i), *class, "child {i} class restored");
        assert_eq!(kids.affinity(i), *affinity, "child {i} affinity restored");
    }
    for (k, orig) in &original_settings {
        let back = settings(sm.sys(), k);
        println!("live restored {}: {back:?}", k.pid);
        assert_eq!(&back, orig);
    }

    // (5) The guard kills the children.
    assert!(kids.kill_all(), "children must be gone");
}

#[test]
#[ignore]
fn recorded_key_with_another_creation_time_is_a_no_op() {
    if !live() {
        return;
    }
    let _l = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut kids = Kids::ping(1);
    let pid = kids.0[0].id();
    let d = TempDir::new();
    let mut sys = WinSystem::new();

    // The real key, from the host (cheap identify).
    let mut ctl = DevController::new(WinDevHost::new());
    let real = p0und_core::devctl::DevHost::identify(ctl.host_mut(), &kids.procs()[0]).unwrap();
    let before = settings(&sys, &real);
    let stale = ProcKey {
        created: real.created + 1,
        ..real.clone()
    };
    // Reading the stale key: NotFound (never Ok(None)).
    assert!(matches!(
        sys.read(&stale.state_key()),
        Err(SysError::NotFound(_))
    ));

    // Journal a demotion under the stale key: the write is a no-op.
    let demoted = ProcSettings {
        priority_class: BELOW_NORMAL_PRIORITY_CLASS.0,
        affinity: 0x1,
        io_priority: Some(1),
        memory_priority: Some(2),
    };
    let n0 = stale_writes();
    {
        let mut journal = Journal::open(d.path()).unwrap();
        let mut engine = Engine::new(&mut sys, &mut journal);
        engine
            .apply_value(
                DEV_TWEAK_ID,
                Scope::Session { game: GAME },
                &stale.state_key(),
                &demoted.to_text(),
                Some(Some(before.to_text())),
            )
            .unwrap();
    }
    assert_eq!(stale_writes(), n0 + 1);
    assert_eq!(settings(&sys, &real), before, "untouched by the apply");
    assert_eq!(kids.class(0), NORMAL_PRIORITY_CLASS.0);

    // Recovery: the restore under the stale key is a successful no-op too,
    // the live process is untouched, and the entry does not stay pending.
    let mut sm = SessionManager::new(WinSystem::new(), Journal::open(d.path()).unwrap(), vec![]);
    let rep = sm.recover();
    println!(
        "live stale recover: {rep:?}, stale writes {n0} -> {}",
        stale_writes()
    );
    assert_eq!(rep.reverted, 1, "{rep:?}");
    assert!(rep.failed.is_empty());
    assert_eq!(stale_writes(), n0 + 2);
    assert_eq!(settings(&sys, &real), before, "untouched by the recovery");
    assert!(sm.journal().pending().is_empty());

    // A process that has exited: write is a no-op, read is NotFound. The
    // key was read successfully just above (as the controller reads right
    // before it demotes), so this first write after it counts as a stale
    // DEMOTE too.
    assert!(kids.kill_all());
    assert!(matches!(
        sys.read(&real.state_key()),
        Err(SysError::NotFound(_))
    ));
    let (n1, d1) = (stale_writes(), stale_demotes());
    sys.write(&real.state_key(), &before.to_text()).unwrap();
    assert_eq!(stale_writes(), n1 + 1);
    assert_eq!(stale_demotes(), d1 + 1);
    // A second write is a plain stale restore, not a demote.
    sys.write(&real.state_key(), &before.to_text()).unwrap();
    assert_eq!((stale_writes(), stale_demotes()), (n1 + 2, d1 + 1));
    println!("live: exited pid {pid} write was a no-op (stale demote counted)");
    drop(ctl);
}

#[test]
#[ignore]
fn caps_assign_apply_and_lift_on_stop() {
    if !live() {
        return;
    }
    let _l = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut kids = Kids::ping(2);
    let procs = kids.procs();
    let own = std::process::id();
    let d = TempDir::new();
    let mut sys = WinSystem::new();
    let mut journal = Journal::open(d.path()).unwrap();
    let mut ctl = DevController::new(WinDevHost::new());
    let c = cfg(Some(50));

    {
        let mut engine = Engine::new(&mut sys, &mut journal);
        let r = ctl.on_game_started(&mut engine, GAME, &procs, &c, own);
        assert_eq!(r.confined, 2, "{r:?}");
    }
    let events = ctl.events();
    println!("live caps events: {events:?}");
    assert!(events.contains(&DevEvent::CapsApplied), "{events:?}");
    println!("live host warnings: {:?}", ctl.host_mut().take_warnings());

    let job = ctl.host().job().expect("job created on first assign");
    let limits = job.read_limits().unwrap();
    println!("live caps limits: {limits:?}");
    assert!(limits.cpu_rate_enabled);
    assert_eq!(limits.cpu_rate, 5000);
    assert_eq!(limits.limit_flags, 0);
    let mut members = job.member_pids().unwrap();
    members.sort_unstable();
    let mut pids: Vec<u32> = procs.iter().map(|p| p.pid).collect();
    pids.sort_unstable();
    assert_eq!(members, pids);
    let q = job.query_handle().unwrap();

    {
        let mut engine = Engine::new(&mut sys, &mut journal);
        let r = ctl.on_game_stopped(&mut engine, GAME, Some(&procs), &c, own);
        println!("live stop report: {r:?}");
        assert_eq!(r.restored, 2, "{r:?}");
    }
    let events = ctl.events();
    assert!(events.contains(&DevEvent::CapsLifted), "{events:?}");
    let after = ctl.host().job().unwrap().read_limits().unwrap();
    println!("live caps after stop: {after:?}");
    assert!(!after.cpu_rate_enabled);
    for i in 0..2 {
        assert_eq!(kids.class(i), NORMAL_PRIORITY_CLASS.0);
    }

    // Drop-lift backstop: re-apply through the host, drop the controller
    // (and with it the host and its job); the duplicate query handle shows
    // the cap gone.
    p0und_core::devctl::DevHost::caps_apply(ctl.host_mut(), &limits_with_cap()).unwrap();
    assert!(read_cpu_enabled(&q));
    drop(ctl);
    assert!(
        !read_cpu_enabled(&q),
        "dropping the host must lift the caps"
    );
    drop(q);
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        kids.0.iter_mut().all(|c| matches!(c.try_wait(), Ok(None))),
        "children outlive the job"
    );
    assert!(kids.kill_all());
}

fn limits_with_cap() -> DevLimits {
    limits(Some(50))
}

fn read_cpu_enabled(q: &std::os::windows::io::OwnedHandle) -> bool {
    use windows::Win32::System::JobObjects::{
        JobObjectCpuRateControlInformation, QueryInformationJobObject,
        JOBOBJECT_CPU_RATE_CONTROL_INFORMATION,
    };
    let mut info = JOBOBJECT_CPU_RATE_CONTROL_INFORMATION::default();
    unsafe {
        QueryInformationJobObject(
            Some(HANDLE(q.as_raw_handle())),
            JobObjectCpuRateControlInformation,
            (&mut info as *mut JOBOBJECT_CPU_RATE_CONTROL_INFORMATION).cast(),
            std::mem::size_of::<JOBOBJECT_CPU_RATE_CONTROL_INFORMATION>() as u32,
            None,
        )
    }
    .unwrap();
    info.ControlFlags.0 & 1 != 0
}
