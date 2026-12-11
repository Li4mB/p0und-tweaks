//! The opt-in bufferbloat test: upload load plus ping.
//!
//! Bufferbloat is the router's queue filling up when the uplink is
//! saturated. The test measures ping to a host beyond the router while the
//! uplink is idle, then again while [`upload_load`] fills it with zero-filled
//! HTTP POST bodies, and compares the 99th-percentile latencies.
//!
//! **Network use.** Upload traffic goes only to the one endpoint URL the
//! caller passes (the user's `network.toml`, run explicitly with
//! confirmation), and pings go only to the target host. Redirects are
//! disabled on every request (a `30x` answer is a failed request, never
//! followed), as are cookies, and no credentials are ever set, so traffic
//! cannot be steered to a host the user did not consent to. The bodies are
//! zeros; no file, hardware or personal data is read or sent. The uploader
//! uses WinHTTP (built into Windows, including its TLS), so no HTTP or TLS
//! crate is needed.
//!
//! **Proxy.** For non-loopback endpoints WinHTTP uses automatic proxy
//! detection (`WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY`), which can make WPAD or
//! PAC lookups on the local network before the upload starts. Those lookups
//! are Windows' own and carry no upload data; only the configured endpoint
//! (or the proxy Windows picks for it) receives upload traffic. Loopback
//! endpoints never use a proxy.
//!
//! **Stopping.** Workers run on scoped threads, so they are always joined
//! before [`upload_load`] or [`bufferbloat_test`] returns, including when the
//! ping fails. The stop flag and the deadline are checked between 256 KiB
//! body chunks and before waiting for a response, and a watcher in
//! [`upload_load`] additionally cancels any request still in a blocking
//! WinHTTP call (by closing its handle) as soon as the flag is set or the
//! deadline passes, normally within about 50 ms. Hard upper bound if that
//! cancellation did not work: `secs` plus at most one receive timeout (3 s)
//! plus one send timeout (5 s), set on the WinHTTP session.

use std::ffi::c_void;
use std::io;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use p0und_core::netcfg::{validate_endpoint_url, ParsedUrl};
use p0und_core::netstats::{summarize, BufferbloatResult};
use windows::core::PCWSTR;
use windows::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryHeaders,
    WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetOption, WinHttpSetTimeouts,
    WinHttpWriteData, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_ACCESS_TYPE_NO_PROXY,
    WINHTTP_AUTOLOGON_SECURITY_LEVEL_HIGH, WINHTTP_DISABLE_COOKIES, WINHTTP_DISABLE_REDIRECTS,
    WINHTTP_FLAG_SECURE, WINHTTP_OPEN_REQUEST_FLAGS, WINHTTP_OPTION_AUTOLOGON_POLICY,
    WINHTTP_OPTION_DISABLE_FEATURE, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
};

use crate::icmp::Pinger;

/// Bytes written per `WinHttpWriteData` call; the stop flag is checked
/// between chunks.
pub const CHUNK_BYTES: usize = 256 * 1024;
/// Bytes declared in each POST (`Content-Length`).
pub const REQUEST_BYTES: u64 = 8 * 1024 * 1024;
/// Upload workers used by [`bufferbloat_test`].
pub const DEFAULT_WORKERS: usize = 4;
/// Most workers [`upload_load`] starts.
pub const MAX_WORKERS: usize = 16;
/// Gap between pings in both phases.
pub const PING_INTERVAL_MS: u32 = 200;
/// Longest idle phase, in seconds.
pub const IDLE_SECONDS: u32 = 10;
/// WinHTTP send timeout in ms (also used for connect and name resolution).
pub const SEND_TIMEOUT_MS: i32 = 5_000;
/// WinHTTP receive timeout in ms.
pub const RECEIVE_TIMEOUT_MS: i32 = 3_000;
/// How often the watcher checks the stop flag and the deadline.
const WATCH_POLL: Duration = Duration::from_millis(20);

static ZEROS: [u8; CHUNK_BYTES] = [0; CHUNK_BYTES];

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// `localhost` or any IPv4 loopback address (not just `127.0.0.1`).
fn is_loopback(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host.parse::<Ipv4Addr>().is_ok_and(|ip| ip.is_loopback())
}

// ------------------------------------------------------------- handles

/// A WinHTTP handle, closed exactly once: by whoever calls [`Handle::close`]
/// first (the owner's drop, or the watcher cancelling a blocked call).
struct Handle {
    raw: *mut c_void,
    closed: AtomicBool,
}

// SAFETY: WinHTTP handles may be used and closed from any thread; closing a
// handle while another thread is blocked in a call on it cancels that call.
// Exactly-once closing is enforced by the `closed` flag.
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}

impl Handle {
    fn new(raw: *mut c_void) -> Option<Handle> {
        (!raw.is_null()).then_some(Handle {
            raw,
            closed: AtomicBool::new(false),
        })
    }

    fn close(&self) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            // SAFETY: the handle came from a WinHttp open/connect call and
            // the flag guarantees this runs once.
            let _ = unsafe { WinHttpCloseHandle(self.raw) };
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.close();
    }
}

fn last_error(what: &str) -> String {
    format!("{what}: {}", windows::core::Error::from_thread())
}

/// The requests currently in flight, so the watcher can cancel them.
#[derive(Default)]
struct InFlight(Mutex<Vec<Arc<Handle>>>);

impl InFlight {
    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Arc<Handle>>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn cancel_all(&self) {
        for h in self.lock().iter() {
            h.close();
        }
    }
}

/// Registers a request in [`InFlight`] for its lifetime.
struct Registered<'a> {
    inflight: &'a InFlight,
    request: Arc<Handle>,
}

impl<'a> Registered<'a> {
    fn new(inflight: &'a InFlight, request: Arc<Handle>) -> Registered<'a> {
        inflight.lock().push(Arc::clone(&request));
        Registered { inflight, request }
    }
}

impl Drop for Registered<'_> {
    fn drop(&mut self) {
        self.inflight
            .lock()
            .retain(|h| !Arc::ptr_eq(h, &self.request));
    }
}

/// A WinHTTP session and connection to one server.
struct Conn {
    // Field order is drop order: the connection closes before the session.
    connect: Handle,
    _session: Handle,
}

fn open_conn(url: &ParsedUrl) -> Result<Conn, String> {
    let agent = wide("p0und-bufferbloat");
    let access = if is_loopback(&url.host) {
        WINHTTP_ACCESS_TYPE_NO_PROXY
    } else {
        WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY
    };
    // SAFETY: `agent` is NUL-terminated and outlives the call; null proxy
    // arguments are valid for these access types.
    let session = Handle::new(unsafe {
        WinHttpOpen(
            PCWSTR(agent.as_ptr()),
            access,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        )
    })
    .ok_or_else(|| last_error("WinHttpOpen failed"))?;
    // resolve, connect, send, receive timeouts in ms.
    // SAFETY: the session handle is open.
    let _ = unsafe {
        WinHttpSetTimeouts(
            session.raw,
            SEND_TIMEOUT_MS,
            SEND_TIMEOUT_MS,
            SEND_TIMEOUT_MS,
            RECEIVE_TIMEOUT_MS,
        )
    };
    let host = wide(&url.host);
    // SAFETY: valid session, NUL-terminated host.
    let connect =
        Handle::new(unsafe { WinHttpConnect(session.raw, PCWSTR(host.as_ptr()), url.port, 0) })
            .ok_or_else(|| last_error(&format!("cannot connect to {}:{}", url.host, url.port)))?;
    Ok(Conn {
        _session: session,
        connect,
    })
}

// -------------------------------------------------------------- worker

/// How one worker ended.
enum WorkerEnd {
    /// Ran until the deadline, the stop flag or a request failure after
    /// sending data.
    Ran,
    /// Failed before it could put any load on the link (cannot connect, TLS
    /// failure, redirect answer on the first request).
    FailedImmediately(String),
}

/// Why one POST failed.
struct PostFail {
    msg: String,
    sent_any: bool,
    /// The server answered with a redirect, which is never followed.
    rejected: bool,
}

impl PostFail {
    fn new(msg: String, sent_any: bool) -> PostFail {
        PostFail {
            msg,
            sent_any,
            rejected: false,
        }
    }
}

/// Shared state of one `upload_load` run.
struct Run<'a> {
    url: &'a ParsedUrl,
    deadline: Instant,
    stop: &'a AtomicBool,
    total: AtomicU64,
    inflight: InFlight,
    finished_workers: AtomicUsize,
}

impl Run<'_> {
    fn should_end(&self) -> bool {
        self.stop.load(Ordering::Relaxed) || Instant::now() >= self.deadline
    }
}

/// HTTP status of a received response.
fn status_code(request: &Handle) -> Option<u32> {
    let mut status = 0u32;
    let mut len = size_of::<u32>() as u32;
    // SAFETY: `status` and `len` are valid for the 4 bytes requested.
    unsafe {
        WinHttpQueryHeaders(
            request.raw,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&raw mut status).cast()),
            &mut len,
            std::ptr::null_mut(),
        )
    }
    .ok()
    .map(|()| status)
}

/// One POST of [`REQUEST_BYTES`] zeros. Adds each chunk to the run total.
/// `Ok(())` means the request ran to the end, was stopped, or was cancelled
/// because the run ended.
fn post_once(conn: &Conn, run: &Run<'_>) -> Result<(), PostFail> {
    let url = run.url;
    let verb = wide("POST");
    let path = wide(&url.path);
    let flags = if url.secure {
        WINHTTP_FLAG_SECURE
    } else {
        WINHTTP_OPEN_REQUEST_FLAGS(0)
    };
    // SAFETY: valid connection handle and NUL-terminated strings; a null
    // version selects HTTP/1.1, a null accept-types list is allowed.
    let request = Handle::new(unsafe {
        WinHttpOpenRequest(
            conn.connect.raw,
            PCWSTR(verb.as_ptr()),
            PCWSTR(path.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            flags,
        )
    })
    .ok_or_else(|| PostFail::new(last_error("WinHttpOpenRequest failed"), false))?;
    let guard = Registered::new(&run.inflight, Arc::new(request));
    let request = &*guard.request;

    // Never follow a redirect and never keep cookies: traffic may only go to
    // the endpoint the user configured. No credentials are ever set, and
    // automatic logon with the user's Windows identity is refused.
    let features = (WINHTTP_DISABLE_REDIRECTS | WINHTTP_DISABLE_COOKIES).to_ne_bytes();
    // SAFETY: valid request handle; the buffer is a DWORD as the option
    // requires.
    unsafe {
        WinHttpSetOption(
            Some(request.raw.cast_const()),
            WINHTTP_OPTION_DISABLE_FEATURE,
            Some(&features),
        )
    }
    .map_err(|e| {
        PostFail::new(
            format!("cannot disable redirects for the upload request: {e}"),
            false,
        )
    })?;
    let policy = WINHTTP_AUTOLOGON_SECURITY_LEVEL_HIGH.to_ne_bytes();
    // SAFETY: as above. Best effort: failure only means the default policy.
    let _ = unsafe {
        WinHttpSetOption(
            Some(request.raw.cast_const()),
            WINHTTP_OPTION_AUTOLOGON_POLICY,
            Some(&policy),
        )
    };

    // A failure that happens because the run is ending (the watcher closed
    // the handle) is not a failure of the endpoint.
    let ending = |fail: PostFail| -> Result<(), PostFail> {
        if run.should_end() {
            Ok(())
        } else {
            Err(fail)
        }
    };

    let headers: Vec<u16> = "Content-Type: application/octet-stream\r\n"
        .encode_utf16()
        .collect();
    // SAFETY: valid request handle; no optional data, total length declared
    // up front and then written with WinHttpWriteData.
    let sent = unsafe {
        WinHttpSendRequest(
            request.raw,
            Some(&headers),
            None,
            0,
            REQUEST_BYTES as u32,
            0,
        )
    };
    if let Err(e) = sent {
        return ending(PostFail::new(
            format!("cannot connect to {}:{}: {e}", url.host, url.port),
            false,
        ));
    }

    let mut sent_any = false;
    let mut remaining = REQUEST_BYTES as usize;
    while remaining > 0 {
        if run.should_end() {
            // Abandon the half-sent request; closing the handle drops the
            // connection.
            return Ok(());
        }
        let n = remaining.min(CHUNK_BYTES);
        let mut written = 0u32;
        // SAFETY: `ZEROS` is valid for `n <= CHUNK_BYTES` bytes.
        let r = unsafe {
            WinHttpWriteData(
                request.raw,
                Some(ZEROS.as_ptr().cast()),
                n as u32,
                &mut written,
            )
        };
        if let Err(e) = r {
            return ending(PostFail::new(
                format!("upload to {} failed: {e}", url.host),
                sent_any,
            ));
        }
        run.total.fetch_add(u64::from(written), Ordering::Relaxed);
        sent_any |= written > 0;
        remaining -= written as usize;
        if written == 0 {
            return ending(PostFail::new(
                format!("upload to {} made no progress", url.host),
                sent_any,
            ));
        }
    }

    // Waiting for the answer is pointless once the run is over, and can
    // block for the receive timeout.
    if run.should_end() {
        return Ok(());
    }
    // SAFETY: valid request handle with its body fully written.
    if unsafe { WinHttpReceiveResponse(request.raw, std::ptr::null_mut()) }.is_err() {
        // Timeout, reset or cancelled: the load was sent either way.
        return Ok(());
    }
    match status_code(request) {
        Some(code @ 300..=399) => Err(PostFail {
            msg: format!(
                "the endpoint {}:{} answered with redirect status {code}; \
                 redirects are never followed",
                url.host, url.port
            ),
            sent_any,
            rejected: true,
        }),
        _ => Ok(()),
    }
}

struct FinishGuard<'a>(&'a AtomicUsize);

impl Drop for FinishGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::Release);
    }
}

fn worker(run: &Run<'_>) -> WorkerEnd {
    let _finished = FinishGuard(&run.finished_workers);
    let conn = match open_conn(run.url) {
        Ok(c) => c,
        Err(m) => return WorkerEnd::FailedImmediately(m),
    };
    let mut first = true;
    while !run.should_end() {
        match post_once(&conn, run) {
            Ok(()) => first = false,
            Err(f) => {
                return if first && (!f.sent_any || f.rejected) {
                    WorkerEnd::FailedImmediately(f.msg)
                } else {
                    WorkerEnd::Ran
                };
            }
        }
    }
    WorkerEnd::Ran
}

/// Saturate the upload for up to `secs` seconds with `workers` threads
/// (clamped to 1..=16) POSTing zero-filled bodies to `endpoint` (`http://`
/// or `https://`, validated by `validate_endpoint_url`). Returns the total
/// bytes sent.
///
/// Returns when `stop` is set or `secs` have passed, normally within about
/// 50 ms of either (see the module docs for the hard bound). A worker whose
/// request fails ends quietly; the call fails only if every worker failed
/// before putting load on the link (nothing listens at the endpoint, TLS
/// failed, or the endpoint answered with a redirect), with the first
/// worker's message. Redirects are never followed.
pub fn upload_load(
    endpoint: &str,
    secs: u32,
    workers: usize,
    stop: &AtomicBool,
) -> io::Result<u64> {
    let url = validate_endpoint_url(endpoint)
        .map_err(|m| io::Error::new(io::ErrorKind::InvalidInput, m))?;
    let workers = workers.clamp(1, MAX_WORKERS);
    let run = Run {
        url: &url,
        deadline: Instant::now() + Duration::from_secs(u64::from(secs)),
        stop,
        total: AtomicU64::new(0),
        inflight: InFlight::default(),
        finished_workers: AtomicUsize::new(0),
    };
    let ends: Vec<WorkerEnd> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..workers).map(|_| s.spawn(|| worker(&run))).collect();
        // Watcher: when the run should end, cancel any request that is
        // blocked inside WinHTTP so the workers return at once.
        while run.finished_workers.load(Ordering::Acquire) < workers {
            if run.should_end() {
                run.inflight.cancel_all();
            }
            std::thread::sleep(WATCH_POLL);
        }
        handles
            .into_iter()
            .map(|h| {
                h.join().unwrap_or_else(|_| {
                    WorkerEnd::FailedImmediately("upload worker panicked".into())
                })
            })
            .collect()
    });
    let mut first_failure = None;
    let mut failed = 0;
    for e in ends {
        if let WorkerEnd::FailedImmediately(m) = e {
            failed += 1;
            first_failure.get_or_insert(m);
        }
    }
    match first_failure {
        Some(m) if failed == workers => Err(io::Error::new(
            io::ErrorKind::ConnectionRefused,
            format!("the upload test could not start: {m}"),
        )),
        _ => Ok(run.total.load(Ordering::Relaxed)),
    }
}

// ------------------------------------------------------- the whole test

/// Run the bufferbloat test against `endpoint`, pinging `target`.
///
/// Phase 1 pings idle for `min(10, secs)` seconds worth of pings (one per
/// 200 ms). Phase 2 starts [`upload_load`] with four workers and pings one
/// echo at a time, one per 200 ms, for `secs` seconds of wall-clock time
/// from the moment the load starts: it is time-bound, not count-bound, so a
/// lost echo (which waits for the ICMP timeout) cannot stretch it by more
/// than that one wait. No echo is sent once the load has ended. The
/// returned `seconds` is the measured duration of the loaded phase. The
/// uploader is stopped and joined on every path, including a ping error.
pub fn bufferbloat_test(
    pinger: &dyn Pinger,
    endpoint: &str,
    target: &str,
    secs: u32,
) -> io::Result<BufferbloatResult> {
    validate_endpoint_url(endpoint).map_err(|m| io::Error::new(io::ErrorKind::InvalidInput, m))?;
    let per_sec = 1000 / PING_INTERVAL_MS;
    let idle_count = (secs.min(IDLE_SECONDS) * per_sec).max(1);
    let idle = pinger.ping(target, idle_count, PING_INTERVAL_MS)?;

    let stop = AtomicBool::new(false);
    let load_active = AtomicBool::new(true);
    let window = Duration::from_secs(u64::from(secs));
    let tick = Duration::from_millis(u64::from(PING_INTERVAL_MS));
    let (loaded, ping_error, upload, loaded_for) = std::thread::scope(|s| {
        let uploader = s.spawn(|| {
            let r = upload_load(endpoint, secs, DEFAULT_WORKERS, &stop);
            load_active.store(false, Ordering::Release);
            r
        });
        let started = Instant::now();
        let mut next = started;
        let mut rtts: Vec<Option<f64>> = Vec::new();
        let mut ping_error = None;
        while started.elapsed() < window && load_active.load(Ordering::Acquire) {
            match pinger.ping(target, 1, PING_INTERVAL_MS) {
                Ok(r) => rtts.extend(r),
                Err(e) => {
                    ping_error = Some(e);
                    break;
                }
            }
            next += tick;
            if let Some(wait) = next.checked_duration_since(Instant::now()) {
                std::thread::sleep(wait.min(window.saturating_sub(started.elapsed())));
            }
        }
        let loaded_for = started.elapsed();
        stop.store(true, Ordering::Relaxed);
        let upload = uploader
            .join()
            .unwrap_or_else(|_| Err(io::Error::other("the upload thread panicked")));
        (rtts, ping_error, upload, loaded_for)
    });
    if let Some(e) = ping_error {
        return Err(e);
    }
    let upload_bytes = upload?;
    if upload_bytes == 0 {
        // Without any load the loaded numbers say nothing about bufferbloat,
        // and would read as a misleading "no bufferbloat detected".
        return Err(io::Error::new(
            io::ErrorKind::ConnectionRefused,
            "the upload test sent no data: could not connect to the endpoint in time",
        ));
    }
    Ok(BufferbloatResult {
        idle: summarize(&idle),
        loaded: summarize(&loaded),
        upload_bytes,
        seconds: loaded_for.as_secs_f64().round() as u32,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_hosts() {
        for h in ["localhost", "LOCALHOST", "127.0.0.1", "127.1.2.3"] {
            assert!(is_loopback(h), "{h}");
        }
        for h in [
            "127.evil.example",
            "127.0.0.1.evil.net",
            "128.0.0.1",
            "10.0.0.1",
            "1.1.1.1",
            "localhost.evil.net",
        ] {
            assert!(!is_loopback(h), "{h}");
        }
    }
}
