//! `%ProgramData%\EasyRazer`: settings and logs, writable by SYSTEM and administrators only.

use crate::sys::{self, Found};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Protected, so nothing inherits from ProgramData, where users may create entries.
pub const DIR_SDDL: &str = "D:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";

pub fn root() -> io::Result<PathBuf> {
    Ok(sys::program_data()?.join("EasyRazer"))
}

pub fn logs(root: &Path) -> PathBuf {
    root.join("logs")
}

/// Installers of updates; inside `root`, so only SYSTEM and administrators write there.
pub fn updates(root: &Path) -> PathBuf {
    root.join("updates")
}

const ATTEMPTS: u32 = 10;

/// Where the data went and what was moved out of the way.
pub struct Prepared {
    /// `root`, or a fresh sibling if an untrusted `root` could not be moved aside.
    pub root: PathBuf,
    pub moved: Option<(PathBuf, String)>,
}

/// Makes `root` a directory only SYSTEM and administrators control. Users can create it
/// first, with their own ACL or as a link; such a directory is moved aside, not trusted.
/// If it cannot be moved, a fresh sibling is used, so the service still has a place for
/// its data and log.
pub fn prepare(root: &Path) -> io::Result<Prepared> {
    let mut prepared = Prepared {
        root: root.to_path_buf(),
        moved: None,
    };
    match sys::inspect_dir(root)? {
        Found::Missing => sys::create_dir(root, DIR_SDDL)?,
        Found::Ours => sys::reset_dacl(root, DIR_SDDL)?,
        Found::Untrusted(why) => match move_aside(root) {
            Some(aside) => {
                sys::create_dir(root, DIR_SDDL)?;
                prepared.moved = Some((aside, why));
            }
            None => prepared.root = fresh(root)?,
        },
    }
    std::fs::create_dir_all(logs(&prepared.root))?;
    Ok(prepared)
}

fn move_aside(root: &Path) -> Option<PathBuf> {
    (0..ATTEMPTS)
        .map(|attempt| sibling(root, "untrusted", attempt))
        .find(|aside| std::fs::rename(root, aside).is_ok())
}

fn fresh(root: &Path) -> io::Result<PathBuf> {
    let mut last = None;
    for attempt in 0..ATTEMPTS {
        let dir = sibling(root, "service", attempt);
        match sys::create_dir(&dir, DIR_SDDL) {
            Ok(()) => return Ok(dir),
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(|| io::Error::other("no fresh data directory")))
}

fn sibling(root: &Path, tag: &str, attempt: u32) -> PathBuf {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let name = root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("EasyRazer");
    let suffix = match attempt {
        0 => String::new(),
        n => format!("-{n}"),
    };
    root.with_file_name(format!("{name}.{tag}-{seconds}{suffix}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn untrusted_directory_is_renamed_next_to_itself() {
        let root = Path::new(r"C:\ProgramData\EasyRazer");
        let aside = sibling(root, "untrusted", 0);
        let name = aside.file_name().unwrap().to_str().unwrap();
        assert_eq!(aside.parent(), Some(Path::new(r"C:\ProgramData")));
        assert!(name.starts_with("EasyRazer.untrusted-"), "{name}");
        assert_ne!(sibling(root, "untrusted", 1), aside);
    }

    #[test]
    fn user_created_directory_is_not_ours() {
        let dir = std::env::temp_dir().join(format!("easyrazer-data-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let found = sys::inspect_dir(&dir).unwrap();
        std::fs::remove_dir(&dir).unwrap();
        assert!(matches!(found, Found::Untrusted(_)), "{found:?}");
        let missing = sys::inspect_dir(&dir.join("missing")).unwrap();
        assert_eq!(missing, Found::Missing);
    }
}
