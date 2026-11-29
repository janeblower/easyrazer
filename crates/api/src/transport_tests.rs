//! Server and client in one process, over uniquely named pipes.

use crate::frame::{self, CLIENT_LIMIT, SERVER_LIMIT};
use crate::pipe::Pipe;
use crate::pipe::testing::as_level;
use crate::{
    ACCESS_DENIED, Api, Client, ClientMsg, Handler, Level, Notice, Options, PROTO, Peer, Role,
    Server, ServerMsg, Trust, UNAVAILABLE,
};
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(10);

#[derive(Default)]
struct Test {
    gate: Mutex<Option<Receiver<()>>>,
}

impl Handler for Test {
    fn ping(&self, _: &Peer) -> Result<String, String> {
        let gate = self.gate.lock().unwrap().take();
        if let Some(gate) = gate {
            let _ = gate.recv();
        }
        Ok("pong".into())
    }

    fn echo_high(&self, _: &Peer, text: String) -> Result<String, String> {
        Ok(text)
    }
}

fn name() -> String {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    format!(r"\\.\pipe\EasyRazer-test-{}-{n}", std::process::id())
}

fn options(name: &str) -> Options {
    Options {
        name: name.into(),
        role: Role::Window,
        version: "test".into(),
        trust: Trust::Console,
    }
}

fn start(name: &str) -> Server {
    Server::start(name, "test", Arc::new(Test::default())).unwrap()
}

fn next(notices: &Receiver<Notice>) -> Notice {
    notices.recv_timeout(WAIT).expect("no notice")
}

#[test]
fn ping_crosses_the_pipe() {
    let name = name();
    let _server = start(&name);
    let (client, _) = Client::connect(options(&name)).unwrap();
    assert_eq!(client.ping().unwrap(), "pong");
    assert!(client.level().is_some());
}

#[test]
fn medium_client_is_denied_high_requests() {
    let name = name();
    let _server = start(&name);
    let (client, _) = as_level(0x2000, || Client::connect(options(&name))).unwrap();
    assert_eq!(client.level(), Some(Level::Medium));
    assert_eq!(client.ping().unwrap(), "pong");
    assert_eq!(client.echo_high("x".into()).unwrap_err(), ACCESS_DENIED);
}

#[test]
fn low_client_cannot_open_the_pipe() {
    let name = name();
    let _server = start(&name);
    let err = as_level(0x1000, || Client::connect(options(&name)))
        .err()
        .unwrap();
    assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
}

#[test]
#[ignore = "needs an elevated (High) test process"]
fn high_client_may_make_high_requests() {
    let name = name();
    let _server = start(&name);
    let (client, _) = Client::connect(options(&name)).unwrap();
    assert_eq!(client.level(), Some(Level::High));
    assert_eq!(client.echo_high("x".into()).unwrap(), "x");
}

#[test]
fn server_outside_session_zero_is_rejected() {
    let name = name();
    let _server = start(&name);
    let mut options = options(&name);
    options.trust = Trust::Service;
    let err = Client::connect(options).err().unwrap();
    assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
}

#[test]
fn second_server_on_the_same_name_fails() {
    let name = name();
    let _server = start(&name);
    assert!(Server::start(&name, "test", Arc::new(Test::default())).is_err());
}

#[test]
fn missing_server_times_out_as_not_found() {
    let err = Client::connect(options(&name())).err().unwrap();
    assert_eq!(err.kind(), io::ErrorKind::NotFound);
}

#[test]
fn client_reconnects_after_server_restart() {
    let name = name();
    let server = start(&name);
    let (client, notices) = Client::connect(options(&name)).unwrap();
    client.subscribe(true, false);
    drop(server);
    assert_eq!(next(&notices), Notice::Disconnected);
    assert_eq!(client.ping().unwrap_err(), UNAVAILABLE);
    let deadline = Instant::now() + WAIT;
    let _server = loop {
        match Server::start(&name, "test", Arc::new(Test::default())) {
            Ok(server) => break server,
            Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => panic!("{e}"),
        }
    };
    assert!(matches!(next(&notices), Notice::Reconnected { .. }));
    assert_eq!(client.ping().unwrap(), "pong");
}

#[test]
fn pending_call_fails_when_the_server_goes() {
    let name = name();
    let (release, gate) = channel();
    let handler = Arc::new(Test {
        gate: Mutex::new(Some(gate)),
    });
    let server = Server::start(&name, "test", handler).unwrap();
    let (client, notices) = Client::connect(options(&name)).unwrap();
    let client = Arc::new(client);
    let call = {
        let client = client.clone();
        std::thread::spawn(move || client.ping())
    };
    std::thread::sleep(Duration::from_millis(100));
    drop(server);
    assert_eq!(call.join().unwrap().unwrap_err(), UNAVAILABLE);
    assert_eq!(next(&notices), Notice::Disconnected);
    let _ = release.send(());
}

#[test]
fn events_reach_the_chosen_clients() {
    let name = name();
    let server = start(&name);
    let (client, notices) = Client::connect(options(&name)).unwrap();
    let (_medium, medium_notices) = as_level(0x2000, || Client::connect(options(&name))).unwrap();
    server.broadcast(crate::Event::Activate, |peer, _| {
        peer.level == Level::Medium
    });
    assert_eq!(next(&medium_notices), Notice::Event(crate::Event::Activate));
    if client.level() == Some(Level::High) {
        assert_eq!(
            notices.recv_timeout(Duration::from_millis(200)),
            Err(RecvTimeoutError::Timeout)
        );
    }
}

struct Raw(Arc<Pipe>);

impl Read for Raw {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf, 10_000)
    }
}

impl Write for Raw {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn raw(name: &str) -> Raw {
    Raw(Arc::new(Pipe::open(name, 5000, None).unwrap()))
}

fn hello(raw: &mut Raw, proto: u32) -> ServerMsg {
    let msg = ClientMsg::Hello {
        proto,
        role: Role::Tray,
        version: "raw".into(),
    };
    frame::write(raw, &msg, CLIENT_LIMIT).unwrap();
    frame::read(raw, SERVER_LIMIT).unwrap()
}

fn closed(raw: &mut Raw) -> bool {
    let mut byte = [0];
    matches!(raw.read(&mut byte), Ok(0))
}

#[test]
fn other_protocol_is_incompatible() {
    let name = name();
    let _server = start(&name);
    let mut raw = raw(&name);
    assert_eq!(
        hello(&mut raw, PROTO + 1),
        ServerMsg::Incompatible {
            proto: PROTO,
            version: "test".into()
        }
    );
    assert!(closed(&mut raw));
}

#[test]
fn garbage_and_oversized_frames_drop_the_connection() {
    let name = name();
    let _server = start(&name);
    let mut header = (CLIENT_LIMIT as u32 + 1).to_le_bytes().to_vec();
    header.extend_from_slice(b"{}");
    for bytes in [b"\x07\0\0\0garbage".to_vec(), header] {
        let mut raw = raw(&name);
        assert!(matches!(hello(&mut raw, PROTO), ServerMsg::Welcome { .. }));
        raw.write_all(&bytes).unwrap();
        assert!(closed(&mut raw));
    }
    let mut raw = raw(&name);
    raw.write_all(b"\x05\0\0\0{\"Ca").unwrap();
    drop(raw);
    let (client, _) = Client::connect(options(&name)).unwrap();
    assert_eq!(client.ping().unwrap(), "pong");
}

#[test]
fn first_message_must_be_hello() {
    let name = name();
    let _server = start(&name);
    let mut raw = raw(&name);
    let msg = ClientMsg::Subscribe {
        depth: true,
        hid_log: true,
    };
    frame::write(&mut raw, &msg, CLIENT_LIMIT).unwrap();
    assert!(closed(&mut raw));
}

#[test]
fn connections_per_session_and_role_are_limited() {
    let name = name();
    let _server = start(&name);
    let mut kept: Vec<Raw> = (0..4).map(|_| raw(&name)).collect();
    for raw in &mut kept {
        assert!(matches!(hello(raw, PROTO), ServerMsg::Welcome { .. }));
    }
    let mut fifth = raw(&name);
    let msg = ClientMsg::Hello {
        proto: PROTO,
        role: Role::Tray,
        version: "raw".into(),
    };
    frame::write(&mut fifth, &msg, CLIENT_LIMIT).unwrap();
    assert!(closed(&mut fifth));
}

#[test]
fn dropping_the_client_stops_its_threads() {
    let name = name();
    let _server = start(&name);
    let (client, _) = Client::connect(options(&name)).unwrap();
    let started = Instant::now();
    drop(client);
    assert!(started.elapsed() < Duration::from_secs(2));
}
