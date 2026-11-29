//! Hands the engine's events to the clients allowed to see them. Key depth, the key codes of a
//! slot read and the HID log show what is typed, so they go only to a High window on the
//! console's unlocked desktop that asked for them.

use easyrazer_api::{Event, Level, Peer, Server, Subscription};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use windows_service::service::{SessionChangeParam, SessionChangeReason};

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// How often the pump looks whether it should stop.
const STOP_POLL: Duration = Duration::from_millis(200);

/// Sessions whose desktop is locked, from the service's session notices. `secure` of the
/// design until the desktop watch of D4 replaces it.
pub struct Live {
    locked: Mutex<BTreeSet<u32>>,
}

impl Live {
    /// Starts from what Windows says of the console's session now: a service started while it
    /// is locked gets no notice of that lock.
    pub fn new() -> Self {
        let live = Self {
            locked: Mutex::default(),
        };
        if let Some(console) = crate::sys::console_session() {
            live.recheck(console);
        }
        live
    }

    /// A session Windows says nothing about counts as locked.
    fn recheck(&self, session: u32) {
        let mut locked = lock(&self.locked);
        if crate::sys::session_locked(session) == Some(false) {
            locked.remove(&session);
        } else {
            locked.insert(session);
        }
    }

    pub fn session_changed(&self, change: &SessionChangeParam) {
        let session = change.notification.session_id;
        match change.reason {
            SessionChangeReason::SessionLock => {
                lock(&self.locked).insert(session);
            }
            SessionChangeReason::SessionUnlock => {
                lock(&self.locked).remove(&session);
            }
            SessionChangeReason::SessionLogoff | SessionChangeReason::SessionTerminate => {
                lock(&self.locked).remove(&session);
            }
            _ => self.recheck(session),
        }
    }

    /// Whether `peer` may see what is typed now.
    pub fn sees_input(&self, peer: &Peer) -> bool {
        sees_input(peer, crate::sys::console_session(), &lock(&self.locked))
    }

    /// `sees_input` for many clients at one moment.
    fn view(&self) -> impl Fn(&Peer) -> bool {
        let (console, locked) = (crate::sys::console_session(), lock(&self.locked).clone());
        move |peer| sees_input(peer, console, &locked)
    }
}

fn sees_input(peer: &Peer, console: Option<u32>, locked: &BTreeSet<u32>) -> bool {
    peer.level >= Level::High && console == Some(peer.session) && !locked.contains(&peer.session)
}

/// What of `event` reaches `peer`, if anything; `live` is `sees_input` for it.
fn route(event: &Event, peer: &Peer, subscription: Subscription, live: bool) -> Option<Event> {
    let high = peer.level >= Level::High;
    match event {
        Event::LanguageChanged => Some(event.clone()),
        Event::KeyDepth { .. } => (high && subscription.depth && live).then(|| event.clone()),
        Event::HidLog { .. } => (high && subscription.hid_log && live).then(|| event.clone()),
        Event::ReadProgress {
            id,
            done,
            total,
            key,
        } if high => Some(Event::ReadProgress {
            id: id.clone(),
            done: *done,
            total: *total,
            key: key.filter(|_| subscription.depth && live),
        }),
        _ => high.then(|| event.clone()),
    }
}

/// Forwards the engine's events until stopped.
pub struct Pump {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Pump {
    pub fn start(
        events: Receiver<Event>,
        server: Weak<Server>,
        live: Arc<Live>,
    ) -> std::io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let stop = stop.clone();
            thread::Builder::new()
                .name("event hub".into())
                .spawn(move || pump(&events, &server, &live, &stop))?
        };
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for Pump {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn pump(events: &Receiver<Event>, server: &Weak<Server>, live: &Live, stop: &AtomicBool) {
    while !stop.load(Ordering::Acquire) {
        let event = match events.recv_timeout(STOP_POLL) {
            Ok(event) => event,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        let Some(server) = server.upgrade() else {
            return;
        };
        let sees = live.view();
        server.deliver(|peer, subscription| route(&event, peer, subscription, sees(peer)));
    }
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

    const ALL: Subscription = Subscription {
        depth: true,
        hid_log: true,
    };

    fn depth() -> Event {
        Event::KeyDepth {
            id: "k".into(),
            key: 31,
            depth: 100,
            travel: 120,
            down: true,
        }
    }

    fn progress(key: Option<(u8, f32)>) -> Event {
        Event::ReadProgress {
            id: "k".into(),
            done: 1,
            total: 2,
            key,
        }
    }

    #[test]
    fn input_is_seen_only_by_high_on_the_unlocked_console() {
        let none = BTreeSet::new();
        assert!(sees_input(&peer(Level::High, 1), Some(1), &none));
        assert!(!sees_input(&peer(Level::Medium, 1), Some(1), &none));
        assert!(!sees_input(&peer(Level::High, 2), Some(1), &none));
        assert!(!sees_input(&peer(Level::High, 1), None, &none));
        assert!(!sees_input(&peer(Level::High, 1), Some(1), &[1].into()));
    }

    #[test]
    fn key_depth_needs_high_a_subscription_and_the_console() {
        let high = peer(Level::High, 1);
        assert_eq!(route(&depth(), &high, ALL, true), Some(depth()));
        assert_eq!(route(&depth(), &peer(Level::Medium, 1), ALL, true), None);
        assert_eq!(route(&depth(), &high, Subscription::default(), true), None);
        assert_eq!(route(&depth(), &high, ALL, false), None);
    }

    #[test]
    fn hid_log_needs_its_own_subscription() {
        let event = Event::HidLog {
            id: "k".into(),
            entry: Default::default(),
        };
        let high = peer(Level::High, 1);
        let depth_only = Subscription {
            depth: true,
            hid_log: false,
        };
        assert_eq!(route(&event, &high, ALL, true), Some(event.clone()));
        assert_eq!(route(&event, &high, depth_only, true), None);
        assert_eq!(route(&event, &high, ALL, false), None);
        assert_eq!(route(&event, &peer(Level::Medium, 1), ALL, true), None);
    }

    #[test]
    fn a_slot_read_loses_its_key_off_the_console() {
        let high = peer(Level::High, 1);
        let read = progress(Some((31, 1.5)));
        assert_eq!(route(&read, &high, ALL, true), Some(read.clone()));
        assert_eq!(route(&read, &high, ALL, false), Some(progress(None)));
        let unsubscribed = Subscription::default();
        assert_eq!(
            route(&read, &high, unsubscribed, true),
            Some(progress(None))
        );
        assert_eq!(route(&read, &peer(Level::Medium, 1), ALL, true), None);
    }

    #[test]
    fn medium_hears_only_the_language() {
        let medium = peer(Level::Medium, 1);
        assert_eq!(
            route(&Event::LanguageChanged, &medium, ALL, true),
            Some(Event::LanguageChanged)
        );
        assert_eq!(route(&Event::Devices, &medium, ALL, true), None);
        assert_eq!(route(&Event::SettingsChanged, &medium, ALL, true), None);
        let high = peer(Level::High, 2);
        assert_eq!(
            route(&Event::Devices, &high, Subscription::default(), false),
            Some(Event::Devices)
        );
    }
}
