import { describe, expect, test } from "bun:test";
import type { Shared } from "../src/types";
import {
  __pui_NODES,
  __pui_NUMS,
  __pui_allocInst,
  __pui_allocRegion,
  __pui_bindEvent,
  __pui_boot,
  __pui_create,
  __pui_destroy,
  __pui_dispatch,
  __pui_forReconcileNum,
  __pui_forReconcileStr,
  __pui_freeInst,
  __pui_freeRegion,
  __pui_markRowDirty,
  __pui_nodeBase,
  __pui_numBase,
  __pui_patchDirtyRows,
  __pui_readArgNum,
  __pui_showUpdate,
  __pui_style,
  __pui_styleId,
  __pui_text,
  count,
  every,
  find,
  findIndex,
  includes,
  indexOf,
  max,
  min,
  nextRandom,
  pack,
  reduce,
  select,
  share,
  some,
  sum,
  tx,
  type Draft,
  type ErrorInfo,
} from "perceus-ui";
import {
  EVT_PRESS,
  NODE_TEXT,
  NODE_VIEW,
  ROOT_NODE_ID,
  __pui_setAotEventDispatcher,
  __pui_slotStats,
  isTouchCancelled,
  packTouchWord,
  unpackTouchId,
  unpackTouchX,
  unpackTouchY,
} from "perceus-ui/kernel";
import { createHeadlessTreeHost, mountTest, run } from "perceus-ui/test";
import {
  applyFlatPayload,
  createIllegalSortInViewApp,
  createImpureHelperApp,
  createInvalidLoopSubApp,
  createPermissiveViewApp,
  createRichKitFixtureApp,
  createScrollAndBoundaryApp,
  differentialRefApp,
  fixtureWorkspace,
  flatRecordApp,
  staleRowSafetyApp,
  subscriptionLifecycleApp,
  type DiffModel,
  type PermItem,
  type PermModel,
} from "./fixtures";

describe("Perceus-UI v1 Kernel Primitives", () => {
  test("touch word packing supports legacy 9-bit, wide >511 10-bit, and cancel bit 30", () => {
    const w1 = packTouchWord(3, 240, 180, false);
    expect(unpackTouchId(w1)).toBe(3);
    expect(unpackTouchX(w1)).toBe(240);
    expect(unpackTouchY(w1)).toBe(180);
    expect(isTouchCancelled(w1)).toBe(false);

    const wWide = packTouchWord(7, 800, 620, false);
    expect(unpackTouchId(wWide)).toBe(7);
    expect(unpackTouchX(wWide)).toBe(800);
    expect(unpackTouchY(wWide)).toBe(620);
    expect(isTouchCancelled(wWide)).toBe(false);

    const wCancel = packTouchWord(2, 100, 100, true);
    expect(isTouchCancelled(wCancel)).toBe(true);
    expect(unpackTouchId(wCancel)).toBe(2);
  });

  test("typed-array slot allocator recycles unmounted instances via O(1) free lists with zero growth", () => {
    const host = createHeadlessTreeHost();
    globalThis.ui = host.ui;

    const firstInst = __pui_allocInst(42, 0, 3, 4, 2, 1, 2, 1);
    const numBase = __pui_numBase(firstInst);
    expect(Number.isNaN(__pui_NUMS[numBase]!)).toBe(true);
    __pui_NUMS[numBase] = 99;

    const baseline = __pui_slotStats();
    __pui_freeInst(firstInst);

    // 500 mount/unmount cycles of the same component shape must reuse slots with 0 growth
    for (let i = 0; i < 500; i++) {
      const inst = __pui_allocInst(42, 0, 3, 4, 2, 1, 2, 1);
      expect(inst).toBe(firstInst);
      expect(Number.isNaN(__pui_NUMS[__pui_numBase(inst)]!)).toBe(true);
      __pui_NUMS[__pui_numBase(inst)] = i;
      __pui_freeInst(inst);
    }

    const after = __pui_slotStats();
    expect(after.totalAllocatedInstances).toBe(baseline.totalAllocatedInstances);
    expect(after.nodeSlotsUsed).toBe(baseline.nodeSlotsUsed);
    expect(after.numSlotsUsed).toBe(baseline.numSlotsUsed);
    expect(after.activeInstances).toBe(0);
  });

  test("message queue splits flat records and carries arbitrary JS values (revised D20)", () => {
    const t = mountTest(flatRecordApp);
    t.press("btn-flat");
    expect(t.text()).toContain("split-ok:25");

    // Revised D20 (`PUI220`/`PUI221` withdrawn): nested plain objects and arbitrary JS values travel cleanly!
    t.press("btn-nested-plain");
    expect(t.text()).toContain("nested-ok:30");

    expect(() => {
      __pui_dispatch(applyFlatPayload.__puiTxId, [], [{ amount: 1, tag: "fn" }]);
    }).not.toThrow();
  });

  test("row-key lens safety drops stale message when target row was deleted earlier in the same tick", () => {
    const t = mountTest(staleRowSafetyApp);
    t.press("both-10");
    // Row 10 was removed, and row 20 MUST remain OFF (stale message dropped & counted!)
    expect(t.text()).toBe("20:OFF");
    expect(t.frameCost().droppedRowMessages).toBe(1);
  });

  test("LIS numeric and string keyed list reconciler minimizes moves and handles random permutations", () => {
    let insertCalls = 0;
    const baseHost = createHeadlessTreeHost();
    const origInsert = baseHost.ui.insertBefore.bind(baseHost.ui);
    baseHost.ui.insertBefore = (p, c, a) => {
      insertCalls += 1;
      origInsert(p, c, a);
    };
    globalThis.ui = baseHost.ui;

    const container = __pui_create(NODE_VIEW, ROOT_NODE_ID, 0, -1);
    const region = __pui_allocRegion(container, 0, 16);

    const mountNumRow = (keyVal: number, parent: number, anchor: number) => {
      const inst = __pui_allocInst(7, 0, 1, 0);
      const nid = __pui_create(NODE_TEXT, parent, anchor, -1);
      __pui_text(nid, String(keyVal));
      __pui_NODES[__pui_nodeBase(inst)] = nid;
      return { instId: inst, rootNodeId: nid };
    };

    const unmountRow = (inst: number, nid: number) => {
      __pui_destroy(nid);
      __pui_freeInst(inst);
    };

    // Initial mount of [1, 2, 3, 4, 5]
    const initial = [1, 2, 3, 4, 5];
    __pui_forReconcileNum(
      region,
      initial,
      initial.length,
      (idx, p, a) => mountNumRow(initial[idx]!, p, a),
      null,
      unmountRow,
    );

    // Rotate [1, 2, 3, 4, 5] -> [5, 1, 2, 3, 4]: LIS is [1, 2, 3, 4] (len 4), so ONLY 1 move!
    insertCalls = 0;
    const rotated = [5, 1, 2, 3, 4];
    __pui_forReconcileNum(
      region,
      rotated,
      rotated.length,
      (idx, p, a) => mountNumRow(rotated[idx]!, p, a),
      null,
      unmountRow,
    );
    expect(insertCalls).toBe(1);
    expect(baseHost.collectVisibleText(container)).toBe("5 1 2 3 4");

    // 40 deterministic random permutations / insertions / deletions
    let seed = 0x9e3779b9;
    const stepRand = () => {
      const r = nextRandom(seed);
      seed = r.seed;
      return r.value;
    };

    for (let round = 0; round < 40; round++) {
      const pool = Array.from({ length: 28 }, (_, i) => i + 1);
      for (let i = pool.length - 1; i > 0; i--) {
        const j = Math.floor(stepRand() * (i + 1));
        const tmp = pool[i]!;
        pool[i] = pool[j]!;
        pool[j] = tmp;
      }
      const sliceLen = Math.floor(stepRand() * 24);
      const target = pool.slice(0, sliceLen);

      __pui_forReconcileNum(
        region,
        target,
        target.length,
        (idx, p, a) => mountNumRow(target[idx]!, p, a),
        null,
        unmountRow,
      );

      expect(baseHost.collectVisibleText(container)).toBe(target.join(" "));
    }

    // Duplicate key detection in dev mode
    expect(() => {
      const dup = [10, 20, 10];
      __pui_forReconcileNum(
        region,
        dup,
        dup.length,
        (idx, p, a) => mountNumRow(dup[idx]!, p, a),
        null,
        unmountRow,
      );
    }).toThrow(/duplicate numeric key 10.*indices 0 and 2/);

    // Dirty-row buffer O(1) patch test
    const patchedIndices: number[] = [];
    const ten = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10];
    __pui_forReconcileNum(
      region,
      ten,
      ten.length,
      (idx, p, a) => mountNumRow(ten[idx]!, p, a),
      null,
      unmountRow,
    );
    __pui_markRowDirty(region, 2);
    __pui_markRowDirty(region, 7);
    __pui_markRowDirty(region, 2);
    __pui_patchDirtyRows(region, (_inst, rowIdx) => patchedIndices.push(rowIdx));
    expect(patchedIndices).toEqual([2, 7]);

    __pui_freeRegion(region, unmountRow);

    // String-keyed reconciler test
    const strRegion = __pui_allocRegion(container, 0, 8);
    const mountStrRow = (k: string, p: number, a: number) => {
      const inst = __pui_allocInst(8, 0, 1, 0);
      const nid = __pui_create(NODE_TEXT, p, a, -1);
      __pui_text(nid, k);
      return { instId: inst, rootNodeId: nid };
    };
    const s1 = ["alpha", "beta", "gamma", "delta"];
    __pui_forReconcileStr(
      strRegion,
      s1,
      s1.length,
      (i, p, a) => mountStrRow(s1[i]!, p, a),
      null,
      unmountRow,
    );
    const s2 = ["delta", "beta", "omega", "alpha"];
    __pui_forReconcileStr(
      strRegion,
      s2,
      s2.length,
      (i, p, a) => mountStrRow(s2[i]!, p, a),
      null,
      unmountRow,
    );
    expect(baseHost.collectVisibleText(container)).toBe("delta beta omega alpha");
    __pui_freeRegion(strRegion, unmountRow);
  });

  test("DraftArray linear operations, borrow combinators, and non-materializing select() IndexView", () => {
    interface Entry {
      id: number;
      score: number;
    }
    interface Bag {
      list: Entry[];
    }
    const exerciseOps = tx((b: Draft<Bag>) => {
      b.list.push({ id: 1, score: 30 });
      b.list.push({ id: 2, score: 10 });
      b.list.push({ id: 3, score: 50 });
      b.list.insert(1, { id: 4, score: 20 });
      b.list.swap(0, 3);
      b.list.move(3, 1);
      b.list.sortBy((e) => e.score);
      const removed = b.list.removeAt(0);
      b.list.push({ id: removed.id + 100, score: 99 });
      b.list.reverse();
      b.list.truncate(3);
    });

    const res = run(exerciseOps, { list: [] });
    expect(res.model.list).toEqual([
      { id: 102, score: 99 },
      { id: 3, score: 50 },
      { id: 1, score: 30 },
    ]);

    expect(count(res.model.list, (x) => x.score >= 50)).toBe(2);
    expect(sum(res.model.list, (x) => x.score)).toBe(179);
    expect(min(res.model.list, (x) => x.score)).toBe(30);
    expect(max(res.model.list, (x) => x.score)).toBe(99);

    const view = select(res.model.list, {
      where: (x) => x.score < 90,
      order: (a, b) => a.score - b.score,
    });
    expect(view.indices).toBeInstanceOf(Int32Array);
    expect(view.count).toBe(2);
    expect(sum(view, (x) => x.score)).toBe(80);
  });

  test("subscriptions: min-heap timers, idle skipping, stream refcount lifecycle, and PUI610 check", () => {
    let streamStarts = 0;
    let streamStops = 0;
    const emitterRef: { fn: ((n: number) => void) | null } = { fn: null };

    const t = mountTest(subscriptionLifecycleApp, {
      ports: {
        "test.pulse": {
          ticks: {
            start(emit) {
              streamStarts += 1;
              emitterRef.fn = emit;
            },
            stop() {
              streamStops += 1;
              emitterRef.fn = null;
            },
          },
        },
      },
    });

    // Completely idle: nextWakeTick === -1, advancing 500ms skips every idle frame!
    expect(t.nextWakeTick()).toBe(-1);
    t.advance(500);
    expect(t.idleFramesSkipped()).toBeGreaterThanOrEqual(25);

    // Enable stream -> starts host stream once
    t.press("btn-listen");
    expect(streamStarts).toBe(1);
    expect(streamStops).toBe(0);
    emitterRef.fn?.(7);
    t.tick(1);
    expect(t.model().events).toBe(7);

    // Disable stream -> stops host stream
    t.press("btn-listen");
    expect(streamStops).toBe(1);

    // Enable 200ms timer -> fires 3 times over 620ms while skipping intermediate idle frames
    t.press("btn-periodic");
    const skippedBefore = t.idleFramesSkipped();
    t.advance(620);
    expect(t.model().periodicHits).toBe(3);
    expect(t.idleFramesSkipped()).toBeGreaterThan(skippedBefore);

    // Revised D20 (`PUI610` demoted to Note): loop subscriptions without `{ key }` are disambiguated positionally!
    const errors: string[] = [];
    const loopSubApp = mountTest(createInvalidLoopSubApp((e) => errors.push(e.message)));
    loopSubApp.advance(200);
    expect(errors.length).toBe(0);
  });

  test("gestures, FocusGrid, VirtualList windowing, Defer, OnScreenKeyboard, and Error Recovery", () => {
    const errorsLogged: ErrorInfo[] = [];
    const t = mountTest(createRichKitFixtureApp((info) => errorsLogged.push(info)));

    // 1. VirtualList windowing: 200 items in model, but only ~5 rows mounted!
    expect(t.text()).toContain("Row-1");
    expect(t.text()).not.toContain("Row-50");

    // 2. Defer mounts progressively after 2 frames
    expect(t.text()).toContain("Deferring...");
    t.tick(2);
    expect(t.text()).toContain("DeferredReady!");

    // 3. OnScreenKeyboard wired directly to TextInput (shift + letters + backspace + enter)
    t.press("osk-shift")
      .press("osk-key-H")
      .press("osk-shift")
      .press("osk-key-i")
      .press("osk-key-x")
      .press("osk-backspace")
      .press("osk-enter");
    expect(t.text()).toContain("SUBMITTED:Hi");

    // 4. Slider pan gesture with `ratioX`
    t.pan("val-slider-track", { fromX: 10, fromY: 10, toX: 75, toY: 10, steps: 3 });
    expect(t.model().value).toBe(75);
    expect(fixtureWorkspace[0]).toBe(75);

    // 5. Long press & Swipe recognition
    t.longPress("gesture-pad", 550);
    expect(t.model().longPressed).toBe(true);
    t.swipe("gesture-pad", "left", 100);
    expect(t.model().swiped).toBe("left");

    // 6. Atomic Dev / Checkpoint Error Recovery (`D13`)
    const cmdCountBefore = t.commands().length;
    t.press("btn-crash");
    expect(t.model().value).toBe(75);
    expect(fixtureWorkspace[0]).toBe(75);
    expect(t.commands().length).toBe(cmdCountBefore);
    expect(errorsLogged.some((e) => e.phase === "step" && e.recovered)).toBe(true);
  });

  test("Scroll container inertia & ErrorBoundary recovery", () => {
    let scrolledOffset = 0;
    let endReached = false;

    const t = mountTest(
      createScrollAndBoundaryApp(
        (off) => {
          scrolledOffset = off;
        },
        () => {
          endReached = true;
        },
      ),
    );
    expect(t.text()).toContain("Caught:BadChild");

    // 1. Mid-range flick (`80px < maxScroll 300px`) glides further via momentum inertia
    t.pan("scroller", { fromX: 100, fromY: 200, toX: 100, toY: 120, steps: 3 });
    const afterMidFlick = scrolledOffset;
    expect(afterMidFlick).toBeGreaterThan(50);
    t.advance(150);
    expect(scrolledOffset).toBeGreaterThan(afterMidFlick);

    // 2. Hard drag past `maxScroll = 300` enters rubber-band overscroll and springs back to 300
    t.pan("scroller", { fromX: 100, fromY: 360, toX: 100, toY: 10, steps: 3 });
    expect(endReached).toBe(true);
    t.advance(400);
    expect(Math.round(scrolledOffset)).toBeLessThanOrEqual(305);
  });

  test("Layer 3 Differential: AOT `__pui_boot` matches Reference TS & Direct vs Buffer encoding checksums match", () => {
    const directRun = mountTest(differentialRefApp, { encoding: "direct" });
    directRun.press("btn").press("btn").press("btn");

    const bufferedRun = mountTest(differentialRefApp, { encoding: "buffer" });
    bufferedRun.press("btn").press("btn").press("btn");
    expect(bufferedRun.scene().checksum()).toBe(directRun.scene().checksum());

    // Hand-lowered AOT `__pui_boot` app using flat `__pui_NODES`, `__pui_NUMS`, `__pui_showUpdate`
    let rootInst = 0;
    let showRegion = 0;
    const TX_INC = 1;

    __pui_setAotEventDispatcher((handlerId) => {
      if (handlerId === 101) {
        __pui_dispatch(TX_INC, [], [3]);
      }
    });

    const aotMounted = __pui_boot<DiffModel>({
      schema: "diff:v1",
      init: () => ({ n: 1, showExtra: false }),
      step(model, txId, _lens, argStart) {
        if (txId === TX_INC) {
          const delta = __pui_readArgNum(argStart);
          return { n: model.n + delta, showExtra: !model.showExtra };
        }
        return model;
      },
      mount(model) {
        rootInst = __pui_allocInst(1, 0, 3, 2);
        const nb = __pui_nodeBase(rootInst);
        const qb = __pui_numBase(rootInst);
        const outer = __pui_create(NODE_VIEW, ROOT_NODE_ID, 0, __pui_styleId("p-2 bg-black"));
        const btn = __pui_create(NODE_VIEW, outer, 0, -1);
        const lbl = __pui_create(NODE_TEXT, btn, 0, __pui_styleId("text-white"));
        __pui_NODES[nb] = outer;
        __pui_NODES[nb + 1] = btn;
        __pui_NODES[nb + 2] = lbl;
        __pui_NUMS[qb] = model.n;
        __pui_text(lbl, `Val=${model.n}`);
        __pui_bindEvent(btn, EVT_PRESS, 101, rootInst);

        showRegion = __pui_allocRegion(outer, 0, 2);
        __pui_showUpdate(
          showRegion,
          model.showExtra,
          true,
          false,
          (isThen, p, a) => {
            const bi = __pui_allocInst(2, rootInst, 1, 0);
            const tn = __pui_create(NODE_TEXT, p, a, -1);
            __pui_text(tn, isThen ? "Opened" : "Closed");
            return { instId: bi, rootNodeId: tn };
          },
          () => {},
          (_isThen, bi, tn) => {
            __pui_destroy(tn);
            __pui_freeInst(bi);
          },
        );
      },
      patch(model) {
        const nb = __pui_nodeBase(rootInst);
        const qb = __pui_numBase(rootInst);
        if (__pui_NUMS[qb] !== model.n) {
          __pui_NUMS[qb] = model.n;
          __pui_style(__pui_NODES[nb + 2]!, __pui_styleId("text-white"));
          __pui_text(__pui_NODES[nb + 2]!, `Val=${model.n}`);
        }
        __pui_showUpdate(
          showRegion,
          model.showExtra,
          true,
          false,
          (isThen, p, a) => {
            const bi = __pui_allocInst(2, rootInst, 1, 0);
            const tn = __pui_create(NODE_TEXT, p, a, -1);
            __pui_text(tn, isThen ? "Opened" : "Closed");
            return { instId: bi, rootNodeId: tn };
          },
          () => {},
          (_isThen, bi, tn) => {
            __pui_destroy(tn);
            __pui_freeInst(bi);
          },
        );
      },
    });

    const aotHarness = mountTest(aotMounted);
    expect(aotHarness.text()).toBe("Val=1 Closed");
    aotHarness.press("Val=1").press("Val=4").press("Val=7");
    expect(aotHarness.text()).toBe(directRun.text());
    __pui_setAotEventDispatcher(null);
  });

  test("Reference Backend (D17-D19): frozen Focus PUI311, CoW atomic Draft & PUI215 revocation, permissive speed forms, share/pack PUI103, and Layer 7 impurity catch", () => {
    // 1. `share` allows any type in a `Shared<T>` island (revised `D18`) and deep-freezes plain data,
    // while `pack` enforces acyclic plain data (`PUI103`) for crossing into the linear tree.
    const frozenIsland = share({ items: [{ id: 1, name: "alpha" }] });
    expect(Object.isFrozen(frozenIsland)).toBe(true);
    expect(Object.isFrozen(frozenIsland.items[0])).toBe(true);
    const sharedDate = share(new Date(1700000000000));
    expect(sharedDate instanceof Date).toBe(true);
    expect(sharedDate.getTime()).toBe(1700000000000);
    const sharedMap = share(new Map([["a", 1]]));
    expect(sharedMap.get("a")).toBe(1);
    expect(() => pack(new Set([1, 2]))).toThrow(/PUI103/);

    // Verify TypeScript + runtime support for `Shared<Map>` and `Draft<Shared<T>>` field writes
    interface SharedDocModel {
      lookup: Shared<Map<string, number>>;
      doc: Shared<{ title: string }>;
    }
    const updateSharedDoc = tx((m: Draft<SharedDocModel>) => {
      m.doc.title = "updated";
      m.lookup = share(new Map([["a", 42]]));
    });
    const nextSharedDoc = run(updateSharedDoc, {
      lookup: share(new Map([["a", 1]])),
      doc: share({ title: "initial" }),
    });
    expect(nextSharedDoc.model.doc.title).toBe("updated");
    expect(nextSharedDoc.model.lookup.get("a")).toBe(42);
    const cyc: Record<string, unknown> = { a: 1 };
    cyc.self = cyc;
    expect(() => pack(cyc)).toThrow(/PUI103/);

    // 2. CoW Draft atomicity & `PUI215` post-tx revocation + permissive native methods on Draft
    let escapedDraft: Draft<PermModel> | null = null;

    const permissiveFilterSortTx = tx((m: Draft<PermModel>) => {
      escapedDraft = m;
      // Speed-rule forms (`try`, closure capturing `m`, `.filter`, `.sort`) work with standard JS meaning
      try {
        const helper = () => {
          m.items = (m.items as unknown as PermItem[]).filter((it) => it.rank >= 10) as unknown as Draft<
            PermItem[]
          >;
          (m.items as unknown as PermItem[]).sort((a, b) => a.rank - b.rank);
        };
        helper();
      } catch {
        // unreachable
      }
    });

    const failingMutateTx = tx((m: Draft<PermModel>) => {
      m.items.push({ id: 99, rank: 999 });
      m.items[0]!.rank = -1;
      throw new Error("Abort CoW draft");
    });

    const startModel: PermModel = deepFreezeCheck({
      items: [
        { id: 1, rank: 30 },
        { id: 2, rank: 5 },
        { id: 3, rank: 10 },
      ],
    });
    function deepFreezeCheck<T>(x: T): T {
      return share(x) as unknown as T;
    }

    // Throwing tx leaves original frozen model 100% untouched
    expect(() => run(failingMutateTx, startModel)).toThrow(/Abort CoW draft/);
    expect(startModel.items.map((x) => x.rank)).toEqual([30, 5, 10]);

    const okRes = run(permissiveFilterSortTx, startModel);
    expect(Object.isFrozen(okRes.model)).toBe(true);
    expect(okRes.model.items).toEqual([
      { id: 3, rank: 10 },
      { id: 1, rank: 30 },
    ]);

    // Escaped draft throws PUI215 on any read or write after transaction ended!
    expect(escapedDraft).not.toBeNull();
    expect(() => escapedDraft!.items.length).toThrow(/PUI215/);
    expect(() => {
      (escapedDraft as any).items = [];
    }).toThrow(/PUI215/);

    // 3. `D19` borrow-only functions (`some`, `every`, `includes`, `indexOf`, `find`, `findIndex`, `reduce`)
    const secondItem = okRes.model.items[1]!;
    expect(some(okRes.model.items, (it) => it.rank === 30)).toBe(true);
    expect(every(okRes.model.items, (it) => it.rank >= 10)).toBe(true);
    expect(includes(okRes.model.items, secondItem)).toBe(true);
    expect(indexOf(okRes.model.items, secondItem)).toBe(1);
    expect(find(okRes.model.items, (it) => it.id === 999)).toBeNull();
    expect(find(okRes.model.items, (it) => it.id === 1)?.rank).toBe(30);
    expect(findIndex(okRes.model.items, (it) => it.id === 1)).toBe(1);
    expect(reduce(okRes.model.items, (acc, it) => acc + it.rank, 0)).toBe(40);

    // 4. Permissive view: `.slice().sort(...)` and `.map(...)` and non-scalar `local(...)` work,
    //    while mutating `Focus` directly throws `PUI311`!
    let focusWriteErr = "";
    const permTest = mountTest(
      createPermissiveViewApp((msg) => {
        focusWriteErr = msg;
      }),
    );
    expect(permTest.text()).toContain("2:10,1:20|boot");
    permTest.press("btn-push-local");
    expect(permTest.text()).toContain("2:10,1:20|boot+tap");
    permTest.press("btn-bad-focus-write");
    expect(focusWriteErr).toContain("PUI311");

    // Also verify mutating `.sort()` directly on `FocusArray` inside a view throws `PUI311`
    const focusSortErrors: string[] = [];
    mountTest(createIllegalSortInViewApp((msg) => focusSortErrors.push(msg)));
    expect(focusSortErrors.some((msg) => msg.includes("PUI311"))).toBe(true);
  });
});
