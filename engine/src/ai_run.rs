//! Automated song-level AI enrichment runners:
//! - Resumable live API backfill (chunked, cancellable, exception-based review)
//! - Gemini Batch API submit / poll / collect (50% off, persistent `batch.json`)
//! - Pre-push automatic enrichment for newly ripped CDs

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Result, bail};
use localbeat_core::ai_enrich::{
    self, DEFAULT_API_CHUNK_ALBUMS, DEFAULT_API_CHUNK_SONGS, PendingStore, Proposal, Taxonomy,
};
use localbeat_core::ai_provider::{self, BatchJobRecord, BatchPollResult};
use localbeat_core::config::{Prefs, ServerPrefs, Settings};
use localbeat_core::library::{Library, Origin};

use crate::retag;

#[derive(Debug, Clone, Default)]
pub struct RunOptions {
    /// Maximum number of albums to process in this run (`None` = all remaining).
    pub limit: Option<usize>,
    /// Stage every album into the Review queue instead of auto-applying high-confidence ones.
    pub review_all: bool,
    /// Re-enrich albums that already carry the current taxonomy version.
    pub include_enriched: bool,
}

#[derive(Debug, Clone)]
pub struct RunProgress {
    pub done_chunks: usize,
    pub total_chunks: usize,
    pub albums_applied: usize,
    pub albums_queued: usize,
    pub message: String,
}

#[derive(Debug, Default, Clone)]
pub struct RunSummary {
    pub albums_applied: usize,
    pub albums_queued: usize,
    pub local_updated: usize,
    pub server_updated: usize,
    pub errors: Vec<String>,
    pub cancelled: bool,
}

impl RunSummary {
    pub fn line(&self) -> String {
        let mut parts = Vec::new();
        if self.albums_applied > 0 {
            parts.push(format!(
                "auto-applied {} album(s) ({} local, {} server files)",
                self.albums_applied, self.local_updated, self.server_updated
            ));
        }
        if self.albums_queued > 0 {
            parts.push(format!("{} album(s) queued for review", self.albums_queued));
        }
        if !self.errors.is_empty() {
            parts.push(format!("{} error(s)", self.errors.len()));
        }
        if self.cancelled {
            parts.push("stopped early".into());
        }
        if parts.is_empty() {
            "Nothing to enrich".into()
        } else {
            parts.join(" · ")
        }
    }
}

/// Runs resumable live API enrichment across unenriched albums in small chunks.
/// High-confidence clean albums are auto-applied immediately (unless
/// `review_all` or `auto_apply_high_confidence == false`); exceptions are
/// persisted into `PendingStore` after every chunk.
pub fn run_live(
    s: &Settings,
    prefs: &Prefs,
    lib: &Library,
    tax: &Taxonomy,
    opts: &RunOptions,
    cancel: &AtomicBool,
    on_progress: &(dyn Fn(&RunProgress) + Sync),
) -> Result<RunSummary> {
    if !prefs.ai.enabled() {
        bail!("no AI API provider is configured (set one in Settings → AI Enrichment)");
    }
    let mut pending = PendingStore::load(&s.config_dir);
    let mut candidates = ai_enrich::candidate_albums(lib, tax, &pending, opts.include_enriched, false);
    if let Some(limit) = opts.limit {
        candidates.truncate(limit);
    }
    if candidates.is_empty() {
        return Ok(RunSummary::default());
    }

    let chunks = ai_enrich::chunk_albums(&candidates, DEFAULT_API_CHUNK_ALBUMS, DEFAULT_API_CHUNK_SONGS);
    let total_chunks = chunks.len();
    let sys = ai_enrich::system_prompt(tax);
    let schema = ai_provider::gemini_taxonomy_schema(tax);
    let auto_apply = prefs.ai.auto_apply_high_confidence && !opts.review_all;
    let mut summary = RunSummary::default();

    for (idx, chunk) in chunks.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            summary.cancelled = true;
            break;
        }
        let labels: Vec<&str> = chunk.iter().map(|a| a.title.as_str()).collect();
        on_progress(&RunProgress {
            done_chunks: idx,
            total_chunks,
            albums_applied: summary.albums_applied,
            albums_queued: summary.albums_queued,
            message: format!("Classifying chunk {}/{total_chunks}: {}", idx + 1, labels.join(", ")),
        });

        let user = ai_enrich::user_prompt_for_albums(lib, chunk);
        let reply = match ai_provider::generate_json_with_schema(&prefs.ai, &sys, &user, Some(&schema)) {
            Ok(r) => r,
            Err(e) => {
                summary.errors.push(format!("chunk {}: {e:#}", idx + 1));
                continue;
            }
        };
        let (proposals, unmatched) = match ai_enrich::parse_response(&reply, lib, tax) {
            Ok(x) => x,
            Err(e) => {
                summary.errors.push(format!("chunk {} parse: {e:#}", idx + 1));
                continue;
            }
        };
        for u in unmatched {
            summary.errors.push(format!("unmatched album in reply: {u}"));
        }

        route_proposals(s, prefs, lib, tax, auto_apply, proposals, &mut pending, &mut summary);
        let _ = pending.save(&s.config_dir);
    }

    on_progress(&RunProgress {
        done_chunks: if summary.cancelled { 0 } else { total_chunks },
        total_chunks,
        albums_applied: summary.albums_applied,
        albums_queued: summary.albums_queued,
        message: summary.line(),
    });
    Ok(summary)
}

/// Submits a Gemini Batch API job (50% discount) for all remaining unenriched
/// albums (up to `limit`) and saves the job record to `<config>/ai-enrich/batch.json`.
pub fn submit_gemini_batch(
    s: &Settings,
    prefs: &Prefs,
    lib: &Library,
    tax: &Taxonomy,
    limit: Option<usize>,
    include_enriched: bool,
) -> Result<BatchJobRecord> {
    if let Some(existing) = BatchJobRecord::load(&s.config_dir) {
        bail!(
            "batch job {} is already tracked (created {}); check/collect it or clear it before starting another",
            existing.name,
            existing.created
        );
    }
    let pending = PendingStore::load(&s.config_dir);
    let mut candidates = ai_enrich::candidate_albums(lib, tax, &pending, include_enriched, false);
    if let Some(max) = limit {
        candidates.truncate(max);
    }
    if candidates.is_empty() {
        bail!("no unenriched albums left to submit");
    }

    let chunks = ai_enrich::chunk_albums(&candidates, DEFAULT_API_CHUNK_ALBUMS, DEFAULT_API_CHUNK_SONGS);
    let sys = ai_enrich::system_prompt(tax);
    let schema = ai_provider::gemini_taxonomy_schema(tax);
    let user_chunks: Vec<String> = chunks.iter().map(|c| ai_enrich::user_prompt_for_albums(lib, c)).collect();
    let album_ids: Vec<String> = candidates.iter().map(|a| ai_enrich::album_id(&a.key)).collect();
    let song_count: usize = candidates.iter().map(|a| a.songs.len()).sum();

    let rec = ai_provider::gemini_submit_batch(&prefs.ai, &sys, &user_chunks, album_ids, song_count, Some(&schema))?;
    rec.save(&s.config_dir)?;
    Ok(rec)
}

/// Polls the tracked Gemini Batch API job. If complete and succeeded, imports
/// all chunk replies, auto-applies high-confidence albums in a single batched
/// write, stages exceptions into `PendingStore`, and clears `batch.json`.
pub fn collect_gemini_batch(
    s: &Settings,
    prefs: &Prefs,
    lib: &Library,
    tax: &Taxonomy,
    review_all: bool,
) -> Result<(BatchPollResult, Option<RunSummary>)> {
    let mut rec = BatchJobRecord::load(&s.config_dir)
        .ok_or_else(|| anyhow::anyhow!("no active Gemini batch job found"))?;
    let poll = ai_provider::gemini_poll_batch(&prefs.ai, &rec.name)?;
    rec.state = poll.state.clone();

    if !poll.done {
        let _ = rec.save(&s.config_dir);
        return Ok((poll, None));
    }
    if !poll.succeeded {
        BatchJobRecord::clear(&s.config_dir);
        return Ok((poll, None));
    }

    let mut pending = PendingStore::load(&s.config_dir);
    let auto_apply = prefs.ai.auto_apply_high_confidence && !review_all;
    let mut summary = RunSummary::default();
    let mut all_proposals = Vec::new();

    for (i, item) in poll.responses.iter().enumerate() {
        match item {
            Ok(text) => match ai_enrich::parse_response(text, lib, tax) {
                Ok((props, unmatched)) => {
                    for u in unmatched {
                        summary.errors.push(format!("unmatched album: {u}"));
                    }
                    all_proposals.extend(props);
                }
                Err(e) => summary.errors.push(format!("batch chunk {} parse: {e:#}", i + 1)),
            },
            Err(e) => summary.errors.push(format!("batch chunk {} failed: {e}", i + 1)),
        }
    }

    route_proposals(s, prefs, lib, tax, auto_apply, all_proposals, &mut pending, &mut summary);
    pending.save(&s.config_dir)?;
    BatchJobRecord::clear(&s.config_dir);
    Ok((poll, Some(summary)))
}

/// Automatically enriches one freshly ripped local album directory *before* it
/// is queued for the music server, writing high-confidence tags directly into
/// the local FLAC files and staging exceptions into `PendingStore`.
pub fn enrich_ripped_album_dir(s: &Settings, prefs: &Prefs, album_dir: &Path) -> Result<String> {
    if !prefs.ai.enabled() || !prefs.ai.auto_enrich_on_rip {
        return Ok(String::new());
    }
    let tax = Taxonomy::load(&s.config_dir);
    let (lib, _) = Library::scan_roots(&[(album_dir, Origin::Flac)], s, &|_, _| {})?;
    let Some(album) = lib.albums.first() else {
        return Ok(String::new());
    };
    if album.ai_enriched.as_deref() == Some(tax.version.as_str()) {
        return Ok(String::new());
    }
    let sys = ai_enrich::system_prompt(&tax);
    let schema = ai_provider::gemini_taxonomy_schema(&tax);
    let user = ai_enrich::user_prompt_for_albums(&lib, &[album]);
    let reply = ai_provider::generate_json_with_schema(&prefs.ai, &sys, &user, Some(&schema))?;
    let (proposals, _) = ai_enrich::parse_response(&reply, &lib, &tax)?;
    if proposals.is_empty() {
        bail!("AI reply did not match the ripped album");
    }

    let mut pending = PendingStore::load(&s.config_dir);
    let mut summary = RunSummary::default();
    // Local-only write before outbox push (ServerPrefs::default() avoids SSH before files exist on server).
    let mut local_only = prefs.clone();
    local_only.server = ServerPrefs::default();
    route_proposals(
        s,
        &local_only,
        &lib,
        &tax,
        prefs.ai.auto_apply_high_confidence,
        proposals,
        &mut pending,
        &mut summary,
    );
    let _ = pending.save(&s.config_dir);

    if summary.albums_applied > 0 {
        Ok(format!(
            "AI enriched {} song(s) ({}) before server push",
            summary.local_updated, tax.version
        ))
    } else if summary.albums_queued > 0 {
        Ok(format!(
            "AI classified {} song(s) — queued for review in AI Genres & Moods",
            album.songs.len()
        ))
    } else if !summary.errors.is_empty() {
        bail!("{}", summary.errors.join("; "))
    } else {
        Ok(String::new())
    }
}

fn route_proposals(
    s: &Settings,
    prefs: &Prefs,
    lib: &Library,
    tax: &Taxonomy,
    auto_apply: bool,
    proposals: Vec<Proposal>,
    pending: &mut PendingStore,
    summary: &mut RunSummary,
) {
    let mut to_apply = Vec::new();
    for p in proposals {
        if auto_apply && p.is_high_confidence_clean() {
            to_apply.push(p);
        } else {
            summary.albums_queued += 1;
            pending.items.insert(p.album_id.clone(), p);
        }
    }
    if to_apply.is_empty() {
        return;
    }
    match retag::apply_proposals(s, &prefs.server, lib, &to_apply, &tax.version) {
        Ok(rep) => {
            summary.local_updated += rep.local_updated;
            summary.server_updated += rep.server_updated;
            summary.albums_applied += rep.albums_applied.len();
            for n in rep.notes {
                summary.errors.push(n);
            }
            // Any album that failed to apply stays in PendingStore so API work isn't lost.
            for p in to_apply {
                if !rep.albums_applied.contains(&p.album_id) {
                    summary.albums_queued += 1;
                    pending.items.insert(p.album_id.clone(), p);
                }
            }
        }
        Err(e) => {
            summary.errors.push(format!("auto-apply failed ({e:#}); staged for manual review"));
            for p in to_apply {
                summary.albums_queued += 1;
                pending.items.insert(p.album_id.clone(), p);
            }
        }
    }
}
