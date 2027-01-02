//! GNOME: Mutter makes the virtual monitor and streams it over PipeWire, and
//! takes touch, through the D-Bus API gnome-remote-desktop uses
//! (`org.gnome.Mutter.RemoteDesktop` with a linked
//! `org.gnome.Mutter.ScreenCast` session and `RecordVirtual`). No dialog.
//! Mutter sizes the monitor by the stream format yuxta asks for, and the
//! monitor lives as long as yuxta's D-Bus connection.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context as _, bail};
use yuxta_capture::PipeWireCapture;
use yuxta_core::ipc::{self, Operation};
use yuxta_core::{Button, CaptureBackend, DisplayBackend, InputBackend, InputEvent, Monitor, MonitorSpec};
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

pub mod session;

const DISPLAY: &str = "org.gnome.Mutter.DisplayConfig";
const BUS: &str = "org.gnome.Mutter.RemoteDesktop";
const SCREENCAST_BUS: &str = "org.gnome.Mutter.ScreenCast";
/// `cursor-mode` embedded: Mutter draws the cursor into the frames.
const CURSOR_EMBEDDED: u32 = 1;
/// `NotifyPointerAxis` flag: the scroll comes from a finger.
const AXIS_SOURCE_FINGER: u32 = 1 << 2;
/// Linux input event codes (`linux/input-event-codes.h`).
const BTN_LEFT: i32 = 0x110;
const BTN_RIGHT: i32 = 0x111;
/// How long Mutter may take to start the stream.
const SETTLE: Duration = Duration::from_secs(10);

/// Whether this process runs inside a GNOME session.
pub fn in_session() -> bool {
    std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|d| d.split(':').any(|d| d.eq_ignore_ascii_case("GNOME")))
}

// GetCurrentState returns both physical connectors and logical groups. Match
// their monitor specs, excluding inactive modes even when a cable is present.
type Properties = HashMap<String, OwnedValue>;
type Spec = (String, String, String, String);
type Mode = (String, i32, i32, f64, f64, Vec<f64>, Properties);
type Physical = (Spec, Vec<Mode>, Properties);
type Logical = (i32, i32, f64, u32, bool, Vec<Spec>, Properties);
type DisplayState = (u32, Vec<Physical>, Vec<Logical>, Properties);

fn current<'a>(monitors: &'a [Physical], spec: &Spec) -> Option<&'a Mode> {
    let (_, modes, _) = monitors.iter().find(|m| m.0 == *spec)?;
    modes.iter().find(|mode| mode.6.get("is-current").is_some_and(|v| bool::try_from(v).unwrap_or(false)))
}

fn active(state: &DisplayState) -> Vec<Monitor> {
    let mut monitors = Vec::new();
    for (x, y, _, transform, _, specs, _) in &state.2 {
        for spec in specs {
            if let Some((_, w, h, ..)) = current(&state.1, spec) {
                let (width, height) = if transform % 2 == 1 { (*h, *w) } else { (*w, *h) };
                monitors.push(Monitor { name: spec.0.clone(), x: *x, y: *y, width: width as u32, height: height as u32 });
            }
        }
    }
    monitors
}

struct Live {
    monitor: Monitor,
    session: OwnedObjectPath,
    stream: OwnedObjectPath,
    node: u32,
}

pub struct Gnome {
    bus: Connection,
    live: Mutex<Option<Live>>,
}

impl Gnome {
    pub fn connect() -> anyhow::Result<Self> {
        if !in_session() {
            bail!("not running in a GNOME session; start yuxta from a terminal inside GNOME");
        }
        Ok(Self { bus: Connection::session().context("connecting to the session bus")?, live: Mutex::new(None) })
    }

    fn proxy<'a>(&self, bus: &'a str, path: &'a str, interface: &'a str) -> anyhow::Result<Proxy<'a>> {
        Proxy::new(&self.bus, bus, path, interface).with_context(|| format!("reaching {interface} (is this GNOME on Wayland?)"))
    }

    fn display(&self) -> anyhow::Result<Proxy<'static>> {
        self.proxy(DISPLAY, "/org/gnome/Mutter/DisplayConfig", DISPLAY)
    }

    /// Caller must keep this backend alive and stop the session via the backend.
    pub fn remote_session(&self) -> anyhow::Result<session::RemoteSessionProxy<'static>> {
        let path = self.live.lock().unwrap().as_ref().context("no active remote desktop")?.session.clone();
        Ok(session::RemoteSessionProxy::builder(&self.bus).path(path)?.build()?)
    }

    pub fn stream_path(&self) -> Option<OwnedObjectPath> {
        self.live.lock().unwrap().as_ref().map(|l| l.stream.clone())
    }

    fn configure(&self, op: &Operation) -> anyhow::Result<String> {
        let proxy = self.display()?;
        let (serial, physical, logical, _): DisplayState = proxy.call("GetCurrentState", &())?;
        let mut layout = Vec::new();
        let mut changed = false;
        for (x, y, mut scale, mut transform, primary, specs, _) in logical {
            let mut connectors = Vec::new();
            for spec in specs {
                let mode = current(&physical, &spec).context("missing current display mode")?;
                match op {
                    Operation::Scale(output, factor) if *output == spec.0 => {
                        scale = *factor;
                        changed = true;
                    }
                    Operation::Transform(output, n) if *output == spec.0 => {
                        transform = u32::from(*n);
                        changed = true;
                    }
                    _ => {}
                }
                connectors.push((spec.0, mode.0.as_str(), Properties::new()));
            }
            layout.push((x, y, scale, transform, primary, connectors));
        }
        anyhow::ensure!(changed, "no matching active monitor");
        // Temporary (method 1). Mutter rejects overlaps and unsupported scales.
        let () = proxy.call("ApplyMonitorsConfig", &(serial, 1u32, layout, Properties::new()))?;
        Ok("ok".into())
    }

    fn start(&self, mut monitor: Monitor, mirror: bool) -> anyhow::Result<Live> {
        let remote = self.proxy(BUS, "/org/gnome/Mutter/RemoteDesktop", BUS)?;
        let session: OwnedObjectPath = remote.call("CreateSession", &()).context("Mutter refused a remote desktop session")?;
        let session_proxy = self.proxy(BUS, session.as_str(), "org.gnome.Mutter.RemoteDesktop.Session")?;
        let result = (|| {
            let id: String = session_proxy.get_property("SessionId")?;
            let screencast = self.proxy(SCREENCAST_BUS, "/org/gnome/Mutter/ScreenCast", SCREENCAST_BUS)?;
            let options = HashMap::from([("remote-desktop-session-id", Value::from(id.as_str()))]);
            let cast: OwnedObjectPath = screencast.call("CreateSession", &(options,)).context("Mutter refused a screen cast session")?;
            let cast_proxy = self.proxy(SCREENCAST_BUS, cast.as_str(), "org.gnome.Mutter.ScreenCast.Session")?;
            let mut options = HashMap::from([("cursor-mode", Value::from(CURSOR_EMBEDDED))]);
            let stream: OwnedObjectPath = if mirror {
                cast_proxy.call("RecordMonitor", &(monitor.name.as_str(), options)).context("Mutter could not record the selected monitor")?
            } else {
                options.insert("is-platform", Value::from(true));
                cast_proxy.call("RecordVirtual", &(options,)).context("Mutter could not create the virtual monitor")?
            };
            let stream_proxy = self.proxy(SCREENCAST_BUS, stream.as_str(), "org.gnome.Mutter.ScreenCast.Stream")?;
            let added = stream_proxy.receive_signal("PipeWireStreamAdded")?;
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                if let Some(message) = added.into_iter().next() {
                    let _ = tx.send(message.body().deserialize::<u32>());
                }
            });
            let () = session_proxy.call("Start", &()).context("Mutter could not start the session")?;
            let node = rx.recv_timeout(SETTLE).context("Mutter did not start the stream")??;
            // Where Mutter put the monitor; it lays it out itself.
            let params: HashMap<String, OwnedValue> = stream_proxy.get_property("Parameters").unwrap_or_default();
            if let Some(pos) = params.get("position").and_then(|v| <(i32, i32)>::try_from(v.clone()).ok()) {
                (monitor.x, monitor.y) = pos;
            }
            Ok(Live { monitor, session: session.clone(), stream: stream.clone(), node })
        })();
        if result.is_err() {
            let _: Result<(), _> = session_proxy.call("Stop", &());
        }
        result
    }
}

impl DisplayBackend for Gnome {
    fn mirror(&self, output: Option<&str>) -> anyhow::Result<Monitor> {
        let live = self.start(ipc::select(self.monitors()?, output)?, true)?;
        let monitor = live.monitor.clone();
        *self.live.lock().unwrap() = Some(live);
        Ok(monitor)
    }

    fn stop_mirror(&self, name: &str) -> anyhow::Result<()> {
        self.remove(name)
    }

    fn ipc(&self, operation: &Operation) -> anyhow::Result<String> {
        operation.validate()?;
        match operation {
            Operation::Scale(..) | Operation::Transform(..) => self.configure(operation),
            Operation::Native(args) => {
                let [service, rest @ ..] = &args[..] else { bail!("expected a Mutter service") };
                let bus = match service.as_str() {
                    "display" => DISPLAY,
                    "remote" => BUS,
                    "cast" => SCREENCAST_BUS,
                    _ => bail!("expected display, remote or cast"),
                };
                ipc::dbus_call(bus, rest)
            }
            _ => bail!("Mutter RemoteDesktop does not expose window or workspace placement"),
        }
    }

    fn create(&self, spec: &MonitorSpec) -> anyhow::Result<Monitor> {
        let live = self.start(Monitor { name: spec.name.clone(), x: 0, y: 0, width: spec.width, height: spec.height }, false)?;
        let monitor = live.monitor.clone();
        *self.live.lock().unwrap() = Some(live);
        Ok(monitor)
    }

    fn remove(&self, name: &str) -> anyhow::Result<()> {
        let mut live = self.live.lock().unwrap();
        // Only yuxta's own session can be stopped; one from a dead process is gone already.
        if let Some(l) = live.take_if(|l| l.monitor.name == name) {
            let () = self.proxy(BUS, l.session.as_str(), "org.gnome.Mutter.RemoteDesktop.Session")?.call("Stop", &())?;
        }
        Ok(())
    }

    fn monitors(&self) -> anyhow::Result<Vec<Monitor>> {
        Ok(active(&self.display()?.call("GetCurrentState", &())?))
    }

    fn capture(&self, monitor: &Monitor, fps: u32) -> Option<anyhow::Result<Box<dyn CaptureBackend + Send>>> {
        let node = self.live.lock().unwrap().as_ref()?.node;
        Some(PipeWireCapture::connect(node, monitor.width, monitor.height, fps).map(|c| Box::new(c) as Box<dyn CaptureBackend + Send>))
    }

    fn input(&self, _monitor: &Monitor) -> Option<anyhow::Result<Box<dyn InputBackend + Send>>> {
        let live = self.live.lock().unwrap();
        let l = live.as_ref()?;
        let input = RemoteInput { bus: self.bus.clone(), session: l.session.clone(), stream: l.stream.clone(), size: (l.monitor.width, l.monitor.height) };
        Some(Ok(Box::new(input)))
    }
}

/// Touch through the remote desktop session, in the stream's own pixels.
pub struct RemoteInput {
    bus: Connection,
    session: OwnedObjectPath,
    stream: OwnedObjectPath,
    size: (u32, u32),
}

impl RemoteInput {
    /// One call on the session, straight on the connection: a proxy per touch
    /// would cost extra D-Bus round trips every time.
    fn notify<B: zbus::export::serde::Serialize + zbus::zvariant::DynamicType>(&self, method: &str, body: &B) -> anyhow::Result<()> {
        self.bus.call_method(Some(BUS), self.session.as_str(), Some("org.gnome.Mutter.RemoteDesktop.Session"), method, body)?;
        Ok(())
    }
}

impl InputBackend for RemoteInput {
    fn send(&mut self, event: InputEvent) -> anyhow::Result<()> {
        match event {
            InputEvent::Relative { dx, dy } => self.notify("NotifyPointerMotionRelative", &(dx, dy)),
            InputEvent::Key { code, pressed } => self.notify("NotifyKeyboardKeycode", &(u32::from(code), pressed)),
            InputEvent::Text(ch) => {
                let keysym = if ch as u32 <= 0xff { ch as u32 } else { 0x01000000 | ch as u32 };
                self.notify("NotifyKeyboardKeysym", &(keysym, true))?;
                self.notify("NotifyKeyboardKeysym", &(keysym, false))
            }
            InputEvent::Move { x, y } | InputEvent::Pen { x, y, .. } => {
                let px = x.clamp(0.0, 1.0) * f64::from(self.size.0.max(1) - 1);
                let py = y.clamp(0.0, 1.0) * f64::from(self.size.1.max(1) - 1);
                self.notify("NotifyPointerMotionAbsolute", &(self.stream.as_str(), px, py))
            }
            InputEvent::Button { button, pressed } => {
                let code = match button {
                    Button::Left => BTN_LEFT,
                    Button::Right => BTN_RIGHT,
                };
                self.notify("NotifyPointerButton", &(code, pressed))
            }
            InputEvent::Scroll { dx, dy } => self.notify("NotifyPointerAxis", &(dx, dy, AXIS_SOURCE_FINGER)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_state_resolves_current_mode_and_rotation() {
        let spec = ("DP-1".into(), "vendor".into(), "panel".into(), "serial".into());
        let current = Properties::from([("is-current".into(), OwnedValue::from(true))]);
        let modes = vec![("off".into(), 800, 600, 60.0, 1.0, vec![], Properties::new()), ("on".into(), 1920, 1080, 60.0, 1.0, vec![], current)];
        let physical = vec![(spec.clone(), modes, Properties::new())];
        let logical = vec![(-720, 0, 1.5, 1, true, vec![spec], Properties::new())];
        let state = (1, physical, logical, Properties::new());
        assert_eq!(active(&state), [Monitor { name: "DP-1".into(), x: -720, y: 0, width: 1080, height: 1920 }]);
    }
}
