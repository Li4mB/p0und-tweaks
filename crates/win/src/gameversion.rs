//! The installed game version, read from the launchers' own metadata files.
//!
//! Read-only: this opens plain files and nothing else. It never opens a game
//! process, never reads process memory and writes nothing. A missing or
//! garbled file gives `None` ("version unknown"); nothing here panics.
//!
//! Sources, in order (what exists on the dev PC is noted):
//!
//! - Fortnite: the Epic Games Launcher manifest
//!   `%ProgramData%\Epic\EpicGamesLauncher\Data\Manifests\*.item` whose
//!   `AppName` is `Fortnite` (`AppVersionString`, for example
//!   `++Fortnite+Release-43.00-CL-59596594-Windows`); else
//!   `%ProgramData%\Epic\UnrealEngineLauncher\LauncherInstalled.dat`
//!   (`InstallationList[].AppVersion`, same string).
//! - Valorant: Riot's `valorant.live.product_settings.yaml` has no version
//!   (only the install folder), so: the game's own log
//!   `%LOCALAPPDATA%\VALORANT\Saved\Logs\ShooterGame.log` line
//!   `CI server version: release-13.09-shipping-18-5804228` (else its
//!   `Branch:` line), which names the build of the LAST LAUNCH; else the
//!   release manifest id in `%ProgramData%\Riot Games\Metadata\valorant.live\
//!   valorant.live.ok` (`manifest-<id>`), which changes with every patch but is
//!   not human readable.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use p0und_core::game::Game;

/// Largest manifest or installed-list file read.
const MAX_JSON_BYTES: u64 = 1 << 20;
/// Largest `.ok` file read.
const MAX_OK_BYTES: u64 = 4 << 10;
/// How much of the start of the Valorant log is searched; the version lines
/// are written within the first few hundred lines.
const MAX_LOG_BYTES: u64 = 4 << 20;

/// `AppVersionString` of the manifest whose `AppName` is `app`
/// (case-insensitive). `BuildVersion` is the fallback when the first is
/// empty. `None` for anything that is not such a manifest.
pub fn parse_epic_manifest(json: &str, app: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(json.trim_start_matches('\u{feff}')).ok()?;
    let name = v.get("AppName")?.as_str()?;
    if !name.trim().eq_ignore_ascii_case(app.trim()) {
        return None;
    }
    ["AppVersionString", "BuildVersion"]
        .iter()
        .filter_map(|k| v.get(*k)?.as_str())
        .map(str::trim)
        .find(|s| !s.is_empty())
        .map(str::to_string)
}

/// `AppVersion` of the entry in `LauncherInstalled.dat` whose `AppName` is
/// `app` (case-insensitive).
pub fn parse_launcher_installed(json: &str, app: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(json.trim_start_matches('\u{feff}')).ok()?;
    v.get("InstallationList")?
        .as_array()?
        .iter()
        .find(|e| {
            e.get("AppName")
                .and_then(|n| n.as_str())
                .is_some_and(|n| n.trim().eq_ignore_ascii_case(app.trim()))
        })?
        .get("AppVersion")?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// The install folder (`product_install_full_path`) from Riot's
/// `*.product_settings.yaml`. That file carries no game version; the folder is
/// returned so callers can tell where the game lives.
pub fn parse_riot_product_settings(yaml: &str) -> Option<String> {
    yaml.lines().find_map(|l| {
        let rest = l
            .trim_start_matches('\u{feff}')
            .strip_prefix("product_install_full_path:")?;
        let v = rest.trim().trim_matches(['"', '\'']).trim();
        (!v.is_empty()).then(|| v.to_string())
    })
}

/// The release manifest id from a `valorant.live.ok` file: its first line is
/// the manifest URL (`.../releases/<ID>.manifest`). Returned as
/// `manifest-<ID>`.
pub fn parse_riot_ok(text: &str) -> Option<String> {
    let line = text
        .trim_start_matches('\u{feff}')
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())?;
    let file = line.rsplit('/').next()?;
    let id = file.strip_suffix(".manifest")?;
    let valid = !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric());
    valid.then(|| format!("manifest-{id}"))
}

/// The build named by Valorant's log: the `CI server version:` value
/// (`release-13.09-shipping-18-5804228`), else the `Branch:` value
/// (`release-13.09`).
pub fn parse_valorant_log(text: &str) -> Option<String> {
    let after = |marker: &str| {
        text.lines().find_map(|l| {
            let v = l[l.find(marker)? + marker.len()..].trim();
            (!v.is_empty() && !v.contains(char::is_whitespace)).then(|| v.to_string())
        })
    };
    after("CI server version:").or_else(|| after("Branch:"))
}

/// At most `cap` bytes from the start of `path`, as lossy UTF-8. `None` if the
/// file cannot be opened.
fn read_prefix(path: &Path, cap: u64) -> Option<String> {
    let mut buf = Vec::new();
    fs::File::open(path)
        .ok()?
        .take(cap)
        .read_to_end(&mut buf)
        .ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

/// The whole file if it is at most `cap` bytes; `None` if larger or unreadable.
fn read_small(path: &Path, cap: u64) -> Option<String> {
    if fs::metadata(path).ok()?.len() > cap {
        return None;
    }
    read_prefix(path, cap)
}

fn fortnite_version(program_data: &Path) -> Option<String> {
    let dir = program_data
        .join("Epic")
        .join("EpicGamesLauncher")
        .join("Data")
        .join("Manifests");
    let mut items: Vec<PathBuf> = fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.extension()
                .is_some_and(|x| x.eq_ignore_ascii_case("item"))
        })
        .collect();
    items.sort();
    let from_manifest = items.iter().find_map(|p| {
        let text = read_small(p, MAX_JSON_BYTES)?;
        parse_epic_manifest(&text, "Fortnite")
    });
    from_manifest.or_else(|| {
        let dat = program_data
            .join("Epic")
            .join("UnrealEngineLauncher")
            .join("LauncherInstalled.dat");
        parse_launcher_installed(&read_small(&dat, MAX_JSON_BYTES)?, "Fortnite")
    })
}

fn valorant_manifest_id(program_data: &Path) -> Option<String> {
    let ok = program_data
        .join("Riot Games")
        .join("Metadata")
        .join("valorant.live")
        .join("valorant.live.ok");
    parse_riot_ok(&read_small(&ok, MAX_OK_BYTES)?)
}

fn valorant_log_version(local_app_data: &Path) -> Option<String> {
    let log = local_app_data
        .join("VALORANT")
        .join("Saved")
        .join("Logs")
        .join("ShooterGame.log");
    parse_valorant_log(&read_prefix(&log, MAX_LOG_BYTES)?)
}

/// The installed version of `game` from the given roots (`%ProgramData%` and
/// `%LOCALAPPDATA%`; either may be absent). `None` when nothing readable names
/// a version.
pub fn installed_version_with(
    game: Game,
    program_data: Option<&Path>,
    local_app_data: Option<&Path>,
) -> Option<String> {
    match game {
        Game::Fortnite => fortnite_version(program_data?),
        Game::Valorant => local_app_data
            .and_then(valorant_log_version)
            .or_else(|| valorant_manifest_id(program_data?)),
        // Nothing is known about where an added game keeps its version.
        Game::Custom(_) => None,
    }
}

/// [`installed_version_with`] using only the `%ProgramData%` sources (the Epic
/// manifests; Valorant's release manifest id). For tests and callers that
/// have no `%LOCALAPPDATA%`.
pub fn installed_version_in(game: Game, program_data: &Path) -> Option<String> {
    installed_version_with(game, Some(program_data), None)
}

fn env_dir(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// The installed version of `game` on this PC, or `None` ("version unknown").
pub fn installed_version(game: Game) -> Option<String> {
    installed_version_with(
        game,
        env_dir("ProgramData").as_deref(),
        env_dir("LOCALAPPDATA").as_deref(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    struct Tmp(PathBuf);
    impl Tmp {
        fn new() -> Tmp {
            static N: AtomicU32 = AtomicU32::new(0);
            let p = std::env::temp_dir().join(format!(
                "p0und-gameversion-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::SeqCst)
            ));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Tmp(p)
        }
        fn put(&self, rel: &str, content: &str) -> PathBuf {
            let f = self.0.join(rel);
            fs::create_dir_all(f.parent().unwrap()).unwrap();
            fs::write(&f, content).unwrap();
            f
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const MANIFEST: &str = r#"{"FormatVersion":0,"AppName":"Fortnite","DisplayName":"Fortnite","AppVersionString":"++Fortnite+Release-99.01-CL-1234567-Windows","BuildVersion":""}"#;
    const CONTENT_MANIFEST: &str = r#"{"AppName":"0123456789abcdef0123456789abcdef","AppVersionString":"++Fortnite+Release-99.01-CL-1234567-Windows"}"#;
    const MANIFESTS: &str = "Epic/EpicGamesLauncher/Data/Manifests";
    const INSTALLED: &str = "Epic/UnrealEngineLauncher/LauncherInstalled.dat";
    const INSTALLED_DAT: &str = r#"{"InstallationList":[{"AppName":"other","AppVersion":"x"},{"AppName":"Fortnite","AppVersion":"++Fortnite+Release-98.00-CL-7-Windows"}]}"#;
    const OK: &str = "Riot Games/Metadata/valorant.live/valorant.live.ok";
    const OK_TEXT: &str =
        "https://example.invalid/channels/public/releases/AB12CD34EF56AB78.manifest\nen_US\nmature\nap\n";
    const LOG: &str = "Log file open, 01/01/27 00:00:00\n[2027.01.01-00.00.01:000][  0]LogShooter: Display: CI server version: release-99.09-shipping-18-1234567\n[2027.01.01-00.00.01:000][  0]LogShooter: Display: Branch: release-99.09\n[2027.01.01-00.00.01:000][  0]LogShooter: Display: Build version: 18\n";
    const LOG_PATH: &str = "VALORANT/Saved/Logs/ShooterGame.log";

    #[test]
    fn epic_manifest_parses_the_matching_app_only() {
        assert_eq!(
            parse_epic_manifest(MANIFEST, "Fortnite").as_deref(),
            Some("++Fortnite+Release-99.01-CL-1234567-Windows")
        );
        assert_eq!(
            parse_epic_manifest(MANIFEST, " fortnite ").as_deref(),
            Some("++Fortnite+Release-99.01-CL-1234567-Windows")
        );
        assert_eq!(parse_epic_manifest(CONTENT_MANIFEST, "Fortnite"), None);
    }

    #[test]
    fn epic_manifest_falls_back_to_build_version_and_tolerates_junk() {
        let m = r#"{"AppName":"Fortnite","AppVersionString":"  ","BuildVersion":" 5.0 "}"#;
        assert_eq!(parse_epic_manifest(m, "Fortnite").as_deref(), Some("5.0"));
        let bom = format!("\u{feff}{MANIFEST}");
        assert!(parse_epic_manifest(&bom, "Fortnite").is_some());
        for bad in [
            "",
            "{",
            "null",
            "[]",
            "{\"AppName\":3}",
            "{\"AppName\":\"Fortnite\"}",
            "{\"AppName\":\"Fortnite\",\"AppVersionString\":7}",
            "\u{0}\u{1}",
        ] {
            assert_eq!(parse_epic_manifest(bad, "Fortnite"), None, "{bad:?}");
        }
    }

    #[test]
    fn launcher_installed_finds_the_game() {
        assert_eq!(
            parse_launcher_installed(INSTALLED_DAT, "fortnite").as_deref(),
            Some("++Fortnite+Release-98.00-CL-7-Windows")
        );
        assert_eq!(parse_launcher_installed(INSTALLED_DAT, "Valorant"), None);
        for bad in [
            "",
            "{}",
            "{\"InstallationList\":3}",
            "{\"InstallationList\":[{}]}",
            "nope",
        ] {
            assert_eq!(parse_launcher_installed(bad, "Fortnite"), None, "{bad:?}");
        }
    }

    #[test]
    fn riot_product_settings_gives_the_install_folder_not_a_version() {
        let y = "auto_patching_enabled_by_player: false\nproduct_install_full_path: \"D:/Games/Riot/VALORANT/live\"\nproduct_install_root: \"D:/Games/Riot\"\n";
        assert_eq!(
            parse_riot_product_settings(y).as_deref(),
            Some("D:/Games/Riot/VALORANT/live")
        );
        for bad in [
            "",
            "garbage",
            "product_install_full_path:\n",
            "product_install_full_path: \"\"",
        ] {
            assert_eq!(parse_riot_product_settings(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn riot_ok_gives_the_manifest_id() {
        assert_eq!(
            parse_riot_ok(OK_TEXT).as_deref(),
            Some("manifest-AB12CD34EF56AB78")
        );
        assert_eq!(
            parse_riot_ok("\r\n  https://x.invalid/a/B9.manifest\r\nen_US").as_deref(),
            Some("manifest-B9")
        );
        for bad in [
            "",
            "\n\n",
            "en_US",
            "https://x.invalid/a/.manifest",
            "https://x.invalid/a/b c.manifest",
            "https://x.invalid/a/b.txt",
        ] {
            assert_eq!(parse_riot_ok(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn valorant_log_prefers_the_ci_version_then_the_branch() {
        assert_eq!(
            parse_valorant_log(LOG).as_deref(),
            Some("release-99.09-shipping-18-1234567")
        );
        let branch_only = "x\nLogShooter: Display: Branch: release-99.09\n";
        assert_eq!(
            parse_valorant_log(branch_only).as_deref(),
            Some("release-99.09")
        );
        for bad in [
            "",
            "no markers here",
            "Branch:\n",
            "CI server version:   \n",
            "Branch: two words\n",
        ] {
            assert_eq!(parse_valorant_log(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn fortnite_reads_the_manifest_then_the_installed_list() {
        let t = Tmp::new();
        assert_eq!(installed_version_in(Game::Fortnite, &t.0), None);
        t.put(INSTALLED, INSTALLED_DAT);
        assert_eq!(
            installed_version_in(Game::Fortnite, &t.0).as_deref(),
            Some("++Fortnite+Release-98.00-CL-7-Windows")
        );
        t.put(&format!("{MANIFESTS}/A.item"), CONTENT_MANIFEST);
        t.put(&format!("{MANIFESTS}/B.item"), MANIFEST);
        t.put(&format!("{MANIFESTS}/C.txt"), "junk");
        assert_eq!(
            installed_version_in(Game::Fortnite, &t.0).as_deref(),
            Some("++Fortnite+Release-99.01-CL-1234567-Windows")
        );
    }

    #[test]
    fn fortnite_garbled_files_give_none_without_panic() {
        let t = Tmp::new();
        t.put(&format!("{MANIFESTS}/A.item"), "{ not json");
        t.put(&format!("{MANIFESTS}/B.item"), "\u{0}\u{0}");
        t.put(INSTALLED, "[[[");
        assert_eq!(installed_version_in(Game::Fortnite, &t.0), None);
        // A folder where a file should be.
        let t2 = Tmp::new();
        fs::create_dir_all(t2.0.join(MANIFESTS).join("X.item")).unwrap();
        fs::create_dir_all(t2.0.join(INSTALLED)).unwrap();
        assert_eq!(installed_version_in(Game::Fortnite, &t2.0), None);
    }

    #[test]
    fn valorant_uses_the_log_then_the_release_manifest_id() {
        let t = Tmp::new();
        assert_eq!(
            installed_version_with(Game::Valorant, Some(&t.0), Some(&t.0)),
            None
        );
        t.put(OK, OK_TEXT);
        assert_eq!(
            installed_version_in(Game::Valorant, &t.0).as_deref(),
            Some("manifest-AB12CD34EF56AB78")
        );
        // No %LOCALAPPDATA%: still the manifest id.
        assert_eq!(
            installed_version_with(Game::Valorant, Some(&t.0), None).as_deref(),
            Some("manifest-AB12CD34EF56AB78")
        );
        t.put(LOG_PATH, LOG);
        assert_eq!(
            installed_version_with(Game::Valorant, Some(&t.0), Some(&t.0)).as_deref(),
            Some("release-99.09-shipping-18-1234567")
        );
        // A log without version lines falls back to the manifest id.
        t.put(LOG_PATH, "Log file open\nLogInit: nothing useful\n");
        assert_eq!(
            installed_version_with(Game::Valorant, Some(&t.0), Some(&t.0)).as_deref(),
            Some("manifest-AB12CD34EF56AB78")
        );
    }

    #[test]
    fn no_roots_means_unknown() {
        assert_eq!(installed_version_with(Game::Fortnite, None, None), None);
        assert_eq!(installed_version_with(Game::Valorant, None, None), None);
    }

    #[test]
    fn oversized_files_are_skipped() {
        let t = Tmp::new();
        let big = format!("{MANIFEST}{}", " ".repeat(MAX_JSON_BYTES as usize + 1));
        t.put(&format!("{MANIFESTS}/A.item"), &big);
        assert_eq!(installed_version_in(Game::Fortnite, &t.0), None);
    }
}
