//! The main window: what the backend last told about the keyboard, the edits on top of it,
//! and the screens that show both.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use easyrazer_api::dto::{AppSettings, DevicesView, MacroState, ProfilesView, Status};
use easyrazer_api::settings::CloseAction;
use easyrazer_api::layout::{self, KeyView};
use easyrazer_api::{Api, Event, Level, Notice, i18n};
use easyrazer_backend::autostart;
use egui::ViewportCommand;

use crate::dialogs::Dialog;
use crate::gamepad::GamepadState;
use crate::instance::ACTIVATE_REQUESTED;
use crate::jobs::{Done, Jobs};
use crate::keys::model::KeyEdits;
use crate::service::{Events, Service};
use crate::tray::{self, Tray};
use crate::{shell, theme};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    Keys,
    Lighting,
    Settings,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
    Actuation,
    Bindings,
    Macros,
    Gamepad,
}

/// Where an edit lives, to open it from the status bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    Actuation,
    Bindings,
    Gamepad,
    Macros,
    Lighting,
}

/// How long an error not tied to a tab stays on screen.
const ERROR_SHOWN: Duration = Duration::from_secs(10);
/// Hidden this long, the window gives its memory back: by then the last frame is drawn,
/// and a start in the tray has read the keyboard.
const TRIM_AFTER: Duration = Duration::from_secs(5);
const TRIM_AFTER_START: Duration = Duration::from_secs(20);

pub struct App {
    pub jobs: Jobs,
    done: Receiver<Done>,
    events: Receiver<Notice>,
    /// Only where no service runs: with one, the tray is its helper's and closing ends the window.
    pub tray: Option<Tray>,
    /// The user's tray helper starts with Windows; known only with a service.
    pub tray_autostart: bool,
    /// Read by the event pump: key depth is dropped while nobody sees it.
    visible: Arc<AtomicBool>,
    /// The streams asked from the service: key depth while the window is seen, and the HID log
    /// in developer mode.
    subscribed: Option<(bool, bool)>,
    /// Set while the result of a call from an earlier connection is handled.
    pub stale_job: bool,
    /// Settings asked for and not answered yet, so they are asked once.
    pub settings_asked: bool,
    pub lang: String,
    pub tab: Tab,
    pub section: Section,
    /// The keyboard the window shows; every keyboard call is about one keyboard.
    pub keyboard: Option<String>,
    pub devices: Option<DevicesView>,
    pub status: Option<Status>,
    pub layout: Vec<KeyView>,
    /// Kept when the keyboard is unplugged, so the map does not jump to another board.
    pub layout_model: Option<String>,
    pub profiles: Option<ProfilesView>,
    pub macro_state: Option<MacroState>,
    pub busy: bool,
    /// The backend sends a status only when something changed, so one dropped while busy would be lost.
    pub missed: bool,
    /// Reads done, reads in all.
    pub progress: Option<(usize, usize)>,
    pub message: String,
    app_error: Option<(String, Instant)>,
    /// Profile the baseline was read from, and the connection and profile of that read.
    pub loaded_profile: Option<u32>,
    pub loaded_key: Option<(bool, Option<u32>)>,
    pub keys: KeyEdits,
    /// Live depth of the shown keyboard's keys, 0..255.
    pub depth: [u8; 256],
    pub gamepad: GamepadState,
    pub dialogs: Vec<Dialog>,
    pub shell: shell::State,
    pub map: crate::keys::map::MapState,
    pub keys_view: crate::keys::View,
    pub macros: crate::keys::macros::Editor,
    pub lighting: crate::lighting::Lighting,
    pub settings_view: Option<AppSettings>,
    pub settings_message: String,
    pub dev: crate::dev::Dev,
    pub updates: crate::updates::Updates,
    pub key_path: crate::settings::KeyPathPoll,
    /// The key last moved in driver mode: its depth and travel 0..255, whether it is down, and the key.
    pub lead: (u8, u8, bool, u8),
    /// When a hidden window gives its memory back.
    trim_at: Option<Instant>,
    quitting: bool,
}

impl App {
    pub fn new(service: Arc<Service>, events: Events, tray: Option<Tray>, ctx: &egui::Context, shown: bool) -> Self {
        crate::icons::install(ctx);
        let visible = Arc::new(AtomicBool::new(shown));
        let events = pump(events, ctx.clone(), visible.clone());
        let lang = service_lang(&service);
        let (jobs, done) = Jobs::new(service, ctx.clone());
        let mut app = Self {
            lang,
            subscribed: None,
            stale_job: false,
            settings_asked: false,
            jobs,
            done,
            events,
            tray,
            tray_autostart: false,
            visible,
            tab: Tab::Keys,
            section: Section::Actuation,
            keyboard: None,
            devices: None,
            status: None,
            // Before anything that takes the device lock: a connect can hold it for the whole read.
            layout: layout::layout(None),
            layout_model: None,
            profiles: None,
            macro_state: None,
            busy: false,
            missed: false,
            progress: None,
            message: String::new(),
            app_error: None,
            loaded_profile: None,
            loaded_key: None,
            keys: KeyEdits::default(),
            depth: [0; 256],
            gamepad: GamepadState::default(),
            dialogs: Vec::new(),
            shell: shell::State::default(),
            map: Default::default(),
            keys_view: Default::default(),
            macros: Default::default(),
            lighting: Default::default(),
            settings_view: None,
            settings_message: String::new(),
            dev: Default::default(),
            updates: Default::default(),
            key_path: Default::default(),
            lead: (0, 0, false, 0),
            trim_at: (!shown).then(|| Instant::now() + TRIM_AFTER_START),
            quitting: false,
        };
        app.start();
        #[cfg(debug_assertions)]
        app.open_view(&std::env::var("EASYRAZER_VIEW").unwrap_or_default());
        app
    }

    /// Debug builds open on the tab and section named like `keys/macros`, for screenshots.
    #[cfg(debug_assertions)]
    fn open_view(&mut self, view: &str) {
        let (tab, section) = view.split_once('/').unwrap_or((view, ""));
        self.tab = match tab {
            "lighting" => Tab::Lighting,
            "settings" => Tab::Settings,
            _ => Tab::Keys,
        };
        self.section = match section {
            "bindings" => Section::Bindings,
            "macros" => Section::Macros,
            "gamepad" => Section::Gamepad,
            _ => Section::Actuation,
        };
    }

    fn start(&mut self) {
        let b = self.jobs.shared();
        if b.level() == Some(Level::Medium) {
            self.show_error(self.t("service.medium"));
        }
        let settings = match b.app_settings() {
            Ok(settings) => settings,
            Err(e) => return self.show_error(e),
        };
        if self.tray.is_some() && !settings.autostart_offered && !self.dialogs.iter().any(|d| matches!(d, Dialog::Autostart)) {
            self.dialogs.push(Dialog::Autostart);
        }
        // The tray and backend messages follow the stored language.
        if settings.language.is_none() {
            let _ = b.set_language(i18n::system_language(&easyrazer_backend::sys::user_locale()).to_string());
        }
        self.lang = service_lang(&b);
        self.retitle();
        if self.jobs.service().remote()
            && let Ok(info) = b.tray_info()
        {
            self.tray_autostart = info.tray_autostart;
        }
        self.subscribed = None;
        crate::settings::reload(self);
        self.load_devices();
        self.load_macros();
        crate::legacy::check(self);
    }

    /// Reads everything from the service again, as after reconnecting.
    pub fn restart(&mut self) {
        self.start();
    }

    /// Key depth while the window is seen, the HID log too in developer mode.
    pub fn sync_subscription(&mut self, dev_mode: bool) {
        let visible = self.is_visible();
        let want = (visible, visible && dev_mode);
        if self.subscribed != Some(want) {
            self.subscribed = Some(want);
            self.jobs.service().subscribe(want.0, want.1);
        }
    }

    fn dev_mode(&self) -> bool {
        self.settings_view.as_ref().is_some_and(|s| s.dev_mode)
    }

    fn on_notice(&mut self, n: Notice) {
        match n {
            Notice::Event(e) => self.on_event(e),
            Notice::Disconnected => {
                self.jobs.next_generation();
                self.show_error(self.t("service.lost"));
            }
            Notice::Reconnected { .. } => {
                self.jobs.next_generation();
                self.app_error = None;
                self.start();
            }
            Notice::Incompatible { version, .. } => self.show_error(self.tf("service.incompatible", &[("version", &version)])),
            Notice::Tray(_) => {}
        }
    }

    pub fn t(&self, key: &str) -> String {
        i18n::t(&self.lang, key)
    }

    pub fn tf(&self, key: &str, args: &[(&str, &str)]) -> String {
        i18n::tf(&self.lang, key, args)
    }

    pub fn ours(&self, id: Option<&str>) -> bool {
        id == self.keyboard.as_deref()
    }

    /// Errors not tied to a tab; shown over whatever tab is open.
    pub fn show_error(&mut self, e: impl Into<String>) {
        // A call made before the service came back failed for a reason that is gone.
        if self.stale_job {
            return;
        }
        self.app_error = Some((e.into(), Instant::now()));
    }

    pub fn app_error(&self) -> &str {
        self.app_error.as_ref().map_or("", |(e, _)| e.as_str())
    }

    pub fn online(&self) -> bool {
        self.status.as_ref().is_some_and(|s| s.device)
    }

    pub fn writable(&self) -> bool {
        self.online() && !self.status.as_ref().is_some_and(|s| s.synapse) && !self.busy
    }

    /// An offline keyboard still has its profiles, which live in the app.
    pub fn editable(&self) -> bool {
        self.status.as_ref().is_some_and(|s| !s.synapse) && !self.busy
    }

    pub fn driver(&self) -> bool {
        self.status.as_ref().is_some_and(|s| s.driver_mode)
    }

    pub fn fw_rapid(&self) -> bool {
        self.status.as_ref().and_then(|s| s.analog.as_ref()).is_some_and(|a| a.firmware_rapid)
    }

    /// Rapid Trigger and Snap Tap work now: on the host in driver mode, or in the keyboard's firmware.
    pub fn rapid_here(&self) -> bool {
        self.driver() || self.fw_rapid()
    }

    /// The firmware runs Rapid Trigger, so continuous is one switch for the profile, not per key.
    pub fn fw_hw(&self) -> bool {
        self.fw_rapid() && !self.driver()
    }

    pub fn is_visible(&self) -> bool {
        self.visible.load(Ordering::Relaxed)
    }

    fn on_event(&mut self, e: Event) {
        match e {
            Event::Status(s) => self.on_status(s),
            Event::Devices => self.load_devices(),
            Event::KeyDepth { id, key, depth, travel, down } if self.ours(Some(&id)) => {
                self.depth[key as usize] = depth;
                self.lead = (depth, travel, down, key);
            }
            Event::ReadProgress { id, done, total, key } => {
                // The first keyboard attaches, and reads, before its `devices` event arrives.
                if self.keyboard.is_none() {
                    self.load_devices();
                }
                if self.ours(Some(&id)) {
                    self.progress = Some((done, total));
                    if let Some((k, mm)) = key {
                        self.keys.baseline.insert(k, mm);
                    }
                }
            }
            Event::SnapTap { id, on } if self.ours(Some(&id)) => {
                self.keys.snap_base.enabled = on;
                if let Some(mut s) = self.keys.snap_edit.clone() {
                    s.enabled = on;
                    self.keys.set_snap(s);
                }
            }
            Event::GamepadEnabled { id, profile, enabled } if self.ours(Some(&id)) && self.loaded_profile == Some(profile) => {
                self.gamepad.base.enabled = enabled;
                if let Some(mut c) = self.gamepad.edit.clone() {
                    c.enabled = enabled;
                    self.gamepad.set(c);
                }
            }
            Event::HidLog { id, entry } => crate::dev::on_log(self, id, entry),
            Event::SettingsChanged => {
                if let Some(tray) = &self.tray {
                    tray.sync_autostart();
                }
                crate::settings::reload(self);
                crate::dev::on_settings(self);
            }
            Event::LanguageChanged => {
                self.lang = service_lang(self.jobs.service());
                self.retitle();
            }
            Event::Error(message) => self.show_error(message),
            // The service woke this window for a second start of the launcher.
            Event::Activate => ACTIVATE_REQUESTED.store(true, Ordering::Relaxed),
            _ => {}
        }
    }

    pub fn show(&mut self, ctx: &egui::Context) {
        self.visible.store(true, Ordering::Relaxed);
        self.trim_at = None;
        ctx.send_viewport_cmd(ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(ViewportCommand::Focus);
        self.sync_subscription(self.dev_mode());
    }

    /// To the tray: the edits go, as they would with the window, and so does any lighting preview.
    pub fn hide(&mut self, ctx: &egui::Context) {
        self.visible.store(false, Ordering::Relaxed);
        self.sync_subscription(self.dev_mode());
        self.depth = [0; 256];
        self.trim_at = Some(Instant::now() + TRIM_AFTER);
        crate::changes::revert_all(self);
        ctx.send_viewport_cmd(ViewportCommand::Visible(false));
        if let Err(e) = self.jobs.service().drop_previews() {
            self.show_error(e);
        }
    }

    fn retitle(&self) {
        if let Some(tray) = &self.tray {
            tray.retitle(&self.lang);
        }
    }

    /// Starts the app with Windows or stops it. Where the window has the tray, the registry is the
    /// user's, so the window writes it; with the service, the service brings up the user's tray.
    pub fn set_autostart(&mut self, on: bool) -> Result<(), String> {
        if self.tray.is_none() {
            let r = self.jobs.service().set_tray_autostart(on);
            self.tray_autostart = self.jobs.service().tray_info().map_or(!on, |info| info.tray_autostart);
            return r;
        }
        let r = autostart::set(on).map_err(|e| self.tf("backend.autostart", &[("error", &e)]));
        // The tray shows the registry's answer, whatever came of the write.
        if let Some(tray) = &self.tray {
            tray.sync_autostart();
        }
        r
    }

    /// Whether the switch for starting with Windows is on.
    pub fn autostart_on(&self) -> bool {
        if self.tray.is_some() { autostart::enabled() } else { self.tray_autostart }
    }

    pub fn quit(&mut self, ctx: &egui::Context) {
        self.quitting = true;
        ctx.send_viewport_cmd(ViewportCommand::Close);
    }

    fn on_tray(&mut self, ctx: &egui::Context, a: tray::Action) {
        match a {
            tray::Action::Show => self.show(ctx),
            tray::Action::Autostart => {
                let on = self.tray.as_ref().is_some_and(Tray::autostart_checked);
                if let Err(e) = self.set_autostart(on) {
                    self.show_error(e);
                }
            }
            tray::Action::Quit => self.quit(ctx),
        }
    }

    fn trim(&mut self, ctx: &egui::Context) {
        let Some(at) = self.trim_at else { return };
        let left = at.saturating_duration_since(Instant::now());
        if !left.is_zero() {
            ctx.request_repaint_after(left);
            return;
        }
        self.trim_at = None;
        // Driver mode types from this process when no service does: its pages stay where a key
        // press finds them.
        if !self.is_visible() && (self.jobs.service().remote() || !self.driver()) {
            easyrazer_backend::sys::trim_working_set();
        }
    }

    fn on_close(&mut self, ctx: &egui::Context) {
        if self.quitting || !ctx.input(|i| i.viewport().close_requested()) {
            return;
        }
        let action = self.settings_view.as_ref().map(|s| s.close_action).unwrap_or_default();
        // The service's tray helper stays in the tray; the window only ever ends.
        if self.tray.is_none() {
            self.quitting = true;
            return;
        }
        match action {
            CloseAction::Exit => self.quitting = true,
            CloseAction::Ask => {
                ctx.send_viewport_cmd(ViewportCommand::CancelClose);
                self.dialogs.push(Dialog::Close { remember: false });
            }
            CloseAction::Tray => {
                ctx.send_viewport_cmd(ViewportCommand::CancelClose);
                if crate::changes::has_unapplied(self) {
                    self.dialogs.push(Dialog::Hiding);
                } else {
                    self.hide(ctx);
                }
            }
        }
    }
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let picked: Vec<_> = self.tray.as_ref().map(|t| t.actions.try_iter().collect()).unwrap_or_default();
        for a in picked {
            self.on_tray(ctx, a);
        }
        while let Ok(n) = self.events.try_recv() {
            self.on_notice(n);
        }
        if ACTIVATE_REQUESTED.swap(false, Ordering::Relaxed) {
            self.show(ctx);
        }
        while let Ok(done) = self.done.try_recv() {
            done(self);
        }
        if let Some((_, at)) = &self.app_error {
            match ERROR_SHOWN.checked_sub(at.elapsed()) {
                Some(left) => ctx.request_repaint_after(left),
                None => self.app_error = None,
            }
        }
        self.trim(ctx);
        self.on_close(ctx);
        crate::gamepad::poll(self);
        crate::lighting::tick(self);
        crate::updates::tick(self);
        crate::settings::poll_key_path(self);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        // egui takes a hidden window's widgets as visible, so the animations would keep it at
        // 30 frames a second in the tray.
        if !self.is_visible() || ui.input(|i| i.viewport().minimized == Some(true)) {
            return;
        }
        crate::dev::panel(self, ui);
        egui::CentralPanel::default().frame(egui::Frame::new().fill(theme::BG).inner_margin(16)).show(ui, |ui| {
            // The window is never narrower than the page, so a sideways scroll only ever shows a
            // half-pixel of overflow.
            egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                ui.set_max_width(1121.0);
                shell::ui(self, ui);
            });
        });
        crate::dialogs::show(self, ui.ctx());
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        theme::BG.to_normalized_gamma_f32()
    }
}

/// The language the service speaks, which the window follows.
fn service_lang(service: &Service) -> String {
    service.app_settings().ok().and_then(|s| s.language).unwrap_or_else(|| "en".into())
}

/// Moves the engine's notices to the window and wakes it; key depth only while it is seen, so a
/// game session in the tray costs nothing.
fn pump(events: Events, ctx: egui::Context, visible: Arc<AtomicBool>) -> Receiver<Notice> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        while let Some(n) = events.recv() {
            if matches!(n, Notice::Event(Event::KeyDepth { .. })) && !visible.load(Ordering::Relaxed) {
                continue;
            }
            if tx.send(n).is_err() {
                return;
            }
            ctx.request_repaint();
        }
    });
    rx
}
