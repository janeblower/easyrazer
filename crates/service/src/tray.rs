//! The tray helper: a process in each user's session that the service starts. The keyboard's
//! wheel and the focused window are only visible from there, and where the engine has no virtual
//! keyboard the helper types for it with `SendInput`.
//!
//! It gets the user's own token, Medium under UAC, and never a lowered copy: with UAC off Explorer
//! runs High and filters the tray icon of anything below it.
//!
//! The helper is as little trusted as any Medium process of the user. The service knows its own
//! child by PID, listens to nobody else, and takes from it nothing that types: it learns the
//! wheel notches of a keyboard and the user's key repeat. What it types, the service decides,
//! and whether the focused window may be typed into it learns from its watcher (`watch.rs`).

use crate::desktop::Desktop;
use crate::launch::{allowed, same_file, spawn_in};
use crate::sys::{self, Child};
use crate::watch::Watchers;
use easyrazer_api::dto::UnitInfo;
use easyrazer_api::{Helper, Peer, Role, Server, TrayCmd};
use easyrazer_backend::Backend;
use easyrazer_backend::fallback::{Held, releases_only};
use easyrazer_backend::{engine, wheel};
use razer_core::rapid::Output;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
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

/// A helper that died is started again after this, then after twice as long each time it
/// dies young, up to the longest; one that lived `STABLE` starts over.
const RESTART_FIRST: Duration = Duration::from_secs(1);
const RESTART_LONGEST: Duration = Duration::from_secs(60);
const STABLE: Duration = Duration::from_secs(300);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What one helper told, kept until its connection ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Report {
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

/// How long to wait before starting a helper that died again.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Backoff {
    delay: Duration,
}

impl Backoff {
    /// The wait after a helper that lived `lived`.
    pub(crate) fn after(&mut self, lived: Duration) -> Duration {
        self.delay = if lived >= STABLE || self.delay.is_zero() {
            RESTART_FIRST
        } else {
            (self.delay * 2).min(RESTART_LONGEST)
        };
        self.delay
    }
}

/// What the helpers type down, so that nothing stays pressed when the typing moves on.
#[derive(Default)]
struct Typing {
    /// The presses handed to the console's helper and not released since.
    held: Held,
    /// Releases for presses whose helper died, for the next one to type first: Windows does not
    /// release what a process injected when the process ends.
    pending: Vec<Output>,
}

impl Typing {
    /// The typing leaves its helper: what it holds comes up through `reach`, which says whether
    /// the old helper took it, or else through the next helper.
    fn leave(&mut self, reach: impl FnOnce(&[Output]) -> bool) {
        let releases = self.held.release();
        if !releases.is_empty() && !reach(&releases) {
            self.pending.extend(releases);
        }
    }

    /// The releases a new helper types first, if `reach` says it took them.
    fn flush(&mut self, reach: impl FnOnce(&[Output]) -> bool) {
        if !self.pending.is_empty() && reach(&self.pending) {
            self.pending.clear();
        }
    }
}

/// The helper the service started in a session.
#[derive(Default)]
struct Slot {
    child: Option<Child>,
    started: Option<Instant>,
    /// The user ended it with Quit: it stays ended until asked for again.
    intentional: bool,
    backoff: Backoff,
    /// When the dead helper is due to be started again.
    restart_at: Option<Instant>,
}

impl Slot {
    fn pid(&self) -> Option<u32> {
        self.child.as_ref().filter(|c| c.alive()).map(|c| c.pid)
    }
}

/// What the engine may type, and how.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Modes {
    /// Each key types only itself, on any path.
    plain: bool,
    /// Typing through the helper would be lost or unsafe: without a virtual keyboard the
    /// firmware types.
    blocked: bool,
}

/// In a privileged context the virtual keyboard types plainly and the helper not at all: its
/// `SendInput` would not reach there, and it would learn what is typed. Without a helper of
/// the console nobody types for the engine but the virtual keyboard.
fn modes(privileged: bool, helper: bool) -> Modes {
    Modes {
        plain: privileged,
        blocked: privileged || !helper,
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
    watchers: Arc<Watchers>,
    slots: Mutex<HashMap<u32, Slot>>,
    reports: Mutex<HashMap<u32, Report>>,
    /// The helper that was last given the wheel units: the console's, once it has reported.
    told: Mutex<Option<u32>>,
    units: Mutex<Vec<UnitInfo>>,
    /// Per session, so a helper in one cannot use up the notches of another.
    notches: Mutex<HashMap<u32, Bucket>>,
    typing: Mutex<Typing>,
    /// The service is stopping: helpers that end are not started again.
    stopping: AtomicBool,
    /// What `Backend::set_plain` and `set_input_blocked` were last given.
    modes: Mutex<Modes>,
    server: OnceLock<Weak<Server>>,
}

impl Trays {
    /// The helper is the program next to `service_exe`, which only administrators can replace;
    /// that is checked here, and helpers still running from an earlier service are ended: the new
    /// service starts its own, which it knows to be the program it started.
    pub fn new(
        service_exe: &Path,
        backend: Arc<Backend>,
        desktop: Arc<Desktop>,
        watchers: Arc<Watchers>,
    ) -> Arc<Self> {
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
        // Until the console's watcher reports, nothing is known to be the user's own.
        let start = modes(true, false);
        backend.set_plain(start.plain);
        let trays = Arc::new(Self {
            exe,
            backend,
            desktop,
            watchers,
            slots: Mutex::default(),
            reports: Mutex::default(),
            told: Mutex::default(),
            units: Mutex::default(),
            notches: Mutex::default(),
            typing: Mutex::default(),
            stopping: AtomicBool::new(false),
            modes: Mutex::new(start),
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
        let guard = Arc::downgrade(&self.watchers);
        self.backend
            .plain_while(move || guard.upgrade().is_none_or(|w| w.unsettled()));
        let changed = Arc::downgrade(self);
        self.watchers.on_change(move || {
            if let Some(trays) = changed.upgrade() {
                trays.apply();
            }
        });
        let watching = Arc::downgrade(self);
        std::thread::spawn(move || {
            while let Some(trays) = watching.upgrade() {
                // A watcher that stops reporting, and the service's own look, are noticed here.
                if trays.backend.driver_mode() {
                    trays.apply();
                }
                trays.supervise();
                trays.watchers.supervise();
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
        for session in sessions.into_iter().filter(|&s| s != 0) {
            let Ok(processes) = sys::session_processes(session) else {
                continue;
            };
            let found = processes.iter().find(|p| {
                p.name.eq_ignore_ascii_case(TRAY_EXE)
                    && sys::process_path(p.pid).is_ok_and(|path| same_file(&path, exe))
            });
            // Any user may have started it by hand, and could have got into it since.
            if let Some(p) = found {
                match sys::kill_process(p.pid) {
                    Ok(()) => info!("ended the tray of session {session} (pid {})", p.pid),
                    Err(e) => error!("cannot end the tray of session {session}: {e}"),
                }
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
        self.start(session, &token, true)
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
                self.start(session, &token, true)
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

    /// `asked`: a client or a logon wants the helper, so it may start after a Quit and is not
    /// started twice in a row; otherwise it is the restart of one that died.
    fn start(
        &self,
        session: u32,
        token: &std::os::windows::io::OwnedHandle,
        asked: bool,
    ) -> Result<(), String> {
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
            if asked
                && slot
                    .started
                    .is_some_and(|at| now.duration_since(at) < START_EVERY)
            {
                return Err("a helper was just started".into());
            }
            if asked {
                slot.intentional = false;
            }
            slot.started = Some(now);
            slot.restart_at = None;
        }
        let command = format!("\"{}\" {RUN}", exe.display());
        let child = spawn_in(exe, token, None, &command)?;
        info!("started the tray of session {session} (pid {})", child.pid);
        lock(&self.slots).entry(session).or_default().child = Some(child);
        Ok(())
    }

    /// Starts again a helper that died, unless its user ended it, as long as the session has a
    /// user; each death makes the wait longer.
    fn supervise(&self) {
        if self.stopping.load(Ordering::Acquire) {
            return;
        }
        let now = Instant::now();
        let due: Vec<u32> = {
            let mut slots = lock(&self.slots);
            let mut due = Vec::new();
            for (&session, slot) in slots.iter_mut() {
                let Some(child) = &slot.child else { continue };
                if child.alive() {
                    continue;
                }
                if slot.intentional {
                    slot.child = None;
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
            match sys::user_token(session) {
                Ok(token) => {
                    if let Err(e) = self.start(session, &token, false) {
                        info!("cannot start the tray of session {session} again: {e}");
                    }
                }
                Err(_) => {
                    lock(&self.slots).remove(&session);
                }
            }
        }
    }

    /// The helper ends on purpose: `peer` must be the one the service started.
    pub fn quit(&self, peer: &Peer) -> Result<(), String> {
        if !is_helper(peer, self.child(peer.session)) {
            return Err(easyrazer_api::ACCESS_DENIED.into());
        }
        if let Some(slot) = lock(&self.slots).get_mut(&peer.session) {
            slot.intentional = true;
        }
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
        lock(&self.notches).remove(&session);
        self.refresh();
    }

    /// A message from `peer`; only the helper and the watcher the service started are heard,
    /// each about its own.
    pub fn helper(&self, peer: &Peer, msg: Helper) {
        if let Helper::Desktop {
            secure,
            elevated,
            steady_ms,
        } = msg
        {
            self.watchers.report(peer, secure, elevated, steady_ms);
            return;
        }
        // Anyone may write these; saying so in the log would only let them fill it.
        if !is_helper(peer, self.child(peer.session)) {
            return;
        }
        let console = sys::console_session() == Some(peer.session);
        match msg {
            Helper::Desktop { .. } => {}
            Helper::Repeat { delay, speed } => {
                self.report(peer.pid, |r| r.repeat = Some((delay.min(3), speed.min(31))));
            }
            Helper::Wheel { unit, notches } => {
                // However many it claims, a report carries so many, and that is what is counted.
                let notches = notches.clamp(-(wheel::MAX_NOTCHES as i8), wheel::MAX_NOTCHES as i8);
                // Volume keys are no key of the keyboard's own: none where only those type.
                if console
                    && notches != 0
                    && !self.unsafe_now()
                    && self.notches_allowed(peer.session, notches)
                {
                    wheel::volume(unit, i16::from(notches));
                }
            }
        }
    }

    fn notches_allowed(&self, session: u32, notches: i8) -> bool {
        let now = Instant::now();
        lock(&self.notches)
            .entry(session)
            .or_insert_with(|| Bucket::new(now))
            .take(u32::from(notches.unsigned_abs()), now)
    }

    fn report(&self, pid: u32, update: impl FnOnce(&mut Report)) {
        {
            let mut reports = lock(&self.reports);
            if !reports.contains_key(&pid) {
                info!("the tray helper (pid {pid}) reports");
            }
            let report = reports.entry(pid).or_insert(Report { repeat: None });
            update(report);
        }
        self.refresh();
    }

    pub fn gone(&self, peer: &Peer) {
        self.watchers.gone(peer);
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
        let old = std::mem::replace(&mut *lock(&self.told), pid);
        // The user's own key repeat, as the current helper last said; none without one.
        engine::set_repeat(
            helper
                .and_then(|(_, report)| report.repeat)
                .map(|(delay, speed)| (u32::from(delay), u32::from(speed))),
        );
        if old != pid {
            self.hand_over(old);
            if pid.is_some() {
                self.send_units();
            }
        }
        if let Some(pid) = pid {
            self.flush(pid);
        }
        self.apply();
    }

    /// The typing goes to another helper or none: what the old one holds down comes up first, by
    /// it if it is still there, else by the next.
    fn hand_over(&self, old: Option<u32>) {
        lock(&self.typing).leave(|releases| {
            old.is_some_and(|old| self.tell_pid(old, None, TrayCmd::Keys(releases.to_vec())) > 0)
        });
    }

    /// Types the releases waiting for a helper through `pid`.
    fn flush(&self, pid: u32) {
        let session = sys::console_session();
        lock(&self.typing)
            .flush(|releases| self.tell_pid(pid, session, TrayCmd::Keys(releases.to_vec())) > 0);
    }

    /// Queues `cmd` for the helper `pid`, in `session` if one is named; how many it reached.
    fn tell_pid(&self, pid: u32, session: Option<u32>, cmd: TrayCmd) -> usize {
        let Some(server) = self.server() else {
            return 0;
        };
        server.tell(|peer| {
            let here = session.is_none_or(|s| s == peer.session);
            (peer.role == Role::Tray && peer.pid == pid && here).then(|| cmd.clone())
        })
    }

    /// Whether keys may now only type themselves, by the watcher and the service's own look.
    fn privileged(&self) -> bool {
        self.watchers.privileged(|| self.desktop.secure())
    }

    /// `privileged`, or the foreground just changed: what holds for each output right now.
    fn unsafe_now(&self) -> bool {
        self.watchers.unsettled() || self.desktop.secure()
    }

    /// Tells the engine what it may type, by the watcher's word and the console's helper.
    pub fn apply(&self) {
        let now = modes(self.privileged(), self.console_helper().is_some());
        let mut last = lock(&self.modes);
        let old = std::mem::replace(&mut *last, now);
        // Plain typing starts before and ends after any other change.
        if now.plain && !old.plain {
            info!("keys type only themselves");
            self.backend.set_plain(true);
        }
        if now.blocked != old.blocked {
            info!(
                "typing through the helper is {}",
                if now.blocked { "off" } else { "on" }
            );
            self.backend.set_input_blocked(now.blocked);
        }
        if !now.plain && old.plain {
            info!("keys type as set");
            self.backend.set_plain(false);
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

    /// Types `out` through the console's helper. Over the secure desktop or an elevated window
    /// only releases go: the presses would be lost there, or land in a window the user did not
    /// choose, and the helper would learn what is typed.
    fn keys(&self, out: &[Output]) {
        let Some(pid) = *lock(&self.told) else { return };
        let presses = out.iter().any(|o| releases_only(&[*o]).is_empty());
        let out = if presses && self.unsafe_now() {
            releases_only(out)
        } else {
            out.to_vec()
        };
        if out.is_empty() {
            return;
        }
        let mut typing = lock(&self.typing);
        let session = sys::console_session();
        if self.tell_pid(pid, session, TrayCmd::Keys(out.clone())) > 0 {
            typing.held.track(&out);
        }
    }

    /// The service stops: so do the helpers.
    pub fn quit_all(&self) {
        self.stopping.store(true, Ordering::Release);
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
    fn privileged_contexts_type_plainly_through_the_driver_and_not_through_the_helper() {
        // (privileged, console helper) -> (plain, blocked)
        let table = [
            (false, true, false, false),
            (false, false, false, true),
            (true, true, true, true),
            (true, false, true, true),
        ];
        for (privileged, helper, plain, blocked) in table {
            assert_eq!(
                modes(privileged, helper),
                Modes { plain, blocked },
                "{privileged} {helper}"
            );
        }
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

    fn key(key: u8, down: bool) -> Output {
        Output::Key { key, down }
    }

    #[test]
    fn a_helper_that_is_still_there_releases_what_it_holds() {
        let mut typing = Typing::default();
        typing
            .held
            .track(&[key(31, true), key(32, true), key(32, false)]);
        let mut sent = Vec::new();
        typing.leave(|releases| {
            sent.extend_from_slice(releases);
            true
        });
        assert_eq!(sent, [key(31, false)]);
        assert!(typing.pending.is_empty());
        assert!(typing.held.is_empty());
    }

    #[test]
    fn a_dead_helpers_keys_come_up_through_the_next_one_first() {
        let mut typing = Typing::default();
        typing.held.track(&[key(31, true)]);
        typing.leave(|_| false);
        assert_eq!(typing.pending, [key(31, false)]);
        // The next helper is not reached yet: the releases wait.
        typing.flush(|_| false);
        assert_eq!(typing.pending, [key(31, false)]);
        let mut sent = Vec::new();
        typing.flush(|releases| {
            sent.extend_from_slice(releases);
            true
        });
        assert_eq!(sent, [key(31, false)]);
        assert!(typing.pending.is_empty());
        typing.flush(|_| panic!("nothing waits"));
    }

    #[test]
    fn nothing_held_nothing_sent() {
        let mut typing = Typing::default();
        typing.leave(|_| panic!("nothing is held"));
        assert!(typing.pending.is_empty());
    }

    #[test]
    fn a_helper_that_dies_young_is_started_later_each_time() {
        let mut backoff = Backoff::default();
        let young = Duration::from_secs(2);
        let waits: Vec<_> = (0..9).map(|_| backoff.after(young).as_secs()).collect();
        assert_eq!(waits, [1, 2, 4, 8, 16, 32, 60, 60, 60]);
        assert_eq!(
            backoff.after(Duration::from_secs(301)),
            RESTART_FIRST,
            "it lived"
        );
        assert_eq!(backoff.after(young).as_secs(), 2);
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
