//! The stretch choice as it travels in `Request::ApplyStretch { preset }`.

use p0und_core::game::Game;
use p0und_core::ipc::Request;
use p0und_core::stretch::{StretchChoice, StretchKind, PRESETS};

#[test]
fn wire_text_is_id_dash_kind() {
    let c = StretchChoice::new("1440x1080", StretchKind::Stretched).unwrap();
    assert_eq!(c.to_wire(), "1440x1080-stretched");
    let c = StretchChoice::new("1280x960", StretchKind::BlackBars).unwrap();
    assert_eq!(c.to_wire(), "1280x960-blackbars");
}

#[test]
fn every_preset_and_kind_round_trips() {
    for p in PRESETS {
        for kind in [StretchKind::Stretched, StretchKind::BlackBars] {
            let c = StretchChoice { preset: p, kind };
            let wire = c.to_wire();
            assert_eq!(StretchChoice::from_wire(&wire), Some(c), "{wire}");
        }
    }
}

#[test]
fn every_wire_text_passes_the_agents_request_validation() {
    for p in PRESETS {
        for kind in [StretchKind::Stretched, StretchKind::BlackBars] {
            let preset = StretchChoice { preset: p, kind }.to_wire();
            for game in [Game::Fortnite, Game::Valorant] {
                let r = Request::ApplyStretch {
                    game,
                    preset: preset.clone(),
                };
                assert_eq!(r.validate(), Ok(()), "{preset}");
            }
        }
    }
}

#[test]
fn bad_wire_text_is_none() {
    for bad in [
        "",
        "1440x1080",
        "1440x1080-",
        "1440x1080-fill",
        "1440x1080-Stretched",
        "1440x1080:stretched",
        "999x999-stretched",
        "-stretched",
        "1440x1080-stretched-blackbars",
        " 1440x1080-stretched",
        "1440x1080-stretched ",
    ] {
        assert_eq!(StretchChoice::from_wire(bad), None, "{bad:?}");
    }
}

#[test]
fn unknown_preset_id_cannot_be_built() {
    assert_eq!(StretchChoice::new("1x1", StretchKind::Stretched), None);
}
