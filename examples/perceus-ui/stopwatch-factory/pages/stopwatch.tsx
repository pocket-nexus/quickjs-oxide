/** @jsxImportSource perceus-ui */
/**
 * Factory Stopwatch View (`apps/stopwatch-factory/StopwatchView.tsx` replica).
 *
 * - Top blue clock (`HH:MM`)
 * - Two 105x72 rounded-34 pill buttons: `#B3CDFF` LAP/RESET & `#9CF1B6`/`#FF9EAB` START/STOP
 * - Lower `#41484B` rounded-60 panel with elapsed `MM:SS.cc`, divider, and `<For>` lap list
 */

import { For, Show, Text, View, type Focus } from "perceus-ui";
import {
  formatStopwatchMs,
  goHome,
  pad2,
  stopwatchLeftAction,
  stopwatchRightAction,
  type StopwatchFactoryModel,
} from "../model";
import { TopClock } from "../widgets";

export function StopwatchPage(props: { m: Focus<StopwatchFactoryModel> }) {
  const { m } = props;
  const st = m.swState;
  const elapsedStr = formatStopwatchMs(m.swElapsedMs);
  const clockStr = `${pad2(m.hour)}:${pad2(m.minute)}`;

  return (
    <View
      class="absolute left-0 top-0 w-[466px] h-[466px] bg-black overflow-hidden"
      debugName="factory-stopwatch"
      onSwipe={(dir) => {
        if (dir === "up") goHome(m);
      }}
    >
      {/* Left Button: LAP / RESET */}
      <View
        class="absolute left-[109px] top-[54px] w-[105px] h-[72px] rounded-[34px] flex items-center justify-center bg-[#B3CDFF]"
        focusable
        debugName="sw-btn-left"
        onPress={() => stopwatchLeftAction(m)}
      >
        <Text class="text-xl text-[#2E487A]">
          {st === 2 ? "RESET" : "LAP"}
        </Text>
      </View>

      {/* Right Button: START / STOP */}
      <View
        class={
          st === 1
            ? "absolute left-[253px] top-[54px] w-[105px] h-[72px] rounded-[34px] items-center justify-center bg-[#FF9EAB]"
            : "absolute left-[253px] top-[54px] w-[105px] h-[72px] rounded-[34px] items-center justify-center bg-[#9CF1B6]"
        }
        focusable
        debugName="sw-btn-right"
        onPress={() => stopwatchRightAction(m)}
      >
        <Text
          class={
            st === 1
              ? "text-xl text-[#7A1926]"
              : "text-xl text-[#176C31]"
          }
        >
          {st === 1 ? "STOP" : "START"}
        </Text>
      </View>

      {/* Lower #41484B Panel */}
      <View class="absolute left-0 top-[148px] w-[466px] h-[330px] rounded-[60px] bg-[#41484B]">
        <View class="absolute left-0 top-[24px] w-[466px] h-[60px] flex items-center justify-center">
          <Text class="text-4xl text-white" debugName="sw-elapsed">
            {elapsedStr}
          </Text>
        </View>
        <View class="absolute left-[153px] top-[96px] w-[160px] h-[4px] rounded-[6px] bg-[#58646A]" />

        <View class="absolute left-[48px] top-[112px] w-[370px] h-[196px] flex flex-col gap-1.5 overflow-hidden">
          <Show when={m.swLaps.length === 0}>
            <View class="w-full h-[64px] flex items-center justify-center">
              <Text class="text-xl text-[#94A3B8]">No Laps</Text>
            </View>
          </Show>
          <For each={m.swLaps} key={(row) => row.id}>
            {(row) => (
              <View class="w-full h-[32px] flex flex-row items-center justify-between px-4">
                <Text class="text-lg text-[#CBD5E1]">{`Lap ${row.index}`}</Text>
                <Text class="text-lg text-white">
                  {formatStopwatchMs(row.splitMs)}
                </Text>
              </View>
            )}
          </For>
        </View>
      </View>

      {/* Blue Top Clock (tap for Home) */}
      <TopClock timeText={clockStr} tintBlue={true} onTap={() => goHome(m)} />
    </View>
  );
}
