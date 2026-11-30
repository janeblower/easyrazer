//! The key engine on Windows: reads depth and Razer reports, types through hidshim's virtual
//! keyboard where it can open it and with `SendInput` otherwise.

use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use hidapi::HidApi;
use razer_core::hid::{self, HidFile, Share, Unit};
use razer_core::profiles;
use razer_core::analog::DepthReport;
use razer_core::rapid::{self, Config, Engine, Media, Output};

use crate::gamepad::Layout as _;
use crate::hidout::{self, Out, Typed, Way};
use crate::fallback::send_input;
use crate::sys;

use crate::wheel::Wheel;

/// Actions the engine cannot perform itself: they need the control channel or the OS.
pub type Sink = Arc<dyn Fn(Output) + Send + Sync>;

/// Longest a reader blocks, so a stop request is noticed.
const POLL: Duration = Duration::from_millis(100);
/// How long a stopping engine waits for a claim in progress; one that takes longer lets the
/// keyboard go as soon as it has it.
const OPENER_WAIT: Duration = Duration::from_millis(100);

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

/// Opens the depth collection: exclusively where nobody holds it yet.
pub fn open_depth(api: &HidApi, unit: &Unit) -> Result<HidFile, String> {
    open(api, unit, &unit.spec.analog.depth.collection, Share::Exclusive)
}

/// Opens an MI_01 collection for reading: exclusively if `share` asks and nobody holds it.
fn open(api: &HidApi, unit: &Unit, col: &str, share: Share) -> Result<HidFile, String> {
    let info = hid::interfaces(api, unit)
        .find(|d| d.interface_number() == 1 && d.path().to_string_lossy().to_lowercase().contains(col))
        .ok_or_else(|| format!("MI_01 {col} not found"))?;
    match share {
        Share::Exclusive => HidFile::open(info.path(), true),
        Share::Shared => HidFile::open_as(info.path(), Share::Shared, true),
    }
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
        // Shared: the engine opens it too while this listener lives.
        let dev = open(api, unit, "col04", Share::Shared)?;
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
    /// Starts reading `depth`, which the device holds open, and opens Col04; the keyboard only
    /// reports once in driver mode. `pad` is the gamepad's profile, its config and whether the
    /// user just asked for it.
    #[allow(clippy::too_many_arguments)]
    pub fn start(api: &HidApi, unit: &Unit, depth: Arc<HidFile>, mut cfg: Config, sink: Sink, pad: (u32, crate::gamepad::Config, bool), gamepad: Arc<Mutex<crate::gamepad::Runtime>>) -> Result<Self, String> {
        let (profile, gamepad_config, request) = pad;
        let report = &unit.spec.analog.depth;
        // Reports queued while no engine read are stale.
        depth.flush().map_err(|e| e.to_string())?;
        let razer = Arc::new(open(api, unit, "col04", Share::Shared)?);
        // After the readers: a helper started for an engine that never runs would get no input.
        let mut runtime = gamepad.lock().unwrap_or_else(|e| e.into_inner());
        runtime.configure(profile, gamepad_config, request);
        runtime.config.configure(&mut cfg);
        drop(runtime);
        sys::opt_out_of_power_throttling();
        let timer = sys::TimerResolution::acquire();
        let mut engine = Engine::new(cfg);
        engine.set_plain(crate::device::plain());
        let engine = Arc::new(Mutex::new(engine));
        let stop = Arc::new(AtomicBool::new(false));
        let out = Arc::new(Out::default());
        hidout::register(&out, &sink);
        let spawn = |dev: Arc<HidFile>, feed: Feed| {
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

    /// Each key types itself or nothing while `on`; what is held that a key would not type
    /// itself goes up now, so nothing stays pressed across the switch.
    pub fn set_plain(&self, on: bool) {
        let mut way = self.out.lock();
        let released = lock(&self.engine).set_plain(on);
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
            let opened = if may { Some(hidout::open()) } else { None };
            let (attached, refusal) = match opened {
                Some(Ok(d)) => (switch(&engine, &stop, &sink, &out, d), None),
                Some(Err(e)) => (false, Some(e)),
                None => (false, None),
            };
            if stop.load(Ordering::SeqCst) {
                return;
            }
            let mut claim = hidout::claim();
            let now = Instant::now();
            if attached {
                claim.attached(now);
            } else {
                match &refusal {
                    Some(e) => claim.refused(e, now),
                    None if may => claim.failed(now),
                    None => {}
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

fn read(dev: &HidFile, engine: &Mutex<Engine>, stop: &AtomicBool, sink: &Sink, out: &Out, feed: Feed) {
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
            // Before anything is typed, macro steps included: the context may have turned
            // privileged since the service last said so.
            let mut batch = e.set_plain(crate::device::plain());
            batch.extend(pass(&mut e, way.active(), &feed, &buf[..n], now));
            batch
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

/// The user's key repeat setting as the tray helper read it in the user's session: the service
/// has none of its own that means anything.
static REPEAT: Mutex<Option<(u32, u32)>> = Mutex::new(None);

/// `None` goes back to this process's own setting.
pub fn set_repeat(setting: Option<(u32, u32)>) {
    *REPEAT.lock().unwrap_or_else(|e| e.into_inner()) = setting;
}

/// Windows' own key repeat, which injected keys do not get.
pub fn repeat_timing() -> (Duration, Duration) {
    let set = *REPEAT.lock().unwrap_or_else(|e| e.into_inner());
    let (delay, speed) = set.unwrap_or_else(|| sys::keyboard_repeat(1, 31));
    timing(delay, speed)
}

/// Delay 0..=3 is 250..=1000 ms; speed 0..=31 is about 2.5..=30 repeats a second.
fn timing(delay: u32, speed: u32) -> (Duration, Duration) {
    let rate = 2.5 + f64::from(speed.min(31)) * 27.5 / 31.0;
    (Duration::from_millis(250 * (u64::from(delay.min(3)) + 1)), Duration::from_micros((1e6 / rate).round() as u64))
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn repeat_timing_follows_windows_ranges() {
        assert_eq!(timing(0, 0), (Duration::from_millis(250), Duration::from_millis(400)));
        assert_eq!(timing(1, 31), (Duration::from_millis(500), Duration::from_micros(33_333)));
        assert_eq!(timing(9, 99), timing(3, 31));
    }
}
