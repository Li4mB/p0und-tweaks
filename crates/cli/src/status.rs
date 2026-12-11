//! `p0und status`.

use std::io::{self, Write};
use std::path::Path;

use p0und_core::ipc::{Request, Response, StatusInfo};
use p0und_core::journal::{Journal, JournalEntry, Scope};

use crate::agent::{via_agent_or_guard, Outcome};

/// How long to wait for the agent's Status reply.
const STATUS_WAIT_MS: u32 = 5000;

/// The `idle mode:` value of `p0und status`.
pub fn idle_mode_text(s: &StatusInfo) -> String {
    match s.idle_mode.as_str() {
        "etw" => "etw (event session, low idle cost)".to_string(),
        "polling" => p0und_core::ipc::POLLING_FALLBACK_TEXT.to_string(),
        _ => "unknown (older agent)".to_string(),
    }
}

/// Readable lines for an agent's Status.
pub fn format_status(s: &StatusInfo) -> String {
    let game = s.active_game.map_or("none", |g| g.id());
    let c = &s.capabilities;
    let on = |b: bool| if b { "yes" } else { "no" };
    format!(
        "agent: running (version {})\nactive game: {game}\npending journal entries: {}\n\
         elevated: {}\nidle mode: {}\nadapter: {}\npower scheme: {}\n\
         test tweak applied: {}\nstretch armed for: {}\n\
         can: test tweaks {}, apply standing tweaks {}, stretch {}, vibrance {}, dev mode {}",
        s.agent_version,
        s.pending_entries,
        on(s.elevated),
        idle_mode_text(s),
        s.adapter_guid.as_deref().unwrap_or("not known yet"),
        s.active_scheme.as_deref().unwrap_or("not known yet"),
        s.test_tweak.as_deref().unwrap_or("none"),
        s.armed_stretch.map_or("none", |g| g.id()),
        on(c.bench_tweak),
        on(c.standing_apply),
        on(c.stretch),
        on(c.vibrance),
        on(c.dev_mode),
    )
}

/// The pending journal entries, one line each.
pub fn format_pending(pending: &[JournalEntry]) -> String {
    let mut text = format!("pending journal entries: {}", pending.len());
    for e in pending {
        let scope = match e.scope {
            Scope::Session { game } => format!("session: {}", game.id()),
            Scope::Standing => "standing".to_string(),
        };
        text.push_str(&format!("\n  #{} {} ({scope})", e.id, e.tweak_id));
    }
    text
}

/// Print the state to `out`; returns the exit code. Problems go to `err`.
///
/// With an agent running this is one IPC round trip. Without one, the guard
/// is taken first and the journal is read directly.
pub fn status_command(
    pipe: &str,
    journal_dir: &Path,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let direct = || -> io::Result<String> {
        let journal = Journal::open(journal_dir)?;
        let pending: Vec<JournalEntry> = journal.pending().into_iter().cloned().collect();
        Ok(format_pending(&pending))
    };
    match via_agent_or_guard(pipe, &Request::Status, STATUS_WAIT_MS, direct) {
        Ok(Outcome::Agent(Response::Status(info))) => {
            let _ = writeln!(out, "{}", format_status(&info));
            0
        }
        Ok(Outcome::Agent(Response::Error(msg))) => {
            let _ = writeln!(err, "p0und: the agent reported an error: {msg}");
            1
        }
        Ok(Outcome::Agent(_)) => {
            let _ = writeln!(err, "p0und: unexpected reply from the agent");
            1
        }
        Ok(Outcome::Direct(Ok(pending))) => {
            let _ = writeln!(out, "agent: not running\n{pending}");
            0
        }
        Ok(Outcome::Direct(Err(e))) => {
            let _ = writeln!(err, "p0und: cannot read the journal: {e}");
            1
        }
        Err(e) => {
            let _ = writeln!(err, "p0und: {e}");
            1
        }
    }
}
