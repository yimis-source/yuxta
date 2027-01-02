# Changelog

All notable changes to this project are documented here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses [Semantic Versioning](https://semver.org/).

## 0.4.0 - 2027-01-02

### Added

- KDE Plasma Wayland supports two simultaneous virtual outputs in Extend 2, with separate PipeWire streams and per-output input.
- Mirror active outputs and control the desktop through local IPC.
- Share one stream across viewers with keyboard, mouse, pen and touch input.
- Change stream quality live from the device or desktop GUI.
- Select profiles at connection time and run lifecycle and idle hooks.
- Carry optional audio and video over protocol v1, advertise sessions through Avahi and connect through ADB reverse.

### Fixed

- Extend 2 keeps two paired devices connected by default and assigns them to separate monitors, while preserving manual routes and output profiles.
- The GUI recognizes an exited child while waiting for shutdown.
- The session says again when it has removed the virtual monitor.

## 0.3.1 - 2026-12-19

### Changed

- `yuxta up` starts in the background, shows the address and QR code and gives the terminal back; `--foreground` keeps the old behaviour. Its messages go to `$XDG_RUNTIME_DIR/yuxta/up.log`, readable by you only.

### Fixed

- `yuxta down` no longer gives up after 10 s while a slow desktop is still removing the monitor: it waits up to 30 s, says what it is waiting for, and then ends a stuck `yuxta up` and removes the monitor itself.

## 0.3.0 - 2026-12-19

Experimental X11, and a control page for people who do not use a terminal.

### Added

- X11, experimental: the virtual monitor is a video output with nothing plugged in, switched on by `xrandr` with a mode computed as `cvt -r` does; capture through MIT-SHM when DAMAGE reports a change, touch through XTEST. Works with the drivers that allow it (amdgpu, intel); `yuxta doctor` names the free output. Capture and touch tested on a full Xwayland server (58 fps, exact pointer); switching on an output is not tested yet.
- `yuxta gui`: a control page in the browser for people who do not use a terminal, with start and stop, the QR code, whether a device is connected, the measurements and the checks of `yuxta doctor`. It listens on 127.0.0.1 behind a random token and closes a minute after the page. The package adds Yuxta to the applications menu.

### Security

- Scroll from the device is limited to 1000 px per message. A message such as `s 0 1e300` made X11 send about two billion wheel clicks and froze the desktop.
- The queue of touches from the device has a limit: a slow desktop drops touches instead of using more and more memory.
- The encoder refuses a frame whose rows are shorter than the picture is wide, instead of reading past the end of the frame.
- `yuxta gui` reads at most 16 KiB of a request, and opens the browser through a private file so its token never appears on a command line other users can read.

### Fixed

- On X11, `yuxta down` removes only the modes yuxta made (`yuxta-…`), never one the user made, such as `cvt`'s `1920x1080_60.00`.
- On KDE Plasma, yuxta reads its connection to KWin every 2 s, so KWin's messages cannot pile up until it drops the connection and the monitor with it.
- On GNOME, touch goes straight to the remote desktop session instead of through a new D-Bus proxy each time.
- `yuxta record --seconds N` stops on time when the monitor is still.

## 0.2.0 - 2026-12-19

Every major Wayland desktop: Hyprland, Sway, KDE Plasma and GNOME.

### Added

- Sway: the virtual monitor through `swaymsg create_output`, laid out by the same `position` words as on Hyprland. Capture and touch use the wlr protocols, as on Hyprland. Covered by unit tests; not yet run on a real Sway.
- KDE Plasma 6: KWin makes the virtual monitor (`zkde_screencast_unstable_v1`) and streams it over PipeWire, and touch goes through KWin's fake input. KWin only lets programs named in a desktop file do this, so the package installs one and a build from source writes its own on first run. Tested in a nested KWin 6.8: the monitor appears at the requested size, frames arrive at 60 fps, touch moves the pointer, Chrome shows the stream at 20.1 ms p50 / 23.3 ms p95 from capture to drawn, and nothing is left behind on exit.
- GNOME: Mutter makes the virtual monitor (`RecordVirtual`) and takes touch through its remote desktop API over D-Bus, with no dialog, as gnome-remote-desktop does. Not yet run on a real GNOME.
- Capture from a PipeWire stream, for desktops without wlr-screencopy.
- yuxta finds the desktop it runs in by itself, and `yuxta doctor` checks what that desktop needs (PipeWire, KWin's interfaces). An X11 session gets a clear message: X11 is not supported.

### Changed

- The package depends on `libpipewire` instead of `hyprland`; the desktops are optional dependencies.

### Fixed

- Text on a still monitor no longer stays blurry. A keyframe or the last frame of a movement only gets one frame's worth of bits, and a still monitor sends nothing after it, so that blur stayed on screen. Now, 50 ms after the monitor goes still following a keyframe or a big change, the last picture is encoded again 20 times, at the frame rate, each pass correcting what the previous one got wrong, and then nothing more is sent. A big change is told from a redraw of the same pixels, which Hyprland reports every 1.5 s with a blurred layer on screen, by a 64x40 thumbnail of each picture that the GPU makes; small changes such as a cursor or a typed letter already come out sharp and are not repeated. Measured at 2000x1200 and 20 Mbit/s with a terminal full of small text, comparing what the browser drew with the monitor itself: 38.7 dB before, 51.8 dB after. With the monitor still, the session sent 54 KiB/s and used 0.5 % of a core; streaming a changing terminal, 4 % of a core and 12.2 ms p50 from capture to drawn in Chrome on the same PC. These passes are left out of the latency figures.

## 0.1.0 - 2026-12-18

First release: Hyprland only.

### Added

- Workspace with one crate per pipeline piece and the interfaces each backend implements.
- `yuxta doctor`: checks Hyprland and its config API, the Wayland protocols it uses, the GPU render node, VA-API H.264 encoding, the firewall, the port and the local network address, with a fix for each problem.
- Optional configuration in `~/.config/yuxta/config.toml`.
- `yuxta up` creates the virtual monitor (Hyprland, with Lua or classic config) and removes it on Ctrl+C, SIGTERM, SIGHUP or `yuxta down`; flags override the config for one session. A monitor left behind by a killed session is cleaned up by the next `yuxta up` or `yuxta down`.
- Capture of the virtual monitor alone through wlr-screencopy, with no permission dialog; frames arrive only when the monitor changes.
- Low-latency H.264 encoding through FFmpeg: VA-API on the GPU, x264 as the fallback. No B-frames, a keyframe every second or on request, one packet per frame. Capture and encoding run on separate threads, and only the newest frame waits when the encoder is busy.
- `yuxta up` streams the virtual monitor to a browser: an HTTPS server on the local address with a self-signed certificate kept in `~/.local/share/yuxta` (trusted once), a new random token per session, the address and a QR code in the terminal, and a web client that decodes with WebCodecs, falls back to software decoding when the device has no hardware decoder for the stream, and can be installed as an app.
- Touch on the virtual monitor only, through a Wayland virtual pointer tied to that output (no root, no uinput): tap for a left click, hold for a right click, drag with the left button held, two fingers to scroll. A mouse on the device works too.
- The web server bounds every request head in size and time (3 s), and at most 16 connections, 4 per address, may be sending one at once; a connected device does not count.
- Frames stay on the GPU from capture to encoding: Hyprland copies each one into a VA-API surface, the GPU converts its colors, and the encoder reads it there. `yuxta` went from 37 % to 3 % of a core while streaming, Hyprland's extra work halved, and frames reach the encoder 6 ms sooner. Frames go through memory as before where the GPU path is not available, and `yuxta up` says which.
- The stream says its colors (BT.709, limited range), so browsers show them as they were encoded.
- Nothing is captured while no device is connected: with the session open and nobody watching, `yuxta` uses no CPU and the compositor does no extra work. The first frame after a device connects is copied at once, so it never sees an old picture.
- The device keeps its screen on while it shows the monitor (Screen Wake Lock), and takes the lock again when the page comes back.
- `yuxta doctor` checks the two Wayland protocols yuxta uses (screencopy and virtual pointer) instead of PipeWire, the portal and uinput, which it no longer needs, and says plainly that it cannot read ufw's rules without root.
- A `Transport` trait in `yuxta-core`, like the other four pieces of the pipeline.
- Hyprland may take up to 10 s to apply the virtual monitor's mode, up from 3 s, which a busy desktop sometimes needed.
- `yuxta status | head` and `yuxta pair | head` end quietly.
- The PKGBUILD builds and passes its tests with `makepkg` (C link-time optimization is off, since it breaks linking aws-lc into a Rust binary).
- Real latency, measured on the device: its clock follows the server's, and every frame counts from when Hyprland presented it to when the device drew it. `yuxta status` shows the median, the 95th percentile and how much of it was the trip. A device that decodes slower than the stream skips to the next keyframe instead of falling behind.
- `yuxta pair` shows the running session's address and QR code again; `yuxta status` shows the session, whether a device is connected, and its measurements.
- The device reconnects by itself and picks up the stream without restarting the session. The server pings it every 2 s and drops it after 10 s of silence, and `yuxta up` stops by itself after `disconnect_timeout_s` (300 s by default, `--disconnect-timeout`) without a device once one has connected.
