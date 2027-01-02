use crate::{dashboard::ServerRequest, localization};
use alvr_gui_common::theme;
use alvr_packets::{ClientConnectionsAction, PathValuePair};
use alvr_session::{
    ClientConnectionConfig, SessionConfig, generate_pairing_pin, normalize_pairing_pin,
};
use alvr_sockets::SERVER_PORT;
use eframe::{
    egui::{self, Frame, Layout, RichText, TextEdit, Ui, Window},
    emath::{Align, Align2},
    epaint::Color32,
};
use std::{
    collections::HashSet,
    time::{Duration, Instant},
};

const COPY_FEEDBACK_DURATION: Duration = Duration::from_secs(2);

pub struct PairingInfoPanel {
    pairing_pin: String,
    custom_pin_input: String,
    editing_pin: bool,
    pin_error: Option<String>,
    local_ips: Vec<String>,
    copy_feedback: Option<(String, Instant)>,
}

fn detect_local_ips() -> Vec<String> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        alvr_system_info::local_lan_ipv4s()
            .into_iter()
            .map(|ip| ip.to_string())
            .collect()
    }
    #[cfg(target_arch = "wasm32")]
    {
        Vec::new()
    }
}

fn format_pin_display(pin: &str) -> String {
    if pin.len() == 6 {
        format!("{} {}", &pin[..3], &pin[3..])
    } else if pin.is_empty() {
        "------".to_owned()
    } else {
        pin.to_owned()
    }
}

fn set_pairing_pin_request(pin: String) -> ServerRequest {
    ServerRequest::SetSessionValues(vec![PathValuePair {
        path: alvr_packets::parse_path("pairing_pin").unwrap(),
        value: serde_json::Value::String(pin),
    }])
}

impl PairingInfoPanel {
    pub fn new() -> Self {
        Self {
            pairing_pin: String::new(),
            custom_pin_input: String::new(),
            editing_pin: false,
            pin_error: None,
            local_ips: detect_local_ips(),
            copy_feedback: None,
        }
    }

    pub fn update_session(&mut self, session: &SessionConfig) {
        self.pairing_pin = session.pairing_pin.clone();
        if !self.editing_pin {
            self.custom_pin_input = session.pairing_pin.clone();
            self.pin_error = None;
        }
    }

    pub fn ui(&mut self, ui: &mut Ui) -> Option<ServerRequest> {
        let mut request = None;

        if let Some((_, timestamp)) = &self.copy_feedback
            && timestamp.elapsed() >= COPY_FEEDBACK_DURATION
        {
            self.copy_feedback = None;
        }

        Frame::group(ui.style())
            .fill(theme::SECTION_BG)
            .inner_margin(theme::FRAME_PADDING)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.add_space(theme::FRAME_TEXT_SPACING);
                    ui.heading(localization::ui_text("Direct phone pairing (IP + PIN)"));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if let Some((feedback, _)) = &self.copy_feedback {
                            ui.colored_label(theme::OK_GREEN, feedback);
                        }
                    });
                });

                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.add_space(theme::FRAME_TEXT_SPACING);
                    ui.label(
                        RichText::new(localization::pairing_guide_text(SERVER_PORT))
                            .color(Color32::LIGHT_GRAY),
                    );
                });

                ui.add_space(8.0);

                Frame::group(ui.style())
                    .fill(theme::DARKER_BG)
                    .inner_margin(egui::vec2(15.0, 12.0))
                    .show(ui, |ui| {
                        // Server LAN IP row
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(localization::ui_text("PC LAN IP:")).size(15.0));
                            let primary_ip = self
                                .local_ips
                                .first()
                                .cloned()
                                .unwrap_or_else(|| localization::ui_text("No LAN IP detected"));
                            ui.label(
                                RichText::new(&primary_ip)
                                    .monospace()
                                    .strong()
                                    .size(20.0)
                                    .color(theme::ACCENT),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui.button(localization::ui_text("Refresh IP")).clicked() {
                                    self.local_ips = detect_local_ips();
                                }
                                if let Some(ip) = self.local_ips.first().cloned()
                                    && ui.button(localization::ui_text("Copy IP")).clicked()
                                {
                                    ui.ctx().copy_text(ip.clone());
                                    self.copy_feedback = Some((
                                        localization::copied_ip_feedback(&ip),
                                        Instant::now(),
                                    ));
                                }
                            });
                        });

                        if self.local_ips.len() > 1 {
                            ui.add_space(4.0);
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    RichText::new(localization::ui_text("Other adapter IPs:"))
                                        .size(12.5)
                                        .color(Color32::GRAY),
                                );
                                for alt_ip in self.local_ips.iter().skip(1).cloned() {
                                    if ui
                                        .small_button(RichText::new(&alt_ip).monospace())
                                        .clicked()
                                    {
                                        ui.ctx().copy_text(alt_ip.clone());
                                        self.copy_feedback = Some((
                                            localization::copied_ip_feedback(&alt_ip),
                                            Instant::now(),
                                        ));
                                    }
                                }
                            });
                        }

                        ui.add_space(8.0);
                        ui.separator();
                        ui.add_space(8.0);

                        // Pairing PIN row
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(localization::ui_text("Pairing PIN:")).size(15.0),
                            );
                            if self.editing_pin {
                                ui.add(
                                    TextEdit::singleline(&mut self.custom_pin_input)
                                        .desired_width(110.0)
                                        .char_limit(alvr_session::PAIRING_PIN_LENGTH)
                                        .hint_text(localization::ui_text("6 digits")),
                                );
                                if ui.button(localization::ui_text("Save PIN")).clicked() {
                                    match normalize_pairing_pin(&self.custom_pin_input) {
                                        Ok(pin) => {
                                            self.pairing_pin = pin.clone();
                                            self.custom_pin_input = pin.clone();
                                            self.editing_pin = false;
                                            self.pin_error = None;
                                            self.copy_feedback = Some((
                                                localization::ui_text("PIN updated"),
                                                Instant::now(),
                                            ));
                                            request = Some(set_pairing_pin_request(pin));
                                        }
                                        Err(err) => {
                                            self.pin_error = Some(err);
                                        }
                                    }
                                }
                                if ui.button(localization::ui_text("Cancel")).clicked() {
                                    self.editing_pin = false;
                                    self.custom_pin_input = self.pairing_pin.clone();
                                    self.pin_error = None;
                                }
                            } else {
                                ui.label(
                                    RichText::new(format_pin_display(&self.pairing_pin))
                                        .monospace()
                                        .strong()
                                        .size(22.0)
                                        .color(theme::OK_GREEN),
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if ui.button(localization::ui_text("Custom PIN")).clicked() {
                                        self.editing_pin = true;
                                        self.custom_pin_input = self.pairing_pin.clone();
                                        self.pin_error = None;
                                    }
                                    if ui.button(localization::ui_text("Refresh PIN")).clicked() {
                                        let new_pin = generate_pairing_pin();
                                        self.pairing_pin = new_pin.clone();
                                        self.custom_pin_input = new_pin.clone();
                                        self.pin_error = None;
                                        self.copy_feedback = Some((
                                            localization::ui_text("New PIN generated"),
                                            Instant::now(),
                                        ));
                                        request = Some(set_pairing_pin_request(new_pin));
                                    }
                                    if !self.pairing_pin.is_empty()
                                        && ui.button(localization::ui_text("Copy PIN")).clicked()
                                    {
                                        ui.ctx().copy_text(self.pairing_pin.clone());
                                        self.copy_feedback = Some((
                                            localization::ui_text("PIN copied"),
                                            Instant::now(),
                                        ));
                                    }
                                });
                            }
                        });

                        if let Some(err) = &self.pin_error {
                            ui.add_space(4.0);
                            ui.colored_label(theme::KO_RED, err);
                        }
                    });
            });

        request
    }
}

pub struct TrustConfirmationOverlay {
    notified_pending_trust: HashSet<String>,
}

impl TrustConfirmationOverlay {
    pub fn new() -> Self {
        Self {
            notified_pending_trust: HashSet::new(),
        }
    }

    pub fn ui(&mut self, ui: &Ui, session: Option<&SessionConfig>) -> Option<ServerRequest> {
        if let Some((hostname, data)) = first_pending_trust_client(session) {
            if self.notified_pending_trust.insert(hostname.clone()) {
                ui.ctx()
                    .send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(
                        egui::UserAttentionType::Informational,
                    ));
            }
            trust_confirmation_popup(ui, &hostname, &data)
        } else {
            self.notified_pending_trust.clear();
            None
        }
    }
}

fn first_pending_trust_client(
    session: Option<&SessionConfig>,
) -> Option<(String, ClientConnectionConfig)> {
    let session = session?;
    let mut pending: Vec<_> = session
        .client_connections
        .iter()
        .filter(|(_, data)| !data.trusted)
        .map(|(hostname, data)| (hostname.clone(), data.clone()))
        .collect();
    pending.sort_by(|(a, _), (b, _)| a.cmp(b));
    pending.into_iter().next()
}

fn trust_confirmation_popup(
    ui: &Ui,
    hostname: &str,
    data: &ClientConnectionConfig,
) -> Option<ServerRequest> {
    let mut request = None;

    Window::new(localization::ui_text("Trust new device?"))
        .anchor(Align2::CENTER_CENTER, (0.0, 0.0))
        .resizable(false)
        .collapsible(false)
        .default_width(420.0)
        .max_width(440.0)
        .show(ui.ctx(), |ui| {
            ui.add_space(6.0);
            ui.label(
                RichText::new(localization::ui_text(
                    "A new device passed the 6-digit PIN check and is requesting trust with this PC:",
                ))
                .size(14.5),
            );
            ui.add_space(10.0);

            Frame::group(ui.style())
                .fill(theme::DARKER_BG)
                .inner_margin(egui::vec2(12.0, 10.0))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(format!(
                            "{}{}",
                            localization::ui_text("Device name:"),
                            data.display_name
                        ))
                        .strong()
                        .size(15.0),
                    );
                    ui.label(format!("{}{hostname}", localization::ui_text("Device ID:")));
                    ui.label(format!(
                        "{}{}",
                        localization::ui_text("Device IP:"),
                        data.current_ip.map_or_else(
                            || localization::ui_text("Unknown IP"),
                            |ip| ip.to_string()
                        )
                    ));
                });

            ui.add_space(8.0);
            ui.label(
                RichText::new(localization::ui_text(
                    "After clicking Trust, this device will connect directly without requiring a PIN.",
                ))
                .size(12.5)
                .color(Color32::LIGHT_GRAY),
            );
            ui.add_space(12.0);

            ui.columns(2, |columns| {
                columns[0].with_layout(Layout::top_down_justified(Align::Center), |ui| {
                    if ui.button(localization::ui_text("Reject")).clicked() {
                        request = Some(ServerRequest::UpdateClientList {
                            hostname: hostname.to_owned(),
                            action: ClientConnectionsAction::RemoveEntry,
                        });
                    }
                });
                columns[1].with_layout(Layout::top_down_justified(Align::Center), |ui| {
                    if ui
                        .button(
                            RichText::new(localization::ui_text("Trust this device"))
                                .strong()
                                .color(theme::OK_GREEN),
                        )
                        .clicked()
                    {
                        request = Some(ServerRequest::UpdateClientList {
                            hostname: hostname.to_owned(),
                            action: ClientConnectionsAction::Trust,
                        });
                    }
                });
            });
        });

    request
}
