//! Win32 named pipes in byte mode with overlapped I/O; the only module of the crate allowed
//! to use `unsafe`.

use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr;
use std::sync::Arc;
use windows_sys::Win32::Foundation::{
    ERROR_BROKEN_PIPE, ERROR_FILE_NOT_FOUND, ERROR_IO_PENDING, ERROR_PIPE_BUSY,
    ERROR_PIPE_CONNECTED, ERROR_PIPE_NOT_CONNECTED, HANDLE, INVALID_HANDLE_VALUE, LocalFree,
    WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, RevertToSelf,
    SECURITY_ATTRIBUTES, TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TOKEN_USER, TokenIntegrityLevel,
    TokenIsAppContainer, TokenSessionId, TokenUser,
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
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentThread, INFINITE, OpenThreadToken, SetEvent, WaitForMultipleObjects,
};

/// SYSTEM and administrators get everything, interactive users read and write, network
/// logons nothing; the Medium no-write-up label keeps Low and AppContainer clients out.
/// No owner: it defaults to the creator, SYSTEM in the service, and naming SYSTEM from
/// any other process fails with `ERROR_INVALID_OWNER`.
pub const PIPE_SDDL: &str = "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;IU)(D;;GA;;;NU)S:(ML;;NW;;;ME)";

const BUFFER: u32 = 64 * 1024;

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
        matches!(wait_any(&[self.raw()], 0), Ok(Some(0)))
    }

    /// Waits up to `ms` for the event; false on timeout.
    pub fn wait(&self, ms: u32) -> bool {
        matches!(wait_any(&[self.raw()], ms), Ok(Some(0)))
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

/// One end of a connection, shared by its reader and writer threads.
pub struct Pipe {
    handle: OwnedHandle,
    cancel: Event,
    stop: Option<Arc<Event>>,
}

/// The client token as the server sees it through impersonation.
pub struct ClientToken {
    pub rid: u32,
    pub app_container: bool,
    pub sid: String,
    pub session: u32,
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

    /// Opens the client end, waiting up to `ms` while all instances are busy. The service
    /// may identify the client but not act as it.
    pub fn open(name: &str, ms: u32, stop: Option<Arc<Event>>) -> io::Result<Self> {
        let name = wide(name);
        loop {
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
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                    // SAFETY: the name is NUL-terminated and lives through the call.
                    if unsafe { WaitNamedPipeW(name.as_ptr(), ms) } == 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                Err(e) if e.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) => {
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
            Err(e)
                if [ERROR_BROKEN_PIPE, ERROR_PIPE_NOT_CONNECTED]
                    .map(|c| Some(c as i32))
                    .contains(&e.raw_os_error()) =>
            {
                Ok(0)
            }
            other => other,
        }
    }

    pub fn write(&self, buf: &[u8]) -> io::Result<usize> {
        self.transfer(Op::Write(buf), INFINITE)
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
        let mut waits = vec![self.cancel.raw()];
        waits.extend(self.stop.as_ref().map(|s| s.raw()));
        if wait_any(&waits, 0)?.is_some() {
            return Err(cancelled());
        }
        let event = Event::new()?;
        waits.insert(0, event.raw());
        let mut overlapped = OVERLAPPED {
            hEvent: event.raw(),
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
        if connecting && error.raw_os_error() == Some(ERROR_PIPE_CONNECTED as i32) {
            return Ok(0);
        }
        if error.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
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

    /// Reads the client's token. Fails until the client has written something.
    pub fn client_token(&self) -> io::Result<ClientToken> {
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
        let token = owned(token)?;
        let label = query(&token, TokenIntegrityLevel)?;
        // SAFETY: the buffer holds a TOKEN_MANDATORY_LABEL whose SID points into it.
        let rid = unsafe {
            let sid = (*label.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid;
            let count = *GetSidSubAuthorityCount(sid);
            if count == 0 {
                return Err(io::Error::other("integrity label without a RID"));
            }
            *GetSidSubAuthority(sid, count as u32 - 1)
        };
        let user = query(&token, TokenUser)?;
        // SAFETY: the buffer holds a TOKEN_USER whose SID points into it.
        let sid = sid_string(unsafe { (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid })?;
        let session = query(&token, TokenSessionId)?;
        let app_container = query(&token, TokenIsAppContainer)?;
        // SAFETY: both classes are a u32; the buffers are 8-aligned and at least that long.
        let (session, app_container) = unsafe {
            (
                *session.as_ptr().cast::<u32>(),
                *app_container.as_ptr().cast::<u32>(),
            )
        };
        Ok(ClientToken {
            rid,
            app_container: app_container != 0,
            sid,
            session,
        })
    }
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
    //! Runs code on this thread under a copy of the process token at a lower integrity level.

    use super::*;
    use windows_sys::Win32::Security::Authorization::ConvertStringSidToSidW;
    use windows_sys::Win32::Security::{
        DuplicateTokenEx, GetLengthSid, SID_AND_ATTRIBUTES, SecurityImpersonation,
        SetTokenInformation, TOKEN_ADJUST_DEFAULT, TOKEN_DUPLICATE, TOKEN_IMPERSONATE,
        TokenImpersonation,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, OpenProcessToken, SetThreadToken,
    };

    const SE_GROUP_INTEGRITY: u32 = 0x20;

    pub fn as_level<T>(rid: u32, f: impl FnOnce() -> T) -> T {
        let mut process = ptr::null_mut();
        // SAFETY: the pseudo-handle needs no closing; `process` is writable.
        check(unsafe {
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_DUPLICATE | TOKEN_QUERY,
                &mut process,
            )
        })
        .unwrap();
        let process = owned(process).unwrap();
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
}
