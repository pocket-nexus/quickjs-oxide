// 3,000-frame standalone UI benchmark for Perceus-UI v4 (Composable FBIP Elm + TSX + `PackedStruct`):
// - Declarative `<View>`, `<Text>`, `<Show>`, `<For>`, and multi-instance `<BenchWinCard />` TSX components
// - `Focus<BenchWin>` / `Focus<BenchDesktop>` / `Focus<BenchMeter>` optical borrows (`TREE_BORROW`)
// - `defineTx` transitions lowered to single-spread `PackedStruct` reuse (`0` `reuse_spr` misses)
// - `windows: BenchWin[]` array updated in place via `for` loop + `.with(i, ...)`
//   (`TakeUniqueSlot` + `ReuseArrayWith` + `TakeUniqueElem` + `ReuseSpreadLit`)
// - Local SROA `BoxRect` geometry calculation in every window render (`0` heap allocs)
// Returns the deterministic 32-bit scene checksum (`checksumFastHost | 0 === -495523140`)
// matching `bench_reactive_solid.js` bit-for-bit.

import {
  $focus,
  BoxRect,
  Draft,
  Focus,
  For,
  Show,
  Text,
  View,
  beginRender,
  checksumFastHost,
  commitUiSession,
  createFastBufferHost,
  createUiSession,
  defineTx,
  mountView,
  resetSessions,
} from "../src/index";

const STYLE_DESKTOP: number = 1;
const STYLE_TOPBAR: number = 2;
const STYLE_WIN: number = 3;
const STYLE_WIN_FOCUSED: number = 4;
const STYLE_TOAST: number = 5;
const STYLE_ROW: number = 6;
const STYLE_ROW_DONE: number = 7;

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

export interface BenchMeter {
  value: number;
  velocity: number;
  target: number;
  stiffness: number;
  damping: number;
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

const showBenchToast = defineTx((s: Draft<BenchDesktop>, code: number) => {
  s.toast.visible = true;
  s.toast.opacity = 100;
  s.toast.offsetY = 6;
  s.toast.ttl = 20;
  s.toast.code = code;
});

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

const retargetBenchMeter = defineTx((m: Draft<BenchMeter>, nextTarget: number) => {
  if (m.target !== nextTarget) {
    m.target = nextTarget;
  }
});

function stepBenchMeter(m: BenchMeter, dt: number): BenchMeter {
  const disp = m.value - m.target;
  const absDisp = disp < 0 ? -disp : disp;
  const absVel = m.velocity < 0 ? -m.velocity : m.velocity;
  if (absDisp < 0.001 && absVel < 0.001) {
    if (m.value === m.target && m.velocity === 0) {
      return m;
    }
    return { ...m, value: m.target, velocity: 0 };
  }
  const force = -m.stiffness * disp - m.damping * m.velocity;
  const nextVel = m.velocity + force * dt;
  const nextVal = m.value + nextVel * dt;
  return { ...m, value: nextVal, velocity: nextVel };
}

function taskKey(item: BenchTask): number {
  return item.id;
}

function mutateTasksPeriodic(tasks: BenchTask[], f: number, nextId: number): BenchTask[] {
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

// ---------------------------------------------------------------------------
// Declarative v4 Composable FBIP Elm Views (`Focus<T>` + `TREE_BORROW`)
// ---------------------------------------------------------------------------

function BenchWinCard(w: Focus<BenchWin>) {
  const box = { x: 10, y: 34, w: ((w.progress * 120) / 100) | 0, h: 12 };
  return (
    <View
      style={w.scale > 100 ? STYLE_WIN_FOCUSED : STYLE_WIN}
      w={140}
      h={112}
      x={w.x | 0}
      y={w.y | 0}
      scaleX={w.scale}
      scaleY={w.scale}
    >
      <Text x={10} y={8}>Window</Text>
      <View bgColor={0x22c55e} x={box.x} y={box.y} w={box.w} h={box.h} />
    </View>
  );
}

let benchTasks: BenchTask[] = [];

function BenchDesktopView(s: Focus<BenchDesktop>, meter: Focus<BenchMeter>) {
  return (
    <View style={STYLE_DESKTOP} w={640} h={360}>
      <View style={STYLE_TOPBAR} x={0} y={0} w={640} h={32}>
        <Text x={12} y={8}>Perceus Desktop</Text>
        <View
          y={6}
          h={20}
          bgColor={0x38bdf8}
          x={460 + s.focused * 32}
          w={meter.value | 0}
          value={s.tick}
        />
      </View>

      <BenchWinCard w={$focus(s.windows[0])} />
      <BenchWinCard w={$focus(s.windows[1])} />
      <BenchWinCard w={$focus(s.windows[2])} />
      <BenchWinCard w={$focus(s.windows[3])} />

      <Show when={s.toast.visible}>
        <View
          style={STYLE_TOAST}
          x={200}
          w={240}
          h={26}
          y={s.toast.offsetY}
          opacity={s.toast.opacity}
          value={s.toast.code}
        >
          <Text x={10} y={5}>Snapshot Synced</Text>
        </View>
      </Show>

      <For each={benchTasks} key={taskKey} maxRows={16} poolNodes={false}>
        {(item: Focus<BenchTask>, index: number) => (
          <View
            style={item.done ? STYLE_ROW_DONE : STYLE_ROW}
            x={16}
            w={608}
            h={20}
            y={176 + index * 22}
            value={item.id}
          >
            <Text x={8} y={3}>{item.title}</Text>
            <View x={360} y={5} h={10} bgColor={0x6366f1} w={item.progress * 2} />
          </View>
        )}
      </For>
    </View>
  );
}

function runBenchLoop(frames: number, ctx: number): void {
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
  let meter: BenchMeter = {
    value: 24,
    velocity: 0,
    target: 24,
    stiffness: 220,
    damping: 20,
  };
  benchTasks = [
    { id: 1, progress: 20, done: false, title: "Parse TS AST" },
    { id: 2, progress: 40, done: false, title: "Plan Perceus RC" },
    { id: 3, progress: 60, done: true, title: "Pack Slab Schema" },
    { id: 4, progress: 80, done: false, title: "Emit OXBC Image" },
    { id: 5, progress: 35, done: false, title: "Borrow View Slots" },
    { id: 6, progress: 95, done: true, title: "Verify Heap Graph" },
  ];
  let nextTaskId: number = 7;

  beginRender(ctx);
  for (let f: number = 0; f < frames; f = f + 1) {
    if (f % 45 === 0) {
      const phase = (f / 45) | 0;
      state = retargetBenchDesktop(state, phase);
      meter = retargetBenchMeter(meter, 24 + (phase % 5) * 16);
    }
    if (f % 90 === 30) {
      state = showBenchToast(state, f);
    }

    state = stepBenchDesktop(state, 0.016);
    state = stepBenchToast(state);
    meter = stepBenchMeter(meter, 0.016);

    if (f > 0 && f % 60 === 0) {
      const stepKind = ((f / 60) | 0) % 3;
      benchTasks = mutateTasksPeriodic(benchTasks, f, nextTaskId);
      if (stepKind === 1 && benchTasks.length === 7) {
        nextTaskId = nextTaskId + 1;
      }
    }

    BenchDesktopView($focus(state), $focus(meter));
    commitUiSession(ctx);
  }
}

export function runPerceusUiBench(frames: number): number {
  resetSessions();
  const host = createFastBufferHost(256);
  const ctx = createUiSession(host, 256, 512, 128);
  mountView(BenchDesktopView, ctx);
  runBenchLoop(frames, ctx);
  return checksumFastHost(host) | 0;
}

const benchResult = runPerceusUiBench(3000);
benchResult;
