//! Protocol between the EasyRazer service and its clients: the message envelope, the
//! request list, framing and the named-pipe transport on both ends.

#[macro_use]
mod macros;
mod client;
pub mod dto;
pub mod frame;
pub mod gamepad;
pub mod i18n;
pub mod layout;
mod methods;
mod notices;
mod pipe;
mod server;
pub mod settings;
#[cfg(test)]
mod transport_tests;

pub use client::{Client, Notice, Notices, Options, Trust};
pub use methods::{Api, Handler, Request, dispatch};
pub use pipe::PIPE_SDDL;
pub use server::{Peer, Server, Subscription};

use serde::{Deserialize, Serialize};

/// Bumped on every incompatible change to the envelope or a request.
pub const PROTO: u32 = 1;

/// The service's pipe.
pub const PIPE_NAME: &str = r"\\.\pipe\EasyRazer";

/// The service's name in the SCM; clients check the pipe server is its process.
pub const SERVICE_NAME: &str = "EasyRazer";

/// Error text for calls a client's integrity level does not allow.
pub const ACCESS_DENIED: &str = "access denied";

/// Error text for calls that did not reach the service or lost it midway.
pub const UNAVAILABLE: &str = "service unavailable";

/// Error text for calls over the per-connection or service-wide concurrency limit.
pub const BUSY: &str = "busy";

/// Error text for calls whose handler failed without an answer, as by panicking.
pub const INTERNAL: &str = "internal error";

/// Error text for key input asked from off the console's unlocked desktop.
pub const NOT_LIVE: &str = "key input is shown only on the console's unlocked desktop";

const ERROR_SERVICE_DOES_NOT_EXIST: i32 = 1060;

/// Whether the EasyRazer service is installed, running or not.
pub fn service_installed() -> bool {
    match pipe::service_pid(SERVICE_NAME) {
        Ok(_) => true,
        Err(e) => e.raw_os_error() != Some(ERROR_SERVICE_DOES_NOT_EXIST),
    }
}

/// Locks `mutex` even if a thread panicked while holding it: one failed connection must
/// not take the others down.
pub(crate) fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Role {
    Window,
    Tray,
    Launcher,
}

/// What a client may do, from the integrity level of its token, never from its `Role`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Level {
    Medium,
    High,
}

const RID_MEDIUM: u32 = 0x2000;
const RID_HIGH: u32 = 0x3000;

/// The level of a client token with integrity RID `rid`; `None` for clients the service
/// refuses outright: below Medium, or in an AppContainer at any level.
pub fn level(rid: u32, app_container: bool) -> Option<Level> {
    match rid {
        _ if app_container => None,
        RID_HIGH.. => Some(Level::High),
        RID_MEDIUM.. => Some(Level::Medium),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ClientMsg {
    Hello {
        proto: u32,
        role: Role,
        version: String,
    },
    Call {
        id: u64,
        req: Request,
    },
    /// Depth and HID log streams; honored for High clients only.
    Subscribe {
        depth: bool,
        hid_log: bool,
    },
    /// From the tray helper; never answered.
    Helper(Helper),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ServerMsg {
    Welcome {
        proto: u32,
        version: String,
        level: Level,
    },
    /// Sent instead of `Welcome` when `Hello.proto` differs; the service then closes.
    Incompatible {
        proto: u32,
        version: String,
    },
    Reply {
        id: u64,
        value: Result<serde_json::Value, String>,
    },
    Event(Event),
    Tray(TrayCmd),
}

/// What the service tells its clients without being asked.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Event {
    Status(dto::Status),
    /// The keyboard list or the picked keyboard changed.
    Devices,
    KeyDepth {
        id: String,
        key: u8,
        depth: u8,
        travel: u8,
        down: bool,
    },
    /// A slot is being read; `key` is the press point just read.
    ReadProgress {
        id: String,
        done: usize,
        total: usize,
        key: Option<(u8, f32)>,
    },
    HidLog {
        id: String,
        entry: razer_core::logged::Entry,
    },
    SettingsChanged,
    LanguageChanged,
    SnapTap {
        id: String,
        on: bool,
    },
    GamepadEnabled {
        id: String,
        profile: u32,
        enabled: bool,
    },
    /// The engine types through the virtual keyboard (`true`) or `SendInput`, after it claimed
    /// the keyboard, could not, or the driver failed.
    KeyboardDriver {
        id: String,
        active: bool,
    },
    Error(String),
    /// Bring the window to the front.
    Activate,
    Shutdown {
        update: bool,
    },
}

impl Event {
    /// High-rate events that a newer one replaces, such as key depth.
    pub fn is_stream(&self) -> bool {
        matches!(self, Event::KeyDepth { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Helper {
    Focus { blocked: bool },
    Wheel { unit: u64, notches: i8 },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum TrayCmd {
    Lock,
    Quit,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn level_follows_the_integrity_rid() {
        assert_eq!(level(0x1000, false), None);
        assert_eq!(level(0x1fff, false), None);
        assert_eq!(level(0x2000, false), Some(Level::Medium));
        assert_eq!(level(0x2100, false), Some(Level::Medium));
        assert_eq!(level(0x3000, false), Some(Level::High));
        assert_eq!(level(0x4000, false), Some(Level::High));
        assert_eq!(level(0x3000, true), None);
        assert_eq!(level(0x2000, true), None);
    }

    #[test]
    fn requests_round_trip_through_json() {
        for req in [
            Request::ping {},
            Request::echo_high {
                text: "x\"y".into(),
            },
        ] {
            let json = serde_json::to_string(&ClientMsg::Call {
                id: 7,
                req: req.clone(),
            })
            .unwrap();
            assert_eq!(
                serde_json::from_str::<ClientMsg>(&json).unwrap(),
                ClientMsg::Call { id: 7, req }
            );
        }
    }

    #[test]
    fn request_levels_come_from_the_api_list() {
        assert_eq!(Request::ping {}.level(), Level::Medium);
        assert_eq!(
            Request::echo_high {
                text: String::new()
            }
            .level(),
            Level::High
        );
    }

    #[test]
    fn envelope_round_trips_through_json() {
        let messages = [
            ServerMsg::Welcome {
                proto: PROTO,
                version: "1".into(),
                level: Level::High,
            },
            ServerMsg::Incompatible {
                proto: PROTO,
                version: "1".into(),
            },
            ServerMsg::Reply {
                id: 1,
                value: Ok(serde_json::json!({"a": 1})),
            },
            ServerMsg::Reply {
                id: 2,
                value: Err(ACCESS_DENIED.into()),
            },
            ServerMsg::Event(Event::Shutdown { update: true }),
            ServerMsg::Tray(TrayCmd::Lock),
        ];
        for msg in messages {
            let json = serde_json::to_vec(&msg).unwrap();
            assert_eq!(serde_json::from_slice::<ServerMsg>(&json).unwrap(), msg);
        }
        let hello = ClientMsg::Hello {
            proto: PROTO,
            role: Role::Tray,
            version: "1".into(),
        };
        let helper = ClientMsg::Helper(Helper::Wheel {
            unit: 3,
            notches: -2,
        });
        for msg in [
            hello,
            helper,
            ClientMsg::Subscribe {
                depth: true,
                hid_log: false,
            },
        ] {
            let json = serde_json::to_vec(&msg).unwrap();
            assert_eq!(serde_json::from_slice::<ClientMsg>(&json).unwrap(), msg);
        }
    }
}
