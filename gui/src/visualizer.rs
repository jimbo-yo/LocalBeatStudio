//! The music visualisations: live spectrum bars (a strip in the player bar,
//! the big view on Now Playing's Visualizer tab) and the waveform seek bar.
//! The analysis is in `localbeat_player::visual`; this is the drawing and
//! the background work.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use eframe::egui::{self, Color32, Painter, Pos2, Rect, Sense, Ui, pos2, vec2};
use localbeat_player::Player;
use localbeat_player::visual::{FFT_SIZE, Spectrum};

use crate::theme::{self, BRASS, BRASS_DARK, SAGE};

/// Bands the analyser computes; the player-bar strip shows fewer (each the
/// loudest of a group).
const BANDS: usize = 48;

/// What the big view draws.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Spectrum,
    Scope,
}

/// The live analyser, updated at most once per frame by whoever draws first.
pub struct Visualizer {
    spectrum: Spectrum,
    /// The newest audio (fading out once nothing new comes), and where the
    /// tap is read into.
    samples: Vec<f32>,
    fresh: Vec<f32>,
    last_head: u64,
    last_pass: Option<u64>,
    last_time: f64,
    pub mode: Mode,
}

impl Default for Visualizer {
    fn default() -> Self {
        Visualizer {
            spectrum: Spectrum::new(BANDS),
            samples: vec![0.0; FFT_SIZE],
            fresh: vec![0.0; FFT_SIZE],
            last_head: 0,
            last_pass: None,
            last_time: 0.0,
            mode: Mode::Spectrum,
        }
    }
}

impl Visualizer {
    /// Takes the newest audio and moves the bars; asks for the next frame
    /// while anything moves (`fps` = how smooth this place needs it).
    fn update(&mut self, ctx: &egui::Context, player: &Player, fps: u32) {
        let pass = ctx.cumulative_pass_nr();
        if self.last_pass != Some(pass) {
            self.last_pass = Some(pass);
            let now = ctx.input(|i| i.time);
            let dt = if self.last_time == 0.0 { 0.0 } else { (now - self.last_time) as f32 };
            self.last_time = now;
            let (head, rate) = player.scope(&mut self.fresh);
            if head != self.last_head {
                self.last_head = head;
                std::mem::swap(&mut self.samples, &mut self.fresh);
                self.spectrum.update(&self.samples, rate, dt);
            } else {
                // Paused, stopped, between songs: everything falls and the
                // scope line flattens.
                self.spectrum.decay(dt);
                let k = (-dt / 0.15).exp();
                self.samples.iter_mut().for_each(|s| *s *= k);
            }
        }
        let moving = self.spectrum.active() || self.samples.iter().any(|s| s.abs() > 1e-3);
        if moving {
            ctx.request_repaint_after(Duration::from_millis(1000 / fps.max(1) as u64));
        }
    }

    /// The small strip in the player bar. Returns its response (clicked =
    /// open the big view).
    pub fn mini(&mut self, ui: &mut Ui, player: &Player, size: egui::Vec2) -> egui::Response {
        self.update(ui.ctx(), player, 30);
        let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
        let bars = 14;
        let group = |v: &[f32]| -> Vec<f32> {
            (0..bars)
                .map(|b| {
                    let (lo, hi) = (b * v.len() / bars, ((b + 1) * v.len() / bars).max(b * v.len() / bars + 1));
                    v[lo..hi].iter().copied().fold(0.0, f32::max)
                })
                .collect()
        };
        let levels = group(self.spectrum.bands());
        let hot = resp.hovered();
        let p = theme::pal(ui);
        let painter = ui.painter_at(rect);
        let gap = 2.0;
        let w = (rect.width() - gap * (bars - 1) as f32) / bars as f32;
        for (i, &v) in levels.iter().enumerate() {
            let x = rect.left() + i as f32 * (w + gap);
            let h = (rect.height() * v).max(2.0);
            let bar = Rect::from_min_max(pos2(x, rect.bottom() - h), pos2(x + w, rect.bottom()));
            let c = if v < 0.01 { p.line } else { theme::lerp(BRASS_DARK, BRASS, (0.4 + v).min(1.0)) };
            painter.rect_filled(bar, 1.0, if hot { theme::lerp(c, Color32::WHITE, 0.15) } else { c });
        }
        if hot {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        resp.on_hover_text("Visualizer")
    }

    /// The big view: fills `rect`.
    pub fn big(&mut self, ui: &mut Ui, player: &Player, rect: Rect) {
        self.update(ui.ctx(), player, 60);
        let painter = ui.painter_at(rect);
        let dark = ui.visuals().dark_mode;
        match self.mode {
            Mode::Spectrum => paint_spectrum(&painter, rect, self.spectrum.bands(), self.spectrum.peaks(), dark),
            Mode::Scope => paint_scope(&painter, rect, &self.samples, dark),
        }
    }
}

/// Bars from the floor up with their peaks above them and a faint
/// reflection below (the bottom fifth of `rect`).
fn paint_spectrum(painter: &Painter, rect: Rect, bands: &[f32], peaks: &[f32], dark: bool) {
    let n = bands.len().max(1);
    let floor = rect.top() + rect.height() * 0.8;
    let tall = floor - rect.top();
    let gap = (rect.width() / n as f32 * 0.25).clamp(1.0, 6.0);
    let w = (rect.width() - gap * (n - 1) as f32) / n as f32;
    let top_colour = if dark { Color32::from_rgb(0xF2, 0xD3, 0x8C) } else { BRASS };
    let reflect_alpha = if dark { 0.22 } else { 0.18 };
    let line = if dark { theme::DARK.line } else { theme::LIGHT.line };
    painter.line_segment([pos2(rect.left(), floor + 1.0), pos2(rect.right(), floor + 1.0)], egui::Stroke::new(1.0, line));
    for (i, (&v, &pk)) in bands.iter().zip(peaks).enumerate() {
        let x = rect.left() + i as f32 * (w + gap);
        if v < 0.005 && pk < 0.02 {
            continue;
        }
        let h = tall * v;
        // Darker at the foot, bright at the top of a loud bar.
        let foot = BRASS_DARK;
        let head = theme::lerp(BRASS, top_colour, v);
        gradient_rect(painter, Rect::from_min_max(pos2(x, floor - h), pos2(x + w, floor)), head, foot);
        let r = (h * 0.35).min(rect.bottom() - floor);
        let fade = |c: Color32, a: f32| Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), (255.0 * a) as u8);
        gradient_rect(
            painter,
            Rect::from_min_max(pos2(x, floor + 2.0), pos2(x + w, floor + 2.0 + r)),
            fade(foot, reflect_alpha),
            fade(foot, 0.0),
        );
        if pk > 0.02 {
            let y = floor - tall * pk - 4.0;
            painter.rect_filled(Rect::from_min_max(pos2(x, y), pos2(x + w, y + 2.5)), 1.0, SAGE);
        }
    }
}

/// A rectangle shaded from `top` to `bottom`.
fn gradient_rect(painter: &Painter, r: Rect, top: Color32, bottom: Color32) {
    if r.height() <= 0.0 || r.width() <= 0.0 {
        return;
    }
    let mut mesh = egui::Mesh::default();
    mesh.colored_vertex(r.left_top(), top);
    mesh.colored_vertex(r.right_top(), top);
    mesh.colored_vertex(r.left_bottom(), bottom);
    mesh.colored_vertex(r.right_bottom(), bottom);
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(1, 3, 2);
    painter.add(egui::Shape::mesh(mesh));
}

/// The newest ~25 ms as a line (an oscilloscope), started on a rising zero
/// crossing so a steady tone stands still.
fn paint_scope(painter: &Painter, rect: Rect, samples: &[f32], dark: bool) {
    let show = 1024.min(samples.len() / 2);
    let search = &samples[..samples.len() - show];
    let start = (1..search.len()).rev().take(1024).find(|&i| search[i - 1] < 0.0 && search[i] >= 0.0).unwrap_or(search.len());
    let part = &samples[start..start + show];
    let mid = rect.center().y;
    let amp = rect.height() * 0.45;
    let pts: Vec<Pos2> = part
        .iter()
        .enumerate()
        .map(|(i, &s)| pos2(rect.left() + rect.width() * i as f32 / (show - 1) as f32, mid - s.clamp(-1.0, 1.0) * amp))
        .collect();
    let line = if dark { theme::DARK.line } else { theme::LIGHT.line };
    painter.line_segment([pos2(rect.left(), mid), pos2(rect.right(), mid)], egui::Stroke::new(1.0, line));
    let glow = Color32::from_rgba_unmultiplied(BRASS.r(), BRASS.g(), BRASS.b(), 60);
    painter.add(egui::Shape::line(pts.clone(), egui::Stroke::new(6.0, glow)));
    painter.add(egui::Shape::line(pts, egui::Stroke::new(2.0, BRASS)));
}

/// Waveform outlines for the seek bar, worked out on a background thread
/// the first time a song plays and kept for the session.
pub struct Waveforms {
    done: HashMap<PathBuf, Arc<Vec<f32>>>,
    /// The song being worked on, and its stop switch.
    pending: Option<(PathBuf, Arc<AtomicBool>)>,
    tx: Sender<(PathBuf, Option<Vec<f32>>)>,
    rx: Receiver<(PathBuf, Option<Vec<f32>>)>,
}

/// Values per song (the bar picks from them for its width).
const BUCKETS: usize = 600;
/// Songs kept in memory (2.4 KB each).
const KEEP: usize = 500;

impl Default for Waveforms {
    fn default() -> Self {
        let (tx, rx) = channel();
        Waveforms { done: HashMap::new(), pending: None, tx, rx }
    }
}

impl Waveforms {
    /// The outline of `path`, if ready; starts it otherwise (a song that
    /// wouldn't decode gets an empty one: the plain bar).
    pub fn get(&mut self, ctx: &egui::Context, path: &Path) -> Option<Arc<Vec<f32>>> {
        while let Ok((p, w)) = self.rx.try_recv() {
            if self.pending.as_ref().is_some_and(|(q, _)| *q == p) {
                self.pending = None;
            }
            if self.done.len() >= KEEP {
                self.done.clear();
            }
            self.done.insert(p, Arc::new(w.unwrap_or_default()));
        }
        if let Some(w) = self.done.get(path) {
            return Some(w.clone());
        }
        if self.pending.as_ref().is_some_and(|(q, _)| q == path) {
            return None;
        }
        // Another song now: the old one isn't needed any more.
        if let Some((_, stop)) = self.pending.take() {
            stop.store(true, Ordering::Relaxed);
        }
        let stop = Arc::new(AtomicBool::new(false));
        self.pending = Some((path.to_path_buf(), stop.clone()));
        let (tx, p, ctx) = (self.tx.clone(), path.to_path_buf(), ctx.clone());
        let _ = std::thread::Builder::new().name("waveform".into()).spawn(move || {
            let w = localbeat_player::visual::waveform(&p, BUCKETS, &stop);
            if stop.load(Ordering::Relaxed) {
                return;
            }
            let _ = tx.send((p, w.ok()));
            ctx.request_repaint();
        });
        None
    }
}

/// The seek bar drawn as the song's waveform (played part in brass); the
/// plain bar while the outline isn't ready. Same contract as
/// [`theme::seek_bar`]: returns the fraction picked by a click or drag.
pub fn wave_seek_bar(ui: &mut Ui, width: f32, height: f32, fraction: f32, preview: &mut Option<f32>, wave: Option<&[f32]>) -> Option<f32> {
    let Some(wave) = wave.filter(|w| !w.is_empty()) else {
        // Centred in the same height so nothing jumps when the outline lands.
        let mut out = None;
        ui.allocate_ui_with_layout(vec2(width, height), egui::Layout::left_to_right(egui::Align::Center), |ui| {
            ui.set_min_height(height);
            out = theme::seek_bar(ui, width, fraction, preview);
        });
        return out;
    };
    let (rect, resp) = ui.allocate_exact_size(vec2(width, height), Sense::click_and_drag());
    let p = theme::pal(ui);
    let at = |pos: Pos2| ((pos.x - rect.left()) / rect.width()).clamp(0.0, 1.0);
    let mut result = None;
    if resp.dragged()
        && let Some(pos) = resp.interact_pointer_pos()
    {
        *preview = Some(at(pos));
    }
    if resp.drag_stopped() || resp.clicked() {
        if let Some(pos) = resp.interact_pointer_pos() {
            result = Some(at(pos));
        }
        *preview = None;
    }
    let f = preview.unwrap_or(fraction).clamp(0.0, 1.0);
    let hot = resp.hovered() || resp.dragged();
    let hover_x = resp.hover_pos().map(|h| h.x);
    let step = if height >= 24.0 { 3.0 } else { 2.5 };
    let bar_w = step - 1.0;
    let n = (rect.width() / step).floor().max(1.0) as usize;
    let mid = rect.center().y;
    let play_x = rect.left() + rect.width() * f;
    let painter = ui.painter_at(rect.expand(2.0));
    for i in 0..n {
        // The loudest of the values under this bar.
        let (lo, hi) = (i * wave.len() / n, ((i + 1) * wave.len() / n).max(i * wave.len() / n + 1).min(wave.len()));
        let v = wave[lo.min(hi - 1)..hi].iter().copied().fold(0.0, f32::max);
        let x = rect.left() + i as f32 * step;
        let h = (rect.height() * (0.12 + 0.88 * v)).max(2.0);
        let played = x + bar_w * 0.5 <= play_x;
        let mut c = if played { BRASS } else if ui.visuals().dark_mode { theme::lerp(p.line, p.faint, 0.45) } else { p.line };
        if hot && !played && hover_x.is_some_and(|hx| x <= hx) {
            // Up to the pointer: where a click would go.
            c = theme::lerp(c, BRASS, 0.35);
        }
        painter.rect_filled(Rect::from_center_size(pos2(x + bar_w * 0.5, mid), vec2(bar_w, h)), 1.0, c);
    }
    if hot {
        painter.line_segment([pos2(play_x, rect.top()), pos2(play_x, rect.bottom())], egui::Stroke::new(2.0, Color32::WHITE));
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    result
}
