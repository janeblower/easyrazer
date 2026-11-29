//! The message loop of the main thread, which owns the tray icon and its menu.

use windows_sys::Win32::Foundation::{LPARAM, WPARAM};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, MSG, PostThreadMessageW, TranslateMessage, WM_APP,
};

/// Wakes the loop of `thread` to run its `on_wake`.
pub fn wake(thread: u32) {
    // SAFETY: takes values only; a thread that is gone only fails the call.
    unsafe { PostThreadMessageW(thread, WM_APP, WPARAM::default(), LPARAM::default()) };
}

/// Dispatches this thread's messages until `WM_QUIT`; `on_wake` runs for each [`wake`].
pub fn run(mut on_wake: impl FnMut()) {
    let mut msg = MSG::default();
    // SAFETY: `msg` is writable; a null window takes the messages of the whole thread.
    while unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) } > 0 {
        if msg.hwnd.is_null() && msg.message == WM_APP {
            on_wake();
            continue;
        }
        // SAFETY: `msg` was filled by GetMessageW just above.
        unsafe { TranslateMessage(&msg) };
        // SAFETY: as above.
        unsafe { DispatchMessageW(&msg) };
    }
}
