//! What a start of `easyrazer.exe` is for. The shortcut starts the launcher: with the service
//! installed it asks the service to open the window at High in this session and exits; without
//! it, the window runs here, as before the service.

use easyrazer_api::{Api, Client, Options, PIPE_NAME, Role, Trust};
use easyrazer_backend::{autostart, sys};

use crate::helper::Job;
use crate::text::VERSION;

const WINDOW: &str = "--window";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// The shortcut or the start with Windows (`hidden`, to the tray).
    Launcher { hidden: bool },
    /// Started by the service; at High it is the window, below it a launcher.
    Window { hidden: bool },
    Helper(Job),
}

pub fn mode(args: &[String]) -> Mode {
    if let Some(job) = Job::parse(args) {
        return Mode::Helper(job);
    }
    let hidden = args.iter().any(|a| a == autostart::TRAY_ARG);
    if args.iter().any(|a| a == WINDOW) { Mode::Window { hidden } } else { Mode::Launcher { hidden } }
}

/// This process runs at High, as the service starts the window.
pub fn high() -> bool {
    sys::integrity(sys::current_process()).is_some_and(|l| l >= 0x3000)
}

/// Asks the installed service to open the window in this session, or bring it forward. A start
/// with Windows (`hidden`), which an earlier app left behind, only wants the tray.
pub fn ask_service(hidden: bool) -> Result<(), String> {
    // The service may answer by waking a window already open: it may come forward on its own.
    sys::allow_foreground();
    let options = Options { name: PIPE_NAME.into(), role: Role::Launcher, version: VERSION.into(), trust: Trust::Service };
    let (client, _) = Client::connect(options).map_err(|e| format!("{}: {e}", easyrazer_api::UNAVAILABLE))?;
    if hidden {
        return client.ensure_tray();
    }
    let opened = client.open_window()?;
    sys::allow_foreground_to(opened.pid);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode_of(list: &[&str]) -> Mode {
        mode(&list.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn the_command_line_picks_the_mode() {
        assert_eq!(mode_of(&[]), Mode::Launcher { hidden: false });
        assert_eq!(mode_of(&["--tray"]), Mode::Launcher { hidden: true });
        assert_eq!(mode_of(&["--window"]), Mode::Window { hidden: false });
        assert_eq!(mode_of(&["--window", "--tray"]), Mode::Window { hidden: true });
        assert_eq!(mode_of(&["--pick", "open"]), Mode::Helper(Job::Open));
        assert_eq!(mode_of(&["--pick", "evil"]), Mode::Launcher { hidden: false });
    }
}
