//! The command-line tool leaves the added games' programs alone too.

use p0und_core::games::GameList;
use p0und_core::guard;

#[test]
fn the_saved_list_of_added_games_is_protected_here_as_well() {
    let dir = std::env::temp_dir().join(format!("p0und-cli-added-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut list = GameList::default();
    list.add("Rocket", r"D:\Games\CliRocket\cli-it-rocket.exe")
        .unwrap();
    list.save(&dir).unwrap();

    assert!(!guard::is_protected("cli-it-rocket.exe"));
    p0und_cli::protect_added_games(&dir);
    assert!(guard::is_protected("cli-it-rocket.exe"));
    assert!(guard::is_protected(
        r"\Device\HarddiskVolume3\Games\CliRocket\helper.exe"
    ));

    // A list that cannot be read is left exactly as it is.
    std::fs::write(dir.join(p0und_core::games::FILE), "games = 7").unwrap();
    p0und_cli::protect_added_games(&dir);
    assert_eq!(
        std::fs::read_to_string(dir.join(p0und_core::games::FILE)).unwrap(),
        "games = 7"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
