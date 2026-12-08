//! Talking to the LocalBeat app on the phone over adb (USB or wireless
//! debugging, paired once with [`adb_pair`]) for live playback control
//! (`localbeat player …` and MCP). Phone Sync over adb/KDE Connect was retired
//! in ADR-0002 in favor of server-managed Kept lists.

use std::path::PathBuf;
use std::process::{Command, Output};

use anyhow::{Result, anyhow, bail};

/// Quotes for the phone's shell (mksh/toybox).
fn sh(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

fn adb_exe() -> PathBuf {
    #[cfg(windows)]
    {
        // On PATH (winget's Google.PlatformTools links it), else Android
        // Studio's SDK, which doesn't put it on PATH.
        let on_path = std::env::var_os("PATH")
            .map(|p| std::env::split_paths(&p).any(|d| d.join("adb.exe").is_file()))
            .unwrap_or(false);
        if !on_path && let Some(local) = std::env::var_os("LOCALAPPDATA") {
            let local = PathBuf::from(&local);
            let winget_pkg = std::fs::read_dir(local.join(r"Microsoft\WinGet\Packages"))
                .into_iter()
                .flatten()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with("Google.PlatformTools"))
                .map(|e| e.path().join(r"platform-tools\adb.exe"));
            let known = [local.join(r"Microsoft\WinGet\Links\adb.exe"), local.join(r"Android\Sdk\platform-tools\adb.exe")];
            if let Some(p) = known.into_iter().chain(winget_pkg).find(|p| p.is_file()) {
                return p;
            }
        }
        PathBuf::from("adb.exe")
    }
    #[cfg(not(windows))]
    PathBuf::from("adb")
}

fn run(cmd: &mut Command) -> Result<Output> {
    let out = cmd.output().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            if cfg!(windows) {
                anyhow!("adb isn't installed (winget install Google.PlatformTools, then restart Studio)")
            } else {
                anyhow!("adb isn't installed (Fedora: sudo dnf install android-tools; Ubuntu: sudo apt install adb)")
            }
        } else {
            anyhow!(e)
        }
    })?;
    if !out.status.success() {
        let msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let msg = if msg.is_empty() { String::from_utf8_lossy(&out.stdout).trim().to_string() } else { msg };
        bail!("{}", if msg.is_empty() { "adb failed".to_string() } else { msg });
    }
    Ok(out)
}

/// Pairs with a phone for wireless debugging (once per computer). On the
/// phone: Developer options > Wireless debugging > Pair device with pairing
/// code, which shows `address` (IP:port) and the six-digit `code`. After that
/// adb finds the phone by itself whenever Wireless debugging is on.
pub fn adb_pair(address: &str, code: &str) -> Result<String> {
    let (address, code) = (address.trim(), code.trim());
    if !address.contains(':') || code.is_empty() {
        bail!("give the pairing address (IP:port) and the six-digit code the phone shows");
    }
    let out = run(crate::command(adb_exe()).args(["pair", address, code]))?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    // adb exits 0 even when pairing fails.
    if !text.contains("Successfully paired") {
        bail!("{}", if text.is_empty() { "pairing failed".to_string() } else { text });
    }
    Ok(text)
}

/// Connects to a paired phone at `address` (Wireless debugging's IP:port,
/// not the pairing one). Only needed when adb doesn't find it by itself.
pub fn adb_connect(address: &str) -> Result<()> {
    let out = run(crate::command(adb_exe()).args(["connect", address.trim()]))?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !text.contains("connected to") {
        bail!("{}", if text.is_empty() { "couldn't connect".to_string() } else { text });
    }
    Ok(())
}

/// The LocalBeat app's control channel on the phone (LocalBeat docs/control.md
/// step 7): `adb shell content call` on its provider, which only adb may
/// use. Returns the app's JSON reply (with an "error" field when it refused).
pub fn control_call(method: &str, arg: Option<&str>) -> Result<String> {
    let serial = pick_serial()?;
    // Android won't let an app in the background start its music service
    // ("startForegroundService() not allowed"), so starting playback this way
    // failed. adb may put the app on the temporary power allow-list, which
    // lets it start the service for a while: do that before anything that
    // can start playback.
    if matches!(method, "play" | "toggle") {
        let _ = run(crate::command(adb_exe()).args(["-s", &serial, "shell", "cmd deviceidle tempwhitelist -d 60000 com.jimboyo.localbeat"]));
    }
    let mut cmd = format!("content call --uri content://com.jimboyo.localbeat.control --method {}", sh(method));
    if let Some(a) = arg {
        cmd.push_str(&format!(" --arg {}", sh(a)));
    }
    let out = run(crate::command(adb_exe()).args(["-s", &serial, "shell", &cmd]))?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    control_reply(&text)
}

/// The JSON in `content call`'s "Result: Bundle[{json=…}]".
fn control_reply(text: &str) -> Result<String> {
    if let Some(i) = text.find("json=") {
        let rest = text[i + 5..].trim_end();
        return Ok(rest.strip_suffix("}]").unwrap_or(rest).to_string());
    }
    if text.contains("Could not find provider") || text.contains("Unknown authority") {
        bail!("LocalBeat on the phone has no control channel: install LocalBeat 0.9.11 or later");
    }
    let first = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("no answer").trim();
    bail!("the phone said: {first}")
}

/// The phone to talk to: over USB if plugged in, else on wireless debugging.
fn pick_serial() -> Result<String> {
    let out = run(crate::command(adb_exe()).arg("devices"))?;
    let text = String::from_utf8_lossy(&out.stdout);
    let devices: Vec<(&str, &str)> = text
        .lines()
        .skip(1)
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            Some((it.next()?, it.next()?))
        })
        .collect();
    let wireless = |serial: &str| serial.contains("tls-connect") || serial.contains(':');
    let ready = |(s, state): &&(&str, &str)| *state == "device" && !s.is_empty();
    match devices.iter().filter(ready).find(|(s, _)| !wireless(s)).or_else(|| devices.iter().find(ready)) {
        Some((serial, _)) => Ok(serial.to_string()),
        None if devices.iter().any(|(_, s)| *s == "unauthorized") => {
            bail!("unlock the phone and tap Allow on the \"Allow USB debugging?\" prompt")
        }
        None => bail!(
            "no phone found: plug it in with USB debugging on, or turn on Wireless debugging \
             (both in Settings > System > Developer options; pair once for Wi-Fi)"
        ),
    }
}

#[cfg(test)]
mod control_tests {
    use super::control_reply;

    #[test]
    fn replies() {
        let ok = "Result: Bundle[{json={\"state\":\"playing\",\"song\":{\"title\":\"Thunder Road\"}}}]\n";
        assert_eq!(control_reply(ok).unwrap(), "{\"state\":\"playing\",\"song\":{\"title\":\"Thunder Road\"}}");
        let old = "Error while accessing provider:com.jimboyo.localbeat.control\njava.lang.IllegalArgumentException: Unknown authority com.jimboyo.localbeat.control";
        assert!(control_reply(old).unwrap_err().to_string().contains("0.9.11"));
        let refused = "Exception occurred while executing 'call':\njava.lang.SecurityException: LocalBeat control: adb only";
        assert!(control_reply(refused).unwrap_err().to_string().contains("the phone said"));
    }
}
