/** @jsxImportSource perceus-ui */
/**
 * Lucky Wheel (`apps/stopwatch-factory/WheelView.tsx`).
 *
 * Pick 2-8 options, then tap (or KEYB) to spin the factory pointer; it
 * decelerates every frame and the sector it stops on wins.
 */

import { Image, Text, View, tx, type Draft, type Focus, type Sub } from "perceus-ui";
import { clamp } from "../format";
import { click, type Model, type WheelState } from "../model";
import { sendBoardRequest } from "../pak_bridge";
import { goHome } from "../system";
import { OkButton, ScreenTitle } from "../widgets";

const STOP_VELOCITY = 0.15;

export const enterWheel = tx((w: Draft<WheelState>) => {
  w.screen = "options";
  w.velocity = 0;
});

export const adjustOptions = tx((m: Draft<Model>, delta: number) => {
  click(m, delta < 0 ? "A" : "B");
  m.wheel.options = clamp(m.wheel.options + delta, 2, 8);
});

export function subscribeWheel(m: Focus<Model>, sub: Sub) {
  sub.button("A", () => goHome(m));
  sub.button("B", () => spinWheel(m));
  if (m.wheel.velocity > 0) {
    sub.frame(() => stepWheel(m));
  }
}

export const showWheel = tx((m: Draft<Model>) => {
  click(m, "B");
  m.wheel.screen = "spin";
  m.wheel.angle = 0;
  m.wheel.velocity = 0;
  m.wheel.winner = null;
});

export const spinWheel = tx((m: Draft<Model>) => {
  click(m, "B");
  const w = m.wheel;
  if (w.velocity < 4) {
    // Deterministic pseudo-random kick seeded from the clock and the current angle.
    const seed = (m.clock.second * 37 + m.launcher.index * 13 + Math.round(w.angle)) % 17;
    w.velocity = 22 + seed * 0.85;
    w.winner = null;
  }
});

export const stepWheel = tx((m: Draft<Model>) => {
  const w = m.wheel;
  if (w.velocity <= STOP_VELOCITY) return;
  w.angle = (w.angle + w.velocity) % 360;
  w.velocity *= 0.975;
  if (w.velocity <= STOP_VELOCITY) {
    w.velocity = 0;
    const sector = 360 / w.options;
    w.winner = Math.floor((((w.angle % 360) + 360) % 360) / sector) + 1;
    if (m.settings.buttonSfx) sendBoardRequest("tone 100 0.08");
    if (m.settings.buttonVibrate) sendBoardRequest("vibrate 40 80");
  }
});

function RoundKey(props: { label: string; onPress: () => void }) {
  return (
    <View
      class="w-[72px] h-[72px] rounded-full bg-[#737373] flex items-center justify-center"
      focusable
      onPress={props.onPress}
    >
      <Text class="text-4xl text-white">{props.label}</Text>
    </View>
  );
}

function OptionsScreen(props: { m: Focus<Model> }) {
  const { m } = props;
  return (
    <>
      <ScreenTitle top={75} text="Number of Options" />
      <View class="absolute left-[56px] top-[148px] w-[354px] h-[144px] rounded-[52px] bg-[#4C4C4C] flex flex-row items-center justify-between px-8">
        <RoundKey label="-" onPress={() => adjustOptions(m, -1)} />
        <Text class="text-4xl text-white">{`${m.wheel.options}`}</Text>
        <RoundKey label="+" onPress={() => adjustOptions(m, 1)} />
      </View>
      <OkButton onPress={() => showWheel(m)} />
    </>
  );
}

function SpinScreen(props: { m: Focus<Model> }) {
  const { m } = props;
  const w = m.wheel;
  const status =
    w.winner !== null
      ? `Option #${w.winner}`
      : w.velocity > 0
        ? "Spinning..."
        : `Tap to Spin (1-${w.options})`;

  return (
    <View
      class="absolute left-0 top-0 w-[466px] h-[466px] bg-[#202020] flex items-center justify-center"
      focusable
      onPress={() => spinWheel(m)}
    >
      <View class="absolute left-[28px] top-[28px] w-[410px] h-[410px] rounded-full bg-[#2B2B2B] border-[14px] border-[#4AD78C]" />
      <View class="absolute left-[56px] top-[56px] w-[354px] h-[354px] rounded-full bg-[#202020] border-[10px] border-[#7AC4F5]" />
      <View class="absolute left-[84px] top-[84px] w-[298px] h-[298px] rounded-full bg-[#262626] border-[8px] border-[#F4CA63]" />

      <View class="absolute left-0 top-[76px] w-[466px] h-[34px] flex items-center justify-center">
        <Text class="text-2xl font-bold text-[#F4CA63]">{status}</Text>
      </View>

      <View
        class="absolute left-[186px] top-[159px] w-[128px] h-[128px]"
        style={{ rotate: w.angle, originX: -0.1328125, originY: 0.078125 }}
      >
        <Image class="w-[128px] h-[128px]" src="images/lucky_wheel_pointer.png" />
      </View>
    </View>
  );
}

export function WheelPage(props: { m: Focus<Model> }) {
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
      {m.wheel.screen === "options" ? <OptionsScreen m={m} /> : <SpinScreen m={m} />}
    </View>
  );
}
