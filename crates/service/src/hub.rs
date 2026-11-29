//! Hands the engine's events to the clients allowed to see them. Key depth, the key codes of a
//! slot read and the HID log show what is typed, so they go only to a High window on the
//! console's unlocked desktop that asked for them.

use crate::desktop::Desktop;
use easyrazer_api::{Event, Level, Peer, Server, Subscription};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Weak};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// How often the pump looks whether it should stop.
const STOP_POLL: Duration = Duration::from_millis(200);

/// What of `event` reaches `peer`, if anything; `live` tells whether it sees what is typed.
fn route(
    event: &Event,
    peer: &Peer,
    subscription: Subscription,
    live: impl FnOnce() -> bool,
) -> Option<Event> {
    let high = peer.level >= Level::High;
    match event {
        Event::LanguageChanged => Some(event.clone()),
        Event::KeyDepth { .. } => (high && subscription.depth && live()).then(|| event.clone()),
        Event::HidLog { .. } => (high && subscription.hid_log && live()).then(|| event.clone()),
        Event::ReadProgress {
            id,
            done,
            total,
            key,
        } if high => Some(Event::ReadProgress {
            id: id.clone(),
            done: *done,
            total: *total,
            key: key.filter(|_| subscription.depth && live()),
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
        live: Arc<Desktop>,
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

fn pump(events: &Receiver<Event>, server: &Weak<Server>, live: &Desktop, stop: &AtomicBool) {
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
        server.deliver(|peer, subscription| route(&event, peer, subscription, || sees(peer)));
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
    fn key_depth_needs_high_a_subscription_and_the_console() {
        let high = peer(Level::High, 1);
        assert_eq!(route(&depth(), &high, ALL, || true), Some(depth()));
        assert_eq!(route(&depth(), &peer(Level::Medium, 1), ALL, || true), None);
        assert_eq!(
            route(&depth(), &high, Subscription::default(), || true),
            None
        );
        assert_eq!(route(&depth(), &high, ALL, || false), None);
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
        assert_eq!(route(&event, &high, ALL, || true), Some(event.clone()));
        assert_eq!(route(&event, &high, depth_only, || true), None);
        assert_eq!(route(&event, &high, ALL, || false), None);
        assert_eq!(route(&event, &peer(Level::Medium, 1), ALL, || true), None);
    }

    #[test]
    fn a_slot_read_loses_its_key_off_the_console() {
        let high = peer(Level::High, 1);
        let read = progress(Some((31, 1.5)));
        assert_eq!(route(&read, &high, ALL, || true), Some(read.clone()));
        assert_eq!(route(&read, &high, ALL, || false), Some(progress(None)));
        let unsubscribed = Subscription::default();
        assert_eq!(
            route(&read, &high, unsubscribed, || true),
            Some(progress(None))
        );
        assert_eq!(route(&read, &peer(Level::Medium, 1), ALL, || true), None);
    }

    #[test]
    fn medium_hears_only_the_language() {
        let medium = peer(Level::Medium, 1);
        assert_eq!(
            route(&Event::LanguageChanged, &medium, ALL, || true),
            Some(Event::LanguageChanged)
        );
        assert_eq!(route(&Event::Devices, &medium, ALL, || true), None);
        assert_eq!(route(&Event::SettingsChanged, &medium, ALL, || true), None);
        let high = peer(Level::High, 2);
        assert_eq!(
            route(&Event::Devices, &high, Subscription::default(), || false),
            Some(Event::Devices)
        );
    }
}
