//! Event-driven process table: a real-time ETW session on the
//! Microsoft-Windows-Kernel-Process provider keeps a [`ProcTable`] current,
//! so the agent reads a table instead of taking a Toolhelp snapshot (about
//! 9 ms) on every poll.
//!
//! Anti-cheat safety: ETW is a passive observer. The kernel reports process
//! starts and stops to our session; nothing here opens a handle to any
//! process (there is no open-process call in this file) and nothing is
//! injected anywhere. The only handles are the trace session and consumer
//! handles, owned by [`ProcWatcher`] and released by its `Drop`.
//!
//! Permissions: starting a session needs an elevated token or membership in
//! Performance Log Users. Without them [`ProcWatcher::start`] returns
//! `Err` (`PermissionDenied`, OS error 5) having changed nothing, and the
//! caller falls back to snapshot polling.
//!
//! Session settings (see [`TraceProperties::for_start`]): name
//! [`SESSION_NAME`], real-time only (no log file), 16 KB buffers, 2 to 4 of
//! them, one shared buffer set (`EVENT_TRACE_NO_PER_PROCESSOR_BUFFERING`, so
//! a stop and a pid-reusing start logged on different CPUs cannot be
//! delivered out of order; process events are rare, so contention is not a
//! concern), QPC clock, and a 2 s flush timer. The flush timer bounds the
//! wake-ups: the consumer thread sleeps in `ProcessTrace` and is woken at
//! most when a buffer is delivered (when one fills, or by the flush timer
//! when it holds events). With no process activity there is nothing to
//! deliver.
//!
//! Gaps: the provider is enabled BEFORE the initial snapshot, and every event
//! delivered while a snapshot is being taken is re-applied on top of it (see
//! `p0und_core::proctable` for why that is always correct). Lost events
//! (the `RT_LostEvent` notifications ETW sends a real-time consumer, or the
//! session's lost counters) mark the table for an immediate reconcile at the
//! next [`ProcWatcher::processes`].

use std::ffi::c_void;
use std::io;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use p0und_core::devmode::ProcInfo;
use p0und_core::proctable::{ProcEvent, ProcTable};

use windows::core::{w, GUID, PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    GetLastError, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_INVALID_PARAMETER,
    ERROR_SUCCESS, ERROR_WMI_INSTANCE_NOT_FOUND,
};
use windows::Win32::System::Diagnostics::Etw::{
    CloseTrace, ControlTraceW, EnableTraceEx2, OpenTraceW, ProcessTrace, StartTraceW,
    TdhGetProperty, TdhGetPropertySize, CONTROLTRACE_HANDLE, EVENT_CONTROL_CODE_ENABLE_PROVIDER,
    EVENT_RECORD, EVENT_TRACE_CONTROL, EVENT_TRACE_CONTROL_QUERY, EVENT_TRACE_CONTROL_STOP,
    EVENT_TRACE_LOGFILEW, EVENT_TRACE_NO_PER_PROCESSOR_BUFFERING, EVENT_TRACE_PROPERTIES,
    EVENT_TRACE_REAL_TIME_MODE, PROCESSTRACE_HANDLE, PROCESS_TRACE_MODE_EVENT_RECORD,
    PROCESS_TRACE_MODE_REAL_TIME, PROPERTY_DATA_DESCRIPTOR, TRACE_LEVEL_INFORMATION,
    WNODE_FLAG_TRACED_GUID,
};

/// The ETW session name. One per machine; a stale one (agent killed) is
/// stopped at the next start.
pub const SESSION_NAME: &str = "p0und-proc";

/// Microsoft-Windows-Kernel-Process.
const KERNEL_PROCESS_PROVIDER: GUID = GUID::from_u128(0x22fb2cd6_0e7b_422b_a0c7_2fad1fd0e716);
/// `RT_LostEventGuid`: ETW's own notification to a real-time consumer that
/// events or buffers were lost.
const RT_LOST_EVENT: GUID = GUID::from_u128(0x6a399ae0_4bc6_4de9_870b_3657f8947e7e);
/// `WINEVENT_KEYWORD_PROCESS`: process start/stop only.
const KEYWORD_PROCESS: u64 = 0x10;
/// ProcessStart (ProcessID, ParentProcessID, ImageName, ...).
const EVENT_PROCESS_START: u16 = 1;
/// ProcessStop (ProcessID, ...).
const EVENT_PROCESS_STOP: u16 = 2;

/// Buffer size in KB.
const BUFFER_KB: u32 = 16;
/// Buffer pool bounds (ETW may raise them to its own minimum).
const MIN_BUFFERS: u32 = 2;
const MAX_BUFFERS: u32 = 4;
/// Seconds between flushes of a non-empty buffer; bounds wake-ups and the
/// delivery latency of a start/stop event. Never below 2 (idle budget).
const FLUSH_TIMER_S: u32 = 2;
/// `WNODE_HEADER.ClientContext`: 1 = query performance counter clock.
const CLOCK_QPC: u32 = 1;
/// Session log mode: real-time delivery, no file, one shared buffer set.
const START_MODE: u32 = EVENT_TRACE_REAL_TIME_MODE | EVENT_TRACE_NO_PER_PROCESSOR_BUFFERING;
/// Fallback if a Windows build rejects the mode above as invalid.
const START_MODE_PLAIN: u32 = EVENT_TRACE_REAL_TIME_MODE;
/// Room for each name ETW writes back on control/query (session names and
/// log file paths are at most 1024 characters).
const MAX_NAME_CHARS: usize = 1024;
/// How long `EnableTraceEx2` may wait for the enable to complete, so the
/// first snapshot is taken only once events are flowing. A nonzero timeout
/// makes the enable synchronous, which guarantees the enable-before-seed
/// ordering; `start()` can therefore block for up to 5 s.
const ENABLE_TIMEOUT_MS: u32 = 5000;
/// `INVALID_PROCESSTRACE_HANDLE` on x64 (`INVALID_HANDLE_VALUE` widened).
const INVALID_PROCESSTRACE: u64 = u64::MAX;
// The constant above, and the struct layouts pinned in the tests, are the
// x64 ones.
#[cfg(not(target_pointer_width = "64"))]
compile_error!("etw.rs assumes a 64-bit build");
/// `Drop` waits at most this long for the consumer thread to return.
const DROP_JOIN_WAIT: Duration = Duration::from_secs(5);
/// Image names up to this many bytes (UTF-16, with NUL) decode without a
/// heap buffer.
const IMAGE_STACK_BYTES: usize = 1024;

// ------------------------------------------------------------ pure helpers

/// The file name at the end of a path: NT device paths
/// (`\Device\HarddiskVolume3\Windows\System32\cmd.exe` -> `cmd.exe`), drive
/// and UNC paths, `/` separators, or a bare name (kept as is, case
/// preserved). Trailing whitespace and NULs are trimmed first; an empty
/// input, or a path ending in a separator, gives `""`.
pub fn file_name_from_nt_path(path: &str) -> String {
    let t = path.trim_end_matches(|c: char| c == '\0' || c.is_whitespace());
    match t.rfind(['\\', '/']) {
        Some(i) => t[i + 1..].to_string(),
        None => t.to_string(),
    }
}

/// One decoded event property.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PropValue {
    U32(u32),
    Text(String),
}

fn u32_prop(props: &dyn Fn(&str) -> Option<PropValue>, name: &str) -> Option<u32> {
    match props(name)? {
        PropValue::U32(v) => Some(v),
        PropValue::Text(_) => None,
    }
}

/// Map a Kernel-Process event to a table event. `props` looks a property up
/// by name (TDH in production, a map in tests). Ids other than ProcessStart
/// (1) and ProcessStop (2) give `None` without asking for any property; a
/// missing or mistyped ProcessID / ParentProcessID gives `None`, never a
/// panic, while a missing or mistyped ImageName gives a start with an empty
/// name. Pid 0 is ignored, as in the snapshot.
pub fn decode_event(id: u16, props: &dyn Fn(&str) -> Option<PropValue>) -> Option<ProcEvent> {
    match id {
        EVENT_PROCESS_START => {
            let pid = u32_prop(props, "ProcessID")?;
            if pid == 0 {
                return None;
            }
            let ppid = u32_prop(props, "ParentProcessID")?;
            // A start whose name cannot be read is still recorded, with an
            // empty name: the pid and ppid matter (process-tree selection,
            // pid reuse), and an empty name never matches a game.
            let image = match props("ImageName") {
                Some(PropValue::Text(path)) => file_name_from_nt_path(&path),
                Some(PropValue::U32(_)) | None => String::new(),
            };
            Some(ProcEvent::Started(ProcInfo { pid, ppid, image }))
        }
        EVENT_PROCESS_STOP => {
            let pid = u32_prop(props, "ProcessID")?;
            (pid != 0).then_some(ProcEvent::Stopped { pid })
        }
        _ => None,
    }
}

/// Byte layout of an `EVENT_TRACE_PROPERTIES` allocation: the struct, then
/// the session name, then (optionally) the log file name. Offsets are from
/// the start of the allocation; `total` is rounded up to 8 (the buffer is
/// allocated as `u64`s) and is what goes in `Wnode.BufferSize`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PropsLayout {
    pub total: usize,
    pub logger_name_offset: usize,
    /// 0 when there is no room for a log file name (real-time start).
    pub log_file_name_offset: usize,
}

/// Layout with room for `logger_name_chars` and `log_file_name_chars` UTF-16
/// units (each including its NUL).
pub fn props_layout(logger_name_chars: usize, log_file_name_chars: usize) -> PropsLayout {
    let base = std::mem::size_of::<EVENT_TRACE_PROPERTIES>();
    let logger_bytes = logger_name_chars * 2;
    let file_bytes = log_file_name_chars * 2;
    let raw = base + logger_bytes + file_bytes;
    PropsLayout {
        total: raw.div_ceil(8) * 8,
        logger_name_offset: base,
        log_file_name_offset: if log_file_name_chars == 0 {
            0
        } else {
            base + logger_bytes
        },
    }
}

/// An `EVENT_TRACE_PROPERTIES` with its trailing name space, in an 8-aligned
/// zeroed buffer.
struct TraceProperties {
    buf: Vec<u64>,
}

impl TraceProperties {
    fn with_layout(layout: PropsLayout) -> Self {
        let mut p = TraceProperties {
            buf: vec![0u64; layout.total / 8],
        };
        let props = p.get_mut();
        props.Wnode.BufferSize = layout.total as u32;
        props.Wnode.Flags = WNODE_FLAG_TRACED_GUID;
        props.LoggerNameOffset = layout.logger_name_offset as u32;
        props.LogFileNameOffset = layout.log_file_name_offset as u32;
        p
    }

    /// Properties for `StartTraceW`: real-time session `name` with the
    /// settings in the module docs. The name is copied in (StartTrace would
    /// copy it too); the session GUID is left zero, so ETW generates one.
    fn for_start(name: &str, log_file_mode: u32) -> Self {
        let units: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        let layout = props_layout(units.len(), 0);
        let mut p = Self::with_layout(layout);
        {
            let props = p.get_mut();
            props.Wnode.ClientContext = CLOCK_QPC;
            props.BufferSize = BUFFER_KB;
            props.MinimumBuffers = MIN_BUFFERS;
            props.MaximumBuffers = MAX_BUFFERS;
            props.FlushTimer = FLUSH_TIMER_S;
            props.LogFileMode = log_file_mode;
        }
        let at = layout.logger_name_offset / 2;
        p.units_mut()[at..at + units.len()].copy_from_slice(&units);
        p
    }

    /// Properties for `ControlTraceW` (stop, query): room for both names,
    /// which ETW writes back.
    fn for_control() -> Self {
        Self::with_layout(props_layout(MAX_NAME_CHARS, MAX_NAME_CHARS))
    }

    #[cfg(test)]
    fn byte_len(&self) -> usize {
        self.buf.len() * 8
    }

    fn get(&self) -> &EVENT_TRACE_PROPERTIES {
        // SAFETY: `buf` is a live Vec<u64>, so 8-aligned (the struct's
        // alignment, checked in a test); `with_layout` sized it to at least
        // size_of::<EVENT_TRACE_PROPERTIES>() bytes; the struct holds only
        // integers, integer unions, a GUID and a HANDLE (a raw pointer), for
        // which any bit pattern, including all zeroes, is valid.
        unsafe { &*(self.buf.as_ptr() as *const EVENT_TRACE_PROPERTIES) }
    }

    fn get_mut(&mut self) -> &mut EVENT_TRACE_PROPERTIES {
        // SAFETY: as in `get`; `&mut self` makes the borrow unique.
        unsafe { &mut *(self.buf.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES) }
    }

    fn as_mut_ptr(&mut self) -> *mut EVENT_TRACE_PROPERTIES {
        self.buf.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES
    }

    fn units_mut(&mut self) -> &mut [u16] {
        let n = self.buf.len() * 4;
        // SAFETY: the Vec<u64> owns exactly n u16-sized slots; u16 needs
        // less alignment than u64 and every bit pattern is a valid u16;
        // `&mut self` makes the borrow unique.
        unsafe { std::slice::from_raw_parts_mut(self.buf.as_mut_ptr() as *mut u16, n) }
    }

    /// The NUL-terminated UTF-16 string at byte `offset` (lossy), bounded by
    /// the buffer.
    #[cfg(test)]
    fn name_at(&self, offset: usize) -> String {
        let n = self.buf.len() * 4;
        // SAFETY: as in `units_mut`, shared borrow.
        let units = unsafe { std::slice::from_raw_parts(self.buf.as_ptr() as *const u16, n) };
        let tail = &units[(offset / 2).min(n)..];
        let end = tail.iter().position(|&u| u == 0).unwrap_or(tail.len());
        String::from_utf16_lossy(&tail[..end])
    }
}

// ---------------------------------------------------------- error mapping

/// An ETW API failure: which call, and its Win32 error code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EtwError {
    pub stage: &'static str,
    pub code: u32,
}

impl std::fmt::Display for EtwError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} failed: {}",
            self.stage,
            io::Error::from_raw_os_error(self.code as i32)
        )
    }
}

impl std::error::Error for EtwError {}

/// An `io::Error` for a failed ETW call. The kind is `PermissionDenied` for
/// ERROR_ACCESS_DENIED, `AlreadyExists` for ERROR_ALREADY_EXISTS, `NotFound`
/// for ERROR_WMI_INSTANCE_NOT_FOUND, else what std maps the code to; the
/// code is kept (see [`os_error_code`]) and shown as "(os error N)".
pub fn etw_error(stage: &'static str, code: u32) -> io::Error {
    let kind = if code == ERROR_ACCESS_DENIED.0 {
        io::ErrorKind::PermissionDenied
    } else if code == ERROR_ALREADY_EXISTS.0 {
        io::ErrorKind::AlreadyExists
    } else if code == ERROR_WMI_INSTANCE_NOT_FOUND.0 {
        io::ErrorKind::NotFound
    } else {
        io::Error::from_raw_os_error(code as i32).kind()
    };
    io::Error::new(kind, EtwError { stage, code })
}

/// The Win32 error code carried by `e`: a plain OS error, or an
/// [`EtwError`] made by [`etw_error`].
pub fn os_error_code(e: &io::Error) -> Option<u32> {
    e.raw_os_error()
        .map(|c| c as u32)
        .or_else(|| e.get_ref()?.downcast_ref::<EtwError>().map(|etw| etw.code))
}

fn is_not_found(code: u32) -> bool {
    code == ERROR_WMI_INSTANCE_NOT_FOUND.0
}

fn check(stage: &'static str, code: u32) -> io::Result<()> {
    if code == ERROR_SUCCESS.0 {
        Ok(())
    } else {
        Err(etw_error(stage, code))
    }
}

// ------------------------------------------------------------ shared state

/// State shared between the consumer thread (writer, via the callback) and
/// the watcher's owner (reader). Lock holds are a table update or a table
/// clone.
struct Shared {
    inner: Mutex<Inner>,
    /// `RT_LostEvent` notifications received.
    rt_lost: AtomicU64,
    /// Lost events or buffers seen since the last reconcile.
    lost_pending: AtomicBool,
    /// Last lost total read from the session query (see `lost_events`).
    query_lost: AtomicU64,
    /// False once `ProcessTrace` has returned.
    running: AtomicBool,
    /// `ProcessTrace`'s return code once it has returned.
    exit_code: AtomicU32,
}

struct Inner {
    table: ProcTable,
    /// While a snapshot is being taken: every event applied meanwhile, to
    /// be re-applied on top of the snapshot.
    recording: Option<Vec<ProcEvent>>,
}

impl Shared {
    /// Recording from the start: everything delivered before the first
    /// snapshot is re-applied on top of it.
    fn new() -> Self {
        Shared {
            inner: Mutex::new(Inner {
                table: ProcTable::new(),
                recording: Some(Vec::new()),
            }),
            rt_lost: AtomicU64::new(0),
            lost_pending: AtomicBool::new(false),
            query_lost: AtomicU64::new(0),
            running: AtomicBool::new(true),
            exit_code: AtomicU32::new(0),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        // A panic while holding the lock cannot leave the table invalid
        // (every update is a single map operation), so poisoning is ignored.
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn push(&self, ev: ProcEvent) {
        let mut g = self.lock();
        if let Some(rec) = g.recording.as_mut() {
            rec.push(ev.clone());
        }
        g.table.apply(ev);
    }

    /// One event from the consumer callback. Cheap: no allocation beyond
    /// the decoded `ProcInfo`, no logging.
    fn on_record(&self, provider: GUID, id: u16, props: &dyn Fn(&str) -> Option<PropValue>) {
        if provider == RT_LOST_EVENT {
            self.rt_lost.fetch_add(1, Ordering::Relaxed);
            self.lost_pending.store(true, Ordering::SeqCst);
        } else if provider == KERNEL_PROCESS_PROVIDER {
            if let Some(ev) = decode_event(id, props) {
                self.push(ev);
            }
        }
    }

    /// Replace the table with `snapshot()`, then re-apply every event
    /// delivered while it was taken. On error the table is left as it was.
    fn reconcile_with(
        &self,
        snapshot: impl FnOnce() -> io::Result<Vec<ProcInfo>>,
    ) -> io::Result<usize> {
        {
            let mut g = self.lock();
            if g.recording.is_none() {
                g.recording = Some(Vec::new());
            }
        }
        match snapshot() {
            Ok(procs) => {
                let mut g = self.lock();
                let changed = g.table.replace_all(procs);
                for ev in g.recording.take().unwrap_or_default() {
                    g.table.apply(ev);
                }
                Ok(changed)
            }
            Err(e) => {
                self.lock().recording = None;
                Err(e)
            }
        }
    }

    fn snapshot(&self) -> Vec<ProcInfo> {
        self.lock().table.snapshot()
    }
}

// --------------------------------------------------------------- FFI glue

/// Property names TDH is asked for, as static NUL-terminated UTF-16, and
/// whether each is text.
fn prop_name(name: &str) -> Option<(PCWSTR, bool)> {
    match name {
        "ProcessID" => Some((w!("ProcessID"), false)),
        "ParentProcessID" => Some((w!("ParentProcessID"), false)),
        "ImageName" => Some((w!("ImageName"), true)),
        _ => None,
    }
}

/// Look up one property of `rec` by name with TDH. `None` if TDH fails, the
/// name is not one we decode, or the size is not what the type needs.
fn tdh_prop(rec: &EVENT_RECORD, name: &str) -> Option<PropValue> {
    let (wname, is_text) = prop_name(name)?;
    let desc = [PROPERTY_DATA_DESCRIPTOR {
        PropertyName: wname.0 as u64,
        ArrayIndex: u32::MAX, // not an array element
        Reserved: 0,
    }];
    let mut size = 0u32;
    // SAFETY: `rec` is the record ETW passed to the callback, valid for its
    // duration; `desc` points at a static NUL-terminated name; `size` is a
    // valid out pointer.
    if unsafe { TdhGetPropertySize(rec, None, &desc, &mut size) } != ERROR_SUCCESS.0 {
        return None;
    }
    let size = size as usize;
    if is_text {
        let mut stack = [0u8; IMAGE_STACK_BYTES];
        let mut heap = Vec::new();
        let buf: &mut [u8] = if size <= IMAGE_STACK_BYTES {
            &mut stack[..size]
        } else {
            heap.resize(size, 0);
            &mut heap
        };
        // SAFETY: as above; `buf` is writable for exactly the size TDH
        // reported and TdhGetProperty is given that length.
        if unsafe { TdhGetProperty(rec, None, &desc, buf) } != ERROR_SUCCESS.0 {
            return None;
        }
        let units = buf
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .take_while(|&u| u != 0);
        let text = char::decode_utf16(units)
            .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect();
        Some(PropValue::Text(text))
    } else if size == 4 {
        let mut b = [0u8; 4];
        // SAFETY: as above; `b` is exactly the 4 bytes TDH reported.
        if unsafe { TdhGetProperty(rec, None, &desc, &mut b) } != ERROR_SUCCESS.0 {
            return None;
        }
        Some(PropValue::U32(u32::from_le_bytes(b)))
    } else {
        None
    }
}

/// The `EventRecordCallback`. Never unwinds into ETW: any panic is caught
/// and the event dropped.
unsafe extern "system" fn on_event(record: *mut EVENT_RECORD) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: ETW passes a valid EVENT_RECORD that lives for the whole
        // callback; null is checked defensively.
        let Some(rec) = (unsafe { record.as_ref() }) else {
            return;
        };
        let ctx = rec.UserContext as *const Shared;
        if ctx.is_null() {
            return;
        }
        // SAFETY: UserContext is the `Context` given to OpenTraceW, which is
        // `Arc::as_ptr` of the watcher's `Shared`. The consumer thread holds
        // its own clone of that Arc until ProcessTrace returns, and
        // callbacks run only inside ProcessTrace, so the pointee is alive.
        let shared = unsafe { &*ctx };
        let h = &rec.EventHeader;
        shared.on_record(h.ProviderId, h.EventDescriptor.Id, &|name| {
            tdh_prop(rec, name)
        });
    }));
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// `ControlTraceW` on the session `handle` (0 = by name only) named
/// [`SESSION_NAME`]; returns the filled properties.
fn control(
    handle: CONTROLTRACE_HANDLE,
    code: EVENT_TRACE_CONTROL,
    stage: &'static str,
) -> io::Result<TraceProperties> {
    let name = wide(SESSION_NAME);
    let mut props = TraceProperties::for_control();
    // SAFETY: `props` is a correctly sized and initialised
    // EVENT_TRACE_PROPERTIES with room for both names at the offsets it
    // records (BufferSize = whole allocation); `name` is NUL-terminated and
    // outlives the call.
    let r = unsafe { ControlTraceW(handle, PCWSTR(name.as_ptr()), props.as_mut_ptr(), code) };
    check(stage, r.0)?;
    Ok(props)
}

/// Whether an ETW session named [`SESSION_NAME`] exists. `Err` if the
/// system will not say (for example access denied).
pub fn session_exists() -> io::Result<bool> {
    match control(
        CONTROLTRACE_HANDLE { Value: 0 },
        EVENT_TRACE_CONTROL_QUERY,
        "ControlTraceW(query)",
    ) {
        Ok(_) => Ok(true),
        Err(e) if os_error_code(&e).is_some_and(is_not_found) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Stops the session it holds when dropped (cleanup while `start` fails).
struct SessionGuard(CONTROLTRACE_HANDLE);

impl Drop for SessionGuard {
    fn drop(&mut self) {
        let _ = control(self.0, EVENT_TRACE_CONTROL_STOP, "ControlTraceW(stop)");
    }
}

/// Closes the consumer handle it holds when dropped. Also owns the
/// `LoggerName` buffer given to OpenTraceW, so it outlives the handle
/// without relying on OpenTraceW having copied it.
struct ConsumerGuard {
    handle: PROCESSTRACE_HANDLE,
    logger_name: Vec<u16>,
}

impl ConsumerGuard {
    /// Hand the handle and the name buffer over without closing.
    fn into_parts(mut self) -> (PROCESSTRACE_HANDLE, Vec<u16>) {
        let parts = (self.handle, std::mem::take(&mut self.logger_name));
        std::mem::forget(self);
        parts
    }
}

impl Drop for ConsumerGuard {
    fn drop(&mut self) {
        // SAFETY: a handle returned by OpenTraceW, closed exactly once
        // (`into_parts` forgets the guard when ownership moves on).
        let _ = unsafe { CloseTrace(self.handle) };
    }
}

fn start_session(mode: u32) -> io::Result<SessionGuard> {
    let name = wide(SESSION_NAME);
    let mut props = TraceProperties::for_start(SESSION_NAME, mode);
    let mut handle = CONTROLTRACE_HANDLE { Value: 0 };
    // SAFETY: `handle` is a valid out pointer; `props` is sized for the
    // struct plus the session name at LoggerNameOffset, with BufferSize set
    // to the whole allocation; `name` is NUL-terminated and outlives the call.
    let r = unsafe { StartTraceW(&mut handle, PCWSTR(name.as_ptr()), props.as_mut_ptr()) };
    check("StartTraceW", r.0)?;
    Ok(SessionGuard(handle))
}

fn enable_provider(session: &SessionGuard) -> io::Result<()> {
    // SAFETY: a live session handle; the provider GUID is a valid pointer
    // for the call; no enable parameters.
    let r = unsafe {
        EnableTraceEx2(
            session.0,
            &KERNEL_PROCESS_PROVIDER,
            EVENT_CONTROL_CODE_ENABLE_PROVIDER.0,
            TRACE_LEVEL_INFORMATION as u8,
            KEYWORD_PROCESS,
            0,
            ENABLE_TIMEOUT_MS,
            None,
        )
    };
    check("EnableTraceEx2", r.0)
}

fn open_consumer(shared: &Arc<Shared>) -> io::Result<ConsumerGuard> {
    let mut name = wide(SESSION_NAME);
    // SAFETY: EVENT_TRACE_LOGFILEW is plain data: integers, unions of
    // integers, raw pointers and Option<fn> callbacks, for all of which all
    // zeroes is valid (null / None).
    let mut logfile: EVENT_TRACE_LOGFILEW = unsafe { std::mem::zeroed() };
    logfile.LoggerName = PWSTR(name.as_mut_ptr());
    logfile.Anonymous1.ProcessTraceMode =
        PROCESS_TRACE_MODE_REAL_TIME | PROCESS_TRACE_MODE_EVENT_RECORD;
    logfile.Anonymous2.EventRecordCallback = Some(on_event);
    logfile.Context = Arc::as_ptr(shared) as *mut c_void;
    // SAFETY: `logfile` is fully initialised for a real-time EVENT_RECORD
    // consumer. The heap buffer of `name` is moved into the returned guard
    // (moving a Vec keeps its buffer in place) and from there into the
    // watcher, so it stays valid until the handle is closed and the consumer
    // thread is done. `Context` stays valid while callbacks can run (see
    // `on_event`).
    let h = unsafe { OpenTraceW(&mut logfile) };
    if h.Value == INVALID_PROCESSTRACE {
        // SAFETY: plain call, right after the failing one.
        let code = unsafe { GetLastError() };
        return Err(etw_error("OpenTraceW", code.0));
    }
    Ok(ConsumerGuard {
        handle: h,
        logger_name: name,
    })
}

// ---------------------------------------------------------------- watcher

/// A live process table fed by Kernel-Process start/stop events.
///
/// `Drop` stops the session (so `ProcessTrace` returns), closes the
/// consumer handle and joins the consumer thread (waiting at most
/// [`DROP_JOIN_WAIT`]; see `Drop`).
pub struct ProcWatcher {
    shared: Arc<Shared>,
    session: CONTROLTRACE_HANDLE,
    consumer: PROCESSTRACE_HANDLE,
    /// The `LoggerName` buffer passed to OpenTraceW; freed only after the
    /// consumer is closed and its thread joined (fields drop after `Drop`).
    _logger_name: Vec<u16>,
    thread: Option<JoinHandle<()>>,
    /// One reconcile at a time.
    reconcile_lock: Mutex<()>,
}

impl ProcWatcher {
    /// Start watching. In order: stop a stale [`SESSION_NAME`] session
    /// (absent is fine), start the real-time session, enable the
    /// Kernel-Process provider (process keyword, informational level), open
    /// the consumer and run `ProcessTrace` on thread `p0und-etw`, THEN take
    /// the first snapshot and re-apply whatever arrived meanwhile.
    ///
    /// Any failure is clean: every step already taken is undone (session
    /// stopped, consumer closed, thread joined) before `Err` returns. Not
    /// elevated (and not in Performance Log Users) gives `PermissionDenied`
    /// with OS error 5 from `StartTraceW`.
    pub fn start() -> io::Result<ProcWatcher> {
        // Stale session from an agent that was killed. Not found is the
        // normal case; any other failure (for example access denied) is left
        // for StartTraceW to report.
        let _ = control(
            CONTROLTRACE_HANDLE { Value: 0 },
            EVENT_TRACE_CONTROL_STOP,
            "ControlTraceW(stop stale)",
        );

        let session = match start_session(START_MODE) {
            Err(e) if os_error_code(&e) == Some(ERROR_INVALID_PARAMETER.0) => {
                start_session(START_MODE_PLAIN)?
            }
            other => other?,
        };
        enable_provider(&session)?;

        let shared = Arc::new(Shared::new());
        let consumer = open_consumer(&shared)?;

        let thread = {
            let (handle, keep) = (consumer.handle, Arc::clone(&shared));
            std::thread::Builder::new()
                .name("p0und-etw".into())
                .spawn(move || {
                    // SAFETY: a handle from OpenTraceW that the watcher
                    // closes only after stopping the session; `keep` keeps
                    // the callback context alive until this returns. Blocks
                    // in the kernel between buffers; returns once the
                    // session stops or the handle is closed.
                    let r = unsafe { ProcessTrace(&[handle], None, None) };
                    keep.exit_code.store(r.0, Ordering::SeqCst);
                    keep.running.store(false, Ordering::SeqCst);
                })?
        };

        // From here the watcher owns the session, the consumer and the
        // thread, and its Drop undoes all three.
        let (consumer, logger_name) = consumer.into_parts();
        let watcher = ProcWatcher {
            shared,
            session: session.0,
            consumer,
            _logger_name: logger_name,
            thread: Some(thread),
            reconcile_lock: Mutex::new(()),
        };
        std::mem::forget(session);

        watcher.reconcile()?;
        if !watcher.is_running() {
            return Err(etw_error(
                "ProcessTrace",
                watcher.shared.exit_code.load(Ordering::SeqCst),
            ));
        }
        Ok(watcher)
    }

    /// The current table (a clone, sorted by pid). If events were lost
    /// since the last reconcile, reconciles first.
    pub fn processes(&self) -> Vec<ProcInfo> {
        if self.shared.lost_pending.swap(false, Ordering::SeqCst) && self.reconcile().is_err() {
            self.shared.lost_pending.store(true, Ordering::SeqCst); // retry next time
        }
        self.shared.snapshot()
    }

    /// Full Toolhelp snapshot installed as the table (events delivered
    /// meanwhile re-applied). Returns how many rows changed. On error the
    /// table is unchanged.
    pub fn reconcile(&self) -> io::Result<usize> {
        let _one = self
            .reconcile_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.shared.lost_pending.store(false, Ordering::SeqCst);
        self.shared.reconcile_with(crate::proc::snapshot)
    }

    /// Events and buffers lost so far: `RT_LostEvent` notifications plus the
    /// session's own lost counters (one `ControlTraceW` query, so call it
    /// rarely, e.g. on the reconcile tick). A rise in the session counters
    /// also marks the table for reconcile at the next [`processes`].
    ///
    /// [`processes`]: ProcWatcher::processes
    pub fn lost_events(&self) -> u64 {
        if let Ok(p) = control(
            self.session,
            EVENT_TRACE_CONTROL_QUERY,
            "ControlTraceW(query)",
        ) {
            let q = p.get();
            let total = u64::from(q.EventsLost)
                + u64::from(q.RealTimeBuffersLost)
                + u64::from(q.LogBuffersLost);
            if self.shared.query_lost.swap(total, Ordering::SeqCst) < total {
                self.shared.lost_pending.store(true, Ordering::SeqCst);
            }
        }
        self.shared.rt_lost.load(Ordering::Relaxed) + self.shared.query_lost.load(Ordering::SeqCst)
    }

    /// False once the consumer has stopped (session stopped from outside,
    /// or a consumer error): the table is then no longer updated.
    pub fn is_running(&self) -> bool {
        self.shared.running.load(Ordering::SeqCst)
    }

    /// `ProcessTrace`'s return code once [`is_running`](Self::is_running)
    /// is false.
    pub fn consumer_exit_code(&self) -> Option<u32> {
        (!self.is_running()).then(|| self.shared.exit_code.load(Ordering::SeqCst))
    }
}

impl Drop for ProcWatcher {
    /// 1. Stop the session: a real-time `ProcessTrace` returns once its
    ///    session stops (after delivering what was buffered).
    /// 2. `CloseTrace` the consumer handle (required after ProcessTrace; if
    ///    ProcessTrace is still running it returns ERROR_CTX_CLOSE_PENDING
    ///    and ProcessTrace returns after the remaining buffers, so this also
    ///    ends it if the stop failed).
    /// 3. Join the thread, waiting at most [`DROP_JOIN_WAIT`] (checked every
    ///    10 ms, at exit only). If it is somehow still blocked, it is left
    ///    detached rather than hanging the agent's exit; it holds its own
    ///    `Arc` of the callback context, so nothing it can touch is freed.
    fn drop(&mut self) {
        let _ = control(
            self.session,
            EVENT_TRACE_CONTROL_STOP,
            "ControlTraceW(stop)",
        );
        // SAFETY: the handle from OpenTraceW, closed exactly once, here.
        let _ = unsafe { CloseTrace(self.consumer) };
        if let Some(t) = self.thread.take() {
            let deadline = Instant::now() + DROP_JOIN_WAIT;
            while !t.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            if t.is_finished() {
                let _ = t.join();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use p0und_core::devmode::ProcInfo;
    use std::collections::HashMap;

    // ------------------------------------------------ file_name_from_nt_path

    #[test]
    fn nt_device_path_gives_the_file_name() {
        assert_eq!(
            file_name_from_nt_path(r"\Device\HarddiskVolume3\Windows\System32\cmd.exe"),
            "cmd.exe"
        );
    }

    #[test]
    fn drive_and_unc_and_forward_slash_paths() {
        assert_eq!(
            file_name_from_nt_path(
                r"C:\Program Files\Epic Games\Fortnite\FortniteClient-Win64-Shipping.exe"
            ),
            "FortniteClient-Win64-Shipping.exe"
        );
        assert_eq!(file_name_from_nt_path(r"\??\C:\x\y.exe"), "y.exe");
        assert_eq!(file_name_from_nt_path(r"\\server\share\z.exe"), "z.exe");
        assert_eq!(file_name_from_nt_path("C:/tools/a.exe"), "a.exe");
    }

    #[test]
    fn bare_name_is_kept_with_its_case() {
        assert_eq!(file_name_from_nt_path("VALORANT.exe"), "VALORANT.exe");
        assert_eq!(file_name_from_nt_path("System"), "System");
    }

    #[test]
    fn trailing_spaces_and_nuls_are_trimmed() {
        assert_eq!(
            file_name_from_nt_path("\\Device\\HarddiskVolume3\\a\\cmd.exe  "),
            "cmd.exe"
        );
        assert_eq!(file_name_from_nt_path("cmd.exe\0"), "cmd.exe");
        assert_eq!(file_name_from_nt_path("cmd.exe \0\0"), "cmd.exe");
    }

    #[test]
    fn empty_and_degenerate_paths_give_empty_or_last_part() {
        assert_eq!(file_name_from_nt_path(""), "");
        assert_eq!(file_name_from_nt_path("   "), "");
        assert_eq!(file_name_from_nt_path(r"\"), "");
        assert_eq!(file_name_from_nt_path(r"\Device\dir\"), "");
    }

    // ---------------------------------------------------------- decode_event

    fn props(map: Vec<(&'static str, PropValue)>) -> impl Fn(&str) -> Option<PropValue> {
        let map: HashMap<&'static str, PropValue> = map.into_iter().collect();
        move |name: &str| map.get(name).cloned()
    }

    fn start_props(pid: u32, ppid: u32, path: &str) -> impl Fn(&str) -> Option<PropValue> {
        props(vec![
            ("ProcessID", PropValue::U32(pid)),
            ("ParentProcessID", PropValue::U32(ppid)),
            ("ImageName", PropValue::Text(path.to_string())),
        ])
    }

    #[test]
    fn process_start_decodes_pid_ppid_and_file_name() {
        let get = start_props(
            4321,
            1234,
            r"\Device\HarddiskVolume3\Windows\System32\cmd.exe",
        );
        assert_eq!(
            decode_event(1, &get),
            Some(ProcEvent::Started(ProcInfo {
                pid: 4321,
                ppid: 1234,
                image: "cmd.exe".into()
            }))
        );
    }

    #[test]
    fn process_stop_decodes_pid() {
        let get = props(vec![
            ("ProcessID", PropValue::U32(4321)),
            ("ImageName", PropValue::Text("cmd.exe".into())),
        ]);
        assert_eq!(
            decode_event(2, &get),
            Some(ProcEvent::Stopped { pid: 4321 })
        );
    }

    #[test]
    fn other_event_ids_are_ignored_without_asking() {
        let asked = std::cell::Cell::new(0);
        let get = |_: &str| {
            asked.set(asked.get() + 1);
            Some(PropValue::U32(1))
        };
        for id in [0u16, 3, 4, 5, 11, 15, 16, u16::MAX] {
            assert_eq!(decode_event(id, &get), None, "id {id}");
        }
        assert_eq!(asked.get(), 0);
    }

    #[test]
    fn missing_or_mistyped_properties_give_none() {
        let full = || {
            vec![
                ("ProcessID", PropValue::U32(10)),
                ("ParentProcessID", PropValue::U32(1)),
                ("ImageName", PropValue::Text("a.exe".into())),
            ]
        };
        for drop in ["ProcessID", "ParentProcessID"] {
            let v: Vec<_> = full().into_iter().filter(|(n, _)| *n != drop).collect();
            assert_eq!(decode_event(1, &props(v)), None, "start without {drop}");
        }
        assert_eq!(decode_event(2, &props(vec![])), None);
        // Wrong types.
        let v = vec![
            ("ProcessID", PropValue::Text("10".into())),
            ("ParentProcessID", PropValue::U32(1)),
            ("ImageName", PropValue::Text("a.exe".into())),
        ];
        assert_eq!(decode_event(1, &props(v)), None);
        assert_eq!(
            decode_event(2, &props(vec![("ProcessID", PropValue::Text("x".into()))])),
            None
        );
    }

    #[test]
    fn start_with_empty_image_name_is_still_a_start() {
        // A pid with an unknown name must still enter the table so its stop
        // and any reuse line up; an empty name never matches a game.
        let get = start_props(10, 1, "");
        assert_eq!(
            decode_event(1, &get),
            Some(ProcEvent::Started(ProcInfo {
                pid: 10,
                ppid: 1,
                image: String::new()
            }))
        );
    }

    #[test]
    fn start_whose_image_name_lookup_fails_is_kept_with_an_empty_name() {
        let expected = Some(ProcEvent::Started(ProcInfo {
            pid: 10,
            ppid: 1,
            image: String::new(),
        }));
        // The ImageName accessor returns None.
        let get = props(vec![
            ("ProcessID", PropValue::U32(10)),
            ("ParentProcessID", PropValue::U32(1)),
        ]);
        assert_eq!(decode_event(1, &get), expected);
        // ImageName of the wrong type.
        let get = props(vec![
            ("ProcessID", PropValue::U32(10)),
            ("ParentProcessID", PropValue::U32(1)),
            ("ImageName", PropValue::U32(7)),
        ]);
        assert_eq!(decode_event(1, &get), expected);
        // A missing ProcessID still yields None.
        let get = props(vec![("ParentProcessID", PropValue::U32(1))]);
        assert_eq!(decode_event(1, &get), None);
    }

    #[test]
    fn pid_zero_is_ignored_like_the_snapshot_does() {
        let get = start_props(0, 0, "Idle");
        assert_eq!(decode_event(1, &get), None);
        assert_eq!(decode_event(2, &get), None);
    }

    // ---------------------------------------------- EVENT_TRACE_PROPERTIES

    #[test]
    fn struct_sizes_match_the_x64_sdk_layout() {
        use windows::Win32::System::Diagnostics::Etw::WNODE_HEADER;
        assert_eq!(std::mem::size_of::<WNODE_HEADER>(), 48);
        assert_eq!(std::mem::size_of::<EVENT_TRACE_PROPERTIES>(), 120);
        assert_eq!(std::mem::align_of::<EVENT_TRACE_PROPERTIES>(), 8);
        assert_eq!(std::mem::size_of::<PROPERTY_DATA_DESCRIPTOR>(), 16);
    }

    #[test]
    fn layout_for_starting_a_real_time_session_has_no_log_file() {
        // "p0und-proc" is 10 chars + NUL = 11 UTF-16 units = 22 bytes.
        let l = props_layout(11, 0);
        assert_eq!(l.logger_name_offset, 120);
        assert_eq!(l.log_file_name_offset, 0);
        assert!(l.total >= 120 + 22);
        assert_eq!(l.total % 8, 0, "rounded to the buffer's alignment");
        assert_eq!(l.total, 144);
    }

    #[test]
    fn layout_for_control_has_room_for_both_names() {
        let l = props_layout(1024, 1024);
        assert_eq!(l.logger_name_offset, 120);
        assert_eq!(l.log_file_name_offset, 120 + 2048);
        assert_eq!(l.total, 120 + 2048 + 2048);
    }

    #[test]
    fn start_properties_are_filled_as_documented() {
        let p = TraceProperties::for_start(SESSION_NAME, START_MODE);
        let props = p.get();
        let layout = props_layout(SESSION_NAME.chars().count() + 1, 0);
        assert_eq!(props.Wnode.BufferSize as usize, layout.total);
        assert_eq!(props.Wnode.Flags, WNODE_FLAG_TRACED_GUID);
        assert_eq!(props.Wnode.ClientContext, 1, "QPC clock");
        assert_eq!(props.Wnode.Guid, GUID::zeroed());
        assert_eq!(
            props.LogFileMode,
            EVENT_TRACE_REAL_TIME_MODE | EVENT_TRACE_NO_PER_PROCESSOR_BUFFERING
        );
        assert_eq!(props.BufferSize, BUFFER_KB);
        assert_eq!(props.MinimumBuffers, MIN_BUFFERS);
        assert_eq!(props.MaximumBuffers, MAX_BUFFERS);
        assert!(props.FlushTimer >= 2, "flush timer bounds wake-ups: >= 2 s");
        assert_eq!(props.MaximumFileSize, 0);
        assert_eq!(props.EnableFlags.0, 0);
        assert_eq!(props.LogFileNameOffset, 0);
        assert_eq!(props.LoggerNameOffset as usize, layout.logger_name_offset);
        // The session name is already in place, NUL-terminated.
        assert_eq!(p.name_at(layout.logger_name_offset), SESSION_NAME);
        assert_eq!(p.byte_len(), layout.total);

        let plain = TraceProperties::for_start(SESSION_NAME, START_MODE_PLAIN);
        assert_eq!(plain.get().LogFileMode, EVENT_TRACE_REAL_TIME_MODE);
    }

    #[test]
    fn control_properties_have_room_for_names_and_no_session_settings() {
        let p = TraceProperties::for_control();
        let props = p.get();
        let layout = props_layout(MAX_NAME_CHARS, MAX_NAME_CHARS);
        assert_eq!(props.Wnode.BufferSize as usize, layout.total);
        assert_eq!(props.Wnode.Flags, WNODE_FLAG_TRACED_GUID);
        assert_eq!(props.LoggerNameOffset as usize, layout.logger_name_offset);
        assert_eq!(
            props.LogFileNameOffset as usize,
            layout.log_file_name_offset
        );
        assert_eq!(props.LogFileMode, 0);
        assert_eq!(p.byte_len(), layout.total);
    }

    // --------------------------------------------------------- error mapping

    #[test]
    fn errors_keep_the_os_code_and_get_a_useful_kind() {
        let e = etw_error("StartTraceW", 5);
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(os_error_code(&e), Some(5));
        let msg = e.to_string();
        assert!(msg.contains("StartTraceW"), "{msg}");
        assert!(msg.contains("os error 5"), "{msg}");

        let e = etw_error("StartTraceW", 183);
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(os_error_code(&e), Some(183));

        let e = etw_error("ControlTraceW", 4201);
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
        assert_eq!(os_error_code(&e), Some(4201));

        let e = etw_error("EnableTraceEx2", 87);
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(os_error_code(&e), Some(87));
    }

    #[test]
    fn os_error_code_reads_plain_os_errors_too() {
        assert_eq!(os_error_code(&io::Error::from_raw_os_error(5)), Some(5));
        assert_eq!(os_error_code(&io::Error::other("x")), None);
    }

    #[test]
    fn not_found_is_recognised_for_stale_cleanup() {
        assert!(is_not_found(ERROR_WMI_INSTANCE_NOT_FOUND.0));
        assert!(!is_not_found(5));
        assert!(!is_not_found(0));
    }

    // ------------------------------------------- shared state (no ETW needed)

    fn info(pid: u32, image: &str) -> ProcInfo {
        ProcInfo {
            pid,
            ppid: 1,
            image: image.into(),
        }
    }

    #[test]
    fn events_before_the_first_snapshot_are_reapplied_on_top_of_it() {
        let s = Shared::new();
        // Delivered after the provider was enabled, before seeding.
        s.push(ProcEvent::Started(info(30, "new.exe")));
        s.push(ProcEvent::Stopped { pid: 20 });
        // The snapshot was taken before those took effect.
        let changed = s
            .reconcile_with(|| Ok(vec![info(10, "a.exe"), info(20, "b.exe")]))
            .unwrap();
        // 10 and 20 added, 30 (applied before seeding) removed.
        assert_eq!(changed, 3);
        assert_eq!(s.snapshot(), vec![info(10, "a.exe"), info(30, "new.exe")]);
        // Recording is over: later events apply once, nothing is kept.
        s.push(ProcEvent::Stopped { pid: 10 });
        assert!(s.lock().recording.is_none());
        assert_eq!(s.snapshot(), vec![info(30, "new.exe")]);
    }

    #[test]
    fn events_during_a_reconcile_snapshot_are_not_lost() {
        let s = Shared::new();
        s.reconcile_with(|| Ok(vec![info(10, "a.exe"), info(20, "game.exe")]))
            .unwrap();
        // The game exits and something starts WHILE the snapshot is taken;
        // the snapshot (taken before) still lists the game.
        s.reconcile_with(|| {
            s.push(ProcEvent::Stopped { pid: 20 });
            s.push(ProcEvent::Started(info(40, "c.exe")));
            Ok(vec![info(10, "a.exe"), info(20, "game.exe")])
        })
        .unwrap();
        assert_eq!(s.snapshot(), vec![info(10, "a.exe"), info(40, "c.exe")]);
    }

    #[test]
    fn a_failed_reconcile_leaves_the_table_and_stops_recording() {
        let s = Shared::new();
        s.reconcile_with(|| Ok(vec![info(10, "a.exe")])).unwrap();
        let r = s.reconcile_with(|| {
            s.push(ProcEvent::Started(info(11, "b.exe")));
            Err(io::Error::other("snapshot failed"))
        });
        assert!(r.is_err());
        assert_eq!(s.snapshot(), vec![info(10, "a.exe"), info(11, "b.exe")]);
        assert!(s.lock().recording.is_none());
    }

    #[test]
    fn callback_routing_by_provider() {
        let s = Shared::new();
        s.reconcile_with(|| Ok(Vec::new())).unwrap();
        let start = start_props(50, 4, r"\Device\HarddiskVolume3\x\cmd.exe");
        // Another provider with the same id: ignored.
        s.on_record(GUID::from_u128(1), 1, &start);
        assert!(s.snapshot().is_empty());
        s.on_record(KERNEL_PROCESS_PROVIDER, 1, &start);
        assert_eq!(
            s.snapshot(),
            vec![ProcInfo {
                pid: 50,
                ppid: 4,
                image: "cmd.exe".into()
            }]
        );
        // Lost-event notification: counted and flagged, table untouched.
        assert!(!s.lost_pending.load(Ordering::SeqCst));
        s.on_record(RT_LOST_EVENT, 32, &|_| None);
        assert_eq!(s.rt_lost.load(Ordering::SeqCst), 1);
        assert!(s.lost_pending.load(Ordering::SeqCst));
        assert_eq!(s.snapshot().len(), 1);
        s.on_record(KERNEL_PROCESS_PROVIDER, 2, &start);
        assert!(s.snapshot().is_empty());
    }

    #[test]
    fn callback_ignores_a_null_record() {
        // SAFETY: on_event checks for null before touching anything.
        unsafe { on_event(std::ptr::null_mut()) };
    }

    #[test]
    fn property_names_are_static_wide_strings() {
        for name in ["ProcessID", "ParentProcessID", "ImageName"] {
            let (w, _) = prop_name(name).unwrap();
            // SAFETY: w! yields a static NUL-terminated UTF-16 literal.
            assert_eq!(unsafe { w.to_string() }.unwrap(), name);
        }
        assert!(prop_name("ImageName").unwrap().1);
        assert!(!prop_name("ProcessID").unwrap().1);
        assert!(prop_name("Other").is_none());
    }
}
