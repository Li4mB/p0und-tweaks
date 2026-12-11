//! Talking to a running agent, and the single-instance guard used when none
//! is running.
//!
//! The agent owns the pipe, so binding it is the single-instance guard: while
//! the CLI holds the guard no agent can start, which makes it safe to open the
//! journal directly (opening repairs a torn tail, which would corrupt a
//! journal an agent is appending to).

use std::io;

use p0und_core::ipc::{Request, Response};
use p0und_win::pipe::PipeServer;

pub(crate) use p0und_win::pipe::request;

/// How a command got its answer.
#[allow(clippy::large_enum_variant)] // short-lived value, returned once per command
pub(crate) enum Outcome<T> {
    /// A running agent replied.
    Agent(Response),
    /// No agent was running; `T` is what the direct path produced while the
    /// guard was held (the guard is released before this returns).
    Direct(T),
}

/// Ask a running agent; if none is running, take the guard FIRST and only
/// then run `direct`.
///
/// If the guard is taken by someone else meanwhile (an agent just started),
/// the agent is asked once more instead. Any other failure is returned and
/// `direct` does not run: without the guard it must not touch the journal.
pub(crate) fn via_agent_or_guard<T>(
    pipe: &str,
    req: &Request,
    wait_ms: u32,
    direct: impl FnOnce() -> T,
) -> io::Result<Outcome<T>> {
    match request(pipe, req, wait_ms) {
        Ok(resp) => return Ok(Outcome::Agent(resp)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    match PipeServer::bind(pipe) {
        Ok(guard) => {
            let result = direct();
            drop(guard);
            Ok(Outcome::Direct(result))
        }
        Err(e) if e.kind() == io::ErrorKind::AddrInUse => {
            // An agent started between our connect and our bind.
            request(pipe, req, wait_ms).map(Outcome::Agent)
        }
        Err(e) => Err(io::Error::new(
            e.kind(),
            format!("cannot take the single-instance guard on {pipe}: {e}"),
        )),
    }
}
