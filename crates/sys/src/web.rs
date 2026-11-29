//! Downloads over HTTPS and their checksums.

use super::wide;
use std::ffi::c_void;
use std::io;
use std::ptr::{null, null_mut};
use windows_sys::Win32::Networking::WinHttp::*;
use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_SHA256_ALG_HANDLE, BCryptCreateHash, BCryptDestroyHash, BCryptFinishHash, BCryptHash, BCryptHashData,
};

const TIMEOUT_MS: i32 = 60_000;
const STATUS_OK: u32 = 200;

struct Internet(*mut c_void);

impl Internet {
    fn new(handle: *mut c_void) -> io::Result<Self> {
        if handle.is_null() { Err(io::Error::last_os_error()) } else { Ok(Self(handle)) }
    }
}

impl Drop for Internet {
    fn drop(&mut self) {
        // SAFETY: the handle came from WinHTTP and is closed only here.
        unsafe { WinHttpCloseHandle(self.0) };
    }
}

fn check(ok: windows_sys::core::BOOL) -> io::Result<()> {
    if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

const MAX_REDIRECTS: usize = 5;

/// Hosts a download may be redirected to: GitHub and the CDN that serves its release assets.
fn trusted_host(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    host == "github.com"
        || host == "api.github.com"
        || host == "githubusercontent.com"
        || host.ends_with(".githubusercontent.com")
}

/// Where a `Location` header sends the request: its host and path, or `current` with the
/// path of a relative one. Only HTTPS and only trusted hosts.
fn redirect_target(location: &str, current: &str) -> io::Result<(String, String)> {
    let refuse = || io::Error::other(format!("redirect to {location} refused"));
    let (host, path) = match location.strip_prefix("https://") {
        Some(rest) => {
            let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
            let (host, path) = rest.split_at(end);
            let path = if path.starts_with('/') { path.to_string() } else { format!("/{path}") };
            (host.to_string(), path)
        }
        None if location.starts_with('/') && !location.starts_with("//") => (current.to_string(), location.to_string()),
        None => return Err(refuse()),
    };
    if host.contains(['@', ':']) || !trusted_host(&host) {
        return Err(refuse());
    }
    Ok((host, path))
}

/// Fetches `https://{host}{path}`, following redirects to GitHub's own hosts only, and fails
/// past `limit` bytes.
pub fn download(host: &str, path: &str, limit: usize) -> io::Result<Vec<u8>> {
    download_with(host, path, limit, |_, _| {})
}

/// Like `download`; `progress` gets the bytes read so far and the size the server announced.
pub fn download_with(
    host: &str,
    path: &str,
    limit: usize,
    mut progress: impl FnMut(u64, Option<u64>),
) -> io::Result<Vec<u8>> {
    let (mut host, mut path) = (host.to_string(), path.to_string());
    let mut hops = 0;
    let request = loop {
        let request = send(&host, &path)?;
        let status = status(&request)?;
        if status == STATUS_OK {
            break request;
        }
        if !REDIRECTS.contains(&status) || hops == MAX_REDIRECTS {
            return Err(io::Error::other(format!("HTTP {status}")));
        }
        hops += 1;
        let location = location(&request).ok_or_else(|| io::Error::other("redirect without a location"))?;
        (host, path) = redirect_target(&location, &host)?;
    };
    let announced = content_length(&request);
    if announced.is_some_and(|n| n > limit as u64) {
        return Err(io::Error::other("download is larger than expected"));
    }
    let mut body = Vec::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let mut read = 0u32;
        // SAFETY: `request` is open and `buffer` is writable for its full length.
        check(unsafe { WinHttpReadData(request.request.0, buffer.as_mut_ptr().cast(), buffer.len() as u32, &mut read) })?;
        if read == 0 { return Ok(body); }
        body.extend_from_slice(&buffer[..read as usize]);
        if body.len() > limit {
            return Err(io::Error::other("download is larger than expected"));
        }
        progress(body.len() as u64, announced);
    }
}

const REDIRECTS: [u32; 5] = [301, 302, 303, 307, 308];

fn status(request: &Request) -> io::Result<u32> {
    let mut status = 0u32;
    let mut size = size_of::<u32>() as u32;
    // SAFETY: `request` is open; `status` and `size` are writable for the call.
    check(unsafe {
        WinHttpQueryHeaders(
            request.request.0, WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER, null(),
            (&raw mut status).cast(), &mut size, null_mut(),
        )
    })?;
    Ok(status)
}

/// The `Location` of a redirect response.
fn location(request: &Request) -> Option<String> {
    let mut text = vec![0u16; 8192];
    let mut size = (text.len() * 2) as u32;
    // SAFETY: `request` is open; `text` is writable for `size` bytes.
    let ok = unsafe {
        WinHttpQueryHeaders(request.request.0, WINHTTP_QUERY_LOCATION, null(), text.as_mut_ptr().cast(), &mut size, null_mut())
    };
    if ok == 0 {
        return None;
    }
    String::from_utf16(&text[..size as usize / 2]).ok()
}

/// The size in the response's `Content-Length`, if it has one.
fn content_length(request: &Request) -> Option<u64> {
    let mut text = [0u16; 32];
    let mut size = size_of_val(&text) as u32;
    // SAFETY: `request` is open; `text` is writable for `size` bytes.
    let ok = unsafe {
        WinHttpQueryHeaders(request.request.0, WINHTTP_QUERY_CONTENT_LENGTH, null(), text.as_mut_ptr().cast(), &mut size, null_mut())
    };
    if ok == 0 {
        return None;
    }
    String::from_utf16(&text[..size as usize / 2]).ok()?.trim().parse().ok()
}

/// Fields drop in order: the request before its connection and session.
struct Request {
    request: Internet,
    _connection: Internet,
    _session: Internet,
}

/// A GET request whose response headers have arrived.
fn send(host: &str, path: &str) -> io::Result<Request> {
    let agent = wide("EasyRazer");
    let (host, path, verb) = (wide(host), wide(path), wide("GET"));
    // SAFETY: `agent` is NUL-terminated; the other strings may be null.
    let session = Internet::new(unsafe { WinHttpOpen(agent.as_ptr(), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, null(), null(), 0) })?;
    // SAFETY: `session` is open.
    check(unsafe { WinHttpSetTimeouts(session.0, TIMEOUT_MS, TIMEOUT_MS, TIMEOUT_MS, TIMEOUT_MS) })?;
    // SAFETY: `session` is open and `host` is NUL-terminated.
    let connection = Internet::new(unsafe { WinHttpConnect(session.0, host.as_ptr(), INTERNET_DEFAULT_HTTPS_PORT, 0) })?;
    // SAFETY: `connection` is open; `verb` and `path` are NUL-terminated, the rest may be null.
    let request = Internet::new(unsafe {
        WinHttpOpenRequest(connection.0, verb.as_ptr(), path.as_ptr(), null(), null(), null(), WINHTTP_FLAG_SECURE)
    })?;
    // Redirects are followed by `download_with`, which checks where they lead.
    set_option(&request, WINHTTP_OPTION_REDIRECT_POLICY, WINHTTP_OPTION_REDIRECT_POLICY_NEVER)?;
    set_option(&request, WINHTTP_OPTION_ENABLE_FEATURE, WINHTTP_ENABLE_SSL_REVOCATION)?;
    // SAFETY: `request` is open and sends no headers or body.
    check(unsafe { WinHttpSendRequest(request.0, null(), 0, null(), 0, 0, 0) })?;
    // SAFETY: `request` was just sent.
    check(unsafe { WinHttpReceiveResponse(request.0, null_mut()) })?;
    Ok(Request { request, _connection: connection, _session: session })
}

fn set_option(request: &Internet, option: u32, value: u32) -> io::Result<()> {
    // SAFETY: `request` is open; `value` is readable for its size.
    check(unsafe { WinHttpSetOption(request.0, option, (&raw const value).cast(), size_of::<u32>() as u32) })
}

/// SHA-256 of everything `reader` gives, without holding it in memory.
pub fn sha256_reader(mut reader: impl io::Read) -> io::Result<[u8; 32]> {
    let mut hash = null_mut();
    // SAFETY: `hash` is writable; with the pseudo algorithm handle BCrypt allocates the object itself.
    let status = unsafe { BCryptCreateHash(BCRYPT_SHA256_ALG_HANDLE, &mut hash, null_mut(), 0, null(), 0, 0) };
    if status != 0 {
        return Err(io::Error::other(format!("SHA-256 failed: NTSTATUS {status:#010x}")));
    }
    let result = hash_into(hash, &mut reader);
    // SAFETY: `hash` came from `BCryptCreateHash` and is destroyed only here.
    unsafe { BCryptDestroyHash(hash) };
    result
}

fn hash_into(hash: *mut c_void, reader: &mut impl io::Read) -> io::Result<[u8; 32]> {
    let fail = |status: i32| io::Error::other(format!("SHA-256 failed: NTSTATUS {status:#010x}"));
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        // SAFETY: `hash` is open and `buffer` holds `read` bytes.
        let status = unsafe { BCryptHashData(hash, buffer.as_ptr(), read as u32, 0) };
        if status != 0 {
            return Err(fail(status));
        }
    }
    let mut digest = [0u8; 32];
    // SAFETY: `hash` is open and `digest` is writable for 32 bytes.
    let status = unsafe { BCryptFinishHash(hash, digest.as_mut_ptr(), 32, 0) };
    if status != 0 {
        return Err(fail(status));
    }
    Ok(digest)
}

pub fn sha256(data: &[u8]) -> io::Result<[u8; 32]> {
    let size = u32::try_from(data.len()).map_err(|_| io::Error::other("too much data to hash"))?;
    let mut digest = [0u8; 32];
    // SAFETY: `data` and `digest` are live for the call with the lengths passed.
    let status = unsafe { BCryptHash(BCRYPT_SHA256_ALG_HANDLE, null(), 0, data.as_ptr(), size, digest.as_mut_ptr(), 32) };
    if status != 0 {
        return Err(io::Error::other(format!("SHA-256 failed: NTSTATUS {status:#010x}")));
    }
    Ok(digest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_the_standard_vector() {
        let hex: String = sha256(b"abc").unwrap().iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }

    #[test]
    fn a_stream_hashes_like_the_whole() {
        let data = vec![7u8; 200_000];
        assert_eq!(sha256_reader(&data[..]).unwrap(), sha256(&data).unwrap());
        assert_eq!(sha256_reader(&b""[..]).unwrap(), sha256(b"").unwrap());
    }

    #[test]
    fn redirects_stay_on_github() {
        let ok = |l, h| redirect_target(l, h).unwrap();
        assert_eq!(ok("https://release-assets.githubusercontent.com/a/b?x=1", "github.com"), ("release-assets.githubusercontent.com".into(), "/a/b?x=1".into()));
        assert_eq!(ok("/other", "github.com"), ("github.com".into(), "/other".into()));
        for bad in [
            "http://github.com/a", "https://evil.example/a", "https://github.com.evil.example/a",
            "https://evilgithubusercontent.com/a", "//evil.example/a", "https://github.com@evil.example/a", "ftp://github.com/a",
        ] {
            assert!(redirect_target(bad, "github.com").is_err(), "{bad}");
        }
    }
}
