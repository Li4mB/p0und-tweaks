//! `p0und restore-config`: parser and flow, on synthetic files in a temp dir.

use std::fs;
use std::path::PathBuf;

use p0und_cli::restore_config::{count_differing, differing_line, restore_config_with};
use p0und_cli::{parse_args, Command};
use p0und_core::game::Game;

fn args(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

fn temp(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "p0und-restorecfg-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&p).unwrap();
    p
}

fn run(game: Game, yes: bool, images: &[&str], files: &[PathBuf]) -> (i32, String, String) {
    let (mut o, mut e) = (Vec::new(), Vec::new());
    let imgs = Ok(images.iter().map(|s| s.to_string()).collect());
    let code = restore_config_with(game, yes, imgs, files, &mut o, &mut e);
    (
        code,
        String::from_utf8(o).unwrap(),
        String::from_utf8(e).unwrap(),
    )
}

#[test]
fn parser_accepts_both_games_and_the_yes_flag_only() {
    assert_eq!(
        parse_args(&args(&["restore-config", "fortnite"])),
        Ok(Command::RestoreConfig {
            game: Game::Fortnite,
            yes: false
        })
    );
    assert_eq!(
        parse_args(&args(&["restore-config", "valorant", "--yes"])),
        Ok(Command::RestoreConfig {
            game: Game::Valorant,
            yes: true
        })
    );
    for bad in [
        vec!["restore-config"],
        vec!["restore-config", "chess"],
        vec!["restore-config", "fortnite", "--force"],
        vec!["restore-config", "--yes", "fortnite"],
        vec!["restore-config", "fortnite", "--yes", "x"],
    ] {
        assert!(parse_args(&args(&bad)).is_err(), "{bad:?}");
    }
}

#[test]
fn dry_run_lists_keys_and_yes_restores_and_keeps_the_backup() {
    let d = temp("flow");
    let f = d.join("GameUserSettings.ini");
    let bak = d.join("GameUserSettings.ini.p0und.bak");
    fs::write(&f, "[S]\nResX=2560\n").unwrap();
    fs::write(&bak, "[S]\nResX=1920\n").unwrap();
    let files = [f.clone()];
    assert_eq!(count_differing(&files), 1);
    assert_eq!(
        differing_line(&files),
        "game configs differing from their backup: 1"
    );

    let (code, out, _) = run(Game::Fortnite, false, &["explorer.exe"], &files);
    assert_eq!(code, 0);
    assert!(out.contains("ResX"), "{out}");
    assert!(out.contains("--yes"), "{out}");
    assert_eq!(fs::read_to_string(&f).unwrap(), "[S]\nResX=2560\n");

    let (code, out, _) = run(Game::Fortnite, true, &["explorer.exe"], &files);
    assert_eq!(code, 0, "{out}");
    assert_eq!(fs::read_to_string(&f).unwrap(), "[S]\nResX=1920\n");
    assert!(bak.is_file());
    assert_eq!(count_differing(&files), 0);
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn byte_only_differences_are_reported_as_such_not_as_nothing_to_do() {
    let d = temp("bytes");
    let f = d.join("GameUserSettings.ini");
    let (crlf, lf) = ("[S]\r\nResX=1920\r\n", "[S]\nResX=1920\n");
    fs::write(&f, crlf).unwrap();
    fs::write(d.join("GameUserSettings.ini.p0und.bak"), lf).unwrap();
    let files = [f.clone()];
    let (code, out, _) = run(Game::Fortnite, false, &[], &files);
    assert_eq!(code, 0);
    assert!(out.contains("whitespace or encoding"), "{out}");
    assert!(!out.contains("nothing to do"), "{out}");
    let (_, out, _) = run(Game::Fortnite, true, &[], &files);
    assert!(out.contains("restored"), "{out}");
    assert_eq!(fs::read_to_string(&f).unwrap(), lf);
    let (_, out, _) = run(Game::Fortnite, true, &[], &files);
    assert!(out.contains("nothing to do"), "{out}");
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn refuses_while_the_game_image_is_running() {
    let d = temp("running");
    let f = d.join("GameUserSettings.ini");
    fs::write(&f, "[S]\nResX=2560\n").unwrap();
    fs::write(d.join("GameUserSettings.ini.p0und.bak"), "[S]\nResX=1920\n").unwrap();
    for (game, image) in [
        (Game::Fortnite, "FortniteClient-Win64-Shipping.exe"),
        (Game::Valorant, "VALORANT-Win64-Shipping.exe"),
    ] {
        let (code, _, err) = run(game, true, &[image], std::slice::from_ref(&f));
        assert_eq!(code, 1);
        assert!(err.contains("running"), "{err}");
        assert_eq!(fs::read_to_string(&f).unwrap(), "[S]\nResX=2560\n");
    }
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn no_backup_and_no_file_are_clear_failures() {
    let d = temp("nobak");
    let f = d.join("GameUserSettings.ini");
    fs::write(&f, "[S]\nResX=2560\n").unwrap();
    let (code, _, err) = run(Game::Fortnite, true, &[], std::slice::from_ref(&f));
    assert_eq!(code, 1);
    assert!(err.contains("no backup"), "{err}");
    let (code, _, err) = run(Game::Fortnite, true, &[], &[]);
    assert_eq!(code, 1);
    assert!(err.contains("no fortnite config"), "{err}");
    assert_eq!(count_differing(&[f]), 0);
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn a_failed_process_listing_changes_nothing() {
    let (mut o, mut e) = (Vec::new(), Vec::new());
    let code = restore_config_with(
        Game::Fortnite,
        true,
        Err(std::io::Error::other("boom")),
        &[],
        &mut o,
        &mut e,
    );
    assert_eq!(code, 1);
}
