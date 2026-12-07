// Reusable Multi-Instance UI Components for M5Stack Tab5 Factory (v3 TSX).

import { View, tw } from "../../src/index";
import { CHART_INDICES, sampleBarHeight } from "./state";

export function Chart(samples: Int32Array, count: number, _tick: number) {
  return (
    <View class="w-[121.5] h-[60] rounded-[6] bg-[#383838] flex-row items-center justify-center overflow-hidden">
      {CHART_INDICES.map((idx: number) => (
        <View class="w-[2] bg-[#40FFA1]" style={{ height: sampleBarHeight(samples, count, idx) }} />
      ))}
    </View>
  );
}

export function RecordSpinner(recording: boolean) {
  return (
    <View class="absolute left-0 top-0 w-full h-full">
      <View class="absolute left-0 top-0 w-[38] h-[38] bg-[#2F3237] arc-start-[0] arc-sweep-[360] arc-width-[1.5]" />
      <View class="absolute left-0 top-0 w-full h-full animate-spin">
        <View
          class={tw(
            "absolute left-0 top-0 w-[38] h-[38] arc-start-[0] arc-sweep-[60] arc-width-[1.5]",
            recording ? "bg-[#E17822]" : "bg-[#32CC72]"
          )}
        />
      </View>
    </View>
  );
}

export function MusicSpinner() {
  return (
    <View class="absolute left-0 top-0 w-full h-full">
      <View class="absolute left-0 top-0 w-[45] h-[45] bg-[#2F3237] arc-start-[0] arc-sweep-[360] arc-width-[2]" />
      <View class="absolute left-0 top-0 w-full h-full animate-spin">
        <View class="absolute left-0 top-0 w-[45] h-[45] bg-[#31D584] arc-start-[0] arc-sweep-[60] arc-width-[2]" />
      </View>
    </View>
  );
}

export function DropdownChevron() {
  return (
    <View class="relative w-[8] h-[6]">
      <View class="absolute left-0 top-[2] w-[5] h-[1.5] bg-[#EEEEEE] rotate-45" />
      <View class="absolute left-[3] top-[2] w-[5] h-[1.5] bg-[#EEEEEE] rotate-315" />
    </View>
  );
}
