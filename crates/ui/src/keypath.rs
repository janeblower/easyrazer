//! How the typed keys reach Windows, as the Settings tab says it.

use easyrazer_backend::api::{KeyPath, KeyPathWhy};
use easyrazer_backend::gamepad::KeyboardDriver;

/// What the Settings tab shows for the way keys go out.
#[derive(Debug, PartialEq, Eq)]
pub struct Line {
    pub driver: bool,
    /// The text key of why it is not the driver.
    pub why: Option<&'static str>,
    /// Seconds until the next try, for the error.
    pub retry: Option<u64>,
}

/// `installed` and `keyboard` are what the hidshim status says; knowing it is outdated or
/// lacks only the keyboard is a clearer reason than "not installed".
pub fn describe(path: KeyPath, installed: bool, keyboard: Option<KeyboardDriver>) -> Line {
    let (why, retry) = match path {
        KeyPath::Driver => return Line { driver: true, why: None, retry: None },
        KeyPath::SendInput(KeyPathWhy::Checking) => ("keyboard.why.checking", None),
        KeyPath::SendInput(KeyPathWhy::NotInstalled) => match keyboard {
            Some(KeyboardDriver::Outdated) => ("keyboard.why.outdated", None),
            _ if installed => ("keyboard.why.noKeyboard", None),
            _ => ("keyboard.why.noDriver", None),
        },
        KeyPath::SendInput(KeyPathWhy::NeedsAdmin) => ("keyboard.why.needsAdmin", None),
        KeyPath::SendInput(KeyPathWhy::Error { retry_in }) => ("keyboard.why.error", Some(retry_in.as_secs_f64().ceil() as u64)),
        KeyPath::SendInput(KeyPathWhy::Starting) => ("keyboard.why.starting", None),
    };
    Line { driver: false, why: Some(why), retry }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    /// Nothing to press, or the main update button covers it.
    None,
    Update,
    InstallKeyboard,
}

/// The virtual keyboard's line in the driver block.
#[derive(Debug, PartialEq, Eq)]
pub struct DriverLine {
    pub text: &'static str,
    pub warn: bool,
    pub action: Action,
}

/// `unsupported` is the pad's hidshim being too old for the app at all: the main update button
/// shows then and takes the keyboard along. `stuck` is a keyboard that stayed missing after an
/// install, which pressing the same button again would not fix.
pub fn driver_line(keyboard: KeyboardDriver, installed: bool, unsupported: bool, stuck: bool) -> Option<DriverLine> {
    let line = |text, warn, action| Some(DriverLine { text, warn, action: if unsupported { Action::None } else { action } });
    match keyboard {
        KeyboardDriver::Unavailable => None,
        KeyboardDriver::Ready => line("keyboard.driverReady", false, Action::None),
        KeyboardDriver::Outdated => line("keyboard.driverOutdated", true, Action::Update),
        KeyboardDriver::Manual => line("keyboard.driverManual", false, Action::None),
        KeyboardDriver::Missing if !installed => line("keyboard.driverMissing", false, Action::None),
        KeyboardDriver::Missing if stuck => line("keyboard.driverStuck", true, Action::None),
        KeyboardDriver::Missing => line("keyboard.driverMissing", false, Action::InstallKeyboard),
    }
}

/// After an install or update the keyboard is still not there.
pub fn stuck_after_change(keyboard: KeyboardDriver, installed: bool) -> bool {
    installed && matches!(keyboard, KeyboardDriver::Missing | KeyboardDriver::Outdated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn send(why: KeyPathWhy) -> KeyPath {
        KeyPath::SendInput(why)
    }

    #[test]
    fn the_driver_needs_no_reason() {
        assert_eq!(describe(KeyPath::Driver, true, None), Line { driver: true, why: None, retry: None });
    }

    #[test]
    fn the_reason_follows_what_is_installed() {
        let missing = send(KeyPathWhy::NotInstalled);
        let why = |installed, k| describe(missing, installed, k).why;
        assert_eq!(why(true, Some(KeyboardDriver::Outdated)), Some("keyboard.why.outdated"));
        assert_eq!(why(true, Some(KeyboardDriver::Missing)), Some("keyboard.why.noKeyboard"));
        assert_eq!(why(false, Some(KeyboardDriver::Missing)), Some("keyboard.why.noDriver"));
        assert_eq!(why(false, None), Some("keyboard.why.noDriver"));
    }

    #[test]
    fn an_error_counts_whole_seconds_up() {
        let line = describe(send(KeyPathWhy::Error { retry_in: Duration::from_millis(9_200) }), true, None);
        assert_eq!((line.why, line.retry), (Some("keyboard.why.error"), Some(10)));
    }

    #[test]
    fn other_reasons_have_their_texts() {
        let why = |w| describe(send(w), true, None).why;
        assert_eq!(why(KeyPathWhy::NeedsAdmin), Some("keyboard.why.needsAdmin"));
        assert_eq!(why(KeyPathWhy::Starting), Some("keyboard.why.starting"));
        assert_eq!(why(KeyPathWhy::Checking), Some("keyboard.why.checking"));
    }

    #[test]
    fn a_missing_keyboard_is_installed_once() {
        let action = |stuck| driver_line(KeyboardDriver::Missing, true, false, stuck).unwrap();
        assert_eq!(action(false).action, Action::InstallKeyboard);
        let stuck = action(true);
        assert_eq!((stuck.text, stuck.action), ("keyboard.driverStuck", Action::None));
        assert!(stuck_after_change(KeyboardDriver::Missing, true));
        assert!(!stuck_after_change(KeyboardDriver::Ready, true));
    }

    #[test]
    fn by_hand_or_without_hidshim_there_is_no_button() {
        assert_eq!(driver_line(KeyboardDriver::Manual, true, false, false).unwrap().action, Action::None);
        assert_eq!(driver_line(KeyboardDriver::Missing, false, false, false).unwrap().action, Action::None);
    }

    #[test]
    fn a_build_without_the_keyboard_has_no_line() {
        assert_eq!(driver_line(KeyboardDriver::Unavailable, true, false, false), None);
    }

    #[test]
    fn an_unsupported_hidshim_gets_only_the_main_update() {
        assert_eq!(driver_line(KeyboardDriver::Outdated, true, true, false).unwrap().action, Action::None);
        assert_eq!(driver_line(KeyboardDriver::Outdated, true, false, false).unwrap().action, Action::Update);
    }
}
