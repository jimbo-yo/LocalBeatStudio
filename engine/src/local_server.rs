//! Managing a co-located LocalBeatServer process on this computer
//! (start/stop/autostart/healthcheck and home Wi-Fi setup).

use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::net::{TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use localbeat_core::config::{Prefs, Settings};
use localbeat_core::join::Role;
use localbeat_core::local_server::{self, LocalServerConfig};

#[derive(Debug, Clone)]
pub struct LocalServerStatus {
    pub binary: Option<PathBuf>,
    pub configured: bool,
    pub running: bool,
    pub config: LocalServerConfig,
}

pub fn status(s: &Settings) -> LocalServerStatus {
    let cfg = local_server::load_config(s);
    let configured = local_server::exists(s);
    let binary = find_server_binary();
    let running = health_check(cfg.port);
    LocalServerStatus {
        binary,
        configured,
        running,
        config: cfg,
    }
}

/// Finds `localbeat-server[.exe]` via `LOCALBEAT_SERVER_BIN`, next to the
/// running executable, or on `PATH`.
pub fn find_server_binary() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("LOCALBEAT_SERVER_BIN")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        && p.is_file()
    {
        return Some(p);
    }
    let exe_name = if cfg!(windows) {
        "localbeat-server.exe"
    } else {
        "localbeat-server"
    };
    if let Ok(cur) = std::env::current_exe()
        && let Some(dir) = cur.parent()
    {
        let sibling = dir.join(exe_name);
        if sibling.is_file() {
            return Some(sibling);
        }
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let cand = dir.join(exe_name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

/// Checks `GET http://127.0.0.1:<port>/healthz` with a short timeout.
pub fn health_check(port: u16) -> bool {
    let addr: std::net::SocketAddr = ([127, 0, 0, 1], port).into();
    let timeout = Duration::from_millis(500);
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, timeout) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let req = format!("GET /healthz HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    if stream.write_all(req.as_bytes()).is_err() {
        return false;
    }
    let mut buf = [0u8; 256];
    let Ok(n) = stream.read(&mut buf) else {
        return false;
    };
    let head = String::from_utf8_lossy(&buf[..n]);
    head.lines().next().is_some_and(|l| l.contains(" 200 "))
}

/// Starts the co-located `localbeat-server` process detached if not already healthy.
pub fn start(s: &Settings, cfg: &LocalServerConfig) -> Result<()> {
    local_server::save_config(s, cfg)?;
    local_server::ensure_studio_login(s, cfg)?;
    local_server::write_server_toml(s, cfg)?;

    if health_check(cfg.port) {
        return Ok(());
    }

    let bin = find_server_binary().context(
        "localbeat-server binary not found (install LocalBeat Server alongside Studio or set LOCALBEAT_SERVER_BIN)",
    )?;
    let log_path = local_server::log_path(s);
    if let Some(parent) = log_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let log_out = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("opening {}", log_path.display()))?;
    let log_err = log_out.try_clone()?;

    let mut cmd = localbeat_platform::command(&bin);
    cmd.arg(local_server::toml_path(s))
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_out))
        .stderr(Stdio::from(log_err));

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        cmd.creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS);
    }

    let mut child = cmd
        .spawn()
        .with_context(|| format!("starting {}", bin.display()))?;
    let pid = child.id();
    let _ = std::fs::write(local_server::pid_path(s), format!("{pid}\n"));

    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline {
        if health_check(cfg.port) {
            return Ok(());
        }
        if let Ok(Some(status)) = child.try_wait() {
            let tail = read_log_tail(&log_path);
            bail!("localbeat-server exited early ({status}){tail}");
        }
        std::thread::sleep(Duration::from_millis(120));
    }
    if health_check(cfg.port) {
        return Ok(());
    }
    let tail = read_log_tail(&log_path);
    bail!(
        "localbeat-server did not become healthy on 127.0.0.1:{}{tail}",
        cfg.port
    );
}

fn read_log_tail(log_path: &Path) -> String {
    let Ok(text) = std::fs::read_to_string(log_path) else {
        return String::new();
    };
    let last: Vec<&str> = text.lines().rev().take(4).collect();
    if last.is_empty() {
        return String::new();
    }
    let ordered: Vec<&str> = last.into_iter().rev().collect();
    format!(": {}", ordered.join(" | "))
}

/// Stops the co-located `localbeat-server` process if running via its PID file.
pub fn stop(s: &Settings, cfg: &LocalServerConfig) -> Result<()> {
    let pid_file = local_server::pid_path(s);
    if let Ok(text) = std::fs::read_to_string(&pid_file)
        && let Ok(pid) = text.trim().parse::<u32>()
    {
        terminate_pid(pid);
    }
    let _ = std::fs::remove_file(&pid_file);
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        if !health_check(cfg.port) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

pub fn restart(s: &Settings, cfg: &LocalServerConfig) -> Result<()> {
    stop(s, cfg)?;
    start(s, cfg)
}

fn terminate_pid(pid: u32) {
    #[cfg(unix)]
    {
        let _ = localbeat_platform::command("kill")
            .args(["-TERM", &pid.to_string()])
            .output();
    }
    #[cfg(windows)]
    {
        let ok = localbeat_platform::command("taskkill")
            .args(["/PID", &pid.to_string()])
            .output()
            .is_ok_and(|o| o.status.success());
        if !ok {
            let _ = localbeat_platform::command("taskkill")
                .args(["/F", "/PID", &pid.to_string()])
                .output();
        }
    }
}

/// Provisions/updates the co-located server, starts it, configures Studio's
/// loopback `prefs` as Admin, and saves `localbeat.json`.
pub fn setup_and_connect(
    s: &Settings,
    prefs: &mut Prefs,
    port: Option<u16>,
    lan_access: bool,
    autostart: bool,
    start_now: bool,
) -> Result<LocalServerConfig> {
    let mut cfg = local_server::load_config(s);
    if let Some(p) = port {
        cfg.port = p;
    }
    cfg.lan_access = lan_access;
    cfg.autostart = autostart;

    let secret = local_server::ensure_studio_login(s, &cfg)?;
    local_server::write_server_toml(s, &cfg)?;
    local_server::save_config(s, &cfg)?;
    set_autostart(s, autostart)?;

    if start_now {
        start(s, &cfg)?;
    }

    prefs.server.host.clear();
    prefs.server.user.clear();
    prefs.server.key.clear();
    prefs.server.url = format!("http://127.0.0.1:{}", cfg.port);
    prefs.server.login = cfg.studio_device.clone();
    prefs.server.secret = secret;
    prefs.server.tunnel = None;
    prefs.role = Some(Role::Admin);
    prefs.save(s)?;
    localbeat_core::tunnel::reset_active_tunnel();

    Ok(cfg)
}

/// Registers or removes sign-in autostart for the co-located server.
pub fn set_autostart(s: &Settings, enabled: bool) -> Result<()> {
    #[cfg(windows)]
    {
        let key = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
        if enabled {
            let studio_exe = find_studio_binary().unwrap_or_else(|| {
                std::env::current_exe().unwrap_or_else(|_| PathBuf::from("localbeat-studio.exe"))
            });
            let val = format!("\"{}\" --start-local-server-only", studio_exe.display());
            let out = localbeat_platform::command("reg")
                .args(["add", key, "/v", "LocalBeatServer", "/t", "REG_SZ", "/d", &val, "/f"])
                .output()
                .context("running reg.exe")?;
            if !out.status.success() {
                bail!(
                    "could not enable Windows autostart: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
        } else {
            let _ = localbeat_platform::command("reg")
                .args(["delete", key, "/v", "LocalBeatServer", "/f"])
                .output();
        }
        let _ = s;
        Ok(())
    }

    #[cfg(target_os = "linux")]
    {
        let Some(home) = dirs::home_dir() else {
            return Ok(());
        };
        let systemd_dir = home.join(".config/systemd/user");
        let service_path = systemd_dir.join("localbeat-server.service");
        let autostart_dir = home.join(".config/autostart");
        let desktop_path = autostart_dir.join("localbeat-server.desktop");

        if enabled {
            let bin = find_server_binary().unwrap_or_else(|| PathBuf::from("localbeat-server"));
            let toml = local_server::toml_path(s);
            std::fs::create_dir_all(&systemd_dir)?;
            let unit = format!(
                "[Unit]\nDescription=LocalBeat local music server\nAfter=default.target\n\n[Service]\nExecStart={} {}\nRestart=on-failure\nRestartSec=5\n\n[Install]\nWantedBy=default.target\n",
                bin.display(),
                toml.display()
            );
            std::fs::write(&service_path, unit)?;
            let systemd_ok = localbeat_platform::command("systemctl")
                .args(["--user", "daemon-reload"])
                .status()
                .is_ok_and(|st| st.success())
                && localbeat_platform::command("systemctl")
                    .args(["--user", "enable", "localbeat-server.service"])
                    .status()
                    .is_ok_and(|st| st.success());
            if !systemd_ok {
                std::fs::create_dir_all(&autostart_dir)?;
                let desktop = format!(
                    "[Desktop Entry]\nType=Application\nName=LocalBeat Server\nExec={} {}\nX-GNOME-Autostart-enabled=true\n",
                    bin.display(),
                    toml.display()
                );
                std::fs::write(&desktop_path, desktop)?;
            }
        } else {
            let _ = localbeat_platform::command("systemctl")
                .args(["--user", "disable", "--now", "localbeat-server.service"])
                .status();
            let _ = std::fs::remove_file(&service_path);
            let _ = std::fs::remove_file(&desktop_path);
        }
        Ok(())
    }

    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = (s, enabled);
        Ok(())
    }
}

#[cfg(windows)]
fn find_studio_binary() -> Option<PathBuf> {
    if let Ok(cur) = std::env::current_exe()
        && let Some(dir) = cur.parent()
    {
        let sibling = dir.join("localbeat-studio.exe");
        if sibling.is_file() {
            return Some(sibling);
        }
    }
    None
}

/// Detects the machine's primary non-loopback IPv4 LAN address without sending packets.
pub fn detect_lan_ip() -> Option<String> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("192.0.2.1:80").ok()?;
    let addr = sock.local_addr().ok()?.ip();
    if addr.is_loopback() || addr.is_unspecified() {
        return None;
    }
    Some(addr.to_string())
}
