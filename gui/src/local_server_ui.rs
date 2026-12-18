//! "Connect a phone (Home Wi-Fi)" modal for a co-located desktop server:
//! creates per-device logins in `local-server/people/` and renders a scannable
//! `localbeat://connect?...` QR code for the LocalBeat Android app.

use std::sync::mpsc::{Receiver, Sender, channel};

use eframe::egui::{self, Color32, CornerRadius, Pos2, Rect, RichText, Vec2};
use localbeat_core::config::Settings;
use localbeat_core::local_server::{self, LocalServerConfig};
use localbeat_engine::local_server as engine_local;
use qrcode::{Color as QrColor, QrCode};

use crate::theme;

enum Msg {
    LanRestarted(Result<LocalServerConfig, String>),
}

pub struct LocalPhoneModal {
    pub open: bool,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    lan_ip: String,
    device_name: String,
    devices: Vec<String>,
    active_qr: Option<(String, String)>, // (device_name, secret)
    copied: bool,
    busy: bool,
    error: Option<String>,
}

impl LocalPhoneModal {
    pub fn new() -> Self {
        let (tx, rx) = channel();
        LocalPhoneModal {
            open: false,
            tx,
            rx,
            lan_ip: String::new(),
            device_name: "my-phone".into(),
            devices: Vec::new(),
            active_qr: None,
            copied: false,
            busy: false,
            error: None,
        }
    }

    pub fn open(&mut self, s: &Settings) {
        self.open = true;
        self.error = None;
        self.copied = false;
        if self.lan_ip.trim().is_empty() {
            self.lan_ip = engine_local::detect_lan_ip().unwrap_or_else(|| "192.168.1.10".into());
        }
        self.devices = local_server::list_devices(s);
    }

    pub fn poll(&mut self, s: &Settings) {
        while let Ok(msg) = self.rx.try_recv() {
            self.busy = false;
            match msg {
                Msg::LanRestarted(Ok(_)) => {
                    self.devices = local_server::list_devices(s);
                    self.error = None;
                }
                Msg::LanRestarted(Err(e)) => self.error = Some(e),
            }
        }
    }

    pub fn show(&mut self, ctx: &egui::Context, s: &Settings) {
        if !self.open {
            return;
        }
        let mut open = self.open;
        egui::Window::new("Connect a phone (Home Wi-Fi)")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .fixed_size([560.0, 0.0])
            .show(ctx, |ui| self.body(ui, ctx, s));
        if !open && !self.busy {
            self.open = false;
        }
    }

    fn body(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, s: &Settings) {
        let p = theme::pal(ui);
        let cfg = local_server::load_config(s);

        ui.label(
            RichText::new("Connect LocalBeat on your phone while on the same home Wi-Fi network.")
                .color(p.dim),
        );
        ui.add_space(8.0);

        if !cfg.lan_access {
            theme::card(ui).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.colored_label(
                    theme::WARN,
                    "Home Wi-Fi access is currently off (server is listening on this computer only).",
                );
                ui.add_space(6.0);
                if self.busy {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Enabling home Wi-Fi access and restarting server…");
                    });
                } else if theme::button(
                    ui,
                    Some(theme::Icon::Server),
                    "Enable home Wi-Fi access & restart",
                    theme::Kind::Primary,
                )
                .clicked()
                {
                    self.busy = true;
                    let s = s.clone();
                    let mut next = cfg.clone();
                    next.lan_access = true;
                    let (tx, ctx) = (self.tx.clone(), ctx.clone());
                    std::thread::spawn(move || {
                        let res = engine_local::restart(&s, &next)
                            .map(|()| next)
                            .map_err(|e| format!("{e:#}"));
                        let _ = tx.send(Msg::LanRestarted(res));
                        ctx.request_repaint();
                    });
                }
            });
            ui.add_space(10.0);
        }

        ui.horizontal(|ui| {
            ui.add_sized([115.0, 24.0], egui::Label::new(RichText::new("This computer's IP").color(p.dim)));
            ui.add(egui::TextEdit::singleline(&mut self.lan_ip).desired_width(180.0));
            if ui.small_button("Detect").clicked() {
                if let Some(ip) = engine_local::detect_lan_ip() {
                    self.lan_ip = ip;
                }
            }
            ui.label(RichText::new(format!("port {}", cfg.port)).small().color(p.faint));
        });
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.add_sized([115.0, 24.0], egui::Label::new(RichText::new("Phone name").color(p.dim)));
            ui.add(egui::TextEdit::singleline(&mut self.device_name).desired_width(180.0).hint_text("e.g. my-phone"));
            if ui
                .add_enabled_ui(!self.device_name.trim().is_empty(), |ui| {
                    theme::button(ui, None, "Create login & QR", theme::Kind::Primary)
                })
                .inner
                .clicked()
            {
                match local_server::add_device(s, &cfg, &self.device_name) {
                    Ok((dev, secret)) => {
                        self.devices = local_server::list_devices(s);
                        self.active_qr = Some((dev, secret));
                        self.copied = false;
                        self.error = None;
                    }
                    Err(e) => self.error = Some(format!("{e:#}")),
                }
            }
        });

        if let Some(err) = &self.error {
            ui.add_space(6.0);
            ui.colored_label(theme::ERR, err);
        }

        if let Some((dev, secret)) = self.active_qr.clone() {
            let ip = self.lan_ip.trim();
            let uri = local_server::connect_uri(if ip.is_empty() { "127.0.0.1" } else { ip }, cfg.port, &dev, &secret);
            ui.add_space(10.0);
            ui.separator();
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                draw_qr(ui, &uri, 180.0);
                ui.add_space(14.0);
                ui.vertical(|ui| {
                    ui.label(RichText::new(format!("Device: {dev}")).font(theme::medium(15.0)).color(p.text));
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("Open the camera or LocalBeat on your phone to scan this QR code, or copy the link.")
                            .small()
                            .color(p.dim),
                    );
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(format!("Server: http://{}:{} (user {})", if ip.is_empty() { "127.0.0.1" } else { ip }, cfg.port, cfg.owner_user))
                            .small()
                            .color(p.faint),
                    );
                    ui.add_space(10.0);
                    if theme::button(
                        ui,
                        None,
                        if self.copied { "Copied!" } else { "Copy connect link" },
                        theme::Kind::Secondary,
                    )
                    .clicked()
                    {
                        ctx.copy_text(uri.clone());
                        self.copied = true;
                    }
                });
            });
        }

        let other_devices: Vec<String> = self
            .devices
            .iter()
            .filter(|d| *d != &cfg.studio_device)
            .cloned()
            .collect();
        if !other_devices.is_empty() {
            ui.add_space(10.0);
            ui.separator();
            ui.add_space(6.0);
            ui.label(RichText::new("Phones & devices on this server").font(theme::medium(13.0)).color(p.dim));
            ui.add_space(4.0);
            let mut to_remove: Option<String> = None;
            egui::ScrollArea::vertical().max_height(130.0).show(ui, |ui| {
                for dev in &other_devices {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(dev).color(p.text));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if theme::button(ui, None, "Remove", theme::Kind::Secondary).clicked() {
                                to_remove = Some(dev.clone());
                            }
                        });
                    });
                }
            });
            if let Some(dev) = to_remove {
                match local_server::remove_device(s, &cfg, &dev) {
                    Ok(()) => {
                        if self.active_qr.as_ref().is_some_and(|(d, _)| d == &dev) {
                            self.active_qr = None;
                        }
                        self.devices = local_server::list_devices(s);
                    }
                    Err(e) => self.error = Some(format!("{e:#}")),
                }
            }
        }
    }
}

fn draw_qr(ui: &mut egui::Ui, data: &str, size: f32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(8), Color32::WHITE);
    let Ok(code) = QrCode::new(data.as_bytes()) else {
        return;
    };
    let width = code.width();
    let quiet = 3usize;
    let total = (width + quiet * 2) as f32;
    let cell = size / total;
    for y in 0..width {
        for x in 0..width {
            if code[(x, y)] == QrColor::Dark {
                let min = Pos2::new(
                    rect.left() + (x + quiet) as f32 * cell,
                    rect.top() + (y + quiet) as f32 * cell,
                );
                let max = Pos2::new(min.x + cell.ceil(), min.y + cell.ceil());
                painter.rect_filled(Rect::from_min_max(min, max), CornerRadius::ZERO, Color32::BLACK);
            }
        }
    }
}
