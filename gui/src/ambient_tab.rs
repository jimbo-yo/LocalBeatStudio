//! Background page: continuous vocal-free music generated locally in real time.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use eframe::egui::{self, RichText, Stroke};
use localbeat_ambient::{
    AmbientController, AmbientEngine, Genre, Instrument, InstrumentRoute, SAMPLE_RATE,
    SoundFontCatalog, SoundLayer, SoundscapePreset, discover_soundfonts, import_soundfont,
    inspect_soundfont_file, remove_soundfont,
};
use localbeat_core::config::{Prefs, Settings};
use localbeat_core::subsonic::{ServerAmbientMix, ServerSoundFontPack, Subsonic};
use localbeat_player::{LiveSource, Player, State};

use crate::theme::{self, Icon, Kind};

fn format_preset_label(bank: i32, patch: i32, name: &str) -> String {
    if bank == 0 {
        format!("{patch:03}: {name}")
    } else if bank == 128 {
        format!("Kit {patch:03}: {name}")
    } else {
        format!("{bank}:{patch:03} {name}")
    }
}

struct AmbientLiveSource {
    ctrl: AmbientController,
    engine: AmbientEngine,
}

impl LiveSource for AmbientLiveSource {
    fn sample_rate(&self) -> u32 {
        SAMPLE_RATE
    }

    fn render(&mut self, out: &mut [f32]) -> bool {
        self.engine.render_stereo(out);
        true
    }

    fn label(&self) -> String {
        format!("Background · {}", self.ctrl.genre().label())
    }

    fn subtitle(&self) -> String {
        let st = self.ctrl.status();
        if st.bpm > 0.0 {
            format!("{} · {} · {:.0} BPM", st.intensity_label, st.key_name, st.bpm)
        } else {
            format!("{} · {}", st.intensity_label, st.key_name)
        }
    }
}

fn sf_label(path: &Path) -> String {
    path.file_stem()
        .or_else(|| path.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "SoundFont".into())
}

enum SyncOutcome {
    Fetched {
        packs: Vec<ServerSoundFontPack>,
        mix: Option<ServerAmbientMix>,
        pull_mix: bool,
        downloaded: Vec<PathBuf>,
        notice: Option<String>,
    },
    MixSaved {
        mix: ServerAmbientMix,
        notice: Option<String>,
    },
    PackDeleted {
        packs: Vec<ServerSoundFontPack>,
        notice: String,
    },
    Error(String),
}

enum SyncTask {
    FetchOnly { pull_mix: bool },
    FullSync {
        local_files: Vec<PathBuf>,
        local_mix: ServerAmbientMix,
        dest_dir: PathBuf,
        pull_mix: bool,
    },
    UploadAndPush {
        files: Vec<PathBuf>,
        mix: Option<ServerAmbientMix>,
    },
    DownloadOne {
        name: String,
        dest_dir: PathBuf,
    },
    PushMix(ServerAmbientMix),
    DeletePack(String),
}

/// The largest pack the music server takes (LocalBeatServer `MAX_SF2_BYTES`).
/// Bigger ones stay on this computer.
const SERVER_MAX_SOUNDFONT_BYTES: u64 = 512 * 1024 * 1024;

/// Why a pack of `size` bytes is not sent to the server, if it isn't.
fn upload_skip_reason(name: &str, size: u64) -> Option<String> {
    (size > SERVER_MAX_SOUNDFONT_BYTES).then(|| {
        format!(
            "{name} stays on this computer ({} MB; the server takes up to {} MB)",
            size / 1_000_000,
            SERVER_MAX_SOUNDFONT_BYTES / 1_000_000
        )
    })
}

/// Sends every pack in `files` that `packs` (the server's) lacks. A pack too
/// big for the server, or one it refuses, is skipped with a note so the rest
/// still go up. Returns how many were uploaded and the notes.
fn upload_missing(
    sv: &Subsonic,
    files: &[PathBuf],
    packs: &mut Vec<ServerSoundFontPack>,
) -> (usize, Vec<String>) {
    let mut uploaded = 0;
    let mut notes = Vec::new();
    for local in files {
        let Some(fname) = local.file_name().and_then(|n| n.to_str()) else { continue };
        if packs.iter().any(|p| p.name == fname) {
            continue;
        }
        let size = std::fs::metadata(local).map(|m| m.len()).unwrap_or(0);
        if let Some(reason) = upload_skip_reason(fname, size) {
            notes.push(reason);
            continue;
        }
        match sv.upload_soundfont(fname, local) {
            Ok(info) => {
                packs.push(info);
                uploaded += 1;
            }
            Err(e) => notes.push(format!("{fname} not uploaded: {e:#}")),
        }
    }
    (uploaded, notes)
}

/// A sync's notice with the skipped packs after it.
fn with_notes(head: Option<String>, notes: &[String]) -> Option<String> {
    let parts: Vec<&str> = head.as_deref().into_iter().chain(notes.iter().map(String::as_str)).collect();
    (!parts.is_empty()).then(|| parts.join(" · "))
}

fn server_configured(prefs: &Prefs) -> bool {
    !prefs.server.url.trim().is_empty()
        && !prefs.server.login.trim().is_empty()
        && !prefs.server.secret.is_empty()
}

pub struct AmbientTab {
    controller: AmbientController,
    genre: Genre,
    intensity: f32,
    use_soundfont: bool,
    error: Option<String>,
    notice: Option<String>,
    auto_checked: bool,
    discovered: Vec<PathBuf>,
    catalogs: BTreeMap<PathBuf, SoundFontCatalog>,
    active_sf_path: Option<PathBuf>,
    instrument_paths: [Option<PathBuf>; Instrument::COUNT],
    pending_remove: Option<PathBuf>,
    remove_from_server: bool,
    server_packs: Vec<ServerSoundFontPack>,
    server_mix: Option<ServerAmbientMix>,
    sync_busy: bool,
    sync_rx: Option<mpsc::Receiver<SyncOutcome>>,
    pending_mix_push: bool,
    last_scan: Option<Instant>,
    pub open_visualizer: bool,
}

impl AmbientTab {
    pub fn new() -> Self {
        let genre = Genre::Classical;
        let intensity = 0.40;
        AmbientTab {
            controller: AmbientController::new(genre, intensity),
            genre,
            intensity,
            use_soundfont: true,
            error: None,
            notice: None,
            auto_checked: false,
            discovered: Vec::new(),
            catalogs: BTreeMap::new(),
            active_sf_path: None,
            instrument_paths: std::array::from_fn(|_| None),
            pending_remove: None,
            remove_from_server: false,
            server_packs: Vec::new(),
            server_mix: None,
            sync_busy: false,
            sync_rx: None,
            pending_mix_push: false,
            last_scan: None,
            open_visualizer: false,
        }
    }

    fn refresh_discovered(&mut self, settings: &Settings) {
        let mut found = discover_soundfonts(&settings.cache_dir);
        if settings.config_dir != settings.cache_dir {
            for p in discover_soundfonts(&settings.config_dir) {
                if !found.contains(&p) {
                    found.push(p);
                }
            }
        }
        found.sort_by_key(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default()
        });
        self.catalogs.retain(|p, _| found.contains(p));
        for p in &found {
            if !self.catalogs.contains_key(p)
                && let Ok(cat) = inspect_soundfont_file(p)
            {
                self.catalogs.insert(p.clone(), cat);
            }
        }
        self.discovered = found;
        if let Some(ref pending) = self.pending_remove
            && !self.discovered.contains(pending)
        {
            self.pending_remove = None;
        }
        self.last_scan = Some(Instant::now());
    }

    fn ensure_gm_fallback_preloaded(&self) {
        let active_is_gm = self
            .active_sf_path
            .as_ref()
            .and_then(|p| self.catalogs.get(p))
            .is_some_and(|c| c.is_gm);
        if !active_is_gm
            && let Some(gm_path) = self.discovered.iter().find(|p| self.catalogs.get(*p).is_some_and(|c| c.is_gm))
        {
            let _ = self.controller.preload_soundfont(gm_path);
        }
    }

    fn ensure_soundfont_checked(&mut self, settings: &Settings, prefs: &Prefs) {
        if !self.auto_checked {
            self.auto_checked = true;
            self.refresh_discovered(settings);
            if let Some(path) = &prefs.ambient_soundfont {
                match self.controller.load_soundfont(path) {
                    Ok(_) => self.active_sf_path = Some(path.clone()),
                    Err(e) => self.error = Some(format!("SoundFont couldn't be loaded: {e:#}")),
                }
            } else if let Some(first) = self
                .discovered
                .iter()
                .find(|p| self.catalogs.get(*p).is_some_and(|c| c.is_gm))
                .or_else(|| self.discovered.first())
                .cloned()
                && self.controller.load_soundfont(&first).is_ok()
            {
                self.active_sf_path = Some(first);
            }
            self.ensure_gm_fallback_preloaded();
            for (k, val) in &prefs.ambient_instruments {
                let Some(inst) = Instrument::from_key(k) else { continue };
                if val == "builtin" {
                    self.controller.set_instrument_route(inst, InstrumentRoute::Builtin);
                } else {
                    let p = PathBuf::from(val);
                    if let Ok(key) = self.controller.preload_soundfont(&p) {
                        self.controller.set_instrument_route(inst, InstrumentRoute::SoundFont(key));
                        self.instrument_paths[inst as usize] = Some(p);
                    }
                }
            }
            for (k, &[bank, patch]) in &prefs.ambient_presets {
                if let Some(inst) = Instrument::from_key(k) {
                    self.controller.set_instrument_preset(inst, Some((bank, patch)));
                }
            }
            if !prefs.ambient_nature_layers.is_empty() {
                let mut levels = [0.0f32; SoundLayer::COUNT];
                let mut any = false;
                for (k, &val) in &prefs.ambient_nature_layers {
                    if let Some(layer) = SoundLayer::from_key(k) {
                        let v = val.clamp(0.0, 1.0);
                        levels[layer as usize] = v;
                        if v > 0.0 {
                            any = true;
                        }
                    }
                }
                if any {
                    self.controller.set_sound_layers(levels);
                }
            }
            if prefs.ambient_nature_backdrop > 0.0 {
                self.controller.set_backdrop_level(prefs.ambient_nature_backdrop);
            }
            if server_configured(prefs) {
                let task = if prefs.ambient_auto_sync {
                    SyncTask::FullSync {
                        local_files: self.discovered.clone(),
                        local_mix: Self::build_mix(prefs),
                        dest_dir: settings.cache_dir.join("soundfonts"),
                        pull_mix: true,
                    }
                } else {
                    SyncTask::FetchOnly { pull_mix: false }
                };
                self.spawn_sync(None, prefs, task);
            }
        } else if self.last_scan.is_none_or(|t| t.elapsed() >= Duration::from_secs(3)) {
            self.refresh_discovered(settings);
        }
    }

    fn build_mix(prefs: &Prefs) -> ServerAmbientMix {
        ServerAmbientMix {
            default_sound_font: prefs
                .ambient_soundfont
                .as_ref()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned()),
            routes: prefs
                .ambient_instruments
                .iter()
                .map(|(k, v)| {
                    let clean = if v == "builtin" {
                        "builtin".to_string()
                    } else {
                        Path::new(v)
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| v.clone())
                    };
                    (k.clone(), clean)
                })
                .collect(),
            presets: prefs.ambient_presets.clone(),
            changed: 0,
        }
    }

    fn find_local_pack(&self, file_name: &str) -> Option<PathBuf> {
        self.discovered
            .iter()
            .find(|p| p.file_name().and_then(|n| n.to_str()) == Some(file_name))
            .cloned()
    }

    fn apply_server_mix(&mut self, mix: &ServerAmbientMix, settings: &Settings, prefs: &mut Prefs) {
        self.controller.clear_soundfont();
        self.instrument_paths = std::array::from_fn(|_| None);
        self.active_sf_path = None;
        prefs.ambient_soundfont = None;
        prefs.ambient_instruments.clear();
        prefs.ambient_presets.clear();

        if let Some(ref def_name) = mix.default_sound_font
            && let Some(path) = self.find_local_pack(def_name)
            && self.controller.load_soundfont(&path).is_ok()
        {
            self.use_soundfont = true;
            self.active_sf_path = Some(path.clone());
            self.controller.set_use_soundfont(true);
            prefs.ambient_soundfont = Some(path);
        }
        self.ensure_gm_fallback_preloaded();

        for (k, v) in &mix.routes {
            let Some(inst) = Instrument::from_key(k) else { continue };
            if v == "builtin" {
                self.controller.set_instrument_route(inst, InstrumentRoute::Builtin);
                prefs.ambient_instruments.insert(k.clone(), "builtin".into());
            } else if let Some(path) = self.find_local_pack(v)
                && let Ok(key) = self.controller.preload_soundfont(&path)
            {
                self.controller.set_instrument_route(inst, InstrumentRoute::SoundFont(key));
                self.instrument_paths[inst as usize] = Some(path.clone());
                prefs.ambient_instruments.insert(k.clone(), path.display().to_string());
            }
        }
        for (k, &[bank, patch]) in &mix.presets {
            if let Some(inst) = Instrument::from_key(k) {
                self.controller.set_instrument_preset(inst, Some((bank, patch)));
                prefs.ambient_presets.insert(k.clone(), [bank, patch]);
            }
        }
        let _ = prefs.save(settings);
    }

    fn maybe_auto_push_mix(&mut self, prefs: &Prefs) {
        if !prefs.ambient_auto_sync || !server_configured(prefs) {
            return;
        }
        if self.sync_busy {
            self.pending_mix_push = true;
        } else {
            self.spawn_sync(None, prefs, SyncTask::PushMix(Self::build_mix(prefs)));
        }
    }

    fn spawn_sync(&mut self, ctx: Option<egui::Context>, prefs: &Prefs, task: SyncTask) {
        let server_prefs = prefs.server.clone();
        let (tx, rx) = mpsc::channel();
        self.sync_busy = true;
        self.sync_rx = Some(rx);
        std::thread::spawn(move || {
            let outcome = Self::run_sync_task(&server_prefs, task);
            let _ = tx.send(outcome);
            if let Some(c) = ctx {
                c.request_repaint();
            }
        });
    }

    fn run_sync_task(server_prefs: &localbeat_core::config::ServerPrefs, task: SyncTask) -> SyncOutcome {
        let Some(sv) = Subsonic::new(server_prefs) else {
            return SyncOutcome::Error("Music server isn't configured".into());
        };
        let download_one = |name: &str, dest_dir: &Path| -> anyhow::Result<PathBuf> {
            std::fs::create_dir_all(dest_dir)?;
            let part = dest_dir.join(format!("{name}.part"));
            let dest = dest_dir.join(name);
            let mut reader = sv.download_soundfont(name)?;
            {
                let mut f = std::fs::File::create(&part)?;
                std::io::copy(&mut reader, &mut f)?;
                f.sync_all()?;
            }
            inspect_soundfont_file(&part)?;
            std::fs::rename(&part, &dest)?;
            Ok(dest)
        };
        match task {
            SyncTask::FetchOnly { pull_mix } => match sv.soundfonts() {
                Ok(sf) => SyncOutcome::Fetched {
                    packs: sf.packs,
                    mix: sf.mix,
                    pull_mix,
                    downloaded: Vec::new(),
                    notice: pull_mix.then(|| "Pulled SoundFont mix from server".into()),
                },
                Err(e) => SyncOutcome::Error(format!("Couldn't reach server SoundFonts: {e:#}")),
            },
            SyncTask::FullSync { local_files, local_mix, dest_dir, pull_mix } => {
                let sf = match sv.soundfonts() {
                    Ok(sf) => sf,
                    Err(e) => return SyncOutcome::Error(format!("Sync failed: {e:#}")),
                };
                let mut packs = sf.packs;
                let (uploaded_count, mut notes) = upload_missing(&sv, &local_files, &mut packs);
                let mut downloaded = Vec::new();
                for pack in &packs {
                    let has_local = local_files
                        .iter()
                        .any(|p| p.file_name().and_then(|n| n.to_str()) == Some(pack.name.as_str()));
                    if !has_local {
                        match download_one(&pack.name, &dest_dir) {
                            Ok(path) => downloaded.push(path),
                            Err(e) => notes.push(format!("{} not downloaded: {e:#}", pack.name)),
                        }
                    }
                }
                let mut mix = sf.mix;
                if mix.is_none()
                    && (local_mix.default_sound_font.is_some()
                        || !local_mix.routes.is_empty()
                        || !local_mix.presets.is_empty())
                    && let Ok(saved) = sv.save_ambient_mix(&local_mix)
                {
                    mix = Some(saved);
                }
                let msg = match (uploaded_count, downloaded.len()) {
                    (0, 0) => Some("SoundFonts synced with server".into()),
                    (u, d) => Some(format!("Synced with server ({u} uploaded, {d} downloaded)")),
                };
                SyncOutcome::Fetched {
                    packs,
                    mix,
                    pull_mix,
                    downloaded,
                    notice: with_notes(msg, &notes),
                }
            }
            SyncTask::UploadAndPush { files, mix } => {
                // Just imported: send them even if the server has a pack of that name.
                let (uploaded, notes) = upload_missing(&sv, &files, &mut Vec::new());
                if let Some(m) = mix
                    && let Err(e) = sv.save_ambient_mix(&m)
                {
                    return SyncOutcome::Error(format!("Saving server mix failed: {e:#}"));
                }
                match sv.soundfonts() {
                    Ok(sf) => SyncOutcome::Fetched {
                        packs: sf.packs,
                        mix: sf.mix,
                        pull_mix: false,
                        downloaded: Vec::new(),
                        notice: with_notes(
                            (uploaded > 0).then(|| format!("Uploaded {uploaded} SoundFont(s) to server")),
                            &notes,
                        ),
                    },
                    Err(e) => SyncOutcome::Error(format!("Sync refresh failed: {e:#}")),
                }
            }
            SyncTask::DownloadOne { name, dest_dir } => match download_one(&name, &dest_dir) {
                Ok(dest) => SyncOutcome::Fetched {
                    packs: sv.soundfonts().map(|s| s.packs).unwrap_or_default(),
                    mix: None,
                    pull_mix: false,
                    downloaded: vec![dest],
                    notice: Some(format!("Downloaded {name} from server")),
                },
                Err(e) => SyncOutcome::Error(format!("Download {name} failed: {e:#}")),
            },
            SyncTask::PushMix(mix) => match sv.save_ambient_mix(&mix) {
                Ok(saved) => SyncOutcome::MixSaved {
                    mix: saved,
                    notice: Some("Saved SoundFont mix to server".into()),
                },
                Err(e) => SyncOutcome::Error(format!("Couldn't save mix to server: {e:#}")),
            },
            SyncTask::DeletePack(name) => {
                if let Err(e) = sv.delete_soundfont(&name) {
                    return SyncOutcome::Error(format!("Server delete {name} failed: {e:#}"));
                }
                let packs = sv.soundfonts().map(|s| s.packs).unwrap_or_default();
                SyncOutcome::PackDeleted {
                    packs,
                    notice: format!("Removed {name} from server"),
                }
            }
        }
    }

    fn poll_sync(&mut self, ctx: &egui::Context, settings: &Settings, prefs: &mut Prefs) {
        let outcome = match self.sync_rx.as_ref().map(|rx| rx.try_recv()) {
            Some(Ok(o)) => Some(o),
            Some(Err(mpsc::TryRecvError::Disconnected)) => {
                self.sync_busy = false;
                self.sync_rx = None;
                None
            }
            _ => None,
        };
        let Some(outcome) = outcome else { return };
        self.sync_busy = false;
        self.sync_rx = None;

        match outcome {
            SyncOutcome::Fetched { packs, mix, pull_mix, downloaded, notice } => {
                self.server_packs = packs;
                if let Some(ref m) = mix {
                    self.server_mix = Some(m.clone());
                }
                if !downloaded.is_empty() {
                    self.refresh_discovered(settings);
                    self.ensure_gm_fallback_preloaded();
                }
                if pull_mix && let Some(m) = mix {
                    self.apply_server_mix(&m, settings, prefs);
                }
                if let Some(msg) = notice {
                    self.notice = Some(msg);
                }
            }
            SyncOutcome::MixSaved { mix, notice } => {
                self.server_mix = Some(mix);
                if let Some(msg) = notice {
                    self.notice = Some(msg);
                }
            }
            SyncOutcome::PackDeleted { packs, notice } => {
                self.server_packs = packs;
                self.notice = Some(notice);
            }
            SyncOutcome::Error(err) => {
                self.error = Some(err);
            }
        }

        if self.pending_mix_push && !self.sync_busy && prefs.ambient_auto_sync && server_configured(prefs) {
            self.pending_mix_push = false;
            self.spawn_sync(Some(ctx.clone()), prefs, SyncTask::PushMix(Self::build_mix(prefs)));
        }
    }

    fn start_stream(&self, player: &Arc<Player>) {
        let engine = self.controller.engine();
        player.play_live(Box::new(AmbientLiveSource {
            ctrl: self.controller.clone(),
            engine,
        }));
    }

    fn clear_default_routed_presets(&self, prefs: &mut Prefs) {
        for inst in Instrument::ALL {
            if self.controller.instrument_route(inst) == InstrumentRoute::Default {
                self.controller.set_instrument_preset(inst, None);
                prefs.ambient_presets.remove(inst.key());
            }
        }
    }

    fn load_sf2(&mut self, path: &Path, settings: &Settings, prefs: &mut Prefs) {
        match self.controller.load_soundfont(path) {
            Ok(_) => {
                self.error = None;
                self.use_soundfont = true;
                self.active_sf_path = Some(path.to_path_buf());
                self.controller.set_use_soundfont(true);
                self.clear_default_routed_presets(prefs);
                prefs.ambient_soundfont = Some(path.to_path_buf());
                if let Err(e) = prefs.save(settings) {
                    self.error = Some(format!("Loaded SoundFont, but couldn't save preference: {e:#}"));
                }
                self.maybe_auto_push_mix(prefs);
            }
            Err(e) => {
                self.error = Some(format!("Couldn't load SoundFont: {e:#}"));
            }
        }
    }

    fn remove_sf2(&mut self, path: &Path, settings: &Settings, prefs: &mut Prefs) {
        let key = path.file_name().map(|n| n.to_string_lossy().into_owned());
        if let Some(k) = &key {
            self.controller.unload_soundfont(k);
        }
        if let Err(e) = remove_soundfont(path, &[&settings.cache_dir, &settings.config_dir]) {
            self.error = Some(format!("Couldn't remove SoundFont: {e:#}"));
            self.pending_remove = None;
            self.refresh_discovered(settings);
            return;
        }
        for inst in Instrument::ALL {
            let idx = inst as usize;
            if self.instrument_paths[idx].as_deref() == Some(path)
                || prefs
                    .ambient_instruments
                    .get(inst.key())
                    .is_some_and(|v| Path::new(v) == path)
            {
                self.instrument_paths[idx] = None;
                self.controller.set_instrument_route(inst, InstrumentRoute::Default);
                self.controller.set_instrument_preset(inst, None);
                prefs.ambient_instruments.remove(inst.key());
                prefs.ambient_presets.remove(inst.key());
            }
        }
        let was_active = self.active_sf_path.as_deref() == Some(path);
        if was_active {
            self.active_sf_path = None;
            self.clear_default_routed_presets(prefs);
            prefs.ambient_soundfont = None;
        }
        self.pending_remove = None;
        self.error = None;
        self.refresh_discovered(settings);
        if was_active {
            let fallback = self
                .discovered
                .iter()
                .find(|p| self.catalogs.get(*p).is_some_and(|c| c.is_gm))
                .or_else(|| self.discovered.first())
                .cloned();
            if let Some(fb) = fallback {
                self.load_sf2(&fb, settings, prefs);
                self.ensure_gm_fallback_preloaded();
            } else {
                self.controller.set_default_soundfont(None);
                let _ = prefs.save(settings);
            }
        } else {
            let _ = prefs.save(settings);
        }
        self.notice = Some(format!("Removed {}", sf_label(path)));
    }

    /// Validates and copies `.sf2` files into Studio's soundfonts folder, preloading them
    /// and automatically routing specialized/solo SoundFonts to their detected instruments.
    pub fn import_paths(&mut self, paths: Vec<PathBuf>, settings: &Settings, prefs: &mut Prefs) -> Vec<String> {
        let mut logs = Vec::new();
        let mut errors = Vec::new();
        let mut imported = Vec::new();
        for src in paths {
            match import_soundfont(&src, &settings.cache_dir) {
                Ok(dest) => {
                    if let Err(e) = self.controller.preload_soundfont(&dest) {
                        errors.push(format!("{}: {e:#}", src.display()));
                    } else {
                        logs.push(format!("SoundFont imported: {}", dest.display()));
                        imported.push(dest);
                    }
                }
                Err(e) => errors.push(format!("{}: {e:#}", src.display())),
            }
        }
        self.refresh_discovered(settings);
        self.ensure_gm_fallback_preloaded();

        let mut notices = Vec::new();
        for dest in &imported {
            let label = sf_label(dest);
            let cat = self.catalogs.get(dest).cloned();
            let has_gm_available = self
                .active_sf_path
                .as_ref()
                .and_then(|p| self.catalogs.get(p))
                .is_some_and(|c| c.is_gm)
                || self.discovered.iter().any(|p| p != dest && self.catalogs.get(p).is_some_and(|c| c.is_gm));

            if let Some(cat) = cat {
                let matched_insts: Vec<Instrument> = Instrument::ALL
                    .into_iter()
                    .filter(|&inst| cat.matched_for(inst).is_some())
                    .collect();
                if !cat.is_gm && !matched_insts.is_empty() && (self.active_sf_path.is_some() || has_gm_available) {
                    if self.active_sf_path.is_none()
                        && let Some(gm_path) = self.discovered.iter().find(|p| self.catalogs.get(*p).is_some_and(|c| c.is_gm)).cloned()
                    {
                        self.load_sf2(&gm_path, settings, prefs);
                    }
                    for &inst in &matched_insts {
                        self.set_route(inst, Some(dest), false, settings, prefs);
                    }
                    let mut routed: Vec<&str> = Vec::new();
                    for inst in &matched_insts {
                        if !routed.contains(&inst.label()) {
                            routed.push(inst.label());
                        }
                    }
                    notices.push(format!("Imported {label} ({}) · auto-routed to {}", cat.short_tag(), routed.join(", ")));
                    continue;
                }
                if self.active_sf_path.is_none() || (imported.len() == 1 && cat.is_gm) {
                    self.load_sf2(dest, settings, prefs);
                }
                notices.push(format!("Imported {label} ({})", cat.short_tag()));
            } else {
                if self.active_sf_path.is_none() || imported.len() == 1 {
                    self.load_sf2(dest, settings, prefs);
                }
                notices.push(format!("Imported {label}"));
            }
        }
        if !notices.is_empty() {
            self.notice = Some(notices.join(" · "));
        }
        if !errors.is_empty() {
            self.error = Some(format!("Couldn't import SoundFont: {}", errors.join("; ")));
        }
        if !imported.is_empty() && prefs.ambient_auto_sync && server_configured(prefs) {
            self.spawn_sync(
                None,
                prefs,
                SyncTask::UploadAndPush {
                    files: imported,
                    mix: Some(Self::build_mix(prefs)),
                },
            );
        }
        logs
    }

    fn set_route(&mut self, inst: Instrument, choice: Option<&Path>, builtin: bool, settings: &Settings, prefs: &mut Prefs) {
        let idx = inst as usize;
        let prev_route = self.controller.instrument_route(inst);
        if builtin {
            self.controller.set_instrument_route(inst, InstrumentRoute::Builtin);
            self.instrument_paths[idx] = None;
            prefs.ambient_instruments.insert(inst.key().into(), "builtin".into());
        } else if let Some(path) = choice {
            match self.controller.preload_soundfont(path) {
                Ok(key) => {
                    self.error = None;
                    self.controller.set_instrument_route(inst, InstrumentRoute::SoundFont(key));
                    self.instrument_paths[idx] = Some(path.to_path_buf());
                    prefs.ambient_instruments.insert(inst.key().into(), path.display().to_string());
                }
                Err(e) => {
                    self.error = Some(format!("Couldn't load SoundFont: {e:#}"));
                    return;
                }
            }
        } else {
            self.controller.set_instrument_route(inst, InstrumentRoute::Default);
            self.instrument_paths[idx] = None;
            prefs.ambient_instruments.remove(inst.key());
        }
        if self.controller.instrument_route(inst) != prev_route {
            self.controller.set_instrument_preset(inst, None);
            prefs.ambient_presets.remove(inst.key());
        }
        if let Err(e) = prefs.save(settings) {
            self.error = Some(format!("Couldn't save SoundFont mix: {e:#}"));
        }
        self.maybe_auto_push_mix(prefs);
    }

    fn set_preset(&mut self, inst: Instrument, choice: Option<(i32, i32)>, settings: &Settings, prefs: &mut Prefs) {
        self.controller.set_instrument_preset(inst, choice);
        match choice {
            Some((bank, patch)) => {
                prefs.ambient_presets.insert(inst.key().into(), [bank, patch]);
            }
            None => {
                prefs.ambient_presets.remove(inst.key());
            }
        }
        if let Err(e) = prefs.save(settings) {
            self.error = Some(format!("Couldn't save preset selection: {e:#}"));
        }
        self.maybe_auto_push_mix(prefs);
    }

    fn save_nature_prefs(&mut self, settings: &Settings, prefs: &mut Prefs) {
        let levels = self.controller.sound_layers();
        prefs.ambient_nature_layers.clear();
        for layer in SoundLayer::ALL {
            let v = levels[layer as usize];
            if v > 0.005 {
                prefs.ambient_nature_layers.insert(layer.key().into(), v);
            }
        }
        prefs.ambient_nature_backdrop = self.controller.backdrop_level();
        if let Err(e) = prefs.save(settings) {
            self.error = Some(format!("Couldn't save soundscape settings: {e:#}"));
        }
    }

    fn nature_layer_rows(
        &mut self,
        ui: &mut egui::Ui,
        layers: &[SoundLayer],
        id_prefix: &str,
        settings: &Settings,
        prefs: &mut Prefs,
    ) {
        let p = theme::pal(ui);
        let levels = self.controller.sound_layers();
        egui::Grid::new(id_prefix).num_columns(3).spacing([12.0, 6.0]).show(ui, |ui| {
            for &layer in layers {
                let cur = levels[layer as usize];
                let active = cur > 0.005;
                let toggle_kind = if active { Kind::Primary } else { Kind::Secondary };
                let btn = theme::button(ui, None, layer.label(), toggle_kind)
                    .on_hover_text(format!("{}\nClick to toggle On/Off", layer.description()));
                if btn.clicked() {
                    let next = if active { 0.0 } else { 0.75 };
                    self.controller.set_sound_layer(layer, next);
                    self.save_nature_prefs(settings, prefs);
                }

                let mut val = cur;
                let slider_w = (ui.available_width() - 56.0).clamp(140.0, 440.0);
                let resp = ui.add_sized(
                    [slider_w, 22.0],
                    egui::Slider::new(&mut val, 0.0..=1.0).show_value(false),
                );
                if resp.changed() {
                    self.controller.set_sound_layer(layer, val);
                }
                if resp.drag_stopped() || (resp.changed() && !resp.dragged()) {
                    self.save_nature_prefs(settings, prefs);
                }

                let pct_text = if val > 0.005 {
                    format!("{:.0}%", val * 100.0)
                } else {
                    "Off".to_string()
                };
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.set_min_width(42.0);
                    ui.label(RichText::new(pct_text).color(if active { p.text } else { p.faint }));
                });
                ui.end_row();
            }
        });
    }

    fn nature_mixer_ui(&mut self, ui: &mut egui::Ui, settings: &Settings, prefs: &mut Prefs) {
        let p = theme::pal(ui);
        let summary = self.controller.soundscape_summary();
        let active_preset = self.controller.active_soundscape_preset();
        let any_active = self.controller.sound_layers().iter().any(|&v| v > 0.005);

        theme::section_label(ui, "Soundscapes & noise mixer");
        ui.add_space(6.0);
        theme::card(ui).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(format!("Active: {summary}")).font(theme::medium(14.5)).color(p.text));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(any_active, |ui: &mut egui::Ui| theme::button(ui, None, "Clear", Kind::Secondary))
                        .on_hover_text("Silence all sound layers")
                        .clicked()
                    {
                        self.controller.set_sound_layers([0.0; SoundLayer::COUNT]);
                        self.save_nature_prefs(settings, prefs);
                    }
                    if theme::button(ui, Some(Icon::Refresh), "Reset", Kind::Secondary)
                        .on_hover_text("Reset to the default Ocean Waves soundscape")
                        .clicked()
                    {
                        self.controller.apply_soundscape_preset(SoundscapePreset::OceanWaves);
                        self.save_nature_prefs(settings, prefs);
                    }
                });
            });

            ui.add_space(8.0);
            ui.label(RichText::new("Presets").small().color(p.dim));
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                for preset in SoundscapePreset::ALL {
                    let kind = if active_preset == Some(preset) { Kind::Primary } else { Kind::Secondary };
                    if theme::button(ui, None, preset.label(), kind).clicked() {
                        self.controller.apply_soundscape_preset(preset);
                        self.save_nature_prefs(settings, prefs);
                    }
                }
            });

            ui.add_space(12.0);
            ui.label(RichText::new("Nature sounds").small().color(p.dim));
            ui.add_space(4.0);
            self.nature_layer_rows(ui, &SoundLayer::NATURE, "ambient-nature-layers", settings, prefs);

            ui.add_space(12.0);
            ui.label(RichText::new("Colored noise").small().color(p.dim));
            ui.add_space(4.0);
            self.nature_layer_rows(ui, &SoundLayer::NOISE, "ambient-noise-layers", settings, prefs);

            ui.add_space(6.0);
            ui.label(
                RichText::new("Blend multiple layers freely — Intensity shapes brightness, storm activity, and wind energy.")
                    .small()
                    .color(p.faint),
            );
        });
    }

    fn backdrop_card_ui(&mut self, ui: &mut egui::Ui, settings: &Settings, prefs: &mut Prefs) {
        const BACKDROP_PRESETS: [SoundscapePreset; 12] = [
            SoundscapePreset::OceanWaves,
            SoundscapePreset::SteadyRain,
            SoundscapePreset::RainOnRoof,
            SoundscapePreset::IndoorStorm,
            SoundscapePreset::TinRoofRain,
            SoundscapePreset::Thunderstorm,
            SoundscapePreset::ForestBreeze,
            SoundscapePreset::MountainStream,
            SoundscapePreset::CozyFireplace,
            SoundscapePreset::PinkNoise,
            SoundscapePreset::BrownNoise,
            SoundscapePreset::WhiteNoise,
        ];

        let p = theme::pal(ui);
        let bd = self.controller.backdrop_level();
        let summary = self.controller.soundscape_summary();
        let active_preset = self.controller.active_soundscape_preset();
        let header_status = if bd <= 0.005 {
            "Off".to_string()
        } else {
            format!("{summary} · {:.0}%", bd * 100.0)
        };

        theme::section_label(ui, "Nature & Noise backdrop (optional)");
        ui.add_space(6.0);
        theme::card(ui).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(header_status).font(theme::medium(14.5)).color(p.text));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if theme::button(ui, None, "Open full mixer", Kind::Secondary).clicked() {
                        self.genre = Genre::Nature;
                        self.controller.set_genre(Genre::Nature);
                    }
                });
            });

            ui.add_space(6.0);
            let mut val = bd;
            let slider = egui::Slider::new(&mut val, 0.0..=1.0).show_value(false);
            let resp = ui.add_sized([ui.available_width().min(520.0), 22.0], slider);
            if resp.changed() {
                self.controller.set_backdrop_level(val);
            }
            if resp.drag_stopped() || (resp.changed() && !resp.dragged()) {
                self.save_nature_prefs(settings, prefs);
            }

            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                let off_kind = if bd <= 0.005 { Kind::Primary } else { Kind::Secondary };
                if theme::button(ui, None, "Off", off_kind).clicked() {
                    self.controller.set_backdrop_level(0.0);
                    self.save_nature_prefs(settings, prefs);
                }
                for preset in BACKDROP_PRESETS {
                    let is_active = bd > 0.005 && active_preset == Some(preset);
                    let kind = if is_active { Kind::Primary } else { Kind::Secondary };
                    if theme::button(ui, None, preset.label(), kind).clicked() {
                        self.controller.apply_soundscape_preset(preset);
                        if bd <= 0.005 {
                            self.controller.set_backdrop_level(0.35);
                        }
                        self.save_nature_prefs(settings, prefs);
                    }
                }
            });
        });
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, settings: &Settings, prefs: &mut Prefs, player: &Arc<Player>) {
        self.poll_sync(ui.ctx(), settings, prefs);
        self.ensure_soundfont_checked(settings, prefs);
        let p = theme::pal(ui);
        let ps = player.status();
        let is_live = ps.live.is_some();
        let live_playing = is_live && ps.state == State::Playing;
        let status = self.controller.status();

        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            ui.set_max_width(860.0);

            if let Some(err) = self.error.clone() {
                theme::card(ui).stroke(Stroke::new(1.0, theme::ERR)).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(&err).color(theme::ERR));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if theme::button(ui, None, "Dismiss", Kind::Secondary).clicked() {
                                self.error = None;
                            }
                        });
                    });
                });
                ui.add_space(10.0);
            }
            if let Some(note) = self.notice.clone() {
                theme::card(ui).stroke(Stroke::new(1.0, theme::SAGE)).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(&note).color(p.text));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if theme::button(ui, None, "Dismiss", Kind::Secondary).clicked() {
                                self.notice = None;
                            }
                        });
                    });
                });
                ui.add_space(10.0);
            }

            // 1. Transport & Live Status
            theme::card(ui).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    let play_label = if live_playing {
                        "Pause"
                    } else if is_live && ps.state == State::Paused {
                        "Resume"
                    } else {
                        "Play stream"
                    };
                    let play_icon = if live_playing { Icon::Pause } else { Icon::Play };
                    if theme::button(ui, Some(play_icon), play_label, Kind::Primary).clicked() {
                        if is_live {
                            player.toggle();
                        } else {
                            self.start_stream(player);
                        }
                    }
                    if is_live && theme::button(ui, Some(Icon::Stop), "Stop", Kind::Secondary).clicked() {
                        player.stop();
                    }
                    let var_tip = if self.genre == Genre::Nature {
                        "Crossfade into fresh wave, rain, and wind patterns"
                    } else {
                        "Crossfade into a fresh key, progression and motif"
                    };
                    if theme::button(ui, Some(Icon::Refresh), "New variation", Kind::Secondary)
                        .on_hover_text(var_tip)
                        .clicked()
                    {
                        self.controller.next_variation();
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if theme::button(ui, Some(Icon::Explore), "Visualizer", Kind::Secondary)
                            .on_hover_text("Open the Listening Room visualizer for the live stream")
                            .clicked()
                        {
                            if !is_live {
                                self.start_stream(player);
                            }
                            self.open_visualizer = true;
                        }
                    });
                });

                ui.add_space(10.0);
                ui.horizontal_wrapped(|ui| {
                    if live_playing {
                        theme::badge(ui, "Live", theme::OK);
                    } else if is_live {
                        theme::badge(ui, "Paused", theme::WARN);
                    } else {
                        theme::badge(ui, "Ready", p.dim);
                    }
                    theme::badge(ui, &status.key_name, theme::ACCENT);
                    if status.bpm > 0.0 {
                        theme::badge(ui, &format!("{:.0} BPM", status.bpm), p.dim);
                    }
                    theme::badge(ui, status.section, p.dim);
                    theme::badge(ui, &status.sound_engine, theme::SAGE);
                });
            });

            ui.add_space(14.0);
            theme::section_label(ui, "Genre");
            ui.add_space(6.0);

            // 2. Genre Selector Cards (2x2 musical genres + full-width Nature & Noise)
            let gap = 12.0;
            let avail = ui.available_width();
            let per_row = 2;
            for row in Genre::ALL.chunks(per_row) {
                let card_w = ((avail - gap * (row.len() - 1) as f32) / row.len() as f32).max(200.0);
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    for &g in row {
                        let selected = self.genre == g;
                        let fill = if selected { p.card_hover } else { p.card };
                        let stroke = Stroke::new(if selected { 1.5 } else { 1.0 }, if selected { theme::ACCENT } else { p.line });
                        let resp = egui::Frame::new()
                            .fill(fill)
                            .stroke(stroke)
                            .corner_radius(12.0)
                            .inner_margin(egui::Margin::same(14))
                            .show(ui, |ui| {
                                ui.set_width(card_w - 28.0);
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new(g.label()).font(theme::bold(17.0)).color(p.text));
                                    if selected {
                                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                            theme::badge(ui, "Selected", theme::ACCENT);
                                        });
                                    }
                                });
                                ui.add_space(4.0);
                                ui.label(RichText::new(g.description()).color(p.dim));
                            })
                            .response
                            .interact(egui::Sense::click());
                        if resp.hovered() {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        if resp.clicked() && self.genre != g {
                            self.genre = g;
                            self.controller.set_genre(g);
                        }
                    }
                });
                ui.add_space(6.0);
            }

            ui.add_space(14.0);
            theme::section_label(ui, "Intensity");
            ui.add_space(6.0);

            // 3. Intensity Slider & Quick Presets
            theme::card(ui).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(RichText::new(status.intensity_label).font(theme::bold(16.0)).color(p.text));
                    ui.label(RichText::new(format!("({:.0}%)", self.intensity * 100.0)).color(p.dim));
                });
                ui.add_space(6.0);
                let mut val = self.intensity;
                let slider = egui::Slider::new(&mut val, 0.0..=1.0).show_value(false);
                if ui.add_sized([ui.available_width().min(520.0), 24.0], slider).changed() {
                    self.intensity = val;
                    self.controller.set_intensity(val);
                }
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    let presets = if self.genre == Genre::Nature {
                        [("Soft", 0.15), ("Calm", 0.35), ("Natural", 0.55), ("Lively", 0.75), ("Full", 0.92)]
                    } else {
                        [("Ambient", 0.15), ("Calm", 0.35), ("Steady", 0.55), ("Driving", 0.75), ("Energized", 0.92)]
                    };
                    for (name, preset) in presets {
                        let active = (self.intensity - preset).abs() < 0.04;
                        let kind = if active { Kind::Primary } else { Kind::Secondary };
                        if theme::button(ui, None, name, kind).clicked() {
                            self.intensity = preset;
                            self.controller.set_intensity(preset);
                        }
                    }
                });
                ui.add_space(8.0);
                ui.label(RichText::new(self.genre.intensity_hint(self.intensity)).color(p.dim));
            });

            ui.add_space(14.0);
            if self.genre == Genre::Nature {
                self.nature_mixer_ui(ui, settings, prefs);
                return;
            }
            theme::section_label(ui, &format!("SoundFonts & instrument mix ({})", self.genre.label()));
            ui.add_space(6.0);

            // 4. Multi-SoundFont Importer, Default Switcher, and Per-Instrument Mixer
            theme::card(ui).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(format!("Active: {}", status.sound_engine)).font(theme::medium(14.5)).color(p.text));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if theme::button(ui, Some(Icon::Refresh), "Rescan", Kind::Secondary)
                            .on_hover_text("Scan soundfonts folders for newly added .sf2 files")
                            .clicked()
                        {
                            self.refresh_discovered(settings);
                        }
                        let import_kind = if self.discovered.is_empty() { Kind::Primary } else { Kind::Secondary };
                        if theme::button(ui, Some(Icon::Plus), "Import .sf2…", import_kind)
                            .on_hover_text("Copy one or more .sf2 files into Studio's soundfonts library")
                            .clicked()
                            && let Some(paths) = rfd::FileDialog::new()
                                .set_title("Import SoundFont files (.sf2)")
                                .add_filter("SoundFont", &["sf2"])
                                .pick_files()
                        {
                            let _ = self.import_paths(paths, settings, prefs);
                        }
                    });
                });

                ui.add_space(8.0);
                ui.label(RichText::new("Default sound").small().color(p.dim));
                ui.add_space(4.0);
                let paths = self.discovered.clone();
                ui.horizontal_wrapped(|ui| {
                    let builtin_active = !self.use_soundfont || self.active_sf_path.is_none();
                    if theme::button(ui, None, "Built-in Synth", if builtin_active { Kind::Primary } else { Kind::Secondary }).clicked() && !builtin_active {
                        self.active_sf_path = None;
                        self.controller.set_default_soundfont(None);
                        self.clear_default_routed_presets(prefs);
                        prefs.ambient_soundfont = None;
                        let _ = prefs.save(settings);
                        self.maybe_auto_push_mix(prefs);
                    }
                    for path in &paths {
                        let name = sf_label(path);
                        let (label, tip) = match self.catalogs.get(path) {
                            Some(c) => (format!("{name} · {}", c.short_tag()), format!("{name}\n{}", c.summary())),
                            None => (name.clone(), name.clone()),
                        };
                        let is_active = self.use_soundfont && self.active_sf_path.as_ref() == Some(path);
                        let (btn, remove_clicked) = theme::removable_pill(
                            ui,
                            ("sf-pill", path),
                            &label,
                            is_active,
                            Some(&tip),
                            &format!("Remove {name} from Studio's library"),
                        );
                        if btn.clicked() && !is_active {
                            self.load_sf2(path, settings, prefs);
                            self.ensure_gm_fallback_preloaded();
                        }
                        btn.context_menu(|ui| {
                            if ui.button("Remove from library…").clicked() {
                                self.pending_remove = Some(path.clone());
                                ui.close();
                            }
                        });
                        if remove_clicked {
                            self.pending_remove = Some(path.clone());
                            self.remove_from_server = false;
                        }
                    }
                });
                if let Some(target) = self.pending_remove.clone() {
                    ui.add_space(8.0);
                    let size_str = std::fs::metadata(&target)
                        .ok()
                        .map(|m| format!(" ({:.1} MB)", m.len() as f64 / (1024.0 * 1024.0)))
                        .unwrap_or_default();
                    let target_name = target.file_name().and_then(|n| n.to_str()).map(String::from);
                    let on_server = server_configured(prefs)
                        && target_name
                            .as_deref()
                            .is_some_and(|n| self.server_packs.iter().any(|sp| sp.name == n));
                    theme::card(ui)
                        .stroke(Stroke::new(1.0, theme::ERR))
                        .inner_margin(egui::Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    RichText::new(format!(
                                        "Remove {}{size_str} from Studio's soundfonts folder?",
                                        sf_label(&target)
                                    ))
                                    .color(p.text),
                                );
                                if on_server {
                                    ui.checkbox(&mut self.remove_from_server, "Also remove from server");
                                }
                                if theme::button(ui, None, "Cancel", Kind::Secondary).clicked() {
                                    self.pending_remove = None;
                                }
                                if theme::button(ui, Some(Icon::Cross), "Remove", Kind::Danger).clicked() {
                                    let delete_remote = self.remove_from_server && on_server;
                                    self.remove_sf2(&target, settings, prefs);
                                    if delete_remote && let Some(name) = target_name {
                                        self.spawn_sync(Some(ui.ctx().clone()), prefs, SyncTask::DeletePack(name));
                                    }
                                }
                            });
                        });
                }

                if server_configured(prefs) {
                    ui.add_space(10.0);
                    ui.horizontal_wrapped(|ui| {
                        let sync_label = if self.sync_busy { "Syncing…" } else { "Sync with server" };
                        if ui.add_enabled(!self.sync_busy, |ui: &mut egui::Ui| theme::button(ui, Some(Icon::Refresh), sync_label, Kind::Secondary)).clicked() {
                            self.spawn_sync(
                                Some(ui.ctx().clone()),
                                prefs,
                                SyncTask::FullSync {
                                    local_files: self.discovered.clone(),
                                    local_mix: Self::build_mix(prefs),
                                    dest_dir: settings.cache_dir.join("soundfonts"),
                                    pull_mix: false,
                                },
                            );
                        }
                        if ui.add_enabled(!self.sync_busy, |ui: &mut egui::Ui| theme::button(ui, None, "Push mix", Kind::Secondary)).clicked() {
                            self.spawn_sync(Some(ui.ctx().clone()), prefs, SyncTask::PushMix(Self::build_mix(prefs)));
                        }
                        if ui.add_enabled(!self.sync_busy, |ui: &mut egui::Ui| theme::button(ui, None, "Pull mix", Kind::Secondary)).clicked() {
                            self.spawn_sync(Some(ui.ctx().clone()), prefs, SyncTask::FetchOnly { pull_mix: true });
                        }
                        if ui.checkbox(&mut prefs.ambient_auto_sync, "Auto-sync").changed() {
                            let _ = prefs.save(settings);
                            if prefs.ambient_auto_sync && !self.sync_busy {
                                self.spawn_sync(
                                    Some(ui.ctx().clone()),
                                    prefs,
                                    SyncTask::FullSync {
                                        local_files: self.discovered.clone(),
                                        local_mix: Self::build_mix(prefs),
                                        dest_dir: settings.cache_dir.join("soundfonts"),
                                        pull_mix: true,
                                    },
                                );
                            }
                        }
                    });
                    let missing_local: Vec<ServerSoundFontPack> = self
                        .server_packs
                        .iter()
                        .filter(|sp| self.find_local_pack(&sp.name).is_none())
                        .cloned()
                        .collect();
                    if !missing_local.is_empty() {
                        ui.add_space(6.0);
                        ui.label(RichText::new("On server (click to download)").small().color(p.dim));
                        ui.add_space(2.0);
                        ui.horizontal_wrapped(|ui| {
                            for sp in &missing_local {
                                let label = format!(
                                    "{} ({:.1} MB)",
                                    sp.name.trim_end_matches(".sf2").trim_end_matches(".SF2"),
                                    sp.size as f64 / (1024.0 * 1024.0)
                                );
                                if ui
                                    .add_enabled(!self.sync_busy, |ui: &mut egui::Ui| {
                                        theme::button(ui, Some(Icon::Plus), &label, Kind::Secondary)
                                    })
                                    .clicked()
                                {
                                    self.spawn_sync(
                                        Some(ui.ctx().clone()),
                                        prefs,
                                        SyncTask::DownloadOne {
                                            name: sp.name.clone(),
                                            dest_dir: settings.cache_dir.join("soundfonts"),
                                        },
                                    );
                                }
                            }
                        });
                    }
                }

                let genre_insts = self.genre.instruments();
                if genre_insts.is_empty() {
                    ui.add_space(10.0);
                    ui.label(
                        RichText::new("Electronic uses pure-Rust DSP synthesis — SoundFonts apply to Classical, Jazz & Rock.")
                            .small()
                            .color(p.dim),
                    );
                } else if !paths.is_empty() {
                    ui.add_space(10.0);
                    let any_override = genre_insts.iter().any(|&inst| {
                        self.controller.instrument_route(inst) != InstrumentRoute::Default
                            || self.controller.instrument_preset(inst).is_some()
                    });
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Mix instruments (layer multiple SoundFonts)").small().color(p.dim));
                        if any_override {
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if theme::button(ui, None, "Reset mix", Kind::Secondary).clicked() {
                                    for &inst in genre_insts {
                                        self.controller.set_instrument_route(inst, InstrumentRoute::Default);
                                        self.controller.set_instrument_preset(inst, None);
                                        self.instrument_paths[inst as usize] = None;
                                        prefs.ambient_instruments.remove(inst.key());
                                        prefs.ambient_presets.remove(inst.key());
                                    }
                                    let _ = prefs.save(settings);
                                    self.maybe_auto_push_mix(prefs);
                                }
                            });
                        }
                    });
                    ui.add_space(4.0);
                    let default_gm = paths.iter().find(|p| self.catalogs.get(*p).is_some_and(|c| c.is_gm));
                    egui::Grid::new("ambient-inst-mix").num_columns(3).spacing([14.0, 6.0]).show(ui, |ui| {
                        ui.label(RichText::new("Instrument").small().color(p.dim));
                        ui.label(RichText::new("SoundFont").small().color(p.dim));
                        ui.label(RichText::new("Preset").small().color(p.dim));
                        ui.end_row();
                        for &inst in genre_insts {
                            let route = self.controller.instrument_route(inst);
                            let default_resolved_path = self.active_sf_path.as_ref().and_then(|ap| {
                                match self.catalogs.get(ap) {
                                    Some(c) if c.is_gm || c.matched_for(inst).is_some() => Some(ap),
                                    Some(_) => default_gm,
                                    None => Some(ap),
                                }
                            });
                            let default_label = match default_resolved_path {
                                Some(p) => format!("Default ({})", sf_label(p)),
                                None => "Default (Built-in)".to_string(),
                            };
                            let (selected_text, active_preset_tip) = match &route {
                                InstrumentRoute::Default => {
                                    let tip = default_resolved_path
                                        .and_then(|p| self.catalogs.get(p))
                                        .and_then(|c| c.matched_for(inst))
                                        .map(|pr| format!("Auto preset: {}", pr.name))
                                        .unwrap_or_else(|| "Built-in pure-Rust DSP".into());
                                    (default_label.clone(), tip)
                                }
                                InstrumentRoute::Builtin => ("Built-in Synth".to_string(), "Built-in pure-Rust DSP".into()),
                                InstrumentRoute::SoundFont(k) => {
                                    let p_opt = self.instrument_paths[inst as usize].as_deref();
                                    let tip = p_opt
                                        .and_then(|p| self.catalogs.get(p))
                                        .and_then(|c| c.matched_for(inst))
                                        .map(|pr| format!("Auto preset: {}", pr.name))
                                        .unwrap_or_else(|| "Fallback preset (non-native match)".into());
                                    let name = p_opt.map(sf_label).unwrap_or_else(|| k.clone());
                                    (name, tip)
                                }
                            };
                            ui.label(RichText::new(inst.label()).color(p.text));
                            let mut native = Vec::new();
                            let mut others = Vec::new();
                            for path in &paths {
                                if let Some(pr) = self.catalogs.get(path).and_then(|c| c.matched_for(inst)) {
                                    native.push((path, pr.name.clone()));
                                } else {
                                    others.push(path);
                                }
                            }
                            let cb = egui::ComboBox::from_id_salt(("ambient-route", inst.key()))
                                .selected_text(selected_text)
                                .width(195.0)
                                .show_ui(ui, |ui| {
                                    if ui.selectable_label(route == InstrumentRoute::Default, &default_label).clicked() {
                                        self.set_route(inst, None, false, settings, prefs);
                                    }
                                    if ui.selectable_label(route == InstrumentRoute::Builtin, "Built-in Synth").clicked() {
                                        self.set_route(inst, None, true, settings, prefs);
                                    }
                                    for (path, preset_name) in native {
                                        let label = format!("{} — {}", sf_label(path), preset_name);
                                        let is_this = self.instrument_paths[inst as usize].as_ref() == Some(path)
                                            && matches!(route, InstrumentRoute::SoundFont(_));
                                        if ui.selectable_label(is_this, label).clicked() {
                                            self.set_route(inst, Some(path), false, settings, prefs);
                                        }
                                    }
                                    for path in others {
                                        let label = format!("{} (other)", sf_label(path));
                                        let is_this = self.instrument_paths[inst as usize].as_ref() == Some(path)
                                            && matches!(route, InstrumentRoute::SoundFont(_));
                                        if ui.selectable_label(is_this, label).clicked() {
                                            self.set_route(inst, Some(path), false, settings, prefs);
                                        }
                                    }
                                });
                            cb.response.on_hover_text(active_preset_tip);

                            let effective_sf_path = if !self.use_soundfont {
                                None
                            } else {
                                match self.controller.instrument_route(inst) {
                                    InstrumentRoute::Builtin => None,
                                    InstrumentRoute::SoundFont(_) => self.instrument_paths[inst as usize].as_ref(),
                                    InstrumentRoute::Default => self.active_sf_path.as_ref().and_then(|ap| {
                                        match self.catalogs.get(ap) {
                                            Some(c) if c.is_gm || c.matched_for(inst).is_some() => Some(ap),
                                            Some(_) => default_gm,
                                            None => Some(ap),
                                        }
                                    }),
                                }
                            };
                            let preset_data = effective_sf_path.and_then(|sp| self.catalogs.get(sp)).map(|cat| {
                                let (ab, ap) = cat.default_preset_for(inst);
                                let auto_name = cat
                                    .presets
                                    .iter()
                                    .find(|pr| pr.bank == ab && pr.patch == ap)
                                    .map(|pr| pr.name.as_str())
                                    .unwrap_or("Auto");
                                let auto_label = format!("Auto ({auto_name})");
                                let items: Vec<(i32, i32, String)> = cat
                                    .presets_for(inst)
                                    .into_iter()
                                    .map(|pr| (pr.bank, pr.patch, format_preset_label(pr.bank, pr.patch, &pr.name)))
                                    .collect();
                                (auto_label, items)
                            });
                            if let Some((auto_label, preset_items)) = preset_data {
                                let current_override = self.controller.instrument_preset(inst);
                                let preset_selected = match current_override {
                                    Some((ob, op)) => preset_items
                                        .iter()
                                        .find(|(b, pa, _)| *b == ob && *pa == op)
                                        .map(|(_, _, lbl)| lbl.clone())
                                        .unwrap_or_else(|| format_preset_label(ob, op, "Custom")),
                                    None => auto_label.clone(),
                                };
                                egui::ComboBox::from_id_salt(("ambient-preset", inst.key()))
                                    .selected_text(preset_selected)
                                    .width(235.0)
                                    .show_ui(ui, |ui| {
                                        if ui.selectable_label(current_override.is_none(), &auto_label).clicked() {
                                            self.set_preset(inst, None, settings, prefs);
                                        }
                                        for &(bank, patch, ref label) in &preset_items {
                                            let is_this = current_override == Some((bank, patch));
                                            if ui.selectable_label(is_this, label).clicked() {
                                                self.set_preset(inst, Some((bank, patch)), settings, prefs);
                                            }
                                        }
                                    });
                            } else {
                                ui.label(RichText::new("Built-in Synth").small().color(p.faint));
                            }
                            ui.end_row();
                        }
                    });
                }

                ui.add_space(6.0);
                ui.label(
                    RichText::new("Import one or more .sf2 files above — or drag & drop .sf2 files onto this window — to copy them into Studio's library.")
                        .small()
                        .color(p.faint),
                );
            });

            ui.add_space(14.0);
            self.backdrop_card_ui(ui, settings, prefs);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packs_over_the_server_limit_stay_here() {
        // Live HQ Natural SoundFont GM: 945,937,616 bytes.
        let note = upload_skip_reason("Live HQ.sf2", 945_937_616).unwrap();
        assert!(note.contains("945 MB") && note.contains("536 MB"), "{note}");
        assert!(upload_skip_reason("Orchestra.sf2", 490_325_936).is_none());
        assert!(upload_skip_reason("Exact.sf2", SERVER_MAX_SOUNDFONT_BYTES).is_none());
    }

    #[test]
    fn skipped_packs_follow_the_notice() {
        let notes = vec!["A stays".to_string(), "B not uploaded".to_string()];
        assert_eq!(
            with_notes(Some("Synced".into()), &notes).as_deref(),
            Some("Synced · A stays · B not uploaded")
        );
        assert_eq!(with_notes(None, &notes).as_deref(), Some("A stays · B not uploaded"));
        assert_eq!(with_notes(None, &[]), None);
    }
}
