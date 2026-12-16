//! Electronic generative composer:
//! pure-DSP evolving analog pads, modal sub-bass, Euclidean/arpeggiated plucks,
//! and intensity-gated synthesized percussion with gentle pad sidechain breathing.

use std::f32::consts::TAU;

use crate::SAMPLE_RATE;
use crate::synth::{DrumSynth, DspSynth, VoiceKind};
use crate::theory::{Key, Rng, Scale, Section, voice_lead};

#[derive(Clone, Copy)]
struct ActiveNote {
    channel: u8,
    midi: u8,
    remaining_samples: usize,
}

const MODAL_PROGS: &[&[usize]] = &[
    &[0, 3, 4, 2], // i - iv - v - III
    &[0, 5, 6, 4], // i - VI - VII - v
    &[0, 2, 3, 5], // I - iii - IV - vi (in Lydian/Major)
];

pub struct ElectronicComposer {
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
    lfo_phase: f32,
    active_notes: Vec<ActiveNote>,
}

impl ElectronicComposer {
    pub fn new(seed: u64) -> Self {
        let mut rng = Rng::new(seed);
        let key = pick_initial_key(&mut rng);
        let prog = *rng.pick(MODAL_PROGS);
        ElectronicComposer {
            rng,
            key,
            section: Section::Intro,
            bpm: 98.0,
            prog,
            prog_idx: 0,
            section_bar: 0,
            step_in_bar: 0,
            samples_to_next_step: 0,
            voicing: Vec::new(),
            lfo_phase: 0.0,
            active_notes: Vec::with_capacity(48),
        }
    }

    pub fn reseed(&mut self, seed: u64, synth: &mut DspSynth) {
        self.flush_notes(synth);
        self.rng = Rng::new(seed);
        self.key = pick_initial_key(&mut self.rng);
        self.prog = *self.rng.pick(MODAL_PROGS);
        self.section = Section::Intro;
        self.prog_idx = 0;
        self.section_bar = 0;
        self.step_in_bar = 0;
        self.samples_to_next_step = 0;
        self.voicing.clear();
    }

    pub fn flush_notes(&mut self, synth: &mut DspSynth) {
        for n in self.active_notes.drain(..) {
            synth.note_off(n.channel, n.midi);
        }
    }

    pub fn advance_block(&mut self, frames: usize, intensity: f32, synth: &mut DspSynth, drums: &mut DrumSynth) {
        let int = intensity.clamp(0.0, 1.0);
        self.lfo_phase = (self.lfo_phase + (frames as f32 / SAMPLE_RATE as f32) * 0.08) % 1.0;
        let lfo = 0.5 + 0.5 * (self.lfo_phase * TAU).sin();
        synth.brightness = (0.18 + int * 0.64 + 0.14 * lfo).clamp(0.1, 0.96);
        synth.pad_duck = if int >= 0.30 { drums.sidechain_env } else { 1.0 };

        let mut i = 0;
        while i < self.active_notes.len() {
            if self.active_notes[i].remaining_samples <= frames {
                let n = self.active_notes.swap_remove(i);
                synth.note_off(n.channel, n.midi);
            } else {
                self.active_notes[i].remaining_samples -= frames;
                i += 1;
            }
        }

        let mut remaining = frames;
        while remaining > 0 {
            if self.samples_to_next_step == 0 {
                self.trigger_step(int, synth, drums);
                self.step_samples(int);
            }
            let step = remaining.min(self.samples_to_next_step);
            self.samples_to_next_step -= step;
            remaining -= step;
        }
    }

    fn trigger(&mut self, channel: u8, kind: VoiceKind, midi: i32, vel: f32, dur_samples: usize, pan: f32, synth: &mut DspSynth) {
        let m = midi.clamp(24, 108) as u8;
        if let Some(pos) = self.active_notes.iter().position(|n| n.channel == channel && n.midi == m) {
            self.active_notes.swap_remove(pos);
            synth.note_off(channel, m);
        }
        synth.note_on(channel, kind, m, vel, pan);
        self.active_notes.push(ActiveNote { channel, midi: m, remaining_samples: dur_samples.max(256) });
    }

    fn step_samples(&mut self, int: f32) {
        self.bpm = 78.0 + int * 46.0;
        let sixteenth_sec = 60.0 / self.bpm / 4.0;
        self.samples_to_next_step = (sixteenth_sec * SAMPLE_RATE as f32).round().max(256.0) as usize;
    }

    fn trigger_step(&mut self, int: f32, synth: &mut DspSynth, drums: &mut DrumSynth) {
        let sixteenth = ((60.0 / self.bpm.max(40.0) / 4.0) * SAMPLE_RATE as f32) as usize;
        let bar_samples = sixteenth * 16;

        // Harmony & Pad / Sub-bass updates on beat 1.
        if self.step_in_bar == 0 && (self.section_bar % 2 == 0 || int >= 0.65) {
            let deg = self.prog[self.prog_idx % self.prog.len()];
            self.prog_idx = (self.prog_idx + 1) % self.prog.len();
            let chord = self.key.diatonic_chord(deg, true, int < 0.45);
            self.voicing = voice_lead(&chord, &self.voicing, 52, 76);

            let pad_dur = if int >= 0.65 { bar_samples } else { bar_samples * 2 } - sixteenth * 2;
            let count = self.voicing.len();
            for idx in 0..count {
                let m = self.voicing[idx];
                let pan = -0.45 + 0.9 * (idx as f32 / (count.max(2) - 1) as f32);
                self.trigger(0, VoiceKind::Pad, m, 0.36 + 0.14 * int, pad_dur, pan, synth);
            }

            if int < 0.30 {
                // Deep ambient sub drone.
                let bass = self.key.midi_for_degree(deg as i32, 2);
                self.trigger(1, VoiceKind::SubBass, bass, 0.42, bar_samples * 2 - sixteenth * 2, 0.0, synth);
            }
        }

        if self.voicing.is_empty() {
            let chord = self.key.diatonic_chord(0, true, false);
            self.voicing = voice_lead(&chord, &[], 52, 76);
        }

        // Sub-bass rhythmic groove when drums are active.
        if int >= 0.30 {
            let deg = self.prog[self.prog_idx.saturating_sub(1) % self.prog.len()];
            let bass = self.key.midi_for_degree(deg as i32, 2);
            let play_bass = if int < 0.65 {
                matches!(self.step_in_bar, 0 | 6 | 10)
            } else {
                self.step_in_bar % 2 == 0
            };
            if play_bass {
                let oct = if int >= 0.65 && self.step_in_bar % 4 == 2 { 12 } else { 0 };
                let dur = if int < 0.65 { sixteenth * 4 } else { sixteenth * 2 - 128 };
                self.trigger(1, VoiceKind::SubBass, bass + oct, 0.44 + 0.18 * int, dur, 0.0, synth);
            }
        }

        // Filtered Pluck / Arp patterns (Ch 2).
        let n_voices = self.voicing.len();
        if int < 0.30 {
            if matches!(self.step_in_bar, 0 | 6 | 10) && self.rng.chance(0.55) {
                let m = self.voicing[self.rng.range_usize(0, n_voices)] + 12;
                let pan = self.rng.range_f32(-0.55, 0.55);
                self.trigger(2, VoiceKind::Pluck, m, 0.32, sixteenth * 4, pan, synth);
            }
        } else if int < 0.65 {
            if self.step_in_bar % 2 == 0 && self.rng.chance(0.75) {
                let m = self.voicing[(self.step_in_bar / 2) % n_voices] + 12;
                let pan = if (self.step_in_bar / 2) % 2 == 0 { -0.35 } else { 0.35 };
                self.trigger(2, VoiceKind::Pluck, m, 0.38 + 0.16 * int, sixteenth * 2, pan, synth);
            }
        } else if self.section != Section::Breakdown {
            let play = self.step_in_bar % 2 == 0 || self.rng.chance(0.45);
            if play {
                let idx = (self.step_in_bar + self.section_bar) % n_voices;
                let lift = if self.step_in_bar % 8 == 6 { 24 } else { 12 };
                let m = self.voicing[idx] + lift;
                let pan = -0.4 + 0.8 * ((self.step_in_bar % 4) as f32 / 3.0);
                self.trigger(2, VoiceKind::Pluck, m, 0.45 + 0.22 * int, sixteenth * 2, pan, synth);
            }
        }

        // Intensity-gated drums (silent below 0.30 and during Breakdown).
        if int >= 0.30 && self.section != Section::Breakdown {
            if int < 0.65 {
                // Downtempo / Chillwave groove.
                if matches!(self.step_in_bar, 0 | 6 | 10) {
                    drums.trigger_kick(0.52 + 0.22 * int);
                }
                if matches!(self.step_in_bar, 4 | 12) && self.section != Section::Intro {
                    drums.trigger_snare(0.42 + 0.18 * int);
                }
                if self.step_in_bar % 2 == 0 {
                    let open = self.step_in_bar == 14 && self.rng.chance(0.4);
                    drums.trigger_hat(0.22 + 0.15 * int, open);
                }
            } else {
                // Driving melodic progressive / deep house groove.
                if self.step_in_bar % 4 == 0 {
                    drums.trigger_kick(0.76 + 0.18 * int);
                }
                if matches!(self.step_in_bar, 4 | 12) && self.section != Section::Intro {
                    drums.trigger_snare(0.62 + 0.20 * int);
                }
                let hat_hit = self.step_in_bar % 2 == 1 || self.rng.chance(0.45);
                if hat_hit {
                    let open = self.step_in_bar % 4 == 2;
                    drums.trigger_hat(if open { 0.42 } else { 0.26 }, open);
                }
            }
        }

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
                    self.prog = *self.rng.pick(MODAL_PROGS);
                    self.prog_idx = 0;
                }
            }
        }
    }
}

fn pick_initial_key(rng: &mut Rng) -> Key {
    const KEYS: [(u8, Scale); 5] = [
        (9, Scale::Dorian),       // A Dorian
        (2, Scale::NaturalMinor), // D minor
        (4, Scale::NaturalMinor), // E minor
        (5, Scale::Lydian),       // F Lydian
        (7, Scale::Dorian),       // G Dorian
    ];
    let &(root, scale) = rng.pick(&KEYS);
    Key::new(root, scale)
}
