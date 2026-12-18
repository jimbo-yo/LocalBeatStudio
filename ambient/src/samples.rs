//! Pure-Rust soundscape audio sample decoder, bundler, and real-time players.
//!
//! Uses Symphonia (`ogg`/Vorbis, `mp3`, `wav`, `flac`, `m4a`/AAC/ALAC, `aiff`)
//! off the audio render thread to decode clips into 48 kHz interleaved `i16`
//! stereo buffers, with zero-allocation real-time playback players for both
//! seamlessly crossfaded environmental beds and randomized multi-clip thunder.

use std::collections::HashSet;
use std::f32::consts::{FRAC_PI_2, PI};
use std::fs::File;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{CODEC_TYPE_NULL, DecoderOptions};
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

use crate::SAMPLE_RATE;
use crate::nature::{OnePoleLp, SoundLayer};
use crate::theory::Rng;

/// Audio file extensions supported for user-imported soundscape clips.
pub const SUPPORTED_SAMPLE_EXTS: &[&str] = &["ogg", "mp3", "wav", "flac", "m4a", "aiff"];

/// Hard cap on decoded sample length so huge files cannot exhaust mobile memory.
pub const MAX_DECODE_SECS: f32 = 120.0;

/// Thunder clips up to this duration trigger as randomized one-shots; longer clips loop.
pub const THUNDER_ONESHOT_MAX_SECS: f32 = 28.0;

const LOOP_XFADE_SECS: f32 = 3.0;
const MIN_CLIP_SECS: f32 = 0.4;

/// Source routing choice for a sampled nature layer (`Default` uses bundled starter audio).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum SampleRoute {
    #[default]
    Default,
    BuiltinDsp,
    Custom(String),
}

/// Lightweight metadata extracted from an audio clip for UI display & auto-routing.
#[derive(Debug, Clone, PartialEq)]
pub struct SampleInfo {
    pub name: String,
    pub duration_secs: f32,
    pub sample_rate: u32,
    pub channels: u16,
    pub suggested_layer: Option<SoundLayer>,
}

/// Decoded 48 kHz stereo `i16` PCM clip held behind `Arc` for lock-free audio thread swaps.
#[derive(Debug, Clone)]
pub struct SampleClip {
    pub key: String,
    pub duration_secs: f32,
    pub original_sample_rate: u32,
    pub original_channels: u16,
    /// Interleaved stereo samples `[L0, R0, L1, R1, ...]`.
    pub pcm: Arc<[i16]>,
}

impl SampleClip {
    #[inline]
    pub fn frames(&self) -> usize {
        self.pcm.len() / 2
    }

    #[inline]
    fn sample_pair(&self, frame: usize) -> (f32, f32) {
        let idx = frame * 2;
        if idx + 1 < self.pcm.len() {
            (self.pcm[idx] as f32 / 32767.0, self.pcm[idx + 1] as f32 / 32767.0)
        } else {
            (0.0, 0.0)
        }
    }
}

/// Resolved per-layer audio source fed into [`crate::nature::NatureEngine`].
#[derive(Clone, Default)]
pub enum LayerSourceState {
    #[default]
    Dsp,
    SamplePending,
    SampleLoop(Arc<SampleClip>),
    SampleThunder(Vec<Arc<SampleClip>>),
}

impl PartialEq for LayerSourceState {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (LayerSourceState::Dsp, LayerSourceState::Dsp)
            | (LayerSourceState::SamplePending, LayerSourceState::SamplePending) => true,
            (LayerSourceState::SampleLoop(a), LayerSourceState::SampleLoop(b)) => Arc::ptr_eq(a, b),
            (LayerSourceState::SampleThunder(a), LayerSourceState::SampleThunder(b)) => {
                a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| Arc::ptr_eq(x, y))
            }
            _ => false,
        }
    }
}

/// Returns true if `path` has a supported extension for soundscape sample import.
pub fn is_supported_sample_path(path: &Path) -> bool {
    path.is_file()
        && path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| SUPPORTED_SAMPLE_EXTS.iter().any(|allowed| e.eq_ignore_ascii_case(allowed)))
}

/// Keyword-based guess mapping an audio filename to the most likely [`SoundLayer`].
pub fn suggest_layer_from_name(name: &str) -> Option<SoundLayer> {
    let lower = name.to_ascii_lowercase();
    let has = |terms: &[&str]| terms.iter().any(|t| lower.contains(t));

    if (has(&["tin", "metal roof", "metal_roof", "car roof", "car_roof", "corrugated"])
        && has(&["rain", "roof"]))
        || has(&["tin_roof", "tinroof", "tin roof"])
    {
        return Some(SoundLayer::TinRoofRain);
    }
    if (has(&["roof", "window", "windowpane", "indoor", "veranda", "shingle", "attic", "porch"])
        && has(&["rain", "drizzle", "shower", "storm"]))
        || has(&["roof_rain", "roofrain", "window_rain"])
    {
        return Some(SoundLayer::RoofRain);
    }
    if has(&["thunder", "lightning", "thunderclap"]) {
        return Some(SoundLayer::Thunder);
    }
    if has(&["rain", "drizzle", "downpour", "rainshower", "rainfall"]) {
        return Some(SoundLayer::Rain);
    }
    if has(&["ocean", "surf", "wave", "waves", "beach", "sea", "tide", "shore"]) {
        return Some(SoundLayer::Ocean);
    }
    if has(&["fire", "fireplace", "hearth", "campfire", "ember", "crackle", "bonfire"]) {
        return Some(SoundLayer::Fireplace);
    }
    if has(&["stream", "brook", "creek", "river", "waterfall", "babbling", "rapids"]) {
        return Some(SoundLayer::Stream);
    }
    if has(&["wind", "breeze", "gale", "gust", "blizzard", "forest_wind", "canopy"]) {
        return Some(SoundLayer::Wind);
    }
    None
}

// ---------------------------------------------------------------- Bundled starter clips

struct BundledAsset {
    ext: &'static str,
    bytes: &'static [u8],
}

const BUNDLED_THUNDER_01: &[u8] = include_bytes!("../assets/soundscapes/thunder_01.mp3");
const BUNDLED_THUNDER_02: &[u8] = include_bytes!("../assets/soundscapes/thunder_02.mp3");
const BUNDLED_THUNDER_03: &[u8] = include_bytes!("../assets/soundscapes/thunder_03.mp3");
const BUNDLED_THUNDER_04: &[u8] = include_bytes!("../assets/soundscapes/thunder_04.mp3");
const BUNDLED_OCEAN: &[u8] = include_bytes!("../assets/soundscapes/ocean.mp3");
const BUNDLED_RAIN: &[u8] = include_bytes!("../assets/soundscapes/rain.mp3");
const BUNDLED_ROOF_RAIN: &[u8] = include_bytes!("../assets/soundscapes/roof_rain.mp3");
const BUNDLED_TIN_ROOF_RAIN: &[u8] = include_bytes!("../assets/soundscapes/tin_roof_rain.mp3");
const BUNDLED_WIND: &[u8] = include_bytes!("../assets/soundscapes/wind.ogg");
const BUNDLED_STREAM: &[u8] = include_bytes!("../assets/soundscapes/stream.mp3");
const BUNDLED_FIREPLACE: &[u8] = include_bytes!("../assets/soundscapes/fireplace.ogg");

const THUNDER_KEYS: &[&str] = &[
    "bundled:thunder_01.mp3",
    "bundled:thunder_02.mp3",
    "bundled:thunder_03.mp3",
    "bundled:thunder_04.mp3",
];
const OCEAN_KEYS: &[&str] = &["bundled:ocean.mp3"];
const RAIN_KEYS: &[&str] = &["bundled:rain.mp3"];
const ROOF_RAIN_KEYS: &[&str] = &["bundled:roof_rain.mp3"];
const TIN_ROOF_RAIN_KEYS: &[&str] = &["bundled:tin_roof_rain.mp3"];
const WIND_KEYS: &[&str] = &["bundled:wind.ogg"];
const STREAM_KEYS: &[&str] = &["bundled:stream.mp3"];
const FIREPLACE_KEYS: &[&str] = &["bundled:fireplace.ogg"];

/// Bundled starter clip keys assigned to `layer` by default (empty for noise layers).
pub fn bundled_keys_for(layer: SoundLayer) -> &'static [&'static str] {
    match layer {
        SoundLayer::Ocean => OCEAN_KEYS,
        SoundLayer::Rain => RAIN_KEYS,
        SoundLayer::RoofRain => ROOF_RAIN_KEYS,
        SoundLayer::TinRoofRain => TIN_ROOF_RAIN_KEYS,
        SoundLayer::Thunder => THUNDER_KEYS,
        SoundLayer::Wind => WIND_KEYS,
        SoundLayer::Stream => STREAM_KEYS,
        SoundLayer::Fireplace => FIREPLACE_KEYS,
        SoundLayer::WhiteNoise | SoundLayer::PinkNoise | SoundLayer::BrownNoise => &[],
    }
}

fn bundled_asset(key: &str) -> Option<BundledAsset> {
    let (ext, bytes) = match key {
        "bundled:thunder_01.mp3" => ("mp3", BUNDLED_THUNDER_01),
        "bundled:thunder_02.mp3" => ("mp3", BUNDLED_THUNDER_02),
        "bundled:thunder_03.mp3" => ("mp3", BUNDLED_THUNDER_03),
        "bundled:thunder_04.mp3" => ("mp3", BUNDLED_THUNDER_04),
        "bundled:ocean.mp3" => ("mp3", BUNDLED_OCEAN),
        "bundled:rain.mp3" => ("mp3", BUNDLED_RAIN),
        "bundled:roof_rain.mp3" => ("mp3", BUNDLED_ROOF_RAIN),
        "bundled:tin_roof_rain.mp3" => ("mp3", BUNDLED_TIN_ROOF_RAIN),
        "bundled:wind.ogg" => ("ogg", BUNDLED_WIND),
        "bundled:stream.mp3" => ("mp3", BUNDLED_STREAM),
        "bundled:fireplace.ogg" => ("ogg", BUNDLED_FIREPLACE),
        _ => return None,
    };
    Some(BundledAsset { ext, bytes })
}

/// Decodes one bundled starter clip by its `"bundled:..."` key.
pub fn decode_bundled(key: &str, layer_hint: Option<SoundLayer>) -> Result<Arc<SampleClip>> {
    let asset = bundled_asset(key).ok_or_else(|| anyhow!("unknown bundled sample {key}"))?;
    let inferred = layer_hint.or_else(|| suggest_layer_from_name(key));
    let is_thunder = inferred == Some(SoundLayer::Thunder);
    let offset_stereo = uses_offset_decorrelation(inferred);
    decode_sample_bytes(key, asset.bytes, Some(asset.ext), is_thunder, offset_stereo)
}

pub(crate) fn uses_offset_decorrelation(layer: Option<SoundLayer>) -> bool {
    matches!(
        layer,
        Some(
            SoundLayer::Rain
                | SoundLayer::RoofRain
                | SoundLayer::TinRoofRain
                | SoundLayer::Wind
                | SoundLayer::Stream
                | SoundLayer::Fireplace
        )
    )
}

// ---------------------------------------------------------------- Decoding & conditioning

fn validate_ext(ext: Option<&str>) -> Result<()> {
    let Some(e) = ext.filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    if e.eq_ignore_ascii_case("opus") {
        bail!("Opus files aren't supported here — use .ogg (Vorbis), .mp3, .wav, .flac, .m4a, or .aiff");
    }
    if !SUPPORTED_SAMPLE_EXTS.iter().any(|allowed| e.eq_ignore_ascii_case(allowed)) {
        bail!("unsupported audio extension .{e} (use .ogg, .mp3, .wav, .flac, .m4a, or .aiff)");
    }
    Ok(())
}

/// Quickly inspects container headers & decodes the first audio packet to validate `path`.
pub fn inspect_sample_file(path: &Path) -> Result<SampleInfo> {
    let ext = path.extension().and_then(|e| e.to_str());
    validate_ext(ext)?;
    let file = File::open(path).with_context(|| format!("opening sample {}", path.display()))?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(e) = ext {
        hint.with_extension(e);
    }
    let probed = symphonia::default::get_probe()
        .format(&hint, mss, &FormatOptions { enable_gapless: true, ..Default::default() }, &MetadataOptions::default())
        .with_context(|| format!("reading audio container {}", path.display()))?;
    let mut format = probed.format;
    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        .ok_or_else(|| anyhow!("no audio track in {}", path.display()))?;
    let track_id = track.id;
    let params = track.codec_params.clone();
    let sample_rate = params.sample_rate.unwrap_or(SAMPLE_RATE);
    let channels = params.channels.map(|c| c.count() as u16).unwrap_or(2);
    let mut decoder = symphonia::default::get_codecs()
        .make(&params, &DecoderOptions::default())
        .with_context(|| format!("unsupported audio codec in {}", path.display()))?;

    let mut decoded_first = false;
    let mut decoded_frames = 0u64;
    let mut bad_packets = 0u32;
    loop {
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(SymError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(SymError::ResetRequired) => break,
            Err(e) => return Err(e).with_context(|| format!("reading audio packet in {}", path.display())),
        };
        if packet.track_id() != track_id {
            continue;
        }
        match decoder.decode(&packet) {
            Ok(audio) => {
                decoded_frames += audio.frames() as u64;
                if audio.frames() > 0 {
                    decoded_first = true;
                }
                if decoded_first && params.n_frames.is_some() {
                    break;
                }
                if decoded_frames >= (sample_rate as u64) * (MAX_DECODE_SECS as u64) {
                    break;
                }
            }
            Err(SymError::DecodeError(_)) => {
                bad_packets += 1;
                if bad_packets > 32 {
                    bail!("too many corrupt packets in {}", path.display());
                }
            }
            Err(e) => return Err(e).with_context(|| format!("decoding {}", path.display())),
        }
    }
    if !decoded_first {
        bail!("no decodable audio frames in {}", path.display());
    }
    let total_frames = params.n_frames.unwrap_or(decoded_frames).max(decoded_frames);
    let duration_secs = (total_frames as f32 / sample_rate.max(1) as f32).min(MAX_DECODE_SECS);
    if duration_secs < MIN_CLIP_SECS {
        bail!("audio clip {} is too short ({duration_secs:.2}s; minimum {MIN_CLIP_SECS}s)", path.display());
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "sample".into());
    Ok(SampleInfo {
        suggested_layer: suggest_layer_from_name(&name),
        name,
        duration_secs,
        sample_rate,
        channels,
    })
}

/// Reads and decodes a custom audio file into a 48 kHz conditioned `SampleClip`.
pub fn decode_sample_file(
    path: &Path,
    is_oneshot_if_short: bool,
    stereo_decorrelate_offset: bool,
) -> Result<Arc<SampleClip>> {
    let ext = path.extension().and_then(|e| e.to_str());
    validate_ext(ext)?;
    let bytes = std::fs::read(path).with_context(|| format!("reading sample {}", path.display()))?;
    let key = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    decode_sample_bytes(&key, &bytes, ext, is_oneshot_if_short, stereo_decorrelate_offset)
}

#[derive(Default)]
struct Allpass {
    buf: Vec<f32>,
    idx: usize,
    gain: f32,
}

impl Allpass {
    fn new(delay: usize, gain: f32) -> Self {
        Self {
            buf: vec![0.0; delay.max(1)],
            idx: 0,
            gain,
        }
    }

    #[inline]
    fn process(&mut self, x: f32) -> f32 {
        let delayed = self.buf[self.idx];
        let y = -self.gain * x + delayed;
        self.buf[self.idx] = x + self.gain * delayed;
        self.idx = (self.idx + 1) % self.buf.len();
        y
    }
}

/// Decodes raw audio bytes via Symphonia into a conditioned 48 kHz stereo `i16` clip.
pub fn decode_sample_bytes(
    key: &str,
    bytes: &[u8],
    ext_hint: Option<&str>,
    is_oneshot_if_short: bool,
    stereo_decorrelate_offset: bool,
) -> Result<Arc<SampleClip>> {
    validate_ext(ext_hint)?;
    let owned = bytes.to_vec();
    let mss = MediaSourceStream::new(Box::new(Cursor::new(owned)), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = ext_hint {
        hint.with_extension(ext);
    }
    let probed = symphonia::default::get_probe()
        .format(&hint, mss, &FormatOptions { enable_gapless: true, ..Default::default() }, &MetadataOptions::default())
        .with_context(|| format!("parsing audio stream {key}"))?;
    let mut format = probed.format;
    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        .ok_or_else(|| anyhow!("no audio track in {key}"))?;
    let track_id = track.id;
    let params = track.codec_params.clone();
    let mut decoder = symphonia::default::get_codecs()
        .make(&params, &DecoderOptions::default())
        .with_context(|| format!("no decoder for {key}"))?;

    let mut raw_left: Vec<f32> = Vec::new();
    let mut raw_right: Vec<f32> = Vec::new();
    let mut src_rate = params.sample_rate.unwrap_or(SAMPLE_RATE);
    let mut src_channels = params.channels.map(|c| c.count() as u16).unwrap_or(1);
    let mut buf: Option<SampleBuffer<f32>> = None;
    let mut buf_sig: Option<(u32, usize)> = None;
    let mut bad_packets = 0u32;

    loop {
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(SymError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(SymError::ResetRequired) => break,
            Err(e) => return Err(e).with_context(|| format!("reading packets from {key}")),
        };
        if packet.track_id() != track_id {
            continue;
        }
        let audio = match decoder.decode(&packet) {
            Ok(a) => a,
            Err(SymError::DecodeError(_)) => {
                bad_packets += 1;
                if bad_packets > 100 {
                    bail!("too many corrupt audio packets in {key}");
                }
                continue;
            }
            Err(e) => return Err(e).with_context(|| format!("decoding {key}")),
        };
        let spec = *audio.spec();
        src_rate = spec.rate.max(1);
        let ch = spec.channels.count();
        if ch == 0 {
            continue;
        }
        src_channels = src_channels.max(ch as u16);

        let frames = audio.frames();
        if frames == 0 {
            continue;
        }
        let sig = (spec.rate, ch);
        if buf_sig != Some(sig) || buf.as_ref().is_none_or(|b| b.capacity() < frames * ch) {
            buf = Some(SampleBuffer::new(audio.capacity() as u64, spec));
            buf_sig = Some(sig);
        }
        let sbuf = buf.as_mut().unwrap();
        sbuf.copy_interleaved_ref(audio);
        let samples = sbuf.samples();

        let max_src_frames = ((src_rate as f32 * MAX_DECODE_SECS) as usize).max(1);
        for chunk in samples.chunks_exact(ch) {
            if raw_left.len() >= max_src_frames {
                break;
            }
            let (l, r) = match ch {
                1 => (chunk[0], chunk[0]),
                2 => (chunk[0], chunk[1]),
                _ => {
                    // Fold multi-channel audio evenly across L/R pairs.
                    let mut acc_l = 0.0f32;
                    let mut acc_r = 0.0f32;
                    let mut n_l = 0usize;
                    let mut n_r = 0usize;
                    for (idx, &v) in chunk.iter().enumerate() {
                        if idx % 2 == 0 {
                            acc_l += v;
                            n_l += 1;
                        } else {
                            acc_r += v;
                            n_r += 1;
                        }
                    }
                    (acc_l / n_l.max(1) as f32, acc_r / n_r.max(1) as f32)
                }
            };
            raw_left.push(if l.is_finite() { l } else { 0.0 });
            raw_right.push(if r.is_finite() { r } else { 0.0 });
        }
        if raw_left.len() >= max_src_frames {
            break;
        }
    }

    if raw_left.is_empty() {
        bail!("audio clip {key} contained no playable frames");
    }

    // Resample linearly to engine SAMPLE_RATE (48 kHz).
    let (mut left, mut right) = if src_rate == SAMPLE_RATE {
        (raw_left, raw_right)
    } else {
        let ratio = src_rate as f64 / SAMPLE_RATE as f64;
        let max_out = ((SAMPLE_RATE as f32 * MAX_DECODE_SECS) as usize).max(1);
        let out_frames = (((raw_left.len() as f64) / ratio).floor() as usize)
            .min(max_out)
            .max(1);
        let mut out_l = Vec::with_capacity(out_frames);
        let mut out_r = Vec::with_capacity(out_frames);
        let last = raw_left.len() - 1;
        for i in 0..out_frames {
            let pos = i as f64 * ratio;
            let idx = (pos as usize).min(last);
            let next = (idx + 1).min(last);
            let frac = (pos - idx as f64) as f32;
            out_l.push(raw_left[idx] + (raw_left[next] - raw_left[idx]) * frac);
            out_r.push(raw_right[idx] + (raw_right[next] - raw_right[idx]) * frac);
        }
        (out_l, out_r)
    };

    let duration_secs = left.len() as f32 / SAMPLE_RATE as f32;
    if duration_secs < MIN_CLIP_SECS {
        bail!("audio clip {key} is too short ({duration_secs:.2}s; minimum {MIN_CLIP_SECS}s)");
    }

    let raw_peak = left
        .iter()
        .chain(right.iter())
        .fold(0.0f32, |m, &s| m.max(s.abs()));
    if raw_peak < 1e-4 {
        bail!("audio clip {key} is silent");
    }

    let is_oneshot = is_oneshot_if_short && duration_secs <= THUNDER_ONESHOT_MAX_SECS;
    if is_oneshot {
        trim_oneshot_edges(&mut left, &mut right);
    }

    // Widen mono / dual-mono sources cleanly without comb filtering.
    let mut sum_sq = 0.0f64;
    let mut diff_sq = 0.0f64;
    for (&l, &r) in left.iter().zip(right.iter()) {
        let m = (l + r) as f64 * 0.5;
        let d = (l - r) as f64;
        sum_sq += m * m;
        diff_sq += d * d;
    }
    let mono_rms = (sum_sq / left.len() as f64).sqrt();
    let diff_rms = (diff_sq / left.len() as f64).sqrt();
    if src_channels == 1 || diff_rms < 0.002 * mono_rms.max(1e-8) {
        let n = left.len();
        if stereo_decorrelate_offset && !is_oneshot && n > 64 {
            let shift = n / 3;
            for i in 0..n {
                right[i] = left[(i + shift) % n];
            }
        } else {
            let mut ap1 = Allpass::new(7, 0.55);
            let mut ap2 = Allpass::new(13, 0.55);
            let mut ap3 = Allpass::new(29, 0.55);
            let mut ap4 = Allpass::new(53, 0.55);
            for (dst, &src) in right.iter_mut().zip(left.iter()) {
                *dst = ap4.process(ap3.process(ap2.process(ap1.process(src))));
            }
        }
    }

    // Apply subtle fade edges on one-shots after stereo decorrelation so boundaries are click-free.
    if is_oneshot {
        let fade_in = ((0.015 * SAMPLE_RATE as f32) as usize).min(left.len() / 6);
        let fade_out = ((0.060 * SAMPLE_RATE as f32) as usize).min(left.len() / 4);
        for i in 0..fade_in {
            let g = (i as f32 / fade_in.max(1) as f32 * FRAC_PI_2).sin();
            left[i] *= g;
            right[i] *= g;
        }
        let n = left.len();
        for i in 0..fade_out {
            let g = (i as f32 / fade_out.max(1) as f32 * FRAC_PI_2).sin();
            let idx = n - 1 - i;
            left[idx] *= g;
            right[idx] *= g;
        }
    }

    // RMS/peak normalization so bundled and user clips sit cohesively in the mix.
    let (target_rms, max_peak) = if is_oneshot {
        (0.24f32, 0.88f32)
    } else {
        (0.17f32, 0.86f32)
    };
    let measured_rms = if is_oneshot {
        active_window_rms(&left, &right)
    } else {
        global_rms(&left, &right)
    };
    let peak = left
        .iter()
        .chain(right.iter())
        .fold(0.0f32, |m, &s| m.max(s.abs()));
    let mut gain = if measured_rms > 1e-5 {
        (target_rms / measured_rms).clamp(0.1, 12.0)
    } else {
        1.0
    };
    if peak * gain > max_peak && peak > 1e-6 {
        gain = max_peak / peak;
    }

    let mut pcm = Vec::with_capacity(left.len() * 2);
    for (&l, &r) in left.iter().zip(right.iter()) {
        pcm.push(((l * gain).clamp(-1.0, 1.0) * 32767.0).round() as i16);
        pcm.push(((r * gain).clamp(-1.0, 1.0) * 32767.0).round() as i16);
    }

    let final_dur = left.len() as f32 / SAMPLE_RATE as f32;
    Ok(Arc::new(SampleClip {
        key: key.to_string(),
        duration_secs: final_dur,
        original_sample_rate: src_rate,
        original_channels: src_channels,
        pcm: Arc::from(pcm),
    }))
}

fn global_rms(left: &[f32], right: &[f32]) -> f32 {
    let mut sq = 0.0f64;
    for (&l, &r) in left.iter().zip(right.iter()) {
        sq += (l as f64) * (l as f64) + (r as f64) * (r as f64);
    }
    (sq / (left.len().max(1) as f64 * 2.0)).sqrt() as f32
}

fn active_window_rms(left: &[f32], right: &[f32]) -> f32 {
    let win = (SAMPLE_RATE as usize).min(left.len()).max(1);
    let step = (win / 4).max(1);
    let mut best = 0.0f32;
    let mut start = 0usize;
    while start < left.len() {
        let end = (start + win).min(left.len());
        let mut sq = 0.0f64;
        for (&l, &r) in left[start..end].iter().zip(right[start..end].iter()) {
            sq += (l as f64) * (l as f64) + (r as f64) * (r as f64);
        }
        let r = (sq / ((end - start).max(1) as f64 * 2.0)).sqrt() as f32;
        if r > best {
            best = r;
        }
        if end == left.len() {
            break;
        }
        start += step;
    }
    best
}

fn trim_oneshot_edges(left: &mut Vec<f32>, right: &mut Vec<f32>) {
    const THRESH: f32 = 0.0025; // ~ -52 dB
    let n = left.len();
    let min_keep = (MIN_CLIP_SECS * SAMPLE_RATE as f32) as usize;
    let first = left
        .iter()
        .zip(right.iter())
        .position(|(&l, &r)| l.abs().max(r.abs()) >= THRESH);
    let last = left
        .iter()
        .zip(right.iter())
        .rposition(|(&l, &r)| l.abs().max(r.abs()) >= THRESH);
    let (Some(f), Some(l)) = (first, last) else {
        return;
    };
    let lead = (0.020 * SAMPLE_RATE as f32) as usize;
    let tail = (0.080 * SAMPLE_RATE as f32) as usize;
    let start = f.saturating_sub(lead);
    let end = (l + 1 + tail).min(n);
    if end > start && end - start >= min_keep {
        if end < n {
            left.truncate(end);
            right.truncate(end);
        }
        if start > 0 {
            left.drain(..start);
            right.drain(..start);
        }
    }
}

// ---------------------------------------------------------------- Real-time players

/// Gapless equal-power cosine-crossfaded stereo loop player (zero allocations).
pub struct LoopSamplePlayer {
    clip: Option<Arc<SampleClip>>,
    pos: usize,
    xfade: usize,
    loop_len: usize,
    lp_l: OnePoleLp,
    lp_r: OnePoleLp,
}

impl Default for LoopSamplePlayer {
    fn default() -> Self {
        Self::new()
    }
}

impl LoopSamplePlayer {
    pub fn new() -> Self {
        Self {
            clip: None,
            pos: 0,
            xfade: 1,
            loop_len: 1,
            lp_l: OnePoleLp::default(),
            lp_r: OnePoleLp::default(),
        }
    }

    pub fn set_clip(&mut self, next: Option<Arc<SampleClip>>) {
        let same = match (&self.clip, &next) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        if same {
            return;
        }
        self.clip = next;
        self.pos = 0;
        self.lp_l = OnePoleLp::default();
        self.lp_r = OnePoleLp::default();
        if let Some(ref c) = self.clip {
            let frames = c.frames().max(3);
            let desired = (LOOP_XFADE_SECS * SAMPLE_RATE as f32) as usize;
            let xfade = desired.min(frames / 3).max(1);
            self.xfade = xfade;
            self.loop_len = (frames - xfade).max(1);
        } else {
            self.xfade = 1;
            self.loop_len = 1;
        }
    }

    pub fn reseed(&mut self, rng: &mut Rng) {
        if self.loop_len > 1 {
            self.pos = rng.range_usize(0, self.loop_len);
        }
    }

    #[inline]
    pub fn next_frame(&mut self, intensity: f32) -> (f32, f32) {
        let Some(ref clip) = self.clip else {
            return (0.0, 0.0);
        };
        let pos = self.pos;
        let (raw_l, raw_r) = if pos < self.xfade {
            let t = pos as f32 / self.xfade as f32;
            let angle = t * FRAC_PI_2;
            let w_out = angle.cos();
            let w_in = angle.sin();
            let (ol, or) = clip.sample_pair(self.loop_len + pos);
            let (il, ir) = clip.sample_pair(pos);
            (ol * w_out + il * w_in, or * w_out + ir * w_in)
        } else {
            clip.sample_pair(pos)
        };
        self.pos = if pos + 1 >= self.loop_len { 0 } else { pos + 1 };

        let fc = 2200.0 + 13_800.0 * intensity;
        let gain = 0.78 + 0.34 * intensity;
        (
            self.lp_l.process(raw_l, fc) * gain,
            self.lp_r.process(raw_r, fc) * gain,
        )
    }
}

#[derive(Clone, Default)]
struct ThunderVoice {
    clip: Option<Arc<SampleClip>>,
    pos: f64,
    rate: f64,
    amp_l: f32,
    amp_r: f32,
    flip_lr: bool,
    frames_played: usize,
}

impl ThunderVoice {
    #[inline]
    fn is_active(&self) -> bool {
        self.clip.is_some()
    }

    #[inline]
    fn next_frame(&mut self) -> (f32, f32) {
        let Some(ref clip) = self.clip else {
            return (0.0, 0.0);
        };
        let frames = clip.frames();
        if frames < 2 || self.pos >= (frames - 1) as f64 {
            self.clip = None;
            return (0.0, 0.0);
        }
        let idx = self.pos as usize;
        let frac = (self.pos - idx as f64) as f32;
        let (l0, r0) = clip.sample_pair(idx);
        let (l1, r1) = clip.sample_pair((idx + 1).min(frames - 1));
        let sl = l0 + (l1 - l0) * frac;
        let sr = r0 + (r1 - r0) * frac;
        let (ul, ur) = if self.flip_lr { (sr, sl) } else { (sl, sr) };

        // 15 ms gentle linear start fade to prevent any abrupt onset clicks.
        let ramp_len = (0.015 * SAMPLE_RATE as f32) as usize;
        let ramp = if self.frames_played < ramp_len {
            self.frames_played as f32 / ramp_len.max(1) as f32
        } else {
            1.0
        };
        self.frames_played += 1;
        self.pos += self.rate;
        (ul * self.amp_l * ramp, ur * self.amp_r * ramp)
    }
}

/// Stochastic multi-clip thunder player with subtle rate/pan variation per strike.
pub struct OneShotThunderPlayer {
    clips: Vec<Arc<SampleClip>>,
    voices: [ThunderVoice; 2],
    cursor: usize,
    last_clip_idx: usize,
    cooldown_samples: usize,
    lp_l: OnePoleLp,
    lp_r: OnePoleLp,
}

impl OneShotThunderPlayer {
    pub fn new(rng: &mut Rng) -> Self {
        Self {
            clips: Vec::new(),
            voices: [ThunderVoice::default(), ThunderVoice::default()],
            cursor: 0,
            last_clip_idx: usize::MAX,
            cooldown_samples: (rng.range_f32(0.15, 0.45) * SAMPLE_RATE as f32) as usize,
            lp_l: OnePoleLp::default(),
            lp_r: OnePoleLp::default(),
        }
    }

    pub fn set_clips(&mut self, next: Vec<Arc<SampleClip>>) {
        let same = self.clips.len() == next.len()
            && self
                .clips
                .iter()
                .zip(next.iter())
                .all(|(a, b)| Arc::ptr_eq(a, b));
        if same {
            return;
        }
        self.clips = next;
        self.last_clip_idx = usize::MAX;
        // Let existing voices finish only if clips still overlap, else clear cleanly.
        for v in &mut self.voices {
            if let Some(ref vc) = v.clip
                && !self.clips.iter().any(|c| Arc::ptr_eq(c, vc))
            {
                *v = ThunderVoice::default();
            }
        }
    }

    pub fn notify_activated(&mut self, rng: &mut Rng) {
        let any_active = self.voices.iter().any(ThunderVoice::is_active);
        let soon = (0.45 * SAMPLE_RATE as f32) as usize;
        if !any_active && self.cooldown_samples > soon {
            self.cooldown_samples = (rng.range_f32(0.15, 0.35) * SAMPLE_RATE as f32) as usize;
        }
    }

    pub fn reseed(&mut self, rng: &mut Rng) {
        self.cooldown_samples = (rng.range_f32(0.15, 0.45) * SAMPLE_RATE as f32) as usize;
    }

    fn trigger(&mut self, rng: &mut Rng, intensity: f32) {
        if self.clips.is_empty() {
            return;
        }
        let n = self.clips.len();
        let mut pick = rng.range_usize(0, n);
        if n >= 2 && pick == self.last_clip_idx {
            pick = (pick + 1 + rng.range_usize(0, n - 1)) % n;
        }
        self.last_clip_idx = pick;

        let rate = rng.range_f32(0.93, 1.07) as f64;
        let pan = rng.range_f32(-0.52, 0.52);
        let angle = (pan + 1.0) * 0.25 * PI;
        let amp = rng.range_f32(0.85, 1.15) * (0.82 + 0.24 * intensity);
        let amp_l = angle.cos() * std::f32::consts::SQRT_2 * amp;
        let amp_r = angle.sin() * std::f32::consts::SQRT_2 * amp;
        let flip_lr = rng.chance(0.5);

        let slot = self.cursor;
        self.cursor = (slot + 1) % self.voices.len();
        self.voices[slot] = ThunderVoice {
            clip: Some(self.clips[pick].clone()),
            pos: 0.0,
            rate,
            amp_l,
            amp_r,
            flip_lr,
            frames_played: 0,
        };
    }

    #[inline]
    pub fn next_frame(&mut self, rng: &mut Rng, intensity: f32) -> (f32, f32) {
        if self.clips.is_empty() {
            return (0.0, 0.0);
        }
        if self.cooldown_samples == 0 {
            self.trigger(rng, intensity);
            let wait_s = ((14.0 - 9.5 * intensity) * rng.range_f32(0.75, 1.35)).max(2.8);
            self.cooldown_samples = (wait_s * SAMPLE_RATE as f32) as usize;
        } else {
            self.cooldown_samples -= 1;
        }

        let mut acc_l = 0.0f32;
        let mut acc_r = 0.0f32;
        for v in &mut self.voices {
            if v.is_active() {
                let (vl, vr) = v.next_frame();
                acc_l += vl;
                acc_r += vr;
            }
        }
        let fc = 1400.0 + 11_000.0 * intensity;
        let presence = 0.80 + 0.30 * intensity;
        (
            self.lp_l.process(acc_l, fc) * presence,
            self.lp_r.process(acc_r, fc) * presence,
        )
    }
}

// ---------------------------------------------------------------- Managed file helpers

/// Validates an audio sample file and copies it into `<cache_dir>/soundscapes/`.
pub fn import_soundscape_sample(src: &Path, cache_dir: &Path) -> Result<PathBuf> {
    let _ = inspect_sample_file(src)?;
    let dir = cache_dir.join("soundscapes");
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let name = src.file_name().ok_or_else(|| anyhow!("invalid sample filename"))?;
    let dest = dir.join(name);
    let same = std::fs::canonicalize(src)
        .ok()
        .zip(std::fs::canonicalize(&dest).ok())
        .is_some_and(|(a, b)| a == b);
    if !same {
        let tmp = dir.join(format!("{}.part", name.to_string_lossy()));
        std::fs::copy(src, &tmp).with_context(|| format!("copying {} to {}", src.display(), tmp.display()))?;
        std::fs::rename(&tmp, &dest).with_context(|| format!("moving {} into {}", tmp.display(), dest.display()))?;
    }
    Ok(dest)
}

/// Scans `<cache_dir>/soundscapes/` for supported audio clip files (sorted by filename).
pub fn discover_soundscape_samples(cache_dir: &Path) -> Vec<PathBuf> {
    let dir = cache_dir.join("soundscapes");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut found: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|x| x.path()))
        .filter(|p| is_supported_sample_path(p) && seen.insert(p.clone()))
        .collect();
    found.sort();
    found
}

/// Permanently deletes an audio sample after verifying it resides in a managed `soundscapes/` folder.
pub fn remove_soundscape_sample(path: &Path, allowed_roots: &[&Path]) -> Result<()> {
    let canon = std::fs::canonicalize(path)
        .with_context(|| format!("locating soundscape clip {}", path.display()))?;
    if !canon.is_file() || !is_supported_sample_path(&canon) {
        bail!("not a supported soundscape audio file: {}", path.display());
    }
    let in_managed_dir = canon.parent().is_some_and(|parent| {
        allowed_roots.iter().any(|root| {
            std::fs::canonicalize(root.join("soundscapes"))
                .ok()
                .as_deref()
                == Some(parent)
        })
    });
    if !in_managed_dir {
        bail!("refusing to remove file outside Studio's soundscapes folder");
    }
    std::fs::remove_file(&canon)
        .with_context(|| format!("removing soundscape clip {}", canon.display()))?;
    Ok(())
}

#[cfg(test)]
pub(crate) fn make_test_wav(seconds: f32, sample_rate: u32) -> Vec<u8> {
    let frames = (seconds * sample_rate as f32) as usize;
    let data_bytes = (frames * 2) as u32;
    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    let mut rng = Rng::new(0x1234_5678);
    let mut state = 0.0f32;
    for _ in 0..frames {
        state = state * 0.9 + rng.signed_f32() * 0.15;
        let s = (state.clamp(-1.0, 1.0) * 20000.0) as i16;
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fx::MasterFx;

    #[test]
    fn all_bundled_starter_clips_decode_cleanly_with_stereo_width() {
        for layer in SoundLayer::NATURE {
            let keys = bundled_keys_for(layer);
            assert!(!keys.is_empty(), "{layer:?} missing bundled starter clip(s)");
            for &key in keys {
                let clip = decode_bundled(key, Some(layer))
                    .unwrap_or_else(|e| panic!("failed decoding {key}: {e:#}"));
                assert!(clip.duration_secs >= 5.0, "{key} too short: {}s", clip.duration_secs);
                assert!(clip.frames() >= SAMPLE_RATE as usize * 5);

                let mut sum_sq = 0.0f64;
                let mut diff_sq = 0.0f64;
                let mut peak = 0.0f32;
                for frame in 0..clip.frames() {
                    let (l, r) = clip.sample_pair(frame);
                    assert!(l.is_finite() && r.is_finite(), "{key} non-finite sample");
                    peak = peak.max(l.abs()).max(r.abs());
                    sum_sq += (l as f64) * (l as f64) + (r as f64) * (r as f64);
                    let d = (l - r) as f64;
                    diff_sq += d * d;
                }
                let rms = (sum_sq / (clip.frames() as f64 * 2.0)).sqrt() as f32;
                let stereo_diff = (diff_sq / clip.frames() as f64).sqrt() as f32;
                assert!(rms > 0.015, "{key} RMS too low: {rms}");
                assert!(peak <= 0.90, "{key} peak too hot: {peak}");
                assert!(stereo_diff > 0.002, "{key} not stereo decorrelated: {stereo_diff}");
            }
        }
    }

    #[test]
    fn loop_player_crossfades_without_clicks_across_boundary() {
        let clip = decode_bundled("bundled:roof_rain.mp3", Some(SoundLayer::RoofRain)).unwrap();
        let mut player = LoopSamplePlayer::new();
        player.set_clip(Some(clip));
        let loop_len = player.loop_len;
        let xfade = player.xfade;
        assert!(loop_len > xfade && xfade > 1000);

        let mut fx = MasterFx::new();
        let total = loop_len + xfade + 512;
        let mut prev_l = 0.0f32;
        let mut max_wrap_jump = 0.0f32;
        for f in 0..total {
            let (sl, sr) = player.next_frame(0.5);
            let (l, r) = fx.process_clean(sl, sr);
            assert!(l.is_finite() && r.is_finite() && l.abs() <= 0.96 && r.abs() <= 0.96);
            if f > 0 && ((f >= loop_len - 4 && f <= loop_len + 4) || (f >= xfade - 4 && f <= xfade + 4)) {
                max_wrap_jump = max_wrap_jump.max((l - prev_l).abs());
            }
            prev_l = l;
        }
        assert!(
            max_wrap_jump < 0.25,
            "unexpected discontinuity across crossfade/loop seam: {max_wrap_jump}"
        );
    }

    #[test]
    fn thunder_oneshot_triggers_promptly_varies_clips_and_never_clips() {
        let clips: Vec<Arc<SampleClip>> = bundled_keys_for(SoundLayer::Thunder)
            .iter()
            .map(|k| decode_bundled(k, Some(SoundLayer::Thunder)).unwrap())
            .collect();
        let mut rng = Rng::new(0x7475_6E64);
        let mut player = OneShotThunderPlayer::new(&mut rng);
        player.set_clips(clips);

        let mut seen = HashSet::new();
        let mut peak = 0.0f32;
        let mut sum_sq = 0.0f64;
        // 1 second check: must trigger immediately on startup
        for _ in 0..SAMPLE_RATE {
            let (l, r) = player.next_frame(&mut rng, 0.75);
            assert!(l.is_finite() && r.is_finite());
            peak = peak.max(l.abs()).max(r.abs());
            sum_sq += (l as f64) * (l as f64) + (r as f64) * (r as f64);
        }
        assert!(peak > 0.15, "thunder did not trigger promptly in first second: peak={peak}");
        let rms = (sum_sq / (SAMPLE_RATE as f64 * 2.0)).sqrt() as f32;
        assert!(rms > 0.015, "thunder RMS too low: {rms}");

        // Trigger multiple strikes and confirm multiple distinct thunder clips are chosen
        for _ in 0..12 {
            player.trigger(&mut rng, 0.9);
            seen.insert(player.last_clip_idx);
        }
        assert!(seen.len() >= 3, "expected varied thunder clips across strikes, got {seen:?}");
    }

    #[test]
    fn suggest_layer_from_name_classifies_all_nature_categories() {
        assert_eq!(suggest_layer_from_name("tin_roof_rain_01.wav"), Some(SoundLayer::TinRoofRain));
        assert_eq!(suggest_layer_from_name("Rain On Car Roof.mp3"), Some(SoundLayer::TinRoofRain));
        assert_eq!(suggest_layer_from_name("rain-on-window-cozy.ogg"), Some(SoundLayer::RoofRain));
        assert_eq!(suggest_layer_from_name("Indoor_Roof_Rain.flac"), Some(SoundLayer::RoofRain));
        assert_eq!(suggest_layer_from_name("Heavy_Rain_Outside.mp3"), Some(SoundLayer::Rain));
        assert_eq!(suggest_layer_from_name("Distant_Thunder_Crack.mp3"), Some(SoundLayer::Thunder));
        assert_eq!(suggest_layer_from_name("Pacific_Ocean_Surf.ogg"), Some(SoundLayer::Ocean));
        assert_eq!(suggest_layer_from_name("Crackling_Fireplace.wav"), Some(SoundLayer::Fireplace));
        assert_eq!(suggest_layer_from_name("Mountain_Brook.flac"), Some(SoundLayer::Stream));
        assert_eq!(suggest_layer_from_name("Canopy_Forest_Wind.ogg"), Some(SoundLayer::Wind));
        assert_eq!(suggest_layer_from_name("random_recording.wav"), None);
    }

    #[test]
    fn import_inspect_and_remove_soundscape_sample_work() {
        let dir = std::env::temp_dir().join(format!("localbeat-sample-io-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let good = dir.join("Window_Rain_Test.wav");
        let bad = dir.join("corrupt.mp3");
        let unsupported = dir.join("sound.opus");
        std::fs::write(&good, make_test_wav(1.0, 22_050)).unwrap();
        std::fs::write(&bad, b"NOT AN AUDIO FILE AT ALL").unwrap();
        std::fs::write(&unsupported, b"OggS....").unwrap();

        assert!(import_soundscape_sample(&bad, &dir).is_err());
        assert!(import_soundscape_sample(&unsupported, &dir).is_err());
        assert!(discover_soundscape_samples(&dir).is_empty());

        let dest = import_soundscape_sample(&good, &dir).unwrap();
        assert_eq!(discover_soundscape_samples(&dir), vec![dest.clone()]);
        let info = inspect_sample_file(&dest).unwrap();
        assert_eq!(info.name, "Window_Rain_Test.wav");
        assert_eq!(info.sample_rate, 22_050);
        assert_eq!(info.suggested_layer, Some(SoundLayer::RoofRain));

        let clip = decode_sample_file(&dest, false, true).unwrap();
        assert!(clip.duration_secs >= 0.9);
        assert!(clip.frames() >= 40_000);

        // Removing outside managed dir fails; removing inside succeeds
        assert!(remove_soundscape_sample(&good, &[&dir]).is_err());
        remove_soundscape_sample(&dest, &[&dir]).unwrap();
        assert!(!dest.exists());

        std::fs::remove_dir_all(&dir).ok();
    }
}
