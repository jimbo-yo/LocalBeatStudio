//! Vocal-free Rock generative composer:
//! atmospheric post-rock arpeggios -> classic/indie rock grooves -> driving
//! power chords, walking/octave electric bass, acoustic rock drum backbeats & fills,
//! and minor/major pentatonic lead guitar phrasing.

use std::f32::consts::TAU;

use crate::SAMPLE_RATE;
use crate::classical::ChannelTarget;
use crate::soundfont::SoundFontEngine;
use crate::synth::{DrumSynth, DspSynth, VoiceKind};
use crate::theory::{Chord, Key, Rng, Scale, Section, voice_lead};

pub struct RockRouter<'a> {
    pub dsp: &'a mut DspSynth,
    pub drums: &'a mut DrumSynth,
    pub rack: &'a mut [(String, SoundFontEngine)],
    /// Targets for `[RockGuitar (ch 7), RockLead (ch 8), RockBass (ch 10), RockDrums (ch 9)]`.
    pub targets: [ChannelTarget; 4],
}

impl RockRouter<'_> {
    fn note_on(&mut self, slot: usize, midi_ch: u8, midi: u8, vel: f32, pan: f32, high_drive: bool) {
        match self.targets[slot] {
            ChannelTarget::Dsp => {
                let kind = match slot {
                    0 => {
                        if high_drive {
                            VoiceKind::OverdriveGuitar
                        } else {
                            VoiceKind::CleanGuitar
                        }
                    }
                    1 => VoiceKind::OverdriveGuitar,
                    _ => VoiceKind::PluckedBass,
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
                36 => self.drums.trigger_kick(vel * 0.92),
                37 | 38 | 43 | 45 | 48 => self.drums.trigger_snare(vel * 0.85),
                42 => self.drums.trigger_hat(vel * 0.72, false),
                46 => self.drums.trigger_hat(vel * 0.85, true),
                _ => self.drums.trigger_ride(vel * 0.92),
            },
            ChannelTarget::Rack(idx) => {
                if let Some((_, sf)) = self.rack.get_mut(idx) {
                    sf.note_on(9, gm_note, vel);
                }
            }
        }
    }

    fn set_lead_expression(&mut self, bend_semitones: f32, vibrato_cc: f32) {
        if let ChannelTarget::Rack(idx) = self.targets[1]
            && let Some((_, sf)) = self.rack.get_mut(idx)
        {
            sf.set_pitch_bend(8, bend_semitones);
            sf.set_modulation(8, vibrato_cc);
        }
    }

    fn all_notes_off(&mut self) {
        self.dsp.all_notes_off();
        for (_, sf) in self.rack.iter_mut() {
            sf.all_notes_off();
        }
        self.set_lead_expression(0.0, 0.0);
    }
}

#[derive(Debug, Clone, Copy)]
enum RockQuality {
    Minor,
    Major,
    Sus2,
}

impl RockQuality {
    const fn intervals(self) -> [u8; 3] {
        match self {
            RockQuality::Minor => [0, 3, 7],
            RockQuality::Major => [0, 4, 7],
            RockQuality::Sus2 => [0, 2, 7],
        }
    }
}

type RockBar = (u8, RockQuality);

const MINOR_ROCK_PROGS: &[&[RockBar]] = &[
    // i - bVI - bIII - bVII
    &[(0, RockQuality::Minor), (8, RockQuality::Major), (3, RockQuality::Major), (10, RockQuality::Major)],
    // i - bVII - bVI - bVII
    &[(0, RockQuality::Minor), (10, RockQuality::Major), (8, RockQuality::Major), (10, RockQuality::Major)],
    // i - iv - bVI - bVII
    &[(0, RockQuality::Minor), (5, RockQuality::Minor), (8, RockQuality::Major), (10, RockQuality::Major)],
];

const MAJOR_ROCK_PROGS: &[&[RockBar]] = &[
    // I - bVII - IV - I (classic Mixolydian rock)
    &[(0, RockQuality::Major), (10, RockQuality::Major), (5, RockQuality::Major), (0, RockQuality::Sus2)],
    // I - V - vi - IV
    &[(0, RockQuality::Major), (7, RockQuality::Major), (9, RockQuality::Minor), (5, RockQuality::Major)],
    // I - IV - bVII - IV
    &[(0, RockQuality::Major), (5, RockQuality::Major), (10, RockQuality::Major), (5, RockQuality::Major)],
];

const MINOR_PENT: [i32; 5] = [0, 3, 5, 7, 10];
const MAJOR_PENT: [i32; 5] = [0, 2, 4, 7, 9];

/// `(step_in_bar, deg_offset, dur_sixteenths, is_accent)` guitar phrase templates.
const LEAD_PHRASES: &[&[(usize, i32, usize, bool)]] = &[
    // 0: Singing pickup -> held bend -> resolving step
    &[(2, 0, 2, false), (4, 1, 6, true), (10, 0, 2, false), (12, -1, 4, true)],
    // 1: Syncopated classic rock hook
    &[(0, 0, 3, true), (3, 1, 1, false), (4, 2, 6, true), (12, 1, 4, false)],
    // 2: Driving anticipation riff
    &[(0, 2, 2, false), (2, 1, 2, false), (4, 0, 4, true), (10, 1, 2, false), (12, 2, 4, true)],
    // 3: Lyrical post-rock / anthem line
    &[(0, 0, 6, true), (6, 2, 2, false), (8, 1, 8, true)],
    // 4: Short call-and-response answer tail
    &[(6, 1, 2, false), (8, 0, 4, true), (12, -1, 4, false)],
];

const LEAD_RESOLVE_PHRASE: &[(usize, i32, usize, bool)] = &[(0, 1, 2, false), (2, 0, 6, true), (8, 0, 4, true)];

#[derive(Clone, Copy)]
struct ActiveNote {
    slot: usize,
    midi_ch: u8,
    midi: u8,
    remaining_samples: usize,
}

pub struct RockComposer {
    rng: Rng,
    pub key: Key,
    pub section: Section,
    pub bpm: f32,
    prog: &'static [RockBar],
    prog_idx: usize,
    section_bar: usize,
    step_in_bar: usize,
    samples_to_next_step: usize,
    voicing: Vec<i32>,
    current_bar: RockBar,
    next_bar: RockBar,
    lead_phrase_idx: usize,
    lead_anchor_deg: i32,
    lead_answer_active: bool,
    lead_bend_start: f32,
    lead_bend_dur: usize,
    lead_age: usize,
    lead_vib_depth: f32,
    lead_vib_phase: f32,
    lead_ringing: bool,
    phrase_phase: f32,
    active_notes: Vec<ActiveNote>,
}

impl RockComposer {
    pub fn new(seed: u64) -> Self {
        let mut rng = Rng::new(seed);
        let key = pick_initial_key(&mut rng);
        let prog = pick_prog(key.scale, &mut rng);
        let current_bar = prog[0];
        let next_bar = prog[1 % prog.len()];
        let lead_phrase_idx = rng.range_usize(0, 4);
        let lead_anchor_deg = rng.range_usize(1, 5) as i32;
        RockComposer {
            rng,
            key,
            section: Section::Intro,
            bpm: 102.0,
            prog,
            prog_idx: 0,
            section_bar: 0,
            step_in_bar: 0,
            samples_to_next_step: 0,
            voicing: Vec::new(),
            current_bar,
            next_bar,
            lead_phrase_idx,
            lead_anchor_deg,
            lead_answer_active: false,
            lead_bend_start: 0.0,
            lead_bend_dur: 0,
            lead_age: 0,
            lead_vib_depth: 0.0,
            lead_vib_phase: 0.0,
            lead_ringing: false,
            phrase_phase: 0.0,
            active_notes: Vec::with_capacity(64),
        }
    }

    pub fn reseed(&mut self, seed: u64, router: &mut RockRouter<'_>) {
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
        self.lead_phrase_idx = self.rng.range_usize(0, 4);
        self.lead_anchor_deg = self.rng.range_usize(1, 5) as i32;
        self.lead_answer_active = false;
    }

    pub fn flush_notes(&mut self, router: &mut RockRouter<'_>) {
        self.active_notes.clear();
        self.lead_ringing = false;
        self.lead_age = 0;
        router.all_notes_off();
    }

    fn release_slot(&mut self, slot: usize, router: &mut RockRouter<'_>) {
        let mut i = 0;
        while i < self.active_notes.len() {
            if self.active_notes[i].slot == slot {
                let n = self.active_notes.swap_remove(i);
                router.note_off(n.slot, n.midi_ch, n.midi);
            } else {
                i += 1;
            }
        }
    }

    pub fn advance_block(&mut self, frames: usize, intensity: f32, router: &mut RockRouter<'_>) {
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
        if self.lead_ringing && !self.active_notes.iter().any(|n| n.slot == 1) {
            self.lead_ringing = false;
            self.lead_age = 0;
            router.set_lead_expression(0.0, 0.0);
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

        if self.lead_ringing {
            self.lead_age = self.lead_age.saturating_add(frames);
            self.lead_vib_phase = (self.lead_vib_phase + TAU * 5.5 * (frames as f32 / SAMPLE_RATE as f32)) % TAU;
            let scoop = if self.lead_bend_dur > 0 && self.lead_age < self.lead_bend_dur {
                let t = self.lead_age as f32 / self.lead_bend_dur as f32;
                self.lead_bend_start * (1.0 - t) * (1.0 - t)
            } else {
                0.0
            };
            let vib_env = if self.lead_age > 7680 {
                ((self.lead_age - 7680) as f32 / 12000.0).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let vib_semi = self.lead_vib_phase.sin() * 0.11 * vib_env * self.lead_vib_depth;
            let vib_cc = 0.45 * vib_env * self.lead_vib_depth;
            router.set_lead_expression(scoop + vib_semi, vib_cc);
        }
    }

    fn trigger(
        &mut self,
        slot: usize,
        midi_ch: u8,
        midi: i32,
        vel: f32,
        dur_samples: usize,
        pan: f32,
        high_drive: bool,
        router: &mut RockRouter<'_>,
    ) {
        let m = midi.clamp(24, 108) as u8;
        if let Some(pos) = self.active_notes.iter().position(|n| n.slot == slot && n.midi == m) {
            self.active_notes.swap_remove(pos);
            router.note_off(slot, midi_ch, m);
        }
        router.note_on(slot, midi_ch, m, vel, pan, high_drive);
        self.active_notes.push(ActiveNote { slot, midi_ch, midi: m, remaining_samples: dur_samples.max(256) });
    }

    fn step_samples(&mut self, intensity: f32) {
        let int = intensity.clamp(0.0, 1.0);
        self.bpm = 76.0 + int * 56.0;
        self.phrase_phase = (self.phrase_phase + 1.0 / 64.0) % 1.0;
        let sixteenth_sec = 60.0 / self.bpm / 4.0;
        let jitter = 1.0 + self.rng.signed_f32() * 0.012;
        self.samples_to_next_step = ((sixteenth_sec * jitter) * SAMPLE_RATE as f32).round().max(256.0) as usize;
    }

    fn pentatonic_midi(&self, deg: i32, base_octave: i32) -> i32 {
        let scale = match self.key.scale {
            Scale::Major | Scale::Lydian => &MAJOR_PENT,
            Scale::NaturalMinor | Scale::Dorian => &MINOR_PENT,
        };
        let oct = deg.div_euclid(5);
        let idx = deg.rem_euclid(5) as usize;
        (base_octave + 1 + oct) * 12 + self.key.root_pc as i32 + scale[idx]
    }

    fn nearest_chord_midi(&self, approx_midi: i32) -> i32 {
        let root_pc = ((self.key.root_pc + self.current_bar.0) % 12) as i32;
        let intervals = self.current_bar.1.intervals();
        let mut best = approx_midi;
        let mut best_dist = i32::MAX;
        for cand in (approx_midi - 4)..=(approx_midi + 4) {
            let pc = cand.rem_euclid(12);
            if intervals.iter().any(|&iv| (root_pc + iv as i32).rem_euclid(12) == pc) {
                let dist = (cand - approx_midi).abs();
                if dist < best_dist {
                    best_dist = dist;
                    best = cand;
                }
            }
        }
        best.clamp(55, 74)
    }

    fn trigger_step(&mut self, intensity: f32, router: &mut RockRouter<'_>) {
        let int = intensity.clamp(0.0, 1.0);
        let sixteenth = ((60.0 / self.bpm.max(40.0) / 4.0) * SAMPLE_RATE as f32) as usize;
        let bar_samples = sixteenth * 16;
        let swell = 0.90 + 0.12 * (0.5 - 0.5 * (self.phrase_phase * TAU).cos());

        if self.step_in_bar == 0 {
            self.current_bar = self.prog[self.prog_idx % self.prog.len()];
            self.next_bar = self.prog[(self.prog_idx + 1) % self.prog.len()];
            self.prog_idx = (self.prog_idx + 1) % self.prog.len();

            let (off_semi, qual) = self.current_bar;
            let root_pc = (self.key.root_pc + off_semi) % 12;
            let tones = qual.intervals().iter().map(|&iv| (root_pc + iv) % 12).collect();
            let chord = Chord { root_pc, tones };
            self.voicing = voice_lead(&chord, &self.voicing, 48, 69);
        }

        if self.voicing.is_empty() {
            let chord = self.key.diatonic_chord(0, false, false);
            self.voicing = voice_lead(&chord, &[], 48, 69);
        }

        let cur_root_midi = 33 + ((self.key.root_pc + self.current_bar.0) % 12) as i32; // A1..G#2 range
        let next_root_midi = 33 + ((self.key.root_pc + self.next_bar.0) % 12) as i32;

        // 1. Rhythm Guitar (slot 0, MIDI ch 7)
        let n_voices = self.voicing.len();
        if int < 0.30 {
            // Post-rock: shimmering clean broken-chord 8th-note arpeggios.
            if self.step_in_bar % 2 == 0 {
                let slot = (self.step_in_bar / 2) % n_voices;
                let lift = if self.step_in_bar >= 8 { 12 } else { 0 };
                let m = self.voicing[slot] + lift;
                let vel = (0.42 + 0.10 * self.rng.f32()) * swell;
                self.trigger(0, 7, m, vel, sixteenth * 5, -0.22, false, router);
            }
        } else if int < 0.66 {
            // Classic/Indie rock: steady syncopated clean rhythm strums.
            if matches!(self.step_in_bar, 0 | 3 | 6 | 8 | 10 | 14) {
                let accent = if matches!(self.step_in_bar, 0 | 6 | 8) { 1.0 } else { 0.80 };
                let dur = if self.step_in_bar == 0 { sixteenth * 3 } else { sixteenth * 2 };
                for idx in 0..n_voices {
                    let m = self.voicing[idx];
                    self.trigger(0, 7, m, (0.42 + 0.16 * int) * accent * swell, dur, -0.25, false, router);
                }
            }
        } else {
            // Driving rock: tight power chords (root + 5th + octave) with rhythmic drive.
            let gtr_root = cur_root_midi + 12;
            let hit = self.step_in_bar % 2 == 0 || matches!(self.step_in_bar, 3 | 11);
            if hit && self.section != Section::Breakdown {
                let accent = if matches!(self.step_in_bar, 0 | 6 | 10 | 12) { 1.04 } else { 0.72 };
                let dur = if accent > 1.0 { sixteenth * 2 } else { sixteenth - 64 };
                let vel = (0.46 + 0.18 * int) * accent * swell;
                for off in [0, 7, 12] {
                    self.trigger(0, 7, gtr_root + off, vel.min(0.88), dur, -0.28, true, router);
                }
            }
        }

        // 2. Electric Bass (slot 2, MIDI ch 10)
        if int < 0.30 {
            if self.step_in_bar == 0 {
                self.trigger(2, 10, cur_root_midi, 0.58 * swell, bar_samples - sixteenth * 2, 0.0, false, router);
            } else if self.step_in_bar == 8 && self.rng.chance(0.45) {
                self.trigger(2, 10, cur_root_midi + 7, 0.46 * swell, sixteenth * 6, 0.0, false, router);
            }
        } else if int < 0.66 {
            if self.step_in_bar % 2 == 0 {
                let note = if self.step_in_bar == 14 && self.rng.chance(0.55) {
                    cur_root_midi + 7
                } else {
                    cur_root_midi
                };
                let accent = if self.step_in_bar % 4 == 0 { 1.0 } else { 0.80 };
                self.trigger(2, 10, note, (0.56 + 0.16 * int) * accent * swell, sixteenth * 2 - 96, 0.0, false, router);
            }
        } else if self.section != Section::Breakdown {
            let play = self.step_in_bar % 2 == 0 || matches!(self.step_in_bar, 7 | 15);
            if play {
                let note = match self.step_in_bar {
                    12 | 14 => cur_root_midi + 7,
                    15 => (next_root_midi - 2).max(33),
                    6 | 10 if self.rng.chance(0.4) => cur_root_midi + 12,
                    _ => cur_root_midi,
                };
                let accent = if self.step_in_bar % 4 == 0 { 1.0 } else { 0.78 };
                self.trigger(2, 10, note, (0.64 + 0.18 * int) * accent * swell, sixteenth * 2 - 96, 0.0, false, router);
            }
        }

        // 3. Rock Drums (slot 3, MIDI ch 9)
        if int >= 0.28 && self.section != Section::Breakdown {
            let is_fill_bar = int >= 0.66 && (self.section_bar % 4 == 3);

            // Crash cymbal on bar 0 of each section.
            if self.step_in_bar == 0 && self.section_bar == 0 {
                router.drum_hit(49, 0.68 + 0.20 * int);
            }

            if is_fill_bar && self.step_in_bar >= 12 {
                // Tasteful 4-step rock tom/snare fill leading back to beat 1 crash.
                let (drum_note, vel) = match self.step_in_bar {
                    12 => (38, 0.72),
                    13 => (48, 0.68),
                    14 => (45, 0.72),
                    _ => (43, 0.78),
                };
                router.drum_hit(drum_note, vel * swell);
            } else {
                let kick_hit = if int < 0.66 {
                    matches!(self.step_in_bar, 0 | 6 | 10)
                } else {
                    matches!(self.step_in_bar, 0 | 3 | 6 | 10)
                };
                if kick_hit {
                    router.drum_hit(36, (0.66 + 0.22 * int) * swell);
                }

                if matches!(self.step_in_bar, 4 | 12) {
                    router.drum_hit(38, (0.68 + 0.22 * int) * swell);
                } else if int >= 0.55 && matches!(self.step_in_bar, 7 | 15) && self.rng.chance(0.25) {
                    router.drum_hit(38, 0.34 * swell);
                }

                if self.step_in_bar % 2 == 0 {
                    let hat_note = if int >= 0.68 {
                        if matches!(self.section, Section::BridgeB | Section::VariationA) { 51 } else { 46 }
                    } else {
                        42
                    };
                    let accent = if self.step_in_bar % 4 == 0 { 0.58 } else { 0.42 };
                    router.drum_hit(hat_note, (accent + 0.16 * int) * swell);
                }
            }
        }

        // 4. Pentatonic Lead Guitar (slot 1, MIDI ch 8) — call-and-response motifs, bends & dyads.
        let lead_active = matches!(self.section, Section::MainA | Section::VariationA | Section::BridgeB);
        let bar_in_cycle = self.section_bar % 4;
        if self.step_in_bar == 0 && bar_in_cycle == 1 {
            self.lead_answer_active = int >= 0.55 && self.rng.chance(0.65);
        }
        if lead_active {
            let (phrase, extra_lift): (&[(usize, i32, usize, bool)], i32) = match bar_in_cycle {
                0 => (LEAD_PHRASES[self.lead_phrase_idx % 4], 0),
                1 if self.lead_answer_active => (LEAD_PHRASES[4], 0),
                1 => (&[], 0),
                2 => (
                    LEAD_PHRASES[self.lead_phrase_idx % 4],
                    if self.section == Section::BridgeB { 2 } else { 1 },
                ),
                _ => (LEAD_RESOLVE_PHRASE, 0),
            };
            if let Some(&(_, deg_off, dur_sixteenths, is_accent)) =
                phrase.iter().find(|&&(step, _, _, _)| step == self.step_in_bar)
            {
                self.release_slot(1, router);
                let deg = (self.lead_anchor_deg + extra_lift + deg_off).clamp(0, 7);
                let approx_midi = self.pentatonic_midi(deg, 3).clamp(55, 74);
                let main_midi = if is_accent || (bar_in_cycle == 3 && self.step_in_bar >= 2) {
                    self.nearest_chord_midi(approx_midi)
                } else {
                    approx_midi
                };
                let base_vel = ((0.46 + 0.22 * int) * swell * if is_accent { 1.08 } else { 0.86 }).min(0.86);
                let dur_samples = (sixteenth * dur_sixteenths).saturating_sub(96);
                let high_drive = int >= 0.35;

                let mut second_note: Option<(i32, f32)> = None;
                let mut bend_start = 0.0f32;
                let mut bend_dur = 0usize;
                let mut vib_depth = if dur_sixteenths >= 4 { 0.55 } else { 0.15 };

                if int < 0.35 {
                    if is_accent && dur_sixteenths >= 4 {
                        second_note = Some(((main_midi + 12).min(81), base_vel * 0.58));
                        if dur_sixteenths >= 6 {
                            bend_start = -1.0;
                            bend_dur = 4800;
                        }
                    }
                } else if int < 0.68 {
                    if is_accent && dur_sixteenths >= 4 {
                        if self.rng.chance(0.55) {
                            bend_start = if self.rng.chance(0.5) { -1.0 } else { -2.0 };
                            bend_dur = 4500;
                            vib_depth = 0.72;
                        } else {
                            let dyad = if self.rng.chance(0.5) { main_midi - 5 } else { main_midi + 7 };
                            second_note = Some((dyad.clamp(50, 79), base_vel * 0.74));
                        }
                    }
                } else if is_accent {
                    if dur_sixteenths >= 4 && self.rng.chance(0.50) {
                        bend_start = -2.0;
                        bend_dur = 4200;
                        vib_depth = 0.85;
                    } else {
                        let dyad = match self.rng.range_usize(0, 3) {
                            0 => main_midi - 5,
                            1 => main_midi + 7,
                            _ => (main_midi + 12).min(81),
                        };
                        let dyad_vel = if dyad > main_midi + 8 { base_vel * 0.68 } else { base_vel * 0.76 };
                        second_note = Some((dyad.clamp(50, 81), dyad_vel));
                    }
                }

                self.lead_bend_start = bend_start;
                self.lead_bend_dur = bend_dur;
                self.lead_age = 0;
                self.lead_vib_depth = vib_depth;
                self.lead_vib_phase = 0.0;
                self.lead_ringing = true;
                router.set_lead_expression(bend_start, 0.0);

                self.trigger(1, 8, main_midi, base_vel, dur_samples, 0.28, high_drive, router);
                if let Some((harm_midi, harm_vel)) = second_note
                    && harm_midi != main_midi
                {
                    self.trigger(1, 8, harm_midi, harm_vel, dur_samples, 0.28, high_drive, router);
                }
            }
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
                self.lead_phrase_idx = self.rng.range_usize(0, 4);
                self.lead_anchor_deg = self.rng.range_usize(1, 5) as i32;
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
        (4, Scale::NaturalMinor), // E minor
        (9, Scale::NaturalMinor), // A minor
        (2, Scale::Dorian),       // D Dorian
        (7, Scale::Major),        // G major
        (2, Scale::Major),        // D major
        (0, Scale::Major),        // C major
    ];
    let &(root, scale) = rng.pick(&KEYS);
    Key::new(root, scale)
}

fn pick_prog(scale: Scale, rng: &mut Rng) -> &'static [RockBar] {
    match scale {
        Scale::Major | Scale::Lydian => *rng.pick(MAJOR_ROCK_PROGS),
        Scale::NaturalMinor | Scale::Dorian => *rng.pick(MINOR_ROCK_PROGS),
    }
}
