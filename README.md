# yoink

> Yank a paired Bluetooth audio device from another host onto your Mac with one command.

`yoink` is a tiny Rust CLI that wraps [`blueutil`](https://github.com/toy/blueutil)
to do the one thing macOS makes annoying: forcibly grab your earbuds/headphones
back from your phone, tablet, or other Mac. Optionally also routes the system
audio output to the device so you don't have to click the menu bar after.

## Why this exists

macOS's "automatic device switching" for AirPods works… sometimes. When it
doesn't, the standard fix is opening Bluetooth preferences, finding the
device, hitting Connect, and then maybe also switching the system audio
output. `yoink grab` does all of that in ~1s.

```text
$ yoink -d "my buds" grab
[INFO] grab: target "My Buds" (xx-xx-xx-xx-xx-xx)
[INFO] grab: "My Buds" connected in 1.2s
[INFO] audio output set to "My Buds"
```

## Install

```bash
# 1. Install dependencies (Homebrew)
brew install blueutil
brew install switchaudio-osx   # optional — enables auto audio routing

# 2. Install yoink
cargo install --git https://github.com/winterrx/yoink

# or, from a clone:
git clone https://github.com/winterrx/yoink && cd yoink
cargo install --path .
```

Requires macOS and Rust (1.75+). The binary is ~1 MB after `strip`.

## Usage

```text
yoink [OPTIONS] <COMMAND>

Commands:
  grab     Force this Mac to connect to the device (yanks it from another host)
  release  Disconnect the device from this Mac
  toggle   Grab if disconnected, release if connected
  status   Print connection state. Exit code: 0 connected, 1 disconnected, 2 not found
  list     List all paired Bluetooth devices
  wait     Poll until the device becomes reachable, then grab

Options:
  -d, --device <DEVICE>   Substring of the paired device name [env: YOINK_DEVICE]
  -v, --verbose...        Repeat for more verbosity (-v info, -vv debug)
  -V, --version
  -h, --help
```

The `--device` value is a **case-insensitive substring** of the paired
device's display name. If multiple devices match, `yoink` errors out and
shows the candidates so you can refine.

### Examples

```bash
# See what's paired
yoink list

# Grab a specific pair of earbuds (substring of the BT name)
yoink -d buds grab

# Persist the device for the session
export YOINK_DEVICE="My Buds"
yoink grab
yoink release
yoink toggle

# Wait for the case to be opened, then grab
yoink wait                       # default 5-min timeout
yoink wait --timeout 60          # 1 min

# Scriptable: status exits 0=connected, 1=disconnected, 2=not found
if yoink status >/dev/null; then
  echo "buds are on the Mac"
fi
```

## How it works

- **grab** = `blueutil --connect <addr>` to the resolved device, then poll
  `--is-connected` until the link is up (or 8 s timeout). On success, if
  `SwitchAudioSource` is on `PATH`, set the macOS audio output to the device.
- **release** = `blueutil --disconnect <addr>` and confirm the device is
  no longer connected.
- **wait** = retry `--connect` every ~2 s until the device is reachable.
  Useful as a "pair on case open" kind of trigger.

## Limitations

- **macOS only.** `blueutil` is a macOS tool; no Linux or Windows port here.
- **Mac → phone is half-hacked.** `release` cleanly disconnects on the Mac,
  but the phone will only re-grab the device if it's the active sink (e.g.
  you tap play in Music, or you wired up an iOS Shortcut). There is no
  Bluetooth "push to other host" primitive — every host has to *initiate*
  the connection itself. Best clean path: build a one-tap "Connect to my
  buds" Shortcut on the phone.
- **Earbuds in a closed case can't be woken.** The device has to be
  advertising (case open or in-ear) for a host to connect.

## License

MIT — see [LICENSE](./LICENSE).
