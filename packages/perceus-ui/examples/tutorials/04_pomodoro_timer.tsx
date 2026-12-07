// Tutorial 04: Pomodoro Timer
// Concepts covered:
// - Event-driven `subscriptions(state, sub)` — zero polling on idle frames
// - Conditional `sub.interval(...)` that starts/stops automatically with `s.running`
// - Auto-cancelling `sub.timeout(...)` for transient completion banners
// - Declarative keyboard shortcuts via `sub.onKey(...)`
// - Transactional post-commit side effects (`fx.run(...)`)

import {
  Draft,
  Focus,
  Fx,
  Show,
  SubBuilder,
  Text,
  View,
  bindTx,
  createTreeMockHost,
  defineTx,
  mountElmApp,
  tw,
} from "../../src/index";
import { assertEq } from "./_harness";

export type PomodoroPhase = "work" | "break";

export interface PomodoroState {
  phase: PomodoroPhase;
  workSeconds: number;
  breakSeconds: number;
  remainingSec: number;
  running: boolean;
  completedPomodoros: number;
  bannerVisible: boolean;
  bannerText: string;
}

let chimePlayCount: number = 0;

function playCompletionChime(): void {
  chimePlayCount = chimePlayCount + 1;
}

function formatClock(totalSec: number): string {
  const safe = totalSec < 0 ? 0 : totalSec;
  const mins = (safe / 60) | 0;
  const secs = safe % 60;
  const mm = mins < 10 ? "0" + mins : "" + mins;
  const ss = secs < 10 ? "0" + secs : "" + secs;
  return `${mm}:${ss}`;
}

export const toggleRunningTx = defineTx((d: Draft<PomodoroState>) => {
  d.running = !d.running;
});

export const resetTimerTx = defineTx((d: Draft<PomodoroState>) => {
  d.running = false;
  d.remainingSec = d.phase === "work" ? d.workSeconds : d.breakSeconds;
});

export const dismissBannerTx = defineTx((d: Draft<PomodoroState>) => {
  d.bannerVisible = false;
});

export const tickOneSecondTx = defineTx((d: Draft<PomodoroState>, _nowMs: number, fx: Fx) => {
  const s = d as PomodoroState;
  if (!s.running) return s;

  if (s.remainingSec > 1) {
    return { ...s, remainingSec: s.remainingSec - 1 };
  }

  // Phase reached 00:00 -> switch between work and break, and emit post-commit audio chime.
  const finishedWork = s.phase === "work";
  const nextPhase: PomodoroPhase = finishedWork ? "break" : "work";
  fx.run(() => {
    playCompletionChime();
  });
  return {
    ...s,
    phase: nextPhase,
    remainingSec: nextPhase === "work" ? s.workSeconds : s.breakSeconds,
    running: false,
    completedPomodoros: finishedWork ? s.completedPomodoros + 1 : s.completedPomodoros,
    bannerVisible: true,
    bannerText: finishedWork ? "Focus session done! Take a short break." : "Break over! Ready to focus.",
  };
});

// Subscriptions reconcile ONLY when a transaction mutates state (0 CPU when paused/idle).
export function pomodoroSubscriptions(s: Focus<PomodoroState>, sub: SubBuilder): void {
  sub.onKey("Space", bindTx(s, toggleRunningTx));
  sub.onKey("R", bindTx(s, resetTimerTx));

  if (s.running) {
    sub.interval("pomodoro-sec", 1000, bindTx(s, tickOneSecondTx));
  }

  if (s.bannerVisible) {
    // Automatically cancelled if the user dismisses the banner early!
    sub.timeout("phase-banner", 3000, bindTx(s, dismissBannerTx));
  }
}

export function PomodoroApp(s: Focus<PomodoroState>) {
  const isWork = s.phase === "work";
  const total = isWork ? s.workSeconds : s.breakSeconds;
  const elapsedPct = total > 0 ? (((total - s.remainingSec) * 100) / total) | 0 : 0;

  return (
    <View class="w-[360] h-[280] bg-[#0f172a] p-4 flex-col gap-3">
      <View class="flex-row items-center justify-between">
        <Text class={tw("text-sm", isWork ? "text-[#f87171]" : "text-[#34d399]")}>
          {isWork ? "FOCUS SESSION" : "SHORT BREAK"}
        </Text>
        <Text class="text-xs text-[#94a3b8]">{`Completed: ${s.completedPomodoros}`}</Text>
      </View>

      {/* Big countdown clock */}
      <View class="h-[88] rounded-[12] bg-[#1e293b] flex items-center justify-center">
        <Text class="text-3xl text-[#f8fafc]">{formatClock(s.remainingSec)}</Text>
      </View>

      {/* Progress bar */}
      <View class="w-[328] h-[8] rounded-[4] bg-[#1e293b]">
        <View
          w={(elapsedPct * 328) / 100}
          h={8}
          class={tw("rounded-[4]", isWork ? "bg-[#ef4444]" : "bg-[#10b981]")}
        />
      </View>

      {/* Controls */}
      <View class="flex-row gap-2">
        <View
          class={tw(
            "w-[110] h-[36] rounded-[8] flex items-center justify-center",
            s.running ? "bg-[#d97706]" : "bg-[#2563eb]"
          )}
          onPress={bindTx(s, toggleRunningTx)}
        >
          <Text class="text-sm text-[#ffffff]">{s.running ? "Pause" : "Start"}</Text>
        </View>

        <View
          class="w-[90] h-[36] rounded-[8] bg-[#334155] flex items-center justify-center"
          onPress={bindTx(s, resetTimerTx)}
        >
          <Text class="text-sm text-[#e2e8f0]">Reset</Text>
        </View>
      </View>

      {/* Auto-dismissing completion toast */}
      <Show when={s.bannerVisible}>
        <View
          class="px-3 py-2 rounded-[8] bg-[#065f46]"
          onPress={bindTx(s, dismissBannerTx)}
        >
          <Text class="text-xs text-[#ecfdf5]">{s.bannerText}</Text>
        </View>
      </Show>
    </View>
  );
}

// ---------------------------------------------------------------------------
// Headless CLI demo run
// ---------------------------------------------------------------------------

export function runPomodoroDemo(): string {
  chimePlayCount = 0;
  const host = createTreeMockHost(false);
  const app = mountElmApp<PomodoroState>({
    init: () => ({
      phase: "work",
      workSeconds: 3, // Short 3s cycle for quick demo execution
      breakSeconds: 2,
      remainingSec: 3,
      running: false,
      completedPomodoros: 0,
      bannerVisible: false,
      bannerText: "",
    }),
    view: PomodoroApp,
    subscriptions: pomodoroSubscriptions,
    host,
  });

  // While paused, ticking does nothing (0 polling, 0 commits)
  assertEq(app.tick(1000), false, "paused timer skips idle ticks");

  // Start via keyboard shortcut ("Space")
  assertEq(app.key("Space", "click"), true, "Space shortcut handled");
  assertEq(app.peekState().running, true, "timer started by Space");

  // Advance 3 seconds -> finishes focus session, switches to break, fires Fx chime
  app.tick(2000);
  assertEq(app.peekState().remainingSec, 2, "tick 1 -> 2s left");
  app.tick(3000);
  assertEq(app.peekState().remainingSec, 1, "tick 2 -> 1s left");
  app.tick(4000);

  const afterWork = app.peekState();
  assertEq(afterWork.phase, "break", "transitioned to break phase");
  assertEq(afterWork.remainingSec, 2, "break timer initialized");
  assertEq(afterWork.running, false, "auto-paused between phases");
  assertEq(afterWork.completedPomodoros, 1, "incremented completed count");
  assertEq(afterWork.bannerVisible, true, "completion banner shown");
  assertEq(chimePlayCount, 1, "post-commit fx.run played chime once");

  // Banner auto-dismisses after 3000ms timeout
  app.tick(7100);
  assertEq(app.peekState().bannerVisible, false, "sub.timeout auto-dismissed banner");

  // Press "R" shortcut to reset
  app.key("R", "click");
  assertEq(app.peekState().remainingSec, 2, "R shortcut reset break timer");

  app.dispose();
  return "04_POMODORO_TIMER_OK";
}

const out = runPomodoroDemo();
if (typeof print === "function") print(out);
out;
