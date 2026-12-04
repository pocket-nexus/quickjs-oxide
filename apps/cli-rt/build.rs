//! Links `qjs-rt` with `qjs-rt.order` first in `.text`: the functions that
//! snapshot restore, `.oxc` image loading, and the VM dispatch loop execute
//! (`scripts/release/gen-symbol-order.py` writes the file). Placed together,
//! they touch few of the kernel's fault-around windows over the binary's file
//! pages. A name the binary no longer defines is ignored, so a stale file
//! orders less and never breaks the link. The names are the mangled names of
//! an `x86_64-unknown-linux-gnu` build, so the file is passed on that target
//! only.

use std::env;
use std::path::Path;

fn main() {
    let order = Path::new(&env::var("CARGO_MANIFEST_DIR").unwrap()).join("qjs-rt.order");
    let layout = order.with_file_name("qjs-layout.ld");
    println!("cargo:rerun-if-changed={}", order.display());
    println!("cargo:rerun-if-changed={}", layout.display());
    println!("cargo:rerun-if-env-changed=CARGO_ENCODED_RUSTFLAGS");
    let flags = env::var("CARGO_ENCODED_RUSTFLAGS").unwrap_or_default();
    if env::var("TARGET").unwrap() != "x86_64-unknown-linux-gnu"
        || env::var_os("RUSTC_LINKER").is_some()
        || flags.contains("linker")
        || flags.contains("fuse-ld")
    {
        return;
    }
    println!(
        "cargo:rustc-link-arg-bin=qjs-rt=-Wl,--symbol-ordering-file={}",
        order.display()
    );
    println!("cargo:rustc-link-arg-bin=qjs-rt=-Wl,--no-warn-symbol-ordering");
    println!(
        "cargo:rustc-link-arg-bin=qjs-rt=-Wl,--script={}",
        layout.display()
    );
}
