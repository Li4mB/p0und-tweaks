//! A live process table, kept current by process start/stop events and
//! reconciled now and then with a full snapshot.
//!
//! Names and ids only, exactly like a snapshot row ([`ProcInfo`]); nothing
//! here involves a process handle.
//!
//! Ordering rule used by the event-driven watcher: a full snapshot is taken
//! AFTER events start flowing, installed with [`ProcTable::replace_all`], and
//! every event delivered while the snapshot was being taken is applied again
//! on top of it, in order. That is always correct because
//! [`ProcEvent::Started`] replaces any row with the same pid (re-applying a
//! start already reflected in the snapshot changes nothing) and
//! [`ProcEvent::Stopped`] for a pid that is not in the table is ignored (a
//! process that exited before the snapshot is simply absent).

use std::collections::BTreeMap;

use crate::devmode::ProcInfo;

/// One process start or stop, as reported by an event source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcEvent {
    Started(ProcInfo),
    Stopped { pid: u32 },
}

/// The set of running processes, keyed by pid (sorted, so a snapshot needs
/// no sort).
#[derive(Debug, Default, Clone)]
pub struct ProcTable {
    by_pid: BTreeMap<u32, ProcInfo>,
}

impl ProcTable {
    pub fn new() -> Self {
        Self::default()
    }

    /// Apply one event. `Started` replaces an existing row with the same pid
    /// (pid reuse, or a stop that was lost); `Stopped` of an unknown pid is
    /// ignored.
    pub fn apply(&mut self, ev: ProcEvent) {
        match ev {
            ProcEvent::Started(p) => {
                self.by_pid.insert(p.pid, p);
            }
            ProcEvent::Stopped { pid } => {
                self.by_pid.remove(&pid);
            }
        }
    }

    /// Reconcile with a full snapshot: the table becomes exactly `procs`
    /// (for duplicate pids the last row wins). Returns how many rows changed:
    /// pids added, pids removed, and pids whose row differs.
    pub fn replace_all(&mut self, procs: Vec<ProcInfo>) -> usize {
        let mut next = BTreeMap::new();
        for p in procs {
            next.insert(p.pid, p);
        }
        let mut changed = 0;
        for (pid, row) in &next {
            if self.by_pid.get(pid) != Some(row) {
                changed += 1; // added or different
            }
        }
        changed += self
            .by_pid
            .keys()
            .filter(|pid| !next.contains_key(pid))
            .count(); // removed
        self.by_pid = next;
        changed
    }

    /// The row of `pid`, if it is in the table (a name lookup; no handle).
    pub fn get(&self, pid: u32) -> Option<&ProcInfo> {
        self.by_pid.get(&pid)
    }

    /// Every row, sorted by pid.
    pub fn snapshot(&self) -> Vec<ProcInfo> {
        self.by_pid.values().cloned().collect()
    }

    pub fn len(&self) -> usize {
        self.by_pid.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_pid.is_empty()
    }
}
