//! Per-game setting presets: allow-list, freshness and the byte-preserving
//! edit. Every fixture is synthetic text built here (made-up values only).

use std::collections::HashSet;

use p0und_core::game::Game;
use p0und_core::gamecfg::FORTNITE_SECTION;
use p0und_core::ini::ini_get;
use p0und_core::presets::{
    all, allowed_keys, find, for_game, freshness, preset_edit, preset_with_value, Freshness,
    GamePreset, PresetError, PresetFile, VALUE_PLACEHOLDER,
};
use p0und_core::tweak::Evidence;

const BOM: char = '\u{feff}';
const D3D: &str = "D3DRHIPreference";
const SCALE: &str = "ScalabilityGroups";

/// A synthetic Fortnite `GameUserSettings.ini` shaped like the real one
/// (section names and key names as found on the dev PC; values made up).
fn fortnite_ini(eol: &str) -> String {
    [
        "[/Script/FortniteGame.FortGameUserSettings]",
        "bMotionBlur=False",
        "LatencyTweak2=0",
        "bUseVSync=False",
        "ResolutionSizeX=1920",
        "ResolutionSizeY=1080",
        "FrameRateLimit=120.000000",
        "",
        "[ScalabilityGroups]",
        "sg.ResolutionQuality=100",
        "sg.ViewDistanceQuality=1",
        "sg.ShadowQuality=0",
        "",
        "[D3DRHIPreference]",
        "PreferredRHI=dx11",
        "PreferredFeatureLevel=sm5",
        "",
        "[DriverCache]",
        "Note=made-up",
        "",
    ]
    .join(eol)
}

fn by_id(id: &str) -> GamePreset {
    find(id).unwrap_or_else(|| panic!("no preset {id}"))
}

/// Lines (terminators stripped) that differ between two texts, as a multiset
/// difference: (only in old, only in new).
fn line_diff(old: &str, new: &str) -> (Vec<String>, Vec<String>) {
    let norm = |t: &str| -> Vec<String> {
        t.split('\n')
            .map(|l| l.trim_end_matches('\r').to_string())
            .collect()
    };
    let mut n = norm(new);
    let mut only_old = Vec::new();
    for l in norm(old) {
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

// ---- freshness -------------------------------------------------------------

fn preset_with(verified: Option<&str>) -> GamePreset {
    let mut p = by_id("fortnite_reflex_on");
    p.verified_version = verified.map(str::to_string);
    p.verified_on = verified.map(|_| "2026-11-12".to_string());
    p
}

#[test]
fn unverified_preset_is_unverified_whatever_is_installed() {
    let p = preset_with(None);
    assert_eq!(freshness(&p, "43.00"), Freshness::Unverified);
    assert_eq!(freshness(&p, ""), Freshness::Unverified);
}

#[test]
fn different_installed_version_is_stale() {
    let p = preset_with(Some("++Fortnite+Release-43.00-CL-1-Windows"));
    assert_eq!(
        freshness(&p, "++Fortnite+Release-44.00-CL-2-Windows"),
        Freshness::Stale
    );
}

#[test]
fn same_installed_version_is_current() {
    let p = preset_with(Some("++Fortnite+Release-43.00-CL-1-Windows"));
    assert_eq!(
        freshness(&p, "++Fortnite+Release-43.00-CL-1-Windows"),
        Freshness::Current
    );
}

#[test]
fn freshness_compares_trimmed_and_case_insensitively() {
    let p = preset_with(Some("Release-13.09"));
    let table: [(&str, Freshness); 8] = [
        ("Release-13.09", Freshness::Current),
        ("  release-13.09  ", Freshness::Current),
        ("RELEASE-13.09\r\n", Freshness::Current),
        ("\trelease-13.09", Freshness::Current),
        ("release-13.1", Freshness::Stale),
        ("release-13.09-shipping", Freshness::Stale),
        ("", Freshness::Unverified),
        ("   \t", Freshness::Unverified),
    ];
    for (installed, want) in table {
        assert_eq!(freshness(&p, installed), want, "installed {installed:?}");
    }
}

#[test]
fn a_blank_verified_version_is_unverified() {
    let p = preset_with(Some("   "));
    assert_eq!(freshness(&p, "43.00"), Freshness::Unverified);
}

// ---- catalogue shape ---------------------------------------------------------

#[test]
fn every_preset_has_title_options_and_a_unique_id() {
    let presets = all();
    assert!(!presets.is_empty());
    let mut ids = HashSet::new();
    for p in &presets {
        assert!(!p.title.trim().is_empty(), "{}: empty title", p.id);
        assert!(!p.id.trim().is_empty());
        assert!(!p.options.is_empty(), "{}: no options", p.id);
        assert!(!p.section.trim().is_empty(), "{}: no section", p.id);
        assert!(ids.insert(p.id), "duplicate id {}", p.id);
        assert!(
            p.id.starts_with(p.game.id()),
            "{} should start with {}",
            p.id,
            p.game.id()
        );
    }
}

#[test]
fn for_game_partitions_all() {
    let total = all().len();
    let f = for_game(Game::Fortnite);
    let v = for_game(Game::Valorant);
    assert_eq!(f.len() + v.len(), total);
    assert!(f.iter().all(|p| p.game == Game::Fortnite));
    assert!(v.iter().all(|p| p.game == Game::Valorant));
}

#[test]
fn find_returns_the_preset_by_id() {
    assert_eq!(find("fortnite_dx12").map(|p| p.id), Some("fortnite_dx12"));
    assert_eq!(find("nope"), None);
    assert_eq!(find(""), None);
}

#[test]
fn the_measured_fortnite_alternatives_exist() {
    for id in [
        "fortnite_performance_mode",
        "fortnite_dx12",
        "fortnite_reflex_on",
        "fortnite_reflex_on_boost",
        "fortnite_frame_cap",
        "fortnite_view_distance",
    ] {
        assert_eq!(by_id(id).game, Game::Fortnite, "{id}");
    }
}

#[test]
fn no_preset_is_folklore_and_all_target_the_game_user_settings_file() {
    for p in all() {
        assert_ne!(p.evidence, Evidence::Folklore, "{}", p.id);
        assert_eq!(p.file, PresetFile::GameUserSettings, "{}", p.id);
    }
}

#[test]
fn reflex_presets_are_plausible_and_carry_a_note() {
    let reflex: Vec<GamePreset> = all()
        .into_iter()
        .filter(|p| p.id.contains("reflex"))
        .collect();
    assert!(reflex.len() >= 2);
    for p in reflex {
        assert_eq!(p.evidence, Evidence::Plausible, "{}", p.id);
        assert!(!p.note.trim().is_empty(), "{}: empty note", p.id);
        assert!(
            p.note.to_lowercase().contains("disagree"),
            "{}: note should say sources disagree: {}",
            p.id,
            p.note
        );
    }
}

/// Valorant's Reflex, raw input buffer, multithreaded rendering and frame-cap
/// options were researched on the dev PC and none of them has a key in the
/// local `GameUserSettings.ini` or `RiotUserSettings.ini` (the only candidate,
/// `FrameRateLimit`, is not confirmed to be what the menu writes). They are
/// dropped on purpose; adding one needs a key found in the files again.
#[test]
fn valorant_has_no_presets_because_no_menu_key_was_confirmed() {
    assert!(for_game(Game::Valorant).is_empty());
    assert!(allowed_keys(Game::Valorant).is_empty());
}

#[test]
fn verified_presets_record_a_version_and_a_date_together() {
    for p in all() {
        assert_eq!(
            p.verified_version.is_some(),
            p.verified_on.is_some(),
            "{}",
            p.id
        );
        if let Some(d) = &p.verified_on {
            let b = d.as_bytes();
            assert!(
                b.len() == 10 && b[4] == b'-' && b[7] == b'-',
                "{}: date {d:?} is not YYYY-MM-DD",
                p.id
            );
        }
        if let Some(v) = &p.verified_version {
            assert!(!v.trim().is_empty(), "{}", p.id);
        }
    }
}

// ---- allow-list ----------------------------------------------------------------

#[test]
fn no_preset_key_is_outside_the_allowed_keys() {
    for game in [Game::Fortnite, Game::Valorant] {
        let allowed = allowed_keys(game);
        for p in for_game(game) {
            for (k, _) in &p.options {
                assert!(allowed.contains(&k.as_str()), "{}: key {k}", p.id);
            }
        }
    }
}

/// The allow-list is pinned. Each key was found in the dev PC's real
/// `GameUserSettings.ini` (Fortnite build 43.00, read-only inspection on
/// 2026-11-12):
///
/// - `PreferredFeatureLevel` in `[D3DRHIPreference]`: `es31` there matches the
///   game log line "RHI D3D12 with Feature Level ES3_1" (Performance mode).
///   `PreferredRHI` sits beside it but the log says it is ignored
///   ("Ignoring PreferredRHI dx11, which is not used"), so it is NOT allowed.
/// - `LatencyTweak2` in the Fortnite section: `2` matches the log line
///   "Reflex Low Latency mode: On+Boost".
/// - `FrameRateLimit` in the Fortnite section (menu: Frame Rate Limit).
/// - `sg.ViewDistanceQuality` in `[ScalabilityGroups]` (menu: View Distance).
#[test]
fn allowed_keys_are_pinned() {
    assert_eq!(
        allowed_keys(Game::Fortnite),
        &[
            "PreferredFeatureLevel",
            "LatencyTweak2",
            "FrameRateLimit",
            "sg.ViewDistanceQuality",
        ]
    );
}

#[test]
fn every_option_lives_in_the_section_its_key_belongs_to() {
    for p in all() {
        for (k, _) in &p.options {
            let want = match k.as_str() {
                "PreferredFeatureLevel" => D3D,
                "sg.ViewDistanceQuality" => SCALE,
                _ => FORTNITE_SECTION,
            };
            assert_eq!(p.section, want, "{} / {k}", p.id);
        }
    }
}

// ---- preset_edit -----------------------------------------------------------------

#[test]
fn edit_changes_only_the_named_keys_lf() {
    let t = fortnite_ini("\n");
    let out = preset_edit(&t, &by_id("fortnite_reflex_on_boost")).unwrap();
    let (old, new) = line_diff(&t, &out);
    assert_eq!(old, vec!["LatencyTweak2=0"]);
    assert_eq!(new, vec!["LatencyTweak2=2"]);
    assert_eq!(
        ini_get(&out, FORTNITE_SECTION, "LatencyTweak2").as_deref(),
        Some("2")
    );
}

#[test]
fn edit_changes_only_the_named_keys_crlf() {
    let t = fortnite_ini("\r\n");
    let out = preset_edit(&t, &by_id("fortnite_performance_mode")).unwrap();
    let (old, new) = line_diff(&t, &out);
    assert_eq!(old, vec!["PreferredFeatureLevel=sm5"]);
    assert_eq!(new, vec!["PreferredFeatureLevel=es31"]);
    // Line endings stay CRLF everywhere.
    assert_eq!(out.matches('\n').count(), out.matches("\r\n").count());
    assert_eq!(out.len(), t.len() + 1); // "sm5" -> "es31"
}

#[test]
fn edit_keeps_a_bom_and_untouched_bytes() {
    let t = format!("{BOM}{}", fortnite_ini("\n"));
    let out = preset_edit(&t, &by_id("fortnite_dx12")).unwrap();
    assert!(out.starts_with(BOM));
    let (old, new) = line_diff(&t, &out);
    assert_eq!(old, vec!["PreferredFeatureLevel=sm5"]);
    assert_eq!(new, vec!["PreferredFeatureLevel=sm6"]);
}

#[test]
fn edit_is_idempotent() {
    for id in [
        "fortnite_dx12",
        "fortnite_performance_mode",
        "fortnite_reflex_on",
        "fortnite_reflex_on_boost",
    ] {
        for eol in ["\n", "\r\n"] {
            let t = fortnite_ini(eol);
            let once = preset_edit(&t, &by_id(id)).unwrap();
            let twice = preset_edit(&once, &by_id(id)).unwrap();
            assert_eq!(once, twice, "{id}");
        }
    }
    let cap = preset_with_value("fortnite_frame_cap", 144).unwrap();
    let t = fortnite_ini("\n");
    let once = preset_edit(&t, &cap).unwrap();
    assert_eq!(preset_edit(&once, &cap).unwrap(), once);
}

#[test]
fn edit_leaves_everything_else_alone_when_already_set() {
    let t = fortnite_ini("\n").replace("LatencyTweak2=0", "LatencyTweak2=2");
    assert_eq!(
        preset_edit(&t, &by_id("fortnite_reflex_on_boost")).unwrap(),
        t
    );
}

#[test]
fn edit_adds_a_missing_key_in_its_own_section() {
    let t = "[/Script/FortniteGame.FortGameUserSettings]\nbMotionBlur=False\n\n[ScalabilityGroups]\nsg.ShadowQuality=0\n\n[D3DRHIPreference]\nPreferredRHI=dx11\n\n[DriverCache]\nNote=made-up\n";
    let out = preset_edit(t, &by_id("fortnite_performance_mode")).unwrap();
    assert_eq!(
        out,
        "[/Script/FortniteGame.FortGameUserSettings]\nbMotionBlur=False\n\n[ScalabilityGroups]\nsg.ShadowQuality=0\n\n[D3DRHIPreference]\nPreferredRHI=dx11\nPreferredFeatureLevel=es31\n\n[DriverCache]\nNote=made-up\n"
    );
    let out = preset_edit(t, &by_id("fortnite_reflex_on")).unwrap();
    assert_eq!(
        ini_get(&out, FORTNITE_SECTION, "LatencyTweak2").as_deref(),
        Some("1")
    );
    assert_eq!(ini_get(&out, SCALE, "LatencyTweak2"), None);
    assert_eq!(ini_get(&out, D3D, "LatencyTweak2"), None);
}

#[test]
fn edit_creates_a_missing_section_at_the_end() {
    let t = "[/Script/FortniteGame.FortGameUserSettings]\r\nbMotionBlur=False\r\n";
    let out = preset_edit(t, &by_id("fortnite_dx12")).unwrap();
    assert_eq!(
        out,
        "[/Script/FortniteGame.FortGameUserSettings]\r\nbMotionBlur=False\r\n\r\n[D3DRHIPreference]\r\nPreferredFeatureLevel=sm6\r\n"
    );
}

#[test]
fn edit_never_touches_a_same_named_key_in_another_section() {
    let t = "[Other]\nFrameRateLimit=1\n[/Script/FortniteGame.FortGameUserSettings]\nFrameRateLimit=60.000000\n";
    let cap = preset_with_value("fortnite_frame_cap", 200).unwrap();
    let out = preset_edit(t, &cap).unwrap();
    assert_eq!(
        out,
        "[Other]\nFrameRateLimit=1\n[/Script/FortniteGame.FortGameUserSettings]\nFrameRateLimit=200.000000\n"
    );
}

#[test]
fn edit_refuses_a_key_outside_the_allow_list() {
    let mut p = by_id("fortnite_dx12");
    // `PreferredRHI` exists in the file but the game ignores it: not allowed.
    p.options = vec![("PreferredRHI".into(), "dx12".into())];
    assert!(matches!(
        preset_edit(&fortnite_ini("\n"), &p),
        Err(PresetError::KeyNotAllowed(k)) if k == "PreferredRHI"
    ));
    for bad in [
        "bUseVSync",
        "ResolutionSizeX",
        "SettingsId",
        "sg.ShadowQuality",
    ] {
        p.options = vec![(bad.into(), "1".into())];
        assert!(
            matches!(preset_edit("", &p), Err(PresetError::KeyNotAllowed(_))),
            "{bad}"
        );
    }
}

#[test]
fn a_refused_option_means_nothing_is_applied() {
    let mut p = by_id("fortnite_reflex_on");
    p.options.push(("bUseVSync".into(), "True".into()));
    assert!(preset_edit(&fortnite_ini("\n"), &p).is_err());
}

#[test]
fn edit_refuses_a_key_in_the_wrong_section() {
    let mut p = by_id("fortnite_reflex_on");
    p.section = D3D;
    assert!(matches!(
        preset_edit(&fortnite_ini("\n"), &p),
        Err(PresetError::WrongSection { .. })
    ));
}

#[test]
fn edit_refuses_values_that_could_inject_lines() {
    let mut p = by_id("fortnite_reflex_on");
    for bad in ["1\nbUseVSync=True", "1\r\n[X]", "a\0b"] {
        p.options = vec![("LatencyTweak2".into(), bad.into())];
        assert!(
            matches!(
                preset_edit(&fortnite_ini("\n"), &p),
                Err(PresetError::InvalidIni(_))
            ),
            "{bad:?}"
        );
    }
}

#[test]
fn edit_refuses_an_unresolved_placeholder() {
    let p = by_id("fortnite_frame_cap");
    assert!(p.options.iter().any(|(_, v)| v.contains(VALUE_PLACEHOLDER)));
    assert!(matches!(
        preset_edit(&fortnite_ini("\n"), &p),
        Err(PresetError::UnresolvedValue(_))
    ));
}

#[test]
fn edit_refuses_a_riot_user_settings_preset_it_was_not_built_for() {
    let mut p = by_id("fortnite_reflex_on");
    p.file = PresetFile::RiotUserSettings;
    assert!(matches!(
        preset_edit(&fortnite_ini("\n"), &p),
        Err(PresetError::WrongFile)
    ));
}

// ---- values (frame cap, view distance) ---------------------------------------

#[test]
fn frame_cap_bounds() {
    for ok in [0u32, 30, 31, 144, 240, 999, 1000] {
        let p = preset_with_value("fortnite_frame_cap", ok).unwrap_or_else(|e| panic!("{ok}: {e}"));
        assert!(p
            .options
            .iter()
            .all(|(_, v)| !v.contains(VALUE_PLACEHOLDER)));
    }
    for bad in [1u32, 29, 1001, 5000, u32::MAX] {
        assert!(
            matches!(
                preset_with_value("fortnite_frame_cap", bad),
                Err(PresetError::ValueOutOfRange { .. })
            ),
            "{bad}"
        );
    }
}

#[test]
fn frame_cap_is_written_in_the_games_own_format() {
    let p = preset_with_value("fortnite_frame_cap", 144).unwrap();
    assert_eq!(
        p.options,
        vec![("FrameRateLimit".into(), "144.000000".into())]
    );
    let off = preset_with_value("fortnite_frame_cap", 0).unwrap();
    assert_eq!(
        off.options,
        vec![("FrameRateLimit".into(), "0.000000".into())]
    );
    let out = preset_edit(&fortnite_ini("\n"), &p).unwrap();
    assert_eq!(
        ini_get(&out, FORTNITE_SECTION, "FrameRateLimit").as_deref(),
        Some("144.000000")
    );
}

#[test]
fn view_distance_bounds() {
    for ok in 0u32..=3 {
        let p = preset_with_value("fortnite_view_distance", ok).unwrap();
        let out = preset_edit(&fortnite_ini("\n"), &p).unwrap();
        assert_eq!(
            ini_get(&out, SCALE, "sg.ViewDistanceQuality"),
            Some(ok.to_string())
        );
    }
    for bad in [4u32, 10, u32::MAX] {
        assert!(matches!(
            preset_with_value("fortnite_view_distance", bad),
            Err(PresetError::ValueOutOfRange { .. })
        ));
    }
}

#[test]
fn a_value_for_a_preset_without_a_placeholder_is_refused() {
    assert!(matches!(
        preset_with_value("fortnite_dx12", 5),
        Err(PresetError::NoValueSlot(_))
    ));
    assert!(matches!(
        preset_with_value("nope", 5),
        Err(PresetError::UnknownPreset(_))
    ));
}

// ---- verified claims ---------------------------------------------------------------

#[test]
fn no_shipped_preset_claims_a_verified_version_yet() {
    // The app's own write path has never been exercised against a launched
    // game, so every preset ships Unverified. "Seen on build 43.00" lives in
    // the note text only.
    for p in all() {
        assert_eq!(p.verified_version, None, "{}", p.id);
        assert_eq!(p.verified_on, None, "{}", p.id);
        assert_eq!(
            freshness(&p, "++Fortnite+Release-43.00-CL-59596594-Windows"),
            Freshness::Unverified
        );
    }
}

#[test]
fn a_test_built_verified_preset_goes_current_then_stale() {
    let mut p = by_id("fortnite_performance_mode");
    p.verified_version = Some("++Fortnite+Release-43.00-CL-59596594-Windows".into());
    p.verified_on = Some("2026-11-12".into());
    assert_eq!(
        freshness(&p, "++fortnite+release-43.00-cl-59596594-windows"),
        Freshness::Current
    );
    assert_eq!(
        freshness(&p, "++Fortnite+Release-44.00-CL-60000000-Windows"),
        Freshness::Stale
    );
}

// ---- hand-built presets (bypassing the constructors) --------------------------

fn hand_built(key: &str, value: &str, section: &'static str) -> GamePreset {
    let mut p = by_id("fortnite_reflex_on");
    p.options = vec![(key.to_string(), value.to_string())];
    p.section = section;
    p
}

#[test]
fn edit_refuses_values_outside_each_keys_domain_and_writes_nothing() {
    let cases: [(&str, &'static str, &[&str]); 4] = [
        (
            "PreferredFeatureLevel",
            D3D,
            &["sm5", "ES31", "", "es31;x", "99999.0", " sm6"],
        ),
        (
            "LatencyTweak2",
            FORTNITE_SECTION,
            &["3", "999", "-1", "01", "x;y", "", "1.0"],
        ),
        (
            "FrameRateLimit",
            FORTNITE_SECTION,
            &[
                "1",
                "29",
                "1001",
                "99999.0",
                "144.5",
                "144.",
                ".5",
                "-30",
                "x;y",
                "",
                "1e3",
                "144.000001",
                "1000.000000 ",
                "0.1",
            ],
        ),
        (
            "sg.ViewDistanceQuality",
            SCALE,
            &["4", "99", "-1", "x;y", "", "2.0"],
        ),
    ];
    for (key, section, bad) in cases {
        for v in bad {
            let p = hand_built(key, v, section);
            let r = preset_edit(
                &fortnite_ini(
                    "
",
                ),
                &p,
            );
            assert!(
                matches!(r, Err(PresetError::InvalidValue { .. })),
                "{key}={v:?}: {r:?}"
            );
        }
    }
}

#[test]
fn edit_accepts_values_inside_each_keys_domain() {
    for (key, section, good) in [
        ("PreferredFeatureLevel", D3D, vec!["es31", "sm6"]),
        ("LatencyTweak2", FORTNITE_SECTION, vec!["0", "1", "2"]),
        (
            "FrameRateLimit",
            FORTNITE_SECTION,
            vec!["0", "30", "144", "1000", "0.000000", "144.000000", "1000.0"],
        ),
        ("sg.ViewDistanceQuality", SCALE, vec!["0", "1", "2", "3"]),
    ] {
        for v in good {
            let p = hand_built(key, v, section);
            assert!(
                preset_edit(
                    &fortnite_ini(
                        "
"
                    ),
                    &p
                )
                .is_ok(),
                "{key}={v}"
            );
        }
    }
}

#[test]
fn a_bad_value_among_good_options_applies_nothing() {
    let mut p = by_id("fortnite_reflex_on");
    p.options.push(("FrameRateLimit".into(), "99999.0".into()));
    assert!(matches!(
        preset_edit(
            &fortnite_ini(
                "
"
            ),
            &p
        ),
        Err(PresetError::InvalidValue { .. })
    ));
}

#[test]
fn a_preset_without_options_is_an_error() {
    let mut p = by_id("fortnite_reflex_on");
    p.options.clear();
    assert_eq!(
        preset_edit(
            &fortnite_ini(
                "
"
            ),
            &p
        ),
        Err(PresetError::Empty)
    );
    assert_eq!(preset_edit("", &p), Err(PresetError::Empty));
}
