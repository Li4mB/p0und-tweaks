//! Live NVIDIA driver profile (DRS) tests. Ignored by default and a no-op
//! unless `P0UND_LIVE=1`. Run ONE AT A TIME:
//!
//! ```text
//! P0UND_LIVE=1 cargo test -p p0und-win --test live_nvdrs live_nvdrs_readonly -- --ignored --nocapture
//! ```
//!
//! `live_nvdrs_readonly` only READS: it loads NVAPI, opens a DRS session
//! (create + load), counts and lists the profiles, looks for our own
//! profiles (never creates them), asks who owns the two game executables,
//! and checks that nothing changed (profile count, our profiles, and the
//! size and modification time of the driver database file when it can be
//! found). No `SaveSettings` call is ever made. A machine without an NVIDIA
//! driver prints SKIP.
//!
//! `live_nvdrs_write_roundtrip` WRITES to the driver database and therefore
//! needs `P0UND_LIVE=1` AND `P0UND_LIVE_WRITE=1`. It is meant to be run by
//! the user, not by an automated build:
//!
//! ```text
//! P0UND_LIVE=1 P0UND_LIVE_WRITE=1 cargo test -p p0und-win --test live_nvdrs live_nvdrs_write_roundtrip -- --ignored --nocapture
//! ```
//!
//! It backs the whole database up first, creates the throwaway profile
//! `p0und-selftest` (bound to `p0und-selftest.exe`, which no program runs),
//! sets one setting, reads it back in a fresh session, then deletes the
//! profile. It refuses to run if a profile named `p0und-selftest` (or a
//! binding of `p0und-selftest.exe`) already exists. A drop guard repeats the
//! clean-up if anything fails, deleting ONLY `p0und-selftest`; it never
//! replaces the database. If it cannot return the database to its earlier
//! state it prints the path of the backup taken at the start and the manual
//! restore instruction, and exits non-zero. It never touches NVIDIA's
//! profiles or the game profiles.

use std::path::{Path, PathBuf};

use p0und_core::game::Game;
use p0und_core::nvprofile::all_settings;
use p0und_win::nvapi::{Nvapi, NvapiError};
use p0und_win::nvdrs::{
    self, check_target, resolve_target, DrsError, DrsSession, DrsStore, Target,
};

fn live() -> bool {
    std::env::var("P0UND_LIVE").as_deref() == Ok("1")
}

fn live_write() -> bool {
    live() && std::env::var("P0UND_LIVE_WRITE").as_deref() == Ok("1")
}

fn load() -> Option<Nvapi> {
    match Nvapi::load() {
        Ok(nv) => Some(nv),
        Err(NvapiError::NotSupported(why)) => {
            println!("SKIP: NVAPI not supported here: {why}");
            None
        }
        Err(e) => panic!("Nvapi::load: {e}"),
    }
}

/// Size and modification time of the driver's profile database, if found.
fn db_fingerprint() -> Option<(PathBuf, u64, std::time::SystemTime)> {
    let base = std::env::var_os("ProgramData")?;
    let p = Path::new(&base)
        .join("NVIDIA Corporation")
        .join("Drs")
        .join("nvdrsdb0.bin");
    let m = std::fs::metadata(&p).ok()?;
    Some((p, m.len(), m.modified().ok()?))
}

const GAME_EXES: [&str; 2] = [
    "FortniteClient-Win64-Shipping.exe",
    "VALORANT-Win64-Shipping.exe",
];
const OUR_PROFILES: [&str; 2] = ["p0und-fortnite", "p0und-valorant"];

#[test]
#[ignore = "live: reads the NVIDIA driver profile database; set P0UND_LIVE=1"]
fn live_nvdrs_readonly() {
    if !live() {
        println!("SKIP: set P0UND_LIVE=1");
        return;
    }
    let Some(nv) = load() else { return };
    let before_file = db_fingerprint();
    println!("database file: {before_file:?}");

    let (count, names, ours, owners) = {
        let s = match DrsSession::open(&nv) {
            Ok(s) => s,
            Err(DrsError::Nvapi(NvapiError::NotSupported(why))) => {
                println!("SKIP: DRS not supported here: {why}");
                return;
            }
            Err(e) => panic!("DrsSession::open: {e}"),
        };
        let count = s.profile_count().expect("profile count");
        let profiles = s.list_profiles().expect("list profiles");
        println!("DRS profiles: {count} (listed {})", profiles.len());
        assert_eq!(count as usize, profiles.len(), "count matches the listing");
        assert!(count > 0, "a driver always has at least the base profile");
        let predefined = profiles.iter().filter(|p| p.is_predefined).count();
        println!(
            "  built-in: {predefined}, user-defined: {}",
            profiles.len() - predefined
        );
        for p in profiles.iter().filter(|p| !p.is_predefined) {
            println!(
                "  user profile {:?}: {} apps, {} settings",
                p.name, p.app_count, p.setting_count
            );
        }
        let ours: Vec<(&str, Option<_>)> = OUR_PROFILES
            .iter()
            .map(|n| (*n, s.profile_info(n).expect("find our profile")))
            .collect();
        for (name, found) in &ours {
            println!("  our profile {name}: {found:?}");
        }
        let owners: Vec<(&str, Option<String>)> = GAME_EXES
            .iter()
            .map(|e| (*e, s.exe_owner(e).expect("exe owner")))
            .collect();
        for (exe, owner) in &owners {
            println!("  {exe} is bound to: {owner:?}");
        }

        // The target of each game and what it currently holds of our
        // settings (read-only; nothing is written).
        let reserved = s.reserved_profile_names().expect("base/global names");
        println!("  base and global profiles: {reserved:?}");
        for game in [Game::Fortnite, Game::Valorant] {
            let target = resolve_target(&s, game).expect("resolve target");
            println!("  target of {}: {target:?}", game.id());
            assert!(
                !reserved.iter().any(|r| r == target.profile()),
                "the base/global profile must never be a target"
            );
            if let Target::Owner(name) = &target {
                check_target(&s, name).expect("the owner is an allowed target");
            }
            for st in all_settings() {
                let info = s
                    .setting_info(target.profile(), st.id)
                    .expect("setting info");
                println!(
                    "    {:<48} {:#010x}  {}",
                    st.label,
                    st.id,
                    match info {
                        None => "not known to the profile".to_string(),
                        Some(i) => format!(
                            "value {} location {} predefined {} -> reads as {:?}",
                            i.value,
                            i.location,
                            i.is_predefined,
                            i.user_value()
                        ),
                    }
                );
            }
        }
        (
            count,
            profiles.iter().map(|p| p.name.clone()).collect::<Vec<_>>(),
            ours.into_iter()
                .map(|(n, f)| (n.to_string(), f))
                .collect::<Vec<_>>(),
            owners
                .into_iter()
                .map(|(e, o)| (e.to_string(), o))
                .collect::<Vec<_>>(),
        )
        // The session is dropped here: destroyed, nothing saved.
    };

    // A second, fresh session sees exactly the same: nothing was written.
    let s2 = DrsSession::open(&nv).expect("second session");
    assert_eq!(
        s2.profile_count().unwrap(),
        count,
        "profile count unchanged"
    );
    let names2: Vec<String> = s2
        .list_profiles()
        .unwrap()
        .into_iter()
        .map(|p| p.name)
        .collect();
    assert_eq!(names, names2, "profile list unchanged");
    for (name, found) in &ours {
        assert_eq!(&s2.profile_info(name).unwrap(), found, "{name} unchanged");
    }
    for (exe, owner) in &owners {
        assert_eq!(
            &s2.exe_owner(exe).unwrap(),
            owner,
            "{exe} binding unchanged"
        );
    }
    drop(s2);
    let after_file = db_fingerprint();
    assert_eq!(before_file, after_file, "the database file was not written");
    println!("OK: read-only; nothing was written");
}

/// Clean-up for `live_nvdrs_write_roundtrip`: deletes ONLY the throwaway
/// `p0und-selftest` profile and its binding if they are still there (the same
/// `DrsStore::delete_profile` the journal's marker revert uses), then checks
/// that the profile list is what it was. It never replaces the database: if
/// the clean-up fails, or the list still differs, it prints the backup file
/// and how to restore it by hand and exits with a non-zero status.
struct SafetyNet<'a> {
    nv: &'a Nvapi,
    backup: PathBuf,
    names_before: Vec<String>,
}

const SELFTEST: &str = "p0und-selftest";
const SELFTEST_EXE: &str = "p0und-selftest.exe";

impl Drop for SafetyNet<'_> {
    fn drop(&mut self) {
        let clean = || -> Result<Vec<String>, DrsError> {
            let mut s = DrsSession::open(self.nv)?;
            if s.profile_info(SELFTEST)?.is_some() {
                eprintln!("SAFETY NET: deleting {SELFTEST}");
                s.delete_profile(SELFTEST, SELFTEST_EXE)?;
                s.save()?;
            }
            Ok(s.list_profiles()?.into_iter().map(|p| p.name).collect())
        };
        match clean() {
            Ok(names) if names == self.names_before => {}
            other => {
                eprintln!(
                    "SAFETY NET: could not return the database to its earlier state ({other:?})."
                );
                eprintln!("A backup of the whole database from before this test is at:");
                eprintln!("  {}", self.backup.display());
                eprintln!("To restore it by hand, import that file in NVIDIA Profile Inspector,");
                eprintln!(
                    "or call p0und_win::nvdrs::restore(path) (it replaces the WHOLE database)."
                );
                std::process::exit(2);
            }
        }
    }
}

#[test]
#[ignore = "live: WRITES to the NVIDIA driver profile database; set P0UND_LIVE=1 and P0UND_LIVE_WRITE=1"]
fn live_nvdrs_write_roundtrip() {
    if !live_write() {
        println!("SKIP: set P0UND_LIVE=1 and P0UND_LIVE_WRITE=1");
        return;
    }
    let Some(nv) = load() else { return };

    // 1. State before, and a backup of the whole database.
    let names_before: Vec<String> = {
        let s = DrsSession::open(&nv).expect("open");
        assert!(
            s.profile_info(SELFTEST).unwrap().is_none(),
            "{SELFTEST} already exists; refusing to touch it"
        );
        assert!(
            s.exe_owner(SELFTEST_EXE).unwrap().is_none(),
            "{SELFTEST_EXE} is already bound"
        );
        s.list_profiles()
            .unwrap()
            .into_iter()
            .map(|p| p.name)
            .collect()
    };
    let dir = std::env::temp_dir().join(format!("p0und-nvdrs-selftest-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let backup = dir.join("before.nvdrs");
    nvdrs::backup(&backup).expect("backup");
    assert!(std::fs::metadata(&backup).unwrap().len() > 0);
    println!("backup: {}", backup.display());

    // 2. Armed: from here on the drop guard cleans up.
    let net = SafetyNet {
        nv: &nv,
        backup: backup.clone(),
        names_before: names_before.clone(),
    };

    // 3. Create, set one setting, read it back in a fresh session.
    const PSTATE: u32 = 0x1057_EB71; // PREFERRED_PSTATE_ID
    {
        let mut s = DrsSession::open(&nv).expect("open");
        s.create_profile(SELFTEST).expect("create");
        s.bind_exe(SELFTEST, SELFTEST_EXE).expect("bind");
        s.set_setting(SELFTEST, PSTATE, 1).expect("set");
        s.save().expect("save");
    }
    {
        let s = DrsSession::open(&nv).expect("reopen");
        assert_eq!(s.get_setting(SELFTEST, PSTATE).unwrap(), Some(1));
        assert_eq!(
            s.exe_owner(SELFTEST_EXE).unwrap().as_deref(),
            Some(SELFTEST)
        );
        let p = s.profile_info(SELFTEST).unwrap().expect("profile exists");
        assert!(!p.is_predefined);
        println!("created {p:?}");
    }

    // 4. Delete the setting, then the profile.
    {
        let mut s = DrsSession::open(&nv).expect("open");
        s.delete_setting(SELFTEST, PSTATE).expect("delete setting");
        s.save().expect("save");
        assert_eq!(s.get_setting(SELFTEST, PSTATE).unwrap(), None);
        s.delete_profile(SELFTEST, SELFTEST_EXE)
            .expect("delete profile");
        s.save().expect("save");
    }
    let s = DrsSession::open(&nv).expect("open");
    assert!(
        s.profile_info(SELFTEST).unwrap().is_none(),
        "profile is gone"
    );
    let names_after: Vec<String> = s
        .list_profiles()
        .unwrap()
        .into_iter()
        .map(|p| p.name)
        .collect();
    assert_eq!(names_before, names_after, "the profile list is as before");
    drop(s);
    drop(net);
    let _ = std::fs::remove_dir_all(&dir);
    println!("OK: created, set, read back and deleted {SELFTEST}");
}
