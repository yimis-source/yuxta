//! `yuxta gui`: a control page in the browser, for people who would rather
//! not use a terminal. Start and stop use the CLI. The private session
//! bridge carries the local preview, device status and mode changes.
//!
//! It listens on 127.0.0.1 only. Any web page could send requests there, so
//! every call needs a random token from the address that was opened, and
//! the Host header must be the loopback address itself (no DNS rebinding).
//! The token never goes on a command line, where other users could read it.
//! It stops on its own a minute after the page was last open.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use yuxta_core::Config;
use yuxta_transport::cert::write_private;
use yuxta_transport::same_token;

use crate::session::Session;

const PAGE: &str = include_str!("gui.html");
/// How long after the last request the control page stops.
const IDLE: Duration = Duration::from_secs(60);

/// What a request asks for.
#[derive(Debug, PartialEq, Eq)]
struct Request {
    method: String,
    path: String,
    token: String,
    host: String,
    session: String,
    mirror: bool,
}

/// The request line and the headers yuxta reads; the body is never needed.
fn parse_request(head: &str) -> Option<Request> {
    let mut lines = head.lines();
    let mut first = lines.next()?.split_whitespace();
    let method = first.next()?.to_string();
    let target = first.next()?;
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let token = query.split('&').find_map(|kv| kv.strip_prefix("t=")).unwrap_or_default().to_string();
    let host = lines.find_map(|l| l.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case("host")).map(|(_, v)| v.trim().to_string()))?;
    let session = query.split('&').find_map(|kv| kv.strip_prefix("session=")).unwrap_or_default().to_owned();
    let mirror = query.split('&').any(|kv| kv == "mode=mirror");
    Some(Request { method, path: path.to_string(), token, host, session, mirror })
}

struct Gui {
    token: String,
    port: u16,
    up: Option<Child>,
}

fn session_token(s: &Session) -> anyhow::Result<&str> {
    s.url.split_once("?t=").map(|(_, t)| t).filter(|t| !t.is_empty()).context("session is starting")
}

impl Gui {
    fn status(&mut self) -> serde_json::Value {
        // Reap a `yuxta up` that ended, so it leaves no zombie.
        if self.up.as_mut().is_some_and(|c| c.try_wait().ok().flatten().is_some()) {
            self.up = None;
        }
        let desktop = crate::desktop::detect().map_or("none found", |d| d.name());
        match Session::current().ok().flatten() {
            Some(s) => {
                let devices = session_token(&s).and_then(|token| crate::control::request(token, "/devices"));
                serde_json::json!({
                    "control_error": devices.as_ref().err().map(|e| format!("{e:#}")),
                    "devices": devices.unwrap_or_else(|_|serde_json::json!([])),
                    "running": true,
                    "starting": s.url.is_empty(),
                    "monitor": s.monitor,
                    "url": s.url,
                    "qr": if s.url.is_empty() { String::new() } else { qr_svg(&s.url) },
                    "device": s.device != "none",
                    "mode":s.mode,
                    "video":s.video,
                    "stats": s.stats,
                    "desktop": desktop,
                })
            }
            None => serde_json::json!({ "running": false, "desktop": desktop }),
        }
    }

    /// Starts `yuxta up` in the background, unless it runs already.
    fn start(&mut self, mirror: bool) -> anyhow::Result<()> {
        if Session::current()?.is_none() {
            self.up = Some(crate::session::spawn_up(&[if mirror { "mirror" } else { "up" }.into(), "--foreground".into()])?);
        }
        Ok(())
    }

    fn handle(&mut self, stream: &mut TcpStream) -> anyhow::Result<()> {
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        // `take` bounds the head, so a line that never ends cannot grow memory.
        let mut reader = BufReader::new(stream.try_clone()?.take(16 * 1024));
        let mut head = String::new();
        while reader.read_line(&mut head)? > 2 {}
        let Some(req) = parse_request(&head) else { return respond(stream, "400 Bad Request", "text/plain", "bad request") };
        let hosts = [format!("127.0.0.1:{}", self.port), format!("localhost:{}", self.port)];
        if !hosts.contains(&req.host) || !same_token(&req.token, &self.token) {
            return respond(stream, "403 Forbidden", "text/plain", "open the address `yuxta gui` printed");
        }
        let new_api = matches!(req.path.as_str(), "/decoder.js" | "/preview/1" | "/preview/2")
            || req.path.starts_with("/api/mode/")
            || req.path.starts_with("/api/route/");
        if new_api && !Session::current()?.as_ref().and_then(|s| session_token(s).ok()).is_some_and(|t| same_token(t, &req.session)) {
            return respond(stream, "403 Forbidden", "text/plain", "session changed, refresh the page");
        }
        let reply = |result: anyhow::Result<()>| match result {
            Ok(()) => serde_json::json!({ "ok": true }),
            Err(e) => serde_json::json!({ "ok": false, "error": format!("{e:#}") }),
        };
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/decoder.js") => respond(stream, "200 OK", "text/javascript; charset=utf-8", yuxta_transport::DECODER_JS),
            ("GET", path @ ("/preview/1" | "/preview/2")) => crate::control::preview(stream, &req.session, path, &head),
            ("POST", path) if new_api => {
                let body = crate::control::request(&req.session, path).unwrap_or_else(|e| reply(Err(e)));
                respond(stream, "200 OK", "application/json", &body.to_string())
            }
            ("GET", "/") => respond(stream, "200 OK", "text/html; charset=utf-8", PAGE),
            ("GET", "/api/status") => respond(stream, "200 OK", "application/json", &self.status().to_string()),
            ("POST", "/api/start") => {
                let body = reply(self.start(req.mirror));
                respond(stream, "200 OK", "application/json", &body.to_string())
            }
            ("POST", path) if path.starts_with("/api/quality/") => {
                let body = reply((|| {
                    let mut fields = path.trim_start_matches("/api/quality/").split('/');
                    let mut number = || -> anyhow::Result<u32> { Ok(fields.next().context("missing quality setting")?.parse()?) };
                    crate::session::quality(yuxta_core::protocol::Quality { bitrate_kbps: number()?, scale_percent: number()?, fps: number()? })
                })());
                respond(stream, "200 OK", "application/json", &body.to_string())
            }
            ("POST", "/api/stop") => {
                let body = reply(Config::load().and_then(|c| crate::session::down(&c)));
                respond(stream, "200 OK", "application/json", &body.to_string())
            }
            ("POST", "/api/doctor") => {
                let out = Command::new(std::env::current_exe()?).arg("doctor").output().context("running yuxta doctor")?;
                let body = serde_json::json!({ "ok": out.status.success(), "report": String::from_utf8_lossy(&out.stdout) });
                respond(stream, "200 OK", "application/json", &body.to_string())
            }
            _ => respond(stream, "404 Not Found", "text/plain", "not found"),
        }
    }
}

fn respond(stream: &mut TcpStream, status: &str, kind: &str, body: &str) -> anyhow::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Frame-Options: DENY\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    Ok(())
}

fn qr_svg(text: &str) -> String {
    qrcode::QrCode::new(text).map(|c| c.render::<qrcode::render::svg::Color<'_>>().min_dimensions(240, 240).quiet_zone(true).build()).unwrap_or_default()
}

/// `yuxta gui` until the page has been closed for a minute.
pub fn run() -> anyhow::Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).context("opening the control page")?;
    let port = listener.local_addr()?.port();
    let mut gui = Gui { token: yuxta_transport::new_token()?, port, up: None };
    let url = format!("http://127.0.0.1:{port}/?t={}", gui.token);
    println!("Yuxta's control page: {url}");
    // Other users can read a command line, so the browser gets a private file that forwards to the address.
    let opener = crate::session::log_path()?.with_file_name("gui.html");
    std::fs::create_dir_all(opener.parent().context("bad path")?)?;
    let _ = std::fs::remove_file(&opener);
    write_private(&opener, format!("<!DOCTYPE html><meta charset=utf-8><title>Yuxta</title><script>location.replace({:?})</script>", url).as_bytes())?;
    if Command::new("xdg-open").arg(&opener).stdout(Stdio::null()).stderr(Stdio::null()).spawn().is_err() {
        println!("Open it in your browser.");
    }
    listener.set_nonblocking(true)?;
    let mut last = Instant::now();
    while last.elapsed() < IDLE {
        match listener.accept() {
            Ok((mut stream, _)) => {
                stream.set_nonblocking(false)?;
                last = Instant::now();
                // A closed tab cuts its last request short: nothing to report.
                if let Err(e) = gui.handle(&mut stream)
                    && !e
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|e| matches!(e.kind(), std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset))
                {
                    eprintln!("yuxta: control page: {e:#}");
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => return Err(e.into()),
        }
    }
    let _ = std::fs::remove_file(&opener);
    println!("The control page was closed; yuxta keeps running if it was started (stop it with `yuxta down`).");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_are_read() {
        let r = parse_request("POST /api/start?t=abc HTTP/1.1\r\nHost: 127.0.0.1:5000\r\nOrigin: x\r\n\r\n").unwrap();
        assert_eq!(
            r,
            Request {
                method: "POST".into(),
                path: "/api/start".into(),
                token: "abc".into(),
                host: "127.0.0.1:5000".into(),
                session: String::new(),
                mirror: false
            }
        );
        assert_eq!(parse_request("GET / HTTP/1.1\r\n\r\n"), None, "no Host, no answer");
        assert_eq!(parse_request("GET /?x=1&t=zz HTTP/1.1\r\nhost: localhost:1\r\n").unwrap().token, "zz");
    }

    #[test]
    fn opener_is_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let path = std::env::temp_dir().join(format!("yuxta-gui-test-{}", std::process::id())).join("gui.html");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        write_private(&path, b"y").unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "y");
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
}
