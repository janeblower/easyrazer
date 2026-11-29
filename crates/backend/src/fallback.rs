//! Typing with `SendInput`: where the engine has no virtual keyboard, or where the keys are asked
//! for by the service, which has no desktop of its own to type into.

use std::sync::{Arc, Mutex};

use razer_core::binding::Mouse;
use razer_core::rapid::{Media, Output};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT,
    VK_MEDIA_NEXT_TRACK, VK_MEDIA_PLAY_PAUSE, VK_MEDIA_PREV_TRACK, VK_MEDIA_STOP, VK_PAUSE, VK_VOLUME_DOWN,
    VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT, VK_VOLUME_MUTE, VK_VOLUME_UP,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{WHEEL_DELTA, XBUTTON1, XBUTTON2};

use crate::sys;

const PAUSE: u8 = 126;
const L: u8 = 39;

type Relay = Arc<dyn Fn(&[Output]) + Send + Sync>;

static RELAY: Mutex<Option<Relay>> = Mutex::new(None);

/// Hands what would be typed here to `relay` instead: the service gives it to the tray helper,
/// which types in the user's session.
pub fn relay_to(relay: impl Fn(&[Output]) + Send + Sync + 'static) {
    *RELAY.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(relay));
}

/// The key and mouse button presses handed to whoever types, and not released since.
#[derive(Default)]
pub struct Held(Vec<Output>);

impl Held {
    /// Notes what `out` presses and releases.
    pub fn track(&mut self, out: &[Output]) {
        crate::hidout::track(&mut self.0, out);
    }

    /// The releases of everything held, which is then held no more.
    pub fn release(&mut self) -> Vec<Output> {
        crate::hidout::released(&std::mem::take(&mut self.0))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// What of `out` still makes sense where nothing may be typed: only the releases.
pub fn releases_only(out: &[Output]) -> Vec<Output> {
    out.iter()
        .copied()
        .filter(|o| matches!(o, Output::Key { down: false, .. } | Output::Mouse { down: false, .. }))
        .collect()
}

/// Types `out` where the engine has no virtual keyboard: here, or through the relay.
pub(crate) fn send_input(out: &[Output]) {
    let relay = RELAY.lock().unwrap_or_else(|e| e.into_inner()).clone();
    send_via(relay, out, type_out);
}

fn send_via(relay: Option<Relay>, out: &[Output], here: impl FnOnce(&[Output])) {
    match relay {
        Some(relay) => relay(out),
        None => here(out),
    }
}

/// Types the keys, mouse buttons and media keys of `out` with `SendInput` in this session.
pub fn type_out(out: &[Output]) {
    let mut inputs = Vec::new();
    for &o in out {
        match o {
            Output::Key { key, down } => key_input(key, down, &mut inputs),
            Output::Mouse { button, down } => inputs.extend(mouse_input(button, down)),
            Output::Media(m) => media_input(m, &mut inputs),
            _ => {}
        }
    }
    // One call per report: a call costs about 0.5 ms however many events it carries.
    send(&inputs);
    // Windows ignores an injected Win+L; the L still goes out, or the Win release opens Start.
    if out.iter().any(|o| matches!(o, Output::Key { key: L, down: true })) {
        let win: Vec<u16> = [VK_LWIN, VK_RWIN].into_iter().filter(|&vk| sys::key_down(vk)).collect();
        let modifiers = [VK_SHIFT, VK_CONTROL, VK_MENU].into_iter().any(sys::key_down);
        if locks(!win.is_empty(), modifiers) {
            // Injected keys never reach the lock screen, so a later release would leave Win held there.
            let up = |vk| keyboard(KEYBDINPUT { wVk: vk, wScan: 0, dwFlags: KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP, time: 0, dwExtraInfo: 0 });
            send(&win.into_iter().map(up).collect::<Vec<_>>());
            sys::lock_workstation();
        }
    }
}

/// Only a bare Win+L locks; with Shift, Ctrl or Alt it is a shortcut other apps may own.
fn locks(win: bool, modifiers: bool) -> bool {
    win && !modifiers
}

fn send(inputs: &[INPUT]) {
    sys::send_input(inputs);
}

fn mouse_input(button: Mouse, down: bool) -> Option<INPUT> {
    let pick = |d, u| if down { d } else { u };
    let (flags, data) = match button {
        Mouse::Left => (pick(MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP), 0),
        Mouse::Right => (pick(MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP), 0),
        Mouse::Middle => (pick(MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP), 0),
        Mouse::Back => (pick(MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP), u32::from(XBUTTON1)),
        Mouse::Forward => (pick(MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP), u32::from(XBUTTON2)),
        // One notch per press, like the firmware.
        Mouse::WheelUp | Mouse::WheelDown if !down => return None,
        Mouse::WheelUp => (MOUSEEVENTF_WHEEL, WHEEL_DELTA),
        Mouse::WheelDown => (MOUSEEVENTF_WHEEL, WHEEL_DELTA.wrapping_neg()),
    };
    let mi = MOUSEINPUT { dx: 0, dy: 0, mouseData: data, dwFlags: flags, time: 0, dwExtraInfo: 0 };
    Some(INPUT { r#type: INPUT_MOUSE, Anonymous: INPUT_0 { mi } })
}

fn keyboard(ki: KEYBDINPUT) -> INPUT {
    INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki } }
}

fn key_input(key: u8, down: bool, inputs: &mut Vec<INPUT>) {
    let up = if down { 0 } else { KEYEVENTF_KEYUP };
    if key == PAUSE {
        return inputs.push(keyboard(KEYBDINPUT { wVk: VK_PAUSE, wScan: 0, dwFlags: up, time: 0, dwExtraInfo: 0 }));
    }
    let Some(sc) = scancode(key) else { return };
    let ext = if sc > 0xFF { KEYEVENTF_EXTENDEDKEY } else { 0 };
    inputs.push(keyboard(KEYBDINPUT { wVk: 0, wScan: sc & 0xFF, dwFlags: KEYEVENTF_SCANCODE | ext | up, time: 0, dwExtraInfo: 0 }));
}

fn media_input(m: Media, inputs: &mut Vec<INPUT>) {
    let vk = match m {
        Media::Prev => VK_MEDIA_PREV_TRACK,
        Media::Play => VK_MEDIA_PLAY_PAUSE,
        Media::Next => VK_MEDIA_NEXT_TRACK,
        Media::Stop => VK_MEDIA_STOP,
        Media::Mute => VK_VOLUME_MUTE,
        Media::VolumeUp => VK_VOLUME_UP,
        Media::VolumeDown => VK_VOLUME_DOWN,
    };
    for flags in [KEYEVENTF_EXTENDEDKEY, KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP] {
        inputs.push(keyboard(KEYBDINPUT { wVk: vk, wScan: 0, dwFlags: flags, time: 0, dwExtraInfo: 0 }));
    }
}

/// Set-1 scancode of a fwID; `0xE0xx` marks an extended key.
fn scancode(id: u8) -> Option<u16> {
    Some(match id {
        1 => 0x29,
        2..=11 => 0x02 + u16::from(id - 2),
        12 => 0x0C,
        13 => 0x0D,
        14 => 0x7D,
        15 => 0x0E,
        16 => 0x0F,
        17..=26 => 0x10 + u16::from(id - 17),
        27 => 0x1A,
        28 => 0x1B,
        29 | 42 => 0x2B,
        30 => 0x3A,
        31..=39 => 0x1E + u16::from(id - 31),
        40 => 0x27,
        41 => 0x28,
        43 => 0x1C,
        44 => 0x2A,
        45 => 0x56,
        46..=52 => 0x2C + u16::from(id - 46),
        53 => 0x33,
        54 => 0x34,
        55 => 0x35,
        56 => 0x73,
        57 => 0x36,
        58 => 0x1D,
        59 => 0xE05C,
        60 => 0x38,
        61 => 0x39,
        62 => 0xE038,
        64 => 0xE01D,
        75 => 0xE052,
        76 => 0xE053,
        79 => 0xE04B,
        80 => 0xE047,
        81 => 0xE04F,
        83 => 0xE048,
        84 => 0xE050,
        85 => 0xE049,
        86 => 0xE051,
        89 => 0xE04D,
        90 => 0x45,
        91 => 0x47,
        92 => 0x4B,
        93 => 0x4F,
        95 => 0xE035,
        96 => 0x48,
        97 => 0x4C,
        98 => 0x50,
        99 => 0x52,
        100 => 0x37,
        101 => 0x49,
        102 => 0x4D,
        103 => 0x51,
        104 => 0x53,
        105 => 0x4A,
        106 => 0x4E,
        107 => 0x59,
        108 => 0xE01C,
        110 => 0x01,
        112..=121 => 0x3B + u16::from(id - 112),
        122 => 0x57,
        123 => 0x58,
        124 => 0xE037,
        125 => 0x46,
        127 => 0xE05B,
        129 => 0xE05D,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use razer_core::layout::Board;

    #[test]
    fn every_editable_key_has_an_output() {
        for board in [Board::Full, Board::Mini, Board::Tkl, Board::ProTkl] {
            for k in razer_core::layout::keys(board).into_iter().filter(|k| k.editable) {
                assert!(scancode(k.key).is_some() || k.key == PAUSE, "fwID {} {}", k.key, k.label);
            }
        }
    }

    #[test]
    fn keys_go_through_the_relay_when_there_is_one() {
        let out = [Output::Key { key: 31, down: true }];
        let relayed = Arc::new(Mutex::new(Vec::new()));
        let log = relayed.clone();
        let relay: Relay = Arc::new(move |out| log.lock().unwrap().extend_from_slice(out));
        send_via(Some(relay), &out, |_| panic!("typed here"));
        assert_eq!(*relayed.lock().unwrap(), out);
        let typed = Mutex::new(Vec::new());
        send_via(None, &out, |out| typed.lock().unwrap().extend_from_slice(out));
        assert_eq!(*typed.lock().unwrap(), out);
    }

    #[test]
    fn held_keys_are_released_once_and_only_those() {
        let mut held = Held::default();
        let key = |key, down| Output::Key { key, down };
        held.track(&[key(31, true), key(32, true), key(31, false), Output::Media(Media::Mute)]);
        assert_eq!(held.release(), [key(32, false)]);
        assert!(held.is_empty());
        assert!(held.release().is_empty());
    }

    #[test]
    fn only_releases_survive_where_nothing_may_be_typed() {
        let out = [
            Output::Key { key: 31, down: true },
            Output::Key { key: 30, down: false },
            Output::Mouse { button: Mouse::Left, down: true },
            Output::Mouse { button: Mouse::Left, down: false },
            Output::Media(Media::Mute),
        ];
        assert_eq!(releases_only(&out), [out[1], out[3]]);
    }

    #[test]
    fn lock_key_is_l() {
        assert_eq!(razer_core::keymap::by_name("L"), Some(L));
    }

    #[test]
    fn only_bare_win_l_locks() {
        assert!(locks(true, false));
        assert!(!locks(true, true));
        assert!(!locks(false, false));
    }

    /// Keyboard/Keypad usage to Set-1 make code, per Microsoft's keyboard scan code specification.
    fn set1(usage: u8) -> u16 {
        const LETTERS: [u16; 26] = [
            0x1E, 0x30, 0x2E, 0x20, 0x12, 0x21, 0x22, 0x23, 0x17, 0x24, 0x25, 0x26, 0x32, 0x31, 0x18, 0x19, 0x10, 0x13,
            0x1F, 0x14, 0x16, 0x2F, 0x11, 0x2D, 0x15, 0x2C,
        ];
        match usage {
            0x04..=0x1D => LETTERS[usize::from(usage - 0x04)],
            0x1E..=0x27 => 0x02 + u16::from(usage - 0x1E),
            0x28 => 0x1C,
            0x29 => 0x01,
            0x2A => 0x0E,
            0x2B => 0x0F,
            0x2C => 0x39,
            0x2D => 0x0C,
            0x2E => 0x0D,
            0x2F => 0x1A,
            0x30 => 0x1B,
            0x31 | 0x32 => 0x2B,
            0x33 => 0x27,
            0x34 => 0x28,
            0x35 => 0x29,
            0x36 => 0x33,
            0x37 => 0x34,
            0x38 => 0x35,
            0x39 => 0x3A,
            0x3A..=0x43 => 0x3B + u16::from(usage - 0x3A),
            0x44 => 0x57,
            0x45 => 0x58,
            0x46 => 0xE037,
            0x47 => 0x46,
            0x49 => 0xE052,
            0x4A => 0xE047,
            0x4B => 0xE049,
            0x4C => 0xE053,
            0x4D => 0xE04F,
            0x4E => 0xE051,
            0x4F => 0xE04D,
            0x50 => 0xE04B,
            0x51 => 0xE050,
            0x52 => 0xE048,
            0x53 => 0x45,
            0x54 => 0xE035,
            0x55 => 0x37,
            0x56 => 0x4A,
            0x57 => 0x4E,
            0x58 => 0xE01C,
            0x59 => 0x4F,
            0x5A => 0x50,
            0x5B => 0x51,
            0x5C => 0x4B,
            0x5D => 0x4C,
            0x5E => 0x4D,
            0x5F => 0x47,
            0x60 => 0x48,
            0x61 => 0x49,
            0x62 => 0x52,
            0x63 => 0x53,
            0x64 => 0x56,
            0x65 => 0xE05D,
            0x67 => 0x59,
            0x87 => 0x73,
            0x89 => 0x7D,
            0xE0 => 0x1D,
            0xE1 => 0x2A,
            0xE2 => 0x38,
            0xE3 => 0xE05B,
            0xE4 => 0xE01D,
            0xE5 => 0x36,
            0xE6 => 0xE038,
            0xE7 => 0xE05C,
            u => panic!("no Set-1 code for usage {u:#04x}"),
        }
    }

    /// Pause is sent by VK, the rest are Japanese/Korean keys `scancode()` does not cover.
    const NO_SCANCODE: [&str; 6] = ["PAUSE", "MUHENKAN", "KATAKANA_HIRAGANA", "HANJA", "HANGEUL", "HENKAN"];

    #[test]
    fn usage_agrees_with_scancode() {
        for id in 0..=255u8 {
            match (scancode(id), razer_core::keymap::usage(id)) {
                (Some(sc), Some(u)) => assert_eq!(set1(u), sc, "fwID {id}"),
                (Some(_), None) => panic!("fwID {id} has a scancode but no usage"),
                (None, Some(_)) => {
                    let name = razer_core::keymap::name(id).unwrap_or("?");
                    assert!(NO_SCANCODE.contains(&name), "fwID {id} {name} has a usage but no scancode");
                }
                (None, None) => {}
            }
        }
    }
}
