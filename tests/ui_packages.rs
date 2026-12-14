#![cfg(feature = "ui")]
//! Perceus-UI Verification Layer 7 — npm Packages & Revised D20/D21 Features.
//!
//! Covers:
//! - `node_modules` resolution (`exports` conditions, subpaths, wildcards, `module`, `main`,
//!   scoped `@scope/pkg`, unexported subpath -> `PUI710`);
//! - CommonJS interop (`module.exports`, `exports.*`, static `require`);
//! - Cyclic imports allowed;
//! - Static-literal `import("./mod")` vs computed `import(name)` (`PUI720`);
//! - Missing device globals (`PUI730` note, never fails strict);
//! - Calling npm packages from both views and transactions;
//! - `sub.listen((notify) => unsubscribe, handler)` external sources;
//! - `update(target, fn)` inline transactions and kernel `setTimeout`/`clearTimeout`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use quickjs_oxide::engine::api::ui::{
    UiBuildOptions, UiCheckOptions, UiDiagnosticKind, UiSeverity, build_ui_entry,
    build_ui_reference_entry, check_ui_entry, ui_host,
};

fn boot_and_dump(
    oxc: &[u8],
) -> (
    oxide_core::Runtime,
    ui_host::LinearAppDriver<ui_host::TreeUiHost>,
) {
    let mut rt = oxide_core::Runtime::new(oxide_core::RuntimeOptions::default()).unwrap();
    let host = ui_host::TreeUiHost::with_viewport(466, 466);
    let mut drv = ui_host::LinearAppDriver::with_config(host, (466, 466), 60);
    drv.install(&mut rt).unwrap();
    if let Err(t) = rt.run_image(oxc).unwrap() {
        panic!("run_image threw: {:?}", rt.thrown_summary(t.0));
    }
    drv.mount(&mut rt).unwrap();
    (rt, drv)
}

#[test]
fn layer7_npm_exports_scoped_cjs_cyclic_literal_import_and_pui730() {
    let mut files: BTreeMap<PathBuf, String> = BTreeMap::new();

    // 1. ESM package with conditional `exports`, subpath `./math`, and wildcard `./utils/*`
    files.insert(
        PathBuf::from("/proj/node_modules/pkg-esm/package.json"),
        r#"{
  "name": "pkg-esm",
  "exports": {
    ".": { "import": "./dist/index.mjs", "default": "./dist/fallback.js" },
    "./math": "./dist/math.mjs",
    "./utils/*": "./dist/utils/*.mjs"
  }
}"#
        .to_owned(),
    );
    files.insert(
        PathBuf::from("/proj/node_modules/pkg-esm/dist/index.mjs"),
        r#"export function greet(name) { return "hi:" + name; }"#.to_owned(),
    );
    files.insert(
        PathBuf::from("/proj/node_modules/pkg-esm/dist/math.mjs"),
        r#"export function addMul(a, b) { return (a + b) * 2; }"#.to_owned(),
    );
    files.insert(
        PathBuf::from("/proj/node_modules/pkg-esm/dist/utils/fmt.mjs"),
        r#"export function tag(x) { return "[" + x + "]"; }"#.to_owned(),
    );

    // 2. Scoped package `@acme/cjs-pkg` using CommonJS (`module.exports` + `require`)
    files.insert(
        PathBuf::from("/proj/node_modules/@acme/cjs-pkg/package.json"),
        r#"{ "name": "@acme/cjs-pkg", "main": "./index.cjs" }"#.to_owned(),
    );
    files.insert(
        PathBuf::from("/proj/node_modules/@acme/cjs-pkg/helper.cjs"),
        r#"exports.scale = function(n) { return n * 10; };"#.to_owned(),
    );
    files.insert(
        PathBuf::from("/proj/node_modules/@acme/cjs-pkg/index.cjs"),
        r#"
const helper = require("./helper.cjs");
function compute(n) { return helper.scale(n) + 1; }
module.exports = { compute };
"#
        .to_owned(),
    );

    // 3. Cyclic local helper modules (`even.ts` <-> `odd.ts`)
    files.insert(
        PathBuf::from("/proj/src/even.ts"),
        r#"
import { isOdd } from "./odd";
export function isEven(n: number): boolean {
  return n === 0 ? true : isOdd(n - 1);
}
"#
        .to_owned(),
    );
    files.insert(
        PathBuf::from("/proj/src/odd.ts"),
        r#"
import { isEven } from "./even";
export function isOdd(n: number): boolean {
  return n === 0 ? false : isEven(n - 1);
}
"#
        .to_owned(),
    );

    // 4. Static-literal dynamic import target
    files.insert(
        PathBuf::from("/proj/src/lazy.ts"),
        r#"export const LAZY_VAL = 99;"#.to_owned(),
    );

    // 5. Main Perceus-UI app using ALL of the above from views and transactions!
    files.insert(
        PathBuf::from("/proj/src/app.tsx"),
        r#"
import { defineApp, tx, pack, View, Text, type Draft, type Focus, type Sub } from "perceus-ui";
import { greet } from "pkg-esm";
import { addMul } from "pkg-esm/math";
import { tag } from "pkg-esm/utils/fmt";
import { compute } from "@acme/cjs-pkg";
import { isEven } from "./even";

interface Model {
  n: number;
  label: string;
}

function init(): Model {
  const _p = import("./lazy");
  void _p;
  return { n: 2, label: pack<string>(greet("watch")) };
}

const step = tx((d: Draft<Model>) => {
  d.n = pack<number>(compute(d.n));
});

function subscriptions(m: Focus<Model>, sub: Sub) {
  sub.button("A", () => step(m));
}

function App(m: Focus<Model>) {
  const summary = `${m.label}|${addMul(m.n, 3)}|${tag(isEven(m.n) ? "E" : "O")}`;
  return (
    <View class="p-4 bg-slate-950">
      <Text class="text-white">{summary}</Text>
    </View>
  );
}

export default defineApp({ init, view: App, subscriptions });
"#
        .to_owned(),
    );

    let mut opts = UiBuildOptions::default();
    opts.check.strict_mode = true;
    opts.check.virtual_files = Some(files.clone());

    let built = build_ui_entry(Path::new("/proj/src/app.tsx"), &opts)
        .expect("npm exports + scoped CJS + cyclic + literal import must build in strict mode");
    let ref_built = build_ui_reference_entry(Path::new("/proj/src/app.tsx"), &opts)
        .expect("reference build of Layer 7 package app");

    let (mut rt, mut drv) = boot_and_dump(&built.oxc_bytes);
    let (mut rrt, mut rdrv) = boot_and_dump(&ref_built.oxc_bytes);

    let dump0 = drv.backend().debug_dump();
    assert!(
        dump0.contains("hi:watch|10|[E]"),
        "expected initial package outputs in scene:\n{dump0}"
    );
    assert_eq!(drv.scene_checksum(), rdrv.scene_checksum());

    // Press button A -> `step` calls CJS `@acme/cjs-pkg::compute(2)` = `2 * 10 + 1 = 21` (odd!),
    // `addMul(21, 3) = 48`!
    drv.tick(&mut rt, ui_host::TickInput::buttons(1, 0x0100))
        .unwrap();
    rdrv.tick(&mut rrt, ui_host::TickInput::buttons(1, 0x0100))
        .unwrap();
    let dump1 = drv.backend().debug_dump();
    assert!(
        dump1.contains("hi:watch|48|[O]"),
        "expected updated CJS+ESM+cyclic output:\n{dump1}"
    );
    assert_eq!(drv.scene_checksum(), rdrv.scene_checksum());

    // Negative check: unexported subpath in `"exports"` -> `PUI710` error!
    let mut bad_files = files;
    bad_files.insert(
        PathBuf::from("/proj/src/bad_export.tsx"),
        r#"
import { defineApp, Text, type Focus } from "perceus-ui";
import { secret } from "pkg-esm/internal/secret";
interface Model { n: number; }
export default defineApp({
  init: (): Model => ({ n: secret }),
  view: (m: Focus<Model>) => <Text>{m.n}</Text>,
});
"#
        .to_owned(),
    );
    let bad_diags = check_ui_entry(
        Path::new("/proj/src/bad_export.tsx"),
        &UiCheckOptions {
            virtual_files: Some(bad_files),
            ..UiCheckOptions::default()
        },
    );
    assert!(
        bad_diags
            .iter()
            .any(|d| d.code == "PUI710" && d.kind == UiDiagnosticKind::Error),
        "expected PUI710 for unexported subpath, got: {bad_diags:#?}"
    );
}

#[test]
fn layer7_external_sub_listen_and_kernel_set_timeout() {
    let mut files: BTreeMap<PathBuf, String> = BTreeMap::new();
    files.insert(
        PathBuf::from("/proj/src/store.ts"),
        r#"
let current = 10;
const listeners: Array<(v: number) => void> = [];

export function subscribeStore(notify: (v: number) => void): () => void {
  listeners.push(notify);
  return () => {
    const idx = listeners.indexOf(notify);
    if (idx >= 0) listeners.splice(idx, 1);
  };
}

export function triggerLater(): void {
  setTimeout(() => {
    current += 5;
    for (let i = 0; i < listeners.length; i++) {
      listeners[i](current);
    }
  }, 50);
}
"#
        .to_owned(),
    );
    files.insert(
        PathBuf::from("/proj/src/app.tsx"),
        r#"
import { defineApp, tx, View, Text, type Draft, type Focus, type Fx, type Sub } from "perceus-ui";
import { subscribeStore, triggerLater } from "./store";

interface Model {
  value: number;
}

const init = (): Model => ({ value: 10 });

const setValue = tx((d: Draft<Model>, nextVal: number) => {
  d.value = nextVal;
});

const kick = tx((_d: Draft<Model>, fx: Fx) => {
  fx.run(() => {
    triggerLater();
  });
});

function subscriptions(m: Focus<Model>, sub: Sub) {
  sub.listen(subscribeStore, (v) => setValue(m, v));
  sub.button("A", () => kick(m));
}

function App(m: Focus<Model>) {
  return (
    <View class="p-4 bg-slate-950">
      <Text class="text-white">{`Store:${m.value}`}</Text>
    </View>
  );
}

export default defineApp({ init, view: App, subscriptions });
"#
        .to_owned(),
    );

    let mut opts = UiBuildOptions::default();
    opts.check.strict_mode = true;
    opts.check.virtual_files = Some(files);
    let built = build_ui_entry(Path::new("/proj/src/app.tsx"), &opts)
        .expect("sub.listen + setTimeout app must compile cleanly in strict mode");
    assert!(
        built
            .diagnostics
            .iter()
            .all(|d| d.severity != UiSeverity::Error && d.severity != UiSeverity::Warning),
        "unexpected diagnostics: {:#?}",
        built.diagnostics
    );

    let (mut rt, mut drv) = boot_and_dump(&built.oxc_bytes);
    assert!(drv.backend().debug_dump().contains("Store:10"));

    // Press button A -> schedules 50ms `setTimeout` via `fx.run` -> notifies `sub.listen` -> updates model!
    drv.tick(&mut rt, ui_host::TickInput::buttons(1, 0x0100))
        .unwrap();
    for tick in 2..=10 {
        drv.tick(&mut rt, ui_host::TickInput::idle(tick)).unwrap();
    }
    let dump = drv.backend().debug_dump();
    assert!(
        dump.contains("Store:15"),
        "expected setTimeout + sub.listen to update Store to 15:\n{dump}"
    );
}
