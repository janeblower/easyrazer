//! The watchers: one SYSTEM process per user session, started by the service from its own
//! program, that report the secure desktop and elevated foreground windows. Only they are
//! believed: the tray helper runs as the user, and anything of the user's can get into it.
//!
//! The engine types only what the keys are while the console's watcher sees a secure desktop
//! or an elevated window, while it has not reported lately or is gone, or while the service's
//! own look at the session says it is locked or secure.

use crate::launch::{same_file, spawn_system};
use crate::observer::{HEARTBEAT, WATCH};
use crate::sys::{self, Child};
use crate::tray::Backoff;
use easyrazer_api::{Peer, Role};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

/// A watcher that has not reported for this long is taken as stuck.
const STALE: Duration = Duration::from_millis(3 * HEARTBEAT.as_millis() as u64);

/// After the foreground window or the desktop changes, keys type only themselves this long: a
/// macro running into a window that just came up must not reach it before the watcher can say
/// what the window is.
const SETTLE: Duration = Duration::from_millis(150);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What a watcher last reported, and when.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sight {
    pub session: u32,
    pub secure: bool,
    pub elevated: bool,
    pub at: Instant,
    /// When the foreground window or the desktop last changed, as the watcher saw it.
    pub since: Instant,
}

/// Whether the engine may type only what the keys are: unless the console's watcher reported
/// lately that the desktop is the user's own and its foreground window too, and the service's
/// own look agrees.
pub fn privileged(sight: Option<Sight>, now: Instant, secure: impl FnOnce() -> bool) -> bool {
    match sight {
        Some(s) if now.saturating_duration_since(s.at) <= STALE => {
            s.secure || s.elevated || secure()
        }
        _ => true,
    }
}

/// Whether the console may show the secure desktop: its watcher said so lately, or said nothing
/// lately. Key depth and codes are not shown meanwhile; an elevated window does not count, the
/// window itself being one.
pub fn secure_desktop(sight: Option<Sight>, now: Instant) -> bool {
    match sight {
        Some(s) if now.saturating_duration_since(s.at) <= STALE => s.secure,
        _ => true,
    }
}

/// `privileged` by the watcher alone, or the scene changed less than `SETTLE` ago: asked before
/// every output of the engine, so it looks at nothing but the last report.
pub fn unsettled(sight: Option<Sight>, now: Instant) -> bool {
    privileged(sight, now, || false)
        || sight.is_some_and(|s| now.saturating_duration_since(s.since) < SETTLE)
}

/// `peer` is the watcher this service started in its session: the process, and SYSTEM.
fn is_watcher(peer: &Peer, child: Option<u32>) -> bool {
    peer.role == Role::Watcher && child == Some(peer.pid) && peer.sid == sys::SYSTEM
}

#[derive(Default)]
struct Slot {
    child: Option<Child>,
    started: Option<Instant>,
    backoff: Backoff,
    restart_at: Option<Instant>,
    /// A start is under way: a second one would leave a watcher nobody listens to.
    spawning: bool,
}

impl Slot {
    fn pid(&self) -> Option<u32> {
        self.child.as_ref().filter(|c| c.alive()).map(|c| c.pid)
    }
}

pub struct Watchers {
    /// The service's own program; `None` when its directory is not protected.
    exe: Option<PathBuf>,
    slots: Mutex<HashMap<u32, Slot>>,
    /// By the watcher's PID.
    sights: Mutex<HashMap<u32, Sight>>,
    changed: OnceLock<Box<dyn Fn() + Send + Sync>>,
    stopping: AtomicBool,
}

impl Watchers {
    /// Watchers still running from an earlier service are ended: only one this service started
    /// is known to be its own.
    pub fn new(service_exe: &Path) -> Self {
        let exe = match crate::scm::check_location(service_exe) {
            Ok(_) => Some(service_exe.to_path_buf()),
            Err(e) => {
                error!("no watchers will be started, so keys type only themselves: {e}");
                None
            }
        };
        let watchers = Self {
            exe,
            slots: Mutex::default(),
            sights: Mutex::default(),
            changed: OnceLock::new(),
            stopping: AtomicBool::new(false),
        };
        watchers.end_strays();
        watchers
    }

    /// `changed` is called whenever a report or a watcher's end may change `privileged`.
    pub fn on_change(&self, changed: impl Fn() + Send + Sync + 'static) {
        let _ = self.changed.set(Box::new(changed));
    }

    fn changed(&self) {
        if let Some(changed) = self.changed.get() {
            changed();
        }
    }

    fn end_strays(&self) {
        let Some(exe) = &self.exe else { return };
        let name = exe.file_name().map(|n| n.to_string_lossy().into_owned());
        let Some(name) = name else { return };
        for session in sys::sessions()
            .unwrap_or_default()
            .into_iter()
            .filter(|&s| s != 0)
        {
            let Ok(processes) = sys::session_processes(session) else {
                continue;
            };
            let strays = processes.iter().filter(|p| {
                p.system
                    && p.name.eq_ignore_ascii_case(&name)
                    && sys::process_path(p.pid).is_ok_and(|path| same_file(&path, exe))
            });
            for p in strays {
                match sys::kill_process(p.pid) {
                    Ok(()) => info!("ended the watcher of session {session} (pid {})", p.pid),
                    Err(e) => error!("cannot end the watcher of session {session}: {e}"),
                }
            }
        }
    }

    fn child(&self, session: u32) -> Option<u32> {
        lock(&self.slots).get(&session).and_then(Slot::pid)
    }

    /// Starts the watcher of `session` unless it runs, if a user is logged on there.
    pub fn start_for(&self, session: u32) {
        if session == 0 || sys::user_token(session).is_err() {
            return;
        }
        if let Err(e) = self.start(session) {
            error!("no watcher for session {session}: {e}");
        }
    }

    /// Starts the watchers of everyone logged on now.
    pub fn start_all(&self) {
        for session in sys::sessions().unwrap_or_default() {
            self.start_for(session);
        }
    }

    fn start(&self, session: u32) -> Result<(), String> {
        let exe = self
            .exe
            .as_ref()
            .ok_or("the installation directory is not protected")?;
        {
            let mut slots = lock(&self.slots);
            let slot = slots.entry(session).or_default();
            if slot.spawning || slot.pid().is_some() {
                return Ok(());
            }
            slot.spawning = true;
            slot.started = Some(Instant::now());
            slot.restart_at = None;
        }
        let command = format!("\"{}\" {WATCH}", exe.display());
        let spawned = spawn_system(exe, session, &command);
        let mut slots = lock(&self.slots);
        let slot = slots.entry(session).or_default();
        slot.spawning = false;
        let child = spawned?;
        info!(
            "started the watcher of session {session} (pid {})",
            child.pid
        );
        slot.child = Some(child);
        Ok(())
    }

    /// Starts again a watcher that died, as long as its session has a user; each early death
    /// makes the wait longer. Typing stays plain meanwhile.
    pub fn supervise(&self) {
        if self.stopping.load(Ordering::Acquire) {
            return;
        }
        let now = Instant::now();
        let due: Vec<u32> = {
            let mut slots = lock(&self.slots);
            let mut due = Vec::new();
            for (&session, slot) in slots.iter_mut() {
                // A watcher that could not be started is tried again like one that died.
                if slot.spawning || slot.child.as_ref().is_some_and(Child::alive) {
                    continue;
                }
                let lived = slot
                    .started
                    .map_or(Duration::ZERO, |at| now.duration_since(at));
                let at = *slot
                    .restart_at
                    .get_or_insert_with(|| now + slot.backoff.after(lived));
                if now >= at {
                    due.push(session);
                }
            }
            due
        };
        for session in due {
            if sys::user_token(session).is_err() {
                lock(&self.slots).remove(&session);
                continue;
            }
            if let Err(e) = self.start(session) {
                error!("cannot start the watcher of session {session} again: {e}");
            }
        }
    }

    /// The session's user left.
    pub fn forget(&self, session: u32) {
        let slot = lock(&self.slots).remove(&session);
        if let Some(child) = slot.and_then(|s| s.child) {
            lock(&self.sights).remove(&child.pid);
            if child.alive() {
                let _ = sys::kill_process(child.pid);
            }
        }
        self.changed();
    }

    /// A report from `peer`; only the watcher this service started is heard.
    pub fn report(&self, peer: &Peer, secure: bool, elevated: bool, steady_ms: u32) {
        if !is_watcher(peer, self.child(peer.session)) {
            return;
        }
        let at = Instant::now();
        let steady = Duration::from_millis(steady_ms.into());
        let sight = Sight {
            session: peer.session,
            secure,
            elevated,
            at,
            since: at.checked_sub(steady).unwrap_or(at),
        };
        let old = lock(&self.sights).insert(peer.pid, sight);
        if old.is_none() {
            info!(
                "the watcher of session {} (pid {}) reports",
                peer.session, peer.pid
            );
        }
        if old.is_none_or(|o| (o.secure, o.elevated) != (secure, elevated)) {
            info!(
                "session {}: secure desktop {secure}, elevated window {elevated}",
                peer.session
            );
            self.changed();
        }
    }

    pub fn gone(&self, peer: &Peer) {
        if peer.role == Role::Watcher && lock(&self.sights).remove(&peer.pid).is_some() {
            info!("the watcher of session {} is gone", peer.session);
            self.changed();
        }
    }

    /// What the console's watcher last reported. Only a live watcher of this service is heard,
    /// and its report goes when its connection does.
    fn console_sight(&self) -> Option<Sight> {
        let console = sys::console_session()?;
        lock(&self.sights)
            .values()
            .filter(|s| s.session == console)
            .max_by_key(|s| s.at)
            .copied()
    }

    /// `unsettled` for the console now: cheap enough for every output of the engine.
    pub fn unsettled(&self) -> bool {
        unsettled(self.console_sight(), Instant::now())
    }

    /// `secure_desktop` for the console now.
    pub fn secure_desktop(&self) -> bool {
        secure_desktop(self.console_sight(), Instant::now())
    }

    /// Whether keys may now only type themselves; `secure` is the service's own look at the
    /// console, asked only if the watcher sees nothing.
    pub fn privileged(&self, secure: impl FnOnce() -> bool) -> bool {
        privileged(self.console_sight(), Instant::now(), secure)
    }

    /// The service stops: so do the watchers.
    pub fn quit_all(&self) {
        self.stopping.store(true, Ordering::Release);
        for (session, slot) in lock(&self.slots).drain() {
            if let Some(child) = slot.child.filter(Child::alive)
                && let Err(e) = sys::kill_process(child.pid)
            {
                error!("cannot end the watcher of session {session}: {e}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use easyrazer_api::Level;

    fn sight(secure: bool, elevated: bool, at: Instant) -> Option<Sight> {
        Some(Sight {
            session: 1,
            secure,
            elevated,
            at,
            since: at - Duration::from_secs(1),
        })
    }

    #[test]
    fn keys_type_only_themselves_right_after_the_scene_changes() {
        let now = Instant::now();
        let settled = sight(false, false, now);
        assert!(!unsettled(settled, now));
        let changed = |ago: u64| {
            settled.map(|s| Sight {
                since: now - Duration::from_millis(ago),
                ..s
            })
        };
        assert!(unsettled(changed(0), now), "a new window");
        assert!(unsettled(changed(149), now));
        assert!(!unsettled(changed(150), now), "settled");
        assert!(unsettled(sight(false, true, now), now), "elevated");
        assert!(unsettled(None, now), "no watcher");
        let stale = now - STALE - Duration::from_millis(1);
        assert!(unsettled(sight(false, false, stale), now), "stale");
        assert!(
            !privileged(changed(0), now, || false),
            "the settling is for the engine's outputs, not the logged mode"
        );
    }

    #[test]
    fn keys_type_freely_only_when_the_watcher_sees_the_users_own_desktop() {
        let now = Instant::now();
        let fresh = now - HEARTBEAT;
        let stale = now - STALE - Duration::from_millis(1);
        // (sight, the service's own look) -> plain typing
        let table = [
            (None, false, true),
            (sight(false, false, fresh), false, false),
            (sight(false, false, fresh), true, true),
            (sight(true, false, fresh), false, true),
            (sight(false, true, fresh), false, true),
            (sight(true, true, fresh), false, true),
            (sight(false, false, stale), false, true),
        ];
        for (i, (sight, secure, plain)) in table.into_iter().enumerate() {
            assert_eq!(privileged(sight, now, || secure), plain, "row {i}");
        }
    }

    #[test]
    fn depth_is_hidden_unless_the_watcher_lately_saw_the_users_desktop() {
        let now = Instant::now();
        let stale = now - STALE - Duration::from_millis(1);
        assert!(secure_desktop(None, now));
        assert!(secure_desktop(sight(true, false, now), now));
        assert!(secure_desktop(sight(false, false, stale), now));
        assert!(!secure_desktop(sight(false, false, now), now));
        assert!(!secure_desktop(sight(false, true, now), now), "the High window itself is elevated");
    }

    #[test]
    fn the_services_own_look_is_taken_only_when_the_watcher_sees_nothing() {
        let now = Instant::now();
        assert!(privileged(None, now, || panic!("no need to look")));
        assert!(privileged(sight(true, false, now), now, || panic!(
            "no need to look"
        )));
        assert!(privileged(sight(false, true, now), now, || panic!(
            "no need to look"
        )));
    }

    fn peer(role: Role, sid: &str, pid: u32) -> Peer {
        Peer {
            pid,
            level: Level::High,
            sid: sid.into(),
            session: 1,
            role,
        }
    }

    #[test]
    fn only_the_started_system_process_is_the_watcher() {
        assert!(is_watcher(&peer(Role::Watcher, sys::SYSTEM, 42), Some(42)));
        assert!(
            !is_watcher(&peer(Role::Watcher, sys::SYSTEM, 43), Some(42)),
            "another process"
        );
        assert!(
            !is_watcher(&peer(Role::Watcher, sys::SYSTEM, 42), None),
            "none started"
        );
        assert!(
            !is_watcher(&peer(Role::Watcher, "S-1-5-21-1", 42), Some(42)),
            "the user's token in the watcher's process"
        );
        assert!(!is_watcher(&peer(Role::Tray, sys::SYSTEM, 42), Some(42)));
    }
}
