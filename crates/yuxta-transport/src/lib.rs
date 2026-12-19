//! The web server the device connects to: HTTPS with a self-signed
//! certificate (browsers only allow WebCodecs and app installs on secure
//! pages), the web client, and one WebSocket that carries video to the
//! device and touch back.
//!
//! One device at a time: a new device with the right token takes over, so a
//! tablet that lost Wi-Fi can come back without waiting for the old
//! connection to time out.

pub mod cert;
pub mod h264;

use std::io::{ErrorKind, Read as _, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use tungstenite::protocol::frame::CloseFrame;
use tungstenite::protocol::frame::coding::CloseCode;
use tungstenite::{Message, WebSocket};
use yuxta_core::{InputEvent, Packet, Transport};

/// Leading byte of a video message.
const MSG_VIDEO: u8 = 0;
/// Second byte of a video message: a frame that needs the ones before it.
const FLAG_DELTA: u8 = 0;
/// Second byte of a video message: a keyframe.
const FLAG_KEY: u8 = 1;
/// Second byte of a video message: the last picture again, sharper.
const FLAG_REFINE: u8 = 2;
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
/// Largest scroll one message may ask for, in pixels: more than any swipe,
/// small enough that no backend turns it into endless wheel clicks.
const MAX_SCROLL: f64 = 1000.0;
/// Touch events waiting for the desktop; past this, new ones are dropped.
const INPUT_QUEUE: usize = 256;
/// How long the connection loop waits for video before checking for input.
const POLL: Duration = Duration::from_millis(2);

const INDEX_HTML: &[u8] = include_bytes!("../../../web/index.html");
const APP_JS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/app.js"));
const MANIFEST: &[u8] = include_bytes!("../../../web/manifest.webmanifest");
const ICON: &[u8] = include_bytes!("../../../web/icon.svg");

/// A device's connection, as the encoder loop sees it.
struct Client {
    id: u64,
    tx: SyncSender<Message>,
    /// Packets were dropped: send nothing until the next keyframe.
    resync: bool,
}

struct Shared {
    token: String,
    client: Mutex<Option<Client>>,
    keyframe_wanted: AtomicBool,
    /// The `config` message, once the first keyframe told us the codec.
    config: Mutex<Option<String>>,
    next_id: AtomicU64,
    input: SyncSender<InputEvent>,
    size: (u32, u32),
    /// The device's latest latency report, as `yuxta status` shows it.
    latency: Mutex<Option<String>>,
}

pub struct Server {
    shared: Arc<Shared>,
    pub addr: SocketAddr,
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

impl Server {
    /// Listens on `addr` and serves until the process ends; `size` is the
    /// video's width and height. Touch events
    /// from the device come out of the returned receiver.
    pub fn start(addr: SocketAddr, token: String, tls: Arc<rustls::ServerConfig>, size: (u32, u32)) -> anyhow::Result<(Self, Receiver<InputEvent>)> {
        let listener = TcpListener::bind(addr).with_context(|| format!("listening on {addr}"))?;
        let (input, events) = sync_channel(INPUT_QUEUE);
        let shared = Arc::new(Shared {
            token,
            client: Mutex::new(None),
            keyframe_wanted: AtomicBool::new(false),
            config: Mutex::new(None),
            next_id: AtomicU64::new(1),
            input,
            size,
            latency: Mutex::new(None),
        });
        let accept = Arc::clone(&shared);
        std::thread::Builder::new()
            .name("yuxta-accept".into())
            .spawn(move || {
                let pending = Arc::new(Mutex::new(Pending::default()));
                for stream in listener.incoming().flatten() {
                    let Some(slot) = Slot::take(&pending, &stream) else { continue };
                    let (shared, tls) = (Arc::clone(&accept), Arc::clone(&tls));
                    let _ = std::thread::Builder::new().name("yuxta-conn".into()).spawn(move || {
                        let _ = serve(stream, slot, &shared, tls);
                    });
                }
            })
            .context("starting the web server")?;
        Ok((Self { shared, addr }, events))
    }
}

impl Transport for Server {
    /// The device's latest latency report since the last call, if any.
    fn take_latency(&self) -> Option<String> {
        self.shared.latency.lock().ok()?.take()
    }

    fn has_client(&self) -> bool {
        self.shared.client.lock().is_ok_and(|c| c.is_some())
    }

    /// Whether a device asked for a keyframe since the last call.
    fn take_keyframe_request(&self) -> bool {
        self.shared.keyframe_wanted.swap(false, Ordering::Relaxed)
    }

    /// Sends `packet` to the device, if one is connected.
    fn send_video(&self, packet: &Packet) {
        if packet.keyframe
            && let Ok(mut config) = self.shared.config.lock()
            && config.is_none()
            && let Some(codec) = h264::codec_string(&packet.data)
        {
            let (w, h) = self.shared.size;
            let msg = format!("{{\"type\":\"config\",\"codec\":\"{codec}\",\"width\":{w},\"height\":{h}}}");
            *config = Some(msg.clone());
            if let Ok(mut client) = self.shared.client.lock()
                && let Some(c) = client.as_mut()
            {
                let _ = c.tx.try_send(Message::text(msg));
            }
        }
        let Ok(mut guard) = self.shared.client.lock() else { return };
        let Some(client) = guard.as_mut() else { return };
        if client.resync && !packet.keyframe {
            return;
        }
        let mut msg = Vec::with_capacity(packet.data.len() + 10);
        msg.push(MSG_VIDEO);
        msg.push(if packet.keyframe {
            FLAG_KEY
        } else if packet.refine {
            FLAG_REFINE
        } else {
            FLAG_DELTA
        });
        msg.extend_from_slice(&packet.presented_us.to_le_bytes());
        msg.extend_from_slice(&packet.data);
        match client.tx.try_send(Message::binary(msg)) {
            Ok(()) => client.resync = false,
            Err(TrySendError::Full(_)) => {
                client.resync = true;
                self.shared.keyframe_wanted.store(true, Ordering::Relaxed);
            }
            Err(TrySendError::Disconnected(_)) => *guard = None,
        }
    }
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
fn read_head(stream: &mut Tls) -> anyhow::Result<Option<String>> {
    let deadline = Instant::now() + REQUEST_TIMEOUT;
    let mut head = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() || head.len() > MAX_HEAD {
            return Ok(None);
        }
        stream.sock.set_read_timeout(Some(left))?;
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

fn respond(stream: &mut Tls, status: &str, kind: &str, body: &[u8]) -> std::io::Result<()> {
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
    drop(slot);
    let Some(head) = head? else { return Ok(()) };
    let Some(req) = parse_request(&head) else {
        return Ok(respond(&mut stream, "400 Bad Request", "text/plain", b"bad request")?);
    };
    match req.path.as_str() {
        "/" | "/index.html" => respond(&mut stream, "200 OK", "text/html; charset=utf-8", INDEX_HTML)?,
        "/app.js" => respond(&mut stream, "200 OK", "text/javascript; charset=utf-8", APP_JS)?,
        "/manifest.webmanifest" => respond(&mut stream, "200 OK", "application/manifest+json", MANIFEST)?,
        "/icon.svg" => respond(&mut stream, "200 OK", "image/svg+xml", ICON)?,
        "/ws" => websocket(stream, &req, shared)?,
        _ => respond(&mut stream, "404 Not Found", "text/plain", b"not found")?,
    }
    Ok(())
}

fn close(ws: &mut WebSocket<Tls>, code: u16, reason: &str) {
    let _ = ws.close(Some(CloseFrame { code: CloseCode::from(code), reason: reason.into() }));
    let _ = ws.flush();
}

fn websocket(mut stream: Tls, req: &Request, shared: &Shared) -> anyhow::Result<()> {
    let Some(key) = req.header("Sec-WebSocket-Key") else {
        return Ok(respond(&mut stream, "400 Bad Request", "text/plain", b"websocket only")?);
    };
    let accept = tungstenite::handshake::derive_accept_key(key.as_bytes());
    let head = format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n");
    stream.write_all(head.as_bytes())?;
    stream.flush()?;
    stream.sock.set_read_timeout(None)?;
    stream.sock.set_nonblocking(true)?;
    let mut ws = WebSocket::from_raw_socket(stream, tungstenite::protocol::Role::Server, None);
    if !req.param("t").is_some_and(|t| same_token(t, &shared.token)) {
        close(&mut ws, CLOSE_BAD_TOKEN, "bad token");
        return Ok(());
    }
    let id = shared.next_id.fetch_add(1, Ordering::Relaxed);
    let (tx, rx) = sync_channel(CLIENT_QUEUE);
    if let Some(config) = shared.config.lock().ok().and_then(|c| c.clone()) {
        let _ = tx.try_send(Message::text(config));
    }
    if let Ok(mut client) = shared.client.lock() {
        if let Some(old) = client.take() {
            let _ = old.tx.try_send(Message::Close(Some(CloseFrame { code: CloseCode::from(CLOSE_REPLACED), reason: "replaced".into() })));
        }
        *client = Some(Client { id, tx, resync: true });
    }
    shared.keyframe_wanted.store(true, Ordering::Relaxed);
    let result = pump(&mut ws, &rx, shared);
    if let Ok(mut client) = shared.client.lock()
        && client.as_ref().is_some_and(|c| c.id == id)
    {
        *client = None;
    }
    result
}

/// Moves video to the device and input from it until either side closes
/// or the device stops answering.
fn pump(ws: &mut WebSocket<Tls>, rx: &Receiver<Message>, shared: &Shared) -> anyhow::Result<()> {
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
                let closing = matches!(msg, Message::Close(_));
                write_blocking(ws, msg)?;
                while let Ok(more) = rx.try_recv() {
                    write_blocking(ws, more)?;
                }
                if closing {
                    return Ok(());
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
        }
        loop {
            match ws.read() {
                Ok(msg) => {
                    heard = Instant::now();
                    match msg {
                        Message::Text(text) => {
                            if let Some(event) = parse_input(&text) {
                                // A desktop that falls behind loses touches rather than memory.
                                let _ = shared.input.try_send(event);
                            } else if text.as_str() == "keyframe" {
                                shared.keyframe_wanted.store(true, Ordering::Relaxed);
                            } else if let Some(client_ms) = text.strip_prefix("t ").and_then(|t| t.parse::<f64>().ok()) {
                                let reply = format!(r#"{{"type":"time","client":{client_ms},"server_us":{}}}"#, yuxta_core::now_us());
                                write_blocking(ws, Message::text(reply))?;
                            } else if let Some(report) = parse_latency(&text) {
                                *shared.latency.lock().unwrap_or_else(|e| e.into_inner()) = Some(report);
                            }
                        }
                        Message::Close(_) => return Ok(()),
                        _ => {}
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
fn write_blocking(ws: &mut WebSocket<Tls>, msg: Message) -> anyhow::Result<()> {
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

/// Touch from the device: `m x y` (move to a position, each `0..=1`),
/// `d l|r` and `u l|r` (button down and up), `s dx dy` (scroll in pixels).
pub fn parse_input(text: &str) -> Option<InputEvent> {
    let mut parts = text.split(' ');
    let kind = parts.next()?;
    let mut num = || parts.next().and_then(|v| v.parse::<f64>().ok()).filter(|v| v.is_finite());
    match kind {
        "m" => {
            let (x, y) = (num()?, num()?);
            Some(InputEvent::Move { x: x.clamp(0.0, 1.0), y: y.clamp(0.0, 1.0) })
        }
        "d" | "u" => {
            let button = match text.get(2..)? {
                "l" => yuxta_core::Button::Left,
                "r" => yuxta_core::Button::Right,
                _ => return None,
            };
            Some(InputEvent::Button { button, pressed: kind == "d" })
        }
        "s" => Some(InputEvent::Scroll { dx: num()?.clamp(-MAX_SCROLL, MAX_SCROLL), dy: num()?.clamp(-MAX_SCROLL, MAX_SCROLL) }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
