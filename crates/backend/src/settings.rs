//! EasyRazer's own settings: the service's `%ProgramData%\EasyRazer\settings.json`, or
//! `%APPDATA%\EasyRazer\settings.json` of a window that runs the engine itself.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use razer_core::lighting::Rgb;
use razer_core::profiles::Snapshot;
use serde::{Deserialize, Serialize};

pub use easyrazer_api::dto::Migrated;
pub use easyrazer_api::settings::{CloseAction, DEV_LOG_SIZE, DEV_LOG_SIZES, DEV_RECENT_MAX, DevPanel, DevTraffic, DevWindow, Dock, Macro, Rapid, SnapTap};

/// An unknown value must not reset the whole file.
fn lenient<'de, D: serde::Deserializer<'de>, T: serde::de::DeserializeOwned + Default>(d: D) -> Result<T, D::Error> {
    let v = serde_json::Value::deserialize(d)?;
    Ok(serde_json::from_value(v).unwrap_or_default())
}

/// A profile of the app; written to a flash slot it also works without the app.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Profile {
    /// Never reused, so a stale id from the window cannot hit another profile.
    pub id: u32,
    pub name: String,
    /// Flash slot 1–5 the profile is written to.
    pub slot: Option<u8>,
    #[serde(with = "crate::stored::snapshot")]
    pub data: Snapshot,
    /// Rapid Trigger per fwID; works only in driver mode.
    #[serde(with = "crate::stored::grouped")]
    pub rapid: BTreeMap<u8, Rapid>,
    /// Works only in driver mode.
    pub snap_tap: SnapTap,
    pub gamepad: crate::gamepad::Config,
    /// Continuous Rapid Trigger of a firmware that runs it, one switch for the whole profile;
    /// the host engine reads `Rapid::continuous` per key instead.
    pub continuous: bool,
    /// Last painted custom layout, kept while another effect is applied.
    #[serde(with = "crate::stored::colors")]
    pub custom: Option<BTreeMap<u8, Rgb>>,
}

/// Settings from before per-model storage hold the profiles of the only model supported then.
const LEGACY_MODEL: u16 = 0x0266;

/// Profiles, macros and mode of one physical keyboard.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DeviceData {
    pub pid: u16,
    /// Shown instead of the model's name.
    pub name: Option<String>,
    /// The host engine types instead of the firmware.
    pub driver_mode: bool,
    /// Order of the list and of Fn+Menu.
    pub profiles: Vec<Profile>,
    pub loaded: Option<u32>,
    #[serde(with = "crate::stored::slots")]
    pub slots: BTreeMap<u8, Snapshot>,
    pub next_profile_id: u32,
    pub macros: BTreeMap<u16, Macro>,
    /// The profiles from before the Snap Tap switch was a binding have it on Fn+LShift.
    pub snap_tap_bound: bool,
    pub gamepad_toggle_bound: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// By firmware serial, see [`device_id`].
    pub devices: BTreeMap<String, DeviceData>,
    /// By PID: data saved before it was kept per keyboard, until a keyboard of that model claims it.
    pub legacy: BTreeMap<u16, DeviceData>,
    #[serde(default)]
    pub gamepad_defaults: bool,
    /// Ask before writing the keyboard's flash.
    pub confirm_write: bool,
    #[serde(deserialize_with = "lenient")]
    pub close_action: CloseAction,
    /// Off: Synapse is taken as absent and `tasklist` is never run.
    pub watch_synapse: bool,
    /// The first-run autostart question has been answered.
    pub autostart_offered: bool,
    /// Look for a newer release on GitHub at start and once a day.
    pub check_updates: bool,
    /// Interface language; `None` until the window picks one from the system.
    pub language: Option<String>,
    pub dev_mode: bool,
    /// Entries the developer log keeps while the mode is on.
    pub dev_log_size: usize,
    /// RAM writes to keyboard models nobody has checked on hardware yet.
    pub unverified_writes: bool,
    /// In driver mode the keyboard's volume wheel is turned into volume keys; off, no mouse hook is installed.
    pub wheel_volume: bool,
    /// `None` until the mode is first switched on.
    #[serde(deserialize_with = "lenient")]
    pub dev_panel: Option<DevPanel>,
    #[serde(deserialize_with = "lenient")]
    pub dev_window: Option<DevWindow>,
    /// Lines sent from the developer console, the newest first.
    #[serde(deserialize_with = "lenient")]
    pub dev_recent: Vec<String>,
    /// `None` until the log's view is first changed.
    #[serde(deserialize_with = "lenient")]
    pub dev_traffic: Option<DevTraffic>,
    /// The keyboard picked last; the window starts on it.
    pub last_device: Option<String>,
    /// What is each user's own, by the SID of the user's token.
    #[serde(deserialize_with = "lenient")]
    pub users: BTreeMap<String, User>,
    /// Someone answered whether to take over the settings of the app before the service.
    pub legacy_asked: bool,
}

/// The settings of one user; the rest is shared by everyone on the machine.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct User {
    /// The service brings up the tray when the user logs on.
    pub tray_autostart: bool,
    /// The user declined to take over the settings of the app before the service; another
    /// user may still bring theirs.
    pub legacy_declined: bool,
}

impl Default for User {
    fn default() -> Self {
        Self { tray_autostart: true, legacy_declined: false }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            devices: BTreeMap::new(),
            legacy: BTreeMap::new(),
            gamepad_defaults: true,
            confirm_write: true,
            close_action: CloseAction::Ask,
            watch_synapse: true,
            autostart_offered: false,
            check_updates: true,
            language: None,
            dev_mode: false,
            dev_log_size: DEV_LOG_SIZE,
            unverified_writes: false,
            wheel_volume: true,
            dev_panel: None,
            dev_window: None,
            dev_recent: Vec::new(),
            dev_traffic: None,
            last_device: None,
            users: BTreeMap::new(),
            legacy_asked: false,
        }
    }
}

/// Where a keyboard's data is kept: its firmware serial, or its model when the serial is empty.
pub fn device_id(pid: u16, serial: &str) -> String {
    match serial.trim() {
        "" => format!("{pid:04x}:noserial"),
        s => s.to_string(),
    }
}

/// The layout before per-keyboard data: one model's data at the top, the others by PID.
#[derive(Deserialize, Default)]
#[serde(default)]
struct V1 {
    model: Option<u16>,
    other_models: BTreeMap<u16, DeviceData>,
    profiles: Vec<Profile>,
    loaded: Option<u32>,
    slots: BTreeMap<u8, Snapshot>,
    next_profile_id: u32,
    macros: BTreeMap<u16, Macro>,
    driver_mode: bool,
    snap_tap_bound: bool,
}

/// Moves data of the old layout in `text` to `legacy`; a file already in the new layout is left as it is.
/// `None` when the old data is damaged.
fn migrate(mut s: Settings, text: &str) -> Option<Settings> {
    if !s.gamepad_defaults {
        for d in s.devices.values_mut().chain(s.legacy.values_mut()) {
            for p in &mut d.profiles {
                if p.gamepad.bindings.is_empty() {
                    p.gamepad.bindings = crate::gamepad::Config::default().bindings;
                }
            }
        }
        s.gamepad_defaults = true;
    }
    if !s.devices.is_empty() || !s.legacy.is_empty() {
        return Some(s);
    }
    let v1 = serde_json::from_str::<V1>(text).ok()?;
    let top = DeviceData {
        pid: 0,
        name: None,
        driver_mode: v1.driver_mode,
        profiles: v1.profiles,
        loaded: v1.loaded,
        slots: v1.slots,
        next_profile_id: v1.next_profile_id,
        macros: v1.macros,
        snap_tap_bound: v1.snap_tap_bound,
        gamepad_toggle_bound: false,
    };
    for (pid, d) in v1.other_models.into_iter().chain([(v1.model.unwrap_or(LEGACY_MODEL), top)]) {
        if d.profiles.is_empty() && d.macros.is_empty() && d.slots.is_empty() {
            continue;
        }
        s.legacy.insert(pid, DeviceData { pid, driver_mode: v1.driver_mode, ..d });
    }
    Some(s)
}

/// The old file stays next to the new one: a downgrade or a bad migration must not cost the app-only profiles.
fn backup(p: &Path, s: &Settings, text: &str, guard: Guard) {
    let v1 = p.with_file_name("settings.json.v1");
    if s.devices.is_empty() && !s.legacy.is_empty() && std::fs::symlink_metadata(&v1).is_err() {
        let _ = write(&v1, text.as_bytes(), guard);
    }
}

static NO_DATA: DeviceData = DeviceData { pid: 0, name: None, driver_mode: false, profiles: Vec::new(), loaded: None, slots: BTreeMap::new(), next_profile_id: 0, macros: BTreeMap::new(), snap_tap_bound: false, gamepad_toggle_bound: false };

/// The app's settings, shared by every keyboard and the app-wide commands.
pub type Shared = Arc<Mutex<Settings>>;

/// A writer that panicked left the settings as they were before its save, so poisoning is ignored.
pub fn lock(s: &Shared) -> MutexGuard<'_, Settings> {
    s.lock().unwrap_or_else(|e| e.into_inner())
}

impl Settings {
    /// The data of keyboard `id`; empty when there is none.
    pub fn device(&self, id: Option<&str>) -> &DeviceData {
        id.and_then(|id| self.devices.get(id)).unwrap_or(&NO_DATA)
    }

    #[allow(dead_code, reason = "used again for unconnected keyboards")]
    pub fn device_mut(&mut self, id: Option<&str>) -> Option<&mut DeviceData> {
        self.devices.get_mut(id?)
    }

    /// Creates the data of keyboard `id` on first sight; the first keyboard of a model takes its legacy data.
    pub fn claim(&mut self, id: &str, pid: u16) -> bool {
        if self.devices.contains_key(id) {
            return false;
        }
        let d = self.legacy.remove(&pid).unwrap_or_else(|| DeviceData { pid, ..Default::default() });
        self.devices.insert(id.to_string(), d);
        true
    }

    pub fn put(&mut self, id: &str, d: &DeviceData) {
        self.devices.insert(id.to_string(), d.clone());
    }

    /// The user's own settings; the defaults for one not seen before.
    pub fn user(&self, sid: &str) -> User {
        self.users.get(sid).cloned().unwrap_or_default()
    }

    /// Takes the keyboards and the language over from the app before the service, as
    /// [`crate::legacy::admit`] let them through; everything else stays. Keyboards connected
    /// meanwhile claim their data again.
    pub fn take_over(&mut self, old: crate::legacy::Admitted) -> Migrated {
        let migrated = Migrated {
            keyboards: old.devices.len() + old.legacy.len(),
            profiles: old.devices.values().chain(old.legacy.values()).map(|d| d.profiles.len()).sum(),
        };
        self.devices = old.devices;
        self.legacy = old.legacy;
        if old.language.is_some() {
            self.language = old.language;
        }
        self.legacy_asked = true;
        migrated
    }
}

/// The settings of the app before the service in `text`; `None` when they are not readable
/// as such.
pub fn parse_legacy(text: &str) -> Option<Settings> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    if !value.is_object() {
        return None;
    }
    let s = serde_json::from_value(value).ok()?;
    migrate(s, text)
}

impl DeviceData {
    /// Binds the Snap Tap switch to Fn+LShift in every profile, once: one removed later stays removed.
    pub fn bind_snap_tap_once(&mut self) {
        if self.snap_tap_bound {
            return;
        }
        for p in &mut self.profiles {
            p.data.bind_snap_tap();
        }
        self.snap_tap_bound = true;
    }

    pub fn bind_gamepad_toggle_once(&mut self) {
        if self.gamepad_toggle_bound {
            return;
        }
        for p in &mut self.profiles {
            p.data.bind_gamepad_toggle();
        }
        self.gamepad_toggle_bound = true;
    }

    pub fn profile(&self, id: u32) -> Option<&Profile> {
        self.profiles.iter().find(|p| p.id == id)
    }

    pub fn profile_mut(&mut self, id: u32) -> Option<&mut Profile> {
        self.profiles.iter_mut().find(|p| p.id == id)
    }

    pub fn loaded_profile(&self) -> Option<&Profile> {
        self.loaded.and_then(|id| self.profile(id))
    }

    pub fn loaded_mut(&mut self) -> Option<&mut Profile> {
        let id = self.loaded?;
        self.profile_mut(id)
    }

    pub fn slots_used(&self) -> usize {
        self.profiles.iter().filter(|p| p.slot.is_some()).count()
    }

    pub fn new_profile_id(&mut self) -> u32 {
        self.next_profile_id += 1;
        self.next_profile_id
    }
}

static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Keeps the settings in `dir` instead of `%APPDATA%\EasyRazer`, as the service does with its
/// data directory. Set before the first load; later calls are ignored. Files there are kept
/// as the service's own: links are refused, and new files get [`FILE_SDDL`].
pub fn use_dir(dir: PathBuf) {
    let _ = DIR.set(dir);
}

/// Whether the settings are the service's, in its data directory.
pub fn in_service_dir() -> bool {
    DIR.get().is_some()
}

/// Only SYSTEM and administrators, as the service's data directory; protected, so a file
/// moved in keeps nothing it inherited elsewhere.
const FILE_SDDL: &str = "D:P(A;;FA;;;SY)(A;;FA;;;BA)";
/// Far above any real settings file; the window sends no more than 1 MiB of old settings.
const MAX_FILE: u64 = 64 << 20;

/// How a settings file is opened: as the service's, which a planted link must not redirect,
/// or as a user's own, where links are the user's business.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Guard {
    Service,
    User,
}

fn guard() -> Guard {
    if in_service_dir() { Guard::Service } else { Guard::User }
}

pub fn dir() -> Option<PathBuf> {
    #[cfg(test)]
    return Some(TEST_DIR.with(|d| d.0.clone()));
    #[cfg(not(test))]
    DIR.get().cloned().or_else(|| std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join("EasyRazer")))
}

/// Every test thread saves into a directory of its own, removed when the thread ends.
#[cfg(test)]
struct TestDir(PathBuf);

#[cfg(test)]
impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(test)]
thread_local! {
    static TEST_DIR: TestDir = {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        TestDir(std::env::temp_dir().join(format!("easyrazer-test-{}-{n}", std::process::id())))
    };
}

fn path() -> Option<PathBuf> {
    dir().map(|d| d.join("settings.json"))
}

/// A damaged file is set aside, not overwritten: the next save would destroy the only copy of
/// the app-only profiles. A file that cannot be read now is an error, never the defaults: the
/// first save would replace it with them.
pub fn load() -> Result<Settings, String> {
    path().map_or_else(|| Ok(Settings::default()), |p| load_from(&p, guard()))
}

fn seconds() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Tries a few times: an antivirus or a backup tool may hold the file for a moment.
const READ_TRIES: u32 = 5;
const READ_PAUSE: std::time::Duration = std::time::Duration::from_millis(200);

fn read(p: &Path, guard: Guard) -> std::io::Result<Vec<u8>> {
    let mut tries = 0;
    loop {
        let read = match guard {
            Guard::Service => crate::sys::read_plain(p, MAX_FILE),
            Guard::User => std::fs::read(p),
        };
        match read {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound && e.kind() != std::io::ErrorKind::InvalidData && tries + 1 < READ_TRIES => {
                tries += 1;
                std::thread::sleep(READ_PAUSE);
            }
            other => return other,
        }
    }
}

fn load_from(p: &Path, guard: Guard) -> Result<Settings, String> {
    // Through a linked directory even renaming the file aside would touch someone else's.
    if guard == Guard::Service {
        crate::sys::check_plain_dir(p.parent().unwrap_or(p)).map_err(|e| e.to_string())?;
    }
    let bytes = match read(p, guard) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Settings::default()),
        // A link or a second name is moved out of the way unread; renaming moves the entry,
        // not what it points to.
        Err(e) if guard == Guard::Service && e.kind() == std::io::ErrorKind::InvalidData => {
            std::fs::rename(p, p.with_file_name(format!("settings.json.untrusted-{}", seconds())))
                .map_err(|r| format!("{e}; cannot move it aside: {r}"))?;
            return Ok(Settings::default());
        }
        Err(e) => return Err(format!("{}: {e}", p.display())),
    };
    let text = String::from_utf8(bytes).ok();
    let Some((s, text)) = text.and_then(|t| serde_json::from_str(&t).ok().and_then(|s| migrate(s, &t)).map(|s| (s, t))) else {
        std::fs::rename(p, p.with_file_name(format!("settings.json.bad-{}", seconds())))
            .map_err(|e| format!("{} is damaged and cannot be moved aside: {e}", p.display()))?;
        return Ok(Settings::default());
    };
    backup(p, &s, &text, guard);
    Ok(s)
}

#[cfg(test)]
fn parse(text: &str) -> Settings {
    serde_json::from_str(text).unwrap_or_default()
}

pub fn save(s: &Settings) -> Result<(), String> {
    let p = path().ok_or("APPDATA is not set")?;
    save_to(&p, s, guard())
}

fn save_to(p: &Path, s: &Settings, guard: Guard) -> Result<(), String> {
    // The service's directory is made by the service, never here.
    if guard == Guard::User
        && let Some(dir) = p.parent()
    {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let text = crate::stored::to_text(s)?;
    write(p, text.as_bytes(), guard).map_err(|e| e.to_string())
}

fn write(p: &Path, bytes: &[u8], guard: Guard) -> std::io::Result<()> {
    crate::sys::replace(p, bytes, (guard == Guard::Service).then_some(FILE_SDDL))
}

#[cfg(test)]
mod tests {
    use super::*;
    use razer_core::binding;
    use razer_core::profiles::RawKey;
    use razer_core::macros::Event;
    use razer_core::rapid::{SnapGroup, SnapRule};

    #[test]
    fn empty_gamepad_layouts_get_defaults_once_and_custom_layouts_stay() {
        let mut settings = Settings::default();
        let mut empty = Profile { id: 1, ..Default::default() };
        empty.gamepad.enabled = true;
        empty.gamepad.bindings.clear();
        let mut custom = Profile { id: 2, ..Default::default() };
        custom.gamepad.bindings = [("left_up".into(), 37)].into();
        settings.devices.insert("K".into(), DeviceData { profiles: vec![empty, custom], ..Default::default() });
        let mut old = serde_json::to_value(&settings).unwrap();
        old.as_object_mut().unwrap().remove("gamepad_defaults");
        let mut upgraded = migrate(serde_json::from_value(old.clone()).unwrap(), &old.to_string()).unwrap();
        assert_eq!(upgraded.devices["K"].profiles[0].gamepad.bindings.len(), 6);
        assert!(upgraded.devices["K"].profiles[0].gamepad.enabled);
        assert_eq!(upgraded.devices["K"].profiles[1].gamepad.bindings, [("left_up".into(), 37)].into());
        upgraded.devices.get_mut("K").unwrap().profiles[0].gamepad.bindings.clear();
        let text = serde_json::to_string(&upgraded).unwrap();
        let loaded = migrate(serde_json::from_str(&text).unwrap(), &text).unwrap();
        assert!(loaded.devices["K"].profiles[0].gamepad.bindings.is_empty());
    }

    fn snap(keys: &[u8]) -> Snapshot {
        let raw = |k| RawKey { thr_low: 0, thr_high: 0, fn_id: 2, fn_data: vec![0, k] };
        Snapshot { normal: keys.iter().map(|&k| (k, raw(k))).collect(), hypershift: keys.iter().map(|&k| (k, raw(k))).collect(), look: None }
    }

    fn profile(id: u32, slot: Option<u8>) -> Profile {
        Profile { id, name: format!("p{id}"), slot, data: snap(&[31, 32]), rapid: BTreeMap::new(), snap_tap: SnapTap::default(), gamepad: Default::default(), continuous: false, custom: None }
    }

    const OLD: &str = r#"{"model":614,"profiles":[{"id":1,"name":"p1","slot":1,"data":{"normal":{},"hypershift":{},"look":null}}],
        "loaded":1,"next_profile_id":1,"driver_mode":true,
        "other_models":{"678":{"profiles":[{"id":7,"name":"p7","slot":null,"data":{"normal":{},"hypershift":{},"look":null}}],"next_profile_id":7}}}"#;

    #[test]
    fn device_id_is_the_serial_or_the_model() {
        assert_eq!(device_id(0x0266, " PM2322F51200078 "), "PM2322F51200078");
        assert_eq!(device_id(0x0266, ""), "0266:noserial");
    }

    #[test]
    fn old_files_move_to_legacy_by_model() {
        let s = migrate(parse(OLD), OLD).unwrap();
        assert!(s.devices.is_empty());
        let v2 = &s.legacy[&0x0266];
        assert_eq!((v2.pid, v2.profiles[0].id, v2.loaded, v2.driver_mode), (0x0266, 1, Some(1), true));
        assert_eq!((s.legacy[&678].pid, s.legacy[&678].profiles[0].id), (678, 7));
        assert!(s.legacy[&678].driver_mode, "the mode was global");
    }

    #[test]
    fn files_from_before_per_model_data_belong_to_the_v2_analog() {
        let text = r#"{"profiles": [{"id": 3, "name": "a", "slot": 2, "data": {"normal": {}, "hypershift": {}, "look": null}}]}"#;
        let s = migrate(parse(text), text).unwrap();
        assert_eq!((s.legacy[&LEGACY_MODEL].profiles[0].id, s.legacy[&LEGACY_MODEL].profiles[0].slot), (3, Some(2)));
    }

    #[test]
    fn a_model_without_data_is_not_kept() {
        let text = r#"{"model":678,"driver_mode":true}"#;
        assert!(migrate(parse(text), text).unwrap().legacy.is_empty());
    }

    #[test]
    fn first_keyboard_of_a_model_claims_its_legacy() {
        let mut s = migrate(parse(OLD), OLD).unwrap();
        assert!(s.claim("PM1", 0x0266));
        assert_eq!(s.devices["PM1"].profiles[0].id, 1);
        assert!(!s.legacy.contains_key(&0x0266));
        assert!(!s.claim("PM1", 0x0266), "already there");
    }

    #[test]
    fn second_keyboard_of_a_model_starts_empty() {
        let mut s = migrate(parse(OLD), OLD).unwrap();
        s.claim("PM1", 0x0266);
        assert!(s.claim("PM2", 0x0266));
        assert!(s.devices["PM2"].profiles.is_empty());
        assert_eq!((s.devices["PM2"].pid, s.devices["PM1"].profiles.len()), (0x0266, 1));
    }

    #[test]
    fn legacy_survives_a_round_trip() {
        let mut s = migrate(parse(OLD), OLD).unwrap();
        s.claim("PM1", 0x0266);
        let text = serde_json::to_string(&s).unwrap();
        let back = migrate(parse(&text), &text).unwrap();
        assert_eq!(back, s);
        assert_eq!(back.legacy[&678].profiles[0].id, 7);
    }

    #[test]
    fn new_files_are_not_migrated_again() {
        let mut s = Settings::default();
        s.claim("PM1", 0x0266);
        let text = serde_json::to_string(&s).unwrap();
        assert_eq!(migrate(parse(&text), &text).unwrap(), s);
    }

    #[test]
    fn a_damaged_old_file_is_set_aside() {
        let dir = std::env::temp_dir().join(format!("easyrazer-damaged-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("settings.json");
        let text = r#"{"profiles":[{"id":1,"name":"p1","slot":300}],"confirm_write":false}"#;
        std::fs::write(&p, text).unwrap();
        assert_eq!(load_from(&p, Guard::User).unwrap(), Settings::default());
        assert!(!p.exists(), "the next save must not overwrite the only copy");
        let bad: Vec<_> = std::fs::read_dir(&dir).unwrap().filter_map(|e| e.ok()).map(|e| e.file_name().into_string().unwrap()).collect();
        assert!(bad.iter().any(|n| n.starts_with("settings.json.bad-")), "{bad:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn backup_is_written_once() {
        let dir = std::env::temp_dir().join(format!("easyrazer-backup-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("settings.json");
        let v1 = dir.join("settings.json.v1");
        let s = migrate(parse(OLD), OLD).unwrap();
        backup(&p, &s, OLD, Guard::User);
        assert_eq!(std::fs::read_to_string(&v1).unwrap(), OLD);
        backup(&p, &s, "{}", Guard::User);
        assert_eq!(std::fs::read_to_string(&v1).unwrap(), OLD, "never overwritten");
        let mut claimed = s.clone();
        claimed.claim("PM1", 0x0266);
        std::fs::remove_file(&v1).unwrap();
        backup(&p, &claimed, OLD, Guard::User);
        assert!(!v1.exists(), "new layout: nothing to back up");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn old_settings_of_every_format_are_taken_over() {
        let v1 = parse_legacy(OLD).unwrap();
        assert_eq!((v1.legacy[&0x0266].profiles[0].id, v1.legacy[&678].profiles[0].id), (1, 7));
        let before_models = r#"{"profiles": [{"id": 3, "name": "a", "slot": 2, "data": {"normal": {}, "hypershift": {}, "look": null}}], "language": "ru"}"#;
        let early = parse_legacy(before_models).unwrap();
        assert_eq!((early.legacy[&LEGACY_MODEL].profiles[0].id, early.language.as_deref()), (3, Some("ru")));
        let mut current = Settings::default();
        current.devices.insert("PM1".into(), DeviceData { pid: 0x0266, profiles: vec![profile(4, Some(1))], ..Default::default() });
        current.close_action = CloseAction::Tray;
        let text = serde_json::to_string(&current).unwrap();
        assert_eq!(parse_legacy(&text).unwrap().devices["PM1"].profiles[0].id, 4);
        let text = r#"{"close_action": "minimize", "watch_synapse": false}"#;
        assert!(!parse_legacy(text).unwrap().watch_synapse, "an unknown value keeps the rest");
    }

    #[test]
    fn what_is_not_old_settings_is_refused() {
        for text in ["", "{", "[]", "5", "\"settings\"", r#"{"profiles":[{"id":1,"slot":300}]}"#] {
            assert!(parse_legacy(text).is_none(), "{text:?}");
        }
    }

    #[test]
    fn taking_over_replaces_only_keyboards_and_language() {
        let mut s = Settings { confirm_write: false, unverified_writes: false, ..Settings::default() };
        s.claim("PM1", 0x0266);
        s.users.insert("S-1-5-21-9".into(), User { tray_autostart: false, ..User::default() });
        let mut old = crate::legacy::Admitted::default();
        old.legacy.insert(0x0266, DeviceData { pid: 0x0266, profiles: vec![profile(1, None)], ..Default::default() });
        old.language = Some("ru".into());
        let migrated = s.take_over(old);
        assert_eq!(migrated, Migrated { keyboards: 1, profiles: 1 });
        assert!(s.legacy_asked);
        assert!(s.devices.is_empty(), "a keyboard connected meanwhile claims its data again");
        assert_eq!((s.language.as_deref(), s.confirm_write), (Some("ru"), false));
        assert!(!s.user("S-1-5-21-9").tray_autostart);
        assert!(s.claim("PM1", 0x0266));
        assert_eq!(s.devices["PM1"].profiles[0].id, 1);
    }

    #[test]
    fn a_file_that_cannot_be_read_now_is_an_error_and_a_missing_one_the_defaults() {
        let dir = Scratch::new("unreadable");
        let p = dir.0.join("settings.json");
        assert_eq!(load_from(&p, Guard::User).unwrap(), Settings::default());
        std::fs::write(&p, r#"{"confirm_write": false}"#).unwrap();
        use std::os::windows::fs::OpenOptionsExt;
        let held = std::fs::OpenOptions::new().read(true).share_mode(0).open(&p).unwrap();
        assert!(load_from(&p, Guard::User).is_err(), "a held file must not read as the defaults");
        drop(held);
        assert!(!load_from(&p, Guard::User).unwrap().confirm_write);
    }

    #[test]
    fn users_have_their_own_tray_switch_on_by_default() {
        let mut s = Settings::default();
        assert!(s.user("S-1-5-21-1").tray_autostart);
        s.users.insert("S-1-5-21-2".into(), User { tray_autostart: false, ..User::default() });
        let back = parse(&serde_json::to_string(&s).unwrap());
        assert!(!back.user("S-1-5-21-2").tray_autostart);
        assert!(back.user("S-1-5-21-1").tray_autostart);
        assert!(parse(r#"{"users": 5, "confirm_write": false}"#).users.is_empty(), "unreadable users keep the rest");
        assert!(parse(r#"{"users": {"S-1-5-21-3": {}}}"#).user("S-1-5-21-3").tray_autostart);
    }

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("easyrazer-guard-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn names(&self) -> Vec<String> {
            std::fs::read_dir(&self.0).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect()
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn the_service_moves_a_hard_linked_file_aside_unread() {
        let dir = Scratch::new("hardlink");
        let elsewhere = dir.0.join("elsewhere.json");
        std::fs::write(&elsewhere, r#"{"confirm_write": false}"#).unwrap();
        let p = dir.0.join("settings.json");
        std::fs::hard_link(&elsewhere, &p).unwrap();
        assert_eq!(load_from(&p, Guard::Service).unwrap(), Settings::default());
        assert!(!p.exists());
        assert!(dir.names().iter().any(|n| n.starts_with("settings.json.untrusted-")), "{:?}", dir.names());
        assert!(std::fs::read(&elsewhere).is_ok(), "the other name is left alone");
        assert!(!load_from(&elsewhere, Guard::User).unwrap().confirm_write, "a user's own file may be anything");
    }

    #[test]
    fn the_service_neither_reads_nor_writes_through_a_junction() {
        let dir = Scratch::new("junction");
        let target = dir.0.join("target");
        std::fs::create_dir(&target).unwrap();
        let theirs = r#"{"confirm_write": false}"#;
        std::fs::write(target.join("settings.json"), theirs).unwrap();
        let link = dir.0.join("EasyRazer");
        let made = std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).arg(&link).arg(&target).output().unwrap();
        assert!(made.status.success());
        let p = link.join("settings.json");
        assert!(load_from(&p, Guard::Service).is_err(), "neither defaults to be saved over it");
        assert!(save_to(&p, &Settings::default(), Guard::Service).is_err());
        assert_eq!(std::fs::read_to_string(target.join("settings.json")).unwrap(), theirs);
    }

    #[test]
    fn saving_replaces_the_file_and_leaves_no_temporary_one() {
        let dir = Scratch::new("save");
        let p = dir.0.join("settings.json");
        let mut s = Settings::default();
        save_to(&p, &s, Guard::User).unwrap();
        s.confirm_write = false;
        save_to(&p, &s, Guard::User).unwrap();
        assert_eq!(load_from(&p, Guard::User).unwrap(), s);
        assert_eq!(dir.names(), ["settings.json"]);
    }

    #[test]
    fn snap_tap_switch_is_bound_once() {
        let mut p = profile(1, None);
        p.data = snap(&[31, 44]);
        let (fn_id, fn_data) = binding::encode(binding::factory(44)).unwrap();
        p.data.hypershift.insert(44, RawKey { thr_low: 0, thr_high: 0, fn_id, fn_data });
        let mut s = DeviceData { profiles: vec![p], ..Default::default() };
        s.bind_snap_tap_once();
        assert_eq!(s.profiles[0].data.hypershift[&44].fn_data, [binding::SNAP_TAP_CODE]);
        let plain = s.profiles[0].data.normal[&44].clone();
        s.profiles[0].data.hypershift.insert(44, plain);
        s.bind_snap_tap_once();
        assert_eq!(s.profiles[0].data.hypershift[&44].fn_id, 2, "removed later, it stays removed");
        assert!(serde_json::from_str::<DeviceData>(&serde_json::to_string(&s).unwrap()).unwrap().snap_tap_bound);
    }

    #[test]
    fn put_replaces_only_its_keyboard() {
        let mut s = Settings::default();
        s.claim("A", 0x0266);
        s.claim("B", 0x0266);
        s.legacy.insert(0x02A6, DeviceData { pid: 0x02A6, profiles: vec![profile(9, None)], ..Default::default() });
        s.put("A", &DeviceData { pid: 0x0266, profiles: vec![profile(1, None)], ..Default::default() });
        assert_eq!(s.devices["A"].profiles[0].id, 1);
        assert!(s.devices["B"].profiles.is_empty());
        assert_eq!(s.legacy[&0x02A6].profiles[0].id, 9);
    }

    #[test]
    fn profiles_round_trip() {
        let d = DeviceData { pid: 0x0266, profiles: vec![profile(1, Some(1)), profile(2, None)], loaded: Some(2), slots: [(1, snap(&[31]))].into(), next_profile_id: 2, ..Default::default() };
        let s = Settings { devices: [("PM1".into(), d)].into(), ..Default::default() };
        assert_eq!(parse(&serde_json::to_string(&s).unwrap()), s);
    }

    #[test]
    fn profile_ids_are_never_reused() {
        let mut s = DeviceData::default();
        assert_eq!((s.new_profile_id(), s.new_profile_id()), (1, 2));
    }

    #[test]
    fn broken_or_empty_file_gives_defaults() {
        for text in ["", "{", "[]", "{}", "{\"applied\": 5}"] {
            assert_eq!(migrate(parse(text), text).unwrap_or_default(), Settings::default(), "{text:?}");
        }
        assert!(Settings::default().confirm_write);
    }

    #[test]
    fn missing_fields_keep_their_defaults() {
        let s = parse("{\"confirm_write\": false}");
        assert_eq!((s.watch_synapse, s.confirm_write, s.check_updates), (true, false, true));
    }

    #[test]
    fn wheel_volume_defaults_to_on_for_old_files() {
        assert!(parse("{\"confirm_write\": false}").wheel_volume);
        assert!(!parse("{\"wheel_volume\": false}").wheel_volume);
    }

    #[test]
    fn round_trips() {
        let s = Settings {
            devices: [(
                "PM1".into(),
                DeviceData {
                    pid: 0x0266,
                    name: Some("Desk".into()),
                    driver_mode: true,
                    profiles: vec![profile(1, Some(1))],
                    loaded: Some(1),
                    slots: BTreeMap::new(),
                    next_profile_id: 1,
                    macros: [(0x8000, Macro { name: "ab".into(), events: vec![Event::Key { key: 31, down: true }, Event::Delay { ms: 20 }], written: true })].into(),
                    snap_tap_bound: true,
                    gamepad_toggle_bound: true,
                },
            )]
            .into(),
            legacy: [(0x02A6, DeviceData { pid: 0x02A6, profiles: vec![profile(2, None)], ..Default::default() })].into(),
            gamepad_defaults: true,
            confirm_write: false,
            close_action: CloseAction::Tray,
            watch_synapse: false,
            autostart_offered: true,
            check_updates: false,
            language: Some("ru".into()),
            dev_mode: true,
            dev_log_size: 2000,
            wheel_volume: false,
            unverified_writes: true,
            dev_panel: Some(DevPanel { open: false, dock: Dock::Bottom, size: 300 }),
            dev_window: Some(DevWindow { x: 10.0, y: 20.0, w: 800.0, h: 600.0 }),
            dev_recent: vec!["get_mode".into()],
            dev_traffic: Some(DevTraffic { columns: vec!["time".into(), "name".into()], show: "e".into(), background: true }),
            last_device: Some("PM1".into()),
            users: [("S-1-5-21-1-2-3-1001".into(), User { tray_autostart: false, legacy_declined: true })].into(),
            legacy_asked: true,
        };
        assert_eq!(parse(&serde_json::to_string(&s).unwrap()), s);
    }

    #[test]
    fn unreadable_console_history_and_traffic_view_are_dropped() {
        let s = parse("{\"dev_recent\": 5, \"dev_traffic\": [1], \"confirm_write\": false}");
        assert_eq!((s.dev_recent.is_empty(), s.dev_traffic, s.confirm_write), (true, None, false));
    }

    #[test]
    fn new_fields_have_defaults() {
        let s = parse("{}");
        assert_eq!((s.close_action, s.watch_synapse, s.autostart_offered), (CloseAction::Ask, true, false));
    }

    #[test]
    fn unknown_close_action_is_ask_and_keeps_the_rest() {
        let s = parse("{\"close_action\": \"minimize\", \"confirm_write\": false, \"watch_synapse\": false}");
        assert_eq!((s.close_action, s.confirm_write, s.watch_synapse), (CloseAction::Ask, false, false));
    }

    #[test]
    fn an_unreadable_dev_panel_is_dropped_and_keeps_the_rest() {
        let s = parse("{\"dev_panel\": {\"open\": true, \"dock\": \"nowhere\", \"size\": 1}, \"confirm_write\": false}");
        assert_eq!((s.dev_panel, s.confirm_write), (None, false));
    }

    #[test]
    fn reads_close_action() {
        assert_eq!(parse("{\"close_action\": \"tray\"}").close_action, CloseAction::Tray);
        assert_eq!(parse("{\"close_action\": \"exit\"}").close_action, CloseAction::Exit);
    }

    #[test]
    fn profile_without_snap_tap_reads_as_off() {
        let p: Profile = serde_json::from_str(r#"{"id": 1, "name": "p"}"#).unwrap();
        assert_eq!(p.snap_tap, SnapTap::default());
        assert!(!p.snap_tap.enabled);
    }

    #[test]
    fn snap_tap_groups_in_the_profile() {
        let p: Profile = serde_json::from_str(r#"{"snap_tap": {"enabled": true, "groups": [{"keys": [31, 33], "rule": "deeper"}]}}"#).unwrap();
        assert!(p.snap_tap.enabled);
        assert_eq!(p.snap_tap.groups, [SnapGroup { keys: vec![31, 33], rule: SnapRule::Deeper }]);
    }

    #[test]
    fn names_and_last_device_round_trip() {
        let mut s = Settings::default();
        s.devices.insert("K".into(), DeviceData { pid: 0x0266, name: Some("Desk".into()), ..Default::default() });
        s.last_device = Some("K".into());
        let back: Settings = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(back.devices["K"].name.as_deref(), Some("Desk"));
        assert_eq!(back.last_device.as_deref(), Some("K"));
    }
    #[test]
    fn saves_a_profile_compactly() {
        let layer = || (1..=103u8).filter_map(|k| Some((k, crate::stored::factory(k)?))).collect::<BTreeMap<_, _>>();
        let snap = Snapshot { normal: layer(), hypershift: layer(), look: None };
        let rapid = (1..=103).map(|k| (k, Rapid { enabled: true, press: 1.0, release: 1.0, continuous: false })).collect();
        let custom = Some((1..=103).map(|k| (k, [255, 64, 128])).collect());
        let p = Profile { id: 1, name: "Игры".into(), slot: Some(1), data: snap.clone(), rapid, snap_tap: SnapTap::default(), gamepad: Default::default(), continuous: false, custom };
        let d = DeviceData { pid: 0x0266, profiles: vec![p], slots: BTreeMap::from([(1, snap)]), ..Default::default() };
        let s = Settings { devices: BTreeMap::from([("K".into(), d)]), ..Default::default() };
        let text = crate::stored::to_text(&s).unwrap();
        assert!(text.lines().count() < 80, "{text}");
        assert_eq!(parse(&text), s);
    }
}
