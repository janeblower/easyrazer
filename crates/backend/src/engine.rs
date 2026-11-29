//! The key engine on Windows: reads depth and Razer reports, types through hidshim's virtual
//! keyboard where it can open it and with `SendInput` otherwise.

use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use hidapi::{HidApi, HidDevice};
use razer_core::hid::{self, Unit};
use razer_core::binding::Mouse;
use razer_core::profiles;
use razer_core::analog::DepthReport;
use razer_core::rapid::{self, Config, Engine, Media, Output};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT,
    VK_MEDIA_NEXT_TRACK, VK_MEDIA_PLAY_PAUSE, VK_MEDIA_PREV_TRACK, VK_MEDIA_STOP, VK_PAUSE, VK_VOLUME_DOWN,
    VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT, VK_VOLUME_MUTE, VK_VOLUME_UP,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{WHEEL_DELTA, XBUTTON1, XBUTTON2};

use crate::gamepad::Layout as _;
use crate::hidout::{self, Out, Typed, Way};
use crate::sys;

use crate::wheel::Wheel;

/// Actions the engine cannot perform itself: they need the control channel or the OS.
pub type Sink = Arc<dyn Fn(Output) + Send + Sync>;

/// Longest a reader blocks, so a stop request is noticed.
const POLL: Duration = Duration::from_millis(100);
/// How long a stopping engine waits for a claim in progress; one that takes longer lets the
/// keyboard go as soon as it has it.
const OPENER_WAIT: Duration = Duration::from_millis(100);
const PAUSE: u8 = 126;
const L: u8 = 39;

type Feed = Box<dyn Fn(&mut Engine, &[u8], Instant) -> Vec<Output> + Send>;

pub struct EngineHandle {
    engine: Arc<Mutex<Engine>>,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
    sink: Sink,
    out: Arc<Out>,
    _opener: Opener,
    _wheel: Wheel,
    _timer: sys::TimerResolution,
    gamepad: Arc<Mutex<crate::gamepad::Runtime>>,
}

fn lock(e: &Mutex<Engine>) -> MutexGuard<'_, Engine> {
    e.lock().unwrap_or_else(|e| e.into_inner())
}

fn open(api: &HidApi, unit: &Unit, col: &str) -> Result<HidDevice, String> {
    hid::interfaces(api, unit)
        .find(|d| d.interface_number() == 1 && d.path().to_string_lossy().to_lowercase().contains(col))
        .ok_or_else(|| format!("MI_01 {col} not found"))?
        .open_device(api)
        .map_err(|e| e.to_string())
}

/// Reads Col04 outside driver mode: Fn+Menu then reports `NEXT_PROFILE_CODE` instead of switching slots.
pub struct MenuListener {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl MenuListener {
    /// Opens Col04 and reports each Fn+Menu press to `sink` until dropped.
    pub fn start(api: &HidApi, unit: &Unit, sink: Sink) -> Result<Self, String> {
        let dev = open(api, unit, "col04")?;
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let thread = std::thread::spawn(move || {
            let mut held = Vec::new();
            let mut buf = [0u8; 64];
            while !flag.load(Ordering::SeqCst) {
                let Ok(n) = dev.read_timeout(&mut buf, POLL.as_millis() as i32) else { return };
                let Some(codes) = (n > 0).then(|| rapid::parse_razer(&buf[..n])).flatten() else { continue };
                if profiles::menu_pressed(&held, &codes) {
                    sink(Output::NextProfile);
                }
                held = codes;
            }
        });
        Ok(Self { stop, thread: Some(thread) })
    }

    /// The reader thread is still running; it ends when the keyboard goes away.
    pub fn alive(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }
}

impl Drop for MenuListener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl EngineHandle {
    /// Opens the report collections and starts reading; the keyboard only reports once in driver mode.
    /// `pad` is the gamepad's profile, its config and whether the user just asked for it.
    pub fn start(api: &HidApi, unit: &Unit, mut cfg: Config, sink: Sink, pad: (u32, crate::gamepad::Config, bool), gamepad: Arc<Mutex<crate::gamepad::Runtime>>) -> Result<Self, String> {
        let (profile, gamepad_config, request) = pad;
        let report = &unit.spec.analog.depth;
        let depth = open(api, unit, &report.collection)?;
        let razer = open(api, unit, "col04")?;
        // After the readers: a helper started for an engine that never runs would get no input.
        let mut runtime = gamepad.lock().unwrap_or_else(|e| e.into_inner());
        runtime.configure(profile, gamepad_config, request);
        runtime.config.configure(&mut cfg);
        drop(runtime);
        sys::opt_out_of_power_throttling();
        let timer = sys::TimerResolution::acquire();
        let engine = Arc::new(Mutex::new(Engine::new(cfg)));
        let stop = Arc::new(AtomicBool::new(false));
        let out = Arc::new(Out::default());
        hidout::register(&out, &sink);
        let spawn = |dev: HidDevice, feed: Feed| {
            let (engine, stop, sink, gamepad, out) = (engine.clone(), stop.clone(), sink.clone(), gamepad.clone(), out.clone());
            std::thread::spawn(move || {
                let _boost = sys::ThreadBoost::apply();
                let _ = std::panic::catch_unwind(AssertUnwindSafe(|| read(&dev, &engine, &stop, &sink, &out, feed)));
                // Not stopped by its owner: the watcher replaces the engine.
                if !stop.swap(true, Ordering::SeqCst) {
                    crate::wake::wake();
                }
                let mut way = out.lock();
                let released = {
                    let mut e = lock(&engine);
                    gamepad.lock().unwrap_or_else(|e| e.into_inner()).neutral();
                    e.release_all()
                };
                emit(&released, &sink, &mut way, None);
            })
        };
        let threads = vec![spawn(depth, Box::new(feed_depth(report.clone(), gamepad.clone()))), spawn(razer, Box::new(feed_razer))];
        let opener = open_keyboard(engine.clone(), stop.clone(), sink.clone(), out.clone());
        Ok(Self { engine, stop, threads, sink, out, _opener: opener, _wheel: Wheel::start(unit), _timer: timer, gamepad })
    }

    /// Stops typing and releases the held keys now; the readers exit only after their current read.
    /// The gamepad only goes neutral: the next engine reuses it without another UAC prompt.
    pub fn halt(&self) {
        let mut way = self.out.lock();
        let out = {
            let mut e = lock(&self.engine);
            self.stop.store(true, Ordering::SeqCst);
            self.gamepad.lock().unwrap_or_else(|e| e.into_inner()).neutral();
            e.release_all()
        };
        emit(&out, &self.sink, &mut way, None);
    }

    pub fn set_config(&self, mut cfg: Config, profile: u32, config: crate::gamepad::Config, request: bool) {
        let mut way = self.out.lock();
        let released = {
            let mut e = lock(&self.engine);
            let mut gamepad = self.gamepad.lock().unwrap_or_else(|e| e.into_inner());
            let released = if gamepad.config != config || gamepad.profile != profile || (config.enabled && request) { e.release_outputs() } else { Vec::new() };
            gamepad.configure(profile, config, request);
            gamepad.config.configure(&mut cfg);
            e.set_config(cfg);
            released
        };
        emit(&released, &self.sink, &mut way, None);
    }

    pub fn gamepad_input(&self) -> crate::gamepad::Input {
        self.gamepad.lock().unwrap_or_else(|e| e.into_inner()).input()
    }

    /// Keys go out through the virtual keyboard: they reach the secure desktop and elevated windows.
    pub fn driver(&self) -> bool {
        self.out.active()
    }

    /// The first try to claim the virtual keyboard has not ended yet.
    pub fn claiming(&self) -> bool {
        self.out.trying()
    }

    /// `false` once a reader lost the keyboard; the handle is then replaced.
    pub fn alive(&self) -> bool {
        !self.threads.iter().any(JoinHandle::is_finished)
    }
}

impl Drop for EngineHandle {
    fn drop(&mut self) {
        self.halt();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
        self.out.close();
    }
}

/// The thread claiming the virtual keyboard; dropping it stops the retries.
struct Opener {
    cancel: Option<Sender<()>>,
    /// Disconnects when the thread ends.
    done: Receiver<()>,
}

impl Drop for Opener {
    fn drop(&mut self) {
        self.cancel = None;
        let _ = self.done.recv_timeout(OPENER_WAIT);
    }
}

/// Claims the virtual keyboard off the caller's thread, since that blocks for up to 5 seconds,
/// and again at the pace of `hidout::claim` while it is not claimed. Without elevation it
/// cannot, so it does not try; `SendInput` types meanwhile.
fn open_keyboard(engine: Arc<Mutex<Engine>>, stop: Arc<AtomicBool>, sink: Sink, out: Arc<Out>) -> Opener {
    let (cancel, cancelled) = mpsc::channel::<()>();
    let (finished, done) = mpsc::channel::<()>();
    std::thread::spawn(move || {
        let _finished = finished;
        if !hidout::elevated() {
            out.tried();
            return sink(Output::KeyboardDriver);
        }
        // Starts polling the status, which `Device` reads without waiting.
        hidout::usable();
        let mut wait = Duration::ZERO;
        loop {
            if !matches!(cancelled.recv_timeout(wait), Err(RecvTimeoutError::Timeout)) {
                return;
            }
            wait = hidout::REOPEN;
            if out.active() {
                continue;
            }
            let may = hidout::claim().may_try(Instant::now());
            let attached = may && hidout::open().is_ok_and(|d| switch(&engine, &stop, &sink, &out, d));
            if stop.load(Ordering::SeqCst) {
                return;
            }
            let mut claim = hidout::claim();
            let now = Instant::now();
            if attached {
                claim.attached(now);
            } else {
                if may {
                    claim.failed(now);
                }
                wait = claim.wait(now);
            }
            drop(claim);
            let first = out.trying();
            out.tried();
            if attached || first {
                sink(Output::KeyboardDriver);
            }
        }
    });
    Opener { cancel: Some(cancel), done }
}

/// Moves typing to `device`. Keys held now went down through `SendInput`, which the driver
/// cannot release, so they go up there and down again through the driver: a held key stays held.
fn switch(engine: &Mutex<Engine>, stop: &AtomicBool, sink: &Sink, out: &Out, device: Box<dyn hidout::Device>) -> bool {
    let mut way = out.lock();
    {
        let mut e = lock(engine);
        if stop.load(Ordering::SeqCst) {
            return false;
        }
        e.set_repeat(false, Instant::now());
    }
    let Some(held) = way.hand_over(device) else { return false };
    send_input(&hidout::released(&held));
    emit(&held, sink, &mut way, None);
    true
}

fn feed_depth(r: DepthReport, gamepad: Arc<Mutex<crate::gamepad::Runtime>>) -> impl Fn(&mut Engine, &[u8], Instant) -> Vec<Output> {
    move |e, report, now| {
        let Some(d) = rapid::parse_depth(report, &r) else { return Vec::new() };
        gamepad.lock().unwrap_or_else(|e| e.into_inner()).feed(&d);
        let mut out = e.feed_depth(&d, now);
        out.extend(e.lead(&d));
        out
    }
}

fn feed_razer(e: &mut Engine, report: &[u8], _: Instant) -> Vec<Output> {
    rapid::parse_razer(report).map_or_else(Vec::new, |c| e.feed_razer(&c))
}

fn read(dev: &HidDevice, engine: &Mutex<Engine>, stop: &AtomicBool, sink: &Sink, out: &Out, feed: Feed) {
    let mut buf = [0u8; 64];
    while !stop.load(Ordering::SeqCst) {
        let wait = lock(engine).deadline().map_or(POLL, |d| d.saturating_duration_since(Instant::now()).min(POLL));
        // Round up; zero is an overdue repeat, polled without blocking.
        let Ok(n) = dev.read_timeout(&mut buf, wait.as_micros().div_ceil(1000) as i32) else { return };
        let now = Instant::now();
        let mut way = out.lock();
        let batch = {
            let mut e = lock(engine);
            // The other reader may have released every key already.
            if stop.load(Ordering::SeqCst) {
                return;
            }
            pass(&mut e, way.active(), &feed, &buf[..n], now)
        };
        emit(&batch, sink, &mut way, Some(now));
    }
}

/// One turn of a reader: the report, which may be empty, then whatever falls due.
fn pass(e: &mut Engine, driver: bool, feed: &Feed, report: &[u8], now: Instant) -> Vec<Output> {
    // Windows repeats a real keyboard's keys itself.
    e.set_repeat(!driver, now);
    let mut out = if report.is_empty() { Vec::new() } else { feed(e, report, now) };
    out.extend(e.tick(now));
    out
}

/// `read` is when the report behind `out` arrived, for the timing trace.
fn emit(out: &[Output], sink: &Sink, way: &mut Way, read: Option<Instant>) {
    #[cfg(debug_assertions)]
    sys::trace_emit(out.len());
    let typed = way.emit(out);
    match &typed {
        Typed::Driver => {}
        Typed::Absent => send_input(out),
        // Windows released what the driver held; the engine still holds it.
        Typed::Failed(held) => send_input(&[held.as_slice(), out].concat()),
    }
    #[cfg(debug_assertions)]
    if let Some(t) = read.filter(|_| out.iter().any(|o| matches!(o, Output::Key { .. } | Output::Mouse { .. } | Output::Media(_)))) {
        sys::trace_latency(typed == Typed::Driver, t);
    }
    #[cfg(not(debug_assertions))]
    let _ = read;
    if matches!(typed, Typed::Failed(_)) {
        sink(Output::KeyboardDriver);
    }
    for &o in out {
        if !matches!(o, Output::Key { .. } | Output::Mouse { .. } | Output::Media(_)) {
            sink(o);
        }
    }
}

fn send_input(out: &[Output]) {
    let mut inputs = Vec::new();
    for &o in out {
        match o {
            Output::Key { key, down } => key_input(key, down, &mut inputs),
            Output::Mouse { button, down } => inputs.extend(mouse_input(button, down)),
            Output::Media(m) => media_input(m, &mut inputs),
            _ => {}
        }
    }
    // One call per report: a call costs about 0.5 ms however many events it carries.
    send(&inputs);
    // Windows ignores an injected Win+L; the L still goes out, or the Win release opens Start.
    if out.iter().any(|o| matches!(o, Output::Key { key: L, down: true })) {
        let win: Vec<u16> = [VK_LWIN, VK_RWIN].into_iter().filter(|&vk| sys::key_down(vk)).collect();
        let modifiers = [VK_SHIFT, VK_CONTROL, VK_MENU].into_iter().any(sys::key_down);
        if locks(!win.is_empty(), modifiers) {
            // Injected keys never reach the lock screen, so a later release would leave Win held there.
            let up = |vk| keyboard(KEYBDINPUT { wVk: vk, wScan: 0, dwFlags: KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP, time: 0, dwExtraInfo: 0 });
            send(&win.into_iter().map(up).collect::<Vec<_>>());
            sys::lock_workstation();
        }
    }
}

/// Only a bare Win+L locks; with Shift, Ctrl or Alt it is a shortcut other apps may own.
fn locks(win: bool, modifiers: bool) -> bool {
    win && !modifiers
}

fn send(inputs: &[INPUT]) {
    sys::send_input(inputs);
}

fn mouse_input(button: Mouse, down: bool) -> Option<INPUT> {
    let pick = |d, u| if down { d } else { u };
    let (flags, data) = match button {
        Mouse::Left => (pick(MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP), 0),
        Mouse::Right => (pick(MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP), 0),
        Mouse::Middle => (pick(MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP), 0),
        Mouse::Back => (pick(MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP), u32::from(XBUTTON1)),
        Mouse::Forward => (pick(MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP), u32::from(XBUTTON2)),
        // One notch per press, like the firmware.
        Mouse::WheelUp | Mouse::WheelDown if !down => return None,
        Mouse::WheelUp => (MOUSEEVENTF_WHEEL, WHEEL_DELTA),
        Mouse::WheelDown => (MOUSEEVENTF_WHEEL, WHEEL_DELTA.wrapping_neg()),
    };
    let mi = MOUSEINPUT { dx: 0, dy: 0, mouseData: data, dwFlags: flags, time: 0, dwExtraInfo: 0 };
    Some(INPUT { r#type: INPUT_MOUSE, Anonymous: INPUT_0 { mi } })
}

fn keyboard(ki: KEYBDINPUT) -> INPUT {
    INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki } }
}

fn key_input(key: u8, down: bool, inputs: &mut Vec<INPUT>) {
    let up = if down { 0 } else { KEYEVENTF_KEYUP };
    if key == PAUSE {
        return inputs.push(keyboard(KEYBDINPUT { wVk: VK_PAUSE, wScan: 0, dwFlags: up, time: 0, dwExtraInfo: 0 }));
    }
    let Some(sc) = scancode(key) else { return };
    let ext = if sc > 0xFF { KEYEVENTF_EXTENDEDKEY } else { 0 };
    inputs.push(keyboard(KEYBDINPUT { wVk: 0, wScan: sc & 0xFF, dwFlags: KEYEVENTF_SCANCODE | ext | up, time: 0, dwExtraInfo: 0 }));
}

fn media_input(m: Media, inputs: &mut Vec<INPUT>) {
    let vk = match m {
        Media::Prev => VK_MEDIA_PREV_TRACK,
        Media::Play => VK_MEDIA_PLAY_PAUSE,
        Media::Next => VK_MEDIA_NEXT_TRACK,
        Media::Stop => VK_MEDIA_STOP,
        Media::Mute => VK_VOLUME_MUTE,
        Media::VolumeUp => VK_VOLUME_UP,
        Media::VolumeDown => VK_VOLUME_DOWN,
    };
    for flags in [KEYEVENTF_EXTENDEDKEY, KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP] {
        inputs.push(keyboard(KEYBDINPUT { wVk: vk, wScan: 0, dwFlags: flags, time: 0, dwExtraInfo: 0 }));
    }
}

/// A media key from outside the engine: through the driver while it types, so it follows the
/// keys before it.
pub(crate) fn send_media(m: Media) {
    let out = [Output::Media(m)];
    let engines = hidout::running();
    match hidout::active_of(&engines) {
        // Under the engine's lock, so a fallback to `SendInput` cannot interleave with its keys.
        Some((o, sink)) => emit(&out, sink, &mut o.lock(), None),
        None => send_input(&out),
    }
}

pub fn sleep() {
    sys::suspend();
}

/// Windows' own key repeat, which injected keys do not get.
pub fn repeat_timing() -> (Duration, Duration) {
    let (delay, speed) = sys::keyboard_repeat(1, 31);
    timing(delay, speed)
}

/// Delay 0..=3 is 250..=1000 ms; speed 0..=31 is about 2.5..=30 repeats a second.
fn timing(delay: u32, speed: u32) -> (Duration, Duration) {
    let rate = 2.5 + f64::from(speed.min(31)) * 27.5 / 31.0;
    (Duration::from_millis(250 * (u64::from(delay.min(3)) + 1)), Duration::from_micros((1e6 / rate).round() as u64))
}

/// Set-1 scancode of a fwID; `0xE0xx` marks an extended key.
fn scancode(id: u8) -> Option<u16> {
    Some(match id {
        1 => 0x29,
        2..=11 => 0x02 + u16::from(id - 2),
        12 => 0x0C,
        13 => 0x0D,
        14 => 0x7D,
        15 => 0x0E,
        16 => 0x0F,
        17..=26 => 0x10 + u16::from(id - 17),
        27 => 0x1A,
        28 => 0x1B,
        29 | 42 => 0x2B,
        30 => 0x3A,
        31..=39 => 0x1E + u16::from(id - 31),
        40 => 0x27,
        41 => 0x28,
        43 => 0x1C,
        44 => 0x2A,
        45 => 0x56,
        46..=52 => 0x2C + u16::from(id - 46),
        53 => 0x33,
        54 => 0x34,
        55 => 0x35,
        56 => 0x73,
        57 => 0x36,
        58 => 0x1D,
        59 => 0xE05C,
        60 => 0x38,
        61 => 0x39,
        62 => 0xE038,
        64 => 0xE01D,
        75 => 0xE052,
        76 => 0xE053,
        79 => 0xE04B,
        80 => 0xE047,
        81 => 0xE04F,
        83 => 0xE048,
        84 => 0xE050,
        85 => 0xE049,
        86 => 0xE051,
        89 => 0xE04D,
        90 => 0x45,
        91 => 0x47,
        92 => 0x4B,
        93 => 0x4F,
        95 => 0xE035,
        96 => 0x48,
        97 => 0x4C,
        98 => 0x50,
        99 => 0x52,
        100 => 0x37,
        101 => 0x49,
        102 => 0x4D,
        103 => 0x51,
        104 => 0x53,
        105 => 0x4A,
        106 => 0x4E,
        107 => 0x59,
        108 => 0xE01C,
        110 => 0x01,
        112..=121 => 0x3B + u16::from(id - 112),
        122 => 0x57,
        123 => 0x58,
        124 => 0xE037,
        125 => 0x46,
        127 => 0xE05B,
        129 => 0xE05D,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use razer_core::layout::Board;

    #[test]
    fn every_editable_key_has_an_output() {
        for board in [Board::Full, Board::Mini, Board::Tkl, Board::ProTkl] {
            for k in razer_core::layout::keys(board).into_iter().filter(|k| k.editable) {
                assert!(scancode(k.key).is_some() || k.key == PAUSE, "fwID {} {}", k.key, k.label);
            }
        }
    }

    fn engine() -> Engine {
        Engine::new(Config {
            act: [100; 256],
            fn_act: [100; 256],
            rapid: [None; 256],
            bind: [None; 256],
            fn_bind: [None; 256],
            repeat_delay: Duration::from_millis(500),
            repeat_interval: Duration::from_millis(33),
            macros: std::collections::BTreeMap::new(),
            snap: Vec::new(),
            snap_on: false,
            margin: 12,
        })
    }

    /// Any report presses A; an empty one only ticks.
    fn press_a() -> Feed {
        Box::new(|e, _, now| {
            let mut d = [0u8; 256];
            d[A as usize] = 150;
            e.feed_depth(&d, now)
        })
    }

    const A: u8 = 31;

    #[test]
    fn engine_repeats_only_without_the_driver() {
        let (feed, t) = (press_a(), Instant::now());
        let mut e = engine();
        assert_eq!(pass(&mut e, false, &feed, &[1], t), [Output::Key { key: A, down: true }]);
        assert_eq!(pass(&mut e, false, &feed, &[], t + Duration::from_millis(600)), [Output::Key { key: A, down: true }]);

        let mut e = engine();
        assert_eq!(pass(&mut e, true, &feed, &[1], t), [Output::Key { key: A, down: true }]);
        assert_eq!(e.deadline(), None);
        assert!(pass(&mut e, true, &feed, &[], t + Duration::from_secs(2)).is_empty());
    }

    #[test]
    fn lock_key_is_l() {
        assert_eq!(razer_core::keymap::by_name("L"), Some(L));
    }

    #[test]
    fn only_bare_win_l_locks() {
        assert!(locks(true, false));
        assert!(!locks(true, true));
        assert!(!locks(false, false));
    }

    #[test]
    fn repeat_timing_follows_windows_ranges() {
        assert_eq!(timing(0, 0), (Duration::from_millis(250), Duration::from_millis(400)));
        assert_eq!(timing(1, 31), (Duration::from_millis(500), Duration::from_micros(33_333)));
        assert_eq!(timing(9, 99), timing(3, 31));
    }

    /// Keyboard/Keypad usage to Set-1 make code, per Microsoft's keyboard scan code specification.
    fn set1(usage: u8) -> u16 {
        const LETTERS: [u16; 26] = [
            0x1E, 0x30, 0x2E, 0x20, 0x12, 0x21, 0x22, 0x23, 0x17, 0x24, 0x25, 0x26, 0x32, 0x31, 0x18, 0x19, 0x10, 0x13,
            0x1F, 0x14, 0x16, 0x2F, 0x11, 0x2D, 0x15, 0x2C,
        ];
        match usage {
            0x04..=0x1D => LETTERS[usize::from(usage - 0x04)],
            0x1E..=0x27 => 0x02 + u16::from(usage - 0x1E),
            0x28 => 0x1C,
            0x29 => 0x01,
            0x2A => 0x0E,
            0x2B => 0x0F,
            0x2C => 0x39,
            0x2D => 0x0C,
            0x2E => 0x0D,
            0x2F => 0x1A,
            0x30 => 0x1B,
            0x31 | 0x32 => 0x2B,
            0x33 => 0x27,
            0x34 => 0x28,
            0x35 => 0x29,
            0x36 => 0x33,
            0x37 => 0x34,
            0x38 => 0x35,
            0x39 => 0x3A,
            0x3A..=0x43 => 0x3B + u16::from(usage - 0x3A),
            0x44 => 0x57,
            0x45 => 0x58,
            0x46 => 0xE037,
            0x47 => 0x46,
            0x49 => 0xE052,
            0x4A => 0xE047,
            0x4B => 0xE049,
            0x4C => 0xE053,
            0x4D => 0xE04F,
            0x4E => 0xE051,
            0x4F => 0xE04D,
            0x50 => 0xE04B,
            0x51 => 0xE050,
            0x52 => 0xE048,
            0x53 => 0x45,
            0x54 => 0xE035,
            0x55 => 0x37,
            0x56 => 0x4A,
            0x57 => 0x4E,
            0x58 => 0xE01C,
            0x59 => 0x4F,
            0x5A => 0x50,
            0x5B => 0x51,
            0x5C => 0x4B,
            0x5D => 0x4C,
            0x5E => 0x4D,
            0x5F => 0x47,
            0x60 => 0x48,
            0x61 => 0x49,
            0x62 => 0x52,
            0x63 => 0x53,
            0x64 => 0x56,
            0x65 => 0xE05D,
            0x67 => 0x59,
            0x87 => 0x73,
            0x89 => 0x7D,
            0xE0 => 0x1D,
            0xE1 => 0x2A,
            0xE2 => 0x38,
            0xE3 => 0xE05B,
            0xE4 => 0xE01D,
            0xE5 => 0x36,
            0xE6 => 0xE038,
            0xE7 => 0xE05C,
            u => panic!("no Set-1 code for usage {u:#04x}"),
        }
    }

    /// Pause is sent by VK, the rest are Japanese/Korean keys `scancode()` does not cover.
    const NO_SCANCODE: [&str; 6] = ["PAUSE", "MUHENKAN", "KATAKANA_HIRAGANA", "HANJA", "HANGEUL", "HENKAN"];

    #[test]
    fn usage_agrees_with_scancode() {
        for id in 0..=255u8 {
            match (scancode(id), razer_core::keymap::usage(id)) {
                (Some(sc), Some(u)) => assert_eq!(set1(u), sc, "fwID {id}"),
                (Some(_), None) => panic!("fwID {id} has a scancode but no usage"),
                (None, Some(_)) => {
                    let name = razer_core::keymap::name(id).unwrap_or("?");
                    assert!(NO_SCANCODE.contains(&name), "fwID {id} {name} has a usage but no scancode");
                }
                (None, None) => {}
            }
        }
    }
}
