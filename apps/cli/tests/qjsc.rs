use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

fn qjs_bin() -> &'static str {
    env!("CARGO_BIN_EXE_qjs")
}

fn qjsc_bin() -> &'static str {
    env!("CARGO_BIN_EXE_qjsc")
}

fn temp_dir(name: &str) -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "quickjs-oxide-qjsc-test-{}-{}-{id}",
        std::process::id(),
        name
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp test dir");
    dir
}

fn sibling_bin(name: &str) -> Option<PathBuf> {
    let exe = Path::new(qjs_bin());
    let mut path = exe.parent()?.join(name);
    if cfg!(windows) {
        path.set_extension("exe");
    }
    path.is_file().then_some(path)
}

#[test]
fn qjsc_compiles_js_and_ts_to_oxc_and_matches_qjs() {
    let dir = temp_dir("compile");
    let js_path = dir.join("calc.js");
    let js_oxc = dir.join("calc.oxc");
    std::fs::write(
        &js_path,
        r#"
let sum = 0;
for (let i = 1; i <= 10; i++) sum += i;
print("sum=" + sum, "args=" + scriptArgs.slice(1).join(","));
sum;
"#,
    )
    .unwrap();

    let status = Command::new(qjsc_bin())
        .args(["--strip-source", "-o"])
        .arg(&js_oxc)
        .arg(&js_path)
        .status()
        .expect("run qjsc on js");
    assert!(status.success(), "qjsc failed on js");

    let qjs_out = Command::new(qjs_bin())
        .arg("--print-result")
        .arg(&js_path)
        .args(["alpha", "beta"])
        .output()
        .expect("run qjs on js");
    assert!(qjs_out.status.success());

    let oxc_out = Command::new(qjs_bin())
        .arg("--print-result")
        .arg(&js_oxc)
        .args(["alpha", "beta"])
        .output()
        .expect("run qjs on oxc");
    assert!(oxc_out.status.success());
    assert_eq!(qjs_out.stdout, oxc_out.stdout);
    assert_eq!(
        String::from_utf8_lossy(&oxc_out.stdout),
        "sum=55 args=alpha,beta\n55\n"
    );

    let ts_path = dir.join("particle.ts");
    let ts_oxc = dir.join("particle.oxc");
    std::fs::write(
        &ts_path,
        r#"
interface Vec2 {
    x: number;
    y: number;
}
function step(p: Vec2, dx: number, dy: number): Vec2 {
    return { ...p, x: p.x + dx, y: p.y + dy };
}
let p: Vec2 = { x: 1, y: 2 };
for (let i = 0; i < 5; i++) {
    p = step(p, 2, 3);
}
print(p.x + "," + p.y);
"#,
    )
    .unwrap();

    let status = Command::new(qjsc_bin())
        .args(["-s", "-o"])
        .arg(&ts_oxc)
        .arg(&ts_path)
        .status()
        .expect("run qjsc on ts");
    assert!(status.success(), "qjsc failed on ts");

    let ts_qjs = Command::new(qjs_bin())
        .arg(&ts_path)
        .output()
        .expect("run qjs on ts");
    assert!(ts_qjs.status.success());
    assert_eq!(String::from_utf8_lossy(&ts_qjs.stdout), "11,17\n");

    let ts_oxc_out = Command::new(qjs_bin())
        .arg(&ts_oxc)
        .output()
        .expect("run qjs on ts oxc");
    assert!(ts_oxc_out.status.success());
    assert_eq!(ts_oxc_out.stdout, ts_qjs.stdout);

    if let Some(qjs_rt) = sibling_bin("qjs-rt") {
        let rt_js = Command::new(&qjs_rt)
            .arg("--print-result")
            .arg(&js_oxc)
            .args(["alpha", "beta"])
            .output()
            .expect("run qjs-rt on js oxc");
        assert!(rt_js.status.success());
        assert_eq!(rt_js.stdout, qjs_out.stdout);

        let rt_ts = Command::new(&qjs_rt)
            .arg("--low-memory")
            .arg(&ts_oxc)
            .output()
            .expect("run qjs-rt on ts oxc");
        assert!(rt_ts.status.success());
        assert_eq!(rt_ts.stdout, ts_qjs.stdout);
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn qjsc_exports_snapshots_usable_by_qjs_and_qjs_rt() {
    let dir = temp_dir("snapshot");
    let preload = dir.join("preload.js");
    let snap = dir.join("realm.oxs");
    let app = dir.join("app.js");
    let app_oxc = dir.join("app.oxc");

    std::fs::write(&preload, "globalThis.PRELOADED = 40;").unwrap();
    std::fs::write(&app, "print(PRELOADED + 2);").unwrap();

    let status = Command::new(qjsc_bin())
        .args(["--snapshot", "--strip-source", "-o"])
        .arg(&snap)
        .arg(&preload)
        .status()
        .expect("run qjsc --snapshot");
    assert!(status.success(), "qjsc --snapshot failed");

    let status = Command::new(qjsc_bin())
        .arg("-o")
        .arg(&app_oxc)
        .arg(&app)
        .status()
        .expect("run qjsc on app");
    assert!(status.success());

    let qjs_out = Command::new(qjs_bin())
        .arg("--load-snapshot")
        .arg(&snap)
        .arg(&app_oxc)
        .output()
        .expect("run qjs with snapshot");
    assert!(qjs_out.status.success());
    assert_eq!(String::from_utf8_lossy(&qjs_out.stdout), "42\n");

    if let Some(qjs_rt) = sibling_bin("qjs-rt") {
        let rt_out = Command::new(&qjs_rt)
            .arg("--load-snapshot")
            .arg(&snap)
            .arg(&app_oxc)
            .output()
            .expect("run qjs-rt with snapshot");
        assert!(
            rt_out.status.success(),
            "qjs-rt failed: stdout={} stderr={}",
            String::from_utf8_lossy(&rt_out.stdout),
            String::from_utf8_lossy(&rt_out.stderr)
        );
        assert_eq!(rt_out.stdout, qjs_out.stdout);

        let rt_quit = Command::new(&qjs_rt)
            .arg("--load-snapshot")
            .arg(&snap)
            .arg("-q")
            .output()
            .expect("run qjs-rt --load-snapshot -q");
        assert!(rt_quit.status.success());
    }

    let _ = std::fs::remove_dir_all(&dir);
}
