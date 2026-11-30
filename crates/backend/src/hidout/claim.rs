//! Claiming hidshim's keyboard: whether this process may, how often it tries, and the driver
//! behind the claim.

use std::io;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use super::Device;
#[cfg(feature = "keyboard")]
use super::Report;

const HIGH_INTEGRITY: u32 = 0x3000;
/// The first wait after a failed claim, and how often a running engine checks its claim.
pub const REOPEN: Duration = Duration::from_secs(10);
const CLAIM_MAX: Duration = Duration::from_secs(5 * 60);
/// A driver up this long failed for a new reason, not the old one again.
const CLAIM_STEADY: Duration = Duration::from_secs(60);
#[cfg(feature = "keyboard")]
const STATUS_POLL: Duration = Duration::from_secs(5);

/// Paces claims of the keyboard so a driver that opens and fails again does not flap between
/// ways: after a failure the next try waits twice as long as the last, up to `CLAIM_MAX`, and a
/// driver that ran for `CLAIM_STEADY` starts the pace over.
#[derive(Debug, Default)]
pub struct Claim {
    delay: Duration,
    up: Option<Instant>,
    retry_at: Option<Instant>,
    /// The last claim was refused because the driver speaks another protocol.
    incompatible: bool,
}

impl Claim {
    const fn new() -> Self {
        Self { delay: Duration::ZERO, up: None, retry_at: None, incompatible: false }
    }

    pub fn attached(&mut self, now: Instant) {
        self.up = Some(now);
        self.retry_at = None;
        self.incompatible = false;
    }

    /// Whether the driver installed speaks a protocol this build does not: only an update of
    /// EasyRazer or of the driver fixes it.
    pub fn incompatible(&self) -> bool {
        self.incompatible
    }

    /// A claim failed with `error`.
    pub fn refused(&mut self, error: &io::Error, now: Instant) {
        self.failed(now);
        self.incompatible = error.kind() == io::ErrorKind::Unsupported;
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

/// The process-wide pace of claims, shared by every engine it runs.
pub fn claim() -> MutexGuard<'static, Claim> {
    CLAIM.lock().unwrap_or_else(|e| e.into_inner())
}

/// The process may claim the keyboard: hidshim 1.0 lets only SYSTEM, which the service is.
pub fn system() -> bool {
    static SYSTEM: OnceLock<bool> = OnceLock::new();
    *SYSTEM.get_or_init(|| crate::sys::is_system(crate::sys::current_process()))
}

/// The process may change the drivers: it runs elevated or as SYSTEM.
pub fn elevated() -> bool {
    static ELEVATED: OnceLock<bool> = OnceLock::new();
    *ELEVATED.get_or_init(|| crate::sys::integrity(crate::sys::current_process()).is_some_and(|l| l >= HIGH_INTEGRITY))
}

/// The keyboard is installed and running, this process may claim it and no recent claim
/// failed, so keys will reach elevated windows too. Cheap: the status is polled elsewhere.
pub fn usable() -> bool {
    system() && ready() == Some(true) && claim().may_try(Instant::now())
}

/// The last polled status of the keyboard; polling starts on the first call and reads `None`
/// until it answers. A change of status starts the pace of claims over.
#[cfg(feature = "keyboard")]
pub fn ready() -> Option<bool> {
    use std::sync::atomic::{AtomicU8, Ordering};
    const UNKNOWN: u8 = 0;
    static READY: AtomicU8 = AtomicU8::new(UNKNOWN);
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
                READY.store(1 + u8::from(now), Ordering::Release);
                std::thread::sleep(STATUS_POLL);
            }
        });
    });
    match READY.load(Ordering::Acquire) {
        UNKNOWN => None,
        r => Some(r == 2),
    }
}

#[cfg(not(feature = "keyboard"))]
pub fn ready() -> Option<bool> {
    Some(false)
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
        let mut s = hidshim::KeyboardState::default();
        s.consumer = r.consumer;
        s.buttons = r.buttons;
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
}
