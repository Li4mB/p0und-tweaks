//! `WinSystem` backend for [`StateKey::NvDrs`]: one setting of a game's NVIDIA
//! driver profile, or the existence of our own profile (setting 0).
//!
//! The target profile is the one that OWNS the game's executable file name
//! (NVIDIA's built-in "Fortnite" / "Valorant", or our own `p0und-<game>` when
//! nothing owns it); the journal model is documented on
//! `p0und_core::nvprofile`: values are decimal `u32` text; the marker
//! (setting [`PROFILE_MARKER`], only for our own profiles) reads `"1"` when
//! the profile exists and is absent otherwise.
//!
//! - `read`: the USER value the profile itself holds. A value that is
//!   inherited from the base or global profile, a driver default, or the
//!   predefined value of a built-in profile reads as ABSENT, never as a
//!   number (`nvdrs::user_value`), so the revert of an absent original
//!   deletes the override and the driver falls back to what it used before.
//! - BACKUP: the whole driver database is backed up
//!   (`%LOCALAPPDATA%\p0und\backups\nvdrs-<ms>.nvdrs`, the newest five kept)
//!   once per SESSION, before the first write of the session, whatever that
//!   write is (a setting of a built-in profile that already holds user values,
//!   a setting of our own reused profile, or a profile creation). A session
//!   here is the span between two calls of [`backup_session_reset`] (Task 36
//!   calls it when a game session starts); a fresh process has no backup yet,
//!   so its first write backs up too. A failing backup refuses the write. The
//!   backup is taken before the DRS session of the write is opened, so it
//!   does not lengthen the window in which a concurrent writer could be
//!   overwritten (see `nvdrs`).
//! - `write(marker, "1")` (our own profile only): if the profile is missing,
//!   create it and bind it to the game's executable FILE NAME, then persist.
//!   An executable owned by another profile is refused
//!   ([`DrsError::ExeBoundElsewhere`]): the tweak was built for a stale
//!   target.
//! - `write(setting, v)`: `v` is parsed and range-checked, the profile must
//!   exist, the value is set and persisted.
//! - `remove(setting)`: delete the setting from the profile (a user value
//!   goes, a built-in profile's predefined value comes back); absent is fine.
//!   `remove(marker)`: unbind the executable and delete the profile (our own
//!   `p0und-<game>` only, user-defined); absent is fine. A built-in profile is
//!   never created, unbound or deleted.
//!
//! Guardrails, checked before NVAPI is loaded where possible and again on the
//! open database: the base and global profiles are refused (fixed names, and
//! the names `NvAPI_DRS_GetBaseProfile` / `GetCurrentGlobalProfile` report); a
//! profile that is not ours must currently own one of the two game
//! executables; only the p0und table's settings are accepted. Anything else is
//! `SysError::Unsupported`. A machine without an NVIDIA driver gives
//! `SysError::Unsupported` and nothing is written. The DRS session is opened
//! per operation through the shared, mutex-serialised NVAPI
//! (`nvapi::with_shared`).
//!
//! [`StateKey::NvDrs`]: p0und_core::state::StateKey::NvDrs

use std::sync::atomic::{AtomicBool, Ordering};

use p0und_core::nvprofile::{
    is_our_profile, is_plausible_profile_name, parse_value, setting_by_id, PROFILE_MARKER,
};
use p0und_core::state::SysError;

use crate::nvapi::with_shared;
use crate::nvdrs::{
    self, check_target, check_value, ensure_profile, exe_of, DrsError, DrsSession, DrsStore,
};
use crate::vibrancestate::to_sys as nvapi_to_sys;

/// True once the current session has backed the driver database up. It is a
/// process-wide flag, cleared by [`backup_session_reset`]; the agent runs one
/// session manager, so "this process since the last reset" is the session.
static BACKED_UP: AtomicBool = AtomicBool::new(false);

/// Start a new backup session: the next write backs the driver database up
/// first. Call it when a game session starts (before applying its tweaks).
pub fn backup_session_reset() {
    BACKED_UP.store(false, Ordering::SeqCst);
}

/// A driver-profile error as a `SysError`.
pub(crate) fn to_sys(e: DrsError) -> SysError {
    match e {
        DrsError::Nvapi(n) => nvapi_to_sys(n),
        DrsError::NotOurProfile(_)
        | DrsError::Predefined(_)
        | DrsError::Reserved(_)
        | DrsError::NotGameProfile(_) => SysError::Unsupported(e.to_string()),
        DrsError::ProfileMissing(_) => SysError::NotFound(e.to_string()),
        DrsError::Backup(_) => SysError::Io(e.to_string()),
        DrsError::ExeBoundElsewhere { .. }
        | DrsError::BadSetting(_)
        | DrsError::BadText(_)
        | DrsError::UnknownExe(_) => SysError::Other(e.to_string()),
    }
}

/// Checks that need no database: a usable, non-reserved profile name, a table
/// setting (or the marker), and the marker only for our own profiles.
fn check_key(profile: &str, setting: u32) -> Result<(), SysError> {
    if !is_plausible_profile_name(profile) {
        return Err(to_sys(DrsError::Reserved(profile.to_string())));
    }
    if setting == PROFILE_MARKER {
        if !is_our_profile(profile) {
            return Err(to_sys(DrsError::NotOurProfile(profile.to_string())));
        }
    } else if setting_by_id(setting).is_none() {
        return Err(to_sys(DrsError::BadSetting(format!(
            "setting {setting:#x} is not in the p0und table"
        ))));
    }
    Ok(())
}

/// Parse and range-check the value of a write; the marker only accepts "1".
fn plan_write(profile: &str, setting: u32, value: &str) -> Result<u32, SysError> {
    check_key(profile, setting)?;
    let n = parse_value(value).ok_or_else(|| {
        SysError::Other(format!(
            "not a driver setting value (decimal u32): {:?}",
            value.chars().take(40).collect::<String>()
        ))
    })?;
    if setting == PROFILE_MARKER {
        if n != 1 {
            return Err(SysError::Other(
                "the profile marker is written as \"1\" only".to_string(),
            ));
        }
    } else {
        check_value(setting, n).map_err(to_sys)?;
    }
    Ok(n)
}

/// Refuse the base and global profiles as the driver names them.
fn refuse_reserved<S: DrsStore + ?Sized>(s: &S, profile: &str) -> Result<(), SysError> {
    if s.is_reserved_profile(profile).map_err(to_sys)? {
        return Err(to_sys(DrsError::Reserved(profile.to_string())));
    }
    Ok(())
}

pub(crate) fn read_with<S: DrsStore + ?Sized>(
    s: &S,
    profile: &str,
    setting: u32,
) -> Result<Option<String>, SysError> {
    check_key(profile, setting)?;
    check_target(s, profile).map_err(to_sys)?;
    if setting == PROFILE_MARKER {
        return Ok(s
            .profile_info(profile)
            .map_err(to_sys)?
            .map(|_| "1".to_string()));
    }
    Ok(s.get_setting(profile, setting)
        .map_err(to_sys)?
        .map(|v| v.to_string()))
}

/// Write one key. `must_backup` asks for a database backup before ANY write
/// (the first write of a backup session, see [`backup_session_reset`]); the
/// real `write` takes that backup before it opens the DRS session and passes
/// `false` here.
pub(crate) fn write_with<S: DrsStore + ?Sized>(
    s: &mut S,
    backup: &mut dyn FnMut() -> Result<(), String>,
    must_backup: bool,
    profile: &str,
    setting: u32,
    value: &str,
) -> Result<(), SysError> {
    let n = plan_write(profile, setting, value)?;
    check_target(s, profile).map_err(to_sys)?;
    if setting != PROFILE_MARKER && s.profile_info(profile).map_err(to_sys)?.is_none() {
        return Err(to_sys(DrsError::ProfileMissing(profile.to_string())));
    }
    if setting == PROFILE_MARKER {
        let exe = exe_of(profile).map_err(to_sys)?;
        // A stale target is refused before anything is backed up.
        if let Some(owner) = s.exe_owner(&exe).map_err(to_sys)? {
            if owner != profile {
                return Err(to_sys(DrsError::ExeBoundElsewhere {
                    exe: exe.to_string(),
                    profile: owner,
                }));
            }
        }
        if must_backup {
            backup().map_err(|e| to_sys(DrsError::Backup(e)))?;
        }
        // The session's backup is already taken (above, or before the DRS
        // session was opened): creating the profile needs no second one.
        return ensure_profile(s, profile, &exe, &mut || Ok(())).map_err(to_sys);
    }
    // Once per session, before the first write of any kind.
    if must_backup {
        backup().map_err(|e| to_sys(DrsError::Backup(e)))?;
    }
    s.set_setting(profile, setting, n).map_err(to_sys)?;
    s.save().map_err(to_sys)
}

pub(crate) fn remove_with<S: DrsStore + ?Sized>(
    s: &mut S,
    profile: &str,
    setting: u32,
) -> Result<(), SysError> {
    check_key(profile, setting)?;
    refuse_reserved(s, profile)?;
    // A profile that is gone has nothing left to remove.
    if s.profile_info(profile).map_err(to_sys)?.is_none() {
        return Ok(());
    }
    check_target(s, profile).map_err(to_sys)?;
    if setting == PROFILE_MARKER {
        // Only our own, user-defined `p0und-<game>` gets here (check_key).
        let exe = exe_of(profile).map_err(to_sys)?;
        s.delete_profile(profile, &exe).map_err(to_sys)?;
        return s.save().map_err(to_sys);
    }
    s.delete_setting(profile, setting).map_err(to_sys)?;
    s.save().map_err(to_sys)
}

/// `WinSystem::read` for `StateKey::NvDrs`.
pub(crate) fn read(profile: &str, setting: u32) -> Result<Option<String>, SysError> {
    check_key(profile, setting)?;
    with_shared(|nv| {
        let s = DrsSession::open(nv).map_err(to_sys)?;
        read_with(&s, profile, setting)
    })
}

/// `WinSystem::write` for `StateKey::NvDrs`.
pub(crate) fn write(profile: &str, setting: u32, value: &str) -> Result<(), SysError> {
    // Garbage is refused before NVAPI is loaded.
    plan_write(profile, setting, value)?;
    with_shared(|nv| {
        // The session's backup comes BEFORE the DRS session of this write is
        // opened (its own session, since the shared NVAPI is locked by this
        // call), so the Load-write-Save window stays short.
        if !BACKED_UP.load(Ordering::SeqCst) {
            nvdrs::backup_now_with(nv).map_err(|e| to_sys(DrsError::Backup(e.to_string())))?;
            BACKED_UP.store(true, Ordering::SeqCst);
        }
        let mut s = DrsSession::open(nv).map_err(to_sys)?;
        write_with(&mut s, &mut || Ok(()), false, profile, setting, value)
    })
}

/// `WinSystem::remove` for `StateKey::NvDrs`.
pub(crate) fn remove(profile: &str, setting: u32) -> Result<(), SysError> {
    check_key(profile, setting)?;
    with_shared(|nv| {
        let mut s = DrsSession::open(nv).map_err(to_sys)?;
        remove_with(&mut s, profile, setting)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, HashMap};

    use p0und_core::catalogue::{nvidia_profile_tweak, nvidia_profile_tweak_for};
    use p0und_core::engine::Engine;
    use p0und_core::game::Game;
    use p0und_core::journal::{Journal, Scope};
    use p0und_core::nvprofile::{nvdrs_key, profile_name, NvProfileConfig};
    use p0und_core::state::{StateKey, SysError, SystemState};

    use crate::nvdrs::{is_reserved_by, resolve_target, DrsError, DrsProfile, DrsStore, Target};

    const FN_EXE: &str = "FortniteClient-Win64-Shipping.exe";
    const VAL_EXE: &str = "VALORANT-Win64-Shipping.exe";
    const PSTATE: u32 = 0x1057_EB71;
    const FRL: u32 = 0x1083_5002;
    const CACHE: u32 = 0x00AC_8497;
    const THREADED: u32 = 0x20C1_221E;
    const BASE: &str = "Base Profile";
    const GLOBAL: &str = "_GLOBAL_DRIVER_PROFILE (UserSpecified)";

    #[derive(Clone, Debug)]
    struct FakeProfile {
        predefined: bool,
        exes: Vec<String>,
        /// USER values of the profile.
        user: BTreeMap<u32, u32>,
        /// NVIDIA's predefined values of a built-in profile (not user values).
        factory: BTreeMap<u32, u32>,
    }

    impl FakeProfile {
        fn builtin(exe: &str, factory: &[(u32, u32)]) -> FakeProfile {
            FakeProfile {
                predefined: true,
                exes: vec![exe.to_lowercase()],
                user: BTreeMap::new(),
                factory: factory.iter().copied().collect(),
            }
        }
        /// What the driver would apply for `id`: the user value, else the
        /// predefined one.
        fn effective(&self, id: u32) -> Option<u32> {
            self.user.get(&id).or(self.factory.get(&id)).copied()
        }
    }

    /// An in-memory driver database with NVIDIA's built-in profiles in it.
    #[derive(Clone, Debug)]
    struct FakeDb {
        profiles: HashMap<String, FakeProfile>,
        saves: usize,
        fail_save: bool,
        unavailable: bool,
        /// Profiles that are the base profile under another name (the same
        /// driver handle).
        base_aliases: Vec<String>,
    }

    impl FakeDb {
        /// The base and global profiles and an unrelated built-in profile.
        fn new() -> FakeDb {
            let mut profiles = HashMap::new();
            for (name, exes) in [
                (BASE, vec![]),
                (GLOBAL, vec![]),
                ("Chrome", vec!["chrome.exe"]),
            ] {
                profiles.insert(
                    name.to_string(),
                    FakeProfile {
                        predefined: true,
                        exes: exes.into_iter().map(String::from).collect(),
                        user: BTreeMap::new(),
                        factory: BTreeMap::from([(PSTATE, 0), (CACHE, 77)]),
                    },
                );
            }
            FakeDb {
                profiles,
                saves: 0,
                fail_save: false,
                unavailable: false,
                base_aliases: vec![],
            }
        }

        /// NVIDIA's own profiles for both games (predefined PSTATE = 4).
        fn with_game_profiles(mut self) -> FakeDb {
            self.profiles.insert(
                "Fortnite".into(),
                FakeProfile::builtin(FN_EXE, &[(PSTATE, 4)]),
            );
            self.profiles.insert(
                "Valorant".into(),
                FakeProfile::builtin(VAL_EXE, &[(PSTATE, 4), (THREADED, 1)]),
            );
            self
        }

        fn has(&self, name: &str) -> bool {
            self.profiles.contains_key(name)
        }

        /// A comparable dump of everything but our own profiles.
        fn others(&self) -> String {
            let mut v: Vec<_> = self
                .profiles
                .iter()
                .filter(|(n, _)| !n.starts_with("p0und-"))
                .map(|(n, p)| format!("{n}:{p:?}"))
                .collect();
            v.sort();
            v.join("\n")
        }

        fn up(&self) -> Result<(), DrsError> {
            if self.unavailable {
                Err(DrsError::Nvapi(crate::nvapi::NvapiError::NotSupported(
                    "no NVIDIA driver".into(),
                )))
            } else {
                Ok(())
            }
        }
    }

    impl DrsStore for FakeDb {
        fn profile_info(&self, name: &str) -> Result<Option<DrsProfile>, DrsError> {
            self.up()?;
            Ok(self.profiles.get(name).map(|p| DrsProfile {
                name: name.to_string(),
                is_predefined: p.predefined,
                app_count: p.exes.len() as u32,
                setting_count: (p.user.len() + p.factory.len()) as u32,
            }))
        }
        fn list_profiles(&self) -> Result<Vec<DrsProfile>, DrsError> {
            self.up()?;
            Ok(self
                .profiles
                .keys()
                .map(|n| self.profile_info(n).unwrap().unwrap())
                .collect())
        }
        fn exe_owner(&self, exe: &str) -> Result<Option<String>, DrsError> {
            self.up()?;
            Ok(self
                .profiles
                .iter()
                .find(|(_, p)| p.exes.contains(&exe.to_lowercase()))
                .map(|(n, _)| n.clone()))
        }
        fn create_profile(&mut self, name: &str) -> Result<(), DrsError> {
            self.up()?;
            assert!(name.starts_with("p0und-"), "created {name}");
            self.profiles.insert(
                name.to_string(),
                FakeProfile {
                    predefined: false,
                    exes: vec![],
                    user: BTreeMap::new(),
                    factory: BTreeMap::new(),
                },
            );
            Ok(())
        }
        fn bind_exe(&mut self, profile: &str, exe: &str) -> Result<(), DrsError> {
            self.up()?;
            assert!(profile.starts_with("p0und-"), "bound into {profile}");
            self.profiles
                .get_mut(profile)
                .ok_or_else(|| DrsError::ProfileMissing(profile.into()))?
                .exes
                .push(exe.to_lowercase());
            Ok(())
        }
        fn delete_profile(&mut self, name: &str, _exe: &str) -> Result<(), DrsError> {
            self.up()?;
            assert!(name.starts_with("p0und-"), "deleted {name}");
            self.profiles.remove(name);
            Ok(())
        }
        fn reserved_profile_names(&self) -> Result<Vec<String>, DrsError> {
            self.up()?;
            Ok(vec![BASE.to_string(), GLOBAL.to_string()])
        }
        fn is_reserved_profile(&self, name: &str) -> Result<bool, DrsError> {
            self.up()?;
            // Handles: the base profile is 1, the global profile 2, an alias
            // of the base profile also 1, any other existing profile 100.
            let handle = if self.base_aliases.iter().any(|a| a == name) {
                Some(1u32)
            } else if self.has(name) {
                Some(100)
            } else {
                None
            };
            let reserved = [(BASE.to_string(), 1u32), (GLOBAL.to_string(), 2)];
            Ok(is_reserved_by(name, handle.as_ref(), &reserved))
        }
        fn get_setting(&self, profile: &str, id: u32) -> Result<Option<u32>, DrsError> {
            self.up()?;
            // A predefined value is not a user value (nvdrs::user_value).
            Ok(self
                .profiles
                .get(profile)
                .and_then(|p| p.user.get(&id).copied()))
        }
        fn set_setting(&mut self, profile: &str, id: u32, value: u32) -> Result<(), DrsError> {
            self.up()?;
            assert!(profile != BASE && profile != GLOBAL, "wrote into {profile}");
            self.profiles
                .get_mut(profile)
                .ok_or_else(|| DrsError::ProfileMissing(profile.into()))?
                .user
                .insert(id, value);
            Ok(())
        }
        fn delete_setting(&mut self, profile: &str, id: u32) -> Result<(), DrsError> {
            self.up()?;
            assert!(
                profile != BASE && profile != GLOBAL,
                "deleted from {profile}"
            );
            if let Some(p) = self.profiles.get_mut(profile) {
                // Like the driver: the user value goes, a predefined value
                // stays (it comes back).
                p.user.remove(&id);
            }
            Ok(())
        }
        fn save(&mut self) -> Result<(), DrsError> {
            self.up()?;
            if self.fail_save {
                return Err(DrsError::Nvapi(crate::nvapi::NvapiError::Status {
                    call: "NvAPI_DRS_SaveSettings",
                    status: -1,
                }));
            }
            self.saves += 1;
            Ok(())
        }
    }

    fn ok_backup() -> impl FnMut() -> Result<(), String> {
        || Ok(())
    }

    /// Write without a first-run backup request.
    fn w(db: &mut FakeDb, profile: &str, setting: u32, value: &str) -> Result<(), SysError> {
        write_with(db, &mut ok_backup(), false, profile, setting, value)
    }

    const P: &str = "p0und-fortnite";

    // ---- our own profile (nothing owns the executable) ----

    #[test]
    fn the_marker_reads_whether_our_profile_exists() {
        let mut db = FakeDb::new();
        assert_eq!(read_with(&db, P, PROFILE_MARKER).unwrap(), None);
        w(&mut db, P, PROFILE_MARKER, "1").unwrap();
        assert_eq!(
            read_with(&db, P, PROFILE_MARKER).unwrap().as_deref(),
            Some("1")
        );
    }

    #[test]
    fn writing_the_marker_creates_the_profile_bound_to_the_exe_and_saves() {
        let mut db = FakeDb::new();
        let mut backups = 0;
        write_with(
            &mut db,
            &mut || {
                backups += 1;
                Ok(())
            },
            true,
            P,
            PROFILE_MARKER,
            "1",
        )
        .unwrap();
        assert_eq!(
            backups, 1,
            "the database is backed up before the session's first write"
        );
        let p = &db.profiles[P];
        assert!(!p.predefined);
        assert_eq!(p.exes, vec![FN_EXE.to_lowercase()]);
        assert!(db.saves >= 1);
        // Writing it again (profile exists): no second backup, no second
        // binding.
        write_with(
            &mut db,
            &mut || panic!("no backup when the profile already exists"),
            false,
            P,
            PROFILE_MARKER,
            "1",
        )
        .unwrap();
        assert_eq!(db.profiles[P].exes.len(), 1);
    }

    #[test]
    fn a_failing_backup_refuses_the_marker_write_and_changes_nothing() {
        let mut db = FakeDb::new();
        let e = write_with(
            &mut db,
            &mut || Err("disk full".into()),
            true,
            P,
            PROFILE_MARKER,
            "1",
        )
        .unwrap_err();
        assert!(
            matches!(e, SysError::Io(ref m) if m.contains("disk full")),
            "{e:?}"
        );
        assert!(!db.has(P));
        assert_eq!(db.saves, 0);
    }

    #[test]
    fn a_stale_target_is_refused_when_a_builtin_profile_now_owns_the_exe() {
        // The tweak was built for p0und-fortnite, then the exe got an owner.
        let mut db = FakeDb::new().with_game_profiles();
        let before = db.others();
        let e = w(&mut db, P, PROFILE_MARKER, "1").unwrap_err();
        match e {
            SysError::Other(m) => assert!(
                m.contains("Fortnite") && m.contains("nothing was changed"),
                "{m}"
            ),
            other => panic!("{other:?}"),
        }
        assert!(!db.has(P));
        assert_eq!(db.others(), before);
        assert_eq!(db.saves, 0);
    }

    #[test]
    fn a_failing_save_is_an_error_not_a_panic() {
        let mut db = FakeDb::new();
        db.fail_save = true;
        let e = w(&mut db, P, PROFILE_MARKER, "1").unwrap_err();
        assert!(matches!(e, SysError::Io(_)), "{e:?}");
    }

    #[test]
    fn settings_need_the_profile_and_are_checked_before_any_write() {
        let mut db = FakeDb::new();
        let e = w(&mut db, P, PSTATE, "1").unwrap_err();
        assert!(matches!(e, SysError::NotFound(_)), "{e:?}");
        w(&mut db, P, PROFILE_MARKER, "1").unwrap();
        let saves = db.saves;
        w(&mut db, P, PSTATE, "1").unwrap();
        w(&mut db, P, FRL, "237").unwrap();
        assert_eq!(db.profiles[P].user[&PSTATE], 1);
        assert_eq!(db.profiles[P].user[&FRL], 237);
        assert!(db.saves > saves, "every write is persisted");
        for (setting, value) in [
            (PSTATE, "6"),
            (FRL, "1024"),
            (PSTATE, ""),
            (PSTATE, "-1"),
            (PSTATE, "one"),
            (PSTATE, "4294967296"),
            (0x1234, "1"),
            (PROFILE_MARKER, "0"),
            (PROFILE_MARKER, "2"),
        ] {
            let e = w(&mut db, P, setting, value);
            assert!(
                matches!(e, Err(SysError::Other(_))),
                "{setting:#x}={value:?}: {e:?}"
            );
        }
        assert_eq!(db.profiles[P].user.len(), 2);
    }

    #[test]
    fn removing_a_setting_and_the_marker_of_our_own_profile() {
        let mut db = FakeDb::new();
        w(&mut db, P, PROFILE_MARKER, "1").unwrap();
        w(&mut db, P, PSTATE, "1").unwrap();
        remove_with(&mut db, P, PSTATE).unwrap();
        assert!(!db.profiles[P].user.contains_key(&PSTATE));
        remove_with(&mut db, P, PSTATE).unwrap(); // already absent
        remove_with(&mut db, P, PROFILE_MARKER).unwrap();
        assert!(!db.has(P));
        assert_eq!(db.exe_owner(FN_EXE).unwrap(), None);
        remove_with(&mut db, P, PROFILE_MARKER).unwrap(); // already gone
        remove_with(&mut db, "p0und-valorant", PSTATE).unwrap(); // no such profile
    }

    // ---- the guardrails ----

    #[test]
    fn the_base_and_global_profiles_and_unrelated_profiles_are_never_touched() {
        let mut db = FakeDb::new().with_game_profiles();
        let before = db.others();
        let names = [
            BASE,
            "Global",
            "global",
            GLOBAL,
            "",
            " ",
            "Chrome",
            "p0und-selftest",
            "Nope",
        ];
        for name in names {
            for setting in [PROFILE_MARKER, PSTATE] {
                assert!(
                    matches!(read_with(&db, name, setting), Err(SysError::Unsupported(_))),
                    "read {name:?} {setting}"
                );
                assert!(
                    matches!(
                        write_with(&mut db, &mut ok_backup(), true, name, setting, "1"),
                        Err(SysError::Unsupported(_))
                    ),
                    "write {name:?} {setting}"
                );
                // A profile that does not exist has nothing to remove (Ok),
                // but a reserved or unrelated one that exists is refused.
                let r = remove_with(&mut db, name, setting);
                if db.has(name) || name.trim().is_empty() || name.eq_ignore_ascii_case("global") {
                    assert!(
                        matches!(r, Err(SysError::Unsupported(_))),
                        "remove {name:?} {setting}: {r:?}"
                    );
                } else {
                    assert!(
                        r.is_ok() || matches!(r, Err(SysError::Unsupported(_))),
                        "remove {name:?} {setting}: {r:?}"
                    );
                }
            }
        }
        assert_eq!(db.others(), before);
        assert_eq!(db.saves, 0);
    }

    #[test]
    fn the_marker_is_for_our_own_profiles_only() {
        let mut db = FakeDb::new().with_game_profiles();
        for name in ["Fortnite", "Valorant"] {
            assert!(matches!(
                read_with(&db, name, PROFILE_MARKER),
                Err(SysError::Unsupported(_))
            ));
            assert!(matches!(
                w(&mut db, name, PROFILE_MARKER, "1"),
                Err(SysError::Unsupported(_))
            ));
            assert!(
                matches!(
                    remove_with(&mut db, name, PROFILE_MARKER),
                    Err(SysError::Unsupported(_))
                ),
                "a built-in profile is never deleted or unbound"
            );
            assert!(db.has(name));
            assert_eq!(db.profiles[name].exes.len(), 1);
        }
    }

    #[test]
    fn only_table_settings_are_ever_written_to_a_builtin_profile() {
        let mut db = FakeDb::new().with_game_profiles();
        for id in [0x1234, 1, 0xFFFF_FFFF] {
            assert!(w(&mut db, "Fortnite", id, "1").is_err());
        }
        assert!(db.profiles["Fortnite"].user.is_empty());
    }

    #[test]
    fn without_the_nvidia_driver_everything_is_a_clean_unsupported_error() {
        let mut db = FakeDb::new();
        db.unavailable = true;
        assert!(matches!(
            read_with(&db, P, PROFILE_MARKER),
            Err(SysError::Unsupported(_))
        ));
        assert!(matches!(
            w(&mut db, P, PROFILE_MARKER, "1"),
            Err(SysError::Unsupported(_))
        ));
        assert!(matches!(
            remove_with(&mut db, P, PROFILE_MARKER),
            Err(SysError::Unsupported(_))
        ));
    }

    // ---- the game's built-in profile ----

    #[test]
    fn a_predefined_value_reads_as_absent_and_a_user_value_as_a_number() {
        let mut db = FakeDb::new().with_game_profiles();
        // PSTATE is NVIDIA's predefined 4 in this profile: absent.
        assert_eq!(db.profiles["Fortnite"].effective(PSTATE), Some(4));
        assert_eq!(read_with(&db, "Fortnite", PSTATE).unwrap(), None);
        // The user sets it in Profile Inspector: now a number.
        db.profiles
            .get_mut("Fortnite")
            .unwrap()
            .user
            .insert(PSTATE, 3);
        assert_eq!(
            read_with(&db, "Fortnite", PSTATE).unwrap().as_deref(),
            Some("3")
        );
        // Not set anywhere in the profile (the base profile's 0 is not
        // reported either).
        assert_eq!(read_with(&db, "Fortnite", CACHE).unwrap(), None);
    }

    /// Count the backups a sequence of writes asks for.
    fn counted(
        db: &mut FakeDb,
        must_backup: bool,
        profile: &str,
        setting: u32,
        value: &str,
    ) -> Result<usize, SysError> {
        let mut n = 0;
        write_with(
            db,
            &mut || {
                n += 1;
                Ok(())
            },
            must_backup,
            profile,
            setting,
            value,
        )?;
        Ok(n)
    }

    #[test]
    fn the_database_is_backed_up_once_per_session_before_the_first_write_whatever_it_is() {
        // A built-in profile that ALREADY holds a user value (not pristine):
        // the first write of the session still backs up, later ones do not.
        let mut db = FakeDb::new().with_game_profiles();
        db.profiles
            .get_mut("Fortnite")
            .unwrap()
            .user
            .insert(CACHE, 5);
        assert_eq!(counted(&mut db, true, "Fortnite", PSTATE, "1").unwrap(), 1);
        assert_eq!(counted(&mut db, false, "Fortnite", FRL, "120").unwrap(), 0);
        assert_eq!(counted(&mut db, false, "Fortnite", PSTATE, "2").unwrap(), 0);

        // Our own profile that already exists (a reused profile): a setting
        // write is the session's first write and backs up too.
        let mut db = FakeDb::new();
        w(&mut db, P, PROFILE_MARKER, "1").unwrap();
        assert_eq!(counted(&mut db, true, P, PSTATE, "1").unwrap(), 1);
        assert_eq!(counted(&mut db, false, P, FRL, "120").unwrap(), 0);

        // The marker of an existing profile, as the session's first write.
        assert_eq!(counted(&mut db, true, P, PROFILE_MARKER, "1").unwrap(), 1);
        // Creating the profile as the first write: exactly one backup.
        let mut db = FakeDb::new();
        assert_eq!(counted(&mut db, true, P, PROFILE_MARKER, "1").unwrap(), 1);
        assert!(db.has(P));
    }

    #[test]
    fn a_failing_session_backup_refuses_the_write_and_changes_nothing() {
        for (profile, setting, builtin) in [("Fortnite", PSTATE, true), (P, PROFILE_MARKER, false)]
        {
            let mut db = if builtin {
                FakeDb::new().with_game_profiles()
            } else {
                FakeDb::new()
            };
            let before = db.others();
            let e = write_with(
                &mut db,
                &mut || Err("no space".into()),
                true,
                profile,
                setting,
                "1",
            )
            .unwrap_err();
            assert!(
                matches!(e, SysError::Io(ref m) if m.contains("no space")),
                "{e:?}"
            );
            assert_eq!(db.others(), before);
            assert!(!db.has(P));
            assert_eq!(db.saves, 0);
        }
    }

    #[test]
    fn a_refused_write_takes_no_backup() {
        // Stale target, reserved and unknown profiles are refused before any
        // backup is asked for.
        let mut db = FakeDb::new().with_game_profiles();
        for (profile, setting) in [
            (BASE, PSTATE),
            ("Chrome", PSTATE),
            (P, PROFILE_MARKER), // the exe is owned by a built-in profile now
            ("Fortnite", 0x1234),
        ] {
            let r = write_with(
                &mut db,
                &mut || panic!("no backup for a refused write: {profile} {setting}"),
                true,
                profile,
                setting,
                "1",
            );
            assert!(r.is_err(), "{profile} {setting}");
        }
    }

    #[test]
    fn backup_session_reset_arms_the_next_write() {
        BACKED_UP.store(true, Ordering::SeqCst);
        backup_session_reset();
        assert!(!BACKED_UP.load(Ordering::SeqCst));
    }

    #[test]
    fn a_profile_that_is_the_base_profile_under_another_name_is_refused() {
        // Same driver handle as the base profile, different name; it also owns
        // a game executable, so only the handle comparison can stop it.
        let mut db = FakeDb::new();
        db.profiles.insert(
            "Legacy Base".into(),
            FakeProfile::builtin(FN_EXE, &[(PSTATE, 4)]),
        );
        db.base_aliases.push("Legacy Base".into());
        let before = db.others();
        for setting in [PSTATE, CACHE] {
            assert!(matches!(
                read_with(&db, "Legacy Base", setting),
                Err(SysError::Unsupported(_))
            ));
            assert!(matches!(
                write_with(&mut db, &mut ok_backup(), true, "Legacy Base", setting, "1"),
                Err(SysError::Unsupported(_))
            ));
            assert!(matches!(
                remove_with(&mut db, "Legacy Base", setting),
                Err(SysError::Unsupported(_))
            ));
        }
        let e = resolve_target(&db, Game::Fortnite).unwrap_err();
        assert!(matches!(e, DrsError::ExeBoundElsewhere { .. }), "{e:?}");
        assert!(crate::nvdrs::check_target(&db, "Legacy Base").is_err());
        assert_eq!(db.others(), before);
        assert_eq!(db.saves, 0);
        // A real built-in game profile with a different handle is fine.
        let db = FakeDb::new().with_game_profiles();
        assert!(crate::nvdrs::check_target(&db, "Fortnite").is_ok());
    }

    #[test]
    fn resolve_target_finds_the_owner_or_falls_back_to_our_own_profile() {
        let db = FakeDb::new().with_game_profiles();
        assert_eq!(
            resolve_target(&db, Game::Fortnite).unwrap(),
            Target::Owner("Fortnite".into())
        );
        assert_eq!(
            resolve_target(&db, Game::Valorant).unwrap(),
            Target::Owner("Valorant".into())
        );
        let db = FakeDb::new();
        assert_eq!(
            resolve_target(&db, Game::Fortnite).unwrap(),
            Target::CreateOwn {
                name: P.into(),
                exists: false
            }
        );
        // Our own profile from an earlier run owns the exe: it is the owner.
        let mut db = FakeDb::new();
        w(&mut db, P, PROFILE_MARKER, "1").unwrap();
        assert_eq!(
            resolve_target(&db, Game::Fortnite).unwrap(),
            Target::Owner(P.into())
        );
        // Our profile exists but is not bound: create/bind it.
        db.profiles.get_mut(P).unwrap().exes.clear();
        assert_eq!(
            resolve_target(&db, Game::Fortnite).unwrap(),
            Target::CreateOwn {
                name: P.into(),
                exists: true
            }
        );
    }

    #[test]
    fn an_exe_owned_by_the_base_or_global_profile_is_refused_as_the_target() {
        for reserved in [BASE, GLOBAL] {
            let mut db = FakeDb::new();
            db.profiles
                .get_mut(reserved)
                .unwrap()
                .exes
                .push(FN_EXE.to_lowercase());
            let e = resolve_target(&db, Game::Fortnite).unwrap_err();
            assert!(
                matches!(e, DrsError::ExeBoundElsewhere { ref profile, .. } if profile == reserved),
                "{e:?}"
            );
            // And a write naming it is refused too.
            assert!(w(&mut db, reserved, PSTATE, "1").is_err());
        }
    }

    // ---- through the journal ----

    /// `SystemState` over the fake database, so the engine and journal run
    /// the real tweak specs against it. Counts the backups taken.
    struct FakeSystem {
        db: FakeDb,
        backups: usize,
        first: bool,
    }

    impl FakeSystem {
        fn new(db: FakeDb) -> FakeSystem {
            FakeSystem {
                db,
                backups: 0,
                first: true,
            }
        }
    }

    impl SystemState for FakeSystem {
        fn read(&self, k: &StateKey) -> Result<Option<String>, SysError> {
            match k {
                StateKey::NvDrs { profile, setting } => read_with(&self.db, profile, *setting),
                other => panic!("unexpected {other:?}"),
            }
        }
        fn write(&mut self, k: &StateKey, v: &str) -> Result<(), SysError> {
            match k {
                StateKey::NvDrs { profile, setting } => {
                    let first = std::mem::replace(&mut self.first, false);
                    let backups = &mut self.backups;
                    write_with(
                        &mut self.db,
                        &mut || {
                            *backups += 1;
                            Ok(())
                        },
                        first,
                        profile,
                        *setting,
                        v,
                    )
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        fn remove(&mut self, k: &StateKey) -> Result<(), SysError> {
            match k {
                StateKey::NvDrs { profile, setting } => {
                    remove_with(&mut self.db, profile, *setting)
                }
                other => panic!("unexpected {other:?}"),
            }
        }
    }

    fn temp_journal(tag: &str) -> (std::path::PathBuf, Journal) {
        let dir = std::env::temp_dir().join(format!("p0und-nvdrs-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let j = Journal::open(&dir).unwrap();
        (dir, j)
    }

    fn session(game: Game) -> Scope {
        Scope::Session { game }
    }

    #[test]
    fn a_builtin_game_profile_is_restored_exactly_and_never_created_or_deleted() {
        let (dir, mut j) = temp_journal("builtin");
        let mut db = FakeDb::new().with_game_profiles();
        // The user's own value for CACHE, and a predefined PSTATE of 4.
        db.profiles
            .get_mut("Fortnite")
            .unwrap()
            .user
            .insert(CACHE, 5);
        let mut sys = FakeSystem::new(db);
        let before = sys.db.others();
        let cfg = NvProfileConfig {
            frame_cap: 237,
            include_low_latency: false,
        };
        let spec = nvidia_profile_tweak_for(Game::Fortnite, "Fortnite", &cfg).unwrap();
        assert_eq!(
            spec.sets.len(),
            3,
            "power mode, frame cap, shader cache; no marker"
        );
        Engine::new(&mut sys, &mut j)
            .apply(&spec, session(Game::Fortnite))
            .unwrap();
        let p = &sys.db.profiles["Fortnite"];
        assert_eq!(p.user[&PSTATE], 1);
        assert_eq!(p.user[&FRL], 237);
        assert_eq!(p.user[&CACHE], u32::MAX);
        assert_eq!(sys.backups, 1, "backed up before the first write");

        let rep = Engine::new(&mut sys, &mut j).revert_where(|_| true);
        assert_eq!((rep.reverted, rep.failed.len()), (3, 0), "{rep:?}");
        let p = &sys.db.profiles["Fortnite"];
        // PSTATE and FRL had no user value: the override is gone and the
        // predefined value applies again.
        assert!(!p.user.contains_key(&PSTATE));
        assert_eq!(p.effective(PSTATE), Some(4));
        assert!(!p.user.contains_key(&FRL));
        // The user's own CACHE value is back exactly.
        assert_eq!(p.user[&CACHE], 5);
        // The profile itself and its binding are untouched, and so is every
        // other profile, base and global included.
        assert!(sys.db.has("Fortnite"));
        assert_eq!(p.exes, vec![FN_EXE.to_lowercase()]);
        assert!(!sys.db.has("p0und-fortnite"));
        assert!(j.pending().is_empty());
        let mut expect = before;
        // `others` includes Fortnite itself: compare everything else.
        expect = expect
            .lines()
            .filter(|l| !l.starts_with("Fortnite:"))
            .collect::<Vec<_>>()
            .join("\n");
        let now = sys
            .db
            .others()
            .lines()
            .filter(|l| !l.starts_with("Fortnite:"))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(now, expect);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_crash_after_apply_to_a_builtin_profile_is_cleaned_up_by_the_journal() {
        let (dir, mut j) = temp_journal("builtin-crash");
        let mut sys = FakeSystem::new(FakeDb::new().with_game_profiles());
        let spec =
            nvidia_profile_tweak_for(Game::Valorant, "Valorant", &NvProfileConfig::default())
                .unwrap();
        Engine::new(&mut sys, &mut j)
            .apply(&spec, session(Game::Valorant))
            .unwrap();
        assert_eq!(sys.db.profiles["Valorant"].user[&PSTATE], 1);
        drop(j);
        let mut j = Journal::open(&dir).unwrap();
        let rep = Engine::new(&mut sys, &mut j)
            .revert_where(|e| matches!(e.scope, Scope::Session { .. }));
        assert!(rep.failed.is_empty(), "{rep:?}");
        assert!(sys.db.profiles["Valorant"].user.is_empty());
        assert_eq!(sys.db.profiles["Valorant"].effective(THREADED), Some(1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_catalogue_profile_tweak_for_our_own_profile_applies_and_reverts() {
        let (dir, mut j) = temp_journal("revert");
        let mut sys = FakeSystem::new(FakeDb::new());
        let spec = nvidia_profile_tweak(
            Game::Fortnite,
            &NvProfileConfig {
                frame_cap: 237,
                include_low_latency: false,
            },
        );
        Engine::new(&mut sys, &mut j)
            .apply(&spec, session(Game::Fortnite))
            .unwrap();
        let p = &sys.db.profiles[&profile_name(Game::Fortnite)];
        assert_eq!(p.user[&PSTATE], 1);
        assert_eq!(p.user[&FRL], 237);
        assert_eq!(p.user[&CACHE], u32::MAX);
        assert_eq!(p.exes, vec![FN_EXE.to_lowercase()]);
        assert_eq!(sys.backups, 1, "one backup, at the creation");

        let rep = Engine::new(&mut sys, &mut j).revert_where(|_| true);
        assert_eq!((rep.reverted, rep.failed.len()), (4, 0), "{rep:?}");
        assert!(
            !sys.db.has(&profile_name(Game::Fortnite)),
            "profile removed again"
        );
        assert!(sys.db.has(BASE) && sys.db.has(GLOBAL));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_crash_after_creating_our_own_profile_is_cleaned_up_by_the_journal() {
        let (dir, mut j) = temp_journal("crash");
        let mut sys = FakeSystem::new(FakeDb::new());
        let spec = nvidia_profile_tweak(Game::Valorant, &NvProfileConfig::default());
        Engine::new(&mut sys, &mut j)
            .apply(&spec, session(Game::Valorant))
            .unwrap();
        assert!(sys.db.has(&profile_name(Game::Valorant)));
        drop(j);
        let mut j = Journal::open(&dir).unwrap();
        let rep = Engine::new(&mut sys, &mut j)
            .revert_where(|e| matches!(e.scope, Scope::Session { .. }));
        assert!(rep.failed.is_empty(), "{rep:?}");
        assert!(!sys.db.has(&profile_name(Game::Valorant)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn our_own_profile_that_already_existed_survives_the_revert_with_its_own_values() {
        let (dir, mut j) = temp_journal("existing");
        let mut db = FakeDb::new();
        w(&mut db, P, PROFILE_MARKER, "1").unwrap();
        w(&mut db, P, PSTATE, "4").unwrap();
        let mut sys = FakeSystem::new(db);
        let spec = nvidia_profile_tweak(Game::Fortnite, &NvProfileConfig::default());
        Engine::new(&mut sys, &mut j)
            .apply(&spec, session(Game::Fortnite))
            .unwrap();
        assert_eq!(sys.db.profiles[P].user[&PSTATE], 1);
        Engine::new(&mut sys, &mut j).revert_where(|_| true);
        assert!(sys.db.has(P));
        assert_eq!(sys.db.profiles[P].user[&PSTATE], 4);
        assert!(!sys.db.profiles[P].user.contains_key(&CACHE));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_stale_own_profile_tweak_is_refused_and_its_journal_entries_revert_cleanly() {
        let (dir, mut j) = temp_journal("refused");
        let mut sys = FakeSystem::new(FakeDb::new().with_game_profiles());
        let spec = nvidia_profile_tweak(Game::Fortnite, &NvProfileConfig::default());
        let before = sys.db.others();
        let r = Engine::new(&mut sys, &mut j).apply(&spec, session(Game::Fortnite));
        assert!(r.is_err());
        // The failed marker is journalled with an absent original; reverting
        // it removes a profile that does not exist, which is fine.
        let rep = Engine::new(&mut sys, &mut j).revert_where(|_| true);
        assert!(rep.failed.is_empty(), "{rep:?}");
        assert!(!sys.db.has(P));
        assert_eq!(sys.db.others(), before);
        assert!(j.pending().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn keys_for_the_base_profile_cannot_even_be_built_and_builtin_game_profiles_can() {
        assert!(nvdrs_key(BASE, PSTATE).is_err());
        assert!(nvdrs_key("Global", PSTATE).is_err());
        assert!(nvdrs_key("Fortnite", PSTATE).is_ok());
        assert!(nvdrs_key("Fortnite", PROFILE_MARKER).is_err());
        assert!(nvdrs_key(P, PROFILE_MARKER).is_ok());
    }
}
