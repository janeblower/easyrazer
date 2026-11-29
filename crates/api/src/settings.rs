//! Parts of the app's settings the window edits and reads back.

use razer_core::macros::Event;
use razer_core::rapid::SnapGroup;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CloseAction {
    #[default]
    Ask,
    Tray,
    Exit,
}

/// Rapid Trigger of one key in mm; kept while off, so turning it back on brings the values back.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Rapid {
    pub enabled: bool,
    pub press: f32,
    pub release: f32,
    #[serde(default)]
    pub continuous: bool,
}

/// Snap Tap of a profile; the groups stay while it is off, so Fn+LShift brings them back.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SnapTap {
    pub enabled: bool,
    pub groups: Vec<SnapGroup>,
}

/// A macro of the app's library; the keyboard keeps only its body, under the library's id.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Macro {
    pub name: String,
    pub events: Vec<Event>,
    /// The keyboard's flash holds these events.
    pub written: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Dock {
    Left,
    Right,
    Bottom,
    Window,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DevPanel {
    pub open: bool,
    pub dock: Dock,
    /// Logical px across the dock.
    pub size: u32,
}

impl Default for DevPanel {
    fn default() -> Self {
        Self {
            open: true,
            dock: Dock::Right,
            size: 420,
        }
    }
}

/// Logical px of the separate developer window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DevWindow {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

/// How the developer traffic log is shown; names as the window keys its texts by.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DevTraffic {
    pub columns: Vec<String>,
    pub show: String,
    pub background: bool,
}

/// Lines the developer console keeps for recall.
pub const DEV_RECENT_MAX: usize = 20;

pub const DEV_LOG_SIZE: usize = 10_000;
/// Bounds of `dev_log_size`: entries hold whole reports, and every window keeps a copy.
pub const DEV_LOG_SIZES: std::ops::RangeInclusive<usize> = 1000..=50_000;
