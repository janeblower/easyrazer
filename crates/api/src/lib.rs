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
pub use server::{Claimed, Peer, Server, Subscription};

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

/// Error text for calls the service did not answer in time.
pub const TIMED_OUT: &str = "service did not answer in time";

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
    /// The SYSTEM process the service starts in a user's session to watch the foreground.
    Watcher,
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
    /// From the tray helper or the watcher; never answered.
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
    /// Progress of `install_update`.
    Update(dto::UpdateStage),
}

impl Event {
    /// High-rate events that a newer one replaces, such as key depth.
    pub fn is_stream(&self) -> bool {
        matches!(self, Event::KeyDepth { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Helper {
    /// From the watcher, on every change and ten times a second: whether a secure desktop is
    /// up, whether the foreground window is a process above the session user's level or there
    /// is none, and how long the foreground window and the desktop have stayed the same.
    Desktop {
        secure: bool,
        elevated: bool,
        steady_ms: u32,
    },
    /// Notches the keyboard `unit` turned its wheel, up when positive.
    Wheel { unit: u64, notches: i8 },
    /// The user's keyboard repeat setting, as `SystemParametersInfo` gives it: delay 0..=3 and
    /// speed 0..=31. Only the timing of the typed repeat depends on it.
    Repeat { delay: u8, speed: u8 },
}

/// What the service tells the tray helper of its own session. Only the helper the service
/// started in the console session hears it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum TrayCmd {
    /// Type these through `SendInput`: the engine has no virtual keyboard to type with.
    Keys(Vec<razer_core::rapid::Output>),
    Lock,
    /// The keyboards whose wheel the helper watches; empty when the wheel does nothing.
    WheelUnits(Vec<dto::UnitInfo>),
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

#[cfg(test)]
mod reply_tests {
    use super::*;
    use crate::dto::*;
    use crate::gamepad::{DriverStatus, Input, KeyboardDriver};
    use crate::settings::{Macro, Rapid, SnapTap};
    use razer_core::binding::Action;
    use razer_core::lighting::{Effect, EffectInfo, Look};
    use razer_core::logged::Entry;
    use razer_core::profiles::RawKey;
    use serde::de::DeserializeOwned;
    use std::collections::BTreeMap;
    use std::fmt::Debug;
    use std::time::Duration;

    /// A reply as `dispatch` sends it and `Client::call` reads it back.
    fn round_trip<T: Serialize + DeserializeOwned + PartialEq + Debug>(value: T) {
        let reply = ServerMsg::Reply {
            id: 1,
            value: Ok(serde_json::to_value(&value).unwrap()),
        };
        let bytes = serde_json::to_vec(&reply).unwrap();
        let ServerMsg::Reply { value: Ok(v), .. } = serde_json::from_slice(&bytes).unwrap() else {
            panic!("not a reply");
        };
        assert_eq!(serde_json::from_value::<T>(v).unwrap(), value);
    }

    fn entry() -> Entry {
        Entry {
            seq: 3,
            time: 1_700_000_000_000,
            cmd: "02:12".into(),
            size: 4,
            args: vec![1, 2],
            status: Some("ok".into()),
            reply: vec![9],
            polls: 1,
            ms: 2,
            error: None,
            background: true,
            tx: vec![0; 90],
            rx: vec![1; 90],
        }
    }

    fn hypershift() -> Hypershift {
        Hypershift {
            values: [(18, 2.5)].into(),
            bindings: [(18, Some(Action::Disabled)), (19, None)].into(),
            unsaved: vec![18],
        }
    }

    fn status() -> Status {
        Status {
            id: Some("k".into()),
            device: true,
            synapse: false,
            driver_mode: true,
            profile: Some(2),
            profile_name: Some("Игры".into()),
            model: Some("Huntsman V2 Analog".into()),
            verified: true,
            analog: Some(AnalogInfo {
                zero_mm: 1.5,
                full_mm: 3.6,
                range: [1.5, 3.6],
                hw_range: Some([1.62, 3.56]),
                firmware_rapid: false,
            }),
            error: Some("x".into()),
            depth_shared: true,
            untrusted: true,
        }
    }

    #[test]
    fn replies_round_trip_through_json() {
        round_trip(status());
        round_trip(DevicesView {
            devices: vec![DeviceEntry {
                id: "k".into(),
                name: "n".into(),
                model: "m".into(),
                connected: true,
                driver_mode: false,
            }],
            unsupported: Some(0x0300),
            last: Some("k".into()),
        });
        let rapid = Rapid {
            enabled: true,
            press: 0.1,
            release: 0.25,
            continuous: false,
        };
        round_trip(Actuation {
            values: [(31, 1.5), (255, 3.5)].into(),
            unsaved: vec![31],
            rapid: [(31, rapid)].into(),
            snap: SnapTap::default(),
            continuous: true,
            bindings: [(31, Some(Action::Key { key: 33, mods: 1 })), (59, None)].into(),
            unsaved_bindings: vec![59],
            hypershift: hypershift(),
            profile: Some(4),
        });
        round_trip(WriteResult {
            results: vec![
                ApplyResult::Ok { key: 31, mm: 1.5 },
                ApplyResult::Unconfirmed { key: 32, mm: 2.0 },
                ApplyResult::Error {
                    key: 33,
                    message: "busy".into(),
                },
            ],
            unsaved: vec![31],
            bindings: vec![
                BindResult::Ok {
                    key: 31,
                    action: Some(Action::Disabled),
                },
                BindResult::Unconfirmed {
                    key: 32,
                    action: None,
                },
                BindResult::Error {
                    key: 33,
                    message: "no".into(),
                },
            ],
            unsaved_bindings: vec![],
            hypershift: hypershift(),
        });
        let mac = Macro {
            name: "m".into(),
            events: vec![razer_core::macros::Event::Delay { ms: 5 }],
            written: true,
        };
        round_trip((
            0x8001u16,
            MacroState {
                macros: [(0x8001, mac)].into(),
                free: Some(100),
            },
        ));
        let look = Look {
            effect: Effect {
                name: "static".into(),
                rgb1: Some([1, 2, 3]),
                ..Effect::default()
            },
            brightness: 10,
        };
        round_trip(LightingState {
            effects: vec![EffectInfo {
                name: "wave".into(),
                colors: 0,
                dirs: vec!["left".into()],
                speed: Some([1, 9]),
                fast_low: true,
            }],
            applied: Some(look.clone()),
            saved: Some(look),
            dynamic_lighting: true,
            delegated: false,
            custom: Some([(31, [1, 1, 1])].into()),
        });
        round_trip(ProfilesView {
            profiles: vec![ProfileView {
                id: 1,
                name: "p".into(),
                slot: Some(1),
                unsaved: true,
            }],
            loaded: Some(1),
            startup: Some(1),
            free_slot: true,
        });
        round_trip(Some(KeyPath::SendInput(KeyPathWhy::Error {
            retry_in: Duration::from_millis(9_200),
        })));
        round_trip(Some(KeyPath::Driver));
        round_trip(AppSettings {
            language: Some("ru".into()),
            dev_recent: vec!["02:12".into()],
            gamepad: true,
            ..AppSettings::default()
        });
        round_trip(TrayInfo {
            lang: "ru".into(),
            tray_autostart: true,
            driver_mode: false,
        });
        round_trip(WindowOpened { pid: 4242 });
        round_trip(LegacySummary {
            keyboards: 1,
            profiles: 2,
            macros: 3,
            bindings: 4,
        });
        round_trip(Migrated {
            keyboards: 1,
            profiles: 3,
        });
        round_trip(ImportView {
            view: ProfilesView::default(),
            name: "n".into(),
            dropped: 2,
        });
        round_trip(DriverStatus {
            installed: true,
            ready: false,
            legacy: false,
            keyboard: KeyboardDriver::Missing,
            manageable: true,
        });
        round_trip(Input {
            depth: vec![7; 256],
            running: true,
            error: None,
        });
        round_trip(vec![entry()]);
        round_trip(Some(DeviceInfo {
            model: "m".into(),
            serial: Some("s".into()),
            ..DeviceInfo::default()
        }));
        let key = RawKey {
            fn_id: 2,
            fn_data: vec![0, 4],
            thr_low: 100,
            thr_high: 120,
        };
        let dev_key = DevKey {
            name: "A".into(),
            normal: Some(key),
            hypershift: None,
        };
        round_trip(BTreeMap::from([(31u8, dev_key)]));
        round_trip(Some(vec![1u8, 2, 3]));
        round_trip(());
    }

    /// Every event, so a new variant cannot skip the test.
    fn events() -> Vec<Event> {
        let all = vec![
            Event::Status(status()),
            Event::Devices,
            Event::KeyDepth {
                id: "k".into(),
                key: 31,
                depth: 100,
                travel: 120,
                down: true,
            },
            Event::ReadProgress {
                id: "k".into(),
                done: 1,
                total: 9,
                key: Some((31, 1.5)),
            },
            Event::HidLog {
                id: "k".into(),
                entry: entry(),
            },
            Event::SettingsChanged,
            Event::LanguageChanged,
            Event::SnapTap {
                id: "k".into(),
                on: true,
            },
            Event::GamepadEnabled {
                id: "k".into(),
                profile: 3,
                enabled: true,
            },
            Event::KeyboardDriver {
                id: "k".into(),
                active: false,
            },
            Event::Error("e".into()),
            Event::Activate,
            Event::Shutdown { update: true },
            Event::Update(dto::UpdateStage::Downloading { done: 5, total: 10 }),
            Event::Update(dto::UpdateStage::Failed("no".into())),
        ];
        for e in &all {
            match e {
                Event::Status(_)
                | Event::Devices
                | Event::KeyDepth { .. }
                | Event::ReadProgress { .. }
                | Event::HidLog { .. }
                | Event::SettingsChanged
                | Event::LanguageChanged
                | Event::SnapTap { .. }
                | Event::GamepadEnabled { .. }
                | Event::KeyboardDriver { .. }
                | Event::Error(_)
                | Event::Activate
                | Event::Update(_)
                | Event::Shutdown { .. } => {}
            }
        }
        all
    }

    #[test]
    fn every_event_round_trips_through_json() {
        for event in events() {
            let msg = ServerMsg::Event(event);
            let bytes = serde_json::to_vec(&msg).unwrap();
            assert_eq!(serde_json::from_slice::<ServerMsg>(&bytes).unwrap(), msg);
        }
    }

    #[test]
    fn only_key_depth_is_a_stream() {
        let streams: Vec<_> = events().into_iter().filter(Event::is_stream).collect();
        assert_eq!(streams.len(), 1);
        assert!(matches!(streams[0], Event::KeyDepth { .. }));
    }
}
