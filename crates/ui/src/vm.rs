//! View models: plain data the pages draw, built from agent replies and the
//! hardware report. No egui here, so everything is unit-testable.

use p0und_core::game::Game;
use p0und_core::hw::{advice, HardwareReport};
use p0und_core::ipc::{Request, Response, StatusInfo};

use crate::client::ClientError;

/// Longest agent message shown in the UI, in characters.
const AGENT_MESSAGE_MAX: usize = 200;

/// Where the one-off hardware detection stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HwState {
    Pending,
    Ready(Box<HardwareReport>),
    Failed(String),
}

/// Whether the agent answered the last status request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentState {
    Offline,
    /// `StatusInfo` carries only the version; it has no elevation flag.
    Online {
        version: String,
    },
}

/// The "Revert everything" button's two-step state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RevertConfirm {
    #[default]
    Idle,
    /// The first click was made; the next one sends the request.
    Armed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DashboardVm {
    pub agent: AgentState,
    pub active_game: Option<Game>,
    /// Journal entries not yet reverted (a count only; journal text is never
    /// shown).
    pub pending_entries: usize,
    /// Label and value rows for the hardware table.
    pub hardware_lines: Vec<(String, String)>,
    /// Shown instead of the table while detecting, or when detection failed.
    pub hardware_note: Option<String>,
    /// From `p0und_core::hw::advice`, in its order.
    pub advice: Vec<String>,
    /// The agent is online and has something to revert.
    pub revert_enabled: bool,
    pub revert_confirm: RevertConfirm,
    /// Inline error banner text.
    pub banner: Option<String>,
    /// Shown when the agent is in the polling fallback (ETW not running).
    pub idle_banner: Option<String>,
    /// Positive result of the last action ("Reverted everything.").
    pub notice: Option<String>,
    /// Failure of the last action (a revert the agent refused or that timed
    /// out). Kept across status refreshes until the user tries again.
    pub action_error: Option<String>,
}

/// Dashboard banner while the agent runs without the ETW session.
pub const POLLING_TEXT: &str = p0und_core::ipc::POLLING_FALLBACK_TEXT;

/// Banner text for a [`ClientError`].
pub fn error_text(e: &ClientError) -> String {
    match e {
        ClientError::AgentOffline => OFFLINE_TEXT.to_string(),
        ClientError::Timeout => "The agent did not answer in time. It may be busy; the \
                                 status will refresh on its own."
            .to_string(),
        ClientError::Protocol(m) => format!(
            "The agent sent a reply this window could not use ({}).",
            clean_message(m)
        ),
    }
}

const OFFLINE_TEXT: &str = "The p0und agent is not running, so there is no live status. \
     Hardware details below are read locally. To undo changes without the agent, run \
     `p0und revert --all` in a terminal.";

/// Strip control characters and cap the length of text that came from
/// outside this process, so a long or odd message cannot wreck the layout.
pub fn clean_message(text: &str) -> String {
    let flat: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let flat = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > AGENT_MESSAGE_MAX {
        let cut: String = flat.chars().take(AGENT_MESSAGE_MAX).collect();
        format!("{cut}...")
    } else {
        flat
    }
}

fn or_unknown(s: &str) -> String {
    let t = s.trim();
    if t.is_empty() {
        "unknown".to_string()
    } else {
        t.to_string()
    }
}

fn mts(v: u32) -> String {
    if v == 0 {
        "unknown".to_string()
    } else {
        format!("{v} MT/s")
    }
}

/// The hardware table rows, one per report field.
pub fn hardware_lines(hw: &HardwareReport) -> Vec<(String, String)> {
    let row = |k: &str, v: String| (k.to_string(), v);
    let mut lines = vec![
        row("CPU", or_unknown(&hw.cpu)),
        row("GPU", or_unknown(&hw.gpu)),
        row("GPU vendor", hw.gpu_vendor.as_str().to_string()),
        row(
            "Memory",
            if hw.ram_gb == 0 {
                "unknown".to_string()
            } else {
                format!(
                    "{} GB at {} (rated {})",
                    hw.ram_gb,
                    mts(hw.ram_mts),
                    mts(hw.ram_rated_mts)
                )
            },
        ),
        row("Network adapter", or_unknown(&hw.nic)),
        row(
            "Disk",
            if hw.total_disk_gb == 0 {
                "unknown".to_string()
            } else {
                format!("{} GB free of {} GB", hw.free_disk_gb, hw.total_disk_gb)
            },
        ),
        row("BIOS date", or_unknown(&hw.bios_date)),
        row(
            "Windows build",
            if hw.windows_build == 0 {
                "unknown".to_string()
            } else {
                hw.windows_build.to_string()
            },
        ),
        row(
            "Virtualization-based security",
            if hw.vbs_on { "On" } else { "Off" }.to_string(),
        ),
        row(
            "Chassis",
            if hw.desktop {
                "Desktop"
            } else {
                "Not a desktop"
            }
            .to_string(),
        ),
        row(
            "WSL limits",
            if hw.wsl_capped {
                "Capped in .wslconfig"
            } else {
                "None"
            }
            .to_string(),
        ),
        row("Report taken", or_unknown(&hw.detected_on)),
    ];
    if !hw.unreadable.is_empty() {
        lines.push(row("Could not read", hw.unreadable.join(", ")));
    }
    lines
}

impl DashboardVm {
    /// Build from the agent's status and a hardware report. `None` means the
    /// agent is offline (the brief's `&StatusInfo` has no way to say so).
    pub fn from_status(s: Option<&StatusInfo>, hw: &HardwareReport) -> DashboardVm {
        Self::build(s, &HwState::Ready(Box::new(hw.clone())))
    }

    /// Like [`from_status`](Self::from_status) with hardware that may still
    /// be detecting or may have failed.
    pub fn build(s: Option<&StatusInfo>, hw: &HwState) -> DashboardVm {
        let (agent, active_game, pending_entries) = match s {
            Some(s) => (
                AgentState::Online {
                    version: s.agent_version.clone(),
                },
                s.active_game,
                s.pending_entries,
            ),
            None => (AgentState::Offline, None, 0),
        };
        let (hardware_lines, hardware_note, advice) = match hw {
            HwState::Ready(r) => (hardware_lines(r), None, advice(r)),
            HwState::Pending => (
                Vec::new(),
                Some("Detecting hardware...".to_string()),
                Vec::new(),
            ),
            HwState::Failed(why) => (
                Vec::new(),
                Some(format!("Hardware detection failed: {}", clean_message(why))),
                Vec::new(),
            ),
        };
        DashboardVm {
            revert_enabled: matches!(agent, AgentState::Online { .. }) && pending_entries > 0,
            agent,
            active_game,
            pending_entries,
            hardware_lines,
            hardware_note,
            advice,
            revert_confirm: RevertConfirm::Idle,
            banner: match s {
                Some(_) => None,
                None => Some(OFFLINE_TEXT.to_string()),
            },
            idle_banner: s
                .filter(|s| s.idle_over_budget)
                .map(|_| POLLING_TEXT.to_string()),
            notice: None,
            action_error: None,
        }
    }

    /// Show `e` in the banner (replacing the offline text if any).
    pub fn with_error(mut self, e: &ClientError) -> DashboardVm {
        self.banner = Some(error_text(e));
        self
    }

    /// Keep the user's in-progress interaction from `previous` across a
    /// rebuild: the armed state survives only while revert is still
    /// available, and the last action's notice is kept.
    pub fn carry_over(mut self, previous: &DashboardVm) -> DashboardVm {
        if self.revert_enabled {
            self.revert_confirm = previous.revert_confirm;
        }
        self.notice = previous.notice.clone();
        self.action_error = previous.action_error.clone();
        self
    }

    /// Handle a click on "Revert everything". The first click arms; the
    /// second returns the one `RevertAll` request and resets. Does nothing
    /// while revert is unavailable.
    pub fn click_revert(&mut self) -> Option<Request> {
        if !self.revert_enabled {
            self.revert_confirm = RevertConfirm::Idle;
            return None;
        }
        match self.revert_confirm {
            RevertConfirm::Idle => {
                self.revert_confirm = RevertConfirm::Armed;
                self.notice = None;
                self.action_error = None;
                None
            }
            RevertConfirm::Armed => {
                self.revert_confirm = RevertConfirm::Idle;
                Some(Request::RevertAll)
            }
        }
    }

    /// Back out of the armed state.
    pub fn cancel_revert(&mut self) {
        self.revert_confirm = RevertConfirm::Idle;
    }

    /// The button's text.
    pub fn revert_label(&self) -> String {
        match self.revert_confirm {
            RevertConfirm::Idle => "Revert everything".to_string(),
            RevertConfirm::Armed => format!(
                "Click again to confirm: revert {} change{}",
                self.pending_entries,
                if self.pending_entries == 1 { "" } else { "s" }
            ),
        }
    }

    /// Record the outcome of a `RevertAll` request.
    pub fn apply_revert_reply(&mut self, result: &Result<Response, ClientError>) {
        self.notice = None;
        self.action_error = None;
        match result {
            Ok(Response::Ok) => self.notice = Some("Reverted everything.".to_string()),
            Ok(Response::Error(m)) => {
                self.action_error = Some(format!(
                    "The agent could not revert everything: {}",
                    clean_message(m)
                ));
            }
            Ok(_) => {
                self.action_error =
                    Some("The agent sent an unexpected reply to the revert request.".to_string());
            }
            Err(ClientError::Timeout) => {
                self.action_error = Some(
                    "The agent did not confirm the revert in time. It may still be working; \
                     the pending count will update when it finishes."
                        .to_string(),
                );
            }
            Err(e) => self.action_error = Some(error_text(e)),
        }
    }
}

/// Whether a page's saved data has been read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadState {
    Loading,
    Ready,
    /// Reading failed; the text says why (already cleaned for display).
    Failed(String),
}
