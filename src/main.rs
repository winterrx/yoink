//! yoink — yank a Bluetooth audio device between hosts.
//!
//! Wraps `blueutil` (Homebrew) on macOS. Optional integration with
//! `switchaudio-osx` to route the system audio output to the device after
//! a successful grab.

use std::collections::HashMap;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use clap::{Parser, Subcommand};
use serde::{Deserialize, Serialize};

const DEFAULT_WAIT_SECONDS: u64 = 300;
const GRAB_CONFIRM_TIMEOUT: Duration = Duration::from_secs(8);
const RELEASE_CONFIRM_TIMEOUT: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Parser, Debug)]
#[command(
    name = "yoink",
    version,
    about = "yank a Bluetooth audio device between hosts (macOS)",
    long_about = "yoink wraps `blueutil` to grab/release a paired Bluetooth audio \
                  device on macOS. Useful for pulling AirPods or other earbuds \
                  from a phone or tablet to your Mac with one command."
)]
struct Cli {
    /// Case-insensitive substring of the paired device name.
    /// Falls back to $YOINK_DEVICE, then the device saved with `yoink link`.
    /// Required for everything except `list`, `link`, and `unlink`.
    #[arg(short, long, env = "YOINK_DEVICE", global = true)]
    device: Option<String>,

    /// Verbose logs (repeat for more: -v info, -vv debug).
    #[arg(short, long, global = true, action = clap::ArgAction::Count)]
    verbose: u8,

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Force this Mac to connect to the device (yanks it from another host).
    Grab,
    /// Disconnect the device from this Mac.
    Release,
    /// Grab if disconnected, release if connected.
    Toggle,
    /// Print connection state. Exit code: 0 connected, 1 disconnected, 2 not found.
    Status,
    /// List all paired Bluetooth devices.
    List,
    /// Poll until the device becomes reachable, then grab.
    Wait {
        /// Maximum seconds to keep retrying.
        #[arg(long, default_value_t = DEFAULT_WAIT_SECONDS)]
        timeout: u64,
    },
    /// Save a default device so future commands don't need --device.
    /// With no name, picks interactively from paired devices.
    Link {
        /// Case-insensitive substring of a paired device name.
        /// Multiple words are joined, so `yoink link SESH 2` works.
        #[arg(trailing_var_arg = true)]
        name: Vec<String>,
    },
    /// Forget the saved default device.
    Unlink,
}

#[derive(Debug, Deserialize)]
struct Device {
    address: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    connected: bool,
    #[serde(default)]
    paired: bool,
}

impl Device {
    fn display_name(&self) -> &str {
        self.name.as_deref().unwrap_or("(unnamed)")
    }
}

#[derive(Copy, Clone)]
enum Level {
    Error,
    Info,
    Debug,
}

struct Logger {
    verbosity: u8,
}

impl Logger {
    fn log(&self, level: Level, msg: &str) {
        let (label, show) = match level {
            Level::Error => ("ERROR", true),
            Level::Info => ("INFO", self.verbosity >= 1),
            Level::Debug => ("DEBUG", self.verbosity >= 2),
        };
        if show {
            eprintln!("[{}] {}", label, msg);
        }
    }
    fn err(&self, m: &str) { self.log(Level::Error, m); }
    fn info(&self, m: &str) { self.log(Level::Info, m); }
    fn dbg(&self, m: &str) { self.log(Level::Debug, m); }
}

fn require_blueutil() -> Result<()> {
    Command::new("blueutil")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| anyhow!("could not run `blueutil` (install with `brew install blueutil`): {e}"))?;
    Ok(())
}

/// Reads user-set Bluetooth nicknames from `system_profiler`, keyed by
/// normalized MAC. Works around a `blueutil` quirk where a connected device
/// reports its GAP-advertised name (e.g. "AirPods Pro") instead of the user's
/// renamed nickname (e.g. "SESH 2") shown in System Settings.
fn nickname_overrides() -> HashMap<String, String> {
    let out = match Command::new("system_profiler")
        .args(["SPBluetoothDataType", "-json"])
        .output()
    {
        Ok(o) if o.status.success() => o,
        _ => return HashMap::new(),
    };
    let v: serde_json::Value = match serde_json::from_slice(&out.stdout) {
        Ok(v) => v,
        Err(_) => return HashMap::new(),
    };
    let mut map = HashMap::new();
    let Some(top) = v.get("SPBluetoothDataType").and_then(|x| x.as_array()) else {
        return map;
    };
    for entry in top {
        for key in ["device_connected", "device_not_connected"] {
            let Some(arr) = entry.get(key).and_then(|x| x.as_array()) else {
                continue;
            };
            for item in arr {
                let Some(obj) = item.as_object() else { continue };
                for (name, info) in obj {
                    let Some(addr) = info.get("device_address").and_then(|x| x.as_str()) else {
                        continue;
                    };
                    map.insert(normalize_mac(addr), name.clone());
                }
            }
        }
    }
    map
}

fn paired_devices() -> Result<Vec<Device>> {
    let out = Command::new("blueutil")
        .args(["--paired", "--format", "json"])
        .output()
        .context("failed to run `blueutil --paired`")?;
    if !out.status.success() {
        bail!(
            "`blueutil --paired` failed (exit {:?}): {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let mut devices: Vec<Device> = serde_json::from_slice(&out.stdout)
        .context("could not parse blueutil JSON output")?;
    let nicknames = nickname_overrides();
    for d in devices.iter_mut() {
        if let Some(nick) = nicknames.get(&normalize_mac(&d.address)) {
            d.name = Some(nick.clone());
        }
    }
    Ok(devices)
}

fn looks_like_mac(s: &str) -> bool {
    let parts: Vec<&str> = s.split(|c| c == ':' || c == '-').collect();
    parts.len() == 6
        && parts
            .iter()
            .all(|p| p.len() == 2 && p.chars().all(|c| c.is_ascii_hexdigit()))
}

fn normalize_mac(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_hexdigit())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

fn find_device(query: &str) -> Result<Device> {
    let devices = paired_devices()?;

    if looks_like_mac(query) {
        let q = normalize_mac(query);
        for d in devices {
            if normalize_mac(&d.address) == q {
                return Ok(d);
            }
        }
        bail!(
            "no paired device with address {query}. Run `yoink list` to see what's available."
        );
    }

    let q = query.to_lowercase();
    let mut matches: Vec<Device> = devices
        .into_iter()
        .filter(|d| {
            d.name
                .as_deref()
                .map(|n| n.to_lowercase().contains(&q))
                .unwrap_or(false)
        })
        .collect();
    match matches.len() {
        0 => bail!(
            "no paired device matches \"{query}\". Run `yoink list` to see what's available."
        ),
        1 => Ok(matches.remove(0)),
        n => {
            let names: Vec<&str> = matches.iter().map(|d| d.display_name()).collect();
            bail!(
                "{n} paired devices match \"{query}\": {}. Refine the substring with --device.",
                names.join(", ")
            )
        }
    }
}

fn is_connected(address: &str) -> Result<bool> {
    let out = Command::new("blueutil")
        .args(["--is-connected", address])
        .output()
        .context("failed to run `blueutil --is-connected`")?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    Ok(stdout.trim() == "1")
}

fn blueutil_connect(address: &str, log: &Logger) -> Result<bool> {
    log.dbg(&format!("blueutil --connect {address}"));
    let status = Command::new("blueutil")
        .args(["--connect", address])
        .status()
        .context("failed to run `blueutil --connect`")?;
    Ok(status.success())
}

fn blueutil_disconnect(address: &str, log: &Logger) -> Result<bool> {
    log.dbg(&format!("blueutil --disconnect {address}"));
    let status = Command::new("blueutil")
        .args(["--disconnect", address])
        .status()
        .context("failed to run `blueutil --disconnect`")?;
    Ok(status.success())
}

fn switchaudio_set_output(name: &str, log: &Logger) {
    if Command::new("SwitchAudioSource")
        .arg("-h")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_err()
    {
        log.dbg("SwitchAudioSource not installed; skipping audio routing (`brew install switchaudio-osx`)");
        return;
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let listing = Command::new("SwitchAudioSource")
            .args(["-a", "-t", "output"])
            .output();
        if let Ok(out) = listing {
            let outputs = String::from_utf8_lossy(&out.stdout);
            if outputs.lines().any(|l| l == name) {
                if Command::new("SwitchAudioSource")
                    .args(["-t", "output", "-s", name])
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false)
                {
                    log.info(&format!("audio output set to \"{name}\""));
                    return;
                }
            }
        }
        sleep(Duration::from_millis(300));
    }
    log.info(&format!(
        "\"{name}\" did not appear in audio outputs within 3s; left output unchanged"
    ));
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Config {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    device: Option<String>,
}

fn config_path() -> Result<PathBuf> {
    let home = std::env::var("HOME").context("$HOME not set")?;
    Ok(PathBuf::from(home)
        .join(".config")
        .join("yoink")
        .join("config.json"))
}

fn read_config() -> Result<Config> {
    let path = config_path()?;
    if !path.exists() {
        return Ok(Config::default());
    }
    let raw = std::fs::read_to_string(&path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    let cfg: Config = serde_json::from_str(&raw)
        .with_context(|| format!("failed to parse {}", path.display()))?;
    Ok(cfg)
}

fn write_config(cfg: &Config) -> Result<()> {
    let path = config_path()?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    let json = serde_json::to_string_pretty(cfg)?;
    std::fs::write(&path, json)
        .with_context(|| format!("failed to write {}", path.display()))?;
    Ok(())
}

fn require_device(cli: &Cli) -> Result<String> {
    if let Some(d) = cli.device.clone() {
        return Ok(d);
    }
    if let Ok(cfg) = read_config() {
        if let Some(d) = cfg.device {
            return Ok(d);
        }
    }
    bail!("no device specified. Run `yoink link` to pick one, or pass --device / set $YOINK_DEVICE.")
}

fn cmd_list() -> Result<()> {
    require_blueutil()?;
    let devices = paired_devices()?;
    println!("{:<24} {:<22} {:<10} {}", "NAME", "ADDRESS", "CONNECTED", "PAIRED");
    for d in devices {
        println!(
            "{:<24} {:<22} {:<10} {}",
            d.display_name(),
            d.address,
            d.connected,
            d.paired
        );
    }
    Ok(())
}

fn pick_device_interactively(devices: Vec<Device>) -> Result<Device> {
    println!("Paired Bluetooth devices:");
    for (i, d) in devices.iter().enumerate() {
        let conn = if d.connected { " [connected]" } else { "" };
        println!(
            "  {:>2}. {:<24} {}{}",
            i + 1,
            d.display_name(),
            d.address,
            conn
        );
    }
    print!("Select device [1-{}]: ", devices.len());
    io::stdout().flush().ok();
    let mut line = String::new();
    io::stdin()
        .lock()
        .read_line(&mut line)
        .context("failed to read selection")?;
    let n: usize = line
        .trim()
        .parse()
        .with_context(|| format!("\"{}\" is not a number", line.trim()))?;
    if n < 1 || n > devices.len() {
        bail!("selection out of range (1-{})", devices.len());
    }
    let mut devices = devices;
    Ok(devices.remove(n - 1))
}

fn cmd_link(name_parts: Vec<String>, log: &Logger) -> Result<()> {
    require_blueutil()?;
    let devices = paired_devices()?;
    if devices.is_empty() {
        bail!("no paired Bluetooth devices found. Pair the device in System Settings first.");
    }

    let chosen = if name_parts.is_empty() {
        pick_device_interactively(devices)?
    } else {
        let query = name_parts.join(" ");
        find_device(&query)?
    };

    let display = chosen.display_name().to_string();
    let mut cfg = read_config().unwrap_or_default();
    cfg.device = Some(chosen.address.clone());
    write_config(&cfg)?;

    println!("linked \"{}\" ({})", display, chosen.address);
    log.info(&format!("config: {}", config_path()?.display()));
    log.info("pinned by address — survives device renames on (re)connect");
    log.info("override anytime with --device or $YOINK_DEVICE");
    Ok(())
}

fn cmd_unlink(log: &Logger) -> Result<()> {
    let path = config_path()?;
    let mut cfg = read_config().unwrap_or_default();
    match cfg.device.take() {
        Some(prev) => {
            write_config(&cfg)?;
            println!("unlinked \"{prev}\"");
            log.info(&format!("config: {}", path.display()));
        }
        None => println!("no device was linked"),
    }
    Ok(())
}

fn cmd_status(cli: &Cli, log: &Logger) -> Result<i32> {
    require_blueutil()?;
    let query = require_device(cli)?;
    let dev = match find_device(&query) {
        Ok(d) => d,
        Err(e) => {
            log.err(&e.to_string());
            return Ok(2);
        }
    };
    if is_connected(&dev.address)? {
        log.info(&format!("\"{}\" ({}) is CONNECTED", dev.display_name(), dev.address));
        println!("connected");
        Ok(0)
    } else {
        log.info(&format!("\"{}\" ({}) is DISCONNECTED", dev.display_name(), dev.address));
        println!("disconnected");
        Ok(1)
    }
}

fn cmd_grab(cli: &Cli, log: &Logger) -> Result<()> {
    require_blueutil()?;
    let query = require_device(cli)?;
    let dev = find_device(&query)?;
    log.info(&format!("grab: target \"{}\" ({})", dev.display_name(), dev.address));

    if is_connected(&dev.address)? {
        log.info("grab: already connected, no-op");
        return Ok(());
    }

    let started = Instant::now();
    if !blueutil_connect(&dev.address, log)? {
        bail!("blueutil --connect failed (device asleep, out of range, or radio off?)");
    }

    while started.elapsed() < GRAB_CONFIRM_TIMEOUT {
        if is_connected(&dev.address)? {
            log.info(&format!(
                "grab: \"{}\" connected in {:.1}s",
                dev.display_name(),
                started.elapsed().as_secs_f32()
            ));
            switchaudio_set_output(dev.display_name(), log);
            return Ok(());
        }
        sleep(POLL_INTERVAL);
    }
    bail!(
        "\"{}\" did not reach connected state within {}s",
        dev.display_name(),
        GRAB_CONFIRM_TIMEOUT.as_secs()
    )
}

fn cmd_release(cli: &Cli, log: &Logger) -> Result<()> {
    require_blueutil()?;
    let query = require_device(cli)?;
    let dev = find_device(&query)?;
    log.info(&format!("release: target \"{}\" ({})", dev.display_name(), dev.address));

    if !is_connected(&dev.address)? {
        log.info("release: already disconnected, no-op");
        return Ok(());
    }

    if !blueutil_disconnect(&dev.address, log)? {
        bail!("blueutil --disconnect failed");
    }

    let started = Instant::now();
    while started.elapsed() < RELEASE_CONFIRM_TIMEOUT {
        if !is_connected(&dev.address)? {
            log.info(&format!("release: \"{}\" disconnected", dev.display_name()));
            log.info("note: the other host will only re-grab the device if it's the active sink (e.g. tap play, or wire up a Shortcut on the phone)");
            return Ok(());
        }
        sleep(POLL_INTERVAL);
    }
    bail!(
        "\"{}\" still shows connected after {}s",
        dev.display_name(),
        RELEASE_CONFIRM_TIMEOUT.as_secs()
    )
}

fn cmd_toggle(cli: &Cli, log: &Logger) -> Result<()> {
    require_blueutil()?;
    let query = require_device(cli)?;
    let dev = find_device(&query)?;
    if is_connected(&dev.address)? {
        cmd_release(cli, log)
    } else {
        cmd_grab(cli, log)
    }
}

fn cmd_wait(cli: &Cli, log: &Logger, timeout_secs: u64) -> Result<()> {
    require_blueutil()?;
    let query = require_device(cli)?;
    let dev = find_device(&query)?;
    log.info(&format!(
        "wait: target \"{}\" ({}); timeout {}s",
        dev.display_name(),
        dev.address,
        timeout_secs
    ));

    if is_connected(&dev.address)? {
        log.info("wait: already connected, no-op");
        return Ok(());
    }

    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    let mut attempt = 0u32;
    while Instant::now() < deadline {
        attempt += 1;
        log.dbg(&format!("wait: attempt #{attempt}"));
        if blueutil_connect(&dev.address, log)? {
            let confirm_deadline = Instant::now() + GRAB_CONFIRM_TIMEOUT;
            while Instant::now() < confirm_deadline {
                if is_connected(&dev.address)? {
                    log.info(&format!(
                        "wait: \"{}\" connected on attempt #{attempt}",
                        dev.display_name()
                    ));
                    switchaudio_set_output(dev.display_name(), log);
                    return Ok(());
                }
                sleep(POLL_INTERVAL);
            }
        }
        sleep(Duration::from_secs(2));
    }
    bail!(
        "timed out after {timeout_secs}s without connecting to \"{}\"",
        dev.display_name()
    )
}

fn main() {
    let cli = Cli::parse();
    let log = Logger { verbosity: cli.verbose };

    let result: Result<i32> = match &cli.cmd {
        Cmd::List => cmd_list().map(|_| 0),
        Cmd::Status => cmd_status(&cli, &log),
        Cmd::Grab => cmd_grab(&cli, &log).map(|_| 0),
        Cmd::Release => cmd_release(&cli, &log).map(|_| 0),
        Cmd::Toggle => cmd_toggle(&cli, &log).map(|_| 0),
        Cmd::Wait { timeout } => cmd_wait(&cli, &log, *timeout).map(|_| 0),
        Cmd::Link { name } => cmd_link(name.clone(), &log).map(|_| 0),
        Cmd::Unlink => cmd_unlink(&log).map(|_| 0),
    };

    match result {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("error: {e:#}");
            std::process::exit(1);
        }
    }
}
