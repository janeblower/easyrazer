//! Registering, removing, starting and stopping the service through the SCM.

use crate::{data, sys};
use easyrazer_api::SERVICE_NAME;
use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};
use windows_service::service::{
    ServiceAccess, ServiceAction, ServiceActionType, ServiceErrorControl, ServiceFailureActions,
    ServiceFailureResetPeriod, ServiceInfo, ServiceSidType, ServiceStartType, ServiceState,
    ServiceType,
};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

const DISPLAY_NAME: &str = "EasyRazer";
const DESCRIPTION: &str = "Runs EasyRazer for Razer analog keyboards: reads the keyboard, applies settings and types through the virtual keyboard.";
const WAIT: Duration = Duration::from_secs(30);

fn other(e: windows_service::Error) -> io::Error {
    match e {
        windows_service::Error::Winapi(e) => e,
        e => io::Error::other(e),
    }
}

/// Refuses to register an executable that anyone but SYSTEM, administrators and
/// TrustedInstaller could replace: it would run as SYSTEM.
fn check_location(exe: &Path) -> io::Result<()> {
    let dir = exe
        .parent()
        .ok_or_else(|| io::Error::other("executable has no directory"))?;
    for path in [dir, exe] {
        if let Some(sid) = sys::foreign_writer(&sys::security_of(path)?) {
            let message = format!(
                "{} is writable by {sid}; install into Program Files",
                path.display()
            );
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, message));
        }
    }
    Ok(())
}

pub fn install() -> io::Result<()> {
    let exe = std::env::current_exe()?;
    check_location(&exe)?;
    let info = ServiceInfo {
        name: SERVICE_NAME.into(),
        display_name: DISPLAY_NAME.into(),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: exe,
        launch_arguments: vec![OsString::from("run")],
        dependencies: vec![],
        account_name: None,
        account_password: None,
    };
    let manager = ServiceManager::local_computer(
        None::<&str>,
        ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
    )
    .map_err(other)?;
    let access = ServiceAccess::QUERY_CONFIG
        | ServiceAccess::CHANGE_CONFIG
        | ServiceAccess::QUERY_STATUS
        | ServiceAccess::START;
    let service = match manager.open_service(SERVICE_NAME, access) {
        Ok(service) => {
            service.change_config(&info).map_err(other)?;
            service
        }
        Err(_) => manager.create_service(&info, access).map_err(other)?,
    };
    service.set_description(DESCRIPTION).map_err(other)?;
    service
        .set_config_service_sid_info(ServiceSidType::Unrestricted)
        .map_err(other)?;
    let restart = |seconds| ServiceAction {
        action_type: ServiceActionType::Restart,
        delay: Duration::from_secs(seconds),
    };
    service
        .update_failure_actions(ServiceFailureActions {
            reset_period: ServiceFailureResetPeriod::After(Duration::from_secs(24 * 3600)),
            reboot_msg: None,
            command: None,
            actions: Some(vec![restart(5), restart(30), restart(60)]),
        })
        .map_err(other)?;
    let root = data::root()?;
    if let Some((aside, why)) = data::prepare(&root)? {
        println!(
            "moved untrusted {} to {} ({why})",
            root.display(),
            aside.display()
        );
    }
    Ok(())
}

fn wait_for(service: &windows_service::service::Service, state: ServiceState) -> io::Result<()> {
    let deadline = Instant::now() + WAIT;
    loop {
        if service.query_status().map_err(other)?.current_state == state {
            return Ok(());
        }
        if Instant::now() > deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("service not {state:?}"),
            ));
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn open(access: ServiceAccess) -> io::Result<windows_service::service::Service> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .map_err(other)?;
    manager.open_service(SERVICE_NAME, access).map_err(other)
}

pub fn start() -> io::Result<()> {
    let service = open(ServiceAccess::START | ServiceAccess::QUERY_STATUS)?;
    if service.query_status().map_err(other)?.current_state != ServiceState::Running {
        service.start::<&str>(&[]).map_err(other)?;
    }
    wait_for(&service, ServiceState::Running)
}

fn stop_service(service: &windows_service::service::Service) -> io::Result<()> {
    if service.query_status().map_err(other)?.current_state != ServiceState::Stopped {
        service.stop().map_err(other)?;
    }
    wait_for(service, ServiceState::Stopped)
}

pub fn stop() -> io::Result<()> {
    stop_service(&open(ServiceAccess::STOP | ServiceAccess::QUERY_STATUS)?)
}

/// Stops and removes the service; settings in ProgramData stay.
pub fn uninstall() -> io::Result<()> {
    let service = open(ServiceAccess::STOP | ServiceAccess::QUERY_STATUS | ServiceAccess::DELETE)?;
    stop_service(&service)?;
    service.delete().map_err(other)
}
