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

/// Makes `root` a directory only SYSTEM and administrators control. Users can create it
/// first, with their own ACL or as a link; such a directory is moved aside, not trusted.
/// Returns what was moved aside, if anything.
pub fn prepare(root: &Path) -> io::Result<Option<(PathBuf, String)>> {
    let mut moved = None;
    match sys::inspect_dir(root)? {
        Found::Missing => sys::create_dir(root, DIR_SDDL)?,
        Found::Ours => sys::reset_dacl(root, DIR_SDDL)?,
        Found::Untrusted(why) => {
            let aside = untrusted_name(root);
            std::fs::rename(root, &aside)?;
            sys::create_dir(root, DIR_SDDL)?;
            moved = Some((aside, why));
        }
    }
    std::fs::create_dir_all(logs(root))?;
    Ok(moved)
}

fn untrusted_name(root: &Path) -> PathBuf {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let name = root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("EasyRazer");
    root.with_file_name(format!("{name}.untrusted-{seconds}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn untrusted_directory_is_renamed_next_to_itself() {
        let aside = untrusted_name(Path::new(r"C:\ProgramData\EasyRazer"));
        let name = aside.file_name().unwrap().to_str().unwrap();
        assert_eq!(aside.parent(), Some(Path::new(r"C:\ProgramData")));
        assert!(name.starts_with("EasyRazer.untrusted-"), "{name}");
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
