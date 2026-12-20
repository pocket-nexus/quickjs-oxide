use quickjs_oxide::engine::api::image::compile_script_image;
use std::{fs, process::Command};

#[test]
fn exports_without_running_and_preserves_input_and_previous_artifact_on_error() {
    let dir = std::env::temp_dir().join(format!("oxide-qjsc-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let js = dir.join("app.js");
    let out = dir.join("app.oxc");
    let source = b"throw new Error('never run here')";
    fs::write(&js, source).unwrap();
    let compiler = || Command::new(env!("CARGO_BIN_EXE_qjsc"));
    let compiled = compiler().arg(&js).output().unwrap();
    assert!(compiled.status.success(), "{compiled:?}");
    assert!(compiled.stdout.is_empty());
    let image = fs::read(&out).unwrap();
    assert_eq!(
        image,
        compile_script_image(source, js.to_str().unwrap()).unwrap()
    );
    let same = compiler().arg("-o").arg(&js).arg(&js).output().unwrap();
    assert!(!same.status.success());
    assert_eq!(fs::read(&js).unwrap(), source);

    fs::write(&js, "export const answer=42").unwrap();
    let failed = compiler().arg("-o").arg(&out).arg(&js).output().unwrap();
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("app.js"));
    assert_eq!(image, fs::read(&out).unwrap());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn rust_output_encodes_guest_source_as_data_and_has_its_own_extension() {
    let dir = std::env::temp_dir().join(format!("oxide-rust-image-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let js = dir.join("guest.js");
    fs::write(
        &js,
        r#"'untrusted_guest_text'; function f() { return 42 } f()"#,
    )
    .unwrap();
    let compiled = Command::new(env!("CARGO_BIN_EXE_qjsc"))
        .arg("--rust")
        .arg(&js)
        .output()
        .unwrap();
    assert!(compiled.status.success(), "{compiled:?}");
    let image = fs::read_to_string(dir.join("guest.oxc.rs")).unwrap();
    assert!(image.contains("::oxide_core::bytecode::image::StaticImage"));
    assert!(image.contains("I::new(O::Return,"));
    assert!(!image.contains("untrusted_guest_text"));
    assert!(!dir.join("guest.oxc").exists());
    fs::remove_dir_all(dir).unwrap();
}
