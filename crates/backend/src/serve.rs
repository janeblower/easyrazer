//! Every request served by the backend: by the service for its clients, or in the window's
//! own process when no service is installed.

use crate::{Backend, api};
use easyrazer_api::dto::{
    Actuation, AppSettings, DevKey, DeviceInfo, DevicesView, Edits, HypershiftEdits, ImportView,
    KeyPath, LegacySummary, LightingState, MacroState, Migrated, ProfilesView, Status, TrayInfo, WindowOpened, WriteResult,
};
use easyrazer_api::gamepad::{Config, DriverStatus, Input};
use easyrazer_api::settings::{DevPanel, DevTraffic, DevWindow};
use easyrazer_api::{Handler, Helper, NOT_LIVE, Peer};
use razer_core::binding::Action;
use razer_core::lighting::Look;
use razer_core::logged::Entry;
use razer_core::macros;
use std::collections::BTreeMap;
use std::sync::Arc;

type SeesInput = Box<dyn Fn(&Peer) -> bool + Send + Sync>;
/// What only the service can do for its Medium clients: processes in their sessions, and the
/// tray helper's messages.
pub struct Shell {
    pub open_window: Box<OpenWindow>,
    pub ensure_tray: Box<EnsureTray>,
    pub tray_quit: Box<EnsureTray>,
    pub helper: Box<OnHelper>,
    pub gone: Box<dyn Fn(&Peer) + Send + Sync>,
    pub install_update: Box<EnsureTray>,
}

type OpenWindow = dyn Fn(&Peer) -> Result<WindowOpened, String> + Send + Sync;
type OnHelper = dyn Fn(&Peer, Helper) + Send + Sync;
type EnsureTray = dyn Fn(&Peer) -> Result<(), String> + Send + Sync;

pub struct Service {
    backend: Arc<Backend>,
    sees_input: SeesInput,
    log: fn(&str),
    shell: Option<Shell>,
}

type R<T> = Result<T, String>;

/// Bounds on what a client may store, so one cannot bloat the settings or the log.
pub(crate) const MAX_ID: usize = 256;
pub(crate) const MAX_NAME: usize = 128;
const MAX_RECENT: usize = 1024;
const MAX_COLUMNS: usize = 32;
const MAX_COLUMN: usize = 64;
pub(crate) const MAX_MACROS: usize = 1000;
pub(crate) const MAX_STEPS: usize = 10_000;
/// A profile file is a few kilobytes.
const MAX_PROFILE: usize = 512 * 1024;
/// Old settings come in one request, which the pipe bounds at 1 MiB anyway.
const MAX_LEGACY: usize = 1 << 20;
/// `S-1-` and up to 15 numbers of at most 10 digits.
const MAX_SID: usize = 184;

/// The asking user's SID, as the server read it from the client's token. A window running
/// the engine itself has none: its user's settings live with its own autostart.
fn user(peer: &Peer) -> R<&str> {
    let sid = peer.sid.as_str();
    let well_formed = sid.len() <= MAX_SID
        && sid.strip_prefix("S-1-").is_some_and(|rest| rest.split('-').all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())));
    if !well_formed {
        return Err("no user to keep this for".into());
    }
    Ok(sid)
}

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
        Self { backend, sees_input, log, shell: None }
    }

    /// Lets clients ask for a window and the tray; only the service, which can start them in
    /// their session, gives this.
    pub fn with_shell(self, shell: Shell) -> Self {
        Self { shell: Some(shell), ..self }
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

    fn tray_info(&self, peer: &Peer) -> R<TrayInfo> {
        Ok(self.backend.tray_info(user(peer)?))
    }

    fn set_tray_autostart(&self, peer: &Peer, on: bool) -> R<()> {
        self.backend.set_tray_autostart(user(peer)?, on)
    }

    fn open_window(&self, peer: &Peer) -> R<WindowOpened> {
        match &self.shell {
            Some(shell) => (shell.open_window)(peer),
            None => Err("no service to open a window".into()),
        }
    }

    fn ensure_tray(&self, peer: &Peer) -> R<()> {
        match &self.shell {
            Some(shell) => (shell.ensure_tray)(peer),
            None => Err("no service to start the tray".into()),
        }
    }

    fn tray_quit(&self, peer: &Peer) -> R<()> {
        match &self.shell {
            Some(shell) => (shell.tray_quit)(peer),
            None => Err("no service to start the tray".into()),
        }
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

    fn legacy_pending(&self, peer: &Peer) -> R<bool> {
        Ok(self.backend.legacy_pending(user(peer)?))
    }

    fn migrate_legacy(&self, _: &Peer, text: String, macros: bool) -> R<Migrated> {
        if text.len() > MAX_LEGACY {
            return Err("the settings file is too large".into());
        }
        self.backend.migrate_legacy(&text, macros)
    }

    fn legacy_summary(&self, _: &Peer, text: String) -> R<LegacySummary> {
        if text.len() > MAX_LEGACY {
            return Err("the settings file is too large".into());
        }
        self.backend.legacy_summary(&text)
    }

    fn skip_legacy(&self, peer: &Peer) -> R<()> {
        self.backend.skip_legacy(user(peer)?)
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

    fn trust_profile(&self, _: &Peer, id: String, profile: u32, accept: bool) -> R<ProfilesView> {
        self.backend.trust_profile(&id, profile, accept)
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

    fn driver_status(&self, _: &Peer) -> R<DriverStatus> {
        api::driver_status()
    }

    fn install_drivers(&self, _: &Peer, replace_legacy: bool) -> R<()> {
        self.backend.install_drivers(replace_legacy)
    }

    fn uninstall_drivers(&self, _: &Peer) -> R<()> {
        self.backend.uninstall_drivers()
    }

    fn install_update(&self, peer: &Peer) -> R<()> {
        match &self.shell {
            Some(shell) => (shell.install_update)(peer),
            None => Err("no service to update".into()),
        }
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

    fn helper(&self, peer: &Peer, msg: Helper) {
        if let Some(shell) = &self.shell {
            (shell.helper)(peer, msg);
        }
    }

    fn gone(&self, peer: &Peer) {
        if let Some(shell) = &self.shell {
            (shell.gone)(peer);
        }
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
    fn only_a_well_formed_sid_has_settings_of_its_own() {
        let s = service(true);
        let as_user = |sid: &str| Peer { sid: sid.into(), ..peer() };
        for bad in ["", "S-1-", "S-1-5--1", "S-1-5-x", "s-1-5-21", "../S-1-5", &format!("S-1-{}", "1-".repeat(100))] {
            assert!(s.set_tray_autostart(&as_user(bad), false).is_err(), "{bad:?}");
            assert!(s.tray_info(&as_user(bad)).is_err(), "{bad:?}");
        }
        s.set_tray_autostart(&as_user("S-1-5-21-7-1001"), false).unwrap();
        assert!(!s.tray_info(&as_user("S-1-5-21-7-1001")).unwrap().tray_autostart);
        assert!(s.tray_info(&as_user("S-1-5-21-7-1002")).unwrap().tray_autostart, "another user's switch is untouched");
    }

    fn as_user(sid: &str) -> Peer {
        Peer { sid: sid.into(), ..peer() }
    }

    #[test]
    fn old_settings_are_taken_over_once_and_only_by_the_service() {
        let s = service(true);
        let old = r#"{"devices": {"1532:0266:TEST": {"pid": 614, "profiles": [{"id": 5, "name": "old"}]}}, "language": "ru"}"#;
        assert!(!s.legacy_pending(&peer()).unwrap(), "a window running the engine already has them");
        assert!(s.migrate_legacy(&peer(), old.into(), true).is_err());
        s.backend.pretend_service_dir(true);
        assert!(s.legacy_pending(&peer()).unwrap());
        assert!(s.migrate_legacy(&peer(), "[1]".into(), true).is_err());
        assert!(s.migrate_legacy(&peer(), "x".repeat(MAX_LEGACY + 1), true).unwrap_err().contains("too large"));
        let migrated = s.migrate_legacy(&peer(), old.into(), true).unwrap();
        assert_eq!((migrated.keyboards, migrated.profiles), (1, 1));
        assert!(!s.legacy_pending(&peer()).unwrap());
        assert!(!s.legacy_pending(&as_user("S-1-5-21-2")).unwrap(), "nobody is offered them again");
        assert_eq!(s.backend.settings().devices[ID].profiles[0].name, "old");
        assert_eq!(s.backend.lang(), "ru");
        assert!(s.migrate_legacy(&peer(), old.into(), true).is_err(), "never twice");
    }

    #[test]
    fn a_planted_file_brings_nothing_a_client_could_not_set() {
        let s = service(true);
        s.backend.pretend_service_dir(true);
        let long = "n".repeat(MAX_NAME + 1);
        let old = format!(
            r#"{{"devices": {{"1532:0266:TEST": {{"pid": 614, "name": "{long}", "profiles": [{{"id": 1, "name": "{long}"}}, {{"id": 2, "name": "fine"}}],
                "macros": {{"9": {{"name": "m", "events": [{steps}], "written": true}}}}}}}},
              "unverified_writes": true, "dev_mode": true, "dev_log_size": 99999999, "watch_synapse": false,
              "dev_recent": ["{long}"], "last_device": "{long}", "users": {{"S-1-5-21-1": {{"tray_autostart": false}}}}, "language": "zz"}}"#,
            steps = vec![r#"{"type":"delay","ms":1}"#; MAX_STEPS + 1].join(",")
        );
        s.migrate_legacy(&peer(), old, true).unwrap();
        let set = s.backend.settings().clone();
        assert_eq!((set.unverified_writes, set.dev_mode, set.dev_log_size, set.watch_synapse), (false, false, crate::settings::DEV_LOG_SIZE, true));
        assert!(set.dev_recent.is_empty() && set.last_device.is_none() && set.users.is_empty() && set.language.is_none());
        let d = &set.devices[ID];
        assert_eq!(d.name, None);
        assert_eq!(d.profiles.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["fine"]);
        assert!(d.macros.is_empty());
    }

    #[test]
    fn declining_is_each_users_own_until_someone_brings_theirs() {
        let s = service(true);
        s.backend.pretend_service_dir(true);
        s.skip_legacy(&peer()).unwrap();
        assert!(!s.legacy_pending(&peer()).unwrap());
        assert!(s.legacy_pending(&as_user("S-1-5-21-2")).unwrap(), "another user still has theirs to bring");
        assert!(!s.backend.settings().legacy_asked);
        assert!(s.skip_legacy(&as_user("")).is_err());
    }

    #[test]
    fn tray_switches_are_saved_only_on_a_change_and_for_a_bounded_number_of_users() {
        let s = service(true);
        for n in 0..64 {
            s.set_tray_autostart(&as_user(&format!("S-1-5-21-{n}")), false).unwrap();
        }
        assert!(s.set_tray_autostart(&as_user("S-1-5-21-999"), false).unwrap_err().contains("64"));
        assert!(s.set_tray_autostart(&as_user("S-1-5-21-999"), true).is_ok(), "the default needs nothing kept");
        assert!(s.set_tray_autostart(&as_user("S-1-5-21-3"), true).is_ok(), "a known user still changes theirs");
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
