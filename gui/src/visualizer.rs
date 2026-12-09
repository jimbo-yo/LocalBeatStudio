//! The music visualisations: live styles (a spectrum strip in the player
//! bar; 3D terrain, particles, spectrum bars and a scope on Now Playing's
//! Visualizer tab and on the full-screen stage) and the waveform seek bar.
//! The analysis is in `localbeat_player::visual`; this is the drawing and
//! the background work. Everything is drawn with egui's painter (no
//! shaders): the 3D is projected here by hand.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use eframe::egui::{self, Color32, Painter, Pos2, Rect, Sense, Ui, pos2, vec2};
use localbeat_player::Player;
use localbeat_player::visual::{BeatDetector, FFT_SIZE, Spectrum};

use crate::theme::{self, BRASS, BRASS_DARK, SAGE};

/// Bands the analyser computes; the player-bar strip shows fewer (each the
/// loudest of a group).
pub const BANDS: usize = 48;
/// Rows of spectrum history in the terrain, and how often one is added.
const ROWS: usize = 48;
const ROW_EVERY: f32 = 1.0 / 30.0;
const PARTICLES: usize = 700;
/// How far away new particles start (the camera is at 0).
const FAR: f32 = 3.0;

/// The big view's style. Saved with the player session.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Terrain,
    Particles,
    /// Needs the GPU (viz_gpu.rs).
    Liquid,
    Spectrum,
    Scope,
}

impl Mode {
    const ALL: [Mode; 5] = [Mode::Terrain, Mode::Particles, Mode::Liquid, Mode::Spectrum, Mode::Scope];

    /// The styles this computer can draw (Liquid only with the GPU).
    pub fn available() -> Vec<Mode> {
        let gpu = crate::viz_gpu::available();
        Mode::ALL.into_iter().filter(|&m| gpu || m != Mode::Liquid).collect()
    }

    pub fn label(self) -> &'static str {
        match self {
            Mode::Terrain => "Terrain",
            Mode::Particles => "Particles",
            Mode::Liquid => "Liquid",
            Mode::Spectrum => "Spectrum",
            Mode::Scope => "Scope",
        }
    }

    /// The next (or with `by` = -1, previous) style, wrapping round.
    pub fn step(self, by: i32) -> Mode {
        Self::step_in(&Mode::available(), self, by)
    }

    fn step_in(list: &[Mode], from: Mode, by: i32) -> Mode {
        let i = list.iter().position(|&m| m == from).unwrap_or(0) as i32;
        list[(i + by).rem_euclid(list.len() as i32) as usize]
    }
}

/// The colours of the big styles, taken from the cover playing.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Colours {
    /// Background at the top, and near the horizon.
    sky: Color32,
    horizon: Color32,
    /// Ground / fill under the terrain lines.
    ground: Color32,
    low: Color32,
    mid: Color32,
    high: Color32,
    /// Peaks and sparks: a contrasting hue.
    spark: Color32,
}

/// Brass and sage (no cover, or a grey one).
const BRASS_COLOURS: Colours = Colours {
    sky: Color32::from_rgb(0x0E, 0x0A, 0x08),
    horizon: Color32::from_rgb(0x3A, 0x26, 0x12),
    ground: Color32::from_rgb(0x12, 0x0D, 0x0A),
    low: BRASS_DARK,
    mid: BRASS,
    high: Color32::from_rgb(0xF2, 0xD3, 0x8C),
    spark: SAGE,
};

fn colours(accent: Option<Color32>) -> Colours {
    let Some(a) = accent else { return BRASS_COLOURS };
    let (h, s, _) = to_hsv(a);
    if s < 0.18 {
        return BRASS_COLOURS;
    }
    Colours {
        sky: hsv(h, 0.55, 0.07),
        horizon: hsv(h, 0.65, 0.26),
        ground: hsv(h, 0.5, 0.06),
        low: hsv(h, 0.8, 0.5),
        mid: hsv(h, 0.7, 0.88),
        high: hsv(h + 25.0, 0.3, 1.0),
        spark: hsv(h + 150.0, 0.45, 0.95),
    }
}

fn to_hsv(c: Color32) -> (f32, f32, f32) {
    let (r, g, b) = (c.r() as f32 / 255.0, c.g() as f32 / 255.0, c.b() as f32 / 255.0);
    let max = r.max(g).max(b);
    let d = max - r.min(g).min(b);
    let h = if d == 0.0 {
        0.0
    } else if max == r {
        60.0 * ((g - b) / d).rem_euclid(6.0)
    } else if max == g {
        60.0 * ((b - r) / d + 2.0)
    } else {
        60.0 * ((r - g) / d + 4.0)
    };
    (h, if max == 0.0 { 0.0 } else { d / max }, max)
}

fn hsv(h: f32, s: f32, v: f32) -> Color32 {
    let h = h.rem_euclid(360.0) / 60.0;
    let c = v * s;
    let x = c * (1.0 - (h % 2.0 - 1.0).abs());
    let (r, g, b) = match h as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = v - c;
    let u = |f: f32| ((f + m) * 255.0).round() as u8;
    Color32::from_rgb(u(r), u(g), u(b))
}

fn with_alpha(c: Color32, a: f32) -> Color32 {
    Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), (a.clamp(0.0, 1.0) * 255.0) as u8)
}

struct Particle {
    x: f32,
    y: f32,
    z: f32,
    /// 0..1: which colour (mid → high, sparks at the top).
    tint: f32,
}

/// The live analyser and the state of the moving styles, updated at most
/// once per frame by whoever draws first.
pub struct Visualizer {
    spectrum: Spectrum,
    /// The newest audio (fading out once nothing new comes), and where the
    /// tap is read into.
    samples: Vec<f32>,
    fresh: Vec<f32>,
    last_head: u64,
    last_pass: Option<u64>,
    last_time: f64,
    /// Seconds between the last two frames.
    dt: f32,
    pub mode: Mode,
    /// Terrain rows, newest first, and time since the newest was added.
    history: VecDeque<Vec<f32>>,
    row_clock: f32,
    beats: BeatDetector,
    /// 1 on a beat, falling to 0 in ~0.2 s.
    pub beat: f32,
    /// Overall level (smoothed) and how alive the music is (1 playing, 0
    /// stopped: the moving styles slow to a halt).
    energy: f32,
    live: f32,
    particles: Vec<Particle>,
    /// Particle field rotation (radians), and how far it has flown (the
    /// GPU field's position).
    spin: f32,
    travel: f32,
    /// Bass and mids (smoothed), for the GPU styles.
    bass: f32,
    mids: f32,
    rng: u32,
    colours: Colours,
}

impl Default for Visualizer {
    fn default() -> Self {
        let mut v = Visualizer {
            spectrum: Spectrum::new(BANDS),
            samples: vec![0.0; FFT_SIZE],
            fresh: vec![0.0; FFT_SIZE],
            last_head: 0,
            last_pass: None,
            last_time: 0.0,
            dt: 0.0,
            mode: Mode::default(),
            history: VecDeque::with_capacity(crate::viz_gpu::ROWS + 1),
            row_clock: 0.0,
            beats: BeatDetector::default(),
            beat: 0.0,
            energy: 0.0,
            live: 0.0,
            particles: Vec::with_capacity(PARTICLES),
            spin: 0.0,
            travel: 0.0,
            bass: 0.0,
            mids: 0.0,
            rng: 0x9E37_79B9,
            colours: BRASS_COLOURS,
        };
        for _ in 0..PARTICLES {
            let z = 0.05 + v.random() * (FAR - 0.05);
            let p = v.new_particle(z);
            v.particles.push(p);
        }
        v
    }
}

impl Visualizer {
    pub fn with_mode(mode: Mode) -> Self {
        Visualizer { mode, ..Default::default() }
    }

    /// xorshift: 0..1.
    fn random(&mut self) -> f32 {
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.rng = x;
        (x >> 8) as f32 / (1u32 << 24) as f32
    }

    fn new_particle(&mut self, z: f32) -> Particle {
        loop {
            let (x, y) = (self.random() * 2.4 - 1.2, self.random() * 2.4 - 1.2);
            // Keep the very centre clear (they'd fly straight at the camera).
            if x.abs() > 0.06 || y.abs() > 0.06 {
                let tint = self.random();
                return Particle { x, y, z, tint };
            }
        }
    }

    /// Takes the newest audio and moves everything on; asks for the next
    /// frame while anything moves (`fps` = how smooth this place needs it).
    fn update(&mut self, ctx: &egui::Context, player: &Player, fps: u32) {
        let pass = ctx.cumulative_pass_nr();
        if self.last_pass != Some(pass) {
            self.last_pass = Some(pass);
            let now = ctx.input(|i| i.time);
            let dt = if self.last_time == 0.0 { 0.0 } else { ((now - self.last_time) as f32).min(0.25) };
            self.last_time = now;
            self.dt = dt;
            let (head, rate) = player.scope(&mut self.fresh);
            let fresh = head != self.last_head;
            if fresh {
                self.last_head = head;
                std::mem::swap(&mut self.samples, &mut self.fresh);
                self.spectrum.update(&self.samples, rate, dt);
                let raw = self.spectrum.raw();
                let bass = raw[..5].iter().sum::<f32>() / 5.0;
                if self.beats.update(bass, dt) {
                    self.beat = 1.0;
                }
            } else {
                // Paused, stopped, between songs: everything falls and the
                // scope line flattens.
                self.spectrum.decay(dt);
                let k = (-dt / 0.15).exp();
                self.samples.iter_mut().for_each(|s| *s *= k);
            }
            self.step(dt, fresh);
        }
        let moving = self.live > 0.01 || self.spectrum.active() || self.samples.iter().any(|s| s.abs() > 1e-3);
        if moving {
            ctx.request_repaint_after(Duration::from_millis(1000 / fps.max(1) as u64));
        }
    }

    /// Moves the terrain, the particles and the pulses on by `dt` seconds.
    fn step(&mut self, dt: f32, fresh: bool) {
        self.beat *= (-dt / 0.2).exp();
        let bands = self.spectrum.bands();
        let level = bands.iter().sum::<f32>() / bands.len() as f32;
        self.energy += (level - self.energy) * (1.0 - (-dt / 0.15).exp());
        let target = if fresh { 1.0 } else { 0.0 };
        self.live += (target - self.live) * (1.0 - (-dt / 0.4).exp());
        if self.live < 0.005 && !fresh {
            self.live = 0.0;
        }
        // Terrain: a new row every ROW_EVERY while anything moves.
        if self.live > 0.0 || self.spectrum.active() {
            self.row_clock += dt;
            while self.row_clock >= ROW_EVERY {
                self.row_clock -= ROW_EVERY;
                self.history.push_front(self.spectrum.bands().to_vec());
                // The GPU terrain shows more history than the drawn one.
                self.history.truncate(crate::viz_gpu::ROWS);
            }
        }
        // Particles fly at the camera, faster with the music and on beats.
        let speed = (0.35 + 1.8 * self.energy + 3.0 * self.beat) * self.live;
        let mid = bands[BANDS / 3..2 * BANDS / 3].iter().sum::<f32>() / (BANDS / 3) as f32;
        let bass = bands[..5].iter().sum::<f32>() / 5.0;
        let k = 1.0 - (-dt / 0.12).exp();
        self.mids += (mid - self.mids) * k;
        self.bass += (bass - self.bass) * k;
        self.spin += dt * (0.05 + 0.6 * mid) * self.live;
        self.travel = (self.travel + speed * dt) % 4000.0;
        for i in 0..self.particles.len() {
            self.particles[i].z -= speed * dt;
            if self.particles[i].z < 0.05 {
                let z = FAR - self.random() * 0.2;
                self.particles[i] = self.new_particle(z);
            }
        }
    }

    /// Eases the colours towards the cover's (a new album fades in).
    fn follow_colours(&mut self, accent: Option<Color32>, dt: f32) {
        let want = colours(accent);
        let t = 1.0 - (-dt / 0.6).exp();
        let c = &mut self.colours;
        for (a, b) in [
            (&mut c.sky, want.sky),
            (&mut c.horizon, want.horizon),
            (&mut c.ground, want.ground),
            (&mut c.low, want.low),
            (&mut c.mid, want.mid),
            (&mut c.high, want.high),
            (&mut c.spark, want.spark),
        ] {
            *a = if t >= 0.999 || *a == b { b } else { theme::lerp(*a, b, t.max(0.02)) };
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

    /// The big view in `rect`, in the cover's colours (`accent`). `framed`:
    /// on a page (rounded backdrop), else the full-screen stage.
    pub fn big(&mut self, ui: &mut Ui, player: &Player, rect: Rect, accent: Option<Color32>, framed: bool) {
        self.update(ui.ctx(), player, 60);
        let dt = ui.input(|i| i.stable_dt).min(0.25);
        self.follow_colours(accent, dt);
        let painter = ui.painter_at(rect);
        let dark = ui.visuals().dark_mode;
        let gpu = crate::viz_gpu::available();
        let style = match self.mode {
            Mode::Terrain => Some(crate::viz_gpu::Style::Terrain),
            Mode::Particles => Some(crate::viz_gpu::Style::Particles),
            Mode::Liquid => Some(crate::viz_gpu::Style::Liquid),
            _ => None,
        };
        if gpu && let Some(style) = style {
            let ppp = ui.ctx().pixels_per_point();
            let size = [(rect.width() * ppp).round() as u32, (rect.height() * ppp).round() as u32];
            let frame = self.gpu_frame(style, size);
            painter.add(eframe::egui_wgpu::Callback::new_paint_callback(rect, frame));
            return;
        }
        match self.mode {
            // Liquid without the GPU (a saved style on another computer).
            Mode::Terrain | Mode::Liquid => self.paint_terrain(&painter, rect, framed),
            Mode::Particles => self.paint_particles(&painter, rect, framed),
            Mode::Spectrum => {
                if !framed {
                    painter.rect_filled(rect, 0.0, self.colours.sky);
                }
                paint_spectrum(&painter, rect.shrink2(vec2(rect.width() * if framed { 0.0 } else { 0.06 }, 0.0)), self.spectrum.bands(), self.spectrum.peaks(), dark || !framed)
            }
            Mode::Scope => {
                if !framed {
                    painter.rect_filled(rect, 0.0, self.colours.sky);
                }
                paint_scope(&painter, rect, &self.samples, dark || !framed)
            }
        }
    }

    /// What the GPU styles need this frame.
    fn gpu_frame(&self, style: crate::viz_gpu::Style, size: [u32; 2]) -> crate::viz_gpu::Frame {
        use crate::viz_gpu::{Frame, Params, ROWS as GPU_ROWS};
        let c = &self.colours;
        let rgb = |c: Color32| [c.r() as f32 / 255.0, c.g() as f32 / 255.0, c.b() as f32 / 255.0];
        let mut history = Vec::with_capacity(BANDS * GPU_ROWS);
        for row in self.history.iter().take(GPU_ROWS) {
            history.extend_from_slice(&row[..BANDS.min(row.len())]);
            history.resize(history.len().next_multiple_of(BANDS), 0.0);
        }
        let speed = 0.35 + 1.8 * self.energy + 3.0 * self.beat;
        let p = Params {
            colours: [rgb(c.sky), rgb(c.horizon), rgb(c.ground), rgb(c.low), rgb(c.mid), rgb(c.high), rgb(c.spark)],
            time: self.last_time as f32,
            beat: self.beat,
            energy: self.energy,
            live: self.live,
            travel: self.travel,
            spin: self.spin,
            row_frac: (self.row_clock / ROW_EVERY).clamp(0.0, 1.0),
            rows: self.history.len().min(GPU_ROWS),
            bands: BANDS,
            tail: speed * 0.035 * self.live,
            bass: self.bass,
            mids: self.mids,
            dt: self.dt,
        };
        let wave = self.samples[self.samples.len().saturating_sub(1024)..].to_vec();
        Frame::new(style, size, &p, history, wave)
    }

    /// Background: sky darkening upwards from a glow at the horizon.
    fn paint_sky(&self, painter: &Painter, rect: Rect, horizon_y: f32, framed: bool) {
        let c = &self.colours;
        let glow = theme::lerp(c.horizon, c.mid, 0.15 * self.beat);
        let top = Rect::from_min_max(rect.min, pos2(rect.right(), horizon_y));
        gradient_rect(painter, top, c.sky, glow);
        gradient_rect(painter, Rect::from_min_max(pos2(rect.left(), horizon_y), rect.max), glow, c.ground);
        if framed {
            // Soften the corners into the page.
            painter.rect_stroke(rect, 12.0, egui::Stroke::new(1.0, with_alpha(c.mid, 0.12)), egui::StrokeKind::Inside);
        }
    }

    /// The spectrum's last ~1.5 s as a mountain range: the newest row in
    /// front, older rows receding to the horizon, bass in the middle. A sun
    /// on the horizon pulses on the beat.
    fn paint_terrain(&self, painter: &Painter, rect: Rect, framed: bool) {
        let c = self.colours;
        let horizon = rect.top() + rect.height() * 0.42;
        self.paint_sky(painter, rect, horizon, framed);
        let centre_x = rect.center().x;
        // The sun, behind everything.
        let sun_r = rect.height().min(rect.width()) * 0.16 * (1.0 + 0.12 * self.beat);
        for k in (1..=4).rev() {
            let r = sun_r * (1.0 + 0.35 * k as f32);
            painter.circle_filled(pos2(centre_x, horizon), r, with_alpha(c.high, 0.035 + 0.03 * self.beat));
        }
        painter.circle_filled(pos2(centre_x, horizon), sun_r, theme::lerp(c.mid, c.high, 0.5 + 0.5 * self.beat));
        let n = self.history.len().min(ROWS);
        if n == 0 {
            return;
        }
        let frac = (self.row_clock / ROW_EVERY).clamp(0.0, 1.0);
        let half_w = rect.width() * 0.62;
        let tall = rect.height() * 0.5 * (1.0 + 0.2 * self.beat);
        let pts_per_side = BANDS;
        // Far to near: each row covers the ones behind it.
        for i in (0..n).rev() {
            let row = &self.history[i];
            let z = (i as f32 + frac) / ROWS as f32;
            let s = 1.0 / (1.0 + 5.0 * z);
            let base = horizon + (rect.bottom() + 6.0 - horizon) * s;
            let fade = (1.0 - z).powf(0.8);
            let top: Vec<Pos2> = (0..2 * pts_per_side)
                .map(|k| {
                    // Mirrored: bass in the middle, treble at both edges.
                    let band = if k < pts_per_side { pts_per_side - 1 - k } else { k - pts_per_side };
                    let x = (k as f32 + 0.5) / pts_per_side as f32 - 1.0;
                    let edge = 1.0 - x.abs().powi(6);
                    let v = row[band.min(row.len() - 1)] * edge;
                    pos2(centre_x + x * half_w * s, base - v * tall * s)
                })
                .collect();
            // Fill down to the ground line: hides what's behind.
            let mut mesh = egui::Mesh::default();
            for (k, p) in top.iter().enumerate() {
                let lift = ((base - p.y) / (tall * s).max(1.0)).clamp(0.0, 1.0);
                mesh.colored_vertex(*p, theme::lerp(c.ground, c.low, 0.35 * lift * fade));
                mesh.colored_vertex(pos2(p.x, base + 1.0), c.ground);
                if k > 0 {
                    let j = (2 * k) as u32;
                    mesh.add_triangle(j - 2, j - 1, j);
                    mesh.add_triangle(j - 1, j + 1, j);
                }
            }
            painter.add(egui::Shape::mesh(mesh));
            let line = theme::lerp(c.mid, c.high, 0.25 + 0.6 * self.beat * (1.0 - z));
            let line = theme::lerp(c.sky, line, fade);
            painter.add(egui::Shape::line(top, egui::Stroke::new(0.8 + 1.6 * s, line)));
        }
    }

    /// A field of sparks flying at the camera, rotating with the mids and
    /// rushing on the beat.
    fn paint_particles(&self, painter: &Painter, rect: Rect, framed: bool) {
        let c = self.colours;
        let centre = rect.center();
        self.paint_sky(painter, rect, centre.y, framed);
        // Glow at the vanishing point.
        let r = rect.height().min(rect.width()) * 0.22 * (1.0 + 0.5 * self.beat + 0.4 * self.energy);
        for k in (1..=4).rev() {
            painter.circle_filled(centre, r * k as f32 * 0.5, with_alpha(c.mid, 0.03 + 0.05 * self.beat));
        }
        let f = rect.width().max(rect.height()) * 0.5;
        let (sin, cos) = self.spin.sin_cos();
        let speed = 0.35 + 1.8 * self.energy + 3.0 * self.beat;
        let tail = (speed * 0.06 * self.live).max(0.0);
        let project = |x: f32, y: f32, z: f32| pos2(centre.x + x / z * f * 0.5, centre.y + y / z * f * 0.5);
        for p in &self.particles {
            let (x, y) = (p.x * cos - p.y * sin, p.x * sin + p.y * cos);
            let head = project(x, y, p.z);
            if !rect.expand(10.0).contains(head) {
                continue;
            }
            // Fade in from far away; brighter when near.
            let near = 1.0 - p.z / FAR;
            let alpha = (near * 1.6).min(1.0) * (0.35 + 0.65 * near);
            let colour = if p.tint > 0.9 { c.spark } else { theme::lerp(c.mid, c.high, p.tint / 0.9) };
            let colour = with_alpha(theme::lerp(colour, Color32::WHITE, 0.4 * self.beat), alpha);
            let size = (0.018 / p.z * f * 0.5).clamp(0.6, 5.0);
            let back = project(x, y, p.z + tail);
            if (back - head).length() > 1.5 {
                painter.line_segment([back, head], egui::Stroke::new(size * 0.8, colour));
            } else {
                painter.circle_filled(head, size * 0.5, colour);
            }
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
        gradient_rect(
            painter,
            Rect::from_min_max(pos2(x, floor + 2.0), pos2(x + w, floor + 2.0 + r)),
            with_alpha(foot, reflect_alpha),
            with_alpha(foot, 0.0),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hsv_round_trip() {
        for c in [Color32::from_rgb(200, 40, 30), Color32::from_rgb(20, 160, 90), Color32::from_rgb(70, 60, 130)] {
            let (h, s, v) = to_hsv(c);
            let back = hsv(h, s, v);
            for (a, b) in [(c.r(), back.r()), (c.g(), back.g()), (c.b(), back.b())] {
                assert!((a as i32 - b as i32).abs() <= 1, "{c:?} -> {back:?}");
            }
        }
    }

    #[test]
    fn grey_covers_get_brass() {
        assert_eq!(colours(Some(Color32::from_gray(128))), BRASS_COLOURS);
        assert_eq!(colours(None), BRASS_COLOURS);
        assert_ne!(colours(Some(Color32::from_rgb(30, 60, 200))), BRASS_COLOURS);
    }

    #[test]
    fn styles_wrap_round() {
        assert_eq!(Mode::step_in(&Mode::ALL, Mode::Terrain, -1), Mode::Scope);
        assert_eq!(Mode::step_in(&Mode::ALL, Mode::Scope, 1), Mode::Terrain);
        assert_eq!(Mode::step_in(&Mode::ALL, Mode::Particles, 1), Mode::Liquid);
        let no_gpu = [Mode::Terrain, Mode::Particles, Mode::Spectrum, Mode::Scope];
        assert_eq!(Mode::step_in(&no_gpu, Mode::Particles, 1), Mode::Spectrum);
        assert_eq!(serde_json::to_string(&Mode::Particles).unwrap(), "\"particles\"");
    }
}
