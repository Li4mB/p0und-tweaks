//! `p0und revert --all`.

use std::io::{self, Write};
use std::path::Path;

use p0und_core::engine::RevertReport;
use p0und_core::ipc::{Request, Response};
use p0und_core::journal::Journal;
use p0und_core::session::SessionManager;
use p0und_core::state::SystemState;

use crate::agent::{via_agent_or_guard, Outcome};

/// Reverting can touch services and power settings; allow it time.
const REVERT_WAIT_MS: u32 = 60_000;

/// Revert every pending journal entry (session and standing) in
/// `journal_dir` with `sys`, newest first.
///
/// The caller must make sure no agent is running (hold the single-instance
/// guard): opening the journal repairs a torn tail.
pub fn revert_all_direct<S: SystemState>(sys: S, journal_dir: &Path) -> io::Result<RevertReport> {
    let journal = Journal::open(journal_dir)?;
    let mut manager = SessionManager::new(sys, journal, Vec::new());
    Ok(manager.revert_everything())
}

/// `revert --all`: ask the agent if one runs, otherwise take the guard, then
/// revert directly with the system built by `make_sys` (called only on the
/// direct path, after the guard is held). Returns the exit code.
pub fn revert_all_command<S: SystemState>(
    pipe: &str,
    journal_dir: &Path,
    make_sys: impl FnOnce() -> S,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let direct = || revert_all_direct(make_sys(), journal_dir);
    match via_agent_or_guard(pipe, &Request::RevertAll, REVERT_WAIT_MS, direct) {
        Ok(Outcome::Agent(Response::Ok)) => {
            let _ = writeln!(out, "reverted everything");
            0
        }
        Ok(Outcome::Agent(Response::Error(msg))) => {
            let _ = writeln!(err, "p0und: {msg}");
            1
        }
        Ok(Outcome::Agent(_)) => {
            let _ = writeln!(err, "p0und: unexpected reply from the agent");
            1
        }
        Ok(Outcome::Direct(Ok(report))) => {
            let _ = writeln!(
                out,
                "reverted {}, failed {}",
                report.reverted,
                report.failed.len()
            );
            for (id, why) in &report.failed {
                let _ = writeln!(out, "  entry #{id}: {why}");
            }
            if report.failed.is_empty() {
                0
            } else {
                1
            }
        }
        Ok(Outcome::Direct(Err(e))) => {
            let _ = writeln!(err, "p0und: cannot open the journal: {e}");
            1
        }
        Err(e) => {
            let _ = writeln!(err, "p0und: {e}");
            1
        }
    }
}
