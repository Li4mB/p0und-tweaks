//! Optional aggregate caps for dev processes through an anonymous job object.
//!
//! Dev mode's default confinement is per process (priority class, affinity,
//! I/O and memory priority through `proc::DevProcess::apply_dev_profile`).
//! All four are INHERITED by every process a demoted process creates
//! afterwards, and restoring the parent does not reach those children. The
//! journal therefore records each process's original under its `ProcKey`
//! (pid + creation time + image); a process first seen while dev mode is
//! active is journalled with its nearest confined ancestor's original as its
//! baseline
//! (`apply_dev_profile_with_baseline`), never its own already-demoted
//! read-back; recovery re-opens each key with `open_dev_process_verified`
//! and restores it. A job is used only for the two OPTIONAL caps that need
//! one, both off by default: a hard CPU cap over all members together and
//! an outbound network cap.
//!
//! Safety rules:
//!
//! - This file never opens a process handle. Processes arrive as
//!   [`DevProcess`] values made by `proc.rs` from an `AllowedTarget` after
//!   re-verifying identity; [`DevJob::assign`] accepts only one opened with
//!   `proc::open_dev_process_for_job` (the only handle with the set-quota
//!   and terminate rights the assignment API needs). [`DevJob::member_pids`]
//!   returns bare pids.
//! - The job is anonymous: no other process can open it by name, so no one
//!   can squat on it or change its limits.
//! - No basic or extended limit flag is ever set (no kill-on-close, no
//!   breakaway, no memory, affinity or priority limits): only CPU rate
//!   control and network rate control. Dropping the job never ends a member.
//! - Membership is permanent and inherited by children. [`DevJob::lift`]
//!   removes both caps; [`DevJob`]'s `Drop` lifts first (best effort, also
//!   during a panic unwind) and then closes the handle.
//!
//! Residual risk: if the agent is killed or crashes hard, `Drop` does not
//! run and the job disappears with its last handle while its members keep
//! the CPU and network caps (if configured) until they exit. Nothing can
//! reopen an anonymous job to lift them. Both caps are off by default.
//! Per-process settings are a separate matter: they stay on the processes
//! (and their inherited children) until the controller restores them from
//! the journal, as described above.

use std::io;
use std::os::windows::io::{FromRawHandle, OwnedHandle};

use p0und_core::devmode::DevLimits;
use p0und_core::guard::AllowedTarget;

use windows::core::{BOOL, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, DuplicateHandle, DUPLICATE_HANDLE_OPTIONS, ERROR_MORE_DATA, HANDLE,
};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob, JobObjectBasicProcessIdList,
    JobObjectCpuRateControlInformation, JobObjectExtendedLimitInformation,
    JobObjectNetRateControlInformation, QueryInformationJobObject, SetInformationJobObject,
    JOBOBJECTINFOCLASS, JOBOBJECT_BASIC_PROCESS_ID_LIST, JOBOBJECT_CPU_RATE_CONTROL_INFORMATION,
    JOBOBJECT_CPU_RATE_CONTROL_INFORMATION_0, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOBOBJECT_NET_RATE_CONTROL_INFORMATION, JOB_OBJECT_CPU_RATE_CONTROL,
    JOB_OBJECT_CPU_RATE_CONTROL_ENABLE, JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP,
    JOB_OBJECT_NET_RATE_CONTROL_ENABLE, JOB_OBJECT_NET_RATE_CONTROL_FLAGS,
    JOB_OBJECT_NET_RATE_CONTROL_MAX_BANDWIDTH,
};

use windows::Win32::System::SystemServices::JOB_OBJECT_QUERY;
use windows::Win32::System::Threading::GetCurrentProcess;

use crate::proc::{open_dev_process_for_job, DevProcess};

fn invalid_input(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg)
}

fn to_io(e: windows::core::Error) -> io::Error {
    io::Error::other(e)
}

/// Prefix an error with what was being done, keeping its kind.
fn context(what: &str, e: io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("{what}: {e}"))
}

/// Hard CPU cap. `CpuRate` is in 1/100 of a percent of the CPU time of the
/// WHOLE machine (all logical processors), so 50 % is 5000. `None` disables
/// rate control.
fn cpu_rate_info(percent: Option<u8>) -> io::Result<JOBOBJECT_CPU_RATE_CONTROL_INFORMATION> {
    match percent {
        None => Ok(JOBOBJECT_CPU_RATE_CONTROL_INFORMATION::default()),
        Some(p) if (1..=100).contains(&p) => Ok(JOBOBJECT_CPU_RATE_CONTROL_INFORMATION {
            ControlFlags: JOB_OBJECT_CPU_RATE_CONTROL(
                JOB_OBJECT_CPU_RATE_CONTROL_ENABLE.0 | JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP.0,
            ),
            Anonymous: JOBOBJECT_CPU_RATE_CONTROL_INFORMATION_0 {
                CpuRate: u32::from(p) * 100,
            },
        }),
        Some(p) => Err(invalid_input(format!(
            "cpu cap {p}% is outside 1..=100; nothing applied"
        ))),
    }
}

/// Outbound bandwidth cap in bytes per second. Windows enforces it, best
/// effort, on traffic sent by processes in the job. `None` disables it.
fn net_rate_info(bytes_per_sec: Option<u64>) -> io::Result<JOBOBJECT_NET_RATE_CONTROL_INFORMATION> {
    match bytes_per_sec {
        None => Ok(JOBOBJECT_NET_RATE_CONTROL_INFORMATION::default()),
        Some(0) => Err(invalid_input(
            "network cap of 0 bytes/s is not allowed; nothing applied".into(),
        )),
        Some(b) => Ok(JOBOBJECT_NET_RATE_CONTROL_INFORMATION {
            MaxBandwidth: b,
            ControlFlags: JOB_OBJECT_NET_RATE_CONTROL_FLAGS(
                JOB_OBJECT_NET_RATE_CONTROL_ENABLE.0 | JOB_OBJECT_NET_RATE_CONTROL_MAX_BANDWIDTH.0,
            ),
            DscpTag: 0,
        }),
    }
}

/// What [`DevJob::apply_job_caps`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ApplyReport {
    pub cpu_cap_applied: bool,
    pub net_cap_applied: bool,
    /// Non-fatal problems, such as network rate control being unsupported.
    pub warnings: Vec<String>,
}

/// Result of [`DevJob::assign`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AssignOutcome {
    /// The process was already in this job; nothing was done.
    pub already_in_this_job: bool,
    /// The process was in some other job before. It is now nested in ours
    /// as well; caps of nested jobs combine, and ours cannot lift theirs.
    /// Not reported when `already_in_this_job` is set.
    pub was_in_other_job: bool,
}

/// The job's limits as Windows reports them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JobLimitsSnapshot {
    /// Basic limit flags; this module never sets any, so always 0 here.
    pub limit_flags: u32,
    pub affinity: u64,
    pub priority_class: u32,
    pub cpu_rate_enabled: bool,
    /// 1/100 of a percent of the whole machine.
    pub cpu_rate: u32,
    pub net_rate_enabled: bool,
    pub net_max_bandwidth: u64,
}

/// Owned anonymous job. Dropping it lifts both caps (best effort) and then
/// closes the handle; members keep running.
pub struct DevJob {
    handle: HANDLE,
}

// SAFETY: a job handle is a kernel object reference valid in the whole
// process; the job calls made through it are thread-safe.
unsafe impl Send for DevJob {}

impl Drop for DevJob {
    fn drop(&mut self) {
        // Never panics: lift only returns errors, which are ignored here.
        let _ = self.lift();
        // SAFETY: the handle is owned exclusively by this value. Nothing
        // useful can be done on failure.
        let _ = unsafe { CloseHandle(self.handle) };
    }
}

impl std::fmt::Debug for DevJob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DevJob").finish_non_exhaustive()
    }
}

impl DevJob {
    /// Create a new anonymous job with no limits.
    pub fn create() -> io::Result<DevJob> {
        // SAFETY: plain call; no name and default security.
        let handle = unsafe { CreateJobObjectW(None, PCWSTR::null()) }.map_err(to_io)?;
        Ok(DevJob { handle })
    }

    /// A new, separately owned handle to this job with `JOB_OBJECT_QUERY`
    /// access only, for diagnostics and tests (it can read the caps, and
    /// still does after this `DevJob` is dropped, but cannot change
    /// anything). The job's own full-access handle is never handed out.
    pub fn query_handle(&self) -> io::Result<OwnedHandle> {
        let mut dup = HANDLE::default();
        // SAFETY: pseudo-handles of the current process and our own open job
        // handle; `dup` is a valid out-pointer and is owned below.
        unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                self.handle,
                GetCurrentProcess(),
                &mut dup,
                JOB_OBJECT_QUERY,
                false,
                DUPLICATE_HANDLE_OPTIONS(0),
            )
        }
        .map_err(to_io)?;
        // SAFETY: `dup` is a fresh handle owned by nobody else.
        Ok(unsafe { OwnedHandle::from_raw_handle(dup.0) })
    }

    /// True if `p` is in this job.
    pub fn contains(&self, p: &DevProcess) -> io::Result<bool> {
        self.in_job(p, Some(self.handle))
    }

    fn in_job(&self, p: &DevProcess, job: Option<HANDLE>) -> io::Result<bool> {
        let mut result = BOOL(0);
        // SAFETY: the process handle is open with query-limited rights, the
        // job handle (if any) is open; `result` is a valid out-pointer.
        unsafe { IsProcessInJob(p.raw_handle(), job, &mut result) }.map_err(to_io)?;
        Ok(result.as_bool())
    }

    /// Put `p` in the job. `p` must come from `open_dev_process_for_job`
    /// (`PermissionDenied` otherwise: per-process handles do not carry the
    /// assignment rights). Already being a member is success. A process in
    /// another job is nested (Windows 8 and later) and reported in the
    /// outcome; if Windows refuses, the OS error is returned.
    pub fn assign(&self, p: &DevProcess) -> io::Result<AssignOutcome> {
        if !p.opened_for_job() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "pid {} was not opened for job assignment; use open_dev_process_for_job",
                    p.pid()
                ),
            ));
        }
        if self.contains(p)? {
            return Ok(AssignOutcome {
                already_in_this_job: true,
                was_in_other_job: false,
            });
        }
        // Not in ours, so membership of any job means another job.
        let was_in_other_job = self.in_job(p, None)?;
        // SAFETY: both handles are open; the process handle has the
        // PROCESS_SET_QUOTA and PROCESS_TERMINATE rights the call requires.
        match unsafe { AssignProcessToJobObject(self.handle, p.raw_handle()) } {
            Ok(()) => Ok(AssignOutcome {
                already_in_this_job: false,
                was_in_other_job,
            }),
            // Raced with another assignment of the same process: still fine.
            Err(_) if self.contains(p).unwrap_or(false) => Ok(AssignOutcome {
                already_in_this_job: true,
                was_in_other_job,
            }),
            Err(e) => Err(to_io(e)),
        }
    }

    /// [`open_dev_process_for_job`] then [`DevJob::assign`]; the process
    /// handle is closed before returning.
    pub fn assign_target(&self, t: &AllowedTarget) -> io::Result<AssignOutcome> {
        self.assign(&open_dev_process_for_job(t)?)
    }

    fn set_info<T>(&self, class: JOBOBJECTINFOCLASS, info: &T) -> io::Result<()> {
        // SAFETY: `info` is the structure `class` expects, borrowed for the
        // call, and the size passed is its size.
        unsafe {
            SetInformationJobObject(
                self.handle,
                class,
                (info as *const T).cast(),
                std::mem::size_of::<T>() as u32,
            )
        }
        .map_err(to_io)
    }

    fn query_info<T: Default>(&self, class: JOBOBJECTINFOCLASS) -> io::Result<T> {
        let mut info = T::default();
        // SAFETY: `info` is the structure `class` fills, on this stack frame,
        // and the size passed is its size.
        unsafe {
            QueryInformationJobObject(
                Some(self.handle),
                class,
                (&mut info as *mut T).cast(),
                std::mem::size_of::<T>() as u32,
                None,
            )
        }
        .map_err(to_io)?;
        Ok(info)
    }

    /// Apply the optional caps: a hard CPU cap when `l.cpu_cap_percent` is
    /// `Some`, a network cap when `l.net_cap_bytes_per_sec` is `Some`. A cap
    /// that is `None` is turned off if it was on (a no-op otherwise), so with
    /// both `None` nothing is written and the report is empty. Affinity and
    /// priority are not job settings here: see `DevProcess::apply_dev_profile`.
    ///
    /// Inputs are checked first: a CPU cap outside 1..=100 or a network cap
    /// of 0 applies nothing (`InvalidInput`). A CPU failure is returned. A
    /// network failure only adds to `warnings` (best effort, not available
    /// everywhere).
    pub fn apply_job_caps(&self, l: &DevLimits) -> io::Result<ApplyReport> {
        let cpu = cpu_rate_info(l.cpu_cap_percent)?;
        let net = net_rate_info(l.net_cap_bytes_per_sec)?;
        let mut report = ApplyReport::default();

        match l.cpu_cap_percent {
            Some(_) => self.set_info(JobObjectCpuRateControlInformation, &cpu),
            None => self.disable_cpu_rate(),
        }
        .map_err(|e| context("setting CPU rate control", e))?;
        report.cpu_cap_applied = l.cpu_cap_percent.is_some();

        let net_result = match l.net_cap_bytes_per_sec {
            Some(_) => self.set_info(JobObjectNetRateControlInformation, &net),
            None => self.disable_net_rate(),
        };
        match net_result {
            Ok(()) => report.net_cap_applied = l.net_cap_bytes_per_sec.is_some(),
            Err(e) if l.net_cap_bytes_per_sec.is_some() => report
                .warnings
                .push(format!("network cap not applied: {e}")),
            Err(e) => report
                .warnings
                .push(format!("could not disable network cap: {e}")),
        }
        Ok(report)
    }

    fn cpu_rate_enabled(&self) -> io::Result<bool> {
        let cpu: JOBOBJECT_CPU_RATE_CONTROL_INFORMATION =
            self.query_info(JobObjectCpuRateControlInformation)?;
        Ok(cpu.ControlFlags.0 & JOB_OBJECT_CPU_RATE_CONTROL_ENABLE.0 != 0)
    }

    fn net_rate_enabled(&self) -> io::Result<bool> {
        let net: JOBOBJECT_NET_RATE_CONTROL_INFORMATION =
            self.query_info(JobObjectNetRateControlInformation)?;
        Ok(net.ControlFlags.0 & JOB_OBJECT_NET_RATE_CONTROL_ENABLE.0 != 0)
    }

    /// Turn CPU rate control off. Windows rejects "off" (flags 0) with
    /// `ERROR_INVALID_PARAMETER` on a job that never had rate control, so
    /// the write is skipped when the job reports it already off.
    fn disable_cpu_rate(&self) -> io::Result<()> {
        if matches!(self.cpu_rate_enabled(), Ok(false)) {
            return Ok(());
        }
        self.set_info(
            JobObjectCpuRateControlInformation,
            &JOBOBJECT_CPU_RATE_CONTROL_INFORMATION::default(),
        )
    }

    /// Turn network rate control off; skipped when already off, as above.
    fn disable_net_rate(&self) -> io::Result<()> {
        if matches!(self.net_rate_enabled(), Ok(false)) {
            return Ok(());
        }
        self.set_info(
            JobObjectNetRateControlInformation,
            &JOBOBJECT_NET_RATE_CONTROL_INFORMATION::default(),
        )
    }

    /// Remove both caps; members stay in the job, unrestricted. Both steps
    /// are attempted; the first error is returned. Idempotent.
    pub fn lift(&self) -> io::Result<()> {
        let cpu = self
            .disable_cpu_rate()
            .map_err(|e| context("disabling CPU rate control", e));
        let net = self
            .disable_net_rate()
            .map_err(|e| context("disabling network rate control", e));
        cpu.and(net)
    }

    /// Ids of the processes in the job. Bare pids, no handles: acting on one
    /// requires `fresh_target`, `authorize` and `open_dev_process`.
    pub fn member_pids(&self) -> io::Result<Vec<u32>> {
        let header = std::mem::offset_of!(JOBOBJECT_BASIC_PROCESS_ID_LIST, ProcessIdList);
        let word = std::mem::size_of::<usize>();
        let mut capacity = 64usize;
        loop {
            let words = header.div_ceil(word) + capacity;
            let mut buf = vec![0usize; words];
            let bytes = (words * word) as u32;
            // SAFETY: `buf` is `bytes` long, usize-aligned (as the structure
            // requires) and outlives the call.
            let r = unsafe {
                QueryInformationJobObject(
                    Some(self.handle),
                    JobObjectBasicProcessIdList,
                    buf.as_mut_ptr().cast(),
                    bytes,
                    None,
                )
            };
            let more = match r {
                Ok(()) => false,
                Err(e) if e.code() == ERROR_MORE_DATA.to_hresult() => true,
                Err(e) => return Err(to_io(e)),
            };
            // SAFETY: the buffer starts with the structure header, written
            // by the call (or zeroed).
            let head = unsafe { &*buf.as_ptr().cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>() };
            let assigned = head.NumberOfAssignedProcesses as usize;
            let listed = (head.NumberOfProcessIdsInList as usize).min(capacity);
            if !more && listed >= assigned {
                let first = header / word;
                return Ok(buf[first..first + listed]
                    .iter()
                    .map(|&p| p as u32)
                    .collect());
            }
            if capacity >= 1 << 20 {
                return Err(io::Error::other("job member list keeps growing"));
            }
            capacity = (assigned + 16).max(capacity * 2);
        }
    }

    /// The job's current limits.
    pub fn read_limits(&self) -> io::Result<JobLimitsSnapshot> {
        let ext: JOBOBJECT_EXTENDED_LIMIT_INFORMATION =
            self.query_info(JobObjectExtendedLimitInformation)?;
        let cpu: JOBOBJECT_CPU_RATE_CONTROL_INFORMATION =
            self.query_info(JobObjectCpuRateControlInformation)?;
        let net: JOBOBJECT_NET_RATE_CONTROL_INFORMATION =
            self.query_info(JobObjectNetRateControlInformation)?;
        let b = ext.BasicLimitInformation;
        Ok(JobLimitsSnapshot {
            limit_flags: b.LimitFlags.0,
            affinity: b.Affinity as u64,
            priority_class: b.PriorityClass,
            cpu_rate_enabled: cpu.ControlFlags.0 & JOB_OBJECT_CPU_RATE_CONTROL_ENABLE.0 != 0,
            // SAFETY: every member of the union is a plain u32 view of the
            // same bytes; CpuRate is the one used with the hard-cap flags.
            cpu_rate: unsafe { cpu.Anonymous.CpuRate },
            net_rate_enabled: net.ControlFlags.0 & JOB_OBJECT_NET_RATE_CONTROL_ENABLE.0 != 0,
            net_max_bandwidth: net.MaxBandwidth,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_rate_translation() {
        let on = cpu_rate_info(Some(50)).unwrap();
        assert_eq!(
            on.ControlFlags.0,
            JOB_OBJECT_CPU_RATE_CONTROL_ENABLE.0 | JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP.0
        );
        // SAFETY (test): CpuRate is the member written for these flags.
        assert_eq!(unsafe { on.Anonymous.CpuRate }, 5000);
        assert_eq!(
            unsafe { cpu_rate_info(Some(1)).unwrap().Anonymous.CpuRate },
            100
        );
        assert_eq!(
            unsafe { cpu_rate_info(Some(100)).unwrap().Anonymous.CpuRate },
            10_000
        );
        let off = cpu_rate_info(None).unwrap();
        assert_eq!(off.ControlFlags.0, 0);
        for bad in [0u8, 101, 255] {
            let e = cpu_rate_info(Some(bad)).err().expect("refused");
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
        }
    }

    #[test]
    fn net_rate_translation() {
        let on = net_rate_info(Some(1_000_000)).unwrap();
        assert_eq!(
            on.ControlFlags.0,
            JOB_OBJECT_NET_RATE_CONTROL_ENABLE.0 | JOB_OBJECT_NET_RATE_CONTROL_MAX_BANDWIDTH.0
        );
        assert_eq!(on.MaxBandwidth, 1_000_000);
        let off = net_rate_info(None).unwrap();
        assert_eq!(off.ControlFlags.0, 0);
        assert_eq!(off.MaxBandwidth, 0);
        assert_eq!(
            net_rate_info(Some(0)).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }
}
