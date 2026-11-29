//! Every request served by the backend: by the service for its clients, or in the window's
//! own process when no service is installed.

use crate::{Backend, api};
use easyrazer_api::dto::{
    Actuation, AppSettings, DevKey, DeviceInfo, DevicesView, Edits, HypershiftEdits, ImportView,
    KeyPath, LightingState, MacroState, ProfilesView, Status, WriteResult,
};
use easyrazer_api::gamepad::{Config, DriverStatus, Input};
use easyrazer_api::settings::{CloseAction, DevPanel, DevTraffic, DevWindow};
use easyrazer_api::{Handler, NOT_LIVE, Peer};
use razer_core::binding::Action;
use razer_core::lighting::Look;
use razer_core::logged::Entry;
use razer_core::macros;
use std::collections::BTreeMap;
use std::sync::Arc;

type SeesInput = Box<dyn Fn(&Peer) -> bool + Send + Sync>;

pub struct Service {
    backend: Arc<Backend>,
    sees_input: SeesInput,
    log: fn(&str),
}

type R<T> = Result<T, String>;

/// Bounds on what a client may store, so one cannot bloat the settings or the log.
const MAX_ID: usize = 256;
const MAX_NAME: usize = 128;
const MAX_RECENT: usize = 1024;
const MAX_COLUMNS: usize = 32;
const MAX_COLUMN: usize = 64;
const MAX_MACROS: usize = 1000;
const MAX_STEPS: usize = 10_000;
/// A profile file is a few kilobytes.
const MAX_PROFILE: usize = 512 * 1024;

fn within(text: &str, max: usize, what: &str) -> R<()> {
    if text.chars().count() > max {
        return Err(format!("{what} is longer than {max} characters"));
    }
    Ok(())
}

impl Service {
    /// `sees_input` tells whether a client may see what is typed now; `log` takes the
    /// server's lines about its connections.
    pub fn new(backend: Arc<Backend>, sees_input: SeesInput, log: fn(&str)) -> Self {
        Self { backend, sees_input, log }
    }

    /// Key input goes only where it is seen.
    fn live(&self, peer: &Peer) -> R<()> {
        if (self.sees_input)(peer) { Ok(()) } else { Err(NOT_LIVE.into()) }
    }
}

impl Handler for Service {
    fn ping(&self, _: &Peer) -> R<String> {
        Ok("pong".into())
    }

    fn echo_high(&self, _: &Peer, text: String) -> R<String> {
        Ok(text)
    }

    fn status(&self, _: &Peer, id: Option<String>) -> R<Status> {
        Ok(self.backend.status(id))
    }

    fn devices(&self, _: &Peer) -> R<DevicesView> {
        Ok(self.backend.devices())
    }

    fn rename_device(&self, _: &Peer, id: String, name: String) -> R<DevicesView> {
        within(&name, MAX_NAME, "the name")?;
        self.backend.rename_device(&id, &name)
    }

    fn forget_device(&self, _: &Peer, id: String) -> R<DevicesView> {
        self.backend.forget_device(&id)
    }

    fn set_last_device(&self, _: &Peer, id: String) -> R<()> {
        within(&id, MAX_ID, "the keyboard id")?;
        if !self.backend.devices().devices.iter().any(|d| d.id == id) {
            return Err(format!("no keyboard {id}"));
        }
        self.backend.set_last_device(id)
    }

    fn read_all(&self, _: &Peer, id: String) -> R<Actuation> {
        self.backend.read_all(&id)
    }

    fn apply(&self, _: &Peer, id: String, edits: Edits) -> R<WriteResult> {
        self.backend.apply(&id, &edits)
    }

    fn save(
        &self,
        _: &Peer,
        id: String,
        changes: Vec<(u8, f32)>,
        bindings: Vec<(u8, Action)>,
        hypershift: HypershiftEdits,
    ) -> R<WriteResult> {
        self.backend.save(&id, &changes, &bindings, &hypershift)
    }

    fn macros(&self, _: &Peer, id: String) -> R<MacroState> {
        self.backend.macros(&id)
    }

    fn set_macro(
        &self,
        _: &Peer,
        id: String,
        macro_id: Option<u16>,
        name: String,
        events: Vec<macros::Event>,
    ) -> R<(u16, MacroState)> {
        within(&name, MAX_NAME, "the name")?;
        if events.len() > MAX_STEPS {
            return Err(format!("a macro has at most {MAX_STEPS} steps"));
        }
        if macro_id.is_none() && self.backend.macros(&id)?.macros.len() >= MAX_MACROS {
            return Err(format!("the library holds at most {MAX_MACROS} macros"));
        }
        self.backend.set_macro(&id, macro_id, name, events)
    }

    fn write_macro(&self, _: &Peer, id: String, macro_id: u16) -> R<MacroState> {
        self.backend.write_macro(&id, macro_id)
    }

    fn delete_macro(&self, _: &Peer, id: String, macro_id: u16) -> R<MacroState> {
        self.backend.delete_macro(&id, macro_id)
    }

    fn lighting_state(&self, _: &Peer, id: String) -> R<LightingState> {
        self.backend.lighting_state(&id)
    }

    fn lighting_preview(&self, _: &Peer, id: String, look: Look) -> R<()> {
        self.backend.lighting_preview(&id, &look)
    }

    fn lighting_apply(&self, _: &Peer, id: String, look: Look) -> R<()> {
        self.backend.lighting_apply(&id, look)
    }

    fn lighting_write(&self, _: &Peer, id: String, look: Look) -> R<()> {
        self.backend.lighting_write(&id, look)
    }

    fn set_lighting_delegated(&self, _: &Peer, id: String, on: bool) -> R<()> {
        self.backend.set_lighting_delegated(&id, on)
    }

    fn drop_previews(&self, _: &Peer) -> R<()> {
        self.backend.drop_previews()
    }

    fn set_driver_mode(&self, _: &Peer, id: String, on: bool) -> R<()> {
        self.backend.set_driver_mode(&id, on)
    }

    fn key_path(&self, _: &Peer) -> R<Option<KeyPath>> {
        Ok(api::key_path())
    }

    fn app_settings(&self, _: &Peer) -> R<AppSettings> {
        Ok(self.backend.app_settings())
    }

    fn set_confirm_write(&self, _: &Peer, on: bool) -> R<()> {
        self.backend.set_confirm_write(on)
    }

    fn autostart_offered(&self, _: &Peer) -> R<()> {
        self.backend.autostart_offered()
    }

    fn set_close_action(&self, _: &Peer, action: CloseAction) -> R<()> {
        self.backend.set_close_action(action)
    }

    fn set_check_updates(&self, _: &Peer, on: bool) -> R<()> {
        self.backend.set_check_updates(on)
    }

    fn set_watch_synapse(&self, _: &Peer, on: bool) -> R<()> {
        self.backend.set_watch_synapse(on)
    }

    fn set_wheel_volume(&self, _: &Peer, on: bool) -> R<()> {
        self.backend.set_wheel_volume(on)
    }

    fn set_unverified_writes(&self, _: &Peer, on: bool) -> R<()> {
        self.backend.set_unverified_writes(on)
    }

    fn set_language(&self, _: &Peer, language: String) -> R<()> {
        self.backend.set_language(language)
    }

    fn profiles(&self, _: &Peer, id: String) -> R<ProfilesView> {
        Ok(self.backend.profiles(&id))
    }

    fn load_profile(&self, _: &Peer, id: String, profile: u32) -> R<ProfilesView> {
        self.backend.load_profile(&id, profile)
    }

    fn create_profile(&self, _: &Peer, id: String) -> R<ProfilesView> {
        self.backend.create_profile(&id)
    }

    fn duplicate_profile(&self, _: &Peer, id: String, profile: u32) -> R<ProfilesView> {
        self.backend.duplicate_profile(&id, profile)
    }

    fn rename_profile(&self, _: &Peer, id: String, profile: u32, name: String) -> R<ProfilesView> {
        within(&name, MAX_NAME, "the name")?;
        self.backend.rename_profile(&id, profile, &name)
    }

    fn delete_profile(&self, _: &Peer, id: String, profile: u32) -> R<ProfilesView> {
        self.backend.delete_profile(&id, profile)
    }

    fn set_startup(&self, _: &Peer, id: String, profile: u32) -> R<ProfilesView> {
        self.backend.set_startup(&id, profile)
    }

    fn free_slot(&self, _: &Peer, id: String, profile: u32) -> R<ProfilesView> {
        self.backend.free_slot(&id, profile)
    }

    fn write_profile(&self, _: &Peer, id: String, profile: u32) -> R<ProfilesView> {
        self.backend.write_profile(&id, profile)
    }

    fn export_profile(&self, _: &Peer, id: String, profile: u32) -> R<String> {
        self.backend.export_profile(&id, profile)
    }

    fn import_profile(&self, _: &Peer, id: String, text: String) -> R<ImportView> {
        if text.len() > MAX_PROFILE {
            return Err("not a profile file: too large".into());
        }
        self.backend.import_profile(&id, &text)
    }

    fn gamepad_config(&self, _: &Peer, id: String) -> R<Config> {
        self.backend.gamepad_config(&id)
    }

    fn set_gamepad_config(&self, _: &Peer, id: String, profile: u32, config: Config) -> R<()> {
        self.backend.set_gamepad_config(&id, profile, config)
    }

    fn gamepad_input(&self, peer: &Peer, id: String) -> R<Input> {
        self.live(peer)?;
        self.backend.gamepad_input(&id)
    }

    fn gamepad_driver(&self, _: &Peer) -> R<DriverStatus> {
        api::gamepad_driver()
    }

    fn install_gamepad_driver(&self, _: &Peer, replace: bool) -> R<()> {
        api::install_gamepad_driver(replace)
    }

    fn set_gamepad_driver_boot(&self, _: &Peer, on: bool) -> R<()> {
        api::set_gamepad_driver_boot(on)
    }

    fn uninstall_gamepad_driver(&self, _: &Peer) -> R<()> {
        api::uninstall_gamepad_driver()
    }

    fn gamepad_driver_update(&self, _: &Peer) -> R<Option<String>> {
        api::gamepad_driver_update()
    }

    fn update_gamepad_driver(&self, _: &Peer) -> R<()> {
        self.backend.update_gamepad_driver()
    }

    fn set_dev_mode(&self, _: &Peer, on: bool) -> R<()> {
        self.backend.set_dev_mode(on)
    }

    fn set_dev_log_size(&self, _: &Peer, size: usize) -> R<()> {
        self.backend.set_dev_log_size(size)
    }

    fn set_dev_panel(&self, _: &Peer, panel: DevPanel) -> R<()> {
        self.backend.set_dev_panel(panel)
    }

    fn set_dev_window(&self, _: &Peer, geom: DevWindow) -> R<()> {
        self.backend.set_dev_window(geom)
    }

    fn add_dev_recent(&self, _: &Peer, line: String) -> R<()> {
        within(&line, MAX_RECENT, "the line")?;
        self.backend.add_dev_recent(line)
    }

    fn set_dev_traffic(&self, _: &Peer, view: DevTraffic) -> R<()> {
        if view.columns.len() > MAX_COLUMNS {
            return Err(format!("at most {MAX_COLUMNS} columns"));
        }
        for column in view.columns.iter().chain([&view.show]) {
            within(column, MAX_COLUMN, "a column")?;
        }
        self.backend.set_dev_traffic(view)
    }

    fn dev_log(&self, peer: &Peer, id: String) -> R<Vec<Entry>> {
        self.live(peer)?;
        self.backend.dev_log(&id)
    }

    fn dev_device(&self, _: &Peer, id: String) -> R<Option<DeviceInfo>> {
        self.backend.dev_device(&id)
    }

    fn dev_exchange(
        &self,
        _: &Peer,
        id: String,
        class: u8,
        cmd: u8,
        size: u8,
        args: Vec<u8>,
    ) -> R<Entry> {
        self.backend.dev_exchange(&id, class, cmd, size, &args)
    }

    fn dev_keys(&self, _: &Peer, id: String, keys: Vec<u8>) -> R<BTreeMap<u8, DevKey>> {
        self.backend.dev_keys(&id, keys)
    }

    fn dev_macro(&self, _: &Peer, id: String, macro_id: u16) -> R<Option<Vec<u8>>> {
        self.backend.dev_macro(&id, macro_id)
    }

    fn dev_diagnostics(&self, peer: &Peer, id: String, uncensored: bool) -> R<String> {
        self.backend.dev_diagnostics(&id, uncensored, (self.sees_input)(peer))
    }

    fn log(&self, line: &str) {
        (self.log)(line);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::DeviceData;
    use easyrazer_api::{Level, Request, Role, dispatch};

    const ID: &str = "1532:0266:TEST";

    fn service(sees: bool) -> Service {
        let (backend, _events) = Backend::new().unwrap();
        let data = DeviceData { pid: 0x0266, ..DeviceData::default() };
        backend.settings().devices.insert(ID.into(), data);
        Service::new(backend, Box::new(move |_| sees), |_| {})
    }

    fn peer() -> Peer {
        Peer { pid: 1, level: Level::High, sid: "S-1-5-21-1".into(), session: 1, role: Role::Window }
    }

    fn log_a_command(s: &Service) {
        let d = s.backend.device(ID).unwrap();
        crate::api::lock(&d).log().note("02:12", &[0xAB, 0xCD], None);
    }

    #[test]
    fn key_input_is_refused_off_the_console() {
        let s = service(false);
        assert_eq!(s.dev_log(&peer(), ID.into()).unwrap_err(), NOT_LIVE);
        assert_eq!(s.gamepad_input(&peer(), ID.into()).unwrap_err(), NOT_LIVE);
        let s = service(true);
        assert!(s.dev_log(&peer(), ID.into()).is_ok());
    }

    #[test]
    fn diagnostics_leave_the_log_out_off_the_console() {
        let hidden = service(false);
        log_a_command(&hidden);
        let report = hidden.dev_diagnostics(&peer(), ID.into(), true).unwrap();
        assert!(!report.contains("02:12"), "{report}");
        assert!(report.contains("hidden"));
        let shown = service(true);
        log_a_command(&shown);
        assert!(shown.dev_diagnostics(&peer(), ID.into(), true).unwrap().contains("02:12"));
    }

    #[test]
    fn stored_text_is_bounded() {
        let s = service(true);
        let long = "x".repeat(MAX_NAME + 1);
        assert!(s.rename_device(&peer(), ID.into(), long.clone()).is_err());
        assert!(s.rename_profile(&peer(), ID.into(), 1, long.clone()).is_err());
        assert!(s.set_macro(&peer(), ID.into(), None, long, Vec::new()).is_err());
        let steps = vec![razer_core::macros::Event::Delay { ms: 1 }; MAX_STEPS + 1];
        assert!(s.set_macro(&peer(), ID.into(), None, "m".into(), steps).is_err());
        assert!(s.add_dev_recent(&peer(), "y".repeat(MAX_RECENT + 1)).is_err());
        let wide = DevTraffic { columns: vec!["c".into(); MAX_COLUMNS + 1], ..DevTraffic::default() };
        assert!(s.set_dev_traffic(&peer(), wide).is_err());
        assert!(s.import_profile(&peer(), ID.into(), "z".repeat(MAX_PROFILE + 1)).unwrap_err().contains("too large"));
    }

    #[test]
    fn only_a_known_keyboard_can_be_picked() {
        let s = service(true);
        assert!(s.set_last_device(&peer(), "1532:0266:OTHER".into()).is_err());
        assert!(s.set_last_device(&peer(), ID.into()).is_ok());
    }

    #[test]
    fn dispatch_answers_with_the_reply_type() {
        let s = service(true);
        let value = dispatch(&s, &peer(), Request::devices {}).unwrap();
        let view: DevicesView = serde_json::from_value(value).unwrap();
        assert!(view.devices.iter().any(|d| d.id == ID));
        let value = dispatch(&s, &peer(), Request::app_settings {}).unwrap();
        assert!(serde_json::from_value::<AppSettings>(value).is_ok());
    }
}
