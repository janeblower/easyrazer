//! Razer control protocol, independent of the OS transport.

// Win32 calls are allowed in hid::container_id and hidfile alone.
#![deny(unsafe_code, unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks, clippy::multiple_unsafe_ops_per_block)]

pub mod actuation;
pub mod analog;
pub mod binding;
pub mod control;
pub mod devices;
#[cfg(any(test, feature = "fake"))]
pub mod fake;
#[cfg(feature = "hid")]
pub mod hid;
#[cfg(feature = "hid")]
mod hidfile;
pub mod keymap;
pub mod layout;
pub mod lighting;
pub mod logged;
pub mod macros;
pub mod packet;
pub mod profiles;
pub mod rapid;
pub mod registry;
pub mod transport;
pub mod trigger;
