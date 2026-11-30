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
use std::sync::mpsc;
use std::time::Duration;
use windows_sys::Win32::Foundation::{CERT_E_REVOKED, CRYPT_E_REVOKED, ERROR_SUCCESS, FILETIME, HANDLE, LocalFree};
use windows_sys::Win32::Security::Authorization::{GetNamedSecurityInfoW, SE_FILE_OBJECT};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, CreateWellKnownSid, DACL_SECURITY_INFORMATION, EqualSid, GetAce, PSECURITY_DESCRIPTOR, SECURITY_MAX_SID_SIZE,
    WELL_KNOWN_SID_TYPE, WinAuthenticatedUserSid, WinBuiltinUsersSid, WinInteractiveSid, WinWorldSid,
};
use windows_sys::Win32::Security::Cryptography::{CERT_NAME_ATTR_TYPE, CERT_NAME_SIMPLE_DISPLAY_TYPE, CertGetNameStringW, szOID_ORGANIZATION_NAME};
use windows_sys::Win32::Security::WinTrust::{
    WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_FILE_INFO, WTD_CACHE_ONLY_URL_RETRIEVAL, WTD_CHOICE_FILE, WTD_REVOCATION_CHECK_CHAIN_EXCLUDE_ROOT,
    WTD_REVOKE_NONE, WTD_REVOKE_WHOLECHAIN, WTD_STATEACTION_CLOSE, WTD_STATEACTION_IGNORE, WTD_STATEACTION_VERIFY, WTD_UI_NONE, WTHelperGetProvSignerFromChain,
    WTHelperProvDataFromStateData, WinVerifyTrust,
};
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::Threading::{GetProcessTimes, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW};
use windows_sys::Win32::UI::Shell::{FOLDERID_ProgramFiles, FOLDERID_ProgramFilesX86, SHGetKnownFolderPath};

/// Common name and organization of the certificate Razer signs Synapse and its drivers with.
pub const RAZER_SIGNER: &str = "Razer USA Ltd.";

/// How long the revocation check may wait for the network before the cache answers alone.
const REVOCATION_WAIT: Duration = Duration::from_secs(5);

/// Rights that let a holder change a file or what a directory holds.
const WRITE_RIGHTS: u32 = 0x2 | 0x4 | 0x10 | 0x40 | 0x100 | 0x1_0000 | 0x4_0000 | 0x8_0000 | 0x1000_0000 | 0x4000_0000;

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
    Ok(any_trusted(&candidates, cache, |path| {
        inside_any(path, &dirs) && !open_to_users(path) && path.parent().is_some_and(|dir| !open_to_users(dir)) && signed_by(path, RAZER_SIGNER) && !revoked(path)
    }))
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

/// Whether users at large may write `path`: an allowing ACE with write rights for Everyone,
/// Authenticated Users, Users or Interactive. A path whose DACL cannot be read counts as open.
fn open_to_users(path: &Path) -> bool {
    let (mut dacl, mut descriptor): (*mut ACL, PSECURITY_DESCRIPTOR) = (ptr::null_mut(), ptr::null_mut());
    let name = wide(&path.to_string_lossy());
    // SAFETY: the name is NUL-terminated; the outputs are writable.
    let read = unsafe {
        GetNamedSecurityInfoW(name.as_ptr(), SE_FILE_OBJECT, DACL_SECURITY_INFORMATION, ptr::null_mut(), ptr::null_mut(), &mut dacl, ptr::null_mut(), &mut descriptor)
    };
    if read != ERROR_SUCCESS {
        return true;
    }
    // A missing DACL lets everyone in.
    let open = dacl.is_null() || users_may_write(dacl);
    // SAFETY: the descriptor was allocated by the call above and is freed once.
    unsafe { LocalFree(descriptor) };
    open
}

fn users_may_write(dacl: *mut ACL) -> bool {
    let groups: Vec<[u8; SECURITY_MAX_SID_SIZE as usize]> = [WinWorldSid, WinAuthenticatedUserSid, WinBuiltinUsersSid, WinInteractiveSid].into_iter().filter_map(well_known).collect();
    // SAFETY: `dacl` points into a live security descriptor.
    let count = unsafe { (*dacl).AceCount };
    (0..u32::from(count)).any(|i| {
        let mut ace = ptr::null_mut();
        // SAFETY: the index is within the ACL's count.
        if unsafe { GetAce(dacl, i, &mut ace) } == 0 {
            return true;
        }
        // SAFETY: every ACE starts with a header.
        let header = unsafe { *ace.cast::<ACE_HEADER>() };
        // Only allowing ACEs that apply to the object itself grant anything here.
        if header.AceType != 0 || header.AceFlags & 0x08 != 0 {
            return false;
        }
        let ace = ace.cast::<ACCESS_ALLOWED_ACE>();
        // SAFETY: an allowing ACE: header, mask, then the SID.
        let mask = unsafe { (*ace).Mask };
        // SAFETY: as above; the SID starts at `SidStart`.
        let sid = unsafe { (&raw mut (*ace).SidStart).cast() };
        mask & WRITE_RIGHTS != 0
            && groups.iter().any(|g| {
                // SAFETY: both SIDs are valid for the call.
                unsafe { EqualSid(sid, g.as_ptr() as *mut _) != 0 }
            })
    })
}

fn well_known(kind: WELL_KNOWN_SID_TYPE) -> Option<[u8; SECURITY_MAX_SID_SIZE as usize]> {
    let mut sid = [0u8; SECURITY_MAX_SID_SIZE as usize];
    let mut size = SECURITY_MAX_SID_SIZE;
    // SAFETY: the buffer holds the largest SID; no domain is needed for these.
    (unsafe { CreateWellKnownSid(kind, ptr::null_mut(), sid.as_mut_ptr().cast(), &mut size) } != 0).then_some(sid)
}

/// Whether a certificate of the file's chain is known to be revoked. Asks the network for up to
/// `REVOCATION_WAIT`, then the cache alone: no network is no proof of revocation.
fn revoked(path: &Path) -> bool {
    let path = wide(&path.to_string_lossy());
    let (tx, rx) = mpsc::channel();
    let online = path.clone();
    std::thread::spawn(move || {
        let _ = tx.send(revocation(&online, false));
    });
    let status = rx.recv_timeout(REVOCATION_WAIT).unwrap_or_else(|_| revocation(&path, true));
    is_revoked(status)
}

fn is_revoked(status: i32) -> bool {
    status == CERT_E_REVOKED || status == CRYPT_E_REVOKED
}

/// What `WinVerifyTrust` says with the whole chain checked for revocation.
fn revocation(path: &[u16], cache_only: bool) -> i32 {
    let mut file = WINTRUST_FILE_INFO { cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32, pcwszFilePath: path.as_ptr(), ..Default::default() };
    let cache = if cache_only { WTD_CACHE_ONLY_URL_RETRIEVAL } else { 0 };
    let mut data = WINTRUST_DATA {
        cbStruct: size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_WHOLECHAIN,
        dwUnionChoice: WTD_CHOICE_FILE,
        dwStateAction: WTD_STATEACTION_IGNORE,
        dwProvFlags: WTD_REVOCATION_CHECK_CHAIN_EXCLUDE_ROOT | cache,
        ..Default::default()
    };
    data.Anonymous.pFile = &mut file;
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    // SAFETY: `data` and `file` point at live structures for the call; the path is NUL-terminated.
    unsafe { WinVerifyTrust(ptr::null_mut(), &mut action, (&raw mut data).cast()) }
}

/// The file carries a valid Authenticode signature, chained to a trusted root, whose signer's
/// common name and organization are both `signer`. Revocation is checked by `revoked`.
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
    fn only_an_explicit_revocation_refuses() {
        assert!(is_revoked(CERT_E_REVOKED));
        assert!(is_revoked(CRYPT_E_REVOKED));
        assert!(!is_revoked(0));
        assert!(!is_revoked(0x8009_2013_u32 as i32), "revocation server offline");
    }

    #[test]
    fn program_files_is_closed_to_users_and_temp_is_not() {
        let system = known_folder(&windows_sys::Win32::UI::Shell::FOLDERID_System).unwrap();
        assert!(!open_to_users(&system.join("notepad.exe")));
        assert!(!open_to_users(&known_folder(&FOLDERID_ProgramFiles).unwrap()));
        let public = known_folder(&windows_sys::Win32::UI::Shell::FOLDERID_Public).unwrap();
        assert!(open_to_users(&public), "Users may create files in C:\\Users\\Public");
        assert!(open_to_users(Path::new(r"C:\no\such\path")));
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
        assert!(!revoked(Path::new(&exe)));
        assert!(!open_to_users(Path::new(&exe)));
    }
}
