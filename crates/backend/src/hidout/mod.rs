//! Typing through hidshim's virtual HID keyboard. The driver takes absolute states, so the
//! engine's press and release events become the keys, consumer keys and mouse buttons held.

mod claim;
mod plan;

use std::io;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use razer_core::binding::Mouse;
use razer_core::rapid::Output;

use crate::engine::Sink;

pub use claim::{Claim, REOPEN, claim, elevated, open, usable};
use claim::ready;
pub use plan::{Report, Step, plan};

/// How long a full ring may stay full before the driver counts as stuck: it drains at the rate
/// Windows reads the keyboard, so a millisecond or two is a hiccup and more is not.
const FULL_RING_WAIT: Duration = Duration::from_millis(2);
const FULL_RING_POLL: Duration = Duration::from_micros(100);


/// Where reports go: the real driver, or a stand-in in tests.
pub trait Device: Send {
    fn submit(&mut self, report: &Report) -> io::Result<()>;
    fn wheel(&mut self, notches: i8) -> io::Result<()>;
}

/// How a batch went out.
#[derive(Debug, PartialEq, Eq)]
pub enum Typed {
    Driver,
    /// No driver: the caller types with `SendInput`.
    Absent,
    /// The driver failed and was let go, which released everything it held. The caller presses
    /// these again, what the engine held before the batch, then types the batch with `SendInput`.
    Failed(Vec<Output>),
}

#[derive(Default)]
struct State {
    device: Option<Box<dyn Device>>,
    held: Report,
    /// The engine's key and mouse button presses not released yet, whichever way they went.
    pressed: Vec<Output>,
    closed: bool,
}

/// The engine's way out to the virtual keyboard, shared by its threads.
pub struct Out {
    state: Mutex<State>,
    active: AtomicBool,
    trying: AtomicBool,
}

impl Default for Out {
    fn default() -> Self {
        Self { state: Mutex::default(), active: AtomicBool::new(false), trying: AtomicBool::new(true) }
    }
}

impl Out {
    /// Held from working out a batch to sending it, and while switching ways, so a batch goes
    /// out the way it was worked out for. Taken before the engine's lock, never inside it.
    pub fn lock(&self) -> Way<'_> {
        Way { out: self, state: self.state.lock().unwrap_or_else(|e| e.into_inner()) }
    }

    /// Keys go out through the driver now.
    pub fn active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    /// The first try to claim the driver has not ended yet.
    pub fn trying(&self) -> bool {
        self.trying.load(Ordering::Acquire)
    }

    pub fn tried(&self) {
        self.trying.store(false, Ordering::Release);
    }

    /// Lets the driver go, which releases what it held, and refuses any later one.
    pub fn close(&self) {
        let mut w = self.lock();
        *w.state = State { closed: true, ..State::default() };
        self.active.store(false, Ordering::Release);
    }
}

/// The way out while its lock is held.
pub struct Way<'a> {
    out: &'a Out,
    state: MutexGuard<'a, State>,
}

impl Way<'_> {
    pub fn active(&self) -> bool {
        self.state.device.is_some()
    }

    /// Types through `device` from now on and returns what the engine holds, which went down
    /// through `SendInput`: the caller releases it there and presses it again here. `None` once
    /// closed, and the device is dropped then.
    pub fn hand_over(&mut self, device: Box<dyn Device>) -> Option<Vec<Output>> {
        if self.state.closed {
            return None;
        }
        let pressed = std::mem::take(&mut self.state.pressed);
        *self.state = State { device: Some(device), ..State::default() };
        self.out.active.store(true, Ordering::Release);
        Some(pressed)
    }

    pub fn emit(&mut self, out: &[Output]) -> Typed {
        let State { device, held, pressed, .. } = &mut *self.state;
        let Some(d) = device else {
            track(pressed, out);
            return Typed::Absent;
        };
        let steps = plan(held, out);
        if steps.iter().try_for_each(|step| send(d.as_mut(), step)).is_ok() {
            track(pressed, out);
            return Typed::Driver;
        }
        let before = std::mem::take(pressed);
        let mut after = before.clone();
        track(&mut after, out);
        *self.state = State { pressed: after, ..State::default() };
        self.out.active.store(false, Ordering::Release);
        claim().failed(Instant::now());
        Typed::Failed(before)
    }
}

/// Keeps `pressed` to the key and button presses of `out` not released since.
fn track(pressed: &mut Vec<Output>, out: &[Output]) {
    for &o in out {
        let (press, down) = match o {
            Output::Key { key, down } => (Output::Key { key, down: true }, down),
            Output::Mouse { button: Mouse::WheelUp | Mouse::WheelDown, .. } => continue,
            Output::Mouse { button, down } => (Output::Mouse { button, down: true }, down),
            _ => continue,
        };
        pressed.retain(|&p| p != press);
        if down {
            pressed.push(press);
        }
    }
}

/// The releases of `pressed`.
pub fn released(pressed: &[Output]) -> Vec<Output> {
    pressed
        .iter()
        .map(|&o| match o {
            Output::Key { key, .. } => Output::Key { key, down: false },
            Output::Mouse { button, .. } => Output::Mouse { button, down: false },
            o => o,
        })
        .collect()
}

fn send(d: &mut dyn Device, step: &Step) -> io::Result<()> {
    let give_up = Instant::now() + FULL_RING_WAIT;
    loop {
        let r = match *step {
            Step::Report(r) => d.submit(&r),
            Step::Wheel(n) => d.wheel(n),
        };
        match r {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock && Instant::now() < give_up => std::thread::sleep(FULL_RING_POLL),
            r => return r,
        }
    }
}

/// Why keys go out through `SendInput`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// The first status check has not answered yet.
    Checking,
    NotInstalled,
    /// The driver is there, but only an elevated process may claim it.
    NeedsAdmin,
    /// A claim failed or the driver did; the next try is in `retry_in`.
    Error { retry_in: Duration },
    /// Not claimed yet.
    Starting,
}

/// The way keys go out while the engine runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Path {
    Driver,
    SendInput(Why),
}

fn path(active: bool, ready: Option<bool>, elevated: bool, claim: &Claim, now: Instant) -> Path {
    if active {
        return Path::Driver;
    }
    Path::SendInput(if ready.is_none() {
        Why::Checking
    } else if ready == Some(false) {
        Why::NotInstalled
    } else if !elevated {
        Why::NeedsAdmin
    } else if !claim.may_try(now) {
        Why::Error { retry_in: claim.wait(now) }
    } else {
        Why::Starting
    })
}

static ENGINES: Mutex<Vec<(Weak<Out>, Sink)>> = Mutex::new(Vec::new());

/// Lists a running engine's way out for `current_path` and the wheel's volume keys, with the
/// sink that tells the window when the driver fails.
pub fn register(out: &Arc<Out>, sink: &Sink) {
    ENGINES.lock().unwrap_or_else(|e| e.into_inner()).push((Arc::downgrade(out), sink.clone()));
}

pub fn running() -> Vec<(Arc<Out>, Sink)> {
    let mut engines = ENGINES.lock().unwrap_or_else(|e| e.into_inner());
    engines.retain(|(w, _)| w.strong_count() > 0);
    engines.iter().filter_map(|(w, sink)| Some((w.upgrade()?, sink.clone()))).collect()
}

/// The engine whose driver is in use.
pub fn active_of(engines: &[(Arc<Out>, Sink)]) -> Option<&(Arc<Out>, Sink)> {
    engines.iter().find(|(o, _)| o.active())
}

/// The way keys go out now; none while no engine runs, when the keyboard types by itself.
pub fn current_path() -> Option<Path> {
    let engines = running();
    if engines.is_empty() {
        return None;
    }
    Some(path(active_of(&engines).is_some(), ready(), elevated(), &claim(), Instant::now()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::plan::tests::*;
    use std::sync::Arc;

    /// Records what reached it; fails with the queued errors first.
    #[derive(Clone, Default)]
    struct Fake {
        sent: Arc<Mutex<Vec<Step>>>,
        errors: Arc<Mutex<Vec<io::ErrorKind>>>,
    }

    impl Fake {
        fn result(&self, step: Step) -> io::Result<()> {
            if let Some(e) = self.errors.lock().unwrap().pop() {
                return Err(e.into());
            }
            self.sent.lock().unwrap().push(step);
            Ok(())
        }
    }

    impl Device for Fake {
        fn submit(&mut self, r: &Report) -> io::Result<()> {
            self.result(Step::Report(*r))
        }

        fn wheel(&mut self, notches: i8) -> io::Result<()> {
            self.result(Step::Wheel(notches))
        }
    }

    #[test]
    fn without_a_driver_the_caller_types() {
        let out = Out::default();
        assert_eq!(out.lock().emit(&[key(A, true)]), Typed::Absent);
        assert!(!out.active());
    }

    #[test]
    fn a_driver_gets_the_reports_in_order() {
        let (out, fake) = (Out::default(), Fake::default());
        assert!(out.lock().hand_over(Box::new(fake.clone())).is_some());
        assert!(out.active());
        assert_eq!(out.lock().emit(&[key(A, true)]), Typed::Driver);
        assert_eq!(out.lock().emit(&[key(A, false), key(D, true)]), Typed::Driver);
        assert_eq!(reports(&fake.sent.lock().unwrap()), [vec![U_A], vec![], vec![U_D]]);
    }

    #[test]
    fn a_full_ring_is_retried() {
        let (out, fake) = (Out::default(), Fake::default());
        fake.errors.lock().unwrap().push(io::ErrorKind::WouldBlock);
        out.lock().hand_over(Box::new(fake.clone()));
        assert_eq!(out.lock().emit(&[key(A, true)]), Typed::Driver);
        assert_eq!(fake.sent.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_stuck_ring_lets_the_driver_go() {
        let (out, fake) = (Out::default(), Fake::default());
        fake.errors.lock().unwrap().extend([io::ErrorKind::WouldBlock; 1000]);
        out.lock().hand_over(Box::new(fake.clone()));
        assert_eq!(out.lock().emit(&[key(A, true)]), Typed::Failed(vec![]));
        assert!(!out.active());
    }

    #[test]
    fn a_failed_driver_hands_back_what_the_engine_held() {
        let (out, fake) = (Out::default(), Fake::default());
        out.lock().hand_over(Box::new(fake.clone()));
        let back = Output::Mouse { button: Mouse::Back, down: true };
        out.lock().emit(&[key(A, true), key(D, true), back, key(A, false)]);
        fake.errors.lock().unwrap().push(io::ErrorKind::NotConnected);
        assert_eq!(out.lock().emit(&[key(L_CTRL, true)]), Typed::Failed(vec![key(D, true), back]));
        assert!(!out.active());
        assert_eq!(out.lock().emit(&[key(D, false)]), Typed::Absent);
    }

    #[test]
    fn a_closed_way_out_refuses_a_driver() {
        let out = Out::default();
        out.close();
        assert!(out.lock().hand_over(Box::new(Fake::default())).is_none());
        assert!(!out.active());
    }

    #[test]
    fn a_new_driver_starts_with_nothing_held() {
        let (out, first, second) = (Out::default(), Fake::default(), Fake::default());
        out.lock().hand_over(Box::new(first));
        out.lock().emit(&[key(A, true)]);
        out.lock().hand_over(Box::new(second.clone()));
        out.lock().emit(&[key(D, true)]);
        assert_eq!(reports(&second.sent.lock().unwrap()), [vec![U_D]]);
    }

    /// A batch worked out for `SendInput` goes out through `SendInput` even when the driver is
    /// claimed meanwhile: the switch waits for the lock the batch holds.
    #[test]
    fn a_switch_waits_for_the_batch_in_flight() {
        let (out, fake) = (Arc::new(Out::default()), Fake::default());
        let mut way = out.lock();
        let started = Arc::new(std::sync::Barrier::new(2));
        let switch = std::thread::spawn({
            let (out, fake, started) = (out.clone(), fake.clone(), started.clone());
            move || {
                started.wait();
                out.lock().hand_over(Box::new(fake))
            }
        });
        started.wait();
        assert!(!way.active());
        assert_eq!(way.emit(&[key(A, true)]), Typed::Absent);
        drop(way);
        assert_eq!(switch.join().unwrap(), Some(vec![key(A, true)]));
        assert_eq!(out.lock().emit(&[key(D, true)]), Typed::Driver);
        assert_eq!(reports(&fake.sent.lock().unwrap()), [vec![U_D]]);
    }

    #[test]
    fn a_hand_over_returns_what_send_input_holds() {
        let (out, fake) = (Out::default(), Fake::default());
        let back = Output::Mouse { button: Mouse::Back, down: true };
        out.lock().emit(&[key(A, true), key(D, true), back, key(D, false)]);
        let mut way = out.lock();
        let held = way.hand_over(Box::new(fake.clone())).unwrap();
        assert_eq!(held, [key(A, true), back]);
        assert_eq!(released(&held), [key(A, false), Output::Mouse { button: Mouse::Back, down: false }]);
        assert_eq!(way.emit(&held), Typed::Driver);
        drop(way);
        let sent = fake.sent.lock().unwrap();
        assert_eq!(*sent.last().unwrap(), Step::Report(Report { buttons: 0x08, ..keys(&[U_A]) }));
    }

    #[test]
    fn after_a_failure_send_input_holds_the_batch_too() {
        let (out, fake) = (Out::default(), Fake::default());
        out.lock().hand_over(Box::new(fake.clone()));
        out.lock().emit(&[key(A, true)]);
        fake.errors.lock().unwrap().push(io::ErrorKind::NotConnected);
        assert_eq!(out.lock().emit(&[key(D, true)]), Typed::Failed(vec![key(A, true)]));
        assert_eq!(out.lock().hand_over(Box::new(Fake::default())).unwrap(), [key(A, true), key(D, true)]);
    }

    #[test]
    fn media_follows_the_engine_with_the_driver_in_use() {
        let sink: Sink = Arc::new(|_| {});
        let (idle, busy) = (Arc::new(Out::default()), Arc::new(Out::default()));
        busy.lock().hand_over(Box::new(Fake::default()));
        let engines = [(idle, sink.clone()), (busy.clone(), sink)];
        assert!(Arc::ptr_eq(&active_of(&engines).unwrap().0, &busy));
        assert!(active_of(&engines[..1]).is_none());
    }

    #[test]
    fn path_names_the_first_obstacle() {
        let t = Instant::now();
        let mut failed = Claim::default();
        failed.failed(t);
        let fine = Claim::default();
        let wait = Path::SendInput(Why::Error { retry_in: REOPEN });
        let (yes, no) = (Some(true), Some(false));
        assert_eq!(path(true, yes, true, &failed, t), Path::Driver);
        assert_eq!(path(false, None, true, &fine, t), Path::SendInput(Why::Checking));
        assert_eq!(path(false, no, false, &fine, t), Path::SendInput(Why::NotInstalled));
        assert_eq!(path(false, yes, false, &fine, t), Path::SendInput(Why::NeedsAdmin));
        assert_eq!(path(false, yes, true, &failed, t), wait);
        assert_eq!(path(false, yes, true, &fine, t), Path::SendInput(Why::Starting));
        assert_eq!(path(false, yes, true, &failed, t + REOPEN), Path::SendInput(Why::Starting));
    }
}
