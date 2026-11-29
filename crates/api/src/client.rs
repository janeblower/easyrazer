//! The client end: connects to the service, checks it is the service, multiplexes calls
//! over the connection and reconnects when it drops.

use crate::frame::{self, CLIENT_LIMIT, SERVER_LIMIT};
use crate::notices::{self, Receiver};
use crate::pipe::{self, Event, Pipe};
use crate::{
    Api, ClientMsg, Helper, Level, PROTO, Request, Role, SERVICE_NAME, ServerMsg, TIMED_OUT,
    TrayCmd, UNAVAILABLE, lock,
};
use serde::de::DeserializeOwned;
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a call may take before the window stops waiting for it.
const CALL_TIMEOUT: Duration = Duration::from_secs(10);
/// For calls that read or write a whole keyboard or install drivers.
const LONG_CALL_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const FIRST_RETRY: Duration = Duration::from_millis(100);
const LAST_RETRY: Duration = Duration::from_secs(2);

/// Which pipe servers the client accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trust {
    /// Only the running `EasyRazer` service: a session-0 process whose PID the SCM reports.
    Service,
    /// Any server, such as `easyrazer-service --console`. Debug builds and tests only.
    #[cfg(any(debug_assertions, test))]
    Console,
}

#[derive(Debug, Clone)]
pub struct Options {
    pub name: String,
    pub role: Role,
    pub version: String,
    pub trust: Trust,
}

/// What the client hears besides replies; read through `Notices`.
#[derive(Debug, Clone, PartialEq)]
pub enum Notice {
    Event(crate::Event),
    Tray(TrayCmd),
    Disconnected,
    Reconnected {
        level: Level,
    },
    /// The service speaks another protocol; it keeps being retried.
    Incompatible {
        proto: u32,
        version: String,
    },
}

impl Notice {
    /// Stream notices that a newer one replaces, dropped first when the reader falls behind.
    fn is_stale(&self) -> bool {
        match self {
            Notice::Event(event) => event.is_stream(),
            Notice::Tray(_)
            | Notice::Disconnected
            | Notice::Reconnected { .. }
            | Notice::Incompatible { .. } => false,
        }
    }
}

/// The client's notices, in order.
pub type Notices = Receiver<Notice>;

type Pending = HashMap<u64, Sender<Result<serde_json::Value, String>>>;

struct Link {
    pipe: Arc<Pipe>,
    outgoing: Sender<ClientMsg>,
}

#[derive(Default)]
struct State {
    link: Option<Link>,
    pending: Pending,
    subscription: Option<(bool, bool)>,
    level: Option<Level>,
}

struct Shared {
    options: Options,
    stop: Arc<Event>,
    next: AtomicU64,
    state: Mutex<State>,
    notices: notices::Sender<Notice>,
}

pub struct Client {
    shared: Arc<Shared>,
    supervisor: Option<JoinHandle<()>>,
}

enum Failure {
    Io(io::Error),
    Incompatible { proto: u32, version: String },
}

impl From<io::Error> for Failure {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl Client {
    /// Connects within 5 s; after that the connection is kept up in the background.
    pub fn connect(options: Options) -> io::Result<(Self, Notices)> {
        let (notices, receiver) = notices::channel(Notice::is_stale);
        let stop = Arc::new(Event::new()?);
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        let mut delay = FIRST_RETRY;
        let (pipe, reader, level) = loop {
            match establish(&options, &stop) {
                Ok(link) => break link,
                Err(Failure::Incompatible { proto, version }) => {
                    let message = format!("service speaks protocol {proto} ({version})");
                    return Err(io::Error::new(io::ErrorKind::Unsupported, message));
                }
                Err(Failure::Io(e)) if e.kind() == io::ErrorKind::NotFound => {
                    if Instant::now() + delay > deadline {
                        return Err(e);
                    }
                    thread::sleep(delay);
                    delay = (delay * 2).min(LAST_RETRY);
                }
                Err(Failure::Io(e)) => return Err(e),
            }
        };
        let shared = Arc::new(Shared {
            options,
            stop,
            next: AtomicU64::new(1),
            state: Mutex::new(State::default()),
            notices,
        });
        install(&shared, pipe, level)?;
        let supervisor = {
            let shared = shared.clone();
            thread::Builder::new()
                .name("service client".into())
                .spawn(move || supervise(shared, reader))?
        };
        Ok((
            Self {
                shared,
                supervisor: Some(supervisor),
            },
            receiver,
        ))
    }

    /// The level the service granted on the current connection.
    pub fn level(&self) -> Option<Level> {
        lock(&self.shared.state).level
    }

    /// Asks for the depth and HID log streams; repeated after every reconnect.
    pub fn subscribe(&self, depth: bool, hid_log: bool) {
        let mut state = lock(&self.shared.state);
        state.subscription = Some((depth, hid_log));
        if let Some(link) = &state.link {
            let _ = link.outgoing.send(ClientMsg::Subscribe { depth, hid_log });
        }
    }

    /// Sends a helper message if connected; they are hints, so a lost one is fine.
    pub fn helper(&self, msg: Helper) {
        if let Some(link) = &lock(&self.shared.state).link {
            let _ = link.outgoing.send(ClientMsg::Helper(msg));
        }
    }
}

impl Api for Client {
    fn call<T: DeserializeOwned>(&self, req: Request) -> Result<T, String> {
        let id = self.shared.next.fetch_add(1, Ordering::Relaxed);
        let (reply, receiver) = mpsc::channel();
        let wait = timeout(&req);
        {
            let mut state = lock(&self.shared.state);
            let Some(link) = &state.link else {
                return Err(UNAVAILABLE.into());
            };
            if link.outgoing.send(ClientMsg::Call { id, req }).is_err() {
                return Err(UNAVAILABLE.into());
            }
            state.pending.insert(id, reply);
        }
        let value = match receiver.recv_timeout(wait) {
            Ok(value) => value?,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                lock(&self.shared.state).pending.remove(&id);
                return Err(TIMED_OUT.into());
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err(UNAVAILABLE.into()),
        };
        serde_json::from_value(value).map_err(|e| e.to_string())
    }
}

/// How long to wait for `req`: seconds for most, minutes for a full read of a keyboard,
/// writes to its flash and driver changes.
fn timeout(req: &Request) -> Duration {
    use Request::*;
    match req {
        read_all { .. }
        | save { .. }
        | write_macro { .. }
        | lighting_write { .. }
        | write_profile { .. }
        | load_profile { .. }
        | free_slot { .. }
        | set_startup { .. }
        | set_driver_mode { .. }
        | install_gamepad_driver { .. }
        | set_gamepad_driver_boot { .. }
        | uninstall_gamepad_driver { .. }
        | update_gamepad_driver { .. }
        | gamepad_driver_update { .. } => LONG_CALL_TIMEOUT,
        _ => CALL_TIMEOUT,
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.shared.stop.set();
        if let Some(supervisor) = self.supervisor.take() {
            let _ = supervisor.join();
        }
    }
}

struct Reader {
    pipe: Arc<Pipe>,
    timeout: u32,
}

impl Read for Reader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.pipe.read(buf, self.timeout)
    }
}

struct Writer(Arc<Pipe>);

impl Write for Writer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .write(buf, windows_sys::Win32::System::Threading::INFINITE)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn establish(options: &Options, stop: &Arc<Event>) -> Result<(Arc<Pipe>, Reader, Level), Failure> {
    let timeout = CONNECT_TIMEOUT.as_millis() as u32;
    let pipe = Arc::new(Pipe::open(&options.name, timeout, Some(stop.clone()))?);
    verify(&pipe, options.trust)?;
    let hello = ClientMsg::Hello {
        proto: PROTO,
        role: options.role,
        version: options.version.clone(),
    };
    frame::write(&mut Writer(pipe.clone()), &hello, CLIENT_LIMIT)?;
    let mut reader = Reader {
        pipe: pipe.clone(),
        timeout,
    };
    match frame::read(&mut reader, SERVER_LIMIT)? {
        ServerMsg::Welcome { level, .. } => {
            reader.timeout = windows_sys::Win32::System::Threading::INFINITE;
            Ok((pipe, reader, level))
        }
        ServerMsg::Incompatible { proto, version } => Err(Failure::Incompatible { proto, version }),
        _ => Err(io::Error::new(io::ErrorKind::InvalidData, "expected Welcome").into()),
    }
}

/// Only SYSTEM can create a pipe server in session 0, and the SCM ties the service's PID
/// to the image path admins registered; together they rule out a stand-in server.
fn verify(pipe: &Pipe, trust: Trust) -> io::Result<()> {
    match trust {
        Trust::Service => {
            let session = pipe.server_session()?;
            let pid = pipe.server_pid()?;
            if session != 0 || pipe::service_pid(SERVICE_NAME)? != Some(pid) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "pipe server is not the EasyRazer service",
                ));
            }
            Ok(())
        }
        #[cfg(any(debug_assertions, test))]
        Trust::Console => Ok(()),
    }
}

fn install(shared: &Shared, pipe: Arc<Pipe>, level: Level) -> io::Result<()> {
    let (outgoing, queue) = mpsc::channel::<ClientMsg>();
    let writer_pipe = pipe.clone();
    thread::Builder::new()
        .name("service writer".into())
        .spawn(move || {
            let mut writer = Writer(writer_pipe.clone());
            for msg in queue {
                if frame::write(&mut writer, &msg, CLIENT_LIMIT).is_err() {
                    writer_pipe.cancel();
                    return;
                }
            }
        })?;
    let mut state = lock(&shared.state);
    if let Some((depth, hid_log)) = state.subscription {
        let _ = outgoing.send(ClientMsg::Subscribe { depth, hid_log });
    }
    state.link = Some(Link { pipe, outgoing });
    state.level = Some(level);
    Ok(())
}

fn supervise(shared: Arc<Shared>, mut reader: Reader) {
    loop {
        read_loop(&shared, &mut reader);
        {
            let mut state = lock(&shared.state);
            if let Some(link) = state.link.take() {
                link.pipe.cancel();
            }
            state.level = None;
            for (_, reply) in state.pending.drain() {
                let _ = reply.send(Err(UNAVAILABLE.into()));
            }
        }
        if shared.stop.is_set() {
            return;
        }
        shared.notices.send(Notice::Disconnected);
        let Some(next) = reconnect(&shared) else {
            return;
        };
        reader = next;
    }
}

fn read_loop(shared: &Shared, reader: &mut Reader) {
    loop {
        let Ok(msg) = frame::read::<_, ServerMsg>(reader, SERVER_LIMIT) else {
            return;
        };
        match msg {
            ServerMsg::Reply { id, value } => {
                let reply = lock(&shared.state).pending.remove(&id);
                if let Some(reply) = reply {
                    let _ = reply.send(value);
                }
            }
            ServerMsg::Event(event) => {
                shared.notices.send(Notice::Event(event));
            }
            ServerMsg::Tray(cmd) => {
                shared.notices.send(Notice::Tray(cmd));
            }
            ServerMsg::Welcome { .. } | ServerMsg::Incompatible { .. } => return,
        }
    }
}

fn reconnect(shared: &Shared) -> Option<Reader> {
    let mut delay = FIRST_RETRY;
    let mut incompatible = false;
    loop {
        if shared.stop.wait(delay.as_millis() as u32) {
            return None;
        }
        match establish(&shared.options, &shared.stop) {
            Ok((pipe, reader, level)) => {
                if install(shared, pipe, level).is_ok() {
                    shared.notices.send(Notice::Reconnected { level });
                    return Some(reader);
                }
            }
            Err(Failure::Incompatible { proto, version }) => {
                if !incompatible {
                    shared.notices.send(Notice::Incompatible { proto, version });
                }
                incompatible = true;
            }
            Err(Failure::Io(_)) => {}
        }
        delay = (delay * 2).min(LAST_RETRY);
    }
}
