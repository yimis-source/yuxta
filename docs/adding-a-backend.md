# Adding a backend

Each piece of the pipeline is a trait in `crates/yuxta-core/src/lib.rs`:

| Trait | Implement it to support |
|---|---|
| `DisplayBackend` | A new compositor (Hyprland, Sway, KDE Plasma and GNOME exist; see `yuxta-kde` for one that also brings its own capture node and input) |
| `CaptureBackend` | A new way to capture a monitor |
| `EncoderBackend` | A new encoder (NVENC, x264, AV1) |
| `InputBackend` | A new way to drive the pointer |
| `Transport` | A new way to reach the device (another protocol than HTTPS and a WebSocket) |

## Steps

1. Put the implementation in the crate for its piece, or in a new crate named after the environment (`yuxta-kde`).
2. Keep everything specific to that environment inside the implementation: the rest of the pipeline only sees the trait.
3. Add the checks your backend needs to `yuxta doctor`, each with a clear fix.
4. Add tests that run without the environment. Tests that need it must skip themselves when it is missing.
5. Document it in the README's requirements and in `docs/architecture.md`.
6. Detect it in `crates/yuxta-cli/src/desktop.rs`, from a variable only that desktop sets.

## Output ownership and mirroring

`DisplayBackend::create` returns an owned virtual output. Only this path may call
`remove` and record a name for stale-output cleanup. `mirror` returns a borrowed
active output. Use the same `capture` and `input` methods for both modes. Pair
`mirror` with `stop_mirror` to release any associated stream without changing the
output. An exact connector name selects that output. With no name the selector
uses the first active output after excluding common virtual names. Compositors
do not uniformly report physical provenance, so specify a connector when in doubt.

| Backend | Extension | Mirror | Desktop controls |
|---|---|---|---|
| Hyprland | Headless output plus monitor rule | Active `hyprctl -j monitors` connector through wlr-screencopy | Move focused window, move existing workspace, scale and transform through classic dispatch/keyword or [Lua dispatchers](https://wiki.hypr.land/configuring/core/dispatchers/) and monitor rules |
| Sway | `create_output` and custom mode | Active `get_outputs` connector through wlr-screencopy | Move focused container, select or create workspace and move it, output scale and transform |
| Plasma 6 | KWin `stream_virtual_output` | KWin `stream_output` for an existing wl_output, via PipeWire | Move active window via KWin scripting, select desktop on versions exposing `setCurrentDesktopForScreen`, scale and rotation via `kscreen-doctor` |
| GNOME | Mutter `RecordVirtual` | DisplayConfig `GetCurrentState` and ScreenCast `RecordMonitor` via PipeWire | Temporary scale and transform via `ApplyMonitorsConfig`. Mutter RemoteDesktop exposes no window or workspace placement |
| X11 | Enable a disconnected connector | MIT-SHM and DAMAGE on a connected output's rectangle | RandR scale and rotation, move the active window via `wmctrl` on EWMH window managers. Desktops span the screen |

## Local IPC and hooks

`DisplayBackend::ipc(&Operation)` implements the local `yuxta ipc` command.
Typed operations validate identifiers before constructing compositor commands.
Use a simple connector or workspace identifier made of letters, digits, dots,
underscores, colons or hyphens. The transform number follows the Wayland
enumeration, 0–3 for normal and quarter turns, then 4–7 for the flipped variants.
Scale here affects the desktop. Use the viewer's scale control to change encoded
resolution. Display changes may invalidate a live capture, and the compositor
can reject an unsupported scale or an overlapping layout.

```sh
yuxta ipc move-window "$YUXTA_MONITOR"
yuxta ipc workspace "$YUXTA_MONITOR" 3
yuxta ipc scale DP-1 1.25
yuxta ipc transform DP-1 1
```

`native` forwards trusted local arguments directly to the backend tool. Use
this for queries, extra flags, window selectors, batches and release-specific
commands. These tools can run code with the desktop user's privileges. Keep
them out of the network protocol and never splice a device name into a script.

```sh
# Hyprland, arbitrary hyprctl arguments
yuxta ipc native -j clients
# Bind future workspace 3 to DP-1, using the active config API
yuxta ipc native keyword workspace '3, monitor:DP-1'    # Classic
yuxta ipc native eval 'hl.workspace_rule({ workspace = "3", monitor = "DP-1" })'    # Lua
yuxta ipc native eval 'hl.dispatch(hl.dsp.focus({ monitor = "DP-1" }))'

# Sway, arbitrary swaymsg arguments
yuxta ipc native -t get_tree --raw
yuxta ipc native 'workspace 3 output DP-1'
yuxta ipc native '[app_id="foot"] move container to output HEADLESS-1'

# Plasma, KScreen arguments, a transient KWin script, or a KWin D-Bus method
yuxta ipc native kscreen -o
yuxta ipc native script 'workspace.slotWindowToNextScreen()'
yuxta ipc native dbus /KWin org.kde.KWin.supportInformation

# GNOME, D-Bus calls to display, remote or cast on org.gnome.Mutter.*
yuxta ipc native display /org/gnome/Mutter/DisplayConfig org.gnome.Mutter.DisplayConfig.GetCurrentState
yuxta ipc native remote /org/gnome/Mutter/RemoteDesktop org.freedesktop.DBus.Properties.Get org.gnome.Mutter.RemoteDesktop Version

# X11
yuxta ipc native xrandr --query
yuxta ipc native wmctrl -l
```

Use `yuxta ipc native -m -t subscribe '["window"]'` on Sway for streaming events.
Other commands collect output until the tool exits. One-shot D-Bus calls require `gdbus` and accept
its argument syntax. KWin scripts are unloaded after execution. Check KWin's
journal for JavaScript errors, which KWin can log without failing the D-Bus call.

Mutter binds session objects to the creating D-Bus connection. In-process
callers use `Gnome::remote_session()` and `stream_path()` for the live session.
The blocking [RemoteDesktop.Session](https://github.com/GNOME/mutter/blob/main/data/dbus-interfaces/org.gnome.Mutter.RemoteDesktop.xml)
proxy covers lifecycle, keycodes, keysyms, pointer motion, buttons, continuous
and discrete axes, touch slots, clipboard requests and selection transfer,
EIS, keymap methods, signals and properties. Availability depends on Mutter's
version. Clipboard and EIS are backend APIs only. Yuxta does not enable them
for browser clients.

To exercise the X11 mirror path on an isolated X server, run
`YUXTA_TEST_X11=1 xvfb-run -a -s "-screen 0 1280x720x24 -noreset" cargo test -p yuxta-x11 mirror_existing_x11_output`.
