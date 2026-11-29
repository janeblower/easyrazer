//! The service's life: under the SCM or in a console, serving the pipe until told to stop.

use crate::data;
use easyrazer_api::{Handler, PIPE_NAME, Peer, SERVICE_NAME, Server};
use std::ffi::OsString;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use windows_service::service::{
    PowerEventParam, ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState,
    ServiceStatus, ServiceType, SessionChangeParam,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::{define_windows_service, service_dispatcher};

pub const VERSION: &str = match option_env!("EASYRAZER_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};

const PIPE_RETRY: Duration = Duration::from_secs(5);

pub enum Control {
    Stop,
    Session(SessionChangeParam),
    Power(PowerEventParam),
}

struct Service;

impl Handler for Service {
    fn ping(&self, _: &Peer) -> Result<String, String> {
        Ok("pong".into())
    }

    fn echo_high(&self, _: &Peer, text: String) -> Result<String, String> {
        Ok(text)
    }

    fn log(&self, line: &str) {
        info!("{line}");
    }
}

fn prepare_data(console: bool) {
    let root = match data::root() {
        Ok(root) => root,
        Err(e) => return error!("no ProgramData: {e}"),
    };
    match data::prepare(&root) {
        Ok(moved) => {
            crate::log::init(Some(&data::logs(&root)), console);
            if let Some((aside, why)) = moved {
                error!(
                    "moved untrusted {} to {} ({why})",
                    root.display(),
                    aside.display()
                );
            }
        }
        Err(e) => error!("cannot prepare {}: {e}", root.display()),
    }
}

/// Serves the pipe until `Control::Stop`. A taken pipe name is retried every 5 s, never
/// joined: whoever holds it is not us.
fn serve(controls: Receiver<Control>, console: bool) {
    crate::log::init(None, console);
    prepare_data(console);
    info!("EasyRazer service {VERSION} starting");
    let _server = loop {
        match Server::start(PIPE_NAME, VERSION, Arc::new(Service)) {
            Ok(server) => break server,
            Err(e) => error!("cannot create {PIPE_NAME}: {e}"),
        }
        match controls.recv_timeout(PIPE_RETRY) {
            Ok(Control::Stop) | Err(RecvTimeoutError::Disconnected) => return,
            Ok(_) | Err(RecvTimeoutError::Timeout) => {}
        }
    };
    info!("serving {PIPE_NAME}");
    for control in controls {
        match control {
            Control::Stop => break,
            Control::Session(change) => {
                info!(
                    "session {}: {:?}",
                    change.notification.session_id, change.reason
                )
            }
            Control::Power(event) => info!("power: {event:?}"),
        }
    }
    info!("stopping");
}

static CONSOLE: OnceLock<Sender<Control>> = OnceLock::new();

pub fn console() {
    let (controls, receiver) = mpsc::channel();
    let _ = CONSOLE.set(controls);
    if let Err(e) = crate::sys::on_ctrl_c(|| {
        if let Some(controls) = CONSOLE.get() {
            let _ = controls.send(Control::Stop);
        }
    }) {
        eprintln!("cannot catch Ctrl+C: {e}");
    }
    serve(receiver, true);
}

define_windows_service!(ffi_service_main, service_main);

pub fn dispatch() -> windows_service::Result<()> {
    service_dispatcher::start(SERVICE_NAME, ffi_service_main)
}

fn service_main(_arguments: Vec<OsString>) {
    let (controls, receiver) = mpsc::channel();
    let handler = move |control| match control {
        ServiceControl::Stop | ServiceControl::Shutdown | ServiceControl::Preshutdown => {
            let _ = controls.send(Control::Stop);
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::SessionChange(change) => {
            let _ = controls.send(Control::Session(change));
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::PowerEvent(event) => {
            let _ = controls.send(Control::Power(event));
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    };
    let status = match service_control_handler::register(SERVICE_NAME, handler) {
        Ok(status) => status,
        Err(e) => {
            crate::log::init(None, false);
            prepare_data(false);
            return error!("cannot register the control handler: {e}");
        }
    };
    let report = |state, accept| {
        let _ = status.set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: state,
            controls_accepted: accept,
            exit_code: ServiceExitCode::Win32(0),
            checkpoint: 0,
            wait_hint: Duration::from_secs(10),
            process_id: None,
        });
    };
    report(
        ServiceState::Running,
        ServiceControlAccept::STOP
            | ServiceControlAccept::SHUTDOWN
            | ServiceControlAccept::SESSION_CHANGE
            | ServiceControlAccept::POWER_EVENT,
    );
    serve(receiver, false);
    report(ServiceState::Stopped, ServiceControlAccept::empty());
}
