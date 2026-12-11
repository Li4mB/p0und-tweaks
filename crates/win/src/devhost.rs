//! Windows implementation of the dev-mode controller's [`DevHost`].
//!
//! [`WinDevHost`] does the operating-system work `p0und_core::devctl` needs,
//! always through the guarded paths of `proc.rs` and `job.rs`:
//!
//! - `identify`: the guard (`authorize`) on the snapshot row's pid and image,
//!   then `proc::identify_dev_process`: a handle-free live-name check, then
//!   one open with `IDENTITY_RIGHTS` (closed before it returns), NO
//!   snapshot. The controller calls it for every new selected pid, so it
//!   must stay cheap.
//! - `allowed_affinity`: guard + `open_dev_process_verified` against the
//!   key (pid, creation time, image), then the process affinity mask.
//! - Caps (optional, off by default): an anonymous [`DevJob`] created on the
//!   first `caps_assign`; each process is opened with
//!   `open_dev_process_for_job_verified` (verified against its key exactly
//!   like the per-process path) and assigned. `caps_apply` switches the CPU
//!   and network caps on, `caps_lift` off; dropping the host drops the job,
//!   whose own `Drop` lifts the caps (best effort).
//!
//! Every PROCESS handle is closed before each method returns. The caps
//! job's handle is the exception by design: it lives as long as the host
//! (dropping the host lifts the caps and closes it). Non-fatal notes (for
//! example a process that was already in another job, whose caps then nest
//! with ours) are kept for [`WinDevHost::take_warnings`].

use std::io;

use p0und_core::devctl::DevHost;
use p0und_core::devmode::{DevLimits, ProcInfo};
use p0und_core::guard::{authorize, AllowedTarget, ProcessTarget};
use p0und_core::procsettings::ProcKey;

use crate::job::{ApplyReport, AssignOutcome, DevJob};
use crate::proc::{
    identify_dev_process, open_dev_process_for_job_verified, open_dev_process_verified,
};

/// The OS operations behind the host, so the host's own logic (guard first,
/// lazy job, error and warning mapping) is unit-tested with a fake.
pub(crate) trait HostOps {
    type Job;
    fn identify(&mut self, t: &AllowedTarget) -> io::Result<ProcKey>;
    fn allowed_affinity(&mut self, t: &AllowedTarget, k: &ProcKey) -> io::Result<u64>;
    fn create_job(&mut self) -> io::Result<Self::Job>;
    fn assign(
        &mut self,
        job: &Self::Job,
        t: &AllowedTarget,
        k: &ProcKey,
    ) -> io::Result<AssignOutcome>;
    fn apply(&mut self, job: &Self::Job, l: &DevLimits) -> io::Result<ApplyReport>;
    fn lift(&mut self, job: &Self::Job) -> io::Result<()>;
}

/// The real operations.
#[derive(Debug, Default)]
pub(crate) struct WinOps;

impl HostOps for WinOps {
    type Job = DevJob;

    fn identify(&mut self, t: &AllowedTarget) -> io::Result<ProcKey> {
        identify_dev_process(t)
    }

    fn allowed_affinity(&mut self, t: &AllowedTarget, k: &ProcKey) -> io::Result<u64> {
        open_dev_process_verified(t, k)?.allowed_affinity()
    }

    fn create_job(&mut self) -> io::Result<DevJob> {
        DevJob::create()
    }

    fn assign(
        &mut self,
        job: &DevJob,
        t: &AllowedTarget,
        k: &ProcKey,
    ) -> io::Result<AssignOutcome> {
        job.assign(&open_dev_process_for_job_verified(t, k)?)
    }

    fn apply(&mut self, job: &DevJob, l: &DevLimits) -> io::Result<ApplyReport> {
        job.apply_job_caps(l)
    }

    fn lift(&mut self, job: &DevJob) -> io::Result<()> {
        job.lift()
    }
}

/// The host logic over any [`HostOps`].
pub(crate) struct Host<O: HostOps> {
    ops: O,
    job: Option<O::Job>,
    warnings: Vec<String>,
}

/// Guard a (pid, image) pair; the error message says it was refused.
fn guard(pid: u32, image: &str) -> Result<AllowedTarget, String> {
    authorize(ProcessTarget {
        pid,
        image: image.to_string(),
    })
    .map_err(|e| format!("protected/refused: {e}"))
}

impl<O: HostOps> Host<O> {
    pub(crate) fn new(ops: O) -> Host<O> {
        Host {
            ops,
            job: None,
            warnings: Vec::new(),
        }
    }

    pub(crate) fn take_warnings(&mut self) -> Vec<String> {
        std::mem::take(&mut self.warnings)
    }

    pub(crate) fn job(&self) -> Option<&O::Job> {
        self.job.as_ref()
    }

    fn identify(&mut self, p: &ProcInfo) -> Result<ProcKey, String> {
        let t = guard(p.pid, &p.image)?;
        self.ops
            .identify(&t)
            .map_err(|e| format!("identify pid {}: {e}", p.pid))
    }

    fn allowed_affinity(&mut self, k: &ProcKey) -> Result<u64, String> {
        let t = guard(k.pid, &k.image)?;
        self.ops
            .allowed_affinity(&t, k)
            .map_err(|e| format!("allowed processors of pid {}: {e}", k.pid))
    }

    fn caps_assign(&mut self, k: &ProcKey) -> Result<(), String> {
        let t = guard(k.pid, &k.image)?;
        if self.job.is_none() {
            let job = self
                .ops
                .create_job()
                .map_err(|e| format!("creating the caps job: {e}"))?;
            self.job = Some(job);
        }
        let Some(job) = self.job.as_ref() else {
            return Err("caps job missing".into());
        };
        let outcome = self
            .ops
            .assign(job, &t, k)
            .map_err(|e| format!("assigning pid {} to the caps job: {e}", k.pid))?;
        if outcome.was_in_other_job {
            self.warnings.push(format!(
                "pid {} ({}) was already in another job; its caps nest with ours",
                k.pid, k.image
            ));
        }
        Ok(())
    }

    fn caps_apply(&mut self, l: &DevLimits) -> Result<Vec<String>, String> {
        let Some(job) = self.job.as_ref() else {
            return Err("no caps job yet (no process was assigned)".into());
        };
        let report = self
            .ops
            .apply(job, l)
            .map_err(|e| format!("applying caps: {e}"))?;
        Ok(report.warnings)
    }

    fn caps_lift(&mut self) -> Result<(), String> {
        match self.job.as_ref() {
            None => Ok(()),
            Some(job) => self.ops.lift(job).map_err(|e| format!("lifting caps: {e}")),
        }
    }
}

/// The Windows [`DevHost`]. See the module docs.
pub struct WinDevHost {
    inner: Host<WinOps>,
}

impl std::fmt::Debug for WinDevHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WinDevHost")
            .field("has_job", &self.inner.job.is_some())
            .field("warnings", &self.inner.warnings)
            .finish()
    }
}

impl Default for WinDevHost {
    fn default() -> Self {
        WinDevHost::new()
    }
}

impl WinDevHost {
    /// A host with no caps job yet (created on the first `caps_assign`).
    pub fn new() -> WinDevHost {
        WinDevHost {
            inner: Host::new(WinOps),
        }
    }

    /// Drain the non-fatal notes gathered so far (for the log).
    pub fn take_warnings(&mut self) -> Vec<String> {
        self.inner.take_warnings()
    }

    /// The caps job, once created (for diagnostics: `read_limits`,
    /// `member_pids`, `query_handle`).
    pub fn job(&self) -> Option<&DevJob> {
        self.inner.job()
    }
}

impl DevHost for WinDevHost {
    fn identify(&mut self, p: &ProcInfo) -> Result<ProcKey, String> {
        self.inner.identify(p)
    }

    fn allowed_affinity(&mut self, k: &ProcKey) -> Result<u64, String> {
        self.inner.allowed_affinity(k)
    }

    fn caps_assign(&mut self, k: &ProcKey) -> Result<(), String> {
        self.inner.caps_assign(k)
    }

    fn caps_apply(&mut self, l: &DevLimits) -> Result<Vec<String>, String> {
        self.inner.caps_apply(l)
    }

    fn caps_lift(&mut self) -> Result<(), String> {
        self.inner.caps_lift()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Records calls; fails what it is told to.
    #[derive(Default)]
    struct Fake {
        calls: Vec<String>,
        fail_create: usize,
        fail_identify: bool,
        other_job: bool,
        apply_warnings: Vec<String>,
        jobs_made: u32,
    }

    impl HostOps for Fake {
        type Job = u32;
        fn identify(&mut self, t: &AllowedTarget) -> io::Result<ProcKey> {
            self.calls.push(format!("identify {}", t.pid()));
            if self.fail_identify {
                return Err(io::Error::other("gone"));
            }
            Ok(ProcKey {
                pid: t.pid(),
                created: 5,
                image: t.image().to_string(),
            })
        }
        fn allowed_affinity(&mut self, t: &AllowedTarget, k: &ProcKey) -> io::Result<u64> {
            self.calls
                .push(format!("allowed {} {}", t.pid(), k.created));
            Ok(0xFF)
        }
        fn create_job(&mut self) -> io::Result<u32> {
            self.calls.push("create".into());
            if self.fail_create > 0 {
                self.fail_create -= 1;
                return Err(io::Error::other("no job"));
            }
            self.jobs_made += 1;
            Ok(self.jobs_made)
        }
        fn assign(
            &mut self,
            job: &u32,
            t: &AllowedTarget,
            _k: &ProcKey,
        ) -> io::Result<AssignOutcome> {
            self.calls.push(format!("assign {} to {job}", t.pid()));
            Ok(AssignOutcome {
                already_in_this_job: false,
                was_in_other_job: self.other_job,
            })
        }
        fn apply(&mut self, job: &u32, _l: &DevLimits) -> io::Result<ApplyReport> {
            self.calls.push(format!("apply {job}"));
            Ok(ApplyReport {
                cpu_cap_applied: true,
                net_cap_applied: false,
                warnings: self.apply_warnings.clone(),
            })
        }
        fn lift(&mut self, job: &u32) -> io::Result<()> {
            self.calls.push(format!("lift {job}"));
            Ok(())
        }
    }

    fn row(pid: u32, image: &str) -> ProcInfo {
        ProcInfo {
            pid,
            ppid: 1,
            image: image.into(),
        }
    }

    fn key(pid: u32, image: &str) -> ProcKey {
        ProcKey {
            pid,
            created: 5,
            image: image.into(),
        }
    }

    #[test]
    fn identify_guards_first_and_maps_errors() {
        let mut h = Host::new(Fake::default());
        assert_eq!(
            h.identify(&row(10, "node.exe")).unwrap(),
            key(10, "node.exe")
        );
        for image in [
            "vgc.exe",
            "FortniteClient-Win64-Shipping.exe",
            r"C:\Riot Games\x.exe",
            "",
        ] {
            let e = h.identify(&row(11, image)).unwrap_err();
            assert!(e.starts_with("protected/refused"), "{image}: {e}");
        }
        // Protected rows never reach the OS.
        assert_eq!(h.ops.calls, vec!["identify 10"]);
        h.ops.fail_identify = true;
        let e = h.identify(&row(12, "node.exe")).unwrap_err();
        assert!(e.contains("pid 12") && e.contains("gone"), "{e}");
    }

    #[test]
    fn allowed_affinity_uses_the_key_and_refuses_protected_keys() {
        let mut h = Host::new(Fake::default());
        assert_eq!(h.allowed_affinity(&key(10, "node.exe")), Ok(0xFF));
        assert!(h.allowed_affinity(&key(10, "vgc.exe")).is_err());
        assert_eq!(h.ops.calls, vec!["allowed 10 5"]);
    }

    #[test]
    fn job_is_created_lazily_once_and_warnings_are_kept() {
        let mut h = Host::new(Fake::default());
        // Lift before any job: nothing to do, no job made.
        assert_eq!(h.caps_lift(), Ok(()));
        assert!(h.caps_apply(&DevLimits::default()).is_err());
        assert!(h.job().is_none());

        h.ops.other_job = true;
        h.caps_assign(&key(10, "node.exe")).unwrap();
        h.caps_assign(&key(11, "git.exe")).unwrap();
        h.ops.apply_warnings = vec!["network cap not applied".into()];
        assert_eq!(
            h.caps_apply(&DevLimits::default()),
            Ok(vec!["network cap not applied".to_string()])
        );
        h.caps_lift().unwrap();
        assert_eq!(
            h.ops.calls,
            vec![
                "create",
                "assign 10 to 1",
                "assign 11 to 1",
                "apply 1",
                "lift 1"
            ]
        );
        let w = h.take_warnings();
        assert_eq!(w.len(), 2, "{w:?}");
        assert!(
            w[0].contains("pid 10") && w[0].contains("another job"),
            "{w:?}"
        );
        assert!(h.take_warnings().is_empty());
    }

    #[test]
    fn failed_job_creation_is_an_error_and_retried() {
        let mut h = Host::new(Fake {
            fail_create: 1,
            ..Fake::default()
        });
        let e = h.caps_assign(&key(10, "node.exe")).unwrap_err();
        assert!(e.contains("creating the caps job"), "{e}");
        assert!(h.job().is_none());
        h.caps_assign(&key(10, "node.exe")).unwrap();
        assert_eq!(h.job(), Some(&1));
    }

    #[test]
    fn protected_key_is_never_assigned() {
        let mut h = Host::new(Fake::default());
        assert!(h.caps_assign(&key(10, "vgc.exe")).is_err());
        assert!(h.ops.calls.is_empty(), "{:?}", h.ops.calls);
    }
}
