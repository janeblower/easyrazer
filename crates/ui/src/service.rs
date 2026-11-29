//! The window's way to the engine: the EasyRazer service over its pipe.

use easyrazer_api::{Api, Client, Level, Notice, Notices, Options, PIPE_NAME, Request, Role, Trust};
use serde::de::DeserializeOwned;

use crate::text::VERSION;

pub struct Service(Client);

/// What the engine says without being asked.
pub struct Events(Notices);

impl Events {
    /// The next notice; `None` once the engine is gone for good.
    pub fn recv(&self) -> Option<Notice> {
        self.0.recv()
    }
}

impl Api for Service {
    fn call<T: DeserializeOwned>(&self, req: Request) -> Result<T, String> {
        self.0.call(req)
    }
}

impl Service {
    /// The level the service granted.
    pub fn level(&self) -> Option<Level> {
        self.0.level()
    }

    /// Asks for key depth and the HID log while the window shows them.
    pub fn subscribe(&self, depth: bool, hid_log: bool) {
        self.0.subscribe(depth, hid_log);
    }
}

/// Connects to the installed service, waiting for it up to 5 s.
pub fn connect() -> Result<(Service, Events), String> {
    let trust = trust().ok_or_else(|| "the EasyRazer service is not installed: run the installer".to_string())?;
    let options = Options { name: PIPE_NAME.into(), role: Role::Window, version: VERSION.into(), trust };
    let (client, notices) = Client::connect(options).map_err(|e| format!("{}: {e}", easyrazer_api::UNAVAILABLE))?;
    Ok((Service(client), Events(notices)))
}

/// Whether the window may run in this process, not started by the service: only a debug build
/// against `easyrazer-service --console`.
pub fn console() -> bool {
    cfg!(debug_assertions) && std::env::var("EASYRAZER_SERVICE").is_ok_and(|v| v == "console")
}

fn trust() -> Option<Trust> {
    if easyrazer_api::service_installed() {
        return Some(Trust::Service);
    }
    #[cfg(debug_assertions)]
    if console() {
        return Some(Trust::Console);
    }
    None
}
