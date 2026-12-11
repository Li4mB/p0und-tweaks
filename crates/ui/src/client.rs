//! Talking to the agent without ever blocking the UI thread.
//!
//! [`AgentApi`] is one blocking round trip (send a request, read a reply).
//! The real one, [`PipeApi`], uses the shared client in
//! `p0und_win::pipe::request` (the same code the CLI uses). [`AgentClient`]
//! owns a single worker thread that runs those calls one at a time; the UI
//! submits requests and polls for replies, and the worker wakes the UI
//! (through a callback that calls `Context::request_repaint`) when a reply
//! is ready. The worker sleeps in `recv` while idle: no timers.

use std::fmt;
use std::io;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;

use p0und_core::ipc::{Request, Response};

/// How long to wait for the agent's reply to an ordinary request. (Connecting
/// waits at most about 2 s inside `p0und_win::pipe::connect`.)
pub const REPLY_WAIT_MS: u32 = 5_000;
/// Reverting can touch services and power settings, so the CLI allows a
/// minute; the UI does the same rather than report a false timeout.
pub const REVERT_WAIT_MS: u32 = 60_000;

/// Win32 `ERROR_PIPE_BUSY`: every pipe instance stayed busy for the whole
/// connect wait.
const ERROR_PIPE_BUSY: i32 = 231;

/// Why a call to the agent failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientError {
    /// Nothing owns the pipe: the agent is not running.
    AgentOffline,
    /// The agent is there but did not answer in time.
    Timeout,
    /// Anything else: access denied, a closed pipe, a reply that does not
    /// decode. Carries a short description.
    Protocol(String),
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ClientError::AgentOffline => f.write_str("the agent is not running"),
            ClientError::Timeout => f.write_str("the agent did not answer in time"),
            ClientError::Protocol(m) => write!(f, "protocol error: {m}"),
        }
    }
}

impl std::error::Error for ClientError {}

/// Classify an I/O error from the pipe client.
pub fn map_io_error(e: &io::Error) -> ClientError {
    match e.kind() {
        io::ErrorKind::NotFound => ClientError::AgentOffline,
        io::ErrorKind::TimedOut => ClientError::Timeout,
        _ if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => ClientError::Timeout,
        _ => ClientError::Protocol(e.to_string()),
    }
}

/// One blocking request/response exchange with the agent. Implemented by
/// [`PipeApi`] for real and by fakes in tests.
pub trait AgentApi: Send + Sync {
    fn call(&self, r: Request) -> Result<Response, ClientError>;
}

/// The real agent, over the named pipe.
pub struct PipeApi {
    pipe: String,
}

impl PipeApi {
    pub fn new(pipe: impl Into<String>) -> PipeApi {
        PipeApi { pipe: pipe.into() }
    }

    /// The pipe of the current user's agent (`\\.\pipe\p0und-<user>`).
    pub fn for_current_user() -> PipeApi {
        PipeApi::new(p0und_win::pipe::default_pipe_name())
    }
}

impl AgentApi for PipeApi {
    fn call(&self, r: Request) -> Result<Response, ClientError> {
        let wait = match r {
            Request::RevertAll => REVERT_WAIT_MS,
            _ => REPLY_WAIT_MS,
        };
        p0und_win::pipe::request(&self.pipe, &r, wait).map_err(|e| map_io_error(&e))
    }
}

/// An answer, paired with the request it answers so pages can tell their
/// own replies apart.
#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    pub request: Request,
    pub result: Result<Response, ClientError>,
}

/// Handle to the worker thread. Dropping it lets the worker finish its
/// current call and exit.
pub struct AgentClient {
    jobs: Sender<Request>,
    replies: Receiver<Reply>,
}

impl AgentClient {
    /// Start the worker. `wake` runs on the worker thread after each reply
    /// has been queued (use it to request a repaint).
    pub fn spawn(api: Arc<dyn AgentApi>, wake: impl Fn() + Send + 'static) -> AgentClient {
        let (jobs, job_rx) = mpsc::channel::<Request>();
        let (reply_tx, replies) = mpsc::channel::<Reply>();
        let worker = thread::Builder::new()
            .name("p0und-ui-agent-client".to_string())
            .spawn(move || {
                // Ends when the AgentClient (the only sender) is dropped.
                for request in job_rx {
                    let result = api.call(request.clone());
                    if reply_tx.send(Reply { request, result }).is_err() {
                        break;
                    }
                    wake();
                }
            });
        if let Err(e) = worker {
            // Without a worker every call would hang; surface it as replies
            // instead. (Thread creation failing is extremely rare.)
            let (jobs, _) = mpsc::channel();
            let (tx, replies) = mpsc::channel();
            let _ = tx.send(Reply {
                request: Request::Status,
                result: Err(ClientError::Protocol(format!(
                    "cannot start the client thread: {e}"
                ))),
            });
            return AgentClient { jobs, replies };
        }
        AgentClient { jobs, replies }
    }

    /// Queue a request. Never blocks.
    pub fn submit(&self, request: Request) {
        // A send error means the worker is gone; there is nobody to answer.
        let _ = self.jobs.send(request);
    }

    /// The next finished reply, if any. Never blocks.
    pub fn try_recv(&self) -> Option<Reply> {
        self.replies.try_recv().ok()
    }
}
