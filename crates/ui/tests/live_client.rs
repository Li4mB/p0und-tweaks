//! `PipeApi` against a real pipe. Ignored by default and a no-op unless
//! `P0UND_LIVE=1`; it only creates a uniquely named local pipe
//! (`\\.\pipe\p0und-test-<pid>-ui-client`) that vanishes with its handle and
//! never touches the real agent's pipe.

use std::thread;

use p0und_core::ipc::{decode_request, encode, Request, Response, StatusInfo};
use p0und_ui::client::{AgentApi, ClientError, PipeApi};
use p0und_win::pipe::PipeServer;

fn live() -> bool {
    std::env::var("P0UND_LIVE").as_deref() == Ok("1")
}

fn pipe(name: &str) -> String {
    format!(r"\\.\pipe\p0und-test-{}-{name}", std::process::id())
}

#[test]
fn a_missing_pipe_is_agent_offline() {
    // Not a live test: connecting to a name nobody owns changes nothing.
    let api = PipeApi::new(pipe("ui-client-missing"));
    assert_eq!(api.call(Request::Status), Err(ClientError::AgentOffline));
}

#[test]
#[ignore = "live: creates a local named pipe; run with P0UND_LIVE=1"]
fn status_round_trip_over_a_real_pipe() {
    if !live() {
        return;
    }
    let name = pipe("ui-client");
    let mut server = PipeServer::bind(&name).expect("bind test pipe");
    let t = thread::spawn(move || {
        let mut conn = server.accept().expect("accept");
        let line = conn.recv_line_timeout(5_000).unwrap().expect("a request");
        assert_eq!(decode_request(&line).unwrap(), Request::Status);
        let info = StatusInfo {
            agent_version: "test".to_string(),
            active_game: None,
            pending_entries: 7,
            ..Default::default()
        };
        conn.send_line(&encode(&Response::Status(info))).unwrap();
    });
    let reply = PipeApi::new(name).call(Request::Status);
    t.join().unwrap();
    match reply {
        Ok(Response::Status(s)) => assert_eq!(s.pending_entries, 7),
        other => panic!("unexpected {other:?}"),
    }
}
