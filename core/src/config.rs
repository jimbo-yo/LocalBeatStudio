//! Settings: where things go, and per-drive read offsets.
//!
//! Folder names match the shell scripts (`rip-cd` under the OS's config and
//! cache folders), so on Linux the existing offsets file is used as is.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

#[derive(Debug, Clone)]
pub struct Settings {
    /// FLAC library: `<flac_dir>/<Artist>/<Album>/...`.
    pub flac_dir: PathBuf,
    /// Phone (Opus) copies.
    pub phone_dir: PathBuf,
    /// Everything not ripped with LocalBeat Studio, as is (old AAC/MP3 libraries...):
    /// synced to the phone like the FLAC library, which wins for an album in both.
    pub misc_dir: PathBuf,
    /// Settings and the offsets file.
    pub config_dir: PathBuf,
    /// Rejected reads, logs.
    pub cache_dir: PathBuf,
    /// Preferred release country ("US"); None for no preference.
    pub country: Option<String>,
    /// Reads per track before giving up.
    pub reads: u32,
    /// FLAC compression level.
    pub compression: u32,
    /// Sectors read elsewhere before a re-read, to empty the drive cache.
    pub flush_sectors: u32,
    /// Opus bitrate for phone copies.
    pub opus_kbps: u32,
}

impl Settings {
    /// OS defaults; `FLAC_DIR`, `PHONE_DIR`, `MISC_DIR` and `COUNTRY` environment
    /// variables override, as in the scripts.
    pub fn load() -> Self {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
        let music = dirs::audio_dir().unwrap_or_else(|| home.join("Music"));
        let env_path = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
        let config_dir = dirs::config_dir().unwrap_or_else(|| home.join(".config")).join("rip-cd");
        // Folders chosen in Settings (localbeat.json "folders"); the
        // environment still wins.
        let chosen = Prefs::folders(&config_dir);
        Settings {
            flac_dir: env_path("FLAC_DIR").or(chosen.flac).unwrap_or_else(|| music.join("FLAC")),
            phone_dir: env_path("PHONE_DIR").unwrap_or_else(|| music.join("phone")),
            misc_dir: env_path("MISC_DIR").or(chosen.misc).unwrap_or_else(|| music.join("Miscellaneous")),
            config_dir,
            cache_dir: dirs::cache_dir().unwrap_or_else(|| home.join(".cache")).join("rip-cd"),
            country: match std::env::var("COUNTRY") {
                Ok(c) if c.is_empty() => None,
                Ok(c) => Some(c),
                Err(_) => Some("US".into()),
            },
            reads: 4,
            compression: 5,
            flush_sectors: 1000,
            opus_kbps: crate::phone_copy::DEFAULT_BITRATE_KBPS,
        }
    }

    pub fn offsets_file(&self) -> PathBuf {
        self.config_dir.join("offsets")
    }

    pub fn rejected_dir(&self) -> PathBuf {
        self.cache_dir.join("rejected")
    }
}

/// Choices made in the app (checkboxes), kept in `<config_dir>/localbeat.json`
/// (`ripshelf.json` before the rename, still read if the new one is missing).
#[derive(Debug, Clone, PartialEq)]
pub struct Prefs {
    /// Phone notification when a drive has waited this long for the next disc.
    pub notify_phone: bool,
    pub notify_after_secs: u64,
    /// Phone sync: USB (adb) rather than Wi-Fi (KDE Connect).
    pub phone_usb: bool,
    /// Phone sync: always leave this much free on the phone.
    pub reserve_gb: f64,
    /// The last free-space reading over USB: (total, free, music bytes,
    /// date), for estimating over Wi-Fi, which can't tell.
    pub last_space: Option<(u64, u64, u64, String)>,
    /// AcoustID application key, for identifying songs by sound (enrich).
    pub acoustid_key: String,
    /// The LocalBeat server that holds the library (docs/server-library.md).
    pub server: ServerPrefs,
    /// What the server approved this computer as (docs/joining.md). None on
    /// a new install; a settings file from before roles existed is an admin
    /// (it was set up by hand to rip).
    pub role: Option<crate::join::Role>,
    /// Library folders chosen in Settings (None: the OS's Music folder).
    pub folders: Folders,
    /// AI genre/mood/attribute enrichment API settings (docs/adr/0001-song-level-ai-enrichment.md).
    pub ai: AiPrefs,
    /// UI theme preference (System / Dark / Light).
    pub theme: ThemeMode,
    /// Optional `.sf2` SoundFont path for Background music synthesis.
    pub ambient_soundfont: Option<PathBuf>,
    /// Per-instrument SoundFont overrides for Background Classical (`"piano"`, `"strings"`, `"cello"`, `"harp"` -> `"builtin"` or `.sf2` path).
    pub ambient_instruments: BTreeMap<String, String>,
    /// Per-instrument SoundFont preset overrides (`instrument_key -> [bank, patch]`).
    pub ambient_presets: BTreeMap<String, [i32; 2]>,
    /// Sync SoundFonts & instrument mixes with the music server automatically.
    pub ambient_auto_sync: bool,
    /// Saved Nature & Noise soundscape layer mix (`layer_key -> 0.0..=1.0`).
    pub ambient_nature_layers: BTreeMap<String, f32>,
    /// Per-layer soundscape source overrides (`layer_key -> "dsp"` or custom sample path).
    pub ambient_nature_routes: BTreeMap<String, String>,
    /// Optional Nature & Noise backdrop mix level (`0.0..=1.0`) layered behind music genres.
    pub ambient_nature_backdrop: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemeMode {
    #[default]
    System,
    Dark,
    Light,
}

impl ThemeMode {
    pub const ALL: [ThemeMode; 3] = [ThemeMode::System, ThemeMode::Dark, ThemeMode::Light];

    pub fn label(self) -> &'static str {
        match self {
            ThemeMode::System => "Follow system",
            ThemeMode::Dark => "Dark",
            ThemeMode::Light => "Light",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            ThemeMode::System => "system",
            ThemeMode::Dark => "dark",
            ThemeMode::Light => "light",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "system" => Some(ThemeMode::System),
            "dark" => Some(ThemeMode::Dark),
            "light" => Some(ThemeMode::Light),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AiProviderKind {
    #[default]
    Gemini,
    Anthropic,
    OpenAiCompat,
}

impl AiProviderKind {
    pub const ALL: [AiProviderKind; 3] = [
        AiProviderKind::Gemini,
        AiProviderKind::Anthropic,
        AiProviderKind::OpenAiCompat,
    ];

    pub fn label(self) -> &'static str {
        match self {
            AiProviderKind::Gemini => "Google Gemini",
            AiProviderKind::Anthropic => "Anthropic Claude",
            AiProviderKind::OpenAiCompat => "OpenAI-compatible (OpenAI / Ollama / OpenRouter)",
        }
    }

    pub fn default_model(self) -> &'static str {
        match self {
            AiProviderKind::Gemini => "gemini-3.5-flash-lite",
            AiProviderKind::Anthropic => "claude-haiku-5-5",
            AiProviderKind::OpenAiCompat => "gpt-4o-mini",
        }
    }

    pub fn preset_models(self) -> &'static [&'static str] {
        match self {
            AiProviderKind::Gemini => &[
                "gemini-3.5-flash-lite",
                "gemini-3.5-flash",
                "gemini-3.8-flash",
                "gemini-3.1-flash-lite",
            ],
            AiProviderKind::Anthropic => &[
                "claude-haiku-5-5",
                "claude-sonnet-5-5",
                "claude-haiku-4-5-20251001",
                "claude-sonnet-4-6",
            ],
            AiProviderKind::OpenAiCompat => &["gpt-4o-mini", "gpt-5-mini", "llama3.1:8b"],
        }
    }

    pub fn default_base_url(self) -> &'static str {
        match self {
            AiProviderKind::OpenAiCompat => "https://api.openai.com/v1",
            _ => "",
        }
    }
}

/// Settings for automated song-level AI enrichment (saved in `localbeat.json`).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AiPrefs {
    #[serde(default)]
    pub provider: AiProviderKind,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub base_url: String,
    #[serde(default = "default_true")]
    pub auto_enrich_on_rip: bool,
    #[serde(default = "default_true")]
    pub auto_apply_high_confidence: bool,
}

fn default_true() -> bool {
    true
}

impl Default for AiPrefs {
    fn default() -> Self {
        AiPrefs {
            provider: AiProviderKind::Gemini,
            model: String::new(),
            api_key: String::new(),
            base_url: String::new(),
            auto_enrich_on_rip: true,
            auto_apply_high_confidence: true,
        }
    }
}

impl AiPrefs {
    /// True when an API provider is configured (an API key is set, or a local
    /// OpenAI-compatible base URL such as Ollama is configured).
    pub fn enabled(&self) -> bool {
        !self.api_key.trim().is_empty()
            || (self.provider == AiProviderKind::OpenAiCompat && !self.base_url.trim().is_empty())
    }

    pub fn effective_model(&self) -> &str {
        let m = self.model.trim();
        if m.is_empty() { self.provider.default_model() } else { m }
    }

    pub fn effective_base_url(&self) -> &str {
        let u = self.base_url.trim().trim_end_matches('/');
        if u.is_empty() { self.provider.default_base_url() } else { u }
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Folders {
    pub flac: Option<PathBuf>,
    pub misc: Option<PathBuf>,
}

/// Where rips go: the LocalBeat server, written with rsync over SSH from the
/// home network only. Empty `host` = no server (rips stay on this computer).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ServerPrefs {
    /// The server's address on the home network (`192.168.1.10`): SSH is
    /// only open there, which is what keeps writing to the home network.
    pub host: String,
    /// The SSH user that owns the music (`musicuser`).
    pub user: String,
    /// This computer's writer key (`~/.ssh/localbeat-studio`), limited on the
    /// server to rsync inside the music folder (LocalBeatServer
    /// `host/localbeat-writers`).
    pub key: String,
    /// The music server (`http://192.168.1.10:4533`), for asking it to scan
    /// after a push; with no login it finds new albums within 10 minutes.
    pub url: String,
    /// This computer's login on the music server.
    pub login: String,
    pub secret: String,
    /// Embedded userspace WireGuard tunnel config (docs/onboarding.md).
    /// `None` for a co-located local server on 127.0.0.1 (or legacy pre-onboarding configs).
    pub tunnel: Option<crate::join::EmbeddedTunnel>,
}

impl ServerPrefs {
    pub fn enabled(&self) -> bool {
        !self.host.is_empty() && !self.user.is_empty() && !self.key.is_empty()
    }

    /// True when talking directly to a co-located server on this computer
    /// (loopback URL, no WireGuard tunnel needed).
    pub fn is_local_loopback(&self) -> bool {
        if self.tunnel.is_some() {
            return false;
        }
        let host = self
            .url
            .trim()
            .strip_prefix("http://")
            .or_else(|| self.url.trim().strip_prefix("https://"))
            .unwrap_or("")
            .split('/')
            .next()
            .unwrap_or("");
        let host = if let Some(rest) = host.strip_prefix('[') {
            rest.split(']').next().unwrap_or("")
        } else {
            host.split(':').next().unwrap_or("")
        };
        matches!(host, "127.0.0.1" | "localhost" | "::1")
    }

    /// `key` with a leading `~/` expanded.
    pub fn key_path(&self) -> PathBuf {
        match self.key.strip_prefix("~/") {
            Some(rest) => dirs::home_dir().unwrap_or_default().join(rest),
            None => PathBuf::from(&self.key),
        }
    }
}

impl Default for Prefs {
    fn default() -> Self {
        Prefs {
            notify_phone: false,
            notify_after_secs: 60,
            phone_usb: true,
            reserve_gb: 5.0,
            last_space: None,
            acoustid_key: String::new(),
            server: ServerPrefs::default(),
            role: None,
            folders: Folders::default(),
            ai: AiPrefs::default(),
            theme: ThemeMode::default(),
            ambient_soundfont: None,
            ambient_instruments: BTreeMap::new(),
            ambient_presets: BTreeMap::new(),
            ambient_auto_sync: false,
            ambient_nature_layers: BTreeMap::new(),
            ambient_nature_routes: BTreeMap::new(),
            ambient_nature_backdrop: 0.0,
        }
    }
}

impl Prefs {
    fn file(s: &Settings) -> PathBuf {
        s.config_dir.join("localbeat.json")
    }

    /// The file's text: the current name, else the name before the rename
    /// to LocalBeat Studio (saving then writes the new one).
    fn text(s: &Settings) -> Option<String> {
        Self::text_in(&s.config_dir)
    }

    fn text_in(config_dir: &Path) -> Option<String> {
        std::fs::read_to_string(config_dir.join("localbeat.json"))
            .ok()
            .or_else(|| std::fs::read_to_string(config_dir.join("ripshelf.json")).ok())
    }

    /// Has this computer been set up at all (a settings file)? A new install
    /// opens on Settings.
    pub fn exists(s: &Settings) -> bool {
        Self::text(s).is_some()
    }

    /// The folders from the settings file, for `Settings::load`.
    fn folders(config_dir: &Path) -> Folders {
        let Some(v) = Self::text_in(config_dir).and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok()) else {
            return Folders::default();
        };
        let f = |k: &str| v["folders"].get(k).and_then(|x| x.as_str()).filter(|x| !x.is_empty()).map(PathBuf::from);
        Folders { flac: f("flac"), misc: f("misc") }
    }

    /// May this computer rip and send to the server (pages, drives)?
    pub fn is_admin(&self) -> bool {
        self.role == Some(crate::join::Role::Admin)
    }

    pub fn load(s: &Settings) -> Self {
        let d = Prefs::default();
        let Some(v) = Self::text(s).and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        else {
            return d;
        };
        Prefs {
            notify_phone: v.get("notify_phone").and_then(|x| x.as_bool()).unwrap_or(d.notify_phone),
            notify_after_secs: v.get("notify_after_secs").and_then(|x| x.as_u64()).unwrap_or(d.notify_after_secs),
            phone_usb: v.get("phone_usb").and_then(|x| x.as_bool()).unwrap_or(d.phone_usb),
            reserve_gb: v.get("reserve_gb").and_then(|x| x.as_f64()).unwrap_or(d.reserve_gb),
            acoustid_key: v.get("acoustid_key").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            last_space: v.get("last_space").and_then(|x| {
                Some((x["total"].as_u64()?, x["free"].as_u64()?, x["music"].as_u64()?, x["date"].as_str()?.to_string()))
            }),
            server: {
                let sv = &v["server"];
                let f = |k: &str| sv.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
                let tunnel = sv
                    .get("tunnel")
                    .filter(|x| !x.is_null())
                    .and_then(|x| serde_json::from_value::<crate::join::EmbeddedTunnel>(x.clone()).ok());
                ServerPrefs {
                    host: f("host"),
                    user: f("user"),
                    key: f("key"),
                    url: f("url"),
                    login: f("login"),
                    secret: f("secret"),
                    tunnel,
                }
            },
            role: match v.get("role").and_then(|x| x.as_str()) {
                Some(r) => crate::join::Role::parse(r),
                None => Some(crate::join::Role::Admin), // set up before roles existed
            },
            folders: Self::folders(&s.config_dir),
            ai: v
                .get("ai")
                .and_then(|x| serde_json::from_value::<AiPrefs>(x.clone()).ok())
                .unwrap_or_default(),
            theme: v
                .get("theme")
                .and_then(|x| x.as_str())
                .and_then(ThemeMode::parse)
                .unwrap_or_default(),
            ambient_soundfont: v
                .get("ambient_soundfont")
                .and_then(|x| x.as_str())
                .filter(|x| !x.trim().is_empty())
                .map(PathBuf::from),
            ambient_instruments: v
                .get("ambient_instruments")
                .and_then(|x| x.as_object())
                .map(|m| {
                    m.iter()
                        .filter_map(|(k, val)| val.as_str().filter(|s| !s.trim().is_empty()).map(|s| (k.clone(), s.to_string())))
                        .collect()
                })
                .unwrap_or_default(),
            ambient_presets: v
                .get("ambient_presets")
                .and_then(|x| x.as_object())
                .map(|m| {
                    m.iter()
                        .filter_map(|(k, val)| {
                            let arr = val.as_array()?;
                            if arr.len() != 2 {
                                return None;
                            }
                            let bank = i32::try_from(arr[0].as_i64()?).ok()?;
                            let patch = i32::try_from(arr[1].as_i64()?).ok()?;
                            Some((k.clone(), [bank, patch]))
                        })
                        .collect()
                })
                .unwrap_or_default(),
            ambient_auto_sync: v.get("ambient_auto_sync").and_then(|x| x.as_bool()).unwrap_or(false),
            ambient_nature_layers: v
                .get("ambient_nature_layers")
                .and_then(|x| x.as_object())
                .map(|m| {
                    m.iter()
                        .filter_map(|(k, val)| {
                            let f = val.as_f64()? as f32;
                            f.is_finite().then(|| (k.clone(), f.clamp(0.0, 1.0)))
                        })
                        .collect()
                })
                .unwrap_or_default(),
            ambient_nature_routes: v
                .get("ambient_nature_routes")
                .and_then(|x| x.as_object())
                .map(|m| {
                    m.iter()
                        .filter_map(|(k, val)| {
                            val.as_str()
                                .filter(|s| !s.trim().is_empty())
                                .map(|s| (k.clone(), s.to_string()))
                        })
                        .collect()
                })
                .unwrap_or_default(),
            ambient_nature_backdrop: v
                .get("ambient_nature_backdrop")
                .and_then(|x| x.as_f64())
                .map(|x| x as f32)
                .filter(|f| f.is_finite())
                .map(|f| f.clamp(0.0, 1.0))
                .unwrap_or(d.ambient_nature_backdrop),
        }
    }

    /// Saves these values, keeping any other keys already in the file.
    pub fn save(&self, s: &Settings) -> Result<()> {
        let f = Self::file(s);
        let mut v = Self::text(s)
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
            .filter(|v| v.is_object())
            .unwrap_or_else(|| serde_json::json!({}));
        v["notify_phone"] = self.notify_phone.into();
        v["notify_after_secs"] = self.notify_after_secs.into();
        v["phone_usb"] = self.phone_usb.into();
        v["reserve_gb"] = self.reserve_gb.into();
        v["acoustid_key"] = self.acoustid_key.clone().into();
        let sv = &self.server;
        let mut server_obj = serde_json::json!({
            "host": sv.host, "user": sv.user, "key": sv.key, "url": sv.url, "login": sv.login, "secret": sv.secret,
        });
        if let Some(t) = &sv.tunnel {
            server_obj["tunnel"] = serde_json::to_value(t)?;
        }
        v["server"] = server_obj;
        v["role"] = match self.role {
            Some(r) => r.as_str().into(),
            None => "none".into(), // set up, not joined: not the old-file admin default
        };
        let path = |p: &Option<PathBuf>| p.as_ref().map(|p| p.display().to_string()).unwrap_or_default();
        v["folders"] = serde_json::json!({"flac": path(&self.folders.flac), "misc": path(&self.folders.misc)});
        v["ai"] = serde_json::to_value(&self.ai)?;
        v["theme"] = self.theme.as_str().into();
        v["ambient_soundfont"] = path(&self.ambient_soundfont).into();
        v["ambient_instruments"] = serde_json::to_value(&self.ambient_instruments)?;
        v["ambient_presets"] = serde_json::to_value(&self.ambient_presets)?;
        v["ambient_auto_sync"] = self.ambient_auto_sync.into();
        v["ambient_nature_layers"] = serde_json::to_value(&self.ambient_nature_layers)?;
        v["ambient_nature_routes"] = serde_json::to_value(&self.ambient_nature_routes)?;
        v["ambient_nature_backdrop"] = self.ambient_nature_backdrop.into();
        v["last_space"] = match &self.last_space {
            Some((total, free, music, date)) => serde_json::json!({"total": total, "free": free, "music": music, "date": date}),
            None => serde_json::Value::Null,
        };
        std::fs::create_dir_all(&s.config_dir).with_context(|| format!("creating {}", s.config_dir.display()))?;
        let tmp = f.with_extension("new");
        std::fs::write(&tmp, serde_json::to_string_pretty(&v)? + "\n").with_context(|| format!("writing {}", tmp.display()))?;
        // It may hold the music server's login: for this user only.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600)).ok();
        }
        std::fs::rename(&tmp, &f).with_context(|| format!("replacing {}", f.display()))?;
        Ok(())
    }
}

/// Offsets file: lines of `<drive id> <offset>`; later lines win.
///
/// The drive id is udev's ID_SERIAL on Linux (`hp_DVDRAM_GTA0N_4234...-0:0`)
/// and the same without `-0:0` on Windows, so ids are compared without that
/// suffix. A bare serial (ID_SERIAL_SHORT, as rip-cd.sh also accepts)
/// matches too.
pub fn lookup_offset(file: &Path, key: &str, serial: &str) -> Option<i32> {
    let text = std::fs::read_to_string(file).ok()?;
    let want = strip_lun(key);
    text.lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let id = it.next()?;
            let off: i32 = it.next()?.parse().ok()?;
            let id = strip_lun(id);
            (id == want || (!serial.is_empty() && id == serial)).then_some(off)
        })
        .next_back()
}

/// Read offsets known for drive models (the table in CLAUDE.md, checked at
/// accuraterip.com/driveoffsets.htm). Used when none is saved for a drive.
pub fn known_offset(model: &str) -> Option<i32> {
    let m = model.to_uppercase();
    if m.contains("GTA0N") {
        Some(102)
    } else if m.contains("SUPERDRIVE") || m.contains("GX50N") {
        Some(6)
    } else {
        None
    }
}

pub fn save_offset(file: &Path, key: &str, offset: i32) -> Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let old = std::fs::read_to_string(file).unwrap_or_default();
    let want = strip_lun(key);
    let mut out: String = old
        .lines()
        .filter(|l| l.split_whitespace().next().map(strip_lun) != Some(want))
        .map(|l| format!("{l}\n"))
        .collect();
    out.push_str(&format!("{key} {offset}\n"));
    let tmp = file.with_extension("new");
    std::fs::write(&tmp, out).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, file).with_context(|| format!("replacing {}", file.display()))?;
    Ok(())
}

/// Drops a SCSI LUN suffix like `-0:0`.
fn strip_lun(id: &str) -> &str {
    match id.rsplit_once('-') {
        Some((head, tail)) if tail.contains(':') && tail.chars().all(|c| c.is_ascii_digit() || c == ':') => head,
        _ => id,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefs_round_trip_keeps_other_keys() {
        let dir = std::env::temp_dir().join(format!("localbeat-prefs-{}", std::process::id()));
        let mut s = Settings::load();
        s.config_dir = dir.clone();
        assert_eq!(Prefs::load(&s), Prefs::default());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("localbeat.json"), "{\"other\": 1}").unwrap();
        let p = Prefs {
            notify_phone: true,
            notify_after_secs: 90,
            phone_usb: false,
            reserve_gb: 7.5,
            last_space: Some((117, 19, 1, "2026-11-08".into())),
            acoustid_key: "abc".into(),
            server: ServerPrefs {
                host: "192.168.1.10".into(),
                user: "musicuser".into(),
                key: "~/.ssh/localbeat-studio".into(),
                url: "http://192.168.1.10:4533".into(),
                login: "my-laptop".into(),
                secret: "s3cret".into(),
                tunnel: Some(crate::join::EmbeddedTunnel {
                    private_key: "PRIV".into(),
                    address: "10.8.0.12/32".into(),
                    server_key: "SRV".into(),
                    preshared_key: "PSK".into(),
                    endpoint_public: Some("vpn.example.com:51820".into()),
                    endpoint_lan: Some("192.168.1.10:51820".into()),
                    allowed_ips: "10.8.0.1/32".into(),
                }),
            },
            role: Some(crate::join::Role::Listener),
            folders: Folders { flac: Some(PathBuf::from("/music/FLAC")), misc: None },
            ai: AiPrefs {
                provider: AiProviderKind::Gemini,
                model: "gemini-3.5-flash-lite".into(),
                api_key: "test-key".into(),
                base_url: String::new(),
                auto_enrich_on_rip: true,
                auto_apply_high_confidence: true,
            },
            theme: ThemeMode::Dark,
            ambient_soundfont: Some(PathBuf::from("/soundfonts/FluidR3_GM.sf2")),
            ambient_instruments: BTreeMap::from([
                ("piano".into(), "/soundfonts/MV30.sf2".into()),
                ("strings".into(), "builtin".into()),
            ]),
            ambient_presets: BTreeMap::from([
                ("jazz_piano".into(), [0, 4]),
                ("jazz_drums".into(), [128, 40]),
            ]),
            ambient_auto_sync: true,
            ambient_nature_layers: BTreeMap::from([
                ("ocean".into(), 0.75),
                ("rain".into(), 0.5),
            ]),
            ambient_nature_routes: BTreeMap::from([
                ("roof_rain".into(), "/soundscapes/PorchRain.ogg".into()),
                ("wind".into(), "dsp".into()),
            ]),
            ambient_nature_backdrop: 0.25,
        };
        p.save(&s).unwrap();
        assert_eq!(Prefs::load(&s), p);
        assert_eq!(Prefs::folders(&dir), p.folders);
        assert!(std::fs::read_to_string(dir.join("localbeat.json")).unwrap().contains("\"other\": 1"));
        // Joined as nothing yet stays nothing; an old file without "role" is an admin.
        Prefs { role: None, ..p.clone() }.save(&s).unwrap();
        assert_eq!(Prefs::load(&s).role, None);
        std::fs::write(dir.join("localbeat.json"), "{\"phone_usb\": true}").unwrap();
        assert!(Prefs::load(&s).is_admin());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn prefs_from_before_the_rename_are_read_then_moved() {
        let dir = std::env::temp_dir().join(format!("localbeat-oldprefs-{}", std::process::id()));
        let mut s = Settings::load();
        s.config_dir = dir.clone();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("ripshelf.json"), "{\"notify_phone\": true, \"acoustid_key\": \"k\", \"other\": 2}").unwrap();
        let p = Prefs::load(&s);
        assert!(p.notify_phone);
        assert_eq!(p.acoustid_key, "k");
        p.save(&s).unwrap();
        let new = std::fs::read_to_string(dir.join("localbeat.json")).unwrap();
        assert!(new.contains("\"other\": 2") && new.contains("\"k\""));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn offsets_across_oses() {
        let dir = std::env::temp_dir().join(format!("localbeat-offsets-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("offsets");
        std::fs::write(
            &f,
            "HL-DT-ST_DVDRW_GX50N_KZ4F9KI4627-0:0 6\nhp_DVDRAM_GTA0N_423442525150313439373432-0:0 -1151\nhp_DVDRAM_GTA0N_423442525150313439373432-0:0 102\nKZ4F9KI4627 6\n",
        )
        .unwrap();
        // Windows key (no -0:0) finds the Linux entry; the later line wins.
        assert_eq!(lookup_offset(&f, "hp_DVDRAM_GTA0N_423442525150313439373432", ""), Some(102));
        // Serial-only line.
        assert_eq!(lookup_offset(&f, "Apple_SuperDrive_KZ4F9KI4627", "KZ4F9KI4627"), Some(6));
        assert_eq!(lookup_offset(&f, "Other_Drive", "X"), None);

        save_offset(&f, "hp_DVDRAM_GTA0N_423442525150313439373432", 103).unwrap();
        let text = std::fs::read_to_string(&f).unwrap();
        assert_eq!(text.matches("GTA0N").count(), 1, "old entries for the drive replaced: {text}");
        assert!(text.contains("HL-DT-ST_DVDRW_GX50N_KZ4F9KI4627-0:0 6"));
        assert_eq!(lookup_offset(&f, "hp_DVDRAM_GTA0N_423442525150313439373432-0:0", ""), Some(103));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn local_loopback_detection() {
        let mut s = ServerPrefs { url: "http://127.0.0.1:4533".into(), ..Default::default() };
        assert!(s.is_local_loopback());
        s.url = "http://localhost:4533/".into();
        assert!(s.is_local_loopback());
        s.url = "http://[::1]:4533".into();
        assert!(s.is_local_loopback());
        s.url = "http://10.8.0.1:4533".into();
        assert!(!s.is_local_loopback());
        // With an embedded tunnel present, it's never direct loopback.
        s.url = "http://127.0.0.1:4533".into();
        s.tunnel = Some(crate::join::EmbeddedTunnel {
            private_key: "K".into(),
            address: "10.8.0.12/32".into(),
            server_key: "S".into(),
            preshared_key: "P".into(),
            endpoint_public: None,
            endpoint_lan: Some("192.168.1.10:51820".into()),
            allowed_ips: "10.8.0.1/32".into(),
        });
        assert!(!s.is_local_loopback());
    }
}
