//! Live read-only check of the installed-version readers. Ignored by default
//! and a no-op unless `P0UND_LIVE=1`. Opens only the launchers' metadata files
//! and the Valorant log for reading; prints just the version strings.

use p0und_core::game::Game;
use p0und_win::gameversion::installed_version;

fn live() -> bool {
    std::env::var("P0UND_LIVE").as_deref() == Ok("1")
}

#[test]
#[ignore = "live: reads launcher metadata files read-only; set P0UND_LIVE=1"]
fn installed_versions_are_read_without_panicking() {
    if !live() {
        return;
    }
    for game in [Game::Fortnite, Game::Valorant] {
        match installed_version(game) {
            Some(v) => {
                println!("{}: {v}", game.id());
                assert!(!v.trim().is_empty());
            }
            None => println!("{}: version not found", game.id()),
        }
    }
}
