//! Turning the engine's press and release events into the absolute states the driver takes.

use std::ops::RangeInclusive;

use razer_core::binding::Mouse;
use razer_core::keymap;
use razer_core::rapid::Output;

const MODIFIERS: RangeInclusive<u8> = 0xE0..=0xE7;
const KEYS: RangeInclusive<u8> = 0x04..=0xE7;

/// Everything held down, in the driver's terms.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// Bit `u` is keyboard-page usage `u`.
    pub keys: [u8; 32],
    /// Held consumer-page usages, `0` for a free place.
    pub consumer: [u16; 4],
    /// Mouse buttons in hidshim's bit order: left, right, middle, back, forward.
    pub buttons: u8,
}

impl Report {
    pub(super) fn set_key(&mut self, usage: u8, down: bool) {
        if !KEYS.contains(&usage) {
            return;
        }
        let (byte, bit) = (usize::from(usage / 8), 1 << (usage % 8));
        if down { self.keys[byte] |= bit } else { self.keys[byte] &= !bit }
    }

    /// The held keyboard-page usages, lowest first.
    #[cfg(any(feature = "keyboard", test))]
    pub(super) fn held(&self) -> impl Iterator<Item = u8> + '_ {
        KEYS.filter(|&u| self.keys[usize::from(u / 8)] & (1 << (u % 8)) != 0)
    }

    fn set_consumer(&mut self, usage: u16, down: bool) {
        if !down {
            self.consumer.iter_mut().filter(|c| **c == usage).for_each(|c| *c = 0);
        } else if !self.consumer.contains(&usage)
            && let Some(free) = self.consumer.iter_mut().find(|c| **c == 0)
        {
            *free = usage;
        }
    }
}

/// One thing to hand the driver, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Report(Report),
    /// Wheel notches, up positive.
    Wheel(i8),
}

#[derive(Clone, Copy)]
enum Change {
    Key(u8),
    Consumer(u16),
    Button(u8),
}

/// What a change touches; only changes of one kind and direction share a report.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Modifier,
    Key,
    Consumer,
    Button,
}

/// The changes since the last report.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Batch {
    down: bool,
    kind: Kind,
}

struct Planner {
    held: Report,
    pending: Option<Batch>,
    steps: Vec<Step>,
}

impl Planner {
    /// A report carries no order, and Windows promises none across collections, so changes keep
    /// the engine's order by going in separate reports unless they are of one kind and
    /// direction: a release before a press for Snap Tap, a modifier before or after a key as
    /// the engine sent it.
    fn apply(&mut self, change: Change, down: bool) {
        let kind = match change {
            Change::Key(u) if MODIFIERS.contains(&u) => Kind::Modifier,
            Change::Key(_) => Kind::Key,
            Change::Consumer(_) => Kind::Consumer,
            Change::Button(_) => Kind::Button,
        };
        let mut next = self.held;
        match change {
            Change::Key(u) => next.set_key(u, down),
            Change::Consumer(u) => next.set_consumer(u, down),
            Change::Button(b) if down => next.buttons |= b,
            Change::Button(b) => next.buttons &= !b,
        }
        if next == self.held {
            return;
        }
        let batch = Batch { down, kind };
        if self.pending.is_some_and(|b| b != batch) {
            self.flush();
        }
        self.pending = Some(batch);
        self.held = next;
    }

    fn flush(&mut self) {
        if self.pending.take().is_some() {
            self.steps.push(Step::Report(self.held));
        }
    }

    fn wheel(&mut self, notches: i8) {
        self.flush();
        self.steps.push(Step::Wheel(notches));
    }
}

fn button(m: Mouse) -> Option<u8> {
    Some(match m {
        Mouse::Left => 0x01,
        Mouse::Right => 0x02,
        Mouse::Middle => 0x04,
        Mouse::Back => 0x08,
        Mouse::Forward => 0x10,
        Mouse::WheelUp | Mouse::WheelDown => return None,
    })
}

/// The steps that type `out` from `held`, which becomes the state after them.
pub fn plan(held: &mut Report, out: &[Output]) -> Vec<Step> {
    let mut p = Planner { held: *held, pending: None, steps: Vec::new() };
    for &o in out {
        match o {
            Output::Key { key, down } => {
                if let Some(u) = keymap::usage(key) {
                    p.apply(Change::Key(u), down);
                }
            }
            // One notch per press, like the firmware.
            Output::Mouse { button: Mouse::WheelUp, down: true } => p.wheel(1),
            Output::Mouse { button: Mouse::WheelDown, down: true } => p.wheel(-1),
            Output::Mouse { button: m, down } => {
                if let Some(b) = button(m) {
                    p.apply(Change::Button(b), down);
                }
            }
            Output::Media(m) => {
                let u = keymap::media_usage(m);
                p.apply(Change::Consumer(u), true);
                p.apply(Change::Consumer(u), false);
            }
            _ => {}
        }
    }
    p.flush();
    *held = p.held;
    p.steps
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use razer_core::rapid::Media;

    pub const A: u8 = 31;
    pub const D: u8 = 33;
    pub const L_SHIFT: u8 = 44;
    pub const L_CTRL: u8 = 58;
    pub const U_A: u8 = 0x04;
    pub const U_D: u8 = 0x07;
    const U_SHIFT: u8 = 0xE1;
    const U_CTRL: u8 = 0xE0;

    pub fn key(key: u8, down: bool) -> Output {
        Output::Key { key, down }
    }

    pub fn keys(usages: &[u8]) -> Report {
        let mut r = Report::default();
        usages.iter().for_each(|&u| r.set_key(u, true));
        r
    }

    pub fn reports(steps: &[Step]) -> Vec<Vec<u8>> {
        steps.iter().map(|s| match s {
            Step::Report(r) => r.held().collect(),
            Step::Wheel(_) => panic!("unexpected wheel"),
        }).collect()
    }

    #[test]
    fn press_and_release_change_the_held_keys() {
        let mut held = Report::default();
        assert_eq!(plan(&mut held, &[key(A, true)]), [Step::Report(keys(&[U_A]))]);
        assert_eq!(plan(&mut held, &[key(D, true)]), [Step::Report(keys(&[U_A, U_D]))]);
        assert_eq!(plan(&mut held, &[key(A, false)]), [Step::Report(keys(&[U_D]))]);
        assert_eq!(held, keys(&[U_D]));
    }

    #[test]
    fn nothing_changed_sends_nothing() {
        let mut held = keys(&[U_A]);
        assert!(plan(&mut held, &[key(A, true), key(D, false)]).is_empty());
        assert!(plan(&mut held, &[Output::Brightness(1), Output::NextProfile]).is_empty());
    }

    #[test]
    fn snap_tap_releases_before_it_presses() {
        let mut held = keys(&[U_A]);
        let steps = plan(&mut held, &[key(A, false), key(D, true)]);
        assert_eq!(reports(&steps), [vec![], vec![U_D]]);
    }

    #[test]
    fn simultaneous_presses_share_a_report() {
        let mut held = Report::default();
        assert_eq!(reports(&plan(&mut held, &[key(A, true), key(D, true)])), [vec![U_A, U_D]]);
    }

    #[test]
    fn modifier_goes_down_first_and_up_last() {
        let mut held = Report::default();
        let down = plan(&mut held, &[key(L_CTRL, true), key(L_SHIFT, true), key(A, true)]);
        assert_eq!(reports(&down), [vec![U_CTRL, U_SHIFT], vec![U_A, U_CTRL, U_SHIFT]]);
        let up = plan(&mut held, &[key(A, false), key(L_SHIFT, false), key(L_CTRL, false)]);
        assert_eq!(reports(&up), [vec![U_CTRL, U_SHIFT], vec![]]);
    }

    #[test]
    fn a_modifier_after_its_key_stays_after_it() {
        let mut held = Report::default();
        assert_eq!(reports(&plan(&mut held, &[key(A, true), key(L_CTRL, true)])), [vec![U_A], vec![U_A, U_CTRL]]);
        assert_eq!(reports(&plan(&mut held, &[key(L_CTRL, false), key(A, false)])), [vec![U_A], vec![]]);
    }

    #[test]
    fn keys_and_mouse_buttons_go_in_separate_reports() {
        let mut held = Report::default();
        let steps = plan(&mut held, &[key(A, true), Output::Mouse { button: Mouse::Left, down: true }]);
        assert_eq!(steps.len(), 2);
        assert_eq!(held.buttons, 0x01);
    }

    #[test]
    fn tap_within_a_batch_is_seen() {
        let mut held = Report::default();
        assert_eq!(reports(&plan(&mut held, &[key(A, true), key(A, false)])), [vec![U_A], vec![]]);
    }

    #[test]
    fn media_presses_and_releases_its_consumer_usage() {
        let mut held = Report::default();
        let steps = plan(&mut held, &[Output::Media(Media::VolumeUp)]);
        let mut pressed = Report::default();
        pressed.consumer[0] = 0xE9;
        assert_eq!(steps, [Step::Report(pressed), Step::Report(Report::default())]);
    }

    #[test]
    fn consumer_keys_take_free_places() {
        let mut r = Report::default();
        r.set_consumer(0xB5, true);
        r.set_consumer(0xE9, true);
        r.set_consumer(0xB5, true);
        assert_eq!(r.consumer, [0xB5, 0xE9, 0, 0]);
        r.set_consumer(0xB5, false);
        assert_eq!(r.consumer, [0, 0xE9, 0, 0]);
    }

    #[test]
    fn mouse_buttons_and_wheel() {
        let mut held = Report::default();
        let out = [
            Output::Mouse { button: Mouse::Back, down: true },
            Output::Mouse { button: Mouse::WheelDown, down: true },
            Output::Mouse { button: Mouse::WheelDown, down: false },
        ];
        let back = Report { buttons: 0x08, ..Default::default() };
        assert_eq!(plan(&mut held, &out), [Step::Report(back), Step::Wheel(-1)]);
        let up = [Output::Mouse { button: Mouse::Back, down: false }, Output::Mouse { button: Mouse::WheelUp, down: true }];
        assert_eq!(plan(&mut held, &up), [Step::Report(Report::default()), Step::Wheel(1)]);
    }

    #[test]
    fn pause_has_a_usage() {
        let mut held = Report::default();
        assert_eq!(reports(&plan(&mut held, &[key(126, true)])), [vec![0x48]]);
    }
}
