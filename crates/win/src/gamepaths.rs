//! Where the games keep their `GameUserSettings.ini`.
//!
//! Locations only: nothing here opens or modifies a file, and nothing looks at
//! a game process. Paths come from `%LOCALAPPDATA%`; the app's own
//! `P0UND_DATA_DIR` override does not apply to them.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

const INI_NAME: &str = "GameUserSettings.ini";

fn local_app_data() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// `<dir>\GameUserSettings.ini` if that is an existing file.
fn ini_in(dir: &Path) -> Option<PathBuf> {
    let f = dir.join(INI_NAME);
    f.is_file().then_some(f)
}

/// Fortnite's `...\FortniteGame\Saved\Config\WindowsClient\GameUserSettings.ini`
/// under `%LOCALAPPDATA%`, if the file exists.
pub fn fortnite_config() -> Option<PathBuf> {
    fortnite_config_in(&local_app_data()?)
}

/// [`fortnite_config`] with an explicit `%LOCALAPPDATA%` root (for tests).
pub fn fortnite_config_in(local: &Path) -> Option<PathBuf> {
    ini_in(
        &local
            .join("FortniteGame")
            .join("Saved")
            .join("Config")
            .join("WindowsClient"),
    )
}

/// True for an account folder name: `<uuid>-<shard>`, where the uuid is
/// 8-4-4-4-12 hex digits and the shard is 2 to 8 ASCII letters (either case)
/// (`...-ap`, `...-eu`). Other folders next to them (named profiles, crash
/// reports, `Windows`, `WindowsClient`) never match.
fn is_account_folder(name: &str) -> bool {
    let parts: Vec<&str> = name.split('-').collect();
    let [a, b, c, d, e, shard] = parts[..] else {
        return false;
    };
    let hex = |s: &str, n: usize| s.len() == n && s.bytes().all(|x| x.is_ascii_hexdigit());
    hex(a, 8)
        && hex(b, 4)
        && hex(c, 4)
        && hex(d, 4)
        && hex(e, 12)
        && (2..=8).contains(&shard.len())
        && shard.bytes().all(|x| x.is_ascii_alphabetic())
}

/// Every Valorant config candidate, most recently modified first.
///
/// Candidates are `<account>\WindowsClient\GameUserSettings.ini` for each
/// account folder (see [`is_account_folder`]) under
/// `%LOCALAPPDATA%\VALORANT\Saved\Config`. Every `Windows\` folder is
/// ignored: those hold stale copies from before the Unreal Engine 5 move. The
/// machine-level `Config\WindowsClient\GameUserSettings.ini` is returned
/// only when no account folder has one.
pub fn valorant_configs() -> Vec<PathBuf> {
    local_app_data()
        .map(|l| valorant_configs_in(&l))
        .unwrap_or_default()
}

/// [`valorant_configs`] with an explicit `%LOCALAPPDATA%` root (for tests).
pub fn valorant_configs_in(local: &Path) -> Vec<PathBuf> {
    let base = local.join("VALORANT").join("Saved").join("Config");
    let mut found: Vec<(SystemTime, PathBuf)> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&base) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let is_account = name.to_str().is_some_and(is_account_folder);
            if !is_account || !entry.path().is_dir() {
                continue;
            }
            if let Some(f) = ini_in(&entry.path().join("WindowsClient")) {
                let modified = std::fs::metadata(&f)
                    .and_then(|m| m.modified())
                    .unwrap_or(SystemTime::UNIX_EPOCH);
                found.push((modified, f));
            }
        }
    }
    if found.is_empty() {
        return ini_in(&base.join("WindowsClient")).into_iter().collect();
    }
    // Newest first; the path breaks ties so the order is deterministic.
    found.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    found.into_iter().map(|(_, p)| p).collect()
}

/// The most recently modified Valorant config, if any.
pub fn valorant_config() -> Option<PathBuf> {
    valorant_configs().into_iter().next()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::fs::OpenOptions;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::{Duration, SystemTime};

    const U1: &str = "00000000-0000-4000-8000-000000000001-ap";
    const U2: &str = "00000000-0000-4000-8000-000000000002-eu";
    const U3: &str = "00000000-0000-4000-8000-000000000003-na";

    struct Tmp(PathBuf);
    impl Tmp {
        fn new() -> Tmp {
            static N: AtomicU32 = AtomicU32::new(0);
            let p = std::env::temp_dir().join(format!(
                "p0und-gamepaths-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::SeqCst)
            ));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Tmp(p)
        }
        fn root(&self) -> &Path {
            &self.0
        }
        fn val(&self) -> PathBuf {
            self.0.join("VALORANT").join("Saved").join("Config")
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Create `<dir>\GameUserSettings.ini` with the given age (seconds in the past).
    fn ini_at(dir: &Path, age_secs: u64) -> PathBuf {
        fs::create_dir_all(dir).unwrap();
        let f = dir.join("GameUserSettings.ini");
        fs::write(&f, "[x]\n").unwrap();
        let t = SystemTime::now() - Duration::from_secs(age_secs);
        OpenOptions::new()
            .write(true)
            .open(&f)
            .unwrap()
            .set_modified(t)
            .unwrap();
        f
    }

    #[test]
    fn fortnite_config_found_when_file_exists() {
        let t = Tmp::new();
        assert_eq!(fortnite_config_in(t.root()), None);
        let dir = t
            .root()
            .join("FortniteGame")
            .join("Saved")
            .join("Config")
            .join("WindowsClient");
        // A folder in the file's place does not count.
        fs::create_dir_all(dir.join("GameUserSettings.ini")).unwrap();
        assert_eq!(fortnite_config_in(t.root()), None);
        fs::remove_dir_all(dir.join("GameUserSettings.ini")).unwrap();
        let f = ini_at(&dir, 5);
        assert_eq!(fortnite_config_in(t.root()), Some(f));
    }

    #[test]
    fn valorant_picks_newest_of_three_accounts_newest_first() {
        let t = Tmp::new();
        let a = ini_at(&t.val().join(U1).join("WindowsClient"), 3000);
        let b = ini_at(&t.val().join(U2).join("WindowsClient"), 100);
        let c = ini_at(&t.val().join(U3).join("WindowsClient"), 2000);
        assert_eq!(valorant_configs_in(t.root()), vec![b, c, a]);
    }

    #[test]
    fn valorant_ignores_every_windows_folder_even_when_newer() {
        let t = Tmp::new();
        let a = ini_at(&t.val().join(U1).join("WindowsClient"), 3000);
        let b = ini_at(&t.val().join(U2).join("WindowsClient"), 2000);
        // Stale pre-UE5 copies, newer than everything else.
        ini_at(&t.val().join(U1).join("Windows"), 1);
        ini_at(&t.val().join(U2).join("Windows"), 2);
        ini_at(&t.val().join("Windows"), 3);
        assert_eq!(valorant_configs_in(t.root()), vec![b, a]);
    }

    #[test]
    fn valorant_ignores_folders_whose_name_does_not_match() {
        let t = Tmp::new();
        let a = ini_at(&t.val().join(U1).join("WindowsClient"), 3000);
        for bad in [
            "Someone-00000000000000000000000000000009-ap",
            "00000000-0000-4000-8000-000000000009",
            "00000000-0000-4000-8000-00000000000g-ap",
            "00000000-0000-4000-8000-000000000009-a",
            "00000000-0000-4000-8000-000000000009-abcdefghi",
            "00000000-0000-4000-8000-000000000009-ap-extra",
            "CrashReportClient",
        ] {
            ini_at(&t.val().join(bad).join("WindowsClient"), 1);
        }
        assert_eq!(valorant_configs_in(t.root()), vec![a]);
    }

    #[test]
    fn valorant_shard_match_is_case_insensitive() {
        let t = Tmp::new();
        let a = ini_at(
            &t.val()
                .join("00000000-0000-4000-8000-000000000009-AP")
                .join("WindowsClient"),
            10,
        );
        assert_eq!(valorant_configs_in(t.root()), vec![a]);
    }

    #[test]
    fn valorant_account_folder_without_the_file_is_skipped() {
        let t = Tmp::new();
        fs::create_dir_all(t.val().join(U1).join("WindowsClient")).unwrap();
        let b = ini_at(&t.val().join(U2).join("WindowsClient"), 50);
        assert_eq!(valorant_configs_in(t.root()), vec![b]);
    }

    #[test]
    fn valorant_top_level_is_a_last_resort_only() {
        let t = Tmp::new();
        let top = ini_at(&t.val().join("WindowsClient"), 1);
        assert_eq!(valorant_configs_in(t.root()), vec![top.clone()]);
        let a = ini_at(&t.val().join(U1).join("WindowsClient"), 9000);
        assert_eq!(valorant_configs_in(t.root()), vec![a]);
    }

    #[test]
    fn valorant_nothing_installed_is_empty() {
        let t = Tmp::new();
        assert!(valorant_configs_in(t.root()).is_empty());
        fs::create_dir_all(t.val()).unwrap();
        assert!(valorant_configs_in(t.root()).is_empty());
        // A stray file with an account-like name is not a folder.
        fs::write(t.val().join(U1), "x").unwrap();
        assert!(valorant_configs_in(t.root()).is_empty());
    }

    #[test]
    fn real_entry_points_do_not_panic() {
        // Only lists the real %LOCALAPPDATA% folders; asserts nothing about them.
        let _ = valorant_configs();
        let _ = valorant_config();
        let _ = fortnite_config();
    }
}
