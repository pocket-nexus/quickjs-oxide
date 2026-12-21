use quickjs_oxide::engine::api::image::compile_script_image;
use std::{
    fs,
    process::{Command, Output},
};

fn run(case: &str, bytes: &[u8], options: &[&str]) -> Output {
    let path =
        std::env::temp_dir().join(format!("oxide-runtime-{}-{case}.oxc", std::process::id()));
    fs::write(&path, bytes).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_qjs-rt"))
        .args(options)
        .arg(&path)
        .arg("guest arg")
        .output()
        .unwrap();
    fs::remove_file(path).unwrap();
    output
}

#[test]
fn jobs_and_args_precede_completion() {
    let image = compile_script_image(
        br#"
        print(scriptArgs[1]);
        Promise.resolve(40).then(x => print(x + 1));
        42;
    "#,
        "args.js",
    )
    .unwrap();
    let out = run(
        "args",
        &image,
        &[
            "--low-memory",
            "--heap-cap-kib",
            "600",
            "--print-result",
            "--memory-report",
        ],
    );
    assert!(out.status.success(), "{out:?}");
    assert_eq!(out.stdout, b"guest arg\n41\n42\n");
    assert!(String::from_utf8_lossy(&out.stderr).contains("heap reserved:"));
}

#[test]
fn low_memory_defers_builtin_methods_before_loading_the_image() {
    let bytes = compile_script_image(b"Math.abs(-42)", "lazy.js").unwrap();
    let out = run(
        "lazy",
        &bytes,
        &["--heap-cap-kib", "128", "--low-memory", "--print-result"],
    );
    assert!(out.status.success(), "{out:?}");
    assert_eq!(out.stdout, b"42\n");
}

#[test]
fn no_fallback_on_source_or_damage() {
    let mut image = compile_script_image(b"print('never ran')", "bad.js").unwrap();
    *image.last_mut().unwrap() ^= 1;
    for (label, bytes) in [("source", b"print(1)".as_slice()), ("checksum", &image[..])] {
        let out = run(label, bytes, &[]);
        assert!(!out.status.success());
        assert!(out.stdout.is_empty());
        assert!(String::from_utf8_lossy(&out.stderr).contains("qjsc"));
    }
}

#[test]
fn exceptions_rejections_and_caps_fail_distinctly() {
    for (case, source, msg, options) in [
        ("throw", "throw new Error('boom')", "Error: boom", &[][..]),
        (
            "dynamic",
            "eval('42')",
            "InternalError: unsupported: eval",
            &[],
        ),
        (
            "reject",
            "Promise.reject('boom')",
            "unhandled promise rejection",
            &[],
        ),
        (
            "cap",
            "print('never')",
            "InternalError: out of memory",
            &["--heap-cap-kib", "1"][..],
        ),
    ] {
        let image = compile_script_image(source.as_bytes(), "failure.js").unwrap();
        let out = run(case, &image, options);
        assert!(!out.status.success());
        assert!(out.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(msg),
            "{case} {out:?}"
        );
    }
}
