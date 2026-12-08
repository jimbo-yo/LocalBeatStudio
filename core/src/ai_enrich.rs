//! AI-assisted genre, subgenre and mood enrichment.
//!
//! Exports unenriched albums with a canonical taxonomy (Broad Genre -> Subgenres
//! + Moods) as a self-contained prompt for any AI of the user's choice, parses
//! the AI's JSON reply into a persistent review queue, supports flagging
//! questionable albums for a follow-up AI discussion (with full tracklists and
//! user notes), and writes approved tags directly into the audio files:
//!   - GENRE (multi-value): [BroadGenre, Subgenre1, Subgenre2?]
//!   - MOOD (multi-value): [Mood1, Mood2, Mood3?]
//!   - LOCALBEAT_AI_ENRICHED: taxonomy version (e.g. "v1")

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use lofty::TextEncoding;
use lofty::config::{ParseOptions, ParsingMode, WriteOptions};
use lofty::file::FileType;
use lofty::id3::v2::{ExtendedTextFrame, Frame, FrameId, Id3v2Tag, TextInformationFrame};
use lofty::mp4::{Atom, AtomData, AtomIdent, Ilst, Mp4File};
use lofty::mpeg::MpegFile;
use lofty::ogg::tag::VorbisComments;
use lofty::ogg::{OpusFile, VorbisFile};
use lofty::prelude::*;
use lofty::tag::{ItemKey, Tag};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::borrow::Cow;

use crate::library::{Album, Library, norm};

pub const AI_ENRICHED_KEY: &str = "LOCALBEAT_AI_ENRICHED";
pub const ENERGY_KEY: &str = "LOCALBEAT_ENERGY";
pub const TEMPO_KEY: &str = "LOCALBEAT_TEMPO";
pub const VOCAL_KEY: &str = "LOCALBEAT_VOCAL";
pub const FAMILIARITY_KEY: &str = "LOCALBEAT_FAMILIARITY";
pub const OCCASION_KEY: &str = "LOCALBEAT_OCCASION";
pub const SONG_YEAR_KEY: &str = "LOCALBEAT_SONG_YEAR";

pub const MP4_AI_ENRICHED_KEY: &str = "----:com.apple.iTunes:LOCALBEAT_AI_ENRICHED";
pub const MP4_MOOD_KEY: &str = "----:com.apple.iTunes:MOOD";
pub const MP4_ENERGY_KEY: &str = "----:com.apple.iTunes:LOCALBEAT_ENERGY";
pub const MP4_TEMPO_KEY: &str = "----:com.apple.iTunes:LOCALBEAT_TEMPO";
pub const MP4_VOCAL_KEY: &str = "----:com.apple.iTunes:LOCALBEAT_VOCAL";
pub const MP4_FAMILIARITY_KEY: &str = "----:com.apple.iTunes:LOCALBEAT_FAMILIARITY";
pub const MP4_OCCASION_KEY: &str = "----:com.apple.iTunes:LOCALBEAT_OCCASION";
pub const MP4_SONG_YEAR_KEY: &str = "----:com.apple.iTunes:LOCALBEAT_SONG_YEAR";
pub const DEFAULT_BATCH_SIZE: usize = 5;
/// Most subgenres an album or song may carry (the AI is asked for 1–2). More
/// is a broken proposal (2026-12-08: a few songs got almost every subgenre).
pub const MAX_SUBGENRES: usize = 3;

fn too_many_subgenres(n: usize) -> Option<String> {
    (n > MAX_SUBGENRES).then(|| format!("{n} subgenres: keep at most {MAX_SUBGENRES}"))
}
pub const DEFAULT_API_CHUNK_ALBUMS: usize = 3;
pub const DEFAULT_API_CHUNK_SONGS: usize = 45;

pub const ENERGIES: [&str; 3] = ["Low", "Medium", "High"];
pub const TEMPOS: [&str; 3] = ["Slow", "Mid", "Fast"];
pub const VOCALS: [&str; 3] = ["Vocal", "Instrumental", "Spoken"];
pub const FAMILIARITIES: [&str; 3] = ["Hit", "Album cut", "Deep cut"];

// ---------------------------------------------------------------- taxonomy

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BroadGenre {
    pub name: String,
    pub subgenres: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Taxonomy {
    pub version: String,
    pub broad_genres: Vec<BroadGenre>,
    /// Subgenres allowed alongside *any* broad genre (e.g. "Christmas").
    #[serde(default)]
    pub cross_cutting_subgenres: Vec<String>,
    pub moods: Vec<String>,
    /// Setting/activity tags per song (e.g. "Dinner Party", "Road Trip").
    #[serde(default)]
    pub occasions: Vec<String>,
}

impl Taxonomy {
    /// Current default v2 taxonomy (ADR-0001).
    pub fn default_v2() -> Self {
        let bg = |name: &str, subs: &[&str]| BroadGenre {
            name: name.to_string(),
            subgenres: subs.iter().map(|s| (*s).to_string()).collect(),
        };
        Taxonomy {
            version: "v2".to_string(),
            broad_genres: vec![
                bg(
                    "Rock",
                    &[
                        "Classic Rock",
                        "Hard Rock",
                        "Blues Rock",
                        "Southern Rock",
                        "Progressive Rock",
                        "Psychedelic Rock",
                        "Glam Rock",
                        "Heartland Rock",
                        "Folk Rock",
                        "Soft Rock",
                        "Garage Rock",
                        "Punk Rock",
                        "Surf & Rockabilly",
                    ],
                ),
                bg(
                    "Alternative & Indie",
                    &[
                        "Alternative Rock",
                        "Indie Rock",
                        "Indie Pop",
                        "Jangle Pop",
                        "Post-Punk",
                        "New Wave",
                        "Grunge",
                        "Britpop",
                        "Shoegaze & Dream Pop",
                        "College Rock",
                        "Indie Folk",
                    ],
                ),
                bg(
                    "Metal",
                    &[
                        "Heavy Metal",
                        "Glam Metal",
                        "Thrash Metal",
                        "Progressive Metal",
                        "Alt-Metal & Nu Metal",
                    ],
                ),
                bg(
                    "Pop",
                    &[
                        "Pop Rock",
                        "Synth-Pop",
                        "Dance Pop",
                        "Art Pop",
                        "Baroque & Chamber Pop",
                        "Power Pop",
                        "Adult Contemporary",
                        "Vocal Pop",
                    ],
                ),
                bg(
                    "Folk & Country",
                    &[
                        "Contemporary Folk",
                        "Traditional Folk",
                        "Singer-Songwriter",
                        "Americana",
                        "Alt-Country",
                        "Classic Country",
                        "Outlaw Country",
                        "Bluegrass",
                        "Celtic",
                    ],
                ),
                bg(
                    "Blues & Soul",
                    &[
                        "Electric Blues",
                        "Acoustic & Delta Blues",
                        "Classic Soul",
                        "Motown",
                        "Funk",
                        "Gospel",
                    ],
                ),
                bg(
                    "Jazz",
                    &[
                        "Bebop & Hard Bop",
                        "Cool & Modal Jazz",
                        "Vocal Jazz",
                        "Jazz Fusion",
                        "Smooth Jazz",
                        "Swing & Big Band",
                    ],
                ),
                bg(
                    "Hip-Hop & R&B",
                    &[
                        "Golden Age Hip-Hop",
                        "Modern Hip-Hop",
                        "Contemporary R&B",
                        "Neo-Soul",
                    ],
                ),
                bg(
                    "Electronic",
                    &[
                        "Ambient",
                        "Downtempo & Trip-Hop",
                        "House & Techno",
                        "Synthwave & Electropop",
                        "IDM & Experimental",
                    ],
                ),
                bg(
                    "Classical",
                    &[
                        "Orchestral & Symphonic",
                        "Chamber Music",
                        "Solo Piano",
                        "Opera & Choral",
                        "Baroque",
                        "Modern Classical",
                    ],
                ),
                bg(
                    "Soundtracks & Stage",
                    &[
                        "Film Score",
                        "Movie Soundtrack",
                        "Musical Theatre",
                        "Video Game",
                    ],
                ),
                bg(
                    "World & Reggae",
                    &[
                        "Reggae & Dub",
                        "Ska",
                        "Latin",
                        "Afrobeat & African",
                        "World Fusion",
                    ],
                ),
            ],
            cross_cutting_subgenres: vec!["Christmas".to_string()],
            moods: [
                "Upbeat",
                "Energetic",
                "Driving",
                "Chill",
                "Acoustic",
                "Melancholy",
                "Introspective",
                "Gritty",
                "Soulful",
                "Dreamy",
                "Epic",
                "Playful",
                "Nostalgic",
            ]
            .into_iter()
            .map(String::from)
            .collect(),
            occasions: [
                "Dinner Party",
                "Studying",
                "Working Out",
                "Walking in the Woods",
                "Road Trip",
                "Morning Coffee",
                "Hosting / Hangout",
                "Rainy Day",
                "Focused Work",
                "Unwinding",
                "Late Night",
                "Children's Gathering",
            ]
            .into_iter()
            .map(String::from)
            .collect(),
        }
    }

    /// Backwards-compatible alias kept for existing callers/tests.
    pub fn default_v1() -> Self {
        Self::default_v2()
    }

    pub fn file(config_dir: &Path) -> PathBuf {
        config_dir.join("ai-taxonomy.json")
    }

    /// Upgrades a loaded v1 taxonomy in place to v2 while preserving any user
    /// edits to genres, subgenres, or moods. Returns true if upgraded.
    pub fn upgrade_to_v2(&mut self) -> bool {
        if self.version != "v1" {
            return false;
        }
        let def = Self::default_v2();
        self.version = "v2".to_string();
        if self.cross_cutting_subgenres.is_empty() {
            self.cross_cutting_subgenres = def.cross_cutting_subgenres;
        }
        // Move "Late Night" out of moods (emotional tone) into occasions (setting).
        self.moods.retain(|m| !m.eq_ignore_ascii_case("Late Night"));
        if self.occasions.is_empty() {
            self.occasions = def.occasions;
        }
        true
    }

    /// Loads `<config>/ai-taxonomy.json`, upgrading v1 to v2 or writing v2 defaults if absent.
    pub fn load(config_dir: &Path) -> Self {
        let f = Self::file(config_dir);
        if let Ok(bytes) = std::fs::read(&f) {
            if let Ok(mut t) = serde_json::from_slice::<Taxonomy>(&bytes) {
                if !t.broad_genres.is_empty() && !t.moods.is_empty() {
                    if t.upgrade_to_v2() {
                        let _ = t.save(config_dir);
                    }
                    return t;
                }
            }
        }
        let t = Self::default_v2();
        let _ = t.save(config_dir);
        t
    }

    pub fn save(&self, config_dir: &Path) -> Result<()> {
        let f = Self::file(config_dir);
        std::fs::create_dir_all(config_dir)?;
        let tmp = f.with_extension("json.part");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(&tmp, &f)?;
        Ok(())
    }

    pub fn broad_names(&self) -> Vec<&str> {
        self.broad_genres.iter().map(|b| b.name.as_str()).collect()
    }

    pub fn all_subgenres(&self) -> Vec<&str> {
        self.broad_genres
            .iter()
            .flat_map(|b| b.subgenres.iter().map(String::as_str))
            .chain(self.cross_cutting_subgenres.iter().map(String::as_str))
            .collect()
    }

    pub fn subgenres_for(&self, broad: &str) -> Vec<&str> {
        self.broad_genres
            .iter()
            .find(|b| b.name.eq_ignore_ascii_case(broad))
            .map(|b| b.subgenres.iter().map(String::as_str).collect())
            .unwrap_or_default()
    }

    pub fn canonical_broad<'a>(&'a self, s: &str) -> Option<&'a str> {
        let q = norm(s);
        self.broad_genres
            .iter()
            .find(|b| norm(&b.name) == q)
            .map(|b| b.name.as_str())
    }

    pub fn canonical_subgenre<'a>(&'a self, s: &str) -> Option<&'a str> {
        let q = norm(s);
        self.broad_genres
            .iter()
            .flat_map(|b| b.subgenres.iter())
            .chain(self.cross_cutting_subgenres.iter())
            .find(|sub| norm(sub) == q)
            .map(String::as_str)
    }

    pub fn canonical_mood<'a>(&'a self, s: &str) -> Option<&'a str> {
        let q = norm(s);
        self.moods.iter().find(|m| norm(m) == q).map(String::as_str)
    }

    pub fn canonical_occasion<'a>(&'a self, s: &str) -> Option<&'a str> {
        let q = norm(s);
        self.occasions.iter().find(|o| norm(o) == q).map(String::as_str)
    }

    pub fn canonical_energy(s: &str) -> Option<&'static str> {
        match norm(s).as_str() {
            "low" => Some("Low"),
            "medium" | "med" | "mid" => Some("Medium"),
            "high" => Some("High"),
            _ => None,
        }
    }

    pub fn canonical_tempo(s: &str) -> Option<&'static str> {
        match norm(s).as_str() {
            "slow" => Some("Slow"),
            "mid" | "medium" | "moderate" => Some("Mid"),
            "fast" => Some("Fast"),
            _ => None,
        }
    }

    pub fn canonical_vocal(s: &str) -> Option<&'static str> {
        match norm(s).as_str() {
            "vocal" | "vocals" => Some("Vocal"),
            "instrumental" => Some("Instrumental"),
            "spoken" | "spoken word" => Some("Spoken"),
            _ => None,
        }
    }

    pub fn canonical_familiarity(s: &str) -> Option<&'static str> {
        match norm(s).replace('-', " ").as_str() {
            "hit" | "single" | "classic hit" => Some("Hit"),
            "album cut" | "album track" | "albumcut" => Some("Album cut"),
            "deep cut" | "deep track" | "deepcut" => Some("Deep cut"),
            _ => None,
        }
    }

    /// Formats the allowed taxonomy cleanly for an AI prompt.
    pub fn prompt_block(&self) -> String {
        let mut out = String::new();
        out.push_str("### Allowed Broad Genres & Subgenres\n");
        for bg in &self.broad_genres {
            out.push_str(&format!("- **{}**: {}\n", bg.name, bg.subgenres.join(", ")));
        }
        if !self.cross_cutting_subgenres.is_empty() {
            out.push_str("\n### Cross-Cutting Subgenres (may be added to ANY Broad Genre)\n");
            out.push_str(&self.cross_cutting_subgenres.join(", "));
            out.push('\n');
        }
        out.push_str("\n### Allowed Moods (emotional tone, 1–3 per song)\n");
        out.push_str(&self.moods.join(", "));
        out.push('\n');
        if !self.occasions.is_empty() {
            out.push_str("\n### Allowed Occasions (activity/setting, 0–2 per song)\n");
            out.push_str(&self.occasions.join(", "));
            out.push('\n');
        }
        out.push_str(
            "\n### Fixed Per-Song Attributes\n\
             - **energy**: `Low`, `Medium`, `High`\n\
             - **tempo**: `Slow`, `Mid`, `Fast`\n\
             - **vocal**: `Vocal`, `Instrumental`, `Spoken`\n\
             - **familiarity**: `Hit`, `Album cut`, `Deep cut`\n",
        );
        out
    }
}

// ---------------------------------------------------------------- IDs & pending store

/// Compact 8-hex-char ID for an album (avoids control chars in `Album::key` when
/// sending to an AI).
pub fn album_id(album_key: &str) -> String {
    format!("{:x}", md5::compute(album_key.as_bytes()))[..8].to_string()
}

/// Compact 8-hex-char ID for a song on an album, deterministic across local and
/// music-server copies of the same recording.
pub fn song_id(album_key: &str, song: &crate::library::Song) -> String {
    let key = format!(
        "{album_key}\0{}\0{}\0{}",
        song.disc.unwrap_or(1),
        song.track.unwrap_or(0),
        norm(&song.title)
    );
    format!("{:x}", md5::compute(key.as_bytes()))[..8].to_string()
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum Confidence {
    Low,
    Medium,
    High,
}

impl Confidence {
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "high" => Confidence::High,
            "low" => Confidence::Low,
            _ => Confidence::Medium,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Confidence::High => "High",
            Confidence::Medium => "Medium",
            Confidence::Low => "Low",
        }
    }
}

/// Per-song v2 classification inside an album [`Proposal`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SongProposal {
    pub song_id: String,
    #[serde(default)]
    pub disc: Option<u32>,
    #[serde(default)]
    pub track: Option<u32>,
    pub title: String,
    #[serde(default)]
    pub artist: String,
    /// Optional per-song genre override (for compilations, soundtracks, or genre outliers).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub broad_genre: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subgenres: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub christmas: Option<bool>,
    #[serde(default)]
    pub moods: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub energy: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tempo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vocal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub familiarity: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub occasions: Vec<String>,
    /// Original recording year when different from the album's release year.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub song_year: Option<u16>,
    pub confidence: Confidence,
    #[serde(default)]
    pub ai_note: String,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default)]
    pub flagged: bool,
    #[serde(default)]
    pub user_note: String,
}

impl SongProposal {
    pub fn revalidate(&mut self, tax: &Taxonomy) {
        self.warnings.clear();
        if let Some(bg) = &mut self.broad_genre {
            let trimmed = bg.trim();
            if trimmed.is_empty() {
                self.broad_genre = None;
            } else if let Some(c) = tax.canonical_broad(trimmed) {
                *bg = c.to_string();
            } else {
                self.warnings.push(format!("song broad genre \"{trimmed}\" is not in taxonomy"));
            }
        }
        for sub in &mut self.subgenres {
            if let Some(c) = tax.canonical_subgenre(sub) {
                *sub = c.to_string();
            } else if !sub.trim().is_empty() {
                self.warnings.push(format!("song subgenre \"{}\" is not in taxonomy", sub.trim()));
            }
        }
        // Normalize "Christmas" appearing in song subgenres into the christmas flag too.
        if self.subgenres.iter().any(|s| s.eq_ignore_ascii_case("Christmas")) {
            self.christmas = Some(true);
            self.subgenres.retain(|s| !s.eq_ignore_ascii_case("Christmas"));
        }
        if let Some(w) = too_many_subgenres(self.subgenres.len()) {
            self.warnings.push(format!("song: {w}"));
        }
        for m in &mut self.moods {
            if let Some(c) = tax.canonical_mood(m) {
                *m = c.to_string();
            } else if !m.trim().is_empty() {
                self.warnings.push(format!("mood \"{}\" is not in taxonomy", m.trim()));
            }
        }
        for o in &mut self.occasions {
            if let Some(c) = tax.canonical_occasion(o) {
                *o = c.to_string();
            } else if !o.trim().is_empty() {
                self.warnings.push(format!("occasion \"{}\" is not in taxonomy", o.trim()));
            }
        }
        if let Some(e) = &mut self.energy {
            if let Some(c) = Taxonomy::canonical_energy(e) {
                *e = c.to_string();
            } else if !e.trim().is_empty() {
                self.warnings.push(format!("energy \"{}\" must be Low/Medium/High", e.trim()));
            }
        }
        if let Some(t) = &mut self.tempo {
            if let Some(c) = Taxonomy::canonical_tempo(t) {
                *t = c.to_string();
            } else if !t.trim().is_empty() {
                self.warnings.push(format!("tempo \"{}\" must be Slow/Mid/Fast", t.trim()));
            }
        }
        if let Some(v) = &mut self.vocal {
            if let Some(c) = Taxonomy::canonical_vocal(v) {
                *v = c.to_string();
            } else if !v.trim().is_empty() {
                self.warnings.push(format!("vocal \"{}\" must be Vocal/Instrumental/Spoken", v.trim()));
            }
        }
        if let Some(f) = &mut self.familiarity {
            if let Some(c) = Taxonomy::canonical_familiarity(f) {
                *f = c.to_string();
            } else if !f.trim().is_empty() {
                self.warnings.push(format!("familiarity \"{}\" must be Hit/Album cut/Deep cut", f.trim()));
            }
        }
        if let Some(y) = self.song_year {
            if !(1000..=9999).contains(&y) {
                self.warnings.push(format!("song_year {y} out of range"));
                self.song_year = None;
            }
        }
    }

    pub fn needs_attention(&self) -> bool {
        self.flagged || self.confidence != Confidence::High || !self.warnings.is_empty()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Proposal {
    pub album_id: String,
    pub album_key: String,
    pub artist: String,
    pub album: String,
    pub year: Option<u16>,
    #[serde(default)]
    pub old_genres: Vec<String>,
    #[serde(default)]
    pub old_moods: Vec<String>,
    pub broad_genre: String,
    #[serde(default)]
    pub subgenres: Vec<String>,
    /// True when the album itself is Christmas music (cross-cutting subgenre).
    #[serde(default)]
    pub christmas: bool,
    /// Album-level fallback moods (used when `songs` is empty, e.g. legacy v1).
    #[serde(default)]
    pub moods: Vec<String>,
    /// Per-song v2 proposals (empty only for legacy v1 imports).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub songs: Vec<SongProposal>,
    pub confidence: Confidence,
    #[serde(default)]
    pub ai_note: String,
    /// Out-of-taxonomy values returned by the AI (surfaced in amber in the Review UI).
    #[serde(default)]
    pub warnings: Vec<String>,
    /// Marked by the user for a follow-up AI discussion.
    #[serde(default)]
    pub flagged: bool,
    /// Optional user guidance sent into the follow-up AI discussion.
    #[serde(default)]
    pub user_note: String,
}

impl Proposal {
    /// Album-level `GENRE` list: broad genre first, then distinct subgenres,
    /// plus cross-cutting `"Christmas"` when marked.
    pub fn final_genres(&self) -> Vec<String> {
        compose_genres(&self.broad_genre, &self.subgenres, self.christmas)
    }

    /// Computes the full `SongAiTags` to write to a specific song on this album,
    /// inheriting album Genre/Subgenre/Christmas unless overridden on the song.
    pub fn effective_song_tags(&self, song: &SongProposal, version: &str) -> SongAiTags {
        let broad = song
            .broad_genre
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&self.broad_genre);
        let subs: &[String] = if song.broad_genre.is_some() || !song.subgenres.is_empty() {
            &song.subgenres
        } else {
            &self.subgenres
        };
        let is_xmas = song.christmas.unwrap_or(self.christmas);
        let genres = compose_genres(broad, subs, is_xmas);
        let moods = if !song.moods.is_empty() { song.moods.clone() } else { self.moods.clone() };
        SongAiTags {
            genres,
            moods,
            energy: song.energy.clone(),
            tempo: song.tempo.clone(),
            vocal: song.vocal.clone(),
            familiarity: song.familiarity.clone(),
            occasions: song.occasions.clone(),
            song_year: song.song_year,
            ai_enriched: Some(version.to_string()),
        }
    }

    /// Recomputes out-of-taxonomy warnings after an import or inline edit.
    pub fn revalidate(&mut self, tax: &Taxonomy) {
        self.warnings.clear();
        if self.broad_genre.trim().is_empty() {
            self.warnings.push("missing broad genre".into());
        } else if let Some(c) = tax.canonical_broad(&self.broad_genre) {
            self.broad_genre = c.to_string();
        } else {
            self.warnings.push(format!(
                "broad genre \"{}\" is not in taxonomy",
                self.broad_genre
            ));
        }
        for sub in &mut self.subgenres {
            if let Some(c) = tax.canonical_subgenre(sub) {
                *sub = c.to_string();
            } else if !sub.trim().is_empty() {
                self.warnings
                    .push(format!("subgenre \"{}\" is not in taxonomy", sub.trim()));
            }
        }
        if self.subgenres.iter().any(|s| s.eq_ignore_ascii_case("Christmas")) {
            self.christmas = true;
            self.subgenres.retain(|s| !s.eq_ignore_ascii_case("Christmas"));
        }
        if let Some(w) = too_many_subgenres(self.subgenres.len()) {
            self.warnings.push(w);
        }
        for m in &mut self.moods {
            if let Some(c) = tax.canonical_mood(m) {
                *m = c.to_string();
            } else if !m.trim().is_empty() {
                self.warnings
                    .push(format!("mood \"{}\" is not in taxonomy", m.trim()));
            }
        }
        for s in &mut self.songs {
            s.revalidate(tax);
        }
    }

    /// Why this proposal must not be written: an album or song with more than
    /// [`MAX_SUBGENRES`] subgenres. Checked again when applying, whatever the
    /// review queue says.
    pub fn subgenre_problem(&self) -> Option<String> {
        let count = |subs: &[String]| subs.iter().filter(|s| !s.trim().is_empty() && !s.eq_ignore_ascii_case("Christmas")).count();
        if let Some(w) = too_many_subgenres(count(&self.subgenres)) {
            return Some(format!("the album has {w}"));
        }
        self.songs.iter().find_map(|s| too_many_subgenres(count(&s.subgenres)).map(|w| format!("“{}” has {w}", s.title)))
    }

    pub fn has_any_flag(&self) -> bool {
        self.flagged || self.songs.iter().any(|s| s.flagged)
    }

    pub fn total_warnings(&self) -> usize {
        self.warnings.len() + self.songs.iter().map(|s| s.warnings.len()).sum::<usize>()
    }

    /// True when the album and every song in it are High confidence, unflagged,
    /// and free of taxonomy warnings (eligible for exception-based auto-apply).
    pub fn is_high_confidence_clean(&self) -> bool {
        !self.flagged
            && self.confidence == Confidence::High
            && self.warnings.is_empty()
            && self.songs.iter().all(|s| !s.needs_attention())
    }

    pub fn needs_attention(&self) -> bool {
        !self.is_high_confidence_clean()
    }
}

fn compose_genres(broad: &str, subs: &[String], christmas: bool) -> Vec<String> {
    let mut out = Vec::new();
    let b = broad.trim();
    if !b.is_empty() {
        out.push(b.to_string());
    }
    for s in subs {
        let t = s.trim();
        if !t.is_empty() && !out.iter().any(|x| x.eq_ignore_ascii_case(t)) {
            out.push(t.to_string());
        }
    }
    if christmas && !out.iter().any(|x| x.eq_ignore_ascii_case("Christmas")) {
        out.push("Christmas".to_string());
    }
    out
}

/// Persistent review queue saved in `<config>/ai-enrich/pending.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PendingStore {
    pub items: BTreeMap<String, Proposal>,
}

impl PendingStore {
    pub fn dir(config_dir: &Path) -> PathBuf {
        config_dir.join("ai-enrich")
    }

    pub fn file(config_dir: &Path) -> PathBuf {
        Self::dir(config_dir).join("pending.json")
    }

    pub fn exports_dir(config_dir: &Path) -> PathBuf {
        Self::dir(config_dir).join("exports")
    }

    pub fn backups_dir(config_dir: &Path) -> PathBuf {
        Self::dir(config_dir).join("backups")
    }

    pub fn load(config_dir: &Path) -> Self {
        std::fs::read(Self::file(config_dir))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, config_dir: &Path) -> Result<()> {
        let f = Self::file(config_dir);
        std::fs::create_dir_all(f.parent().unwrap())?;
        let tmp = f.with_extension("json.part");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(&tmp, &f)?;
        Ok(())
    }
}

// ---------------------------------------------------------------- stats, chunking & export

#[derive(Debug, Clone, Copy, Default)]
pub struct EnrichStats {
    pub total_albums: usize,
    pub enriched_current: usize,
    pub enriched_older: usize,
    pub total_songs: usize,
    pub songs_enriched_current: usize,
    pub songs_enriched_older: usize,
    pub pending_review: usize,
    pub remaining_to_export: usize,
    pub remaining_songs: usize,
    pub flagged: usize,
}

pub fn stats(lib: &Library, tax: &Taxonomy, pending: &PendingStore) -> EnrichStats {
    let mut s = EnrichStats {
        total_albums: lib.albums.len(),
        total_songs: lib.songs.len(),
        pending_review: pending.items.len(),
        flagged: pending.items.values().filter(|p| p.has_any_flag()).count(),
        ..Default::default()
    };
    for song in &lib.songs {
        match song.ai_enriched.as_deref() {
            Some(v) if v == tax.version => s.songs_enriched_current += 1,
            Some(_) => s.songs_enriched_older += 1,
            None => {}
        }
    }
    for a in &lib.albums {
        let id = album_id(&a.key);
        match a.ai_enriched.as_deref() {
            Some(v) if v == tax.version => s.enriched_current += 1,
            other => {
                if other.is_some() {
                    s.enriched_older += 1;
                }
                if !pending.items.contains_key(&id) {
                    s.remaining_to_export += 1;
                    s.remaining_songs += a.songs.len();
                }
            }
        }
    }
    s
}

#[derive(Debug, Clone)]
pub struct ExportOptions {
    pub batch_size: usize,
    /// When true, include albums already tagged with the current taxonomy version.
    pub include_enriched: bool,
    /// When true, include albums already waiting in the pending review queue.
    pub include_pending: bool,
}

impl Default for ExportOptions {
    fn default() -> Self {
        ExportOptions {
            batch_size: DEFAULT_BATCH_SIZE,
            include_enriched: false,
            include_pending: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ExportBatch {
    pub prompt: String,
    pub album_ids: Vec<String>,
    pub song_count: usize,
    pub total_candidates: usize,
    pub remaining_after: usize,
}

fn is_compilation_artist(artist: &str) -> bool {
    let a = norm(artist);
    a.is_empty()
        || a == "various artists"
        || a == "various"
        || a == "soundtrack"
        || a == "compilations"
}

/// Returns candidate albums for enrichment (skipping already-current and/or pending albums).
pub fn candidate_albums<'a>(
    lib: &'a Library,
    tax: &Taxonomy,
    pending: &PendingStore,
    include_enriched: bool,
    include_pending: bool,
) -> Vec<&'a Album> {
    lib.albums
        .iter()
        .filter(|a| {
            let id = album_id(&a.key);
            let enriched = a.ai_enriched.as_deref() == Some(tax.version.as_str());
            (include_enriched || !enriched) && (include_pending || !pending.items.contains_key(&id))
        })
        .collect()
}

/// Packs albums into API-friendly chunks (at most `max_albums` albums and
/// `max_songs` songs per chunk; a single huge box set gets its own chunk).
pub fn chunk_albums<'a>(albums: &[&'a Album], max_albums: usize, max_songs: usize) -> Vec<Vec<&'a Album>> {
    let max_albums = max_albums.max(1);
    let max_songs = max_songs.max(1);
    let mut chunks: Vec<Vec<&'a Album>> = Vec::new();
    let mut cur: Vec<&'a Album> = Vec::new();
    let mut cur_songs = 0usize;
    for &a in albums {
        let n = a.songs.len();
        if !cur.is_empty() && (cur.len() >= max_albums || cur_songs + n > max_songs) {
            chunks.push(std::mem::take(&mut cur));
            cur_songs = 0;
        }
        cur.push(a);
        cur_songs += n;
    }
    if !cur.is_empty() {
        chunks.push(cur);
    }
    chunks
}

/// Static system prompt containing the v2 taxonomy, classification rules, and
/// JSON output schema (ideal for provider prompt caching across chunks).
pub fn system_prompt(tax: &Taxonomy) -> String {
    let mut prompt = String::new();
    prompt.push_str("# LocalBeat Song-Level Genre, Mood & Attribute Enrichment (v2)\n\n");
    prompt.push_str(
        "Classify each album and EVERY song on it so the user can explore forgotten deep cuts, \
         shuffle by mood or occasion, and build AI playlists.\n\n",
    );
    prompt.push_str(&tax.prompt_block());
    prompt.push_str(
        "\n### Rules\n\
         1. **STRICT VOCABULARY**: Every `broad_genre`, `subgenres` entry, `moods` entry, `occasions` entry, and fixed attribute MUST be copied verbatim from the allowed lists above. Never invent new labels and never place a Mood (such as `Acoustic`) into `subgenres`.\n\
         2. For each album, pick **exactly 1 `broad_genre`** and **1–2 `subgenres`** from the allowed lists. Set `\"christmas\": true` if the whole album is Christmas music.\n\
         3. For **every song** in `songs`, preserve its exact `id` and classify:\n\
            - `moods`: **1–3** emotional moods from Allowed Moods (reflecting that specific song, not just the album average).\n\
            - `energy`: `Low`, `Medium`, or `High`.\n\
            - `tempo`: `Slow`, `Mid`, or `Fast`.\n\
            - `vocal`: `Vocal`, `Instrumental`, or `Spoken`.\n\
            - `familiarity`: `Hit` (major single / signature song), `Album cut` (well-known album track), or `Deep cut` (lesser-known track).\n\
            - `occasions`: **0–2** settings/activities from Allowed Occasions that genuinely fit the song.\n\
            - Optional per-song overrides (omit or set null unless needed): `broad_genre`, `subgenres`, `christmas` (for compilations, soundtracks, or genuine genre-outlier / Christmas tracks on a regular album), and `song_year` (4-digit original recording year ONLY when it differs from the album year, e.g. compilations or greatest hits).\n\
         4. Set `confidence` (`\"high\"`, `\"medium\"`, or `\"low\"`) on both the album and each song. Use `\"medium\"` or `\"low\"` (with a short `note`) whenever a track is obscure or ambiguous.\n\
         5. Return **only** a valid JSON object matching this exact schema:\n\n\
         ```json\n\
         {\n\
           \"albums\": [\n\
             {\n\
               \"id\": \"a1b2c3d4\",\n\
               \"broad_genre\": \"Rock\",\n\
               \"subgenres\": [\"Classic Rock\", \"Blues Rock\"],\n\
               \"christmas\": false,\n\
               \"confidence\": \"high\",\n\
               \"note\": \"\",\n\
               \"songs\": [\n\
                 {\n\
                   \"id\": \"9f8e7d6c\",\n\
                   \"moods\": [\"Driving\", \"Gritty\"],\n\
                   \"energy\": \"High\",\n\
                   \"tempo\": \"Fast\",\n\
                   \"vocal\": \"Vocal\",\n\
                   \"familiarity\": \"Hit\",\n\
                   \"occasions\": [\"Road Trip\", \"Working Out\"],\n\
                   \"confidence\": \"high\",\n\
                   \"note\": \"\"\n\
                 }\n\
               ]\n\
             }\n\
           ]\n\
         }\n\
         ```\n",
    );
    prompt
}

/// User prompt payload for one chunk of albums (with full tracklists and song IDs).
pub fn user_prompt_for_albums(lib: &Library, albums: &[&Album]) -> String {
    let rows: Vec<Value> = albums
        .iter()
        .map(|a| {
            let songs: Vec<Value> = a
                .songs
                .iter()
                .map(|&idx| {
                    let s = &lib.songs[idx];
                    let mut o = json!({
                        "id": song_id(&a.key, s),
                        "title": s.title,
                    });
                    if let Some(d) = s.disc.filter(|&d| d > 1 || a.discs > 1) {
                        o["disc"] = json!(d);
                    }
                    if let Some(t) = s.track {
                        o["track"] = json!(t);
                    }
                    if !s.artist.is_empty() && norm(&s.artist) != norm(&a.artist) {
                        o["artist"] = json!(s.artist);
                    }
                    o
                })
                .collect();
            let mut ao = json!({
                "id": album_id(&a.key),
                "artist": a.artist,
                "album": a.title,
                "year": a.year,
                "existing_genres": a.genres,
                "songs": songs,
            });
            if is_compilation_artist(&a.artist) {
                ao["compilation"] = json!(true);
            }
            ao
        })
        .collect();
    format!(
        "Classify the following albums and every song in each album. Return ONLY the JSON object.\n\n```json\n{}\n```\n",
        serde_json::to_string_pretty(&rows).unwrap_or_default()
    )
}

/// Builds a self-contained prompt (system + user) for manual copy/paste fallback.
pub fn export_batch_prompt(
    lib: &Library,
    tax: &Taxonomy,
    pending: &PendingStore,
    opts: &ExportOptions,
) -> Option<ExportBatch> {
    let candidates = candidate_albums(lib, tax, pending, opts.include_enriched, opts.include_pending);
    if candidates.is_empty() {
        return None;
    }
    let total_candidates = candidates.len();
    let take = opts.batch_size.max(1).min(total_candidates);
    let chosen = &candidates[..take];
    let album_ids: Vec<String> = chosen.iter().map(|a| album_id(&a.key)).collect();
    let song_count: usize = chosen.iter().map(|a| a.songs.len()).sum();

    let mut prompt = system_prompt(tax);
    prompt.push_str("\n### Albums & Songs to Classify\n\n");
    prompt.push_str(&user_prompt_for_albums(lib, chosen));

    Some(ExportBatch {
        prompt,
        album_ids,
        song_count,
        total_candidates,
        remaining_after: total_candidates - take,
    })
}

/// Builds a focused follow-up discussion prompt for albums/songs flagged as
/// questionable, including track details, previous AI guesses, and user notes.
pub fn export_followup_prompt(
    lib: &Library,
    tax: &Taxonomy,
    pending: &PendingStore,
) -> Option<(String, usize)> {
    let flagged: Vec<&Proposal> = pending.items.values().filter(|p| p.has_any_flag()).collect();
    if flagged.is_empty() {
        return None;
    }
    let by_key: HashMap<&str, &Album> = lib.albums.iter().map(|a| (a.key.as_str(), a)).collect();

    let mut prompt = String::new();
    prompt.push_str("# LocalBeat Song-Level Genre, Mood & Attribute Follow-Up\n\n");
    prompt.push_str(
        "These albums/songs had questionable or ambiguous labels. Please briefly explain your reasoning \
         and include an updated ```json code block (v2 schema, keeping every album and song `id`) \
         that I can import straight back into LocalBeat Studio.\n\n",
    );
    prompt.push_str(&tax.prompt_block());
    prompt.push_str("\n### Questionable items\n\n");

    for p in &flagged {
        let yr = p.year.map(|y| format!(" ({y})")).unwrap_or_default();
        prompt.push_str(&format!(
            "#### {} — {}{} [`id`: `{}`]\n",
            p.artist, p.album, yr, p.album_id
        ));
        prompt.push_str(&format!(
            "- **Previous album proposal**: Genre: `{}` · Subgenres: `{}`{} (confidence: {})\n",
            p.broad_genre,
            p.subgenres.join(", "),
            if p.christmas { " · Christmas" } else { "" },
            p.confidence.label()
        ));
        if !p.ai_note.trim().is_empty() {
            prompt.push_str(&format!("- **Previous AI note**: {}\n", p.ai_note.trim()));
        }
        if !p.user_note.trim().is_empty() {
            prompt.push_str(&format!("- **My note**: {}\n", p.user_note.trim()));
        }
        if !p.old_genres.is_empty() {
            prompt.push_str(&format!(
                "- **Existing file genres**: {}\n",
                p.old_genres.join(", ")
            ));
        }
        if !p.songs.is_empty() {
            prompt.push_str("- **Songs**:\n");
            for sp in &p.songs {
                if !p.flagged && !sp.flagged && sp.warnings.is_empty() {
                    continue;
                }
                let trk = sp.track.map(|t| format!("{t:02}. ")).unwrap_or_default();
                prompt.push_str(&format!(
                    "  - {trk}{} [`id`: `{}`]: moods=[{}], energy={}, tempo={}, vocal={}, fam={}, occasions=[{}] ({})\n",
                    sp.title,
                    sp.song_id,
                    sp.moods.join(", "),
                    sp.energy.as_deref().unwrap_or("?"),
                    sp.tempo.as_deref().unwrap_or("?"),
                    sp.vocal.as_deref().unwrap_or("?"),
                    sp.familiarity.as_deref().unwrap_or("?"),
                    sp.occasions.join(", "),
                    sp.confidence.label()
                ));
                if !sp.user_note.trim().is_empty() {
                    prompt.push_str(&format!("    - My note: {}\n", sp.user_note.trim()));
                }
            }
        } else if let Some(a) = by_key.get(p.album_key.as_str()) {
            let titles: Vec<String> = a.songs.iter().take(30).map(|&i| lib.songs[i].title.clone()).collect();
            if !titles.is_empty() {
                prompt.push_str("- **Songs**: ");
                prompt.push_str(&titles.join(" / "));
                prompt.push('\n');
            }
        }
        prompt.push('\n');
    }
    prompt.push_str(
        "### Output JSON schema (after your brief notes)\n\
         ```json\n\
         {\"albums\": [{\"id\": \"...\", \"broad_genre\": \"...\", \"subgenres\": [...], \"christmas\": false, \"confidence\": \"high\", \"note\": \"\", \"songs\": [{\"id\": \"...\", \"moods\": [...], \"energy\": \"Medium\", \"tempo\": \"Mid\", \"vocal\": \"Vocal\", \"familiarity\": \"Album cut\", \"occasions\": [...], \"confidence\": \"high\", \"note\": \"\"}]}]}\n\
         ```\n",
    );
    Some((prompt, flagged.len()))
}

// ---------------------------------------------------------------- tolerant import

#[derive(Debug, Deserialize)]
struct RawResponse {
    albums: Vec<RawAlbum>,
}

#[derive(Debug, Deserialize)]
struct RawSong {
    #[serde(default)]
    id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    broad_genre: Option<String>,
    #[serde(default)]
    subgenres: Vec<String>,
    #[serde(default)]
    christmas: Option<bool>,
    #[serde(default)]
    moods: Vec<String>,
    #[serde(default)]
    energy: Option<String>,
    #[serde(default)]
    tempo: Option<String>,
    #[serde(default)]
    vocal: Option<String>,
    #[serde(default)]
    familiarity: Option<String>,
    #[serde(default)]
    occasions: Vec<String>,
    #[serde(default)]
    song_year: Option<u16>,
    #[serde(default)]
    confidence: String,
    #[serde(default)]
    note: String,
}

#[derive(Debug, Deserialize)]
struct RawAlbum {
    #[serde(default)]
    id: String,
    #[serde(default)]
    artist: String,
    #[serde(default)]
    album: String,
    #[serde(default)]
    broad_genre: String,
    #[serde(default)]
    subgenres: Vec<String>,
    #[serde(default)]
    christmas: bool,
    #[serde(default)]
    moods: Vec<String>,
    #[serde(default)]
    songs: Vec<RawSong>,
    #[serde(default)]
    confidence: String,
    #[serde(default)]
    note: String,
}

#[derive(Debug, Default, Clone)]
pub struct ImportSummary {
    pub added: usize,
    pub updated: usize,
    pub unmatched: Vec<String>,
    pub warning_count: usize,
}

/// Extracts JSON from raw text, markdown fenced code blocks, or prose wrapping a
/// JSON object/array.
fn extract_raw_albums(input: &str) -> Result<Vec<RawAlbum>> {
    let candidates = json_candidates(input);
    let mut last_err = None;
    for c in candidates {
        if let Ok(r) = serde_json::from_str::<RawResponse>(c) {
            return Ok(r.albums);
        }
        if let Ok(arr) = serde_json::from_str::<Vec<RawAlbum>>(c) {
            return Ok(arr);
        }
        if let Err(e) = serde_json::from_str::<RawResponse>(c) {
            last_err = Some(e);
        }
    }
    match last_err {
        Some(e) => bail!("couldn't parse AI JSON response: {e}"),
        None => bail!("no JSON block found in the response"),
    }
}

fn json_candidates(input: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let trimmed = input.trim();
    if !trimmed.is_empty() {
        out.push(trimmed);
    }
    let mut fenced = Vec::new();
    let mut rest = input;
    while let Some(start) = rest.find("```") {
        let after = &rest[start + 3..];
        let Some(nl) = after.find('\n') else { break };
        let body = &after[nl + 1..];
        let Some(end) = body.find("```") else { break };
        let block = body[..end].trim();
        if block.starts_with('{') || block.starts_with('[') {
            fenced.push(block);
        }
        rest = &body[end + 3..];
    }
    fenced.reverse();
    out.extend(fenced);
    if let (Some(a), Some(b)) = (input.find('{'), input.rfind('}')) {
        if a < b {
            out.push(&input[a..=b]);
        }
    }
    if let (Some(a), Some(b)) = (input.find('['), input.rfind(']')) {
        if a < b {
            out.push(&input[a..=b]);
        }
    }
    out
}

/// Parses an AI reply (v2 song-level or legacy v1 album-level) into validated
/// [`Proposal`]s without touching `PendingStore`.
pub fn parse_response(
    text: &str,
    lib: &Library,
    tax: &Taxonomy,
) -> Result<(Vec<Proposal>, Vec<String>)> {
    let raw = extract_raw_albums(text)?;
    if raw.is_empty() {
        bail!("the JSON contained 0 albums");
    }
    let by_id: HashMap<String, &Album> = lib.albums.iter().map(|a| (album_id(&a.key), a)).collect();
    let by_name: HashMap<(String, String), &Album> = lib
        .albums
        .iter()
        .map(|a| ((norm(&a.artist), norm(&a.title)), a))
        .collect();

    let mut proposals = Vec::new();
    let mut unmatched = Vec::new();

    for r in raw {
        let matched = by_id
            .get(&r.id.trim().to_ascii_lowercase())
            .copied()
            .or_else(|| {
                (!r.artist.is_empty() && !r.album.is_empty())
                    .then(|| by_name.get(&(norm(&r.artist), norm(&r.album))).copied())
                    .flatten()
            });
        let Some(album) = matched else {
            let label = if !r.artist.is_empty() || !r.album.is_empty() {
                format!("{} ({} — {})", r.id, r.artist, r.album)
            } else {
                r.id.clone()
            };
            unmatched.push(label);
            continue;
        };

        let id = album_id(&album.key);
        let clean_vec = |v: Vec<String>| -> Vec<String> {
            v.into_iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
        };
        let album_conf = if r.confidence.trim().is_empty() {
            Confidence::High
        } else {
            Confidence::parse(&r.confidence)
        };

        // Match returned per-song entries against the album's actual songs.
        let mut songs_out = Vec::new();
        if !r.songs.is_empty() {
            let mut raw_by_id: HashMap<String, &RawSong> = HashMap::new();
            let mut raw_by_title: HashMap<String, &RawSong> = HashMap::new();
            for rs in &r.songs {
                if !rs.id.trim().is_empty() {
                    raw_by_id.insert(rs.id.trim().to_ascii_lowercase(), rs);
                }
                if !rs.title.trim().is_empty() {
                    raw_by_title.insert(norm(&rs.title), rs);
                }
            }
            for &idx in &album.songs {
                let s = &lib.songs[idx];
                let sid = song_id(&album.key, s);
                if let Some(rs) = raw_by_id.get(&sid).or_else(|| raw_by_title.get(&norm(&s.title))) {
                    let s_conf = if rs.confidence.trim().is_empty() {
                        album_conf
                    } else {
                        Confidence::parse(&rs.confidence)
                    };
                    songs_out.push(SongProposal {
                        song_id: sid,
                        disc: s.disc,
                        track: s.track,
                        title: s.title.clone(),
                        artist: s.artist.clone(),
                        broad_genre: rs.broad_genre.as_deref().and_then(nonempty),
                        subgenres: clean_vec(rs.subgenres.clone()),
                        christmas: rs.christmas,
                        moods: clean_vec(rs.moods.clone()),
                        energy: rs.energy.as_deref().and_then(nonempty),
                        tempo: rs.tempo.as_deref().and_then(nonempty),
                        vocal: rs.vocal.as_deref().and_then(nonempty),
                        familiarity: rs.familiarity.as_deref().and_then(nonempty),
                        occasions: clean_vec(rs.occasions.clone()),
                        song_year: rs.song_year.filter(|&y| (1000..=9999).contains(&y)),
                        confidence: s_conf,
                        ai_note: rs.note.trim().to_string(),
                        warnings: Vec::new(),
                        flagged: false,
                        user_note: String::new(),
                    });
                } else {
                    // Missing song in AI response: mark Low confidence with warning so it surfaces in review.
                    songs_out.push(SongProposal {
                        song_id: sid,
                        disc: s.disc,
                        track: s.track,
                        title: s.title.clone(),
                        artist: s.artist.clone(),
                        broad_genre: None,
                        subgenres: Vec::new(),
                        christmas: None,
                        moods: clean_vec(r.moods.clone()),
                        energy: None,
                        tempo: None,
                        vocal: None,
                        familiarity: None,
                        occasions: Vec::new(),
                        song_year: None,
                        confidence: Confidence::Low,
                        ai_note: String::new(),
                        warnings: vec!["AI response omitted this song".into()],
                        flagged: false,
                        user_note: String::new(),
                    });
                }
            }
        }

        let mut p = Proposal {
            album_id: id,
            album_key: album.key.clone(),
            artist: album.artist.clone(),
            album: album.title.clone(),
            year: album.year,
            old_genres: album.genres.clone(),
            old_moods: album.moods.clone(),
            broad_genre: r.broad_genre.trim().to_string(),
            subgenres: clean_vec(r.subgenres),
            christmas: r.christmas,
            moods: clean_vec(r.moods),
            songs: songs_out,
            confidence: album_conf,
            ai_note: r.note.trim().to_string(),
            warnings: Vec::new(),
            flagged: false,
            user_note: String::new(),
        };
        // Preserve any "omitted song" warnings added above when revalidating.
        let omitted: Vec<(String, String)> = p
            .songs
            .iter()
            .filter_map(|s| s.warnings.first().map(|w| (s.song_id.clone(), w.clone())))
            .collect();
        p.revalidate(tax);
        for (sid, w) in omitted {
            if let Some(sp) = p.songs.iter_mut().find(|s| s.song_id == sid) {
                sp.warnings.push(w);
            }
        }
        proposals.push(p);
    }

    Ok((proposals, unmatched))
}

/// Parses an AI response and merges proposals into `pending`.
pub fn import_response(
    text: &str,
    lib: &Library,
    tax: &Taxonomy,
    pending: &mut PendingStore,
) -> Result<ImportSummary> {
    let (proposals, unmatched) = parse_response(text, lib, tax)?;
    let mut summary = ImportSummary { unmatched, ..Default::default() };
    for mut p in proposals {
        let id = p.album_id.clone();
        if let Some(prev) = pending.items.get(&id) {
            p.user_note = prev.user_note.clone();
            // If this is a partial follow-up that only returned flagged songs, merge into previous songs.
            if !p.songs.is_empty() && !prev.songs.is_empty() {
                for sp in &mut p.songs {
                    if let Some(old_sp) = prev.songs.iter().find(|x| x.song_id == sp.song_id) {
                        if sp.warnings.iter().any(|w| w.contains("omitted")) {
                            *sp = old_sp.clone();
                        } else {
                            sp.user_note = old_sp.user_note.clone();
                        }
                    }
                }
            }
            summary.updated += 1;
        } else {
            summary.added += 1;
        }
        if p.total_warnings() > 0 {
            summary.warning_count += 1;
        }
        pending.items.insert(id, p);
    }
    Ok(summary)
}

/// Saves a prompt to `<config>/ai-enrich/exports/<prefix>-<timestamp>.md`.
pub fn save_prompt_file(config_dir: &Path, prefix: &str, prompt: &str) -> Result<PathBuf> {
    let dir = PendingStore::exports_dir(config_dir);
    std::fs::create_dir_all(&dir)?;
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let path = dir.join(format!("{prefix}-{stamp}.md"));
    std::fs::write(&path, prompt)?;
    Ok(path)
}

// ---------------------------------------------------------------- reading & writing file tags

fn parse_relaxed() -> ParseOptions {
    ParseOptions::new().parsing_mode(ParsingMode::Relaxed)
}

fn mp4_freeform(name: &'static str) -> AtomIdent<'static> {
    AtomIdent::Freeform {
        mean: Cow::Borrowed("com.apple.iTunes"),
        name: Cow::Borrowed(name),
    }
}

fn split_multi(raw: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out = Vec::new();
    for s in raw {
        for part in s.split([';', '\0']) {
            let p = part.trim();
            if !p.is_empty() && !out.iter().any(|x: &String| x.eq_ignore_ascii_case(p)) {
                out.push(p.to_string());
            }
        }
    }
    out
}

/// Reads multi-value `MOOD` from any tag type lofty supports.
pub fn read_moods(tag: &Tag) -> Vec<String> {
    split_multi(tag.get_strings(ItemKey::Mood).map(str::to_string))
}

/// Custom `LOCALBEAT_*` fields read directly from each format's native tag
/// (lofty's generic `Tag` discards custom keys that aren't in `ItemKey`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SongCustomTags {
    pub energy: Option<String>,
    pub tempo: Option<String>,
    pub vocal: Option<String>,
    pub familiarity: Option<String>,
    pub occasions: Vec<String>,
    pub song_year: Option<u16>,
    pub ai_enriched: Option<String>,
}

fn nonempty(s: &str) -> Option<String> {
    let t = s.trim();
    (!t.is_empty()).then(|| t.to_string())
}

fn parse_song_year(s: &str) -> Option<u16> {
    s.trim()
        .parse::<u16>()
        .ok()
        .filter(|&y| (1000..=9999).contains(&y))
}

fn read_custom_vorbis(vc: &VorbisComments) -> SongCustomTags {
    SongCustomTags {
        energy: vc.get(ENERGY_KEY).and_then(nonempty),
        tempo: vc.get(TEMPO_KEY).and_then(nonempty),
        vocal: vc.get(VOCAL_KEY).and_then(nonempty),
        familiarity: vc.get(FAMILIARITY_KEY).and_then(nonempty),
        occasions: split_multi(vc.get_all(OCCASION_KEY).map(str::to_string)),
        song_year: vc.get(SONG_YEAR_KEY).and_then(parse_song_year),
        ai_enriched: vc.get(AI_ENRICHED_KEY).and_then(nonempty),
    }
}

fn id3_user_text(id3: &Id3v2Tag, key: &str) -> Vec<String> {
    id3.iter()
        .filter_map(|frame| match frame {
            Frame::UserText(u) if u.description.eq_ignore_ascii_case(key) => nonempty(&u.content),
            _ => None,
        })
        .collect()
}

fn read_custom_id3(id3: &Id3v2Tag) -> SongCustomTags {
    let first = |k: &str| id3_user_text(id3, k).into_iter().next();
    SongCustomTags {
        energy: first(ENERGY_KEY),
        tempo: first(TEMPO_KEY),
        vocal: first(VOCAL_KEY),
        familiarity: first(FAMILIARITY_KEY),
        occasions: split_multi(id3_user_text(id3, OCCASION_KEY)),
        song_year: first(SONG_YEAR_KEY).as_deref().and_then(parse_song_year),
        ai_enriched: first(AI_ENRICHED_KEY),
    }
}

fn mp4_atom_strings(ilst: &Ilst, key: &'static str) -> Vec<String> {
    ilst.get(&mp4_freeform(key))
        .map(|a| {
            a.data()
                .filter_map(|d| match d {
                    AtomData::UTF8(s) | AtomData::UTF16(s) => nonempty(s),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

fn read_custom_mp4(ilst: &Ilst) -> SongCustomTags {
    let first = |k: &'static str| mp4_atom_strings(ilst, k).into_iter().next();
    SongCustomTags {
        energy: first(ENERGY_KEY),
        tempo: first(TEMPO_KEY),
        vocal: first(VOCAL_KEY),
        familiarity: first(FAMILIARITY_KEY),
        occasions: split_multi(mp4_atom_strings(ilst, OCCASION_KEY)),
        song_year: first(SONG_YEAR_KEY).as_deref().and_then(parse_song_year),
        ai_enriched: first(AI_ENRICHED_KEY),
    }
}

/// Reads all `LOCALBEAT_*` custom tags in one file open from the format's native tag.
pub fn read_custom_tags_path(path: &Path, file_type: FileType) -> SongCustomTags {
    let Ok(mut f) = std::fs::File::open(path) else {
        return SongCustomTags::default();
    };
    let opts = parse_relaxed();
    match file_type {
        FileType::Flac => lofty::flac::FlacFile::read_from(&mut f, opts)
            .ok()
            .and_then(|flac| flac.vorbis_comments().map(read_custom_vorbis))
            .unwrap_or_default(),
        FileType::Vorbis => VorbisFile::read_from(&mut f, opts)
            .ok()
            .map(|v| read_custom_vorbis(v.vorbis_comments()))
            .unwrap_or_default(),
        FileType::Opus => OpusFile::read_from(&mut f, opts)
            .ok()
            .map(|o| read_custom_vorbis(o.vorbis_comments()))
            .unwrap_or_default(),
        FileType::Mpeg => MpegFile::read_from(&mut f, opts)
            .ok()
            .and_then(|m| m.id3v2().map(read_custom_id3))
            .unwrap_or_default(),
        FileType::Mp4 => Mp4File::read_from(&mut f, opts)
            .ok()
            .and_then(|m| m.ilst().map(read_custom_mp4))
            .unwrap_or_default(),
        _ => SongCustomTags::default(),
    }
}

/// Reads all `LOCALBEAT_*` custom tags from `path`, detecting its format automatically.
pub fn read_custom_tags_file(path: &Path) -> SongCustomTags {
    let Ok(probe) = lofty::probe::Probe::open(path) else {
        return SongCustomTags::default();
    };
    let Ok(probe) = probe.guess_file_type() else {
        return SongCustomTags::default();
    };
    let Some(ft) = probe.file_type() else {
        return SongCustomTags::default();
    };
    read_custom_tags_path(path, ft)
}

/// Reads `LOCALBEAT_AI_ENRICHED` directly from the format's native tag.
pub fn read_ai_enriched_path(path: &Path, file_type: FileType) -> Option<String> {
    read_custom_tags_path(path, file_type).ai_enriched
}

/// Complete set of LocalBeat AI-managed tags on a single audio file (v1 & v2).
/// Also used as the undo snapshot (`OldFileTags`) so pre-enrichment state
/// restores cleanly across both v1 and v2 backups.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SongAiTags {
    #[serde(default)]
    pub genres: Vec<String>,
    #[serde(default)]
    pub moods: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub energy: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tempo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vocal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub familiarity: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub occasions: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub song_year: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ai_enriched: Option<String>,
}

pub type OldFileTags = SongAiTags;

impl SongAiTags {
    fn cleaned(&self) -> SongAiTags {
        SongAiTags {
            genres: split_multi(self.genres.iter().cloned()),
            moods: split_multi(self.moods.iter().cloned()),
            energy: self.energy.as_deref().and_then(nonempty),
            tempo: self.tempo.as_deref().and_then(nonempty),
            vocal: self.vocal.as_deref().and_then(nonempty),
            familiarity: self.familiarity.as_deref().and_then(nonempty),
            occasions: split_multi(self.occasions.iter().cloned()),
            song_year: self.song_year.filter(|&y| (1000..=9999).contains(&y)),
            ai_enriched: self.ai_enriched.as_deref().and_then(nonempty),
        }
    }
}

/// Writes all LocalBeat AI-managed tags (`GENRE`, `MOOD`, `LOCALBEAT_ENERGY`,
/// `LOCALBEAT_TEMPO`, `LOCALBEAT_VOCAL`, `LOCALBEAT_FAMILIARITY`,
/// `LOCALBEAT_OCCASION`, `LOCALBEAT_SONG_YEAR`, `LOCALBEAT_AI_ENRICHED`) into
/// `path` using the format's native tag (so custom tags like ACCURATERIP/CDTOC
/// and ORIGINALDATE are never lost), preserving `mtime`. Returns the file's
/// previous values for undo.
pub fn write_song_tags_to_file(path: &Path, tags: &SongAiTags) -> Result<OldFileTags> {
    let orig_mtime = std::fs::metadata(path).and_then(|m| m.modified()).ok();
    let probe = lofty::probe::Probe::open(path)
        .with_context(|| format!("opening {}", path.display()))?
        .guess_file_type()
        .with_context(|| format!("detecting format of {}", path.display()))?;
    let ft = probe
        .file_type()
        .ok_or_else(|| anyhow::anyhow!("unsupported audio format: {}", path.display()))?;

    let clean = tags.cleaned();

    let old = match ft {
        FileType::Flac => {
            let mut flac = {
                let mut f = std::fs::File::open(path)?;
                lofty::flac::FlacFile::read_from(&mut f, parse_relaxed())
                    .with_context(|| format!("reading FLAC {}", path.display()))?
            };
            if flac.vorbis_comments().is_none() {
                flac.set_vorbis_comments(VorbisComments::new());
            }
            let vc = flac.vorbis_comments_mut().unwrap();
            let old = edit_vorbis(vc, &clean);
            flac.save_to_path(path, WriteOptions::default())
                .with_context(|| format!("saving FLAC {}", path.display()))?;
            old
        }
        FileType::Vorbis => {
            let mut v = {
                let mut f = std::fs::File::open(path)?;
                VorbisFile::read_from(&mut f, parse_relaxed())
                    .with_context(|| format!("reading Ogg Vorbis {}", path.display()))?
            };
            let old = edit_vorbis(v.vorbis_comments_mut(), &clean);
            v.save_to_path(path, WriteOptions::default())
                .with_context(|| format!("saving Ogg Vorbis {}", path.display()))?;
            old
        }
        FileType::Opus => {
            let mut o = {
                let mut f = std::fs::File::open(path)?;
                OpusFile::read_from(&mut f, parse_relaxed())
                    .with_context(|| format!("reading Opus {}", path.display()))?
            };
            let old = edit_vorbis(o.vorbis_comments_mut(), &clean);
            o.save_to_path(path, WriteOptions::default())
                .with_context(|| format!("saving Opus {}", path.display()))?;
            old
        }
        FileType::Mpeg => {
            let mut mpeg = {
                let mut f = std::fs::File::open(path)?;
                MpegFile::read_from(&mut f, parse_relaxed())
                    .with_context(|| format!("reading MP3 {}", path.display()))?
            };
            if mpeg.id3v2().is_none() {
                mpeg.set_id3v2(Id3v2Tag::new());
            }
            let id3 = mpeg.id3v2_mut().unwrap();
            fix_id3_languages_in_place(id3);
            let old = edit_id3(id3, &clean);
            save_id3_mp3(id3, path).with_context(|| format!("saving MP3 {}", path.display()))?;
            old
        }
        FileType::Mp4 => {
            let mut mp4 = {
                let mut f = std::fs::File::open(path)?;
                Mp4File::read_from(&mut f, parse_relaxed())
                    .with_context(|| format!("reading MP4 {}", path.display()))?
            };
            if mp4.ilst().is_none() {
                mp4.set_ilst(Ilst::new());
            }
            let ilst = mp4.ilst_mut().unwrap();
            let old = edit_mp4(ilst, &clean);
            ilst.save_to_path(path, WriteOptions::default())
                .with_context(|| format!("saving MP4 {}", path.display()))?;
            old
        }
        other => bail!("retagging {other:?} is not supported ({})", path.display()),
    };

    if let Some(mtime) = orig_mtime {
        let _ = std::fs::File::options()
            .write(true)
            .open(path)
            .and_then(|f| f.set_modified(mtime));
    }
    Ok(old)
}

/// Convenience v1 wrapper writing GENRE, MOOD and LOCALBEAT_AI_ENRICHED.
pub fn write_tags_to_file(
    path: &Path,
    genres: &[String],
    moods: &[String],
    ai_enriched: Option<&str>,
) -> Result<OldFileTags> {
    write_song_tags_to_file(
        path,
        &SongAiTags {
            genres: genres.to_vec(),
            moods: moods.to_vec(),
            ai_enriched: ai_enriched.map(str::to_string),
            ..Default::default()
        },
    )
}

fn set_vorbis_opt(vc: &mut VorbisComments, key: &str, val: Option<&str>) {
    let _ = vc.remove(key);
    if let Some(v) = val {
        vc.insert(key.to_string(), v.to_string());
    }
}

fn edit_vorbis(vc: &mut VorbisComments, tags: &SongAiTags) -> OldFileTags {
    let custom = read_custom_vorbis(vc);
    let old = OldFileTags {
        genres: split_multi(vc.get_all("GENRE").map(str::to_string)),
        moods: split_multi(vc.get_all("MOOD").map(str::to_string)),
        energy: custom.energy,
        tempo: custom.tempo,
        vocal: custom.vocal,
        familiarity: custom.familiarity,
        occasions: custom.occasions,
        song_year: custom.song_year,
        ai_enriched: custom.ai_enriched,
    };
    let _ = vc.remove("GENRE");
    for g in &tags.genres {
        vc.push("GENRE".to_string(), g.clone());
    }
    let _ = vc.remove("MOOD");
    for m in &tags.moods {
        vc.push("MOOD".to_string(), m.clone());
    }
    set_vorbis_opt(vc, ENERGY_KEY, tags.energy.as_deref());
    set_vorbis_opt(vc, TEMPO_KEY, tags.tempo.as_deref());
    set_vorbis_opt(vc, VOCAL_KEY, tags.vocal.as_deref());
    set_vorbis_opt(vc, FAMILIARITY_KEY, tags.familiarity.as_deref());
    let _ = vc.remove(OCCASION_KEY);
    for o in &tags.occasions {
        vc.push(OCCASION_KEY.to_string(), o.clone());
    }
    let year_s = tags.song_year.map(|y| y.to_string());
    set_vorbis_opt(vc, SONG_YEAR_KEY, year_s.as_deref());
    set_vorbis_opt(vc, AI_ENRICHED_KEY, tags.ai_enriched.as_deref());
    old
}

fn set_id3_user_text(id3: &mut Id3v2Tag, key: &str, val: Option<&str>) {
    id3.retain(|f| !matches!(f, Frame::UserText(u) if u.description.eq_ignore_ascii_case(key)));
    if let Some(v) = val {
        id3.insert(Frame::UserText(ExtendedTextFrame::new(
            TextEncoding::UTF8,
            key.to_string(),
            v.to_string(),
        )));
    }
}

fn edit_id3(id3: &mut Id3v2Tag, tags: &SongAiTags) -> OldFileTags {
    let old_genres = id3
        .genres()
        .map(|it| split_multi(it.map(str::to_string)))
        .unwrap_or_default();
    let mood_id = FrameId::Valid(Cow::Borrowed("TMOO"));
    let old_moods = id3
        .get_text(&mood_id)
        .map(|s| split_multi([s.to_string()]))
        .unwrap_or_default();
    let custom = read_custom_id3(id3);

    let genre_id = FrameId::Valid(Cow::Borrowed("TCON"));
    let _ = id3.remove(&genre_id);
    if !tags.genres.is_empty() {
        id3.insert(Frame::Text(TextInformationFrame::new(
            genre_id,
            TextEncoding::UTF8,
            tags.genres.join("\0"),
        )));
    }

    let _ = id3.remove(&mood_id);
    if !tags.moods.is_empty() {
        id3.insert(Frame::Text(TextInformationFrame::new(
            mood_id,
            TextEncoding::UTF8,
            tags.moods.join("\0"),
        )));
    }

    set_id3_user_text(id3, ENERGY_KEY, tags.energy.as_deref());
    set_id3_user_text(id3, TEMPO_KEY, tags.tempo.as_deref());
    set_id3_user_text(id3, VOCAL_KEY, tags.vocal.as_deref());
    set_id3_user_text(id3, FAMILIARITY_KEY, tags.familiarity.as_deref());
    let occ = (!tags.occasions.is_empty()).then(|| tags.occasions.join("; "));
    set_id3_user_text(id3, OCCASION_KEY, occ.as_deref());
    let year_s = tags.song_year.map(|y| y.to_string());
    set_id3_user_text(id3, SONG_YEAR_KEY, year_s.as_deref());
    set_id3_user_text(id3, AI_ENRICHED_KEY, tags.ai_enriched.as_deref());

    OldFileTags {
        genres: old_genres,
        moods: old_moods,
        energy: custom.energy,
        tempo: custom.tempo,
        vocal: custom.vocal,
        familiarity: custom.familiarity,
        occasions: custom.occasions,
        song_year: custom.song_year,
        ai_enriched: custom.ai_enriched,
    }
}

fn set_mp4_opt(ilst: &mut Ilst, key: &'static str, val: Option<&str>) {
    let ident = mp4_freeform(key);
    let _ = ilst.remove(&ident);
    if let Some(v) = val {
        ilst.replace_atom(Atom::new(ident, AtomData::UTF8(v.to_string())));
    }
}

fn edit_mp4(ilst: &mut Ilst, tags: &SongAiTags) -> OldFileTags {
    let custom = read_custom_mp4(ilst);
    let old = OldFileTags {
        genres: ilst
            .genre()
            .map(|g| split_multi([g.into_owned()]))
            .unwrap_or_default(),
        moods: split_multi(mp4_atom_strings(ilst, "MOOD")),
        energy: custom.energy,
        tempo: custom.tempo,
        vocal: custom.vocal,
        familiarity: custom.familiarity,
        occasions: custom.occasions,
        song_year: custom.song_year,
        ai_enriched: custom.ai_enriched,
    };

    if tags.genres.is_empty() {
        ilst.remove_genre();
    } else {
        ilst.set_genre(tags.genres.join("; "));
    }
    let moods = (!tags.moods.is_empty()).then(|| tags.moods.join("; "));
    set_mp4_opt(ilst, "MOOD", moods.as_deref());
    set_mp4_opt(ilst, ENERGY_KEY, tags.energy.as_deref());
    set_mp4_opt(ilst, TEMPO_KEY, tags.tempo.as_deref());
    set_mp4_opt(ilst, VOCAL_KEY, tags.vocal.as_deref());
    set_mp4_opt(ilst, FAMILIARITY_KEY, tags.familiarity.as_deref());
    let occ = (!tags.occasions.is_empty()).then(|| tags.occasions.join("; "));
    set_mp4_opt(ilst, OCCASION_KEY, occ.as_deref());
    let year_s = tags.song_year.map(|y| y.to_string());
    set_mp4_opt(ilst, SONG_YEAR_KEY, year_s.as_deref());
    set_mp4_opt(ilst, AI_ENRICHED_KEY, tags.ai_enriched.as_deref());
    old
}

fn fix_id3_languages_in_place(id3: &mut Id3v2Tag) {
    let valid = |l: &[u8; 3]| l.iter().all(|b| b.is_ascii_alphabetic());
    id3.retain_mut(|frame| {
        match frame {
            Frame::Comment(c) if !valid(&c.language) => {
                c.language = lofty::tag::items::UNKNOWN_LANGUAGE
            }
            Frame::UnsynchronizedText(u) if !valid(&u.language) => {
                u.language = lofty::tag::items::UNKNOWN_LANGUAGE
            }
            _ => {}
        }
        true
    });
}

pub(crate) fn save_id3_mp3(id3: &Id3v2Tag, path: &Path) -> Result<()> {
    if id3.save_to_path(path, WriteOptions::default()).is_ok() {
        return Ok(());
    }
    let orig = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let mut off = 0usize;
    while off + 10 <= orig.len() && &orig[off..off + 3] == b"ID3" {
        let ver = orig[off + 3];
        let flags = orig[off + 5];
        let b = &orig[off + 6..off + 10];
        if b.iter().any(|&x| x & 0x80 != 0) {
            break;
        }
        let body = ((b[0] as usize) << 21)
            | ((b[1] as usize) << 14)
            | ((b[2] as usize) << 7)
            | (b[3] as usize);
        let footer = if ver >= 4 && (flags & 0x10 != 0) {
            10
        } else {
            0
        };
        let next = off
            .saturating_add(10)
            .saturating_add(body)
            .saturating_add(footer);
        if next > orig.len() {
            break;
        }
        off = next;
    }
    let mut out = Vec::with_capacity(orig.len() + 4096);
    id3.dump_to(&mut out, WriteOptions::default())
        .with_context(|| format!("encoding ID3v2 tag for {}", path.display()))?;
    out.extend_from_slice(&orig[off..]);
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("track.mp3");
    let tmp = parent.join(format!(".{name}.retag.tmp"));
    let orig_perms = std::fs::metadata(path).map(|m| m.permissions()).ok();
    std::fs::write(&tmp, &out).with_context(|| format!("writing {}", tmp.display()))?;
    if let Some(perms) = orig_perms {
        let _ = std::fs::set_permissions(&tmp, perms);
    }
    std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::{Origin, ScanStats, Song};

    fn test_lib() -> Library {
        let make = |artist: &str,
                    album: &str,
                    title: &str,
                    year: u16,
                    genres: &[&str],
                    ai: Option<&str>| Song {
            path: PathBuf::from(format!("/m/{artist}/{album}/{title}.flac")),
            size: 100,
            mtime: 1000,
            ctime: 0,
            ctime_nsec: 0,
            tag_schema: 1,
            added: 1000,
            title: title.into(),
            artist: artist.into(),
            album: album.into(),
            album_artist: artist.into(),
            track: Some(1),
            disc: Some(1),
            year: Some(year),
            genre: genres.first().map(|s| s.to_string()),
            genres: genres.iter().map(|s| s.to_string()).collect(),
            moods: Vec::new(),
            energy: None,
            tempo: None,
            vocal: None,
            familiarity: None,
            occasions: Vec::new(),
            song_year: None,
            ai_enriched: ai.map(str::to_string),
            seconds: 200.0,
            codec: "FLAC".into(),
            sample_rate: Some(44100),
            bits: Some(16),
            bitrate: None,
            drm: false,
            origin: Origin::Flac,
            picture: false,
            server_path: Some(format!("{artist}/{album}/{title}.flac")),
        };
        let songs = vec![
            make("10,000 Maniacs", "In My Tribe", "What's the Matter Here?", 1987, &["Rock"], None),
            make("Guns N' Roses", "Appetite for Destruction", "Welcome to the Jungle", 1987, &["Rock"], Some("v1")),
            make("Miles Davis", "Kind of Blue", "So What", 1959, &["Jazz", "Cool & Modal Jazz"], Some("v2")),
        ];
        Library::build(songs, &mut ScanStats::default())
    }

    #[test]
    fn too_many_subgenres_warns_and_blocks_applying() {
        let lib = test_lib();
        let tax = Taxonomy::default_v2();
        let mut pending = PendingStore::default();
        let id = album_id(&lib.albums.iter().find(|a| a.title == "Kind of Blue").unwrap().key);
        let every: Vec<String> = tax.all_subgenres().iter().map(|s| format!("\"{s}\"")).collect();
        let reply = format!(
            "{{\"albums\": [{{\"id\": \"{id}\", \"broad_genre\": \"Jazz\", \"subgenres\": [{}], \"confidence\": \"high\", \"songs\": [{{\"title\": \"So What\", \"moods\": [\"Chill\"], \"confidence\": \"high\"}}]}}]}}",
            every.join(", ")
        );
        import_response(&reply, &lib, &tax, &mut pending).unwrap();
        let p = &pending.items[&id];
        assert!(p.warnings.iter().any(|w| w.contains("keep at most 3")), "{:?}", p.warnings);
        assert!(p.needs_attention());
        assert!(p.subgenre_problem().unwrap().starts_with("the album has"));

        // Three is fine; a song override with four is not.
        let mut ok = p.clone();
        ok.subgenres = vec!["Cool & Modal Jazz".into(), "Vocal Jazz".into(), "Smooth Jazz".into()];
        ok.revalidate(&tax);
        assert!(ok.subgenre_problem().is_none());
        assert!(!ok.warnings.iter().any(|w| w.contains("subgenres")));
        ok.songs[0].subgenres = vec!["Cool & Modal Jazz".into(), "Vocal Jazz".into(), "Smooth Jazz".into(), "Jazz Fusion".into()];
        ok.revalidate(&tax);
        assert!(ok.songs[0].warnings.iter().any(|w| w.contains("keep at most 3")));
        assert!(ok.subgenre_problem().unwrap().contains("So What"));
    }

    #[test]
    fn export_skips_enriched_and_chunks() {
        let lib = test_lib();
        let tax = Taxonomy::default_v2();
        let pending = PendingStore::default();
        let st = stats(&lib, &tax, &pending);
        assert_eq!((st.total_albums, st.enriched_current, st.enriched_older, st.remaining_to_export), (3, 1, 1, 2));

        let batch = export_batch_prompt(
            &lib,
            &tax,
            &pending,
            &ExportOptions {
                batch_size: 1,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(batch.album_ids.len(), 1);
        assert_eq!(batch.total_candidates, 2);
        assert_eq!(batch.remaining_after, 1);
        assert!(batch.prompt.contains("Allowed Broad Genres & Subgenres"));
        assert!(batch.prompt.contains("Allowed Moods"));
        assert!(batch.prompt.contains("Allowed Occasions"));
        assert!(batch.prompt.contains("Christmas"));
        assert!(!batch.prompt.contains("Kind of Blue"));
    }

    #[test]
    fn v1_taxonomy_upgrades_cleanly_to_v2() {
        let mut tax = Taxonomy {
            version: "v1".into(),
            broad_genres: Taxonomy::default_v2().broad_genres,
            cross_cutting_subgenres: Vec::new(),
            moods: vec!["Chill".into(), "Late Night".into(), "Custom Mood".into()],
            occasions: Vec::new(),
        };
        assert!(tax.upgrade_to_v2());
        assert_eq!(tax.version, "v2");
        assert!(tax.cross_cutting_subgenres.iter().any(|s| s == "Christmas"));
        assert!(!tax.moods.iter().any(|m| m.eq_ignore_ascii_case("Late Night")));
        assert!(tax.moods.iter().any(|m| m == "Custom Mood"));
        assert!(tax.occasions.iter().any(|o| o == "Late Night"));
        assert!(tax.occasions.iter().any(|o| o == "Children's Gathering"));
    }

    #[test]
    fn v2_song_level_parse_validation_and_overrides() {
        let lib = test_lib();
        let tax = Taxonomy::default_v2();
        let album = lib.albums.iter().find(|a| a.title == "In My Tribe").unwrap();
        let aid = album_id(&album.key);
        let sid = song_id(&album.key, &lib.songs[album.songs[0]]);

        let reply = format!(
            r#"{{
              "albums": [{{
                "id": "{aid}",
                "broad_genre": "Alternative & Indie",
                "subgenres": ["Jangle Pop", "College Rock"],
                "christmas": false,
                "confidence": "high",
                "note": "",
                "songs": [{{
                  "id": "{sid}",
                  "christmas": true,
                  "moods": ["introspective", "Acoustic"],
                  "energy": "medium",
                  "tempo": "mid",
                  "vocal": "vocal",
                  "familiarity": "deep-cut",
                  "occasions": ["walking in the woods", "rainy day"],
                  "song_year": 1986,
                  "confidence": "high",
                  "note": ""
                }}]
              }}]
            }}"#
        );
        let (props, unmatched) = parse_response(&reply, &lib, &tax).unwrap();
        assert!(unmatched.is_empty());
        assert_eq!(props.len(), 1);
        let p = &props[0];
        assert!(p.is_high_confidence_clean());
        assert_eq!(p.songs.len(), 1);
        let tags = p.effective_song_tags(&p.songs[0], &tax.version);
        assert_eq!(tags.genres, ["Alternative & Indie", "Jangle Pop", "College Rock", "Christmas"]);
        assert_eq!(tags.moods, ["Introspective", "Acoustic"]);
        assert_eq!(tags.energy.as_deref(), Some("Medium"));
        assert_eq!(tags.tempo.as_deref(), Some("Mid"));
        assert_eq!(tags.vocal.as_deref(), Some("Vocal"));
        assert_eq!(tags.familiarity.as_deref(), Some("Deep cut"));
        assert_eq!(tags.occasions, ["Walking in the Woods", "Rainy Day"]);
        assert_eq!(tags.song_year, Some(1986));
        assert_eq!(tags.ai_enriched.as_deref(), Some("v2"));
    }

    #[test]
    fn tolerant_import_validates_and_followup_merges() {
        let lib = test_lib();
        let tax = Taxonomy::default_v1();
        let mut pending = PendingStore::default();
        let maniacs_id = album_id(
            &lib.albums
                .iter()
                .find(|a| a.title == "In My Tribe")
                .unwrap()
                .key,
        );
        let gnr_id = album_id(
            &lib.albums
                .iter()
                .find(|a| a.title == "Appetite for Destruction")
                .unwrap()
                .key,
        );

        let ai_reply = format!(
            "Sure! Here are your albums:\n\n```json\n{{\n  \"albums\": [\n    {{\"id\": \"{maniacs_id}\", \"broad_genre\": \"alternative & indie\", \"subgenres\": [\"jangle pop\", \"College Rock\"], \"moods\": [\"introspective\", \"Acoustic\"], \"confidence\": \"high\", \"note\": \"\"}},\n    {{\"id\": \"{gnr_id}\", \"broad_genre\": \"Rock\", \"subgenres\": [\"Hard Rock\", \"Made Up Genre\"], \"moods\": [\"Energetic\", \"Gritty\"], \"confidence\": \"medium\", \"note\": \"Borderline metal\"}}\n  ]\n}}\n```\nHope that helps!"
        );
        let sum = import_response(&ai_reply, &lib, &tax, &mut pending).unwrap();
        assert_eq!(
            (
                sum.added,
                sum.updated,
                sum.unmatched.len(),
                sum.warning_count
            ),
            (2, 0, 0, 1)
        );

        let m = &pending.items[&maniacs_id];
        assert_eq!(m.broad_genre, "Alternative & Indie");
        assert_eq!(m.subgenres, ["Jangle Pop", "College Rock"]);
        assert_eq!(m.moods, ["Introspective", "Acoustic"]);
        assert!(m.warnings.is_empty());
        assert_eq!(
            m.final_genres(),
            ["Alternative & Indie", "Jangle Pop", "College Rock"]
        );

        // Flag GNR for follow-up discussion.
        let g = pending.items.get_mut(&gnr_id).unwrap();
        assert!(!g.warnings.is_empty());
        g.flagged = true;
        g.user_note = "Keep it Hard Rock + Glam Metal".into();

        let (followup, n) = export_followup_prompt(&lib, &tax, &pending).unwrap();
        assert_eq!(n, 1);
        assert!(followup.contains("Welcome to the Jungle"));
        assert!(followup.contains("Keep it Hard Rock + Glam Metal"));

        // Re-import refined JSON from the follow-up discussion.
        let refined = format!(
            "Agreed! Updated JSON:\n```json\n{{\"albums\":[{{\"id\":\"{gnr_id}\",\"broad_genre\":\"Rock\",\"subgenres\":[\"Hard Rock\",\"Glam Metal\"],\"moods\":[\"Energetic\",\"Gritty\",\"Driving\"],\"confidence\":\"high\",\"note\":\"Refined\"}}]}}\n```"
        );
        let sum2 = import_response(&refined, &lib, &tax, &mut pending).unwrap();
        assert_eq!((sum2.added, sum2.updated, sum2.warning_count), (0, 1, 0));
        let g2 = &pending.items[&gnr_id];
        assert!(!g2.flagged);
        assert!(g2.warnings.is_empty());
        assert_eq!(g2.subgenres, ["Hard Rock", "Glam Metal"]);
    }

    #[test]
    fn write_tags_on_flac_preserves_custom_tags_and_mtime() {
        let dir = std::env::temp_dir().join(format!("localbeat-ai-flac-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("01. Track.flac");
        let frames = vec![0u32; 4410];
        let tags = vec![
            ("TITLE".into(), "What's the Matter Here?".into()),
            ("ARTIST".into(), "10,000 Maniacs".into()),
            ("ALBUM".into(), "In My Tribe".into()),
            ("GENRE".into(), "Rock".into()),
            ("ACCURATERIP".into(), "v2 200".into()),
        ];
        crate::flac_encode::write_flac(&file, &frames, &tags, None, 0).unwrap();
        let orig_mtime = std::fs::metadata(&file).unwrap().modified().unwrap();

        let genres = vec![
            "Alternative & Indie".into(),
            "Jangle Pop".into(),
            "College Rock".into(),
        ];
        let moods = vec!["Introspective".into(), "Acoustic".into()];
        let old = write_tags_to_file(&file, &genres, &moods, Some("v1")).unwrap();
        assert_eq!(old.genres, ["Rock"]);
        assert!(old.moods.is_empty());
        assert_eq!(old.ai_enriched, None);

        // mtime preserved.
        assert_eq!(
            std::fs::metadata(&file).unwrap().modified().unwrap(),
            orig_mtime
        );

        // Tags read back cleanly and ACCURATERIP was NOT lost.
        let flac = crate::flacfile::read_tags(&file).unwrap();
        assert_eq!(flac.tag("ACCURATERIP"), Some("v2 200"));
        assert_eq!(flac.tag(AI_ENRICHED_KEY), Some("v1"));
        assert_eq!(
            read_ai_enriched_path(&file, FileType::Flac).as_deref(),
            Some("v1")
        );

        let tf = lofty::read_from_path(&file).unwrap();
        let t = tf.primary_tag().unwrap();
        assert_eq!(
            t.get_strings(ItemKey::Genre).collect::<Vec<_>>(),
            ["Alternative & Indie", "Jangle Pop", "College Rock"]
        );
        assert_eq!(read_moods(t), ["Introspective", "Acoustic"]);

        // Undo restores old tags and clears LOCALBEAT_AI_ENRICHED.
        write_tags_to_file(&file, &old.genres, &old.moods, old.ai_enriched.as_deref()).unwrap();
        assert_eq!(read_ai_enriched_path(&file, FileType::Flac), None);
        let tf2 = lofty::read_from_path(&file).unwrap();
        assert_eq!(
            tf2.primary_tag()
                .unwrap()
                .get_strings(ItemKey::Genre)
                .collect::<Vec<_>>(),
            ["Rock"]
        );
        assert!(read_moods(tf2.primary_tag().unwrap()).is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_v2_song_tags_round_trip_on_flac_and_mp3() {
        let dir = std::env::temp_dir().join(format!("localbeat-ai-v2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 1. FLAC round-trip + undo + preservation of ACCURATERIP & ORIGINALYEAR
        let flac_file = dir.join("01. Song.flac");
        let frames = vec![0u32; 4410];
        let orig_tags = vec![
            ("TITLE".into(), "White Christmas".into()),
            ("ARTIST".into(), "Bing Crosby".into()),
            ("ALBUM".into(), "Holiday Classics".into()),
            ("GENRE".into(), "Pop".into()),
            ("ORIGINALYEAR".into(), "1995".into()),
            ("ACCURATERIP".into(), "v2 200".into()),
        ];
        crate::flac_encode::write_flac(&flac_file, &frames, &orig_tags, None, 0).unwrap();

        let v2 = SongAiTags {
            genres: vec!["Jazz".into(), "Vocal Jazz".into(), "Christmas".into()],
            moods: vec!["Nostalgic".into(), "Chill".into()],
            energy: Some("Low".into()),
            tempo: Some("Slow".into()),
            vocal: Some("Vocal".into()),
            familiarity: Some("Hit".into()),
            occasions: vec!["Dinner Party".into(), "Children's Gathering".into()],
            song_year: Some(1942),
            ai_enriched: Some("v2".into()),
        };
        let old = write_song_tags_to_file(&flac_file, &v2).unwrap();
        assert_eq!(old.genres, ["Pop"]);
        assert_eq!(old.energy, None);
        assert_eq!(old.song_year, None);

        let custom = read_custom_tags_path(&flac_file, FileType::Flac);
        assert_eq!(custom.energy.as_deref(), Some("Low"));
        assert_eq!(custom.tempo.as_deref(), Some("Slow"));
        assert_eq!(custom.vocal.as_deref(), Some("Vocal"));
        assert_eq!(custom.familiarity.as_deref(), Some("Hit"));
        assert_eq!(custom.occasions, ["Dinner Party", "Children's Gathering"]);
        assert_eq!(custom.song_year, Some(1942));
        assert_eq!(custom.ai_enriched.as_deref(), Some("v2"));

        // Existing non-AI tags untouched.
        let flac = crate::flacfile::read_tags(&flac_file).unwrap();
        assert_eq!(flac.tag("ACCURATERIP"), Some("v2 200"));
        assert_eq!(flac.tag("ORIGINALYEAR"), Some("1995"));

        // Undo clears all v2 fields cleanly.
        write_song_tags_to_file(&flac_file, &old).unwrap();
        assert_eq!(
            read_custom_tags_path(&flac_file, FileType::Flac),
            SongCustomTags::default()
        );

        // 2. MP3 round-trip (including zero-padded fallback path) + undo
        let mp3_file = dir.join("02. Song.mp3");
        let mut init_tag = Id3v2Tag::new();
        init_tag.insert(Frame::Text(TextInformationFrame::new(
            FrameId::Valid(Cow::Borrowed("TIT2")),
            TextEncoding::UTF8,
            "River".to_string(),
        )));
        let mut mp3_bytes = Vec::new();
        init_tag
            .dump_to(&mut mp3_bytes, WriteOptions::default())
            .unwrap();
        let mut frame = vec![0xFF, 0xFB, 0x90, 0x00];
        frame.resize(417, 0xAA);
        mp3_bytes.extend_from_slice(&vec![0u8; 512]);
        mp3_bytes.extend_from_slice(&frame);
        mp3_bytes.extend_from_slice(&frame);
        std::fs::write(&mp3_file, &mp3_bytes).unwrap();

        let old_mp3 = write_song_tags_to_file(&mp3_file, &v2).unwrap();
        assert_eq!(old_mp3, SongAiTags::default());
        let custom_mp3 = read_custom_tags_path(&mp3_file, FileType::Mpeg);
        assert_eq!(custom_mp3, custom);

        write_song_tags_to_file(&mp3_file, &old_mp3).unwrap();
        assert_eq!(
            read_custom_tags_path(&mp3_file, FileType::Mpeg),
            SongCustomTags::default()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
