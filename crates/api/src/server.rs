//! The service end: accepts clients, grades them by their tokens and runs their calls on
//! a `Handler`.

use crate::frame::{self, CLIENT_LIMIT, SERVER_LIMIT};
use crate::pipe::{self, Event, PIPE_SDDL, Pipe, TokenFacts};
use crate::{
    ACCESS_DENIED, BUSY, ClientMsg, Handler, INTERNAL, Level, PROTO, Role, ServerMsg, dispatch,
    level, lock,
};
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const MAX_CONNECTIONS: usize = 32;
/// Connections only High clients may take, so Medium ones cannot crowd out the window.
const HIGH_RESERVE: usize = 8;
/// Per (session, level, role).
const MAX_PER_KIND: usize = 4;
/// Connections of one session and level that have not finished `Hello` yet; separate
/// per level, so Medium clients cannot keep the window from connecting.
const MAX_GREETING: usize = 4;
const MAX_CALLS: usize = 16;
const MAX_SERVER_CALLS: usize = 64;
const QUEUE: usize = 4096;
/// Stream events stop being queued once this many events wait, leaving the rest of the queue
/// to events that are not replaced by newer ones.
const STREAM_ROOM: usize = QUEUE / 2;
/// A client whose queue stays full this long is cut off.
const STALL: Duration = Duration::from_secs(5);
const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
/// A client that stops reading loses its connection instead of holding the slot.
const WRITE_TIMEOUT_MS: u32 = 10_000;
const STOP_TIMEOUT: Duration = Duration::from_secs(5);
const RETRY: Duration = Duration::from_secs(1);
const LOG_WINDOW: Duration = Duration::from_secs(10);
const LOG_LINES: u32 = 20;
const LOG_TEXT: usize = 200;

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
    /// Events queued and not written yet.
    backlog: Arc<AtomicUsize>,
    full_since: Option<Instant>,
    pipe: Arc<Pipe>,
}

#[derive(Default)]
struct LogBudget {
    since: Option<Instant>,
    lines: u32,
    dropped: u32,
}

struct Shared {
    name: String,
    version: String,
    handler: Arc<dyn Handler>,
    stop: Arc<Event>,
    open: Arc<AtomicUsize>,
    calls: Arc<AtomicUsize>,
    next: AtomicU64,
    connections: Mutex<HashMap<u64, Connection>>,
    greeting: Mutex<HashMap<(u32, Level), usize>>,
    budget: Mutex<LogBudget>,
}

pub struct Server {
    shared: Arc<Shared>,
    accept: Option<JoinHandle<()>>,
}

impl Server {
    /// Starts serving `name`. Fails if the name is already taken, by an earlier instance of
    /// the service or by a process squatting on it.
    pub fn start(name: &str, version: &str, handler: Arc<dyn Handler>) -> io::Result<Self> {
        Self::claim(name)?.serve(version, handler)
    }

    /// Takes the name without accepting anyone yet, so the service starts its engine only
    /// once the name is surely its own. Clients that open the pipe meanwhile wait for
    /// `serve`.
    pub fn claim(name: &str) -> io::Result<Claimed> {
        let stop = Arc::new(Event::new()?);
        let first = Pipe::create(name, PIPE_SDDL, true, stop.clone())?;
        Ok(Claimed {
            name: name.into(),
            stop,
            first,
        })
    }
}

/// A pipe name held by `Server::claim`, not served yet.
pub struct Claimed {
    name: String,
    stop: Arc<Event>,
    first: Pipe,
}

impl Claimed {
    pub fn serve(self, version: &str, handler: Arc<dyn Handler>) -> io::Result<Server> {
        let Claimed { name, stop, first } = self;
        let shared = Arc::new(Shared {
            name,
            version: version.into(),
            handler,
            stop,
            open: Arc::default(),
            calls: Arc::default(),
            next: AtomicU64::new(0),
            connections: Mutex::default(),
            greeting: Mutex::default(),
            budget: Mutex::default(),
        });
        let accept = {
            let shared = shared.clone();
            thread::Builder::new()
                .name("pipe accept".into())
                .spawn(move || accept_loop(shared, first))?
        };
        Ok(Server {
            shared,
            accept: Some(accept),
        })
    }
}

impl Server {
    /// Queues `event` for every connection `to` picks; see `deliver`.
    pub fn broadcast(&self, event: crate::Event, to: impl Fn(&Peer, Subscription) -> bool) {
        self.deliver(|peer, subscription| to(peer, subscription).then(|| event.clone()));
    }

    /// Queues for every connection the event `make` gives it, if any. Stream events are dropped
    /// first when a client falls behind, other events once its queue is full, and a client
    /// whose queue stays full for 5 s is cut off.
    pub fn deliver(&self, make: impl Fn(&Peer, Subscription) -> Option<crate::Event>) {
        let now = Instant::now();
        for connection in lock(&self.shared.connections).values_mut() {
            let Some(event) = make(&connection.peer, connection.subscription) else {
                continue;
            };
            if event.is_stream() && connection.backlog.load(Ordering::Acquire) >= STREAM_ROOM {
                continue;
            }
            // Counted before it is queued: the writer may take it off at once.
            connection.backlog.fetch_add(1, Ordering::AcqRel);
            if !connection.send(ServerMsg::Event(event), now) {
                connection.backlog.fetch_sub(1, Ordering::AcqRel);
            }
        }
    }

    /// Queues for every connection the command `make` gives it, if any, and returns how many
    /// were queued. A command is not dropped for a slow client the way a stream event is.
    pub fn tell(&self, make: impl Fn(&Peer) -> Option<crate::TrayCmd>) -> usize {
        let now = Instant::now();
        let mut told = 0;
        for connection in lock(&self.shared.connections).values_mut() {
            if let Some(cmd) = make(&connection.peer)
                && connection.send(ServerMsg::Tray(cmd), now)
            {
                told += 1;
            }
        }
        told
    }
}

impl Connection {
    /// Queues `msg`; a client whose queue stays full for 5 s is cut off.
    fn send(&mut self, msg: ServerMsg, now: Instant) -> bool {
        match self.queue.try_send(msg) {
            Ok(()) => {
                self.full_since = None;
                true
            }
            Err(TrySendError::Full(_)) => {
                let since = *self.full_since.get_or_insert(now);
                if now.duration_since(since) > STALL {
                    self.pipe.disconnect();
                }
                false
            }
            Err(TrySendError::Disconnected(_)) => false,
        }
    }
}

impl Drop for Server {
    /// Stops accepting, closes every connection and waits up to 5 s for calls in flight.
    fn drop(&mut self) {
        self.shared.stop.set();
        if let Some(accept) = self.accept.take() {
            let _ = accept.join();
        }
        let deadline = Instant::now() + STOP_TIMEOUT;
        while self.shared.open.load(Ordering::Acquire) + self.shared.calls.load(Ordering::Acquire)
            > 0
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(10));
        }
    }
}

/// A taken unit of a counted limit, given back on drop, unwinding included.
struct Slot(Arc<AtomicUsize>);

impl Slot {
    fn take(counter: &Arc<AtomicUsize>, max: usize) -> Option<Self> {
        if counter.fetch_add(1, Ordering::AcqRel) >= max {
            counter.fetch_sub(1, Ordering::AcqRel);
            return None;
        }
        Some(Self(counter.clone()))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Shared {
    /// Logs a line about a client: escaped, cut short and rate-limited, since clients
    /// choose what goes into it.
    fn client_log(&self, text: &str) {
        let mut budget = lock(&self.budget);
        let now = Instant::now();
        if budget.since.is_none_or(|since| now - since > LOG_WINDOW) {
            if budget.dropped > 0 {
                let dropped = budget.dropped;
                self.handler
                    .log(&format!("{dropped} client log lines suppressed"));
            }
            *budget = LogBudget {
                since: Some(now),
                ..LogBudget::default()
            };
        }
        if budget.lines >= LOG_LINES {
            budget.dropped += 1;
            return;
        }
        budget.lines += 1;
        drop(budget);
        self.handler.log(&clean(text));
    }
}

/// `text` on one line with control characters escaped, cut to `LOG_TEXT` characters.
fn clean(text: &str) -> String {
    let mut escaped = text.chars().flat_map(|c| {
        let escape = c.is_control().then(|| c.escape_default());
        escape
            .into_iter()
            .flatten()
            .chain((!c.is_control()).then_some(c))
    });
    let mut clean: String = escaped.by_ref().take(LOG_TEXT).collect();
    if escaped.next().is_some() {
        clean.push('…');
    }
    clean
}

/// Keeps one listening instance open at all times: while any instance exists the name is
/// ours, and creating the next one before handing off the connected one never leaves a gap
/// another process could create the pipe in.
fn accept_loop(shared: Arc<Shared>, mut listening: Pipe) {
    loop {
        let accepted = listening.accept();
        let accepted_at = pipe::now();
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
        let connected = Arc::new(std::mem::replace(&mut listening, next));
        if let Err(e) = accepted {
            shared.client_log(&format!("accept failed: {e}"));
            continue;
        }
        let Some(slot) = Slot::take(&shared.open, MAX_CONNECTIONS) else {
            shared.client_log("too many connections");
            connected.disconnect();
            continue;
        };
        let spawned = thread::Builder::new().name("pipe client".into()).spawn({
            let shared = shared.clone();
            let connected = connected.clone();
            move || {
                let _slot = slot;
                match serve(&shared, connected, accepted_at) {
                    Err(e) if !hung_up(&e) => shared.client_log(&format!("client dropped: {e}")),
                    _ => {}
                }
            }
        });
        if spawned.is_err() {
            connected.disconnect();
        }
    }
}

/// Reads with an optional deadline for everything read until it is cleared.
struct Reader {
    pipe: Arc<Pipe>,
    deadline: Option<Instant>,
}

impl Read for Reader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let ms = match self.deadline {
            None => windows_sys::Win32::System::Threading::INFINITE,
            Some(deadline) => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "Hello too slow"));
                }
                left.as_millis() as u32
            }
        };
        self.pipe.read(buf, ms)
    }
}

struct Writer(Arc<Pipe>);

impl Write for Writer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf, WRITE_TIMEOUT_MS)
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

/// Takes a place among the connections of `key` (session, level) waiting for `Hello`.
fn greet(waiting: &mut HashMap<(u32, Level), usize>, key: (u32, Level)) -> bool {
    let count = waiting.entry(key).or_default();
    if *count >= MAX_GREETING {
        return false;
    }
    *count += 1;
    true
}

/// Counts connections that have not finished `Hello`, by session and level.
struct Greeting<'a>(&'a Shared, (u32, Level));

impl<'a> Greeting<'a> {
    fn enter(shared: &'a Shared, key: (u32, Level)) -> io::Result<Self> {
        if !greet(&mut lock(&shared.greeting), key) {
            return Err(refused("too many connections waiting for Hello"));
        }
        Ok(Self(shared, key))
    }
}

impl Drop for Greeting<'_> {
    fn drop(&mut self) {
        let mut greeting = lock(&self.0.greeting);
        if let Some(count) = greeting.get_mut(&self.1) {
            *count -= 1;
            if *count == 0 {
                greeting.remove(&self.1);
            }
        }
    }
}

/// Sends an error reply if the call ends without one, as when the handler panics.
struct Reply {
    queue: SyncSender<ServerMsg>,
    id: u64,
    sent: bool,
}

impl Reply {
    fn send(mut self, value: Result<serde_json::Value, String>) {
        self.sent = true;
        let _ = self.queue.send(ServerMsg::Reply { id: self.id, value });
    }
}

impl Drop for Reply {
    fn drop(&mut self) {
        if !self.sent {
            let value = Err(INTERNAL.into());
            let _ = self.queue.send(ServerMsg::Reply { id: self.id, value });
        }
    }
}

/// The client process, if it is the one that connected: a process created after the
/// connection was accepted has taken over the PID of one that has exited.
fn client_process(pipe: &Pipe, accepted: u64) -> io::Result<(u32, pipe::ProcessFacts)> {
    let pid = pipe.client_pid()?;
    let process = pipe::process(pid)?;
    if process.created > accepted {
        return Err(refused("client process exited; its PID was reused"));
    }
    Ok((pid, process))
}

fn serve(shared: &Arc<Shared>, pipe: Arc<Pipe>, accepted: u64) -> io::Result<()> {
    let (_, process) = client_process(&pipe, accepted)?;
    let level = level(process.token.rid, process.token.app_container)
        .ok_or_else(|| refused("client below Medium or in an AppContainer"))?;
    let greeting = Greeting::enter(shared, (pipe.client_session()?, level))?;
    let mut reader = Reader {
        pipe: pipe.clone(),
        deadline: Some(Instant::now() + HELLO_TIMEOUT),
    };
    let (proto, role) = match frame::read(&mut reader, CLIENT_LIMIT)? {
        ClientMsg::Hello { proto, role, .. } => (proto, role),
        _ => return Err(protocol("expected Hello")),
    };
    reader.deadline = None;
    drop(greeting);
    let peer = identify(&pipe, role, accepted)?;
    if proto != PROTO {
        let reply = ServerMsg::Incompatible {
            proto: PROTO,
            version: shared.version.clone(),
        };
        // Closing the handle, unlike disconnecting, lets the client read this first.
        return frame::write(&mut Writer(pipe), &reply, SERVER_LIMIT);
    }
    let _close = Disconnect(pipe.clone());
    let (queue, outgoing) = mpsc::sync_channel(QUEUE);
    let backlog = Arc::new(AtomicUsize::new(0));
    let id = shared.next.fetch_add(1, Ordering::Relaxed);
    {
        let mut connections = lock(&shared.connections);
        admit(connections.values().map(|c| &c.peer), &peer).map_err(refused)?;
        let connection = Connection {
            peer: peer.clone(),
            subscription: Subscription::default(),
            queue: queue.clone(),
            backlog: backlog.clone(),
            full_since: None,
            pipe: pipe.clone(),
        };
        connections.insert(id, connection);
    }
    let _registered = Registered(shared.clone(), id, peer.clone());
    {
        let pipe = pipe.clone();
        thread::Builder::new()
            .name("pipe writer".into())
            .spawn(move || {
                let mut writer = Writer(pipe.clone());
                let mut buffer = Vec::new();
                for msg in outgoing {
                    if matches!(msg, ServerMsg::Event(_)) {
                        backlog.fetch_sub(1, Ordering::AcqRel);
                    }
                    if frame::write_with(&mut writer, &msg, SERVER_LIMIT, &mut buffer).is_err() {
                        pipe.disconnect();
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
                let reply = Reply {
                    queue: queue.clone(),
                    id,
                    sent: false,
                };
                if req.level() > peer.level {
                    reply.send(Err(ACCESS_DENIED.into()));
                    continue;
                }
                let slots = Slot::take(&calls, MAX_CALLS)
                    .and_then(|own| Some((own, Slot::take(&shared.calls, MAX_SERVER_CALLS)?)));
                let Some(slots) = slots else {
                    reply.send(Err(BUSY.into()));
                    continue;
                };
                let (shared, peer) = (shared.clone(), peer.clone());
                thread::Builder::new()
                    .name("pipe call".into())
                    .spawn(move || {
                        let _slots = slots;
                        reply.send(dispatch(&*shared.handler, &peer, req));
                    })?;
            }
            ClientMsg::Subscribe { depth, hid_log } => {
                let high = peer.level >= Level::High;
                if let Some(connection) = lock(&shared.connections).get_mut(&id) {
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

/// The level of a client that connected with `client` from a process whose own token is
/// `process`. A thread may impersonate another token, even an elevated linked one at
/// identification level, while writing `Hello`; only a token that matches its process in
/// logon session, user, session and level is graded.
fn grade(process: &TokenFacts, client: &TokenFacts, session: u32) -> Result<Level, &'static str> {
    if client.logon != process.logon || client.sid != process.sid {
        return Err("client token is not its process's");
    }
    if client.session != session || process.session != session {
        return Err("token session differs from the pipe's");
    }
    let refused = "client below Medium or in an AppContainer";
    let own = level(process.rid, process.app_container).ok_or(refused)?;
    let used = level(client.rid, client.app_container).ok_or(refused)?;
    if own != used {
        return Err("client token is at another level than its process");
    }
    Ok(own)
}

fn identify(pipe: &Pipe, role: Role, accepted: u64) -> io::Result<Peer> {
    let client = pipe.client_token()?;
    let (pid, process) = client_process(pipe, accepted)?;
    let session = pipe.client_session()?;
    let level = grade(&process.token, &client, session).map_err(refused)?;
    Ok(Peer {
        pid,
        level,
        sid: client.sid,
        session,
        role,
    })
}

/// Whether one more connection like `new` fits next to `peers`.
fn admit<'a>(peers: impl Iterator<Item = &'a Peer>, new: &Peer) -> Result<(), &'static str> {
    let (mut same, mut medium) = (0, 0);
    for peer in peers {
        if (peer.session, peer.level, peer.role) == (new.session, new.level, new.role) {
            same += 1;
        }
        if peer.level == Level::Medium {
            medium += 1;
        }
    }
    if same >= MAX_PER_KIND {
        return Err("too many connections for this session, level and role");
    }
    if new.level == Level::Medium && medium >= MAX_CONNECTIONS - HIGH_RESERVE {
        return Err("too many Medium connections");
    }
    Ok(())
}

/// Ends the client's connection when `serve` returns, without waiting for the writer
/// thread and calls in flight that still hold the pipe.
struct Disconnect(Arc<Pipe>);

impl Drop for Disconnect {
    fn drop(&mut self) {
        self.0.disconnect();
    }
}

struct Registered(Arc<Shared>, u64, Peer);

impl Drop for Registered {
    fn drop(&mut self) {
        lock(&self.0.connections).remove(&self.1);
        self.0.handler.gone(&self.2);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token(rid: u32) -> TokenFacts {
        TokenFacts {
            rid,
            app_container: false,
            sid: "S-1-5-21-1".into(),
            session: 1,
            logon: 7,
        }
    }

    #[test]
    fn client_text_is_escaped_and_cut_for_the_log() {
        assert_eq!(clean("it's\r\nfake line"), r"it's\r\nfake line");
        let long = clean(&"x".repeat(LOG_TEXT + 5));
        assert_eq!(long.chars().count(), LOG_TEXT + 1);
        assert!(long.ends_with('…'));
    }

    #[test]
    fn medium_clients_waiting_for_hello_leave_room_for_high() {
        let mut waiting = HashMap::new();
        for _ in 0..MAX_GREETING {
            assert!(greet(&mut waiting, (1, Level::Medium)));
        }
        assert!(!greet(&mut waiting, (1, Level::Medium)));
        assert!(greet(&mut waiting, (1, Level::High)));
        assert!(greet(&mut waiting, (2, Level::Medium)));
    }

    #[test]
    fn client_token_must_match_its_process() {
        assert_eq!(grade(&token(0x2000), &token(0x2000), 1), Ok(Level::Medium));
        assert_eq!(grade(&token(0x3000), &token(0x3000), 1), Ok(Level::High));
        let linked = TokenFacts {
            logon: 8,
            ..token(0x3000)
        };
        assert!(grade(&token(0x2000), &linked, 1).is_err());
        assert!(grade(&token(0x2000), &token(0x3000), 1).is_err());
        assert!(grade(&token(0x3000), &token(0x2000), 1).is_err());
        let other_user = TokenFacts {
            sid: "S-1-5-21-2".into(),
            ..token(0x2000)
        };
        assert!(grade(&token(0x2000), &other_user, 1).is_err());
        assert!(grade(&token(0x2000), &token(0x2000), 2).is_err());
        assert!(grade(&token(0x1000), &token(0x1000), 1).is_err());
        let container = TokenFacts {
            app_container: true,
            ..token(0x2000)
        };
        assert!(grade(&container, &container, 1).is_err());
    }

    fn peer(session: u32, level: Level, role: Role) -> Peer {
        Peer {
            pid: 1,
            level,
            sid: String::new(),
            session,
            role,
        }
    }

    #[test]
    fn connections_are_limited_per_kind_with_room_for_high() {
        let four = vec![peer(1, Level::Medium, Role::Tray); 4];
        assert!(admit(four.iter(), &peer(1, Level::Medium, Role::Tray)).is_err());
        assert!(admit(four.iter(), &peer(1, Level::High, Role::Tray)).is_ok());
        assert!(admit(four.iter(), &peer(2, Level::Medium, Role::Tray)).is_ok());
        assert!(admit(four.iter(), &peer(1, Level::Medium, Role::Window)).is_ok());
        let crowd: Vec<Peer> = (0..MAX_CONNECTIONS - HIGH_RESERVE)
            .map(|i| peer(i as u32, Level::Medium, Role::Tray))
            .collect();
        assert!(admit(crowd.iter(), &peer(99, Level::Medium, Role::Tray)).is_err());
        assert!(admit(crowd.iter(), &peer(99, Level::High, Role::Window)).is_ok());
    }
}
