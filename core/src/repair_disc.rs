//! Repairing a ripped disc's missing tracks with the CUETools database, as
//! used by the rip (after a track is rejected) and `localbeat repair`.
//!
//! The disc is put together from the best source for each track: its saved
//! reads (voted; their disagreements become erasures), else the album's
//! FLAC (verified), else the rejected FLAC (one read). The CTDB entry is the
//! one whose parity lines up (exactly, or for a damaged disc by fewest
//! corrections), the repair runs at that entry's alignment, and a track is
//! only written if CUETools AND AccurateRip vouch for it (or, when
//! AccurateRip doesn't know the track, a CTDB entry confirmed 3+ times).
//! See docs/ctdb-repair.md.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};

use crate::accuraterip::{self, Verdict};
use crate::config::Settings;
use crate::ctdb_repair::{self, Doubt, RepairReport};
use crate::{ctdb, flac_encode, flacfile};

/// Where a track's audio came from.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Source {
    /// Saved reads (how many), voted.
    Reads(usize),
    /// The album's (verified) FLAC.
    Album,
    /// The rejected FLAC: one read.
    Rejected,
}

#[derive(Debug, Clone)]
pub struct TrackResult {
    pub position: usize,
    pub source: Source,
    pub ctdb_match: bool,
    pub accuraterip: Option<Verdict>,
    /// CUETools and AccurateRip vouch for it.
    pub verified: bool,
    /// Written to the album (repaired, or added where it was missing).
    pub written: Option<PathBuf>,
}

#[derive(Debug, Clone, Default)]
pub struct DiscRepair {
    /// (entry id, confirmations, npar, shift in samples).
    pub entry: Option<(u64, u32, u32, isize)>,
    pub report: RepairReport,
    pub tracks: Vec<TrackResult>,
    pub whole_disc: bool,
    /// Lines for a log / the user.
    pub log: Vec<String>,
}

impl DiscRepair {
    /// Tracks still not in the album after this (missing or unverified).
    pub fn still_missing(&self) -> Vec<usize> {
        self.tracks.iter().filter(|t| t.source != Source::Album && t.written.is_none()).map(|t| t.position).collect()
    }
}

fn read_raw(p: &Path) -> Result<Vec<u32>> {
    let b = std::fs::read(p).with_context(|| format!("reading {}", p.display()))?;
    Ok(b.as_chunks::<4>().0.iter().map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect())
}

/// FLACs of this disc (same CDTOC tag) by track number.
fn flacs_by_track(dir: &Path, cdtoc: &str) -> Result<HashMap<usize, PathBuf>> {
    let mut out = HashMap::new();
    if !dir.is_dir() {
        return Ok(out);
    }
    for e in std::fs::read_dir(dir)? {
        let p = e?.path();
        if !p.extension().is_some_and(|x| x.eq_ignore_ascii_case("flac")) {
            continue;
        }
        let f = flacfile::read_tags(&p)?;
        if f.tag("CDTOC").is_some_and(|t| t.eq_ignore_ascii_case(cdtoc)) && let Some(n) = f.track_number() {
            out.insert(n, p);
        }
    }
    Ok(out)
}

/// The CDTOC tags found in a folder's FLACs (one per disc).
pub fn cdtocs_in(dir: &Path) -> Result<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    for e in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let p = e?.path();
        if p.extension().is_some_and(|x| x.eq_ignore_ascii_case("flac"))
            && let Some(t) = flacfile::read_tags(&p)?.tag("CDTOC")
            && !out.iter().any(|o| o.eq_ignore_ascii_case(t))
        {
            out.push(t.to_string());
        }
    }
    Ok(out)
}

/// Repairs the disc `cdtoc` of `album`. `rejected` = the disc's rejected
/// folder (its FLACs, and `reads/trackNN/readK.raw`). With `write`, verified
/// tracks that differ from (or are missing in) the album are written, the
/// originals kept in `<cache>/repaired-originals/`, and the written tracks'
/// reads and rejected copies removed.
pub fn repair_disc(s: &Settings, album: &Path, cdtoc: &str, rejected: Option<&Path>, write: bool) -> Result<DiscRepair> {
    let mut out = DiscRepair::default();
    let in_album = flacs_by_track(album, cdtoc)?;
    let rejected_flacs = match rejected {
        Some(d) => flacs_by_track(d, cdtoc)?,
        None => HashMap::new(),
    };
    let reads = rejected.map(|d| d.join("reads"));
    let toc = cdtoc::Toc::from_cdtoc(cdtoc).map_err(|e| anyhow!("bad CDTOC {cdtoc:?}: {e}"))?;
    let offs: Vec<u32> = cdtoc.split('+').skip(1).map(|h| u32::from_str_radix(h, 16)).collect::<Result<_, _>>()?;
    let n = toc.audio_len();
    if offs.len() < n + 1 {
        bail!("CDTOC {cdtoc:?} doesn't list {n} tracks and the lead-out");
    }
    let lens: Vec<usize> = (0..n).map(|i| (offs[i + 1] - offs[i]) as usize * 588).collect();
    let ctdb_toc = ctdb::toc_string(&offs[..n], offs[n]);

    // Put the disc together.
    let mut words: Vec<u16> = Vec::with_capacity(lens.iter().sum::<usize>() * 2);
    let mut doubts: Vec<(usize, Doubt)> = Vec::new();
    let mut alts: HashMap<usize, Vec<u16>> = HashMap::new();
    let mut sources = Vec::new();
    let mut originals: Vec<Option<Vec<u32>>> = Vec::new();
    for (i, &len) in lens.iter().enumerate() {
        let t = i + 1;
        let start = words.len();
        let album_audio = match in_album.get(&t) {
            Some(p) => Some(flacfile::read_cd_audio(p)?.1),
            None => None,
        };
        // A track in the album was verified when ripped, unless it says
        // otherwise (a hand repair: ACCURATERIP=unverified); then its saved
        // reads are the better source.
        let album_verified = match in_album.get(&t) {
            Some(p) => !flacfile::read_tags(p)?.tag("ACCURATERIP").is_some_and(|v| v.eq_ignore_ascii_case("unverified")),
            None => false,
        };
        let reads_dir = reads.as_ref().map(|d| d.join(format!("track{t:02}"))).filter(|d| d.is_dir());
        if let (Some(dir), false) = (&reads_dir, album_verified) {
            let mut paths: Vec<PathBuf> =
                std::fs::read_dir(dir)?.filter_map(|e| e.ok().map(|e| e.path())).filter(|p| p.extension().is_some_and(|x| x == "raw")).collect();
            paths.sort();
            let rs: Vec<Vec<u32>> = paths.iter().map(|p| read_raw(p)).collect::<Result<_>>()?;
            if rs.is_empty() || rs.iter().any(|r| r.len() != len) {
                bail!("the reads in {} aren't track {t}'s length", dir.display());
            }
            // Unreadable stretches, if the read had any (readK.gaps).
            let gaps: Vec<Vec<(usize, usize)>> = paths
                .iter()
                .map(|p| {
                    std::fs::read_to_string(p.with_extension("gaps"))
                        .map(|t| {
                            t.lines()
                                .filter_map(|l| {
                                    let mut it = l.split_whitespace().map(|x| x.parse::<usize>());
                                    Some((it.next()?.ok()?, it.next()?.ok()?))
                                })
                                .collect()
                        })
                        .unwrap_or_default()
                })
                .collect();
            let (w, d, a) = ctdb_repair::vote_words_gaps(&rs, &gaps);
            words.extend_from_slice(&w);
            let n_doubt = d.len();
            for ((k, s), v) in d.into_iter().zip(a) {
                doubts.push((start + k, s));
                alts.insert(start + k, v);
            }
            out.log.push(format!("track {t}: {} saved reads, {n_doubt} doubtful words", rs.len()));
            sources.push(Source::Reads(rs.len()));
        } else if let Some(a) = &album_audio {
            if a.len() != len {
                bail!("track {t} in the album isn't the length the CDTOC says");
            }
            words.extend(a.iter().flat_map(|f| [*f as u16, (*f >> 16) as u16]));
            sources.push(Source::Album);
        } else if let Some(p) = rejected_flacs.get(&t) {
            let a = flacfile::read_cd_audio(p)?.1;
            if a.len() != len {
                bail!("the rejected track {t} isn't the length the CDTOC says");
            }
            words.extend(a.iter().flat_map(|f| [*f as u16, (*f >> 16) as u16]));
            out.log.push(format!("track {t}: only the rejected copy (one read)"));
            sources.push(Source::Rejected);
        } else {
            bail!("track {t}: not in the album, and no saved reads or rejected copy");
        }
        originals.push(album_audio);
    }

    // The entry whose parity lines up: exactly, else by fewest corrections.
    let entries = ctdb::lookup(&ctdb_toc)?;
    let with_parity: Vec<&ctdb::Entry> = entries.iter().filter(|e| e.parity_url.is_some()).collect();
    if with_parity.is_empty() {
        out.log.push(if entries.is_empty() { "this pressing isn't in the CUETools database".into() } else { "the CUETools database has no repair data for this pressing".into() });
        return Ok(out);
    }
    let mut chosen = None;
    let mut fetched = Vec::new();
    for e in &with_parity {
        let npar = e.npar as usize;
        let theirs = ctdb::fetch_parity(e)?;
        let base = ctdb::column_syndromes(&words, npar);
        if let Some(k) = ctdb::find_shift(&words, &base, &theirs, npar) {
            chosen = Some(((*e).clone(), theirs, k, false));
            break;
        }
        fetched.push(((*e).clone(), theirs, base));
    }
    if chosen.is_none() {
        for (e, theirs, base) in fetched {
            if let Some(k) = ctdb_repair::find_shift_damaged(&words, &base, &theirs, e.npar as usize) {
                chosen = Some((e, theirs, k, true));
                break;
            }
        }
    }
    let Some((entry, theirs, k, damaged)) = chosen else {
        out.log.push("no CUETools entry's repair data lines up with this disc".into());
        return Ok(out);
    };
    let npar = entry.npar as usize;
    out.entry = Some((entry.id, entry.confidence, entry.npar, k / 2));
    out.log.push(format!(
        "CUETools entry {} (confirmed by {}, parity {npar}) lines up at {} samples{}",
        entry.id,
        entry.confidence,
        k / 2,
        if damaged { " (found by fewest corrections)" } else { "" }
    ));

    // Repair at the entry's alignment (their word p = our word p + k).
    let len = words.len() as isize;
    let mut shifted: Vec<u16> = (0..len).map(|p| words[(p + k).clamp(0, len - 1) as usize]).collect();
    let mut sdoubts: Vec<(usize, Doubt)> =
        doubts.iter().filter_map(|&(w, d)| usize::try_from(w as isize - k).ok().filter(|&x| (x as isize) < len).map(|x| (x, d))).collect();
    sdoubts.sort();
    let salts: HashMap<usize, Vec<u16>> =
        alts.iter().filter_map(|(&w, v)| usize::try_from(w as isize - k).ok().filter(|&x| (x as isize) < len).map(|x| (x, v.clone()))).collect();
    let before = shifted.clone();
    out.report = ctdb_repair::repair_full(&mut shifted, &sdoubts, &salts, &theirs, npar, 1);
    for (p, (a, b)) in shifted.iter().zip(&before).enumerate() {
        if a != b {
            let w = p as isize + k;
            if (0..len).contains(&w) {
                words[w as usize] = *a;
            }
        }
    }
    out.log.push(format!(
        "repair: {} damaged columns, {} fixed, {} beyond reach; {} words corrected",
        out.report.bad_columns, out.report.fixed_columns, out.report.failed_columns, out.report.fixed_words
    ));

    // Check each track: CUETools at its alignment, AccurateRip at ours.
    let split = |w: &[u16]| -> Vec<Vec<u32>> {
        let frames: Vec<u32> = w.as_chunks::<2>().0.iter().map(|x| x[0] as u32 | (x[1] as u32) << 16).collect();
        let mut v = Vec::new();
        let mut pos = 0;
        for l in &lens {
            v.push(frames[pos..pos + l].to_vec());
            pos += l;
        }
        v
    };
    let ours = split(&words);
    let theirs_tracks = split(&shifted);
    let refs: Vec<&[u32]> = theirs_tracks.iter().map(Vec::as_slice).collect();
    let crcs = ctdb::track_crcs(&refs);
    out.whole_disc = ctdb::disc_crc(&refs) == entry.crc32;
    let ar = accuraterip::fetch(&toc).unwrap_or(None);
    for i in 0..n {
        let ctdb_match = entry.track_crcs.get(i) == Some(&crcs[i]);
        let v = ar.as_ref().map(|db| db.verdict(i + 1, accuraterip::checksums(&ours[i], i == 0, i + 1 == n)));
        let verified = ctdb_match
            && match v {
                Some(Verdict::Match { .. }) => true,
                Some(Verdict::NoMatch) => false,
                _ => entry.confidence >= 3,
            };
        out.tracks.push(TrackResult { position: i + 1, source: sources[i], ctdb_match, accuraterip: v, verified, written: None });
    }

    if write {
        let note = format!(
            "CUETools DB entry {}, confirmed by {} (LocalBeat Studio, {})",
            entry.id,
            entry.confidence,
            chrono::Local::now().format("%Y-%m-%d")
        );
        let backup = s.cache_dir.join("repaired-originals").join(album.file_name().unwrap_or_default());
        for i in 0..n {
            let t = i + 1;
            if !out.tracks[i].verified || originals[i].as_deref() == Some(ours[i].as_slice()) {
                continue;
            }
            let (dest, tag_source) = match (in_album.get(&t), rejected_flacs.get(&t)) {
                (Some(p), _) => (p.clone(), p.clone()),
                (None, Some(r)) => (album.join(r.file_name().context("file name")?), r.clone()),
                (None, None) => continue,
            };
            std::fs::create_dir_all(&backup)?;
            write_track(&dest, &tag_source, &ours[i], &note, &backup, s.compression)?;
            out.log.push(format!("track {t}: repaired and written"));
            out.tracks[i].written = Some(dest);
            // Its reads and rejected copy did their job.
            if let Some(d) = reads.as_ref().map(|d| d.join(format!("track{t:02}"))) {
                let _ = std::fs::remove_dir_all(d);
            }
            if let Some(r) = rejected_flacs.get(&t) {
                let _ = std::fs::remove_file(r);
            }
        }
    }
    // Changed here: off to the server again (also when repaired from the
    // Repairs page or `localbeat repair`, long after the rip).
    if out.tracks.iter().any(|t| t.written.is_some())
        && crate::config::Prefs::load(s).server.enabled()
        && let Ok(name) = crate::outbox::album_name(s, album)
        && let Err(e) = crate::outbox::Outbox::update(s, |o| o.add(&name))
    {
        out.log.push(format!("couldn't queue {name} for the server: {e:#}"));
    }
    Ok(out)
}

/// Writes `frames` to `dest` with `tag_source`'s tags (minus `drop_keys`,
/// plus `extra_tags`) and front cover. The new file is decoded and compared
/// before an existing `dest` is moved to `backup`.
fn write_track_with_tags(
    dest: &Path,
    tag_source: &Path,
    frames: &[u32],
    drop_keys: &[&str],
    extra_tags: &[(&str, &str)],
    backup: &Path,
    compression: u32,
) -> Result<()> {
    let mut tags = flacfile::read_tags(tag_source)?.tags;
    tags.retain(|(k, _)| !drop_keys.iter().any(|d| k.eq_ignore_ascii_case(d)));
    for &(k, v) in extra_tags {
        tags.push((k.into(), v.into()));
    }
    let cover = flacfile::read_pictures(tag_source)?.into_iter().find(|p| p.kind == 3).map(|p| {
        let (w, h) = imagesize::blob_size(&p.data).map(|s| (s.width as u32, s.height as u32)).unwrap_or((0, 0));
        flac_encode::Picture { mime: p.mime, data: p.data, width: w, height: h }
    });
    let name = dest.file_name().context("file name")?.to_string_lossy().into_owned();
    let tmp = dest.with_file_name(format!("{name}.part"));
    flac_encode::write_flac(&tmp, frames, &tags, cover.as_ref(), compression)?;
    let (_, back) = flacfile::read_cd_audio(&tmp)?;
    if back != frames {
        let _ = std::fs::remove_file(&tmp);
        bail!("{name}: the written file doesn't decode to the repaired audio; nothing replaced");
    }
    if dest.exists() {
        let mut keep = backup.join(&name);
        let mut k = 1;
        while keep.exists() {
            k += 1;
            keep = backup.join(format!("{name}.{k}"));
        }
        std::fs::rename(dest, &keep)
            .or_else(|_| std::fs::copy(dest, &keep).map(|_| ()).and_then(|_| std::fs::remove_file(dest)))
            .with_context(|| format!("moving the original to {}", keep.display()))?;
    }
    flac_encode::put_in_place(&tmp, dest).with_context(|| format!("putting {name} in place"))
}

/// Writes `frames` to `dest` with `tag_source`'s tags (minus ACCURATERIP,
/// plus a CTDBREPAIR note) and front cover.
fn write_track(dest: &Path, tag_source: &Path, frames: &[u32], note: &str, backup: &Path, compression: u32) -> Result<()> {
    write_track_with_tags(
        dest,
        tag_source,
        frames,
        &["ACCURATERIP", "CTDBREPAIR", "LOCALBEAT_UNVERIFIED"],
        &[("CTDBREPAIR", note)],
        backup,
        compression,
    )
}

// ---------------------------------------------------------------- records

/// What the last repair of a disc did, kept as `repair.json` in the disc's
/// rejected folder (the Repairs page shows it).
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct RepairRecord {
    /// "2026-11-12 15:04"
    pub when: String,
    /// "CUETools entry 11287614 (confirmed by 1)", or why there was no repair.
    pub entry: String,
    pub damaged_columns: usize,
    pub fixed_columns: usize,
    /// (track, outcome in words), for the tracks that weren't already in the album.
    pub tracks: Vec<(usize, String)>,
    pub repaired: Vec<usize>,
    pub missing: Vec<usize>,
}

fn verdict_words(v: Option<Verdict>) -> String {
    match v {
        Some(Verdict::Match { confidence, .. }) => format!("AccurateRip {confidence}"),
        Some(Verdict::NoMatch) => "AccurateRip: no match".into(),
        _ => "not in AccurateRip".into(),
    }
}

impl DiscRepair {
    /// The plain-words record of this repair.
    pub fn record(&self) -> RepairRecord {
        let mut r = RepairRecord {
            when: chrono::Local::now().format("%Y-%m-%d %H:%M").to_string(),
            entry: match self.entry {
                Some((id, conf, npar, shift)) => format!("CUETools entry {id} (confirmed by {conf}, parity {npar}, {shift:+} samples)"),
                None => self.log.last().cloned().unwrap_or_else(|| "no CUETools repair data".into()),
            },
            damaged_columns: self.report.bad_columns,
            fixed_columns: self.report.fixed_columns,
            ..Default::default()
        };
        for t in self.tracks.iter().filter(|t| t.source != Source::Album) {
            let reads = match t.source {
                Source::Reads(n) => format!("{n} reads"),
                _ => "one read".into(),
            };
            let words = if t.written.is_some() {
                format!("repaired and verified ({}; from {reads})", verdict_words(t.accuraterip))
            } else if t.verified {
                format!("verified but not written (from {reads})")
            } else {
                format!("still missing (CUETools: {}, {}; from {reads})", if t.ctdb_match { "matches" } else { "no match" }, verdict_words(t.accuraterip))
            };
            r.tracks.push((t.position, words));
        }
        r.repaired = self.tracks.iter().filter(|t| t.written.is_some()).map(|t| t.position).collect();
        r.missing = self.still_missing();
        r
    }

    /// One line: "1 of 7 repaired; still missing: 5, 7, 8".
    pub fn summary(&self) -> String {
        let rec = self.record();
        let n = rec.repaired.len() + rec.missing.len();
        let list = |v: &[usize]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>().join(", ");
        match (rec.repaired.is_empty(), rec.missing.is_empty()) {
            (_, true) => format!("all {n} repaired"),
            (true, false) => format!("none of {n} could be repaired; still missing: {}", list(&rec.missing)),
            (false, false) => format!("{} of {n} repaired ({}); still missing: {}", rec.repaired.len(), list(&rec.repaired), list(&rec.missing)),
        }
    }
}

/// Saves the record next to the reads and adds a section to the album's
/// rip log (`<Album>[ CDn].log`).
pub fn save_record(r: &DiscRepair, album: &Path, rejected: &Path, disc_suffix: &str) -> Result<()> {
    let rec = r.record();
    std::fs::create_dir_all(rejected)?;
    std::fs::write(rejected.join("repair.json"), serde_json::to_vec_pretty(&rec)?)?;
    if album.is_dir() {
        use std::io::Write;
        let name = album.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(album.join(format!("{name}{disc_suffix}.log")))?;
        writeln!(f, "== CUETools repair, {} ==", rec.when)?;
        writeln!(f, "{}", rec.entry)?;
        if rec.damaged_columns > 0 {
            writeln!(f, "Damaged columns: {}, fixed {}", rec.damaged_columns, rec.fixed_columns)?;
        }
        for (t, words) in &rec.tracks {
            writeln!(f, "Track {t:>2}: {words}")?;
        }
        writeln!(f, "Result: {}\n", r.summary())?;
    }
    Ok(())
}

/// Result of checking a rejected track's audio for audible dropouts or silence.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AudioQuality {
    /// True when the track has audible signal and no mid-track skipped-sector
    /// silence dropouts (>= 1 CD sector of exact zeros).
    pub audibly_clean: bool,
    /// Number of mid-track all-zero dropout runs (>= 588 frames).
    pub zero_gaps: usize,
    /// Total duration of mid-track all-zero dropouts, in milliseconds.
    pub zero_gap_ms: u64,
    /// Longest single mid-track all-zero dropout, in milliseconds.
    pub max_zero_gap_ms: u64,
    /// True if the track has virtually no audible signal (unreadable/silent).
    pub silent: bool,
}

impl AudioQuality {
    /// Short human-readable summary for the Repairs page.
    pub fn summary(&self) -> String {
        if self.silent {
            "unreadable (silent)".into()
        } else if self.zero_gaps > 0 {
            let secs = self.zero_gap_ms as f64 / 1000.0;
            let noun = if self.zero_gaps == 1 { "dropout" } else { "dropouts" };
            format!("{secs:.1} s missing ({} {noun})", self.zero_gaps)
        } else {
            "audibly clean".into()
        }
    }
}

/// Checks stereo 16-bit CD audio frames (`l | (r << 16)`) for audible signal
/// and mid-track skipped-sector zero dropouts (>= 588 frames = 13.3 ms).
pub fn check_audio_quality(frames: &[u32]) -> AudioQuality {
    const SECTOR_FRAMES: usize = 588;
    const MARGIN_FRAMES: usize = 3 * 44_100;
    if frames.is_empty() {
        return AudioQuality { audibly_clean: false, zero_gaps: 0, zero_gap_ms: 0, max_zero_gap_ms: 0, silent: true };
    }
    let mut abs_sum: u64 = 0;
    for &f in frames {
        let l = (f as i16).unsigned_abs() as u64;
        let r = ((f >> 16) as i16).unsigned_abs() as u64;
        abs_sum += l + r;
    }
    let mean_abs = abs_sum as f64 / (frames.len() as f64 * 2.0);
    let silent = mean_abs < 20.0;

    let margin = (frames.len() / 4).min(MARGIN_FRAMES);
    let mid = &frames[margin..frames.len() - margin];
    let mut zero_gaps = 0usize;
    let mut zero_gap_frames = 0usize;
    let mut max_zero_gap_frames = 0usize;
    let mut run = 0usize;
    for &f in mid {
        if f == 0 {
            run += 1;
        } else {
            if run >= SECTOR_FRAMES {
                zero_gaps += 1;
                zero_gap_frames += run;
                max_zero_gap_frames = max_zero_gap_frames.max(run);
            }
            run = 0;
        }
    }
    if run >= SECTOR_FRAMES {
        zero_gaps += 1;
        zero_gap_frames += run;
        max_zero_gap_frames = max_zero_gap_frames.max(run);
    }
    let to_ms = |n: usize| (n as u64 * 1000) / 44_100;
    AudioQuality {
        audibly_clean: !silent && zero_gaps == 0,
        zero_gaps,
        zero_gap_ms: to_ms(zero_gap_frames),
        max_zero_gap_ms: to_ms(max_zero_gap_frames),
        silent,
    }
}

/// Streams a CD-audio FLAC file directly (without buffering the whole track in
/// memory) and checks it for silence and mid-track zero dropouts.
pub fn check_flac_quality(path: &Path) -> Result<AudioQuality> {
    const SECTOR_FRAMES: usize = 588;
    const MARGIN_FRAMES: usize = 3 * 44_100;
    let mut reader = claxon::FlacReader::open(path).with_context(|| format!("opening {}", path.display()))?;
    let info = reader.streaminfo();
    if info.channels != 2 || info.bits_per_sample != 16 || info.sample_rate != 44_100 {
        bail!("{}: not CD audio", path.display());
    }
    let total = info.samples.unwrap_or(0) as usize;
    if total == 0 {
        return Ok(AudioQuality { audibly_clean: false, zero_gaps: 0, zero_gap_ms: 0, max_zero_gap_ms: 0, silent: true });
    }
    let margin = (total / 4).min(MARGIN_FRAMES);
    let mid_end = total.saturating_sub(margin);

    let mut abs_sum: u64 = 0;
    let mut zero_gaps = 0usize;
    let mut zero_gap_frames = 0usize;
    let mut max_zero_gap_frames = 0usize;
    let mut run = 0usize;
    let mut pos = 0usize;

    let mut blocks = reader.blocks();
    let mut buf = Vec::new();
    while let Some(block) = blocks.read_next_or_eof(buf).with_context(|| format!("decoding {}", path.display()))? {
        let dur = block.duration() as usize;
        let ch0 = block.channel(0);
        let ch1 = block.channel(1);
        for i in 0..dur {
            let l = ch0[i] as i16;
            let r = ch1[i] as i16;
            abs_sum += l.unsigned_abs() as u64 + r.unsigned_abs() as u64;
            if pos >= margin && pos < mid_end {
                if l == 0 && r == 0 {
                    run += 1;
                } else {
                    if run >= SECTOR_FRAMES {
                        zero_gaps += 1;
                        zero_gap_frames += run;
                        max_zero_gap_frames = max_zero_gap_frames.max(run);
                    }
                    run = 0;
                }
            }
            pos += 1;
        }
        buf = block.into_buffer();
    }
    if run >= SECTOR_FRAMES {
        zero_gaps += 1;
        zero_gap_frames += run;
        max_zero_gap_frames = max_zero_gap_frames.max(run);
    }
    let mean_abs = abs_sum as f64 / (pos.max(1) as f64 * 2.0);
    let silent = mean_abs < 20.0;
    let to_ms = |n: usize| (n as u64 * 1000) / 44_100;
    Ok(AudioQuality {
        audibly_clean: !silent && zero_gaps == 0,
        zero_gaps,
        zero_gap_ms: to_ms(zero_gap_frames),
        max_zero_gap_ms: to_ms(max_zero_gap_frames),
        silent,
    })
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct CachedQuality {
    size: u64,
    mtime: i64,
    quality: AudioQuality,
}

fn file_sig(p: &Path) -> Option<(u64, i64)> {
    let md = std::fs::metadata(p).ok()?;
    let mtime = md.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs() as i64;
    Some((md.len(), mtime))
}

fn load_quality_cache(dir: &Path) -> HashMap<String, CachedQuality> {
    std::fs::read(dir.join("quality.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn save_quality_cache(dir: &Path, cache: &HashMap<String, CachedQuality>) {
    if let Ok(bytes) = serde_json::to_vec_pretty(cache) {
        let _ = std::fs::write(dir.join("quality.json"), bytes);
    }
}

/// Computes (and caches in `<rejected>/quality.json`) the audio-quality check
/// for every missing track of `d` that has a rejected FLAC.
pub fn check_disc_quality(d: &DamagedDisc) -> std::collections::BTreeMap<usize, AudioQuality> {
    let mut cache = load_quality_cache(&d.rejected);
    let mut dirty = false;
    let mut flac_by_track: HashMap<usize, PathBuf> = HashMap::new();
    if let Ok(rd) = std::fs::read_dir(&d.rejected) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().is_some_and(|x| x.eq_ignore_ascii_case("flac"))
                && let Some(n) = flacfile::read_tags(&p).ok().and_then(|t| t.track_number())
            {
                flac_by_track.insert(n, p);
            }
        }
    }
    let mut out = std::collections::BTreeMap::new();
    for &(t, _) in &d.missing {
        let Some(p) = flac_by_track.get(&t) else { continue };
        let Some(name) = p.file_name().map(|n| n.to_string_lossy().into_owned()) else { continue };
        let sig = file_sig(p);
        if let (Some((size, mtime)), Some(c)) = (sig, cache.get(&name))
            && c.size == size
            && c.mtime == mtime
        {
            out.insert(t, c.quality.clone());
            continue;
        }
        if let Ok(q) = check_flac_quality(p) {
            if let Some((size, mtime)) = sig {
                cache.insert(name, CachedQuality { size, mtime, quality: q.clone() });
                dirty = true;
            }
            out.insert(t, q);
        }
    }
    if dirty {
        save_quality_cache(&d.rejected, &cache);
    }
    out
}

/// A disc with leftovers in the rejected folder: tracks still missing (or,
/// once all are in the album, leftovers to clear).
#[derive(Debug, Clone)]
pub struct DamagedDisc {
    /// `<cache>/rejected/<Artist - Album[ CDn]>`
    pub rejected: PathBuf,
    pub album: PathBuf,
    pub artist: String,
    pub title: String,
    pub cdtoc: Option<String>,
    pub disc_suffix: String,
    /// Tracks not in the album yet, with how many reads are saved for each.
    pub missing: Vec<(usize, usize)>,
    /// Audio-quality check for each missing track whose rejected FLAC was readable.
    pub quality: std::collections::BTreeMap<usize, AudioQuality>,
    /// Tracks already in the album that are tagged `ACCURATERIP=unverified`.
    pub unverified_in_album: Vec<usize>,
    pub last: Option<RepairRecord>,
}

impl DamagedDisc {
    /// Missing tracks whose rejected audio has no detected dropouts or silence.
    pub fn clean_missing(&self) -> Vec<usize> {
        self.missing
            .iter()
            .filter_map(|&(t, _)| self.quality.get(&t).filter(|q| q.audibly_clean).map(|_| t))
            .collect()
    }
}

/// Every disc in `<cache>/rejected`, from its rejected FLACs' tags.
pub fn damaged_discs(s: &Settings) -> Vec<DamagedDisc> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(s.rejected_dir()) else { return out };
    for e in rd.flatten() {
        let dir = e.path();
        if !dir.is_dir() {
            continue;
        }
        let flacs: Vec<PathBuf> = std::fs::read_dir(&dir)
            .map(|r| r.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("flac"))).collect())
            .unwrap_or_default();
        let tags = flacs.iter().find_map(|p| flacfile::read_tags(p).ok());
        let get = |k: &str| tags.as_ref().and_then(|t| t.tag(k)).unwrap_or("").to_string();
        let artist = get("ALBUMARTIST");
        let artist = if artist.is_empty() { get("ARTIST") } else { artist };
        let title = get("ALBUM");
        let cdtoc = tags.as_ref().and_then(|t| t.tag("CDTOC")).map(str::to_string);
        let disc_total: usize = get("DISCTOTAL").parse().unwrap_or(1);
        let disc_suffix = if disc_total > 1 { format!(" CD{}", get("DISCNUMBER").split('/').next().unwrap_or("1")) } else { String::new() };
        let album = s.flac_dir.join(crate::naming::safe_component(&artist)).join(crate::naming::safe_component(&title));
        // Tracks with a rejected copy or saved reads, minus those in the album now.
        let in_album = cdtoc.as_deref().map(|c| flacs_by_track(&album, c).unwrap_or_default()).unwrap_or_default();
        let mut unverified_in_album: Vec<usize> = in_album
            .iter()
            .filter_map(|(&n, p)| {
                let is_unv = flacfile::read_tags(p).ok()?.tag("ACCURATERIP").is_some_and(|v| v.eq_ignore_ascii_case("unverified"));
                is_unv.then_some(n)
            })
            .collect();
        unverified_in_album.sort_unstable();
        let mut tracks: std::collections::BTreeMap<usize, usize> = std::collections::BTreeMap::new();
        let mut flac_by_track: HashMap<usize, PathBuf> = HashMap::new();
        for p in &flacs {
            if let Some(n) = flacfile::read_tags(p).ok().and_then(|t| t.track_number()) {
                tracks.entry(n).or_insert(0);
                flac_by_track.insert(n, p.clone());
            }
        }
        if let Ok(rd) = std::fs::read_dir(dir.join("reads")) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if let Some(n) = name.strip_prefix("track").and_then(|x| x.parse::<usize>().ok()) {
                    let count = std::fs::read_dir(e.path()).map(|r| r.flatten().filter(|f| f.path().extension().is_some_and(|x| x == "raw")).count()).unwrap_or(0);
                    tracks.insert(n, count);
                }
            }
        }
        let missing: Vec<(usize, usize)> = tracks.into_iter().filter(|(n, _)| !in_album.contains_key(n)).collect();
        // Fast path: only read already-cached quality results here so the
        // Repairs page opens immediately; uncached tracks are checked in the
        // background via `check_disc_quality`.
        let qcache = load_quality_cache(&dir);
        let mut quality = std::collections::BTreeMap::new();
        for &(t, _) in &missing {
            if let Some(p) = flac_by_track.get(&t)
                && let Some(name) = p.file_name().map(|n| n.to_string_lossy().into_owned())
                && let (Some((size, mtime)), Some(c)) = (file_sig(p), qcache.get(&name))
                && c.size == size
                && c.mtime == mtime
            {
                quality.insert(t, c.quality.clone());
            }
        }
        let last = std::fs::read(dir.join("repair.json")).ok().and_then(|b| serde_json::from_slice(&b).ok());
        out.push(DamagedDisc { rejected: dir, album, artist, title, cdtoc, disc_suffix, missing, quality, unverified_in_album, last });
    }
    out.sort_by(|a, b| (a.missing.is_empty(), &a.artist, &a.title).cmp(&(b.missing.is_empty(), &b.artist, &b.title)));
    out
}

/// Writes audibly-clean missing tracks of `d` into `d.album` tagged with
/// `ACCURATERIP=unverified` and `LOCALBEAT_UNVERIFIED=<details>`.
/// Uses multi-read bit voting (`ctdb_repair::vote_words_gaps`) when saved reads
/// exist, falling back to the rejected FLAC otherwise. Saved reads are kept in
/// `d.rejected` so a future re-rip or CUETools repair can still upgrade them.
pub fn keep_unverified(s: &Settings, d: &DamagedDisc, tracks: &[usize]) -> Result<Vec<usize>> {
    if tracks.is_empty() {
        return Ok(Vec::new());
    }
    let mut rej_by_track: HashMap<usize, PathBuf> = HashMap::new();
    for e in std::fs::read_dir(&d.rejected).with_context(|| format!("reading {}", d.rejected.display()))? {
        let p = e?.path();
        if p.extension().is_some_and(|x| x.eq_ignore_ascii_case("flac"))
            && let Some(n) = flacfile::read_tags(&p).ok().and_then(|t| t.track_number())
        {
            rej_by_track.insert(n, p);
        }
    }
    std::fs::create_dir_all(&d.album).with_context(|| format!("creating {}", d.album.display()))?;
    let backup = s.cache_dir.join("repaired-originals").join(d.album.file_name().unwrap_or_default());
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let reads_root = d.rejected.join("reads");

    let mut written = Vec::new();
    let mut log_entries: Vec<(usize, String)> = Vec::new();
    for &t in tracks {
        let Some(rej_flac) = rej_by_track.get(&t) else {
            continue;
        };
        let (_, rej_frames) = flacfile::read_cd_audio(rej_flac)?;
        let len = rej_frames.len();

        // Prefer bit-voted multi-read audio when saved reads exist and match length.
        let reads_dir = reads_root.join(format!("track{t:02}"));
        let (frames, note) = if reads_dir.is_dir() {
            let mut paths: Vec<PathBuf> = std::fs::read_dir(&reads_dir)?
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.extension().is_some_and(|x| x == "raw"))
                .collect();
            paths.sort();
            let rs: Vec<Vec<u32>> = paths.iter().map(|p| read_raw(p)).collect::<Result<_>>()?;
            if !rs.is_empty() && rs.iter().all(|r| r.len() == len) {
                let gaps: Vec<Vec<(usize, usize)>> = paths
                    .iter()
                    .map(|p| {
                        std::fs::read_to_string(p.with_extension("gaps"))
                            .map(|txt| {
                                txt.lines()
                                    .filter_map(|l| {
                                        let mut it = l.split_whitespace().map(|x| x.parse::<usize>());
                                        Some((it.next()?.ok()?, it.next()?.ok()?))
                                    })
                                    .collect()
                            })
                            .unwrap_or_default()
                    })
                    .collect();
                let (w, _doubts, _alts) = ctdb_repair::vote_words_gaps(&rs, &gaps);
                let voted: Vec<u32> = w.as_chunks::<2>().0.iter().map(|x| x[0] as u32 | (x[1] as u32) << 16).collect();
                (voted, format!("voted from {} reads, audibly clean ({today})", rs.len()))
            } else {
                (rej_frames, format!("kept unverified from rejected copy ({today})"))
            }
        } else {
            (rej_frames, format!("kept unverified from rejected copy ({today})"))
        };

        let q = check_audio_quality(&frames);
        if !q.audibly_clean {
            continue;
        }
        let dest = d.album.join(rej_flac.file_name().context("file name")?);
        std::fs::create_dir_all(&backup)?;
        write_track_with_tags(
            &dest,
            rej_flac,
            &frames,
            &["ACCURATERIP", "CTDBREPAIR", "LOCALBEAT_UNVERIFIED"],
            &[("ACCURATERIP", "unverified"), ("LOCALBEAT_UNVERIFIED", &note)],
            &backup,
            s.compression,
        )?;
        written.push(t);
        log_entries.push((t, note));
    }

    if !written.is_empty() {
        use std::io::Write;
        let name = d.album.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(d.album.join(format!("{name}{}.log", d.disc_suffix))) {
            let _ = writeln!(f, "== Kept unverified, {} ==", chrono::Local::now().format("%Y-%m-%d %H:%M"));
            for (t, note) in &log_entries {
                let _ = writeln!(f, "Track {t:>2}: {note}");
            }
            let _ = writeln!(f);
        }
        if crate::config::Prefs::load(s).server.enabled()
            && let Ok(name) = crate::outbox::album_name(s, &d.album)
        {
            let _ = crate::outbox::Outbox::update(s, |o| o.add(&name));
        }
    }
    Ok(written)
}

/// Removes a disc's rejected folder (leftovers of tracks now in the album).
pub fn clear_leftovers(d: &DamagedDisc) -> Result<()> {
    if !d.missing.is_empty() {
        bail!("tracks are still missing: keep their reads");
    }
    std::fs::remove_dir_all(&d.rejected).with_context(|| format!("removing {}", d.rejected.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(frames: usize) -> Vec<u32> {
        (0..frames)
            .map(|i| {
                let s = ((i as f64 * 0.05).sin() * 8000.0) as i16;
                (s as u16 as u32) | ((s as u16 as u32) << 16)
            })
            .collect()
    }

    #[test]
    fn audio_quality_clean_with_lead_in_and_out_silence() {
        let mut f = vec![0u32; 44_100]; // 1s lead-in silence
        f.extend(tone(44_100 * 10));
        f.extend(vec![0u32; 44_100]); // 1s lead-out silence
        let q = check_audio_quality(&f);
        assert!(q.audibly_clean);
        assert!(!q.silent);
        assert_eq!(q.zero_gaps, 0);
    }

    #[test]
    fn audio_quality_detects_mid_track_sector_dropout() {
        let mut f = tone(44_100 * 10);
        // 2-sector dropout (1176 frames ≈ 26 ms) in the middle.
        for x in &mut f[44_100 * 5..44_100 * 5 + 1176] {
            *x = 0;
        }
        let q = check_audio_quality(&f);
        assert!(!q.audibly_clean);
        assert!(!q.silent);
        assert_eq!(q.zero_gaps, 1);
        assert_eq!(q.max_zero_gap_ms, 26);
    }

    #[test]
    fn audio_quality_detects_silent_track() {
        let f = vec![0u32; 44_100 * 5];
        let q = check_audio_quality(&f);
        assert!(!q.audibly_clean);
        assert!(q.silent);
    }

    #[test]
    fn keep_unverified_votes_reads_and_tags_unverified() {
        let root = std::env::temp_dir().join(format!("localbeat-test-keep-unverified-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let s = Settings {
            flac_dir: root.join("FLAC"),
            misc_dir: root.join("Misc"),
            cache_dir: root.join("cache"),
            config_dir: root.join("config"),
            compression: 0,
            ..Settings::load()
        };
        let rej = s.rejected_dir().join("Artist - Album");
        let album = s.flac_dir.join("Artist").join("Album");
        std::fs::create_dir_all(rej.join("reads").join("track01")).unwrap();
        let frames = tone(44_100 * 6);
        let rej_flac = rej.join("01. Artist - Song.flac");
        let tags = vec![
            ("ARTIST".into(), "Artist".into()),
            ("ALBUMARTIST".into(), "Artist".into()),
            ("ALBUM".into(), "Album".into()),
            ("TITLE".into(), "Song".into()),
            ("TRACKNUMBER".into(), "1".into()),
        ];
        flac_encode::write_flac(&rej_flac, &frames, &tags, None, 0).unwrap();

        // Write 3 reads: 2 clean, 1 with a corrupted sample; voter should pick the clean ones.
        let write_raw = |p: PathBuf, data: &[u32]| {
            let bytes: Vec<u8> = data.iter().flat_map(|f| f.to_le_bytes()).collect();
            std::fs::write(p, bytes).unwrap();
        };
        write_raw(rej.join("reads/track01/read1.raw"), &frames);
        write_raw(rej.join("reads/track01/read2.raw"), &frames);
        let mut bad = frames.clone();
        bad[1000] ^= 0xFFFF_FFFF;
        write_raw(rej.join("reads/track01/read3.raw"), &bad);

        let disc = DamagedDisc {
            rejected: rej.clone(),
            album: album.clone(),
            artist: "Artist".into(),
            title: "Album".into(),
            cdtoc: None,
            disc_suffix: String::new(),
            missing: vec![(1, 3)],
            quality: [(1, check_audio_quality(&frames))].into_iter().collect(),
            unverified_in_album: Vec::new(),
            last: None,
        };
        let written = keep_unverified(&s, &disc, &[1]).unwrap();
        assert_eq!(written, vec![1]);

        let dest = album.join("01. Artist - Song.flac");
        assert!(dest.is_file());
        let ftags = flacfile::read_tags(&dest).unwrap();
        assert_eq!(ftags.tag("ACCURATERIP"), Some("unverified"));
        assert!(ftags.tag("LOCALBEAT_UNVERIFIED").is_some_and(|v| v.contains("voted from 3 reads")));
        let (_, decoded) = flacfile::read_cd_audio(&dest).unwrap();
        assert_eq!(decoded, frames);
        // Saved reads are preserved so a later re-rip or CTDB repair can still upgrade it.
        assert!(rej.join("reads/track01/read1.raw").is_file());
        let _ = std::fs::remove_dir_all(&root);
    }
}
