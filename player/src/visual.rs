//! What the visualisations need, without any UI: a tap on the audio the
//! sound card is given ([`Scope`], written by the callback without locks),
//! a spectrum analyser for the live bars ([`Spectrum`]), and a whole song's
//! loudness outline for the waveform seek bar ([`waveform`]).

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use anyhow::{Result, bail};

use crate::decode::Source;

/// Frames of history the tap keeps (~93 ms at 44.1 kHz).
pub const SCOPE_FRAMES: usize = 4096;

/// The last [`SCOPE_FRAMES`] stereo frames handed to the sound card, before
/// the volume (the bars don't shrink when the music is turned down). The
/// callback writes, the UI copies; a frame overwritten while being copied
/// only makes one picture slightly off.
pub struct Scope {
    left: Box<[AtomicU32]>,
    right: Box<[AtomicU32]>,
    /// Frames written so far.
    head: AtomicU64,
    /// The output stream's rate.
    pub(crate) rate: AtomicU32,
}

impl Default for Scope {
    fn default() -> Self {
        let ring = || (0..SCOPE_FRAMES).map(|_| AtomicU32::new(0)).collect::<Box<[_]>>();
        Scope { left: ring(), right: ring(), head: AtomicU64::new(0), rate: AtomicU32::new(44_100) }
    }
}

impl Scope {
    /// From the callback: interleaved stereo frames.
    pub(crate) fn write(&self, interleaved: impl Iterator<Item = f32>) {
        let head = self.head.load(Ordering::Relaxed);
        let mut n = 0u64;
        for (i, s) in interleaved.enumerate() {
            let at = ((head + (i / 2) as u64) % SCOPE_FRAMES as u64) as usize;
            let ring = if i % 2 == 0 { &self.left } else { &self.right };
            ring[at].store(s.to_bits(), Ordering::Relaxed);
            n = (i / 2 + 1) as u64;
        }
        self.head.store(head + n, Ordering::Release);
    }

    /// The newest `out.len()` frames, left and right mixed to mono, oldest
    /// first; returns the frame count written so far (unchanged = no new
    /// audio, e.g. paused) and the rate.
    pub fn read_mono(&self, out: &mut [f32]) -> (u64, u32) {
        let head = self.head.load(Ordering::Acquire);
        let n = out.len().min(SCOPE_FRAMES);
        let have = head.min(n as u64) as usize;
        out.fill(0.0);
        for k in 0..have {
            let at = ((head - have as u64 + k as u64) % SCOPE_FRAMES as u64) as usize;
            let l = f32::from_bits(self.left[at].load(Ordering::Relaxed));
            let r = f32::from_bits(self.right[at].load(Ordering::Relaxed));
            out[n - have + k] = 0.5 * (l + r);
        }
        (head, self.rate.load(Ordering::Relaxed))
    }
}

/// FFT length for the live spectrum (46 ms at 44.1 kHz: quick, and enough
/// for the bass with the low bands read between bins).
pub const FFT_SIZE: usize = 2048;
const LOW_HZ: f32 = 40.0;
const HIGH_HZ: f32 = 16_000.0;
/// What a band shows as empty and as full (dBFS, after the tilt below).
const FLOOR_DB: f32 = -62.0;
const CEIL_DB: f32 = -8.0;
/// Music has much less energy up high: lift the treble by this per octave
/// above 1 kHz (and lower the bass by as much below), so the bars use the
/// whole width instead of a hump on the left.
const TILT_DB_PER_OCTAVE: f32 = 3.0;

/// Live spectrum bars: log-spaced bands from 40 Hz to 16 kHz, 0..1, with
/// quick rises, slower falls and peak markers that hang then drop.
pub struct Spectrum {
    window: Vec<f32>,
    window_sum: f32,
    twiddle: Vec<(f32, f32)>,
    re: Vec<f32>,
    im: Vec<f32>,
    mags: Vec<f32>,
    bands: Vec<f32>,
    /// The last block's levels, unsmoothed (for beat detection).
    raw: Vec<f32>,
    peaks: Vec<f32>,
    /// Seconds each peak has been held.
    held: Vec<f32>,
}

impl Spectrum {
    pub fn new(bands: usize) -> Self {
        let n = FFT_SIZE;
        let window: Vec<f32> = (0..n).map(|i| 0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / n as f32).cos()).collect();
        let window_sum = window.iter().sum();
        let twiddle = (0..n / 2)
            .map(|k| {
                let a = -std::f32::consts::TAU * k as f32 / n as f32;
                (a.cos(), a.sin())
            })
            .collect();
        let bands = bands.max(1);
        Spectrum {
            window,
            window_sum,
            twiddle,
            re: vec![0.0; n],
            im: vec![0.0; n],
            mags: vec![0.0; n / 2 + 1],
            bands: vec![0.0; bands],
            raw: vec![0.0; bands],
            peaks: vec![0.0; bands],
            held: vec![0.0; bands],
        }
    }

    pub fn bands(&self) -> &[f32] {
        &self.bands
    }

    /// The newest block's levels before smoothing.
    pub fn raw(&self) -> &[f32] {
        &self.raw
    }

    pub fn peaks(&self) -> &[f32] {
        &self.peaks
    }

    /// Whether anything is still showing (to keep repainting while it falls).
    pub fn active(&self) -> bool {
        self.bands.iter().chain(&self.peaks).any(|&b| b > 0.001)
    }

    /// Analyses the newest [`FFT_SIZE`] mono samples (oldest first) at `rate`
    /// and moves the bars towards them; `dt` = seconds since the last call.
    pub fn update(&mut self, samples: &[f32], rate: u32, dt: f32) {
        let target = self.levels(samples, rate);
        self.follow(&target, dt);
        self.raw = target;
    }

    /// No new audio (paused, stopped): let everything fall.
    pub fn decay(&mut self, dt: f32) {
        let zero = vec![0.0; self.bands.len()];
        self.follow(&zero, dt);
        self.raw = zero;
    }

    /// Each band's level (0..1) in this block, unsmoothed.
    pub fn levels(&mut self, samples: &[f32], rate: u32) -> Vec<f32> {
        let n = FFT_SIZE;
        let start = samples.len().saturating_sub(n);
        let s = &samples[start..];
        for i in 0..n {
            // Short input: zeros in front (the oldest part).
            let v = if i + s.len() >= n { s[i + s.len() - n] } else { 0.0 };
            self.re[i] = v * self.window[i];
            self.im[i] = 0.0;
        }
        fft(&mut self.re, &mut self.im, &self.twiddle);
        // Amplitude of a sine at full scale = 1.0 (0 dBFS).
        let scale = 2.0 / self.window_sum;
        for k in 0..=n / 2 {
            self.mags[k] = (self.re[k] * self.re[k] + self.im[k] * self.im[k]).sqrt() * scale;
        }
        let rate = rate.max(8000) as f32;
        let bin_hz = rate / n as f32;
        let high = HIGH_HZ.min(rate * 0.48);
        let count = self.bands.len();
        let ratio = (high / LOW_HZ).powf(1.0 / count as f32);
        (0..count)
            .map(|b| {
                let lo = LOW_HZ * ratio.powi(b as i32);
                let hi = lo * ratio;
                let centre = (lo * hi).sqrt();
                let (lo_bin, hi_bin) = ((lo / bin_hz).ceil() as usize, (hi / bin_hz).floor() as usize);
                let amp = if hi_bin > lo_bin {
                    // Wide band: its loudest bin.
                    self.mags[lo_bin..=hi_bin.min(n / 2)].iter().copied().fold(0.0, f32::max)
                } else {
                    // Narrower than a bin (the bass): read between bins.
                    let x = centre / bin_hz;
                    let k = (x.floor() as usize).min(n / 2 - 1);
                    let t = x - k as f32;
                    self.mags[k] * (1.0 - t) + self.mags[k + 1] * t
                };
                let db = 20.0 * amp.max(1e-9).log10() + TILT_DB_PER_OCTAVE * (centre / 1000.0).log2();
                ((db - FLOOR_DB) / (CEIL_DB - FLOOR_DB)).clamp(0.0, 1.0)
            })
            .collect()
    }

    fn follow(&mut self, target: &[f32], dt: f32) {
        let dt = dt.clamp(0.0, 0.25);
        // Time constants: rise in ~25 ms, fall in ~300 ms.
        let rise = 1.0 - (-dt / 0.025).exp();
        let fall = 1.0 - (-dt / 0.3).exp();
        for (i, &t) in target.iter().enumerate() {
            let b = &mut self.bands[i];
            *b += (t - *b) * if t > *b { rise } else { fall };
            if *b >= self.peaks[i] {
                self.peaks[i] = *b;
                self.held[i] = 0.0;
            } else {
                self.held[i] += dt;
                if self.held[i] > 0.5 {
                    self.peaks[i] = (self.peaks[i] - 0.9 * dt).max(*b);
                }
            }
        }
    }
}

/// Finds kicks: a band level (usually the bass) jumping well above its
/// recent average. At most one beat per 0.25 s (no double triggers).
pub struct BeatDetector {
    /// Slow average of the level (~0.6 s).
    avg: f32,
    /// Seconds since the last beat.
    since: f32,
}

impl Default for BeatDetector {
    fn default() -> Self {
        BeatDetector { avg: 0.0, since: 1.0 }
    }
}

impl BeatDetector {
    /// Feeds the newest level (0..1), `dt` seconds after the last; true on a beat.
    pub fn update(&mut self, level: f32, dt: f32) -> bool {
        let dt = dt.clamp(0.0, 0.25);
        self.since += dt;
        let beat = level > 0.25 && level > self.avg * 1.25 + 0.06 && self.since > 0.25;
        if beat {
            self.since = 0.0;
        }
        self.avg += (level - self.avg) * (1.0 - (-dt / 0.6).exp());
        beat
    }
}

/// In-place radix-2 FFT (`re.len()` a power of two; `twiddle[k]` =
/// e^(-2πik/n)).
fn fft(re: &mut [f32], im: &mut [f32], twiddle: &[(f32, f32)]) {
    let n = re.len();
    let bits = n.trailing_zeros();
    for i in 0..n {
        let j = i.reverse_bits() >> (usize::BITS - bits);
        if j > i {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= n {
        let step = n / len;
        for start in (0..n).step_by(len) {
            for k in 0..len / 2 {
                let (wr, wi) = twiddle[k * step];
                let (a, b) = (start + k, start + k + len / 2);
                let (xr, xi) = (re[b] * wr - im[b] * wi, re[b] * wi + im[b] * wr);
                re[b] = re[a] - xr;
                im[b] = im[a] - xi;
                re[a] += xr;
                im[a] += xi;
            }
        }
        len *= 2;
    }
}

/// A song's loudness outline for the seek bar: `buckets` values in 0..1
/// (RMS of each slice of the song, the loudest slice = 1). Decodes the whole
/// file (about a second for a FLAC album track in a release build); a song
/// still downloading is waited for. Gives up when `stop` is set.
pub fn waveform(path: &Path, buckets: usize, stop: &AtomicBool) -> Result<Vec<f32>> {
    const BLOCK: usize = 1024;
    let mut src = Source::open(path)?;
    let mut buf = Vec::new();
    // Sum of squares per block of BLOCK frames (mono mix).
    let mut blocks: Vec<f32> = Vec::new();
    let (mut acc, mut in_block) = (0.0f64, 0usize);
    while src.next(&mut buf)? {
        if stop.load(Ordering::Relaxed) {
            bail!("stopped");
        }
        for f in buf.chunks_exact(2) {
            let m = 0.5 * (f[0] + f[1]) as f64;
            acc += m * m;
            in_block += 1;
            if in_block == BLOCK {
                blocks.push(acc as f32);
                (acc, in_block) = (0.0, 0);
            }
        }
        buf.clear();
    }
    if in_block > 0 {
        // The last, shorter block: scaled up to a full one's weight.
        blocks.push((acc * BLOCK as f64 / in_block as f64) as f32);
    }
    Ok(outline(&blocks, BLOCK, buckets))
}

/// Groups per-block sums of squares into `buckets` RMS values, normalised.
fn outline(blocks: &[f32], block: usize, buckets: usize) -> Vec<f32> {
    if blocks.is_empty() || buckets == 0 {
        return vec![0.0; buckets];
    }
    let mut out: Vec<f32> = (0..buckets)
        .map(|b| {
            let lo = b * blocks.len() / buckets;
            let hi = ((b + 1) * blocks.len() / buckets).max(lo + 1).min(blocks.len());
            let lo = lo.min(hi - 1);
            let sum: f32 = blocks[lo..hi].iter().sum();
            (sum / ((hi - lo) * block) as f32).sqrt()
        })
        .collect();
    let max = out.iter().copied().fold(0.0, f32::max);
    if max > 0.0 {
        out.iter_mut().for_each(|v| *v /= max);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::tests::{tmp, write_wav};

    fn sine(hz: f32, rate: u32, amp: f32, n: usize) -> Vec<f32> {
        (0..n).map(|i| amp * (std::f32::consts::TAU * hz * i as f32 / rate as f32).sin()).collect()
    }

    #[test]
    fn fft_finds_a_sine() {
        let mut s = Spectrum::new(32);
        let rate = 44_100;
        // A bin-centred tone at full scale reads as ~0 dBFS.
        let hz = 100.0 * rate as f32 / FFT_SIZE as f32;
        let x = sine(hz, rate, 1.0, FFT_SIZE);
        s.levels(&x, rate);
        let (k, &m) = s.mags.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1)).unwrap();
        assert_eq!(k, 100);
        assert!((m - 1.0).abs() < 0.02, "{m}");
    }

    #[test]
    fn bass_and_treble_land_in_their_bands() {
        let mut s = Spectrum::new(32);
        let rate = 48_000;
        let loudest = |v: &[f32]| v.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1)).unwrap().0;
        let low = s.levels(&sine(60.0, rate, 0.5, FFT_SIZE), rate);
        let high = s.levels(&sine(8000.0, rate, 0.5, FFT_SIZE), rate);
        assert!(loudest(&low) < 4, "60 Hz in band {}", loudest(&low));
        assert!(loudest(&high) > 24, "8 kHz in band {}", loudest(&high));
        let silent = s.levels(&[0.0; FFT_SIZE], rate);
        assert!(silent.iter().all(|&v| v == 0.0));
    }

    #[test]
    fn bars_rise_fast_fall_slowly_and_peaks_hang() {
        let mut s = Spectrum::new(1);
        s.follow(&[1.0], 0.1);
        assert!(s.bands()[0] > 0.95);
        s.follow(&[0.0], 0.1);
        let b = s.bands()[0];
        assert!(b > 0.6 && b < 0.8, "{b}");
        assert!(s.peaks()[0] > 0.95, "the peak hangs");
        for _ in 0..40 {
            s.decay(0.05);
        }
        assert!(!s.active());
    }

    #[test]
    fn beats_on_kicks_not_on_a_steady_level() {
        let dt = 1.0 / 60.0;
        let mut d = BeatDetector::default();
        // A steady loud level: beats while the average catches up, then none.
        let steady = (0..300).filter(|&i| d.update(0.7, dt) && i >= 60).count();
        assert_eq!(steady, 0);
        // Kicks twice a second over a quieter bed: one beat each (after the
        // first half second, while the average settles).
        let mut d = BeatDetector::default();
        let beats: Vec<usize> = (0..300).filter(|&i| d.update(if i % 30 < 3 { 0.9 } else { 0.35 }, dt) && i >= 30).collect();
        assert_eq!(beats.len(), 9, "{beats:?}");
        assert!(beats.iter().all(|i| i % 30 < 3), "only on the kicks: {beats:?}");
    }

    #[test]
    fn scope_keeps_the_newest_frames() {
        let sc = Scope::default();
        let frames: Vec<f32> = (0..SCOPE_FRAMES + 10).flat_map(|i| [i as f32, i as f32 + 2.0]).collect();
        sc.write(frames.into_iter());
        let mut out = [0.0f32; 4];
        let (head, _) = sc.read_mono(&mut out);
        assert_eq!(head, (SCOPE_FRAMES + 10) as u64);
        let last = (SCOPE_FRAMES + 9) as f32;
        assert_eq!(out, [last - 2.0, last - 1.0, last, last + 1.0]);
        // Fewer frames than asked: silence in front.
        let sc = Scope::default();
        sc.write([0.5f32, 0.5].into_iter());
        let mut out = [9.0f32; 3];
        sc.read_mono(&mut out);
        assert_eq!(out, [0.0, 0.0, 0.5]);
    }

    #[test]
    fn waveform_follows_the_loudness() {
        let path = tmp("wave.wav");
        // 1 s quiet, 1 s loud, 1 s silent (a second = 8 blocks exactly).
        write_wav(&path, 8192, 2, 3 * 8192, |n| match n / 8192 {
            0 => if n % 2 == 0 { 3000 } else { -3000 },
            1 => if n % 2 == 0 { 30000 } else { -30000 },
            _ => 0,
        });
        let w = waveform(&path, 3, &AtomicBool::new(false)).unwrap();
        assert_eq!(w.len(), 3);
        assert!((w[1] - 1.0).abs() < 1e-6);
        assert!((w[0] - 0.1).abs() < 0.02, "{}", w[0]);
        assert!(w[2] < 0.02, "{}", w[2]);
        assert!(waveform(&path, 3, &AtomicBool::new(true)).is_err(), "stopped");
    }
}
