//! What to ask the background part of the app for, so that what is applied
//! matches what the big switch says.
//!
//! The switch itself lives in the app (`SwitchConfig`). The agent knows two
//! kinds of tweak: ones that stay on until turned off (applied and undone one
//! at a time), and ones that belong to a game (listed in that game's profile
//! and applied by the agent whenever the game starts). [`plan`] compares what
//! is wanted with what is, and returns the next requests. It is safe to call
//! again at any time: once everything matches it returns nothing.

use std::collections::BTreeSet;

use p0und_core::catalogue::tweak_game;
use p0und_core::game::Game;
use p0und_core::ipc::Request;
use p0und_core::session::Profile;
use p0und_core::tweak::{Cadence, TweakSpec};

/// The games that are always there.
pub const GAMES: [Game; 2] = p0und_core::game::BUILT_IN;

/// What is known about the PC right now.
pub struct World<'a> {
    /// The catalogue as the agent has it on this PC.
    pub specs: &'a [TweakSpec],
    /// Ids of the tweaks that are applied right now.
    pub active: &'a [String],
    /// Every game that has a profile: the built-in ones and the added ones.
    pub games: &'a [Game],
    /// The games' saved profiles (a game without one counts as empty).
    pub profiles: &'a [Profile],
    /// The game that is running, if one is.
    pub game: Option<Game>,
    /// Requests that need no (further) sending until the person changes
    /// something: refused ones, and ones already answered. Holds
    /// [`apply_key`]s, [`revert_key`]s, [`profile_key`]s and [`apply_now_key`]s.
    pub failed: &'a BTreeSet<String>,
    /// Requests sent and not yet answered: plain tweak ids (whichever way
    /// the tweak is being switched), [`profile_key`]s and [`apply_now_key`]s.
    pub in_flight: &'a BTreeSet<String>,
}

/// The key under which a game's profile request is tracked.
pub fn profile_key(game: Game) -> String {
    format!("profile:{}", game.id())
}

/// The key under which a refused or settled "turn this tweak on" is kept.
/// Turning a tweak on and turning it off are tracked apart: an answer to one
/// must never hold back the other.
pub fn apply_key(id: &str) -> String {
    format!("apply:{id}")
}

/// The key under which a refused or settled "turn this tweak off" is kept.
pub fn revert_key(id: &str) -> String {
    format!("revert:{id}")
}

/// The key under which "apply this game's tweaks now" is tracked.
pub fn apply_now_key(game: Game) -> String {
    format!("now:{}", game.id())
}

/// The next requests that bring the PC to what the switch says.
///
/// `wanted` are the catalogue ids of everything ticked; `managed` are all
/// the ids the switch may ever undo. With the switch off nothing is wanted.
pub fn plan(on: bool, wanted: &[String], managed: &[String], w: &World) -> Vec<Request> {
    let cadence = |id: &str| w.specs.iter().find(|s| s.id == id).map(|s| s.cadence);
    let is_active = |id: &str| w.active.iter().any(|a| a == id);
    let held = |key: &str| w.failed.contains(key) || w.in_flight.contains(key);
    let wanted: Vec<&String> = if on {
        wanted.iter().collect()
    } else {
        Vec::new()
    };
    let is_wanted = |id: &str| wanted.iter().any(|x| x.as_str() == id);
    let mut out = Vec::new();

    // Tweaks that stay on. The agent refuses to change these while a game
    // runs, so they wait until it has closed.
    if w.game.is_none() {
        for id in &wanted {
            let free = !w.in_flight.contains(*id) && !w.failed.contains(&apply_key(id));
            if cadence(id) == Some(Cadence::Standing) && !is_active(id) && free {
                out.push(Request::ApplyStandingTweak {
                    tweak_id: (*id).clone(),
                });
            }
        }
        for id in managed {
            let free = !w.in_flight.contains(id) && !w.failed.contains(&revert_key(id));
            if cadence(id) == Some(Cadence::Standing) && is_active(id) && !is_wanted(id) && free {
                out.push(Request::RevertStandingTweak {
                    tweak_id: id.clone(),
                });
            }
        }
    }

    // Tweaks that belong to a game: its profile lists them, and the agent
    // applies them whenever that game starts.
    for &game in w.games {
        let desired: Vec<String> = wanted
            .iter()
            .filter(|id| cadence(id) == Some(Cadence::PerSession))
            .filter(|id| tweak_game(id).is_none_or(|owner| owner == game))
            .map(|id| (*id).clone())
            .collect();
        let current = w
            .profiles
            .iter()
            .find(|p| p.game == game)
            .cloned()
            .unwrap_or_else(|| Profile::new(game));
        if current.tweak_ids != desired && !held(&profile_key(game)) {
            out.push(Request::SetProfile(Profile {
                tweak_ids: desired.clone(),
                ..current
            }));
        }
        // The game is already running: it gets its tweaks now, not only the
        // next time it starts.
        let missing = desired
            .iter()
            .any(|id| !is_active(id) && !w.failed.contains(&apply_key(id)));
        if w.game == Some(game) && missing && !held(&apply_now_key(game)) {
            out.push(Request::ApplyProfileNow { game });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use p0und_core::game::Game;
    use p0und_core::ipc::Request;
    use p0und_core::session::Profile;
    use p0und_core::state::{Hive, StateKey};
    use p0und_core::tweak::{Cadence, Evidence, Risk, TweakSpec};
    use std::collections::BTreeSet;

    fn spec(id: &'static str, cadence: Cadence) -> TweakSpec {
        TweakSpec {
            id,
            title: id,
            risk: Risk::Low,
            evidence: Evidence::Plausible,
            cadence,
            sets: vec![(
                StateKey::Registry {
                    hive: Hive::Hkcu,
                    path: "Software\\p0und-test".to_string(),
                    name: id.to_string(),
                },
                "1".to_string(),
            )],
            needs_reboot: false,
            source: "test",
            default_enabled: false,
            requires: vec![],
        }
    }

    fn specs() -> Vec<TweakSpec> {
        vec![
            spec("always_a", Cadence::Standing),
            spec("always_b", Cadence::Standing),
            spec("ingame_all", Cadence::PerSession),
            spec("nvidia_fortnite_low_latency_mode", Cadence::PerSession),
            spec("nvidia_valorant_low_latency_mode", Cadence::PerSession),
        ]
    }

    fn all_ids() -> Vec<String> {
        specs().iter().map(|s| s.id.to_string()).collect()
    }

    fn strings(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    fn profile(game: Game, ids: &[&str]) -> Profile {
        Profile {
            game,
            tweak_ids: strings(ids),
            vibrance_percent: Some(70),
            stretch: Some("1440x1080-stretched".to_string()),
            dev_mode: true,
        }
    }

    struct Case {
        active: Vec<String>,
        games: Vec<Game>,
        profiles: Vec<Profile>,
        game: Option<Game>,
        failed: BTreeSet<String>,
        in_flight: BTreeSet<String>,
    }

    impl Case {
        fn idle() -> Case {
            Case {
                active: vec![],
                games: GAMES.to_vec(),
                profiles: vec![profile(Game::Fortnite, &[]), profile(Game::Valorant, &[])],
                game: None,
                failed: BTreeSet::new(),
                in_flight: BTreeSet::new(),
            }
        }

        fn plan(&self, on: bool, wanted: &[String]) -> Vec<Request> {
            let specs = specs();
            plan(
                on,
                wanted,
                &all_ids(),
                &World {
                    specs: &specs,
                    active: &self.active,
                    games: &self.games,
                    profiles: &self.profiles,
                    game: self.game,
                    failed: &self.failed,
                    in_flight: &self.in_flight,
                },
            )
        }
    }

    fn apply(id: &str) -> Request {
        Request::ApplyStandingTweak {
            tweak_id: id.to_string(),
        }
    }

    fn revert(id: &str) -> Request {
        Request::RevertStandingTweak {
            tweak_id: id.to_string(),
        }
    }

    #[test]
    fn switching_on_applies_the_always_tweaks_and_lists_the_in_game_ones_per_game() {
        let got = Case::idle().plan(true, &all_ids());
        assert_eq!(
            got,
            vec![
                apply("always_a"),
                apply("always_b"),
                Request::SetProfile(profile(
                    Game::Fortnite,
                    &["ingame_all", "nvidia_fortnite_low_latency_mode"]
                )),
                Request::SetProfile(profile(
                    Game::Valorant,
                    &["ingame_all", "nvidia_valorant_low_latency_mode"]
                )),
            ]
        );
    }

    #[test]
    fn a_games_other_settings_are_kept_when_its_tweaks_change() {
        let got = Case::idle().plan(true, &strings(&["ingame_all"]));
        for r in got {
            let Request::SetProfile(p) = r else {
                panic!("expected a profile, got {r:?}")
            };
            assert_eq!(p.vibrance_percent, Some(70));
            assert_eq!(p.stretch.as_deref(), Some("1440x1080-stretched"));
            assert!(p.dev_mode);
        }
    }

    #[test]
    fn once_everything_matches_there_is_nothing_to_do() {
        let mut c = Case::idle();
        c.active = strings(&["always_a", "always_b"]);
        c.profiles = vec![
            profile(
                Game::Fortnite,
                &["ingame_all", "nvidia_fortnite_low_latency_mode"],
            ),
            profile(
                Game::Valorant,
                &["ingame_all", "nvidia_valorant_low_latency_mode"],
            ),
        ];
        assert!(c.plan(true, &all_ids()).is_empty());
        assert!(
            Case::idle().plan(false, &all_ids()).is_empty(),
            "off and nothing applied"
        );
    }

    #[test]
    fn switching_off_undoes_the_always_tweaks_and_empties_the_game_lists() {
        let mut c = Case::idle();
        c.active = strings(&["always_a", "ingame_all"]);
        c.profiles = vec![
            profile(Game::Fortnite, &["ingame_all"]),
            profile(Game::Valorant, &[]),
        ];
        assert_eq!(
            c.plan(false, &all_ids()),
            vec![
                revert("always_a"),
                Request::SetProfile(profile(Game::Fortnite, &[]))
            ]
        );
    }

    #[test]
    fn unticking_one_tweak_while_on_undoes_just_that_one() {
        let mut c = Case::idle();
        c.active = strings(&["always_a", "always_b"]);
        assert_eq!(
            c.plan(true, &strings(&["always_a"])),
            vec![revert("always_b")]
        );
    }

    #[test]
    fn while_a_game_runs_always_tweaks_wait_but_the_game_gets_its_own_now() {
        let mut c = Case::idle();
        c.game = Some(Game::Fortnite);
        let got = c.plan(true, &all_ids());
        assert!(
            !got.iter()
                .any(|r| matches!(r, Request::ApplyStandingTweak { .. })),
            "{got:?}"
        );
        assert!(got.contains(&Request::ApplyProfileNow {
            game: Game::Fortnite
        }));
        assert!(!got.contains(&Request::ApplyProfileNow {
            game: Game::Valorant
        }));
        // The profile is saved before it is applied.
        let set = got
            .iter()
            .position(|r| matches!(r, Request::SetProfile(p) if p.game == Game::Fortnite))
            .unwrap();
        let now = got
            .iter()
            .position(|r| {
                *r == Request::ApplyProfileNow {
                    game: Game::Fortnite,
                }
            })
            .unwrap();
        assert!(set < now);

        let mut off = Case::idle();
        off.game = Some(Game::Fortnite);
        off.active = strings(&["always_a"]);
        assert!(
            off.plan(false, &all_ids()).is_empty(),
            "undoing waits for the game to close"
        );
    }

    #[test]
    fn a_running_game_whose_tweaks_are_all_on_is_left_alone() {
        let mut c = Case::idle();
        c.game = Some(Game::Fortnite);
        c.active = strings(&["ingame_all"]);
        c.profiles = vec![
            profile(Game::Fortnite, &["ingame_all"]),
            profile(Game::Valorant, &["ingame_all"]),
        ];
        assert!(c.plan(true, &strings(&["ingame_all"])).is_empty());
    }

    #[test]
    fn a_tweak_that_failed_is_not_asked_for_again() {
        let mut c = Case::idle();
        c.failed.insert(apply_key("always_a"));
        assert_eq!(
            c.plan(true, &strings(&["always_a", "always_b"])),
            vec![apply("always_b")]
        );
    }

    #[test]
    fn an_answered_undo_never_holds_back_turning_the_tweak_on_again() {
        let mut c = Case::idle();
        c.failed.insert(revert_key("always_a"));
        assert_eq!(
            c.plan(true, &strings(&["always_a"])),
            vec![apply("always_a")]
        );
        // And the other way round.
        let mut c = Case::idle();
        c.active = strings(&["always_a"]);
        c.failed.insert(apply_key("always_a"));
        assert_eq!(c.plan(true, &[]), vec![revert("always_a")]);
    }

    #[test]
    fn a_request_still_on_its_way_is_not_sent_twice() {
        let mut c = Case::idle();
        c.in_flight.insert("always_a".to_string());
        c.in_flight.insert(profile_key(Game::Fortnite));
        let got = c.plan(true, &all_ids());
        assert!(!got.contains(&apply("always_a")));
        assert!(got.contains(&apply("always_b")));
        assert!(!got
            .iter()
            .any(|r| matches!(r, Request::SetProfile(p) if p.game == Game::Fortnite)));
        assert!(got
            .iter()
            .any(|r| matches!(r, Request::SetProfile(p) if p.game == Game::Valorant)));
    }

    #[test]
    fn only_tweaks_the_switch_manages_are_ever_undone() {
        // Something applied by other means (not in the managed list) is not
        // the switch's to undo.
        let mut c = Case::idle();
        c.active = strings(&["always_a", "someone_elses"]);
        let specs = specs();
        let got = plan(
            false,
            &[],
            &strings(&["always_a"]),
            &World {
                specs: &specs,
                active: &c.active,
                games: &c.games,
                profiles: &c.profiles,
                game: None,
                failed: &c.failed,
                in_flight: &c.in_flight,
            },
        );
        assert_eq!(got, vec![revert("always_a")]);
    }

    #[test]
    fn ids_the_catalogue_does_not_know_are_ignored() {
        let got = Case::idle().plan(true, &strings(&["made_up", "always_a"]));
        assert_eq!(got, vec![apply("always_a")]);
    }

    #[test]
    fn a_game_with_no_saved_profile_still_gets_one() {
        let mut c = Case::idle();
        c.profiles.clear();
        let got = c.plan(true, &strings(&["ingame_all"]));
        let games: Vec<Game> = got
            .iter()
            .filter_map(|r| match r {
                Request::SetProfile(p) => Some(p.game),
                _ => None,
            })
            .collect();
        assert_eq!(games, vec![Game::Fortnite, Game::Valorant]);
    }

    #[test]
    fn an_added_game_gets_the_in_game_tweaks_that_are_not_another_games_own() {
        let added = Game::Custom(p0und_core::game::CustomId::new(3).unwrap());
        let mut c = Case::idle();
        c.games.push(added);
        let wanted = strings(&[
            "ingame_all",
            "nvidia_fortnite_low_latency_mode",
            "nvidia_valorant_low_latency_mode",
        ]);
        let got = c.plan(true, &wanted);
        let for_added: Vec<&Profile> = got
            .iter()
            .filter_map(|r| match r {
                Request::SetProfile(p) if p.game == added => Some(p),
                _ => None,
            })
            .collect();
        assert_eq!(for_added.len(), 1, "{got:?}");
        assert_eq!(for_added[0].tweak_ids, strings(&["ingame_all"]));
        // Its other settings start empty and are left alone.
        assert_eq!(for_added[0].stretch, None);

        // While it is open and something is missing, it gets them now.
        c.profiles.push(Profile {
            tweak_ids: strings(&["ingame_all"]),
            ..Profile::new(added)
        });
        c.game = Some(added);
        let got = c.plan(true, &wanted);
        assert!(
            got.contains(&Request::ApplyProfileNow { game: added }),
            "{got:?}"
        );

        // A game that is not on the list gets nothing.
        c.games.pop();
        c.game = None;
        let got = c.plan(true, &wanted);
        assert!(
            !got.iter()
                .any(|r| matches!(r, Request::SetProfile(p) if p.game == added)),
            "{got:?}"
        );
    }
}
