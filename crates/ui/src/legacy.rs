//! Bringing the settings of EasyRazer before the service over to it: the window reads the
//! user's old file, since the service never opens files in a user's profile.

use std::path::{Path, PathBuf};

use easyrazer_api::Api;

use crate::app::App;
use crate::dialogs::Dialog;

/// The pipe takes up to 1 MiB in one request, the JSON quoting of the text included.
const MAX_TEXT: u64 = 768 * 1024;

/// Where EasyRazer before the service kept its settings.
pub fn file() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join("EasyRazer").join("settings.json"))
}

/// Asks the service whether anyone answered yet; offers the old settings if this user has
/// them, and otherwise answers for everyone that there are none.
pub fn check(app: &mut App) {
    if !app.jobs.service().remote() || app.dialogs.iter().any(|d| matches!(d, Dialog::Legacy)) {
        return;
    }
    app.jobs.run(|b| b.legacy_pending(), |app, r| {
        if r != Ok(true) || app.dialogs.iter().any(|d| matches!(d, Dialog::Legacy)) {
            return;
        }
        if file().is_some_and(|f| f.is_file()) {
            app.dialogs.push(Dialog::Legacy);
        } else {
            skip(app);
        }
    });
}

pub fn skip(app: &mut App) {
    app.jobs.run(|b| b.skip_legacy(), |app, r| {
        if let Err(e) = r {
            app.show_error(e);
        }
    });
}

fn read(path: &Path) -> Result<String, String> {
    let size = std::fs::metadata(path).map_err(|e| e.to_string())?.len();
    if size > MAX_TEXT {
        return Err(format!("{} is larger than {} KiB", path.display(), MAX_TEXT / 1024));
    }
    std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))
}

/// Sends the old file to the service and, once it took it, renames the file so it is not
/// offered again; the window then starts over with the settings now in the service.
pub fn migrate(app: &mut App) {
    let Some(path) = file() else { return };
    app.jobs.run(
        move |b| {
            let migrated = b.migrate_legacy(read(&path)?)?;
            // The service has the settings now; a file left behind would only be offered again.
            let _ = std::fs::rename(&path, path.with_file_name("settings.json.migrated"));
            Ok::<_, String>(migrated)
        },
        |app, r| match r {
            Ok(m) => {
                app.restart();
                let (keyboards, profiles) = (m.keyboards.to_string(), m.profiles.to_string());
                app.message = app.tf("dialogs.legacy.done", &[("keyboards", &keyboards), ("profiles", &profiles)]);
            }
            Err(e) => app.show_error(e),
        },
    );
}
