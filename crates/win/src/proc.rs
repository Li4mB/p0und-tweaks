//! Process snapshots by name, and the single place that opens process handles.
//!
//! This module is the choke point for anything that touches processes.
//! [`snapshot`] and [`fresh_target`] offer names and ids only: a Toolhelp
//! snapshot is a read-only list copied out by the system, and no handle to
//! any listed process is opened for it.
//!
//! The workspace static check (`crates/core/tests/choke_point.rs`) allows the
//! open-process Win32 call in this file alone, only inside functions that
//! take an `&AllowedTarget`, and only with one of the named rights constants
//! [`IDENTITY_RIGHTS`], [`DEV_RIGHTS`] or [`JOB_RIGHTS`] as its first
//! argument. The rules, in the order every open function applies them:
//!
//! 1. The caller authorizes the target by NAME with
//!    `p0und_core::guard::authorize` (pid + image from a snapshot row or a
//!    journal key), which refuses games and anti-cheat. Only that makes an
//!    `AllowedTarget`.
//! 2. Before ANY handle is opened, the live name of the pid is checked
//!    without a handle: [`live_image_of`]
//!    (`NtQuerySystemInformation(SystemProcessIdInformation)`) and
//!    [`precheck_live_name`]. A pid that is gone, now runs another image, or
//!    runs a protected name or path is refused here. If the NT query fails,
//!    a [`fresh_target`] snapshot name check is used instead; if that fails
//!    too, the open is refused (fail closed).
//! 3. One open with [`IDENTITY_RIGHTS`] (query-limited) reads the full image
//!    path and creation time: still running, the file name equals the
//!    target's, the full path is not protected, and (with an expected
//!    [`ProcKey`]) the creation time equals the key's.
//! 4. Only then is the handle that is kept opened, and its identity must
//!    equal the probe's.
//!
//! Remaining window: a pid that is freed and reused in the microseconds
//! between the name query (step 2) and the identity open (step 3) receives
//! one query-limited open without having been pre-checked; step 3 then
//! refuses it before anything else is done. This is inherent to pids and
//! tiny.
//!
//! [`identify_dev_process`] is the cheap identity read for the dev-mode
//! controller: steps 1 to 3 (one NT name query, one query-limited open
//! closed before it returns), no snapshot.
//!
//! Refusals (gone, another instance, protected) carry a [`Refusal`]
//! ([`refusal_of`]) so callers can tell them from real OS failures.
//! [`nt_name_queries`], [`snapshots_taken`] and [`process_opens`] count the
//! work for tests and diagnostics.
//!
//! Rights, least privilege:
//!
//! - [`open_dev_process`] and [`open_dev_process_verified`] keep
//!   [`DEV_RIGHTS`] (query-limited, set-information): enough for priority
//!   class, affinity, I/O and memory priority, and nothing else.
//! - [`open_dev_process_for_job`] keeps [`JOB_RIGHTS`], which adds set-quota
//!   and terminate, both required by the job-assignment API
//!   (`AssignProcessToJobObject`). Nothing in this program ends a process.
//!
//! Inheritance (important for reversibility): priority class, affinity, I/O
//! priority and memory priority are all INHERITED by processes a demoted
//! process creates afterwards. Restoring the parent does not reach those
//! children, and a child's own read-back is already the demoted state. So a
//! process first seen while dev mode is active must not journal its own
//! already-demoted read-back as its original: the controller
//! (`p0und_core::devctl`) passes its nearest confined ancestor's journalled
//! original as the baseline
//! ([`DevProcess::apply_dev_profile_with_baseline`]), and
//! [`ProcSettings::looks_like_profile`] detects inherited demotion. The
//! journal records each process by [`ProcKey`] (pid + creation time +
//! image), and recovery re-opens with [`open_dev_process_verified`] so a
//! reused pid never receives someone else's settings.

use std::ffi::c_void;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};

use p0und_core::devmode::{DevLimits, PriorityClass, ProcInfo};
use p0und_core::guard::{is_protected, AllowedTarget, ProcessTarget};
use p0und_core::procsettings::{
    check_restorable as check_restorable_code, IO_PRIORITY_LOW, MEMORY_PRIORITY_LOW,
};
/// The journal types and their pure rules live in `p0und_core::procsettings`
/// (shared with the dev-mode controller); re-exported so existing paths keep
/// working.
pub use p0und_core::procsettings::{ProcKey, ProcSettings};

use windows::core::{s, w, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_INVALID_PARAMETER, ERROR_NO_MORE_FILES, FILETIME, HANDLE,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Threading::{
    GetExitCodeProcess, GetPriorityClass, GetProcessAffinityMask, GetProcessId,
    GetProcessInformation, GetProcessTimes, OpenProcess, ProcessMemoryPriority,
    QueryFullProcessImageNameW, SetPriorityClass, SetProcessAffinityMask, SetProcessInformation,
    BELOW_NORMAL_PRIORITY_CLASS, IDLE_PRIORITY_CLASS, MEMORY_PRIORITY, MEMORY_PRIORITY_INFORMATION,
    PROCESS_ACCESS_RIGHTS, PROCESS_CREATION_FLAGS, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_INFORMATION, PROCESS_SET_QUOTA,
    PROCESS_TERMINATE,
};

/// Closes the snapshot handle when dropped, on every return path.
struct SnapshotHandle(HANDLE);

impl Drop for SnapshotHandle {
    fn drop(&mut self) {
        // Nothing useful can be done if closing fails.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

fn to_io(e: windows::core::Error) -> io::Error {
    io::Error::other(e)
}

/// Convert a fixed UTF-16 buffer to a `String`, up to the first NUL
/// (or the whole buffer if there is none), replacing invalid units.
fn utf16_until_nul(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// Snapshots taken by [`snapshot`] in this process so far.
static SNAPSHOTS_TAKEN: AtomicU64 = AtomicU64::new(0);

/// Number of [`snapshot`] calls (including those inside [`fresh_target`]
/// and the open functions) in this process so far. For diagnostics and for
/// tests proving a path takes no snapshot.
pub fn snapshots_taken() -> u64 {
    SNAPSHOTS_TAKEN.load(Ordering::Relaxed)
}

/// List all running processes as (pid, parent pid, bare image name).
///
/// Pid 0 (the idle pseudo-process) is skipped. Names only: no process handle
/// of any kind is opened.
pub fn snapshot() -> io::Result<Vec<ProcInfo>> {
    SNAPSHOTS_TAKEN.fetch_add(1, Ordering::Relaxed);
    // SAFETY: plain call; the returned handle is owned by the guard below.
    let snap =
        SnapshotHandle(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }.map_err(to_io)?);

    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut out = Vec::new();

    // SAFETY: `entry` is a valid PROCESSENTRY32W with dwSize set; the snapshot
    // handle stays open until `snap` drops at the end of this function.
    let mut next = unsafe { Process32FirstW(snap.0, &mut entry) };
    loop {
        match next {
            Ok(()) => {
                if entry.th32ProcessID != 0 {
                    out.push(ProcInfo {
                        pid: entry.th32ProcessID,
                        ppid: entry.th32ParentProcessID,
                        image: utf16_until_nul(&entry.szExeFile),
                    });
                }
            }
            Err(e) if e.code() == ERROR_NO_MORE_FILES.to_hresult() => break,
            Err(e) => return Err(to_io(e)),
        }
        // SAFETY: as above.
        next = unsafe { Process32NextW(snap.0, &mut entry) };
    }
    Ok(out)
}

/// Build a [`ProcessTarget`] for `pid` from a NEW snapshot; `None` if no such
/// process is running now.
///
/// Pids are reused, so a pid or image remembered from an earlier snapshot
/// proves nothing by itself; the open functions re-check the live name of
/// the pid (handle-free) right before opening anything. This is also the
/// fail-closed fallback of that check when the NT name query fails.
pub fn fresh_target(pid: u32) -> io::Result<Option<ProcessTarget>> {
    Ok(snapshot()?
        .into_iter()
        .find(|p| p.pid == pid)
        .map(|p| ProcessTarget {
            pid: p.pid,
            image: p.image,
        }))
}

// ---- process handles (dev mode) ----

/// Rights of the first, identity-checking handle: read the image path and
/// times, nothing else.
pub const IDENTITY_RIGHTS: PROCESS_ACCESS_RIGHTS = PROCESS_QUERY_LIMITED_INFORMATION;

/// Rights kept by a [`DevProcess`] for the per-process dev profile:
///
/// - `PROCESS_QUERY_LIMITED_INFORMATION`: identity re-read, priority class,
///   affinity, I/O and memory priority read-back, job membership.
/// - `PROCESS_SET_INFORMATION`: priority class, affinity, I/O and memory
///   priority.
pub const DEV_RIGHTS: PROCESS_ACCESS_RIGHTS =
    PROCESS_ACCESS_RIGHTS(PROCESS_QUERY_LIMITED_INFORMATION.0 | PROCESS_SET_INFORMATION.0);

/// Rights kept by a [`DevProcess`] opened for job assignment
/// ([`open_dev_process_for_job`] only): [`DEV_RIGHTS`] plus
/// `PROCESS_SET_QUOTA` and `PROCESS_TERMINATE`, both required by
/// `AssignProcessToJobObject`. Terminate is never used to end anything.
pub const JOB_RIGHTS: PROCESS_ACCESS_RIGHTS = PROCESS_ACCESS_RIGHTS(
    PROCESS_QUERY_LIMITED_INFORMATION.0
        | PROCESS_SET_INFORMATION.0
        | PROCESS_SET_QUOTA.0
        | PROCESS_TERMINATE.0,
);

/// Owned process handle, closed when dropped on every path.
struct ProcHandle(HANDLE);

// SAFETY: a process handle is a kernel object reference valid in the whole
// process; the kernel calls made through it are thread-safe.
unsafe impl Send for ProcHandle {}

impl Drop for ProcHandle {
    fn drop(&mut self) {
        // SAFETY: the handle was returned by a successful open and is owned
        // exclusively by this guard. Nothing useful can be done on failure.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Lowercased last path component, exactly as given (no trimming). `None`
/// if empty.
fn file_name_lower(image_or_path: &str) -> Option<String> {
    let name = image_or_path
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or_default()
        .to_lowercase();
    (!name.is_empty()).then_some(name)
}

/// True if both name the same image file: last path component, compared
/// exactly after case folding. Two empty names never match.
fn same_image(a: &str, b: &str) -> bool {
    match (file_name_lower(a), file_name_lower(b)) {
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

/// Win32 priority class for a [`PriorityClass`].
pub(crate) fn priority_class_flag(c: PriorityClass) -> PROCESS_CREATION_FLAGS {
    match c {
        PriorityClass::BelowNormal => BELOW_NORMAL_PRIORITY_CLASS,
        PriorityClass::Idle => IDLE_PRIORITY_CLASS,
    }
}

/// Why an open was refused because the target is not (or no longer) the
/// expected, allowed process instance. Carried inside the `io::Error` of the
/// open functions (see [`refusal_of`]); any error WITHOUT one is a real
/// failure (for example access denied by the OS on a live process).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// No such process now: the pid is not running (or the process has
    /// exited and only its object lingers). Kind `NotFound`.
    Gone,
    /// Another process instance: a different pid, image or creation time
    /// than expected (a reused pid). Kind `PermissionDenied` or
    /// `InvalidData`.
    Mismatch,
    /// The image name or full path is protected (game or anti-cheat).
    /// Kind `PermissionDenied`.
    Protected,
}

/// Payload of a refusal error: the classification plus the message shown.
#[derive(Debug)]
struct RefusalError {
    why: Refusal,
    msg: String,
}

impl std::fmt::Display for RefusalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.msg)
    }
}

impl std::error::Error for RefusalError {}

fn refused(why: Refusal, kind: io::ErrorKind, msg: String) -> io::Error {
    io::Error::new(kind, RefusalError { why, msg })
}

/// The refusal an error from this module's open or identify functions
/// carries; `None` for every other error (a real failure).
pub fn refusal_of(e: &io::Error) -> Option<Refusal> {
    e.get_ref()
        .and_then(|inner| inner.downcast_ref::<RefusalError>())
        .map(|r| r.why)
}

fn mismatch(msg: String) -> io::Error {
    refused(Refusal::Mismatch, io::ErrorKind::PermissionDenied, msg)
}

fn protected(msg: String) -> io::Error {
    refused(Refusal::Protected, io::ErrorKind::PermissionDenied, msg)
}

fn gone(pid: u32, image: &str, what: &str) -> io::Error {
    refused(
        Refusal::Gone,
        io::ErrorKind::NotFound,
        format!("pid {pid} ({image}) {what}"),
    )
}

/// `GetExitCodeProcess` value of a process that is still running.
const STILL_ACTIVE_CODE: u32 = 259;

/// True if an exit code says the process has ended. (A process that itself
/// exits with 259 looks alive here; the identity checks still apply.)
fn exited(code: u32) -> bool {
    code != STILL_ACTIVE_CODE
}

/// Map a failed open: `ERROR_INVALID_PARAMETER` is what Windows returns for
/// a pid that is not running, so it is [`Refusal::Gone`]; anything else
/// (access denied, ...) is a real failure and keeps the OS error.
fn open_error(pid: u32, e: windows::core::Error) -> io::Error {
    if e.code() == ERROR_INVALID_PARAMETER.to_hresult() {
        refused(
            Refusal::Gone,
            io::ErrorKind::NotFound,
            format!("pid {pid} is not running ({e})"),
        )
    } else {
        io::Error::other(e)
    }
}

/// What identifies one process instance: pid plus creation time (pids are
/// reused, the pair is not), and its full image path.
#[derive(Debug, PartialEq, Eq)]
struct Identity {
    pid: u32,
    created: u64,
    path: String,
}

/// Read the identity behind `h` (which needs query-limited rights).
fn identity(h: &ProcHandle) -> io::Result<Identity> {
    // SAFETY: `h` is an open process handle owned by the caller.
    let pid = unsafe { GetProcessId(h.0) };
    if pid == 0 {
        return Err(io::Error::last_os_error());
    }

    let mut buf = vec![0u16; 32_768];
    let mut len = buf.len() as u32;
    // SAFETY: `buf` holds `len` u16s and outlives the call; on success `len`
    // is the number of characters written, without the NUL.
    unsafe {
        QueryFullProcessImageNameW(h.0, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len)
    }
    .map_err(to_io)?;
    let path = String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())]);

    let (mut created, mut exited, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    // SAFETY: all four out-pointers are valid FILETIMEs on this stack frame.
    unsafe { GetProcessTimes(h.0, &mut created, &mut exited, &mut kernel, &mut user) }
        .map_err(to_io)?;
    let created = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
    Ok(Identity { pid, created, path })
}

/// The process behind `id` must be `pid`, have the file name `image`, and its
/// full path must not be protected (this is where the guard's directory
/// rules, such as `Riot Games\`, finally see a full path).
fn check_identity(id: &Identity, pid: u32, image: &str) -> io::Result<()> {
    if id.pid != pid {
        return Err(refused(
            Refusal::Mismatch,
            io::ErrorKind::InvalidData,
            format!("handle for pid {pid} refers to pid {}", id.pid),
        ));
    }
    if !same_image(&id.path, image) {
        return Err(mismatch(format!(
            "pid {pid} is {:?}, not {image:?}; refusing",
            id.path
        )));
    }
    if is_protected(&id.path) {
        return Err(protected(format!(
            "pid {pid} image {:?} is protected; refusing",
            id.path
        )));
    }
    Ok(())
}

/// With an `expected` key, its pid and image (case-insensitive) must equal
/// the target's. Pure; runs before anything is opened.
fn check_expected(expected: Option<&ProcKey>, pid: u32, image: &str) -> io::Result<()> {
    match expected {
        Some(e) if e.pid != pid || !same_image(&e.image, image) => Err(identity_changed(format!(
            "expected pid {} {:?}, target is pid {pid} {image:?}",
            e.pid, e.image
        ))),
        _ => Ok(()),
    }
}

/// With an `expected` key, the creation time read from the process must
/// equal the key's (a reused pid has a different one).
fn check_created(expected: Option<&ProcKey>, id: &Identity) -> io::Result<()> {
    match expected {
        Some(e) if e.created != id.created => Err(identity_changed(format!(
            "pid {} was created at {}, the journal expects {}",
            id.pid, id.created, e.created
        ))),
        _ => Ok(()),
    }
}

/// Which handle to keep after the identity check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Purpose {
    /// [`DEV_RIGHTS`]: per-process settings only.
    Dev,
    /// [`JOB_RIGHTS`]: also job assignment.
    Job,
}

/// An open, identity-checked handle to one authorized dev process, with
/// exactly [`DEV_RIGHTS`] (or [`JOB_RIGHTS`] when opened for a job). Closed
/// when dropped. Only the open functions of this module make one.
pub struct DevProcess {
    handle: ProcHandle,
    pid: u32,
    created: u64,
    image: String,
    path: String,
    purpose: Purpose,
}

impl std::fmt::Debug for DevProcess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DevProcess")
            .field("pid", &self.pid)
            .field("created", &self.created)
            .field("image", &self.image)
            .field("path", &self.path)
            .field("purpose", &self.purpose)
            .finish_non_exhaustive()
    }
}

fn identity_changed(msg: String) -> io::Error {
    mismatch(format!("process identity changed: {msg}; refusing"))
}

/// Exit code of the process behind `h` (query-limited rights suffice).
fn exit_code(h: &ProcHandle) -> io::Result<u32> {
    let mut code = 0u32;
    // SAFETY: `h` is an open process handle owned by the caller; `code` is a
    // valid out-pointer on this stack frame.
    unsafe { GetExitCodeProcess(h.0, &mut code) }.map_err(to_io)?;
    Ok(code)
}

// ---- handle-free live-name pre-check ----

/// What the system says runs under a pid right now, read WITHOUT opening
/// any process handle ([`live_image_of`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveImage {
    /// No process has this pid.
    Gone,
    /// The process's image as an NT device path
    /// (`\Device\HarddiskVolume3\...\node.exe`); empty for system processes
    /// that have no image file.
    Image { nt_path: String },
}

/// `SYSTEM_INFORMATION_CLASS` value `SystemProcessIdInformation`.
const SYSTEM_PROCESS_ID_INFORMATION: u32 = 88;
/// `STATUS_INFO_LENGTH_MISMATCH`: the name buffer is too small.
const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC000_0004_u32 as i32;
/// `STATUS_INVALID_CID`: no process with this id.
const STATUS_INVALID_CID: i32 = 0xC000_000B_u32 as i32;
/// `STATUS_NOT_FOUND`.
const STATUS_NOT_FOUND: i32 = 0xC000_0225_u32 as i32;
/// First name buffer, in bytes (enough for typical paths).
const FIRST_NAME_BYTES: u16 = 1024;

/// `UNICODE_STRING`: `length` and `maximum_length` are in BYTES.
#[repr(C)]
struct UnicodeString {
    length: u16,
    maximum_length: u16,
    buffer: *mut u16,
}

/// `SYSTEM_PROCESS_ID_INFORMATION { HANDLE ProcessId; UNICODE_STRING ImageName; }`.
#[repr(C)]
struct SystemProcessIdInformation {
    process_id: usize,
    image_name: UnicodeString,
}

type NtSysInfoFn = unsafe extern "system" fn(u32, *mut c_void, u32, *mut u32) -> i32;

/// NT name queries made by [`live_image_of`] in this process so far.
static NT_NAME_QUERIES: AtomicU64 = AtomicU64::new(0);

/// Number of [`live_image_of`] calls so far (diagnostics and tests).
pub fn nt_name_queries() -> u64 {
    NT_NAME_QUERIES.load(Ordering::Relaxed)
}

/// Process opens attempted by this module so far (identity probes and kept
/// handles), counted right before each open-process call. For tests that
/// prove a refusal happened without any handle.
static PROCESS_OPENS: AtomicU64 = AtomicU64::new(0);

/// Number of open-process calls attempted so far.
pub fn process_opens() -> u64 {
    PROCESS_OPENS.load(Ordering::Relaxed)
}

/// The first `length_bytes / 2` units of `buf` (clamped), as text.
fn decode_image_name(buf: &[u16], length_bytes: u16) -> String {
    let n = (usize::from(length_bytes) / 2).min(buf.len());
    String::from_utf16_lossy(&buf[..n])
}

/// The image the process with `pid` runs, from
/// `NtQuerySystemInformation(SystemProcessIdInformation)`. Opens NO process
/// handle (this is how the system's own tools name processes they may not
/// open). `Gone` when no such process exists. An error when the query is
/// unavailable or fails otherwise; callers then fall back to a snapshot.
pub fn live_image_of(pid: u32) -> io::Result<LiveImage> {
    NT_NAME_QUERIES.fetch_add(1, Ordering::Relaxed);
    let f = ntdll_export(s!("NtQuerySystemInformation"))?;
    // SAFETY: the export has this signature (documented in winternl.h).
    let f: NtSysInfoFn = unsafe { std::mem::transmute(f) };
    let mut capacity = FIRST_NAME_BYTES;
    for attempt in 0..2 {
        let mut buf = vec![0u16; usize::from(capacity) / 2];
        let mut info = SystemProcessIdInformation {
            process_id: pid as usize,
            image_name: UnicodeString {
                length: 0,
                maximum_length: capacity,
                buffer: buf.as_mut_ptr(),
            },
        };
        let mut returned = 0u32;
        // SAFETY: `info` is a SYSTEM_PROCESS_ID_INFORMATION on this stack
        // frame of the size passed; its name buffer points at `buf`, which
        // holds `capacity` bytes and outlives the call; `returned` is a
        // valid out-pointer.
        let status = unsafe {
            f(
                SYSTEM_PROCESS_ID_INFORMATION,
                (&mut info as *mut SystemProcessIdInformation).cast(),
                std::mem::size_of::<SystemProcessIdInformation>() as u32,
                &mut returned,
            )
        };
        match status {
            s if s >= 0 => {
                return Ok(LiveImage::Image {
                    nt_path: decode_image_name(&buf, info.image_name.length),
                })
            }
            STATUS_INVALID_CID | STATUS_NOT_FOUND => return Ok(LiveImage::Gone),
            STATUS_INFO_LENGTH_MISMATCH if attempt == 0 => {
                // The required size comes back in MaximumLength (bytes).
                let need = info.image_name.maximum_length;
                capacity = if need > capacity { need } else { u16::MAX - 1 };
                capacity &= !1;
            }
            other => {
                return Err(io::Error::other(format!(
                    "NtQuerySystemInformation(SystemProcessIdInformation) for pid {pid} \
                     failed: NTSTATUS {:#010x}",
                    other as u32
                )))
            }
        }
    }
    Err(io::Error::other(format!(
        "image name of pid {pid} did not fit the buffer"
    )))
}

/// Pure check of what runs under the pid now against the image we expect,
/// before any handle: gone; another file name (identity changed); or a
/// protected name or path (the directory rules such as `Riot Games\` and
/// `Epic Games\Fortnite\` apply to the NT device path as well).
pub fn precheck_live_name(live: &LiveImage, expected_image: &str) -> Result<(), Refusal> {
    match live {
        LiveImage::Gone => Err(Refusal::Gone),
        LiveImage::Image { nt_path } => {
            let name = file_name_lower(nt_path).unwrap_or_default();
            if is_protected(&name) || is_protected(nt_path) {
                Err(Refusal::Protected)
            } else if !same_image(nt_path, expected_image) {
                Err(Refusal::Mismatch)
            } else {
                Ok(())
            }
        }
    }
}

/// Where the pre-check gets live names: the NT query, with a snapshot as
/// the fallback. A trait so the order of checks is unit-tested.
trait LiveNames {
    fn nt_image(&mut self, pid: u32) -> io::Result<LiveImage>;
    /// The bare image name of `pid` from a new snapshot; `None` if absent.
    fn snapshot_image(&mut self, pid: u32) -> io::Result<Option<String>>;
}

/// The real sources.
struct SystemNames;

impl LiveNames for SystemNames {
    fn nt_image(&mut self, pid: u32) -> io::Result<LiveImage> {
        live_image_of(pid)
    }
    fn snapshot_image(&mut self, pid: u32) -> io::Result<Option<String>> {
        Ok(fresh_target(pid)?.map(|t| t.image))
    }
}

/// The refusal error for a pre-check result.
fn precheck_error(r: Refusal, pid: u32, image: &str, live: &str) -> io::Error {
    match r {
        Refusal::Gone => gone(pid, image, "is not running"),
        Refusal::Protected => protected(format!(
            "pid {pid} is now {live:?}, which is protected; refusing"
        )),
        Refusal::Mismatch => identity_changed(format!("pid {pid} is now {live:?}, not {image:?}")),
    }
}

/// The handle-free name check: the NT query; if it fails, the snapshot name
/// check (the older guarantee); if that fails too, refuse. FAIL CLOSED.
fn live_name_check(pid: u32, image: &str, names: &mut dyn LiveNames) -> io::Result<()> {
    match names.nt_image(pid) {
        Ok(live) => {
            let shown = match &live {
                LiveImage::Gone => String::new(),
                LiveImage::Image { nt_path } => nt_path.clone(),
            };
            precheck_live_name(&live, image).map_err(|r| precheck_error(r, pid, image, &shown))
        }
        Err(nt_err) => match names.snapshot_image(pid) {
            Ok(None) => Err(precheck_error(Refusal::Gone, pid, image, "")),
            Ok(Some(snap)) => {
                let r = if is_protected(&snap) {
                    Err(Refusal::Protected)
                } else if !same_image(&snap, image) {
                    Err(Refusal::Mismatch)
                } else {
                    Ok(())
                };
                r.map_err(|r| precheck_error(r, pid, image, &snap))
            }
            Err(snap_err) => Err(io::Error::other(format!(
                "cannot name pid {pid} before opening it (NT query: {nt_err}; snapshot: \
                 {snap_err}); refusing"
            ))),
        },
    }
}

/// The order of checks before the FIRST open of every path: the guard on
/// the target's image (defence in depth after `authorize`), then the
/// handle-free live-name pre-check, and only then `open`. Any refusal
/// returns before `open` is called, so no handle exists.
fn prechecked_open<H>(
    target: &AllowedTarget,
    names: &mut dyn LiveNames,
    open: impl FnOnce() -> io::Result<H>,
) -> io::Result<H> {
    let image = target.image();
    if is_protected(image) {
        return Err(protected(format!("{image:?} is protected; refusing")));
    }
    live_name_check(target.pid(), image, names)?;
    PROCESS_OPENS.fetch_add(1, Ordering::Relaxed);
    open()
}

/// The identity probe shared by every path: [`prechecked_open`] (guard,
/// handle-free live-name pre-check), then ONE open with [`IDENTITY_RIGHTS`]
/// only, then: still running (an exited process whose object lingers is
/// [`Refusal::Gone`]), the pid, full image path and creation time read
/// back, the file name equal to the target's image and the full path not
/// protected ([`check_identity`]). The probe handle is returned owned by its
/// guard (closed when dropped); on any error it is already closed.
fn probe(target: &AllowedTarget) -> io::Result<(ProcHandle, Identity)> {
    let pid = target.pid();
    let image = target.image();
    let h = prechecked_open(target, &mut SystemNames, || {
        // SAFETY: plain call; the handle is owned by the guard at once and
        // closed on every path.
        unsafe { OpenProcess(IDENTITY_RIGHTS, false, pid) }
            .map(ProcHandle)
            .map_err(|e| open_error(pid, e))
    })?;
    if exited(exit_code(&h)?) {
        return Err(gone(pid, image, "has exited"));
    }
    let id = identity(&h)?;
    check_identity(&id, pid, image)?;
    Ok((h, id))
}

/// The identity of an authorized process, cheaply: [`probe`] only (the
/// handle-free live-name pre-check, then one open with [`IDENTITY_RIGHTS`],
/// closed before return), NO snapshot unless the NT name query fails.
/// Returns `ProcKey { pid, created, image }` with the target's own
/// (snapshot) image name. Refusals as in [`probe`]: [`Refusal::Gone`]
/// (`NotFound`) when the pid is not running, [`Refusal::Mismatch`] /
/// [`Refusal::Protected`] (`PermissionDenied`) when it runs another file or
/// a protected one; these are decided before any open where possible.
///
/// The dev-mode controller calls this for every new pid it selects, so it
/// must stay cheap: one NT name query and one open, instead of
/// [`fresh_target`]'s full snapshot (about 9 ms).
pub fn identify_dev_process(target: &AllowedTarget) -> io::Result<ProcKey> {
    let (h, id) = probe(target)?;
    drop(h);
    Ok(ProcKey {
        pid: id.pid,
        created: id.created,
        image: target.image().to_string(),
    })
}

/// The shared open procedure. Steps, any failure closing everything opened
/// so far and returning before the next step:
///
/// 1. With an `expected` key, its pid and image must equal the target's
///    (pure, nothing queried).
/// 2. [`probe`]: the guard on the target's image; the handle-free live-name
///    pre-check ([`live_image_of`] + [`precheck_live_name`], falling back to
///    a snapshot name check if the NT query fails; refused if both fail):
///    gone, another image, or a protected name or path are refused HERE,
///    before any handle exists. Then one open with [`IDENTITY_RIGHTS`]
///    only; still running; pid, full image path and creation time; the
///    file name must equal the target's image and the full path must not be
///    protected. With an `expected` key, the creation time must equal it
///    (`PermissionDenied`, "process identity changed").
/// 3. Open again with the purpose's rights and read the identity again:
///    same pid, creation time and path, or `InvalidData`. Holding the handle
///    pins the process object, so the identity cannot change after this.
///
/// No path takes a snapshot unless the NT name query fails. Every refusal
/// carries a [`Refusal`] (see [`refusal_of`]).
fn open_checked(
    target: &AllowedTarget,
    purpose: Purpose,
    expected: Option<&ProcKey>,
) -> io::Result<DevProcess> {
    let pid = target.pid();
    let image = target.image();
    check_expected(expected, pid, image)?;

    let (probe_handle, first) = probe(target)?;
    check_created(expected, &first)?;

    PROCESS_OPENS.fetch_add(1, Ordering::Relaxed);
    let kept = match purpose {
        // SAFETY: plain call; the handle is owned by the guard at once and
        // closed on every path.
        Purpose::Dev => unsafe { OpenProcess(DEV_RIGHTS, false, pid) },
        // SAFETY: as above.
        Purpose::Job => unsafe { OpenProcess(JOB_RIGHTS, false, pid) },
    };
    let handle = ProcHandle(kept.map_err(|e| open_error(pid, e))?);
    let second = identity(&handle)?;
    if second != first {
        return Err(refused(
            Refusal::Mismatch,
            io::ErrorKind::InvalidData,
            format!("pid {pid} changed identity between opens ({first:?} -> {second:?}); refusing"),
        ));
    }
    drop(probe_handle);

    Ok(DevProcess {
        handle,
        pid,
        created: second.created,
        image: image.to_string(),
        path: second.path,
        purpose,
    })
}

/// Open an authorized process for the per-process dev profile, keeping
/// [`DEV_RIGHTS`]. See [`open_checked`] for the verification steps.
pub fn open_dev_process(target: &AllowedTarget) -> io::Result<DevProcess> {
    open_checked(target, Purpose::Dev, None)
}

/// Like [`open_dev_process`], and additionally refuses (`PermissionDenied`,
/// "process identity changed", [`Refusal::Mismatch`]) unless pid, creation
/// time and image (case-insensitive) equal `expected`. Recovery and the
/// dev-mode backend use this, so journalled settings only ever go back to
/// the very process they came from. Takes NO snapshot (see
/// [`open_checked`] step 2): the probe's full-path and creation-time
/// comparison with `expected` is the identity proof.
pub fn open_dev_process_verified(
    target: &AllowedTarget,
    expected: &ProcKey,
) -> io::Result<DevProcess> {
    open_checked(target, Purpose::Dev, Some(expected))
}

/// Open an authorized process for job assignment, keeping [`JOB_RIGHTS`]
/// (adds set-quota and terminate, which `AssignProcessToJobObject`
/// requires; terminate is never used to end anything). Only
/// `DevJob::assign_target` uses this.
pub fn open_dev_process_for_job(target: &AllowedTarget) -> io::Result<DevProcess> {
    open_checked(target, Purpose::Job, None)
}

/// [`open_dev_process_for_job`] verified against `expected` exactly as
/// [`open_dev_process_verified`] is (pid, creation time, image; no
/// snapshot). The dev host assigns journalled processes to the caps job
/// through this.
pub fn open_dev_process_for_job_verified(
    target: &AllowedTarget,
    expected: &ProcKey,
) -> io::Result<DevProcess> {
    open_checked(target, Purpose::Job, Some(expected))
}

/// `NtSetInformationProcess` / `NtQueryInformationProcess` class for the I/O
/// priority hint (`ProcessIoPriority`). Not exposed through the documented
/// `SetProcessInformation`, so the ntdll entry points are loaded at run time.
const PROCESS_IO_PRIORITY_CLASS: u32 = 33;

/// Requested affinity intersected with the processors the process may use.
/// Refused (`InvalidInput`) when nothing is left: an empty affinity is never
/// applied.
pub(crate) fn effective_affinity(requested: u64, allowed: u64) -> io::Result<u64> {
    match requested & allowed {
        0 => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "affinity mask {requested:#x} has no processor in common with the allowed \
                 mask {allowed:#x}; nothing applied"
            ),
        )),
        m => Ok(m),
    }
}

/// Check settings (possibly read back from a journal) before restoring any
/// of them (see `p0und_core::procsettings::check_restorable`: never
/// realtime, non-empty affinity, I/O at most normal, memory 1..=5) and
/// return the priority class flag to set. `InvalidData` otherwise.
fn check_restorable(s: &ProcSettings) -> io::Result<PROCESS_CREATION_FLAGS> {
    check_restorable_code(s).map(PROCESS_CREATION_FLAGS)
}

/// The per-process operations the profile logic needs. Implemented by
/// [`DevProcess`]; a fake implements it in unit tests so refusal and
/// rollback are tested without real processes.
trait ProcOps {
    fn read(&self) -> io::Result<ProcSettings>;
    /// Processors the process may use.
    fn allowed_mask(&self) -> io::Result<u64>;
    fn write_class(&self, class: PROCESS_CREATION_FLAGS) -> io::Result<()>;
    /// `mask` is already intersected and non-empty.
    fn write_affinity(&self, mask: u64) -> io::Result<()>;
    fn write_io(&self, hint: u32) -> io::Result<()>;
    fn write_memory(&self, priority: u32) -> io::Result<()>;
}

/// Restore `s`: validate everything first, then class, affinity
/// (intersected with what the process may use now), I/O and memory when
/// `Some`. All writes are attempted; the first error is returned.
fn restore_with<P: ProcOps + ?Sized>(p: &P, s: &ProcSettings) -> io::Result<()> {
    let class = check_restorable(s)?;
    let class_result = p.write_class(class);
    let affinity_result = p
        .allowed_mask()
        .and_then(|allowed| effective_affinity(s.affinity, allowed))
        .and_then(|m| p.write_affinity(m));
    let io_result = s.io_priority.map_or(Ok(()), |v| p.write_io(v));
    let mem_result = s.memory_priority.map_or(Ok(()), |v| p.write_memory(v));
    class_result
        .and(affinity_result)
        .and(io_result)
        .and(mem_result)
}

/// Apply the profile and return the original to journal. See
/// [`DevProcess::apply_dev_profile_with_baseline`].
fn apply_profile_with<P: ProcOps + ?Sized>(
    p: &P,
    pid: u32,
    l: &DevLimits,
    baseline: Option<&ProcSettings>,
) -> io::Result<ProcSettings> {
    let current = p.read()?;
    let original = match baseline {
        Some(b) if current.looks_like_profile(l) => b.clone(),
        _ => current,
    };
    // Nothing is changed unless the original can be put back later.
    check_restorable(&original).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("original settings cannot be restored safely: {e}; nothing changed"),
        )
    })?;
    let mask = effective_affinity(l.affinity_mask, p.allowed_mask()?)?;

    let applied = (|| -> io::Result<()> {
        p.write_class(priority_class_flag(l.priority))?;
        p.write_affinity(mask)?;
        if l.io_priority_low && original.io_priority.is_some() {
            p.write_io(IO_PRIORITY_LOW)?;
        }
        if l.memory_priority_low && original.memory_priority.is_some() {
            p.write_memory(MEMORY_PRIORITY_LOW)?;
        }
        Ok(())
    })();
    match applied {
        Ok(()) => Ok(original),
        Err(e) => {
            let msg = match restore_with(p, &original) {
                Ok(()) => {
                    format!("dev profile for pid {pid} failed, original settings restored: {e}")
                }
                Err(r) => format!(
                    "dev profile for pid {pid} failed: {e}; putting the original settings back \
                     ALSO failed, the process may stay demoted: {r}"
                ),
            };
            Err(io::Error::new(e.kind(), msg))
        }
    }
}

type NtProcessInfoFn = unsafe extern "system" fn(HANDLE, u32, *mut c_void, u32, *mut u32) -> i32;
type NtSetProcessInfoFn = unsafe extern "system" fn(HANDLE, u32, *const c_void, u32) -> i32;

/// Address of an export of ntdll.dll (always loaded in every process, so the
/// module handle needs no reference counting).
fn ntdll_export(name: windows::core::PCSTR) -> io::Result<unsafe extern "system" fn() -> isize> {
    // SAFETY: constant, NUL-terminated module name.
    let module = unsafe { GetModuleHandleW(w!("ntdll.dll")) }.map_err(to_io)?;
    // SAFETY: valid module handle and NUL-terminated export name.
    unsafe { GetProcAddress(module, name) }.ok_or_else(io::Error::last_os_error)
}

fn ntstatus(call: &str, status: i32) -> io::Result<()> {
    if status >= 0 {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "{call} failed: NTSTATUS {:#010x}",
            status as u32
        )))
    }
}

impl DevProcess {
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Creation time (64-bit FILETIME, 100 ns since 1601), verified at open.
    pub fn created(&self) -> u64 {
        self.created
    }

    /// The journal key of this process instance.
    pub fn key(&self) -> ProcKey {
        ProcKey {
            pid: self.pid,
            created: self.created,
            image: self.image.clone(),
        }
    }

    /// The image name the target was authorized with.
    pub fn image(&self) -> &str {
        &self.image
    }

    /// The full image path, as read from the opened process.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Borrow the raw handle for the job calls in `job.rs` (membership query
    /// and assignment) only. Never closed or duplicated by the borrower.
    pub(crate) fn raw_handle(&self) -> HANDLE {
        self.handle.0
    }

    /// True if this handle was opened with [`JOB_RIGHTS`] and may be
    /// assigned to a job.
    pub(crate) fn opened_for_job(&self) -> bool {
        self.purpose == Purpose::Job
    }

    /// Set the scheduling priority class.
    pub fn set_priority_class(&self, class: PriorityClass) -> io::Result<()> {
        self.set_priority_flag(priority_class_flag(class))
    }

    fn set_priority_flag(&self, flag: PROCESS_CREATION_FLAGS) -> io::Result<()> {
        // SAFETY: open handle with PROCESS_SET_INFORMATION.
        unsafe { SetPriorityClass(self.handle.0, flag) }.map_err(to_io)
    }

    /// Current priority class (`GetPriorityClass` value, e.g. 0x4000 for
    /// below normal).
    pub fn priority_class(&self) -> io::Result<u32> {
        // SAFETY: open handle with query-limited rights.
        match unsafe { GetPriorityClass(self.handle.0) } {
            0 => Err(io::Error::last_os_error()),
            c => Ok(c),
        }
    }

    /// I/O priority hint low (`IoPriorityLow`, one step below normal; not
    /// "very low", which is meant for background work and can stall builds).
    pub fn set_io_priority_low(&self) -> io::Result<()> {
        self.set_io_priority(IO_PRIORITY_LOW)
    }

    fn set_io_priority(&self, hint: u32) -> io::Result<()> {
        let f = ntdll_export(s!("NtSetInformationProcess"))?;
        // SAFETY: the export has this signature (documented in winternl.h).
        let f: NtSetProcessInfoFn = unsafe { std::mem::transmute(f) };
        // SAFETY: open handle with PROCESS_SET_INFORMATION; `hint` is a u32
        // on this stack frame and the size passed matches it.
        let status = unsafe {
            f(
                self.handle.0,
                PROCESS_IO_PRIORITY_CLASS,
                (&hint as *const u32).cast(),
                std::mem::size_of::<u32>() as u32,
            )
        };
        ntstatus("NtSetInformationProcess(ProcessIoPriority)", status)
    }

    /// Current I/O priority hint (0 very low, 1 low, 2 normal).
    pub fn io_priority(&self) -> io::Result<u32> {
        let f = ntdll_export(s!("NtQueryInformationProcess"))?;
        // SAFETY: the export has this signature (documented in winternl.h).
        let f: NtProcessInfoFn = unsafe { std::mem::transmute(f) };
        let mut hint = 0u32;
        let mut ret = 0u32;
        // SAFETY: open handle with query-limited rights; out-buffer is a u32
        // on this stack frame of the size passed.
        let status = unsafe {
            f(
                self.handle.0,
                PROCESS_IO_PRIORITY_CLASS,
                (&mut hint as *mut u32).cast(),
                std::mem::size_of::<u32>() as u32,
                &mut ret,
            )
        };
        ntstatus("NtQueryInformationProcess(ProcessIoPriority)", status)?;
        Ok(hint)
    }

    /// Memory priority low (`MEMORY_PRIORITY_LOW`): its pages leave the
    /// working set first under memory pressure.
    pub fn set_memory_priority_low(&self) -> io::Result<()> {
        self.set_memory_priority(MEMORY_PRIORITY_LOW)
    }

    fn set_memory_priority(&self, p: u32) -> io::Result<()> {
        let info = MEMORY_PRIORITY_INFORMATION {
            MemoryPriority: MEMORY_PRIORITY(p),
        };
        // SAFETY: open handle with PROCESS_SET_INFORMATION; `info` lives on
        // this stack frame and the size passed matches it.
        unsafe {
            SetProcessInformation(
                self.handle.0,
                ProcessMemoryPriority,
                (&info as *const MEMORY_PRIORITY_INFORMATION).cast(),
                std::mem::size_of::<MEMORY_PRIORITY_INFORMATION>() as u32,
            )
        }
        .map_err(to_io)
    }

    /// Current memory priority (1 very low ... 5 normal).
    pub fn memory_priority(&self) -> io::Result<u32> {
        let mut info = MEMORY_PRIORITY_INFORMATION::default();
        // SAFETY: open handle with query-limited rights; out-buffer on this
        // stack frame of the size passed.
        unsafe {
            GetProcessInformation(
                self.handle.0,
                ProcessMemoryPriority,
                (&mut info as *mut MEMORY_PRIORITY_INFORMATION).cast(),
                std::mem::size_of::<MEMORY_PRIORITY_INFORMATION>() as u32,
            )
        }
        .map_err(to_io)?;
        Ok(info.MemoryPriority.0)
    }

    /// Low I/O priority and low memory priority. Both are attempted; the
    /// first error is returned.
    pub fn set_io_and_memory_priority_low(&self) -> io::Result<()> {
        let io_result = self.set_io_priority_low();
        let mem_result = self.set_memory_priority_low();
        io_result.and(mem_result)
    }

    /// (process mask, allowed mask) from `GetProcessAffinityMask`. The
    /// second is the set of processors the process may use (its group's
    /// active processors).
    fn affinity_masks(&self) -> io::Result<(u64, u64)> {
        let (mut process, mut allowed) = (0usize, 0usize);
        // SAFETY: open handle with query-limited rights; both out-pointers
        // are valid usizes on this stack frame.
        unsafe { GetProcessAffinityMask(self.handle.0, &mut process, &mut allowed) }
            .map_err(to_io)?;
        Ok((process as u64, allowed as u64))
    }

    fn write_affinity_exact(&self, mask: u64) -> io::Result<()> {
        // SAFETY: open handle with PROCESS_SET_INFORMATION.
        unsafe { SetProcessAffinityMask(self.handle.0, mask as usize) }.map_err(to_io)
    }

    /// True if the process has ended (its exit code is no longer
    /// "still active"). An unreadable exit code counts as running, so a
    /// failure is never mistaken for an exit.
    pub fn has_exited(&self) -> bool {
        exit_code(&self.handle).is_ok_and(exited)
    }

    /// The processors this process runs on now: its PROCESS affinity mask
    /// from `GetProcessAffinityMask` (always within its group's active
    /// processors). `0` when Windows reports none (a process with threads
    /// in several processor groups). The dev-mode controller intersects its
    /// configured mask with this, so a demotion never moves a process onto
    /// processors it was not already allowed to use.
    pub fn allowed_affinity(&self) -> io::Result<u64> {
        Ok(self.affinity_masks()?.0)
    }

    /// Set the affinity to `mask` intersected with the processors the
    /// process may use; an empty intersection is refused and nothing is
    /// applied. Returns the mask set. Children created later inherit it.
    pub fn set_affinity(&self, mask: u64) -> io::Result<u64> {
        let (_, allowed) = self.affinity_masks()?;
        let m = effective_affinity(mask, allowed)?;
        self.write_affinity_exact(m)?;
        Ok(m)
    }

    /// Read the settings dev mode may change. Priority class and affinity
    /// must be readable; an unreadable I/O or memory priority is `None`.
    pub fn read_settings(&self) -> io::Result<ProcSettings> {
        Ok(ProcSettings {
            priority_class: self.priority_class()?,
            affinity: self.affinity_masks()?.0,
            io_priority: self.io_priority().ok(),
            memory_priority: self.memory_priority().ok(),
        })
    }

    /// Put back settings from [`DevProcess::read_settings`] (or the journal).
    /// Everything is validated first (`InvalidData`, nothing written: never
    /// realtime, never a raised I/O priority, memory 1..=5, non-empty
    /// affinity); then priority class, affinity (intersected with what the
    /// process may use now), and I/O and memory priority when `Some`. All
    /// are attempted; the first error is returned.
    pub fn restore_settings(&self, s: &ProcSettings) -> io::Result<()> {
        restore_with(self, s)
    }

    /// Demote this process for dev mode and return its ORIGINAL settings
    /// (its own read-back) for the journal. See
    /// [`DevProcess::apply_dev_profile_with_baseline`] for the steps; use
    /// that one for a process first seen while dev mode is active.
    pub fn apply_dev_profile(&self, l: &DevLimits) -> io::Result<ProcSettings> {
        apply_profile_with(self, self.pid, l, None)
    }

    /// Demote this process and return the original to journal: `baseline`
    /// when the current read-back [`ProcSettings::looks_like_profile`]
    /// (inherited from a demoted parent), else the real read-back.
    ///
    /// Rule for the controller: a process first seen while dev mode is
    /// active whose read-back looks like the profile is restored to its
    /// nearest confined ancestor's journalled original (pass it as
    /// `baseline`), never to its own already-demoted read-back. A read-back
    /// that does not look like the profile is the process's real original
    /// and is journalled as is. See `looks_like_profile` for the
    /// false-positive consequence.
    ///
    /// Steps: read; choose the original; refuse with `InvalidData`, changing
    /// NOTHING, if the original could not be restored safely (realtime, raised
    /// I/O priority, ...); refuse with `InvalidInput`, changing nothing, if
    /// the affinity does not intersect what the process may use; then set
    /// priority class, affinity, and low I/O and memory priority when `l`
    /// asks and the original has a value to restore. On a failure after the
    /// first write, the original is put back best effort; the error says
    /// whether that rollback succeeded.
    pub fn apply_dev_profile_with_baseline(
        &self,
        l: &DevLimits,
        baseline: &ProcSettings,
    ) -> io::Result<ProcSettings> {
        apply_profile_with(self, self.pid, l, Some(baseline))
    }
}

impl ProcOps for DevProcess {
    fn read(&self) -> io::Result<ProcSettings> {
        self.read_settings()
    }
    fn allowed_mask(&self) -> io::Result<u64> {
        Ok(self.affinity_masks()?.1)
    }
    fn write_class(&self, class: PROCESS_CREATION_FLAGS) -> io::Result<()> {
        self.set_priority_flag(class)
    }
    fn write_affinity(&self, mask: u64) -> io::Result<()> {
        self.write_affinity_exact(mask)
    }
    fn write_io(&self, hint: u32) -> io::Result<()> {
        self.set_io_priority(hint)
    }
    fn write_memory(&self, priority: u32) -> io::Result<()> {
        self.set_memory_priority(priority)
    }
}

/// Open `t` through [`open_dev_process`], set low I/O and memory priority,
/// and close the handle.
pub fn set_io_and_memory_priority_low(t: &AllowedTarget) -> io::Result<()> {
    open_dev_process(t)?.set_io_and_memory_priority_low()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn identity_rights_are_query_limited_only() {
        assert_eq!(IDENTITY_RIGHTS, PROCESS_QUERY_LIMITED_INFORMATION);
        assert_eq!(IDENTITY_RIGHTS.0, 0x1000);
    }

    #[test]
    fn dev_and_job_rights_are_split() {
        assert_eq!(DEV_RIGHTS.0, 0x1200);
        assert_eq!(JOB_RIGHTS.0, 0x1301);
        assert_eq!(
            DEV_RIGHTS.0 & (PROCESS_SET_QUOTA.0 | PROCESS_TERMINATE.0),
            0
        );
        // The forbidden-rights audit lives in tests/rights_audit.rs, the one
        // file allowed to name those rights.
    }

    #[test]
    fn image_compare_is_on_file_name_case_insensitive() {
        assert!(same_image(r"C:\Windows\System32\PING.EXE", "ping.exe"));
        assert!(same_image("ping.exe", "Ping.Exe"));
        assert!(same_image("C:/tools/node.exe", r"D:\x\NODE.exe"));
        // Exact (case-folded) names: no trimming.
        assert!(!same_image("  node.exe ", "node.exe"));
        assert!(!same_image("node.exe ", "node.exe"));
        assert!(!same_image(r"C:\Windows\System32\PING.EXE", "node.exe"));
        assert!(!same_image(r"C:\x\ping.exe.bak", "ping.exe"));
        assert!(!same_image(r"C:\ping.exe\node.exe", "ping.exe"));
        assert!(!same_image("", ""));
        assert!(!same_image(r"C:\dir\", "dir"));
    }

    #[test]
    fn identity_check_applies_directory_rules_to_the_full_path() {
        let id = |path: &str| Identity {
            pid: 7,
            created: 1,
            path: path.to_string(),
        };
        assert!(check_identity(&id(r"C:\Program Files\nodejs\node.exe"), 7, "node.exe").is_ok());
        // Ordinary file name, but under a protected directory.
        for path in [
            r"C:\Riot Games\VALORANT\live\node.exe",
            r"D:\Epic Games\Fortnite\FortniteGame\Binaries\Win64\node.exe",
        ] {
            let e = check_identity(&id(path), 7, "node.exe").unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::PermissionDenied, "{path}");
        }
        let e = check_identity(&id(r"C:\x\git.exe"), 7, "node.exe").unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
        let e = check_identity(&id(r"C:\x\node.exe"), 8, "node.exe").unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
    }

    fn key(pid: u32, created: u64, image: &str) -> ProcKey {
        ProcKey {
            pid,
            created,
            image: image.to_string(),
        }
    }

    #[test]
    fn identity_refusals_are_classified() {
        let id = |path: &str| Identity {
            pid: 7,
            created: 1,
            path: path.to_string(),
        };
        let e = check_identity(&id(r"C:\x\git.exe"), 7, "node.exe").unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(refusal_of(&e), Some(Refusal::Mismatch), "{e}");
        let e = check_identity(&id(r"C:\Riot Games\x\node.exe"), 7, "node.exe").unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(refusal_of(&e), Some(Refusal::Protected), "{e}");
        assert!(e.to_string().contains("protected"), "{e}");
        let e = check_identity(&id(r"C:\x\node.exe"), 8, "node.exe").unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        assert_eq!(refusal_of(&e), Some(Refusal::Mismatch), "{e}");

        // Plain errors, even with the same kinds, are never refusals: only
        // this module's own refusals may turn a restore into a no-op.
        for e in [
            io::Error::from_raw_os_error(5), // access denied
            io::Error::new(io::ErrorKind::PermissionDenied, "x"),
            io::Error::new(io::ErrorKind::NotFound, "x"),
            io::Error::other("x"),
        ] {
            assert_eq!(refusal_of(&e), None, "{e}");
        }
    }

    #[test]
    fn expected_key_is_checked_before_any_open() {
        assert!(check_expected(None, 7, "ping.exe").is_ok());
        assert!(check_expected(Some(&key(7, 1, "PING.EXE")), 7, "ping.exe").is_ok());
        for k in [key(8, 1, "ping.exe"), key(7, 1, "node.exe")] {
            let e = check_expected(Some(&k), 7, "ping.exe").unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
            assert_eq!(refusal_of(&e), Some(Refusal::Mismatch));
            assert!(e.to_string().contains("process identity changed"), "{e}");
        }
    }

    #[test]
    fn creation_time_must_equal_the_key() {
        let id = Identity {
            pid: 7,
            created: 100,
            path: r"C:\x\ping.exe".into(),
        };
        assert!(check_created(None, &id).is_ok());
        assert!(check_created(Some(&key(7, 100, "ping.exe")), &id).is_ok());
        let e = check_created(Some(&key(7, 101, "ping.exe")), &id).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(refusal_of(&e), Some(Refusal::Mismatch));
        assert!(e.to_string().contains("process identity changed"), "{e}");
    }

    #[test]
    fn open_failures_are_gone_only_for_an_invalid_pid() {
        use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER};
        let e = open_error(
            7,
            windows::core::Error::from(ERROR_INVALID_PARAMETER.to_hresult()),
        );
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
        assert_eq!(refusal_of(&e), Some(Refusal::Gone));
        let e = open_error(
            7,
            windows::core::Error::from(ERROR_ACCESS_DENIED.to_hresult()),
        );
        assert_eq!(refusal_of(&e), None, "access denied is a real failure: {e}");
    }

    // ---- live-name pre-check (Fix round 1) ----

    fn nt(path: &str) -> LiveImage {
        LiveImage::Image {
            nt_path: path.to_string(),
        }
    }

    #[test]
    fn precheck_live_name_classifies_nt_paths() {
        let node = r"\Device\HarddiskVolume3\Program Files\nodejs\node.exe";
        assert_eq!(precheck_live_name(&nt(node), "node.exe"), Ok(()));
        assert_eq!(precheck_live_name(&nt(node), "NODE.EXE"), Ok(()));
        assert_eq!(
            precheck_live_name(&nt(node), "git.exe"),
            Err(Refusal::Mismatch)
        );
        assert_eq!(
            precheck_live_name(&LiveImage::Gone, "node.exe"),
            Err(Refusal::Gone)
        );
        // System processes report no path: never a match.
        assert_eq!(
            precheck_live_name(&nt(""), "node.exe"),
            Err(Refusal::Mismatch)
        );
        // Protected by name, and by directory on the NT device path, even
        // when the expected name is the same harmless-looking file.
        let valorant = r"\Device\HarddiskVolume3\Riot Games\VALORANT\live\ShooterGame\Binaries\Win64\VALORANT-Win64-Shipping.exe";
        assert_eq!(
            precheck_live_name(&nt(valorant), "node.exe"),
            Err(Refusal::Protected)
        );
        assert_eq!(
            precheck_live_name(&nt(valorant), "VALORANT-Win64-Shipping.exe"),
            Err(Refusal::Protected)
        );
        let riot_node = r"\Device\HarddiskVolume3\Riot Games\x\node.exe";
        assert_eq!(
            precheck_live_name(&nt(riot_node), "node.exe"),
            Err(Refusal::Protected)
        );
        let fortnite_dir =
            r"\Device\HarddiskVolume5\Epic Games\Fortnite\FortniteGame\Binaries\Win64\node.exe";
        assert_eq!(
            precheck_live_name(&nt(fortnite_dir), "node.exe"),
            Err(Refusal::Protected)
        );
        assert_eq!(
            precheck_live_name(&nt(r"\Device\HarddiskVolume3\x\vgc.exe"), "vgc.exe"),
            Err(Refusal::Protected)
        );
    }

    #[test]
    fn nt_structures_have_the_native_layout() {
        assert_eq!(std::mem::size_of::<UnicodeString>(), 16);
        assert_eq!(std::mem::offset_of!(UnicodeString, maximum_length), 2);
        assert_eq!(std::mem::offset_of!(UnicodeString, buffer), 8);
        assert_eq!(std::mem::size_of::<SystemProcessIdInformation>(), 24);
        assert_eq!(
            std::mem::offset_of!(SystemProcessIdInformation, image_name),
            8
        );
    }

    #[test]
    fn image_name_length_is_in_bytes() {
        let buf: Vec<u16> = "node.exe".encode_utf16().collect();
        assert_eq!(decode_image_name(&buf, 16), "node.exe");
        assert_eq!(decode_image_name(&buf, 8), "node");
        assert_eq!(
            decode_image_name(&buf, 9),
            "node",
            "odd byte count rounds down"
        );
        assert_eq!(
            decode_image_name(&buf, 400),
            "node.exe",
            "clamped to the buffer"
        );
        assert_eq!(decode_image_name(&buf, 0), "");
    }

    /// Scripted live-name source: counts its calls.
    struct FakeNames {
        nt: io::Result<LiveImage>,
        snap: io::Result<Option<String>>,
        nt_calls: usize,
        snap_calls: usize,
    }

    impl FakeNames {
        fn new(nt: io::Result<LiveImage>, snap: io::Result<Option<String>>) -> FakeNames {
            FakeNames {
                nt,
                snap,
                nt_calls: 0,
                snap_calls: 0,
            }
        }
    }

    impl LiveNames for FakeNames {
        fn nt_image(&mut self, _pid: u32) -> io::Result<LiveImage> {
            self.nt_calls += 1;
            match &self.nt {
                Ok(l) => Ok(l.clone()),
                Err(e) => Err(io::Error::new(e.kind(), e.to_string())),
            }
        }
        fn snapshot_image(&mut self, _pid: u32) -> io::Result<Option<String>> {
            self.snap_calls += 1;
            match &self.snap {
                Ok(s) => Ok(s.clone()),
                Err(e) => Err(io::Error::new(e.kind(), e.to_string())),
            }
        }
    }

    fn node_target() -> AllowedTarget {
        p0und_core::guard::authorize(ProcessTarget {
            pid: 42,
            image: "node.exe".into(),
        })
        .unwrap()
    }

    /// Runs `prechecked_open` with a counting fake open.
    fn try_open(names: &mut FakeNames) -> (io::Result<u32>, usize) {
        let opens = std::cell::Cell::new(0usize);
        let r = prechecked_open(&node_target(), names, || {
            opens.set(opens.get() + 1);
            Ok(7u32)
        });
        (r, opens.get())
    }

    #[test]
    fn name_precheck_runs_before_any_open() {
        let cases = [
            (
                nt(r"\Device\HarddiskVolume3\Riot Games\VALORANT\live\VALORANT.exe"),
                Some(Refusal::Protected),
            ),
            (
                nt(r"\Device\HarddiskVolume3\x\vgk.exe"),
                Some(Refusal::Protected),
            ),
            (
                nt(r"\Device\HarddiskVolume3\x\git.exe"),
                Some(Refusal::Mismatch),
            ),
            (LiveImage::Gone, Some(Refusal::Gone)),
            (nt(r"\Device\HarddiskVolume3\nodejs\node.exe"), None),
        ];
        for (live, want) in cases {
            let mut names = FakeNames::new(Ok(live.clone()), Ok(None));
            let (r, opens) = try_open(&mut names);
            match want {
                Some(refusal) => {
                    let e = r.unwrap_err();
                    assert_eq!(refusal_of(&e), Some(refusal), "{live:?}: {e}");
                    assert_eq!(opens, 0, "{live:?}: no open may happen");
                }
                None => {
                    assert_eq!(r.unwrap(), 7);
                    assert_eq!(opens, 1);
                }
            }
            assert_eq!((names.nt_calls, names.snap_calls), (1, 0), "{live:?}");
        }
    }

    #[test]
    fn failed_nt_query_falls_back_to_one_snapshot_and_fails_closed() {
        let nt_fail = || Err(io::Error::other("class unsupported"));
        // Fallback says it is our image: proceeds, after exactly one snapshot.
        let mut names = FakeNames::new(nt_fail(), Ok(Some("NODE.EXE".into())));
        let (r, opens) = try_open(&mut names);
        assert!(r.is_ok());
        assert_eq!((names.nt_calls, names.snap_calls, opens), (1, 1, 1));
        // Fallback refusals: no open.
        for (snap, want) in [
            (Ok(None), Refusal::Gone),
            (Ok(Some("git.exe".to_string())), Refusal::Mismatch),
            (Ok(Some("vgc.exe".to_string())), Refusal::Protected),
        ] {
            let mut names = FakeNames::new(nt_fail(), snap);
            let (r, opens) = try_open(&mut names);
            assert_eq!(refusal_of(&r.unwrap_err()), Some(want));
            assert_eq!(opens, 0);
        }
        // Both fail: refused (a real failure, not a refusal), no open.
        let mut names = FakeNames::new(nt_fail(), Err(io::Error::other("no snapshot")));
        let (r, opens) = try_open(&mut names);
        let e = r.unwrap_err();
        assert_eq!(refusal_of(&e), None, "{e}");
        assert_eq!(opens, 0);
    }

    #[test]
    fn exit_codes() {
        assert!(!exited(STILL_ACTIVE_CODE));
        assert!(exited(0));
        assert!(exited(1));
        let e = gone(7, "ping.exe", "has exited");
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
        assert_eq!(refusal_of(&e), Some(Refusal::Gone));
    }

    #[test]
    fn affinity_is_intersected_and_empty_is_refused() {
        assert_eq!(effective_affinity(0xF000, 0xFFFF).unwrap(), 0xF000);
        assert_eq!(effective_affinity(0xF000, 0x3FFF).unwrap(), 0x3000);
        assert_eq!(effective_affinity(0x1, 0xFF).unwrap(), 0x1);
        for (req, allowed) in [(0xF000, 0xFF), (1u64 << 63, 0xFFFF), (0, 0xFF), (0xFF, 0)] {
            let e = effective_affinity(req, allowed).unwrap_err();
            assert_eq!(
                e.kind(),
                io::ErrorKind::InvalidInput,
                "{req:#x} {allowed:#x}"
            );
        }
    }

    fn settings(class: u32, io: Option<u32>, mem: Option<u32>) -> ProcSettings {
        ProcSettings {
            priority_class: class,
            affinity: 0xFFFF,
            io_priority: io,
            memory_priority: mem,
        }
    }

    // check_restorable, the journal text codecs and looks_like_profile are
    // tested in p0und_core::procsettings, where they now live.

    fn profile() -> DevLimits {
        DevLimits {
            affinity_mask: 0xF000,
            priority: PriorityClass::BelowNormal,
            cpu_cap_percent: None,
            net_cap_bytes_per_sec: None,
            io_priority_low: true,
            memory_priority_low: true,
        }
    }

    /// A fake process: settings in memory, writes logged, chosen ops fail.
    struct Fake {
        state: RefCell<ProcSettings>,
        allowed: u64,
        fail: Vec<&'static str>,
        writes: RefCell<Vec<String>>,
    }

    impl Fake {
        fn new(s: ProcSettings, fail: &[&'static str]) -> Fake {
            Fake {
                state: RefCell::new(s),
                allowed: 0xFFFF,
                fail: fail.to_vec(),
                writes: RefCell::new(Vec::new()),
            }
        }
        fn op(&self, name: &'static str, f: impl FnOnce(&mut ProcSettings)) -> io::Result<()> {
            self.writes.borrow_mut().push(name.to_string());
            if self.fail.contains(&name) {
                return Err(io::Error::other(format!("{name} failed")));
            }
            f(&mut self.state.borrow_mut());
            Ok(())
        }
    }

    impl ProcOps for Fake {
        fn read(&self) -> io::Result<ProcSettings> {
            Ok(self.state.borrow().clone())
        }
        fn allowed_mask(&self) -> io::Result<u64> {
            Ok(self.allowed)
        }
        fn write_class(&self, class: PROCESS_CREATION_FLAGS) -> io::Result<()> {
            self.op("class", |s| s.priority_class = class.0)
        }
        fn write_affinity(&self, mask: u64) -> io::Result<()> {
            self.op("affinity", |s| s.affinity = mask)
        }
        fn write_io(&self, hint: u32) -> io::Result<()> {
            self.op("io", |s| s.io_priority = Some(hint))
        }
        fn write_memory(&self, p: u32) -> io::Result<()> {
            self.op("memory", |s| s.memory_priority = Some(p))
        }
    }

    fn normal() -> ProcSettings {
        settings(0x20, Some(2), Some(5))
    }

    #[test]
    fn apply_returns_original_and_demotes() {
        let f = Fake::new(normal(), &[]);
        let original = apply_profile_with(&f, 1, &profile(), None).unwrap();
        assert_eq!(original, normal());
        assert_eq!(
            *f.state.borrow(),
            ProcSettings {
                priority_class: 0x4000,
                affinity: 0xF000,
                io_priority: Some(1),
                memory_priority: Some(2),
            }
        );
        restore_with(&f, &original).unwrap();
        assert_eq!(*f.state.borrow(), normal());
    }

    #[test]
    fn unrestorable_original_is_refused_with_nothing_changed() {
        for original in [
            settings(0x100, Some(2), Some(5)), // realtime
            settings(0x20, Some(3), Some(5)),  // raised I/O hint
            settings(0x20, Some(2), Some(7)),
        ] {
            let f = Fake::new(original.clone(), &[]);
            let e = apply_profile_with(&f, 1, &profile(), None).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{original:?}");
            assert!(
                e.to_string()
                    .contains("original settings cannot be restored safely"),
                "{e}"
            );
            assert!(f.writes.borrow().is_empty(), "{:?}", f.writes.borrow());
            assert_eq!(*f.state.borrow(), original);
        }
    }

    #[test]
    fn empty_affinity_is_refused_with_nothing_changed() {
        let f = Fake::new(normal(), &[]);
        let l = DevLimits {
            affinity_mask: 1 << 40,
            ..profile()
        };
        let e = apply_profile_with(&f, 1, &l, None).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
        assert!(f.writes.borrow().is_empty());
    }

    #[test]
    fn failure_rolls_back_and_says_so() {
        // Every I/O write fails: demotion stops after class and affinity, and
        // the rollback's own I/O write fails too, so it must not claim
        // success (class and affinity are still put back).
        let f = Fake::new(normal(), &["io"]);
        let e = apply_profile_with(&f, 9, &profile(), None).unwrap_err();
        let msg = e.to_string();
        assert!(!msg.contains("original settings restored"), "{msg}");
        assert!(msg.contains("ALSO failed"), "{msg}");
        assert_eq!(f.state.borrow().priority_class, 0x20, "class rolled back");
        assert_eq!(f.state.borrow().affinity, 0xFFFF, "affinity rolled back");

        // A failure whose rollback works says "restored"; state is original.
        let f = Fake::new(normal(), &[]);
        let failing = OnceFail {
            inner: &f,
            failed: RefCell::new(false),
        };
        let e = apply_profile_with(&failing, 9, &profile(), None).unwrap_err();
        assert!(e.to_string().contains("original settings restored"), "{e}");
        assert_eq!(*f.state.borrow(), normal());
    }

    /// Fails the first affinity write only.
    struct OnceFail<'a> {
        inner: &'a Fake,
        failed: RefCell<bool>,
    }

    impl ProcOps for OnceFail<'_> {
        fn read(&self) -> io::Result<ProcSettings> {
            self.inner.read()
        }
        fn allowed_mask(&self) -> io::Result<u64> {
            self.inner.allowed_mask()
        }
        fn write_class(&self, c: PROCESS_CREATION_FLAGS) -> io::Result<()> {
            self.inner.write_class(c)
        }
        fn write_affinity(&self, m: u64) -> io::Result<()> {
            if !self.failed.replace(true) {
                return Err(io::Error::other("affinity failed once"));
            }
            self.inner.write_affinity(m)
        }
        fn write_io(&self, h: u32) -> io::Result<()> {
            self.inner.write_io(h)
        }
        fn write_memory(&self, p: u32) -> io::Result<()> {
            self.inner.write_memory(p)
        }
    }

    #[test]
    fn baseline_is_journalled_for_an_inherited_demotion_only() {
        let root_original = settings(0x20, Some(2), Some(5));
        // Inherited: looks like the profile -> the baseline is the original.
        let inherited = ProcSettings {
            priority_class: 0x4000,
            affinity: 0xF000,
            io_priority: Some(1),
            memory_priority: Some(2),
        };
        let f = Fake::new(inherited, &[]);
        let original = apply_profile_with(&f, 1, &profile(), Some(&root_original)).unwrap();
        assert_eq!(original, root_original);
        restore_with(&f, &original).unwrap();
        assert_eq!(*f.state.borrow(), root_original);

        // Not demoted: its own read-back is the original.
        let own = settings(0x20, Some(2), Some(5));
        let f = Fake::new(own.clone(), &[]);
        let original = apply_profile_with(&f, 1, &profile(), Some(&root_original)).unwrap();
        assert_eq!(original, own);

        // An unrestorable baseline is refused like any original.
        let f = Fake::new(
            ProcSettings {
                priority_class: 0x4000,
                affinity: 0xF000,
                io_priority: Some(1),
                memory_priority: Some(2),
            },
            &[],
        );
        let bad = settings(0x100, None, None);
        let e = apply_profile_with(&f, 1, &profile(), Some(&bad)).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        assert!(f.writes.borrow().is_empty());
    }

    #[test]
    fn core_codes_equal_the_windows_constants() {
        use p0und_core::procsettings as ps;
        use windows::Win32::System::Threading::{
            ABOVE_NORMAL_PRIORITY_CLASS, HIGH_PRIORITY_CLASS, NORMAL_PRIORITY_CLASS,
        };
        assert_eq!(ps::IDLE_PRIORITY_CLASS, IDLE_PRIORITY_CLASS.0);
        assert_eq!(
            ps::BELOW_NORMAL_PRIORITY_CLASS,
            BELOW_NORMAL_PRIORITY_CLASS.0
        );
        assert_eq!(ps::NORMAL_PRIORITY_CLASS, NORMAL_PRIORITY_CLASS.0);
        assert_eq!(
            ps::ABOVE_NORMAL_PRIORITY_CLASS,
            ABOVE_NORMAL_PRIORITY_CLASS.0
        );
        assert_eq!(ps::HIGH_PRIORITY_CLASS, HIGH_PRIORITY_CLASS.0);
        assert_eq!(ps::MEMORY_PRIORITY_LOW, 2, "MEMORY_PRIORITY_LOW");
        for c in [PriorityClass::Idle, PriorityClass::BelowNormal] {
            assert_eq!(ps::priority_class_code(c), priority_class_flag(c).0);
        }
        // The adapter maps codes to the same flags.
        assert_eq!(
            check_restorable(&settings(0x20, None, None)).unwrap(),
            NORMAL_PRIORITY_CLASS
        );
        // Raised classes are never restored.
        assert!(check_restorable(&settings(0x80, None, None)).is_err());
        assert!(check_restorable(&settings(0x8000, None, None)).is_err());
        assert!(check_restorable(&settings(0x100, None, None)).is_err());
    }

    #[test]
    fn priority_class_values() {
        assert_eq!(
            priority_class_flag(PriorityClass::BelowNormal),
            BELOW_NORMAL_PRIORITY_CLASS
        );
        assert_eq!(
            priority_class_flag(PriorityClass::Idle),
            IDLE_PRIORITY_CLASS
        );
    }

    #[test]
    fn stops_at_first_nul() {
        let mut buf = [0u16; 260];
        for (i, c) in "explorer.exe".encode_utf16().enumerate() {
            buf[i] = c;
        }
        buf[20] = b'x' as u16; // junk after the NUL must be ignored
        assert_eq!(utf16_until_nul(&buf), "explorer.exe");
    }

    #[test]
    fn full_buffer_without_nul_and_lone_surrogate_are_lossy_not_panics() {
        assert_eq!(utf16_until_nul(&[b'a' as u16, b'b' as u16]), "ab");
        assert_eq!(utf16_until_nul(&[0xD800, b'a' as u16, 0]), "\u{FFFD}a");
        assert_eq!(utf16_until_nul(&[]), "");
        assert_eq!(utf16_until_nul(&[0]), "");
    }
}
