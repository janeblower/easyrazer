//! What requests take and answer: keyboards, profiles, macros, lighting and settings as the
//! window sees them.

use crate::settings::{DevPanel, DevTraffic, DevWindow, Macro, Rapid, SnapTap};
use razer_core::analog::Analog;
use razer_core::binding::Action;
use razer_core::lighting::{EffectInfo, Look, Rgb};
use razer_core::profiles::RawKey;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::Duration;

/// The press-point scale of a model and what its firmware runs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AnalogInfo {
    /// Threshold and depth 0.
    pub zero_mm: f32,
    /// Threshold and depth 255.
    pub full_mm: f32,
    /// Press points the window offers.
    pub range: [f32; 2],
    /// Press points the firmware keeps to in hardware mode, if narrower than `range`.
    pub hw_range: Option<[f32; 2]>,
    /// Rapid Trigger and Snap Tap run in the firmware in hardware mode.
    pub firmware_rapid: bool,
}

impl From<&Analog> for AnalogInfo {
    fn from(a: &Analog) -> Self {
        Self {
            zero_mm: a.zero_mm,
            full_mm: a.full_mm,
            range: a.range,
            hw_range: a.hw_range,
            firmware_rapid: a.firmware_rapid,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Status {
    /// The keyboard this is about; `None` before any was met.
    pub id: Option<String>,
    pub device: bool,
    pub synapse: bool,
    /// Driver mode chosen in the app: the host engine types, Rapid Trigger works.
    pub driver_mode: bool,
    pub profile: Option<u32>,
    pub profile_name: Option<String>,
    pub model: Option<String>,
    /// The model is checked on hardware; others get RAM writes only when the settings allow.
    pub verified: bool,
    /// The keyboard's press-point scale and what its firmware runs.
    pub analog: Option<AnalogInfo>,
    /// Restoring applied settings after a connect failed; reported once.
    pub error: Option<String>,
    /// Another program reads the key depth alongside the engine, so it types in hardware mode
    /// in privileged contexts.
    #[serde(default)]
    pub depth_shared: bool,
    /// The loaded profile was read from the keyboard and not accepted yet: the engine does not
    /// run its remaps, mouse buttons and macros.
    #[serde(default)]
    pub untrusted: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DeviceEntry {
    pub id: String,
    pub name: String,
    pub model: String,
    pub connected: bool,
    pub driver_mode: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DevicesView {
    pub devices: Vec<DeviceEntry>,
    /// PID of a Razer keyboard without a description.
    pub unsupported: Option<u16>,
    pub last: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MacroState {
    pub macros: BTreeMap<u16, Macro>,
    /// Free bytes in the keyboard's macro store.
    pub free: Option<u32>,
}

/// The loaded profile's Hypershift layer as the window edits it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Hypershift {
    pub values: BTreeMap<u8, f32>,
    /// `None` for what the app cannot show, such as the Fn key.
    pub bindings: BTreeMap<u8, Option<Action>>,
    /// Keys that differ from the profile's slot.
    pub unsaved: Vec<u8>,
}

/// Hypershift edits from the window.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct HypershiftEdits {
    pub values: Vec<(u8, f32)>,
    pub bindings: Vec<(u8, Action)>,
}

impl HypershiftEdits {
    pub fn is_empty(&self) -> bool {
        self.values.is_empty() && self.bindings.is_empty()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LightingState {
    pub effects: Vec<EffectInfo>,
    pub applied: Option<Look>,
    /// What the keyboard's flash holds; `None` when unknown or unreadable.
    pub saved: Option<Look>,
    pub dynamic_lighting: bool,
    /// The lamps are handed to Windows.
    pub delegated: bool,
    pub custom: Option<BTreeMap<u8, Rgb>>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ProfileView {
    pub id: u32,
    pub name: String,
    pub slot: Option<u8>,
    /// Differs from its slot.
    pub unsaved: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ProfilesView {
    pub profiles: Vec<ProfileView>,
    pub loaded: Option<u32>,
    /// The slot the keyboard starts with without the app.
    pub startup: Option<u8>,
    pub free_slot: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum ApplyResult {
    Ok { key: u8, mm: f32 },
    Unconfirmed { key: u8, mm: f32 },
    Error { key: u8, message: String },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum BindResult {
    Ok { key: u8, action: Option<Action> },
    Unconfirmed { key: u8, action: Option<Action> },
    Error { key: u8, message: String },
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Actuation {
    pub values: BTreeMap<u8, f32>,
    /// Keys whose press point a replug would reset.
    pub unsaved: Vec<u8>,
    /// Rapid Trigger per key, from the app's settings.
    pub rapid: BTreeMap<u8, Rapid>,
    /// Snap Tap of the loaded profile.
    pub snap: SnapTap,
    /// Firmware continuous Rapid Trigger of the loaded profile.
    pub continuous: bool,
    /// `null` for a binding the app cannot show, such as the Fn key.
    pub bindings: BTreeMap<u8, Option<Action>>,
    pub unsaved_bindings: Vec<u8>,
    pub hypershift: Hypershift,
    /// Id of the loaded profile the table belongs to.
    pub profile: Option<u32>,
}

/// Edits sent to the keyboard without saving them to a slot.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Edits {
    pub changes: Vec<(u8, f32)>,
    pub rapid: BTreeMap<u8, Rapid>,
    pub snap: Option<SnapTap>,
    pub continuous: Option<bool>,
    pub bindings: Vec<(u8, Action)>,
    pub hypershift: HypershiftEdits,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct WriteResult {
    pub results: Vec<ApplyResult>,
    pub unsaved: Vec<u8>,
    pub bindings: Vec<BindResult>,
    pub unsaved_bindings: Vec<u8>,
    pub hypershift: Hypershift,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AppSettings {
    pub watch_synapse: bool,
    pub confirm_write: bool,
    pub check_updates: bool,
    pub language: Option<String>,
    pub dev_mode: bool,
    pub dev_log_size: usize,
    pub unverified_writes: bool,
    pub wheel_volume: bool,
    pub dev_panel: Option<DevPanel>,
    pub dev_window: Option<DevWindow>,
    pub dev_recent: Vec<String>,
    pub dev_traffic: Option<DevTraffic>,
    /// The service drives a virtual gamepad.
    pub gamepad: bool,
}

/// What the tray menu needs from the service.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TrayInfo {
    pub lang: String,
    /// The service brings the tray up when this user logs on.
    pub tray_autostart: bool,
    /// Some keyboard is in driver mode.
    pub driver_mode: bool,
}

/// A keyboard whose wheel the tray helper watches: the service's number for it and the
/// interfaces Raw Input names it by.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnitInfo {
    pub id: u64,
    pub pid: u16,
    pub container: Option<String>,
}

/// The window the service opened, or found open, in the asking client's session.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct WindowOpened {
    /// For `AllowSetForegroundWindow`.
    pub pid: u32,
}

/// Where an update the service installs has got to.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum UpdateStage {
    /// The installer is coming down; `total` is 0 when the server did not say how large it is.
    Downloading { done: u64, total: u64 },
    Verifying,
    /// The installer runs; the service, the tray and the window end and come back new.
    Installing,
    Failed(String),
}

/// The settings taken over from the app before the service.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Migrated {
    pub keyboards: usize,
    pub profiles: usize,
}

/// What the old settings would bring over, for the user to see before saying yes.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LegacySummary {
    pub keyboards: usize,
    pub profiles: usize,
    pub macros: usize,
    /// Keys doing something other than their own key, in every profile.
    pub bindings: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ImportView {
    pub view: ProfilesView,
    pub name: String,
    pub dropped: usize,
}

/// Why keys go out through `SendInput`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeyPathWhy {
    /// The first status check has not answered yet.
    Checking,
    NotInstalled,
    /// The driver is there, but only the service, running as SYSTEM, may claim it.
    NeedsService,
    /// The installed driver speaks a protocol this EasyRazer does not.
    Incompatible,
    /// A claim failed or the driver did; the next try is in `retry_in`.
    Error {
        retry_in: Duration,
    },
    /// Not claimed yet.
    Starting,
}

/// The way keys go out while the engine runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeyPath {
    Driver,
    SendInput(KeyPathWhy),
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub model: String,
    pub vid: u16,
    pub pid: u16,
    pub interface: i32,
    pub tid: u8,
    pub lighting_protocol: String,
    pub led: u8,
    pub lamp_array: bool,
    pub mode: Option<u8>,
    pub startup_slot: Option<u8>,
    pub loaded_profile: Option<u32>,
    pub firmware: Option<String>,
    pub serial: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DevKey {
    pub name: String,
    pub normal: Option<RawKey>,
    pub hypershift: Option<RawKey>,
}
