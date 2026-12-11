//! The Dev mode page: which processors the dev tools may use while a game
//! runs, their priority and limits, and the list of apps that are never
//! limited. Defender and `.wslconfig` appear as advice only.
//!
//! [`DevModeVm`] keeps an editable draft of the agent's `DevModeConfig`. It
//! sends `Request::SetDevMode` only when every field is valid; nothing else
//! on this page makes a request except `GetDevMode` to load.

use eframe::egui::{self, Color32, RichText};
use p0und_core::devmode::{DevModeConfig, PriorityClass, DEFAULT_EXCLUDE_IMAGES};
use p0und_core::ipc::{Request, Response};

use super::{Outbox, PageView, Shared};
use crate::client::{ClientError, Reply};
use crate::vm::{clean_message, error_text};

/// The mask is stored as a signed 64-bit number, so bit 63 cannot be used.
const MAX_CORES: u32 = 63;

const OFFLINE_ERROR: &str = "The agent is not running, so nothing can be saved.";
const DEFENDER_ADVICE: &str = "Microsoft Defender: p0und never changes Defender. Excluding your project folders from real-time scanning can speed up builds, but it lowers protection for those folders, so this is advice only and it is your own call. If you want it, add the exclusion yourself in Windows Security > Virus & threat protection > Manage settings > Exclusions.";
const WSL_ADVICE: &str = "Docker Desktop and WSL 2 run as one virtual machine that can use all your cores and memory. To cap it, put the lines below in your own .wslconfig file (in your user folder):\n\n[wsl2]\nmemory=8GB\nprocessors=4\n\nThe limits only apply after WSL restarts, so run wsl --shutdown yourself when no WSL work is running. p0und never runs wsl --shutdown and never edits this file from this page.";
const RECORDERS_NOTE: &str = "Recorders and streaming tools (OBS Studio, Discord and similar) are on the exclude list by default, so dev mode never slows down a recording or a voice call. Remove one only if you want it limited too.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DevState {
    Loading,
    Ready,
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoreBit {
    pub index: u32,
    pub on: bool,
}

/// The fields the user edits.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Draft {
    mask: u64,
    priority: PriorityClass,
    cpu_cap: String,
    net_cap: String,
    excludes: Vec<String>,
    enabled: bool,
}

pub struct DevModeVm {
    logical: u32,
    online: bool,
    state: DevState,
    /// The config as the agent last gave or accepted it; fields the page does
    /// not edit (roots, extra images, I/O flags) are kept from it.
    base: DevModeConfig,
    draft: Draft,
    saved: Draft,
    /// The exact byte value behind the loaded network cap, kept while the
    /// text is untouched so a value that is not a whole number of KB survives.
    net_cap_exact: Option<(String, u64)>,
    action_error: Option<String>,
    notice: Option<String>,
}

fn draft_of(cfg: &DevModeConfig) -> Draft {
    Draft {
        mask: cfg.limits.affinity_mask,
        priority: cfg.limits.priority,
        cpu_cap: cfg
            .limits
            .cpu_cap_percent
            .map_or_else(String::new, |c| c.to_string()),
        net_cap: cfg
            .limits
            .net_cap_bytes_per_sec
            .map_or_else(String::new, |b| b.div_ceil(1024).to_string()),
        excludes: cfg.exclude_images.clone(),
        enabled: cfg.enabled,
    }
}

fn parse_whole(text: &str) -> Option<u64> {
    let t = text.trim();
    if t.is_empty() || !t.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    t.parse().ok()
}

impl DevModeVm {
    /// `logical_cpus` is the number of logical processors of this PC.
    pub fn new(logical_cpus: u32) -> DevModeVm {
        let base = DevModeConfig::default();
        let draft = draft_of(&base);
        DevModeVm {
            logical: logical_cpus.clamp(1, MAX_CORES),
            online: true,
            state: DevState::Loading,
            base,
            saved: draft.clone(),
            draft,
            net_cap_exact: None,
            action_error: None,
            notice: None,
        }
    }

    pub fn state(&self) -> &DevState {
        &self.state
    }

    /// The request that loads the settings.
    pub fn load_request(&self) -> Request {
        Request::GetDevMode
    }

    /// Go back to `Loading` and return the request that loads again.
    pub fn retry(&mut self) -> Request {
        self.state = DevState::Loading;
        self.load_request()
    }

    pub fn set_agent_online(&mut self, online: bool) {
        self.online = online;
    }

    pub fn logical_cpus(&self) -> u32 {
        self.logical
    }

    // ------------------------------------------------ fields

    pub fn mask(&self) -> u64 {
        self.draft.mask
    }

    pub fn cores(&self) -> Vec<CoreBit> {
        (0..self.logical)
            .map(|index| CoreBit {
                index,
                on: self.draft.mask >> index & 1 == 1,
            })
            .collect()
    }

    pub fn toggle_core(&mut self, index: u32) {
        if index < self.logical {
            self.draft.mask ^= 1u64 << index;
        }
    }

    pub fn select_no_cores(&mut self) {
        self.draft.mask = 0;
    }

    pub fn select_all_cores(&mut self) {
        self.draft.mask = (1u64 << self.logical) - 1;
    }

    /// Only the last `n` processors (the default is the last four).
    pub fn select_last_cores(&mut self, n: u32) {
        let n = n.clamp(1, self.logical);
        self.draft.mask = ((1u64 << n) - 1) << (self.logical - n);
    }

    pub fn priority(&self) -> PriorityClass {
        self.draft.priority
    }

    pub fn set_priority(&mut self, p: PriorityClass) {
        self.draft.priority = p;
    }

    pub fn cpu_cap_text(&self) -> &str {
        &self.draft.cpu_cap
    }

    pub fn set_cpu_cap_text(&mut self, text: &str) {
        self.draft.cpu_cap = text.to_string();
    }

    /// The network limit in kilobytes per second (empty = no limit).
    pub fn net_cap_text(&self) -> &str {
        &self.draft.net_cap
    }

    pub fn set_net_cap_text(&mut self, text: &str) {
        self.draft.net_cap = text.to_string();
    }

    pub fn enabled(&self) -> bool {
        self.draft.enabled
    }

    pub fn set_enabled(&mut self, on: bool) {
        self.draft.enabled = on;
    }

    pub fn exclude_images(&self) -> &[String] {
        &self.draft.excludes
    }

    /// Add an image to the "never limit" list. The error says why not.
    pub fn add_exclude(&mut self, text: &str) -> Result<(), String> {
        let name = text.trim();
        if name.is_empty() {
            return Err("Type an image name such as obs64.exe.".to_string());
        }
        if self
            .draft
            .excludes
            .iter()
            .any(|e| e.to_lowercase() == name.to_lowercase())
        {
            return Err(format!("{name} is already on the list."));
        }
        let mut excludes = self.draft.excludes.clone();
        excludes.push(name.to_string());
        let probe = DevModeConfig {
            exclude_images: excludes,
            ..DevModeConfig::default()
        };
        probe.validate().map_err(|e| clean_message(&e))?;
        self.draft.excludes.push(name.to_string());
        Ok(())
    }

    pub fn remove_exclude(&mut self, index: usize) {
        if index < self.draft.excludes.len() {
            self.draft.excludes.remove(index);
        }
    }

    pub fn reset_excludes_to_default(&mut self) {
        self.draft.excludes = DEFAULT_EXCLUDE_IMAGES
            .iter()
            .map(|s| s.to_string())
            .collect();
    }

    pub fn is_dirty(&self) -> bool {
        self.draft != self.saved
    }

    // ------------------------------------------------ validation and saving

    fn cpu_cap(&self) -> Result<Option<u8>, String> {
        let t = self.draft.cpu_cap.trim();
        if t.is_empty() {
            return Ok(None);
        }
        match parse_whole(t) {
            Some(n) if (1..=100).contains(&n) => Ok(Some(n as u8)),
            _ => Err(
                "The CPU limit must be a whole number from 1 to 100, or empty for no limit."
                    .to_string(),
            ),
        }
    }

    fn net_cap(&self) -> Result<Option<u64>, String> {
        let t = self.draft.net_cap.trim();
        if t.is_empty() {
            return Ok(None);
        }
        if let Some((text, bytes)) = &self.net_cap_exact {
            if text == t {
                return Ok(Some(*bytes));
            }
        }
        match parse_whole(t).and_then(|k| k.checked_mul(1024)) {
            Some(b) if b > 0 => Ok(Some(b)),
            _ => Err(
                "The network limit must be a whole number of KB per second above 0, or empty for no limit."
                    .to_string(),
            ),
        }
    }

    fn build(&self) -> Result<DevModeConfig, Vec<String>> {
        let mut errors = Vec::new();
        let mut cfg = self.base.clone();
        cfg.limits.affinity_mask = self.draft.mask;
        cfg.limits.priority = self.draft.priority;
        cfg.exclude_images = self.draft.excludes.clone();
        cfg.enabled = self.draft.enabled;
        match self.cpu_cap() {
            Ok(c) => cfg.limits.cpu_cap_percent = c,
            Err(e) => errors.push(e),
        }
        match self.net_cap() {
            Ok(n) => cfg.limits.net_cap_bytes_per_sec = n,
            Err(e) => errors.push(e),
        }
        if self.draft.mask == 0 {
            errors.push("Pick at least one processor for the dev tools.".to_string());
        } else if self.draft.mask >> self.logical != 0 {
            errors.push(format!(
                "The mask includes processors this PC does not have (it has {}). Pick from the boxes below.",
                self.logical
            ));
        }
        if errors.is_empty() {
            if let Err(e) = cfg.validate() {
                errors.push(clean_message(&e));
            }
        }
        if errors.is_empty() {
            Ok(cfg)
        } else {
            Err(errors)
        }
    }

    /// Everything that stops a save right now, in plain words.
    pub fn errors(&self) -> Vec<String> {
        let mut errors = Vec::new();
        if !self.online {
            errors.push(OFFLINE_ERROR.to_string());
        }
        if self.state != DevState::Ready {
            errors.push("The current settings have not loaded yet.".to_string());
        }
        if let Err(mut e) = self.build() {
            errors.append(&mut e);
        }
        errors
    }

    /// The `SetDevMode` request, or `None` while anything is invalid.
    pub fn save(&mut self) -> Option<Request> {
        self.action_error = None;
        self.notice = None;
        if !self.online || self.state != DevState::Ready {
            return None;
        }
        let cfg = self.build().ok()?;
        let request = Request::SetDevMode(cfg);
        request.validate().ok()?;
        Some(request)
    }

    pub fn action_error(&self) -> Option<&str> {
        self.action_error.as_deref()
    }

    pub fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    pub fn apply_reply(&mut self, reply: &Reply) {
        match &reply.request {
            Request::GetDevMode => match &reply.result {
                Ok(Response::Json(v)) => match serde_json::from_value::<DevModeConfig>(v.clone()) {
                    Ok(cfg) => self.load(cfg),
                    Err(e) => {
                        self.state = DevState::Failed(format!(
                            "The agent's dev mode settings could not be read ({})",
                            clean_message(&e.to_string())
                        ));
                    }
                },
                Ok(Response::Error(m)) => {
                    self.state = DevState::Failed(clean_message(m));
                }
                Ok(_) => {
                    self.state = DevState::Failed(
                        "The agent sent a reply this window could not use.".into(),
                    );
                }
                Err(e) => self.state = DevState::Failed(error_text(e)),
            },
            Request::SetDevMode(sent) => match &reply.result {
                Ok(Response::Ok) => {
                    self.action_error = None;
                    self.notice = Some("Saved the dev mode settings.".to_string());
                    self.base = sent.clone();
                    self.saved = draft_of(sent);
                    self.draft = self.saved.clone();
                    self.net_cap_exact = sent
                        .limits
                        .net_cap_bytes_per_sec
                        .map(|b| (b.div_ceil(1024).to_string(), b));
                }
                Ok(Response::Error(m)) => {
                    self.notice = None;
                    self.action_error = Some(format!(
                        "The agent refused the settings: {}",
                        clean_message(m)
                    ));
                }
                Ok(_) => {
                    self.notice = None;
                    self.action_error =
                        Some("The agent sent a reply this window could not use.".to_string());
                }
                Err(e) => {
                    self.notice = None;
                    self.action_error = Some(error_text(e));
                }
            },
            _ => {}
        }
    }

    fn load(&mut self, cfg: DevModeConfig) {
        self.net_cap_exact = cfg
            .limits
            .net_cap_bytes_per_sec
            .map(|b| (b.div_ceil(1024).to_string(), b));
        self.saved = draft_of(&cfg);
        self.draft = self.saved.clone();
        self.base = cfg;
        self.state = DevState::Ready;
    }

    // ------------------------------------------------ advice (read-only)

    pub fn defender_advice(&self) -> &'static str {
        DEFENDER_ADVICE
    }

    pub fn wsl_advice(&self) -> &'static str {
        WSL_ADVICE
    }

    pub fn recorders_note(&self) -> &'static str {
        RECORDERS_NOTE
    }
}

// ------------------------------------------------------------ page

const ERROR_COLOR: Color32 = Color32::from_rgb(240, 120, 110);
const OK_COLOR: Color32 = Color32::from_rgb(120, 200, 130);
const INFO_COLOR: Color32 = Color32::from_rgb(160, 170, 185);

pub struct DevModePage {
    pub vm: DevModeVm,
    requested: bool,
    new_exclude: String,
    exclude_error: Option<String>,
}

impl Default for DevModePage {
    fn default() -> Self {
        let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
        DevModePage {
            vm: DevModeVm::new(u32::try_from(cpus).unwrap_or(1)),
            requested: false,
            new_exclude: String::new(),
            exclude_error: None,
        }
    }
}

impl PageView for DevModePage {
    fn on_shared(&mut self, shared: &Shared) {
        let offline = matches!(shared.error, Some(ClientError::AgentOffline));
        self.vm.set_agent_online(!offline);
    }

    fn on_reply(&mut self, reply: &Reply, _out: &mut Outbox) {
        self.vm.apply_reply(reply);
    }

    fn ui(&mut self, ui: &mut egui::Ui, out: &mut Outbox) {
        if !self.requested {
            self.requested = true;
            out.push(self.vm.load_request());
        }
        ui.heading("Dev mode");
        ui.add_space(4.0);
        ui.label(
            "While a game runs, your development tools (VS Code and the tools it starts) are held to the processors and limits below, so they cannot hurt your frame times. The game itself is never touched.",
        );
        ui.add_space(6.0);

        match self.vm.state().clone() {
            DevState::Loading => {
                ui.label("Loading the current settings from the agent...");
            }
            DevState::Failed(why) => {
                ui.colored_label(ERROR_COLOR, format!("Could not load the settings: {why}"));
                if ui.button("Try again").clicked() {
                    out.push(self.vm.retry());
                }
            }
            DevState::Ready => self.draw_form(ui, out),
        }

        ui.add_space(12.0);
        ui.separator();
        ui.label(RichText::new("Advice (nothing here changes your system)").strong());
        ui.label(self.vm.defender_advice());
        ui.add_space(4.0);
        ui.label(self.vm.wsl_advice());
    }
}

impl DevModePage {
    fn draw_form(&mut self, ui: &mut egui::Ui, out: &mut Outbox) {
        let mut enabled = self.vm.enabled();
        if ui
            .checkbox(&mut enabled, "Dev mode on (applies when a game starts)")
            .changed()
        {
            self.vm.set_enabled(enabled);
        }

        ui.add_space(8.0);
        ui.label(RichText::new("Processors the dev tools may use").strong())
            .on_hover_text(
                "Each box is one logical processor (a hardware thread). The default is the last four.",
            );
        ui.horizontal(|ui| {
            if ui.button("Last 4").clicked() {
                self.vm.select_last_cores(4);
            }
            if ui.button("All").clicked() {
                self.vm.select_all_cores();
            }
            if ui.button("None").clicked() {
                self.vm.select_no_cores();
            }
        });
        ui.horizontal_wrapped(|ui| {
            for core in self.vm.cores() {
                let mut on = core.on;
                if ui.checkbox(&mut on, core.index.to_string()).changed() {
                    self.vm.toggle_core(core.index);
                }
            }
        });
        ui.label(
            RichText::new(format!(
                "This PC has {} logical processors.",
                self.vm.logical_cpus()
            ))
            .small()
            .color(INFO_COLOR),
        );

        ui.add_space(8.0);
        egui::Grid::new("dev_limits").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
            ui.label("Priority").on_hover_text(
                "How much Windows favours the dev tools over everything else. Lower means the game wins.",
            );
            let mut prio = self.vm.priority();
            egui::ComboBox::from_id_salt("dev_priority")
                .selected_text(match prio {
                    PriorityClass::Idle => "Idle (lowest)",
                    PriorityClass::BelowNormal => "Below normal",
                })
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut prio, PriorityClass::BelowNormal, "Below normal");
                    ui.selectable_value(&mut prio, PriorityClass::Idle, "Idle (lowest)");
                });
            self.vm.set_priority(prio);
            ui.end_row();

            ui.label("CPU limit (%)").on_hover_text(
                "The most CPU time all dev tools together may use, as a share of the whole PC. Empty means no limit.",
            );
            let mut cpu = self.vm.cpu_cap_text().to_string();
            if ui.text_edit_singleline(&mut cpu).changed() {
                self.vm.set_cpu_cap_text(&cpu);
            }
            ui.end_row();

            ui.label("Network limit (KB/s)").on_hover_text(
                "The most network speed all dev tools together may use (npm, git, container pulls), so they cannot crowd out game traffic. Empty means no limit.",
            );
            let mut net = self.vm.net_cap_text().to_string();
            if ui.text_edit_singleline(&mut net).changed() {
                self.vm.set_net_cap_text(&net);
            }
            ui.end_row();
        });

        ui.add_space(8.0);
        ui.label(RichText::new("Never limit these apps").strong())
            .on_hover_text(
            "Programs on this list are skipped by dev mode, even if they start from a dev tool.",
        );
        ui.label(
            RichText::new(self.vm.recorders_note())
                .small()
                .color(INFO_COLOR),
        );
        let mut remove = None;
        egui::Grid::new("dev_excludes")
            .num_columns(2)
            .show(ui, |ui| {
                for (i, name) in self.vm.exclude_images().iter().enumerate() {
                    ui.label(name);
                    if ui.small_button("Remove").clicked() {
                        remove = Some(i);
                    }
                    ui.end_row();
                }
            });
        if let Some(i) = remove {
            self.vm.remove_exclude(i);
        }
        ui.horizontal(|ui| {
            ui.text_edit_singleline(&mut self.new_exclude);
            if ui.button("Add").clicked() {
                match self.vm.add_exclude(&self.new_exclude) {
                    Ok(()) => {
                        self.new_exclude.clear();
                        self.exclude_error = None;
                    }
                    Err(e) => self.exclude_error = Some(e),
                }
            }
            if ui.button("Reset to the default list").clicked() {
                self.vm.reset_excludes_to_default();
                self.exclude_error = None;
            }
        });
        if let Some(e) = &self.exclude_error {
            ui.colored_label(ERROR_COLOR, e);
        }

        ui.add_space(10.0);
        let errors = self.vm.errors();
        for e in &errors {
            ui.colored_label(ERROR_COLOR, e);
        }
        if let Some(e) = self.vm.action_error() {
            ui.colored_label(ERROR_COLOR, e);
        }
        if let Some(n) = self.vm.notice() {
            ui.colored_label(OK_COLOR, n);
        }
        ui.horizontal(|ui| {
            let can = errors.is_empty() && self.vm.is_dirty();
            if ui.add_enabled(can, egui::Button::new("Save")).clicked() {
                out.extend(self.vm.save());
            }
            if self.vm.is_dirty() {
                ui.label(RichText::new("Unsaved changes").color(INFO_COLOR));
            }
        });
    }
}

#[cfg(test)]
mod draw_tests {
    use super::*;
    use crate::pages::draw_headless;

    #[test]
    fn draws_in_every_state_without_panicking() {
        let mut page = DevModePage {
            requested: true,
            ..DevModePage::default()
        };
        draw_headless(&mut page); // loading
        page.vm.apply_reply(&Reply {
            request: Request::GetDevMode,
            result: Ok(Response::Error("not implemented yet".into())),
        });
        draw_headless(&mut page); // failed
        page.vm.apply_reply(&Reply {
            request: Request::GetDevMode,
            result: Ok(Response::Json(
                serde_json::to_value(DevModeConfig::default()).unwrap(),
            )),
        });
        draw_headless(&mut page); // ready
        page.vm.select_no_cores();
        page.vm.set_cpu_cap_text("abc");
        draw_headless(&mut page); // with errors
    }
}
