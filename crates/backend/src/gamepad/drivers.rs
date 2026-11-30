//! hidshim, the driver behind the gamepad and the virtual keyboard, built into the service,
//! and HIDMaestro, the one earlier versions used.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;

static CHANGING: AtomicBool = AtomicBool::new(false);

/// Why this process cannot change the drivers: only the service carries them.
const NOT_HERE: &str = "The drivers come with EasyRazer's installer: install EasyRazer to install or remove them";

pub use super::DriverStatus as Status;
use super::KeyboardDriver;

/// The SDK's installer, with the driver packages built in; a build without them only reads
/// their status.
#[cfg(feature = "drivers")]
mod sdk {
    pub use hidshim::{install, restore, uninstall};
}

#[cfg(not(feature = "drivers"))]
mod sdk {
    use std::io;

    fn missing() -> io::Result<()> {
        Err(io::Error::new(io::ErrorKind::Unsupported, super::NOT_HERE))
    }

    pub fn install() -> io::Result<()> {
        missing()
    }

    pub fn restore() -> io::Result<()> {
        missing()
    }

    pub fn uninstall() -> io::Result<()> {
        missing()
    }
}

/// This process installs, restores and removes the drivers: they are built in and it runs
/// with administrator rights, as the service does.
pub fn manageable() -> bool {
    cfg!(feature = "drivers") && crate::hidout::elevated()
}

fn keyboard_driver(built: bool, ready: bool) -> KeyboardDriver {
    match (built, ready) {
        (false, _) => KeyboardDriver::Unavailable,
        (true, true) => KeyboardDriver::Ready,
        (true, false) => KeyboardDriver::Missing,
    }
}

/// HIDMaestro's driver packages, by the catalogs its installer names.
fn legacy_packages(directory: &Path) -> io::Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for entry in std::fs::read_dir(directory)? {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        let name = path.file_name().unwrap().to_string_lossy().to_ascii_lowercase();
        if !name.strip_prefix("oem").and_then(|n| n.strip_suffix(".inf"))
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())) { continue; }
        // Another vendor's locked or broken INF says nothing about these packages.
        let Ok(bytes) = std::fs::read(&path) else { continue };
        let content = if bytes.starts_with(&[0xff, 0xfe]) {
            String::from_utf16_lossy(&bytes[2..].as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect::<Vec<_>>())
        } else {
            String::from_utf8_lossy(&bytes).into_owned()
        };
        let mut section = false;
        let ours = content.lines().any(|line| {
            let line = line.split(';').next().unwrap_or_default().trim();
            if line.starts_with('[') {
                section = line.eq_ignore_ascii_case("[Version]");
                return false;
            }
            let Some((key, value)) = line.split_once('=').filter(|_| section) else { return false };
            let key = key.trim().to_ascii_lowercase();
            (key == "catalogfile" || key.starts_with("catalogfile."))
                && matches!(value.trim().trim_matches('"').to_ascii_lowercase().as_str(), "hidmaestro.cat" | "hidmaestro_xusb.cat")
        });
        if ours { paths.push(path); }
    }
    Ok(paths)
}

/// From Windows itself, not `%SystemRoot%`, which whoever starts the process sets.
fn inf_directory() -> Result<PathBuf, String> {
    Ok(crate::sys::windows_dir().map_err(|e| e.to_string())?.join("INF"))
}


pub fn status() -> Result<Status, String> {
    let pad = hidshim::status().map_err(|e| e.to_string())?;
    let keyboard = cfg!(feature = "keyboard") && matches!(hidshim::Keyboard::status(), Ok(hidshim::Status::Ready));
    Ok(Status {
        installed: pad != hidshim::Status::NotInstalled,
        ready: pad == hidshim::Status::Ready,
        legacy: !legacy_packages(&inf_directory()?).map_err(|e| e.to_string())?.is_empty(),
        keyboard: keyboard_driver(cfg!(feature = "keyboard"), keyboard),
        manageable: manageable(),
    })
}

struct Change;
impl Change {
    fn start() -> Result<Self, String> {
        if CHANGING.swap(true, Ordering::SeqCst) {
            return Err("hidshim installation or removal is already running".into());
        }
        Ok(Self)
    }
}
impl Drop for Change {
    fn drop(&mut self) { CHANGING.store(false, Ordering::SeqCst); }
}

fn here() -> Result<(), String> {
    if manageable() { Ok(()) } else { Err(NOT_HERE.into()) }
}

/// Installs the drivers built in, or replaces packages that are not exactly them. `replace`
/// removes HIDMaestro first. `release` closes the app's pads once no other change can start:
/// reinstalling removes an open pad from under its holder.
pub fn install(replace: bool, release: impl FnOnce()) -> Result<(), String> {
    let _change = Change::start()?;
    here()?;
    if replace {
        remove_legacy()?;
    }
    release();
    sdk::install().map_err(|e| format!("hidshim: {e}"))?;
    if hidshim::status().map_err(|e| e.to_string())? != hidshim::Status::Ready {
        return Err("hidshim was installed, but its pad is not running".into());
    }
    Ok(())
}

pub fn uninstall(release: impl FnOnce()) -> Result<(), String> {
    let _change = Change::start()?;
    here()?;
    release();
    sdk::uninstall().map_err(|e| format!("hidshim: {e}"))?;
    if status()?.installed { return Err("hidshim is still installed".into()); }
    Ok(())
}

/// Brings back the pads Windows dropped on restart and the keyboard's devnodes if they are
/// gone; does nothing where the drivers are not installed and never changes packages.
pub fn restore() -> Result<(), String> {
    let _change = Change::start()?;
    here()?;
    sdk::restore().map_err(|e| format!("hidshim: {e}"))
}

/// Brings the pad back, as after a reboot, and opens it.
pub(super) fn restore_pad() -> Receiver<Result<hidshim::Gamepad, String>> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let result = restore().and_then(|()| hidshim::Gamepad::open().map_err(|e| e.to_string()));
        let _ = tx.send(result);
        crate::wake::wake();
    });
    rx
}

fn remove_legacy() -> Result<(), String> {
    let (owner, existed) = crate::sys::create_mutex("Global\\HIDMaestroRustController0").map_err(|e| e.to_string())?;
    if existed {
        return Err("Close programs that use HIDMaestro before removing it".into());
    }
    let mut reboot = false;
    for path in legacy_packages(&inf_directory()?).map_err(|e| e.to_string())? {
        reboot |= crate::sys::uninstall_driver(&path).map_err(|e| format!("HIDMaestro removal: {e}"))?;
    }
    // HIDMaestro's installer trusted its signing certificate only while its drivers were installed.
    for store in ["My", "Root", "TrustedPublisher"] {
        // Root and TrustedPublisher copies may still point at the key deleted with the My one.
        crate::sys::remove_machine_certificates(store, "HIDMaestroTestCert", store == "My")
            .map_err(|e| format!("HIDMaestro certificate removal: {e}"))?;
    }
    drop(owner);
    if reboot { return Err("Restart Windows to finish removing HIDMaestro, then install hidshim".into()); }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_keyboard_is_ready_or_missing_in_a_build_that_types_through_it() {
        assert_eq!(keyboard_driver(true, true), KeyboardDriver::Ready);
        assert_eq!(keyboard_driver(true, false), KeyboardDriver::Missing);
        assert_eq!(keyboard_driver(false, true), KeyboardDriver::Unavailable);
    }

    #[test]
    fn installation_and_removal_cannot_overlap() {
        let change = Change::start().unwrap();
        assert!(install(false, || panic!("released during another change")).is_err());
        assert!(uninstall(|| panic!("released during another change")).is_err());
        assert!(restore().is_err(), "restoring waits for no change either");
        drop(change);
        assert!(Change::start().is_ok());
    }

    #[test]
    fn the_drivers_ci_builds_in_are_pinned_by_a_checksum_beside_the_tag() {
        let manifest = include_str!("../../Cargo.toml");
        let sum = manifest.lines().find_map(|l| l.strip_prefix("drivers-sha256 = \"")?.strip_suffix('"')).unwrap();
        assert!(sum.len() == 64 && sum.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)), "{sum}");
        let tag = manifest.lines().find_map(|l| l.strip_prefix("hidshim = ")?.split("tag = \"").nth(1)?.split('"').next()).unwrap();
        assert!(tag.starts_with("1."), "the SDK is pinned to the major whose drivers and protocol this build speaks: {tag}");
    }

    #[test]
    #[cfg(not(feature = "drivers"))]
    fn a_build_without_the_drivers_points_at_the_installer() {
        assert!(!manageable());
        assert_eq!(install(false, || panic!("nothing to release")).unwrap_err(), NOT_HERE);
        assert_eq!(uninstall(|| panic!("nothing to release")).unwrap_err(), NOT_HERE);
        assert_eq!(restore().unwrap_err(), NOT_HERE);
    }

    #[test]
    #[ignore = "explicit elevated test reserves the controller lease without removing drivers"]
    fn legacy_removal_refuses_an_active_controller() {
        let before = legacy_packages(&inf_directory().unwrap()).unwrap();
        let (owner, _) = crate::sys::create_mutex("Global\\HIDMaestroRustController0").unwrap();
        let error = remove_legacy().unwrap_err();
        assert!(error.contains("Close programs"), "{error}");
        assert_eq!(legacy_packages(&inf_directory().unwrap()).unwrap(), before);
        drop(owner);
    }

    #[test]
    fn references_in_comments_do_not_identify_legacy_packages() {
        let dir = std::env::temp_dir().join(format!("easyrazer-comment-check-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for (file, dll) in [("oem1.inf", "hidmaestro.dll"), ("oem2.inf", "hmxinput.dll")] {
            std::fs::write(dir.join(file), format!("[Version]\n; hidmaestro {dll} hidmaestro.cat\nCatalogFile=another.cat")).unwrap();
        }
        let detected = legacy_packages(&dir).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        assert!(detected.is_empty());
    }

    #[test]
    fn legacy_packages_are_found_by_catalog_in_any_encoding() {
        let dir = std::env::temp_dir().join(format!("easyrazer-legacy-check-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("oem0.inf")).unwrap();
        std::fs::write(dir.join("oem1.inf"), "[Version]\nDriverVer=10/19/2026,2.0.0.2201\nCatalogFile=hidmaestro.cat").unwrap();
        let mut bytes = vec![0xff, 0xfe];
        bytes.extend("[Version]\r\nCatalogFile = \"HIDMaestro_xusb.cat\"".encode_utf16().flat_map(u16::to_le_bytes));
        std::fs::write(dir.join("oem2.inf"), bytes).unwrap();
        std::fs::write(dir.join("oem3.inf"), "[Strings]\nCatalogFile=hidmaestro.cat").unwrap();
        std::fs::write(dir.join("hidmaestro.inf"), "[Version]\nCatalogFile=hidmaestro.cat").unwrap();
        let mut detected = legacy_packages(&dir).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        detected.sort();
        let names: Vec<_> = detected.iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(names, ["oem1.inf", "oem2.inf"]);
    }
}
