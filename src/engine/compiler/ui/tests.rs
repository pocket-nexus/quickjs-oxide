use super::*;

fn compile_single(src: &str, opts: &UiBundleOptions) -> UiBundleOutput {
    bundle_ui_with_loader("app.tsx", opts, |_imp, spec| {
        if spec == "app.tsx" {
            Ok(("app.tsx".to_owned(), src.to_owned()))
        } else {
            Err(format!("unexpected import `{spec}`"))
        }
    })
    .expect("Perceus-UI compilation should succeed")
}

#[test]
fn lowers_composable_elm_focus_tx_and_stepper() {
    let src = r##"
interface CounterSlice {
  count: number;
  step: number;
}

interface AppState {
  counter: CounterSlice;
  theme: number;
}

const bumpBy = defineTx((d: Draft<CounterSlice>, delta: number) => {
  d.count += delta * d.step;
});

function CounterCard(s: Focus<CounterSlice>) {
  return (
    <View class={tw("p-4 rounded-lg", s.count > 10 && "bg-emerald-600")}>
      <Text text={`Count: ${s.count}`} fgColor="#10b981" />
      <View onPress={$tx(s, (d) => { d.count += 1; })} />
      <View onPress={bindTx(s, bumpBy, 2)} />
    </View>
  );
}

function AppView(s: Focus<AppState>) {
  return (
    <View class="w-full h-full">
      <CounterCard s={$focus(s.counter)} />
    </View>
  );
}

function initApp(): AppState {
  return { counter: { count: 0, step: 1 }, theme: 0 };
}

const mounted = mountElmApp({
  init: initApp,
  view: AppView,
  host: null as never,
});
"##;
    let out = compile_single(src, &UiBundleOptions::default());

    // 1. `Focus<CounterSlice>` unwrapped to concrete `CounterSlice` for `PackedGetSlot`
    assert!(
        out.code.contains("function CounterCard(s: CounterSlice"),
        "expected concrete PackedStruct param in:\n{}",
        out.code
    );
    // 2. O(1) `DirtyPathMask` subtree skip guard emitted on `CounterCard`
    assert!(
        out.code.contains("shouldSkipSubtree(ctx, __inst,"),
        "expected DirtyPathMask guard in:\n{}",
        out.code
    );
    // 3. `defineTx` rewritten into pure Perceus-FBIP functional spread `{ ...d, count: ... }`
    assert!(
        out.code
            .contains("function bumpBy(d: CounterSlice, delta: number): CounterSlice"),
        "expected pure Perceus-FBIP bumpBy in:\n{}",
        out.code
    );
    assert!(
        out.code.contains("return { ...d, count:"),
        "expected single-spread FBIP return in:\n{}",
        out.code
    );
    // 4. Zero-closure static handler registration (`registerStaticHandler` + `bindNodePressStatic`)
    assert!(
        out.code.contains("registerStaticHandler(") && out.code.contains("bindNodePressStatic("),
        "expected zero-closure static event binding in:\n{}",
        out.code
    );
    // 5. Typed `__step_elm_app_0` synthesized & injected into `mountElmApp({ step: __step_elm_app_0, ... })`
    assert!(
        out.code.contains("mountElmApp({ step: __step_elm_app_0,"),
        "expected injected typed stepper in:\n{}",
        out.code
    );
    assert!(
        out.code
            .contains("function __step_elm_app_0(s: AppState, ctx: number): AppState"),
        "expected typed AppState stepper in:\n{}",
        out.code
    );
    assert!(
        out.code.contains("...__acc, counter: "),
        "expected linear Perceus nested field update in stepper:\n{}",
        out.code
    );
    // 6. `#10b981` lowered to ABGR `0xff81b910` and Tailwind classes registered in `styles.json`
    assert!(
        out.code.contains("0xff81b910"),
        "expected ABGR hex literal in:\n{}",
        out.code
    );
    assert_eq!(out.style_count, 3);
    assert!(
        out.styles_json
            .contains("\"p-4 rounded-lg bg-emerald-600\"")
    );
}

#[test]
fn lowers_slot_children_show_fallback_and_keyed_for_focus() {
    let src = r#"
interface TodoItem {
  id: number;
  done: boolean;
  label: string;
}

interface TodoState {
  open: boolean;
  todos: TodoItem[];
}

function CardShell(p: { title: string }) {
  return (
    <View class="p-2">
      <Text text={p.title} />
      <Slot />
    </View>
  );
}

function TodoView(s: Focus<TodoState>) {
  return (
    <CardShell title="Tasks">
      <Show when={s.open} fallback={<Text text={`Collapsed (${s.todos.length})`} />}>
        <For each={$focus(s.todos)} key={(it) => it.id}>
          {(item, _i) => (
            <View onPress={$tx(item, (d) => { d.done = !d.done; })}>
              <Text text={item.label} />
            </View>
          )}
        </For>
      </Show>
    </CardShell>
  );
}

const app = mountElmApp<TodoState>({
  init: () => ({ open: true, todos: [] }),
  view: TodoView,
  host: null as never,
});
"#;
    let out = compile_single(src, &UiBundleOptions::default());

    // Positional prop flattening on `CardShell` + `<Slot />` descriptor binding
    assert!(out.code.contains("function CardShell(__p_title: string"));
    assert!(out.code.contains("bindInstSlot(ctx,"));
    assert!(out.code.contains("mountInstSlot(ctx, __inst, 0"));
    assert!(out.code.contains("patchInstSlot(ctx, __inst, 0)"));
    // `<Show fallback={...}>` dual branch lowering
    assert!(out.code.contains("showFallbackNodeBase"));
    // `<For each={$focus(s.todos)}>` lowered to `.with(__eidx, ...)` for `ReuseArrayWith`!
    assert!(
        out.code.contains(".todos.with(__eidx,"),
        "expected ReuseArrayWith `.with(__eidx, ...)` in stepper:\n{}",
        out.code
    );
}

#[test]
fn strips_typescript_types_cleanly_for_js_ablation() {
    let opts = UiBundleOptions {
        strip_types: true,
        ..UiBundleOptions::default()
    };
    let src = r#"
export interface BoxState {
  x: number;
  y: f32;
}

export type Mode = "a" | "b";

export function stepBox(b: BoxState, dx: number): BoxState {
  const nx: number = (b.x + dx) as number;
  return { ...b, x: nx > 0 ? nx : 0 };
}
"#;
    let out = compile_single(src, &opts);
    assert!(!out.code.contains("interface BoxState"));
    assert!(!out.code.contains("type Mode"));
    assert!(!out.code.contains(": BoxState"));
    assert!(!out.code.contains("as number"));
    assert!(out.code.contains("nx > 0 ? nx : 0"));
}

#[test]
fn executes_bundled_perceus_ui_v4_app_in_oxide_runtime() {
    use crate::engine::api::core::{EvalOptions, Runtime};

    let runtime_index =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("packages/perceus-ui/src/index.ts");
    if !runtime_index.is_file() {
        // `cargo package` verification builds outside the workspace tree without `packages/`.
        return;
    }

    let app_tsx = r#"
import {
  View,
  Text,
  Show,
  For,
  Slot,
  Focus,
  Draft,
  $focus,
  $tx,
  defineTx,
  bindTx,
  createTreeMockHost,
  createHistory,
  mountElmApp,
  triggerSessionPress,
} from "perceus-ui";

interface CounterSlice {
  count: number;
  renders: number;
}

interface ItemRow {
  id: number;
  done: boolean;
  label: string;
}

interface SmokeState {
  counter: CounterSlice;
  open: boolean;
  items: ItemRow[];
}

let counterSubtreeRuns = 0;

const addDelta = defineTx((d: Draft<CounterSlice>, delta: number) => {
  d.count += delta;
});

function FrameShell(p: { heading: string }) {
  return (
    <View class="p-2">
      <Text text={p.heading} />
      <Slot />
    </View>
  );
}

function CounterPanel(s: Focus<CounterSlice>) {
  counterSubtreeRuns += 1;
  return (
    <View>
      <Text text={`C=${s.count}`} />
      <View onPress={bindTx(s, addDelta, 5)} />
    </View>
  );
}

function SmokeApp(s: Focus<SmokeState>) {
  return (
    <FrameShell heading="Smoke">
      <CounterPanel s={$focus(s.counter)} />
      <View onPress={$tx(s, (d) => { d.open = !d.open; })} />
      <Show when={s.open} fallback={<Text text="Closed" />}>
        <For each={$focus(s.items)} key={(it) => it.id}>
          {(item, _idx) => (
            <View onPress={$tx(item, (d) => { d.done = !d.done; })}>
              <Text text={`${item.label}:${item.done ? 1 : 0}`} />
            </View>
          )}
        </For>
      </Show>
    </FrameShell>
  );
}

const host = createTreeMockHost(false);
const hist = createHistory<SmokeState>(16);
const app = mountElmApp<SmokeState>({
  init: () => ({
    counter: { count: 10, renders: 0 },
    open: true,
    items: [
      { id: 1, done: false, label: "A" },
      { id: 2, done: false, label: "B" },
    ],
  }),
  view: SmokeApp,
  host,
});

// Record initial state in history, then press in reverse node order (Row 1, Row 0, Open toggle, CounterPanel)
hist.checkpoint(app.peekState());
const runsInitial = counterSubtreeRuns;
// Find the last clickable node (Row 1) and press ONLY it first to prove DirtyPathMask skips CounterPanel!
let lastClickable = -1;
for (let nid = 20; nid >= 1; nid -= 1) {
  if (triggerSessionPress(app.ctx, nid)) {
    lastClickable = nid;
    app.flush();
    break;
  }
}
const skippedCounterOnRowEdit = counterSubtreeRuns === runsInitial;

// Now press the remaining clickable nodes
for (let nid = lastClickable - 1; nid >= 1; nid -= 1) {
  app.press(nid);
}
const afterAll = app.peekState();

// Undo back to initial snapshot!
const undone = hist.undo(afterAll);
app.replaceState(undone);
const restored = app.peekState();

(globalThis as unknown as { __smokeResult: number }).__smokeResult =
  (afterAll.counter.count === 15 ? 1000 : 0) +
  (afterAll.open === false ? 100 : 0) +
  (afterAll.items[0].done === true && afterAll.items[1].done === true ? 10 : 0) +
  (restored.counter.count === 10 && restored.items[0].done === false ? 1 : 0) +
  (skippedCounterOnRowEdit ? 10000 : 0);
"#;

    let opts = UiBundleOptions {
        runtime_entry: Some(runtime_index.clone()),
        ..UiBundleOptions::default()
    };
    let bundled = bundle_ui_with_loader("virtual_smoke.tsx", &opts, |importer, spec| {
        if importer.is_empty() && spec == "virtual_smoke.tsx" {
            return Ok(("virtual_smoke.tsx".to_owned(), app_tsx.to_owned()));
        }
        let base = if importer == "virtual_smoke.tsx" {
            runtime_index.as_path()
        } else {
            Path::new(importer)
        };
        let resolved = resolve_fs_specifier(base, spec, Some(&runtime_index))?;
        let canon = std::fs::canonicalize(&resolved).map_err(|e| e.to_string())?;
        let code = std::fs::read_to_string(&canon).map_err(|e| e.to_string())?;
        Ok((canon.to_string_lossy().into_owned(), code))
    })
    .expect("smoke bundle should compile");

    let rt = Runtime::new();
    let ctx = rt.context();
    let eval_opts = EvalOptions::new("virtual_smoke.ts").typescript();
    ctx.eval_bytes_with_options(bundled.code.as_bytes(), &eval_opts)
        .unwrap_or_else(|err| match err {
            crate::engine::api::core::RuntimeError::Exception(exc) => {
                let msg = rt.print_value(&exc).unwrap_or_default();
                panic!("bundled Perceus-UI JS exception: {msg}");
            }
            other => panic!("bundled Perceus-UI execution failed: {other:?}"),
        });
    let res = ctx
        .eval_bytes_with_options(b"globalThis.__smokeResult", &EvalOptions::new("check.js"))
        .expect("read __smokeResult");
    assert_eq!(rt.print_value(&res).unwrap(), "11111");
}

#[test]
fn normalizes_raw_jsx_text_with_urls_apostrophes_and_mixed_interpolations() {
    let src = r#"
import { View, Text, type Focus } from "perceus-ui";
interface InfoState { count: number; }
export function InfoPanel(s: Focus<InfoState>) {
  return (
    <View class="flex-col">
      <Text class="text-xs">http://192.168.4.1</Text>
      <Text class="text-xs">please make sure it's connected (step 1).</Text>
      <Text class="text-xs">Count: {s.count} item's</Text>
    </View>
  );
}
"#;
    let opts = UiBundleOptions::default();
    let bundled = bundle_ui_with_loader("info.tsx", &opts, |_imp, spec| {
        if spec == "info.tsx" {
            Ok(("info.tsx".to_owned(), src.to_owned()))
        } else {
            Ok(("perceus-ui".to_owned(), String::new()))
        }
    })
    .expect("raw JSX text with // and apostrophe should compile cleanly");

    assert!(bundled.code.contains("\"http://192.168.4.1\""));
    assert!(
        bundled
            .code
            .contains("\"please make sure it's connected (step 1).\"")
    );
    assert!(
        bundled
            .code
            .contains("(\"Count: \") + (s.count) + (\" item's\")")
    );
}
