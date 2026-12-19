# Architecture

Yuxta is a pipeline of five pieces, each behind a trait in `yuxta-core`, so adding a compositor or an encoder means adding one implementation and nothing else.

```
DisplayBackend  creates and removes the virtual monitor
      |
CaptureBackend  captures that monitor only
      |
EncoderBackend  low-latency H.264
      |
Transport       to the browser
      |
InputBackend    touch from the browser, mapped to the virtual monitor only
```

| Crate | Role | State |
|---|---|---|
| `yuxta-core` | Shared types, the traits and the configuration | Done |
| `yuxta-hyprland` | `DisplayBackend` for Hyprland through `hyprctl` | Creates, lays out and removes the monitor |
| `yuxta-sway` | `DisplayBackend` for Sway through `swaymsg` | Creates, lays out and removes the monitor |
| `yuxta-kde` | `DisplayBackend` and `InputBackend` for KDE Plasma: KWin's `zkde_screencast` virtual output and fake input | Tested in a nested KWin 6.8 |
| `yuxta-x11` | `DisplayBackend`, `CaptureBackend` and `InputBackend` for X11: a free output through `xrandr`, MIT-SHM capture on DAMAGE, XTEST | Experimental; capture and touch tested on Xwayland |
| `yuxta-gnome` | `DisplayBackend` and `InputBackend` for GNOME: Mutter's ScreenCast and RemoteDesktop over D-Bus | Not run yet |
| `yuxta-capture` | `CaptureBackend` through wlr-screencopy (GPU or shared memory), or a PipeWire stream on KDE Plasma and GNOME | Done; measured 59.5 fps at 2000x1200 on Hyprland 0.57 and 60 fps on KWin |
| `yuxta-encode` | `EncoderBackend`: `h264_vaapi`, `libx264` fallback | Done |
| `yuxta-transport` | HTTPS, the web client and one WebSocket for video and touch | Done |
| `yuxta-input` | `InputBackend` through wlr-virtual-pointer (Hyprland, Sway) | Done |
| `yuxta-cli` | The `yuxta` command; picks the desktop from the environment (`desktop.rs`); `yuxta gui` serves a control page on 127.0.0.1 behind a random token (`gui.rs`) | Done |

## Desktops without the wlr protocols

KDE Plasma, GNOME and X11 offer neither wlr-screencopy nor wlr-virtual-pointer. Their `DisplayBackend` answers two more questions: `capture()`, which captures the monitor it made (a PipeWire stream, or shared memory on X11) instead of screencopy, and `input()`, the touch backend that goes with it. The KDE and GNOME monitors live as long as yuxta's connection to the compositor, so a crash leaves nothing behind; on X11 `yuxta down` switches the output off.

## Hyprland config APIs

Hyprland 0.57 can run a Lua config (`hyprland.lua`). There, `hyprctl keyword` is not available and monitor rules go through `hyprctl eval 'hl.monitor({...})'`. With a classic `hyprland.conf` they go through `hyprctl keyword monitor`. `yuxta-hyprland` asks the running Hyprland which one it uses (`hyprctl eval 'return 1'` answers `ok` only under Lua, and changes nothing).

## Cleaning up

`yuxta up` writes its pid and monitor name to `$XDG_RUNTIME_DIR/yuxta/session`. Ctrl+C, SIGTERM, SIGHUP and `yuxta down` remove the monitor, and Hyprland moves its workspaces and windows back to a real monitor. A session killed with SIGKILL cannot clean up; the next `yuxta up` or `yuxta down` removes the monitor it left.

## Measured capture and encoding (milestone 3)

`yuxta record FILE --seconds 10` (a hidden development command) on Hyprland 0.57.2, AMD Radeon Vega (Renoir) with Mesa 26.3, 2000x1200 at 60 Hz, a terminal scrolling text as fast as it can:

| Encoder | Frames per second | Convert, upload and encode, p50 / p95 | Presented to encoded, p50 / p95 | CPU (one core = 100 %) |
|---|---|---|---|---|
| VA-API (`h264_vaapi`) | 60.0 | 9.5 / 11.0 ms | 16.6 / 21.6 ms | 35 % |
| x264 (`ultrafast`, `zerolatency`) | 59.9 | 6.7 / 8.6 ms | 13.9 / 17.9 ms | 103 % |

Most of the VA-API time is the colour conversion to NV12 on the CPU and the upload; moving the conversion to the GPU is a known next step. These numbers stop at the encoder: network and browser decoding come on top and are measured in milestone 8.

## Transport

Browsers only expose WebCodecs and app installs on secure pages, and `http://192.168.x.y` is not one, so the server always uses HTTPS with a self-signed certificate. It is created once per local address and kept in `$XDG_DATA_HOME/yuxta` (key readable only by you), so the device warns once and an installed app does not warn again.

One WebSocket per device carries:

- to the device: a text `config` message (WebCodecs codec string from the stream's SPS, width, height), then binary video messages: a type byte (0), a keyframe byte, the presentation time in microseconds (8 bytes, little-endian) and an Annex B access unit;
- from the device: `keyframe` requests and input as short text messages: `m x y` (move to a position, each `0..=1` of the monitor), `d l`, `u l`, `d r`, `u r` (buttons), `s dx dy` (scroll in monitor pixels).

When the device falls behind, packets are dropped and nothing is sent until the next keyframe, which is requested at once. A device with the right token takes over from the previous one, so a tablet that lost Wi-Fi reconnects without waiting for the old connection to time out. The server pings the device every 2 s and drops it after 10 s without hearing from it; a write that cannot go out for 10 s drops it too.

## Input

`wlr-virtual-pointer` version 2 creates a pointer tied to the virtual monitor's `wl_output`, so absolute positions land on it and nowhere else. With version 1 the position is mapped into the monitor's rectangle of the whole layout. The pointer runs on its own thread so a touch never waits for a frame to encode.

Gestures in the web client: a tap is a left click, holding still for 500 ms is a right click, moving more than 10 px with one finger drags with the left button held, two fingers scroll. On Hyprland, moving a tiled window still takes the modifier drag (Super and drag); a drag moves windows that draw their own title bar.

## Frames on the GPU

With VA-API the encoder makes four RGB surfaces on the GPU and shares them as DMA-BUFs. The capture wraps them in `wl_buffer`s through `zwp_linux_dmabuf_v1`, and `wlr-screencopy` has Hyprland copy each frame into one of them on the GPU. `scale_vaapi` turns the surface into NV12 on the GPU's video processor, and `h264_vaapi` encodes that. No pixel passes through the CPU. If the compositor offers no GPU buffer for the output, refuses the surfaces, or the encoder is libx264, frames come through shared memory and are converted with libswscale, as before.
