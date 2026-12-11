//! Games page view-model tests. No window, no agent, no files: the page is
//! driven through `GamesVm` and the exact requests are compared.

use p0und_core::game::Game;
use p0und_core::ipc::{Request, Response};
use p0und_core::presets::{self, Freshness, GamePreset, PresetFile};
use p0und_core::stretch::{StretchChoice, StretchKind, PRESETS};
use p0und_core::tweak::Evidence;
use p0und_core::vibrance::VibranceSaved;

use p0und_ui::client::{ClientError, Reply};
use p0und_ui::pages::games::{
    BadgeKind, GamesVm, Interaction, LoadState, DEFAULT_PERCENT, PREVIEW_INTERVAL_MS,
};

fn drag(game: Game, percent: i32) -> Interaction {
    Interaction::VibranceDrag { game, percent }
}

fn release(game: Game, percent: i32) -> Interaction {
    Interaction::VibranceRelease { game, percent }
}

fn preview(percent: u8) -> Request {
    Request::PreviewVibrance { percent }
}

fn choose(game: Game, id: &str, kind: StretchKind) -> Interaction {
    Interaction::ChooseStretch {
        game,
        choice: StretchChoice::new(id, kind).expect("known preset"),
    }
}

fn preset_with_version(id: &'static str, verified: Option<&str>) -> GamePreset {
    GamePreset {
        game: Game::Fortnite,
        id,
        title: "Test preset",
        options: vec![("PreferredFeatureLevel".into(), "es31".into())],
        verified_version: verified.map(String::from),
        verified_on: verified.map(|_| "2026-11-01".to_string()),
        evidence: Evidence::Plausible,
        file: PresetFile::GameUserSettings,
        section: "D3DRHIPreference",
        note: "",
    }
}

// ------------------------------------------------------------ vibrance

#[test]
fn dragging_emits_previews_then_exactly_one_set_on_release() {
    let mut vm = GamesVm::new();
    let mut sent = Vec::new();
    // Frames 60 ms apart so none is throttled.
    for (i, p) in [55, 60, 65, 70].into_iter().enumerate() {
        sent.extend(vm.requests_for(drag(Game::Fortnite, p), 1_000 + 60 * i as u64));
    }
    sent.extend(vm.requests_for(release(Game::Fortnite, 70), 1_300));
    assert_eq!(
        sent,
        vec![
            preview(55),
            preview(60),
            preview(65),
            preview(70),
            Request::SetVibrance {
                game: Game::Fortnite,
                percent: 70
            },
        ]
    );
    let sets = sent
        .iter()
        .filter(|r| matches!(r, Request::SetVibrance { .. }))
        .count();
    assert_eq!(sets, 1);
}

#[test]
fn previews_are_throttled_to_one_per_50_ms_of_vm_time() {
    let mut vm = GamesVm::new();
    assert_eq!(PREVIEW_INTERVAL_MS, 50);
    assert_eq!(
        vm.requests_for(drag(Game::Fortnite, 51), 1_000),
        vec![preview(51)]
    );
    // Inside the window: nothing goes out yet.
    assert!(vm.requests_for(drag(Game::Fortnite, 52), 1_010).is_empty());
    assert!(vm.requests_for(drag(Game::Fortnite, 53), 1_049).is_empty());
    // At the 50 ms mark the LATEST value goes out (the rest are coalesced).
    assert_eq!(
        vm.requests_for(drag(Game::Fortnite, 54), 1_050),
        vec![preview(54)]
    );
}

#[test]
fn tick_flushes_the_coalesced_preview_once_the_window_has_passed() {
    let mut vm = GamesVm::new();
    assert_eq!(
        vm.requests_for(drag(Game::Valorant, 40), 0),
        vec![preview(40)]
    );
    assert!(vm.requests_for(drag(Game::Valorant, 41), 10).is_empty());
    assert!(vm.requests_for(drag(Game::Valorant, 42), 20).is_empty());
    assert!(vm.tick(30).is_empty(), "still inside the window");
    assert_eq!(vm.tick(50), vec![preview(42)]);
    assert!(vm.tick(200).is_empty(), "nothing pending any more");
}

#[test]
fn release_sends_one_set_and_drops_the_pending_preview() {
    let mut vm = GamesVm::new();
    assert_eq!(
        vm.requests_for(drag(Game::Fortnite, 60), 0),
        vec![preview(60)]
    );
    assert!(vm.requests_for(drag(Game::Fortnite, 65), 5).is_empty());
    let sent = vm.requests_for(release(Game::Fortnite, 65), 8);
    assert_eq!(
        sent,
        vec![Request::SetVibrance {
            game: Game::Fortnite,
            percent: 65
        }]
    );
    assert!(
        vm.tick(500).is_empty(),
        "no stale preview after the release"
    );
}

#[test]
fn percent_is_clamped_to_0_to_100() {
    let mut vm = GamesVm::new();
    assert_eq!(
        vm.requests_for(drag(Game::Fortnite, 250), 0),
        vec![preview(100)]
    );
    assert_eq!(
        vm.requests_for(drag(Game::Fortnite, -30), 100),
        vec![preview(0)]
    );
    assert_eq!(
        vm.requests_for(release(Game::Fortnite, 1_000), 200),
        vec![Request::SetVibrance {
            game: Game::Fortnite,
            percent: 100
        }]
    );
    assert_eq!(vm.section(Game::Fortnite).vibrance_percent, 100);
    assert_eq!(
        vm.requests_for(release(Game::Fortnite, -5), 300),
        vec![Request::SetVibrance {
            game: Game::Fortnite,
            percent: 0
        }]
    );
}

#[test]
fn fifty_is_labelled_default() {
    let vm = GamesVm::new();
    assert_eq!(DEFAULT_PERCENT, 50);
    assert_eq!(vm.section(Game::Fortnite).vibrance_percent, 50);
    assert!(vm
        .section(Game::Fortnite)
        .vibrance_label
        .contains("default"));
    let mut vm = vm;
    vm.requests_for(drag(Game::Fortnite, 51), 0);
    assert!(!vm
        .section(Game::Fortnite)
        .vibrance_label
        .contains("default"));
    assert!(vm.section(Game::Fortnite).vibrance_label.contains("51"));
}

#[test]
fn games_have_independent_sliders_and_throttles() {
    let mut vm = GamesVm::new();
    assert_eq!(
        vm.requests_for(drag(Game::Fortnite, 60), 0),
        vec![preview(60)]
    );
    // A different game is not throttled by Fortnite's last preview.
    assert_eq!(
        vm.requests_for(drag(Game::Valorant, 30), 1),
        vec![preview(30)]
    );
    assert_eq!(vm.section(Game::Fortnite).vibrance_percent, 60);
    assert_eq!(vm.section(Game::Valorant).vibrance_percent, 30);
}

#[test]
fn saved_values_set_the_sliders() {
    let mut vm = GamesVm::new();
    vm.set_saved(VibranceSaved {
        fortnite: Some(65),
        valorant: None,
        desktop_percent: Some(50),
        added: Default::default(),
    });
    assert_eq!(vm.section(Game::Fortnite).vibrance_percent, 65);
    assert_eq!(vm.section(Game::Valorant).vibrance_percent, 50);
}

// ------------------------------------------------------------ stretch

#[test]
fn stretch_options_are_every_preset_in_both_kinds() {
    let vm = GamesVm::new();
    for game in [Game::Fortnite, Game::Valorant] {
        let opts = &vm.section(game).stretch_options;
        assert_eq!(opts.len(), PRESETS.len() * 2);
        for p in PRESETS {
            for kind in [StretchKind::Stretched, StretchKind::BlackBars] {
                assert!(opts
                    .iter()
                    .any(|o| o.choice.preset == p && o.choice.kind == kind));
            }
        }
    }
}

#[test]
fn choosing_a_fortnite_stretch_emits_apply_stretch_with_the_wire_id() {
    let mut vm = GamesVm::new();
    let sent = vm.requests_for(
        choose(Game::Fortnite, "1440x1080", StretchKind::Stretched),
        0,
    );
    assert_eq!(
        sent,
        vec![Request::ApplyStretch {
            game: Game::Fortnite,
            preset: "1440x1080-stretched".to_string()
        }]
    );
    let sent = vm.requests_for(
        choose(Game::Fortnite, "1280x960", StretchKind::BlackBars),
        1,
    );
    assert_eq!(
        sent,
        vec![Request::ApplyStretch {
            game: Game::Fortnite,
            preset: "1280x960-blackbars".to_string()
        }]
    );
    // What goes out is always acceptable to the agent.
    for r in &sent {
        assert_eq!(r.validate(), Ok(()));
    }
}

#[test]
fn choosing_a_valorant_stretch_never_emits_anything_but_apply_stretch() {
    let mut vm = GamesVm::new();
    for p in PRESETS {
        for kind in [StretchKind::Stretched, StretchKind::BlackBars] {
            let sent = vm.requests_for(
                Interaction::ChooseStretch {
                    game: Game::Valorant,
                    choice: StretchChoice { preset: p, kind },
                },
                0,
            );
            assert_eq!(sent.len(), 1);
            assert!(
                matches!(
                    &sent[0],
                    Request::ApplyStretch {
                        game: Game::Valorant,
                        ..
                    }
                ),
                "{:?}",
                sent[0]
            );
        }
    }
}

#[test]
fn stretch_selection_is_remembered_per_game() {
    let mut vm = GamesVm::new();
    vm.requests_for(
        choose(Game::Valorant, "1280x960", StretchKind::BlackBars),
        0,
    );
    assert_eq!(
        vm.section(Game::Valorant).selected,
        StretchChoice::new("1280x960", StretchKind::BlackBars)
    );
    assert_eq!(vm.section(Game::Fortnite).selected, None);
}

#[test]
fn eye_check_notice_shows_until_acknowledged_and_acknowledging_emits_nothing() {
    let mut vm = GamesVm::new();
    assert!(!vm.eye_check_acknowledged());
    let notice = vm.eye_check_notice();
    assert!(notice.contains("NVIDIA"));
    assert!(notice.contains("fills the screen"));
    assert!(notice.contains("Windows"));
    let sent = vm.requests_for(Interaction::AcknowledgeEyeCheck, 0);
    assert!(sent.is_empty());
    assert!(vm.eye_check_acknowledged());
}

#[test]
fn per_game_texts_are_honest() {
    let vm = GamesVm::new();
    let f = vm.section(Game::Fortnite);
    assert!(f.stretch_method.contains(
        "applies a temporary desktop mode while the game runs and restores native afterwards"
    ));
    let v = vm.section(Game::Valorant);
    assert!(v
        .stretch_method
        .contains("supported method: desktop resolution + GPU scaling + in-game Fill aspect"));
    for s in [f, v] {
        assert!(s
            .true_stretch_note
            .contains("not implemented; may break or be patched; not offered"));
    }
}

// ------------------------------------------------------------ presets

#[test]
fn fortnite_lists_its_presets_valorant_says_why_it_has_none() {
    let vm = GamesVm::new();
    let f = vm.section(Game::Fortnite);
    assert_eq!(f.presets.len(), presets::for_game(Game::Fortnite).len());
    assert!(f.presets_empty_reason.is_none());

    let v = vm.section(Game::Valorant);
    assert!(v.presets.is_empty());
    let why = v.presets_empty_reason.as_deref().expect("a reason");
    assert!(why.contains("no file-editable presets"), "{why}");
    assert!(why.contains("Reflex"), "{why}");
    assert!(why.contains("in-game"), "{why}");
}

#[test]
fn stale_presets_show_a_warning_badge_current_ok_unverified_info() {
    let list = vec![
        preset_with_version("p_current", Some("43.00")),
        preset_with_version("p_stale", Some("42.10")),
        preset_with_version("p_never", None),
    ];
    let mut vm = GamesVm::with_presets(list);
    vm.set_installed_version(Game::Fortnite, Some("43.00"));
    let rows = &vm.section(Game::Fortnite).presets;
    let by = |id: &str| rows.iter().find(|r| r.id == id).unwrap();
    assert_eq!(by("p_current").freshness, Freshness::Current);
    assert_eq!(by("p_current").badge.kind, BadgeKind::Ok);
    assert_eq!(by("p_stale").freshness, Freshness::Stale);
    assert_eq!(by("p_stale").badge.kind, BadgeKind::Warning);
    assert!(by("p_stale")
        .badge
        .text
        .to_lowercase()
        .contains("different"));
    assert_eq!(by("p_never").freshness, Freshness::Unverified);
    assert_eq!(by("p_never").badge.kind, BadgeKind::Info);

    // No installed version known: nothing can be Current or Stale.
    vm.set_installed_version(Game::Fortnite, None);
    for r in &vm.section(Game::Fortnite).presets {
        assert_eq!(r.freshness, Freshness::Unverified, "{}", r.id);
    }
}

#[test]
fn shipped_presets_are_all_unverified_and_never_warn() {
    let mut vm = GamesVm::new();
    vm.set_installed_version(Game::Fortnite, Some("43.00"));
    for r in &vm.section(Game::Fortnite).presets {
        assert_eq!(r.freshness, Freshness::Unverified);
        assert_ne!(r.badge.kind, BadgeKind::Warning);
    }
}

// ------------------------------------------------------------ states

#[test]
fn loading_ready_and_failed_states() {
    let mut vm = GamesVm::new();
    assert_eq!(vm.load_state(), &LoadState::Loading);
    vm.finish_load();
    assert_eq!(vm.load_state(), &LoadState::Ready);
    vm.fail_load("could not read the game folders");
    assert_eq!(
        vm.load_state(),
        &LoadState::Failed("could not read the game folders".to_string())
    );
}

#[test]
fn offline_agent_emits_nothing_and_says_why() {
    let mut vm = GamesVm::new();
    vm.set_agent_online(false);
    assert!(!vm.controls_enabled());
    assert!(vm.requests_for(drag(Game::Fortnite, 60), 0).is_empty());
    assert!(vm.requests_for(release(Game::Fortnite, 60), 1).is_empty());
    assert!(vm
        .requests_for(
            choose(Game::Fortnite, "1440x1080", StretchKind::Stretched),
            2
        )
        .is_empty());
    assert!(vm.offline_note().unwrap().contains("not running"));
    vm.set_agent_online(true);
    assert!(vm.controls_enabled());
    assert!(vm.offline_note().is_none());
}

#[test]
fn agent_replies_become_notices_and_errors() {
    let mut vm = GamesVm::new();
    let req = Request::SetVibrance {
        game: Game::Fortnite,
        percent: 60,
    };
    vm.apply_reply(&Reply {
        request: req.clone(),
        result: Ok(Response::Error("no NVIDIA display\u{7} found".into())),
    });
    let e = vm.section(Game::Fortnite).error.clone().unwrap();
    assert!(e.contains("no NVIDIA display found"), "{e}");
    assert!(vm.section(Game::Valorant).error.is_none());

    vm.apply_reply(&Reply {
        request: req,
        result: Ok(Response::Ok),
    });
    assert!(vm.section(Game::Fortnite).error.is_none());
    assert!(vm.section(Game::Fortnite).notice.is_some());

    let stretch = Request::ApplyStretch {
        game: Game::Valorant,
        preset: "1440x1080-stretched".into(),
    };
    vm.apply_reply(&Reply {
        request: stretch,
        result: Err(ClientError::Timeout),
    });
    assert!(vm.section(Game::Valorant).error.is_some());
}

#[test]
fn replies_for_other_requests_are_ignored() {
    let mut vm = GamesVm::new();
    vm.apply_reply(&Reply {
        request: Request::RevertAll,
        result: Ok(Response::Error("x".into())),
    });
    for g in [Game::Fortnite, Game::Valorant] {
        assert!(vm.section(g).error.is_none());
        assert!(vm.section(g).notice.is_none());
    }
}

#[test]
fn saved_vibrance_is_read_from_the_profiles_subfolder() {
    let dir = std::env::temp_dir().join(format!("p0und-ui-games-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let profile = p0und_core::session::Profile {
        game: Game::Fortnite,
        tweak_ids: vec![],
        vibrance_percent: Some(70),
        stretch: None,
        dev_mode: false,
    };
    profile
        .save(&p0und_core::session::profiles_dir(&dir))
        .unwrap();
    let saved = p0und_ui::pages::games::load_saved_vibrance(&dir);
    let _ = std::fs::remove_dir_all(&dir);
    let saved = saved.unwrap();
    assert_eq!(saved.get(Game::Fortnite), Some(70));
    assert_eq!(saved.get(Game::Valorant), None);
}
