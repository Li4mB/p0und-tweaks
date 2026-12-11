//! Game config editing: pure text edits and the guarded file write.
//!
//! Fixtures under `tests/fixtures` are synthetic (made-up values and ids);
//! `.gitattributes` keeps their line endings and BOM byte-exact. Every file
//! operation happens in a throwaway directory under the system temp dir.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use p0und_core::game::Game;
use p0und_core::gamecfg::{
    edit_and_write, fortnite_edit, read_resolution, valorant_edit, write_when_closed, GameCfgError,
    ResolutionEdit, FORTNITE_SECTION, VALORANT_SECTION,
};
use p0und_core::ini::{ini_get, ini_remove};

const FORTNITE_LF: &str = include_str!("fixtures/fortnite_gus_lf.ini");
const VALORANT_CRLF: &str = include_str!("fixtures/valorant_gus_crlf.ini");
const VALORANT_BOM: &str = include_str!("fixtures/valorant_gus_bom_lf.ini");

const BOM: char = '\u{feff}';

fn edit(w: u32, h: u32, mode: Option<u8>) -> ResolutionEdit {
    ResolutionEdit {
        w,
        h,
        fullscreen_mode: mode,
    }
}

/// Lines (without terminators) present only in `old` and only in `new`, as a
/// multiset difference, both sorted.
fn line_diff(old: &str, new: &str) -> (Vec<String>, Vec<String>) {
    let norm = |t: &str| -> Vec<String> {
        t.split('\n')
            .map(|l| l.trim_end_matches('\r').to_string())
            .collect()
    };
    let mut o = norm(old);
    let mut n = norm(new);
    let mut only_old = Vec::new();
    for l in std::mem::take(&mut o) {
        if let Some(p) = n.iter().position(|x| *x == l) {
            n.remove(p);
        } else {
            only_old.push(l);
        }
    }
    only_old.sort();
    n.sort();
    (only_old, n)
}

fn sorted(v: &[&str]) -> Vec<String> {
    let mut s: Vec<String> = v.iter().map(|x| x.to_string()).collect();
    s.sort();
    s
}

fn line_index(text: &str, line: &str) -> usize {
    text.lines()
        .position(|l| l.trim_start_matches(BOM) == line)
        .unwrap_or_else(|| panic!("no line {line:?}"))
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        static N: AtomicU32 = AtomicU32::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let p = std::env::temp_dir().join(format!(
            "p0und-gamecfg-it-{}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst),
            nanos
        ));
        fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }
    fn path(&self) -> &Path {
        &self.0
    }
    fn file(&self) -> PathBuf {
        self.0.join("GameUserSettings.ini")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if let Ok(rd) = fs::read_dir(&self.0) {
            for e in rd.flatten() {
                if let Ok(m) = e.metadata() {
                    let mut p = m.permissions();
                    if p.readonly() {
                        #[allow(clippy::permissions_set_readonly_false)]
                        p.set_readonly(false);
                        let _ = fs::set_permissions(e.path(), p);
                    }
                }
            }
        }
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn bak(file: &Path) -> PathBuf {
    let mut s = file.as_os_str().to_owned();
    s.push(".p0und.bak");
    PathBuf::from(s)
}

fn sibling_of(file: &Path, suffix: &str) -> PathBuf {
    let mut s = file.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

fn dir_names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

fn set_readonly(path: &Path, ro: bool) {
    let mut p = fs::metadata(path).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    p.set_readonly(ro);
    fs::set_permissions(path, p).unwrap();
}

// ------------------------------------------------------------- validation

#[test]
fn validate_accepts_bounds() {
    for (w, h, m) in [
        (320, 320, None),
        (16384, 16384, Some(2)),
        (1920, 1080, Some(0)),
        (1920, 1080, Some(1)),
    ] {
        assert_eq!(edit(w, h, m).validate(), Ok(()), "{w}x{h} {m:?}");
    }
}

#[test]
fn validate_rejects_out_of_range() {
    for (w, h, m) in [
        (319, 1080, None),
        (1920, 319, None),
        (16385, 1080, None),
        (1920, 16385, None),
        (0, 0, None),
        (u32::MAX, 1080, None),
        (1920, 1080, Some(3)),
        (1920, 1080, Some(255)),
    ] {
        assert!(
            matches!(edit(w, h, m).validate(), Err(GameCfgError::InvalidEdit(_))),
            "{w}x{h} {m:?}"
        );
    }
}

#[test]
fn edits_reject_invalid_input_and_return_no_text() {
    let bad = edit(100, 100, None);
    assert!(matches!(
        fortnite_edit(FORTNITE_LF, &bad),
        Err(GameCfgError::InvalidEdit(_))
    ));
    assert!(matches!(
        valorant_edit(VALORANT_CRLF, &bad, true),
        Err(GameCfgError::InvalidEdit(_))
    ));
}

// ---------------------------------------------------------------- fortnite

#[test]
fn fortnite_edit_touches_only_the_named_keys() {
    let out = fortnite_edit(FORTNITE_LF, &edit(1920, 1080, Some(0))).unwrap();
    let (old, new) = line_diff(FORTNITE_LF, &out);
    assert_eq!(
        old,
        sorted(&[
            "ResolutionSizeX=1280",
            "ResolutionSizeY=720",
            "LastUserConfirmedResolutionSizeX=1280",
            "LastUserConfirmedResolutionSizeY=720",
            "LastConfirmedFullscreenMode=1",
            "PreferredFullscreenMode=1",
        ])
    );
    assert_eq!(
        new,
        sorted(&[
            "ResolutionSizeX=1920",
            "ResolutionSizeY=1080",
            "LastUserConfirmedResolutionSizeX=1920",
            "LastUserConfirmedResolutionSizeY=1080",
            "LastConfirmedFullscreenMode=0",
            "PreferredFullscreenMode=0",
            "FullscreenMode=0",
        ])
    );
}

#[test]
fn fortnite_missing_fullscreen_key_is_added_inside_the_game_section() {
    let out = fortnite_edit(FORTNITE_LF, &edit(1920, 1080, Some(1))).unwrap();
    assert_eq!(
        ini_get(&out, FORTNITE_SECTION, "FullscreenMode"),
        Some("1".to_string())
    );
    // The decoy in [ChatSettings] keeps its own value, and the new line sits
    // before the next section header rather than at the end of the file.
    assert_eq!(
        ini_get(&out, "ChatSettings", "FullscreenMode"),
        Some("2".to_string())
    );
    assert!(
        line_index(&out, "FullscreenMode=1") < line_index(&out, "[RayTracing]"),
        "{out}"
    );
    assert_eq!(
        ini_get(&out, "ChatSettings", "ResolutionSizeX"),
        Some("640".to_string())
    );
    assert_eq!(ini_get(&out, "RayTracing", "FullscreenMode"), None);
}

#[test]
fn fortnite_missing_resolution_keys_are_added_to_the_section() {
    let mut t = FORTNITE_LF.to_string();
    for k in [
        "ResolutionSizeX",
        "ResolutionSizeY",
        "LastUserConfirmedResolutionSizeX",
        "LastUserConfirmedResolutionSizeY",
    ] {
        t = ini_remove(&t, FORTNITE_SECTION, k);
    }
    assert_eq!(read_resolution(&t, Game::Fortnite), None);
    let out = fortnite_edit(&t, &edit(2560, 1440, None)).unwrap();
    assert_eq!(read_resolution(&out, Game::Fortnite), Some((2560, 1440)));
    assert_eq!(
        ini_get(&out, FORTNITE_SECTION, "LastUserConfirmedResolutionSizeY"),
        Some("1440".to_string())
    );
    let (old, new) = line_diff(&t, &out);
    assert!(old.is_empty(), "{old:?}");
    assert_eq!(new.len(), 4, "{new:?}");
    assert!(line_index(&out, "ResolutionSizeY=1440") < line_index(&out, "[RayTracing]"));
}

#[test]
fn fortnite_missing_game_section_is_created() {
    let out = fortnite_edit("[Other]\nx=1\n", &edit(1920, 1080, Some(2))).unwrap();
    assert!(out.starts_with("[Other]\nx=1\n"));
    assert_eq!(read_resolution(&out, Game::Fortnite), Some((1920, 1080)));
}

#[test]
fn fortnite_none_mode_leaves_mode_keys_untouched() {
    let out = fortnite_edit(FORTNITE_LF, &edit(1920, 1080, None)).unwrap();
    for k in ["PreferredFullscreenMode", "LastConfirmedFullscreenMode"] {
        assert_eq!(
            ini_get(&out, FORTNITE_SECTION, k),
            ini_get(FORTNITE_LF, FORTNITE_SECTION, k),
            "{k}"
        );
    }
    assert_eq!(ini_get(&out, FORTNITE_SECTION, "FullscreenMode"), None);
    let (old, new) = line_diff(FORTNITE_LF, &out);
    assert_eq!(old.len(), 4);
    assert_eq!(new.len(), 4);
}

#[test]
fn fortnite_edit_is_idempotent_and_keeps_lf() {
    let e = edit(1920, 1080, Some(0));
    let once = fortnite_edit(FORTNITE_LF, &e).unwrap();
    let twice = fortnite_edit(&once, &e).unwrap();
    assert_eq!(once, twice);
    assert!(!once.contains('\r'));
    assert!(once.starts_with(";METADATA="));
    assert!(once.contains("; a hand-written note that must survive\n"));
    assert!(once.contains(";ResolutionSizeY=1\n"));
}

#[test]
fn fortnite_edit_to_same_values_changes_nothing() {
    let out = fortnite_edit(FORTNITE_LF, &edit(1280, 720, Some(1))).unwrap();
    let (old, new) = line_diff(FORTNITE_LF, &out);
    assert!(old.is_empty());
    assert_eq!(new, vec!["FullscreenMode=1".to_string()]);
}

// ---------------------------------------------------------------- valorant

#[test]
fn valorant_edit_touches_only_the_named_keys() {
    let out = valorant_edit(VALORANT_CRLF, &edit(1920, 1080, Some(0)), false).unwrap();
    let (old, new) = line_diff(VALORANT_CRLF, &out);
    assert_eq!(
        old,
        sorted(&[
            "bShouldLetterbox=True",
            "bLastConfirmedShouldLetterbox=True",
            "ResolutionSizeX=1280",
            "ResolutionSizeY=1024",
            "LastUserConfirmedResolutionSizeX=1280",
            "LastUserConfirmedResolutionSizeY=1024",
            "LastConfirmedFullscreenMode=2",
            "PreferredFullscreenMode=2",
            "FullscreenMode=2",
        ])
    );
    assert_eq!(
        new,
        sorted(&[
            "bShouldLetterbox=False",
            "bLastConfirmedShouldLetterbox=False",
            "ResolutionSizeX=1920",
            "ResolutionSizeY=1080",
            "LastUserConfirmedResolutionSizeX=1920",
            "LastUserConfirmedResolutionSizeY=1080",
            "LastConfirmedFullscreenMode=0",
            "PreferredFullscreenMode=0",
            "FullscreenMode=0",
        ])
    );
}

#[test]
fn valorant_edit_ignores_the_same_key_in_other_sections() {
    let out = valorant_edit(VALORANT_CRLF, &edit(1920, 1080, None), true).unwrap();
    assert_eq!(
        ini_get(&out, "/Script/Engine.GameUserSettings", "ResolutionSizeY"),
        Some("480".to_string())
    );
    assert_eq!(read_resolution(&out, Game::Valorant), Some((1920, 1080)));
}

#[test]
fn valorant_letterbox_toggles_both_keys() {
    let on = valorant_edit(VALORANT_BOM, &edit(1024, 768, None), true).unwrap();
    for k in ["bShouldLetterbox", "bLastConfirmedShouldLetterbox"] {
        assert_eq!(
            ini_get(&on, VALORANT_SECTION, k),
            Some("True".to_string()),
            "{k}"
        );
    }
    let off = valorant_edit(&on, &edit(1024, 768, None), false).unwrap();
    for k in ["bShouldLetterbox", "bLastConfirmedShouldLetterbox"] {
        assert_eq!(
            ini_get(&off, VALORANT_SECTION, k),
            Some("False".to_string()),
            "{k}"
        );
    }
    // Only the two letterbox lines differ between on and off.
    let (a, b) = line_diff(&on, &off);
    assert_eq!(
        a,
        sorted(&[
            "bShouldLetterbox=True",
            "bLastConfirmedShouldLetterbox=True"
        ])
    );
    assert_eq!(
        b,
        sorted(&[
            "bShouldLetterbox=False",
            "bLastConfirmedShouldLetterbox=False"
        ])
    );
}

#[test]
fn valorant_none_mode_leaves_mode_keys_untouched() {
    let out = valorant_edit(VALORANT_CRLF, &edit(1920, 1080, None), true).unwrap();
    for k in [
        "PreferredFullscreenMode",
        "LastConfirmedFullscreenMode",
        "FullscreenMode",
    ] {
        assert_eq!(
            ini_get(&out, VALORANT_SECTION, k),
            ini_get(VALORANT_CRLF, VALORANT_SECTION, k),
            "{k}"
        );
    }
}

#[test]
fn valorant_missing_keys_are_added_inside_its_section() {
    // The BOM fixture has no mode keys: they must land before [ScalabilityGroups].
    let out = valorant_edit(VALORANT_BOM, &edit(1920, 1080, Some(1)), false).unwrap();
    for k in [
        "PreferredFullscreenMode",
        "LastConfirmedFullscreenMode",
        "FullscreenMode",
    ] {
        assert_eq!(
            ini_get(&out, VALORANT_SECTION, k),
            Some("1".to_string()),
            "{k}"
        );
        assert_eq!(ini_get(&out, "ScalabilityGroups", k), None, "{k}");
    }
    assert!(line_index(&out, "FullscreenMode=1") < line_index(&out, "[ScalabilityGroups]"));
}

#[test]
fn valorant_crlf_is_preserved_and_edit_is_idempotent() {
    let e = edit(1920, 1080, Some(0));
    let once = valorant_edit(VALORANT_CRLF, &e, false).unwrap();
    let twice = valorant_edit(&once, &e, false).unwrap();
    assert_eq!(once, twice);
    assert_eq!(once.matches('\n').count(), once.matches("\r\n").count());
    // Added keys use CRLF too.
    let mut t = VALORANT_CRLF.to_string();
    t = ini_remove(&t, VALORANT_SECTION, "FullscreenMode");
    let added = valorant_edit(&t, &e, false).unwrap();
    assert_eq!(added.matches('\n').count(), added.matches("\r\n").count());
    assert!(added.contains("FullscreenMode=0\r\n"));
}

#[test]
fn valorant_bom_is_preserved_exactly_once() {
    let e = edit(1920, 1080, Some(2));
    let once = valorant_edit(VALORANT_BOM, &e, true).unwrap();
    assert!(once.starts_with(BOM));
    assert_eq!(once.matches(BOM).count(), 1);
    assert!(!once.contains('\r'));
    assert_eq!(once, valorant_edit(&once, &e, true).unwrap());
    assert_eq!(read_resolution(&once, Game::Valorant), Some((1920, 1080)));
}

// -------------------------------------------------------- read_resolution

#[test]
fn read_resolution_reads_each_games_section() {
    assert_eq!(
        read_resolution(FORTNITE_LF, Game::Fortnite),
        Some((1280, 720))
    );
    assert_eq!(
        read_resolution(VALORANT_CRLF, Game::Valorant),
        Some((1280, 1024))
    );
    assert_eq!(
        read_resolution(VALORANT_BOM, Game::Valorant),
        Some((1024, 768))
    );
}

#[test]
fn read_resolution_is_none_for_wrong_game_missing_or_garbage() {
    assert_eq!(read_resolution(FORTNITE_LF, Game::Valorant), None);
    assert_eq!(read_resolution(VALORANT_CRLF, Game::Fortnite), None);
    assert_eq!(read_resolution("", Game::Fortnite), None);
    let half = format!("[{FORTNITE_SECTION}]\nResolutionSizeX=1920\n");
    assert_eq!(read_resolution(&half, Game::Fortnite), None);
    let junk = format!("[{FORTNITE_SECTION}]\nResolutionSizeX=abc\nResolutionSizeY=1080\n");
    assert_eq!(read_resolution(&junk, Game::Fortnite), None);
    let neg = format!("[{FORTNITE_SECTION}]\nResolutionSizeX=-5\nResolutionSizeY=1080\n");
    assert_eq!(read_resolution(&neg, Game::Fortnite), None);
}

// -------------------------------------------------------- write_when_closed

#[test]
fn game_running_writes_nothing() {
    let d = TempDir::new();
    let f = d.file();
    fs::write(&f, "[a]\nx=1\n").unwrap();
    let mtime = fs::metadata(&f).unwrap().modified().unwrap();
    assert_eq!(
        write_when_closed(&f, "[a]\nx=2\n", true),
        Err(GameCfgError::GameRunning)
    );
    assert_eq!(fs::read(&f).unwrap(), b"[a]\nx=1\n");
    assert_eq!(fs::metadata(&f).unwrap().modified().unwrap(), mtime);
    assert_eq!(dir_names(d.path()), vec!["GameUserSettings.ini"]);
}

#[test]
fn game_running_does_not_create_a_missing_file() {
    let d = TempDir::new();
    assert_eq!(
        write_when_closed(&d.file(), "x", true),
        Err(GameCfgError::GameRunning)
    );
    assert!(dir_names(d.path()).is_empty());
}

#[test]
fn read_only_file_is_refused_and_flag_kept() {
    let d = TempDir::new();
    let f = d.file();
    fs::write(&f, "[a]\nx=1\n").unwrap();
    set_readonly(&f, true);
    assert_eq!(
        write_when_closed(&f, "[a]\nx=2\n", false),
        Err(GameCfgError::ReadOnly(f.clone()))
    );
    assert_eq!(fs::read(&f).unwrap(), b"[a]\nx=1\n");
    assert!(fs::metadata(&f).unwrap().permissions().readonly());
    assert_eq!(dir_names(d.path()), vec!["GameUserSettings.ini"]);
}

#[test]
fn backup_is_created_once_and_never_overwritten() {
    let d = TempDir::new();
    let f = d.file();
    fs::write(&f, "ORIGINAL\r\n").unwrap();
    write_when_closed(&f, "FIRST\r\n", false).unwrap();
    assert_eq!(fs::read(bak(&f)).unwrap(), b"ORIGINAL\r\n");
    assert_eq!(fs::read(&f).unwrap(), b"FIRST\r\n");
    write_when_closed(&f, "SECOND\r\n", false).unwrap();
    assert_eq!(fs::read(bak(&f)).unwrap(), b"ORIGINAL\r\n");
    assert_eq!(fs::read(&f).unwrap(), b"SECOND\r\n");
}

#[test]
fn existing_backup_from_elsewhere_is_left_alone() {
    let d = TempDir::new();
    let f = d.file();
    fs::write(&f, "CURRENT").unwrap();
    fs::write(bak(&f), "OLDER").unwrap();
    write_when_closed(&f, "NEW", false).unwrap();
    assert_eq!(fs::read(bak(&f)).unwrap(), b"OLDER");
}

#[test]
fn pre_existing_predictable_temp_names_are_neither_followed_nor_truncated() {
    let d = TempDir::new();
    let f = d.file();
    fs::write(&f, "ORIGINAL").unwrap();
    fs::write(sibling_of(&f, ".p0und.tmp"), "half a write").unwrap();
    fs::write(sibling_of(&f, ".p0und.bak.tmp"), "half a backup").unwrap();
    write_when_closed(&f, "NEW", false).unwrap();
    assert_eq!(fs::read(&f).unwrap(), b"NEW");
    assert_eq!(fs::read(bak(&f)).unwrap(), b"ORIGINAL");
    // Planted names are left exactly as they were (create_new, unique names).
    assert_eq!(
        fs::read(sibling_of(&f, ".p0und.tmp")).unwrap(),
        b"half a write"
    );
    assert_eq!(
        fs::read(sibling_of(&f, ".p0und.bak.tmp")).unwrap(),
        b"half a backup"
    );
    assert_eq!(dir_names(d.path()).len(), 4);
}

#[test]
fn failed_backup_aborts_the_write() {
    let d = TempDir::new();
    let f = d.file();
    fs::write(&f, "ORIGINAL").unwrap();
    // A directory where the backup should go: it can be neither kept nor made.
    fs::create_dir(bak(&f)).unwrap();
    let r = write_when_closed(&f, "NEW", false);
    assert!(matches!(r, Err(GameCfgError::Io(_))), "{r:?}");
    assert_eq!(fs::read(&f).unwrap(), b"ORIGINAL");
    assert!(bak(&f).is_dir());
    assert_eq!(
        dir_names(d.path()),
        vec!["GameUserSettings.ini", "GameUserSettings.ini.p0und.bak"]
    );
}

#[test]
fn unchanged_text_is_a_noop_without_backup() {
    let d = TempDir::new();
    let f = d.file();
    fs::write(&f, "[a]\nx=1\n").unwrap();
    let mtime = fs::metadata(&f).unwrap().modified().unwrap();
    write_when_closed(&f, "[a]\nx=1\n", false).unwrap();
    assert_eq!(dir_names(d.path()), vec!["GameUserSettings.ini"]);
    assert_eq!(fs::metadata(&f).unwrap().modified().unwrap(), mtime);
}

#[test]
fn missing_file_is_created_without_backup() {
    let d = TempDir::new();
    let f = d.file();
    write_when_closed(&f, "[a]\nx=1\n", false).unwrap();
    assert_eq!(fs::read(&f).unwrap(), b"[a]\nx=1\n");
    assert_eq!(dir_names(d.path()), vec!["GameUserSettings.ini"]);
}

#[test]
fn successful_write_leaves_no_temp_files() {
    let d = TempDir::new();
    let f = d.file();
    fs::write(&f, "A").unwrap();
    write_when_closed(&f, "B", false).unwrap();
    assert_eq!(
        dir_names(d.path()),
        vec!["GameUserSettings.ini", "GameUserSettings.ini.p0und.bak"]
    );
}

#[test]
fn failed_write_to_a_directory_target_leaves_no_temp_files() {
    let d = TempDir::new();
    let f = d.file();
    fs::create_dir(&f).unwrap();
    let r = write_when_closed(&f, "B", false);
    assert!(matches!(r, Err(GameCfgError::Io(_))), "{r:?}");
    assert_eq!(dir_names(d.path()), vec!["GameUserSettings.ini"]);
    assert!(f.is_dir());
}

// ----------------------------------------------------------- edit_and_write

#[test]
fn edit_and_write_reports_changes_and_backup() {
    let d = TempDir::new();
    let f = d.file();
    fs::write(&f, FORTNITE_LF).unwrap();
    let e = edit(1920, 1080, Some(0));

    let r1 = edit_and_write(&f, Game::Fortnite, &e, false, false).unwrap();
    assert!(r1.changed);
    assert!(r1.backup_created);
    assert_eq!(r1.before, Some((1280, 720)));
    assert_eq!(r1.after, (1920, 1080));
    assert_eq!(fs::read_to_string(bak(&f)).unwrap(), FORTNITE_LF);
    let written = fs::read_to_string(&f).unwrap();
    assert_eq!(written, fortnite_edit(FORTNITE_LF, &e).unwrap());

    // Same edit again: nothing to do, no new backup.
    let r2 = edit_and_write(&f, Game::Fortnite, &e, false, false).unwrap();
    assert!(!r2.changed);
    assert!(!r2.backup_created);
    assert_eq!(r2.before, Some((1920, 1080)));
    assert_eq!(r2.after, (1920, 1080));

    // A different edit changes the file but keeps the first backup.
    let r3 = edit_and_write(&f, Game::Fortnite, &edit(1280, 720, None), false, false).unwrap();
    assert!(r3.changed);
    assert!(!r3.backup_created);
    assert_eq!(r3.before, Some((1920, 1080)));
    assert_eq!(fs::read_to_string(bak(&f)).unwrap(), FORTNITE_LF);
}

#[test]
fn edit_and_write_valorant_uses_the_letterbox_flag() {
    let d = TempDir::new();
    let f = d.file();
    fs::write(&f, VALORANT_CRLF).unwrap();
    let r = edit_and_write(&f, Game::Valorant, &edit(1920, 1080, None), false, false).unwrap();
    assert!(r.changed && r.backup_created);
    let t = fs::read_to_string(&f).unwrap();
    assert_eq!(
        ini_get(&t, VALORANT_SECTION, "bShouldLetterbox"),
        Some("False".to_string())
    );
    assert_eq!(read_resolution(&t, Game::Valorant), Some((1920, 1080)));
}

#[test]
fn edit_and_write_while_game_runs_changes_nothing() {
    let d = TempDir::new();
    let f = d.file();
    fs::write(&f, VALORANT_CRLF).unwrap();
    let r = edit_and_write(&f, Game::Valorant, &edit(1920, 1080, None), true, true);
    assert_eq!(r, Err(GameCfgError::GameRunning));
    assert_eq!(fs::read_to_string(&f).unwrap(), VALORANT_CRLF);
    assert_eq!(dir_names(d.path()), vec!["GameUserSettings.ini"]);
}

#[test]
fn edit_and_write_rejects_non_utf8_without_touching_the_file() {
    let d = TempDir::new();
    let f = d.file();
    let bytes: &[u8] = b"\xff\xfe[\x00a\x00]\x00";
    fs::write(&f, bytes).unwrap();
    let r = edit_and_write(&f, Game::Fortnite, &edit(1920, 1080, None), false, false);
    assert_eq!(r, Err(GameCfgError::NotUtf8(f.clone())));
    assert_eq!(fs::read(&f).unwrap(), bytes);
    assert_eq!(dir_names(d.path()), vec!["GameUserSettings.ini"]);
}

#[test]
fn edit_and_write_rejects_invalid_edit_before_any_io() {
    let d = TempDir::new();
    let f = d.file();
    fs::write(&f, FORTNITE_LF).unwrap();
    let r = edit_and_write(&f, Game::Fortnite, &edit(5, 5, None), false, false);
    assert!(matches!(r, Err(GameCfgError::InvalidEdit(_))));
    assert_eq!(fs::read_to_string(&f).unwrap(), FORTNITE_LF);
    assert_eq!(dir_names(d.path()), vec!["GameUserSettings.ini"]);
}

#[test]
fn edit_and_write_on_a_missing_file_is_an_io_error_and_creates_nothing() {
    let d = TempDir::new();
    let r = edit_and_write(
        &d.file(),
        Game::Fortnite,
        &edit(1920, 1080, None),
        false,
        false,
    );
    assert!(matches!(r, Err(GameCfgError::Io(_))), "{r:?}");
    assert!(dir_names(d.path()).is_empty());
}

#[test]
fn edit_and_write_read_only_file_is_refused() {
    let d = TempDir::new();
    let f = d.file();
    fs::write(&f, FORTNITE_LF).unwrap();
    set_readonly(&f, true);
    let r = edit_and_write(&f, Game::Fortnite, &edit(1920, 1080, None), false, false);
    assert_eq!(r, Err(GameCfgError::ReadOnly(f.clone())));
    assert_eq!(fs::read_to_string(&f).unwrap(), FORTNITE_LF);
    assert_eq!(dir_names(d.path()), vec!["GameUserSettings.ini"]);
}

// ------------------------------------------------------------- restore

const NOW: &str = "[S]\nResX=2560\nResY=1440\nExtra=1\n";
const OLD: &str = "[S]\nResX=1920\nResY=1080\nGone=7\n";

fn with_backup(d: &TempDir, current: &str, backup: &[u8]) -> PathBuf {
    let f = d.file();
    fs::write(&f, current).unwrap();
    fs::write(p0und_core::gamecfg::backup_path(&f), backup).unwrap();
    f
}

#[test]
fn diff_keys_names_changed_added_and_removed_keys() {
    let d = p0und_core::gamecfg::diff_keys(NOW, OLD);
    let lines: Vec<String> = d.iter().map(|k| k.describe()).collect();
    assert_eq!(
        lines,
        vec![
            "[S] ResX: now \"2560\" -> backup \"1920\"",
            "[S] ResY: now \"1440\" -> backup \"1080\"",
            "[S] Extra: now \"1\" -> backup (not present)",
            "[S] Gone: now (not present) -> backup \"7\"",
        ]
    );
    assert!(p0und_core::gamecfg::diff_keys(OLD, OLD).is_empty());
}

#[test]
fn restore_puts_the_backup_back_and_keeps_it() {
    let d = TempDir::new();
    let f = with_backup(&d, NOW, OLD.as_bytes());
    let plan = p0und_core::gamecfg::plan_restore(&f, false).unwrap();
    assert_eq!(plan.len(), 4);
    assert_eq!(fs::read_to_string(&f).unwrap(), NOW, "plan writes nothing");
    let done = p0und_core::gamecfg::restore_backup(&f, false).unwrap();
    assert_eq!(done, plan);
    assert_eq!(fs::read_to_string(&f).unwrap(), OLD);
    assert_eq!(
        fs::read_to_string(p0und_core::gamecfg::backup_path(&f)).unwrap(),
        OLD
    );
    assert!(!dir_names(d.path()).iter().any(|n| n.ends_with(".tmp")));
    // Second time: identical, nothing to do.
    assert!(p0und_core::gamecfg::restore_backup(&f, false)
        .unwrap()
        .is_empty());
}

#[test]
fn restore_refuses_while_the_game_runs_without_a_backup_or_with_a_bad_one() {
    let d = TempDir::new();
    let f = with_backup(&d, NOW, OLD.as_bytes());
    assert_eq!(
        p0und_core::gamecfg::restore_backup(&f, true),
        Err(GameCfgError::GameRunning)
    );
    assert_eq!(fs::read_to_string(&f).unwrap(), NOW);

    let d2 = TempDir::new();
    let f2 = d2.file();
    fs::write(&f2, NOW).unwrap();
    assert!(matches!(
        p0und_core::gamecfg::restore_backup(&f2, false),
        Err(GameCfgError::NoBackup(_))
    ));

    let d3 = TempDir::new();
    let f3 = with_backup(&d3, NOW, &[0xff, 0xfe, 0x00, 0x80]);
    assert!(matches!(
        p0und_core::gamecfg::restore_backup(&f3, false),
        Err(GameCfgError::NotUtf8(_))
    ));
    assert_eq!(fs::read_to_string(&f3).unwrap(), NOW);
}
