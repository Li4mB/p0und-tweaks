//! Launch-stub detection: the cue to arm a stretched display mode early.
//!
//! The launcher stage of a game (see `p0und_core::game::launcher_images`) is
//! recognised by process NAME in the same process list the game tracker
//! reads; nothing is opened. A launcher counts as "starting" when it is in
//! this list and was not in the previous one. Launchers that are already
//! running when the agent starts, or that simply stay open, never trigger:
//! the first list only primes the watch.

use p0und_core::devmode::ProcInfo;
use p0und_core::game::{launcher_game, Game};

/// Remembers which launchers the previous list held.
#[derive(Debug, Default)]
pub struct LauncherWatch {
    primed: bool,
    present: Vec<Game>,
}

impl LauncherWatch {
    pub fn new() -> LauncherWatch {
        LauncherWatch::default()
    }

    /// Feed one process list; returns the games whose launcher newly
    /// appeared in it (Fortnite before Valorant).
    pub fn update(&mut self, procs: &[ProcInfo]) -> Vec<Game> {
        let mut now: Vec<Game> = Vec::new();
        for g in [Game::Fortnite, Game::Valorant] {
            if procs.iter().any(|p| launcher_game(&p.image) == Some(g)) {
                now.push(g);
            }
        }
        let started: Vec<Game> = if self.primed {
            now.iter()
                .copied()
                .filter(|g| !self.present.contains(g))
                .collect()
        } else {
            Vec::new()
        };
        self.primed = true;
        self.present = now;
        started
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(pid: u32, image: &str) -> ProcInfo {
        ProcInfo {
            pid,
            ppid: 0,
            image: image.to_string(),
        }
    }

    #[test]
    fn the_first_list_only_primes_the_watch() {
        let mut w = LauncherWatch::new();
        assert!(w.update(&[p(1, "VALORANT.exe")]).is_empty());
        assert!(w.update(&[p(1, "VALORANT.exe")]).is_empty());
    }

    #[test]
    fn the_stub_triggers_once_when_it_appears_and_again_after_it_left() {
        let mut w = LauncherWatch::new();
        assert!(w.update(&[p(4, "System")]).is_empty());
        let stub = [p(4, "System"), p(2, "VALORANT.exe")];
        assert_eq!(w.update(&stub), [Game::Valorant]);
        assert!(w.update(&stub).is_empty(), "still running");
        assert!(w.update(&[p(4, "System")]).is_empty());
        assert_eq!(w.update(&stub), [Game::Valorant], "launched again");
    }

    #[test]
    fn all_day_launchers_and_shipping_exes_never_trigger() {
        let mut w = LauncherWatch::new();
        w.update(&[]);
        assert!(w
            .update(&[
                p(1, r"C:\x\RiotClientServices.exe"),
                p(2, "EpicGamesLauncher.exe"),
                p(3, "fortnitelauncher"),
                p(4, "FortniteClient-Win64-Shipping.exe"),
                p(5, "VALORANT-Win64-Shipping.exe"),
            ])
            .is_empty());
    }
}
