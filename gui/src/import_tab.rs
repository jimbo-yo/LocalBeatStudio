//! Import page: music that wasn't ripped here (downloads, purchases, other
//! rips) into the library, named and tagged like a rip (core `import`).
//!
//! Folders and files are added (Add folder… / Add files…, a pasted path,
//! or dropped on the window) and grouped into albums; each is looked up on
//! MusicBrainz in the background. Nothing is written until Import is
//! pressed: the page shows the release proposed (others to pick from, a
//! MusicBrainz ID or link, or the files' own tags), the songs side by side
//! and the cover. Lossless albums become FLAC in the FLAC library; any
//! lossy file and the album goes to Miscellaneous as it is. Imported albums
//! are queued for the server (sent once on the home network). The originals
//! are left where they are.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};

use eframe::egui::{self, Color32, RichText};
use localbeat_core::config::{Prefs, Settings};
use localbeat_core::enrich;
use localbeat_core::flac_encode::Picture;
use localbeat_core::import::{self, Choice, Proposal, Report, SourceAlbum};
use localbeat_core::library::Library;
use localbeat_core::outbox;

use crate::theme;

#[derive(Clone, Copy, PartialEq)]
enum Pick {
    Release(usize),
    AsIs,
}

enum St {
    Looking(String),
    Ready,
    Importing { done: usize, total: usize, file: String },
    Done(Report),
    Failed(String),
}

/// A release's genres and cover (Cover Art Archive), fetched once.
type Extras = (Vec<String>, Option<Arc<Picture>>);

struct Item {
    id: u64,
    src: SourceAlbum,
    state: St,
    proposals: Vec<Proposal>,
    pick: Pick,
    /// Lookup trouble (network...): Import as they are still works.
    look_error: Option<String>,
    other: String,
    other_busy: bool,
    other_error: Option<String>,
    extras: HashMap<String, Option<Extras>>,
    covers: HashMap<String, egui::TextureHandle>,
}

impl Item {
    fn proposal(&self) -> Option<&Proposal> {
        match self.pick {
            Pick::Release(i) => self.proposals.get(i),
            Pick::AsIs => None,
        }
    }

    fn sure(&self) -> bool {
        self.proposal().is_some_and(|p| p.m.sure)
    }

    /// Album and artist it will have.
    fn names(&self) -> (String, String) {
        match self.proposal() {
            Some(p) => (p.release.title.clone(), p.release.artist.clone()),
            None => (self.src.album.clone(), self.src.artist.clone()),
        }
    }
}

enum Msg {
    Picked(Vec<PathBuf>),
    Gathered { items: Vec<SourceAlbum>, skipped: Vec<String> },
    Looking(u64, String),
    Looked(u64, Result<Vec<Proposal>, String>),
    Other(u64, Result<Option<Box<Proposal>>, String>),
    Extras(u64, String, Extras),
    Progress(u64, usize, usize, String),
    Imported(u64, Result<Report, String>),
}

pub struct ImportTab {
    items: Vec<Item>,
    selected: Option<u64>,
    next_id: u64,
    path: String,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    /// Folders being read.
    gathering: usize,
    picking: bool,
    /// Set when an album was imported: the library reads its folders again
    /// and the sender looks at the outbox (taken by `take_imported`).
    imported: bool,
}

impl ImportTab {
    pub fn new() -> Self {
        let (tx, rx) = channel();
        ImportTab { items: Vec::new(), selected: None, next_id: 1, path: String::new(), tx, rx, gathering: 0, picking: false, imported: false }
    }

    /// Albums not imported yet, for the sidebar.
    pub fn waiting(&self) -> usize {
        self.items.iter().filter(|i| !matches!(i.state, St::Done(_))).count()
    }

    pub fn take_imported(&mut self) -> bool {
        std::mem::take(&mut self.imported)
    }

    /// Adds folders/files (dropped on the window, picked, typed): read and
    /// grouped into albums in the background, then each looked up.
    pub fn add_paths(&mut self, s: &Settings, prefs: &Prefs, paths: Vec<PathBuf>, ctx: &egui::Context) {
        if paths.is_empty() {
            return;
        }
        self.gathering += 1;
        let _ = prefs;
        let (tx, ctx, s) = (self.tx.clone(), ctx.clone(), s.clone());
        std::thread::spawn(move || {
            let g = import::gather(&paths);
            let mut skipped: Vec<String> = g.protected.iter().map(|p| format!("{}: iTunes DRM (.m4p), can't be imported", p.display())).collect();
            skipped.extend(g.errors.iter().map(|(p, e)| format!("{}: {e}", p.display())));
            let mut items = Vec::new();
            for a in g.albums {
                if a.tracks.iter().any(|t| import::in_library(&s, &t.path)) {
                    skipped.push(format!("{}: already in the library (Review tags fixes tags there)", a.dir.display()));
                } else {
                    items.push(a);
                }
            }
            if items.is_empty() && skipped.is_empty() {
                skipped.push(format!("No music found in {}", paths.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ")));
            }
            let _ = tx.send(Msg::Gathered { items, skipped });
            ctx.request_repaint();
        });
    }

    /// Looks up each of `items` in turn (MusicBrainz allows 1 request a second).
    fn look_up(&self, prefs: &Prefs, s: &Settings, items: Vec<(u64, SourceAlbum)>, ctx: &egui::Context) {
        let (tx, ctx, key, country) = (self.tx.clone(), ctx.clone(), prefs.acoustid_key.clone(), s.country.clone());
        std::thread::spawn(move || {
            for (id, a) in items {
                let progress = |what: &str| {
                    let _ = tx.send(Msg::Looking(id, what.to_string()));
                    ctx.request_repaint();
                };
                let r = import::lookup(&a, Some(&key), country.as_deref(), &progress).map_err(|e| format!("{e:#}"));
                let _ = tx.send(Msg::Looked(id, r));
                ctx.request_repaint();
            }
        });
    }

    /// The release's genres and cover, for the preview and the import.
    fn fetch_extras(&mut self, id: u64, ctx: &egui::Context) {
        let Some(item) = self.items.iter_mut().find(|i| i.id == id) else { return };
        let Some(p) = item.proposal().cloned() else { return };
        if item.extras.contains_key(&p.release.release_id) {
            return;
        }
        item.extras.insert(p.release.release_id.clone(), None);
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let (genres, cover) = import::release_extras(&p);
            let _ = tx.send(Msg::Extras(id, p.release.release_id.clone(), (genres, cover.map(Arc::new))));
            ctx.request_repaint();
        });
    }

    fn start_import(&mut self, s: &Settings, id: u64, ctx: &egui::Context) {
        let Some(item) = self.items.iter_mut().find(|i| i.id == id) else { return };
        if !matches!(item.state, St::Ready | St::Failed(_)) {
            return;
        }
        let proposal = item.proposal().cloned();
        let extras = proposal.as_ref().and_then(|p| item.extras.get(&p.release.release_id).cloned().flatten());
        item.state = St::Importing { done: 0, total: item.src.tracks.len(), file: String::new() };
        let (src, tx, ctx, s) = (item.src.clone(), self.tx.clone(), ctx.clone(), s.clone());
        std::thread::spawn(move || {
            let (genres, cover) = match (&proposal, extras) {
                (Some(_), Some(x)) => x,
                (Some(p), None) => {
                    let (g, c) = import::release_extras(p);
                    (g, c.map(Arc::new))
                }
                (None, _) => (Vec::new(), None),
            };
            // No cover from the release: the files' own (folder image or embedded).
            let cover = cover.or_else(|| src.cover.clone().and_then(|d| localbeat_core::cover::picture(d).ok()).map(Arc::new));
            let choice = match &proposal {
                Some(p) => Choice::Release(p),
                None => Choice::AsIs,
            };
            let plan = import::plan(&s, &src, &choice, &genres);
            let progress = |done: usize, total: usize, file: &str| {
                let _ = tx.send(Msg::Progress(id, done, total, file.to_string()));
                ctx.request_repaint();
            };
            let total_files = plan.files.len();
            let lyrics = |files: &[std::path::PathBuf]| {
                let _ = tx.send(Msg::Progress(id, total_files, total_files, "Finding lyrics".into()));
                ctx.request_repaint();
                localbeat_engine::lyrics::for_new_files(&s, files)
            };
            let r = import::import(&s, &plan, cover.as_deref(), &progress, &lyrics).map_err(|e| format!("{e:#}"));
            let _ = tx.send(Msg::Imported(id, r));
            ctx.request_repaint();
        });
    }

    /// Handles finished background work; log lines for the activity log.
    pub fn poll(&mut self, s: &Settings, prefs: &Prefs, ctx: &egui::Context) -> Vec<String> {
        let mut lines = Vec::new();
        let mut extras_for = Vec::new();
        while let Ok(m) = self.rx.try_recv() {
            match m {
                Msg::Picked(paths) => {
                    self.picking = false;
                    self.add_paths(s, prefs, paths, ctx);
                }
                Msg::Gathered { items, skipped } => {
                    self.gathering = self.gathering.saturating_sub(1);
                    for l in skipped {
                        lines.push(format!("Import: {l}"));
                    }
                    let mut look = Vec::new();
                    for src in items {
                        let id = self.next_id;
                        self.next_id += 1;
                        look.push((id, src.clone()));
                        let own = src.cover.as_deref().and_then(|c| thumbnail(ctx, &format!("import-{id}-own"), c));
                        self.items.push(Item {
                            id,
                            src,
                            state: St::Looking("Waiting to look it up…".into()),
                            proposals: Vec::new(),
                            pick: Pick::AsIs,
                            look_error: None,
                            other: String::new(),
                            other_busy: false,
                            other_error: None,
                            extras: HashMap::new(),
                            covers: own.map(|t| (OWN_COVER.to_string(), t)).into_iter().collect(),
                        });
                        self.selected.get_or_insert(id);
                    }
                    if !look.is_empty() {
                        self.look_up(prefs, s, look, ctx);
                    }
                }
                Msg::Looking(id, what) => {
                    if let Some(i) = self.items.iter_mut().find(|i| i.id == id) {
                        i.state = St::Looking(what);
                    }
                }
                Msg::Looked(id, r) => {
                    if let Some(i) = self.items.iter_mut().find(|i| i.id == id) {
                        i.state = St::Ready;
                        match r {
                            Ok(p) => {
                                i.pick = if p.is_empty() { Pick::AsIs } else { Pick::Release(0) };
                                i.proposals = p;
                            }
                            Err(e) => i.look_error = Some(e),
                        }
                        extras_for.push(id);
                    }
                }
                Msg::Other(id, r) => {
                    if let Some(i) = self.items.iter_mut().find(|i| i.id == id) {
                        i.other_busy = false;
                        match r {
                            Ok(Some(p)) => {
                                i.other_error = None;
                                i.other.clear();
                                let at = match i.proposals.iter().position(|x| x.release.release_id == p.release.release_id) {
                                    Some(at) => at,
                                    None => {
                                        i.proposals.push(*p);
                                        i.proposals.len() - 1
                                    }
                                };
                                i.pick = Pick::Release(at);
                                extras_for.push(id);
                            }
                            Ok(None) => i.other_error = Some("MusicBrainz has no release with that ID".into()),
                            Err(e) => i.other_error = Some(e),
                        }
                    }
                }
                Msg::Extras(id, release, x) => {
                    if let Some(i) = self.items.iter_mut().find(|i| i.id == id) {
                        if let Some(tex) = x.1.as_ref().and_then(|c| thumbnail(ctx, &format!("import-{id}-{release}"), &c.data)) {
                            i.covers.insert(release.clone(), tex);
                        }
                        i.extras.insert(release, Some(x));
                    }
                }
                Msg::Progress(id, done, total, file) => {
                    if let Some(i) = self.items.iter_mut().find(|i| i.id == id) {
                        i.state = St::Importing { done, total, file };
                    }
                }
                Msg::Imported(id, r) => {
                    if let Some(i) = self.items.iter_mut().find(|i| i.id == id) {
                        let (album, artist) = i.names();
                        match r {
                            Ok(rep) => {
                                let mut l = format!("Imported {artist} – {album}: {} song(s)", rep.written);
                                if rep.skipped > 0 {
                                    l.push_str(&format!(", {} already there", rep.skipped));
                                }
                                if !rep.failed.is_empty() {
                                    l.push_str(&format!(", {} failed ({})", rep.failed.len(), rep.failed[0].1));
                                }
                                if let Some(l) = &rep.after_write {
                                    lines.push(format!("{artist} – {album}: {l}"));
                                }
                                if rep.queued.is_some() {
                                    l.push_str("; queued for the server");
                                }
                                lines.push(l);
                                if rep.written > 0 {
                                    self.imported = true;
                                }
                                i.state = St::Done(rep);
                            }
                            Err(e) => {
                                lines.push(format!("Import of {artist} – {album} failed: {e}"));
                                i.state = St::Failed(e);
                            }
                        }
                    }
                }
            }
        }
        for id in extras_for {
            self.fetch_extras(id, ctx);
        }
        lines
    }

    fn pick_dialog(&mut self, folders: bool, ctx: &egui::Context) {
        if self.picking {
            return;
        }
        self.picking = true;
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let d = rfd::FileDialog::new().set_title(if folders { "Import folders" } else { "Import songs" });
            let picked = if folders {
                d.pick_folders().unwrap_or_default()
            } else {
                d.add_filter("Music", &import::EXTENSIONS).pick_files().unwrap_or_default()
            };
            let _ = tx.send(Msg::Picked(picked));
            ctx.request_repaint();
        });
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, s: &Settings, prefs: &Prefs, lib: Option<&Library>) -> Vec<String> {
        let p = theme::pal(ui);
        let ctx = ui.ctx().clone();
        let lines = Vec::new();
        ui.horizontal_wrapped(|ui| {
            ui.add_enabled_ui(!self.picking, |ui| {
                if theme::button(ui, Some(theme::Icon::Folder), "Add folder…", theme::Kind::Primary).clicked() {
                    self.pick_dialog(true, &ctx);
                }
                if theme::button(ui, Some(theme::Icon::Songs), "Add files…", theme::Kind::Secondary).clicked() {
                    self.pick_dialog(false, &ctx);
                }
            });
            ui.add_space(8.0);
            let r = ui.add(egui::TextEdit::singleline(&mut self.path).hint_text("or paste a folder's path").desired_width(320.0));
            let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if (theme::button(ui, Some(theme::Icon::Plus), "Add", theme::Kind::Secondary).clicked() || enter) && !self.path.trim().is_empty() {
                let path = PathBuf::from(self.path.trim().trim_matches('"'));
                self.path.clear();
                self.add_paths(s, prefs, vec![path], &ctx);
            }
            let sure: Vec<u64> = self.items.iter().filter(|i| matches!(i.state, St::Ready) && i.sure()).map(|i| i.id).collect();
            if sure.len() > 1 && theme::button(ui, Some(theme::Icon::Check), &format!("Import {} sure matches", sure.len()), theme::Kind::Secondary).clicked() {
                for id in sure {
                    self.start_import(s, id, &ctx);
                }
            }
            if self.items.iter().any(|i| matches!(i.state, St::Done(_))) && theme::button(ui, None, "Clear imported", theme::Kind::Secondary).clicked() {
                self.items.retain(|i| !matches!(i.state, St::Done(_)));
                if self.selected.is_some_and(|id| !self.items.iter().any(|i| i.id == id)) {
                    self.selected = self.items.first().map(|i| i.id);
                }
            }
        });
        ui.label(
            RichText::new(
                "Or drop folders and files onto this window. Lossless music (FLAC, WAV, AIFF, ALAC) becomes FLAC in the FLAC library; \
                 MP3, AAC, Ogg and Opus go to Miscellaneous as they are. Nothing is written until you press Import, the originals stay \
                 where they are, and imported albums go to the server once this computer is on the home network.",
            )
            .color(p.faint)
            .small(),
        );
        if prefs.acoustid_key.is_empty() {
            ui.label(
                RichText::new("No AcoustID key: albums are found by their names only, not by their sound (localbeat enrich --acoustid-key KEY).")
                    .color(p.faint)
                    .small(),
            );
        }
        ui.add_space(10.0);
        if self.gathering > 0 {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(RichText::new("Reading the files…").color(p.dim));
            });
        }
        if self.items.is_empty() {
            if self.gathering == 0 {
                ui.add_space(40.0);
                ui.vertical_centered(|ui| {
                    ui.label(RichText::new("Nothing to import yet").font(theme::bold(18.0)).color(p.dim));
                    ui.label(RichText::new("Add a folder of downloads, a purchase, or a friend's rip.").color(p.faint));
                });
            }
            return lines;
        }
        if self.selected.is_none_or(|id| !self.items.iter().any(|i| i.id == id)) {
            self.selected = self.items.first().map(|i| i.id);
        }

        let mut remove = None;
        let mut do_import = None;
        let mut look_other = None;
        let mut picked = None;
        let height = ui.available_height();
        ui.horizontal_top(|ui| {
            // The albums.
            ui.allocate_ui_with_layout(egui::vec2(280.0, height), egui::Layout::top_down(egui::Align::LEFT), |ui| {
                egui::ScrollArea::vertical().id_salt("import-list").auto_shrink([false, false]).show(ui, |ui| {
                    for it in &self.items {
                        let selected = self.selected == Some(it.id);
                        let (status, colour) = status_of(it, p);
                        let (album, artist) = it.names();
                        let r = theme::card(ui)
                            .fill(if selected { p.card_hover } else { p.card })
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.label(RichText::new(&album).color(p.text).strong());
                                ui.label(RichText::new(&artist).color(p.dim).small());
                                ui.label(RichText::new(status).color(colour).small());
                            })
                            .response
                            .interact(egui::Sense::click());
                        if r.clicked() {
                            self.selected = Some(it.id);
                        }
                        ui.add_space(6.0);
                    }
                });
            });
            ui.add_space(12.0);
            // The one picked.
            let Some(it) = self.items.iter_mut().find(|i| Some(i.id) == self.selected) else { return };
            egui::ScrollArea::vertical().id_salt("import-detail").auto_shrink([false, false]).show(ui, |ui| {
                ui.vertical(|ui| detail(ui, s, lib, it, &mut remove, &mut do_import, &mut look_other, &mut picked));
            });
        });
        if let Some((id, pick)) = picked {
            if let Some(i) = self.items.iter_mut().find(|i| i.id == id) {
                i.pick = pick;
            }
            self.fetch_extras(id, &ctx);
        }
        if let Some(id) = look_other
            && let Some(i) = self.items.iter_mut().find(|i| i.id == id)
        {
            match import::release_id(&i.other) {
                None => i.other_error = Some("That isn't a MusicBrainz release ID or link".into()),
                Some(release) => {
                    i.other_busy = true;
                    i.other_error = None;
                    let (src, tx, ctx) = (i.src.clone(), self.tx.clone(), ctx.clone());
                    std::thread::spawn(move || {
                        let r = import::propose(&src, &release).map(|p| p.map(Box::new)).map_err(|e| format!("{e:#}"));
                        let _ = tx.send(Msg::Other(id, r));
                        ctx.request_repaint();
                    });
                }
            }
        }
        if let Some(id) = do_import {
            self.start_import(s, id, &ctx);
        }
        if let Some(id) = remove {
            self.items.retain(|i| i.id != id);
        }
        lines
    }
}

impl ImportTab {
    /// `LOCALBEAT_DEMO=import`: three albums, no network.
    pub fn open_demo(&mut self, ctx: &egui::Context) {
        use localbeat_core::enrich::{CandTrack, Candidate, Match};
        use localbeat_core::import::SourceTrack;
        let titles = ["Tangled Up in Blue", "Simple Twist of Fate", "You're a Big Girl Now", "Idiot Wind", "You're Gonna Make Me Lonesome When You Go"];
        let lengths = [341.0, 259.0, 276.0, 467.0, 175.0];
        let track = |dir: &str, i: usize, ext: &str, lossless: bool, title: &str| SourceTrack {
            path: PathBuf::from(format!("{dir}/{:02} {title}.{ext}", i + 1)),
            title: title.to_string(),
            artist: "Bob Dylan".into(),
            album: "Blood On The Tracks".into(),
            album_artist: String::new(),
            track: Some(i + 1),
            disc: None,
            seconds: Some(lengths[i % lengths.len()] + 0.4),
            lossless,
            tags: Vec::new(),
            has_cover: true,
        };
        let dir = "/home/me/Downloads/Bob Dylan - Blood On The Tracks (2018 Remaster) [FLAC 24-96]";
        let src = SourceAlbum {
            dir: PathBuf::from(dir),
            tracks: titles.iter().enumerate().map(|(i, t)| track(dir, i, "flac", true, t)).collect(),
            album: "Blood On The Tracks".into(),
            artist: "Bob Dylan".into(),
            cover: None,
        };
        let release = |id: &str, country: &str, date: &str, n: usize| Candidate {
            release_id: id.into(),
            title: "Blood on the Tracks".into(),
            artist: "Bob Dylan".into(),
            country: country.into(),
            date: date.into(),
            status: "Official".into(),
            discs: 1,
            tracks: (0..n)
                .map(|i| CandTrack {
                    disc: 1,
                    position: i + 1,
                    disc_tracks: n,
                    title: titles.get(i).map(|t| t.replace("You're Gonna Make Me Lonesome When You Go", "You’re Gonna Make Me Lonesome When You Go")).unwrap_or_else(|| "Meet Me in the Morning".into()),
                    artist: "Bob Dylan".into(),
                    seconds: Some(lengths.get(i).copied().unwrap_or(262.0)),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let m = |sure: bool, why: &str| Match {
            mapping: (0..5).map(Some).collect(),
            score: if sure { 0.98 } else { 0.81 },
            album_similarity: 1.0,
            artist_similarity: 1.0,
            sure,
            why_not_sure: why.into(),
        };
        let proposals = vec![
            Proposal { release: release("4f6e2d2b-2c1b-4c1e-9b9a-1a2b3c4d5e6f", "US", "1975-01-20", 10), m: m(true, ""), by_sound: false, tagged: false },
            Proposal { release: release("7d1a9b8c-6e5f-4a3b-8c2d-0f1e2d3c4b5a", "GB", "1975-02-01", 10), m: m(true, ""), by_sound: false, tagged: false },
            Proposal { release: release("a1b2c3d4-e5f6-4789-a0b1-c2d3e4f5a6b7", "XW", "2018", 10), m: m(false, "length of \"Idiot Wind\""), by_sound: false, tagged: false },
        ];
        let item = |id: u64, src: SourceAlbum, proposals: Vec<Proposal>, state: St| Item {
            id,
            src,
            state,
            pick: if proposals.is_empty() { Pick::AsIs } else { Pick::Release(0) },
            proposals,
            look_error: None,
            other: String::new(),
            other_busy: false,
            other_error: None,
            extras: HashMap::new(),
            covers: HashMap::new(),
        };
        let mut a = item(1, src, proposals, St::Ready);
        // A cover, so the preview shows one.
        let img = egui::ColorImage::from_rgba_unmultiplied([2, 2], &[0x2b, 0x4a, 0x6f, 255, 0x8c, 0x5a, 0x2e, 255, 0xc9, 0xa0, 0x4e, 255, 0x1b, 0x2a, 0x3a, 255]);
        a.covers.insert("4f6e2d2b-2c1b-4c1e-9b9a-1a2b3c4d5e6f".into(), ctx.load_texture("import-demo", img, egui::TextureOptions::LINEAR));
        a.extras.insert("4f6e2d2b-2c1b-4c1e-9b9a-1a2b3c4d5e6f".into(), Some((vec!["Folk Rock".into()], None)));
        let mp3_dir = "/home/me/Downloads/Amazon MP3/Some Band - Live at the Roxy";
        let mp3 = SourceAlbum {
            dir: PathBuf::from(mp3_dir),
            tracks: (0..3)
                .map(|i| SourceTrack { artist: "Some Band".into(), album: "Live at the Roxy".into(), ..track(mp3_dir, i, "mp3", false, ["Intro", "First Song", "Encore"][i]) })
                .collect(),
            album: "Live at the Roxy".into(),
            artist: "Some Band".into(),
            cover: None,
        };
        let wav_dir = "/home/me/Music/Bandcamp/Quiet Harbour - Tides";
        let wav = SourceAlbum {
            dir: PathBuf::from(wav_dir),
            tracks: (0..2).map(|i| SourceTrack { artist: "Quiet Harbour".into(), album: "Tides".into(), ..track(wav_dir, i, "wav", true, ["Ebb", "Flow"][i]) }).collect(),
            album: "Tides".into(),
            artist: "Quiet Harbour".into(),
            cover: None,
        };
        self.items = vec![a, item(2, mp3, Vec::new(), St::Ready), item(3, wav, Vec::new(), St::Looking("Searching MusicBrainz…".into()))];
        self.selected = Some(1);
        self.next_id = 4;
    }
}

/// Key of the files' own cover in `Item::covers`.
const OWN_COVER: &str = "";

fn thumbnail(ctx: &egui::Context, name: &str, data: &[u8]) -> Option<egui::TextureHandle> {
    let img = image::load_from_memory(data).ok()?.thumbnail(320, 320).to_rgba8();
    let color = egui::ColorImage::from_rgba_unmultiplied([img.width() as usize, img.height() as usize], img.as_raw());
    Some(ctx.load_texture(name, color, egui::TextureOptions::LINEAR))
}

fn status_of(it: &Item, p: &theme::Palette) -> (String, Color32) {
    match &it.state {
        St::Looking(_) => ("Looking it up…".into(), p.dim),
        St::Ready if it.look_error.is_some() && it.proposals.is_empty() => ("Couldn't look it up: own tags".into(), theme::WARN),
        St::Ready => match it.proposal() {
            Some(pr) if pr.m.sure => ("Ready: sure match".into(), theme::OK),
            Some(_) => ("Ready: check the match".into(), theme::WARN),
            None if it.proposals.is_empty() => ("Not found: own tags".into(), theme::WARN),
            None => ("Ready: own tags".into(), p.dim),
        },
        St::Importing { done, total, .. } => (format!("Importing {done}/{total}…"), theme::ACCENT),
        St::Done(r) if r.failed.is_empty() => ("Imported".into(), theme::OK),
        St::Done(r) => (format!("Imported, {} failed", r.failed.len()), theme::WARN),
        St::Failed(_) => ("Failed".into(), theme::ERR),
    }
}

fn mmss(s: Option<f64>) -> String {
    match s {
        Some(s) => format!("{}:{:02}", (s / 60.0) as u64, (s % 60.0) as u64),
        None => "–".into(),
    }
}

#[allow(clippy::too_many_arguments)]
fn detail(
    ui: &mut egui::Ui,
    s: &Settings,
    lib: Option<&Library>,
    it: &mut Item,
    remove: &mut Option<u64>,
    do_import: &mut Option<u64>,
    look_other: &mut Option<u64>,
    picked: &mut Option<(u64, Pick)>,
) {
    let p = theme::pal(ui);
    let busy = matches!(it.state, St::Looking(_) | St::Importing { .. });
    let (album, artist) = it.names();

    // Heading, cover, where it goes.
    ui.horizontal_top(|ui| {
        let size = egui::vec2(150.0, 150.0);
        // The release's cover; until it's fetched, or if it has none, the files' own.
        let release_cover = it.proposal().and_then(|pr| it.covers.get(&pr.release.release_id));
        let fetching = it.proposal().is_some_and(|pr| it.extras.get(&pr.release.release_id).is_some_and(Option::is_none));
        let tex = release_cover.or_else(|| (!fetching).then(|| it.covers.get(OWN_COVER)).flatten());
        match tex {
            Some(t) => {
                ui.add(egui::Image::new(t).fit_to_exact_size(size).corner_radius(8.0));
            }
            None => {
                let (r, _) = ui.allocate_exact_size(size, egui::Sense::hover());
                ui.painter().rect_filled(r, 8.0, p.card);
                let text = if fetching { "Fetching the cover…" } else { "No cover" };
                ui.painter().text(r.center(), egui::Align2::CENTER_CENTER, text, egui::FontId::proportional(11.0), p.faint);
            }
        }
        ui.add_space(12.0);
        ui.vertical(|ui| {
            ui.label(RichText::new(&album).font(theme::bold(22.0)).color(p.text));
            ui.label(RichText::new(&artist).color(p.dim));
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                theme::badge(ui, &it.src.formats(), if it.src.lossless() { theme::SAGE } else { p.dim });
                ui.label(RichText::new(format!("{} songs · {}", it.src.tracks.len(), mmss(Some(it.src.seconds())))).color(p.faint).small());
            });
            ui.label(RichText::new(format!("From {}", it.src.dir.display())).color(p.faint).small());
            let choice = match it.proposal() {
                Some(pr) => Choice::Release(pr),
                None => Choice::AsIs,
            };
            let plan = import::plan(s, &it.src, &choice, &[]);
            let place = if plan.misc { "Miscellaneous, as they are" } else { "the FLAC library, as FLAC" };
            let root = if plan.misc { &s.misc_dir } else { &s.flac_dir };
            let rel = plan.album_dir.strip_prefix(root).unwrap_or(&plan.album_dir).display().to_string();
            ui.label(RichText::new(format!("Goes to {place}: {rel}")).color(p.dim).small());
            let done = matches!(it.state, St::Done(_));
            let there = plan.files.len() - plan.new_files();
            if there > 0 && !done {
                ui.label(RichText::new(format!("{there} of these songs are already there under the same names: they're left as they are")).color(theme::WARN).small());
            }
            if let Some(lib) = lib {
                let (na, nr) = (enrich::norm(&album), enrich::norm(&artist));
                let have: Vec<&str> = lib
                    .songs
                    .iter()
                    .filter(|x| enrich::norm(&x.album) == na && enrich::norm(if x.album_artist.is_empty() { &x.artist } else { &x.album_artist }) == nr)
                    .map(|x| x.codec.as_str())
                    .collect();
                if !have.is_empty() && there == 0 && !done {
                    let mut formats: Vec<&str> = have.clone();
                    formats.sort();
                    formats.dedup();
                    ui.label(
                        RichText::new(format!("Your library already has this album ({} songs, {})", have.len(), formats.join(", ")))
                            .color(theme::WARN)
                            .small(),
                    );
                }
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if !done {
                    let can = matches!(it.state, St::Ready | St::Failed(_)) && plan.new_files() > 0;
                    let label = if plan.new_files() == plan.files.len() { "Import".to_string() } else { format!("Import {} new", plan.new_files()) };
                    if ui.add_enabled_ui(can, |ui| theme::button(ui, Some(theme::Icon::Plus), &label, theme::Kind::Primary)).inner.clicked() {
                        *do_import = Some(it.id);
                    }
                }
                if ui.add_enabled_ui(!busy, |ui| theme::button(ui, None, "Remove from list", theme::Kind::Secondary)).inner.clicked() {
                    *remove = Some(it.id);
                }
            });
            match &it.state {
                St::Looking(what) => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(RichText::new(what).color(p.dim));
                    });
                }
                St::Importing { done, total, file } => {
                    theme::progress(ui, *done as f32 / (*total).max(1) as f32, 220.0, Some(file));
                }
                St::Done(r) => {
                    let mut t = format!("Imported {} song(s)", r.written);
                    if r.skipped > 0 {
                        t.push_str(&format!(", {} were already there", r.skipped));
                    }
                    if let Some(q) = &r.queued {
                        t.push_str(&format!(". {} waits to go to the server", outbox::display_name(q)));
                    }
                    ui.label(RichText::new(t).color(theme::OK));
                    for (f, e) in &r.failed {
                        ui.label(RichText::new(format!("{}: {e}", f.display())).color(theme::ERR).small());
                    }
                }
                St::Failed(e) => {
                    ui.label(RichText::new(e).color(theme::ERR));
                }
                St::Ready => {}
            }
        });
    });
    ui.add_space(14.0);

    // The match.
    theme::section_label(ui, "MusicBrainz release");
    ui.add_space(4.0);
    if let Some(e) = &it.look_error {
        ui.label(RichText::new(format!("Couldn't look it up: {e}")).color(theme::WARN).small());
    }
    ui.add_enabled_ui(!busy && !matches!(it.state, St::Done(_)), |ui| {
        for (i, pr) in it.proposals.iter().enumerate() {
            let on = it.pick == Pick::Release(i);
            ui.horizontal(|ui| {
                if ui.radio(on, "").clicked() && !on {
                    *picked = Some((it.id, Pick::Release(i)));
                }
                ui.label(RichText::new(pr.release.summary()).color(p.text));
                ui.label(RichText::new(format!("{:.0}%", pr.m.score * 100.0)).color(p.faint).small());
                if pr.m.sure {
                    theme::badge(ui, "sure", theme::OK);
                }
                if pr.tagged {
                    theme::badge(ui, "the files' own", p.dim);
                }
                if pr.by_sound {
                    theme::badge(ui, "by sound", p.dim);
                }
                ui.hyperlink_to(RichText::new("MusicBrainz").small(), format!("https://musicbrainz.org/release/{}", pr.release.release_id));
            });
            if on && !pr.m.sure && !pr.m.why_not_sure.is_empty() {
                ui.label(RichText::new(format!("    Not sure: {}", pr.m.why_not_sure)).color(theme::WARN).small());
            }
        }
        if it.proposals.is_empty() && matches!(it.state, St::Ready) && it.look_error.is_none() {
            ui.label(RichText::new("MusicBrainz has nothing that fits. Give a release below, or import them with their own tags.").color(p.dim).small());
        }
        ui.horizontal(|ui| {
            let on = it.pick == Pick::AsIs;
            if ui.radio(on, "").clicked() && !on {
                *picked = Some((it.id, Pick::AsIs));
            }
            ui.label(RichText::new("Their own tags, as they are").color(p.text));
        });
        ui.horizontal(|ui| {
            ui.label(RichText::new("Another release:").color(p.dim));
            let r = ui.add(egui::TextEdit::singleline(&mut it.other).hint_text("MusicBrainz ID or link").desired_width(300.0));
            let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if (ui.add_enabled(!it.other_busy, egui::Button::new(if it.other_busy { "Looking…" } else { "Use" })).clicked() || enter) && !it.other.trim().is_empty() {
                *look_other = Some(it.id);
            }
        });
        if let Some(e) = &it.other_error {
            ui.label(RichText::new(e).color(theme::ERR).small());
        }
    });
    ui.add_space(14.0);

    // The songs, side by side.
    theme::section_label(ui, "Songs");
    ui.add_space(4.0);
    let pr = it.proposal();
    egui::Grid::new(("import-songs", it.id)).striped(true).spacing([14.0, 4.0]).show(ui, |ui| {
        ui.label(RichText::new("File").color(p.faint).small());
        ui.label(RichText::new("").small());
        ui.label(RichText::new(if pr.is_some() { "On the release" } else { "Tags" }).color(p.faint).small());
        ui.label(RichText::new("Length").color(p.faint).small());
        ui.end_row();
        for (i, t) in it.src.tracks.iter().enumerate() {
            let file = t.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            ui.label(RichText::new(file).color(p.dim).small());
            ui.label(RichText::new("→").color(p.faint).small());
            match pr {
                Some(pr) => match pr.m.mapping.get(i).copied().flatten().map(|j| &pr.release.tracks[j]) {
                    Some(ct) => {
                        let num = if pr.release.discs > 1 { format!("{}.{:02}", ct.disc, ct.position) } else { format!("{:02}", ct.position) };
                        let colour = if enrich::similarity(&t.title, &ct.title) >= 0.9 { p.text } else { theme::WARN };
                        ui.label(RichText::new(format!("{num}  {}", ct.title)).color(colour));
                        let d = t.seconds.zip(ct.seconds).map(|(a, b)| (a - b).abs());
                        let colour = if d.is_some_and(|d| d > 5.0) { theme::WARN } else { p.faint };
                        ui.label(RichText::new(format!("{} / {}", mmss(t.seconds), mmss(ct.seconds))).color(colour).small());
                    }
                    None => {
                        ui.label(RichText::new(format!("not on this release: kept as \"{}\"", t.title)).color(theme::WARN));
                        ui.label(RichText::new(mmss(t.seconds)).color(p.faint).small());
                    }
                },
                None => {
                    let num = t.track.map(|n| format!("{n:02}  ")).unwrap_or_default();
                    let who = if t.artist.is_empty() { String::new() } else { format!("  ({})", t.artist) };
                    ui.label(RichText::new(format!("{num}{}{who}", t.title)).color(p.text));
                    ui.label(RichText::new(mmss(t.seconds)).color(p.faint).small());
                }
            }
            ui.end_row();
        }
    });
}
