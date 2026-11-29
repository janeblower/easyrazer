//! What the watcher looks at in its session: the input desktop and the foreground window.

use super::process::owned;
use super::{check, token_integrity};
use std::io;
use std::os::windows::io::OwnedHandle;
use std::ptr;
use std::time::Duration;
use windows_sys::Win32::Foundation::{HANDLE, HWND};
use windows_sys::Win32::System::LibraryLoader::{
    LOAD_LIBRARY_SEARCH_SYSTEM32, SetDefaultDllDirectories,
};
use windows_sys::Win32::System::RemoteDesktop::{ProcessIdToSessionId, WTSQueryUserToken};
use windows_sys::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_READOBJECTS, GetUserObjectInformationW, OpenInputDesktop, UOI_NAME,
};
use windows_sys::Win32::System::Threading::GetCurrentProcessId;
use windows_sys::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, EVENT_SYSTEM_DESKTOPSWITCH, EVENT_SYSTEM_FOREGROUND, GetForegroundWindow,
    GetWindowThreadProcessId, MSG, MsgWaitForMultipleObjects, PM_REMOVE, PeekMessageW, QS_ALLINPUT,
    TranslateMessage, WINEVENT_OUTOFCONTEXT,
};

/// DLLs come from System32 only: the watcher needs nothing else, and runs as SYSTEM.
pub fn system_dlls_only() -> io::Result<()> {
    // SAFETY: takes flags only.
    check(unsafe { SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32) })
}

/// The name of the desktop that takes input now, such as `Default` or `Winlogon`.
pub fn input_desktop() -> io::Result<String> {
    // SAFETY: takes flags only; the handle is closed below.
    let desktop = unsafe { OpenInputDesktop(0, 0, DESKTOP_READOBJECTS) };
    if desktop.is_null() {
        return Err(io::Error::last_os_error());
    }
    let mut name = [0u16; 256];
    let mut needed = 0;
    // SAFETY: the buffer is writable for the size passed; the handle is open.
    let named = check(unsafe {
        GetUserObjectInformationW(
            desktop as HANDLE,
            UOI_NAME,
            name.as_mut_ptr().cast(),
            size_of_val(&name) as u32,
            &mut needed,
        )
    });
    // SAFETY: the handle was opened above and is not used after.
    unsafe { CloseDesktop(desktop) };
    named?;
    let length = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    Ok(String::from_utf16_lossy(&name[..length]))
}

/// The process of the foreground window; `None` while no window has the foreground.
pub fn foreground_process() -> Option<u32> {
    // SAFETY: no arguments.
    let window: HWND = unsafe { GetForegroundWindow() };
    if window.is_null() {
        return None;
    }
    let mut pid = 0;
    // SAFETY: `pid` is a live local; a window that just closed gives 0.
    unsafe { GetWindowThreadProcessId(window, &mut pid) };
    (pid != 0).then_some(pid)
}

/// The integrity RID of the user logged on in this process's session.
pub fn session_user_integrity() -> io::Result<u32> {
    let mut session = 0;
    // SAFETY: `session` is a live local.
    check(unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) })?;
    let mut token: HANDLE = ptr::null_mut();
    // SAFETY: `token` receives a handle we then own.
    check(unsafe { WTSQueryUserToken(session, &mut token) })?;
    let token: OwnedHandle = owned(token);
    token_integrity(&token)
}

extern "system" fn noticed(
    _hook: HWINEVENTHOOK,
    _event: u32,
    _window: HWND,
    _object: i32,
    _child: i32,
    _thread: u32,
    _time: u32,
) {
    // Only waking the loop matters: it looks again after every message.
}

/// Hooks that wake `wait` when the foreground window or the input desktop changes; on the
/// thread that waits, until dropped.
pub struct Hooks(Vec<HWINEVENTHOOK>);

impl Hooks {
    pub fn install() -> io::Result<Self> {
        let mut hooks = Vec::new();
        for event in [EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_DESKTOPSWITCH] {
            // SAFETY: an out-of-context hook with a callback that lives as long as the program.
            let hook = unsafe {
                SetWinEventHook(
                    event,
                    event,
                    ptr::null_mut(),
                    Some(noticed),
                    0,
                    0,
                    WINEVENT_OUTOFCONTEXT,
                )
            };
            if hook.is_null() {
                return Err(io::Error::last_os_error());
            }
            hooks.push(hook);
        }
        Ok(Self(hooks))
    }

    /// Waits up to `timeout` for a hook event or another message, and handles what came.
    pub fn wait(&self, timeout: Duration) {
        let ms = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX);
        // SAFETY: no handles to wait on; only the message queue.
        unsafe { MsgWaitForMultipleObjects(0, ptr::null(), 0, ms, QS_ALLINPUT) };
        let mut msg = MSG::default();
        // SAFETY: `msg` is a live local; messages of this thread only.
        while unsafe { PeekMessageW(&mut msg, ptr::null_mut(), 0, 0, PM_REMOVE) } != 0 {
            // SAFETY: `msg` was just filled by PeekMessageW.
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}

impl Drop for Hooks {
    fn drop(&mut self) {
        for &hook in &self.0 {
            // SAFETY: each hook was installed by this thread and is unhooked once.
            unsafe { UnhookWinEvent(hook) };
        }
    }
}
