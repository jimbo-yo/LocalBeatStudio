//! Applying AI-enriched tags (v1 album-level and v2 song-level) to audio files:
//! locally (for offline users and local copies) and on the LocalBeat server in
//! place over SSH (`localbeat-retag` via `localbeat-writer-session`, followed
//! by `startScan`).
//!
//! Saves per-song undo backups in `<config>/ai-enrich/backups/<album_id>.json`
//! so any album can be restored to its exact previous per-file tags.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context, Result, anyhow, bail};
use localbeat_core::ai_enrich::{self, OldFileTags, PendingStore, Proposal, SongAiTags};
use localbeat_core::config::{ServerPrefs, Settings};
use localbeat_core::library::{Library, Origin, Song};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::push::{self, Rsync};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UndoRecord {
    pub album_id: String,
    pub artist: String,
    pub album: String,
    /// Local file path -> previous tags.
    #[serde(default)]
    pub local: BTreeMap<String, OldFileTags>,
    /// Per-song server-relative path -> previous tags (v2).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub server: BTreeMap<String, OldFileTags>,
    /// Legacy v1 backup format: server-relative paths sharing one `server_old`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub server_paths: Vec<String>,
    #[serde(default)]
    pub server_old: OldFileTags,
}

#[derive(Debug, Clone)]
pub struct SongTagWrite {
    pub local_path: Option<PathBuf>,
    pub server_path: Option<String>,
    pub old_tags: OldFileTags,
    pub new_tags: SongAiTags,
}

#[derive(Debug, Clone)]
pub struct AlbumTagWrite {
    pub album_id: String,
    pub artist: String,
    pub album: String,
    pub songs: Vec<SongTagWrite>,
}

#[derive(Debug, Default, Clone)]
pub struct ApplyReport {
    pub albums_applied: Vec<String>,
    pub local_updated: usize,
    pub server_updated: usize,
    pub notes: Vec<String>,
}

impl ApplyReport {
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if self.local_updated > 0 {
            parts.push(format!("{} local file(s)", self.local_updated));
        }
        if self.server_updated > 0 {
            parts.push(format!("{} server file(s)", self.server_updated));
        }
        if parts.is_empty() {
            "No files updated".into()
        } else {
            format!(
                "Updated {} across {} album(s)",
                parts.join(" and "),
                self.albums_applied.len()
            )
        }
    }
}

fn rel_to(path: &Path, root: &Path) -> Option<String> {
    let rel = path.strip_prefix(root).ok()?;
    let parts: Vec<String> = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    (!parts.is_empty() && !parts.iter().any(|p| p == ".." || p == ".")).then(|| parts.join("/"))
}

pub(crate) fn resolve_local_server_path(s: &Settings, rel: &str) -> Option<PathBuf> {
    for root in [&s.flac_dir, &s.misc_dir] {
        let mut p = root.clone();
        for seg in rel.split('/') {
            if !seg.is_empty() && seg != "." && seg != ".." {
                p.push(seg);
            }
        }
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

/// Resolves the writable local path and server-relative path for a library song.
pub fn song_targets(s: &Settings, x: &Song) -> (Option<PathBuf>, Option<String>) {
    match x.origin {
        Origin::Server => (None, x.server_path.clone()),
        Origin::Flac | Origin::Misc => {
            let local = x.path.is_file().then(|| x.path.clone());
            let root = if x.origin == Origin::Flac {
                &s.flac_dir
            } else {
                &s.misc_dir
            };
            let server = rel_to(&x.path, root);
            (local, server)
        }
    }
}

/// Captures a song's current AI-managed tags from its `Library` entry.
pub fn old_tags_from_song(x: &Song) -> OldFileTags {
    OldFileTags {
        genres: x.genres.clone(),
        moods: x.moods.clone(),
        energy: x.energy.clone(),
        tempo: x.tempo.clone(),
        vocal: x.vocal.clone(),
        familiarity: x.familiarity.clone(),
        occasions: x.occasions.clone(),
        song_year: x.song_year,
        ai_enriched: x.ai_enriched.clone(),
    }
}

/// Serializes one `localbeat-retag` JSONL request line for `paths` sharing `tags`.
/// Always emits all v2 keys (using `null` to clear optional scalar fields on undo).
pub fn retag_json_line(paths: &[String], tags: &SongAiTags) -> String {
    json!({
        "paths": paths,
        "genres": tags.genres,
        "moods": tags.moods,
        "energy": tags.energy,
        "tempo": tags.tempo,
        "vocal": tags.vocal,
        "familiarity": tags.familiarity,
        "occasions": tags.occasions,
        "song_year": tags.song_year,
        "ai_enriched": tags.ai_enriched,
    })
    .to_string()
}

/// Groups `(server_path, tags)` pairs with identical `SongAiTags` into minimal JSONL lines.
fn build_server_lines<'a>(
    items: impl IntoIterator<Item = (&'a str, &'a SongAiTags)>,
) -> Vec<String> {
    let mut grouped: Vec<(&'a SongAiTags, Vec<String>)> = Vec::new();
    for (path, tags) in items {
        if let Some((_, paths)) = grouped.iter_mut().find(|(t, _)| *t == tags) {
            if !paths.iter().any(|p| p == path) {
                paths.push(path.to_string());
            }
        } else {
            grouped.push((tags, vec![path.to_string()]));
        }
    }
    grouped
        .into_iter()
        .map(|(tags, paths)| retag_json_line(&paths, tags))
        .collect()
}

/// Applies per-song tag writes across one or more albums to both local files
/// and the music server (when an admin writer key is configured). Returns which
/// album IDs succeeded so callers can drop them from `PendingStore`.
pub fn apply_song_writes(
    s: &Settings,
    sp: &ServerPrefs,
    writes: &[AlbumTagWrite],
) -> Result<ApplyReport> {
    if writes.is_empty() {
        return Ok(ApplyReport::default());
    }

    let is_local_server = sp.is_local_loopback();
    let mut report = ApplyReport::default();
    let mut eligible: Vec<&AlbumTagWrite> = Vec::new();

    for w in writes {
        let has_local = w.songs.iter().any(|x| {
            x.local_path.is_some()
                || (is_local_server
                    && x.server_path
                        .as_deref()
                        .and_then(|rel| resolve_local_server_path(s, rel))
                        .is_some())
        });
        let has_server = !is_local_server && w.songs.iter().any(|x| x.server_path.is_some());
        if !has_local && !has_server {
            report.notes.push(format!(
                "{} — {}: no writable files found",
                w.artist, w.album
            ));
            continue;
        }
        if !has_local && has_server && !sp.enabled() {
            report.notes.push(format!(
                "{} — {}: only on the server (retagging server albums needs an admin writer key)",
                w.artist, w.album
            ));
            continue;
        }
        eligible.push(w);
    }

    let mut backups: BTreeMap<String, UndoRecord> = BTreeMap::new();
    let mut server_ok: BTreeSet<String> = BTreeSet::new();

    // Server first (like `remove.rs`): if we're away from home and an album only
    // lives on the server, fail cleanly before touching local copies.
    if sp.enabled() && !is_local_server {
        let server_items: Vec<(&AlbumTagWrite, &str, &SongTagWrite)> = eligible
            .iter()
            .flat_map(|w| {
                w.songs
                    .iter()
                    .filter_map(move |sw| sw.server_path.as_deref().map(|rel| (*w, rel, sw)))
            })
            .collect();
        if !server_items.is_empty() {
            let lines =
                build_server_lines(server_items.iter().map(|(_, rel, sw)| (*rel, &sw.new_tags)));
            let srv = send_server_retag(s, sp, &lines)?;
            report.server_updated += srv.updated;
            report.notes.extend(srv.notes);
            for (w, rel, sw) in server_items {
                if srv.updated_rels.contains(rel) {
                    server_ok.insert(w.album_id.clone());
                    let rec = backups
                        .entry(w.album_id.clone())
                        .or_insert_with(|| UndoRecord {
                            album_id: w.album_id.clone(),
                            artist: w.artist.clone(),
                            album: w.album.clone(),
                            local: BTreeMap::new(),
                            server: BTreeMap::new(),
                            server_paths: Vec::new(),
                            server_old: OldFileTags::default(),
                        });
                    rec.server.insert(rel.to_string(), sw.old_tags.clone());
                }
            }
            if srv.updated > 0 {
                if let Some((sub, _)) = localbeat_core::server_library::client(s) {
                    if let Err(e) = push::scan(&sub) {
                        report.notes.push(format!(
                            "server scan: {e:#} (changes will appear within 10 minutes)"
                        ));
                    }
                }
            }
        }
    }

    // Local files (offline users, co-located server, or local copies alongside the server).
    let mut touched_local: Vec<PathBuf> = Vec::new();
    for w in eligible {
        let mut local_ok = false;
        for sw in &w.songs {
            let resolved = sw.local_path.clone().or_else(|| {
                is_local_server
                    .then(|| sw.server_path.as_deref().and_then(|rel| resolve_local_server_path(s, rel)))
                    .flatten()
            });
            let Some(file) = resolved.as_ref() else { continue };
            match ai_enrich::write_song_tags_to_file(file, &sw.new_tags) {
                Ok(old) => {
                    report.local_updated += 1;
                    local_ok = true;
                    touched_local.push(file.clone());
                    let rec = backups
                        .entry(w.album_id.clone())
                        .or_insert_with(|| UndoRecord {
                            album_id: w.album_id.clone(),
                            artist: w.artist.clone(),
                            album: w.album.clone(),
                            local: BTreeMap::new(),
                            server: BTreeMap::new(),
                            server_paths: Vec::new(),
                            server_old: OldFileTags::default(),
                        });
                    rec.local.insert(file.to_string_lossy().into_owned(), old);
                }
                Err(e) => report.notes.push(format!("{}: {e:#}", file.display())),
            }
        }
        if local_ok || server_ok.contains(&w.album_id) {
            report.albums_applied.push(w.album_id.clone());
        }
    }

    if !touched_local.is_empty() {
        localbeat_core::library::invalidate_cache(s, &touched_local);
        if is_local_server
            && let Some((sub, _)) = localbeat_core::server_library::client(s)
            && let Err(e) = push::scan(&sub)
        {
            report.notes.push(format!(
                "local server scan: {e:#} (changes will appear within 10 minutes)"
            ));
        }
    }

    // Save undo backups (keeping the earliest backup if an album is re-enriched).
    let bdir = PendingStore::backups_dir(&s.config_dir);
    if !backups.is_empty() && std::fs::create_dir_all(&bdir).is_ok() {
        for (id, rec) in backups {
            let f = bdir.join(format!("{id}.json"));
            if !f.exists() {
                let _ = std::fs::write(&f, serde_json::to_vec_pretty(&rec).unwrap_or_default());
            }
        }
    }

    Ok(report)
}

/// Applies proposals (v2 per-song or legacy v1 album-level) to both local files
/// and the music server. Returns which album IDs succeeded so the caller can
/// drop them from `PendingStore`.
pub fn apply_proposals(
    s: &Settings,
    sp: &ServerPrefs,
    lib: &Library,
    proposals: &[Proposal],
    taxonomy_version: &str,
) -> Result<ApplyReport> {
    if proposals.is_empty() {
        return Ok(ApplyReport::default());
    }
    let by_key: BTreeMap<&str, &localbeat_core::library::Album> =
        lib.albums.iter().map(|a| (a.key.as_str(), a)).collect();
    let mut writes = Vec::new();
    let mut missing_notes = Vec::new();

    for p in proposals {
        if let Some(why) = p.subgenre_problem() {
            missing_notes.push(format!("{} — {}: not applied, {why}", p.artist, p.album));
            continue;
        }
        let Some(album) = by_key.get(p.album_key.as_str()) else {
            missing_notes.push(format!(
                "{} — {}: not in the current library",
                p.artist, p.album
            ));
            continue;
        };
        let fallback_tags = SongAiTags {
            genres: p.final_genres(),
            moods: p.moods.clone(),
            ai_enriched: Some(taxonomy_version.to_string()),
            ..Default::default()
        };
        let songs = album
            .songs
            .iter()
            .map(|&i| {
                let song = &lib.songs[i];
                let (local_path, server_path) = song_targets(s, song);
                let sid = ai_enrich::song_id(&album.key, song);
                let new_tags = p
                    .songs
                    .iter()
                    .find(|sp_item| sp_item.song_id == sid)
                    .map(|sp_item| p.effective_song_tags(sp_item, taxonomy_version))
                    .unwrap_or_else(|| fallback_tags.clone());
                SongTagWrite {
                    local_path,
                    server_path,
                    old_tags: old_tags_from_song(song),
                    new_tags,
                }
            })
            .collect();
        writes.push(AlbumTagWrite {
            album_id: p.album_id.clone(),
            artist: p.artist.clone(),
            album: p.album.clone(),
            songs,
        });
    }

    let mut report = apply_song_writes(s, sp, &writes)?;
    missing_notes.extend(report.notes);
    report.notes = missing_notes;
    Ok(report)
}

/// Restores an album's pre-AI-enrichment tags from its undo backup (supporting
/// both v2 per-song backups and legacy v1 album backups).
pub fn undo_album(s: &Settings, sp: &ServerPrefs, album_id: &str) -> Result<String> {
    let f = PendingStore::backups_dir(&s.config_dir).join(format!("{album_id}.json"));
    let bytes =
        std::fs::read(&f).with_context(|| format!("no undo backup for album {album_id}"))?;
    let rec: UndoRecord = serde_json::from_slice(&bytes).context("reading undo backup")?;
    let mut local_n = 0usize;
    let mut touched = Vec::new();
    for (path_s, old) in &rec.local {
        let p = Path::new(path_s);
        if p.is_file() {
            ai_enrich::write_song_tags_to_file(p, old)?;
            touched.push(p.to_path_buf());
            local_n += 1;
        }
    }
    if !touched.is_empty() {
        localbeat_core::library::invalidate_cache(s, &touched);
    }
    let mut server_n = 0usize;
    if sp.is_local_loopback() {
        let mut local_restored = Vec::new();
        for (rel, old) in &rec.server {
            if let Some(p) = resolve_local_server_path(s, rel) {
                ai_enrich::write_song_tags_to_file(&p, old)?;
                local_restored.push(p);
                local_n += 1;
            }
        }
        for rel in &rec.server_paths {
            if let Some(p) = resolve_local_server_path(s, rel) {
                ai_enrich::write_song_tags_to_file(&p, &rec.server_old)?;
                local_restored.push(p);
                local_n += 1;
            }
        }
        if !local_restored.is_empty() {
            localbeat_core::library::invalidate_cache(s, &local_restored);
            if let Some((sub, _)) = localbeat_core::server_library::client(s) {
                let _ = push::scan(&sub);
            }
        }
    } else if sp.enabled() {
        let lines: Vec<String> = if !rec.server.is_empty() {
            build_server_lines(rec.server.iter().map(|(rel, old)| (rel.as_str(), old)))
        } else if !rec.server_paths.is_empty() {
            vec![retag_json_line(&rec.server_paths, &rec.server_old)]
        } else {
            Vec::new()
        };
        if !lines.is_empty() {
            let srv = send_server_retag(s, sp, &lines)?;
            server_n = srv.updated;
            if server_n > 0 {
                if let Some((sub, _)) = localbeat_core::server_library::client(s) {
                    let _ = push::scan(&sub);
                }
            }
        }
    }
    let _ = std::fs::remove_file(&f);
    Ok(format!(
        "Restored {} — {} ({local_n} local, {server_n} server file(s))",
        rec.artist, rec.album
    ))
}

pub(crate) struct ServerRetagResult {
    pub(crate) updated: usize,
    pub(crate) updated_rels: BTreeSet<String>,
    /// Songs the server left alone because they already had other lyrics
    /// (`kept FLAC/<rel>`, lyrics only: ADR-0002).
    pub(crate) kept_rels: BTreeSet<String>,
    pub(crate) notes: Vec<String>,
}

pub(crate) fn send_server_retag(
    s: &Settings,
    sp: &ServerPrefs,
    json_lines: &[String],
) -> Result<ServerRetagResult> {
    push::reachable(sp).map_err(|e| {
        anyhow!("{e}. Retagging server files works from the home network only (SSH)")
    })?;
    let rs = Rsync::find()?;
    let key = rs.path(&sp.key_path());
    let home = dirs::home_dir()
        .unwrap_or_default()
        .join(".ssh")
        .join("known_hosts");
    let files = format!(
        "UserKnownHostsFile=\"{}\" \"{}\"",
        rs.path(&home),
        rs.path(&push::known_hosts(s))
    );
    let (host, port) = push::host_port(sp);
    let mut child = rs
        .ssh()
        .args(["-p", &port.to_string(), "-i", &key])
        .args([
            "-o",
            "IdentitiesOnly=yes",
            "-o",
            "BatchMode=yes",
            "-o",
            "StrictHostKeyChecking=yes",
            "-o",
            &files,
            "-o",
            "ConnectTimeout=10",
        ])
        .arg(format!("{}@{host}", sp.user))
        .arg("localbeat-retag")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("running ssh for localbeat-retag")?;
    {
        let mut stdin = child.stdin.take().context("ssh stdin")?;
        for line in json_lines {
            writeln!(stdin, "{line}").context("writing to ssh")?;
        }
    }
    let out = child.wait_with_output().context("waiting for ssh")?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let mut res = ServerRetagResult {
        updated: 0,
        updated_rels: BTreeSet::new(),
        kept_rels: BTreeSet::new(),
        notes: Vec::new(),
    };
    let mut answered = false;
    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix("updated ") {
            res.updated += 1;
            answered = true;
            // Strip leading "FLAC/" or "Miscellaneous/" to match the relative song path.
            let rel = rest.split_once('/').map(|(_, r)| r).unwrap_or(rest);
            res.updated_rels.insert(rel.to_string());
        } else if let Some(rest) = line.strip_prefix("kept ") {
            answered = true;
            let rel = rest.split_once('/').map(|(_, r)| r).unwrap_or(rest);
            res.kept_rels.insert(rel.to_string());
        } else if line.starts_with("missing ") {
            answered = true;
        } else if let Some(rest) = line.strip_prefix("refused ") {
            answered = true;
            res.notes.push(format!("server refused {rest}"));
        } else if let Some(rest) = line.strip_prefix("error ") {
            answered = true;
            res.notes.push(format!("server error: {rest}"));
        }
    }
    if !answered {
        let why = stderr
            .lines()
            .chain(stdout.lines())
            .find(|l| !l.trim().is_empty())
            .unwrap_or("")
            .trim();
        if stderr.contains("rrsync") || why.contains("rsync") {
            bail!(
                "the server doesn't support localbeat-retag yet: install the updated localbeat-server & run host/setup.sh on the Mac"
            );
        }
        if stderr.contains("Permission denied") {
            bail!("the server refused this computer's writer key");
        }
        bail!(
            "the server didn't answer ({})",
            if why.is_empty() {
                format!("ssh exit {:?}", out.status.code())
            } else {
                why.to_string()
            }
        );
    }
    Ok(res)
}

#[cfg(test)]
mod tests {
    use super::*;
    use localbeat_core::flac_encode;

    #[test]
    fn retag_json_groups_identical_songs_and_splits_distinct() {
        let a = SongAiTags {
            genres: vec!["Rock".into(), "Classic Rock".into()],
            moods: vec!["Driving".into()],
            energy: Some("High".into()),
            tempo: Some("Fast".into()),
            vocal: Some("Vocal".into()),
            familiarity: Some("Hit".into()),
            occasions: vec!["Road Trip".into()],
            song_year: None,
            ai_enriched: Some("v2".into()),
        };
        let b = SongAiTags {
            moods: vec!["Acoustic".into(), "Chill".into()],
            energy: Some("Low".into()),
            song_year: Some(1971),
            ..a.clone()
        };
        let lines = build_server_lines([
            ("A/B/01.flac", &a),
            ("A/B/02.flac", &b),
            ("A/B/03.flac", &a),
        ]);
        assert_eq!(lines.len(), 2);
        let v0: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
        let v1: serde_json::Value = serde_json::from_str(&lines[1]).unwrap();
        assert_eq!(v0["paths"], json!(["A/B/01.flac", "A/B/03.flac"]));
        assert_eq!(v0["energy"], json!("High"));
        assert!(v0["song_year"].is_null());
        assert_eq!(v1["paths"], json!(["A/B/02.flac"]));
        assert_eq!(v1["energy"], json!("Low"));
        assert_eq!(v1["song_year"], json!(1971));
    }

    #[test]
    fn apply_song_writes_and_undo_restores_per_song_local_files() {
        let dir = std::env::temp_dir().join(format!("localbeat-retag-v2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cfg = dir.join("config");
        let cache = dir.join("cache");
        let flac_dir = dir.join("FLAC").join("Artist").join("Album");
        std::fs::create_dir_all(&flac_dir).unwrap();

        let f1 = flac_dir.join("01. Fast.flac");
        let f2 = flac_dir.join("02. Slow.flac");
        let frames = vec![0u32; 4410];
        flac_encode::write_flac(
            &f1,
            &frames,
            &[
                ("TITLE".into(), "Fast".into()),
                ("GENRE".into(), "Rock".into()),
            ],
            None,
            0,
        )
        .unwrap();
        flac_encode::write_flac(
            &f2,
            &frames,
            &[
                ("TITLE".into(), "Slow".into()),
                ("GENRE".into(), "Folk".into()),
            ],
            None,
            0,
        )
        .unwrap();

        let mut s = Settings::load();
        s.config_dir = cfg;
        s.cache_dir = cache;
        s.flac_dir = dir.join("FLAC");
        let sp = ServerPrefs::default();

        let t1 = SongAiTags {
            genres: vec!["Rock".into(), "Hard Rock".into()],
            moods: vec!["Energetic".into()],
            energy: Some("High".into()),
            tempo: Some("Fast".into()),
            vocal: Some("Vocal".into()),
            familiarity: Some("Hit".into()),
            occasions: vec!["Working Out".into()],
            song_year: None,
            ai_enriched: Some("v2".into()),
        };
        let t2 = SongAiTags {
            genres: vec![
                "Folk & Country".into(),
                "Contemporary Folk".into(),
                "Christmas".into(),
            ],
            moods: vec!["Acoustic".into(), "Chill".into()],
            energy: Some("Low".into()),
            tempo: Some("Slow".into()),
            vocal: Some("Instrumental".into()),
            familiarity: Some("Deep cut".into()),
            occasions: vec!["Walking in the Woods".into(), "Dinner Party".into()],
            song_year: Some(1974),
            ai_enriched: Some("v2".into()),
        };

        let write = AlbumTagWrite {
            album_id: "deadbeef".into(),
            artist: "Artist".into(),
            album: "Album".into(),
            songs: vec![
                SongTagWrite {
                    local_path: Some(f1.clone()),
                    server_path: None,
                    old_tags: OldFileTags {
                        genres: vec!["Rock".into()],
                        ..Default::default()
                    },
                    new_tags: t1,
                },
                SongTagWrite {
                    local_path: Some(f2.clone()),
                    server_path: None,
                    old_tags: OldFileTags {
                        genres: vec!["Folk".into()],
                        ..Default::default()
                    },
                    new_tags: t2,
                },
            ],
        };

        let report = apply_song_writes(&s, &sp, &[write]).unwrap();
        assert_eq!(report.local_updated, 2);
        assert_eq!(report.albums_applied, ["deadbeef"]);

        let c1 = ai_enrich::read_custom_tags_file(&f1);
        let c2 = ai_enrich::read_custom_tags_file(&f2);
        assert_eq!(c1.energy.as_deref(), Some("High"));
        assert_eq!(c1.occasions, ["Working Out"]);
        assert_eq!(c2.energy.as_deref(), Some("Low"));
        assert_eq!(c2.vocal.as_deref(), Some("Instrumental"));
        assert_eq!(c2.song_year, Some(1974));
        assert_eq!(c2.occasions, ["Walking in the Woods", "Dinner Party"]);

        // Undo restores each song to its own original tags.
        let msg = undo_album(&s, &sp, "deadbeef").unwrap();
        assert!(msg.contains("2 local"));
        assert_eq!(
            ai_enrich::read_custom_tags_file(&f1),
            ai_enrich::SongCustomTags::default()
        );
        assert_eq!(
            ai_enrich::read_custom_tags_file(&f2),
            ai_enrich::SongCustomTags::default()
        );
        assert_eq!(
            localbeat_core::flacfile::read_tags(&f1)
                .unwrap()
                .tag("GENRE"),
            Some("Rock")
        );
        assert_eq!(
            localbeat_core::flacfile::read_tags(&f2)
                .unwrap()
                .tag("GENRE"),
            Some("Folk")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
