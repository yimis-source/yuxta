//! X11, experimental. X11 has no virtual monitors: the only general way is
//! to switch on a video output the graphics card has but nothing is plugged
//! into, with a mode made up for it (`xrandr --newmode`/`--addmode`). The
//! `amdgpu` and `intel` drivers allow it; `modesetting` and NVIDIA usually do
//! not, and [`X11::create`] says so. Capture copies the monitor's rectangle
//! of the screen through MIT-SHM when DAMAGE reports a change there, and
//! touch goes in through XTEST.

use std::os::fd::AsFd as _;
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use memmap2::MmapMut;
use x11rb::connection::Connection as _;
use x11rb::protocol::damage::{self, ConnectionExt as _};
use x11rb::protocol::shm::ConnectionExt as _;
use x11rb::protocol::xproto::{self, ImageFormat};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;
use yuxta_core::ipc::{self, Operation};
use yuxta_core::{Button, CaptureBackend, DisplayBackend, Frame, InputBackend, InputEvent, Monitor, MonitorSpec, PixelFormat};

/// Whether this process runs inside an X11 session.
pub fn in_session() -> bool {
    std::env::var("XDG_SESSION_TYPE").is_ok_and(|t| t == "x11") || (std::env::var_os("WAYLAND_DISPLAY").is_none() && std::env::var_os("DISPLAY").is_some())
}

/// Runs `xrandr` and returns its standard output.
pub fn xrandr(args: &[&str]) -> anyhow::Result<String> {
    let out = Command::new("xrandr").args(args).output().context("running xrandr (install xorg-xrandr)")?;
    if !out.status.success() {
        bail!("xrandr {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// One output in `xrandr --query`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Output {
    pub name: String,
    pub connected: bool,
    /// Where it shows, when it is on.
    pub geometry: Option<(i32, i32, u32, u32)>,
}

/// Every output in `xrandr --query`.
pub fn parse_query(text: &str) -> Vec<Output> {
    text.lines()
        .filter(|l| !l.starts_with(' ') && !l.starts_with("Screen "))
        .filter_map(|l| {
            let mut words = l.split_whitespace();
            let name = words.next()?.to_string();
            let connected = match words.next()? {
                "connected" => true,
                "disconnected" => false,
                _ => return None,
            };
            let geometry = words.filter(|w| *w != "primary").find_map(geometry);
            Some(Output { name, connected, geometry })
        })
        .collect()
}

/// `WxH+X+Y` as `(x, y, w, h)`.
fn geometry(word: &str) -> Option<(i32, i32, u32, u32)> {
    let (size, rest) = word.split_once('+')?;
    let (x, y) = rest.split_once('+')?;
    let (w, h) = size.split_once('x')?;
    Some((x.parse().ok()?, y.parse().ok()?, w.parse().ok()?, h.parse().ok()?))
}

/// An X modeline for `width`x`height` at `hz`, by VESA CVT with reduced
/// blanking (what `cvt -r` prints): pixel clock in MHz, then horizontal and
/// vertical timings.
pub fn cvt_reduced(width: u32, height: u32, hz: u32) -> (f64, [u32; 4], [u32; 4]) {
    let width = width / 8 * 8;
    // The aspect ratio picks the sync width, tested exactly as xorg's `cvt` does.
    let vsync = match height {
        h if h % 3 == 0 && h * 4 / 3 == width => 4,
        h if h % 9 == 0 && h * 16 / 9 == width => 5,
        h if h % 10 == 0 && h * 16 / 10 == width => 6,
        h if h % 4 == 0 && h * 5 / 4 == width => 7,
        h if h % 9 == 0 && h * 15 / 9 == width => 7,
        _ => 10,
    };
    let h_period = (1_000_000.0 / f64::from(hz) - 460.0) / f64::from(height);
    let vblank = ((460.0 / h_period).floor() as u32 + 1).max(3 + vsync + 6);
    let (h_total, v_total) = (width + 160, height + vblank);
    let clock = (f64::from(h_total) / h_period / 0.25).floor() * 0.25;
    (clock, [width, width + 48, width + 80, h_total], [height, height + 3, height + 3 + vsync, v_total])
}

/// Modes yuxta makes start with this, so it never removes anyone else's.
const MODE_PREFIX: &str = "yuxta-";

/// The made-up mode's name.
fn mode_name(spec: &MonitorSpec) -> String {
    format!("{MODE_PREFIX}{}x{}-{}", spec.width, spec.height, spec.refresh_hz)
}

/// yuxta's own modes listed under `output` in `xrandr --query`.
fn own_modes(query: &str, output: &str) -> Vec<String> {
    query
        .lines()
        .skip_while(|l| !l.starts_with(&format!("{output} ")))
        .skip(1)
        .take_while(|l| l.starts_with(' '))
        .filter_map(|l| l.split_whitespace().next())
        .filter(|m| m.starts_with(MODE_PREFIX))
        .map(str::to_string)
        .collect()
}

/// The virtual monitor on X11: a free output switched on with its own mode.
pub struct X11;

impl X11 {
    pub fn connect() -> anyhow::Result<Self> {
        if std::env::var_os("DISPLAY").is_none() {
            bail!("DISPLAY is not set; start yuxta from a terminal inside your X11 session");
        }
        Ok(Self)
    }

    fn outputs(&self) -> anyhow::Result<Vec<Output>> {
        Ok(parse_query(&xrandr(&["--query"])?))
    }
}

fn wmctrl(args: &[&str]) -> anyhow::Result<String> {
    let result = Command::new("wmctrl").args(args).output().context("running wmctrl (install wmctrl)")?;
    anyhow::ensure!(result.status.success(), "wmctrl failed: {}", String::from_utf8_lossy(&result.stderr));
    Ok(String::from_utf8_lossy(&result.stdout).trim().into())
}

impl DisplayBackend for X11 {
    fn mirror(&self, output: Option<&str>) -> anyhow::Result<Monitor> {
        // A disconnected connector can still have a mode for yuxta extend.
        let connected = self
            .outputs()?
            .into_iter()
            .filter(|o| o.connected)
            .filter_map(|o| o.geometry.map(|(x, y, width, height)| Monitor { name: o.name, x, y, width, height }))
            .collect();
        ipc::select(connected, output)
    }

    fn ipc(&self, operation: &Operation) -> anyhow::Result<String> {
        operation.validate()?;
        match operation {
            Operation::Native(args) => {
                let args: Vec<_> = args.iter().map(String::as_str).collect();
                match args.as_slice() {
                    ["wmctrl", rest @ ..] => wmctrl(rest),
                    ["xrandr", rest @ ..] => xrandr(rest),
                    _ => bail!("expected xrandr or wmctrl and its arguments"),
                }
            }
            Operation::MoveWindow(output) => {
                let monitor = ipc::select(self.monitors()?, Some(output))?;
                wmctrl(&["-r", ":ACTIVE:", "-e", &format!("0,{},{},-1,-1", monitor.x, monitor.y)])
            }
            Operation::Workspace(..) => bail!("EWMH desktops span all outputs; use native wmctrl -s INDEX to switch globally"),
            Operation::Scale(output, factor) => xrandr(&["--output", output, "--scale", &format!("{factor}x{factor}")]),
            Operation::Transform(output, n) => {
                let rotation = ["normal", "left", "inverted", "right"][usize::from(*n % 4)];
                xrandr(&["--output", output, "--rotate", rotation, "--reflect", if *n >= 4 { "x" } else { "normal" }])
            }
        }
    }

    fn create(&self, spec: &MonitorSpec) -> anyhow::Result<Monitor> {
        let outputs = self.outputs()?;
        let free = outputs
            .iter()
            .find(|o| !o.connected && o.geometry.is_none())
            .context("no free video output to use: X11 cannot make a monitor out of nothing, and every output of this graphics card is in use or missing")?;
        let before: Vec<Monitor> = self.monitors()?;
        let (x, y) = yuxta_core::position(&spec.position, spec.width, spec.height, &before);
        let mode = mode_name(spec);
        let (clock, h, v) = cvt_reduced(spec.width, spec.height, spec.refresh_hz);
        let timings: Vec<String> = h.iter().chain(&v).map(u32::to_string).collect();
        // A leftover from a session that did not end cleanly.
        let _ = xrandr(&["--delmode", &free.name, &mode]);
        let _ = xrandr(&["--rmmode", &mode]);
        let mut newmode = vec!["--newmode".to_string(), mode.clone(), format!("{clock:.2}")];
        newmode.extend(timings);
        newmode.extend(["+hsync".into(), "-vsync".into()]);
        xrandr(&newmode.iter().map(String::as_str).collect::<Vec<_>>())?;
        let on = xrandr(&["--addmode", &free.name, &mode])
            .and_then(|_| xrandr(&["--output", &free.name, "--mode", &mode, "--pos", &format!("{x}x{y}")]))
            .and_then(|_| self.monitors()?.into_iter().find(|m| m.name == free.name).context("the output did not switch on"));
        match on {
            Ok(m) => Ok(m),
            Err(e) => {
                let _ = self.remove(&free.name);
                let _ = xrandr(&["--rmmode", &mode]);
                Err(e.context(format!(
                    "the graphics driver would not switch on the free output {}; on X11 this works with the amdgpu and intel drivers, not with modesetting or NVIDIA",
                    free.name
                )))
            }
        }
    }

    fn remove(&self, name: &str) -> anyhow::Result<()> {
        let Some(output) = self.outputs()?.into_iter().find(|o| o.name == name) else { return Ok(()) };
        if output.connected {
            bail!("{name} has a real monitor plugged in; yuxta only removes outputs it switched on");
        }
        if output.geometry.is_some() {
            xrandr(&["--output", name, "--off"])?;
        }
        // Our modes on it, made by this or an earlier session.
        for mode in own_modes(&xrandr(&["--query"])?, name) {
            let _ = xrandr(&["--delmode", name, &mode]);
            let _ = xrandr(&["--rmmode", &mode]);
        }
        Ok(())
    }

    fn monitors(&self) -> anyhow::Result<Vec<Monitor>> {
        Ok(self.outputs()?.into_iter().filter_map(|o| o.geometry.map(|(x, y, width, height)| Monitor { name: o.name, x, y, width, height })).collect())
    }

    fn capture(&self, monitor: &Monitor, fps: u32) -> Option<anyhow::Result<Box<dyn CaptureBackend + Send>>> {
        Some(ShmCapture::connect(monitor, fps).map(|c| Box::new(c) as Box<dyn CaptureBackend + Send>))
    }

    fn input(&self, monitor: &Monitor) -> Option<anyhow::Result<Box<dyn InputBackend + Send>>> {
        Some(XTest::connect(monitor).map(|i| Box::new(i) as Box<dyn InputBackend + Send>))
    }
}

/// Copies one rectangle of the screen through shared memory, whenever DAMAGE
/// reports a change inside it.
/// shortcut: the cursor is not drawn into the frames (XFixes could add it);
/// worth adding if X11 users miss it.
pub struct ShmCapture {
    conn: RustConnection,
    root: xproto::Window,
    rect: (i16, i16, u16, u16),
    seg: u32,
    map: MmapMut,
    damage: damage::Damage,
    frame_time: Duration,
    last: Option<Instant>,
}

impl ShmCapture {
    pub fn connect(monitor: &Monitor, fps: u32) -> anyhow::Result<Self> {
        let (conn, screen) = x11rb::connect(None).context("connecting to the X server (is DISPLAY set?)")?;
        let root = conn.setup().roots[screen].root;
        conn.damage_query_version(1, 1)?.reply().context("the X server has no DAMAGE extension")?;
        let size = monitor.width * monitor.height * 4;
        let seg = conn.generate_id()?;
        let reply = conn.shm_create_segment(seg, size, false)?.reply().context("the X server cannot share memory (MIT-SHM 1.2)")?;
        // SAFETY: the X server keeps the segment alive while it is attached, and only writes to it when asked.
        let map = unsafe { MmapMut::map_mut(&std::fs::File::from(reply.shm_fd.as_fd().try_clone_to_owned()?)) }.context("mapping the shared frame")?;
        let damage = conn.generate_id()?;
        conn.damage_create(damage, root, damage::ReportLevel::NON_EMPTY)?.check()?;
        let rect = (monitor.x as i16, monitor.y as i16, monitor.width as u16, monitor.height as u16);
        Ok(Self { conn, root, rect, seg, map, damage, frame_time: Duration::from_secs(1) / fps.max(1), last: None })
    }

    /// Waits until something changed on the monitor.
    fn wait_for_damage(&mut self) -> anyhow::Result<()> {
        let (rx, ry, rw, rh) = (i32::from(self.rect.0), i32::from(self.rect.1), i32::from(self.rect.2), i32::from(self.rect.3));
        loop {
            let event = self.conn.wait_for_event().context("the X server went away")?;
            if let x11rb::protocol::Event::DamageNotify(e) = event {
                self.conn.damage_subtract(self.damage, x11rb::NONE, x11rb::NONE)?;
                let (x, y, w, h) = (i32::from(e.area.x), i32::from(e.area.y), i32::from(e.area.width), i32::from(e.area.height));
                if x < rx + rw && rx < x + w && y < ry + rh && ry < y + h {
                    return Ok(());
                }
            }
        }
    }
}

impl CaptureBackend for ShmCapture {
    fn next_frame(&mut self, sink: &mut dyn FnMut(Frame<'_>) -> anyhow::Result<()>) -> anyhow::Result<()> {
        // The first frame goes out at once; after that, only changes, at most at the frame rate.
        if let Some(last) = self.last {
            self.wait_for_damage()?;
            std::thread::sleep(self.frame_time.saturating_sub(last.elapsed()));
        }
        let (x, y, w, h) = self.rect;
        let image = self.conn.shm_get_image(self.root, x, y, w, h, !0, ImageFormat::Z_PIXMAP.into(), self.seg, 0)?.reply().context("copying the screen")?;
        if image.depth != 24 && image.depth != 32 {
            bail!("the X screen is {} bits deep; yuxta needs 24", image.depth);
        }
        self.last = Some(Instant::now());
        let presented_us = yuxta_core::now_us();
        sink(Frame { width: u32::from(w), height: u32::from(h), stride: u32::from(w) * 4, format: PixelFormat::Xrgb8888, data: &self.map, presented_us })
    }
}

/// Wheel units per click: `wl_pointer` axis values, as the web client sends them.
const WHEEL_STEP: f64 = 10.0;

/// Touch through XTEST, offset by where the monitor sits on the screen.
pub struct XTest {
    conn: RustConnection,
    root: xproto::Window,
    monitor: Monitor,
    wheel: (f64, f64),
}

impl XTest {
    pub fn connect(monitor: &Monitor) -> anyhow::Result<Self> {
        let (conn, screen) = x11rb::connect(None).context("connecting to the X server (is DISPLAY set?)")?;
        let root = conn.setup().roots[screen].root;
        conn.xtest_get_version(2, 2)?.reply().context("the X server has no XTEST extension")?;
        Ok(Self { conn, root, monitor: monitor.clone(), wheel: (0.0, 0.0) })
    }

    fn click(&self, button: u8) -> anyhow::Result<()> {
        self.conn.xtest_fake_input(xproto::BUTTON_PRESS_EVENT, button, 0, self.root, 0, 0, 0)?;
        self.conn.xtest_fake_input(xproto::BUTTON_RELEASE_EVENT, button, 0, self.root, 0, 0, 0)?;
        Ok(())
    }
}

/// Whole wheel clicks in `*acc`, keeping the rest for next time.
fn wheel_clicks(acc: &mut f64, delta: f64) -> i32 {
    *acc += delta;
    let clicks = (*acc / WHEEL_STEP).trunc();
    *acc -= clicks * WHEEL_STEP;
    clicks as i32
}

impl InputBackend for XTest {
    fn send(&mut self, event: InputEvent) -> anyhow::Result<()> {
        let m = &self.monitor;
        match event {
            InputEvent::Relative { dx, dy } => {
                self.conn.xtest_fake_input(xproto::MOTION_NOTIFY_EVENT, 1, 0, self.root, dx.round() as i16, dy.round() as i16, 0)?;
            }
            InputEvent::Text(ch) => return self.type_us(ch),
            InputEvent::Key { code, pressed } => {
                let kind = if pressed { xproto::KEY_PRESS_EVENT } else { xproto::KEY_RELEASE_EVENT };
                let keycode = u8::try_from(code + 8)?;
                self.conn.xtest_fake_input(kind, keycode, 0, self.root, 0, 0, 0)?;
            }
            InputEvent::Move { x, y } | InputEvent::Pen { x, y, .. } => {
                let px = m.x + (x.clamp(0.0, 1.0) * f64::from(m.width.max(1) - 1)).round() as i32;
                let py = m.y + (y.clamp(0.0, 1.0) * f64::from(m.height.max(1) - 1)).round() as i32;
                self.conn.xtest_fake_input(xproto::MOTION_NOTIFY_EVENT, 0, 0, self.root, px as i16, py as i16, 0)?;
            }
            InputEvent::Button { button, pressed } => {
                let detail = match button {
                    Button::Left => 1,
                    Button::Right => 3,
                };
                let kind = if pressed { xproto::BUTTON_PRESS_EVENT } else { xproto::BUTTON_RELEASE_EVENT };
                self.conn.xtest_fake_input(kind, detail, 0, self.root, 0, 0, 0)?;
            }
            InputEvent::Scroll { dx, dy } => {
                // X buttons 4 and 5 scroll up and down, 6 and 7 left and right.
                let (v, h) = (wheel_clicks(&mut self.wheel.1, dy), wheel_clicks(&mut self.wheel.0, dx));
                for _ in 0..v.abs() {
                    self.click(if v > 0 { 5 } else { 4 })?;
                }
                for _ in 0..h.abs() {
                    self.click(if h > 0 { 7 } else { 6 })?;
                }
            }
        }
        self.conn.flush().context("sending input to the X server")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mirror_existing_x11_output() -> anyhow::Result<()> {
        // Only run on an explicitly provided test server (e.g. xvfb-run).
        if std::env::var_os("YUXTA_TEST_X11").is_none() {
            return Ok(());
        }
        let server = X11::connect()?;
        let before = server.monitors()?;
        let monitor = server.mirror(None)?;
        assert_eq!(server.mirror(Some(&monitor.name))?, monitor);
        let mut capture = server.capture(&monitor, 60).unwrap()?;
        let mut seen = false;
        capture.next_frame(&mut |frame| {
            assert_eq!((frame.width, frame.height), (monitor.width, monitor.height));
            seen = true;
            Ok(())
        })?;
        assert!(seen);
        server.stop_mirror(&monitor.name)?;
        assert_eq!(server.monitors()?, before);
        Ok(())
    }

    #[test]
    fn modelines_match_cvt() {
        // `cvt -r 1920 1080 60`: 138.50  1920 1968 2000 2080  1080 1083 1088 1111
        assert_eq!(cvt_reduced(1920, 1080, 60), (138.5, [1920, 1968, 2000, 2080], [1080, 1083, 1088, 1111]));
        // `cvt -r 2000 1200 60`: 159.75  2000 2048 2080 2160  1200 1203 1213 1235
        assert_eq!(cvt_reduced(2000, 1200, 60), (159.75, [2000, 2048, 2080, 2160], [1200, 1203, 1213, 1235]));
        // `cvt -r 2560 1600 60`: 268.50  2560 2608 2640 2720  1600 1603 1609 1646
        assert_eq!(cvt_reduced(2560, 1600, 60), (268.5, [2560, 2608, 2640, 2720], [1600, 1603, 1609, 1646]));
    }

    #[test]
    fn xrandr_query_is_read() {
        let text = "Screen 0: minimum 320 x 200, current 3920 x 1200, maximum 16384 x 16384
DisplayPort-0 connected primary 1920x1080+0+0 (normal left inverted right x axis y axis) 527mm x 296mm
   1920x1080     60.00*+
HDMI-A-0 disconnected (normal left inverted right x axis y axis)
DisplayPort-1 disconnected 2000x1200+1920+0 (normal left inverted right x axis y axis) 0mm x 0mm
   yuxta-2000x1200-60  60.00*
   1920x1080_60.00  59.96
";
        let outputs = parse_query(text);
        assert_eq!(outputs.len(), 3);
        assert_eq!(outputs[0], Output { name: "DisplayPort-0".into(), connected: true, geometry: Some((0, 0, 1920, 1080)) });
        assert_eq!(outputs[1], Output { name: "HDMI-A-0".into(), connected: false, geometry: None });
        assert_eq!(outputs[2].geometry, Some((1920, 0, 2000, 1200)));
        assert_eq!(own_modes(text, "DisplayPort-1"), ["yuxta-2000x1200-60"], "a mode the user made with cvt is left alone");
        assert!(own_modes(text, "DisplayPort-0").is_empty());
    }

    #[test]
    fn wheel_keeps_the_remainder() {
        let mut acc = 0.0;
        assert_eq!(wheel_clicks(&mut acc, 4.0), 0);
        assert_eq!(wheel_clicks(&mut acc, 7.0), 1);
        assert_eq!(wheel_clicks(&mut acc, -25.0), -2);
        assert!((acc - -4.0).abs() < 1e-9);
    }
}
