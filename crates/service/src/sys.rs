//! Win32 calls the service makes outside the pipe; the only module of the crate allowed to
//! use `unsafe`.

mod observe;
mod process;

pub use observe::*;
pub use process::*;

use std::ffi::OsString;
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::ptr;
use windows_sys::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, GENERIC_ALL, GENERIC_WRITE, HANDLE,
    INVALID_HANDLE_VALUE, LocalFree,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
    GetNamedSecurityInfoW, GetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT, SetSecurityInfo,
};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, DACL_SECURITY_INFORMATION, GetAce,
    GetSecurityDescriptorControl, GetSecurityDescriptorDacl, OWNER_SECURITY_INFORMATION,
    PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED,
    SECURITY_ATTRIBUTES,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateDirectoryW, CreateFileW, DELETE, FILE_ADD_FILE,
    FILE_ADD_SUBDIRECTORY, FILE_ALL_ACCESS, FILE_APPEND_DATA, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_DELETE_CHILD, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
    FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA, FILE_WRITE_EA, GetFileInformationByHandle,
    OPEN_EXISTING, READ_CONTROL, WRITE_DAC, WRITE_OWNER,
};
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::SystemInformation::GetLocalTime;
use windows_sys::Win32::UI::Shell::{
    FOLDERID_ProgramData, FOLDERID_ProgramFiles, SHGetKnownFolderPath,
};

pub const SYSTEM: &str = "S-1-5-18";
const ADMINISTRATORS: &str = "S-1-5-32-544";
const TRUSTED_INSTALLER: &str = "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464";
const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
const INHERIT_ONLY_ACE: u8 = 0x08;
const CONTAINER_AND_OBJECT_INHERIT: u8 = 0x03;

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}

fn check(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn win32(code: u32) -> io::Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(code as i32))
    }
}

pub fn program_data() -> io::Result<PathBuf> {
    known_folder(&FOLDERID_ProgramData)
}

/// Program Files of the native architecture, where the installer puts EasyRazer.
pub fn program_files() -> io::Result<PathBuf> {
    known_folder(&FOLDERID_ProgramFiles)
}

fn known_folder(id: &windows_sys::core::GUID) -> io::Result<PathBuf> {
    let mut path = ptr::null_mut();
    // SAFETY: the folder ID is a static GUID; `path` is writable.
    let hr = unsafe { SHGetKnownFolderPath(id, 0, ptr::null_mut(), &mut path) };
    let result = if hr < 0 {
        Err(io::Error::from_raw_os_error(hr))
    } else {
        // SAFETY: on success the shell returned a NUL-terminated string.
        let length = (0..).take_while(|&i| unsafe { *path.add(i) } != 0).count();
        // SAFETY: `length` characters before the NUL are readable.
        let wide = unsafe { std::slice::from_raw_parts(path, length) };
        Ok(PathBuf::from(OsString::from_wide(wide)))
    };
    // SAFETY: the shell allocated the string with CoTaskMemAlloc; freeing null is fine.
    unsafe { CoTaskMemFree(path.cast()) };
    result
}

/// Local time as (year, month, day, hour, minute, second, millisecond).
pub fn local_time() -> [u16; 7] {
    let mut t = windows_sys::Win32::Foundation::SYSTEMTIME::default();
    // SAFETY: `t` is writable.
    unsafe { GetLocalTime(&mut t) };
    [
        t.wYear,
        t.wMonth,
        t.wDay,
        t.wHour,
        t.wMinute,
        t.wSecond,
        t.wMilliseconds,
    ]
}

/// A security descriptor parsed from SDDL, freed on drop.
struct Descriptor(PSECURITY_DESCRIPTOR);

impl Descriptor {
    fn parse(sddl: &str) -> io::Result<Self> {
        let sddl: Vec<u16> = sddl.encode_utf16().chain(Some(0)).collect();
        let mut descriptor = ptr::null_mut();
        // SAFETY: the input is NUL-terminated; the output pointer is writable.
        check(unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                ptr::null_mut(),
            )
        })?;
        Ok(Self(descriptor))
    }

    fn dacl(&self) -> io::Result<*mut ACL> {
        let (mut present, mut defaulted, mut dacl) = (0, 0, ptr::null_mut());
        // SAFETY: the descriptor is valid; the outputs are writable.
        check(unsafe {
            GetSecurityDescriptorDacl(self.0, &mut present, &mut dacl, &mut defaulted)
        })?;
        Ok(dacl)
    }
}

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: the descriptor came from LocalAlloc and is freed once.
        unsafe { LocalFree(self.0) };
    }
}

fn sid_string(sid: PSID) -> io::Result<String> {
    let mut text = ptr::null_mut();
    // SAFETY: `sid` is valid; the output pointer is writable.
    check(unsafe { ConvertSidToStringSidW(sid, &mut text) })?;
    // SAFETY: the converter returned a NUL-terminated string allocated with LocalAlloc.
    let result = unsafe {
        let length = (0..).take_while(|&i| *text.add(i) != 0).count();
        let string = String::from_utf16_lossy(std::slice::from_raw_parts(text, length));
        LocalFree(text.cast());
        string
    };
    Ok(result)
}

pub struct Ace {
    pub allow: bool,
    pub flags: u8,
    pub mask: u32,
    pub sid: String,
}

/// The owner, whether the DACL is protected, and its ACEs.
pub struct Security {
    pub owner: String,
    pub protected: bool,
    pub aces: Vec<Ace>,
}

/// Reads owner and DACL from a descriptor `GetSecurityInfo` or `GetNamedSecurityInfoW`
/// returned, then frees it.
fn read_security(
    descriptor: PSECURITY_DESCRIPTOR,
    owner: PSID,
    dacl: *mut ACL,
) -> io::Result<Security> {
    let descriptor = Descriptor(descriptor);
    let owner = sid_string(owner)?;
    let (mut control, mut revision) = (0, 0);
    // SAFETY: the descriptor is valid; the outputs are writable.
    check(unsafe { GetSecurityDescriptorControl(descriptor.0, &mut control, &mut revision) })?;
    let mut aces = Vec::new();
    if !dacl.is_null() {
        // SAFETY: `dacl` points into the live descriptor.
        let count = unsafe { (*dacl).AceCount };
        for index in 0..count {
            let mut ace = ptr::null_mut();
            // SAFETY: the index is within the ACL's count.
            check(unsafe { GetAce(dacl, index as u32, &mut ace) })?;
            // SAFETY: every ACE starts with a header.
            let header = unsafe { *ace.cast::<ACE_HEADER>() };
            let allow = header.AceType == ACCESS_ALLOWED_ACE_TYPE;
            if !allow && header.AceType != 1 {
                // Object and callback ACEs never appear on these paths; treat them as foreign.
                aces.push(Ace {
                    allow: true,
                    flags: header.AceFlags,
                    mask: u32::MAX,
                    sid: String::new(),
                });
                continue;
            }
            // Allowed and denied ACEs share the layout: header, mask, then the SID.
            // SAFETY: the ACE is of one of those two types.
            let (mask, sid) = unsafe {
                let ace = ace.cast::<ACCESS_ALLOWED_ACE>();
                ((*ace).Mask, ptr::addr_of_mut!((*ace).SidStart).cast())
            };
            aces.push(Ace {
                allow,
                flags: header.AceFlags,
                mask,
                sid: sid_string(sid)?,
            });
        }
    }
    drop(descriptor);
    Ok(Security {
        owner,
        protected: control & SE_DACL_PROTECTED != 0,
        aces,
    })
}

pub fn security_of(path: &Path) -> io::Result<Security> {
    let (mut owner, mut dacl, mut descriptor) = (ptr::null_mut(), ptr::null_mut(), ptr::null_mut());
    // SAFETY: the path is NUL-terminated; the outputs are writable.
    win32(unsafe {
        GetNamedSecurityInfoW(
            wide(path).as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            ptr::null_mut(),
            &mut dacl,
            ptr::null_mut(),
            &mut descriptor,
        )
    })?;
    read_security(descriptor, owner, dacl)
}

/// Rights that let a holder change what a path holds or who may change it.
const WRITE_RIGHTS: u32 = FILE_WRITE_DATA
    | FILE_APPEND_DATA
    | FILE_ADD_FILE
    | FILE_ADD_SUBDIRECTORY
    | FILE_WRITE_EA
    | FILE_WRITE_ATTRIBUTES
    | FILE_DELETE_CHILD
    | DELETE
    | WRITE_DAC
    | WRITE_OWNER
    | GENERIC_WRITE
    | GENERIC_ALL;

fn trusted(sid: &str) -> bool {
    [SYSTEM, ADMINISTRATORS, TRUSTED_INSTALLER].contains(&sid)
}

/// The first principal other than SYSTEM, administrators and TrustedInstaller that owns
/// `security` or may write through it.
pub fn foreign_writer(security: &Security) -> Option<String> {
    if !trusted(&security.owner) {
        return Some(security.owner.clone());
    }
    security
        .aces
        .iter()
        .filter(|a| a.allow && a.flags & INHERIT_ONLY_ACE == 0 && a.mask & WRITE_RIGHTS != 0)
        .find(|a| !trusted(&a.sid))
        .map(|a| a.sid.clone())
}

/// What `prepare` found at the data directory's path.
#[derive(Debug, PartialEq, Eq)]
pub enum Found {
    Missing,
    Ours,
    /// Not a plain directory, or owned or open to someone else.
    Untrusted(String),
}

/// Our data directory: owner SYSTEM or administrators, a protected DACL of exactly full
/// access for SYSTEM and administrators, inherited by everything inside.
pub fn is_ours(security: &Security) -> Result<(), String> {
    if security.owner != SYSTEM && security.owner != ADMINISTRATORS {
        return Err(format!("owner {}", security.owner));
    }
    if !security.protected {
        return Err("DACL inherits".into());
    }
    let mut sids: Vec<&str> = security
        .aces
        .iter()
        .filter(|a| {
            a.allow && a.flags & CONTAINER_AND_OBJECT_INHERIT == CONTAINER_AND_OBJECT_INHERIT
        })
        .filter(|a| a.mask == FILE_ALL_ACCESS && a.flags & INHERIT_ONLY_ACE == 0)
        .map(|a| a.sid.as_str())
        .collect();
    sids.sort_unstable();
    if security.aces.len() != 2 || sids != [SYSTEM, ADMINISTRATORS] {
        return Err("foreign DACL".into());
    }
    Ok(())
}

fn open_dir(path: &Path, access: u32) -> io::Result<OwnedHandle> {
    // Reparse points are opened as themselves, so a link cannot send us elsewhere.
    // SAFETY: the path is NUL-terminated; nothing is inherited.
    let handle: HANDLE = unsafe {
        CreateFileW(
            wide(path).as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            ptr::null_mut(),
        )
    };
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreateFileW returned a fresh handle that nothing else owns.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

pub fn inspect_dir(path: &Path) -> io::Result<Found> {
    let handle = match open_dir(path, READ_CONTROL | FILE_READ_ATTRIBUTES) {
        Ok(handle) => handle,
        Err(e)
            if [ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND]
                .map(|c| Some(c as i32))
                .contains(&e.raw_os_error()) =>
        {
            return Ok(Found::Missing);
        }
        Err(e) => return Err(e),
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the handle is live; `info` is writable.
    check(unsafe { GetFileInformationByHandle(handle.as_raw_handle(), &mut info) })?;
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Ok(Found::Untrusted("reparse point".into()));
    }
    if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
        return Ok(Found::Untrusted("not a directory".into()));
    }
    let (mut owner, mut dacl, mut descriptor) = (ptr::null_mut(), ptr::null_mut(), ptr::null_mut());
    // SAFETY: the handle is live with READ_CONTROL; the outputs are writable.
    win32(unsafe {
        GetSecurityInfo(
            handle.as_raw_handle(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            ptr::null_mut(),
            &mut dacl,
            ptr::null_mut(),
            &mut descriptor,
        )
    })?;
    let security = read_security(descriptor, owner, dacl)?;
    Ok(match is_ours(&security) {
        Ok(()) => Found::Ours,
        Err(why) => Found::Untrusted(why),
    })
}

pub fn create_dir(path: &Path, sddl: &str) -> io::Result<()> {
    let descriptor = Descriptor::parse(sddl)?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: 0,
    };
    // SAFETY: the path is NUL-terminated; the descriptor lives through the call.
    check(unsafe { CreateDirectoryW(wide(path).as_ptr(), &attributes) })
}

/// Rewrites the directory's DACL from `sddl`, which also re-propagates it inside.
pub fn reset_dacl(path: &Path, sddl: &str) -> io::Result<()> {
    let descriptor = Descriptor::parse(sddl)?;
    let handle = open_dir(path, WRITE_DAC | READ_CONTROL)?;
    // SAFETY: the handle is live with WRITE_DAC; the DACL points into the live descriptor.
    win32(unsafe {
        SetSecurityInfo(
            handle.as_raw_handle(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            descriptor.dacl()?,
            ptr::null(),
        )
    })
}

static CTRL_C: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>> = std::sync::OnceLock::new();

unsafe extern "system" fn ctrl_handler(_event: u32) -> i32 {
    if let Some(callback) = CTRL_C.get() {
        callback();
    }
    1
}

/// Calls `callback` on Ctrl+C, Ctrl+Break and console close instead of exiting.
pub fn on_ctrl_c(callback: impl Fn() + Send + Sync + 'static) -> io::Result<()> {
    CTRL_C
        .set(Box::new(callback))
        .map_err(|_| io::Error::other("Ctrl+C handler already set"))?;
    // SAFETY: the handler is a plain function that only reads a static.
    check(unsafe {
        windows_sys::Win32::System::Console::SetConsoleCtrlHandler(Some(ctrl_handler), 1)
    })
}

/// The session on the physical console; `None` while it is switching between sessions.
pub fn console_session() -> Option<u32> {
    // SAFETY: takes no arguments and only reads the current state.
    let session =
        unsafe { windows_sys::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId() };
    (session != u32::MAX).then_some(session)
}

/// What Windows says of a session: whether a user is logged on in it, and whether its desktop
/// is locked (`None` when it does not say).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionState {
    pub user: bool,
    pub locked: Option<bool>,
}

/// `None` when Windows says nothing of `session`.
pub fn session_state(session: u32) -> Option<SessionState> {
    use windows_sys::Win32::System::RemoteDesktop::{
        WTS_CURRENT_SERVER_HANDLE, WTS_SESSIONSTATE_LOCK, WTS_SESSIONSTATE_UNLOCK, WTSFreeMemory,
        WTSINFOEXW, WTSQuerySessionInformationW, WTSSessionInfoEx,
    };
    let mut buffer = ptr::null_mut();
    let mut size = 0;
    // SAFETY: both outputs are live locals; the buffer is freed below with WTSFreeMemory.
    let ok = unsafe {
        WTSQuerySessionInformationW(
            WTS_CURRENT_SERVER_HANDLE,
            session,
            WTSSessionInfoEx,
            &mut buffer,
            &mut size,
        )
    };
    if ok == 0 || buffer.is_null() {
        return None;
    }
    let info = (size as usize >= size_of::<WTSINFOEXW>()).then(|| {
        // SAFETY: the buffer holds a WTSINFOEXW of at least its size, aligned by the allocator.
        let info = unsafe { &*buffer.cast::<WTSINFOEXW>() };
        // SAFETY: level 1 is the only member of the union.
        let level1 = unsafe { &info.Data.WTSInfoExLevel1 };
        (info.Level, level1.SessionFlags, level1.UserName[0] != 0)
    });
    // SAFETY: the buffer came from WTSQuerySessionInformationW and is freed once.
    unsafe { WTSFreeMemory(buffer.cast()) };
    match info? {
        (1, flags, user) => Some(SessionState {
            user,
            locked: match flags as u32 {
                WTS_SESSIONSTATE_LOCK => Some(true),
                WTS_SESSIONSTATE_UNLOCK => Some(false),
                _ => None,
            },
        }),
        _ => None,
    }
}

/// Enables `name`, such as `SeShutdownPrivilege`, in this process's token; it must hold it.
pub fn enable_privilege(name: &str) -> io::Result<()> {
    use windows_sys::Win32::Foundation::{ERROR_NOT_ALL_ASSIGNED, GetLastError, HANDLE};
    use windows_sys::Win32::Security::{
        AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_PRIVILEGE_ENABLED,
        TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    let name: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    let mut privileges = TOKEN_PRIVILEGES {
        PrivilegeCount: 1,
        Privileges: [LUID_AND_ATTRIBUTES {
            Luid: Default::default(),
            Attributes: SE_PRIVILEGE_ENABLED,
        }],
    };
    // SAFETY: the name is NUL-terminated and the LUID is a live field.
    check(unsafe {
        LookupPrivilegeValueW(
            ptr::null(),
            name.as_ptr(),
            &mut privileges.Privileges[0].Luid,
        )
    })?;
    let mut token: HANDLE = ptr::null_mut();
    // SAFETY: the pseudo handle needs no closing; `token` receives a handle we own.
    check(unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES, &mut token) })?;
    // SAFETY: the handle was just opened and is owned from here on.
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    // SAFETY: `privileges` is a valid TOKEN_PRIVILEGES with one entry; no previous state asked.
    check(unsafe {
        AdjustTokenPrivileges(
            token.as_raw_handle(),
            0,
            &privileges,
            0,
            ptr::null_mut(),
            ptr::null_mut(),
        )
    })?;
    // SAFETY: reads the calling thread's last error, set by the call just made.
    match unsafe { GetLastError() } {
        ERROR_NOT_ALL_ASSIGNED => Err(io::Error::from_raw_os_error(ERROR_NOT_ALL_ASSIGNED as i32)),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ace(sid: &str, flags: u8, mask: u32) -> Ace {
        Ace {
            allow: true,
            flags,
            mask,
            sid: sid.into(),
        }
    }

    fn ours() -> Security {
        Security {
            owner: SYSTEM.into(),
            protected: true,
            aces: vec![
                ace(SYSTEM, 3, FILE_ALL_ACCESS),
                ace(ADMINISTRATORS, 3, FILE_ALL_ACCESS),
            ],
        }
    }

    #[test]
    fn data_directory_must_be_exactly_ours() {
        assert_eq!(is_ours(&ours()), Ok(()));
        let mut admin_owned = ours();
        admin_owned.owner = ADMINISTRATORS.into();
        assert_eq!(is_ours(&admin_owned), Ok(()));
        let mut user_owned = ours();
        user_owned.owner = "S-1-5-21-1-2-3-1001".into();
        assert!(is_ours(&user_owned).is_err());
        let mut inheriting = ours();
        inheriting.protected = false;
        assert!(is_ours(&inheriting).is_err());
        let mut open = ours();
        open.aces.push(ace("S-1-5-32-545", 3, FILE_ALL_ACCESS));
        assert!(is_ours(&open).is_err());
        let mut not_inherited = ours();
        not_inherited.aces[0].flags = 0;
        assert!(is_ours(&not_inherited).is_err());
    }

    #[test]
    fn foreign_writers_are_found() {
        assert_eq!(foreign_writer(&ours()), None);
        let mut readers = ours();
        readers.aces.push(ace(
            "S-1-5-32-545",
            3,
            READ_CONTROL | FILE_READ_ATTRIBUTES | 0x20,
        ));
        readers
            .aces
            .push(ace("S-1-3-0", INHERIT_ONLY_ACE | 3, GENERIC_ALL));
        assert_eq!(foreign_writer(&readers), None);
        let mut writers = ours();
        writers.aces.push(ace("S-1-5-11", 0, FILE_APPEND_DATA));
        assert_eq!(foreign_writer(&writers).as_deref(), Some("S-1-5-11"));
        let mut owned = ours();
        owned.owner = "S-1-5-21-1-2-3-1001".into();
        assert_eq!(
            foreign_writer(&owned).as_deref(),
            Some("S-1-5-21-1-2-3-1001")
        );
    }

    #[test]
    fn program_files_has_no_foreign_writer() {
        let dir = PathBuf::from(std::env::var_os("ProgramFiles").unwrap());
        assert_eq!(foreign_writer(&security_of(&dir).unwrap()), None);
        let temp = std::env::temp_dir();
        assert!(foreign_writer(&security_of(&temp).unwrap()).is_some());
    }
}
