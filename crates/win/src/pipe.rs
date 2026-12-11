//! Named pipe transport between the elevated agent and the UI/CLI.
//!
//! Line framing: each message is one line of UTF-8 ending in `\n` (see
//! `p0und_core::ipc`). The pipe is byte-mode, local only
//! (`PIPE_REJECT_REMOTE_CLIENTS`) and its DACL grants access to the current
//! user's SID alone. The server creates the first instance with
//! `FILE_FLAG_FIRST_PIPE_INSTANCE`, so a second agent, or another process
//! squatting on the name, makes `bind` fail with `AddrInUse`.
//!
//! All handles are overlapped. Every overlapped operation is started and
//! finished inside a single call of [`run_overlapped`], which owns the
//! `OVERLAPPED` on its stack and borrows the data buffer for its whole
//! duration; on timeout or error it cancels the operation and waits for it
//! to finish before returning, so the kernel never writes into memory that
//! has gone away.
//!
//! The current user's SID comes from the current-process token
//! pseudo-handle; no process handle is opened here (the open-process call is
//! confined to `proc.rs`).

use std::ffi::c_void;
use std::io;
use std::time::{Duration, Instant};

use p0und_core::ipc::{decode, encode, Request, Response, MAX_LINE_BYTES};

use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, LocalFree, ERROR_ACCESS_DENIED, ERROR_BROKEN_PIPE, ERROR_GEN_FAILURE,
    ERROR_INSUFFICIENT_BUFFER, ERROR_IO_PENDING, ERROR_NO_DATA, ERROR_OPERATION_ABORTED,
    ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, ERROR_PIPE_NOT_CONNECTED, GENERIC_READ, GENERIC_WRITE,
    HANDLE, HLOCAL, WAIT_OBJECT_0, WAIT_TIMEOUT, WIN32_ERROR,
};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{
    GetTokenInformation, TokenUser, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_USER,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_FLAGS_AND_ATTRIBUTES, FILE_FLAG_FIRST_PIPE_INSTANCE,
    FILE_FLAG_OVERLAPPED, FILE_SHARE_NONE, OPEN_EXISTING, PIPE_ACCESS_DUPLEX,
    SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, WaitNamedPipeW, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};
use windows::Win32::System::Threading::{CreateEventW, ResetEvent, WaitForSingleObject, INFINITE};
use windows::Win32::System::WindowsProgramming::GetUserNameW;
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

/// In and out buffer size of each pipe instance.
const PIPE_BUFFER_BYTES: u32 = 64 * 1024;
/// Bytes requested per `ReadFile`.
const READ_CHUNK: usize = 64 * 1024;
/// How long `connect` keeps retrying while all instances are busy.
const CONNECT_BUSY_WAIT: Duration = Duration::from_secs(2);
/// A peer that stops reading must not block a writer forever.
const WRITE_TIMEOUT_MS: u32 = 10_000;

// ---------------------------------------------------------------- helpers

/// Owns a kernel handle and closes it on drop.
#[derive(Debug)]
struct OwnedHandle(HANDLE);

// SAFETY: a kernel handle is a process-wide token, usable from any thread;
// this wrapper gives out no aliasing references to memory.
unsafe impl Send for OwnedHandle {}

impl OwnedHandle {
    /// Wrap a handle that may be invalid (null or INVALID_HANDLE_VALUE),
    /// turning an invalid one into the last OS error.
    fn checked(h: HANDLE) -> io::Result<OwnedHandle> {
        if h.is_invalid() {
            Err(io::Error::last_os_error())
        } else {
            Ok(OwnedHandle(h))
        }
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: we own this valid handle and close it exactly once.
        // Nothing useful can be done if closing fails.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Manual-reset, initially unsignalled, unnamed event.
fn new_event() -> io::Result<OwnedHandle> {
    // SAFETY: plain call with no pointers; the handle is owned at once.
    let h = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.map_err(win_err)?;
    Ok(OwnedHandle(h))
}

/// Memory returned by a Win32 allocator that must go back via `LocalFree`.
struct LocalBox(*mut c_void);

// SAFETY: an exclusively owned heap block with no thread affinity; it is
// only read (by API calls) and freed once.
unsafe impl Send for LocalBox {}

impl Drop for LocalBox {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the pointer came from a LocalAlloc-based API and is
            // freed exactly once.
            let _ = unsafe { LocalFree(Some(HLOCAL(self.0))) };
        }
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn os_error(code: WIN32_ERROR) -> io::Error {
    io::Error::from_raw_os_error(code.0 as i32)
}

/// The Win32 error code inside an HRESULT from `HRESULT_FROM_WIN32`, if any.
fn win32_code(e: &windows::core::Error) -> Option<WIN32_ERROR> {
    let hr = e.code().0 as u32;
    (hr & 0xFFFF_0000 == 0x8007_0000).then_some(WIN32_ERROR(hr & 0xFFFF))
}

/// Map to an `io::Error` with the raw OS code where there is one, so
/// `kind()` is meaningful (for example `NotFound` for a missing pipe).
fn win_err(e: windows::core::Error) -> io::Error {
    match win32_code(&e) {
        Some(code) => os_error(code),
        None => io::Error::other(e),
    }
}

fn utf16_until_nul(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// Run one overlapped operation on `handle` to completion, cancellation or
/// error, never leaving it pending.
///
/// `start` receives the `OVERLAPPED` to pass to the API. Any buffer it hands
/// to the kernel must be borrowed for the duration of this call (the caller
/// guarantees that by capturing it in the closure).
///
/// Returns `Ok(Some(bytes))` when the operation completed, `Ok(None)` when
/// `timeout_ms` passed first (the operation was cancelled and has finished),
/// and `Err(code)` with the Win32 error otherwise.
fn run_overlapped(
    handle: HANDLE,
    event: &OwnedHandle,
    timeout_ms: u32,
    start: impl FnOnce(*mut OVERLAPPED) -> windows::core::Result<()>,
) -> Result<Option<u32>, WIN32_ERROR> {
    // SAFETY: `event` is a valid event handle we own.
    unsafe { ResetEvent(event.0) }.map_err(|e| win32_code(&e).unwrap_or(ERROR_GEN_FAILURE))?;
    let mut ov = OVERLAPPED {
        hEvent: event.0,
        ..Default::default()
    };
    let ov_ptr: *mut OVERLAPPED = &mut ov;
    let mut n = 0u32;

    match start(ov_ptr) {
        Ok(()) => {}
        Err(e) => match win32_code(&e) {
            Some(code) if code == ERROR_IO_PENDING => {}
            // The operation never started: nothing is pending.
            Some(code) => return Err(code),
            None => return Err(ERROR_GEN_FAILURE),
        },
    }

    // Pending (or already complete; the event is then signalled).
    // SAFETY: `event` is valid.
    let waited = unsafe { WaitForSingleObject(event.0, timeout_ms) };
    if waited == WAIT_OBJECT_0 {
        // SAFETY: `ov` is the OVERLAPPED of the operation on `handle` and is
        // still alive; the operation is complete so this does not block.
        return match unsafe { GetOverlappedResult(handle, ov_ptr, &mut n, false) } {
            Ok(()) => Ok(Some(n)),
            Err(e) => Err(win32_code(&e).unwrap_or(ERROR_GEN_FAILURE)),
        };
    }

    // Timeout or wait failure: cancel, then wait for the operation to be
    // fully finished before `ov` and the buffer go out of scope.
    // SAFETY: `ov` identifies our own operation on `handle`. A failure
    // (ERROR_NOT_FOUND) only means it already completed.
    let _ = unsafe { CancelIoEx(handle, Some(ov_ptr)) };
    // SAFETY: as above; bWait = TRUE blocks until the operation is done.
    let finished = unsafe { GetOverlappedResult(handle, ov_ptr, &mut n, true) };
    match finished {
        // It completed after all (raced with the timeout): keep the result.
        Ok(()) => Ok(Some(n)),
        Err(e) => match win32_code(&e) {
            Some(code) if code == ERROR_OPERATION_ABORTED && waited == WAIT_TIMEOUT => Ok(None),
            Some(code) => Err(code),
            None => Err(ERROR_GEN_FAILURE),
        },
    }
}

// ------------------------------------------------------------- identity

/// `\\.\pipe\p0und-<username>`, the username limited to `[A-Za-z0-9_.-]`
/// (anything else becomes `_`).
pub fn default_pipe_name() -> String {
    format!(r"\\.\pipe\p0und-{}", sanitize_user(&current_user_name()))
}

fn current_user_name() -> String {
    // UNLEN + 1.
    let mut buf = [0u16; 257];
    let mut len = buf.len() as u32;
    // SAFETY: `buf` has room for `len` UTF-16 units.
    match unsafe { GetUserNameW(Some(PWSTR(buf.as_mut_ptr())), &mut len) } {
        Ok(()) => utf16_until_nul(&buf),
        Err(_) => std::env::var("USERNAME").unwrap_or_default(),
    }
}

fn sanitize_user(name: &str) -> String {
    if name.is_empty() {
        return "_".to_string();
    }
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// SDDL for a protected DACL with one ACE granting `GENERIC_ALL` to `sid`
/// and nobody else (no inherited ACEs, no Administrators, no SYSTEM).
pub fn sddl_for_sid(sid: &str) -> String {
    format!("D:P(A;;GA;;;{sid})")
}

/// Pseudo-handle for the current process token (what the SDK's inline
/// `GetCurrentProcessToken()` returns). Needs no opening and no closing.
pub(crate) const CURRENT_PROCESS_TOKEN: HANDLE = HANDLE(-4isize as *mut c_void);

/// The current user's SID as a string such as `S-1-5-21-...-1001`.
///
/// Read from the current-process token pseudo-handle with
/// `GetTokenInformation(TokenUser)`; nothing is opened. For an elevated
/// admin this is the same user SID as the unelevated session.
pub fn current_user_sid_string() -> io::Result<String> {
    let mut needed = 0u32;
    // SAFETY: size query with no buffer; `needed` receives the size.
    match unsafe { GetTokenInformation(CURRENT_PROCESS_TOKEN, TokenUser, None, 0, &mut needed) } {
        Ok(()) => return Err(io::Error::other("token user size query returned no size")),
        Err(e) if win32_code(&e) == Some(ERROR_INSUFFICIENT_BUFFER) => {}
        Err(e) => return Err(win_err(e)),
    }
    // u64 storage keeps TOKEN_USER (pointer-aligned) correctly aligned.
    let mut storage = vec![0u64; (needed as usize).div_ceil(8)];
    // SAFETY: `storage` holds at least `needed` bytes and is 8-aligned.
    unsafe {
        GetTokenInformation(
            CURRENT_PROCESS_TOKEN,
            TokenUser,
            Some(storage.as_mut_ptr().cast()),
            needed,
            &mut needed,
        )
    }
    .map_err(win_err)?;
    // SAFETY: the call filled `storage` with a TOKEN_USER whose SID pointer
    // points inside `storage`, which outlives this use.
    let sid = unsafe { (*storage.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    let mut text = PWSTR::null();
    // SAFETY: `sid` is valid; `text` receives a LocalAlloc'd string.
    unsafe { ConvertSidToStringSidW(sid, &mut text) }.map_err(win_err)?;
    let owned = LocalBox(text.0.cast());
    // SAFETY: `text` is a NUL-terminated wide string, freed by `owned` after.
    let s = unsafe { text.to_string() }
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()));
    drop(owned);
    s
}

/// Self-relative security descriptor parsed from SDDL, freed on drop.
struct SecurityDescriptor(LocalBox);

impl SecurityDescriptor {
    fn from_sddl(sddl: &str) -> io::Result<SecurityDescriptor> {
        let w = wide(sddl);
        let mut psd = PSECURITY_DESCRIPTOR::default();
        // SAFETY: `w` is NUL-terminated; `psd` receives a LocalAlloc'd
        // descriptor that we own from here on.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(w.as_ptr()),
                SDDL_REVISION_1,
                &mut psd,
                None,
            )
        }
        .map_err(win_err)?;
        Ok(SecurityDescriptor(LocalBox(psd.0)))
    }
}

// --------------------------------------------------------------- server

/// Listening end. Owns the security descriptor and the next pipe instance.
pub struct PipeServer {
    path: Vec<u16>,
    sd: SecurityDescriptor,
    /// Instance waiting for the next client; `None` only if re-creating it
    /// failed, in which case the next accept tries again.
    next: Option<OwnedHandle>,
    event: OwnedHandle,
}

impl PipeServer {
    /// Create the first instance of `pipe_path`, restricted to the current
    /// user. `AddrInUse` if any instance of that name already exists.
    pub fn bind(pipe_path: &str) -> io::Result<PipeServer> {
        let sd = SecurityDescriptor::from_sddl(&sddl_for_sid(&current_user_sid_string()?))?;
        let path = wide(pipe_path);
        let first = match create_instance(&path, &sd, true) {
            Ok(h) => h,
            Err(e)
                if e.raw_os_error() == Some(ERROR_ACCESS_DENIED.0 as i32)
                    || e.raw_os_error() == Some(ERROR_PIPE_BUSY.0 as i32) =>
            {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    format!("pipe {pipe_path} is already owned by another process ({e})"),
                ));
            }
            Err(e) => return Err(e),
        };
        Ok(PipeServer {
            path,
            sd,
            next: Some(first),
            event: new_event()?,
        })
    }

    /// Wait up to `timeout_ms` for a client. `Ok(None)` on timeout; the
    /// pending connect is cancelled and finished before returning.
    pub fn accept_timeout(&mut self, timeout_ms: u32) -> io::Result<Option<PipeConn>> {
        if self.next.is_none() {
            self.next = Some(create_instance(&self.path, &self.sd, false)?);
        }
        let handle = self.next.as_ref().map(|h| h.0).unwrap_or_default();
        // SAFETY (inside the closure): `handle` is our open pipe instance and
        // the OVERLAPPED pointer is owned by `run_overlapped`.
        let r = run_overlapped(handle, &self.event, timeout_ms, |ov| unsafe {
            ConnectNamedPipe(handle, Some(ov))
        });
        match r {
            Ok(Some(_)) => {}
            Err(code) if code == ERROR_PIPE_CONNECTED => {}
            Ok(None) => return Ok(None),
            Err(code) if code == ERROR_NO_DATA => {
                // A client connected and already went away. Reset this same
                // instance to listening; closing it instead could briefly
                // leave the name unowned for a squatter.
                // SAFETY: `handle` is our open pipe instance, no I/O pending.
                unsafe { DisconnectNamedPipe(handle) }.map_err(win_err)?;
                return Ok(None);
            }
            Err(code) => return Err(os_error(code)),
        }
        let conn = self.next.take().map(PipeConn::new).transpose()?;
        // Have an instance listening again right away; if that fails, the
        // next accept retries.
        self.next = create_instance(&self.path, &self.sd, false).ok();
        conn.map(Some)
            .ok_or_else(|| io::Error::other("pipe instance missing"))
    }

    /// Block until a client connects.
    pub fn accept(&mut self) -> io::Result<PipeConn> {
        loop {
            if let Some(c) = self.accept_timeout(INFINITE)? {
                return Ok(c);
            }
        }
    }
}

fn create_instance(path: &[u16], sd: &SecurityDescriptor, first: bool) -> io::Result<OwnedHandle> {
    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0 .0,
        bInheritHandle: false.into(),
    };
    let mut open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
    if first {
        open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    }
    // SAFETY: `path` is NUL-terminated; `sa` and the descriptor it points to
    // live until the call returns. The handle is owned at once.
    let h = unsafe {
        CreateNamedPipeW(
            PCWSTR(path.as_ptr()),
            open_mode,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            PIPE_BUFFER_BYTES,
            PIPE_BUFFER_BYTES,
            0,
            Some(&sa),
        )
    };
    OwnedHandle::checked(h)
}

// --------------------------------------------------------------- client

/// Connect to a server at `pipe_path`. If every instance is busy, waits up
/// to about two seconds for one. A missing pipe (agent not running) is the
/// OS error, kind `NotFound`.
pub fn connect(pipe_path: &str) -> io::Result<PipeConn> {
    let path = wide(pipe_path);
    let deadline = Instant::now() + CONNECT_BUSY_WAIT;
    loop {
        // SAFETY: `path` is NUL-terminated; the handle is owned at once.
        // SQOS identification: the server may identify but not impersonate us.
        let r = unsafe {
            CreateFileW(
                PCWSTR(path.as_ptr()),
                (GENERIC_READ | GENERIC_WRITE).0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED
                    | FILE_FLAGS_AND_ATTRIBUTES(
                        SECURITY_SQOS_PRESENT.0 | SECURITY_IDENTIFICATION.0,
                    ),
                None,
            )
        };
        match r {
            Ok(h) => return PipeConn::new(OwnedHandle(h)),
            Err(e) if win32_code(&e) == Some(ERROR_PIPE_BUSY) => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(win_err(e));
                }
                let ms = left.as_millis().clamp(1, u32::MAX as u128) as u32;
                // SAFETY: `path` is NUL-terminated. The result does not
                // matter: we retry the open either way.
                let _ = unsafe { WaitNamedPipeW(PCWSTR(path.as_ptr()), ms) };
            }
            Err(e) => return Err(win_err(e)),
        }
    }
}

/// Send one request to the agent on `pipe_path` and read one reply line,
/// waiting at most `wait_ms` for the reply. This is the one IPC client used
/// by the CLI and the UI.
///
/// Errors keep their `io::ErrorKind`: `NotFound` when no agent owns the pipe,
/// `TimedOut` when it does not answer in time, `InvalidData` for a reply that
/// does not decode.
pub fn request(pipe_path: &str, req: &Request, wait_ms: u32) -> io::Result<Response> {
    let mut conn = connect(pipe_path)?;
    conn.send_line(&encode(req))?;
    let line = conn
        .recv_line_timeout(wait_ms)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "the agent did not answer"))?;
    decode(&line).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
}

// ----------------------------------------------------------- connection

/// One end of a connected pipe (server or client side), framing lines.
pub struct PipeConn {
    handle: OwnedHandle,
    event: OwnedHandle,
    /// Bytes received but not yet returned as a line.
    buf: Vec<u8>,
    /// Read target, allocated on first receive and reused.
    chunk: Vec<u8>,
    /// Set after a framing violation or end of stream; the connection is
    /// then unusable.
    dead: bool,
}

impl PipeConn {
    fn new(handle: OwnedHandle) -> io::Result<PipeConn> {
        Ok(PipeConn {
            handle,
            event: new_event()?,
            buf: Vec::new(),
            chunk: Vec::new(),
            dead: false,
        })
    }

    fn check_alive(&self) -> io::Result<()> {
        if self.dead {
            Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "connection closed after a framing error or end of stream",
            ))
        } else {
            Ok(())
        }
    }

    /// Write `line` plus `\n`. `InvalidInput` if `line` contains a newline
    /// or exceeds `MAX_LINE_BYTES`; `TimedOut` if the peer does not read
    /// for ten seconds.
    pub fn send_line(&mut self, line: &str) -> io::Result<()> {
        self.check_alive()?;
        if line.contains('\n') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "line contains a newline",
            ));
        }
        if line.len() > MAX_LINE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("line of {} bytes exceeds {MAX_LINE_BYTES}", line.len()),
            ));
        }
        let mut data = Vec::with_capacity(line.len() + 1);
        data.extend_from_slice(line.as_bytes());
        data.push(b'\n');

        let handle = self.handle.0;
        let mut sent = 0;
        while sent < data.len() {
            let chunk = &data[sent..];
            // SAFETY (inside the closure): `chunk` is borrowed for the whole
            // `run_overlapped` call, which finishes the operation.
            let r = run_overlapped(handle, &self.event, WRITE_TIMEOUT_MS, |ov| unsafe {
                WriteFile(handle, Some(chunk), None, Some(ov))
            });
            match r {
                Ok(Some(0)) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "pipe wrote 0 bytes",
                    ))
                }
                Ok(Some(n)) => sent += n as usize,
                Ok(None) => {
                    // A partial line may have gone out; the stream is unusable.
                    self.dead = true;
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "peer did not read the line in time",
                    ));
                }
                Err(code) => {
                    self.dead = true;
                    return Err(os_error(code));
                }
            }
        }
        Ok(())
    }

    /// Block until a full line arrives. `UnexpectedEof` when the peer has
    /// closed; `InvalidData` for an over-long line (the connection is then
    /// dead) or invalid UTF-8.
    pub fn recv_line(&mut self) -> io::Result<String> {
        match self.recv_inner(None)? {
            Some(line) => Ok(line),
            None => Err(io::Error::other("infinite wait returned no line")),
        }
    }

    /// Like [`recv_line`](Self::recv_line) but gives up after `timeout_ms`
    /// with `Ok(None)`. Bytes of a partial line are kept for the next call.
    pub fn recv_line_timeout(&mut self, timeout_ms: u32) -> io::Result<Option<String>> {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms.into());
        self.recv_inner(Some(deadline))
    }

    fn recv_inner(&mut self, deadline: Option<Instant>) -> io::Result<Option<String>> {
        self.check_alive()?;
        let mut scanned = 0;
        loop {
            if let Some(pos) = self.buf[scanned..].iter().position(|&b| b == b'\n') {
                let pos = scanned + pos;
                let mut line: Vec<u8> = self.buf.drain(..=pos).collect();
                line.pop(); // '\n'
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                if line.len() > MAX_LINE_BYTES {
                    return Err(self.too_long());
                }
                return String::from_utf8(line).map(Some).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "line is not valid UTF-8")
                });
            }
            scanned = self.buf.len();
            // No newline yet. Allow one byte for a '\r' before the '\n'.
            if self.buf.len() > MAX_LINE_BYTES + 1 {
                return Err(self.too_long());
            }

            let timeout_ms = match deadline {
                None => INFINITE,
                Some(d) => {
                    let left = d.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Ok(None);
                    }
                    // Below INFINITE so a huge timeout never means "forever".
                    left.as_millis().clamp(1, (INFINITE - 1) as u128) as u32
                }
            };

            if self.chunk.is_empty() {
                self.chunk = vec![0u8; READ_CHUNK];
            }
            let handle = self.handle.0;
            let chunk = self.chunk.as_mut_slice();
            // SAFETY (inside the closure): `chunk` is borrowed for the whole
            // `run_overlapped` call, which finishes the operation.
            let r = run_overlapped(handle, &self.event, timeout_ms, |ov| unsafe {
                ReadFile(handle, Some(chunk), None, Some(ov))
            });
            match r {
                Ok(Some(n)) => self.buf.extend_from_slice(&self.chunk[..n as usize]),
                Ok(None) => return Ok(None),
                Err(code) if code == ERROR_BROKEN_PIPE || code == ERROR_PIPE_NOT_CONNECTED => {
                    self.dead = true;
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "peer closed the pipe",
                    ));
                }
                Err(code) => {
                    self.dead = true;
                    return Err(os_error(code));
                }
            }
        }
    }

    fn too_long(&mut self) -> io::Error {
        self.dead = true;
        self.buf = Vec::new();
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("line exceeds {MAX_LINE_BYTES} bytes; connection dropped"),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sddl_is_protected_dacl_with_one_generic_all_ace() {
        assert_eq!(
            sddl_for_sid("S-1-5-21-1-2-3-1001"),
            "D:P(A;;GA;;;S-1-5-21-1-2-3-1001)"
        );
    }

    #[test]
    fn user_names_are_sanitised() {
        assert_eq!(sanitize_user("alice"), "alice");
        assert_eq!(sanitize_user("Al.ice_9-x"), "Al.ice_9-x");
        assert_eq!(sanitize_user(r"DOM\bob smith"), "DOM_bob_smith");
        assert_eq!(sanitize_user("jösé/../x"), "j_s__.._x");
        assert_eq!(sanitize_user(""), "_");
    }

    #[test]
    fn win32_code_extracts_only_win32_hresults() {
        let e = windows::core::Error::from_hresult(ERROR_PIPE_BUSY.to_hresult());
        assert_eq!(win32_code(&e), Some(ERROR_PIPE_BUSY));
        let e = windows::core::Error::from_hresult(windows::core::HRESULT(0x8000_4005u32 as i32));
        assert_eq!(win32_code(&e), None);
        assert_eq!(
            win_err(windows::core::Error::from_hresult(
                windows::Win32::Foundation::ERROR_FILE_NOT_FOUND.to_hresult()
            ))
            .kind(),
            io::ErrorKind::NotFound
        );
    }
}
