//! What the watcher looks at in its session: the input desktop and the foreground window.

use super::process::owned;
use super::{check, token_integrity};
use std::io;
use std::os::windows::io::{AsRawHandle, OwnedHandle};
use std::ptr;
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::Duration;
use windows_sys::Win32::Foundation::{HANDLE, HWND};
use windows_sys::Win32::Security::TOKEN_QUERY;
use windows_sys::Win32::System::LibraryLoader::{
    LOAD_LIBRARY_SEARCH_SYSTEM32, SetDefaultDllDirectories,
};
use windows_sys::Win32::System::RemoteDesktop::{ProcessIdToSessionId, WTSQueryUserToken};
use windows_sys::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_READOBJECTS, GetUserObjectInformationW, OpenInputDesktop, UOI_NAME,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, EVENT_SYSTEM_DESKTOPSWITCH, EVENT_SYSTEM_FOREGROUND, GetForegroundWindow,
    GetMessageW, GetWindowThreadProcessId, MSG, TranslateMessage, WINEVENT_OUTOFCONTEXT,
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

fn owner(window: HWND) -> u32 {
    let mut pid = 0;
    // SAFETY: `pid` is a live local; a window that is gone gives 0.
    unsafe { GetWindowThreadProcessId(window, &mut pid) };
    pid
}

/// The foreground window, as a number that tells windows apart, and the integrity RID of its
/// process; `None` while no window has the foreground. The window is asked for its process
/// again once the process is open: a PID reused in between would otherwise be graded instead.
pub fn foreground() -> Option<(usize, io::Result<u32>)> {
    // SAFETY: no arguments.
    let window: HWND = unsafe { GetForegroundWindow() };
    if window.is_null() {
        return None;
    }
    Some((window as usize, window_integrity(window)))
}

fn window_integrity(window: HWND) -> io::Result<u32> {
    let pid = owner(window);
    if pid == 0 {
        return Err(io::Error::other("the window is gone"));
    }
    // SAFETY: opens for querying only; the handle is owned below.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return Err(io::Error::last_os_error());
    }
    let process = owned(process);
    let mut token: HANDLE = ptr::null_mut();
    // SAFETY: the process handle is open; `token` receives a handle we then own.
    check(unsafe { OpenProcessToken(process.as_raw_handle(), TOKEN_QUERY, &mut token) })?;
    let rid = token_integrity(&owned(token))?;
    if owner(window) != pid {
        return Err(io::Error::other("the window changed hands"));
    }
    Ok(rid)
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

/// Set by the hooks, taken by `wait_for_change`.
static CHANGED: Mutex<bool> = Mutex::new(false);
static WAKE: Condvar = Condvar::new();

extern "system" fn noticed(
    _hook: HWINEVENTHOOK,
    _event: u32,
    _window: HWND,
    _object: i32,
    _child: i32,
    _thread: u32,
    _time: u32,
) {
    // Only a wake-up: what changed is looked at by the watching thread, at its own pace, so a
    // flood of events cannot keep it from looking.
    *CHANGED.lock().unwrap_or_else(PoisonError::into_inner) = true;
    WAKE.notify_one();
}

/// Waits up to `timeout` for the foreground window or the input desktop to change; whether
/// one did.
pub fn wait_for_change(timeout: Duration) -> bool {
    let changed = CHANGED.lock().unwrap_or_else(PoisonError::into_inner);
    let (mut changed, _) = WAKE
        .wait_timeout_while(changed, timeout, |changed| !*changed)
        .unwrap_or_else(PoisonError::into_inner);
    std::mem::take(&mut *changed)
}

/// Hooks the foreground window and the input desktop changing, then handles the thread's
/// messages for as long as the program runs; `wait_for_change` hears of each event.
pub fn pump_hooks() -> io::Result<()> {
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
            let e = io::Error::last_os_error();
            for hook in hooks {
                // SAFETY: installed above by this thread, unhooked once.
                unsafe { UnhookWinEvent(hook) };
            }
            return Err(e);
        }
        hooks.push(hook);
    }
    let mut msg = MSG::default();
    // SAFETY: `msg` is a live local; messages of this thread only.
    while unsafe { GetMessageW(&mut msg, ptr::null_mut(), 0, 0) } > 0 {
        // SAFETY: `msg` was just filled by GetMessageW.
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}
