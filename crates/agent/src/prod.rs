//! Production wiring: the real Windows hosts behind the agent's traits.
//!
//! | Part | Windows implementation |
//! |------|------------------------|
//! | dev mode host, demotion host | `WinDevHost` (two instances; warnings go to the log) |
//! | stretch host | [`WinStretchHost`]: `display::primary_device`, `registry_mode`, `list_modes`, NVAPI scaling probe through `WinSystem`, game running by process NAME in a snapshot, config path from `gamepaths` |
//! | vibrance | [`LazyVibrance`] over `WinVibranceDevice` on the primary display (NVAPI is loaded on first use, not at start-up); the foreground watcher feeds [`Event::Foreground`](crate::Event) |
//! | power schemes | `powercfg /list` (fixed arguments), parsed by [`parse_powercfg_list`](crate::parse_powercfg_list) |
//! | pointer refresh | `p0und_win::hostparts::notify_mouse_changed` (`SPI_SETMOUSE`) |
//! | driver backup | `nvdrsstate::backup_session_reset` |
//! | elevation | `p0und_win::elevation::is_elevated` |
//! | hardware, adapter GUID, active scheme | detected ONCE on a worker thread ([`start_background`]) and delivered as [`Event::Machine`](crate::Event); the loop never waits for it |
//! | verdicts | `VerdictStore` in `<local>\results` |
//!
//! The foreground watcher exists only when vibrance is available. No timer
//! is created here.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::time::{Duration, Instant};

use p0und_core::demote::DemoteConfig;
use p0und_core::devctl::DevHost;
use p0und_core::devmode::{DevLimits, ProcInfo};
use p0und_core::display::DisplayMode;
use p0und_core::game::Game;
use p0und_core::procsettings::ProcKey;
use p0und_core::session::Profile;
use p0und_core::state::{StateKey, SystemState};
use p0und_core::stretch::StretchHost;
use p0und_core::verdicts::VerdictStore;
use p0und_core::vibrance::{VibranceDevice, VibranceSaved};
use p0und_win::devhost::WinDevHost;
use p0und_win::foreground::ForegroundWatcher;
use p0und_win::vibrancestate::WinVibranceDevice;

use crate::{
    append_log, parse_powercfg_list, AgentParts, CatalogueInputs, DrsBackup, DrsTarget, Elevation,
    Event, PowerSchemes, SettingsNotifier, VibrancePart,
};

/// Whether the agent runs elevated.
pub struct WinElevation;

impl Elevation for WinElevation {
    fn is_elevated(&self) -> bool {
        p0und_win::elevation::is_elevated()
    }
}

/// `powercfg /list`.
pub struct WinPowerSchemes;

impl PowerSchemes for WinPowerSchemes {
    fn list(&mut self) -> Result<Vec<String>, String> {
        p0und_win::hostparts::power_scheme_list_text().map(|t| parse_powercfg_list(&t))
    }
}

/// `SPI_SETMOUSE`.
pub struct WinNotifier;

impl SettingsNotifier for WinNotifier {
    fn notify_mouse_changed(&mut self) -> Result<(), String> {
        p0und_win::hostparts::notify_mouse_changed()
    }
}

/// The NVIDIA driver database backup.
pub struct WinDrsBackup;

impl DrsBackup for WinDrsBackup {
    fn session_reset(&mut self) {
        p0und_win::nvdrsstate::backup_session_reset();
    }
}

/// The driver profile that owns the game's executable, from the driver
/// database (read-only).
pub struct WinDrsTarget;

impl DrsTarget for WinDrsTarget {
    fn owner(&mut self, game: Game) -> Result<Option<String>, String> {
        p0und_win::nvdrs::game_profile(game)
            .map(|p| Some(p.name))
            .map_err(|e| e.to_string())
    }
}

/// The stretch controller's host on Windows.
pub struct WinStretchHost;

impl StretchHost for WinStretchHost {
    fn primary_device(&mut self) -> Result<String, String> {
        p0und_win::display::primary_device().map_err(|e| e.to_string())
    }

    fn native_mode(&mut self, device: &str) -> Result<DisplayMode, String> {
        p0und_win::display::registry_mode(device).map_err(|e| e.to_string())
    }

    fn available_modes(&mut self, device: &str) -> Result<Vec<DisplayMode>, String> {
        p0und_win::display::list_modes(device).map_err(|e| e.to_string())
    }

    fn nv_scaling_supported(&mut self, device: &str) -> bool {
        // A readable scaling value means the driver can report (and set) it.
        let key = StateKey::NvScaling {
            device: device.to_string(),
        };
        matches!(
            p0und_win::sysstate::WinSystem::new().read(&key),
            Ok(Some(_))
        )
    }

    fn game_running(&mut self, game: Game) -> bool {
        // By process NAME in a snapshot; no process is opened.
        p0und_win::proc::snapshot()
            .map(|list| {
                list.iter()
                    .any(|p| Game::from_image(&p.image) == Some(game))
            })
            .unwrap_or(false)
    }

    fn config_path(&mut self, game: Game) -> Option<PathBuf> {
        match game {
            Game::Fortnite => p0und_win::gamepaths::fortnite_config(),
            Game::Valorant => p0und_win::gamepaths::valorant_config(),
            // An added game's files are never read or edited.
            Game::Custom(_) => None,
        }
    }
}

/// `WinDevHost` whose non-fatal warnings are written to the agent log after
/// every call.
pub struct LoggingDevHost {
    inner: WinDevHost,
    what: &'static str,
    log_dir: PathBuf,
}

impl LoggingDevHost {
    pub fn new(what: &'static str, log_dir: PathBuf) -> LoggingDevHost {
        LoggingDevHost {
            inner: WinDevHost::new(),
            what,
            log_dir,
        }
    }

    fn flush(&mut self) {
        for w in self.inner.take_warnings() {
            append_log(&self.log_dir, &format!("{} host: {w}", self.what));
        }
    }
}

impl DevHost for LoggingDevHost {
    fn identify(&mut self, p: &ProcInfo) -> Result<ProcKey, String> {
        let r = self.inner.identify(p);
        self.flush();
        r
    }

    fn allowed_affinity(&mut self, k: &ProcKey) -> Result<u64, String> {
        let r = self.inner.allowed_affinity(k);
        self.flush();
        r
    }

    fn caps_assign(&mut self, k: &ProcKey) -> Result<(), String> {
        let r = self.inner.caps_assign(k);
        self.flush();
        r
    }

    fn caps_apply(&mut self, l: &DevLimits) -> Result<Vec<String>, String> {
        let r = self.inner.caps_apply(l);
        self.flush();
        r
    }

    fn caps_lift(&mut self) -> Result<(), String> {
        let r = self.inner.caps_lift();
        self.flush();
        r
    }
}

/// How long a failed open of the vibrance device waits before the next try.
const VIBRANCE_RETRY: Duration = Duration::from_secs(60);

type Opener = Box<dyn Fn(&str) -> Result<WinVibranceDevice, String> + Send>;

/// A vibrance device that opens NVAPI on first use. Until then (and when it
/// cannot open) the range reads as unusable, so the controller reports an
/// error instead of writing. A failed open is tried again after a minute
/// (the driver may have been busy or the display just woken).
pub struct LazyVibrance {
    display: String,
    device: RefCell<Option<Result<WinVibranceDevice, String>>>,
    failed_at: Cell<Option<Instant>>,
    retry_after: Duration,
    opener: Opener,
}

impl LazyVibrance {
    pub fn new(display: String) -> LazyVibrance {
        LazyVibrance::with_opener(
            display,
            VIBRANCE_RETRY,
            Box::new(|d| WinVibranceDevice::open(d).map_err(|e| e.to_string())),
        )
    }

    fn with_opener(display: String, retry_after: Duration, opener: Opener) -> LazyVibrance {
        LazyVibrance {
            display,
            device: RefCell::new(None),
            failed_at: Cell::new(None),
            retry_after,
            opener,
        }
    }

    /// Open on first use, and again after a failed open once the retry
    /// delay has passed.
    fn ensure(&self) {
        let mut slot = self.device.borrow_mut();
        let retry = matches!(&*slot, Some(Err(_)))
            && self
                .failed_at
                .get()
                .is_some_and(|t| t.elapsed() >= self.retry_after);
        if slot.is_none() || retry {
            let r = (self.opener)(&self.display);
            self.failed_at.set(r.is_err().then(Instant::now));
            *slot = Some(r);
        }
    }

    fn with<T>(
        &self,
        f: impl FnOnce(&WinVibranceDevice) -> Result<T, String>,
    ) -> Result<T, String> {
        self.ensure();
        match self.device.borrow().as_ref() {
            Some(Ok(d)) => f(d),
            Some(Err(e)) => Err(format!("vibrance is not available: {e}")),
            None => Err("vibrance is not available".to_string()),
        }
    }
}

impl VibranceDevice for LazyVibrance {
    fn get(&self) -> Result<i32, String> {
        self.with(|d| d.get())
    }

    fn set(&mut self, level: i32) -> Result<(), String> {
        self.with(|d| {
            let mut d = d.clone();
            d.set(level)
        })
    }

    fn range(&self) -> (i32, i32) {
        self.with(|d| Ok(d.range())).unwrap_or((0, 0))
    }

    fn default_level(&self) -> i32 {
        self.with(|d| Ok(d.default_level())).unwrap_or(0)
    }
}

/// The NVIDIA user-mode driver library exists: a cheap check that avoids
/// loading NVAPI on machines without an NVIDIA driver.
fn nvidia_driver_present() -> bool {
    p0und_win::paths::system_exe("nvapi64.dll").is_ok_and(|p| p.is_file())
}

/// Saved vibrance percentages from the loaded profiles.
pub fn saved_from_profiles(profiles: &[Profile]) -> VibranceSaved {
    let mut saved = VibranceSaved::default();
    for p in profiles {
        saved.set(p.game, p.vibrance_percent);
    }
    saved
}

/// Build every host. Reads only: nothing is opened or changed until a game
/// or a request needs it. A malformed settings file is logged and the
/// defaults are used.
pub fn build_parts(app_dir: &Path, local_dir: &Path, profiles: &[Profile]) -> AgentParts {
    let mut parts = AgentParts {
        dev_host: Some(Box::new(LoggingDevHost::new(
            "dev",
            local_dir.to_path_buf(),
        ))),
        demote_host: Some(Box::new(LoggingDevHost::new(
            "demotion",
            local_dir.to_path_buf(),
        ))),
        stretch_host: Some(Box::new(WinStretchHost)),
        drs: Box::new(WinDrsBackup),
        drs_target: Box::new(WinDrsTarget),
        power: Box::new(WinPowerSchemes),
        notifier: Box::new(WinNotifier),
        elevation: Box::new(WinElevation),
        // The catalogue exists at once; the adapter and scheme facts arrive
        // with the hardware report.
        catalogue: Some(CatalogueInputs::default()),
        verdicts: Some(VerdictStore::open(&local_dir.join("results"))),
        defer_slow: true,
        dev_config: p0und_core::devmode::DevModeConfig::default(),
        demote_config: DemoteConfig::default(),
        ..AgentParts::default()
    };
    if let Err(e) = parts.load_configs(app_dir) {
        append_log(
            local_dir,
            &format!("settings not loaded, defaults used: {e}"),
        );
    }
    if nvidia_driver_present() {
        match p0und_win::display::primary_device() {
            Ok(display) => {
                parts.vibrance = Some(VibrancePart {
                    device: Box::new(LazyVibrance::new(display.clone())),
                    display,
                    saved: saved_from_profiles(profiles),
                });
            }
            Err(e) => append_log(local_dir, &format!("vibrance off: no primary display: {e}")),
        }
    }
    parts
}

/// Threads started next to the agent loop; dropping it stops the foreground
/// watcher.
pub struct Background {
    _foreground: Option<ForegroundWatcher>,
}

/// Start the foreground bridge (only when `foreground`, i.e. vibrance is
/// configured) and the one-shot hardware detection. Both send into the
/// agent's single event channel; neither blocks the caller.
pub fn start_background(
    tx: Sender<Event>,
    foreground: bool,
    log_dir: Option<PathBuf>,
) -> Background {
    // No data folder: nothing is logged (never into the working directory).
    let note = move |line: &str| {
        if let Some(d) = &log_dir {
            append_log(d, line);
        }
    };
    let mut watcher = None;
    if foreground {
        let (fg_tx, fg_rx) = mpsc::channel();
        match ForegroundWatcher::start(fg_tx) {
            Ok(w) => {
                let bridge_tx = tx.clone();
                let spawned = std::thread::Builder::new()
                    .name("p0und-foreground-bridge".into())
                    .spawn(move || {
                        for ev in fg_rx {
                            if bridge_tx.send(Event::Foreground(ev.pid)).is_err() {
                                break;
                            }
                        }
                    });
                match spawned {
                    Ok(_) => watcher = Some(w),
                    Err(e) => note(&format!("foreground bridge not started: {e}")),
                }
            }
            Err(e) => note(&format!("foreground watcher not started: {e}")),
        }
    }
    let probe = std::thread::Builder::new()
        .name("p0und-hw-detect".into())
        .spawn(move || {
            let report = match p0und_win::hwdetect::detect() {
                Ok(r) => r,
                Err(e) => {
                    let _ = tx.send(Event::MachineFailed(e.to_string()));
                    return;
                }
            };
            let adapter_guid = p0und_win::hostparts::adapter_guid_for(&report.nic);
            let inputs = CatalogueInputs {
                adapter_guid,
                active_scheme: p0und_win::hostparts::active_power_scheme(),
            };
            let _ = tx.send(Event::Machine(Box::new((report, inputs))));
        });
    if let Err(e) = probe {
        note(&format!("hardware detection not started: {e}"));
    }
    Background {
        _foreground: watcher,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_vibrance_comes_from_the_profiles() {
        let mut f = Profile::new(Game::Fortnite);
        f.vibrance_percent = Some(80);
        let v = Profile::new(Game::Valorant);
        let s = saved_from_profiles(&[f, v]);
        assert_eq!(s.fortnite, Some(80));
        assert_eq!(s.valorant, None);
    }

    #[test]
    fn a_vibrance_device_that_cannot_open_is_unusable_not_a_panic() {
        // A bad display name never reaches the driver.
        let mut d = LazyVibrance::new("not a display".to_string());
        assert_eq!(d.range(), (0, 0));
        assert!(d.get().is_err());
        assert!(d.set(10).is_err());
    }

    #[test]
    fn a_failed_open_is_retried_only_after_the_delay() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        for (delay, tries_after_three_calls) in [(Duration::from_secs(60), 1), (Duration::ZERO, 3)]
        {
            let n = Arc::new(AtomicUsize::new(0));
            let c = n.clone();
            let d = LazyVibrance::with_opener(
                r"\.\DISPLAY1".to_string(),
                delay,
                Box::new(move |_| {
                    c.fetch_add(1, Ordering::SeqCst);
                    Err("driver busy".to_string())
                }),
            );
            for _ in 0..3 {
                assert!(d.get().is_err());
            }
            assert_eq!(n.load(Ordering::SeqCst), tries_after_three_calls);
        }
    }

    #[test]
    fn building_the_parts_reads_only_and_a_missing_settings_dir_is_fine() {
        let dir = std::env::temp_dir().join(format!("p0und-prod-{}", std::process::id()));
        let parts = build_parts(&dir.join("app"), &dir.join("local"), &[]);
        assert!(parts.defer_slow);
        assert!(parts.dev_host.is_some() && parts.stretch_host.is_some());
        assert!(parts.catalogue.is_some());
        assert!(!dir.exists(), "nothing was created");
    }
}
