//! The plugin window (egui).

use std::sync::Arc;

use nih_plug::prelude::Editor;
use nih_plug_egui::egui::{self, Color32, RichText};
use nih_plug_egui::{EguiState, create_egui_editor};

use crate::manager::{Cmd, Shared, Status};
use crate::state::SlotTarget;

#[derive(Default)]
struct View {
    server_input: String,
    search: String,
    selected: Option<usize>,
    channel: usize,
    initialized: bool,
}

const GREEN: Color32 = Color32::from_rgb(0x4c, 0xaf, 0x50);
const ORANGE: Color32 = Color32::from_rgb(0xff, 0x98, 0x00);
const RED: Color32 = Color32::from_rgb(0xe5, 0x39, 0x35);

pub fn create(state: Arc<EguiState>, shared: Arc<Shared>) -> Option<Box<dyn Editor>> {
    create_egui_editor(
        state,
        View::default(),
        |_, _| {},
        move |ctx, _setter, view| {
            if !view.initialized {
                view.server_input = shared.persist.read().server.clone();
                view.initialized = true;
            }
            egui::TopBottomPanel::top("server").show(ctx, |ui| server_bar(ui, &shared, view));
            egui::TopBottomPanel::bottom("stats").show(ctx, |ui| stats_bar(ui, &shared));
            egui::SidePanel::left("chain").resizable(true).default_width(300.0).show(ctx, |ui| chain_panel(ui, &shared, view));
            egui::CentralPanel::default().show(ctx, |ui| match view.selected {
                Some(i) if i < shared.ui.read().chain.len() => params_panel(ui, &shared, view, i),
                _ => add_panel(ui, &shared, view),
            });
            // the manager updates the state asynchronously
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        },
    )
}

fn server_bar(ui: &mut egui::Ui, shared: &Shared, view: &mut View) {
    ui.horizontal(|ui| {
        let status = shared.ui.read().status.clone();
        let (color, text) = match &status {
            Status::Connected => (GREEN, "connected".to_string()),
            Status::Connecting => (ORANGE, "connecting...".to_string()),
            Status::NoServer => (Color32::GRAY, "no server".to_string()),
            Status::Error(e) => (RED, e.clone()),
        };
        ui.label(RichText::new("●").color(color));
        ui.label("Server:");
        let resp = ui.add(egui::TextEdit::singleline(&mut view.server_input).hint_text("host[:id]").desired_width(180.0));
        let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        if ui.button("Connect").clicked() || enter {
            shared.send(Cmd::Connect(view.server_input.clone()));
        }
        let ui_state = shared.ui.read();
        egui::ComboBox::from_id_salt("servers").selected_text("Servers").show_ui(ui, |ui| {
            if ui_state.servers.is_empty() && ui_state.recent_servers.is_empty() {
                ui.label("no server found");
            }
            for s in &ui_state.servers {
                let label = format!("{} (load {:.0}%)", s.display_name(), s.load);
                if ui.selectable_label(false, label).clicked() {
                    view.server_input = s.to_short_string();
                    shared.send(Cmd::Connect(view.server_input.clone()));
                }
            }
            if !ui_state.recent_servers.is_empty() {
                ui.separator();
                for s in &ui_state.recent_servers {
                    if ui.selectable_label(false, s).clicked() {
                        view.server_input = s.clone();
                        shared.send(Cmd::Connect(s.clone()));
                    }
                }
            }
        });
        drop(ui_state);
        if status == Status::Connected && ui.button("Disconnect").clicked() {
            shared.send(Cmd::Disconnect);
        }
        ui.separator();
        let mut buffers = shared.persist.read().num_buffers;
        ui.label("Buffers:");
        if ui.add(egui::DragValue::new(&mut buffers).range(0..=16)).on_hover_text("0 = synchronous, no added latency").changed() {
            shared.send(Cmd::SetBuffers(buffers));
        }
        ui.label(RichText::new(text).small());
    });
}

fn stats_bar(ui: &mut egui::Ui, shared: &Shared) {
    let s = shared.ui.read().stats.clone();
    ui.horizontal(|ui| {
        ui.label(format!("Latency: {} samples", s.latency_samples));
        ui.separator();
        ui.label(format!("Round trip: {:.2} ms", s.roundtrip_ms));
        ui.separator();
        ui.label(format!("Underruns: {}", s.underruns));
        ui.separator();
        ui.label(format!("Server CPU: {:.0}%", s.server_cpu));
        if s.sandboxed {
            ui.separator();
            ui.label("sandboxed");
        }
        if shared.is_instrument() {
            ui.separator();
            ui.label("Instrument");
        }
    });
}

fn chain_panel(ui: &mut egui::Ui, shared: &Shared, view: &mut View) {
    ui.heading("Chain");
    let chain = shared.ui.read().chain.clone();
    let n = chain.len();
    egui::ScrollArea::vertical().show(ui, |ui| {
        for (i, p) in chain.iter().enumerate() {
            ui.horizontal(|ui| {
                let mut on = !p.bypassed;
                if ui.checkbox(&mut on, "").on_hover_text("bypass").changed() {
                    shared.send(Cmd::Bypass(i, !on));
                }
                let mut text = RichText::new(&p.name);
                if p.error.is_some() {
                    text = text.color(RED);
                } else if p.bypassed {
                    text = text.weak();
                }
                let sel = view.selected == Some(i);
                let r = ui.selectable_label(sel, text).on_hover_text(&p.id);
                if let Some(e) = &p.error {
                    r.clone().on_hover_text(e);
                }
                if r.clicked() {
                    view.selected = if sel { None } else { Some(i) };
                    view.channel = 0;
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("✕").on_hover_text("remove").clicked() {
                        shared.send(Cmd::Remove(i));
                        view.selected = None;
                    }
                    if i + 1 < n && ui.small_button("▼").clicked() {
                        shared.send(Cmd::Exchange(i, i + 1));
                    }
                    if i > 0 && ui.small_button("▲").clicked() {
                        shared.send(Cmd::Exchange(i, i - 1));
                    }
                    if p.has_editor && ui.small_button("Edit").on_hover_text("open the plugin editor on the server").clicked() {
                        shared.send(Cmd::Edit(i, 0));
                    }
                });
            });
        }
    });
    ui.separator();
    ui.horizontal(|ui| {
        if ui.button("+ Add plugin").clicked() {
            view.selected = None;
        }
        if ui.button("Close editor").on_hover_text("close the plugin window on the server").clicked() {
            shared.send(Cmd::HideEditor);
        }
    });
}

fn add_panel(ui: &mut egui::Ui, shared: &Shared, view: &mut View) {
    ui.horizontal(|ui| {
        ui.heading("Add plugin");
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.button("Rescan").on_hover_text("scan the server for new plugins").clicked() {
                shared.send(Cmd::Rescan);
            }
        });
    });
    ui.add(egui::TextEdit::singleline(&mut view.search).hint_text("search").desired_width(f32::INFINITY));
    let state = shared.ui.read();
    if state.status != Status::Connected {
        ui.label("Connect to a server to see its plugins.");
        return;
    }
    let q = view.search.to_lowercase();
    let matches = |name: &str, vendor: &str| q.is_empty() || name.to_lowercase().contains(&q) || vendor.to_lowercase().contains(&q);
    egui::ScrollArea::vertical().show(ui, |ui| {
        if q.is_empty() && !state.recents.is_empty() {
            ui.label(RichText::new("Recent").strong());
            for p in &state.recents {
                if ui.button(&p.name).clicked() {
                    shared.send(Cmd::Add(p.id.clone()));
                }
            }
            ui.separator();
        }
        egui::Grid::new("plugins").striped(true).num_columns(3).show(ui, |ui| {
            for p in state.plugins.iter().filter(|p| matches(&p.name, &p.vendor)) {
                if ui.link(&p.name).clicked() {
                    shared.send(Cmd::Add(p.id.clone()));
                }
                ui.label(RichText::new(&p.vendor).weak());
                ui.label(RichText::new(format!("{} {}", p.format, p.category)).small().weak());
                ui.end_row();
            }
        });
    });
}

fn params_panel(ui: &mut egui::Ui, shared: &Shared, view: &mut View, i: usize) {
    let Some(p) = shared.ui.read().chain.get(i).cloned() else { return };
    ui.horizontal(|ui| {
        ui.heading(&p.name);
        if !p.presets.is_empty() {
            egui::ComboBox::from_id_salt("presets").selected_text("Presets").show_ui(ui, |ui| {
                for (pi, name) in p.presets.iter().enumerate() {
                    if ui.selectable_label(false, name).clicked() {
                        shared.send(Cmd::Preset(i, pi));
                    }
                }
            });
        }
        if p.params.len() > 1 {
            egui::ComboBox::from_id_salt("channel").selected_text(format!("Channel {}", view.channel + 1)).show_ui(ui, |ui| {
                for ch in 0..p.params.len() {
                    ui.selectable_value(&mut view.channel, ch, format!("Channel {}", ch + 1));
                }
            });
        }
    });
    if let Some(e) = &p.error {
        ui.colored_label(RED, e);
    }
    let ch = view.channel.min(p.params.len().saturating_sub(1));
    let Some(params) = p.params.get(ch) else {
        ui.label("This plugin has no parameters.");
        return;
    };
    egui::ScrollArea::vertical().show(ui, |ui| {
        egui::Grid::new("params").striped(true).num_columns(3).show(ui, |ui| {
            for param in params {
                ui.label(&param.name);
                let mut v = param.current_value;
                let slider = if param.is_discrete && param.num_steps > 1 {
                    let steps = (param.num_steps - 1) as f32;
                    let mut s = (v * steps).round() as i32;
                    let txt = param.all_values.get(s as usize).cloned().unwrap_or_else(|| s.to_string());
                    let r = ui.add(egui::Slider::new(&mut s, 0..=param.num_steps - 1).text(txt));
                    v = s as f32 / steps;
                    r
                } else {
                    ui.add(egui::Slider::new(&mut v, 0.0..=1.0).show_value(false).text(&param.label))
                };
                if slider.changed() {
                    shared.send(Cmd::SetParam { plugin: i, channel: ch, param: param.idx as usize, value: v });
                }
                let target = SlotTarget { plugin: i, channel: ch, param: param.idx as usize };
                let slot = shared.persist.read().slot_for(target);
                match slot {
                    Some(s) => {
                        if ui.small_button(format!("Slot {}", s + 1)).on_hover_text("click to release the automation slot").clicked() {
                            shared.persist.write().slots[s] = None;
                        }
                    }
                    None if param.is_automatable => {
                        if ui.small_button("Automate").on_hover_text("bind to a free automation slot of the host").clicked() {
                            shared.persist.write().assign_slot(target);
                        }
                    }
                    None => {
                        ui.label("");
                    }
                }
                ui.end_row();
            }
        });
    });
}
