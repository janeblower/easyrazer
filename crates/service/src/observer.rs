//! The watcher process: `easyrazer-service.exe watch`, started by the service as SYSTEM in a
//! user's session. It tells the service whether a secure desktop is up and whether the
//! foreground window belongs to a process above the session user's level. No process of the
//! user can get into it or speak for it, unlike the tray helper.

use crate::sys;
use easyrazer_api::{Client, Event, Helper, Notice, Options, PIPE_NAME, Role, Trust};
use std::io;
use std::time::{Duration, Instant};

/// The argument the service starts the watcher with.
pub const WATCH: &str = "watch";

/// The longest wait between two looks when no hook event comes.
const LOOK_EVERY: Duration = Duration::from_millis(100);

/// What did not change is told again this often, so the service knows the watcher is alive.
pub const HEARTBEAT: Duration = Duration::from_millis(500);

const RID_MEDIUM: u32 = 0x2000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Sight {
    secure: bool,
    elevated: bool,
}

/// A desktop other than `Default`, or one that cannot be named, is a secure one: the lock
/// screen, Ctrl+Alt+Del, a UAC prompt, the screen saver's.
fn secure_desktop(name: io::Result<String>) -> bool {
    name.map_or(true, |name| !name.eq_ignore_ascii_case("Default"))
}

/// The foreground process, at integrity `foreground` (`Err`: its token cannot be read), runs above
/// the session's user at `user`. With UAC off the user is High, and only what is above that
/// counts; no user is taken as below Medium.
fn elevated(foreground: Option<io::Result<u32>>, user: Option<u32>) -> bool {
    let user = user.unwrap_or(RID_MEDIUM).max(RID_MEDIUM);
    match foreground {
        None => false,
        Some(Ok(rid)) => rid > user,
        Some(Err(_)) => true,
    }
}

fn look(user: Option<u32>) -> Sight {
    let foreground = sys::foreground_process().map(sys::process_integrity);
    Sight {
        secure: secure_desktop(sys::input_desktop()),
        elevated: elevated(foreground, user),
    }
}

/// Watches until the service shuts down.
pub fn run() -> io::Result<()> {
    if let Err(e) = sys::system_dlls_only() {
        eprintln!("cannot limit where DLLs load from: {e}");
    }
    let options = Options {
        name: PIPE_NAME.into(),
        role: Role::Watcher,
        version: crate::run::VERSION.into(),
        trust: Trust::Service,
    };
    let (client, notices) = Client::connect(options)?;
    std::thread::spawn(move || {
        while let Some(notice) = notices.recv() {
            if matches!(
                notice,
                Notice::Event(Event::Shutdown { .. }) | Notice::Incompatible { .. }
            ) {
                break;
            }
        }
        std::process::exit(0);
    });
    let hooks = sys::Hooks::install()?;
    let mut user = None;
    let mut told: Option<(Sight, Instant)> = None;
    loop {
        hooks.wait(LOOK_EVERY);
        if user.is_none() {
            user = sys::session_user_integrity().ok();
        }
        let sight = look(user);
        let now = Instant::now();
        let due =
            told.is_none_or(|(last, at)| last != sight || now.duration_since(at) >= HEARTBEAT);
        if due {
            client.helper(Helper::Desktop {
                secure: sight.secure,
                elevated: sight.elevated,
            });
            told = Some((sight, now));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_default_desktop_is_not_secure() {
        assert!(!secure_desktop(Ok("Default".into())));
        assert!(!secure_desktop(Ok("default".into())));
        assert!(secure_desktop(Ok("Winlogon".into())));
        assert!(secure_desktop(Ok("Screen-saver".into())));
        assert!(secure_desktop(Err(io::Error::other("denied"))));
    }

    #[test]
    fn elevated_is_above_the_sessions_user() {
        let (medium, high, system) = (Some(0x2000), Some(0x3000), Some(0x4000));
        assert!(!elevated(None, medium), "no foreground window");
        assert!(!elevated(Some(Ok(0x2000)), medium));
        assert!(
            !elevated(Some(Ok(0x1000)), medium),
            "a Low or AppContainer window"
        );
        assert!(
            elevated(Some(Ok(0x3000)), medium),
            "an administrator's window under UAC"
        );
        assert!(elevated(Some(Ok(0x4000)), medium), "a SYSTEM window");
        assert!(
            elevated(Some(Err(io::Error::other("denied"))), medium),
            "a window whose process cannot be looked at"
        );
        assert!(
            !elevated(Some(Ok(0x3000)), high),
            "UAC off: everything of the user is High"
        );
        assert!(elevated(Some(Ok(0x4000)), high));
        assert!(!elevated(Some(Ok(0x4000)), system));
        assert!(
            elevated(Some(Ok(0x3000)), None),
            "an unknown user counts as Medium"
        );
        assert!(elevated(Some(Ok(0x3000)), Some(0x1000)));
    }
}
