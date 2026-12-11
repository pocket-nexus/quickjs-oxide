use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

fn qjs_rt_bin() -> &'static str {
    env!("CARGO_BIN_EXE_qjs-rt")
}

fn sibling_bin(name: &str) -> Option<PathBuf> {
    let exe = Path::new(qjs_rt_bin());
    let mut path = exe.parent()?.join(name);
    if cfg!(windows) {
        path.set_extension("exe");
    }
    path.is_file().then_some(path)
}

fn temp_dir(name: &str) -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "quickjs-oxide-rt-test-{}-{}-{id}",
        std::process::id(),
        name
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp test dir");
    dir
}

#[test]
fn qjs_rt_basic_flags_and_rejections() {
    let out = Command::new(qjs_rt_bin())
        .arg("-v")
        .output()
        .expect("run qjs-rt -v");
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("quickjs-oxide-rt"));

    let out = Command::new(qjs_rt_bin())
        .args(["--low-memory", "-q", "--gc-stats", "--memory-report"])
        .output()
        .expect("run qjs-rt -q");
    assert!(out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("gc:"),
        "expected gc stats in stderr: {stderr}"
    );

    // Plain JS source must be rejected cleanly with exit code 1.
    let dir = temp_dir("reject-source");
    let js_path = dir.join("plain.js");
    std::fs::write(&js_path, "print('should not compile');").unwrap();
    let out = Command::new(qjs_rt_bin())
        .arg(&js_path)
        .output()
        .expect("run qjs-rt on source");
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("expected a precompiled .oxc code image"),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Truncated/corrupted OXBC magic must also fail cleanly.
    let bad_oxc = dir.join("bad.oxc");
    std::fs::write(&bad_oxc, b"OXBCtruncated").unwrap();
    let out = Command::new(qjs_rt_bin())
        .arg(&bad_oxc)
        .output()
        .expect("run qjs-rt on bad oxc");
    assert_eq!(out.status.code(), Some(1));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn qjs_rt_rejects_dynamic_eval_and_reports_unhandled_rejections() {
    let Some(qjsc) = sibling_bin("qjsc") else {
        return;
    };
    let dir = temp_dir("eval-and-rejection");

    // 1. Dynamic eval() must throw because no compiler is attached.
    let eval_js = dir.join("eval.js");
    let eval_oxc = dir.join("eval.oxc");
    std::fs::write(&eval_js, "eval('1 + 1');").unwrap();
    let status = Command::new(&qjsc)
        .arg("-o")
        .arg(&eval_oxc)
        .arg(&eval_js)
        .status()
        .expect("compile eval.js");
    assert!(status.success());

    let out = Command::new(qjs_rt_bin())
        .arg(&eval_oxc)
        .output()
        .expect("run eval.oxc on qjs-rt");
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.is_empty(),
        "expected runtime error message for eval() in qjs-rt"
    );

    // 2. Unhandled promise rejection reports to stderr and exits 1.
    let rej_js = dir.join("rej.js");
    let rej_oxc = dir.join("rej.oxc");
    std::fs::write(&rej_js, "Promise.reject('boom');").unwrap();
    let status = Command::new(&qjsc)
        .arg("-o")
        .arg(&rej_oxc)
        .arg(&rej_js)
        .status()
        .expect("compile rej.js");
    assert!(status.success());

    let out = Command::new(qjs_rt_bin())
        .arg(&rej_oxc)
        .output()
        .expect("run rej.oxc on qjs-rt");
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("Possibly unhandled promise rejection: \"boom\""),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let out_ignored = Command::new(qjs_rt_bin())
        .arg("--no-unhandled-rejection")
        .arg(&rej_oxc)
        .output()
        .expect("run rej.oxc with --no-unhandled-rejection");
    assert!(out_ignored.status.success());

    let _ = std::fs::remove_dir_all(&dir);
}
