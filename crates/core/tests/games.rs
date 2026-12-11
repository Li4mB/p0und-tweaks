//! Games the user added: how a game is written down, which programs may be
//! added, and how an added game is recognised and protected.

use std::sync::Mutex;

use p0und_core::game::{self, CustomId, Game};
use p0und_core::games::{self, check_name, check_path, CustomGame, GameList};
use p0und_core::guard;
use p0und_core::journal::Scope;

/// The active list is shared by the whole process: tests that set it take
/// turns.
static TURN: Mutex<()> = Mutex::new(());

struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new(tag: &str) -> TempDir {
        let p = std::env::temp_dir().join(format!("p0und-games-it-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn custom(n: u8) -> Game {
    Game::Custom(CustomId::new(n).unwrap())
}

fn entry(n: u8, name: &str, path: &str) -> CustomGame {
    CustomGame {
        id: CustomId::new(n).unwrap(),
        name: name.to_string(),
        path: path.to_string(),
    }
}

#[test]
fn the_built_in_games_are_written_exactly_as_before() {
    assert_eq!(
        serde_json::to_string(&Game::Fortnite).unwrap(),
        "\"fortnite\""
    );
    assert_eq!(
        serde_json::to_string(&Game::Valorant).unwrap(),
        "\"valorant\""
    );
    assert_eq!(
        serde_json::to_string(&Scope::Session {
            game: Game::Valorant
        })
        .unwrap(),
        "{\"Session\":{\"game\":\"valorant\"}}"
    );
    assert_eq!(
        serde_json::from_str::<Scope>("{\"Session\":{\"game\":\"fortnite\"}}").unwrap(),
        Scope::Session {
            game: Game::Fortnite
        }
    );
    let profile = p0und_core::session::Profile::new(Game::Fortnite);
    let text = toml::to_string_pretty(&profile).unwrap();
    assert!(text.contains("game = \"fortnite\""), "{text}");
    assert_eq!(
        toml::from_str::<p0und_core::session::Profile>(&text).unwrap(),
        profile
    );
}

#[test]
fn an_added_game_is_written_as_custom_and_its_number() {
    assert_eq!(custom(7).id(), "custom-7");
    assert_eq!(serde_json::to_string(&custom(7)).unwrap(), "\"custom-7\"");
    assert_eq!(
        serde_json::from_str::<Game>("\"custom-7\"").unwrap(),
        custom(7)
    );
    assert_eq!(
        serde_json::from_str::<Scope>("{\"Session\":{\"game\":\"custom-32\"}}").unwrap(),
        Scope::Session { game: custom(32) }
    );
    for n in 1..=32 {
        let g = custom(n);
        assert_eq!(Game::from_id(g.id()), Some(g));
    }
    let profile = p0und_core::session::Profile::new(custom(3));
    let text = toml::to_string_pretty(&profile).unwrap();
    assert!(text.contains("game = \"custom-3\""), "{text}");
    assert_eq!(
        toml::from_str::<p0und_core::session::Profile>(&text).unwrap(),
        profile
    );
}

#[test]
fn a_game_name_that_does_not_exist_is_refused() {
    for bad in [
        "custom-0",
        "custom-33",
        "custom-",
        "custom-07",
        "custom-7 ",
        "minecraft",
        "Fortnite",
        "",
    ] {
        assert_eq!(Game::from_id(bad), None, "{bad:?}");
        assert!(
            serde_json::from_str::<Game>(&format!("\"{bad}\"")).is_err(),
            "{bad:?}"
        );
    }
    assert!(CustomId::new(0).is_none());
    assert!(CustomId::new(33).is_none());
    assert!(serde_json::from_str::<CustomId>("0").is_err());
    assert_eq!(
        serde_json::from_str::<CustomId>("5").unwrap(),
        CustomId::new(5).unwrap()
    );
}

#[test]
fn names_are_trimmed_and_kept_short_and_printable() {
    assert_eq!(
        check_name("  Rocket League "),
        Ok("Rocket League".to_string())
    );
    assert!(check_name("").is_err());
    assert!(check_name("   ").is_err());
    assert!(check_name(&"x".repeat(25)).is_err());
    assert_eq!(check_name(&"x".repeat(24)), Ok("x".repeat(24)));
    assert!(check_name("bad\nname").is_err());
    assert!(check_name("bad\u{7}name").is_err());
}

#[test]
fn only_a_program_on_this_pc_can_be_added() {
    for good in [
        r"D:\Games\Rocket\rocket.exe",
        r"C:\Program Files (x86)\Steam\steamapps\common\Rocket League\Binaries\Win64\RocketLeague.exe",
        r"e:\g\GAME.EXE",
    ] {
        assert_eq!(check_path(good), Ok(good.to_string()), "{good}");
    }
    assert_eq!(
        check_path("  D:\\Games\\a.exe "),
        Ok("D:\\Games\\a.exe".to_string())
    );
    for bad in [
        "",
        "rocket.exe",
        r"Games\rocket.exe",
        r"\\server\share\rocket.exe",
        r"\\?\D:\Games\rocket.exe",
        r"D:/Games/rocket.exe",
        r"D:\Games\..\rocket.exe",
        r"D:\Games\.\rocket.exe",
        r"D:\Games\\rocket.exe",
        r"D:\Games\rocket.exe:stream",
        r"D:\Games\ro*ket.exe",
        "D:\\Games\\ro\"cket.exe",
        "D:\\Games\\ro\ncket.exe",
        r"D:\Games\rocket.bat",
        r"D:\Games\rocket",
        r"D:\Games\.exe",
        r"D:\Games\rocket.exe\",
        r"C:\Windows\System32\notepad.exe",
        r"c:\WINDOWS\notepad.exe",
    ] {
        assert!(check_path(bad).is_err(), "{bad:?} was accepted");
    }
    let long = format!(r"D:\{}\a.exe", "x".repeat(260));
    assert!(check_path(&long).is_err());
}

#[test]
fn programs_that_are_not_a_games_own_program_are_refused() {
    for bad in [
        // Already built in, or a launcher or anti-cheat part.
        r"D:\Epic Games\Fortnite\FortniteClient-Win64-Shipping.exe",
        r"D:\Riot Games\VALORANT\live\VALORANT.exe",
        r"D:\x\RiotClientServices.exe",
        r"D:\x\EasyAntiCheat_EOS.exe",
        r"D:\x\vgc.exe",
        r"D:\Epic Games\Launcher\Portal\Binaries\Win64\thing.exe",
        // Always running, so "the game" would never close.
        r"D:\x\explorer.exe",
        r"D:\x\svchost.exe",
        r"D:\x\dwm.exe",
        r"D:\Steam\steam.exe",
        r"D:\Steam\steamwebhelper.exe",
        r"D:\x\Battle.net.exe",
        // Launchers by name, wherever they are.
        r"D:\Games\Minecraft\MinecraftLauncher.exe",
        r"D:\Rockstar Games\Launcher\Launcher.exe",
        r"D:\x\Battle.net Launcher.exe",
        // Windows' own protection, which is not under \Windows.
        r"C:\Program Files\Windows Defender\MsMpEng.exe",
        r"C:\ProgramData\Microsoft\Windows Defender\Platform\4.18\MsMpEng.exe",
        // Explorer reads a comma as the end of the path.
        r"D:\Games\Rocket,2\rocket.exe",
        // This app.
        r"D:\x\p0und-ui.exe",
        r"D:\x\p0und-agent.exe",
    ] {
        assert!(check_path(bad).is_err(), "{bad:?} was accepted");
    }
}

#[test]
fn adding_gives_the_lowest_free_number_and_refuses_a_repeat() {
    let mut list = GameList::default();
    let a = list.add("Rocket", r"D:\Games\Rocket\rocket.exe").unwrap();
    let b = list.add("Chess", r"D:\Games\Chess\chess.exe").unwrap();
    assert_eq!((a.id.number(), b.id.number()), (1, 2));
    assert_eq!(a.exe(), "rocket.exe");
    assert_eq!(a.folder(), r"D:\Games\Rocket");
    assert_eq!(a.game(), custom(1));
    // The same program again, wherever it is, is the same game.
    assert!(list.add("Rocket 2", r"E:\Other\ROCKET.EXE").is_err());
    assert!(list.add("", r"D:\Games\New\new.exe").is_err());
    assert!(list.remove(a.id));
    assert!(!list.remove(a.id));
    let c = list.add("Go", r"D:\Games\Go\go.exe").unwrap();
    assert_eq!(c.id.number(), 1);
    assert_eq!(list.games.len(), 2);
}

#[test]
fn no_more_than_32_games() {
    let mut list = GameList::default();
    for n in 0..32 {
        list.add("G", &format!(r"D:\Games\g{n}.exe")).unwrap();
    }
    assert!(list.add("G", r"D:\Games\one-more.exe").is_err());
}

#[test]
fn the_list_is_saved_and_read_back_and_bad_lines_are_dropped() {
    let dir = TempDir::new("list");
    let (empty, dropped) = GameList::load(dir.path()).unwrap();
    assert!(empty.games.is_empty() && dropped.is_empty());

    let mut list = GameList::default();
    list.add("Rocket", r"D:\Games\Rocket\rocket.exe").unwrap();
    list.add("Chess", r"D:\Games\Chess\chess.exe").unwrap();
    list.save(dir.path()).unwrap();
    let (back, dropped) = GameList::load(dir.path()).unwrap();
    assert_eq!(back.games, list.games);
    assert!(dropped.is_empty());

    // A file edited by hand: one good line, the rest must not get in.
    std::fs::write(
        dir.path().join(games::FILE),
        r#"version = 1
[[games]]
id = 1
name = "Rocket"
path = 'D:\Games\Rocket\rocket.exe'
[[games]]
id = 1
name = "Same number"
path = 'D:\Games\Other\other.exe'
[[games]]
id = 2
name = "Same program"
path = 'E:\Else\rocket.exe'
[[games]]
id = 3
name = "Not a game"
path = 'C:\Windows\explorer.exe'
[[games]]
id = 4
name = "Network"
path = '\\server\share\game.exe'
"#,
    )
    .unwrap();
    let (back, dropped) = GameList::load(dir.path()).unwrap();
    assert_eq!(
        back.games,
        vec![entry(1, "Rocket", r"D:\Games\Rocket\rocket.exe")]
    );
    assert_eq!(dropped.len(), 4, "{dropped:?}");

    std::fs::write(dir.path().join(games::FILE), "games = 7").unwrap();
    assert!(GameList::load(dir.path()).is_err());
}

#[test]
fn an_active_game_is_recognised_by_its_program_name() {
    let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    games::activate(&[]);
    assert_eq!(Game::from_image("p0und-test-rocket.exe"), None);
    assert_eq!(game::all(), vec![Game::Fortnite, Game::Valorant]);

    games::activate(&[
        entry(4, "Rocket", r"D:\T1\p0und-test-rocket.exe"),
        entry(2, "Chess", r"D:\T2\p0und-test-chess.exe"),
    ]);
    assert_eq!(Game::from_image("P0UND-TEST-ROCKET.EXE"), Some(custom(4)));
    assert_eq!(
        Game::from_image(r"X:\any\where\p0und-test-chess.exe"),
        Some(custom(2))
    );
    assert_eq!(Game::from_image("p0und-test-rocket-helper.exe"), None);
    assert_eq!(custom(4).process_image(), "p0und-test-rocket.exe");
    assert_eq!(
        Game::Fortnite.process_image(),
        "FortniteClient-Win64-Shipping.exe"
    );
    // Built-in games first, then added games by number.
    assert_eq!(
        game::all(),
        vec![Game::Fortnite, Game::Valorant, custom(2), custom(4)]
    );
    assert_eq!(
        games::find(CustomId::new(2).unwrap()).unwrap().name,
        "Chess"
    );
    assert_eq!(games::active().len(), 2);
    // The built-in names always win.
    assert_eq!(
        Game::from_image("VALORANT-Win64-Shipping.exe"),
        Some(Game::Valorant)
    );

    games::activate(&[]);
    assert_eq!(Game::from_image("p0und-test-rocket.exe"), None);
    assert_eq!(game::all(), vec![Game::Fortnite, Game::Valorant]);
}

#[test]
fn an_active_game_and_its_folder_are_never_touched() {
    let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    assert!(!guard::is_protected("p0und-test-guarded.exe"));
    assert!(!guard::is_protected(r"D:\T3\Guarded\helper.exe"));
    games::activate(&[entry(9, "Guarded", r"D:\T3\Guarded\p0und-test-guarded.exe")]);
    assert!(guard::is_protected("P0und-Test-Guarded.exe"));
    assert!(guard::is_protected(r"E:\copy\p0und-test-guarded.exe"));
    assert!(guard::is_protected(r"d:\t3\guarded\helper.exe"));
    assert!(guard::is_protected(r"D:/T3/Guarded/bin/anticheat.exe"));
    assert!(!guard::is_protected(r"D:\T3\GuardedNot\helper.exe"));
    assert!(!guard::is_protected(r"D:\T3\other.exe"));
    // The process list names a folder by its device, not its drive letter.
    assert!(guard::is_protected(
        r"\Device\HarddiskVolume3\T3\Guarded\helper.exe"
    ));
    assert!(guard::is_protected(r"\\?\D:\T3\Guarded\bin\helper.exe"));
    assert!(!guard::is_protected(
        r"\Device\HarddiskVolume3\T3\GuardedNot\helper.exe"
    ));
    assert!(!guard::is_protected(
        r"\Device\HarddiskVolume3\T3\other.exe"
    ));
    // Taking a game off the list does not take its protection away while
    // this program keeps running.
    games::activate(&[]);
    assert!(guard::is_protected("p0und-test-guarded.exe"));
    assert!(guard::is_protected(r"D:\T3\Guarded\helper.exe"));
}

fn running(images: &[&str]) -> Vec<p0und_core::devmode::ProcInfo> {
    images
        .iter()
        .enumerate()
        .map(|(i, image)| p0und_core::devmode::ProcInfo {
            pid: 100 + i as u32,
            ppid: 4,
            image: image.to_string(),
        })
        .collect()
}

#[test]
fn an_added_game_starting_and_closing_is_noticed_like_a_built_in_one() {
    use p0und_core::session::{GameEvent, GameTracker};
    let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    games::activate(&[entry(5, "Tracked", r"D:\T5\p0und-test-tracked.exe")]);
    let mut tracker = GameTracker::new();
    assert_eq!(tracker.update(&running(&["notepad.exe"])), vec![]);
    assert_eq!(
        tracker.update(&running(&[
            "P0UND-TEST-TRACKED.EXE",
            "FortniteClient-Win64-Shipping.exe"
        ])),
        vec![
            GameEvent::Started(Game::Fortnite),
            GameEvent::Started(custom(5))
        ]
    );
    assert_eq!(
        tracker.update(&running(&["p0und-test-tracked.exe"])),
        vec![]
    );
    assert_eq!(
        tracker.update(&running(&["p0und-test-tracked.exe"])),
        vec![GameEvent::Stopped(Game::Fortnite)]
    );
    assert_eq!(tracker.update(&running(&[])), vec![]);
    assert_eq!(
        tracker.update(&running(&[])),
        vec![GameEvent::Stopped(custom(5))]
    );
    games::activate(&[]);
}

#[test]
fn a_game_taken_off_the_list_while_open_still_gets_its_close() {
    use p0und_core::session::{GameEvent, GameTracker};
    let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    games::activate(&[entry(6, "Leaving", r"D:\T6\p0und-test-leaving.exe")]);
    let mut tracker = GameTracker::new();
    assert_eq!(
        tracker.update(&running(&["p0und-test-leaving.exe"])),
        vec![GameEvent::Started(custom(6))]
    );
    games::activate(&[]);
    // Its program no longer counts as a game, so it reads as closed.
    assert_eq!(
        tracker.update(&running(&["p0und-test-leaving.exe"])),
        vec![]
    );
    assert_eq!(
        tracker.update(&running(&["p0und-test-leaving.exe"])),
        vec![GameEvent::Stopped(custom(6))]
    );
    assert_eq!(
        tracker.update(&running(&["p0und-test-leaving.exe"])),
        vec![]
    );
}

#[test]
fn an_added_game_stretches_the_screen_without_touching_its_files() {
    use p0und_core::display::DisplayMode;
    use p0und_core::stretch::{plan_stretch, preset_by_id, StretchKind, StretchStep};
    let native = DisplayMode {
        w: 1920,
        h: 1080,
        hz: 240,
    };
    let preset = preset_by_id("1440x1080").unwrap();
    let listed = [
        native,
        DisplayMode {
            w: 1440,
            h: 1080,
            hz: 240,
        },
    ];
    let steps = plan_stretch(custom(1), &preset, StretchKind::Stretched, native, &listed);
    assert_eq!(steps.len(), 2, "{steps:?}");
    assert!(matches!(steps[0], StretchStep::SetMode(m) if (m.w, m.h) == (1440, 1080)));
    assert!(matches!(steps[1], StretchStep::SetScaling(_)));
    // A built-in game also gets its config edit, as before.
    let built_in = plan_stretch(
        Game::Fortnite,
        &preset,
        StretchKind::Stretched,
        native,
        &listed,
    );
    assert_eq!(built_in.len(), 3);
    assert!(matches!(built_in[2], StretchStep::EditConfig(..)));
}

#[test]
fn an_added_game_keeps_its_own_colour_setting() {
    use p0und_core::vibrance::VibranceSaved;
    let mut saved = VibranceSaved::default();
    let plain = serde_json::to_string(&saved).unwrap();
    assert!(!plain.contains("added"), "{plain}");
    saved.set(custom(3), Some(180));
    saved.set(Game::Fortnite, Some(70));
    assert_eq!(saved.get(custom(3)), Some(100));
    assert_eq!(saved.get(custom(4)), None);
    assert_eq!(saved.get(Game::Fortnite), Some(70));
    let back: VibranceSaved =
        serde_json::from_str(&serde_json::to_string(&saved).unwrap()).unwrap();
    assert_eq!(back, saved);
    saved.set(custom(3), None);
    assert_eq!(saved.get(custom(3)), None);
    // A file edited by hand cannot smuggle in other names.
    let odd: VibranceSaved =
        serde_json::from_str(r#"{"added":{"custom-2":250,"fortnite":10,"nonsense":5}}"#).unwrap();
    let clean = odd.clamped();
    assert_eq!(clean.get(custom(2)), Some(100));
    assert_eq!(clean.added.len(), 1);
}

#[test]
fn a_game_in_the_top_folder_of_a_drive_does_not_protect_the_whole_drive() {
    let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    games::activate(&[entry(10, "Top", r"T:\p0und-test-top.exe")]);
    assert!(guard::is_protected("p0und-test-top.exe"));
    assert!(!guard::is_protected(r"T:\anything\else.exe"));
    assert!(!guard::is_protected(r"T:\else.exe"));
    assert!(!guard::is_protected(r"\Device\HarddiskVolume9\else.exe"));
    games::activate(&[]);
}

#[test]
fn a_game_in_a_protected_folder_is_told_apart_from_a_built_in_one() {
    assert_eq!(
        check_path(r"D:\Riot Games\League of Legends\LeagueClient.exe"),
        Err("Games in that folder cannot be added.".to_string())
    );
    assert_eq!(
        check_path(r"D:\x\RiotClientServices.exe"),
        Err("That game is built in already, or is not the game itself.".to_string())
    );
}

#[test]
fn a_list_that_cannot_be_read_is_set_aside_not_overwritten() {
    let dir = TempDir::new("aside");
    // Nothing there: an empty list and nothing to say.
    let (list, notes) = GameList::load_or_set_aside(dir.path());
    assert!(list.games.is_empty() && notes.is_empty());

    let broken = "games = 7";
    std::fs::write(dir.path().join(games::FILE), broken).unwrap();
    let (list, notes) = GameList::load_or_set_aside(dir.path());
    assert!(list.games.is_empty());
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(!dir.path().join(games::FILE).exists());
    let kept = dir.path().join(format!("{}.bad", games::FILE));
    assert_eq!(std::fs::read_to_string(&kept).unwrap(), broken);

    // The next add starts a new file; the old one is still there to mend.
    let mut list = list;
    list.add("Rocket", r"D:\Games\Rocket\rocket.exe").unwrap();
    list.save(dir.path()).unwrap();
    assert_eq!(std::fs::read_to_string(&kept).unwrap(), broken);
    let (back, notes) = GameList::load_or_set_aside(dir.path());
    assert_eq!(back.games.len(), 1);
    assert!(notes.is_empty());
}
