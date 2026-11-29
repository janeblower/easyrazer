//! The tray helper: a process in each user's session that the service starts. The keyboard's
//! wheel and the focused window are only visible from there, and where the engine has no virtual
//! keyboard the helper types for it with `SendInput`.
//!
//! It gets the user's own token, Medium under UAC, and never a lowered copy: with UAC off Explorer
//! runs High and filters the tray icon of anything below it.
//!
//! The helper is as little trusted as any Medium process of the user. The service knows its own
//! child by PID, listens to nobody else, and takes from it nothing that types: it learns the
//! wheel notches of a keyboard, whether the focused window takes injected keys, and the user's
//! key repeat. What it types, the service decides.

use crate::desktop::Desktop;
use crate::launch::{allowed, same_file, spawn_in};
use crate::sys::{self, Child};
use easyrazer_api::dto::UnitInfo;
use easyrazer_api::{Helper, Peer, Role, Server, TrayCmd};
use easyrazer_backend::Backend;
use easyrazer_backend::{engine, wheel};
use razer_core::rapid::Output;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant};

/// The helper program, next to the service's in the installation directory.
const TRAY_EXE: &str = "easyrazer-tray.exe";

/// What marks a start by the service; started any other way the program only asks for one.
const RUN: &str = "--run";

/// A helper may be asked for no more often than this per session.
const START_EVERY: Duration = Duration::from_secs(2);

/// Wheel notches a helper may report per second, as many as a hand can turn a wheel.
const NOTCHES_PER_SECOND: f64 = 200.0;

/// How often the secure desktop is looked for, while keys go through the helper.
const WATCH: Duration = Duration::from_millis(250);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What one helper told, kept until its connection ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Report {
    /// Typed keys would be lost in the focused window.
    blocked: bool,
    repeat: Option<(u8, u8)>,
}

/// A bucket of wheel notches that fills at a fixed rate.
#[derive(Debug)]
struct Bucket {
    notches: f64,
    at: Instant,
}

impl Bucket {
    fn new(now: Instant) -> Self {
        Self {
            notches: NOTCHES_PER_SECOND,
            at: now,
        }
    }

    /// Takes `count` notches; false, and nothing taken, if there are not that many.
    fn take(&mut self, count: u32, now: Instant) -> bool {
        let gained = now.saturating_duration_since(self.at).as_secs_f64() * NOTCHES_PER_SECOND;
        self.notches = (self.notches + gained).min(NOTCHES_PER_SECOND);
        self.at = now;
        let count = f64::from(count);
        if self.notches < count {
            return false;
        }
        self.notches -= count;
        true
    }
}

/// The helper the service started in a session.
#[derive(Default)]
struct Slot {
    child: Option<Child>,
    started: Option<Instant>,
}

impl Slot {
    fn pid(&self) -> Option<u32> {
        self.child.as_ref().filter(|c| c.alive()).map(|c| c.pid)
    }
}

/// Whether typed keys would be lost: until the console's helper has said they would not be,
/// or while the secure desktop is up, which the helper cannot be trusted to report.
fn blocked(report: Option<Report>, secure: impl FnOnce() -> bool) -> bool {
    match report {
        Some(report) => report.blocked || secure(),
        None => true,
    }
}

/// `peer` is the helper this service started in its session: nothing but a process the service
/// itself started may speak for the helper.
fn is_helper(peer: &Peer, child: Option<u32>) -> bool {
    peer.role == Role::Tray && child == Some(peer.pid)
}

fn unit_info((id, unit): (u64, razer_core::hid::Unit)) -> UnitInfo {
    UnitInfo {
        id,
        pid: unit.spec.pid,
        container: unit.container,
    }
}

pub struct Trays {
    /// `None` when the installation directory is not protected: no helper is started then.
    exe: Option<PathBuf>,
    backend: Arc<Backend>,
    desktop: Arc<Desktop>,
    slots: Mutex<HashMap<u32, Slot>>,
    reports: Mutex<HashMap<u32, Report>>,
    /// The helper that was last given the wheel units: the console's, once it has reported.
    told: Mutex<Option<u32>>,
    units: Mutex<Vec<UnitInfo>>,
    notches: Mutex<Bucket>,
    /// What `Backend::set_input_blocked` was last given.
    blocked: Mutex<bool>,
    server: OnceLock<Weak<Server>>,
}

impl Trays {
    /// The helper is the program next to `service_exe`, which only administrators can replace;
    /// that is checked here, and helpers still running from an earlier service are taken over.
    pub fn new(service_exe: &Path, backend: Arc<Backend>, desktop: Arc<Desktop>) -> Arc<Self> {
        let exe = service_exe
            .parent()
            .unwrap_or(Path::new("."))
            .join(TRAY_EXE);
        let exe = match crate::scm::check_location(&exe) {
            Ok(_) => Some(exe),
            Err(e) => {
                error!("no tray helpers will be started: {e}");
                None
            }
        };
        let trays = Arc::new(Self {
            exe,
            backend,
            desktop,
            slots: Mutex::default(),
            reports: Mutex::default(),
            told: Mutex::default(),
            units: Mutex::default(),
            notches: Mutex::new(Bucket::new(Instant::now())),
            // Typing waits for the console's helper.
            blocked: Mutex::new(true),
            server: OnceLock::new(),
        });
        trays.adopt_running();
        trays
    }

    /// Hands the engine's typing and wheel to the helper, and starts watching the desktop.
    pub fn attach(self: &Arc<Self>, server: Weak<Server>) {
        let _ = self.server.set(server);
        let typing = Arc::downgrade(self);
        easyrazer_backend::fallback::relay_to(move |out| {
            if let Some(trays) = typing.upgrade() {
                trays.keys(out);
            }
        });
        let units = Arc::downgrade(self);
        wheel::observe(move |list| {
            if let Some(trays) = units.upgrade() {
                *lock(&trays.units) = list.into_iter().map(unit_info).collect();
                trays.send_units();
            }
        });
        let watching = Arc::downgrade(self);
        std::thread::spawn(move || {
            while let Some(trays) = watching.upgrade() {
                if lock(&trays.told).is_some() && trays.backend.driver_mode() {
                    trays.apply();
                }
                drop(trays);
                std::thread::sleep(WATCH);
            }
        });
    }

    fn adopt_running(&self) {
        let Some(exe) = &self.exe else { return };
        let Ok(sessions) = sys::sessions() else {
            return;
        };
        let mut slots = lock(&self.slots);
        for session in sessions.into_iter().filter(|&s| s != 0) {
            let Ok(processes) = sys::session_processes(session) else {
                continue;
            };
            let found = processes.iter().find(|p| {
                p.name.eq_ignore_ascii_case(TRAY_EXE)
                    && sys::process_path(p.pid).is_ok_and(|path| same_file(&path, exe))
            });
            if let Some(child) = found.and_then(|p| Child::adopt(p.pid).ok()) {
                info!("found the tray of session {session} (pid {})", child.pid);
                slots.entry(session).or_default().child = Some(child);
            }
        }
    }

    /// The live helper of `session`.
    fn child(&self, session: u32) -> Option<u32> {
        lock(&self.slots).get(&session).and_then(Slot::pid)
    }

    /// Starts the helper of `session` unless it runs: for a client that asked, if the client is
    /// the session's user.
    pub fn ensure(&self, peer: &Peer) -> Result<(), String> {
        let session = peer.session;
        let token =
            sys::user_token(session).map_err(|e| format!("no user in session {session}: {e}"))?;
        allowed(peer, &sys::token_user(&token).map_err(|e| e.to_string())?)?;
        self.start(session, &token)
    }

    /// Starts the helper of the user logged on in `session`, if the user wants one.
    pub fn start_for(&self, session: u32) {
        // A session without a user, such as the listener, is none to start anything for.
        let Ok(token) = sys::user_token(session) else {
            return;
        };
        let started = sys::token_user(&token)
            .map_err(|e| e.to_string())
            .and_then(|sid| {
                if !self.backend.tray_info(&sid).tray_autostart {
                    return Ok(());
                }
                self.start(session, &token)
            });
        if let Err(e) = started {
            info!("no tray helper for session {session}: {e}");
        }
    }

    /// Starts the helpers of everyone logged on now.
    pub fn start_all(&self) {
        for session in sys::sessions()
            .unwrap_or_default()
            .into_iter()
            .filter(|&s| s != 0)
        {
            if self.child(session).is_none() {
                self.start_for(session);
            }
        }
    }

    fn start(&self, session: u32, token: &std::os::windows::io::OwnedHandle) -> Result<(), String> {
        let exe = self
            .exe
            .as_ref()
            .ok_or("the installation directory is not protected")?;
        if session == 0 {
            return Err("no helper in session 0".into());
        }
        {
            let mut slots = lock(&self.slots);
            let slot = slots.entry(session).or_default();
            if slot.pid().is_some() {
                return Ok(());
            }
            let now = Instant::now();
            if slot
                .started
                .is_some_and(|at| now.duration_since(at) < START_EVERY)
            {
                return Err("a helper was just started".into());
            }
            slot.started = Some(now);
        }
        let command = format!("\"{}\" {RUN}", exe.display());
        let child = spawn_in(exe, token, None, &command)?;
        info!("started the tray of session {session} (pid {})", child.pid);
        lock(&self.slots).entry(session).or_default().child = Some(child);
        Ok(())
    }

    /// The session's user left: the helper went with it.
    pub fn forget(&self, session: u32) {
        let pid = lock(&self.slots)
            .remove(&session)
            .map(|slot| slot.child.map(|c| c.pid));
        if let Some(Some(pid)) = pid {
            lock(&self.reports).remove(&pid);
        }
        self.refresh();
    }

    /// A message from `peer`; only the helper the service started is heard.
    pub fn helper(&self, peer: &Peer, msg: Helper) {
        // Anyone may write these; saying so in the log would only let them fill it.
        if !is_helper(peer, self.child(peer.session)) {
            return;
        }
        let console = sys::console_session() == Some(peer.session);
        match msg {
            Helper::Focus { blocked } => self.report(peer.pid, |r| r.blocked = blocked),
            Helper::Repeat { delay, speed } => {
                self.report(peer.pid, |r| r.repeat = Some((delay.min(3), speed.min(31))));
            }
            Helper::Wheel { unit, notches } => {
                if console && notches != 0 && self.notches_allowed(notches) {
                    wheel::volume(unit, i16::from(notches));
                }
            }
        }
    }

    fn notches_allowed(&self, notches: i8) -> bool {
        lock(&self.notches).take(u32::from(notches.unsigned_abs()), Instant::now())
    }

    fn report(&self, pid: u32, update: impl FnOnce(&mut Report)) {
        {
            let mut reports = lock(&self.reports);
            if !reports.contains_key(&pid) {
                info!("the tray helper (pid {pid}) reports");
            }
            let report = reports.entry(pid).or_insert(Report {
                blocked: false,
                repeat: None,
            });
            update(report);
        }
        self.refresh();
    }

    pub fn gone(&self, peer: &Peer) {
        if peer.role == Role::Tray {
            lock(&self.reports).remove(&peer.pid);
            self.refresh();
        }
    }

    /// The helper of the console session that has reported, if any.
    fn console_helper(&self) -> Option<(u32, Report)> {
        let console = sys::console_session()?;
        let pid = self.child(console)?;
        lock(&self.reports).get(&pid).map(|r| (pid, *r))
    }

    /// Looks again at which helper the engine types and listens through, and whether keys may
    /// be typed at all.
    pub fn refresh(&self) {
        let helper = self.console_helper();
        let pid = helper.map(|(pid, _)| pid);
        let changed = std::mem::replace(&mut *lock(&self.told), pid) != pid;
        if changed && let Some((_, report)) = helper {
            if let Some((delay, speed)) = report.repeat {
                engine::set_repeat(u32::from(delay), u32::from(speed));
            }
            self.send_units();
        }
        self.apply();
    }

    /// Gives the engine the helper's word on the focused window, over the secure desktop's own.
    pub fn apply(&self) {
        let report = self.console_helper().map(|(_, report)| report);
        let now = blocked(report, || self.desktop.secure());
        let mut last = lock(&self.blocked);
        if std::mem::replace(&mut *last, now) != now {
            info!(
                "typing through the helper is {}",
                if now { "off" } else { "on" }
            );
            drop(last);
            self.backend.set_input_blocked(now);
        }
    }

    fn server(&self) -> Option<Arc<Server>> {
        self.server.get().and_then(Weak::upgrade)
    }

    /// Tells the console's helper which keyboards' wheel to watch.
    fn send_units(&self) {
        let Some(pid) = *lock(&self.told) else { return };
        let console = sys::console_session();
        let units = lock(&self.units).clone();
        if let Some(server) = self.server() {
            server.tell(|peer| {
                (peer.pid == pid && Some(peer.session) == console)
                    .then(|| TrayCmd::WheelUnits(units.clone()))
            });
        }
    }

    /// Types `out` through the console's helper.
    fn keys(&self, out: &[Output]) {
        let Some(pid) = *lock(&self.told) else { return };
        let console = sys::console_session();
        if let Some(server) = self.server() {
            server.tell(|peer| {
                (peer.pid == pid && Some(peer.session) == console)
                    .then(|| TrayCmd::Keys(out.to_vec()))
            });
        }
    }

    /// The service stops: so do the helpers.
    pub fn quit_all(&self) {
        if let Some(server) = self.server() {
            server.tell(|peer| (peer.role == Role::Tray).then_some(TrayCmd::Quit));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use easyrazer_api::Level;

    fn peer(role: Role, level: Level, pid: u32) -> Peer {
        Peer {
            pid,
            level,
            sid: "S-1-5-21-1".into(),
            session: 1,
            role,
        }
    }

    #[test]
    fn only_the_started_process_is_the_helper() {
        let helper = peer(Role::Tray, Level::Medium, 42);
        assert!(is_helper(&helper, Some(42)));
        assert!(!is_helper(&helper, Some(43)), "another process, same role");
        assert!(!is_helper(&helper, None), "no helper started");
        assert!(!is_helper(
            &peer(Role::Launcher, Level::Medium, 42),
            Some(42)
        ));
        // With UAC off the session, and so the helper, is High: the PID still decides.
        assert!(is_helper(&peer(Role::Tray, Level::High, 42), Some(42)));
    }

    #[test]
    fn typing_waits_for_the_helper_and_stops_for_the_secure_desktop() {
        let ok = Report {
            blocked: false,
            repeat: None,
        };
        assert!(blocked(None, || false), "no helper has reported");
        assert!(!blocked(Some(ok), || false));
        assert!(
            blocked(Some(ok), || true),
            "a helper that says all is well is not believed"
        );
        let refused = Report {
            blocked: true,
            ..ok
        };
        assert!(blocked(Some(refused), || false));
    }

    #[test]
    fn the_secure_desktop_is_looked_for_only_when_it_matters() {
        let refused = Report {
            blocked: true,
            repeat: None,
        };
        assert!(blocked(Some(refused), || panic!("no need to look")));
        assert!(blocked(None, || panic!("no need to look")));
    }

    #[test]
    fn a_helper_may_report_no_more_notches_than_a_hand_turns() {
        let start = Instant::now();
        let mut bucket = Bucket::new(start);
        assert!(bucket.take(200, start));
        assert!(!bucket.take(1, start), "drained");
        assert!(
            bucket.take(100, start + Duration::from_millis(500)),
            "half a second refills 100"
        );
        assert!(!bucket.take(10, start + Duration::from_millis(500)));
        let much_later = start + Duration::from_secs(60);
        assert!(
            !bucket.take(201, much_later),
            "the bucket never holds more than a second's worth"
        );
        assert!(bucket.take(200, much_later));
    }

    #[test]
    fn units_go_to_the_helper_by_pid_and_container() {
        let unit = razer_core::hid::Unit {
            spec: razer_core::devices::by_pid(0x0266).unwrap(),
            container: Some("{C}".into()),
        };
        let info = unit_info((3, unit));
        assert_eq!(
            (info.id, info.pid, info.container.as_deref()),
            (3, 0x0266, Some("{C}"))
        );
    }
}
