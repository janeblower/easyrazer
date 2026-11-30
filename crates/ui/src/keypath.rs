//! How the typed keys reach Windows, as the Settings tab says it.

use easyrazer_api::dto::{KeyPath, KeyPathWhy};
use easyrazer_api::gamepad::KeyboardDriver;

/// What the Settings tab shows for the way keys go out.
#[derive(Debug, PartialEq, Eq)]
pub struct Line {
    pub driver: bool,
    /// The text key of why it is not the driver.
    pub why: Option<&'static str>,
    /// Seconds until the next try, for the error.
    pub retry: Option<u64>,
}

/// `installed` and `keyboard` are what the hidshim status says; knowing it lacks only the
/// keyboard is a clearer reason than "not installed".
pub fn describe(path: KeyPath, installed: bool, keyboard: Option<KeyboardDriver>) -> Line {
    let (why, retry) = match path {
        KeyPath::Driver => return Line { driver: true, why: None, retry: None },
        KeyPath::SendInput(KeyPathWhy::Checking) => ("keyboard.why.checking", None),
        KeyPath::SendInput(KeyPathWhy::NotInstalled) => match keyboard {
            Some(KeyboardDriver::Missing) if installed => ("keyboard.why.noKeyboard", None),
            _ => ("keyboard.why.noDriver", None),
        },
        KeyPath::SendInput(KeyPathWhy::NeedsService) => ("keyboard.why.needsService", None),
        KeyPath::SendInput(KeyPathWhy::Incompatible) => ("keyboard.why.incompatible", None),
        KeyPath::SendInput(KeyPathWhy::Error { retry_in }) => ("keyboard.why.error", Some(retry_in.as_secs_f64().ceil() as u64)),
        KeyPath::SendInput(KeyPathWhy::Starting) => ("keyboard.why.starting", None),
    };
    Line { driver: false, why: Some(why), retry }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    /// Nothing to press here.
    None,
    InstallKeyboard,
}

/// The virtual keyboard's line in the driver block.
#[derive(Debug, PartialEq, Eq)]
pub struct DriverLine {
    pub text: &'static str,
    pub warn: bool,
    pub action: Action,
}

/// `manageable` is whether the engine installs the drivers at all; `stuck` is a keyboard that
/// stayed missing after an install, which pressing the same button again would not fix.
pub fn driver_line(keyboard: KeyboardDriver, installed: bool, manageable: bool, stuck: bool) -> Option<DriverLine> {
    let line = |text, warn, action| Some(DriverLine { text, warn, action: if manageable { action } else { Action::None } });
    match keyboard {
        KeyboardDriver::Unavailable => None,
        KeyboardDriver::Ready => line("keyboard.driverReady", false, Action::None),
        KeyboardDriver::Missing if !installed => line("keyboard.driverMissing", false, Action::None),
        KeyboardDriver::Missing if stuck => line("keyboard.driverStuck", true, Action::None),
        KeyboardDriver::Missing => line("keyboard.driverMissing", false, Action::InstallKeyboard),
    }
}

/// After an install or update the keyboard is still not there.
pub fn stuck_after_change(keyboard: KeyboardDriver, installed: bool) -> bool {
    installed && keyboard == KeyboardDriver::Missing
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
        assert_eq!(why(KeyPathWhy::NeedsService), Some("keyboard.why.needsService"));
        assert_eq!(why(KeyPathWhy::Incompatible), Some("keyboard.why.incompatible"));
        assert_eq!(why(KeyPathWhy::Starting), Some("keyboard.why.starting"));
        assert_eq!(why(KeyPathWhy::Checking), Some("keyboard.why.checking"));
    }

    #[test]
    fn a_missing_keyboard_is_installed_once() {
        let action = |stuck| driver_line(KeyboardDriver::Missing, true, true, stuck).unwrap();
        assert_eq!(action(false).action, Action::InstallKeyboard);
        let stuck = action(true);
        assert_eq!((stuck.text, stuck.action), ("keyboard.driverStuck", Action::None));
        assert!(stuck_after_change(KeyboardDriver::Missing, true));
        assert!(!stuck_after_change(KeyboardDriver::Ready, true));
    }

    #[test]
    fn without_hidshim_or_a_service_to_install_it_there_is_no_button() {
        assert_eq!(driver_line(KeyboardDriver::Missing, false, true, false).unwrap().action, Action::None);
        assert_eq!(driver_line(KeyboardDriver::Missing, true, false, false).unwrap().action, Action::None);
    }

    #[test]
    fn a_build_without_the_keyboard_has_no_line() {
        assert_eq!(driver_line(KeyboardDriver::Unavailable, true, false, false), None);
    }

}
