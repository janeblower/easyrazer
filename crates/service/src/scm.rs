//! Registering, removing, starting and stopping the service through the SCM.

use crate::{data, sys};
use easyrazer_api::SERVICE_NAME;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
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

/// Whether `path` lies inside `dir`; both already resolved, compared without case.
fn is_inside(path: &Path, dir: &Path) -> bool {
    let lower = |p: &Path| p.to_string_lossy().to_lowercase();
    Path::new(&lower(path)).starts_with(lower(dir))
        && path.components().count() > dir.components().count()
}

/// `path` without the `\\?\` prefix `canonicalize` adds to drive paths.
fn plain(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    match text.strip_prefix(r"\\?\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => PathBuf::from(rest),
        _ => path.to_path_buf(),
    }
}

/// `exe` and every directory above it up to and including `dir`.
fn chain(exe: &Path, dir: &Path) -> Vec<PathBuf> {
    let depth = dir.components().count();
    exe.ancestors()
        .take_while(|p| p.components().count() >= depth)
        .map(Path::to_path_buf)
        .collect()
}

/// Checks the executable can be registered and returns the path to register: resolved,
/// so a link the user controls cannot stay in `ImagePath`. Refuses one outside Program
/// Files, or one that anyone but SYSTEM, administrators and TrustedInstaller could
/// replace, down any directory from Program Files: it would run as SYSTEM. Development
/// uses `--console` instead.
pub fn check_location(exe: &Path) -> io::Result<PathBuf> {
    let exe = std::fs::canonicalize(exe)?;
    let program_files = std::fs::canonicalize(sys::program_files()?)?;
    if !is_inside(&exe, &program_files) {
        let message = format!(
            "{} is outside {}; install with the installer, or run --console",
            exe.display(),
            program_files.display()
        );
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, message));
    }
    for path in chain(&exe, &program_files) {
        if let Some(sid) = sys::foreign_writer(&sys::security_of(&path)?) {
            let message = format!(
                "{} is writable by {sid}; install into Program Files",
                path.display()
            );
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, message));
        }
    }
    Ok(plain(&exe))
}

pub fn install() -> io::Result<()> {
    let exe = check_location(&std::env::current_exe()?)?;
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
    let prepared = data::prepare(&root)?;
    if let Some((aside, why)) = &prepared.moved {
        let (root, aside) = (root.display(), aside.display());
        println!("moved untrusted {root} to {aside} ({why})");
    }
    if prepared.root != root {
        let (root, used) = (root.display(), prepared.root.display());
        println!("could not move untrusted {root} aside; using {used}");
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_paths_inside_the_directory_pass() {
        let dir = Path::new(r"\\?\C:\Program Files");
        assert!(is_inside(
            Path::new(r"\\?\C:\Program Files\EasyRazer\s.exe"),
            dir
        ));
        assert!(is_inside(
            Path::new(r"\\?\c:\program files\EasyRazer\s.exe"),
            dir
        ));
        assert!(!is_inside(
            Path::new(r"\\?\C:\Program Files Evil\s.exe"),
            dir
        ));
        assert!(!is_inside(Path::new(r"\\?\C:\Users\me\s.exe"), dir));
        assert!(!is_inside(dir, dir));
    }

    #[test]
    fn registered_path_is_plain() {
        let exe = Path::new(r"\\?\C:\Program Files\EasyRazer\s.exe");
        assert_eq!(plain(exe), Path::new(r"C:\Program Files\EasyRazer\s.exe"));
        let unc = Path::new(r"\\?\UNC\host\share\s.exe");
        assert_eq!(plain(unc), unc);
    }

    #[test]
    fn every_directory_down_from_program_files_is_checked() {
        let dir = Path::new(r"\\?\C:\Program Files");
        let exe = Path::new(r"\\?\C:\Program Files\EasyRazer\bin\s.exe");
        let expected = [
            r"\\?\C:\Program Files\EasyRazer\bin\s.exe",
            r"\\?\C:\Program Files\EasyRazer\bin",
            r"\\?\C:\Program Files\EasyRazer",
            r"\\?\C:\Program Files",
        ];
        assert_eq!(chain(exe, dir), expected.map(PathBuf::from));
    }
}
