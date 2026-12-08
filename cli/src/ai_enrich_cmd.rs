//! `localbeat ai-enrich`: CLI interface to automated song-level AI enrichment
//! (Live API, Gemini Batch API, and manual copy/paste fallback).

use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use localbeat_core::ai_enrich::{
    self, DEFAULT_API_CHUNK_ALBUMS, DEFAULT_API_CHUNK_SONGS, ExportOptions, PendingStore, Taxonomy,
};
use localbeat_core::ai_provider::{self, BatchJobRecord};
use localbeat_core::config::{Prefs, Settings};
use localbeat_core::library::{Library, ScanStats};
use localbeat_core::server_library::{self, Catalogue};
use localbeat_engine::ai_run::{self, RunOptions};
use localbeat_engine::retag;

#[derive(Subcommand)]
pub enum AiEnrichAction {
    /// Show song & album v2 enrichment progress, active batch job, and provider status
    Status,
    /// Test the configured AI API provider connection and credentials
    Test,
    /// Run automated live API song-level enrichment (resumable, exception-based review)
    Run {
        /// Maximum number of albums to process in this run
        #[arg(short, long)]
        limit: Option<usize>,
        /// Stage every album into the Review queue instead of auto-applying high-confidence ones
        #[arg(long)]
        review_all: bool,
        /// Include albums already tagged with the current taxonomy version
        #[arg(long)]
        all: bool,
    },
    /// Manage asynchronous Gemini Batch API backfill jobs (50% cost discount)
    Batch {
        #[command(subcommand)]
        action: BatchAction,
    },
    /// Export the next batch of unenriched albums as a manual AI prompt (fallback)
    Export {
        /// Albums per batch (default 5)
        #[arg(short, long, default_value_t = ai_enrich::DEFAULT_BATCH_SIZE)]
        batch_size: usize,
        /// Include albums already tagged with the current taxonomy version
        #[arg(long)]
        all: bool,
        /// Write the prompt to this file instead of stdout
        #[arg(short, long)]
        out: Option<PathBuf>,
    },
    /// Import an AI's JSON reply (from FILE or stdin) into the review queue
    Import {
        /// File containing the AI reply (default: stdin)
        file: Option<PathBuf>,
    },
    /// Export flagged albums/songs for a follow-up AI discussion
    Followup {
        /// Write the prompt to this file instead of stdout
        #[arg(short, long)]
        out: Option<PathBuf>,
    },
    /// Apply reviewed proposals to the audio files (and the server, if configured)
    Apply {
        /// Apply only high-confidence proposals with no warnings or flags
        #[arg(long)]
        high_only: bool,
        /// Apply specific album IDs only
        ids: Vec<String>,
    },
    /// Restore an album's pre-AI tags from its undo backup
    Undo { album_id: String },
    /// Print the path to the editable taxonomy file (creating/upgrading v2 defaults if needed)
    Taxonomy,
}

#[derive(Subcommand)]
pub enum BatchAction {
    /// Submit remaining unenriched albums to Gemini Batch API (50% off)
    Submit {
        /// Maximum number of albums to include in this batch job
        #[arg(short, long)]
        limit: Option<usize>,
        /// Include albums already tagged with the current taxonomy version
        #[arg(long)]
        all: bool,
    },
    /// Poll status of the active Gemini Batch API job
    Status,
    /// Collect a finished Gemini Batch API job, auto-applying high-confidence albums
    Collect {
        /// Stage every album into the Review queue instead of auto-applying
        #[arg(long)]
        review_all: bool,
    },
    /// Forget the locally tracked batch job record
    Clear,
}

fn load_merged_library(s: &Settings) -> Result<Library> {
    let (local, _) = Library::scan(s, &|_, _| {})?;
    let mut songs = local.songs;
    if let Some((sub, url)) = server_library::client(s) {
        let cat = Catalogue::fetch(s, &sub, &url)
            .ok()
            .inspect(|c| {
                let _ = c.save(s);
            })
            .or_else(|| Catalogue::load(s, &url));
        if let Some(c) = cat {
            songs.extend(c.songs);
        }
    }
    Ok(Library::build(songs, &mut ScanStats::default()))
}

pub fn run(action: Option<AiEnrichAction>) -> Result<bool> {
    let s = Settings::load();
    let prefs = Prefs::load(&s);
    let tax = Taxonomy::load(&s.config_dir);
    let action = action.unwrap_or(AiEnrichAction::Status);

    match action {
        AiEnrichAction::Taxonomy => {
            println!("{}", Taxonomy::file(&s.config_dir).display());
            Ok(true)
        }
        AiEnrichAction::Test => {
            let msg = ai_provider::test_connection(&prefs.ai)?;
            println!("{msg}");
            Ok(true)
        }
        AiEnrichAction::Status => {
            let lib = load_merged_library(&s)?;
            let pending = PendingStore::load(&s.config_dir);
            let st = ai_enrich::stats(&lib, &tax, &pending);
            println!(
                "Taxonomy: {} ({} genres, {} moods, {} occasions)",
                tax.version,
                tax.broad_genres.len(),
                tax.moods.len(),
                tax.occasions.len()
            );
            if prefs.ai.enabled() {
                println!(
                    "Provider: {} ({}) · auto-rip={} · auto-apply={}",
                    prefs.ai.provider.label(),
                    prefs.ai.effective_model(),
                    if prefs.ai.auto_enrich_on_rip { "on" } else { "off" },
                    if prefs.ai.auto_apply_high_confidence { "on" } else { "off" },
                );
            } else {
                println!("Provider: not configured (manual prompt export/import fallback)");
            }
            println!(
                "Songs:  {} total · {} {} · {} older (v1) · {} remaining",
                st.total_songs, st.songs_enriched_current, tax.version, st.songs_enriched_older, st.remaining_songs
            );
            println!(
                "Albums: {} total · {} {} · {} pending review ({} flagged) · {} remaining",
                st.total_albums, st.enriched_current, tax.version, st.pending_review, st.flagged, st.remaining_to_export
            );
            if let Some(job) = BatchJobRecord::load(&s.config_dir) {
                println!(
                    "Active batch job: {} ({}, {} albums / {} songs, created {}, last state: {})",
                    job.name, job.model, job.album_count, job.song_count, job.created, job.state
                );
            }
            Ok(true)
        }
        AiEnrichAction::Run { limit, review_all, all } => {
            let lib = load_merged_library(&s)?;
            let cancel = AtomicBool::new(false);
            let opts = RunOptions { limit, review_all, include_enriched: all };
            let sum = ai_run::run_live(&s, &prefs, &lib, &tax, &opts, &cancel, &|p| {
                eprintln!("[{}/{}] {}", p.done_chunks, p.total_chunks, p.message);
            })?;
            println!("{}", sum.line());
            for err in &sum.errors {
                eprintln!("  note: {err}");
            }
            Ok(true)
        }
        AiEnrichAction::Batch { action } => match action {
            BatchAction::Submit { limit, all } => {
                let lib = load_merged_library(&s)?;
                let pending = PendingStore::load(&s.config_dir);
                let mut cands = ai_enrich::candidate_albums(&lib, &tax, &pending, all, false);
                if let Some(m) = limit {
                    cands.truncate(m);
                }
                let chunks = ai_enrich::chunk_albums(&cands, DEFAULT_API_CHUNK_ALBUMS, DEFAULT_API_CHUNK_SONGS);
                let song_n: usize = cands.iter().map(|a| a.songs.len()).sum();
                let est = ai_provider::estimate_cost(&prefs.ai, cands.len(), song_n, chunks.len(), true);
                if let Some(usd) = est.estimated_usd {
                    eprintln!(
                        "Submitting {} album(s) / {} song(s) in {} chunk(s) (~{}K in / ~{}K out, est. ${:.2} at 50% batch rate)...",
                        cands.len(),
                        song_n,
                        chunks.len(),
                        est.input_tokens / 1000,
                        est.output_tokens / 1000,
                        usd
                    );
                }
                let rec = ai_run::submit_gemini_batch(&s, &prefs, &lib, &tax, limit, all)?;
                println!(
                    "Submitted Gemini batch job {} ({} albums, {} songs, {} chunks). Run `localbeat ai-enrich batch status` or `collect` later.",
                    rec.name, rec.album_count, rec.song_count, rec.chunk_count
                );
                Ok(true)
            }
            BatchAction::Status => {
                let Some(mut rec) = BatchJobRecord::load(&s.config_dir) else {
                    println!("No active Gemini batch job.");
                    return Ok(true);
                };
                let poll = ai_provider::gemini_poll_batch(&prefs.ai, &rec.name)?;
                rec.state = poll.state.clone();
                let _ = rec.save(&s.config_dir);
                println!("Batch job: {} · state: {} · done: {}", poll.name, poll.state, poll.done);
                if let Some(tot) = poll.total_requests {
                    println!(
                        "Requests: {} succeeded, {} failed of {} total",
                        poll.completed_requests.unwrap_or(0),
                        poll.failed_requests.unwrap_or(0),
                        tot
                    );
                }
                if let Some(err) = poll.error {
                    eprintln!("Error: {err}");
                }
                if poll.done && poll.succeeded {
                    println!("Ready! Run `localbeat ai-enrich batch collect` to apply results.");
                }
                Ok(true)
            }
            BatchAction::Collect { review_all } => {
                let lib = load_merged_library(&s)?;
                let (poll, summary) = ai_run::collect_gemini_batch(&s, &prefs, &lib, &tax, review_all)?;
                if !poll.done {
                    println!("Batch job {} is still running (state: {}). Check again later.", poll.name, poll.state);
                    return Ok(true);
                }
                if !poll.succeeded {
                    bail!(
                        "batch job {} ended with state {}{}",
                        poll.name,
                        poll.state,
                        poll.error.map(|e| format!(": {e}")).unwrap_or_default()
                    );
                }
                if let Some(sum) = summary {
                    println!("Collected batch {}: {}", poll.name, sum.line());
                    for err in &sum.errors {
                        eprintln!("  note: {err}");
                    }
                }
                Ok(true)
            }
            BatchAction::Clear => {
                BatchJobRecord::clear(&s.config_dir);
                println!("Cleared tracked Gemini batch job.");
                Ok(true)
            }
        },
        AiEnrichAction::Export { batch_size, all, out } => {
            let lib = load_merged_library(&s)?;
            let pending = PendingStore::load(&s.config_dir);
            let opts = ExportOptions { batch_size, include_enriched: all, include_pending: false };
            let Some(batch) = ai_enrich::export_batch_prompt(&lib, &tax, &pending, &opts) else {
                eprintln!("All {} albums are already enriched or pending review.", lib.albums.len());
                return Ok(true);
            };
            match out {
                Some(p) => {
                    std::fs::write(&p, &batch.prompt).with_context(|| format!("writing {}", p.display()))?;
                    eprintln!(
                        "Wrote {} album(s) ({} songs) to {} ({} remaining after this batch)",
                        batch.album_ids.len(),
                        batch.song_count,
                        p.display(),
                        batch.remaining_after
                    );
                }
                None => {
                    print!("{}", batch.prompt);
                    eprintln!(
                        "\n# Exported {} album(s) ({} songs; {} remaining after this batch)",
                        batch.album_ids.len(),
                        batch.song_count,
                        batch.remaining_after
                    );
                }
            }
            Ok(true)
        }
        AiEnrichAction::Import { file } => {
            let text = match file {
                Some(p) => std::fs::read_to_string(&p).with_context(|| format!("reading {}", p.display()))?,
                None => {
                    let mut buf = String::new();
                    std::io::stdin().read_to_string(&mut buf).context("reading stdin")?;
                    buf
                }
            };
            let lib = load_merged_library(&s)?;
            let mut pending = PendingStore::load(&s.config_dir);
            let sum = ai_enrich::import_response(&text, &lib, &tax, &mut pending)?;
            pending.save(&s.config_dir)?;
            println!(
                "Imported {} new, {} updated ({} with taxonomy warnings; {} unmatched).",
                sum.added,
                sum.updated,
                sum.warning_count,
                sum.unmatched.len()
            );
            for u in &sum.unmatched {
                eprintln!("  unmatched: {u}");
            }
            Ok(true)
        }
        AiEnrichAction::Followup { out } => {
            let lib = load_merged_library(&s)?;
            let pending = PendingStore::load(&s.config_dir);
            let Some((prompt, n)) = ai_enrich::export_followup_prompt(&lib, &tax, &pending) else {
                eprintln!("No flagged albums to discuss.");
                return Ok(true);
            };
            match out {
                Some(p) => {
                    std::fs::write(&p, &prompt).with_context(|| format!("writing {}", p.display()))?;
                    eprintln!("Wrote follow-up prompt for {n} flagged album(s) to {}", p.display());
                }
                None => print!("{prompt}"),
            }
            Ok(true)
        }
        AiEnrichAction::Apply { high_only, ids } => {
            let lib = load_merged_library(&s)?;
            let mut pending = PendingStore::load(&s.config_dir);
            let chosen: Vec<_> = pending
                .items
                .values()
                .filter(|p| {
                    if !ids.is_empty() {
                        ids.iter().any(|i| i.eq_ignore_ascii_case(&p.album_id))
                    } else if high_only {
                        p.is_high_confidence_clean()
                    } else {
                        !p.has_any_flag()
                    }
                })
                .cloned()
                .collect();
            if chosen.is_empty() {
                bail!("no matching proposals to apply");
            }
            let report = retag::apply_proposals(&s, &prefs.server, &lib, &chosen, &tax.version)?;
            for id in &report.albums_applied {
                pending.items.remove(id);
            }
            pending.save(&s.config_dir)?;
            println!("{}", report.summary());
            for note in &report.notes {
                eprintln!("  note: {note}");
            }
            Ok(true)
        }
        AiEnrichAction::Undo { album_id } => {
            let msg = retag::undo_album(&s, &prefs.server, &album_id)?;
            println!("{msg}");
            Ok(true)
        }
    }
}
