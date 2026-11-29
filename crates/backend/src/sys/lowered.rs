//! A High window's helper processes at Medium: file dialogs load shell extensions and links
//! start a browser, neither of which belongs at High, where code from a Medium-writable place
//! could type into elevated windows.

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::{
    HANDLE, HANDLE_FLAG_INHERIT, LocalFree, SetHandleInformation, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::Authorization::ConvertStringSidToSidW;
use windows_sys::Win32::Security::{
    DuplicateTokenEx, GetLengthSid, SECURITY_ATTRIBUTES, SID_AND_ATTRIBUTES, SecurityImpersonation,
    SetTokenInformation, TOKEN_ADJUST_DEFAULT, TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE,
    TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TokenIntegrityLevel, TokenPrimary,
};
use windows_sys::Win32::System::LibraryLoader::{
    LOAD_LIBRARY_SEARCH_APPLICATION_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32, SetDefaultDllDirectories,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CreateProcessAsUserW, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
    CREATE_SUSPENDED, GetExitCodeProcess, InitializeProcThreadAttributeList, ResumeThread,
    TerminateProcess,
    LPPROC_THREAD_ATTRIBUTE_LIST, OpenProcessToken, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
    PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOEXW, UpdateProcThreadAttribute,
    WaitForSingleObject,
};
use windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;

/// `SECURITY_MANDATORY_MEDIUM_RID`.
const MEDIUM: u32 = 0x2000;
/// `SE_GROUP_INTEGRITY`.
const SE_GROUP_INTEGRITY: u32 = 0x20;

fn check(ok: i32) -> io::Result<()> {
    if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

fn owned(handle: HANDLE) -> OwnedHandle {
    // SAFETY: callers pass a handle they just opened and own nowhere else.
    unsafe { OwnedHandle::from_raw_handle(handle) }
}

fn wide(text: &OsStr) -> Vec<u16> {
    text.encode_wide().chain(Some(0)).collect()
}

/// Loads DLLs only from System32 and the program's own directory, never from the current
/// directory or `PATH`.
pub fn safe_dll_search() -> io::Result<()> {
    // SAFETY: takes flags only.
    check(unsafe { SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32 | LOAD_LIBRARY_SEARCH_APPLICATION_DIR) })
}

/// Lets process `pid`, just started or asked to come forward, take the foreground this process
/// got from the user's click.
pub fn allow_foreground_to(pid: u32) {
    // SAFETY: takes no pointers.
    unsafe { AllowSetForegroundWindow(pid) };
}

/// A copy of this process's token at Medium.
fn medium_token() -> io::Result<OwnedHandle> {
    let mut own: HANDLE = null_mut();
    let access = TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ADJUST_DEFAULT | TOKEN_ASSIGN_PRIMARY;
    let process = super::current_process();
    // SAFETY: the process handle is live; `own` receives a handle we then own.
    check(unsafe { OpenProcessToken(process.as_raw_handle(), access, &mut own) })?;
    let own = owned(own);
    let mut copy: HANDLE = null_mut();
    // SAFETY: the source token is open; `copy` receives a handle we then own.
    check(unsafe { DuplicateTokenEx(own.as_raw_handle(), access, null(), SecurityImpersonation, TokenPrimary, &mut copy) })?;
    let copy = owned(copy);
    let text = wide(OsStr::new(&format!("S-1-16-{MEDIUM}")));
    let mut sid = null_mut();
    // SAFETY: the string is NUL-terminated; the SID is freed below.
    check(unsafe { ConvertStringSidToSidW(text.as_ptr(), &mut sid) })?;
    // SAFETY: the SID was just made valid.
    let sid_length = unsafe { GetLengthSid(sid) };
    let label = TOKEN_MANDATORY_LABEL { Label: SID_AND_ATTRIBUTES { Sid: sid, Attributes: SE_GROUP_INTEGRITY } };
    // SAFETY: `label` points at a live SID for the call; the length counts it.
    let set = check(unsafe {
        SetTokenInformation(copy.as_raw_handle(), TokenIntegrityLevel, (&raw const label).cast(), size_of::<TOKEN_MANDATORY_LABEL>() as u32 + sid_length)
    });
    // SAFETY: the SID came from ConvertStringSidToSidW and is freed once.
    unsafe { LocalFree(sid) };
    set.map(|()| copy)
}

/// Both ends of a pipe; `child` inheritable, `ours` not.
fn pipe(child_reads: bool) -> io::Result<(OwnedHandle, OwnedHandle)> {
    let attributes = SECURITY_ATTRIBUTES { nLength: size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: null_mut(), bInheritHandle: 1 };
    let (mut read, mut write): (HANDLE, HANDLE) = (null_mut(), null_mut());
    // SAFETY: both outputs are live locals that receive handles we then own.
    check(unsafe { CreatePipe(&mut read, &mut write, &attributes, 0) })?;
    let (read, write) = (owned(read), owned(write));
    let (child, ours) = if child_reads { (read, write) } else { (write, read) };
    // SAFETY: the handle is open.
    check(unsafe { SetHandleInformation(ours.as_raw_handle(), HANDLE_FLAG_INHERIT, 0) })?;
    Ok((child, ours))
}

/// A helper process at Medium.
pub struct Lowered {
    process: OwnedHandle,
    pub pid: u32,
    /// What the helper reads, if it was given one; drop it to end its input.
    pub stdin: Option<File>,
    /// What the helper writes, if it was given one.
    pub stdout: Option<File>,
}

impl Lowered {
    /// Waits up to `timeout` for the helper to end and returns its exit code; `None` if it
    /// still runs.
    pub fn wait(&self, timeout: std::time::Duration) -> io::Result<Option<u32>> {
        let ms = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX - 1);
        // SAFETY: the handle is open.
        match unsafe { WaitForSingleObject(self.process.as_raw_handle(), ms) } {
            WAIT_OBJECT_0 => {}
            WAIT_TIMEOUT => return Ok(None),
            _ => return Err(io::Error::last_os_error()),
        }
        let mut code = 0;
        // SAFETY: the handle is open and `code` is a live local.
        check(unsafe { GetExitCodeProcess(self.process.as_raw_handle(), &mut code) })?;
        Ok(Some(code))
    }

    /// Ends the helper, which closes its pipes.
    pub fn terminate(&self) {
        // SAFETY: the handle is open.
        unsafe { TerminateProcess(self.process.as_raw_handle(), 1) };
    }
}

/// A job that ends every helper when this process ends, however it ends: the job's only
/// handle closes with the process.
fn helpers_job() -> io::Result<HANDLE> {
    static JOB: std::sync::OnceLock<Result<usize, i32>> = std::sync::OnceLock::new();
    let job = JOB.get_or_init(|| {
        // SAFETY: no name and default security; the handle is kept for the process's life.
        let job = unsafe { CreateJobObjectW(null(), null()) };
        if job.is_null() {
            return Err(io::Error::last_os_error().raw_os_error().unwrap_or(0));
        }
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        // What a helper starts, such as the browser for a link, is not the job's to end.
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK;
        // SAFETY: `limits` is a live JOBOBJECT_EXTENDED_LIMIT_INFORMATION of the size passed.
        let set = unsafe {
            SetInformationJobObject(job, JobObjectExtendedLimitInformation, (&raw const limits).cast(), size_of_val(&limits) as u32)
        };
        if set == 0 {
            return Err(io::Error::last_os_error().raw_os_error().unwrap_or(0));
        }
        Ok(job as usize)
    });
    job.map(|j| j as HANDLE).map_err(io::Error::from_raw_os_error)
}

/// Starts `exe` with `command_line` at Medium. It inherits only the pipes asked for, as its
/// standard input and output.
pub fn spawn_lowered(exe: &Path, command_line: &str, stdin: bool, stdout: bool) -> io::Result<Lowered> {
    let token = medium_token()?;
    let input = stdin.then(|| pipe(true)).transpose()?;
    let output = stdout.then(|| pipe(false)).transpose()?;
    let mut inherited: Vec<HANDLE> = [&input, &output].into_iter().flatten().map(|(child, _)| child.as_raw_handle()).collect();

    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    let mut list_memory: Vec<u64> = Vec::new();
    let mut list: LPPROC_THREAD_ATTRIBUTE_LIST = null_mut();
    if !inherited.is_empty() {
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.StartupInfo.hStdInput = input.as_ref().map_or(null_mut(), |(c, _)| c.as_raw_handle());
        startup.StartupInfo.hStdOutput = output.as_ref().map_or(null_mut(), |(c, _)| c.as_raw_handle());
        startup.StartupInfo.hStdError = startup.StartupInfo.hStdOutput;
        let mut size = 0;
        // SAFETY: a size query; it fails and only writes `size`.
        unsafe { InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut size) };
        list_memory = vec![0u64; size.div_ceil(8)];
        list = list_memory.as_mut_ptr().cast();
        // SAFETY: the memory is writable for `size` bytes and 8-aligned.
        check(unsafe { InitializeProcThreadAttributeList(list, 1, 0, &mut size) })?;
        // SAFETY: the list is initialized; the handle array outlives the process creation below.
        let updated = check(unsafe {
            UpdateProcThreadAttribute(
                list,
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                inherited.as_mut_ptr().cast(),
                inherited.len() * size_of::<HANDLE>(),
                null_mut(),
                null(),
            )
        });
        if let Err(e) = updated {
            // SAFETY: the list was initialized above and is deleted once.
            unsafe { DeleteProcThreadAttributeList(list) };
            return Err(e);
        }
        startup.lpAttributeList = list;
    }

    let exe_w = wide(exe.as_os_str());
    let mut command: Vec<u16> = command_line.encode_utf16().chain(Some(0)).collect();
    let mut info = PROCESS_INFORMATION::default();
    // SAFETY: the strings are NUL-terminated and outlive the call; the startup info and its
    // attribute list are initialized; `info` receives two handles we then own.
    let created = check(unsafe {
        CreateProcessAsUserW(
            token.as_raw_handle(),
            exe_w.as_ptr(),
            command.as_mut_ptr(),
            null(),
            null(),
            i32::from(!inherited.is_empty()),
            EXTENDED_STARTUPINFO_PRESENT | CREATE_SUSPENDED,
            null(),
            null(),
            (&raw const startup).cast(),
            &mut info,
        )
    });
    if !list.is_null() {
        // SAFETY: the list was initialized above and is deleted once.
        unsafe { DeleteProcThreadAttributeList(list) };
    }
    drop(list_memory);
    created?;
    let (process, thread) = (owned(info.hProcess), owned(info.hThread));
    // Suspended until it is in the job, so it cannot outlive this process.
    // SAFETY: both handles are open.
    let joined = helpers_job().and_then(|job| check(unsafe { AssignProcessToJobObject(job, process.as_raw_handle()) }));
    if let Err(e) = joined {
        // SAFETY: the handle is open.
        unsafe { TerminateProcess(process.as_raw_handle(), 1) };
        return Err(e);
    }
    // SAFETY: the thread handle is open.
    if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
        return Err(io::Error::last_os_error());
    }
    Ok(Lowered {
        process,
        pid: info.dwProcessId,
        stdin: input.map(|(_, ours)| File::from(ours)),
        stdout: output.map(|(_, ours)| File::from(ours)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    #[test]
    fn the_helper_runs_at_medium_with_only_its_pipes() {
        let system32 = super::super::windows_dir().unwrap().join("System32");
        let cmd = system32.join("cmd.exe");
        let whoami = system32.join("whoami.exe");
        let line = format!("\"{}\" /d /q /v:on /c \"set /p line=& \"{}\" /groups /fo csv & echo got !line!\"", cmd.display(), whoami.display());
        let mut child = spawn_lowered(&cmd, &line, true, true).unwrap();
        child.stdin.take().unwrap().write_all(b"hello\r\n").unwrap();
        let mut bytes = Vec::new();
        child.stdout.take().unwrap().read_to_end(&mut bytes).unwrap();
        let out = String::from_utf8_lossy(&bytes);
        assert_eq!(child.wait(std::time::Duration::from_secs(10)).unwrap(), Some(0));
        assert!(out.contains("S-1-16-8192"), "{out}");
        assert!(out.contains("got hello"), "{out}");
    }
}
