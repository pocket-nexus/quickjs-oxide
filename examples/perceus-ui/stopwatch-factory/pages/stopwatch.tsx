/** @jsxImportSource perceus-ui */
/**
 * M5Stack StopWatch Factory — Page 3: 60 Hz Split/Lap Stopwatch
 *
 * Uses `<For>` for cumulative & split lap history and borrow-only `min` / `max`
 * combinators to highlight fastest (emerald) and slowest (rose) splits.
 */

import { For, Show, Text, View, cx, max, min, type Focus } from "perceus-ui";
import { Badge, Button } from "perceus-ui/kit";
import {
  formatChronoMs,
  navigateBack,
  swLapOrReset,
  swToggleRun,
  type StopwatchFactoryModel,
} from "../model";

export function StopwatchPage(props: { m: Focus<StopwatchFactoryModel> }) {
  const { m } = props;
  const sw = m.stopwatch;
  const lapCount = sw.laps.length;
  const fastestSplit = lapCount >= 2 ? min(sw.laps, (l) => l.splitMs) : -1;
  const slowestSplit = lapCount >= 2 ? max(sw.laps, (l) => l.splitMs) : -1;
  const currentSplitMs = Math.max(0, Math.round(sw.elapsedMs) - sw.lastLapAtMs);

  return (
    <View
      class="w-[466px] h-[466px] rounded-full bg-black p-7 flex-col items-center justify-between"
      debugName="page-stopwatch"
    >
      {/* Header */}
      <View class="flex-row items-center gap-2">
        <Text class="text-sm font-bold text-[#eab308]">CHRONOGRAPH</Text>
        <Badge
          text={sw.running ? "60Hz RUN" : "STOPPED"}
          tone={sw.running ? "success" : "default"}
          debugName="sw-state-badge"
        />
      </View>

      {/* Main Digital Chrono Readout */}
      <View class="flex-col items-center gap-1">
        <Text class="text-5xl font-bold text-[#d8f2ff]" debugName="sw-main-time">
          {formatChronoMs(sw.elapsedMs)}
        </Text>
        <Text class="text-xs text-[#94a3b8]" debugName="sw-split-time">
          {`Current Split: ${formatChronoMs(currentSplitMs)}`}
        </Text>
      </View>

      {/* Key A (Yellow) / Key B (Blue) Transport */}
      <View class="flex-row items-center gap-3">
        <Button
          label={sw.running ? "[A] Stop" : "[A] Start"}
          variant={sw.running ? "danger" : "primary"}
          debugName="btn-sw-toggle"
          onPress={() => swToggleRun(m)}
        />
        <Button
          label={sw.running ? "[B] Lap" : "[B] Reset"}
          variant="secondary"
          debugName="btn-sw-lap-reset"
          onPress={() => swLapOrReset(m)}
        />
        <Button
          label="Home"
          variant="ghost"
          debugName="btn-sw-back"
          onPress={() => navigateBack(m)}
        />
      </View>

      {/* Keyed Lap List (`<For>`) with Fastest/Slowest Highlighting */}
      <View class="w-80 h-32 rounded-[16px] bg-[#0b1120] p-2.5 flex-col gap-1" debugName="sw-lap-list">
        <Show
          when={lapCount > 0}
          fallback={
            <Text class="text-xs text-[#64748b]">
              Press KEYB while running to record split laps
            </Text>
          }
        >
          <For each={sw.laps} key={(lap) => lap.lapNumber}>
            {(lap) => {
              const isFastest =
                fastestSplit > 0 && lap.splitMs === fastestSplit;
              const isSlowest =
                slowestSplit > 0 &&
                fastestSplit !== slowestSplit &&
                lap.splitMs === slowestSplit;

              return (
                <View
                  class="px-2 py-1 rounded-lg bg-[#111827] flex-row items-center justify-between"
                  debugName={`sw-lap-${lap.lapNumber}`}
                >
                  <Text
                    class={cx(
                      "text-xs font-bold",
                      isFastest
                        ? "text-[#34d399]"
                        : isSlowest
                          ? "text-[#f87171]"
                          : "text-[#cbd5e1]",
                    )}
                  >
                    {isFastest
                      ? `L${lap.lapNumber} FAST`
                      : isSlowest
                        ? `L${lap.lapNumber} SLOW`
                        : `L${lap.lapNumber}`}
                  </Text>
                  <Text class="text-xs text-[#94a3b8]">
                    {`+${formatChronoMs(lap.splitMs)}`}
                  </Text>
                  <Text class="text-xs font-bold text-white">
                    {formatChronoMs(lap.totalMs)}
                  </Text>
                </View>
              );
            }}
          </For>
        </Show>
      </View>
    </View>
  );
}
