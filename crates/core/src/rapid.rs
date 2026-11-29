//! Host-side key engine for driver mode, where the keyboard only reports key depth.
//!
//! Depth and press points share one scale, the model's `02:12` thresholds.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::analog::DepthReport;
use crate::binding::{self, Action, MODIFIERS, MacroMode, Mouse, System};
use crate::macros::Event;

/// MI_01 Col04: `04 code*`, all zero when nothing is held.
const RAZER_REPORT: u8 = 0x04;
const RAZER_FN: u8 = 0x01;
/// Smallest depth change worth showing; below it the UI would follow sensor noise.
const DEPTH_STEP: u8 = 3;

/// Rapid Trigger distances in depth units.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Trigger {
    pub press: u8,
    pub release: u8,
    /// Continuous: once the key has gone down, it stays on Rapid Trigger until fully up.
    pub continuous: bool,
}

/// How a Snap Tap group picks the key that types while several of its keys are held.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapRule {
    /// The newest press; releasing it brings back the newest key still held.
    #[default]
    Last,
    /// None of them.
    Neutral,
    /// The deepest key.
    Deeper,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapGroup {
    pub keys: Vec<u8>,
    pub rule: SnapRule,
}

/// `id (fwID depth)* 00`, the depth one byte or a u16 BE whose high byte is on the threshold
/// scale; keys missing from a report are up.
pub fn parse_depth(report: &[u8], r: &DepthReport) -> Option<[u8; 256]> {
    let (&id, entries) = report.split_first()?;
    if id != r.id {
        return None;
    }
    let mut depth = [0u8; 256];
    for e in entries.chunks_exact(if r.wide { 3 } else { 2 }).take_while(|e| e[0] != 0) {
        depth[e[0] as usize] = e[1];
    }
    Some(depth)
}

pub fn parse_razer(report: &[u8]) -> Option<Vec<u8>> {
    let (&id, codes) = report.split_first()?;
    (id == RAZER_REPORT).then(|| codes.iter().copied().filter(|&c| c != 0).collect())
}

#[derive(Clone, Copy, Debug, Default)]
struct KeyState {
    down: bool,
    /// Deepest point while down, shallowest while up, since the last transition.
    extreme: u8,
    /// What the press did, so the release undoes that even if the binding changed meanwhile.
    sent: Option<Action>,
    /// Went down while Fn was held: the Hypershift layer's point and action, no Rapid Trigger or Snap Tap.
    fn_layer: bool,
    /// Has gone down since it was last fully up.
    engaged: bool,
}

/// One depth sample of a key; `Some(down)` on a transition.
/// With Rapid Trigger, above the release line the key goes down after moving `press`
/// deeper than its shallowest point and up after rising `release` from its deepest one.
/// Continuous Rapid Trigger keeps that up to the top of the travel once the key has gone down.
fn step(k: &mut KeyState, depth: u8, act: u8, rt: Option<Trigger>, margin: u8) -> Option<bool> {
    let was = k.down;
    let act = act.max(1);
    let cont = k.engaged && rt.is_some_and(|r| r.continuous);
    if depth == 0 || (depth < act.saturating_sub(margin) && !cont) {
        k.down = false;
        k.extreme = depth;
    } else if let Some(r) = rt.filter(|_| k.down || depth >= act || cont) {
        // In u16: at the bottom of the travel depth + distance would saturate and release at once.
        let d = u16::from(depth);
        if k.down {
            k.extreme = k.extreme.max(depth);
            if d + u16::from(r.release) <= u16::from(k.extreme) {
                k.down = false;
                k.extreme = depth;
            }
        } else {
            k.extreme = k.extreme.min(depth);
            if d >= u16::from(k.extreme) + u16::from(r.press) || (!cont && k.extreme <= act.saturating_sub(margin)) {
                k.down = true;
                k.extreme = depth;
            }
        }
    } else {
        k.down |= depth >= act;
        // Kept current so Rapid Trigger turned on mid-press measures from the right point.
        k.extreme = if k.down { k.extreme.max(depth) } else { k.extreme.min(depth) };
    }
    k.engaged = depth != 0 && (k.engaged || k.down);
    (k.down != was).then_some(k.down)
}

const LEFT_WIN: u8 = 127;
/// Fn reports depth under `RIGHT_GUI`'s fwID; only the firmware's Fn layer uses it.
const FN: u8 = 59;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Media {
    Prev,
    Play,
    Next,
    Stop,
    Mute,
    VolumeUp,
    VolumeDown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Output {
    Key { key: u8, down: bool },
    Mouse { button: Mouse, down: bool },
    Media(Media),
    /// One brightness step down (-1) or up (+1).
    Brightness(i8),
    Sleep,
    /// The app loads its next profile.
    NextProfile,
    /// The firmware only blinks the M indicator, there is no on-the-fly recording.
    MacroLed,
    /// Game mode turned on or off; it blocks the Win key.
    GameMode(bool),
    ToggleGamepad,
    /// Snap Tap turned on or off.
    SnapTap(bool),
    /// The app's engine thread claimed the virtual HID keyboard or let it go; the engine itself
    /// never reports it.
    KeyboardDriver,
    /// The first key still pressed, for the UI: the key (0 when none is), its depth, how far it
    /// moved since its last extreme — what Rapid Trigger measures — and whether it is down.
    Depth { key: u8, depth: u8, travel: u8, down: bool },
}

#[derive(Clone, Debug)]
pub struct Config {
    /// Press point per fwID, the key's onboard `thrL`.
    pub act: [u8; 256],
    /// Press point per fwID while Fn is held, the key's Hypershift `thrL`.
    pub fn_act: [u8; 256],
    pub rapid: [Option<Trigger>; 256],
    /// `None` types the key itself.
    pub bind: [Option<Action>; 256],
    /// Hypershift layer; `None` types the key itself.
    pub fn_bind: [Option<Action>; 256],
    pub repeat_delay: Duration,
    pub repeat_interval: Duration,
    /// Bodies the macro bindings play, by id.
    pub macros: BTreeMap<u16, Vec<Event>>,
    /// Kept while Snap Tap is off, so the Hypershift Snap Tap key has groups to turn back on.
    pub snap: Vec<SnapGroup>,
    pub snap_on: bool,
    /// 0.1 mm in depth units. Release sits this far above the press point, like Synapse's
    /// `minBreak`, so a key resting at the point does not chatter on sensor noise; under
    /// `SnapRule::Deeper` the typing key gives way only to a key this much deeper.
    pub margin: u8,
}

/// Razer report codes, taken from one capture of the keys pressed left to right.
fn media(code: u8) -> Option<Media> {
    Some(match code {
        0x53 => Media::Prev,
        0x55 => Media::Play,
        0x54 => Media::Next,
        0x52 => Media::Mute,
        _ => return None,
    })
}

fn press(a: Action, out: &mut Vec<Output>) {
    match a {
        Action::Disabled | Action::System { .. } => {}
        Action::Key { key, mods } => {
            out.extend(bits(mods).map(|m| Output::Key { key: m, down: true }));
            out.push(Output::Key { key, down: true });
        }
        Action::Mouse { button } => out.push(Output::Mouse { button, down: true }),
        Action::Media { media } => out.push(Output::Media(media)),
        // Started by the engine, which keeps the macro's state.
        Action::Macro { .. } => {}
    }
}

fn release(a: Action, out: &mut Vec<Output>) {
    match a {
        Action::Key { key, mods } => {
            out.push(Output::Key { key, down: false });
            out.extend(bits(mods).rev().map(|m| Output::Key { key: m, down: false }));
        }
        Action::Mouse { button } => out.push(Output::Mouse { button, down: false }),
        Action::Disabled | Action::Media { .. } | Action::Macro { .. } | Action::System { .. } => {}
    }
}

/// Modifier keys set in a HID modifier byte.
fn bits(mods: u8) -> impl DoubleEndedIterator<Item = u8> {
    (0..8).filter(move |i| mods & (1 << i) != 0).map(|i| MODIFIERS[i])
}

/// A macro playing for the key that started it.
struct Play {
    key: u8,
    events: Vec<Event>,
    pos: usize,
    /// When the next event is due.
    at: Instant,
    /// Passes left, the current one included; `None` loops.
    passes: Option<u8>,
    /// Keys and buttons the macro holds down, lifted if the engine stops mid-pass.
    held: Vec<Output>,
}

impl Play {
    fn run(&mut self, now: Instant, out: &mut Vec<Output>) {
        while self.passes != Some(0) && self.at <= now {
            let Some(&e) = self.events.get(self.pos) else {
                self.pos = 0;
                self.passes = self.passes.map(|n| n - 1);
                // A loop without delays would never let the reader go.
                self.at += Duration::from_millis(1);
                continue;
            };
            self.pos += 1;
            let o = match e {
                Event::Delay { ms } => {
                    self.at = now + Duration::from_millis(ms.into());
                    continue;
                }
                Event::Key { key, down } => Output::Key { key, down },
                Event::Mouse { button, down } => Output::Mouse { button, down },
            };
            if let Some(p) = pressed(o) {
                if o == p {
                    self.held.push(o);
                } else {
                    self.held.retain(|&h| h != p);
                }
            }
            out.push(o);
        }
    }
}

/// The press of a key or button event; wheels have no release.
fn pressed(o: Output) -> Option<Output> {
    match o {
        Output::Key { key, .. } => Some(Output::Key { key, down: true }),
        Output::Mouse { button: Mouse::WheelUp | Mouse::WheelDown, .. } => None,
        Output::Mouse { button, .. } => Some(Output::Mouse { button, down: true }),
        _ => None,
    }
}

/// The release of a key or button a macro holds.
fn lifted(o: Output) -> Output {
    match o {
        Output::Key { key, .. } => Output::Key { key, down: false },
        Output::Mouse { button, .. } => Output::Mouse { button, down: false },
        o => o,
    }
}

/// What `key` may hold down in plain typing: itself, or nothing.
fn plain_action(key: u8, a: Action) -> bool {
    a == Action::Disabled || a == binding::factory(key)
}

/// Which keys of a snap group may type.
enum Want {
    Held,
    One(u8),
    Nothing,
}

pub struct Engine {
    cfg: Config,
    keys: [KeyState; 256],
    /// Razer codes held now.
    held: Vec<u8>,
    /// Key to repeat and when; like Windows, only the newest key repeats.
    repeat: Option<(u8, Instant)>,
    plays: Vec<Play>,
    /// Key whose depth the UI shows.
    lead: Option<u8>,
    shown: (u8, bool),
    game: bool,
    /// Held keys of each `cfg.snap` group, oldest press first.
    order: Vec<Vec<u8>>,
    /// Off when keys go out as a real keyboard: Windows repeats them itself.
    repeats: bool,
    /// Each key types itself or nothing: no bindings, macros, Fn layer or media keys.
    plain: bool,
}

impl Engine {
    pub fn new(cfg: Config) -> Self {
        let order = vec![Vec::new(); cfg.snap.len()];
        Self { cfg, keys: [KeyState::default(); 256], held: Vec::new(), repeat: None, plays: Vec::new(), lead: None, shown: (0, false), game: false, order, repeats: true, plain: false }
    }

    pub fn set_config(&mut self, cfg: Config) {
        if cfg.snap != self.cfg.snap {
            self.order = cfg.snap.iter().map(|g| g.keys.iter().copied().filter(|&k| self.keys[k as usize].down && !self.keys[k as usize].fn_layer).collect()).collect();
        }
        self.cfg = cfg;
    }

    /// Turns the engine's own key repeat on or off. The newest key is still tracked while off,
    /// so turning it on at `now` repeats a key held all along after the usual delay.
    pub fn set_repeat(&mut self, on: bool, now: Instant) {
        if on && !self.repeats {
            self.repeat = self.repeat.map(|(key, _)| (key, now + self.cfg.repeat_delay));
        }
        self.repeats = on;
    }

    /// Types only what the keys are while `on`, for windows and desktops above the user's own:
    /// a binding there could type what the user never would, such as Alt+Y on a UAC prompt.
    /// Returns the releases of what keys hold down that they would not type themselves.
    pub fn set_plain(&mut self, on: bool) -> Vec<Output> {
        let mut out = Vec::new();
        if self.plain == on {
            return out;
        }
        self.plain = on;
        if !on {
            return out;
        }
        for (id, k) in self.keys.iter_mut().enumerate() {
            if let Some(a) = k.sent.filter(|&a| !plain_action(id as u8, a)) {
                k.sent = None;
                release(a, &mut out);
            }
        }
        if self.repeat.is_some_and(|(key, _)| self.keys[key as usize].sent.is_none()) {
            self.repeat = None;
        }
        for p in self.plays.drain(..) {
            out.extend(p.held.into_iter().rev().map(lifted));
        }
        out
    }

    pub fn feed_depth(&mut self, depth: &[u8; 256], now: Instant) -> Vec<Output> {
        let mut out = Vec::new();
        let fn_held = self.held.contains(&RAZER_FN) && !self.plain;
        for (id, &d) in depth.iter().enumerate().skip(1) {
            let k = &mut self.keys[id];
            // A key keeps the layer it went down in until it is up again.
            let fn_layer = if k.down { k.fn_layer } else { fn_held };
            let (act, rt) = if fn_layer { (self.cfg.fn_act[id], None) } else { (self.cfg.act[id], self.cfg.rapid[id]) };
            let Some(down) = step(k, d, act, rt, self.cfg.margin) else { continue };
            k.fn_layer = fn_layer;
            let key = id as u8;
            match self.group(key).filter(|_| !fn_layer) {
                Some(g) => {
                    let order = &mut self.order[g];
                    order.retain(|&k| k != key);
                    if down {
                        order.push(key);
                    }
                }
                None => self.transition(key, down, now, &mut out),
            }
        }
        for g in 0..self.cfg.snap.len() {
            self.snap(g, depth, now, &mut out);
        }
        out
    }

    fn group(&self, key: u8) -> Option<usize> {
        self.cfg.snap.iter().position(|g| g.keys.contains(&key))
    }

    /// Presses and releases the group's keys so that only what its rule picks types, or, with
    /// Snap Tap off, every key held.
    fn snap(&mut self, g: usize, depth: &[u8; 256], now: Instant, out: &mut Vec<Output>) {
        let held = &self.order[g];
        let typing = |k: u8| self.keys[k as usize].sent.is_some();
        let want = if !self.cfg.snap_on || held.len() < 2 {
            Want::Held
        } else {
            match self.cfg.snap[g].rule {
                SnapRule::Last => held.last().map_or(Want::Nothing, |&k| Want::One(k)),
                SnapRule::Neutral => Want::Nothing,
                SnapRule::Deeper => {
                    // max_by_key keeps the last of equals: a tie goes to the newest press.
                    let deepest = held.iter().copied().max_by_key(|&k| depth[k as usize]).unwrap_or_default();
                    match held.iter().copied().find(|&k| typing(k)) {
                        Some(c) if depth[deepest as usize] < depth[c as usize].saturating_add(self.cfg.margin) => Want::One(c),
                        _ => Want::One(deepest),
                    }
                }
            }
        };
        // Releases first, so two keys of a group never type at once. Applying a release never
        // changes whether another key of the group is owned, wanted or typing.
        for press in [false, true] {
            for i in 0..self.cfg.snap[g].keys.len() {
                let k = self.cfg.snap[g].keys[i];
                // A key listed in an earlier group belongs to that one; a key down in the Fn layer to none.
                if self.group(k) != Some(g) || self.keys[k as usize].fn_layer {
                    continue;
                }
                let wanted = match want {
                    Want::Held => self.order[g].contains(&k),
                    Want::One(w) => w == k,
                    Want::Nothing => false,
                };
                let typing = self.keys[k as usize].sent.is_some();
                if wanted == press && typing != press {
                    self.transition(k, press, now, out);
                }
            }
        }
    }

    /// `Output::Depth` for the depth report just fed, unless the lead key barely moved.
    pub fn lead(&mut self, depth: &[u8; 256]) -> Option<Output> {
        if self.lead.is_none_or(|k| depth[k as usize] == 0) {
            self.lead = (1..256).find(|&k| depth[k] != 0).map(|k| k as u8);
        }
        let (d, k) = self.lead.map_or((0, KeyState::default()), |k| (depth[k as usize], self.keys[k as usize]));
        let (shown, down) = self.shown;
        if d.abs_diff(shown) < DEPTH_STEP && (d == 0) == (shown == 0) && k.down == down {
            return None;
        }
        self.shown = (d, k.down);
        let key = if d == 0 { 0 } else { self.lead.unwrap_or(0) };
        Some(Output::Depth { key, depth: d, travel: d.abs_diff(k.extreme), down: k.down })
    }

    fn transition(&mut self, key: u8, down: bool, now: Instant, out: &mut Vec<Output>) {
        let k = &mut self.keys[key as usize];
        if !down {
            if let Some(a) = k.sent.take() {
                release(a, out);
                if let Action::Macro { mode: MacroMode::Hold, .. } = a {
                    self.finish(key);
                }
            }
            if self.repeat.is_some_and(|(r, _)| r == key) {
                self.repeat = None;
            }
            return;
        }
        let action = if key == FN || (self.game && key == LEFT_WIN) {
            Action::Disabled
        } else if self.plain {
            match self.cfg.bind[key as usize] {
                Some(Action::Disabled) => Action::Disabled,
                _ => binding::factory(key),
            }
        } else if k.fn_layer {
            match self.cfg.fn_bind[key as usize].unwrap_or(binding::factory(key)) {
                Action::System { action } => {
                    out.push(match action {
                        System::BrightnessDown => Output::Brightness(-1),
                        System::BrightnessUp => Output::Brightness(1),
                        System::Sleep => Output::Sleep,
                        System::MacroLed => Output::MacroLed,
                        System::NextProfile => Output::NextProfile,
                        System::GameMode => {
                            self.game = !self.game;
                            Output::GameMode(self.game)
                        }
                        System::GamepadToggle => Output::ToggleGamepad,
                        System::SnapTap => {
                            self.cfg.snap_on = !self.cfg.snap_on;
                            Output::SnapTap(self.cfg.snap_on)
                        }
                    });
                    Action::Disabled
                }
                a => a,
            }
        } else {
            self.cfg.bind[key as usize].unwrap_or(binding::factory(key))
        };
        k.sent = Some(action);
        press(action, out);
        match action {
            Action::Key { .. } => self.repeat = Some((key, now + self.cfg.repeat_delay)),
            Action::Macro { id, mode, count } => self.start(key, id, mode, count, now),
            _ => {}
        }
    }

    /// Like the firmware: a press while playing `Times` is ignored, while playing `Toggle` it stops.
    fn start(&mut self, key: u8, id: u16, mode: MacroMode, count: u8, now: Instant) {
        if self.plays.iter().any(|p| p.key == key) {
            if mode == MacroMode::Toggle {
                self.finish(key);
            }
            return;
        }
        let Some(events) = self.cfg.macros.get(&id) else { return };
        let passes = (mode == MacroMode::Times).then_some(count.max(1));
        self.plays.push(Play { key, events: events.clone(), pos: 0, at: now, passes, held: Vec::new() });
    }

    /// Stops the key's macro looping once the current pass ends.
    fn finish(&mut self, key: u8) {
        for p in self.plays.iter_mut().filter(|p| p.key == key && p.passes.is_none()) {
            p.passes = Some(1);
        }
    }

    pub fn feed_razer(&mut self, codes: &[u8]) -> Vec<Output> {
        if self.plain {
            self.held = codes.to_vec();
            return Vec::new();
        }
        let out = codes.iter().filter(|c| !self.held.contains(c)).filter_map(|&c| media(c)).map(Output::Media).collect();
        self.held = codes.to_vec();
        out
    }

    pub fn tick(&mut self, now: Instant) -> Vec<Output> {
        let mut out = self.repeat_tick(now);
        for p in &mut self.plays {
            p.run(now, &mut out);
        }
        self.plays.retain(|p| p.passes != Some(0));
        out
    }

    fn repeat_tick(&mut self, now: Instant) -> Vec<Output> {
        match self.repeat {
            Some((source, at)) if self.repeats && now >= at => {
                // After a stall, repeat once and resume the cadence from now.
                let next = at + self.cfg.repeat_interval;
                self.repeat = Some((source, if next < now { now + self.cfg.repeat_interval } else { next }));
                match self.keys[source as usize].sent {
                    Some(Action::Key { key, .. }) => vec![Output::Key { key, down: true }],
                    _ => Vec::new(),
                }
            }
            _ => Vec::new(),
        }
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.repeat.filter(|_| self.repeats).map(|(_, at)| at).into_iter().chain(self.plays.iter().map(|p| p.at)).min()
    }

    /// Releases injected outputs before changing bindings.
    pub fn release_outputs(&mut self) -> Vec<Output> {
        let mut out = Vec::new();
        for a in self.keys.iter_mut().filter_map(|k| k.sent.take()) {
            release(a, &mut out);
        }
        for p in self.plays.drain(..) {
            out.extend(p.held.into_iter().rev().map(lifted));
        }
        self.repeat = None;
        out
    }

    /// Lifts every key the host holds down, for when the engine stops or loses the keyboard.
    pub fn release_all(&mut self) -> Vec<Output> {
        let mut out = self.release_outputs();
        self.keys = [KeyState::default(); 256];
        self.held.clear();
        for o in &mut self.order {
            o.clear();
        }
        // The next engine starts with nothing shown, so the UI must hear the release from this one.
        if self.shown != (0, false) {
            self.shown = (0, false);
            out.push(Output::Depth { key: 0, depth: 0, travel: 0, down: false });
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const F9: u8 = 120;
    const F10: u8 = 121;
    const F11: u8 = 122;
    const F12: u8 = 123;
    const PAUSE: u8 = 126;
    const MENU: u8 = 129;
    const LEFT_SHIFT: u8 = 44;

    fn run(depths: &[u8], act: u8, rt: Option<Trigger>) -> Vec<bool> {
        let mut k = KeyState::default();
        depths.iter().filter_map(|&d| step(&mut k, d, act, rt, 12)).collect()
    }

    const RT10: Option<Trigger> = Some(Trigger { press: 10, release: 10, continuous: false });

    #[test]
    fn fixed_point_releases_below_the_hysteresis() {
        assert_eq!(run(&[0, 50, 100, 120, 90, 20, 0], 100, None), [true, false]);
    }

    #[test]
    fn noise_at_the_point_does_not_chatter() {
        let noisy = [0, 99, 100, 99, 101, 98, 100, 95, 87];
        assert_eq!(run(&noisy, 100, None), [true, false]);
        assert_eq!(run(&noisy, 100, Some(Trigger { press: 30, release: 30, continuous: false })), [true, false]);
    }

    #[test]
    fn minimum_point_releases_when_the_key_is_gone() {
        assert_eq!(run(&[0, 3, 1, 2, 0], 0, None), [true, false]);
    }

    #[test]
    fn rapid_trigger_rearms_mid_travel() {
        assert_eq!(run(&[0, 110, 200, 190, 185, 195, 150, 90], 100, RT10), [true, false, true, false]);
    }

    #[test]
    fn noise_while_lifting_through_the_point_does_not_press() {
        let rt = Some(Trigger { press: 12, release: 12, continuous: false });
        assert_eq!(run(&[0, 140, 128, 110, 99, 100, 97, 0], 100, rt), [true, false]);
    }

    #[test]
    fn rapid_trigger_ignores_jitter() {
        assert_eq!(run(&[0, 150, 145, 148, 150, 142], 100, RT10), [true]);
    }

    #[test]
    fn split_press_and_release() {
        let rt = Some(Trigger { press: 10, release: 30, continuous: false });
        assert_eq!(run(&[0, 110, 200, 185, 170, 175, 180], 100, rt), [true, false, true]);
    }

    #[test]
    fn continuous_rapid_trigger_works_above_the_point_until_fully_up() {
        let crt = Some(Trigger { press: 10, release: 10, continuous: true });
        let travel = [0, 110, 60, 50, 65, 40, 0, 50, 60];
        assert_eq!(run(&travel, 100, crt), [true, false, true, false]);
        assert_eq!(run(&travel, 100, RT10), [true, false]);
    }

    #[test]
    fn deepest_point_does_not_overflow() {
        assert_eq!(run(&[0, 255, 255, 200], 100, Some(Trigger { press: 255, release: 50, continuous: false })), [true, false]);
    }

    fn depth_report(pid: u16) -> &'static DepthReport {
        &crate::devices::by_pid(pid).unwrap().analog.depth
    }

    #[test]
    fn parses_depth_reports() {
        let r = depth_report(0x0266);
        let d = parse_depth(&[0x07, 31, 100, 18, 5, 0, 0, 44, 9], r).unwrap();
        assert_eq!((d[31], d[18], d[44], d[1]), (100, 5, 0, 0));
        assert!(parse_depth(&[0x04, 1], r).is_none());
    }

    #[test]
    fn parses_wide_depth_reports() {
        let r = depth_report(0x02A6);
        let d = parse_depth(&[0x0B, 31, 0x4C, 0xC8, 18, 0x06, 0x66, 0, 0, 0, 44, 9, 9], r).unwrap();
        assert_eq!((d[31], d[18], d[44]), (0x4C, 6, 0));
        assert!(parse_depth(&[0x07, 31, 100], r).is_none());
    }

    const A: u8 = 31;
    const S: u8 = 32;
    const D: u8 = 33;

    fn engine() -> Engine {
        let mut fn_bind = [None; 256];
        for (k, action) in [
            (F9, System::MacroLed),
            (F10, System::GameMode),
            (F11, System::BrightnessDown),
            (F12, System::BrightnessUp),
            (PAUSE, System::Sleep),
            (MENU, System::NextProfile),
            (LEFT_SHIFT, System::SnapTap),
        ] {
            fn_bind[k as usize] = Some(Action::System { action });
        }
        Engine::new(Config {
            act: [100; 256],
            fn_act: [100; 256],
            rapid: [None; 256],
            bind: [None; 256],
            fn_bind,
            repeat_delay: Duration::from_millis(500),
            repeat_interval: Duration::from_millis(33),
            macros: BTreeMap::new(),
            snap: Vec::new(),
            snap_on: false,
            margin: 12,
        })
    }

    #[test]
    fn fn_layer_has_its_own_point_and_no_rapid_trigger() {
        let (mut e, t) = (engine(), Instant::now());
        e.cfg.fn_act[A as usize] = 200;
        e.cfg.rapid[A as usize] = RT10;
        e.feed_razer(&[RAZER_FN]);
        assert!(e.feed_depth(&depth(&[(A, 150)]), t).is_empty(), "the Hypershift point is deeper");
        assert_eq!(e.feed_depth(&depth(&[(A, 210)]), t), [key(A, true)]);
        assert!(e.feed_depth(&depth(&[(A, 190)]), t).is_empty(), "Rapid Trigger would have released here");
        assert_eq!(e.feed_depth(&depth(&[]), t), [key(A, false)]);
    }

    #[test]
    fn fn_layer_types_its_binding() {
        let (mut e, t) = (engine(), Instant::now());
        e.cfg.fn_bind[A as usize] = Some(Action::Key { key: S, mods: 0 });
        e.feed_razer(&[RAZER_FN]);
        assert_eq!(e.feed_depth(&depth(&[(A, 150)]), t), [key(S, true)]);
        assert_eq!(e.feed_depth(&depth(&[]), t), [key(S, false)]);
        e.feed_razer(&[]);
        assert_eq!(e.feed_depth(&depth(&[(A, 150)]), t), [key(A, true)]);
    }

    #[test]
    fn a_key_keeps_the_layer_it_went_down_in() {
        let (mut e, t) = (engine(), Instant::now());
        e.cfg.fn_bind[A as usize] = Some(Action::Key { key: S, mods: 0 });
        e.cfg.fn_act[A as usize] = 200;
        assert_eq!(e.feed_depth(&depth(&[(A, 150)]), t), [key(A, true)]);
        e.feed_razer(&[RAZER_FN]);
        assert!(e.feed_depth(&depth(&[(A, 150)]), t).is_empty(), "still the normal layer and point");
        assert_eq!(e.feed_depth(&depth(&[]), t), [key(A, false)]);
        assert_eq!(e.feed_depth(&depth(&[(A, 210)]), t), [key(S, true)]);
        e.feed_razer(&[]);
        assert_eq!(e.feed_depth(&depth(&[]), t), [key(S, false)], "released in the layer it went down in");
    }

    #[test]
    fn snap_tap_switch_follows_its_binding() {
        let (mut e, t) = (engine(), Instant::now());
        e.cfg.fn_bind[LEFT_SHIFT as usize] = None;
        e.cfg.fn_bind[F12 as usize] = Some(Action::System { action: System::SnapTap });
        e.feed_razer(&[RAZER_FN]);
        assert_eq!(e.feed_depth(&depth(&[(LEFT_SHIFT, 150)]), t), [key(LEFT_SHIFT, true)]);
        assert_eq!(e.feed_depth(&depth(&[(LEFT_SHIFT, 150), (F12, 150)]), t), [Output::SnapTap(true)]);
    }

    #[test]
    fn gamepad_switch_asks_the_app_on_every_press() {
        let (mut e, t) = (engine(), Instant::now());
        e.cfg.fn_bind[S as usize] = Some(Action::System { action: System::GamepadToggle });
        e.feed_razer(&[RAZER_FN]);
        for _ in 0..2 {
            assert_eq!(e.feed_depth(&depth(&[(S, 150)]), t), [Output::ToggleGamepad]);
            assert_eq!(e.feed_depth(&depth(&[]), t), []);
        }
    }

    #[test]
    fn a_group_key_pressed_with_fn_leaves_the_group_alone() {
        let (mut e, t) = (snapped(&[A, D], SnapRule::Last), Instant::now());
        e.cfg.fn_bind[A as usize] = Some(Action::Key { key: S, mods: 0 });
        assert_eq!(e.feed_depth(&depth(&[(D, 150)]), t), [key(D, true)]);
        e.feed_razer(&[RAZER_FN]);
        assert_eq!(e.feed_depth(&depth(&[(A, 150), (D, 150)]), t), [key(S, true)], "D keeps typing");
        e.feed_razer(&[]);
        assert_eq!(e.feed_depth(&depth(&[(D, 150)]), t), [key(S, false)]);
    }

    fn depth(keys: &[(u8, u8)]) -> [u8; 256] {
        let mut d = [0; 256];
        for &(k, v) in keys {
            d[k as usize] = v;
        }
        d
    }

    fn key(key: u8, down: bool) -> Output {
        Output::Key { key, down }
    }

    #[test]
    fn lead_follows_the_first_key_held() {
        let (mut e, t) = (engine(), Instant::now());
        let mut feed = |keys: &[(u8, u8)]| {
            let d = depth(keys);
            e.feed_depth(&d, t);
            e.lead(&d).map(|o| match o {
                Output::Depth { key, depth, travel, down } => (key, depth, travel, down),
                _ => unreachable!(),
            })
        };
        assert_eq!(feed(&[(S, 50)]), Some((S, 50, 0, false)));
        assert_eq!(feed(&[(A, 200), (S, 52)]), None);
        assert_eq!(feed(&[(A, 200), (S, 150)]), Some((S, 150, 0, true)));
        assert_eq!(feed(&[(A, 200), (S, 120)]), Some((S, 120, 30, true)));
        assert_eq!(feed(&[(A, 200)]), Some((A, 200, 0, true)));
        assert_eq!(feed(&[]), Some((0, 0, 0, false)));
        assert_eq!(feed(&[]), None);
    }

    #[test]
    fn release_all_clears_the_shown_depth() {
        let (mut e, t) = (engine(), Instant::now());
        let d = depth(&[(A, 150)]);
        e.feed_depth(&d, t);
        e.lead(&d);
        assert_eq!(e.release_all(), [key(A, false), Output::Depth { key: 0, depth: 0, travel: 0, down: false }]);
        assert_eq!(e.release_all(), []);
    }

    #[test]
    fn autorepeat_after_the_delay_at_the_interval() {
        let (mut e, t) = (engine(), Instant::now());
        assert_eq!(e.feed_depth(&depth(&[(A, 150)]), t), [key(A, true)]);
        assert!(e.tick(t + Duration::from_millis(499)).is_empty());
        assert_eq!(e.tick(t + Duration::from_millis(500)), [key(A, true)]);
        assert!(e.tick(t + Duration::from_millis(520)).is_empty());
        assert_eq!(e.tick(t + Duration::from_millis(533)), [key(A, true)]);
        assert_eq!(e.feed_depth(&depth(&[]), t + Duration::from_millis(540)), [key(A, false)]);
        assert!(e.tick(t + Duration::from_secs(2)).is_empty());
        assert_eq!(e.deadline(), None);
    }

    #[test]
    fn no_autorepeat_while_repeat_is_off() {
        let (mut e, t) = (engine(), Instant::now());
        e.feed_depth(&depth(&[(A, 150)]), t);
        e.set_repeat(false, t);
        assert_eq!(e.deadline(), None);
        assert!(e.tick(t + Duration::from_secs(2)).is_empty());
        e.feed_depth(&depth(&[]), t + Duration::from_secs(3));
        assert_eq!(e.feed_depth(&depth(&[(A, 150)]), t + Duration::from_secs(4)), [key(A, true)]);
        assert!(e.tick(t + Duration::from_secs(9)).is_empty());
        e.set_repeat(true, t + Duration::from_secs(9));
        e.feed_depth(&depth(&[]), t + Duration::from_secs(10));
        e.feed_depth(&depth(&[(A, 150)]), t + Duration::from_secs(11));
        assert_eq!(e.tick(t + Duration::from_millis(11_500)), [key(A, true)]);
    }

    #[test]
    fn a_key_held_while_repeat_was_off_repeats_once_it_is_on() {
        let (mut e, t) = (engine(), Instant::now());
        e.set_repeat(false, t);
        e.feed_depth(&depth(&[(A, 150)]), t);
        e.set_repeat(true, t + Duration::from_secs(5));
        assert!(e.tick(t + Duration::from_millis(5_499)).is_empty(), "the delay starts anew");
        assert_eq!(e.tick(t + Duration::from_millis(5_500)), [key(A, true)]);
        e.feed_depth(&depth(&[]), t + Duration::from_secs(6));
        e.set_repeat(false, t + Duration::from_secs(7));
        e.set_repeat(true, t + Duration::from_secs(8));
        assert_eq!(e.deadline(), None, "a released key does not repeat");
    }

    #[test]
    fn autorepeat_after_a_stall_repeats_once() {
        let (mut e, t) = (engine(), Instant::now());
        e.feed_depth(&depth(&[(A, 150)]), t);
        assert_eq!(e.tick(t + Duration::from_millis(600)), [key(A, true)]);
        assert!(e.tick(t + Duration::from_millis(632)).is_empty());
        assert_eq!(e.tick(t + Duration::from_millis(633)), [key(A, true)]);
    }

    #[test]
    fn autorepeat_follows_the_newest_key() {
        let (mut e, t) = (engine(), Instant::now());
        e.feed_depth(&depth(&[(A, 150)]), t);
        e.feed_depth(&depth(&[(A, 150), (S, 150)]), t + Duration::from_millis(100));
        assert_eq!(e.tick(t + Duration::from_millis(600)), [key(S, true)]);
        e.feed_depth(&depth(&[(A, 150)]), t + Duration::from_millis(700));
        assert!(e.tick(t + Duration::from_secs(2)).is_empty());
    }

    #[test]
    fn fn_menu_switches_the_profile() {
        let (mut e, t) = (engine(), Instant::now());
        e.feed_razer(&[RAZER_FN]);
        assert_eq!(e.feed_depth(&depth(&[(MENU, 150)]), t), [Output::NextProfile]);
        assert!(e.feed_depth(&depth(&[]), t).is_empty());
    }

    #[test]
    fn fn_layer_takes_brightness_keys() {
        let (mut e, t) = (engine(), Instant::now());
        e.feed_razer(&[RAZER_FN]);
        assert_eq!(e.feed_depth(&depth(&[(F12, 150)]), t), [Output::Brightness(1)]);
        assert!(e.feed_depth(&depth(&[]), t).is_empty());
        assert_eq!(e.feed_depth(&depth(&[(F11, 150)]), t), [Output::Brightness(-1)]);
        e.feed_depth(&depth(&[]), t);
        assert_eq!(e.feed_depth(&depth(&[(PAUSE, 150)]), t), [Output::Sleep]);
        e.feed_depth(&depth(&[]), t);
        assert_eq!(e.feed_depth(&depth(&[(F9, 150)]), t), [Output::MacroLed]);
        e.feed_depth(&depth(&[]), t);
        e.feed_razer(&[]);
        assert_eq!(e.feed_depth(&depth(&[(F12, 150)]), t), [key(F12, true)]);
    }

    #[test]
    fn fn_types_nothing() {
        let (mut e, t) = (engine(), Instant::now());
        assert!(e.feed_depth(&depth(&[(FN, 150)]), t).is_empty());
        assert!(e.feed_depth(&depth(&[]), t).is_empty());
    }

    #[test]
    fn game_mode_blocks_win() {
        let (mut e, t) = (engine(), Instant::now());
        let fn_f10 = |e: &mut Engine| {
            e.feed_razer(&[RAZER_FN]);
            let out = e.feed_depth(&depth(&[(F10, 150)]), t);
            e.feed_depth(&depth(&[]), t);
            e.feed_razer(&[]);
            out
        };
        assert_eq!(fn_f10(&mut e), [Output::GameMode(true)]);
        assert!(e.feed_depth(&depth(&[(LEFT_WIN, 150)]), t).is_empty());
        e.feed_depth(&depth(&[]), t);
        assert_eq!(fn_f10(&mut e), [Output::GameMode(false)]);
        assert_eq!(e.feed_depth(&depth(&[(LEFT_WIN, 150)]), t), [key(LEFT_WIN, true)]);
    }

    #[test]
    fn releasing_outputs_preserves_held_fn_and_press_edges() {
        let (mut e, t) = (engine(), Instant::now());
        e.feed_razer(&[RAZER_FN]);
        assert_eq!(e.feed_depth(&depth(&[(F10, 150)]), t), [Output::GameMode(true)]);
        e.release_outputs();
        assert!(e.feed_depth(&depth(&[(F10, 150)]), t).is_empty());
        e.feed_depth(&depth(&[]), t);
        assert_eq!(e.feed_depth(&depth(&[(F10, 150)]), t), [Output::GameMode(false)]);
        e.feed_razer(&[]);
        e.feed_depth(&depth(&[]), t);
        assert_eq!(e.feed_depth(&depth(&[(A, 150)]), t), [key(A, true)]);
        assert_eq!(e.release_outputs(), [key(A, false)]);
        assert!(e.feed_depth(&depth(&[(A, 150)]), t).is_empty());
        assert!(e.feed_depth(&depth(&[]), t).is_empty());
        assert_eq!(e.feed_depth(&depth(&[(A, 150)]), t), [key(A, true)]);
    }

    #[test]
    fn fn_layer_keys_do_not_repeat() {
        let (mut e, t) = (engine(), Instant::now());
        e.feed_razer(&[RAZER_FN]);
        e.feed_depth(&depth(&[(F12, 150)]), t);
        assert!(e.tick(t + Duration::from_secs(2)).is_empty());
    }

    #[test]
    fn fn_key_release_is_swallowed_after_fn_lifts() {
        let (mut e, t) = (engine(), Instant::now());
        e.feed_razer(&[RAZER_FN]);
        e.feed_depth(&depth(&[(F12, 150)]), t);
        e.feed_razer(&[]);
        assert!(e.feed_depth(&depth(&[]), t).is_empty());
    }

    #[test]
    fn media_keys_fire_once_per_press() {
        let mut e = engine();
        assert_eq!(e.feed_razer(&[0x55]), [Output::Media(Media::Play)]);
        assert!(e.feed_razer(&[0x55]).is_empty());
        assert!(e.feed_razer(&[]).is_empty());
        assert_eq!(e.feed_razer(&[0x52, 0x53]), [Output::Media(Media::Mute), Output::Media(Media::Prev)]);
        assert_eq!(e.feed_razer(&[0x54]), [Output::Media(Media::Next)]);
    }

    #[test]
    fn release_all_lifts_held_keys() {
        let (mut e, t) = (engine(), Instant::now());
        e.feed_razer(&[RAZER_FN]);
        e.feed_depth(&depth(&[(A, 150), (F12, 150)]), t);
        assert_eq!(e.release_all(), [key(A, false)]);
        assert_eq!(e.deadline(), None);
        assert_eq!(e.feed_depth(&depth(&[(A, 150)]), t), [key(A, true)]);
    }

    #[test]
    fn new_config_keeps_held_keys() {
        let (mut e, t) = (engine(), Instant::now());
        e.feed_depth(&depth(&[(A, 150)]), t);
        let mut cfg = e.cfg.clone();
        cfg.rapid[A as usize] = Some(Trigger { press: 10, release: 10, continuous: false });
        e.set_config(cfg);
        assert_eq!(e.feed_depth(&depth(&[(A, 135)]), t), [key(A, false)]);
    }

    fn bound(pairs: &[(u8, Action)]) -> Engine {
        let mut e = engine();
        for &(k, a) in pairs {
            e.cfg.bind[k as usize] = Some(a);
        }
        e
    }

    const CTRL: u8 = 58;
    const SHIFT: u8 = 44;
    const C: u8 = 48;

    #[test]
    fn bound_key_types_its_target_with_modifiers() {
        let (mut e, t) = (bound(&[(A, Action::Key { key: C, mods: 0x03 })]), Instant::now());
        assert_eq!(e.feed_depth(&depth(&[(A, 150)]), t), [key(CTRL, true), key(SHIFT, true), key(C, true)]);
        assert_eq!(e.tick(t + Duration::from_millis(500)), [key(C, true)]);
        assert_eq!(e.feed_depth(&depth(&[]), t), [key(C, false), key(SHIFT, false), key(CTRL, false)]);
    }

    #[test]
    fn disabled_key_types_nothing() {
        let (mut e, t) = (bound(&[(A, Action::Disabled)]), Instant::now());
        assert!(e.feed_depth(&depth(&[(A, 150)]), t).is_empty());
        assert!(e.tick(t + Duration::from_secs(2)).is_empty());
        assert!(e.feed_depth(&depth(&[]), t).is_empty());
    }

    #[test]
    fn mouse_and_media_bindings() {
        let m = Action::Mouse { button: Mouse::Left };
        let (mut e, t) = (bound(&[(A, m), (S, Action::Media { media: Media::VolumeUp })]), Instant::now());
        let left = |down| Output::Mouse { button: Mouse::Left, down };
        assert_eq!(e.feed_depth(&depth(&[(A, 150), (S, 150)]), t), [left(true), Output::Media(Media::VolumeUp)]);
        assert!(e.tick(t + Duration::from_secs(2)).is_empty());
        assert_eq!(e.feed_depth(&depth(&[]), t), [left(false)]);
    }

    #[test]
    fn release_follows_the_binding_of_the_press() {
        let (mut e, t) = (engine(), Instant::now());
        e.feed_depth(&depth(&[(A, 150)]), t);
        let mut cfg = e.cfg.clone();
        cfg.bind[A as usize] = Some(Action::Disabled);
        e.set_config(cfg);
        assert_eq!(e.release_all(), [key(A, false)]);
    }

    #[test]
    fn parses_razer_reports() {
        assert_eq!(parse_razer(&[0x04, 0x01, 0x55, 0, 0]), Some(vec![0x01, 0x55]));
        assert_eq!(parse_razer(&[0x04, 0, 0]), Some(vec![]));
        assert_eq!(parse_razer(&[0x07, 31, 9]), None);
    }

    const M: u16 = 7;

    fn with_macro(mode: MacroMode, count: u8) -> Engine {
        let mut e = bound(&[(A, Action::Macro { id: M, mode, count })]);
        let ms = Event::Delay { ms: 10 };
        e.cfg.macros.insert(M, vec![Event::Key { key: C, down: true }, ms, Event::Key { key: C, down: false }, ms]);
        e
    }

    fn at(t: Instant, ms: u64) -> Instant {
        t + Duration::from_millis(ms)
    }

    /// Presses A (`Some(true)`), releases it or leaves it, then ticks.
    fn step_at(e: &mut Engine, t: Instant, down: Option<bool>) -> Vec<Output> {
        let mut out = match down {
            Some(true) => e.feed_depth(&depth(&[(A, 150)]), t),
            Some(false) => e.feed_depth(&depth(&[]), t),
            None => Vec::new(),
        };
        out.extend(e.tick(t));
        out
    }

    #[test]
    fn macro_plays_its_passes_with_delays() {
        let (mut e, t) = (with_macro(MacroMode::Times, 2), Instant::now());
        assert_eq!(step_at(&mut e, t, Some(true)), [key(C, true)]);
        assert_eq!(e.deadline(), Some(at(t, 10)));
        assert!(step_at(&mut e, at(t, 5), Some(false)).is_empty());
        assert_eq!(step_at(&mut e, at(t, 10), None), [key(C, false)]);
        assert_eq!(step_at(&mut e, at(t, 21), None), [key(C, true)]);
        assert_eq!(step_at(&mut e, at(t, 31), None), [key(C, false)]);
        assert!(step_at(&mut e, at(t, 60), None).is_empty());
        assert_eq!(e.deadline(), None);
    }

    #[test]
    fn a_press_while_playing_times_is_ignored() {
        let (mut e, t) = (with_macro(MacroMode::Times, 1), Instant::now());
        step_at(&mut e, t, Some(true));
        step_at(&mut e, at(t, 1), Some(false));
        assert!(step_at(&mut e, at(t, 2), Some(true)).is_empty());
        assert_eq!(step_at(&mut e, at(t, 10), None), [key(C, false)]);
        assert!(step_at(&mut e, at(t, 30), None).is_empty());
    }

    #[test]
    fn hold_loops_until_release_and_finishes_the_pass() {
        let (mut e, t) = (with_macro(MacroMode::Hold, 1), Instant::now());
        step_at(&mut e, t, Some(true));
        step_at(&mut e, at(t, 10), None);
        assert_eq!(step_at(&mut e, at(t, 21), None), [key(C, true)]);
        assert!(step_at(&mut e, at(t, 25), Some(false)).is_empty());
        assert_eq!(step_at(&mut e, at(t, 31), None), [key(C, false)]);
        assert!(step_at(&mut e, at(t, 100), None).is_empty());
        assert_eq!(e.deadline(), None);
    }

    #[test]
    fn toggle_stops_on_the_next_press() {
        let (mut e, t) = (with_macro(MacroMode::Toggle, 1), Instant::now());
        step_at(&mut e, t, Some(true));
        step_at(&mut e, at(t, 1), Some(false));
        step_at(&mut e, at(t, 10), None);
        assert_eq!(step_at(&mut e, at(t, 21), None), [key(C, true)]);
        assert!(step_at(&mut e, at(t, 22), Some(true)).is_empty());
        assert_eq!(step_at(&mut e, at(t, 31), None), [key(C, false)]);
        assert!(step_at(&mut e, at(t, 100), None).is_empty());
    }

    #[test]
    fn release_all_lifts_what_a_macro_holds() {
        let (mut e, t) = (with_macro(MacroMode::Hold, 1), Instant::now());
        step_at(&mut e, t, Some(true));
        assert_eq!(e.release_all(), [key(C, false)]);
        assert_eq!(e.deadline(), None);
    }

    #[test]
    fn a_macro_without_delays_yields_between_passes() {
        let mut e = bound(&[(A, Action::Macro { id: M, mode: MacroMode::Hold, count: 1 })]);
        e.cfg.macros.insert(M, vec![Event::Key { key: C, down: true }, Event::Key { key: C, down: false }]);
        let t = Instant::now();
        assert_eq!(step_at(&mut e, t, Some(true)), [key(C, true), key(C, false)]);
        assert_eq!(e.deadline(), Some(at(t, 1)));
    }

    fn snapped(keys: &[u8], rule: SnapRule) -> Engine {
        let mut e = engine();
        let mut cfg = e.cfg.clone();
        cfg.snap = vec![SnapGroup { keys: keys.to_vec(), rule }];
        cfg.snap_on = true;
        e.set_config(cfg);
        e
    }

    #[test]
    fn snap_last_types_the_newest_and_returns_to_the_held() {
        let (mut e, t) = (snapped(&[A, D], SnapRule::Last), Instant::now());
        assert_eq!(e.feed_depth(&depth(&[(A, 150)]), t), [key(A, true)]);
        assert_eq!(e.feed_depth(&depth(&[(A, 150), (D, 150)]), t), [key(A, false), key(D, true)]);
        assert_eq!(e.feed_depth(&depth(&[(A, 150)]), t), [key(D, false), key(A, true)]);
        assert_eq!(e.feed_depth(&depth(&[]), t), [key(A, false)]);
    }

    #[test]
    fn snap_last_with_three_keys_falls_back_in_order() {
        let (mut e, t) = (snapped(&[A, S, D], SnapRule::Last), Instant::now());
        assert_eq!(e.feed_depth(&depth(&[(A, 150)]), t), [key(A, true)]);
        assert_eq!(e.feed_depth(&depth(&[(A, 150), (S, 150)]), t), [key(A, false), key(S, true)]);
        assert_eq!(e.feed_depth(&depth(&[(A, 150), (S, 150), (D, 150)]), t), [key(S, false), key(D, true)]);
        assert_eq!(e.feed_depth(&depth(&[(A, 150), (S, 150)]), t), [key(D, false), key(S, true)]);
        assert_eq!(e.feed_depth(&depth(&[(A, 150)]), t), [key(S, false), key(A, true)]);
    }

    #[test]
    fn snap_neutral_types_nothing_while_both_are_held() {
        let (mut e, t) = (snapped(&[A, D], SnapRule::Neutral), Instant::now());
        assert_eq!(e.feed_depth(&depth(&[(A, 150)]), t), [key(A, true)]);
        assert_eq!(e.feed_depth(&depth(&[(A, 150), (D, 150)]), t), [key(A, false)]);
        assert_eq!(e.feed_depth(&depth(&[(D, 150)]), t), [key(D, true)]);
        assert_eq!(e.feed_depth(&depth(&[]), t), [key(D, false)]);
    }

    #[test]
    fn snap_deeper_switches_only_past_the_margin() {
        let (mut e, t) = (snapped(&[A, D], SnapRule::Deeper), Instant::now());
        assert_eq!(e.feed_depth(&depth(&[(A, 150)]), t), [key(A, true)]);
        assert!(e.feed_depth(&depth(&[(A, 150), (D, 155)]), t).is_empty());
        assert_eq!(e.feed_depth(&depth(&[(A, 150), (D, 170)]), t), [key(A, false), key(D, true)]);
        assert!(e.feed_depth(&depth(&[(A, 175), (D, 170)]), t).is_empty());
        assert_eq!(e.feed_depth(&depth(&[(A, 190), (D, 170)]), t), [key(D, false), key(A, true)]);
    }

    #[test]
    fn snap_with_rapid_trigger_brings_back_the_other_key() {
        let (mut e, t) = (snapped(&[A, D], SnapRule::Last), Instant::now());
        let mut cfg = e.cfg.clone();
        cfg.rapid[D as usize] = Some(Trigger { press: 10, release: 10, continuous: false });
        e.set_config(cfg);
        assert_eq!(e.feed_depth(&depth(&[(A, 150)]), t), [key(A, true)]);
        assert_eq!(e.feed_depth(&depth(&[(A, 150), (D, 200)]), t), [key(A, false), key(D, true)]);
        assert_eq!(e.feed_depth(&depth(&[(A, 150), (D, 185)]), t), [key(D, false), key(A, true)]);
    }

    #[test]
    fn snap_types_the_binding_of_the_active_key() {
        let (mut e, t) = (snapped(&[A, D], SnapRule::Last), Instant::now());
        e.cfg.bind[D as usize] = Some(Action::Key { key: S, mods: 0 });
        assert_eq!(e.feed_depth(&depth(&[(A, 150)]), t), [key(A, true)]);
        assert_eq!(e.feed_depth(&depth(&[(A, 150), (D, 150)]), t), [key(A, false), key(S, true)]);
    }

    #[test]
    fn fn_left_shift_toggles_snap_tap() {
        let (mut e, t) = (snapped(&[A, D], SnapRule::Last), Instant::now());
        let toggle = |e: &mut Engine| {
            e.feed_razer(&[RAZER_FN]);
            let out = e.feed_depth(&depth(&[(LEFT_SHIFT, 150)]), t);
            e.feed_depth(&depth(&[]), t);
            e.feed_razer(&[]);
            out
        };
        assert_eq!(toggle(&mut e), [Output::SnapTap(false)]);
        assert_eq!(e.feed_depth(&depth(&[(A, 150), (D, 150)]), t), [key(A, true), key(D, true)]);
        e.feed_depth(&depth(&[]), t);
        assert_eq!(toggle(&mut e), [Output::SnapTap(true)]);
        assert_eq!(e.feed_depth(&depth(&[(A, 150), (D, 150)]), t), [key(D, true)]);
    }

    #[test]
    fn turning_snap_tap_off_types_every_held_key() {
        let (mut e, t) = (snapped(&[A, D], SnapRule::Last), Instant::now());
        assert_eq!(e.feed_depth(&depth(&[(A, 150), (D, 150)]), t), [key(D, true)]);
        e.feed_razer(&[RAZER_FN]);
        assert_eq!(e.feed_depth(&depth(&[(A, 150), (D, 150), (LEFT_SHIFT, 150)]), t), [Output::SnapTap(false), key(A, true)]);
    }

    #[test]
    fn fn_left_shift_toggles_without_groups() {
        let (mut e, t) = (engine(), Instant::now());
        e.feed_razer(&[RAZER_FN]);
        assert_eq!(e.feed_depth(&depth(&[(LEFT_SHIFT, 150)]), t), [Output::SnapTap(true)]);
        assert!(e.feed_depth(&depth(&[]), t).is_empty());
    }

    #[test]
    fn new_snap_groups_take_held_keys() {
        let (mut e, t) = (engine(), Instant::now());
        e.feed_depth(&depth(&[(A, 150), (D, 150)]), t);
        let mut cfg = e.cfg.clone();
        cfg.snap = vec![SnapGroup { keys: vec![A, D], rule: SnapRule::Last }];
        cfg.snap_on = true;
        e.set_config(cfg);
        assert_eq!(e.feed_depth(&depth(&[(A, 150), (D, 150)]), t), [key(A, false)]);
    }

    #[test]
    fn a_key_leaving_its_group_still_releases() {
        let (mut e, t) = (snapped(&[A, D], SnapRule::Last), Instant::now());
        e.feed_depth(&depth(&[(A, 150), (D, 150)]), t);
        let mut cfg = e.cfg.clone();
        cfg.snap.clear();
        e.set_config(cfg);
        assert_eq!(e.feed_depth(&depth(&[(A, 150)]), t), [key(D, false)]);
    }

    #[test]
    fn a_key_in_two_groups_follows_the_first() {
        let (mut e, t) = (engine(), Instant::now());
        let mut cfg = e.cfg.clone();
        cfg.snap = vec![SnapGroup { keys: vec![A, D], rule: SnapRule::Last }, SnapGroup { keys: vec![D, S], rule: SnapRule::Last }];
        cfg.snap_on = true;
        e.set_config(cfg);
        assert_eq!(e.feed_depth(&depth(&[(A, 150)]), t), [key(A, true)]);
        assert_eq!(e.feed_depth(&depth(&[(A, 150), (D, 150)]), t), [key(A, false), key(D, true)]);
        assert!(e.feed_depth(&depth(&[(A, 150), (D, 150)]), t).is_empty());
    }

    #[test]
    fn release_all_forgets_snap_presses() {
        let (mut e, t) = (snapped(&[A, D], SnapRule::Last), Instant::now());
        e.feed_depth(&depth(&[(A, 150), (D, 150)]), t);
        assert_eq!(e.release_all(), [key(D, false)]);
        assert_eq!(e.feed_depth(&depth(&[(A, 150)]), t), [key(A, true)]);
    }

    #[test]
    fn snap_releases_the_old_key_before_pressing_the_new_one_whatever_the_group_order() {
        let (mut e, t) = (snapped(&[A, D], SnapRule::Last), Instant::now());
        assert_eq!(e.feed_depth(&depth(&[(D, 150)]), t), [key(D, true)]);
        assert_eq!(e.feed_depth(&depth(&[(D, 150), (A, 150)]), t), [key(D, false), key(A, true)]);
    }

    #[test]
    fn snap_off_types_all_held_keys_of_a_group_in_listed_order() {
        let (mut e, t) = (snapped(&[A, S, D], SnapRule::Last), Instant::now());
        e.cfg.snap_on = false;
        assert_eq!(e.feed_depth(&depth(&[(D, 150), (S, 150), (A, 150)]), t), [key(A, true), key(S, true), key(D, true)]);
        assert_eq!(e.feed_depth(&depth(&[(S, 150)]), t), [key(A, false), key(D, false)]);
    }

    #[test]
    fn snap_skips_a_key_that_went_down_in_the_fn_layer() {
        let (mut e, t) = (snapped(&[A, D], SnapRule::Last), Instant::now());
        e.feed_razer(&[RAZER_FN]);
        e.feed_depth(&depth(&[(A, 150)]), t);
        e.feed_razer(&[]);
        let out = e.feed_depth(&depth(&[(A, 150), (D, 150)]), t);
        assert_eq!(out, [key(D, true)]);
        assert!(e.feed_depth(&depth(&[(A, 150), (D, 150)]), t).is_empty());
    }

    #[test]
    fn plain_typing_ignores_bindings_but_keeps_disabled_keys() {
        let remap = Action::Key { key: C, mods: 0x04 };
        let mut e = bound(&[(A, remap), (S, Action::Media { media: Media::VolumeUp }), (D, Action::Disabled)]);
        let t = Instant::now();
        assert!(e.set_plain(true).is_empty(), "nothing was held");
        assert_eq!(e.feed_depth(&depth(&[(A, 150), (S, 150), (D, 150)]), t), [key(A, true), key(S, true)]);
        assert_eq!(e.feed_depth(&depth(&[]), t), [key(A, false), key(S, false)]);
    }

    #[test]
    fn plain_typing_has_no_macros_fn_layer_or_media_keys() {
        let mut e = with_macro(MacroMode::Times, 1);
        e.cfg.fn_bind[S as usize] = Some(Action::Key { key: D, mods: 0 });
        let t = Instant::now();
        e.set_plain(true);
        assert_eq!(step_at(&mut e, t, Some(true)), [key(A, true)], "the macro key types itself");
        step_at(&mut e, t, Some(false));
        assert!(e.feed_razer(&[0x55]).is_empty(), "Play/Pause");
        e.feed_razer(&[RAZER_FN]);
        assert_eq!(e.feed_depth(&depth(&[(PAUSE, 150), (S, 150)]), t), [key(S, true), key(PAUSE, true)]);
        assert_eq!(e.feed_depth(&depth(&[]), t), [key(S, false), key(PAUSE, false)]);
    }

    #[test]
    fn plain_typing_keeps_snap_tap_rapid_trigger_and_repeat() {
        let (mut e, t) = (snapped(&[A, D], SnapRule::Last), Instant::now());
        e.cfg.bind[A as usize] = Some(Action::Key { key: C, mods: 0 });
        e.cfg.rapid[D as usize] = RT10;
        e.set_plain(true);
        assert_eq!(e.feed_depth(&depth(&[(A, 150)]), t), [key(A, true)]);
        assert_eq!(e.feed_depth(&depth(&[(A, 150), (D, 150)]), t), [key(A, false), key(D, true)]);
        assert_eq!(e.feed_depth(&depth(&[(A, 150), (D, 135)]), t), [key(D, false), key(A, true)], "Rapid Trigger");
        assert_eq!(e.tick(at(t, 500)), [key(A, true)], "repeat");
    }

    #[test]
    fn entering_plain_typing_lifts_only_what_a_key_would_not_type_itself() {
        let mouse = Action::Mouse { button: Mouse::Left };
        let mut e = bound(&[(S, Action::Key { key: C, mods: 0x01 }), (D, mouse)]);
        let t = Instant::now();
        e.feed_depth(&depth(&[(A, 150), (S, 150), (D, 150)]), t);
        let lifted = e.set_plain(true);
        assert_eq!(lifted, [key(C, false), key(CTRL, false), Output::Mouse { button: Mouse::Left, down: false }]);
        assert!(e.tick(at(t, 500)).is_empty(), "the remapped key no longer repeats");
        assert!(e.feed_depth(&depth(&[(A, 150), (S, 150), (D, 150)]), t).is_empty(), "held keys wait for their release");
        assert_eq!(e.feed_depth(&depth(&[]), t), [key(A, false)]);
        assert!(e.set_plain(true).is_empty(), "already plain");
    }

    #[test]
    fn entering_plain_typing_stops_a_playing_macro() {
        let mut e = with_macro(MacroMode::Hold, 1);
        let t = Instant::now();
        assert_eq!(step_at(&mut e, t, Some(true)), [key(C, true)]);
        assert_eq!(e.set_plain(true), [key(C, false)]);
        assert!(e.tick(at(t, 50)).is_empty());
        assert_eq!(e.deadline(), None);
    }

    #[test]
    fn leaving_plain_typing_keeps_held_keys_and_brings_bindings_back() {
        let mut e = bound(&[(S, Action::Key { key: C, mods: 0 })]);
        let t = Instant::now();
        e.set_plain(true);
        assert_eq!(e.feed_depth(&depth(&[(A, 150), (S, 150)]), t), [key(A, true), key(S, true)]);
        assert!(e.set_plain(false).is_empty());
        assert_eq!(e.feed_depth(&depth(&[]), t), [key(A, false), key(S, false)], "released as pressed");
        assert_eq!(e.feed_depth(&depth(&[(S, 150)]), t), [key(C, true)]);
    }

    #[test]
    fn snap_rules_in_json() {
        let g: SnapGroup = serde_json::from_str(r#"{"keys": [31, 33], "rule": "deeper"}"#).unwrap();
        assert_eq!(g, SnapGroup { keys: vec![A, D], rule: SnapRule::Deeper });
    }
}
