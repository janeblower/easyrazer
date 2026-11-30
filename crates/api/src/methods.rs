//! Every request the service takes, with the lowest client level allowed to make it.

use crate::dto::{
    Actuation, AppSettings, DevKey, DeviceInfo, DevicesView, Edits, HypershiftEdits, ImportView,
    KeyPath, LegacySummary, LightingState, MacroState, Migrated, ProfilesView, Status, TrayInfo,
    WindowOpened, WriteResult,
};
use crate::gamepad::{Config, DriverStatus, Input};
use crate::settings::{DevPanel, DevTraffic, DevWindow};
use razer_core::binding::Action;
use razer_core::lighting::Look;
use razer_core::logged::Entry;
use razer_core::macros;
use std::collections::BTreeMap;

api! {
    /// Answers "pong": the service is there and talks to this client.
    medium fn ping() -> String;
    /// Returns `text`; for checking that only High clients get through.
    high fn echo_high(text: String) -> String;
    /// What the tray menu shows to the user who asks.
    medium fn tray_info() -> TrayInfo;
    /// Whether the service brings up the tray when this user logs on. Only the asking user's
    /// own switch, known by the SID of its token: harmless, since anyone of that user can end
    /// the tray anyway.
    medium fn set_tray_autostart(on: bool) -> ();
    /// Opens the window in the asking client's own session, or brings forward the one open
    /// there. The service picks the program and its arguments.
    medium fn open_window() -> WindowOpened;
    /// Starts the tray helper in the asking client's own session unless one runs there.
    medium fn ensure_tray() -> ();
    /// The tray helper ends because its user picked Quit, so the service does not start it again
    /// until it is asked to. Only the helper the service started is heard.
    medium fn tray_quit() -> ();

    /// The keyboard `id`, or the idle status of none.
    high fn status(id: Option<String>) -> Status;
    high fn devices() -> DevicesView;
    high fn rename_device(id: String, name: String) -> DevicesView;
    high fn forget_device(id: String) -> DevicesView;
    /// Remembers the keyboard picked in the window.
    high fn set_last_device(id: String) -> ();

    /// Reads every slot once per connect; progress comes as `Event::ReadProgress`.
    high fn read_all(id: String) -> Actuation;
    /// Sends edits to the keyboard without saving them to a slot.
    high fn apply(id: String, edits: Edits) -> WriteResult;
    high fn save(
        id: String,
        changes: Vec<(u8, f32)>,
        bindings: Vec<(u8, Action)>,
        hypershift: HypershiftEdits,
    ) -> WriteResult;

    high fn macros(id: String) -> MacroState;
    /// The macro's id, new for a new macro, and the library after the change.
    high fn set_macro(
        id: String,
        macro_id: Option<u16>,
        name: String,
        events: Vec<macros::Event>,
    ) -> (u16, MacroState);
    high fn write_macro(id: String, macro_id: u16) -> MacroState;
    high fn delete_macro(id: String, macro_id: u16) -> MacroState;

    high fn lighting_state(id: String) -> LightingState;
    high fn lighting_preview(id: String, look: Look) -> ();
    high fn lighting_apply(id: String, look: Look) -> ();
    high fn lighting_write(id: String, look: Look) -> ();
    /// Hands the keyboard's lamps to Windows or takes them back.
    high fn set_lighting_delegated(id: String, on: bool) -> ();
    /// Restores the saved lighting on every keyboard once nobody sees the preview.
    high fn drop_previews() -> ();

    high fn set_driver_mode(id: String, on: bool) -> ();
    /// How keys go out while driver mode runs; none while it does not.
    high fn key_path() -> Option<KeyPath>;

    high fn app_settings() -> AppSettings;
    high fn set_confirm_write(on: bool) -> ();
    high fn set_check_updates(on: bool) -> ();
    /// Installs the latest release: the service itself looks it up on GitHub, takes the
    /// installer of its own architecture, checks it against the release's `SHA256SUMS` and
    /// runs it. Returns once the update has begun; progress comes as `Event::Update`.
    high fn install_update() -> ();
    high fn set_watch_synapse(on: bool) -> ();
    high fn set_wheel_volume(on: bool) -> ();
    high fn set_unverified_writes(on: bool) -> ();
    high fn set_language(language: String) -> ();
    /// Nobody has yet been asked to bring the settings of the app before the service over.
    high fn legacy_pending() -> bool;
    /// Takes over the settings in `text`, read by the window from the user's own
    /// `%APPDATA%\EasyRazer\settings.json`; refused once anyone answered.
    /// Macros, and the keys that play them, come over only with `macros`.
    high fn migrate_legacy(text: String, #[serde(default)] macros: bool) -> Migrated;
    /// What `migrate_legacy` would bring over from `text`, macros included.
    high fn legacy_summary(text: String) -> LegacySummary;
    /// The settings of the app before the service are not wanted, or there are none.
    high fn skip_legacy() -> ();

    high fn profiles(id: String) -> ProfilesView;
    high fn load_profile(id: String, profile: u32) -> ProfilesView;
    high fn create_profile(id: String) -> ProfilesView;
    high fn duplicate_profile(id: String, profile: u32) -> ProfilesView;
    high fn rename_profile(id: String, profile: u32, name: String) -> ProfilesView;
    high fn delete_profile(id: String, profile: u32) -> ProfilesView;
    high fn set_startup(id: String, profile: u32) -> ProfilesView;
    high fn free_slot(id: String, profile: u32) -> ProfilesView;
    high fn write_profile(id: String, profile: u32) -> ProfilesView;
    /// A profile read from the keyboard: `accept` runs its remaps and macros as read, otherwise
    /// they give way to the keys themselves, in the settings and its slot.
    high fn trust_profile(id: String, profile: u32, accept: bool) -> ProfilesView;
    /// The profile as the text of a profile file; the window writes the file.
    high fn export_profile(id: String, profile: u32) -> String;
    /// Adds the profile in `text`, read by the window from a profile file.
    high fn import_profile(id: String, text: String) -> ImportView;

    high fn gamepad_config(id: String) -> Config;
    high fn set_gamepad_config(id: String, profile: u32, config: Config) -> ();
    /// Key depth the pad sees; only for a window on the console's desktop.
    high fn gamepad_input(id: String) -> Input;
    /// The hidshim drivers of the pad and the keyboard.
    high fn driver_status() -> DriverStatus;
    /// Installs the drivers built into the service, or brings them up to date;
    /// `replace_legacy` removes HIDMaestro first.
    high fn install_drivers(replace_legacy: bool) -> ();
    high fn uninstall_drivers() -> ();

    high fn set_dev_mode(on: bool) -> ();
    high fn set_dev_log_size(size: usize) -> ();
    high fn set_dev_panel(panel: DevPanel) -> ();
    high fn set_dev_window(geom: DevWindow) -> ();
    high fn add_dev_recent(line: String) -> ();
    high fn set_dev_traffic(view: DevTraffic) -> ();
    /// The traffic log; only for a window on the console's desktop.
    high fn dev_log(id: String) -> Vec<Entry>;
    high fn dev_device(id: String) -> Option<DeviceInfo>;
    high fn dev_exchange(id: String, class: u8, cmd: u8, size: u8, args: Vec<u8>) -> Entry;
    high fn dev_keys(id: String, keys: Vec<u8>) -> BTreeMap<u8, DevKey>;
    high fn dev_macro(id: String, macro_id: u16) -> Option<Vec<u8>>;
    high fn dev_diagnostics(id: String, uncensored: bool) -> String;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{Dock, Rapid, SnapTap};
    use crate::{ClientMsg, Level};
    use razer_core::binding::{MacroMode, Mouse};
    use razer_core::lighting::Effect;
    use std::collections::BTreeSet;

    fn id() -> String {
        "1532:0266:SERIAL\"1".into()
    }

    fn look() -> Look {
        Look {
            effect: Effect {
                name: "custom".into(),
                rgb1: Some([1, 2, 3]),
                colors: Some([(31, [9, 8, 7])].into()),
                ..Effect::default()
            },
            brightness: 200,
        }
    }

    fn hypershift() -> HypershiftEdits {
        HypershiftEdits {
            values: vec![(18, 2.0)],
            bindings: vec![(
                18,
                Action::Macro {
                    id: 0x8001,
                    mode: MacroMode::Times,
                    count: 3,
                },
            )],
        }
    }

    fn edits() -> Edits {
        let rapid = Rapid {
            enabled: true,
            press: 0.2,
            release: 0.3,
            continuous: true,
        };
        Edits {
            changes: vec![(31, 1.5), (33, 3.25)],
            rapid: [(31, rapid)].into(),
            snap: Some(SnapTap::default()),
            continuous: Some(false),
            bindings: vec![(31, Action::Key { key: 33, mods: 2 })],
            hypershift: hypershift(),
        }
    }

    /// One request per method, with arguments that are not all defaults.
    fn samples() -> Vec<Request> {
        use Request::*;
        let events = vec![
            razer_core::macros::Event::Key {
                key: 31,
                down: true,
            },
            razer_core::macros::Event::Mouse {
                button: Mouse::WheelUp,
                down: true,
            },
            razer_core::macros::Event::Delay { ms: 20 },
        ];
        let config = Config {
            enabled: true,
            max_depth: [("lt".into(), 50)].into(),
            ..Config::default()
        };
        let panel = DevPanel {
            open: false,
            dock: Dock::Bottom,
            size: 300,
        };
        let geom = DevWindow {
            x: 1.5,
            y: 2.0,
            w: 640.0,
            h: 480.0,
        };
        let view = DevTraffic {
            columns: vec!["cmd".into()],
            show: "all".into(),
            background: true,
        };
        vec![
            ping {},
            echo_high {
                text: "x\"y".into(),
            },
            tray_info {},
            set_tray_autostart { on: false },
            open_window {},
            ensure_tray {},
            tray_quit {},
            status { id: Some(id()) },
            status { id: None },
            devices {},
            rename_device {
                id: id(),
                name: "Мой".into(),
            },
            forget_device { id: id() },
            set_last_device { id: id() },
            read_all { id: id() },
            apply {
                id: id(),
                edits: edits(),
            },
            save {
                id: id(),
                changes: vec![(31, 1.2)],
                bindings: vec![(31, Action::Disabled)],
                hypershift: hypershift(),
            },
            macros { id: id() },
            set_macro {
                id: id(),
                macro_id: Some(0x8000),
                name: "ab".into(),
                events,
            },
            write_macro {
                id: id(),
                macro_id: 1,
            },
            delete_macro {
                id: id(),
                macro_id: 2,
            },
            lighting_state { id: id() },
            lighting_preview {
                id: id(),
                look: look(),
            },
            lighting_apply {
                id: id(),
                look: look(),
            },
            lighting_write {
                id: id(),
                look: look(),
            },
            set_lighting_delegated { id: id(), on: true },
            drop_previews {},
            set_driver_mode { id: id(), on: true },
            key_path {},
            app_settings {},
            set_confirm_write { on: false },
            set_check_updates { on: true },
            install_update {},
            set_watch_synapse { on: true },
            set_wheel_volume { on: false },
            set_unverified_writes { on: true },
            set_language {
                language: "ru".into(),
            },
            legacy_pending {},
            migrate_legacy {
                text: "{\"devices\":{}}".into(),
                macros: true,
            },
            legacy_summary {
                text: "{\"devices\":{}}".into(),
            },
            skip_legacy {},
            profiles { id: id() },
            load_profile {
                id: id(),
                profile: 3,
            },
            create_profile { id: id() },
            duplicate_profile {
                id: id(),
                profile: 4,
            },
            rename_profile {
                id: id(),
                profile: 5,
                name: "new".into(),
            },
            delete_profile {
                id: id(),
                profile: 6,
            },
            set_startup {
                id: id(),
                profile: 7,
            },
            free_slot {
                id: id(),
                profile: 8,
            },
            write_profile {
                id: id(),
                profile: 9,
            },
            trust_profile {
                id: id(),
                profile: 9,
                accept: true,
            },
            export_profile {
                id: id(),
                profile: 10,
            },
            import_profile {
                id: id(),
                text: "{\"format\":1}".into(),
            },
            gamepad_config { id: id() },
            set_gamepad_config {
                id: id(),
                profile: 1,
                config,
            },
            gamepad_input { id: id() },
            driver_status {},
            install_drivers {
                replace_legacy: true,
            },
            uninstall_drivers {},
            set_dev_mode { on: true },
            set_dev_log_size { size: 20_000 },
            set_dev_panel { panel },
            set_dev_window { geom },
            add_dev_recent {
                line: "02:12 00".into(),
            },
            set_dev_traffic { view },
            dev_log { id: id() },
            dev_device { id: id() },
            dev_exchange {
                id: id(),
                class: 2,
                cmd: 0x12,
                size: 3,
                args: vec![1, 2, 255],
            },
            dev_keys {
                id: id(),
                keys: vec![31, 33],
            },
            dev_macro {
                id: id(),
                macro_id: 1,
            },
            dev_diagnostics {
                id: id(),
                uncensored: false,
            },
        ]
    }

    #[test]
    fn every_method_has_a_sample() {
        let sampled: BTreeSet<_> = samples().iter().map(Request::name).collect();
        let all: BTreeSet<_> = Request::METHODS.iter().map(|(name, _)| *name).collect();
        assert_eq!(sampled, all);
    }

    #[test]
    fn every_request_round_trips_through_json() {
        for req in samples() {
            let msg = ClientMsg::Call {
                id: 9,
                req: req.clone(),
            };
            let json = serde_json::to_vec(&msg).unwrap();
            assert_eq!(serde_json::from_slice::<ClientMsg>(&json).unwrap(), msg);
        }
    }

    /// Anything that changes the configuration or shows what was typed needs High; only these
    /// may be asked by a Medium client.
    #[test]
    fn only_harmless_methods_are_open_to_medium() {
        let medium: Vec<_> = Request::METHODS
            .iter()
            .filter(|(_, level)| *level == Level::Medium)
            .map(|(name, _)| *name)
            .collect();
        assert_eq!(
            medium,
            [
                "ping",
                "tray_info",
                "set_tray_autostart",
                "open_window",
                "ensure_tray",
                "tray_quit"
            ]
        );
        for req in samples() {
            let listed = Request::METHODS.iter().find(|(n, _)| *n == req.name());
            assert_eq!(listed.map(|(_, level)| *level), Some(req.level()));
        }
    }
}
