//! Pure-Rust procedural nature soundscape and colored-noise generator.
//!
//! Zero per-frame heap allocations: uses fixed voice pools, Cytomic TPT state-
//! variable filters, Paul Kellet pinking filters, leaky brown integration, and
//! independent L/R stereo decorrelation for natural acoustic immersion.

use std::f32::consts::TAU;

use serde::{Deserialize, Serialize};

use crate::SAMPLE_RATE;
use crate::samples::{LayerSourceState, LoopSamplePlayer, OneShotThunderPlayer};
use crate::theory::Rng;

/// Individual procedural sound layer inside the Nature & Noise engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SoundLayer {
    Ocean = 0,
    Rain = 1,
    Thunder = 2,
    Wind = 3,
    Stream = 4,
    Fireplace = 5,
    WhiteNoise = 6,
    PinkNoise = 7,
    BrownNoise = 8,
    RoofRain = 9,
    TinRoofRain = 10,
}

impl SoundLayer {
    pub const COUNT: usize = 11;

    pub const ALL: [SoundLayer; Self::COUNT] = [
        SoundLayer::Ocean,
        SoundLayer::Rain,
        SoundLayer::RoofRain,
        SoundLayer::TinRoofRain,
        SoundLayer::Thunder,
        SoundLayer::Wind,
        SoundLayer::Stream,
        SoundLayer::Fireplace,
        SoundLayer::WhiteNoise,
        SoundLayer::PinkNoise,
        SoundLayer::BrownNoise,
    ];

    pub const NATURE: [SoundLayer; 8] = [
        SoundLayer::Ocean,
        SoundLayer::Rain,
        SoundLayer::RoofRain,
        SoundLayer::TinRoofRain,
        SoundLayer::Thunder,
        SoundLayer::Wind,
        SoundLayer::Stream,
        SoundLayer::Fireplace,
    ];

    pub const NOISE: [SoundLayer; 3] = [
        SoundLayer::WhiteNoise,
        SoundLayer::PinkNoise,
        SoundLayer::BrownNoise,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            SoundLayer::Ocean => "Ocean Waves",
            SoundLayer::Rain => "Outdoor Rain",
            SoundLayer::RoofRain => "Roof & Window Rain",
            SoundLayer::TinRoofRain => "Tin Roof Rain",
            SoundLayer::Thunder => "Distant Thunder",
            SoundLayer::Wind => "Forest Wind",
            SoundLayer::Stream => "Mountain Stream",
            SoundLayer::Fireplace => "Fireplace",
            SoundLayer::WhiteNoise => "White Noise",
            SoundLayer::PinkNoise => "Pink Noise",
            SoundLayer::BrownNoise => "Brown Noise",
        }
    }

    pub const fn short_label(self) -> &'static str {
        match self {
            SoundLayer::Ocean => "Ocean",
            SoundLayer::Rain => "Rain",
            SoundLayer::RoofRain => "Roof Rain",
            SoundLayer::TinRoofRain => "Tin Roof",
            SoundLayer::Thunder => "Thunder",
            SoundLayer::Wind => "Wind",
            SoundLayer::Stream => "Stream",
            SoundLayer::Fireplace => "Fireplace",
            SoundLayer::WhiteNoise => "White",
            SoundLayer::PinkNoise => "Pink",
            SoundLayer::BrownNoise => "Brown",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            SoundLayer::Ocean => "Rolling surf swells, crests, and receding shoreline foam",
            SoundLayer::Rain => "Open-air rainfall with crisp foreground droplet splashes",
            SoundLayer::RoofRain => "Cozy indoor rain with glass windowpane taps, shingled roof knocks & eaves drips",
            SoundLayer::TinRoofRain => "Rhythmic raindrop patter drumming on a resonant metal porch roof",
            SoundLayer::Thunder => "Rolling storm booms, branched sky cracks, and staggered horizon echoes",
            SoundLayer::Wind => "Sweeping gusts through canopy foliage without harsh whistling",
            SoundLayer::Stream => "Flowing creek water with subtle natural bubbles",
            SoundLayer::Fireplace => "Warm hearth flame roar with crisp ember crackles",
            SoundLayer::WhiteNoise => "Flat-spectrum noise for crisp acoustic masking",
            SoundLayer::PinkNoise => "Natural -3 dB/octave balanced noise (warm & even)",
            SoundLayer::BrownNoise => "Deep -6 dB/octave low-frequency rumble",
        }
    }

    pub const fn supports_samples(self) -> bool {
        !matches!(
            self,
            SoundLayer::WhiteNoise | SoundLayer::PinkNoise | SoundLayer::BrownNoise
        )
    }

    pub const fn key(self) -> &'static str {
        match self {
            SoundLayer::Ocean => "ocean",
            SoundLayer::Rain => "rain",
            SoundLayer::RoofRain => "roof_rain",
            SoundLayer::TinRoofRain => "tin_roof_rain",
            SoundLayer::Thunder => "thunder",
            SoundLayer::Wind => "wind",
            SoundLayer::Stream => "stream",
            SoundLayer::Fireplace => "fireplace",
            SoundLayer::WhiteNoise => "white_noise",
            SoundLayer::PinkNoise => "pink_noise",
            SoundLayer::BrownNoise => "brown_noise",
        }
    }

    pub fn from_key(k: &str) -> Option<Self> {
        match k {
            "ocean" => Some(SoundLayer::Ocean),
            "rain" => Some(SoundLayer::Rain),
            "roof_rain" => Some(SoundLayer::RoofRain),
            "tin_roof_rain" => Some(SoundLayer::TinRoofRain),
            "thunder" => Some(SoundLayer::Thunder),
            "wind" => Some(SoundLayer::Wind),
            "stream" => Some(SoundLayer::Stream),
            "fireplace" => Some(SoundLayer::Fireplace),
            "white_noise" => Some(SoundLayer::WhiteNoise),
            "pink_noise" => Some(SoundLayer::PinkNoise),
            "brown_noise" => Some(SoundLayer::BrownNoise),
            _ => None,
        }
    }
}

/// Curated soundscape and noise presets mixing one or more [`SoundLayer`]s.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SoundscapePreset {
    OceanWaves,
    SteadyRain,
    RainOnRoof,
    IndoorStorm,
    TinRoofRain,
    Thunderstorm,
    ForestBreeze,
    MountainStream,
    CozyFireplace,
    RainAndFireplace,
    WhiteNoise,
    PinkNoise,
    BrownNoise,
}

impl SoundscapePreset {
    pub const ALL: [SoundscapePreset; 13] = [
        SoundscapePreset::OceanWaves,
        SoundscapePreset::SteadyRain,
        SoundscapePreset::RainOnRoof,
        SoundscapePreset::IndoorStorm,
        SoundscapePreset::TinRoofRain,
        SoundscapePreset::Thunderstorm,
        SoundscapePreset::ForestBreeze,
        SoundscapePreset::MountainStream,
        SoundscapePreset::CozyFireplace,
        SoundscapePreset::RainAndFireplace,
        SoundscapePreset::WhiteNoise,
        SoundscapePreset::PinkNoise,
        SoundscapePreset::BrownNoise,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            SoundscapePreset::OceanWaves => "Ocean Waves",
            SoundscapePreset::SteadyRain => "Steady Rain",
            SoundscapePreset::RainOnRoof => "Rain on Roof",
            SoundscapePreset::IndoorStorm => "Indoor Storm",
            SoundscapePreset::TinRoofRain => "Tin Roof Rain",
            SoundscapePreset::Thunderstorm => "Thunderstorm",
            SoundscapePreset::ForestBreeze => "Forest Breeze",
            SoundscapePreset::MountainStream => "Mountain Stream",
            SoundscapePreset::CozyFireplace => "Cozy Fireplace",
            SoundscapePreset::RainAndFireplace => "Rain & Fire",
            SoundscapePreset::WhiteNoise => "White Noise",
            SoundscapePreset::PinkNoise => "Pink Noise",
            SoundscapePreset::BrownNoise => "Brown Noise",
        }
    }

    pub const fn key(self) -> &'static str {
        match self {
            SoundscapePreset::OceanWaves => "ocean_waves",
            SoundscapePreset::SteadyRain => "steady_rain",
            SoundscapePreset::RainOnRoof => "rain_on_roof",
            SoundscapePreset::IndoorStorm => "indoor_storm",
            SoundscapePreset::TinRoofRain => "tin_roof_rain",
            SoundscapePreset::Thunderstorm => "thunderstorm",
            SoundscapePreset::ForestBreeze => "forest_breeze",
            SoundscapePreset::MountainStream => "mountain_stream",
            SoundscapePreset::CozyFireplace => "cozy_fireplace",
            SoundscapePreset::RainAndFireplace => "rain_and_fireplace",
            SoundscapePreset::WhiteNoise => "white_noise",
            SoundscapePreset::PinkNoise => "pink_noise",
            SoundscapePreset::BrownNoise => "brown_noise",
        }
    }

    pub fn from_key(k: &str) -> Option<Self> {
        match k {
            "ocean_waves" => Some(SoundscapePreset::OceanWaves),
            "steady_rain" => Some(SoundscapePreset::SteadyRain),
            "rain_on_roof" => Some(SoundscapePreset::RainOnRoof),
            "indoor_storm" => Some(SoundscapePreset::IndoorStorm),
            "tin_roof_rain" => Some(SoundscapePreset::TinRoofRain),
            "thunderstorm" => Some(SoundscapePreset::Thunderstorm),
            "forest_breeze" => Some(SoundscapePreset::ForestBreeze),
            "mountain_stream" => Some(SoundscapePreset::MountainStream),
            "cozy_fireplace" => Some(SoundscapePreset::CozyFireplace),
            "rain_and_fireplace" => Some(SoundscapePreset::RainAndFireplace),
            "white_noise" => Some(SoundscapePreset::WhiteNoise),
            "pink_noise" => Some(SoundscapePreset::PinkNoise),
            "brown_noise" => Some(SoundscapePreset::BrownNoise),
            _ => None,
        }
    }

    pub const fn levels(self) -> [f32; SoundLayer::COUNT] {
        let mut lvl = [0.0f32; SoundLayer::COUNT];
        match self {
            SoundscapePreset::OceanWaves => {
                lvl[SoundLayer::Ocean as usize] = 1.0;
                lvl[SoundLayer::Wind as usize] = 0.16;
            }
            SoundscapePreset::SteadyRain => {
                lvl[SoundLayer::Rain as usize] = 1.0;
                lvl[SoundLayer::Wind as usize] = 0.14;
            }
            SoundscapePreset::RainOnRoof => {
                lvl[SoundLayer::RoofRain as usize] = 1.0;
                lvl[SoundLayer::Wind as usize] = 0.14;
            }
            SoundscapePreset::IndoorStorm => {
                lvl[SoundLayer::RoofRain as usize] = 0.90;
                lvl[SoundLayer::Thunder as usize] = 0.95;
                lvl[SoundLayer::Wind as usize] = 0.22;
            }
            SoundscapePreset::TinRoofRain => {
                lvl[SoundLayer::TinRoofRain as usize] = 1.0;
                lvl[SoundLayer::Thunder as usize] = 0.30;
                lvl[SoundLayer::Wind as usize] = 0.12;
            }
            SoundscapePreset::Thunderstorm => {
                lvl[SoundLayer::Rain as usize] = 0.85;
                lvl[SoundLayer::Thunder as usize] = 0.85;
                lvl[SoundLayer::Wind as usize] = 0.30;
            }
            SoundscapePreset::ForestBreeze => {
                lvl[SoundLayer::Wind as usize] = 0.90;
                lvl[SoundLayer::Stream as usize] = 0.32;
            }
            SoundscapePreset::MountainStream => {
                lvl[SoundLayer::Stream as usize] = 1.0;
                lvl[SoundLayer::Wind as usize] = 0.18;
            }
            SoundscapePreset::CozyFireplace => {
                lvl[SoundLayer::Fireplace as usize] = 1.0;
                lvl[SoundLayer::Wind as usize] = 0.10;
            }
            SoundscapePreset::RainAndFireplace => {
                lvl[SoundLayer::RoofRain as usize] = 0.72;
                lvl[SoundLayer::Fireplace as usize] = 0.78;
                lvl[SoundLayer::Thunder as usize] = 0.28;
            }
            SoundscapePreset::WhiteNoise => {
                lvl[SoundLayer::WhiteNoise as usize] = 1.0;
            }
            SoundscapePreset::PinkNoise => {
                lvl[SoundLayer::PinkNoise as usize] = 1.0;
            }
            SoundscapePreset::BrownNoise => {
                lvl[SoundLayer::BrownNoise as usize] = 1.0;
            }
        }
        lvl
    }

    /// Returns the preset matching `levels` within a small tolerance, if any.
    pub fn matching_preset(levels: &[f32; SoundLayer::COUNT]) -> Option<SoundscapePreset> {
        Self::ALL.into_iter().find(|p| {
            let target = p.levels();
            levels
                .iter()
                .zip(target.iter())
                .all(|(a, b)| (a - b).abs() <= 0.025)
        })
    }

    /// Human-readable summary of a layer mix (preset name if matched, else top layers).
    pub fn describe_mix(levels: &[f32; SoundLayer::COUNT]) -> String {
        if let Some(preset) = Self::matching_preset(levels) {
            return preset.label().to_string();
        }
        let mut active: Vec<(SoundLayer, f32)> = SoundLayer::ALL
            .into_iter()
            .filter_map(|layer| {
                let v = levels[layer as usize];
                (v > 0.015).then_some((layer, v))
            })
            .collect();
        if active.is_empty() {
            return "Silent".to_string();
        }
        active.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| (a.0 as usize).cmp(&(b.0 as usize)))
        });
        match active.len() {
            1 => active[0].0.label().to_string(),
            2 => format!("{} + {}", active[0].0.short_label(), active[1].0.short_label()),
            n => format!(
                "{} + {} +{}",
                active[0].0.short_label(),
                active[1].0.short_label(),
                n - 2
            ),
        }
    }
}

// ---------------------------------------------------------------- DSP primitives

#[derive(Clone, Copy, Default)]
pub(crate) struct OnePoleLp {
    z: f32,
}

impl OnePoleLp {
    #[inline]
    pub(crate) fn process(&mut self, input: f32, cutoff_hz: f32) -> f32 {
        let fc = cutoff_hz.clamp(1.0, SAMPLE_RATE as f32 * 0.48);
        let w = TAU * fc / SAMPLE_RATE as f32;
        let a = w / (1.0 + w);
        self.z += a * (input - self.z);
        self.z
    }
}

#[derive(Clone, Copy, Default)]
struct OnePoleHp {
    lp: OnePoleLp,
}

impl OnePoleHp {
    #[inline]
    fn process(&mut self, input: f32, cutoff_hz: f32) -> f32 {
        input - self.lp.process(input, cutoff_hz)
    }
}

/// Andrew Simper / Cytomic trapezoidal (TPT) state-variable filter:
/// unconditionally stable even under fast cutoff modulation.
#[derive(Clone, Copy, Default)]
struct TptSvf {
    ic1eq: f32,
    ic2eq: f32,
}

impl TptSvf {
    #[inline]
    fn process(&mut self, input: f32, cutoff_hz: f32, q: f32) -> (f32, f32, f32) {
        let fc = cutoff_hz.clamp(20.0, 18_000.0);
        let q = q.clamp(0.55, 10.0);
        let g = (std::f32::consts::PI * fc / SAMPLE_RATE as f32).tan();
        let k = 1.0 / q;
        let a1 = 1.0 / (1.0 + g * (g + k));
        let a2 = g * a1;
        let a3 = g * a2;
        let v3 = input - self.ic2eq;
        let v1 = a1 * self.ic1eq + a2 * v3;
        let v2 = self.ic2eq + a2 * self.ic1eq + a3 * v3;
        self.ic1eq = 2.0 * v1 - self.ic1eq;
        self.ic2eq = 2.0 * v2 - self.ic2eq;
        let high = input - k * v1 - v2;
        (v2, v1, high) // (low, band, high)
    }
}

/// Paul Kellet 7-pole pinking filter (-3 dB/oct).
#[derive(Clone, Copy, Default)]
struct PinkFilter {
    b0: f32,
    b1: f32,
    b2: f32,
    b3: f32,
    b4: f32,
    b5: f32,
    b6: f32,
}

impl PinkFilter {
    #[inline]
    fn process(&mut self, white: f32) -> f32 {
        self.b0 = 0.99886 * self.b0 + white * 0.0555179;
        self.b1 = 0.99332 * self.b1 + white * 0.0750759;
        self.b2 = 0.96900 * self.b2 + white * 0.153_852;
        self.b3 = 0.86650 * self.b3 + white * 0.3104856;
        self.b4 = 0.55000 * self.b4 + white * 0.5329522;
        self.b5 = -0.7616 * self.b5 - white * 0.0168980;
        let pink = self.b0 + self.b1 + self.b2 + self.b3 + self.b4 + self.b5 + self.b6 + white * 0.5362;
        self.b6 = white * 0.115926;
        pink * 0.15
    }
}

/// Leaky-integrator brown noise filter (-6 dB/oct) with gentle DC removal.
#[derive(Clone, Copy, Default)]
struct BrownFilter {
    state: f32,
    hp: OnePoleHp,
}

impl BrownFilter {
    #[inline]
    fn process(&mut self, white: f32) -> f32 {
        self.state = ((self.state + white * 0.028) * 0.9965).clamp(-1.5, 1.5);
        self.hp.process(self.state, 24.0)
    }
}

// ---------------------------------------------------------------- Layer DSP states

#[derive(Clone, Copy)]
struct OceanWave {
    phase: f32,
    period_s: f32,
    strength: f32,
    stereo_lag: f32,
}

impl OceanWave {
    fn random(rng: &mut Rng, initial_phase: f32) -> Self {
        OceanWave {
            phase: initial_phase.rem_euclid(1.0),
            period_s: rng.range_f32(5.5, 15.0),
            strength: rng.range_f32(0.55, 1.0),
            stereo_lag: rng.range_f32(-0.08, 0.08),
        }
    }

    #[inline]
    fn step(&mut self, rng: &mut Rng, intensity: f32) {
        let speed_scale = 0.80 + 0.45 * intensity;
        self.phase += speed_scale / (self.period_s * SAMPLE_RATE as f32);
        if self.phase >= 1.0 {
            self.phase -= 1.0;
            self.period_s = rng.range_f32(5.5, 15.0);
            self.strength = rng.range_f32(0.55, 1.0);
            self.stereo_lag = rng.range_f32(-0.08, 0.08);
        }
    }

    #[inline]
    fn swell_at(p: f32) -> f32 {
        let crest = 0.38f32;
        if p < crest {
            let x = p / crest;
            (0.5 - 0.5 * (std::f32::consts::PI * x).cos()).powf(1.3)
        } else {
            let x = (p - crest) / (1.0 - crest);
            (0.5 + 0.5 * (std::f32::consts::PI * x).cos()).powf(1.8)
        }
    }

    #[inline]
    fn foam_at(p: f32) -> f32 {
        let w = (p - 0.25).rem_euclid(1.0);
        if w > 0.58 {
            return 0.0;
        }
        let u = w / 0.58;
        if u < 0.20 {
            let x = u / 0.20;
            0.5 - 0.5 * (std::f32::consts::PI * x).cos()
        } else {
            let x = (u - 0.20) / 0.80;
            (0.5 + 0.5 * (std::f32::consts::PI * x).cos()).powf(1.6)
        }
    }

    #[inline]
    fn envelopes(&self) -> (f32, f32, f32, f32) {
        let pl = self.phase;
        let pr = (self.phase + self.stereo_lag).rem_euclid(1.0);
        (
            Self::swell_at(pl) * self.strength,
            Self::swell_at(pr) * self.strength,
            Self::foam_at(pl) * self.strength,
            Self::foam_at(pr) * self.strength,
        )
    }
}

struct OceanState {
    waves: [OceanWave; 3],
    pink_l: PinkFilter,
    pink_r: PinkFilter,
    brown_l: BrownFilter,
    brown_r: BrownFilter,
    bed_lp_l: OnePoleLp,
    bed_lp_r: OnePoleLp,
    swell_svf_l: TptSvf,
    swell_svf_r: TptSvf,
    foam_svf_l: TptSvf,
    foam_svf_r: TptSvf,
}

impl OceanState {
    fn new(rng: &mut Rng) -> Self {
        OceanState {
            waves: [
                OceanWave::random(rng, 0.08),
                OceanWave::random(rng, 0.41),
                OceanWave::random(rng, 0.74),
            ],
            pink_l: PinkFilter::default(),
            pink_r: PinkFilter::default(),
            brown_l: BrownFilter::default(),
            brown_r: BrownFilter::default(),
            bed_lp_l: OnePoleLp::default(),
            bed_lp_r: OnePoleLp::default(),
            swell_svf_l: TptSvf::default(),
            swell_svf_r: TptSvf::default(),
            foam_svf_l: TptSvf::default(),
            foam_svf_r: TptSvf::default(),
        }
    }

    fn reseed_phases(&mut self, rng: &mut Rng) {
        let p0 = rng.f32();
        let p1 = rng.f32();
        let p2 = rng.f32();
        self.waves = [
            OceanWave::random(rng, p0),
            OceanWave::random(rng, p1),
            OceanWave::random(rng, p2),
        ];
    }

    #[inline]
    fn next_frame(&mut self, rng: &mut Rng, intensity: f32) -> (f32, f32) {
        let mut swell_l = 0.0f32;
        let mut swell_r = 0.0f32;
        let mut foam_l = 0.0f32;
        let mut foam_r = 0.0f32;

        for w in &mut self.waves {
            w.step(rng, intensity);
            let (sl, sr, fl, fr) = w.envelopes();
            swell_l += sl;
            swell_r += sr;
            foam_l += fl;
            foam_r += fr;
        }
        swell_l = (swell_l * 0.48).min(1.15);
        swell_r = (swell_r * 0.48).min(1.15);
        foam_l = (foam_l * 0.48).min(1.15);
        foam_r = (foam_r * 0.48).min(1.15);

        let wl = rng.signed_f32();
        let wr = rng.signed_f32();
        let pl = self.pink_l.process(wl);
        let pr = self.pink_r.process(wr);
        let bl = self.brown_l.process(wl);
        let br = self.brown_r.process(wr);

        let bed_fc = 110.0 + 110.0 * intensity;
        let bed_l = self.bed_lp_l.process(bl * 0.72 + pl * 0.28, bed_fc) * (0.28 + 0.14 * intensity);
        let bed_r = self.bed_lp_r.process(br * 0.72 + pr * 0.28, bed_fc) * (0.28 + 0.14 * intensity);

        let swell_fc_l = 140.0 + (320.0 + 480.0 * intensity) * swell_l;
        let swell_fc_r = 140.0 + (320.0 + 480.0 * intensity) * swell_r;
        let (sw_l, _, _) = self.swell_svf_l.process(pl * 0.58 + bl * 0.52, swell_fc_l, 0.72);
        let (sw_r, _, _) = self.swell_svf_r.process(pr * 0.58 + br * 0.52, swell_fc_r, 0.72);

        let foam_fc_l = 900.0 + (2200.0 + 2800.0 * intensity) * foam_l;
        let foam_fc_r = 900.0 + (2200.0 + 2800.0 * intensity) * foam_r;
        let (_, fm_l, _) = self.foam_svf_l.process(pl * 0.68 + wl * 0.22, foam_fc_l, 0.65);
        let (_, fm_r, _) = self.foam_svf_r.process(pr * 0.68 + wr * 0.22, foam_fc_r, 0.65);

        let out_l = bed_l + sw_l * (0.26 + 0.68 * swell_l) + fm_l * (0.04 + 0.44 * foam_l);
        let out_r = bed_r + sw_r * (0.26 + 0.68 * swell_r) + fm_r * (0.04 + 0.44 * foam_r);
        (out_l * 0.68, out_r * 0.68)
    }
}

#[derive(Clone, Copy, Default)]
struct Raindrop {
    active: bool,
    phase: f32,
    freq_hz: f32,
    glide_rate: f32,
    env: f32,
    decay_mul: f32,
    amp: f32,
    pan_l: f32,
    pan_r: f32,
    tone_mix: f32,
}

struct RainState {
    pink_l: PinkFilter,
    pink_r: PinkFilter,
    hp_l: OnePoleHp,
    hp_r: OnePoleHp,
    svf_l: TptSvf,
    svf_r: TptSvf,
    lfo_a: f32,
    lfo_b: f32,
    drops: [Raindrop; 24],
    drop_cursor: usize,
}

impl RainState {
    fn new(rng: &mut Rng) -> Self {
        RainState {
            pink_l: PinkFilter::default(),
            pink_r: PinkFilter::default(),
            hp_l: OnePoleHp::default(),
            hp_r: OnePoleHp::default(),
            svf_l: TptSvf::default(),
            svf_r: TptSvf::default(),
            lfo_a: rng.f32(),
            lfo_b: rng.f32(),
            drops: [Raindrop::default(); 24],
            drop_cursor: 0,
        }
    }

    fn reseed_phases(&mut self, rng: &mut Rng) {
        self.lfo_a = rng.f32();
        self.lfo_b = rng.f32();
    }

    #[inline]
    fn next_frame(&mut self, rng: &mut Rng, intensity: f32) -> (f32, f32) {
        let sr = SAMPLE_RATE as f32;
        self.lfo_a = (self.lfo_a + 0.09 / sr) % 1.0;
        self.lfo_b = (self.lfo_b + 0.14 / sr) % 1.0;

        let swell_l = 0.88 + 0.12 * (self.lfo_a * TAU).sin() * (self.lfo_b * TAU).cos();
        let swell_r = 0.88 + 0.12 * ((self.lfo_a + 0.22) * TAU).sin() * ((self.lfo_b + 0.37) * TAU).cos();

        let wl = rng.signed_f32();
        let wr = rng.signed_f32();
        let raw_l = self.pink_l.process(wl) * 0.65 + wl * 0.14;
        let raw_r = self.pink_r.process(wr) * 0.65 + wr * 0.14;

        let hp_l = self.hp_l.process(raw_l, 320.0);
        let hp_r = self.hp_r.process(raw_r, 320.0);

        let cut = 2000.0 + intensity * 4800.0;
        let (sheet_l, _, _) = self.svf_l.process(hp_l, cut, 0.65);
        let (sheet_r, _, _) = self.svf_r.process(hp_r, cut, 0.65);

        let rate = 24.0 + intensity * 105.0;
        if rng.f32() < (rate / sr) {
            let idx = self.drop_cursor;
            self.drop_cursor = (idx + 1) % self.drops.len();
            let big_drop = rng.chance(0.28);
            let dur_s = if big_drop {
                rng.range_f32(0.008, 0.018)
            } else {
                rng.range_f32(0.004, 0.014)
            };
            let f0 = if big_drop {
                rng.range_f32(480.0, 1500.0)
            } else {
                rng.range_f32(550.0, 4200.0)
            };
            let pan = rng.range_f32(-0.85, 0.85);
            let angle = (pan + 1.0) * 0.25 * std::f32::consts::PI;
            self.drops[idx] = Raindrop {
                active: true,
                phase: 0.0,
                freq_hz: f0,
                glide_rate: if big_drop { (f0 * 0.24) / (dur_s * sr) } else { 0.0 },
                env: 1.0,
                decay_mul: (0.001f32).powf(1.0 / (dur_s * sr)),
                amp: rng.range_f32(0.10, 0.28) * (0.72 + 0.35 * intensity),
                pan_l: angle.cos(),
                pan_r: angle.sin(),
                tone_mix: if big_drop { rng.range_f32(0.58, 0.82) } else { rng.range_f32(0.42, 0.74) },
            };
        }

        let mut drops_l = 0.0f32;
        let mut drops_r = 0.0f32;
        for d in &mut self.drops {
            if !d.active {
                continue;
            }
            d.freq_hz += d.glide_rate;
            d.phase = (d.phase + d.freq_hz / sr) % 1.0;
            let ping = (d.phase * TAU).sin();
            let click = rng.signed_f32();
            let sig = (ping * d.tone_mix + click * (1.0 - d.tone_mix)) * d.env * d.amp;
            drops_l += sig * d.pan_l;
            drops_r += sig * d.pan_r;
            d.env *= d.decay_mul;
            if d.env < 0.002 {
                d.active = false;
            }
        }

        let sheet_gain = 0.24 + 0.18 * intensity;
        (
            sheet_l * sheet_gain * swell_l + drops_l,
            sheet_r * sheet_gain * swell_r + drops_r,
        )
    }
}

#[derive(Clone, Copy, Default)]
struct WindowTap {
    active: bool,
    phase1: f32,
    phase2: f32,
    inc1: f32,
    inc2: f32,
    env: f32,
    decay_mul: f32,
    splash_env: f32,
    splash_decay: f32,
    amp: f32,
    pan_l: f32,
    pan_r: f32,
}

#[derive(Clone, Copy, Default)]
struct RoofKnock {
    active: bool,
    phase1: f32,
    phase2: f32,
    inc1: f32,
    inc2: f32,
    env: f32,
    decay_mul: f32,
    amp: f32,
    pan_l: f32,
    pan_r: f32,
}

#[derive(Clone, Copy, Default)]
struct GutterDrip {
    active: bool,
    phase: f32,
    freq_hz: f32,
    glide_rate: f32,
    env: f32,
    decay_mul: f32,
    amp: f32,
    pan_l: f32,
    pan_r: f32,
}

/// Cozy indoor rain perspective: warm muffled exterior rain wash behind
/// distinct glass windowpane taps (with gust clusters), hollow shingled roof knocks,
/// and occasional eaves/gutter water drips.
struct RoofRainState {
    pink_l: PinkFilter,
    pink_r: PinkFilter,
    brown_l: BrownFilter,
    brown_r: BrownFilter,
    hp_l: OnePoleHp,
    hp_r: OnePoleHp,
    wash_svf_l: TptSvf,
    wash_svf_r: TptSvf,
    lfo_a: f32,
    lfo_b: f32,
    prev_click: f32,
    taps: [WindowTap; 20],
    tap_cursor: usize,
    cluster_left: u8,
    cluster_delay_samples: usize,
    cluster_pan: f32,
    knocks: [RoofKnock; 12],
    knock_cursor: usize,
    drips: [GutterDrip; 8],
    drip_cursor: usize,
}

impl RoofRainState {
    fn new(rng: &mut Rng) -> Self {
        RoofRainState {
            pink_l: PinkFilter::default(),
            pink_r: PinkFilter::default(),
            brown_l: BrownFilter::default(),
            brown_r: BrownFilter::default(),
            hp_l: OnePoleHp::default(),
            hp_r: OnePoleHp::default(),
            wash_svf_l: TptSvf::default(),
            wash_svf_r: TptSvf::default(),
            lfo_a: rng.f32(),
            lfo_b: rng.f32(),
            prev_click: 0.0,
            taps: [WindowTap::default(); 20],
            tap_cursor: 0,
            cluster_left: 0,
            cluster_delay_samples: 0,
            cluster_pan: 0.0,
            knocks: [RoofKnock::default(); 12],
            knock_cursor: 0,
            drips: [GutterDrip::default(); 8],
            drip_cursor: 0,
        }
    }

    fn reseed_phases(&mut self, rng: &mut Rng) {
        self.lfo_a = rng.f32();
        self.lfo_b = rng.f32();
        self.cluster_left = 0;
    }

    #[inline]
    fn spawn_tap(&mut self, rng: &mut Rng, intensity: f32, pan: f32) {
        let sr = SAMPLE_RATE as f32;
        let idx = self.tap_cursor;
        self.tap_cursor = (idx + 1) % self.taps.len();
        let dur_s = rng.range_f32(0.008, 0.026);
        let f1 = rng.range_f32(650.0, 2350.0);
        let angle = (pan.clamp(-0.88, 0.88) + 1.0) * 0.25 * std::f32::consts::PI;
        self.taps[idx] = WindowTap {
            active: true,
            phase1: 0.0,
            phase2: 0.0,
            inc1: f1 / sr,
            inc2: (f1 * 1.72) / sr,
            env: 1.0,
            decay_mul: (0.001f32).powf(1.0 / (dur_s * sr)),
            splash_env: 1.0,
            splash_decay: (0.001f32).powf(1.0 / (0.0012 * sr)),
            amp: rng.range_f32(0.16, 0.38) * (0.75 + 0.35 * intensity),
            pan_l: angle.cos(),
            pan_r: angle.sin(),
        };
    }

    #[inline]
    fn next_frame(&mut self, rng: &mut Rng, intensity: f32) -> (f32, f32) {
        let sr = SAMPLE_RATE as f32;
        self.lfo_a = (self.lfo_a + 0.08 / sr) % 1.0;
        self.lfo_b = (self.lfo_b + 0.13 / sr) % 1.0;
        let swell_l = 0.86 + 0.14 * (self.lfo_a * TAU).sin();
        let swell_r = 0.86 + 0.14 * ((self.lfo_b + 0.28) * TAU).cos();

        let wl = rng.signed_f32();
        let wr = rng.signed_f32();
        let raw_l = self.pink_l.process(wl) * 0.72 + self.brown_l.process(wl) * 0.42;
        let raw_r = self.pink_r.process(wr) * 0.72 + self.brown_r.process(wr) * 0.42;
        let hp_l = self.hp_l.process(raw_l, 95.0);
        let hp_r = self.hp_r.process(raw_r, 95.0);
        let wash_fc = 520.0 + 1150.0 * intensity;
        let (wash_l, _, _) = self.wash_svf_l.process(hp_l, wash_fc, 0.62);
        let (wash_r, _, _) = self.wash_svf_r.process(hp_r, wash_fc, 0.62);
        let wash_gain = 0.15 + 0.13 * intensity;

        // Glass windowpane taps + gust clusters against the same pane.
        let tap_rate = 7.0 + 34.0 * intensity;
        if rng.f32() < (tap_rate / sr) {
            let pan = rng.range_f32(-0.82, 0.82);
            self.spawn_tap(rng, intensity, pan);
            if self.cluster_left == 0 && rng.chance(0.35) {
                self.cluster_left = rng.range_usize(1, 4) as u8;
                self.cluster_pan = pan;
                self.cluster_delay_samples = (rng.range_f32(0.030, 0.135) * sr) as usize;
            }
        }
        if self.cluster_left > 0 {
            if self.cluster_delay_samples == 0 {
                let pan = self.cluster_pan + rng.range_f32(-0.15, 0.15);
                self.spawn_tap(rng, intensity, pan);
                self.cluster_left -= 1;
                if self.cluster_left > 0 {
                    self.cluster_delay_samples = (rng.range_f32(0.030, 0.135) * sr) as usize;
                }
            } else {
                self.cluster_delay_samples -= 1;
            }
        }

        // Shingled roof-deck knocks overhead.
        let knock_rate = 5.0 + 26.0 * intensity;
        if rng.f32() < (knock_rate / sr) {
            let idx = self.knock_cursor;
            self.knock_cursor = (idx + 1) % self.knocks.len();
            let dur_s = rng.range_f32(0.014, 0.038);
            let f1 = rng.range_f32(180.0, 540.0);
            let pan = rng.range_f32(-0.45, 0.45);
            let angle = (pan + 1.0) * 0.25 * std::f32::consts::PI;
            self.knocks[idx] = RoofKnock {
                active: true,
                phase1: 0.0,
                phase2: 0.0,
                inc1: f1 / sr,
                inc2: (f1 * 1.48) / sr,
                env: 1.0,
                decay_mul: (0.001f32).powf(1.0 / (dur_s * sr)),
                amp: rng.range_f32(0.14, 0.32) * (0.75 + 0.35 * intensity),
                pan_l: angle.cos(),
                pan_r: angle.sin(),
            };
        }

        // Eaves / gutter water drips at the edges of the stereo field.
        let drip_rate = 1.2 + 3.8 * intensity;
        if rng.f32() < (drip_rate / sr) {
            let idx = self.drip_cursor;
            self.drip_cursor = (idx + 1) % self.drips.len();
            let dur_s = rng.range_f32(0.018, 0.042);
            let f0 = rng.range_f32(500.0, 1500.0);
            let side = if rng.chance(0.5) { 1.0 } else { -1.0 };
            let pan = side * rng.range_f32(0.35, 0.85);
            let angle = (pan + 1.0) * 0.25 * std::f32::consts::PI;
            self.drips[idx] = GutterDrip {
                active: true,
                phase: 0.0,
                freq_hz: f0,
                glide_rate: (f0 * 0.30) / (dur_s * sr),
                env: 1.0,
                decay_mul: (0.001f32).powf(1.0 / (dur_s * sr)),
                amp: rng.range_f32(0.09, 0.18),
                pan_l: angle.cos(),
                pan_r: angle.sin(),
            };
        }

        let click_raw = rng.signed_f32();
        let click_hp = (click_raw - self.prev_click) * 0.5;
        self.prev_click = click_raw;

        let mut fg_l = 0.0f32;
        let mut fg_r = 0.0f32;

        for t in &mut self.taps {
            if !t.active {
                continue;
            }
            t.phase1 = (t.phase1 + t.inc1) % 1.0;
            t.phase2 = (t.phase2 + t.inc2) % 1.0;
            let body = ((t.phase1 * TAU).sin() * 0.68 + (t.phase2 * TAU).sin() * 0.32 * t.env) * t.env;
            let splash = click_hp * t.splash_env * 0.55;
            let sig = (body + splash) * t.amp;
            fg_l += sig * t.pan_l;
            fg_r += sig * t.pan_r;
            t.env *= t.decay_mul;
            t.splash_env *= t.splash_decay;
            if t.env < 0.002 {
                t.active = false;
            }
        }

        for k in &mut self.knocks {
            if !k.active {
                continue;
            }
            k.phase1 = (k.phase1 + k.inc1) % 1.0;
            k.phase2 = (k.phase2 + k.inc2) % 1.0;
            let sig = ((k.phase1 * TAU).sin() * 0.78 + (k.phase2 * TAU).sin() * 0.22 * k.env) * k.env * k.amp;
            fg_l += sig * k.pan_l;
            fg_r += sig * k.pan_r;
            k.env *= k.decay_mul;
            if k.env < 0.002 {
                k.active = false;
            }
        }

        for d in &mut self.drips {
            if !d.active {
                continue;
            }
            d.freq_hz += d.glide_rate;
            d.phase = (d.phase + d.freq_hz / sr) % 1.0;
            let sig = (d.phase * TAU).sin() * d.env * d.amp;
            fg_l += sig * d.pan_l;
            fg_r += sig * d.pan_r;
            d.env *= d.decay_mul;
            if d.env < 0.002 {
                d.active = false;
            }
        }

        (
            wash_l * wash_gain * swell_l + fg_l,
            wash_r * wash_gain * swell_r + fg_r,
        )
    }
}

#[derive(Clone, Copy, Default)]
struct TinDrop {
    active: bool,
    phase1: f32,
    phase2: f32,
    inc1: f32,
    inc2: f32,
    env: f32,
    decay_mul: f32,
    splash_env: f32,
    splash_decay: f32,
    amp: f32,
    pan_l: f32,
    pan_r: f32,
}

/// Rhythmic raindrop patter drumming on a resonant metal porch roof.
struct TinRoofRainState {
    pink_l: PinkFilter,
    pink_r: PinkFilter,
    res1_l: TptSvf,
    res1_r: TptSvf,
    res2_l: TptSvf,
    res2_r: TptSvf,
    res3_l: TptSvf,
    res3_r: TptSvf,
    hp_l: OnePoleHp,
    hp_r: OnePoleHp,
    wash_svf_l: TptSvf,
    wash_svf_r: TptSvf,
    prev_click: f32,
    drops: [TinDrop; 24],
    cursor: usize,
}

impl TinRoofRainState {
    fn new() -> Self {
        TinRoofRainState {
            pink_l: PinkFilter::default(),
            pink_r: PinkFilter::default(),
            res1_l: TptSvf::default(),
            res1_r: TptSvf::default(),
            res2_l: TptSvf::default(),
            res2_r: TptSvf::default(),
            res3_l: TptSvf::default(),
            res3_r: TptSvf::default(),
            hp_l: OnePoleHp::default(),
            hp_r: OnePoleHp::default(),
            wash_svf_l: TptSvf::default(),
            wash_svf_r: TptSvf::default(),
            prev_click: 0.0,
            drops: [TinDrop::default(); 24],
            cursor: 0,
        }
    }

    #[inline]
    fn next_frame(&mut self, rng: &mut Rng, intensity: f32) -> (f32, f32) {
        let sr = SAMPLE_RATE as f32;
        let wl = rng.signed_f32();
        let wr = rng.signed_f32();
        let src_l = self.pink_l.process(wl) * 0.72 + wl * 0.16;
        let src_r = self.pink_r.process(wr) * 0.72 + wr * 0.16;

        let (_, r1_l, _) = self.res1_l.process(src_l, 320.0, 1.9);
        let (_, r1_r, _) = self.res1_r.process(src_r, 320.0, 1.9);
        let (_, r2_l, _) = self.res2_l.process(src_l, 780.0, 2.1);
        let (_, r2_r, _) = self.res2_r.process(src_r, 780.0, 2.1);
        let (_, r3_l, _) = self.res3_l.process(src_l, 1550.0, 2.3);
        let (_, r3_r, _) = self.res3_r.process(src_r, 1550.0, 2.3);

        let drum_bed_gain = 0.14 + 0.10 * intensity;
        let drum_l = (r1_l * 0.45 + r2_l * 0.35 + r3_l * 0.25) * drum_bed_gain;
        let drum_r = (r1_r * 0.45 + r2_r * 0.35 + r3_r * 0.25) * drum_bed_gain;

        let hp_l = self.hp_l.process(src_l, 180.0);
        let hp_r = self.hp_r.process(src_r, 180.0);
        let (porch_l, _, _) = self.wash_svf_l.process(hp_l, 800.0 + 2200.0 * intensity, 0.65);
        let (porch_r, _, _) = self.wash_svf_r.process(hp_r, 800.0 + 2200.0 * intensity, 0.65);
        let porch_gain = 0.10 + 0.08 * intensity;

        let rate = 22.0 + 88.0 * intensity;
        if rng.f32() < (rate / sr) {
            let idx = self.cursor;
            self.cursor = (idx + 1) % self.drops.len();
            let heavy = rng.chance(0.12);
            let dur_s = if heavy {
                rng.range_f32(0.010, 0.018)
            } else {
                rng.range_f32(0.005, 0.014)
            };
            let f1 = if heavy {
                rng.range_f32(450.0, 850.0)
            } else {
                rng.range_f32(750.0, 2600.0)
            };
            let pan = rng.range_f32(-0.85, 0.85);
            let angle = (pan + 1.0) * 0.25 * std::f32::consts::PI;
            self.drops[idx] = TinDrop {
                active: true,
                phase1: 0.0,
                phase2: 0.0,
                inc1: f1 / sr,
                inc2: (f1 * 1.58) / sr,
                env: 1.0,
                decay_mul: (0.001f32).powf(1.0 / (dur_s * sr)),
                splash_env: 1.0,
                splash_decay: (0.001f32).powf(1.0 / (0.0015 * sr)),
                amp: if heavy {
                    rng.range_f32(0.26, 0.38)
                } else {
                    rng.range_f32(0.16, 0.32)
                } * (0.75 + 0.35 * intensity),
                pan_l: angle.cos(),
                pan_r: angle.sin(),
            };
        }

        let click_raw = rng.signed_f32();
        let click_hp = (click_raw - self.prev_click) * 0.5;
        self.prev_click = click_raw;

        let mut drops_l = 0.0f32;
        let mut drops_r = 0.0f32;
        for d in &mut self.drops {
            if !d.active {
                continue;
            }
            d.phase1 = (d.phase1 + d.inc1) % 1.0;
            d.phase2 = (d.phase2 + d.inc2) % 1.0;
            let ping = ((d.phase1 * TAU).sin() * 0.64 + (d.phase2 * TAU).sin() * 0.36 * d.env) * d.env;
            let sig = (ping + click_hp * d.splash_env * 0.45) * d.amp;
            drops_l += sig * d.pan_l;
            drops_r += sig * d.pan_r;
            d.env *= d.decay_mul;
            d.splash_env *= d.splash_decay;
            if d.env < 0.002 {
                d.active = false;
            }
        }

        (
            drum_l + porch_l * porch_gain + drops_l,
            drum_r + porch_r * porch_gain + drops_r,
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum BurstStage {
    #[default]
    Off,
    Waiting,
    Attack,
    Decay,
}

#[derive(Clone, Copy, Default)]
struct ThunderBurst {
    stage: BurstStage,
    delay_samples: usize,
    env: f32,
    attack_inc: f32,
    decay_mul: f32,
    peak: f32,
    crack_gain: f32,
    mid_fc: f32,
    low_fc: f32,
    pan_l: f32,
    pan_r: f32,
}

struct ThunderState {
    brown_l: BrownFilter,
    brown_r: BrownFilter,
    pink_l: PinkFilter,
    pink_r: PinkFilter,
    bed_lp_l: OnePoleLp,
    bed_lp_r: OnePoleLp,
    mid_svf_l: TptSvf,
    mid_svf_r: TptSvf,
    low_svf_l: TptSvf,
    low_svf_r: TptSvf,
    flutter_val: f32,
    flutter_target: f32,
    flutter_samples_left: usize,
    bursts: [ThunderBurst; 6],
    next_trigger_samples: usize,
}

impl ThunderState {
    fn new(rng: &mut Rng) -> Self {
        let initial_samples = (rng.range_f32(0.15, 0.55) * SAMPLE_RATE as f32) as usize;
        ThunderState {
            brown_l: BrownFilter::default(),
            brown_r: BrownFilter::default(),
            pink_l: PinkFilter::default(),
            pink_r: PinkFilter::default(),
            bed_lp_l: OnePoleLp::default(),
            bed_lp_r: OnePoleLp::default(),
            mid_svf_l: TptSvf::default(),
            mid_svf_r: TptSvf::default(),
            low_svf_l: TptSvf::default(),
            low_svf_r: TptSvf::default(),
            flutter_val: 0.85,
            flutter_target: 0.90,
            flutter_samples_left: (0.04 * SAMPLE_RATE as f32) as usize,
            bursts: [ThunderBurst::default(); 6],
            next_trigger_samples: initial_samples,
        }
    }

    fn reseed_timing(&mut self, rng: &mut Rng) {
        self.next_trigger_samples = (rng.range_f32(0.15, 0.55) * SAMPLE_RATE as f32) as usize;
    }

    /// Schedules an immediate strike whenever Thunder is enabled from silence.
    fn notify_activated(&mut self, rng: &mut Rng) {
        let any_active = self.bursts.iter().any(|b| b.stage != BurstStage::Off);
        let soon = (0.55 * SAMPLE_RATE as f32) as usize;
        if !any_active && self.next_trigger_samples > soon {
            self.next_trigger_samples = (rng.range_f32(0.15, 0.55) * SAMPLE_RATE as f32) as usize;
        }
    }

    fn spawn_roll(&mut self, rng: &mut Rng, intensity: f32) {
        let sr = SAMPLE_RATE as f32;
        let base_pan = rng.range_f32(-0.50, 0.50);
        let count = rng.range_usize(4, 7);
        let mut delay_s = 0.0f32;

        for i in 0..self.bursts.len() {
            if i >= count {
                self.bursts[i].stage = BurstStage::Off;
                continue;
            }
            if i > 0 {
                delay_s += rng.range_f32(0.25, 0.95);
            }
            let att_s = if i == 0 {
                rng.range_f32(0.015, 0.065) * (1.25 - 0.55 * intensity)
            } else {
                rng.range_f32(0.060, 0.180)
            };
            let dec_s = if i == 0 {
                rng.range_f32(2.8, 5.2)
            } else {
                rng.range_f32(2.2, 4.8)
            };
            let echo_falloff = match i {
                0 => 1.0,
                1 => rng.range_f32(0.65, 0.92),
                2 => rng.range_f32(0.45, 0.72),
                3 => rng.range_f32(0.32, 0.56),
                4 => rng.range_f32(0.22, 0.42),
                _ => rng.range_f32(0.14, 0.30),
            };
            let pan = (base_pan + rng.range_f32(-0.45, 0.45)).clamp(-0.88, 0.88);
            let angle = (pan + 1.0) * 0.25 * std::f32::consts::PI;
            let mid_fc = if i == 0 {
                (420.0 + 580.0 * intensity + rng.range_f32(-60.0, 150.0)).clamp(180.0, 1150.0)
            } else {
                rng.range_f32(260.0, 520.0 + 180.0 * intensity)
            };
            let low_fc = if i == 0 {
                (140.0 + 130.0 * intensity).clamp(55.0, 280.0)
            } else {
                rng.range_f32(65.0, 150.0 + 55.0 * intensity)
            };
            let crack_gain = if i == 0 {
                rng.range_f32(0.75, 1.15) * (0.55 + 0.55 * intensity)
            } else {
                rng.range_f32(0.35, 0.65) * (0.60 + 0.40 * intensity)
            };
            self.bursts[i] = ThunderBurst {
                stage: if delay_s <= 0.001 { BurstStage::Attack } else { BurstStage::Waiting },
                delay_samples: (delay_s * sr) as usize,
                env: 0.0,
                attack_inc: 1.0 / (att_s * sr).max(1.0),
                decay_mul: (0.001f32).powf(1.0 / (dec_s * sr).max(1.0)),
                peak: echo_falloff * rng.range_f32(0.80, 1.08) * (0.78 + 0.35 * intensity),
                crack_gain,
                mid_fc,
                low_fc,
                pan_l: angle.cos(),
                pan_r: angle.sin(),
            };
        }
    }

    #[inline]
    fn next_frame(&mut self, rng: &mut Rng, intensity: f32) -> (f32, f32) {
        let sr = SAMPLE_RATE as f32;
        if self.next_trigger_samples == 0 {
            self.spawn_roll(rng, intensity);
            let min_w = 7.0 - 4.0 * intensity;
            let max_w = 15.0 - 7.5 * intensity;
            let wait_s = rng.range_f32(min_w, max_w);
            self.next_trigger_samples = (wait_s * sr) as usize;
        } else {
            self.next_trigger_samples -= 1;
        }

        if self.flutter_samples_left == 0 {
            self.flutter_target = rng.range_f32(0.35, 1.35);
            self.flutter_samples_left = (rng.range_f32(0.031, 0.071) * sr) as usize;
        } else {
            self.flutter_samples_left -= 1;
        }
        self.flutter_val += (self.flutter_target - self.flutter_val) * (1.0 / (0.015 * sr));

        let mut boom_l = 0.0f32;
        let mut boom_r = 0.0f32;
        let mut crack_l = 0.0f32;
        let mut crack_r = 0.0f32;
        let mut mid_fc_acc = 0.0f32;
        let mut low_fc_acc = 0.0f32;
        let mut env_weight = 0.0f32;

        for b in &mut self.bursts {
            match b.stage {
                BurstStage::Off => continue,
                BurstStage::Waiting => {
                    if b.delay_samples == 0 {
                        b.stage = BurstStage::Attack;
                    } else {
                        b.delay_samples -= 1;
                    }
                    continue;
                }
                BurstStage::Attack => {
                    b.env += b.attack_inc;
                    if b.env >= 1.0 {
                        b.env = 1.0;
                        b.stage = BurstStage::Decay;
                    }
                }
                BurstStage::Decay => {
                    b.env *= b.decay_mul;
                    if b.env < 0.0015 {
                        b.stage = BurstStage::Off;
                        continue;
                    }
                }
            }
            let shaped = b.env.powf(0.65);
            let a = shaped * b.peak;
            let c = a * b.crack_gain;
            boom_l += a * b.pan_l;
            boom_r += a * b.pan_r;
            crack_l += c * b.pan_l;
            crack_r += c * b.pan_r;
            mid_fc_acc += b.mid_fc * a;
            low_fc_acc += b.low_fc * a;
            env_weight += a;
        }

        let wl = rng.signed_f32();
        let wr = rng.signed_f32();
        let pl = self.pink_l.process(wl);
        let pr = self.pink_r.process(wr);
        let bl = self.brown_l.process(wl);
        let br = self.brown_r.process(wr);

        let horizon_fc = 220.0 + 260.0 * intensity;
        let bed_level = 0.08 + 0.06 * intensity;
        let bed_l = self.bed_lp_l.process(bl, horizon_fc) * bed_level;
        let bed_r = self.bed_lp_r.process(br, horizon_fc) * bed_level;

        let (active_mid_fc, active_low_fc) = if env_weight > 0.001 {
            (
                (mid_fc_acc / env_weight).clamp(180.0, 1150.0),
                (low_fc_acc / env_weight).clamp(55.0, 280.0),
            )
        } else {
            (380.0, 130.0)
        };

        // Band 1: phone-speaker-audible mid-low thunder crack and branched roll (180..1150 Hz).
        let mid_src_l = pl * 0.95 + wl * 0.30;
        let mid_src_r = pr * 0.95 + wr * 0.30;
        let (ml_lp, ml_bp, _) = self.mid_svf_l.process(mid_src_l, active_mid_fc, 0.72);
        let (mr_lp, mr_bp, _) = self.mid_svf_r.process(mid_src_r, active_mid_fc, 0.72);
        let mid_l = ((ml_lp * 0.55 + ml_bp * 0.90) * self.flutter_val * crack_l * 14.0).tanh() * 0.58;
        let mid_r = ((mr_lp * 0.55 + mr_bp * 0.90) * self.flutter_val * crack_r * 14.0).tanh() * 0.58;

        // Band 2: deep chesty boom & rolling echoes (55..280 Hz) with warm harmonic saturation.
        let low_src_l = bl * 0.85 + pl * 0.42;
        let low_src_r = br * 0.85 + pr * 0.42;
        let (ll, _, _) = self.low_svf_l.process(low_src_l, active_low_fc, 0.72);
        let (lr, _, _) = self.low_svf_r.process(low_src_r, active_low_fc, 0.72);
        let body_l = (ll * boom_l * 8.5).tanh() * 0.68;
        let body_r = (lr * boom_r * 8.5).tanh() * 0.68;

        (bed_l + body_l + mid_l, bed_r + body_r + mid_r)
    }
}

#[derive(Clone, Copy)]
struct WindGust {
    current: f32,
    target: f32,
    smooth_alpha: f32,
    samples_left: usize,
}

impl WindGust {
    fn new(rng: &mut Rng) -> Self {
        let mut g = WindGust {
            current: rng.range_f32(0.25, 0.65),
            target: 0.45,
            smooth_alpha: 0.00001,
            samples_left: 0,
        };
        g.retarget(rng);
        g
    }

    fn retarget(&mut self, rng: &mut Rng) {
        let sr = SAMPLE_RATE as f32;
        self.target = rng.range_f32(0.12, 1.0);
        let smooth_s = rng.range_f32(1.2, 2.8);
        self.smooth_alpha = 1.0 / (smooth_s * sr);
        self.samples_left = (rng.range_f32(2.5, 6.5) * sr) as usize;
    }

    #[inline]
    fn step(&mut self, rng: &mut Rng) -> f32 {
        if self.samples_left == 0 {
            self.retarget(rng);
        } else {
            self.samples_left -= 1;
        }
        self.current += (self.target - self.current) * self.smooth_alpha;
        self.current
    }
}

struct WindState {
    gust_a: WindGust,
    gust_b: WindGust,
    pink_l: PinkFilter,
    pink_r: PinkFilter,
    bp1_l: TptSvf,
    bp1_r: TptSvf,
    bp2_l: TptSvf,
    bp2_r: TptSvf,
    leaf_l: TptSvf,
    leaf_r: TptSvf,
}

impl WindState {
    fn new(rng: &mut Rng) -> Self {
        WindState {
            gust_a: WindGust::new(rng),
            gust_b: WindGust::new(rng),
            pink_l: PinkFilter::default(),
            pink_r: PinkFilter::default(),
            bp1_l: TptSvf::default(),
            bp1_r: TptSvf::default(),
            bp2_l: TptSvf::default(),
            bp2_r: TptSvf::default(),
            leaf_l: TptSvf::default(),
            leaf_r: TptSvf::default(),
        }
    }

    fn reseed_gusts(&mut self, rng: &mut Rng) {
        self.gust_a.retarget(rng);
        self.gust_b.retarget(rng);
    }

    #[inline]
    fn next_frame(&mut self, rng: &mut Rng, intensity: f32) -> (f32, f32) {
        let ga = self.gust_a.step(rng);
        let gb = self.gust_b.step(rng);

        // Slight L/R stereo drift between the two gust envelopes.
        let gl = (ga * 0.65 + gb * 0.35).clamp(0.05, 1.0);
        let gr = (ga * 0.35 + gb * 0.65).clamp(0.05, 1.0);

        let wl = rng.signed_f32();
        let wr = rng.signed_f32();
        let pl = self.pink_l.process(wl) * 0.85 + wl * 0.08;
        let pr = self.pink_r.process(wr) * 0.85 + wr * 0.08;

        // Keep bandpass Q <= 2.3 so wind sweeps naturally without whistling.
        let fc1_l = 160.0 + (320.0 + 380.0 * intensity) * gl;
        let fc1_r = 160.0 + (320.0 + 380.0 * intensity) * gr;
        let q1 = 1.5 + 0.7 * gl;
        let (_, b1_l, _) = self.bp1_l.process(pl, fc1_l, q1);
        let (_, b1_r, _) = self.bp1_r.process(pr, fc1_r, q1);

        let fc2_l = 420.0 + (700.0 + 700.0 * intensity) * gr;
        let fc2_r = 420.0 + (700.0 + 700.0 * intensity) * gl;
        let (_, b2_l, _) = self.bp2_l.process(pl, fc2_l, 1.3);
        let (_, b2_r, _) = self.bp2_r.process(pr, fc2_r, 1.3);

        let leaf_fc_l = 2200.0 + (2200.0 + 2100.0 * intensity) * gl;
        let leaf_fc_r = 2200.0 + (2200.0 + 2100.0 * intensity) * gr;
        let (_, lf_l, _) = self.leaf_l.process(pl * 0.7 + wl * 0.14, leaf_fc_l, 0.85);
        let (_, lf_r, _) = self.leaf_r.process(pr * 0.7 + wr * 0.14, leaf_fc_r, 0.85);

        let gust_amp_l = 0.25 + 0.75 * gl;
        let gust_amp_r = 0.25 + 0.75 * gr;
        let leaf_amp_l = gl * gl * (0.14 + 0.16 * intensity);
        let leaf_amp_r = gr * gr * (0.14 + 0.16 * intensity);

        let out_l = (b1_l * 0.85 + b2_l * 0.45) * gust_amp_l + lf_l * leaf_amp_l;
        let out_r = (b1_r * 0.85 + b2_r * 0.45) * gust_amp_r + lf_r * leaf_amp_r;
        (out_l * 0.65, out_r * 0.65)
    }
}

#[derive(Clone, Copy, Default)]
struct Bubble {
    active: bool,
    phase: f32,
    freq_hz: f32,
    glide_rate: f32,
    env: f32,
    decay_mul: f32,
    amp: f32,
    pan_l: f32,
    pan_r: f32,
}

struct StreamState {
    pink_l: PinkFilter,
    pink_r: PinkFilter,
    hp_l: OnePoleHp,
    hp_r: OnePoleHp,
    svf_l: TptSvf,
    svf_r: TptSvf,
    lfo_a: f32,
    lfo_b: f32,
    bubbles: [Bubble; 12],
    cursor: usize,
}

impl StreamState {
    fn new(rng: &mut Rng) -> Self {
        StreamState {
            pink_l: PinkFilter::default(),
            pink_r: PinkFilter::default(),
            hp_l: OnePoleHp::default(),
            hp_r: OnePoleHp::default(),
            svf_l: TptSvf::default(),
            svf_r: TptSvf::default(),
            lfo_a: rng.f32(),
            lfo_b: rng.f32(),
            bubbles: [Bubble::default(); 12],
            cursor: 0,
        }
    }

    fn reseed_phases(&mut self, rng: &mut Rng) {
        self.lfo_a = rng.f32();
        self.lfo_b = rng.f32();
    }

    #[inline]
    fn next_frame(&mut self, rng: &mut Rng, intensity: f32) -> (f32, f32) {
        let sr = SAMPLE_RATE as f32;
        self.lfo_a = (self.lfo_a + 0.16 / sr) % 1.0;
        self.lfo_b = (self.lfo_b + 0.27 / sr) % 1.0;

        let flow_l = 0.86 + 0.14 * (self.lfo_a * TAU).sin();
        let flow_r = 0.86 + 0.14 * ((self.lfo_b + 0.31) * TAU).sin();

        let wl = rng.signed_f32();
        let wr = rng.signed_f32();
        let raw_l = self.pink_l.process(wl) * 0.78 + wl * 0.12;
        let raw_r = self.pink_r.process(wr) * 0.78 + wr * 0.12;

        let hp_l = self.hp_l.process(raw_l, 220.0);
        let hp_r = self.hp_r.process(raw_r, 220.0);

        let fc_l = 1100.0 + intensity * 2600.0 + 380.0 * (self.lfo_a * TAU).sin();
        let fc_r = 1100.0 + intensity * 2600.0 + 380.0 * (self.lfo_b * TAU).cos();
        let (bed_l, _, _) = self.svf_l.process(hp_l, fc_l, 0.75);
        let (bed_r, _, _) = self.svf_r.process(hp_r, fc_r, 0.75);

        let rate = 10.0 + intensity * 38.0;
        if rng.f32() < (rate / sr) {
            let idx = self.cursor;
            self.cursor = (idx + 1) % self.bubbles.len();
            let dur_s = rng.range_f32(0.010, 0.034);
            let f0 = rng.range_f32(420.0, 1950.0);
            let pan = rng.range_f32(-0.75, 0.75);
            let angle = (pan + 1.0) * 0.25 * std::f32::consts::PI;
            self.bubbles[idx] = Bubble {
                active: true,
                phase: 0.0,
                freq_hz: f0,
                // Minnaert bubble upward ~22% pitch glide over duration.
                glide_rate: (f0 * 0.22) / (dur_s * sr),
                env: 1.0,
                decay_mul: (0.001f32).powf(1.0 / (dur_s * sr)),
                amp: rng.range_f32(0.035, 0.085) * (0.75 + 0.35 * intensity),
                pan_l: angle.cos(),
                pan_r: angle.sin(),
            };
        }

        let mut bub_l = 0.0f32;
        let mut bub_r = 0.0f32;
        for b in &mut self.bubbles {
            if !b.active {
                continue;
            }
            b.freq_hz += b.glide_rate;
            b.phase = (b.phase + b.freq_hz / sr) % 1.0;
            let sig = (b.phase * TAU).sin() * b.env * b.amp;
            bub_l += sig * b.pan_l;
            bub_r += sig * b.pan_r;
            b.env *= b.decay_mul;
            if b.env < 0.002 {
                b.active = false;
            }
        }

        let bed_gain = 0.34 + 0.22 * intensity;
        (
            bed_l * bed_gain * flow_l + bub_l,
            bed_r * bed_gain * flow_r + bub_r,
        )
    }
}

#[derive(Clone, Copy, Default)]
struct Crackle {
    active: bool,
    is_snap: bool,
    phase: f32,
    phase_inc: f32,
    env: f32,
    decay_mul: f32,
    amp: f32,
    pan_l: f32,
    pan_r: f32,
    cutoff_hz: f32,
    svf: TptSvf,
}

struct FireplaceState {
    brown_l: BrownFilter,
    brown_r: BrownFilter,
    pink_l: PinkFilter,
    pink_r: PinkFilter,
    roar_lp_l: OnePoleLp,
    roar_lp_r: OnePoleLp,
    flutter_l: f32,
    flutter_target_l: f32,
    flutter_r: f32,
    flutter_target_r: f32,
    flutter_samples_left: usize,
    crackles: [Crackle; 12],
    cursor: usize,
}

impl FireplaceState {
    fn new(rng: &mut Rng) -> Self {
        let mut fp = FireplaceState {
            brown_l: BrownFilter::default(),
            brown_r: BrownFilter::default(),
            pink_l: PinkFilter::default(),
            pink_r: PinkFilter::default(),
            roar_lp_l: OnePoleLp::default(),
            roar_lp_r: OnePoleLp::default(),
            flutter_l: 0.85,
            flutter_target_l: 0.90,
            flutter_r: 0.85,
            flutter_target_r: 0.82,
            flutter_samples_left: (0.08 * SAMPLE_RATE as f32) as usize,
            crackles: [Crackle::default(); 12],
            cursor: 0,
        };
        fp.reseed_flutter(rng);
        fp
    }

    fn reseed_flutter(&mut self, rng: &mut Rng) {
        self.flutter_target_l = rng.range_f32(0.55, 1.25);
        self.flutter_target_r = rng.range_f32(0.55, 1.25);
        self.flutter_samples_left = (rng.range_f32(0.04, 0.14) * SAMPLE_RATE as f32) as usize;
    }

    #[inline]
    fn next_frame(&mut self, rng: &mut Rng, intensity: f32) -> (f32, f32) {
        let sr = SAMPLE_RATE as f32;
        if self.flutter_samples_left == 0 {
            self.reseed_flutter(rng);
        } else {
            self.flutter_samples_left -= 1;
        }
        let fl_alpha = 1.0 / (0.045 * sr);
        self.flutter_l += (self.flutter_target_l - self.flutter_l) * fl_alpha;
        self.flutter_r += (self.flutter_target_r - self.flutter_r) * fl_alpha;

        let wl = rng.signed_f32();
        let wr = rng.signed_f32();
        let roar_src_l = self.brown_l.process(wl) * 0.72 + self.pink_l.process(wl) * 0.35;
        let roar_src_r = self.brown_r.process(wr) * 0.72 + self.pink_r.process(wr) * 0.35;

        let roar_fc = 110.0 + 170.0 * intensity;
        let roar_l = self.roar_lp_l.process(roar_src_l, roar_fc) * self.flutter_l * (0.42 + 0.28 * intensity);
        let roar_r = self.roar_lp_r.process(roar_src_r, roar_fc) * self.flutter_r * (0.42 + 0.28 * intensity);

        let rate = 6.0 + intensity * 28.0;
        if rng.f32() < (rate / sr) {
            let idx = self.cursor;
            self.cursor = (idx + 1) % self.crackles.len();
            let is_snap = rng.chance(0.32);
            let dur_s = if is_snap {
                rng.range_f32(0.004, 0.011)
            } else {
                rng.range_f32(0.0015, 0.0045)
            };
            let cutoff_hz = if is_snap {
                rng.range_f32(650.0, 2100.0)
            } else {
                rng.range_f32(2400.0, 6500.0)
            };
            let pan = rng.range_f32(-0.45, 0.45);
            let angle = (pan + 1.0) * 0.25 * std::f32::consts::PI;
            self.crackles[idx] = Crackle {
                active: true,
                is_snap,
                phase: 0.0,
                phase_inc: if is_snap { rng.range_f32(280.0, 920.0) / sr } else { 0.0 },
                env: 1.0,
                decay_mul: (0.001f32).powf(1.0 / (dur_s * sr)),
                amp: if is_snap {
                    rng.range_f32(0.14, 0.34)
                } else {
                    rng.range_f32(0.12, 0.28)
                } * (0.65 + 0.45 * intensity),
                pan_l: angle.cos(),
                pan_r: angle.sin(),
                cutoff_hz,
                svf: TptSvf::default(),
            };
        }

        let mut crk_l = 0.0f32;
        let mut crk_r = 0.0f32;
        for c in &mut self.crackles {
            if !c.active {
                continue;
            }
            let noise = rng.signed_f32();
            let (_, band, high) = c.svf.process(noise, c.cutoff_hz, 1.35);
            let sig = if c.is_snap {
                c.phase = (c.phase + c.phase_inc) % 1.0;
                let thump = (c.phase * TAU).sin() * 0.45;
                (thump * c.env + band * 0.85) * c.env * c.amp
            } else {
                (band * 0.65 + high * 0.35) * c.env * c.amp
            };
            crk_l += sig * c.pan_l;
            crk_r += sig * c.pan_r;
            c.env *= c.decay_mul;
            if c.env < 0.002 {
                c.active = false;
            }
        }

        (roar_l + crk_l, roar_r + crk_r)
    }
}

struct ColoredNoiseState {
    white_lp_l: OnePoleLp,
    white_lp_r: OnePoleLp,
    pink_l: PinkFilter,
    pink_r: PinkFilter,
    pink_lp_l: OnePoleLp,
    pink_lp_r: OnePoleLp,
    brown_l: BrownFilter,
    brown_r: BrownFilter,
    brown_lp_l: OnePoleLp,
    brown_lp_r: OnePoleLp,
}

impl ColoredNoiseState {
    fn new() -> Self {
        ColoredNoiseState {
            white_lp_l: OnePoleLp::default(),
            white_lp_r: OnePoleLp::default(),
            pink_l: PinkFilter::default(),
            pink_r: PinkFilter::default(),
            pink_lp_l: OnePoleLp::default(),
            pink_lp_r: OnePoleLp::default(),
            brown_l: BrownFilter::default(),
            brown_r: BrownFilter::default(),
            brown_lp_l: OnePoleLp::default(),
            brown_lp_r: OnePoleLp::default(),
        }
    }
}

// ---------------------------------------------------------------- Public engine

/// Real-time procedural & sample-backed nature and colored-noise mixer engine.
pub struct NatureEngine {
    rng: Rng,
    target_levels: [f32; SoundLayer::COUNT],
    smoothed_levels: [f32; SoundLayer::COUNT],
    layer_sources: [LayerSourceState; SoundLayer::COUNT],
    source_fade: [f32; SoundLayer::COUNT],
    sample_loops: [LoopSamplePlayer; SoundLayer::COUNT],
    sample_thunder: OneShotThunderPlayer,
    thunder_was_active: bool,
    ocean: OceanState,
    rain: RainState,
    roof_rain: RoofRainState,
    tin_roof_rain: TinRoofRainState,
    thunder: ThunderState,
    wind: WindState,
    stream: StreamState,
    fireplace: FireplaceState,
    noise: ColoredNoiseState,
}

impl NatureEngine {
    pub fn new(seed: u64, initial_levels: [f32; SoundLayer::COUNT]) -> Self {
        let mut rng = Rng::new(seed ^ 0x4E41_5455_5245_0001);
        let clamped: [f32; SoundLayer::COUNT] =
            std::array::from_fn(|i| initial_levels[i].clamp(0.0, 1.0));
        let ocean = OceanState::new(&mut rng);
        let rain = RainState::new(&mut rng);
        let roof_rain = RoofRainState::new(&mut rng);
        let tin_roof_rain = TinRoofRainState::new();
        let thunder = ThunderState::new(&mut rng);
        let sample_thunder = OneShotThunderPlayer::new(&mut rng);
        let wind = WindState::new(&mut rng);
        let stream = StreamState::new(&mut rng);
        let fireplace = FireplaceState::new(&mut rng);

        NatureEngine {
            rng,
            target_levels: clamped,
            smoothed_levels: clamped,
            layer_sources: std::array::from_fn(|_| LayerSourceState::Dsp),
            source_fade: [1.0; SoundLayer::COUNT],
            sample_loops: std::array::from_fn(|_| LoopSamplePlayer::new()),
            sample_thunder,
            thunder_was_active: clamped[SoundLayer::Thunder as usize] >= 0.001,
            ocean,
            rain,
            roof_rain,
            tin_roof_rain,
            thunder,
            wind,
            stream,
            fireplace,
            noise: ColoredNoiseState::new(),
        }
    }

    /// Re-randomizes wave phases, storm timing, and wind gusts without reallocating.
    pub fn reseed(&mut self, seed: u64) {
        self.rng = Rng::new(seed ^ 0x4E41_5455_5245_0001);
        self.ocean.reseed_phases(&mut self.rng);
        self.rain.reseed_phases(&mut self.rng);
        self.roof_rain.reseed_phases(&mut self.rng);
        self.thunder.reseed_timing(&mut self.rng);
        self.sample_thunder.reseed(&mut self.rng);
        self.wind.reseed_gusts(&mut self.rng);
        self.stream.reseed_phases(&mut self.rng);
        self.fireplace.reseed_flutter(&mut self.rng);
        for player in &mut self.sample_loops {
            player.reseed(&mut self.rng);
        }
    }

    /// Updates active audio sample vs DSP sources without disturbing unchanged layers.
    pub fn set_layer_sources(&mut self, sources: [LayerSourceState; SoundLayer::COUNT]) {
        for (idx, next) in sources.into_iter().enumerate() {
            if self.layer_sources[idx] == next {
                continue;
            }
            let was_pending_or_dsp = matches!(
                self.layer_sources[idx],
                LayerSourceState::Dsp | LayerSourceState::SamplePending
            );
            if idx == SoundLayer::Thunder as usize {
                match &next {
                    LayerSourceState::SampleThunder(clips) => {
                        self.sample_loops[idx].set_clip(None);
                        self.sample_thunder.set_clips(clips.clone());
                        if was_pending_or_dsp && self.smoothed_levels[idx] >= 0.001 {
                            self.sample_thunder.notify_activated(&mut self.rng);
                        }
                    }
                    LayerSourceState::SampleLoop(clip) => {
                        self.sample_thunder.set_clips(Vec::new());
                        self.sample_loops[idx].set_clip(Some(clip.clone()));
                        self.sample_loops[idx].reseed(&mut self.rng);
                    }
                    LayerSourceState::SamplePending | LayerSourceState::Dsp => {
                        self.sample_thunder.set_clips(Vec::new());
                        self.sample_loops[idx].set_clip(None);
                    }
                }
            } else {
                match &next {
                    LayerSourceState::SampleLoop(clip) => {
                        self.sample_loops[idx].set_clip(Some(clip.clone()));
                        self.sample_loops[idx].reseed(&mut self.rng);
                    }
                    LayerSourceState::SamplePending
                    | LayerSourceState::Dsp
                    | LayerSourceState::SampleThunder(_) => {
                        self.sample_loops[idx].set_clip(None);
                    }
                }
            }
            if !matches!(next, LayerSourceState::SamplePending) && self.smoothed_levels[idx] >= 0.001 {
                self.source_fade[idx] = 0.0;
            }
            self.layer_sources[idx] = next;
        }
    }

    pub fn set_target_levels(&mut self, levels: [f32; SoundLayer::COUNT]) {
        for (dst, src) in self.target_levels.iter_mut().zip(levels.iter()) {
            *dst = if src.is_finite() { src.clamp(0.0, 1.0) } else { 0.0 };
        }
    }

    pub const fn section_label(&self, intensity: f32) -> &'static str {
        if intensity < 0.25 {
            "Hushed"
        } else if intensity < 0.45 {
            "Gentle"
        } else if intensity < 0.65 {
            "Natural"
        } else if intensity < 0.85 {
            "Lively"
        } else {
            "Stormy"
        }
    }

    /// Renders a single stereo sample `(L, R)` with smoothed layer mixing.
    #[inline]
    pub fn next_frame(&mut self, intensity: f32) -> (f32, f32) {
        let int = intensity.clamp(0.0, 1.0);
        let smooth_alpha = 1.0 / (0.12 * SAMPLE_RATE as f32);
        let fade_step = 1.0 / (0.045 * SAMPLE_RATE as f32);

        let mut acc_l = 0.0f32;
        let mut acc_r = 0.0f32;
        let mut energy_sq = 0.0f32;

        for i in 0..SoundLayer::COUNT {
            self.smoothed_levels[i] += (self.target_levels[i] - self.smoothed_levels[i]) * smooth_alpha;
        }

        let lvl_thunder = self.smoothed_levels[SoundLayer::Thunder as usize];
        let thunder_active = lvl_thunder >= 0.001;
        if thunder_active && !self.thunder_was_active {
            self.thunder.notify_activated(&mut self.rng);
            self.sample_thunder.notify_activated(&mut self.rng);
        }
        self.thunder_was_active = thunder_active;

        for layer in SoundLayer::NATURE {
            let idx = layer as usize;
            let lvl = self.smoothed_levels[idx];
            if lvl < 0.0002 {
                continue;
            }
            if !matches!(self.layer_sources[idx], LayerSourceState::SamplePending)
                && self.source_fade[idx] < 1.0
            {
                self.source_fade[idx] = (self.source_fade[idx] + fade_step).min(1.0);
            }
            let (l, r) = match &self.layer_sources[idx] {
                LayerSourceState::SamplePending => (0.0, 0.0),
                LayerSourceState::SampleLoop(_) => self.sample_loops[idx].next_frame(int),
                LayerSourceState::SampleThunder(_) => self.sample_thunder.next_frame(&mut self.rng, int),
                LayerSourceState::Dsp => match layer {
                    SoundLayer::Ocean => self.ocean.next_frame(&mut self.rng, int),
                    SoundLayer::Rain => self.rain.next_frame(&mut self.rng, int),
                    SoundLayer::RoofRain => self.roof_rain.next_frame(&mut self.rng, int),
                    SoundLayer::TinRoofRain => self.tin_roof_rain.next_frame(&mut self.rng, int),
                    SoundLayer::Thunder => self.thunder.next_frame(&mut self.rng, int),
                    SoundLayer::Wind => self.wind.next_frame(&mut self.rng, int),
                    SoundLayer::Stream => self.stream.next_frame(&mut self.rng, int),
                    SoundLayer::Fireplace => self.fireplace.next_frame(&mut self.rng, int),
                    SoundLayer::WhiteNoise | SoundLayer::PinkNoise | SoundLayer::BrownNoise => (0.0, 0.0),
                },
            };
            let g = lvl * self.source_fade[idx];
            acc_l += l * g;
            acc_r += r * g;
            energy_sq += lvl * lvl;
        }

        let lvl_white = self.smoothed_levels[SoundLayer::WhiteNoise as usize];
        if lvl_white >= 0.0002 {
            let wl = self.rng.signed_f32();
            let wr = self.rng.signed_f32();
            let fc = 4200.0 + int * 11_800.0;
            let l = self.noise.white_lp_l.process(wl, fc) * 0.24;
            let r = self.noise.white_lp_r.process(wr, fc) * 0.24;
            acc_l += l * lvl_white;
            acc_r += r * lvl_white;
            energy_sq += lvl_white * lvl_white;
        }

        let lvl_pink = self.smoothed_levels[SoundLayer::PinkNoise as usize];
        if lvl_pink >= 0.0002 {
            let wl = self.rng.signed_f32();
            let wr = self.rng.signed_f32();
            let pl = self.noise.pink_l.process(wl);
            let pr = self.noise.pink_r.process(wr);
            let fc = 3500.0 + int * 12_500.0;
            let l = self.noise.pink_lp_l.process(pl, fc) * 0.78;
            let r = self.noise.pink_lp_r.process(pr, fc) * 0.78;
            acc_l += l * lvl_pink;
            acc_r += r * lvl_pink;
            energy_sq += lvl_pink * lvl_pink;
        }

        let lvl_brown = self.smoothed_levels[SoundLayer::BrownNoise as usize];
        if lvl_brown >= 0.0002 {
            let wl = self.rng.signed_f32();
            let wr = self.rng.signed_f32();
            let bl = self.noise.brown_l.process(wl);
            let br = self.noise.brown_r.process(wr);
            let fc = 450.0 + int * 1400.0;
            let l = self.noise.brown_lp_l.process(bl, fc);
            let r = self.noise.brown_lp_r.process(br, fc);
            acc_l += l * lvl_brown;
            acc_r += r * lvl_brown;
            energy_sq += lvl_brown * lvl_brown;
        }

        let norm = 1.0 / energy_sq.max(1.0).sqrt();
        (acc_l * norm, acc_r * norm)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fx::MasterFx;

    fn render_stats(levels: [f32; SoundLayer::COUNT], intensity: f32, seconds: usize) -> (f32, f32, f32) {
        let mut eng = NatureEngine::new(0xDEAD_BEEF_CAFE_0001, levels);
        let mut fx = MasterFx::new();
        let frames = SAMPLE_RATE as usize * seconds;
        let mut sum_sq = 0.0f64;
        let mut diff_sq = 0.0f64;
        let mut peak = 0.0f32;
        for _ in 0..frames {
            let (nl, nr) = eng.next_frame(intensity);
            let (l, r) = fx.process_clean(nl, nr);
            assert!(l.is_finite() && r.is_finite(), "non-finite sample");
            assert!(l.abs() <= 0.96 && r.abs() <= 0.96, "clipping sample ({l}, {r})");
            peak = peak.max(l.abs()).max(r.abs());
            sum_sq += (l as f64) * (l as f64) + (r as f64) * (r as f64);
            let d = (l - r) as f64;
            diff_sq += d * d;
        }
        let rms = (sum_sq / (frames as f64 * 2.0)).sqrt() as f32;
        let stereo_diff = (diff_sq / frames as f64).sqrt() as f32;
        (rms, peak, stereo_diff)
    }

    #[test]
    fn all_presets_render_clean_and_stereo_across_intensities() {
        for preset in SoundscapePreset::ALL {
            for int in [0.1, 0.5, 0.9] {
                let (rms, peak, diff) = render_stats(preset.levels(), int, 3);
                assert!(rms > 0.005, "{preset:?} at {int} too quiet (rms={rms})");
                assert!(peak > 0.02, "{preset:?} at {int} peak too low ({peak})");
                assert!(diff > 0.002, "{preset:?} at {int} not stereo decorrelated ({diff})");
            }
        }
    }

    #[test]
    fn all_solo_layers_render_clean_and_audible() {
        for layer in SoundLayer::ALL {
            let mut levels = [0.0f32; SoundLayer::COUNT];
            levels[layer as usize] = 1.0;
            let (rms, peak, diff) = render_stats(levels, 0.5, 3);
            assert!(rms > 0.005, "{layer:?} solo too quiet (rms={rms})");
            assert!(peak > 0.02, "{layer:?} solo peak too low ({peak})");
            assert!(diff > 0.002, "{layer:?} solo not stereo decorrelated ({diff})");
        }
    }

    #[test]
    fn colored_noises_follow_expected_spectral_slope() {
        let high_ratio = |layer: SoundLayer| -> f32 {
            let mut levels = [0.0f32; SoundLayer::COUNT];
            levels[layer as usize] = 1.0;
            let mut eng = NatureEngine::new(77, levels);
            let mut hp = OnePoleHp::default();
            let mut total_sq = 0.0f64;
            let mut high_sq = 0.0f64;
            for _ in 0..SAMPLE_RATE * 2 {
                let (l, _) = eng.next_frame(0.75);
                let h = hp.process(l, 1500.0);
                total_sq += (l as f64) * (l as f64);
                high_sq += (h as f64) * (h as f64);
            }
            (high_sq / total_sq.max(1e-12)) as f32
        };

        let white = high_ratio(SoundLayer::WhiteNoise);
        let pink = high_ratio(SoundLayer::PinkNoise);
        let brown = high_ratio(SoundLayer::BrownNoise);
        assert!(
            white > pink && pink > brown,
            "expected white ({white}) > pink ({pink}) > brown ({brown}) high-freq energy ratio"
        );
    }

    #[test]
    fn all_layers_full_blast_stress_test_does_not_clip() {
        let levels = [1.0f32; SoundLayer::COUNT];
        let (rms, peak, diff) = render_stats(levels, 1.0, 3);
        assert!(rms > 0.02 && peak <= 0.96 && diff > 0.002);
    }

    #[test]
    fn silent_mix_decays_to_near_zero() {
        let (rms, peak, _) = render_stats([0.0; SoundLayer::COUNT], 0.5, 1);
        assert!(rms < 1e-6 && peak < 1e-6, "expected silence, got rms={rms}, peak={peak}");
    }

    #[test]
    fn layer_and_preset_keys_and_describe_mix_round_trip() {
        for layer in SoundLayer::ALL {
            assert_eq!(SoundLayer::from_key(layer.key()), Some(layer));
        }
        assert_eq!(SoundLayer::from_key("unknown"), None);

        for preset in SoundscapePreset::ALL {
            assert_eq!(SoundscapePreset::from_key(preset.key()), Some(preset));
            let levels = preset.levels();
            assert_eq!(SoundscapePreset::matching_preset(&levels), Some(preset));
            assert_eq!(SoundscapePreset::describe_mix(&levels), preset.label());
        }
        assert_eq!(SoundscapePreset::from_key("unknown"), None);

        let mut custom = [0.0f32; SoundLayer::COUNT];
        assert_eq!(SoundscapePreset::describe_mix(&custom), "Silent");

        custom[SoundLayer::Rain as usize] = 0.8;
        assert_eq!(SoundscapePreset::describe_mix(&custom), "Outdoor Rain");

        custom[SoundLayer::Fireplace as usize] = 0.5;
        assert_eq!(SoundscapePreset::describe_mix(&custom), "Rain + Fireplace");

        custom[SoundLayer::Wind as usize] = 0.4;
        custom[SoundLayer::Thunder as usize] = 0.3;
        assert_eq!(SoundscapePreset::describe_mix(&custom), "Rain + Fireplace +2");
    }

    #[test]
    fn thunder_is_prominent_and_audible_in_phone_speaker_midband() {
        let mut levels = [0.0f32; SoundLayer::COUNT];
        levels[SoundLayer::Thunder as usize] = 1.0;
        let mut eng = NatureEngine::new(0x7475_6E64_6572_0001, levels);
        let mut fx = MasterFx::new();
        let mut bp = TptSvf::default();
        let frames = SAMPLE_RATE as usize * 3;
        let mut peak = 0.0f32;
        let mut mid_sq = 0.0f64;

        for _ in 0..frames {
            let (nl, nr) = eng.next_frame(0.5);
            let (l, r) = fx.process_clean(nl, nr);
            peak = peak.max(l.abs()).max(r.abs());
            let (_, band, _) = bp.process((l + r) * 0.5, 450.0, 0.75);
            mid_sq += (band as f64) * (band as f64);
        }
        let mid_rms = (mid_sq / frames as f64).sqrt() as f32;
        assert!(peak > 0.25, "thunder peak too weak: {peak}");
        assert!(mid_rms > 0.015, "thunder midband (180..1000 Hz) too quiet for phone speakers: {mid_rms}");
    }

    #[test]
    fn thunder_triggers_promptly_when_enabled_after_silence() {
        let mut levels = [0.0f32; SoundLayer::COUNT];
        let mut eng = NatureEngine::new(0x1234_ABCD_5678_9000, levels);
        let mut fx = MasterFx::new();

        for _ in 0..SAMPLE_RATE * 2 {
            let (nl, nr) = eng.next_frame(0.5);
            let _ = fx.process_clean(nl, nr);
        }

        levels[SoundLayer::Thunder as usize] = 1.0;
        eng.set_target_levels(levels);
        let mut peak = 0.0f32;
        for _ in 0..(SAMPLE_RATE as usize * 3 / 2) {
            let (nl, nr) = eng.next_frame(0.5);
            let (l, r) = fx.process_clean(nl, nr);
            peak = peak.max(l.abs()).max(r.abs());
        }
        assert!(peak > 0.20, "thunder did not trigger promptly when enabled: peak={peak}");
    }

    #[test]
    fn indoor_and_tin_rain_have_distinct_droplet_transients() {
        for layer in [SoundLayer::RoofRain, SoundLayer::TinRoofRain] {
            let mut levels = [0.0f32; SoundLayer::COUNT];
            levels[layer as usize] = 1.0;
            let (rms, peak, diff) = render_stats(levels, 0.5, 3);
            let crest = peak / rms.max(1e-6);
            assert!(
                crest > 3.0,
                "{layer:?} lacks distinct droplet transients (peak={peak}, rms={rms}, crest={crest})"
            );
            assert!(diff > 0.004, "{layer:?} stereo image too narrow ({diff})");
        }
    }
}
