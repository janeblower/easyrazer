//! Which sessions have a user and which are locked, from the service's session notices.
//!
//! The console's session owns what is live: key depth, the fallback path and the wheel. With
//! nobody logged on there, the keyboards stay in hardware mode.

use crate::sys::SessionState;
use std::collections::BTreeSet;
use windows_service::service::SessionChangeReason;

/// What a session notice means here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    Lock,
    Unlock,
    Logon,
    /// Logoff or the session's end: its user and windows are gone.
    Logoff,
    /// Console or remote connects and disconnects: ask Windows how the session is now.
    Other,
}

impl From<SessionChangeReason> for Change {
    fn from(reason: SessionChangeReason) -> Self {
        match reason {
            SessionChangeReason::SessionLock => Change::Lock,
            SessionChangeReason::SessionUnlock => Change::Unlock,
            SessionChangeReason::SessionLogon => Change::Logon,
            SessionChangeReason::SessionLogoff | SessionChangeReason::SessionTerminate => {
                Change::Logoff
            }
            _ => Change::Other,
        }
    }
}

#[derive(Debug, Default)]
pub struct Sessions {
    users: BTreeSet<u32>,
    locked: BTreeSet<u32>,
}

impl Sessions {
    /// Takes what Windows says of `session`; a session it says nothing of counts as locked.
    pub fn learn(&mut self, session: u32, state: Option<SessionState>) {
        match state {
            Some(state) => {
                set(&mut self.users, session, state.user);
                set(&mut self.locked, session, state.locked != Some(false));
            }
            None => {
                self.locked.insert(session);
            }
        }
    }

    /// Applies a notice for `session`; `ask` reads its state from Windows when the notice
    /// alone does not tell. Returns whether the session's user left.
    pub fn apply(
        &mut self,
        session: u32,
        change: Change,
        ask: impl FnOnce() -> Option<SessionState>,
    ) -> bool {
        match change {
            Change::Lock => {
                self.locked.insert(session);
            }
            Change::Unlock => {
                self.locked.remove(&session);
            }
            Change::Logon => {
                self.users.insert(session);
                self.locked.remove(&session);
            }
            Change::Logoff => {
                self.users.remove(&session);
                self.locked.remove(&session);
                return true;
            }
            Change::Other => self.learn(session, ask()),
        }
        false
    }

    pub fn locked(&self, session: u32) -> bool {
        self.locked.contains(&session)
    }

    /// Whether the keyboards stay in hardware mode: the console has nobody logged on. `None`
    /// while the console is between sessions, when nothing should change.
    pub fn parked(&self, console: Option<u32>) -> Option<bool> {
        console.map(|console| !self.users.contains(&console))
    }
}

fn set(sessions: &mut BTreeSet<u32>, session: u32, on: bool) {
    if on {
        sessions.insert(session);
    } else {
        sessions.remove(&session);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const UNLOCKED: SessionState = SessionState {
        user: true,
        locked: Some(false),
    };
    const LOGON_SCREEN: SessionState = SessionState {
        user: false,
        locked: Some(true),
    };

    fn never() -> Option<SessionState> {
        panic!("the notice alone tells")
    }

    #[test]
    fn the_console_is_parked_until_someone_logs_on() {
        let mut s = Sessions::default();
        s.learn(1, Some(LOGON_SCREEN));
        assert_eq!(s.parked(Some(1)), Some(true));
        assert!(!s.apply(1, Change::Logon, never));
        assert_eq!(s.parked(Some(1)), Some(false));
        assert!(!s.locked(1));
    }

    #[test]
    fn lock_and_unlock_follow_the_notices() {
        let mut s = Sessions::default();
        s.learn(1, Some(UNLOCKED));
        s.apply(1, Change::Lock, never);
        assert!(s.locked(1));
        assert_eq!(
            s.parked(Some(1)),
            Some(false),
            "a locked user is still logged on"
        );
        s.apply(1, Change::Unlock, never);
        assert!(!s.locked(1));
    }

    #[test]
    fn logoff_ends_the_user_and_parks_the_console() {
        let mut s = Sessions::default();
        s.learn(1, Some(UNLOCKED));
        s.apply(1, Change::Lock, never);
        assert!(s.apply(1, Change::Logoff, never));
        assert!(!s.locked(1));
        assert_eq!(s.parked(Some(1)), Some(true));
    }

    #[test]
    fn fast_user_switching_moves_the_console() {
        let mut s = Sessions::default();
        s.learn(1, Some(UNLOCKED));
        s.apply(1, Change::Lock, never);
        // The switch: a fresh logon screen session takes the console, then the second user.
        s.apply(3, Change::Other, || Some(LOGON_SCREEN));
        assert_eq!(s.parked(Some(3)), Some(true));
        s.apply(3, Change::Logon, never);
        assert_eq!(s.parked(Some(3)), Some(false));
        assert!(s.locked(1), "the first user stays locked in the background");
        assert_eq!(s.parked(None), None, "between sessions nothing changes");
    }

    #[test]
    fn an_unknown_session_counts_as_locked() {
        let mut s = Sessions::default();
        s.learn(2, Some(UNLOCKED));
        s.apply(2, Change::Other, || None);
        assert!(s.locked(2));
        assert_eq!(s.parked(Some(2)), Some(false), "its user is not forgotten");
        s.learn(
            2,
            Some(SessionState {
                user: true,
                locked: None,
            }),
        );
        assert!(s.locked(2));
    }

    #[test]
    fn remote_sessions_never_unpark_the_console() {
        let mut s = Sessions::default();
        s.learn(1, Some(LOGON_SCREEN));
        s.apply(2, Change::Logon, never);
        assert_eq!(s.parked(Some(1)), Some(true));
    }
}
