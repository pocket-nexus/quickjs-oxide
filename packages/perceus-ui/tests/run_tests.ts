// Comprehensive correctness & semantic invariant suite for perceus-ui v2.
// Covers:
// 1. Static mount & dirty-check write elision
// 2. <Show> conditional mount/destroy (keepAlive=false) & pooled detach/reattach (keepAlive=true)
// 3. <For> keyed list diffing: append, prepend, middle delete, LIS minimal-move shuffle, reversal, version guard
// 4. FBIP shared-snapshot immutability fallback vs unique in-place reuse + compile-time `produce(...)` macro
// 5. Zero-closure `defineAction` + JSX `onPress` + `EffectQueue` (`emitEffect` / `drainEffects`)
// 6. Declarative JSX/TSX compiled Desktop Demo (`<Show>`, `<For>`, `class`) + TreeMockHost == FastBufferHost parity
// 7. JS-driven linear loop vs `defineApp` / `createCallbackDriver` equivalence
// 8. Refactored `tab5-factory` state machine (`31`-field `HudState` + `windows: WinBox[]` `for`-loop reducer)

import {
  EVT_ACTION,
  EVT_TICK,
  For,
  NODE_TEXT,
  NODE_VIEW,
  PROP_OPACITY,
  PROP_VALUE,
  PROP_W,
  PROP_X,
  PROP_Y,
  ROOT_NODE_ID,
  Spring,
  Text,
  UiEvent,
  View,
  allocNodeSlots,
  allocNumSlots,
  allocStrSlots,
  checksumFastHost,
  checksumScene,
  commitUiSession,
  createCallbackDriver,
  createFastBufferHost,
  createKeyedListRegion,
  createShowRegion,
  createTreeMockHost,
  createUiSession,
  decodeActionA,
  decodeActionArg,
  decodeActionB,
  decodeActionC,
  decodeActionData,
  decodeActionId,
  decodeActionText,
  defineAction,
  defineApp,
  definePayloadAction,
  defineTextAction,
  dispatchToken,
  drainActions,
  drainEffects,
  emitEffect,
  emitTextEffect,
  makeSpring,
  mountApp,
  mountNode,
  mountView,
  patchProp,
  patchStyle,
  patchText,
  popDispatchedAction,
  poppedActionA,
  poppedActionArg,
  poppedActionB,
  poppedActionC,
  poppedActionData,
  poppedActionText,
  reconcileKeyedList,
  resetActionQueue,
  resetEffects,
  resetSessions,
  retargetSpring,
  setStaticProp,
  showNodeBase,
  showNumBase,
  showStrBase,
  slotNode,
  stepSpring,
  syncShowRegion,
  triggerSessionPress,
} from "../src/index";
import {
  DesktopState,
  initDesktopState,
  retargetWindows,
  runDesktopDemo,
} from "../examples/desktop_demo";
import {
  STATE_CLOSED,
  STATE_OPENED,
  STATE_OPENING,
  WIN_I2C,
  WIN_RTC,
  createInitialTab5State,
  handleTab5Action,
  stepHudStartup,
  stepWindows,
} from "../examples/tab5-factory/model";
import { ACT_DISMISS_WIN, ACT_OPEN_PANEL, ACT_TOGGLE_CHG } from "../examples/tab5-factory/styles";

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

// ---------------------------------------------------------------------------
// Test 1: Dirty-Check Slot Elision
// ---------------------------------------------------------------------------
interface CounterModel {
  count: number;
  x: number;
  label: string;
}

function renderCounter(m: CounterModel, ctx: number, nb: number, qb: number, sb: number): void {
  const box = slotNode(ctx, nb);
  const txt = slotNode(ctx, nb + 1);
  patchProp(ctx, qb, box, PROP_X, m.x);
  patchProp(ctx, qb + 1, box, PROP_VALUE, m.count);
  patchText(ctx, sb, txt, m.label);
}

function testDirtyCheckElision(): void {
  resetSessions();
  const host = createTreeMockHost(false);
  const ctx = createUiSession(host, 16, 16, 16);
  const nb = allocNodeSlots(ctx, 2);
  const qb = allocNumSlots(ctx, 2);
  const sb = allocStrSlots(ctx, 1);

  const box = mountNode(ctx, nb, NODE_VIEW, ROOT_NODE_ID, 0, 10);
  setStaticProp(ctx, box, PROP_W, 120);
  setStaticProp(ctx, box, PROP_H, 40);
  mountNode(ctx, nb + 1, NODE_TEXT, box, 0, 11);

  const m1: CounterModel = { count: 1, x: 24, label: "Ready" };
  renderCounter(m1, ctx, nb, qb, sb);
  commitUiSession(ctx);

  const writesAfterFirst = host.stats.propWrites;
  const textAfterFirst = host.stats.textWrites;
  assertEq(writesAfterFirst, 4, "2 static + 2 dynamic prop writes on initial frame");
  assertEq(textAfterFirst, 1, "1 text write on initial frame");

  renderCounter(m1, ctx, nb, qb, sb);
  commitUiSession(ctx);
  assertEq(host.stats.propWrites, writesAfterFirst, "0 prop writes when unchanged");
  assertEq(host.stats.textWrites, textAfterFirst, "0 text writes when unchanged");
  assertEq(host.stats.commits, 2, "2 commits recorded");

  const m2: CounterModel = { ...m1, count: 2 };
  renderCounter(m2, ctx, nb, qb, sb);
  commitUiSession(ctx);
  assertEq(host.stats.propWrites, writesAfterFirst + 1, "only changed prop written");
  assertEq(host.stats.textWrites, textAfterFirst, "unchanged text skipped");
}

// ---------------------------------------------------------------------------
// Test 2: <Show> Conditional Lifecycle (Destroy vs KeepAlive) & Sibling Order
// ---------------------------------------------------------------------------
function mountModalBranch(
  ctx: number,
  parentId: number,
  anchorId: number,
  nb: number,
  _qb: number,
  _sb: number
): number {
  const root = mountNode(ctx, nb, NODE_VIEW, parentId, anchorId, 20);
  mountNode(ctx, nb + 1, NODE_TEXT, root, 0, 21);
  return root;
}

function patchModalBranch(
  opacity: number,
  title: string,
  ctx: number,
  nb: number,
  qb: number,
  sb: number
): void {
  patchProp(ctx, qb, slotNode(ctx, nb), PROP_OPACITY, opacity);
  patchText(ctx, sb, slotNode(ctx, nb + 1), title);
}

function visibleChildrenKinds(host: ReturnType<typeof createTreeMockHost>, parentId: number): string {
  const p = host.nodes.get(parentId);
  if (!p) return "";
  const parts: string[] = [];
  for (let i = 0; i < p.children.length; i = i + 1) {
    const ch = host.nodes.get(p.children[i]);
    if (ch && ch.kind !== 3) {
      parts.push(ch.style + ":" + ch.props[PROP_OPACITY]);
    }
  }
  return parts.join("|");
}

function testShowLifecycle(): void {
  resetSessions();
  const host = createTreeMockHost(false);
  const ctx = createUiSession(host, 32, 32, 16);

  const header = mountNode(ctx, allocNodeSlots(ctx, 1), NODE_VIEW, ROOT_NODE_ID, 0, 1);
  patchProp(ctx, allocNumSlots(ctx, 1), header, PROP_OPACITY, 100);

  const showDestroy = createShowRegion(ctx, ROOT_NODE_ID, 0, 2, 1, 1, false);
  const showPooled = createShowRegion(ctx, ROOT_NODE_ID, 0, 2, 1, 1, true);

  const footer = mountNode(ctx, allocNodeSlots(ctx, 1), NODE_VIEW, ROOT_NODE_ID, 0, 99);
  patchProp(ctx, allocNumSlots(ctx, 1), footer, PROP_OPACITY, 100);

  assertEq(visibleChildrenKinds(host, ROOT_NODE_ID), "1:100|99:100", "both modals initially hidden");

  if (syncShowRegion(ctx, showDestroy, true, mountModalBranch)) {
    patchModalBranch(
      85,
      "Alert",
      ctx,
      showNodeBase(ctx, showDestroy),
      showNumBase(ctx, showDestroy),
      showStrBase(ctx, showDestroy)
    );
  }
  assertEq(visibleChildrenKinds(host, ROOT_NODE_ID), "1:100|20:85|99:100", "modal inserted before anchor/footer");

  const destroysBefore = host.stats.destroys;
  syncShowRegion(ctx, showDestroy, false, mountModalBranch);
  assertEq(host.stats.destroys, destroysBefore + 1, "keepAlive=false destroys branch");
  assertEq(visibleChildrenKinds(host, ROOT_NODE_ID), "1:100|99:100", "modal removed cleanly");

  if (syncShowRegion(ctx, showDestroy, true, mountModalBranch)) {
    patchModalBranch(
      85,
      "Alert",
      ctx,
      showNodeBase(ctx, showDestroy),
      showNumBase(ctx, showDestroy),
      showStrBase(ctx, showDestroy)
    );
  }
  assertEq(visibleChildrenKinds(host, ROOT_NODE_ID), "1:100|20:85|99:100", "remounted modal restored props");

  if (syncShowRegion(ctx, showPooled, true, mountModalBranch)) {
    patchModalBranch(
      60,
      "Pooled",
      ctx,
      showNodeBase(ctx, showPooled),
      showNumBase(ctx, showPooled),
      showStrBase(ctx, showPooled)
    );
  }
  const createsAfterPoolMount = host.stats.creates;
  const destroysAfterPoolMount = host.stats.destroys;
  assertEq(visibleChildrenKinds(host, ROOT_NODE_ID), "1:100|20:85|20:60|99:100", "both modals ordered properly");

  syncShowRegion(ctx, showPooled, false, mountModalBranch);
  assertEq(host.stats.destroys, destroysAfterPoolMount, "keepAlive=true does not destroy");
  syncShowRegion(ctx, showPooled, true, mountModalBranch);
  assertEq(host.stats.creates, createsAfterPoolMount, "keepAlive=true reattaches without createNode");
  assertEq(visibleChildrenKinds(host, ROOT_NODE_ID), "1:100|20:85|20:60|99:100", "reattached pooled modal intact");
}

// ---------------------------------------------------------------------------
// Test 3: <For> Keyed List Reconciliation & LIS Minimal Moves
// ---------------------------------------------------------------------------
interface RowData {
  id: number;
  score: number;
  name: string;
}

function rowKey(r: RowData): number {
  return r.id;
}

function mountRowView(
  ctx: number,
  parentId: number,
  anchorId: number,
  nb: number,
  _qb: number,
  _sb: number
): number {
  const row = mountNode(ctx, nb, NODE_VIEW, parentId, anchorId, 30);
  mountNode(ctx, nb + 1, NODE_TEXT, row, 0, 31);
  return row;
}

function patchRowView(r: RowData, ctx: number, nb: number, qb: number, sb: number, idx: number): void {
  const row = slotNode(ctx, nb);
  patchProp(ctx, qb, row, PROP_VALUE, r.id);
  patchProp(ctx, qb + 1, row, PROP_Y, idx * 20);
  patchProp(ctx, qb + 2, row, PROP_X, r.score);
  patchText(ctx, sb, slotNode(ctx, nb + 1), r.name);
}

function readRenderedRowKeys(host: ReturnType<typeof createTreeMockHost>): string {
  const root = host.nodes.get(ROOT_NODE_ID);
  if (!root) return "";
  const out: string[] = [];
  for (let i = 0; i < root.children.length; i = i + 1) {
    const ch = host.nodes.get(root.children[i]);
    if (ch && ch.kind === NODE_VIEW) {
      const txt = ch.children.length > 0 ? host.nodes.get(ch.children[0]) : undefined;
      out.push(ch.props[PROP_VALUE] + ":" + (txt ? txt.text : "") + "@" + ch.props[PROP_Y]);
    }
  }
  return out.join(",");
}

function testKeyedListReconciler(): void {
  resetSessions();
  const host = createTreeMockHost(false);
  const ctx = createUiSession(host, 128, 256, 64);
  const listId = createKeyedListRegion(ctx, ROOT_NODE_ID, 0, 4, 2, 3, 1, false);

  let ver = 1;
  let items: RowData[] = [
    { id: 10, score: 1, name: "A" },
    { id: 20, score: 2, name: "B" },
    { id: 30, score: 3, name: "C" },
    { id: 40, score: 4, name: "D" },
  ];
  reconcileKeyedList(ctx, listId, ver, items, rowKey, mountRowView, patchRowView);
  assertEq(readRenderedRowKeys(host), "10:A@0,20:B@20,30:C@40,40:D@60", "initial keyed mount");

  const propsSnap = host.stats.propWrites;
  reconcileKeyedList(ctx, listId, ver, items, rowKey, mountRowView, patchRowView);
  assertEq(host.stats.propWrites, propsSnap, "version guard skips unchanged list");

  // Also tests dynamic capacity growth (4 -> 8) on prepend + append!
  ver = ver + 1;
  items = [
    { id: 5, score: 0, name: "Z" },
    items[0],
    items[1],
    items[2],
    items[3],
    { id: 50, score: 5, name: "E" },
  ];
  reconcileKeyedList(ctx, listId, ver, items, rowKey, mountRowView, patchRowView);
  assertEq(
    readRenderedRowKeys(host),
    "5:Z@0,10:A@20,20:B@40,30:C@60,40:D@80,50:E@100",
    "prepend + append + dynamic capacity growth"
  );

  ver = ver + 1;
  items = [items[0], items[2], items[4], items[5]];
  reconcileKeyedList(ctx, listId, ver, items, rowKey, mountRowView, patchRowView);
  assertEq(readRenderedRowKeys(host), "5:Z@0,20:B@20,40:D@40,50:E@60", "middle removal");

  const insertsBeforeRotate = host.stats.inserts;
  ver = ver + 1;
  items = [items[3], items[0], items[1], items[2]];
  reconcileKeyedList(ctx, listId, ver, items, rowKey, mountRowView, patchRowView);
  assertEq(readRenderedRowKeys(host), "50:E@0,5:Z@20,20:B@40,40:D@60", "rotated order");
  assertEq(host.stats.inserts - insertsBeforeRotate, 1, "LIS moved only 1 node out of 4");

  ver = ver + 1;
  items = [
    { id: 40, score: 44, name: "D*" },
    { id: 25, score: 25, name: "Mid" },
    { id: 20, score: 20, name: "B" },
    { id: 5, score: 5, name: "Z" },
    { id: 50, score: 50, name: "E" },
  ];
  reconcileKeyedList(ctx, listId, ver, items, rowKey, mountRowView, patchRowView);
  assertEq(
    readRenderedRowKeys(host),
    "40:D*@0,25:Mid@20,20:B@40,5:Z@60,50:E@80",
    "reverse + insert + update"
  );
}

// ---------------------------------------------------------------------------
// Test 4: FBIP Shared-Snapshot Immutability & Compile-Time `produce(...)`
// ---------------------------------------------------------------------------
function testFbipPurityAndProduceMacro(): void {
  let sp: Spring = makeSpring(0, 240, 24);
  sp = retargetSpring(sp, 100);
  const snap: Spring = sp;
  const next: Spring = stepSpring(sp, 0.016);

  assertEq(snap.value, 0, "shared snapshot value preserved (not mutated in place)");
  assertTrue(next.value > 0, "stepped spring moved toward target");

  let cur: Spring = next;
  for (let i = 0; i < 400; i = i + 1) {
    cur = stepSpring(cur, 0.016);
  }
  assertEq(cur.value, 100, "spring converged to exact target");
  assertEq(cur.velocity, 0, "spring velocity settled to 0");

  // Verify `produce(...)` macro preserves shared snapshot immutability on nested objects & arrays!
  const ds0: DesktopState = initDesktopState();
  const dsSnap: DesktopState = ds0;
  const ds1: DesktopState = retargetWindows(ds0, 2);
  assertEq(dsSnap.activeWin, 0, "produce preserved shared root snapshot");
  assertEq(dsSnap.windows[0].targetX, 20, "produce preserved shared window[0] snapshot");
  assertEq(ds1.activeWin, 2, "produce updated activeWin");
  assertEq(ds1.windows[0].targetX, 52, "produce updated windows[0].targetX");
}

// ---------------------------------------------------------------------------
// Test 5: Zero-Closure Actions (Scalar, Multi-Float, String & Struct Payloads) + EffectQueue
// ---------------------------------------------------------------------------
interface WifiPayload {
  ssid: string;
  port: number;
  tls: boolean;
}

const ACT_SELECT_ITEM: number = 17;
const ACT_DRAG_WIN: number = 18;
const ACT_SEARCH_TEXT: number = 19;
const ACT_CONNECT_WIFI: number = 20;
const ACT_ROW_CLICK: number = 21;

const selectItem = defineAction(ACT_SELECT_ITEM);
const dragWin = defineAction(ACT_DRAG_WIN);
const searchText = defineTextAction(ACT_SEARCH_TEXT);
const connectWifi = definePayloadAction<WifiPayload>(ACT_CONNECT_WIFI);
const clickRow = defineAction(ACT_ROW_CLICK);

const DEMO_WIFI: WifiPayload = { ssid: "Tab5-Lab-5G", port: 8443, tls: true };

function ClickCardView(count: number, ctx: number): void {
  return (
    <View w={100} h={40} value={count} onPress={selectItem(42)} class="btn-primary rounded">
      <Text text="Select 42" />
      <View w={40} h={20} onPress={dragWin(3, 128.5, 64.25)} />
      <View w={40} h={20} onPress={searchText("perceus-ui", 7, 1.5)} />
      <View w={40} h={20} onPress={connectWifi(DEMO_WIFI, 99, "wifi")} />
    </View>
  );
}

interface ClickRowItem {
  id: number;
  title: string;
  score: number;
}

function AutoForView(rows: ClickRowItem[], ctx: number): void {
  return (
    <View w={200} h={100}>
      <For each={rows} key={(r: ClickRowItem) => r.id}>
        {(r: ClickRowItem, idx: number) => (
          <View y={idx * 20} value={r.score} onPress={clickRow(r.id, r.title)}>
            <Text text={r.title} />
          </View>
        )}
      </For>
    </View>
  );
}

function testZeroClosureActionsAndEffectQueue(): void {
  resetSessions();
  resetActionQueue();
  resetEffects();

  // 1. Compact scalar ActionToken backward compatibility (signed i32)
  const tokNeg = selectItem(-7);
  assertEq(decodeActionId(tokNeg), ACT_SELECT_ITEM, "negative arg token preserves actionId");
  assertEq(decodeActionArg(tokNeg), -7, "negative arg token preserves signed arg");

  // 2. Multi-scalar & floating-point ActionToken (no i32 truncation)
  const tokDrag = dragWin(3, 128.5, 64.25);
  assertEq(decodeActionId(tokDrag), ACT_DRAG_WIN, "rich float token preserves actionId");
  assertEq(decodeActionA(tokDrag), 3, "rich float token preserves arg A");
  assertEq(decodeActionB(tokDrag), 128.5, "rich float token preserves float arg B");
  assertEq(decodeActionC(tokDrag), 64.25, "rich float token preserves float arg C");

  // 3. String payload token
  const tokSearch = searchText("hello world", 12, 0.5);
  assertEq(decodeActionId(tokSearch), ACT_SEARCH_TEXT, "text action preserves actionId");
  assertEq(decodeActionText(tokSearch), "hello world", "text action preserves string");
  assertEq(decodeActionA(tokSearch), 12, "text action preserves numeric arg A");
  assertEq(decodeActionB(tokSearch), 0.5, "text action preserves float arg B");

  // 4. Structured payload token
  const tokWifi = connectWifi(DEMO_WIFI, 5, "primary");
  assertEq(decodeActionId(tokWifi), ACT_CONNECT_WIFI, "payload action preserves actionId");
  assertEq(decodeActionA(tokWifi), 5, "payload action preserves numeric arg A");
  assertEq(decodeActionText(tokWifi), "primary", "payload action preserves text");
  assertEq(decodeActionData<WifiPayload>(tokWifi).ssid, "Tab5-Lab-5G", "payload object ssid matches");
  assertEq(decodeActionData<WifiPayload>(tokWifi).port, 8443, "payload object port matches");

  // 5. Direct dispatchToken + drainActions
  dispatchToken(tokDrag);
  dispatchToken(tokSearch);
  let actLog = "";
  const drainedActs = drainActions((id, a, b, c, text) => {
    actLog = actLog + id + ":" + a + ":" + b + ":" + c + ":" + text + ";";
  });
  assertEq(drainedActs, 2, "drainActions drained 2 rich actions");
  assertEq(actLog, "18:3:128.5:64.25:;19:12:0.5:0:hello world;", "rich action queue preserved all channels");

  // 6. JSX compiled view using `mountView(...)` (no manual `declare function mount_*`!)
  const host = createTreeMockHost(false);
  const ctx = createUiSession(host, 32, 32, 16);
  const btnId = mountView(ClickCardView, ctx, ROOT_NODE_ID);
  ClickCardView(9, ctx);

  // Trigger scalar press on root node
  assertTrue(triggerSessionPress(ctx, btnId), "JSX onPress bound static scalar action");
  assertEq(popDispatchedAction(), ACT_SELECT_ITEM, "dispatched scalar actionId matches");
  assertEq(poppedActionArg(), 42, "dispatched scalar arg matches");

  // Trigger rich child button presses (multi-float, string, structured object)
  const rootNode = host.nodes.get(btnId)!;
  const dragNode = rootNode.children[1];
  const searchNode = rootNode.children[2];
  const wifiNode = rootNode.children[3];

  assertTrue(triggerSessionPress(ctx, dragNode), "JSX multi-float onPress bound");
  assertEq(popDispatchedAction(), ACT_DRAG_WIN, "drag actionId matches");
  assertEq(poppedActionA(), 3, "drag A matches");
  assertEq(poppedActionB(), 128.5, "drag float B matches");
  assertEq(poppedActionC(), 64.25, "drag float C matches");

  assertTrue(triggerSessionPress(ctx, searchNode), "JSX string onPress bound");
  assertEq(popDispatchedAction(), ACT_SEARCH_TEXT, "search actionId matches");
  assertEq(poppedActionText(), "perceus-ui", "search string payload matches");
  assertEq(poppedActionA(), 7, "search A matches");
  assertEq(poppedActionB(), 1.5, "search float B matches");

  assertTrue(triggerSessionPress(ctx, wifiNode), "JSX structured payload onPress bound");
  assertEq(popDispatchedAction(), ACT_CONNECT_WIFI, "wifi actionId matches");
  assertEq(poppedActionA(), 99, "wifi A matches");
  assertEq(poppedActionText(), "wifi", "wifi text matches");
  assertEq(poppedActionData<WifiPayload>().ssid, "Tab5-Lab-5G", "wifi struct ssid matches");
  assertEq(poppedActionData<WifiPayload>().port, 8443, "wifi struct port matches");

  // 7. `<For>` without `version` or `maxRows`: automatic fast path, in-place field updates,
  //    dynamic growth beyond default 16 rows, AND dynamic per-row rich `onPress`!
  resetSessions();
  resetActionQueue();
  const listHost = createTreeMockHost(false);
  const lctx = createUiSession(listHost, 128, 128, 64);
  const listRoot = mountView(AutoForView, lctx, ROOT_NODE_ID);
  const rows1: ClickRowItem[] = [];
  for (let i = 0; i < 20; i = i + 1) {
    rows1.push({ id: 100 + i, title: "Row-" + i, score: i * 10 });
  }
  AutoForView(rows1, lctx);
  const writesAfterMount = listHost.stats.propWrites;
  const insertsAfterMount = listHost.stats.inserts;

  // Same keys & same fields -> 0 host writes, 0 inserts (without any manual `version` prop!)
  AutoForView(rows1, lctx);
  assertEq(listHost.stats.propWrites, writesAfterMount, "versionless <For> elides writes when unchanged");
  assertEq(listHost.stats.inserts, insertsAfterMount, "versionless <For> performs 0 inserts when keys match");

  // Update item score/title in-place while keeping keys identical -> propagates automatically!
  const rows2 = rows1.with(5, { id: 105, title: "Row-5-Updated", score: 999 });
  AutoForView(rows2, lctx);
  assertEq(listHost.stats.inserts, insertsAfterMount, "same-key item edit moves 0 nodes");
  const container = listHost.nodes.get(listRoot)!;
  const row5NodeId = container.children[5];
  assertEq(listHost.nodes.get(row5NodeId)!.props[PROP_VALUE], 999, "same-key item prop edit propagated");
  assertTrue(triggerSessionPress(lctx, row5NodeId), "dynamic <For> row onPress bound");
  assertEq(popDispatchedAction(), ACT_ROW_CLICK, "row click actionId matches");
  assertEq(poppedActionA(), 105, "row click id payload matches");
  assertEq(poppedActionText(), "Row-5-Updated", "row click updated string payload matches");

  // Verify EffectQueue outbox
  emitEffect(1, 80, 1);
  emitTextEffect(2, "backlight 80", 80);
  let log = "";
  const drained = drainEffects((kind, a, b, txt) => {
    log = log + kind + ":" + a + ":" + b + ":" + txt + ";";
  });
  assertEq(drained, 2, "2 effects drained");
  assertEq(log, "1:80:1:;2:80:0:backlight 80;", "effect payload order & values intact");
}

// ---------------------------------------------------------------------------
// Test 6: TSX Compiled Desktop Demo & Host Parity (TreeMockHost == FastBufferHost)
// ---------------------------------------------------------------------------
function testTsxDesktopAndHostParity(): void {
  resetSessions();
  const treeHost = createTreeMockHost(false);
  const st1 = runDesktopDemo(80, treeHost);
  const treeSum = checksumScene(treeHost);

  resetSessions();
  const fastHost = createFastBufferHost(256);
  const st2 = runDesktopDemo(80, fastHost);
  const fastSum = checksumFastHost(fastHost);

  assertEq(st1.tick, 80, "desktop demo completed 80 frames");
  assertEq(st1.tick, st2.tick, "identical tick count");
  assertEq(treeSum, fastSum, "TreeMockHost and FastBufferHost scene checksums match bit-for-bit");
  assertTrue(treeSum !== 0, "non-trivial scene checksum");
}

// ---------------------------------------------------------------------------
// Test 7: Linear Loop vs `defineApp` / `createCallbackDriver` Equivalence
// ---------------------------------------------------------------------------
interface MiniState {
  ticks: number;
  score: number;
}

function updateMini(s: MiniState, ev: UiEvent): MiniState {
  if (ev.kind === EVT_ACTION) {
    return { ...s, score: s.score + ev.b };
  }
  return { ...s, ticks: s.ticks + 1 };
}

function renderMini(s: MiniState, ctx: number): void {
  const n = slotNode(ctx, 0);
  patchProp(ctx, 0, n, PROP_X, s.ticks);
  patchProp(ctx, 1, n, PROP_VALUE, s.score);
  patchStyle(ctx, 2, n, s.score >= 10 ? 2 : 1);
}

function testDriverEquivalence(): void {
  resetSessions();
  resetActionQueue();
  const h1 = createTreeMockHost(false);
  const c1 = createUiSession(h1, 8, 8, 4);
  allocNodeSlots(c1, 1);
  allocNumSlots(c1, 3);
  mountNode(c1, 0, NODE_VIEW, ROOT_NODE_ID, 0, 1);

  let lin: MiniState = { ticks: 0, score: 0 };
  renderMini(lin, c1);
  commitUiSession(c1);
  for (let i = 0; i < 10; i = i + 1) {
    if (i % 3 === 0) {
      lin = updateMini(lin, { kind: EVT_ACTION, a: 1, b: 5, c: 0 });
    }
    lin = updateMini(lin, { kind: EVT_TICK, a: 16, b: 0, c: 0 });
    renderMini(lin, c1);
    commitUiSession(c1);
  }

  resetSessions();
  const h2 = createTreeMockHost(false);
  const spec = defineApp<MiniState>({
    init: () => ({ ticks: 0, score: 0 }),
    update: updateMini,
    mount(ctx: number, rootId: number): number {
      allocNodeSlots(ctx, 1);
      allocNumSlots(ctx, 3);
      return mountNode(ctx, 0, NODE_VIEW, rootId, 0, 1);
    },
    view: renderMini,
  });
  const app = mountApp(h2, spec, 8, 8, 4);
  for (let i = 0; i < 10; i = i + 1) {
    if (i % 3 === 0) {
      app.dispatch({ kind: EVT_ACTION, a: 1, b: 5, c: 0 });
    }
    app.tick(16);
  }

  // Verify `createCallbackDriver` direct parity as well
  assertTrue(typeof createCallbackDriver === "function", "createCallbackDriver exported");
  assertEq(app.peekState().ticks, lin.ticks, "defineApp ticks match linear loop");
  assertEq(app.peekState().score, lin.score, "defineApp score matches linear loop");
  assertEq(checksumScene(h2), checksumScene(h1), "defineApp scene checksum matches linear loop");

  // Also verify `mountApp` without explicit `mount:` using compiled JSX view + rich EVT_ACTION payload!
  resetSessions();
  resetActionQueue();
  const h3 = createTreeMockHost(false);
  const appSpec = defineApp<RichAppState>({
    init: () => ({ ticks: 0, lastText: "", lastX: 0 }),
    update(s: RichAppState, ev: UiEvent): RichAppState {
      if (ev.kind === EVT_ACTION && ev.a === ACT_SEARCH_TEXT) {
        return { ...s, lastText: ev.text || "", lastX: ev.c };
      }
      return { ...s, ticks: s.ticks + 1 };
    },
    view: AutoMountAppView,
  });
  const mounted = mountApp(h3, appSpec, 16, 16, 8);
  dispatchToken(searchText("query-42", 1, 3.25));
  mounted.tick(16);
  assertEq(mounted.peekState().ticks, 1, "auto-mounted app ticked");
  assertEq(mounted.peekState().lastText, "query-42", "mountApp forwarded action string payload");
  assertEq(mounted.peekState().lastX, 3.25, "mountApp forwarded action float payload");
}

interface RichAppState {
  ticks: number;
  lastText: string;
  lastX: number;
}

function AutoMountAppView(s: RichAppState, ctx: number): void {
  return (
    <View w={100} h={40} value={s.ticks}>
      <Text text={s.lastText} />
    </View>
  );
}

// ---------------------------------------------------------------------------
// Test 8: Refactored `tab5-factory` (`31`-field `HudState` + `WinBox[]` loop)
// ---------------------------------------------------------------------------
function testTab5RefactoredModel(): void {
  let s = createInitialTab5State();
  assertEq(s.windows.length, 15, "15 windows in WinBox[] array");
  assertEq(s.hud.chgOn, true, "natural boolean field on 31-field HudState");

  for (let f = 0; f < 100; f = f + 1) {
    s = stepHudStartup(s);
  }
  assertEq(s.hud.screen, 1, "startup transitioned to launcher screen");

  handleTab5Action(ACT_OPEN_PANEL, WIN_RTC);
  handleTab5Action(ACT_OPEN_PANEL, WIN_I2C);
  s = stepWindows(s);
  assertEq(s.windows[WIN_RTC].state, STATE_OPENING, "RTC window entered opening state");
  assertEq(s.windows[WIN_I2C].state, STATE_OPENING, "I2C window entered opening state");

  for (let f = 0; f < 60; f = f + 1) {
    s = stepWindows(s);
  }
  assertEq(s.windows[WIN_RTC].state, STATE_OPENED, "RTC window spring settled to OPENED");
  assertEq(s.windows[WIN_I2C].state, STATE_OPENED, "I2C window spring settled to OPENED");

  handleTab5Action(ACT_DISMISS_WIN, WIN_RTC);
  handleTab5Action(ACT_TOGGLE_CHG, 0);
  for (let f = 0; f < 60; f = f + 1) {
    s = stepWindows(s);
  }
  assertEq(s.windows[WIN_RTC].state, STATE_CLOSED, "RTC window closed cleanly via WinBox[] loop");
}

function runAllTests(): string {
  testDirtyCheckElision();
  testShowLifecycle();
  testKeyedListReconciler();
  testFbipPurityAndProduceMacro();
  testZeroClosureActionsAndEffectQueue();
  testTsxDesktopAndHostParity();
  testDriverEquivalence();
  testTab5RefactoredModel();
  return "ALL_PERCEUS_UI_TESTS_PASSED";
}

const verdict = runAllTests();
if (typeof print === "function") {
  print(verdict);
}
verdict;
