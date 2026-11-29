//! Opens the window in a user's session at High integrity, without UAC: a copy of the token of
//! the user logged on there, raised to High, starting the window program next to the service
//! with fixed arguments.
//!
//! High, not the user's linked administrator token: the service takes configuration only from
//! High clients, and High alone gives the window no group or privilege its user lacks. So every
//! user of the machine gets it, administrator or not (accepted in the design: the boundary is
//! a Medium process of the same user, not other users at the keyboard).

use crate::sys::{self, Child};
use easyrazer_api::dto::WindowOpened;
use easyrazer_api::{Event, Level, Peer, Role, Server};
use std::collections::HashMap;
use std::os::windows::io::OwnedHandle;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant};

/// `SECURITY_MANDATORY_HIGH_RID`.
const HIGH: u32 = 0x3000;

/// The window program, next to the service's in the installation directory.
const WINDOW_EXE: &str = "easyrazer.exe";

/// A window that dies at once is not started again and again.
const SPAWN_EVERY: Duration = Duration::from_secs(1);

/// What the window takes from its user's environment: where the user's files are and who the
/// user is. Medium writes `HKCU\Environment`, so nothing that picks code to load.
const USER_VARS: [&str; 9] = [
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "TEMP",
    "TMP",
    "USERNAME",
    "USERDOMAIN",
    "HOMEDRIVE",
    "HOMEPATH",
];

/// What the window takes from the machine, as the service sees it.
const MACHINE_VARS: [&str; 10] = [
    "SystemRoot",
    "windir",
    "SystemDrive",
    "ProgramData",
    "ProgramFiles",
    "ProgramFiles(x86)",
    "ProgramW6432",
    "COMPUTERNAME",
    "NUMBER_OF_PROCESSORS",
    "OS",
];

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One client may ask for a window no more often than this.
const ASK_EVERY: Duration = Duration::from_secs(2);

/// A window the user closed stays closed this long against requests other than the launcher's.
const CLOSED_HOLDS: Duration = Duration::from_secs(10);

/// What the service knows of one session's window.
#[derive(Default)]
struct Slot {
    child: Option<Child>,
    /// Another request is starting the window right now.
    spawning: bool,
    started: Option<Instant>,
    /// When each client last asked.
    asked: HashMap<u32, Instant>,
}

/// A request as `decide` sees it.
#[derive(Clone, Copy, Debug)]
struct Ask {
    /// The launcher of a shortcut click, which may always reopen a closed window.
    launcher: bool,
    /// When this client asked before.
    last: Option<Instant>,
}

/// The session's window as `decide` sees it.
#[derive(Clone, Copy, Debug, Default)]
struct Seen {
    alive: Option<u32>,
    /// How long ago the window ended.
    closed_ago: Option<Duration>,
    spawning: bool,
    started: Option<Instant>,
}

#[derive(Debug, PartialEq, Eq)]
enum Decision {
    /// The window is open: bring it forward.
    Open {
        pid: u32,
    },
    Spawn,
    Refuse(&'static str),
}

fn decide(seen: Seen, ask: Ask, now: Instant) -> Decision {
    if ask
        .last
        .is_some_and(|at| now.duration_since(at) < ASK_EVERY)
    {
        return Decision::Refuse("asked too often");
    }
    if let Some(pid) = seen.alive {
        return Decision::Open { pid };
    }
    if seen.spawning {
        return Decision::Refuse("the window is starting");
    }
    if seen
        .started
        .is_some_and(|at| now.duration_since(at) < SPAWN_EVERY)
    {
        return Decision::Refuse("the window was just started; try again");
    }
    if !ask.launcher && seen.closed_ago.is_some_and(|ago| ago < CLOSED_HOLDS) {
        return Decision::Refuse("the window was just closed");
    }
    Decision::Spawn
}

/// The windows the service started, one per session.
pub struct Launcher {
    /// `None` when the installation directory is not protected: no window is started then.
    exe: Option<PathBuf>,
    windows: Mutex<HashMap<u32, Slot>>,
    server: OnceLock<Weak<Server>>,
}

impl Launcher {
    /// The window program is the one next to `service_exe`, which only administrators can
    /// replace; that is checked here, and windows already running are taken over.
    pub fn new(service_exe: &Path) -> Self {
        let exe = window_exe(service_exe);
        let exe = match crate::scm::check_location(&exe) {
            Ok(_) => Some(exe),
            Err(e) => {
                error!("no windows will be opened: {e}");
                None
            }
        };
        let launcher = Self {
            exe,
            windows: Mutex::default(),
            server: OnceLock::new(),
        };
        launcher.adopt_running();
        launcher
    }

    /// Windows of an earlier run of the service: one per session is kept track of again.
    fn adopt_running(&self) {
        let Some(exe) = &self.exe else { return };
        let Ok(sessions) = sys::sessions() else {
            return;
        };
        let mut windows = lock(&self.windows);
        for session in sessions.into_iter().filter(|&s| s != 0) {
            let Ok(processes) = sys::session_processes(session) else {
                continue;
            };
            let found = processes.iter().find(|p| {
                p.name.eq_ignore_ascii_case(WINDOW_EXE)
                    && sys::process_path(p.pid).is_ok_and(|path| same_file(&path, exe))
                    && sys::process_integrity(p.pid).is_ok_and(|rid| rid >= HIGH)
            });
            if let Some(child) = found.and_then(|p| Child::adopt(p.pid).ok()) {
                info!("found the window of session {session} (pid {})", child.pid);
                windows.entry(session).or_default().child = Some(child);
            }
        }
    }

    /// The server whose window connections hear `Event::Activate`.
    pub fn attach(&self, server: Weak<Server>) {
        let _ = self.server.set(server);
    }

    /// The session's user left: its window went with it.
    pub fn forget(&self, session: u32) {
        lock(&self.windows).remove(&session);
    }

    pub fn open_window(&self, peer: &Peer) -> Result<WindowOpened, String> {
        let exe = self
            .exe
            .as_ref()
            .ok_or("the installation directory is not protected")?;
        let session = peer.session;
        let token =
            sys::user_token(session).map_err(|e| format!("no user in session {session}: {e}"))?;
        let user = sys::token_user(&token).map_err(|e| e.to_string())?;
        allowed(peer, &user)?;
        let now = Instant::now();
        // Only the decision and its mark hold the lock; starting the window does not.
        let decision = {
            let mut windows = lock(&self.windows);
            windows.retain(|_, slot| slot.prune(now));
            let slot = windows.entry(session).or_default();
            let ask = Ask {
                launcher: peer.role == Role::Launcher,
                last: slot.asked.get(&peer.pid).copied(),
            };
            let decision = decide(slot.seen(), ask, now);
            slot.asked.insert(peer.pid, now);
            if decision == Decision::Spawn {
                slot.spawning = true;
                slot.started = Some(now);
            }
            decision
        };
        match decision {
            Decision::Refuse(why) => Err(why.into()),
            Decision::Open { pid } => {
                self.activate(session, pid);
                Ok(WindowOpened { pid })
            }
            Decision::Spawn => {
                let spawned = spawn_in(exe, &token, Some(HIGH), &command_line(exe));
                let mut windows = lock(&self.windows);
                let slot = windows.entry(session).or_default();
                slot.spawning = false;
                let child = spawned?;
                let pid = child.pid;
                info!("opened the window in session {session} (pid {pid})");
                slot.child = Some(child);
                Ok(WindowOpened { pid })
            }
        }
    }

    fn activate(&self, session: u32, pid: u32) {
        if let Some(server) = self.server.get().and_then(Weak::upgrade) {
            server.deliver(|peer, _| ours(peer, session, pid).then_some(Event::Activate));
        }
    }
}

impl Slot {
    fn seen(&self) -> Seen {
        Seen {
            alive: self.child.as_ref().filter(|c| c.alive()).map(|c| c.pid),
            closed_ago: self.child.as_ref().and_then(Child::ended_ago),
            spawning: self.spawning,
            started: self.started,
        }
    }

    /// Drops what no longer tells anything: clients free to ask again, a window ended long
    /// ago. Returns whether the slot is still worth keeping.
    fn prune(&mut self, now: Instant) -> bool {
        self.asked
            .retain(|_, at| now.duration_since(*at) < ASK_EVERY);
        let ended_long_ago = self
            .child
            .as_ref()
            .and_then(Child::ended_ago)
            .is_some_and(|ago| ago >= CLOSED_HOLDS);
        if ended_long_ago {
            self.child = None;
        }
        self.child.is_some()
            || self.spawning
            || !self.asked.is_empty()
            || self
                .started
                .is_some_and(|at| now.duration_since(at) < SPAWN_EVERY)
    }
}

/// Starts `exe` with `command_line` as the user of `user`: with a copy of the session's token
/// raised to integrity level `rid`, or with the session's token itself.
pub(crate) fn spawn_in(
    exe: &Path,
    user: &OwnedHandle,
    rid: Option<u32>,
    command_line: &str,
) -> Result<Child, String> {
    let raised;
    let token = match rid {
        Some(rid) => {
            raised = sys::primary_at(user, rid)
                .map_err(|e| format!("cannot set the token's level: {e}"))?;
            &raised
        }
        None => user,
    };
    let user_vars = sys::user_environment(user).map_err(|e| format!("no environment: {e}"))?;
    let machine: Vec<_> = std::env::vars_os()
        .map(|(n, v)| {
            let lossy = |s: std::ffi::OsString| s.to_string_lossy().into_owned();
            (lossy(n), lossy(v))
        })
        .collect();
    let block = block(&environment(&user_vars, &machine));
    let dir = exe.parent().unwrap_or(Path::new("."));
    sys::spawn_as(token, exe, command_line, &block, dir, false)
        .map_err(|e| format!("cannot start {}: {e}", exe.display()))
}

/// Starts `exe`, a console program, with `command_line` as SYSTEM in `session`, with no window
/// and only the machine's own variables: nothing the session's user could set reaches it.
pub(crate) fn spawn_system(exe: &Path, session: u32, command_line: &str) -> Result<Child, String> {
    let token = sys::system_token_in(session)
        .map_err(|e| format!("no SYSTEM token for session {session}: {e}"))?;
    let lossy = |s: std::ffi::OsString| s.to_string_lossy().into_owned();
    let machine: Vec<_> = std::env::vars_os()
        .map(|(n, v)| (lossy(n), lossy(v)))
        .collect();
    let block = block(&environment(&[], &machine));
    let dir = exe.parent().unwrap_or(Path::new("."));
    sys::spawn_as(&token, exe, command_line, &block, dir, true)
        .map_err(|e| format!("cannot start {}: {e}", exe.display()))
}

pub(crate) fn same_file(a: &Path, b: &Path) -> bool {
    a.to_string_lossy()
        .eq_ignore_ascii_case(&b.to_string_lossy())
}

/// Only the window this service started for the session hears `Activate`.
fn ours(peer: &Peer, session: u32, pid: u32) -> bool {
    peer.pid == pid
        && peer.session == session
        && peer.role == Role::Window
        && peer.level >= Level::High
}

/// A client may have a window only in its own session and only as the user logged on there:
/// another user's process in that session gets none.
pub(crate) fn allowed(peer: &Peer, session_user: &str) -> Result<(), String> {
    if peer.session == 0 {
        return Err("no window in session 0".into());
    }
    if !peer.sid.eq_ignore_ascii_case(session_user) {
        return Err("the window belongs to the session's user".into());
    }
    Ok(())
}

fn window_exe(service_exe: &Path) -> PathBuf {
    service_exe
        .parent()
        .unwrap_or(Path::new("."))
        .join(WINDOW_EXE)
}

/// The only command line the service starts the window with.
fn command_line(exe: &Path) -> String {
    format!("\"{}\" --window", exe.display())
}

fn pick<'a>(vars: &'a [(String, String)], names: &[&str]) -> Vec<(String, String)> {
    names
        .iter()
        .filter_map(|name| {
            vars.iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(name))
                .map(|(_, value): &'a (String, String)| (name.to_string(), value.clone()))
        })
        .collect()
}

/// The window's environment: the user's places, the machine's settings, and a `PATH` of the
/// system's directories only.
fn environment(user: &[(String, String)], machine: &[(String, String)]) -> Vec<(String, String)> {
    let mut vars = pick(machine, &MACHINE_VARS);
    vars.extend(
        machine
            .iter()
            .filter(|(n, _)| n.to_ascii_uppercase().starts_with("PROCESSOR_"))
            .cloned(),
    );
    vars.extend(pick(user, &USER_VARS));
    let root = vars
        .iter()
        .find(|(n, _)| n == "SystemRoot")
        .map_or_else(|| r"C:\Windows".to_string(), |(_, v)| v.clone());
    vars.push((
        "PATH".into(),
        format!(r"{root}\system32;{root};{root}\System32\Wbem"),
    ));
    vars.sort_by_key(|(n, _)| n.to_ascii_uppercase());
    vars
}

/// A Unicode environment block: `NAME=value` strings, each ended by a NUL, then one more.
fn block(vars: &[(String, String)]) -> Vec<u16> {
    let mut block: Vec<u16> = vars
        .iter()
        .flat_map(|(n, v)| {
            format!("{n}={v}")
                .encode_utf16()
                .chain(Some(0))
                .collect::<Vec<_>>()
        })
        .collect();
    block.push(0);
    if vars.is_empty() {
        block.push(0);
    }
    block
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(sid: &str, session: u32) -> Peer {
        Peer {
            pid: 7,
            level: Level::Medium,
            sid: sid.into(),
            session,
            role: Role::Launcher,
        }
    }

    fn vars(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter()
            .map(|(n, v)| (n.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn only_the_sessions_user_gets_a_window() {
        assert!(allowed(&peer("S-1-5-21-1-1001", 1), "S-1-5-21-1-1001").is_ok());
        assert!(allowed(&peer("S-1-5-21-1-1002", 1), "S-1-5-21-1-1001").is_err());
        assert!(
            allowed(&peer("S-1-5-18", 1), "S-1-5-21-1-1001").is_err(),
            "SYSTEM in the session"
        );
        assert!(allowed(&peer("S-1-5-18", 0), "S-1-5-18").is_err());
    }

    fn ask(launcher: bool, last: Option<Instant>) -> Ask {
        Ask { launcher, last }
    }

    fn refused(decision: Decision) -> bool {
        matches!(decision, Decision::Refuse(_))
    }

    #[test]
    fn an_open_window_is_brought_forward() {
        let now = Instant::now();
        let seen = Seen {
            alive: Some(42),
            ..Seen::default()
        };
        assert_eq!(
            decide(seen, ask(true, None), now),
            Decision::Open { pid: 42 }
        );
        assert_eq!(
            decide(Seen::default(), ask(true, None), now),
            Decision::Spawn
        );
    }

    #[test]
    fn one_client_asks_at_most_every_two_seconds() {
        let now = Instant::now();
        let seen = Seen {
            alive: Some(42),
            ..Seen::default()
        };
        let just = Some(now - Duration::from_millis(500));
        assert!(refused(decide(seen, ask(true, just), now)));
        let before = Some(now - Duration::from_secs(3));
        assert!(!refused(decide(seen, ask(true, before), now)));
    }

    #[test]
    fn a_window_being_started_is_not_started_twice() {
        let now = Instant::now();
        let starting = Seen {
            spawning: true,
            started: Some(now),
            ..Seen::default()
        };
        assert!(refused(decide(starting, ask(true, None), now)));
        let crashed = Seen {
            closed_ago: Some(Duration::from_millis(100)),
            started: Some(now - Duration::from_millis(300)),
            ..Seen::default()
        };
        assert!(refused(decide(crashed, ask(true, None), now)));
        let later = now + Duration::from_secs(2);
        assert_eq!(decide(crashed, ask(true, None), later), Decision::Spawn);
    }

    #[test]
    fn a_closed_window_reopens_soon_only_for_the_launcher() {
        let now = Instant::now();
        let closed = Seen {
            closed_ago: Some(Duration::from_secs(3)),
            started: Some(now - Duration::from_secs(60)),
            ..Seen::default()
        };
        assert_eq!(decide(closed, ask(true, None), now), Decision::Spawn);
        assert!(refused(decide(closed, ask(false, None), now)));
        let long_ago = Seen {
            closed_ago: Some(Duration::from_secs(11)),
            ..closed
        };
        assert_eq!(decide(long_ago, ask(false, None), now), Decision::Spawn);
    }

    #[test]
    fn a_slot_is_kept_while_it_still_tells_something() {
        let now = Instant::now();
        let mut slot = Slot::default();
        assert!(!slot.prune(now));
        slot.asked.insert(7, now);
        assert!(slot.prune(now));
        assert!(!slot.prune(now + Duration::from_secs(3)));
        slot.spawning = true;
        assert!(slot.prune(now));
    }

    #[test]
    fn the_window_is_the_program_next_to_the_service() {
        let exe = window_exe(Path::new(
            r"C:\Program Files\EasyRazer\easyrazer-service.exe",
        ));
        assert_eq!(exe, Path::new(r"C:\Program Files\EasyRazer\easyrazer.exe"));
        assert_eq!(
            command_line(&exe),
            r#""C:\Program Files\EasyRazer\easyrazer.exe" --window"#
        );
    }

    #[test]
    fn activate_reaches_only_the_started_window() {
        let window = Peer {
            pid: 42,
            level: Level::High,
            sid: "S-1-5-21-1".into(),
            session: 1,
            role: Role::Window,
        };
        assert!(ours(&window, 1, 42));
        assert!(!ours(&window, 2, 42));
        assert!(!ours(&window, 1, 43));
        assert!(!ours(
            &Peer {
                role: Role::Launcher,
                ..window.clone()
            },
            1,
            42
        ));
        assert!(!ours(
            &Peer {
                level: Level::Medium,
                ..window
            },
            1,
            42
        ));
    }

    #[test]
    fn the_user_cannot_steer_what_the_window_loads() {
        let user = vars(&[
            ("APPDATA", r"C:\Users\u\AppData\Roaming"),
            ("TEMP", r"C:\Users\u\AppData\Local\Temp"),
            ("Path", r"C:\evil;C:\Windows\system32"),
            ("SystemRoot", r"C:\evil"),
            ("__COMPAT_LAYER", "RunAsInvoker"),
            ("RUST_LOG", "trace"),
            ("WGPU_BACKEND", "dx12"),
            ("PROCESSOR_ARCHITECTURE", "evil"),
        ]);
        let machine = vars(&[
            ("SystemRoot", r"C:\Windows"),
            ("ProgramFiles", r"C:\Program Files"),
            ("PROCESSOR_ARCHITECTURE", "AMD64"),
            ("Path", r"C:\Windows\system32;C:\Tools"),
            ("USERPROFILE", r"C:\Windows\system32\config\systemprofile"),
        ]);
        let env = environment(&user, &machine);
        let get = |name: &str| env.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str());
        assert_eq!(get("SystemRoot"), Some(r"C:\Windows"));
        assert_eq!(
            get("PATH"),
            Some(r"C:\Windows\system32;C:\Windows;C:\Windows\System32\Wbem")
        );
        assert_eq!(get("APPDATA"), Some(r"C:\Users\u\AppData\Roaming"));
        assert_eq!(get("TEMP"), Some(r"C:\Users\u\AppData\Local\Temp"));
        assert_eq!(get("PROCESSOR_ARCHITECTURE"), Some("AMD64"));
        assert_eq!(get("ProgramFiles"), Some(r"C:\Program Files"));
        assert_eq!(
            get("USERPROFILE"),
            None,
            "the service's own profile is not the user's"
        );
        for name in ["__COMPAT_LAYER", "RUST_LOG", "WGPU_BACKEND", "Path"] {
            assert_eq!(get(name), None, "{name}");
        }
        assert_eq!(
            env.iter()
                .filter(|(n, _)| n.eq_ignore_ascii_case("path"))
                .count(),
            1
        );
    }

    #[test]
    fn the_block_ends_with_two_nuls() {
        let b = block(&vars(&[("A", "1"), ("B", "2")]));
        assert_eq!(String::from_utf16(&b).unwrap(), "A=1\0B=2\0\0");
        assert_eq!(block(&[]), [0, 0]);
    }
}
