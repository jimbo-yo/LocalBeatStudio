//! Now Playing's Lyrics tab (docs/adr/0002-lyrics.md): the song's `LYRICS`,
//! read from the FLAC here or from the server (`getLyricsBySongId`), on a
//! background thread. Synced lyrics follow the song (the current line
//! highlighted and kept in view; a click seeks to a line); plain lyrics
//! scroll. None: "Find lyrics" asks LRCLIB and writes them (engine::lyrics).

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use eframe::egui::{self, Color32, Sense};
use localbeat_core::config::Settings;
use localbeat_core::library::{Origin, Song};
use localbeat_core::lyrics::{self, Found};

use crate::theme;

#[derive(Clone)]
enum Load {
    Loading,
    Finding,
    None,
    /// Synced: (seconds, line). Plain: the text.
    Synced(Vec<(f64, String)>),
    Plain(String),
    Failed(String),
}

impl Load {
    fn from_text(text: Option<String>) -> Load {
        match text {
            Some(t) if lyrics::is_synced(&t) => Load::Synced(lyrics::parse_lrc(&t)),
            Some(t) => Load::Plain(t),
            None => Load::None,
        }
    }
}

/// What's shown, and a note under it (why there are none, server answers).
type Shown = Arc<Mutex<(Load, Option<String>)>>;

#[derive(Default)]
pub struct LyricsView {
    song: Option<PathBuf>,
    load: Option<Shown>,
    /// The synced line last scrolled to.
    followed: Option<usize>,
}

/// The song's lyrics as stored: a local FLAC's tag, or the server's answer.
fn read(s: &Settings, x: &Song) -> anyhow::Result<Option<String>> {
    if x.origin == Origin::Server {
        let id = localbeat_core::server_library::song_id(s, &x.path)
            .ok_or_else(|| anyhow::anyhow!("not a server song"))?;
        let (sub, _) = localbeat_core::server_library::client(s)
            .ok_or_else(|| anyhow::anyhow!("no music server login"))?;
        return sub.song_lyrics(&id);
    }
    lyrics::read_lyrics(&x.path)
}

impl LyricsView {
    fn start(&mut self, ctx: &egui::Context, first: Load, job: impl FnOnce() -> (Load, Option<String>) + Send + 'static) {
        let cell = Arc::new(Mutex::new((first, None)));
        self.load = Some(cell.clone());
        self.followed = None;
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let out = job();
            *cell.lock().unwrap() = out;
            ctx.request_repaint();
        });
    }

    /// Draws the tab for `x`, playing at `position`; returns a time to seek to.
    pub fn ui(&mut self, ui: &mut egui::Ui, s: &Settings, x: &Song, position: f64) -> Option<f64> {
        let p = theme::pal(ui);
        if self.song.as_ref() != Some(&x.path) {
            self.song = Some(x.path.clone());
            let (s2, x2) = (s.clone(), x.clone());
            self.start(ui.ctx(), Load::Loading, move || match read(&s2, &x2) {
                Ok(t) => (Load::from_text(t), None),
                Err(e) => (Load::Failed(format!("{e:#}")), None),
            });
        }
        let (load, note) = self.load.as_ref().map(|c| c.lock().unwrap().clone()).unwrap_or((Load::Loading, None));
        let quiet = |ui: &mut egui::Ui, t: &str| {
            ui.label(egui::RichText::new(t).font(theme::medium(15.0)).color(p.dim));
        };
        let mut seek = None;
        match load {
            Load::Loading => quiet(ui, "Reading lyrics…"),
            Load::Finding => quiet(ui, "Looking on LRCLIB…"),
            Load::Failed(e) => {
                quiet(ui, "The lyrics couldn't be read.");
                ui.label(egui::RichText::new(e).small().color(p.faint));
            }
            Load::None => {
                if x.codec != "FLAC" {
                    quiet(ui, "No lyrics. Lyrics are kept only in FLAC files.");
                } else {
                    quiet(ui, if note.is_some() { "LRCLIB has no lyrics for this song." } else { "No lyrics for this song yet." });
                    if let Some(n) = &note {
                        ui.label(egui::RichText::new(n).small().color(p.faint));
                    }
                    ui.add_space(8.0);
                    if link(ui, "Find lyrics").on_hover_text("Ask LRCLIB and keep them in the file").clicked() {
                        self.find(ui.ctx(), s, x);
                    }
                }
            }
            Load::Plain(text) => {
                if let Some(n) = &note {
                    ui.label(egui::RichText::new(n).small().color(p.faint));
                }
                egui::ScrollArea::vertical().id_salt("lyrics-plain").auto_shrink([false, false]).show(ui, |ui| {
                    ui.label(egui::RichText::new(text).font(theme::medium(16.0)).color(p.text));
                });
            }
            Load::Synced(lines) => {
                // The line being sung: the last one started.
                let cur = lines.iter().rposition(|(t, _)| *t <= position + 0.15);
                let follow = cur != self.followed;
                self.followed = cur;
                egui::ScrollArea::vertical().id_salt("lyrics-synced").auto_shrink([false, false]).show(ui, |ui| {
                    ui.add_space(8.0);
                    for (k, (t, line)) in lines.iter().enumerate() {
                        let now = Some(k) == cur;
                        let past = cur.is_some_and(|c| k < c);
                        let color: Color32 = if now { theme::link(ui) } else if past { p.faint } else { p.dim };
                        let text = if line.is_empty() { "♪" } else { line.as_str() };
                        let font = if now { theme::bold(20.0) } else { theme::medium(18.0) };
                        let r = ui.add(egui::Label::new(egui::RichText::new(text).font(font).color(color)).sense(Sense::click()));
                        if r.hovered() {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        if r.clicked() {
                            seek = Some(*t);
                        }
                        if now && follow {
                            r.scroll_to_me(Some(egui::Align::Center));
                        }
                        ui.add_space(6.0);
                    }
                    ui.add_space(ui.available_height().max(120.0));
                });
            }
        }
        seek
    }

    /// `LOCALBEAT_DEMO=now-lyrics`: made-up synced lines for the song at `path`.
    pub fn demo(&mut self, path: &std::path::Path) {
        let text = "[00:00.50]The radio hums a city name\n[00:04.00]Lights on the water, none the same\n[00:08.00]\n\
                    [00:10.00]We counted every passing train\n[00:14.00]And sang along to the rain\n[00:18.00]Turn it up, turn it up\n\
                    [00:22.00]Till the morning comes\n[00:26.00]\n[00:30.00]The radio hums a city name";
        self.song = Some(path.to_path_buf());
        self.load = Some(Arc::new(Mutex::new((Load::from_text(Some(text.into())), None))));
        self.followed = None;
    }

    fn find(&mut self, ctx: &egui::Context, s: &Settings, x: &Song) {
        let (s2, x2) = (s.clone(), x.clone());
        self.start(ctx, Load::Finding, move || match localbeat_engine::lyrics::find_for_song(&s2, &x2) {
            Ok((found, notes)) => {
                let note = notes.into_iter().next();
                match found {
                    // Show what's in the file now (other lyrics may have been kept).
                    Some(Found::Synced(_) | Found::Plain(_)) => match read(&s2, &x2) {
                        Ok(Some(t)) => (Load::from_text(Some(t)), note),
                        _ => (Load::from_text(found.and_then(|f| f.text().map(str::to_string))), note),
                    },
                    Some(Found::Instrumental) => (Load::None, Some("LRCLIB says it's instrumental.".into())),
                    Some(Found::NotFound) => (Load::None, Some(note.unwrap_or_else(|| "Not on LRCLIB.".into()))),
                    None => (Load::None, Some(note.unwrap_or_else(|| "LRCLIB couldn't be reached.".into()))),
                }
            }
            Err(e) => (Load::Failed(format!("{e:#}")), None),
        });
    }
}

fn link(ui: &mut egui::Ui, label: &str) -> egui::Response {
    let r = ui.add(egui::Label::new(egui::RichText::new(label).font(theme::medium(15.0)).color(theme::link(ui))).sense(Sense::click()));
    if r.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    r
}

/// Review tags' "Find lyrics" card: the whole library's FLAC songs through
/// `engine::lyrics::find_lyrics` on a background thread (resumable: songs
/// already looked up are skipped), with progress and Stop.
#[derive(Default)]
pub struct LyricsBatch {
    progress: Option<Arc<Mutex<localbeat_engine::lyrics::Progress>>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    /// Log lines from a finished run, handed out once.
    finished: Arc<Mutex<Option<Vec<String>>>>,
    /// The last run's summary, shown on the card.
    last: Option<String>,
}

impl LyricsBatch {
    fn running(&self) -> bool {
        self.progress.is_some()
    }

    /// Draws the card; returns lines for the activity log.
    pub fn ui(&mut self, ui: &mut egui::Ui, s: &Settings, lib: Option<&Arc<localbeat_core::library::Library>>) -> Vec<String> {
        let p = theme::pal(ui);
        let mut log = Vec::new();
        if let Some(lines) = self.finished.lock().unwrap().take() {
            self.progress = None;
            self.last = lines.first().cloned();
            log = lines;
        }
        theme::card(ui).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("Find lyrics").font(theme::bold(16.0)));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if self.running() {
                        let stopping = self.stop.load(std::sync::atomic::Ordering::Relaxed);
                        if theme::button(ui, Some(theme::Icon::Stop), if stopping { "Stopping…" } else { "Stop" }, theme::Kind::Secondary).clicked() {
                            self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
                        }
                    } else if let Some(lib) = lib
                        && theme::button(ui, None, "Find lyrics", theme::Kind::Primary).clicked()
                    {
                        self.start(ui.ctx(), s, lib.clone());
                    }
                });
            });
            ui.label(
                egui::RichText::new(
                    "Looks every FLAC song up on LRCLIB (about one a second) and keeps the lyrics in its file, here and on the \
                     music server. Songs already looked up are skipped, so it can be stopped and started again. Lyrics already \
                     in a file are never replaced.",
                )
                .color(p.dim),
            );
            if let Some(prog) = &self.progress {
                let x = prog.lock().unwrap().clone();
                ui.add_space(6.0);
                let frac = if x.total > 0 { x.done as f32 / x.total as f32 } else { 0.0 };
                ui.add(egui::ProgressBar::new(frac).desired_height(6.0));
                ui.label(
                    egui::RichText::new(format!(
                        "{} / {} · {} synced, {} plain, {} not found{}",
                        x.done,
                        x.total,
                        x.synced,
                        x.plain,
                        x.not_found,
                        if x.current.is_empty() { String::new() } else { format!(" · {}", x.current) }
                    ))
                    .color(p.dim),
                );
                ui.ctx().request_repaint_after(std::time::Duration::from_millis(250));
            } else if let Some(last) = &self.last {
                ui.add_space(4.0);
                ui.label(egui::RichText::new(last).color(p.dim));
            } else if lib.is_none() {
                ui.label(egui::RichText::new("The library is still loading.").color(p.faint));
            }
        });
        log
    }

    fn start(&mut self, ctx: &egui::Context, s: &Settings, lib: Arc<localbeat_core::library::Library>) {
        let prog = Arc::new(Mutex::new(localbeat_engine::lyrics::Progress::default()));
        self.progress = Some(prog.clone());
        self.stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (stop, finished, s, ctx) = (self.stop.clone(), self.finished.clone(), s.clone(), ctx.clone());
        std::thread::spawn(move || {
            let songs: Vec<&Song> = lib.songs.iter().filter(|x| x.codec == "FLAC").collect();
            let r = localbeat_engine::lyrics::find_lyrics(&s, &songs, false, &stop, &|x| {
                *prog.lock().unwrap() = x.clone();
            });
            let lines = match r {
                Ok((x, notes)) => std::iter::once(x.summary()).chain(notes.into_iter().map(|n| format!("Lyrics: {n}"))).collect(),
                Err(e) => vec![format!("Lyrics: {e:#}")],
            };
            *finished.lock().unwrap() = Some(lines);
            ctx.request_repaint();
        });
    }
}
