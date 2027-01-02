//! The web server the device connects to: HTTPS with a self-signed
//! certificate (browsers only allow WebCodecs and app installs on secure
//! pages), the web client, and one WebSocket that carries video to the
//! device and touch back.
//!
//! Each encoded stream fans out to independently bounded queues.
//! By default a new device takes over immediately on reconnect.

pub mod cert;
pub mod h264;

use std::collections::BTreeMap;
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, SyncSender, channel, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use tungstenite::protocol::frame::CloseFrame;
use tungstenite::protocol::frame::coding::CloseCode;
use tungstenite::{Message, WebSocket};
pub use yuxta_core::protocol::parse_input;
use yuxta_core::protocol::{self, DeviceEvent, DeviceInput, Frame, Quality};
use yuxta_core::{Config, MediaSink, Packet, Transport};

/// Multi-device mode has no free slots.
pub const CLOSE_FULL: u16 = 4003;
/// Unsupported or missing protocol hello.
pub const CLOSE_PROTOCOL: u16 = 4004;
/// Close code: the token is wrong or expired.
pub const CLOSE_BAD_TOKEN: u16 = 4001;
/// Close code: another device took over.
pub const CLOSE_REPLACED: u16 = 4002;
/// Messages queued for the device before packets are dropped and the
/// stream waits for the next keyframe.
const CLIENT_QUEUE: usize = 8;
/// How long a request head may take to arrive.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(3);
/// Largest request head accepted.
const MAX_HEAD: usize = 8 * 1024;
/// How often the server pings the device.
const PING_EVERY: Duration = Duration::from_secs(2);
/// A device that sends nothing (not even a pong) for this long is gone.
const DEAD_AFTER: Duration = Duration::from_secs(10);
/// Connections still sending their request head, at once; more are closed
/// straight away. A connected device no longer counts.
const MAX_CONNECTIONS: usize = 16;
/// Of those, how many one address may hold.
const MAX_PER_ADDRESS: usize = 4;
/// A bounded input backlog. An overflowing sender is disconnected so a
/// dropped release cannot leave its buttons held.
const INPUT_QUEUE: usize = 256;
/// How long the connection loop waits for video before checking for input.
const POLL: Duration = Duration::from_millis(2);

const INDEX_HTML: &[u8] = include_bytes!("../../../web/index.html");
const APP_JS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/app.js"));
pub const DECODER_JS: &str = include_str!(concat!(env!("OUT_DIR"), "/decoder.js"));
const MANIFEST: &[u8] = include_bytes!("../../../web/manifest.webmanifest");
const ICON: &[u8] = include_bytes!("../../../web/icon.svg");

/// A device's connection, as the encoder loop sees it.
struct Client {
    name: String,
    preview: bool,
    preferred: u8,
    pinned: bool,
    output: u8,
    last_input: Option<(u64, String)>,
    v1: bool,
    tx: SyncSender<Message>,
    resync: bool,
    config: Option<String>,
    latency: Option<String>,
}

impl Client {
    fn new(name: String, v1: bool, tx: SyncSender<Message>, preview: Option<u8>) -> Self {
        Self {
            name,
            v1,
            tx,
            preview: preview.is_some(),
            preferred: preview.unwrap_or(1),
            pinned: preview.is_some(),
            output: 1,
            resync: true,
            config: None,
            latency: None,
            last_input: None,
        }
    }

    fn reset(&mut self) {
        self.config = None;
        self.resync = true;
        self.latency = None;
    }

    fn select(&mut self, dual: bool, sources: &mut [Source; 2]) {
        let output = if dual { self.preferred } else { 1 };
        if self.output != output {
            self.output = output;
            self.reset();
            sources[usize::from(output - 1)].keyframe_wanted = true;
        }
    }

    /// Configuration is ordered with the first matching keyframe, including
    /// after a queue overflow. Other devices continue at their own pace.
    fn video(&mut self, config: &str, msg: &Message, keyframe: bool) -> bool {
        if self.resync && !keyframe {
            return true;
        }
        if self.config.as_deref() != Some(config) {
            if !keyframe || self.tx.try_send(control(self.v1, config)).is_err() {
                self.resync = true;
                return false;
            }
            self.config = Some(config.to_owned());
        }
        self.resync = self.tx.try_send(msg.clone()).is_err();
        !self.resync
    }
}

struct Channels {
    input: SyncSender<DeviceInput>,
    devices: Sender<DeviceEvent>,
}

#[derive(Default)]
struct Source {
    size: (u32, u32),
    config: Option<String>,
    keyframe_wanted: bool,
}

#[derive(Default)]
struct Viewers {
    channels: Option<Channels>,
    clients: BTreeMap<u64, Client>,
    sources: [Source; 2],
    profiles: Config,
    dual: bool,
    latency_changed: bool,
    quality: Option<Quality>,
}

struct Shared {
    token: String,
    max_devices: usize,
    viewers: Mutex<Viewers>,
    next_id: AtomicU64,
}

impl Shared {
    fn new(token: String, size: (u32, u32), max_devices: usize) -> (Arc<Self>, Receiver<DeviceInput>, Receiver<DeviceEvent>) {
        let (input, events) = sync_channel(INPUT_QUEUE);
        let (devices, lifecycle) = channel();
        let shared = Arc::new(Shared {
            token,
            max_devices,
            viewers: Mutex::new(Viewers {
                channels: Some(Channels { input, devices }),
                sources: std::array::from_fn(|_| Source { size, ..Default::default() }),
                ..Default::default()
            }),
            next_id: AtomicU64::new(1),
        });
        (shared, events, lifecycle)
    }

    fn viewers(&self) -> std::sync::MutexGuard<'_, Viewers> {
        self.viewers.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn register(&self, id: u64, mut client: Client) -> bool {
        let mut viewers = self.viewers();
        let Viewers { channels: Some(channels), clients, latency_changed, dual, profiles, sources, .. } = &mut *viewers else { return false };
        let mut replaced = None;
        if client.preview {
            // Only the local socket can request this role. Bound it separately.
            if clients.values().filter(|c| c.preview).count() >= MAX_PER_ADDRESS {
                return false;
            }
        } else {
            let profile = profiles.profile(&client.name);
            if profile.mode == yuxta_core::automation::Mode::Extend && profile.output.as_deref() == Some("2") {
                client.preferred = 2;
                client.pinned = true;
            }
            let device_count = clients.values().filter(|c| !c.preview).count();
            if device_count >= self.max_devices.max(if *dual { 2 } else { 1 }) {
                if self.max_devices != 1 || *dual || device_count != 1 {
                    return false;
                }
                if let Some(old_id) = clients.iter().find_map(|(&id, c)| (!c.preview).then_some(id))
                    && let Some(old) = clients.remove(&old_id)
                {
                    let _ = old.tx.try_send(Message::Close(Some(CloseFrame { code: CloseCode::from(CLOSE_REPLACED), reason: "replaced".into() })));
                    let _ = channels.devices.send(DeviceEvent::Disconnected { id: old_id, name: old.name });
                    *latency_changed = true;
                    replaced = Some((channels.input.clone(), old_id));
                }
            }
            if *dual && !client.pinned && !clients.values().any(|c| !c.preview && c.output == 2) && device_count > 0 {
                client.preferred = 2;
            }
            let _ = channels.devices.send(DeviceEvent::Connected { id, name: client.name.clone() });
        }
        client.select(*dual, sources);
        sources[usize::from(client.output - 1)].keyframe_wanted = true;
        clients.insert(id, client);
        drop(viewers);
        if let Some((input, old_id)) = replaced {
            let _ = input.send((old_id, None));
        }
        true
    }

    fn unregister(&self, id: u64) {
        let mut viewers = self.viewers();
        if let Some(client) = viewers.clients.remove(&id)
            && !client.preview
        {
            viewers.latency_changed = true;
            let Some(channels) = &viewers.channels else { return };
            let _ = channels.devices.send(DeviceEvent::Disconnected { id, name: client.name });
            let input = channels.input.clone();
            drop(viewers);
            let _ = input.send((id, None));
        }
    }

    fn shutdown(&self) {
        let mut viewers = self.viewers();
        let Some(channels) = viewers.channels.take() else {
            return;
        };
        for (id, client) in std::mem::take(&mut viewers.clients) {
            if client.preview {
                continue;
            }
            let _ = channels.devices.send(DeviceEvent::Disconnected { id, name: client.name });
            // Once the channel closes the input worker also releases any
            // held keys, including when the queue had no room for this.
            let _ = channels.input.try_send((id, None));
            let _ = client.tx.try_send(Message::Close(None));
        }
    }
}

#[derive(Clone)]
pub struct Server {
    shared: Arc<Shared>,
    pub addr: SocketAddr,
    stop: Sender<()>,
    output: Option<u8>,
}

/// A random URL-safe token: 128 bits.
pub fn new_token() -> anyhow::Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("no randomness for the token: {e}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// Compares in time independent of where the strings differ.
pub fn same_token(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Connection ID, viewer name, active output and last input (Unix milliseconds, summary).
pub type DeviceStatus = (u64, String, u8, Option<(u64, String)>);

impl Server {
    /// A handle for one encoder. The unscoped server retains the original
    /// output 1 media API, and counts only actual devices for idleness.
    pub fn output(&self, n: u8) -> Self {
        assert!(matches!(n, 1 | 2));
        Self { output: Some(n), ..self.clone() }
    }

    fn index(&self) -> usize {
        usize::from(self.output.unwrap_or(1) - 1)
    }

    pub fn profiles(&self, config: Config) {
        self.shared.viewers().profiles = config;
    }

    pub fn devices(&self) -> Vec<DeviceStatus> {
        self.shared.viewers().clients.iter().filter(|(_, c)| !c.preview).map(|(&id, c)| (id, c.name.clone(), c.output, c.last_input.clone())).collect()
    }

    pub fn route_of(&self, id: u64) -> Option<u8> {
        self.shared.viewers().clients.get(&id).filter(|c| !c.preview).map(|c| c.output)
    }

    pub fn route(&self, id: u64, n: u8) -> anyhow::Result<()> {
        let Viewers { clients, dual, sources, latency_changed, .. } = &mut *self.shared.viewers();
        anyhow::ensure!(n == 1 || (*dual && n == 2), "output {n} is unavailable");
        let client = clients.get_mut(&id).filter(|c| !c.preview).context("device disconnected")?;
        client.preferred = n;
        client.pinned = true;
        client.select(*dual, sources);
        *latency_changed = true;
        Ok(())
    }

    /// Removing output 2 falls back to 1, retaining the preferred output
    /// for when a second extension becomes available again.
    pub fn set_dual(&self, dual: bool) {
        let mut viewers = self.shared.viewers();
        viewers.dual = dual;
        viewers.latency_changed = true;
        let Viewers { clients, sources, .. } = &mut *viewers;
        if dual
            && clients.values().filter(|c| !c.preview).count() >= 2
            && !clients.values().any(|c| !c.preview && c.preferred == 2)
            && let Some((_, client)) = clients.iter_mut().filter(|(_, c)| !c.preview).nth(1)
            && !client.pinned
        {
            client.preferred = 2;
        }
        for client in clients.values_mut() {
            client.select(dual, sources);
        }
    }

    /// Even when size and codec match, switching sources requires a
    /// fresh config and keyframe in the same FIFO as previously sent video.
    pub fn reset_output(&self, n: u8) {
        let mut viewers = self.shared.viewers();
        assert!(matches!(n, 1 | 2));
        let source = &mut viewers.sources[usize::from(n - 1)];
        source.config = None;
        source.keyframe_wanted = true;
        viewers.latency_changed = true;
        for client in viewers.clients.values_mut().filter(|c| c.output == n) {
            client.reset();
        }
    }

    /// The GUI forwards local WebSocket upgrades over a private Unix socket.
    /// No parameter on the network listener can opt a viewer out of device limits.
    pub fn preview(&self, mut stream: UnixStream) -> anyhow::Result<()> {
        let head = read_head(&mut stream)?.context("missing preview request")?;
        let req = parse_request(&head).context("invalid preview request")?;
        let n = match req.path.as_str() {
            "/preview/1" => 1,
            "/preview/2" => 2,
            _ => anyhow::bail!("invalid preview path"),
        };
        anyhow::ensure!(req.param("v") == Some("1"), "preview requires v1");
        websocket(stream, &req, &self.shared, None, Some(n))
    }

    /// The input channel carries connection IDs and a release on disconnect.
    /// Lifecycle notifications are separate so a busy pointer never delays
    /// the session's first-device provisioning decision.
    pub fn start(
        addr: SocketAddr,
        token: String,
        tls: Arc<rustls::ServerConfig>,
        size: (u32, u32),
        max_devices: usize,
    ) -> anyhow::Result<(Self, Receiver<DeviceInput>, Receiver<DeviceEvent>)> {
        anyhow::ensure!(max_devices > 0, "max_devices must be positive");
        let listener = TcpListener::bind(addr).with_context(|| format!("listening on {addr}"))?;
        let addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let (stop, stopped) = channel();
        let (shared, events, lifecycle) = Shared::new(token, size, max_devices);
        let accept = Arc::clone(&shared);
        std::thread::Builder::new()
            .name("yuxta-accept".into())
            .spawn(move || {
                let pending = Arc::new(Mutex::new(Pending::default()));
                while matches!(stopped.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)) {
                    let Ok((stream, _)) = listener.accept() else {
                        if matches!(stopped.recv_timeout(Duration::from_millis(20)), Err(std::sync::mpsc::RecvTimeoutError::Timeout)) {
                            continue;
                        }
                        break;
                    };
                    let Some(slot) = Slot::take(&pending, &stream) else { continue };
                    let (shared, tls) = (Arc::clone(&accept), Arc::clone(&tls));
                    let _ = std::thread::Builder::new().name("yuxta-conn".into()).spawn(move || {
                        let _ = serve(stream, slot, &shared, tls);
                    });
                }
                accept.shutdown();
            })
            .context("starting the web server")?;
        Ok((Self { shared, addr, stop, output: None }, events, lifecycle))
    }

    /// Stop admission, release connected viewers and close the input stream
    /// so the caller can join its input worker before removing the monitor.
    pub fn shutdown(&self) {
        self.shared.shutdown();
        let _ = self.stop.send(());
    }
}

impl Transport for Server {
    fn take_latency(&self) -> Option<String> {
        let mut viewers = self.shared.viewers();
        if !std::mem::take(&mut viewers.latency_changed) {
            return None;
        }
        Some(viewers.clients.iter().filter_map(|(id, c)| c.latency.as_ref().map(|report| format!("device {id} {report}"))).collect::<Vec<_>>().join(" | "))
    }

    fn has_client(&self) -> bool {
        self.shared.viewers().clients.values().any(|c| match self.output {
            Some(n) => c.output == n,
            None => !c.preview,
        })
    }

    fn take_keyframe_request(&self) -> bool {
        std::mem::take(&mut self.shared.viewers().sources[self.index()].keyframe_wanted)
    }

    fn take_quality(&self) -> Option<Quality> {
        self.shared.viewers().quality.take()
    }
}

impl MediaSink for Server {
    fn set_size(&self, width: u32, height: u32) {
        let mut viewers = self.shared.viewers();
        let source = &mut viewers.sources[self.index()];
        if source.size != (width, height) {
            source.size = (width, height);
            source.config = None;
            source.keyframe_wanted = true;
        }
    }

    fn send_video(&self, packet: &Packet) {
        let data = &packet.data;
        let message = Message::binary(Frame::Video { keyframe: packet.keyframe, refine: packet.refine, presented_us: packet.presented_us, data }.encode());
        let mut viewers = self.shared.viewers();
        let Viewers { clients, sources, .. } = &mut *viewers;
        let source = &mut sources[self.index()];
        if packet.keyframe
            && let Some(codec) = h264::codec_string(data)
        {
            let (w, h) = source.size;
            source.config = Some(format!(r#"{{"type":"config","codec":"{codec}","width":{w},"height":{h}}}"#));
        }
        let Some(config) = &source.config else {
            source.keyframe_wanted = true;
            return;
        };
        for client in clients.values_mut().filter(|c| c.output == self.output.unwrap_or(1)) {
            if !client.video(config, &message, packet.keyframe) {
                source.keyframe_wanted = true;
            }
        }
    }

    fn send_audio(&self, presented_us: u64, pcm: &[u8]) {
        if pcm.len() != protocol::PCM_BYTES {
            return;
        }
        let message = Message::binary(Frame::Audio { presented_us, pcm }.encode());
        for client in self.shared.viewers().clients.values().filter(|c| c.v1 && !c.preview) {
            let _ = client.tx.try_send(message.clone());
        }
    }
}

fn control(v1: bool, text: &str) -> Message {
    if v1 { Message::binary(Frame::Control(text).encode()) } else { Message::text(text.to_owned()) }
}

/// Connections still sending their request head: in total and per address.
#[derive(Default)]
struct Pending {
    total: usize,
    by_address: std::collections::HashMap<std::net::IpAddr, usize>,
}

/// A place among the [`Pending`] connections, given back when dropped.
struct Slot {
    pending: Arc<Mutex<Pending>>,
    address: std::net::IpAddr,
}

impl Slot {
    fn take(pending: &Arc<Mutex<Pending>>, stream: &TcpStream) -> Option<Self> {
        let address = stream.peer_addr().ok()?.ip();
        let mut p = pending.lock().ok()?;
        let mine = p.by_address.get(&address).copied().unwrap_or(0);
        if p.total >= MAX_CONNECTIONS || mine >= MAX_PER_ADDRESS {
            return None;
        }
        p.total += 1;
        p.by_address.insert(address, mine + 1);
        Some(Self { pending: Arc::clone(pending), address })
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        if let Ok(mut p) = self.pending.lock() {
            p.total = p.total.saturating_sub(1);
            if let Some(n) = p.by_address.get_mut(&self.address) {
                *n -= 1;
                if *n == 0 {
                    p.by_address.remove(&self.address);
                }
            }
        }
    }
}

/// The request head, read in chunks against one deadline so a slow or
/// endless sender can neither grow memory nor hold the connection.
fn read_head(stream: &mut impl Connection) -> anyhow::Result<Option<String>> {
    let deadline = Instant::now() + REQUEST_TIMEOUT;
    let mut head = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() || head.len() > MAX_HEAD {
            return Ok(None);
        }
        stream.timeout(Some(left))?;
        let n = match stream.read(&mut chunk) {
            Ok(0) => return Ok(None),
            Ok(n) => n,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        head.extend_from_slice(&chunk[..n]);
        if let Some(end) = head.windows(4).position(|w| w == b"\r\n\r\n") {
            head.truncate(end + 4);
            return Ok(String::from_utf8(head).ok());
        }
    }
}

struct Request {
    path: String,
    query: Vec<(String, String)>,
    headers: Vec<(String, String)>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    fn param(&self, name: &str) -> Option<&str> {
        self.query.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }
}

fn parse_request(head: &str) -> Option<Request> {
    let mut lines = head.lines();
    let mut first = lines.next()?.split(' ');
    if first.next()? != "GET" {
        return None;
    }
    let target = first.next()?;
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let query = query.split('&').filter_map(|kv| kv.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect();
    let headers = lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_string(), v.trim().to_string())).collect();
    Some(Request { path: path.to_string(), query, headers })
}

type Tls = rustls::StreamOwned<rustls::ServerConnection, TcpStream>;

trait Connection: Read + Write {
    fn timeout(&self, timeout: Option<Duration>) -> std::io::Result<()>;
    fn nonblocking(&self) -> std::io::Result<()>;
}

impl Connection for Tls {
    fn timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        self.sock.set_read_timeout(timeout)
    }
    fn nonblocking(&self) -> std::io::Result<()> {
        self.sock.set_nonblocking(true)
    }
}

impl Connection for UnixStream {
    fn timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        self.set_read_timeout(timeout)
    }
    fn nonblocking(&self) -> std::io::Result<()> {
        self.set_nonblocking(true)
    }
}

fn respond(stream: &mut impl Write, status: &str, kind: &str, body: &[u8]) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

fn serve(tcp: TcpStream, slot: Slot, shared: &Shared, tls: Arc<rustls::ServerConfig>) -> anyhow::Result<()> {
    tcp.set_nodelay(true)?;
    let conn = rustls::ServerConnection::new(tls)?;
    let mut stream = rustls::StreamOwned::new(conn, tcp);
    let head = read_head(&mut stream);
    let Some(head) = head? else { return Ok(()) };
    let Some(req) = parse_request(&head) else {
        return Ok(respond(&mut stream, "400 Bad Request", "text/plain", b"bad request")?);
    };
    match req.path.as_str() {
        "/" | "/index.html" => respond(&mut stream, "200 OK", "text/html; charset=utf-8", INDEX_HTML)?,
        "/app.js" => respond(&mut stream, "200 OK", "text/javascript; charset=utf-8", APP_JS)?,
        "/decoder.js" if req.param("t").is_some_and(|t| same_token(t, &shared.token)) => {
            respond(&mut stream, "200 OK", "text/javascript; charset=utf-8", DECODER_JS.as_bytes())?
        }
        "/manifest.webmanifest" => respond(&mut stream, "200 OK", "application/manifest+json", MANIFEST)?,
        "/icon.svg" => respond(&mut stream, "200 OK", "image/svg+xml", ICON)?,
        "/ws" => websocket(stream, &req, shared, Some(slot), None)?,
        _ => respond(&mut stream, "404 Not Found", "text/plain", b"not found")?,
    }
    Ok(())
}

fn close(ws: &mut WebSocket<impl Connection>, code: u16, reason: &str) {
    let _ = ws.close(Some(CloseFrame { code: CloseCode::from(code), reason: reason.into() }));
    let _ = ws.flush();
}

fn websocket(mut stream: impl Connection, req: &Request, shared: &Shared, slot: Option<Slot>, preview: Option<u8>) -> anyhow::Result<()> {
    let Some(key) = req.header("Sec-WebSocket-Key") else {
        return Ok(respond(&mut stream, "400 Bad Request", "text/plain", b"websocket only")?);
    };
    let accept = tungstenite::handshake::derive_accept_key(key.as_bytes());
    let head = format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n");
    stream.write_all(head.as_bytes())?;
    stream.flush()?;
    stream.timeout(None)?;
    stream.nonblocking()?;
    let limit = Some(protocol::CONTROL_LIMIT + 1);
    let config = tungstenite::protocol::WebSocketConfig::default().max_frame_size(limit).max_message_size(limit);
    let mut ws = WebSocket::from_raw_socket(stream, tungstenite::protocol::Role::Server, Some(config));
    if !req.param("t").is_some_and(|t| same_token(t, &shared.token)) {
        close(&mut ws, CLOSE_BAD_TOKEN, "bad token");
        return Ok(());
    }
    let (v1, name) = match req.param("v") {
        None => (false, "Browser".to_owned()),
        Some("1") => {
            let Some(name) = read_hello(&mut ws)? else {
                close(&mut ws, CLOSE_PROTOCOL, "expected hello 1");
                return Ok(());
            };
            (true, name)
        }
        _ => {
            close(&mut ws, CLOSE_PROTOCOL, "unsupported version");
            return Ok(());
        }
    };
    let id = shared.next_id.fetch_add(1, Ordering::Relaxed);
    let (tx, rx) = sync_channel(CLIENT_QUEUE);
    if !shared.register(id, Client::new(name, v1, tx, preview)) {
        close(&mut ws, CLOSE_FULL, "device limit reached");
        return Ok(());
    }
    drop(slot);
    let result = pump(&mut ws, &rx, shared, id, v1);
    shared.unregister(id);
    result
}

/// Keep the pre-authentication connection limits in force through hello.
/// A stalled hello cannot evict the current viewer.
fn read_hello(ws: &mut WebSocket<impl Connection>) -> anyhow::Result<Option<String>> {
    let start = Instant::now();
    while start.elapsed() < REQUEST_TIMEOUT {
        match ws.read() {
            Ok(Message::Binary(data)) => {
                let Some(Frame::Control(text)) = Frame::decode(&data) else { return Ok(None) };
                return Ok(protocol::hello(text).map(str::to_owned));
            }
            Ok(Message::Ping(_) | Message::Pong(_)) => {}
            Ok(_) => return Ok(None),
            Err(tungstenite::Error::Io(e)) if e.kind() == ErrorKind::WouldBlock => std::thread::sleep(POLL),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(None)
}

fn incoming(message: &Message, v1: bool) -> Option<&str> {
    match message {
        Message::Binary(data) if v1 => match Frame::decode(data)? {
            Frame::Control(text) => Some(text),
            _ => None,
        },
        Message::Text(text) if !v1 => Some(text),
        _ => None,
    }
}

/// No input may reach the desktop after the corresponding release event,
/// even when the old socket is still draining its queue on takeover.
fn receive(shared: &Shared, id: u64, text: &str) -> anyhow::Result<Option<String>> {
    let mut viewers = shared.viewers();
    // During takeover let the writer deliver the terminal close code before
    // exiting. Otherwise the old browser could reconnect and evict the new one.
    let Some(client) = viewers.clients.get_mut(&id) else { return Ok(None) };
    if text == "keyframe" {
        let index = usize::from(client.output - 1);
        viewers.sources[index].keyframe_wanted = true;
    } else if client.preview {
        return Ok(None);
    } else if let Some(event) = parse_input(text) {
        let timestamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
        let summary = match event {
            yuxta_core::InputEvent::Text(_) => "Text (hidden)".into(),
            _ => format!("{event:?}"),
        };
        client.last_input = Some((timestamp, summary));
        if let Err(std::sync::mpsc::TrySendError::Full(_)) = viewers.channels.as_ref().context("server stopped")?.input.try_send((id, Some(event))) {
            anyhow::bail!("input queue full");
        }
    } else if let Some(client_ms) = text.strip_prefix("t ").and_then(|t| t.parse::<f64>().ok()).filter(|v| v.is_finite() && (0.0..1e15).contains(v)) {
        return Ok(Some(format!(r#"{{"type":"time","client":{client_ms},"server_us":{}}}"#, yuxta_core::now_us())));
    } else if let Some(report) = parse_latency(text) {
        client.latency = Some(report);
        viewers.latency_changed = true;
    } else if let Some(q) = protocol::quality(text) {
        viewers.quality = Some(q);
    }
    Ok(None)
}

/// Moves video to the device and input from it until either side closes
/// or the device stops answering.
fn pump(ws: &mut WebSocket<impl Connection>, rx: &Receiver<Message>, shared: &Shared, id: u64, v1: bool) -> anyhow::Result<()> {
    let (mut heard, mut pinged) = (Instant::now(), Instant::now());
    loop {
        if heard.elapsed() > DEAD_AFTER {
            anyhow::bail!("the device stopped answering");
        }
        if pinged.elapsed() > PING_EVERY {
            write_blocking(ws, Message::Ping(Vec::new().into()))?;
            pinged = Instant::now();
        }
        match rx.recv_timeout(POLL) {
            Ok(msg) => {
                for queued in std::iter::once(msg).chain(rx.try_iter()).take(CLIENT_QUEUE) {
                    let closing = matches!(queued, Message::Close(_));
                    write_blocking(ws, queued)?;
                    if closing {
                        return Ok(());
                    }
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                // The replacement close message may not have fit in a full queue.
                if shared.viewers().channels.is_some() {
                    close(ws, CLOSE_REPLACED, "replaced");
                }
                return Ok(());
            }
        }
        for _ in 0..INPUT_QUEUE {
            match ws.read() {
                Ok(Message::Close(_)) => return Ok(()),
                Ok(msg) => {
                    heard = Instant::now();
                    if let Some(text) = incoming(&msg, v1)
                        && let Some(reply) = receive(shared, id, text)?
                    {
                        write_blocking(ws, control(v1, &reply))?;
                    }
                }
                Err(tungstenite::Error::Io(e)) if e.kind() == ErrorKind::WouldBlock => break,
                Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => return Ok(()),
                Err(e) => return Err(e.into()),
            }
        }
    }
}

/// Writes `msg` on the non-blocking socket, waiting out a full send buffer
/// for at most [`DEAD_AFTER`].
fn write_blocking(ws: &mut WebSocket<impl Connection>, msg: Message) -> anyhow::Result<()> {
    let start = Instant::now();
    let mut pending = Some(msg);
    loop {
        let r = match pending.take() {
            Some(m) => ws.write(m).and_then(|()| ws.flush()),
            None => ws.flush(),
        };
        match r {
            Ok(()) => return Ok(()),
            Err(tungstenite::Error::Io(e)) if e.kind() == ErrorKind::WouldBlock => {}
            Err(tungstenite::Error::WriteBufferFull(m)) => pending = Some(*m),
            Err(e) => return Err(e.into()),
        }
        if start.elapsed() > DEAD_AFTER {
            anyhow::bail!("the device stopped reading");
        }
        std::thread::sleep(POLL);
    }
}

/// A latency report from the device, `l p50 p95 rtt frames arrived50` in
/// milliseconds (`arrived50`: the median up to the moment a frame reached
/// the device, before decoding), rewritten from the parsed numbers so nothing the device
/// sends reaches a file or a terminal as it came.
fn parse_latency(text: &str) -> Option<String> {
    let mut n = text.strip_prefix("l ")?.split(' ').map(|v| v.parse::<f64>().ok().filter(|v| v.is_finite() && (0.0..1e6).contains(v)));
    let (p50, p95, rtt, frames, arrived) = (n.next()??, n.next()??, n.next()??, n.next()??, n.next()??);
    n.next().is_none().then(|| {
        format!("latency p50 {p50:.1} ms, p95 {p95:.1} ms over {frames:.0} frames (p50 {arrived:.1} ms to arrive, the rest decoding); network round trip {rtt:.1} ms")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use yuxta_core::{InputEvent, protocol::MAX_SCROLL};

    fn local_server() -> (Server, Receiver<DeviceInput>, Receiver<DeviceEvent>) {
        let (shared, input, events) = Shared::new("abc".into(), (800, 600), 1);
        (Server { shared, addr: "127.0.0.1:0".parse().unwrap(), stop: channel().0, output: None }, input, events)
    }

    fn packet(timestamp: u64) -> Packet {
        Packet { data: vec![0, 0, 1, 0x67, 0x4d, 0x40, 0x33], keyframe: true, refine: false, presented_us: timestamp }
    }

    #[test]
    fn local_preview_is_read_only_and_survives_single_device_takeover() {
        let (server, input, events) = local_server();
        let (local, remote) = UnixStream::pair().unwrap();
        remote.set_read_timeout(Some(REQUEST_TIMEOUT)).unwrap();
        let worker = server.clone();
        let thread = std::thread::spawn(move || worker.preview(local));
        let (mut preview, _) = tungstenite::client("ws://localhost/preview/1?t=abc&v=1", remote).unwrap();
        for text in ["hello 1 GUI", "m 1 1", "q 1000 50 30"] {
            preview.send(control(true, text)).unwrap();
        }
        let start = Instant::now();
        while !server.output(1).has_client() {
            assert!(start.elapsed() < REQUEST_TIMEOUT);
            std::thread::sleep(POLL);
        }
        assert!(!server.has_client());
        assert!(server.devices().is_empty());
        let (tx, _rx) = sync_channel(8);
        for id in [2, 3] {
            assert!(server.shared.register(id, Client::new("Device".into(), true, tx.clone(), None)));
        }
        server.send_video(&packet(1));
        assert!(matches!(Frame::decode(&preview.read().unwrap().into_data()), Some(Frame::Control(_))));
        assert!(matches!(Frame::decode(&preview.read().unwrap().into_data()), Some(Frame::Video { presented_us: 1, .. })));
        preview.close(None).unwrap();
        thread.join().unwrap().unwrap();
        assert!(server.take_quality().is_none());
        assert_eq!(input.try_iter().collect::<Vec<_>>(), vec![(2, None)]);
        assert_eq!(
            events.try_iter().collect::<Vec<_>>(),
            vec![
                DeviceEvent::Connected { id: 2, name: "Device".into() },
                DeviceEvent::Disconnected { id: 2, name: "Device".into() },
                DeviceEvent::Connected { id: 3, name: "Device".into() },
            ]
        );
    }

    #[test]
    fn preview_rejects_invalid_session_token() {
        let (server, _input, _events) = local_server();
        let (local, remote) = UnixStream::pair().unwrap();
        remote.set_read_timeout(Some(REQUEST_TIMEOUT)).unwrap();
        let thread = std::thread::spawn(move || server.preview(local));
        let (mut preview, _) = tungstenite::client("ws://localhost/preview/1?t=bad&v=1", remote).unwrap();
        let Message::Close(Some(close)) = preview.read().unwrap() else { panic!("expected close") };
        assert_eq!(u16::from(close.code), CLOSE_BAD_TOKEN);
        thread.join().unwrap().unwrap();
    }

    #[test]
    fn routing_resyncs_even_with_matching_configs_and_remembers_manual_override() {
        let (server, _input, events) = local_server();
        server.profiles(Config::parse("[[profiles]]\ndevice='pad'\noutput='2'").unwrap());
        let (tx, rx) = sync_channel(8);
        assert!(server.shared.register(9, Client::new("iPad".into(), true, tx, None)));
        assert_eq!(server.route_of(9), Some(1));
        assert!(server.route(9, 2).is_err());
        let (first, second) = (server.output(1), server.output(2));
        assert!(first.take_keyframe_request());
        first.send_video(&packet(1));
        let config = rx.try_recv().unwrap();
        assert!(matches!(Frame::decode(&rx.try_recv().unwrap().into_data()), Some(Frame::Video { presented_us: 1, .. })));
        server.set_dual(true);
        assert_eq!(server.route_of(9), Some(2));
        assert!(!first.has_client() && second.has_client());
        assert!(second.take_keyframe_request() && !first.take_keyframe_request());
        first.send_video(&packet(2));
        second.send_video(&Packet { keyframe: false, ..packet(3) });
        assert!(rx.try_recv().is_err());
        second.send_video(&packet(4));
        assert_eq!(rx.try_recv().unwrap(), config);
        assert!(matches!(Frame::decode(&rx.try_recv().unwrap().into_data()), Some(Frame::Video { presented_us: 4, .. })));
        server.set_dual(false);
        assert_eq!(server.route_of(9), Some(1));
        server.set_dual(true);
        assert_eq!(server.route_of(9), Some(2));
        server.route(9, 1).unwrap();
        server.set_dual(false);
        server.set_dual(true);
        assert_eq!(server.route_of(9), Some(1));
        assert_eq!(events.try_iter().count(), 1);
        receive(&server.shared, 9, "k 28 1").unwrap();
        assert!(matches!(server.devices()[0].3.as_ref(), Some((ms, summary)) if *ms > 0 && summary.contains("28")));
        receive(&server.shared, 9, "text z").unwrap();
        assert!(matches!(server.devices()[0].3.as_ref(), Some((_, summary)) if summary == "Text (hidden)"));
    }

    #[test]
    fn full_queue_retries_config_before_resuming_on_a_keyframe() {
        let (tx, rx) = sync_channel(2);
        let mut viewer = Client::new("phone".into(), true, tx, None);
        let key = Message::binary(vec![0, 1]);
        let delta = Message::binary(vec![0, 0]);
        assert!(viewer.video("initial", &key, true));
        assert!(!viewer.video("resized", &key, true));
        assert_eq!(rx.try_recv().unwrap(), control(true, "initial"));
        assert_eq!(rx.try_recv().unwrap(), key);
        assert!(viewer.video("resized", &delta, false));
        assert!(rx.try_recv().is_err());
        assert!(viewer.video("resized", &key, true));
        assert_eq!(rx.try_recv().unwrap(), control(true, "resized"));
        assert_eq!(rx.try_recv().unwrap(), key);
        assert!(viewer.video("resized", &delta, false));
        assert_eq!(rx.try_recv().unwrap(), delta);
    }

    #[test]
    fn tokens_are_random_and_compared_whole() {
        let (a, b) = (new_token().unwrap(), new_token().unwrap());
        assert_eq!(a.len(), 32);
        assert_ne!(a, b);
        assert!(same_token(&a, &a.clone()));
        assert!(!same_token(&a, &b));
        assert!(!same_token(&a, &a[..31]));
    }

    #[test]
    fn pending_connections_are_capped_in_total_and_per_address() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let pending = Arc::new(Mutex::new(Pending::default()));
        let streams: Vec<TcpStream> = (0..MAX_PER_ADDRESS + 1).map(|_| TcpStream::connect(addr).unwrap()).collect();
        let mut slots: Vec<Slot> = streams[..MAX_PER_ADDRESS].iter().map(|s| Slot::take(&pending, s).unwrap()).collect();
        assert!(Slot::take(&pending, &streams[MAX_PER_ADDRESS]).is_none(), "one address may not hold more");
        slots.pop();
        assert!(Slot::take(&pending, &streams[MAX_PER_ADDRESS]).is_some(), "a slot given back is free again");
        drop(slots);
        assert_eq!(pending.lock().unwrap().total, 0);
        assert!(pending.lock().unwrap().by_address.is_empty());
    }

    #[test]
    fn latency_reports_are_rewritten_from_numbers_only() {
        assert_eq!(
            parse_latency("l 21.04 30 4.5 290 12").unwrap(),
            "latency p50 21.0 ms, p95 30.0 ms over 290 frames (p50 12.0 ms to arrive, the rest decoding); network round trip 4.5 ms"
        );
        for bad in ["l 1 2 3 4", "l 1 2 3 4 5 6", "l 1 2 x 4 5", "l 1 2 NaN 4 5", "l -1 2 3 4 5", "l 1 2 3 4 5\n\x1b[2J"] {
            assert!(parse_latency(bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn requests_are_parsed() {
        let r = parse_request("GET /ws?t=abc&x=1 HTTP/1.1\r\nHost: x\r\nSec-WebSocket-Key: k==\r\n\r\n").unwrap();
        assert_eq!((r.path.as_str(), r.param("t"), r.header("sec-websocket-key")), ("/ws", Some("abc"), Some("k==")));
        assert!(parse_request("POST / HTTP/1.1\r\n\r\n").is_none());
    }

    #[test]
    fn input_messages_are_parsed_and_bounded() {
        assert_eq!(parse_input("m 0.5 1.7"), Some(InputEvent::Move { x: 0.5, y: 1.0 }));
        assert_eq!(parse_input("d l"), Some(InputEvent::Button { button: yuxta_core::Button::Left, pressed: true }));
        assert_eq!(parse_input("u r"), Some(InputEvent::Button { button: yuxta_core::Button::Right, pressed: false }));
        assert_eq!(parse_input("s 0 -12.5"), Some(InputEvent::Scroll { dx: 0.0, dy: -12.5 }));
        assert_eq!(parse_input("s 1e300 -1e300"), Some(InputEvent::Scroll { dx: MAX_SCROLL, dy: -MAX_SCROLL }));
        assert_eq!(parse_input("m NaN 1"), None);
        assert_eq!(parse_input("d x"), None);
        assert_eq!(parse_input("rm -rf"), None);
    }
}
