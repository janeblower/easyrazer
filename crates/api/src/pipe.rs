//! Win32 named pipes in byte mode with overlapped I/O; the only module of the crate allowed
//! to use `unsafe`.

use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    ERROR_BROKEN_PIPE, ERROR_FILE_NOT_FOUND, ERROR_IO_PENDING, ERROR_PIPE_BUSY,
    ERROR_PIPE_CONNECTED, ERROR_PIPE_NOT_CONNECTED, ERROR_SEM_TIMEOUT, FILETIME, HANDLE,
    INVALID_HANDLE_VALUE, LocalFree, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, RevertToSelf,
    SECURITY_ATTRIBUTES, TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TOKEN_STATISTICS, TOKEN_USER,
    TokenIntegrityLevel, TokenIsAppContainer, TokenSessionId, TokenStatistics, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FILE_READ_DATA,
    FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA, OPEN_EXISTING, PIPE_ACCESS_DUPLEX, ReadFile,
    SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT, WriteFile,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId,
    GetNamedPipeClientSessionId, GetNamedPipeServerProcessId, GetNamedPipeServerSessionId,
    ImpersonateNamedPipeClient, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
    PIPE_UNLIMITED_INSTANCES, WaitNamedPipeW,
};
use windows_sys::Win32::System::Services::{
    CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatusEx, SC_MANAGER_CONNECT,
    SC_STATUS_PROCESS_INFO, SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_STATUS_PROCESS,
};
use windows_sys::Win32::System::SystemInformation::GetSystemTimePreciseAsFileTime;
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentThread, GetProcessTimes, INFINITE, OpenProcess, OpenProcessToken,
    OpenThreadToken, PROCESS_QUERY_LIMITED_INFORMATION, ResetEvent, SetEvent,
    WaitForMultipleObjects,
};

/// SYSTEM, administrators and the owner get everything; interactive users read and write
/// but may not add instances (`0x12019b` is generic read and write without
/// `FILE_CREATE_PIPE_INSTANCE`); network logons nothing; the Medium no-write-up, no-read-up
/// label keeps Low and AppContainer clients out. No owner is named: it defaults to the
/// creator, SYSTEM in the service (naming SYSTEM from any other process fails with
/// `ERROR_INVALID_OWNER`); owner rights let a `--console` server or a test add instances.
pub const PIPE_SDDL: &str =
    "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;OW)(A;;0x12019b;;;IU)(D;;GA;;;NU)S:(ML;;NWNR;;;ME)";

const BUFFER: u32 = 64 * 1024;
const BUSY_POLL_MS: u32 = 50;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn owned(handle: HANDLE) -> io::Result<OwnedHandle> {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        Err(io::Error::last_os_error())
    } else {
        // SAFETY: the call returned a fresh handle that nothing else owns.
        Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
    }
}

fn check(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn is_os(e: &io::Error, code: u32) -> bool {
    e.raw_os_error() == Some(code as i32)
}

/// A manual-reset event.
pub struct Event(OwnedHandle);

impl Event {
    pub fn new() -> io::Result<Self> {
        // SAFETY: null name and attributes request an unnamed event, initially unset.
        owned(unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) }).map(Self)
    }

    pub fn set(&self) {
        // SAFETY: the event handle is owned and live.
        unsafe { SetEvent(self.0.as_raw_handle()) };
    }

    pub fn is_set(&self) -> bool {
        self.wait(0)
    }

    /// Waits up to `ms` for the event; false on timeout.
    pub fn wait(&self, ms: u32) -> bool {
        matches!(wait_any(&[self.raw()], ms), Ok(Some(0)))
    }

    fn reset(&self) {
        // SAFETY: the event handle is owned and live.
        unsafe { ResetEvent(self.0.as_raw_handle()) };
    }

    fn raw(&self) -> HANDLE {
        self.0.as_raw_handle()
    }
}

fn wait_any(handles: &[HANDLE], ms: u32) -> io::Result<Option<usize>> {
    // SAFETY: `handles` holds live handles owned by the caller for the whole wait.
    match unsafe { WaitForMultipleObjects(handles.len() as u32, handles.as_ptr(), 0, ms) } {
        WAIT_TIMEOUT => Ok(None),
        rc if ((rc - WAIT_OBJECT_0) as usize) < handles.len() => {
            Ok(Some((rc - WAIT_OBJECT_0) as usize))
        }
        _ => Err(io::Error::last_os_error()),
    }
}

/// One end of a connection, shared by one reading and one writing thread; each direction
/// reuses its own completion event.
pub struct Pipe {
    handle: OwnedHandle,
    cancel: Event,
    stop: Option<Arc<Event>>,
    read_done: Event,
    write_done: Event,
}

/// What the server needs from a client token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenFacts {
    pub rid: u32,
    pub app_container: bool,
    pub sid: String,
    pub session: u32,
    /// The logon session, `TokenStatistics.AuthenticationId`.
    pub logon: u64,
}

enum Op<'a> {
    Connect,
    Read(&'a mut [u8]),
    Write(&'a [u8]),
}

impl Pipe {
    fn new(handle: OwnedHandle, stop: Option<Arc<Event>>) -> io::Result<Self> {
        Ok(Self {
            handle,
            cancel: Event::new()?,
            stop,
            read_done: Event::new()?,
            write_done: Event::new()?,
        })
    }

    /// Creates a server instance. Only `first` may create the pipe; it fails if the name
    /// already exists, so another process cannot stand in for the service.
    pub fn create(name: &str, sddl: &str, first: bool, stop: Arc<Event>) -> io::Result<Self> {
        let mut descriptor = ptr::null_mut();
        let sddl = wide(sddl);
        // SAFETY: the input is NUL-terminated; the output pointer is writable.
        check(unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                ptr::null_mut(),
            )
        })?;
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        let flags = if first {
            FILE_FLAG_FIRST_PIPE_INSTANCE
        } else {
            0
        };
        // SAFETY: the descriptor and the NUL-terminated name stay alive through creation.
        let handle = owned(unsafe {
            CreateNamedPipeW(
                wide(name).as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | flags,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                BUFFER,
                BUFFER,
                0,
                &attributes,
            )
        });
        // SAFETY: the converter allocated the descriptor with LocalAlloc; creation copied it.
        unsafe { LocalFree(descriptor) };
        Self::new(handle?, Some(stop))
    }

    /// Opens the client end, waiting up to `ms` while all instances are busy, or until
    /// `stop`. The service may identify the client but not act as it.
    pub fn open(name: &str, ms: u32, stop: Option<Arc<Event>>) -> io::Result<Self> {
        let name = wide(name);
        let deadline = Instant::now() + Duration::from_millis(ms.into());
        loop {
            if stop.as_ref().is_some_and(|s| s.is_set()) {
                return Err(cancelled());
            }
            // SAFETY: the name is NUL-terminated and lives through the call; nothing is inherited.
            let handle = unsafe {
                CreateFileW(
                    name.as_ptr(),
                    FILE_READ_DATA | FILE_WRITE_DATA | FILE_WRITE_ATTRIBUTES,
                    0,
                    ptr::null(),
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                    ptr::null_mut(),
                )
            };
            match owned(handle) {
                Ok(handle) => return Self::new(handle, stop),
                Err(e) if is_os(&e, ERROR_PIPE_BUSY) => {
                    if Instant::now() >= deadline {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "pipe busy"));
                    }
                    // Short waits, so `stop` is noticed between them.
                    // SAFETY: the name is NUL-terminated and lives through the call.
                    if unsafe { WaitNamedPipeW(name.as_ptr(), BUSY_POLL_MS) } == 0 {
                        let e = io::Error::last_os_error();
                        if !is_os(&e, ERROR_SEM_TIMEOUT) && !is_os(&e, ERROR_FILE_NOT_FOUND) {
                            return Err(e);
                        }
                    }
                }
                Err(e) if is_os(&e, ERROR_FILE_NOT_FOUND) => {
                    return Err(io::Error::new(io::ErrorKind::NotFound, "pipe not found"));
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Waits for a client on a server instance.
    pub fn accept(&self) -> io::Result<()> {
        self.transfer(Op::Connect, INFINITE).map(|_| ())
    }

    pub fn read(&self, buf: &mut [u8], ms: u32) -> io::Result<usize> {
        match self.transfer(Op::Read(buf), ms) {
            Err(e) if is_os(&e, ERROR_BROKEN_PIPE) || is_os(&e, ERROR_PIPE_NOT_CONNECTED) => Ok(0),
            other => other,
        }
    }

    pub fn write(&self, buf: &[u8], ms: u32) -> io::Result<usize> {
        self.transfer(Op::Write(buf), ms)
    }

    /// Drops the client from a server instance at once, unread data included, even while
    /// other threads still hold the instance.
    pub fn disconnect(&self) {
        self.cancel();
        // SAFETY: the pipe is a live server instance.
        unsafe { DisconnectNamedPipe(self.handle.as_raw_handle()) };
    }

    /// Ends pending and future reads and writes on this pipe.
    pub fn cancel(&self) {
        self.cancel.set();
    }

    fn transfer(&self, op: Op<'_>, ms: u32) -> io::Result<usize> {
        let done = match op {
            Op::Write(_) => &self.write_done,
            Op::Connect | Op::Read(_) => &self.read_done,
        };
        let mut waits = vec![done.raw(), self.cancel.raw()];
        waits.extend(self.stop.as_ref().map(|s| s.raw()));
        if wait_any(&waits[1..], 0)?.is_some() {
            return Err(cancelled());
        }
        done.reset();
        let mut overlapped = OVERLAPPED {
            hEvent: done.raw(),
            ..Default::default()
        };
        let mut bytes = 0;
        let pipe = self.handle.as_raw_handle();
        let connecting = matches!(op, Op::Connect);
        let ok = match op {
            // SAFETY: the pipe is overlapped; event and OVERLAPPED live until completion or cancellation.
            Op::Connect => unsafe { ConnectNamedPipe(pipe, &mut overlapped) },
            // SAFETY: the buffer and OVERLAPPED live until completion or cancellation.
            Op::Read(buf) => unsafe {
                ReadFile(
                    pipe,
                    buf.as_mut_ptr(),
                    buf.len() as u32,
                    &mut bytes,
                    &mut overlapped,
                )
            },
            // SAFETY: the buffer and OVERLAPPED live until completion or cancellation.
            Op::Write(buf) => unsafe {
                WriteFile(
                    pipe,
                    buf.as_ptr(),
                    buf.len() as u32,
                    &mut bytes,
                    &mut overlapped,
                )
            },
        };
        if ok != 0 {
            return Ok(bytes as usize);
        }
        let error = io::Error::last_os_error();
        if connecting && is_os(&error, ERROR_PIPE_CONNECTED) {
            return Ok(0);
        }
        if !is_os(&error, ERROR_IO_PENDING) {
            return Err(error);
        }
        let waited = wait_any(&waits, ms);
        if !matches!(waited, Ok(Some(0))) {
            // SAFETY: the pipe is live and this OVERLAPPED identifies only our operation.
            unsafe { CancelIoEx(pipe, &overlapped) };
            // SAFETY: drain the cancellation before the operation's storage goes away, even if
            // it raced completion.
            unsafe { GetOverlappedResult(pipe, &overlapped, &mut bytes, 1) };
            return Err(match waited {
                Err(e) => e,
                Ok(None) => io::Error::new(io::ErrorKind::TimedOut, "pipe timeout"),
                Ok(Some(_)) => cancelled(),
            });
        }
        // SAFETY: the completion event is signaled and all operation storage is still live.
        check(unsafe { GetOverlappedResult(pipe, &overlapped, &mut bytes, 0) })?;
        Ok(bytes as usize)
    }

    pub fn client_pid(&self) -> io::Result<u32> {
        let mut pid = 0;
        // SAFETY: the pipe is live; `pid` is writable.
        check(unsafe { GetNamedPipeClientProcessId(self.handle.as_raw_handle(), &mut pid) })?;
        Ok(pid)
    }

    pub fn client_session(&self) -> io::Result<u32> {
        let mut session = 0;
        // SAFETY: the pipe is live; `session` is writable.
        check(unsafe { GetNamedPipeClientSessionId(self.handle.as_raw_handle(), &mut session) })?;
        Ok(session)
    }

    pub fn server_pid(&self) -> io::Result<u32> {
        let mut pid = 0;
        // SAFETY: the pipe is live; `pid` is writable.
        check(unsafe { GetNamedPipeServerProcessId(self.handle.as_raw_handle(), &mut pid) })?;
        Ok(pid)
    }

    pub fn server_session(&self) -> io::Result<u32> {
        let mut session = 0;
        // SAFETY: the pipe is live; `session` is writable.
        check(unsafe { GetNamedPipeServerSessionId(self.handle.as_raw_handle(), &mut session) })?;
        Ok(session)
    }

    /// The token the client connected with, which may be one its thread impersonates.
    /// Fails until the client has written something.
    pub fn client_token(&self) -> io::Result<TokenFacts> {
        // SAFETY: the pipe is live and connected.
        check(unsafe { ImpersonateNamedPipeClient(self.handle.as_raw_handle()) })?;
        let mut token = ptr::null_mut();
        // OpenAsSelf: an identification-level token cannot pass the access check itself.
        // SAFETY: the pseudo-handle needs no closing; `token` is writable.
        let opened = unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut token) };
        let error = io::Error::last_os_error();
        // SAFETY: no arguments.
        if unsafe { RevertToSelf() } == 0 {
            // Carrying on would run the service as the client.
            std::process::abort();
        }
        if opened == 0 {
            return Err(error);
        }
        facts(&owned(token)?)
    }
}

/// A process by PID: its primary token and when it was created.
pub struct ProcessFacts {
    pub token: TokenFacts,
    /// Creation time, in the units of `now`.
    pub created: u64,
}

fn filetime(time: FILETIME) -> u64 {
    (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)
}

/// The current time as a FILETIME count.
pub fn now() -> u64 {
    let mut time = FILETIME::default();
    // SAFETY: `time` is writable.
    unsafe { GetSystemTimePreciseAsFileTime(&mut time) };
    filetime(time)
}

pub fn process(pid: u32) -> io::Result<ProcessFacts> {
    // SAFETY: takes values only; the handle goes straight to `owned`.
    let process = owned(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) })?;
    let mut token = ptr::null_mut();
    // SAFETY: the process handle is live; `token` is writable.
    check(unsafe { OpenProcessToken(process.as_raw_handle(), TOKEN_QUERY, &mut token) })?;
    let token = facts(&owned(token)?)?;
    let mut times = [FILETIME::default(); 4];
    let [created, exited, kernel, user] = &mut times;
    // SAFETY: the process handle is live; the four outputs are writable.
    check(unsafe { GetProcessTimes(process.as_raw_handle(), created, exited, kernel, user) })?;
    Ok(ProcessFacts {
        token,
        created: filetime(times[0]),
    })
}

fn facts(token: &OwnedHandle) -> io::Result<TokenFacts> {
    let label = query(token, TokenIntegrityLevel)?;
    // SAFETY: the buffer holds a TOKEN_MANDATORY_LABEL whose SID points into it.
    let rid = unsafe {
        let sid = (*label.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid;
        let count = *GetSidSubAuthorityCount(sid);
        if count == 0 {
            return Err(io::Error::other("integrity label without a RID"));
        }
        *GetSidSubAuthority(sid, count as u32 - 1)
    };
    let user = query(token, TokenUser)?;
    // SAFETY: the buffer holds a TOKEN_USER whose SID points into it.
    let sid = sid_string(unsafe { (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid })?;
    let session = query(token, TokenSessionId)?;
    let app_container = query(token, TokenIsAppContainer)?;
    let statistics = query(token, TokenStatistics)?;
    // SAFETY: the buffers are 8-aligned and hold a u32, a u32 and a TOKEN_STATISTICS.
    let (session, app_container, logon) = unsafe {
        let logon = (*statistics.as_ptr().cast::<TOKEN_STATISTICS>()).AuthenticationId;
        (
            *session.as_ptr().cast::<u32>(),
            *app_container.as_ptr().cast::<u32>(),
            (u64::from(logon.HighPart as u32) << 32) | u64::from(logon.LowPart),
        )
    };
    Ok(TokenFacts {
        rid,
        app_container: app_container != 0,
        sid,
        session,
        logon,
    })
}

fn cancelled() -> io::Error {
    // Not `Interrupted`: `read_exact` and `write_all` retry that forever.
    io::Error::new(io::ErrorKind::ConnectionAborted, "pipe closed")
}

/// Token information of `class`, in a buffer aligned for any of the structures it holds.
fn query(token: &OwnedHandle, class: i32) -> io::Result<Vec<u64>> {
    let mut length = 0;
    // SAFETY: a null buffer of size 0 asks only for the size.
    unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            class,
            ptr::null_mut(),
            0,
            &mut length,
        )
    };
    let mut buffer = vec![0u64; (length as usize).div_ceil(8).max(1)];
    // SAFETY: the buffer is writable for the length passed.
    check(unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            class,
            buffer.as_mut_ptr().cast(),
            (buffer.len() * 8) as u32,
            &mut length,
        )
    })?;
    Ok(buffer)
}

fn sid_string(sid: windows_sys::Win32::Security::PSID) -> io::Result<String> {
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

/// The PID of the running service `name`, as the SCM knows it; `None` when not running.
pub fn service_pid(name: &str) -> io::Result<Option<u32>> {
    struct Sc(windows_sys::Win32::System::Services::SC_HANDLE);
    impl Drop for Sc {
        fn drop(&mut self) {
            // SAFETY: the handle came from the SCM and is closed once.
            unsafe { CloseServiceHandle(self.0) };
        }
    }
    let open = |handle: windows_sys::Win32::System::Services::SC_HANDLE| {
        if handle.is_null() {
            Err(io::Error::last_os_error())
        } else {
            Ok(Sc(handle))
        }
    };
    // SAFETY: null machine and database select the local active database.
    let manager = open(unsafe { OpenSCManagerW(ptr::null(), ptr::null(), SC_MANAGER_CONNECT) })?;
    // SAFETY: the manager is live; the name is NUL-terminated.
    let service =
        open(unsafe { OpenServiceW(manager.0, wide(name).as_ptr(), SERVICE_QUERY_STATUS) })?;
    let mut status = SERVICE_STATUS_PROCESS::default();
    let mut needed = 0;
    // SAFETY: the buffer is a SERVICE_STATUS_PROCESS of the size passed.
    check(unsafe {
        QueryServiceStatusEx(
            service.0,
            SC_STATUS_PROCESS_INFO,
            ptr::addr_of_mut!(status).cast(),
            size_of::<SERVICE_STATUS_PROCESS>() as u32,
            &mut needed,
        )
    })?;
    Ok(
        (status.dwCurrentState == SERVICE_RUNNING && status.dwProcessId != 0)
            .then_some(status.dwProcessId),
    )
}

#[cfg(test)]
pub mod testing {
    //! Token tricks for tests: lower-integrity copies, impersonation, lowering the process.

    use super::*;
    use windows_sys::Win32::Security::Authorization::ConvertStringSidToSidW;
    use windows_sys::Win32::Security::{
        CreateRestrictedToken, DuplicateTokenEx, GetLengthSid, SID_AND_ATTRIBUTES,
        SecurityImpersonation, SetTokenInformation, TOKEN_ADJUST_DEFAULT, TOKEN_ASSIGN_PRIMARY,
        TOKEN_DUPLICATE, TOKEN_IMPERSONATE, TokenImpersonation,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, SetThreadToken};

    const SE_GROUP_INTEGRITY: u32 = 0x20;

    fn set_level(token: &OwnedHandle, rid: u32) {
        let mut sid = ptr::null_mut();
        // SAFETY: the string is NUL-terminated; `sid` is writable.
        check(unsafe { ConvertStringSidToSidW(wide(&format!("S-1-16-{rid}")).as_ptr(), &mut sid) })
            .unwrap();
        let label = TOKEN_MANDATORY_LABEL {
            Label: SID_AND_ATTRIBUTES {
                Sid: sid,
                Attributes: SE_GROUP_INTEGRITY,
            },
        };
        // SAFETY: the label and its SID live through the call; lowering needs no privilege.
        let set = unsafe {
            SetTokenInformation(
                token.as_raw_handle(),
                TokenIntegrityLevel,
                ptr::addr_of!(label).cast(),
                size_of::<TOKEN_MANDATORY_LABEL>() as u32 + GetLengthSid(sid),
            )
        };
        // SAFETY: the SID came from LocalAlloc in the converter.
        unsafe { LocalFree(sid) };
        check(set).unwrap();
    }

    fn process_handle(access: u32) -> OwnedHandle {
        let mut token = ptr::null_mut();
        // SAFETY: the pseudo-handle needs no closing; `token` is writable.
        check(unsafe { OpenProcessToken(GetCurrentProcess(), access, &mut token) }).unwrap();
        owned(token).unwrap()
    }

    /// An impersonation copy of the process token, at integrity `rid` if given.
    pub fn copy_at(rid: Option<u32>) -> OwnedHandle {
        let process = process_handle(TOKEN_DUPLICATE | TOKEN_QUERY);
        let mut token = ptr::null_mut();
        // SAFETY: the source token is live; `token` is writable.
        check(unsafe {
            DuplicateTokenEx(
                process.as_raw_handle(),
                TOKEN_QUERY | TOKEN_IMPERSONATE | TOKEN_ADJUST_DEFAULT,
                ptr::null(),
                SecurityImpersonation,
                TokenImpersonation,
                &mut token,
            )
        })
        .unwrap();
        let token = owned(token).unwrap();
        if let Some(rid) = rid {
            set_level(&token, rid);
        }
        token
    }

    /// Runs `f` on this thread impersonating `token`.
    pub fn impersonating<T>(token: &OwnedHandle, f: impl FnOnce() -> T) -> T {
        // SAFETY: null thread means this thread; the token is an impersonation token.
        check(unsafe { SetThreadToken(ptr::null(), token.as_raw_handle()) }).unwrap();
        struct Revert;
        impl Drop for Revert {
            fn drop(&mut self) {
                // SAFETY: no arguments.
                unsafe { RevertToSelf() };
            }
        }
        let _revert = Revert;
        f()
    }

    /// An impersonation copy of the process token without the administrators group, at
    /// integrity `rid`: a standard user's token even in an admin's process.
    pub fn standard_copy(rid: u32) -> OwnedHandle {
        let process = process_handle(TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ASSIGN_PRIMARY);
        let mut admins = ptr::null_mut();
        // SAFETY: the string is NUL-terminated; `admins` is writable.
        check(unsafe { ConvertStringSidToSidW(wide("S-1-5-32-544").as_ptr(), &mut admins) })
            .unwrap();
        let deny = SID_AND_ATTRIBUTES {
            Sid: admins,
            Attributes: 0,
        };
        let mut restricted = ptr::null_mut();
        // SAFETY: the token is live; `deny` and its SID live through the call.
        let made = unsafe {
            CreateRestrictedToken(
                process.as_raw_handle(),
                0,
                1,
                &deny,
                0,
                ptr::null(),
                0,
                ptr::null(),
                &mut restricted,
            )
        };
        // SAFETY: the SID came from LocalAlloc in the converter.
        unsafe { LocalFree(admins) };
        check(made).unwrap();
        let restricted = owned(restricted).unwrap();
        let mut token = ptr::null_mut();
        // SAFETY: the source token is live; `token` is writable.
        check(unsafe {
            DuplicateTokenEx(
                restricted.as_raw_handle(),
                TOKEN_QUERY | TOKEN_IMPERSONATE | TOKEN_ADJUST_DEFAULT,
                ptr::null(),
                SecurityImpersonation,
                TokenImpersonation,
                &mut token,
            )
        })
        .unwrap();
        let token = owned(token).unwrap();
        set_level(&token, rid);
        token
    }

    pub fn as_level<T>(rid: u32, f: impl FnOnce() -> T) -> T {
        impersonating(&copy_at(Some(rid)), f)
    }

    /// Opens the client end with dynamic context tracking: the server sees whatever token
    /// the writing thread has at each write, as an attacker's client would arrange.
    pub fn open_dynamic(name: &str) -> Pipe {
        use windows_sys::Win32::Storage::FileSystem::SECURITY_CONTEXT_TRACKING;
        // SAFETY: the name is NUL-terminated and lives through the call; nothing is inherited.
        let handle = unsafe {
            CreateFileW(
                wide(name).as_ptr(),
                FILE_READ_DATA | FILE_WRITE_DATA | FILE_WRITE_ATTRIBUTES,
                0,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED
                    | SECURITY_SQOS_PRESENT
                    | SECURITY_IDENTIFICATION
                    | SECURITY_CONTEXT_TRACKING,
                ptr::null_mut(),
            )
        };
        Pipe::new(owned(handle).unwrap(), None).unwrap()
    }

    /// An impersonation token of another account, from its password.
    pub fn logon(user: &str, password: &str) -> OwnedHandle {
        use windows_sys::Win32::Security::{
            LOGON32_LOGON_INTERACTIVE, LOGON32_PROVIDER_DEFAULT, LogonUserW,
        };
        let mut primary = ptr::null_mut();
        // SAFETY: the strings are NUL-terminated; `primary` is writable.
        check(unsafe {
            LogonUserW(
                wide(user).as_ptr(),
                wide(".").as_ptr(),
                wide(password).as_ptr(),
                LOGON32_LOGON_INTERACTIVE,
                LOGON32_PROVIDER_DEFAULT,
                &mut primary,
            )
        })
        .unwrap();
        let primary = owned(primary).unwrap();
        let mut token = ptr::null_mut();
        // SAFETY: the source token is live; `token` is writable.
        check(unsafe {
            DuplicateTokenEx(
                primary.as_raw_handle(),
                TOKEN_QUERY | TOKEN_IMPERSONATE,
                ptr::null(),
                SecurityImpersonation,
                TokenImpersonation,
                &mut token,
            )
        })
        .unwrap();
        owned(token).unwrap()
    }

    /// Lowers the whole process; only for a child process spawned for one test.
    pub fn lower_process(rid: u32) {
        set_level(&process_handle(TOKEN_ADJUST_DEFAULT | TOKEN_QUERY), rid);
    }
}
