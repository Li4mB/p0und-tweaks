//! Starting a game the way its own shortcut does.
//!
//! The app never creates a game's process itself. It finds the shortcut the
//! game's launcher put on this PC and hands it to Windows Explorer, which is
//! exactly what a double click on that shortcut does. Explorer (not this
//! app) starts the launcher, the launcher starts the game, and this app
//! never holds a handle to either.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use p0und_core::game::Game;

/// Fortnite's address in the Epic Games launcher, as Epic's own desktop
/// shortcut has it. Used when that shortcut has been deleted.
pub const FORTNITE_ADDRESS: &str =
    "com.epicgames.launcher://apps/fn%3A4fe75bbc5a674f4f9b356b5c90567da5%3AFortnite?action=launch&silent=true";

/// How many folders below a start folder the search looks into (the Start
/// menu keeps shortcuts one or two levels down).
const SEARCH_DEPTH: usize = 2;

/// What gets handed to Explorer to start a game.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// The shortcut the game's launcher installed.
    Shortcut(PathBuf),
    /// A launcher address (`com.epicgames.launcher://...`).
    Address(&'static str),
    /// The program of a game the user added.
    Program(PathBuf),
}

/// File names (lower case) of the shortcut a game's launcher installs.
fn shortcut_names(game: Game) -> &'static [&'static str] {
    match game {
        Game::Fortnite => &["fortnite.url", "fortnite.lnk"],
        Game::Valorant => &["valorant.lnk"],
        // An added game starts from the program that was picked.
        Game::Custom(_) => &[],
    }
}

/// The game's shortcut: the first file with exactly the launcher's name
/// (any letter case) in `dirs`, searched in order and a little way down.
pub fn find_shortcut(game: Game, dirs: &[PathBuf]) -> Option<PathBuf> {
    let names = shortcut_names(game);
    dirs.iter()
        .find_map(|dir| find_in(dir, names, SEARCH_DEPTH))
}

fn find_in(dir: &Path, names: &[&str], depth: usize) -> Option<PathBuf> {
    let mut files = Vec::new();
    let mut folders = Vec::new();
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        match entry.file_type() {
            Ok(t) if t.is_dir() => folders.push(path),
            Ok(_) => files.push(path),
            Err(_) => {}
        }
    }
    files.sort();
    folders.sort();
    let hit = files.into_iter().find(|f| {
        f.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| names.contains(&n.to_lowercase().as_str()))
    });
    if hit.is_some() || depth == 0 {
        return hit;
    }
    folders
        .iter()
        .find_map(|sub| find_in(sub, names, depth - 1))
}

/// What to start for `game`: its shortcut if one is found in `dirs`, else
/// its launcher address if it has one.
///
/// An added game starts from the program that was picked for it, as long as
/// that file is still there; `dirs` plays no part.
pub fn target(game: Game, dirs: &[PathBuf]) -> Option<Target> {
    if let Game::Custom(id) = game {
        let program = PathBuf::from(p0und_core::games::find(id)?.path);
        return program.is_file().then_some(Target::Program(program));
    }
    find_shortcut(game, dirs)
        .map(Target::Shortcut)
        .or(match game {
            Game::Fortnite => Some(Target::Address(FORTNITE_ADDRESS)),
            Game::Valorant | Game::Custom(_) => None,
        })
}

/// The command that starts `target`: Explorer with the target as its one
/// argument. No shell string is built, so nothing in a path can be read as
/// a command.
pub fn start_command(target: &Target, windows_dir: &Path) -> (PathBuf, Vec<OsString>) {
    let arg = match target {
        Target::Shortcut(path) | Target::Program(path) => path.clone().into_os_string(),
        Target::Address(address) => OsString::from(address),
    };
    (windows_dir.join("explorer.exe"), vec![arg])
}

/// Whether `game` can be started from here: its shortcut or address is
/// known.
pub fn can_start(game: Game) -> bool {
    target(game, &crate::paths::shortcut_dirs()).is_some()
}

/// Start `game` through Explorer. Returns once Explorer has been asked;
/// whether the game then appears is seen from the process list as always.
pub fn start(game: Game) -> io::Result<()> {
    let Some(target) = target(game, &crate::paths::shortcut_dirs()) else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            match game {
                Game::Custom(_) => "the game's program is no longer where it was",
                _ => "the game's shortcut was not found on this PC",
            },
        ));
    };
    let windows_dir = crate::paths::system_directory()?
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| io::Error::other("the Windows folder is unknown"))?;
    let (program, args) = start_command(&target, &windows_dir);
    // The child is Explorer, which hands over to the running shell and
    // exits; its handle is closed at once and nothing is waited for.
    Command::new(program).args(args).spawn().map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;
    use p0und_core::game::Game;
    use std::path::{Path, PathBuf};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> TempDir {
            let p = std::env::temp_dir().join(format!("p0und-launch-{}-{tag}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            TempDir(p)
        }
        fn file(&self, rel: &str) -> PathBuf {
            let p = self.0.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, b"x").unwrap();
            p
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_shortcut_is_found_by_its_exact_name_in_any_letter_case() {
        let d = TempDir::new("exact");
        let want = d.file("Riot Games/VALORANT.lnk");
        d.file("Riot Games/Riot Client.lnk");
        assert_eq!(
            find_shortcut(Game::Valorant, std::slice::from_ref(&d.0)),
            Some(want)
        );
        assert_eq!(
            find_shortcut(Game::Fortnite, std::slice::from_ref(&d.0)),
            None
        );
    }

    #[test]
    fn a_file_that_only_mentions_the_game_is_not_its_shortcut() {
        let d = TempDir::new("mention");
        d.file("ToX Fortnite Optimizer Installer.lnk");
        d.file("Fortnite Tracker.url");
        d.file("fortnite.txt");
        assert_eq!(
            find_shortcut(Game::Fortnite, std::slice::from_ref(&d.0)),
            None
        );
        let real = d.file("Fortnite.url");
        assert_eq!(
            find_shortcut(Game::Fortnite, std::slice::from_ref(&d.0)),
            Some(real)
        );
    }

    #[test]
    fn folders_are_searched_in_the_order_given_and_missing_ones_are_skipped() {
        let (a, b) = (TempDir::new("first"), TempDir::new("second"));
        let in_b = b.file("VALORANT.lnk");
        let missing = a.0.join("not-there");
        assert_eq!(
            find_shortcut(Game::Valorant, &[missing.clone(), a.0.clone(), b.0.clone()]),
            Some(in_b)
        );
        let in_a = a.file("valorant.lnk");
        assert_eq!(
            find_shortcut(Game::Valorant, &[missing, a.0.clone(), b.0.clone()]),
            Some(in_a)
        );
    }

    #[test]
    fn the_search_does_not_wander_deep_into_a_folder_tree() {
        let d = TempDir::new("deep");
        d.file("a/b/c/d/e/VALORANT.lnk");
        assert_eq!(
            find_shortcut(Game::Valorant, std::slice::from_ref(&d.0)),
            None
        );
        let near = d.file("a/VALORANT.lnk");
        assert_eq!(
            find_shortcut(Game::Valorant, std::slice::from_ref(&d.0)),
            Some(near)
        );
    }

    #[test]
    fn fortnite_falls_back_to_its_launcher_address_and_valorant_has_no_fallback() {
        let d = TempDir::new("fallback");
        assert_eq!(
            target(Game::Fortnite, std::slice::from_ref(&d.0)),
            Some(Target::Address(FORTNITE_ADDRESS))
        );
        assert_eq!(target(Game::Valorant, std::slice::from_ref(&d.0)), None);
        let lnk = d.file("VALORANT.lnk");
        assert_eq!(
            target(Game::Valorant, std::slice::from_ref(&d.0)),
            Some(Target::Shortcut(lnk))
        );
        assert!(FORTNITE_ADDRESS.starts_with("com.epicgames.launcher://apps/"));
        assert!(FORTNITE_ADDRESS.contains("Fortnite"));
    }

    #[test]
    fn the_target_is_handed_to_explorer_as_one_argument() {
        let windows = Path::new("C:\\Windows");
        let lnk = PathBuf::from("C:\\ProgramData\\Start Menu\\Riot Games\\VALORANT.lnk");
        let (program, args) = start_command(&Target::Shortcut(lnk.clone()), windows);
        assert_eq!(program, windows.join("explorer.exe"));
        assert_eq!(args, vec![lnk.into_os_string()]);
        let (program, args) = start_command(&Target::Address(FORTNITE_ADDRESS), windows);
        assert_eq!(program, windows.join("explorer.exe"));
        assert_eq!(args, vec![std::ffi::OsString::from(FORTNITE_ADDRESS)]);
    }

    #[test]
    fn the_shortcut_folders_of_this_pc_are_absolute() {
        let dirs = crate::paths::shortcut_dirs();
        assert!(!dirs.is_empty());
        for d in dirs {
            assert!(d.is_absolute(), "{}", d.display());
        }
    }

    #[test]
    fn an_added_game_starts_from_its_own_program_if_it_is_still_there() {
        use p0und_core::game::CustomId;
        use p0und_core::games::{activate, CustomGame};
        let _turn = crate::ADDED_GAMES_TURN
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let d = TempDir::new("added");
        let program = d.file(r"Game\p0und-test-launch.exe");
        let here = CustomId::new(11).unwrap();
        let gone = CustomId::new(12).unwrap();
        activate(&[
            CustomGame {
                id: here,
                name: "Here".to_string(),
                path: program.to_string_lossy().into_owned(),
            },
            CustomGame {
                id: gone,
                name: "Gone".to_string(),
                path: r"Q:\nowhere\p0und-test-gone.exe".to_string(),
            },
        ]);
        // Shortcuts are not looked for: only the program that was picked.
        let dirs = [d.0.clone()];
        d.file("p0und-test-launch.lnk");
        assert_eq!(
            target(Game::Custom(here), &dirs),
            Some(Target::Program(program.clone()))
        );
        assert_eq!(target(Game::Custom(gone), &dirs), None);
        // A number nothing was added under.
        assert_eq!(
            target(Game::Custom(CustomId::new(13).unwrap()), &dirs),
            None
        );
        let (exe, args) =
            start_command(&Target::Program(program.clone()), Path::new(r"C:\Windows"));
        assert_eq!(exe, Path::new(r"C:\Windows\explorer.exe"));
        assert_eq!(args, vec![program.into_os_string()]);
        activate(&[]);
    }
}
