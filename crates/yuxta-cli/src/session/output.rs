//! Capture, pacing, refinement and keyframe recovery are independent per output.
use super::*;
use yuxta_input::Devices;

pub(super) struct Lease<'a> {
    display: &'a dyn DisplayBackend,
    pub monitor: Monitor,
    pub mode: Mode,
    active: bool,
}

impl<'a> Lease<'a> {
    pub fn open(display: &'a dyn DisplayBackend, config: &Config, mode: Mode, mirror: Option<&str>, n: u8, hot: bool) -> anyhow::Result<Self> {
        let monitor = match mode {
            Mode::Mirror => display.mirror(mirror)?,
            Mode::Extend => {
                let mut spec = config.monitor();
                if n == 2 {
                    spec.name.push_str("-2");
                    if !spec.position.starts_with("auto") {
                        spec.position = "auto-right".into();
                    }
                }
                if hot {
                    anyhow::ensure!(!display.monitors()?.iter().any(|m| m.name == spec.name), "output {} already exists", spec.name);
                }
                display.create(&spec)?
            }
        };
        Ok(Self { display, monitor, mode, active: true })
    }

    pub fn close(&mut self) -> anyhow::Result<()> {
        if self.active {
            match self.mode {
                Mode::Mirror => self.display.stop_mirror(&self.monitor.name),
                Mode::Extend => self.display.remove(&self.monitor.name),
            }
            .with_context(|| format!("could not release {}", self.monitor.name))?;
            self.active = false;
        }
        Ok(())
    }
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        let removing = self.active && matches!(self.mode, Mode::Extend);
        match self.close() {
            Ok(()) if removing => println!("Removed the virtual monitor {}.", self.monitor.name),
            Ok(()) => {}
            Err(e) => eprintln!("yuxta: {e:#}"),
        }
    }
}

pub(super) struct Output<'a> {
    pub server: Server,
    capture: pipeline::Capture,
    pub encoder: H264,
    pub lease: Lease<'a>,
    last: Option<pipeline::Captured>,
    next_frame: Instant,
    refine_left: u32,
    refine_at: Instant,
    pub quality: Quality,
}

impl<'a> Output<'a> {
    pub fn start(lease: Lease<'a>, server: Server, config: &Config, preference: Encoder, quality: Quality) -> anyhow::Result<(Self, Devices)> {
        let display = lease.display;
        let monitor = &lease.monitor;
        let pointer = match display.input(monitor) {
            Some(input) => input?,
            None => Box::new(yuxta_input::VirtualPointer::connect(monitor, &display.monitors()?)?),
        };
        let initial = settings(monitor, quality);
        let mut encoder = open_encoder(preference, &initial)?;
        let capture = pipeline::start(display, monitor, config.refresh_hz, &mut encoder, quality.scale_percent == 100)?;
        println!(
            "{} {} ready: {}x{}, {:?} encoding, GPU capture: {}",
            lease.mode.name(),
            monitor.name,
            monitor.width,
            monitor.height,
            encoder.kind(),
            capture.gpu
        );
        let now = Instant::now();
        Ok((Self { server, capture, encoder, lease, last: None, next_frame: now, refine_left: 0, refine_at: now, quality }, Devices::new(pointer)))
    }

    pub fn size(&self) -> Settings {
        settings(&self.lease.monitor, self.quality)
    }

    // Stage the replacement before touching the current encoder. DMA-BUF
    // indices belong to one encoder and must retire with its surface pool.
    pub fn prepare(&self, config: &Config, preference: Encoder, q: Quality) -> anyhow::Result<(H264, Option<pipeline::Capture>)> {
        let monitor = &self.lease.monitor;
        let mut new = open_encoder(preference, &settings(monitor, q))?;
        let capture =
            if self.capture.gpu { Some(pipeline::start(self.lease.display, monitor, config.refresh_hz, &mut new, q.scale_percent == 100)?) } else { None };
        Ok((new, capture))
    }

    pub fn apply(&mut self, q: Quality, (encoder, capture): (H264, Option<pipeline::Capture>)) {
        if let Some(capture) = capture {
            self.capture = capture;
            self.last = None;
        }
        self.encoder = encoder;
        self.encoder.request_keyframe();
        self.quality = q;
        self.next_frame = Instant::now();
    }

    pub fn tick(&mut self, budget: Duration) -> anyhow::Result<()> {
        let server = &self.server;
        let capture = &self.capture;
        let encoder = &mut self.encoder;
        let active = server.has_client();
        // Retain the last frame across pauses. A capture already blocked on
        // damage may never wake up on a static desktop after reassignment.
        capture.active.store(active, Ordering::Relaxed);
        let frame_time = Duration::from_secs(1) / self.quality.fps;
        if !active {
            self.refine_left = 0;
        }
        // Delay reading so the capture thread retains a frame even on a static desktop.
        if Instant::now() < self.next_frame {
            std::thread::sleep(self.next_frame.saturating_duration_since(Instant::now()).min(budget));
            return Ok(());
        }
        let wait = if self.refine_left > 0 { self.refine_at.saturating_duration_since(Instant::now()).min(budget) } else { budget };
        let frame = match capture.frames.recv_timeout(wait) {
            Ok(frame) => Some(frame?),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => bail!("the capture thread stopped"),
        };
        let wants_key = server.has_client() && server.take_keyframe_request();
        if wants_key {
            encoder.request_keyframe();
        }
        match frame {
            Some(frame) => {
                let started = Instant::now();
                if server.has_client()
                    && let Some(packet) = frame.encode(encoder)?
                {
                    server.send_video(&packet);
                    self.next_frame = started + frame_time;
                    if packet.keyframe || encoder.changed_a_lot() {
                        (self.refine_left, self.refine_at) = (REFINE_FRAMES, Instant::now() + REFINE_AFTER);
                    } else {
                        self.refine_at = self.refine_at.max(Instant::now() + REFINE_AFTER);
                    }
                }
                if let Some(old) = self.last.replace(frame) {
                    let _ = capture.recycle.send(old.pixels);
                }
            }
            // A still monitor sends nothing new: answer a keyframe request with the last frame.
            None if wants_key => {
                if let Some(frame) = self.last.as_mut() {
                    frame.presented_us = yuxta_core::now_us();
                    if let Some(packet) = frame.encode(encoder)? {
                        server.send_video(&packet);
                        (self.refine_left, self.refine_at) = (REFINE_FRAMES, Instant::now() + REFINE_AFTER);
                    }
                }
            }
            None if self.refine_left > 0 && Instant::now() >= self.refine_at && server.has_client() => {
                if let Some(frame) = self.last.as_mut() {
                    frame.presented_us = yuxta_core::now_us();
                    if let Some(mut packet) = frame.encode(encoder)? {
                        packet.refine = true;
                        server.send_video(&packet);
                        self.refine_left = if packet.keyframe { REFINE_FRAMES } else { self.refine_left - 1 };
                    }
                }
                self.refine_at = Instant::now() + frame_time;
            }
            None => {}
        }
        Ok(())
    }
}

/// The input worker holds this same lock while resolving a viewer's current
/// route. Release held controls on the old pointer before forwarding new ones.
pub(super) type Inputs = Arc<std::sync::Mutex<Vec<Devices>>>;

pub(super) struct Layout<'a> {
    pub inputs: Inputs,
    pub outputs: Vec<Output<'a>>,
    pub display: &'a dyn DisplayBackend,
    pub server: &'a Server,
    pub config: &'a Config,
    pub preference: Encoder,
    pub mirror: Option<String>,
}

impl Layout<'_> {
    pub fn describe(&self, session: &mut Session, life: &mut Lifecycle) -> anyhow::Result<()> {
        let primary = &self.outputs[0];
        let monitor = &primary.lease.monitor;
        life.context.monitor.clone_from(&monitor.name);
        life.context.mode = primary.lease.mode;
        life.context.width = monitor.width;
        life.context.height = monitor.height;
        session.monitor.clone_from(&monitor.name);
        session.secondary = self.outputs.get(1).map(|o| o.lease.monitor.name.clone()).unwrap_or_default();
        session.mode = if self.outputs.len() == 2 { "extend2" } else { primary.lease.mode.name() }.into();
        session.describe_video(&primary.size(), &primary.encoder)
    }

    pub fn route(&self, id: u64, n: u8) -> anyhow::Result<()> {
        let mut inputs = self.inputs.lock().unwrap();
        let old = self.server.route_of(id).context("device disconnected")?;
        self.server.route(id, n)?;
        if old != n {
            inputs[usize::from(old - 1)].send(id, None)?;
        }
        Ok(())
    }

    pub fn switch(&mut self, target: &str) -> anyhow::Result<()> {
        let dual = target == "extend2";
        let mode = if target == "mirror" { Mode::Mirror } else { Mode::Extend };
        let replace = self.outputs[0].lease.mode != mode;
        if !replace && dual == (self.outputs.len() == 2) {
            return Ok(());
        }
        let desktop = crate::desktop::detect().context("unknown desktop")?;
        if !(desktop == crate::desktop::Desktop::Kde && !replace && !dual && self.outputs.len() == 2) {
            desktop.check_switch(target)?;
        }

        // Prepare both streams before committing mirror -> extend 2. Failed
        // preparation drops only the new leases, keeping the old stream live.
        let quality = self.outputs[0].quality;
        // A custom extension name can look like a physical connector.
        // Exclude our own outputs even if the compositor lists one first.
        let mut mirror = self.mirror.clone();
        if mode == Mode::Mirror {
            let owned = |m: &Monitor| self.outputs.iter().any(|o| o.lease.monitor.name == m.name);
            let active = self.display.mirror(mirror.as_deref())?;
            if owned(&active) {
                let available = self.display.monitors()?.into_iter().filter(|m| !owned(m)).collect();
                mirror = Some(yuxta_core::ipc::select(available, mirror.as_deref())?.name);
            } else {
                mirror = Some(active.name);
            }
        }
        let start = |n| {
            let lease = Lease::open(self.display, self.config, mode, mirror.as_deref(), n, true)?;
            Output::start(lease, self.server.output(n), self.config, self.preference, quality)
        };
        let primary = replace.then(|| start(1)).transpose()?;
        let second = (dual && self.outputs.len() == 1).then(|| start(2)).transpose()?;
        let mut inputs = self.inputs.lock().unwrap();
        if !dual && self.outputs.len() == 2 {
            self.outputs[1].lease.close()?;
            self.outputs.pop();
            inputs.pop();
            self.server.set_dual(false);
        }
        if let Some((output, pointer)) = primary {
            self.outputs[0].lease.close()?;
            self.outputs[0] = output;
            inputs[0] = pointer;
            self.server.reset_output(1);
        }
        if let Some((output, pointer)) = second {
            self.outputs.push(output);
            inputs.push(pointer);
            self.server.reset_output(2);
            self.server.set_dual(true);
            for (id, _, output, _) in self.server.devices() {
                if output == 2 {
                    let _ = inputs[0].send(id, None);
                }
            }
        }
        self.update_sizes();
        Ok(())
    }

    pub fn update_sizes(&self) {
        for output in &self.outputs {
            let size = output.size();
            output.server.set_size(size.width, size.height);
        }
    }

    pub fn reconfigure(&mut self, q: Quality) -> anyhow::Result<()> {
        let staged = self.outputs.iter().map(|o| o.prepare(self.config, self.preference, q)).collect::<anyhow::Result<Vec<_>>>()?;
        for (index, (output, new)) in self.outputs.iter_mut().zip(staged).enumerate() {
            output.apply(q, new);
            self.server.reset_output(index as u8 + 1);
        }
        self.update_sizes();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use yuxta_core::MonitorSpec;

    #[derive(Default)]
    struct Desktop {
        active: RefCell<Vec<Monitor>>,
        refuse: Cell<bool>,
    }

    impl DisplayBackend for Desktop {
        fn create(&self, spec: &MonitorSpec) -> anyhow::Result<Monitor> {
            let monitor = Monitor { name: spec.name.clone(), width: spec.width, height: spec.height, x: 0, y: 0 };
            self.active.borrow_mut().push(monitor.clone());
            Ok(monitor)
        }
        fn remove(&self, name: &str) -> anyhow::Result<()> {
            anyhow::ensure!(!self.refuse.get(), "unplug failed");
            self.active.borrow_mut().retain(|m| m.name != name);
            Ok(())
        }
        fn monitors(&self) -> anyhow::Result<Vec<Monitor>> {
            Ok(self.active.borrow().clone())
        }
    }

    #[test]
    fn hot_second_output_preserves_primary_and_retries_failed_removal() {
        let desktop = Desktop::default();
        let config = Config::default();
        let first = Lease::open(&desktop, &config, Mode::Extend, None, 1, false).unwrap();
        let open = || Lease::open(&desktop, &config, Mode::Extend, None, 2, true);
        let mut second = open().unwrap();
        assert_ne!(first.monitor.name, second.monitor.name);
        assert!(open().is_err());
        desktop.refuse.set(true);
        assert!(second.close().is_err());
        assert_eq!(desktop.monitors().unwrap().len(), 2);
        desktop.refuse.set(false);
        second.close().unwrap();
        // A staged output whose capture fails also rolls back on drop.
        drop(open().unwrap());
        assert_eq!(desktop.monitors().unwrap(), std::slice::from_ref(&first.monitor));
        drop(first);
        assert!(desktop.monitors().unwrap().is_empty());
    }
}
