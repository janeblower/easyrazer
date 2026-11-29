//! The client's notice queue. Stream events go stale, so when too many of them pile up the
//! oldest are dropped; every other notice is kept.

use crate::lock;
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const STALE_LIMIT: usize = 4096;

struct State<T> {
    items: VecDeque<T>,
    stale: usize,
    closed: bool,
}

struct Queue<T> {
    state: Mutex<State<T>>,
    ready: Condvar,
    limit: usize,
    is_stale: fn(&T) -> bool,
}

/// The receiving end; empty and closed once the client is dropped.
pub struct Receiver<T>(Arc<Queue<T>>);

/// The sending end, kept by the client.
pub(crate) struct Sender<T>(Arc<Queue<T>>);

pub(crate) fn channel<T>(is_stale: fn(&T) -> bool) -> (Sender<T>, Receiver<T>) {
    bounded(STALE_LIMIT, is_stale)
}

fn bounded<T>(limit: usize, is_stale: fn(&T) -> bool) -> (Sender<T>, Receiver<T>) {
    let queue = Arc::new(Queue {
        state: Mutex::new(State {
            items: VecDeque::new(),
            stale: 0,
            closed: false,
        }),
        ready: Condvar::new(),
        limit,
        is_stale,
    });
    (Sender(queue.clone()), Receiver(queue))
}

impl<T> Sender<T> {
    pub(crate) fn send(&self, item: T) {
        let queue = &self.0;
        let mut state = lock(&queue.state);
        if (queue.is_stale)(&item) {
            if state.stale >= queue.limit
                && let Some(oldest) = state.items.iter().position(queue.is_stale)
            {
                state.items.remove(oldest);
                state.stale -= 1;
            }
            state.stale += 1;
        }
        state.items.push_back(item);
        queue.ready.notify_one();
    }
}

impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        lock(&self.0.state).closed = true;
        self.0.ready.notify_all();
    }
}

impl<T> Receiver<T> {
    fn take(&self, state: &mut State<T>) -> Option<T> {
        let item = state.items.pop_front()?;
        if (self.0.is_stale)(&item) {
            state.stale -= 1;
        }
        Some(item)
    }

    /// The next notice; `None` once the client is gone.
    pub fn recv(&self) -> Option<T> {
        let mut state = lock(&self.0.state);
        loop {
            if let Some(item) = self.take(&mut state) {
                return Some(item);
            }
            if state.closed {
                return None;
            }
            state = self.0.ready.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// The next notice within `timeout`.
    pub fn recv_timeout(&self, timeout: Duration) -> Option<T> {
        let deadline = Instant::now() + timeout;
        let mut state = lock(&self.0.state);
        loop {
            if let Some(item) = self.take(&mut state) {
                return Some(item);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if state.closed || left.is_zero() {
                return None;
            }
            state = self
                .0
                .ready
                .wait_timeout(state, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    pub fn try_recv(&self) -> Option<T> {
        self.take(&mut lock(&self.0.state))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn odd(n: &u32) -> bool {
        n % 2 == 1
    }

    #[test]
    fn oldest_stale_items_are_dropped_and_the_rest_kept() {
        let (sender, receiver) = bounded(2, odd);
        for n in [1, 2, 3, 4, 5, 6, 7] {
            sender.send(n);
        }
        let got: Vec<u32> = std::iter::from_fn(|| receiver.try_recv()).collect();
        assert_eq!(got, [2, 4, 5, 6, 7]);
        sender.send(9);
        sender.send(11);
        sender.send(13);
        let got: Vec<u32> = std::iter::from_fn(|| receiver.try_recv()).collect();
        assert_eq!(got, [11, 13]);
    }

    #[test]
    fn receiver_ends_when_the_sender_goes() {
        let (sender, receiver) = bounded(2, odd);
        sender.send(2);
        drop(sender);
        assert_eq!(receiver.recv(), Some(2));
        assert_eq!(receiver.recv(), None);
        assert_eq!(receiver.recv_timeout(Duration::from_secs(1)), None);
    }
}
