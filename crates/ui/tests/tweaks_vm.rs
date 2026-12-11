//! Tweaks page, A/B test and Dev mode page tests. No window; the agent and
//! the frame capture are fakes; the only files are throw-away folders under
//! the system temp directory.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use p0und_core::bench::AbOptions;
use p0und_core::catalogue::{self, Entry};
use p0und_core::compare::Verdict;
use p0und_core::devmode::{DevModeConfig, PriorityClass, DEFAULT_EXCLUDE_IMAGES};
use p0und_core::game::Game;
use p0und_core::ipc::{Request, Response};
use p0und_core::session::Profile;
use p0und_core::state::{Hive, StateKey};
use p0und_core::stats::FrameStats;
use p0und_core::tweak::{Cadence, Evidence, Risk, TweakSpec};
use p0und_core::verdicts::VerdictStore;

use p0und_ui::abtest::{
    run_job, AbEvent, AbJob, AbPhase, AbResult, FrameSource, RetryPolicy, RevertLatch, SinkFn,
};
use p0und_ui::client::{AgentApi, ClientError, Reply};
use p0und_ui::pages::devmode::{DevModeVm, DevState};
use p0und_ui::pages::tweaks::{
    AbState, ConfirmAction, Interaction, TweaksPage, TweaksVm, VerdictLabel, FOLKLORE_TOOLTIP,
};
use p0und_ui::pages::PageView;
use p0und_ui::vm::LoadState;

// ------------------------------------------------------------ fixtures

fn spec(id: &'static str, risk: Risk, evidence: Evidence, cadence: Cadence) -> TweakSpec {
    TweakSpec {
        id,
        title: id,
        risk,
        evidence,
        cadence,
        sets: vec![(
            StateKey::Registry {
                hive: Hive::Hkcu,
                path: r"Software\p0und-test".to_string(),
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

fn entry(s: TweakSpec) -> Entry {
    Entry {
        spec: s,
        description: "A test tweak.",
        conflicts_with: &[],
    }
}

fn entry_conflicting(s: TweakSpec, with: &'static [&'static str]) -> Entry {
    Entry {
        spec: s,
        description: "A test tweak.",
        conflicts_with: with,
    }
}

fn shell_entry(id: &'static str) -> Entry {
    let mut s = spec(id, Risk::Low, Evidence::Folklore, Cadence::Standing);
    s.sets = vec![(StateKey::Shell { id: id.to_string() }, "1".to_string())];
    entry(s)
}

fn plain(id: &'static str) -> Entry {
    entry(spec(
        id,
        Risk::Low,
        Evidence::Plausible,
        Cadence::PerSession,
    ))
}

fn vm_with(entries: Vec<Entry>) -> TweaksVm {
    let mut vm = TweaksVm::with_entries(entries);
    vm.set_profiles(vec![
        Profile::new(Game::Fortnite),
        Profile::new(Game::Valorant),
    ]);
    vm.finish_load();
    vm
}

fn verdicts(list: &[(&str, Game, Verdict)]) -> HashMap<(String, Game), Verdict> {
    list.iter()
        .map(|(id, g, v)| ((id.to_string(), *g), *v))
        .collect()
}

fn toggle(id: &str, game: Game, on: bool) -> Interaction {
    Interaction::Toggle {
        tweak_id: id.to_string(),
        game,
        on,
    }
}

fn confirm(id: &str, game: Game, action: ConfirmAction) -> Interaction {
    Interaction::Confirm {
        tweak_id: id.to_string(),
        game,
        action,
    }
}

fn set_profile_ids(r: &Request) -> Vec<String> {
    match r {
        Request::SetProfile(p) => p.tweak_ids.clone(),
        other => panic!("not SetProfile: {other:?}"),
    }
}

// ------------------------------------------------------------ labels

#[test]
fn rows_carry_title_risk_evidence_cadence_and_verdict_labels() {
    let mut vm = vm_with(vec![
        entry(spec("a", Risk::None, Evidence::Proven, Cadence::PerSession)),
        entry(spec(
            "b",
            Risk::Medium,
            Evidence::Plausible,
            Cadence::Standing,
        )),
    ]);
    vm.set_verdicts(verdicts(&[("a", Game::Fortnite, Verdict::Better)]));
    let a = vm.row("a").unwrap();
    assert_eq!(a.title, "a");
    assert_eq!(a.evidence_label, "Proven");
    assert_eq!(a.cadence_label, "Each game session");
    assert_eq!(a.cell(Game::Fortnite).verdict, VerdictLabel::Kept);
    assert_eq!(a.cell(Game::Valorant).verdict, VerdictLabel::NotTested);
    let b = vm.row("b").unwrap();
    assert_eq!(b.cadence_label, "Standing (stays on)");
    assert_ne!(a.risk_label, b.risk_label);
}

#[test]
fn verdict_words() {
    assert_eq!(VerdictLabel::Kept.text(), "Kept");
    assert_eq!(VerdictLabel::NoEffect.text(), "No effect");
    assert_eq!(VerdictLabel::Worse.text(), "Worse");
    assert_eq!(VerdictLabel::NotTested.text(), "Not tested");
    assert_eq!(VerdictLabel::Inconclusive.text(), "Inconclusive");
    assert_eq!(
        VerdictLabel::from_verdict(Verdict::Better),
        VerdictLabel::Kept
    );
    assert_eq!(
        VerdictLabel::from_verdict(Verdict::Inconclusive),
        VerdictLabel::Inconclusive
    );
    assert_eq!(
        VerdictLabel::from_verdict(Verdict::Worse),
        VerdictLabel::Worse
    );
    assert_eq!(
        VerdictLabel::from_verdict(Verdict::NoEffect),
        VerdictLabel::NoEffect
    );
}

#[test]
fn folklore_has_a_distinct_label_and_the_no_good_evidence_tooltip() {
    let vm = vm_with(vec![
        entry(spec(
            "f",
            Risk::Low,
            Evidence::Folklore,
            Cadence::PerSession,
        )),
        entry(spec(
            "p",
            Risk::Low,
            Evidence::Plausible,
            Cadence::PerSession,
        )),
    ]);
    let f = vm.row("f").unwrap();
    let p = vm.row("p").unwrap();
    assert!(f.folklore);
    assert!(!p.folklore);
    assert_ne!(f.evidence_label, p.evidence_label);
    assert!(f.evidence_label.to_lowercase().contains("folklore"));
    assert_eq!(f.evidence_tip.as_deref(), Some(FOLKLORE_TOOLTIP));
    assert!(FOLKLORE_TOOLTIP.contains("no good evidence for these games"));
    assert!(p
        .evidence_tip
        .as_deref()
        .is_some_and(|t| !t.contains("no good evidence")));
}

#[test]
fn security_tradeoff_has_its_own_label_and_warning() {
    let vm = vm_with(vec![entry(spec(
        "s",
        Risk::SecurityTradeoff,
        Evidence::Plausible,
        Cadence::PerSession,
    ))]);
    let s = vm.row("s").unwrap();
    assert!(s.risk_label.to_lowercase().contains("security"));
    assert!(s.risk_tip.to_lowercase().contains("security"));
}

// ------------------------------------------------------------ defaults

#[test]
fn a_folklore_tweak_cannot_be_enabled_by_default_even_with_a_kept_verdict() {
    let mut vm = vm_with(vec![entry(spec(
        "f",
        Risk::Low,
        Evidence::Folklore,
        Cadence::PerSession,
    ))]);
    // Fresh profile: off.
    assert!(!vm.row("f").unwrap().cell(Game::Fortnite).on);
    assert!(!vm.row("f").unwrap().cell(Game::Fortnite).default_on);
    // Even a measured win does not make folklore default-on.
    vm.set_verdicts(verdicts(&[("f", Game::Fortnite, Verdict::Better)]));
    assert!(!vm.row("f").unwrap().cell(Game::Fortnite).default_on);
    assert!(!vm
        .default_profile(Game::Fortnite)
        .tweak_ids
        .contains(&"f".to_string()));
}

#[test]
fn only_a_kept_verdict_makes_a_tweak_default_on() {
    let mut vm = vm_with(vec![
        plain("kept"),
        plain("none"),
        plain("inc"),
        plain("fx"),
    ]);
    vm.set_verdicts(verdicts(&[
        ("kept", Game::Fortnite, Verdict::Better),
        ("inc", Game::Fortnite, Verdict::Inconclusive),
        ("fx", Game::Fortnite, Verdict::NoEffect),
    ]));
    let ids = vm.default_profile(Game::Fortnite).tweak_ids;
    assert_eq!(ids, vec!["kept".to_string()]);
    // The other game has no verdicts: nothing is default-on there.
    assert!(vm.default_profile(Game::Valorant).tweak_ids.is_empty());
    // A fresh profile is not changed by merely having verdicts.
    assert!(!vm.row("kept").unwrap().cell(Game::Fortnite).on);
}

#[test]
fn default_profile_keeps_the_other_profile_fields_and_skips_security_and_standing_network() {
    let mut vm = vm_with(vec![
        plain("kept"),
        entry(spec(
            "sec",
            Risk::SecurityTradeoff,
            Evidence::Plausible,
            Cadence::PerSession,
        )),
        shell_entry("nic.eee"),
    ]);
    let mut p = Profile::new(Game::Fortnite);
    p.vibrance_percent = Some(70);
    p.stretch = Some("1440x1080-stretched".to_string());
    p.dev_mode = true;
    vm.set_profiles(vec![p, Profile::new(Game::Valorant)]);
    vm.set_verdicts(verdicts(&[
        ("kept", Game::Fortnite, Verdict::Better),
        ("sec", Game::Fortnite, Verdict::Better),
        ("nic.eee", Game::Fortnite, Verdict::Better),
    ]));
    let d = vm.default_profile(Game::Fortnite);
    assert_eq!(d.tweak_ids, vec!["kept".to_string()]);
    assert_eq!(d.vibrance_percent, Some(70));
    assert_eq!(d.stretch.as_deref(), Some("1440x1080-stretched"));
    assert!(d.dev_mode);
}

#[test]
fn reset_to_defaults_sends_the_default_profile() {
    let mut vm = vm_with(vec![plain("kept"), plain("other")]);
    vm.set_verdicts(verdicts(&[("kept", Game::Fortnite, Verdict::Better)]));
    vm.requests_for(toggle("other", Game::Fortnite, true));
    let sent = vm.requests_for(Interaction::ResetToDefaults {
        game: Game::Fortnite,
    });
    assert_eq!(sent.len(), 1);
    assert_eq!(set_profile_ids(&sent[0]), vec!["kept".to_string()]);
}

// ------------------------------------------------------------ blocked toggles

#[test]
fn worse_and_no_effect_verdicts_disable_the_toggle_by_default() {
    let mut vm = vm_with(vec![plain("w"), plain("n"), plain("i"), plain("k")]);
    vm.set_verdicts(verdicts(&[
        ("w", Game::Fortnite, Verdict::Worse),
        ("n", Game::Fortnite, Verdict::NoEffect),
        ("i", Game::Fortnite, Verdict::Inconclusive),
        ("k", Game::Fortnite, Verdict::Better),
    ]));
    for id in ["w", "n"] {
        let c = vm.row(id).unwrap().cell(Game::Fortnite);
        assert!(!c.toggle_enabled, "{id}");
        assert!(
            c.blocked_reason.as_deref().is_some_and(|r| !r.is_empty()),
            "{id}"
        );
        // Turning it on does nothing.
        assert!(vm.requests_for(toggle(id, Game::Fortnite, true)).is_empty());
        assert!(!vm.row(id).unwrap().cell(Game::Fortnite).on);
    }
    for id in ["i", "k"] {
        assert!(
            vm.row(id).unwrap().cell(Game::Fortnite).toggle_enabled,
            "{id}"
        );
    }
    // The verdict is per game: Valorant has none, so it is not blocked.
    assert!(vm.row("w").unwrap().cell(Game::Valorant).toggle_enabled);
}

#[test]
fn a_deliberate_override_is_a_separate_second_action() {
    let mut vm = vm_with(vec![plain("w")]);
    vm.set_verdicts(verdicts(&[("w", Game::Fortnite, Verdict::Worse)]));
    assert!(vm
        .requests_for(toggle("w", Game::Fortnite, true))
        .is_empty());

    // The override itself sends nothing.
    let sent = vm.requests_for(Interaction::OverrideBlocked {
        tweak_id: "w".to_string(),
        game: Game::Fortnite,
    });
    assert!(sent.is_empty());
    let c = vm.row("w").unwrap().cell(Game::Fortnite);
    assert!(c.override_armed);
    assert!(c.toggle_enabled);

    let sent = vm.requests_for(toggle("w", Game::Fortnite, true));
    assert_eq!(sent.len(), 1);
    assert_eq!(set_profile_ids(&sent[0]), vec!["w".to_string()]);
}

#[test]
fn a_new_measured_worse_verdict_disarms_an_old_override() {
    let mut vm = vm_with(vec![plain("w")]);
    vm.set_verdicts(verdicts(&[("w", Game::Fortnite, Verdict::NoEffect)]));
    vm.requests_for(Interaction::OverrideBlocked {
        tweak_id: "w".to_string(),
        game: Game::Fortnite,
    });
    assert!(vm.row("w").unwrap().cell(Game::Fortnite).toggle_enabled);
    // The verdicts are re-read (for example after a new test): still blocked
    // verdict, so the override must be asked for again.
    vm.set_verdicts(verdicts(&[("w", Game::Fortnite, Verdict::Worse)]));
    assert!(!vm.row("w").unwrap().cell(Game::Fortnite).toggle_enabled);
}

#[test]
fn an_already_enabled_blocked_tweak_can_still_be_turned_off() {
    let mut vm = vm_with(vec![plain("w")]);
    vm.requests_for(toggle("w", Game::Fortnite, true));
    assert!(vm.row("w").unwrap().cell(Game::Fortnite).on);
    vm.set_verdicts(verdicts(&[("w", Game::Fortnite, Verdict::Worse)]));
    let sent = vm.requests_for(toggle("w", Game::Fortnite, false));
    assert_eq!(sent.len(), 1);
    assert!(set_profile_ids(&sent[0]).is_empty());
}

// ------------------------------------------------------------ confirm

fn sec_vm() -> TweaksVm {
    vm_with(vec![entry(spec(
        "sec",
        Risk::SecurityTradeoff,
        Evidence::Plausible,
        Cadence::PerSession,
    ))])
}

#[test]
fn security_tradeoff_needs_an_armed_confirm_before_any_request() {
    let mut vm = sec_vm();
    assert!(vm.row("sec").unwrap().cell(Game::Fortnite).needs_confirm);
    let sent = vm.requests_for(toggle("sec", Game::Fortnite, true));
    assert!(sent.is_empty());
    assert!(!vm.row("sec").unwrap().cell(Game::Fortnite).on);
    assert!(vm
        .message()
        .is_some_and(|m| m.text.to_lowercase().contains("confirm")));

    // Arming sends nothing; the switch still has to be pressed.
    let sent = vm.requests_for(confirm("sec", Game::Fortnite, ConfirmAction::Enable));
    assert!(sent.is_empty());
    assert_eq!(
        vm.row("sec").unwrap().cell(Game::Fortnite).confirm_armed,
        Some(ConfirmAction::Enable)
    );
    let sent = vm.requests_for(toggle("sec", Game::Fortnite, true));
    assert_eq!(sent.len(), 1);
    assert_eq!(set_profile_ids(&sent[0]), vec!["sec".to_string()]);
    assert!(vm.row("sec").unwrap().cell(Game::Fortnite).on);
    // The confirm was used up.
    assert_eq!(
        vm.row("sec").unwrap().cell(Game::Fortnite).confirm_armed,
        None
    );
}

#[test]
fn a_confirm_is_for_one_tweak_one_game_one_action_and_one_use() {
    let mut vm = sec_vm();
    // Armed for the other game or the other action: not enough.
    vm.requests_for(confirm("sec", Game::Valorant, ConfirmAction::Enable));
    assert!(vm
        .requests_for(toggle("sec", Game::Fortnite, true))
        .is_empty());
    vm.requests_for(confirm("sec", Game::Fortnite, ConfirmAction::Test));
    assert!(vm
        .requests_for(toggle("sec", Game::Fortnite, true))
        .is_empty());
    // A different interaction in between withdraws it.
    vm.requests_for(confirm("sec", Game::Fortnite, ConfirmAction::Enable));
    vm.requests_for(Interaction::ResetToDefaults {
        game: Game::Valorant,
    });
    assert!(vm
        .requests_for(toggle("sec", Game::Fortnite, true))
        .is_empty());
    // Used once, then asked again.
    vm.requests_for(confirm("sec", Game::Fortnite, ConfirmAction::Enable));
    assert_eq!(
        vm.requests_for(toggle("sec", Game::Fortnite, true)).len(),
        1
    );
    vm.requests_for(toggle("sec", Game::Fortnite, false));
    assert!(vm
        .requests_for(toggle("sec", Game::Fortnite, true))
        .is_empty());
}

#[test]
fn confirming_a_tweak_that_needs_none_arms_nothing() {
    let mut vm = vm_with(vec![plain("a")]);
    vm.requests_for(confirm("a", Game::Fortnite, ConfirmAction::Enable));
    assert_eq!(
        vm.row("a").unwrap().cell(Game::Fortnite).confirm_armed,
        None
    );
}

#[test]
fn turning_a_security_tradeoff_off_needs_no_confirm() {
    let mut vm = sec_vm();
    vm.requests_for(confirm("sec", Game::Fortnite, ConfirmAction::Enable));
    vm.requests_for(toggle("sec", Game::Fortnite, true));
    assert!(!vm.row("sec").unwrap().cell(Game::Fortnite).needs_confirm);
    let sent = vm.requests_for(toggle("sec", Game::Fortnite, false));
    assert_eq!(sent.len(), 1);
    assert!(set_profile_ids(&sent[0]).is_empty());
}

#[test]
fn other_risks_need_no_confirm() {
    let mut vm = vm_with(vec![entry(spec(
        "m",
        Risk::Medium,
        Evidence::Plausible,
        Cadence::PerSession,
    ))]);
    assert!(!vm.row("m").unwrap().cell(Game::Fortnite).needs_confirm);
    assert_eq!(vm.requests_for(toggle("m", Game::Fortnite, true)).len(), 1);
}

#[test]
fn a_security_tradeoff_test_needs_its_own_armed_confirm() {
    let mut vm = sec_vm();
    vm.set_game_active(Some(Game::Fortnite));
    let e = vm.start_test("sec", Game::Fortnite).unwrap_err();
    assert!(e.to_lowercase().contains("confirm"), "{e}");
    assert_eq!(vm.ab_state(), &AbState::Idle);
    // The enable confirm does not cover a test.
    vm.requests_for(confirm("sec", Game::Fortnite, ConfirmAction::Enable));
    assert!(vm.start_test("sec", Game::Fortnite).is_err());
    vm.requests_for(confirm("sec", Game::Fortnite, ConfirmAction::Test));
    assert!(vm.start_test("sec", Game::Fortnite).is_ok());
    vm.apply_event(AbEvent::Finished(AbResult::Cancelled));
    // Used up: asked again for the next test.
    assert!(vm.start_test("sec", Game::Fortnite).is_err());
}

// ------------------------------------------------------------ profile edits

#[test]
fn toggling_edits_only_that_games_tweak_list_and_keeps_other_fields() {
    let mut vm = vm_with(vec![plain("a"), plain("b")]);
    let mut p = Profile::new(Game::Fortnite);
    p.vibrance_percent = Some(65);
    p.stretch = Some("1280x960-blackbars".to_string());
    p.dev_mode = true;
    vm.set_profiles(vec![p, Profile::new(Game::Valorant)]);

    let sent = vm.requests_for(toggle("a", Game::Fortnite, true));
    let Request::SetProfile(p) = &sent[0] else {
        panic!("{sent:?}")
    };
    assert_eq!(p.game, Game::Fortnite);
    assert_eq!(p.tweak_ids, vec!["a".to_string()]);
    assert_eq!(p.vibrance_percent, Some(65));
    assert_eq!(p.stretch.as_deref(), Some("1280x960-blackbars"));
    assert!(p.dev_mode);
    assert_eq!(sent[0].validate(), Ok(()));

    let sent = vm.requests_for(toggle("b", Game::Fortnite, true));
    assert_eq!(
        set_profile_ids(&sent[0]),
        vec!["a".to_string(), "b".to_string()]
    );
    // Valorant is untouched.
    assert!(!vm.row("a").unwrap().cell(Game::Valorant).on);

    let sent = vm.requests_for(toggle("a", Game::Fortnite, false));
    assert_eq!(set_profile_ids(&sent[0]), vec!["b".to_string()]);
}

#[test]
fn toggling_to_the_state_it_already_has_sends_nothing() {
    let mut vm = vm_with(vec![plain("a")]);
    assert!(vm
        .requests_for(toggle("a", Game::Fortnite, false))
        .is_empty());
    vm.requests_for(toggle("a", Game::Fortnite, true));
    assert!(vm
        .requests_for(toggle("a", Game::Fortnite, true))
        .is_empty());
}

#[test]
fn an_unknown_tweak_id_sends_nothing() {
    let mut vm = vm_with(vec![plain("a")]);
    assert!(vm
        .requests_for(toggle("zzz", Game::Fortnite, true))
        .is_empty());
}

#[test]
fn a_tweak_cannot_be_turned_on_next_to_one_it_conflicts_with() {
    let mut vm = vm_with(vec![
        entry_conflicting(
            spec(
                "hags_on",
                Risk::Low,
                Evidence::Plausible,
                Cadence::PerSession,
            ),
            &["hags_off"],
        ),
        entry_conflicting(
            spec(
                "hags_off",
                Risk::Low,
                Evidence::Plausible,
                Cadence::PerSession,
            ),
            &["hags_on"],
        ),
    ]);
    assert_eq!(
        vm.requests_for(toggle("hags_on", Game::Fortnite, true))
            .len(),
        1
    );
    let sent = vm.requests_for(toggle("hags_off", Game::Fortnite, true));
    assert!(sent.is_empty());
    assert!(vm.message().is_some_and(|m| m.text.contains("hags_on")));
    assert!(!vm.row("hags_off").unwrap().cell(Game::Fortnite).on);
}

#[test]
fn a_refused_profile_save_puts_the_toggle_back() {
    let mut vm = vm_with(vec![plain("a")]);
    let sent = vm.requests_for(toggle("a", Game::Fortnite, true));
    assert!(vm.row("a").unwrap().cell(Game::Fortnite).on);
    vm.apply_reply(&Reply {
        request: sent[0].clone(),
        result: Ok(Response::Error("could not write the profile".to_string())),
    });
    assert!(!vm.row("a").unwrap().cell(Game::Fortnite).on);
    assert!(vm.message().is_some_and(|m| m.is_error));
}

#[test]
fn an_accepted_profile_save_keeps_the_toggle_and_a_later_refusal_goes_back_to_it() {
    let mut vm = vm_with(vec![plain("a"), plain("b")]);
    let first = vm.requests_for(toggle("a", Game::Fortnite, true));
    vm.apply_reply(&Reply {
        request: first[0].clone(),
        result: Ok(Response::Ok),
    });
    let second = vm.requests_for(toggle("b", Game::Fortnite, true));
    vm.apply_reply(&Reply {
        request: second[0].clone(),
        result: Err(ClientError::Timeout),
    });
    assert!(vm.row("a").unwrap().cell(Game::Fortnite).on);
    assert!(!vm.row("b").unwrap().cell(Game::Fortnite).on);
}

#[test]
fn offline_agent_sends_no_profile_request() {
    let mut vm = vm_with(vec![plain("a")]);
    vm.set_agent_online(false);
    assert!(vm
        .requests_for(toggle("a", Game::Fortnite, true))
        .is_empty());
    assert!(!vm.row("a").unwrap().cell(Game::Fortnite).on);
    assert!(vm.offline_note().is_some());
}

// ------------------------------------------------------------ standing network

#[test]
fn standing_network_tweaks_have_no_per_game_toggles_but_a_manual_control() {
    let vm = vm_with(vec![shell_entry("nic.eee"), plain("a")]);
    let n = vm.row("nic.eee").unwrap();
    assert!(n.manual.is_some());
    assert!(n.cells.iter().all(|c| !c.has_toggle));
    assert!(n.manual.as_ref().unwrap().label.contains("brief link drop"));
    let a = vm.row("a").unwrap();
    assert!(a.manual.is_none());
    assert!(a.cells.iter().all(|c| c.has_toggle));
}

#[test]
fn the_manual_control_is_disabled_while_a_game_is_active() {
    let mut vm = vm_with(vec![shell_entry("nic.eee")]);
    assert!(vm.row("nic.eee").unwrap().manual.as_ref().unwrap().enabled);
    vm.set_game_active(Some(Game::Valorant));
    let m = vm.row("nic.eee").unwrap().manual.clone().unwrap();
    assert!(!m.enabled);
    assert!(m.disabled_reason.unwrap().to_lowercase().contains("game"));
    // Clicking it does nothing and never reaches a profile.
    let sent = vm.requests_for(Interaction::ApplyManual {
        tweak_id: "nic.eee".to_string(),
    });
    assert!(sent.is_empty());
    vm.set_game_active(None);
    assert!(vm.row("nic.eee").unwrap().manual.as_ref().unwrap().enabled);
}

#[test]
fn apply_manually_sends_the_standing_apply_request() {
    let mut vm = vm_with(vec![shell_entry("nic.eee"), plain("a")]);
    let sent = vm.requests_for(Interaction::ApplyManual {
        tweak_id: "nic.eee".to_string(),
    });
    assert_eq!(
        sent,
        vec![Request::ApplyStandingTweak {
            tweak_id: "nic.eee".to_string()
        }]
    );
    assert!(vm.message().is_some_and(|m| !m.is_error));
    // A per-game row has no manual control: nothing is sent.
    assert!(vm
        .requests_for(Interaction::ApplyManual {
            tweak_id: "a".to_string()
        })
        .is_empty());
    // The agent being away sends nothing and says why.
    vm.set_agent_online(false);
    assert!(vm
        .requests_for(Interaction::ApplyManual {
            tweak_id: "nic.eee".to_string()
        })
        .is_empty());
    assert!(vm.message().is_some_and(|m| m.is_error));
}

#[test]
fn the_agents_answer_to_apply_manually_is_shown() {
    let mut vm = vm_with(vec![shell_entry("nic.eee")]);
    let req = Request::ApplyStandingTweak {
        tweak_id: "nic.eee".to_string(),
    };
    vm.apply_reply(&Reply {
        request: req.clone(),
        result: Ok(Response::Json(serde_json::json!({
            "applied": true,
            "restart_required": true,
            "message": "'nic.eee' applied; restart required for it to take effect"
        }))),
    });
    let m = vm.message().unwrap();
    assert!(!m.is_error && m.text.contains("restart required"), "{m:?}");

    vm.apply_reply(&Reply {
        request: req.clone(),
        result: Ok(Response::Error("a game is running".to_string())),
    });
    let m = vm.message().unwrap();
    assert!(m.is_error && m.text.contains("a game is running"), "{m:?}");

    vm.apply_reply(&Reply {
        request: req,
        result: Err(ClientError::AgentOffline),
    });
    assert!(vm.message().unwrap().is_error);
    // It never touches a saved profile.
    assert!(vm.row("nic.eee").unwrap().cells.iter().all(|c| !c.on));
}

#[test]
fn standing_network_ids_can_never_enter_a_profile_even_by_a_direct_toggle() {
    let mut vm = vm_with(vec![shell_entry("nic.eee")]);
    let sent = vm.requests_for(toggle("nic.eee", Game::Fortnite, true));
    assert!(sent.is_empty());
}

#[test]
fn the_real_catalogue_keeps_nic_and_dscp_tweaks_out_of_profiles() {
    let mut vm = TweaksVm::new();
    vm.set_nic_name(Some("Realtek PCIe 2.5GbE Family Controller"));
    vm.set_profiles(vec![
        Profile::new(Game::Fortnite),
        Profile::new(Game::Valorant),
    ]);
    vm.finish_load();
    assert!(!vm.rows().is_empty());
    let mut manual = 0;
    for row in vm.rows() {
        let net = row.id.starts_with("nic_") || row.id.starts_with("dscp_");
        assert_eq!(row.manual.is_some(), net, "{}", row.id);
        if net {
            manual += 1;
        }
    }
    assert!(manual >= 4, "3 NIC + 2 DSCP expected, saw {manual}");
    // Every row matches the catalogue the core builds for the same context.
    let ctx = catalogue::CatalogueContext {
        nic_name: Some("Realtek PCIe 2.5GbE Family Controller"),
        portable: false,
        ..Default::default()
    };
    assert_eq!(vm.rows().len(), catalogue::all_for(&ctx).len());
}

// ------------------------------------------------------------ states

#[test]
fn loading_empty_and_error_states() {
    let mut vm = TweaksVm::with_entries(vec![]);
    assert_eq!(vm.load_state(), &LoadState::Loading);
    vm.finish_load();
    assert!(vm.is_empty());
    assert!(vm.empty_note().to_lowercase().contains("no tweaks"));
    vm.fail_load("cannot read the profile");
    assert!(matches!(vm.load_state(), LoadState::Failed(m) if m.contains("profile")));

    let mut vm = vm_with(vec![plain("a")]);
    assert!(!vm.is_empty());
    vm.set_verdict_error(Some("verdicts.json is not valid"));
    assert!(vm
        .verdict_note()
        .is_some_and(|n| n.contains("verdicts.json")));
    vm.set_verdict_error(None);
    assert!(vm.verdict_note().is_none());
}

// ------------------------------------------------------------ A/B state machine

fn running_vm() -> TweaksVm {
    let mut vm = vm_with(vec![plain("a"), shell_entry("nic.eee")]);
    vm.set_game_active(Some(Game::Fortnite));
    vm
}

#[test]
fn a_test_needs_the_game_running_and_the_agent_online() {
    let mut vm = vm_with(vec![plain("a")]);
    // No game running.
    let e = vm.start_test("a", Game::Fortnite).unwrap_err();
    assert!(e.to_lowercase().contains("start the game"), "{e}");
    assert_eq!(vm.ab_state(), &AbState::Idle);
    // A different game running.
    vm.set_game_active(Some(Game::Valorant));
    assert!(vm.start_test("a", Game::Fortnite).is_err());
    // Right game, agent offline.
    vm.set_game_active(Some(Game::Fortnite));
    vm.set_agent_online(false);
    assert!(vm.start_test("a", Game::Fortnite).is_err());
    vm.set_agent_online(true);
    // Unknown tweak.
    assert!(vm.start_test("zzz", Game::Fortnite).is_err());
    assert_eq!(vm.ab_state(), &AbState::Idle);
}

#[test]
fn standing_network_tweaks_cannot_be_tested_from_here() {
    let mut vm = running_vm();
    assert!(vm.start_test("nic.eee", Game::Fortnite).is_err());
    assert!(!vm.row("nic.eee").unwrap().can_test);
    assert!(vm.row("a").unwrap().can_test);
}

#[test]
fn starting_returns_the_job_and_a_second_start_is_refused() {
    let mut vm = running_vm();
    let job = vm.start_test("a", Game::Fortnite).unwrap();
    assert_eq!(job.tweak_id, "a");
    assert_eq!(job.game, Game::Fortnite);
    assert_eq!(job.opts, AbOptions::default());
    assert_eq!(vm.ab_state(), &AbState::Starting);
    assert!(vm.ab_running());
    assert!(vm.start_test("a", Game::Fortnite).is_err());
}

#[test]
fn events_walk_the_state_machine_to_done() {
    let mut vm = running_vm();
    vm.start_test("a", Game::Fortnite).unwrap();
    vm.apply_event(AbEvent::Phase(AbPhase::CapturingA { done: 0, total: 4 }));
    assert_eq!(vm.ab_state(), &AbState::CapturingA { done: 0, total: 4 });
    vm.apply_event(AbEvent::Phase(AbPhase::CapturingA { done: 3, total: 4 }));
    vm.apply_event(AbEvent::Phase(AbPhase::ApplyingB));
    assert_eq!(vm.ab_state(), &AbState::ApplyingB);
    vm.apply_event(AbEvent::Phase(AbPhase::CapturingB { done: 1, total: 4 }));
    assert_eq!(vm.ab_state(), &AbState::CapturingB { done: 1, total: 4 });
    vm.apply_event(AbEvent::Phase(AbPhase::RevertingB));
    assert_eq!(vm.ab_state(), &AbState::RevertingB);
    vm.apply_event(AbEvent::Phase(AbPhase::Comparing));
    assert_eq!(vm.ab_state(), &AbState::Comparing);
    vm.apply_event(AbEvent::Finished(AbResult::Done {
        verdict: Verdict::Better,
        baseline_low1: 100.0,
        candidate_low1: 120.0,
    }));
    assert_eq!(vm.ab_state(), &AbState::Done(Verdict::Better));
    assert!(!vm.ab_running());
    // The verdict shows in the table at once.
    assert_eq!(
        vm.row("a").unwrap().cell(Game::Fortnite).verdict,
        VerdictLabel::Kept
    );
    assert!(vm.ab_summary().unwrap().contains("120.0"));
    // A new test may start again.
    assert!(vm.start_test("a", Game::Fortnite).is_ok());
}

#[test]
fn failure_and_cancel_end_the_test_and_allow_a_new_one() {
    let mut vm = running_vm();
    vm.start_test("a", Game::Fortnite).unwrap();
    vm.apply_event(AbEvent::Finished(AbResult::Failed(
        "PresentMon was not found".into(),
    )));
    assert!(matches!(vm.ab_state(), AbState::Failed(m) if m.contains("PresentMon")));
    assert!(!vm.ab_running());

    vm.start_test("a", Game::Fortnite).unwrap();
    assert!(vm.request_cancel());
    assert_eq!(vm.ab_state(), &AbState::Cancelling);
    assert!(vm.ab_running());
    vm.apply_event(AbEvent::Finished(AbResult::Cancelled));
    assert_eq!(vm.ab_state(), &AbState::Cancelled);
    assert!(vm.start_test("a", Game::Fortnite).is_ok());
}

#[test]
fn cancel_when_nothing_runs_is_a_no_op() {
    let mut vm = running_vm();
    assert!(!vm.request_cancel());
    assert_eq!(vm.ab_state(), &AbState::Idle);
}

#[test]
fn late_phase_events_do_not_undo_a_cancel() {
    let mut vm = running_vm();
    vm.start_test("a", Game::Fortnite).unwrap();
    vm.request_cancel();
    vm.apply_event(AbEvent::Phase(AbPhase::CapturingB { done: 2, total: 4 }));
    assert_eq!(vm.ab_state(), &AbState::Cancelling);
}

#[test]
fn the_game_stopping_mid_test_is_noted_but_does_not_stop_the_state_machine() {
    let mut vm = running_vm();
    vm.start_test("a", Game::Fortnite).unwrap();
    vm.set_game_active(None);
    assert!(vm.ab_running(), "the worker decides; the VM only shows");
}

// ------------------------------------------------------------ A/B orchestration

struct FakeApi {
    revert_fail: AtomicBool,
    /// Panic on the Nth and later revert calls (1-based); 0 = never.
    revert_panics_from: AtomicUsize,
    calls: Mutex<Vec<Request>>,
    apply_reply: Mutex<Result<Response, ClientError>>,
    revert_replies: Mutex<VecDeque<Result<Response, ClientError>>>,
}

impl FakeApi {
    fn new() -> Arc<FakeApi> {
        Arc::new(FakeApi {
            revert_fail: AtomicBool::new(false),
            revert_panics_from: AtomicUsize::new(0),
            calls: Mutex::new(Vec::new()),
            apply_reply: Mutex::new(Ok(Response::Ok)),
            revert_replies: Mutex::new(VecDeque::new()),
        })
    }

    fn count(&self, pick: impl Fn(&Request) -> bool) -> usize {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|r| pick(r))
            .count()
    }

    fn applies(&self) -> usize {
        self.count(|r| matches!(r, Request::ApplyTweakTest { .. }))
    }

    fn reverts(&self) -> usize {
        self.count(|r| matches!(r, Request::RevertTweakTest { .. }))
    }
}

impl AgentApi for FakeApi {
    fn call(&self, r: Request) -> Result<Response, ClientError> {
        self.calls.lock().unwrap().push(r.clone());
        match r {
            Request::ApplyTweakTest { .. } => self.apply_reply.lock().unwrap().clone(),
            Request::RevertTweakTest { .. } => {
                let from = self.revert_panics_from.load(Ordering::SeqCst);
                if from > 0 && self.reverts() >= from {
                    panic!("the agent connection exploded");
                }
                if self.revert_fail.load(Ordering::SeqCst) {
                    return Ok(Response::Error("busy".to_string()));
                }
                self.revert_replies
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or(Ok(Response::Ok))
            }
            _ => Ok(Response::Ok),
        }
    }
}

fn frame(low1: f64) -> FrameStats {
    FrameStats {
        avg_fps: low1 * 1.5,
        low1_fps: low1,
        low01_fps: low1 * 0.9,
        p99_ms: 1000.0 / low1,
        frames: 5000,
    }
}

/// Scripted captures; optionally raises `cancel` after N captures.
struct FakeSource {
    script: Mutex<VecDeque<Result<FrameStats, String>>>,
    seen: AtomicUsize,
    cancel_after: Option<(usize, Arc<AtomicBool>)>,
    panic_at: Option<usize>,
}

impl FakeSource {
    fn new(script: Vec<Result<FrameStats, String>>) -> FakeSource {
        FakeSource {
            script: Mutex::new(script.into()),
            seen: AtomicUsize::new(0),
            cancel_after: None,
            panic_at: None,
        }
    }

    /// Eight captures (1 warm-up + 3 kept per set): A near 100, B near 120.
    fn winning() -> FakeSource {
        let mut v = Vec::new();
        for low in [90.0, 100.0, 101.0, 100.5, 90.0, 120.0, 121.0, 120.5] {
            v.push(Ok(frame(low)));
        }
        FakeSource::new(v)
    }
}

impl FrameSource for FakeSource {
    fn capture(&self, _game: Game, _seconds: u32, _label: &str) -> Result<FrameStats, String> {
        let n = self.seen.fetch_add(1, Ordering::SeqCst) + 1;
        if self.panic_at == Some(n) {
            panic!("capture exploded");
        }
        if let Some((after, flag)) = &self.cancel_after {
            if n >= *after {
                flag.store(true, Ordering::SeqCst);
            }
        }
        self.script
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Err("script ran out".to_string()))
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> TempDir {
        static N: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "p0und-ui-test-{}-{}-{tag}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Rig {
    api: Arc<FakeApi>,
    latch: Arc<RevertLatch>,
    cancel: Arc<AtomicBool>,
    dir: TempDir,
    events: Arc<Mutex<Vec<AbEvent>>>,
}

impl Rig {
    fn new(tag: &str) -> Rig {
        let api = FakeApi::new();
        let job = job();
        let dyn_api: Arc<dyn AgentApi> = api.clone();
        Rig {
            latch: Arc::new(RevertLatch::new(dyn_api, &job.tweak_id, job.game)),
            api,
            cancel: Arc::new(AtomicBool::new(false)),
            dir: TempDir::new(tag),
            events: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn run(&self, source: &FakeSource) {
        let events = Arc::clone(&self.events);
        let sink: SinkFn = Arc::new(move |e| events.lock().unwrap().push(e));
        run_job(
            &job(),
            &self.latch,
            source,
            &self.dir.0,
            &self.cancel,
            1_700_000_000,
            RetryPolicy::none(),
            &sink,
        );
    }

    fn finished(&self) -> AbResult {
        match self.events.lock().unwrap().last().cloned() {
            Some(AbEvent::Finished(r)) => r,
            other => panic!("no Finished event, last was {other:?}"),
        }
    }
}

fn job() -> AbJob {
    AbJob {
        tweak_id: "a".to_string(),
        game: Game::Fortnite,
        opts: AbOptions::default(),
        seconds: 5,
    }
}

#[test]
fn a_successful_test_applies_once_reverts_once_and_stores_the_verdict() {
    let rig = Rig::new("ok");
    rig.run(&FakeSource::winning());

    assert_eq!(
        *rig.api.calls.lock().unwrap(),
        vec![
            Request::ApplyTweakTest {
                tweak_id: "a".into(),
                game: Game::Fortnite
            },
            Request::RevertTweakTest {
                tweak_id: "a".into()
            },
        ]
    );
    match rig.finished() {
        AbResult::Done { verdict, .. } => assert_eq!(verdict, Verdict::Better),
        other => panic!("{other:?}"),
    }
    // The verdict is on disk, where the table reads it from.
    let store = VerdictStore::open(&rig.dir.0);
    assert_eq!(
        store.get("a", Game::Fortnite).map(|v| v.verdict),
        Some(Verdict::Better)
    );
}

#[test]
fn phases_come_in_order_and_drive_the_view_model() {
    let rig = Rig::new("phases");
    rig.run(&FakeSource::winning());
    let events = rig.events.lock().unwrap().clone();
    let phases: Vec<&AbPhase> = events
        .iter()
        .filter_map(|e| match e {
            AbEvent::Phase(p) => Some(p),
            _ => None,
        })
        .collect();
    assert_eq!(
        phases.first(),
        Some(&&AbPhase::CapturingA { done: 0, total: 4 })
    );
    let pos = |want: &AbPhase| phases.iter().position(|p| *p == want).unwrap();
    assert!(pos(&AbPhase::CapturingA { done: 3, total: 4 }) < pos(&AbPhase::ApplyingB));
    assert!(pos(&AbPhase::ApplyingB) < pos(&AbPhase::CapturingB { done: 0, total: 4 }));
    assert!(pos(&AbPhase::CapturingB { done: 3, total: 4 }) < pos(&AbPhase::RevertingB));
    assert!(pos(&AbPhase::RevertingB) < pos(&AbPhase::Comparing));

    let mut vm = running_vm();
    vm.start_test("a", Game::Fortnite).unwrap();
    for e in events {
        vm.apply_event(e);
    }
    assert_eq!(vm.ab_state(), &AbState::Done(Verdict::Better));
}

#[test]
fn a_capture_error_in_the_baseline_fails_without_applying_or_reverting() {
    let rig = Rig::new("a-fail");
    rig.run(&FakeSource::new(vec![Err(
        "PresentMon was not found".into()
    )]));
    assert_eq!(rig.api.applies(), 0);
    assert_eq!(
        rig.api.reverts(),
        0,
        "nothing was applied, so nothing to undo"
    );
    assert!(matches!(rig.finished(), AbResult::Failed(m) if m.contains("PresentMon")));
}

#[test]
fn a_capture_error_while_the_tweak_is_on_still_reverts_exactly_once() {
    let rig = Rig::new("b-fail");
    let mut script: Vec<Result<FrameStats, String>> = (0..4).map(|_| Ok(frame(100.0))).collect();
    script.push(Ok(frame(120.0)));
    script.push(Err("the game closed".into()));
    rig.run(&FakeSource::new(script));
    assert_eq!(rig.api.applies(), 1);
    assert_eq!(rig.api.reverts(), 1);
    assert!(matches!(rig.finished(), AbResult::Failed(m) if m.contains("game closed")));
}

#[test]
fn cancel_while_the_tweak_is_on_reverts_exactly_once_and_reports_cancelled() {
    let rig = Rig::new("cancel");
    let mut source = FakeSource::winning();
    // The user presses Cancel during the 6th capture (second of set B).
    source.cancel_after = Some((6, Arc::clone(&rig.cancel)));
    rig.run(&source);
    assert_eq!(rig.api.applies(), 1);
    assert_eq!(rig.api.reverts(), 1);
    assert_eq!(rig.finished(), AbResult::Cancelled);
    assert!(
        source.seen.load(Ordering::SeqCst) <= 6,
        "no capture starts after the cancel"
    );
    assert!(VerdictStore::open(&rig.dir.0)
        .get("a", Game::Fortnite)
        .is_none());
}

#[test]
fn cancel_before_the_first_capture_does_nothing_at_all() {
    let rig = Rig::new("cancel-early");
    rig.cancel.store(true, Ordering::SeqCst);
    rig.run(&FakeSource::winning());
    assert_eq!(rig.api.applies(), 0);
    assert_eq!(rig.api.reverts(), 0);
    assert_eq!(rig.finished(), AbResult::Cancelled);
}

#[test]
fn a_failed_apply_is_still_followed_by_exactly_one_revert() {
    let rig = Rig::new("apply-fail");
    *rig.api.apply_reply.lock().unwrap() = Ok(Response::Error("no such tweak".into()));
    rig.run(&FakeSource::winning());
    assert_eq!(rig.api.applies(), 1);
    assert_eq!(rig.api.reverts(), 1);
    assert!(matches!(rig.finished(), AbResult::Failed(m) if m.contains("no such tweak")));
}

#[test]
fn an_apply_that_times_out_is_followed_by_a_revert_in_case_it_landed() {
    let rig = Rig::new("apply-timeout");
    *rig.api.apply_reply.lock().unwrap() = Err(ClientError::Timeout);
    rig.run(&FakeSource::winning());
    assert_eq!(rig.api.applies(), 1);
    assert_eq!(rig.api.reverts(), 1);
    assert!(matches!(rig.finished(), AbResult::Failed(_)));
}

#[test]
fn a_panic_in_the_capture_still_reverts_exactly_once() {
    let rig = Rig::new("panic");
    let mut source = FakeSource::winning();
    source.panic_at = Some(6);
    rig.run(&source);
    assert_eq!(rig.api.applies(), 1);
    assert_eq!(rig.api.reverts(), 1);
    assert!(matches!(rig.finished(), AbResult::Failed(_)));
}

#[test]
fn a_failed_revert_is_reported_with_the_manual_recovery_and_retried_on_close() {
    let rig = Rig::new("revert-fail");
    rig.api
        .revert_replies
        .lock()
        .unwrap()
        .push_back(Ok(Response::Error("busy".into())));
    rig.run(&FakeSource::winning());
    assert_eq!(rig.api.reverts(), 1);
    match rig.finished() {
        AbResult::Failed(m) => assert!(m.contains("p0und revert --all"), "{m}"),
        other => panic!("{other:?}"),
    }
    // Closing the window retries the revert once more, and only until it
    // succeeds.
    assert!(rig.latch.revert_once().is_ok());
    assert_eq!(rig.api.reverts(), 2);
    assert!(rig.latch.revert_once().is_ok());
    assert_eq!(rig.api.reverts(), 2, "already reverted");
}

#[test]
fn closing_the_window_mid_test_reverts_once_and_the_worker_does_not_revert_again() {
    let rig = Rig::new("close");
    // Simulate: the tweak was applied by the worker, then the window closes.
    rig.latch.apply().unwrap();
    assert_eq!(rig.api.applies(), 1);
    assert!(rig.latch.revert_once().is_ok(), "close path");
    assert!(rig.latch.revert_once().is_ok(), "the worker's own revert");
    assert_eq!(rig.api.reverts(), 1);
}

#[test]
fn closing_when_nothing_was_applied_sends_nothing() {
    let rig = Rig::new("close-idle");
    assert!(rig.latch.revert_once().is_ok());
    assert_eq!(rig.api.reverts(), 0);
}

#[test]
fn a_noisy_baseline_is_shown_as_inconclusive_not_kept() {
    let rig = Rig::new("noisy");
    let mut v = Vec::new();
    for low in [90.0, 60.0, 100.0, 140.0, 90.0, 120.0, 121.0, 120.5] {
        v.push(Ok(frame(low)));
    }
    rig.run(&FakeSource::new(v));
    match rig.finished() {
        AbResult::Done { verdict, .. } => assert_eq!(verdict, Verdict::Inconclusive),
        other => panic!("{other:?}"),
    }
    let mut vm = running_vm();
    vm.start_test("a", Game::Fortnite).unwrap();
    vm.apply_event(rig.events.lock().unwrap().last().cloned().unwrap());
    assert_eq!(
        vm.row("a").unwrap().cell(Game::Fortnite).verdict,
        VerdictLabel::Inconclusive
    );
}

// ------------------------------------------------------------ fix round 1: start rules

#[test]
fn a_test_is_refused_while_the_tweak_is_on_for_that_game() {
    let mut vm = running_vm();
    vm.requests_for(toggle("a", Game::Fortnite, true));
    let e = vm.start_test("a", Game::Fortnite).unwrap_err();
    assert!(e.to_lowercase().contains("switch it off"), "{e}");
    assert!(e.contains("Fortnite"), "{e}");
    assert_eq!(vm.ab_state(), &AbState::Idle);
    // The reason is on screen, not only returned.
    assert!(vm.message().is_some_and(|m| m.is_error && m.text == e));
    // On for the other game only: fine.
    vm.requests_for(toggle("a", Game::Fortnite, false));
    vm.requests_for(toggle("a", Game::Valorant, true));
    assert!(vm.start_test("a", Game::Fortnite).is_ok());
}

#[test]
fn a_test_is_refused_while_a_conflicting_tweak_is_on() {
    let mut vm = vm_with(vec![
        entry_conflicting(
            spec("x", Risk::Low, Evidence::Plausible, Cadence::PerSession),
            &["y"],
        ),
        plain("y"),
    ]);
    vm.set_game_active(Some(Game::Fortnite));
    vm.requests_for(toggle("y", Game::Fortnite, true));
    let e = vm.start_test("x", Game::Fortnite).unwrap_err();
    assert!(
        e.contains('y') && e.to_lowercase().contains("together"),
        "{e}"
    );
    assert_eq!(vm.ab_state(), &AbState::Idle);
    vm.requests_for(toggle("y", Game::Fortnite, false));
    assert!(vm.start_test("x", Game::Fortnite).is_ok());
}

#[test]
fn the_real_catalogue_conflicts_also_block_a_test() {
    let mut vm = TweaksVm::new();
    let mut p = Profile::new(Game::Fortnite);
    p.tweak_ids = vec!["hags_off".to_string()];
    vm.set_profiles(vec![p, Profile::new(Game::Valorant)]);
    vm.finish_load();
    vm.set_game_active(Some(Game::Fortnite));
    let e = vm.start_test("hags_on", Game::Fortnite).unwrap_err();
    assert!(e.contains("together"), "{e}");
}

#[test]
fn refusals_for_a_running_test_and_a_standing_tweak_are_shown_too() {
    let mut vm = running_vm();
    let e = vm.start_test("nic.eee", Game::Fortnite).unwrap_err();
    assert!(vm.message().is_some_and(|m| m.text == e));
    vm.start_test("a", Game::Fortnite).unwrap();
    let e = vm.start_test("a", Game::Fortnite).unwrap_err();
    assert!(e.to_lowercase().contains("already running"), "{e}");
    assert!(vm.message().is_some_and(|m| m.text == e));
}

#[test]
fn reset_to_defaults_keeps_neither_of_two_conflicting_kept_tweaks() {
    let mut vm = vm_with(vec![
        entry_conflicting(
            spec(
                "hags_on",
                Risk::Low,
                Evidence::Plausible,
                Cadence::PerSession,
            ),
            &["hags_off"],
        ),
        entry_conflicting(
            spec(
                "hags_off",
                Risk::Low,
                Evidence::Plausible,
                Cadence::PerSession,
            ),
            &["hags_on"],
        ),
        plain("k"),
    ]);
    vm.set_verdicts(verdicts(&[
        ("hags_on", Game::Fortnite, Verdict::Better),
        ("hags_off", Game::Fortnite, Verdict::Better),
        ("k", Game::Fortnite, Verdict::Better),
    ]));
    assert_eq!(
        vm.default_profile(Game::Fortnite).tweak_ids,
        vec!["k".to_string()]
    );
    let sent = vm.requests_for(Interaction::ResetToDefaults {
        game: Game::Fortnite,
    });
    assert_eq!(set_profile_ids(&sent[0]), vec!["k".to_string()]);
    let m = vm.message().unwrap();
    assert!(
        m.text.contains("hags_on") && m.text.contains("hags_off"),
        "{}",
        m.text
    );
    assert!(m.text.contains("neither"), "{}", m.text);
}

// ------------------------------------------------------------ fix round 1: close and cancel races

#[test]
fn after_shutdown_an_apply_is_refused_and_nothing_is_sent() {
    let rig = Rig::new("closed");
    assert!(rig.latch.shutdown().is_ok());
    assert!(rig.latch.apply().is_err());
    assert_eq!(rig.api.applies(), 0);
    assert_eq!(rig.api.reverts(), 0);
}

#[test]
fn a_test_running_into_a_closed_latch_ends_cancelled_without_touching_the_agent() {
    let rig = Rig::new("closed-run");
    rig.latch.shutdown().unwrap();
    rig.run(&FakeSource::winning());
    assert_eq!(rig.api.applies(), 0);
    assert_eq!(rig.api.reverts(), 0);
    assert_eq!(rig.finished(), AbResult::Cancelled);
}

#[test]
fn shutdown_reverts_an_applied_tweak_and_marks_the_latch_closed() {
    let rig = Rig::new("shutdown-applied");
    rig.latch.apply().unwrap();
    assert!(rig.latch.revert_owed());
    assert!(rig.latch.shutdown().is_ok());
    assert!(!rig.latch.revert_owed());
    assert_eq!(rig.api.reverts(), 1);
    assert!(rig.latch.apply().is_err(), "closed for good");
    assert_eq!(rig.api.applies(), 1);
}

#[test]
fn cancel_during_the_last_baseline_capture_does_not_apply_or_revert() {
    let rig = Rig::new("cancel-last-a");
    let mut source = FakeSource::winning();
    source.cancel_after = Some((4, Arc::clone(&rig.cancel)));
    rig.run(&source);
    assert_eq!(rig.api.applies(), 0);
    assert_eq!(rig.api.reverts(), 0);
    assert_eq!(rig.finished(), AbResult::Cancelled);
    assert_eq!(source.seen.load(Ordering::SeqCst), 4);
}

#[test]
fn cancel_during_the_last_tweak_capture_discards_the_result() {
    let rig = Rig::new("cancel-last-b");
    let mut source = FakeSource::winning();
    source.cancel_after = Some((8, Arc::clone(&rig.cancel)));
    rig.run(&source);
    assert_eq!(rig.api.applies(), 1);
    assert_eq!(rig.api.reverts(), 1);
    assert_eq!(rig.finished(), AbResult::Cancelled);
    assert!(VerdictStore::open(&rig.dir.0)
        .get("a", Game::Fortnite)
        .is_none());
    // The view model shows "cancelled" and keeps the old verdict label.
    let mut vm = running_vm();
    vm.start_test("a", Game::Fortnite).unwrap();
    for e in rig.events.lock().unwrap().clone() {
        vm.apply_event(e);
    }
    assert_eq!(vm.ab_state(), &AbState::Cancelled);
    assert_eq!(
        vm.row("a").unwrap().cell(Game::Fortnite).verdict,
        VerdictLabel::NotTested
    );
    assert!(vm.ab_line().unwrap().to_lowercase().contains("cancelled"));
}

// ------------------------------------------------------------ fix round 1: revert retries

fn quick_retry(tries: usize) -> RetryPolicy {
    RetryPolicy {
        tries,
        gap: std::time::Duration::ZERO,
    }
}

impl Rig {
    fn run_retry(&self, source: &FakeSource, retry: RetryPolicy) {
        let events = Arc::clone(&self.events);
        let sink: SinkFn = Arc::new(move |e| events.lock().unwrap().push(e));
        run_job(
            &job(),
            &self.latch,
            source,
            &self.dir.0,
            &self.cancel,
            1_700_000_000,
            retry,
            &sink,
        );
    }
}

#[test]
fn the_worker_retries_a_failed_revert_and_says_the_result_was_lost() {
    let rig = Rig::new("retry-ok");
    rig.api
        .revert_replies
        .lock()
        .unwrap()
        .push_back(Ok(Response::Error("busy".into())));
    rig.run_retry(&FakeSource::winning(), quick_retry(2));
    assert_eq!(rig.api.reverts(), 2);
    assert!(!rig.latch.revert_owed());
    match rig.finished() {
        AbResult::Failed(m) => {
            assert!(m.contains("switched back off"), "{m}");
            assert!(m.contains("run it again"), "{m}");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn the_worker_gives_up_after_the_allowed_tries_and_the_revert_stays_owed() {
    let rig = Rig::new("retry-fail");
    rig.api.revert_fail.store(true, Ordering::SeqCst);
    rig.run_retry(&FakeSource::winning(), quick_retry(2));
    assert_eq!(rig.api.reverts(), 3, "the revert plus two retries");
    assert!(rig.latch.revert_owed());
    match rig.finished() {
        AbResult::Failed(m) => assert!(m.contains("p0und revert --all"), "{m}"),
        other => panic!("{other:?}"),
    }
}

// ------------------------------------------------------------ fix round 1: through the page

struct GateSource {
    inner: FakeSource,
    gate_at: usize,
    count: AtomicUsize,
    reached: Mutex<std::sync::mpsc::Sender<()>>,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
}

impl FrameSource for GateSource {
    fn capture(&self, game: Game, seconds: u32, label: &str) -> Result<FrameStats, String> {
        let n = self.count.fetch_add(1, Ordering::SeqCst) + 1;
        if n == self.gate_at {
            let _ = self.reached.lock().unwrap().send(());
            let _ = self.release.lock().unwrap().recv();
        }
        self.inner.capture(game, seconds, label)
    }
}

fn page_with(
    api: &Arc<FakeApi>,
    source: Arc<dyn FrameSource>,
    dir: &TempDir,
    retry: RetryPolicy,
) -> TweaksPage {
    let dyn_api: Arc<dyn AgentApi> = api.clone();
    let path = dir.0.clone();
    let factory: p0und_ui::pages::tweaks::SourceFactory =
        Arc::new(move || Ok((Arc::clone(&source), path.clone())));
    let mut page = TweaksPage::with_parts(dyn_api, factory, retry);
    page.vm = vm_with(vec![plain("a")]);
    page.vm.set_game_active(Some(Game::Fortnite));
    page
}

fn wait_for(page: &mut TweaksPage, what: &str, done: impl Fn(&TweaksPage) -> bool) {
    let start = std::time::Instant::now();
    loop {
        page.poll_test();
        if done(page) {
            return;
        }
        assert!(
            start.elapsed() < std::time::Duration::from_secs(20),
            "timed out waiting for {what}"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

#[test]
fn page_a_normal_test_ends_done_with_one_apply_one_revert_and_no_handle_kept() {
    let api = FakeApi::new();
    let dir = TempDir::new("page-ok");
    let mut page = page_with(&api, Arc::new(FakeSource::winning()), &dir, quick_retry(2));
    page.begin_test(|| {}, "a", Game::Fortnite);
    assert!(page.vm.ab_running());
    wait_for(&mut page, "the test", |p| !p.vm.ab_running());
    assert_eq!(page.vm.ab_state(), &AbState::Done(Verdict::Better));
    assert_eq!((api.applies(), api.reverts()), (1, 1));
    assert!(!page.revert_pending());
}

#[test]
fn page_keeps_the_handle_while_a_revert_is_owed_and_close_retries_it() {
    let api = FakeApi::new();
    api.revert_fail.store(true, Ordering::SeqCst);
    let dir = TempDir::new("page-owed");
    let mut page = page_with(&api, Arc::new(FakeSource::winning()), &dir, quick_retry(1));
    page.begin_test(|| {}, "a", Game::Fortnite);
    wait_for(&mut page, "the test", |p| !p.vm.ab_running());
    assert!(matches!(page.vm.ab_state(), AbState::Failed(m) if m.contains("p0und revert --all")));
    assert_eq!(api.reverts(), 2, "the revert plus one worker retry");
    assert!(page.revert_pending(), "the handle is kept while owed");
    // Polling again does not drop it either.
    page.poll_test();
    assert!(page.revert_pending());

    // The agent recovers; closing the window retries and succeeds.
    api.revert_fail.store(false, Ordering::SeqCst);
    page.on_close();
    assert_eq!(api.reverts(), 3);
    assert!(!page.revert_pending());
    // Closing again sends nothing.
    page.on_close();
    assert_eq!(api.reverts(), 3);
}

#[test]
fn dropping_the_page_never_sends_a_revert() {
    let api = FakeApi::new();
    api.revert_fail.store(true, Ordering::SeqCst);
    let dir = TempDir::new("page-drop");
    let mut page = page_with(&api, Arc::new(FakeSource::winning()), &dir, quick_retry(0));
    page.begin_test(|| {}, "a", Game::Fortnite);
    wait_for(&mut page, "the test", |p| !p.vm.ab_running());
    let before = api.reverts();
    assert!(page.revert_pending());
    drop(page);
    std::thread::sleep(std::time::Duration::from_millis(50));
    assert_eq!(api.reverts(), before);
}

#[test]
fn page_closing_mid_test_reverts_once_and_the_worker_does_not_apply_or_revert_again() {
    let api = FakeApi::new();
    let dir = TempDir::new("page-close");
    let (reached_tx, reached_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let source = Arc::new(GateSource {
        inner: FakeSource::winning(),
        gate_at: 6, // second capture of set B: the tweak is on
        count: AtomicUsize::new(0),
        reached: Mutex::new(reached_tx),
        release: Mutex::new(release_rx),
    });
    let mut page = page_with(&api, source, &dir, quick_retry(2));
    page.begin_test(|| {}, "a", Game::Fortnite);
    reached_rx
        .recv_timeout(std::time::Duration::from_secs(20))
        .expect("the worker reached the gate");
    assert_eq!(api.applies(), 1);
    page.on_close();
    assert_eq!(api.reverts(), 1);
    release_tx.send(()).unwrap();
    wait_for(&mut page, "the worker to end", |p| !p.vm.ab_running());
    assert_eq!(
        api.reverts(),
        1,
        "the latch makes the worker's revert a no-op"
    );
    assert_eq!(api.applies(), 1);
    assert_eq!(page.vm.ab_state(), &AbState::Cancelled);
    assert!(!page.revert_pending());
}

#[test]
fn page_closing_before_the_tweak_is_on_never_applies_it() {
    let api = FakeApi::new();
    let dir = TempDir::new("page-close-early");
    let (reached_tx, reached_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let source = Arc::new(GateSource {
        inner: FakeSource::winning(),
        gate_at: 4, // the last baseline capture
        count: AtomicUsize::new(0),
        reached: Mutex::new(reached_tx),
        release: Mutex::new(release_rx),
    });
    let mut page = page_with(&api, source, &dir, quick_retry(2));
    page.begin_test(|| {}, "a", Game::Fortnite);
    reached_rx
        .recv_timeout(std::time::Duration::from_secs(20))
        .unwrap();
    page.on_close();
    release_tx.send(()).unwrap();
    wait_for(&mut page, "the worker to end", |p| !p.vm.ab_running());
    assert_eq!((api.applies(), api.reverts()), (0, 0));
    assert_eq!(page.vm.ab_state(), &AbState::Cancelled);
}

// ------------------------------------------------------------ dev mode

fn dev_vm() -> DevModeVm {
    let mut vm = DevModeVm::new(16);
    vm.apply_reply(&Reply {
        request: Request::GetDevMode,
        result: Ok(Response::Json(
            serde_json::to_value(DevModeConfig::default()).unwrap(),
        )),
    });
    vm
}

#[test]
fn dev_mode_starts_loading_and_asks_for_the_config() {
    let vm = DevModeVm::new(16);
    assert_eq!(vm.state(), &DevState::Loading);
    assert_eq!(vm.load_request(), Request::GetDevMode);
}

#[test]
fn a_config_reply_fills_every_field() {
    let vm = dev_vm();
    assert_eq!(vm.state(), &DevState::Ready);
    assert_eq!(vm.mask(), 0xF000);
    assert_eq!(vm.priority(), PriorityClass::BelowNormal);
    assert_eq!(vm.cpu_cap_text(), "");
    assert_eq!(vm.net_cap_text(), "");
    assert_eq!(vm.exclude_images(), DEFAULT_EXCLUDE_IMAGES);
    assert!(!vm.enabled());
    assert!(!vm.is_dirty());
    let on: Vec<u32> = vm
        .cores()
        .iter()
        .filter(|c| c.on)
        .map(|c| c.index)
        .collect();
    assert_eq!(on, vec![12, 13, 14, 15]);
    assert_eq!(vm.cores().len(), 16);
}

#[test]
fn load_failures_are_states() {
    let mut vm = DevModeVm::new(8);
    vm.apply_reply(&Reply {
        request: Request::GetDevMode,
        result: Ok(Response::Error("not implemented yet".into())),
    });
    assert!(matches!(vm.state(), DevState::Failed(m) if m.contains("not implemented")));
    vm.apply_reply(&Reply {
        request: Request::GetDevMode,
        result: Err(ClientError::AgentOffline),
    });
    assert!(matches!(vm.state(), DevState::Failed(m) if m.contains("not running")));
    vm.apply_reply(&Reply {
        request: Request::GetDevMode,
        result: Ok(Response::Json(serde_json::json!({"limits": "nonsense"}))),
    });
    assert!(matches!(vm.state(), DevState::Failed(_)));
    // Nothing can be saved until a config has loaded.
    assert!(vm.save().is_none());
}

#[test]
fn core_picker_edits_the_mask() {
    let mut vm = dev_vm();
    vm.toggle_core(0);
    assert_eq!(vm.mask(), 0xF001);
    vm.toggle_core(12);
    assert_eq!(vm.mask(), 0xE001);
    vm.toggle_core(99); // not a processor of this PC
    assert_eq!(vm.mask(), 0xE001);
    vm.select_no_cores();
    assert_eq!(vm.mask(), 0);
    vm.select_all_cores();
    assert_eq!(vm.mask(), 0xFFFF);
    vm.select_last_cores(4);
    assert_eq!(vm.mask(), 0xF000);
    assert!(vm.is_dirty() || vm.mask() == 0xF000);
}

#[test]
fn an_empty_mask_is_invalid_and_nothing_is_sent() {
    let mut vm = dev_vm();
    vm.select_no_cores();
    assert!(vm.save().is_none());
    assert!(vm.errors().iter().any(|e| e.contains("at least one")));
}

#[test]
fn a_mask_with_processors_this_pc_lacks_is_invalid() {
    let mut vm = DevModeVm::new(8);
    vm.apply_reply(&Reply {
        request: Request::GetDevMode,
        result: Ok(Response::Json(
            serde_json::to_value(DevModeConfig::default()).unwrap(),
        )),
    });
    // The default mask 0xF000 is processors 12..15, but this PC has 8.
    assert!(vm.save().is_none());
    assert!(
        vm.errors().iter().any(|e| e.contains("processors")),
        "{:?}",
        vm.errors()
    );
    vm.select_last_cores(2);
    assert_eq!(vm.mask(), 0xC0);
    assert!(vm.save().is_some());
}

#[test]
fn cpu_cap_must_be_1_to_100_or_empty() {
    let mut vm = dev_vm();
    for bad in ["0", "101", "-5", "abc", "12.5", "1000"] {
        vm.set_cpu_cap_text(bad);
        assert!(vm.save().is_none(), "{bad}");
        assert!(!vm.errors().is_empty(), "{bad}");
    }
    for (good, want) in [
        ("", None),
        ("1", Some(1)),
        ("50", Some(50)),
        (" 100 ", Some(100)),
    ] {
        vm.set_cpu_cap_text(good);
        let Some(Request::SetDevMode(cfg)) = vm.save() else {
            panic!("{good:?} should save")
        };
        assert_eq!(cfg.limits.cpu_cap_percent, want, "{good:?}");
    }
}

#[test]
fn network_cap_is_in_kilobytes_per_second_and_must_be_positive() {
    let mut vm = dev_vm();
    for bad in ["0", "-1", "x", "1.5"] {
        vm.set_net_cap_text(bad);
        assert!(vm.save().is_none(), "{bad}");
    }
    vm.set_net_cap_text("500");
    let Some(Request::SetDevMode(cfg)) = vm.save() else {
        panic!("should save")
    };
    assert_eq!(cfg.limits.net_cap_bytes_per_sec, Some(500 * 1024));
    vm.set_net_cap_text("");
    let Some(Request::SetDevMode(cfg)) = vm.save() else {
        panic!("should save")
    };
    assert_eq!(cfg.limits.net_cap_bytes_per_sec, None);
}

#[test]
fn a_loaded_network_cap_shows_in_kilobytes() {
    let mut cfg = DevModeConfig::default();
    cfg.limits.net_cap_bytes_per_sec = Some(2048);
    let mut vm = DevModeVm::new(16);
    vm.apply_reply(&Reply {
        request: Request::GetDevMode,
        result: Ok(Response::Json(serde_json::to_value(cfg).unwrap())),
    });
    assert_eq!(vm.net_cap_text(), "2");
}

#[test]
fn priority_and_enabled_are_saved() {
    let mut vm = dev_vm();
    vm.set_priority(PriorityClass::Idle);
    vm.set_enabled(true);
    assert!(vm.is_dirty());
    let Some(Request::SetDevMode(cfg)) = vm.save() else {
        panic!("should save")
    };
    assert_eq!(cfg.limits.priority, PriorityClass::Idle);
    assert!(cfg.enabled);
    assert_eq!(cfg.limits.affinity_mask, 0xF000);
    assert_eq!(Request::SetDevMode(cfg.clone()).validate(), Ok(()));
}

#[test]
fn the_exclude_list_editor_validates_dedupes_removes_and_resets() {
    let mut vm = dev_vm();
    let before = vm.exclude_images().len();
    assert!(vm.add_exclude("My Recorder.exe").is_ok());
    assert_eq!(vm.exclude_images().len(), before + 1);
    // Same name in another case is a duplicate.
    assert!(vm.add_exclude("my recorder.EXE").is_err());
    assert_eq!(vm.exclude_images().len(), before + 1);
    // Not a plain image name.
    assert!(vm.add_exclude("C:\\tools\\rec.exe").is_err());
    assert!(vm.add_exclude("rec").is_err());
    assert!(vm.add_exclude("   ").is_err());
    assert_eq!(vm.exclude_images().len(), before + 1);

    let Some(Request::SetDevMode(cfg)) = vm.save() else {
        panic!("should save")
    };
    assert!(cfg.exclude_images.contains(&"My Recorder.exe".to_string()));

    vm.remove_exclude(before); // the one just added
    assert_eq!(vm.exclude_images().len(), before);
    vm.remove_exclude(1000); // out of range: ignored
    vm.remove_exclude(0);
    assert_eq!(vm.exclude_images().len(), before - 1);
    vm.reset_excludes_to_default();
    assert_eq!(vm.exclude_images(), DEFAULT_EXCLUDE_IMAGES);
}

#[test]
fn the_exclude_list_has_a_size_limit_the_core_enforces() {
    let mut vm = dev_vm();
    let mut added = 0;
    for i in 0..64 {
        if vm.add_exclude(&format!("rec{i}.exe")).is_ok() {
            added += 1;
        }
    }
    assert!(added < 64, "the core allows at most 32 entries");
    assert!(vm.save().is_some());
}

#[test]
fn the_notes_are_advice_only() {
    let vm = dev_vm();
    let defender = vm.defender_advice();
    assert!(defender.contains("Defender"));
    assert!(defender.to_lowercase().contains("never"), "{defender}");
    assert!(defender.to_lowercase().contains("your own"), "{defender}");
    let wsl = vm.wsl_advice();
    assert!(wsl.contains("[wsl2]"));
    assert!(wsl.contains("processors="));
    assert!(wsl.contains("memory="));
    assert!(wsl.contains(".wslconfig"));
    assert!(wsl.contains("wsl --shutdown"));
    assert!(wsl.to_lowercase().contains("never runs"), "{wsl}");
    let rec = vm.recorders_note();
    assert!(rec.contains("OBS"));
    assert!(rec.to_lowercase().contains("recorder"));
}

#[test]
fn saving_is_blocked_offline_and_dev_mode_never_sends_anything_but_set_dev_mode() {
    let mut vm = dev_vm();
    vm.set_agent_online(false);
    assert!(vm.save().is_none());
    assert!(vm.errors().iter().any(|e| e.contains("not running")));
    vm.set_agent_online(true);
    assert!(matches!(vm.save(), Some(Request::SetDevMode(_))));
}

#[test]
fn set_dev_mode_replies_become_notices_and_errors() {
    let mut vm = dev_vm();
    vm.set_enabled(true);
    let Some(req) = vm.save() else {
        panic!("should save")
    };
    vm.apply_reply(&Reply {
        request: req.clone(),
        result: Ok(Response::Error("devmode.toml is read-only".into())),
    });
    assert!(vm.is_dirty(), "still unsaved after a refusal");
    assert!(vm.action_error().is_some_and(|e| e.contains("read-only")));
    vm.apply_reply(&Reply {
        request: req,
        result: Ok(Response::Ok),
    });
    assert!(!vm.is_dirty());
    assert!(vm.action_error().is_none());
    assert!(vm.notice().is_some());
}

#[test]
fn replies_to_other_requests_leave_dev_mode_alone() {
    let mut vm = dev_vm();
    vm.apply_reply(&Reply {
        request: Request::RevertAll,
        result: Ok(Response::Error("x".into())),
    });
    assert_eq!(vm.state(), &DevState::Ready);
    assert!(vm.action_error().is_none());
}

// ------------------------------------------------------------ fix round 2

fn page_with_fresh_sources(api: &Arc<FakeApi>, dir: &TempDir, retry: RetryPolicy) -> TweaksPage {
    let dyn_api: Arc<dyn AgentApi> = api.clone();
    let path = dir.0.clone();
    let factory: p0und_ui::pages::tweaks::SourceFactory = Arc::new(move || {
        let s: Arc<dyn FrameSource> = Arc::new(FakeSource::winning());
        Ok((s, path.clone()))
    });
    let mut page = TweaksPage::with_parts(dyn_api, factory, retry);
    page.vm = vm_with(vec![plain("a")]);
    page.vm.set_game_active(Some(Game::Fortnite));
    page
}

#[test]
fn a_new_test_never_replaces_a_handle_whose_revert_is_still_owed() {
    let api = FakeApi::new();
    api.revert_fail.store(true, Ordering::SeqCst);
    let dir = TempDir::new("owed-new-test");
    let mut page = page_with_fresh_sources(&api, &dir, quick_retry(1));
    page.begin_test(|| {}, "a", Game::Fortnite);
    wait_for(&mut page, "the first test", |p| !p.vm.ab_running());
    assert!(matches!(page.vm.ab_state(), AbState::Failed(_)));
    assert!(page.revert_pending());
    assert_eq!((api.applies(), api.reverts()), (1, 2));

    // The revert still fails: the new test is refused and the handle stays.
    page.begin_test(|| {}, "a", Game::Fortnite);
    assert_eq!(
        api.reverts(),
        3,
        "it tried to switch the old tweak off first"
    );
    assert_eq!(api.applies(), 1, "no second apply");
    assert!(page.revert_pending(), "the owed handle was not replaced");
    assert!(!page.vm.ab_running());
    assert!(matches!(page.vm.ab_state(), AbState::Failed(_)));
    let m = page.vm.message().expect("the reason is shown");
    assert!(m.is_error);
    assert!(m.text.contains("may still be"), "{}", m.text);
    assert!(m.text.contains("p0und revert --all"), "{}", m.text);

    // The agent recovers: the retry succeeds and then the new test starts.
    api.revert_fail.store(false, Ordering::SeqCst);
    page.begin_test(|| {}, "a", Game::Fortnite);
    assert_eq!(api.reverts(), 4, "the old tweak was switched off first");
    assert!(page.vm.ab_running(), "and then the new test started");
    wait_for(&mut page, "the second test", |p| !p.vm.ab_running());
    assert_eq!(page.vm.ab_state(), &AbState::Done(Verdict::Better));
    assert_eq!((api.applies(), api.reverts()), (2, 5));
    assert!(!page.revert_pending());
}

#[test]
fn the_vm_refuses_a_test_while_a_revert_is_owed() {
    let mut vm = running_vm();
    vm.set_revert_owed(true);
    let e = vm.start_test("a", Game::Fortnite).unwrap_err();
    assert!(e.contains("may still be"), "{e}");
    assert_eq!(vm.ab_state(), &AbState::Idle);
    vm.set_revert_owed(false);
    assert!(vm.start_test("a", Game::Fortnite).is_ok());
}

/// An agent whose revert waits until released.
struct BlockingApi {
    release: Mutex<std::sync::mpsc::Receiver<()>>,
    entered: Mutex<std::sync::mpsc::Sender<()>>,
}

impl AgentApi for BlockingApi {
    fn call(&self, r: Request) -> Result<Response, ClientError> {
        if matches!(r, Request::RevertTweakTest { .. }) {
            let _ = self.entered.lock().unwrap().send(());
            let _ = self.release.lock().unwrap().recv();
        }
        Ok(Response::Ok)
    }
}

#[test]
fn asking_whether_a_revert_is_owed_never_waits_for_the_agent() {
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let api: Arc<dyn AgentApi> = Arc::new(BlockingApi {
        release: Mutex::new(release_rx),
        entered: Mutex::new(entered_tx),
    });
    let latch = Arc::new(RevertLatch::new(api, "a", Game::Fortnite));
    latch.apply().unwrap();
    let worker = {
        let latch = Arc::clone(&latch);
        std::thread::spawn(move || latch.revert_once())
    };
    entered_rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the revert call started");
    // The latch lock is now held across the agent call. Drawing asks this
    // every frame, so it must answer at once.
    let watchdog = {
        let tx = release_tx.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(3));
            let _ = tx.send(());
        })
    };
    let start = std::time::Instant::now();
    assert!(latch.revert_owed());
    assert!(
        start.elapsed() < std::time::Duration::from_secs(1),
        "revert_owed waited {:?}",
        start.elapsed()
    );
    release_tx.send(()).unwrap();
    assert!(worker.join().unwrap().is_ok());
    assert!(!latch.revert_owed());
    drop(watchdog);
}

#[test]
fn the_red_warning_shows_only_when_a_revert_is_owed_and_no_test_is_running() {
    let api = FakeApi::new();
    api.revert_fail.store(true, Ordering::SeqCst);
    let dir = TempDir::new("warning");
    let mut page = page_with_fresh_sources(&api, &dir, quick_retry(0));
    assert!(!page.revert_warning_visible());
    page.begin_test(|| {}, "a", Game::Fortnite);
    wait_for(&mut page, "the test", |p| !p.vm.ab_running());
    assert!(page.revert_pending());
    assert!(page.revert_warning_visible());
    api.revert_fail.store(false, Ordering::SeqCst);
    page.on_close();
    assert!(!page.revert_warning_visible());
}

#[test]
fn a_worker_that_dies_without_finishing_is_reported_as_failed_with_the_manual_text() {
    let api = FakeApi::new();
    // The first revert is refused, the retry panics: the worker dies outside
    // every guard in run_ab.
    api.revert_replies
        .lock()
        .unwrap()
        .push_back(Ok(Response::Error("busy".into())));
    api.revert_panics_from.store(2, Ordering::SeqCst);
    let dir = TempDir::new("worker-panic");
    let mut page = page_with_fresh_sources(&api, &dir, quick_retry(1));
    page.begin_test(|| {}, "a", Game::Fortnite);
    wait_for(&mut page, "the failure", |p| !p.vm.ab_running());
    match page.vm.ab_state() {
        AbState::Failed(m) => {
            assert!(m.contains("stopped unexpectedly"), "{m}");
            assert!(m.contains("p0und revert --all"), "{m}");
        }
        other => panic!("{other:?}"),
    }
    assert!(page.revert_pending(), "the tweak may still be on");
}

#[test]
fn a_normal_finish_is_never_followed_by_a_spurious_failure() {
    let api = FakeApi::new();
    let dir = TempDir::new("worker-gone");
    let mut page = page_with_fresh_sources(&api, &dir, quick_retry(0));
    page.begin_test(|| {}, "a", Game::Fortnite);
    wait_for(&mut page, "the test", |p| !p.vm.ab_running());
    assert_eq!(page.vm.ab_state(), &AbState::Done(Verdict::Better));
    page.poll_test();
    page.poll_test();
    assert_eq!(page.vm.ab_state(), &AbState::Done(Verdict::Better));
}

#[test]
fn adapter_and_power_tweaks_appear_once_the_agent_reports_its_machine() {
    let mut vm = TweaksVm::new();
    assert!(vm.row("tcp_no_delay").is_none());
    vm.set_machine(
        Some("{11111111-2222-3333-4444-555555555555}"),
        Some("381b4222-f694-41f0-9685-ff5bb260df2e"),
    );
    assert!(vm.row("tcp_no_delay").is_some());
    // Telling it the same again changes nothing; losing the adapter hides it.
    vm.set_machine(
        Some("{11111111-2222-3333-4444-555555555555}"),
        Some("381b4222-f694-41f0-9685-ff5bb260df2e"),
    );
    vm.set_machine(None, None);
    assert!(vm.row("tcp_no_delay").is_none());
}

// ------------------------------------------------------------ profile loading

fn full_profile() -> Profile {
    Profile {
        game: Game::Fortnite,
        tweak_ids: vec!["gamedvr_off".to_string()],
        vibrance_percent: Some(70),
        stretch: Some("1440x1080-stretched".to_string()),
        dev_mode: true,
    }
}

#[test]
fn profiles_are_read_from_the_profiles_subfolder() {
    let dir = TempDir::new("profiles-sub");
    let saved = full_profile();
    saved
        .save(&p0und_core::session::profiles_dir(&dir.0))
        .unwrap();
    let loaded = p0und_ui::pages::tweaks::load_profiles(&dir.0).unwrap();
    assert_eq!(loaded, vec![saved]);
}

#[test]
fn a_profile_in_the_old_wrong_place_is_ignored() {
    let dir = TempDir::new("profiles-old");
    full_profile().save(&dir.0).unwrap();
    let loaded = p0und_ui::pages::tweaks::load_profiles(&dir.0).unwrap();
    assert!(loaded.is_empty());
}
