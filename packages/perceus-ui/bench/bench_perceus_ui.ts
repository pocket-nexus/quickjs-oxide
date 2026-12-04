// 3,000-frame standalone UI benchmark for perceus-ui:
// - `windows: BenchWin[]` array updated in place via `for` loop + `.with(i, ...)`
//   (`TakeUniqueSlot` + `ReuseArrayWith` + `TakeUniqueElem` + `ReuseSpreadLit` — NO hand-unrolled `w0..w3`!)
// - Multi-parameter `TREE_BORROW` views `(state: BenchDesktop, ctx: number)` — NO `beginRender` hack!
// - Local SROA geometry layout calculation in every window render (`0` heap allocs)
// - Conditional <Show> modal/toast lifecycle + <For> LIS keyed task list
// Returns the deterministic 32-bit scene checksum (`checksumFastHost | 0 === 1681202076`)
// matching `bench_reactive_solid.js` bit-for-bit.

import {
  NODE_TEXT,
  NODE_VIEW,
  PROP_BG_COLOR,
  PROP_H,
  PROP_OPACITY,
  PROP_SCALE_X,
  PROP_SCALE_Y,
  PROP_VALUE,
  PROP_W,
  PROP_X,
  PROP_Y,
  ROOT_NODE_ID,
  checksumFastHost,
  createFastBufferHost,
} from "../src/host";
import { Spring, retargetSpring, stepSpring } from "../src/motion";
import {
  allocNodeSlots,
  allocNumSlots,
  commitUiSession,
  createKeyedListRegion,
  createShowRegion,
  createUiSession,
  mountNode,
  patchProp,
  patchStyle,
  patchText,
  reconcileKeyedList,
  resetSessions,
  setStaticProp,
  setStaticText,
  showNodeBase,
  showNumBase,
  slotNode,
  syncShowRegion,
} from "../src/view";

const STYLE_DESKTOP: number = 1;
const STYLE_TOPBAR: number = 2;
const STYLE_WIN: number = 3;
const STYLE_WIN_FOCUSED: number = 4;
const STYLE_TOAST: number = 5;
const STYLE_ROW: number = 6;
const STYLE_ROW_DONE: number = 7;

const NB_TOP: number = 1;
const NB_WIN_BASE: number = 4; // 4 windows * 3 nodes each = slots 4..15

const QB_TOP: number = 0;
const QB_WIN_BASE: number = 3; // 4 windows * 9 num slots each = slots 3..38

export interface BenchWin {
  x: number;
  vx: number;
  targetX: number;
  y: number;
  vy: number;
  targetY: number;
  scale: number;
  progress: number;
}

export interface BenchToast {
  visible: boolean;
  opacity: number;
  offsetY: number;
  ttl: number;
  code: number;
}

export interface BenchDesktop {
  tick: number;
  focused: number;
  windows: BenchWin[];
  toast: BenchToast;
}

export interface BenchTask {
  id: number;
  progress: number;
  done: boolean;
  title: string;
}

function stepSingleBenchWin(w: BenchWin, idx: number, focused: number, dt: number): BenchWin {
  const fx = -180 * (w.x - w.targetX) - 22 * w.vx;
  const nvx = w.vx + fx * dt;
  const nx = w.x + nvx * dt;
  const fy = -180 * (w.y - w.targetY) - 22 * w.vy;
  const nvy = w.vy + fy * dt;
  const ny = w.y + nvy * dt;
  const sc = focused === idx ? 105 : 100;
  const progStep = idx === 0 ? 1 : idx === 1 ? 2 : 0;
  const pr = progStep > 0 ? (w.progress + progStep) % 100 : w.progress;
  return {
    ...w,
    x: nx,
    vx: nvx,
    y: ny,
    vy: nvy,
    scale: sc,
    progress: pr,
  };
}

function stepBenchWinArray(wins: BenchWin[], focused: number, dt: number): BenchWin[] {
  let acc: BenchWin[] = wins;
  for (let i = 0; i < acc.length; i = i + 1) {
    acc = acc.with(i, stepSingleBenchWin(acc[i], i, focused, dt));
  }
  return acc;
}

function stepBenchDesktop(s: BenchDesktop, dt: number): BenchDesktop {
  return {
    ...s,
    tick: s.tick + 1,
    windows: stepBenchWinArray(s.windows, s.focused, dt),
  };
}

function retargetSingleBenchWin(w: BenchWin, idx: number, phase: number): BenchWin {
  let tx: number = 0;
  let ty: number = 0;
  if (idx === 0) {
    tx = 16 + (phase % 5) * 10;
    ty = 44 + (phase % 3) * 8;
  } else if (idx === 1) {
    tx = 172 + ((phase + 1) % 4) * 10;
    ty = 44 + ((phase + 2) % 3) * 8;
  } else if (idx === 2) {
    tx = 328 + ((phase + 2) % 4) * 8;
    ty = 44 + (phase % 2) * 10;
  } else {
    tx = 484 - (phase % 3) * 8;
    ty = 44 + ((phase + 1) % 2) * 10;
  }
  return { ...w, targetX: tx, targetY: ty };
}

function retargetBenchWinArray(wins: BenchWin[], phase: number): BenchWin[] {
  let acc: BenchWin[] = wins;
  for (let i = 0; i < acc.length; i = i + 1) {
    acc = acc.with(i, retargetSingleBenchWin(acc[i], i, phase));
  }
  return acc;
}

function retargetBenchDesktop(s: BenchDesktop, phase: number): BenchDesktop {
  return {
    ...s,
    focused: phase & 3,
    windows: retargetBenchWinArray(s.windows, phase),
  };
}

function showBenchToast(s: BenchDesktop, code: number): BenchDesktop {
  return {
    ...s,
    toast: { ...s.toast, visible: true, opacity: 100, offsetY: 6, ttl: 20, code: code },
  };
}

function stepBenchToast(s: BenchDesktop): BenchDesktop {
  if (!s.toast.visible) {
    return s;
  }
  const nextTtl = s.toast.ttl - 1;
  const vis = nextTtl > 0;
  return {
    ...s,
    toast: {
      ...s.toast,
      visible: vis,
      opacity: vis ? 100 : 0,
      offsetY: vis ? 6 : -20,
      ttl: nextTtl,
    },
  };
}

// ---------------------------------------------------------------------------
// Pure Multi-Parameter Borrowed Views (`(s: BenchDesktop, ctx: number) => void`)
// Proven `TREE_BORROW` across primitive `ctx: number` without `beginRender`!
// ---------------------------------------------------------------------------

function mountTopBar(ctx: number, parentId: number, nb: number): void {
  const bar = mountNode(ctx, nb, NODE_VIEW, parentId, 0, STYLE_TOPBAR);
  setStaticProp(ctx, bar, PROP_X, 0);
  setStaticProp(ctx, bar, PROP_Y, 0);
  setStaticProp(ctx, bar, PROP_W, 640);
  setStaticProp(ctx, bar, PROP_H, 32);
  const title = mountNode(ctx, nb + 1, NODE_TEXT, bar, 0, -1);
  setStaticProp(ctx, title, PROP_X, 12);
  setStaticProp(ctx, title, PROP_Y, 8);
  setStaticText(ctx, title, "Perceus Desktop");
  const meter = mountNode(ctx, nb + 2, NODE_VIEW, bar, 0, -1);
  setStaticProp(ctx, meter, PROP_Y, 6);
  setStaticProp(ctx, meter, PROP_H, 20);
  setStaticProp(ctx, meter, PROP_BG_COLOR, 0x38bdf8);
}

function renderTopBarState(s: BenchDesktop, ctx: number): void {
  const meter = slotNode(ctx, NB_TOP + 2);
  patchProp(ctx, QB_TOP, meter, PROP_X, 460 + s.focused * 32);
  patchProp(ctx, QB_TOP + 2, meter, PROP_VALUE, s.tick);
}

function renderTopBarMeter(m: Spring, ctx: number): void {
  const meter = slotNode(ctx, NB_TOP + 2);
  patchProp(ctx, QB_TOP + 1, meter, PROP_W, m.value | 0);
}

function mountWinCard(ctx: number, parentId: number, nb: number): void {
  const card = mountNode(ctx, nb, NODE_VIEW, parentId, 0, STYLE_WIN);
  setStaticProp(ctx, card, PROP_W, 140);
  setStaticProp(ctx, card, PROP_H, 112);
  const lbl = mountNode(ctx, nb + 1, NODE_TEXT, card, 0, -1);
  setStaticProp(ctx, lbl, PROP_X, 10);
  setStaticProp(ctx, lbl, PROP_Y, 8);
  setStaticText(ctx, lbl, "Window");
  const bar = mountNode(ctx, nb + 2, NODE_VIEW, card, 0, -1);
  setStaticProp(ctx, bar, PROP_BG_COLOR, 0x22c55e);
}

function renderWinCard(w: BenchWin, ctx: number, nb: number, qb: number): void {
  const card = slotNode(ctx, nb);
  const bar = slotNode(ctx, nb + 2);
  const st = w.scale > 100 ? STYLE_WIN_FOCUSED : STYLE_WIN;
  patchStyle(ctx, qb, card, st);
  patchProp(ctx, qb + 1, card, PROP_X, w.x | 0);
  patchProp(ctx, qb + 2, card, PROP_Y, w.y | 0);
  patchProp(ctx, qb + 3, card, PROP_SCALE_X, w.scale);
  patchProp(ctx, qb + 4, card, PROP_SCALE_Y, w.scale);
  // Ephemeral local layout object scalar-replaced into registers via SROA (0 heap/slab ops!)
  const bw = ((w.progress * 120) / 100) | 0;
  const box = { px: 10, py: 34, pw: bw, ph: 12 };
  patchProp(ctx, qb + 5, bar, PROP_X, box.px);
  patchProp(ctx, qb + 6, bar, PROP_Y, box.py);
  patchProp(ctx, qb + 7, bar, PROP_W, box.pw);
  patchProp(ctx, qb + 8, bar, PROP_H, box.ph);
}

function renderAllWindows(s: BenchDesktop, ctx: number): void {
  const wins = s.windows;
  for (let i = 0; i < wins.length; i = i + 1) {
    renderWinCard(wins[i], ctx, NB_WIN_BASE + i * 3, QB_WIN_BASE + i * 9);
  }
}

function mountToast(
  ctx: number,
  parentId: number,
  anchorId: number,
  nb: number,
  _qb: number,
  _sb: number
): number {
  const root = mountNode(ctx, nb, NODE_VIEW, parentId, anchorId, STYLE_TOAST);
  setStaticProp(ctx, root, PROP_X, 200);
  setStaticProp(ctx, root, PROP_W, 240);
  setStaticProp(ctx, root, PROP_H, 26);
  const txt = mountNode(ctx, nb + 1, NODE_TEXT, root, 0, -1);
  setStaticProp(ctx, txt, PROP_X, 10);
  setStaticProp(ctx, txt, PROP_Y, 5);
  setStaticText(ctx, txt, "Snapshot Synced");
  return root;
}

function isToastVisible(s: BenchDesktop): boolean {
  return s.toast.visible;
}

function renderToastState(s: BenchDesktop, ctx: number, toastNb: number, toastQb: number): void {
  const t = s.toast;
  const root = slotNode(ctx, toastNb);
  patchProp(ctx, toastQb, root, PROP_Y, t.offsetY);
  patchProp(ctx, toastQb + 1, root, PROP_OPACITY, t.opacity);
  patchProp(ctx, toastQb + 2, root, PROP_VALUE, t.code);
}

function taskKey(item: BenchTask): number {
  return item.id;
}

function mountTaskRow(
  ctx: number,
  parentId: number,
  anchorId: number,
  nb: number,
  _qb: number,
  _sb: number
): number {
  const row = mountNode(ctx, nb, NODE_VIEW, parentId, anchorId, STYLE_ROW);
  setStaticProp(ctx, row, PROP_X, 16);
  setStaticProp(ctx, row, PROP_W, 608);
  setStaticProp(ctx, row, PROP_H, 20);
  const txt = mountNode(ctx, nb + 1, NODE_TEXT, row, 0, -1);
  setStaticProp(ctx, txt, PROP_X, 8);
  setStaticProp(ctx, txt, PROP_Y, 3);
  const fill = mountNode(ctx, nb + 2, NODE_VIEW, row, 0, -1);
  setStaticProp(ctx, fill, PROP_X, 360);
  setStaticProp(ctx, fill, PROP_Y, 5);
  setStaticProp(ctx, fill, PROP_H, 10);
  setStaticProp(ctx, fill, PROP_BG_COLOR, 0x6366f1);
  return row;
}

function patchTaskRow(
  item: BenchTask,
  ctx: number,
  nb: number,
  qb: number,
  sb: number,
  index: number
): void {
  const row = slotNode(ctx, nb);
  const txt = slotNode(ctx, nb + 1);
  const fill = slotNode(ctx, nb + 2);
  const st = item.done ? STYLE_ROW_DONE : STYLE_ROW;
  patchStyle(ctx, qb, row, st);
  patchProp(ctx, qb + 1, row, PROP_Y, 176 + index * 22);
  patchProp(ctx, qb + 2, row, PROP_VALUE, item.id);
  patchProp(ctx, qb + 3, fill, PROP_W, item.progress * 2);
  patchText(ctx, sb, txt, item.title);
}

function mutateTasksPeriodic(
  tasks: BenchTask[],
  f: number,
  nextId: number
): BenchTask[] {
  const stepKind = ((f / 60) | 0) % 3;
  if (stepKind === 1 && tasks.length < 8) {
    const isEven = (nextId & 1) === 0;
    const added: BenchTask = {
      id: nextId,
      progress: (f % 90) + 5,
      done: isEven,
      title: "Dynamic Task",
    };
    return [added, tasks[0], tasks[1], tasks[2], tasks[3], tasks[4], tasks[5]];
  }
  if (stepKind === 2 && tasks.length > 6) {
    return [tasks[1], tasks[2], tasks[3], tasks[4], tasks[5], tasks[6]];
  }
  const last = tasks[tasks.length - 1];
  const toggled0: BenchTask = {
    id: tasks[0].id,
    progress: (tasks[0].progress + 10) % 100,
    done: !tasks[0].done,
    title: tasks[0].title,
  };
  return [last, toggled0, tasks[1], tasks[2], tasks[3], tasks[4]];
}

function runBenchLoop(
  frames: number,
  ctx: number,
  toastShow: number,
  toastNb: number,
  toastQb: number,
  taskList: number
): void {
  let state: BenchDesktop = {
    tick: 0,
    focused: 0,
    windows: [
      { x: 16, vx: 0, targetX: 16, y: 44, vy: 0, targetY: 44, scale: 100, progress: 20 },
      { x: 172, vx: 0, targetX: 172, y: 44, vy: 0, targetY: 44, scale: 100, progress: 45 },
      { x: 328, vx: 0, targetX: 328, y: 44, vy: 0, targetY: 44, scale: 100, progress: 70 },
      { x: 484, vx: 0, targetX: 484, y: 44, vy: 0, targetY: 44, scale: 100, progress: 90 },
    ],
    toast: { visible: false, opacity: 0, offsetY: -20, ttl: 0, code: 0 },
  };
  let meter: Spring = {
    value: 24,
    velocity: 0,
    target: 24,
    stiffness: 220,
    damping: 20,
  };
  let tasks: BenchTask[] = [
    { id: 1, progress: 20, done: false, title: "Parse TS AST" },
    { id: 2, progress: 40, done: false, title: "Plan Perceus RC" },
    { id: 3, progress: 60, done: true, title: "Pack Slab Schema" },
    { id: 4, progress: 80, done: false, title: "Emit OXBC Image" },
    { id: 5, progress: 35, done: false, title: "Borrow View Slots" },
    { id: 6, progress: 95, done: true, title: "Verify Heap Graph" },
  ];
  let listVer: number = 1;
  let nextTaskId: number = 7;

  for (let f: number = 0; f < frames; f = f + 1) {
    if (f % 45 === 0) {
      const phase = (f / 45) | 0;
      state = retargetBenchDesktop(state, phase);
      meter = retargetSpring(meter, 24 + (phase % 5) * 16);
    }
    if (f % 90 === 30) {
      state = showBenchToast(state, f);
    }

    state = stepBenchDesktop(state, 0.016);
    state = stepBenchToast(state);
    meter = stepSpring(meter, 0.016);

    if (f > 0 && f % 60 === 0) {
      const stepKind = ((f / 60) | 0) % 3;
      tasks = mutateTasksPeriodic(tasks, f, nextTaskId);
      if (stepKind === 1 && tasks.length === 7) {
        nextTaskId = nextTaskId + 1;
      }
      listVer = listVer + 1;
    }

    renderTopBarState(state, ctx);
    renderTopBarMeter(meter, ctx);
    renderAllWindows(state, ctx);
    if (syncShowRegion(ctx, toastShow, isToastVisible(state), mountToast)) {
      renderToastState(state, ctx, toastNb, toastQb);
    }
    reconcileKeyedList(ctx, taskList, listVer, tasks, taskKey, mountTaskRow, patchTaskRow);
    commitUiSession(ctx);
  }
}

export function runPerceusUiBench(frames: number): number {
  resetSessions();
  const host = createFastBufferHost(256);
  const ctx = createUiSession(host, 256, 512, 128);

  const root = mountNode(ctx, allocNodeSlots(ctx, 1), NODE_VIEW, ROOT_NODE_ID, 0, STYLE_DESKTOP);
  setStaticProp(ctx, root, PROP_W, 640);
  setStaticProp(ctx, root, PROP_H, 360);

  allocNodeSlots(ctx, 15); // NB_TOP (3) + 4 windows * 3 (12)
  allocNumSlots(ctx, 39);  // QB_TOP (3) + 4 windows * 9 (36)
  mountTopBar(ctx, root, NB_TOP);
  for (let i = 0; i < 4; i = i + 1) {
    mountWinCard(ctx, root, NB_WIN_BASE + i * 3);
  }

  const toastShow = createShowRegion(ctx, root, 0, 2, 3, 0, false);
  const toastNb = showNodeBase(ctx, toastShow);
  const toastQb = showNumBase(ctx, toastShow);
  const taskList = createKeyedListRegion(ctx, root, 0, 16, 3, 4, 1, false);

  runBenchLoop(frames, ctx, toastShow, toastNb, toastQb, taskList);
  return checksumFastHost(host) | 0;
}

const benchResult = runPerceusUiBench(3000);
benchResult;
