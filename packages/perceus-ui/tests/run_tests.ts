// Comprehensive Correctness & Semantic Invariant Suite for Perceus-UI v4 (Composable FBIP Elm).
// Covers:
// 1. Declarative TSX static mount & dirty-check write elision
// 2. <Show> conditional mount/destroy, `fallback` branch switching, & `keepAlive=true` pooling
// 3. <For> LIS minimal-move keyed list diffing & pooled row reuse + <Index>
// 4. <Switch>/<Match> multi-branch routing, <Slot /> zero-VNode `children`, & extended props
// 5. Multi-instance `<SubComp />` slot isolation, `tw()`/`twVariants()`, `#hex` -> ABGR `u32`,
//    template-literal `checkDepSlot` gating & `Float32Array.map(...)`
// 6. Composable FBIP Elm (`$focus`, `$tx`, `defineTx`, `bindTx`, `runTxPure`, `DirtyPathMask`
//    O(1) subtree skip, `CaptureBank` 0-closure `<For>` row events, `createHistory` CoW Undo/Redo,
//    `txArrayPush`/`Pop`/`Splice`, and concurrent isolated `UiSession`s)
// 7. Event-driven `subscriptions` (`timeout` auto-cancel, `interval`, `onFrame`, `onKey`,
//    `task` `AbortSignal` cancellation, `listen` cleanup, and 0-CPU idle frame skip)
// 8. PocketJS clean layering (`animateNodeProp`/`cancelNodeAnim`, `createKineticScroller`,
//    and explicit `hitRect` local `rx/ry` gesture normalization without `layoutOf`)
// 9. Unboxed `: f32` + `Float32Array` physics & `runDesktopDemo` `TreeMockHost === FastBufferHost` parity

import {
  $focus,
  $tx,
  Draft,
  EASING_SPRING,
  Focus,
  For,
  Fx,
  GestureEvent,
  Index,
  Match,
  NODE_ANCHOR,
  PROP_BG_COLOR,
  PROP_CONTAIN,
  PROP_FG_COLOR,
  PROP_ORIGIN_X,
  PROP_TRANSLATE_X,
  PROP_VALUE,
  PROP_W,
  Result,
  Show,
  Slot,
  SubBuilder,
  Switch,
  Text,
  TreeMockHost,
  View,
  animateNodeProp,
  beginRender,
  bindTx,
  cancelNodeAnim,
  checksumFastHost,
  checksumScene,
  commitUiSession,
  createFastBufferHost,
  createHistory,
  createKineticScroller,
  createTreeMockHost,
  createUiSession,
  defineTx,
  f32,
  mountElmApp,
  mountView,
  pumpPocketTouch,
  resetPocketAdapter,
  resetSessions,
  runTxPure,
  triggerSessionPress,
  tw,
  twVariants,
  txArrayPop,
  txArrayPush,
  txArraySplice,
} from "../src/index";
import { runDesktopDemo } from "../examples/desktop_demo";

function assertEq(
  actual: number | string | boolean,
  expected: number | string | boolean,
  msg: string
): void {
  if (actual !== expected) {
    throw new Error("ASSERT FAILED [" + msg + "]: expected " + expected + ", got " + actual);
  }
}

function assertTrue(cond: boolean, msg: string): void {
  if (!cond) {
    throw new Error("ASSERT FAILED [" + msg + "]");
  }
}

function visibleChildTexts(host: TreeMockHost, parentId: number): string[] {
  const parent = host.nodes.get(parentId);
  if (!parent) return [];
  const out: string[] = [];
  for (let i = 0; i < parent.children.length; i = i + 1) {
    const cid = parent.children[i];
    const cn = host.nodes.get(cid);
    if (cn && cn.alive && cn.kind !== NODE_ANCHOR) {
      if (cn.text.length > 0) {
        out.push(cn.text);
      } else if (cn.children.length > 0) {
        const fc = host.nodes.get(cn.children[0]);
        if (fc && fc.alive && fc.text.length > 0) {
          out.push(fc.text);
        }
      }
    }
  }
  return out;
}

// ---------------------------------------------------------------------------
// Test 1: Declarative TSX Static Mount & Dirty-Check Write Elision
// ---------------------------------------------------------------------------

interface CounterModel {
  count: number;
  x: number;
  label: string;
}

function CounterView(m: Focus<CounterModel>) {
  return (
    <View w={120} h={40} x={m.x} value={m.count}>
      <Text>{m.label}</Text>
    </View>
  );
}

function testDirtyCheckElision(): void {
  resetSessions();
  const host = createTreeMockHost(false);
  const ctx = createUiSession(host, 16, 16, 16);
  mountView(CounterView, ctx);
  beginRender(ctx);

  const m1: CounterModel = { count: 1, x: 24, label: "Ready" };
  CounterView($focus(m1));
  commitUiSession(ctx);

  const writesAfterFirst = host.stats.propWrites;
  const textAfterFirst = host.stats.textWrites;
  assertEq(writesAfterFirst, 4, "2 static + 2 dynamic prop writes on initial frame");
  assertEq(textAfterFirst, 1, "1 text write on initial frame");

  CounterView($focus(m1));
  commitUiSession(ctx);
  assertEq(host.stats.propWrites, writesAfterFirst, "0 prop writes when unchanged");
  assertEq(host.stats.textWrites, textAfterFirst, "0 text writes when unchanged");
  assertEq(host.stats.commits, 2, "2 commits recorded");

  const m2: CounterModel = { ...m1, count: 2 };
  CounterView($focus(m2));
  commitUiSession(ctx);
  assertEq(host.stats.propWrites, writesAfterFirst + 1, "only changed prop written");
  assertEq(host.stats.textWrites, textAfterFirst, "unchanged text skipped");
}

// ---------------------------------------------------------------------------
// Test 2: <Show> Conditional Lifecycle (Destroy, Fallback & KeepAlive)
// ---------------------------------------------------------------------------

function ShowTestView(showDestroy: boolean, showKeep: boolean, label: string) {
  return (
    <View w={300} h={200}>
      <Text>Header</Text>
      <Show when={showDestroy} keepAlive={false} fallback={<Text>{`FB:${label}`}</Text>}>
        <Text>{`D:${label}`}</Text>
      </Show>
      <Show when={showKeep} keepAlive={true}>
        <Text>{`K:${label}`}</Text>
      </Show>
      <Text>Footer</Text>
    </View>
  );
}

function testShowLifecycle(): void {
  resetSessions();
  const host = createTreeMockHost(false);
  const ctx = createUiSession(host, 32, 32, 32);
  const rootId = mountView(ShowTestView, ctx);
  beginRender(ctx);

  ShowTestView(false, false, "v1");
  assertEq(
    visibleChildTexts(host, rootId).join("|"),
    "Header|FB:v1|Footer",
    "fallback shown when primary hidden"
  );

  ShowTestView(true, true, "v1");
  assertEq(
    visibleChildTexts(host, rootId).join("|"),
    "Header|D:v1|K:v1|Footer",
    "inserted in exact anchor order and replaced fallback"
  );

  const destroysBeforeHide = host.stats.destroys;
  const removesBeforeHide = host.stats.removes;
  ShowTestView(false, false, "v1");
  assertEq(host.stats.destroys, destroysBeforeHide + 1, "keepAlive=false destroyed primary node");
  assertTrue(host.stats.removes >= removesBeforeHide + 1, "keepAlive=true detached node without destroy");
  assertEq(visibleChildTexts(host, rootId).join("|"), "Header|FB:v1|Footer", "back to Header|FB:v1|Footer");

  const createsBeforeReopen = host.stats.creates;
  ShowTestView(false, true, "v2");
  assertEq(host.stats.creates, createsBeforeReopen, "keepAlive=true reattached with 0 creates");
  assertEq(visibleChildTexts(host, rootId).join("|"), "Header|FB:v2|K:v2|Footer", "keepAlive & fallback updated text");
}

// ---------------------------------------------------------------------------
// Test 3: <For> Keyed List Reconciler (LIS Minimal Moves + Row Pooling) & <Index>
// ---------------------------------------------------------------------------

interface RowItem {
  id: number;
  title: string;
}

function rowItemKey(r: RowItem): number {
  return r.id;
}

function KeyedListView(rows: RowItem[]) {
  return (
    <View w={400} h={300}>
      <For each={rows} key={rowItemKey} maxRows={8} poolNodes={true}>
        {(r: Focus<RowItem>) => <Text value={r.id}>{r.title}</Text>}
      </For>
    </View>
  );
}

function IndexedListView(vals: number[]) {
  return (
    <View w={200} h={100}>
      <Index each={vals} maxRows={8}>
        {(v: Focus<number>, idx: number) => <Text>{`${idx}:${v}`}</Text>}
      </Index>
    </View>
  );
}

function testKeyedAndIndexedLists(): void {
  resetSessions();
  const host = createTreeMockHost(false);
  const ctx = createUiSession(host, 64, 64, 64);
  const rootId = mountView(KeyedListView, ctx);
  beginRender(ctx);

  KeyedListView([
    { id: 1, title: "A" },
    { id: 2, title: "B" },
    { id: 3, title: "C" },
    { id: 4, title: "D" },
  ]);
  assertEq(visibleChildTexts(host, rootId).join(","), "A,B,C,D", "initial keyed mount");

  // Move single item `D` to front -> LIS keeps `A,B,C` stationary (only 1 insert move!)
  const insertsBeforeMove = host.stats.inserts;
  KeyedListView([
    { id: 4, title: "D" },
    { id: 1, title: "A" },
    { id: 2, title: "B" },
    { id: 3, title: "C" },
  ]);
  assertEq(visibleChildTexts(host, rootId).join(","), "D,A,B,C", "LIS shuffle order");
  assertEq(host.stats.inserts, insertsBeforeMove + 1, "LIS moved only 1 element (`D`)");

  // Shrink list -> pooled detach (`0` destroys), then grow -> reuses pooled row (`0` creates)
  const destroysBeforeShrink = host.stats.destroys;
  KeyedListView([
    { id: 1, title: "A" },
    { id: 3, title: "C" },
  ]);
  assertEq(visibleChildTexts(host, rootId).join(","), "A,C", "middle/head removal");
  assertEq(host.stats.destroys, destroysBeforeShrink, "poolNodes=true kept detached rows pooled");

  const createsBeforeGrow = host.stats.creates;
  KeyedListView([
    { id: 9, title: "Z" },
    { id: 3, title: "C" },
    { id: 1, title: "A" },
    { id: 8, title: "Y" },
  ]);
  assertEq(visibleChildTexts(host, rootId).join(","), "Z,C,A,Y", "reversal + pooled insertions");
  assertEq(host.stats.creates, createsBeforeGrow, "reused pooled row slots with 0 creates");

  // <Index> fixed-slot list updates text in place without moving nodes
  const idxHost = createTreeMockHost(false);
  const idxCtx = createUiSession(idxHost, 32, 32, 32);
  const idxRoot = mountView(IndexedListView, idxCtx);
  beginRender(idxCtx);
  IndexedListView([10, 20, 30]);
  assertEq(visibleChildTexts(idxHost, idxRoot).join(","), "0:10,1:20,2:30", "<Index> initial render");
  const insBeforeIdx = idxHost.stats.inserts;
  IndexedListView([10, 99, 30]);
  assertEq(visibleChildTexts(idxHost, idxRoot).join(","), "0:10,1:99,2:30", "<Index> in-place value patch");
  assertEq(idxHost.stats.inserts, insBeforeIdx, "<Index> performed 0 node moves");
}

// ---------------------------------------------------------------------------
// Test 4: <Switch>/<Match>, <Slot /> Zero-VNode `children`, & Extended Props
// ---------------------------------------------------------------------------

interface SwitchTestState {
  page: number;
  subFlag: boolean;
  angle: number;
  items: RowItem[];
}

function ModalFrame(p: { title: string }) {
  return (
    <View w={240} h={160}>
      <Text>{p.title}</Text>
      <Slot />
    </View>
  );
}

function SwitchChildPanel(state: Focus<SwitchTestState>) {
  return (
    <View w={200} h={120} contain={1} originX={-0.25} rotate={state.angle}>
      <Show when={state.subFlag}>
        <Text>child-active</Text>
      </Show>
      <For each={state.items} key={rowItemKey}>
        {(it: Focus<RowItem>) => <Text>{it.title}</Text>}
      </For>
    </View>
  );
}

function SwitchRootView(s: Focus<SwitchTestState>) {
  return (
    <ModalFrame title="Router">
      <Switch keepAlive={true}>
        <Match when={s.page === 0} keepAlive={false}>
          <View width={50} height={50}>
            <Text>boot</Text>
          </View>
        </Match>
        <Match when={s.page === 1}>
          <SwitchChildPanel state={s} />
        </Match>
        <Match>
          <View width={80} height={80}>
            <Show when={s.subFlag}>
              <Text>fallback-inner</Text>
            </Show>
          </View>
        </Match>
      </Switch>
    </ModalFrame>
  );
}

function testSwitchMatchAndSlot(): void {
  resetSessions();
  const host = createTreeMockHost(false);
  const ctx = createUiSession(host, 64, 64, 32);
  mountView(SwitchRootView, ctx);
  beginRender(ctx);

  let st: SwitchTestState = {
    page: 2,
    subFlag: true,
    angle: 45,
    items: [
      { id: 10, title: "A" },
      { id: 20, title: "B" },
    ],
  };
  SwitchRootView($focus(st));
  assertTrue(host.stats.creates > 2, "branch 2 mounted inside <ModalFrame><Slot /></ModalFrame>");

  st = { ...st, page: 1 };
  SwitchRootView($focus(st));
  let foundContain = false;
  host.nodes.forEach((n) => {
    if (n.alive && n.props[PROP_CONTAIN] === 1 && n.props[PROP_ORIGIN_X] === -0.25) {
      foundContain = true;
    }
  });
  assertTrue(foundContain, "extended props contain & originX applied");

  st = { ...st, page: 0 };
  SwitchRootView($focus(st));
  const destroysBeforeLeave0 = host.stats.destroys;
  st = { ...st, page: 1, angle: 90 };
  const createsBeforeReturn1 = host.stats.creates;
  SwitchRootView($focus(st));
  assertEq(host.stats.destroys, destroysBeforeLeave0 + 1, "keepAlive=false branch 0 destroyed on leave");
  assertEq(host.stats.creates, createsBeforeReturn1, "keepAlive=true branch 1 reattached with 0 creates");
}

// ---------------------------------------------------------------------------
// Test 5: Multi-Instance `<SubComp />`, `tw()`, `#hex` ABGR & Lazy Template Deps
// ---------------------------------------------------------------------------

const V4_THEMES = twVariants(["bg-red-500", "bg-sky-500", "bg-emerald-500"]);

let v4LeftVal: number = 10;
let v4RightVal: number = 20;
let v4ThemeIdx: number = 0;
let v4Active: boolean = false;
let v4Sensor: number = 3.25;
let v4Scale: number = 2;
let v4Clicks: number = 0;
const v4Bars = new Float32Array([4, 8, 12]);

interface V4BadgeProps {
  label: string;
  val: number;
  onTap: () => void;
}

function V4Badge(p: V4BadgeProps) {
  return (
    <View
      class={tw("px-2 py-1 rounded", v4Active && "border", V4_THEMES[v4ThemeIdx])}
      style={{ value: p.val, bg: "#ff0000", color: v4Active ? "#00ff00" : "#0000ff" }}
      onPress={p.onTap}
    >
      <Text>{`${p.label}:${p.val}`}</Text>
    </View>
  );
}

function V4Screen() {
  const localScale = v4Scale;
  return (
    <View class={tw("w-full h-full", v4Active ? "bg-black" : "bg-zinc-900")}>
      <V4Badge label="L" val={v4LeftVal} onTap={() => { v4Clicks = v4Clicks + 1; }} />
      <V4Badge label="R" val={v4RightVal} onTap={() => { v4Clicks = v4Clicks + 10; }} />
      <Text>{`S=${v4Sensor.toFixed(1)}`}</Text>
      <View class="bars">
        {v4Bars.map((b, idx) => (
          <View style={{ x: idx * 12, w: b * localScale }} />
        ))}
      </View>
    </View>
  );
}

function testMultiInstanceTailwindAndLazyText(): void {
  resetSessions();
  v4LeftVal = 10;
  v4RightVal = 20;
  v4ThemeIdx = 0;
  v4Active = false;
  v4Sensor = 3.25;
  v4Scale = 2;
  v4Clicks = 0;
  v4Bars[0] = 4;
  v4Bars[1] = 8;
  v4Bars[2] = 12;

  const host = createTreeMockHost(false);
  const ctx = createUiSession(host, 64, 128, 64);
  mountView(V4Screen, ctx);
  beginRender(ctx);
  V4Screen();

  let sawL = false;
  let sawR = false;
  let sawSensor = false;
  let badgeRNodeId = 0;
  let barWidthsSum = 0;
  host.nodes.forEach((n) => {
    if (!n.alive) return;
    if (n.text === "L:10") sawL = true;
    if (n.text === "R:20") sawR = true;
    if (n.text === "S=3.3") sawSensor = true;
    if (n.props[PROP_VALUE] === 20) {
      badgeRNodeId = n.id;
      assertEq(n.props[PROP_BG_COLOR], 0xff0000ff, "compile-time #ff0000 -> ABGR u32");
      assertEq(n.props[PROP_FG_COLOR], 0xffff0000, "compile-time #0000ff -> ABGR u32");
    }
    if (n.props[PROP_W] === 8 || n.props[PROP_W] === 16 || n.props[PROP_W] === 24) {
      barWidthsSum = barWidthsSum + n.props[PROP_W];
    }
  });
  assertTrue(sawL && sawR, "multi-instance child components preserve distinct slots");
  assertTrue(sawSensor, "template literal formatted initial sensor value");
  assertEq(barWidthsSum, 48, "Float32Array .map() + outer lexical localScale capture");
  assertTrue(badgeRNodeId > 0, "mounted right badge");

  assertTrue(triggerSessionPress(ctx, badgeRNodeId), "closure onPress triggered");
  assertEq(v4Clicks, 10, "second instance closure mutated state");

  const textWritesBefore = host.stats.textWrites;
  const styleWritesBefore = host.stats.styleWrites;
  v4RightVal = 25;
  v4ThemeIdx = 2;
  v4Active = true;
  V4Screen();
  assertEq(host.stats.textWrites, textWritesBefore + 1, "template literal lazy dep slot skipped unchanged text");
  assertTrue(host.stats.styleWrites > styleWritesBefore, "dynamic tw() + twVariants() patched integer style IDs");
}

// ---------------------------------------------------------------------------
// Test 6: Composable FBIP Elm (`$focus`, `$tx`, `defineTx`, `bindTx`, `DirtyPathMask`,
//         `createHistory`, `txArray*`, and Concurrent Isolated `UiSession`s)
// ---------------------------------------------------------------------------

interface ElmHeaderSlice {
  count: number;
  step: number;
}

interface ElmTodo {
  id: number;
  done: boolean;
  points: number;
}

interface ElmRootState {
  header: ElmHeaderSlice;
  todos: ElmTodo[];
}

let headerRenderRuns: number = 0;
let recordedFxLog: number = 0;

const addWithFxTx = defineTx((d: Draft<ElmHeaderSlice>, mult: number, fx: Fx) => {
  d.count += d.step * mult;
  fx.run(() => {
    recordedFxLog += 1;
  });
});

function ElmHeaderView(h: Focus<ElmHeaderSlice>) {
  headerRenderRuns += 1;
  return (
    <View value={1000} onPress={bindTx(h, addWithFxTx, 3)}>
      <Text>{`H:${h.count}`}</Text>
    </View>
  );
}

function ElmAppView(s: Focus<ElmRootState>) {
  return (
    <View>
      <ElmHeaderView h={$focus(s.header)} />
      <For each={$focus(s.todos)} key={(t: ElmTodo) => t.id}>
        {(todo: Focus<ElmTodo>, idx: number) => (
          <View
            value={2000 + idx}
            onPress={$tx(todo, (d) => {
              d.done = !d.done;
              d.points += 10;
            })}
          >
            <Text>{`${todo.id}:${todo.done ? 1 : 0}:${todo.points}`}</Text>
          </View>
        )}
      </For>
    </View>
  );
}

function testComposableElmHistoryAndIsolatedSessions(): void {
  resetSessions();
  headerRenderRuns = 0;
  recordedFxLog = 0;

  // 1. Headless pure unit test via `runTxPure`
  const pureRes = runTxPure({ count: 5, step: 4 }, addWithFxTx, 2);
  assertEq(pureRes.state.count, 13, "runTxPure updated slice state");
  assertEq(pureRes.effects.length, 1, "runTxPure captured post-commit Fx without executing");
  assertEq(recordedFxLog, 0, "Fx not executed until flushed");

  // 2. Variable-length degraded array helpers
  const arr0 = [10, 20];
  const arr1 = txArrayPush(arr0, 30);
  assertEq(arr1.join(","), "10,20,30", "txArrayPush");
  const arr2 = txArraySplice(arr1, 1, 1, 99);
  assertEq(arr2.join(","), "10,99,30", "txArraySplice");
  const arr3 = txArrayPop(arr2);
  assertEq(arr3.join(","), "10,99", "txArrayPop");
  assertEq(arr0.join(","), "10,20", "immutable array helpers never mutate input");

  // 3. Two concurrent isolated `mountElmApp` sessions (multi-window ready!)
  const hostA = createTreeMockHost(false);
  const hostB = createTreeMockHost(false);
  const historyA = createHistory<ElmRootState>(8);

  const appA = mountElmApp<ElmRootState>({
    init: () => ({
      header: { count: 1, step: 2 },
      todos: [
        { id: 10, done: false, points: 5 },
        { id: 20, done: false, points: 8 },
      ],
    }),
    view: ElmAppView,
    host: hostA,
  });

  const appB = mountElmApp<ElmRootState>({
    init: () => ({
      header: { count: 100, step: 5 },
      todos: [{ id: 10, done: true, points: 50 }],
    }),
    view: ElmAppView,
    host: hostB,
  });

  let headerNodeA = 0;
  let todo1NodeA = 0;
  hostA.nodes.forEach((n) => {
    if (!n.alive) return;
    if (n.props[PROP_VALUE] === 1000) headerNodeA = n.id;
    if (n.props[PROP_VALUE] === 2001) todo1NodeA = n.id;
  });

  historyA.checkpoint(appA.peekState());
  const runsBeforeTodoClick = headerRenderRuns;

  // Click Todo #1 in App A -> `DirtyPathMask` MUST skip `ElmHeaderView`!
  assertTrue(appA.press(todo1NodeA), "pressed Todo #1 in App A");
  assertEq(headerRenderRuns, runsBeforeTodoClick, "DirtyPathMask O(1) skipped untouched ElmHeaderView");
  assertEq(appA.peekState().todos[1].done, true, "App A Todo #1 toggled");
  assertEq(appA.peekState().todos[1].points, 18, "App A Todo #1 points updated");
  assertEq(appB.peekState().header.count, 100, "App B session remained 100% isolated");

  // Click Header in App A -> executes `addWithFxTx` + post-commit `Fx`!
  historyA.checkpoint(appA.peekState());
  assertTrue(appA.press(headerNodeA), "pressed Header in App A");
  assertEq(appA.peekState().header.count, 7, "bindTx updated header count (1 + 2*3)");
  assertEq(recordedFxLog, 1, "transactional Fx executed post-commit");
  assertEq(headerRenderRuns, runsBeforeTodoClick + 1, "ElmHeaderView rendered when header dirty");

  // Undo twice + Redo once via `createHistory` O(1) CoW snapshots
  const sUndo1 = historyA.undo(appA.peekState());
  appA.replaceState(sUndo1);
  assertEq(appA.peekState().header.count, 1, "first undo restored header");
  assertEq(appA.peekState().todos[1].done, true, "first undo kept Todo #1");

  const sUndo2 = historyA.undo(appA.peekState());
  appA.replaceState(sUndo2);
  assertEq(appA.peekState().todos[1].done, false, "second undo restored initial Todo #1");

  const sRedo1 = historyA.redo(appA.peekState());
  appA.replaceState(sRedo1);
  assertEq(appA.peekState().todos[1].points, 18, "redo re-applied Todo #1");

  appA.dispose();
  appB.dispose();
}

// ---------------------------------------------------------------------------
// Test 7: Event-Driven `subscriptions` (`timeout`, `interval`, `onKey`, `task` Abort, `listen`)
// ---------------------------------------------------------------------------

interface SubTestState {
  mode: string;
  toastOpen: boolean;
  toastDismissals: number;
  heartbeats: number;
  keyHits: number;
  queryId: number;
  fetchedVal: number;
  streamSum: number;
}

let abortedQueries: number = 0;
let activeStreamEmit: ((v: number) => void) | null = null;
let streamUnsubCount: number = 0;
const pendingResolvers: Array<(v: number) => void> = [];

const onToastTimeoutTx = defineTx((d: Draft<SubTestState>) => {
  d.toastOpen = false;
  d.toastDismissals += 1;
});

const onHeartbeatTx = defineTx((d: Draft<SubTestState>, _now: number) => {
  d.heartbeats += 1;
});

const onKeyHitTx = defineTx((d: Draft<SubTestState>) => {
  d.keyHits += 1;
});

const onTaskDoneTx = defineTx((d: Draft<SubTestState>, res: Result<number, unknown>) => {
  if (res.ok) {
    d.fetchedVal = res.value;
  }
});

const onStreamValTx = defineTx((d: Draft<SubTestState>, v: number) => {
  d.streamSum += v;
});

function subTestSubscriptions(s: Focus<SubTestState>, sub: SubBuilder): void {
  if (s.toastOpen) {
    sub.timeout("toast", 500, bindTx(s, onToastTimeoutTx));
  }
  if (s.mode === "fft") {
    sub.interval("hb", 100, bindTx(s, onHeartbeatTx));
    sub.onKey("A", bindTx(s, onKeyHitTx));
    sub.listen<number>(
      "mic-stream",
      (emit) => {
        activeStreamEmit = emit;
        return () => {
          activeStreamEmit = null;
          streamUnsubCount += 1;
        };
      },
      bindTx(s, onStreamValTx)
    );
  }
  if (s.queryId > 0) {
    sub.task<number, number>(
      "search",
      s.queryId,
      (qid, signal) => {
        signal.addEventListener("abort", () => {
          abortedQueries += 1;
        });
        return new Promise<number>((resolve) => {
          pendingResolvers.push((mult: number) => resolve(qid * mult));
        });
      },
      bindTx(s, onTaskDoneTx)
    );
  }
}

function SubTestView(s: Focus<SubTestState>) {
  return (
    <View w={100} h={40}>
      <Text>{`${s.mode}:${s.heartbeats}:${s.fetchedVal}:${s.streamSum}`}</Text>
    </View>
  );
}

function testSubscriptionsAndIdleZeroPolling(): void {
  resetSessions();
  abortedQueries = 0;
  activeStreamEmit = null;
  streamUnsubCount = 0;
  pendingResolvers.length = 0;

  const host = createTreeMockHost(false);
  const app = mountElmApp<SubTestState>({
    init: () => ({
      mode: "home",
      toastOpen: false,
      toastDismissals: 0,
      heartbeats: 0,
      keyHits: 0,
      queryId: 0,
      fetchedVal: 0,
      streamSum: 0,
    }),
    view: SubTestView,
    subscriptions: subTestSubscriptions,
    host,
  });

  const commitsAfterMount = host.stats.commits;
  // 100% idle frame -> 0 subscription polling, 0 view calls, 0 commits!
  assertEq(app.tick(16), false, "mountElmApp skips idle frame when no timers/frames/txs pending");
  assertEq(host.stats.commits, commitsAfterMount, "0 host commits during idle frame");

  // Enter `fft` + arm `toastOpen` + start `queryId=1`
  app.replaceState({ ...app.peekState(), mode: "fft", toastOpen: true, queryId: 1 });
  assertTrue(activeStreamEmit !== null, "listen() subscribed on entering fft");

  assertTrue(app.key("A", "click"), "scoped onKey('A') handled");
  assertEq(app.peekState().keyHits, 1, "onKey incremented keyHits");

  app.tick(120);
  assertEq(app.peekState().heartbeats, 1, "interval fired after 100ms");

  // Cancel `toastOpen` early (at 200ms < 500ms) AND supersede `queryId=1` with `queryId=2`!
  app.replaceState({ ...app.peekState(), toastOpen: false, queryId: 2 });
  assertEq(abortedQueries, 1, "changing task deps automatically aborted stale queryId=1");
  app.tick(700);
  assertEq(app.peekState().toastDismissals, 0, "timeout auto-cancelled when toastOpen became false");

  // Emit external stream value & re-arm toastOpen to completion
  if (activeStreamEmit) {
    activeStreamEmit(42);
    app.flush(710);
  }
  assertEq(app.peekState().streamSum, 42, "listen() delivered external event through $tx");

  app.replaceState({ ...app.peekState(), toastOpen: true });
  app.tick(1250);
  assertEq(app.peekState().toastOpen, false, "timeout fired at deadline and cleared toastOpen");
  assertEq(app.peekState().toastDismissals, 1, "timeout fired once");

  // Leave `fft` -> `listen` cleanup runs automatically!
  app.replaceState({ ...app.peekState(), mode: "home" });
  assertEq(streamUnsubCount, 1, "listen() ran unsubscribe cleanup automatically on leaving fft");
  assertEq(app.key("A", "click"), false, "onKey('A') inactive after leaving fft");

  app.dispose();
  assertEq(app.tick(1400), false, "tick on disposed app returns false");
  assertEq(app.flush(1400), false, "flush on disposed app returns false");
}

// ---------------------------------------------------------------------------
// Test 8: PocketJS Clean Layering (`animateNodeProp`, `createKineticScroller`, `hitRect`)
// ---------------------------------------------------------------------------

interface HitSliderState {
  ratioPermille: number;
}

function HitSliderView(s: Focus<HitSliderState>) {
  return (
    <View
      x={100}
      y={50}
      w={200}
      h={40}
      value={777}
      hitRect={{ x: 100, y: 50, w: 200, h: 40 }}
      onPanMove={$tx(s, (d, ev: GestureEvent) => {
        d.ratioPermille = Math.round(ev.rx * 1000);
      })}
    />
  );
}

function testPocketAnimationKineticsAndHitRect(): void {
  resetSessions();
  resetPocketAdapter();

  // 1. `animateNodeProp` / `cancelNodeAnim` delegate directly to `host.animate` / `host.cancelAnim`
  const host = createTreeMockHost(false);
  const ctx = createUiSession(host, 32, 32, 16);
  const nid = host.createNode(0);
  const animId = animateNodeProp(ctx, nid, PROP_TRANSLATE_X, 180, { dur: 300, easing: EASING_SPRING });
  assertEq(host.stats.animations, 1, "animateNodeProp delegated to native host.animate");
  assertEq(host.nodes.get(nid)!.props[PROP_TRANSLATE_X], 180, "mock host recorded animated target");
  cancelNodeAnim(ctx, animId);

  // 2. `createKineticScroller` 6-state physics (`tracking` -> `fling` -> `spring` -> `idle`)
  const scroller = createKineticScroller({ max: () => 300 });
  scroller.beginDrag();
  assertEq(scroller.state(), "tracking", "kinetic scroller enters tracking on beginDrag");
  scroller.drag(40);
  assertEq(scroller.offset(), 40, "kinetic scroller tracks direct finger drag");
  scroller.endDrag(600);
  assertTrue(scroller.isMoving(), "kinetic scroller enters momentum fling on release");
  for (let i = 0; i < 180 && scroller.isMoving(); i = i + 1) {
    scroller.step(1);
  }
  assertEq(scroller.isMoving(), false, "kinetic scroller settled cleanly to idle");
  assertEq(scroller.state(), "idle", "kinetic scroller state is idle after settle");
  assertTrue(scroller.offset() >= 0 && scroller.offset() <= 300, "kinetic scroller stayed within bounds");

  // 3. Explicit `hitRect={{ x: 100, y: 50, w: 200, h: 40 }}` computes exact `ev.rx = 0.75`
  //    at touch `x = 250` WITHOUT needing `ui.layoutOf`!
  const sliderHost = createTreeMockHost(false);
  const sliderApp = mountElmApp<HitSliderState>({
    init: () => ({ ratioPermille: 0 }),
    view: HitSliderView,
    host: sliderHost,
  });
  let sliderNode = 0;
  sliderHost.nodes.forEach((n) => {
    if (n.alive && n.props[PROP_VALUE] === 777) sliderNode = n.id;
  });
  assertTrue(sliderNode > 0, "mounted slider node with hitRect");

  pumpPocketTouch(1, 120, 70, sliderNode, 10);
  pumpPocketTouch(1, 250, 70, sliderNode, 26); // dx = +130 (> 10px pan slop), x=250 in [100..300] -> rx = 0.75!
  pumpPocketTouch(0, 250, 70, sliderNode, 42);
  sliderApp.flush(42);
  assertEq(sliderApp.peekState().ratioPermille, 750, "explicit hitRect computed exact rx=0.75 without layoutOf");
  sliderApp.dispose();
}

// ---------------------------------------------------------------------------
// Test 9: Unboxed `: f32` + `Float32Array` Physics & Desktop Demo Host Parity
// ---------------------------------------------------------------------------

const testF32Pos: Float32Array = new Float32Array(8);
const testF32Vel: Float32Array = new Float32Array(8);

function stepF32Particles(steps: number): f32 {
  for (let i = 0; i < 8; i = i + 1) {
    testF32Pos[i] = i * 1.5;
    testF32Vel[i] = 0.5;
  }
  const dt: f32 = 0.016666668;
  for (let s = 0; s < steps; s = s + 1) {
    for (let i = 0; i < 8; i = i + 1) {
      let x: f32 = testF32Pos[i];
      let v: f32 = testF32Vel[i];
      const force: f32 = Math.sin(x * 0.25) - v * 0.1;
      v = v + force * dt;
      x = x + v * dt;
      testF32Pos[i] = x;
      testF32Vel[i] = v;
    }
  }
  let sum: f32 = 0;
  for (let i = 0; i < 8; i = i + 1) {
    const p: f32 = testF32Pos[i];
    sum = sum + Math.sqrt(p * p + 1.0);
  }
  return sum;
}

function testDesktopDemoAndF32HostParity(): void {
  const energy = stepF32Particles(30);
  assertTrue(energy > 40 && energy < 50, "unboxed :f32 + Float32Array physics finite & accurate");

  const treeHost = createTreeMockHost(false);
  const fastHost = createFastBufferHost(256);
  const framesTree = runDesktopDemo(90, treeHost);
  const framesFast = runDesktopDemo(90, fastHost);
  assertEq(framesTree, 90, "Desktop Demo advanced 90 frames on TreeMockHost");
  assertEq(framesFast, 90, "Desktop Demo advanced 90 frames on FastBufferHost");
  const treeHash = checksumScene(treeHost) | 0;
  const fastHash = checksumFastHost(fastHost) | 0;
  assertEq(treeHash, fastHash, "TreeMockHost and FastBufferHost produce identical 32-bit scene checksum");
  assertTrue(treeHash !== 0, "non-zero deterministic v4 Desktop Demo checksum");
}

function scheduleAsyncSubTaskVerification(): void {
  resetSessions();
  abortedQueries = 0;
  pendingResolvers.length = 0;

  const host = createTreeMockHost(false);
  const app = mountElmApp<SubTestState>({
    init: () => ({
      mode: "home",
      toastOpen: false,
      toastDismissals: 0,
      heartbeats: 0,
      keyHits: 0,
      queryId: 1,
      fetchedVal: 0,
      streamSum: 0,
    }),
    view: SubTestView,
    subscriptions: subTestSubscriptions,
    host,
  });

  // Supersede queryId=1 with queryId=2 -> aborts queryId=1
  app.replaceState({ ...app.peekState(), queryId: 2 });
  assertEq(abortedQueries, 1, "async verify: queryId=1 aborted");
  assertEq(pendingResolvers.length, 2, "async verify: both task resolvers captured");

  const resolveStale = pendingResolvers[0];
  const resolveActive = pendingResolvers[1];
  resolveStale(10);
  resolveActive(100);

  Promise.resolve().then(() => {
    app.flush(1300);
    assertEq(
      app.peekState().fetchedVal,
      200,
      "active sub.task delivered result while stale aborted task was ignored"
    );
    app.dispose();
  });
}

function runAllTests(): string {
  testDirtyCheckElision();
  testShowLifecycle();
  testKeyedAndIndexedLists();
  testSwitchMatchAndSlot();
  testMultiInstanceTailwindAndLazyText();
  testComposableElmHistoryAndIsolatedSessions();
  testSubscriptionsAndIdleZeroPolling();
  testPocketAnimationKineticsAndHitRect();
  testDesktopDemoAndF32HostParity();
  scheduleAsyncSubTaskVerification();
  return "ALL_PERCEUS_UI_TESTS_PASSED";
}

const verdict = runAllTests();
if (typeof print === "function") {
  print(verdict);
}
verdict;
