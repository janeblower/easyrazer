//! In driver mode the firmware reports the volume wheel as a mouse wheel on MI_02.
//! A low-level hook swallows those notches and sends volume keys instead.
//!
//! The hook cannot tell devices apart, but Raw Input can, and Windows queues the
//! `WM_INPUT` of a wheel notch before it calls the hook for it (checked on hardware).
//!
//! A hook only sees the desktop of the session it runs in, so the service, which runs in session 0,
//! hosts none: it tells the tray helper of the console session which keyboards to watch
//! ([`observe`]), and the helper reports the turns back ([`on_turn`], [`volume`]).

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use razer_core::hid::{self, Unit};
use razer_core::rapid::Media;
use windows_sys::Win32::UI::WindowsAndMessaging::WHEEL_DELTA;

use crate::engine;
use crate::sys::{self, WheelEvents};

/// A queued notch older than this lost its hook call to another hook that swallowed it.
const STALE: Duration = Duration::from_millis(100);

/// The keyboards whose wheel is handled. Windows keeps one Raw Input target per usage and
/// process, and the hook sees every notch, so all keyboards share one window and one hook.
#[derive(Default)]
struct Registry {
    units: Vec<(u64, Unit)>,
    next: u64,
    /// Which unit each Raw Input device belongs to; resolving one takes CfgMgr calls.
    owners: HashMap<isize, Option<u64>>,
    /// Wheel notches Raw Input saw, oldest first: when, and the unit that sent it.
    seen: VecDeque<(Instant, Option<u64>)>,
}

impl Registry {
    fn add(&mut self, unit: Unit) -> u64 {
        self.next += 1;
        self.units.push((self.next, unit));
        self.owners.clear();
        self.next
    }

    fn remove(&mut self, id: u64) {
        self.units.retain(|(i, _)| *i != id);
        self.owners.clear();
    }

    fn replace(&mut self, units: Vec<(u64, Unit)>) {
        self.units = units;
        self.owners.clear();
        self.seen.clear();
    }

    fn owner(&self, pid: u16, container: Option<&str>) -> Option<u64> {
        self.units.iter().find(|(_, u)| u.owns(pid, container)).map(|(i, _)| *i)
    }

    /// Takes the unit of the oldest notch that is not stale.
    fn take(&mut self) -> Option<u64> {
        while self.seen.front().is_some_and(|(at, _)| at.elapsed() > STALE) {
            self.seen.pop_front();
        }
        self.seen.pop_front().and_then(|(_, owner)| owner)
    }
}

static REGISTRY: LazyLock<Mutex<Registry>> = LazyLock::new(Mutex::default);
/// Held across a unit joining or leaving, so a new thread never starts while the old one still owns Raw Input.
static THREAD: Mutex<Option<(u32, JoinHandle<()>)>> = Mutex::new(None);
/// Off: the hook and Raw Input stay uninstalled, so Windows does not call us for every mouse event.
static ENABLED: AtomicBool = AtomicBool::new(true);
/// The hook only queues volume keys here: waiting for the keyboard's lock in it would run it
/// past the time Windows allows a hook, and Windows then removes it.
static VOLUME: Mutex<Option<Sender<(u64, i16)>>> = Mutex::new(None);
/// Whether this process runs the hook; the service does not.
static HOSTED: AtomicBool = AtomicBool::new(true);

/// What happens to a wheel turn, given the unit's number and the signed notches. Without one the
/// turn becomes volume keys typed by this process.
type OnTurn = Arc<dyn Fn(u64, i16) + Send + Sync>;
type Observer = Arc<dyn Fn(Vec<(u64, Unit)>) + Send + Sync>;

static ON_TURN: Mutex<Option<OnTurn>> = Mutex::new(None);
static OBSERVER: Mutex<Option<Observer>> = Mutex::new(None);

fn registry() -> MutexGuard<'static, Registry> {
    REGISTRY.lock().unwrap_or_else(|e| e.into_inner())
}

/// Turns the wheel handling on or off, also while keyboards are running.
pub fn set_enabled(on: bool) {
    let mut thread = THREAD.lock().unwrap_or_else(|e| e.into_inner());
    ENABLED.store(on, Ordering::SeqCst);
    sync(&mut thread);
    drop(thread);
    notify();
}

/// Makes this process leave the hook to another one: the units are only kept, and reported to
/// `observer` whenever they or the setting change.
pub fn observe(observer: impl Fn(Vec<(u64, Unit)>) + Send + Sync + 'static) {
    HOSTED.store(false, Ordering::SeqCst);
    *OBSERVER.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(observer));
}

/// Where the turns of the hook go instead of the volume keys.
pub fn on_turn(handler: impl Fn(u64, i16) + Send + Sync + 'static) {
    *ON_TURN.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(handler));
}

/// The keyboards to watch, as another process that keeps the engine knows them, with its
/// numbers; the hook runs while there are any.
pub fn watch(units: Vec<(u64, Unit)>) {
    let mut thread = THREAD.lock().unwrap_or_else(|e| e.into_inner());
    registry().replace(units);
    sync(&mut thread);
}

/// The units whose wheel is handled now, none while the setting is off.
fn active() -> Vec<(u64, Unit)> {
    if ENABLED.load(Ordering::SeqCst) { registry().units.clone() } else { Vec::new() }
}

fn notify() {
    let observer = OBSERVER.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(observer) = observer {
        observer(active());
    }
}

/// The most notches one report may carry.
pub const MAX_NOTCHES: i16 = 16;

/// Types the volume keys for a wheel turn a helper reported for `unit`, if that unit is watched.
pub fn volume(unit: u64, notches: i16) -> bool {
    if !ENABLED.load(Ordering::SeqCst) || !registry().units.iter().any(|(i, _)| *i == unit) {
        return false;
    }
    send_volume(notches);
    true
}

fn send_volume(notches: i16) {
    let media = if notches > 0 { Media::VolumeUp } else { Media::VolumeDown };
    for _ in 0..notches.unsigned_abs().min(MAX_NOTCHES as u16) {
        engine::send_media(media);
    }
}

/// Starts or stops the hook thread so that it runs exactly while it is enabled and a unit needs it.
fn sync(thread: &mut Option<(u32, JoinHandle<()>)>) {
    // The thread ends by itself when the hook or Raw Input could not be installed.
    if thread.as_ref().is_some_and(|(_, join)| join.is_finished())
        && let Some((_, join)) = thread.take()
    {
        let _ = join.join();
        eprintln!("the wheel hook thread exited: could not install the hook or Raw Input");
    }
    let want = HOSTED.load(Ordering::SeqCst) && ENABLED.load(Ordering::SeqCst) && !registry().units.is_empty();
    if want && thread.is_none() {
        let (tx, rx) = std::sync::mpsc::channel();
        let join = std::thread::spawn(move || {
            // A thread has no message queue until it first asks for one; without it a WM_QUIT
            // posted before `run_wheel` gets there fails and the join in `sync` would never return.
            let _ = tx.send(sys::start_message_queue());
            let _boost = sys::ThreadBoost::apply();
            let (volume, queue) = std::sync::mpsc::channel();
            let sender = std::thread::spawn(move || queue.iter().for_each(|(unit, notches)| turned(unit, notches)));
            *VOLUME.lock().unwrap_or_else(|e| e.into_inner()) = Some(volume);
            sys::run_wheel(WheelEvents { notch: record, turn });
            *VOLUME.lock().unwrap_or_else(|e| e.into_inner()) = None;
            let _ = sender.join();
        });
        *thread = Some((rx.recv().unwrap_or(0), join));
    } else if !want && let Some((tid, join)) = thread.take() {
        // Posted before the loop starts it stays queued, so the loop still sees it. It can only
        // fail once the thread has exited, which the join below then returns from at once.
        sys::quit_thread(tid);
        let _ = join.join();
        registry().seen.clear();
    }
}

/// One keyboard's share of the wheel handling; the last one dropped stops it.
pub struct Wheel {
    id: u64,
}

impl Wheel {
    pub fn start(unit: &Unit) -> Self {
        let mut thread = THREAD.lock().unwrap_or_else(|e| e.into_inner());
        let id = registry().add(unit.clone());
        sync(&mut thread);
        drop(thread);
        notify();
        Self { id }
    }
}

impl Drop for Wheel {
    fn drop(&mut self) {
        let mut thread = THREAD.lock().unwrap_or_else(|e| e.into_inner());
        registry().remove(self.id);
        sync(&mut thread);
        drop(thread);
        notify();
    }
}

/// Queues a wheel notch from Raw Input with its source.
fn record(device: isize) {
    let mut r = registry();
    let owner = match r.owners.get(&device) {
        Some(o) => *o,
        None => {
            let o = identify(device).and_then(|(pid, container)| r.owner(pid, container.as_deref()));
            r.owners.insert(device, o);
            o
        }
    };
    r.seen.push_back((Instant::now(), owner));
}

/// Raw Input names are device interface paths, so they resolve to a container like hidapi's.
fn identify(device: isize) -> Option<(u16, Option<String>)> {
    let name = sys::raw_input_device_name(device)?;
    let upper = name.to_uppercase();
    let rest = upper.split_once("VID_1532&PID_")?.1;
    let pid = u16::from_str_radix(rest.get(..4)?, 16).ok()?;
    if !rest[4..].starts_with("&MI_02") {
        return None;
    }
    let path = std::ffi::CString::new(name).ok()?;
    Some((pid, hid::container_id(&path)))
}

/// Swallows a wheel turn from a registered keyboard and passes it on.
fn turn(delta: i16) -> bool {
    let Some(unit) = from_keyboard() else { return false };
    if let Some(volume) = VOLUME.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        let _ = volume.send((unit, notches(delta)));
    }
    true
}

/// A turn of `delta` as signed notches: one at least, however fine the wheel, and no more than
/// a report may carry.
fn notches(delta: i16) -> i16 {
    let count = i16::try_from(delta.unsigned_abs() / WHEEL_DELTA as u16).unwrap_or(MAX_NOTCHES).clamp(1, MAX_NOTCHES);
    if delta > 0 { count } else { -count }
}

fn turned(unit: u64, notches: i16) {
    let handler = ON_TURN.lock().unwrap_or_else(|e| e.into_inner()).clone();
    match handler {
        Some(handler) => handler(unit, notches),
        None => send_volume(notches),
    }
}

/// The unit the notch the hook is handling came from, if it is a registered keyboard.
fn from_keyboard() -> Option<u64> {
    if sys::drain_raw_input() { registry().take() } else { None }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(container: &str) -> Unit {
        Unit { spec: razer_core::devices::by_pid(0x0266).unwrap(), container: Some(container.into()) }
    }

    /// Wheel::start and drop share one global thread, so these tests must not overlap.
    static SERIAL: Mutex<()> = Mutex::new(());

    #[test]
    fn dropping_right_after_start_does_not_hang() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for _ in 0..200 {
                drop(Wheel::start(&unit("A")));
            }
            let _ = tx.send(());
        });
        assert!(rx.recv_timeout(Duration::from_secs(20)).is_ok(), "an early drop never stopped the thread");
    }

    #[test]
    fn units_share_one_thread() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let a = Wheel::start(&unit("A"));
        let tid = THREAD.lock().unwrap().as_ref().map(|(t, _)| *t);
        let b = Wheel::start(&unit("B"));
        assert_eq!(THREAD.lock().unwrap().as_ref().map(|(t, _)| *t), tid);
        drop(a);
        assert!(THREAD.lock().unwrap().is_some(), "B still needs the thread");
        drop(b);
        assert!(THREAD.lock().unwrap().is_none());
    }

    #[test]
    fn disabling_stops_the_thread_and_enabling_restarts_it() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        struct Restore;
        impl Drop for Restore {
            fn drop(&mut self) {
                ENABLED.store(true, Ordering::SeqCst);
            }
        }
        let _restore = Restore;
        let wheel = Wheel::start(&unit("A"));
        assert!(THREAD.lock().unwrap().is_some());
        set_enabled(false);
        assert!(THREAD.lock().unwrap().is_none(), "the hook must go when the setting is off");
        drop(Wheel::start(&unit("B")));
        assert!(THREAD.lock().unwrap().is_none(), "a unit starting while off must not install it");
        set_enabled(true);
        assert!(THREAD.lock().unwrap().is_some());
        drop(wheel);
        assert!(THREAD.lock().unwrap().is_none());
    }

    #[test]
    fn a_turn_is_one_notch_at_least_and_never_more_than_a_report_carries() {
        assert_eq!(notches(120), 1);
        assert_eq!(notches(-240), -2);
        assert_eq!(notches(30), 1, "a fine wheel still turns the volume");
        assert_eq!(notches(-30), -1);
        assert_eq!(notches(i16::MAX), MAX_NOTCHES);
        assert_eq!(notches(i16::MIN), -MAX_NOTCHES);
    }

    #[test]
    fn watched_units_run_the_hook_and_only_they_get_the_volume() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        watch(vec![(7, unit("A"))]);
        assert!(THREAD.lock().unwrap().is_some(), "a unit to watch needs the hook");
        assert!(!volume(8, 1), "a unit nobody watches types nothing");
        watch(vec![]);
        assert!(THREAD.lock().unwrap().is_none(), "no unit, no hook");
        assert!(!volume(7, 1), "the unit left");
    }

    #[test]
    fn a_record_goes_to_the_unit_that_owns_the_device() {
        let mut r = Registry::default();
        let a = r.add(unit("A"));
        let b = r.add(unit("B"));
        assert_eq!(r.owner(0x0266, Some("A")), Some(a));
        assert_eq!(r.owner(0x0266, Some("B")), Some(b));
        assert_eq!(r.owner(0x0266, Some("Z")), None);
        r.remove(b);
        assert_eq!(r.owner(0x0266, Some("B")), None, "a gone unit no longer claims notches");
    }

    #[test]
    fn take_skips_stale_and_foreign_notches() {
        let mut r = Registry::default();
        r.seen.push_back((Instant::now() - STALE * 2, Some(1)));
        r.seen.push_back((Instant::now(), None));
        r.seen.push_back((Instant::now(), Some(2)));
        assert_eq!(r.take(), None);
        assert_eq!(r.take(), Some(2));
    }
}
