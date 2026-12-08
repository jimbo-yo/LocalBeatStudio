//! The Phone tab: manage Kept albums and playlists for your devices through
//! the music server (`localbeatKept`, ADR-0002). Replaces the legacy USB/Wi-Fi
//! Phone Sync pipeline.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::mpsc::{Receiver, channel};

use eframe::egui::{self, Color32, RichText};
use localbeat_core::config::{Prefs, ServerPrefs, Settings};
use localbeat_core::subsonic::{self, DeviceKept, DeviceSummary, KeptOp, Subsonic};

#[derive(Clone)]
struct AlbumRow {
    /// Shared album ID (`"a" + sha1(...)`), matching the phone app (`Library.kt`).
    id: String,
    title: String,
    artist: String,
    year: u16,
    song_count: u64,
    duration_secs: u64,
    genres: String,
    moods: String,
}

impl AlbumRow {
    /// Estimated 160 kbps Opus size in bytes (`20 KB/s`).
    fn est_bytes(&self) -> u64 {
        self.duration_secs * 20_000
    }
}

#[derive(Clone)]
struct PlaylistRow {
    id: String,
    name: String,
    owner: String,
    song_count: u64,
    duration_secs: u64,
}

impl PlaylistRow {
    fn est_bytes(&self) -> u64 {
        self.duration_secs * 20_000
    }
}

struct Loaded {
    devices: Vec<DeviceSummary>,
    selected_device: String,
    albums: Vec<AlbumRow>,
    playlists: Vec<PlaylistRow>,
    server_kept: DeviceKept,
}

enum Msg {
    Loaded(Result<Loaded, String>),
    Switched(Result<DeviceKept, String>),
    Saved(Result<(DeviceKept, Vec<DeviceSummary>), String>),
}

#[derive(PartialEq, Clone, Copy)]
enum Kind {
    Albums,
    Playlists,
}

#[derive(PartialEq, Clone, Copy)]
enum Show {
    All,
    Kept,
    NotKept,
    Changes,
}

const GREEN: Color32 = crate::theme::OK;
const AMBER: Color32 = crate::theme::WARN;

pub struct PhoneTab {
    loaded: Option<Loaded>,
    wanted_albums: BTreeSet<String>,
    wanted_playlists: BTreeSet<String>,
    kind: Kind,
    show: Show,
    search: String,
    rx: Option<Receiver<Msg>>,
    busy: bool,
    status: String,
    error: Option<String>,
    notice: Option<String>,
    auto_loaded: bool,
}

fn fmt_bytes(b: u64) -> String {
    let b = b as f64;
    if b >= 1e9 {
        format!("{:.1} GB", b / 1e9)
    } else if b >= 1e6 {
        format!("{:.0} MB", b / 1e6)
    } else if b >= 1e3 {
        format!("{:.0} KB", b / 1e3)
    } else {
        format!("{b:.0} B")
    }
}

fn parse_albums(raw: Vec<serde_json::Value>) -> Vec<AlbumRow> {
    let mut by_id: BTreeMap<String, AlbumRow> = BTreeMap::new();
    for v in raw {
        let title = v["name"].as_str().unwrap_or("").trim().to_string();
        if title.is_empty() {
            continue;
        }
        let artist = v["artist"].as_str().unwrap_or("Unknown artist").trim().to_string();
        let mbid = v["musicBrainzId"].as_str().unwrap_or("");
        let id = subsonic::shared_album_id(mbid, &artist, &title);
        let year = v["originalReleaseDate"]["year"]
            .as_u64()
            .or_else(|| v["year"].as_u64())
            .unwrap_or(0) as u16;
        let song_count = v["songCount"].as_u64().unwrap_or(0);
        let duration_secs = v["duration"].as_u64().unwrap_or(0);
        let genres = v["genres"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|g| g["name"].as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| v["genre"].as_str().unwrap_or("").to_string());
        let moods = v["moods"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|m| m.as_str().or_else(|| m["name"].as_str()))
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        by_id.entry(id.clone()).or_insert(AlbumRow {
            id,
            title,
            artist,
            year,
            song_count,
            duration_secs,
            genres,
            moods,
        });
    }
    let mut out: Vec<AlbumRow> = by_id.into_values().collect();
    out.sort_by(|a, b| {
        a.artist
            .to_lowercase()
            .cmp(&b.artist.to_lowercase())
            .then_with(|| a.year.cmp(&b.year))
            .then_with(|| a.title.to_lowercase().cmp(&b.title.to_lowercase()))
    });
    out
}

fn parse_playlists(raw: Vec<serde_json::Value>) -> Vec<PlaylistRow> {
    let mut out: Vec<PlaylistRow> = raw
        .into_iter()
        .filter_map(|v| {
            let id = v["id"].as_str()?.to_string();
            let name = v["name"].as_str().unwrap_or("Playlist").to_string();
            let owner = v["owner"].as_str().unwrap_or("").to_string();
            let song_count = v["songCount"].as_u64().unwrap_or(0);
            let duration_secs = v["duration"].as_u64().unwrap_or(0);
            Some(PlaylistRow { id, name, owner, song_count, duration_secs })
        })
        .collect();
    out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    out
}

impl PhoneTab {
    pub fn new() -> Self {
        PhoneTab {
            loaded: None,
            wanted_albums: BTreeSet::new(),
            wanted_playlists: BTreeSet::new(),
            kind: Kind::Albums,
            show: Show::All,
            search: String::new(),
            rx: None,
            busy: false,
            status: String::new(),
            error: None,
            notice: None,
            auto_loaded: false,
        }
    }

    fn load_all(&mut self, server_prefs: &ServerPrefs, preferred_device: Option<String>, ctx: &egui::Context) {
        if self.busy {
            return;
        }
        let Some(client) = Subsonic::new(server_prefs) else {
            self.error = Some("Connect to a music server in Settings first.".into());
            return;
        };
        let (tx, rx) = channel();
        self.rx = Some(rx);
        self.busy = true;
        self.error = None;
        self.notice = None;
        self.status = "Loading devices and library from music server…".into();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let res = (|| -> anyhow::Result<Loaded> {
                let devices = client.devices()?;
                let selected_device = preferred_device
                    .filter(|d| devices.iter().any(|dev| dev.name == *d))
                    .or_else(|| devices.iter().find(|d| !d.is_self).map(|d| d.name.clone()))
                    .or_else(|| devices.first().map(|d| d.name.clone()))
                    .unwrap_or_default();
                let albums = parse_albums(client.all_albums()?);
                let playlists = parse_playlists(client.playlists().unwrap_or_default());
                let server_kept = if selected_device.is_empty() {
                    DeviceKept::default()
                } else {
                    client.kept(&selected_device)?
                };
                Ok(Loaded { devices, selected_device, albums, playlists, server_kept })
            })()
            .map_err(|e| format!("{e:#}"));
            let _ = tx.send(Msg::Loaded(res));
            ctx.request_repaint();
        });
    }

    fn switch_device(&mut self, server_prefs: &ServerPrefs, device: String, ctx: &egui::Context) {
        if self.busy {
            return;
        }
        let Some(client) = Subsonic::new(server_prefs) else { return };
        if let Some(l) = &mut self.loaded {
            l.selected_device = device.clone();
        }
        let (tx, rx) = channel();
        self.rx = Some(rx);
        self.busy = true;
        self.error = None;
        self.notice = None;
        self.status = format!("Loading Kept list for {device}…");
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let res = client.kept(&device).map_err(|e| format!("{e:#}"));
            let _ = tx.send(Msg::Switched(res));
            ctx.request_repaint();
        });
    }

    fn pending_ops(&self) -> Vec<KeptOp> {
        let Some(l) = &self.loaded else { return Vec::new() };
        let current_albums: BTreeSet<&str> = l.server_kept.albums.iter().map(String::as_str).collect();
        let current_playlists: BTreeSet<&str> = l.server_kept.playlists.iter().map(String::as_str).collect();
        let mut ops = Vec::new();
        for id in &self.wanted_albums {
            if !current_albums.contains(id.as_str()) {
                ops.push(KeptOp::AddAlbum(id.clone()));
            }
        }
        for id in &l.server_kept.albums {
            if !self.wanted_albums.contains(id) {
                ops.push(KeptOp::RemoveAlbum(id.clone()));
            }
        }
        for id in &self.wanted_playlists {
            if !current_playlists.contains(id.as_str()) {
                ops.push(KeptOp::AddPlaylist(id.clone()));
            }
        }
        for id in &l.server_kept.playlists {
            if !self.wanted_playlists.contains(id) {
                ops.push(KeptOp::RemovePlaylist(id.clone()));
            }
        }
        ops
    }

    fn save_changes(&mut self, server_prefs: &ServerPrefs, ctx: &egui::Context) {
        if self.busy {
            return;
        }
        let ops = self.pending_ops();
        if ops.is_empty() {
            return;
        }
        let Some(device) = self.loaded.as_ref().map(|l| l.selected_device.clone()) else { return };
        let Some(client) = Subsonic::new(server_prefs) else { return };
        let (tx, rx) = channel();
        self.rx = Some(rx);
        self.busy = true;
        self.error = None;
        self.notice = None;
        self.status = format!("Saving {} change(s) for {device}…", ops.len());
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let res = (|| -> anyhow::Result<(DeviceKept, Vec<DeviceSummary>)> {
                let updated = client.update_kept(&device, &ops)?;
                let devices = client.devices().unwrap_or_default();
                Ok((updated, devices))
            })()
            .map_err(|e| format!("{e:#}"));
            let _ = tx.send(Msg::Saved(res));
            ctx.request_repaint();
        });
    }

    fn poll(&mut self) {
        let Some(rx) = &self.rx else { return };
        while let Ok(msg) = rx.try_recv() {
            self.busy = false;
            match msg {
                Msg::Loaded(Ok(l)) => {
                    self.wanted_albums = l.server_kept.albums.iter().cloned().collect();
                    self.wanted_playlists = l.server_kept.playlists.iter().cloned().collect();
                    self.status = format!("{} albums · {} playlists", l.albums.len(), l.playlists.len());
                    self.loaded = Some(l);
                }
                Msg::Loaded(Err(e)) => {
                    self.error = Some(e);
                    self.status.clear();
                }
                Msg::Switched(Ok(kept)) => {
                    self.wanted_albums = kept.albums.iter().cloned().collect();
                    self.wanted_playlists = kept.playlists.iter().cloned().collect();
                    if let Some(l) = &mut self.loaded {
                        l.server_kept = kept;
                    }
                    self.status.clear();
                }
                Msg::Switched(Err(e)) => {
                    self.error = Some(e);
                    self.status.clear();
                }
                Msg::Saved(Ok((kept, devices))) => {
                    self.wanted_albums = kept.albums.iter().cloned().collect();
                    self.wanted_playlists = kept.playlists.iter().cloned().collect();
                    let dev_name = kept.device.clone();
                    if let Some(l) = &mut self.loaded {
                        l.server_kept = kept;
                        if !devices.is_empty() {
                            l.devices = devices;
                        }
                    }
                    self.status.clear();
                    self.notice = Some(format!(
                        "Saved for {dev_name}. The phone will download newly kept music automatically on Wi-Fi."
                    ));
                }
                Msg::Saved(Err(e)) => {
                    self.error = Some(e);
                    self.status.clear();
                }
            }
        }
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, _s: &Settings, prefs: &mut Prefs) {
        self.poll();
        let ctx = ui.ctx().clone();
        let p = crate::theme::pal(ui);

        if Subsonic::new(&prefs.server).is_none() {
            crate::theme::card(ui).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new("No music server configured").font(crate::theme::medium(16.0)).color(p.text));
                ui.add_space(4.0);
                ui.label(
                    RichText::new("Connect to your LocalBeatServer in Settings to manage Kept albums and playlists for your phones.")
                        .color(p.faint),
                );
            });
            return;
        }

        if !self.auto_loaded && self.loaded.is_none() && !self.busy {
            self.auto_loaded = true;
            self.load_all(&prefs.server, None, &ctx);
        }

        // Top toolbar: device picker, refresh, save/revert
        let ops = self.pending_ops();
        let mut switch_to: Option<String> = None;
        let mut do_refresh = false;
        let mut do_save = false;
        let mut do_revert = false;

        crate::theme::card(ui).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                if let Some(l) = &self.loaded {
                    ui.label(RichText::new("Device:").color(p.faint));
                    let current = l.selected_device.clone();
                    egui::ComboBox::from_id_salt("kept-device-picker")
                        .selected_text(if current.is_empty() { "None" } else { &current })
                        .show_ui(ui, |ui| {
                            for dev in &l.devices {
                                let label = if dev.is_self {
                                    format!("{} (this computer)", dev.name)
                                } else {
                                    format!("{} ({} albums, {} playlists)", dev.name, dev.album_count, dev.playlist_count)
                                };
                                if ui.selectable_label(dev.name == current, label).clicked() && dev.name != current {
                                    switch_to = Some(dev.name.clone());
                                }
                            }
                        });
                }
                if self.busy {
                    ui.spinner();
                    if !self.status.is_empty() {
                        ui.label(RichText::new(&self.status).color(p.faint));
                    }
                } else if crate::theme::button(ui, Some(crate::theme::Icon::Refresh), "Refresh", crate::theme::Kind::Secondary).clicked() {
                    do_refresh = true;
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if !ops.is_empty() {
                        let adds = ops.iter().filter(|o| matches!(o, KeptOp::AddAlbum(_) | KeptOp::AddPlaylist(_))).count();
                        let removes = ops.len() - adds;
                        let label = format!("Save changes (+{adds}, -{removes})");
                        if ui.add_enabled_ui(!self.busy, |ui| crate::theme::button(ui, None, &label, crate::theme::Kind::Primary)).inner.clicked() {
                            do_save = true;
                        }
                        if ui.add_enabled_ui(!self.busy, |ui| crate::theme::button(ui, None, "Revert", crate::theme::Kind::Secondary)).inner.clicked() {
                            do_revert = true;
                        }
                    }
                });
            });

            // Device storage & sync progress summary
            if let Some(l) = &self.loaded {
                ui.add_space(6.0);
                let est_album_bytes: u64 = l
                    .albums
                    .iter()
                    .filter(|a| self.wanted_albums.contains(&a.id))
                    .map(AlbumRow::est_bytes)
                    .sum();
                let est_pl_bytes: u64 = l
                    .playlists
                    .iter()
                    .filter(|pl| self.wanted_playlists.contains(&pl.id))
                    .map(PlaylistRow::est_bytes)
                    .sum();
                let mut summary = vec![
                    format!("{} albums, {} playlists selected", self.wanted_albums.len(), self.wanted_playlists.len()),
                    format!("~{} estimated (160 kbps Opus)", fmt_bytes(est_album_bytes + est_pl_bytes)),
                ];
                if let Some(st) = &l.server_kept.status {
                    summary.push(format!(
                        "On device: {} kept · {} free · {}/{} songs ready",
                        fmt_bytes(st.kept_bytes),
                        fmt_bytes(st.free_bytes),
                        st.ready_songs,
                        st.total_songs,
                    ));
                }
                ui.label(RichText::new(summary.join("  ·  ")).color(p.faint));
            }

            if let Some(err) = &self.error {
                ui.add_space(4.0);
                ui.colored_label(crate::theme::ERR, err);
            }
            if let Some(msg) = &self.notice {
                ui.add_space(4.0);
                ui.colored_label(GREEN, msg);
            }
        });

        if let Some(dev) = switch_to {
            self.switch_device(&prefs.server, dev, &ctx);
        } else if do_refresh {
            let cur = self.loaded.as_ref().map(|l| l.selected_device.clone());
            self.load_all(&prefs.server, cur, &ctx);
        } else if do_save {
            self.save_changes(&prefs.server, &ctx);
        } else if do_revert {
            if let Some(l) = &self.loaded {
                self.wanted_albums = l.server_kept.albums.iter().cloned().collect();
                self.wanted_playlists = l.server_kept.playlists.iter().cloned().collect();
            }
        }

        let Some(l) = &self.loaded else { return };

        ui.add_space(10.0);

        // Kind tabs (Albums / Playlists) + filter chips + search + bulk buttons
        let server_albums: BTreeSet<&str> = l.server_kept.albums.iter().map(String::as_str).collect();
        let server_playlists: BTreeSet<&str> = l.server_kept.playlists.iter().map(String::as_str).collect();
        let q = self.search.trim().to_lowercase();

        let visible_album_ids: Vec<String> = l
            .albums
            .iter()
            .filter(|a| {
                let is_wanted = self.wanted_albums.contains(&a.id);
                let is_server = server_albums.contains(a.id.as_str());
                let show_ok = match self.show {
                    Show::All => true,
                    Show::Kept => is_wanted,
                    Show::NotKept => !is_wanted,
                    Show::Changes => is_wanted != is_server,
                };
                let q_ok = q.is_empty()
                    || a.title.to_lowercase().contains(&q)
                    || a.artist.to_lowercase().contains(&q)
                    || a.genres.to_lowercase().contains(&q)
                    || a.moods.to_lowercase().contains(&q);
                show_ok && q_ok
            })
            .map(|a| a.id.clone())
            .collect();

        let visible_playlist_ids: Vec<String> = l
            .playlists
            .iter()
            .filter(|pl| {
                let is_wanted = self.wanted_playlists.contains(&pl.id);
                let is_server = server_playlists.contains(pl.id.as_str());
                let show_ok = match self.show {
                    Show::All => true,
                    Show::Kept => is_wanted,
                    Show::NotKept => !is_wanted,
                    Show::Changes => is_wanted != is_server,
                };
                let q_ok = q.is_empty() || pl.name.to_lowercase().contains(&q) || pl.owner.to_lowercase().contains(&q);
                show_ok && q_ok
            })
            .map(|pl| pl.id.clone())
            .collect();

        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.kind, Kind::Albums, format!("Albums ({})", l.albums.len()));
            ui.selectable_value(&mut self.kind, Kind::Playlists, format!("Playlists ({})", l.playlists.len()));
            ui.separator();
            ui.selectable_value(&mut self.show, Show::All, "All");
            ui.selectable_value(&mut self.show, Show::Kept, "Kept");
            ui.selectable_value(&mut self.show, Show::NotKept, "Not kept");
            ui.selectable_value(&mut self.show, Show::Changes, format!("Changes ({})", ops.len()));
            ui.separator();
            ui.add(egui::TextEdit::singleline(&mut self.search).hint_text("Filter by artist, title, genre…").desired_width(220.0));
            if !self.search.is_empty() && ui.small_button("×").clicked() {
                self.search.clear();
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("Clear visible").clicked() {
                    match self.kind {
                        Kind::Albums => {
                            for id in &visible_album_ids {
                                self.wanted_albums.remove(id);
                            }
                        }
                        Kind::Playlists => {
                            for id in &visible_playlist_ids {
                                self.wanted_playlists.remove(id);
                            }
                        }
                    }
                }
                if ui.small_button("Keep visible").clicked() {
                    match self.kind {
                        Kind::Albums => {
                            for id in &visible_album_ids {
                                self.wanted_albums.insert(id.clone());
                            }
                        }
                        Kind::Playlists => {
                            for id in &visible_playlist_ids {
                                self.wanted_playlists.insert(id.clone());
                            }
                        }
                    }
                }
            });
        });

        ui.add_space(6.0);

        let visible_album_set: BTreeSet<&str> = visible_album_ids.iter().map(String::as_str).collect();
        let visible_playlist_set: BTreeSet<&str> = visible_playlist_ids.iter().map(String::as_str).collect();

        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            match self.kind {
                Kind::Albums => {
                    for a in &l.albums {
                        if !visible_album_set.contains(a.id.as_str()) {
                            continue;
                        }
                        let mut checked = self.wanted_albums.contains(&a.id);
                        let was_kept = server_albums.contains(a.id.as_str());
                        ui.horizontal(|ui| {
                            if ui.checkbox(&mut checked, "").changed() {
                                if checked {
                                    self.wanted_albums.insert(a.id.clone());
                                } else {
                                    self.wanted_albums.remove(&a.id);
                                }
                            }
                            let label = if a.year > 0 {
                                format!("{} — {} ({})", a.artist, a.title, a.year)
                            } else {
                                format!("{} — {}", a.artist, a.title)
                            };
                            ui.label(RichText::new(label).color(p.text));
                            if checked != was_kept {
                                ui.colored_label(AMBER, if checked { "+keep" } else { "-remove" });
                            }
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.label(
                                    RichText::new(format!("{} songs · ~{}", a.song_count, fmt_bytes(a.est_bytes()))).color(p.faint),
                                );
                            });
                        });
                    }
                }
                Kind::Playlists => {
                    for pl in &l.playlists {
                        if !visible_playlist_set.contains(pl.id.as_str()) {
                            continue;
                        }
                        let mut checked = self.wanted_playlists.contains(&pl.id);
                        let was_kept = server_playlists.contains(pl.id.as_str());
                        ui.horizontal(|ui| {
                            if ui.checkbox(&mut checked, "").changed() {
                                if checked {
                                    self.wanted_playlists.insert(pl.id.clone());
                                } else {
                                    self.wanted_playlists.remove(&pl.id);
                                }
                            }
                            ui.label(RichText::new(&pl.name).color(p.text));
                            if !pl.owner.is_empty() {
                                ui.label(RichText::new(format!("({})", pl.owner)).color(p.faint));
                            }
                            if checked != was_kept {
                                ui.colored_label(AMBER, if checked { "+keep" } else { "-remove" });
                            }
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.label(
                                    RichText::new(format!("{} songs · ~{}", pl.song_count, fmt_bytes(pl.est_bytes()))).color(p.faint),
                                );
                            });
                        });
                    }
                }
            }
        });
    }
}
