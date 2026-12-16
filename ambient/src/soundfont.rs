//! Pure-Rust SoundFont (.sf2) playback wrapper and fast preset autodetection.

use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use rustysynth::{SoundFont, Synthesizer, SynthesizerSettings};

use crate::{Instrument, SAMPLE_RATE};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresetEntry {
    pub name: String,
    pub bank: i32,
    pub patch: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoundFontCatalog {
    pub presets: Vec<PresetEntry>,
    pub is_gm: bool,
    /// Best matched preset indexed by `Instrument as usize`.
    pub matched: [Option<PresetEntry>; Instrument::COUNT],
}

impl SoundFontCatalog {
    pub fn matched_for(&self, inst: Instrument) -> Option<&PresetEntry> {
        self.matched[inst as usize].as_ref()
    }

    /// Returns `(raw_bank, patch)` for the best auto-matched preset (or sensible fallback).
    pub fn default_preset_for(&self, inst: Instrument) -> (i32, i32) {
        if let Some(p) = self.matched[inst as usize].as_ref() {
            return (p.bank, p.patch);
        }
        if matches!(inst, Instrument::JazzDrums | Instrument::RockDrums) {
            self.presets
                .iter()
                .find(|p| p.bank == 128)
                .map(|p| (p.bank, p.patch))
                .unwrap_or((128, 0))
        } else {
            self.presets
                .iter()
                .find(|p| p.bank != 128)
                .or_else(|| self.presets.first())
                .map(|p| (p.bank, p.patch))
                .unwrap_or((0, 0))
        }
    }

    /// Returns the selectable presets for `inst` (percussion bank 128 for drums, melodic otherwise).
    pub fn presets_for(&self, inst: Instrument) -> Vec<&PresetEntry> {
        let is_drum = matches!(inst, Instrument::JazzDrums | Instrument::RockDrums);
        let filtered: Vec<&PresetEntry> = self
            .presets
            .iter()
            .filter(|p| if is_drum { p.bank == 128 } else { p.bank != 128 })
            .collect();
        if filtered.is_empty() {
            self.presets.iter().collect()
        } else {
            filtered
        }
    }

    pub fn short_tag(&self) -> String {
        if self.is_gm {
            return "GM".into();
        }
        let mut names: Vec<&'static str> = Vec::new();
        for inst in Instrument::ALL {
            if self.matched_for(inst).is_some() {
                let lbl = inst.label();
                if !names.contains(&lbl) {
                    names.push(lbl);
                }
            }
        }
        if !names.is_empty() {
            names.join("/")
        } else if self.presets.len() == 1 {
            "1 preset".into()
        } else {
            format!("{} presets", self.presets.len())
        }
    }

    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if self.is_gm {
            parts.push(format!("GM bank · {} presets", self.presets.len()));
        } else if self.presets.len() == 1 {
            parts.push("Solo SoundFont · 1 preset".into());
        } else {
            parts.push(format!("Specialized bank · {} presets", self.presets.len()));
        }
        let mut seen = Vec::new();
        let mut inst_parts = Vec::new();
        for inst in Instrument::ALL {
            if let Some(p) = self.matched_for(inst) {
                let lbl = inst.label();
                if seen.contains(&lbl) {
                    continue;
                }
                seen.push(lbl);
                inst_parts.push(format!("{lbl}: {}", p.name));
            }
        }
        if inst_parts.is_empty() {
            if let Some(first) = self.presets.first() {
                parts.push(format!("First preset: {}", first.name));
            }
        } else {
            parts.push(inst_parts.join(" · "));
        }
        parts.join("\n")
    }
}

/// Reads only the RIFF `sfbk`/`pdta`/`phdr` preset headers (skips all audio sample data).
pub fn inspect_soundfont_file(path: &Path) -> Result<SoundFontCatalog> {
    let file = File::open(path).with_context(|| format!("opening SoundFont {}", path.display()))?;
    let file_len = file.metadata().map(|m| m.len()).unwrap_or(u64::MAX);
    let mut r = BufReader::new(file);

    let mut header = [0u8; 12];
    r.read_exact(&mut header).with_context(|| format!("reading RIFF header of {}", path.display()))?;
    if &header[0..4] != b"RIFF" || &header[8..12] != b"sfbk" {
        bail!("{} is not a valid SF2 RIFF sfbk file", path.display());
    }
    let riff_end = (8u64 + u32::from_le_bytes(header[4..8].try_into().unwrap()) as u64).min(file_len);

    let mut presets: Option<Vec<PresetEntry>> = None;
    let mut pos = 12u64;
    while pos + 8 <= riff_end {
        let mut ch = [0u8; 8];
        if r.read_exact(&mut ch).is_err() {
            break;
        }
        let id = &ch[0..4];
        let size = u32::from_le_bytes(ch[4..8].try_into().unwrap()) as u64;
        let data_start = pos + 8;
        let padded = size + (size & 1);
        let next = (data_start + padded).min(riff_end);

        if id == b"LIST" && size >= 4 {
            let mut list_type = [0u8; 4];
            r.read_exact(&mut list_type)?;
            if &list_type == b"pdta" {
                presets = Some(read_pdta_phdr(&mut r, data_start + 4, data_start + size)?);
                break;
            }
        }
        pos = next;
        r.seek(SeekFrom::Start(pos))?;
    }

    let presets = presets.ok_or_else(|| anyhow::anyhow!("{} is missing pdta/phdr preset headers", path.display()))?;
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    Ok(classify_presets(presets, &stem))
}

fn read_pdta_phdr<R: Read + Seek>(r: &mut R, mut pos: u64, end: u64) -> Result<Vec<PresetEntry>> {
    while pos + 8 <= end {
        let mut ch = [0u8; 8];
        r.read_exact(&mut ch)?;
        let id = &ch[0..4];
        let size = u32::from_le_bytes(ch[4..8].try_into().unwrap()) as u64;
        let data_start = pos + 8;
        let padded = size + (size & 1);
        if id == b"phdr" {
            if size < 38 || size % 38 != 0 {
                bail!("invalid SF2 phdr chunk size {size}");
            }
            let count = (size / 38) as usize;
            let mut out = Vec::with_capacity(count);
            let mut rec = [0u8; 38];
            for _ in 0..count {
                r.read_exact(&mut rec)?;
                let end_name = rec[0..20].iter().position(|&b| b == 0).unwrap_or(20);
                let name = String::from_utf8_lossy(&rec[0..end_name]).trim().to_string();
                let patch = u16::from_le_bytes([rec[20], rec[21]]) as i32;
                let bank = u16::from_le_bytes([rec[22], rec[23]]) as i32;
                out.push(PresetEntry { name, bank, patch });
            }
            // Drop trailing EOP sentinel record.
            if out.last().is_some_and(|p| p.name.eq_ignore_ascii_case("EOP") || out.len() > 1) {
                out.pop();
            }
            return Ok(out);
        }
        pos = (data_start + padded).min(end);
        r.seek(SeekFrom::Start(pos))?;
    }
    bail!("missing phdr subchunk in SF2")
}

pub fn catalog_from_soundfont(sf: &SoundFont, file_stem: &str) -> SoundFontCatalog {
    let presets = sf
        .get_presets()
        .iter()
        .map(|p| PresetEntry {
            name: p.get_name().trim().to_string(),
            bank: p.get_bank_number(),
            patch: p.get_patch_number(),
        })
        .collect();
    classify_presets(presets, file_stem)
}

fn keyword_score(name_lower: &str, inst: Instrument) -> i32 {
    let has = |terms: &[&str]| terms.iter().any(|t| name_lower.contains(t));
    if !matches!(inst, Instrument::JazzDrums | Instrument::RockDrums)
        && has(&["drum", "percussion", "kit", "sfx", "sound effect"])
    {
        return -100;
    }
    match inst {
        Instrument::Piano | Instrument::JazzPiano => {
            if has(&["organ", "accord", "guitar", "brass", "flute", "bass", "harp", "cello", "violin", "string", "vibe", "marimba"]) {
                return -20;
            }
            if has(&[
                "grand", "steinway", "yamaha", "kawai", "bosendorfer", "fazioli", "salamander",
                "upright", "piano", "concert d", "clavinova", "rhodes", "epiano", "wurlitzer",
                "harpsichord",
            ]) {
                let mut score = 100;
                if has(&["grand", "acoustic", "concert"]) {
                    score += 20;
                }
                if inst == Instrument::Piano && has(&["bright", "honky", "electric", "epiano", "rhodes"]) {
                    score -= 10;
                }
                score
            } else {
                0
            }
        }
        Instrument::Strings => {
            if has(&["pizz"]) {
                return 0;
            }
            if has(&["string", "ensemble", "orchestra", "chamber", "symphon", "violin", "viola", "legato"]) {
                let mut score = 100;
                if has(&["ensemble", "chamber", "slow", "warm", "strings"]) {
                    score += 20;
                }
                if has(&["cello"]) && !has(&["ensemble", "strings", "section", "orchestra"]) {
                    score -= 30;
                }
                score
            } else {
                0
            }
        }
        Instrument::Cello => {
            if has(&["cello", "violoncello", "contrabass", "double bass"]) {
                let mut score = 100;
                if has(&["cello", "violoncello"]) {
                    score += 25;
                }
                score
            } else {
                0
            }
        }
        Instrument::Harp => {
            if has(&["harp", "pizzicato", "pizz", "celesta", "lute", "koto"]) {
                let mut score = 100;
                if has(&["harp"]) {
                    score += 20;
                }
                score
            } else {
                0
            }
        }
        Instrument::UprightBass => {
            if has(&["synth bass", "sub", "slap", "acid", "piano"]) {
                return -20;
            }
            if has(&["upright bass", "acoustic bass", "double bass", "contrabass", "jazz bass", "wood bass", "bass"]) {
                let mut score = 100;
                if has(&["upright", "acoustic", "double", "contrabass", "wood"]) {
                    score += 25;
                }
                score
            } else {
                0
            }
        }
        Instrument::Vibraphone => {
            if has(&["vibe", "vibraphone", "marimba", "glockenspiel", "rhodes", "muted trumpet", "flugelhorn", "saxophone", "sax"]) {
                let mut score = 100;
                if has(&["vibe", "vibraphone"]) {
                    score += 25;
                }
                score
            } else {
                0
            }
        }
        Instrument::JazzDrums => {
            if has(&["brush", "jazz kit", "jazz drum", "standard kit", "drum kit", "drums", "percussion"]) {
                let mut score = 100;
                if has(&["brush"]) {
                    score += 30;
                } else if has(&["jazz"]) {
                    score += 20;
                }
                score
            } else {
                0
            }
        }
        Instrument::RockGuitar => {
            if has(&["bass"]) {
                return -20;
            }
            if has(&["clean guitar", "electric guitar", "strat", "tele", "jazz guitar", "acoustic guitar", "guitar"]) {
                let mut score = 100;
                if has(&["clean", "strat", "tele", "acoustic"]) {
                    score += 20;
                }
                if has(&["overdrive", "distortion", "dist", "metal", "lead"]) {
                    score -= 15;
                }
                score
            } else {
                0
            }
        }
        Instrument::RockLead => {
            if has(&["bass"]) {
                return -20;
            }
            if has(&["overdrive", "distortion", "dist guitar", "lead guitar", "les paul", "crunch", "rock guitar", "guitar"]) {
                let mut score = 100;
                if has(&["overdrive", "distortion", "lead", "crunch", "rock"]) {
                    score += 25;
                }
                score
            } else {
                0
            }
        }
        Instrument::RockBass => {
            if has(&["piano", "synth", "sub", "double", "contrabass", "upright"]) {
                return -20;
            }
            if has(&["electric bass", "finger bass", "pick bass", "precision bass", "p-bass", "j-bass", "fender bass", "rock bass", "bass"]) {
                let mut score = 100;
                if has(&["electric", "finger", "pick", "precision", "fender", "rock"]) {
                    score += 25;
                }
                score
            } else {
                0
            }
        }
        Instrument::RockDrums => {
            if has(&["standard kit", "room kit", "power kit", "rock kit", "rock drum", "acoustic drum", "drum kit", "drums", "percussion"]) {
                let mut score = 100;
                if has(&["rock", "power", "room", "standard"]) {
                    score += 25;
                }
                if has(&["brush"]) {
                    score -= 15;
                }
                score
            } else {
                0
            }
        }
    }
}

pub fn classify_presets(presets: Vec<PresetEntry>, file_stem: &str) -> SoundFontCatalog {
    let melodic: Vec<&PresetEntry> = presets.iter().filter(|p| p.bank != 128).collect();
    let drums: Vec<&PresetEntry> = presets.iter().filter(|p| p.bank == 128).collect();
    let has_piano_patch = melodic.iter().any(|p| (0..=7).contains(&p.patch));
    let has_strings_patch = melodic.iter().any(|p| (40..=51).contains(&p.patch));
    let is_gm = melodic.len() >= 48 && has_piano_patch && has_strings_patch;

    let find_gm = |primary: i32, fallbacks: &[i32]| -> Option<PresetEntry> {
        if let Some(p) = melodic.iter().find(|p| p.bank == 0 && p.patch == primary) {
            return Some((*p).clone());
        }
        for &fb in fallbacks {
            if let Some(p) = melodic.iter().find(|p| p.bank == 0 && p.patch == fb) {
                return Some((*p).clone());
            }
        }
        if let Some(p) = melodic.iter().find(|p| p.patch == primary) {
            return Some((*p).clone());
        }
        for &fb in fallbacks {
            if let Some(p) = melodic.iter().find(|p| p.patch == fb) {
                return Some((*p).clone());
            }
        }
        None
    };

    let find_gm_drums = |preferred: &[i32]| -> Option<PresetEntry> {
        for &patch in preferred {
            if let Some(p) = drums.iter().find(|p| p.patch == patch) {
                return Some((*p).clone());
            }
        }
        drums.first().map(|p| (*p).clone())
    };

    let mut matched: [Option<PresetEntry>; Instrument::COUNT] = std::array::from_fn(|_| None);
    if is_gm {
        matched[Instrument::Piano as usize] = find_gm(0, &[1, 2, 3]);
        matched[Instrument::Strings as usize] = find_gm(48, &[49, 50, 51]);
        matched[Instrument::Cello as usize] = find_gm(42, &[43, 48]);
        matched[Instrument::Harp as usize] = find_gm(46, &[45, 8]);
        matched[Instrument::JazzPiano as usize] = find_gm(0, &[4, 1, 2, 5]);
        matched[Instrument::UprightBass as usize] = find_gm(32, &[33, 34, 43]);
        matched[Instrument::Vibraphone as usize] = find_gm(11, &[4, 5, 12, 59]);
        matched[Instrument::JazzDrums as usize] = find_gm_drums(&[40, 32, 0]);
        matched[Instrument::RockGuitar as usize] = find_gm(27, &[26, 25, 28, 29]);
        matched[Instrument::RockLead as usize] = find_gm(29, &[30, 27, 26]);
        matched[Instrument::RockBass as usize] = find_gm(33, &[34, 32, 35]);
        matched[Instrument::RockDrums as usize] = find_gm_drums(&[0, 8, 16, 24]);
    } else {
        for inst in Instrument::ALL {
            let is_drums = matches!(inst, Instrument::JazzDrums | Instrument::RockDrums);
            let pool: &[&PresetEntry] = if is_drums && !drums.is_empty() {
                &drums
            } else {
                &melodic
            };
            let mut best: Option<(i32, &PresetEntry)> = None;
            for &p in pool {
                let name_l = p.name.to_ascii_lowercase();
                let mut score = keyword_score(&name_l, inst);
                let patch_match = match inst {
                    Instrument::Piano | Instrument::JazzPiano => p.patch == 0 && presets.len() > 1 && score > 0,
                    Instrument::Strings => (48..=51).contains(&p.patch),
                    Instrument::Cello => (42..=43).contains(&p.patch),
                    Instrument::Harp => (45..=46).contains(&p.patch),
                    Instrument::UprightBass => (32..=34).contains(&p.patch),
                    Instrument::Vibraphone => (11..=12).contains(&p.patch),
                    Instrument::RockGuitar => (25..=28).contains(&p.patch),
                    Instrument::RockLead => (29..=30).contains(&p.patch),
                    Instrument::RockBass => (33..=35).contains(&p.patch),
                    Instrument::JazzDrums | Instrument::RockDrums => p.bank == 128,
                };
                if patch_match {
                    score += 60;
                }
                if score > 0 && best.is_none_or(|(b, _)| score > b) {
                    best = Some((score, p));
                }
            }
            if let Some((_, p)) = best {
                matched[inst as usize] = Some(p.clone());
            }
        }
        // Fallback for single/few-preset banks whose preset name is generic (e.g. "Default").
        if matched.iter().all(|m| m.is_none()) && melodic.len() <= 4 && let Some(first) = melodic.first() {
            let stem_l = file_stem.to_ascii_lowercase();
            for inst in Instrument::ALL {
                if keyword_score(&stem_l, inst) > 0 {
                    matched[inst as usize] = Some((*first).clone());
                }
            }
        }
    }

    SoundFontCatalog { presets, is_gm, matched }
}

/// Loads an `.sf2` SoundFont file into memory off the audio thread.
pub fn load_soundfont(path: &Path) -> Result<Arc<SoundFont>> {
    let file = File::open(path).with_context(|| format!("opening SoundFont {}", path.display()))?;
    let mut reader = BufReader::new(file);
    let sf = SoundFont::new(&mut reader).map_err(|e| anyhow::anyhow!("reading SoundFont {}: {e}", path.display()))?;
    Ok(Arc::new(sf))
}

pub fn preset_count(sf: &SoundFont) -> usize {
    sf.get_presets().len()
}

fn channel_vol(inst: Instrument) -> i32 {
    match inst {
        Instrument::Piano => 112,
        Instrument::Strings => 78,
        Instrument::Cello => 88,
        Instrument::Harp => 82,
        Instrument::JazzPiano => 108,
        Instrument::UprightBass => 102,
        Instrument::Vibraphone => 76,
        Instrument::JazzDrums => 74,
        Instrument::RockGuitar => 96,
        Instrument::RockLead => 82,
        Instrument::RockBass => 106,
        Instrument::RockDrums => 92,
    }
}

pub struct SoundFontEngine {
    sf: Arc<SoundFont>,
    synth: Synthesizer,
    applied_channel: [Option<(i32, i32, i32)>; 16],
}

impl SoundFontEngine {
    pub fn new(sf: Arc<SoundFont>, file_stem: &str) -> Result<Self> {
        let mut settings = SynthesizerSettings::new(SAMPLE_RATE as i32);
        // Let MasterFx provide a cohesive warm hall reverb without double-reverb mud.
        settings.enable_reverb_and_chorus = false;
        let synth = Synthesizer::new(&sf, &settings)
            .map_err(|e| anyhow::anyhow!("initializing SoundFont synthesizer: {e}"))?;

        let cat = catalog_from_soundfont(&sf, file_stem);
        let mut engine = SoundFontEngine {
            sf,
            synth,
            applied_channel: [None; 16],
        };

        for inst in Instrument::ALL {
            if inst == Instrument::RockDrums {
                continue; // Channel 9 is configured dynamically for JazzDrums vs RockDrums.
            }
            let (raw_bank, patch) = cat.default_preset_for(inst);
            engine.ensure_instrument_preset(inst, raw_bank, patch);
        }

        Ok(engine)
    }

    /// Applies `(raw_bank, patch)` and default channel volume for `inst` if it differs from the last applied state.
    pub fn ensure_instrument_preset(&mut self, inst: Instrument, raw_bank: i32, patch: i32) {
        let ch = inst.midi_channel() as usize;
        let bank_msg = if matches!(inst, Instrument::JazzDrums | Instrument::RockDrums) {
            (raw_bank - 128).clamp(0, 127)
        } else {
            raw_bank.clamp(0, 127)
        };
        let patch = patch.clamp(0, 127);
        let vol = channel_vol(inst);
        let state = (bank_msg, patch, vol);
        if self.applied_channel[ch] == Some(state) {
            return;
        }
        self.applied_channel[ch] = Some(state);
        let ch_i32 = ch as i32;
        self.synth.process_midi_message(ch_i32, 0xB0, 0x00, bank_msg);
        self.synth.process_midi_message(ch_i32, 0xC0, patch, 0);
        self.synth.process_midi_message(ch_i32, 0xB0, 7, vol);
        match inst {
            Instrument::RockGuitar => self.set_pan(ch as u8, -0.28),
            Instrument::RockLead => self.set_pan(ch as u8, 0.28),
            _ => {}
        }
        self.set_pitch_bend(ch as u8, 0.0);
        self.set_modulation(ch as u8, 0.0);
    }

    /// Sets 14-bit MIDI pitch bend in semitones (assuming the standard ±2 semitone bend range).
    pub fn set_pitch_bend(&mut self, channel: u8, semitones: f32) {
        let norm = (semitones / 2.0).clamp(-1.0, 1.0);
        let raw = ((norm * 8191.0).round() as i32 + 8192).clamp(0, 16383);
        self.synth
            .process_midi_message(channel as i32, 0xE0, raw & 0x7F, (raw >> 7) & 0x7F);
    }

    /// Sets MIDI CC 1 modulation wheel (`0.0..=1.0`).
    pub fn set_modulation(&mut self, channel: u8, amount: f32) {
        let val = (amount.clamp(0.0, 1.0) * 127.0).round() as i32;
        self.synth.process_midi_message(channel as i32, 0xB0, 1, val);
    }

    /// Sets MIDI CC 10 stereo pan (`-1.0` left .. `1.0` right).
    pub fn set_pan(&mut self, channel: u8, pan: f32) {
        let val = ((pan.clamp(-1.0, 1.0) * 0.5 + 0.5) * 127.0).round().clamp(0.0, 127.0) as i32;
        self.synth.process_midi_message(channel as i32, 0xB0, 10, val);
    }

    pub fn shares_font(&self, other: &Arc<SoundFont>) -> bool {
        Arc::ptr_eq(&self.sf, other)
    }

    pub fn note_on(&mut self, channel: u8, midi: u8, velocity: f32) {
        let vel = (velocity * 127.0).round().clamp(1.0, 127.0) as i32;
        self.synth.note_on(channel as i32, midi as i32, vel);
    }

    pub fn note_off(&mut self, channel: u8, midi: u8) {
        self.synth.note_off(channel as i32, midi as i32);
    }

    pub fn all_notes_off(&mut self) {
        self.synth.note_off_all(false);
    }

    /// Renders `acc_l.len()` samples into `tmp_*` and accumulates them into `acc_*`.
    pub fn render_add_block(&mut self, acc_l: &mut [f32], acc_r: &mut [f32], tmp_l: &mut [f32], tmp_r: &mut [f32]) {
        self.synth.render(tmp_l, tmp_r);
        for ((al, ar), (&tl, &tr)) in acc_l.iter_mut().zip(acc_r.iter_mut()).zip(tmp_l.iter().zip(tmp_r.iter())) {
            *al += tl;
            *ar += tr;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_test_sf2(path: &Path, presets: &[(&str, u16, u16)]) {
        let mut phdr = Vec::new();
        for &(name, patch, bank) in presets {
            let mut rec = [0u8; 38];
            let b = name.as_bytes();
            let len = b.len().min(20);
            rec[..len].copy_from_slice(&b[..len]);
            rec[20..22].copy_from_slice(&patch.to_le_bytes());
            rec[22..24].copy_from_slice(&bank.to_le_bytes());
            phdr.extend_from_slice(&rec);
        }
        let mut eop = [0u8; 38];
        eop[..3].copy_from_slice(b"EOP");
        phdr.extend_from_slice(&eop);

        let info_sub = b"inam\x05\x00\x00\x00Test\x00\x00";
        let mut info_list = Vec::new();
        info_list.extend_from_slice(b"LIST");
        info_list.extend_from_slice(&(4 + info_sub.len() as u32).to_le_bytes());
        info_list.extend_from_slice(b"INFO");
        info_list.extend_from_slice(info_sub);

        let mut pdta_list = Vec::new();
        pdta_list.extend_from_slice(b"LIST");
        pdta_list.extend_from_slice(&(4 + 8 + phdr.len() as u32).to_le_bytes());
        pdta_list.extend_from_slice(b"pdta");
        pdta_list.extend_from_slice(b"phdr");
        pdta_list.extend_from_slice(&(phdr.len() as u32).to_le_bytes());
        pdta_list.extend_from_slice(&phdr);

        let total_size = 4 + info_list.len() + pdta_list.len();
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(total_size as u32).to_le_bytes());
        out.extend_from_slice(b"sfbk");
        out.extend_from_slice(&info_list);
        out.extend_from_slice(&pdta_list);
        std::fs::write(path, out).unwrap();
    }

    #[test]
    fn inspect_detects_gm_vs_solo_piano_and_orchestral_banks() {
        let dir = std::env::temp_dir().join(format!("localbeat-sf-cat-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        // 1. Solo piano bank
        let solo_path = dir.join("SalamanderGrand.sf2");
        write_test_sf2(&solo_path, &[("Yamaha C5 Grand", 0, 0)]);
        let solo = inspect_soundfont_file(&solo_path).unwrap();
        assert!(!solo.is_gm);
        assert_eq!(solo.short_tag(), "Piano");
        assert!(solo.matched_for(Instrument::Piano).is_some());
        assert!(solo.matched_for(Instrument::JazzPiano).is_some());
        assert!(solo.matched_for(Instrument::Strings).is_none());
        assert!(solo.matched_for(Instrument::UprightBass).is_none());

        // 2. Specialized orchestral + jazz bank
        let orch_path = dir.join("ChamberAndJazz.sf2");
        write_test_sf2(&orch_path, &[
            ("Chamber Strings", 0, 0),
            ("Solo Cello", 1, 0),
            ("Concert Harp", 2, 0),
            ("Upright Wood Bass", 3, 0),
            ("Warm Vibraphone", 4, 0),
            ("Brush Kit", 40, 128),
        ]);
        let orch = inspect_soundfont_file(&orch_path).unwrap();
        assert!(!orch.is_gm);
        assert!(orch.matched_for(Instrument::Piano).is_none());
        assert_eq!(orch.matched_for(Instrument::Strings).unwrap().name, "Chamber Strings");
        assert_eq!(orch.matched_for(Instrument::Cello).unwrap().name, "Solo Cello");
        assert_eq!(orch.matched_for(Instrument::Harp).unwrap().name, "Concert Harp");
        assert_eq!(orch.matched_for(Instrument::UprightBass).unwrap().name, "Upright Wood Bass");
        assert_eq!(orch.matched_for(Instrument::Vibraphone).unwrap().name, "Warm Vibraphone");
        assert_eq!(orch.matched_for(Instrument::JazzDrums).unwrap().name, "Brush Kit");

        // 3. Full GM bank with brush & standard kits
        let mut gm_list = Vec::new();
        for p in 0..64u16 {
            let name = match p {
                0 => "Grand Piano",
                11 => "Vibraphone",
                27 => "Clean Guitar",
                29 => "Overdriven Guitar",
                32 => "Acoustic Bass",
                33 => "Finger Electric Bass",
                42 => "Cello",
                46 => "Orchestral Harp",
                48 => "String Ensemble 1",
                _ => "Patch",
            };
            gm_list.push((name, p, 0u16));
        }
        gm_list.push(("Standard Kit", 0, 128));
        gm_list.push(("Brush Kit", 40, 128));
        let gm_path = dir.join("GeneralBank.sf2");
        write_test_sf2(&gm_path, &gm_list);
        let gm = inspect_soundfont_file(&gm_path).unwrap();
        assert!(gm.is_gm);
        assert_eq!(gm.short_tag(), "GM");
        assert_eq!(gm.matched_for(Instrument::UprightBass).unwrap().patch, 32);
        assert_eq!(gm.matched_for(Instrument::Vibraphone).unwrap().patch, 11);
        assert_eq!(gm.matched_for(Instrument::JazzDrums).unwrap().patch, 40);
        assert_eq!(gm.matched_for(Instrument::RockGuitar).unwrap().patch, 27);
        assert_eq!(gm.matched_for(Instrument::RockLead).unwrap().patch, 29);
        assert_eq!(gm.matched_for(Instrument::RockBass).unwrap().patch, 33);
        assert_eq!(gm.matched_for(Instrument::RockDrums).unwrap().patch, 0);

        // 4. Generic preset name with filename hint
        let hint_path = dir.join("UprightPianoKW.sf2");
        write_test_sf2(&hint_path, &[("Default", 0, 0)]);
        let hinted = inspect_soundfont_file(&hint_path).unwrap();
        assert_eq!(hinted.short_tag(), "Piano");

        // 5. Specialized Rock guitar/bass bank
        let rock_path = dir.join("IndieRockPack.sf2");
        write_test_sf2(&rock_path, &[
            ("Clean Telecaster", 0, 0),
            ("Overdrive Guitar", 1, 0),
            ("Precision Bass", 2, 0),
            ("Room Drum Kit", 8, 128),
        ]);
        let rock = inspect_soundfont_file(&rock_path).unwrap();
        assert_eq!(rock.matched_for(Instrument::RockGuitar).unwrap().name, "Clean Telecaster");
        assert_eq!(rock.matched_for(Instrument::RockLead).unwrap().name, "Overdrive Guitar");
        assert_eq!(rock.matched_for(Instrument::RockBass).unwrap().name, "Precision Bass");
        assert_eq!(rock.matched_for(Instrument::RockDrums).unwrap().name, "Room Drum Kit");
        assert!(rock.matched_for(Instrument::Piano).is_none());

        std::fs::remove_dir_all(&dir).ok();
    }
}
