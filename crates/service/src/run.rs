//! The service's life: under the SCM or in a console, serving the pipe until told to stop.

use crate::data;
use easyrazer_api::{Handler, PIPE_NAME, Peer, SERVICE_NAME, Server};
use std::ffi::OsString;
use std::io;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;
use windows_service::service::{
    PowerEventParam, ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState,
    ServiceStatus, ServiceType, SessionChangeParam,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::{define_windows_service, service_dispatcher};
use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_PIPE_BUSY};

pub const VERSION: &str = match option_env!("EASYRAZER_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};

const PIPE_RETRY: Duration = Duration::from_secs(5);
/// Covers the server's 5 s wait for calls in flight.
const STATUS_WAIT: Duration = Duration::from_secs(10);
/// Windows ends the process about 5 s after a console close event; finish before that.
const CLOSE_WAIT: Duration = Duration::from_millis(4500);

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
        Ok(prepared) => {
            crate::log::init(Some(&data::logs(&prepared.root)), console);
            if let Some((aside, why)) = prepared.moved {
                let (root, aside) = (root.display(), aside.display());
                error!("moved untrusted {root} to {aside} ({why})");
            }
            if prepared.root != root {
                let (root, used) = (root.display(), prepared.root.display());
                error!("could not move untrusted {root} aside; using {used}");
            }
        }
        Err(e) => error!("cannot prepare {}: {e}", root.display()),
    }
}

/// The name is held by someone else: an earlier instance still closing, or a squatter.
fn name_taken(e: &io::Error) -> bool {
    [ERROR_ACCESS_DENIED, ERROR_PIPE_BUSY]
        .map(|c| Some(c as i32))
        .contains(&e.raw_os_error())
}

/// Serves the pipe until `Control::Stop`. A taken pipe name is retried every 5 s, never
/// joined: whoever holds it is not us. `running` is called once serving or retrying,
/// `stopping` when the stop begins; calls in flight get up to 5 s after it.
fn serve(
    controls: Receiver<Control>,
    console: bool,
    running: impl FnOnce(),
    stopping: impl FnOnce(),
) -> io::Result<()> {
    crate::log::init(None, console);
    prepare_data(console);
    info!("EasyRazer service {VERSION} starting");
    let mut running = Some(running);
    let server = loop {
        match Server::start(PIPE_NAME, VERSION, Arc::new(Service)) {
            Ok(server) => break server,
            Err(e) if name_taken(&e) => error!("cannot create {PIPE_NAME}: {e}"),
            Err(e) => {
                error!("cannot serve {PIPE_NAME}: {e}");
                return Err(e);
            }
        }
        if let Some(running) = running.take() {
            running();
        }
        match controls.recv_timeout(PIPE_RETRY) {
            Ok(Control::Stop) | Err(RecvTimeoutError::Disconnected) => {
                stopping();
                return Ok(());
            }
            Ok(_) | Err(RecvTimeoutError::Timeout) => {}
        }
    };
    if let Some(running) = running.take() {
        running();
    }
    info!("serving {PIPE_NAME}");
    for control in controls {
        match control {
            Control::Stop => break,
            Control::Session(change) => {
                let session = change.notification.session_id;
                info!("session {session}: {:?}", change.reason)
            }
            Control::Power(event) => info!("power: {event:?}"),
        }
    }
    info!("stopping");
    stopping();
    drop(server);
    info!("stopped");
    Ok(())
}

static CONSOLE: OnceLock<Sender<Control>> = OnceLock::new();
static DONE: Mutex<bool> = Mutex::new(false);
static DONE_CHANGED: Condvar = Condvar::new();

pub fn console() -> io::Result<()> {
    let (controls, receiver) = mpsc::channel();
    let _ = CONSOLE.set(controls);
    if let Err(e) = crate::sys::on_ctrl_c(|| {
        if let Some(controls) = CONSOLE.get() {
            let _ = controls.send(Control::Stop);
        }
        // Returning lets Windows end the process on a close event; wait for `serve` first.
        let done = DONE.lock().unwrap_or_else(|e| e.into_inner());
        let _ = DONE_CHANGED.wait_timeout_while(done, CLOSE_WAIT, |done| !*done);
    }) {
        eprintln!("cannot catch Ctrl+C: {e}");
    }
    let result = serve(receiver, true, || {}, || {});
    *DONE.lock().unwrap_or_else(|e| e.into_inner()) = true;
    DONE_CHANGED.notify_all();
    result
}

define_windows_service!(ffi_service_main, service_main);

pub fn dispatch() -> windows_service::Result<()> {
    service_dispatcher::start(SERVICE_NAME, ffi_service_main)
}

fn service_main(_arguments: Vec<OsString>) {
    let (controls, receiver) = mpsc::channel();
    let handler = move |control| match control {
        ServiceControl::Stop | ServiceControl::Shutdown => {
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
    let report = |state, accept, exit_code| {
        let _ = status.set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: state,
            controls_accepted: accept,
            exit_code,
            checkpoint: 0,
            wait_hint: STATUS_WAIT,
            process_id: None,
        });
    };
    let ok = ServiceExitCode::Win32(0);
    let none = ServiceControlAccept::empty();
    report(ServiceState::StartPending, none, ok);
    let accept = ServiceControlAccept::STOP
        | ServiceControlAccept::SHUTDOWN
        | ServiceControlAccept::SESSION_CHANGE
        | ServiceControlAccept::POWER_EVENT;
    let result = serve(
        receiver,
        false,
        || report(ServiceState::Running, accept, ok),
        || report(ServiceState::StopPending, none, ok),
    );
    let exit_code = match result {
        Ok(()) => ok,
        Err(e) => ServiceExitCode::Win32(e.raw_os_error().map_or(1, |c| c as u32)),
    };
    report(ServiceState::Stopped, none, exit_code);
}
