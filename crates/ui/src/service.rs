//! The window's way to the engine: the EasyRazer service over its pipe, or, where no service is
//! installed, the backend in this process as before the service existed.

use std::sync::Arc;
use std::sync::mpsc::Receiver;

use easyrazer_api::{Api, Client, Event, Level, Notice, Notices, Options, PIPE_NAME, Peer, Request, Role, Trust, dispatch};
use easyrazer_backend::Backend;
use easyrazer_backend::serve;
use serde::de::DeserializeOwned;

use crate::text::VERSION;

pub enum Service {
    Remote(Client),
    Local { serve: serve::Service, peer: Peer, backend: Arc<Backend> },
}

/// What the engine says without being asked.
pub enum Events {
    Remote(Notices),
    Local(Receiver<Event>),
}

impl Events {
    /// The next notice; `None` once the engine is gone for good.
    pub fn recv(&self) -> Option<Notice> {
        match self {
            Events::Remote(notices) => notices.recv(),
            Events::Local(events) => events.recv().ok().map(Notice::Event),
        }
    }
}

impl Api for Service {
    fn call<T: DeserializeOwned>(&self, req: Request) -> Result<T, String> {
        match self {
            Service::Remote(client) => client.call(req),
            Service::Local { serve, peer, .. } => serde_json::from_value(dispatch(serve, peer, req)?).map_err(|e| e.to_string()),
        }
    }
}

impl Service {
    /// The service is installed: it owns the keyboards, and this window only talks to it.
    pub fn remote(&self) -> bool {
        matches!(self, Service::Remote(_))
    }

    /// The level the service granted; always High in this process.
    pub fn level(&self) -> Option<Level> {
        match self {
            Service::Remote(client) => client.level(),
            Service::Local { .. } => Some(Level::High),
        }
    }

    /// Asks for key depth and the HID log while the window shows them.
    pub fn subscribe(&self, depth: bool, hid_log: bool) {
        if let Service::Remote(client) = self {
            client.subscribe(depth, hid_log);
        }
    }

    /// Restores every keyboard this process drives before it exits.
    pub fn shutdown(&self) {
        if let Service::Local { backend, .. } = self {
            backend.shutdown();
        }
    }
}

/// The service when it is installed, waiting for it up to 5 s; the backend in this process
/// otherwise. Two engines must never drive one keyboard, so an installed service is never
/// stood in for.
pub fn connect() -> Result<(Service, Events), String> {
    if let Some(trust) = trust() {
        let options = Options { name: PIPE_NAME.into(), role: Role::Window, version: VERSION.into(), trust };
        let (client, notices) = Client::connect(options).map_err(|e| format!("{}: {e}", easyrazer_api::UNAVAILABLE))?;
        return Ok((Service::Remote(client), Events::Remote(notices)));
    }
    let (backend, events) = Backend::new()?;
    release_on_panic();
    // No wait for the window: what the first connect reports stays queued until it reads.
    backend.start(false);
    // The window is the whole app here, so it sees everything, as before the service.
    let serve = serve::Service::new(backend.clone(), Box::new(|_| true), |_| {});
    let peer = Peer { pid: std::process::id(), level: Level::High, sid: String::new(), session: 0, role: Role::Window };
    Ok((Service::Local { serve, peer, backend }, Events::Local(events)))
}

/// The keyboards are this process's to drive: a panic of the main thread hands them back to
/// their firmware before the process goes; elsewhere panics are caught and the engine restarts.
fn release_on_panic() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if std::thread::current().name() == Some("main") {
            easyrazer_backend::device::release_keyboard();
        }
        default_hook(info);
    }));
}

fn trust() -> Option<Trust> {
    if easyrazer_api::service_installed() {
        return Some(Trust::Service);
    }
    // `easyrazer-service --console` for development.
    #[cfg(debug_assertions)]
    if std::env::var("EASYRAZER_SERVICE").is_ok_and(|v| v == "console") {
        return Some(Trust::Console);
    }
    None
}
