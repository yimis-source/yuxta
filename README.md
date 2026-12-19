# Yuxta

**Your tablet, to one side.** [yimis-source.github.io/yuxta](https://yimis-source.github.io/yuxta/)

![yuxta up prints a QR code, the tablet shows the virtual monitor, yuxta down turns it off](docs/demo.gif)

The tablet screen in the demo is a real recording of the virtual monitor. [Watch it as video](https://yimis-source.github.io/yuxta/#demo).

Yuxta turns any device with a browser (a tablet, a phone, another computer) into a real extended monitor for a Linux PC. Run one command on the PC, open the link or scan the QR code on the device, and you see and control the virtual monitor by touch. Nothing is installed on the device.

> **Status: 0.3.1.** Hyprland, Sway, KDE Plasma and GNOME on Wayland, plus experimental X11. `yuxta gui` works without a terminal. Every command works on Hyprland and has been used on a real tablet; see [Desktops](#desktops) for how each one was tested, and [Performance](#performance) for what was measured.

## Requirements

- Linux on Wayland with **Hyprland**, **Sway**, **KDE Plasma 6** or **GNOME**, or **X11** (experimental, see [Desktops](#desktops)). yuxta finds which one it runs in by itself.
- PipeWire, on KDE Plasma and GNOME.
- FFmpeg (for VA-API and libx264 encoding).
- A GPU with VA-API H.264 encoding (AMD or Intel). Software encoding is the fallback.
- The PC and the device on the same local network.
- On the device: a browser with WebCodecs H.264 decoding, such as a recent Chrome or Edge (only Chrome has been tested). The screen stays on while it shows the monitor, where the browser supports it.

## Install

From source:

```sh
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
| `yuxta down` | Stops everything and removes the virtual monitor |
| `yuxta pair` | Shows the running session's address and QR code again |
| `yuxta doctor` | Checks the compositor, dependencies, GPU, firewall and network, with a fix for each problem |
| `yuxta status` | Shows the active session, connected devices and latency |
| `yuxta gui` | Opens a control page in the browser, for use without a terminal: start and stop, the QR code, the measurements and the checks. The package also adds Yuxta to the applications menu |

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
```

## Security

- A new random token for every session; connections without it are refused.
- Listens only on the local network address, never on the internet.
- One device at a time by default.
- Always over TLS, with a self-signed certificate made for your local address on first use and kept, with its private key readable only by you, in `~/.local/share/yuxta/`. Browsers need a secure page for the video decoder and the app install, so there is no plain-HTTP mode. The first time, the browser warns about the certificate; accept it once.

See [SECURITY.md](SECURITY.md) to report a vulnerability.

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
- On Hyprland, a drag on the tablet does not move tiled windows: Hyprland moves them with Super and drag, and the tablet has no Super key yet.
- No pen pressure, audio, USB connection or shared clipboard yet (planned for 0.4).
- Only one tablet has been measured so far; figures from other devices are welcome in an issue.

## Documentation

- [Architecture](docs/architecture.md)
- [Troubleshooting](docs/troubleshooting.md)
- [Adding a backend](docs/adding-a-backend.md)

## License

[Apache-2.0](LICENSE).
