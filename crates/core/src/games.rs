//! The games the user added: what may be added, the saved list, and the list
//! in use right now.
//!
//! An added game is a name and the path of its program. The program's file
//! name is how the game is recognised in the process list; nothing here, and
//! nothing in the agent, ever opens or runs the path. Starting the game is
//! the app's job, through the Windows shell.

use std::io;
use std::path::Path;
use std::sync::RwLock;

use serde::{Deserialize, Serialize};

use crate::game::{normalized_file_name, CustomId, Game, MAX_CUSTOM_GAMES};
use crate::guard;

/// The saved list, in the app's settings folder.
pub const FILE: &str = "games.toml";
/// Longest name, in characters.
pub const MAX_NAME: usize = 24;
/// Longest path, in characters.
pub const MAX_PATH: usize = 260;

/// Programs that are open all day (Windows itself, game stores). As "a game"
/// they would never close, so the in-game changes would never be put back.
const NOT_GAMES: &[&str] = &[
    "explorer",
    "svchost",
    "dwm",
    "csrss",
    "winlogon",
    "wininit",
    "services",
    "lsass",
    "smss",
    "system",
    "taskmgr",
    "conhost",
    "cmd",
    "powershell",
    "pwsh",
    "steam",
    "steamwebhelper",
    "steamservice",
    "battle.net",
    "origin",
    "eadesktop",
    "upc",
    "ubisoftconnect",
    "galaxyclient",
    "discord",
    "rockstarservice",
    "socialclubhelper",
    "xboxpcapp",
    "gamebar",
    "msmpeng",
    "runtimebroker",
    "searchindexer",
    "chrome",
    "msedge",
    "firefox",
    "obs64",
];

/// One added game.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomGame {
    pub id: CustomId,
    /// The name on its card.
    pub name: String,
    /// Full path of the game's program.
    pub path: String,
}

impl CustomGame {
    pub fn game(&self) -> Game {
        Game::Custom(self.id)
    }

    /// The program's file name, as it shows in the process list.
    pub fn exe(&self) -> &str {
        self.path.rsplit('\\').next().unwrap_or_default()
    }

    /// The folder the program is in.
    pub fn folder(&self) -> &str {
        self.path.rsplit_once('\\').map_or("", |(folder, _)| folder)
    }
}

/// A name for a card: trimmed, 1 to [`MAX_NAME`] characters, nothing
/// unprintable.
pub fn check_name(name: &str) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("Give the game a name.".to_string());
    }
    if name.chars().count() > MAX_NAME {
        return Err(format!(
            "That name is too long. Use up to {MAX_NAME} letters."
        ));
    }
    if name.chars().any(char::is_control) {
        return Err("That name has a letter that cannot be shown.".to_string());
    }
    Ok(name.to_string())
}

/// The path of a game's program: a full path on a drive of this PC that ends
/// in `.exe`, written plainly (no `..`, no network share, no wildcards), and
/// not a program that is anything but a game's own.
pub fn check_path(path: &str) -> Result<String, String> {
    const NOT_A_PROGRAM: &str = "Pick a program on this PC. It ends in .exe.";
    let path = path.trim();
    if path.is_empty() || path.chars().count() > MAX_PATH {
        return Err(NOT_A_PROGRAM.to_string());
    }
    let mut chars = path.chars();
    let on_a_drive = chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.next() == Some(':')
        && chars.next() == Some('\\');
    if !on_a_drive {
        return Err(NOT_A_PROGRAM.to_string());
    }
    let rest = &path[3..];
    // A comma is fine in a file name, but Explorer, which starts the game,
    // reads one as the end of the path.
    let plain = |c: char| {
        !c.is_control() && !matches!(c, '<' | '>' | ':' | '"' | '/' | '|' | '?' | '*' | ',')
    };
    if !rest.chars().all(plain) {
        return Err(NOT_A_PROGRAM.to_string());
    }
    let parts: Vec<&str> = rest.split('\\').collect();
    if parts
        .iter()
        .any(|part| part.is_empty() || *part == "." || *part == ".." || part.trim() != *part)
    {
        return Err(NOT_A_PROGRAM.to_string());
    }
    let file = parts.last().copied().unwrap_or_default();
    let lower = file.to_lowercase();
    let Some(stem) = lower.strip_suffix(".exe").filter(|stem| !stem.is_empty()) else {
        return Err(NOT_A_PROGRAM.to_string());
    };
    let in_windows = parts.len() > 1 && parts[0].eq_ignore_ascii_case("windows");
    let in_defender = parts
        .iter()
        .any(|part| part.eq_ignore_ascii_case("windows defender"));
    if in_windows || in_defender {
        return Err("That is part of Windows, not a game.".to_string());
    }
    if stem.starts_with("p0und") {
        return Err("That is this app, not a game.".to_string());
    }
    if guard::is_built_in_protected(path) {
        // By its own name (a built-in game, a launcher, an anti-cheat
        // part), or only because of the folder it is in.
        let by_name = guard::is_built_in_protected(file);
        return Err(if by_name {
            "That game is built in already, or is not the game itself.".to_string()
        } else {
            "Games in that folder cannot be added.".to_string()
        });
    }
    if stem.ends_with("launcher") {
        return Err("That is a launcher. Pick the game itself.".to_string());
    }
    if NOT_GAMES.contains(&stem) {
        return Err("That program is open all day. Pick the game itself.".to_string());
    }
    Ok(path.to_string())
}

/// The saved list of added games.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameList {
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub games: Vec<CustomGame>,
}

impl GameList {
    /// Why `name` and `path` cannot join this list, if they cannot.
    fn check(&self, name: &str, path: &str) -> Result<(String, String), String> {
        let name = check_name(name)?;
        let path = check_path(path)?;
        let stem = normalized_file_name(&path);
        if self
            .games
            .iter()
            .any(|g| normalized_file_name(&g.path) == stem)
        {
            return Err("That game was added already.".to_string());
        }
        Ok((name, path))
    }

    /// Add a game under the lowest free number.
    pub fn add(&mut self, name: &str, path: &str) -> Result<CustomGame, String> {
        let (name, path) = self.check(name, path)?;
        let id = (1..=MAX_CUSTOM_GAMES)
            .filter_map(CustomId::new)
            .find(|id| self.games.iter().all(|g| g.id != *id))
            .ok_or_else(|| format!("{MAX_CUSTOM_GAMES} games is the most. Remove one first."))?;
        let game = CustomGame { id, name, path };
        self.games.push(game.clone());
        self.games.sort_by_key(|g| g.id);
        Ok(game)
    }

    /// Take a game off the list. False if it was not on it.
    pub fn remove(&mut self, id: CustomId) -> bool {
        let before = self.games.len();
        self.games.retain(|g| g.id != id);
        self.games.len() != before
    }

    /// Read the list from `dir`. A missing file is an empty list. Every entry
    /// is checked again exactly as when it was added (the file can be edited
    /// by hand); the second value says which entries were left out and why.
    pub fn load(dir: &Path) -> io::Result<(GameList, Vec<String>)> {
        let path = dir.join(FILE);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok((GameList::default(), Vec::new()))
            }
            Err(e) => return Err(e),
        };
        let read: GameList = toml::from_str(&text).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: {e}", path.display()),
            )
        })?;
        let mut list = GameList {
            version: 1,
            games: Vec::new(),
        };
        let mut dropped = Vec::new();
        for entry in read.games {
            let problem = if list.games.iter().any(|g| g.id == entry.id) {
                Err("its number is used twice".to_string())
            } else {
                list.check(&entry.name, &entry.path)
            };
            match problem {
                Ok((name, path)) => list.games.push(CustomGame {
                    id: entry.id,
                    name,
                    path,
                }),
                Err(why) => dropped.push(format!("{}: left out ({why})", entry.id.number())),
            }
        }
        list.games.sort_by_key(|g| g.id);
        Ok((list, dropped))
    }

    /// [`load`](Self::load) for a program that must start whatever the file
    /// holds: a file that cannot be read at all is renamed to
    /// `games.toml.bad` (so the next save does not overwrite what a person
    /// might still mend) and the list starts empty. The second value is
    /// what there is to tell: entries left out, or the file set aside.
    pub fn load_or_set_aside(dir: &Path) -> (GameList, Vec<String>) {
        match GameList::load(dir) {
            Ok(loaded) => loaded,
            Err(e) => {
                let file = dir.join(FILE);
                let aside = dir.join(format!("{FILE}.bad"));
                let _ = std::fs::remove_file(&aside);
                let kept = match std::fs::rename(&file, &aside) {
                    Ok(()) => format!("kept as {}", aside.display()),
                    Err(why) => format!("and could not be set aside ({why})"),
                };
                (
                    GameList::default(),
                    vec![format!("the list could not be read ({e}); {kept}")],
                )
            }
        }
    }

    /// Write the list to `dir`, creating it if needed. Atomic.
    pub fn save(&self, dir: &Path) -> io::Result<()> {
        let list = GameList {
            version: 1,
            games: self.games.clone(),
        };
        let text = toml::to_string_pretty(&list)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        std::fs::create_dir_all(dir)?;
        crate::safefile::write_atomic(&dir.join(FILE), text.as_bytes())
    }
}

/// The games in use right now, by number. One list for the whole process:
/// recognising a game by name ([`Game::from_image`]) reads it.
static ACTIVE: RwLock<Vec<CustomGame>> = RwLock::new(Vec::new());

/// Make `games` the list in use. Each game and its folder also become
/// protected from process control, for as long as this program runs.
pub fn activate(games: &[CustomGame]) {
    for game in games {
        guard::protect_also(&game.path);
    }
    let mut sorted = games.to_vec();
    sorted.sort_by_key(|g| g.id);
    *ACTIVE.write().unwrap_or_else(|e| e.into_inner()) = sorted;
}

/// The list in use, by number.
pub fn active() -> Vec<CustomGame> {
    ACTIVE.read().unwrap_or_else(|e| e.into_inner()).clone()
}

/// The added game with this number, if it is in use.
pub fn find(id: CustomId) -> Option<CustomGame> {
    active().into_iter().find(|g| g.id == id)
}

/// The added game whose program has this file name (lowercase, no `.exe`).
pub(crate) fn game_for(normalized_name: &str) -> Option<Game> {
    ACTIVE
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|g| normalized_file_name(&g.path) == normalized_name)
        .map(CustomGame::game)
}
