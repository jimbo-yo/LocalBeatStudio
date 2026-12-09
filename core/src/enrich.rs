//! Tags and cover art for the Miscellaneous library (old .m4a/.mp3 albums
//! with thin tags and no embedded art), found on MusicBrainz by name.
//!
//! For each album folder: read its tracks (title, length, tags), search
//! MusicBrainz for the album, and score each candidate release by how well
//! its tracks line up with the folder's (titles and lengths; the folder may
//! hold only some of the album). A **sure** match is written into the files
//! (tags + embedded front cover, plus `cover.jpg`), after saving the old tags
//! so it can be undone; anything less waits for review or a fingerprint
//! match. Folders whose tracks come from several albums are left for
//! per-track matching.
//!
//! State and undo backups live in `<config>/rip-cd/enrich/`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use lofty::config::WriteOptions;
use lofty::picture::{MimeType, Picture, PictureType};
use lofty::prelude::*;
use lofty::tag::Tag;
use serde_json::{Value, json};

use crate::acoustid::{self, Hit};
use crate::{audio_source, http};

// ---------------------------------------------------------------- local side

#[derive(Debug, Clone)]
pub struct LocalTrack {
    pub path: PathBuf,
    /// TITLE tag, else the file name without its number.
    pub title: String,
    pub seconds: Option<f64>,
    pub album: String,
    pub artist: String,
    pub album_artist: String,
    pub has_cover: bool,
}

#[derive(Debug, Clone)]
pub struct LocalAlbum {
    pub dir: PathBuf,
    /// Folder relative to the Miscellaneous library.
    pub rel: String,
    pub tracks: Vec<LocalTrack>,
    /// What to search for.
    pub album: String,
    pub artist: String,
    /// Tracks tagged with more than one album name: a folder of loose songs.
    pub mixed: bool,
}

/// "03 - Song.m4a" / "1-03 Song.mp3" / "03. Artist - Song.flac" -> "Song".
fn title_from_name(path: &Path) -> String {
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let mut s = stem.trim_start_matches(|c: char| c.is_ascii_digit() || " -._".contains(c)).to_string();
    if let Some((_, b)) = s.rsplit_once(" - ") {
        s = b.to_string();
    }
    if s.is_empty() { stem } else { s }
}

fn most_common(values: impl Iterator<Item = String>) -> String {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for v in values.filter(|v| !v.trim().is_empty()) {
        *counts.entry(v.trim().to_string()).or_default() += 1;
    }
    counts.into_iter().max_by_key(|(_, n)| *n).map(|(v, _)| v).unwrap_or_default()
}

pub fn read_album(dir: &Path, misc_root: &Path) -> Result<LocalAlbum> {
    let rel = dir.strip_prefix(misc_root).unwrap_or(dir).to_string_lossy().replace('\\', "/");
    let mut paths: Vec<PathBuf> = std::fs::read_dir(dir)
        .with_context(|| format!("reading {}", dir.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            let ext = p.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
            p.is_file() && ["m4a", "mp3", "aac", "ogg", "flac"].contains(&ext.as_str())
        })
        .collect();
    paths.sort();
    let mut tracks = Vec::new();
    for path in paths {
        let info = audio_source::read_info(&path).unwrap_or_default();
        let tag = |k: &str| info.tags.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone()).unwrap_or_default();
        let title = Some(tag("TITLE")).filter(|t| !t.is_empty()).unwrap_or_else(|| title_from_name(&path));
        tracks.push(LocalTrack {
            title,
            seconds: info.seconds,
            album: tag("ALBUM"),
            artist: tag("ARTIST"),
            album_artist: tag("ALBUMARTIST"),
            has_cover: info.cover.is_some(),
            path,
        });
    }
    let (folder_artist, folder_album) = crate::phone_sync::split_album(&rel);
    // Several album names = loose songs; near-identical ones ("Cat Came
    // Back" / "The Cat Came Back", disc suffixes) count as one album.
    let names: Vec<&str> = tracks.iter().map(|t| t.album.as_str()).filter(|a| !norm(a).is_empty()).collect();
    let mixed = names.iter().any(|a| names.iter().any(|b| similarity(a, b) < 0.8));
    let album = Some(most_common(tracks.iter().map(|t| t.album.clone()))).filter(|a| !a.is_empty()).unwrap_or(folder_album);
    let artist = Some(most_common(tracks.iter().map(|t| if t.album_artist.is_empty() { t.artist.clone() } else { t.album_artist.clone() })))
        .filter(|a| !a.is_empty())
        .unwrap_or(folder_artist);
    Ok(LocalAlbum { dir: dir.to_path_buf(), rel, tracks, album, artist, mixed })
}

// ---------------------------------------------------------------- comparing names

/// Lower case, letters and digits only, accents dropped ("Björk" =
/// "Bjork"), single spaces; "&" = "and".
pub fn norm(s: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    use unicode_normalization::char::is_combining_mark;
    let s: String = s.nfkd().filter(|c| !is_combining_mark(*c)).collect();
    let s = s.to_lowercase().replace('&', " and ").replace(['’', '‘'], "'");
    let s: String = s.chars().map(|c| if c.is_alphanumeric() { c } else { ' ' }).collect();
    s.split_whitespace()
        .map(|w| match w {
            "vol" => "volume",
            "pt" => "part",
            w => w,
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Without "(Remastered 2009)", "[Live]" and the like.
fn strip_brackets(s: &str) -> String {
    let mut out = String::new();
    let mut depth = 0;
    for c in s.chars() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = (depth - 1).max(0),
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    out
}

/// 0..1: 1 = same title.
pub fn similarity(a: &str, b: &str) -> f64 {
    let (na, nb) = (norm(a), norm(b));
    if na.is_empty() || nb.is_empty() {
        return 0.0;
    }
    if na == nb {
        return 1.0;
    }
    let (sa, sb) = (norm(&strip_brackets(a)), norm(&strip_brackets(b)));
    if !sa.is_empty() && sa == sb {
        return 0.95;
    }
    let wa: std::collections::BTreeSet<&str> = na.split(' ').collect();
    let wb: std::collections::BTreeSet<&str> = nb.split(' ').collect();
    let inter = wa.intersection(&wb).count() as f64;
    let jaccard = inter / (wa.len() + wb.len()) as f64 * 2.0; // Dice coefficient
    if na.contains(&nb) || nb.contains(&na) { jaccard.max(0.8) } else { jaccard }
}

// ---------------------------------------------------------------- MusicBrainz

#[derive(Debug, Clone, Default)]
pub struct CandTrack {
    pub disc: usize,
    pub position: usize,
    pub disc_tracks: usize,
    pub title: String,
    pub artist: String,
    pub artist_ids: Vec<String>,
    pub seconds: Option<f64>,
    pub recording_id: String,
    pub track_id: String,
    pub isrcs: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Candidate {
    pub release_id: String,
    pub release_group_id: String,
    pub title: String,
    pub artist: String,
    pub artist_ids: Vec<String>,
    pub date: String,
    pub original_date: String,
    pub country: String,
    pub status: String,
    pub discs: usize,
    pub tracks: Vec<CandTrack>,
    /// Release group types: "Album", "Compilation", "Live"…
    pub release_types: Vec<String>,
    pub barcode: String,
    pub labels: Vec<String>,
    pub catalog_numbers: Vec<String>,
}

impl Candidate {
    pub fn summary(&self) -> String {
        let mut bits: Vec<&str> = vec![&self.country, &self.date];
        bits.retain(|b| !b.is_empty());
        format!("{} — {} ({}, {} tracks)", self.title, self.artist, bits.join(" "), self.tracks.len())
    }
}

pub(crate) fn url_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// A Lucene phrase for MusicBrainz search.
pub(crate) fn phrase(s: &str) -> String {
    format!("\"{}\"", s.replace(['\\', '"'], " "))
}

fn is_various(artist: &str) -> bool {
    let a = norm(artist);
    a.is_empty() || a == "various artists" || a == "various" || a == "compilations" || a == "soundtrack" || a == "va"
}

/// Whether two album names plausibly name the same album: similar, or most
/// of the shorter one's words are in the longer ("Groove" and "Music From
/// and Inspired by the Motion Picture Groove"). A sound match proves the
/// recordings, not that the folder is that album ("Best of" folders match
/// the studio album their songs first came out on).
pub fn album_names_agree(a: &str, b: &str) -> bool {
    let (a, b) = (clean_album(a), clean_album(b));
    if similarity(&a, &b) >= 0.8 {
        return true;
    }
    let words = |x: &str| norm(x).split_whitespace().map(String::from).collect::<Vec<_>>();
    let (wa, wb) = (words(&a), words(&b));
    let (short, long) = if wa.len() <= wb.len() { (wa, wb) } else { (wb, wa) };
    !short.is_empty() && short.iter().filter(|w| long.contains(w)).count() * 5 >= short.len() * 3
}

/// An album name as iTunes left it, ready to search: `_` (iTunes' stand-in
/// for `:` and `?`) as a space, no disc label ("(Disc 2)", "- Disc 2",
/// "-- Disc 2 (Dawn)", "CD1"), no "[Explicit]"-style brackets, no "-ADVANCE".
pub fn clean_album(album: &str) -> String {
    let s = album.replace('_', " ");
    let lower = s.to_lowercase();
    let mut cut = s.len();
    for marker in ["disc", "disk", "cd"] {
        let mut from = 0;
        while let Some(i) = lower[from..].find(marker).map(|i| i + from) {
            let before_ok = i == 0 || !lower[..i].chars().next_back().is_some_and(|c| c.is_alphanumeric());
            let rest = lower[i + marker.len()..].trim_start();
            if before_ok && rest.starts_with(|c: char| c.is_ascii_digit()) && i > 0 {
                cut = cut.min(i);
            }
            from = i + marker.len();
        }
    }
    let mut s = s[..cut].to_string();
    if let Some(i) = s.to_lowercase().find("-advance") {
        s.truncate(i);
    }
    let s = strip_brackets(&s);
    let s = s.trim().trim_end_matches(|c: char| "-([:,".contains(c) || c.is_whitespace()).trim();
    if s.is_empty() { album.trim().to_string() } else { s.to_string() }
}

/// An artist as iTunes left it: `_` as a space, no "Feat. …" guests.
pub fn clean_artist(artist: &str) -> String {
    let s = artist.replace('_', " ");
    let lower = s.to_lowercase();
    let cut = [" feat. ", " feat ", " featuring ", " ft. "].iter().filter_map(|m| lower.find(m)).min().unwrap_or(s.len());
    s[..cut].trim().to_string()
}

/// Words only, for a loose (not exact-phrase) Lucene search.
fn words(s: &str) -> String {
    let w: String = s.chars().map(|c| if c.is_alphanumeric() || c == '\'' { c } else { ' ' }).collect();
    w.split_whitespace().filter(|w| !matches!(w.to_lowercase().as_str(), "and" | "or" | "not")).collect::<Vec<_>>().join(" ")
}

/// Release IDs MusicBrainz finds for this album name (best first): the exact
/// phrase first, then a looser search by words (the track-by-track scoring
/// still decides whether a candidate fits).
pub fn search(album: &str, artist: &str) -> Result<Vec<String>> {
    let (title, artist) = (clean_album(album), clean_artist(artist));
    let various = is_various(&artist);
    let mut q = format!("release:{}", phrase(&title));
    if !various {
        q.push_str(&format!(" AND artist:{}", phrase(&artist)));
    }
    let ids = search_query(&q)?;
    if !ids.is_empty() || words(&title).is_empty() {
        return Ok(ids);
    }
    let mut q = format!("release:({})", words(&title));
    if !various && !words(&artist).is_empty() {
        q.push_str(&format!(" AND artist:({})", words(&artist)));
    }
    search_query(&q)
}

fn search_query(q: &str) -> Result<Vec<String>> {
    let Some(v) = http::musicbrainz(&format!("release?query={}&limit=10", url_encode(q)))? else { return Ok(Vec::new()) };
    Ok(v["releases"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| r["score"].as_i64().unwrap_or(0) >= 70)
        .filter_map(|r| r["id"].as_str().map(str::to_string))
        .collect())
}

fn s(v: &Value) -> String {
    v.as_str().unwrap_or("").to_string()
}

fn credit(v: &Value) -> (String, Vec<String>) {
    let mut name = String::new();
    let mut ids = Vec::new();
    for c in v.as_array().into_iter().flatten() {
        name.push_str(c["name"].as_str().unwrap_or(""));
        name.push_str(c["joinphrase"].as_str().unwrap_or(""));
        if let Some(id) = c["artist"]["id"].as_str() {
            ids.push(id.to_string());
        }
    }
    (name, ids)
}

pub fn parse_candidate(r: &Value) -> Option<Candidate> {
    let (artist, artist_ids) = credit(&r["artist-credit"]);
    let mut tracks = Vec::new();
    let media: Vec<&Value> = r["media"]
        .as_array()?
        .iter()
        // Any audio medium (CD, vinyl, digital...): a song's tags don't
        // depend on the format. Not video discs.
        .filter(|m| {
            let f = m["format"].as_str().unwrap_or("").to_lowercase();
            !(f.contains("dvd") || f.contains("blu-ray") || f.contains("vhs") || f.contains("video"))
        })
        .collect();
    for (i, m) in media.iter().enumerate() {
        let list = m["tracks"].as_array().cloned().unwrap_or_default();
        for t in &list {
            let (tartist, tids) = credit(&t["artist-credit"]);
            tracks.push(CandTrack {
                disc: i + 1,
                position: t["position"].as_u64().unwrap_or(0) as usize,
                disc_tracks: list.len(),
                title: s(&t["title"]),
                artist: if tartist.is_empty() { artist.clone() } else { tartist },
                artist_ids: if tids.is_empty() { artist_ids.clone() } else { tids },
                seconds: t["length"].as_u64().or(t["recording"]["length"].as_u64()).map(|ms| ms as f64 / 1000.0),
                recording_id: s(&t["recording"]["id"]),
                track_id: s(&t["id"]),
                isrcs: strings(&t["recording"]["isrcs"]),
            });
        }
    }
    Some(Candidate {
        release_id: s(&r["id"]),
        release_group_id: s(&r["release-group"]["id"]),
        title: s(&r["title"]),
        artist,
        artist_ids,
        date: s(&r["date"]),
        original_date: s(&r["release-group"]["first-release-date"]),
        country: s(&r["country"]),
        status: s(&r["status"]),
        discs: media.len().max(1),
        tracks,
        release_types: {
            let g = &r["release-group"];
            let mut v: Vec<String> = g["primary-type"].as_str().map(|t| vec![t.to_string()]).unwrap_or_default();
            v.extend(strings(&g["secondary-types"]));
            v
        },
        barcode: s(&r["barcode"]),
        labels: dedup(r["label-info"].as_array().into_iter().flatten().filter_map(|l| l["label"]["name"].as_str().map(str::to_string))),
        catalog_numbers: dedup(r["label-info"].as_array().into_iter().flatten().filter_map(|l| l["catalog-number"].as_str().map(str::to_string))),
    })
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array().into_iter().flatten().filter_map(|x| x.as_str().map(str::to_string)).collect()
}

fn dedup(it: impl Iterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for x in it {
        if !x.is_empty() && !out.contains(&x) {
            out.push(x);
        }
    }
    out
}

pub fn fetch_candidate(release_id: &str) -> Result<Option<Candidate>> {
    Ok(http::musicbrainz(&format!("release/{release_id}?inc=recordings+artist-credits+release-groups+labels+isrcs"))?
        .and_then(|v| parse_candidate(&v)))
}

// ---------------------------------------------------------------- scoring

#[derive(Debug, Clone)]
pub struct Match {
    /// Index into the candidate's tracks for each local track.
    pub mapping: Vec<Option<usize>>,
    /// Mean per-track score (0..1) over the local tracks.
    pub score: f64,
    pub album_similarity: f64,
    pub artist_similarity: f64,
    /// Safe to write without asking.
    pub sure: bool,
    pub why_not_sure: String,
}

const SURE_TITLE: f64 = 0.9;
const SURE_SECONDS: f64 = 5.0;

pub fn score(local: &LocalAlbum, c: &Candidate) -> Match {
    let mut used = vec![false; c.tracks.len()];
    let mut mapping = Vec::new();
    let mut total = 0.0;
    let mut problems = Vec::new();
    for t in &local.tracks {
        let mut best: Option<(usize, f64, f64, Option<f64>)> = None;
        for (i, ct) in c.tracks.iter().enumerate() {
            if used[i] {
                continue;
            }
            let title = similarity(&t.title, &ct.title);
            let diff = match (t.seconds, ct.seconds) {
                (Some(a), Some(b)) => Some((a - b).abs()),
                _ => None,
            };
            let len_factor = match diff {
                Some(d) if d <= 3.0 => 1.0,
                Some(d) if d <= 10.0 => 0.85,
                Some(_) => 0.3,
                None => 0.8,
            };
            let s = title * len_factor;
            if best.as_ref().is_none_or(|b| s > b.1) {
                best = Some((i, s, title, diff));
            }
        }
        match best {
            Some((i, s, title, diff)) if s >= 0.5 => {
                used[i] = true;
                mapping.push(Some(i));
                total += s;
                if title < SURE_TITLE {
                    problems.push(format!("\"{}\" vs \"{}\"", t.title, c.tracks[i].title));
                }
                if diff.is_some_and(|d| d > SURE_SECONDS) || diff.is_none() && title < 1.0 {
                    problems.push(format!("length of \"{}\"", t.title));
                }
            }
            _ => {
                mapping.push(None);
                problems.push(format!("no match for \"{}\"", t.title));
            }
        }
    }
    let n = local.tracks.len().max(1) as f64;
    let album_similarity = similarity(&local.album, &c.title).max(similarity(&clean_album(&local.album), &c.title));
    let artist_similarity = if is_various(&local.artist) && (is_various(&c.artist) || c.artist.is_empty()) {
        1.0
    } else {
        similarity(&local.artist, &c.artist).max(similarity(&clean_artist(&local.artist), &c.artist))
    };
    if album_similarity < 0.8 {
        problems.push(format!("album \"{}\" vs \"{}\"", local.album, c.title));
    }
    if artist_similarity < 0.8 && !is_various(&c.artist) {
        problems.push(format!("artist \"{}\" vs \"{}\"", local.artist, c.artist));
    }
    if local.tracks.len() == 1 {
        problems.push("only one track: too little to be sure".into());
    }
    Match { mapping, score: total / n, album_similarity, artist_similarity, sure: problems.is_empty(), why_not_sure: problems.join("; ") }
}

/// The best candidate for an album: highest score; among equals, the one
/// whose track count fits, then the preferred country, official, earliest.
pub fn best<'a>(local: &LocalAlbum, cands: &'a [Candidate], country: Option<&str>) -> Option<(&'a Candidate, Match)> {
    let mut scored: Vec<(&Candidate, Match)> = cands.iter().map(|c| (c, score(local, c))).collect();
    scored.sort_by(|(ca, ma), (cb, mb)| {
        let key = |c: &Candidate, m: &Match| {
            (
                (m.sure as u8),
                (m.score * 1000.0) as i64,
                (c.tracks.len() == local.tracks.len()) as u8,
                country.is_some_and(|k| c.country.eq_ignore_ascii_case(k)) as u8,
                (c.status == "Official") as u8,
            )
        };
        key(cb, mb).cmp(&key(ca, ma)).then_with(|| {
            let d = |c: &Candidate| if c.date.is_empty() { "9999".to_string() } else { c.date.clone() };
            d(ca).cmp(&d(cb))
        })
    });
    scored.into_iter().next()
}

// ---------------------------------------------------------------- by sound

/// Hits below this aren't trusted at all; a sure match needs [`SURE_SOUND`].
const MIN_SOUND: f64 = 0.85;
pub const SURE_SOUND: f64 = 0.9;

/// Fingerprints each track and looks it up on AcoustID (hits best first;
/// empty if the song isn't known or the file can't be read).
pub fn identify(local: &LocalAlbum, key: &str) -> Vec<Vec<Hit>> {
    local
        .tracks
        .iter()
        .map(|t| {
            let mut hits: Vec<Hit> = acoustid::fingerprint(&t.path)
                .and_then(|(fp, secs)| acoustid::lookup(key, &fp, secs))
                .map(|h| h.into_iter().filter(|h| h.score >= MIN_SOUND).collect())
                .unwrap_or_default();
            // AcoustID's data has bad links (Fernando's fingerprint also lists
            // "Viva Forever" at the same score): among equally sure hits,
            // prefer the file's own title, then the most-released recording.
            hits.sort_by(|a, b| {
                let key = |h: &Hit| ((h.score * 100.0).round() as i64, (similarity(&t.title, &h.title) * 100.0) as i64, h.releases.len());
                key(b).cmp(&key(a))
            });
            hits
        })
        .collect()
}

/// Releases holding the folder's songs, best first: most of the folder's
/// tracks on it, then studio albums, then earliest.
pub fn releases_by_sound(hits: &[Vec<Hit>]) -> Vec<String> {
    let mut count: BTreeMap<String, (usize, bool, u32)> = BTreeMap::new();
    for track_hits in hits {
        let mut seen = std::collections::BTreeSet::new();
        for h in track_hits {
            for r in &h.releases {
                if seen.insert(r.id.clone()) {
                    let e = count.entry(r.id.clone()).or_insert((0, r.is_plain_album(), r.year));
                    e.0 += 1;
                }
            }
        }
    }
    let mut v: Vec<(String, (usize, bool, u32))> = count.into_iter().collect();
    v.sort_by(|a, b| b.1.0.cmp(&a.1.0).then(b.1.1.cmp(&a.1.1)).then(a.1.2.cmp(&b.1.2)));
    v.into_iter().map(|(id, _)| id).collect()
}

/// Releases for one loose song, best first: those its ALBUM tag names, then
/// studio albums, then the rest; earliest first within each.
pub fn song_releases(hits: &[Hit], album_tag: &str) -> Vec<String> {
    let Some(best) = hits.first().filter(|h| h.score >= SURE_SOUND) else { return Vec::new() };
    let named = |r: &acoustid::HitRelease| !norm(album_tag).is_empty() && similarity(&r.group_title, album_tag) >= 0.8;
    let mut rels: Vec<&acoustid::HitRelease> = best.releases.iter().collect();
    rels.sort_by_key(|r| (!named(r), !r.is_plain_album(), r.year));
    let mut ids: Vec<String> = Vec::new();
    for r in rels {
        if !ids.contains(&r.id) {
            ids.push(r.id.clone());
        }
    }
    ids
}

/// Matches tracks to a release by the recordings their sound was identified
/// as. Sure when every track maps to its own song on the release with a
/// confident fingerprint (names don't matter: the sound proves it).
pub fn score_by_sound(local: &LocalAlbum, c: &Candidate, hits: &[Vec<Hit>]) -> Match {
    let mut used = vec![false; c.tracks.len()];
    let mut mapping = Vec::new();
    let mut total = 0.0;
    let mut problems = Vec::new();
    for (t, th) in local.tracks.iter().zip(hits) {
        let found = th.iter().find_map(|h| {
            c.tracks.iter().enumerate().find(|(i, ct)| !used[*i] && ct.recording_id == h.recording_id).map(|(i, _)| (i, h.score))
        });
        match found {
            Some((i, score)) => {
                used[i] = true;
                mapping.push(Some(i));
                total += score;
                if score < SURE_SOUND {
                    problems.push(format!("\"{}\" only {:.0}% sure", t.title, score * 100.0));
                }
            }
            None => {
                mapping.push(None);
                problems.push(format!("\"{}\" not identified on this release", t.title));
            }
        }
    }
    let n = local.tracks.len().max(1) as f64;
    Match {
        mapping,
        score: total / n,
        album_similarity: similarity(&local.album, &c.title),
        artist_similarity: similarity(&local.artist, &c.artist),
        sure: problems.is_empty(),
        why_not_sure: problems.join("; "),
    }
}

// ---------------------------------------------------------------- writing

/// The tags a match sets on one file (old values are saved before writing).
const TEXT_KEYS: [ItemKey; 12] = [
    ItemKey::TrackTitle,
    ItemKey::TrackArtist,
    ItemKey::AlbumTitle,
    ItemKey::AlbumArtist,
    ItemKey::RecordingDate,
    ItemKey::OriginalReleaseDate,
    ItemKey::Genre,
    ItemKey::MusicBrainzReleaseId,
    ItemKey::MusicBrainzRecordingId,
    ItemKey::MusicBrainzReleaseGroupId,
    ItemKey::MusicBrainzArtistId,
    // Not set, but rewritten if the file's comment frame is malformed.
    ItemKey::Comment,
];

fn key_name(k: &ItemKey) -> String {
    format!("{k:?}")
}

/// What [`apply`] did: the undo record (old values of every file written)
/// and the files it couldn't write.
pub struct Applied {
    pub record: Value,
    pub failed: Vec<(String, String)>,
}

/// Writes the match into the files. A file that can't be written is listed
/// in `failed` and the others still go ahead; the undo record always covers
/// exactly the files that were written.
/// `folder_cover`: also save the cover as cover.jpg (not for a folder of
/// loose songs from different albums).
pub fn apply(local: &LocalAlbum, c: &Candidate, m: &Match, genres: &[String], cover: Option<&[u8]>, folder_cover: bool) -> Applied {
    let mut undo = serde_json::Map::new();
    let mut failed = Vec::new();
    for (t, idx) in local.tracks.iter().zip(&m.mapping) {
        let Some(i) = idx else { continue };
        match with_id3_repair(&t.path, || apply_file(t, &c.tracks[*i], c, genres, cover)) {
            Ok(old) => {
                undo.insert(t.path.to_string_lossy().into_owned(), old);
            }
            Err(e) => failed.push((t.path.to_string_lossy().into_owned(), format!("{e:#}"))),
        }
    }
    if let Some(img) = cover.filter(|_| folder_cover && !undo.is_empty()) {
        let name = if img.starts_with(&[0x89, b'P', b'N', b'G']) { "cover.png" } else { "cover.jpg" };
        let p = local.dir.join(name);
        if !local.dir.join("cover.jpg").exists() && !local.dir.join("cover.png").exists() {
            match std::fs::write(&p, img) {
                Ok(()) => {
                    undo.insert("_cover_file".into(), json!(p.to_string_lossy()));
                }
                Err(e) => failed.push((p.to_string_lossy().into_owned(), e.to_string())),
            }
        }
    }
    Applied { record: Value::Object(undo), failed }
}

fn apply_file(t: &LocalTrack, ct: &CandTrack, c: &Candidate, genres: &[String], cover: Option<&[u8]>) -> Result<Value> {
    {
        let mut tf = lofty::read_from_path(&t.path).with_context(|| format!("reading tags of {}", t.path.display()))?;
        let tt = tf.primary_tag_type();
        if tf.tag_mut(tt).is_none() {
            tf.insert_tag(Tag::new(tt));
        }
        let tag = tf.tag_mut(tt).ok_or_else(|| anyhow!("no tag in {}", t.path.display()))?;

        // Old values first.
        let mut old = serde_json::Map::new();
        for k in TEXT_KEYS {
            old.insert(key_name(&k), tag.get_string(k).map(|v| json!(v)).unwrap_or(Value::Null));
        }
        old.insert("track".into(), json!(tag.track()));
        old.insert("track_total".into(), json!(tag.track_total()));
        old.insert("disk".into(), json!(tag.disk()));
        old.insert("disk_total".into(), json!(tag.disk_total()));
        // Any picture counts: MP4 (iTunes) pictures have no type, so a front
        // cover added here reads back as "other".
        let had_front = !tag.pictures().is_empty();
        old.insert("pictures_before".into(), json!(tag.pictures().len()));

        let set = |tag: &mut Tag, k: ItemKey, v: &str| {
            if !v.is_empty() {
                tag.insert_text(k, v.to_string());
            }
        };
        set(tag, ItemKey::TrackTitle, &ct.title);
        set(tag, ItemKey::TrackArtist, &ct.artist);
        set(tag, ItemKey::AlbumTitle, &c.title);
        set(tag, ItemKey::AlbumArtist, &c.artist);
        set(tag, ItemKey::RecordingDate, &c.date);
        set(tag, ItemKey::OriginalReleaseDate, &c.original_date);
        if let Some(g) = genres.first() {
            set(tag, ItemKey::Genre, g);
        }
        set(tag, ItemKey::MusicBrainzReleaseId, &c.release_id);
        set(tag, ItemKey::MusicBrainzRecordingId, &ct.recording_id);
        set(tag, ItemKey::MusicBrainzReleaseGroupId, &c.release_group_id);
        if let Some(a) = ct.artist_ids.first() {
            set(tag, ItemKey::MusicBrainzArtistId, a);
        }
        tag.set_track(ct.position as u32);
        tag.set_track_total(ct.disc_tracks as u32);
        tag.set_disk(ct.disc as u32);
        tag.set_disk_total(c.discs as u32);
        if let (false, Some(img)) = (had_front, cover) {
            let mime = if img.starts_with(&[0x89, b'P', b'N', b'G']) { MimeType::Png } else { MimeType::Jpeg };
            tag.push_picture(Picture::unchecked(img.to_vec()).pic_type(PictureType::CoverFront).mime_type(mime).build());
        }
        save(tag, &t.path)?;
        Ok(Value::Object(old))
    }
}

/// Saves a tag.
fn save(tag: &mut Tag, path: &Path) -> Result<()> {
    tag.save_to_path(path, WriteOptions::default()).with_context(|| format!("writing tags to {}", path.display()))
}

/// Runs `op` (read the file, change its tags, save). Some old ID3 comment
/// frames have an invalid language code (MusicMatch wrote `\0\0\0`) that
/// lofty refuses to write; they aren't generic tag items (lofty keeps them
/// aside and writes them back as read), so they're repaired in the file's
/// ID3v2 tag itself (same text, language "XXX" = unknown) and `op` runs again
/// from a fresh read.
fn with_id3_repair<T>(path: &Path, mut op: impl FnMut() -> Result<T>) -> Result<T> {
    match op() {
        Err(e) if e.chain().any(|c| c.to_string().contains("frame language")) => {
            fix_id3_languages(path).with_context(|| format!("repairing the ID3 tag of {}", path.display()))?;
            op()
        }
        r => r,
    }
}

fn fix_id3_languages(path: &Path) -> Result<()> {
    use lofty::config::ParseOptions;
    use lofty::id3::v2::Frame;
    use lofty::mpeg::MpegFile;
    let mut mpeg = {
        let mut f = std::fs::File::open(path)?;
        MpegFile::read_from(&mut f, ParseOptions::new())?
    };
    let Some(id3) = mpeg.id3v2_mut() else { return Ok(()) };
    let valid = |l: &[u8; 3]| l.iter().all(|b| b.is_ascii_alphabetic());
    id3.retain_mut(|frame| {
        match frame {
            Frame::Comment(c) if !valid(&c.language) => c.language = lofty::tag::items::UNKNOWN_LANGUAGE,
            Frame::UnsynchronizedText(u) if !valid(&u.language) => u.language = lofty::tag::items::UNKNOWN_LANGUAGE,
            _ => {}
        }
        true
    });
    id3.save_to_path(path, WriteOptions::default())?;
    Ok(())
}

/// Puts back what [`apply`] changed.
pub fn undo(record: &Value) -> Result<usize> {
    let mut n = 0;
    for (path, old) in record.as_object().into_iter().flatten() {
        if path == "_cover_file" {
            if let Some(p) = old.as_str() {
                let _ = std::fs::remove_file(p);
            }
            continue;
        }
        with_id3_repair(Path::new(path), || undo_file(path, old))?;
        n += 1;
    }
    Ok(n)
}

fn undo_file(path: &str, old: &Value) -> Result<()> {
    let mut tf = lofty::read_from_path(path).with_context(|| format!("reading {path}"))?;
    let tt = tf.primary_tag_type();
    let Some(tag) = tf.tag_mut(tt) else { return Ok(()) };
    for k in TEXT_KEYS {
        match old[key_name(&k)].as_str() {
            Some(v) => {
                tag.insert_text(k, v.to_string());
            }
            None => tag.remove_key(k),
        }
    }
    match old["track"].as_u64() {
        Some(v) => tag.set_track(v as u32),
        None => tag.remove_track(),
    }
    match old["track_total"].as_u64() {
        Some(v) => tag.set_track_total(v as u32),
        None => tag.remove_track_total(),
    }
    match old["disk"].as_u64() {
        Some(v) => tag.set_disk(v as u32),
        None => tag.remove_disk(),
    }
    match old["disk_total"].as_u64() {
        Some(v) => tag.set_disk_total(v as u32),
        None => tag.remove_disk_total(),
    }
    // Remove the pictures added (they're appended after the old ones).
    let before = old["pictures_before"].as_u64().unwrap_or(u64::MAX) as usize;
    while tag.pictures().len() > before {
        tag.remove_picture(tag.pictures().len() - 1);
    }
    save(tag, Path::new(path))
}

// ---------------------------------------------------------------- state

/// What happened to each album folder, kept between runs.
pub struct State {
    file: PathBuf,
    pub albums: serde_json::Map<String, Value>,
}

impl State {
    pub fn load(config_dir: &Path) -> Self {
        let file = config_dir.join("enrich").join("state.json");
        let albums = std::fs::read(&file)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .and_then(|v| v["albums"].as_object().cloned())
            .unwrap_or_default();
        State { file, albums }
    }

    pub fn save(&self) -> Result<()> {
        std::fs::create_dir_all(self.file.parent().unwrap())?;
        let tmp = self.file.with_extension("new");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&json!({ "version": 1, "albums": self.albums }))?)?;
        std::fs::rename(&tmp, &self.file)?;
        Ok(())
    }

    pub fn status(&self, rel: &str) -> Option<&str> {
        self.albums.get(rel).and_then(|a| a["status"].as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local(album: &str, artist: &str, tracks: &[(&str, f64)]) -> LocalAlbum {
        LocalAlbum {
            dir: PathBuf::new(),
            rel: format!("{artist}/{album}"),
            album: album.into(),
            artist: artist.into(),
            mixed: false,
            tracks: tracks
                .iter()
                .map(|(t, s)| LocalTrack {
                    path: PathBuf::new(),
                    title: t.to_string(),
                    seconds: Some(*s),
                    album: album.into(),
                    artist: artist.into(),
                    album_artist: String::new(),
                    has_cover: false,
                })
                .collect(),
        }
    }

    fn cand(title: &str, artist: &str, tracks: &[(&str, f64)]) -> Candidate {
        Candidate {
            release_id: "r".into(),
            release_group_id: "g".into(),
            title: title.into(),
            artist: artist.into(),
            artist_ids: vec![],
            date: "1992".into(),
            original_date: "1992".into(),
            country: "US".into(),
            status: "Official".into(),
            discs: 1,
            tracks: tracks
                .iter()
                .enumerate()
                .map(|(i, (t, s))| CandTrack {
                    disc: 1,
                    position: i + 1,
                    disc_tracks: tracks.len(),
                    title: t.to_string(),
                    artist: artist.into(),
                    artist_ids: vec![],
                    seconds: Some(*s),
                    recording_id: format!("rec{i}"),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn album_names() {
        assert!(album_names_agree("Groove", "Music From and Inspired by the Motion Picture Groove"));
        assert!(album_names_agree("Crossroads - Disc 2", "Crossroads"));
        assert!(album_names_agree("Mellon Collie And The Infinite Sadness - Dawn To Dusk", "Mellon Collie and the Infinite Sadness"));
        assert!(album_names_agree("Pulp Fiction - Soundtrack", "Pulp Fiction: Music From the Motion Picture"));
        assert!(!album_names_agree("Best of.._", "Pleasure Victim"));
        assert!(!album_names_agree("Stankonia", "Big Boi & Dre Present...Outkast"));
        assert!(!album_names_agree("Fred's Songs", "150 Fun Songs for Kids"));
        assert!(!album_names_agree("Water Music", "Feuerwerks-Musik"));
    }

    #[test]
    fn names() {
        assert_eq!(title_from_name(Path::new("03 - Dancing Queen.m4a")), "Dancing Queen");
        assert_eq!(title_from_name(Path::new("1-03 Waterloo.mp3")), "Waterloo");
        assert_eq!(title_from_name(Path::new("03. ABBA - S.O.S.flac")), "S.O.S");
        assert_eq!(similarity("Gimme! Gimme! Gimme!", "Gimme Gimme Gimme"), 1.0);
        assert_eq!(similarity("Waterloo (Remastered 2001)", "Waterloo"), 0.95);
        assert!(similarity("Dancing Queen", "Money, Money, Money") < 0.3);
        assert_eq!(similarity("Simon & Garfunkel", "Simon and Garfunkel"), 1.0);
        assert_eq!(similarity("Bjork", "Björk"), 1.0);
        assert_eq!(clean_album("Crossroads - Disc 2"), "Crossroads");
        assert_eq!(clean_album("Chill Out In Ibiza -- Disc 2 (Dawn)"), "Chill Out In Ibiza");
        assert_eq!(clean_album("Pandora's Box [Disc 1]"), "Pandora's Box");
        assert_eq!(clean_album("Sea Change-ADVANCE"), "Sea Change");
        assert_eq!(clean_album("E.L.E. (Extinction Level Event)_ The Final World Front"), "E.L.E.   The Final World Front");
        assert_eq!(clean_album("Discovery"), "Discovery");
        assert_eq!(clean_artist("Busta Rhymes Feat. Janet Jackson"), "Busta Rhymes");
        assert_eq!(similarity("The Greatest Hits Vol 1", "The Greatest Hits, Volume 1"), 1.0);
        assert_eq!(similarity("Sigur Ros", "Sigur Rós"), 1.0);
    }

    #[test]
    fn partial_album_is_sure_wrong_one_is_not() {
        let rel = [("Dancing Queen", 231.0), ("Knowing Me, Knowing You", 242.0), ("Take a Chance on Me", 245.0), ("Mamma Mia", 213.0)];
        let gold = cand("Gold: Greatest Hits", "ABBA", &rel);
        // Two of four tracks, iTunes-style titles, lengths a second off.
        let mine = local("Gold: Greatest Hits", "ABBA", &[("Mamma Mia", 214.0), ("Dancing Queen", 231.5)]);
        let m = score(&mine, &gold);
        assert!(m.sure, "{}", m.why_not_sure);
        assert_eq!(m.mapping, vec![Some(3), Some(0)]);

        let other = cand("ABBA Live", "ABBA", &[("Dancing Queen", 260.0), ("Mamma Mia", 180.0)]);
        let m = score(&mine, &other);
        assert!(!m.sure, "different album name and lengths");

        let one = local("Gold: Greatest Hits", "ABBA", &[("Mamma Mia", 213.0)]);
        assert!(!score(&one, &gold).sure, "one track is too little");
    }

    #[test]
    fn picks_the_fitting_release() {
        let mine = local("Gold", "ABBA", &[("Waterloo", 165.0), ("SOS", 200.0)]);
        let a = cand("Gold", "ABBA", &[("Waterloo", 165.0), ("SOS", 200.0), ("Fernando", 250.0)]);
        let b = cand("Gold", "ABBA", &[("Waterloo", 165.0), ("SOS", 200.0)]);
        let cands = [a, b];
        let (best_c, m) = best(&mine, &cands, Some("US")).unwrap();
        assert!(m.sure);
        assert_eq!(best_c.tracks.len(), 2, "track count that fits wins a tie");
    }
}
