/** @jsxImportSource perceus-ui */
/**
 * Factory FFT Spectrum View (`apps/stopwatch-factory/FftView.tsx` replica).
 * 40 mirrored radial bars (`#C19BFF` -> `#FF66BC`) around pulsing `#F8C6E7` Hz disc.
 */

import { Index, Show, Text, View, type Focus } from "perceus-ui";
import {
  fftAngle,
  fftLen,
  fftLevel,
  fftToggleLabels,
  goHome,
  type StopwatchFactoryModel,
} from "../model";

export function FftPage(props: { m: Focus<StopwatchFactoryModel> }) {
  const { m } = props;
  const tick = m.fftTick;
  return (
    <View
      class="absolute left-0 top-0 w-[466px] h-[466px] bg-[#1F1528] overflow-hidden"
      focusable
      debugName="factory-fft"
      onPress={() => fftToggleLabels(m)}
      onLongPress={() => goHome(m)}
      onSwipe={(dir) => {
        if (dir === "up") goHome(m);
      }}
    >
      <Index each={fftLen}>
        {(len, i) => (
          <View
            class={
              tick >= 0 && fftLevel[i]! === 0
                ? "absolute left-[233px] top-[227px] h-[12px] bg-[#C19BFF]"
                : fftLevel[i]! === 1
                  ? "absolute left-[233px] top-[227px] h-[12px] bg-[#CB93F6]"
                  : fftLevel[i]! === 2
                    ? "absolute left-[233px] top-[227px] h-[12px] bg-[#D58AEC]"
                    : fftLevel[i]! === 3
                      ? "absolute left-[233px] top-[227px] h-[12px] bg-[#DF82E3]"
                      : fftLevel[i]! === 4
                        ? "absolute left-[233px] top-[227px] h-[12px] bg-[#E97AE0]"
                        : fftLevel[i]! === 5
                          ? "absolute left-[233px] top-[227px] h-[12px] bg-[#F075D6]"
                          : fftLevel[i]! === 6
                            ? "absolute left-[233px] top-[227px] h-[12px] bg-[#F870C9]"
                            : "absolute left-[233px] top-[227px] h-[12px] bg-[#FF66BC]"
            }
            style={{
              width: len,
              translateX: len * 0.5 * (Math.cos((fftAngle[i]! * Math.PI) / 180) - 1),
              translateY: len * 0.5 * Math.sin((fftAngle[i]! * Math.PI) / 180),
              rotate: fftAngle[i]!,
            }}
          />
        )}
      </Index>

      <View
        class="absolute left-[164px] top-[164px] w-[137px] h-[137px] rounded-full bg-[#F8C6E7]"
        style={{ scale: m.fftScale }}
      >
        <Show when={m.fftShowLabels}>
          <View class="absolute left-0 top-[44px] w-[137px] h-[34px] flex items-center justify-center">
            <Text class="text-2xl font-bold text-[#AE5D92]">
              {`${m.fftPeakHz}`}
            </Text>
          </View>
          <View class="absolute left-0 top-[82px] w-[137px] h-[24px] flex items-center justify-center">
            <Text class="text-lg text-[#D586BA]">Hz</Text>
          </View>
        </Show>
      </View>
    </View>
  );
}
