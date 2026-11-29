//! Bringing the settings of EasyRazer before the service over to it: the window reads the
//! user's old file, since the service never opens files in a user's profile.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use easyrazer_api::{Api, Request};

use crate::app::App;
use crate::dialogs::Dialog;

/// What the pipe takes in one request, less room for the frame around the text.
const MAX_REQUEST: usize = (1 << 20) - 4096;

/// Offered once per window: after a failure or a "no" the window does not ask again.
static ASKED: AtomicBool = AtomicBool::new(false);

/// Where EasyRazer before the service kept its settings.
pub fn file() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join("EasyRazer").join("settings.json"))
}

/// Offers the old settings if this user has them and the service still takes them. A user
/// without them leaves the question open for another user who has.
pub fn check(app: &mut App) {
    if !app.jobs.service().remote() || ASKED.load(Ordering::Relaxed) || !file().is_some_and(|f| f.is_file()) {
        return;
    }
    let Some(path) = file() else { return };
    let ask = move |b: &crate::service::Service| {
        if !b.legacy_pending()? {
            return Ok(None);
        }
        let text = read(&path)?;
        let summary = b.legacy_summary(text.clone())?;
        Ok::<_, String>(Some((text, summary)))
    };
    app.jobs.run(ask, |app, r| match r {
        Ok(Some((text, summary))) if !ASKED.swap(true, Ordering::Relaxed) => {
            app.dialogs.push(Dialog::Legacy { text, summary, macros: false });
        }
        Ok(_) => {}
        Err(e) => {
            ASKED.store(true, Ordering::Relaxed);
            app.show_error(e);
        }
    });
}

/// This user does not want theirs brought over.
pub fn skip(app: &mut App) {
    app.jobs.run(|b| b.skip_legacy(), |app, r| {
        if let Err(e) = r {
            app.show_error(e);
        }
    });
}

/// The text, if the request carrying it fits the pipe once JSON has escaped it.
fn read(path: &Path) -> Result<String, String> {
    let too_large = || format!("{} is too large to bring over", path.display());
    if std::fs::metadata(path).map_err(|e| e.to_string())?.len() > MAX_REQUEST as u64 {
        return Err(too_large());
    }
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let request = serde_json::to_vec(&Request::migrate_legacy { text: text.clone(), macros: true }).map_err(|e| e.to_string())?;
    if request.len() > MAX_REQUEST {
        return Err(too_large());
    }
    Ok(text)
}

/// A name next to `path` nothing has taken yet, so an earlier copy is never replaced.
fn migrated_name(path: &Path) -> PathBuf {
    (0..)
        .map(|n| path.with_file_name(if n == 0 { "settings.json.migrated".to_string() } else { format!("settings.json.migrated-{n}") }))
        .find(|p| std::fs::symlink_metadata(p).is_err())
        .unwrap_or_else(|| path.with_file_name("settings.json.migrated"))
}

/// Sends the old settings, as the user saw them summed up, to the service and, once it took
/// them, renames the file so it is not offered again; the window then starts over with the
/// settings now in the service.
pub fn migrate(app: &mut App, text: String, macros: bool) {
    let Some(path) = file() else { return };
    app.jobs.run(
        move |b| {
            let migrated = b.migrate_legacy(text, macros)?;
            let renamed = std::fs::rename(&path, migrated_name(&path)).map_err(|e| format!("{}: {e}", path.display()));
            Ok::<_, String>((migrated, renamed))
        },
        |app, r| match r {
            Ok((m, renamed)) => {
                app.restart();
                let (keyboards, profiles) = (m.keyboards.to_string(), m.profiles.to_string());
                app.message = app.tf("dialogs.legacy.done", &[("keyboards", &keyboards), ("profiles", &profiles)]);
                if let Err(e) = renamed {
                    app.show_error(e);
                }
            }
            Err(e) => app.show_error(e),
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_whose_request_would_not_fit_the_pipe_is_refused() {
        let dir = std::env::temp_dir().join(format!("easyrazer-legacy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");
        // Each quote doubles once escaped: small on disk, too large as a request.
        std::fs::write(&path, "\"".repeat(MAX_REQUEST / 2 + 1)).unwrap();
        assert!(read(&path).unwrap_err().contains("too large"));
        std::fs::write(&path, "{}").unwrap();
        assert_eq!(read(&path).unwrap(), "{}");
        std::fs::write(dir.join("settings.json.migrated"), "").unwrap();
        assert_eq!(migrated_name(&path), dir.join("settings.json.migrated-1"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
