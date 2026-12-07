// Declarative Desktop Showcase in Perceus-UI v4 (Composable FBIP Elm + TSX + Tailwind):
// - Pure typed `DesktopState` (`PackedStruct` + `WinSlice[]` + `ToastSlice` + `TaskItem[]`)
// - Optical `$focus(...)` slice lenses (`TREE_BORROW`) + O(1) `DirtyPathMask` subtree skipping
// - `defineTx` / `$tx` / `bindTx` zero-closure transitions lowered to in-place Perceus reuse
// - `<WindowFrame><Slot /></WindowFrame>` zero-VNode `children` composition
// - Event-driven `desktopSubscriptions` (`sub.onFrame` + auto-cancelling `sub.timeout`)

import {
  $focus,
  $tx,
  BoxRect,
  Draft,
  Focus,
  For,
  RenderHost,
  Show,
  Slot,
  SubBuilder,
  Text,
  View,
  bindTx,
  createHistory,
  defineTx,
  f32,
  mountElmApp,
  tw,
} from "../src/index";

export interface WinSlice {
  idx: number;
  title: string;
  x: f32;
  vx: f32;
  targetX: f32;
  y: f32;
  vy: f32;
  targetY: f32;
  progress: number;
}

export interface ToastSlice {
  visible: boolean;
  y: f32;
  vy: f32;
  targetY: f32;
  code: number;
  seq: number;
}

export interface TaskItem {
  id: number;
  progress: number;
  done: boolean;
  label: string;
}

export interface DesktopState {
  activeWin: number;
  frameTick: number;
  selectedTaskLabel: string;
  windows: WinSlice[];
  toast: ToastSlice;
  tasks: TaskItem[];
}

function stepWinSpring(w: WinSlice, dt: f32): WinSlice {
  const fx: f32 = -180 * (w.x - w.targetX) - 22 * w.vx;
  const nvx: f32 = w.vx + fx * dt;
  const nx: f32 = w.x + nvx * dt;
  const fy: f32 = -180 * (w.y - w.targetY) - 22 * w.vy;
  const nvy: f32 = w.vy + fy * dt;
  const ny: f32 = w.y + nvy * dt;
  const nextProg = w.idx === 0 ? (w.progress + 1) % 100 : w.progress;
  return {
    ...w,
    x: nx,
    vx: nvx,
    y: ny,
    vy: nvy,
    progress: nextProg,
  };
}

function stepWinArray(wins: WinSlice[], dt: f32): WinSlice[] {
  let acc: WinSlice[] = wins;
  for (let i = 0; i < acc.length; i = i + 1) {
    acc = acc.with(i, stepWinSpring(acc[i], dt));
  }
  return acc;
}

function stepToastSpring(t: ToastSlice, dt: f32): ToastSlice {
  const fy: f32 = -200 * (t.y - t.targetY) - 24 * t.vy;
  const nvy: f32 = t.vy + fy * dt;
  const ny: f32 = t.y + nvy * dt;
  return { ...t, y: ny, vy: nvy };
}

export const focusWindowTx = defineTx((d: Draft<DesktopState>, idx: number) => {
  d.activeWin = idx;
});

export const showToastTx = defineTx((d: Draft<ToastSlice>, code: number) => {
  d.visible = true;
  d.code = code;
  d.seq += 1;
  d.targetY = 8;
});

export const hideToastTx = defineTx((d: Draft<ToastSlice>) => {
  d.visible = false;
  d.targetY = -28;
});

function retargetWinAt(w: WinSlice, idx: number, phase: number): WinSlice {
  let tx: f32 = w.targetX;
  let ty: f32 = w.targetY;
  if (idx === 0) {
    tx = 16 + (phase % 4) * 18;
    ty = 44 + (phase % 3) * 12;
  } else if (idx === 1) {
    tx = 220 + ((phase + 1) % 3) * 16;
    ty = 56 + ((phase + 2) % 3) * 10;
  } else {
    tx = 424 - (phase % 3) * 12;
    ty = 50 + (phase % 2) * 14;
  }
  return { ...w, targetX: tx, targetY: ty };
}

export function retargetDesktopPure(s: DesktopState, phase: number): DesktopState {
  let wins: WinSlice[] = s.windows;
  for (let i = 0; i < wins.length; i = i + 1) {
    wins = wins.with(i, retargetWinAt(wins[i], i, phase));
  }
  return {
    ...s,
    activeWin: phase % 3,
    windows: wins,
  };
}

function stepDesktopFramePure(s: DesktopState, dtSec: number): DesktopState {
  const dt: f32 = dtSec > 0 ? dtSec : 0.0166667;
  return {
    ...s,
    frameTick: s.frameTick + 1,
    windows: stepWinArray(s.windows, dt),
    toast: stepToastSpring(s.toast, dt),
  };
}

export const stepFrameTx = defineTx((d: Draft<DesktopState>, dtSec: number) => {
  return stepDesktopFramePure(d as DesktopState, dtSec);
});

export function desktopSubscriptions(s: Focus<DesktopState>, sub: SubBuilder): void {
  sub.onFrame("physics", bindTx(s, stepFrameTx));
  if (s.toast.visible) {
    sub.timeout(`toast:${s.toast.seq}`, 200, bindTx($focus(s.toast), hideToastTx));
  }
}

function WindowFrame(p: {
  active: boolean;
  x: number;
  y: number;
  title: string;
}) {
  return (
    <View
      class={tw(
        "absolute left-0 top-0 w-[188] h-[116] rounded-[10]",
        p.active ? "bg-[#1e293b] border border-[#38bdf8]" : "bg-[#0f172a] border border-[#334155]"
      )}
      style={{
        x: p.x,
        y: p.y,
        scaleX: p.active ? 104 : 100,
        scaleY: p.active ? 104 : 100,
      }}
    >
      <Text x={12} y={10} class="text-sm text-[#f8fafc]" text={p.title} />
      <Slot />
    </View>
  );
}

function WindowCard(s: Focus<DesktopState>, w: Focus<WinSlice>) {
  const active = s.activeWin === w.idx;
  // Local `BoxRect` is scalar-replaced into registers via SROA (0 heap allocations).
  const bar: BoxRect = {
    x: 12,
    y: 36,
    w: ((w.progress * 160) / 100) | 0,
    h: 10,
  };
  return (
    <View onPress={bindTx(s, focusWindowTx, w.idx)}>
      <WindowFrame active={active} x={w.x | 0} y={w.y | 0} title={w.title}>
        <View x={bar.x} y={bar.y} w={bar.w} h={bar.h} class="rounded-[4] bg-[#22c55e]" />
      </WindowFrame>
    </View>
  );
}

function ToastBanner(t: Focus<ToastSlice>) {
  return (
    <Show when={t.visible} keepAlive={true}>
      <View
        x={200}
        y={t.y | 0}
        w={240}
        h={28}
        value={t.code}
        class="rounded-[6] bg-[#059669]"
      >
        <Text x={10} y={6} class="text-xs text-[#ffffff]" text="System Sync Complete" />
      </View>
    </Show>
  );
}

export function DesktopApp(s: Focus<DesktopState>) {
  return (
    <View w={640} h={360} class="w-[640] h-[360] bg-[#020617]">
      <View x={0} y={0} w={640} h={32} class="w-[640] h-[32] flex items-center bg-[#0f172a]">
        <Text x={12} y={8} class="text-sm text-[#e2e8f0]">
          {`Perceus Desktop · ${s.selectedTaskLabel}`}
        </Text>
        <View
          x={480 + s.activeWin * 36}
          y={6}
          w={28}
          h={20}
          value={s.frameTick}
          class="rounded-[4] bg-[#38bdf8]"
        />
      </View>

      <WindowCard s={s} w={$focus(s.windows[0])} />
      <WindowCard s={s} w={$focus(s.windows[1])} />
      <WindowCard s={s} w={$focus(s.windows[2])} />

      <ToastBanner t={$focus(s.toast)} />

      <For each={$focus(s.tasks)} key={(item: TaskItem) => item.id}>
        {(item: Focus<TaskItem>, index: number) => (
          <View
            x={20}
            y={184 + index * 24}
            w={600}
            h={20}
            value={item.id}
            class={tw("rounded-[4]", item.done ? "bg-[#14532d]" : "bg-[#1e293b]")}
            onPress={$tx(s, (d) => {
              d.selectedTaskLabel = item.label;
            })}
          >
            <Text x={8} y={3} class="text-xs text-[#f1f5f9]" text={item.label} />
            <View x={360} y={5} w={item.progress * 2} h={10} class="rounded-[3] bg-[#6366f1]" />
          </View>
        )}
      </For>
    </View>
  );
}

export function createInitialDesktopState(): DesktopState {
  return {
    activeWin: 0,
    frameTick: 0,
    selectedTaskLabel: "Ready",
    windows: [
      { idx: 0, title: "Task Monitor A", x: 20, vx: 0, targetX: 20, y: 48, vy: 0, targetY: 48, progress: 35 },
      { idx: 1, title: "Task Monitor B", x: 230, vx: 0, targetX: 230, y: 64, vy: 0, targetY: 64, progress: 65 },
      { idx: 2, title: "Task Monitor C", x: 430, vx: 0, targetX: 430, y: 56, vy: 0, targetY: 56, progress: 85 },
    ],
    toast: { visible: false, y: -28, vy: 0, targetY: -28, code: 0, seq: 0 },
    tasks: [
      { id: 101, progress: 25, done: false, label: "Compile OXBC v4" },
      { id: 102, progress: 60, done: false, label: "Verify Perceus RC" },
      { id: 103, progress: 100, done: true, label: "Pack Struct Slabs" },
      { id: 104, progress: 40, done: false, label: "Borrow View Tree" },
    ],
  };
}

export function runDesktopDemo(frames: number, host: RenderHost): number {
  const history = createHistory<DesktopState>(8);
  const app = mountElmApp<DesktopState>({
    init: createInitialDesktopState,
    view: DesktopApp,
    subscriptions: desktopSubscriptions,
    host,
  });

  for (let f = 0; f < frames; f = f + 1) {
    if (f % 30 === 10) {
      const cur = app.peekState();
      history.checkpoint(cur);
      app.replaceState(retargetDesktopPure(cur, (f / 30) | 0));
    }
    if (f % 45 === 15) {
      const cur = app.peekState();
      app.replaceState({ ...cur, toast: showToastTx(cur.toast, f) });
    }
    if (f === 20) {
      const cur = app.peekState();
      const t = cur.tasks;
      app.replaceState({
        ...cur,
        tasks: [
          t[2],
          t[0],
          t[3],
          t[1],
          { id: 105, progress: 50, done: false, label: "Run LIS Diff" },
        ],
      });
    } else if (f === 50) {
      const cur = app.peekState();
      const t = cur.tasks;
      app.replaceState({
        ...cur,
        tasks: [t[0], t[2], t[4], t[1]],
      });
    }
    app.tick((f + 1) * 16.6667);
  }
  const finalTick = app.peekState().frameTick;
  app.dispose();
  return finalTick;
}
