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
    if let Some(dir) = &sink.dir {
        let path = file(dir, 0);
        sink.size = fs::metadata(&path).map_or(0, |m| m.len());
        sink.file = OpenOptions::new().create(true).append(true).open(path).ok();
    }
}

fn file(dir: &Path, index: usize) -> PathBuf {
    match index {
        0 => dir.join("service.log"),
        n => dir.join(format!("service.{n}.log")),
    }
}

fn rotate(dir: &Path) {
    for index in (1..KEEP).rev() {
        let _ = fs::rename(file(dir, index - 1), file(dir, index));
    }
}

pub fn write(level: &str, message: &str) {
    let [y, mo, d, h, mi, s, ms] = sys::local_time();
    let line = format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}.{ms:03} {level} {message}\n");
    let mut sink = SINK.lock().unwrap_or_else(|e| e.into_inner());
    if sink.console {
        eprint!("{line}");
    }
    let Some(dir) = sink.dir.clone() else { return };
    if sink.size + line.len() as u64 > LIMIT {
        sink.file = None;
        rotate(&dir);
        sink.size = 0;
        sink.file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(file(&dir, 0))
            .ok();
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
    }
}
