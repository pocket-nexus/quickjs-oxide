"use strict";
// Equivalent 3,000-frame Fine-Grained Signal / Effect / Closure Reactive Baseline
// (SolidJS-style `createRoot` + `createSignal` + `createMemo` + `createEffect` + `batch` + `<Show>` + `<For>`).
// Drives the EXACT same `FastBufferHost` scene, physics, and frame schedule as `bench_perceus_ui.ts`
// and produces the bit-for-bit IDENTICAL 32-bit `checksumFastHost(host) | 0`!

const NODE_VIEW = 0;
const NODE_TEXT = 1;
const NODE_ANCHOR = 3;
const ROOT_NODE_ID = 1;

const PROP_X = 0;
const PROP_Y = 1;
const PROP_W = 2;
const PROP_H = 3;
const PROP_OPACITY = 4;
const PROP_SCALE_X = 5;
const PROP_SCALE_Y = 6;
const PROP_BG_COLOR = 8;
const PROP_VALUE = 13;
const PROP_COUNT = 16;

const STYLE_DESKTOP = 1;
const STYLE_TOPBAR = 2;
const STYLE_WIN = 3;
const STYLE_WIN_FOCUSED = 4;
const STYLE_TOAST = 5;
const STYLE_ROW = 6;
const STYLE_ROW_DONE = 7;

function hashStr(h, s) {
  let acc = h | 0;
  for (let i = 0; i < s.length; i = i + 1) {
    acc = Math.imul(acc ^ s.charCodeAt(i), 16777619) | 0;
  }
  return acc;
}

function createFastBufferHost(maxNodes) {
  const kindBuf = new Int32Array(maxNodes);
  const aliveBuf = new Uint8Array(maxNodes);
  const parentBuf = new Int32Array(maxNodes);
  const firstChild = new Int32Array(maxNodes);
  const lastChild = new Int32Array(maxNodes);
  const prevSib = new Int32Array(maxNodes);
  const nextSib = new Int32Array(maxNodes);
  const styleBuf = new Int32Array(maxNodes);
  const textHashBuf = new Int32Array(maxNodes);
  const propBuf = new Float64Array(maxNodes * PROP_COUNT);
  const freeIds = new Int32Array(maxNodes);
  let freeTop = 0;
  let highWater = 2;

  styleBuf.fill(-1);
  aliveBuf[ROOT_NODE_ID] = 1;
  kindBuf[ROOT_NODE_ID] = NODE_VIEW;

  function unlinkChild(parentId, childId) {
    if (parentBuf[childId] !== parentId) return;
    const p = prevSib[childId];
    const n = nextSib[childId];
    if (p !== 0) nextSib[p] = n;
    else firstChild[parentId] = n;
    if (n !== 0) prevSib[n] = p;
    else lastChild[parentId] = p;
    prevSib[childId] = 0;
    nextSib[childId] = 0;
    parentBuf[childId] = 0;
  }

  const host = {
    kindBuf,
    aliveBuf,
    parentBuf,
    firstChild,
    lastChild,
    prevSib,
    nextSib,
    styleBuf,
    textHashBuf,
    propBuf,
    opCount: 0,
    commitCount: 0,
    createNode(kind) {
      let id;
      if (freeTop > 0) {
        freeTop = freeTop - 1;
        id = freeIds[freeTop];
      } else {
        id = highWater;
        highWater = highWater + 1;
      }
      kindBuf[id] = kind;
      aliveBuf[id] = 1;
      parentBuf[id] = 0;
      firstChild[id] = 0;
      lastChild[id] = 0;
      prevSib[id] = 0;
      nextSib[id] = 0;
      styleBuf[id] = -1;
      textHashBuf[id] = 0;
      const base = id * PROP_COUNT;
      for (let i = 0; i < PROP_COUNT; i = i + 1) propBuf[base + i] = 0;
      host.opCount = (host.opCount + 1) | 0;
      return id;
    },
    destroyNode(nodeId) {
      const p = parentBuf[nodeId];
      if (p !== 0) unlinkChild(p, nodeId);
      let cur = nodeId;
      while (cur !== 0) {
        const fc = firstChild[cur];
        if (fc !== 0) {
          firstChild[cur] = nextSib[fc];
          parentBuf[fc] = cur;
          cur = fc;
        } else {
          const back = parentBuf[cur];
          aliveBuf[cur] = 0;
          parentBuf[cur] = 0;
          lastChild[cur] = 0;
          prevSib[cur] = 0;
          nextSib[cur] = 0;
          freeIds[freeTop] = cur;
          freeTop = freeTop + 1;
          if (cur === nodeId) break;
          cur = back;
        }
      }
      host.opCount = (host.opCount + 1) | 0;
    },
    insertBefore(parentId, childId, anchorId) {
      const oldP = parentBuf[childId];
      if (oldP !== 0) unlinkChild(oldP, childId);
      parentBuf[childId] = parentId;
      if (anchorId === 0) {
        const last = lastChild[parentId];
        prevSib[childId] = last;
        nextSib[childId] = 0;
        if (last !== 0) nextSib[last] = childId;
        else firstChild[parentId] = childId;
        lastChild[parentId] = childId;
      } else {
        const prev = prevSib[anchorId];
        prevSib[childId] = prev;
        nextSib[childId] = anchorId;
        prevSib[anchorId] = childId;
        if (prev !== 0) nextSib[prev] = childId;
        else firstChild[parentId] = childId;
      }
      host.opCount = (host.opCount + 1) | 0;
    },
    removeNode(parentId, childId) {
      unlinkChild(parentId, childId);
      host.opCount = (host.opCount + 1) | 0;
    },
    setStyle(nodeId, styleId) {
      styleBuf[nodeId] = styleId;
      host.opCount = (host.opCount + 1) | 0;
    },
    setProp(nodeId, propId, value) {
      propBuf[nodeId * PROP_COUNT + propId] = value;
      host.opCount = (host.opCount + 1) | 0;
    },
    setText(nodeId, text) {
      textHashBuf[nodeId] = hashStr(-2128831035, text);
      host.opCount = (host.opCount + 1) | 0;
    },
    commit() {
      host.commitCount = (host.commitCount + 1) | 0;
    },
  };
  return host;
}

function checksumFastHost(host) {
  let h = -2128831035;
  let cur = ROOT_NODE_ID;
  while (cur !== 0) {
    if (host.kindBuf[cur] !== NODE_ANCHOR) {
      h = Math.imul(h ^ (host.kindBuf[cur] + 17), 16777619) | 0;
      h = Math.imul(h ^ (host.styleBuf[cur] + 31), 16777619) | 0;
      const base = cur * PROP_COUNT;
      for (let p = 0; p < PROP_COUNT; p = p + 1) {
        const pv = (host.propBuf[base + p] * 100) | 0;
        h = Math.imul(h ^ (pv + p), 16777619) | 0;
      }
      if (host.kindBuf[cur] === NODE_TEXT) {
        h = Math.imul(h ^ host.textHashBuf[cur], 16777619) | 0;
      }
    }
    const fc = host.firstChild[cur];
    if (fc !== 0) {
      cur = fc;
    } else {
      while (cur !== 0 && host.nextSib[cur] === 0) {
        if (cur === ROOT_NODE_ID) {
          cur = 0;
          break;
        }
        cur = host.parentBuf[cur];
      }
      if (cur !== 0) cur = host.nextSib[cur];
    }
  }
  return h >>> 0;
}

// ---------------------------------------------------------------------------
// Fine-Grained Reactive Core (Owner <-> Computation <-> Signal graph)
// ---------------------------------------------------------------------------

let currentListener = null;
let currentOwner = null;
let batchDepth = 0;
const pendingEffects = [];

function cleanupComputation(comp) {
  for (let i = 0; i < comp.sources.length; i = i + 1) {
    const sig = comp.sources[i];
    const idx = sig.observers.indexOf(comp);
    if (idx >= 0) {
      const last = sig.observers.pop();
      if (idx < sig.observers.length) {
        sig.observers[idx] = last;
      }
    }
  }
  comp.sources.length = 0;
  for (let i = 0; i < comp.owned.length; i = i + 1) {
    disposeOwner(comp.owned[i]);
  }
  comp.owned.length = 0;
  for (let i = 0; i < comp.cleanups.length; i = i + 1) {
    comp.cleanups[i]();
  }
  comp.cleanups.length = 0;
}

function disposeOwner(owner) {
  owner.disposed = true;
  cleanupComputation(owner);
}

function runComputation(comp) {
  if (comp.disposed) return;
  cleanupComputation(comp);
  const prevListener = currentListener;
  const prevOwner = currentOwner;
  currentListener = comp;
  currentOwner = comp;
  comp.fn();
  currentListener = prevListener;
  currentOwner = prevOwner;
}

function createRoot(fn) {
  const root = {
    fn: () => {},
    sources: [],
    owned: [],
    cleanups: [],
    queued: false,
    disposed: false,
  };
  const prevOwner = currentOwner;
  const prevListener = currentListener;
  currentOwner = root;
  currentListener = null;
  const res = fn(() => disposeOwner(root));
  currentOwner = prevOwner;
  currentListener = prevListener;
  return res;
}

function onCleanup(fn) {
  if (currentOwner) {
    currentOwner.cleanups.push(fn);
  }
}

function createSignal(initialValue) {
  const node = {
    value: initialValue,
    observers: [],
  };
  const read = () => {
    if (currentListener && node.observers.indexOf(currentListener) < 0) {
      node.observers.push(currentListener);
      currentListener.sources.push(node);
    }
    return node.value;
  };
  const write = (nextVal) => {
    const val = typeof nextVal === "function" ? nextVal(node.value) : nextVal;
    if (val === node.value) return val;
    node.value = val;
    const obs = node.observers.slice();
    for (let i = 0; i < obs.length; i = i + 1) {
      const comp = obs[i];
      if (!comp.disposed && !comp.queued) {
        if (batchDepth > 0) {
          comp.queued = true;
          pendingEffects.push(comp);
        } else {
          runComputation(comp);
        }
      }
    }
    return val;
  };
  return [read, write];
}

function createEffect(fn) {
  const comp = {
    fn,
    sources: [],
    owned: [],
    cleanups: [],
    queued: false,
    disposed: false,
  };
  if (currentOwner) {
    currentOwner.owned.push(comp);
  }
  runComputation(comp);
}

function createMemo(fn) {
  const [get, set] = createSignal(undefined);
  createEffect(() => {
    set(fn());
  });
  return get;
}

function batch(fn) {
  batchDepth = batchDepth + 1;
  try {
    return fn();
  } finally {
    batchDepth = batchDepth - 1;
    if (batchDepth === 0) {
      while (pendingEffects.length > 0) {
        const comp = pendingEffects.shift();
        comp.queued = false;
        runComputation(comp);
      }
    }
  }
}

// ---------------------------------------------------------------------------
// Reactive Component Helpers (<Show> and Keyed <For>)
// ---------------------------------------------------------------------------

function mountReactiveShow(host, parentId, whenAccessor, renderBranch) {
  const anchor = host.createNode(NODE_ANCHOR);
  host.insertBefore(parentId, anchor, 0);
  let disposeBranch = null;
  let branchRoot = 0;
  const isVis = createMemo(() => Boolean(whenAccessor()));

  createEffect(() => {
    if (isVis()) {
      createRoot((dispose) => {
        disposeBranch = dispose;
        branchRoot = renderBranch(anchor);
      });
    } else if (disposeBranch) {
      disposeBranch();
      disposeBranch = null;
      if (branchRoot !== 0) {
        host.destroyNode(branchRoot);
        branchRoot = 0;
      }
    }
  });
}

function mountReactiveKeyedFor(host, parentId, itemsAccessor, keyFn, renderRow) {
  const endAnchor = host.createNode(NODE_ANCHOR);
  host.insertBefore(parentId, endAnchor, 0);
  const records = new Map();
  let prevKeys = [];

  createEffect(() => {
    const list = itemsAccessor();
    const nextKeys = new Array(list.length);
    const nextSet = new Set();
    for (let i = 0; i < list.length; i = i + 1) {
      const k = keyFn(list[i]);
      nextKeys[i] = k;
      nextSet.add(k);
    }

    // Remove deleted keys
    for (let i = 0; i < prevKeys.length; i = i + 1) {
      const oldK = prevKeys[i];
      if (!nextSet.has(oldK)) {
        const rec = records.get(oldK);
        if (rec) {
          rec.dispose();
          host.destroyNode(rec.root);
          records.delete(oldK);
        }
      }
    }

    // Create/move/update rows walking backwards from endAnchor
    let nextAnchor = endAnchor;
    for (let i = list.length - 1; i >= 0; i = i - 1) {
      const item = list[i];
      const k = nextKeys[i];
      let rec = records.get(k);
      if (!rec) {
        createRoot((dispose) => {
          const [getItem, setItem] = createSignal(item);
          const [getIdx, setIdx] = createSignal(i);
          const root = renderRow(getItem, getIdx, nextAnchor);
          rec = { root, setItem, setIdx, dispose };
        });
        records.set(k, rec);
      } else {
        rec.setItem(item);
        rec.setIdx(i);
        if (prevKeys.length !== nextKeys.length || prevKeys[i] !== k) {
          host.insertBefore(parentId, rec.root, nextAnchor);
        }
      }
      nextAnchor = rec.root;
    }
    prevKeys = nextKeys;
  });
}

// ---------------------------------------------------------------------------
// Identical 3,000-Frame Desktop Workload
// ---------------------------------------------------------------------------

function makeSpringObj(initial, stiffness, damping) {
  return { value: initial, velocity: 0, target: initial, stiffness, damping };
}

function stepSpringObj(s, dt) {
  const disp = s.value - s.target;
  const force = -s.stiffness * disp - s.damping * s.velocity;
  const rawVel = s.velocity + force * dt;
  const rawVal = s.value + rawVel * dt;
  const rem = rawVal - s.target;
  const absRem = rem < 0 ? -rem : rem;
  const absVel = rawVel < 0 ? -rawVel : rawVel;
  const settled = absRem < 0.05 && absVel < 0.05;
  return {
    value: settled ? s.target : rawVal,
    velocity: settled ? 0 : rawVel,
    target: s.target,
    stiffness: s.stiffness,
    damping: s.damping,
  };
}

function stepWinObj(w, isFocused, progStep, dt) {
  const fx = -180 * (w.x - w.targetX) - 22 * w.vx;
  const nvx = w.vx + fx * dt;
  const nx = w.x + nvx * dt;
  const fy = -180 * (w.y - w.targetY) - 22 * w.vy;
  const nvy = w.vy + fy * dt;
  const ny = w.y + nvy * dt;
  return {
    x: nx,
    vx: nvx,
    targetX: w.targetX,
    y: ny,
    vy: nvy,
    targetY: w.targetY,
    scale: isFocused ? 105 : 100,
    progress: progStep > 0 ? (w.progress + progStep) % 100 : w.progress,
  };
}

function runReactiveSolidBench(frames) {
  const host = createFastBufferHost(256);

  let disposeAll = null;
  let stepOneFrame = null;

  createRoot((dispose) => {
    disposeAll = dispose;
    const [tick, setTick] = createSignal(0);
    const [focused, setFocused] = createSignal(0);
    const [w0, setW0] = createSignal({ x: 16, vx: 0, targetX: 16, y: 44, vy: 0, targetY: 44, scale: 100, progress: 20 });
    const [w1, setW1] = createSignal({ x: 172, vx: 0, targetX: 172, y: 44, vy: 0, targetY: 44, scale: 100, progress: 45 });
    const [w2, setW2] = createSignal({ x: 328, vx: 0, targetX: 328, y: 44, vy: 0, targetY: 44, scale: 100, progress: 70 });
    const [w3, setW3] = createSignal({ x: 484, vx: 0, targetX: 484, y: 44, vy: 0, targetY: 44, scale: 100, progress: 90 });
    const [toast, setToast] = createSignal({ visible: false, opacity: 0, offsetY: -20, ttl: 0, code: 0 });
    const [meter, setMeter] = createSignal(makeSpringObj(24, 220, 20));
    const [tasks, setTasks] = createSignal([
      { id: 1, progress: 20, done: false, title: "Parse TS AST" },
      { id: 2, progress: 40, done: false, title: "Plan Perceus RC" },
      { id: 3, progress: 60, done: true, title: "Pack Slab Schema" },
      { id: 4, progress: 80, done: false, title: "Emit OXBC Image" },
      { id: 5, progress: 35, done: false, title: "Borrow View Slots" },
      { id: 6, progress: 95, done: true, title: "Verify Heap Graph" },
    ]);
    let nextTaskId = 7;

    // Mount root
    const root = host.createNode(NODE_VIEW);
    host.setStyle(root, STYLE_DESKTOP);
    host.insertBefore(ROOT_NODE_ID, root, 0);
    host.setProp(root, PROP_W, 640);
    host.setProp(root, PROP_H, 360);

    // Top bar
    const bar = host.createNode(NODE_VIEW);
    host.setStyle(bar, STYLE_TOPBAR);
    host.insertBefore(root, bar, 0);
    host.setProp(bar, PROP_X, 0);
    host.setProp(bar, PROP_Y, 0);
    host.setProp(bar, PROP_W, 640);
    host.setProp(bar, PROP_H, 32);
    const title = host.createNode(NODE_TEXT);
    host.insertBefore(bar, title, 0);
    host.setProp(title, PROP_X, 12);
    host.setProp(title, PROP_Y, 8);
    host.setText(title, "Perceus Desktop");
    const meterNode = host.createNode(NODE_VIEW);
    host.insertBefore(bar, meterNode, 0);
    host.setProp(meterNode, PROP_Y, 6);
    host.setProp(meterNode, PROP_H, 20);
    host.setProp(meterNode, PROP_BG_COLOR, 0x38bdf8);

    createEffect(() => host.setProp(meterNode, PROP_X, 460 + focused() * 32));
    createEffect(() => host.setProp(meterNode, PROP_W, meter().value | 0));
    createEffect(() => host.setProp(meterNode, PROP_VALUE, tick()));

    function mountReactiveWin(winSignal) {
      const card = host.createNode(NODE_VIEW);
      host.setStyle(card, STYLE_WIN);
      host.insertBefore(root, card, 0);
      host.setProp(card, PROP_W, 140);
      host.setProp(card, PROP_H, 112);
      const lbl = host.createNode(NODE_TEXT);
      host.insertBefore(card, lbl, 0);
      host.setProp(lbl, PROP_X, 10);
      host.setProp(lbl, PROP_Y, 8);
      host.setText(lbl, "Window");
      const progBar = host.createNode(NODE_VIEW);
      host.insertBefore(card, progBar, 0);
      host.setProp(progBar, PROP_BG_COLOR, 0x22c55e);

      const boxMemo = createMemo(() => ({
        x: 10,
        y: 34,
        w: ((winSignal().progress * 120) / 100) | 0,
        h: 12,
      }));
      createEffect(() => host.setStyle(card, winSignal().scale > 100 ? STYLE_WIN_FOCUSED : STYLE_WIN));
      createEffect(() => host.setProp(card, PROP_X, winSignal().x | 0));
      createEffect(() => host.setProp(card, PROP_Y, winSignal().y | 0));
      createEffect(() => host.setProp(card, PROP_SCALE_X, winSignal().scale));
      createEffect(() => host.setProp(card, PROP_SCALE_Y, winSignal().scale));
      createEffect(() => host.setProp(progBar, PROP_X, boxMemo().x));
      createEffect(() => host.setProp(progBar, PROP_Y, boxMemo().y));
      createEffect(() => host.setProp(progBar, PROP_W, boxMemo().w));
      createEffect(() => host.setProp(progBar, PROP_H, boxMemo().h));
    }

    mountReactiveWin(w0);
    mountReactiveWin(w1);
    mountReactiveWin(w2);
    mountReactiveWin(w3);

    // Conditional <Show> toast
    mountReactiveShow(
      host,
      root,
      () => toast().visible,
      (anchor) => {
        const tNode = host.createNode(NODE_VIEW);
        host.setStyle(tNode, STYLE_TOAST);
        host.insertBefore(root, tNode, anchor);
        host.setProp(tNode, PROP_X, 200);
        host.setProp(tNode, PROP_W, 240);
        host.setProp(tNode, PROP_H, 26);
        const txt = host.createNode(NODE_TEXT);
        host.insertBefore(tNode, txt, 0);
        host.setProp(txt, PROP_X, 10);
        host.setProp(txt, PROP_Y, 5);
        host.setText(txt, "Snapshot Synced");

        createEffect(() => host.setProp(tNode, PROP_Y, toast().offsetY));
        createEffect(() => host.setProp(tNode, PROP_OPACITY, toast().opacity));
        createEffect(() => host.setProp(tNode, PROP_VALUE, toast().code));
        return tNode;
      }
    );

    // Keyed <For> task list
    mountReactiveKeyedFor(
      host,
      root,
      tasks,
      (it) => it.id,
      (getItem, getIdx, anchor) => {
        const row = host.createNode(NODE_VIEW);
        host.setStyle(row, STYLE_ROW);
        host.insertBefore(root, row, anchor);
        host.setProp(row, PROP_X, 16);
        host.setProp(row, PROP_W, 608);
        host.setProp(row, PROP_H, 20);
        const txt = host.createNode(NODE_TEXT);
        host.insertBefore(row, txt, 0);
        host.setProp(txt, PROP_X, 8);
        host.setProp(txt, PROP_Y, 3);
        const fill = host.createNode(NODE_VIEW);
        host.insertBefore(row, fill, 0);
        host.setProp(fill, PROP_X, 360);
        host.setProp(fill, PROP_Y, 5);
        host.setProp(fill, PROP_H, 10);
        host.setProp(fill, PROP_BG_COLOR, 0x6366f1);

        createEffect(() => host.setStyle(row, getItem().done ? STYLE_ROW_DONE : STYLE_ROW));
        createEffect(() => host.setProp(row, PROP_Y, 176 + getIdx() * 22));
        createEffect(() => host.setProp(row, PROP_VALUE, getItem().id));
        createEffect(() => host.setProp(fill, PROP_W, getItem().progress * 2));
        createEffect(() => host.setText(txt, getItem().title));
        return row;
      }
    );

    stepOneFrame = (f) => {
      batch(() => {
        let curFocused = focused();
        if (f % 45 === 0) {
          const phase = (f / 45) | 0;
          curFocused = phase & 3;
          setFocused(curFocused);
          setW0((prev) => ({ ...prev, targetX: 16 + (phase % 5) * 10, targetY: 44 + (phase % 3) * 8 }));
          setW1((prev) => ({ ...prev, targetX: 172 + ((phase + 1) % 4) * 10, targetY: 44 + ((phase + 2) % 3) * 8 }));
          setW2((prev) => ({ ...prev, targetX: 328 + ((phase + 2) % 4) * 8, targetY: 44 + (phase % 2) * 10 }));
          setW3((prev) => ({ ...prev, targetX: 484 - (phase % 3) * 8, targetY: 44 + ((phase + 1) % 2) * 10 }));
          setMeter((prev) => ({ ...prev, target: 24 + (phase % 5) * 16 }));
        }
        if (f % 90 === 30) {
          setToast({ visible: true, opacity: 100, offsetY: 6, ttl: 20, code: f });
        }

        setTick((t) => t + 1);
        setW0((prev) => stepWinObj(prev, curFocused === 0, 1, 0.016));
        setW1((prev) => stepWinObj(prev, curFocused === 1, 2, 0.016));
        setW2((prev) => stepWinObj(prev, curFocused === 2, 0, 0.016));
        setW3((prev) => stepWinObj(prev, curFocused === 3, 0, 0.016));
        setToast((prev) => {
          if (!prev.visible) return prev;
          const nextTtl = prev.ttl - 1;
          const vis = nextTtl > 0;
          return {
            visible: vis,
            opacity: vis ? 100 : 0,
            offsetY: vis ? 6 : -20,
            ttl: nextTtl,
            code: prev.code,
          };
        });
        setMeter((prev) => stepSpringObj(prev, 0.016));

        if (f > 0 && f % 60 === 0) {
          const cur = tasks();
          const stepKind = ((f / 60) | 0) % 3;
          if (stepKind === 1 && cur.length < 8) {
            const added = {
              id: nextTaskId,
              progress: (f % 90) + 5,
              done: (nextTaskId & 1) === 0,
              title: "Dynamic Task",
            };
            nextTaskId = nextTaskId + 1;
            setTasks([added, cur[0], cur[1], cur[2], cur[3], cur[4], cur[5]]);
          } else if (stepKind === 2 && cur.length > 6) {
            setTasks([cur[1], cur[2], cur[3], cur[4], cur[5], cur[6]]);
          } else {
            const last = cur[cur.length - 1];
            const toggled0 = {
              id: cur[0].id,
              progress: (cur[0].progress + 10) % 100,
              done: !cur[0].done,
              title: cur[0].title,
            };
            setTasks([last, toggled0, cur[1], cur[2], cur[3], cur[4]]);
          }
        }
      });
      host.commit();
    };
  });

  for (let f = 0; f < frames; f = f + 1) {
    stepOneFrame(f);
  }
  const out = checksumFastHost(host) | 0;
  disposeAll();
  return out;
}

const reactiveResult = runReactiveSolidBench(3000);
reactiveResult;
