//! Self-update: the service fetches the latest release's installer, checks it against the
//! release's `SHA256SUMS` and runs it. Clients only say "update"; the release, the asset and
//! the place it is kept are the service's own choice.

use crate::launch::Launcher;
use crate::run::VERSION;
use easyrazer_api::dto::UpdateStage;
use easyrazer_api::{Event, Level, Peer, Role, Server};
use easyrazer_sys::{download_with, sha256_reader, updates};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime};
use windows_sys::Win32::System::Threading::{
    CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, DETACHED_PROCESS,
};

/// An installer is a few megabytes; this only stops a runaway download.
const INSTALLER_LIMIT: usize = 256 * 1024 * 1024;
const SUMS_LIMIT: usize = 64 * 1024;
const REOPEN: &str = "reopen";
/// The installer's own temporary files: SYSTEM and administrators only, unlike `C:\Windows\Temp`.
const TMP: &str = "tmp";
const FILE_SHARE_READ: u32 = 1;
/// An installer that runs this long has hung; the service is free to try again.
const INSTALL_WAIT: Duration = Duration::from_secs(15 * 60);
const INSTALL_POLL: Duration = Duration::from_millis(500);
/// A window to reopen is wanted only right after the update, not after a long outage.
const REOPEN_FRESH: Duration = Duration::from_secs(10 * 60);
const REOPEN_TRIES: u32 = 20;
const REOPEN_EVERY: Duration = Duration::from_secs(3);
const CLEAR_TRIES: u32 = 20;

/// Where releases come from. Release builds know only GitHub; a debug build can read a folder
/// named by `EASYRAZER_UPDATE_DIR` (a `tag` file and the assets), to try an update offline.
enum Source {
    Github,
    #[cfg(debug_assertions)]
    Folder(PathBuf),
}

impl Source {
    fn current() -> Self {
        #[cfg(debug_assertions)]
        if let Some(dir) = std::env::var_os("EASYRAZER_UPDATE_DIR") {
            return Source::Folder(dir.into());
        }
        Source::Github
    }

    fn latest(&self) -> Result<String, String> {
        match self {
            Source::Github => updates::latest(),
            #[cfg(debug_assertions)]
            Source::Folder(dir) => fs::read_to_string(dir.join("tag"))
                .map(|t| t.trim().to_string())
                .map_err(|e| e.to_string()),
        }
    }

    fn fetch(
        &self,
        tag: &str,
        name: &str,
        limit: usize,
        progress: impl FnMut(u64, Option<u64>),
    ) -> Result<Vec<u8>, String> {
        match self {
            Source::Github => {
                let path = updates::asset_path(tag, name)?;
                download_with(updates::ASSET_HOST, &path, limit, progress)
                    .map_err(|e| format!("cannot download {name}: {e}"))
            }
            #[cfg(debug_assertions)]
            Source::Folder(dir) => {
                let _ = (tag, limit, progress);
                fs::read(dir.join(name)).map_err(|e| format!("cannot read {name}: {e}"))
            }
        }
    }
}

pub struct Updater {
    /// `None` without a protected data directory, as in a console run.
    dir: Option<PathBuf>,
    server: OnceLock<Weak<Server>>,
    busy: AtomicBool,
}

impl Updater {
    pub fn new(data: Option<&Path>) -> Arc<Self> {
        let dir = data.and_then(|root| {
            let dir = crate::data::updates(root);
            fs::create_dir_all(&dir)
                .map(|()| dir)
                .inspect_err(|e| error!("no update directory: {e}"))
                .ok()
        });
        Arc::new(Self {
            dir,
            server: OnceLock::new(),
            busy: AtomicBool::new(false),
        })
    }

    pub fn attach(&self, server: Weak<Server>) {
        let _ = self.server.set(server);
    }

    /// Begins an update for the window `peer`; the outcome comes as `Event::Update`.
    pub fn start(self: &Arc<Self>, peer: &Peer) -> Result<(), String> {
        let dir = self.dir.clone().ok_or("updates need the installed service")?;
        if self.busy.swap(true, Ordering::AcqRel) {
            return Err("an update is already running".into());
        }
        let this = self.clone();
        // Only a window comes back; a command line asked for the update from no window.
        let who = (peer.role == Role::Window).then(|| Who {
            session: peer.session,
            sid: peer.sid.clone(),
        });
        let spawned = std::thread::Builder::new()
            .name("update".into())
            .spawn(move || {
                if let Err(e) = this.run(&dir, who.as_ref()) {
                    error!("update failed: {e}");
                    this.report(UpdateStage::Failed(e));
                }
                this.busy.store(false, Ordering::Release);
            });
        spawned.map(|_| ()).map_err(|e| {
            self.busy.store(false, Ordering::Release);
            e.to_string()
        })
    }

    fn report(&self, stage: UpdateStage) {
        if let Some(server) = self.server.get().and_then(Weak::upgrade) {
            server.broadcast(Event::Update(stage), |peer, _| peer.level >= Level::High);
        }
    }

    fn run(&self, dir: &Path, who: Option<&Who>) -> Result<(), String> {
        let source = Source::current();
        let tag = source.latest()?;
        updates::check_update(&tag, VERSION)?;
        info!("updating {VERSION} to {tag}");
        let name = updates::installer_name();
        self.report(UpdateStage::Downloading { done: 0, total: 0 });
        let sums = source.fetch(&tag, updates::SUMS, SUMS_LIMIT, |_, _| {})?;
        let sums =
            String::from_utf8(sums).map_err(|_| format!("{} is not text", updates::SUMS))?;
        let mut shown = 0;
        let data = source.fetch(&tag, name, INSTALLER_LIMIT, |done, total| {
            // One event per percent or megabyte: the pipe is not for a flood.
            let step = total.map_or(1 << 20, |t| (t / 100).max(1));
            if done >= shown + step {
                shown = done;
                self.report(UpdateStage::Downloading {
                    done,
                    total: total.unwrap_or(0),
                });
            }
        })?;
        self.report(UpdateStage::Verifying);
        updates::verify(&data, &sums, name)?;
        let expected = updates::listed_sum(&sums, name).ok_or("the checksum vanished")?;
        clear(dir);
        let tmp = dir.join(TMP);
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).map_err(|e| format!("no temporary directory: {e}"))?;
        let installer = dir.join(unique_name(&tag));
        write_new(&installer, &data).map_err(|e| format!("cannot keep the installer: {e}"))?;
        drop(data);
        // Held until the installer ends, nobody else can write to or delete it meanwhile; what
        // runs is what the disk gave back, checked against the same sum.
        let held = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&installer)
            .map_err(|e| format!("cannot open the installer: {e}"))?;
        if sha256_reader(&held).map_err(|e| e.to_string())? != expected {
            return Err("the installer changed on disk".into());
        }
        if let Some(who) = who {
            let _ = fs::write(dir.join(REOPEN), who.text());
        }
        self.report(UpdateStage::Installing);
        let log = dir.join("setup.log");
        let mut child = Command::new(&installer)
            .args(["/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART"])
            .arg(format!("/LOG={}", log.display()))
            .current_dir(dir)
            .env("TEMP", &tmp)
            .env("TMP", &tmp)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            // Its own process, not ours: it stops this service and must outlive it.
            .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| format!("cannot start the installer: {e}"))?;
        info!("installer {} runs (pid {})", installer.display(), child.id());
        let outcome = wait(&mut child);
        drop(held);
        // A successful install stops this service before the installer ends, so reaching
        // here means the installer failed, hung, or left the service alone.
        let _ = fs::remove_file(dir.join(REOPEN));
        match outcome? {
            status if status.success() => {
                info!("the installer finished without stopping the service");
                Ok(())
            }
            status => Err(format!("the installer ended with {status}; see {}", log.display())),
        }
    }
}

fn wait(child: &mut std::process::Child) -> Result<std::process::ExitStatus, String> {
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) if started.elapsed() > INSTALL_WAIT => {
                return Err("the installer did not finish in time".into());
            }
            Ok(None) => std::thread::sleep(INSTALL_POLL),
            Err(e) => return Err(e.to_string()),
        }
    }
}

/// Whose window to bring back after the update.
struct Who {
    session: u32,
    sid: String,
}

impl Who {
    fn text(&self) -> String {
        format!("{}\n{}\n", self.session, self.sid)
    }

    fn parse(text: &str) -> Option<Self> {
        let mut lines = text.lines();
        let session = lines.next()?.trim().parse().ok().filter(|&s| s != 0)?;
        let sid = lines.next()?.trim().to_string();
        sid.starts_with("S-1-").then_some(Self { session, sid })
    }
}

fn unique_name(tag: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("setup-{tag}-{}-{nanos}.exe", std::process::id())
}

/// Never over an existing file: a name someone else made is not ours to overwrite.
fn write_new(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(data)?;
    file.sync_all()
}

/// Installers of earlier tries, which the next one does not need.
fn clear(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy().starts_with("setup-") {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// The installer that updated us may still be running, and then keeps its file and its
/// temporary directory; they go once it ends.
fn clear_after_installer(dir: &Path) {
    for _ in 0..CLEAR_TRIES {
        clear(dir);
        let _ = fs::remove_dir_all(dir.join(TMP));
        let left = fs::read_dir(dir)
            .is_ok_and(|mut e| e.any(|e| e.is_ok_and(|e| e.file_name().to_string_lossy().starts_with("setup-"))));
        if !left && !dir.join(TMP).exists() {
            return;
        }
        std::thread::sleep(REOPEN_EVERY);
    }
}

/// After an update the window that was open comes back; the file the old service left says
/// whose. Runs on the new service's start, off its thread: the session may not be ready yet.
pub fn reopen_window(updater: &Updater, launcher: Arc<Launcher>) {
    let Some(dir) = updater.dir.clone() else { return };
    let path = dir.join(REOPEN);
    let fresh = fs::metadata(&path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age < REOPEN_FRESH);
    let who = fs::read_to_string(&path).ok().and_then(|t| Who::parse(&t));
    let _ = fs::remove_file(&path);
    std::thread::spawn(move || {
        if let (true, Some(who)) = (fresh, who) {
            reopen(&launcher, who);
        }
        clear_after_installer(&dir);
    });
}

fn reopen(launcher: &Launcher, who: Who) {
    let peer = Peer {
        pid: 0,
        level: Level::High,
        sid: who.sid,
        session: who.session,
        role: Role::Launcher,
    };
    for _ in 0..REOPEN_TRIES {
        match launcher.open_window(&peer) {
            Ok(_) => return,
            Err(e) => info!("no window after the update yet: {e}"),
        }
        std::thread::sleep(REOPEN_EVERY);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_to_reopen_survives_a_round_trip() {
        let who = Who {
            session: 2,
            sid: "S-1-5-21-1-2-3-1001".into(),
        };
        let back = Who::parse(&who.text()).unwrap();
        assert_eq!((back.session, back.sid.as_str()), (2, "S-1-5-21-1-2-3-1001"));
    }

    #[test]
    fn a_damaged_reopen_file_opens_nothing() {
        assert!(Who::parse("").is_none());
        assert!(Who::parse("0\nS-1-5-21-1\n").is_none());
        assert!(Who::parse("2\nnot a sid\n").is_none());
        assert!(Who::parse("two\nS-1-5-21-1\n").is_none());
    }

    #[test]
    fn installers_get_names_of_their_own() {
        let (a, b) = (unique_name("1.0.1"), unique_name("1.0.1"));
        assert!(a.starts_with("setup-1.0.1-") && a.ends_with(".exe"));
        assert_ne!(a, b);
    }

    #[test]
    fn a_kept_installer_is_never_overwritten() {
        let dir = std::env::temp_dir().join(format!("easyrazer-update-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("setup-test.exe");
        write_new(&file, b"one").unwrap();
        assert!(write_new(&file, b"two").is_err());
        assert_eq!(fs::read(&file).unwrap(), b"one");
        clear(&dir);
        assert!(!file.exists());
        fs::remove_dir(&dir).unwrap();
    }
}
