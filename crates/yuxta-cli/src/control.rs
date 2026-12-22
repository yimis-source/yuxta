//! Private bridge from the loopback GUI to the running session. No TLS
//! exception is needed for preview, and LAN viewers cannot use this path.
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::mpsc::{Receiver, sync_channel};
use std::time::Duration;

use anyhow::{Context, ensure};
use serde_json::{Value, json};
use yuxta_transport::{Server, same_token};

fn path() -> anyhow::Result<std::path::PathBuf> {
    Ok(crate::session::log_path()?.with_file_name("control.sock"))
}

pub enum Command {
    Mode(String),
    Route(u64, u8),
}

impl Command {
    fn parse(path: &str) -> anyhow::Result<Self> {
        match path.split('/').collect::<Vec<_>>().as_slice() {
            ["", "api", "mode", mode @ ("mirror" | "extend" | "extend2")] => Ok(Self::Mode((*mode).into())),
            ["", "api", "route", id, n @ ("1" | "2")] => Ok(Self::Route(id.parse()?, n.parse()?)),
            _ => anyhow::bail!("unknown control request"),
        }
    }
}

pub struct Request(pub Command, pub UnixStream);

pub fn reply(mut stream: UnixStream, result: anyhow::Result<()>) {
    let body = match result {
        Ok(()) => json!({"ok": true}),
        Err(e) => json!({"ok": false, "error": format!("{e:#}")}),
    };
    let _ = write!(stream, "{body}");
}

pub struct Bridge(pub Receiver<Request>);

impl Drop for Bridge {
    fn drop(&mut self) {
        if let Ok(path) = path() {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl Bridge {
    pub fn open(server: Server, token: String) -> anyhow::Result<Self> {
        let path = path()?;
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(path)?;
        let (send, receive) = sync_channel(4);
        // The listener lives for the lifetime of the foreground session process.
        std::thread::Builder::new().name("yuxta-control".into()).spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let timeout = Some(Duration::from_secs(3));
                if stream.set_read_timeout(timeout).is_err() || stream.set_write_timeout(timeout).is_err() {
                    continue;
                }
                let mut kind = [0];
                if stream.read_exact(&mut kind).is_err() {
                    continue;
                }
                if kind[0] == b'P' {
                    let server = server.clone();
                    let _ = std::thread::Builder::new().name("yuxta-preview".into()).spawn(move || {
                        let _ = server.preview(stream);
                    });
                    continue;
                }
                let mut line = String::new();
                if BufReader::new((&stream).take(256)).read_line(&mut line).is_err() || !line.ends_with('\n') {
                    continue;
                }
                let Some((secret, path)) = line.trim_end().split_once(' ') else { continue };
                if !same_token(secret, &token) {
                    continue;
                }
                if path == "/devices" {
                    let devices = server
                        .devices()
                        .into_iter()
                        .map(|(id, name, output, input)| {
                            let input = input.map(|(ms, event)| json!({ "ms": ms, "event": event }));
                            json!({ "id": id, "name": name, "output": output, "input": input })
                        })
                        .collect::<Vec<_>>();
                    let _ = serde_json::to_writer(stream, &devices);
                } else {
                    match Command::parse(path) {
                        Ok(command) => {
                            if let Err(e) = send.try_send(Request(command, stream)) {
                                use std::sync::mpsc::TrySendError::*;
                                let (Full(req) | Disconnected(req)) = e;
                                reply(req.1, Err(anyhow::anyhow!("session busy")));
                            }
                        }
                        Err(e) => reply(stream, Err(e)),
                    }
                }
            }
        })?;
        Ok(Self(receive))
    }
}

pub fn request(token: &str, command: &str) -> anyhow::Result<Value> {
    ensure!(command == "/devices" || Command::parse(command).is_ok(), "invalid session command");
    let mut stream = UnixStream::connect(path()?).context("control unavailable, restart the session with this version of yuxta")?;
    stream.set_read_timeout(Some(Duration::from_secs(if command == "/devices" { 2 } else { 30 })))?;
    writeln!(stream, "C{token} {command}")?;
    serde_json::from_reader(BufReader::new(stream)).context("session did not answer, check yuxta status and up.log")
}

pub fn preview(stream: &TcpStream, token: &str, path: &str, head: &str) -> anyhow::Result<()> {
    let mut local = UnixStream::connect(self::path()?)?;
    let key =
        head.lines().filter_map(|l| l.split_once(':')).find(|(k, _)| k.eq_ignore_ascii_case("Sec-WebSocket-Key")).context("missing websocket key")?.1.trim();
    write!(local, "PGET {path}?t={token}&v=1 HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\n\r\n")?;
    stream.set_read_timeout(None)?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let mut client = stream.try_clone()?;
    let mut upstream = local.try_clone()?;
    let mut browser = stream.try_clone()?;
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut client, &mut upstream);
        let _ = upstream.shutdown(Shutdown::Both);
    });
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut local, &mut browser);
        let _ = browser.shutdown(Shutdown::Both);
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn control_paths_are_closed() {
        assert!(matches!(Command::parse("/api/route/7/2"), Ok(Command::Route(7, 2))));
        assert!(matches!(Command::parse("/api/mode/extend2"), Ok(Command::Mode(_))));
        for path in ["/api/route/0/3", "/api/mode/native", "/api/mode/mirror/DP-1", "/api/route/7/2\n"] {
            assert!(Command::parse(path).is_err());
        }
    }
}
