//! Background-app demotion: lowers the priority of the apps on a user-edited
//! list (OneDrive, the search indexer, ...) while a game runs, and puts every
//! setting back afterwards.
//!
//! This is the dev-mode machinery reused with a different policy, not a
//! second mechanism: the same [`DevHost::identify`] (guarded process
//! identity), the same journal key [`StateKey::ProcSettings`] (so the Windows
//! backend re-verifies each process before it writes or restores anything,
//! and `SessionManager::recover` repairs a crash), the same
//! [`Engine::apply_value`] (write-ahead journalling) and the same selection
//! walk ([`select_dev_pids_with`]). What differs:
//!
//! - the list is the user's ([`DemoteConfig::images`]); a list that names a
//!   game, launcher, anti-cheat or system-critical image is REJECTED as a
//!   whole ([`DemoteError`]) and nothing is demoted;
//! - the settings written are idle (or below-normal) priority class, very low
//!   I/O priority and low memory priority, never raising anything. The
//!   affinity written is the process's OWN current affinity, so it does not
//!   change; there is no job object, no cap and no termination of anything.
//!   EcoQoS is not available in [`ProcSettings`] and is not used;
//! - its journal entries carry [`DEMOTE_TWEAK_ID`], not `dev-mode`, so the two
//!   controllers revert only their own.
//!
//! Safety rules, all enforced here and again by the backend:
//!
//! - the selection never contains a protected image (by name or path), a
//!   system-critical image, an excluded streaming/recording app, pids 0 and
//!   4, this process or its ancestors, nor anything below a protected image;
//! - `identify`'s answer is re-checked (protected or critical image, or an
//!   image that differs from the snapshot row, is refused);
//! - if a protected process descends from a demoted process (a game started
//!   from a listed app), everything is reverted at once and demotion stays
//!   off until every game has stopped ([`DemoteEvent::LiftedProtectedDescendant`]);
//! - an original that could not be restored safely (realtime, raised I/O
//!   priority, ...) is never demoted; one failing process never stops the
//!   others.
//!
//! Children inherit all four settings from a demoted parent. A child first
//! seen later whose read-back equals what was applied to its confined
//! ancestor (live, or exited and remembered) is journalled with that
//! ancestor's ORIGINAL, never its own already-demoted read-back.
//!
//! Residuals (all fail toward "not demoted"): a child born after the last
//! sweep and exited before the next is never seen; a pid reused within one
//! sweep under the same parent and image is taken for the old process. Task 36
//! must call [`DemoteController::on_tick`] at the dev-mode cadence and
//! [`DemoteController::on_game_stopped`] when the last game stops.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::devctl::DevHost;
use crate::devmode::{
    check_confine_images, is_system_critical, select_dev_pids_with, DevModeConfig, PriorityClass,
    ProcInfo, DEFAULT_EXCLUDE_IMAGES,
};
use crate::engine::{Engine, EngineError};
use crate::game::Game;
use crate::guard::is_protected;
use crate::journal::{JournalEntry, Scope};
use crate::procsettings::{
    check_restorable, class_rank, priority_class_code, ProcKey, ProcSettings, MEMORY_PRIORITY_LOW,
};
use crate::state::{StateKey, SystemState};

/// Journal `tweak_id` of every demotion entry (also the catalogue id).
pub const DEMOTE_TWEAK_ID: &str = "demote_background_apps";

/// I/O priority hint "very low" (0 very low, 1 low, 2 normal): the lowest
/// there is, so a readable value is always set to it and never raised.
pub const IO_PRIORITY_VERY_LOW: u32 = 0;

/// The default list: cloud sync, the search indexer and the browser updater.
/// Conservative on purpose; the user edits it.
pub const DEFAULT_IMAGES: &[&str] = &[
    "OneDrive.exe",
    "SearchIndexer.exe",
    "MicrosoftEdgeUpdate.exe",
];

/// Why a list or an entry was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DemoteError {
    /// A game, launcher or anti-cheat image (matched by name or path).
    #[error("{0:?} is a game, launcher or anti-cheat image and can never be demoted")]
    Protected(String),
    /// A shell, session or security-critical image.
    #[error("{0:?} is a system-critical image and can never be demoted")]
    SystemCritical(String),
    /// Not a plain `.exe` file name, empty, too long, too many entries, ...
    #[error("{0}")]
    Invalid(String),
}

/// The background-app demotion settings. Stored as `demote.toml` next to
/// `devmode.toml`; every field has a default.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DemoteConfig {
    /// Off by default.
    pub enabled: bool,
    /// Image file names to demote (case-insensitive, `.exe`).
    pub images: Vec<String>,
    /// Idle (default) or below normal.
    pub priority: PriorityClass,
}

impl Default for DemoteConfig {
    fn default() -> Self {
        DemoteConfig {
            enabled: false,
            images: DEFAULT_IMAGES.iter().map(|s| s.to_string()).collect(),
            priority: PriorityClass::Idle,
        }
    }
}

/// `Ok` if `images` may be demoted: every entry a plain `.exe` file name that
/// is neither protected nor system-critical, at most 32 entries.
pub fn validate_images(images: &[String]) -> Result<(), DemoteError> {
    for img in images {
        if is_protected(img) {
            return Err(DemoteError::Protected(img.clone()));
        }
        if is_system_critical(img) {
            return Err(DemoteError::SystemCritical(img.clone()));
        }
    }
    check_confine_images("images", images).map_err(DemoteError::Invalid)
}

impl DemoteConfig {
    pub fn validate(&self) -> Result<(), DemoteError> {
        validate_images(&self.images)
    }

    /// Read `<dir>/demote.toml`. A missing file is the default config;
    /// malformed or invalid content is an `InvalidData` error naming the file.
    pub fn load(dir: &Path) -> io::Result<DemoteConfig> {
        let path = dir.join("demote.toml");
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(DemoteConfig::default()),
            Err(e) => return Err(e),
        };
        let invalid = |why: String| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: {why}", path.display()),
            )
        };
        let cfg: DemoteConfig = toml::from_str(&text).map_err(|e| invalid(e.to_string()))?;
        cfg.validate().map_err(|e| invalid(e.to_string()))?;
        Ok(cfg)
    }

    /// Write `<dir>/demote.toml` (validated first; temp file, synced, renamed).
    pub fn save(&self, dir: &Path) -> io::Result<()> {
        let target = dir.join("demote.toml");
        self.validate().map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: {e}", target.display()),
            )
        })?;
        let text = toml::to_string_pretty(self)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        std::fs::create_dir_all(dir)?;
        crate::safefile::write_atomic(&target, text.as_bytes())
    }
}

/// The selection configuration for `images`: no roots, the list as "extra
/// images", the streaming/recording apps excluded.
fn selection_cfg(images: &[String]) -> DevModeConfig {
    DevModeConfig {
        roots: Vec::new(),
        extra_images: images.to_vec(),
        exclude_images: DEFAULT_EXCLUDE_IMAGES
            .iter()
            .map(|s| s.to_string())
            .collect(),
        enabled: true,
        ..DevModeConfig::default()
    }
}

/// Rows to demote for the list `images`, in ascending pid order.
///
/// A list that names a protected or system-critical image (or is malformed)
/// is an error and NOTHING is selected. Otherwise: every process whose image
/// is on the list plus everything below it (children inherit the demotion),
/// minus protected images (also by path), system-critical images, excluded
/// streaming/recording apps, pids 0 and 4, `own_pid` and its ancestors, and
/// everything below a protected or excluded process. [`ProcInfo`] rows carry
/// only a file name, so a path check applies when the snapshot supplies one;
/// the Windows host checks the real path at `identify` time.
pub fn select_demotable(
    procs: &[ProcInfo],
    images: &[String],
    own_pid: u32,
) -> Result<Vec<ProcInfo>, DemoteError> {
    select_with_seeds(procs, images, own_pid, &[])
}

fn select_with_seeds(
    procs: &[ProcInfo],
    images: &[String],
    own_pid: u32,
    seeds: &[u32],
) -> Result<Vec<ProcInfo>, DemoteError> {
    validate_images(images)?;
    let cfg = selection_cfg(images);
    let pids = select_dev_pids_with(procs, &cfg, own_pid, seeds);
    let mut out = Vec::with_capacity(pids.len());
    let mut seen = HashSet::new();
    for pid in pids {
        if !seen.insert(pid) {
            continue;
        }
        if let Some(row) = procs.iter().find(|p| p.pid == pid) {
            // Defence in depth: the walk already blocks these.
            if row.pid == own_pid
                || row.pid == 0
                || row.pid == 4
                || is_protected(&row.image)
                || is_system_critical(&row.image)
            {
                continue;
            }
            out.push(row.clone());
        }
    }
    Ok(out)
}

/// The settings written for a process whose original is `original`: the
/// configured priority class unless the original is already lower, the SAME
/// affinity, I/O priority very low and memory priority low, never raised. A
/// value that could not be read (`None`) stays `None`.
pub fn demoted(original: &ProcSettings, class: PriorityClass) -> ProcSettings {
    let profile_class = priority_class_code(class);
    let priority_class = match (
        class_rank(original.priority_class),
        class_rank(profile_class),
    ) {
        (Some(o), Some(p)) if o < p => original.priority_class,
        _ => profile_class,
    };
    ProcSettings {
        priority_class,
        affinity: original.affinity,
        io_priority: original.io_priority.map(|_| IO_PRIORITY_VERY_LOW),
        memory_priority: original.memory_priority.map(|m| m.min(MEMORY_PRIORITY_LOW)),
    }
}

/// Outcome of one controller call.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DemoteReport {
    /// Processes newly demoted by this call.
    pub confined: usize,
    /// `DevHost::identify` calls made by this call.
    pub identified: usize,
    /// Journal entries restored by this call (stop or lift).
    pub restored: usize,
    /// Pids not demoted (or not restored) by this call, with the reason.
    pub skipped: Vec<(u32, String)>,
    /// True if this call lifted demotion for the rest of the session.
    pub lifted: bool,
    /// Set when the configured list was refused; nothing was demoted.
    pub rejected: Option<DemoteError>,
}

/// Something worth logging; drained with [`DemoteController::events`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DemoteEvent {
    Confined {
        pid: u32,
    },
    Skipped {
        pid: u32,
        reason: String,
    },
    Restored {
        pid: u32,
    },
    /// Protected process `pid` descends from a demoted (or about to be
    /// demoted) process; everything was reverted for the rest of the session.
    LiftedProtectedDescendant {
        pid: u32,
    },
    /// The configured list was refused (logged once per distinct reason).
    Rejected(String),
}

#[derive(Debug, Clone)]
struct Confined {
    key: ProcKey,
    id: u64,
    original: ProcSettings,
    applied: ProcSettings,
    ppid: u32,
}

#[derive(Debug, Clone)]
struct GoneEntry {
    pid: u32,
    original: ProcSettings,
    applied: ProcSettings,
    created: u64,
}

/// Most exited demoted processes remembered per session.
const MAX_GONE: usize = 1024;
/// Sweeps after which a cached skip is retried.
const SKIP_RETRY_TICKS: u64 = 12;

#[derive(Debug, Clone)]
struct SkipMemo {
    ppid: u32,
    image: String,
    tick: u64,
}

fn file_name_lower(image: &str) -> String {
    image
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or_default()
        .trim()
        .to_lowercase()
}

/// Rows of a snapshot by pid (first row wins).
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

    /// First strict ancestor of `pid` for which `hit` holds; `hit` is tried
    /// before the pid is looked up, so a dangling parent can be a hit.
    /// Cycle-safe.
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

fn is_demote_entry(e: &JournalEntry) -> bool {
    e.tweak_id == DEMOTE_TWEAK_ID
        && matches!(e.scope, Scope::Session { .. })
        && matches!(
            StateKey::from_text(&e.key),
            Some(StateKey::ProcSettings { .. })
        )
}

fn entry_pid(e: &JournalEntry) -> u32 {
    match StateKey::from_text(&e.key) {
        Some(StateKey::ProcSettings { pid, .. }) => pid,
        _ => 0,
    }
}

/// The demotion controller. See the module docs.
pub struct DemoteController<H: DevHost> {
    host: H,
    confined: BTreeMap<u32, Confined>,
    /// Active games, oldest first; the first is the journal scope.
    active: Vec<Game>,
    lifted: bool,
    events: Vec<DemoteEvent>,
    reported: HashSet<(u32, String)>,
    reported_rejections: HashSet<String>,
    gone: VecDeque<GoneEntry>,
    skip_memo: HashMap<u32, SkipMemo>,
    tick: u64,
}

impl<H: DevHost> DemoteController<H> {
    pub fn new(host: H) -> DemoteController<H> {
        DemoteController {
            host,
            confined: BTreeMap::new(),
            active: Vec::new(),
            lifted: false,
            events: Vec::new(),
            reported: HashSet::new(),
            reported_rejections: HashSet::new(),
            gone: VecDeque::new(),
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

    /// Pids currently demoted, ascending.
    pub fn confined_pids(&self) -> Vec<u32> {
        self.confined.keys().copied().collect()
    }

    /// True while demotion is lifted for the rest of the session.
    pub fn is_lifted(&self) -> bool {
        self.lifted
    }

    /// Drain the events gathered since the last call.
    pub fn events(&mut self) -> Vec<DemoteEvent> {
        std::mem::take(&mut self.events)
    }

    /// A game started. Already active: no-op. Otherwise it joins the active
    /// set and the process table is swept (see [`DemoteController::on_tick`]).
    pub fn on_game_started<S: SystemState>(
        &mut self,
        engine: &mut Engine<'_, S>,
        game: Game,
        procs: &[ProcInfo],
        cfg: &DemoteConfig,
        own_pid: u32,
    ) -> DemoteReport {
        if self.active.contains(&game) {
            return DemoteReport::default();
        }
        self.active.push(game);
        self.sweep(engine, procs, cfg, own_pid)
    }

    /// Periodic re-sweep while a game is active (no-op otherwise, and once
    /// lifted). Forgets processes that left or changed image and entries
    /// reverted behind its back; refuses a rejected list; lifts when a
    /// protected process descends from a demoted one; otherwise demotes every
    /// selected process not yet demoted. Turning `enabled` off mid-session
    /// demotes nothing new and keeps what is demoted until stop (use
    /// [`DemoteController::lift_for_session`] to undo it now).
    pub fn on_tick<S: SystemState>(
        &mut self,
        engine: &mut Engine<'_, S>,
        procs: &[ProcInfo],
        cfg: &DemoteConfig,
        own_pid: u32,
    ) -> DemoteReport {
        if self.active.is_empty() {
            return DemoteReport::default();
        }
        self.sweep(engine, procs, cfg, own_pid)
    }

    /// A game stopped. Not active: no-op. Other games still active: nothing
    /// else. Last game: revert every pending demotion entry newest first (a
    /// process that has exited fails to restore; it is reported in `skipped`
    /// and its entry stays pending for the next recovery), then forget all
    /// state including the lifted flag.
    pub fn on_game_stopped<S: SystemState>(
        &mut self,
        engine: &mut Engine<'_, S>,
        game: Game,
    ) -> DemoteReport {
        if !self.active.contains(&game) {
            return DemoteReport::default();
        }
        if self.active.len() > 1 {
            self.active.retain(|g| *g != game);
            return DemoteReport::default();
        }
        let mut r = DemoteReport::default();
        self.active.clear();
        self.revert_all(engine, &mut r);
        self.confined.clear();
        self.lifted = false;
        self.reported.clear();
        self.reported_rejections.clear();
        self.gone.clear();
        self.skip_memo.clear();
        self.tick = 0;
        r
    }

    /// While a game is active: revert everything now and demote nothing more
    /// until every game has stopped (the panic button, or demotion switched
    /// off mid-game). No active game: no-op.
    pub fn lift_for_session<S: SystemState>(&mut self, engine: &mut Engine<'_, S>) -> DemoteReport {
        if self.active.is_empty() {
            return DemoteReport::default();
        }
        let mut r = DemoteReport {
            lifted: true,
            ..DemoteReport::default()
        };
        self.lifted = true;
        self.revert_all(engine, &mut r);
        self.confined.clear();
        r
    }

    fn remember_gone(&mut self, e: GoneEntry) {
        self.gone.retain(|g| g.pid != e.pid);
        self.gone.push_back(e);
        while self.gone.len() > MAX_GONE {
            self.gone.pop_front();
        }
    }

    fn gone_entry(&self, pid: u32) -> Option<&GoneEntry> {
        self.gone.iter().find(|g| g.pid == pid)
    }

    /// `pid` is a demoted process that exited and no live process has its
    /// pid now (a dangling parent link).
    fn dangling_gone(&self, table: &Table<'_>, pid: u32) -> bool {
        self.gone_entry(pid).is_some() && table.get(pid).is_none()
    }

    fn sweep<S: SystemState>(
        &mut self,
        engine: &mut Engine<'_, S>,
        procs: &[ProcInfo],
        cfg: &DemoteConfig,
        own_pid: u32,
    ) -> DemoteReport {
        let mut r = DemoteReport::default();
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
                left.push(GoneEntry {
                    pid: *pid,
                    original: c.original.clone(),
                    applied: c.applied.clone(),
                    created: c.key.created,
                });
            }
            here
        });
        for e in left {
            self.remember_gone(e);
        }
        for p in procs {
            self.gone.retain(|g| g.pid != p.pid);
        }
        let journal = engine.journal();
        self.confined
            .retain(|_, c| journal.entry(c.id).is_some_and(|e| !e.reverted));
        self.skip_memo.retain(|pid, _| table.get(*pid).is_some());

        if !cfg.enabled {
            return r;
        }

        // 2. The list: refused as a whole when it names anything protected.
        let seeds: Vec<u32> = self
            .confined
            .keys()
            .copied()
            .chain(self.gone.iter().map(|g| g.pid))
            .collect();
        let rows = match select_with_seeds(procs, &cfg.images, own_pid, &seeds) {
            Ok(rows) => rows,
            Err(e) => {
                if self.reported_rejections.insert(e.to_string()) {
                    self.events.push(DemoteEvent::Rejected(e.to_string()));
                }
                r.rejected = Some(e);
                return r;
            }
        };
        let selected: Vec<u32> = rows.iter().map(|p| p.pid).collect();
        let selected_set: HashSet<u32> = selected.iter().copied().collect();

        // 3. Protected descendants of anything demoted, about to be, or
        // demoted and exited (a dangling parent link).
        if !self.confined.is_empty() || !selected.is_empty() || !self.gone.is_empty() {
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
                    .push(DemoteEvent::LiftedProtectedDescendant { pid: p.pid });
                r.lifted = true;
                self.lifted = true;
                self.revert_all(engine, &mut r);
                self.confined.clear();
                return r;
            }
        }

        // 4. Demote, parents first.
        let Some(&game) = self.active.first() else {
            return r;
        };
        for pid in parents_first(&selected, &table) {
            if let Some(row) = table.get(pid) {
                self.confine_one(engine, game, &table, &selected_set, cfg, row, &mut r);
            }
        }
        r
    }

    fn skip(&mut self, r: &mut DemoteReport, pid: u32, reason: String) {
        if self.reported.insert((pid, reason.clone())) {
            self.events.push(DemoteEvent::Skipped {
                pid,
                reason: reason.clone(),
            });
        }
        r.skipped.push((pid, reason));
    }

    /// [`skip`](Self::skip), remembered for this row so it is not retried for
    /// [`SKIP_RETRY_TICKS`] sweeps.
    fn skip_row(&mut self, r: &mut DemoteReport, row: &ProcInfo, reason: String) {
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

    #[allow(clippy::too_many_arguments)]
    fn confine_one<S: SystemState>(
        &mut self,
        engine: &mut Engine<'_, S>,
        game: Game,
        table: &Table<'_>,
        selected: &HashSet<u32>,
        cfg: &DemoteConfig,
        row: &ProcInfo,
        r: &mut DemoteReport,
    ) {
        let pid = row.pid;
        let row_image = file_name_lower(&row.image);
        if self.confined.get(&pid).is_some_and(|c| c.ppid == row.ppid) {
            return;
        }
        // Selected only through its ancestry: its nearest demoted ancestor
        // must be demoted now, and (after identify) not younger than it.
        let listed = cfg.images.iter().any(|i| file_name_lower(i) == row_image);
        let parent_created = if listed {
            None
        } else {
            let anc = table.find_ancestor(pid, |a| {
                self.confined.contains_key(&a)
                    || selected.contains(&a)
                    || self.dangling_gone(table, a)
            });
            match anc.and_then(|a| self.ancestor_created(table, a)) {
                Some(c) => Some(c),
                None => return self.skip(r, pid, "parent not demoted (this sweep)".into()),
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
                // Demoted earlier, same image, new parent link, identity
                // unreadable now: keep it; stop restores it as usual.
                c.ppid = row.ppid;
                return;
            }
        }
        let key = match identified {
            Ok(k) if k.pid != pid => {
                return self.skip_row(r, row, format!("identify returned pid {}", k.pid));
            }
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
                        "created at {} but its apparent parent at {pc}: stale parent link",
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
            // Pid reused: the old entry stays pending (its restore will find
            // the old instance gone); the new process is new.
            self.confined.remove(&pid);
        }

        let state_key = key.state_key();
        let current = match engine.sys().read(&state_key) {
            Ok(Some(text)) => match ProcSettings::from_text(&text) {
                Some(s) => s,
                None => return self.skip_row(r, row, "settings unreadable: bad text".into()),
            },
            Ok(None) => return self.skip_row(r, row, "settings unreadable: no value".into()),
            Err(e) => return self.skip_row(r, row, format!("settings unreadable: {e}")),
        };

        // Baseline: an inherited demotion restores to the nearest demoted
        // ancestor's original (live, or exited and remembered).
        let ancestor = table
            .find_ancestor(pid, |a| {
                self.confined.contains_key(&a) || self.dangling_gone(table, a)
            })
            .and_then(|a| match self.confined.get(&a) {
                Some(c) => Some((c.original.clone(), c.applied.clone(), c.key.created)),
                None => self
                    .gone_entry(a)
                    .map(|g| (g.original.clone(), g.applied.clone(), g.created)),
            })
            .filter(|(_, _, anc_created)| *anc_created <= key.created)
            .map(|(o, a, _)| (o, a));
        let original = match ancestor {
            Some((anc_original, anc_applied)) if current == anc_applied => anc_original,
            _ => current,
        };
        if let Err(e) = check_restorable(&original) {
            return self.skip_row(
                r,
                row,
                format!("original settings cannot be restored safely: {e}; nothing changed"),
            );
        }

        let applied = demoted(&original, cfg.priority);
        if applied == original {
            return self.skip_row(r, row, "already at or below the demoted settings".into());
        }
        let result = engine.apply_value(
            DEMOTE_TWEAK_ID,
            Scope::Session { game },
            &state_key,
            &applied.to_text(),
            Some(Some(original.to_text())),
        );
        self.skip_memo.remove(&pid);
        let id = match result {
            Ok(id) => id,
            Err(EngineError::Write {
                applied: ids,
                source,
            }) => {
                // Journalled but not (fully) written: keep it recorded so it
                // is not retried every tick; stop restores the original.
                if let Some(&id) = ids.last() {
                    self.confined.insert(
                        pid,
                        Confined {
                            key,
                            id,
                            original,
                            applied,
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
                key,
                id,
                original,
                applied,
                ppid: row.ppid,
            },
        );
        r.confined += 1;
        self.events.push(DemoteEvent::Confined { pid });
    }

    fn ancestor_created(&self, table: &Table<'_>, pid: u32) -> Option<u64> {
        match self.confined.get(&pid) {
            Some(c) => Some(c.key.created),
            None if self.dangling_gone(table, pid) => self.gone_entry(pid).map(|g| g.created),
            None => None,
        }
    }

    /// Revert every pending demotion entry (newest first) and report per pid.
    fn revert_all<S: SystemState>(&mut self, engine: &mut Engine<'_, S>, r: &mut DemoteReport) {
        let targets: Vec<(u64, u32)> = engine
            .journal()
            .pending()
            .into_iter()
            .filter(|e| is_demote_entry(e))
            .map(|e| (e.id, entry_pid(e)))
            .collect();
        if targets.is_empty() {
            return;
        }
        let report = engine.revert_where(is_demote_entry);
        for (id, pid) in targets {
            let done = engine.journal().entry(id).is_some_and(|e| e.reverted);
            if done {
                r.restored += 1;
                self.events.push(DemoteEvent::Restored { pid });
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

/// `selected` with every process after its selected ancestors (breadth-first
/// from the selected pids whose parent is not selected, ascending at each
/// level); pids caught in a parent cycle are appended, ascending.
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
