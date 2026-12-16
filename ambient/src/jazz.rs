//! Jazz generative composer:
//! extended 7th/9th rootless voicings, ii–V–I and modal progressions,
//! 12-step triplet swing grid, chromatic walking upright bass, brushed/ride
//! jazz drums (MIDI channel 9), and alternating piano / vibraphone melodies.

use std::f32::consts::TAU;

use crate::SAMPLE_RATE;
use crate::classical::ChannelTarget;
use crate::soundfont::SoundFontEngine;
use crate::synth::{DrumSynth, DspSynth, VoiceKind};
use crate::theory::{Chord, Key, Rng, Scale, Section, voice_lead};

pub struct JazzRouter<'a> {
    pub dsp: &'a mut DspSynth,
    pub drums: &'a mut DrumSynth,
    pub rack: &'a mut [(String, SoundFontEngine)],
    /// Targets for `[JazzPiano (ch 4), UprightBass (ch 5), Vibraphone (ch 6), JazzDrums (ch 9)]`.
    pub targets: [ChannelTarget; 4],
}

impl JazzRouter<'_> {
    fn note_on(&mut self, slot: usize, midi_ch: u8, midi: u8, vel: f32, pan: f32) {
        match self.targets[slot] {
            ChannelTarget::Dsp => {
                let kind = match slot {
                    1 => VoiceKind::PluckedBass,
                    2 => VoiceKind::Vibes,
                    _ => VoiceKind::Piano,
                };
                self.dsp.note_on(midi_ch, kind, midi, vel, pan);
            }
            ChannelTarget::Rack(idx) => {
                if let Some((_, sf)) = self.rack.get_mut(idx) {
                    sf.note_on(midi_ch, midi, vel);
                }
            }
        }
    }

    fn note_off(&mut self, slot: usize, midi_ch: u8, midi: u8) {
        match self.targets[slot] {
            ChannelTarget::Dsp => self.dsp.note_off(midi_ch, midi),
            ChannelTarget::Rack(idx) => {
                if let Some((_, sf)) = self.rack.get_mut(idx) {
                    sf.note_off(midi_ch, midi);
                }
            }
        }
    }

    fn drum_hit(&mut self, gm_note: u8, vel: f32) {
        match self.targets[3] {
            ChannelTarget::Dsp => match gm_note {
                36 => self.drums.trigger_kick(vel * 0.72),
                37 | 38 => self.drums.trigger_snare(vel * 0.55),
                44 => self.drums.trigger_hat(vel * 0.65, false),
                _ => self.drums.trigger_ride(vel * 0.85),
            },
            ChannelTarget::Rack(idx) => {
                if let Some((_, sf)) = self.rack.get_mut(idx) {
                    sf.note_on(9, gm_note, vel);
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

#[derive(Debug, Clone, Copy)]
enum ChordQuality {
    Maj7,
    Min7,
    Dom7,
    HalfDim7,
    Min6,
}

impl ChordQuality {
    /// Rootless 4-note jazz voicing intervals (3rd, 5th, 7th/6th, 9th) relative to root.
    const fn rootless_intervals(self) -> [u8; 4] {
        match self {
            ChordQuality::Maj7 => [4, 7, 11, 2],
            ChordQuality::Min7 => [3, 7, 10, 2],
            ChordQuality::Dom7 => [4, 9, 10, 2],     // 3, 13, b7, 9
            ChordQuality::HalfDim7 => [3, 6, 10, 0], // b3, b5, b7, 1
            ChordQuality::Min6 => [3, 7, 9, 2],
        }
    }

    const fn third_semi(self) -> i32 {
        match self {
            ChordQuality::Maj7 | ChordQuality::Dom7 => 4,
            ChordQuality::Min7 | ChordQuality::HalfDim7 | ChordQuality::Min6 => 3,
        }
    }

    const fn fifth_semi(self) -> i32 {
        match self {
            ChordQuality::HalfDim7 => 6,
            _ => 7,
        }
    }
}

type JazzBar = (u8, ChordQuality); // (semitone offset from key root, quality)

const MAJOR_STANDARDS: &[&[JazzBar]] = &[
    // ii7 - V7 - Imaj7 - VI7
    &[(2, ChordQuality::Min7), (7, ChordQuality::Dom7), (0, ChordQuality::Maj7), (9, ChordQuality::Dom7)],
    // Imaj7 - vi7 - ii7 - V7 - iii7 - VI7 - ii7 - V7
    &[
        (0, ChordQuality::Maj7),
        (9, ChordQuality::Min7),
        (2, ChordQuality::Min7),
        (7, ChordQuality::Dom7),
        (4, ChordQuality::Min7),
        (9, ChordQuality::Dom7),
        (2, ChordQuality::Min7),
        (7, ChordQuality::Dom7),
    ],
    // Imaj7 - IVmaj7 - iii7 - VI7 - ii7 - V7 - Imaj7 - V7
    &[
        (0, ChordQuality::Maj7),
        (5, ChordQuality::Maj7),
        (4, ChordQuality::Min7),
        (9, ChordQuality::Dom7),
        (2, ChordQuality::Min7),
        (7, ChordQuality::Dom7),
        (0, ChordQuality::Maj7),
        (7, ChordQuality::Dom7),
    ],
];

const MINOR_STANDARDS: &[&[JazzBar]] = &[
    // i7 - iv7 - i7 - VI7 - iiø7 - V7 - i6 - V7
    &[
        (0, ChordQuality::Min7),
        (5, ChordQuality::Min7),
        (0, ChordQuality::Min7),
        (8, ChordQuality::Dom7),
        (2, ChordQuality::HalfDim7),
        (7, ChordQuality::Dom7),
        (0, ChordQuality::Min6),
        (7, ChordQuality::Dom7),
    ],
    // Modal Dorian vamp: i7 - i7 - iv7 - iv7 - bVII7 - VI7 - V7 - i7
    &[
        (0, ChordQuality::Min7),
        (0, ChordQuality::Min7),
        (5, ChordQuality::Min7),
        (5, ChordQuality::Min7),
        (10, ChordQuality::Dom7),
        (8, ChordQuality::Dom7),
        (7, ChordQuality::Dom7),
        (0, ChordQuality::Min7),
    ],
];

const COMP_PATTERNS: &[&[usize]] = &[
    &[0, 5, 11],
    &[2, 6, 11],
    &[0, 8],
    &[2, 9],
];

#[derive(Clone, Copy)]
struct ActiveNote {
    slot: usize,
    midi_ch: u8,
    midi: u8,
    remaining_samples: usize,
}

pub struct JazzComposer {
    rng: Rng,
    pub key: Key,
    pub section: Section,
    pub bpm: f32,
    prog: &'static [JazzBar],
    prog_idx: usize,
    section_bar: usize,
    /// 12 triplet eighth ticks per 4/4 bar (0, 3, 6, 9 = beats 1..4; 2, 5, 8, 11 = swung "and"s).
    step_in_bar: usize,
    samples_to_next_step: usize,
    voicing: Vec<i32>,
    current_bar: JazzBar,
    next_bar: JazzBar,
    comp_pattern_idx: usize,
    melody_deg: i32,
    phrase_phase: f32,
    vibes_lead: bool,
    active_notes: Vec<ActiveNote>,
}

impl JazzComposer {
    pub fn new(seed: u64) -> Self {
        let mut rng = Rng::new(seed);
        let key = pick_initial_key(&mut rng);
        let prog = pick_prog(key.scale, &mut rng);
        let current_bar = prog[0];
        let next_bar = prog[1 % prog.len()];
        JazzComposer {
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
            current_bar,
            next_bar,
            comp_pattern_idx: 0,
            melody_deg: 2,
            phrase_phase: 0.0,
            vibes_lead: false,
            active_notes: Vec::with_capacity(64),
        }
    }

    pub fn reseed(&mut self, seed: u64, router: &mut JazzRouter<'_>) {
        self.flush_notes(router);
        self.rng = Rng::new(seed);
        self.key = pick_initial_key(&mut self.rng);
        self.prog = pick_prog(self.key.scale, &mut self.rng);
        self.section = Section::Intro;
        self.prog_idx = 0;
        self.section_bar = 0;
        self.step_in_bar = 0;
        self.samples_to_next_step = 0;
        self.voicing.clear();
        self.current_bar = self.prog[0];
        self.next_bar = self.prog[1 % self.prog.len()];
        self.melody_deg = 2;
        self.vibes_lead = self.rng.chance(0.4);
    }

    pub fn flush_notes(&mut self, router: &mut JazzRouter<'_>) {
        self.active_notes.clear();
        router.all_notes_off();
    }

    pub fn advance_block(&mut self, frames: usize, intensity: f32, router: &mut JazzRouter<'_>) {
        let mut i = 0;
        while i < self.active_notes.len() {
            if self.active_notes[i].remaining_samples <= frames {
                let n = self.active_notes.swap_remove(i);
                router.note_off(n.slot, n.midi_ch, n.midi);
            } else {
                self.active_notes[i].remaining_samples -= frames;
                i += 1;
            }
        }

        let mut remaining = frames;
        while remaining > 0 {
            if self.samples_to_next_step == 0 {
                self.trigger_step(intensity, router);
                self.step_samples(intensity);
            }
            let step = remaining.min(self.samples_to_next_step);
            self.samples_to_next_step -= step;
            remaining -= step;
        }
    }

    fn trigger(&mut self, slot: usize, midi_ch: u8, midi: i32, vel: f32, dur_samples: usize, pan: f32, router: &mut JazzRouter<'_>) {
        let m = midi.clamp(24, 108) as u8;
        if let Some(pos) = self.active_notes.iter().position(|n| n.slot == slot && n.midi == m) {
            self.active_notes.swap_remove(pos);
            router.note_off(slot, midi_ch, m);
        }
        router.note_on(slot, midi_ch, m, vel, pan);
        self.active_notes.push(ActiveNote { slot, midi_ch, midi: m, remaining_samples: dur_samples.max(256) });
    }

    fn step_samples(&mut self, intensity: f32) {
        let int = intensity.clamp(0.0, 1.0);
        self.bpm = 66.0 + int * 88.0;
        self.phrase_phase = (self.phrase_phase + 1.0 / 48.0) % 1.0;
        // 12 triplet eighth subdivisions per 4/4 bar => 3 steps per quarter-note beat.
        let triplet_sec = 60.0 / self.bpm / 3.0;
        let jitter = 1.0 + self.rng.signed_f32() * 0.018;
        self.samples_to_next_step = ((triplet_sec * jitter) * SAMPLE_RATE as f32).round().max(256.0) as usize;
    }

    fn trigger_step(&mut self, intensity: f32, router: &mut JazzRouter<'_>) {
        let int = intensity.clamp(0.0, 1.0);
        let triplet = ((60.0 / self.bpm.max(40.0) / 3.0) * SAMPLE_RATE as f32) as usize;
        let beat = triplet * 3;
        let bar_samples = beat * 4;
        let swell = 0.88 + 0.14 * (0.5 - 0.5 * (self.phrase_phase * TAU).cos());

        if self.step_in_bar == 0 {
            self.current_bar = self.prog[self.prog_idx % self.prog.len()];
            self.next_bar = self.prog[(self.prog_idx + 1) % self.prog.len()];
            self.prog_idx = (self.prog_idx + 1) % self.prog.len();
            self.comp_pattern_idx = self.rng.range_usize(0, COMP_PATTERNS.len());

            let (off_semi, qual) = self.current_bar;
            let root_pc = (self.key.root_pc + off_semi) % 12;
            let tones = qual.rootless_intervals().iter().map(|&iv| (root_pc + iv) % 12).collect();
            let chord = Chord { root_pc, tones };
            self.voicing = voice_lead(&chord, &self.voicing, 50, 72);
        }

        if self.voicing.is_empty() {
            let chord = self.key.diatonic_chord(0, true, false);
            self.voicing = voice_lead(&chord, &[], 50, 72);
        }

        let (off_semi, qual) = self.current_bar;
        let cur_root_midi = 36 + ((self.key.root_pc + off_semi) % 12) as i32; // C2..B2 range
        let next_root_midi = 36 + ((self.key.root_pc + self.next_bar.0) % 12) as i32;

        // 1. Walking Upright Bass (slot 1, MIDI ch 5)
        if int < 0.28 {
            if matches!(self.step_in_bar, 0 | 6) {
                let note = if self.step_in_bar == 0 { cur_root_midi } else { cur_root_midi + qual.fifth_semi() };
                self.trigger(1, 5, note, 0.56 * swell, beat * 2 - 256, -0.1, router);
            }
        } else {
            let bass_note = match self.step_in_bar {
                0 => Some((cur_root_midi, beat - 128, 0.68)),
                3 => {
                    let tone = if self.rng.chance(0.65) { qual.third_semi() } else { qual.fifth_semi() };
                    Some((cur_root_midi + tone, beat - 128, 0.58))
                }
                6 => {
                    let tone = if self.rng.chance(0.5) { qual.fifth_semi() } else { 12 };
                    Some((cur_root_midi + tone, beat - 128, 0.60))
                }
                9 => {
                    // Chromatic approach into next bar's chord root.
                    let dir = if self.rng.chance(0.55) { -1 } else { 1 };
                    let mut approach = next_root_midi + dir;
                    if approach < 34 {
                        approach += 12;
                    }
                    Some((approach, beat - 128, 0.56))
                }
                11 if int >= 0.60 && self.rng.chance(0.32) => {
                    Some((cur_root_midi + qual.fifth_semi(), triplet, 0.42))
                }
                _ => None,
            };
            if let Some((note, dur, vel)) = bass_note {
                self.trigger(1, 5, note, vel * swell, dur, -0.1, router);
            }
        }

        // 2. Piano Comping (slot 0, MIDI ch 4)
        let comp_hit = if int < 0.30 {
            self.step_in_bar == 0
        } else {
            COMP_PATTERNS[self.comp_pattern_idx].contains(&self.step_in_bar)
        };
        if comp_hit {
            let dur = if int < 0.30 {
                bar_samples - triplet
            } else if matches!(self.step_in_bar, 0 | 6) {
                beat + triplet
            } else {
                triplet * 2
            };
            let accent = if self.step_in_bar % 3 == 2 { 0.85 } else { 0.96 };
            for idx in 0..self.voicing.len() {
                let m = self.voicing[idx];
                let pan = ((m as f32 - 60.0) / 24.0).clamp(-0.4, 0.4);
                let vel = (0.36 + 0.14 * int) * accent * swell;
                self.trigger(0, 4, m, vel, dur, pan, router);
            }
        }

        // 3. Brushed / Ride Jazz Drums (slot 3, MIDI ch 9)
        if int >= 0.24 && self.section != Section::Breakdown {
            // Ride cymbal swing pattern: 1, 2, "and", 3, 4, "and" -> steps 0, 3, 5, 6, 9, 11
            let ride_hit = match self.step_in_bar {
                0 | 6 => Some(0.54 + 0.16 * int),
                3 | 9 => Some(0.46 + 0.16 * int),
                5 | 11 if int >= 0.34 => Some(0.34 + 0.14 * int),
                _ => None,
            };
            if let Some(v) = ride_hit {
                router.drum_hit(51, v * swell);
            }
            // Hi-hat pedal "chick" on beats 2 and 4 (steps 3 and 9).
            if matches!(self.step_in_bar, 3 | 9) {
                router.drum_hit(44, (0.38 + 0.18 * int) * swell);
            }
            // Soft feathered kick on beat 1 (and occasional turnaround on step 11).
            if int >= 0.50 && self.step_in_bar == 0 {
                router.drum_hit(36, 0.36 + 0.14 * int);
            }
            // Brush snare / rimshot ghost comping.
            let snare_hit = match self.step_in_bar {
                2 | 8 if self.rng.chance(0.28 + 0.22 * int) => Some((38, 0.28 + 0.16 * int)),
                11 if int >= 0.55 && self.rng.chance(0.35) => Some((37, 0.34 + 0.14 * int)),
                _ => None,
            };
            if let Some((note, vel)) = snare_hit {
                router.drum_hit(note, vel * swell);
            }
        }

        // 4. Alternating Lyrical Piano Lead (slot 0, ch 4) & Vibraphone Color (slot 2, ch 6)
        if self.section != Section::Breakdown {
            let lead_chance = match self.step_in_bar {
                0 | 6 => 0.42 + 0.24 * int,
                2 | 8 => 0.32 + 0.28 * int,
                3 | 9 => 0.26 + 0.22 * int,
                5 | 11 if int >= 0.45 => 0.24 + 0.20 * int,
                _ => 0.0,
            };
            if lead_chance > 0.0 && self.rng.chance(lead_chance) {
                let move_deg = match self.rng.range_usize(0, 10) {
                    0..=3 => 1,
                    4..=6 => -1,
                    7 => 2,
                    8 => -2,
                    _ => 0,
                };
                self.melody_deg = (self.melody_deg + move_deg).clamp(-1, 11);
                let mel_midi = self.key.midi_for_degree(self.melody_deg, 5);
                let dur = if int < 0.35 { beat * 2 } else { triplet * 3 };
                if self.vibes_lead {
                    let vel = (0.42 + 0.20 * int) * swell;
                    self.trigger(2, 6, mel_midi, vel, dur + triplet * 2, 0.25, router);
                } else {
                    let vel = (0.44 + 0.22 * int) * swell;
                    self.trigger(0, 4, mel_midi, vel, dur, 0.15, router);
                }
            }
        }

        // Advance bar and macro section state machine.
        self.step_in_bar += 1;
        if self.step_in_bar >= 12 {
            self.step_in_bar = 0;
            self.section_bar += 1;
            if self.section_bar >= self.section.bars() {
                self.section_bar = 0;
                let prev = self.section;
                self.section = self.section.next();
                self.vibes_lead = matches!(self.section, Section::BridgeB | Section::Intro) || (self.section == Section::VariationA && self.rng.chance(0.5));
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
        (5, Scale::Major),        // F major
        (10, Scale::Major),       // Bb major
        (3, Scale::Major),        // Eb major
        (2, Scale::Dorian),       // D Dorian
        (7, Scale::NaturalMinor), // G minor
        (0, Scale::Major),        // C major
    ];
    let &(root, scale) = rng.pick(&KEYS);
    Key::new(root, scale)
}

fn pick_prog(scale: Scale, rng: &mut Rng) -> &'static [JazzBar] {
    match scale {
        Scale::Major | Scale::Lydian => *rng.pick(MAJOR_STANDARDS),
        Scale::NaturalMinor | Scale::Dorian => *rng.pick(MINOR_STANDARDS),
    }
}
