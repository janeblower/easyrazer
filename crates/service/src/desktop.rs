//! The service's own word on whether what is typed may be shown: only to a High client on the
//! console's desktop while it is unlocked and no secure desktop is up. A Medium process can
//! neither lock nor fake that: lock notices come from Windows, and the secure desktop's
//! programs run as SYSTEM from System32.

use crate::sessions::Sessions;
use easyrazer_api::{Level, Peer};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};
use windows_service::service::SessionChangeParam;

/// How long a look at the console's processes holds; the secure desktop may stay unseen this
/// long after it comes up.
const SCAN_HOLDS: Duration = Duration::from_millis(250);

/// The lock screen with Ctrl+Alt+Del, and UAC: both show the secure desktop.
const SECURE_UI: [&str; 2] = ["LogonUI.exe", "consent.exe"];

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What a session notice changed for the service.
pub struct Outcome {
    /// The session's user left: its window is gone.
    pub ended: bool,
    /// The keyboards should now stay in hardware mode, or leave it.
    pub parked: Option<bool>,
}

/// The watcher's word on the secure desktop; see `Desktop::watch_with`.
type Watcher = Box<dyn Fn() -> bool + Send + Sync>;

pub struct Desktop {
    sessions: Mutex<Sessions>,
    watcher: OnceLock<Watcher>,
    /// The console session and whether the secure desktop was up there, and when it was seen.
    scan: Mutex<Option<(Instant, u32, bool)>>,
}

impl Desktop {
    /// Starts from what Windows says of every session now: a service started after a logon or
    /// a lock gets no notice of it.
    pub fn new() -> Self {
        let mut sessions = Sessions::default();
        let mut known = crate::sys::sessions().unwrap_or_default();
        known.extend(crate::sys::console_session());
        for session in known.into_iter().filter(|&s| s != 0) {
            sessions.learn(session, crate::sys::session_state(session));
        }
        Self {
            sessions: Mutex::new(sessions),
            watcher: OnceLock::new(),
            scan: Mutex::default(),
        }
    }

    /// Also hides what is typed while `secure` says the console may show the secure desktop:
    /// the watcher sees the input desktop switch at once, the process scan up to 250 ms later.
    /// Set once.
    pub fn watch_with(&self, secure: impl Fn() -> bool + Send + Sync + 'static) {
        let _ = self.watcher.set(Box::new(secure));
    }

    /// Whether the keyboards should stay in hardware mode now.
    pub fn parked(&self) -> Option<bool> {
        lock(&self.sessions).parked(crate::sys::console_session())
    }

    pub fn session_changed(&self, change: &SessionChangeParam) -> Outcome {
        let session = change.notification.session_id;
        let mut sessions = lock(&self.sessions);
        let ended = sessions.apply(session, change.reason.into(), || {
            crate::sys::session_state(session)
        });
        // A notice of the console's session also asks for a fresh look at its processes.
        *lock(&self.scan) = None;
        Outcome {
            ended,
            parked: sessions.parked(crate::sys::console_session()),
        }
    }

    /// Whether `peer` may see what is typed now.
    pub fn sees_input(&self, peer: &Peer) -> bool {
        self.view()(peer)
    }

    /// Whether the console's desktop is locked or secure: injected keys do not reach it.
    pub fn secure(&self) -> bool {
        let Some(console) = crate::sys::console_session() else {
            return true;
        };
        lock(&self.sessions).locked(console) || self.secure_ui(console)
    }

    /// `sees_input` for many clients at one moment; the console's processes are looked at
    /// only if some client gets that far.
    pub fn view(&self) -> impl Fn(&Peer) -> bool + '_ {
        let console = crate::sys::console_session();
        let locked = console.is_some_and(|c| lock(&self.sessions).locked(c));
        let secure = OnceLock::new();
        move |peer| {
            sees_input(peer, console, locked)
                && !*secure.get_or_init(|| {
                    self.watcher.get().is_some_and(|w| w()) || console.is_none_or(|c| self.secure_ui(c))
                })
        }
    }

    /// Whether the secure desktop is up in `console`, looked at no more than every 250 ms.
    fn secure_ui(&self, console: u32) -> bool {
        if let Some((at, session, up)) = *lock(&self.scan)
            && session == console
            && at.elapsed() < SCAN_HOLDS
        {
            return up;
        }
        // Listing processes takes a while; requests and the event hub do not wait on it.
        let up = scan_secure_ui(console);
        *lock(&self.scan) = Some((Instant::now(), console, up));
        up
    }
}

/// A session whose processes cannot be listed, or a SYSTEM process of the secure desktop's
/// name whose path cannot be read, counts as the secure desktop.
fn scan_secure_ui(console: u32) -> bool {
    let Ok(system32) = easyrazer_backend::sys::windows_dir().map(|w| w.join("System32")) else {
        return true;
    };
    let Ok(processes) = crate::sys::session_processes(console) else {
        return true;
    };
    processes.iter().any(|p| {
        candidate(&p.name, p.system)
            && crate::sys::process_path(p.pid)
                .ok()
                .is_none_or(|path| secure_program(&path, &system32))
    })
}

fn candidate(name: &str, system: bool) -> bool {
    system && SECURE_UI.iter().any(|ui| ui.eq_ignore_ascii_case(name))
}

/// `path` is one of the secure desktop's programs in `system32`.
fn secure_program(path: &Path, system32: &Path) -> bool {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return false;
    };
    let name = name.to_string_lossy();
    same_path(dir, system32) && SECURE_UI.iter().any(|ui| ui.eq_ignore_ascii_case(&name))
}

fn same_path(a: &Path, b: &Path) -> bool {
    let normal = |p: &Path| -> PathBuf { p.components().collect() };
    normal(a)
        .to_string_lossy()
        .eq_ignore_ascii_case(&normal(b).to_string_lossy())
}

fn sees_input(peer: &Peer, console: Option<u32>, locked: bool) -> bool {
    peer.level >= Level::High && console == Some(peer.session) && !locked
}

#[cfg(test)]
mod tests {
    use super::*;
    use easyrazer_api::Role;

    fn peer(level: Level, session: u32) -> Peer {
        Peer {
            pid: 1,
            level,
            sid: "S-1-5-21-1".into(),
            session,
            role: Role::Window,
        }
    }

    #[test]
    fn input_is_seen_only_by_high_on_the_unlocked_console() {
        assert!(sees_input(&peer(Level::High, 1), Some(1), false));
        assert!(!sees_input(&peer(Level::Medium, 1), Some(1), false));
        assert!(!sees_input(&peer(Level::High, 2), Some(1), false));
        assert!(!sees_input(&peer(Level::High, 1), None, false));
        assert!(!sees_input(&peer(Level::High, 1), Some(1), true));
    }

    #[test]
    fn only_system_runs_the_secure_desktop() {
        assert!(candidate("LogonUI.exe", true));
        assert!(candidate("logonui.EXE", true));
        assert!(candidate("consent.exe", true));
        assert!(!candidate("consent.exe", false), "a user's own consent.exe");
        assert!(!candidate("explorer.exe", true));
    }

    #[test]
    fn the_secure_desktop_runs_from_system32() {
        let system32 = Path::new(r"C:\Windows\System32");
        assert!(secure_program(
            Path::new(r"C:\Windows\System32\LogonUI.exe"),
            system32
        ));
        assert!(secure_program(
            Path::new(r"c:\windows\system32\CONSENT.EXE"),
            system32
        ));
        assert!(!secure_program(
            Path::new(r"C:\Users\u\LogonUI.exe"),
            system32
        ));
        assert!(!secure_program(
            Path::new(r"C:\Windows\System32\cmd.exe"),
            system32
        ));
        assert!(!secure_program(
            Path::new(r"C:\Windows\System32\sub\consent.exe"),
            system32
        ));
    }
}
