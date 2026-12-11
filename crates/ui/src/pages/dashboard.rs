//! The dashboard: agent status, active game, pending changes, hardware,
//! advice and the two-step "Revert everything" button.

use eframe::egui::{self, Color32, RichText};

use p0und_core::ipc::Request;

use super::{Outbox, PageView, Shared};
use crate::client::Reply;
use crate::vm::{AgentState, DashboardVm, HwState, RevertConfirm};

const ERROR_COLOR: Color32 = Color32::from_rgb(240, 120, 110);
const OK_COLOR: Color32 = Color32::from_rgb(120, 200, 130);

pub struct DashboardPage {
    pub vm: DashboardVm,
}

impl Default for DashboardPage {
    fn default() -> Self {
        DashboardPage {
            vm: DashboardVm::build(None, &HwState::Pending),
        }
    }
}

impl DashboardPage {
    /// Click on the revert button; queues the request on the second click.
    pub fn click_revert(&mut self, out: &mut Outbox) {
        if let Some(req) = self.vm.click_revert() {
            out.push(req);
        }
    }
}

impl PageView for DashboardPage {
    fn on_shared(&mut self, shared: &Shared) {
        let mut vm = DashboardVm::build(shared.status.as_ref(), &shared.hw);
        if let Some(e) = &shared.error {
            vm = vm.with_error(e);
        }
        self.vm = vm.carry_over(&self.vm);
    }

    fn on_reply(&mut self, reply: &Reply, _out: &mut Outbox) {
        if reply.request == Request::RevertAll {
            self.vm.apply_revert_reply(&reply.result);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, out: &mut Outbox) {
        ui.heading("Dashboard");
        ui.add_space(8.0);

        let vm = &self.vm;
        if let Some(text) = &vm.banner {
            banner(ui, text);
        }
        if let Some(text) = &vm.idle_banner {
            banner(ui, text);
        }
        if let Some(text) = &vm.action_error {
            banner(ui, text);
        }
        if let Some(text) = &vm.notice {
            ui.colored_label(OK_COLOR, text);
            ui.add_space(6.0);
        }

        egui::Grid::new("status_grid")
            .num_columns(2)
            .spacing([16.0, 6.0])
            .show(ui, |ui| {
                ui.label("Agent");
                match &vm.agent {
                    AgentState::Offline => {
                        ui.colored_label(ERROR_COLOR, "Not running");
                    }
                    AgentState::Online { version } => {
                        ui.colored_label(OK_COLOR, format!("Running (version {version})"));
                    }
                }
                ui.end_row();

                ui.label("Active game");
                ui.label(vm.active_game.map_or("None", |g| g.id()));
                ui.end_row();

                ui.label("Pending changes");
                ui.label(vm.pending_entries.to_string());
                ui.end_row();
            });

        ui.add_space(12.0);
        ui.separator();
        ui.label(RichText::new("Hardware").strong());
        if let Some(note) = &vm.hardware_note {
            ui.label(note);
        }
        egui::Grid::new("hardware_grid")
            .num_columns(2)
            .spacing([16.0, 4.0])
            .striped(true)
            .show(ui, |ui| {
                for (k, v) in &vm.hardware_lines {
                    ui.label(k);
                    ui.label(v);
                    ui.end_row();
                }
            });

        if !vm.advice.is_empty() {
            ui.add_space(12.0);
            ui.separator();
            ui.label(RichText::new("Advice").strong());
            for line in &vm.advice {
                ui.horizontal_wrapped(|ui| {
                    ui.label("\u{2022}");
                    ui.label(line);
                });
            }
        }

        ui.add_space(16.0);
        ui.separator();
        let armed = vm.revert_confirm == RevertConfirm::Armed;
        let mut clicked = false;
        let mut cancelled = false;
        ui.horizontal(|ui| {
            let mut button = egui::Button::new(vm.revert_label());
            if armed {
                button = button.fill(Color32::from_rgb(140, 50, 45));
            }
            clicked = ui.add_enabled(vm.revert_enabled, button).clicked();
            cancelled = armed && ui.button("Cancel").clicked();
        });
        if cancelled {
            self.vm.cancel_revert();
        } else if clicked {
            self.click_revert(out);
        }
    }
}

fn banner(ui: &mut egui::Ui, text: &str) {
    egui::Frame::group(ui.style())
        .stroke(egui::Stroke::new(1.0, ERROR_COLOR))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.colored_label(ERROR_COLOR, text);
        });
    ui.add_space(8.0);
}
