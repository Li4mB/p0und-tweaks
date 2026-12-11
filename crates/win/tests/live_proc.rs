//! Live tests for process snapshots. Ignored by default and a no-op unless
//! `P0UND_LIVE=1`. They only read process names and ids.

use p0und_win::proc::{fresh_target, snapshot};

fn live() -> bool {
    std::env::var("P0UND_LIVE").as_deref() == Ok("1")
}

#[test]
#[ignore]
fn snapshot_contains_this_test_process() {
    if !live() {
        return;
    }
    let me = std::process::id();
    let procs = snapshot().unwrap();
    assert!(
        procs.len() > 5,
        "implausibly few processes: {}",
        procs.len()
    );
    assert!(procs.iter().all(|p| p.pid != 0), "pid 0 must be skipped");
    let mine = procs
        .iter()
        .find(|p| p.pid == me)
        .expect("test process is in the snapshot");
    assert!(
        mine.image.to_lowercase().ends_with(".exe"),
        "image {:?}",
        mine.image
    );
    assert!(
        !mine.image.contains(['\\', '/']),
        "bare name: {:?}",
        mine.image
    );
    assert!(mine.ppid != 0);
    println!(
        "live snapshot: {} processes; self = {:?}",
        procs.len(),
        mine
    );
}

#[test]
#[ignore]
fn fresh_target_finds_self_and_none_for_absent_pid() {
    if !live() {
        return;
    }
    let me = std::process::id();
    let t = fresh_target(me).unwrap().expect("self is running");
    assert_eq!(t.pid, me);
    assert!(t.image.to_lowercase().ends_with(".exe"), "{:?}", t.image);
    // u32::MAX is never a real pid.
    assert_eq!(fresh_target(u32::MAX).unwrap(), None);
    println!("live fresh_target: {t:?}");
}

#[test]
#[ignore]
fn live_paths_are_absolute_and_end_with_p0und() {
    if !live() {
        return;
    }
    for d in [
        p0und_win::paths::app_data_dir().unwrap(),
        p0und_win::paths::local_data_dir().unwrap(),
    ] {
        assert!(d.is_absolute());
        assert_eq!(d.file_name().unwrap(), "p0und");
        println!("live path: {}", d.display());
    }
}
