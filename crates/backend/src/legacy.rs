//! The settings of the app before the service, as the service takes them over. Any process of
//! the user may have written that file, so only the keyboards and the language come over, and
//! each profile and macro passes the checks a client's own edits and profile files pass.

use std::collections::BTreeMap;

use crate::serve::{MAX_ID, MAX_MACROS, MAX_NAME, MAX_STEPS};
use crate::settings::{DeviceData, Macro, Settings};
use easyrazer_api::dto::LegacySummary;
use razer_core::binding::{self, Action};
use razer_core::profiles::RawKey;
use crate::{device, i18n, transfer};

/// More than anyone has; each keyboard costs a full read of its slots.
const MAX_KEYBOARDS: usize = 64;
/// The app makes profiles one at a time; a few dozen is a lot.
const MAX_PROFILES: usize = 200;
/// A keyboard's own name, as renaming it cuts it.
const DEVICE_NAME: usize = 40;

/// What passed: keyboards by serial and by model, and a language the app has.
#[derive(Debug, Default)]
pub struct Admitted {
    pub devices: BTreeMap<String, DeviceData>,
    pub legacy: BTreeMap<u16, DeviceData>,
    pub language: Option<String>,
}

fn fits(text: &str, max: usize) -> bool {
    text.chars().count() <= max
}

fn macro_ok(m: &Macro) -> bool {
    fits(&m.name, MAX_NAME) && m.events.len() <= MAX_STEPS && razer_core::macros::encode(&m.events).is_some()
}

/// One keyboard rebuilt from scratch: every profile goes through a profile file's import,
/// which clamps press points to the model and drops keys and controls it lacks.
fn admit_device(old: &DeviceData, macros: bool) -> DeviceData {
    let name = old
        .name
        .as_deref()
        .filter(|n| fits(n, MAX_NAME))
        .map(|n| n.trim().chars().take(DEVICE_NAME).collect::<String>().trim_end().to_string())
        .filter(|n| !n.is_empty());
    let mut d = DeviceData {
        pid: old.pid,
        name,
        driver_mode: old.driver_mode,
        snap_tap_bound: old.snap_tap_bound,
        gamepad_toggle_bound: old.gamepad_toggle_bound,
        ..DeviceData::default()
    };
    let mut slots = [false; 6];
    for p in old.profiles.iter().take(MAX_PROFILES) {
        if !fits(&p.name, MAX_NAME) {
            continue;
        }
        let Some(file) = transfer::export(old, p.id) else { continue };
        if file.macros.len() + d.macros.len() > MAX_MACROS
            || file.macros.values().any(|m| !macro_ok(&Macro { name: m.name.clone(), events: m.events.clone(), written: false }))
        {
            continue;
        }
        let Ok(imported) = transfer::import(&mut d, file) else { continue };
        // The flash slot it was written to stays its own, so reading the slots finds it again.
        let slot = p.slot.filter(|&s| (1..=5).contains(&s) && !slots[usize::from(s)]);
        if let Some(new) = d.profile_mut(imported.id) {
            new.name = p.name.clone();
            new.slot = slot;
        }
        if let Some(s) = slot {
            slots[usize::from(s)] = true;
        }
        if old.loaded == Some(p.id) {
            d.loaded = Some(imported.id);
        }
    }
    // Macros no profile plays came with the library, not with a profile.
    for m in old.macros.values() {
        if d.macros.len() >= MAX_MACROS {
            break;
        }
        if macro_ok(m) && !d.macros.values().any(|k| k.name == m.name && k.events == m.events) {
            let id = device::next_macro_id(&d.macros);
            d.macros.insert(id, Macro { name: m.name.clone(), events: m.events.clone(), written: false });
        }
    }
    if !macros {
        drop_macros(&mut d);
    }
    d
}

/// The key plays a macro.
fn plays_macro(raw: &RawKey) -> bool {
    matches!(binding::decode(raw.fn_id, &raw.fn_data), Some(Action::Macro { .. }))
}

/// Macros stay behind: the library goes, and keys that played one get their own key back.
fn drop_macros(d: &mut DeviceData) {
    d.macros.clear();
    for p in &mut d.profiles {
        for (&key, raw) in p.data.normal.iter_mut().chain(p.data.hypershift.iter_mut()) {
            if plays_macro(raw)
                && let Some((fn_id, fn_data)) = binding::encode(binding::factory(key))
            {
                raw.fn_id = fn_id;
                raw.fn_data = fn_data;
            }
        }
    }
}

/// What `admitted` holds, counted for the user.
pub fn summary(admitted: &Admitted) -> LegacySummary {
    let all = || admitted.devices.values().chain(admitted.legacy.values());
    let bindings = all()
        .flat_map(|d| &d.profiles)
        .flat_map(|p| p.data.normal.iter().chain(&p.data.hypershift))
        .filter(|(key, raw)| binding::decode(raw.fn_id, &raw.fn_data) != Some(binding::factory(**key)))
        .count();
    LegacySummary {
        keyboards: all().count(),
        profiles: all().map(|d| d.profiles.len()).sum(),
        macros: all().map(|d| d.macros.len()).sum(),
        bindings,
    }
}

/// What may come over; macros, which type on their own, only with `macros`.
pub fn admit(old: &Settings, macros: bool) -> Admitted {
    let devices = old
        .devices
        .iter()
        .filter(|(id, d)| fits(id, MAX_ID) && razer_core::devices::by_pid(d.pid).is_some())
        .take(MAX_KEYBOARDS)
        .map(|(id, d)| (id.clone(), admit_device(d, macros)))
        .collect();
    let legacy = old
        .legacy
        .iter()
        .filter(|(pid, d)| d.pid == **pid && razer_core::devices::by_pid(**pid).is_some())
        .take(MAX_KEYBOARDS)
        .map(|(&pid, d)| (pid, admit_device(d, macros)))
        .collect();
    let language = old.language.clone().filter(|l| i18n::known(l));
    Admitted { devices, legacy, language }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::Profile;
    use razer_core::binding::{self, Action, MacroMode};
    use razer_core::macros::Event;
    use razer_core::profiles::RawKey;

    fn profile(id: u32, name: &str, slot: Option<u8>) -> Profile {
        Profile { id, name: name.into(), slot, ..Profile::default() }
    }

    fn playing(id: u32, macro_id: u16) -> Profile {
        let (fn_id, fn_data) = binding::encode(Action::Macro { id: macro_id, mode: MacroMode::Times, count: 1 }).unwrap();
        let mut p = profile(id, "plays", None);
        p.data.normal.insert(31, RawKey { thr_low: 255, thr_high: 0, fn_id, fn_data });
        p
    }

    #[test]
    fn only_keyboards_and_a_known_language_come_over() {
        let mut old = Settings { unverified_writes: true, dev_mode: true, dev_log_size: usize::MAX, language: Some("xx".into()), ..Settings::default() };
        old.devices.insert("PM1".into(), DeviceData { pid: 0x0266, profiles: vec![profile(1, "a", Some(2))], loaded: Some(1), driver_mode: true, ..Default::default() });
        let a = admit(&old, true);
        assert_eq!(a.language, None);
        let d = &a.devices["PM1"];
        assert_eq!((d.profiles.len(), d.profiles[0].name.as_str(), d.profiles[0].slot, d.driver_mode), (1, "a", Some(2), true));
        assert_eq!(d.loaded, Some(d.profiles[0].id));
        assert_eq!(admit(&Settings { language: Some("ru".into()), ..Settings::default() }, true).language.as_deref(), Some("ru"));
    }

    #[test]
    fn what_a_client_could_not_set_does_not_come_over() {
        let long = "x".repeat(MAX_NAME + 1);
        let mut old = Settings::default();
        let huge = Macro { name: "huge".into(), events: vec![Event::Delay { ms: 1 }; MAX_STEPS + 1], written: true };
        let long_name = Macro { name: long.clone(), events: Vec::new(), written: true };
        let mut d = DeviceData { pid: 0x0266, name: Some(long.clone()), ..Default::default() };
        d.macros.insert(1, huge);
        d.macros.insert(2, long_name);
        d.profiles = vec![profile(1, &long, None), playing(2, 1), profile(3, "dup", Some(9)), profile(4, "ok", Some(1)), profile(5, "same", Some(1))];
        old.devices.insert(long.repeat(3), d.clone());
        old.devices.insert("PM1".into(), d);
        old.devices.insert("UNKNOWN".into(), DeviceData { pid: 0xFFFF, profiles: vec![profile(1, "u", None)], ..Default::default() });
        old.legacy.insert(0x0266, DeviceData { pid: 0x02A6, ..Default::default() });
        let a = admit(&old, true);
        assert_eq!(a.devices.keys().collect::<Vec<_>>(), ["PM1"], "an oversized id or an unknown model stays out");
        assert!(a.legacy.is_empty(), "a model filed under another's PID stays out");
        let d = &a.devices["PM1"];
        assert_eq!(d.name, None);
        let names: Vec<_> = d.profiles.iter().map(|p| (p.name.as_str(), p.slot)).collect();
        assert_eq!(names, [("dup", None), ("ok", Some(1)), ("same", None)], "a slot is one profile's, 1 to 5");
        assert!(d.macros.is_empty(), "{:?}", d.macros);
    }

    #[test]
    fn a_profile_brings_its_macros_and_the_library_keeps_the_rest() {
        let mut d = DeviceData { pid: 0x0266, profiles: vec![playing(1, 7)], ..Default::default() };
        d.macros.insert(7, Macro { name: "bound".into(), events: vec![Event::Key { key: 31, down: true }], written: true });
        d.macros.insert(8, Macro { name: "loose".into(), events: vec![Event::Delay { ms: 5 }], written: true });
        let old = Settings { devices: [("PM1".into(), d)].into(), ..Settings::default() };
        let a = admit(&old, true);
        let got = &a.devices["PM1"];
        let names: Vec<_> = got.macros.values().map(|m| (m.name.as_str(), m.written)).collect();
        assert_eq!(names, [("bound", false), ("loose", false)], "nothing counts as in flash until written");
        let bound = got.macros.iter().find(|(_, m)| m.name == "bound").map(|(&id, _)| id).unwrap();
        let key = &got.profiles[0].data.normal[&31];
        assert!(matches!(binding::decode(key.fn_id, &key.fn_data), Some(Action::Macro { id, .. }) if id == bound));
    }

    #[test]
    fn without_macros_the_library_and_its_keys_stay_behind() {
        let mut d = DeviceData { pid: 0x0266, profiles: vec![playing(1, 7)], ..Default::default() };
        d.macros.insert(7, Macro { name: "bound".into(), events: vec![Event::Key { key: 31, down: true }], written: true });
        let old = Settings { devices: [("PM1".into(), d)].into(), ..Settings::default() };
        let summary = summary(&admit(&old, true));
        assert_eq!((summary.keyboards, summary.profiles, summary.macros, summary.bindings), (1, 1, 1, 1));
        let a = admit(&old, false);
        let got = &a.devices["PM1"];
        assert!(got.macros.is_empty());
        let key = &got.profiles[0].data.normal[&31];
        assert_eq!(binding::decode(key.fn_id, &key.fn_data), Some(binding::factory(31)));
        assert_eq!(key.thr_low, 255, "the press point stays");
        assert_eq!(super::summary(&a).bindings, 0);
    }

    #[test]
    fn keyboards_and_profiles_are_bounded() {
        let mut old = Settings::default();
        for n in 0..MAX_KEYBOARDS + 5 {
            old.devices.insert(format!("K{n:03}"), DeviceData { pid: 0x0266, ..Default::default() });
        }
        old.devices.get_mut("K000").unwrap().profiles = (1..=MAX_PROFILES as u32 + 5).map(|i| profile(i, &format!("p{i}"), None)).collect();
        let a = admit(&old, true);
        assert_eq!(a.devices.len(), MAX_KEYBOARDS);
        assert_eq!(a.devices["K000"].profiles.len(), MAX_PROFILES);
    }
}
