//! Upload load and bufferbloat flow against a local HTTP server on
//! 127.0.0.1. Nothing here touches the Internet: the server is a std
//! `TcpListener` that accepts POSTs, discards the bodies and answers
//! `200 OK`.

use std::cell::{Cell, RefCell};
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use p0und_core::netstats::bloat_ms;
use p0und_win::bloat::{bufferbloat_test, upload_load};
use p0und_win::icmp::Pinger;

/// What the server does after it has read a request body.
#[derive(Clone)]
enum Mode {
    /// Answer `200 OK`.
    Ok200,
    /// Never answer.
    NoReply,
    /// Answer `302` pointing at this URL.
    Redirect(String),
}

struct Server {
    port: u16,
    stop: Arc<AtomicBool>,
    bytes: Arc<AtomicU64>,
    requests: Arc<AtomicU64>,
    accept: Option<JoinHandle<()>>,
}

impl Server {
    fn start() -> Server {
        Server::start_with(Mode::Ok200)
    }

    fn start_with(mode: Mode) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let bytes = Arc::new(AtomicU64::new(0));
        let requests = Arc::new(AtomicU64::new(0));
        let (s, b, r) = (stop.clone(), bytes.clone(), requests.clone());
        let accept = std::thread::spawn(move || {
            let mut conns = Vec::new();
            while !s.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let (s2, b2, r2, m2) = (s.clone(), b.clone(), r.clone(), mode.clone());
                        conns.push(std::thread::spawn(move || {
                            let _ = serve(stream, &s2, &b2, &r2, &m2);
                        }));
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            for c in conns {
                let _ = c.join();
            }
        });
        Server {
            port,
            stop,
            bytes,
            requests,
            accept: Some(accept),
        }
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}/__up", self.port)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.accept.take() {
            let _ = h.join();
        }
    }
}

/// Serve keep-alive POSTs on one connection: read the headers, discard
/// `Content-Length` body bytes, reply 200 with an empty body.
fn serve(
    mut s: TcpStream,
    stop: &AtomicBool,
    bytes: &AtomicU64,
    requests: &AtomicU64,
    mode: &Mode,
) -> io::Result<()> {
    s.set_nonblocking(false)?;
    s.set_read_timeout(Some(Duration::from_millis(200)))?;
    let mut buf = vec![0u8; 64 * 1024];
    let mut head = Vec::new();
    loop {
        // Headers.
        let body_len = loop {
            if let Some(pos) = head.windows(4).position(|w| w == b"\r\n\r\n") {
                let text = String::from_utf8_lossy(&head[..pos]).to_ascii_lowercase();
                let len = text
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .and_then(|v| v.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                head.drain(..pos + 4);
                break len;
            }
            match s.read(&mut buf) {
                Ok(0) => return Ok(()),
                Ok(n) => head.extend_from_slice(&buf[..n]),
                Err(e) if is_timeout(&e) => {
                    if stop.load(Ordering::Relaxed) {
                        return Ok(());
                    }
                }
                Err(e) => return Err(e),
            }
        };
        // Body: whatever is already buffered, then the rest from the socket.
        let mut remaining = body_len;
        let buffered = head.len().min(remaining);
        head.drain(..buffered);
        remaining -= buffered;
        bytes.fetch_add(buffered as u64, Ordering::Relaxed);
        while remaining > 0 {
            match s.read(&mut buf[..remaining.min(64 * 1024)]) {
                Ok(0) => return Ok(()),
                Ok(n) => {
                    remaining -= n;
                    bytes.fetch_add(n as u64, Ordering::Relaxed);
                }
                Err(e) if is_timeout(&e) => {
                    if stop.load(Ordering::Relaxed) {
                        return Ok(());
                    }
                }
                Err(e) => return Err(e),
            }
        }
        requests.fetch_add(1, Ordering::Relaxed);
        match mode {
            Mode::Ok200 => s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")?,
            Mode::NoReply => {}
            Mode::Redirect(to) => s.write_all(
                format!("HTTP/1.1 302 Found\r\nLocation: {to}\r\nContent-Length: 0\r\n\r\n")
                    .as_bytes(),
            )?,
        }
    }
}

fn is_timeout(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

#[test]
fn upload_load_sends_bytes_and_ends_within_the_time_box() {
    let server = Server::start();
    let stop = AtomicBool::new(false);
    let t = Instant::now();
    let sent = upload_load(&server.url(), 2, 2, &stop).unwrap();
    let took = t.elapsed();
    assert!(sent > 0, "no bytes sent");
    assert!(took < Duration::from_millis(3500), "took {took:?}");
    assert!(took >= Duration::from_millis(1500), "ended early: {took:?}");
    // The server saw at least the bytes of the requests that completed.
    assert!(server.bytes.load(Ordering::Relaxed) > 0);
}

#[test]
fn stop_flag_is_honoured_promptly() {
    let server = Server::start();
    let stop = AtomicBool::new(false);
    let t = Instant::now();
    let sent = std::thread::scope(|s| {
        let h = s.spawn(|| upload_load(&server.url(), 30, 3, &stop));
        std::thread::sleep(Duration::from_millis(400));
        stop.store(true, Ordering::Relaxed);
        h.join().unwrap().unwrap()
    });
    assert!(sent > 0);
    assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
}

#[test]
fn stop_flag_set_beforehand_sends_nothing_and_is_not_an_error() {
    let server = Server::start();
    let stop = AtomicBool::new(true);
    let sent = upload_load(&server.url(), 30, 2, &stop).unwrap();
    assert_eq!(sent, 0);
}

#[test]
fn closed_port_is_an_error_mentioning_connecting() {
    // Bind then drop to get a port nothing listens on.
    let port = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let stop = AtomicBool::new(false);
    let t = Instant::now();
    let e = upload_load(&format!("http://127.0.0.1:{port}/__up"), 5, 3, &stop).unwrap_err();
    let text = e.to_string().to_lowercase();
    assert!(text.contains("connect"), "{e}");
    assert!(t.elapsed() < Duration::from_secs(4), "{:?}", t.elapsed());
}

#[test]
fn bad_endpoint_is_invalid_input() {
    let stop = AtomicBool::new(false);
    let e = upload_load("ftp://127.0.0.1/up", 2, 1, &stop).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
}

/// Wait until the server has fully read at least `n` request bodies.
fn wait_for_bodies(server: &Server, n: u64) {
    let t = Instant::now();
    while server.requests.load(Ordering::Relaxed) < n {
        assert!(t.elapsed() < Duration::from_secs(10), "server saw no body");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_server_that_never_replies_cannot_stretch_the_run() {
    let server = Server::start_with(Mode::NoReply);
    let stop = AtomicBool::new(false);
    let t = Instant::now();
    let sent = upload_load(&server.url(), 2, 2, &stop).unwrap();
    let took = t.elapsed();
    assert!(sent > 0, "the bodies were still sent");
    // secs + at most a receive timeout and slack; with the response wait
    // cancelled at the deadline it is really about 2 s.
    assert!(took < Duration::from_secs(6), "took {took:?}");
    assert!(took >= Duration::from_millis(1500), "ended early: {took:?}");
}

#[test]
fn stop_while_waiting_for_the_response_returns_promptly() {
    let server = Server::start_with(Mode::NoReply);
    let stop = AtomicBool::new(false);
    let (sent, took_after_stop) = std::thread::scope(|s| {
        let h = s.spawn(|| upload_load(&server.url(), 30, 1, &stop));
        // The body is fully read, so the worker now waits for the answer.
        wait_for_bodies(&server, 1);
        std::thread::sleep(Duration::from_millis(300));
        let t = Instant::now();
        stop.store(true, Ordering::Relaxed);
        let sent = h.join().unwrap().unwrap();
        (sent, t.elapsed())
    });
    assert!(sent > 0);
    assert!(
        took_after_stop < Duration::from_secs(2),
        "{took_after_stop:?}"
    );
}

#[test]
fn a_redirect_is_never_followed_and_counts_as_a_failure() {
    // Something listens where the Location points; it must see nothing.
    let target = TcpListener::bind("127.0.0.1:0").unwrap();
    target.set_nonblocking(true).unwrap();
    let to = format!(
        "http://127.0.0.1:{}/elsewhere",
        target.local_addr().unwrap().port()
    );
    let server = Server::start_with(Mode::Redirect(to));
    let stop = AtomicBool::new(false);
    let e = upload_load(&server.url(), 5, 2, &stop).unwrap_err();
    let text = e.to_string().to_lowercase();
    assert!(text.contains("redirect"), "{e}");
    std::thread::sleep(Duration::from_millis(200));
    match target.accept() {
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
        other => panic!("the redirect target was contacted: {other:?}"),
    }
}

/// Scripted pinger: the first call (idle) answers `idle_ms`, later calls
/// (loaded) answer `loaded_ms`. Records every call. With `lost_takes` set,
/// every loaded echo is lost after that wait, like an ICMP timeout.
struct Scripted {
    idle_ms: f64,
    loaded_ms: f64,
    calls: RefCell<Vec<(String, u32, u32)>>,
    fail_on_call: Option<usize>,
    lost_takes: Option<Duration>,
    n: Cell<usize>,
}

impl Scripted {
    fn new(idle_ms: f64, loaded_ms: f64) -> Scripted {
        Scripted {
            idle_ms,
            loaded_ms,
            calls: RefCell::new(Vec::new()),
            fail_on_call: None,
            lost_takes: None,
            n: Cell::new(0),
        }
    }
}

impl Pinger for Scripted {
    fn ping(&self, host: &str, count: u32, interval_ms: u32) -> io::Result<Vec<Option<f64>>> {
        self.calls
            .borrow_mut()
            .push((host.to_string(), count, interval_ms));
        let i = self.n.get();
        self.n.set(i + 1);
        if self.fail_on_call == Some(i) {
            return Err(io::Error::other("scripted ping failure"));
        }
        if i == 0 {
            Ok(vec![Some(self.idle_ms); count as usize])
        } else if let Some(wait) = self.lost_takes {
            std::thread::sleep(wait * count);
            Ok(vec![None; count as usize])
        } else {
            Ok(vec![Some(self.loaded_ms); count as usize])
        }
    }
}

#[test]
fn bufferbloat_test_reports_idle_and_loaded_summaries() {
    let server = Server::start();
    let pinger = Scripted::new(10.0, 40.0);
    let r = bufferbloat_test(&pinger, &server.url(), "192.0.2.1", 2).unwrap();

    // Idle: one call of 2 s at 200 ms = 10 pings. Loaded: one echo per
    // call, paced at 200 ms for 2 s of wall-clock time, same target.
    let calls = pinger.calls.borrow();
    assert_eq!(calls[0], ("192.0.2.1".to_string(), 10, 200));
    assert!((10..=12).contains(&calls.len()), "{}", calls.len());
    assert!(calls[1..]
        .iter()
        .all(|c| *c == ("192.0.2.1".to_string(), 1, 200)));
    assert_eq!((r.idle.sent, r.idle.lost), (10, 0));
    assert!((9..=11).contains(&r.loaded.sent), "{}", r.loaded.sent);
    assert_eq!(r.loaded.lost, 0);
    assert_eq!((r.idle.median_ms, r.idle.p99_ms), (10.0, 10.0));
    assert_eq!((r.loaded.median_ms, r.loaded.p99_ms), (40.0, 40.0));
    assert_eq!(bloat_ms(&r), 30.0);
    assert_eq!(r.seconds, 2, "measured duration of the loaded phase");
    assert!(r.upload_bytes > 0);
    assert!(server.requests.load(Ordering::Relaxed) + server.bytes.load(Ordering::Relaxed) > 0);
}

#[test]
fn bufferbloat_test_idle_phase_is_capped_at_ten_seconds() {
    let server = Server::start();
    let mut pinger = Scripted::new(1.0, 2.0);
    pinger.fail_on_call = Some(1); // end right after the idle phase
    let _ = bufferbloat_test(&pinger, &server.url(), "192.0.2.1", 60);
    let calls = pinger.calls.borrow();
    assert_eq!(calls[0].1, 50, "10 s idle at 200 ms");
    assert_eq!(calls[1].1, 1, "loaded phase pings one echo at a time");
}

#[test]
fn lost_echoes_cannot_stretch_the_loaded_phase() {
    let server = Server::start();
    let mut pinger = Scripted::new(10.0, 40.0);
    // Every loaded echo is lost after 1 s, like an ICMP timeout.
    pinger.lost_takes = Some(Duration::from_secs(1));
    let t = Instant::now();
    let r = bufferbloat_test(&pinger, &server.url(), "192.0.2.1", 2).unwrap();
    let took = t.elapsed();
    // Loaded phase is time-bound: 2 s plus at most one 1 s wait, plus the
    // (instant) idle phase and slack. A count-bound phase would take 10 s.
    assert!(took < Duration::from_millis(4500), "took {took:?}");
    assert!(r.loaded.sent <= 3, "{}", r.loaded.sent);
    assert_eq!(r.loaded.sent, r.loaded.lost);
    assert!((2..=3).contains(&r.seconds), "{}", r.seconds);
}

#[test]
fn a_ping_error_stops_and_joins_the_uploader() {
    let server = Server::start();
    let mut pinger = Scripted::new(10.0, 40.0);
    pinger.fail_on_call = Some(1);
    let t = Instant::now();
    // 30 s of load requested: returning quickly proves the workers were
    // stopped and joined rather than left to run out their time.
    let e = bufferbloat_test(&pinger, &server.url(), "192.0.2.1", 30).unwrap_err();
    assert!(e.to_string().contains("scripted ping failure"), "{e}");
    assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
}

#[test]
fn an_unreachable_endpoint_fails_the_test_with_a_clear_error() {
    let port = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let pinger = Scripted::new(10.0, 40.0);
    let e = bufferbloat_test(
        &pinger,
        &format!("http://127.0.0.1:{port}/up"),
        "192.0.2.1",
        2,
    )
    .unwrap_err();
    assert!(e.to_string().to_lowercase().contains("connect"), "{e}");
}

#[test]
fn bad_endpoints_are_rejected_before_any_ping() {
    let pinger = Scripted::new(10.0, 40.0);
    for bad in [
        "http://user:pw@127.0.0.1/up",
        "http://[::1]/up",
        "http://h:1:2/",
    ] {
        let e = bufferbloat_test(&pinger, bad, "192.0.2.1", 2).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{bad}");
        assert!(!e.to_string().contains("pw"), "{e}");
    }
    assert!(pinger.calls.borrow().is_empty());
}
