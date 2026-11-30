//! Owns the keyboard connection: opening, reconnecting, Synapse detection, device mode.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hidapi::HidApi;
use razer_core::actuation::{self, Outcome};
use razer_core::analog::{self, Analog, KeyAssignment};
use razer_core::binding::{self, Action};
use razer_core::devices::{self, DeviceSpec};
use razer_core::hid::{self, HidTransport, Unit};
use razer_core::lighting::{self, Look, Store};
use razer_core::rapid::{Config, SnapRule, Trigger};
use razer_core::logged::{Entry, Log, Logged};
use razer_core::packet::Command;
use razer_core::transport::{Error, exchange};
use razer_core::macros::{self, Event};
use razer_core::profiles::{self as slots, RawKey, Snapshot};
use razer_core::layout::{self, Board};
use razer_core::{control, trigger};

use crate::distrust;
use crate::dynamic_lighting;
use crate::engine::{self, EngineHandle, MenuListener, Sink};
use crate::i18n;
use crate::profiles;
use crate::transfer;
use crate::wake;
use crate::settings::{self, DeviceData, Macro, Rapid, Shared, SnapTap};

pub use easyrazer_api::dto::{AnalogInfo, Hypershift, HypershiftEdits, LightingState, MacroState, ProfileView, ProfilesView, Status};

pub type Control = Logged<HidTransport>;

/// Marks a key of `ram` as unknown so the next load writes it; the firmware takes no `fnId` 0xFF.
const UNKNOWN_FN: u8 = 0xFF;

/// Keys after a write, and the keys a replug would reset.
pub struct Written {
    pub results: Vec<(u8, Outcome)>,
    pub unsaved: Vec<u8>,
    pub bindings: Vec<(u8, Outcome)>,
    pub unsaved_bindings: Vec<u8>,
    pub hypershift: Hypershift,
    pub scale: &'static Analog,
}

pub struct Device {
    api: HidApi,
    control: Option<(Control, &'static DeviceSpec)>,
    /// The keyboard `control` belongs to; its other interfaces are opened from it.
    unit: Option<Unit>,
    /// Key of the last keyboard connected in `settings.devices`; kept while it is unplugged, like `last_spec`.
    id: Option<String>,
    /// Outlives reconnects, so the developer log keeps what led up to one.
    log: Arc<Log>,
    /// Last known Synapse state; assumed running until checked.
    synapse: bool,
    /// Slots backed up this session.
    backed_up: BTreeSet<u8>,
    /// App-wide settings and every keyboard's saved data; locked only briefly, never while taking a device lock.
    shared: Shared,
    /// This keyboard's data; written into `shared` by every save.
    data: DeviceData,
    /// Description of the last keyboard seen, so the lighting tab can be edited while it is unplugged.
    last_spec: Option<&'static DeviceSpec>,
    restore_error: Option<String>,
    /// Runs in driver mode; the keyboard only reports depth meanwhile.
    engine: Option<EngineHandle>,
    /// Injected keys cannot reach the focused window, so the firmware types meanwhile.
    blocked: bool,
    /// The depth collection, held from attach so nobody else reads it while no engine runs;
    /// let go while Synapse runs.
    depth: Option<Arc<hid::HidFile>>,
    /// The user turned the gamepad on, which may ask for elevation to bring the pad back.
    gamepad_requested: bool,
    gamepad: Arc<Mutex<crate::gamepad::Runtime>>,
    /// What profile 0 holds; `None` once the firmware reloaded it from the startup slot.
    ram: Option<Snapshot>,
    /// The slot the keyboard starts with, as last read or set.
    startup: Option<u8>,
    /// Slots were read this connect.
    synced: bool,
    /// Reads Col04, so Fn+Menu may report the next-profile code.
    menu: Option<MenuListener>,
    sink: Option<Sink>,
    progress: Option<Progress>,
    /// The keyboard shows a look the window has not applied.
    previewed: bool,
    /// The lamps were handed to Windows this connect.
    lighting_delegated: bool,
}

/// Reports a slot read: reads done, reads in all, the key and its press point when the window shows it.
pub type Progress = Arc<dyn Fn(usize, usize, Option<(u8, f32)>) + Send + Sync>;

impl Device {
    pub fn new(shared: Shared) -> Result<Self, Error> {
        let api = HidApi::new().map_err(|e| Error::Io(e.to_string()))?;
        Ok(Self {
            api,
            control: None,
            unit: None,
            id: None,
            log: Arc::new(Log::default()),
            synapse: true,
            backed_up: BTreeSet::new(),
            shared,
            data: DeviceData::default(),
            last_spec: None,
            restore_error: None,
            engine: None,
            blocked: BLOCKED.load(Ordering::Relaxed),
            depth: None,
            gamepad_requested: false,
            gamepad: Arc::new(Mutex::new(crate::gamepad::Runtime::new())),
            ram: None,
            startup: None,
            synced: false,
            menu: None,
            sink: None,
            progress: None,
            previewed: false,
            lighting_delegated: false,
        })
    }

    /// Binds the device to `unit`, opened by discovery, and to keyboard `id`.
    pub fn attach(&mut self, unit: Unit, t: HidTransport, id: &str, sink: Sink, progress: Progress, synapse: bool) {
        self.synapse = synapse;
        self.detach();
        self.adopt(id, unit.spec.pid);
        self.sink = Some(sink);
        self.progress = Some(progress);
        self.last_spec = Some(unit.spec);
        self.control = Some((Logged::new(t, self.log.clone()), unit.spec));
        // Fn+Menu is rebound only once someone listens, or it would do nothing.
        // This device's own enumeration, which the engine and lighting open from, must see the unit.
        let _ = self.api.refresh_devices();
        self.menu = MenuListener::start(&self.api, &unit, self.sink.clone().unwrap()).ok();
        self.unit = Some(unit);
        self.hold_depth();
        if !self.synapse {
            self.reload();
        }
    }

    fn detach(&mut self) {
        self.engine = None;
        self.depth = None;
        self.gamepad.lock().unwrap_or_else(|e| e.into_inner()).stop();
        self.menu = None;
        self.ram = None;
        self.synced = false;
        self.startup = None;
        self.control = None;
        self.unit = None;
        self.lighting_delegated = false;
    }

    /// Drops the connection once the keyboard stops answering; discovery attaches it again.
    pub fn ensure_connected(&mut self) -> bool {
        if self.control.is_some() && self.poll_mode().is_none() {
            self.detach();
        }
        self.control.is_some()
    }

    /// The data of the last keyboard connected; empty before any.
    pub fn data(&self) -> &DeviceData {
        &self.data
    }

    fn data_mut(&mut self) -> Result<&mut DeviceData, String> {
        if self.id.is_none() {
            return Err(self.msg("backend.noKeyboard"));
        }
        Ok(&mut self.data)
    }

    /// Replugging the same keyboard keeps the working copy, which may hold edits not yet saved.
    fn adopt(&mut self, id: &str, pid: u16) {
        let claimed = settings::lock(&self.shared).claim(id, pid);
        if self.id.as_deref() != Some(id) {
            self.backed_up.clear();
            self.checkout(id);
        }
        if claimed {
            let _ = self.save();
        }
    }

    /// Shows a keyboard known from the settings while it is unplugged.
    pub fn offline(&mut self, id: &str) {
        let pid = settings::lock(&self.shared).devices.get(id).map(|d| d.pid);
        if let Some(pid) = pid {
            self.adopt(id, pid);
        }
        if self.last_spec.is_none() {
            self.last_spec = devices::by_pid(self.data.pid);
        }
    }

    /// Makes `id` the keyboard this device drives and takes its saved data; callers claim it first.
    fn checkout(&mut self, id: &str) {
        self.data = settings::lock(&self.shared).devices.get(id).cloned().unwrap_or_default();
        self.id = Some(id.to_string());
    }

    /// The settings were replaced by older ones: takes this keyboard's data from them, claiming
    /// it again, reads its slots anew and runs the mode they ask for.
    pub fn take_over(&mut self) {
        let Some(id) = self.id.clone() else { return };
        let pid = self.data.pid;
        settings::lock(&self.shared).claim(&id, pid);
        self.checkout(&id);
        self.backed_up.clear();
        self.synced = false;
        self.ram = None;
        if let Err(e) = self.save() {
            self.restore_error = Some(e);
        }
        if self.control.is_some() && !self.synapse {
            self.reload();
            self.sync_engine();
        }
    }

    /// Forgets which keyboard this is, so a command already holding it cannot save the old data back.
    pub fn release(&mut self) {
        self.id = None;
        self.data = DeviceData::default();
    }

    /// An empty name goes back to the model's.
    pub fn rename_device(&mut self, name: &str) -> Result<(), String> {
        let name = name.trim();
        self.data_mut()?.name = (!name.is_empty()).then(|| name.chars().take(40).collect::<String>().trim_end().to_string());
        self.save()
    }

    fn save(&self) -> Result<(), String> {
        let mut s = settings::lock(&self.shared);
        if let Some(id) = &self.id {
            s.put(id, &self.data);
        }
        settings::save(&s)
    }

    fn publish(&self) {
        if let Some(id) = &self.id {
            settings::lock(&self.shared).put(id, &self.data);
        }
    }

    /// The watcher's liveness check; the log hides it by default.
    fn poll_mode(&self) -> Option<u8> {
        let (t, _) = self.control.as_ref()?;
        self.log.set_background(true);
        let mode = control::mode(t).ok();
        self.log.set_background(false);
        mode
    }

    /// Syncs the slots if this connect has not yet, then loads the profile into profile 0.
    fn reload(&mut self) {
        let progress = self.progress.clone();
        if !self.synced
            && let Err(e) = self.sync(|n, total, a| {
                if let Some(p) = &progress {
                    p(n, total, a);
                }
            })
        {
            self.restore_error = Some(i18n::tf(&self.lang(), "backend.restoreProfile", &[("error", &e)]));
            wake::retry();
            return;
        }
        self.ram = None;
        self.restore();
    }

    /// Reads the slots into the settings, importing and migrating what is not there yet.
    fn sync(&mut self, mut progress: impl FnMut(usize, usize, Option<(u8, f32)>)) -> Result<(), String> {
        let lang = self.lang();
        let fallback = move |k: u8| i18n::tf(&lang, "backend.profileSlot", &[("n", &k.to_string())]);
        let missing = self.msg("backend.noKeyboard");
        let Some((t, d)) = &self.control else { return Err(missing) };
        let data = &mut self.data;
        let keys = editable_keys(d.layout);
        let startup = control::active_profile(t).map_err(|e| e.to_string())?;
        // Synapse or another tool may have rewritten the startup slot since it was cached.
        if !self.synced {
            data.slots.remove(&startup);
        }
        let progress = |n, total, a: Option<&KeyAssignment>| progress(n, total, a.map(|a| (a.key, mm(&d.analog, a.threshold_low))));
        profiles::sync_slots(t, d, data, &keys, startup, &fallback, progress).map_err(|e| e.to_string())?;
        data.bind_snap_tap_once();
        data.bind_gamepad_toggle_once();
        self.startup = Some(startup);
        self.synced = true;
        self.save()
    }

    fn hw_menu(&self) -> bool {
        self.engine.is_none() && self.menu.as_ref().is_some_and(MenuListener::alive)
    }

    /// Loads the loaded profile into profile 0: the keyboard forgets it on unplug, on a mode switch
    /// and on `05:04`, and Synapse overwrites it.
    fn restore(&mut self) {
        if !self.synced || self.synapse || !self.may_write() {
            return;
        }
        let menu = self.hw_menu();
        let Some((t, d)) = &self.control else { return };
        let Some(id) = self.data().loaded else { return };
        let base = match (&self.ram, self.startup.and_then(|k| self.data().slots.get(&k))) {
            (Some(r), _) => r.clone(),
            (None, Some(s)) => s.clone(),
            (None, None) => Snapshot::default(),
        };
        match profiles::load(t, d, self.data(), id, &base, menu).and_then(|after| self.sync_firmware_rapid().map(|()| after)) {
            Ok(after) => self.ram = Some(after),
            Err(e) => {
                // Profile 0 holds a partial write, so the next load must write every key.
                self.ram = Some(Snapshot::default());
                self.restore_error = Some(i18n::tf(&self.lang(), "backend.restoreProfile", &[("error", &e.to_string())]));
                wake::retry();
            }
        }
    }

    /// Scale of the last keyboard seen; the profiles in the settings were read from it.
    pub fn scale(&self) -> &'static Analog {
        &self.last_spec.unwrap_or(&devices::all()[0]).analog
    }

    /// RAM writes: always to a model checked on hardware, to others only when the settings allow.
    fn may_write(&self) -> bool {
        self.control.as_ref().is_some_and(|(_, d)| d.verified || settings::lock(&self.shared).unverified_writes)
    }

    fn writable(&mut self) -> Result<(), String> {
        let d = self.keyboard()?.1;
        if self.may_write() { Ok(()) } else { Err(i18n::tf(&self.lang(), "backend.unverified", &[("model", &d.name)])) }
    }

    /// The flash of a model nobody has checked on hardware stays untouched.
    fn flashable(&mut self) -> Result<(), String> {
        let d = self.keyboard()?.1;
        if d.verified { Ok(()) } else { Err(i18n::tf(&self.lang(), "backend.unverifiedFlash", &[("model", &d.name)])) }
    }

    /// Hardware mode on a model whose firmware runs Rapid Trigger and Snap Tap: profile 0 gets the
    /// loaded profile's, again after every load of profile 0.
    fn sync_firmware_rapid(&self) -> Result<(), Error> {
        let (Some((t, d)), Some(p)) = (&self.control, self.data().loaded_profile()) else { return Ok(()) };
        if !d.analog.firmware_rapid || self.engine.is_some() {
            return Ok(());
        }
        let keys: Vec<(u8, Option<(f32, f32)>)> =
            editable_keys(d.layout).into_iter().map(|k| (k, p.rapid.get(&k).filter(|r| r.enabled).map(|r| (r.press, r.release)))).collect();
        trigger::set_rapid(t, actuation::LIVE, &keys)?;
        trigger::set_continuous(t, actuation::LIVE, p.continuous)?;
        trigger::set_snap_tap(t, actuation::LIVE, firmware_pair(&p.snap_tap))
    }

    pub fn lang(&self) -> String {
        settings::lock(&self.shared).language.clone().unwrap_or_else(|| "en".into())
    }

    fn msg(&self, key: &str) -> String {
        i18n::t(&self.lang(), key)
    }

    fn keyboard(&mut self) -> Result<(&Control, &'static DeviceSpec), String> {
        let missing = self.msg("backend.noKeyboard");
        self.connect().ok_or(missing)
    }

    pub fn connect(&mut self) -> Option<(&Control, &'static DeviceSpec)> {
        self.ensure_connected();
        self.control.as_ref().map(|(t, d)| (t, *d))
    }

    /// `synapse` is a check made just now, outside the device lock.
    pub fn status(&mut self, synapse: bool) -> Status {
        let was = self.synapse;
        self.synapse = synapse;
        self.ensure_connected();
        // Discovery opens the control interface again, shared while Synapse runs and
        // exclusively once it is gone.
        if was != synapse && self.control.as_ref().is_some_and(|(t, _)| reopen_control(t.inner().share(), synapse)) {
            self.detach();
        }
        // Synapse overwrites the temporary store; once it is gone, bring the applied look back.
        if was && !synapse && self.control.is_some() {
            self.synced = false;
            self.reload();
        }
        self.hold_depth();
        if self.control.is_none() {
            let error = self.restore_error.take();
            let driver_mode = self.data().driver_mode;
            let (profile, profile_name) = self.data().loaded_profile().map_or((None, None), |p| (Some(p.id), Some(p.name.clone())));
            let spec = self.last_spec;
            return Status { id: self.id.clone(), device: false, synapse, driver_mode, profile, profile_name, model: spec.map(|d| d.name.clone()), verified: spec.is_none_or(|d| d.verified), analog: spec.map(|d| AnalogInfo::from(&d.analog)), error, depth_shared: false, untrusted: false };
        }
        let (profile, profile_name) = match self.data().loaded_profile() {
            Some(p) if self.synced => (Some(p.id), Some(p.name.clone())),
            _ => (None, None),
        };
        self.sync_engine();
        let error = self.restore_error.take();
        let running = self.engine.is_some();
        let mode = self.poll_mode();
        let Some((t, spec)) = &self.control else { unreachable!() };
        let released = should_release_driver_mode(synapse, mode, running) && control::set_hardware_mode(t).is_ok();
        let model = Some(spec.name.clone());
        let (verified, analog) = (spec.verified, Some(AnalogInfo::from(&spec.analog)));
        if released {
            self.ram = None;
            self.restore();
        }
        let depth_shared = !self.depth_exclusive() && self.data().driver_mode;
        let untrusted = self.data().loaded_profile().is_some_and(|p| p.untrusted);
        Status { id: self.id.clone(), device: true, synapse, driver_mode: self.data().driver_mode, profile, profile_name, model, verified, analog, error, depth_shared, untrusted }
    }

    /// Reads the slots once per connect and loads the profile; returns its Normal press points.
    pub fn read_all(&mut self, progress: impl FnMut(usize, usize, Option<(u8, f32)>)) -> Result<Vec<(u8, f32)>, String> {
        if self.control.is_some() {
            if self.synapse {
                return Err(self.msg("backend.synapseRunning"));
            }
            self.sync(progress)?;
            self.restore();
            self.sync_engine();
        }
        let missing = self.msg("backend.noKeyboard");
        let p = self.data().loaded_profile().ok_or(missing)?;
        Ok(p.data.normal.iter().map(|(&k, r)| (k, mm(self.scale(), r.thr_low))).collect())
    }

    /// What each key does now; `None` when the app cannot show it.
    pub fn bindings(&self) -> BTreeMap<u8, Option<Action>> {
        let Some(p) = self.data().loaded_profile() else { return BTreeMap::new() };
        p.data.normal.iter().map(|(&k, r)| (k, binding::decode(r.fn_id, &r.fn_data))).collect()
    }

    pub fn hypershift(&self) -> Hypershift {
        let Some(p) = self.data().loaded_profile() else { return Hypershift::default() };
        let layer = &p.data.hypershift;
        Hypershift {
            values: layer.iter().map(|(&k, r)| (k, mm(self.scale(), r.thr_low))).collect(),
            bindings: layer.iter().map(|(&k, r)| (k, binding::decode(r.fn_id, &r.fn_data))).collect(),
            unsaved: profiles::unsaved_hypershift(p, &self.data().slots),
        }
    }

    /// Keys whose press point and binding differ from the profile's slot.
    pub fn unsaved(&self) -> (Vec<u8>, Vec<u8>) {
        self.data().loaded_profile().map_or_else(Default::default, |p| profiles::unsaved(p, &self.data().slots))
    }

    pub fn rapid(&self) -> BTreeMap<u8, Rapid> {
        self.data().loaded_profile().map(|p| p.rapid.clone()).unwrap_or_default()
    }

    pub fn gamepad_config(&self) -> crate::gamepad::Config {
        self.data().loaded_profile().map(|p| p.gamepad.clone()).unwrap_or_default()
    }

    pub fn gamepad(&self) -> Arc<Mutex<crate::gamepad::Runtime>> {
        self.gamepad.clone()
    }

    pub fn gamepad_input(&self) -> crate::gamepad::Input {
        self.engine.as_ref().map(|e| e.gamepad_input()).unwrap_or_default()
    }

    pub fn toggle_gamepad(&mut self) -> Result<(u32, bool), String> {
        let profile = self.loaded().ok_or("No active profile")?;
        let mut config = self.gamepad_config();
        config.enabled = !config.enabled;
        let enabled = config.enabled;
        self.set_gamepad_config(profile, config)?;
        Ok((profile, enabled))
    }

    pub fn set_gamepad_config(&mut self, profile: u32, config: crate::gamepad::Config) -> Result<(), String> {
        if self.loaded() != Some(profile) {
            return Err("The active profile changed. Reload the gamepad editor.".into());
        }
        let spec = self.last_spec.or_else(|| devices::by_pid(self.data().pid)).ok_or_else(|| self.msg("backend.noKeyboard"))?;
        config.validate(spec.layout)?;
        let previous = self.gamepad_config();
        let requested = config.enabled;
        self.data_mut()?.loaded_mut().ok_or("No active profile")?.gamepad = config;
        if let Err(e) = self.save() {
            self.data_mut()?.loaded_mut().unwrap().gamepad = previous;
            self.publish();
            return Err(e);
        }
        self.gamepad_requested = requested;
        self.sync_engine();
        Ok(())
    }

    pub fn snap_tap(&self) -> SnapTap {
        self.data().loaded_profile().map(|p| p.snap_tap.clone()).unwrap_or_default()
    }

    pub fn continuous(&self) -> bool {
        self.data().loaded_profile().is_some_and(|p| p.continuous)
    }

    /// Fn+LShift: the engine has switched already; the profile follows so the window and the next start agree.
    pub fn set_snap_tap(&mut self, on: bool) -> Result<(), String> {
        let Some(p) = self.data_mut().ok().and_then(DeviceData::loaded_mut) else { return Ok(()) };
        p.snap_tap.enabled = on;
        self.save()
    }

    /// Id of the loaded profile.
    pub fn loaded(&self) -> Option<u32> {
        self.data().loaded
    }

    pub fn load_profile(&mut self, id: u32) -> Result<(), String> {
        if self.data().profile(id).is_none() {
            return Err(format!("no profile {id}"));
        }
        self.data_mut()?.loaded = Some(id);
        self.save()?;
        self.restore();
        self.sync_engine();
        Ok(())
    }

    /// Fn+Menu.
    pub fn next_profile(&mut self) {
        if let Some(id) = profiles::next(self.data()) {
            let _ = self.load_profile(id);
        }
    }

    /// The new profile is loaded at once, so the window can rename it in place.
    pub fn create_profile(&mut self) -> Result<(), String> {
        let name = profiles::free_name(self.data(), &self.msg("profiles.new"), profiles::numbered);
        let from = self.data().loaded.ok_or_else(|| self.msg("backend.noKeyboard"))?;
        let id = profiles::copy(self.data_mut()?, from, name).ok_or_else(|| self.msg("backend.noKeyboard"))?;
        self.load_profile(id)
    }

    pub fn duplicate_profile(&mut self, id: u32) -> Result<(), String> {
        let base = self.data().profile(id).map(|p| p.name.clone()).ok_or_else(|| format!("no profile {id}"))?;
        let lang = self.lang();
        let copy = |n: usize| match n {
            1 => i18n::tf(&lang, "profiles.copy", &[("name", "")]),
            n => i18n::tf(&lang, "profiles.copyN", &[("name", ""), ("n", &n.to_string())]),
        };
        let name = profiles::free_name(self.data(), &base, copy);
        profiles::copy(self.data_mut()?, id, name);
        self.save()
    }

    pub fn rename_profile(&mut self, id: u32, name: &str) -> Result<(), String> {
        let old = self.data().profile(id).map(|p| p.name.clone()).ok_or_else(|| format!("no profile {id}"))?;
        if slots::fit_name(name).is_empty() {
            return Err(self.msg("backend.emptyName"));
        }
        if slots::fit_name(name) == old {
            return Ok(());
        }
        if profiles::name_taken(self.data(), &slots::fit_name(name), Some(id)) {
            return Err(self.msg("backend.nameTaken"));
        }
        let slot = profiles::rename(self.data_mut()?, id, name).map_err(|e| e.to_string())?;
        let written = match slot {
            Some(k) => self.write_slot_name(id, k),
            None => Ok(()),
        };
        // The name must not outlive a failed slot write, or the next save would split the two.
        if let Err(e) = written.and_then(|()| self.save()) {
            if let Some(p) = self.data_mut()?.profile_mut(id) {
                p.name = old;
            }
            self.publish();
            return Err(e);
        }
        Ok(())
    }

    fn write_slot_name(&mut self, id: u32, slot: u8) -> Result<(), String> {
        if self.check_synapse() {
            return Err(self.msg("backend.synapseRunning"));
        }
        self.flashable()?;
        let new = self.data().profile(id).map(|p| p.name.clone()).unwrap_or_default();
        let (t, _) = self.keyboard()?;
        slots::write_name(t, slot, &new).map_err(|e| e.to_string())
    }

    /// Ops that change the flash list; every one of them may reload profile 0, `reloads` says it always does.
    fn slot_op(&mut self, reloads: bool, op: impl FnOnce(&Control, &mut DeviceData, u8) -> Result<u8, Error>) -> Result<(), String> {
        if self.check_synapse() {
            return Err(self.msg("backend.synapseRunning"));
        }
        self.flashable()?;
        let startup = self.startup.ok_or_else(|| self.msg("backend.noKeyboard"))?;
        let missing = self.msg("backend.noKeyboard");
        let Some((t, _)) = &self.control else { return Err(missing) };
        let data = &mut self.data;
        let after = match op(t, data, startup) {
            Ok(a) => a,
            Err(e) => {
                // A half-done `05:04`/`05:03` leaves the keyboard in an unknown state.
                self.synced = false;
                self.ram = None;
                return Err(e.to_string());
            }
        };
        if reloads || after != startup {
            self.ram = None;
        }
        self.startup = Some(after);
        self.save()?;
        self.restore();
        self.sync_engine();
        Ok(())
    }

    pub fn delete_profile(&mut self, id: u32) -> Result<(), String> {
        let slotted = self.data().profile(id).ok_or_else(|| format!("no profile {id}"))?.slot.is_some();
        if self.data().profiles.len() <= 1 {
            return Err(self.msg("backend.onlyProfile"));
        }
        if slotted && self.data().slots_used() <= 1 {
            return Err(self.msg("backend.lastSlot"));
        }
        if !slotted {
            let was_loaded = self.data().loaded == Some(id);
            profiles::remove(self.data_mut()?, id).map_err(|e| e.to_string())?;
            self.save()?;
            if was_loaded {
                self.restore();
                self.sync_engine();
            }
            return Ok(());
        }
        self.slot_op(false, |t, s, startup| {
            let after = profiles::free_slot(t, s, id, startup)?;
            profiles::remove(s, id)?;
            Ok(after)
        })
    }

    pub fn free_slot(&mut self, id: u32) -> Result<(), String> {
        if self.data().slots_used() <= 1 {
            return Err(self.msg("backend.lastSlot"));
        }
        self.slot_op(false, |t, s, startup| profiles::free_slot(t, s, id, startup))
    }

    /// One erase of the keyboard's settings page.
    pub fn set_startup(&mut self, id: u32) -> Result<(), String> {
        // `05:04` reloads profile 0 even when the slot was already the startup one.
        self.slot_op(true, |t, s, _| profiles::set_startup(t, s, id))
    }

    /// Before the app exits: Fn+Menu goes back to the loaded profile's own binding.
    pub fn shutdown(&mut self) {
        self.stop_engine();
        self.gamepad.lock().unwrap_or_else(|e| e.into_inner()).stop();
        if !self.hw_menu() || self.synapse {
            return;
        }
        self.menu = None;
        self.restore();
    }

    /// The text of a profile file; the window writes it where the user picked.
    pub fn export_profile(&self, profile: u32) -> Result<String, String> {
        let file = transfer::export(self.data(), profile).ok_or_else(|| self.msg("backend.noProfile"))?;
        crate::stored::to_text(&file)
    }

    /// Adds the profile to the list; it is neither loaded nor written until the user does that.
    pub fn import_profile(&mut self, text: &str) -> Result<transfer::Imported, String> {
        self.data_mut()?;
        let lang = self.lang();
        let got = transfer::parse(text).and_then(|f| transfer::import(&mut self.data, f));
        let got = got.map_err(|r| match r {
            transfer::Refused::Format => i18n::t(&lang, "backend.importFormat"),
            transfer::Refused::Broken(e) => i18n::tf(&lang, "backend.importBroken", &[("error", &e)]),
            transfer::Refused::UnknownModel(pid) => i18n::tf(&lang, "backend.importModel", &[("pid", &pid)]),
        })?;
        self.save()?;
        Ok(got)
    }

    pub fn profiles_view(&self) -> ProfilesView {
        profiles_view(self.data(), self.startup)
    }

    /// Applies press points and bindings of both layers to the loaded profile and profile 0 until
    /// the next replug, and Rapid Trigger and Snap Tap, which live only here.
    pub fn apply(
        &mut self,
        changes: &[(u8, f32)],
        rapid: &BTreeMap<u8, Rapid>,
        snap: Option<&SnapTap>,
        continuous: Option<bool>,
        bindings: &[(u8, Action)],
        hs: &HypershiftEdits,
    ) -> Result<Written, String> {
        if self.check_synapse() {
            return Err(self.msg("backend.synapseRunning"));
        }
        self.writable()?;
        let host = self.engine.is_some();
        let unwritten = self.msg("backend.macroUnwritten");
        let missing = self.msg("backend.noKeyboard");
        if self.data().loaded_profile().is_none() {
            return Err(missing);
        }
        let written = written_macros(self.data());
        // The firmware plays only bodies in its flash.
        if !host && hs.bindings.iter().any(|&(_, a)| matches!(a, Action::Macro { id, .. } if !written.contains(&id))) {
            return Err(unwritten.clone());
        }
        let mut layer = self.data().loaded_profile().map(|p| p.data.hypershift.clone()).unwrap_or_default();
        let (t, d) = self.keyboard()?;
        edit_layer(&d.analog, d.layout, &mut layer, hs)?;
        let bound: Vec<(u8, Outcome)> = if host {
            bindings.iter().map(|&(k, a)| (k, host_bound(k, a))).collect()
        } else {
            // The firmware plays only bodies in its flash.
            bindings
                .iter()
                .flat_map(|&(k, a)| match a {
                    Action::Macro { id, .. } if !written.contains(&id) => vec![(k, Outcome::Failed(Error::BadArgument(unwritten.clone())))],
                    _ => binding::apply(t, actuation::LIVE, &[(k, a)]),
                })
                .collect()
        };
        let results = actuation::apply(t, &d.analog, actuation::LIVE, changes);
        let Some(p) = self.data.loaded_mut() else { return Err(missing) };
        p.data.hypershift = layer;
        for (k, o) in &results {
            if let (Outcome::Ok(a) | Outcome::Unconfirmed(a), Some(r)) = (o, p.data.normal.get_mut(k)) {
                (r.thr_low, r.thr_high) = (a.threshold_low, a.threshold_high);
            }
        }
        for (k, o) in &bound {
            if let (Outcome::Ok(a) | Outcome::Unconfirmed(a), Some(r)) = (o, p.data.normal.get_mut(k)) {
                (r.fn_id, r.fn_data) = (a.fn_id, a.fn_data.clone());
            }
        }
        p.rapid.extend(rapid.iter().map(|(&k, &r)| (k, r)));
        if let Some(s) = snap {
            p.snap_tap = s.clone();
        }
        if let Some(c) = continuous {
            p.continuous = c;
        }
        if let Some(ram) = &mut self.ram {
            for (k, o) in &results {
                if let (Outcome::Ok(a) | Outcome::Unconfirmed(a), Some(r)) = (o, ram.normal.get_mut(k)) {
                    (r.thr_low, r.thr_high) = (a.threshold_low, a.threshold_high);
                }
            }
            // In driver mode this path does not write the Normal bindings to profile 0: the engine plays them.
            if !host {
                for (k, o) in &bound {
                    if let (Outcome::Ok(a) | Outcome::Unconfirmed(a), Some(r)) = (o, ram.normal.get_mut(k)) {
                        (r.fn_id, r.fn_data) = (a.fn_id, a.fn_data.clone());
                    }
                }
                // A Normal write to profile 0 overwrote the key's Hypershift, Fn+Menu's code among them.
                for (k, _) in results.iter().chain(&bound) {
                    if let Some(h) = ram.hypershift.get_mut(k) {
                        h.fn_id = UNKNOWN_FN;
                    }
                }
            }
        }
        self.save()?;
        // The Hypershift layer reaches profile 0 only through `restore`, its press points in driver mode too.
        if (!host && !(results.is_empty() && bound.is_empty())) || !hs.is_empty() {
            self.restore();
        } else if !rapid.is_empty() || snap.is_some() || continuous.is_some() {
            self.sync_firmware_rapid().map_err(|e| e.to_string())?;
        }
        self.sync_engine();
        Ok(self.written(results, bound))
    }

    /// Applies the edits, then writes the loaded profile to its slot.
    pub fn apply_and_write(&mut self, edits: &[(u8, f32)], bind_edits: &[(u8, Action)], hs: &HypershiftEdits) -> Result<Written, String> {
        let applied = if edits.is_empty() && bind_edits.is_empty() && hs.is_empty() {
            self.written(Vec::new(), Vec::new())
        } else {
            self.apply(edits, &BTreeMap::new(), None, None, bind_edits, hs)?
        };
        let id = self.data().loaded.ok_or_else(|| self.msg("backend.noKeyboard"))?;
        self.write_profile(id)?;
        Ok(Written { results: applied.results, bindings: applied.bindings, ..self.written(Vec::new(), Vec::new()) })
    }

    /// Writes the profile to its slot, a free one if it has none; backs each slot up before its first write.
    pub fn write_profile(&mut self, id: u32) -> Result<(), String> {
        if self.check_synapse() {
            return Err(self.msg("backend.synapseRunning"));
        }
        self.flashable()?;
        if self.data().profile(id).is_some_and(|p| p.slot.is_none()) && self.data().slots_used() >= slots::MAX_SLOTS as usize {
            return Err(self.msg("backend.noFreeSlot"));
        }
        let keys = editable_keys(self.keyboard()?.1.layout);
        let bound: Vec<(u8, Action)> = self
            .data()
            .profile(id)
            .map(|p| p.data.normal.iter().chain(&p.data.hypershift).filter_map(|(&k, r)| Some((k, binding::decode(r.fn_id, &r.fn_data)?))).collect())
            .unwrap_or_default();
        let bodies = bodies_to_write(self.data(), &bound);
        let slot = self.data().profile(id).and_then(|p| p.slot);
        let missing = self.msg("backend.noKeyboard");
        self.ensure_connected();
        // Field borrows, not `keyboard()`: the slot write needs `self.data` mutably at the same time.
        let Some((t, d)) = &self.control else { return Err(missing) };
        let data = &mut self.data;
        if let Some(k) = slot.filter(|k| !self.backed_up.contains(k)) {
            let all = actuation::read_all(t, k, &keys, |_, _| {}).map_err(|e| e.to_string())?;
            write_backup(&actuation::format_backup(k, &all))?;
            self.backed_up.insert(k);
        }
        for (mid, body) in &bodies {
            macros::write(t, *mid, body).map_err(|e| e.to_string())?;
        }
        let k = profiles::write_slot(t, d, data, id, &keys).map_err(|e| e.to_string())?;
        for (mid, _) in bodies {
            if let Some(m) = data.macros.get_mut(&mid) {
                m.written = true;
            }
        }
        // The firmware copies a write to the startup slot into profile 0, whichever profile it was.
        if Some(k) == self.startup {
            self.ram = None;
            self.restore();
        }
        self.save()
    }

    /// Settles a profile read from the keyboard: `accept` runs it as read; otherwise its remaps,
    /// mouse buttons and macros give way to the keys themselves, also in its slot.
    pub fn trust_profile(&mut self, id: u32, accept: bool) -> Result<(), String> {
        let missing = format!("no profile {id}");
        let p = self.data().profile(id).ok_or(missing)?;
        if !p.untrusted {
            return Ok(());
        }
        // The slot keeps what was read until it is written, so without the keyboard the profile
        // stays as it is: remaps restrained, flag up.
        if !accept && p.slot.is_some() && self.connect().is_none() {
            return Err(self.msg("backend.noKeyboard"));
        }
        let p = self.data_mut()?.profiles.iter_mut().find(|p| p.id == id).expect("looked up above");
        let slot = p.slot;
        if !accept {
            p.data = distrust::restrained(&p.data);
        }
        self.save()?;
        if !accept && slot.is_some() {
            self.write_profile(id)?;
        }
        if let Some(p) = self.data_mut()?.profiles.iter_mut().find(|p| p.id == id) {
            p.untrusted = false;
        }
        self.save()?;
        if self.data().loaded == Some(id) {
            self.restore();
        }
        self.sync_engine();
        Ok(())
    }

    fn written(&self, results: Vec<(u8, Outcome)>, bindings: Vec<(u8, Outcome)>) -> Written {
        let (unsaved, unsaved_bindings) = self.unsaved();
        Written { results, unsaved, bindings, unsaved_bindings, hypershift: self.hypershift(), scale: self.scale() }
    }

    pub fn lighting_state(&mut self) -> Result<LightingState, String> {
        let dynamic_lighting = dynamic_lighting::enabled();
        self.ensure_connected();
        let p = self.data().loaded_profile();
        let saved = p.and_then(|p| p.slot).and_then(|k| self.data().slots.get(&k)).and_then(|s| s.look.clone());
        let applied = p.and_then(|p| p.data.look.clone());
        Ok(LightingState {
            effects: self.last_spec.map(lighting::effect_infos).unwrap_or_default(),
            applied: match self.last_spec {
                Some(d) => usable(d, applied),
                None => applied,
            },
            saved,
            dynamic_lighting,
            delegated: self.lighting_delegated,
            custom: p.and_then(|p| p.custom.clone()),
        })
    }

    pub fn lighting_preview(&mut self, look: &Look) -> Result<(), String> {
        if self.synapse {
            return Err(self.msg("backend.synapseRunning"));
        }
        self.writable()?;
        self.previewed = true;
        let (t, d) = self.keyboard()?;
        lighting::set_look(t, d, Store::Temporary, look).map_err(|e| e.to_string())
    }

    /// Brings back the look the lighting tab reverts to, once the window has dropped its preview.
    pub fn drop_preview(&mut self) -> Result<(), String> {
        if !std::mem::take(&mut self.previewed) {
            return Ok(());
        }
        let state = self.lighting_state()?;
        let Some(look) = state.applied.or(state.saved) else { return Ok(()) };
        self.writable()?;
        let (t, d) = self.keyboard()?;
        lighting::set_look(t, d, Store::Temporary, &look).map_err(|e| e.to_string())
    }

    /// Remembers the look in the loaded profile; without a keyboard it is shown on the next connect.
    pub fn lighting_apply(&mut self, look: Look) -> Result<(), String> {
        if self.synapse {
            return Err(self.msg("backend.synapseRunning"));
        }
        let missing = self.msg("backend.noKeyboard");
        if self.data().loaded_profile().is_none() {
            return Err(missing);
        }
        self.previewed = false;
        if self.connect().is_some() {
            self.writable()?;
        }
        if let Some((t, d)) = self.connect() {
            lighting::set_look(t, d, Store::Temporary, &look).map_err(|e| e.to_string())?;
        }
        if let Some(r) = &mut self.ram {
            r.look = Some(look.clone());
        }
        let p = self.data.loaded_mut().ok_or(missing)?;
        if look.effect.name == lighting::CUSTOM {
            p.custom = look.effect.colors.clone();
        }
        p.data.look = Some(look);
        self.save()
    }

    /// Writes the look into the profile's slot.
    pub fn lighting_write(&mut self, look: Look) -> Result<(), String> {
        if look.effect.name == lighting::CUSTOM {
            return Err(self.msg("backend.customNotSaved"));
        }
        self.lighting_apply(look)?;
        let id = self.data().loaded.ok_or_else(|| self.msg("backend.noKeyboard"))?;
        self.write_profile(id)
    }

    /// Fresh check before a write, honouring `watch_synapse`.
    fn check_synapse(&mut self) -> bool {
        let watch = settings::lock(&self.shared).watch_synapse;
        self.synapse = watch && synapse_running();
        self.synapse
    }

    /// The model's name, or the id before any model was seen.
    pub fn name(&self) -> String {
        self.last_spec.map_or_else(|| self.id.clone().unwrap_or_default(), |d| d.name.clone())
    }

    pub fn log(&self) -> &Arc<Log> {
        &self.log
    }

    /// Sends a console command as typed; the answer is its log entry, refused or not.
    pub fn dev_exchange(&mut self, cmd: Command, size: u8, args: &[u8]) -> Result<Entry, String> {
        let (t, _) = self.keyboard()?;
        let r = exchange(t, cmd, size, args);
        let answer = match self.log.last() {
            Some(e) if e.cmd == cmd.to_string() => Ok(e),
            _ => Err(r.err().map(|e| e.to_string()).unwrap_or_default()),
        };
        // A refused or timed-out write may still have landed, so the cache is dropped either way.
        if cmd.id & 0x80 == 0 {
            let f = forget(&cmd.to_string(), args, self.startup, &mut self.ram, &mut self.data);
            if f.resync {
                self.synced = false;
                if !self.synapse {
                    self.reload();
                }
            }
            if f.saved {
                // The write already happened; a failed save must not replace its answer.
                let _ = self.save();
            }
        }
        answer
    }

    /// Hands the lamps to Windows Dynamic Lighting, or takes them back for the keyboard's own
    /// effect; Windows may claim them again while Dynamic Lighting stays on for this device.
    pub fn set_lighting_delegated(&mut self, on: bool) -> Result<(), String> {
        self.writable()?;
        let d = self.keyboard()?.1;
        let unit = self.unit.as_ref().ok_or_else(|| self.msg("backend.noKeyboard"))?;
        let r = hid::set_autonomous(&self.api, unit, !on);
        self.log.note("LampArray autonomous", &[u8::from(!on)], r.as_ref().err().map(ToString::to_string));
        r.map_err(|e| e.to_string())?;
        self.lighting_delegated = on;
        if !on && let (Some((t, _)), Some(look)) = (&self.control, self.data().loaded_profile().and_then(|p| p.data.look.as_ref())) {
            lighting::set_look(t, d, Store::Temporary, look).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    /// Switches between hardware and driver mode; stays in hardware mode if the engine cannot start.
    pub fn set_driver_mode(&mut self, on: bool) -> Result<(), String> {
        if self.synapse {
            return Err(self.msg("backend.synapseRunning"));
        }
        if on {
            self.writable()?;
        }
        self.data_mut()?.driver_mode = on;
        self.sync_engine();
        if on && self.engine.is_none() {
            self.data_mut()?.driver_mode = false;
            return Err(self.restore_error.take().unwrap_or_else(|| self.msg("backend.noKeyboard")));
        }
        self.save()
    }

    /// Falls back to hardware mode while the focused window cannot take injected keys.
    pub fn set_input_blocked(&mut self, blocked: bool) {
        if self.blocked != blocked {
            self.blocked = blocked;
            self.sync_engine();
        }
    }

    /// Types only what the keys are while `on`; see `Backend::set_plain`.
    pub fn set_plain(&mut self) {
        if let Some(e) = &self.engine {
            e.set_plain(crate::device::plain());
        }
        self.sync_engine();
    }

    /// Brings the engine in line with `set_parked`.
    pub fn park_changed(&mut self) {
        self.sync_engine();
    }

    /// The engine claimed the virtual keyboard or let it go; returns whether it types through it.
    pub fn keyboard_driver_changed(&mut self) -> bool {
        if self.blocked {
            self.sync_engine();
        }
        self.engine.as_ref().is_some_and(|e| e.alive() && e.driver())
    }

    /// Typed keys would be dropped: the focused window refuses `SendInput` and no virtual keyboard
    /// types, or is about to, instead.
    fn input_blocked(&self) -> bool {
        if !self.blocked {
            return false;
        }
        match &self.engine {
            Some(e) if e.alive() => !(e.driver() || e.claiming()),
            _ => !crate::hidout::usable(),
        }
    }

    /// Runs the engine, and driver mode with it, while the app is in driver mode, Synapse is away
    /// and injected keys reach the focused window.
    fn sync_engine(&mut self) {
        if self.engine.as_ref().is_some_and(|e| !e.alive()) {
            self.engine = None;
        }
        if parked() || self.synapse || self.input_blocked() || !self.data().driver_mode || !self.may_write() || !depth_allowed(self.depth_exclusive(), plain()) {
            self.stop_engine();
            return;
        }
        let Some(p) = self.data().loaded_profile() else { return };
        let thresholds = p.data.normal.iter().map(|(&k, r)| (k, r.thr_low)).collect();
        let mut cfg = engine_config(self.scale(), &thresholds, &self.bindings(), &p.data.hypershift, &p.rapid, &p.snap_tap, engine::repeat_timing());
        cfg.macros = self.data().macros.iter().map(|(&id, m)| (id, m.events.clone())).collect();
        if p.untrusted {
            distrust::restrain(&mut cfg);
        }
        let (profile, gamepad) = (p.id, p.gamepad.clone());
        let request = std::mem::take(&mut self.gamepad_requested);
        if let Some(e) = &self.engine {
            e.set_config(cfg, profile, gamepad, request);
            return;
        }
        let Some(sink) = self.sink.clone() else { return };
        let (t, _) = self.control.as_ref().unwrap();
        // Readers first: if they cannot open, the keyboard never leaves hardware mode.
        let depth = self.depth.clone().ok_or_else(|| self.msg("backend.depthUnavailable"));
        let started = depth
            .and_then(|depth| EngineHandle::start(&self.api, self.unit.as_ref().unwrap(), depth, cfg, sink, (profile, gamepad, request), self.gamepad.clone()))
            .and_then(|h| control::set_driver_mode(t).map(|()| h).map_err(|e| e.to_string()));
        match started {
            Ok(h) => {
                self.engine = Some(h);
                self.ram = None;
                // The V3 Pro makes slot 1 the startup one on entering driver mode.
                self.startup = control::active_profile(t).ok().or(self.startup);
                // A new engine starts with game mode off.
                let _ = control::set_led(t, control::LED_GAME, false, false);
                self.restore();
            }
            Err(e) => {
                // A pad opened for this engine has nobody to feed it; the retry opens it again.
                self.gamepad.lock().unwrap_or_else(|e| e.into_inner()).stop();
                self.gamepad_requested |= request;
                self.restore_error = Some(i18n::tf(&self.lang(), "backend.engine", &[("error", &e)]));
                wake::retry();
            }
        }
    }

    /// Whether nobody else can read the depth reports: the device holds them exclusively.
    fn depth_exclusive(&self) -> bool {
        self.depth.as_ref().is_some_and(|d| d.share() == hid::Share::Exclusive)
    }

    /// Holds the depth collection while connected and Synapse is away, which may want it.
    /// Held shared, it is let go and opened again while no engine reads it, in case whoever
    /// else had it is gone.
    fn hold_depth(&mut self) {
        if self.control.is_none() || self.synapse {
            self.depth = None;
            return;
        }
        if self.engine.is_some() || self.depth_exclusive() {
            return;
        }
        self.depth = None;
        let Some(unit) = &self.unit else { return };
        match engine::open_depth(&self.api, unit) {
            Ok(d) => self.depth = Some(Arc::new(d)),
            Err(e) => self.log.note("depth collection", &[], Some(e)),
        }
    }

    /// Run often between watcher steps. Where another process may switch the keyboard to
    /// driver mode and read the depth (this device does not hold it exclusively, or the
    /// context is privileged), driver mode without our engine goes back to hardware mode at
    /// once. An engine reading shared depth stops as soon as the watcher sees a privileged
    /// context.
    pub fn guard_mode(&mut self) {
        let Some((t, _)) = &self.control else { return };
        if self.synapse {
            return;
        }
        if self.engine.is_some() {
            if !depth_allowed(self.depth_exclusive(), plain()) {
                self.stop_engine();
                wake::wake();
            }
            return;
        }
        if !guard_needed(t.inner().share(), self.depth_exclusive(), privileged()) {
            return;
        }
        if self.poll_mode() == Some(control::MODE_DRIVER) {
            let Some((t, _)) = &self.control else { return };
            let back = control::set_hardware_mode(t);
            self.log.note("driver mode not ours, hardware mode", &[], back.as_ref().err().map(ToString::to_string));
            self.ram = None;
            // The next step loads the profile again: the firmware drops it on a mode switch.
            wake::wake();
        }
    }

    /// Stops the engine and hands typing back to the firmware, unless Synapse owns the keyboard now.
    pub fn stop_engine(&mut self) {
        if parked() || !self.blocked || !self.gamepad_config().enabled || self.synapse || !self.data().driver_mode || !self.may_write() {
            self.gamepad.lock().unwrap_or_else(|e| e.into_inner()).stop();
        }
        let Some(engine) = self.engine.take() else { return };
        // Held keys go up for good: the firmware presses a key only when it crosses the press point,
        // so one held across the switch stays up until pressed again. The readers take up to a read
        // timeout to exit, so the firmware types meanwhile.
        engine.halt();
        if !self.synapse
            && let Some((t, _)) = &self.control
            && control::set_hardware_mode(t).is_ok()
        {
            self.ram = None;
            let _ = control::set_led(t, control::LED_GAME, false, false);
            self.restore();
        }
    }

    /// The library and the free flash; `None` without a keyboard to ask.
    pub fn macros(&mut self) -> MacroState {
        let free = match (self.synapse, self.connect()) {
            (false, Some((t, _))) => macros::free(t).ok(),
            _ => None,
        };
        MacroState { macros: self.data().macros.clone(), free }
    }

    /// Stores a macro in the library, a new one under a fresh id; the engine plays it at once.
    pub fn set_macro(&mut self, id: Option<u16>, name: String, events: Vec<Event>) -> Result<u16, String> {
        if macros::encode(&events).is_none() {
            return Err(format!("cannot encode {events:?}"));
        }
        let id = id.unwrap_or_else(|| next_macro_id(&self.data().macros));
        let written = self.data().macros.get(&id).is_some_and(|m| m.written && m.events == events);
        self.data_mut()?.macros.insert(id, Macro { name, events, written });
        self.save()?;
        self.sync_engine();
        Ok(id)
    }

    /// Puts the body into the keyboard's flash, replacing the one written before.
    pub fn write_macro(&mut self, id: u16) -> Result<(), String> {
        if self.check_synapse() {
            return Err(self.msg("backend.synapseRunning"));
        }
        self.flashable()?;
        let body = self.data().macros.get(&id).and_then(|m| macros::encode(&m.events)).ok_or_else(|| format!("no macro {id}"))?;
        let (t, _) = self.keyboard()?;
        macros::write(t, id, &body).map_err(|e| e.to_string())?;
        if let Some(m) = self.data_mut()?.macros.get_mut(&id) {
            m.written = true;
        }
        self.save()
    }

    /// Removes the macro from the library and its body from the flash.
    pub fn delete_macro(&mut self, id: u16) -> Result<(), String> {
        if self.data().macros.get(&id).is_some_and(|m| m.written) {
            if self.check_synapse() {
                return Err(self.msg("backend.synapseRunning"));
            }
            self.flashable()?;
            let (t, _) = self.keyboard()?;
            macros::delete(t, id).map_err(|e| e.to_string())?;
        }
        self.data_mut()?.macros.remove(&id);
        self.save()?;
        self.sync_engine();
        Ok(())
    }

    /// Fn+F11/F12 in driver mode; the firmware's own step is about a tenth.
    pub fn set_led(&mut self, led: u8, on: bool, blink: bool) {
        if let Some((t, _)) = self.connect() {
            let _ = control::set_led(t, led, on, blink);
        }
    }

    pub fn step_brightness(&mut self, up: bool) {
        let applied = self.data().loaded_profile().and_then(|p| p.data.look.as_ref()).map(|l| l.brightness);
        let Some((t, d)) = self.connect() else { return };
        let current = match applied {
            Some(b) => b,
            None => match lighting::get_look(t, d, Store::Temporary) {
                Ok(Some(l)) => l.brightness,
                _ => return,
            },
        };
        let value = if up { current.saturating_add(26) } else { current.saturating_sub(26) };
        let shown = lighting::set_brightness(t, d, Store::Temporary, value).is_ok();
        if shown && let Some(look) = self.data_mut().ok().and_then(DeviceData::loaded_mut).and_then(|p| p.data.look.as_mut()) {
            look.brightness = value;
            let _ = self.save();
        }
    }
}

/// What the window lists of a keyboard's profiles; works without a connection.
pub fn profiles_view(d: &DeviceData, startup: Option<u8>) -> ProfilesView {
    let profiles = d.profiles.iter().map(|p| ProfileView { id: p.id, name: p.name.clone(), slot: p.slot, unsaved: profiles::is_unsaved(p, &d.slots) }).collect();
    ProfilesView { profiles, loaded: d.loaded, startup, free_slot: d.slots_used() < slots::MAX_SLOTS as usize }
}

/// Press point in the UI's 0.1 mm steps.
pub fn mm(scale: &Analog, threshold: u8) -> f32 {
    (scale.mm(threshold) * 10.0).round() / 10.0
}

/// The one pair a firmware Snap Tap runs: the first group's first two keys, under the rule it follows.
fn firmware_pair(s: &SnapTap) -> Option<(u8, u8)> {
    match s.groups.first().filter(|_| s.enabled).map(|g| (g.rule, g.keys.as_slice())) {
        Some((SnapRule::Last, &[a, b, ..])) => Some((a, b)),
        _ => None,
    }
}

fn written_macros(s: &DeviceData) -> Vec<u16> {
    s.macros.iter().filter(|(_, m)| m.written).map(|(&id, _)| id).collect()
}

/// Library macros the bindings play that the flash does not hold yet.
fn bodies_to_write(s: &DeviceData, bindings: &[(u8, Action)]) -> Vec<(u16, Vec<u8>)> {
    let mut ids: Vec<u16> = bindings.iter().filter_map(|&(_, a)| if let Action::Macro { id, .. } = a { Some(id) } else { None }).collect();
    ids.sort_unstable();
    ids.dedup();
    ids.into_iter()
        .filter_map(|id| s.macros.get(&id).filter(|m| !m.written).and_then(|m| Some((id, macros::encode(&m.events)?))))
        .collect()
}

/// Ids from `0x8000` up, away from the small ones Synapse is likely to take.
pub(crate) fn next_macro_id(library: &BTreeMap<u16, Macro>) -> u16 {
    library.keys().next_back().map_or(0x8000, |&id| id.max(0x7FFF) + 1)
}

/// Driver mode: nothing goes to the keyboard, the engine takes the binding as it is.
fn host_bound(key: u8, a: Action) -> Outcome {
    match binding::encode(a) {
        Some((fn_id, fn_data)) => Outcome::Ok(KeyAssignment { profile: actuation::LIVE, key, layer: 0, threshold_low: 0, threshold_high: 0, fn_id, fn_data }),
        None => Outcome::Failed(Error::BadArgument(format!("cannot bind {a:?}"))),
    }
}

/// Applies `hs` to a copy of the layer; refused whole, so nothing is written on a bad request.
fn edit_layer(scale: &Analog, board: Board, layer: &mut BTreeMap<u8, RawKey>, hs: &HypershiftEdits) -> Result<(), String> {
    let editable = editable_keys(board);
    if let Some(k) = hs.values.iter().map(|v| v.0).chain(hs.bindings.iter().map(|b| b.0)).find(|k| !editable.contains(k)) {
        return Err(format!("key {k} is not editable"));
    }
    for &(k, mm) in &hs.values {
        let thr = actuation::threshold(scale, mm).map_err(|e| e.to_string())?;
        layer.get_mut(&k).ok_or_else(|| format!("no key {k}"))?.thr_low = thr;
    }
    for &(k, a) in &hs.bindings {
        let (fn_id, fn_data) = binding::encode(a).ok_or_else(|| format!("cannot bind {a:?}"))?;
        let r = layer.get_mut(&k).ok_or_else(|| format!("no key {k}"))?;
        (r.fn_id, r.fn_data) = (fn_id, fn_data);
    }
    // A clash the profile already holds must not block edits that do not touch it.
    for &(_, a) in &hs.bindings {
        let same = layer.values().filter(|r| binding::decode(r.fn_id, &r.fn_data) == Some(a)).count();
        if let (Action::System { action }, true) = (a, same > 1 && binding::clash([a, a]).is_some()) {
            return Err(format!("{action:?} is bound to more than one key"));
        }
    }
    Ok(())
}

fn editable_keys(board: Board) -> Vec<u8> {
    layout::keys(board).into_iter().filter(|k| k.editable).map(|k| k.key).collect()
}

fn write_backup(text: &str) -> Result<(), String> {
    let dir = settings::dir().ok_or("APPDATA is not set")?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    std::fs::write(dir.join(format!("backup-{secs}.txt")), text).map_err(|e| e.to_string())
}

/// Synapse leaves the keyboard in driver mode, where it types nothing on its own.
/// Take it back only right after confirming Synapse is gone, never on a stale answer:
/// otherwise we would fight a Synapse that has just started. Our own engine keeps it.
fn should_release_driver_mode(synapse: bool, mode: Option<u8>, engine: bool) -> bool {
    !synapse && !engine && mode == Some(control::MODE_DRIVER)
}

/// Whether the control interface must be opened again after Synapse came or went: Synapse
/// cannot open one held exclusively, and once it is gone a shared one may become exclusive.
fn reopen_control(share: hid::Share, synapse: bool) -> bool {
    (share == hid::Share::Exclusive) == synapse
}

/// Whether driver mode without our engine must be undone at once: another process can switch
/// modes through a shared control interface, and then read depth we do not hold exclusively,
/// or, in a privileged context, anything a mistake would expose.
fn guard_needed(control: hid::Share, depth_exclusive: bool, privileged: bool) -> bool {
    control == hid::Share::Shared && (!depth_exclusive || privileged)
}

/// Depth another process can read alongside is a keylogger in a privileged context, so the
/// keyboard types there in hardware mode, where it reports no depth.
fn depth_allowed(exclusive: bool, privileged: bool) -> bool {
    exclusive || !privileged
}

fn engine_config(
    scale: &Analog,
    thresholds: &BTreeMap<u8, u8>,
    bindings: &BTreeMap<u8, Option<Action>>,
    fn_layer: &BTreeMap<u8, RawKey>,
    rapid: &BTreeMap<u8, Rapid>,
    snap: &SnapTap,
    (repeat_delay, repeat_interval): (Duration, Duration),
) -> Config {
    let mut c = Config { act: [0; 256], fn_act: [0; 256], rapid: [None; 256], bind: [None; 256], fn_bind: [None; 256], repeat_delay, repeat_interval, macros: BTreeMap::new(), snap: snap.groups.clone(), snap_on: snap.enabled, margin: scale.units(0.1) };
    for (&k, &thr) in thresholds {
        c.act[k as usize] = thr;
    }
    for (&k, &a) in bindings {
        c.bind[k as usize] = a;
    }
    for (&k, r) in fn_layer {
        c.fn_act[k as usize] = r.thr_low;
        c.fn_bind[k as usize] = binding::decode(r.fn_id, &r.fn_data);
    }
    for (&k, r) in rapid.iter().filter(|(_, r)| r.enabled) {
        c.rapid[k as usize] = Some(Trigger { press: scale.units(r.press), release: scale.units(r.release), continuous: r.continuous });
    }
    c
}

static SEND_INPUT: AtomicBool = AtomicBool::new(true);

/// Whether keys may be typed with `SendInput` while the virtual keyboard is not in use. A
/// service has no user's desktop to type into, so its keyboards fall back to the firmware.
/// Set before the first keyboard is met.
pub fn set_send_input(allowed: bool) {
    SEND_INPUT.store(allowed, Ordering::Relaxed);
    BLOCKED.store(!allowed, Ordering::Relaxed);
}

/// Whether keyboards met from now on start without `SendInput` working; a service types through
/// its tray helper and sets this as the helper's state changes.
static BLOCKED: AtomicBool = AtomicBool::new(false);

pub(crate) fn set_blocked(blocked: bool) {
    BLOCKED.store(blocked, Ordering::Relaxed);
}

static PLAIN: AtomicBool = AtomicBool::new(false);

pub(crate) fn set_plain(on: bool) {
    PLAIN.store(on, Ordering::Relaxed);
}

/// The service's settled view that the context is privileged, without the moments after a
/// scene change that `plain` adds; those come too often to start and stop engines on.
fn privileged() -> bool {
    PLAIN.load(Ordering::Relaxed)
}

type Guard = Box<dyn Fn() -> bool + Send + Sync>;

static GUARD: std::sync::OnceLock<Guard> = std::sync::OnceLock::new();

pub(crate) fn plain_while(guard: impl Fn() -> bool + Send + Sync + 'static) {
    let _ = GUARD.set(Box::new(guard));
}

/// Whether engines type only what the keys are now.
pub(crate) fn plain() -> bool {
    PLAIN.load(Ordering::Relaxed) || GUARD.get().is_some_and(|guard| guard())
}

pub fn send_input_allowed() -> bool {
    SEND_INPUT.load(Ordering::Relaxed)
}

static PARKED: AtomicBool = AtomicBool::new(false);

/// Keeps every keyboard in hardware mode, its pad off, while nobody is logged on at the console;
/// returns whether that changed.
pub fn set_parked(parked: bool) -> bool {
    PARKED.swap(parked, Ordering::Relaxed) != parked
}

fn parked() -> bool {
    PARKED.load(Ordering::Relaxed)
}

/// How long a dying process waits for its keyboards to go back to hardware mode.
const RELEASE_WAIT: Duration = Duration::from_secs(2);

/// Last resort when the process is going down: a keyboard left in driver mode types nothing.
/// On a thread of its own, so a feature request that hangs does not hold the exit up.
pub fn release_keyboard() {
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        // An interface this process holds exclusively cannot be opened again; a shared one may
        // still be, below, if the registry stayed busy.
        hid::with_open_controls(|t| {
            let _ = control::set_hardware_mode(t);
        });
        if let Ok(api) = HidApi::new() {
            for unit in hid::units(&api) {
                if let Ok(t) = hid::open_control(&api, &unit, hid::Share::Shared) {
                    let _ = control::set_hardware_mode(&t);
                }
            }
        }
        let _ = done.send(());
    });
    let _ = finished.recv_timeout(RELEASE_WAIT);
}

/// Settings from an older description may name effects that no longer exist.
fn usable(d: &DeviceSpec, look: Option<Look>) -> Option<Look> {
    look.filter(|l| lighting::encode(d, &l.effect).is_ok())
}

/// Synapse by its signature, not its name: the service lets go of the keyboard's control
/// interface for it, and a process that only borrows the name must not get it. A failed
/// snapshot counts as "running": writing while Synapse is alive gets overwritten.
pub fn synapse_running() -> bool {
    crate::sys::razer_process_running("RazerAppEngine.exe").unwrap_or(true)
}

/// What `forget` found stale: `saved` when the settings changed, `resync` when the slots must be read again.
#[derive(Default)]
struct Forgot {
    saved: bool,
    resync: bool,
}

/// Drops what a console write made stale, so the next load or save writes it again.
fn forget(cmd: &str, args: &[u8], startup: Option<u8>, ram: &mut Option<Snapshot>, s: &mut DeviceData) -> Forgot {
    let arg = |i| args.get(i).copied().unwrap_or(0);
    fn snap<'a>(ram: &'a mut Option<Snapshot>, s: &'a mut DeviceData, k: u8) -> Option<&'a mut Snapshot> {
        if k == actuation::LIVE { ram.as_mut() } else { s.slots.get_mut(&k) }
    }
    let mut f = Forgot::default();
    // The firmware copies a write to the startup slot into profile 0.
    if matches!(cmd, "02:12" | "0F:02" | "0F:03" | "0F:04") && Some(arg(0)) == startup {
        *ram = None;
    }
    match cmd {
        "02:12" => {
            let (slot, key, layer) = (arg(0), arg(1), arg(2));
            f.saved = slot != actuation::LIVE;
            let Some(snap) = snap(ram, s, slot) else { return f };
            // A Normal write to profile 0 overwrites the key's Hypershift too.
            let hypershift = layer == analog::Layer::Hypershift as u8 || slot == actuation::LIVE;
            let normal = (layer == analog::Layer::Normal as u8).then_some(&mut snap.normal);
            for layer in normal.into_iter().chain(hypershift.then_some(&mut snap.hypershift)) {
                if let Some(r) = layer.get_mut(&key) {
                    r.fn_id = UNKNOWN_FN;
                }
            }
        }
        "0F:02" | "0F:03" | "0F:04" => {
            f.saved = arg(0) != actuation::LIVE;
            if let Some(snap) = snap(ram, s, arg(0)) {
                snap.look = None;
            }
        }
        "06:08" | "06:09" | "06:03" => {
            if let Some(m) = s.macros.get_mut(&u16::from_be_bytes([arg(0), arg(1)])) {
                m.written = false;
                f.saved = true;
            }
        }
        // The firmware reloads profile 0 from the startup slot.
        "00:04" => *ram = None,
        "05:02" | "05:03" | "05:04" => {
            *ram = None;
            f.resync = true;
        }
        _ => {}
    }
    f
}

#[cfg(test)]
mod tests {
    use razer_core::binding::System;
    use razer_core::lighting::Effect;
    use razer_core::rapid::{SnapGroup, SnapRule};
    use std::sync::Mutex;
    use super::*;
    use crate::settings::{Profile, Settings};

    fn v2() -> &'static Analog {
        &devices::by_pid(0x0266).unwrap().analog
    }

    fn plain(k: u8) -> RawKey {
        RawKey { thr_low: 0, thr_high: 0, fn_id: 0x02, fn_data: vec![0, k] }
    }

    #[test]
    fn gamepad_shortcut_toggles_the_saved_state_and_keeps_bindings() {
        let shared: Shared = Default::default();
        let config = crate::gamepad::Config { enabled: true, bindings: [("a".into(), 18)].into(), ..Default::default() };
        let data = DeviceData { pid: 0x0266, loaded: Some(1), profiles: vec![Profile { id: 1, gamepad: config.clone(), ..Default::default() }], ..Default::default() };
        settings::lock(&shared).devices.insert("K".into(), data);
        let mut d = Device::new(shared.clone()).unwrap();
        d.offline("K");
        assert_eq!(d.toggle_gamepad().unwrap(), (1, false));
        assert!(!settings::lock(&shared).devices["K"].profile(1).unwrap().gamepad.enabled);
        assert_eq!(d.toggle_gamepad().unwrap(), (1, true));
        assert_eq!(d.gamepad_config(), config);
        assert_eq!(settings::lock(&shared).devices["K"].profile(1).unwrap().gamepad, config);
    }

    #[test]
    fn a_profile_read_from_the_keyboard_runs_only_once_settled() {
        const A: u8 = 31;
        let (fn_id, fn_data) = binding::encode(Action::Key { key: 50, mods: 0x04 }).unwrap();
        let mut snap = Snapshot::default();
        snap.normal.insert(A, RawKey { thr_low: 40, thr_high: 0, fn_id, fn_data });
        let shared: Shared = Default::default();
        let mut data = DeviceData { pid: 0x0266, loaded: Some(1), ..Default::default() };
        for id in [1, 2] {
            data.profiles.push(Profile { id, data: snap.clone(), untrusted: true, ..Default::default() });
        }
        settings::lock(&shared).devices.insert("K".into(), data);
        let mut d = Device::new(shared.clone()).unwrap();
        d.offline("K");

        d.trust_profile(1, true).unwrap();
        let accepted = d.data().profile(1).unwrap();
        assert!(!accepted.untrusted);
        assert_eq!(accepted.data, snap, "accepted as read");

        d.trust_profile(2, false).unwrap();
        let reset = d.data().profile(2).unwrap();
        assert!(!reset.untrusted);
        assert_eq!(binding::decode(reset.data.normal[&A].fn_id, &reset.data.normal[&A].fn_data), Some(binding::factory(A)));
        assert_eq!(reset.data.normal[&A].thr_low, 40);
        assert!(!settings::lock(&shared).devices["K"].profile(2).unwrap().untrusted, "saved");
    }

    #[test]
    fn writing_from_the_settings_needs_the_keyboard_when_the_profile_has_a_slot() {
        let shared: Shared = Default::default();
        let mut data = DeviceData { pid: 0x0266, loaded: Some(1), ..Default::default() };
        data.profiles.push(Profile { id: 1, slot: Some(1), untrusted: true, ..Default::default() });
        settings::lock(&shared).devices.insert("K".into(), data);
        let mut d = Device::new(shared).unwrap();
        d.offline("K");
        assert!(d.trust_profile(1, false).is_err());
        assert!(d.data().profile(1).unwrap().untrusted, "the slot still holds what was read");
    }

    #[test]
    fn offline_gamepad_edits_validate_and_preserve_the_loaded_profile() {
        let shared: Shared = Default::default();
        let mut data = DeviceData { pid: 0x0266, loaded: Some(1), ..Default::default() };
        data.profiles.push(Profile { id: 1, ..Default::default() });
        settings::lock(&shared).devices.insert("K".into(), data);
        let mut d = Device::new(shared.clone()).unwrap();
        d.offline("K");
        let config = crate::gamepad::Config { enabled: true, bindings: [("a".into(), 18)].into(), ..Default::default() };
        assert!(d.set_gamepad_config(2, config.clone()).is_err());
        assert_eq!(d.gamepad_config(), crate::gamepad::Config::default());
        d.set_gamepad_config(1, config.clone()).unwrap();
        assert_eq!(settings::lock(&shared).devices["K"].profile(1).unwrap().gamepad, config);
        let bad = crate::gamepad::Config { enabled: true, bindings: [("a".into(), 255)].into(), ..Default::default() };
        assert!(d.set_gamepad_config(1, bad).is_err());
        assert_eq!(d.gamepad_config(), config);
        std::fs::remove_dir_all(settings::dir().unwrap()).unwrap();
        std::fs::write(settings::dir().unwrap(), "").unwrap();
        assert!(d.set_gamepad_config(1, Default::default()).is_err());
        assert_eq!(d.gamepad_config(), config);
        assert_eq!(settings::lock(&shared).devices["K"].profile(1).unwrap().gamepad, config);
    }

    #[test]
    fn a_failed_rename_leaves_the_shared_copy_as_it_was() {
        let shared: Shared = Default::default();
        let mut d = Device::new(shared.clone()).unwrap();
        d.checkout("A");
        d.data.profiles.push(settings::Profile { id: 1, name: "old".into(), ..Default::default() });
        // A file where the settings directory belongs makes every save fail.
        std::fs::write(settings::dir().unwrap(), "").unwrap();
        assert!(d.rename_profile(1, "new").is_err());
        assert_eq!(d.data().profile(1).unwrap().name, "old");
        assert_eq!(settings::lock(&shared).devices["A"].profile(1).unwrap().name, "old");
    }

    #[test]
    fn console_writes_drop_what_they_touched() {
        let look = Look { effect: Effect { name: "static".into(), ..Default::default() }, brightness: 9 };
        let full = Snapshot { normal: BTreeMap::from([(31, plain(4)), (32, plain(5))]), hypershift: BTreeMap::from([(31, plain(4))]), look: Some(look) };
        let mut ram = Some(full.clone());
        let mut s = DeviceData { slots: BTreeMap::from([(2, full.clone())]), ..Default::default() };
        s.macros.insert(0x0102, Macro { name: String::new(), events: Vec::new(), written: true });

        assert!(!forget("02:12", &[0, 31, 0], Some(2), &mut ram, &mut s).resync);
        let r = ram.as_ref().unwrap();
        assert_eq!((r.normal[&31].fn_id, r.hypershift[&31].fn_id, r.normal[&32].fn_id), (UNKNOWN_FN, UNKNOWN_FN, 0x02));
        forget("02:12", &[3, 31, 1], Some(2), &mut ram, &mut s);
        assert!(ram.is_some());
        forget("02:12", &[2, 31, 1], Some(2), &mut ram, &mut s);
        assert!(ram.is_none());
        assert_eq!((s.slots[&2].normal[&31].fn_id, s.slots[&2].hypershift[&31].fn_id), (0x02, UNKNOWN_FN));
        ram = Some(full.clone());

        forget("0F:04", &[2, 5, 0x80], None, &mut ram, &mut s);
        assert!(s.slots[&2].look.is_none() && ram.as_ref().unwrap().look.is_some());
        forget("06:09", &[1, 2, 0, 0, 0, 0, 1, 0], None, &mut ram, &mut s);
        assert!(!s.macros[&0x0102].written);
        assert!(forget("05:04", &[2], None, &mut ram, &mut s).resync && ram.is_none());
    }

    #[test]
    fn hypershift_edits_change_the_layer() {
        let mut layer = BTreeMap::from([(31, plain(0x04)), (44, plain(0xE1))]);
        let hs = HypershiftEdits { values: vec![(31, 2.0)], bindings: vec![(44, Action::System { action: System::SnapTap })] };
        edit_layer(v2(), Board::Full, &mut layer, &hs).unwrap();
        assert_eq!(layer[&31].thr_low, v2().threshold(2.0));
        assert_eq!((layer[&44].fn_id, layer[&44].fn_data.as_slice()), (0x11, &[0x21][..]));
    }

    #[test]
    fn hypershift_edits_refuse_a_second_switch_and_a_bad_point() {
        let layer = BTreeMap::from([(31, plain(0x04)), (44, plain(0xE1))]);
        let snap = Action::System { action: System::SnapTap };
        let twice = HypershiftEdits { values: Vec::new(), bindings: vec![(31, snap), (44, snap)] };
        assert!(edit_layer(v2(), Board::Full, &mut layer.clone(), &twice).is_err());
        let deep = HypershiftEdits { values: vec![(31, 9.0)], bindings: Vec::new() };
        assert!(edit_layer(v2(), Board::Full, &mut layer.clone(), &deep).is_err());
        let missing = HypershiftEdits { values: vec![(200, 2.0)], bindings: Vec::new() };
        assert!(edit_layer(v2(), Board::Full, &mut layer.clone(), &missing).is_err());
    }

    #[test]
    fn hypershift_edits_ignore_a_clash_already_in_the_layer() {
        let snap = RawKey { thr_low: 0, thr_high: 0, fn_id: 0x11, fn_data: vec![0x21] };
        let layer = BTreeMap::from([(31, snap.clone()), (44, snap), (30, plain(0x05))]);
        let thr = HypershiftEdits { values: vec![(30, 2.0)], bindings: Vec::new() };
        assert!(edit_layer(v2(), Board::Full, &mut layer.clone(), &thr).is_ok());
        let again = HypershiftEdits { values: Vec::new(), bindings: vec![(30, Action::System { action: System::SnapTap })] };
        assert!(edit_layer(v2(), Board::Full, &mut layer.clone(), &again).is_err());
    }

    #[test]
    fn hypershift_edits_refuse_the_fn_key() {
        let layer = BTreeMap::from([(59, plain(0x04))]);
        let thr = HypershiftEdits { values: vec![(59, 2.0)], bindings: Vec::new() };
        assert!(edit_layer(v2(), Board::Full, &mut layer.clone(), &thr).is_err());
        let bind = HypershiftEdits { values: Vec::new(), bindings: vec![(59, Action::System { action: System::GameMode })] };
        assert!(edit_layer(v2(), Board::Full, &mut layer.clone(), &bind).is_err());
    }

    #[test]
    fn writes_skip_the_synapse_check_when_watching_is_off() {
        let settings = Settings { watch_synapse: false, ..Default::default() };
        let api = HidApi::new().unwrap();
        let mut d = Device { api, control: None, unit: None, id: None, log: Arc::new(Log::default()), synapse: true, backed_up: BTreeSet::new(), shared: Arc::new(Mutex::new(settings)), data: DeviceData::default(), last_spec: None, restore_error: None, engine: None, blocked: false, depth: None, gamepad_requested: false, gamepad: Arc::new(Mutex::new(crate::gamepad::Runtime::new())), ram: None, startup: None, synced: false, menu: None, sink: None, progress: None, previewed: false, lighting_delegated: false };
        assert!(!d.check_synapse());
        assert!(!d.synapse);
    }

    #[test]
    fn saves_keep_other_keyboards() {
        let shared: settings::Shared = Default::default();
        {
            let mut s = settings::lock(&shared);
            s.claim("A", 0x0266);
            s.claim("B", 0x0266);
        }
        let mut a = Device::new(shared.clone()).unwrap();
        a.checkout("A");
        let mut b = Device::new(shared.clone()).unwrap();
        b.checkout("B");
        a.data_mut().unwrap().driver_mode = true;
        a.save().unwrap();
        b.data_mut().unwrap().macros.insert(1, Macro { name: "m".into(), events: Vec::new(), written: false });
        b.save().unwrap();
        let s = settings::lock(&shared);
        assert!(s.devices["A"].driver_mode && s.devices["A"].macros.is_empty());
        assert!(!s.devices["B"].driver_mode && s.devices["B"].macros.contains_key(&1));
    }

    #[test]
    fn replugging_the_same_keyboard_keeps_unsaved_edits() {
        let shared: settings::Shared = Default::default();
        let mut d = Device::new(shared.clone()).unwrap();
        d.adopt("A", 0x0266);
        d.data_mut().unwrap().driver_mode = true;
        d.adopt("A", 0x0266);
        assert!(d.data().driver_mode);
        d.adopt("B", 0x0266);
        assert!(!d.data().driver_mode);
    }

    #[test]
    fn driver_mode_is_released_only_right_after_a_fresh_check() {
        assert!(should_release_driver_mode(false, Some(control::MODE_DRIVER), false));
        assert!(!should_release_driver_mode(true, Some(control::MODE_DRIVER), false));
        assert!(!should_release_driver_mode(false, Some(control::MODE_DRIVER), true));
    }

    #[test]
    fn shared_depth_keeps_privileged_contexts_in_hardware_mode() {
        assert!(depth_allowed(true, true));
        assert!(depth_allowed(true, false));
        assert!(depth_allowed(false, false), "a normal context still gets driver mode");
        assert!(!depth_allowed(false, true));
    }

    #[test]
    fn synapse_coming_or_going_reopens_the_control_interface_only_when_it_changes_something() {
        use hid::Share::{Exclusive, Shared};
        assert!(reopen_control(Exclusive, true), "Synapse cannot open an exclusive interface");
        assert!(!reopen_control(Shared, true));
        assert!(reopen_control(Shared, false), "with Synapse gone the interface may become exclusive");
        assert!(!reopen_control(Exclusive, false));
    }

    #[test]
    fn firmware_snap_tap_takes_one_pair_under_the_last_rule() {
        let snap = |enabled, keys: &[u8], rule| SnapTap { enabled, groups: vec![SnapGroup { keys: keys.to_vec(), rule }] };
        assert_eq!(firmware_pair(&snap(true, &[31, 33, 32], SnapRule::Last)), Some((31, 33)));
        assert_eq!(firmware_pair(&snap(false, &[31, 33], SnapRule::Last)), None);
        assert_eq!(firmware_pair(&snap(true, &[31, 33], SnapRule::Neutral)), None);
        assert_eq!(firmware_pair(&snap(true, &[31], SnapRule::Last)), None);
    }

    #[test]
    fn driver_mode_is_guarded_where_another_process_could_read_the_depth() {
        use hid::Share::{Exclusive, Shared};
        assert!(guard_needed(Shared, false, false), "someone else holds the depth");
        assert!(guard_needed(Shared, true, true), "privileged context");
        assert!(!guard_needed(Shared, true, false));
        assert!(!guard_needed(Exclusive, false, true), "nobody else can switch modes");
    }

    #[test]
    fn engine_config_keeps_snap_groups_while_off() {
        let snap = SnapTap { enabled: false, groups: vec![SnapGroup { keys: vec![31, 33], rule: SnapRule::Last }] };
        let c = engine_config(v2(), &BTreeMap::new(), &BTreeMap::new(), &BTreeMap::new(), &BTreeMap::new(), &snap, (Duration::ZERO, Duration::ZERO));
        assert_eq!(c.snap, snap.groups);
        assert!(!c.snap_on);
    }

    #[test]
    fn engine_config_takes_the_hypershift_layer() {
        let fn_layer = BTreeMap::from([
            (31, RawKey { thr_low: 200, thr_high: 0, fn_id: 0x11, fn_data: vec![0x21] }),
            (32, RawKey { thr_low: 0, thr_high: 0, fn_id: 0x11, fn_data: vec![0x01] }),
        ]);
        let t = (Duration::from_millis(500), Duration::from_millis(33));
        let c = engine_config(v2(), &BTreeMap::new(), &BTreeMap::new(), &fn_layer, &BTreeMap::new(), &SnapTap::default(), t);
        assert_eq!((c.fn_act[31], c.fn_act[32]), (200, 0));
        assert_eq!((c.fn_bind[31], c.fn_bind[32]), (Some(Action::System { action: System::SnapTap }), None));
    }

    #[test]
    fn engine_config_from_press_points_and_rapid_trigger() {
        let thresholds = BTreeMap::from([(31, 43), (33, 0)]);
        let rapid = BTreeMap::from([
            (31, Rapid { enabled: true, press: 0.4, release: 0.1, continuous: true }),
            (33, Rapid { enabled: false, press: 0.4, release: 0.4, continuous: false }),
        ]);
        let t = (Duration::from_millis(500), Duration::from_millis(33));
        let bindings = BTreeMap::from([(31, Some(Action::Disabled)), (33, None)]);
        let c = engine_config(v2(), &thresholds, &bindings, &BTreeMap::new(), &rapid, &SnapTap::default(), t);
        assert_eq!((c.act[31], c.act[33], c.act[18]), (43, 0, 0));
        assert_eq!((c.bind[31], c.bind[33]), (Some(Action::Disabled), None));
        assert_eq!(c.rapid[31], Some(Trigger { press: 49, release: 12, continuous: true }));
        assert_eq!(c.rapid[33], None);
        assert_eq!((c.repeat_delay, c.repeat_interval), t);
    }

    #[test]
    fn applied_look_the_description_cannot_encode_is_dropped() {
        let d = razer_core::devices::by_pid(0x0266).unwrap();
        let stale = Look { effect: Effect { name: "reactive".into(), speed: Some(2), ..Default::default() }, brightness: 9 };
        assert_eq!(usable(d, Some(stale)), None);
        let ok = Look { effect: Effect { name: "spectrum".into(), ..Default::default() }, brightness: 9 };
        assert_eq!(usable(d, Some(ok.clone())), Some(ok));
    }

    use razer_core::keymap;

    #[test]
    #[ignore = "needs the keyboard connected and Synapse closed"]
    fn temporary_apply_round_trip_on_hardware() {
        assert!(!synapse_running(), "close Synapse first");
        let mut dev = Device::new(Default::default()).unwrap();
        let a = keymap::by_name("A").unwrap();
        let (profile, saved, live) = {
            let (t, _) = dev.connect().expect("keyboard not connected");
            let profile = control::active_profile(t).unwrap();
            (profile, actuation::read_key(t, profile, a).unwrap(), actuation::read_key(t, actuation::LIVE, a).unwrap())
        };
        dev.read_all(|_, _, _| {}).unwrap();
        let w = dev.apply(&[(a, 2.4)], &BTreeMap::new(), None, None, &[], &HypershiftEdits::default()).unwrap();
        let (t, _) = dev.connect().unwrap();
        let profile_after = actuation::read_key(t, profile, a).unwrap();
        dev.apply(&[(a, mm(v2(), live.threshold_low))], &BTreeMap::new(), None, None, &[], &HypershiftEdits::default()).unwrap();
        assert!(matches!(&w.results[0].1, Outcome::Ok(s) if s.threshold_low == v2().threshold(2.4)), "{:?}", w.results);
        assert_eq!(w.unsaved, [a]);
        assert_eq!(profile_after, saved);
    }

    #[test]
    #[ignore = "needs the keyboard connected and Synapse closed"]
    fn lighting_preview_round_trip_on_hardware() {
        assert!(!synapse_running(), "close Synapse first");
        let mut dev = Device::new(Default::default()).unwrap();
        dev.status(false);
        let (original, saved_before) = {
            let (t, d) = dev.connect().expect("keyboard not connected");
            let original = lighting::get_look(t, d, Store::Temporary).unwrap().expect("known effect in the temporary store");
            (original, lighting::get_look(t, d, Store::Slot(1)).unwrap())
        };
        let test = Look { effect: Effect { name: "static".into(), rgb1: Some([0x12, 0x34, 0x56]), ..Default::default() }, brightness: 0x80 };
        dev.lighting_preview(&test).unwrap();
        let (t, d) = dev.connect().unwrap();
        let read = lighting::get_look(t, d, Store::Temporary).unwrap();
        lighting::set_look(t, d, Store::Temporary, &original).unwrap();
        assert_eq!(read, Some(test));
        assert_eq!(lighting::get_look(t, d, Store::Slot(1)).unwrap(), saved_before);
    }

    #[test]
    #[ignore = "needs the keyboard connected and Synapse closed; erases flash pages"]
    fn profile_slot_round_trip_on_hardware() {
        assert!(!synapse_running(), "close Synapse first");
        let mut dev = Device::new(Default::default()).unwrap();
        dev.read_all(|_, _, _| {}).unwrap();
        let before = dev.data().profiles.len();
        dev.create_profile().unwrap();
        let id = dev.data().profiles.iter().find(|p| p.slot.is_none()).map(|p| p.id).unwrap();
        dev.write_profile(id).unwrap();
        let p = dev.data().profile(id).unwrap().clone();
        let k = p.slot.expect("written to a slot");
        let (t, d) = dev.connect().unwrap();
        let read = slots::read_snapshot(t, d, k, &editable_keys(d.layout), |_, _| {}).unwrap();
        assert!(p.data.matches(&read));
        assert_eq!(slots::read_name(t, k).unwrap(), p.name);
        dev.delete_profile(id).unwrap();
        let (t, _) = dev.connect().unwrap();
        assert!(!slots::list(t).unwrap().contains(&k));
        assert_eq!(dev.data().profiles.len(), before);
    }

    #[test]
    fn saving_writes_the_bodies_of_bound_unwritten_macros() {
        let m = |written| Macro { name: String::new(), events: vec![Event::Delay { ms: 5 }], written };
        let s = DeviceData { macros: [(1, m(true)), (2, m(false)), (3, m(false))].into(), ..Default::default() };
        let play = |id| Action::Macro { id, mode: binding::MacroMode::Times, count: 1 };
        let b = [(31, play(1)), (32, play(2)), (33, play(2)), (18, play(9)), (19, Action::Disabled)];
        assert_eq!(bodies_to_write(&s, &b), [(2, vec![0x11, 5])]);
        assert_eq!(written_macros(&s), [1]);
    }

    #[test]
    fn macro_ids_start_high_and_grow() {
        let m = || Macro { name: String::new(), events: Vec::new(), written: false };
        assert_eq!(next_macro_id(&BTreeMap::new()), 0x8000);
        assert_eq!(next_macro_id(&[(3, m())].into()), 0x8000);
        assert_eq!(next_macro_id(&[(3, m()), (0x8004, m())].into()), 0x8005);
    }

    #[test]
    fn an_offline_device_reports_its_loaded_profile() {
        let shared: Shared = Default::default();
        let mut data = DeviceData { pid: 0x0266, ..Default::default() };
        let id = data.new_profile_id();
        data.profiles.push(Profile { id, name: "Office".into(), ..Default::default() });
        data.loaded = Some(id);
        settings::lock(&shared).devices.insert("K".into(), data);
        let mut d = Device::new(shared).unwrap();
        d.offline("K");
        assert!(d.read_all(|_, _, _| {}).is_ok(), "offline read does not depend on Synapse");
        let s = d.status(false);
        assert!(!s.device && s.error.is_none());
        assert_eq!((s.profile, s.profile_name.as_deref()), (Some(id), Some("Office")));
        assert_eq!(s.model.as_deref(), Some("Razer Huntsman V2 Analog"));
        assert!(d.read_all(|_, _, _| {}).is_ok(), "offline read gives the stored profile");
    }

    #[test]
    fn a_released_device_adopts_from_the_settings_not_its_old_copy() {
        let shared: Shared = Default::default();
        settings::lock(&shared).devices.insert("K".into(), DeviceData { pid: 0x0266, next_profile_id: 7, ..Default::default() });
        let mut d = Device::new(shared.clone()).unwrap();
        d.offline("K");
        assert_eq!(d.data().next_profile_id, 7);
        settings::lock(&shared).devices.remove("K");
        d.release();
        d.adopt("K", 0x0266);
        assert_eq!(d.data().next_profile_id, 0);
    }
}
