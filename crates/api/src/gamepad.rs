//! The virtual gamepad's layout and what the window shows of it and of the hidshim driver.

use razer_core::layout::{self, Board};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The virtual keyboard among hidshim's packages.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeyboardDriver {
    Ready,
    /// Not there; installing the drivers again brings it.
    Missing,
    /// This build does not type through it.
    Unavailable,
}

/// What the window shows about the hidshim drivers.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DriverStatus {
    pub installed: bool,
    /// The pad's driver runs.
    pub ready: bool,
    /// HIDMaestro driver packages are still installed.
    pub legacy: bool,
    pub keyboard: KeyboardDriver,
    /// The engine installs and removes the drivers itself: the service, with them built in.
    /// Otherwise they come with the EasyRazer installer.
    pub manageable: bool,
}

#[rustfmt::skip]
pub const CONTROLS: [&str; 24] = [
    "left_up", "left_down", "left_left", "left_right", "left_click",
    "right_up", "right_down", "right_left", "right_right", "right_click",
    "a", "b", "x", "y", "lb", "rb", "lt", "rt", "back", "start",
    "dpad_up", "dpad_down", "dpad_left", "dpad_right",
];
#[rustfmt::skip]
pub const ANALOG_CONTROLS: [&str; 10] = [
    "left_up", "left_down", "left_left", "left_right",
    "right_up", "right_down", "right_left", "right_right", "lt", "rt",
];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub enabled: bool,
    pub bindings: BTreeMap<String, u8>,
    pub max_depth: BTreeMap<String, u8>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: false,
            max_depth: BTreeMap::new(),
            bindings: [
                ("left_up".into(), 18),
                ("left_down".into(), 32),
                ("left_left".into(), 31),
                ("left_right".into(), 33),
                ("lt".into(), 17),
                ("rt".into(), 19),
            ]
            .into(),
        }
    }
}

impl Config {
    pub fn validate(&self, board: Board) -> Result<(), String> {
        self.validate_depth()?;
        let keys = layout::keys(board);
        for (control, key) in &self.bindings {
            if !CONTROLS.contains(&control.as_str()) {
                return Err(format!("Unsupported gamepad control: {control}"));
            }
            if !keys.iter().any(|k| k.key == *key && k.editable) {
                return Err(format!("Unsupported gamepad key: {key}"));
            }
        }
        Ok(())
    }

    pub fn validate_depth(&self) -> Result<(), String> {
        let bad = |(id, depth): (&String, &u8)| {
            !ANALOG_CONTROLS.contains(&id.as_str()) || !(1..=100).contains(depth)
        };
        if self.max_depth.iter().any(bad) {
            return Err(
                "Gamepad maximum depth must be 1–100% for a stick direction or trigger".into(),
            );
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Input {
    pub depth: Vec<u8>,
    pub running: bool,
    pub error: Option<String>,
}

impl Default for Input {
    fn default() -> Self {
        Self {
            depth: vec![0; 256],
            running: false,
            error: None,
        }
    }
}
