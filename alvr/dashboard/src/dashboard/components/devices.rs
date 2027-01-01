use crate::dashboard::ServerRequest;
use alvr_common::ConnectionState;
use alvr_gui_common::theme::{self, log_colors};
use alvr_packets::{ClientConnectionsAction, PathValuePair};
use alvr_session::{
    ClientConnectionConfig, SessionConfig, generate_pairing_pin, normalize_pairing_pin,
};
use alvr_sockets::{SERVER_PORT, WIRED_CLIENT_HOSTNAME};
use eframe::{
    egui::{self, Frame, Grid, Layout, ProgressBar, RichText, TextEdit, Ui, Window},
    emath::{Align, Align2},
    epaint::Color32,
};
use std::time::{Duration, Instant};

const COPY_FEEDBACK_DURATION: Duration = Duration::from_secs(2);

struct EditPopupState {
    new_devices: bool,
    hostname: String,
    ips: Vec<String>,
}

pub struct DevicesTab {
    new_devices: Option<Vec<(String, ClientConnectionConfig)>>,
    trusted_devices: Option<Vec<(String, ClientConnectionConfig)>>,
    edit_popup_state: Option<EditPopupState>,
    adb_download_progress: Option<f32>,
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

impl DevicesTab {
    pub fn new() -> Self {
        Self {
            new_devices: None,
            trusted_devices: None,
            edit_popup_state: None,
            adb_download_progress: None,
            pairing_pin: String::new(),
            custom_pin_input: String::new(),
            editing_pin: false,
            pin_error: None,
            local_ips: detect_local_ips(),
            copy_feedback: None,
        }
    }

    pub fn update_client_list(&mut self, session: &SessionConfig) {
        let (trusted_clients, untrusted_clients) =
            session
                .client_connections
                .clone()
                .into_iter()
                .partition::<Vec<_>, _>(|(_, data)| data.trusted);

        self.trusted_devices = Some(trusted_clients);
        self.new_devices = Some(untrusted_clients);
        self.pairing_pin = session.pairing_pin.clone();
        if !self.editing_pin {
            self.custom_pin_input = session.pairing_pin.clone();
            self.pin_error = None;
        }
    }

    pub fn update_adb_download_progress(&mut self, progress: f32) {
        self.adb_download_progress = Some(progress);
    }

    pub fn ui(&mut self, ui: &mut Ui, connected_to_server: bool) -> Vec<ServerRequest> {
        let mut requests = vec![];

        if self.new_devices.is_none() {
            requests.push(ServerRequest::GetSession);
        }

        if !connected_to_server {
            Frame::group(ui.style())
                .inner_margin(theme::FRAME_PADDING)
                .fill(log_colors::WARNING_LIGHT)
                .show(ui, |ui| {
                    Grid::new(0).num_columns(2).show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.add_space(theme::FRAME_TEXT_SPACING);
                            ui.heading(
                                RichText::new(
                                    "ALVR 需要先启动 SteamVR！未启动时手机无法连接串流。",
                                )
                                .color(Color32::BLACK)
                                .size(16.0),
                            );
                        });

                        #[cfg(not(target_arch = "wasm32"))]
                        ui.with_layout(Layout::right_to_left(eframe::emath::Align::Center), |ui| {
                            if ui.button("启动 SteamVR").clicked() {
                                crate::steamvr_launcher::LAUNCHER.lock().launch_steamvr();
                            }
                        });
                    })
                });
        }

        ui.add_space(theme::FRAME_PADDING);

        if let Some(request) = self.pairing_info_section(ui) {
            requests.push(request);
        }

        ui.add_space(theme::FRAME_PADDING);

        ui.vertical_centered_justified(|ui| {
            if let Some(clients) = &mut self.trusted_devices
                && let Some(request) = wired_client_section(
                    ui,
                    clients
                        .iter()
                        .find(|(hostname, _)| hostname == WIRED_CLIENT_HOSTNAME),
                    self.adb_download_progress,
                )
            {
                requests.push(request);
            }

            ui.add_space(theme::FRAME_PADDING);

            if let Some(clients) = &self.new_devices
                && !clients.is_empty()
                && let Some(request) = new_clients_section(ui, clients)
            {
                requests.push(request);
                ui.add_space(theme::FRAME_PADDING);
            }

            if let Some(clients) = &mut self.trusted_devices
                && let Some(request) = trusted_clients_section(
                    ui,
                    clients
                        .iter()
                        .filter(|(hostname, _)| hostname != WIRED_CLIENT_HOSTNAME)
                        .collect::<Vec<_>>()
                        .as_slice(),
                    &mut self.edit_popup_state,
                )
            {
                requests.push(request);
            }
        });

        if let Some(mut state) = self.edit_popup_state.take() {
            Window::new("Edit connection")
                .anchor(Align2::CENTER_CENTER, (0.0, 0.0))
                .resizable(false)
                .collapsible(false)
                .show(ui.ctx(), |ui| {
                    ui.add_space(5.0);

                    ui.columns(2, |ui| {
                        ui[0].horizontal(|ui| {
                            ui.add_space(5.0);
                            ui.label("Hostname:");
                        });
                        ui[1].add_enabled(
                            state.new_devices,
                            TextEdit::singleline(&mut state.hostname),
                        );

                        ui[0].horizontal(|ui| {
                            ui.add_space(5.0);
                            ui.label("IP Addresses:");
                        });
                        for address in &mut state.ips {
                            ui[1].text_edit_singleline(address);
                        }
                        if ui[1].button("Add new").clicked() {
                            state.ips.push("192.168.X.X".into());
                        }
                    });

                    ui.columns(2, |ui| {
                        if ui[0].button("Cancel").clicked() {
                            return;
                        }

                        if ui[1].button("Save").clicked() {
                            let manual_ips =
                                state.ips.iter().filter_map(|s| s.parse().ok()).collect();

                            if state.new_devices {
                                requests.push(ServerRequest::UpdateClientList {
                                    hostname: state.hostname,
                                    action: ClientConnectionsAction::AddIfMissing {
                                        trusted: true,
                                        manual_ips,
                                    },
                                });
                            } else {
                                requests.push(ServerRequest::UpdateClientList {
                                    hostname: state.hostname,
                                    action: ClientConnectionsAction::SetManualIps(manual_ips),
                                });
                            }
                        } else {
                            self.edit_popup_state = Some(state);
                        }
                    })
                });
        }

        requests
    }

    fn pairing_info_section(&mut self, ui: &mut Ui) -> Option<ServerRequest> {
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
                    ui.heading("手机直连配对（IP + PIN 码）");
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
                        RichText::new(format!(
                            "首次配对：手机先填写下方电脑 IP（端口 {SERVER_PORT}）→ 弹窗输入 6 位 PIN 码 → 电脑弹出确认点击“信任”；信任后以后直连不再依赖 PIN 码。"
                        ))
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
                            ui.label(RichText::new("电脑局域网 IP：").size(15.0));
                            let primary_ip = self
                                .local_ips
                                .first()
                                .cloned()
                                .unwrap_or_else(|| "未检测到局域网 IP".to_owned());
                            ui.label(
                                RichText::new(&primary_ip)
                                    .monospace()
                                    .strong()
                                    .size(20.0)
                                    .color(theme::ACCENT),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui.button("刷新 IP").clicked() {
                                    self.local_ips = detect_local_ips();
                                }
                                if let Some(ip) = self.local_ips.first().cloned()
                                    && ui.button("复制 IP").clicked()
                                {
                                    ui.ctx().copy_text(ip.clone());
                                    self.copy_feedback =
                                        Some((format!("已复制 IP：{ip}"), Instant::now()));
                                }
                            });
                        });

                        if self.local_ips.len() > 1 {
                            ui.add_space(4.0);
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    RichText::new("其他网卡 IP：")
                                        .size(12.5)
                                        .color(Color32::GRAY),
                                );
                                for alt_ip in self.local_ips.iter().skip(1).cloned() {
                                    if ui
                                        .small_button(RichText::new(&alt_ip).monospace())
                                        .clicked()
                                    {
                                        ui.ctx().copy_text(alt_ip.clone());
                                        self.copy_feedback =
                                            Some((format!("已复制 IP：{alt_ip}"), Instant::now()));
                                    }
                                }
                            });
                        }

                        ui.add_space(8.0);
                        ui.separator();
                        ui.add_space(8.0);

                        // Pairing PIN row
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("配对 PIN 码：").size(15.0));
                            if self.editing_pin {
                                ui.add(
                                    TextEdit::singleline(&mut self.custom_pin_input)
                                        .desired_width(110.0)
                                        .char_limit(alvr_session::PAIRING_PIN_LENGTH)
                                        .hint_text("6 位数字"),
                                );
                                if ui.button("保存 PIN").clicked() {
                                    match normalize_pairing_pin(&self.custom_pin_input) {
                                        Ok(pin) => {
                                            self.pairing_pin = pin.clone();
                                            self.custom_pin_input = pin.clone();
                                            self.editing_pin = false;
                                            self.pin_error = None;
                                            self.copy_feedback =
                                                Some(("已更新 PIN 码".to_owned(), Instant::now()));
                                            request = Some(set_pairing_pin_request(pin));
                                        }
                                        Err(err) => {
                                            self.pin_error = Some(err);
                                        }
                                    }
                                }
                                if ui.button("取消").clicked() {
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
                                    if ui.button("自定义 PIN").clicked() {
                                        self.editing_pin = true;
                                        self.custom_pin_input = self.pairing_pin.clone();
                                        self.pin_error = None;
                                    }
                                    if ui.button("刷新 PIN").clicked() {
                                        let new_pin = generate_pairing_pin();
                                        self.pairing_pin = new_pin.clone();
                                        self.custom_pin_input = new_pin.clone();
                                        self.pin_error = None;
                                        self.copy_feedback =
                                            Some(("已生成新 PIN 码".to_owned(), Instant::now()));
                                        request = Some(set_pairing_pin_request(new_pin));
                                    }
                                    if !self.pairing_pin.is_empty() && ui.button("复制 PIN").clicked()
                                    {
                                        ui.ctx().copy_text(self.pairing_pin.clone());
                                        self.copy_feedback =
                                            Some(("已复制 PIN 码".to_owned(), Instant::now()));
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

fn wired_client_section(
    ui: &mut Ui,
    maybe_client: Option<&(String, ClientConnectionConfig)>,
    adb_download_progress: Option<f32>,
) -> Option<ServerRequest> {
    let mut request = None;

    Frame::group(ui.style())
        .fill(theme::SECTION_BG)
        .inner_margin(egui::vec2(
            theme::FRAME_PADDING + theme::FRAME_TEXT_SPACING,
            theme::FRAME_PADDING,
        ))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                Grid::new("wired-client")
                    .num_columns(2)
                    .spacing(egui::vec2(8.0, 8.0))
                    .show(ui, |ui| {
                        ui.heading("有线连接（USB ADB）");
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let mut wired = maybe_client.is_some();

                            if alvr_gui_common::switch(ui, &mut wired).changed() {
                                if wired {
                                    request = Some(ServerRequest::UpdateClientList {
                                        hostname: WIRED_CLIENT_HOSTNAME.to_owned(),
                                        action: ClientConnectionsAction::AddIfMissing {
                                            trusted: true,
                                            manual_ips: Vec::new(),
                                        },
                                    });
                                } else {
                                    request = Some(ServerRequest::UpdateClientList {
                                        hostname: WIRED_CLIENT_HOSTNAME.to_owned(),
                                        action: ClientConnectionsAction::RemoveEntry,
                                    });
                                }
                            }
                            ui.horizontal(|ui| {
                                ui.add_space(theme::FRAME_TEXT_SPACING);
                            });
                        });
                        ui.end_row();

                        if let Some(progress) = adb_download_progress.filter(|p| *p < 1.0) {
                            ui.horizontal(|ui| {
                                ui.label("ADB download progress");
                            });
                            ui.horizontal(|ui| {
                                ui.add(ProgressBar::new(progress).animate(true).show_percentage());
                            });
                            ui.end_row();
                        } else if let Some((_, data)) = maybe_client {
                            ui.horizontal(|ui| {
                                ui.label(&data.display_name);
                            });
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                connection_label(ui, &data.connection_state);
                            });
                            ui.end_row();
                        }
                    });
            });
        });

    request
}

fn new_clients_section(
    ui: &mut Ui,
    clients: &[(String, ClientConnectionConfig)],
) -> Option<ServerRequest> {
    let mut request = None;

    Frame::group(ui.style())
        .inner_margin(theme::FRAME_PADDING)
        .fill(theme::SECTION_BG)
        .show(ui, |ui| {
            ui.vertical_centered_justified(|ui| {
                ui.horizontal(|ui| {
                    ui.add_space(theme::FRAME_TEXT_SPACING);
                    ui.heading("待信任的新设备");

                    // Extend to the right
                    ui.with_layout(Layout::right_to_left(Align::Center), |_| ());
                });
            });
            for (hostname, data) in clients {
                Frame::group(ui.style())
                    .fill(theme::DARKER_BG)
                    .inner_margin(egui::vec2(15.0, 12.0))
                    .show(ui, |ui| {
                        Grid::new(format!("{hostname}-new-clients"))
                            .num_columns(2)
                            .spacing(egui::vec2(8.0, 8.0))
                            .show(ui, |ui| {
                                ui.vertical(|ui| {
                                    ui.label(RichText::new(&data.display_name).strong());
                                    ui.label(format!(
                                        "{hostname}: {}",
                                        data.current_ip.map_or_else(
                                            || "未知 IP".into(),
                                            |ip| ip.to_string()
                                        ),
                                    ));
                                });
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if ui.button("拒绝").clicked() {
                                        request = Some(ServerRequest::UpdateClientList {
                                            hostname: hostname.clone(),
                                            action: ClientConnectionsAction::RemoveEntry,
                                        });
                                    }
                                    if ui
                                        .button(RichText::new("信任").color(theme::OK_GREEN))
                                        .clicked()
                                    {
                                        request = Some(ServerRequest::UpdateClientList {
                                            hostname: hostname.clone(),
                                            action: ClientConnectionsAction::Trust,
                                        });
                                    }
                                });
                                ui.end_row();
                            });
                    });
            }
        });

    request
}

fn trusted_clients_section(
    ui: &mut Ui,
    clients: &[&(String, ClientConnectionConfig)],
    edit_popup_state: &mut Option<EditPopupState>,
) -> Option<ServerRequest> {
    let mut request = None;

    Frame::group(ui.style())
        .fill(theme::SECTION_BG)
        .inner_margin(theme::FRAME_PADDING)
        .show(ui, |ui| {
            Grid::new(0).num_columns(2).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.add_space(theme::FRAME_TEXT_SPACING);
                    ui.heading("已信任的无线设备");
                });

                ui.with_layout(Layout::right_to_left(eframe::emath::Align::Center), |ui| {
                    if ui.button("手动添加设备").clicked() {
                        *edit_popup_state = Some(EditPopupState {
                            hostname: "XXXX.client.local.".into(),
                            new_devices: true,
                            ips: Vec::new(),
                        });
                    }
                });
            });

            for (hostname, data) in clients {
                Frame::group(ui.style())
                    .fill(theme::DARKER_BG)
                    .inner_margin(egui::vec2(15.0, 12.0))
                    .show(ui, |ui| {
                        Grid::new(format!("{hostname}-clients"))
                            .num_columns(2)
                            .spacing(egui::vec2(8.0, 8.0))
                            .show(ui, |ui| {
                                ui.label(&data.display_name);
                                ui.horizontal(|ui| {
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        connection_label(ui, &data.connection_state)
                                    });
                                });

                                ui.end_row();

                                ui.label(format!(
                                    "{hostname}: {}",
                                    data.current_ip
                                        .map_or_else(|| "Unknown IP".into(), |ip| ip.to_string()),
                                ));
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if ui.button("移除").clicked() {
                                        request = Some(ServerRequest::UpdateClientList {
                                            hostname: hostname.clone(),
                                            action: ClientConnectionsAction::RemoveEntry,
                                        });
                                    }
                                    if ui.button("编辑").clicked() {
                                        *edit_popup_state = Some(EditPopupState {
                                            new_devices: false,
                                            hostname: hostname.to_owned(),
                                            ips: data
                                                .manual_ips
                                                .iter()
                                                .map(|addr| addr.to_string())
                                                .collect::<Vec<String>>(),
                                        });
                                    }
                                });
                            });
                    });
            }
        });

    request
}

fn connection_label(ui: &mut Ui, connection_state: &ConnectionState) {
    match connection_state {
        ConnectionState::Disconnected => ui.colored_label(Color32::GRAY, "未连接"),
        ConnectionState::Connecting => ui.colored_label(log_colors::WARNING_LIGHT, "连接中"),
        ConnectionState::Connected => ui.colored_label(theme::OK_GREEN, "已连接"),
        ConnectionState::Streaming => ui.colored_label(theme::OK_GREEN, "串流中"),
        ConnectionState::Disconnecting => {
            ui.colored_label(log_colors::WARNING_LIGHT, "断开中")
        }
    };
}
