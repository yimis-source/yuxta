//! Shared types and the interfaces every backend implements.
//!
//! Each piece of the pipeline (virtual monitor, capture, encoding, transport,
//! input) is a trait, so a new compositor or encoder is a new implementation
//! and nothing else changes.

pub mod automation;
pub mod config;
pub mod ipc;
pub mod protocol;

pub use config::Config;

/// The virtual monitor to create.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MonitorSpec {
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    /// Where it sits relative to the existing monitors, in the compositor's
    /// own words (`auto-right` on Hyprland).
    pub position: String,
}

/// A monitor the compositor reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Monitor {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Creates and removes the virtual monitor.
pub trait DisplayBackend {
    /// Select a running output without creating or reconfiguring it.
    fn mirror(&self, output: Option<&str>) -> anyhow::Result<Monitor> {
        ipc::select(self.monitors()?, output)
    }
    /// End a mirror stream. Never call remove() for a borrowed output.
    fn stop_mirror(&self, _name: &str) -> anyhow::Result<()> {
        Ok(())
    }
    /// Local desktop operations for the CLI and trusted hooks only.
    fn ipc(&self, _operation: &ipc::Operation) -> anyhow::Result<String> {
        anyhow::bail!("desktop IPC is unavailable")
    }

    /// Creates the monitor and returns it as the compositor laid it out.
    fn create(&self, spec: &MonitorSpec) -> anyhow::Result<Monitor>;
    /// Removes the monitor; windows on it move back to a real one.
    fn remove(&self, name: &str) -> anyhow::Result<()>;
    /// Every monitor, virtual ones included.
    fn monitors(&self) -> anyhow::Result<Vec<Monitor>>;
    /// Capture of `monitor`, for desktops without wlr-screencopy (a PipeWire
    /// stream on KDE Plasma and GNOME, shared memory on X11). `None`: use it.
    fn capture(&self, _monitor: &Monitor, _fps: u32) -> Option<anyhow::Result<Box<dyn CaptureBackend + Send>>> {
        None
    }
    /// Touch input on `monitor`, for desktops without wlr-virtual-pointer.
    /// `None`: use wlr-virtual-pointer.
    fn input(&self, _monitor: &Monitor) -> Option<anyhow::Result<Box<dyn InputBackend + Send>>> {
        None
    }
}

/// Where the new monitor goes, from the config's Hyprland-style position:
/// `auto-right` (also `auto`), `auto-left`, `auto-up`, `auto-down` or `XxY`.
pub fn position(spec: &str, width: u32, height: u32, others: &[Monitor]) -> (i32, i32) {
    let right = others.iter().map(|m| m.x + m.width as i32).max().unwrap_or(0);
    let bottom = others.iter().map(|m| m.y + m.height as i32).max().unwrap_or(0);
    let left = others.iter().map(|m| m.x).min().unwrap_or(0);
    let top = others.iter().map(|m| m.y).min().unwrap_or(0);
    match spec {
        "auto-left" => (left - width as i32, top),
        "auto-up" => (left, top - height as i32),
        "auto-down" => (left, bottom),
        _ => spec.split_once('x').and_then(|(x, y)| Some((x.parse().ok()?, y.parse().ok()?))).unwrap_or((right, top)),
    }
}

/// Pixel layout of a captured frame, named as Wayland names them
/// (`Xrgb8888` is B, G, R, X in memory on little-endian machines).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelFormat {
    Xrgb8888,
    Argb8888,
    Xbgr8888,
    Abgr8888,
}

/// One captured frame.
pub struct Frame<'a> {
    pub width: u32,
    pub height: u32,
    /// Bytes from the start of one row to the next.
    pub stride: u32,
    pub format: PixelFormat,
    pub data: &'a [u8],
    /// Microseconds on the monotonic clock when the compositor presented it.
    pub presented_us: u64,
}

/// Captures one monitor.
pub trait CaptureBackend {
    /// Waits for the next frame and hands it to `sink`.
    fn next_frame(&mut self, sink: &mut dyn FnMut(Frame<'_>) -> anyhow::Result<()>) -> anyhow::Result<()>;
}

/// One encoded access unit.
pub struct Packet {
    pub data: Vec<u8>,
    pub keyframe: bool,
    pub presented_us: u64,
    /// The same picture again, encoded only to sharpen it on a still
    /// monitor: not a new frame, so it is left out of latency figures.
    pub refine: bool,
}

/// Turns frames into a low-latency video stream.
pub trait EncoderBackend {
    fn encode(&mut self, frame: Frame<'_>) -> anyhow::Result<Option<Packet>>;
    /// Makes the next packet a keyframe (a client just joined or lost data).
    fn request_keyframe(&mut self);
}

/// What the device sends back.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum InputEvent {
    /// A committed Unicode character, independent of physical key events.
    Text(char),
    /// Linux evdev key code.
    Key {
        code: u16,
        pressed: bool,
    },
    /// Pointer motion in desktop pixels.
    Relative {
        dx: f64,
        dy: f64,
    },
    /// Normalized coordinates and pressure, with tilt in degrees.
    Pen {
        x: f64,
        y: f64,
        pressure: f64,
        tilt_x: i16,
        tilt_y: i16,
        pressed: bool,
    },
    /// A position on the virtual monitor, `0.0..=1.0` on each axis.
    Move {
        x: f64,
        y: f64,
    },
    Button {
        button: Button,
        pressed: bool,
    },
    Scroll {
        dx: f64,
        dy: f64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Left,
    Right,
}

/// Drives the pointer and keyboard. Keyboard events follow desktop focus.
pub trait InputBackend {
    fn send(&mut self, event: InputEvent) -> anyhow::Result<()>;

    /// Fallback for desktops which can only inject physical keys (US layout).
    fn type_us(&mut self, ch: char) -> anyhow::Result<()> {
        let (code, shift) = us_key(ch).ok_or_else(|| anyhow::anyhow!("no US keyboard equivalent for {ch:?}"))?;
        if shift {
            self.send(InputEvent::Key { code: 42, pressed: true })?;
        }
        let result = self.send(InputEvent::Key { code, pressed: true }).and_then(|()| self.send(InputEvent::Key { code, pressed: false }));
        if shift {
            self.send(InputEvent::Key { code: 42, pressed: false })?;
        }
        result
    }
}

fn us_key(ch: char) -> Option<(u16, bool)> {
    for (first, plain, shifted) in [
        (2, "1234567890-=", "!@#$%^&*()_+"),
        (16, "qwertyuiop[]", "QWERTYUIOP{}"),
        (30, "asdfghjkl;'`", "ASDFGHJKL:\"~"),
        (43, "\\zxcvbnm,./", "|ZXCVBNM<>?"),
        (57, " ", ""),
    ] {
        if let Some(i) = plain.find(ch) {
            return Some((first + i as u16, false));
        }
        if let Some(i) = shifted.find(ch) {
            return Some((first + i as u16, true));
        }
    }
    None
}

/// A picture in GPU memory, shared as a DMA-BUF: the encoder makes it, the
/// capture has the compositor copy each frame into it, and the pixels never
/// pass through the CPU. One plane, packed RGB.
#[derive(Debug)]
pub struct GpuSurface {
    pub fd: std::os::fd::OwnedFd,
    /// DRM fourcc, such as `XR24`.
    pub fourcc: u32,
    pub modifier: u64,
    pub offset: u32,
    pub stride: u32,
    pub width: u32,
    pub height: u32,
}

/// Encoded media, independent of how the viewer was launched or paired.
pub trait MediaSink {
    /// The next keyframe will be encoded at this size.
    fn set_size(&self, width: u32, height: u32);
    fn send_video(&self, packet: &Packet);
    /// 10 ms of interleaved stereo PCM, 48 kHz, signed 16-bit little endian.
    fn send_audio(&self, presented_us: u64, pcm: &[u8]);
}

/// Viewer feedback. Device events and input use separate channels so the
/// pointer can run independently of the encoder's frame clock.
pub trait Transport: MediaSink {
    fn has_client(&self) -> bool;
    fn take_keyframe_request(&self) -> bool;
    fn take_latency(&self) -> Option<String>;
    fn take_quality(&self) -> Option<protocol::Quality>;
}

/// Monotonic clock in microseconds, the clock screencopy timestamps use.
pub fn now_us() -> u64 {
    let t = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    t.tv_sec as u64 * 1_000_000 + t.tv_nsec as u64 / 1_000
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(name: &str, x: i32, y: i32, width: u32, height: u32) -> Monitor {
        Monitor { name: name.into(), x, y, width, height }
    }

    #[test]
    fn positions_follow_the_hyprland_words() {
        let others = [m("A", 0, 0, 1920, 1080), m("B", 1920, 100, 1280, 1024)];
        assert_eq!(position("auto-right", 2000, 1200, &others), (3200, 0));
        assert_eq!(position("auto", 2000, 1200, &others), (3200, 0));
        assert_eq!(position("auto-left", 2000, 1200, &others), (-2000, 0));
        assert_eq!(position("auto-up", 2000, 1200, &others), (0, -1200));
        assert_eq!(position("auto-down", 2000, 1200, &others), (0, 1124));
        assert_eq!(position("100x-50", 2000, 1200, &others), (100, -50));
        assert_eq!(position("auto-right", 2000, 1200, &[]), (0, 0));
    }
}
