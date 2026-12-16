use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    let mut runtime = oxide_core::Runtime::new(oxide_core::RuntimeOptions::default())
        .expect("failed to initialize initial JS realm for ROM generation");
    let source = oxide_core::rom::export_rom_rust(&mut runtime, "REALM")
        .expect("failed to export initial JS realm to ROM Rust source");
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR must be set"));
    let out_path = out_dir.join("rom_realm.rs");
    fs::write(&out_path, source).expect("failed to write generated rom_realm.rs");
}
