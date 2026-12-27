# Compiling a script for a runtime-only build

Compile one classic script on a development machine. The device links
`quickjs-oxide-core`, supplies an allocator and a platform host, and loads
the resulting `.oxc` from a byte slice. The normal `qjs` command and the
source embedding API continue to compile JavaScript as before.

For firmware with little RAM and memory-mapped Flash, prefer
[`qjsc --rust --strip-debug` and `load_static_image`](#execute-instructions-directly-from-read-only-memory)
with `RuntimeConfig::low_memory()`. Even when `include_bytes!` puts a compact
`.oxc` in Flash, `load_image` decodes it into eight bytes of RAM per
instruction. The Rust image lets every runtime use the same typed slices
in Flash. Both loaders defer caches under the low-memory preset.

## Try it on a desktop

From the repository root, build the drivers separately so Cargo resolves
the runtime's production features in isolation.

```sh
cargo build --locked --release -p quickjs-oxide-qjsc
cargo build --locked --release -p quickjs-oxide-cli-rt
printf '%s\n' 'const add = n => x => n + x; add(40)(2)' > app.js
target/release/qjsc -o app.oxc app.js
target/release/qjs-rt --low-memory --print-result app.oxc
# 42
cargo tree --locked -p quickjs-oxide-cli-rt --edges normal,build
```

`qjsc` does not run guest code. It retains function source text and
positions by default. `--strip-source` discards the text and changes what
`Function.prototype.toString` can return. `--strip-debug` also drops
locations. Pass the same filename to reproduce the same unstripped bytes.
With `--strip-debug` the runtime can also omit the allocation for each
function's optional tables unless it needs exception handlers or direct
eval sites. Function names survive all three modes.

`qjs-rt` provides native time, random state, `print` and `scriptArgs`. It
drains jobs and reports uncaught exceptions and unhandled rejections with a
failing exit status. It never retries a rejected file as JavaScript.
`--low-memory` defers builtin methods and image inline caches.
`--heap-cap-kib N` sets the managed heap limit. `--memory-report` reports
the engine's accounting at exit. The driver reads the whole file, drops its
input after loading and reserves the same worker stack as `qjs`. Firmware
can avoid that input allocation with `include_bytes!`.

## Embed in Rust

Use the root crate on the host, either in a build tool or in a
`[build-dependencies]` section. This example writes an artifact to Cargo's
output directory when `app.js` changes.

```rust
use quickjs_oxide::engine::api::image::compile_script_image;

fn main() -> Result<(), String> {
    println!("cargo:rerun-if-changed=app.js");
    let src = std::fs::read("app.js").map_err(|e| e.to_string())?;
    let bytes = compile_script_image(&src, "app.js")?;
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("app.oxc"), bytes).map_err(|e| e.to_string())
}
```

In the device crate, use `quickjs-oxide-core` as the only engine dependency.
Its library name is `oxide_core`. Use matching revisions of both crates.
The example expects the script above and a platform with `alloc`. A port
can use `Runtime::with_host_config` and install application bindings before
loading. Production callers should handle each error according to their
own recovery policy.

```rust
use oxide_core::{Runtime, RuntimeConfig};

static APP: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/app.oxc"));

fn run() {
    let mut rt = Runtime::with_config(RuntimeConfig::low_memory()).unwrap();
    let script = rt.load_image(APP).unwrap();
    let answer = rt.run_script(script).unwrap();
    assert_eq!(answer.as_int32(), Some(42));
    rt.run_jobs().unwrap();
}
```

The returned function and completion are unrooted. Run the function
immediately or keep it with `rt.hold(Value::object(script))`. Hold a
nonprimitive completion across job draining or other allocations, then
`release` the handle. Static code and its property keys live until the
runtime is dropped. Reuse a held function to avoid installing another copy.

## Compatibility and errors

This first format supports classic scripts. Bundle static imports ahead
of time. A bare runtime retains the existing core semantics. Non-string
`eval` returns its argument. String `eval` and the Function constructors
raise `InternalError: unsupported: eval` when they need a compile host.
Dynamic import without a module loader rejects with
`InternalError: unsupported: modules`. A host linking the root crate can
opt in to dynamic source via `engine::api::image::install_dynamic_compiler`.

`Runtime::load_image` combines `bytecode::image::ScriptImage::decode` and
`instantiate`. Decode checks the header and checksum, reads bounded lists,
checks constant and cache operands, and validates every unit in postorder
through `CodeStore::publish`. A format, version, fingerprint, checksum or
validation error returns `LoadError::Rejected` before changing the runtime.
A host shipping source may choose to compile it on rejection. A failed
installation returns `LoadError::Heap` and leaves no published units,
permanent key pins or cache sites from that script. Temporary allocations
can be reclaimed by GC. Executing the script is a separate operation that
can throw after observable side effects.

With `RuntimeConfig::low_memory()`, both loaders validate all cache operands
but allocate each function's cache range only on its first call. Closures
over the same function share that range. If the range cannot fit, entry
fails with an out-of-memory error before the body runs. A later call can
retry. Set `.with_lazy_image_caches(false)` to check all ranges at load
time. That is the default outside the low-memory preset. Source compilation
and explicit publication still reserve caches with the code.

Ship only artifacts from a trusted compiler and publisher. The checksum
detects accidental damage. The validator checks the VM's publication
invariants. Neither provides publisher authentication or confinement.

## Storage and portability

OXBC revision 7 renumbers instruction tags after removing unused operations.
Recompile older images before loading them. The 28-byte header holds `OXBC`, a
`u16` version, a `u16` header size, a `u32` body length, a `u64` engine
fingerprint and a `u64` body checksum. The checksum feeds the body length
and little-endian eight-byte words to the engine's `FxHasher`, padding
the final word with zeroes. The fingerprint covers the core
package version, opcode names, numbers and formats, and the native name,
arity and constructor tables. Bump the format version for other incompatible
schema changes. No pointer, Rust enum layout or runtime-specific atom ID
appears on disk. This format is private to Oxide and is independent of
upstream QuickJS bytecode and C generation.

Counts and references are little-endian `u32` values. Instruction immediates
and position deltas use bounded variable-length integers. Text is Latin-1
or little-endian UTF-16, including lone surrogates. The initial key count
separates pinned property and function names from ordinary literals. The loader rebuilds
BigInts, tagged template arrays, RegExp source and flags in the destination
realm. Child IDs, property keys and empty inline caches belong to each
runtime. A full heap snapshot, module graph and dynamic code cache are
outside this format.

The compact loader **allocates** instructions and patches keys in RAM.
It releases the borrow of the file after installation. Budget separately
for the input, temporary decoding tables, static code, the managed heap,
the allocator and native stack. The heap cap covers managed storage and
cache growth. It cannot bound all Rust allocations or recover from a
platform allocator that aborts. Compare allocator high-water marks, live
bytes after GC, engine-reported reserves and process RSS separately. Use a
linked firmware image and its section map to measure Flash on each target.

## Execute instructions directly from read-only memory

For Rust firmware with memory-mapped read-only data, generate a Rust
expression instead of a compact file.

```sh
target/release/qjsc --rust --strip-debug -o app.oxc.rs app.js
```

Enable `static-code` on the device's `quickjs-oxide-core` dependency. For
a build script, use `compile_script_image_rust(&src, "app.js", debug)`
with the desired `DebugInfoMode` and write the returned text to the include
path. Keep the library name `oxide_core` in the device crate.

```rust
use oxide_core::{Runtime, RuntimeConfig, bytecode::image::StaticImage};

static APP: StaticImage = include!("app.oxc.rs");

fn run() {
    let mut rt = Runtime::with_config(RuntimeConfig::low_memory()).unwrap();
    let script = rt.load_static_image(APP).unwrap();
    let loaded = rt.memory_report();
    assert_eq!(loaded.ic_bytes, 0);
    assert_eq!(loaded.code.borrowed_instruction_bytes,
               core::mem::size_of_val(APP.instructions));
    drop(loaded);
    let answer = rt.run_script(script).unwrap();
    assert_eq!(answer.as_int32(), Some(42));
}
```

The OXRS metadata carries the same version, fingerprint and unit order
as OXBC. Instruction counts split one typed `&'static [Insn]` into unit
slices. The checksum covers the metadata body, instruction count and each instruction in
order, including its little-endian immediate. Both sections are validated
before installation. The generated code uses typed opcode constructors
without casting file bytes. A compact `.oxc` still takes the copying path.

The firmware loader also borrows Latin-1 keys and string literals directly
from the metadata. It converts UTF-16 text into runtime storage. The
compact loader owns the text it imports so its input can be dropped.

Each runtime keeps its own atom mapping, child IDs, constant pools,
function headers, debug data and inline caches. It resolves image-local
keys on the paths that need them. The instructions themselves can be
shared across runtimes, and the runtime never patches the original slice.
See [read-only instructions](../core/README.md) for low-level access.
The fixed eight-byte instructions may require more Flash than the compact
encoding. Measure the linked sections rather than the size of the generated
Rust file. An ordinary host OS may page read-only data into RAM.
