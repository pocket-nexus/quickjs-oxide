/** @jsxImportSource perceus-ui */
/**
 * Factory Lucky Wheel View (`apps/stopwatch-factory/WheelView.tsx` replica).
 * Option count selector (2-8) + spinning wheel with real `images/lucky_wheel_pointer.png`.
 */

import { Image, Show, Text, View, type Focus } from "perceus-ui";
import {
  goHome,
  wheelAdjustCount,
  wheelEnter,
  wheelSpin,
  type StopwatchFactoryModel,
} from "../model";
import { OkButton } from "../widgets";

export function WheelPage(props: { m: Focus<StopwatchFactoryModel> }) {
  const { m } = props;
  return (
    <View
      class="absolute left-0 top-0 w-[466px] h-[466px] bg-[#3B3B3B] overflow-hidden"
      debugName="factory-wheel"
      onLongPress={() => goHome(m)}
      onSwipe={(dir) => {
        if (dir === "up") goHome(m);
      }}
    >
      {/* Screen 0: Select Number of Options */}
      <Show when={m.wheelScreen === 0}>
        <View class="absolute left-0 top-[75px] w-[466px] h-[34px] flex items-center justify-center">
          <Text class="text-2xl font-bold text-white">Number of Options</Text>
        </View>

        <View class="absolute left-[56px] top-[148px] w-[354px] h-[144px] rounded-[52px] bg-[#4C4C4C] flex flex-row items-center justify-between px-8">
          <View
            class="w-[72px] h-[72px] rounded-full bg-[#737373] flex items-center justify-center"
            focusable
            onPress={() => wheelAdjustCount(m, -1)}
          >
            <Text class="text-4xl text-white">-</Text>
          </View>
          <Text class="text-4xl text-white">{`${m.wheelCount}`}</Text>
          <View
            class="w-[72px] h-[72px] rounded-full bg-[#737373] flex items-center justify-center"
            focusable
            onPress={() => wheelAdjustCount(m, 1)}
          >
            <Text class="text-4xl text-white">+</Text>
          </View>
        </View>

        <OkButton label="OK" onPress={() => wheelEnter(m)} />
      </Show>

      {/* Screen 1: Spinning Wheel */}
      <Show when={m.wheelScreen === 1}>
        <View
          class="absolute left-0 top-0 w-[466px] h-[466px] bg-[#202020] flex items-center justify-center"
          focusable
          onPress={() => wheelSpin(m)}
        >
          {/* Multi-color Wheel Ring */}
          <View class="absolute left-[28px] top-[28px] w-[410px] h-[410px] rounded-full bg-[#2B2B2B] border-[14px] border-[#4AD78C]" />
          <View class="absolute left-[56px] top-[56px] w-[354px] h-[354px] rounded-full bg-[#202020] border-[10px] border-[#7AC4F5]" />
          <View class="absolute left-[84px] top-[84px] w-[298px] h-[298px] rounded-full bg-[#262626] border-[8px] border-[#F4CA63]" />

          {/* Status / Winner Readout */}
          <View class="absolute left-0 top-[76px] w-[466px] h-[34px] flex items-center justify-center">
            <Text class="text-2xl font-bold text-[#F4CA63]">
              {m.wheelWinner > 0
                ? `Option #${m.wheelWinner}`
                : m.wheelVel > 0
                  ? "Spinning..."
                  : `Tap to Spin (1-${m.wheelCount})`}
            </Text>
          </View>

          {/* Real Rotating Factory Pointer PNG */}
          <View
            class="absolute left-[186px] top-[159px] w-[128px] h-[128px]"
            style={{ rotate: m.wheelAngle, originX: -0.1328125, originY: 0.078125 }}
          >
            <Image
              class="w-[128px] h-[128px]"
              src="images/lucky_wheel_pointer.png"
            />
          </View>
        </View>
      </Show>
    </View>
  );
}
