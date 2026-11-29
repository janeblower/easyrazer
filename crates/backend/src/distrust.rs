//! Profiles read from a keyboard's flash. Any process can write the flash through the control
//! interface, so what a profile got from there is not run by the engine until the user accepts
//! it: the service types through a virtual keyboard that UIPI does not stop.

use std::collections::BTreeMap;

use razer_core::binding::{self, Action};
use razer_core::profiles::{RawKey, Snapshot};
use razer_core::rapid::Config;

/// What a binding read from the flash may do before it is accepted: type its own key, do
/// nothing, or run a media or keyboard function. Other keys, mouse buttons and macros type
/// something that was never pressed.
pub fn harmless(key: u8, action: Option<Action>) -> bool {
    match action {
        None | Some(Action::Disabled | Action::Media { .. } | Action::System { .. }) => true,
        Some(Action::Key { key: k, mods }) => k == key && mods == 0,
        Some(Action::Mouse { .. } | Action::Macro { .. }) => false,
    }
}

/// The engine's config with every binding that is not `harmless` typing its own key instead.
pub fn restrain(cfg: &mut Config) {
    for layer in [&mut cfg.bind, &mut cfg.fn_bind] {
        for (key, action) in layer.iter_mut().enumerate() {
            if !harmless(key as u8, *action) {
                *action = None;
            }
        }
    }
}

/// The profile as the engine runs it until accepted: keys that are not `harmless` bound to
/// themselves, press points kept.
pub fn restrained(data: &Snapshot) -> Snapshot {
    let layer = |l: &BTreeMap<u8, RawKey>| {
        l.iter()
            .map(|(&k, r)| {
                // A key without a HID usage cannot type itself, so it does nothing instead.
                let own = binding::encode(binding::factory(k))
                    .or_else(|| binding::encode(Action::Disabled))
                    .filter(|_| !harmless(k, binding::decode(r.fn_id, &r.fn_data)));
                let r = match own {
                    Some((fn_id, fn_data)) => RawKey { fn_id, fn_data, ..r.clone() },
                    None => r.clone(),
                };
                (k, r)
            })
            .collect()
    };
    Snapshot { normal: layer(&data.normal), hypershift: layer(&data.hypershift), look: data.look.clone() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use razer_core::binding::{MacroMode, Mouse, System};
    use razer_core::rapid::Media;
    use std::time::Duration;

    const A: u8 = 31;
    const B: u8 = 50;
    const SHIFT: u8 = 44;

    fn raw(a: Action) -> RawKey {
        let (fn_id, fn_data) = binding::encode(a).unwrap();
        RawKey { thr_low: 40, thr_high: 0, fn_id, fn_data }
    }

    fn config() -> Config {
        Config {
            act: [100; 256],
            fn_act: [100; 256],
            rapid: [None; 256],
            bind: [None; 256],
            fn_bind: [None; 256],
            repeat_delay: Duration::from_millis(500),
            repeat_interval: Duration::from_millis(33),
            macros: BTreeMap::new(),
            snap: Vec::new(),
            snap_on: false,
            margin: 12,
        }
    }

    #[test]
    fn only_what_types_nothing_new_is_harmless() {
        assert!(harmless(A, None));
        assert!(harmless(A, Some(binding::factory(A))));
        assert!(harmless(A, Some(Action::Disabled)));
        assert!(harmless(A, Some(Action::Media { media: Media::VolumeUp })));
        assert!(harmless(A, Some(Action::System { action: System::SnapTap })));
        assert!(!harmless(A, Some(binding::factory(B))));
        assert!(!harmless(A, Some(Action::Key { key: A, mods: 0x04 })), "Alt+A is not A");
        assert!(!harmless(A, Some(Action::Mouse { button: Mouse::Left })));
        assert!(!harmless(A, Some(Action::Macro { id: 1, mode: MacroMode::Times, count: 1 })));
    }

    #[test]
    fn a_profile_read_from_the_keyboard_runs_no_remap_or_macro() {
        let mut cfg = config();
        cfg.bind[A as usize] = Some(Action::Key { key: B, mods: 0x04 });
        cfg.bind[B as usize] = Some(Action::Disabled);
        cfg.fn_bind[A as usize] = Some(Action::Macro { id: 7, mode: MacroMode::Hold, count: 1 });
        cfg.fn_bind[SHIFT as usize] = Some(Action::System { action: System::SnapTap });
        restrain(&mut cfg);
        assert_eq!(cfg.bind[A as usize], None, "A types itself");
        assert_eq!(cfg.bind[B as usize], Some(Action::Disabled));
        assert_eq!(cfg.fn_bind[A as usize], None);
        assert_eq!(cfg.fn_bind[SHIFT as usize], Some(Action::System { action: System::SnapTap }));
    }

    #[test]
    fn writing_from_the_settings_keeps_press_points_and_drops_remaps() {
        let mut data = Snapshot::default();
        data.normal.insert(A, raw(binding::factory(B)));
        data.normal.insert(B, raw(Action::Media { media: Media::Mute }));
        data.hypershift.insert(A, raw(Action::Mouse { button: Mouse::Right }));
        let out = restrained(&data);
        assert_eq!(out.normal[&A], raw(binding::factory(A)));
        assert_eq!(out.normal[&B], data.normal[&B]);
        assert_eq!(out.hypershift[&A], raw(binding::factory(A)));
    }
}
