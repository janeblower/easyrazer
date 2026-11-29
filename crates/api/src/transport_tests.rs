//! Server and client in one process, over uniquely named pipes.

use crate::frame::{self, CLIENT_LIMIT, SERVER_LIMIT};
use crate::pipe::testing::{
    as_level, copy_at, impersonating, logon, lower_process, open_dynamic, standard_copy,
};
use crate::pipe::{self, Event, PIPE_SDDL, Pipe};
use crate::{
    ACCESS_DENIED, Api, BUSY, Client, ClientMsg, Handler, Helper, INTERNAL, Level, Notice, Notices,
    Options, PROTO, Peer, Role, Server, ServerMsg, TrayCmd, Trust, UNAVAILABLE,
};
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(10);

#[derive(Default, Clone, Copy)]
enum Mode {
    #[default]
    Plain,
    /// Every ping waits for the gate.
    Gated,
    /// The first ping waits for the gate; replies say which call they answer.
    FirstWaits,
    /// The first 20 pings panic.
    Panics,
}

#[derive(Default)]
struct Test {
    mode: Mode,
    open: Mutex<bool>,
    opened: Condvar,
    count: AtomicU32,
    /// What the helper messages and the ends of connections gave this handler.
    helped: Mutex<Vec<(Peer, Helper)>>,
    gone: Mutex<Vec<Peer>>,
}

impl Test {
    fn new(mode: Mode) -> Arc<Self> {
        Arc::new(Self {
            mode,
            ..Self::default()
        })
    }

    fn wait(&self) {
        let mut open = self.open.lock().unwrap();
        while !*open {
            open = self.opened.wait(open).unwrap();
        }
    }

    fn open(&self) {
        *self.open.lock().unwrap() = true;
        self.opened.notify_all();
    }
}

impl Handler for Test {
    fn ping(&self, _: &Peer) -> Result<String, String> {
        let n = self.count.fetch_add(1, Ordering::SeqCst) + 1;
        match self.mode {
            Mode::Plain => {}
            Mode::Gated => self.wait(),
            Mode::FirstWaits => {
                if n == 1 {
                    self.wait();
                }
                return Ok(format!("pong{n}"));
            }
            Mode::Panics if n <= 20 => panic!("handler failure {n}"),
            Mode::Panics => {}
        }
        Ok("pong".into())
    }

    fn echo_high(&self, _: &Peer, text: String) -> Result<String, String> {
        Ok(text)
    }

    fn helper(&self, peer: &Peer, msg: Helper) {
        self.helped.lock().unwrap().push((peer.clone(), msg));
    }

    fn gone(&self, peer: &Peer) {
        self.gone.lock().unwrap().push(peer.clone());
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
    Server::start(name, "test", Test::new(Mode::Plain)).unwrap()
}

fn next(notices: &Notices) -> Notice {
    notices.recv_timeout(WAIT).expect("no notice")
}

fn elevated() -> bool {
    pipe::process(std::process::id()).unwrap().token.rid >= 0x3000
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
    if elevated() {
        // A High process impersonating Medium does not match its own token and is refused.
        return;
    }
    let (client, _) = as_level(0x2000, || Client::connect(options(&name))).unwrap();
    assert_eq!(client.level(), Some(Level::Medium));
    assert_eq!(client.ping().unwrap(), "pong");
    assert_eq!(client.echo_high("x".into()).unwrap_err(), ACCESS_DENIED);
    assert_eq!(client.set_language("ru".into()).unwrap_err(), ACCESS_DENIED);
    assert_eq!(
        client.set_driver_mode("k".into(), true).unwrap_err(),
        ACCESS_DENIED
    );
    assert_eq!(client.devices().unwrap_err(), ACCESS_DENIED);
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

/// The attack on grading by the impersonation token alone: open the pipe as itself with
/// dynamic tracking, then write `Hello` while impersonating another token, which the
/// server then reads. Run by hand against the service (`POC_PIPE`), impersonating another
/// account (`POC_USER`, `POC_PASS`) after lowering the process to `POC_RID`; `POC_PLAIN`
/// writes without impersonating. Not run in-process: the only token a standard user can
/// impersonate and still write with is one no higher than its process, and lower ones
/// fail grading anyway; a thread impersonating a higher one gets error 1346 on write.
#[test]
#[ignore = "needs a second account; run in the Sandbox"]
fn poc_child() {
    let Ok(name) = std::env::var("POC_PIPE") else {
        return;
    };
    let mut raw = Raw(Arc::new(open_dynamic(&name)));
    let token = match std::env::var("POC_USER") {
        Ok(user) => logon(&user, &std::env::var("POC_PASS").unwrap_or_default()),
        Err(_) => copy_at(None),
    };
    if let Ok(rid) = std::env::var("POC_RID") {
        lower_process(rid.parse().unwrap());
    }
    let msg = ClientMsg::Hello {
        proto: PROTO,
        role: Role::Window,
        version: "poc".into(),
    };
    let written = if std::env::var("POC_PLAIN").is_ok() {
        frame::write(&mut raw, &msg, CLIENT_LIMIT)
    } else {
        impersonating(&token, || frame::write(&mut raw, &msg, CLIENT_LIMIT))
    };
    if let Err(e) = written {
        return println!("POC: write failed {e}");
    }
    match frame::read::<_, ServerMsg>(&mut raw, SERVER_LIMIT) {
        Ok(ServerMsg::Welcome { level, .. }) => println!("POC: connected {level:?}"),
        Ok(other) => println!("POC: unexpected {other:?}"),
        Err(e) => println!("POC: refused {e}"),
    }
}

/// Run by hand in the Sandbox with `POC_PIPE` set to the service's pipe: a standard
/// user's token at Medium must not add an instance to it. In-process the test user owns
/// the pipe, so there is nothing to check.
#[test]
#[ignore = "run in the Sandbox against the service"]
fn instance_child() {
    let Ok(name) = std::env::var("POC_PIPE") else {
        return;
    };
    let stop = Arc::new(Event::new().unwrap());
    match impersonating(&standard_copy(0x2000), || {
        Pipe::create(&name, PIPE_SDDL, false, stop)
    }) {
        Ok(_) => println!("POC: instance created"),
        Err(e) => println!("POC: instance refused {e}"),
    }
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
fn a_claimed_name_is_held_until_served() {
    let name = name();
    let claimed = Server::claim(&name).unwrap();
    assert!(Server::start(&name, "test", Test::new(Mode::Plain)).is_err());
    let _server = claimed.serve("test", Test::new(Mode::Plain)).unwrap();
    let (client, _) = Client::connect(options(&name)).unwrap();
    assert_eq!(client.ping().unwrap(), "pong");
}

#[test]
fn second_server_on_the_same_name_fails() {
    let name = name();
    let _server = start(&name);
    assert!(Server::start(&name, "test", Test::new(Mode::Plain)).is_err());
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
        match Server::start(&name, "test", Test::new(Mode::Plain)) {
            Ok(server) => break server,
            Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            Err(e) => panic!("{e}"),
        }
    };
    assert!(matches!(next(&notices), Notice::Reconnected { .. }));
    assert_eq!(client.ping().unwrap(), "pong");
}

#[test]
fn stopping_waits_for_calls_and_drops_clients() {
    let name = name();
    let handler = Test::new(Mode::Gated);
    let server = Server::start(&name, "test", handler.clone()).unwrap();
    let (client, notices) = Client::connect(options(&name)).unwrap();
    let (_idle, idle_notices) = Client::connect(options(&name)).unwrap();
    let client = Arc::new(client);
    let call = {
        let client = client.clone();
        thread::spawn(move || client.ping())
    };
    thread::sleep(Duration::from_millis(100));
    let opener = {
        let handler = handler.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(500));
            handler.open();
        })
    };
    let started = Instant::now();
    drop(server);
    let took = started.elapsed();
    assert!(took >= Duration::from_millis(400), "{took:?}");
    assert!(took < Duration::from_secs(3), "{took:?}");
    assert_eq!(call.join().unwrap().unwrap_err(), UNAVAILABLE);
    assert_eq!(next(&notices), Notice::Disconnected);
    assert_eq!(next(&idle_notices), Notice::Disconnected);
    opener.join().unwrap();
}

#[test]
fn replies_reach_their_calls_out_of_order() {
    let name = name();
    let handler = Test::new(Mode::FirstWaits);
    let _server = Server::start(&name, "test", handler.clone()).unwrap();
    let (client, _) = Client::connect(options(&name)).unwrap();
    let client = Arc::new(client);
    let first = {
        let client = client.clone();
        thread::spawn(move || client.ping())
    };
    thread::sleep(Duration::from_millis(100));
    assert_eq!(client.ping().unwrap(), "pong2");
    assert!(!first.is_finished());
    handler.open();
    assert_eq!(first.join().unwrap().unwrap(), "pong1");
}

#[test]
fn calls_over_the_limit_are_busy() {
    let name = name();
    let handler = Test::new(Mode::Gated);
    let _server = Server::start(&name, "test", handler.clone()).unwrap();
    let (client, _) = Client::connect(options(&name)).unwrap();
    let client = Arc::new(client);
    let calls: Vec<_> = (0..16)
        .map(|_| {
            let client = client.clone();
            thread::spawn(move || client.ping())
        })
        .collect();
    let deadline = Instant::now() + WAIT;
    while handler.count.load(Ordering::SeqCst) < 16 {
        assert!(Instant::now() < deadline, "calls never reached the handler");
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(client.ping().unwrap_err(), BUSY);
    handler.open();
    for call in calls {
        assert_eq!(call.join().unwrap().unwrap(), "pong");
    }
    assert_eq!(client.ping().unwrap(), "pong");
}

#[test]
fn panicking_handler_answers_with_an_error() {
    let name = name();
    let _server = Server::start(&name, "test", Test::new(Mode::Panics)).unwrap();
    let (client, _) = Client::connect(options(&name)).unwrap();
    for _ in 0..20 {
        assert_eq!(client.ping().unwrap_err(), INTERNAL);
    }
    // More panics than the call limit: their slots came back.
    assert_eq!(client.ping().unwrap(), "pong");
}

#[test]
fn events_reach_the_chosen_clients() {
    let name = name();
    let server = start(&name);
    if elevated() {
        return;
    }
    let (client, notices) = Client::connect(options(&name)).unwrap();
    let (_medium, medium_notices) = as_level(0x2000, || Client::connect(options(&name))).unwrap();
    server.broadcast(crate::Event::Activate, |peer, _| {
        peer.level == Level::Medium
    });
    assert_eq!(next(&medium_notices), Notice::Event(crate::Event::Activate));
    if client.level() == Some(Level::High) {
        assert_eq!(notices.recv_timeout(Duration::from_millis(200)), None);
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
        self.0.write(buf, 10_000)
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
fn slow_hello_is_cut_off() {
    let name = name();
    let _server = start(&name);
    let mut raw = raw(&name);
    let started = Instant::now();
    raw.write_all(b"\x40\0").unwrap();
    assert!(closed(&mut raw));
    let took = started.elapsed();
    assert!(took >= Duration::from_secs(4), "{took:?}");
    assert!(took < Duration::from_secs(8), "{took:?}");
}

#[test]
fn connections_waiting_for_hello_are_limited() {
    let name = name();
    let _server = start(&name);
    let _waiting: Vec<Raw> = (0..4).map(|_| raw(&name)).collect();
    thread::sleep(Duration::from_millis(200));
    let mut fifth = raw(&name);
    assert!(closed(&mut fifth));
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

fn until<T>(what: &str, mut look: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(found) = look() {
            return found;
        }
        assert!(Instant::now() < deadline, "no {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn helper_messages_reach_the_handler_with_the_senders_level() {
    let name = name();
    let handler = Test::new(Mode::Plain);
    let _server = Server::start(&name, "test", handler.clone()).unwrap();
    if elevated() {
        return;
    }
    let (medium, _) = as_level(0x2000, || Client::connect(options(&name))).unwrap();
    medium.helper(Helper::Desktop {
        secure: false,
        elevated: true,
        steady_ms: 7,
    });
    medium.helper(Helper::Wheel {
        unit: 3,
        notches: -2,
    });
    let seen = until("helper messages", || {
        let seen = handler.helped.lock().unwrap().clone();
        (seen.len() == 2).then_some(seen)
    });
    assert_eq!(seen[0].0.level, Level::Medium);
    assert_eq!(
        seen[0].1,
        Helper::Desktop {
            secure: false,
            elevated: true,
            steady_ms: 7
        }
    );
    assert_eq!(
        seen[1].1,
        Helper::Wheel {
            unit: 3,
            notches: -2
        }
    );
}

/// The helper's messages can say what the wheel did and what the focus is; there is no way to
/// say which key to press.
#[test]
fn a_helper_cannot_ask_for_a_key() {
    let name = name();
    let handler = Test::new(Mode::Plain);
    let _server = Server::start(&name, "test", handler.clone()).unwrap();
    let keys = [
        r#"{"Helper":{"Keys":[{"Key":{"key":30,"down":true}}]}}"#,
        r#"{"Helper":{"Key":{"key":30,"down":true}}}"#,
        r#"{"Helper":{"Media":"volume_up"}}"#,
    ];
    for json in keys {
        let mut raw = raw(&name);
        assert!(matches!(hello(&mut raw, PROTO), ServerMsg::Welcome { .. }));
        let mut bytes = (json.len() as u32).to_le_bytes().to_vec();
        bytes.extend_from_slice(json.as_bytes());
        raw.write_all(&bytes).unwrap();
        // The frame is garbage to the server: it ends the connection and tells the handler nothing.
        let cut = closed(&mut raw);
        assert!(handler.helped.lock().unwrap().is_empty(), "{json}");
        assert!(cut, "{json}");
    }
}

#[test]
fn commands_reach_the_chosen_connection_and_the_end_of_a_connection_is_told() {
    let name = name();
    let handler = Test::new(Mode::Plain);
    let server = Server::start(&name, "test", handler.clone()).unwrap();
    if elevated() {
        return;
    }
    let (_window, window_notices) = Client::connect(options(&name)).unwrap();
    let tray = Options {
        role: Role::Tray,
        ..options(&name)
    };
    let (medium, medium_notices) = as_level(0x2000, || Client::connect(tray)).unwrap();
    let told = server.tell(|peer| (peer.role == Role::Tray).then_some(TrayCmd::Lock));
    assert_eq!(told, 1);
    assert_eq!(next(&medium_notices), Notice::Tray(TrayCmd::Lock));
    assert_eq!(
        window_notices.recv_timeout(Duration::from_millis(200)),
        None
    );
    drop(medium);
    let gone = until("the end of the connection", || {
        let gone = handler.gone.lock().unwrap().clone();
        (!gone.is_empty()).then_some(gone)
    });
    assert_eq!(gone[0].level, Level::Medium);
}
