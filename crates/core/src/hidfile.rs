//! HID collections opened by path with a chosen share mode, which hidapi does not offer on
//! Windows: an exclusive handle keeps every other process out, even one asking for no access.

#![allow(unsafe_code)]

use std::ffi::CStr;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr;
use std::sync::Mutex;

use windows_sys::Win32::Devices::HumanInterfaceDevice::{
    HIDP_CAPS, HIDP_STATUS_SUCCESS, HidD_FlushQueue, HidD_FreePreparsedData, HidD_GetFeature, HidD_GetPreparsedData, HidD_SetFeature, HidP_GetCaps,
};
use windows_sys::Win32::Foundation::{ERROR_IO_PENDING, ERROR_SHARING_VIOLATION, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::Storage::FileSystem::{CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, ReadFile};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Threading::{CreateEventW, ResetEvent, WaitForSingleObject};

/// How a collection was opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Share {
    /// Nobody else could open it, nor can now.
    Exclusive,
    /// Someone else held it, so others may read or write it alongside.
    Shared,
}

/// One open HID collection.
pub struct HidFile {
    reader: Option<Mutex<Reader>>,
    share: Share,
    feature_len: usize,
    handle: OwnedHandle,
}

/// An overlapped read kept across timeouts, as hidapi does, so a report arriving just as the
/// wait gives up is not lost.
struct Reader {
    overlapped: Box<OVERLAPPED>,
    buf: Box<[u8]>,
    event: OwnedHandle,
    pending: bool,
}

// SAFETY: the handles are kernel objects usable from any thread; the OVERLAPPED and its buffer
// are boxed, touched only under the reader's mutex, and outlive any read they back (see Drop).
unsafe impl Send for HidFile {}
// SAFETY: as above; every method takes `&self` and the mutable read state is behind a mutex.
unsafe impl Sync for HidFile {}

impl HidFile {
    /// Opens the collection exclusively, or shared when someone else holds it already; `reads`
    /// prepares it for input reports.
    pub fn open(path: &CStr, reads: bool) -> io::Result<Self> {
        match Self::open_as(path, Share::Exclusive, reads) {
            Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32) => Self::open_as(path, Share::Shared, reads),
            r => r,
        }
    }

    pub fn open_as(path: &CStr, share: Share, reads: bool) -> io::Result<Self> {
        let path: Vec<u16> = path.to_str().map_err(io::Error::other)?.encode_utf16().chain([0]).collect();
        let mode = if share == Share::Exclusive { 0 } else { FILE_SHARE_READ | FILE_SHARE_WRITE };
        let flags = if reads { FILE_FLAG_OVERLAPPED } else { 0 };
        // SAFETY: `path` is NUL-terminated and alive for the call; no security attributes or template.
        let raw = unsafe { CreateFileW(path.as_ptr(), GENERIC_READ | GENERIC_WRITE, mode, ptr::null(), OPEN_EXISTING, flags, ptr::null_mut()) };
        let handle = owned(raw)?;
        let caps = caps(&handle)?;
        let reader = if reads { Some(Mutex::new(Reader::new(usize::from(caps.InputReportByteLength))?)) } else { None };
        Ok(Self { reader, share, feature_len: usize::from(caps.FeatureReportByteLength), handle })
    }

    pub fn share(&self) -> Share {
        self.share
    }

    pub fn raw(&self) -> HANDLE {
        self.handle.as_raw_handle()
    }

    /// Bytes in the collection's longest feature report, its number included.
    pub fn feature_len(&self) -> usize {
        self.feature_len
    }

    /// Drops the input reports Windows queued while nobody read them.
    pub fn flush(&self) -> io::Result<()> {
        // SAFETY: the handle is open for the call.
        if unsafe { HidD_FlushQueue(self.raw()) } { Ok(()) } else { Err(io::Error::last_os_error()) }
    }

    /// Waits up to `ms` (negative: forever) for an input report; 0 bytes on timeout. A report
    /// numbered 0 comes without its number, as from hidapi.
    pub fn read_timeout(&self, out: &mut [u8], ms: i32) -> io::Result<usize> {
        let reader = self.reader.as_ref().ok_or_else(|| io::Error::other("not opened for reading"))?;
        let mut r = reader.lock().unwrap_or_else(|e| e.into_inner());
        let r = &mut *r;
        if !r.pending {
            // SAFETY: the event is ours and open.
            unsafe { ResetEvent(r.event.as_raw_handle()) };
            *r.overlapped = OVERLAPPED { hEvent: r.event.as_raw_handle(), ..Default::default() };
            // SAFETY: the buffer and OVERLAPPED are boxed and stay put until the read completes
            // or is cancelled in Drop; the handle was opened overlapped.
            let ok = unsafe { ReadFile(self.raw(), r.buf.as_mut_ptr(), r.buf.len() as u32, ptr::null_mut(), &mut *r.overlapped) } != 0;
            if !ok && io::Error::last_os_error().raw_os_error() != Some(ERROR_IO_PENDING as i32) {
                return Err(io::Error::last_os_error());
            }
            r.pending = true;
        }
        if ms >= 0 {
            // SAFETY: the event is ours and open.
            match unsafe { WaitForSingleObject(r.event.as_raw_handle(), ms as u32) } {
                WAIT_OBJECT_0 => {}
                WAIT_TIMEOUT => return Ok(0),
                _ => return Err(io::Error::last_os_error()),
            }
        }
        let mut n = 0;
        // SAFETY: the OVERLAPPED belongs to the read just waited for; `n` is writable.
        let ok = unsafe { GetOverlappedResult(self.raw(), &*r.overlapped, &mut n, 1) } != 0;
        r.pending = false;
        if !ok {
            return Err(io::Error::last_os_error());
        }
        let got = &r.buf[..n as usize];
        let got = if got.first() == Some(&0) { &got[1..] } else { got };
        let n = got.len().min(out.len());
        out[..n].copy_from_slice(&got[..n]);
        Ok(n)
    }
}

impl Drop for HidFile {
    fn drop(&mut self) {
        let Some(reader) = &self.reader else { return };
        let r = reader.lock().unwrap_or_else(|e| e.into_inner());
        if r.pending {
            let mut n = 0;
            // SAFETY: cancels our own read and waits for it to finish, so the kernel no longer
            // writes into the buffer when it is freed.
            unsafe { CancelIoEx(self.raw(), &*r.overlapped) };
            // SAFETY: as above; the OVERLAPPED is still alive.
            unsafe { GetOverlappedResult(self.raw(), &*r.overlapped, &mut n, 1) };
        }
    }
}

impl Reader {
    fn new(len: usize) -> io::Result<Self> {
        // SAFETY: an unnamed manual-reset event with default security.
        let event = owned(unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) })?;
        Ok(Self { overlapped: Box::default(), buf: vec![0; len.max(1)].into_boxed_slice(), event, pending: false })
    }
}

/// `report` padded with zeros to `len`, which Windows may require of a feature report.
fn padded(report: &[u8], len: usize) -> Vec<u8> {
    let mut out = report.to_vec();
    if out.len() < len {
        out.resize(len, 0);
    }
    out
}

/// Sends a feature report; the first byte is its number. Padded to the collection's feature
/// report length, as hidapi does.
pub fn send_feature(handle: HANDLE, feature_len: usize, report: &[u8]) -> io::Result<()> {
    let buf = padded(report, feature_len);
    // SAFETY: the buffer is readable for its length; the caller keeps `handle` open.
    if unsafe { HidD_SetFeature(handle, buf.as_ptr().cast(), buf.len() as u32) } {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Reads the feature report numbered by `report[0]` into `report`, through a buffer of the
/// collection's feature report length.
pub fn get_feature(handle: HANDLE, feature_len: usize, report: &mut [u8]) -> io::Result<()> {
    let mut buf = padded(&report[..report.len().min(1)], feature_len.max(report.len()));
    // SAFETY: the buffer is writable for its length; the caller keeps `handle` open.
    if !unsafe { HidD_GetFeature(handle, buf.as_mut_ptr().cast(), buf.len() as u32) } {
        return Err(io::Error::last_os_error());
    }
    let n = report.len();
    report.copy_from_slice(&buf[..n]);
    Ok(())
}

fn caps(handle: &OwnedHandle) -> io::Result<HIDP_CAPS> {
    let mut data = 0;
    // SAFETY: the handle is open; `data` is writable.
    if !unsafe { HidD_GetPreparsedData(handle.as_raw_handle(), &mut data) } {
        return Err(io::Error::last_os_error());
    }
    let mut caps = HIDP_CAPS::default();
    // SAFETY: `data` is the preparsed data just returned; `caps` is writable.
    let status = unsafe { HidP_GetCaps(data, &mut caps) };
    // SAFETY: frees the preparsed data returned above, once.
    unsafe { HidD_FreePreparsedData(data) };
    if status != HIDP_STATUS_SUCCESS {
        return Err(io::Error::other(format!("HidP_GetCaps: {status:#x}")));
    }
    Ok(caps)
}

fn owned(handle: HANDLE) -> io::Result<OwnedHandle> {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        Err(io::Error::last_os_error())
    } else {
        // SAFETY: the call returned a fresh handle that nothing else owns.
        Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
    }
}

#[cfg(test)]
mod tests {
    use super::padded;

    #[test]
    fn short_feature_reports_are_padded_and_long_ones_kept() {
        assert_eq!(padded(&[0, 1], 4), [0, 1, 0, 0]);
        assert_eq!(padded(&[0, 1, 2], 2), [0, 1, 2]);
    }
}
