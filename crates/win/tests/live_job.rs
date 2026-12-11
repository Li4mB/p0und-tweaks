//! Live tests for per-process dev profiles and the optional job caps.
//! Ignored by default and a no-op unless `P0UND_LIVE=1`.
//!
//! They act only on throwaway `ping`/`cmd` children spawned here (and the
//! `ping` grandchildren those spawn), and set caps only on anonymous jobs
//! created here. Children and their trees are killed by a guard at the end
//! of every test, even when an assertion fails.

use std::os::windows::io::{AsRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use p0und_core::devmode::{DevLimits, PriorityClass};
use p0und_core::guard::{authorize, AllowedTarget, GuardError, ProcessTarget};
use p0und_win::job::DevJob;
use p0und_win::proc::{
    fresh_target, identify_dev_process, nt_name_queries, open_dev_process,
    open_dev_process_for_job, open_dev_process_for_job_verified, open_dev_process_verified,
    process_opens, refusal_of, snapshot, snapshots_taken, ProcKey, Refusal,
};

use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::JobObjects::{
    JobObjectCpuRateControlInformation, JobObjectNetRateControlInformation,
    QueryInformationJobObject, JOBOBJECT_CPU_RATE_CONTROL_INFORMATION,
    JOBOBJECT_NET_RATE_CONTROL_INFORMATION,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetPriorityClass, GetProcessAffinityMask, GetProcessHandleCount,
    BELOW_NORMAL_PRIORITY_CLASS,
};

fn live() -> bool {
    std::env::var("P0UND_LIVE").as_deref() == Ok("1")
}

/// Serialises the live tests so handle counts and process lists are stable.
static LOCK: Mutex<()> = Mutex::new(());

fn unique() -> String {
    static N: AtomicU32 = AtomicU32::new(0);
    format!(
        "{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    )
}

fn system32(exe: &str) -> PathBuf {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    PathBuf::from(root).join("System32").join(exe)
}

/// Throwaway children; each child's whole tree is killed and reaped on drop.
struct Kids(Vec<Child>);

impl Kids {
    fn ping_from(exe: &PathBuf, n: usize) -> Kids {
        Kids(
            (0..n)
                .map(|_| {
                    Command::new(exe)
                        .args(["-n", "40", "127.0.0.1"])
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .spawn()
                        .expect("spawn ping")
                })
                .collect(),
        )
    }

    fn ping(n: usize) -> Kids {
        Kids::ping_from(&system32("PING.EXE"), n)
    }

    /// `cmd` that runs a short ping, then a long one: the second ping is a
    /// grandchild created after the test has demoted `cmd`.
    fn push_cmd_with_late_grandchild(&mut self) -> u32 {
        let c = Command::new(system32("cmd.exe"))
            .raw_arg("/c ping -n 3 127.0.0.1 >nul & ping -n 40 127.0.0.1 >nul")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn cmd");
        let pid = c.id();
        self.0.push(c);
        pid
    }

    fn pids(&self) -> Vec<u32> {
        let mut v: Vec<u32> = self.0.iter().map(Child::id).collect();
        v.sort_unstable();
        v
    }

    /// The child's own handle (from process creation, not the open-process
    /// API), for read-only checks.
    fn handle(&self, i: usize) -> HANDLE {
        HANDLE(self.0[i].as_raw_handle())
    }

    fn all_running(&mut self) -> bool {
        self.0.iter_mut().all(|c| matches!(c.try_wait(), Ok(None)))
    }
}

impl Drop for Kids {
    fn drop(&mut self) {
        for c in &mut self.0 {
            // Grandchildren first (our own tree only), then the child.
            let _ = Command::new(system32("taskkill.exe"))
                .args(["/T", "/F", "/PID", &c.id().to_string()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// Target for a process, the sanctioned way: fresh snapshot, then the guard.
fn allowed(pid: u32) -> AllowedTarget {
    let t = fresh_target(pid).unwrap().expect("process is running");
    authorize(t).unwrap()
}

fn class_of(h: HANDLE) -> u32 {
    unsafe { GetPriorityClass(h) }
}

fn affinity_of(h: HANDLE) -> u64 {
    let (mut proc_mask, mut sys_mask) = (0usize, 0usize);
    unsafe { GetProcessAffinityMask(h, &mut proc_mask, &mut sys_mask) }.unwrap();
    proc_mask as u64
}

fn own_handle_count() -> u32 {
    let mut n = 0;
    unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut n) }.unwrap();
    n
}

/// Query-only handle to the job (from `DevJob::query_handle`), owned by the
/// test, so the job can still be inspected after the `DevJob` is dropped.
struct JobQuery(OwnedHandle);

impl JobQuery {
    fn of(job: &DevJob) -> JobQuery {
        JobQuery(job.query_handle().unwrap())
    }

    fn raw(&self) -> HANDLE {
        HANDLE(self.0.as_raw_handle())
    }

    fn query<T: Default>(
        &self,
        class: windows::Win32::System::JobObjects::JOBOBJECTINFOCLASS,
    ) -> T {
        let mut info = T::default();
        unsafe {
            QueryInformationJobObject(
                Some(self.raw()),
                class,
                (&mut info as *mut T).cast(),
                std::mem::size_of::<T>() as u32,
                None,
            )
        }
        .unwrap();
        info
    }

    /// (cpu enabled, cpu rate, net enabled, net bandwidth)
    fn caps(&self) -> (bool, u32, bool, u64) {
        let cpu: JOBOBJECT_CPU_RATE_CONTROL_INFORMATION =
            self.query(JobObjectCpuRateControlInformation);
        let net: JOBOBJECT_NET_RATE_CONTROL_INFORMATION =
            self.query(JobObjectNetRateControlInformation);
        (
            cpu.ControlFlags.0 & 1 != 0,
            unsafe { cpu.Anonymous.CpuRate },
            net.ControlFlags.0 & 1 != 0,
            net.MaxBandwidth,
        )
    }
}

#[test]
#[ignore]
fn per_process_profile_is_inherited_and_restored() {
    if !live() {
        return;
    }
    let _l = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut kids = Kids::ping(2);
    let cmd_pid = kids.push_cmd_with_late_grandchild();
    // Pings already started by cmd (the short one) are not the late grandchild.
    std::thread::sleep(Duration::from_millis(200));
    let early: Vec<u32> = snapshot().unwrap().iter().map(|p| p.pid).collect();

    let limits = DevLimits {
        affinity_mask: 0x1,
        priority: PriorityClass::BelowNormal,
        cpu_cap_percent: None,
        net_cap_bytes_per_sec: None,
        io_priority_low: true,
        memory_priority_low: true,
    };

    // Refused mask: nothing changes.
    let p0 = open_dev_process(&allowed(kids.0[0].id())).unwrap();
    let before = p0.read_settings().unwrap();
    let e = p0
        .apply_dev_profile(&DevLimits {
            affinity_mask: 1u64 << 63,
            ..limits.clone()
        })
        .unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput, "{e}");
    assert_eq!(p0.read_settings().unwrap(), before);
    drop(p0);

    let mut originals = Vec::new();
    for i in 0..kids.0.len() {
        let p = open_dev_process(&allowed(kids.0[i].id())).unwrap();
        let original = p.apply_dev_profile(&limits).unwrap();
        println!("live original of {} ({}): {original:?}", p.pid(), p.image());
        // Our own children: every setting is readable.
        assert!(original.io_priority.is_some(), "{original:?}");
        assert!(original.memory_priority.is_some(), "{original:?}");
        assert!(!original.looks_like_profile(&limits));
        // Read back through the child's own handle.
        assert_eq!(class_of(kids.handle(i)), BELOW_NORMAL_PRIORITY_CLASS.0);
        assert_eq!(affinity_of(kids.handle(i)), 0x1);
        let now = p.read_settings().unwrap();
        assert_eq!(now.io_priority, Some(1));
        assert_eq!(now.memory_priority, Some(2));
        assert!(now.looks_like_profile(&limits));
        originals.push((p, original));
    }
    let cmd_index = kids.0.iter().position(|c| c.id() == cmd_pid).unwrap();
    let cmd_original = originals[cmd_index].1.clone();

    // The late grandchild (second ping of cmd) inherits class and affinity.
    let deadline = Instant::now() + Duration::from_secs(10);
    let grandchild = loop {
        let found = snapshot().unwrap().into_iter().find(|p| {
            p.ppid == cmd_pid && !early.contains(&p.pid) && p.image.eq_ignore_ascii_case("ping.exe")
        });
        if let Some(g) = found {
            break g;
        }
        assert!(Instant::now() < deadline, "late grandchild never appeared");
        std::thread::sleep(Duration::from_millis(200));
    };
    let g = open_dev_process(&allowed(grandchild.pid)).unwrap();
    let gs = g.read_settings().unwrap();
    println!("live grandchild {} settings: {gs:?}", grandchild.pid);
    assert_eq!(gs.priority_class, BELOW_NORMAL_PRIORITY_CLASS.0);
    assert_eq!(gs.affinity, 0x1);
    // Inherited demotion is detected, and the root's original is journalled
    // for it instead of its own demoted read-back.
    assert!(gs.looks_like_profile(&limits));
    let g_original = g
        .apply_dev_profile_with_baseline(&limits, &cmd_original)
        .unwrap();
    assert_eq!(g_original, cmd_original);
    g.restore_settings(&g_original).unwrap();
    assert_eq!(g.read_settings().unwrap(), cmd_original);
    println!(
        "live grandchild restored to the root's original: {:?}",
        g.read_settings().unwrap()
    );
    drop(g);

    // Restore: everything back to the originals, checked both ways.
    for (i, (p, original)) in originals.iter().enumerate() {
        p.restore_settings(original).unwrap();
        assert_eq!(&p.read_settings().unwrap(), original);
        assert_eq!(class_of(kids.handle(i)), original.priority_class);
        assert_eq!(affinity_of(kids.handle(i)), original.affinity);
    }
    drop(originals);
    assert!(kids.all_running());
}

#[test]
#[ignore]
fn job_caps_apply_lift_and_drop_lifts() {
    if !live() {
        return;
    }
    let _l = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut kids = Kids::ping(2);
    let job = DevJob::create().unwrap();
    let q = JobQuery::of(&job);

    // No caps requested: nothing written, empty report.
    let r = job.apply_job_caps(&DevLimits::default()).unwrap();
    assert!(!r.cpu_cap_applied && !r.net_cap_applied && r.warnings.is_empty());

    // A per-process handle (DEV_RIGHTS) cannot be assigned to a job.
    let dev_only = open_dev_process(&allowed(kids.0[0].id())).unwrap();
    let e = job.assign(&dev_only).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{e}");
    drop(dev_only);
    let for_job = open_dev_process_for_job(&allowed(kids.0[0].id())).unwrap();
    assert!(!job.contains(&for_job).unwrap());
    drop(for_job);

    for &pid in &kids.pids() {
        let a = allowed(pid);
        let first = job.assign_target(&a).unwrap();
        println!("live assign {pid}: {first:?}");
        assert!(!first.already_in_this_job);
        let again = job.assign_target(&a).unwrap();
        assert!(again.already_in_this_job);
    }
    let mut members = job.member_pids().unwrap();
    members.sort_unstable();
    assert_eq!(members, kids.pids());

    // Invalid caps apply nothing.
    let e = job
        .apply_job_caps(&DevLimits {
            cpu_cap_percent: Some(0),
            ..DevLimits::default()
        })
        .unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
    assert_eq!(q.caps(), (false, 0, false, 0));

    let caps = DevLimits {
        cpu_cap_percent: Some(50),
        net_cap_bytes_per_sec: Some(1_000_000),
        ..DevLimits::default()
    };
    let report = job.apply_job_caps(&caps).unwrap();
    println!("live caps: {report:?}");
    assert!(report.cpu_cap_applied);
    let snap = job.read_limits().unwrap();
    println!("live limits: {snap:?}");
    assert_eq!(snap.limit_flags, 0, "no basic limit flag is ever set");
    assert!(snap.cpu_rate_enabled);
    assert_eq!(snap.cpu_rate, 5000);
    let raw = q.caps();
    assert_eq!((raw.0, raw.1), (true, 5000), "raw read-back");
    if report.net_cap_applied {
        assert_eq!((raw.2, raw.3), (true, 1_000_000));
    }
    // Per-process settings are not touched by the job.
    assert_ne!(class_of(kids.handle(0)), BELOW_NORMAL_PRIORITY_CLASS.0);

    job.lift().unwrap();
    assert_eq!((q.caps().0, q.caps().2), (false, false));
    job.lift().unwrap(); // idempotent

    // Drop lifts: re-apply, drop, inspect through the duplicate.
    job.apply_job_caps(&caps).unwrap();
    assert!(q.caps().0);
    drop(job);
    let after = q.caps();
    println!("live caps after DevJob drop: {after:?}");
    assert!(!after.0 && !after.2, "drop must lift the caps");
    drop(q);

    std::thread::sleep(Duration::from_millis(300));
    assert!(kids.all_running(), "children must survive the job");
}

#[test]
#[ignore]
fn image_under_riot_games_directory_is_refused_after_open() {
    if !live() {
        return;
    }
    let _l = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut guard = TempTree::new();
    let dir = guard.root.join("Riot Games").join("x");
    std::fs::create_dir_all(&dir).unwrap();
    let exe = dir.join("ping.exe");
    std::fs::copy(system32("PING.EXE"), &exe).unwrap();
    guard.kids = Some(Kids::ping_from(&exe, 1));
    let pid = guard.kids.as_ref().unwrap().pids()[0];
    std::thread::sleep(Duration::from_millis(200));

    // The bare name is ordinary, so the guard allows it ...
    let t = fresh_target(pid).unwrap().expect("copied ping runs");
    assert!(t.image.eq_ignore_ascii_case("ping.exe"), "{t:?}");
    let a = authorize(t).unwrap();
    // ... but the full path is under `Riot Games`.
    let _ = open_dev_process(&a); // warm up lazily initialised state
    let before = own_handle_count();
    for _ in 0..20 {
        for e in [
            open_dev_process(&a).unwrap_err(),
            open_dev_process_for_job(&a).unwrap_err(),
        ] {
            assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{e}");
            assert!(e.to_string().contains("protected"), "{e}");
        }
    }
    let after = own_handle_count();
    println!("live: Riot Games path refused; own handle count {before} -> {after}");
    assert!(after <= before, "handles leaked: {before} -> {after}");
}

/// Temp directory for a copied binary. Drop kills the child tree first,
/// waits, then removes the directory with retries; if the copy cannot be
/// removed it says so loudly (and panics, unless already unwinding).
struct TempTree {
    root: PathBuf,
    kids: Option<Kids>,
}

impl TempTree {
    fn new() -> TempTree {
        TempTree {
            root: std::env::temp_dir().join(format!("p0und-test-{}", unique())),
            kids: None,
        }
    }
}

impl Drop for TempTree {
    fn drop(&mut self) {
        drop(self.kids.take());
        for _ in 0..10 {
            if std::fs::remove_dir_all(&self.root).is_ok() || !self.root.exists() {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let msg = format!(
            "!!! could not remove the copied test binary under {} - delete it by hand",
            self.root.display()
        );
        eprintln!("{msg}");
        if !std::thread::panicking() {
            panic!("{msg}");
        }
    }
}

#[test]
#[ignore]
fn verified_open_refuses_a_changed_identity() {
    if !live() {
        return;
    }
    let _l = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let kids = Kids::ping(1);
    let pid = kids.pids()[0];

    let p = open_dev_process(&allowed(pid)).unwrap();
    let key = p.key();
    assert_eq!((key.pid, key.created), (pid, p.created()));
    assert_ne!(key.created, 0);
    drop(p);
    let text = key.to_text();
    println!("live key: {text}");
    let key = ProcKey::from_text(&text).unwrap();

    // Same instance: accepted, same creation time.
    let again = open_dev_process_verified(&allowed(pid), &key).unwrap();
    assert_eq!(again.key(), key);
    drop(again);

    // Simulated mismatches: creation time, pid, image.
    for (what, expected) in [
        (
            "created",
            ProcKey {
                created: key.created + 1,
                ..key.clone()
            },
        ),
        (
            "pid",
            ProcKey {
                pid: key.pid + 4,
                ..key.clone()
            },
        ),
        (
            "image",
            ProcKey {
                image: "node.exe".into(),
                ..key.clone()
            },
        ),
    ] {
        let e = open_dev_process_verified(&allowed(pid), &expected).unwrap_err();
        assert_eq!(
            e.kind(),
            std::io::ErrorKind::PermissionDenied,
            "{what}: {e}"
        );
        assert!(
            e.to_string().contains("process identity changed"),
            "{what}: {e}"
        );
    }
    // Case does not matter for the image.
    let upper = ProcKey {
        image: key.image.to_uppercase(),
        ..key.clone()
    };
    assert!(open_dev_process_verified(&allowed(pid), &upper).is_ok());
}

/// Every open path checks the live name with ONE handle-free NT query and
/// takes NO snapshot; a changed identity is still refused. A pid whose live
/// image differs from the target's name is refused with no open at all. A
/// gone pid is a `Gone` refusal.
#[test]
#[ignore]
fn opens_precheck_the_live_name_without_a_snapshot() {
    if !live() {
        return;
    }
    let _l = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut kids = Kids::ping(2);
    let cmd_pid = kids.push_cmd_with_late_grandchild();
    std::thread::sleep(Duration::from_millis(200));
    let pids: Vec<u32> = kids.pids().into_iter().filter(|p| *p != cmd_pid).collect();
    let a = allowed(pids[0]);

    let (snaps, queries, opens) = (snapshots_taken(), nt_name_queries(), process_opens());
    let t0 = Instant::now();
    let key = identify_dev_process(&a).unwrap();
    let identify_time = t0.elapsed();
    assert_eq!(key.pid, pids[0]);
    assert!(key.image.eq_ignore_ascii_case("ping.exe"), "{key:?}");
    assert_eq!(nt_name_queries(), queries + 1, "identify: one NT query");
    assert_eq!(process_opens(), opens + 1, "identify: one open");
    let t0 = Instant::now();
    let p = open_dev_process_verified(&a, &key).unwrap();
    let verified_time = t0.elapsed();
    assert_eq!(
        nt_name_queries(),
        queries + 2,
        "verified open: one NT query"
    );
    assert_eq!(process_opens(), opens + 3, "verified open: probe + kept");
    assert_eq!(p.key(), key);
    let allowed_mask = p.allowed_affinity().unwrap();
    drop(p);
    drop(open_dev_process_for_job_verified(&a, &key).unwrap());
    drop(open_dev_process(&a).unwrap());
    drop(open_dev_process_for_job(&a).unwrap());
    assert_eq!(nt_name_queries(), queries + 5);
    assert_eq!(snapshots_taken(), snaps, "no open path may snapshot");
    println!(
        "live: identify {identify_time:?}, verified open {verified_time:?}, allowed affinity {allowed_mask:#x}, 5 NT name queries, no snapshot"
    );
    assert_eq!(allowed_mask, affinity_of(kids.handle(0)));

    // A changed identity is still refused.
    let stale = ProcKey {
        created: key.created + 1,
        ..key.clone()
    };
    for e in [
        open_dev_process_verified(&a, &stale).unwrap_err(),
        open_dev_process_for_job_verified(&a, &stale).unwrap_err(),
    ] {
        assert_eq!(refusal_of(&e), Some(Refusal::Mismatch), "{e}");
    }

    // The cmd child's pid presented as "ping.exe": its live image is
    // cmd.exe, so every path refuses it as Mismatch with NO open.
    let liar = authorize(ProcessTarget {
        pid: cmd_pid,
        image: "ping.exe".into(),
    })
    .unwrap();
    let liar_key = ProcKey {
        pid: cmd_pid,
        created: 1,
        image: "ping.exe".into(),
    };
    let opens = process_opens();
    for e in [
        identify_dev_process(&liar).unwrap_err(),
        open_dev_process(&liar).unwrap_err(),
        open_dev_process_verified(&liar, &liar_key).unwrap_err(),
        open_dev_process_for_job_verified(&liar, &liar_key).unwrap_err(),
    ] {
        assert_eq!(refusal_of(&e), Some(Refusal::Mismatch), "{e}");
        assert!(e.to_string().contains("cmd.exe"), "{e}");
    }
    println!(
        "live: cmd pid {cmd_pid} as ping.exe refused, opens {opens} -> {}",
        process_opens()
    );
    assert_eq!(process_opens(), opens, "refused before any open");
    assert_eq!(snapshots_taken(), snaps);

    // Gone: killed and reaped (our Child still holds a handle, so the
    // process object may linger; then the exit code says it has ended).
    let gone_target = allowed(pids[1]);
    let gone_key = identify_dev_process(&gone_target).unwrap();
    let child = kids.0.iter_mut().find(|c| c.id() == pids[1]).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    for e in [
        identify_dev_process(&gone_target).unwrap_err(),
        open_dev_process_verified(&gone_target, &gone_key).unwrap_err(),
    ] {
        println!("live: gone -> {:?}: {e}", e.kind());
        assert_eq!(refusal_of(&e), Some(Refusal::Gone), "{e}");
    }
}

#[test]
#[ignore]
fn protected_target_is_refused_before_any_handle() {
    if !live() {
        return;
    }
    let _l = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let kids = Kids::ping(1);
    let pid = kids.pids()[0];
    // `authorize` refuses, so there is no AllowedTarget to hand to
    // open_dev_process or assign_target at all.
    for image in [
        "vgc.exe",
        r"C:\Riot Games\VALORANT\live\x.exe",
        "FortniteClient-Win64-Shipping.exe",
    ] {
        let r = authorize(ProcessTarget {
            pid,
            image: image.into(),
        });
        assert_eq!(r.unwrap_err(), GuardError::Protected(image.into()));
    }
}

#[test]
#[ignore]
fn wrong_image_or_gone_pid_is_refused_without_leaking_handles() {
    if !live() {
        return;
    }
    let _l = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut kids = Kids::ping(2);
    let pids = kids.pids();

    // Warm up lazily initialised state before counting.
    drop(open_dev_process(&allowed(pids[0])).unwrap());
    let before = own_handle_count();

    let liar = authorize(ProcessTarget {
        pid: pids[0],
        image: "node.exe".into(),
    })
    .unwrap();
    for _ in 0..20 {
        let e = open_dev_process(&liar).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{e}");
    }
    let job = DevJob::create().unwrap();
    assert!(job.assign_target(&liar).is_err());
    drop(job);

    // A target whose process has exited.
    let gone = allowed(pids[1]);
    let child = kids.0.iter_mut().find(|c| c.id() == pids[1]).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    let e = open_dev_process(&gone).unwrap_err();
    println!("live: gone pid -> {:?}: {e}", e.kind());
    assert!(matches!(
        e.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
    ));

    let after = own_handle_count();
    println!("live: own handle count before {before}, after {after}");
    assert!(after <= before, "handles leaked: {before} -> {after}");
}
