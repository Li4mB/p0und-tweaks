//! `p0und restore-config <fortnite|valorant>`: put the `.p0und.bak` backup of
//! a game's `GameUserSettings.ini` back (the undo for the stretched resolution
//! the config edit wrote). Refuses while the game's image is in the process
//! table (names only; no process is opened).

use std::io::{self, Write};
use std::path::PathBuf;

use p0und_core::game::Game;
use p0und_core::gamecfg::{backup_path, plan_restore, restore_backup, GameCfgError};

/// The config files of `game` that exist right now.
pub fn config_files(game: Game) -> Vec<PathBuf> {
    match game {
        Game::Fortnite => p0und_win::gamepaths::fortnite_config()
            .into_iter()
            .collect(),
        Game::Valorant => p0und_win::gamepaths::valorant_configs(),
        // An added game's files are never touched, so there is nothing to
        // restore.
        Game::Custom(_) => Vec::new(),
    }
}

/// Number of config files (of both games) whose content differs from their
/// backup. Read-only; files without a backup count as 0.
pub fn count_differing(files: &[PathBuf]) -> usize {
    files
        .iter()
        .filter(|f| backup_path(f).is_file())
        .filter(|f| plan_restore(f, false).is_ok_and(|d| !d.is_empty()))
        .count()
}

/// The `p0und status` line.
pub fn differing_line(files: &[PathBuf]) -> String {
    format!(
        "game configs differing from their backup: {}",
        count_differing(files)
    )
}

/// Whether the game's image is in `images` (whole name, case-insensitive).
fn running(images: &[String], game: Game) -> bool {
    crate::bench::game_is_running(images, game)
}

/// Do the work with explicit inputs (tests pass a temp folder and a fake
/// process list). Returns the exit code.
pub fn restore_config_with(
    game: Game,
    yes: bool,
    images: io::Result<Vec<String>>,
    files: &[PathBuf],
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let images = match images {
        Ok(i) => i,
        Err(e) => {
            let _ = writeln!(err, "p0und: cannot list the running processes: {e}");
            return 1;
        }
    };
    let game_running = running(&images, game);
    if game_running {
        let _ = writeln!(
            err,
            "p0und: {} is running; close the game first. Nothing was changed.",
            game.process_image()
        );
        return 1;
    }
    if files.is_empty() {
        let _ = writeln!(err, "p0und: no {} config file was found.", game.id());
        return 1;
    }
    let mut code = 0;
    for f in files {
        let _ = writeln!(out, "{}", f.display());
        let identical = p0und_core::gamecfg::bytes_identical(f);
        let result = if yes {
            restore_backup(f, false)
        } else {
            plan_restore(f, false)
        };
        match result {
            Ok(diffs) if diffs.is_empty() && identical => {
                let _ = writeln!(out, "  already identical to its backup; nothing to do");
            }
            Ok(diffs) if diffs.is_empty() => {
                let head = if yes { "restored" } else { "would restore" };
                let _ = writeln!(
                    out,
                    "  {head}: no setting differs, only whitespace or encoding differences"
                );
                if !yes {
                    let _ = writeln!(out, "  run again with --yes to restore the backup");
                }
            }
            Ok(diffs) => {
                let head = if yes { "restored" } else { "would change" };
                let _ = writeln!(out, "  {head} ({} keys differ):", diffs.len());
                for d in diffs {
                    let _ = writeln!(out, "    {}", d.describe());
                }
                if !yes {
                    let _ = writeln!(out, "  run again with --yes to restore the backup");
                }
            }
            Err(GameCfgError::NoBackup(_)) => {
                let _ = writeln!(
                    err,
                    "p0und: no backup next to {}; nothing to restore.",
                    f.display()
                );
                code = 1;
            }
            Err(e) => {
                let _ = writeln!(err, "p0und: {e}");
                code = 1;
            }
        }
    }
    code
}

/// The real command: real process list, real config folders.
pub fn restore_config_command(
    game: Game,
    yes: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let images = p0und_win::proc::snapshot().map(|all| all.into_iter().map(|p| p.image).collect());
    restore_config_with(game, yes, images, &config_files(game), out, err)
}
