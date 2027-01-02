//! Real loopback TLS and WebSocket connections, no compositor required.
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::mpsc::Receiver;
use std::time::Duration;

use rustls::{ClientConfig, ClientConnection, RootCertStore, ServerConfig, StreamOwned};
use tungstenite::{Message, WebSocket};
use yuxta_core::protocol::{DeviceEvent, DeviceInput, Frame, PCM_BYTES, Quality};
use yuxta_core::{InputEvent, MediaSink, Packet, Transport};
use yuxta_transport::{CLOSE_FULL, CLOSE_REPLACED, Server};

const WAIT: Duration = Duration::from_secs(5);

type Socket = WebSocket<StreamOwned<ClientConnection, TcpStream>>;

struct Session {
    server: Server,
    input: Receiver<DeviceInput>,
    devices: Receiver<DeviceEvent>,
    tls: Arc<ClientConfig>,
}

impl Session {
    fn new(limit: usize) -> Self {
        let credentials = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(credentials.cert.der().clone()).unwrap();
        let key = rustls::pki_types::PrivatePkcs8KeyDer::from(credentials.signing_key.serialize_der());
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let server_tls = ServerConfig::builder_with_provider(Arc::clone(&provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![credentials.cert.der().clone()], key.into())
            .unwrap();
        let tls =
            ClientConfig::builder_with_provider(provider).with_safe_default_protocol_versions().unwrap().with_root_certificates(roots).with_no_client_auth();
        let (server, input, devices) = Server::start("127.0.0.1:0".parse().unwrap(), "abc".to_owned(), Arc::new(server_tls), (800, 600), limit).unwrap();
        Self { server, input, devices, tls: Arc::new(tls) }
    }

    fn connect(&self, name: Option<&str>) -> Socket {
        let tcp = TcpStream::connect(self.server.addr).unwrap();
        tcp.set_read_timeout(Some(WAIT)).unwrap();
        tcp.set_write_timeout(Some(WAIT)).unwrap();
        let conn = ClientConnection::new(Arc::clone(&self.tls), "localhost".try_into().unwrap()).unwrap();
        let url = if name.is_some() { "wss://localhost/ws?t=abc&v=1" } else { "wss://localhost/ws?t=abc" };
        let (mut ws, _) = tungstenite::client(url, StreamOwned::new(conn, tcp)).unwrap();
        if let Some(name) = name {
            send(&mut ws, &format!("hello 1 {name}"));
        }
        ws
    }

    fn next(&self) -> DeviceEvent {
        self.devices.recv_timeout(WAIT).unwrap()
    }
}

fn send(ws: &mut Socket, text: &str) {
    ws.send(Message::binary(Frame::Control(text).encode())).unwrap();
}

fn read(ws: &mut Socket) -> Message {
    loop {
        let msg = ws.read().unwrap();
        if !matches!(msg, Message::Ping(_)) {
            return msg;
        }
    }
}

fn closed(ws: &mut Socket, code: u16) {
    let Message::Close(Some(reason)) = read(ws) else { panic!("expected close") };
    assert_eq!(u16::from(reason.code), code);
}

#[test]
fn v1_fanout_input_identity_reconfiguration_and_disconnect() {
    let session = Session::new(2);
    let mut a = session.connect(Some("Phone"));
    assert_eq!(session.next(), DeviceEvent::Connected { id: 1, name: "Phone".into() });
    let mut b = session.connect(Some("Tablet"));
    assert_eq!(session.next(), DeviceEvent::Connected { id: 2, name: "Tablet".into() });
    closed(&mut session.connect(Some("Third")), CLOSE_FULL);
    let server = &session.server;
    assert!(server.has_client() && server.take_keyframe_request());
    let packet = Packet { data: vec![0, 0, 1, 0x67, 0x4d, 0x40, 0x33], keyframe: true, refine: false, presented_us: 42 };
    server.send_video(&packet);
    server.send_audio(55, &[1; PCM_BYTES]);
    for (id, ws) in [(1, &mut a), (2, &mut b)] {
        let config = read(ws).into_data();
        assert_eq!(Frame::decode(&config), Some(Frame::Control(r#"{"type":"config","codec":"avc1.4d4033","width":800,"height":600}"#)));
        assert_eq!(Frame::decode(&read(ws).into_data()), Some(Frame::Video { keyframe: true, refine: false, presented_us: 42, data: &packet.data }));
        assert_eq!(Frame::decode(&read(ws).into_data()), Some(Frame::Audio { presented_us: 55, pcm: &[1; PCM_BYTES] }));
        send(ws, "m 0.5 0.9");
        assert_eq!(session.input.recv_timeout(WAIT).unwrap(), (id, Some(InputEvent::Move { x: 0.5, y: 0.9 })));
    }
    a.close(None).unwrap();
    assert_eq!(session.next(), DeviceEvent::Disconnected { id: 1, name: "Phone".into() });
    assert_eq!(session.input.recv_timeout(WAIT).unwrap(), (1, None));
    assert!(server.has_client());
    send(&mut b, "q 5000 50 30");
    send(&mut b, "l 21 30 4 290 12");
    send(&mut b, "t 100");
    let response = read(&mut b).into_data();
    assert!(matches!(Frame::decode(&response),Some(Frame::Control(t)) if t.contains(r#""client":100"#)));
    assert_eq!(server.take_quality(), Some(Quality { bitrate_kbps: 5000, scale_percent: 50, fps: 30 }));
    assert!(server.take_latency().unwrap().contains("device 2 latency p50 21.0"));
    server.set_size(400, 300);
    assert!(server.take_keyframe_request());
    server.send_video(&packet);
    let config = read(&mut b).into_data();
    assert!(matches!(Frame::decode(&config),Some(Frame::Control(t)) if t.contains(r#""width":400,"height":300"#)));
    assert!(matches!(Frame::decode(&read(&mut b).into_data()), Some(Frame::Video { keyframe: true, .. })));
}

#[test]
fn default_takes_over_from_legacy_viewer_and_releases_input_once() {
    let session = Session::new(1);
    let mut legacy = session.connect(None);
    assert_eq!(session.next(), DeviceEvent::Connected { id: 1, name: "Browser".into() });
    legacy.send(Message::text("m 0 1")).unwrap();
    assert_eq!(session.input.recv_timeout(WAIT).unwrap(), (1, Some(InputEvent::Move { x: 0.0, y: 1.0 })));
    let mut new = session.connect(Some("New"));
    assert_eq!(session.next(), DeviceEvent::Disconnected { id: 1, name: "Browser".into() });
    assert_eq!(session.next(), DeviceEvent::Connected { id: 2, name: "New".into() });
    assert_eq!(session.input.recv_timeout(WAIT).unwrap(), (1, None));
    closed(&mut legacy, CLOSE_REPLACED);
    new.close(None).unwrap();
    assert_eq!(session.next(), DeviceEvent::Disconnected { id: 2, name: "New".into() });
    assert_eq!(session.input.recv_timeout(WAIT).unwrap(), (2, None));
    assert!(!session.server.has_client());
}

#[test]
fn shutdown_releases_active_input_and_closes_channels() {
    let session = Session::new(1);
    let mut phone = session.connect(Some("Phone"));
    assert_eq!(session.next(), DeviceEvent::Connected { id: 1, name: "Phone".into() });
    send(&mut phone, "k 42 1");
    assert_eq!(session.input.recv_timeout(WAIT).unwrap(), (1, Some(InputEvent::Key { code: 42, pressed: true })));
    session.server.shutdown();
    assert_eq!(session.next(), DeviceEvent::Disconnected { id: 1, name: "Phone".into() });
    assert_eq!(session.input.recv_timeout(WAIT).unwrap(), (1, None));
    assert_eq!(session.input.recv_timeout(WAIT), Err(std::sync::mpsc::RecvTimeoutError::Disconnected));
    session.server.shutdown();
    assert_eq!(session.devices.recv_timeout(WAIT), Err(std::sync::mpsc::RecvTimeoutError::Disconnected));
}

#[test]
fn extend_two_keeps_both_default_viewers_live_on_separate_outputs() {
    let session = Session::new(1);
    let server = &session.server;
    server.set_dual(true);
    let mut first = session.connect(Some("First"));
    assert_eq!(session.next(), DeviceEvent::Connected { id: 1, name: "First".into() });
    let mut second = session.connect(Some("Second"));
    assert_eq!(session.next(), DeviceEvent::Connected { id: 2, name: "Second".into() });
    assert_eq!(server.route_of(1), Some(1));
    assert_eq!(server.route_of(2), Some(2));
    assert!(server.output(1).has_client() && server.output(2).has_client());
    closed(&mut session.connect(Some("Third")), CLOSE_FULL);

    server.output(2).set_size(640, 480);
    let first_packet = Packet { data: vec![0, 0, 1, 0x67, 0x4d, 0x40, 0x33], keyframe: true, refine: false, presented_us: 11 };
    let second_packet = Packet { data: first_packet.data.clone(), keyframe: true, refine: false, presented_us: 22 };
    for _ in 0..3 {
        server.output(1).send_video(&first_packet);
        server.output(2).send_video(&second_packet);
    }
    for (socket, width, time) in [(&mut first, 800, 11), (&mut second, 640, 22)] {
        let config = read(socket).into_data();
        assert!(matches!(Frame::decode(&config), Some(Frame::Control(t)) if t.contains(&format!(r#""width":{width}"#))));
        let frame = read(socket).into_data();
        assert!(matches!(Frame::decode(&frame), Some(Frame::Video { presented_us, .. }) if presented_us == time));
    }
    send(&mut first, "m 0.1 0.2");
    send(&mut second, "m 0.8 0.9");
    let inputs = [session.input.recv_timeout(WAIT).unwrap(), session.input.recv_timeout(WAIT).unwrap()];
    assert!(inputs.contains(&(1, Some(InputEvent::Move { x: 0.1, y: 0.2 }))));
    assert!(inputs.contains(&(2, Some(InputEvent::Move { x: 0.8, y: 0.9 }))));

    server.route(1, 2).unwrap();
    server.route(2, 1).unwrap();
    assert_eq!((server.route_of(1), server.route_of(2)), (Some(2), Some(1)));
    first.close(None).unwrap();
    assert_eq!(session.next(), DeviceEvent::Disconnected { id: 1, name: "First".into() });
    let mut reconnect = session.connect(Some("First again"));
    assert_eq!(session.next(), DeviceEvent::Connected { id: 4, name: "First again".into() });
    assert_eq!(server.route_of(4), Some(2));
    reconnect.close(None).unwrap();
    second.close(None).unwrap();
}

#[test]
fn enabling_second_output_assigns_existing_unpinned_viewers_without_moving_manual_routes() {
    let session = Session::new(2);
    let _first = session.connect(Some("First"));
    session.next();
    let _second = session.connect(Some("Second"));
    session.next();
    session.server.set_dual(true);
    assert_eq!((session.server.route_of(1), session.server.route_of(2)), (Some(1), Some(2)));
    session.server.route(2, 1).unwrap();
    session.server.set_dual(false);
    session.server.set_dual(true);
    assert_eq!((session.server.route_of(1), session.server.route_of(2)), (Some(1), Some(1)));
}
