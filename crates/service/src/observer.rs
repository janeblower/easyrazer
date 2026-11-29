//! The watcher process: `easyrazer-service.exe watch`, started by the service as SYSTEM in a
//! user's session. It tells the service whether a secure desktop is up and whether the
//! foreground window belongs to a process above the session user's level. No process of the
//! user can get into it or speak for it, unlike the tray helper.
//!
//! Hook events only wake it: any process may raise them, as fast as it likes, so the looking
//! runs on its own thread at its own pace, and a flood of events cannot keep it from looking.

use crate::sys;
use easyrazer_api::{Client, Event, Helper, Notice, Options, PIPE_NAME, Role, Trust};
use std::io;
use std::time::{Duration, Instant};

/// The argument the service starts the watcher with.
pub const WATCH: &str = "watch";

/// The longest wait between two looks when no hook event comes.
const LOOK_EVERY: Duration = Duration::from_millis(50);

/// The shortest wait between two looks, however many hook events come.
const LOOK_GAP: Duration = Duration::from_millis(10);

/// What did not change is told again this often, so the service knows the watcher is alive.
pub const HEARTBEAT: Duration = Duration::from_millis(100);

const RID_MEDIUM: u32 = 0x2000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Sight {
    secure: bool,
    elevated: bool,
}

/// What a look saw, and what tells one scene from the next: the foreground window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Look {
    sight: Sight,
    window: Option<usize>,
}

/// A desktop other than `Default`, or one that cannot be named, is a secure one: the lock
/// screen, Ctrl+Alt+Del, a UAC prompt, the screen saver's.
fn secure_desktop(name: io::Result<String>) -> bool {
    name.map_or(true, |name| !name.eq_ignore_ascii_case("Default"))
}

/// The foreground process, at integrity `foreground` (`Err`: its token cannot be read), runs above
/// the session's user at `user`. With UAC off the user is High, and only what is above that
/// counts; no user is taken as below Medium. No foreground window counts too: keys then go
/// where the watcher cannot see.
fn elevated(foreground: Option<io::Result<u32>>, user: Option<u32>) -> bool {
    let user = user.unwrap_or(RID_MEDIUM).max(RID_MEDIUM);
    match foreground {
        Some(Ok(rid)) => rid > user,
        None | Some(Err(_)) => true,
    }
}

fn look(user: Option<u32>) -> Look {
    let (window, foreground) = match sys::foreground() {
        Some((window, rid)) => (Some(window), Some(rid)),
        None => (None, None),
    };
    Look {
        sight: Sight {
            secure: secure_desktop(sys::input_desktop()),
            elevated: elevated(foreground, user),
        },
        window,
    }
}

/// When to look and when to tell.
#[derive(Debug, Default)]
struct Pacer {
    looked: Option<Instant>,
    /// A hook event came since the last look.
    woken: bool,
    told: Option<(Sight, Instant)>,
    /// The last scene and when it began.
    scene: Option<(Look, Instant)>,
}

impl Pacer {
    /// How long until the next look is due.
    fn due_in(&self, now: Instant) -> Duration {
        let Some(at) = self.looked else {
            return Duration::ZERO;
        };
        let gap = if self.woken { LOOK_GAP } else { LOOK_EVERY };
        gap.saturating_sub(now.saturating_duration_since(at))
    }

    fn wake(&mut self) {
        self.woken = true;
    }

    /// Takes a look at `now`; what to tell the service, if anything: the sight and how long the
    /// scene has held. A look that found no foreground window is taken again soon.
    fn looked(&mut self, look: Look, now: Instant) -> Option<(Sight, Duration)> {
        self.looked = Some(now);
        self.woken = look.window.is_none();
        let began = match self.scene {
            Some((last, began)) if last == look => began,
            _ => now,
        };
        self.scene = Some((look, began));
        let due = self.told.is_none_or(|(last, at)| {
            last != look.sight || now.saturating_duration_since(at) >= HEARTBEAT
        });
        if !due {
            return None;
        }
        self.told = Some((look.sight, now));
        Some((look.sight, now.saturating_duration_since(began)))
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
    std::thread::spawn(|| {
        if let Err(e) = sys::pump_hooks() {
            eprintln!("cannot hook the foreground: {e}");
        }
    });
    let mut user = None;
    let mut pacer = Pacer::default();
    loop {
        let wait = pacer.due_in(Instant::now());
        if !wait.is_zero() {
            // Once woken, the rest of the gap is slept off whatever else comes.
            if pacer.woken {
                std::thread::sleep(wait);
            } else if sys::wait_for_change(wait) {
                pacer.wake();
            }
            continue;
        }
        // Asked again until it answers: a failure is not kept.
        if user.is_none() {
            user = sys::session_user_integrity().ok();
        }
        let seen = look(user);
        if let Some((sight, steady)) = pacer.looked(seen, Instant::now()) {
            client.helper(Helper::Desktop {
                secure: sight.secure,
                elevated: sight.elevated,
                steady_ms: u32::try_from(steady.as_millis()).unwrap_or(u32::MAX),
            });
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
        assert!(elevated(None, medium), "no foreground window");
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

    fn seen(elevated: bool, window: usize) -> Look {
        Look {
            sight: Sight {
                secure: false,
                elevated,
            },
            window: Some(window),
        }
    }

    /// Runs the watcher's loop for `span` on a made-up clock, a hook event before every wait
    /// when `flood`; the times of the looks.
    fn simulate(flood: bool, span: Duration) -> Vec<Duration> {
        let start = Instant::now();
        let mut now = start;
        let mut pacer = Pacer::default();
        let mut looks = Vec::new();
        while now - start < span {
            let wait = pacer.due_in(now);
            if !wait.is_zero() {
                if flood && !pacer.woken {
                    pacer.wake();
                } else {
                    now += wait;
                }
                continue;
            }
            looks.push(now - start);
            pacer.looked(seen(false, 1), now);
        }
        looks
    }

    #[test]
    fn a_flood_of_events_neither_stops_the_looks_nor_makes_them_spin() {
        for flood in [false, true] {
            let looks = simulate(flood, Duration::from_secs(1));
            let gaps: Vec<_> = looks.windows(2).map(|w| w[1] - w[0]).collect();
            assert!(
                gaps.iter().all(|&g| g <= LOOK_EVERY),
                "flood {flood}: a look every 50 ms"
            );
            assert!(
                gaps.iter().all(|&g| g >= LOOK_GAP),
                "flood {flood}: one look per 10 ms at most"
            );
        }
        assert_eq!(simulate(false, Duration::from_secs(1)).len(), 20);
        assert_eq!(simulate(true, Duration::from_secs(1)).len(), 100);
    }

    #[test]
    fn changes_are_told_at_once_and_the_rest_with_the_heartbeat() {
        let t = Instant::now();
        let ms = |n| t + Duration::from_millis(n);
        let mut pacer = Pacer::default();
        assert!(pacer.looked(seen(false, 1), t).is_some());
        assert_eq!(pacer.looked(seen(false, 1), ms(50)), None);
        assert_eq!(
            pacer.looked(seen(false, 1), ms(100)),
            Some((seen(false, 1).sight, Duration::from_millis(100))),
            "heartbeat, the scene held 100 ms"
        );
        assert_eq!(
            pacer.looked(seen(true, 2), ms(120)),
            Some((seen(true, 2).sight, Duration::ZERO)),
            "a change, told at once"
        );
        assert_eq!(
            pacer.looked(seen(true, 3), ms(150)),
            None,
            "another window, same sight"
        );
        assert_eq!(
            pacer.looked(seen(true, 3), ms(220)),
            Some((seen(true, 3).sight, Duration::from_millis(70))),
            "the new window started the scene again"
        );
    }

    #[test]
    fn no_foreground_window_is_looked_at_again_soon() {
        let t = Instant::now();
        let mut pacer = Pacer::default();
        let none = Look {
            sight: Sight {
                secure: false,
                elevated: true,
            },
            window: None,
        };
        pacer.looked(none, t);
        assert_eq!(pacer.due_in(t), LOOK_GAP);
        pacer.looked(seen(false, 1), t + LOOK_GAP);
        assert_eq!(pacer.due_in(t + LOOK_GAP), LOOK_EVERY);
    }
}
