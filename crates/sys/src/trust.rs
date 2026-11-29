//! Whether a process runs from an executable signed by Razer that the user cannot swap.

use super::handle::{open_process, snapshot_processes};
use super::wide;
use std::collections::HashMap;
use std::ffi::OsString;
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path, PathBuf};
use std::ptr;
use std::sync::Mutex;
use windows_sys::Win32::Foundation::{FILETIME, HANDLE};
use windows_sys::Win32::Security::Cryptography::{CERT_NAME_ATTR_TYPE, CERT_NAME_SIMPLE_DISPLAY_TYPE, CertGetNameStringW, szOID_ORGANIZATION_NAME};
use windows_sys::Win32::Security::WinTrust::{
    WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_FILE_INFO, WTD_CACHE_ONLY_URL_RETRIEVAL, WTD_CHOICE_FILE, WTD_REVOKE_NONE,
    WTD_STATEACTION_CLOSE, WTD_STATEACTION_VERIFY, WTD_UI_NONE, WTHelperGetProvSignerFromChain, WTHelperProvDataFromStateData, WinVerifyTrust,
};
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::Threading::{GetProcessTimes, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW};
use windows_sys::Win32::UI::Shell::{FOLDERID_ProgramFiles, FOLDERID_ProgramFilesX86, SHGetKnownFolderPath};

/// Common name and organization of the certificate Razer signs Synapse and its drivers with.
pub const RAZER_SIGNER: &str = "Razer USA Ltd.";

/// A process with the executable name asked for; `path` is `None` where it cannot be read.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Candidate {
    pid: u32,
    /// Creation time, so a reused PID is checked again.
    created: u64,
    path: Option<PathBuf>,
}

/// Verdicts per process: hashing a large executable on every poll would be slow.
static VERDICTS: Mutex<Option<HashMap<(u32, u64), bool>>> = Mutex::new(None);

/// Whether a process named `exe` runs from Program Files and is signed by Razer. A process
/// that only borrows the name, from anywhere the user can write, does not count.
pub fn razer_process_running(exe: &str) -> io::Result<bool> {
    let candidates = candidates(exe)?;
    if candidates.is_empty() {
        return Ok(false);
    }
    let dirs: Vec<PathBuf> = [&FOLDERID_ProgramFiles, &FOLDERID_ProgramFilesX86].into_iter().filter_map(|id| known_folder(id).ok()).collect();
    let mut verdicts = VERDICTS.lock().unwrap_or_else(|e| e.into_inner());
    let cache = verdicts.get_or_insert_with(HashMap::new);
    Ok(any_trusted(&candidates, cache, |path| inside_any(path, &dirs) && signed_by(path, RAZER_SIGNER)))
}

/// Whether one candidate passes `trusted`, asking it once per process; forgets processes gone.
fn any_trusted(candidates: &[Candidate], cache: &mut HashMap<(u32, u64), bool>, trusted: impl Fn(&Path) -> bool) -> bool {
    cache.retain(|&(pid, created), _| candidates.iter().any(|c| c.pid == pid && c.created == created));
    candidates.iter().any(|c| *cache.entry((c.pid, c.created)).or_insert_with(|| c.path.as_deref().is_some_and(&trusted)))
}

/// Inside one of `dirs`, which only administrators can write to, so nobody else can put a
/// signed copy in place of a running executable there. Paths with `..` are refused.
fn inside_any(path: &Path, dirs: &[PathBuf]) -> bool {
    let fold = |p: &Path| p.to_string_lossy().to_lowercase();
    if path.components().any(|c| matches!(c, Component::ParentDir | Component::CurDir)) {
        return false;
    }
    let path = fold(path);
    dirs.iter().any(|d| {
        let dir = fold(d);
        let dir = dir.trim_end_matches('\\');
        !dir.is_empty() && path.strip_prefix(dir).is_some_and(|rest| rest.starts_with('\\') && rest.len() > 1)
    })
}

fn candidates(exe: &str) -> io::Result<Vec<Candidate>> {
    let pids = snapshot_processes(exe)?;
    Ok(pids.into_iter().map(|pid| {
        let (created, path) = image(pid).unwrap_or((0, None));
        Candidate { pid, created, path }
    }).collect())
}

/// Creation time and executable of process `pid`.
fn image(pid: u32) -> io::Result<(u64, Option<PathBuf>)> {
    let process = open_process(pid, PROCESS_QUERY_LIMITED_INFORMATION)?;
    let [mut created, mut exited, mut kernel, mut user] = [FILETIME::default(); 4];
    // SAFETY: `process` is open for the call; the four times are writable.
    let timed = unsafe { GetProcessTimes(process.as_raw_handle(), &mut created, &mut exited, &mut kernel, &mut user) } != 0;
    let created = if timed { (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime) } else { 0 };
    let mut buffer = vec![0u16; 1024];
    let mut size = buffer.len() as u32;
    // SAFETY: the buffer is writable for `size` units; `process` is open for the call.
    let named = unsafe { QueryFullProcessImageNameW(process.as_raw_handle(), PROCESS_NAME_WIN32, buffer.as_mut_ptr(), &mut size) } != 0;
    Ok((created, named.then(|| PathBuf::from(OsString::from_wide(&buffer[..size as usize])))))
}

/// The file carries a valid Authenticode signature, chained to a trusted root, whose signer's
/// common name and organization are both `signer`. Revocation is not checked: the service may
/// have no network, and it would only delay a yes.
pub fn signed_by(path: &Path, signer: &str) -> bool {
    let path = wide(&path.to_string_lossy());
    let mut file = WINTRUST_FILE_INFO { cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32, pcwszFilePath: path.as_ptr(), ..Default::default() };
    let mut data = WINTRUST_DATA {
        cbStruct: size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_NONE,
        dwUnionChoice: WTD_CHOICE_FILE,
        dwStateAction: WTD_STATEACTION_VERIFY,
        dwProvFlags: WTD_CACHE_ONLY_URL_RETRIEVAL,
        ..Default::default()
    };
    data.Anonymous.pFile = &mut file;
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    // SAFETY: `data` and `file` point at live structures for the call; the path is NUL-terminated.
    let verified = unsafe { WinVerifyTrust(ptr::null_mut(), &mut action, (&raw mut data).cast()) } == 0;
    let names = if verified { signer_names(data.hWVTStateData) } else { None };
    data.dwStateAction = WTD_STATEACTION_CLOSE;
    // SAFETY: closes the state the verify call opened, with the same structures.
    unsafe { WinVerifyTrust(ptr::null_mut(), &mut action, (&raw mut data).cast()) };
    names.is_some_and(|(name, org)| name == signer && org == signer)
}

/// Common name and organization of the leaf certificate of the first signer.
fn signer_names(state: HANDLE) -> Option<(String, String)> {
    // SAFETY: `state` is the open state of a successful verify.
    let provider = unsafe { WTHelperProvDataFromStateData(state) };
    if provider.is_null() {
        return None;
    }
    // SAFETY: `provider` came from the state above and lives until it is closed.
    let signer = unsafe { WTHelperGetProvSignerFromChain(provider, 0, 0, 0) };
    if signer.is_null() {
        return None;
    }
    // SAFETY: `signer` is non-null and owned by the provider data.
    let signer = unsafe { &*signer };
    if signer.csCertChain == 0 || signer.pasCertChain.is_null() {
        return None;
    }
    // SAFETY: the chain holds `csCertChain` > 0 entries; the first is the signing certificate.
    let cert = unsafe { (*signer.pasCertChain).pCert };
    if cert.is_null() {
        return None;
    }
    let name = |kind: u32, param: *const core::ffi::c_void| {
        let mut buffer = [0u16; 256];
        // SAFETY: `cert` is a live certificate context; the buffer is writable for its length.
        let n = unsafe { CertGetNameStringW(cert, kind, 0, param, buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
        String::from_utf16_lossy(&buffer[..n.saturating_sub(1)])
    };
    Some((name(CERT_NAME_SIMPLE_DISPLAY_TYPE, ptr::null()), name(CERT_NAME_ATTR_TYPE, szOID_ORGANIZATION_NAME.cast())))
}

fn known_folder(id: &windows_sys::core::GUID) -> io::Result<PathBuf> {
    let mut path = ptr::null_mut();
    // SAFETY: the folder ID is a static GUID; `path` is writable.
    let hr = unsafe { SHGetKnownFolderPath(id, 0, ptr::null_mut(), &mut path) };
    let result = if hr < 0 {
        Err(io::Error::from_raw_os_error(hr))
    } else {
        // SAFETY: on success the shell returned a NUL-terminated string.
        let length = (0..).take_while(|&i| unsafe { *path.wrapping_add(i) } != 0).count();
        // SAFETY: `length` characters before the NUL are readable.
        let wide = unsafe { std::slice::from_raw_parts(path, length) };
        Ok(PathBuf::from(OsString::from_wide(wide)))
    };
    // SAFETY: the shell allocated the string with CoTaskMemAlloc; freeing null is fine.
    unsafe { CoTaskMemFree(path.cast()) };
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn at(pid: u32, path: &str) -> Candidate {
        Candidate { pid, created: 7, path: Some(PathBuf::from(path)) }
    }

    const ENGINE: &str = r"C:\Program Files\Razer\RazerAppEngine\RazerAppEngine.exe";

    #[test]
    fn a_borrowed_name_does_not_count_as_synapse() {
        let fake = at(1, r"C:\Users\u\AppData\Local\Temp\RazerAppEngine.exe");
        let mut cache = HashMap::new();
        assert!(!any_trusted(&[fake], &mut cache, |p| p == Path::new(ENGINE)));
        assert!(any_trusted(&[at(1, r"C:\x\RazerAppEngine.exe"), at(2, ENGINE)], &mut cache, |p| p == Path::new(ENGINE)));
    }

    #[test]
    fn a_process_without_a_readable_image_does_not_count() {
        let hidden = Candidate { pid: 3, created: 1, path: None };
        assert!(!any_trusted(&[hidden], &mut HashMap::new(), |_| true));
    }

    #[test]
    fn each_process_is_checked_once_until_it_is_gone() {
        let calls = Cell::new(0);
        let trusted = |_: &Path| {
            calls.set(calls.get() + 1);
            true
        };
        let mut cache = HashMap::new();
        let one = at(5, ENGINE);
        assert!(any_trusted(std::slice::from_ref(&one), &mut cache, trusted));
        assert!(any_trusted(std::slice::from_ref(&one), &mut cache, trusted));
        assert_eq!(calls.get(), 1);
        let reused = Candidate { created: 8, ..one };
        assert!(any_trusted(&[reused], &mut cache, trusted));
        assert_eq!(calls.get(), 2, "a reused PID is a new process");
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn only_program_files_holds_a_trusted_image() {
        let dirs = [PathBuf::from(r"C:\Program Files"), PathBuf::from(r"C:\Program Files (x86)\")];
        assert!(inside_any(Path::new(ENGINE), &dirs));
        assert!(inside_any(Path::new(r"c:\program files (x86)\Razer\a.exe"), &dirs));
        assert!(!inside_any(Path::new(r"C:\Program Files Evil\a.exe"), &dirs));
        assert!(!inside_any(Path::new(r"C:\Program Files\..\Users\a.exe"), &dirs));
        assert!(!inside_any(Path::new(r"C:\Program Files"), &dirs));
        assert!(!inside_any(Path::new(r"C:\Users\u\a.exe"), &[PathBuf::new()]));
    }

    #[test]
    fn a_windows_binary_is_not_signed_by_razer() {
        let notepad = known_folder(&windows_sys::Win32::UI::Shell::FOLDERID_System).unwrap().join("notepad.exe");
        assert!(!signed_by(&notepad, RAZER_SIGNER));
    }

    /// `EASYRAZER_RAZER_EXE` names a Razer-signed executable, such as one under Program Files (x86)\Razer.
    #[test]
    #[ignore]
    fn a_razer_binary_is_signed_by_razer() {
        let exe = std::env::var("EASYRAZER_RAZER_EXE").unwrap();
        assert!(signed_by(Path::new(&exe), RAZER_SIGNER));
    }
}
