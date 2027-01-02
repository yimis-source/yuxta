//! KDE Plasma: KWin makes the virtual monitor and streams it over PipeWire
//! (`zkde_screencast_unstable_v1.stream_virtual_output`), and touch goes in
//! through `org_kde_kwin_fake_input`. Both are restricted: KWin only offers
//! them to a program whose desktop file lists them, matched by the path of
//! its executable, so [`Kde::connect`] writes that file when it is missing.
//! The monitor lives as long as yuxta's connection, so a crash leaves
//! nothing behind.

mod ipc;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use wayland_client::protocol::{wl_output, wl_registry};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy as _, QueueHandle, WEnum, backend::ObjectId};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1 as output_manager, zxdg_output_v1 as xdg_output};
use wayland_protocols_plasma::fake_input::client::org_kde_kwin_fake_input as fake_input;
use wayland_protocols_plasma::screencast::v1::client::{zkde_screencast_stream_unstable_v1 as stream_v1, zkde_screencast_unstable_v1 as screencast_v1};
use yuxta_capture::PipeWireCapture;
use yuxta_core::{Button, CaptureBackend, DisplayBackend, InputBackend, InputEvent, Monitor, MonitorSpec};

/// The interfaces yuxta asks KWin for, as the desktop file lists them.
const INTERFACES: &str = "zkde_screencast_unstable_v1;org_kde_kwin_fake_input;";
/// `wl_output` version with the `name` event.
const OUTPUT_VERSION: u32 = 4;
/// Screencast version with `stream_virtual_output`.
const SCREENCAST_VERSION: u32 = 2;
/// Fake input version with `pointer_motion_absolute`.
const FAKE_INPUT_VERSION: u32 = 3;
/// `zkde_screencast_unstable_v1` pointer mode: draw the cursor into the frames.
const POINTER_EMBEDDED: u32 = 2;
/// Linux input event codes (`linux/input-event-codes.h`).
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
/// How long KWin may take to make or remove the monitor.
const SETTLE: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(20);
/// How often the idle connection to KWin reads what KWin sent.
const DRAIN_EVERY: Duration = Duration::from_secs(2);

/// Whether this process runs inside a KDE Plasma session.
pub fn in_session() -> bool {
    std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|d| d.split(':').any(|d| d.eq_ignore_ascii_case("KDE")))
}

#[derive(Default)]
struct Output {
    global: u32,
    proxy: Option<wl_output::WlOutput>,
    xdg: Option<xdg_output::ZxdgOutputV1>,
    logical_pos: Option<(i32, i32)>,
    logical_size: Option<(u32, u32)>,
    name: Option<String>,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

#[derive(Default)]
struct State {
    outputs: Vec<Output>,
    output_manager: Option<output_manager::ZxdgOutputManagerV1>,
    screencast: Option<screencast_v1::ZkdeScreencastUnstableV1>,
    fake_input: Option<fake_input::OrgKdeKwinFakeInput>,
    /// What the last stream reported: its PipeWire node, or why it failed.
    stream: Option<Result<u32, String>>,
    pending_stream: Option<ObjectId>,
}

impl State {
    fn bind_layout(&mut self, qh: &QueueHandle<Self>) {
        if let Some(manager) = &self.output_manager {
            for output in &mut self.outputs {
                if output.xdg.is_none()
                    && let Some(proxy) = &output.proxy
                {
                    output.xdg = Some(manager.get_xdg_output(proxy, qh, output.global));
                }
            }
        }
    }

    fn monitors(&self) -> Vec<Monitor> {
        self.outputs
            .iter()
            .filter_map(|o| Some(Monitor { name: o.name.clone()?, x: o.x, y: o.y, width: o.width, height: o.height }))
            .filter(|m| m.width > 0)
            .collect()
    }
}

/// A Wayland connection to KWin with the outputs and yuxta's interfaces bound.
struct Session {
    queue: EventQueue<State>,
    state: State,
    _connection: Connection,
}

impl Session {
    fn connect() -> anyhow::Result<Self> {
        let connection = Connection::connect_to_env().context("connecting to the Wayland display (is WAYLAND_DISPLAY set?)")?;
        let queue = connection.new_event_queue();
        connection.display().get_registry(&queue.handle(), ());
        let mut session = Self { queue, state: State::default(), _connection: connection };
        session.roundtrip()?;
        session.roundtrip()?;
        Ok(session)
    }

    fn roundtrip(&mut self) -> anyhow::Result<()> {
        self.queue.roundtrip(&mut self.state).context("talking to KWin")?;
        Ok(())
    }

    /// Talks to KWin until `done` holds, or gives up.
    fn wait_for<T>(&mut self, what: &str, done: impl Fn(&State) -> Option<T>) -> anyhow::Result<T> {
        let start = Instant::now();
        loop {
            self.roundtrip()?;
            if let Some(value) = done(&self.state) {
                return Ok(value);
            }
            if start.elapsed() > SETTLE {
                bail!("KWin did not {what} within {} s", SETTLE.as_secs());
            }
            std::thread::sleep(POLL);
        }
    }
}

/// Why KWin hides an interface from yuxta, and the fix.
fn not_offered(interface: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "KWin does not offer {interface} to yuxta. KWin offers it only to programs whose desktop file lists it, and yuxta wrote one at {}; \
         if this is the first run, log out and back in (or run `kbuildsycoca6`) and try again",
        user_desktop_file().map(|p| p.display().to_string()).unwrap_or_default()
    )
}

/// A virtual monitor yuxta made: output name, its stream and PipeWire node.
type Stream = (String, stream_v1::ZkdeScreencastStreamUnstableV1, u32);

pub struct Kde {
    inner: Arc<Mutex<(Session, Vec<Stream>)>>,
}

impl Kde {
    pub fn connect() -> anyhow::Result<Self> {
        if !in_session() {
            bail!("not running in a KDE Plasma session; start yuxta from a terminal inside Plasma");
        }
        if let Err(e) = ensure_desktop_file() {
            eprintln!("yuxta: could not write the desktop file KWin needs: {e:#}");
        }
        let inner = Arc::new(Mutex::new((Session::connect()?, Vec::new())));
        // KWin keeps sending output changes: read them, or they pile up until KWin drops the connection and the monitor with it.
        let weak = Arc::downgrade(&inner);
        std::thread::Builder::new()
            .name("yuxta-kwin".into())
            .spawn(move || {
                while let Some(inner) = weak.upgrade() {
                    if inner.lock().unwrap().0.roundtrip().is_err() {
                        return;
                    }
                    drop(inner);
                    std::thread::sleep(DRAIN_EVERY);
                }
            })
            .context("starting the KWin thread")?;
        Ok(Self { inner })
    }
}

impl DisplayBackend for Kde {
    fn ipc(&self, operation: &yuxta_core::ipc::Operation) -> anyhow::Result<String> {
        ipc::execute(operation)
    }

    fn mirror(&self, output: Option<&str>) -> anyhow::Result<Monitor> {
        let mut inner = self.inner.lock().unwrap();
        let (session, streams) = &mut *inner;
        session.roundtrip()?;
        let monitor = yuxta_core::ipc::select(session.state.monitors(), output)?;
        let proxy =
            session.state.outputs.iter().find(|o| o.name.as_ref() == Some(&monitor.name)).and_then(|o| o.proxy.as_ref()).context("the output vanished")?;
        let cast = session.state.screencast.as_ref().ok_or_else(|| not_offered("zkde_screencast_unstable_v1"))?;
        session.state.stream = None;
        let stream = cast.stream_output(proxy, POINTER_EMBEDDED, &session.queue.handle(), ());
        session.state.pending_stream = Some(stream.id());
        match session.wait_for("mirror the monitor", |s| s.stream.clone()) {
            Ok(Ok(node)) => {
                streams.push((monitor.name.clone(), stream, node));
                Ok(monitor)
            }
            Ok(Err(e)) => {
                stream.close();
                bail!("KWin could not mirror {}: {e}", monitor.name)
            }
            Err(e) => {
                stream.close();
                Err(e)
            }
        }
    }

    fn stop_mirror(&self, name: &str) -> anyhow::Result<()> {
        let mut inner = self.inner.lock().unwrap();
        let (session, streams) = &mut *inner;
        if let Some(at) = streams.iter().position(|(n, _, _)| n == name) {
            let (_, stream, _) = streams.remove(at);
            stream.close();
            session.roundtrip()?;
        }
        Ok(())
    }

    fn create(&self, spec: &MonitorSpec) -> anyhow::Result<Monitor> {
        let mut inner = self.inner.lock().unwrap();
        let (session, streams) = &mut *inner;
        let screencast = session.state.screencast.clone().ok_or_else(|| not_offered("zkde_screencast_unstable_v1"))?;
        let before: Vec<String> = session.state.monitors().into_iter().map(|m| m.name).collect();
        session.state.stream = None;
        let (width, height) = (spec.width as i32, spec.height as i32);
        let stream = screencast.stream_virtual_output(spec.name.clone(), width, height, 1.0, POINTER_EMBEDDED, &session.queue.handle(), ());
        session.state.pending_stream = Some(stream.id());
        let node = session.wait_for("create the virtual monitor", |s| s.stream.clone());
        let node = match node {
            Ok(Ok(node)) => node,
            Ok(Err(e)) => {
                stream.close();
                bail!("KWin could not create the virtual monitor: {e}")
            }
            Err(e) => {
                stream.close();
                return Err(e);
            }
        };
        let found = session.wait_for("show the virtual monitor", |s| s.monitors().into_iter().find(|m| !before.contains(&m.name) && m.width > 0));
        match found {
            Ok(monitor) => {
                streams.push((monitor.name.clone(), stream, node));
                Ok(monitor)
            }
            Err(e) => {
                stream.close();
                Err(e)
            }
        }
    }

    fn remove(&self, name: &str) -> anyhow::Result<()> {
        let mut inner = self.inner.lock().unwrap();
        let (session, streams) = &mut *inner;
        // Only yuxta's own streams can be closed; one from a dead process is gone already.
        let Some(at) = streams.iter().position(|(n, _, _)| n == name) else { return Ok(()) };
        let (_, stream, _) = streams.remove(at);
        stream.close();
        session.wait_for("remove the virtual monitor", |s| (!s.monitors().iter().any(|m| m.name == name)).then_some(()))
    }

    fn monitors(&self) -> anyhow::Result<Vec<Monitor>> {
        let mut inner = self.inner.lock().unwrap();
        inner.0.roundtrip()?;
        Ok(inner.0.state.monitors())
    }

    fn capture(&self, monitor: &Monitor, fps: u32) -> Option<anyhow::Result<Box<dyn CaptureBackend + Send>>> {
        let node = self.inner.lock().unwrap().1.iter().find(|(n, _, _)| *n == monitor.name).map(|(_, _, node)| *node)?;
        Some(PipeWireCapture::connect(node, monitor.width, monitor.height, fps).map(|c| Box::new(c) as Box<dyn CaptureBackend + Send>))
    }

    fn input(&self, monitor: &Monitor) -> Option<anyhow::Result<Box<dyn InputBackend + Send>>> {
        Some(FakeInput::connect(&monitor.name).map(|i| Box::new(i) as Box<dyn InputBackend + Send>))
    }
}

/// Touch through `org_kde_kwin_fake_input`, which takes positions in the
/// whole desktop's coordinates: they are offset by where the monitor sits
/// now, which follows the user moving it in System Settings.
pub struct FakeInput {
    session: Session,
    input: fake_input::OrgKdeKwinFakeInput,
    output: String,
}

impl FakeInput {
    pub fn connect(output: &str) -> anyhow::Result<Self> {
        let session = Session::connect()?;
        let input = session.state.fake_input.clone().ok_or_else(|| not_offered("org_kde_kwin_fake_input"))?;
        if input.version() < FAKE_INPUT_VERSION {
            bail!("KWin's fake input is too old for absolute positions; update Plasma");
        }
        input.authenticate("yuxta".into(), "Touch from the device that shows the virtual monitor".into());
        Ok(Self { session, input, output: output.to_string() })
    }
}

impl InputBackend for FakeInput {
    fn send(&mut self, event: InputEvent) -> anyhow::Result<()> {
        self.session.queue.dispatch_pending(&mut self.session.state)?;
        match event {
            InputEvent::Relative { dx, dy } => self.input.pointer_motion(dx, dy),
            InputEvent::Text(ch) => return self.type_us(ch),
            InputEvent::Key { code, pressed } => {
                anyhow::ensure!(self.input.version() >= 4, "KWin fake input v4 required for keyboard events");
                self.input.keyboard_key(u32::from(code), u32::from(pressed));
            }
            InputEvent::Move { x, y } | InputEvent::Pen { x, y, .. } => {
                // Capture pixels can differ from desktop coordinates on a scaled output.
                let m = self.session.state.outputs.iter().find(|o| o.name.as_ref() == Some(&self.output)).context("the output is gone")?;
                let (left, top) = m.logical_pos.unwrap_or((m.x, m.y));
                let (width, height) = m.logical_size.unwrap_or((m.width, m.height));
                let px = f64::from(left) + x.clamp(0.0, 1.0) * f64::from(width.max(1) - 1);
                let py = f64::from(top) + y.clamp(0.0, 1.0) * f64::from(height.max(1) - 1);
                self.input.pointer_motion_absolute(px, py);
            }
            InputEvent::Button { button, pressed } => {
                let code = match button {
                    Button::Left => BTN_LEFT,
                    Button::Right => BTN_RIGHT,
                };
                self.input.button(code, u32::from(pressed));
            }
            InputEvent::Scroll { dx, dy } => {
                if dy != 0.0 {
                    self.input.axis(0, dy);
                }
                if dx != 0.0 {
                    self.input.axis(1, dx);
                }
            }
        }
        self.session.queue.flush().context("sending input to KWin")?;
        Ok(())
    }
}

/// `~/.local/share/applications/yuxta.desktop`.
fn user_desktop_file() -> Option<PathBuf> {
    let data = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".local/share")))?;
    Some(data.join("applications/yuxta.desktop"))
}

/// The desktop file KWin reads to let `exe` use yuxta's interfaces.
pub fn desktop_entry(exe: &Path) -> String {
    format!(
        "[Desktop Entry]\nType=Application\nName=Yuxta\nComment=Extended monitor on any device with a browser\nExec={}\nNoDisplay=true\nX-KDE-Wayland-Interfaces={INTERFACES}\n",
        exe.display()
    )
}

/// Whether desktop file `text` lets `exe` use yuxta's interfaces.
fn grants(text: &str, exe: &Path) -> bool {
    text.lines().any(|l| l == format!("Exec={}", exe.display())) && text.lines().any(|l| l == format!("X-KDE-Wayland-Interfaces={INTERFACES}"))
}

/// Writes the desktop file for this executable unless one already names it
/// (the package installs one for `/usr/bin/yuxta`).
fn ensure_desktop_file() -> anyhow::Result<()> {
    let exe = std::env::current_exe().context("finding yuxta's own path")?;
    let wanted = desktop_entry(&exe);
    let dirs = std::env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
    let installed = dirs.split(':').map(|d| Path::new(d).join("applications/yuxta.desktop"));
    if installed.chain(user_desktop_file()).any(|p| std::fs::read_to_string(p).is_ok_and(|t| grants(&t, &exe))) {
        return Ok(());
    }
    let path = user_desktop_file().context("HOME is not set")?;
    std::fs::create_dir_all(path.parent().context("bad desktop file path")?)?;
    std::fs::write(&path, wanted).with_context(|| format!("writing {}", path.display()))?;
    // KWin looks desktop files up through KDE's service cache: refresh it now.
    let _ = std::process::Command::new("kbuildsycoca6").stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status();
    Ok(())
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(state: &mut Self, registry: &wl_registry::WlRegistry, event: wl_registry::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        match event {
            wl_registry::Event::Global { name, interface, version } => match interface.as_str() {
                "wl_output" if version >= OUTPUT_VERSION => {
                    let proxy = registry.bind(name, OUTPUT_VERSION, qh, name);
                    state.outputs.push(Output { global: name, proxy: Some(proxy), ..Default::default() });
                    state.bind_layout(qh);
                }
                "zxdg_output_manager_v1" => {
                    state.output_manager = Some(registry.bind(name, version.min(3), qh, ()));
                    state.bind_layout(qh);
                }
                "zkde_screencast_unstable_v1" if version >= SCREENCAST_VERSION => {
                    state.screencast = Some(registry.bind(name, version.min(4), qh, ()));
                }
                "org_kde_kwin_fake_input" => state.fake_input = Some(registry.bind(name, version.min(5), qh, ())),
                _ => {}
            },
            wl_registry::Event::GlobalRemove { name } => {
                if let Some(at) = state.outputs.iter().position(|o| o.global == name) {
                    let output = state.outputs.remove(at);
                    if let Some(xdg) = output.xdg {
                        xdg.destroy();
                    }
                    if let Some(proxy) = output.proxy {
                        proxy.release();
                    }
                }
            }
            _ => {}
        }
    }
}

wayland_client::delegate_noop!(State: ignore output_manager::ZxdgOutputManagerV1);

impl Dispatch<xdg_output::ZxdgOutputV1, u32> for State {
    fn event(state: &mut Self, _: &xdg_output::ZxdgOutputV1, event: xdg_output::Event, global: &u32, _: &Connection, _: &QueueHandle<Self>) {
        let Some(output) = state.outputs.iter_mut().find(|o| o.global == *global) else { return };
        match event {
            xdg_output::Event::LogicalPosition { x, y } => output.logical_pos = Some((x, y)),
            xdg_output::Event::LogicalSize { width, height } if width > 0 && height > 0 => output.logical_size = Some((width as u32, height as u32)),
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, u32> for State {
    fn event(state: &mut Self, _: &wl_output::WlOutput, event: wl_output::Event, global: &u32, _: &Connection, _: &QueueHandle<Self>) {
        let Some(output) = state.outputs.iter_mut().find(|o| o.global == *global) else { return };
        match event {
            wl_output::Event::Name { name } => output.name = Some(name),
            wl_output::Event::Geometry { x, y, .. } => (output.x, output.y) = (x, y),
            wl_output::Event::Mode { flags: WEnum::Value(flags), width, height, .. } if flags.contains(wl_output::Mode::Current) => {
                (output.width, output.height) = (width as u32, height as u32);
            }
            _ => {}
        }
    }
}

impl Dispatch<stream_v1::ZkdeScreencastStreamUnstableV1, ()> for State {
    fn event(state: &mut Self, stream: &stream_v1::ZkdeScreencastStreamUnstableV1, event: stream_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if state.pending_stream.as_ref() != Some(&stream.id()) {
            return;
        }
        match event {
            stream_v1::Event::Created { node } => state.stream = Some(Ok(node)),
            stream_v1::Event::Failed { error } => state.stream = Some(Err(error)),
            stream_v1::Event::Closed => state.stream = Some(Err("the stream was closed".into())),
            _ => {}
        }
    }
}

wayland_client::delegate_noop!(State: ignore screencast_v1::ZkdeScreencastUnstableV1);
wayland_client::delegate_noop!(State: ignore fake_input::OrgKdeKwinFakeInput);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_entry_names_the_executable_and_interfaces() {
        let entry = desktop_entry(Path::new("/usr/bin/yuxta"));
        assert!(entry.contains("\nExec=/usr/bin/yuxta\n"));
        assert!(entry.contains("X-KDE-Wayland-Interfaces=zkde_screencast_unstable_v1;org_kde_kwin_fake_input;"));
        assert!(grants(&entry, Path::new("/usr/bin/yuxta")));
        assert!(!grants(&entry, Path::new("/home/me/yuxta")));
        let packaged = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../packaging/yuxta.desktop")).unwrap();
        assert!(grants(&packaged, Path::new("/usr/bin/yuxta")), "packaging/yuxta.desktop must grant /usr/bin/yuxta");
    }
}
