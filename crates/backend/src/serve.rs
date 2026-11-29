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
        self.backend.rename_device(&id, &name)
    }

    fn forget_device(&self, _: &Peer, id: String) -> R<DevicesView> {
        self.backend.forget_device(&id)
    }

    fn set_last_device(&self, _: &Peer, id: String) -> R<()> {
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
        self.backend.add_dev_recent(line)
    }

    fn set_dev_traffic(&self, _: &Peer, view: DevTraffic) -> R<()> {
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

    fn dev_diagnostics(&self, _: &Peer, id: String, uncensored: bool) -> R<String> {
        self.backend.dev_diagnostics(&id, uncensored)
    }

    fn log(&self, line: &str) {
        (self.log)(line);
    }
}
