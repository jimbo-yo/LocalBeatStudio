//! Lyrics from LRCLIB (lrclib.net), kept in the FLAC's `LYRICS` tag
//! (docs/adr/0002-lyrics.md).
//!
//! - [`lookup`]: one song on LRCLIB (`/api/get`, then `/api/search`), accepted
//!   only within ±2 s of the file's length; synced (LRC) before plain.
//! - [`read_lyrics`] / [`write_lyrics`]: the tag in a local FLAC (mtime kept).
//! - [`State`]: `<config>/lyrics/state.json`, what was looked up and written,
//!   per song; [`State::needs_lookup`] is the rule for when to ask again.
//! - [`parse_lrc`]: synced lyrics as (seconds, line) for display.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use lofty::config::{ParseOptions, ParsingMode, WriteOptions};
use lofty::file::AudioFile;
use lofty::ogg::tag::VorbisComments;
use serde::{Deserialize, Serialize};

/// The tag lyrics are written to (LRC text when synced, else plain).
pub const TAG: &str = "LYRICS";
/// Read as lyrics too (Picard and others), never written.
pub const OTHER_TAG: &str = "UNSYNCEDLYRICS";
/// LRCLIB's length must be this close to the file's (seconds).
pub const MAX_LENGTH_DIFF: f64 = 2.0;
/// Not found is asked again after this long (LRCLIB keeps growing), and so
/// is plain lyrics we wrote (LRCLIB may have synced ones by then).
pub const RETRY_AFTER_SECS: i64 = 90 * 24 * 3600;

const API: &str = "https://lrclib.net/api/";

// ---------------------------------------------------------------- LRCLIB

/// What LRCLIB has for a song.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    Synced(String),
    Plain(String),
    Instrumental,
    NotFound,
}

impl Found {
    pub fn status(&self) -> Status {
        match self {
            Found::Synced(_) => Status::Synced,
            Found::Plain(_) => Status::Plain,
            Found::Instrumental => Status::Instrumental,
            Found::NotFound => Status::NotFound,
        }
    }

    /// The text to write, if any.
    pub fn text(&self) -> Option<&str> {
        match self {
            Found::Synced(t) | Found::Plain(t) => Some(t),
            _ => None,
        }
    }
}

/// The song as the file describes it.
#[derive(Debug, Clone)]
pub struct Query<'a> {
    /// The song's own artist (not the album artist).
    pub artist: &'a str,
    pub title: &'a str,
    pub album: &'a str,
    pub seconds: f64,
}

/// One LRCLIB record (`/api/get` gives one, `/api/search` a list).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Record {
    pub id: i64,
    pub track_name: String,
    pub artist_name: String,
    pub album_name: String,
    pub duration: f64,
    pub instrumental: bool,
    pub plain_lyrics: Option<String>,
    pub synced_lyrics: Option<String>,
}

impl Record {
    fn found(&self) -> Found {
        let nonempty =
            |s: &Option<String>| s.as_deref().map(str::trim).filter(|t| !t.is_empty()).map(str::to_string);
        if let Some(t) = nonempty(&self.synced_lyrics) {
            Found::Synced(t)
        } else if let Some(t) = nonempty(&self.plain_lyrics) {
            Found::Plain(t)
        } else if self.instrumental {
            Found::Instrumental
        } else {
            Found::NotFound
        }
    }
}

/// The record to take: among records whose length is within
/// [`MAX_LENGTH_DIFF`] of the song's, one with synced lyrics, else plain, else
/// instrumental; the closest length among equals. Records with nothing at all
/// don't count.
pub fn choose(records: &[Record], seconds: f64) -> Found {
    let rank = |f: &Found| match f {
        Found::Synced(_) => 0,
        Found::Plain(_) => 1,
        Found::Instrumental => 2,
        Found::NotFound => 3,
    };
    records
        .iter()
        .filter(|r| (r.duration - seconds).abs() <= MAX_LENGTH_DIFF)
        .map(|r| (r.found(), (r.duration - seconds).abs()))
        .filter(|(f, _)| *f != Found::NotFound)
        .min_by(|(a, da), (b, db)| rank(a).cmp(&rank(b)).then(da.total_cmp(db)))
        .map(|(f, _)| f)
        .unwrap_or(Found::NotFound)
}

/// Asks LRCLIB for one song (1 request/s across threads). `Err` means LRCLIB
/// couldn't be asked (offline, down): nothing is decided, try again later.
pub fn lookup(q: &Query) -> Result<Found> {
    let dur = q.seconds.round().to_string();
    let got = get_json(
        "get",
        &[("artist_name", q.artist), ("track_name", q.title), ("album_name", q.album), ("duration", &dur)],
    )?;
    if let Some(v) = got {
        let rec: Record = serde_json::from_value(v).context("reading LRCLIB's answer")?;
        let f = choose(std::slice::from_ref(&rec), q.seconds);
        if f != Found::NotFound {
            return Ok(f);
        }
    }
    let list = get_json("search", &[("artist_name", q.artist), ("track_name", q.title)])?;
    let recs: Vec<Record> = match list {
        Some(v) => serde_json::from_value(v).context("reading LRCLIB's search answer")?,
        None => Vec::new(),
    };
    Ok(choose(&recs, q.seconds))
}

fn agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::Agent::config_builder()
            .user_agent(concat!("LocalBeatStudio/", env!("CARGO_PKG_VERSION")))
            .timeout_global(Some(Duration::from_secs(30)))
            .build()
            .into()
    })
}

/// GET `/api/<path>` as JSON; `Ok(None)` on 404. Busy answers (429, 5xx) are
/// waited out a few times, network errors retried twice.
fn get_json(path: &str, params: &[(&str, &str)]) -> Result<Option<serde_json::Value>> {
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    let url = format!("{API}{path}");
    let (mut failures, mut busy) = (0u32, 0u32);
    loop {
        {
            let mut last = LAST.lock().unwrap();
            if let Some(t) = *last {
                std::thread::sleep(Duration::from_millis(1000).saturating_sub(t.elapsed()));
            }
            *last = Some(Instant::now());
        }
        let mut req = agent().get(&url);
        for (k, v) in params {
            req = req.query(*k, *v);
        }
        match req.config().http_status_as_error(false).build().call() {
            Ok(mut resp) => match resp.status().as_u16() {
                200..=299 => {
                    return resp.body_mut().read_json().map(Some).with_context(|| format!("reading {url}"));
                }
                404 => return Ok(None),
                429 | 500..=599 if busy < 4 => {
                    busy += 1;
                    std::thread::sleep(Duration::from_secs(5 * busy as u64));
                }
                code => bail!("LRCLIB returned HTTP {code} for {url}"),
            },
            Err(_) if failures < 2 => {
                failures += 1;
                std::thread::sleep(Duration::from_secs(3));
            }
            Err(e) => return Err(e).with_context(|| format!("asking LRCLIB ({url})")),
        }
    }
}

// ---------------------------------------------------------------- LRC

/// True if `text` is LRC (at least one line starting with a `[mm:ss]` time).
pub fn is_synced(text: &str) -> bool {
    text.lines().any(|l| !line_times(l.trim()).0.is_empty())
}

/// Synced lyrics as (seconds, line), in time order. A line with several
/// times (`[00:12.00][01:30.00]Chorus`) appears once per time; metadata lines
/// (`[ar:...]`) and lines without a time are left out. Empty lines are kept
/// (instrumental breaks).
pub fn parse_lrc(text: &str) -> Vec<(f64, String)> {
    let mut out = Vec::new();
    for l in text.lines() {
        let (times, rest) = line_times(l.trim());
        for t in times {
            out.push((t, rest.trim().to_string()));
        }
    }
    out.sort_by(|a, b| a.0.total_cmp(&b.0));
    out
}

/// The leading `[mm:ss(.xx)]` times of a line and the text after them.
fn line_times(mut l: &str) -> (Vec<f64>, &str) {
    let mut times = Vec::new();
    while let Some(rest) = l.strip_prefix('[') {
        let Some(end) = rest.find(']') else { break };
        let Some(t) = parse_time(&rest[..end]) else { break };
        times.push(t);
        l = &rest[end + 1..];
    }
    (times, l)
}

fn parse_time(s: &str) -> Option<f64> {
    let (m, sec) = s.split_once(':')?;
    if m.is_empty() || !m.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let sec = sec.replace(':', ".");
    if sec.is_empty() || !sec.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return None;
    }
    let secs: f64 = sec.parse().ok()?;
    Some(m.parse::<f64>().ok()? * 60.0 + secs)
}

/// The words without times (for a plain view of synced lyrics).
pub fn plain_text(text: &str) -> String {
    if !is_synced(text) {
        return text.to_string();
    }
    let lines: Vec<String> = parse_lrc(text).into_iter().map(|(_, l)| l).collect();
    lines.join("\n")
}

// ---------------------------------------------------------------- the tag

fn parse_relaxed() -> ParseOptions {
    ParseOptions::new().parsing_mode(ParsingMode::Relaxed)
}

fn is_flac(path: &Path) -> bool {
    path.extension().is_some_and(|e| e.eq_ignore_ascii_case("flac"))
}

/// The lyrics in a FLAC (`LYRICS`, else `UNSYNCEDLYRICS`), if any.
pub fn read_lyrics(path: &Path) -> Result<Option<String>> {
    if !is_flac(path) {
        return Ok(None);
    }
    let mut f = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let flac = lofty::flac::FlacFile::read_from(&mut f, parse_relaxed())
        .with_context(|| format!("reading FLAC {}", path.display()))?;
    Ok(flac.vorbis_comments().and_then(lyrics_in))
}

fn lyrics_in(vc: &VorbisComments) -> Option<String> {
    [TAG, OTHER_TAG]
        .iter()
        .filter_map(|k| vc.get(k))
        .map(str::trim)
        .find(|t| !t.is_empty())
        .map(str::to_string)
}

/// Writes `text` as the FLAC's `LYRICS`, keeping its modified time, but only
/// if the file has no lyrics or still has the ones we wrote (`ours_md5`, see
/// [`md5_hex`]). Returns false (and changes nothing) when other lyrics are
/// there. `text` None removes lyrics we wrote (undo).
pub fn write_lyrics(path: &Path, text: Option<&str>, ours_md5: Option<&str>) -> Result<bool> {
    if !is_flac(path) {
        bail!("lyrics are only written to FLAC files ({})", path.display());
    }
    let orig_mtime = std::fs::metadata(path).and_then(|m| m.modified()).ok();
    let mut flac = {
        let mut f = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
        lofty::flac::FlacFile::read_from(&mut f, parse_relaxed())
            .with_context(|| format!("reading FLAC {}", path.display()))?
    };
    if flac.vorbis_comments().is_none() {
        flac.set_vorbis_comments(VorbisComments::new());
    }
    let vc = flac.vorbis_comments_mut().unwrap();
    let existing = lyrics_in(vc);
    if let Some(e) = &existing
        && ours_md5 != Some(md5_hex(e).as_str())
    {
        return Ok(false);
    }
    if text.is_none() && existing.is_none() {
        return Ok(true);
    }
    let _ = vc.remove(TAG);
    if let Some(t) = text {
        vc.insert(TAG.to_string(), t.to_string());
    }
    flac.save_to_path(path, WriteOptions::default())
        .with_context(|| format!("saving FLAC {}", path.display()))?;
    if let Some(mtime) = orig_mtime {
        let _ = std::fs::File::options().write(true).open(path).and_then(|f| f.set_modified(mtime));
    }
    Ok(true)
}

/// The fingerprint by which we recognise lyrics we wrote (of the trimmed text).
pub fn md5_hex(text: &str) -> String {
    format!("{:x}", md5::compute(text.trim().as_bytes()))
}

// ---------------------------------------------------------------- state

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Synced,
    Plain,
    Instrumental,
    NotFound,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub status: Status,
    /// When LRCLIB was last asked (seconds since 1970).
    pub checked: i64,
    /// [`md5_hex`] of the lyrics we wrote into the file, if we wrote any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub written_md5: Option<String>,
}

/// What's in a song's file, as far as this computer can tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InFile<'a> {
    /// No lyrics in the file.
    None,
    /// These lyrics are in the file.
    Text(&'a str),
    /// Can't be read from here (a server song): the server only replaces
    /// lyrics that aren't there or are ours.
    Unknown,
}

/// `<config>/lyrics/state.json`: per song (keyed by [`song_key`]).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct State {
    pub songs: BTreeMap<String, Entry>,
}

/// The state key of a song: its local path, or `server:<path>` for a song
/// only on the server.
pub fn song_key(local: Option<&Path>, server_path: Option<&str>) -> Option<String> {
    match (local, server_path) {
        (Some(p), _) => Some(p.to_string_lossy().into_owned()),
        (None, Some(rel)) => Some(format!("server:{rel}")),
        (None, None) => None,
    }
}

impl State {
    pub fn file(config_dir: &Path) -> PathBuf {
        config_dir.join("lyrics").join("state.json")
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
        std::fs::write(&tmp, serde_json::to_vec(self)?)?;
        std::fs::rename(&tmp, &f)?;
        Ok(())
    }

    /// Whether to ask LRCLIB about this song now (ADR-0002, rules 8 and 9).
    pub fn needs_lookup(&self, key: &str, in_file: InFile, now: i64) -> bool {
        let entry = self.songs.get(key);
        let stale = |e: &Entry| now - e.checked >= RETRY_AFTER_SECS;
        let ours = |t: &str| entry.and_then(|e| e.written_md5.as_deref()) == Some(md5_hex(t).as_str());
        match in_file {
            // Somebody else's lyrics stay; ours are upgraded from plain to synced.
            InFile::Text(t) if !ours(t) => false,
            InFile::Text(t) => !is_synced(t) && entry.is_some_and(stale),
            InFile::None | InFile::Unknown => match entry {
                None => true,
                Some(e) => match e.status {
                    Status::Instrumental => false,
                    Status::NotFound => stale(e),
                    // Written before but gone (a re-rip, a restored file): ask again.
                    Status::Synced | Status::Plain if in_file == InFile::None => true,
                    Status::Synced => false,
                    Status::Plain => stale(e),
                },
            },
        }
    }

    /// The fingerprint of lyrics we wrote for this song, if any.
    pub fn ours(&self, key: &str) -> Option<&str> {
        self.songs.get(key).and_then(|e| e.written_md5.as_deref())
    }

    /// Records a lookup: `written` is true when its lyrics went into the file.
    pub fn record(&mut self, key: &str, found: &Found, written: bool, now: i64) {
        let written_md5 = match (written, found.text()) {
            (true, Some(t)) => Some(md5_hex(t)),
            // Not written this time (e.g. other lyrics are there): keep what we know.
            _ => self.songs.get(key).and_then(|e| e.written_md5.clone()),
        };
        self.songs.insert(key.to_string(), Entry { status: found.status(), checked: now, written_md5 });
    }
}

/// Seconds since 1970, now.
pub fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(duration: f64, synced: Option<&str>, plain: Option<&str>, instrumental: bool) -> Record {
        Record {
            duration,
            instrumental,
            synced_lyrics: synced.map(str::to_string),
            plain_lyrics: plain.map(str::to_string),
            ..Default::default()
        }
    }

    #[test]
    fn choose_takes_close_lengths_only_and_prefers_synced() {
        let recs = [
            rec(200.0, None, Some("plain near"), false),
            rec(201.5, Some("[00:01.00]synced"), Some("p"), false),
            rec(230.0, Some("[00:01.00]far"), None, false),
        ];
        assert_eq!(choose(&recs, 200.2), Found::Synced("[00:01.00]synced".into()));
        assert_eq!(choose(&recs, 203.0), Found::Synced("[00:01.00]synced".into()));
        assert_eq!(choose(&recs, 198.1), Found::Plain("plain near".into()));
        assert_eq!(choose(&recs, 215.0), Found::NotFound);
        assert_eq!(choose(&[rec(100.0, None, Some("  "), true)], 100.0), Found::Instrumental);
        assert_eq!(choose(&[rec(100.0, None, None, false)], 100.0), Found::NotFound);
        assert_eq!(choose(&[], 100.0), Found::NotFound);
    }

    #[test]
    fn record_reads_lrclib_json() {
        let r: Record = serde_json::from_str(
            r#"{"id":3396226,"trackName":"I Want to Live","artistName":"Borislav Slavov","albumName":"Baldur's Gate 3","duration":233,"instrumental":false,"plainLyrics":"I feel","syncedLyrics":"[00:17.12] I feel"}"#,
        )
        .unwrap();
        assert_eq!(r.duration, 233.0);
        assert_eq!(r.found(), Found::Synced("[00:17.12] I feel".into()));
    }

    #[test]
    fn lrc_parsing() {
        let t = "[ar:Someone]\n[00:12.50]First\n[01:02.00][00:30]Chorus\n[00:40.00]\nno time\n";
        assert!(is_synced(t));
        assert!(!is_synced("Just words\n[Chorus]\nmore"));
        assert_eq!(
            parse_lrc(t),
            vec![
                (12.5, "First".to_string()),
                (30.0, "Chorus".to_string()),
                (40.0, String::new()),
                (62.0, "Chorus".to_string()),
            ]
        );
        assert_eq!(plain_text("[00:01.00]a\n[00:02.00]b"), "a\nb");
        assert_eq!(plain_text("a\nb"), "a\nb");
    }

    #[test]
    fn when_to_ask_again() {
        let now = 1_000_000_000;
        let old = now - RETRY_AFTER_SECS;
        let mut s = State::default();
        assert!(s.needs_lookup("a", InFile::None, now));
        assert!(s.needs_lookup("a", InFile::Unknown, now));
        // Someone else's lyrics: never.
        assert!(!s.needs_lookup("a", InFile::Text("[00:01.00]theirs"), now));
        assert!(!s.needs_lookup("a", InFile::Text("theirs"), now));

        s.record("i", &Found::Instrumental, false, old);
        assert!(!s.needs_lookup("i", InFile::None, now));

        s.record("n", &Found::NotFound, false, now - 10);
        assert!(!s.needs_lookup("n", InFile::None, now));
        s.record("n", &Found::NotFound, false, old);
        assert!(s.needs_lookup("n", InFile::None, now));

        // Ours, plain: upgraded after a while; ours, synced: never again.
        s.record("p", &Found::Plain("words".into()), true, now - 10);
        assert!(!s.needs_lookup("p", InFile::Text("words"), now));
        assert!(s.needs_lookup("p", InFile::Text("words"), now + RETRY_AFTER_SECS));
        assert!(!s.needs_lookup("p", InFile::Unknown, now));
        s.record("s", &Found::Synced("[00:01.00]x".into()), true, old);
        assert!(!s.needs_lookup("s", InFile::Text("[00:01.00]x"), now));
        assert!(!s.needs_lookup("s", InFile::Unknown, now));
        // Ours gone from the file: ask again.
        assert!(s.needs_lookup("s", InFile::None, now));
        // Not written (other lyrics there) keeps no claim on the file.
        s.record("o", &Found::Plain("lrclib".into()), false, now);
        assert!(!s.needs_lookup("o", InFile::Text("lrclib"), now + RETRY_AFTER_SECS));
    }

    #[test]
    #[ignore = "asks lrclib.net"]
    fn online_lookup() {
        let q = Query { artist: "Radiohead", title: "Karma Police", album: "OK Computer", seconds: 264.0 };
        assert!(matches!(lookup(&q).unwrap(), Found::Synced(_)));
        let q = Query { artist: "Radiohead", title: "Zqxv Never Written Song", album: "OK Computer", seconds: 200.0 };
        assert_eq!(lookup(&q).unwrap(), Found::NotFound);
    }

    #[test]
    fn write_only_over_nothing_or_ours() {
        let dir = std::env::temp_dir().join(format!("lb-lyrics-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("t.flac");
        let fmt = crate::flac_encode::PcmFormat { channels: 2, bits: 16, rate: 44100, frames: None };
        crate::flac_encode::write_flac_pcm(&file, fmt, &[], None, 5, |put| put(&[0i32; 4410 * 2])).unwrap();
        let mtime = std::fs::metadata(&file).unwrap().modified().unwrap();

        assert_eq!(read_lyrics(&file).unwrap(), None);
        assert!(write_lyrics(&file, Some("plain words"), None).unwrap());
        assert_eq!(read_lyrics(&file).unwrap().as_deref(), Some("plain words"));
        assert_eq!(std::fs::metadata(&file).unwrap().modified().unwrap(), mtime);
        // Not ours (no fingerprint, or another one): left alone.
        assert!(!write_lyrics(&file, Some("[00:01.00]new"), None).unwrap());
        assert!(!write_lyrics(&file, Some("[00:01.00]new"), Some(&md5_hex("other"))).unwrap());
        assert_eq!(read_lyrics(&file).unwrap().as_deref(), Some("plain words"));
        // Ours: upgraded, then undone.
        assert!(write_lyrics(&file, Some("[00:01.00]new"), Some(&md5_hex("plain words"))).unwrap());
        assert_eq!(read_lyrics(&file).unwrap().as_deref(), Some("[00:01.00]new"));
        assert!(write_lyrics(&file, None, Some(&md5_hex("[00:01.00]new"))).unwrap());
        assert_eq!(read_lyrics(&file).unwrap(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
