//! Finding lyrics for songs and writing them (docs/adr/0002-lyrics.md): the
//! one path used by `localbeat lyrics`, Studio's Find lyrics (Review tags and
//! Now Playing) and rips/imports.
//!
//! FLAC songs only. A local copy is written here; a server copy in place over
//! SSH (`localbeat-retag` with a `lyrics` field, admin writer key, home
//! network), only if the server lists the `songLyrics` extension (an older
//! one would ignore the field). The server, like [`lyrics::write_lyrics`],
//! only replaces lyrics that aren't there or that we wrote (`kept` otherwise).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Result, bail};
use localbeat_core::config::{Prefs, ServerPrefs, Settings};
use localbeat_core::library::{self, Origin, Song};
use localbeat_core::lyrics::{self, Found, InFile, Query, State};
use serde_json::json;

use crate::push;
use crate::retag::{self, resolve_local_server_path, send_server_retag};

/// Server writes are sent in batches of this many songs.
const SERVER_BATCH: usize = 25;
/// LRCLIB failing this many songs in a row stops the run (offline).
const MAX_FAILURES_IN_A_ROW: usize = 3;

/// Counts so far, for progress and the end summary.
#[derive(Debug, Clone, Default)]
pub struct Progress {
    pub total: usize,
    pub done: usize,
    /// Lyrics written (synced / plain).
    pub synced: usize,
    pub plain: usize,
    pub instrumental: usize,
    pub not_found: usize,
    /// Nothing to ask: lyrics already there, looked up recently, instrumental.
    pub skipped: usize,
    /// Found, but the file already had other lyrics (kept).
    pub kept: usize,
    /// Couldn't be written from here (a server song on a listener computer,
    /// away from home, or a server without lyrics support).
    pub not_writable: usize,
    /// LRCLIB couldn't be asked, or writing failed.
    pub failed: usize,
    /// The song being looked up ("Artist - Title").
    pub current: String,
    /// LRCLIB's answer for the last song asked about.
    pub last: Option<Found>,
}

impl Progress {
    pub fn summary(&self) -> String {
        let mut parts = vec![format!("{} synced", self.synced), format!("{} plain", self.plain)];
        for (n, what) in [
            (self.instrumental, "instrumental"),
            (self.not_found, "not found"),
            (self.kept, "kept their own lyrics"),
            (self.skipped, "had nothing to look up"),
            (self.not_writable, "couldn't be written from here"),
            (self.failed, "failed"),
        ] {
            if n > 0 {
                parts.push(format!("{n} {what}"));
            }
        }
        format!("Lyrics for {} song(s): {}", self.total, parts.join(", "))
    }
}

/// A song's copies: where it can be written.
struct Target {
    key: String,
    local: Option<PathBuf>,
    /// On the server, relative to its FLAC folder (written over SSH).
    server: Option<String>,
}

fn target(s: &Settings, sp: &ServerPrefs, song: &Song) -> Option<Target> {
    let (mut local, server) = retag::song_targets(s, song);
    let loopback = sp.is_local_loopback();
    if local.is_none() && loopback {
        local = server.as_deref().and_then(|rel| resolve_local_server_path(s, rel));
    }
    // A server on this computer is the local file itself.
    let server = if loopback { None } else { server };
    let key = lyrics::song_key(local.as_deref(), server.as_deref())?;
    Some(Target { key, local, server })
}

/// Whether the server can take lyrics: an admin writer key and a server
/// listing `songLyrics`. Asked once per run, when first needed.
struct ServerWrites {
    checked: Option<std::result::Result<(), String>>,
}

impl ServerWrites {
    fn ok(&mut self, s: &Settings, sp: &ServerPrefs) -> std::result::Result<(), String> {
        self.checked
            .get_or_insert_with(|| {
                if !sp.enabled() {
                    return Err("writing to the server needs an admin computer".into());
                }
                let Some((sub, _)) = localbeat_core::server_library::client(s) else {
                    return Err("no music server login".into());
                };
                match sub.supports_extension("songLyrics") {
                    Ok(true) => Ok(()),
                    Ok(false) => Err("the server doesn't take lyrics yet (update LocalBeatServer)".into()),
                    Err(e) => Err(format!("the server can't be reached: {e:#}")),
                }
            })
            .clone()
    }
}

struct PendingServer {
    key: String,
    rel: String,
    found: Found,
}

/// Looks up and writes lyrics for `songs` (non-FLAC songs are left out),
/// telling `progress` after each one; `stop` ends the run after the current
/// song. `force` asks LRCLIB even when the state says not to (Find lyrics on
/// one song); other lyrics in a file are still never replaced. Saves
/// `<config>/lyrics/state.json` as it goes. Returns the counts and notes
/// (server answers, write errors).
pub fn find_lyrics(
    s: &Settings,
    songs: &[&Song],
    force: bool,
    stop: &AtomicBool,
    progress: &dyn Fn(&Progress),
) -> Result<(Progress, Vec<String>)> {
    let how = How { force, local_only: false, max_failures: MAX_FAILURES_IN_A_ROW };
    run(s, songs, how, stop, progress)
}

/// Lyrics for files a rip or an import has just written, before the album
/// is queued for the server (ADR-0002 rule 6), so they go out with it. Only
/// the files here (the server has no copy yet), and the first failed lookup
/// ends it: an offline computer doesn't hold the album up; its songs wait
/// for Find lyrics or the batch. None if there was no FLAC to look up.
pub fn for_new_files(s: &Settings, files: &[PathBuf]) -> Option<String> {
    let songs: Vec<Song> = files
        .iter()
        .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("flac")))
        .filter_map(|p| library::read_file(p, origin_of(s, p)).ok())
        .collect();
    if songs.is_empty() {
        return None;
    }
    let refs: Vec<&Song> = songs.iter().collect();
    let how = How { force: false, local_only: true, max_failures: 1 };
    Some(match run(s, &refs, how, &AtomicBool::new(false), &|_| {}) {
        Ok((p, notes)) => match notes.iter().find(|n| n.starts_with("stopped: ")) {
            Some(n) => format!("Lyrics not looked up ({}); Find lyrics on the Review tags page later", &n["stopped: ".len()..]),
            None => p.summary(),
        },
        Err(e) => format!("Lyrics: {e:#}"),
    })
}

/// The library a file is in (lyrics are only written to FLAC, kept in the
/// FLAC library, but a FLAC imported into Miscellaneous is read the same).
fn origin_of(s: &Settings, p: &Path) -> Origin {
    if p.starts_with(&s.misc_dir) { Origin::Misc } else { Origin::Flac }
}

/// How a run goes.
#[derive(Clone, Copy)]
struct How {
    /// Ask LRCLIB even for songs asked about recently.
    force: bool,
    /// Only the files on this computer, never the server's copies.
    local_only: bool,
    /// LRCLIB failing this many songs in a row stops the run (offline).
    max_failures: usize,
}

fn run(
    s: &Settings,
    songs: &[&Song],
    how: How,
    stop: &AtomicBool,
    progress: &dyn Fn(&Progress),
) -> Result<(Progress, Vec<String>)> {
    let How { force, local_only, max_failures } = how;
    let sp = Prefs::load(s).server;
    let mut state = State::load(&s.config_dir);
    let songs: Vec<&Song> = songs.iter().copied().filter(|x| x.codec == "FLAC").collect();
    let mut p = Progress { total: songs.len(), ..Default::default() };
    let mut notes = Vec::new();
    let mut server = ServerWrites { checked: None };
    let mut pending: Vec<PendingServer> = Vec::new();
    let mut server_updated = 0usize;
    let mut failures_in_a_row = 0usize;
    progress(&p);

    for song in songs {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        p.current = format!("{} - {}", song.artist, song.title);
        progress(&p);
        let done = |p: &mut Progress| {
            p.done += 1;
            progress(p);
        };
        let Some(mut t) = target(s, &sp, song) else {
            p.not_writable += 1;
            done(&mut p);
            continue;
        };
        if local_only {
            t.server = None;
        }
        let now = lyrics::now();

        let in_file_text = match &t.local {
            Some(path) => match lyrics::read_lyrics(path) {
                Ok(x) => x,
                Err(e) => {
                    notes.push(format!("{e:#}"));
                    p.failed += 1;
                    done(&mut p);
                    continue;
                }
            },
            None => None,
        };
        let in_file = match (&t.local, &in_file_text) {
            (Some(_), Some(text)) => InFile::Text(text),
            (Some(_), None) => InFile::None,
            (None, _) => InFile::Unknown,
        };
        if !force && !state.needs_lookup(&t.key, in_file, now) {
            p.skipped += 1;
            done(&mut p);
            continue;
        }
        // A song only on the server: only worth asking if it can be written.
        if t.local.is_none()
            && let Err(why) = server.ok(s, &sp)
        {
            if p.not_writable == 0 {
                notes.push(format!("server songs skipped: {why}"));
            }
            p.not_writable += 1;
            done(&mut p);
            continue;
        }

        let query = Query { artist: &song.artist, title: &song.title, album: &song.album, seconds: song.seconds };
        let found = match lyrics::lookup(&query) {
            Ok(f) => {
                failures_in_a_row = 0;
                p.last = Some(f.clone());
                f
            }
            Err(e) => {
                p.failed += 1;
                failures_in_a_row += 1;
                done(&mut p);
                if failures_in_a_row >= max_failures {
                    notes.push(format!("stopped: {e:#}"));
                    break;
                }
                continue;
            }
        };

        let Some(text) = found.text() else {
            match found {
                Found::Instrumental => p.instrumental += 1,
                _ => p.not_found += 1,
            }
            state.record(&t.key, &found, false, now);
            done(&mut p);
            continue;
        };

        let ours = state.ours(&t.key).map(str::to_string);
        if let Some(path) = &t.local {
            let written = match lyrics::write_lyrics(path, Some(text), ours.as_deref()) {
                Ok(w) => w,
                Err(e) => {
                    notes.push(format!("{e:#}"));
                    p.failed += 1;
                    done(&mut p);
                    continue;
                }
            };
            if written {
                count_written(&mut p, &found);
            } else {
                p.kept += 1;
            }
            state.record(&t.key, &found, written, now);
        }
        // The server's copy too (a local song's, if the server has it).
        if let Some(rel) = &t.server
            && server.ok(s, &sp).is_ok()
        {
            pending.push(PendingServer { key: t.key.clone(), rel: rel.clone(), found: found.clone() });
        } else if t.local.is_none() {
            p.not_writable += 1;
        }
        if pending.len() >= SERVER_BATCH {
            server_updated += flush_server(s, &sp, &mut pending, &mut state, &mut p, &mut notes);
            let _ = state.save(&s.config_dir);
        }
        done(&mut p);
        if p.done.is_multiple_of(SERVER_BATCH) {
            let _ = state.save(&s.config_dir);
        }
    }
    server_updated += flush_server(s, &sp, &mut pending, &mut state, &mut p, &mut notes);
    state.save(&s.config_dir)?;
    if server_updated > 0
        && let Some((sub, _)) = localbeat_core::server_library::client(s)
        && let Err(e) = push::scan(&sub)
    {
        notes.push(format!("server scan: {e:#} (lyrics will show within 10 minutes)"));
    }
    p.current.clear();
    progress(&p);
    Ok((p, notes))
}

fn count_written(p: &mut Progress, found: &Found) {
    match found {
        Found::Synced(_) => p.synced += 1,
        _ => p.plain += 1,
    }
}

/// Sends the waiting server writes; returns how many the server updated.
fn flush_server(
    s: &Settings,
    sp: &ServerPrefs,
    pending: &mut Vec<PendingServer>,
    state: &mut State,
    p: &mut Progress,
    notes: &mut Vec<String>,
) -> usize {
    if pending.is_empty() {
        return 0;
    }
    let batch = std::mem::take(pending);
    let lines: Vec<String> = batch
        .iter()
        .map(|w| server_line(&w.rel, w.found.text().unwrap_or_default(), state.ours(&w.key)))
        .collect();
    match send_server_retag(s, sp, &lines) {
        Ok(res) => {
            notes.extend(res.notes);
            for w in &batch {
                // A song with a local copy was counted and recorded with it.
                let server_only = w.key.starts_with("server:");
                if res.updated_rels.contains(&w.rel) {
                    if server_only {
                        count_written(p, &w.found);
                        state.record(&w.key, &w.found, true, lyrics::now());
                    }
                } else if res.kept_rels.contains(&w.rel) && server_only {
                    p.kept += 1;
                    state.record(&w.key, &w.found, false, lyrics::now());
                } else if server_only {
                    p.not_writable += 1;
                }
            }
            res.updated
        }
        Err(e) => {
            notes.push(format!("writing lyrics on the server: {e:#}"));
            p.failed += batch.iter().filter(|w| w.key.starts_with("server:")).count();
            0
        }
    }
}

/// One `localbeat-retag` line: write `text` as the song's lyrics unless it has
/// other lyrics than ours (`lyrics_ours_md5`, [`lyrics::md5_hex`]).
fn server_line(rel: &str, text: &str, ours_md5: Option<&str>) -> String {
    json!({ "paths": [rel], "lyrics": text, "lyrics_ours_md5": ours_md5 }).to_string()
}

/// Lyrics for one song, now (Now Playing's Find lyrics): asks LRCLIB even
/// if it was asked recently, and writes as [`find_lyrics`] does. Returns
/// LRCLIB's answer (None if it couldn't be asked) and the notes.
pub fn find_for_song(s: &Settings, song: &Song) -> Result<(Option<Found>, Vec<String>)> {
    if song.codec != "FLAC" {
        bail!("lyrics are only kept in FLAC files");
    }
    let stop = AtomicBool::new(false);
    let (p, notes) = find_lyrics(s, &[song], true, &stop, &|_| {})?;
    Ok((p.last, notes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_line_shape() {
        let l: serde_json::Value = serde_json::from_str(&server_line("A/B/01. A - T.flac", "[00:01.00]x", None)).unwrap();
        assert_eq!(l["paths"][0], "A/B/01. A - T.flac");
        assert_eq!(l["lyrics"], "[00:01.00]x");
        assert!(l["lyrics_ours_md5"].is_null());
        let l: serde_json::Value = serde_json::from_str(&server_line("p.flac", "x", Some("abc"))).unwrap();
        assert_eq!(l["lyrics_ours_md5"], "abc");
    }

    #[test]
    #[ignore = "asks lrclib.net"]
    fn finds_and_writes_a_local_song() {
        use localbeat_core::flac_encode::{PcmFormat, write_flac_pcm};
        use localbeat_core::library::{Library, Origin};
        let root = std::env::temp_dir().join(format!("lb-lyrics-engine-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut s = Settings::load();
        s.flac_dir = root.join("FLAC");
        s.misc_dir = root.join("Misc");
        s.config_dir = root.join("config");
        s.cache_dir = root.join("cache");
        let dir = s.flac_dir.join("Radiohead").join("OK Computer");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("06. Radiohead - Karma Police.flac");
        let tags: Vec<(String, String)> = [("ARTIST", "Radiohead"), ("TITLE", "Karma Police"), ("ALBUM", "OK Computer"), ("TRACKNUMBER", "6")]
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let fmt = PcmFormat { channels: 1, bits: 8, rate: 8000, frames: None };
        write_flac_pcm(&file, fmt, &tags, None, 0, |put| put(&vec![0i32; 8000 * 264])).unwrap();

        let (lib, _) = Library::scan_roots(&[(&s.flac_dir, Origin::Flac)], &s, &|_, _| {}).unwrap();
        let songs: Vec<&Song> = lib.songs.iter().collect();
        assert_eq!(songs.len(), 1);
        let stop = AtomicBool::new(false);
        let (p, notes) = find_lyrics(&s, &songs, false, &stop, &|_| {}).unwrap();
        assert_eq!((p.synced, p.failed), (1, 0), "{notes:?}");
        assert!(lyrics::is_synced(&lyrics::read_lyrics(&file).unwrap().unwrap()));
        // Synced and ours: nothing more to ask.
        let (p, _) = find_lyrics(&s, &songs, false, &stop, &|_| {}).unwrap();
        assert_eq!(p.skipped, 1);
        let _ = std::fs::remove_dir_all(&root);
    }
    #[test]
    #[ignore = "asks lrclib.net"]
    fn new_files_from_a_rip_get_lyrics() {
        use localbeat_core::flac_encode::{PcmFormat, write_flac_pcm};
        let root = std::env::temp_dir().join(format!("lb-lyrics-new-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut s = Settings::load();
        s.flac_dir = root.join("FLAC");
        s.misc_dir = root.join("Misc");
        s.config_dir = root.join("config");
        s.cache_dir = root.join("cache");
        let dir = s.flac_dir.join("Radiohead").join("OK Computer");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("06. Radiohead - Karma Police.flac");
        let tags: Vec<(String, String)> = [("ARTIST", "Radiohead"), ("TITLE", "Karma Police"), ("ALBUM", "OK Computer"), ("TRACKNUMBER", "6")]
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let fmt = PcmFormat { channels: 1, bits: 8, rate: 8000, frames: None };
        write_flac_pcm(&file, fmt, &tags, None, 0, |put| put(&vec![0i32; 8000 * 264])).unwrap();
        let mtime = std::fs::metadata(&file).unwrap().modified().unwrap();
        std::fs::write(dir.join("cover.jpg"), b"not a song").unwrap();

        let files: Vec<PathBuf> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.path()).collect();
        let msg = for_new_files(&s, &files).unwrap();
        assert!(msg.contains("1 synced"), "{msg}");
        assert!(lyrics::is_synced(&lyrics::read_lyrics(&file).unwrap().unwrap()));
        assert_eq!(std::fs::metadata(&file).unwrap().modified().unwrap(), mtime);
        assert!(for_new_files(&s, &[dir.join("cover.jpg")]).is_none(), "no FLAC, nothing to say");
        let _ = std::fs::remove_dir_all(&root);
    }
}
