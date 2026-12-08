#![cfg(feature = "ui")]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

fn qjsc_bin() -> &'static str {
    env!("CARGO_BIN_EXE_qjsc")
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .to_path_buf()
}

fn temp_dir(name: &str) -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "quickjs-oxide-qjsc-ui-test-{}-{}-{id}",
        std::process::id(),
        name
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp test dir");
    dir
}

#[test]
fn qjsc_ui_end_to_end_new_check_build_inspect_test_replay_pack_and_dev() {
    let dir = temp_dir("e2e");
    let proj_dir = dir.join("watch-starter");
    let dist_dir = dir.join("dist");
    let tapes_dir = dir.join("tapes");
    let bundle_pkb = dir.join("watch-starter.pkb");

    // 1. `qjsc ui new --template stopwatch`
    let out = Command::new(qjsc_bin())
        .args(["ui", "new", "--template", "stopwatch"])
        .arg(&proj_dir)
        .output()
        .expect("run qjsc ui new");
    assert!(
        out.status.success(),
        "ui new failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let entry = proj_dir.join("app.tsx");
    assert!(entry.is_file());

    // 2. `qjsc ui check --json`
    let check_out = Command::new(qjsc_bin())
        .args(["ui", "check", "--json"])
        .arg(&entry)
        .output()
        .expect("run qjsc ui check --json");
    assert!(
        check_out.status.success(),
        "ui check failed: stdout={} stderr={}",
        String::from_utf8_lossy(&check_out.stdout),
        String::from_utf8_lossy(&check_out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&check_out.stdout).trim(), "[]");

    // 3. `qjsc ui build -o dist --emit-ts`
    let build_out = Command::new(qjsc_bin())
        .args(["ui", "build", "--emit-ts", "-o"])
        .arg(&dist_dir)
        .arg(&entry)
        .output()
        .expect("run qjsc ui build");
    assert!(
        build_out.status.success(),
        "ui build failed: {}",
        String::from_utf8_lossy(&build_out.stderr)
    );
    assert!(dist_dir.join("app.oxc").is_file());
    assert!(dist_dir.join("styles.bin").is_file());
    assert!(dist_dir.join("manifest.json").is_file());
    assert!(dist_dir.join("build-report.json").is_file());
    assert!(dist_dir.join("generated.debug.ts").is_file());

    // 4. `qjsc ui inspect` on build dir and styles.bin
    let insp_out = Command::new(qjsc_bin())
        .args(["ui", "inspect", "--json"])
        .arg(&dist_dir)
        .output()
        .expect("run qjsc ui inspect");
    assert!(insp_out.status.success());
    let insp_json = String::from_utf8_lossy(&insp_out.stdout);
    assert!(insp_json.contains("\"dcstVersion\":2"), "{insp_json}");

    // 5. `qjsc ui test --frames 20 --save-tape`
    let test_out = Command::new(qjsc_bin())
        .args(["ui", "test", "--frames", "20", "--save-tape"])
        .arg(&tapes_dir)
        .arg(&entry)
        .output()
        .expect("run qjsc ui test");
    assert!(
        test_out.status.success(),
        "ui test failed: stdout={} stderr={}",
        String::from_utf8_lossy(&test_out.stdout),
        String::from_utf8_lossy(&test_out.stderr)
    );
    let tape_file = tapes_dir.join("app.tape");
    assert!(tape_file.is_file());

    // 6. `qjsc ui replay` against compiled dist dir
    let replay_out = Command::new(qjsc_bin())
        .args(["ui", "replay", "--frame", "10", "--app"])
        .arg(&dist_dir)
        .arg(&tape_file)
        .output()
        .expect("run qjsc ui replay");
    assert!(
        replay_out.status.success(),
        "ui replay failed: {}",
        String::from_utf8_lossy(&replay_out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&replay_out.stdout).contains("verified 10 frame(s) identically")
    );

    // 7. `qjsc ui pack` + `qjsc ui inspect <bundle.pkb>`
    let pack_out = Command::new(qjsc_bin())
        .args(["ui", "pack", "-o"])
        .arg(&bundle_pkb)
        .arg(&dist_dir)
        .output()
        .expect("run qjsc ui pack");
    assert!(
        pack_out.status.success(),
        "ui pack failed: {}",
        String::from_utf8_lossy(&pack_out.stderr)
    );
    assert!(bundle_pkb.is_file());

    let pkb_insp = Command::new(qjsc_bin())
        .args(["ui", "inspect"])
        .arg(&bundle_pkb)
        .output()
        .expect("run qjsc ui inspect .pkb");
    assert!(pkb_insp.status.success());
    let pkb_txt = String::from_utf8_lossy(&pkb_insp.stdout);
    assert!(pkb_txt.contains("PKBD v1 bundle"), "{pkb_txt}");
    assert!(pkb_txt.contains("QJBC v1"), "{pkb_txt}");
    assert!(pkb_txt.contains("ui:styles -> DCST v2"), "{pkb_txt}");

    // 8. `qjsc ui dev --once` (hot-reload preserving encoded Model)
    let dev_out = Command::new(qjsc_bin())
        .args(["ui", "dev", "--once", "--frames", "4"])
        .arg(&entry)
        .output()
        .expect("run qjsc ui dev --once");
    assert!(
        dev_out.status.success(),
        "ui dev --once failed: stdout={} stderr={}",
        String::from_utf8_lossy(&dev_out.stdout),
        String::from_utf8_lossy(&dev_out.stderr)
    );
    assert!(String::from_utf8_lossy(&dev_out.stdout).contains("restored_model=true"));

    // 9. Negative check: module-level `let` triggers PUI701 with non-zero exit
    let bad_dir = dir.join("bad");
    std::fs::create_dir_all(&bad_dir).unwrap();
    let bad_entry = bad_dir.join("bad.tsx");
    std::fs::write(
        &bad_entry,
        r#"
import { defineApp, type Focus, View, Text } from "perceus-ui";
let illegalGlobal = 1;
interface Model { n: number }
const init = (): Model => ({ n: 0 });
function App(m: Focus<Model>) { return <View><Text>{`${m.n}`}</Text></View>; }
export default defineApp({ init, view: App });
"#,
    )
    .unwrap();
    let bad_out = Command::new(qjsc_bin())
        .args(["ui", "check", "--json"])
        .arg(&bad_entry)
        .output()
        .expect("run qjsc ui check on bad.tsx");
    assert!(!bad_out.status.success());
    assert!(String::from_utf8_lossy(&bad_out.stdout).contains("\"PUI701\""));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn qjsc_ui_compiles_and_verifies_counter_tutorial() {
    let root = repo_root();
    let counter = root.join("examples/perceus-ui/tutorials/01-counter.tsx");
    let out = Command::new(qjsc_bin())
        .args(["ui", "test", "--frames", "12"])
        .arg(&counter)
        .output()
        .expect("run qjsc ui test on 01-counter.tsx");
    assert!(
        out.status.success(),
        "01-counter.tsx ui test failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
