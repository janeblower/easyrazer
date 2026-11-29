//! Everything EasyRazer does apart from drawing its window: keyboards, profiles, the
//! remapping engine and the settings. A window talks to it only through [`api::Backend`].

// Win32 calls live behind safe wrappers in easyrazer-sys.
#![deny(unsafe_code, unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks, clippy::multiple_unsafe_ops_per_block)]

pub mod api;
pub mod boards;
pub mod dev;
pub mod device;
mod distrust;
mod dynamic_lighting;
pub mod engine;
pub mod fallback;
pub mod focus;
pub mod gamepad;
pub mod legacy;
mod hidout;
mod profiles;
pub mod serve;
pub mod settings;
mod stored;
mod transfer;
mod wake;
pub mod wheel;

pub use api::{Backend, Event};
pub use easyrazer_api::i18n;
pub use easyrazer_sys as sys;
pub use easyrazer_sys::{autostart, updates};
