# `quickjs-oxide-rom`

Build-time generated Flash/ROM-resident initial JavaScript Realm for
[`quickjs-oxide-core`](../core/README.md).

At build time (`build.rs`), the crate initializes a fresh realm on the build
host and emits its compacted objects, shapes, pre-sorted lookup tables, strings,
atoms, symbols, functions, and value slots as pointer-free `static` arrays in
`.rodata` (`REALM`). At runtime, `oxide_rom::new_runtime` (or
`oxide_core::Runtime::from_rom(&oxide_rom::REALM, ...)`) boots directly from
Flash in O(1) time with zero RAM copied for unmodified builtins. Any runtime
mutation to a ROM object transparently triggers Copy-on-Write into dynamic RAM
while preserving full JavaScript semantics and object identity.

This crate is `#![no_std]` + `alloc` and `#![forbid(unsafe_code)]`, suitable for
constrained embedded targets such as ESP32.
