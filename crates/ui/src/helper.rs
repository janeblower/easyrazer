//! What a High window leaves to a copy of itself at Medium: file dialogs, which load shell
//! extensions, and links, which start a browser. The helper's answer is read as untrusted: any
//! Medium process could stand in for it.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use easyrazer_sys as sys;
use easyrazer_sys::links::{self, Link};

use serde::{Deserialize, Serialize};

/// A profile file is a few kilobytes.
pub const PROFILE_LIMIT: u64 = 512 * 1024;
/// What a save request may carry: the profile and its name.
const SAVE_LIMIT: u64 = PROFILE_LIMIT + 4096;
/// How long a file dialog may stay open before the helper is ended.
const DIALOG_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15 * 60);
/// An error message from the helper.
const ERROR_LIMIT: u64 = 4096;

const SAVED: u8 = 0;
const CANCELLED: u8 = 1;
const FAILED: u8 = 2;

const PICK: &str = "--pick";
const OPEN_LINK: &str = "--open-link";

/// What the helper is started for; its arguments are only ever these.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Job {
    Open,
    Save,
    Link(Target),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    Repo,
    License,
    LatestRelease,
    GlCompatibilityPack,
    LightingSettings,
}

const TARGETS: [(Target, &str); 5] = [
    (Target::Repo, "repo"),
    (Target::License, "license"),
    (Target::LatestRelease, "release"),
    (Target::GlCompatibilityPack, "gl"),
    (Target::LightingSettings, "lighting"),
];

impl Target {
    fn name(self) -> &'static str {
        TARGETS.iter().find(|(t, _)| *t == self).map_or("", |(_, n)| n)
    }
}

impl From<Link> for Target {
    fn from(link: Link) -> Self {
        match link {
            Link::Repo => Target::Repo,
            Link::License => Target::License,
            Link::LatestRelease => Target::LatestRelease,
            Link::GlCompatibilityPack => Target::GlCompatibilityPack,
        }
    }
}

impl Job {
    /// The job named by the command line, if it names one.
    pub fn parse(args: &[String]) -> Option<Job> {
        match args {
            [flag, what] if flag == PICK && what == "open" => Some(Job::Open),
            [flag, what] if flag == PICK && what == "save" => Some(Job::Save),
            [flag, id] if flag == OPEN_LINK => TARGETS.iter().find(|(_, n)| n == id).map(|(t, _)| Job::Link(*t)),
            _ => None,
        }
    }

    fn args(self) -> String {
        match self {
            Job::Open => format!("{PICK} open"),
            Job::Save => format!("{PICK} save"),
            Job::Link(target) => format!("{OPEN_LINK} {}", target.name()),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct SaveRequest {
    name: String,
    text: String,
}

/// The window runs at High: its dialogs and links go through a helper.
fn lowered() -> bool {
    static HIGH: OnceLock<bool> = OnceLock::new();
    *HIGH.get_or_init(|| sys::integrity(sys::current_process()).is_some_and(|l| l >= 0x3000))
}

fn spawn(job: Job, stdin: bool) -> Result<sys::Lowered, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let line = format!("\"{}\" {}", exe.display(), job.args());
    let child = sys::spawn_lowered(&exe, &line, stdin, true).map_err(|e| e.to_string())?;
    sys::allow_foreground_to(child.pid);
    Ok(child)
}

/// Reads at most `limit` bytes; more is refused.
fn read_limited(from: impl Read, limit: u64) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    from.take(limit + 1).read_to_end(&mut bytes).map_err(|e| e.to_string())?;
    if bytes.len() as u64 > limit {
        return Err("the answer is too long".into());
    }
    Ok(bytes)
}

/// What the helper answered: its text after `SAVED`, `None` after `CANCELLED`, its error
/// otherwise.
fn finish(mut child: sys::Lowered, limit: u64) -> Result<Option<String>, String> {
    // Read aside, so a helper that never ends cannot hold the window's job forever.
    let reader = child.stdout.take().map(|o| std::thread::spawn(move || read_limited(o, limit.max(ERROR_LIMIT))));
    let code = child.wait(DIALOG_TIMEOUT).map_err(|e| e.to_string())?;
    let Some(code) = code else {
        child.terminate();
        return Err("the file dialog was left open too long".into());
    };
    let out = reader.map(|r| r.join().unwrap_or_else(|_| Err("helper output lost".into()))).transpose()?;
    let text = String::from_utf8_lossy(&out.unwrap_or_default()).into_owned();
    match u8::try_from(code) {
        Ok(SAVED) => Ok(Some(text)),
        Ok(CANCELLED) => Ok(None),
        _ if text.is_empty() => Err(format!("helper failed ({code})")),
        _ => Err(text.chars().take(ERROR_LIMIT as usize).collect()),
    }
}

/// Asks the user for a profile file and reads it; `None` when they cancel.
pub fn pick_open() -> Result<Option<String>, String> {
    if !lowered() {
        return open_dialog().map(|p| read_profile(&p)).transpose();
    }
    finish(spawn(Job::Open, false)?, PROFILE_LIMIT)
}

/// Asks the user where to save `text`, suggesting `name`; `false` when they cancel.
pub fn pick_save(name: &str, text: &str) -> Result<bool, String> {
    if !lowered() {
        let Some(path) = save_dialog(name) else { return Ok(false) };
        return std::fs::write(&path, text).map(|()| true).map_err(|e| e.to_string());
    }
    let mut child = spawn(Job::Save, true)?;
    let request = serde_json::to_vec(&SaveRequest { name: name.into(), text: text.into() }).map_err(|e| e.to_string())?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(&request).map_err(|e| e.to_string())?;
    }
    finish(child, 0).map(|saved| saved.is_some())
}

/// Opens one of the project's pages or the Windows setting the app points to.
pub fn open(target: Target) -> Result<(), String> {
    if !lowered() {
        return open_here(target);
    }
    spawn(Job::Link(target), false).map(drop)
}

pub fn open_link(link: Link) -> Result<(), String> {
    open(link.into())
}

fn open_here(target: Target) -> Result<(), String> {
    match target {
        Target::Repo => links::open_link(Link::Repo),
        Target::License => links::open_link(Link::License),
        Target::LatestRelease => links::open_link(Link::LatestRelease),
        Target::GlCompatibilityPack => links::open_link(Link::GlCompatibilityPack),
        Target::LightingSettings => links::open_dynamic_lighting_settings(),
    }
}

fn open_dialog() -> Option<PathBuf> {
    rfd::FileDialog::new().add_filter("EasyRazer", &["json"]).pick_file()
}

fn save_dialog(name: &str) -> Option<PathBuf> {
    rfd::FileDialog::new().set_file_name(format!("{}.easyrazer.json", file_name(name))).add_filter("EasyRazer", &["json"]).save_file()
}

pub fn read_profile(path: &Path) -> Result<String, String> {
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let bytes = read_limited(file, PROFILE_LIMIT).map_err(|_| format!("{} is not a profile file", path.display()))?;
    String::from_utf8(bytes).map_err(|e| e.to_string())
}

/// A profile name made fit for a file name.
fn file_name(name: &str) -> String {
    let clean: String = name.chars().map(|c| if c.is_control() || r#"<>:"/\|?*"#.contains(c) { '_' } else { c }).take(100).collect();
    let clean = clean.trim().trim_end_matches('.').to_string();
    if clean.is_empty() { "profile".into() } else { clean }
}

/// The helper's side: does `job` and returns the exit code.
pub fn run(job: Job) -> i32 {
    let mut stdout = std::io::stdout();
    let (code, text) = match job {
        Job::Open => match open_dialog().map(|path| read_profile(&path)) {
            None => (CANCELLED, String::new()),
            Some(Ok(text)) => (SAVED, text),
            Some(Err(e)) => (FAILED, e),
        },
        Job::Save => save_from_stdin(),
        Job::Link(target) => match open_here(target) {
            Ok(()) => (SAVED, String::new()),
            Err(e) => (FAILED, e),
        },
    };
    let _ = stdout.write_all(text.as_bytes());
    let _ = stdout.flush();
    i32::from(code)
}

fn save_from_stdin() -> (u8, String) {
    let request = read_limited(std::io::stdin(), SAVE_LIMIT).and_then(|b| serde_json::from_slice::<SaveRequest>(&b).map_err(|e| e.to_string()));
    let request = match request {
        Ok(request) => request,
        Err(e) => return (FAILED, e),
    };
    let Some(path) = save_dialog(&request.name) else { return (CANCELLED, String::new()) };
    match std::fs::write(&path, request.text) {
        Ok(()) => (SAVED, String::new()),
        Err(e) => (FAILED, e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn jobs_round_trip_through_their_arguments() {
        let jobs = [Job::Open, Job::Save].into_iter().chain(TARGETS.iter().map(|(t, _)| Job::Link(*t)));
        for job in jobs {
            let line = job.args();
            let parsed: Vec<String> = line.split(' ').map(String::from).collect();
            assert_eq!(Job::parse(&parsed), Some(job), "{line}");
        }
    }

    #[test]
    fn nothing_else_is_a_job() {
        assert_eq!(Job::parse(&args(&["--open-link", "https://example.com"])), None);
        assert_eq!(Job::parse(&args(&["--pick", "open", "C:\\x"])), None);
        assert_eq!(Job::parse(&args(&["--pick"])), None);
        assert_eq!(Job::parse(&args(&["--window"])), None);
    }

    #[test]
    fn profile_names_become_safe_file_names() {
        assert_eq!(file_name("Game: CS/2"), "Game_ CS_2");
        assert_eq!(file_name("..\\..\\x"), ".._.._x");
        assert_eq!(file_name("  "), "profile");
        assert_eq!(file_name("a\u{0}b."), "a_b");
        assert_eq!(file_name(&"x".repeat(300)).len(), 100);
    }

    #[test]
    fn long_answers_are_refused() {
        assert_eq!(read_limited(&b"abc"[..], 3).unwrap(), b"abc");
        assert!(read_limited(&b"abcd"[..], 3).is_err());
    }
}
