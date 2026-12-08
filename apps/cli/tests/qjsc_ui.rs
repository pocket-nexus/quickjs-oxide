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

#[test]
fn qjsc_ui_d17_permissive_vs_strict_defaults_and_pack_guard() {
    let dir = temp_dir("d17-modes");
    let entry = dir.join("app.tsx");
    // Uses `m.items.map(...)` in view -> `PUI310` (`UiRuleClass::Speed`):
    // valid on Reference Backend in permissive mode (`check`, `test`, `dev`, `build --no-strict`),
    // rejected in strict mode (`check --strict`, `build`, `test --strict`), and refused by `pack` without `--dev`.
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

    // 1. `qjsc ui check` is permissive by default -> exit 0, reports speed finding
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
        "expected PUI310 speed finding: {}",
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
        "strict check must fail on speed finding"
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
        "default strict build must fail on speed finding"
    );

    // 4. `qjsc ui build --no-strict` -> exit 0, compiles with Reference Backend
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
            && build_dev_stdout.contains("backend=reference"),
        "unexpected build banner: {build_dev_stdout}"
    );

    // 5. `qjsc ui pack` refuses a permissive build without `--dev`, and succeeds with `--dev`
    let dev_pkb = dir.join("dev.pkb");
    let pack_refused = Command::new(qjsc_bin())
        .args(["ui", "pack", "-o"])
        .arg(&dev_pkb)
        .arg(&dist_dev)
        .output()
        .expect("run qjsc ui pack without --dev");
    assert!(
        !pack_refused.status.success(),
        "pack without --dev must refuse permissive build"
    );
    assert!(
        String::from_utf8_lossy(&pack_refused.stderr).contains("without `--dev`"),
        "expected `--dev` refusal message: {}",
        String::from_utf8_lossy(&pack_refused.stderr)
    );

    let pack_allowed = Command::new(qjsc_bin())
        .args(["ui", "pack", "--dev", "-o"])
        .arg(&dev_pkb)
        .arg(&dist_dev)
        .output()
        .expect("run qjsc ui pack --dev");
    assert!(
        pack_allowed.status.success(),
        "pack --dev failed: {}",
        String::from_utf8_lossy(&pack_allowed.stderr)
    );
    assert!(dev_pkb.is_file());

    // 6. `qjsc ui test` is permissive by default (succeeds), while `--strict` fails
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
        "strict ui test must fail on speed finding"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn qjsc_ui_print_ir_and_layer7_impure_plain_helper_failure_tape() {
    let dir = temp_dir("ir-and-layer7");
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
        ir_stdout.contains("Perceus-UI v1 Direct IR Bundle") && ir_stdout.contains("backend: optimized"),
        "missing IR header in --print-ir output: {ir_stdout}"
    );

    // 2. Impure `*.plain.ts` helper calling `Math.random()` is caught by automatic Layer 7 replay
    //    and writes a `<stem>.fail.tape` reproduction artifact!
    let plain_helper = dir.join("rng.plain.ts");
    std::fs::write(
        &plain_helper,
        r#"
export function badEntropy(): number {
  return Math.floor(Math.random() * 1000000);
}
"#,
    )
    .unwrap();
    let impure_entry = dir.join("impure.tsx");
    std::fs::write(
        &impure_entry,
        r#"
import { defineApp, pack, type Focus, View, Text } from "perceus-ui";
import { badEntropy } from "./rng.plain";

interface Model {
  token: number;
}

export const init = (): Model => ({ token: pack<number>(badEntropy()) });

function App(m: Focus<Model>) {
  return (
    <View class="p-4 bg-slate-950">
      <Text class="text-white">{`${m.token}`}</Text>
    </View>
  );
}

export default defineApp({ init, view: App });
"#,
    )
    .unwrap();

    let tapes_dir = dir.join("fail-tapes");
    let impure_test = Command::new(qjsc_bin())
        .args(["ui", "test", "--strict", "--frames", "4", "--save-tape"])
        .arg(&tapes_dir)
        .arg(&impure_entry)
        .output()
        .expect("run qjsc ui test on impure.tsx");
    assert!(
        !impure_test.status.success(),
        "impure *.plain.ts helper must fail Layer 7 self-replay"
    );
    let impure_stderr = String::from_utf8_lossy(&impure_test.stderr);
    assert!(
        impure_stderr.contains("failure tape:"),
        "expected failure tape path in stderr: {impure_stderr}"
    );
    let fail_tape = tapes_dir.join("impure.fail.tape");
    assert!(fail_tape.is_file(), "missing {}", fail_tape.display());
    let fail_tape_txt = std::fs::read_to_string(&fail_tape).unwrap();
    assert!(fail_tape_txt.starts_with("PUI_TAPE v1"), "{fail_tape_txt}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn qjsc_ui_dev_devtools_channels_time_travel_push_and_schema_migrate() {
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

    // 1. CLI `qjsc ui dev --once --frames 4 --devtools-jsonl ... --time-travel 2 --push sim:...`
    let jsonl_path = dir.join("devtools.jsonl");
    let sim_dir = dir.join("sim-out");
    let dev_out = Command::new(qjsc_bin())
        .args(["ui", "dev", "--once", "--frames", "4", "--devtools-jsonl"])
        .arg(&jsonl_path)
        .args(["--time-travel", "2", "--push"])
        .arg(format!("sim:{}", sim_dir.display()))
        .arg(&v1_entry)
        .output()
        .expect("run qjsc ui dev with devtools, time-travel, and push");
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
    assert!(
        dev_stdout.contains("qjsc ui dev [time-travel]: frame=#2"),
        "{dev_stdout}"
    );
    assert!(
        dev_stdout.contains("qjsc ui dev [push]: sim:"),
        "{dev_stdout}"
    );

    assert!(sim_dir.join("app.pkb").is_file());
    assert!(sim_dir.join("app.oxc").is_file());
    assert!(sim_dir.join("styles.bin").is_file());
    assert!(sim_dir.join("hot-reload.json").is_file());

    let jsonl = std::fs::read_to_string(&jsonl_path).expect("read devtools.jsonl");
    assert!(jsonl.contains("\"channel\":\"messages\""), "{jsonl}");
    assert!(jsonl.contains("\"dirtyBits\":"), "{jsonl}");
    assert!(jsonl.contains("\"channel\":\"frame_cost\""), "{jsonl}");
    assert!(jsonl.contains("\"instructions\":"), "{jsonl}");
    assert!(jsonl.contains("\"channel\":\"model\""), "{jsonl}");
    assert!(jsonl.contains("\"channel\":\"time_travel\""), "{jsonl}");

    // 2. Schema evolution across hot-reload:
    //    (a) `v1` (`schema: 1`) -> `v2` (`schema: 2`) WITH `migrate`: migrates old data cleanly!
    //    (b) `v1` (`schema: 1`) -> `v2` (`schema: 2`) WITHOUT `migrate`: falls back to `init()` cleanly!
    let v1_built = build_ui_entry(&v1_entry, &UiBuildOptions::default()).expect("compile v1");
    let c1 = dev_reload_cycle_detailed(
        &v1_built.oxc_bytes,
        Some(&v1_built.styles_bin),
        None,
        None,
        3,
        false,
    )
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
        Some(&v2_mig_built.styles_bin),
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
    assert_eq!(
        c2_mig.encoded_model,
        "{\"tag\":\"migrated\",\"total\":106}"
    );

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
        Some(&v2_nomig_built.styles_bin),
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
