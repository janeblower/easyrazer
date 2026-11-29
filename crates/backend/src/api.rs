//! The only surface a window can reach: requests are methods, everything else arrives as [`Event`]s.

use std::collections::{BTreeMap, BTreeSet};
use std::panic::AssertUnwindSafe;
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use razer_core::actuation::Outcome;
use razer_core::analog::KeyAssignment;
use razer_core::binding::{self, Action};
use razer_core::control::{LED_GAME, LED_MACRO};
use razer_core::lighting::Look;
use razer_core::logged::Entry;
use razer_core::macros;
use razer_core::rapid::Output;
use serde::Deserialize;

pub use easyrazer_api::Event;
pub use easyrazer_api::dto::{Actuation, AppSettings, ApplyResult, BindResult, Edits, ImportView, KeyPath, KeyPathWhy, LegacySummary, TrayInfo, WriteResult};
pub use easyrazer_api::layout::{KeyView, dev_commands, layout, lighting_layout};

use crate::boards::{self, Boards, DevicesView, Hooks};
use crate::device::{self, Device, HypershiftEdits, LightingState, MacroState, ProfilesView, Status, Written, mm};
use crate::engine::{self, Sink};
use crate::settings::{self, CloseAction, DevPanel, DevTraffic, DevWindow, Settings, Shared};
use crate::{dev, focus, gamepad, i18n, wake, wheel};

pub struct Backend {
    pub settings: Shared,
    pub boards: Boards,
    /// Set in `start`, before the watcher runs.
    hooks: OnceLock<Hooks>,
    /// Lets the watcher connect; taken once the window listens to the read progress.
    window_ready: Mutex<Option<Sender<()>>>,
    ready: Mutex<Option<Receiver<()>>>,
    events: SyncSender<Event>,
    /// The settings are the service's, which alone takes over the app's from before it.
    service_dir: AtomicBool,
}

/// More users than one PC has; each may keep settings of their own.
const MAX_USERS: usize = 64;

/// Events the backend keeps for a reader that falls behind; later ones are dropped.
const EVENTS: usize = 4096;

/// A command that panicked mid-way leaves the device in a usable state, so poisoning is ignored.
pub fn lock(d: &Mutex<Device>) -> MutexGuard<'_, Device> {
    d.lock().unwrap_or_else(|e| e.into_inner())
}

impl From<Written> for WriteResult {
    fn from(w: Written) -> Self {
        let results = w
            .results
            .into_iter()
            .map(|(key, o)| match o {
                Outcome::Ok(a) => ApplyResult::Ok { key, mm: mm(w.scale, a.threshold_low) },
                Outcome::Unconfirmed(a) => ApplyResult::Unconfirmed { key, mm: mm(w.scale, a.threshold_low) },
                Outcome::Failed(e) => ApplyResult::Error { key, message: e.to_string() },
            })
            .collect();
        let action = |a: KeyAssignment| binding::decode(a.fn_id, &a.fn_data);
        let bindings = w
            .bindings
            .into_iter()
            .map(|(key, o)| match o {
                Outcome::Ok(a) => BindResult::Ok { key, action: action(a) },
                Outcome::Unconfirmed(a) => BindResult::Unconfirmed { key, action: action(a) },
                Outcome::Failed(e) => BindResult::Error { key, message: e.to_string() },
            })
            .collect();
        Self { results, unsaved: w.unsaved, bindings, unsaved_bindings: w.unsaved_bindings, hypershift: w.hypershift }
    }
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Link {
    Repo,
    License,
    LatestRelease,
    /// OpenGL on Windows on ARM comes from this Store package.
    GlCompatibilityPack,
}

/// Opens the Dynamic Lighting page of Windows Settings, where it can be switched per device.
pub fn open_dynamic_lighting_settings() -> Result<(), String> {
    open::that_detached("ms-settings:personalization-lighting").map_err(|e| e.to_string())
}

/// Opens a project page; the URLs are fixed so the UI cannot open other targets.
pub fn open_link(link: Link) -> Result<(), String> {
    open::that_detached(match link {
        Link::Repo => "https://github.com/janeblower/easyrazer",
        Link::License => "https://github.com/janeblower/easyrazer/blob/master/LICENSE",
        Link::LatestRelease => "https://github.com/janeblower/easyrazer/releases/latest",
        Link::GlCompatibilityPack => "https://apps.microsoft.com/detail/9nqpsl29bfff",
    })
    .map_err(|e| e.to_string())
}

/// The tag of the latest release on GitHub.
pub fn latest_release() -> Result<String, String> {
    crate::updates::latest()
}


/// How keys go out while driver mode runs; none while it does not.
pub fn key_path() -> Option<KeyPath> {
    crate::hidout::current_path()
}

pub fn driver_status() -> Result<gamepad::drivers::Status, String> {
    gamepad::drivers::status()
}

impl Backend {
    pub fn new() -> Result<(Arc<Self>, Receiver<Event>), String> {
        let (events, rx) = mpsc::sync_channel(EVENTS);
        let (ready_tx, ready) = mpsc::channel();
        let settings = settings::load()?;
        wheel::set_enabled(settings.wheel_volume);
        let backend = Self {
            settings: Arc::new(Mutex::new(settings)),
            boards: Boards::new().map_err(|e| e.to_string())?,
            hooks: OnceLock::new(),
            window_ready: Mutex::new(Some(ready_tx)),
            ready: Mutex::new(Some(ready)),
            events,
            service_dir: AtomicBool::new(settings::in_service_dir()),
        };
        Ok((Arc::new(backend), rx))
    }

    /// Starts watching for keyboards and for the focused window. With `wait_for_window` the
    /// first connect waits for [`Backend::window_ready`], so a shown window sees the first read.
    pub fn start(self: &Arc<Self>, wait_for_window: bool) {
        let (sink_self, progress_self) = (Arc::downgrade(self), Arc::downgrade(self));
        // A connect reads the slots before the window asks for them.
        let _ = self.hooks.set(Hooks {
            sink: Arc::new(move |id: &str| sink(sink_self.clone(), id.to_string())),
            progress: Arc::new(move |id: &str| {
                let (b, id) = (progress_self.clone(), id.to_string());
                Arc::new(move |done, total, key| {
                    if let Some(b) = b.upgrade() {
                        b.progress(&id, done, total, key);
                    }
                })
            }),
        });
        self.watch_focus();
        let ready = self.ready.lock().unwrap_or_else(|e| e.into_inner()).take().filter(|_| wait_for_window);
        let me = self.clone();
        std::thread::spawn(move || me.watch(ready));
    }

    /// Hands the keyboards to their firmware while `parked`, as before anyone logs on at the
    /// console, and back to driver mode by their settings after. Returns whether that changed.
    pub fn set_parked(&self, parked: bool) -> bool {
        if !device::set_parked(parked) {
            return false;
        }
        for (_, d) in self.boards.all() {
            let _ = std::panic::catch_unwind(AssertUnwindSafe(|| lock(&d).park_changed()));
        }
        true
    }

    fn watch_focus(self: &Arc<Self>) {
        if !device::send_input_allowed() {
            return;
        }
        let blocked = focus::watch();
        let me = self.clone();
        std::thread::spawn(move || {
            while let Ok(b) = blocked.recv() {
                // A switch waits for the device lock; by then only the latest state matters.
                let b = blocked.try_iter().last().unwrap_or(b);
                me.set_input_blocked(b);
            }
        });
    }

    /// Whether keys typed with `SendInput` would be lost, which the service learns from its tray
    /// helper and its own look at the desktop. Keyboards then use the firmware's own keys.
    pub fn set_input_blocked(&self, blocked: bool) {
        device::set_blocked(blocked);
        let _ = std::panic::catch_unwind(AssertUnwindSafe(|| {
            for (_, d) in self.boards.all() {
                lock(&d).set_input_blocked(blocked);
            }
        }));
    }

    /// Some keyboard is set to driver mode.
    pub fn driver_mode(&self) -> bool {
        self.settings().devices.values().any(|d| d.driver_mode)
    }

    fn watch(&self, ready: Option<Receiver<()>>) {
        let events = wake::listen();
        // The timeout keeps the keyboard restored if the window never loads.
        if let Some(ready) = ready {
            let _ = ready.recv_timeout(Duration::from_secs(10));
        }
        // A board busy when the list changed gets its listener on a later step.
        let mut unsynced = BTreeSet::new();
        let (mut woke, mut synapse_was) = (true, None);
        loop {
            // One failed step must not end the watching for the rest of the session.
            let _ = std::panic::catch_unwind(AssertUnwindSafe(|| {
                let synapse = self.settings().watch_synapse && device::synapse_running();
                let retry = wake::take_retry();
                if !woke && !retry && unsynced.is_empty() && synapse_was == Some(synapse) {
                    return;
                }
                synapse_was = Some(synapse);
                let (statuses, changed) = self.poll(synapse);
                if changed {
                    unsynced.extend(self.boards.all().into_iter().map(|(id, _)| id));
                }
                if !unsynced.is_empty() {
                    let (mode, size) = { let s = self.settings(); (s.dev_mode, s.dev_log_size) };
                    unsynced.retain(|id| {
                        let Some(d) = self.boards.get(id) else { return false };
                        let Some(dev) = boards::try_guard(&d) else { return true };
                        self.sync_listener(mode, size, id, &dev);
                        false
                    });
                }
                if changed {
                    self.emit(Event::Devices);
                }
                if self.boards.is_empty() {
                    self.emit(Event::Status(self.idle_status(None, synapse)));
                }
                for status in statuses {
                    self.emit(Event::Status(status));
                }
            }));
            // Synapse has no start event to wait for; the rest wakes the loop.
            woke = events.recv_timeout(Duration::from_secs(2)).is_ok();
            if woke {
                // A keyboard plugs in as a burst of interfaces; one step after them sees it whole.
                std::thread::sleep(Duration::from_millis(500));
                while events.try_recv().is_ok() {}
            }
        }
    }

    /// One watcher step; `true` when the keyboards changed.
    fn poll(&self, synapse: bool) -> (Vec<Status>, bool) {
        let mut changed = self.hooks.get().is_some_and(|h| self.boards.discover(&self.settings, h, synapse));
        let (out, moved) = self.boards.statuses(synapse);
        changed |= moved;
        (out, changed)
    }

    /// Restores every keyboard before the process exits.
    pub fn shutdown(&self) {
        for (_, d) in self.boards.all() {
            lock(&d).shutdown();
        }
    }

    pub(crate) fn emit(&self, e: Event) {
        let _ = self.events.try_send(e);
    }

    fn progress(&self, id: &str, done: usize, total: usize, key: Option<(u8, f32)>) {
        self.emit(Event::ReadProgress { id: id.to_string(), done, total, key });
    }

    pub fn device(&self, id: &str) -> Result<Arc<Mutex<Device>>, String> {
        self.boards.get_or_offline(id, &self.settings).ok_or_else(|| i18n::t(&self.lang(), "backend.noKeyboard"))
    }

    pub fn lang(&self) -> String {
        self.settings().language.clone().unwrap_or_else(|| "en".into())
    }

    pub fn settings(&self) -> MutexGuard<'_, Settings> {
        settings::lock(&self.settings)
    }

    /// Changes the settings in memory only once the change is saved.
    fn update_settings(&self, f: impl FnOnce(&mut Settings)) -> Result<(), String> {
        let mut s = self.settings();
        let mut next = s.clone();
        f(&mut next);
        settings::save(&next)?;
        *s = next;
        Ok(())
    }

    fn synapse(&self) -> bool {
        let watch = self.settings().watch_synapse;
        watch && device::synapse_running()
    }

    /// The status of a keyboard not attached this session, or of none at all.
    fn idle_status(&self, id: Option<String>, synapse: bool) -> Status {
        let driver_mode = self.settings().device(id.as_deref()).driver_mode;
        Status { id, device: false, synapse, driver_mode, profile: None, profile_name: None, model: None, verified: true, analog: None, error: None }
    }

    pub fn status(&self, id: Option<String>) -> Status {
        let synapse = self.synapse();
        match id.as_deref().and_then(|id| self.boards.get_or_offline(id, &self.settings)) {
            Some(d) => lock(&d).status(synapse),
            None => self.idle_status(id, synapse),
        }
    }

    pub fn devices(&self) -> DevicesView {
        let s = self.settings().clone();
        DevicesView { devices: self.boards.list(&s), unsupported: self.boards.unsupported(), last: s.last_device.clone() }
    }

    pub fn rename_device(&self, id: &str, name: &str) -> Result<DevicesView, String> {
        let d = self.device(id)?;
        lock(&d).rename_device(name)?;
        Ok(self.devices())
    }

    pub fn forget_device(&self, id: &str) -> Result<DevicesView, String> {
        self.boards.forget(id, &self.settings)?;
        Ok(self.devices())
    }

    pub fn set_last_device(&self, id: String) -> Result<(), String> {
        self.update_settings(|s| s.last_device = Some(id))?;
        // The detached dev window follows the pick through this.
        self.emit(Event::Devices);
        Ok(())
    }

    pub fn window_ready(&self) {
        if let Some(tx) = self.window_ready.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = tx.send(());
        }
    }

    pub fn read_all(&self, id: &str) -> Result<Actuation, String> {
        let d = self.device(id)?;
        let mut device = lock(&d);
        let all = device.read_all(|done, total, key| self.progress(id, done, total, key))?;
        let (unsaved, unsaved_bindings) = device.unsaved();
        Ok(Actuation {
            values: all.into_iter().collect(),
            unsaved,
            rapid: device.rapid(),
            snap: device.snap_tap(),
            continuous: device.continuous(),
            unsaved_bindings,
            bindings: device.bindings(),
            hypershift: device.hypershift(),
            profile: device.loaded(),
        })
    }

    pub fn apply(&self, id: &str, e: &Edits) -> Result<WriteResult, String> {
        let d = self.device(id)?;
        let r = lock(&d).apply(&e.changes, &e.rapid, e.snap.as_ref(), e.continuous, &e.bindings, &e.hypershift);
        r.map(Into::into)
    }

    pub fn save(&self, id: &str, changes: &[(u8, f32)], bindings: &[(u8, Action)], hypershift: &HypershiftEdits) -> Result<WriteResult, String> {
        let d = self.device(id)?;
        let r = lock(&d).apply_and_write(changes, bindings, hypershift);
        r.map(Into::into)
    }

    pub fn macros(&self, id: &str) -> Result<MacroState, String> {
        let dev = self.device(id)?;
        Ok(lock(&dev).macros())
    }

    /// The macro's id, new for a new macro, and the library after the change.
    pub fn set_macro(&self, id: &str, macro_id: Option<u16>, name: String, events: Vec<macros::Event>) -> Result<(u16, MacroState), String> {
        let dev = self.device(id)?;
        let mut device = lock(&dev);
        let new_id = device.set_macro(macro_id, name, events)?;
        Ok((new_id, device.macros()))
    }

    pub fn write_macro(&self, id: &str, macro_id: u16) -> Result<MacroState, String> {
        let dev = self.device(id)?;
        let mut device = lock(&dev);
        device.write_macro(macro_id)?;
        Ok(device.macros())
    }

    pub fn delete_macro(&self, id: &str, macro_id: u16) -> Result<MacroState, String> {
        let dev = self.device(id)?;
        let mut device = lock(&dev);
        device.delete_macro(macro_id)?;
        Ok(device.macros())
    }

    pub fn lighting_state(&self, id: &str) -> Result<LightingState, String> {
        let dev = self.device(id)?;
        lock(&dev).lighting_state()
    }

    pub fn lighting_preview(&self, id: &str, look: &Look) -> Result<(), String> {
        let dev = self.device(id)?;
        lock(&dev).lighting_preview(look)
    }

    pub fn lighting_apply(&self, id: &str, look: Look) -> Result<(), String> {
        let dev = self.device(id)?;
        lock(&dev).lighting_apply(look)
    }

    pub fn lighting_write(&self, id: &str, look: Look) -> Result<(), String> {
        let dev = self.device(id)?;
        lock(&dev).lighting_write(look)
    }

    pub fn set_confirm_write(&self, on: bool) -> Result<(), String> {
        self.update_settings(|s| s.confirm_write = on)
    }

    pub fn set_driver_mode(&self, id: &str, on: bool) -> Result<(), String> {
        let dev = self.device(id)?;
        lock(&dev).set_driver_mode(on)
    }

    /// Hands the keyboard's lamps to Windows or takes them back; switching Dynamic Lighting itself is the user's call.
    pub fn set_lighting_delegated(&self, id: &str, on: bool) -> Result<(), String> {
        if self.synapse() {
            return Err(i18n::t(&self.lang(), "backend.synapseRunning"));
        }
        let dev = self.device(id)?;
        lock(&dev).set_lighting_delegated(on)
    }

    pub fn app_settings(&self) -> AppSettings {
        let s = self.settings().clone();
        AppSettings {
            close_action: s.close_action,
            watch_synapse: s.watch_synapse,
            confirm_write: s.confirm_write,
            autostart_offered: s.autostart_offered,
            check_updates: s.check_updates,
            language: s.language,
            dev_mode: s.dev_mode,
            dev_log_size: s.dev_log_size,
            unverified_writes: s.unverified_writes,
            wheel_volume: s.wheel_volume,
            dev_panel: s.dev_panel,
            dev_window: s.dev_window,
            dev_recent: s.dev_recent,
            dev_traffic: s.dev_traffic,
            gamepad: gamepad::AVAILABLE,
        }
    }

    /// The first-run autostart question has been answered; the window writes the answer itself.
    pub fn autostart_offered(&self) -> Result<(), String> {
        self.update_settings(|s| s.autostart_offered = true)
    }

    pub fn set_close_action(&self, action: CloseAction) -> Result<(), String> {
        self.update_settings(|s| s.close_action = action)
    }

    pub fn close_action(&self) -> CloseAction {
        self.settings().close_action
    }

    pub fn set_check_updates(&self, on: bool) -> Result<(), String> {
        self.update_settings(|s| s.check_updates = on)?;
        self.emit(Event::SettingsChanged);
        Ok(())
    }

    pub fn set_watch_synapse(&self, on: bool) -> Result<(), String> {
        self.update_settings(|s| s.watch_synapse = on)?;
        wake::wake();
        Ok(())
    }

    pub fn set_wheel_volume(&self, on: bool) -> Result<(), String> {
        self.update_settings(|s| s.wheel_volume = on)?;
        wheel::set_enabled(on);
        Ok(())
    }

    pub fn set_unverified_writes(&self, on: bool) -> Result<(), String> {
        self.update_settings(|s| s.unverified_writes = on)?;
        // The engine starts only for keyboards the app may write to.
        wake::wake();
        Ok(())
    }

    pub fn set_language(&self, language: String) -> Result<(), String> {
        if !i18n::known(&language) {
            return Err(format!("unknown language {language}"));
        }
        self.update_settings(|s| s.language = Some(language))?;
        self.emit(Event::LanguageChanged);
        Ok(())
    }

    /// What the tray of the user `sid` shows.
    pub fn tray_info(&self, sid: &str) -> TrayInfo {
        let s = self.settings();
        TrayInfo {
            lang: s.language.clone().unwrap_or_else(|| "en".into()),
            tray_autostart: s.user(sid).tray_autostart,
            driver_mode: s.devices.values().any(|d| d.driver_mode),
        }
    }

    pub fn set_tray_autostart(&self, sid: &str, on: bool) -> Result<(), String> {
        self.update_user(sid, |u| u.tray_autostart = on)
    }

    /// Changes the user's own settings, saving only a change; a new user is refused once
    /// [`MAX_USERS`] have settings of their own.
    fn update_user(&self, sid: &str, f: impl FnOnce(&mut settings::User)) -> Result<(), String> {
        let mut s = self.settings();
        let mut user = s.user(sid);
        f(&mut user);
        if s.users.get(sid).unwrap_or(&settings::User::default()) == &user {
            return Ok(());
        }
        if !s.users.contains_key(sid) && s.users.len() >= MAX_USERS {
            return Err(format!("settings are kept for at most {MAX_USERS} users"));
        }
        let mut next = s.clone();
        next.users.insert(sid.to_string(), user);
        settings::save(&next)?;
        *s = next;
        Ok(())
    }

    /// The service has the settings of the app before it to offer `sid`: nobody brought them
    /// over yet and this user did not decline. A window running the engine itself already has
    /// them.
    pub fn legacy_pending(&self, sid: &str) -> bool {
        let s = self.settings();
        self.service_dir.load(Ordering::Relaxed) && !s.legacy_asked && !s.user(sid).legacy_declined
    }

    /// This user does not want theirs; another user may still bring their own.
    pub fn skip_legacy(&self, sid: &str) -> Result<(), String> {
        self.update_user(sid, |u| u.legacy_declined = true)
    }

    /// Takes over the keyboards and the language of the app before the service, once: they
    /// never replace what was set up in the service since.
    pub fn migrate_legacy(&self, text: &str, macros: bool) -> Result<settings::Migrated, String> {
        if !self.service_dir.load(Ordering::Relaxed) {
            return Err("these are already the settings in use".into());
        }
        let old = settings::parse_legacy(text).ok_or("not an EasyRazer settings file")?;
        let admitted = crate::legacy::admit(&old, macros);
        let migrated = {
            let mut s = self.settings();
            if s.legacy_asked {
                return Err("settings were already taken over".into());
            }
            let mut next = s.clone();
            let migrated = next.take_over(admitted);
            settings::save(&next)?;
            *s = next;
            migrated
        };
        for (_, d) in self.boards.all() {
            lock(&d).take_over();
        }
        self.emit(Event::LanguageChanged);
        self.emit(Event::SettingsChanged);
        self.emit(Event::Devices);
        wake::wake();
        Ok(migrated)
    }

    /// What `migrate_legacy` would bring over from `text`, macros included.
    pub fn legacy_summary(&self, text: &str) -> Result<LegacySummary, String> {
        let old = settings::parse_legacy(text).ok_or("not an EasyRazer settings file")?;
        Ok(crate::legacy::summary(&crate::legacy::admit(&old, true)))
    }

    /// Lets a test offer what only the service offers, without the service's directory.
    #[cfg(test)]
    pub(crate) fn pretend_service_dir(&self, on: bool) {
        self.service_dir.store(on, Ordering::Relaxed);
    }

    /// Restores the saved lighting on every keyboard once nobody sees the preview.
    pub fn drop_previews(&self) -> Result<(), String> {
        let mut first = None;
        for (_, d) in self.boards.all() {
            if let Err(e) = lock(&d).drop_preview() {
                first.get_or_insert(e);
            }
        }
        first.map_or(Ok(()), Err)
    }

    pub fn profiles(&self, id: &str) -> ProfilesView {
        if let Some(d) = self.boards.get(id) {
            return lock(&d).profiles_view();
        }
        let s = self.settings();
        device::profiles_view(s.device(Some(id)), None)
    }

    fn with_profiles(&self, id: &str, f: impl FnOnce(&mut Device) -> Result<(), String>) -> Result<ProfilesView, String> {
        let dev = self.device(id)?;
        let mut d = lock(&dev);
        f(&mut d)?;
        Ok(d.profiles_view())
    }

    pub fn load_profile(&self, id: &str, profile: u32) -> Result<ProfilesView, String> {
        self.with_profiles(id, |d| d.load_profile(profile))
    }

    pub fn create_profile(&self, id: &str) -> Result<ProfilesView, String> {
        self.with_profiles(id, |d| d.create_profile())
    }

    pub fn duplicate_profile(&self, id: &str, profile: u32) -> Result<ProfilesView, String> {
        self.with_profiles(id, |d| d.duplicate_profile(profile))
    }

    pub fn rename_profile(&self, id: &str, profile: u32, name: &str) -> Result<ProfilesView, String> {
        self.with_profiles(id, |d| d.rename_profile(profile, name))
    }

    pub fn delete_profile(&self, id: &str, profile: u32) -> Result<ProfilesView, String> {
        self.with_profiles(id, |d| d.delete_profile(profile))
    }

    pub fn set_startup(&self, id: &str, profile: u32) -> Result<ProfilesView, String> {
        self.with_profiles(id, |d| d.set_startup(profile))
    }

    pub fn free_slot(&self, id: &str, profile: u32) -> Result<ProfilesView, String> {
        self.with_profiles(id, |d| d.free_slot(profile))
    }

    pub fn write_profile(&self, id: &str, profile: u32) -> Result<ProfilesView, String> {
        self.with_profiles(id, |d| d.write_profile(profile))
    }

    pub fn export_profile(&self, id: &str, profile: u32) -> Result<String, String> {
        let dev = self.device(id)?;
        lock(&dev).export_profile(profile)
    }

    pub fn import_profile(&self, id: &str, text: &str) -> Result<ImportView, String> {
        let dev = self.device(id)?;
        let mut d = lock(&dev);
        let got = d.import_profile(text)?;
        Ok(ImportView { view: d.profiles_view(), name: got.name, dropped: got.dropped })
    }

    pub fn gamepad_config(&self, id: &str) -> Result<gamepad::Config, String> {
        let dev = self.device(id)?;
        Ok(lock(&dev).gamepad_config())
    }

    pub fn set_gamepad_config(&self, id: &str, profile: u32, config: gamepad::Config) -> Result<(), String> {
        let dev = self.device(id)?;
        lock(&dev).set_gamepad_config(profile, config)
    }

    pub fn gamepad_input(&self, id: &str) -> Result<gamepad::Input, String> {
        let dev = self.device(id)?;
        Ok(lock(&dev).gamepad_input())
    }

    /// Installs or removes the drivers with every pad closed and opens them again afterwards:
    /// either removes an open pad from under its holder.
    pub fn install_drivers(&self, replace_legacy: bool) -> Result<(), String> {
        self.with_pads_held(|hold| gamepad::drivers::install(replace_legacy, hold))
    }

    pub fn uninstall_drivers(&self) -> Result<(), String> {
        self.with_pads_held(|hold| gamepad::drivers::uninstall(hold))
    }

    fn with_pads_held(&self, change: impl FnOnce(&dyn Fn()) -> Result<(), String>) -> Result<(), String> {
        let pads: Vec<_> = self.boards.all().into_iter().map(|(_, d)| lock(&d).gamepad()).collect();
        let each = |f: fn(&mut gamepad::Runtime)| pads.iter().for_each(|p| f(&mut p.lock().unwrap_or_else(|e| e.into_inner())));
        let result = change(&|| each(gamepad::Runtime::hold));
        each(gamepad::Runtime::resume);
        result
    }

    fn report_error(&self, d: &Mutex<Device>, e: &str) {
        let model = lock(d).name();
        self.emit(Event::Error(format!("{model}: {e}")));
    }

    /// Runs what the engine asked for; off the reader thread, since the device lock can be held
    /// for seconds by a full read.
    fn handle_output(&self, id: &str, o: Output) {
        let Ok(d) = self.device(id) else { return };
        match o {
            Output::Brightness(step) => lock(&d).step_brightness(step > 0),
            Output::Sleep => engine::sleep(),
            // The engine as it is now, not the one that reported: an old engine may report late.
            Output::KeyboardDriver => {
                let active = lock(&d).keyboard_driver_changed();
                self.emit(Event::KeyboardDriver { id: id.to_string(), active });
            }
            Output::NextProfile => {
                lock(&d).next_profile();
                let synapse = self.synapse();
                let status = lock(&d).status(synapse);
                self.emit(Event::Status(status));
            }
            Output::MacroLed => {
                lock(&d).set_led(LED_MACRO, true, true);
                std::thread::sleep(Duration::from_secs(1));
                lock(&d).set_led(LED_MACRO, false, false);
            }
            Output::GameMode(on) => {
                lock(&d).set_led(LED_GAME, on, false);
            }
            Output::ToggleGamepad => {
                let result = lock(&d).toggle_gamepad();
                match result {
                    Ok((profile, enabled)) => self.emit(Event::GamepadEnabled { id: id.to_string(), profile, enabled }),
                    Err(e) => self.report_error(&d, &e),
                }
            }
            Output::SnapTap(on) => {
                let r = lock(&d).set_snap_tap(on);
                if let Err(e) = r {
                    self.report_error(&d, &e);
                }
                self.emit(Event::SnapTap { id: id.to_string(), on });
            }
            _ => {}
        }
    }
}

fn sink(backend: std::sync::Weak<Backend>, id: String) -> Sink {
    Arc::new(move |o| {
        let Some(b) = backend.upgrade() else { return };
        if let Output::Depth { key, depth, travel, down } = o {
            // Up to 1 kHz while a key moves: a send into the channel never makes the reader wait.
            b.emit(Event::KeyDepth { id: id.clone(), key, depth, travel, down });
            return;
        }
        let id = id.clone();
        std::thread::spawn(move || b.handle_output(&id, o));
    })
}

impl Backend {
    /// Streams the log to the window and keeps the larger log while developer mode is on.
    fn sync_listener(&self, dev_mode: bool, log_size: usize, id: &str, device: &Device) {
        let events = self.events.clone();
        dev::sync_listener(dev_mode, log_size, id, device, move |id, entry| {
            let _ = events.try_send(Event::HidLog { id: id.to_string(), entry: entry.clone() });
        });
    }

    fn sync_listeners(&self) {
        let (mode, size) = { let s = self.settings(); (s.dev_mode, s.dev_log_size) };
        for (id, d) in self.boards.all() {
            self.sync_listener(mode, size, &id, &lock(&d));
        }
    }

    pub fn set_dev_mode(&self, on: bool) -> Result<(), String> {
        self.update_settings(|s| {
            s.dev_mode = on;
            if on && s.dev_panel.is_none() {
                s.dev_panel = Some(DevPanel::default());
            }
        })?;
        self.sync_listeners();
        self.emit(Event::SettingsChanged);
        Ok(())
    }

    pub fn set_dev_log_size(&self, size: usize) -> Result<(), String> {
        let range = settings::DEV_LOG_SIZES;
        self.update_settings(|s| s.dev_log_size = size.clamp(*range.start(), *range.end()))?;
        self.sync_listeners();
        self.emit(Event::SettingsChanged);
        Ok(())
    }

    pub fn set_dev_panel(&self, panel: DevPanel) -> Result<(), String> {
        self.update_settings(|s| s.dev_panel = Some(panel))?;
        self.emit(Event::SettingsChanged);
        Ok(())
    }

    pub fn set_dev_window(&self, geom: DevWindow) -> Result<(), String> {
        self.update_settings(|s| s.dev_window = Some(geom))
    }

    /// The console line just sent goes first; the oldest fall off past [`settings::DEV_RECENT_MAX`].
    pub fn add_dev_recent(&self, line: String) -> Result<(), String> {
        self.update_settings(|s| {
            s.dev_recent.retain(|r| *r != line);
            s.dev_recent.insert(0, line);
            s.dev_recent.truncate(settings::DEV_RECENT_MAX);
        })
    }

    pub fn set_dev_traffic(&self, view: DevTraffic) -> Result<(), String> {
        self.update_settings(|s| s.dev_traffic = Some(view))
    }

    pub fn dev_log(&self, id: &str) -> Result<Vec<Entry>, String> {
        let d = self.device(id)?;
        Ok(lock(&d).log().entries())
    }

    pub fn dev_device(&self, id: &str) -> Result<Option<dev::DeviceInfo>, String> {
        let d = self.device(id)?;
        Ok(dev::device_info(&mut lock(&d)))
    }

    pub fn dev_exchange(&self, id: &str, class: u8, cmd: u8, size: u8, args: &[u8]) -> Result<Entry, String> {
        dev::check_args(args)?;
        let d = self.device(id)?;
        lock(&d).dev_exchange(razer_core::packet::Command::new(class, cmd), size, args)
    }

    pub fn dev_keys(&self, id: &str, keys: Vec<u8>) -> Result<BTreeMap<u8, dev::DevKey>, String> {
        let d = self.device(id)?;
        Ok(dev::keys(&lock(&d), keys))
    }

    pub fn dev_macro(&self, id: &str, macro_id: u16) -> Result<Option<Vec<u8>>, String> {
        let d = self.device(id)?;
        let r = lock(&d).data().macros.get(&macro_id).and_then(|m| macros::encode(&m.events));
        Ok(r)
    }

    /// The bug-report text; `with_log` adds the traffic log, which shows what was typed.
    pub fn dev_diagnostics(&self, id: &str, uncensored: bool, with_log: bool) -> Result<String, String> {
        let s = self.settings().clone();
        let d = self.device(id)?;
        let mut device = lock(&d);
        let info = dev::device_info(&mut device);
        let entries = if with_log { device.log().entries() } else { Vec::new() };
        let mut report = dev::report(info.as_ref(), &s, device.data(), &entries, uncensored);
        if !with_log {
            report.push_str("(hidden off the console's unlocked desktop)\n");
        }
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_panic_under_the_lock_does_not_lock_everyone_out() {
        let shared: Shared = Default::default();
        let device = Mutex::new(Device::new(shared).unwrap());
        let _ = std::thread::scope(|s| {
            s.spawn(|| {
                let _guard = lock(&device);
                panic!("command failed");
            })
            .join()
        });
        assert!(device.is_poisoned());
        let _ = lock(&device).data();
    }
}
