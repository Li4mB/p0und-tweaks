//! Live tests for the named pipe transport. Ignored by default and a no-op
//! unless `P0UND_LIVE=1`. They only create uniquely named local pipes
//! (`\\.\pipe\p0und-test-<pid>-<name>`), which vanish with their handles.

use std::io::{self, ErrorKind, Write};
use std::os::windows::io::AsRawHandle;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use p0und_core::game::Game;
use p0und_core::ipc::{decode, decode_request, encode, Request, Response, StatusInfo};
use p0und_win::pipe::{connect, current_user_sid_string, default_pipe_name, PipeConn, PipeServer};

use windows::core::PWSTR;
use windows::Win32::Foundation::{LocalFree, ERROR_SUCCESS, HANDLE, HLOCAL};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, GetSecurityInfo, SE_KERNEL_OBJECT,
};
use windows::Win32::Security::{
    AclSizeInformation, GetAce, GetAclInformation, ACCESS_ALLOWED_ACE, ACL, ACL_SIZE_INFORMATION,
    DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
};

fn live() -> bool {
    std::env::var("P0UND_LIVE").as_deref() == Ok("1")
}

fn path(name: &str) -> String {
    format!(r"\\.\pipe\p0und-test-{}-{name}", std::process::id())
}

/// Bound for every wait in these tests: a failure must fail, not hang.
const WAIT_MS: u32 = 5_000;

/// Accept within `WAIT_MS` (retrying early `None`s, such as a client that
/// connected and left), else panic.
fn accept_bounded(server: &mut PipeServer) -> PipeConn {
    let deadline = Instant::now() + Duration::from_millis(WAIT_MS.into());
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(!left.is_zero(), "timed out waiting for client");
        let ms = left.as_millis().max(1) as u32;
        if let Some(c) = server.accept_timeout(ms).unwrap() {
            return c;
        }
    }
}

/// `recv_line` bounded by `WAIT_MS`; a timeout panics.
fn recv_bounded(conn: &mut PipeConn) -> io::Result<String> {
    conn.recv_line_timeout(WAIT_MS)
        .map(|o| o.expect("timed out waiting for a line"))
}

fn open_raw(p: &str) -> std::fs::File {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(p)
        .unwrap()
}

#[test]
#[ignore]
fn a_status_round_trip_over_real_pipe() {
    if !live() {
        return;
    }
    let p = path("status");
    let mut server = PipeServer::bind(&p).unwrap();
    let srv = thread::spawn(move || {
        let mut conn = accept_bounded(&mut server);
        let req = decode_request(&recv_bounded(&mut conn).unwrap()).unwrap();
        assert_eq!(req, Request::Status);
        let resp = Response::Status(StatusInfo {
            agent_version: p0und_core::VERSION.to_string(),
            active_game: Some(Game::Valorant),
            pending_entries: 2,
            ..Default::default()
        });
        conn.send_line(&encode(&resp)).unwrap();
        // Dropped right after sending: the client must still read it.
    });
    let mut client = connect(&p).unwrap();
    client.send_line(&encode(&Request::Status)).unwrap();
    let resp: Response = decode(&recv_bounded(&mut client).unwrap()).unwrap();
    srv.join().unwrap();
    assert_eq!(
        resp,
        Response::Status(StatusInfo {
            agent_version: p0und_core::VERSION.to_string(),
            active_game: Some(Game::Valorant),
            pending_entries: 2,
            ..Default::default()
        })
    );
    println!(
        "live pipe: status round trip ok; default name {}",
        default_pipe_name()
    );
}

#[test]
#[ignore]
fn b_second_bind_is_addr_in_use() {
    if !live() {
        return;
    }
    let p = path("twice");
    let _first = PipeServer::bind(&p).unwrap();
    let err = PipeServer::bind(&p).err().expect("second bind must fail");
    assert_eq!(err.kind(), ErrorKind::AddrInUse, "{err}");
    println!("live pipe: second bind -> {err}");
}

#[test]
#[ignore]
fn c_accept_timeout_returns_none_without_client() {
    if !live() {
        return;
    }
    let mut server = PipeServer::bind(&path("idle")).unwrap();
    let t = Instant::now();
    assert!(server.accept_timeout(200).unwrap().is_none());
    let took = t.elapsed();
    assert!(
        took >= Duration::from_millis(150) && took < Duration::from_secs(2),
        "{took:?}"
    );
    // The cancelled connect leaves the server usable.
    assert!(server.accept_timeout(50).unwrap().is_none());
}

#[test]
#[ignore]
fn d_recv_timeout_on_silent_peer_then_still_works() {
    if !live() {
        return;
    }
    let p = path("silent");
    let mut server = PipeServer::bind(&p).unwrap();
    let cli = thread::spawn({
        let p = p.clone();
        move || {
            let mut c = connect(&p).unwrap();
            thread::sleep(Duration::from_millis(600));
            c.send_line("hello").unwrap();
            assert_eq!(recv_bounded(&mut c).unwrap(), "bye");
        }
    });
    let mut conn = accept_bounded(&mut server);
    let t = Instant::now();
    assert_eq!(conn.recv_line_timeout(200).unwrap(), None);
    assert!(
        t.elapsed() < Duration::from_millis(550),
        "{:?}",
        t.elapsed()
    );
    let line = conn
        .recv_line_timeout(5_000)
        .unwrap()
        .expect("line after silence");
    assert_eq!(line, "hello");
    conn.send_line("bye").unwrap();
    cli.join().unwrap();
}

#[test]
#[ignore]
fn e_over_long_line_is_invalid_data() {
    if !live() {
        return;
    }
    let p = path("long");
    let mut server = PipeServer::bind(&p).unwrap();
    let cli = thread::spawn({
        let p = p.clone();
        move || {
            // send_line refuses this, so write raw bytes through std.
            let mut f = open_raw(&p);
            let big = vec![b'a'; p0und_core::ipc::MAX_LINE_BYTES + 100];
            // The server drops the connection mid-way; a write error is expected.
            let _ = f.write_all(&big);
            let _ = f.write_all(b"\n");
        }
    });
    let mut conn = accept_bounded(&mut server);
    let err = recv_bounded(&mut conn).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidData, "{err}");
    // Dead afterwards.
    assert!(recv_bounded(&mut conn).is_err());
    drop(conn);
    cli.join().unwrap();
    println!("live pipe: over-long line -> {err}");
}

#[test]
#[ignore]
fn f_two_clients_sequentially() {
    if !live() {
        return;
    }
    let p = path("seq");
    let mut server = PipeServer::bind(&p).unwrap();
    let srv = thread::spawn(move || {
        for i in 0..2 {
            let mut conn = accept_bounded(&mut server);
            let line = recv_bounded(&mut conn).unwrap();
            conn.send_line(&format!("{line} #{i}")).unwrap();
            // Wait for the client to hang up before the next accept.
            assert_eq!(
                recv_bounded(&mut conn).unwrap_err().kind(),
                ErrorKind::UnexpectedEof
            );
        }
    });
    for name in ["one", "two"] {
        let mut c = connect(&p).unwrap();
        c.send_line(name).unwrap();
        let got = recv_bounded(&mut c).unwrap();
        assert!(got.starts_with(name), "{got}");
    }
    srv.join().unwrap();
}

#[test]
#[ignore]
fn g_client_drop_is_unexpected_eof() {
    if !live() {
        return;
    }
    let p = path("drop");
    let mut server = PipeServer::bind(&p).unwrap();
    let c = connect(&p).unwrap();
    let mut conn = accept_bounded(&mut server);
    drop(c);
    let err = recv_bounded(&mut conn).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::UnexpectedEof, "{err}");
}

#[test]
#[ignore]
fn g2_crlf_and_split_lines_are_framed() {
    if !live() {
        return;
    }
    let p = path("frame");
    let mut server = PipeServer::bind(&p).unwrap();
    let cli = thread::spawn({
        let p = p.clone();
        move || {
            let mut f = open_raw(&p);
            f.write_all(b"one\r\ntwo\nthr").unwrap();
            f.flush().unwrap();
            thread::sleep(Duration::from_millis(100));
            f.write_all(b"ee\n").unwrap();
        }
    });
    let mut conn = accept_bounded(&mut server);
    assert_eq!(recv_bounded(&mut conn).unwrap(), "one");
    assert_eq!(recv_bounded(&mut conn).unwrap(), "two");
    assert_eq!(recv_bounded(&mut conn).unwrap(), "three");
    cli.join().unwrap();
}

#[test]
#[ignore]
fn i_partial_line_survives_a_timeout() {
    if !live() {
        return;
    }
    let p = path("partial");
    let mut server = PipeServer::bind(&p).unwrap();
    let (tx, rx) = mpsc::channel::<()>();
    let cli = thread::spawn({
        let p = p.clone();
        move || {
            let mut f = open_raw(&p);
            f.write_all(b"abc").unwrap();
            f.flush().unwrap();
            rx.recv_timeout(Duration::from_millis(WAIT_MS.into()))
                .expect("server never reported its timeout");
            f.write_all(b"def\n").unwrap();
        }
    });
    let mut conn = accept_bounded(&mut server);
    // Give "abc" time to arrive, then time out with it buffered.
    thread::sleep(Duration::from_millis(100));
    assert_eq!(conn.recv_line_timeout(200).unwrap(), None);
    tx.send(()).unwrap();
    assert_eq!(recv_bounded(&mut conn).unwrap(), "abcdef");
    cli.join().unwrap();
}

#[test]
#[ignore]
fn j_invalid_utf8_line_is_invalid_data() {
    if !live() {
        return;
    }
    let p = path("utf8");
    let mut server = PipeServer::bind(&p).unwrap();
    let cli = thread::spawn({
        let p = p.clone();
        move || {
            let mut f = open_raw(&p);
            f.write_all(b"\xff\xfe\xc3(\nok\n").unwrap();
        }
    });
    let mut conn = accept_bounded(&mut server);
    let err = recv_bounded(&mut conn).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidData, "{err}");
    // Framing is intact, so the next line still arrives.
    assert_eq!(recv_bounded(&mut conn).unwrap(), "ok");
    cli.join().unwrap();
    println!("live pipe: invalid UTF-8 -> {err}");
}

#[test]
#[ignore]
fn k_client_that_leaves_before_accept_does_not_block_the_next() {
    if !live() {
        return;
    }
    let p = path("leave");
    let mut server = PipeServer::bind(&p).unwrap();
    // Connect and close before the server calls accept (ERROR_NO_DATA path).
    drop(connect(&p).unwrap());
    let first = server.accept_timeout(500).unwrap();
    assert!(first.is_none(), "a departed client must not be handed out");
    let cli = thread::spawn({
        let p = p.clone();
        move || {
            let mut c = connect(&p).unwrap();
            c.send_line("good").unwrap();
            recv_bounded(&mut c).unwrap()
        }
    });
    let mut conn = accept_bounded(&mut server);
    assert_eq!(recv_bounded(&mut conn).unwrap(), "good");
    conn.send_line("welcome").unwrap();
    assert_eq!(cli.join().unwrap(), "welcome");
}

#[test]
#[ignore]
fn h_dacl_has_exactly_one_ace_for_current_user() {
    if !live() {
        return;
    }
    let p = path("acl");
    let _server = PipeServer::bind(&p).unwrap();
    // Query through a client handle: GENERIC_READ includes READ_CONTROL.
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&p)
        .unwrap();
    let handle = HANDLE(f.as_raw_handle());

    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `handle` is open for the duration; outputs are written to
    // locals; `sd` is freed below with LocalFree.
    let rc = unsafe {
        GetSecurityInfo(
            handle,
            SE_KERNEL_OBJECT,
            DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(&mut dacl),
            None,
            Some(&mut sd),
        )
    };
    assert_eq!(rc, ERROR_SUCCESS);
    assert!(!dacl.is_null(), "pipe must have a DACL (null = everyone)");

    let mut info = ACL_SIZE_INFORMATION::default();
    // SAFETY: `dacl` points into `sd`, which is still alive.
    unsafe {
        GetAclInformation(
            dacl,
            (&mut info as *mut ACL_SIZE_INFORMATION).cast(),
            std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        )
    }
    .unwrap();
    assert_eq!(info.AceCount, 1, "exactly one ACE");

    let mut ace: *mut std::ffi::c_void = std::ptr::null_mut();
    // SAFETY: index 0 exists (AceCount == 1).
    unsafe { GetAce(dacl, 0, &mut ace) }.unwrap();
    let ace = ace as *const ACCESS_ALLOWED_ACE;
    // SAFETY: `ace` points to an ACE inside the live DACL.
    let (ace_type, mask, sid) = unsafe {
        (
            (*ace).Header.AceType,
            (*ace).Mask,
            PSID(std::ptr::addr_of!((*ace).SidStart) as *mut _),
        )
    };
    assert_eq!(ace_type, 0, "ACCESS_ALLOWED_ACE_TYPE");
    let mut text = PWSTR::null();
    // SAFETY: `sid` is valid inside the DACL; `text` is freed below.
    unsafe { ConvertSidToStringSidW(sid, &mut text) }.unwrap();
    // SAFETY: NUL-terminated wide string from the API.
    let sid_string = unsafe { text.to_string() }.unwrap();
    // SAFETY: both were LocalAlloc'd by the APIs above; freed once.
    unsafe {
        let _ = LocalFree(Some(HLOCAL(text.0.cast())));
        let _ = LocalFree(Some(HLOCAL(sd.0)));
    }
    drop(f);

    let me = current_user_sid_string().unwrap();
    assert_eq!(sid_string, me);
    // GA on a file object maps to FILE_ALL_ACCESS.
    assert_eq!(mask, 0x001F_01FF, "mask {mask:#x}");
    println!("live pipe: DACL has one ACE, allow {mask:#x} to {sid_string} (GetSecurityInfo)");
}
