//! Game identity: which processes count as "a game starting".
//!
//! Detection is by process name only. Recognising a name never grants any
//! right to touch the process; see `guard` for that.

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// How many games the user can add.
pub const MAX_CUSTOM_GAMES: u8 = 32;

/// The written names of the added games, by number (1 first).
const CUSTOM_IDS: [&str; MAX_CUSTOM_GAMES as usize] = [
    "custom-1",
    "custom-2",
    "custom-3",
    "custom-4",
    "custom-5",
    "custom-6",
    "custom-7",
    "custom-8",
    "custom-9",
    "custom-10",
    "custom-11",
    "custom-12",
    "custom-13",
    "custom-14",
    "custom-15",
    "custom-16",
    "custom-17",
    "custom-18",
    "custom-19",
    "custom-20",
    "custom-21",
    "custom-22",
    "custom-23",
    "custom-24",
    "custom-25",
    "custom-26",
    "custom-27",
    "custom-28",
    "custom-29",
    "custom-30",
    "custom-31",
    "custom-32",
];

/// The number of a game the user added: 1 to [`MAX_CUSTOM_GAMES`]. What the
/// number stands for (name, program) is in `games`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CustomId(u8);

impl CustomId {
    pub fn new(number: u8) -> Option<CustomId> {
        (1..=MAX_CUSTOM_GAMES)
            .contains(&number)
            .then_some(CustomId(number))
    }

    pub fn number(self) -> u8 {
        self.0
    }
}

impl Serialize for CustomId {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_u8(self.0)
    }
}

impl<'de> Deserialize<'de> for CustomId {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<CustomId, D::Error> {
        let number = u8::deserialize(d)?;
        CustomId::new(number).ok_or_else(|| {
            serde::de::Error::custom(format!(
                "game number {number} is not between 1 and {MAX_CUSTOM_GAMES}"
            ))
        })
    }
}

/// A game: one of the two built in, or one the user added.
///
/// Written as its [`id`](Game::id) everywhere (journal, profiles, requests),
/// so the built-in games read and write exactly as they always did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Game {
    Fortnite,
    Valorant,
    Custom(CustomId),
}

impl Serialize for Game {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.id())
    }
}

impl<'de> Deserialize<'de> for Game {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Game, D::Error> {
        let text = String::deserialize(d)?;
        Game::from_id(&text)
            .ok_or_else(|| serde::de::Error::custom(format!("unknown game {text:?}")))
    }
}

/// The games that are always there, in the order they are reported.
pub const BUILT_IN: [Game; 2] = [Game::Fortnite, Game::Valorant];

/// Every game right now: the built-in ones, then the added ones by number.
pub fn all() -> Vec<Game> {
    let mut games = BUILT_IN.to_vec();
    games.extend(crate::games::active().iter().map(|g| g.game()));
    games
}

impl Game {
    /// Stable identifier used in the journal and profiles.
    pub fn id(&self) -> &'static str {
        match self {
            Game::Fortnite => "fortnite",
            Game::Valorant => "valorant",
            Game::Custom(c) => CUSTOM_IDS[usize::from(c.0 - 1)],
        }
    }

    /// The game an identifier stands for. Exact text only.
    pub fn from_id(id: &str) -> Option<Game> {
        match id {
            "fortnite" => Some(Game::Fortnite),
            "valorant" => Some(Game::Valorant),
            _ => CUSTOM_IDS
                .iter()
                .position(|c| *c == id)
                .and_then(|i| CustomId::new(u8::try_from(i + 1).ok()?))
                .map(Game::Custom),
        }
    }

    /// The shipping executable name of the game, as shown in the process
    /// list. This is what PresentMon is asked to watch; it is a name only, not
    /// a right to touch the process. An added game that is no longer on the
    /// list has no program: the answer is then a name nothing runs under.
    pub fn process_image(&self) -> String {
        match self {
            Game::Fortnite => "FortniteClient-Win64-Shipping.exe".to_string(),
            Game::Valorant => "VALORANT-Win64-Shipping.exe".to_string(),
            Game::Custom(c) => match crate::games::find(*c) {
                Some(g) => g.exe().to_string(),
                None => format!("{}.exe", self.id()),
            },
        }
    }

    /// Recognise a game from a bare image name or a full path.
    ///
    /// Only the shipping game executables match. Launchers, anti-cheat
    /// helpers and `_BE`/`_EAC` variants are deliberately not games here
    /// (they are protected by `guard::is_protected`). An added game matches
    /// by its program's file name.
    pub fn from_image(image: &str) -> Option<Game> {
        let name = normalized_file_name(image);
        match name.as_str() {
            "fortniteclient-win64-shipping" => Some(Game::Fortnite),
            "valorant-win64-shipping" => Some(Game::Valorant),
            _ => crate::games::game_for(&name),
        }
    }
}

/// Process image names that exist ONLY while `game` is being launched, as
/// they appear in a process list. Seeing one start is the cue to prepare a
/// stretched display mode before the game window exists (see
/// `StretchController::arm`).
///
/// Only launch-only images qualify. Launchers that run all day (the Epic
/// Games launcher, the Riot client) must never be listed: the display mode
/// would switch whenever the launcher is merely open.
///
/// - Valorant: `VALORANT.exe`, the launch stub.
/// - Fortnite: none. The repo and ledger do not confirm any image that
///   exists only during a Fortnite launch (`FortniteLauncher.exe` is a stub
///   that starts together with the game, too late to arm), so Fortnite's
///   stretch is armed only by an explicit user request.
///
/// Names only: they are compared against snapshot rows and never grant any
/// right to touch the process (the deny list still applies to handles).
/// None of these is a game for [`Game::from_image`].
pub fn launcher_images(game: Game) -> &'static [&'static str] {
    match game {
        Game::Fortnite => &[],
        Game::Valorant => &["VALORANT.exe"],
        // Nothing is known about how an added game starts.
        Game::Custom(_) => &[],
    }
}

/// The game whose launcher stage `image` is (bare name or full path,
/// case-insensitive), if any. The shipping executables are not launchers.
pub fn launcher_game(image: &str) -> Option<Game> {
    let name = normalized_file_name(image);
    [Game::Fortnite, Game::Valorant].into_iter().find(|g| {
        launcher_images(*g)
            .iter()
            .any(|l| normalized_file_name(l) == name)
    })
}

/// Lower-cased file-name component of `image_or_path`, trimmed and with a
/// trailing `.exe` removed.
///
/// Accepts `\` and `/` separators; never panics.
pub(crate) fn normalized_file_name(image_or_path: &str) -> String {
    let name = image_or_path
        .trim()
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    match name.strip_suffix(".exe") {
        Some(stem) => stem.to_string(),
        None => name,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_stable() {
        assert_eq!(Game::Fortnite.id(), "fortnite");
        assert_eq!(Game::Valorant.id(), "valorant");
    }

    #[test]
    fn process_image_round_trips_through_from_image() {
        for g in [Game::Fortnite, Game::Valorant] {
            assert_eq!(Game::from_image(&g.process_image()), Some(g));
            assert!(g.process_image().ends_with(".exe"));
        }
        assert_eq!(
            Game::Fortnite.process_image(),
            "FortniteClient-Win64-Shipping.exe"
        );
        assert_eq!(
            Game::Valorant.process_image(),
            "VALORANT-Win64-Shipping.exe"
        );
    }

    #[test]
    fn serde_uses_lowercase_ids() {
        assert_eq!(
            serde_json::to_string(&Game::Fortnite).unwrap(),
            "\"fortnite\""
        );
        let g: Game = serde_json::from_str("\"valorant\"").unwrap();
        assert_eq!(g, Game::Valorant);
    }

    #[test]
    fn valorant_full_path() {
        let p =
            r"C:\Riot Games\VALORANT\live\ShooterGame\Binaries\Win64\VALORANT-Win64-Shipping.exe";
        assert_eq!(Game::from_image(p), Some(Game::Valorant));
    }

    #[test]
    fn fortnite_lowercase_without_extension() {
        assert_eq!(
            Game::from_image("fortniteclient-win64-shipping"),
            Some(Game::Fortnite)
        );
    }

    #[test]
    fn forward_slashes_whitespace_and_case() {
        assert_eq!(
            Game::from_image("  c:/Games/FortniteClient-Win64-SHIPPING.EXE \t"),
            Some(Game::Fortnite)
        );
    }

    #[test]
    fn launchers_and_anticheat_are_not_games() {
        for n in [
            "RiotClientServices.exe",
            "FortniteLauncher.exe",
            "FortniteClient-Win64-Shipping_BE.exe",
            "FortniteClient-Win64-Shipping_EAC.exe",
            "VALORANT.exe",
            "vgc.exe",
        ] {
            assert_eq!(Game::from_image(n), None, "{n}");
        }
    }

    #[test]
    fn only_launch_only_images_are_launch_triggers() {
        // Valorant: the launch stub only. Fortnite: no image is confirmed to
        // exist only while a launch is under way, so it has no trigger.
        assert_eq!(launcher_images(Game::Valorant), ["VALORANT.exe"]);
        assert!(launcher_images(Game::Fortnite).is_empty());
    }

    #[test]
    fn all_day_launchers_are_never_triggers() {
        for image in [
            "EpicGamesLauncher.exe",
            "RiotClientServices.exe",
            "RiotClientUx.exe",
            "FortniteLauncher.exe",
            r"C:\Program Files\Epic Games\Launcher\Portal\Binaries\Win64\EpicGamesLauncher.exe",
            "riotclientservices.EXE",
        ] {
            assert_eq!(launcher_game(image), None, "{image}");
        }
    }

    #[test]
    fn launcher_game_matches_the_stub_by_name_path_and_case_but_never_a_shipping_exe() {
        assert_eq!(launcher_game("VALORANT.exe"), Some(Game::Valorant));
        assert_eq!(launcher_game("/x/valorant.EXE"), Some(Game::Valorant));
        assert_eq!(
            launcher_game(r"C:\Riot Games\VALORANT\VALORANT"),
            Some(Game::Valorant)
        );
        for g in [Game::Fortnite, Game::Valorant] {
            assert_eq!(launcher_game(&g.process_image()), None);
            for l in launcher_images(g) {
                assert_eq!(Game::from_image(l), None, "{l} must not count as a game");
                assert_eq!(launcher_game(l), Some(g));
            }
        }
        for odd in ["", " ", r"\", "vgc.exe", "VALORANT-Win64-Shipping_BE.exe"] {
            assert_eq!(launcher_game(odd), None, "{odd:?}");
        }
    }

    #[test]
    fn empty_and_odd_input_is_none_without_panic() {
        for n in [
            "",
            " ",
            r"\",
            "/",
            ".exe",
            r"C:\",
            r"C:\dir\",
            "\u{0}",
            r"é\ü.exe",
        ] {
            assert_eq!(Game::from_image(n), None, "{n:?}");
        }
    }
}
