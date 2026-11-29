//! Safe wrappers over the Win32 calls the app makes, and the small system-facing helpers
//! built on them. The only crate of the app allowed to use `unsafe`.

#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks, clippy::multiple_unsafe_ops_per_block)]

pub mod autostart;
mod cert;
mod classes;
mod file;
mod focus;
mod handle;
mod input;
pub mod links;
mod locale;
mod lowered;
mod notify;
mod sched;
mod web;
mod wheel;
pub mod updates;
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
