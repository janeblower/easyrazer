//! Users' tokens, starting processes in their sessions and looking at the processes there.

use super::{check, sid_string};
use std::ffi::OsString;
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::ptr;
use windows_sys::Win32::Foundation::{FILETIME, HANDLE, LocalFree, WAIT_TIMEOUT};
use windows_sys::Win32::Security::Authorization::ConvertStringSidToSidW;
use windows_sys::Win32::Security::{
    DuplicateTokenEx, GetLengthSid, GetSidSubAuthority, GetSidSubAuthorityCount,
    GetTokenInformation, SID_AND_ATTRIBUTES, SecurityImpersonation,
    SetTokenInformation, TOKEN_ADJUST_DEFAULT, TOKEN_ADJUST_SESSIONID, TOKEN_ASSIGN_PRIMARY,
    TOKEN_DUPLICATE, TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TOKEN_USER, TokenIntegrityLevel,
    TokenPrimary, TokenSessionId, TokenUser,
};
use windows_sys::Win32::System::SystemInformation::GetSystemTimeAsFileTime;
use windows_sys::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows_sys::Win32::System::RemoteDesktop::{
    WTS_CURRENT_SERVER_HANDLE, WTS_PROCESS_INFO_EXW, WTSEnumerateProcessesExW, WTSFreeMemoryExW,
    WTSEnumerateSessionsW, WTSFreeMemory, WTSQueryUserToken, WTSTypeProcessInfoLevel1,
    WTS_SESSION_INFOW,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW,
    GetCurrentProcess, GetProcessTimes,
    OpenProcess, OpenProcessToken, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, TerminateProcess,
    PROCESS_INFORMATION, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW, STARTUPINFOW, WaitForSingleObject,
};

/// `SE_GROUP_INTEGRITY`, which windows-sys keeps elsewhere.
const SE_GROUP_INTEGRITY: u32 = 0x20;

fn wide(text: &std::ffi::OsStr) -> Vec<u16> {
    text.encode_wide().chain(Some(0)).collect()
}

pub(super) fn owned(handle: HANDLE) -> OwnedHandle {
    // SAFETY: callers pass a handle they just opened and own nowhere else.
    unsafe { OwnedHandle::from_raw_handle(handle) }
}

/// The token of the user logged on in `session`; fails without one.
pub fn user_token(session: u32) -> io::Result<OwnedHandle> {
    let mut token: HANDLE = ptr::null_mut();
    // SAFETY: `token` is a live local that receives a handle we then own.
    check(unsafe { WTSQueryUserToken(session, &mut token) })?;
    Ok(owned(token))
}

/// The SID of the user `token` is of, such as `S-1-5-21-…`.
pub fn token_user(token: &OwnedHandle) -> io::Result<String> {
    let mut size = 0;
    // SAFETY: a size query; the call fails and only writes `size`.
    unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            ptr::null_mut(),
            0,
            &mut size,
        )
    };
    // u64 keeps the buffer aligned for TOKEN_USER.
    let mut buffer = vec![0u64; (size as usize).div_ceil(8).max(1)];
    // SAFETY: the buffer is writable for the size passed.
    check(unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            buffer.as_mut_ptr().cast(),
            (buffer.len() * 8) as u32,
            &mut size,
        )
    })?;
    // SAFETY: the call filled the buffer with a TOKEN_USER whose SID points inside it.
    let sid = unsafe { (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    sid_string(sid)
}

/// A primary copy of `token` at integrity level `rid`; raising it needs `SeTcbPrivilege`,
/// which the service has.
pub fn primary_at(token: &OwnedHandle, rid: u32) -> io::Result<OwnedHandle> {
    let mut copy: HANDLE = ptr::null_mut();
    let access = TOKEN_QUERY
        | TOKEN_DUPLICATE
        | TOKEN_ASSIGN_PRIMARY
        | TOKEN_ADJUST_DEFAULT
        | TOKEN_ADJUST_SESSIONID;
    // SAFETY: the source token is open; `copy` receives a handle we then own.
    check(unsafe {
        DuplicateTokenEx(
            token.as_raw_handle(),
            access,
            ptr::null(),
            SecurityImpersonation,
            TokenPrimary,
            &mut copy,
        )
    })?;
    let copy = owned(copy);
    let text = wide(OsString::from(format!("S-1-16-{rid}")).as_os_str());
    let mut sid = ptr::null_mut();
    // SAFETY: the string is NUL-terminated; the SID is freed below with LocalFree.
    check(unsafe { ConvertStringSidToSidW(text.as_ptr(), &mut sid) })?;
    // SAFETY: the SID was just made valid.
    let sid_length = unsafe { GetLengthSid(sid) };
    let label = TOKEN_MANDATORY_LABEL {
        Label: SID_AND_ATTRIBUTES {
            Sid: sid,
            Attributes: SE_GROUP_INTEGRITY,
        },
    };
    // SAFETY: `label` points at a live SID for the duration of the call; the length counts it.
    let set = check(unsafe {
        SetTokenInformation(
            copy.as_raw_handle(),
            TokenIntegrityLevel,
            (&raw const label).cast(),
            size_of::<TOKEN_MANDATORY_LABEL>() as u32 + sid_length,
        )
    });
    // SAFETY: the SID came from ConvertStringSidToSidW and is freed once.
    unsafe { LocalFree(sid) };
    set.map(|()| copy)
}

/// The environment Windows builds for `token`'s user, without this process's.
pub fn user_environment(token: &OwnedHandle) -> io::Result<Vec<(String, String)>> {
    let mut block = ptr::null_mut();
    // SAFETY: `block` receives a block freed below with DestroyEnvironmentBlock.
    check(unsafe { CreateEnvironmentBlock(&mut block, token.as_raw_handle(), 0) })?;
    let mut vars = Vec::new();
    let mut at = block.cast::<u16>();
    loop {
        // SAFETY: the block is a run of NUL-terminated strings ended by an empty one.
        let length = (0..).take_while(|&i| unsafe { *at.add(i) } != 0).count();
        if length == 0 {
            break;
        }
        // SAFETY: `length` units were just read as non-NUL.
        let entry = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(at, length) });
        // Entries such as `=C:=C:\` name per-drive directories, not variables.
        if let Some((name, value)) = entry.split_once('=').filter(|(name, _)| !name.is_empty()) {
            vars.push((name.to_string(), value.to_string()));
        }
        // SAFETY: steps past the string and its NUL, still inside the block.
        at = unsafe { at.add(length + 1) };
    }
    // SAFETY: the block came from CreateEnvironmentBlock and is freed once.
    unsafe { DestroyEnvironmentBlock(block) };
    Ok(vars)
}

/// A process this service started.
pub struct Child {
    process: OwnedHandle,
    pub pid: u32,
}

impl Child {
    /// A window started before this service did, as found among its session's processes.
    pub fn adopt(pid: u32) -> io::Result<Self> {
        // SAFETY: opens for waiting and querying only; the handle is owned below.
        let process =
            unsafe { OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if process.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            process: owned(process),
            pid,
        })
    }

    pub fn alive(&self) -> bool {
        // SAFETY: the handle is open; a zero wait only polls.
        unsafe { WaitForSingleObject(self.process.as_raw_handle(), 0) == WAIT_TIMEOUT }
    }

    /// How long ago the process ended; `None` while it runs or when Windows does not say.
    pub fn ended_ago(&self) -> Option<std::time::Duration> {
        if self.alive() {
            return None;
        }
        let mut times = [FILETIME::default(); 4];
        let [created, exited, kernel, user] = &mut times;
        // SAFETY: the handle is open and every output is a live local.
        check(unsafe {
            GetProcessTimes(self.process.as_raw_handle(), created, exited, kernel, user)
        })
        .ok()?;
        let mut now = FILETIME::default();
        // SAFETY: `now` is a live local.
        unsafe { GetSystemTimeAsFileTime(&mut now) };
        let ticks = |t: &FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
        let ago = ticks(&now).saturating_sub(ticks(&times[1]));
        Some(std::time::Duration::from_nanos(ago.saturating_mul(100)))
    }
}

/// The integrity RID of process `pid`'s token.
pub fn process_integrity(pid: u32) -> io::Result<u32> {
    // SAFETY: opens for querying only; the handle is owned below.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return Err(io::Error::last_os_error());
    }
    let process = owned(process);
    let mut token: HANDLE = ptr::null_mut();
    // SAFETY: the process handle is open; `token` receives a handle we then own.
    check(unsafe { OpenProcessToken(process.as_raw_handle(), TOKEN_QUERY, &mut token) })?;
    token_integrity(&owned(token))
}

/// The integrity RID of `token`.
pub fn token_integrity(token: &OwnedHandle) -> io::Result<u32> {
    let mut buffer = [0u64; 16];
    let mut size = 0;
    // SAFETY: the buffer is writable for the size passed.
    check(unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenIntegrityLevel,
            buffer.as_mut_ptr().cast(),
            size_of_val(&buffer) as u32,
            &mut size,
        )
    })?;
    // SAFETY: the call filled the buffer with a TOKEN_MANDATORY_LABEL whose SID points inside
    // it; an integrity SID has one sub-authority, the RID.
    Ok(unsafe {
        let sid = (*buffer.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid;
        let count = *GetSidSubAuthorityCount(sid);
        *GetSidSubAuthority(sid, u32::from(count.saturating_sub(1)))
    })
}

/// Every session on this machine.
pub fn sessions() -> io::Result<Vec<u32>> {
    let mut list = ptr::null_mut();
    let mut count = 0;
    // SAFETY: the outputs are live locals; the list is freed below with WTSFreeMemory.
    check(unsafe { WTSEnumerateSessionsW(WTS_CURRENT_SERVER_HANDLE, 0, 1, &mut list, &mut count) })?;
    let ids = (0..count as usize)
        // SAFETY: the list holds `count` WTS_SESSION_INFOW.
        .map(|i| unsafe { (*list.cast::<WTS_SESSION_INFOW>().add(i)).SessionId })
        .collect();
    // SAFETY: the list came from WTSEnumerateSessionsW and is freed once.
    unsafe { WTSFreeMemory(list.cast()) };
    Ok(ids)
}

/// A primary copy of this process's own token, SYSTEM's, moved to `session`: what the watcher
/// runs with there. Moving a token needs `SeTcbPrivilege`, which the service has.
pub fn system_token_in(session: u32) -> io::Result<OwnedHandle> {
    let mut own: HANDLE = ptr::null_mut();
    // SAFETY: the pseudo handle of this process needs no closing; `own` receives a handle we own.
    check(unsafe {
        OpenProcessToken(GetCurrentProcess(), TOKEN_DUPLICATE | TOKEN_QUERY, &mut own)
    })?;
    let own = owned(own);
    let mut copy: HANDLE = ptr::null_mut();
    let access = TOKEN_QUERY
        | TOKEN_DUPLICATE
        | TOKEN_ASSIGN_PRIMARY
        | TOKEN_ADJUST_DEFAULT
        | TOKEN_ADJUST_SESSIONID;
    // SAFETY: the source token is open; `copy` receives a handle we then own.
    check(unsafe {
        DuplicateTokenEx(
            own.as_raw_handle(),
            access,
            ptr::null(),
            SecurityImpersonation,
            TokenPrimary,
            &mut copy,
        )
    })?;
    let copy = owned(copy);
    // SAFETY: the token is open with TOKEN_ADJUST_SESSIONID and the value is a live u32.
    check(unsafe {
        SetTokenInformation(
            copy.as_raw_handle(),
            TokenSessionId,
            (&raw const session).cast(),
            size_of::<u32>() as u32,
        )
    })?;
    Ok(copy)
}

/// Starts `exe` with `command_line` as `token`'s user on its interactive desktop. Nothing of
/// this process's is inherited: no handles, no environment, no directory. A `hidden` console
/// program gets no console window.
pub fn spawn_as(
    token: &OwnedHandle,
    exe: &Path,
    command_line: &str,
    environment: &[u16],
    directory: &Path,
    hidden: bool,
) -> io::Result<Child> {
    let exe = wide(exe.as_os_str());
    let mut command: Vec<u16> = command_line.encode_utf16().chain(Some(0)).collect();
    let directory = wide(directory.as_os_str());
    let mut desktop: Vec<u16> = "winsta0\\default".encode_utf16().chain(Some(0)).collect();
    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        lpDesktop: desktop.as_mut_ptr(),
        ..Default::default()
    };
    let mut info = PROCESS_INFORMATION::default();
    // SAFETY: every string is NUL-terminated and outlives the call, the environment block ends
    // with two NULs, and `info` receives two handles we then own.
    check(unsafe {
        CreateProcessAsUserW(
            token.as_raw_handle(),
            exe.as_ptr(),
            command.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            0,
            CREATE_UNICODE_ENVIRONMENT
                | CREATE_NEW_PROCESS_GROUP
                | if hidden { CREATE_NO_WINDOW } else { 0 },
            environment.as_ptr().cast(),
            directory.as_ptr(),
            &startup,
            &mut info,
        )
    })?;
    drop(owned(info.hThread));
    Ok(Child {
        process: owned(info.hProcess),
        pid: info.dwProcessId,
    })
}

/// A process in a session: its image name and whether it runs as SYSTEM.
pub struct SessionProcess {
    pub pid: u32,
    pub name: String,
    pub system: bool,
}

/// The processes of `session`.
pub fn session_processes(session: u32) -> io::Result<Vec<SessionProcess>> {
    let mut level = 1u32;
    let mut list = ptr::null_mut();
    let mut count = 0;
    // SAFETY: all outputs are live locals; the list is freed below with WTSFreeMemoryExW.
    check(unsafe {
        WTSEnumerateProcessesExW(
            WTS_CURRENT_SERVER_HANDLE,
            &mut level,
            session,
            &mut list,
            &mut count,
        )
    })?;
    let mut found = Vec::with_capacity(count as usize);
    for index in 0..count as usize {
        // SAFETY: level 1 gives an array of `count` WTS_PROCESS_INFO_EXW.
        let entry = unsafe { &*list.cast::<WTS_PROCESS_INFO_EXW>().add(index) };
        if entry.SessionId != session || entry.pProcessName.is_null() {
            continue;
        }
        // SAFETY: the name is a NUL-terminated string inside the list.
        let name = unsafe {
            let length = (0..)
                .take_while(|&i| *entry.pProcessName.add(i) != 0)
                .count();
            String::from_utf16_lossy(std::slice::from_raw_parts(entry.pProcessName, length))
        };
        let system = !entry.pUserSid.is_null()
            && sid_string(entry.pUserSid).is_ok_and(|sid| sid == super::SYSTEM);
        found.push(SessionProcess {
            pid: entry.ProcessId,
            name,
            system,
        });
    }
    // SAFETY: the list came from WTSEnumerateProcessesExW at level 1 with `count` entries.
    unsafe { WTSFreeMemoryExW(WTSTypeProcessInfoLevel1, list.cast(), count) };
    Ok(found)
}

/// The full path of the program `pid` runs.
pub fn process_path(pid: u32) -> io::Result<PathBuf> {
    // SAFETY: opens for querying only; the handle is owned below.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return Err(io::Error::last_os_error());
    }
    let process = owned(process);
    let mut buffer = vec![0u16; 1024];
    let mut size = buffer.len() as u32;
    // SAFETY: the buffer is writable for `size` units.
    check(unsafe {
        QueryFullProcessImageNameW(
            process.as_raw_handle(),
            PROCESS_NAME_WIN32,
            buffer.as_mut_ptr(),
            &mut size,
        )
    })?;
    Ok(PathBuf::from(OsString::from_wide(&buffer[..size as usize])))
}

/// Ends process `pid` and waits up to 2 s for it to be gone.
pub fn kill_process(pid: u32) -> io::Result<()> {
    // SAFETY: opens for ending and waiting only; the handle is owned below.
    let process = unsafe { OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, 0, pid) };
    if process.is_null() {
        return Err(io::Error::last_os_error());
    }
    let process = owned(process);
    // SAFETY: the handle is open.
    check(unsafe { TerminateProcess(process.as_raw_handle(), 1) })?;
    // SAFETY: the handle is open; a timeout only leaves the process dying.
    unsafe { WaitForSingleObject(process.as_raw_handle(), 2000) };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_process_is_found_in_its_session_with_its_path() {
        let pid = std::process::id();
        let mut session = 0;
        // SAFETY: `session` is a live local.
        check(unsafe {
            windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId(pid, &mut session)
        })
        .unwrap();
        let found = session_processes(session).unwrap();
        let me = found.iter().find(|p| p.pid == pid).expect("listed");
        assert!(!me.system);
        let exe = std::env::current_exe().unwrap();
        assert!(me.name.eq_ignore_ascii_case(&exe.file_name().unwrap().to_string_lossy()));
        assert_eq!(process_path(pid).unwrap(), exe);
    }
}
