//! Files the service keeps as SYSTEM: never followed through a link someone planted.

use super::handle::owned;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{AsRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr::null_mut;
use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, HLOCAL, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::System::SystemInformation::GetSystemWindowsDirectoryW;
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CREATE_NEW, CreateFileW, DELETE, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_RENAME_INFO, FILE_RENAME_INFO_0, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, FileRenameInfo, GetFileInformationByHandle, OPEN_EXISTING,
    SetFileInformationByHandle,
};

fn wide_path(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain([0]).collect()
}

fn refused(path: &Path, why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("{} {why}", path.display()))
}

/// Opens `path` itself, not what a link there points to.
fn open_entry(path: &Path, access: u32, flags: u32) -> io::Result<OwnedHandle> {
    let name = wide_path(path);
    // SAFETY: the name is NUL-terminated and outlives the call; no security attributes.
    owned(unsafe {
        CreateFileW(
            name.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            null_mut(),
            OPEN_EXISTING,
            flags | FILE_FLAG_OPEN_REPARSE_POINT,
            null_mut(),
        )
    })
}

fn info(handle: &OwnedHandle) -> io::Result<BY_HANDLE_FILE_INFORMATION> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the handle is open and `info` is writable for the call.
    if unsafe { GetFileInformationByHandle(handle.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info)
}

/// The Windows directory as the system knows it, whatever the environment says.
pub fn windows_dir() -> io::Result<std::path::PathBuf> {
    let mut buffer = [0u16; 260];
    // SAFETY: the buffer is writable for the length passed.
    let len = unsafe { GetSystemWindowsDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
    if len == 0 || len >= buffer.len() {
        return Err(io::Error::last_os_error());
    }
    Ok(std::path::PathBuf::from(std::ffi::OsString::from_wide(&buffer[..len])))
}

/// `dir` is a directory of its own, not a junction or a link to another one.
pub fn check_plain_dir(dir: &Path) -> io::Result<()> {
    let handle = open_entry(dir, FILE_READ_ATTRIBUTES, FILE_FLAG_BACKUP_SEMANTICS)?;
    let info = info(&handle)?;
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(refused(dir, "is a link"));
    }
    if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
        return Err(refused(dir, "is not a directory"));
    }
    Ok(())
}

/// Reads `path` if it is one plain file: a link, or a file with another name elsewhere that
/// someone else may control, is refused with `InvalidData`. Larger than `limit` is too.
pub fn read_plain(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let handle = open_entry(path, GENERIC_READ, 0)?;
    let info = info(&handle)?;
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(refused(path, "is a link"));
    }
    if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
        return Err(refused(path, "is a directory"));
    }
    if info.nNumberOfLinks != 1 {
        return Err(refused(path, "has other hard links"));
    }
    let mut bytes = Vec::new();
    File::from(handle).take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(refused(path, "is too large"));
    }
    Ok(bytes)
}

/// A security descriptor from SDDL, freed on drop.
struct Descriptor(*mut core::ffi::c_void);

impl Descriptor {
    fn parse(sddl: &str) -> io::Result<Self> {
        let sddl = super::wide(sddl);
        let mut descriptor = null_mut();
        // SAFETY: the input is NUL-terminated; the output pointer is writable.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(descriptor))
    }
}

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: the descriptor came from LocalAlloc in the conversion and is freed once.
        unsafe { LocalFree(self.0 as HLOCAL) };
    }
}

/// Creates `path`, which must not exist yet in any form, with the DACL of `sddl` or, without
/// one, the directory's inherited one.
fn create_new(path: &Path, sddl: Option<&str>) -> io::Result<OwnedHandle> {
    let descriptor = sddl.map(Descriptor::parse).transpose()?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.as_ref().map_or(null_mut(), |d| d.0),
        bInheritHandle: 0,
    };
    let name = wide_path(path);
    // SAFETY: the name and the descriptor live through the call.
    owned(unsafe {
        CreateFileW(
            name.as_ptr(),
            GENERIC_WRITE | DELETE,
            0,
            &attributes,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            null_mut(),
        )
    })
}

/// Renames the open file to `to`, replacing whatever entry is there: a link there is
/// replaced, not followed.
fn rename_over(handle: &OwnedHandle, to: &Path) -> io::Result<()> {
    let name: Vec<u16> = to.as_os_str().encode_wide().collect();
    let header = std::mem::offset_of!(FILE_RENAME_INFO, FileName);
    let size = header + (name.len() + 1) * 2;
    // u64 keeps the buffer aligned for the structure's handle field.
    let mut buffer = vec![0u64; size.div_ceil(8)];
    let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFO>();
    let head = FILE_RENAME_INFO {
        Anonymous: FILE_RENAME_INFO_0 { ReplaceIfExists: true },
        RootDirectory: null_mut(),
        FileNameLength: (name.len() * 2) as u32,
        FileName: [0],
    };
    // SAFETY: the buffer is aligned for the structure and larger than it.
    unsafe { info.write(head) };
    let tail = buffer.as_mut_ptr().cast::<u8>().wrapping_add(header).cast::<u16>();
    // SAFETY: the name fits between the header and the end of the buffer, which leaves room
    // for its zeroed NUL.
    unsafe { std::ptr::copy_nonoverlapping(name.as_ptr(), tail, name.len()) };
    // SAFETY: the handle is open with DELETE access; the buffer holds `size` valid bytes.
    if unsafe { SetFileInformationByHandle(handle.as_raw_handle(), FileRenameInfo, info.cast(), size as u32) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Replaces `path` with `bytes` at once: a fresh file of a name nobody can guess, created
/// next to it with the DACL of `sddl`, is written and then renamed over it. The directory
/// must be a plain one.
pub fn replace(path: &Path, bytes: &[u8], sddl: Option<&str>) -> io::Result<()> {
    let dir = path.parent().ok_or_else(|| refused(path, "has no directory"))?;
    check_plain_dir(dir)?;
    let mut token = [0u8; 8];
    getrandom::fill(&mut token).map_err(|e| io::Error::other(e.to_string()))?;
    let token: String = token.iter().map(|b| format!("{b:02x}")).collect();
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let temp = dir.join(format!("{name}.{token}.tmp"));
    let handle = create_new(&temp, sddl)?;
    let mut file = File::from(handle);
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    let handle = OwnedHandle::from(file);
    let result = written.and_then(|()| rename_over(&handle, path));
    drop(handle);
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct Dir(PathBuf);

    impl Dir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("easyrazer-file-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn junction(link: &Path, target: &Path) -> bool {
        std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .is_ok_and(|o| o.status.success())
    }

    #[test]
    fn the_windows_directory_comes_from_the_system() {
        let dir = windows_dir().unwrap();
        assert!(dir.join("System32").is_dir(), "{}", dir.display());
    }

    #[test]
    fn a_plain_file_is_read_and_replaced_without_leftovers() {
        let dir = Dir::new("plain");
        let path = dir.0.join("settings.json");
        replace(&path, b"one", None).unwrap();
        replace(&path, b"two", None).unwrap();
        assert_eq!(read_plain(&path, 16).unwrap(), b"two");
        let names: Vec<_> = std::fs::read_dir(&dir.0).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, ["settings.json"]);
    }

    #[test]
    fn a_hard_link_is_refused_and_replacing_it_leaves_the_other_name_alone() {
        let dir = Dir::new("hardlink");
        let elsewhere = dir.0.join("elsewhere.txt");
        std::fs::write(&elsewhere, b"secret").unwrap();
        let path = dir.0.join("settings.json");
        std::fs::hard_link(&elsewhere, &path).unwrap();
        assert_eq!(read_plain(&path, 64).unwrap_err().kind(), io::ErrorKind::InvalidData);
        replace(&path, b"new", None).unwrap();
        assert_eq!(std::fs::read(&elsewhere).unwrap(), b"secret");
        assert_eq!(read_plain(&path, 64).unwrap(), b"new");
    }

    #[test]
    fn a_symbolic_link_is_refused_and_replaced_not_followed() {
        let dir = Dir::new("symlink");
        let elsewhere = dir.0.join("elsewhere.txt");
        std::fs::write(&elsewhere, b"secret").unwrap();
        let path = dir.0.join("settings.json");
        // Creating one needs developer mode or administrator rights.
        if std::os::windows::fs::symlink_file(&elsewhere, &path).is_err() {
            return;
        }
        assert_eq!(read_plain(&path, 64).unwrap_err().kind(), io::ErrorKind::InvalidData);
        replace(&path, b"new", None).unwrap();
        assert_eq!(std::fs::read(&elsewhere).unwrap(), b"secret");
        assert_eq!(read_plain(&path, 64).unwrap(), b"new");
    }

    #[test]
    fn a_junction_directory_is_neither_read_through_nor_written_into() {
        let dir = Dir::new("junction");
        let target = dir.0.join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("settings.json"), b"theirs").unwrap();
        let link = dir.0.join("EasyRazer");
        assert!(junction(&link, &target), "mklink /J needs no privilege");
        assert_eq!(check_plain_dir(&link).unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert!(replace(&link.join("settings.json"), b"ours", None).is_err());
        assert_eq!(std::fs::read(target.join("settings.json")).unwrap(), b"theirs");
        check_plain_dir(&target).unwrap();
    }

    #[test]
    fn a_directory_or_an_oversized_file_is_refused() {
        let dir = Dir::new("shape");
        assert!(read_plain(&dir.0, 64).is_err(), "a directory does not open as a file");
        let path = dir.0.join("big");
        std::fs::write(&path, [0u8; 17]).unwrap();
        assert_eq!(read_plain(&path, 16).unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(read_plain(&dir.0.join("missing"), 16).unwrap_err().kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn a_new_file_gets_the_dacl_it_is_given() {
        let dir = Dir::new("dacl");
        let path = dir.0.join("settings.json");
        // The owner keeps reading through READ_CONTROL; the DACL lets only it and SYSTEM in.
        replace(&path, b"x", Some("D:P(A;;FA;;;SY)(A;;FA;;;OW)")).unwrap();
        let out = std::process::Command::new("icacls").arg(&path).output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        assert!(!text.contains("(I)"), "nothing inherited: {text}");
    }
}
