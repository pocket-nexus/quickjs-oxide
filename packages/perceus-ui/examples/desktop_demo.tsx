// Declarative TSX Desktop Showcase built on perceus-ui v2:
// - Pure TypeScript `interface` state tree (`DesktopState` + `WindowCard[]` + `ToastBanner`)
//   updated via `produce(...)` compile-time macro & `windows.with(i, ...)` in a `for` loop.
// - Declarative JSX `<View>`, `<Text>`, `<Show>`, `<For>` (no `version` or `maxRows` required!),
//   zero-closure `onPress` (scalar & rich string/multi-arg payloads), Tailwind `class="..."`,
//   and `mountView(DesktopView, ctx)` — ZERO manual `mount_*` declarations or internal imports!

import {
  BoxRect,
  For,
  ROOT_NODE_ID,
  RenderHost,
  Show,
  Text,
  View,
  commitUiSession,
  createUiSession,
  defineAction,
  mountView,
  produce,
} from "../src/index";

const STYLE_WINDOW: number = 3;
const STYLE_WINDOW_ACTIVE: number = 4;
const STYLE_TASK_ROW: number = 6;
const STYLE_TASK_DONE: number = 7;

export const ACT_FOCUS_WIN: number = 1;
export const ACT_SELECT_TASK: number = 2;
export const focusWindow = defineAction(ACT_FOCUS_WIN);
export const selectTask = defineAction(ACT_SELECT_TASK);

export interface WindowCard {
  x: number;
  vx: number;
  targetX: number;
  y: number;
  vy: number;
  targetY: number;
  scale: number;
  progress: number;
}

export interface ToastBanner {
  visible: boolean;
  opacity: number;
  offsetY: number;
  ttl: number;
  code: number;
}

export interface DesktopState {
  tick: number;
  activeWin: number;
  windows: WindowCard[];
  toast: ToastBanner;
}

export interface TaskItem {
  id: number;
  progress: number;
  done: boolean;
  label: string;
}

export function makeWindowCard(x: number, y: number, prog: number): WindowCard {
  return {
    x: x,
    vx: 0,
    targetX: x,
    y: y,
    vy: 0,
    targetY: y,
    scale: 100,
    progress: prog,
  };
}

export function initDesktopState(): DesktopState {
  return {
    tick: 0,
    activeWin: 0,
    windows: [
      makeWindowCard(20, 48, 35),
      makeWindowCard(230, 64, 65),
      makeWindowCard(430, 56, 85),
    ],
    toast: {
      visible: false,
      opacity: 0,
      offsetY: -24,
      ttl: 0,
      code: 0,
    },
  };
}

function stepSingleWindow(w: WindowCard, idx: number, activeWin: number, dt: number): WindowCard {
  const fx = -180 * (w.x - w.targetX) - 22 * w.vx;
  const nvx = w.vx + fx * dt;
  const nx = w.x + nvx * dt;
  const fy = -180 * (w.y - w.targetY) - 22 * w.vy;
  const nvy = w.vy + fy * dt;
  const ny = w.y + nvy * dt;
  return {
    ...w,
    x: nx,
    vx: nvx,
    y: ny,
    vy: nvy,
    scale: activeWin === idx ? 104 : 100,
    progress: idx === 0 ? (w.progress + 1) % 100 : w.progress,
  };
}

function stepWindowArray(wins: WindowCard[], activeWin: number, dt: number): WindowCard[] {
  let acc: WindowCard[] = wins;
  for (let i = 0; i < acc.length; i = i + 1) {
    acc = acc.with(i, stepSingleWindow(acc[i], i, activeWin, dt));
  }
  return acc;
}

export function stepDesktopPhysics(s: DesktopState, dt: number): DesktopState {
  return {
    ...s,
    tick: s.tick + 1,
    windows: stepWindowArray(s.windows, s.activeWin, dt),
  };
}

// Demonstrates Immer-style `produce(s, d => ...)` lowered at compile time to pure nested spreads
// + `.with(i, ...)` with ZERO runtime Proxy allocations!
export function retargetWindows(s: DesktopState, phase: number): DesktopState {
  return produce(s, (d) => {
    d.activeWin = phase % 3;
    d.windows[0].targetX = 16 + (phase % 4) * 18;
    d.windows[0].targetY = 44 + (phase % 3) * 12;
    d.windows[1].targetX = 220 + ((phase + 1) % 3) * 16;
    d.windows[1].targetY = 56 + ((phase + 2) % 3) * 10;
  });
}

export function triggerToast(s: DesktopState, code: number, ttl: number): DesktopState {
  return produce(s, (d) => {
    d.toast.visible = true;
    d.toast.opacity = 100;
    d.toast.offsetY = 8;
    d.toast.ttl = ttl;
    d.toast.code = code;
  });
}

export function stepToast(s: DesktopState): DesktopState {
  if (!s.toast.visible) {
    return s;
  }
  const nextTtl = s.toast.ttl - 1;
  const stillVis = nextTtl > 0;
  return produce(s, (d) => {
    d.toast.visible = stillVis;
    d.toast.opacity = stillVis ? 100 : 0;
    d.toast.offsetY = stillVis ? 8 : -24;
    d.toast.ttl = nextTtl;
  });
}

// ---------------------------------------------------------------------------
// Declarative TSX View (`<View>`, `<Text>`, `<Show>`, `<For>`, `onPress`, `class`)
// Zero manual `nb/qb/sb` or `allocNodeSlots`!
// ---------------------------------------------------------------------------

export function DesktopView(
  s: DesktopState,
  tasks: TaskItem[],
  ctx: number
): void {
  const w0 = s.windows[0];
  const w1 = s.windows[1];
  const w2 = s.windows[2];
  // Local BoxRect temporary is scalar-replaced into registers via SROA (0 heap allocs!)
  const inner0: BoxRect = { x: 12, y: 36, w: (w0.progress * 160) / 100, h: 10 };
  const inner1: BoxRect = { x: 12, y: 36, w: (w1.progress * 160) / 100, h: 10 };
  const inner2: BoxRect = { x: 12, y: 36, w: (w2.progress * 160) / 100, h: 10 };

  return (
    <View w={640} h={360} class="desktop-root bg-slate-950">
      <View x={0} y={0} w={640} h={32} class="topbar flex items-center bg-slate-900">
        <Text x={12} y={8}>Perceus Desktop</Text>
        <View x={480 + s.activeWin * 36} y={6} w={28} h={20} bgColor={0x38bdf8} value={s.tick} />
      </View>

      <View
        x={w0.x | 0}
        y={w0.y | 0}
        w={188}
        h={116}
        scaleX={w0.scale}
        scaleY={w0.scale}
        style={w0.scale > 100 ? STYLE_WINDOW_ACTIVE : STYLE_WINDOW}
        onPress={focusWindow(0)}
      >
        <Text x={12} y={10} text="Task Monitor A" />
        <View x={inner0.x} y={inner0.y} w={inner0.w | 0} h={inner0.h} bgColor={0x22c55e} />
      </View>

      <View
        x={w1.x | 0}
        y={w1.y | 0}
        w={188}
        h={116}
        scaleX={w1.scale}
        scaleY={w1.scale}
        style={w1.scale > 100 ? STYLE_WINDOW_ACTIVE : STYLE_WINDOW}
        onPress={focusWindow(1)}
      >
        <Text x={12} y={10} text="Task Monitor B" />
        <View x={inner1.x} y={inner1.y} w={inner1.w | 0} h={inner1.h} bgColor={0x22c55e} />
      </View>

      <View
        x={w2.x | 0}
        y={w2.y | 0}
        w={188}
        h={116}
        scaleX={w2.scale}
        scaleY={w2.scale}
        style={w2.scale > 100 ? STYLE_WINDOW_ACTIVE : STYLE_WINDOW}
        onPress={focusWindow(2)}
      >
        <Text x={12} y={10} text="Task Monitor C" />
        <View x={inner2.x} y={inner2.y} w={inner2.w | 0} h={inner2.h} bgColor={0x22c55e} />
      </View>

      <Show when={s.toast.visible}>
        <View
          x={200}
          y={s.toast.offsetY}
          w={240}
          h={28}
          opacity={s.toast.opacity}
          value={s.toast.code}
          class="toast-banner rounded bg-emerald-600"
        >
          <Text x={10} y={6} text="System Sync Complete" />
        </View>
      </Show>

      <For each={tasks} key={(item: TaskItem) => item.id}>
        {(item: TaskItem, index: number) => (
          <View
            x={20}
            y={184 + index * 24}
            w={600}
            h={20}
            style={item.done ? STYLE_TASK_DONE : STYLE_TASK_ROW}
            value={item.id}
            onPress={selectTask(item.id, item.label)}
          >
            <Text x={8} y={3} text={item.label} />
            <View x={360} y={5} w={item.progress * 2} h={10} bgColor={0x6366f1} />
          </View>
        )}
      </For>
    </View>
  );
}

export function runDesktopDemo(frames: number, host: RenderHost): DesktopState {
  const ctx = createUiSession(host, 256, 512, 128);
  mountView(DesktopView, ctx, ROOT_NODE_ID);

  let tasks: TaskItem[] = [
    { id: 101, progress: 25, done: false, label: "Compile OXBC v4" },
    { id: 102, progress: 60, done: false, label: "Verify Perceus RC" },
    { id: 103, progress: 100, done: true, label: "Pack Struct Slabs" },
    { id: 104, progress: 40, done: false, label: "Borrow View Tree" },
  ];
  let state: DesktopState = initDesktopState();

  for (let f = 0; f < frames; f = f + 1) {
    if (f % 30 === 10) {
      state = retargetWindows(state, (f / 30) | 0);
    }
    if (f % 45 === 15) {
      state = triggerToast(state, f, 12);
    }
    state = stepDesktopPhysics(state, 0.016);
    state = stepToast(state);

    if (f === 20) {
      tasks = [
        tasks[2],
        tasks[0],
        tasks[3],
        tasks[1],
        { id: 105, progress: 50, done: false, label: "Run LIS Diff" },
      ];
    } else if (f === 50) {
      tasks = [tasks[0], tasks[2], tasks[4], tasks[1]];
    }

    DesktopView(state, tasks, ctx);
    commitUiSession(ctx);
  }

  return state;
}
