# Architecture

Yuxta is a pipeline of five pieces, each behind a trait in `yuxta-core`, so adding a compositor or an encoder means adding one implementation and nothing else.

```
DisplayBackend  owns an extension or borrows an active output
      |
CaptureBackend  captures that monitor only
      |
EncoderBackend  low-latency H.264
      |
MediaSink       sends H.264 and optional PCM to each viewer
Transport       receives keyframe, quality and timing feedback
      |
InputBackend    per-viewer state feeding the desktop seat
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
| `yuxta-transport` | HTTPS, the web client and a WebSocket per viewer for media, controls and input | Done |
| `yuxta-input` | `InputBackend` through wlr-virtual-pointer (Hyprland, Sway) | Done |
| `yuxta-cli` | The `yuxta` command; picks the desktop from the environment (`desktop.rs`); `yuxta gui` serves a control page on 127.0.0.1 behind a random token (`gui.rs`) | Done |

## Desktops without the wlr protocols

KDE Plasma, GNOME and X11 offer neither wlr-screencopy nor wlr-virtual-pointer. Their `DisplayBackend` answers two more questions: `capture()`, which captures the monitor it made (a PipeWire stream, or shared memory on X11) instead of screencopy, and `input()`, the touch backend that goes with it. The KDE and GNOME monitors live as long as yuxta's connection to the compositor, so a crash leaves nothing behind; on X11 `yuxta down` switches off only an owned extension.

## Hyprland config APIs

Hyprland 0.57 can run a Lua config (`hyprland.lua`). There, `hyprctl keyword` is not available and monitor rules go through `hyprctl eval 'hl.monitor({...})'`. With a classic `hyprland.conf` they go through `hyprctl keyword monitor`. `yuxta-hyprland` asks the running Hyprland which one it uses (`hyprctl eval 'return 1'` answers `ok` only under Lua, and changes nothing).

## Provisioning and desktop IPC

With no profiles, start the configured extension eagerly. An explicit
`mirror [output]` selects an active connector. With profiles, `up` starts
the authenticated listener and publishes the QR before opening a desktop.
The first admitted viewer selects the first matching profile. Profile
values inherit global settings and CLI overrides win. The local user can also choose a mode while waiting, which provisions
the global settings. A preview never selects a profile. Each viewer's
matching extension profile independently supplies an optional route.

## Local control center

The existing loopback GUI still checks Host and its random GUI token.
It reads the pairing URL from the private session file. The new GUI
routes additionally require the current session token in `session`.
The GUI forwards requests to `control.sock` under the session runtime
directory. No additional TCP port or browser certificate exception is
needed. The LAN listener has no preview or mode control route.

| Loopback request | Effect |
|---|---|
| GET `/api/status` | Existing GUI bootstrap, extended with mode and device snapshots fetched using the session token |
| GET `/decoder.js` | Same compiled WebCodecs module as the HTTPS device client |
| WebSocket `/preview/1` or `/preview/2` | Read-only v1 video via a private Unix stream. Only keyframe requests affect the stream |
| POST `/api/mode/{mirror,extend,extend2}` | Session loop stages the new layout and returns success or the compositor error |
| POST `/api/route/{id}/{1,2}` | Change one connection's preferred output and release held input on its old pointer |

The session owns one capture, encoder, last picture, pacing clock and
input backend per output. Each output encodes once for all its subscribers.
Capture pauses independently when no subscriber is watching. The preview
uses the same bounded video queues, with a separate limit of four local
connections. It has no audio, input, device hooks or effect on idle timeout.
The input test keeps only the latest parsed event per connection and its
Unix receipt time in milliseconds in memory. Committed text is redacted.

On Sway and Hyprland, a mode change opens replacement resources before
retiring the old source. A failed open releases staged monitors. A failed
removal is reported to the GUI. Sway 1.7 blocks Extend 2 and may require restarting Sway to
clear a headless output. A second extension uses the configured name
plus `-2` on Hyprland and a compositor-assigned name on Sway. Explicit
coordinates apply to monitor 1, with monitor 2 placed automatically to
the right. KDE also supports a second virtual output; each KWin screencast
stream has its own PipeWire node and input backend, and stream callbacks
are matched to the pending stream. KDE can add or remove output 2 live,
but changing between Mirror and Extend requires a session restart.
GNOME ties capture and input to a single desktop session; X11 captures a fixed
rectangle and needs an unused connector for extension. GNOME and X11
require a session restart to switch source and do not support two extensions.

The transport selects a source per viewer. Changes invalidate that
viewer's config and request a keyframe even at the same dimensions.
The input worker resolves the same route under a lock shared with layout
changes. Absolute pointer input follows the selected monitor. Desktop
focus and relative motion are still shared. Quality updates stage all
replacement encoders before applying the new tuple to both outputs.

`DisplayBackend::mirror` uses the existing output's capture and input paths.
KWin streams a wl_output, Mutter records a connector, and X11 reads the
connected output's rectangle. On Hyprland and Sway the connector selects
the screencopy source. The [backend table](adding-a-backend.md) lists
supported controls, native commands and desktop-specific restrictions.
Only the local CLI and locally configured commands have access to IPC.

The session owns a map of active connection IDs. It queues session-up
after capture and input initialization, then device events in admission
order. The last device disconnect drops the optional audio child
and arms the idle timer. A new device cancels it. Positive timeout expiry
queues idle and exits. Session errors and helper exits enqueue error
events. One bounded hook worker runs local shell commands serially with
context in environment variables. The session emits disconnects for
remaining devices and a final session-down after cleanup.

## Cleaning up

`yuxta up` writes its pid, mode, pairing address, device count, measurements and both monitor names to `$XDG_RUNTIME_DIR/yuxta/session`. Ctrl+C, SIGTERM, SIGHUP and `yuxta down` remove owned extensions, and Hyprland moves its workspaces and windows back to a real monitor. A mirror releases its stream. Both mirror and waiting records bypass output removal, even during stale-session cleanup after SIGKILL. Run `yuxta down` for a stale extension.

## Measured capture and encoding (milestone 3)

`yuxta record FILE --seconds 10` (a hidden development command) on Hyprland 0.57.2, AMD Radeon Vega (Renoir) with Mesa 26.3, 2000x1200 at 60 Hz, a terminal scrolling text as fast as it can:

| Encoder | Frames per second | Convert, upload and encode, p50 / p95 | Presented to encoded, p50 / p95 | CPU (one core = 100 %) |
|---|---|---|---|---|
| VA-API (`h264_vaapi`) | 60.0 | 9.5 / 11.0 ms | 16.6 / 21.6 ms | 35 % |
| x264 (`ultrafast`, `zerolatency`) | 59.9 | 6.7 / 8.6 ms | 13.9 / 17.9 ms | 103 % |

Most of the VA-API time is the colour conversion to NV12 on the CPU and the upload; moving the conversion to the GPU is a known next step. These numbers stop at the encoder: network and browser decoding come on top and are measured in milestone 8.

## Transport

Browsers only expose WebCodecs and app installs on secure pages, and `http://192.168.x.y` is not one, so the server always uses HTTPS with a self-signed certificate. It is created once per local address and kept in `$XDG_DATA_HOME/yuxta` (key readable only by you), so the device warns once and an installed app does not warn again.

[Protocol v1](protocol-v1.md) defines binary framing independently of
the bundled page. A viewer supplies a hello after token verification.
The device input and lifecycle channels carry server-assigned IDs.
Older URLs without the version parameter keep text controls and binary
Annex B video. One slot retains takeover. With multiple slots the server
rejects excess viewers. Each socket has a bounded queue. Video loss requests
a keyframe for recovery, and the writer skips dependent frames for that
viewer. Each viewer reports its own clock-adjusted latency.

USB sessions bind only IPv4 loopback and own one `adb reverse` mapping.
LAN sessions can spawn Avahi to publish the port, version and TLS flag.
Neither discovery nor an Android client requires a separate media stack.
The [Android plan](apk-plan.md) maps each message to a native component.

## Live video and sound

The GUI forwards authenticated updates over a local Unix datagram socket
in the session runtime directory. Viewer controls arrive on the media
connection. Both paths validate the same quality tuple. The encoder loop
coalesces changes, opens a replacement encoder before switching and emits
a new keyframe. Viewers receive updated dimensions before the keyframe.
A failed open leaves the prior stream running. Frame pacing caps the
target rate. Capture refresh remains unchanged. Dimensions round down
to even pixels for YUV 4:2:0. The memory path scales during conversion
with libswscale. GPU surfaces belong to an encoder, so that path also
replaces the capture pool. Downscaling switches to memory capture.

With audio enabled and viewers present, `parec` reads the default sink
monitor in 10 ms chunks of 48 kHz stereo PCM16. The same sockets carry
timestamped audio and video. Web Audio starts on a gesture and bounds
queued playback. Audio has no timestamp-based lip sync yet.

## Input

`Devices` tracks absolute position and held keys and buttons by connection.
On disconnect it releases controls no other viewer holds. The host has
one focus and cursor. Relative mouse motion and keyboard input may affect
other outputs. The optional Linux uinput tablet maps pressure and tilt
per device. See [input conventions and limitations](../web/README.md).

`wlr-virtual-pointer` version 2 creates a pointer tied to the virtual monitor's `wl_output`, so absolute positions land on it and nowhere else. With version 1 the position is mapped into the monitor's rectangle of the whole layout. The pointer runs on its own thread so a touch never waits for a frame to encode.

Gestures in the web client: a tap is a left click, holding still for 500 ms is a right click, moving more than 10 px with one finger drags with the left button held, two fingers scroll. On Hyprland, moving a tiled window still takes the modifier drag (Super and drag); a drag moves windows that draw their own title bar.

## Frames on the GPU

With VA-API the encoder makes four RGB surfaces on the GPU and shares them as DMA-BUFs. The capture wraps them in `wl_buffer`s through `zwp_linux_dmabuf_v1`, and `wlr-screencopy` has Hyprland copy each frame into one of them on the GPU. `scale_vaapi` turns the surface into NV12 on the GPU's video processor, and `h264_vaapi` encodes that. No pixel passes through the CPU. If the compositor offers no GPU buffer for the output, refuses the surfaces, or the encoder is libx264, frames come through shared memory and are converted with libswscale, as before.
