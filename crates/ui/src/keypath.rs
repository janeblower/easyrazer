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

/// `keyboard` is what the hidshim status says; the driver being outdated is a clearer reason
/// than it being missing.
pub fn describe(path: KeyPath, keyboard: Option<KeyboardDriver>) -> Line {
    let (why, retry) = match path {
        KeyPath::Driver => return Line { driver: true, why: None, retry: None },
        KeyPath::SendInput(KeyPathWhy::NotInstalled) if keyboard == Some(KeyboardDriver::Outdated) => ("keyboard.why.outdated", None),
        KeyPath::SendInput(KeyPathWhy::NotInstalled) => ("keyboard.why.notInstalled", None),
        KeyPath::SendInput(KeyPathWhy::NeedsAdmin) => ("keyboard.why.needsAdmin", None),
        KeyPath::SendInput(KeyPathWhy::Error { retry_in }) => ("keyboard.why.error", Some(retry_in.as_secs_f64().ceil() as u64)),
        KeyPath::SendInput(KeyPathWhy::Starting) => ("keyboard.why.starting", None),
    };
    Line { driver: false, why: Some(why), retry }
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
        assert_eq!(describe(KeyPath::Driver, None), Line { driver: true, why: None, retry: None });
    }

    #[test]
    fn an_old_hidshim_is_named_over_a_missing_keyboard() {
        let missing = send(KeyPathWhy::NotInstalled);
        assert_eq!(describe(missing, Some(KeyboardDriver::Outdated)).why, Some("keyboard.why.outdated"));
        assert_eq!(describe(missing, Some(KeyboardDriver::Missing)).why, Some("keyboard.why.notInstalled"));
        assert_eq!(describe(missing, None).why, Some("keyboard.why.notInstalled"));
    }

    #[test]
    fn an_error_counts_whole_seconds_up() {
        let line = describe(send(KeyPathWhy::Error { retry_in: Duration::from_millis(9_200) }), None);
        assert_eq!((line.why, line.retry), (Some("keyboard.why.error"), Some(10)));
    }

    #[test]
    fn other_reasons_have_their_texts() {
        assert_eq!(describe(send(KeyPathWhy::NeedsAdmin), None).why, Some("keyboard.why.needsAdmin"));
        assert_eq!(describe(send(KeyPathWhy::Starting), None).why, Some("keyboard.why.starting"));
    }
}
