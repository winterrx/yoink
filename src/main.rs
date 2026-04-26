//! yoink — yank a Bluetooth audio device between hosts.
//!
//! Wraps `blueutil` (Homebrew) on macOS. Optional integration with
//! `switchaudio-osx` to route the system audio output to the device after
//! a successful grab.

use std::process::{Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use clap::{Parser, Subcommand};
use serde::Deserialize;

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
    /// Defaults to $YOINK_DEVICE if set. Required for everything except `list`.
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
    let devices: Vec<Device> = serde_json::from_slice(&out.stdout)
        .context("could not parse blueutil JSON output")?;
    Ok(devices)
}

fn find_device(query: &str) -> Result<Device> {
    let q = query.to_lowercase();
    let mut matches: Vec<Device> = paired_devices()?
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

fn require_device(cli: &Cli) -> Result<String> {
    cli.device
        .clone()
        .ok_or_else(|| anyhow!("no device specified. Pass --device or set $YOINK_DEVICE."))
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
    };

    match result {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("error: {e:#}");
            std::process::exit(1);
        }
    }
}
