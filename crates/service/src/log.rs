//! The service log: `service.log` and two rotated copies of up to 1 MiB each, plus stderr
//! in console mode.

use crate::sys;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const LIMIT: u64 = 1 << 20;
const KEEP: usize = 3;

struct Sink {
    dir: Option<PathBuf>,
    file: Option<File>,
    size: u64,
    console: bool,
}

static SINK: Mutex<Sink> = Mutex::new(Sink {
    dir: None,
    file: None,
    size: 0,
    console: false,
});

/// Starts logging into `dir` (if any) and to stderr if `console`.
pub fn init(dir: Option<&Path>, console: bool) {
    let mut sink = SINK.lock().unwrap_or_else(|e| e.into_inner());
    sink.dir = dir.map(Path::to_path_buf);
    sink.console = console;
    sink.file = None;
    sink.open();
}

fn file(dir: &Path, index: usize) -> PathBuf {
    match index {
        0 => dir.join("service.log"),
        n => dir.join(format!("service.{n}.log")),
    }
}

impl Sink {
    /// Opens the current file unless it is open; retried on every write until it works.
    fn open(&mut self) {
        let Some(dir) = &self.dir else { return };
        if self.file.is_some() {
            return;
        }
        let path = file(dir, 0);
        self.file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .ok();
        self.size = fs::metadata(&path).map_or(0, |m| m.len());
    }

    /// Shifts the files by one. If the current file stays put because a rename failed, it
    /// is emptied instead, so the log never grows past its limit.
    fn rotate(&mut self) {
        let Some(dir) = self.dir.clone() else { return };
        self.file = None;
        for index in (1..KEEP).rev() {
            let _ = fs::rename(file(&dir, index - 1), file(&dir, index));
        }
        let current = file(&dir, 0);
        if current.exists() {
            self.file = OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(&current)
                .ok();
            self.size = 0;
        }
        self.open();
    }
}

pub fn write(level: &str, message: &str) {
    let [y, mo, d, h, mi, s, ms] = sys::local_time();
    let line = format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}.{ms:03} {level} {message}\n");
    let mut sink = SINK.lock().unwrap_or_else(|e| e.into_inner());
    if sink.console {
        eprint!("{line}");
    }
    sink.open();
    if sink.size + line.len() as u64 > LIMIT {
        sink.rotate();
    }
    if let Some(file) = &mut sink.file
        && file.write_all(line.as_bytes()).is_ok()
    {
        sink.size += line.len() as u64;
    }
}

macro_rules! info {
    ($($arg:tt)*) => { $crate::log::write("INFO", &format!($($arg)*)) };
}

macro_rules! error {
    ($($arg:tt)*) => { $crate::log::write("ERROR", &format!($($arg)*)) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_rotates_and_keeps_three_files() {
        let dir = std::env::temp_dir().join(format!("easyrazer-log-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        init(Some(&dir), false);
        let chunk = "x".repeat(64 * 1024);
        for _ in 0..(3 * 16 + 4) {
            write("INFO", &chunk);
        }
        init(None, false);
        let mut names: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        let sizes: Vec<u64> = names
            .iter()
            .map(|n| fs::metadata(dir.join(n)).unwrap().len())
            .collect();
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(names, ["service.1.log", "service.2.log", "service.log"]);
        assert!(sizes.iter().all(|&s| s <= LIMIT), "{sizes:?}");

        // Shares the global sink with the part above, so it runs in the same test.
        fs::create_dir_all(dir.join("service.1.log").join("blocker")).unwrap();
        init(Some(&dir), false);
        for _ in 0..40 {
            write("INFO", &chunk);
        }
        init(None, false);
        let size = fs::metadata(dir.join("service.log")).unwrap().len();
        fs::remove_dir_all(&dir).unwrap();
        assert!(size <= LIMIT, "{size}");
    }
}
