//! Dev-mode controller: demotes the user's development processes while a
//! game runs, journalling each process's original settings first.
//!
//! Confinement is per process (priority class, affinity, I/O and memory
//! priority), each change one journal entry with key
//! [`StateKey::ProcSettings`] and scope `Session { game }`, written through
//! [`Engine::apply_value`] (write-ahead). So `SessionManager::recover`
//! repairs a crash like any other session entry, and the system backend
//! (`WinSystem`, Task 38) re-verifies each process's identity before it
//! restores anything.
//!
//! The controller never talks to the operating system itself: process
//! identity, allowed processors and the optional caps go through
//! [`DevHost`]; settings are read through the engine's system backend and
//! written only through the engine.
//!
//! Safety rules:
//!
//! - Processes are chosen by [`select_dev_pids_with`] (exited confined
//!   parents seed their orphans), which never selects a
//!   game, anti-cheat or system-critical image, the agent or its ancestors.
//! - If a PROTECTED process (a game or anti-cheat, [`is_protected`]) is a
//!   descendant of a confined process, of one about to be confined, or of
//!   a confined process that has exited (its parent link dangles), it may
//!   inherit the demotion: everything is reverted at once, caps are
//!   lifted, and dev mode stays off until every game has stopped
//!   ([`DevEvent::LiftedProtectedDescendant`]).
//! - `identify`'s answer is re-checked: a protected or system-critical
//!   image, or one that differs from the snapshot row, is refused.
//! - The demoted settings never raise anything
//!   ([`ProcSettings::demoted`]).
//! - An original that could not be restored safely ([`check_restorable`]:
//!   realtime, raised I/O priority, ...) is never demoted.
//! - One process failing never stops the others.
//! - A process first seen while dev mode is active whose read-back
//!   [`ProcSettings::looks_like_profile`], or equals what was applied to its
//!   nearest confined ancestor (inherited), is journalled with that
//!   ancestor's ORIGINAL, never its own already-demoted read-back. An
//!   ancestor that has exited still counts through its dangling pid.
//!
//! Overlapping games (documented limitation): dev entries are scoped to the
//! FIRST active game. If that game stops while another still runs,
//! `SessionManager::on_stopped` reverts them with the rest of that game's
//! session; the controller notices on its next tick (the entries are
//! reverted behind its back) and re-confines under the game still running.
//! Between those two calls the processes run undemoted for up to one tick.
//!
//! Known residuals (all fail toward "not confined" or "own original"):
//!
//! - After a confined process exits, a process that reuses its pid, lives
//!   less than one tick and spawns a child is never seen; that child looks
//!   like an orphan of nothing. It is new (short-lived in practice), can
//!   never be a game, anti-cheat, critical or excluded image (the selector
//!   refuses those), and journals its own original.
//! - A backwards system clock change can make a real child look older than
//!   its parent; it is then skipped as a stale link (left unconfined).
//! - Excluded or critical images launched FROM a confined process during
//!   the session inherit its demotion and are neither journalled nor
//!   restored (the selector never touches them). The UI should tell users
//!   to start recorders and streaming tools outside dev terminals.
//!
//! Every walk over the process table is iterative and cycle-safe; each call
//! is linear in the table size plus the host calls for NEW selected pids
//! (see [`DevController::on_tick`] for the row cache).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use crate::devmode::{
    is_dev_image, is_system_critical, select_dev_pids_with, DevLimits, DevModeConfig, ProcInfo,
};
use crate::engine::{Engine, EngineError};
use crate::game::Game;
use crate::guard::is_protected;
use crate::journal::{JournalEntry, Scope};
use crate::procsettings::{check_restorable, effective_mask, ProcKey, ProcSettings};
use crate::state::{StateKey, SystemState};

/// Journal `tweak_id` of every dev-mode entry.
pub const DEV_TWEAK_ID: &str = "dev-mode";

/// The operating-system work the controller needs, behind a trait so the
/// guarded, handle-using code lives in the Windows crate and tests use a
/// fake. Errors are messages for the report.
pub trait DevHost {
    /// The identity of the process in snapshot row `p`: pid, creation time
    /// and image (guarded; must refuse protected images).
    fn identify(&mut self, p: &ProcInfo) -> Result<ProcKey, String>;
    /// The processors process `k` may use (its own processor group). `0`
    /// means unknown (for example a multi-group machine).
    fn allowed_affinity(&mut self, k: &ProcKey) -> Result<u64, String>;
    /// Put process `k` under the optional caps (CPU, network).
    fn caps_assign(&mut self, k: &ProcKey) -> Result<(), String>;
    /// Switch the caps on; returns non-fatal warnings.
    fn caps_apply(&mut self, l: &DevLimits) -> Result<Vec<String>, String>;
    /// Switch the caps off. Idempotent.
    fn caps_lift(&mut self) -> Result<(), String>;
}

/// Outcome of one controller call.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DevReport {
    /// Processes newly confined by this call.
    pub confined: usize,
    /// `DevHost::identify` calls made by this call.
    pub identified: usize,
    /// Journal entries restored by this call (stop or lift).
    pub restored: usize,
    /// Pids not confined (or not restored) by this call, with the reason.
    pub skipped: Vec<(u32, String)>,
    /// True if this call lifted dev mode for the rest of the session.
    pub lifted: bool,
}

/// Something worth logging; drained with [`DevController::events`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DevEvent {
    Confined {
        pid: u32,
    },
    /// Not confined, or not restored, and why.
    Skipped {
        pid: u32,
        reason: String,
    },
    Restored {
        pid: u32,
    },
    /// Protected process `pid` is a descendant of a (would-be) confined
    /// process; everything was reverted and dev mode is off for the session.
    LiftedProtectedDescendant {
        pid: u32,
    },
    CapsApplied,
    CapsLifted,
    /// Non-fatal problem (cap assignment or cap warnings).
    Warning(String),
}

/// One confined process instance.
#[derive(Debug, Clone)]
struct Confined {
    key: ProcKey,
    /// Its journal entry.
    id: u64,
    /// The original journalled for it (the baseline for its children).
    original: ProcSettings,
    /// What was written to it (a child reading back exactly this inherited
    /// it, even when it does not "look like" the profile, e.g. idle kept).
    applied: ProcSettings,
    /// Parent pid in the snapshot it was last seen in. Image changes drop
    /// the entry; a ppid change makes the next sweep identify it again.
    ppid: u32,
}

/// What is remembered about a confined process that left the table.
#[derive(Debug, Clone)]
struct GoneEntry {
    original: ProcSettings,
    applied: ProcSettings,
    /// Creation time of the exited process (a child cannot predate it).
    created: u64,
}

/// Most exited confined pids remembered per session.
const MAX_GONE: usize = 4096;

/// Exited confined processes by pid, bounded: the oldest exits are evicted
/// first once [`MAX_GONE`] is reached, so recent exits always count.
#[derive(Debug, Default)]
struct Gone {
    /// pid -> (generation of its latest insert, entry).
    map: HashMap<u32, (u64, GoneEntry)>,
    /// Inserts in order; stale generations are skipped on eviction.
    order: VecDeque<(u32, u64)>,
    next: u64,
}

impl Gone {
    fn insert(&mut self, pid: u32, e: GoneEntry) {
        self.next += 1;
        self.map.insert(pid, (self.next, e));
        self.order.push_back((pid, self.next));
        while self.map.len() > MAX_GONE || self.order.len() > 2 * MAX_GONE {
            let Some((p, generation)) = self.order.pop_front() else {
                break;
            };
            if self.map.get(&p).is_some_and(|(g, _)| *g == generation) {
                self.map.remove(&p);
            }
        }
    }

    fn get(&self, pid: u32) -> Option<&GoneEntry> {
        self.map.get(&pid).map(|(_, e)| e)
    }

    /// Forget `pid` (its stale order entries are skipped on eviction).
    fn remove(&mut self, pid: u32) {
        self.map.remove(&pid);
    }

    fn pids(&self) -> Vec<u32> {
        self.map.keys().copied().collect()
    }

    fn len(&self) -> usize {
        self.map.len()
    }

    fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
    }
}

/// A skip remembered so the same failure is not retried every tick.
#[derive(Debug, Clone)]
struct SkipMemo {
    ppid: u32,
    image: String,
    tick: u64,
}

/// Ticks after which a cached skip is retried (with the same row).
const SKIP_RETRY_TICKS: u64 = 12;

/// The dev-mode controller. See the module docs.
pub struct DevController<H: DevHost> {
    host: H,
    /// Confined processes by pid.
    confined: BTreeMap<u32, Confined>,
    /// Active games, oldest start first; the first is the journal scope.
    active: Vec<Game>,
    /// Lifted for the rest of the session (protected descendant or
    /// [`DevController::lift_for_session`]).
    lifted: bool,
    /// `caps_apply` has been called this session (so `caps_lift` is due).
    caps_attempted: bool,
    events: Vec<DevEvent>,
    /// (pid, reason) pairs already emitted as `Skipped` this session, so a
    /// pid that fails the same way repeatedly is logged once.
    reported: HashSet<(u32, String)>,
    /// Confined processes that left the table this session. Their pids,
    /// while no live process has them, still count as ancestors: for the
    /// protected check (a game may have inherited the demotion) and for the
    /// baseline of an orphaned child.
    gone: Gone,
    /// Pids skipped recently, by row; see [`SKIP_RETRY_TICKS`].
    skip_memo: HashMap<u32, SkipMemo>,
    /// Sweeps so far this session.
    tick: u64,
}

/// Rows of a snapshot by pid (first row wins, like `select_dev_pids`).
struct Table<'a> {
    by_pid: HashMap<u32, &'a ProcInfo>,
}

impl<'a> Table<'a> {
    fn new(procs: &'a [ProcInfo]) -> Table<'a> {
        let mut by_pid = HashMap::with_capacity(procs.len());
        for p in procs {
            by_pid.entry(p.pid).or_insert(p);
        }
        Table { by_pid }
    }

    fn get(&self, pid: u32) -> Option<&'a ProcInfo> {
        self.by_pid.get(&pid).copied()
    }

    /// The first strict ancestor of `pid` (walking ppid links) for which
    /// `hit` holds. `hit` is tested BEFORE a pid is looked up, so a dangling
    /// ppid (a parent that has exited) can still be a hit. Cycle-safe: stops
    /// at a pid already seen, at a missing parent, or after as many steps as
    /// there are rows.
    fn find_ancestor(&self, pid: u32, mut hit: impl FnMut(u32) -> bool) -> Option<u32> {
        let mut seen = HashSet::new();
        seen.insert(pid);
        let mut cur = self.get(pid)?.ppid;
        for _ in 0..=self.by_pid.len() {
            if !seen.insert(cur) {
                return None;
            }
            if hit(cur) {
                return Some(cur);
            }
            cur = self.get(cur)?.ppid;
        }
        None
    }
}

/// Lowercased last path component, for comparing image names.
fn file_name_lower(image: &str) -> String {
    image
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or_default()
        .to_lowercase()
}

fn caps_configured(l: &DevLimits) -> bool {
    l.cpu_cap_percent.is_some() || l.net_cap_bytes_per_sec.is_some()
}

/// A pending dev-mode entry of this controller's kind.
fn is_dev_entry(e: &JournalEntry) -> bool {
    e.tweak_id == DEV_TWEAK_ID
        && matches!(e.scope, Scope::Session { .. })
        && matches!(
            StateKey::from_text(&e.key),
            Some(StateKey::ProcSettings { .. })
        )
}

/// The pid an entry's key names (0 if it does not parse).
fn entry_pid(e: &JournalEntry) -> u32 {
    match StateKey::from_text(&e.key) {
        Some(StateKey::ProcSettings { pid, .. }) => pid,
        _ => 0,
    }
}

/// Per-sweep context for [`DevController::confine_one`].
struct Sweep<'t, 'p> {
    game: Game,
    table: &'t Table<'p>,
    selected: &'t HashSet<u32>,
    cfg: &'t DevModeConfig,
    caps: Caps,
}

/// `selected` with every process after its selected ancestors (parents
/// first, breadth-first from the selected pids whose parent is not
/// selected, ascending at each level). Pids caught in a parent cycle are
/// appended at the end, ascending. Linear in the selection size.
fn parents_first(selected: &[u32], table: &Table<'_>) -> Vec<u32> {
    let set: HashSet<u32> = selected.iter().copied().collect();
    let mut kids: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut queue: VecDeque<u32> = VecDeque::new();
    for &pid in selected {
        match table.get(pid) {
            Some(row) if row.ppid != pid && set.contains(&row.ppid) => {
                kids.entry(row.ppid).or_default().push(pid);
            }
            _ => queue.push_back(pid),
        }
    }
    let mut order = Vec::with_capacity(selected.len());
    let mut done: HashSet<u32> = HashSet::with_capacity(selected.len());
    while let Some(pid) = queue.pop_front() {
        if !done.insert(pid) {
            continue;
        }
        order.push(pid);
        if let Some(children) = kids.get_mut(&pid) {
            children.sort_unstable();
            queue.extend(children.iter().copied());
        }
    }
    let mut rest: Vec<u32> = selected
        .iter()
        .copied()
        .filter(|p| !done.contains(p))
        .collect();
    rest.sort_unstable();
    rest.dedup();
    order.extend(rest);
    order
}

/// Whether the final sweep at stop may touch the caps.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Caps {
    Allowed,
    Skip,
}

impl<H: DevHost> DevController<H> {
    pub fn new(host: H) -> DevController<H> {
        DevController {
            host,
            confined: BTreeMap::new(),
            active: Vec::new(),
            lifted: false,
            caps_attempted: false,
            events: Vec::new(),
            reported: HashSet::new(),
            gone: Gone::default(),
            skip_memo: HashMap::new(),
            tick: 0,
        }
    }

    pub fn host(&self) -> &H {
        &self.host
    }

    pub fn host_mut(&mut self) -> &mut H {
        &mut self.host
    }

    /// Pids currently confined, ascending.
    pub fn confined_pids(&self) -> Vec<u32> {
        self.confined.keys().copied().collect()
    }

    /// True while dev mode is lifted for the rest of the session.
    pub fn is_lifted(&self) -> bool {
        self.lifted
    }

    /// Drain the events gathered since the last call.
    pub fn events(&mut self) -> Vec<DevEvent> {
        std::mem::take(&mut self.events)
    }

    /// A game started. Already active: no-op. Otherwise it joins the active
    /// set and the process table is swept (see [`DevController::on_tick`]).
    pub fn on_game_started<S: SystemState>(
        &mut self,
        engine: &mut Engine<'_, S>,
        game: Game,
        procs: &[ProcInfo],
        cfg: &DevModeConfig,
        own_pid: u32,
    ) -> DevReport {
        if self.active.contains(&game) {
            return DevReport::default();
        }
        self.active.push(game);
        self.sweep(engine, procs, cfg, own_pid, Caps::Allowed)
    }

    /// Periodic re-sweep while a game is active (no-op otherwise, and no-op
    /// once lifted: nothing is confined then and the lift event is not
    /// repeated):
    ///
    /// 1. forget pids that left `procs` or now show another image (their
    ///    entries stay pending until stop; they are remembered as "gone"),
    ///    and entries reverted behind the controller's back (by
    ///    `SessionManager::on_stopped`, `recover` or the panic button);
    /// 2. if a protected process descends from a confined or selected pid,
    ///    or from the dangling pid of a confined process that exited, revert
    ///    everything and stay lifted for the session;
    /// 3. unless `cfg.enabled` is false, confine every selected pid not yet
    ///    confined. A pid already confined whose snapshot row (parent pid,
    ///    image) is unchanged is NOT identified again; a changed row is,
    ///    and a different creation time means a reused pid (a new process).
    ///    A skip (identify, allowed processors, settings read, unrestorable
    ///    original, ...) is cached per row and retried after
    ///    12 sweeps (`SKIP_RETRY_TICKS`) or when the row changes, so `identify`
    ///    runs about once per process appearance.
    ///
    /// Residual risk of the row cache: a pid reused within one tick under
    /// the same parent and image is taken for the old process; the new one
    /// is then not journalled under its own key (it may keep inherited
    /// settings), and the old key's restore is refused by the backend's
    /// identity check (or is a no-op).
    ///
    /// Turning `enabled` off mid-session confines nothing new but keeps what
    /// is confined until stop (use [`DevController::lift_for_session`] to
    /// undo it now); the protected check keeps running.
    pub fn on_tick<S: SystemState>(
        &mut self,
        engine: &mut Engine<'_, S>,
        procs: &[ProcInfo],
        cfg: &DevModeConfig,
        own_pid: u32,
    ) -> DevReport {
        if self.active.is_empty() {
            return DevReport::default();
        }
        self.sweep(engine, procs, cfg, own_pid, Caps::Allowed)
    }

    /// A game stopped. Not active: no-op. Other games still active: nothing
    /// else (see the module docs on overlapping games).
    ///
    /// Last game: when `procs` is given (Task 36 must pass the current
    /// process list) and dev mode is not lifted, first run the same sweep as
    /// [`DevController::on_tick`], so children born since the last tick,
    /// which inherited the demotion, are journalled and restored too (caps
    /// are not touched by it). Then revert every pending dev-mode entry
    /// newest first (a process that has exited fails to restore; it is
    /// reported in `skipped`, its entry stays pending), lift the caps if
    /// they were applied, and clear all state including the lifted flag.
    ///
    /// If that final sweep finds a protected descendant it lifts first, so
    /// `revert_all` runs twice (lift, then stop): a restore failure may then
    /// appear twice in `skipped`, and a `LiftedProtectedDescendant` event is
    /// emitted at stop. Harmless.
    ///
    /// Children born after the last journalled sweep are never in the
    /// journal: after a crash between ticks they can stay demoted (in
    /// practice they exit with their parent, typically within one tick
    /// interval).
    pub fn on_game_stopped<S: SystemState>(
        &mut self,
        engine: &mut Engine<'_, S>,
        game: Game,
        procs: Option<&[ProcInfo]>,
        cfg: &DevModeConfig,
        own_pid: u32,
    ) -> DevReport {
        if !self.active.contains(&game) {
            return DevReport::default();
        }
        if self.active.len() > 1 {
            self.active.retain(|g| *g != game);
            return DevReport::default();
        }
        let mut r = match procs {
            Some(procs) if !self.lifted => self.sweep(engine, procs, cfg, own_pid, Caps::Skip),
            _ => DevReport::default(),
        };
        self.active.clear();
        self.revert_all(engine, &mut r);
        self.lift_caps();
        self.confined.clear();
        self.lifted = false;
        self.reported.clear();
        self.gone.clear();
        self.skip_memo.clear();
        self.tick = 0;
        r
    }

    /// While a game is active: revert everything now and confine nothing
    /// more until every game has stopped (for the panic button, or dev mode
    /// switched off mid-game). With no active game this is a no-op (there
    /// is nothing confined, and the next session must not start lifted).
    pub fn lift_for_session<S: SystemState>(&mut self, engine: &mut Engine<'_, S>) -> DevReport {
        if self.active.is_empty() {
            return DevReport::default();
        }
        let mut r = DevReport {
            lifted: true,
            ..DevReport::default()
        };
        self.lifted = true;
        self.revert_all(engine, &mut r);
        self.lift_caps();
        self.confined.clear();
        r
    }

    /// True if `pid` is a confined process that exited and no live process
    /// has its pid now (a dangling parent link).
    fn dangling_gone(&self, table: &Table<'_>, pid: u32) -> bool {
        self.gone.get(pid).is_some() && table.get(pid).is_none()
    }

    fn sweep<S: SystemState>(
        &mut self,
        engine: &mut Engine<'_, S>,
        procs: &[ProcInfo],
        cfg: &DevModeConfig,
        own_pid: u32,
        caps: Caps,
    ) -> DevReport {
        let mut r = DevReport::default();
        if self.lifted {
            return r;
        }
        self.tick += 1;
        let table = Table::new(procs);

        // 1. Forget what is gone or was reverted behind our back.
        let mut left = Vec::new();
        self.confined.retain(|pid, c| {
            let here = table
                .get(*pid)
                .is_some_and(|p| file_name_lower(&p.image) == file_name_lower(&c.key.image));
            if !here {
                left.push((
                    *pid,
                    GoneEntry {
                        original: c.original.clone(),
                        applied: c.applied.clone(),
                        created: c.key.created,
                    },
                ));
            }
            here
        });
        for (pid, e) in left {
            self.gone.insert(pid, e);
        }
        // A remembered exit whose pid is alive again (any image, parent or
        // creation time; confined by us or not) no longer dangles: the
        // orphan premise is gone, so is the entry. Otherwise a reuser that
        // later exits would leave unrelated children looking like orphans.
        for p in procs {
            self.gone.remove(p.pid);
        }
        let journal = engine.journal();
        self.confined
            .retain(|_, c| journal.entry(c.id).is_some_and(|e| !e.reverted));
        self.skip_memo.retain(|pid, _| table.get(*pid).is_some());

        // 2. Protected descendants of anything confined, about to be, or
        // confined and exited (a dangling parent link).
        let selected = if cfg.enabled {
            // Seeds: confined pids (an orphan confined earlier may be
            // reachable from no root any more) and dangling exited ones.
            let seeds: Vec<u32> = self
                .confined
                .keys()
                .copied()
                .chain(self.gone.pids())
                .collect();
            select_dev_pids_with(procs, cfg, own_pid, &seeds)
        } else {
            Vec::new()
        };
        let selected_set: HashSet<u32> = selected.iter().copied().collect();
        if !self.confined.is_empty() || !selected.is_empty() || self.gone.len() > 0 {
            let hit = procs.iter().find(|p| {
                is_protected(&p.image)
                    && table
                        .find_ancestor(p.pid, |a| {
                            self.confined.contains_key(&a)
                                || selected_set.contains(&a)
                                || self.dangling_gone(&table, a)
                        })
                        .is_some()
            });
            if let Some(p) = hit {
                self.events
                    .push(DevEvent::LiftedProtectedDescendant { pid: p.pid });
                r.lifted = true;
                self.lifted = true;
                self.revert_all(engine, &mut r);
                self.lift_caps();
                self.confined.clear();
                return r;
            }
        }

        // 3. Confine.
        let Some(&game) = self.active.first() else {
            return r;
        };
        let sweep = Sweep {
            game,
            table: &table,
            selected: &selected_set,
            cfg,
            caps,
        };
        for pid in parents_first(&selected, &table) {
            if let Some(row) = table.get(pid) {
                self.confine_one(engine, &sweep, row, &mut r);
            }
        }
        r
    }

    /// Creation time of `pid` if it is confined, or an exited confined
    /// process whose pid dangles.
    fn ancestor_created(&self, table: &Table<'_>, pid: u32) -> Option<u64> {
        match self.confined.get(&pid) {
            Some(c) => Some(c.key.created),
            None if self.dangling_gone(table, pid) => self.gone.get(pid).map(|g| g.created),
            None => None,
        }
    }

    /// Report `pid` as skipped in `r`; emit the event once per session for
    /// the same pid and reason.
    fn skip(&mut self, r: &mut DevReport, pid: u32, reason: String) {
        if self.reported.insert((pid, reason.clone())) {
            self.events.push(DevEvent::Skipped {
                pid,
                reason: reason.clone(),
            });
        }
        r.skipped.push((pid, reason));
    }

    /// [`DevController::skip`], and remember it for this row so it is not
    /// retried for [`SKIP_RETRY_TICKS`] sweeps.
    fn skip_row(&mut self, r: &mut DevReport, row: &ProcInfo, reason: String) {
        self.skip_memo.insert(
            row.pid,
            SkipMemo {
                ppid: row.ppid,
                image: file_name_lower(&row.image),
                tick: self.tick,
            },
        );
        self.skip(r, row.pid, reason);
    }

    fn confine_one<S: SystemState>(
        &mut self,
        engine: &mut Engine<'_, S>,
        sw: &Sweep<'_, '_>,
        row: &ProcInfo,
        r: &mut DevReport,
    ) {
        let (game, table, cfg, caps) = (sw.game, sw.table, sw.cfg, sw.caps);
        let pid = row.pid;
        let row_image = file_name_lower(&row.image);
        // Already confined and the row is unchanged (step 1 dropped image
        // changes): nothing to do, no host call.
        if self.confined.get(&pid).is_some_and(|c| c.ppid == row.ppid) {
            return;
        }
        // Selected only through its ancestry (not by its own name): its
        // nearest confined (or exited confined) ancestor must be confined
        // now, and later (after identify) must not be younger than it.
        // Parents are processed before children, so a parent that failed or
        // was skipped this sweep holds its children back too.
        let parent_created = if is_dev_image(cfg, &row.image) {
            None
        } else {
            let anc = table.find_ancestor(pid, |a| {
                self.confined.contains_key(&a)
                    || sw.selected.contains(&a)
                    || self.dangling_gone(table, a)
            });
            match anc.and_then(|a| self.ancestor_created(table, a)) {
                Some(c) => Some(c),
                None => {
                    return self.skip(r, pid, "parent not confined (this sweep)".into());
                }
            }
        };
        if let Some(m) = self.skip_memo.get(&pid) {
            let same_row = m.ppid == row.ppid && m.image == row_image;
            if same_row && self.tick.saturating_sub(m.tick) < SKIP_RETRY_TICKS {
                return;
            }
        }

        r.identified += 1;
        let identified = self.host.identify(row);
        if identified.is_err() {
            if let Some(c) = self.confined.get_mut(&pid) {
                // Confined earlier, same image, new parent link, identity
                // unreadable now: keep it (nothing is written now); stop
                // restores it as usual.
                c.ppid = row.ppid;
                return;
            }
        }
        let key = match identified {
            Ok(k) if k.pid != pid => {
                return self.skip_row(r, row, format!("identify returned pid {}", k.pid));
            }
            // Defence in depth: never trust the host to have refused these.
            Ok(k) if is_protected(&k.image) || is_system_critical(&k.image) => {
                return self.skip_row(
                    r,
                    row,
                    format!(
                        "identify returned a protected or critical image {:?}",
                        k.image
                    ),
                );
            }
            Ok(k) if file_name_lower(&k.image) != row_image => {
                return self.skip_row(
                    r,
                    row,
                    format!(
                        "identify returned image {:?}, the snapshot says {:?}",
                        k.image, row.image
                    ),
                );
            }
            Ok(k) => k,
            Err(e) => return self.skip_row(r, row, format!("identify failed: {e}")),
        };
        if let Some(pc) = parent_created {
            if key.created < pc {
                return self.skip_row(
                    r,
                    row,
                    format!(
                        "created at {} but its apparent parent at {pc}: it predates its \
                         apparent parent: stale parent link (the parent pid was reused)",
                        key.created
                    ),
                );
            }
        }
        if let Some(c) = self.confined.get_mut(&pid) {
            if c.key.created == key.created {
                c.ppid = row.ppid; // the same instance, re-parented
                return;
            }
            // Pid reused: the old entry stays pending (its restore will
            // find the old instance gone); the new process is new.
            self.confined.remove(&pid);
        }

        let allowed = match self.host.allowed_affinity(&key) {
            Ok(a) => a,
            Err(e) => {
                return self.skip_row(r, row, format!("allowed processors unreadable: {e}"));
            }
        };
        let Some(mask) = effective_mask(cfg.limits.affinity_mask, allowed) else {
            return self.skip_row(
                r,
                row,
                "affinity unknown or multi-group (no allowed processors reported); nothing changed"
                    .into(),
            );
        };

        let state_key = key.state_key();
        let current = match engine.sys().read(&state_key) {
            Ok(Some(text)) => match ProcSettings::from_text(&text) {
                Some(s) => s,
                None => return self.skip_row(r, row, "settings unreadable: bad text".into()),
            },
            Ok(None) => return self.skip_row(r, row, "settings unreadable: no value".into()),
            Err(e) => return self.skip_row(r, row, format!("settings unreadable: {e}")),
        };

        // Baseline rule: an inherited demotion restores to the nearest
        // confined ancestor's original, including one that has exited (its
        // dangling pid). Inherited means the read-back looks like the
        // profile (matched with the mask actually applied, which may be a
        // fallback outside the configured one) or equals exactly what was
        // applied to that ancestor (e.g. an idle parent kept idle).
        let profile = DevLimits {
            affinity_mask: mask,
            ..cfg.limits.clone()
        };
        let ancestor = table
            .find_ancestor(pid, |a| {
                self.confined.contains_key(&a) || self.dangling_gone(table, a)
            })
            .and_then(|a| match self.confined.get(&a) {
                Some(c) => Some((c.original.clone(), c.applied.clone(), c.key.created)),
                None => self
                    .gone
                    .get(a)
                    .map(|g| (g.original.clone(), g.applied.clone(), g.created)),
            })
            // A stale link (the "ancestor" is younger) is no ancestor.
            .filter(|(_, _, anc_created)| *anc_created <= key.created)
            .map(|(o, a, _)| (o, a));
        let original = match ancestor {
            Some((anc_original, anc_applied))
                if current.looks_like_profile(&profile) || current == anc_applied =>
            {
                anc_original
            }
            _ => current,
        };
        if let Err(e) = check_restorable(&original) {
            return self.skip_row(
                r,
                row,
                format!("original settings cannot be restored safely: {e}; nothing changed"),
            );
        }

        let demoted = ProcSettings::demoted(&original, &cfg.limits, mask);
        let result = engine.apply_value(
            DEV_TWEAK_ID,
            Scope::Session { game },
            &state_key,
            &demoted.to_text(),
            Some(Some(original.to_text())),
        );
        self.skip_memo.remove(&pid);
        let id = match result {
            Ok(id) => id,
            Err(EngineError::Write { applied, source }) => {
                // Journalled but not (fully) written: keep it recorded so it
                // is not retried every tick; stop restores the original.
                if let Some(&id) = applied.last() {
                    self.confined.insert(
                        pid,
                        Confined {
                            key,
                            id,
                            original,
                            applied: demoted,
                            ppid: row.ppid,
                        },
                    );
                }
                return self.skip(
                    r,
                    pid,
                    format!("write failed: {source}; journalled, restored at stop"),
                );
            }
            Err(e) => return self.skip_row(r, row, e.to_string()),
        };
        self.confined.insert(
            pid,
            Confined {
                key: key.clone(),
                id,
                original,
                applied: demoted,
                ppid: row.ppid,
            },
        );
        r.confined += 1;
        self.events.push(DevEvent::Confined { pid });

        if caps == Caps::Allowed && caps_configured(&cfg.limits) {
            self.assign_caps(&key, &cfg.limits);
        }
    }

    /// Assign `key` to the caps; on the first successful assignment of the
    /// session, switch the caps on (once). Failures are warnings: the
    /// per-process confinement stays.
    fn assign_caps(&mut self, key: &ProcKey, l: &DevLimits) {
        if let Err(e) = self.host.caps_assign(key) {
            self.events.push(DevEvent::Warning(format!(
                "pid {}: cap assignment failed: {e}; per-process confinement kept",
                key.pid
            )));
            return;
        }
        if self.caps_attempted {
            return;
        }
        self.caps_attempted = true;
        match self.host.caps_apply(l) {
            Ok(warnings) => {
                self.events.push(DevEvent::CapsApplied);
                self.events
                    .extend(warnings.into_iter().map(DevEvent::Warning));
            }
            Err(e) => self
                .events
                .push(DevEvent::Warning(format!("caps not applied: {e}"))),
        }
    }

    /// Lift the caps if `caps_apply` was called this session.
    fn lift_caps(&mut self) {
        if !self.caps_attempted {
            return;
        }
        self.caps_attempted = false;
        match self.host.caps_lift() {
            Ok(()) => self.events.push(DevEvent::CapsLifted),
            Err(e) => self
                .events
                .push(DevEvent::Warning(format!("lifting caps failed: {e}"))),
        }
    }

    /// Revert every pending dev-mode entry (any game: when this runs, no
    /// game still needs them), newest first, and report per pid.
    fn revert_all<S: SystemState>(&mut self, engine: &mut Engine<'_, S>, r: &mut DevReport) {
        let targets: Vec<(u64, u32)> = engine
            .journal()
            .pending()
            .into_iter()
            .filter(|e| is_dev_entry(e))
            .map(|e| (e.id, entry_pid(e)))
            .collect();
        if targets.is_empty() {
            return;
        }
        let report = engine.revert_where(is_dev_entry);
        for (id, pid) in targets {
            let done = engine.journal().entry(id).is_some_and(|e| e.reverted);
            if done {
                r.restored += 1;
                self.events.push(DevEvent::Restored { pid });
            } else {
                let why = report
                    .failed
                    .iter()
                    .find(|(f, _)| *f == id)
                    .map_or("still pending", |(_, w)| w.as_str());
                self.skip(r, pid, format!("restore failed: {why}"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(class: u32) -> GoneEntry {
        let s = ProcSettings {
            priority_class: class,
            affinity: 1,
            io_priority: None,
            memory_priority: None,
        };
        GoneEntry {
            original: s.clone(),
            applied: s,
            created: 1,
        }
    }

    #[test]
    fn gone_evicts_the_oldest_exits_beyond_the_cap() {
        let mut g = Gone::default();
        let total = MAX_GONE as u32 + 100;
        for pid in 0..total {
            g.insert(pid, entry(0x20));
        }
        assert_eq!(g.len(), MAX_GONE);
        // The newest are all recognised, the oldest 100 evicted.
        for pid in 100..total {
            assert!(g.get(pid).is_some(), "{pid}");
        }
        for pid in 0..100 {
            assert!(g.get(pid).is_none(), "{pid}");
        }
        assert!(g.order.len() <= 2 * MAX_GONE);
    }

    #[test]
    fn gone_reinsert_refreshes_age_and_order_stays_bounded() {
        let mut g = Gone::default();
        g.insert(7, entry(0x20));
        for pid in 1000..1000 + MAX_GONE as u32 - 1 {
            g.insert(pid, entry(0x20));
        }
        // 7 is the oldest; re-inserting it makes it the newest.
        g.insert(7, entry(0x40));
        g.insert(50_000, entry(0x20));
        assert_eq!(g.get(7).map(|e| e.original.priority_class), Some(0x40));
        assert!(g.get(1000).is_none(), "the oldest other entry went");
        // Many re-inserts of one pid never grow the order without bound.
        for _ in 0..10 * MAX_GONE {
            g.insert(7, entry(0x20));
        }
        assert!(g.order.len() <= 2 * MAX_GONE);
        assert!(g.get(7).is_some());
    }
}
