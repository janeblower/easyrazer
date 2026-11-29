//! The service end: accepts clients, works out their level from their token and runs
//! their calls on a `Handler`.

use crate::frame::{self, CLIENT_LIMIT, SERVER_LIMIT};
use crate::pipe::{Event, PIPE_SDDL, Pipe};
use crate::{
    ACCESS_DENIED, BUSY, ClientMsg, Handler, Level, PROTO, Role, ServerMsg, dispatch, level,
};
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const MAX_CONNECTIONS: usize = 32;
const MAX_PER_ROLE: usize = 4;
const MAX_CALLS: usize = 16;
const QUEUE: usize = 4096;
const HELLO_TIMEOUT_MS: u32 = 5000;
const RETRY: Duration = Duration::from_secs(1);

/// Who is on the other end of a connection, fixed when it is accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Peer {
    pub pid: u32,
    pub level: Level,
    pub sid: String,
    pub session: u32,
    pub role: Role,
}

/// Streams a client asked for; only High clients can have them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Subscription {
    pub depth: bool,
    pub hid_log: bool,
}

struct Connection {
    peer: Peer,
    subscription: Subscription,
    queue: SyncSender<ServerMsg>,
}

struct Shared {
    name: String,
    version: String,
    handler: Arc<dyn Handler>,
    stop: Arc<Event>,
    open: AtomicUsize,
    next: AtomicU64,
    connections: Mutex<HashMap<u64, Connection>>,
}

pub struct Server {
    shared: Arc<Shared>,
    accept: Option<JoinHandle<()>>,
}

impl Server {
    /// Starts serving `name`. Fails if the name is already taken, by an earlier instance of
    /// the service or by a process squatting on it.
    pub fn start(name: &str, version: &str, handler: Arc<dyn Handler>) -> io::Result<Self> {
        let stop = Arc::new(Event::new()?);
        let first = Pipe::create(name, PIPE_SDDL, true, stop.clone())?;
        let shared = Arc::new(Shared {
            name: name.into(),
            version: version.into(),
            handler,
            stop,
            open: AtomicUsize::new(0),
            next: AtomicU64::new(0),
            connections: Mutex::new(HashMap::new()),
        });
        let accept = {
            let shared = shared.clone();
            thread::Builder::new()
                .name("pipe accept".into())
                .spawn(move || accept_loop(shared, first))?
        };
        Ok(Self {
            shared,
            accept: Some(accept),
        })
    }

    /// Queues `event` for every connection `to` picks, dropping it where the queue is full.
    pub fn broadcast(&self, event: crate::Event, to: impl Fn(&Peer, Subscription) -> bool) {
        let connections = self.shared.connections.lock().unwrap();
        for connection in connections.values() {
            if to(&connection.peer, connection.subscription) {
                let _ = connection.queue.try_send(ServerMsg::Event(event.clone()));
            }
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.shared.stop.set();
        if let Some(accept) = self.accept.take() {
            let _ = accept.join();
        }
    }
}

/// Keeps one listening instance open at all times: while any instance exists the name is
/// ours, and creating the next one before handing off the connected one never leaves a gap
/// another process could create the pipe in.
fn accept_loop(shared: Arc<Shared>, mut listening: Pipe) {
    loop {
        let accepted = listening.accept();
        if shared.stop.is_set() {
            return;
        }
        let next = loop {
            match Pipe::create(&shared.name, PIPE_SDDL, false, shared.stop.clone()) {
                Ok(next) => break next,
                Err(e) => {
                    shared
                        .handler
                        .log(&format!("cannot create pipe instance: {e}"));
                    if shared.stop.wait(RETRY.as_millis() as u32) {
                        return;
                    }
                }
            }
        };
        let connected = std::mem::replace(&mut listening, next);
        match accepted {
            Ok(()) if shared.open.load(Ordering::Relaxed) >= MAX_CONNECTIONS => {
                shared.handler.log("too many connections");
            }
            Ok(()) => {
                shared.open.fetch_add(1, Ordering::Relaxed);
                let shared = shared.clone();
                let spawned = thread::Builder::new().name("pipe client".into()).spawn({
                    let shared = shared.clone();
                    move || {
                        match serve(&shared, Arc::new(connected)) {
                            Err(e) if !hung_up(&e) => {
                                shared.handler.log(&format!("client dropped: {e}"))
                            }
                            _ => {}
                        }
                        shared.open.fetch_sub(1, Ordering::Relaxed);
                    }
                });
                if spawned.is_err() {
                    shared.open.fetch_sub(1, Ordering::Relaxed);
                }
            }
            Err(e) => shared.handler.log(&format!("accept failed: {e}")),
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
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The client closed its end, or the service is stopping: nothing worth logging.
fn hung_up(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionAborted
    )
}

fn refused(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, why.to_owned())
}

fn protocol(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why.to_owned())
}

fn serve(shared: &Arc<Shared>, pipe: Arc<Pipe>) -> io::Result<()> {
    let _close = Close(pipe.clone());
    let mut reader = Reader {
        pipe: pipe.clone(),
        timeout: HELLO_TIMEOUT_MS,
    };
    let (proto, role) = match frame::read(&mut reader, CLIENT_LIMIT)? {
        ClientMsg::Hello { proto, role, .. } => (proto, role),
        _ => return Err(protocol("expected Hello")),
    };
    reader.timeout = windows_sys::Win32::System::Threading::INFINITE;
    let peer = identify(&pipe, role)?;
    if proto != PROTO {
        let reply = ServerMsg::Incompatible {
            proto: PROTO,
            version: shared.version.clone(),
        };
        return frame::write(&mut Writer(pipe), &reply, SERVER_LIMIT);
    }
    let (queue, outgoing) = mpsc::sync_channel(QUEUE);
    let id = shared.next.fetch_add(1, Ordering::Relaxed);
    {
        let mut connections = shared.connections.lock().unwrap();
        let same = connections
            .values()
            .filter(|c| c.peer.session == peer.session && c.peer.role == peer.role)
            .count();
        if same >= MAX_PER_ROLE {
            return Err(refused("too many connections for this session and role"));
        }
        let subscription = Subscription::default();
        connections.insert(
            id,
            Connection {
                peer: peer.clone(),
                subscription,
                queue: queue.clone(),
            },
        );
    }
    let _registered = Registered(shared.clone(), id);
    let _disconnect = Disconnect(pipe.clone());
    {
        let pipe = pipe.clone();
        thread::Builder::new()
            .name("pipe writer".into())
            .spawn(move || {
                let mut writer = Writer(pipe.clone());
                for msg in outgoing {
                    if frame::write(&mut writer, &msg, SERVER_LIMIT).is_err() {
                        pipe.cancel();
                        return;
                    }
                }
            })?;
    }
    let welcome = ServerMsg::Welcome {
        proto: PROTO,
        version: shared.version.clone(),
        level: peer.level,
    };
    queue.send(welcome).map_err(|_| protocol("writer gone"))?;
    let calls = Arc::new(AtomicUsize::new(0));
    loop {
        match frame::read(&mut reader, CLIENT_LIMIT)? {
            ClientMsg::Call { id, req } => {
                if req.level() > peer.level {
                    let value = Err(ACCESS_DENIED.into());
                    let _ = queue.try_send(ServerMsg::Reply { id, value });
                } else if calls.fetch_add(1, Ordering::AcqRel) >= MAX_CALLS {
                    calls.fetch_sub(1, Ordering::AcqRel);
                    let _ = queue.try_send(ServerMsg::Reply {
                        id,
                        value: Err(BUSY.into()),
                    });
                } else {
                    let (shared, peer, queue, calls) =
                        (shared.clone(), peer.clone(), queue.clone(), calls.clone());
                    thread::Builder::new()
                        .name("pipe call".into())
                        .spawn(move || {
                            let value = dispatch(&*shared.handler, &peer, req);
                            calls.fetch_sub(1, Ordering::AcqRel);
                            let _ = queue.send(ServerMsg::Reply { id, value });
                        })?;
                }
            }
            ClientMsg::Subscribe { depth, hid_log } => {
                let high = peer.level >= Level::High;
                let mut connections = shared.connections.lock().unwrap();
                if let Some(connection) = connections.get_mut(&id) {
                    connection.subscription = Subscription {
                        depth: depth && high,
                        hid_log: hid_log && high,
                    };
                }
            }
            ClientMsg::Helper(msg) => shared.handler.helper(&peer, msg),
            ClientMsg::Hello { .. } => return Err(protocol("repeated Hello")),
        }
    }
}

fn identify(pipe: &Pipe, role: Role) -> io::Result<Peer> {
    let token = pipe.client_token()?;
    let session = pipe.client_session()?;
    if token.session != session {
        return Err(refused("token session differs from the pipe's"));
    }
    let level = level(token.rid, token.app_container)
        .ok_or_else(|| refused("client below Medium or in an AppContainer"))?;
    Ok(Peer {
        pid: pipe.client_pid()?,
        level,
        sid: token.sid,
        session,
        role,
    })
}

/// Ends the connection's I/O, the writer thread included, when `serve` returns.
struct Close(Arc<Pipe>);

impl Drop for Close {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// The writer thread and calls in flight hold the pipe; this ends the client's connection
/// without waiting for them.
struct Disconnect(Arc<Pipe>);

impl Drop for Disconnect {
    fn drop(&mut self) {
        self.0.disconnect();
    }
}

struct Registered(Arc<Shared>, u64);

impl Drop for Registered {
    fn drop(&mut self) {
        self.0.connections.lock().unwrap().remove(&self.1);
    }
}
