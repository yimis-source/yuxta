# Web client

The TypeScript client uses [protocol v1](../docs/protocol-v1.md) over a
secure WebSocket. Run `npm ci` and `npm run build` in this directory to
check it. Cargo builds its own copy of the JavaScript and embeds it with
the HTML, icon and manifest.

Open the session link and accept the certificate after verifying the host.
The browser keeps the token and any custom device name in local storage for
this origin. To choose a profile on the first connection, append
`&device=Drawing%20tablet` to the link. The default label comes from the
browser's platform information. **Controls → Device name** saves a new
label and reconnects. Labels are limited to 32 Unicode characters in the UI.

## Input

Tap to click, hold still for half a second to right-click, drag with one
finger or scroll with two. Click or tap the video to focus it for a hardware
keyboard. For a software keyboard use **Controls → Type on desktop**. Text
is forwarded immediately. The adjacent keys send Escape, Tab, Backspace
and Enter. Some system shortcuts stay with the browser or device OS.

Each connected viewer tracks its own gestures, last absolute position,
held buttons and keys. Closing a connection releases its input. The host
still has one desktop cursor and one keyboard focus. A second viewer can
move the cursor during a drag. Absolute input targets the selected output.
**Controls → Mouse → Relative** sends hardware mouse deltas to the desktop
and may cross outputs. Keyboard input follows the focused window, even on
another monitor. Share a session link only with people you trust to control
the PC.

- Hyprland and Sway need `zwp_virtual_keyboard_manager_v1` to receive
  keystrokes. The virtual keyboard uses a US keymap with a Unicode slot.
- GNOME uses Mutter keyboard keycodes and keysyms.
- KWin fake input v4 or later and X11 XTEST send physical keys. Their
  text fallback assumes a US layout and supports printable ASCII.

A stylus sends Pointer Events pressure and tilt where available. The default
host behavior maps pen contact to a left drag. For tablet-aware applications
start the PC session with `YUXTA_TABLET=1 yuxta up`. This requires write
access to `/dev/uinput`. If creation fails, the session logs the error and
uses the pointer. Map **Yuxta pen** to the desired output in the desktop's
tablet settings. The virtual tablet is created on first contact and removed
when that viewer disconnects. Tablet support depends on the compositor.

## Playback

**Controls → Apply video settings** changes bitrate, resolution relative
to the source, and target frame rate for all viewers. The fields start at
the default values and send all three together. If the host forwards audio,
**Enable sound** appears after the first PCM frame. Playback uses Web Audio
with a bounded queue and no timestamp-based lip sync. Each viewer can mute
its own sound. The browser exposes decode counters and the latest latency
report at `window.yuxta` for local diagnostics.
