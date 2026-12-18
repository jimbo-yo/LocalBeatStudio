//! Co-located LocalBeatServer configuration, login/device management, and
//! home Wi-Fi `localbeat://connect` link generation (docs/onboarding.md).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

pub const DEFAULT_PORT: u16 = 4533;
pub const MIN_SECRET_LEN: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalServerConfig {
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default)]
    pub lan_access: bool,
    #[serde(default)]
    pub autostart: bool,
    #[serde(default = "default_owner_user")]
    pub owner_user: String,
    #[serde(default = "default_studio_device")]
    pub studio_device: String,
}

fn default_port() -> u16 {
    DEFAULT_PORT
}

pub fn default_owner_user() -> String {
    let raw = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_default();
    slugify_name(&raw, "owner")
}

fn default_studio_device() -> String {
    "studio".to_string()
}

impl Default for LocalServerConfig {
    fn default() -> Self {
        LocalServerConfig {
            port: DEFAULT_PORT,
            lan_access: false,
            autostart: false,
            owner_user: default_owner_user(),
            studio_device: default_studio_device(),
        }
    }
}

pub fn root_dir(s: &crate::config::Settings) -> PathBuf {
    s.config_dir.join("local-server")
}

pub fn config_json_path(s: &crate::config::Settings) -> PathBuf {
    root_dir(s).join("local-server.json")
}

pub fn toml_path(s: &crate::config::Settings) -> PathBuf {
    root_dir(s).join("server.toml")
}

pub fn people_dir(s: &crate::config::Settings) -> PathBuf {
    root_dir(s).join("people")
}

pub fn users_path(s: &crate::config::Settings) -> PathBuf {
    root_dir(s).join("users")
}

pub fn state_dir(s: &crate::config::Settings) -> PathBuf {
    root_dir(s).join("state")
}

pub fn cache_dir(s: &crate::config::Settings) -> PathBuf {
    s.cache_dir.join("local-server-cache")
}

pub fn log_path(s: &crate::config::Settings) -> PathBuf {
    s.cache_dir.join("local-server.log")
}

pub fn pid_path(s: &crate::config::Settings) -> PathBuf {
    s.cache_dir.join("local-server.pid")
}

pub fn exists(s: &crate::config::Settings) -> bool {
    config_json_path(s).is_file()
}

pub fn load_config(s: &crate::config::Settings) -> LocalServerConfig {
    let p = config_json_path(s);
    std::fs::read_to_string(&p)
        .ok()
        .and_then(|t| serde_json::from_str::<LocalServerConfig>(&t).ok())
        .map(|mut c| {
            c.owner_user = slugify_name(&c.owner_user, "owner");
            c.studio_device = slugify_name(&c.studio_device, "studio");
            if c.port == 0 {
                c.port = DEFAULT_PORT;
            }
            c
        })
        .unwrap_or_default()
}

pub fn save_config(s: &crate::config::Settings, cfg: &LocalServerConfig) -> Result<()> {
    let p = config_json_path(s);
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let tmp = p.with_extension("new");
    std::fs::write(&tmp, serde_json::to_string_pretty(cfg)? + "\n")
        .with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, &p).with_context(|| format!("replacing {}", p.display()))?;
    Ok(())
}

/// Valid server login/user name: `[a-z0-9][a-z0-9-]{0,30}`.
pub fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_lowercase() || c.is_ascii_digit())
        && name.len() <= 31
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

pub fn slugify_name(raw: &str, fallback: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !out.is_empty() && !prev_dash {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= 31 {
            break;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if valid_name(&out) {
        out
    } else {
        fallback.to_string()
    }
}

fn toml_str(p: &Path) -> String {
    let raw = p.display().to_string();
    raw.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Writes `local-server/server.toml` pointing directly at Studio's configured
/// `flac_dir` and `misc_dir`.
pub fn write_server_toml(s: &crate::config::Settings, cfg: &LocalServerConfig) -> Result<()> {
    let toml_file = toml_path(s);
    if let Some(dir) = toml_file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::create_dir_all(people_dir(s))?;
    std::fs::create_dir_all(state_dir(s))?;
    std::fs::create_dir_all(cache_dir(s))?;

    let host = if cfg.lan_access { "0.0.0.0" } else { "127.0.0.1" };
    let mut body = format!("# Managed by LocalBeat Studio.\nlisten = \"{host}:{}\"\n", cfg.port);

    let same_music_root = s.flac_dir.parent().is_some()
        && s.flac_dir.parent() == s.misc_dir.parent()
        && s.flac_dir.file_name().and_then(|n| n.to_str()) == Some("FLAC")
        && s.misc_dir.file_name().and_then(|n| n.to_str()) == Some("Miscellaneous");

    if same_music_root && let Some(root) = s.flac_dir.parent() {
        body.push_str(&format!("music = \"{}\"\n", toml_str(root)));
    } else {
        body.push_str(&format!("flac_dir = \"{}\"\n", toml_str(&s.flac_dir)));
        body.push_str(&format!("misc_dir = \"{}\"\n", toml_str(&s.misc_dir)));
    }

    body.push_str(&format!(
        "cache = \"{}\"\nstate = \"{}\"\npeople = \"{}\"\nusers = \"{}\"\nrescan_minutes = 10\n",
        toml_str(&cache_dir(s)),
        toml_str(&state_dir(s)),
        toml_str(&people_dir(s)),
        toml_str(&users_path(s)),
    ));

    let tmp = toml_file.with_extension("toml.new");
    std::fs::write(&tmp, body)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, &toml_file)?;
    Ok(())
}

fn generate_secret() -> Result<String> {
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789";
    let mut bytes = [0u8; 24];
    getrandom::getrandom(&mut bytes).map_err(|e| anyhow::anyhow!("random secret: {e}"))?;
    Ok(bytes
        .iter()
        .map(|b| ALPHABET[(*b as usize) % ALPHABET.len()] as char)
        .collect())
}

fn write_secret_file(path: &Path, secret: &str) -> Result<()> {
    let tmp = path.with_extension("new");
    std::fs::write(&tmp, format!("{secret}\n"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn add_device_to_users_file(users_file: &Path, owner: &str, device: &str) -> Result<()> {
    let existing = std::fs::read_to_string(users_file).unwrap_or_default();
    let mut lines: Vec<String> = Vec::new();
    let mut updated = false;
    for line in existing.lines() {
        let trimmed = line.trim();
        if let Some((u, rest)) = trimmed.split_once(':')
            && u.trim() == owner
        {
            let (devs_part, comment_part) = match rest.split_once('#') {
                Some((d, c)) => (d, Some(c)),
                None => (rest, None),
            };
            let mut devs: Vec<&str> = devs_part.split_whitespace().collect();
            if !devs.contains(&device) {
                devs.push(device);
            }
            let mut new_line = format!("{owner}: {}", devs.join(" "));
            if let Some(c) = comment_part {
                new_line.push_str(&format!("  #{c}"));
            }
            lines.push(new_line);
            updated = true;
            continue;
        }
        lines.push(line.to_string());
    }
    if !updated {
        lines.push(format!("{owner}: {device}"));
    }
    let out = if lines.is_empty() {
        String::new()
    } else {
        lines.join("\n") + "\n"
    };
    let tmp = users_file.with_extension("new");
    std::fs::write(&tmp, out)?;
    std::fs::rename(&tmp, users_file)?;
    Ok(())
}

fn remove_device_from_users_file(users_file: &Path, device: &str) -> Result<()> {
    let Ok(existing) = std::fs::read_to_string(users_file) else {
        return Ok(());
    };
    let mut lines: Vec<String> = Vec::new();
    for line in existing.lines() {
        let trimmed = line.trim();
        if let Some((u, rest)) = trimmed.split_once(':') {
            let (devs_part, comment_part) = match rest.split_once('#') {
                Some((d, c)) => (d, Some(c)),
                None => (rest, None),
            };
            let devs: Vec<&str> = devs_part
                .split_whitespace()
                .filter(|d| *d != device)
                .collect();
            if devs.is_empty() && comment_part.is_none() {
                continue;
            }
            let mut new_line = format!("{}: {}", u.trim(), devs.join(" "));
            if let Some(c) = comment_part {
                new_line.push_str(&format!("  #{c}"));
            }
            lines.push(new_line);
            continue;
        }
        lines.push(line.to_string());
    }
    let out = if lines.is_empty() {
        String::new()
    } else {
        lines.join("\n") + "\n"
    };
    let tmp = users_file.with_extension("new");
    std::fs::write(&tmp, out)?;
    std::fs::rename(&tmp, users_file)?;
    Ok(())
}

/// Ensures the co-located Studio login exists in `people/` and `users`, returning its secret.
pub fn ensure_studio_login(
    s: &crate::config::Settings,
    cfg: &LocalServerConfig,
) -> Result<String> {
    let people = people_dir(s);
    std::fs::create_dir_all(&people)?;
    let dev = slugify_name(&cfg.studio_device, "studio");
    let file = people.join(&dev);
    let secret = match std::fs::read_to_string(&file) {
        Ok(text) if text.trim().len() >= MIN_SECRET_LEN => text.trim().to_string(),
        _ => {
            let sec = generate_secret()?;
            write_secret_file(&file, &sec)?;
            sec
        }
    };
    let owner = slugify_name(&cfg.owner_user, "owner");
    add_device_to_users_file(&users_path(s), &owner, &dev)?;
    Ok(secret)
}

/// Creates a new phone/client login for home Wi-Fi access and assigns it to `cfg.owner_user`.
pub fn add_device(
    s: &crate::config::Settings,
    cfg: &LocalServerConfig,
    raw_name: &str,
) -> Result<(String, String)> {
    let people = people_dir(s);
    std::fs::create_dir_all(&people)?;
    let base = slugify_name(raw_name, "phone");
    let mut name = base.clone();
    let mut n = 2usize;
    while people.join(&name).exists() {
        let suffix = format!("-{n}");
        let stem_len = 31usize.saturating_sub(suffix.len());
        let stem: String = base.chars().take(stem_len).collect();
        name = format!("{}{suffix}", stem.trim_end_matches('-'));
        n += 1;
    }
    let secret = generate_secret()?;
    write_secret_file(&people.join(&name), &secret)?;
    let owner = slugify_name(&cfg.owner_user, "owner");
    add_device_to_users_file(&users_path(s), &owner, &name)?;
    Ok((name, secret))
}

pub fn list_devices(s: &crate::config::Settings) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(people_dir(s)) else {
        return Vec::new();
    };
    let mut set = BTreeSet::new();
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with('.') && valid_name(&name) && entry.path().is_file() {
            set.insert(name);
        }
    }
    set.into_iter().collect()
}

pub fn remove_device(
    s: &crate::config::Settings,
    cfg: &LocalServerConfig,
    name: &str,
) -> Result<()> {
    if name == cfg.studio_device {
        bail!("cannot remove Studio's own local login ({name})");
    }
    if !valid_name(name) {
        bail!("invalid device name: {name}");
    }
    let file = people_dir(s).join(name);
    match std::fs::remove_file(&file) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => bail!("no device named {name}"),
        Err(e) => return Err(e.into()),
    }
    remove_device_from_users_file(&users_path(s), name)?;
    Ok(())
}

fn pct_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Builds a `localbeat://connect?...` URI compatible with the LocalBeat Android app.
pub fn connect_uri(lan_ip: &str, port: u16, device: &str, secret: &str) -> String {
    let host = lan_ip.trim();
    let server_url = if host.contains(':') && !host.starts_with('[') {
        format!("http://[{host}]:{port}")
    } else {
        format!("http://{host}:{port}")
    };
    format!(
        "localbeat://connect?server={}&user={}&secret={}",
        pct_encode(&server_url),
        pct_encode(device),
        pct_encode(secret),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Settings;

    fn test_settings(root: &Path) -> Settings {
        let mut s = Settings::load();
        s.config_dir = root.join("config");
        s.cache_dir = root.join("cache");
        s.flac_dir = root.join("Music").join("FLAC");
        s.misc_dir = root.join("Music").join("Miscellaneous");
        s
    }

    #[test]
    fn toml_and_device_lifecycle() {
        let dir = std::env::temp_dir().join(format!("lb-local-srv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let s = test_settings(&dir);
        let cfg = LocalServerConfig {
            port: 4533,
            lan_access: true,
            autostart: false,
            owner_user: "jim".into(),
            studio_device: "studio".into(),
        };
        write_server_toml(&s, &cfg).unwrap();
        let toml_text = std::fs::read_to_string(toml_path(&s)).unwrap();
        assert!(toml_text.contains("listen = \"0.0.0.0:4533\""));
        assert!(toml_text.contains("music = "));

        let sec = ensure_studio_login(&s, &cfg).unwrap();
        assert!(sec.len() >= MIN_SECRET_LEN);
        assert_eq!(ensure_studio_login(&s, &cfg).unwrap(), sec);

        let (d1, _) = add_device(&s, &cfg, "Pixel 9").unwrap();
        let (d2, _) = add_device(&s, &cfg, "Pixel 9").unwrap();
        assert_eq!(d1, "pixel-9");
        assert_eq!(d2, "pixel-9-2");
        assert_eq!(list_devices(&s), vec!["pixel-9", "pixel-9-2", "studio"]);

        remove_device(&s, &cfg, "pixel-9").unwrap();
        assert_eq!(list_devices(&s), vec!["pixel-9-2", "studio"]);
        assert!(remove_device(&s, &cfg, "studio").is_err());

        let uri = connect_uri("192.168.1.50", 4533, "pixel-9-2", "abc+123");
        assert_eq!(
            uri,
            "localbeat://connect?server=http%3A%2F%2F192.168.1.50%3A4533&user=pixel-9-2&secret=abc%2B123"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
