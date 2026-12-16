//! Pure-Rust continuous vocal-free background music generator (`localbeat-ambient`).
//!
//! No OS or UI dependencies: renders 48 kHz interleaved stereo `f32` audio for
//! LocalBeat Studio (`localbeat-player::LiveSource`) and future Android integration.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use rustysynth::SoundFont;
use serde::{Deserialize, Serialize};

use crate::classical::{ChannelTarget, ClassicalComposer, ClassicalRouter};
use crate::electronic::ElectronicComposer;
use crate::fx::MasterFx;
use crate::jazz::{JazzComposer, JazzRouter};
use crate::rock::{RockComposer, RockRouter};
use crate::soundfont::{SoundFontEngine, catalog_from_soundfont};
use crate::synth::{DrumSynth, DspSynth};
use crate::theory::{Rng, intensity_label};

pub use crate::soundfont::{PresetEntry, SoundFontCatalog, inspect_soundfont_file};

pub mod classical;
pub mod electronic;
pub mod fx;
pub mod jazz;
pub mod rock;
pub mod soundfont;
pub mod synth;
pub mod theory;

pub const SAMPLE_RATE: u32 = 48_000;
const BLOCK_FRAMES: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Genre {
    #[default]
    Classical,
    Jazz,
    Rock,
    Electronic,
}

impl Genre {
    pub const ALL: [Genre; 4] = [Genre::Classical, Genre::Jazz, Genre::Rock, Genre::Electronic];

    pub const fn label(self) -> &'static str {
        match self {
            Genre::Classical => "Classical",
            Genre::Jazz => "Jazz",
            Genre::Rock => "Rock",
            Genre::Electronic => "Electronic",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Genre::Classical => "Piano, strings & cello · Voice-led chamber to minimalist",
            Genre::Jazz => "Piano, upright bass, vibraphone & brushes · Swung standards to cool lounge",
            Genre::Rock => "Clean & overdriven guitar, bass & drums · Post-rock to driving grooves",
            Genre::Electronic => "Warm pads, arpeggios & groove · Pure DSP synthesis",
        }
    }

    pub const fn instruments(self) -> &'static [Instrument] {
        match self {
            Genre::Classical => &Instrument::CLASSICAL,
            Genre::Jazz => &Instrument::JAZZ,
            Genre::Rock => &Instrument::ROCK,
            Genre::Electronic => &[],
        }
    }

    pub fn intensity_hint(self, intensity: f32) -> &'static str {
        let int = intensity.clamp(0.0, 1.0);
        match self {
            Genre::Classical => {
                if int < 0.30 {
                    "Sparse solo piano & soft cello · Slow Adagio with open breathing space"
                } else if int < 0.68 {
                    "Flowing piano arpeggios, warm strings & lyrical melody · Moderato chamber feel"
                } else {
                    "Energetic minimalist ostinatos, harp accents & full string swells · Allegro"
                }
            }
            Genre::Jazz => {
                if int < 0.30 {
                    "Late-night solo piano, sparse upright bass & dreamy vibraphone · Slow ballad"
                } else if int < 0.68 {
                    "Swung cool jazz trio · Rootless comping, walking bass & brushed ride groove"
                } else {
                    "Upbeat swing quartet · Energetic walking bass, syncopated comping & active vibes"
                }
            }
            Genre::Rock => {
                if int < 0.30 {
                    "Atmospheric post-rock · Clean delayed guitar arpeggios & warm bass swells"
                } else if int < 0.66 {
                    "Classic & indie rock groove · Steady backbeat, driving 8th bass & melodic riffs"
                } else {
                    "Driving rock · Overdriven riffs, energetic drum fills & soaring pentatonic leads"
                }
            }
            Genre::Electronic => {
                if int < 0.30 {
                    "Beatless drifting analog pads, warm sub drone & spaced plucks"
                } else if int < 0.65 {
                    "Soft downtempo groove, gentle sidechain pads & delayed pluck arpeggios"
                } else {
                    "Driving melodic four-on-the-floor pulse, bright resonant sweeps & crisp hats"
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Instrument {
    Piano = 0,
    Strings = 1,
    Cello = 2,
    Harp = 3,
    JazzPiano = 4,
    UprightBass = 5,
    Vibraphone = 6,
    JazzDrums = 7,
    RockGuitar = 8,
    RockLead = 9,
    RockBass = 10,
    RockDrums = 11,
}

impl Instrument {
    pub const COUNT: usize = 12;

    pub const ALL: [Instrument; Self::COUNT] = [
        Instrument::Piano,
        Instrument::Strings,
        Instrument::Cello,
        Instrument::Harp,
        Instrument::JazzPiano,
        Instrument::UprightBass,
        Instrument::Vibraphone,
        Instrument::JazzDrums,
        Instrument::RockGuitar,
        Instrument::RockLead,
        Instrument::RockBass,
        Instrument::RockDrums,
    ];

    pub const CLASSICAL: [Instrument; 4] = [
        Instrument::Piano,
        Instrument::Strings,
        Instrument::Cello,
        Instrument::Harp,
    ];

    pub const JAZZ: [Instrument; 4] = [
        Instrument::JazzPiano,
        Instrument::UprightBass,
        Instrument::Vibraphone,
        Instrument::JazzDrums,
    ];

    pub const ROCK: [Instrument; 4] = [
        Instrument::RockGuitar,
        Instrument::RockLead,
        Instrument::RockBass,
        Instrument::RockDrums,
    ];

    pub const fn midi_channel(self) -> u8 {
        match self {
            Instrument::Piano => 0,
            Instrument::Strings => 1,
            Instrument::Cello => 2,
            Instrument::Harp => 3,
            Instrument::JazzPiano => 4,
            Instrument::UprightBass => 5,
            Instrument::Vibraphone => 6,
            Instrument::JazzDrums | Instrument::RockDrums => 9,
            Instrument::RockGuitar => 7,
            Instrument::RockLead => 8,
            Instrument::RockBass => 10,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Instrument::Piano | Instrument::JazzPiano => "Piano",
            Instrument::Strings => "Strings",
            Instrument::Cello => "Cello",
            Instrument::Harp => "Harp",
            Instrument::UprightBass => "Upright Bass",
            Instrument::Vibraphone => "Vibraphone",
            Instrument::JazzDrums => "Jazz Drums",
            Instrument::RockGuitar => "Rhythm Guitar",
            Instrument::RockLead => "Lead Guitar",
            Instrument::RockBass => "Electric Bass",
            Instrument::RockDrums => "Rock Drums",
        }
    }

    pub const fn key(self) -> &'static str {
        match self {
            Instrument::Piano => "piano",
            Instrument::Strings => "strings",
            Instrument::Cello => "cello",
            Instrument::Harp => "harp",
            Instrument::JazzPiano => "jazz_piano",
            Instrument::UprightBass => "upright_bass",
            Instrument::Vibraphone => "vibraphone",
            Instrument::JazzDrums => "jazz_drums",
            Instrument::RockGuitar => "rock_guitar",
            Instrument::RockLead => "rock_lead",
            Instrument::RockBass => "rock_bass",
            Instrument::RockDrums => "rock_drums",
        }
    }

    pub fn from_key(k: &str) -> Option<Self> {
        match k {
            "piano" => Some(Instrument::Piano),
            "strings" => Some(Instrument::Strings),
            "cello" => Some(Instrument::Cello),
            "harp" => Some(Instrument::Harp),
            "jazz_piano" => Some(Instrument::JazzPiano),
            "upright_bass" => Some(Instrument::UprightBass),
            "vibraphone" => Some(Instrument::Vibraphone),
            "jazz_drums" => Some(Instrument::JazzDrums),
            "rock_guitar" => Some(Instrument::RockGuitar),
            "rock_lead" => Some(Instrument::RockLead),
            "rock_bass" => Some(Instrument::RockBass),
            "rock_drums" => Some(Instrument::RockDrums),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum InstrumentRoute {
    #[default]
    Default,
    Builtin,
    SoundFont(String),
}

#[derive(Debug, Clone)]
pub struct AmbientStatus {
    pub genre: Genre,
    pub intensity: f32,
    pub intensity_label: &'static str,
    pub key_name: String,
    pub bpm: f32,
    pub section: &'static str,
    pub sound_engine: String,
    pub soundfont_loaded: Option<String>,
    pub using_soundfont: bool,
}

struct SharedState {
    genre_bits: AtomicU32,
    intensity_bits: AtomicU32,
    use_soundfont: AtomicBool,
    variation_seq: AtomicU64,
    loaded_fonts: Mutex<BTreeMap<String, (Arc<SoundFont>, SoundFontCatalog)>>,
    default_font: Mutex<Option<String>>,
    routes: Mutex<[InstrumentRoute; Instrument::COUNT]>,
    preset_overrides: Mutex<[Option<(i32, i32)>; Instrument::COUNT]>,
    telemetry: Mutex<Telemetry>,
}

#[derive(Clone)]
struct Telemetry {
    key_name: String,
    bpm: f32,
    section: &'static str,
    sound_engine: String,
}

impl Default for Telemetry {
    fn default() -> Self {
        Telemetry {
            key_name: "D minor".into(),
            bpm: 84.0,
            section: "Intro",
            sound_engine: "Built-in Synth".into(),
        }
    }
}

fn font_key(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "SoundFont".into())
}

fn summarize_active_fonts(names: &[&str]) -> String {
    match names.len() {
        0 => "Built-in Synth".into(),
        1 => names[0].into(),
        2 => format!("{} + {}", stem(names[0]), stem(names[1])),
        n => format!("{n} SoundFonts"),
    }
}

fn stem(name: &str) -> &str {
    name.strip_suffix(".sf2")
        .or_else(|| name.strip_suffix(".SF2"))
        .unwrap_or(name)
}

/// Thread-safe handle shared between the UI and the audio rendering engine.
#[derive(Clone)]
pub struct AmbientController {
    shared: Arc<SharedState>,
}

impl AmbientController {
    pub fn new(genre: Genre, intensity: f32) -> Self {
        AmbientController {
            shared: Arc::new(SharedState {
                genre_bits: AtomicU32::new(genre as u32),
                intensity_bits: AtomicU32::new(intensity.clamp(0.0, 1.0).to_bits()),
                use_soundfont: AtomicBool::new(true),
                variation_seq: AtomicU64::new(0),
                loaded_fonts: Mutex::new(BTreeMap::new()),
                default_font: Mutex::new(None),
                routes: Mutex::new(std::array::from_fn(|_| InstrumentRoute::Default)),
                preset_overrides: Mutex::new([None; Instrument::COUNT]),
                telemetry: Mutex::new(Telemetry::default()),
            }),
        }
    }

    pub fn genre(&self) -> Genre {
        match self.shared.genre_bits.load(Ordering::Relaxed) {
            1 => Genre::Jazz,
            2 => Genre::Rock,
            3 => Genre::Electronic,
            _ => Genre::Classical,
        }
    }

    pub fn set_genre(&self, genre: Genre) {
        self.shared.genre_bits.store(genre as u32, Ordering::Relaxed);
    }

    pub fn intensity(&self) -> f32 {
        f32::from_bits(self.shared.intensity_bits.load(Ordering::Relaxed))
    }

    pub fn set_intensity(&self, intensity: f32) {
        self.shared.intensity_bits.store(intensity.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    pub fn next_variation(&self) {
        self.shared.variation_seq.fetch_add(1, Ordering::Relaxed);
    }

    pub fn set_use_soundfont(&self, enabled: bool) {
        self.shared.use_soundfont.store(enabled, Ordering::Relaxed);
    }

    pub fn use_soundfont(&self) -> bool {
        self.shared.use_soundfont.load(Ordering::Relaxed)
    }

    /// Parses an `.sf2` on the caller's thread, caches it in `loaded_fonts`, and makes it the default.
    pub fn load_soundfont(&self, path: &Path) -> Result<String> {
        let sf = soundfont::load_soundfont(path)?;
        let key = font_key(path);
        let cat = catalog_from_soundfont(&sf, stem(&key));
        self.shared.loaded_fonts.lock().unwrap().insert(key.clone(), (sf, cat));
        *self.shared.default_font.lock().unwrap() = Some(key.clone());
        self.shared.use_soundfont.store(true, Ordering::Relaxed);
        Ok(key)
    }

    /// Parses an `.sf2` if not yet cached, without changing the default SoundFont.
    pub fn preload_soundfont(&self, path: &Path) -> Result<String> {
        let key = font_key(path);
        if self.shared.loaded_fonts.lock().unwrap().contains_key(&key) {
            return Ok(key);
        }
        let sf = soundfont::load_soundfont(path)?;
        let cat = catalog_from_soundfont(&sf, stem(&key));
        self.shared.loaded_fonts.lock().unwrap().insert(key.clone(), (sf, cat));
        Ok(key)
    }

    pub fn catalog(&self, key: &str) -> Option<SoundFontCatalog> {
        self.shared
            .loaded_fonts
            .lock()
            .unwrap()
            .get(key)
            .map(|(_, cat)| cat.clone())
    }

    pub fn set_default_soundfont(&self, key: Option<String>) {
        *self.shared.default_font.lock().unwrap() = key;
        self.shared.use_soundfont.store(true, Ordering::Relaxed);
    }

    pub fn set_instrument_route(&self, inst: Instrument, route: InstrumentRoute) {
        self.shared.routes.lock().unwrap()[inst as usize] = route;
    }

    pub fn instrument_route(&self, inst: Instrument) -> InstrumentRoute {
        self.shared.routes.lock().unwrap()[inst as usize].clone()
    }

    pub fn set_instrument_preset(&self, inst: Instrument, preset: Option<(i32, i32)>) {
        self.shared.preset_overrides.lock().unwrap()[inst as usize] = preset;
    }

    pub fn instrument_preset(&self, inst: Instrument) -> Option<(i32, i32)> {
        self.shared.preset_overrides.lock().unwrap()[inst as usize]
    }

    pub fn preset_count(&self, key: &str) -> Option<usize> {
        self.shared
            .loaded_fonts
            .lock()
            .unwrap()
            .get(key)
            .map(|(sf, _)| soundfont::preset_count(sf))
    }

    pub fn clear_soundfont(&self) {
        *self.shared.default_font.lock().unwrap() = None;
        *self.shared.routes.lock().unwrap() = std::array::from_fn(|_| InstrumentRoute::Default);
        *self.shared.preset_overrides.lock().unwrap() = [None; Instrument::COUNT];
    }

    pub fn unload_soundfont(&self, key: &str) {
        self.shared.loaded_fonts.lock().unwrap().remove(key);
        let mut default = self.shared.default_font.lock().unwrap();
        let was_default = default.as_deref() == Some(key);
        if was_default {
            *default = None;
        }
        drop(default);
        let mut routes = self.shared.routes.lock().unwrap();
        let mut presets = self.shared.preset_overrides.lock().unwrap();
        for inst in Instrument::ALL {
            let idx = inst as usize;
            if routes[idx] == InstrumentRoute::SoundFont(key.to_string()) {
                routes[idx] = InstrumentRoute::Default;
                presets[idx] = None;
            } else if was_default && routes[idx] == InstrumentRoute::Default {
                presets[idx] = None;
            }
        }
    }

    pub fn soundfont_name(&self) -> Option<String> {
        self.shared.default_font.lock().unwrap().clone()
    }

    /// Resolves the desired SoundFont key (or `None` for Built-in Synth) for each of the 4
    /// instrument slots of `genre`.
    fn resolved_channel_fonts_for(&self, genre: Genre) -> [Option<String>; 4] {
        let insts = genre.instruments();
        if insts.is_empty() || !self.use_soundfont() {
            return [None, None, None, None];
        }
        let default = self.shared.default_font.lock().unwrap().clone();
        let routes = self.shared.routes.lock().unwrap().clone();
        let fonts = self.shared.loaded_fonts.lock().unwrap();
        let gm_fallback = fonts
            .iter()
            .find(|(_, (_, cat))| cat.is_gm)
            .map(|(k, _)| k.clone());

        std::array::from_fn(|slot| {
            let inst = insts[slot];
            match &routes[inst as usize] {
                InstrumentRoute::Builtin => None,
                InstrumentRoute::SoundFont(k) if fonts.contains_key(k) => Some(k.clone()),
                InstrumentRoute::SoundFont(_) | InstrumentRoute::Default => {
                    let Some(dk) = default.as_ref().filter(|k| fonts.contains_key(*k)) else {
                        return None;
                    };
                    let (_, cat) = &fonts[dk];
                    if cat.is_gm || cat.matched_for(inst).is_some() {
                        Some(dk.clone())
                    } else {
                        gm_fallback.clone()
                    }
                }
            }
        })
    }

    pub fn status(&self) -> AmbientStatus {
        let genre = self.genre();
        let intensity = self.intensity();
        let sf_name = self.soundfont_name();
        let resolved = self.resolved_channel_fonts_for(genre);
        let mut active_names: Vec<&str> = Vec::new();
        for item in resolved.iter().flatten() {
            if !active_names.contains(&item.as_str()) {
                active_names.push(item.as_str());
            }
        }
        let using_sf = !genre.instruments().is_empty() && !active_names.is_empty();
        let t = self.shared.telemetry.lock().unwrap().clone();
        AmbientStatus {
            genre,
            intensity,
            intensity_label: intensity_label(intensity),
            key_name: t.key_name,
            bpm: t.bpm,
            section: t.section,
            sound_engine: if genre.instruments().is_empty() {
                "Built-in Synth".into()
            } else {
                summarize_active_fonts(&active_names)
            },
            soundfont_loaded: sf_name,
            using_soundfont: using_sf,
        }
    }

    pub fn engine(&self) -> AmbientEngine {
        AmbientEngine::new(self.clone())
    }

    /// Deterministic engine constructor for unit tests.
    pub fn engine_with_seed(&self, seed: u64) -> AmbientEngine {
        AmbientEngine::with_seed(self.clone(), seed)
    }
}

/// Validates an `.sf2` file and copies it into `<cache_dir>/soundfonts/`.
pub fn import_soundfont(src: &Path, cache_dir: &Path) -> Result<PathBuf> {
    let _ = soundfont::load_soundfont(src)?;
    let dir = cache_dir.join("soundfonts");
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let name = src.file_name().ok_or_else(|| anyhow::anyhow!("invalid SoundFont filename"))?;
    let dest = dir.join(name);
    let same = std::fs::canonicalize(src).ok().zip(std::fs::canonicalize(&dest).ok()).is_some_and(|(a, b)| a == b);
    if !same {
        let tmp = dir.join(format!("{}.part", name.to_string_lossy()));
        std::fs::copy(src, &tmp).with_context(|| format!("copying {} to {}", src.display(), tmp.display()))?;
        std::fs::rename(&tmp, &dest).with_context(|| format!("moving {} into {}", tmp.display(), dest.display()))?;
    }
    Ok(dest)
}

/// Scans `<cache_dir>/soundfonts/` for `.sf2` files (sorted by filename).
pub fn discover_soundfonts(cache_dir: &Path) -> Vec<PathBuf> {
    let dir = cache_dir.join("soundfonts");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut found: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|x| x.path()))
        .filter(|p| p.is_file() && p.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("sf2")))
        .collect();
    found.sort();
    found
}

/// Permanently deletes an `.sf2` file after verifying it resides in a managed `soundfonts/` folder.
pub fn remove_soundfont(path: &Path, allowed_roots: &[&Path]) -> Result<()> {
    let canon = std::fs::canonicalize(path)
        .with_context(|| format!("locating SoundFont {}", path.display()))?;
    if !canon.is_file()
        || !canon
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("sf2"))
    {
        anyhow::bail!("not a SoundFont (.sf2) file: {}", path.display());
    }
    let in_managed_dir = canon.parent().is_some_and(|parent| {
        allowed_roots.iter().any(|root| {
            std::fs::canonicalize(root.join("soundfonts"))
                .ok()
                .as_deref()
                == Some(parent)
        })
    });
    if !in_managed_dir {
        anyhow::bail!("refusing to remove file outside Studio's soundfonts folder");
    }
    std::fs::remove_file(&canon)
        .with_context(|| format!("removing SoundFont {}", canon.display()))?;
    Ok(())
}

/// Real-time audio renderer driven by `AmbientController`.
pub struct AmbientEngine {
    ctrl: AmbientController,
    rng: Rng,
    active_genre: Genre,
    smoothed_intensity: f32,
    last_variation: u64,
    fade_gain: f32,
    fade_out: bool,
    pending_reseed: bool,
    dsp: DspSynth,
    drums: DrumSynth,
    fx: MasterFx,
    classical: ClassicalComposer,
    jazz: JazzComposer,
    rock: RockComposer,
    electronic: ElectronicComposer,
    rack: Vec<(String, SoundFontEngine)>,
    targets: [ChannelTarget; 4],
    sf_acc_l: [f32; BLOCK_FRAMES],
    sf_acc_r: [f32; BLOCK_FRAMES],
    sf_tmp_l: [f32; BLOCK_FRAMES],
    sf_tmp_r: [f32; BLOCK_FRAMES],
    telemetry_frames: usize,
}

impl AmbientEngine {
    pub fn new(ctrl: AmbientController) -> Self {
        let seed = Rng::from_time().next_u64();
        Self::with_seed(ctrl, seed)
    }

    pub fn with_seed(ctrl: AmbientController, seed: u64) -> Self {
        let genre = ctrl.genre();
        let intensity = ctrl.intensity();
        let variation = ctrl.shared.variation_seq.load(Ordering::Relaxed);
        let mut engine = AmbientEngine {
            ctrl,
            rng: Rng::new(seed),
            active_genre: genre,
            smoothed_intensity: intensity,
            last_variation: variation,
            fade_gain: 0.0,
            fade_out: false,
            pending_reseed: false,
            dsp: DspSynth::new(48),
            drums: DrumSynth::new(),
            fx: MasterFx::new(),
            classical: ClassicalComposer::new(seed ^ 0xC1A5_51C4),
            jazz: JazzComposer::new(seed ^ 0x4A22_C001),
            rock: RockComposer::new(seed ^ 0x70C4_B001),
            electronic: ElectronicComposer::new(seed ^ 0xE1EC_7204),
            rack: Vec::new(),
            targets: [ChannelTarget::Dsp; 4],
            sf_acc_l: [0.0; BLOCK_FRAMES],
            sf_acc_r: [0.0; BLOCK_FRAMES],
            sf_tmp_l: [0.0; BLOCK_FRAMES],
            sf_tmp_r: [0.0; BLOCK_FRAMES],
            telemetry_frames: 0,
        };
        engine.sync_soundfonts();
        engine.publish_telemetry();
        engine
    }

    fn sync_soundfonts(&mut self) {
        let desired = self.ctrl.resolved_channel_fonts_for(self.active_genre);
        let fonts = self.ctrl.shared.loaded_fonts.lock().unwrap().clone();

        let needed: Vec<String> = desired
            .iter()
            .flatten()
            .fold(Vec::new(), |mut acc, k| {
                if !acc.contains(k) {
                    acc.push(k.clone());
                }
                acc
            });

        self.rack.retain(|(k, eng)| needed.contains(k) && fonts.get(k).is_some_and(|(sf, _)| eng.shares_font(sf)));

        for k in &needed {
            if !self.rack.iter().any(|(rk, _)| rk == k)
                && let Some((sf, _)) = fonts.get(k)
                && let Ok(eng) = SoundFontEngine::new(sf.clone(), stem(k))
            {
                self.rack.push((k.clone(), eng));
            }
        }
        let overrides = *self.ctrl.shared.preset_overrides.lock().unwrap();
        for (slot, &inst) in self.active_genre.instruments().iter().enumerate() {
            if let Some(k) = &desired[slot]
                && let Some((_, cat)) = fonts.get(k)
                && let Some((_, eng)) = self.rack.iter_mut().find(|(rk, _)| rk == k)
            {
                let (raw_bank, patch) =
                    overrides[inst as usize].unwrap_or_else(|| cat.default_preset_for(inst));
                eng.ensure_instrument_preset(inst, raw_bank, patch);
            }
        }

        let new_targets = std::array::from_fn(|i| match &desired[i] {
            Some(k) => self
                .rack
                .iter()
                .position(|(rk, _)| rk == k)
                .map_or(ChannelTarget::Dsp, ChannelTarget::Rack),
            None => ChannelTarget::Dsp,
        });

        if new_targets != self.targets {
            self.dsp.all_notes_off();
            for (_, eng) in &mut self.rack {
                eng.all_notes_off();
            }
            self.targets = new_targets;
        }
    }

    fn render_rack_block(&mut self, chunk: usize) {
        self.sf_acc_l[..chunk].fill(0.0);
        self.sf_acc_r[..chunk].fill(0.0);
        for (_, sf) in &mut self.rack {
            self.sf_tmp_l[..chunk].fill(0.0);
            self.sf_tmp_r[..chunk].fill(0.0);
            sf.render_add_block(
                &mut self.sf_acc_l[..chunk],
                &mut self.sf_acc_r[..chunk],
                &mut self.sf_tmp_l[..chunk],
                &mut self.sf_tmp_r[..chunk],
            );
        }
    }

    fn publish_telemetry(&self) {
        let (key_name, bpm, section) = match self.active_genre {
            Genre::Classical => (self.classical.key.display_name(), self.classical.bpm, self.classical.section.label()),
            Genre::Jazz => (self.jazz.key.display_name(), self.jazz.bpm, self.jazz.section.label()),
            Genre::Rock => (self.rock.key.display_name(), self.rock.bpm, self.rock.section.label()),
            Genre::Electronic => (self.electronic.key.display_name(), self.electronic.bpm, self.electronic.section.label()),
        };
        let sound_engine = if self.active_genre.instruments().is_empty() {
            "Built-in Synth".into()
        } else {
            let mut active_names: Vec<&str> = Vec::new();
            for t in self.targets {
                if let ChannelTarget::Rack(i) = t
                    && let Some((name, _)) = self.rack.get(i)
                    && !active_names.contains(&name.as_str())
                {
                    active_names.push(name.as_str());
                }
            }
            summarize_active_fonts(&active_names)
        };
        let mut t = self.ctrl.shared.telemetry.lock().unwrap();
        t.key_name = key_name;
        t.bpm = bpm;
        t.section = section;
        t.sound_engine = sound_engine;
    }

    /// Fills `out` with interleaved stereo `f32` samples (`[L, R, L, R, ...]`).
    pub fn render_stereo(&mut self, out: &mut [f32]) {
        let total_frames = out.len() / 2;
        if total_frames == 0 {
            return;
        }
        self.sync_soundfonts();

        let target_genre = self.ctrl.genre();
        let target_intensity = self.ctrl.intensity();
        let var_seq = self.ctrl.shared.variation_seq.load(Ordering::Relaxed);
        if var_seq != self.last_variation {
            self.last_variation = var_seq;
            self.fade_out = true;
            self.pending_reseed = true;
        } else if target_genre != self.active_genre {
            self.fade_out = true;
        }

        let fade_step = 1.0 / (0.65 * SAMPLE_RATE as f32);
        let mut frame_offset = 0;

        while frame_offset < total_frames {
            let chunk = (total_frames - frame_offset).min(BLOCK_FRAMES);

            // Smooth intensity changes so slider drags never cause clicks or jumps.
            let alpha = 1.0 - (-((chunk as f32) / (0.25 * SAMPLE_RATE as f32))).exp();
            self.smoothed_intensity += (target_intensity - self.smoothed_intensity) * alpha;

            match self.active_genre {
                Genre::Classical => {
                    let mut router = ClassicalRouter {
                        dsp: &mut self.dsp,
                        rack: &mut self.rack,
                        targets: self.targets,
                    };
                    self.classical.advance_block(chunk, self.smoothed_intensity, &mut router);
                    self.render_rack_block(chunk);
                    self.fx.set_delay_seconds(60.0 / self.classical.bpm.max(40.0) * 0.5);
                }
                Genre::Jazz => {
                    let mut router = JazzRouter {
                        dsp: &mut self.dsp,
                        drums: &mut self.drums,
                        rack: &mut self.rack,
                        targets: self.targets,
                    };
                    self.jazz.advance_block(chunk, self.smoothed_intensity, &mut router);
                    self.render_rack_block(chunk);
                    self.fx.set_delay_seconds(60.0 / self.jazz.bpm.max(40.0) * 0.667);
                }
                Genre::Rock => {
                    let mut router = RockRouter {
                        dsp: &mut self.dsp,
                        drums: &mut self.drums,
                        rack: &mut self.rack,
                        targets: self.targets,
                    };
                    self.rock.advance_block(chunk, self.smoothed_intensity, &mut router);
                    self.render_rack_block(chunk);
                    self.fx.set_delay_seconds(60.0 / self.rock.bpm.max(40.0) * 0.75);
                }
                Genre::Electronic => {
                    self.electronic.advance_block(chunk, self.smoothed_intensity, &mut self.dsp, &mut self.drums);
                    self.fx.set_delay_seconds(60.0 / self.electronic.bpm.max(40.0) * 0.75);
                }
            }

            for i in 0..chunk {
                if self.fade_out {
                    self.fade_gain = (self.fade_gain - fade_step).max(0.0);
                    if self.fade_gain <= 0.0001 {
                        self.fade_out = false;
                        self.dsp.all_notes_off();
                        for (_, sf) in &mut self.rack {
                            sf.all_notes_off();
                        }
                        self.fx.reset();
                        if self.active_genre != target_genre {
                            self.active_genre = target_genre;
                            self.sync_soundfonts();
                        }
                        if self.pending_reseed {
                            self.pending_reseed = false;
                            let seed = self.rng.next_u64();
                            match self.active_genre {
                                Genre::Classical => {
                                    let mut router = ClassicalRouter {
                                        dsp: &mut self.dsp,
                                        rack: &mut self.rack,
                                        targets: self.targets,
                                    };
                                    self.classical.reseed(seed, &mut router);
                                }
                                Genre::Jazz => {
                                    let mut router = JazzRouter {
                                        dsp: &mut self.dsp,
                                        drums: &mut self.drums,
                                        rack: &mut self.rack,
                                        targets: self.targets,
                                    };
                                    self.jazz.reseed(seed, &mut router);
                                }
                                Genre::Rock => {
                                    let mut router = RockRouter {
                                        dsp: &mut self.dsp,
                                        drums: &mut self.drums,
                                        rack: &mut self.rack,
                                        targets: self.targets,
                                    };
                                    self.rock.reseed(seed, &mut router);
                                }
                                Genre::Electronic => {
                                    self.electronic.reseed(seed, &mut self.dsp);
                                }
                            }
                        }
                        self.publish_telemetry();
                    }
                } else if self.fade_gain < 1.0 {
                    self.fade_gain = (self.fade_gain + fade_step).min(1.0);
                }

                let (dry_l, dry_r, del_l, del_r, del_wet, del_fb, rev_wet, rev_room, warmth) = match self.active_genre {
                    Genre::Classical => {
                        let (dl_dsp, dr_dsp, del_l_dsp, del_r_dsp) = self.dsp.next_frame();
                        let sf_l = self.sf_acc_l[i] * 0.85;
                        let sf_r = self.sf_acc_r[i] * 0.85;
                        (
                            dl_dsp + sf_l,
                            dr_dsp + sf_r,
                            del_l_dsp + sf_l * 0.04,
                            del_r_dsp + sf_r * 0.04,
                            0.08,
                            0.25,
                            0.42,
                            0.78,
                            0.14,
                        )
                    }
                    Genre::Jazz => {
                        let (dl_dsp, dr_dsp, del_l_dsp, del_r_dsp) = self.dsp.next_frame();
                        let (kl, kr) = self.drums.next_frame();
                        let sf_l = self.sf_acc_l[i] * 0.85;
                        let sf_r = self.sf_acc_r[i] * 0.85;
                        (
                            dl_dsp + kl + sf_l,
                            dr_dsp + kr + sf_r,
                            del_l_dsp + sf_l * 0.02,
                            del_r_dsp + sf_r * 0.02,
                            0.04,
                            0.20,
                            0.28,
                            0.64,
                            0.16,
                        )
                    }
                    Genre::Rock => {
                        let (dl_dsp, dr_dsp, del_l_dsp, del_r_dsp) = self.dsp.next_frame();
                        let (kl, kr) = self.drums.next_frame();
                        let sf_l = self.sf_acc_l[i] * 0.85;
                        let sf_r = self.sf_acc_r[i] * 0.85;
                        let del_wet = 0.26 - 0.14 * self.smoothed_intensity;
                        (
                            dl_dsp + kl + sf_l,
                            dr_dsp + kr + sf_r,
                            del_l_dsp + sf_l * 0.14,
                            del_r_dsp + sf_r * 0.14,
                            del_wet,
                            0.36,
                            0.26,
                            0.62,
                            0.12,
                        )
                    }
                    Genre::Electronic => {
                        let (sl, sr, dl, dr) = self.dsp.next_frame();
                        let (kl, kr) = self.drums.next_frame();
                        let del_wet = 0.36 + 0.12 * (1.0 - self.smoothed_intensity);
                        let rev_wet = 0.38 - 0.10 * self.smoothed_intensity;
                        (sl + kl, sr + kr, dl, dr, del_wet, 0.48, rev_wet, 0.82, 0.10)
                    }
                };

                let (fx_l, fx_r) = self.fx.process(dry_l, dry_r, del_l, del_r, del_wet, del_fb, rev_wet, rev_room, warmth);
                let idx = (frame_offset + i) * 2;
                out[idx] = fx_l * self.fade_gain;
                out[idx + 1] = fx_r * self.fade_gain;
            }

            frame_offset += chunk;
            self.telemetry_frames += chunk;
            if self.telemetry_frames >= (SAMPLE_RATE as usize / 4) {
                self.telemetry_frames = 0;
                self.publish_telemetry();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_audible_and_clean(genre: Genre, intensity: f32) {
        let ctrl = AmbientController::new(genre, intensity);
        let mut eng = ctrl.engine_with_seed(0x1234_5678_9ABC_DEF0);
        // Render 3 seconds (48_000 * 3 stereo frames).
        let mut buf = vec![0.0f32; SAMPLE_RATE as usize * 2];
        let mut sum_sq = 0.0f64;
        let mut peak = 0.0f32;
        for _ in 0..3 {
            eng.render_stereo(&mut buf);
            for &s in &buf {
                assert!(s.is_finite(), "non-finite sample for {genre:?} at {intensity}");
                let a = s.abs();
                assert!(a <= 0.96, "clipping sample {a} for {genre:?} at {intensity}");
                peak = peak.max(a);
                sum_sq += (s as f64) * (s as f64);
            }
        }
        let rms = (sum_sq / (SAMPLE_RATE as f64 * 6.0)).sqrt();
        assert!(rms > 0.005, "too quiet (rms={rms}) for {genre:?} at {intensity}");
        assert!(peak > 0.02, "peak too low ({peak}) for {genre:?} at {intensity}");
    }

    #[test]
    fn classical_produces_clean_audio_across_intensities() {
        for int in [0.1, 0.5, 0.9] {
            assert_audible_and_clean(Genre::Classical, int);
        }
    }

    #[test]
    fn jazz_produces_clean_audio_across_intensities() {
        for int in [0.1, 0.5, 0.9] {
            assert_audible_and_clean(Genre::Jazz, int);
        }
    }

    #[test]
    fn rock_produces_clean_audio_across_intensities() {
        for int in [0.1, 0.5, 0.9] {
            assert_audible_and_clean(Genre::Rock, int);
        }
    }

    #[test]
    fn electronic_produces_clean_audio_across_intensities() {
        for int in [0.1, 0.5, 0.9] {
            assert_audible_and_clean(Genre::Electronic, int);
        }
    }

    #[test]
    fn genre_switch_and_variation_crossfade_smoothly() {
        let ctrl = AmbientController::new(Genre::Classical, 0.5);
        let mut eng = ctrl.engine_with_seed(42);
        let mut buf = vec![0.0f32; 4096];
        eng.render_stereo(&mut buf);
        for target in [Genre::Jazz, Genre::Rock, Genre::Electronic] {
            ctrl.set_genre(target);
            for _ in 0..30 {
                eng.render_stereo(&mut buf);
                assert!(buf.iter().all(|s| s.is_finite() && s.abs() <= 0.96));
            }
            assert_eq!(ctrl.status().genre, target);
        }
        ctrl.next_variation();
        for _ in 0..30 {
            eng.render_stereo(&mut buf);
            assert!(buf.iter().all(|s| s.is_finite() && s.abs() <= 0.96));
        }
    }

    #[test]
    fn missing_soundfont_errors_gracefully_and_keeps_synth() {
        let ctrl = AmbientController::new(Genre::Classical, 0.4);
        let err = ctrl.load_soundfont(Path::new("nonexistent-soundfont-file.sf2")).unwrap_err();
        assert!(err.to_string().contains("opening SoundFont"));
        assert_eq!(ctrl.status().sound_engine, "Built-in Synth");
        assert!(!ctrl.status().using_soundfont);
    }

    #[test]
    fn import_soundfont_rejects_invalid_file() {
        let dir = std::env::temp_dir().join(format!("localbeat-sf-import-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bad = dir.join("not-real.sf2");
        std::fs::write(&bad, b"RIFF0000not-a-soundfont").unwrap();
        let err = import_soundfont(&bad, &dir).unwrap_err();
        assert!(err.to_string().contains("reading SoundFont"));
        assert!(!dir.join("soundfonts").join("not-real.sf2").exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn per_instrument_routes_render_cleanly() {
        let ctrl = AmbientController::new(Genre::Classical, 0.7);
        ctrl.set_instrument_route(Instrument::Piano, InstrumentRoute::Builtin);
        ctrl.set_instrument_route(Instrument::Strings, InstrumentRoute::SoundFont("missing.sf2".into()));
        let mut eng = ctrl.engine_with_seed(99);
        let mut buf = vec![0.0f32; 4096];
        eng.render_stereo(&mut buf);
        assert!(buf.iter().all(|s| s.is_finite() && s.abs() <= 0.96));
        assert_eq!(ctrl.instrument_route(Instrument::Piano), InstrumentRoute::Builtin);
    }

    #[test]
    fn per_instrument_preset_override_updates_and_clears_cleanly() {
        let ctrl = AmbientController::new(Genre::Jazz, 0.5);
        ctrl.set_instrument_preset(Instrument::JazzPiano, Some((0, 4)));
        ctrl.set_instrument_preset(Instrument::JazzDrums, Some((128, 40)));
        assert_eq!(ctrl.instrument_preset(Instrument::JazzPiano), Some((0, 4)));
        assert_eq!(ctrl.instrument_preset(Instrument::JazzDrums), Some((128, 40)));

        let mut eng = ctrl.engine_with_seed(12);
        let mut buf = vec![0.0f32; 2048];
        eng.render_stereo(&mut buf);
        assert!(buf.iter().all(|s| s.is_finite() && s.abs() <= 0.96));

        ctrl.clear_soundfont();
        assert_eq!(ctrl.instrument_preset(Instrument::JazzPiano), None);
        assert_eq!(ctrl.instrument_preset(Instrument::JazzDrums), None);
    }

    #[test]
    fn remove_soundfont_deletes_managed_file_and_rejects_outside_paths() {
        let dir = std::env::temp_dir().join(format!("localbeat-sf-remove-{}", std::process::id()));
        let managed_dir = dir.join("soundfonts");
        std::fs::create_dir_all(&managed_dir).unwrap();
        let managed = managed_dir.join("bad.sf2");
        let outside = dir.join("outside.sf2");
        std::fs::write(&managed, b"dummy").unwrap();
        std::fs::write(&outside, b"dummy").unwrap();

        assert!(remove_soundfont(&outside, &[&dir]).is_err());
        assert!(outside.exists());

        remove_soundfont(&managed, &[&dir]).unwrap();
        assert!(!managed.exists());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn unload_soundfont_resets_routes_and_presets() {
        let ctrl = AmbientController::new(Genre::Rock, 0.6);
        ctrl.set_default_soundfont(Some("default.sf2".into()));
        ctrl.set_instrument_route(Instrument::RockGuitar, InstrumentRoute::SoundFont("bad.sf2".into()));
        ctrl.set_instrument_preset(Instrument::RockGuitar, Some((0, 30)));
        ctrl.set_instrument_preset(Instrument::RockBass, Some((0, 34)));

        ctrl.unload_soundfont("bad.sf2");
        assert_eq!(ctrl.instrument_route(Instrument::RockGuitar), InstrumentRoute::Default);
        assert_eq!(ctrl.instrument_preset(Instrument::RockGuitar), None);
        assert_eq!(ctrl.soundfont_name().as_deref(), Some("default.sf2"));
        assert_eq!(ctrl.instrument_preset(Instrument::RockBass), Some((0, 34)));
    }
}
