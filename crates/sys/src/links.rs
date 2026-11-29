//! Pages the app opens in the user's browser or in Windows Settings.

use serde::Deserialize;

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
