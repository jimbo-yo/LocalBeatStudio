//! Classical / Neo-Classical generative composer:
//! voice-led harmony, expressive phrasing arcs, gentle rubato, and intensity-scaled
//! orchestration from sparse Adagio piano to energetic minimalist/chamber ostinatos.

use std::f32::consts::TAU;

use crate::SAMPLE_RATE;
use crate::soundfont::SoundFontEngine;
use crate::synth::{DspSynth, VoiceKind};
use crate::theory::{Key, Rng, Scale, Section, voice_lead};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelTarget {
    Dsp,
    Rack(usize),
}

pub struct ClassicalRouter<'a> {
    pub dsp: &'a mut DspSynth,
    pub rack: &'a mut [(String, SoundFontEngine)],
    pub targets: [ChannelTarget; 4],
}

impl ClassicalRouter<'_> {
    fn note_on(&mut self, channel: u8, midi: u8, vel: f32, pan: f32) {
        let target = self.targets.get(channel as usize).copied().unwrap_or(ChannelTarget::Dsp);
        match target {
            ChannelTarget::Dsp => {
                let kind = match channel {
                    1 => VoiceKind::Strings,
                    2 => VoiceKind::Cello,
                    _ => VoiceKind::Piano,
                };
                self.dsp.note_on(channel, kind, midi, vel, pan);
            }
            ChannelTarget::Rack(idx) => {
                if let Some((_, sf)) = self.rack.get_mut(idx) {
                    sf.note_on(channel, midi, vel);
                }
            }
        }
    }

    fn note_off(&mut self, channel: u8, midi: u8) {
        let target = self.targets.get(channel as usize).copied().unwrap_or(ChannelTarget::Dsp);
        match target {
            ChannelTarget::Dsp => self.dsp.note_off(channel, midi),
            ChannelTarget::Rack(idx) => {
                if let Some((_, sf)) = self.rack.get_mut(idx) {
                    sf.note_off(channel, midi);
                }
            }
        }
    }

    fn all_notes_off(&mut self) {
        self.dsp.all_notes_off();
        for (_, sf) in self.rack.iter_mut() {
            sf.all_notes_off();
        }
    }
}

#[derive(Clone, Copy)]
struct ActiveNote {
    channel: u8,
    midi: u8,
    remaining_samples: usize,
}

const MINOR_PROGS: &[&[usize]] = &[
    &[0, 5, 2, 6],             // i - VI - III - VII
    &[0, 3, 6, 2, 5, 1, 4, 0], // i - iv - VII - III - VI - ii° - V - i
    &[0, 4, 5, 2, 3, 0, 4, 0], // i - v - VI - III - iv - i - V - i
];

const MAJOR_PROGS: &[&[usize]] = &[
    &[0, 4, 5, 3],       // I - V - vi - IV
    &[0, 2, 5, 3, 1, 4], // I - iii - vi - IV - ii - V
    &[0, 3, 1, 4],       // I - IV - ii - V
];

pub struct ClassicalComposer {
    rng: Rng,
    pub key: Key,
    pub section: Section,
    pub bpm: f32,
    prog: &'static [usize],
    prog_idx: usize,
    section_bar: usize,
    step_in_bar: usize,
    samples_to_next_step: usize,
    voicing: Vec<i32>,
    melody_deg: i32,
    phrase_phase: f32,
    active_notes: Vec<ActiveNote>,
}

impl ClassicalComposer {
    pub fn new(seed: u64) -> Self {
        let mut rng = Rng::new(seed);
        let key = pick_initial_key(&mut rng);
        let prog = pick_prog(key.scale, &mut rng);
        ClassicalComposer {
            rng,
            key,
            section: Section::Intro,
            bpm: 78.0,
            prog,
            prog_idx: 0,
            section_bar: 0,
            step_in_bar: 0,
            samples_to_next_step: 0,
            voicing: Vec::new(),
            melody_deg: 2,
            phrase_phase: 0.0,
            active_notes: Vec::with_capacity(64),
        }
    }

    pub fn reseed(&mut self, seed: u64, sink: &mut ClassicalRouter<'_>) {
        self.flush_notes(sink);
        self.rng = Rng::new(seed);
        self.key = pick_initial_key(&mut self.rng);
        self.prog = pick_prog(self.key.scale, &mut self.rng);
        self.section = Section::Intro;
        self.prog_idx = 0;
        self.section_bar = 0;
        self.step_in_bar = 0;
        self.samples_to_next_step = 0;
        self.voicing.clear();
        self.melody_deg = 2;
    }

    pub fn flush_notes(&mut self, sink: &mut ClassicalRouter<'_>) {
        self.active_notes.clear();
        sink.all_notes_off();
    }

    pub fn advance_block(&mut self, frames: usize, intensity: f32, sink: &mut ClassicalRouter<'_>) {
        // Release notes whose duration elapsed in this block.
        let mut i = 0;
        while i < self.active_notes.len() {
            if self.active_notes[i].remaining_samples <= frames {
                let n = self.active_notes.swap_remove(i);
                sink.note_off(n.channel, n.midi);
            } else {
                self.active_notes[i].remaining_samples -= frames;
                i += 1;
            }
        }

        let mut remaining = frames;
        while remaining > 0 {
            if self.samples_to_next_step == 0 {
                self.trigger_step(intensity, sink);
                self.step_samples(intensity);
            }
            let step = remaining.min(self.samples_to_next_step);
            self.samples_to_next_step -= step;
            remaining -= step;
        }
    }

    fn trigger(&mut self, channel: u8, midi: i32, vel: f32, dur_samples: usize, pan: f32, sink: &mut ClassicalRouter<'_>) {
        let m = midi.clamp(24, 108) as u8;
        // Release previous sounding copy of the same channel+pitch first.
        if let Some(pos) = self.active_notes.iter().position(|n| n.channel == channel && n.midi == m) {
            self.active_notes.swap_remove(pos);
            sink.note_off(channel, m);
        }
        sink.note_on(channel, m, vel, pan);
        self.active_notes.push(ActiveNote { channel, midi: m, remaining_samples: dur_samples.max(256) });
    }

    fn step_samples(&mut self, intensity: f32) {
        let base_bpm = 64.0 + intensity.clamp(0.0, 1.0) * 56.0;
        // Subtle rubato breathing (~±2.2%) over a 4-bar phrase.
        self.phrase_phase = (self.phrase_phase + 1.0 / 64.0) % 1.0;
        let rubato = 1.0 + 0.022 * (self.phrase_phase * TAU).sin();
        self.bpm = base_bpm * rubato;
        let sixteenth_sec = 60.0 / self.bpm / 4.0;
        // Tiny human micro-timing jitter (±1.5% of a 16th note).
        let jitter = 1.0 + self.rng.signed_f32() * 0.015;
        self.samples_to_next_step = ((sixteenth_sec * jitter) * SAMPLE_RATE as f32).round().max(256.0) as usize;
    }

    fn trigger_step(&mut self, intensity: f32, sink: &mut ClassicalRouter<'_>) {
        let int = intensity.clamp(0.0, 1.0);
        let sixteenth = ((60.0 / self.bpm.max(40.0) / 4.0) * SAMPLE_RATE as f32) as usize;
        let bar_samples = sixteenth * 16;

        // Smooth 4-bar phrase velocity swell.
        let phrase_swell = 0.88 + 0.14 * (0.5 - 0.5 * (self.phrase_phase * TAU).cos());

        if self.step_in_bar == 0 {
            let slow_harmonic_rhythm = int < 0.28 || matches!(self.section, Section::Intro | Section::Breakdown);
            if !slow_harmonic_rhythm || self.section_bar % 2 == 0 {
                let deg = self.prog[self.prog_idx % self.prog.len()];
                self.prog_idx = (self.prog_idx + 1) % self.prog.len();
                let use_seventh = int > 0.35 && self.rng.chance(0.45);
                let chord = self.key.diatonic_chord(deg, use_seventh, false);
                self.voicing = voice_lead(&chord, &self.voicing, 48, 71);

                // Warm Cello root (Ch 2) on beat 1.
                let bass_midi = self.key.midi_for_degree(deg as i32, 2);
                if int >= 0.15 && self.section != Section::Breakdown {
                    let cello_vel = (0.42 + 0.25 * int) * phrase_swell;
                    self.trigger(2, bass_midi, cello_vel, bar_samples.saturating_sub(sixteenth), -0.15, sink);
                }

                // String Ensemble (Ch 1) swells during MainA / VariationA / BridgeB.
                if int >= 0.32 && !matches!(self.section, Section::Intro | Section::Breakdown) && self.section_bar % 2 == 0 {
                    let count = if int >= 0.68 { self.voicing.len().min(4) } else { self.voicing.len().min(3) };
                    for idx in 0..count {
                        let m = self.voicing[idx];
                        let pan = -0.35 + 0.7 * (idx as f32 / (count.max(2) - 1) as f32);
                        let str_vel = (0.34 + 0.24 * int) * phrase_swell;
                        self.trigger(1, m + 12, str_vel, bar_samples * 2 - sixteenth * 2, pan, sink);
                    }
                }
            }
        }

        if self.voicing.is_empty() {
            let chord = self.key.diatonic_chord(0, false, false);
            self.voicing = voice_lead(&chord, &[], 48, 71);
        }

        // Piano accompaniment patterns (Ch 0).
        let n_voices = self.voicing.len();
        if int < 0.30 {
            // Adagio: gentle chord pulse on beat 1, sparse arpeggio on beats 2, 3, 4.
            match self.step_in_bar {
                0 => {
                    for idx in 0..n_voices {
                        let m = self.voicing[idx];
                        let pan = ((m as f32 - 60.0) / 24.0).clamp(-0.5, 0.5);
                        let vel = (0.36 + 0.08 * self.rng.f32()) * phrase_swell;
                        self.trigger(0, m, vel, sixteenth * 12, pan, sink);
                    }
                }
                4 | 8 | 12 if self.rng.chance(0.65) => {
                    let m = self.voicing[(self.step_in_bar / 4) % n_voices] + 12;
                    let pan = ((m as f32 - 60.0) / 24.0).clamp(-0.5, 0.5);
                    self.trigger(0, m, 0.32 * phrase_swell, sixteenth * 5, pan, sink);
                }
                _ => {}
            }
        } else if int < 0.68 {
            // Moderato: flowing 8th-note Alberti / broken chord pattern.
            if self.step_in_bar % 2 == 0 {
                const ALBERTI: [usize; 8] = [0, 2, 1, 2, 0, 2, 1, 2];
                let slot = (self.step_in_bar / 2) % 8;
                let voice_idx = ALBERTI[slot] % n_voices;
                let m = self.voicing[voice_idx];
                let accent = if self.step_in_bar % 4 == 0 { 1.0 } else { 0.78 };
                let vel = (0.38 + 0.16 * int) * accent * phrase_swell;
                let pan = ((m as f32 - 60.0) / 24.0).clamp(-0.5, 0.5);
                self.trigger(0, m, vel, sixteenth * 3, pan, sink);
            }
        } else {
            // Allegro: energetic minimalist/baroque ostinato + harp accents (Ch 3).
            let m = self.voicing[(self.step_in_bar / 2) % n_voices];
            let play_step = self.step_in_bar % 2 == 0 || (int > 0.84 && self.step_in_bar % 4 == 3);
            if play_step {
                let accent = if self.step_in_bar % 4 == 0 { 1.05 } else { 0.80 };
                let vel = (0.46 + 0.22 * int) * accent * phrase_swell;
                let pan = ((m as f32 - 60.0) / 24.0).clamp(-0.5, 0.5);
                self.trigger(0, m, vel.min(0.88), sixteenth * 2, pan, sink);
            }
            if self.step_in_bar % 4 == 0 && self.section != Section::Intro {
                let harp_m = self.voicing[(self.step_in_bar / 4) % n_voices] + 12;
                self.trigger(3, harp_m, 0.44 * phrase_swell, sixteenth * 4, 0.28, sink);
            }
        }

        // Expressive stepwise melody (Ch 0 upper register).
        let melody_on_step = match self.step_in_bar {
            0 | 8 => self.rng.chance(0.55 + 0.30 * int),
            4 | 12 => self.rng.chance(0.35 + 0.35 * int),
            2 | 6 | 10 | 14 => int >= 0.35 && self.rng.chance(0.25 + 0.25 * int),
            _ => false,
        };
        if melody_on_step && self.section != Section::Breakdown {
            let step_move = match self.rng.range_usize(0, 10) {
                0..=3 => 1,
                4..=6 => -1,
                7 => 2,
                8 => -2,
                _ => 0,
            };
            self.melody_deg = (self.melody_deg + step_move).clamp(-2, 11);
            let mel_midi = self.key.midi_for_degree(self.melody_deg, 5);
            let vel = (0.42 + 0.24 * int + 0.06 * self.rng.signed_f32()) * phrase_swell;
            let dur = if int < 0.4 { sixteenth * 6 } else { sixteenth * 4 };
            self.trigger(0, mel_midi, vel.clamp(0.2, 0.88), dur, 0.18, sink);
        }

        // Advance bar and macro section state machine.
        self.step_in_bar += 1;
        if self.step_in_bar >= 16 {
            self.step_in_bar = 0;
            self.section_bar += 1;
            if self.section_bar >= self.section.bars() {
                self.section_bar = 0;
                let prev = self.section;
                self.section = self.section.next();
                if prev == Section::Breakdown {
                    self.key = self.key.modulate_step(&mut self.rng);
                    self.prog = pick_prog(self.key.scale, &mut self.rng);
                    self.prog_idx = 0;
                }
            }
        }
    }
}

fn pick_initial_key(rng: &mut Rng) -> Key {
    const KEYS: [(u8, Scale); 6] = [
        (2, Scale::NaturalMinor), // D minor
        (9, Scale::NaturalMinor), // A minor
        (0, Scale::Major),        // C major
        (5, Scale::Major),        // F major
        (4, Scale::NaturalMinor), // E minor
        (7, Scale::Major),        // G major
    ];
    let &(root, scale) = rng.pick(&KEYS);
    Key::new(root, scale)
}

fn pick_prog(scale: Scale, rng: &mut Rng) -> &'static [usize] {
    match scale {
        Scale::Major | Scale::Lydian => *rng.pick(MAJOR_PROGS),
        Scale::NaturalMinor | Scale::Dorian => *rng.pick(MINOR_PROGS),
    }
}
