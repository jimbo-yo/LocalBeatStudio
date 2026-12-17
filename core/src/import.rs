//! Importing music that wasn't ripped here (downloads, purchases, other
//! people's rips) into the library, named and tagged like a CD rip.
//!
//! 1. [`gather`]: the files picked (folders are searched), grouped into
//!    albums by their tags (a multi-disc set in `CD1`/`CD2` folders is one
//!    album; a folder of loose songs is one per album tag).
//! 2. [`lookup`]: MusicBrainz releases that fit, best first. The release the
//!    files' own MusicBrainz tags name, then a search by album and artist,
//!    scored track by track (titles and lengths: `enrich::score`), then, if
//!    nothing fits for sure and there's an AcoustID key, by sound.
//! 3. [`plan`]: where each file goes and its tags, for the release chosen
//!    (or the files' own tags: [`Choice::AsIs`]). Lossless files (FLAC, WAV,
//!    AIFF, ALAC) become FLAC in the FLAC library; an album with any lossy
//!    file (MP3, AAC, Ogg, Opus) goes to Miscellaneous with its lossy files
//!    as they are.
//! 4. [`import`]: writes them (never over an existing file; to `.part`, then
//!    renamed), the cover, and queues the album for the server (outbox).
//!
//! The originals are only read.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use lofty::config::WriteOptions;
use lofty::picture::{MimeType, Picture as LoftyPicture, PictureType};
use lofty::prelude::*;
use lofty::tag::{ItemKey, ItemValue, Tag, TagItem};

use crate::config::Settings;
use crate::enrich::{self, CandTrack, Candidate, LocalAlbum, LocalTrack, Match};
use crate::flac_encode::{self, PcmFormat, Picture};
use crate::outbox::{self, Outbox};
use crate::{audio_source, cover, flacfile, lock, musicbrainz, naming};

/// Files that can be imported.
pub const EXTENSIONS: [&str; 9] = ["flac", "wav", "aif", "aiff", "m4a", "mp3", "ogg", "opus", "aac"];

/// Images taken as the album's cover when its files have none (best first).
const COVER_NAMES: [&str; 6] = ["cover", "folder", "front", "album", "albumart", "artwork"];

/// How deep folders are searched.
const MAX_DEPTH: usize = 6;

// ---------------------------------------------------------------- gathering

#[derive(Debug, Clone)]
pub struct SourceTrack {
    pub path: PathBuf,
    /// TITLE tag, else the file name without its number.
    pub title: String,
    pub artist: String,
    pub album: String,
    pub album_artist: String,
    pub track: Option<usize>,
    pub disc: Option<usize>,
    pub seconds: Option<f64>,
    pub lossless: bool,
    /// The file's own tags (Vorbis comment names).
    pub tags: Vec<(String, String)>,
    pub has_cover: bool,
}

impl SourceTrack {
    pub fn tag(&self, k: &str) -> Option<&str> {
        self.tags.iter().find(|(n, _)| n.eq_ignore_ascii_case(k)).map(|(_, v)| v.as_str())
    }

    pub fn format(&self) -> String {
        self.path.extension().map(|e| e.to_string_lossy().to_uppercase()).unwrap_or_default()
    }
}

#[derive(Debug, Clone)]
pub struct SourceAlbum {
    /// The folder the files are in (the first one, for a set in several).
    pub dir: PathBuf,
    pub tracks: Vec<SourceTrack>,
    /// What the files say (most common tag), else the folder names.
    pub album: String,
    pub artist: String,
    /// Cover found in the folder or embedded in the first file that has one.
    pub cover: Option<Vec<u8>>,
}

impl SourceAlbum {
    /// Every file lossless: the album goes to the FLAC library.
    pub fn lossless(&self) -> bool {
        self.tracks.iter().all(|t| t.lossless)
    }

    /// The release the files' MusicBrainz tags name, if they agree.
    pub fn tagged_release(&self) -> Option<String> {
        let ids: Vec<&str> = self.tracks.iter().filter_map(|t| t.tag("MUSICBRAINZ_ALBUMID")).collect();
        let first = *ids.first()?;
        (ids.len() * 2 > self.tracks.len() && ids.iter().all(|i| *i == first)).then(|| first.to_string())
    }

    /// Formats, for showing: "FLAC 24-bit" is not known here, just "FLAC" / "MP3, M4A".
    pub fn formats(&self) -> String {
        let mut f: Vec<String> = self.tracks.iter().map(|t| t.format()).collect();
        f.sort();
        f.dedup();
        f.join(", ")
    }

    pub fn seconds(&self) -> f64 {
        self.tracks.iter().filter_map(|t| t.seconds).sum()
    }

    /// For scoring with [`enrich::score`].
    pub fn local(&self) -> LocalAlbum {
        LocalAlbum {
            dir: self.dir.clone(),
            rel: self.dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
            tracks: self
                .tracks
                .iter()
                .map(|t| LocalTrack {
                    path: t.path.clone(),
                    title: t.title.clone(),
                    seconds: t.seconds,
                    album: t.album.clone(),
                    artist: t.artist.clone(),
                    album_artist: t.album_artist.clone(),
                    has_cover: t.has_cover,
                })
                .collect(),
            album: self.album.clone(),
            artist: self.artist.clone(),
            mixed: false,
        }
    }
}

fn ext_of(p: &Path) -> String {
    p.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default()
}

pub fn is_importable(p: &Path) -> bool {
    EXTENSIONS.contains(&ext_of(p).as_str())
}

/// Every importable file in `paths` (folders searched), sorted, once each,
/// and the DRM-protected ones (`.m4p`, never imported).
pub fn files(paths: &[PathBuf]) -> (Vec<PathBuf>, Vec<PathBuf>) {
    fn walk(p: &Path, depth: usize, out: &mut Vec<PathBuf>, protected: &mut Vec<PathBuf>) {
        if p.is_dir() {
            if depth > MAX_DEPTH {
                return;
            }
            let Ok(rd) = std::fs::read_dir(p) else { return };
            let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
            entries.sort();
            for e in entries {
                // Hidden folders and macOS' "._" resource files.
                let name = e.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                if !name.starts_with('.') {
                    walk(&e, depth + 1, out, protected);
                }
            }
        } else if audio_source::is_protected(p) {
            protected.push(p.to_path_buf());
        } else if p.is_file() && is_importable(p) {
            out.push(p.to_path_buf());
        }
    }
    let (mut out, mut protected) = (Vec::new(), Vec::new());
    for p in paths {
        walk(p, 0, &mut out, &mut protected);
    }
    out.sort();
    out.dedup();
    (out, protected)
}

fn number(v: Option<&str>) -> Option<usize> {
    v?.split('/').next()?.trim().parse().ok().filter(|n| *n > 0)
}

/// Reads one file's tags. A file that can't be read at all is an error.
pub fn read_track(path: &Path) -> Result<SourceTrack> {
    let info = audio_source::read_info(path).with_context(|| format!("{} isn't a playable audio file", path.display()))?;
    let mut tags = info.tags.clone();
    // FLAC: every Vorbis comment, not only the ones Symphonia names.
    if ext_of(path) == "flac"
        && let Ok(f) = flacfile::read_tags(path)
    {
        tags = f.tags.clone();
    }
    let get = |k: &str| tags.iter().find(|(n, _)| n.eq_ignore_ascii_case(k)).map(|(_, v)| v.trim().to_string()).unwrap_or_default();
    let title = Some(get("TITLE")).filter(|t| !t.is_empty()).unwrap_or_else(|| title_from_name(path));
    Ok(SourceTrack {
        title,
        artist: get("ARTIST"),
        album: get("ALBUM"),
        album_artist: get("ALBUMARTIST"),
        track: number(Some(&get("TRACKNUMBER"))),
        disc: number(Some(&get("DISCNUMBER"))),
        seconds: info.seconds,
        lossless: info.lossless,
        has_cover: info.cover.is_some(),
        tags,
        path: path.to_path_buf(),
    })
}

/// "03 - Song.mp3" / "1-03 Song.flac" / "03. Artist - Song.flac" -> "Song".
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

/// A cover image lying in the folder (cover.jpg, folder.png...).
fn folder_cover(dir: &Path) -> Option<Vec<u8>> {
    let mut found: Vec<(usize, PathBuf)> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| matches!(ext_of(p).as_str(), "jpg" | "jpeg" | "png" | "webp"))
        .filter_map(|p| {
            let stem = p.file_stem()?.to_string_lossy().to_lowercase();
            COVER_NAMES.iter().position(|n| stem == *n || stem.starts_with(&format!("{n} "))).map(|i| (i, p))
        })
        .collect();
    found.sort();
    std::fs::read(&found.first()?.1).ok().filter(|d| !d.is_empty())
}

/// Groups files into albums: by album tag (+ album artist), so the discs of
/// a set in separate folders come together; files with no album tag by
/// their folder. `read`: tags of one file (errors are listed, not fatal).
pub fn group(files: &[PathBuf], read: &dyn Fn(&Path) -> Result<SourceTrack>) -> (Vec<SourceAlbum>, Vec<(PathBuf, String)>) {
    let mut groups: BTreeMap<String, Vec<SourceTrack>> = BTreeMap::new();
    let mut order: Vec<String> = Vec::new();
    let mut errors = Vec::new();
    for f in files {
        let t = match read(f) {
            Ok(t) => t,
            Err(e) => {
                errors.push((f.clone(), format!("{e:#}")));
                continue;
            }
        };
        let key = if enrich::norm(&t.album).is_empty() {
            format!("dir\0{}", f.parent().unwrap_or(Path::new("")).display())
        } else {
            format!("tag\0{}\0{}", enrich::norm(&t.album), enrich::norm(&t.album_artist))
        };
        if !groups.contains_key(&key) {
            order.push(key.clone());
        }
        groups.entry(key).or_default().push(t);
    }
    let albums = order
        .into_iter()
        .filter_map(|k| groups.remove(&k))
        .map(|mut tracks| {
            tracks.sort_by(|a, b| (a.disc.unwrap_or(1), a.track.unwrap_or(usize::MAX), &a.path).cmp(&(b.disc.unwrap_or(1), b.track.unwrap_or(usize::MAX), &b.path)));
            let dir = tracks[0].path.parent().map(Path::to_path_buf).unwrap_or_default();
            // "Artist/Album/CD1": the album folder is the one above.
            let named = |d: &Path| d.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let mut album_dir = dir.clone();
            if is_disc_folder(&named(&album_dir))
                && let Some(p) = album_dir.parent()
            {
                album_dir = p.to_path_buf();
            }
            let folder_album = named(&album_dir);
            let folder_artist = album_dir.parent().map(named).unwrap_or_default();
            let (fa, ft) = match folder_album.split_once(" - ") {
                Some((a, b)) => (a.to_string(), b.to_string()),
                None => (folder_artist, folder_album),
            };
            let album = Some(most_common(tracks.iter().map(|t| t.album.clone()))).filter(|a| !a.is_empty()).unwrap_or(ft);
            let artist = Some(most_common(tracks.iter().map(|t| if t.album_artist.is_empty() { t.artist.clone() } else { t.album_artist.clone() })))
                .filter(|a| !a.is_empty())
                .unwrap_or(fa);
            let cover = tracks
                .iter()
                .filter_map(|t| t.path.parent())
                .find_map(folder_cover)
                .or_else(|| folder_cover(&album_dir))
                .or_else(|| tracks.iter().filter(|t| t.has_cover).find_map(|t| audio_source::read_info(&t.path).ok()?.cover));
            SourceAlbum { dir, tracks, album, artist, cover }
        })
        .collect();
    (albums, errors)
}

fn is_disc_folder(name: &str) -> bool {
    let n = name.to_lowercase();
    let n = n.trim();
    ["cd", "disc", "disk"].iter().any(|p| {
        n.strip_prefix(p).is_some_and(|rest| {
            let rest = rest.trim_start_matches([' ', '_', '-', '.']);
            !rest.is_empty() && rest.chars().take_while(|c| c.is_ascii_digit()).count() > 0
        })
    })
}

/// [`files`] then [`group`].
pub fn gather(paths: &[PathBuf]) -> Gathered {
    let (files, protected) = files(paths);
    let (albums, errors) = group(&files, &|p| read_track(p));
    Gathered { albums, protected, errors }
}

pub struct Gathered {
    pub albums: Vec<SourceAlbum>,
    /// `.m4p` files (iTunes DRM): never imported.
    pub protected: Vec<PathBuf>,
    /// Files that couldn't be read.
    pub errors: Vec<(PathBuf, String)>,
}

// ---------------------------------------------------------------- matching

#[derive(Debug, Clone)]
pub struct Proposal {
    pub release: Candidate,
    pub m: Match,
    /// Found and scored by the songs' sound (AcoustID).
    pub by_sound: bool,
    /// The release the files' own tags name.
    pub tagged: bool,
}

/// The MusicBrainz release ID in `text` (an ID, or a link to a release).
pub fn release_id(text: &str) -> Option<String> {
    let t = text.trim();
    let start = t.find("release/").map(|i| i + 8).unwrap_or(0);
    let id: String = t[start..].chars().take(36).collect();
    let ok = id.len() == 36
        && id.chars().enumerate().all(|(i, c)| if [8, 13, 18, 23].contains(&i) { c == '-' } else { c.is_ascii_hexdigit() });
    ok.then(|| id.to_lowercase())
}

/// The release `id`, scored against `a`.
pub fn propose(a: &SourceAlbum, id: &str) -> Result<Option<Proposal>> {
    let Some(c) = enrich::fetch_candidate(id)? else { return Ok(None) };
    let m = enrich::score(&a.local(), &c);
    Ok(Some(Proposal { tagged: a.tagged_release().as_deref() == Some(id), release: c, m, by_sound: false }))
}

/// Releases that fit `a`, best first (sure ones first). `progress` says what
/// it's doing. Network trouble is an error; nothing found is an empty list.
pub fn lookup(a: &SourceAlbum, acoustid_key: Option<&str>, country: Option<&str>, progress: &dyn Fn(&str)) -> Result<Vec<Proposal>> {
    let local = a.local();
    let mut out: Vec<Proposal> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let mut add = |c: Candidate, m: Match, by_sound: bool, tagged: bool, out: &mut Vec<Proposal>| {
        if !seen.contains(&c.release_id) {
            seen.push(c.release_id.clone());
            out.push(Proposal { release: c, m, by_sound, tagged });
        }
    };
    if let Some(id) = a.tagged_release() {
        progress("Looking up the release the files are tagged with…");
        if let Some(c) = enrich::fetch_candidate(&id)? {
            let m = enrich::score(&local, &c);
            add(c, m, false, true, &mut out);
        }
    }
    progress("Searching MusicBrainz…");
    let mut ids = enrich::search(&a.album, &a.artist)?;
    let folder = a.dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if ids.is_empty()
        && let Some((fa, ft)) = folder.split_once(" - ")
    {
        ids = enrich::search(ft, fa)?;
    }
    let mut cands = Vec::new();
    for (i, id) in ids.iter().filter(|id| !out.iter().any(|p| &&p.release.release_id == id)).take(5).enumerate() {
        progress(&format!("Reading release {} of {}…", i + 1, ids.len().min(5)));
        if let Some(c) = enrich::fetch_candidate(id)? {
            cands.push(c);
        }
    }
    for c in cands {
        let m = enrich::score(&local, &c);
        add(c, m, false, false, &mut out);
    }
    if !out.iter().any(|p| p.m.sure)
        && let Some(key) = acoustid_key.filter(|k| !k.is_empty())
    {
        progress("Listening: fingerprinting the songs for AcoustID…");
        let hits = enrich::identify(&local, key);
        for id in enrich::releases_by_sound(&hits).into_iter().take(3) {
            if out.iter().any(|p| p.release.release_id == id) {
                continue;
            }
            if let Some(c) = enrich::fetch_candidate(&id)? {
                let m = enrich::score_by_sound(&local, &c, &hits);
                add(c, m, true, false, &mut out);
            }
        }
    }
    sort(&mut out, local.tracks.len(), country);
    Ok(out)
}

/// Best first: sure, the files' own release, score, track count fits,
/// the preferred country, official, earliest.
pub fn sort(v: &mut [Proposal], tracks: usize, country: Option<&str>) {
    v.sort_by(|a, b| {
        let key = |p: &Proposal| {
            (
                p.m.sure as u8,
                p.tagged as u8,
                (p.m.score * 1000.0) as i64,
                (p.release.tracks.len() == tracks) as u8,
                country.is_some_and(|k| p.release.country.eq_ignore_ascii_case(k)) as u8,
                (p.release.status == "Official") as u8,
            )
        };
        key(b).cmp(&key(a)).then_with(|| {
            let d = |p: &Proposal| if p.release.date.is_empty() { "9999".to_string() } else { p.release.date.clone() };
            d(a).cmp(&d(b))
        })
    });
}

// ---------------------------------------------------------------- planning

pub enum Choice<'a> {
    Release(&'a Proposal),
    /// The files' own tags.
    AsIs,
}

#[derive(Debug, Clone)]
pub struct PlannedFile {
    pub src: PathBuf,
    pub dest: PathBuf,
    /// Re-encoded to FLAC (lossless sources); else copied.
    pub encode: bool,
    /// Vorbis comment names.
    pub tags: Vec<(String, String)>,
    /// Already in the library under this name: left alone.
    pub exists: bool,
}

#[derive(Debug, Clone)]
pub struct Plan {
    /// Goes to Miscellaneous (some file is lossy).
    pub misc: bool,
    pub album_dir: PathBuf,
    pub files: Vec<PlannedFile>,
    /// The release's MusicBrainz ID (for its cover).
    pub release_id: Option<String>,
    pub release_group_id: Option<String>,
}

impl Plan {
    pub fn new_files(&self) -> usize {
        self.files.iter().filter(|f| !f.exists).count()
    }
}

/// Tags for track `ct` of release `c` (the Picard names a rip has).
pub fn release_tags(c: &Candidate, ct: &CandTrack, genres: &[String]) -> Vec<(String, String)> {
    let mut t: Vec<(String, String)> = Vec::new();
    let mut add = |k: &str, v: &str| {
        if !v.trim().is_empty() {
            t.push((k.to_string(), v.trim().to_string()));
        }
    };
    add("TITLE", &ct.title);
    add("ARTIST", &ct.artist);
    add("ALBUM", &c.title);
    add("ALBUMARTIST", &c.artist);
    add("TRACKNUMBER", &ct.position.to_string());
    add("TRACKTOTAL", &ct.disc_tracks.to_string());
    add("DISCNUMBER", &ct.disc.to_string());
    add("DISCTOTAL", &c.discs.to_string());
    add("DATE", &c.date);
    add("ORIGINALDATE", &c.original_date);
    add("ORIGINALYEAR", c.original_date.get(..4).unwrap_or(""));
    for g in genres.iter().take(3) {
        add("GENRE", g);
    }
    for ty in &c.release_types {
        add("RELEASETYPE", &ty.to_lowercase());
    }
    add("RELEASESTATUS", &c.status.to_lowercase());
    add("RELEASECOUNTRY", &c.country);
    for l in &c.labels {
        add("LABEL", l);
    }
    for n in &c.catalog_numbers {
        add("CATALOGNUMBER", n);
    }
    add("BARCODE", &c.barcode);
    for i in &ct.isrcs {
        add("ISRC", i);
    }
    add("MUSICBRAINZ_TRACKID", &ct.recording_id);
    add("MUSICBRAINZ_RELEASETRACKID", &ct.track_id);
    for a in &ct.artist_ids {
        add("MUSICBRAINZ_ARTISTID", a);
    }
    add("MUSICBRAINZ_ALBUMID", &c.release_id);
    add("MUSICBRAINZ_RELEASEGROUPID", &c.release_group_id);
    for a in &c.artist_ids {
        add("MUSICBRAINZ_ALBUMARTISTID", a);
    }
    t
}

/// Tags not carried over from a file's own (they describe the file, not the
/// song, or would be wrong for the copy).
const DROPPED: [&str; 4] = ["REPLAYGAIN_", "R128_", "ENCODER", "ITUNSMPB"];

fn own_tags(t: &SourceTrack) -> Vec<(String, String)> {
    t.tags
        .iter()
        .filter(|(k, _)| !DROPPED.iter().any(|d| k.to_uppercase().starts_with(d)))
        .cloned()
        .collect()
}

fn set_tag(tags: &mut Vec<(String, String)>, k: &str, v: &str) {
    tags.retain(|(n, _)| !n.eq_ignore_ascii_case(k));
    if !v.is_empty() {
        tags.push((k.to_string(), v.to_string()));
    }
}

/// Where everything goes and with which tags.
pub fn plan(s: &Settings, a: &SourceAlbum, choice: &Choice, genres: &[String]) -> Plan {
    let misc = !a.lossless();
    let root = if misc { &s.misc_dir } else { &s.flac_dir };
    let release = match choice {
        Choice::Release(p) => Some(*p),
        Choice::AsIs => None,
    };
    let (album, album_artist) = match release {
        Some(p) => (p.release.title.clone(), p.release.artist.clone()),
        None => (a.album.clone(), a.artist.clone()),
    };
    let album_dir = root.join(naming::safe_component(&album_artist)).join(naming::safe_component(&album));
    let discs = match release {
        Some(p) => p.release.discs,
        None => a.tracks.iter().filter_map(|t| t.disc).max().unwrap_or(1),
    };
    let mut files = Vec::new();
    for (i, t) in a.tracks.iter().enumerate() {
        let mapped = release.and_then(|p| p.m.mapping.get(i).copied().flatten().map(|j| (&p.release, &p.release.tracks[j])));
        let tags = match mapped {
            Some((c, ct)) => release_tags(c, ct, genres),
            None => {
                // Own tags; the album's names so it lands with the rest.
                let mut tags = own_tags(t);
                set_tag(&mut tags, "ALBUM", &album);
                set_tag(&mut tags, "ALBUMARTIST", &album_artist);
                if t.tag("TITLE").is_none() {
                    set_tag(&mut tags, "TITLE", &t.title);
                }
                if t.tag("ARTIST").is_none() {
                    set_tag(&mut tags, "ARTIST", &album_artist);
                }
                if t.track.is_none() {
                    set_tag(&mut tags, "TRACKNUMBER", &(i + 1).to_string());
                }
                if let Some(p) = release {
                    set_tag(&mut tags, "DATE", &p.release.date);
                    set_tag(&mut tags, "ORIGINALDATE", &p.release.original_date);
                    set_tag(&mut tags, "MUSICBRAINZ_ALBUMID", &p.release.release_id);
                    set_tag(&mut tags, "MUSICBRAINZ_RELEASEGROUPID", &p.release.release_group_id);
                }
                tags
            }
        };
        let get = |k: &str| tags.iter().find(|(n, _)| n.eq_ignore_ascii_case(k)).map(|(_, v)| v.as_str());
        let n = number(get("TRACKNUMBER")).unwrap_or(i + 1);
        let disc = number(get("DISCNUMBER")).unwrap_or(1);
        let stem = naming::track_stem((discs > 1).then_some(disc), n, get("ARTIST").unwrap_or(&album_artist), get("TITLE").unwrap_or(&t.title));
        let ext = if t.lossless { "flac".to_string() } else { ext_of(&t.path) };
        let dest = album_dir.join(format!("{stem}.{ext}"));
        files.push(PlannedFile { src: t.path.clone(), exists: flac_encode::present(&dest), dest, encode: t.lossless, tags });
    }
    // Two files with the same name (two "Track 1"s): number the later ones.
    let mut names: Vec<PathBuf> = Vec::new();
    for f in &mut files {
        let mut k = 2;
        let orig = f.dest.clone();
        while names.contains(&f.dest) {
            let stem = orig.file_stem().unwrap_or_default().to_string_lossy();
            let ext = orig.extension().unwrap_or_default().to_string_lossy();
            f.dest = orig.with_file_name(format!("{stem} ({k}).{ext}"));
            f.exists = flac_encode::present(&f.dest);
            k += 1;
        }
        names.push(f.dest.clone());
    }
    Plan {
        misc,
        album_dir,
        files,
        release_id: release.map(|p| p.release.release_id.clone()),
        release_group_id: release.map(|p| p.release.release_group_id.clone()),
    }
}

/// The release's genres (release group's, else the artist's) and its cover
/// from the Cover Art Archive. Either may be missing.
pub fn release_extras(p: &Proposal) -> (Vec<String>, Option<Picture>) {
    let r = musicbrainz::Release {
        id: p.release.release_id.clone(),
        release_group_id: p.release.release_group_id.clone(),
        artist_ids: p.release.artist_ids.clone(),
        ..Default::default()
    };
    (musicbrainz::genres(&r).unwrap_or_default(), cover::fetch_front(&r).ok().flatten())
}

// ---------------------------------------------------------------- writing

#[derive(Debug, Default, Clone)]
pub struct Report {
    pub written: usize,
    /// Already in the library: left as they were.
    pub skipped: usize,
    pub failed: Vec<(PathBuf, String)>,
    pub album_dir: PathBuf,
    /// The album's name in the outbox, if it was queued for the server.
    pub queued: Option<String>,
    /// What `after_write` said (the lyrics found, ADR-0002).
    pub after_write: Option<String>,
}

/// Writes the plan: each file to `.part` then renamed, never over an
/// existing one; the cover as cover.jpg (if the folder has none) and in each
/// file (unless the release gave none: then the files' own). The album is
/// queued for the server. `progress(done, total, file)`. `after_write` gets
/// the files written, before the album is queued (still locked): lyrics.
pub fn import(
    s: &Settings,
    plan: &Plan,
    cover: Option<&Picture>,
    progress: &dyn Fn(usize, usize, &str),
    after_write: &dyn Fn(&[PathBuf]) -> Option<String>,
) -> Result<Report> {
    let mut r = Report { album_dir: plan.album_dir.clone(), ..Default::default() };
    for f in &plan.files {
        if in_library(s, &f.src) {
            bail!("{} is already in the library", f.src.display());
        }
    }
    std::fs::create_dir_all(&plan.album_dir).with_context(|| format!("creating {}", plan.album_dir.display()))?;
    // Not sent half done (the same lock as a disc being ripped into it).
    let name = outbox::album_name(s, &plan.album_dir).ok();
    let _busy = match &name {
        Some(n) => Some(lock::lock(&s.cache_dir, &outbox::ripping_lock_name(n))?),
        None => None,
    };
    let total = plan.files.len();
    let mut written = Vec::new();
    for (i, f) in plan.files.iter().enumerate() {
        let file_name = f.dest.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        progress(i, total, &file_name);
        if flac_encode::present(&f.dest) {
            r.skipped += 1;
            continue;
        }
        let res = if f.encode { write_flac(f, cover) } else { write_copy(f, cover) };
        match res {
            Ok(()) => {
                r.written += 1;
                written.push(f.dest.clone());
            }
            Err(e) => r.failed.push((f.src.clone(), format!("{e:#}"))),
        }
    }
    progress(total, total, "");
    if let Some(c) = cover {
        let has = ["cover.jpg", "cover.png", "cover.webp"].iter().any(|n| plan.album_dir.join(n).exists());
        if !has && r.written > 0 {
            let p = plan.album_dir.join(cover::file_name(c));
            if let Err(e) = std::fs::write(&p, &c.data) {
                r.failed.push((p, e.to_string()));
            }
        }
    }
    if !written.is_empty() {
        r.after_write = after_write(&written);
    }
    if r.written > 0
        && let Some(n) = name
    {
        Outbox::update(s, |o| o.add(&n))?;
        r.queued = Some(n);
    }
    Ok(r)
}

/// Whether `p` is inside the FLAC or Miscellaneous library (nothing to import:
/// Review tags and `localbeat enrich` fix those in place).
pub fn in_library(s: &Settings, p: &Path) -> bool {
    let canon = |x: &Path| std::fs::canonicalize(x).unwrap_or_else(|_| x.to_path_buf());
    let p = canon(p);
    [&s.flac_dir, &s.misc_dir].iter().any(|root| p.starts_with(canon(root)))
}

fn part_of(dest: &Path) -> PathBuf {
    let mut p = dest.as_os_str().to_owned();
    p.push(".part");
    PathBuf::from(p)
}

/// A lossless file, re-encoded to FLAC (libFLAC verifies every block),
/// keeping its sample rate, channels and bit depth.
fn write_flac(f: &PlannedFile, cover: Option<&Picture>) -> Result<()> {
    let spec = audio_source::pcm_spec(&f.src)?;
    let own_cover;
    let cover = match cover {
        Some(c) => Some(c),
        None => {
            own_cover = audio_source::read_info(&f.src).ok().and_then(|i| i.cover).and_then(|d| cover::picture(d).ok());
            own_cover.as_ref()
        }
    };
    let tmp = part_of(&f.dest);
    let format = PcmFormat { channels: spec.channels, bits: spec.bits, rate: spec.rate, frames: spec.frames };
    flac_encode::write_flac_pcm(&tmp, format, &f.tags, cover, 5, |push| audio_source::decode_pcm(&f.src, spec.bits, |s| push(s)))
        .with_context(|| format!("converting {}", f.src.display()))?;
    flac_encode::put_in_place(&tmp, &f.dest)
}

/// A lossy file, copied as it is, then its tags set.
fn write_copy(f: &PlannedFile, cover: Option<&Picture>) -> Result<()> {
    let tmp = part_of(&f.dest);
    std::fs::copy(&f.src, &tmp).with_context(|| format!("copying {}", f.src.display()))?;
    let tagged = (|| -> Result<()> {
        // lofty knows the format by the name: tag a copy named like the original.
        let ext = ext_of(&f.dest);
        let named = tmp.with_extension(format!("part.{ext}"));
        std::fs::rename(&tmp, &named)?;
        let res = write_tags(&named, &f.tags, cover);
        std::fs::rename(&named, &tmp)?;
        res
    })();
    if let Err(e) = tagged {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    std::fs::File::open(&tmp).and_then(|f| f.sync_all()).ok();
    flac_encode::put_in_place(&tmp, &f.dest)
}

/// The generic key for a Vorbis comment name (those lofty maps in every format).
fn item_key(name: &str) -> Option<ItemKey> {
    Some(match name.to_uppercase().as_str() {
        "TITLE" => ItemKey::TrackTitle,
        "ARTIST" => ItemKey::TrackArtist,
        "ALBUM" => ItemKey::AlbumTitle,
        "ALBUMARTIST" => ItemKey::AlbumArtist,
        "DATE" => ItemKey::RecordingDate,
        "ORIGINALDATE" => ItemKey::OriginalReleaseDate,
        "GENRE" => ItemKey::Genre,
        "COMPOSER" => ItemKey::Composer,
        "LABEL" => ItemKey::Label,
        "CATALOGNUMBER" => ItemKey::CatalogNumber,
        "BARCODE" => ItemKey::Barcode,
        "ISRC" => ItemKey::Isrc,
        "RELEASETYPE" => ItemKey::MusicBrainzReleaseType,
        "MUSICBRAINZ_TRACKID" => ItemKey::MusicBrainzRecordingId,
        "MUSICBRAINZ_RELEASETRACKID" => ItemKey::MusicBrainzTrackId,
        "MUSICBRAINZ_ARTISTID" => ItemKey::MusicBrainzArtistId,
        "MUSICBRAINZ_ALBUMID" => ItemKey::MusicBrainzReleaseId,
        "MUSICBRAINZ_RELEASEGROUPID" => ItemKey::MusicBrainzReleaseGroupId,
        "MUSICBRAINZ_ALBUMARTISTID" => ItemKey::MusicBrainzReleaseArtistId,
        _ => return None,
    })
}

/// Sets `tags` in a lossy file (its other tags stay) and embeds the cover
/// if it has no picture yet.
pub fn write_tags(path: &Path, tags: &[(String, String)], cover: Option<&Picture>) -> Result<()> {
    let mut tf = lofty::read_from_path(path).with_context(|| format!("reading tags of {}", path.display()))?;
    let tt = tf.primary_tag_type();
    if tf.tag_mut(tt).is_none() {
        tf.insert_tag(Tag::new(tt));
    }
    let tag = tf.tag_mut(tt).ok_or_else(|| anyhow!("no tag in {}", path.display()))?;
    let get = |k: &str| tags.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
    let mut done: Vec<ItemKey> = Vec::new();
    for (k, v) in tags {
        let Some(key) = item_key(k) else { continue };
        if !done.contains(&key) {
            tag.remove_key(key);
            done.push(key);
        }
        tag.push(TagItem::new(key, ItemValue::Text(v.clone())));
    }
    if let Some(n) = number(get("TRACKNUMBER")) {
        tag.set_track(n as u32);
    }
    if let Some(n) = number(get("TRACKTOTAL")) {
        tag.set_track_total(n as u32);
    }
    if let Some(n) = number(get("DISCNUMBER")) {
        tag.set_disk(n as u32);
    }
    if let Some(n) = number(get("DISCTOTAL")) {
        tag.set_disk_total(n as u32);
    }
    if let Some(c) = cover.filter(|_| tag.pictures().is_empty()) {
        let mime = match c.mime.as_str() {
            "image/png" => MimeType::Png,
            _ => MimeType::Jpeg,
        };
        tag.push_picture(LoftyPicture::unchecked(c.data.clone()).pic_type(PictureType::CoverFront).mime_type(mime).build());
    }
    tag.save_to_path(path, WriteOptions::default()).with_context(|| format!("writing tags to {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(path: &str, album: &str, album_artist: &str, n: usize, lossless: bool) -> SourceTrack {
        SourceTrack {
            path: PathBuf::from(path),
            title: format!("Song {n}"),
            artist: "Band".into(),
            album: album.into(),
            album_artist: album_artist.into(),
            track: Some(n),
            disc: None,
            seconds: Some(180.0),
            lossless,
            tags: vec![("TITLE".into(), format!("Song {n}")), ("ARTIST".into(), "Band".into()), ("ALBUM".into(), album.into()), ("TRACKNUMBER".into(), n.to_string()), ("REPLAYGAIN_TRACK_GAIN".into(), "-3 dB".into())],
            has_cover: false,
        }
    }

    fn fake(list: Vec<SourceTrack>) -> impl Fn(&Path) -> Result<SourceTrack> {
        move |p: &Path| list.iter().find(|t| t.path == p).cloned().ok_or_else(|| anyhow!("unreadable"))
    }

    #[test]
    fn albums_are_grouped_by_their_tags() {
        let list = vec![
            track("/in/Set/CD1/01.flac", "Set", "Band", 1, true),
            track("/in/Set/CD2/01.flac", "Set", "Band", 1, true),
            track("/in/loose/a.mp3", "One", "", 1, false),
            track("/in/loose/b.mp3", "Two", "", 1, false),
            track("/in/untagged/x.mp3", "", "", 1, false),
            track("/in/untagged/y.mp3", "", "", 2, false),
        ];
        let paths: Vec<PathBuf> = list.iter().map(|t| t.path.clone()).chain([PathBuf::from("/in/bad.mp3")]).collect();
        let (albums, errors) = group(&paths, &fake(list));
        let names: Vec<(&str, usize)> = albums.iter().map(|a| (a.album.as_str(), a.tracks.len())).collect();
        assert_eq!(names, [("Set", 2), ("One", 1), ("Two", 1), ("untagged", 2)]);
        assert_eq!(albums[3].artist, "Band", "the artist tag when there is no album tag");
        assert_eq!(errors.len(), 1);
        assert!(albums[0].lossless() && !albums[1].lossless());
    }

    #[test]
    fn disc_folders() {
        for n in ["CD1", "cd 2", "Disc 1", "disk_02", "CD1 - Live"] {
            assert!(is_disc_folder(n), "{n}");
        }
        for n in ["CDs", "Discography", "Disc", "Album"] {
            assert!(!is_disc_folder(n), "{n}");
        }
    }

    #[test]
    fn release_ids_from_links() {
        let id = "0a1b2c3d-4e5f-6789-abcd-ef0123456789";
        assert_eq!(release_id(id).as_deref(), Some(id));
        assert_eq!(release_id(&format!("https://musicbrainz.org/release/{id}/discids")).as_deref(), Some(id));
        assert_eq!(release_id(&id.to_uppercase()).as_deref(), Some(id));
        assert_eq!(release_id("not an id"), None);
    }

    fn settings(name: &str) -> Settings {
        let dir = std::env::temp_dir().join(format!("localbeat-import-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut s = Settings::load();
        s.config_dir = dir.join("config");
        s.cache_dir = dir.join("cache");
        s.flac_dir = dir.join("FLAC");
        s.misc_dir = dir.join("Miscellaneous");
        s
    }

    fn album(tracks: Vec<SourceTrack>) -> SourceAlbum {
        SourceAlbum { dir: PathBuf::from("/in/x"), album: tracks[0].album.clone(), artist: "Band".into(), tracks, cover: None }
    }

    #[test]
    fn plans_follow_the_library_contract() {
        let s = settings("plan");
        let a = album(vec![track("/in/x/1.wav", "Rec: One?", "Band", 1, true), track("/in/x/2.flac", "Rec: One?", "Band", 2, true)]);
        let rel = Candidate {
            release_id: "rel".into(),
            title: "Rec: One?".into(),
            artist: "The Band".into(),
            discs: 2,
            date: "1999-02-03".into(),
            original_date: "1998".into(),
            release_types: vec!["Album".into()],
            tracks: vec![
                CandTrack { disc: 1, position: 1, disc_tracks: 1, title: "Song 1".into(), artist: "The Band".into(), recording_id: "r1".into(), ..Default::default() },
                CandTrack { disc: 2, position: 1, disc_tracks: 1, title: "Song 2".into(), artist: "The Band".into(), recording_id: "r2".into(), ..Default::default() },
            ],
            ..Default::default()
        };
        let m = enrich::score(&a.local(), &rel);
        let p = Proposal { release: rel, m, by_sound: false, tagged: false };
        let plan = plan(&s, &a, &Choice::Release(&p), &["Rock".into()]);
        assert!(!plan.misc);
        assert_eq!(plan.album_dir, s.flac_dir.join("The Band").join("Rec： One？"));
        let names: Vec<String> = plan.files.iter().map(|f| f.dest.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(names, ["1.01. The Band - Song 1.flac", "2.01. The Band - Song 2.flac"]);
        let t = &plan.files[1].tags;
        let has = |k: &str, v: &str| t.iter().any(|(a, b)| a == k && b == v);
        assert!(has("DISCNUMBER", "2") && has("DISCTOTAL", "2") && has("ORIGINALYEAR", "1998") && has("GENRE", "Rock"));
        assert!(has("RELEASETYPE", "album") && has("MUSICBRAINZ_TRACKID", "r2") && has("ALBUMARTIST", "The Band"));
        assert!(plan.files.iter().all(|f| f.encode && !f.exists));
    }

    #[test]
    fn as_is_keeps_the_files_own_tags_and_lossy_goes_to_miscellaneous() {
        let s = settings("asis");
        let a = album(vec![track("/in/x/1.mp3", "Live", "Band", 1, false), track("/in/x/1b.mp3", "Live", "Band", 1, false), track("/in/x/2.flac", "Live", "Band", 2, true)]);
        let plan = plan(&s, &a, &Choice::AsIs, &[]);
        assert!(plan.misc, "any lossy file: Miscellaneous");
        assert_eq!(plan.album_dir, s.misc_dir.join("Band").join("Live"));
        let names: Vec<String> = plan.files.iter().map(|f| f.dest.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(names, ["01. Band - Song 1.mp3", "01. Band - Song 1 (2).mp3", "02. Band - Song 2.flac"]);
        assert!(!plan.files[0].encode && plan.files[2].encode);
        let t = &plan.files[0].tags;
        assert!(t.iter().any(|(k, v)| k == "ALBUMARTIST" && v == "Band"));
        assert!(!t.iter().any(|(k, _)| k.starts_with("REPLAYGAIN")), "file-specific tags dropped");
    }

    /// A 24-bit stereo WAV of `frames` frames at 48 kHz (a ramp per channel).
    fn wav(path: &Path, frames: u32) -> Vec<i32> {
        let mut samples = Vec::new();
        let mut data = Vec::new();
        for i in 0..frames as i32 {
            for ch in 0..2 {
                let v = (i * 977 + ch * 50_000) % 8_000_000 - 4_000_000;
                samples.push(v);
                data.extend_from_slice(&v.to_le_bytes()[..3]);
            }
        }
        let mut w = Vec::new();
        w.extend_from_slice(b"RIFF");
        w.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
        w.extend_from_slice(b"WAVEfmt ");
        w.extend_from_slice(&16u32.to_le_bytes());
        w.extend_from_slice(&1u16.to_le_bytes());
        w.extend_from_slice(&2u16.to_le_bytes());
        w.extend_from_slice(&48_000u32.to_le_bytes());
        w.extend_from_slice(&(48_000u32 * 6).to_le_bytes());
        w.extend_from_slice(&6u16.to_le_bytes());
        w.extend_from_slice(&24u16.to_le_bytes());
        w.extend_from_slice(b"data");
        w.extend_from_slice(&(data.len() as u32).to_le_bytes());
        w.extend_from_slice(&data);
        std::fs::write(path, w).unwrap();
        samples
    }

    #[test]
    fn a_wav_becomes_an_exact_flac_and_is_queued() {
        let s = settings("wav");
        let src = s.config_dir.parent().unwrap().join("in").join("Band - Rec");
        std::fs::create_dir_all(&src).unwrap();
        let samples = wav(&src.join("01 Opening.wav"), 30_000);
        let g = gather(std::slice::from_ref(&src));
        assert_eq!(g.albums.len(), 1, "{:?}", g.errors);
        let a = &g.albums[0];
        assert!(a.lossless());
        assert_eq!((a.artist.as_str(), a.album.as_str(), a.tracks[0].title.as_str()), ("Band", "Rec", "Opening"));
        let plan = plan(&s, a, &Choice::AsIs, &[]);
        let r = import(&s, &plan, None, &|_, _, _| {}, &|_| None).unwrap();
        assert_eq!((r.written, r.skipped, r.failed.len()), (1, 0, 0), "{:?}", r.failed);
        let out = s.flac_dir.join("Band").join("Rec").join("01. Band - Opening.flac");
        let spec = audio_source::pcm_spec(&out).unwrap();
        assert_eq!((spec.rate, spec.channels, spec.bits), (48_000, 2, 24));
        let mut back = Vec::new();
        audio_source::decode_pcm(&out, spec.bits, |x| {
            back.extend_from_slice(x);
            Ok(())
        })
        .unwrap();
        assert!(back == samples, "the audio is bit for bit the WAV's");
        let tags = flacfile::read_tags(&out).unwrap();
        assert_eq!((tags.tag("ALBUM"), tags.tag("ALBUMARTIST"), tags.tag("TITLE")), (Some("Rec"), Some("Band"), Some("Opening")));
        assert_eq!(r.queued.as_deref(), Some("Band/Rec"));
        assert_eq!(Outbox::load(&s).pending(), ["Band/Rec"]);
        // Again: nothing is overwritten.
        let again = import(&s, &plan, None, &|_, _, _| {}, &|_| None).unwrap();
        assert_eq!((again.written, again.skipped), (0, 1));
        assert!(import(&s, &crate::import::plan(&s, &gather(std::slice::from_ref(&s.flac_dir)).albums[0], &Choice::AsIs, &[]), None, &|_, _, _| {}, &|_| None).is_err(), "not from the library itself");
    }

    #[test]
    fn a_lossy_song_is_copied_and_tagged_in_miscellaneous() {
        let s = settings("m4a");
        let src = s.config_dir.parent().unwrap().join("in");
        std::fs::create_dir_all(&src).unwrap();
        let f = src.join("track.m4a");
        std::fs::write(&f, include_bytes!("../../player/testdata/song.m4a")).unwrap();
        let g = gather(std::slice::from_ref(&f));
        let a = &g.albums[0];
        assert!(!a.lossless());
        let p = Proposal {
            release: Candidate {
                release_id: "rel".into(),
                title: "Tone Poems".into(),
                artist: "Sine Wave".into(),
                discs: 1,
                tracks: vec![CandTrack { disc: 1, position: 3, disc_tracks: 9, title: "A 440".into(), artist: "Sine Wave".into(), seconds: Some(1.0), ..Default::default() }],
                ..Default::default()
            },
            m: Match { mapping: vec![Some(0)], score: 1.0, album_similarity: 1.0, artist_similarity: 1.0, sure: true, why_not_sure: String::new() },
            by_sound: false,
            tagged: false,
        };
        let plan = plan(&s, a, &Choice::Release(&p), &["Ambient".into()]);
        let pic = cover::picture(include_bytes!("../../gui/assets/localbeat-256.png").to_vec()).ok();
        let r = import(&s, &plan, pic.as_ref(), &|_, _, _| {}, &|_| None).unwrap();
        assert_eq!((r.written, r.failed.len()), (1, 0), "{:?}", r.failed);
        let out = s.misc_dir.join("Sine Wave").join("Tone Poems").join("03. Sine Wave - A 440.m4a");
        let info = audio_source::read_info(&out).unwrap();
        let tag = |k: &str| info.tags.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
        assert_eq!((tag("ALBUM"), tag("TITLE"), tag("TRACKNUMBER"), tag("GENRE")), (Some("Tone Poems"), Some("A 440"), Some("3"), Some("Ambient")));
        assert!(info.cover.is_some() == pic.is_some());
        assert_eq!(r.queued.as_deref(), Some("Miscellaneous:Sine Wave/Tone Poems"));
        assert!(f.exists(), "the original stays");
    }

    #[test]
    fn alac_keeps_its_24_bits() {
        let dir = settings("alac").config_dir.parent().unwrap().to_path_buf();
        std::fs::create_dir_all(&dir).unwrap();
        let (wav, alac) = (dir.join("t.wav"), dir.join("t.m4a"));
        std::fs::write(&wav, include_bytes!("../tests/data/tone24.wav")).unwrap();
        std::fs::write(&alac, include_bytes!("../tests/data/tone24-alac.m4a")).unwrap();
        let decode = |p: &Path| {
            let spec = audio_source::pcm_spec(p).unwrap();
            let mut v = Vec::new();
            audio_source::decode_pcm(p, spec.bits, |x| {
                v.extend_from_slice(x);
                Ok(())
            })
            .unwrap();
            (spec.bits, v)
        };
        let (wb, w) = decode(&wav);
        let (ab, a) = decode(&alac);
        assert_eq!((wb, ab), (24, 24));
        assert!(w.iter().any(|s| s & 0xff != 0), "the test tone uses the low bits");
        assert!(a == w, "ALAC decodes to the WAV's samples");
        assert!(read_track(&alac).unwrap().lossless);
    }
}
