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

#[cfg(test)]
fn bundle_with_real_runtime(
    entry_name: &str,
    entry_src: &str,
    opts: &UiBundleOptions,
) -> Option<UiBundleOutput> {
    let runtime_index =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("packages/perceus-ui/src/index.ts");
    if !runtime_index.is_file() {
        return None;
    }
    let mut full_opts = opts.clone();
    full_opts.runtime_entry = Some(runtime_index.clone());
    let bundled = bundle_ui_with_loader(entry_name, &full_opts, |importer, spec| {
        if importer.is_empty() && spec == entry_name {
            return Ok((entry_name.to_owned(), entry_src.to_owned()));
        }
        let base = if importer == entry_name {
            runtime_index.as_path()
        } else {
            Path::new(importer)
        };
        let resolved = resolve_fs_specifier(base, spec, Some(&runtime_index))?;
        let canon = std::fs::canonicalize(&resolved).map_err(|e| e.to_string())?;
        let code = std::fs::read_to_string(&canon).map_err(|e| e.to_string())?;
        Ok((canon.to_string_lossy().into_owned(), code))
    })
    .unwrap_or_else(|e| panic!("failed to bundle {entry_name}: {e}"));
    Some(bundled)
}

#[cfg(test)]
fn eval_and_read_global(code: &str, filename: &str, typescript: bool, perceus: bool) -> String {
    use crate::engine::api::core::{EvalOptions, Runtime, RuntimeError};

    let rt = Runtime::new();
    let ctx = rt.context();
    let mut opts = EvalOptions::new(filename).with_perceus(perceus);
    if typescript {
        opts = opts.typescript();
    }
    ctx.eval_bytes_with_options(code.as_bytes(), &opts)
        .unwrap_or_else(|err| match err {
            RuntimeError::Exception(exc) => {
                let msg = rt.print_value(&exc).unwrap_or_default();
                panic!("JS exception in {filename} (ts={typescript}, perceus={perceus}): {msg}");
            }
            other => {
                panic!("eval failed in {filename} (ts={typescript}, perceus={perceus}): {other:?}")
            }
        });
    let res = ctx
        .eval_bytes_with_options(b"globalThis.__result", &EvalOptions::new("read_result.js"))
        .expect("read globalThis.__result");
    rt.print_value(&res).expect("stringify __result")
}

#[test]
fn perceus_on_vs_off_and_stripped_js_semantic_equivalence() {
    let app_tsx = r#"
import {
  View,
  Text,
  Show,
  For,
  tw,
  Focus,
  $focus,
  $tx,
  createTreeMockHost,
  checksumScene,
  mountElmApp,
  PROP_VALUE,
} from "perceus-ui";

interface BaseRow {
  id: number;
}
interface RichRow extends BaseRow {
  label: string;
  active: boolean;
  score: number;
}
type MetaSlice = {
  title: string;
  count: number;
  power: number;
  tags: string[];
};
interface DiffState {
  meta: MetaSlice;
  flag: boolean;
  rows: RichRow[];
}

function MetaPanel(m: Focus<MetaSlice>) {
  return (
    <View
      value={101}
      class={tw("p-2", m.count < 5 && "bg-red-500", m.count > 2 || m.power > 4 ? "text-white" : "text-black")}
      onPress={$tx(m, (d) => {
        // Leading comment + ASI + prefix ++ + compound ops + 1-arg splice + self-ref spread
        ++d.count
        d.power **= 2
        d.tags.splice(1)
        const snap = { d }
        d.title = `${snap.d.title}:${d.count}`
      })}
    >
      <Text>🚀 {m.title} &amp;lt; &#65;&#x42; ({m.count}/{m.power}/{m.tags.length})</Text>
    </View>
  );
}

function DiffApp(s: Focus<DiffState>) {
  return (
    <View>
      <MetaPanel m={$focus(s.meta)} />
      <For each={$focus(s.rows)} key={(r: RichRow) => r.id}>
        {(row: Focus<RichRow>, idx: number) => (
          <View
            value={200 + idx}
            onPress={$tx(row, (d) => {
              /* toggle + dependent read across spread */
              d.active = !d.active
              d.score = d.score + (d.active ? 10 : 1)
            })}
          >
            <Show when={row.active} fallback={<Text>{`OFF:${row.label}:${row.score}`}</Text>}>
              <Text>{`ON:${row.label}:${row.score}`}</Text>
            </Show>
          </View>
        )}
      </For>
    </View>
  );
}

const host = createTreeMockHost(false);
const app = mountElmApp<DiffState>({
  init: () => ({
    meta: { title: "你好", count: 2, power: 3, tags: ["a", "b", "c"] },
    flag: false,
    rows: [
      { id: 10, label: "r0", active: false, score: 1 },
      { id: 20, label: "r1", active: true, score: 5 },
    ],
  }),
  view: DiffApp,
  host,
});

let metaNode = 0;
let row0Node = 0;
let row1Node = 0;
host.nodes.forEach((n) => {
  if (!n.alive) return;
  if (n.props[PROP_VALUE] === 101) metaNode = n.id;
  if (n.props[PROP_VALUE] === 200) row0Node = n.id;
  if (n.props[PROP_VALUE] === 201) row1Node = n.id;
});

app.press(metaNode);
app.press(row0Node);
app.press(row1Node);
app.press(row0Node);

const texts: string[] = [];
host.nodes.forEach((n) => {
  if (n.alive && n.text.length > 0) texts.push(n.text);
});
texts.sort();
const st = app.peekState();
const summary = JSON.stringify({
  checksum: checksumScene(host) | 0,
  texts,
  meta: st.meta,
  rows: st.rows,
});
app.dispose();
(globalThis as unknown as { __result: string }).__result = summary;
"#;

    let Some(ts_bundle) =
        bundle_with_real_runtime("diff_app.tsx", app_tsx, &UiBundleOptions::default())
    else {
        return;
    };
    let stripped_opts = UiBundleOptions {
        strip_types: true,
        ..UiBundleOptions::default()
    };
    let Some(js_bundle) = bundle_with_real_runtime("diff_app.tsx", app_tsx, &stripped_opts) else {
        return;
    };

    let out_perceus_on = eval_and_read_global(&ts_bundle.code, "diff_app.ts", true, true);
    let out_perceus_off = eval_and_read_global(&ts_bundle.code, "diff_app.ts", true, false);
    let out_stripped_js = eval_and_read_global(&js_bundle.code, "diff_app.js", false, true);

    assert_eq!(
        out_perceus_on, out_perceus_off,
        "Perceus ON vs OFF semantic divergence"
    );
    assert_eq!(
        out_perceus_on, out_stripped_js,
        "Direct TS vs formal Parser strip_types plain JS divergence"
    );
    assert!(out_perceus_on.contains("🚀 你好:3 &lt; AB (3/9/1)"));
    assert!(out_perceus_on.contains("OFF:r0:12"));
    assert!(out_perceus_on.contains("OFF:r1:6"));
}

#[test]
fn composition_matrix_for_show_switch_nested_for_slot_and_pocket_target() {
    let matrix_tsx = r#"
import {
  View,
  Text,
  Show,
  Switch,
  Match,
  For,
  Slot,
  Focus,
  $focus,
  $tx,
  createTreeMockHost,
  mountElmApp,
  PROP_VALUE,
} from "perceus-ui";

interface LeafTag {
  id: number;
  name: string;
}
interface GroupRow {
  id: number;
  mode: number;
  expanded: boolean;
  tags: LeafTag[];
}
interface MatrixState {
  showLeft: boolean;
  showRight: boolean;
  leftClicks: number;
  rightClicks: number;
  groups: GroupRow[];
}

function CardBox(p: { heading: string }) {
  return (
    <View>
      <Text>{p.heading}</Text>
      <Slot />
    </View>
  );
}

function MatrixApp(s: Focus<MatrixState>) {
  const leftTag = s.leftClicks + 1;
  const rightTag = s.rightClicks + 100;
  return (
    <View>
      {/* Sibling <Show> regions with dynamic captures to verify CaptureBank isolation */}
      <Show when={s.showLeft}>
        <CardBox heading="LeftCard">
          <View value={301} onPress={$tx(s, (d) => { d.leftClicks += leftTag; })}>
            <Text>{`L=${s.leftClicks}`}</Text>
          </View>
        </CardBox>
      </Show>
      <Show when={s.showRight}>
        <View value={302} onPress={$tx(s, (d) => { d.rightClicks += rightTag; })}>
          <Text>{`R=${s.rightClicks}`}</Text>
        </View>
      </Show>
      {/* <For> containing <Show>, <Switch>/<Match>, and nested <For> */}
      <For each={$focus(s.groups)} key={(g: GroupRow) => g.id}>
        {(grp: Focus<GroupRow>, idx: number) => (
          <View value={400 + idx} onPress={$tx(grp, (d) => { d.expanded = !d.expanded; d.mode = (d.mode + 1) % 3; })}>
            <Switch>
              <Match when={grp.mode === 0}><Text>{`M0:${grp.id}`}</Text></Match>
              <Match when={grp.mode === 1}><Text>{`M1:${grp.id}`}</Text></Match>
              <Match><Text>{`M2:${grp.id}`}</Text></Match>
            </Switch>
            <Show when={grp.expanded}>
              <For each={grp.tags} key={(t: LeafTag) => t.id}>
                {(t: Focus<LeafTag>) => <Text>{`TAG:${grp.id}:${t.name}`}</Text>}
              </For>
            </Show>
          </View>
        )}
      </For>
    </View>
  );
}

const host = createTreeMockHost(false);
const app = mountElmApp<MatrixState>({
  init: () => ({
    showLeft: true,
    showRight: true,
    leftClicks: 0,
    rightClicks: 0,
    groups: [
      { id: 1, mode: 0, expanded: false, tags: [{ id: 11, name: "x" }, { id: 12, name: "y" }] },
      { id: 2, mode: 1, expanded: true, tags: [{ id: 21, name: "z" }] },
    ],
  }),
  view: MatrixApp,
  host,
});

const findNode = (val: number): number => {
  let found = 0;
  host.nodes.forEach((n) => {
    if (n.alive && n.props[PROP_VALUE] === val) found = n.id;
  });
  return found;
};

app.press(findNode(301)); // leftClicks: 0 + 1 = 1
app.press(findNode(302)); // rightClicks: 0 + 100 = 100
app.press(findNode(400)); // group 1: expanded -> true, mode -> 1
app.press(findNode(401)); // group 2: expanded -> false, mode -> 2

const texts: string[] = [];
host.nodes.forEach((n) => {
  if (n.alive && n.text.length > 0) texts.push(n.text);
});
texts.sort();
const res = JSON.stringify({
  leftClicks: app.peekState().leftClicks,
  rightClicks: app.peekState().rightClicks,
  texts,
});
app.dispose();
app.dispose(); // idempotent dispose
(globalThis as unknown as { __result: string }).__result = res;
"#;

    if let Some(bundled) =
        bundle_with_real_runtime("matrix.tsx", matrix_tsx, &UiBundleOptions::default())
    {
        let out = eval_and_read_global(&bundled.code, "matrix.ts", true, true);
        assert!(out.contains(r#"\"leftClicks\":1"#), "got: {out}");
        assert!(out.contains(r#"\"rightClicks\":100"#), "got: {out}");
        assert!(out.contains("LeftCard"), "got: {out}");
        assert!(out.contains("M1:1"), "got: {out}");
        assert!(out.contains("M2:2"), "got: {out}");
        assert!(out.contains("TAG:1:x"), "got: {out}");
        assert!(out.contains("TAG:1:y"), "got: {out}");
        assert!(
            !out.contains("TAG:2:z"),
            "collapsed group 2 tags must unmount: {out}"
        );
    }

    // Verify `UiTarget::Pocket` lowering (POCKET_PROP_* + gestures + hitRect)
    let pocket_tsx = r#"
function PocketCard() {
  return (
    <View
      x={10}
      y={20}
      w={120}
      h={40}
      hitRect={{ x: 10, y: 20, w: 120, h: 40 }}
      onLongPress={() => {}}
      onSwipe={() => {}}
      onPanMove={() => {}}
    >
      <Text>Pocket</Text>
    </View>
  );
}
"#;
    let pocket_opts = UiBundleOptions {
        target: UiTarget::Pocket,
        style_base: 0,
        ..UiBundleOptions::default()
    };
    let out = compile_single(pocket_tsx, &pocket_opts);
    assert!(out.code.contains("POCKET_PROP_INSET_L"));
    assert!(out.code.contains("setNodeHitRect("));
    assert!(out.code.contains("bindNodeLongPress"));
    assert!(out.code.contains("bindNodeSwipe"));
    assert!(out.code.contains("bindNodePanMove"));
}

#[test]
fn deterministic_ui_frontend_fuzzer_zero_panics() {
    let seeds: &[&str] = &[
        r#"function A(s: { n: number }) { return <View class={tw("a", s.n < 3 && "b")}><Text>{`x ${s.n}`}</Text></View>; }"#,
        r#"const r = /<View>\/"['`]/g; export function B() { return <View onPress={$tx(s, (d) => { d.x += 1; })} />; }"#,
        "\u{FEFF}function C() { return <Text>中文 🚀 &amp;lt; &#x1F680;</Text>; }",
        r#"function D() { return <For each={xs} key={(x) => x.id}>{(it) => <Show when={it.ok}><Text>{it.name}</Text></Show>}</For>; }"#,
        r#"interface X extends Y { a: Map<string, [number?, string]>; } type Z = { k: number };"#,
    ];

    let mut state: u64 = 0x517c_c1b7_2722_0a95;
    let mut next_u64 = || -> u64 {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    };

    let alphabet: &[&str] = &[
        "<",
        ">",
        "/",
        "{",
        "}",
        "(",
        ")",
        "[",
        "]",
        "\"",
        "'",
        "`",
        "${",
        "/*",
        "*/",
        "//",
        "=>",
        "&&",
        "||",
        "??",
        ":",
        ";",
        "=",
        "View",
        "Text",
        "Show",
        "For",
        "tw",
        "$tx",
        "$focus",
        "interface",
        "export",
        "import",
        "中文",
        "🚀",
        "\n",
        "\r\n",
        "\0",
        "\u{FEFF}",
    ];

    let opts_ts = UiBundleOptions::default();
    let opts_js = UiBundleOptions {
        strip_types: true,
        ..UiBundleOptions::default()
    };

    // 1. All prefixes & slices of seed programs (truncation fuzzing)
    for seed in seeds {
        let char_offsets: Vec<usize> = seed.char_indices().map(|(i, _)| i).collect();
        for &cut in char_offsets.iter().step_by(3) {
            let slice = &seed[..cut];
            let _ = bundle_ui_with_loader("fuzz.tsx", &opts_ts, |_imp, _spec| {
                Ok(("fuzz.tsx".to_owned(), slice.to_owned()))
            });
            let _ = bundle_ui_with_loader("fuzz.tsx", &opts_js, |_imp, _spec| {
                Ok(("fuzz.tsx".to_owned(), slice.to_owned()))
            });
        }
    }

    // 2. 250 deterministic random token soup & mutated programs
    for _ in 0..250 {
        let mut src = String::new();
        if next_u64() % 3 == 0 {
            let base = seeds[(next_u64() as usize) % seeds.len()];
            let chars: Vec<char> = base.chars().collect();
            let start = (next_u64() as usize) % (chars.len().max(1));
            let end = start + ((next_u64() as usize) % (chars.len().saturating_sub(start).max(1)));
            for &ch in &chars[..end.min(chars.len())] {
                src.push(ch);
            }
        }
        let n_toks = (next_u64() % 28) as usize;
        for _ in 0..n_toks {
            src.push_str(alphabet[(next_u64() as usize) % alphabet.len()]);
            if next_u64() % 2 == 0 {
                src.push(' ');
            }
        }
        let _ = bundle_ui_with_loader("fuzz_rand.tsx", &opts_ts, |_imp, _spec| {
            Ok(("fuzz_rand.tsx".to_owned(), src.clone()))
        });
        let _ = bundle_ui_with_loader("fuzz_rand.tsx", &opts_js, |_imp, _spec| {
            Ok(("fuzz_rand.tsx".to_owned(), src.clone()))
        });
    }
}

#[test]
fn negative_diagnostics_preserve_file_line_col_and_clear_messages() {
    let opts = UiBundleOptions::default();

    // 1. Mismatched JSX closing tag reports file:line:col
    let bad_tag = "\n\nfunction Bad() {\n  return <View><Text>hi</View></Text>;\n}\n";
    let err = bundle_ui_with_loader("bad_tag.tsx", &opts, |_i, _s| {
        Ok(("bad_tag.tsx".to_owned(), bad_tag.to_owned()))
    })
    .expect_err("mismatched tag must fail");
    assert!(
        err.contains("bad_tag.tsx:") && err.contains("mismatched closing tag in <Text>"),
        "unexpected mismatched tag diagnostic: {err}"
    );

    // 2. Passing children to custom component without `<Slot />` fails at compile time
    let no_slot = r#"
function PlainBadge(p: { title: string }) {
  return <View><Text>{p.title}</Text></View>;
}
function Parent() {
  return <PlainBadge title="x"><Text>illegal child</Text></PlainBadge>;
}
"#;
    let err = bundle_ui_with_loader("no_slot.tsx", &opts, |_i, _s| {
        Ok(("no_slot.tsx".to_owned(), no_slot.to_owned()))
    })
    .expect_err("children on component without <Slot /> must fail");
    assert!(
        err.contains("<Slot />") && err.contains("PlainBadge"),
        "unexpected missing Slot diagnostic: {err}"
    );

    // 3. >2-level deep `$tx` draft mutation returns explicit compile error
    let deep_tx = r#"
interface S { a: { b: { c: number } } }
function Deep(s: Focus<S>) {
  return <View onPress={$tx(s, (d) => { d.a.b.c = 1; })} />;
}
"#;
    let err = bundle_ui_with_loader("deep_tx.tsx", &opts, |_i, _s| {
        Ok(("deep_tx.tsx".to_owned(), deep_tx.to_owned()))
    })
    .expect_err(">2-level draft assignment must fail");
    assert!(
        err.contains("unsupported deep draft assignment"),
        "unexpected deep $tx diagnostic: {err}"
    );

    // 4. Circular import detection
    let err = bundle_ui_with_loader("a.tsx", &opts, |_imp, spec| match spec {
        "a.tsx" | "./a" => Ok((
            "a.tsx".to_owned(),
            "import { b } from './b'; export const a = b;".to_owned(),
        )),
        "./b" => Ok((
            "b.tsx".to_owned(),
            "import { a } from './a'; export const b = a;".to_owned(),
        )),
        other => Err(format!("unexpected {other}")),
    })
    .expect_err("circular import must fail");
    assert!(
        err.contains("circular module dependency"),
        "unexpected circular import diagnostic: {err}"
    );

    // 5. Missing runtime diagnostic points to `--ui-runtime` (not stale `--runtime`)
    let err = resolve_fs_specifier_with_cwd(
        Path::new("/tmp/nonexistent_dir/app.tsx"),
        "perceus-ui",
        None,
        Some(Path::new("/tmp/nonexistent_dir")),
    )
    .expect_err("missing runtime must fail");
    assert!(
        err.contains("--ui-runtime") && !err.contains(" --runtime "),
        "unexpected missing runtime diagnostic: {err}"
    );

    // 6. Exponential `tw(...)` branch explosion is capped at 256 states instead of OOMing
    let huge_tw = r#"
function HugeTw(s: { a: boolean }) {
  return <View class={tw(
    s.a ? "p-1" : "p-2", s.a ? "m-1" : "m-2", s.a ? "w-1" : "w-2",
    s.a ? "h-1" : "h-2", s.a ? "top-1" : "top-2", s.a ? "left-1" : "left-2",
    s.a ? "bg-red-500" : "bg-blue-500", s.a ? "text-xs" : "text-sm",
    s.a ? "rounded-sm" : "rounded-lg", s.a ? "opacity-50" : "opacity-100"
  )} />;
}
"#;
    let err = bundle_ui_with_loader("huge_tw.tsx", &opts, |_i, _s| {
        Ok(("huge_tw.tsx".to_owned(), huge_tw.to_owned()))
    })
    .expect_err("2^10 tw() states must be rejected by cap");
    assert!(err.contains("256"), "unexpected tw cap diagnostic: {err}");

    // 7. `<Switch>` with non-`<Match>` child
    let bad_switch = r#"
function BadSw() {
  return <Switch><View /></Switch>;
}
"#;
    let err = bundle_ui_with_loader("bad_sw.tsx", &opts, |_i, _s| {
        Ok(("bad_sw.tsx".to_owned(), bad_switch.to_owned()))
    })
    .expect_err("Switch with View child must fail");
    assert!(
        err.contains("<Match>"),
        "unexpected Switch diagnostic: {err}"
    );
}
