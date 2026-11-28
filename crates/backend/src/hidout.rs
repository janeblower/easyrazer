//! Typing through hidshim's virtual HID keyboard. The driver takes absolute states, so the
//! engine's press and release events become the keys, consumer keys and mouse buttons held.

use std::io;
use std::ops::RangeInclusive;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use razer_core::binding::Mouse;
use razer_core::keymap;
use razer_core::rapid::Output;

const MODIFIERS: RangeInclusive<u8> = 0xE0..=0xE7;
const KEYS: RangeInclusive<u8> = 0x04..=0xE7;
/// How long a full ring may stay full before the driver counts as stuck: it drains at the rate
/// Windows reads the keyboard, so a millisecond or two is a hiccup and more is not.
const FULL_RING_WAIT: Duration = Duration::from_millis(2);
const FULL_RING_POLL: Duration = Duration::from_micros(100);
const HIGH_INTEGRITY: u32 = 0x3000;
/// The first wait after a failed claim, and how often a running engine checks its claim.
pub const REOPEN: Duration = Duration::from_secs(10);
const CLAIM_MAX: Duration = Duration::from_secs(5 * 60);
/// A driver up this long failed for a new reason, not the old one again.
const CLAIM_STEADY: Duration = Duration::from_secs(60);
#[cfg(feature = "keyboard")]
const STATUS_POLL: Duration = Duration::from_secs(5);

/// Everything held down, in the driver's terms.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// Bit `u` is keyboard-page usage `u`.
    pub keys: [u8; 32],
    /// Held consumer-page usages, `0` for a free place.
    pub consumer: [u16; 4],
    /// Mouse buttons in hidshim's bit order: left, right, middle, back, forward.
    pub buttons: u8,
}

impl Report {
    fn set_key(&mut self, usage: u8, down: bool) {
        if !KEYS.contains(&usage) {
            return;
        }
        let (byte, bit) = (usize::from(usage / 8), 1 << (usage % 8));
        if down { self.keys[byte] |= bit } else { self.keys[byte] &= !bit }
    }

    /// The held keyboard-page usages, lowest first.
    #[cfg(any(feature = "keyboard", test))]
    fn held(&self) -> impl Iterator<Item = u8> + '_ {
        KEYS.filter(|&u| self.keys[usize::from(u / 8)] & (1 << (u % 8)) != 0)
    }

    fn set_consumer(&mut self, usage: u16, down: bool) {
        if !down {
            self.consumer.iter_mut().filter(|c| **c == usage).for_each(|c| *c = 0);
        } else if !self.consumer.contains(&usage)
            && let Some(free) = self.consumer.iter_mut().find(|c| **c == 0)
        {
            *free = usage;
        }
    }
}

/// One thing to hand the driver, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Report(Report),
    /// Wheel notches, up positive.
    Wheel(i8),
}

#[derive(Clone, Copy)]
enum Change {
    Key(u8),
    Consumer(u16),
    Button(u8),
}

/// What a change touches; only changes of one kind and direction share a report.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Modifier,
    Key,
    Consumer,
    Button,
}

/// The changes since the last report.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Batch {
    down: bool,
    kind: Kind,
}

struct Planner {
    held: Report,
    pending: Option<Batch>,
    steps: Vec<Step>,
}

impl Planner {
    /// A report carries no order, and Windows promises none across collections, so changes keep
    /// the engine's order by going in separate reports unless they are of one kind and
    /// direction: a release before a press for Snap Tap, a modifier before or after a key as
    /// the engine sent it.
    fn apply(&mut self, change: Change, down: bool) {
        let kind = match change {
            Change::Key(u) if MODIFIERS.contains(&u) => Kind::Modifier,
            Change::Key(_) => Kind::Key,
            Change::Consumer(_) => Kind::Consumer,
            Change::Button(_) => Kind::Button,
        };
        let mut next = self.held;
        match change {
            Change::Key(u) => next.set_key(u, down),
            Change::Consumer(u) => next.set_consumer(u, down),
            Change::Button(b) if down => next.buttons |= b,
            Change::Button(b) => next.buttons &= !b,
        }
        if next == self.held {
            return;
        }
        let batch = Batch { down, kind };
        if self.pending.is_some_and(|b| b != batch) {
            self.flush();
        }
        self.pending = Some(batch);
        self.held = next;
    }

    fn flush(&mut self) {
        if self.pending.take().is_some() {
            self.steps.push(Step::Report(self.held));
        }
    }

    fn wheel(&mut self, notches: i8) {
        self.flush();
        self.steps.push(Step::Wheel(notches));
    }
}

fn button(m: Mouse) -> Option<u8> {
    Some(match m {
        Mouse::Left => 0x01,
        Mouse::Right => 0x02,
        Mouse::Middle => 0x04,
        Mouse::Back => 0x08,
        Mouse::Forward => 0x10,
        Mouse::WheelUp | Mouse::WheelDown => return None,
    })
}

/// The steps that type `out` from `held`, which becomes the state after them.
pub fn plan(held: &mut Report, out: &[Output]) -> Vec<Step> {
    let mut p = Planner { held: *held, pending: None, steps: Vec::new() };
    for &o in out {
        match o {
            Output::Key { key, down } => {
                if let Some(u) = keymap::usage(key) {
                    p.apply(Change::Key(u), down);
                }
            }
            // One notch per press, like the firmware.
            Output::Mouse { button: Mouse::WheelUp, down: true } => p.wheel(1),
            Output::Mouse { button: Mouse::WheelDown, down: true } => p.wheel(-1),
            Output::Mouse { button: m, down } => {
                if let Some(b) = button(m) {
                    p.apply(Change::Button(b), down);
                }
            }
            Output::Media(m) => {
                let u = keymap::media_usage(m);
                p.apply(Change::Consumer(u), true);
                p.apply(Change::Consumer(u), false);
            }
            _ => {}
        }
    }
    p.flush();
    *held = p.held;
    p.steps
}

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

/// Paces claims of the keyboard so a driver that opens and fails again does not flap between
/// ways: after a failure the next try waits twice as long as the last, up to `CLAIM_MAX`, and a
/// driver that ran for `CLAIM_STEADY` starts the pace over.
#[derive(Debug, Default)]
pub struct Claim {
    delay: Duration,
    up: Option<Instant>,
    retry_at: Option<Instant>,
}

impl Claim {
    const fn new() -> Self {
        Self { delay: Duration::ZERO, up: None, retry_at: None }
    }

    pub fn attached(&mut self, now: Instant) {
        self.up = Some(now);
        self.retry_at = None;
    }

    /// The claim failed, or the claimed driver did.
    pub fn failed(&mut self, now: Instant) {
        let steady = self.up.take().is_some_and(|up| now.duration_since(up) >= CLAIM_STEADY);
        self.delay = if steady || self.delay.is_zero() { REOPEN } else { (self.delay * 2).min(CLAIM_MAX) };
        self.retry_at = Some(now + self.delay);
    }

    pub fn may_try(&self, now: Instant) -> bool {
        self.retry_at.is_none_or(|t| now >= t)
    }

    /// Until the next try.
    pub fn wait(&self, now: Instant) -> Duration {
        self.retry_at.map_or(Duration::ZERO, |t| t.saturating_duration_since(now))
    }
}

static CLAIM: Mutex<Claim> = Mutex::new(Claim::new());

/// Why keys go out through `SendInput`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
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

fn path(active: bool, ready: bool, elevated: bool, claim: &Claim, now: Instant) -> Path {
    if active {
        return Path::Driver;
    }
    Path::SendInput(if !ready {
        Why::NotInstalled
    } else if !elevated {
        Why::NeedsAdmin
    } else if !claim.may_try(now) {
        Why::Error { retry_in: claim.wait(now) }
    } else {
        Why::Starting
    })
}

static ENGINES: Mutex<Vec<Weak<Out>>> = Mutex::new(Vec::new());

/// Lists a running engine's way out for `current_path` and the wheel's volume keys.
pub fn register(out: &Arc<Out>) {
    ENGINES.lock().unwrap_or_else(|e| e.into_inner()).push(Arc::downgrade(out));
}

fn running() -> Vec<Arc<Out>> {
    let mut engines = ENGINES.lock().unwrap_or_else(|e| e.into_inner());
    engines.retain(|w| w.strong_count() > 0);
    engines.iter().filter_map(Weak::upgrade).collect()
}

/// The way keys go out now; none while no engine runs, when the keyboard types by itself.
pub fn current_path() -> Option<Path> {
    let engines = running();
    if engines.is_empty() {
        return None;
    }
    let active = engines.iter().any(|o| o.active());
    Some(path(active, ready(), elevated(), &claim(), Instant::now()))
}

/// Types `out` through the driver of a running engine, under its lock so it does not
/// interleave with the engine's own batches; `None` when no driver is in use.
pub fn type_active(out: &[Output]) -> Option<Typed> {
    type_through(&running(), out)
}

fn type_through(engines: &[Arc<Out>], out: &[Output]) -> Option<Typed> {
    engines.iter().find(|o| o.active()).and_then(|o| {
        let mut way = o.lock();
        way.active().then(|| way.emit(out))
    })
}

/// The process-wide pace of claims, shared by every engine it runs.
pub fn claim() -> MutexGuard<'static, Claim> {
    CLAIM.lock().unwrap_or_else(|e| e.into_inner())
}

/// The process may claim the keyboard: it runs elevated or as SYSTEM.
pub fn elevated() -> bool {
    static ELEVATED: OnceLock<bool> = OnceLock::new();
    *ELEVATED.get_or_init(|| crate::sys::integrity(crate::sys::current_process()).is_some_and(|l| l >= HIGH_INTEGRITY))
}

/// The keyboard is installed and running, this process may claim it and no recent claim
/// failed, so keys will reach elevated windows too. Cheap: the status is polled elsewhere.
pub fn usable() -> bool {
    elevated() && ready() && claim().may_try(Instant::now())
}

/// The last polled status of the keyboard; polling starts on the first call and reads `false`
/// until it answers. A change of status starts the pace of claims over.
#[cfg(feature = "keyboard")]
fn ready() -> bool {
    static READY: AtomicBool = AtomicBool::new(false);
    static POLL: std::sync::Once = std::sync::Once::new();
    POLL.call_once(|| {
        std::thread::spawn(|| {
            let mut was = None;
            loop {
                let now = matches!(hidshim::Keyboard::status(), Ok(hidshim::Status::Ready));
                if was.is_some_and(|w| w != now) {
                    *claim() = Claim::new();
                }
                was = Some(now);
                READY.store(now, Ordering::Release);
                std::thread::sleep(STATUS_POLL);
            }
        });
    });
    READY.load(Ordering::Acquire)
}

#[cfg(not(feature = "keyboard"))]
fn ready() -> bool {
    false
}

/// Claims hidshim's keyboard; blocks for up to 5 seconds, and needs SYSTEM or administrator.
#[cfg(feature = "keyboard")]
pub fn open() -> io::Result<Box<dyn Device>> {
    Ok(Box::new(Driver(hidshim::Keyboard::open()?)))
}

#[cfg(not(feature = "keyboard"))]
pub fn open() -> io::Result<Box<dyn Device>> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(feature = "keyboard")]
struct Driver(hidshim::Keyboard);

#[cfg(feature = "keyboard")]
impl Device for Driver {
    fn submit(&mut self, r: &Report) -> io::Result<()> {
        let mut s = hidshim::KeyboardState { consumer: r.consumer, buttons: r.buttons, ..Default::default() };
        for u in r.held() {
            s.keys.set(u, true);
        }
        self.0.submit(&s)
    }

    fn wheel(&mut self, notches: i8) -> io::Result<()> {
        self.0.motion(0, 0, notches, 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use razer_core::rapid::Media;
    use std::sync::Arc;

    const A: u8 = 31;
    const D: u8 = 33;
    const L_SHIFT: u8 = 44;
    const L_CTRL: u8 = 58;
    const U_A: u8 = 0x04;
    const U_D: u8 = 0x07;
    const U_SHIFT: u8 = 0xE1;
    const U_CTRL: u8 = 0xE0;

    fn key(key: u8, down: bool) -> Output {
        Output::Key { key, down }
    }

    fn keys(usages: &[u8]) -> Report {
        let mut r = Report::default();
        usages.iter().for_each(|&u| r.set_key(u, true));
        r
    }

    fn reports(steps: &[Step]) -> Vec<Vec<u8>> {
        steps.iter().map(|s| match s {
            Step::Report(r) => r.held().collect(),
            Step::Wheel(_) => panic!("unexpected wheel"),
        }).collect()
    }

    #[test]
    fn press_and_release_change_the_held_keys() {
        let mut held = Report::default();
        assert_eq!(plan(&mut held, &[key(A, true)]), [Step::Report(keys(&[U_A]))]);
        assert_eq!(plan(&mut held, &[key(D, true)]), [Step::Report(keys(&[U_A, U_D]))]);
        assert_eq!(plan(&mut held, &[key(A, false)]), [Step::Report(keys(&[U_D]))]);
        assert_eq!(held, keys(&[U_D]));
    }

    #[test]
    fn nothing_changed_sends_nothing() {
        let mut held = keys(&[U_A]);
        assert!(plan(&mut held, &[key(A, true), key(D, false)]).is_empty());
        assert!(plan(&mut held, &[Output::Brightness(1), Output::NextProfile]).is_empty());
    }

    #[test]
    fn snap_tap_releases_before_it_presses() {
        let mut held = keys(&[U_A]);
        let steps = plan(&mut held, &[key(A, false), key(D, true)]);
        assert_eq!(reports(&steps), [vec![], vec![U_D]]);
    }

    #[test]
    fn simultaneous_presses_share_a_report() {
        let mut held = Report::default();
        assert_eq!(reports(&plan(&mut held, &[key(A, true), key(D, true)])), [vec![U_A, U_D]]);
    }

    #[test]
    fn modifier_goes_down_first_and_up_last() {
        let mut held = Report::default();
        let down = plan(&mut held, &[key(L_CTRL, true), key(L_SHIFT, true), key(A, true)]);
        assert_eq!(reports(&down), [vec![U_CTRL, U_SHIFT], vec![U_A, U_CTRL, U_SHIFT]]);
        let up = plan(&mut held, &[key(A, false), key(L_SHIFT, false), key(L_CTRL, false)]);
        assert_eq!(reports(&up), [vec![U_CTRL, U_SHIFT], vec![]]);
    }

    #[test]
    fn a_modifier_after_its_key_stays_after_it() {
        let mut held = Report::default();
        assert_eq!(reports(&plan(&mut held, &[key(A, true), key(L_CTRL, true)])), [vec![U_A], vec![U_A, U_CTRL]]);
        assert_eq!(reports(&plan(&mut held, &[key(L_CTRL, false), key(A, false)])), [vec![U_A], vec![]]);
    }

    #[test]
    fn keys_and_mouse_buttons_go_in_separate_reports() {
        let mut held = Report::default();
        let steps = plan(&mut held, &[key(A, true), Output::Mouse { button: Mouse::Left, down: true }]);
        assert_eq!(steps.len(), 2);
        assert_eq!(held.buttons, 0x01);
    }

    #[test]
    fn tap_within_a_batch_is_seen() {
        let mut held = Report::default();
        assert_eq!(reports(&plan(&mut held, &[key(A, true), key(A, false)])), [vec![U_A], vec![]]);
    }

    #[test]
    fn media_presses_and_releases_its_consumer_usage() {
        let mut held = Report::default();
        let steps = plan(&mut held, &[Output::Media(Media::VolumeUp)]);
        let mut pressed = Report::default();
        pressed.consumer[0] = 0xE9;
        assert_eq!(steps, [Step::Report(pressed), Step::Report(Report::default())]);
    }

    #[test]
    fn consumer_keys_take_free_places() {
        let mut r = Report::default();
        r.set_consumer(0xB5, true);
        r.set_consumer(0xE9, true);
        r.set_consumer(0xB5, true);
        assert_eq!(r.consumer, [0xB5, 0xE9, 0, 0]);
        r.set_consumer(0xB5, false);
        assert_eq!(r.consumer, [0, 0xE9, 0, 0]);
    }

    #[test]
    fn mouse_buttons_and_wheel() {
        let mut held = Report::default();
        let out = [
            Output::Mouse { button: Mouse::Back, down: true },
            Output::Mouse { button: Mouse::WheelDown, down: true },
            Output::Mouse { button: Mouse::WheelDown, down: false },
        ];
        let back = Report { buttons: 0x08, ..Default::default() };
        assert_eq!(plan(&mut held, &out), [Step::Report(back), Step::Wheel(-1)]);
        let up = [Output::Mouse { button: Mouse::Back, down: false }, Output::Mouse { button: Mouse::WheelUp, down: true }];
        assert_eq!(plan(&mut held, &up), [Step::Report(Report::default()), Step::Wheel(1)]);
    }

    #[test]
    fn pause_has_a_usage() {
        let mut held = Report::default();
        assert_eq!(reports(&plan(&mut held, &[key(126, true)])), [vec![0x48]]);
    }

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
    fn failed_claims_back_off_up_to_five_minutes() {
        let (mut c, t) = (Claim::default(), Instant::now());
        assert!(c.may_try(t));
        let mut waits = Vec::new();
        let mut now = t;
        for _ in 0..7 {
            c.failed(now);
            assert!(!c.may_try(now), "a failed claim is not tried again at once");
            waits.push(c.wait(now).as_secs());
            now += c.wait(now);
            assert!(c.may_try(now));
        }
        assert_eq!(waits, [10, 20, 40, 80, 160, 300, 300]);
    }

    #[test]
    fn a_driver_that_flaps_keeps_backing_off() {
        let (mut c, t) = (Claim::default(), Instant::now());
        c.failed(t);
        c.attached(t + Duration::from_secs(10));
        c.failed(t + Duration::from_secs(20));
        assert_eq!(c.wait(t + Duration::from_secs(20)), Duration::from_secs(20));
    }

    #[test]
    fn a_driver_that_ran_a_minute_starts_the_pace_over() {
        let (mut c, t) = (Claim::default(), Instant::now());
        for i in 0..4 {
            c.failed(t + Duration::from_secs(i));
        }
        c.attached(t + Duration::from_secs(400));
        assert!(c.may_try(t + Duration::from_secs(400)));
        c.failed(t + Duration::from_secs(460));
        assert_eq!(c.wait(t + Duration::from_secs(460)), REOPEN);
    }

    #[test]
    fn media_goes_through_the_running_driver_only() {
        let (idle, busy, fake) = (Arc::new(Out::default()), Arc::new(Out::default()), Fake::default());
        let volume = [Output::Media(Media::VolumeUp)];
        assert_eq!(type_through(std::slice::from_ref(&idle), &volume), None);
        busy.lock().hand_over(Box::new(fake.clone()));
        assert_eq!(type_through(&[idle, busy], &volume), Some(Typed::Driver));
        let mut pressed = Report::default();
        pressed.consumer[0] = 0xE9;
        assert_eq!(*fake.sent.lock().unwrap(), [Step::Report(pressed), Step::Report(Report::default())]);
    }

    #[test]
    fn a_failing_driver_hands_media_back_to_the_caller() {
        let (out, fake) = (Arc::new(Out::default()), Fake::default());
        out.lock().hand_over(Box::new(fake.clone()));
        fake.errors.lock().unwrap().push(io::ErrorKind::NotConnected);
        let typed = type_through(std::slice::from_ref(&out), &[Output::Media(Media::Mute)]);
        assert_eq!(typed, Some(Typed::Failed(vec![])));
        assert_eq!(type_through(&[out], &[Output::Media(Media::Mute)]), None);
    }

    #[test]
    fn path_names_the_first_obstacle() {
        let t = Instant::now();
        let mut failed = Claim::default();
        failed.failed(t);
        let fine = Claim::default();
        let wait = Path::SendInput(Why::Error { retry_in: REOPEN });
        assert_eq!(path(true, true, true, &failed, t), Path::Driver);
        assert_eq!(path(false, false, false, &fine, t), Path::SendInput(Why::NotInstalled));
        assert_eq!(path(false, true, false, &fine, t), Path::SendInput(Why::NeedsAdmin));
        assert_eq!(path(false, true, true, &failed, t), wait);
        assert_eq!(path(false, true, true, &fine, t), Path::SendInput(Why::Starting));
        assert_eq!(path(false, true, true, &failed, t + REOPEN), Path::SendInput(Why::Starting));
    }
}
