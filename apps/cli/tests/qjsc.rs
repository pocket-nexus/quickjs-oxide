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

#[test]
fn qjsc_and_qjs_perceus_ui_end_to_end_and_error_cases() {
    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root");
    let runtime_index = workspace_root.join("packages/perceus-ui/src/index.ts");
    if !runtime_index.is_file() {
        // `cargo package` verification builds outside the workspace tree without `packages/`.
        return;
    }

    let dir = temp_dir("perceus-ui");
    let badge_tsx = dir.join("badge.tsx");
    let app_tsx = dir.join("app.tsx");
    std::fs::write(
        &badge_tsx,
        r#"
import { View, Text, type Focus } from "perceus-ui";

export interface CounterSlice {
  count: number;
}

export function CounterBadge(c: Focus<CounterSlice>) {
  return (
    <View class="p-2 bg-[#112233]">
      <Text>{`CNT:${c.count}`}</Text>
    </View>
  );
}
"#,
    )
    .unwrap();
    std::fs::write(
        &app_tsx,
        r#"
import {
  View,
  $focus,
  $tx,
  createTreeMockHost,
  mountElmApp,
  PROP_VALUE,
  type Focus,
} from "perceus-ui";
import { CounterBadge, type CounterSlice } from "./badge";

interface RootState {
  counter: CounterSlice;
}

function RootView(s: Focus<RootState>) {
  return (
    <View value={77} onPress={$tx(s, (d) => { d.counter.count += 3; })}>
      <CounterBadge c={$focus(s.counter)} />
    </View>
  );
}

const host = createTreeMockHost(false);
const app = mountElmApp<RootState>({
  init: () => ({ counter: { count: 4 } }),
  view: RootView,
  host,
});
let btn = 0;
host.nodes.forEach((n) => {
  if (n.alive && n.props[PROP_VALUE] === 77) btn = n.id;
});
app.press(btn);
let outText = "";
host.nodes.forEach((n) => {
  if (n.alive && n.text.startsWith("CNT:")) outText = n.text;
});
app.dispose();
print(outText);
"#,
    )
    .unwrap();

    // 1. Direct `qjs` execution on external `.tsx` with `--ui-runtime=`
    let qjs_direct = Command::new(qjs_bin())
        .arg(format!("--ui-runtime={}", runtime_index.display()))
        .arg(&app_tsx)
        .output()
        .expect("run qjs on tsx");
    assert!(
        qjs_direct.status.success(),
        "qjs on tsx failed: stderr={}",
        String::from_utf8_lossy(&qjs_direct.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&qjs_direct.stdout), "CNT:7\n");

    // 2. `qjsc --ui` with `--emit-styles=`, `--emit-ts=`, `--style-base=`, `--perceus-report`
    let app_oxc = dir.join("app.oxc");
    let styles_json = dir.join("styles.json");
    let emitted_ts = dir.join("emitted.ts");
    let qjsc_out = Command::new(qjsc_bin())
        .args([
            "--ui",
            "--ui-target=generic",
            "--style-base=200",
            "--perceus-report",
        ])
        .arg(format!("--ui-runtime={}", runtime_index.display()))
        .arg(format!("--emit-styles={}", styles_json.display()))
        .arg(format!("--emit-ts={}", emitted_ts.display()))
        .arg(format!("--output={}", app_oxc.display()))
        .arg(&app_tsx)
        .output()
        .expect("run qjsc --ui");
    assert!(
        qjsc_out.status.success(),
        "qjsc --ui failed: stderr={}",
        String::from_utf8_lossy(&qjsc_out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&qjsc_out.stderr).contains("perceus-report:"),
        "expected --perceus-report output on stderr"
    );
    let styles_content = std::fs::read_to_string(&styles_json).expect("read styles.json");
    assert!(styles_content.contains("\"p-2 bg-[#112233]\": 200"));
    assert!(
        std::fs::read_to_string(&emitted_ts)
            .unwrap()
            .contains("CounterBadge")
    );

    let oxc_run = Command::new(qjs_bin())
        .arg(&app_oxc)
        .output()
        .expect("run qjs on compiled UI oxc");
    assert!(oxc_run.status.success());
    assert_eq!(String::from_utf8_lossy(&oxc_run.stdout), "CNT:7\n");

    // 3. `qjsc --ui --strip-types --bundle-only` produces plain JS runnable without `--typescript`
    let stripped_js = dir.join("stripped.js");
    let strip_status = Command::new(qjsc_bin())
        .args(["--ui", "--strip-types", "--bundle-only"])
        .arg(format!("--ui-runtime={}", runtime_index.display()))
        .arg(format!("--emit-ts={}", stripped_js.display()))
        .arg(&app_tsx)
        .status()
        .expect("run qjsc --strip-types --bundle-only");
    assert!(strip_status.success());
    let plain_js_run = Command::new(qjs_bin())
        .arg(&stripped_js)
        .output()
        .expect("run qjs on stripped plain JS");
    assert!(
        plain_js_run.status.success(),
        "plain JS run failed: stderr={}",
        String::from_utf8_lossy(&plain_js_run.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&plain_js_run.stdout), "CNT:7\n");

    // 4. `qjsc --snapshot --ui` on precompiled binary `.oxc` skips UI text bundling cleanly
    let snap_oxs = dir.join("ui.oxs");
    let snap_out = Command::new(qjsc_bin())
        .args(["--snapshot", "--ui", "-o"])
        .arg(&snap_oxs)
        .arg(&app_oxc)
        .output()
        .expect("run qjsc --snapshot --ui on oxc");
    assert!(
        snap_out.status.success(),
        "snapshot on .oxc failed: stderr={}",
        String::from_utf8_lossy(&snap_out.stderr)
    );

    // 5. CLI validation error cases
    let bad_combo = Command::new(qjsc_bin())
        .args(["--bundle-only", "--snapshot", "-o"])
        .arg(dir.join("x.oxs"))
        .arg(&app_tsx)
        .output()
        .expect("run invalid combo");
    assert!(!bad_combo.status.success());
    assert!(
        String::from_utf8_lossy(&bad_combo.stderr).contains("--bundle-only"),
        "expected --bundle-only error"
    );

    let bad_bundle_only = Command::new(qjsc_bin())
        .args(["--bundle-only"])
        .arg(&app_tsx)
        .output()
        .expect("run bundle-only without emit");
    assert!(!bad_bundle_only.status.success());
    assert!(
        String::from_utf8_lossy(&bad_bundle_only.stderr).contains("--emit-ts"),
        "expected --emit-ts requirement error"
    );

    let bad_target = Command::new(qjsc_bin())
        .args(["--ui-target=bogus"])
        .arg(&app_tsx)
        .output()
        .expect("run invalid ui-target");
    assert!(!bad_target.status.success());
    assert!(
        String::from_utf8_lossy(&bad_target.stderr).contains("unknown --ui-target"),
        "expected unknown --ui-target error"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
