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
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant};

/// `SECURITY_MANDATORY_HIGH_RID`.
const HIGH: u32 = 0x3000;

/// The window program, next to the service's in the installation directory.
const WINDOW_EXE: &str = "easyrazer.exe";

/// A window that dies at once must not be started again and again.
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

struct Window {
    child: Option<Child>,
    started: Instant,
}

/// The windows the service started, one per session.
pub struct Launcher {
    exe: PathBuf,
    windows: Mutex<HashMap<u32, Window>>,
    server: OnceLock<Weak<Server>>,
}

impl Launcher {
    /// The window program is the one next to `service_exe`, which only administrators can
    /// replace.
    pub fn new(service_exe: &Path) -> Self {
        Self {
            exe: window_exe(service_exe),
            windows: Mutex::default(),
            server: OnceLock::new(),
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

    pub fn open_window(&self, peer: &Peer, hidden: bool) -> Result<WindowOpened, String> {
        let session = peer.session;
        let token =
            sys::user_token(session).map_err(|e| format!("no user in session {session}: {e}"))?;
        let user = sys::token_user(&token).map_err(|e| e.to_string())?;
        allowed(peer, &user)?;
        let mut windows = lock(&self.windows);
        let now = Instant::now();
        let window = windows.get(&session);
        if let Some(pid) = window
            .and_then(|w| w.child.as_ref())
            .filter(|c| c.alive())
            .map(|c| c.pid)
        {
            if !hidden {
                self.activate(session, pid);
            }
            return Ok(WindowOpened { pid });
        }
        if window.is_some_and(|w| now.duration_since(w.started) < SPAWN_EVERY) {
            return Err("the window was just started; try again".into());
        }
        windows.insert(
            session,
            Window {
                child: None,
                started: now,
            },
        );
        let child = self.spawn(&token, hidden)?;
        let pid = child.pid;
        info!("opened the window in session {session} (pid {pid})");
        windows.insert(
            session,
            Window {
                child: Some(child),
                started: now,
            },
        );
        Ok(WindowOpened { pid })
    }

    fn spawn(
        &self,
        user: &std::os::windows::io::OwnedHandle,
        hidden: bool,
    ) -> Result<Child, String> {
        let token =
            sys::primary_at(user, HIGH).map_err(|e| format!("cannot raise the token: {e}"))?;
        let user_vars = sys::user_environment(user).map_err(|e| format!("no environment: {e}"))?;
        let machine: Vec<_> = std::env::vars().collect();
        let block = block(&environment(&user_vars, &machine));
        let dir = self.exe.parent().unwrap_or(Path::new("."));
        sys::spawn_as(
            &token,
            &self.exe,
            &command_line(&self.exe, hidden),
            &block,
            dir,
        )
        .map_err(|e| format!("cannot start {}: {e}", self.exe.display()))
    }

    fn activate(&self, session: u32, pid: u32) {
        if let Some(server) = self.server.get().and_then(Weak::upgrade) {
            server.deliver(|peer, _| ours(peer, session, pid).then_some(Event::Activate));
        }
    }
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
fn allowed(peer: &Peer, session_user: &str) -> Result<(), String> {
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

/// The only command lines the service starts the window with.
fn command_line(exe: &Path, hidden: bool) -> String {
    let tray = if hidden { " --tray" } else { "" };
    format!("\"{}\" --window{tray}", exe.display())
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

    #[test]
    fn the_window_is_the_program_next_to_the_service() {
        let exe = window_exe(Path::new(
            r"C:\Program Files\EasyRazer\easyrazer-service.exe",
        ));
        assert_eq!(exe, Path::new(r"C:\Program Files\EasyRazer\easyrazer.exe"));
        assert_eq!(
            command_line(&exe, false),
            r#""C:\Program Files\EasyRazer\easyrazer.exe" --window"#
        );
        assert_eq!(
            command_line(&exe, true),
            r#""C:\Program Files\EasyRazer\easyrazer.exe" --window --tray"#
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
