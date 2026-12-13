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
fn blank_starter_mounts_on_both_backends() {
    let dir = temp_dir("blank");
    for args in [vec!["ui", "new"], vec!["ui", "test", "--strict"]] {
        let out = Command::new(qjsc_bin())
            .args(&args)
            .arg(&dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn ui_new_refuses_overwrite_without_force() {
    let dir = temp_dir("no-overwrite");
    let first = Command::new(qjsc_bin())
        .args(["ui", "new"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(first.status.success());

    let app_path = dir.join("app.tsx");
    std::fs::write(&app_path, "// user custom app\n").unwrap();

    // Without `--force`, `ui new` must fail and preserve existing `app.tsx`.
    let second = Command::new(qjsc_bin())
        .args(["ui", "new"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(
        !second.status.success(),
        "expected ui new to refuse overwriting existing app.tsx"
    );
    let stderr = String::from_utf8_lossy(&second.stderr);
    assert!(
        stderr.contains("refusing to overwrite") && stderr.contains("--force"),
        "unexpected stderr: {stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(&app_path).unwrap(),
        "// user custom app\n"
    );

    // With `--force`, `ui new` overwrites cleanly.
    let forced = Command::new(qjsc_bin())
        .args(["ui", "new", "--force"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(
        forced.status.success(),
        "ui new --force failed: {}",
        String::from_utf8_lossy(&forced.stderr)
    );
    assert!(
        std::fs::read_to_string(&app_path)
            .unwrap()
            .contains("defineApp")
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn smoke_reports_transient_hidden_state_before_reset() {
    use quickjs_oxide::engine::api::ui::{
        UiBuildOptions, build_ui_entry, build_ui_reference_entry, run_headless_oxc_smoke,
    };

    // Deliberately different images keep this test independent of compiler bugs.
    // A writes a hidden value, B resets it before the final frame.
    let dir = temp_dir("transient");
    let entry = dir.join("app.tsx");
    let source = r#"
import {defineApp, tx, buffer, Text, type Sub, type Draft, type Focus} from "perceus-ui";
interface Model { n: number }
const buf = buffer(Float32Array, 1);
function init(): Model { return {n: 0}; }
const write = tx((m: Draft<Model>) => { m.n = 1; buf[0] = 1; });
const reset = tx((m: Draft<Model>) => { m.n = 0; buf[0] = 0; });
function subscriptions(m: Focus<Model>, sub: Sub) {
    sub.button("A", () => write(m));
    sub.button("B", () => reset(m));
}
function App(m: Focus<Model>) { return <Text>constant</Text>; }
export default defineApp({init, view: App, subscriptions});
"#;
    let opts = UiBuildOptions::default();
    std::fs::write(&entry, source).unwrap();
    let opt = build_ui_entry(&entry, &opts).unwrap();
    for (target, detail) in [
        ("m.n", r#"ref_model={"n":2}"#),
        ("buf[0]", "ref_workspaces=[[2]]"),
    ] {
        let other = source.replace(&format!("{target} = 1"), &format!("{target} = 2"));
        std::fs::write(&entry, other).unwrap();
        let reference = build_ui_reference_entry(&entry, &opts).unwrap();
        let compare = |frames| {
            run_headless_oxc_smoke(&opt.oxc_bytes, None, Some(&reference.oxc_bytes), frames)
        };
        compare(2).unwrap();
        let err = compare(8).unwrap_err();
        assert!(err.contains("tick 3") && err.contains(detail), "{err}");
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn qjsc_ui_end_to_end_new_check_build_inspect_test_and_dev() {
    let dir = temp_dir("e2e");
    let proj_dir = dir.join("watch-starter");
    let dist_dir = dir.join("dist");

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

    // 3. `qjsc ui build -o dist --emit-ts` -> emits `app.oxc` + `styles.json` (D11 boundary)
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
    assert!(dist_dir.join("styles.json").is_file());
    assert!(!dist_dir.join("styles.bin").exists());
    assert!(dist_dir.join("manifest.json").is_file());
    assert!(dist_dir.join("build-report.json").is_file());
    assert!(dist_dir.join("generated.debug.ts").is_file());

    // 4. `qjsc ui inspect` on build dir and `styles.json`
    let insp_out = Command::new(qjsc_bin())
        .args(["ui", "inspect", "--json"])
        .arg(&dist_dir)
        .output()
        .expect("run qjsc ui inspect");
    assert!(insp_out.status.success());
    let insp_json = String::from_utf8_lossy(&insp_out.stdout);
    assert!(insp_json.contains("\"stylesJsonVersion\":1"), "{insp_json}");

    let styles_insp = Command::new(qjsc_bin())
        .args(["ui", "inspect", "--json"])
        .arg(dist_dir.join("styles.json"))
        .output()
        .expect("run qjsc ui inspect styles.json");
    assert!(styles_insp.status.success());
    let styles_insp_json = String::from_utf8_lossy(&styles_insp.stdout);
    assert!(
        styles_insp_json.contains("\"version\":1"),
        "{styles_insp_json}"
    );

    // 5. `qjsc ui test --frames 20`
    let test_out = Command::new(qjsc_bin())
        .args(["ui", "test", "--frames", "20"])
        .arg(&entry)
        .output()
        .expect("run qjsc ui test");
    assert!(
        test_out.status.success(),
        "ui test failed: stdout={} stderr={}",
        String::from_utf8_lossy(&test_out.stdout),
        String::from_utf8_lossy(&test_out.stderr)
    );

    // 6. `qjsc ui dev --once` (hot-reload preserving encoded Model)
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

    // 7. Negative check: interface built as values (`items.map(...)` returning JSX) triggers `PUI330` error
    let bad_dir = dir.join("bad");
    std::fs::create_dir_all(&bad_dir).unwrap();
    let bad_entry = bad_dir.join("bad.tsx");
    std::fs::write(
        &bad_entry,
        r#"
import { defineApp, type Focus, View, Text } from "perceus-ui";
interface Item { id: string; label: string }
interface Model { items: Item[] }
const init = (): Model => ({ items: [{ id: "1", label: "a" }] });
function App(m: Focus<Model>) {
  return <View>{m.items.map((it) => <Text>{it.label}</Text>)}</View>;
}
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
    let bad_json = String::from_utf8_lossy(&bad_out.stdout);
    assert!(bad_json.contains("\"PUI330\""), "{bad_json}");
    assert!(bad_json.contains("\"kind\":\"error\""), "{bad_json}");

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

#[test]
fn qjsc_ui_d17_permissive_vs_strict_single_compiled_backend() {
    let dir = temp_dir("d17-modes");
    let entry = dir.join("app.tsx");
    // Uses `m.items.map(...)` (non-JSX value array) in view -> `PUI310` (`kind=finding`):
    // allowed in permissive mode (`check`, `test`, `dev`, `build --no-strict`),
    // rejected in strict mode (`check --strict`, `build`, `test --strict`),
    // and ALWAYS compiled through the single compiled backend (never a second renderer!).
    std::fs::write(
        &entry,
        r#"
import { defineApp, tx, type Draft, type Focus, View, Text } from "perceus-ui";

interface Model {
  items: number[];
}

export const init = (): Model => ({ items: [1, 2, 3] });

export const pushNext = tx((m: Draft<Model>) => {
  m.items.push(m.items.length + 1);
});

function App(m: Focus<Model>) {
  const labels = m.items.map((n) => `#${n}`);
  return (
    <View class="flex flex-col p-4 bg-slate-950 gap-2" onPress={() => pushNext(m)}>
      <Text class="text-emerald-400">{labels.join(",")}</Text>
    </View>
  );
}

export default defineApp({ init, view: App });
"#,
    )
    .unwrap();

    // 1. `qjsc ui check` is permissive by default -> exit 0, reports finding
    let check_perm = Command::new(qjsc_bin())
        .args(["ui", "check"])
        .arg(&entry)
        .output()
        .expect("run permissive qjsc ui check");
    assert!(
        check_perm.status.success(),
        "permissive check should succeed: stdout={} stderr={}",
        String::from_utf8_lossy(&check_perm.stdout),
        String::from_utf8_lossy(&check_perm.stderr)
    );
    assert!(
        String::from_utf8_lossy(&check_perm.stdout).contains("mode=permissive"),
        "expected mode=permissive banner: {}",
        String::from_utf8_lossy(&check_perm.stdout)
    );
    assert!(
        String::from_utf8_lossy(&check_perm.stderr).contains("PUI310"),
        "expected PUI310 finding: {}",
        String::from_utf8_lossy(&check_perm.stderr)
    );

    // 2. `qjsc ui check --strict` -> exit 1
    let check_strict = Command::new(qjsc_bin())
        .args(["ui", "check", "--strict"])
        .arg(&entry)
        .output()
        .expect("run strict qjsc ui check");
    assert!(
        !check_strict.status.success(),
        "strict check must fail on finding"
    );

    // 3. `qjsc ui build` is strict by default -> exit 1
    let dist_strict = dir.join("dist-strict");
    let build_strict = Command::new(qjsc_bin())
        .args(["ui", "build", "-o"])
        .arg(&dist_strict)
        .arg(&entry)
        .output()
        .expect("run default strict qjsc ui build");
    assert!(
        !build_strict.status.success(),
        "default strict build must fail on finding"
    );

    // 4. `qjsc ui build --no-strict` -> exit 0, compiles with the single compiled backend
    let dist_dev = dir.join("dist-dev");
    let build_dev = Command::new(qjsc_bin())
        .args(["ui", "build", "--no-strict", "-o"])
        .arg(&dist_dev)
        .arg(&entry)
        .output()
        .expect("run permissive qjsc ui build --no-strict");
    assert!(
        build_dev.status.success(),
        "permissive build --no-strict failed: stdout={} stderr={}",
        String::from_utf8_lossy(&build_dev.stdout),
        String::from_utf8_lossy(&build_dev.stderr)
    );
    let build_dev_stdout = String::from_utf8_lossy(&build_dev.stdout);
    assert!(
        build_dev_stdout.contains("mode=permissive")
            && build_dev_stdout.contains("backend=optimized"),
        "unexpected build banner: {build_dev_stdout}"
    );
    assert!(dist_dev.join("app.oxc").is_file());
    assert!(dist_dev.join("styles.json").is_file());

    // 5. `qjsc ui test` is permissive by default (succeeds), while `--strict` fails
    let test_perm = Command::new(qjsc_bin())
        .args(["ui", "test", "--frames", "6"])
        .arg(&entry)
        .output()
        .expect("run permissive qjsc ui test");
    assert!(
        test_perm.status.success(),
        "permissive ui test failed: stdout={} stderr={}",
        String::from_utf8_lossy(&test_perm.stdout),
        String::from_utf8_lossy(&test_perm.stderr)
    );

    let test_strict = Command::new(qjsc_bin())
        .args(["ui", "test", "--strict", "--frames", "6"])
        .arg(&entry)
        .output()
        .expect("run strict qjsc ui test");
    assert!(
        !test_strict.status.success(),
        "strict ui test must fail on finding"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn qjsc_ui_print_ir_and_optional_style_vocabulary() {
    let dir = temp_dir("ir-and-vocab");
    let root = repo_root();
    let counter = root.join("examples/perceus-ui/tutorials/01-counter.tsx");

    // 1. `qjsc ui build --print-ir` outputs direct IR + Perceus ownership summary
    let ir_dist = dir.join("ir-dist");
    let ir_out = Command::new(qjsc_bin())
        .args(["ui", "build", "--print-ir", "-o"])
        .arg(&ir_dist)
        .arg(&counter)
        .output()
        .expect("run qjsc ui build --print-ir");
    assert!(
        ir_out.status.success(),
        "build --print-ir failed: {}",
        String::from_utf8_lossy(&ir_out.stderr)
    );
    let ir_stdout = String::from_utf8_lossy(&ir_out.stdout);
    assert!(
        ir_stdout.contains("Perceus-UI v1 Direct IR Bundle")
            && ir_stdout.contains("backend: optimized"),
        "missing IR header in --print-ir output: {ir_stdout}"
    );

    // 2. Optional `--style-vocabulary <file>` checks class-name membership at check time (`PUI503`)
    let vocab = dir.join("vocab.txt");
    std::fs::write(&vocab, "p-4\nbg-slate-950\ntext-white\n").unwrap();
    let app = dir.join("vocab_app.tsx");
    std::fs::write(
        &app,
        r#"
import { defineApp, type Focus, View, Text } from "perceus-ui";
interface Model { n: number }
const init = (): Model => ({ n: 0 });
function App(m: Focus<Model>) {
  return (
    <View class="p-4 bg-slate-950">
      <Text class="text-white unknown-cls">{`${m.n}`}</Text>
    </View>
  );
}
export default defineApp({ init, view: App });
"#,
    )
    .unwrap();

    // Without vocabulary: passes check (PocketJS translates/validates class names downstream).
    let no_vocab = Command::new(qjsc_bin())
        .args(["ui", "check"])
        .arg(&app)
        .output()
        .expect("check without vocabulary");
    assert!(no_vocab.status.success());

    // With vocabulary: fails check immediately with `PUI503`.
    let with_vocab = Command::new(qjsc_bin())
        .args(["ui", "check", "--json", "--style-vocabulary"])
        .arg(&vocab)
        .arg(&app)
        .output()
        .expect("check with vocabulary");
    assert!(!with_vocab.status.success());
    let vocab_json = String::from_utf8_lossy(&with_vocab.stdout);
    assert!(vocab_json.contains("\"PUI503\""), "{vocab_json}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn qjsc_ui_dev_devtools_channels_push_and_schema_migrate() {
    use quickjs_oxide::engine::api::ui::{
        UiBuildOptions, build_ui_entry, dev_reload_cycle_detailed, ui_host,
    };

    let dir = temp_dir("dev-migrate");
    let v1_entry = dir.join("app.tsx");
    std::fs::write(
        &v1_entry,
        r#"
import { defineApp, tx, type Draft, type Focus, type Sub, View, Text } from "perceus-ui";

interface Model {
  count: number;
}

export const init = (): Model => ({ count: 0 });

export const bump = tx((m: Draft<Model>) => {
  m.count += 1;
});

function subscriptions(m: Focus<Model>, sub: Sub) {
  sub.button("A", () => bump(m));
}

function App(m: Focus<Model>) {
  return (
    <View class="p-4 bg-slate-950">
      <Text class="text-emerald-400">{`${m.count}`}</Text>
    </View>
  );
}

export default defineApp({ schema: 1, init, view: App, subscriptions });
"#,
    )
    .unwrap();

    // 1. CLI `qjsc ui dev --once --frames 4 --devtools-jsonl ... --push sim:...`
    let jsonl_path = dir.join("devtools.jsonl");
    let sim_dir = dir.join("sim-out");
    let dev_out = Command::new(qjsc_bin())
        .args(["ui", "dev", "--once", "--frames", "4", "--devtools-jsonl"])
        .arg(&jsonl_path)
        .args(["--push"])
        .arg(format!("sim:{}", sim_dir.display()))
        .arg(&v1_entry)
        .output()
        .expect("run qjsc ui dev with devtools and push");
    assert!(
        dev_out.status.success(),
        "ui dev failed: stdout={} stderr={}",
        String::from_utf8_lossy(&dev_out.stdout),
        String::from_utf8_lossy(&dev_out.stderr)
    );
    let dev_stdout = String::from_utf8_lossy(&dev_out.stdout);
    assert!(dev_stdout.contains("reload=fresh_init"), "{dev_stdout}");
    assert!(
        dev_stdout.contains("reload=decoded_same_schema, restored_model=true"),
        "{dev_stdout}"
    );
    assert!(dev_stdout.contains("qjsc ui dev [push]:"), "{dev_stdout}");

    assert!(sim_dir.join("app.oxc").is_file());
    assert!(sim_dir.join("styles.json").is_file());
    assert!(sim_dir.join("hot-reload.json").is_file());
    assert!(!sim_dir.join("app.pkb").exists());
    assert!(!sim_dir.join("styles.bin").exists());

    // Only the 3 revised DevTools channels (`messages`, `frame_cost`, `model`) — no `time_travel`.
    let jsonl = std::fs::read_to_string(&jsonl_path).expect("read devtools.jsonl");
    assert!(jsonl.contains("\"channel\":\"messages\""), "{jsonl}");
    assert!(jsonl.contains("\"dirtyBits\":"), "{jsonl}");
    assert!(jsonl.contains("\"channel\":\"frame_cost\""), "{jsonl}");
    assert!(jsonl.contains("\"instructions\":"), "{jsonl}");
    assert!(jsonl.contains("\"channel\":\"model\""), "{jsonl}");
    assert!(!jsonl.contains("\"channel\":\"time_travel\""), "{jsonl}");

    // 2. Schema evolution across hot-reload:
    //    (a) `v1` (`schema: 1`) -> `v2` (`schema: 2`) WITH `migrate`: migrates old data cleanly!
    //    (b) `v1` (`schema: 1`) -> `v2` (`schema: 2`) WITHOUT `migrate`: falls back to `init()` cleanly!
    let v1_built = build_ui_entry(&v1_entry, &UiBuildOptions::default()).expect("compile v1");
    let c1 = dev_reload_cycle_detailed(&v1_built.oxc_bytes, None, None, None, 3, false)
        .expect("run v1 cycle");
    assert_eq!(c1.disposition, ui_host::ReloadDisposition::FreshInit);
    assert_eq!(c1.encoded_model, "{\"count\":1}");

    let v2_migrate_entry = dir.join("app_v2_migrate.tsx");
    std::fs::write(
        &v2_migrate_entry,
        r#"
import { defineApp, tx, type Draft, type Focus, type Sub, View, Text } from "perceus-ui";

interface Model {
  total: number;
  tag: string;
}

export const init = (): Model => ({ total: 0, tag: "fresh" });

export const bump = tx((m: Draft<Model>) => {
  m.total += 5;
});

function subscriptions(m: Focus<Model>, sub: Sub) {
  sub.button("A", () => bump(m));
}

function App(m: Focus<Model>) {
  return (
    <View class="p-4 bg-slate-950">
      <Text class="text-emerald-400">{`${m.tag}:${m.total}`}</Text>
    </View>
  );
}

export default defineApp({
  schema: 2,
  init,
  view: App,
  subscriptions,
  migrate: (oldVer, old: any): Model => ({
    total: Number(old.count) * 100 + Number(oldVer),
    tag: "migrated",
  }),
});
"#,
    )
    .unwrap();
    let v2_mig_built =
        build_ui_entry(&v2_migrate_entry, &UiBuildOptions::default()).expect("compile v2 migrate");
    let c2_mig = dev_reload_cycle_detailed(
        &v2_mig_built.oxc_bytes,
        None,
        Some(&c1.schema),
        Some(&c1.encoded_model),
        3,
        true,
    )
    .expect("run v2 migrated cycle");
    assert_eq!(
        c2_mig.disposition,
        ui_host::ReloadDisposition::MigratedFromOldSchema
    );
    // Migrated `total` = `1 * 100 + 1 = 101`, then tick 1 button A adds `+ 5` -> `106`!
    assert_eq!(c2_mig.encoded_model, "{\"tag\":\"migrated\",\"total\":106}");

    let v2_nomig_entry = dir.join("app_v2_nomigrate.tsx");
    std::fs::write(
        &v2_nomig_entry,
        r#"
import { defineApp, type Focus, View, Text } from "perceus-ui";

interface Model {
  total: number;
  tag: string;
}

export const init = (): Model => ({ total: 42, tag: "fresh" });

function App(m: Focus<Model>) {
  return (
    <View class="p-4 bg-slate-950">
      <Text class="text-emerald-400">{`${m.tag}:${m.total}`}</Text>
    </View>
  );
}

export default defineApp({ schema: 2, init, view: App });
"#,
    )
    .unwrap();
    let v2_nomig_built =
        build_ui_entry(&v2_nomig_entry, &UiBuildOptions::default()).expect("compile v2 nomigrate");
    let c2_nomig = dev_reload_cycle_detailed(
        &v2_nomig_built.oxc_bytes,
        None,
        Some(&c1.schema),
        Some(&c1.encoded_model),
        2,
        false,
    )
    .expect("run v2 fallback cycle");
    assert_eq!(
        c2_nomig.disposition,
        ui_host::ReloadDisposition::FallbackInitNoMigrate
    );
    assert_eq!(c2_nomig.encoded_model, "{\"tag\":\"fresh\",\"total\":42}");

    let _ = std::fs::remove_dir_all(&dir);
}
