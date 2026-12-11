//! Dev-mode data types and process selection.
//!
//! Dev mode confines the user's own development tools (VS Code, AI agents,
//! node, git, cargo, language servers) while a game runs. This module decides
//! WHICH processes those are, from a plain snapshot of ids and image names. It
//! never opens a handle to anything; acting on the result is the Windows
//! backend's job, and it must still pass every pid through the process guard.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::guard::is_protected;

/// One row of a process snapshot: ids and a bare image name, nothing more.
///
/// `image` is the file name as a Toolhelp snapshot reports it (for example
/// `explorer.exe`), not a path. No handle to the process is ever involved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcInfo {
    pub pid: u32,
    pub ppid: u32,
    pub image: String,
}

/// Scheduling priority class for confined processes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PriorityClass {
    Idle,
    #[default]
    BelowNormal,
}

/// Limits applied to every selected dev process.
/// The affinity mask of a config nobody has edited. It means "the last
/// quarter of the logical processors" (see
/// [`crate::procsettings::effective_mask`]); on a 16-thread PC that is
/// exactly these bits.
pub const DEFAULT_AFFINITY_MASK: u64 = 0xF000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DevLimits {
    /// Logical processors the dev processes may run on, one bit each.
    /// Default `0xF000`: logical processors 12 to 15 (the last four threads).
    pub affinity_mask: u64,
    pub priority: PriorityClass,
    /// Total CPU cap for the dev job, percent of the machine (1 to 100).
    pub cpu_cap_percent: Option<u8>,
    /// Network cap for the dev job, bytes per second.
    pub net_cap_bytes_per_sec: Option<u64>,
    pub io_priority_low: bool,
    pub memory_priority_low: bool,
}

impl Default for DevLimits {
    fn default() -> Self {
        DevLimits {
            affinity_mask: DEFAULT_AFFINITY_MASK,
            priority: PriorityClass::BelowNormal,
            cpu_cap_percent: None,
            net_cap_bytes_per_sec: None,
            io_priority_low: true,
            memory_priority_low: true,
        }
    }
}

/// Developer-mode configuration. Stored as `devmode.toml`; also the payload of
/// `Request::SetDevMode`. Every field has a default, so a partial file or
/// request fills in the rest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DevModeConfig {
    /// Images whose whole process tree is confined (file names, lowercase
    /// compare).
    pub roots: Vec<String>,
    /// Images confined wherever they are, even outside any root's tree.
    pub extra_images: Vec<String>,
    /// Images never confined, treated exactly like system-critical ones:
    /// never selected, never walked through, and their descendants are not
    /// selected either (even by their own root or extra match). Defaults to
    /// streaming, recording, overlay and voice apps (OBS Studio and Discord
    /// are installed on the target PC): demoting a recorder during a game
    /// drops frames from the recording. An empty list means no exclusions.
    pub exclude_images: Vec<String>,
    pub limits: DevLimits,
    pub enabled: bool,
}

impl Default for DevModeConfig {
    fn default() -> Self {
        DevModeConfig {
            roots: vec!["code.exe".into(), "code - insiders.exe".into()],
            extra_images: [
                "node.exe",
                "git.exe",
                "cargo.exe",
                "rustc.exe",
                "rg.exe",
                "esbuild.exe",
                "tsc.exe",
            ]
            .into_iter()
            .map(String::from)
            .collect(),
            exclude_images: DEFAULT_EXCLUDE_IMAGES
                .iter()
                .map(|s| s.to_string())
                .collect(),
            limits: DevLimits::default(),
            enabled: false,
        }
    }
}

/// Default [`DevModeConfig::exclude_images`]: streaming, recording, overlay
/// and voice apps. Lowercase.
pub const DEFAULT_EXCLUDE_IMAGES: &[&str] = &[
    "obs64.exe",
    "obs32.exe",
    "obs-browser-page.exe",
    "streamlabs desktop.exe",
    "discord.exe",
    "spotify.exe",
    "steam.exe",
    "steamwebhelper.exe",
    "nvidia app.exe",
    "nvidia share.exe",
    "nvcontainer.exe",
    "nvsphelper64.exe",
    "radeonsoftware.exe",
    "amddvr.exe",
    "medal.exe",
];

/// Images that are never selected, even as descendants of a root: demoting the
/// shell, the audio engine, Defender or this program itself would hurt the
/// game or the machine. Lowercase.
pub const SYSTEM_CRITICAL_IMAGES: &[&str] = &[
    "explorer.exe",
    "dwm.exe",
    "csrss.exe",
    "winlogon.exe",
    "wininit.exe",
    "services.exe",
    "lsass.exe",
    "smss.exe",
    "svchost.exe",
    "audiodg.exe",
    "fontdrvhost.exe",
    "sihost.exe",
    "taskhostw.exe",
    "ctfmon.exe",
    "runtimebroker.exe",
    "shellexperiencehost.exe",
    "searchhost.exe",
    "startmenuexperiencehost.exe",
    "system",
    "registry",
    "memcompression",
    "msmpeng.exe",
    "nissrv.exe",
    "securityhealthservice.exe",
    "wudfhost.exe",
    "dllhost.exe",
    "p0und-agent.exe",
    "p0und-ui.exe",
    "p0und.exe",
];

/// Lowercased last path component, trimmed. Does not strip `.exe`.
fn lower_file_name(image_or_path: &str) -> String {
    image_or_path
        .trim()
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or_default()
        .trim()
        .to_lowercase()
}

/// True if `image` (bare name or path, any case; `.exe` optional) is on
/// [`SYSTEM_CRITICAL_IMAGES`].
pub fn is_system_critical(image: &str) -> bool {
    let name = lower_file_name(image);
    if name.is_empty() {
        return false;
    }
    SYSTEM_CRITICAL_IMAGES
        .iter()
        .any(|c| *c == name || c.strip_suffix(".exe") == Some(name.as_str()))
}

const MAX_IMAGE_ENTRIES: usize = 32;
const MAX_IMAGE_CHARS: usize = 64;
const FORBIDDEN_IMAGE_CHARS: &[char] = &['\\', '/', ':', '*', '?', '"', '<', '>', '|'];

/// Whether [`check_image`] refuses protected and critical names (it must
/// for images to confine; an exclusion may name anything).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Purpose {
    Confine,
    Exclude,
}

fn check_image(field: &str, v: &str, purpose: Purpose) -> Result<(), String> {
    let bad = |why: &str| Err(format!("{field} entry {v:?}: {why}"));
    if v.is_empty() {
        return bad("is empty");
    }
    if v.trim() != v {
        return bad("has leading or trailing whitespace");
    }
    if v.chars().count() > MAX_IMAGE_CHARS {
        return bad(&format!("is longer than {MAX_IMAGE_CHARS} characters"));
    }
    if v.chars().any(|c| c.is_control()) {
        return bad("contains a control character");
    }
    if v.contains(FORBIDDEN_IMAGE_CHARS) {
        return bad("must be a plain file name without path separators or any of : * ? \" < > |");
    }
    let lower = v.to_lowercase();
    match lower.strip_suffix(".exe") {
        Some(stem) if !stem.is_empty() => {}
        _ => return bad("must be an image name ending in .exe"),
    }
    if purpose == Purpose::Exclude {
        return Ok(());
    }
    if is_protected(v) {
        return bad("is a protected game or anti-cheat image");
    }
    if is_system_critical(v) {
        return bad("is a system-critical image");
    }
    Ok(())
}

/// Check a list of images to CONFINE (plain `.exe` file names; protected and
/// system-critical names refused; at most 32 entries). For the background-app
/// demotion list, which follows the same rules as dev mode's lists.
pub(crate) fn check_confine_images(field: &str, list: &[String]) -> Result<(), String> {
    check_images(field, list, Purpose::Confine)
}

fn check_images(field: &str, list: &[String], purpose: Purpose) -> Result<(), String> {
    if list.len() > MAX_IMAGE_ENTRIES {
        return Err(format!(
            "{field} has {} entries; at most {MAX_IMAGE_ENTRIES} allowed",
            list.len()
        ));
    }
    list.iter().try_for_each(|v| check_image(field, v, purpose))
}

/// The config file stores integers as signed 64-bit, so larger values could
/// not be saved.
const MAX_STORABLE: u64 = i64::MAX as u64;

impl DevModeConfig {
    /// Check every field; the error names the field and the offending value.
    pub fn validate(&self) -> Result<(), String> {
        let l = &self.limits;
        if l.affinity_mask == 0 {
            return Err("limits.affinity_mask is 0; at least one processor is needed".into());
        }
        if l.affinity_mask > MAX_STORABLE {
            return Err(format!(
                "limits.affinity_mask {:#x} is above {MAX_STORABLE:#x}",
                l.affinity_mask
            ));
        }
        if let Some(c) = l.cpu_cap_percent {
            if !(1..=100).contains(&c) {
                return Err(format!("limits.cpu_cap_percent {c} is outside 1..=100"));
            }
        }
        if let Some(n) = l.net_cap_bytes_per_sec {
            if n == 0 || n > MAX_STORABLE {
                return Err(format!(
                    "limits.net_cap_bytes_per_sec {n} is outside 1..={MAX_STORABLE}"
                ));
            }
        }
        check_images("roots", &self.roots, Purpose::Confine)?;
        check_images("extra_images", &self.extra_images, Purpose::Confine)?;
        check_images("exclude_images", &self.exclude_images, Purpose::Exclude)
    }

    /// Read `<dir>/devmode.toml`. A missing file is the default config;
    /// malformed or invalid content is an `InvalidData` error naming the file.
    pub fn load(dir: &Path) -> io::Result<DevModeConfig> {
        let path = dir.join("devmode.toml");
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(DevModeConfig::default()),
            Err(e) => return Err(e),
        };
        let invalid = |why: String| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: {why}", path.display()),
            )
        };
        let cfg: DevModeConfig = toml::from_str(&text).map_err(|e| invalid(e.to_string()))?;
        cfg.validate().map_err(invalid)?;
        Ok(cfg)
    }

    /// Write `<dir>/devmode.toml`, creating `dir` if needed. Validates first.
    ///
    /// Atomic like `Profile::save`: temp file in the same directory, synced,
    /// renamed over the target.
    pub fn save(&self, dir: &Path) -> io::Result<()> {
        let target = dir.join("devmode.toml");
        self.validate().map_err(|why| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: {why}", target.display()),
            )
        })?;
        let text = toml::to_string_pretty(self)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        std::fs::create_dir_all(dir)?;
        crate::safefile::write_atomic(&target, text.as_bytes())
    }
}

/// Pids of the processes to confine, sorted ascending, no duplicates.
///
/// Selected: every process whose image is in `cfg.roots`, every process
/// whose image is in `cfg.extra_images`, and all transitive descendants of
/// any selected process (a demoted process passes its settings on to the
/// children it creates, so those must be selected and journalled too).
///
/// Never selected, whatever matched: protected images ([`is_protected`]),
/// [`is_system_critical`] images, pids 0 and 4, `own_pid` and all its
/// ancestors (the agent may well have been started from a terminal inside
/// VS Code). The descendant walk does not pass through a protected, critical
/// or own-pid node, so a game launched from a VS Code terminal and everything
/// it spawned stay untouched, as does a shell started by "reveal in
/// Explorer". Ancestors of `own_pid` are only omitted themselves; their other
/// children are still walked. Anything with a protected ancestor (extras
/// and their descendants included) is dropped: it belongs to the game.
/// Critical ancestors do not count for that, since explorer.exe and
/// svchost.exe parent almost everything.
///
/// [`DevModeConfig::exclude_images`] are treated like critical images (never
/// selected, never walked through), and in addition everything below an
/// excluded process is dropped like everything below a protected one: a
/// recorder's helpers belong to the recorder.
///
/// `cfg.enabled` is ignored: whether to act is the controller's decision.
/// Cycles, self-parents, missing parents and ppids that point at later rows
/// are tolerated. Iterative, linear in the snapshot size.
pub fn select_dev_pids(procs: &[ProcInfo], cfg: &DevModeConfig, own_pid: u32) -> Vec<u32> {
    select_dev_pids_with(procs, cfg, own_pid, &[])
}

/// True if `image` itself matches `cfg.roots` or `cfg.extra_images` (file
/// name, case-insensitive), i.e. it would be selected by name rather than
/// only through its ancestry.
pub fn is_dev_image(cfg: &DevModeConfig, image: &str) -> bool {
    let name = lower_file_name(image);
    !name.is_empty()
        && cfg
            .roots
            .iter()
            .chain(&cfg.extra_images)
            .any(|r| lower_file_name(r) == name)
}

/// [`select_dev_pids`], with the descendant walk also seeded from the
/// children of each pid in `extra_seed_parents`. The controller passes two
/// kinds of seed: every currently CONFINED pid (an orphan confined earlier
/// may no longer be reachable from any root, yet its children inherit its
/// demotion) and every exited confined pid whose link dangles (its
/// children inherited the demotion but hang off a dead parent). Exactly the
/// same filters apply to those children and their descendants (blocked:
/// protected, critical, excluded, pids 0/4, own pid; tainted; own chain). A
/// seed is never returned because it is a seed; it is returned only if it
/// is selected in its own right.
pub fn select_dev_pids_with(
    procs: &[ProcInfo],
    cfg: &DevModeConfig,
    own_pid: u32,
    extra_seed_parents: &[u32],
) -> Vec<u32> {
    let roots: HashSet<String> = cfg.roots.iter().map(|s| lower_file_name(s)).collect();
    let excluded: HashSet<String> = cfg
        .exclude_images
        .iter()
        .map(|s| lower_file_name(s))
        .collect();
    let is_excluded = |image: &str| excluded.contains(&lower_file_name(image));
    let extras: HashSet<String> = cfg
        .extra_images
        .iter()
        .map(|s| lower_file_name(s))
        .collect();

    // Rows by pid (first wins) and children by parent pid, as row indices.
    let mut by_pid: HashMap<u32, usize> = HashMap::with_capacity(procs.len());
    let mut children: HashMap<u32, Vec<usize>> = HashMap::new();
    for (i, pr) in procs.iter().enumerate() {
        by_pid.entry(pr.pid).or_insert(i);
        children.entry(pr.ppid).or_default().push(i);
    }

    // own_pid and its ancestors, cycle-safe. These are never selected.
    let mut own_chain: HashSet<u32> = HashSet::new();
    let mut cur = own_pid;
    while own_chain.insert(cur) {
        match by_pid.get(&cur) {
            Some(&i) => cur = procs[i].ppid,
            None => break,
        }
    }

    // Rows the walk must not select or pass through.
    let blocked: Vec<bool> = procs
        .iter()
        .map(|pr| {
            pr.pid == 0
                || pr.pid == 4
                || pr.pid == own_pid
                || is_protected(&pr.image)
                || is_system_critical(&pr.image)
                || is_excluded(&pr.image)
        })
        .collect();

    // Everything below a protected image belongs to that game, and
    // everything below an excluded one to that app.
    let mut tainted = vec![false; procs.len()];
    let mut stack: Vec<usize> = (0..procs.len())
        .filter(|&i| is_protected(&procs[i].image) || is_excluded(&procs[i].image))
        .collect();
    while let Some(i) = stack.pop() {
        for &c in children.get(&procs[i].pid).into_iter().flatten() {
            if !tainted[c] {
                tainted[c] = true;
                stack.push(c);
            }
        }
    }

    // Roots and everything below them; `visited` doubles as "selected".
    let mut visited = vec![false; procs.len()];
    let mut stack: Vec<usize> = (0..procs.len())
        .filter(|&i| !blocked[i] && roots.contains(&lower_file_name(&procs[i].image)))
        .collect();
    while let Some(i) = stack.pop() {
        if visited[i] {
            continue;
        }
        visited[i] = true;
        for &c in children.get(&procs[i].pid).into_iter().flatten() {
            if !blocked[c] && !visited[c] {
                stack.push(c);
            }
        }
    }

    // Extra images wherever they are, and then everything below any
    // selected process: a demoted process passes its settings on to the
    // children it creates, so they must be journalled too.
    let mut stack: Vec<usize> = Vec::new();
    for (i, pr) in procs.iter().enumerate() {
        if !blocked[i] && extras.contains(&lower_file_name(&pr.image)) {
            visited[i] = true;
        }
        if visited[i] {
            stack.push(i);
        }
    }
    // Children of confined processes and of exited confined ones.
    for pp in extra_seed_parents {
        for &c in children.get(pp).into_iter().flatten() {
            if !blocked[c] && !visited[c] {
                visited[c] = true;
                stack.push(c);
            }
        }
    }
    while let Some(i) = stack.pop() {
        for &c in children.get(&procs[i].pid).into_iter().flatten() {
            if !blocked[c] && !visited[c] {
                visited[c] = true;
                stack.push(c);
            }
        }
    }

    let mut picked: Vec<u32> = (0..procs.len())
        .filter(|&i| visited[i] && !tainted[i] && !own_chain.contains(&procs[i].pid))
        .map(|i| procs[i].pid)
        .collect();
    picked.sort_unstable();
    picked.dedup();
    picked
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Instant;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> TempDir {
            static N: AtomicU32 = AtomicU32::new(0);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let p = std::env::temp_dir().join(format!(
                "p0und-devmode-ut-{}-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::SeqCst),
                nanos
            ));
            std::fs::create_dir_all(&p).unwrap();
            TempDir(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn p(pid: u32, ppid: u32, image: &str) -> ProcInfo {
        ProcInfo {
            pid,
            ppid,
            image: image.to_string(),
        }
    }

    const OWN: u32 = 9000;

    fn sel(procs: &[ProcInfo]) -> Vec<u32> {
        select_dev_pids(procs, &DevModeConfig::default(), OWN)
    }

    fn cfg_with(roots: &[&str], extras: &[&str]) -> DevModeConfig {
        DevModeConfig {
            roots: roots.iter().map(|s| s.to_string()).collect(),
            extra_images: extras.iter().map(|s| s.to_string()).collect(),
            ..DevModeConfig::default()
        }
    }

    // ---- defaults and serde ----

    #[test]
    fn defaults_match_the_brief() {
        let c = DevModeConfig::default();
        assert_eq!(c.roots, ["code.exe", "code - insiders.exe"]);
        assert_eq!(
            c.extra_images,
            [
                "node.exe",
                "git.exe",
                "cargo.exe",
                "rustc.exe",
                "rg.exe",
                "esbuild.exe",
                "tsc.exe"
            ]
        );
        assert!(!c.enabled);
        assert_eq!(
            c.exclude_images,
            [
                "obs64.exe",
                "obs32.exe",
                "obs-browser-page.exe",
                "streamlabs desktop.exe",
                "discord.exe",
                "spotify.exe",
                "steam.exe",
                "steamwebhelper.exe",
                "nvidia app.exe",
                "nvidia share.exe",
                "nvcontainer.exe",
                "nvsphelper64.exe",
                "radeonsoftware.exe",
                "amddvr.exe",
                "medal.exe"
            ]
        );
        assert!(c.exclude_images.iter().all(|s| *s == s.to_lowercase()));
        assert_eq!(c.limits.affinity_mask, 0xF000);
        assert_eq!(c.limits.priority, PriorityClass::BelowNormal);
        assert_eq!(c.limits.cpu_cap_percent, None);
        assert_eq!(c.limits.net_cap_bytes_per_sec, None);
        assert!(c.limits.io_priority_low);
        assert!(c.limits.memory_priority_low);
        assert_eq!(PriorityClass::default(), PriorityClass::BelowNormal);
        assert_eq!(c.validate(), Ok(()));
    }

    #[test]
    fn partial_toml_fills_defaults() {
        let c: DevModeConfig = toml::from_str("enabled = true").unwrap();
        assert_eq!(
            c,
            DevModeConfig {
                enabled: true,
                ..DevModeConfig::default()
            }
        );
        let c: DevModeConfig = toml::from_str("[limits]\ncpu_cap_percent = 30").unwrap();
        assert_eq!(c.limits.cpu_cap_percent, Some(30));
        assert_eq!(c.limits.affinity_mask, 0xF000);
        assert!(c.limits.io_priority_low);
        let c: DevModeConfig = toml::from_str("").unwrap();
        assert_eq!(c, DevModeConfig::default());
    }

    #[test]
    fn partial_json_fills_defaults_and_priority_is_lowercase() {
        let c: DevModeConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(c, DevModeConfig::default());
        let c: DevModeConfig =
            serde_json::from_str(r#"{"limits":{"priority":"idle"},"roots":[]}"#).unwrap();
        assert_eq!(c.limits.priority, PriorityClass::Idle);
        assert!(c.roots.is_empty());
        assert_eq!(c.limits.affinity_mask, 0xF000);
        assert_eq!(
            serde_json::to_string(&PriorityClass::BelowNormal).unwrap(),
            "\"belownormal\""
        );
    }

    // ---- validation ----

    fn limits(f: impl FnOnce(&mut DevLimits)) -> DevModeConfig {
        let mut c = DevModeConfig::default();
        f(&mut c.limits);
        c
    }

    #[test]
    fn validate_limits() {
        assert!(limits(|l| l.affinity_mask = 1).validate().is_ok());
        assert!(limits(|l| l.affinity_mask = i64::MAX as u64)
            .validate()
            .is_ok());
        let e = limits(|l| l.affinity_mask = 0).validate().unwrap_err();
        assert!(e.contains("affinity_mask"), "{e}");
        let e = limits(|l| l.affinity_mask = u64::MAX)
            .validate()
            .unwrap_err();
        assert!(e.contains("affinity_mask"), "{e}");

        for ok in [1u8, 50, 100] {
            assert!(limits(|l| l.cpu_cap_percent = Some(ok)).validate().is_ok());
        }
        for bad in [0u8, 101, 255] {
            let e = limits(|l| l.cpu_cap_percent = Some(bad))
                .validate()
                .unwrap_err();
            assert!(
                e.contains("cpu_cap_percent") && e.contains(&bad.to_string()),
                "{e}"
            );
        }

        assert!(limits(|l| l.net_cap_bytes_per_sec = Some(1))
            .validate()
            .is_ok());
        assert!(limits(|l| l.net_cap_bytes_per_sec = Some(i64::MAX as u64))
            .validate()
            .is_ok());
        for bad in [0u64, u64::MAX] {
            let e = limits(|l| l.net_cap_bytes_per_sec = Some(bad))
                .validate()
                .unwrap_err();
            assert!(e.contains("net_cap_bytes_per_sec"), "{e}");
        }
    }

    #[test]
    fn validate_accepts_ordinary_image_names() {
        let c = cfg_with(
            &[
                "Code.exe",
                "code - insiders.exe",
                "Cursor.EXE",
                "my_tool-2.exe",
            ],
            &[
                "node.exe",
                "WSL.exe",
                "a.exe",
                &format!("{}.exe", "x".repeat(60)),
            ],
        );
        assert_eq!(c.validate(), Ok(()));
        assert_eq!(cfg_with(&[], &[]).validate(), Ok(()));
    }

    #[test]
    fn validate_rejects_bad_image_names() {
        let too_long = format!("{}.exe", "x".repeat(61));
        let bad: Vec<&str> = vec![
            "",
            " ",
            " code.exe",
            "code.exe ",
            "code",
            "code.exe.txt",
            "code.com",
            ".exe",
            r"C:\Program Files\Microsoft VS Code\Code.exe",
            "dir/code.exe",
            r"dir\code.exe",
            "..\\code.exe",
            "c:code.exe",
            "co*de.exe",
            "co?de.exe",
            "co\"de.exe",
            "co<de.exe",
            "co>de.exe",
            "co|de.exe",
            "co\tde.exe",
            "co\nde.exe",
            "co\0de.exe",
            &too_long,
        ];
        for b in bad {
            for field in ["roots", "extra_images"] {
                let c = if field == "roots" {
                    cfg_with(&[b], &[])
                } else {
                    cfg_with(&[], &[b])
                };
                let e = c.validate().unwrap_err();
                assert!(e.contains(field), "{b:?}: {e}");
                assert!(e.contains(&format!("{b:?}")), "{b:?}: {e}");
            }
        }
    }

    #[test]
    fn validate_rejects_protected_and_critical_images() {
        for b in [
            "vgc.exe",
            "VGTRAY.EXE",
            "FortniteClient-Win64-Shipping.exe",
            "VALORANT-Win64-Shipping.exe",
            "EasyAntiCheat_EOS.exe",
            "BEService.exe",
            "RiotClientServices.exe",
            "EpicGamesLauncher.exe",
        ] {
            let e = cfg_with(&[b], &[]).validate().unwrap_err();
            assert!(e.contains("protected"), "{b}: {e}");
            let e = cfg_with(&[], &[b]).validate().unwrap_err();
            assert!(e.contains("protected"), "{b}: {e}");
        }
        for b in [
            "explorer.exe",
            "Explorer.EXE",
            "dwm.exe",
            "svchost.exe",
            "lsass.exe",
            "MsMpEng.exe",
            "p0und-agent.exe",
            "p0und-ui.exe",
            "p0und.exe",
        ] {
            let e = cfg_with(&[b], &[]).validate().unwrap_err();
            assert!(e.contains("system-critical"), "{b}: {e}");
            let e = cfg_with(&[], &[b]).validate().unwrap_err();
            assert!(e.contains("system-critical"), "{b}: {e}");
        }
    }

    #[test]
    fn validate_entry_count_limit() {
        let names = |n: usize| -> Vec<String> { (0..n).map(|i| format!("tool{i}.exe")).collect() };
        let mut c = DevModeConfig {
            roots: names(32),
            extra_images: names(32),
            ..DevModeConfig::default()
        };
        assert_eq!(c.validate(), Ok(()));
        c.roots = names(33);
        let e = c.validate().unwrap_err();
        assert!(e.contains("roots") && e.contains("33"), "{e}");
        c.roots = names(1);
        c.extra_images = names(33);
        let e = c.validate().unwrap_err();
        assert!(e.contains("extra_images") && e.contains("33"), "{e}");
    }

    #[test]
    fn system_critical_list_and_matching() {
        assert!(SYSTEM_CRITICAL_IMAGES
            .iter()
            .all(|s| *s == s.to_lowercase()));
        assert_eq!(SYSTEM_CRITICAL_IMAGES.len(), 29);
        for n in [
            "explorer.exe",
            "EXPLORER.EXE",
            r"C:\Windows\explorer.exe",
            "System",
            "Registry",
            "MemCompression",
            "svchost",
            "P0und-Agent.exe",
            "  dwm.exe ",
        ] {
            assert!(is_system_critical(n), "{n:?}");
        }
        for n in [
            "code.exe",
            "node.exe",
            "",
            "  ",
            "explorer.exe.bak",
            "myexplorer.exe",
            r"C:\explorer.exe\x.exe",
        ] {
            assert!(!is_system_critical(n), "{n:?}");
        }
    }

    // ---- load / save ----

    #[test]
    fn load_missing_file_is_default() {
        let d = TempDir::new();
        assert_eq!(
            DevModeConfig::load(d.path()).unwrap(),
            DevModeConfig::default()
        );
        // Missing directory too.
        assert_eq!(
            DevModeConfig::load(&d.path().join("nope")).unwrap(),
            DevModeConfig::default()
        );
    }

    #[test]
    fn load_partial_file_fills_defaults() {
        let d = TempDir::new();
        std::fs::write(
            d.path().join("devmode.toml"),
            "enabled = true\nroots = [\"cursor.exe\"]\n[limits]\npriority = \"idle\"\n",
        )
        .unwrap();
        let c = DevModeConfig::load(d.path()).unwrap();
        assert!(c.enabled);
        assert_eq!(c.roots, ["cursor.exe"]);
        assert_eq!(c.limits.priority, PriorityClass::Idle);
        assert_eq!(c.limits.affinity_mask, 0xF000);
        assert_eq!(c.extra_images, DevModeConfig::default().extra_images);
    }

    #[test]
    fn save_load_round_trip() {
        let d = TempDir::new();
        let sub = d.path().join("nested").join("dir");
        let c = DevModeConfig {
            roots: vec!["cursor.exe".into(), "Code.exe".into()],
            extra_images: vec![],
            exclude_images: vec!["obs64.exe".into(), "vgc.exe".into()],
            limits: DevLimits {
                affinity_mask: 0x00F0,
                priority: PriorityClass::Idle,
                cpu_cap_percent: Some(25),
                net_cap_bytes_per_sec: Some(1_000_000),
                io_priority_low: false,
                memory_priority_low: false,
            },
            enabled: true,
        };
        c.save(&sub).unwrap();
        assert_eq!(DevModeConfig::load(&sub).unwrap(), c);

        let def = DevModeConfig::default();
        def.save(&sub).unwrap();
        assert_eq!(DevModeConfig::load(&sub).unwrap(), def);

        let max = limits(|l| {
            l.affinity_mask = i64::MAX as u64;
            l.net_cap_bytes_per_sec = Some(i64::MAX as u64);
        });
        max.save(&sub).unwrap();
        assert_eq!(DevModeConfig::load(&sub).unwrap(), max);
    }

    #[test]
    fn load_rejects_malformed_and_invalid_files_naming_the_file() {
        let d = TempDir::new();
        let path = d.path().join("devmode.toml");
        for (text, needle) in [
            ("this is [not toml", ""),
            ("enabled = \"yes\"", "enabled"),
            ("[limits]\npriority = \"high\"", "priority"),
            ("[limits]\naffinity_mask = -1", "affinity_mask"),
            ("[limits]\naffinity_mask = 0", "affinity_mask"),
            ("[limits]\ncpu_cap_percent = 101", "cpu_cap_percent"),
            ("[limits]\ncpu_cap_percent = 300", ""),
            (
                "[limits]\nnet_cap_bytes_per_sec = 0",
                "net_cap_bytes_per_sec",
            ),
            ("roots = [\"C:\\\\x\\\\code.exe\"]", "roots"),
            ("extra_images = [\"vgc.exe\"]", "extra_images"),
            ("roots = [\"explorer.exe\"]", "roots"),
        ] {
            std::fs::write(&path, text).unwrap();
            let e = DevModeConfig::load(d.path()).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{text}");
            let msg = e.to_string();
            assert!(msg.contains("devmode.toml"), "{text}: {msg}");
            assert!(msg.contains(needle), "{text}: {msg}");
        }
    }

    #[test]
    fn save_refuses_invalid_config_and_writes_nothing() {
        let d = TempDir::new();
        let sub = d.path().join("cfg");
        let bad = limits(|l| l.affinity_mask = 0);
        let e = bad.save(&sub).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        assert!(e.to_string().contains("affinity_mask"), "{e}");
        assert!(!sub.join("devmode.toml").exists());

        // An existing good file survives a refused save.
        let good = DevModeConfig::default();
        good.save(&sub).unwrap();
        assert!(bad.save(&sub).is_err());
        assert_eq!(DevModeConfig::load(&sub).unwrap(), good);
    }

    #[test]
    fn save_is_atomic_leaves_no_temp_and_overwrites() {
        let d = TempDir::new();
        let mut c = DevModeConfig::default();
        c.save(d.path()).unwrap();
        c.enabled = true;
        c.save(d.path()).unwrap();
        assert!(DevModeConfig::load(d.path()).unwrap().enabled);
        let names: Vec<String> = std::fs::read_dir(d.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["devmode.toml"]);
    }

    // ---- exclusions (Task 19 fix round 2) ----

    #[test]
    fn excluded_image_launched_from_vs_code_is_not_selected_nor_its_children() {
        let procs = [
            p(100, 1, "Code.exe"),
            p(101, 100, "powershell.exe"),
            p(102, 101, "obs64.exe"),
            p(103, 102, "obs-ffmpeg-mux.exe"),
            p(104, 102, "node.exe"), // an extra, but below an excluded app
            p(105, 101, "Discord.exe"),
            p(106, 101, "git.exe"),
        ];
        assert_eq!(sel(&procs), [100, 101, 106]);
        // An empty list means no exclusions.
        let cfg = DevModeConfig {
            exclude_images: vec![],
            ..DevModeConfig::default()
        };
        assert_eq!(
            select_dev_pids(&procs, &cfg, OWN),
            [100, 101, 102, 103, 104, 105, 106]
        );
    }

    #[test]
    fn excluded_image_is_never_a_root_or_extra() {
        let procs = [p(10, 1, "obs64.exe"), p(11, 10, "child.exe")];
        let cfg = DevModeConfig {
            roots: vec!["obs64.exe".into()],
            extra_images: vec!["obs64.exe".into()],
            exclude_images: vec!["OBS64.EXE".into()],
            ..DevModeConfig::default()
        };
        assert_eq!(select_dev_pids(&procs, &cfg, OWN), Vec::<u32>::new());
    }

    #[test]
    fn validate_exclude_images() {
        // Any plain .exe name, protected and critical ones included.
        let mut c = DevModeConfig {
            exclude_images: vec!["vgc.exe".into(), "explorer.exe".into(), "My App.exe".into()],
            ..DevModeConfig::default()
        };
        assert_eq!(c.validate(), Ok(()));
        c.exclude_images = vec![];
        assert_eq!(c.validate(), Ok(()));
        for bad in ["", "obs64", r"C:\obs\obs64.exe", "a/b.exe", "x.exe "] {
            c.exclude_images = vec![bad.to_string()];
            let e = c.validate().unwrap_err();
            assert!(e.contains("exclude_images"), "{bad:?}: {e}");
        }
        c.exclude_images = (0..33).map(|i| format!("app{i}.exe")).collect();
        let e = c.validate().unwrap_err();
        assert!(e.contains("exclude_images") && e.contains("33"), "{e}");
    }

    #[test]
    fn exclude_images_round_trip_and_partial_files_keep_the_default() {
        let c: DevModeConfig = toml::from_str("enabled = true").unwrap();
        assert_eq!(c.exclude_images, DevModeConfig::default().exclude_images);
        let c: DevModeConfig = toml::from_str("exclude_images = []").unwrap();
        assert!(c.exclude_images.is_empty());
        let json = serde_json::to_string(&DevModeConfig::default()).unwrap();
        let back: DevModeConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(back, DevModeConfig::default());
    }

    // ---- orphan parents (Task 19 fix round 2) ----

    #[test]
    fn orphan_parents_seed_their_children_with_the_same_filters() {
        let procs = [
            p(201, 200, "worker.exe"),
            p(202, 201, "grandchild.exe"),
            p(203, 200, "explorer.exe"),
            p(204, 203, "under-critical.exe"),
            p(205, 200, "vgc.exe"),
            p(206, 205, "under-protected.exe"),
            p(207, 200, "obs64.exe"),
            p(208, 200, "FortniteClient-Win64-Shipping.exe"),
            p(209, 208, "node.exe"),
            p(OWN, 200, "agent.exe"),
            p(OWN + 1, OWN, "agent-child.exe"),
            p(300, 299, "unrelated.exe"),
        ];
        let cfg = cfg_with(&[], &[]);
        assert_eq!(select_dev_pids(&procs, &cfg, OWN), Vec::<u32>::new());
        assert_eq!(select_dev_pids_with(&procs, &cfg, OWN, &[200]), [201, 202]);
        // An orphan parent that is a live row is still only a seed: the
        // parent itself is never returned.
        let mut live = procs.to_vec();
        live.push(p(200, 1, "notepad.exe"));
        assert_eq!(select_dev_pids_with(&live, &cfg, OWN, &[200]), [201, 202]);
        assert_eq!(
            select_dev_pids_with(&procs, &cfg, OWN, &[]),
            Vec::<u32>::new()
        );
    }

    #[test]
    fn live_seed_parents_are_never_returned_and_filters_apply_to_their_children() {
        // 500 is a live, otherwise unselected process passed as a seed (a
        // confined orphan in the controller).
        let procs = [
            p(500, 1, "worker.exe"),
            p(501, 500, "child.exe"),
            p(502, 500, "explorer.exe"),
            p(503, 500, "vgc.exe"),
            p(504, 500, "obs64.exe"),
            p(505, 503, "under-protected.exe"),
            p(506, 504, "under-excluded.exe"),
            p(507, 502, "under-critical.exe"),
            p(OWN, 500, "agent.exe"),
        ];
        let cfg = cfg_with(&[], &[]);
        assert_eq!(select_dev_pids_with(&procs, &cfg, OWN, &[500]), [501]);
        assert_eq!(
            select_dev_pids_with(&procs, &cfg, OWN, &[500, 500, 999]),
            [501]
        );
    }

    #[test]
    fn is_dev_image_matches_roots_and_extras_only() {
        let cfg = DevModeConfig::default();
        assert!(is_dev_image(&cfg, "Code.exe"));
        assert!(is_dev_image(&cfg, r"C:\x\NODE.EXE"));
        assert!(!is_dev_image(&cfg, "worker.exe"));
        assert!(!is_dev_image(&cfg, ""));
    }

    // ---- process selection ----

    #[test]
    fn nested_descendants_are_selected() {
        let procs = [
            p(1, 0, "System Idle"),
            p(100, 1, "Code.exe"),
            p(101, 100, "Code.exe"),
            p(102, 101, "powershell.exe"),
            p(103, 102, "claude.exe"),
            p(104, 103, "bash.exe"),
            p(105, 104, "python.exe"),
            p(200, 1, "notepad.exe"),
            p(201, 200, "calc.exe"),
        ];
        assert_eq!(sel(&procs), [100, 101, 102, 103, 104, 105]);
    }

    #[test]
    fn protected_child_of_code_is_excluded_with_its_own_children() {
        let procs = [
            p(100, 1, "Code.exe"),
            p(101, 100, "powershell.exe"),
            p(102, 101, "FortniteClient-Win64-Shipping.exe"),
            p(103, 102, "helper.exe"),
            p(104, 103, "grandchild.exe"),
            p(105, 101, "vgc.exe"),
            p(106, 105, "node.exe"),
            p(107, 101, "node.exe"),
        ];
        // 106 is a node.exe (an extra image) under the protected vgc.exe.
        assert_eq!(sel(&procs), [100, 101, 107]);
    }

    #[test]
    fn protected_names_are_never_selected_even_as_extras_or_roots() {
        let procs = [
            p(10, 1, "vgc.exe"),
            p(11, 1, "RiotClientServices.exe"),
            p(12, 1, "node.exe"),
        ];
        let cfg = cfg_with(&["vgc.exe", "riotclientservices.exe"], &["VGC.EXE"]);
        // Not valid config, but the selector must hold the line regardless.
        assert!(cfg.validate().is_err());
        assert_eq!(select_dev_pids(&procs, &cfg, OWN), Vec::<u32>::new());
    }

    #[test]
    fn explorer_child_of_code_is_excluded_with_its_subtree() {
        let procs = [
            p(100, 1, "Code.exe"),
            p(101, 100, "explorer.exe"),
            p(102, 101, "notepad.exe"),
            p(103, 102, "helper.exe"),
            p(104, 100, "svchost.exe"),
            p(105, 100, "git.exe"),
        ];
        assert_eq!(sel(&procs), [100, 105]);
    }

    #[test]
    fn critical_images_are_not_selected_as_roots_or_extras() {
        let procs = [
            p(10, 1, "dwm.exe"),
            p(11, 1, "p0und-agent.exe"),
            p(12, 1, "node.exe"),
        ];
        let cfg = cfg_with(&["dwm.exe"], &["p0und-agent.exe", "node.exe"]);
        assert_eq!(select_dev_pids(&procs, &cfg, OWN), [12]);
    }

    #[test]
    fn extra_images_match_without_any_root() {
        let procs = [
            p(10, 1, "node.exe"),
            p(11, 2, "Git.exe"),
            p(12, 3, "notepad.exe"),
            p(13, 10, "child_of_node.exe"),
        ];
        // Extras match by name; since Task 19 fix round 1 their descendants
        // are pulled in too (they inherit the demotion).
        assert_eq!(sel(&procs), [10, 11, 13]);
    }

    #[test]
    fn descendants_of_extras_are_selected() {
        let procs = [
            p(10, 1, "explorer.exe"),
            p(20, 10, "node.exe"),
            p(21, 20, "esbuild.exe"),
            p(22, 21, "esbuild-worker.exe"),
            p(30, 10, "notepad.exe"),
        ];
        let cfg = cfg_with(&[], &["node.exe"]);
        assert_eq!(select_dev_pids(&procs, &cfg, OWN), [20, 21, 22]);
    }

    #[test]
    fn extra_under_a_protected_game_is_excluded_with_its_children() {
        let procs = [
            p(10, 1, "FortniteClient-Win64-Shipping.exe"),
            p(11, 10, "node.exe"),
            p(12, 11, "child.exe"),
            p(13, 12, "grandchild.exe"),
        ];
        assert_eq!(sel(&procs), Vec::<u32>::new());
    }

    #[test]
    fn critical_node_blocks_traversal_below_an_extra() {
        let procs = [
            p(20, 1, "node.exe"),
            p(21, 20, "conhost-helper.exe"),
            p(22, 20, "explorer.exe"),
            p(23, 22, "notepad.exe"),
            p(24, 20, "vgc.exe"),
            p(25, 24, "helper.exe"),
            p(26, 20, "worker.exe"),
            p(OWN, 20, "agent.exe"),
            p(OWN + 1, OWN, "agent-child.exe"),
        ];
        let cfg = cfg_with(&[], &["node.exe"]);
        // 20 is an ancestor of the agent, so it is omitted itself; its other
        // children are still walked, but not through explorer, vgc or the
        // agent.
        assert_eq!(select_dev_pids(&procs, &cfg, OWN), [21, 26]);
    }

    #[test]
    fn extra_under_critical_parent_is_still_selected() {
        // Terminal started from the shell: explorer -> wt -> pwsh -> node.
        let procs = [
            p(11, 0, "explorer.exe"),
            p(12, 11, "WindowsTerminal.exe"),
            p(13, 12, "pwsh.exe"),
            p(14, 13, "node.exe"),
            p(15, 11, "node.exe"),
        ];
        assert_eq!(sel(&procs), [14, 15]);
    }

    #[test]
    fn empty_roots_selects_only_extra_images() {
        let procs = [
            p(100, 1, "Code.exe"),
            p(101, 100, "helper.exe"),
            p(102, 100, "node.exe"),
            p(103, 1, "rg.exe"),
        ];
        let cfg = cfg_with(&[], &["node.exe", "rg.exe"]);
        assert_eq!(select_dev_pids(&procs, &cfg, OWN), [102, 103]);
        let none = cfg_with(&[], &[]);
        assert_eq!(select_dev_pids(&procs, &none, OWN), Vec::<u32>::new());
    }

    #[test]
    fn empty_snapshot_selects_nothing() {
        assert_eq!(sel(&[]), Vec::<u32>::new());
    }

    #[test]
    fn cycles_and_self_parents_terminate() {
        let procs = [
            p(100, 101, "Code.exe"),
            p(101, 100, "a.exe"),
            p(102, 102, "Code.exe"),
            p(103, 104, "x.exe"),
            p(104, 103, "y.exe"),
            p(105, 105, "node.exe"),
            p(106, 107, "Code.exe"),
            p(107, 106, "Code.exe"),
        ];
        assert_eq!(sel(&procs), [100, 101, 102, 105, 106, 107]);
    }

    #[test]
    fn missing_parent_is_tolerated() {
        let procs = [
            p(100, 99999, "Code.exe"),
            p(101, 100, "child.exe"),
            p(102, 77777, "orphan.exe"),
        ];
        assert_eq!(sel(&procs), [100, 101]);
    }

    #[test]
    fn child_listed_before_its_parent_is_found() {
        // ppid points at a later row (snapshot order is arbitrary).
        let procs = [
            p(300, 200, "deep.exe"),
            p(200, 100, "mid.exe"),
            p(100, 1, "code.exe"),
        ];
        assert_eq!(sel(&procs), [100, 200, 300]);
    }

    #[test]
    fn own_pid_and_ancestors_are_excluded() {
        // Agent started from a terminal inside VS Code.
        let procs = [
            p(100, 1, "Code.exe"),
            p(101, 100, "Code.exe"),
            p(102, 101, "powershell.exe"),
            p(OWN, 102, "agent-test.exe"),
            p(OWN + 1, OWN, "worker.exe"),
            p(103, 101, "node.exe"),
            p(104, 102, "git.exe"),
        ];
        // Ancestors (100, 101, 102) and the agent (OWN) and its child are out;
        // siblings of the chain are still confined.
        assert_eq!(sel(&procs), [103, 104]);
    }

    #[test]
    fn own_pid_missing_from_snapshot_is_still_excluded() {
        let procs = [p(OWN, 1, "node.exe"), p(5, 1, "node.exe")];
        assert_eq!(sel(&procs), [5]);
    }

    #[test]
    fn own_ancestor_cycle_terminates() {
        let procs = [
            p(OWN, 100, "node.exe"),
            p(100, OWN, "Code.exe"),
            p(101, 100, "node.exe"),
        ];
        assert_eq!(sel(&procs), [101]);
    }

    #[test]
    fn pids_0_and_4_are_never_selected() {
        let procs = [
            p(0, 0, "node.exe"),
            p(4, 0, "Code.exe"),
            p(5, 4, "node.exe"),
            p(6, 0, "node.exe"),
        ];
        // 5 hangs under the blocked pid 4, so the root walk never reaches it,
        // but it matches the extra image by name.
        assert_eq!(sel(&procs), [5, 6]);
    }

    #[test]
    fn duplicates_removed_and_result_sorted() {
        let procs = [
            p(300, 100, "node.exe"), // root descendant AND extra image
            p(100, 1, "Code.exe"),
            p(100, 1, "Code.exe"), // duplicate row
            p(200, 100, "node.exe"),
            p(250, 1, "node.exe"),
        ];
        assert_eq!(sel(&procs), [100, 200, 250, 300]);
    }

    #[test]
    fn matching_is_case_insensitive() {
        let procs = [
            p(11, 0, "CODE.EXE"),
            p(12, 11, "helper.exe"),
            p(13, 99, "Node.exe"),
            p(14, 99, "CODE - INSIDERS.exe"),
        ];
        assert_eq!(sel(&procs), [11, 12, 13, 14]);
        let cfg = cfg_with(&["Code.EXE"], &["NODE.EXE"]);
        assert_eq!(select_dev_pids(&procs, &cfg, OWN), [11, 12, 13]);
    }

    #[test]
    fn root_that_is_itself_protected_is_skipped() {
        let procs = [
            p(10, 1, "vgc.exe"),
            p(11, 10, "child.exe"),
            p(12, 1, "Code.exe"),
        ];
        let cfg = cfg_with(&["vgc.exe", "code.exe"], &[]);
        assert_eq!(select_dev_pids(&procs, &cfg, OWN), [12]);
    }

    #[test]
    fn disabled_config_still_computes() {
        let procs = [p(100, 1, "Code.exe")];
        let cfg = DevModeConfig::default();
        assert!(!cfg.enabled);
        assert_eq!(select_dev_pids(&procs, &cfg, OWN), [100]);
    }

    #[test]
    fn large_tree_is_fast_and_deep_chain_does_not_overflow() {
        // 5,000 processes: a root, wide fan-out, and a long chain.
        let mut procs = vec![p(10, 1, "Code.exe")];
        for i in 0..2_500u32 {
            procs.push(p(100 + i, 10, "worker.exe"));
        }
        let mut parent = 10;
        for i in 0..2_499u32 {
            let pid = 10_000 + i;
            procs.push(p(pid, parent, "chain.exe"));
            parent = pid;
        }
        assert_eq!(procs.len(), 5_000);
        // Fastest of a few runs: this guards against a slow algorithm, not
        // against a busy PC, and one stalled run says nothing about the
        // algorithm.
        let mut fastest = None;
        for _ in 0..5 {
            let t = Instant::now();
            let got = sel(&procs);
            let took = t.elapsed();
            assert_eq!(got.len(), 5_000);
            assert!(got.windows(2).all(|w| w[0] < w[1]));
            fastest = Some(fastest.map_or(took, |f: std::time::Duration| f.min(took)));
        }
        let fastest = fastest.expect("ran at least once");
        assert!(fastest.as_millis() < 200, "{fastest:?}");
    }
}
