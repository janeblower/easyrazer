//! COM classes the High window refuses to create. COM looks a class up in
//! `HKCU\Software\Classes` before the machine's, even at High, so a Medium process could name
//! its own DLL for one the window creates and have it loaded there. A class object registered
//! in the process comes first and answers with nothing.

use std::ffi::c_void;
use std::io;
use windows_sys::Win32::Foundation::{CLASS_E_CLASSNOTAVAILABLE, E_NOINTERFACE, E_POINTER, S_OK};
use windows_sys::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoInitializeEx, CoRegisterClassObject,
    REGCLS_MULTIPLEUSE,
};
use windows_sys::core::{GUID, HRESULT};

/// `CLSID_TaskbarList`: winit creates it for every window, to show it in the taskbar.
pub const TASKBAR_LIST: GUID = GUID::from_u128(0x56fdf344_fd6d_11d0_958a_006097c9a090);

const IID_IUNKNOWN: GUID = GUID::from_u128(0x00000000_0000_0000_c000_000000000046);
const IID_ICLASSFACTORY: GUID = GUID::from_u128(0x00000001_0000_0000_c000_000000000046);

fn same(a: &GUID, b: &GUID) -> bool {
    (a.data1, a.data2, a.data3, a.data4) == (b.data1, b.data2, b.data3, b.data4)
}

#[repr(C)]
struct FactoryVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    create_instance: unsafe extern "system" fn(*mut c_void, *mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    lock_server: unsafe extern "system" fn(*mut c_void, i32) -> HRESULT,
}

#[repr(C)]
struct Factory {
    vtbl: &'static FactoryVtbl,
}

unsafe extern "system" fn query_interface(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
    if out.is_null() || iid.is_null() {
        return E_POINTER;
    }
    // SAFETY: COM passes a valid IID, checked for null above.
    let iid = unsafe { *iid };
    let known = same(&iid, &IID_IUNKNOWN) || same(&iid, &IID_ICLASSFACTORY);
    // SAFETY: COM passes a writable out pointer, checked for null above.
    unsafe { *out = if known { this } else { std::ptr::null_mut() } };
    if known { S_OK } else { E_NOINTERFACE }
}

/// The factory is a static: counting references would not change its life.
unsafe extern "system" fn add_ref(_: *mut c_void) -> u32 {
    1
}

unsafe extern "system" fn release(_: *mut c_void) -> u32 {
    1
}

unsafe extern "system" fn create_instance(_: *mut c_void, _: *mut c_void, _: *const GUID, out: *mut *mut c_void) -> HRESULT {
    if !out.is_null() {
        // SAFETY: COM passes a writable out pointer, checked for null.
        unsafe { *out = std::ptr::null_mut() };
    }
    CLASS_E_CLASSNOTAVAILABLE
}

unsafe extern "system" fn lock_server(_: *mut c_void, _: i32) -> HRESULT {
    S_OK
}

static VTBL: FactoryVtbl = FactoryVtbl { query_interface, add_ref, release, create_instance, lock_server };
static REFUSER: Factory = Factory { vtbl: &VTBL };

/// Makes `classes` uncreatable in this process. Call on the thread that will run the window,
/// before it is created: it joins that thread to a single-threaded apartment, as winit does.
pub fn refuse_classes(classes: &[GUID]) -> io::Result<()> {
    // SAFETY: no reserved pointer; S_FALSE (already initialized) is fine.
    let hr = unsafe { CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32) };
    if hr < 0 {
        return Err(io::Error::from_raw_os_error(hr));
    }
    for class in classes {
        let mut cookie = 0;
        let object = (&raw const REFUSER).cast_mut().cast::<c_void>();
        // SAFETY: the factory is a static with a complete IClassFactory vtable that never
        // writes to itself; the registration lasts for the process.
        let hr = unsafe { CoRegisterClassObject(class, object, CLSCTX_INPROC_SERVER, REGCLS_MULTIPLEUSE as u32, &mut cookie) };
        if hr < 0 {
            return Err(io::Error::from_raw_os_error(hr));
        }
    }
    Ok(())
}
