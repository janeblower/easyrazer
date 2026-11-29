//! Key maps the window draws, straight from razer-core: the service is not asked for them.

use razer_core::devices;
use razer_core::keymap;
use razer_core::layout::{self as kb_layout, Board, LayoutKey};
use std::collections::BTreeMap;

#[derive(Clone, Debug)]
pub struct KeyView {
    /// Key name from `keymap`, empty for lighting zones.
    pub name: &'static str,
    pub key: LayoutKey,
}

fn key_views(keys: Vec<LayoutKey>) -> Vec<KeyView> {
    keys.into_iter()
        .map(|key| KeyView {
            name: keymap::name(key.key).unwrap_or(""),
            key,
        })
        .collect()
}

/// The keys of a model's map; the full-size board for an unknown model.
pub fn layout(model: Option<&str>) -> Vec<KeyView> {
    let spec = devices::all()
        .iter()
        .find(|d| model == Some(d.name.as_str()));
    key_views(kb_layout::keys(spec.map_or(Board::Full, |d| d.layout)))
}

pub fn lighting_layout() -> Vec<KeyView> {
    key_views(kb_layout::lighting_keys())
}

/// Every command the developer console knows by name.
pub fn dev_commands() -> BTreeMap<String, razer_core::registry::CommandInfo> {
    razer_core::registry::all().clone()
}
