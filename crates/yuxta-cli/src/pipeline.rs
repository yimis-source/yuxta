//! Capture on its own thread, encoding on the caller's: while one frame is
//! encoded the next is already being captured. When the encoder falls
//! behind, older frames are dropped and only the newest waits.
//!
//! With VA-API the compositor copies frames straight into the encoder's GPU
//! surfaces and no pixel passes through the CPU; otherwise frames come
//! through shared memory. On KDE Plasma and GNOME frames come from the
//! desktop's PipeWire stream, and on X11 from shared memory.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::thread::JoinHandle;

use anyhow::Context as _;
use yuxta_capture::Screencopy;
use yuxta_core::{CaptureBackend, DisplayBackend, EncoderBackend, Frame, Monitor, Packet, PixelFormat};
use yuxta_encode::{H264, Kind};

/// Where a captured frame's pixels are.
pub enum Pixels {
    /// Copied out of the compositor's shared-memory buffer.
    Memory(Vec<u8>),
    /// In the encoder's GPU surface with this index.
    Gpu(usize),
}

pub struct Captured {
    pub pixels: Pixels,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub format: PixelFormat,
    pub presented_us: u64,
}

impl Captured {
    pub fn encode(&self, encoder: &mut H264) -> anyhow::Result<Option<Packet>> {
        match &self.pixels {
            Pixels::Memory(data) => encoder.encode(Frame {
                width: self.width,
                height: self.height,
                stride: self.stride,
                format: self.format,
                data,
                presented_us: self.presented_us,
            }),
            Pixels::Gpu(index) => encoder.encode_surface(*index, self.presented_us),
        }
    }
}

/// How often a paused capture checks whether to start again.
const PAUSED_POLL: std::time::Duration = std::time::Duration::from_millis(20);
/// Frames waiting for the encoder: one, the newest.
const QUEUE: usize = 1;
/// Buffers in circulation: one being filled, one queued, one being encoded
/// and the last one kept to answer a keyframe request on a still monitor.
const BUFFERS: usize = 4;

pub struct Capture {
    pub frames: Receiver<anyhow::Result<Captured>>,
    /// Give buffers back here once encoded, so no frame allocates.
    pub recycle: SyncSender<Pixels>,
    pub dropped: Arc<AtomicUsize>,
    /// Capture only while true: nobody watching costs the compositor and
    /// us nothing. Off at the start.
    pub active: Arc<AtomicBool>,
    /// Whether frames go through the GPU only.
    pub gpu: bool,
    cancel: Option<std::os::unix::net::UnixStream>,
    _thread: JoinHandle<()>,
}

impl Drop for Capture {
    fn drop(&mut self) {
        // A retired mirror may never see another damage event.
        if let Some(socket) = &self.cancel {
            let _ = socket.shutdown(std::net::Shutdown::Both);
        }
    }
}

/// Where frames come from. One lives per output.
#[allow(clippy::large_enum_variant)]
enum Source {
    Screencopy(Screencopy),
    Desktop(Box<dyn CaptureBackend + Send>),
}

impl Source {
    fn capture(&mut self) -> &mut dyn CaptureBackend {
        match self {
            Self::Screencopy(s) => s,
            Self::Desktop(c) => &mut **c,
        }
    }
}

/// Has the compositor copy into `encoder`'s GPU surfaces.
fn gpu_path(screencopy: &mut Screencopy, encoder: &mut H264) -> anyhow::Result<()> {
    let (fourcc, width, height) = screencopy.gpu_format()?;
    let surfaces = encoder.gpu_surfaces(fourcc, BUFFERS)?;
    if surfaces.first().is_some_and(|s| (s.width, s.height) != (width, height)) {
        anyhow::bail!("the monitor is {width}x{height} but the encoder is not");
    }
    screencopy.use_gpu(surfaces)
}

pub fn start(display: &dyn DisplayBackend, monitor: &Monitor, fps: u32, encoder: &mut H264, allow_gpu: bool) -> anyhow::Result<Capture> {
    let mut source = match display.capture(monitor, fps) {
        Some(capture) => Source::Desktop(capture?),
        None => Source::Screencopy(Screencopy::connect(&monitor.name)?),
    };
    let gpu = match &mut source {
        Source::Screencopy(screencopy) if allow_gpu && encoder.kind() == Kind::Vaapi => {
            gpu_path(screencopy, encoder).inspect_err(|e| eprintln!("yuxta: GPU capture is not available ({e:#}); frames go through memory instead")).is_ok()
        }
        _ => false,
    };
    let cancel = match &source {
        Source::Screencopy(s) => Some(s.cancellation_socket()?),
        Source::Desktop(_) => None,
    };
    let (tx, frames) = sync_channel(QUEUE);
    let (recycle, spare) = sync_channel::<Pixels>(BUFFERS);
    for i in 0..BUFFERS {
        recycle.send(if gpu { Pixels::Gpu(i) } else { Pixels::Memory(Vec::new()) }).context("preparing frame buffers")?;
    }
    let dropped = Arc::new(AtomicUsize::new(0));
    let dropped_count = Arc::clone(&dropped);
    let recycle_own = recycle.clone();
    let active = Arc::new(AtomicBool::new(false));
    let active_own = Arc::clone(&active);
    let thread = std::thread::Builder::new()
        .name("yuxta-capture".into())
        .spawn(move || run(&mut source, &tx, &spare, &recycle_own, &dropped_count, &active_own))
        .context("starting the capture thread")?;
    Ok(Capture { frames, recycle, dropped, active, gpu, cancel, _thread: thread })
}

fn capture(source: &mut Source, pixels: Pixels) -> anyhow::Result<Captured> {
    match pixels {
        Pixels::Gpu(index) => {
            let Source::Screencopy(screencopy) = source else { anyhow::bail!("GPU frames need screencopy") };
            let presented_us = screencopy.next_gpu_frame(index)?;
            Ok(Captured { pixels: Pixels::Gpu(index), width: 0, height: 0, stride: 0, format: PixelFormat::Xrgb8888, presented_us })
        }
        Pixels::Memory(mut data) => {
            let mut info = None;
            source.capture().next_frame(&mut |f| {
                data.clear();
                data.extend_from_slice(&f.data[..f.stride as usize * f.height as usize]);
                info = Some((f.width, f.height, f.stride, f.format, f.presented_us));
                Ok(())
            })?;
            let (width, height, stride, format, presented_us) = info.context("capture returned no frame")?;
            Ok(Captured { pixels: Pixels::Memory(data), width, height, stride, format, presented_us })
        }
    }
}

fn run(
    source: &mut Source,
    tx: &SyncSender<anyhow::Result<Captured>>,
    spare: &Receiver<Pixels>,
    recycle: &SyncSender<Pixels>,
    dropped: &AtomicUsize,
    active: &Arc<AtomicBool>,
) {
    loop {
        if !active.load(Ordering::Relaxed) {
            while !active.load(Ordering::Relaxed) {
                if Arc::strong_count(active) == 1 {
                    return;
                }
                std::thread::sleep(PAUSED_POLL);
            }
            if let Source::Screencopy(screencopy) = source {
                screencopy.refresh();
            }
        }
        let Ok(pixels) = spare.recv() else { return };
        let item = capture(source, pixels);
        let failed = item.is_err();
        match tx.try_send(item) {
            Ok(()) => {}
            Err(TrySendError::Full(Ok(frame))) => {
                dropped.fetch_add(1, Ordering::Relaxed);
                let _ = recycle.send(frame.pixels);
            }
            Err(TrySendError::Full(Err(e))) => {
                let _ = tx.send(Err(e));
                return;
            }
            Err(TrySendError::Disconnected(_)) => return,
        }
        if failed {
            return;
        }
    }
}
