//! The service's life: under the SCM or in a console, serving the pipe until told to stop.

use crate::data;
use crate::desktop::Desktop;
use crate::hub::Pump;
use crate::launch::Launcher;
use crate::tray::Trays;
use crate::watch::Watchers;
use crate::update::{self, Updater};
use easyrazer_api::{PIPE_NAME, SERVICE_NAME, Server};
use easyrazer_backend::serve::{Service, Shell};
use easyrazer_backend::{Backend, device, settings};
use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;
use windows_service::service::{
    PowerEventParam, ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState,
    ServiceStatus, ServiceType, SessionChangeParam, SessionChangeReason,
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

/// Readies the data directory and returns it; `None` leaves the settings where a user's copy
/// of the app keeps them, as for a console run without administrator rights.
fn prepare_data(console: bool) -> Option<PathBuf> {
    let root = match data::root() {
        Ok(root) => root,
        Err(e) => {
            error!("no ProgramData: {e}");
            return None;
        }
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
            Some(prepared.root)
        }
        Err(e) => {
            error!("cannot prepare {}: {e}", root.display());
            None
        }
    }
}

/// A keyboard left in driver mode types nothing, so a panic of the thread that runs the
/// service hands every keyboard back to its firmware before the process goes.
fn release_on_panic() {
    static SERVING: OnceLock<std::thread::ThreadId> = OnceLock::new();
    let _ = SERVING.set(std::thread::current().id());
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if SERVING.get() == Some(&std::thread::current().id()) {
            device::release_keyboard();
        }
        default(info);
    }));
}

/// Readies the engine with its settings in `data`; `Backend::start` then watches keyboards.
fn start_backend(
    data: Option<PathBuf>,
    console: bool,
) -> io::Result<(Arc<Backend>, mpsc::Receiver<easyrazer_api::Event>)> {
    if let Some(data) = data {
        settings::use_dir(data);
    }
    // A service has no user's desktop to type into; a console run is on one.
    device::set_send_input(console);
    if !console && let Err(e) = crate::sys::enable_privilege("SeShutdownPrivilege") {
        error!("cannot enable the sleep key: {e}");
    }
    Backend::new().map_err(io::Error::other)
}

/// Keeps the keyboards in hardware mode while nobody is logged on at the console.
fn park(backend: &Backend, parked: Option<bool>) {
    if let Some(parked) = parked
        && backend.set_parked(parked)
    {
        let what = if parked {
            "no user: keyboards in hardware mode"
        } else {
            "a user"
        };
        info!("console has {what}");
    }
}

/// What the clients may ask of the service beyond the engine: a window, the tray, and the
/// tray helper's reports.
fn shell(launcher: &Arc<Launcher>, trays: Option<Arc<Trays>>, updater: Arc<Updater>) -> Shell {
    let opens = launcher.clone();
    let (opened, ensure, quit, helper, gone) = (
        trays.clone(),
        trays.clone(),
        trays.clone(),
        trays.clone(),
        trays,
    );
    Shell {
        open_window: Box::new(move |peer| {
            let window = opens.open_window(peer).inspect_err(|e| {
                info!(
                    "no window for pid {} in session {}: {e}",
                    peer.pid, peer.session
                );
            })?;
            // The shortcut brings the tray back too, if the user ended it.
            if let Some(trays) = &opened {
                let _ = trays.ensure(peer);
            }
            Ok(window)
        }),
        ensure_tray: Box::new(move |peer| match &ensure {
            Some(trays) => trays.ensure(peer).inspect_err(|e| {
                info!(
                    "no tray for pid {} in session {}: {e}",
                    peer.pid, peer.session
                );
            }),
            None => Err("no tray helper in a console run".into()),
        }),
        tray_quit: Box::new(move |peer| match &quit {
            Some(trays) => trays.quit(peer),
            None => Err("no tray helper in a console run".into()),
        }),
        helper: Box::new(move |peer, msg| {
            if let Some(trays) = &helper {
                trays.helper(peer, msg);
            }
        }),
        gone: Box::new(move |peer| {
            if let Some(trays) = &gone {
                trays.gone(peer);
            }
        }),
        install_update: Box::new(move |peer| updater.start(peer)),
    }
}

/// A session notice, as it concerns the tray helpers and watchers: a user who logs on gets
/// them, one who leaves loses them, and the console or the desktop may have changed under the
/// running ones.
fn trays_changed(
    trays: &Arc<Trays>,
    watchers: &Arc<Watchers>,
    session: u32,
    change: &SessionChangeParam,
    ended: bool,
) {
    if ended {
        watchers.forget(session);
        trays.forget(session);
    }
    if matches!(
        change.reason,
        SessionChangeReason::SessionLogon | SessionChangeReason::ConsoleConnect
    ) {
        let (trays, watchers) = (trays.clone(), watchers.clone());
        std::thread::spawn(move || {
            watchers.start_for(session);
            trays.start_for(session);
        });
    }
    trays.refresh();
}

/// How long the engine waits for the drivers to come back before it starts without them.
const RESTORE_WAIT: Duration = Duration::from_secs(30);

/// Brings back the pads Windows dropped on restart and the keyboard's devnodes, then starts
/// the engine, which opens them; all off the thread that answers the SCM, so a restore that
/// hangs never holds up a stop.
fn restore_then_start(backend: Arc<Backend>) {
    use easyrazer_backend::gamepad::drivers;
    std::thread::spawn(move || {
        if drivers::manageable() {
            let (done, wait) = mpsc::channel();
            std::thread::spawn(move || {
                let _ = done.send(drivers::restore());
            });
            match wait.recv_timeout(RESTORE_WAIT) {
                Ok(Ok(())) => info!("drivers restored"),
                Ok(Err(e)) => error!("cannot restore the drivers: {e}"),
                Err(_) => error!("restoring the drivers takes too long; starting without them"),
            }
        } else {
            info!("drivers are not built in or not ours to restore here");
        }
        backend.start(false);
    });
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
    let data = prepare_data(console);
    info!("EasyRazer service {VERSION} starting");
    release_on_panic();
    let mut running = Some(running);
    // The engine starts only once the name is ours: a squatter holding it gets no keyboard
    // driven behind its back.
    let claimed = loop {
        match Server::claim(PIPE_NAME) {
            Ok(claimed) => break claimed,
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
    let updater = Updater::new(data.as_deref().filter(|_| !console));
    let (backend, events) = start_backend(data, console).inspect_err(|e| {
        error!("cannot start the engine: {e}");
    })?;
    let live = Arc::new(Desktop::new());
    // `--console` hears no session notices and runs in a user's session anyway.
    if !console {
        park(&backend, live.parked());
    }
    let exe = std::env::current_exe()?;
    let launcher = Arc::new(Launcher::new(&exe));
    // A console run is in a user's session and types and watches the wheel itself.
    let watchers = (!console).then(|| Arc::new(Watchers::new(&exe)));
    if let Some(w) = &watchers {
        let w = Arc::downgrade(w);
        live.watch_with(move || w.upgrade().is_none_or(|w| w.secure_desktop()));
    }
    let trays = watchers
        .as_ref()
        .map(|w| Trays::new(&exe, backend.clone(), live.clone(), w.clone()));
    let sees = live.clone();
    let service = Service::new(
        backend.clone(),
        Box::new(move |peer| sees.sees_input(peer)),
        |line| info!("{line}"),
    )
    .with_shell(shell(&launcher, trays.clone(), updater.clone()));
    let server = Arc::new(claimed.serve(VERSION, Arc::new(service)).inspect_err(|e| {
        error!("cannot serve {PIPE_NAME}: {e}");
    })?);
    launcher.attach(Arc::downgrade(&server));
    updater.attach(Arc::downgrade(&server));
    if let Some(trays) = &trays {
        trays.attach(Arc::downgrade(&server));
        let all = trays.clone();
        let watching = watchers.clone();
        std::thread::spawn(move || {
            if let Some(watchers) = watching {
                watchers.start_all();
            }
            all.start_all();
        });
    }
    let pump = Pump::start(events, Arc::downgrade(&server), live.clone()).inspect_err(|e| {
        error!("cannot start the event hub: {e}");
    })?;
    update::reopen_window(&updater, launcher.clone());
    restore_then_start(backend.clone());
    info!("serving {PIPE_NAME}");
    for control in controls {
        match control {
            Control::Stop => break,
            Control::Session(change) => {
                let session = change.notification.session_id;
                info!("session {session}: {:?}", change.reason);
                let outcome = live.session_changed(&change);
                if outcome.ended {
                    launcher.forget(session);
                }
                park(&backend, outcome.parked);
                if let (Some(trays), Some(watchers)) = (&trays, &watchers) {
                    trays_changed(trays, watchers, session, &change, outcome.ended);
                }
            }
            Control::Power(event) => info!("power: {event:?}"),
        }
    }
    info!("stopping");
    stopping();
    if let Some(trays) = &trays {
        trays.quit_all();
    }
    if let Some(watchers) = &watchers {
        watchers.quit_all();
    }
    drop(pump);
    drop(server);
    backend.shutdown();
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
