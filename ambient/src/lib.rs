//! Pure-Rust continuous vocal-free background music generator (`localbeat-ambient`).
//!
//! No OS or UI dependencies: renders 48 kHz interleaved stereo `f32` audio for
//! LocalBeat Studio (`localbeat-player::LiveSource`) and future Android integration.

use std::collections::{BTreeMap, HashSet};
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
use crate::nature::NatureEngine;
use crate::rock::{RockComposer, RockRouter};
use crate::samples::{LayerSourceState, THUNDER_ONESHOT_MAX_SECS};
use crate::soundfont::{SoundFontEngine, catalog_from_soundfont};
use crate::synth::{DrumSynth, DspSynth};
use crate::theory::{Rng, intensity_label};

pub use crate::nature::{SoundLayer, SoundscapePreset};
pub use crate::samples::{
    SUPPORTED_SAMPLE_EXTS, SampleClip, SampleInfo, SampleRoute, discover_soundscape_samples,
    import_soundscape_sample, inspect_sample_file, is_supported_sample_path,
    remove_soundscape_sample, suggest_layer_from_name,
};
pub use crate::soundfont::{PresetEntry, SoundFontCatalog, inspect_soundfont_file};

pub mod classical;
pub mod electronic;
pub mod fx;
pub mod jazz;
pub mod nature;
pub mod rock;
pub mod samples;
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
    Nature,
}

impl Genre {
    pub const ALL: [Genre; 5] = [
        Genre::Classical,
        Genre::Jazz,
        Genre::Rock,
        Genre::Electronic,
        Genre::Nature,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Genre::Classical => "Classical",
            Genre::Jazz => "Jazz",
            Genre::Rock => "Rock",
            Genre::Electronic => "Electronic",
            Genre::Nature => "Nature & Noise",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Genre::Classical => "Piano, strings & cello · Voice-led chamber to minimalist",
            Genre::Jazz => "Piano, upright bass, vibraphone & brushes · Swung standards to cool lounge",
            Genre::Rock => "Clean & overdriven guitar, bass & drums · Post-rock to driving grooves",
            Genre::Electronic => "Warm pads, arpeggios & groove · Pure DSP synthesis",
            Genre::Nature => "Real nature samples & colored noise · Ocean, rain on roof, thunder, fire",
        }
    }

    pub const fn instruments(self) -> &'static [Instrument] {
        match self {
            Genre::Classical => &Instrument::CLASSICAL,
            Genre::Jazz => &Instrument::JAZZ,
            Genre::Rock => &Instrument::ROCK,
            Genre::Electronic | Genre::Nature => &[],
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
            Genre::Nature => {
                if int < 0.30 {
                    "Hushed & distant · Mellow warmth with gentle air and soft horizons"
                } else if int < 0.68 {
                    "Natural acoustic balance · Rolling surf, steady rainfall & organic detail"
                } else {
                    "Rich & lively atmosphere · Brisk wind, vivid crests, crackles & deep storm presence"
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
    sound_layers: [AtomicU32; SoundLayer::COUNT],
    backdrop_level: AtomicU32,
    sample_seq: AtomicU64,
    sample_routes: Mutex<[SampleRoute; SoundLayer::COUNT]>,
    decoded_samples: Mutex<BTreeMap<String, Arc<SampleClip>>>,
    custom_sample_paths: Mutex<BTreeMap<String, PathBuf>>,
    decoding_inflight: Mutex<HashSet<String>>,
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

fn sample_stem(name: &str) -> &str {
    Path::new(name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(name)
}

/// Thread-safe handle shared between the UI and the audio rendering engine.
#[derive(Clone)]
pub struct AmbientController {
    shared: Arc<SharedState>,
}

impl AmbientController {
    pub fn new(genre: Genre, intensity: f32) -> Self {
        let default_layers = SoundscapePreset::OceanWaves.levels();
        let ctrl = AmbientController {
            shared: Arc::new(SharedState {
                genre_bits: AtomicU32::new(genre as u32),
                intensity_bits: AtomicU32::new(intensity.clamp(0.0, 1.0).to_bits()),
                use_soundfont: AtomicBool::new(true),
                variation_seq: AtomicU64::new(0),
                sound_layers: std::array::from_fn(|i| AtomicU32::new(default_layers[i].to_bits())),
                backdrop_level: AtomicU32::new(0.0f32.to_bits()),
                sample_seq: AtomicU64::new(1),
                sample_routes: Mutex::new(std::array::from_fn(|_| SampleRoute::Default)),
                decoded_samples: Mutex::new(BTreeMap::new()),
                custom_sample_paths: Mutex::new(BTreeMap::new()),
                decoding_inflight: Mutex::new(HashSet::new()),
                loaded_fonts: Mutex::new(BTreeMap::new()),
                default_font: Mutex::new(None),
                routes: Mutex::new(std::array::from_fn(|_| InstrumentRoute::Default)),
                preset_overrides: Mutex::new([None; Instrument::COUNT]),
                telemetry: Mutex::new(Telemetry::default()),
            }),
        };
        ctrl.kick_decode_for_active_layers();
        ctrl
    }

    pub fn genre(&self) -> Genre {
        match self.shared.genre_bits.load(Ordering::Relaxed) {
            1 => Genre::Jazz,
            2 => Genre::Rock,
            3 => Genre::Electronic,
            4 => Genre::Nature,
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

    pub fn sound_layer(&self, layer: SoundLayer) -> f32 {
        f32::from_bits(self.shared.sound_layers[layer as usize].load(Ordering::Relaxed))
    }

    pub fn set_sound_layer(&self, layer: SoundLayer, level: f32) {
        let clamped = if level.is_finite() { level.clamp(0.0, 1.0) } else { 0.0 };
        self.shared.sound_layers[layer as usize].store(clamped.to_bits(), Ordering::Relaxed);
        if clamped > 0.005 {
            self.kick_decode_for_active_layers();
        }
    }

    pub fn sound_layers(&self) -> [f32; SoundLayer::COUNT] {
        std::array::from_fn(|i| f32::from_bits(self.shared.sound_layers[i].load(Ordering::Relaxed)))
    }

    pub fn set_sound_layers(&self, levels: [f32; SoundLayer::COUNT]) {
        for (dst, &src) in self.shared.sound_layers.iter().zip(levels.iter()) {
            let clamped = if src.is_finite() { src.clamp(0.0, 1.0) } else { 0.0 };
            dst.store(clamped.to_bits(), Ordering::Relaxed);
        }
        self.kick_decode_for_active_layers();
    }

    pub fn apply_soundscape_preset(&self, preset: SoundscapePreset) {
        self.set_sound_layers(preset.levels());
    }

    pub fn active_soundscape_preset(&self) -> Option<SoundscapePreset> {
        SoundscapePreset::matching_preset(&self.sound_layers())
    }

    pub fn soundscape_summary(&self) -> String {
        SoundscapePreset::describe_mix(&self.sound_layers())
    }

    pub fn backdrop_level(&self) -> f32 {
        f32::from_bits(self.shared.backdrop_level.load(Ordering::Relaxed))
    }

    pub fn set_backdrop_level(&self, level: f32) {
        let clamped = if level.is_finite() { level.clamp(0.0, 1.0) } else { 0.0 };
        self.shared.backdrop_level.store(clamped.to_bits(), Ordering::Relaxed);
        if clamped > 0.005 {
            self.kick_decode_for_active_layers();
        }
    }

    /// Decodes a custom audio clip synchronously (if not yet cached) so it can be routed to any nature layer.
    pub fn preload_soundscape_sample(&self, path: &Path) -> Result<String> {
        let key = font_key(path);
        self.shared
            .custom_sample_paths
            .lock()
            .unwrap()
            .insert(key.clone(), path.to_path_buf());
        if self.shared.decoded_samples.lock().unwrap().contains_key(&key) {
            return Ok(key);
        }
        let hint = samples::suggest_layer_from_name(&key);
        let clip = samples::decode_sample_file(
            path,
            hint == Some(SoundLayer::Thunder),
            samples::uses_offset_decorrelation(hint),
        )?;
        self.shared
            .decoded_samples
            .lock()
            .unwrap()
            .insert(key.clone(), clip);
        self.shared.sample_seq.fetch_add(1, Ordering::Relaxed);
        Ok(key)
    }

    /// Evicts a custom clip from memory and resets any layer routes pointing to it back to `Default`.
    pub fn unload_soundscape_sample(&self, key: &str) {
        self.shared.decoded_samples.lock().unwrap().remove(key);
        self.shared.custom_sample_paths.lock().unwrap().remove(key);
        let mut changed = false;
        {
            let mut routes = self.shared.sample_routes.lock().unwrap();
            for route in routes.iter_mut() {
                if *route == SampleRoute::Custom(key.to_string()) {
                    *route = SampleRoute::Default;
                    changed = true;
                }
            }
        }
        if changed {
            self.shared.sample_seq.fetch_add(1, Ordering::Relaxed);
            self.kick_decode_for_active_layers();
        }
    }

    pub fn set_sample_route(&self, layer: SoundLayer, route: SampleRoute) {
        if !layer.supports_samples() {
            return;
        }
        self.shared.sample_routes.lock().unwrap()[layer as usize] = route;
        self.shared.sample_seq.fetch_add(1, Ordering::Relaxed);
        self.kick_decode_for_active_layers();
    }

    pub fn sample_route(&self, layer: SoundLayer) -> SampleRoute {
        if !layer.supports_samples() {
            return SampleRoute::BuiltinDsp;
        }
        self.shared.sample_routes.lock().unwrap()[layer as usize].clone()
    }

    pub fn sample_routes(&self) -> [SampleRoute; SoundLayer::COUNT] {
        self.shared.sample_routes.lock().unwrap().clone()
    }

    pub fn clear_sample_routes(&self) {
        *self.shared.sample_routes.lock().unwrap() = std::array::from_fn(|_| SampleRoute::Default);
        self.shared.sample_seq.fetch_add(1, Ordering::Relaxed);
        self.kick_decode_for_active_layers();
    }

    fn collect_pending_decodes(&self) -> Vec<(String, Option<SoundLayer>, Option<PathBuf>)> {
        let levels = self.sound_layers();
        let routes = self.sample_routes();
        let cache = self.shared.decoded_samples.lock().unwrap();
        let custom_paths = self.shared.custom_sample_paths.lock().unwrap();
        let mut inflight = self.shared.decoding_inflight.lock().unwrap();
        let mut jobs = Vec::new();

        for layer in SoundLayer::NATURE {
            if levels[layer as usize] <= 0.005 {
                continue;
            }
            match &routes[layer as usize] {
                SampleRoute::BuiltinDsp => continue,
                SampleRoute::Default => {
                    for &bkey in samples::bundled_keys_for(layer) {
                        if !cache.contains_key(bkey) && inflight.insert(bkey.to_string()) {
                            jobs.push((bkey.to_string(), Some(layer), None));
                        }
                    }
                }
                SampleRoute::Custom(key) => {
                    if !cache.contains_key(key)
                        && let Some(path) = custom_paths.get(key)
                        && inflight.insert(key.clone())
                    {
                        jobs.push((key.clone(), Some(layer), Some(path.clone())));
                    }
                }
            }
        }
        jobs
    }

    fn run_decode_jobs(shared: &Arc<SharedState>, jobs: Vec<(String, Option<SoundLayer>, Option<PathBuf>)>) {
        let mut decoded_any = false;
        for (key, hint, path_opt) in jobs {
            let clip_res = match path_opt {
                Some(path) => samples::decode_sample_file(
                    &path,
                    hint == Some(SoundLayer::Thunder),
                    samples::uses_offset_decorrelation(hint),
                ),
                None => samples::decode_bundled(&key, hint),
            };
            if let Ok(clip) = clip_res {
                shared.decoded_samples.lock().unwrap().insert(key.clone(), clip);
                decoded_any = true;
            }
            shared.decoding_inflight.lock().unwrap().remove(&key);
        }
        if decoded_any {
            shared.sample_seq.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn kick_decode_for_active_layers(&self) {
        let jobs = self.collect_pending_decodes();
        if jobs.is_empty() {
            return;
        }
        let shared = self.shared.clone();
        std::thread::spawn(move || Self::run_decode_jobs(&shared, jobs));
    }

    /// Synchronously decodes any samples needed by active layers (for deterministic unit tests).
    pub fn ensure_nature_samples_ready(&self) {
        let jobs = self.collect_pending_decodes();
        if !jobs.is_empty() {
            Self::run_decode_jobs(&self.shared, jobs);
        }
        // If background decode had already claimed keys, spin briefly until inflight clears for active layers.
        loop {
            let still_busy = {
                let levels = self.sound_layers();
                let routes = self.sample_routes();
                let inflight = self.shared.decoding_inflight.lock().unwrap();
                SoundLayer::NATURE.into_iter().any(|layer| {
                    if levels[layer as usize] <= 0.005 {
                        return false;
                    }
                    match &routes[layer as usize] {
                        SampleRoute::Default => samples::bundled_keys_for(layer)
                            .iter()
                            .any(|k| inflight.contains(*k)),
                        SampleRoute::Custom(k) => inflight.contains(k),
                        SampleRoute::BuiltinDsp => false,
                    }
                })
            };
            if !still_busy {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    fn resolved_layer_sources(&self) -> [LayerSourceState; SoundLayer::COUNT] {
        let routes = self.shared.sample_routes.lock().unwrap().clone();
        let cache = self.shared.decoded_samples.lock().unwrap();
        std::array::from_fn(|idx| {
            let layer = match SoundLayer::ALL.into_iter().find(|&l| l as usize == idx) {
                Some(l) if l.supports_samples() => l,
                _ => return LayerSourceState::Dsp,
            };
            match &routes[idx] {
                SampleRoute::BuiltinDsp => LayerSourceState::Dsp,
                SampleRoute::Default => {
                    let bkeys = samples::bundled_keys_for(layer);
                    if bkeys.is_empty() {
                        return LayerSourceState::Dsp;
                    }
                    let mut loaded = Vec::with_capacity(bkeys.len());
                    for &k in bkeys {
                        if let Some(c) = cache.get(k) {
                            loaded.push(c.clone());
                        }
                    }
                    if loaded.is_empty() {
                        LayerSourceState::SamplePending
                    } else if layer == SoundLayer::Thunder {
                        LayerSourceState::SampleThunder(loaded)
                    } else {
                        LayerSourceState::SampleLoop(loaded.into_iter().next().unwrap())
                    }
                }
                SampleRoute::Custom(key) => match cache.get(key) {
                    None => LayerSourceState::SamplePending,
                    Some(clip) => {
                        if layer == SoundLayer::Thunder && clip.duration_secs <= THUNDER_ONESHOT_MAX_SECS {
                            LayerSourceState::SampleThunder(vec![clip.clone()])
                        } else {
                            LayerSourceState::SampleLoop(clip.clone())
                        }
                    }
                },
            }
        })
    }

    fn nature_sound_engine(&self) -> String {
        let levels = self.sound_layers();
        let routes = self.sample_routes();
        let mut custom_names: Vec<&str> = Vec::new();
        let mut any_starter = false;
        let mut any_dsp = false;

        for layer in SoundLayer::ALL {
            let idx = layer as usize;
            if levels[idx] <= 0.005 {
                continue;
            }
            if !layer.supports_samples() {
                any_dsp = true;
                continue;
            }
            match &routes[idx] {
                SampleRoute::Default => any_starter = true,
                SampleRoute::BuiltinDsp => any_dsp = true,
                SampleRoute::Custom(key) => {
                    let name = sample_stem(key);
                    if !custom_names.contains(&name) {
                        custom_names.push(name);
                    }
                }
            }
        }

        if !custom_names.is_empty() {
            if custom_names.len() == 1 && !any_starter && !any_dsp {
                format!("Custom · {}", custom_names[0])
            } else if any_starter {
                "Custom Samples + Starter".into()
            } else if any_dsp {
                "Custom Samples + DSP".into()
            } else {
                "Custom Samples".into()
            }
        } else if any_starter && any_dsp {
            "Starter Samples + DSP".into()
        } else if any_starter {
            "Starter Samples · Nature & Noise".into()
        } else {
            "Pure DSP · Nature & Noise".into()
        }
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
                    let dk = default.as_ref().filter(|k| fonts.contains_key(*k))?;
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
        if genre == Genre::Nature {
            let section = if intensity < 0.25 {
                "Hushed"
            } else if intensity < 0.45 {
                "Gentle"
            } else if intensity < 0.65 {
                "Natural"
            } else if intensity < 0.85 {
                "Lively"
            } else {
                "Stormy"
            };
            return AmbientStatus {
                genre,
                intensity,
                intensity_label: intensity_label(intensity),
                key_name: self.soundscape_summary(),
                bpm: 0.0,
                section,
                sound_engine: self.nature_sound_engine(),
                soundfont_loaded: None,
                using_soundfont: false,
            };
        }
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
        self.ensure_nature_samples_ready();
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
    smoothed_backdrop: f32,
    last_variation: u64,
    last_sample_seq: u64,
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
    nature: NatureEngine,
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
        let initial_layers = ctrl.sound_layers();
        let initial_backdrop = ctrl.backdrop_level();
        let variation = ctrl.shared.variation_seq.load(Ordering::Relaxed);
        let mut engine = AmbientEngine {
            ctrl,
            rng: Rng::new(seed),
            active_genre: genre,
            smoothed_intensity: intensity,
            smoothed_backdrop: initial_backdrop,
            last_variation: variation,
            last_sample_seq: u64::MAX,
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
            nature: NatureEngine::new(seed ^ 0x4E41_5455, initial_layers),
            rack: Vec::new(),
            targets: [ChannelTarget::Dsp; 4],
            sf_acc_l: [0.0; BLOCK_FRAMES],
            sf_acc_r: [0.0; BLOCK_FRAMES],
            sf_tmp_l: [0.0; BLOCK_FRAMES],
            sf_tmp_r: [0.0; BLOCK_FRAMES],
            telemetry_frames: 0,
        };
        engine.sync_soundfonts();
        engine.sync_nature_samples();
        engine.publish_telemetry();
        engine
    }

    fn sync_nature_samples(&mut self) {
        let seq = self.ctrl.shared.sample_seq.load(Ordering::Relaxed);
        if seq != self.last_sample_seq {
            self.last_sample_seq = seq;
            self.nature.set_layer_sources(self.ctrl.resolved_layer_sources());
            self.publish_telemetry();
        }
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
            Genre::Nature => (self.ctrl.soundscape_summary(), 0.0, self.nature.section_label(self.smoothed_intensity)),
        };
        let sound_engine = if self.active_genre == Genre::Nature {
            self.ctrl.nature_sound_engine()
        } else if self.active_genre.instruments().is_empty() {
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
        self.sync_nature_samples();

        let target_genre = self.ctrl.genre();
        let target_intensity = self.ctrl.intensity();
        self.nature.set_target_levels(self.ctrl.sound_layers());
        let target_backdrop = self.ctrl.backdrop_level();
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

            // Smooth intensity and backdrop changes so slider drags never cause clicks or jumps.
            let alpha = 1.0 - (-((chunk as f32) / (0.25 * SAMPLE_RATE as f32))).exp();
            self.smoothed_intensity += (target_intensity - self.smoothed_intensity) * alpha;
            let bd_alpha = 1.0 - (-((chunk as f32) / (0.15 * SAMPLE_RATE as f32))).exp();
            self.smoothed_backdrop += (target_backdrop - self.smoothed_backdrop) * bd_alpha;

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
                Genre::Nature => {}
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
                                Genre::Nature => {
                                    self.nature.reseed(seed);
                                }
                            }
                        }
                        self.publish_telemetry();
                    }
                } else if self.fade_gain < 1.0 {
                    self.fade_gain = (self.fade_gain + fade_step).min(1.0);
                }

                let (fx_l, fx_r) = if self.active_genre == Genre::Nature {
                    let (nl, nr) = self.nature.next_frame(self.smoothed_intensity);
                    self.fx.process_clean(nl, nr)
                } else {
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
                        Genre::Nature => unreachable!(),
                    };

                    if self.smoothed_backdrop > 0.0005 {
                        let (nl, nr) = self.nature.next_frame(self.smoothed_intensity);
                        let gain = self.smoothed_backdrop * 0.55;
                        self.fx.process_with_bed(
                            dry_l,
                            dry_r,
                            del_l,
                            del_r,
                            del_wet,
                            del_fb,
                            rev_wet,
                            rev_room,
                            warmth,
                            nl * gain,
                            nr * gain,
                        )
                    } else {
                        self.fx.process(dry_l, dry_r, del_l, del_r, del_wet, del_fb, rev_wet, rev_room, warmth)
                    }
                };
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
    fn nature_produces_clean_audio_across_intensities() {
        for int in [0.1, 0.5, 0.9] {
            assert_audible_and_clean(Genre::Nature, int);
        }
    }

    #[test]
    fn genre_switch_and_variation_crossfade_smoothly() {
        let ctrl = AmbientController::new(Genre::Classical, 0.5);
        let mut eng = ctrl.engine_with_seed(42);
        let mut buf = vec![0.0f32; 4096];
        eng.render_stereo(&mut buf);
        for target in [Genre::Jazz, Genre::Rock, Genre::Electronic, Genre::Nature] {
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
    fn music_with_nature_backdrop_renders_cleanly() {
        let ctrl = AmbientController::new(Genre::Classical, 0.5);
        ctrl.apply_soundscape_preset(SoundscapePreset::RainAndFireplace);
        ctrl.set_backdrop_level(0.45);
        let mut eng = ctrl.engine_with_seed(0xBEEF_1234);
        let mut buf = vec![0.0f32; SAMPLE_RATE as usize * 2];
        let mut sum_sq = 0.0f64;
        for _ in 0..2 {
            eng.render_stereo(&mut buf);
            for &s in &buf {
                assert!(s.is_finite() && s.abs() <= 0.96);
                sum_sq += (s as f64) * (s as f64);
            }
        }
        let rms = (sum_sq / (SAMPLE_RATE as f64 * 4.0)).sqrt();
        assert!(rms > 0.005, "music + backdrop too quiet (rms={rms})");
    }

    #[test]
    fn nature_status_reports_scene_without_soundfont() {
        let ctrl = AmbientController::new(Genre::Nature, 0.5);
        ctrl.apply_soundscape_preset(SoundscapePreset::Thunderstorm);
        let st = ctrl.status();
        assert_eq!(st.genre, Genre::Nature);
        assert_eq!(st.key_name, "Thunderstorm");
        assert_eq!(st.bpm, 0.0);
        assert_eq!(st.sound_engine, "Starter Samples · Nature & Noise");
        assert!(!st.using_soundfont);

        ctrl.apply_soundscape_preset(SoundscapePreset::PinkNoise);
        assert_eq!(ctrl.status().sound_engine, "Pure DSP · Nature & Noise");
    }

    #[test]
    fn nature_soundscape_samples_render_all_presets_cleanly() {
        let ctrl = AmbientController::new(Genre::Nature, 0.65);
        for preset in SoundscapePreset::ALL {
            ctrl.apply_soundscape_preset(preset);
            let mut eng = ctrl.engine_with_seed(0x5A17_0001);
            let mut buf = vec![0.0f32; SAMPLE_RATE as usize * 2];
            let mut sum_sq = 0.0f64;
            let mut peak = 0.0f32;
            for _ in 0..2 {
                eng.render_stereo(&mut buf);
                for &s in &buf {
                    assert!(s.is_finite(), "non-finite sample for preset {preset:?}");
                    let a = s.abs();
                    assert!(a <= 0.96, "clipping sample {a} for preset {preset:?}");
                    peak = peak.max(a);
                    sum_sq += (s as f64) * (s as f64);
                }
            }
            let rms = (sum_sq / (SAMPLE_RATE as f64 * 4.0)).sqrt();
            assert!(rms > 0.01, "{preset:?} too quiet with starter samples (rms={rms})");
            assert!(peak > 0.03, "{preset:?} peak too low ({peak})");
        }
    }

    #[test]
    fn custom_sample_routing_and_dsp_fallback_work() {
        let dir = std::env::temp_dir().join(format!("localbeat-custom-route-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let wav_path = dir.join("MyStorm.wav");
        std::fs::write(&wav_path, crate::samples::make_test_wav(1.2, 44_100)).unwrap();

        let ctrl = AmbientController::new(Genre::Nature, 0.6);
        let key = ctrl.preload_soundscape_sample(&wav_path).unwrap();
        assert_eq!(key, "MyStorm.wav");

        ctrl.set_sound_layers({
            let mut lvls = [0.0; SoundLayer::COUNT];
            lvls[SoundLayer::RoofRain as usize] = 0.8;
            lvls
        });
        ctrl.set_sample_route(SoundLayer::RoofRain, SampleRoute::Custom(key.clone()));
        assert_eq!(ctrl.status().sound_engine, "Custom · MyStorm");

        let mut eng = ctrl.engine_with_seed(0x99);
        let mut buf = vec![0.0f32; 8192];
        for _ in 0..8 {
            eng.render_stereo(&mut buf);
            assert!(buf.iter().all(|s| s.is_finite() && s.abs() <= 0.96));
        }

        ctrl.set_sample_route(SoundLayer::RoofRain, SampleRoute::BuiltinDsp);
        assert_eq!(ctrl.status().sound_engine, "Pure DSP · Nature & Noise");

        ctrl.set_sample_route(SoundLayer::RoofRain, SampleRoute::Custom(key.clone()));
        ctrl.unload_soundscape_sample(&key);
        assert_eq!(ctrl.sample_route(SoundLayer::RoofRain), SampleRoute::Default);

        std::fs::remove_dir_all(&dir).ok();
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
