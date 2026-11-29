//! Safe wrappers over the Win32 calls the app makes; the only module allowed to use `unsafe`.

mod cert;
mod classes;
mod file;
mod focus;
mod handle;
mod input;
mod locale;
mod lowered;
mod notify;
mod sched;
mod web;
mod wheel;
mod window;

pub use cert::*;
pub use classes::*;
pub use file::*;
pub use focus::*;
pub use handle::*;
pub use input::*;
pub use locale::*;
pub use lowered::*;
pub use notify::*;
pub use sched::*;
pub use web::*;
pub use wheel::*;
pub use window::*;

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}
