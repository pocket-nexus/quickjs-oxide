//! Build-time generated ROM-resident initial JavaScript Realm for
//! `quickjs-oxide-core`.
//!
//! All initial builtin objects, shapes, strings, atoms, symbols, functions, and
//! value slots are generated at build time (`build.rs`) and stored in read-only
//! Flash memory (`.rodata`), allowing `#![no_std]` targets such as ESP32 to
//! boot a JavaScript [`Runtime`] with near-zero RAM and transparent
//! Copy-on-Write on mutation.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::boxed::Box;
pub use oxide_core::rom::RomRealm;
use oxide_core::{HeapError, Runtime, RuntimeOptions};

include!(concat!(env!("OUT_DIR"), "/rom_realm.rs"));

/// Boots a [`Runtime`] directly from the Flash-resident [`REALM`].
pub fn new_runtime(options: impl Into<RuntimeOptions>) -> Result<Runtime, HeapError> {
    Runtime::from_rom(&REALM, options)
}

/// Boots a [`Runtime`] directly from the Flash-resident [`REALM`] with a
/// custom platform [`Host`](oxide_core::host::Host).
pub fn with_host(
    options: impl Into<RuntimeOptions>,
    hooks: Box<dyn oxide_core::host::Host>,
) -> Result<Runtime, HeapError> {
    Runtime::with_host_from_rom(&REALM, options, hooks)
}
