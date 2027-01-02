//! The running session: `yuxta up` writes its pid and monitor name to
//! `$XDG_RUNTIME_DIR/yuxta/session`, so `yuxta down` and `yuxta status` find
//! it from another terminal.

use std::net::{IpAddr, SocketAddr};
use std::os::unix::net::UnixDatagram;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use rustix::process::{Pid, Signal};
use yuxta_core::automation::{Context as HookContext, Encoder, Event, IdleTimer, Mode, Profile, Runner};
use yuxta_core::protocol::{DeviceEvent, Quality};
use yuxta_core::{Config, DisplayBackend, EncoderBackend, MediaSink, Monitor, Transport};
use yuxta_encode::{H264, Kind, Settings};
use yuxta_transport::Server;

use crate::{control, pipeline};
mod output;
use output::{Layout, Lease, Output};

/// How long `yuxta down` waits for a running `yuxta up` to clean up: more
/// than a desktop may take to remove the monitor (10 s), so a slow one is
/// not cut short.
const STOP_WAIT: Duration = Duration::from_secs(30);
/// After this long, `yuxta down` says what it is waiting for.
const STOP_NOTICE: Duration = Duration::from_secs(2);
/// How long a background `yuxta up` may take to have an address.
const START_WAIT: Duration = Duration::from_secs(20);
/// How often `yuxta up` checks whether it was asked to stop.
const TICK: Duration = Duration::from_millis(100);
/// How long the monitor stays still before its last picture is sharpened.
const REFINE_AFTER: Duration = Duration::from_millis(50);
/// Times the last picture is encoded again once the monitor is still: each
/// pass spends a frame's bits on what the previous one got wrong. Measured
/// on a terminal screenshot at 2000x1200 and 20 Mbit/s, a keyframe of a
/// still monitor came out at 30.6 dB and reached 43.8 dB after 20 passes,
/// with little left to gain beyond that.
const REFINE_FRAMES: u32 = 20;

/// What `yuxta up` publishes for `yuxta down`, `pair` and `status`. The
/// address holds the session token, so the file is readable only by you.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Session {
    pub pid: i32,
    pub monitor: String,
    pub secondary: String,
    pub mode: String,
    pub video: String,
    pub url: String,
    pub device: String,
    pub stats: String,
}

fn path() -> anyhow::Result<PathBuf> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set")?;
    Ok(PathBuf::from(dir).join("yuxta").join("session"))
}

/// Where a background `yuxta up` writes what it prints.
pub fn log_path() -> anyhow::Result<PathBuf> {
    Ok(path()?.with_file_name("up.log"))
}

/// Runs `yuxta ARGS` (an `up --foreground`) in its own process group, so it
/// outlives the terminal or page that started it, and waits until it has an
/// address. The child comes back so a caller that keeps running can reap it.
pub fn spawn_up(args: &[String]) -> anyhow::Result<std::process::Child> {
    use std::os::unix::fs::OpenOptionsExt as _;
    use std::os::unix::process::CommandExt as _;
    let log = log_path()?;
    std::fs::create_dir_all(log.parent().context("bad log path")?)?;
    let _ = std::fs::remove_file(&log);
    // The log holds the address with its token: yours only.
    let out = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&log).with_context(|| format!("writing {}", log.display()))?;
    let mut child = std::process::Command::new(std::env::current_exe()?)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(out.try_clone()?)
        .stderr(out)
        .process_group(0)
        .spawn()
        .context("starting yuxta up")?;
    let start = Instant::now();
    loop {
        if Session::current()?.is_some_and(|s| !s.url.is_empty()) {
            return Ok(child);
        }
        if child.try_wait()?.is_some() || start.elapsed() > START_WAIT {
            let _ = child.kill();
            let _ = child.wait();
            let text = std::fs::read_to_string(&log).unwrap_or_default();
            let why = text.lines().filter(|l| l.starts_with("yuxta:")).map(|l| l.trim_start_matches("yuxta: ")).collect::<Vec<_>>().join("\n");
            bail!("{}", if why.is_empty() { "yuxta up did not start in time".to_string() } else { why });
        }
        std::thread::sleep(TICK);
    }
}

/// `yuxta up` without `--foreground`: starts it in the background, shows
/// the address and gives the terminal back.
pub fn up_background() -> anyhow::Result<()> {
    if let Some(s) = Session::current()? {
        bail!("yuxta is already running (pid {}, monitor {}); stop it with `yuxta down`", s.pid, s.monitor);
    }
    let args: Vec<String> = std::env::args().skip(1).chain(["--foreground".to_string()]).collect();
    spawn_up(&args)?;
    pair()?;
    emit("The first time, the browser warns about the certificate: it is yuxta's own, made on this PC. Accept it to continue.\n");
    emit(&format!("yuxta runs in the background: `yuxta status` shows it, `yuxta down` stops it. Its messages go to {}.\n", log_path()?.display()));
    Ok(())
}

impl Session {
    fn parse(text: &str) -> Option<Self> {
        let mut lines = text.lines().map(str::trim);
        let pid = lines.next()?.parse().ok()?;
        let monitor = lines.next()?.to_string();
        let mut rest = || lines.next().unwrap_or_default().to_string();
        let (url, device, stats) = (rest(), rest(), rest());
        (!monitor.is_empty()).then_some(Self { pid, monitor, url, device, stats, mode: rest(), video: rest(), secondary: rest() })
    }

    /// The session on record, if its process is still alive.
    pub fn current() -> anyhow::Result<Option<Self>> {
        let Ok(text) = std::fs::read_to_string(path()?) else { return Ok(None) };
        Ok(Self::parse(&text).filter(|s| alive(s.pid)))
    }

    /// Replaces the file in one step, so a reader never sees half of it.
    fn write(&self) -> anyhow::Result<()> {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        let path = path()?;
        let dir = path.parent().context("session path has no parent")?;
        std::fs::create_dir_all(dir)?;
        let tmp = dir.join("session.tmp");
        let mut file =
            std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp).with_context(|| format!("writing {}", tmp.display()))?;
        write!(file, "{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n", self.pid, self.monitor, self.url, self.device, self.stats, self.mode, self.video, self.secondary)?;
        std::fs::rename(&tmp, &path).with_context(|| format!("writing {}", path.display()))
    }

    fn describe_video(&mut self, settings: &Settings, encoder: &H264) -> anyhow::Result<()> {
        self.video = format!("{}x{}, {} kbit/s, target {} fps, {:?}", settings.width, settings.height, settings.bitrate_kbps, settings.fps, encoder.kind());
        self.write()
    }

    fn clear() {
        if let Ok(path) = path() {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn alive(pid: i32) -> bool {
    // kill(pid, 0) succeeds for zombies. The GUI reaps its child on its
    // next status poll, which cannot happen while down() is waiting here.
    Pid::from_raw(pid).is_some_and(|p| rustix::process::test_kill_process(p).is_ok())
        && !std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| stat.rsplit_once(") ").is_some_and(|(_, rest)| rest.starts_with("Z ")))
}

// Stop input while the compositor session is still available to release held keys.
struct InputWorker<'a>(&'a Server, Option<std::thread::JoinHandle<()>>);

impl Drop for InputWorker<'_> {
    fn drop(&mut self) {
        self.0.shutdown();
        if let Some(worker) = self.1.take() {
            let _ = worker.join();
        }
    }
}

struct Published;
impl Drop for Published {
    fn drop(&mut self) {
        Session::clear();
        if let Ok(path) = path() {
            let _ = std::fs::remove_file(path.with_file_name("quality.sock"));
        }
    }
}

pub fn quality(request: Quality) -> anyhow::Result<()> {
    anyhow::ensure!(request.valid(), "expected 500–200000 kbit/s, 25–100 percent and 1–240 fps");
    let socket = UnixDatagram::unbound()?;
    socket.set_nonblocking(true)?;
    socket.send_to(&serde_json::to_vec(&request)?, path()?.with_file_name("quality.sock"))?;
    Ok(())
}

fn read_quality(socket: &UnixDatagram) -> Option<Quality> {
    let mut buf = [0; 256];
    let mut latest = None;
    while let Ok(n) = socket.recv(&mut buf) {
        if let Ok(q) = serde_json::from_slice::<Quality>(&buf[..n])
            && q.valid()
        {
            latest = Some(q);
        }
    }
    latest
}

fn publish(session: &mut Session, url: &str) -> anyhow::Result<()> {
    session.url = url.into();
    session.write()?;
    println!("Open this on your device or scan the code:\n\n  {url}\n");
    print_qr(url);
    println!("The first time, accept yuxta's own certificate. Press Ctrl+C or run `yuxta down` to stop.");
    Ok(())
}

fn open_encoder(preference: Encoder, settings: &Settings) -> anyhow::Result<H264> {
    match preference {
        Encoder::Auto => H264::open_best(settings),
        Encoder::Vaapi => H264::open(Kind::Vaapi, settings),
        Encoder::X264 => H264::open(Kind::X264, settings),
    }
}

fn settings(m: &Monitor, q: Quality) -> Settings {
    let scaled = |pixels: u32| ((pixels.saturating_mul(q.scale_percent) / 100) & !1).max(2);
    Settings { width: scaled(m.width), height: scaled(m.height), fps: q.fps, bitrate_kbps: q.bitrate_kbps, device: yuxta_encode::DEFAULT_DEVICE.into() }
}

struct Lifecycle {
    hooks: Runner,
    context: HookContext,
    devices: std::collections::BTreeMap<u64, String>,
    idle: IdleTimer,
    ready: bool,
}

impl Lifecycle {
    fn device(&mut self, event: DeviceEvent, timeout: u32) {
        let (event, id, name) = match event {
            DeviceEvent::Connected { id, name } => {
                self.devices.insert(id, name.clone());
                (Event::DeviceConnect, id, name)
            }
            DeviceEvent::Disconnected { id, name } => {
                self.devices.remove(&id);
                (Event::DeviceDisconnect, id, name)
            }
        };
        self.context.device = name;
        self.context.id = id;
        self.hooks.emit(event, &self.context);
        self.idle.update(Instant::now(), self.devices.is_empty(), timeout);
    }
    fn warn(&self, e: &anyhow::Error) {
        eprintln!("yuxta: {e:#}");
        self.error(e);
    }
    fn error(&self, e: &anyhow::Error) {
        self.hooks.emit(Event::Error, &HookContext { error: format!("{e:#}"), ..self.context.clone() });
    }
}

pub enum Start {
    Configured,
    Mirror(Option<String>),
}

pub fn up(config: &Config, start: Start, usb: bool) -> anyhow::Result<()> {
    if let Some(s) = Session::current()? {
        bail!("yuxta is already running (pid {}, monitor {}); stop it with `yuxta down`", s.pid, s.monitor);
    }
    let mut life = Lifecycle {
        hooks: Runner::new(config.hooks.clone())?,
        context: HookContext {
            mode: if matches!(start, Start::Mirror(_)) { Mode::Mirror } else { Mode::Extend },
            width: config.width,
            height: config.height,
            ..Default::default()
        },
        devices: Default::default(),
        idle: Default::default(),
        ready: false,
    };
    let result = run(config, start, usb, &mut life);
    if let Err(e) = &result {
        life.error(e);
    }
    if life.ready {
        for (id, name) in std::mem::take(&mut life.devices) {
            life.device(DeviceEvent::Disconnected { id, name }, 0);
        }
        life.hooks.emit(Event::SessionDown, &life.context);
    }
    result
}

fn run(config: &Config, start: Start, usb: bool, life: &mut Lifecycle) -> anyhow::Result<()> {
    let stop = Arc::new(AtomicBool::new(false));
    for signal in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM, signal_hook::consts::SIGHUP] {
        signal_hook::flag::register(signal, Arc::clone(&stop)).context("installing the signal handler")?;
    }
    let ip = if usb {
        IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
    } else {
        match crate::doctor::local_address() {
            Some(ip @ IpAddr::V4(v4)) if v4.is_private() => ip,
            Some(ip) => bail!("the local address {ip} is not a private network address; yuxta only listens on a home network"),
            None => bail!("no local network address; connect the PC to your network or use --usb"),
        }
    };
    let token = yuxta_transport::new_token()?;
    let tls = yuxta_transport::cert::server_config(ip)?;
    let (server, input, events) = Server::start(SocketAddr::new(ip, config.port), token.clone(), tls, (config.width, config.height), config.max_devices)?;
    let _reverse = usb.then(|| crate::services::Reverse::open(server.addr.port())).transpose()?;
    let mut advertisement = if config.discovery && !usb { Some(crate::services::advertise(server.addr.port())?) } else { None };
    let url = format!("https://{}/?t={token}", server.addr);
    let mut session =
        Session { pid: std::process::id() as i32, monitor: "waiting".into(), mode: "waiting".into(), device: "none".into(), ..Default::default() };
    session.write()?;
    let _published = Published;
    let socket_path = path()?.with_file_name("quality.sock");
    let _ = std::fs::remove_file(&socket_path);
    let controls = UnixDatagram::bind(socket_path)?;
    controls.set_nonblocking(true)?;
    server.profiles(config.clone());
    let bridge = control::Bridge::open(server.clone(), token)?;
    let mut manual = None;
    let mut first = None;
    let profile = if let Start::Mirror(output) = start {
        Profile { mode: Mode::Mirror, output, ..Default::default() }
    } else if config.profiles.is_empty() {
        Profile::default()
    } else {
        publish(&mut session, &url)?;
        loop {
            if stop.load(Ordering::Relaxed) {
                return Ok(());
            }
            if let Ok(control::Request(command, stream)) = bridge.0.try_recv() {
                match command {
                    control::Command::Mode(target) => {
                        // A rejected manual selection must not consume the
                        // first-device profile or end the waiting session.
                        let check = match target.as_str() {
                            "extend2" => crate::desktop::detect().context("unknown desktop").and_then(|d| d.check_switch(&target)),
                            "mirror" => crate::desktop::connect().and_then(|d| yuxta_core::ipc::select(d.monitors()?, None).map(|_| ())),
                            _ => Ok(()),
                        };
                        if let Err(e) = check {
                            control::reply(stream, Err(e));
                            continue;
                        }
                        let mode = if target == "mirror" { Mode::Mirror } else { Mode::Extend };
                        manual = Some((target, stream));
                        break Profile { mode, ..Default::default() };
                    }
                    _ => control::reply(stream, Err(anyhow::anyhow!("waiting for first device"))),
                }
            }
            match events.recv_timeout(TICK) {
                Ok(DeviceEvent::Connected { id, name }) => {
                    let profile = config.profile(&name);
                    life.context.device = name.clone();
                    life.context.id = id;
                    first = Some(DeviceEvent::Connected { id, name });
                    break profile;
                }
                Ok(_) | Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => bail!("device listener stopped"),
            }
        }
    };
    let config = profile.apply(config);
    life.context.profile.clone_from(&profile.name);
    let display = crate::desktop::connect()?;
    let mirror = if profile.mode == Mode::Mirror { profile.output.clone() } else { None };
    let lease = Lease::open(&*display, &config, profile.mode, mirror.as_deref(), 1, false)?;
    session.monitor.clone_from(&lease.monitor.name);
    session.mode = profile.mode.name().into();
    session.write()?;
    let quality = Quality { fps: config.refresh_hz, scale_percent: 100, bitrate_kbps: config.bitrate_kbps };
    let (primary, pointer) = Output::start(lease, server.output(1), &config, profile.encoder, quality)?;
    let mut layout = Layout {
        inputs: Arc::new(std::sync::Mutex::new(vec![pointer])),
        outputs: vec![primary],
        display: &*display,
        server: &server,
        config: &config,
        preference: profile.encoder,
        mirror,
    };
    layout.update_sizes();
    layout.describe(&mut session, life)?;
    let inputs = layout.inputs.clone();
    let routes = server.clone();
    let worker = std::thread::Builder::new()
        .name("yuxta-input".into())
        .spawn(move || {
            for (id, event) in input {
                let mut inputs = inputs.lock().unwrap();
                let route = routes.route_of(id);
                for (i, pointer) in inputs.iter_mut().enumerate() {
                    if (event.is_none() || route == Some(i as u8 + 1))
                        && let Err(e) = pointer.send(id, event)
                    {
                        eprintln!("yuxta: input: {e:#}");
                    }
                }
            }
        })
        .context("starting the input thread")?;
    let _worker = InputWorker(&server, Some(worker));
    if let Some((target, stream)) = manual {
        let result = layout.switch(&target);
        layout.describe(&mut session, life)?;
        control::reply(stream, result);
    }
    let mut audio = None;
    if session.url.is_empty() {
        publish(&mut session, &url)?;
    }
    life.ready = true;
    life.hooks.emit(Event::SessionUp, &life.context);
    let mut pending = None;
    let mut change_after = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        for event in first.take().into_iter().chain(events.try_iter()) {
            let was_empty = life.devices.is_empty();
            life.device(event, config.disconnect_timeout_s);
            if config.audio {
                if life.devices.is_empty() {
                    audio = None;
                } else if was_empty {
                    match crate::services::audio(server.clone()) {
                        Ok(service) => audio = Some(service),
                        Err(e) => life.warn(&e),
                    }
                }
            }

            session.device = if life.devices.is_empty() { "none".into() } else { format!("{} connected", life.devices.len()) };
            session.write()?;
        }
        for (service, name) in [(&mut audio, "parec"), (&mut advertisement, "avahi-publish-service")] {
            if let Some(child) = service
                && let Some(status) = child.status()?
            {
                life.warn(&anyhow::anyhow!("{name} exited ({status}), continuing without it"));
                *service = None;
            }
        }
        if let Some(report) = server.take_latency() {
            session.stats = report;
            session.write()?;
        }
        if life.idle.expired(Instant::now()) && !server.has_client() {
            life.hooks.emit(Event::Idle, &life.context);
            break;
        }
        for control::Request(command, stream) in bridge.0.try_iter() {
            let result = match command {
                control::Command::Route(id, n) => layout.route(id, n),
                control::Command::Mode(target) => {
                    let result = layout.switch(&target);
                    layout.describe(&mut session, life)?;
                    result
                }
            };
            if let Err(e) = &result {
                life.warn(e);
            }
            control::reply(stream, result);
        }
        pending = read_quality(&controls).or(server.take_quality()).or(pending);
        if Instant::now() >= change_after
            && let Some(q) = pending.take()
            && q != layout.outputs[0].quality
            && q.valid()
        {
            change_after = Instant::now() + Duration::from_millis(500);
            match layout.reconfigure(q) {
                Ok(()) => layout.describe(&mut session, life)?,
                Err(e) => life.warn(&e.context("quality unchanged")),
            }
        }
        // Neither a still nor a low-fps monitor should block its sibling.
        let budget = if layout.outputs.len() == 1 { TICK } else { Duration::from_millis(2) };
        for output in &mut layout.outputs {
            output.tick(budget)?;
        }
    }
    Ok(())
}

fn qr(text: &str) -> String {
    match qrcode::QrCode::new(text) {
        Ok(code) => code.render::<qrcode::render::unicode::Dense1x2>().quiet_zone(true).build(),
        Err(e) => format!("(cannot draw the QR code: {e}; type the address instead)"),
    }
}

fn print_qr(text: &str) {
    println!("{}", qr(text));
}

/// Writes `text` to standard output, ending quietly when the reader went away
/// (`yuxta status | head`) instead of failing.
fn emit(text: &str) {
    use std::io::Write as _;
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(text.as_bytes()).and_then(|()| out.flush());
}

/// Stops a running `yuxta up`, then makes sure no virtual monitor is left.
pub fn down(config: &Config) -> anyhow::Result<()> {
    let (monitor, secondary) = match Session::current()? {
        Some(s) => {
            let pid = Pid::from_raw(s.pid).context("bad pid in the session file")?;
            rustix::process::kill_process(pid, Signal::TERM).context("stopping yuxta")?;
            let start = Instant::now();
            let mut told = false;
            while alive(s.pid) && start.elapsed() < STOP_WAIT {
                if !told && start.elapsed() > STOP_NOTICE {
                    println!("Waiting for yuxta (pid {}) to stop…", s.pid);
                    told = true;
                }
                std::thread::sleep(TICK);
            }
            if alive(s.pid) {
                // Stuck: end it, then remove the monitor from here.
                rustix::process::kill_process(pid, Signal::KILL).context("stopping yuxta")?;
                println!("yuxta (pid {}) did not stop within {} s; ended it.", s.pid, STOP_WAIT.as_secs());
            } else {
                println!("Stopped yuxta (pid {}).", s.pid);
            }
            if matches!(s.mode.as_str(), "mirror" | "waiting") {
                Session::clear();
                return Ok(());
            }
            (s.monitor, s.secondary)
        }
        None => {
            if let Ok(text) = std::fs::read_to_string(path()?)
                && let Some(s) = Session::parse(&text)
            {
                if matches!(s.mode.as_str(), "mirror" | "waiting") {
                    Session::clear();
                    return Ok(());
                }
                (s.monitor, s.secondary)
            } else {
                (config.monitor_name.clone(), String::new())
            }
        }
    };
    let display = crate::desktop::connect()?;
    if !secondary.is_empty() {
        display.remove(&secondary)?;
    }
    display.remove(&monitor)?;
    Session::clear();
    println!("No virtual monitor {monitor} left.");
    Ok(())
}

/// `yuxta pair`: the running session's address and QR code again.
pub fn pair() -> anyhow::Result<()> {
    let Some(s) = Session::current()? else { bail!("yuxta is not running; start it with `yuxta up`") };
    anyhow::ensure!(!s.url.is_empty(), "the session is still starting; try again in a moment");
    emit(&format!("Open this on the device, or scan the code:\n\n  {}\n\n{}\nKeep this address private.\n", s.url, qr(&s.url)));
    Ok(())
}

/// `yuxta status`: the running session, its device and its measurements.
pub fn status() -> anyhow::Result<()> {
    let Some(s) = Session::current()? else {
        emit("yuxta is not running.\n");
        return Ok(());
    };
    let mut text = if s.mode == "waiting" {
        format!("Running: pid {}, waiting for a device profile.\n", s.pid)
    } else {
        format!("Running: pid {}, {} {}.\n", s.pid, s.mode, s.monitor)
    };
    if !s.secondary.is_empty() {
        text += &format!("Second output: {}.\n", s.secondary);
    }
    if s.url.starts_with("https://127.0.0.1:") {
        text += "Transport: USB (adb reverse).\n";
    }
    text += &format!("Device: {}.\n", s.device);
    if !s.video.is_empty() {
        text += &format!("Video: {}.\n", s.video);
    }
    if !s.stats.is_empty() {
        text += &format!("Measured: {}.\n", s.stats);
    }
    if !s.url.is_empty() {
        text += &format!("Address: {} (run `yuxta pair` for the QR code).\n", s.url.split('?').next().unwrap_or_default());
    }
    emit(&text);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_file_round_trips_and_rejects_junk() {
        assert_eq!(Session::parse("123\nYUXTA\n"), Some(Session { pid: 123, monitor: "YUXTA".into(), ..Default::default() }));
        let full = Session::parse("7\nYUXTA\nhttps://h/?t=x\nconnected\nrtt 9 ms\n").unwrap();
        assert_eq!((full.url.as_str(), full.device.as_str(), full.stats.as_str()), ("https://h/?t=x", "connected", "rtt 9 ms"));
        let dual = Session::parse("8\nHEADLESS-2\nurl\nnone\n\nextend2\nvideo\nHEADLESS-3\n").unwrap();
        assert_eq!((dual.mode.as_str(), dual.secondary.as_str()), ("extend2", "HEADLESS-3"));
        assert_eq!(Session::parse("abc\nYUXTA\n"), None);
        assert_eq!(Session::parse("123\n"), None);
    }

    #[test]
    fn stream_scaling_preserves_even_dimensions() {
        let monitor = Monitor { name: "DP-1".into(), x: 0, y: 0, width: 1919, height: 1080 };
        let settings = settings(&monitor, Quality { fps: 24, bitrate_kbps: 3500, scale_percent: 50 });
        assert_eq!((settings.width, settings.height, settings.bitrate_kbps, settings.fps), (958, 540, 3500, 24));
    }

    #[test]
    fn down_does_not_wait_for_an_unreaped_child() {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let start = Instant::now();
        while alive(child.id() as i32) && start.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(TICK);
        }
        let considered_alive = alive(child.id() as i32);
        child.wait().unwrap();
        assert!(!considered_alive);
    }

    #[test]
    fn only_live_processes_count() {
        assert!(alive(std::process::id() as i32));
        assert!(!alive(i32::MAX));
    }
}
