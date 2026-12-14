/** @jsxImportSource perceus-ui */
/**
 * Stopwatch (`apps/stopwatch-factory/StopwatchView.tsx`).
 *
 * Split chronograph: KEYB / right pill starts and stops, KEYA / left pill
 * records a lap while running and resets while paused. Time advances by the
 * real frame delta while running, so the readout is independent of frame rate.
 */

import { For, Show, Text, View, tx, type Draft, type Focus, type Sub } from "perceus-ui";
import { formatClock, formatStopwatchMs } from "../format";
import { click, type Model, type StopwatchState } from "../model";
import { goHome } from "../system";
import { TopClock } from "../widgets";

const MAX_LAPS = 20;

/** Right action: start, stop, resume. */
export const toggleRunning = tx((m: Draft<Model>) => {
  click(m, "B");
  m.stopwatch.status = m.stopwatch.status === "running" ? "paused" : "running";
});

/** Left action: lap while running, reset while paused. */
export const lapOrReset = tx((m: Draft<Model>) => {
  click(m, "A");
  const sw = m.stopwatch;
  if (sw.status === "paused") {
    sw.status = "idle";
    sw.elapsedMs = 0;
    sw.laps.clear();
  } else if (sw.status === "running") {
    const previousTotal = sw.laps.length > 0 ? sw.laps[0]!.totalMs : 0;
    sw.laps.unshift({
      id: sw.nextLapId,
      index: sw.laps.length + 1,
      splitMs: Math.max(0, sw.elapsedMs - previousTotal),
      totalMs: sw.elapsedMs,
    });
    sw.nextLapId += 1;
    sw.laps.truncate(MAX_LAPS);
  }
});

/** Frame step while running: advance the stopwatch slice by the real frame delta. */
export const advanceStopwatch = tx((sw: Draft<StopwatchState>, dtMs: number) => {
  if (sw.status === "running") {
    sw.elapsedMs += dtMs;
  }
});

export function subscribeStopwatch(m: Focus<Model>, sub: Sub) {
  sub.button("A", () => lapOrReset(m));
  sub.button("B", () => toggleRunning(m));
  if (m.stopwatch.status === "running") {
    sub.frame((_now, dt) => advanceStopwatch(m.stopwatch, dt));
  }
}

export function StopwatchPage(props: { m: Focus<Model> }) {
  const { m } = props;
  const running = m.stopwatch.status === "running";

  return (
    <View
      class="absolute left-0 top-0 w-[466px] h-[466px] bg-black overflow-hidden"
      debugName="factory-stopwatch"
      onSwipe={(dir) => {
        if (dir === "up") goHome(m);
      }}
    >
      <View
        class="absolute left-[109px] top-[54px] w-[105px] h-[72px] rounded-[34px] flex items-center justify-center bg-[#B3CDFF]"
        focusable
        debugName="sw-btn-left"
        onPress={() => lapOrReset(m)}
      >
        <Text class="text-xl text-[#2E487A]">
          {m.stopwatch.status === "paused" ? "RESET" : "LAP"}
        </Text>
      </View>

      <View
        class={
          running
            ? "absolute left-[253px] top-[54px] w-[105px] h-[72px] rounded-[34px] flex items-center justify-center bg-[#FF9EAB]"
            : "absolute left-[253px] top-[54px] w-[105px] h-[72px] rounded-[34px] flex items-center justify-center bg-[#9CF1B6]"
        }
        focusable
        debugName="sw-btn-right"
        onPress={() => toggleRunning(m)}
      >
        <Text class={running ? "text-xl text-[#7A1926]" : "text-xl text-[#176C31]"}>
          {running ? "STOP" : "START"}
        </Text>
      </View>

      <View class="absolute left-0 top-[148px] w-[466px] h-[330px] rounded-[60px] bg-[#41484B]">
        <View class="absolute left-0 top-[24px] w-[466px] h-[60px] flex items-center justify-center">
          <Text class="text-4xl text-white" debugName="sw-elapsed">
            {formatStopwatchMs(m.stopwatch.elapsedMs)}
          </Text>
        </View>
        <View class="absolute left-[153px] top-[96px] w-[160px] h-[4px] rounded-[6px] bg-[#58646A]" />

        <View class="absolute left-[48px] top-[112px] w-[370px] h-[196px] flex flex-col gap-1.5 overflow-hidden">
          <Show when={m.stopwatch.laps.length === 0}>
            <View class="w-full h-[64px] flex items-center justify-center">
              <Text class="text-xl text-[#94A3B8]">No Laps</Text>
            </View>
          </Show>
          <For each={m.stopwatch.laps} key={(lap) => lap.id}>
            {(lap) => (
              <View class="w-full h-[32px] flex flex-row items-center justify-between px-4">
                <Text class="text-lg text-[#CBD5E1]">{`Lap ${lap.index}`}</Text>
                <Text class="text-lg text-white">{formatStopwatchMs(lap.splitMs)}</Text>
              </View>
            )}
          </For>
        </View>
      </View>

      <TopClock
        text={formatClock(m.clock.hour, m.clock.minute)}
        tone="blue"
        onTap={() => goHome(m)}
      />
    </View>
  );
}
