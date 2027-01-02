# Yuxta

**Your tablet, to one side.** [yimis-source.github.io/yuxta](https://yimis-source.github.io/yuxta/)

![yuxta up prints a QR code, the tablet shows the virtual monitor, yuxta down turns it off](docs/demo.gif)

The tablet screen in the demo is a real recording of the virtual monitor. [Watch it as video](https://yimis-source.github.io/yuxta/#demo).

Yuxta turns any device with a browser (a tablet, a phone, another computer) into a real extended monitor for a Linux PC. Run one command on the PC, open the link or scan the QR code on the device, and you see and control the virtual monitor by touch. Nothing is installed on the device.

> **Status: 0.4.0.** Hyprland, Sway, KDE Plasma and GNOME on Wayland, plus experimental X11. New in 0.4: two devices at once on two monitors (Extend 2), mirror mode, keyboard, audio, USB through adb, profiles and hooks, and a control center in `yuxta gui`. See [Desktops](#desktops) for how each one was tested, and [Performance](#performance) for what was measured.

## Requirements

- Linux on Wayland with **Hyprland**, **Sway**, **KDE Plasma 6** or **GNOME**, or **X11** (experimental, see [Desktops](#desktops)). yuxta finds which one it runs in by itself.
- PipeWire, on KDE Plasma and GNOME.
- FFmpeg (for VA-API and libx264 encoding).
- A GPU with VA-API H.264 encoding (AMD or Intel). Software encoding is the fallback.
- The PC and device on the same local network, or an Android USB data cable and Android platform-tools.
- On the device: a browser with WebCodecs H.264 decoding, such as a recent Chrome or Edge (only Chrome has been tested). The screen stays on while it shows the monitor, where the browser supports it.

## Install

From source:

```sh
(cd web && npm ci)
cargo build --release
install -Dm755 target/release/yuxta ~/.local/bin/yuxta
```

On Arch Linux, build the package with the PKGBUILD in this repository:

```sh
git clone https://github.com/yimis-source/yuxta.git
cd yuxta/packaging && makepkg -si
```

An AUR package is coming.

## Usage

| Command | What it does |
|---|---|
| `yuxta up` | Creates the virtual monitor, starts streaming in the background and shows the URL and QR code; `--foreground` keeps it in the terminal until Ctrl+C |
| `yuxta mirror [output]` | Shares an active output with the same streaming options as up |
| `yuxta adb` | Starts a USB-only session for Android |
| `yuxta ipc` | Controls the local desktop from the CLI or a hook |
| `yuxta down` | Stops everything and removes the virtual monitor |
| `yuxta pair` | Shows the running session's address and QR code again |
| `yuxta doctor` | Checks the compositor, dependencies, GPU, firewall and network, with a fix for each problem |
| `yuxta status` | Shows the active session, connected devices and latency |
| `yuxta gui` | Opens the local control center with preview, mode switching, device routing, input test, pairing and PC checks. The package also adds Yuxta to the applications menu |

## Configuration

Every key is optional; command-line flags win over the file. `~/.config/yuxta/config.toml`:

```toml
monitor_name = "YUXTA"
width = 2000
height = 1200
refresh_hz = 60
position = "auto-right"
bitrate_kbps = 20000
port = 7420
disconnect_timeout_s = 300
max_devices = 1
audio = false
discovery = false
```

### Control center

Run `yuxta gui` to start a session or manage one already running. Extend 2 accepts two devices even with the default `max_devices = 1`; outside Extend 2, that default keeps reconnect takeover. Set `max_devices` higher to allow more devices. Open the control page in a browser with WebCodecs H.264 support.

- **Mirror** duplicates an active connector. **Extend 1** creates one virtual monitor. **Extend 2** adds a second with the same size and refresh rate. Hyprland, KDE Plasma Wayland and Sway 1.8+ support two outputs. KDE can add or remove the second output while running; switching between Mirror and Extend still requires a restart. On Sway 1.7 Extend 2 is unavailable and a single headless monitor can remain until Sway restarts.
- On GNOME and X11, stop the session and choose **Mirror** or **Default mode** before starting again. These backends support a single source. On KDE Plasma, switching between Mirror and Extend also requires a restart. A restart changes the pairing link.
- The read-only **Live preview** works without a paired device and uses no device slot. With profiles, choose a mode to use global settings immediately or let the first device select the initial profile. In Extend 2 the preview selector changes only what you see locally.
- Under **Devices & input test**, select a monitor for each device. In Extend 2 the first two devices default to separate monitors; manual assignments and output profiles take precedence. Viewers keep their connections. Returning to one output moves everyone to monitor 1. Bringing back the second restores assignments for connected devices. The last input and its receipt time confirm delivery to the server. Text content stays hidden. Check the desktop itself to verify the application received the input.

### Share and control a session

- Use `yuxta mirror DP-1` for an existing connector. Omitting the name selects the first active output after filtering common virtual names. Specify a name on nested desktops or when the choice matters. Stopping a mirror leaves the output enabled.
- `yuxta up --max-devices 3` lets three viewers share one output. The default of one keeps reconnect takeover. At larger limits a full session turns new viewers away. Each viewer has separate gesture, held-key and button state. The desktop still has one cursor and keyboard focus.
- Open **Controls** on the device for the keyboard, absolute or relative mouse and shared video settings. In `yuxta gui`, use **Apply to all devices**. Both send bitrate (500–200000 kbit/s), scale (25–100%) and target fps (1–240) together. Scaling changes the stream size, leaving desktop geometry intact. Capture and display refresh limit actual fps.
- For pressure and tilt use `YUXTA_TABLET=1 yuxta up` with access to `/dev/uinput` and map **Yuxta pen** in the compositor. Otherwise pen contact becomes a pointer drag. X11 and KWin text entry assumes US ASCII. See [browser controls](web/README.md).
- `--audio` sends the default sink's audio via `parec` from PulseAudio or pipewire-pulse. Tap **Enable sound** for playback. Every v1 viewer receives PCM when audio is on, including muted viewers. Audio and video share the socket without precise lip sync.
- `--discovery` requires `avahi-publish-service` and avahi-daemon. It advertises `_yuxta._tcp` on the LAN with version and TLS flags. Pair separately for the secret link.
- `yuxta adb` is shorthand for `yuxta up --usb`. Connect one Android device, enable USB debugging and accept the authorization prompt. Open the printed loopback HTTPS link on the device. The server uses `adb reverse` and skips discovery. See the [USB test and Android plan](docs/apk-plan.md) and [wire protocol](docs/protocol-v1.md).

### Profiles and hooks

Append any of these sections to the configuration. With profiles present, `yuxta up` publishes the QR first. The first authenticated viewer selects the initial mode and stream settings by case-insensitive device name substring, in file order. A missing or empty `device` matches all. Unmatched viewers get the usual extension. Without profiles the monitor starts immediately as before. Explicit `yuxta mirror` bypasses initial profile selection.

```toml
[hooks]
on_session_up = ['notify-send "Yuxta" "Ready on $YUXTA_MONITOR"']
on_device_connect = ['notify-send "Yuxta" "$YUXTA_DEVICE connected"']
on_device_disconnect = ['notify-send "Yuxta" "$YUXTA_DEVICE disconnected"']
on_idle = ['notify-send "Yuxta" "Idle timeout"']
on_session_down = ['notify-send "Yuxta" "Stopped"']
on_error = ['notify-send "Yuxta error" "$YUXTA_ERROR"']

[[profiles]]
name = "Desk tablet"
device = "tablet"
mode = "extend"
output = "2" # preferred monitor when Extend 2 is active
width = 1600
height = 1000
refresh_hz = 60
position = "auto-right"
bitrate_kbps = 16000
encoder = "auto"

[[profiles]]
name = "Presenter"
device = "phone"
mode = "mirror"
output = "DP-1"
encoder = "x264"
```

Use the device name field in **Controls** to set the label for future sessions, or append `&device=Tablet` to the pairing URL. By default the browser derives a label from its platform. Initial settings persist across reconnects until changed in the control center. For each device, an extension profile can prefer `output = "1"` (default) or `output = "2"`. A manual assignment lasts for that connection. A mirror profile uses `output` for a connector name. Encoder choices are `auto` (VA-API with software fallback), `vaapi` and `x264`. A mirror uses the output's geometry. The last disconnect arms `disconnect_timeout_s` (default 300, zero disables it). Reconnecting cancels the timer. Expiry queues `on_idle` and stops the session.

Hooks run in order via `/bin/sh -c` as the desktop user. For example, to move the focused window on Hyprland or Sway, set `on_device_connect = ['yuxta ipc move-window "$YUXTA_MONITOR"']`. See [desktop IPC coverage](docs/adding-a-backend.md) for workspace assignment, scale, transform and native commands.

Hooks receive `YUXTA_EVENT`, `YUXTA_DEVICE`, `YUXTA_DEVICE_ID`, `YUXTA_PROFILE`, `YUXTA_MODE`, `YUXTA_MONITOR`, `YUXTA_WIDTH`, `YUXTA_HEIGHT`, `YUXTA_RESOLUTION` and `YUXTA_ERROR`. Device names are untrusted. Quote expansions and never evaluate them as shell code. Keep commands short. The worker queues up to 128 events and waits up to three seconds at exit. Session errors and optional service failures trigger `on_error`. Hook failures go to the log without triggering further hooks.

## Security

- A new random token for every session; connections without it are refused.
- Listens only on the local network address, never on the internet.
- Anyone holding the link can view the output, send keyboard input to the focused window, control the pointer and change shared quality. Relative mouse motion can cross outputs. Only share the link with trusted devices.
- Always over TLS, with a self-signed certificate made for your local address on first use and kept, with its private key readable only by you, in `~/.local/share/yuxta/`. Browsers need a secure page for the video decoder and the app install, so there is no plain-HTTP mode. The first time, the browser warns about the certificate; accept it once.

See [SECURITY.md](SECURITY.md) to report a vulnerability.

## Experimental verification

On Hyprland in Extend 2, with two 2000x1200 virtual monitors and the first device pinned to monitor 1 before the second one connected, two headless Chrome viewers each decoded about 20 frames a second on their own monitor for the whole test, and a tap on each one moved the pointer to its own monitor.

Two headless Chrome viewers on the same host received a 960×640 Xvfb mirror, then switched live to 480×320, x264 at 3500 kbit/s and a target of 25 fps with audio enabled. The desktop alternated solid colors roughly every 100 ms. In one short `yuxta status` sample, viewer 1 reported 4.5 ms p50 and 6.4 ms p95 over 51 frames, viewer 2 reported 4.8 ms p50 and 6.2 ms p95 over 52 frames. X11 timestamps the frame after the shared memory copy and the browser measures through canvas draw. This synthetic check excludes physical display, USB and Wi-Fi latency.

## Performance

Measured, not estimated, on one machine: AMD Ryzen with Radeon Vega (Renoir) graphics, Mesa 26.3 VA-API, Hyprland 0.57, a 2000x1200 virtual monitor at 60 Hz, 20 Mbit/s, with a terminal printing the time every 10 ms so every frame changes. The device was Google Chrome on the same PC, without a window and decoding in software, reached over the local address. A real tablet is measured further down.

With VA-API, frames never pass through the CPU: Hyprland copies each one into a GPU surface the encoder made, the GPU's video processor converts its colors, and the encoder reads it from there. Where that is not possible, frames go through memory instead, as the first table row shows.

| What | Frames on the GPU (default) | Frames through memory (fallback) |
| --- | --- | --- |
| CPU of `yuxta`, streaming | 3 % of one core | 37 % of one core |
| Extra CPU for Hyprland, streaming | about 15 % of one core | about 31 % of one core |
| GPU busy, streaming | 91 % | 96 % |
| Captured to encoded | 13.0 ms p50, 19.5 ms p95 | 19.0 ms p50, 23.7 ms p95 |
| Frames per second | 59.1, none dropped | 58.3, none dropped |

| What | Result |
| --- | --- |
| Captured to arrived on the device | 23 ms p50 |
| Captured to drawn on the device | 39 to 44 ms p50, 52 to 75 ms p95 |
| CPU of `yuxta` with the session open and no device | 0 % (nothing is captured) |
| CPU of `yuxta` with a device and a still monitor | 0.5 % of one core, 54 KiB/s sent |
| Encoding, libx264 fallback without VA-API | 59.9 frames/s, about one CPU core |

The GPU reading is coarse: this desktop alone keeps it 56 % busy with the same terminal running.

How it is measured: the device keeps its clock in step with the server's over the WebSocket, and for every frame takes the time it was drawn minus the time Hyprland presented that frame on the virtual monitor. It sends the median and 95th percentile every 5 s, and `yuxta status` shows the latest. This leaves out the time before Hyprland presents the frame and the time the device's own screen takes to show it.

Here about half the time went to software decoding in the browser. With Google Chrome in a window on the same PC instead, after the changes below, captured to drawn was 12.2 ms p50 and 16.8 ms p95 over 300 frames, with `yuxta` at 4 % of one core.

### A still monitor stays sharp

Every frame gets the same share of the bitrate, so a keyframe, or the last frame of a scroll, comes out soft, and a still monitor sends nothing after it to fix that. Once the monitor has been still for 50 ms after a keyframe or a big change, Yuxta encodes the last picture again 20 times, each pass correcting what the one before got wrong, then stops. The GPU makes a 64x40 thumbnail of every picture to tell a big change from a small one (a cursor, a typed letter, which a frame already draws sharply) or from a redraw of the same pixels, which Hyprland reports every 1.5 s while a blurred layer is on screen.

Measured with a terminal full of small text at 2000x1200 and 20 Mbit/s, comparing what Chrome drew with the monitor itself: 38.7 dB without these passes, 51.9 dB with them. The passes are not new frames, so they are left out of the latency figures.

### On a real tablet over Wi-Fi

A window dragged back and forth across the tablet's monitor for a minute, about 56 moves a second, so the picture never stops changing (about 3,800 frames, in 13 reports of 5 s each):

| What | Result |
| --- | --- |
| Captured to drawn on the tablet, p50 | 39 to 41.5 ms in every report |
| Captured to arrived on the tablet, p50 | about 20 ms |
| Network round trip | 5 to 8 ms |
| Frames shown | about 58 a second |

The median held the same from the first report to the last. To measure it on yours: run `yuxta up`, open the address on the tablet, move something on the virtual monitor, and run `yuxta status`. If the device cannot keep up, it skips to the next keyframe instead of falling further behind.

## Desktops

| Desktop | Virtual monitor | Capture | Touch | Tested |
|---|---|---|---|---|
| Hyprland | `hyprctl output create headless` | wlr-screencopy, on the GPU | wlr-virtual-pointer | On a real tablet |
| Sway | `swaymsg create_output` (named `HEADLESS-N`) | wlr-screencopy, on the GPU | wlr-virtual-pointer | Unit tests only: no Sway on the test machine |
| KDE Plasma 6 | KWin's `zkde_screencast` virtual output | PipeWire, through memory | KWin fake input | In a nested KWin 6.8: monitor, 60 fps capture, touch and Chrome showing the stream (20 ms p50) |
| GNOME | Mutter's `RecordVirtual` over D-Bus | PipeWire, through memory | Mutter remote desktop | Not run yet: no GNOME on the test machine. Reports welcome |
| X11 (experimental) | A free video output switched on with `xrandr` | MIT-SHM, when DAMAGE reports a change | XTEST | Capture and touch on a full Xwayland server: 58 fps, exact pointer. Switching on the output is not tested: it needs a real X server with a free output |

On KDE Plasma, KWin lets only programs named in a desktop file use the virtual monitor and input. The package installs `/usr/share/applications/yuxta.desktop` for `/usr/bin/yuxta`. A copy built from source writes `~/.local/share/applications/yuxta.desktop` for its own path on its first run; if KWin still refuses, log out and back in once. On KDE Plasma and GNOME the desktop lays the monitor out itself, so `position` is ignored: move it in the display settings.

On X11 there is no such thing as a virtual monitor, so yuxta switches on a video output of the graphics card that has nothing plugged in, with a mode made up for it. The `amdgpu` and `intel` drivers allow that; `modesetting` and NVIDIA usually do not, and `yuxta doctor` and `yuxta up` say so. It needs `xrandr`, and the cursor is not drawn into the picture yet.

## Known limitations

- On KDE Plasma and GNOME frames go through memory, not straight from the GPU as on Hyprland and Sway, which costs more CPU.
- On Hyprland, moving a tiled window requires the configured modifier while dragging. The device OS may intercept shortcuts.
- No shared clipboard in the viewer. Physical Android USB performance and tablet pressure on real hardware remain unverified.
- Only one tablet has been measured so far; figures from other devices are welcome in an issue.

## Documentation

- [Architecture](docs/architecture.md)
- [Troubleshooting](docs/troubleshooting.md)
- [Adding a backend](docs/adding-a-backend.md)

## License

[Apache-2.0](LICENSE).
