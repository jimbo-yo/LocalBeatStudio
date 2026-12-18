//! `localbeat server`, `localbeat outbox`, `localbeat push`: the LocalBeat
//! server that holds the library, and the albums waiting to go to it
//! (docs/server-library.md).

use std::path::PathBuf;

use anyhow::{Result, bail};
use clap::Subcommand;
use localbeat_core::config::{Prefs, Settings};
use localbeat_core::local_server;
use localbeat_core::outbox::{self, Outbox, State};
use localbeat_core::subsonic::Subsonic;
use localbeat_engine::local_server as engine_local;
use localbeat_engine::push::{self, PushEvent};

#[derive(Subcommand)]
pub enum ServerAction {
    /// Set where rips go (only the options given change)
    Set {
        /// The server's address on the home network, e.g. 192.168.1.10
        #[arg(long)]
        host: Option<String>,
        /// The SSH user that owns the music, e.g. musicuser
        #[arg(long)]
        user: Option<String>,
        /// This computer's writer key, e.g. ~/.ssh/localbeat-studio
        #[arg(long)]
        key: Option<String>,
        /// The music server, e.g. http://192.168.1.10:4533 (for scanning after a push)
        #[arg(long)]
        url: Option<String>,
        /// This computer's login on the music server
        #[arg(long)]
        login: Option<String>,
        /// Its secret
        #[arg(long)]
        secret: Option<String>,
    },
    /// Stop sending rips anywhere (the outbox is kept)
    Off,
    /// Check that the server can be reached and written to
    Check,
    /// Read the server's SSH host key and pin it (at home, once)
    Trust,
    /// Manage the co-located LocalBeat server on this computer
    Local {
        #[command(subcommand)]
        action: LocalAction,
    },
}

#[derive(Subcommand)]
pub enum LocalAction {
    /// Set up (or update) the co-located server and connect Studio to it
    Setup {
        #[arg(long, default_value_t = local_server::DEFAULT_PORT)]
        port: u16,
        /// Listen on all interfaces (0.0.0.0) so phones on home Wi-Fi can connect
        #[arg(long)]
        lan: bool,
        /// Start the local server automatically when you sign in
        #[arg(long)]
        autostart: bool,
        /// Start the local server immediately
        #[arg(long)]
        start: bool,
    },
    /// Start the co-located local server
    Start,
    /// Stop the co-located local server
    Stop,
    /// Restart the co-located local server
    Restart,
    /// Show status of the co-located local server
    Status,
    /// Create a home Wi-Fi login for a phone and print its localbeat://connect URI
    AddDevice {
        /// Device name (e.g. my-phone)
        name: String,
        /// Override LAN IP address used in the connect link
        #[arg(long)]
        host: Option<String>,
    },
    /// List logins configured on the co-located local server
    Devices,
    /// Remove a client login from the co-located local server
    RemoveDevice {
        name: String,
    },
}

#[derive(Subcommand)]
pub enum OutboxAction {
    /// Queue albums already in the FLAC or Miscellaneous library (their folders)
    Add {
        #[arg(required = true)]
        dirs: Vec<PathBuf>,
    },
}

pub fn server(action: Option<ServerAction>) -> Result<bool> {
    let s = Settings::load();
    let mut prefs = Prefs::load(&s);
    match action {
        None => {}
        Some(ServerAction::Set { host, user, key, url, login, secret }) => {
            let sv = &mut prefs.server;
            for (field, value) in [(&mut sv.host, host), (&mut sv.user, user), (&mut sv.key, key), (&mut sv.url, url), (&mut sv.login, login), (&mut sv.secret, secret)] {
                if let Some(v) = value {
                    *field = v.trim().to_string();
                }
            }
            prefs.save(&s)?;
        }
        Some(ServerAction::Off) => {
            prefs.server.host.clear();
            prefs.save(&s)?;
            println!("Rips stay on this computer now.");
            return Ok(true);
        }
        Some(ServerAction::Check) => return check(&s, &prefs),
        Some(ServerAction::Trust) => return trust(&s, &prefs),
        Some(ServerAction::Local { action }) => return local(&s, &mut prefs, action),
    }
    let sv = &prefs.server;
    if sv.is_local_loopback() {
        let st = engine_local::status(&s);
        println!(
            "Local music server: {} ({}, {})",
            sv.url,
            if st.running { "running" } else { "stopped" },
            if st.config.lan_access { "home Wi-Fi enabled" } else { "this computer only" },
        );
        return Ok(true);
    }
    if !sv.enabled() {
        println!("No server: rips stay on this computer.");
        println!("Set one: localbeat server set --host 192.168.1.10 --user musicuser --key ~/.ssh/localbeat-studio");
        return Ok(true);
    }
    println!("Rips go to {}@{}:FLAC/ (key {})", sv.user, sv.host, sv.key);
    if !sv.key_path().is_file() {
        println!("  but the key {} doesn't exist", sv.key_path().display());
    }
    match (sv.url.is_empty(), sv.login.is_empty() || sv.secret.is_empty()) {
        (false, false) => println!("Music server {} (login {}): asked to scan after each push", sv.url, sv.login),
        _ => println!("No music server login: it finds new albums within 10 minutes"),
    }
    Ok(true)
}

fn check(s: &Settings, prefs: &Prefs) -> Result<bool> {
    let sv = &prefs.server;
    if !sv.enabled() {
        bail!("no server set up (localbeat server set ...)");
    }
    if let Err(why) = push::reachable(sv) {
        println!("Not reachable: {why}");
        return Ok(false);
    }
    println!("{}: reachable", sv.host);
    // An empty, dry-run push of an empty folder proves the key works.
    let empty = s.cache_dir.join("server-check");
    std::fs::create_dir_all(&empty)?;
    let rs = push::Rsync::find()?;
    let out = rs
        .command()
        .args(["-a", "--dry-run", "-e"])
        .arg(push::ssh_command(s, sv, &rs))
        .arg(format!("{}/", rs.path(&empty)))
        .arg(format!("{}@{}:FLAC/", sv.user, push::host_port(sv).0))
        .output()?;
    if out.status.success() {
        println!("Writing: allowed (key {})", sv.key);
    } else {
        println!("Writing: refused: {}", String::from_utf8_lossy(&out.stderr).lines().next().unwrap_or(""));
        return Ok(false);
    }
    match Subsonic::new(sv).map(|c| c.ping()) {
        Some(Ok(())) => println!("Music server: login works ({})", sv.url),
        Some(Err(e)) => println!("Music server: {e:#}"),
        None => println!("Music server: no login set (it finds new albums within 10 minutes)"),
    }
    Ok(true)
}

fn trust(s: &Settings, prefs: &Prefs) -> Result<bool> {
    let sv = &prefs.server;
    if sv.host.is_empty() {
        bail!("no server set up (localbeat server set --host ...)");
    }
    let (lines, fp) = push::scan_host_key(s, sv)?;
    println!("{} answers with this host key:\n  {fp}", sv.host);
    println!("Compare it with the Mac's own (on the Mac: ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub).");
    print!("Same? Pin it [y/N]: ");
    std::io::Write::flush(&mut std::io::stdout())?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    if !answer.trim().eq_ignore_ascii_case("y") {
        println!("Not pinned.");
        return Ok(false);
    }
    push::save_host_key(s, &lines)?;
    println!("Pinned in {}.", push::known_hosts(s).display());
    Ok(true)
}

fn local(s: &Settings, prefs: &mut Prefs, action: LocalAction) -> Result<bool> {
    match action {
        LocalAction::Setup { port, lan, autostart, start } => {
            let cfg = engine_local::setup_and_connect(s, prefs, Some(port), lan, autostart, start)?;
            println!(
                "Co-located server configured at http://127.0.0.1:{} (login: {}, owner: {}).",
                cfg.port, cfg.studio_device, cfg.owner_user
            );
            if cfg.lan_access {
                println!("Home Wi-Fi access enabled (0.0.0.0:{}).", cfg.port);
            }
            if cfg.autostart {
                println!("Autostart at sign-in enabled.");
            }
            if start {
                println!("Server is running.");
            }
            Ok(true)
        }
        LocalAction::Start => {
            let cfg = local_server::load_config(s);
            engine_local::start(s, &cfg)?;
            println!("Local server started on http://127.0.0.1:{}", cfg.port);
            Ok(true)
        }
        LocalAction::Stop => {
            let cfg = local_server::load_config(s);
            engine_local::stop(s, &cfg)?;
            println!("Local server stopped.");
            Ok(true)
        }
        LocalAction::Restart => {
            let cfg = local_server::load_config(s);
            engine_local::restart(s, &cfg)?;
            println!("Local server restarted on http://127.0.0.1:{}", cfg.port);
            Ok(true)
        }
        LocalAction::Status => {
            let st = engine_local::status(s);
            println!("configured: {}", st.configured);
            println!(
                "binary:     {}",
                st.binary.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "not found".into())
            );
            println!("running:    {}", st.running);
            println!("port:       {}", st.config.port);
            println!("lan_access: {}", st.config.lan_access);
            println!("autostart:  {}", st.config.autostart);
            println!("owner_user: {}", st.config.owner_user);
            Ok(st.running)
        }
        LocalAction::AddDevice { name, host } => {
            let cfg = local_server::load_config(s);
            let (dev, secret) = local_server::add_device(s, &cfg, &name)?;
            let ip = host
                .filter(|h| !h.trim().is_empty())
                .or_else(engine_local::detect_lan_ip)
                .unwrap_or_else(|| "127.0.0.1".into());
            let uri = local_server::connect_uri(&ip, cfg.port, &dev, &secret);
            println!("device: {dev}");
            println!("owner:  {}", cfg.owner_user);
            println!("uri:    {uri}");
            if !cfg.lan_access {
                println!("note: Home Wi-Fi access is currently off; enable with: localbeat server local setup --lan --start");
            }
            Ok(true)
        }
        LocalAction::Devices => {
            let devices = local_server::list_devices(s);
            if devices.is_empty() {
                println!("No devices configured.");
            } else {
                for d in devices {
                    println!("{d}");
                }
            }
            Ok(true)
        }
        LocalAction::RemoveDevice { name } => {
            let cfg = local_server::load_config(s);
            local_server::remove_device(s, &cfg, &name)?;
            println!("Removed {name}.");
            Ok(true)
        }
    }
}

pub fn outbox(action: Option<OutboxAction>) -> Result<bool> {
    let s = Settings::load();
    if let Some(OutboxAction::Add { dirs }) = action {
        let mut names = Vec::new();
        for d in dirs {
            let d = std::fs::canonicalize(&d).unwrap_or(d);
            let mut s2 = s.clone();
            s2.flac_dir = std::fs::canonicalize(&s.flac_dir).unwrap_or(s.flac_dir.clone());
            s2.misc_dir = std::fs::canonicalize(&s.misc_dir).unwrap_or(s.misc_dir.clone());
            names.push(outbox::album_name(&s2, &d)?);
        }
        Outbox::update(&s, |o| names.iter().for_each(|n| o.add(n)))?;
        for n in &names {
            println!("queued: {n}");
        }
        return Ok(true);
    }
    let o = Outbox::load(&s);
    if o.albums.is_empty() {
        println!("The outbox is empty.");
        return Ok(true);
    }
    for e in &o.albums {
        match &e.state {
            State::Waiting => println!("waiting  {}  (since {})", outbox::display_name(&e.album), e.added),
            State::Failed { at, error } => println!("failed   {}  ({at}: {error})", outbox::display_name(&e.album)),
            State::Sent { at } => println!("sent     {}  ({at})", outbox::display_name(&e.album)),
        }
    }
    println!("{} waiting", o.pending().len());
    Ok(true)
}

pub fn push() -> Result<bool> {
    let s = Settings::load();
    let prefs = Prefs::load(&s);
    let sum = push::push_pending(&s, &prefs.server, &mut |e| match e {
        PushEvent::Sending(a) => println!("sending  {a}"),
        PushEvent::Sent(a) => println!("sent     {a}"),
        PushEvent::Failed { album, error } => println!("FAILED   {album}: {error}"),
        PushEvent::NotHome { waiting, why } => println!("{waiting} waiting: {why}"),
        PushEvent::Busy(a) => println!("later    {a} (a disc is being ripped into it)"),
        PushEvent::Scan(Ok(())) => println!("The server has scanned for the new albums."),
        PushEvent::Scan(Err(e)) => println!("Scan: {e}"),
    })?;
    if sum.already_running {
        println!("Another push is running.");
    } else if sum.waiting == 0 && sum.sent == 0 && sum.failed == 0 {
        println!("Nothing waiting.");
    }
    Ok(sum.failed == 0)
}
