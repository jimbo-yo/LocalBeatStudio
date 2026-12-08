//! AI Genres & Moods page (v2):
//! - Automated song-level enrichment via configured API provider (Google Gemini
//!   Live + 50%-off Batch API, Anthropic Claude, or OpenAI-compatible)
//! - Manual copy/paste prompt fallback hidden whenever an API provider is configured
//! - Exception-based review queue with album-level Genre/Subgenre/Christmas and
//!   expandable per-song Moods, Occasions, Energy, Tempo, Vocal, Familiarity & Song Year

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};

use eframe::egui::{self, Color32, RichText};
use localbeat_core::ai_enrich::{
    self, Confidence, DEFAULT_API_CHUNK_ALBUMS, DEFAULT_API_CHUNK_SONGS, ENERGIES, ExportOptions,
    FAMILIARITIES, PendingStore, Proposal, TEMPOS, Taxonomy, VOCALS,
};
use localbeat_core::ai_provider::{self, BatchJobRecord, BatchPollResult};
use localbeat_core::config::{AiProviderKind, Prefs, Settings};
use localbeat_core::library::Library;
use localbeat_engine::ai_run::{self, RunOptions, RunProgress, RunSummary};
use localbeat_engine::retag::{self, ApplyReport};

use crate::theme::{self, Icon, Kind};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Filter {
    All,
    Attention,
    Flagged,
    High,
}

enum BgMsg {
    ApplyDone(Result<ApplyReport, String>),
    LiveProgress(RunProgress),
    LiveDone(Result<RunSummary, String>),
    BatchSubmitted(Result<BatchJobRecord, String>),
    BatchCollected(Result<(BatchPollResult, Option<RunSummary>), String>),
}

pub struct AiEnrichTab {
    taxonomy: Option<Taxonomy>,
    pending: Option<PendingStore>,
    active_batch: Option<BatchJobRecord>,
    batch_loaded: bool,
    /// Manual-mode batch size (albums per prompt).
    batch_size: usize,
    include_enriched: bool,
    review_all: bool,
    filter: Filter,
    search: String,
    show_import: bool,
    import_text: String,
    import_file: String,
    /// Album IDs whose song list is expanded in the review queue.
    expanded: HashSet<String>,
    /// Status banner message (message, is_error).
    banner: Option<(String, bool)>,
    /// Background apply job.
    working: HashSet<String>,
    /// Background live API run.
    live_running: bool,
    live_progress: Option<RunProgress>,
    live_cancel: Arc<AtomicBool>,
    /// Background batch submit / collect.
    batch_busy: bool,
    rx: Receiver<BgMsg>,
    tx: Sender<BgMsg>,
    /// True after a successful apply so `main.rs` triggers a library rescan.
    pub rescan_wanted: bool,
}

impl AiEnrichTab {
    pub fn new() -> Self {
        let (tx, rx) = channel();
        AiEnrichTab {
            taxonomy: None,
            pending: None,
            active_batch: None,
            batch_loaded: false,
            batch_size: ai_enrich::DEFAULT_BATCH_SIZE,
            include_enriched: false,
            review_all: false,
            filter: Filter::All,
            search: String::new(),
            show_import: false,
            import_text: String::new(),
            import_file: String::new(),
            expanded: HashSet::new(),
            banner: None,
            working: HashSet::new(),
            live_running: false,
            live_progress: None,
            live_cancel: Arc::new(AtomicBool::new(false)),
            batch_busy: false,
            rx,
            tx,
            rescan_wanted: false,
        }
    }

    fn ensure_loaded(&mut self, s: &Settings) {
        if self.taxonomy.is_none() {
            self.taxonomy = Some(Taxonomy::load(&s.config_dir));
        }
        if self.pending.is_none() {
            self.pending = Some(PendingStore::load(&s.config_dir));
        }
        if !self.batch_loaded {
            self.active_batch = BatchJobRecord::load(&s.config_dir);
            self.batch_loaded = true;
        }
    }

    fn reload_pending(&mut self, s: &Settings) {
        self.pending = Some(PendingStore::load(&s.config_dir));
        self.active_batch = BatchJobRecord::load(&s.config_dir);
    }

    /// Pending count for the sidebar badge.
    pub fn pending_count(&mut self, s: &Settings) -> usize {
        self.ensure_loaded(s);
        self.pending.as_ref().map_or(0, |p| p.items.len())
    }

    /// Polls background apply / live / batch jobs and returns activity log lines.
    pub fn poll(&mut self, s: &Settings, ctx: &egui::Context) -> Vec<String> {
        let mut lines = Vec::new();
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                BgMsg::ApplyDone(res) => {
                    self.working.clear();
                    match res {
                        Ok(report) => {
                            if let Some(pending) = &mut self.pending {
                                for id in &report.albums_applied {
                                    pending.items.remove(id);
                                }
                                let _ = pending.save(&s.config_dir);
                            }
                            let summary = report.summary();
                            lines.push(format!("AI Enrich: {summary}"));
                            for n in &report.notes {
                                lines.push(format!("AI Enrich note: {n}"));
                            }
                            if !report.albums_applied.is_empty() {
                                self.rescan_wanted = true;
                            }
                            let banner_msg = if report.notes.is_empty() {
                                summary
                            } else {
                                format!("{summary} ({})", report.notes.join("; "))
                            };
                            self.banner = Some((banner_msg, report.albums_applied.is_empty()));
                        }
                        Err(e) => {
                            lines.push(format!("AI Enrich failed: {e}"));
                            self.banner = Some((e, true));
                        }
                    }
                }
                BgMsg::LiveProgress(prog) => {
                    self.live_progress = Some(prog);
                    self.reload_pending(s);
                }
                BgMsg::LiveDone(res) => {
                    self.live_running = false;
                    self.live_progress = None;
                    self.reload_pending(s);
                    match res {
                        Ok(sum) => {
                            let line = sum.line();
                            lines.push(format!("AI Enrich: {line}"));
                            for e in &sum.errors {
                                lines.push(format!("AI Enrich note: {e}"));
                            }
                            if sum.albums_applied > 0 {
                                self.rescan_wanted = true;
                            }
                            let is_err = !sum.errors.is_empty() && sum.albums_applied == 0 && sum.albums_queued == 0;
                            self.banner = Some((line, is_err));
                        }
                        Err(e) => {
                            lines.push(format!("AI Enrich failed: {e}"));
                            self.banner = Some((e, true));
                        }
                    }
                }
                BgMsg::BatchSubmitted(res) => {
                    self.batch_busy = false;
                    match res {
                        Ok(rec) => {
                            let msg = format!(
                                "Submitted Gemini Batch {} ({} albums / {} songs, 50% off). You can close Studio and collect later.",
                                rec.name, rec.album_count, rec.song_count
                            );
                            lines.push(format!("AI Enrich: {msg}"));
                            self.active_batch = Some(rec);
                            self.banner = Some((msg, false));
                        }
                        Err(e) => {
                            lines.push(format!("AI Enrich batch submit failed: {e}"));
                            self.banner = Some((e, true));
                        }
                    }
                }
                BgMsg::BatchCollected(res) => {
                    self.batch_busy = false;
                    self.reload_pending(s);
                    match res {
                        Ok((poll, Some(sum))) => {
                            let msg = format!("Collected batch {}: {}", poll.name, sum.line());
                            lines.push(format!("AI Enrich: {msg}"));
                            for e in &sum.errors {
                                lines.push(format!("AI Enrich note: {e}"));
                            }
                            if sum.albums_applied > 0 {
                                self.rescan_wanted = true;
                            }
                            self.banner = Some((msg, false));
                        }
                        Ok((poll, None)) => {
                            let msg = if !poll.done {
                                let prog = poll
                                    .total_requests
                                    .map(|t| format!(" ({}/{t} requests)", poll.completed_requests.unwrap_or(0)))
                                    .unwrap_or_default();
                                format!("Batch {} is still running: {}{prog}", poll.name, poll.state)
                            } else {
                                format!(
                                    "Batch {} ended with state {}{}",
                                    poll.name,
                                    poll.state,
                                    poll.error.map(|e| format!(": {e}")).unwrap_or_default()
                                )
                            };
                            lines.push(format!("AI Enrich: {msg}"));
                            self.banner = Some((msg, poll.done && !poll.succeeded));
                        }
                        Err(e) => {
                            lines.push(format!("AI Enrich batch check failed: {e}"));
                            self.banner = Some((e, true));
                        }
                    }
                }
            }
        }
        if !self.working.is_empty() || self.live_running || self.batch_busy {
            ctx.request_repaint_after(std::time::Duration::from_millis(250));
        }
        lines
    }

    fn start_apply(
        &mut self,
        s: &Settings,
        prefs: &Prefs,
        lib: Arc<Library>,
        proposals: Vec<Proposal>,
        version: String,
        ctx: egui::Context,
    ) {
        if proposals.is_empty() {
            return;
        }
        for p in &proposals {
            self.working.insert(p.album_id.clone());
        }
        let s = s.clone();
        let sp = prefs.server.clone();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let r = retag::apply_proposals(&s, &sp, &lib, &proposals, &version).map_err(|e| format!("{e:#}"));
            let _ = tx.send(BgMsg::ApplyDone(r));
            ctx.request_repaint();
        });
    }

    fn start_live(
        &mut self,
        s: &Settings,
        prefs: &Prefs,
        lib: Arc<Library>,
        tax: Taxonomy,
        opts: RunOptions,
        ctx: egui::Context,
    ) {
        if self.live_running || self.batch_busy || !self.working.is_empty() {
            return;
        }
        self.live_running = true;
        self.live_progress = None;
        self.live_cancel.store(false, Ordering::Relaxed);
        let cancel = self.live_cancel.clone();
        let s = s.clone();
        let prefs = prefs.clone();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let tx_p = tx.clone();
            let ctx_p = ctx.clone();
            let r = ai_run::run_live(&s, &prefs, &lib, &tax, &opts, &cancel, &move |p| {
                let _ = tx_p.send(BgMsg::LiveProgress(p.clone()));
                ctx_p.request_repaint();
            })
            .map_err(|e| format!("{e:#}"));
            let _ = tx.send(BgMsg::LiveDone(r));
            ctx.request_repaint();
        });
    }

    fn start_batch_submit(
        &mut self,
        s: &Settings,
        prefs: &Prefs,
        lib: Arc<Library>,
        tax: Taxonomy,
        include_enriched: bool,
        ctx: egui::Context,
    ) {
        if self.live_running || self.batch_busy {
            return;
        }
        self.batch_busy = true;
        let s = s.clone();
        let prefs = prefs.clone();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let r = ai_run::submit_gemini_batch(&s, &prefs, &lib, &tax, None, include_enriched)
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(BgMsg::BatchSubmitted(r));
            ctx.request_repaint();
        });
    }

    fn start_batch_collect(
        &mut self,
        s: &Settings,
        prefs: &Prefs,
        lib: Arc<Library>,
        tax: Taxonomy,
        review_all: bool,
        ctx: egui::Context,
    ) {
        if self.live_running || self.batch_busy {
            return;
        }
        self.batch_busy = true;
        let s = s.clone();
        let prefs = prefs.clone();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let r = ai_run::collect_gemini_batch(&s, &prefs, &lib, &tax, review_all)
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(BgMsg::BatchCollected(r));
            ctx.request_repaint();
        });
    }

    pub fn ui(
        &mut self,
        ui: &mut egui::Ui,
        s: &Settings,
        prefs: &Prefs,
        lib: Option<Arc<Library>>,
    ) -> Vec<String> {
        let mut lines = Vec::new();
        self.ensure_loaded(s);
        let p = theme::pal(ui);
        let Some(lib) = lib else {
            ui.label(RichText::new("Scanning library…").color(p.dim));
            return lines;
        };

        let tax = self.taxonomy.as_ref().unwrap().clone();
        let st = ai_enrich::stats(&lib, &tax, self.pending.as_ref().unwrap());
        let any_busy = !self.working.is_empty() || self.live_running || self.batch_busy;

        // ---- Status banner ----
        if let Some((msg, is_err)) = self.banner.clone() {
            let color = if is_err { theme::ERR } else { theme::OK };
            egui::Frame::new()
                .fill(p.card)
                .stroke(egui::Stroke::new(1.0, color))
                .corner_radius(10.0)
                .inner_margin(egui::Margin::symmetric(12, 8))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(&msg).color(color));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.small_button("Dismiss").clicked() {
                                self.banner = None;
                            }
                        });
                    });
                });
            ui.add_space(8.0);
        }

        // ---- Step 1: Progress + API Runner (or Manual Fallback) card ----
        theme::card(ui).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(format!(
                        "{} of {} songs AI-enriched ({})",
                        st.songs_enriched_current, st.total_songs, tax.version
                    ))
                    .font(theme::bold(15.0)),
                );
                let mut meta = format!(
                    "· {} of {} albums · {} remaining",
                    st.enriched_current, st.total_albums, st.remaining_to_export
                );
                if st.songs_enriched_older > 0 {
                    meta += &format!(" ({} v1 songs to upgrade)", st.songs_enriched_older);
                }
                if st.pending_review > 0 {
                    meta += &format!(" · {} pending review", st.pending_review);
                }
                if st.flagged > 0 {
                    meta += &format!(" ({} flagged)", st.flagged);
                }
                ui.weak(meta);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .small_button("Edit taxonomy file")
                        .on_hover_text(Taxonomy::file(&s.config_dir).display().to_string())
                        .clicked()
                    {
                        open_path(&Taxonomy::file(&s.config_dir));
                    }
                    if ui.small_button("Reload taxonomy").clicked() {
                        self.taxonomy = Some(Taxonomy::load(&s.config_dir));
                        let new_tax = self.taxonomy.as_ref().unwrap();
                        if let Some(pending) = &mut self.pending {
                            for prop in pending.items.values_mut() {
                                prop.revalidate(new_tax);
                            }
                            let _ = pending.save(&s.config_dir);
                        }
                        self.banner = Some(("Reloaded ai-taxonomy.json".into(), false));
                    }
                });
            });
            let frac = if st.total_songs == 0 {
                0.0
            } else {
                st.songs_enriched_current as f32 / st.total_songs as f32
            };
            ui.add_space(4.0);
            theme::progress(ui, frac, ui.available_width().min(460.0), None);
            ui.add_space(10.0);

            if prefs.ai.enabled() {
                // ---- API-automated mode (manual copy/paste hidden per ADR-0001) ----
                let cands = ai_enrich::candidate_albums(
                    &lib,
                    &tax,
                    self.pending.as_ref().unwrap(),
                    self.include_enriched,
                    false,
                );
                let chunks = ai_enrich::chunk_albums(&cands, DEFAULT_API_CHUNK_ALBUMS, DEFAULT_API_CHUNK_SONGS);
                let song_n: usize = cands.iter().map(|a| a.songs.len()).sum();
                let est_live = ai_provider::estimate_cost(&prefs.ai, cands.len(), song_n, chunks.len(), false);
                let est_batch = ai_provider::estimate_cost(&prefs.ai, cands.len(), song_n, chunks.len(), true);

                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "API: {} ({})",
                            prefs.ai.provider.label(),
                            prefs.ai.effective_model()
                        ))
                        .color(p.text),
                    );
                    if !cands.is_empty() {
                        let cost_str = match (est_live.estimated_usd, est_batch.estimated_usd) {
                            (Some(l), Some(b)) if prefs.ai.provider == AiProviderKind::Gemini => {
                                format!(
                                    "· {} albums / {} songs (~${l:.2} live, ~${b:.2} batch 50% off)",
                                    cands.len(),
                                    song_n
                                )
                            }
                            (Some(l), _) => format!("· {} albums / {} songs (est. ~${l:.2})", cands.len(), song_n),
                            _ => format!("· {} albums / {} songs", cands.len(), song_n),
                        };
                        ui.weak(cost_str);
                    }
                });
                ui.add_space(6.0);

                // Live progress bar if running
                if self.live_running {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        if let Some(prog) = &self.live_progress {
                            let f = if prog.total_chunks == 0 {
                                0.0
                            } else {
                                prog.done_chunks as f32 / prog.total_chunks as f32
                            };
                            theme::progress(ui, f, 200.0, None);
                            ui.label(&prog.message);
                        } else {
                            ui.label("Starting AI enrichment…");
                        }
                        if ui.button("Stop").clicked() {
                            self.live_cancel.store(true, Ordering::Relaxed);
                        }
                    });
                } else {
                    ui.horizontal_wrapped(|ui| {
                        let can_run = !any_busy && !cands.is_empty();
                        if ui
                            .add_enabled_ui(can_run, |ui| {
                                theme::button(ui, Some(Icon::Tag), "Test on 5 albums (review all)", Kind::Secondary)
                            })
                            .inner
                            .on_hover_text("Run live API on 5 albums and stage every result in the Review queue before bulk conversion")
                            .clicked()
                        {
                            self.start_live(
                                s,
                                prefs,
                                lib.clone(),
                                tax.clone(),
                                RunOptions { limit: Some(5), review_all: true, include_enriched: self.include_enriched },
                                ui.ctx().clone(),
                            );
                        }
                        if ui
                            .add_enabled_ui(can_run, |ui| {
                                theme::button(
                                    ui,
                                    Some(Icon::Tag),
                                    &format!("Enrich {} remaining (Live)", cands.len()),
                                    Kind::Primary,
                                )
                            })
                            .inner
                            .on_hover_text("Resumable live API run; high-confidence albums auto-apply and exceptions enter Review")
                            .clicked()
                        {
                            self.start_live(
                                s,
                                prefs,
                                lib.clone(),
                                tax.clone(),
                                RunOptions {
                                    limit: None,
                                    review_all: self.review_all,
                                    include_enriched: self.include_enriched,
                                },
                                ui.ctx().clone(),
                            );
                        }
                        if prefs.ai.provider == AiProviderKind::Gemini && self.active_batch.is_none() {
                            if ui
                                .add_enabled_ui(can_run, |ui| {
                                    theme::button(
                                        ui,
                                        Some(Icon::Server),
                                        "Submit Gemini Batch (50% off)",
                                        Kind::Secondary,
                                    )
                                })
                                .inner
                                .on_hover_text("Asynchronous 50%-off Gemini Batch API job for large backfills (requires paid Gemini key)")
                                .clicked()
                            {
                                self.start_batch_submit(
                                    s,
                                    prefs,
                                    lib.clone(),
                                    tax.clone(),
                                    self.include_enriched,
                                    ui.ctx().clone(),
                                );
                            }
                        }
                        ui.checkbox(&mut self.review_all, "Review all")
                            .on_hover_text("Stage every album into Review instead of auto-applying high-confidence ones");
                        ui.checkbox(&mut self.include_enriched, "Include already v2")
                            .on_hover_text("Re-classify albums that already carry the current v2 marker");
                    });
                }

                // Active Gemini Batch job tracker
                if let Some(job) = self.active_batch.clone() {
                    ui.add_space(8.0);
                    ui.separator();
                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        theme::badge(ui, "Gemini Batch", theme::ACCENT);
                        ui.label(format!(
                            "{} · {} albums ({} songs) · submitted {} · state: {}",
                            job.name, job.album_count, job.song_count, job.created, job.state
                        ));
                        if self.batch_busy {
                            ui.spinner();
                            ui.label("Checking…");
                        } else {
                            if theme::button(ui, Some(Icon::Refresh), "Check / Collect", Kind::Primary).clicked() {
                                self.start_batch_collect(
                                    s,
                                    prefs,
                                    lib.clone(),
                                    tax.clone(),
                                    self.review_all,
                                    ui.ctx().clone(),
                                );
                            }
                            if ui.small_button("Clear").on_hover_text("Forget this tracked batch job").clicked() {
                                BatchJobRecord::clear(&s.config_dir);
                                self.active_batch = None;
                            }
                        }
                    });
                }
            } else {
                // ---- Manual copy/paste fallback when no API key is configured ----
                ui.label(
                    RichText::new("Tip: add a Google Gemini, Claude, or OpenAI-compatible key in Settings → AI enrichment to automate new CD rips and 50%-off bulk backfill.")
                        .small()
                        .color(p.dim),
                );
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label("Batch size:");
                    egui::ComboBox::from_id_salt("ai-batch-size")
                        .width(64.0)
                        .selected_text(self.batch_size.to_string())
                        .show_ui(ui, |ui| {
                            for n in [3, 5, 10, 20] {
                                ui.selectable_value(&mut self.batch_size, n, n.to_string());
                            }
                        });
                    ui.checkbox(&mut self.include_enriched, "Include already v2");
                    ui.separator();

                    let opts = ExportOptions {
                        batch_size: self.batch_size,
                        include_enriched: self.include_enriched,
                        include_pending: false,
                    };
                    if theme::button(ui, Some(Icon::Tag), "Copy prompt for AI", Kind::Primary).clicked() {
                        match ai_enrich::export_batch_prompt(&lib, &tax, self.pending.as_ref().unwrap(), &opts) {
                            Some(batch) => {
                                ui.ctx().copy_text(batch.prompt);
                                let msg = format!(
                                    "Copied v2 prompt for {} album(s) ({} songs; {} left). Paste into your AI, then click Import.",
                                    batch.album_ids.len(),
                                    batch.song_count,
                                    batch.remaining_after
                                );
                                lines.push(format!("AI Enrich: {msg}"));
                                self.banner = Some((msg, false));
                                self.show_import = true;
                            }
                            None => self.banner = Some(("No unenriched albums left to export.".into(), false)),
                        }
                    }
                    if theme::button(ui, Some(Icon::Folder), "Save prompt (.md)", Kind::Secondary).clicked() {
                        match ai_enrich::export_batch_prompt(&lib, &tax, self.pending.as_ref().unwrap(), &opts) {
                            Some(batch) => match ai_enrich::save_prompt_file(&s.config_dir, "batch", &batch.prompt) {
                                Ok(path) => {
                                    open_path(path.parent().unwrap_or(&path));
                                    let msg = format!(
                                        "Saved {} album(s) ({} songs) to {}",
                                        batch.album_ids.len(),
                                        batch.song_count,
                                        path.display()
                                    );
                                    lines.push(format!("AI Enrich: {msg}"));
                                    self.banner = Some((msg, false));
                                    self.show_import = true;
                                }
                                Err(e) => self.banner = Some((format!("Couldn't save prompt: {e:#}"), true)),
                            },
                            None => self.banner = Some(("No unenriched albums left to export.".into(), false)),
                        }
                    }
                    let import_label = if self.show_import { "Hide import box" } else { "Import AI reply" };
                    if theme::button(ui, Some(Icon::Plus), import_label, Kind::Secondary).clicked() {
                        self.show_import = !self.show_import;
                    }
                });

                if self.show_import {
                    ui.add_space(10.0);
                    ui.separator();
                    ui.add_space(6.0);
                    ui.label(RichText::new("Paste the AI's reply below (prose and ```json fences are fine):").color(p.dim));
                    egui::ScrollArea::vertical().id_salt("ai-import-scroll").max_height(140.0).show(ui, |ui| {
                        ui.add(
                            egui::TextEdit::multiline(&mut self.import_text)
                                .hint_text("Paste JSON or the whole AI response here…")
                                .desired_width(f32::INFINITY)
                                .desired_rows(5)
                                .code_editor(),
                        );
                    });
                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        let can_paste = !self.import_text.trim().is_empty();
                        if ui
                            .add_enabled_ui(can_paste, |ui| theme::button(ui, Some(Icon::Check), "Import pasted reply", Kind::Primary))
                            .inner
                            .clicked()
                        {
                            let text = self.import_text.clone();
                            self.do_import(s, &lib, &tax, &text, &mut lines);
                        }
                        ui.separator();
                        ui.label("Or file:");
                        ui.add(egui::TextEdit::singleline(&mut self.import_file).hint_text("path/to/reply.json").desired_width(240.0));
                        let has_file = !self.import_file.trim().is_empty();
                        if ui.add_enabled(has_file, egui::Button::new("Load file")).clicked() {
                            let path = self.import_file.trim().trim_matches('"').to_string();
                            match std::fs::read_to_string(&path) {
                                Ok(text) => self.do_import(s, &lib, &tax, &text, &mut lines),
                                Err(e) => self.banner = Some((format!("Couldn't read {path}: {e}"), true)),
                            }
                        }
                    });
                }
            }
        });

        ui.add_space(10.0);

        // ---- Step 2: Exception Review toolbar ----
        let (all_n, attn_n, flag_n, high_n) = {
            let items = &self.pending.as_ref().unwrap().items;
            (
                items.len(),
                items.values().filter(|x| x.needs_attention()).count(),
                items.values().filter(|x| x.has_any_flag()).count(),
                items.values().filter(|x| x.is_high_confidence_clean()).count(),
            )
        };

        ui.horizontal_wrapped(|ui| {
            for (f, label) in [
                (Filter::All, format!("All ({all_n})")),
                (Filter::Attention, format!("Needs attention ({attn_n})")),
                (Filter::Flagged, format!("Flagged ({flag_n})")),
                (Filter::High, format!("High confidence ({high_n})")),
            ] {
                if ui.selectable_label(self.filter == f, label).clicked() {
                    self.filter = f;
                }
            }
            ui.separator();
            ui.add(egui::TextEdit::singleline(&mut self.search).hint_text("Filter review list…").desired_width(170.0));
        });

        ui.add_space(6.0);

        // Bulk actions row
        ui.horizontal_wrapped(|ui| {
            if !self.working.is_empty() {
                ui.spinner();
                ui.label(format!("Writing tags to {} album(s)…", self.working.len()));
            } else {
                if !prefs.ai.enabled() && flag_n > 0 {
                    if theme::button(ui, Some(Icon::Tag), &format!("Copy {flag_n} flagged for AI discussion"), Kind::Secondary)
                        .clicked()
                    {
                        if let Some((prompt, n)) = ai_enrich::export_followup_prompt(&lib, &tax, self.pending.as_ref().unwrap()) {
                            ui.ctx().copy_text(prompt);
                            let msg = format!("Copied follow-up prompt for {n} flagged album(s).");
                            lines.push(format!("AI Enrich: {msg}"));
                            self.banner = Some((msg, false));
                            self.show_import = true;
                        }
                    }
                    ui.separator();
                }
                if ui
                    .add_enabled_ui(!any_busy && high_n > 0, |ui| {
                        theme::button(ui, Some(Icon::Check), &format!("Apply {high_n} high-confidence"), Kind::Primary)
                    })
                    .inner
                    .clicked()
                {
                    let batch: Vec<Proposal> = self
                        .pending
                        .as_ref()
                        .unwrap()
                        .items
                        .values()
                        .filter(|x| x.is_high_confidence_clean())
                        .cloned()
                        .collect();
                    self.start_apply(s, prefs, lib.clone(), batch, tax.version.clone(), ui.ctx().clone());
                }
                let ready_n = all_n.saturating_sub(flag_n);
                if ui
                    .add_enabled_ui(!any_busy && ready_n > 0, |ui| {
                        theme::button(ui, Some(Icon::Check), &format!("Apply all unflagged ({ready_n})"), Kind::Secondary)
                    })
                    .inner
                    .clicked()
                {
                    let batch: Vec<Proposal> = self
                        .pending
                        .as_ref()
                        .unwrap()
                        .items
                        .values()
                        .filter(|x| !x.has_any_flag())
                        .cloned()
                        .collect();
                    self.start_apply(s, prefs, lib.clone(), batch, tax.version.clone(), ui.ctx().clone());
                }
            }
        });

        ui.add_space(6.0);
        ui.separator();

        // ---- Step 3: Album + Song Review cards ----
        let needle = self.search.to_lowercase();
        let mut ids: Vec<String> = self
            .pending
            .as_ref()
            .unwrap()
            .items
            .values()
            .filter(|x| match self.filter {
                Filter::All => true,
                Filter::Attention => x.needs_attention(),
                Filter::Flagged => x.has_any_flag(),
                Filter::High => x.is_high_confidence_clean(),
            })
            .filter(|x| {
                needle.is_empty()
                    || x.artist.to_lowercase().contains(&needle)
                    || x.album.to_lowercase().contains(&needle)
                    || x.broad_genre.to_lowercase().contains(&needle)
                    || x.subgenres.iter().any(|g| g.to_lowercase().contains(&needle))
                    || x.moods.iter().any(|m| m.to_lowercase().contains(&needle))
                    || x.songs.iter().any(|s| {
                        s.title.to_lowercase().contains(&needle)
                            || s.moods.iter().any(|m| m.to_lowercase().contains(&needle))
                            || s.occasions.iter().any(|o| o.to_lowercase().contains(&needle))
                    })
            })
            .map(|x| x.album_id.clone())
            .collect();

        {
            let map = &self.pending.as_ref().unwrap().items;
            ids.sort_by(|a, b| {
                let (pa, pb) = (&map[a], &map[b]);
                (!pa.has_any_flag(), !pa.needs_attention(), pa.confidence, pa.artist.to_lowercase(), pa.album.to_lowercase())
                    .cmp(&(!pb.has_any_flag(), !pb.needs_attention(), pb.confidence, pb.artist.to_lowercase(), pb.album.to_lowercase()))
            });
        }

        if ids.is_empty() {
            ui.add_space(20.0);
            let msg = if all_n == 0 {
                if prefs.ai.enabled() {
                    "No exceptions waiting for review. High-confidence results apply automatically; click \"Test on 5 albums\" or \"Enrich remaining\" above."
                } else {
                    "No labels waiting for review. Configure an AI API key in Settings or click \"Copy prompt for AI\" above."
                }
            } else {
                "No pending albums match this filter."
            };
            ui.label(RichText::new(msg).color(p.dim));
            return lines;
        }

        let mut dirty = false;
        let mut to_apply: Option<Proposal> = None;
        let mut to_dismiss: Option<String> = None;

        egui::ScrollArea::vertical().id_salt("ai-review-list").auto_shrink([false, false]).show(ui, |ui| {
            let pending = self.pending.as_mut().unwrap();
            for id in ids {
                let Some(prop) = pending.items.get_mut(&id) else { continue };
                let row_busy = self.working.contains(&id);
                let song_attn = prop.songs.iter().filter(|s| s.needs_attention()).count();
                let is_expanded = self.expanded.contains(&id);

                theme::card(ui).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    // Header row
                    ui.horizontal_wrapped(|ui| {
                        let yr = prop.year.map(|y| format!(" ({y})")).unwrap_or_default();
                        ui.label(RichText::new(format!("{} — {}{}", prop.artist, prop.album, yr)).font(theme::medium(15.0)));
                        let conf_color = match prop.confidence {
                            Confidence::High => theme::OK,
                            Confidence::Medium => theme::WARN,
                            Confidence::Low => theme::ERR,
                        };
                        theme::badge(ui, prop.confidence.label(), conf_color);
                        if prop.christmas {
                            theme::badge(ui, "Christmas", theme::ACCENT);
                        }
                        if prop.has_any_flag() {
                            theme::badge(ui, "Flagged", theme::WARN);
                        }
                        if song_attn > 0 {
                            theme::badge(ui, &format!("{song_attn} song(s) need attention"), theme::WARN);
                        }
                        if !prop.songs.is_empty() {
                            let label = if is_expanded {
                                format!("Songs ({}) ▾", prop.songs.len())
                            } else {
                                format!("Songs ({}) ▸", prop.songs.len())
                            };
                            if ui.small_button(label).clicked() {
                                if is_expanded {
                                    self.expanded.remove(&id);
                                } else {
                                    self.expanded.insert(id.clone());
                                }
                            }
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if row_busy {
                                ui.spinner();
                                ui.label("Writing…");
                            } else {
                                if ui.small_button("Dismiss").clicked() {
                                    to_dismiss = Some(id.clone());
                                }
                                if ui.add_enabled(!any_busy, egui::Button::new("Apply")).clicked() {
                                    to_apply = Some(prop.clone());
                                }
                            }
                        });
                    });

                    // Album Broad genre + Subgenres + Christmas row
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new("Genre:").color(p.dim));
                        let prev_broad = prop.broad_genre.clone();
                        egui::ComboBox::from_id_salt(("ai-broad", &id))
                            .selected_text(if prop.broad_genre.is_empty() { "(pick)" } else { &prop.broad_genre })
                            .show_ui(ui, |ui| {
                                for b in tax.broad_names() {
                                    ui.selectable_value(&mut prop.broad_genre, b.to_string(), b);
                                }
                            });
                        if prop.broad_genre != prev_broad {
                            prop.revalidate(&tax);
                            dirty = true;
                        }

                        ui.add_space(8.0);
                        ui.label(RichText::new("Subgenres:").color(p.dim));
                        let mut remove_sub = None;
                        for (i, sub) in prop.subgenres.iter().enumerate() {
                            if chip(ui, sub, theme::ACCENT) {
                                remove_sub = Some(i);
                            }
                        }
                        if let Some(i) = remove_sub {
                            prop.subgenres.remove(i);
                            prop.revalidate(&tax);
                            dirty = true;
                        }
                        let mut pick_sub = String::new();
                        egui::ComboBox::from_id_salt(("ai-sub", &id))
                            .width(120.0)
                            .selected_text("+ Subgenre")
                            .show_ui(ui, |ui| {
                                let primary = tax.subgenres_for(&prop.broad_genre);
                                for sub in &primary {
                                    if !prop.subgenres.iter().any(|x| x.eq_ignore_ascii_case(sub)) {
                                        if ui.selectable_label(false, *sub).clicked() {
                                            pick_sub = (*sub).to_string();
                                        }
                                    }
                                }
                                if !primary.is_empty() {
                                    ui.separator();
                                }
                                for sub in tax.all_subgenres() {
                                    if !primary.contains(&sub) && !prop.subgenres.iter().any(|x| x.eq_ignore_ascii_case(sub)) {
                                        if ui.selectable_label(false, sub).clicked() {
                                            pick_sub = sub.to_string();
                                        }
                                    }
                                }
                            });
                        if !pick_sub.is_empty() {
                            prop.subgenres.push(pick_sub);
                            prop.revalidate(&tax);
                            dirty = true;
                        }
                        if ui.checkbox(&mut prop.christmas, "Christmas").changed() {
                            dirty = true;
                        }
                    });

                    // Legacy v1 album-level moods row (only when no per-song v2 proposals)
                    if prop.songs.is_empty() {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new("Moods:").color(p.dim));
                            let mut remove_mood = None;
                            for (i, m) in prop.moods.iter().enumerate() {
                                if chip(ui, m, theme::prism_at(0.15)) {
                                    remove_mood = Some(i);
                                }
                            }
                            if let Some(i) = remove_mood {
                                prop.moods.remove(i);
                                prop.revalidate(&tax);
                                dirty = true;
                            }
                            let mut pick_mood = String::new();
                            egui::ComboBox::from_id_salt(("ai-mood", &id))
                                .width(110.0)
                                .selected_text("+ Mood")
                                .show_ui(ui, |ui| {
                                    for m in &tax.moods {
                                        if !prop.moods.iter().any(|x| x.eq_ignore_ascii_case(m)) {
                                            if ui.selectable_label(false, m).clicked() {
                                                pick_mood = m.clone();
                                            }
                                        }
                                    }
                                });
                            if !pick_mood.is_empty() {
                                prop.moods.push(pick_mood);
                                prop.revalidate(&tax);
                                dirty = true;
                            }
                        });
                    }

                    if !prop.ai_note.is_empty() {
                        ui.label(RichText::new(format!("AI note: {}", prop.ai_note)).small().color(p.dim));
                    }
                    for w in &prop.warnings {
                        ui.label(RichText::new(format!("⚠ {w}")).small().color(theme::WARN));
                    }

                    // Expandable per-song v2 editor
                    if is_expanded && !prop.songs.is_empty() {
                        ui.add_space(6.0);
                        ui.separator();
                        for sp in &mut prop.songs {
                            let sid = sp.song_id.clone();
                            ui.add_space(4.0);
                            ui.horizontal_wrapped(|ui| {
                                let trk = sp.track.map(|t| format!("{t:02}. ")).unwrap_or_default();
                                ui.label(RichText::new(format!("{trk}{}", sp.title)).font(theme::medium(13.0)));
                                let sc = match sp.confidence {
                                    Confidence::High => theme::OK,
                                    Confidence::Medium => theme::WARN,
                                    Confidence::Low => theme::ERR,
                                };
                                theme::badge(ui, sp.confidence.label(), sc);

                                // Compact fixed-attribute dropdowns
                                if opt_combo(ui, ("e", &sid), "Energy", &mut sp.energy, &ENERGIES) {
                                    sp.revalidate(&tax);
                                    dirty = true;
                                }
                                if opt_combo(ui, ("t", &sid), "Tempo", &mut sp.tempo, &TEMPOS) {
                                    sp.revalidate(&tax);
                                    dirty = true;
                                }
                                if opt_combo(ui, ("v", &sid), "Vocal", &mut sp.vocal, &VOCALS) {
                                    sp.revalidate(&tax);
                                    dirty = true;
                                }
                                if opt_combo(ui, ("f", &sid), "Fam", &mut sp.familiarity, &FAMILIARITIES) {
                                    sp.revalidate(&tax);
                                    dirty = true;
                                }
                                let mut xmas = sp.christmas.unwrap_or(false);
                                if ui.checkbox(&mut xmas, "Xmas").changed() {
                                    sp.christmas = if xmas { Some(true) } else { None };
                                    dirty = true;
                                }
                                if let Some(yr) = sp.song_year {
                                    ui.weak(format!("rec. {yr}"));
                                }
                                if ui.checkbox(&mut sp.flagged, "Flag").changed() {
                                    dirty = true;
                                }
                            });

                            // Song Moods + Occasions chips
                            ui.horizontal_wrapped(|ui| {
                                ui.add_space(16.0);
                                ui.label(RichText::new("Moods:").small().color(p.dim));
                                let mut rm_m = None;
                                for (i, m) in sp.moods.iter().enumerate() {
                                    if chip(ui, m, theme::prism_at(0.15)) {
                                        rm_m = Some(i);
                                    }
                                }
                                if let Some(i) = rm_m {
                                    sp.moods.remove(i);
                                    sp.revalidate(&tax);
                                    dirty = true;
                                }
                                let mut add_m = String::new();
                                egui::ComboBox::from_id_salt(("sm", &sid))
                                    .width(90.0)
                                    .selected_text("+ Mood")
                                    .show_ui(ui, |ui| {
                                        for m in &tax.moods {
                                            if !sp.moods.iter().any(|x| x.eq_ignore_ascii_case(m))
                                                && ui.selectable_label(false, m).clicked()
                                            {
                                                add_m = m.clone();
                                            }
                                        }
                                    });
                                if !add_m.is_empty() {
                                    sp.moods.push(add_m);
                                    sp.revalidate(&tax);
                                    dirty = true;
                                }

                                ui.add_space(6.0);
                                ui.label(RichText::new("Occasions:").small().color(p.dim));
                                let mut rm_o = None;
                                for (i, o) in sp.occasions.iter().enumerate() {
                                    if chip(ui, o, theme::prism_at(0.55)) {
                                        rm_o = Some(i);
                                    }
                                }
                                if let Some(i) = rm_o {
                                    sp.occasions.remove(i);
                                    sp.revalidate(&tax);
                                    dirty = true;
                                }
                                let mut add_o = String::new();
                                egui::ComboBox::from_id_salt(("so", &sid))
                                    .width(110.0)
                                    .selected_text("+ Occasion")
                                    .show_ui(ui, |ui| {
                                        for o in &tax.occasions {
                                            if !sp.occasions.iter().any(|x| x.eq_ignore_ascii_case(o))
                                                && ui.selectable_label(false, o).clicked()
                                            {
                                                add_o = o.clone();
                                            }
                                        }
                                    });
                                if !add_o.is_empty() {
                                    sp.occasions.push(add_o);
                                    sp.revalidate(&tax);
                                    dirty = true;
                                }
                            });

                            if let Some(bg) = &sp.broad_genre {
                                ui.horizontal(|ui| {
                                    ui.add_space(16.0);
                                    ui.weak(format!(
                                        "Genre override: {}{}",
                                        bg,
                                        if sp.subgenres.is_empty() {
                                            String::new()
                                        } else {
                                            format!(" / {}", sp.subgenres.join(", "))
                                        }
                                    ));
                                });
                            }
                            if !sp.ai_note.is_empty() {
                                ui.horizontal(|ui| {
                                    ui.add_space(16.0);
                                    ui.label(RichText::new(format!("AI: {}", sp.ai_note)).small().color(p.dim));
                                });
                            }
                            for w in &sp.warnings {
                                ui.horizontal(|ui| {
                                    ui.add_space(16.0);
                                    ui.label(RichText::new(format!("⚠ {w}")).small().color(theme::WARN));
                                });
                            }
                        }
                    }

                    // Album flag + user note
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        if ui.checkbox(&mut prop.flagged, "Flag").changed() {
                            dirty = true;
                        }
                        let resp = ui.add(
                            egui::TextEdit::singleline(&mut prop.user_note)
                                .hint_text("Optional note (e.g. 'more folk than rock')")
                                .desired_width(ui.available_width().max(180.0)),
                        );
                        if resp.changed() {
                            if !prop.user_note.trim().is_empty() {
                                prop.flagged = true;
                            }
                            dirty = true;
                        }
                    });
                });
                ui.add_space(6.0);
            }
        });

        if let Some(id) = to_dismiss {
            if let Some(pending) = &mut self.pending {
                pending.items.remove(&id);
                dirty = true;
            }
        }
        if dirty {
            if let Some(pending) = &self.pending {
                let _ = pending.save(&s.config_dir);
            }
        }
        if let Some(prop) = to_apply {
            self.start_apply(s, prefs, lib, vec![prop], tax.version, ui.ctx().clone());
        }

        lines
    }

    fn do_import(&mut self, s: &Settings, lib: &Library, tax: &Taxonomy, text: &str, lines: &mut Vec<String>) {
        let pending = self.pending.as_mut().unwrap();
        match ai_enrich::import_response(text, lib, tax, pending) {
            Ok(sum) => {
                let _ = pending.save(&s.config_dir);
                self.import_text.clear();
                self.show_import = false;
                let mut msg = format!("Imported {} new, {} updated", sum.added, sum.updated);
                if sum.warning_count > 0 {
                    msg += &format!(" ({} with taxonomy warnings)", sum.warning_count);
                }
                if !sum.unmatched.is_empty() {
                    msg += &format!(" ({} unmatched)", sum.unmatched.len());
                }
                lines.push(format!("AI Enrich: {msg}"));
                self.banner = Some((msg, false));
            }
            Err(e) => {
                self.banner = Some((format!("{e:#}"), true));
            }
        }
    }
}

fn opt_combo(
    ui: &mut egui::Ui,
    salt: impl std::hash::Hash + std::fmt::Debug,
    label: &str,
    val: &mut Option<String>,
    options: &[&str],
) -> bool {
    let mut changed = false;
    let cur = val.as_deref().unwrap_or(label);
    egui::ComboBox::from_id_salt(salt)
        .width(86.0)
        .selected_text(cur)
        .show_ui(ui, |ui| {
            for &opt in options {
                if ui.selectable_label(val.as_deref() == Some(opt), opt).clicked() {
                    *val = Some(opt.to_string());
                    changed = true;
                }
            }
        });
    changed
}

/// Clickable removable chip: returns true if clicked to remove.
fn chip(ui: &mut egui::Ui, label: &str, color: Color32) -> bool {
    let text = format!("{label} ×");
    let btn = egui::Button::new(RichText::new(text).small().color(color))
        .fill(Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 32))
        .stroke(egui::Stroke::new(1.0, Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 110)))
        .corner_radius(6.0);
    ui.add(btn).on_hover_text("Click to remove").clicked()
}

fn open_path(path: &std::path::Path) {
    let program = if cfg!(windows) { "explorer" } else { "xdg-open" };
    let _ = std::process::Command::new(program).arg(path).spawn();
}
