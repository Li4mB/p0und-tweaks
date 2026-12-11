//! Games the user added: adding and removing them through the agent, and a
//! whole session of one, against fakes. Nothing here touches the machine.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use p0und_agent::{Agent, AgentDeps};
use p0und_core::devmode::ProcInfo;
use p0und_core::game::{CustomId, Game};
use p0und_core::games::{self, CustomGame, GameList};
use p0und_core::ipc::{BenchSpec, Request, Response, StatusInfo};
use p0und_core::session::Profile;
use p0und_core::state::{FakeSystem, Hive, StateKey};
use p0und_core::tweak::{Cadence, Evidence, Risk, TweakSpec};

/// The list of added games is one per process: these tests take turns.
static TURN: Mutex<()> = Mutex::new(());

fn turn() -> MutexGuard<'static, ()> {
    TURN.lock().unwrap_or_else(|e| e.into_inner())
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        static N: AtomicU32 = AtomicU32::new(0);
        let p = std::env::temp_dir().join(format!(
            "p0und-custom-it-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const ROCKET: &str = r"D:\Games\Rocket\zz-it-rocket.exe";
const ROCKET_EXE: &str = "zz-it-rocket.exe";
const CHESS: &str = r"D:\Games\Chess\zz-it-chess.exe";

fn reg(name: &str) -> StateKey {
    StateKey::Registry {
        hive: Hive::Hkcu,
        path: "Software\\p0und-test".to_string(),
        name: name.to_string(),
    }
}

fn spec(id: &'static str, cadence: Cadence, key: &str, value: &str) -> TweakSpec {
    TweakSpec {
        id,
        title: "test tweak",
        risk: Risk::None,
        evidence: Evidence::Proven,
        cadence,
        sets: vec![(reg(key), value.to_string())],
        needs_reboot: false,
        source: "test",
        default_enabled: false,
        requires: vec![],
    }
}

#[derive(Clone, Default)]
struct Script(Arc<Mutex<Vec<ProcInfo>>>);

impl Script {
    fn running(&self, images: &[&str]) {
        *self.0.lock().unwrap() = images
            .iter()
            .enumerate()
            .map(|(i, image)| ProcInfo {
                pid: 100 + i as u32,
                ppid: 4,
                image: image.to_string(),
            })
            .collect();
    }

    fn source(&self) -> Box<dyn FnMut() -> io::Result<Vec<ProcInfo>> + Send> {
        let s = self.clone();
        Box::new(move || Ok(s.0.lock().unwrap().clone()))
    }
}

struct Rig {
    d: TempDir,
    script: Script,
}

impl Rig {
    fn new() -> Rig {
        let rig = Rig {
            d: TempDir::new(),
            script: Script::default(),
        };
        rig.script.running(&["System"]);
        rig
    }

    fn deps(&self) -> AgentDeps<FakeSystem> {
        let sys = FakeSystem::new()
            .with(reg("a"), "a0")
            .with(reg("st"), "st0");
        let mut deps = AgentDeps::new(
            sys,
            self.d.path().join("journal"),
            self.d.path().join("profiles"),
            self.script.source(),
        );
        deps.settings_dir = self.d.path().to_path_buf();
        deps.specs = vec![
            spec("ta", Cadence::PerSession, "a", "a1"),
            spec("stand", Cadence::Standing, "st", "st1"),
        ];
        deps
    }

    fn agent(&self) -> Agent<FakeSystem> {
        Agent::start(self.deps()).unwrap()
    }
}

fn status(a: &mut Agent<FakeSystem>) -> StatusInfo {
    match a.handle_request(Request::Status) {
        Response::Status(s) => s,
        other => panic!("not a status: {other:?}"),
    }
}

fn add(a: &mut Agent<FakeSystem>, name: &str, path: &str) -> Result<CustomGame, String> {
    match a.handle_request(Request::AddGame {
        name: name.to_string(),
        path: path.to_string(),
    }) {
        Response::Json(v) => Ok(serde_json::from_value(v).unwrap()),
        Response::Error(e) => Err(e),
        other => panic!("unexpected answer: {other:?}"),
    }
}

fn val(a: &Agent<FakeSystem>, name: &str) -> Option<String> {
    a.session().sys().get(&reg(name)).cloned()
}

fn custom(n: u8) -> Game {
    Game::Custom(CustomId::new(n).unwrap())
}

fn profile(game: Game, tweaks: &[&str]) -> Profile {
    let mut p = Profile::new(game);
    p.tweak_ids = tweaks.iter().map(|t| t.to_string()).collect();
    p
}

#[test]
fn an_added_game_is_listed_saved_and_recognised() {
    let _turn = turn();
    let rig = Rig::new();
    let mut a = rig.agent();
    assert!(status(&mut a).added_games.is_empty());

    let rocket = add(&mut a, " Rocket ", ROCKET).unwrap();
    assert_eq!(rocket.name, "Rocket");
    assert_eq!(rocket.game(), custom(1));
    let chess = add(&mut a, "Chess", CHESS).unwrap();
    assert_eq!(chess.game(), custom(2));

    assert_eq!(
        status(&mut a).added_games,
        vec![rocket.clone(), chess.clone()]
    );
    let (saved, dropped) = GameList::load(rig.d.path()).unwrap();
    assert_eq!(saved.games, vec![rocket, chess]);
    assert!(dropped.is_empty());
    assert_eq!(Game::from_image(ROCKET_EXE), Some(custom(1)));
    assert!(p0und_core::guard::is_protected(ROCKET_EXE));
}

#[test]
fn a_program_that_is_not_a_game_is_refused_and_nothing_is_saved() {
    let _turn = turn();
    let rig = Rig::new();
    let mut a = rig.agent();
    add(&mut a, "Rocket", ROCKET).unwrap();
    for (name, path) in [
        ("Windows", r"C:\Windows\explorer.exe"),
        ("Share", r"\\server\share\game.exe"),
        ("Steam", r"D:\Steam\steam.exe"),
        (
            "Fortnite",
            r"D:\Epic Games\Fortnite\FortniteClient-Win64-Shipping.exe",
        ),
        ("Again", r"E:\Elsewhere\ZZ-IT-ROCKET.EXE"),
        ("", r"D:\Games\Other\zz-it-other.exe"),
        ("Dots", r"D:\Games\..\zz-it-other.exe"),
    ] {
        assert!(add(&mut a, name, path).is_err(), "{path} was added");
    }
    assert_eq!(status(&mut a).added_games.len(), 1);
    assert_eq!(GameList::load(rig.d.path()).unwrap().0.games.len(), 1);
}

#[test]
fn an_added_game_gets_its_in_game_tweaks_while_it_is_open() {
    let _turn = turn();
    let rig = Rig::new();
    let mut a = rig.agent();
    let rocket = add(&mut a, "Rocket", ROCKET).unwrap().game();
    assert_eq!(
        a.handle_request(Request::SetProfile(profile(rocket, &["ta"]))),
        Response::Ok
    );

    rig.script.running(&["System", "Zz-It-Rocket.exe"]);
    a.poll_once();
    assert_eq!(a.session().active(), Some(rocket));
    assert_eq!(status(&mut a).active_game, Some(rocket));
    assert_eq!(val(&a, "a").as_deref(), Some("a1"));

    rig.script.running(&["System"]);
    a.poll_once();
    a.poll_once();
    assert_eq!(a.session().active(), None);
    assert_eq!(val(&a, "a").as_deref(), Some("a0"));
    assert_eq!(a.session().journal().pending().len(), 0);
}

#[test]
fn a_game_can_be_removed_while_it_is_open_and_leaves_nothing_behind() {
    let _turn = turn();
    let rig = Rig::new();
    let mut a = rig.agent();
    let rocket = add(&mut a, "Rocket", ROCKET).unwrap().game();
    a.handle_request(Request::SetProfile(profile(rocket, &["ta"])));
    let profile_file = rig.d.path().join("profiles").join("custom-1.toml");
    assert!(profile_file.is_file());

    // Open, with its in-game tweak on. (A program picked by mistake, a
    // launcher say, may never close: it must still be removable.)
    rig.script.running(&["System", ROCKET_EXE]);
    a.poll_once();
    assert_eq!(a.session().active(), Some(rocket));
    assert_eq!(val(&a, "a").as_deref(), Some("a1"));

    assert_eq!(
        a.handle_request(Request::RemoveGame { game: rocket }),
        Response::Ok
    );
    assert!(status(&mut a).added_games.is_empty());
    assert!(GameList::load(rig.d.path()).unwrap().0.games.is_empty());
    assert!(!profile_file.exists());
    assert_eq!(Game::from_image(ROCKET_EXE), None);
    // Its program is still open, but it is no game any more: that reads as
    // the game closing, and its tweak is put back.
    a.poll_once();
    a.poll_once();
    assert_eq!(a.session().active(), None);
    assert_eq!(val(&a, "a").as_deref(), Some("a0"));
    assert_eq!(a.session().journal().pending().len(), 0);

    // Its program opening again is no longer a game starting.
    rig.script.running(&["System", ROCKET_EXE]);
    a.poll_once();
    assert_eq!(a.session().active(), None);
    assert_eq!(val(&a, "a").as_deref(), Some("a0"));
    rig.script.running(&["System"]);
    a.poll_once();

    // The next game under the same number starts with nothing ticked.
    let chess = add(&mut a, "Chess", CHESS).unwrap().game();
    assert_eq!(chess, rocket);
    assert!(!profile_file.exists());
    rig.script.running(&["System", "zz-it-chess.exe"]);
    a.poll_once();
    assert_eq!(a.session().active(), Some(chess));
    assert_eq!(val(&a, "a").as_deref(), Some("a0"));
}

#[test]
fn removing_needs_a_game_that_was_added() {
    let _turn = turn();
    let rig = Rig::new();
    let mut a = rig.agent();
    for game in [Game::Fortnite, Game::Valorant, custom(9)] {
        let r = a.handle_request(Request::RemoveGame { game });
        assert!(matches!(r, Response::Error(_)), "{game:?}: {r:?}");
    }
}

#[test]
fn nothing_is_done_for_a_game_number_that_is_not_on_the_list() {
    let _turn = turn();
    let rig = Rig::new();
    let mut a = rig.agent();
    add(&mut a, "Rocket", ROCKET).unwrap();
    let ghost = custom(7);
    for req in [
        Request::SetProfile(profile(ghost, &["ta"])),
        Request::SetVibrance {
            game: ghost,
            percent: 70,
        },
        Request::ApplyStretch {
            game: ghost,
            preset: "1440x1080".to_string(),
        },
        Request::ApplyTweakTest {
            tweak_id: "ta".to_string(),
            game: ghost,
        },
        Request::ApplyProfileNow { game: ghost },
        Request::RestoreNative { game: ghost },
    ] {
        let text = format!("{req:?}");
        let r = a.handle_request(req);
        assert!(matches!(r, Response::Error(_)), "{text}: {r:?}");
    }
    assert!(!rig.d.path().join("profiles").join("custom-7.toml").exists());
    assert_eq!(val(&a, "a").as_deref(), Some("a0"));
}

#[test]
fn frame_recording_is_not_offered_for_an_added_game() {
    let _turn = turn();
    let rig = Rig::new();
    let mut a = rig.agent();
    let rocket = add(&mut a, "Rocket", ROCKET).unwrap().game();
    let r = a.handle_request(Request::StartBench(BenchSpec {
        game: rocket,
        label: "x".to_string(),
        seconds: 10,
    }));
    assert!(matches!(r, Response::Error(_)), "{r:?}");
}

#[test]
fn the_list_is_back_after_the_agent_restarts() {
    let _turn = turn();
    let rig = Rig::new();
    let rocket = {
        let mut a = rig.agent();
        add(&mut a, "Rocket", ROCKET).unwrap()
    };
    games::activate(&[]);
    assert_eq!(Game::from_image(ROCKET_EXE), None);

    let mut deps = rig.deps();
    deps.games = GameList::load(rig.d.path()).unwrap().0;
    let mut a = Agent::start(deps).unwrap();
    assert_eq!(status(&mut a).added_games, vec![rocket.clone()]);
    assert_eq!(Game::from_image(ROCKET_EXE), Some(rocket.game()));
    rig.script.running(&["System", ROCKET_EXE]);
    a.poll_once();
    assert_eq!(a.session().active(), Some(rocket.game()));
}

// ------------------------------------------------------------- stretching

const DEV: &str = r"\\.\DISPLAY1";
const NATIVE: p0und_core::display::DisplayMode = p0und_core::display::DisplayMode {
    w: 1920,
    h: 1080,
    hz: 200,
};

/// A screen that offers every known size, on a PC where no game has a
/// config file this app knows.
struct Screen;

impl p0und_core::stretch::StretchHost for Screen {
    fn primary_device(&mut self) -> Result<String, String> {
        Ok(DEV.to_string())
    }
    fn native_mode(&mut self, _d: &str) -> Result<p0und_core::display::DisplayMode, String> {
        Ok(NATIVE)
    }
    fn available_modes(
        &mut self,
        _d: &str,
    ) -> Result<Vec<p0und_core::display::DisplayMode>, String> {
        let mut v = vec![NATIVE];
        for preset in p0und_core::stretch::PRESETS {
            v.push(p0und_core::display::DisplayMode {
                w: preset.w,
                h: preset.h,
                hz: 200,
            });
        }
        Ok(v)
    }
    fn nv_scaling_supported(&mut self, _d: &str) -> bool {
        true
    }
    fn game_running(&mut self, _g: Game) -> bool {
        false
    }
    fn config_path(&mut self, _g: Game) -> Option<PathBuf> {
        None
    }
}

struct Elevated;

impl p0und_agent::Elevation for Elevated {
    fn is_elevated(&self) -> bool {
        true
    }
}

fn mode_key() -> StateKey {
    StateKey::DisplayMode {
        device: DEV.to_string(),
    }
}

#[test]
fn an_added_game_plays_stretched_and_the_screen_comes_back_when_it_closes() {
    let _turn = turn();
    let rig = Rig::new();
    let mut deps = rig.deps();
    deps.sys = FakeSystem::new()
        .with(reg("a"), "a0")
        .with(mode_key(), &NATIVE.to_text())
        .with(
            StateKey::NvScaling {
                device: DEV.to_string(),
            },
            "1",
        );
    deps.parts = p0und_agent::AgentParts {
        stretch_host: Some(Box::new(Screen)),
        elevation: Box::new(Elevated),
        ..p0und_agent::AgentParts::default()
    };
    let mut a = Agent::start(deps).unwrap();
    let rocket = add(&mut a, "Rocket", ROCKET).unwrap().game();

    let r = a.handle_request(Request::ApplyStretch {
        game: rocket,
        preset: "1440x1080-stretched".to_string(),
    });
    assert_eq!(r, Response::Ok);
    assert_eq!(status(&mut a).armed_stretch, Some(rocket));
    assert_eq!(
        a.session().sys().get(&mode_key()).map(String::as_str),
        Some("1440x1080@200")
    );

    rig.script.running(&["System", ROCKET_EXE]);
    a.poll_once();
    assert_eq!(a.session().active(), Some(rocket));
    assert_eq!(
        a.session().sys().get(&mode_key()).map(String::as_str),
        Some("1440x1080@200")
    );

    rig.script.running(&["System"]);
    a.poll_once();
    a.poll_once();
    assert_eq!(a.session().active(), None);
    assert_eq!(
        a.session().sys().get(&mode_key()).map(String::as_str),
        Some("1920x1080@200")
    );
    assert_eq!(a.session().journal().pending().len(), 0);
    // The choice is kept for next time.
    let saved = Profile::load(&rig.d.path().join("profiles"), rocket)
        .unwrap()
        .unwrap();
    assert_eq!(saved.stretch.as_deref(), Some("1440x1080-stretched"));
}

#[test]
fn removing_a_closed_game_undoes_what_was_applied_for_it_ahead_of_time() {
    let _turn = turn();
    let rig = Rig::new();
    let mut a = rig.agent();
    let rocket = add(&mut a, "Rocket", ROCKET).unwrap().game();
    a.handle_request(Request::SetProfile(profile(rocket, &["ta"])));
    // Its tweaks applied before it was started.
    let r = a.handle_request(Request::ApplyProfileNow { game: rocket });
    assert!(!matches!(r, Response::Error(_)), "{r:?}");
    assert_eq!(val(&a, "a").as_deref(), Some("a1"));

    assert_eq!(
        a.handle_request(Request::RemoveGame { game: rocket }),
        Response::Ok
    );
    assert_eq!(val(&a, "a").as_deref(), Some("a0"));
    assert_eq!(a.session().journal().pending().len(), 0);
}

#[test]
fn a_game_is_not_added_while_another_is_open() {
    let _turn = turn();
    let rig = Rig::new();
    let mut a = rig.agent();
    rig.script
        .running(&["System", "FortniteClient-Win64-Shipping.exe"]);
    a.poll_once();
    assert_eq!(a.session().active(), Some(Game::Fortnite));
    let refused = add(&mut a, "Rocket", ROCKET).unwrap_err();
    assert_eq!(refused, "Close your game first, then add the new one.");
    assert!(status(&mut a).added_games.is_empty());
    assert!(!rig.d.path().join(games::FILE).exists());

    rig.script.running(&["System"]);
    a.poll_once();
    a.poll_once();
    add(&mut a, "Rocket", ROCKET).unwrap();
}
