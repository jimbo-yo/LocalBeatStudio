//! Pure-Rust polyphonic DSP synthesizer and synthesized percussion.
//! Used for Electronic, as the built-in Classical synth (when no SoundFont is
//! loaded or enabled), and as a zero-asset fallback on all platforms.

use std::f32::consts::TAU;

use crate::SAMPLE_RATE;
use crate::theory::{Rng, midi_to_hz};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoiceKind {
    Piano,
    Strings,
    Cello,
    Pad,
    Pluck,
    SubBass,
    PluckedBass,
    Vibes,
    CleanGuitar,
    OverdriveGuitar,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EnvStage {
    Attack,
    Decay,
    Sustain,
    Release,
    Off,
}

#[derive(Clone)]
struct Voice {
    kind: VoiceKind,
    channel: u8,
    midi: u8,
    vel: f32,
    freq: f32,
    phase: f32,
    phase2: f32,
    phase3: f32,
    lfo_phase: f32,
    env: f32,
    filter_env: f32,
    stage: EnvStage,
    svf_low: f32,
    svf_band: f32,
    pan_l: f32,
    pan_r: f32,
    age: u64,
    // Precomputed envelope increments per sample.
    attack_inc: f32,
    decay_mul: f32,
    sustain: f32,
    release_mul: f32,
}

impl Default for Voice {
    fn default() -> Self {
        Voice {
            kind: VoiceKind::Piano,
            channel: 0,
            midi: 60,
            vel: 0.0,
            freq: 261.63,
            phase: 0.0,
            phase2: 0.0,
            phase3: 0.0,
            lfo_phase: 0.0,
            env: 0.0,
            filter_env: 0.0,
            stage: EnvStage::Off,
            svf_low: 0.0,
            svf_band: 0.0,
            pan_l: 0.707,
            pan_r: 0.707,
            age: 0,
            attack_inc: 0.01,
            decay_mul: 0.999,
            sustain: 0.5,
            release_mul: 0.999,
        }
    }
}

#[inline]
fn poly_blep(t: f32, dt: f32) -> f32 {
    if t < dt {
        let x = t / dt;
        x + x - x * x - 1.0
    } else if t > 1.0 - dt {
        let x = (t - 1.0) / dt;
        x * x + x + x + 1.0
    } else {
        0.0
    }
}

#[inline]
fn blep_saw(phase: f32, dt: f32) -> f32 {
    2.0 * phase - 1.0 - poly_blep(phase, dt)
}

#[inline]
fn soft_tri(phase: f32) -> f32 {
    1.0 - 4.0 * (phase - 0.5).abs()
}

pub struct DspSynth {
    voices: Vec<Voice>,
    clock: u64,
    /// Global brightness modulation `0.0..=1.0` (steers Pad/Pluck filter cutoffs).
    pub brightness: f32,
    /// Global sidechain ducking factor `0.35..=1.0` applied to pads.
    pub pad_duck: f32,
}

impl DspSynth {
    pub fn new(polyphony: usize) -> Self {
        DspSynth {
            voices: vec![Voice::default(); polyphony.max(16)],
            clock: 0,
            brightness: 0.5,
            pad_duck: 1.0,
        }
    }

    pub fn note_on(&mut self, channel: u8, kind: VoiceKind, midi: u8, velocity: f32, pan: f32) {
        self.clock += 1;
        let vel = velocity.clamp(0.02, 1.0);
        // Re-trigger same note/channel cleanly or steal oldest voice.
        let idx = self
            .voices
            .iter()
            .position(|v| v.stage == EnvStage::Off)
            .or_else(|| {
                self.voices
                    .iter()
                    .enumerate()
                    .filter(|(_, v)| v.stage == EnvStage::Release)
                    .min_by_key(|(_, v)| v.age)
                    .map(|(i, _)| i)
            })
            .unwrap_or_else(|| {
                self.voices
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, v)| v.age)
                    .map(|(i, _)| i)
                    .unwrap_or(0)
            });

        let sr = SAMPLE_RATE as f32;
        let freq = midi_to_hz(midi as f32);
        let pitch_factor = (60.0 / (midi as f32).clamp(24.0, 108.0)).clamp(0.45, 2.0);
        let (att_s, dec_s, sustain, rel_s) = match kind {
            VoiceKind::Piano => (0.004, 1.6 * pitch_factor, 0.08, 0.45 * pitch_factor),
            VoiceKind::Strings => (0.38, 0.6, 0.85, 0.85),
            VoiceKind::Cello => (0.14, 0.5, 0.82, 0.55),
            VoiceKind::Pad => (0.75, 1.0, 0.88, 1.45),
            VoiceKind::Pluck => (0.003, 0.34, 0.14, 0.28),
            VoiceKind::SubBass => (0.008, 0.25, 0.78, 0.14),
            VoiceKind::PluckedBass => (0.006, 0.65, 0.25, 0.22),
            VoiceKind::Vibes => (0.003, 1.45 * pitch_factor, 0.05, 0.50 * pitch_factor),
            VoiceKind::CleanGuitar => (0.004, 1.05 * pitch_factor, 0.08, 0.28 * pitch_factor),
            VoiceKind::OverdriveGuitar => (0.006, 0.45, 0.72, 0.24),
        };

        let decay_mul = (0.001f32).powf(1.0 / (dec_s * sr).max(1.0));
        let release_mul = (0.001f32).powf(1.0 / (rel_s * sr).max(1.0));
        let angle = (pan.clamp(-1.0, 1.0) + 1.0) * 0.25 * std::f32::consts::PI;

        let v = &mut self.voices[idx];
        v.kind = kind;
        v.channel = channel;
        v.midi = midi;
        v.vel = vel;
        v.freq = freq;
        v.phase = 0.0;
        v.phase2 = 0.17;
        v.phase3 = 0.53;
        v.lfo_phase = (self.clock as f32 * 0.19) % 1.0;
        v.env = 0.0;
        v.filter_env = 1.0;
        v.stage = EnvStage::Attack;
        v.svf_low = 0.0;
        v.svf_band = 0.0;
        v.pan_l = angle.cos();
        v.pan_r = angle.sin();
        v.age = self.clock;
        v.attack_inc = 1.0 / (att_s * sr).max(1.0);
        v.decay_mul = decay_mul;
        v.sustain = sustain;
        v.release_mul = release_mul;
    }

    pub fn note_off(&mut self, channel: u8, midi: u8) {
        for v in &mut self.voices {
            if v.stage != EnvStage::Off && v.stage != EnvStage::Release && v.channel == channel && v.midi == midi {
                v.stage = EnvStage::Release;
            }
        }
    }

    pub fn all_notes_off(&mut self) {
        for v in &mut self.voices {
            if v.stage != EnvStage::Off {
                v.stage = EnvStage::Release;
            }
        }
    }

    /// Renders one stereo frame `(dry_l, dry_r, delay_send_l, delay_send_r)`.
    #[inline]
    pub fn next_frame(&mut self) -> (f32, f32, f32, f32) {
        let sr = SAMPLE_RATE as f32;
        let mut dry_l = 0.0f32;
        let mut dry_r = 0.0f32;
        let mut del_l = 0.0f32;
        let mut del_r = 0.0f32;

        for v in &mut self.voices {
            if v.stage == EnvStage::Off {
                continue;
            }
            match v.stage {
                EnvStage::Attack => {
                    v.env += v.attack_inc;
                    if v.env >= 1.0 {
                        v.env = 1.0;
                        v.stage = EnvStage::Decay;
                    }
                }
                EnvStage::Decay => {
                    v.env = v.sustain + (v.env - v.sustain) * v.decay_mul;
                    if (v.env - v.sustain).abs() < 0.001 {
                        v.env = v.sustain;
                        if matches!(v.kind, VoiceKind::Piano | VoiceKind::Vibes | VoiceKind::PluckedBass | VoiceKind::CleanGuitar) {
                            v.stage = EnvStage::Release;
                        } else {
                            v.stage = EnvStage::Sustain;
                        }
                    }
                }
                EnvStage::Sustain => {}
                EnvStage::Release => {
                    v.env *= v.release_mul;
                    if v.env < 0.0005 {
                        v.stage = EnvStage::Off;
                        continue;
                    }
                }
                EnvStage::Off => continue,
            }

            v.filter_env *= 0.99972;
            v.lfo_phase = (v.lfo_phase + 5.1 / sr) % 1.0;
            let vib = (v.lfo_phase * TAU).sin();

            let (raw, cutoff, q, gain, send_delay) = match v.kind {
                VoiceKind::Piano => {
                    let dt = (v.freq / sr).clamp(1e-5, 0.4);
                    v.phase = (v.phase + dt) % 1.0;
                    // Slight natural string detuning on 2nd/3rd partials.
                    v.phase2 = (v.phase2 + dt * 2.0012) % 1.0;
                    v.phase3 = (v.phase3 + dt * 3.0031) % 1.0;
                    let s1 = (v.phase * TAU).sin();
                    let s2 = (v.phase2 * TAU).sin() * (0.34 * v.filter_env + 0.08);
                    let s3 = (v.phase3 * TAU).sin() * (0.14 * v.filter_env);
                    let body = s1 * 0.72 + s2 + s3;
                    let cut = (v.freq * (2.2 + 5.0 * v.vel * v.filter_env)).clamp(250.0, 9500.0);
                    (body, cut, 0.75, 0.34, 0.08)
                }
                VoiceKind::Strings => {
                    let mod_f = v.freq * (1.0 + 0.0035 * vib * (1.0 - v.filter_env * 0.6));
                    let dt1 = (mod_f / sr).clamp(1e-5, 0.4);
                    let dt2 = ((mod_f * 1.0032) / sr).clamp(1e-5, 0.4);
                    let dt3 = ((mod_f * 0.9968) / sr).clamp(1e-5, 0.4);
                    v.phase = (v.phase + dt1) % 1.0;
                    v.phase2 = (v.phase2 + dt2) % 1.0;
                    v.phase3 = (v.phase3 + dt3) % 1.0;
                    let saw = (blep_saw(v.phase, dt1) + blep_saw(v.phase2, dt2) + blep_saw(v.phase3, dt3)) * 0.24;
                    let tri = soft_tri(v.phase) * 0.28;
                    let cut = (1150.0 + 1600.0 * v.vel).clamp(400.0, 4200.0);
                    (saw + tri, cut, 0.85, 0.22, 0.04)
                }
                VoiceKind::Cello => {
                    let mod_f = v.freq * (1.0 + 0.004 * vib * (1.0 - v.filter_env * 0.5));
                    let dt1 = (mod_f / sr).clamp(1e-5, 0.4);
                    let dt2 = ((mod_f * 0.9985) / sr).clamp(1e-5, 0.4);
                    v.phase = (v.phase + dt1) % 1.0;
                    v.phase2 = (v.phase2 + dt2) % 1.0;
                    let sig = blep_saw(v.phase, dt1) * 0.45 + (v.phase2 * TAU).sin() * 0.55;
                    let cut = (650.0 + 950.0 * v.vel).clamp(260.0, 2200.0);
                    (sig, cut, 0.8, 0.30, 0.02)
                }
                VoiceKind::Pad => {
                    let dt1 = (v.freq / sr).clamp(1e-5, 0.4);
                    let dt2 = ((v.freq * 1.0045) / sr).clamp(1e-5, 0.4);
                    let dt3 = ((v.freq * 0.9955) / sr).clamp(1e-5, 0.4);
                    v.phase = (v.phase + dt1) % 1.0;
                    v.phase2 = (v.phase2 + dt2) % 1.0;
                    v.phase3 = (v.phase3 + dt3) % 1.0;
                    let sig = (blep_saw(v.phase, dt1) + blep_saw(v.phase2, dt2) + blep_saw(v.phase3, dt3)) * 0.26;
                    let cut = (420.0 + 2600.0 * self.brightness + 450.0 * vib).clamp(220.0, 5200.0);
                    (sig, cut, 0.95, 0.18 * self.pad_duck, 0.22)
                }
                VoiceKind::Pluck => {
                    let dt = (v.freq / sr).clamp(1e-5, 0.4);
                    v.phase = (v.phase + dt) % 1.0;
                    v.phase2 = (v.phase2 + dt * 2.0) % 1.0;
                    let sig = blep_saw(v.phase, dt) * 0.62 + soft_tri(v.phase2) * 0.38;
                    let env_snap = v.filter_env.powi(3);
                    let cut = (340.0 + (2200.0 + 3600.0 * self.brightness) * env_snap).clamp(220.0, 8500.0);
                    (sig, cut, 1.05, 0.28, 0.55)
                }
                VoiceKind::SubBass => {
                    let dt = (v.freq / sr).clamp(1e-5, 0.4);
                    v.phase = (v.phase + dt) % 1.0;
                    v.phase2 = (v.phase2 + dt * 2.0) % 1.0;
                    let sig = (v.phase * TAU).sin() * 0.8 + soft_tri(v.phase2) * 0.22;
                    let cut = (260.0 + 420.0 * self.brightness * v.filter_env).clamp(160.0, 1200.0);
                    (sig, cut, 0.7, 0.38, 0.0)
                }
                VoiceKind::PluckedBass => {
                    let dt = (v.freq / sr).clamp(1e-5, 0.4);
                    v.phase = (v.phase + dt) % 1.0;
                    v.phase2 = (v.phase2 + dt * 2.0) % 1.0;
                    let sig = (v.phase * TAU).sin() * 0.78 + soft_tri(v.phase2) * (0.28 * v.filter_env + 0.06);
                    let cut = (240.0 + 520.0 * v.vel * v.filter_env).clamp(180.0, 950.0);
                    (sig, cut, 0.75, 0.42, 0.0)
                }
                VoiceKind::Vibes => {
                    let dt = (v.freq / sr).clamp(1e-5, 0.4);
                    v.phase = (v.phase + dt) % 1.0;
                    v.phase2 = (v.phase2 + dt * 4.0) % 1.0;
                    let trem = 0.82 + 0.18 * (v.lfo_phase * TAU).sin();
                    let sig = ((v.phase * TAU).sin() * 0.86 + (v.phase2 * TAU).sin() * 0.18 * v.filter_env) * trem;
                    let cut = (v.freq * 4.5 + 1200.0).clamp(600.0, 7500.0);
                    (sig, cut, 0.72, 0.28, 0.14)
                }
                VoiceKind::CleanGuitar => {
                    let dt = (v.freq / sr).clamp(1e-5, 0.4);
                    v.phase = (v.phase + dt) % 1.0;
                    v.phase2 = (v.phase2 + dt * 2.0) % 1.0;
                    v.phase3 = (v.phase3 + dt * 3.0) % 1.0;
                    let sig = (v.phase * TAU).sin() * 0.65
                        + (v.phase2 * TAU).sin() * (0.28 * v.filter_env + 0.06)
                        + (v.phase3 * TAU).sin() * (0.14 * v.filter_env);
                    let cut = (v.freq * (2.6 + 5.5 * v.vel * v.filter_env)).clamp(350.0, 6200.0);
                    (sig, cut, 0.80, 0.30, 0.42)
                }
                VoiceKind::OverdriveGuitar => {
                    let dt = (v.freq / sr).clamp(1e-5, 0.4);
                    v.phase = (v.phase + dt) % 1.0;
                    v.phase2 = (v.phase2 + dt * 1.002) % 1.0;
                    let raw = blep_saw(v.phase, dt) * 0.58 + soft_tri(v.phase2) * 0.42;
                    let driven = (raw * 2.8).tanh() * 0.72;
                    let cut = (1550.0 + 1250.0 * v.vel * v.filter_env).clamp(700.0, 2900.0);
                    (driven, cut, 0.88, 0.24, 0.28)
                }
            };

            // 2-pole Chamberlin SVF low-pass filter.
            let f = (2.0 * (std::f32::consts::PI * (cutoff / sr).min(0.42)).sin()).clamp(0.001, 0.95);
            v.svf_low += f * v.svf_band;
            let high = raw - v.svf_low - (1.0 / q) * v.svf_band;
            v.svf_band += f * high;

            let amp = v.svf_low * v.env * v.vel * gain;
            let l = amp * v.pan_l;
            let r = amp * v.pan_r;
            dry_l += l;
            dry_r += r;
            if send_delay > 0.0 {
                del_l += l * send_delay;
                del_r += r * send_delay;
            }
        }

        (dry_l, dry_r, del_l, del_r)
    }
}

/// Pure-Rust synthesized electronic drum kit (kick, snare, closed/open hi-hat)
/// plus sidechain ducking envelope output for warm electronic pumping.
pub struct DrumSynth {
    rng: Rng,
    kick_env: f32,
    kick_phase: f32,
    snare_env: f32,
    snare_phase: f32,
    snare_lp: f32,
    hat_env: f32,
    hat_decay: f32,
    hat_hp_prev: f32,
    hat_hp_out: f32,
    ride_env: f32,
    ride_phase1: f32,
    ride_phase2: f32,
    pub sidechain_env: f32,
}

impl DrumSynth {
    pub fn new() -> Self {
        DrumSynth {
            rng: Rng::new(0xD41D_8CD9_8F00_B204),
            kick_env: 0.0,
            kick_phase: 0.0,
            snare_env: 0.0,
            snare_phase: 0.0,
            snare_lp: 0.0,
            hat_env: 0.0,
            hat_decay: 0.9985,
            hat_hp_prev: 0.0,
            hat_hp_out: 0.0,
            ride_env: 0.0,
            ride_phase1: 0.0,
            ride_phase2: 0.0,
            sidechain_env: 1.0,
        }
    }

    pub fn trigger_kick(&mut self, vel: f32) {
        self.kick_env = vel.clamp(0.1, 1.0);
        self.kick_phase = 0.0;
        self.sidechain_env = 0.35;
    }

    pub fn trigger_snare(&mut self, vel: f32) {
        self.snare_env = vel.clamp(0.1, 1.0);
        self.snare_phase = 0.0;
    }

    pub fn trigger_hat(&mut self, vel: f32, open: bool) {
        self.hat_env = vel.clamp(0.05, 1.0);
        self.hat_decay = if open { 0.99945 } else { 0.9978 };
    }

    pub fn trigger_ride(&mut self, vel: f32) {
        self.ride_env = vel.clamp(0.04, 1.0);
        self.ride_phase1 = 0.0;
        self.ride_phase2 = 0.23;
    }

    #[inline]
    pub fn next_frame(&mut self) -> (f32, f32) {
        let sr = SAMPLE_RATE as f32;
        let mut l = 0.0f32;
        let mut r = 0.0f32;

        // Recover sidechain smoothly toward 1.0 (~180 ms).
        self.sidechain_env = 1.0 - (1.0 - self.sidechain_env) * 0.99965;

        if self.kick_env > 0.0005 {
            let freq = 46.0 + 115.0 * self.kick_env.powi(3);
            self.kick_phase = (self.kick_phase + freq / sr) % 1.0;
            let k = (self.kick_phase * TAU).sin() * self.kick_env * 0.55;
            l += k;
            r += k;
            self.kick_env *= 0.99935;
        }

        if self.snare_env > 0.0005 {
            self.snare_phase = (self.snare_phase + 185.0 / sr) % 1.0;
            let body = (self.snare_phase * TAU).sin() * 0.35;
            let noise = self.rng.signed_f32() * 0.65;
            self.snare_lp = self.snare_lp * 0.45 + noise * 0.55;
            let s = (body * self.snare_env + self.snare_lp) * self.snare_env * 0.30;
            l += s * 0.95;
            r += s * 1.05;
            self.snare_env *= 0.99915;
        }

        if self.hat_env > 0.0005 {
            let noise = self.rng.signed_f32();
            let hp = 0.85 * (self.hat_hp_out + noise - self.hat_hp_prev);
            self.hat_hp_prev = noise;
            self.hat_hp_out = hp;
            let h = hp * self.hat_env * 0.14;
            l += h * 1.12;
            r += h * 0.88;
            self.hat_env *= self.hat_decay;
        }

        if self.ride_env > 0.0005 {
            self.ride_phase1 = (self.ride_phase1 + 2910.0 / sr) % 1.0;
            self.ride_phase2 = (self.ride_phase2 + 4370.0 / sr) % 1.0;
            let shimmer = (self.ride_phase1 * TAU).sin() * 0.4 + (self.ride_phase2 * TAU).sin() * 0.35 + self.rng.signed_f32() * 0.35;
            let rd = shimmer * self.ride_env * 0.09;
            l += rd * 0.80;
            r += rd * 1.18;
            self.ride_env *= 0.9993;
        }

        (l, r)
    }
}
