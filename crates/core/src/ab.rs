//! Tweak A/B orchestration: baseline runs, switch the tweak on, candidate
//! runs, switch it off, compare, store the verdict.
//!
//! Re-exported from [`crate::bench`]. The capture itself ([`Runner`]) and the
//! way the tweak is switched ([`TweakSwitch`]) are traits, so the same flow
//! runs against a scripted runner and `FakeSystem` in tests, and against
//! PresentMon and the agent's pipe in the CLI.
//!
//! # Always revert
//!
//! Once [`TweakSwitch::apply`] has been called, even if it returned an error
//! or panicked, [`TweakSwitch::revert`] is called exactly once on every way
//! out of [`run_ab`]. A panic in the runner (or in `apply`) is caught and
//! reported as an error so the revert still happens. If the revert itself
//! fails the tweak may still be on, so the error says to run
//! `p0und revert --all`, and no verdict is stored.

use std::panic::{catch_unwind, AssertUnwindSafe};

use crate::bench::{AbOptions, BenchError, Runner};
use crate::compare::{compare, noise_bound, RunSet};
use crate::engine::{Engine, EngineError};
use crate::game::Game;
use crate::journal::Scope;
use crate::state::SystemState;
use crate::tweak::TweakSpec;
use crate::verdicts::{StoredVerdict, VerdictStore};

/// Turns the tweak under test on and off.
pub trait TweakSwitch {
    fn apply(&mut self) -> Result<(), String>;
    fn revert(&mut self) -> Result<(), String>;
}

/// [`TweakSwitch`] over a local [`Engine`]: applies `spec` with
/// `Scope::Session { game }` and reverts exactly the journal entries it made.
/// For tests and direct use; the CLI talks to the agent instead.
pub struct EngineSwitch<'a, 'e, S: SystemState> {
    engine: &'a mut Engine<'e, S>,
    spec: &'a TweakSpec,
    game: Game,
    /// Journal ids of entries made by `apply` and not yet reverted.
    ids: Vec<u64>,
}

impl<'a, 'e, S: SystemState> EngineSwitch<'a, 'e, S> {
    pub fn new(engine: &'a mut Engine<'e, S>, spec: &'a TweakSpec, game: Game) -> Self {
        EngineSwitch {
            engine,
            spec,
            game,
            ids: Vec::new(),
        }
    }
}

impl<S: SystemState> TweakSwitch for EngineSwitch<'_, '_, S> {
    fn apply(&mut self) -> Result<(), String> {
        match self
            .engine
            .apply(self.spec, Scope::Session { game: self.game })
        {
            Ok(ids) => {
                self.ids.extend(ids);
                Ok(())
            }
            Err(e) => {
                // A failed write leaves the earlier entries pending; keep
                // their ids so `revert` undoes them.
                if let EngineError::Write { applied, .. } = &e {
                    self.ids.extend(applied);
                }
                Err(e.to_string())
            }
        }
    }

    fn revert(&mut self) -> Result<(), String> {
        let mut ids = std::mem::take(&mut self.ids);
        // Newest first, so a key set twice ends at its oldest original.
        ids.sort_unstable_by(|a, b| b.cmp(a));
        let mut failures = Vec::new();
        for id in ids {
            if let Err(e) = self.engine.revert_entry(id) {
                failures.push(e.to_string());
                // Still pending: keep it for a retry.
                self.ids.push(id);
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(failures.join("; "))
        }
    }
}

/// Text of a caught panic payload.
fn panic_text(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic".to_string()
    }
}

/// Runs `f`, turning a panic into the error built by `on_panic` from a
/// message such as "the runner panicked: ...".
fn guarded<T>(
    what: &str,
    on_panic: fn(String) -> BenchError,
    f: impl FnOnce() -> Result<T, BenchError>,
) -> Result<T, BenchError> {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(r) => r,
        Err(payload) => Err(on_panic(format!(
            "{what} panicked: {}",
            panic_text(payload.as_ref())
        ))),
    }
}

/// One set: `warmup_runs` discarded captures, then `runs` kept ones, labelled
/// `<tweak_id>-<phase>-<i>` with `i` counting from 1 over both.
fn capture_set<R: Runner>(
    runner: &mut R,
    tweak_id: &str,
    phase: &str,
    opts: &AbOptions,
) -> Result<RunSet, BenchError> {
    let mut set = RunSet::new(format!("{tweak_id}-{phase}"));
    for i in 1..=opts.warmup_runs + opts.runs {
        let stats = runner.run_once(&format!("{tweak_id}-{phase}-{i}"))?;
        // A NaN or infinity would be written to the store as `null` and make
        // the whole file unloadable; warm-ups are checked too (a broken
        // capture is a broken capture).
        if ![stats.avg_fps, stats.low1_fps, stats.low01_fps, stats.p99_ms]
            .iter()
            .all(|x| x.is_finite())
        {
            return Err(BenchError::Runner(
                "non-finite statistics from the capture".to_string(),
            ));
        }
        if i > opts.warmup_runs {
            set.push(stats);
        }
    }
    Ok(set)
}

const REVERT_HINT: &str = "The tweak may still be applied: run `p0und revert --all` to undo it.";

/// Measures `tweak_id` on `game` and stores the verdict.
///
/// Sequence: baseline set, `switch.apply()`, candidate set, `switch.revert()`,
/// [`compare`], `store.put`. See the module docs for the always-revert rule.
///
/// * A baseline-phase error returns before `apply`; `revert` is not called.
/// * `apply` failing: `revert` is called once, no candidate runs happen.
/// * `revert` failing: `BenchError::Switch` telling the user to run
///   `p0und revert --all`; nothing is stored.
/// * A store that cannot be written (known up front when it was opened with a
///   load error) is `BenchError::Store`; it is checked before any capture.
pub fn run_ab<W: TweakSwitch, R: Runner>(
    switch: &mut W,
    tweak_id: &str,
    game: Game,
    runner: &mut R,
    opts: AbOptions,
    store: &mut VerdictStore,
    now_unix: i64,
) -> Result<StoredVerdict, BenchError> {
    opts.validate()?;
    if let Some(why) = store.load_error() {
        return Err(BenchError::Store(format!(
            "{why}. Nothing was measured; move the file aside first."
        )));
    }

    let baseline = guarded("the runner", BenchError::Runner, || {
        capture_set(runner, tweak_id, "baseline", &opts)
    })?;

    // From here on the tweak may be on: every path below reaches `revert`.
    let applied = guarded("the tweak switch", BenchError::Switch, || {
        switch
            .apply()
            .map_err(|e| BenchError::Switch(format!("could not apply the tweak {tweak_id}: {e}")))
    });
    let candidate = match applied {
        Ok(()) => guarded("the runner", BenchError::Runner, || {
            capture_set(runner, tweak_id, "candidate", &opts)
        }),
        Err(e) => Err(e),
    };

    let reverted = guarded("the tweak switch", BenchError::Switch, || {
        switch.revert().map_err(BenchError::Switch)
    });
    let candidate = match (candidate, reverted) {
        (Ok(set), Ok(())) => set,
        (Ok(_), Err(r)) => return Err(revert_failed(None, r)),
        (Err(e), Ok(())) => return Err(e),
        (Err(e), Err(r)) => return Err(revert_failed(Some(e), r)),
    };

    let verdict = StoredVerdict {
        tweak_id: tweak_id.to_string(),
        game,
        verdict: compare(&baseline, &candidate),
        baseline_noise: noise_bound(&baseline),
        baseline,
        candidate,
        decided_at_unix: now_unix,
        app_version: StoredVerdict::current_app_version(),
    };
    store
        .put(verdict.clone())
        .map_err(|e| BenchError::Store(format!("could not store the verdict: {e}")))?;
    Ok(verdict)
}

/// The error for a failed revert, with the earlier failure (if any) quoted.
fn revert_failed(earlier: Option<BenchError>, revert: BenchError) -> BenchError {
    let why = revert.to_string();
    let before = earlier.map_or(String::new(), |e| format!("The test also failed: {e}. "));
    BenchError::Switch(format!(
        "{before}Reverting the tweak failed: {why}. {REVERT_HINT}"
    ))
}
