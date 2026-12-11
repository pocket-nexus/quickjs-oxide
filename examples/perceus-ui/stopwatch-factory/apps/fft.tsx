/** @jsxImportSource perceus-ui */
/**
 * FFT spectrum (`apps/stopwatch-factory/FftView.tsx`).
 *
 * 20 ES8311 microphone bands drawn as 40 mirrored radial bars (`#C19BFF` to
 * `#FF66BC`) around a `#F8C6E7` disc that pulses with the average energy and
 * shows the peak frequency. Bars live in the `fft*` workspaces.
 */

import { Index, Show, Text, View, tx, type Draft, type Focus, type Sub } from "perceus-ui";
import { clamp } from "../format";
import { click, type FftState, type Model } from "../model";
import { hwPeakHz, hwSpecBand, pollBoardBridge, sendBoardRequest } from "../pak_bridge";
import { goHome } from "../system";
import { FFT_BARS, fftAngle, fftLen, fftLevel } from "../workspaces";

const BANDS = FFT_BARS / 2;
const DEG = Math.PI / 180;

/** Entering the app turns the microphone on; `goHome` turns it off. */
export const enterFft = tx((_fft: Draft<FftState>) => {
  sendBoardRequest("mic 1");
});

export const toggleFftLabels = tx((m: Draft<Model>) => {
  click(m, "A");
  m.fft.showLabels = !m.fft.showLabels;
});

export const sampleSpectrum = tx((m: Draft<Model>) => {
  pollBoardBridge();
  const fft = m.fft;
  fft.peakHz = Math.round(hwPeakHz());
  let energy = 0;
  for (let i = 0; i < BANDS; i++) {
    const raw = clamp(hwSpecBand(i), 0, 1);
    energy += raw;
    const length = Math.round(74 + raw * 148);
    const level = Math.min(7, Math.floor(raw * 8));
    // Band i is drawn twice, mirrored around the vertical axis.
    fftLen[i] = length;
    fftLevel[i] = level;
    fftLen[FFT_BARS - 1 - i] = length;
    fftLevel[FFT_BARS - 1 - i] = level;
  }
  fft.scale = 0.96 + Math.min(0.28, (energy / BANDS) * 0.45);
});

export function subscribeFft(m: Focus<Model>, sub: Sub) {
  sub.button("A", () => goHome(m));
  sub.button("B", () => goHome(m));
  sub.frame(() => sampleSpectrum(m));
}

export function FftPage(props: { m: Focus<Model> }) {
  const { m } = props;
  return (
    <View
      class="absolute left-0 top-0 w-[466px] h-[466px] bg-[#1F1528] overflow-hidden"
      focusable
      debugName="factory-fft"
      onPress={() => toggleFftLabels(m)}
      onLongPress={() => goHome(m)}
      onSwipe={(dir) => {
        if (dir === "up") goHome(m);
      }}
    >
      <Index each={fftLen}>
        {(len, i) => {
          const angle = fftAngle[i]!;
          const level = fftLevel[i]!;
          return (
            <View
              class={
                level === 0
                  ? "absolute left-[233px] top-[227px] h-[12px] bg-[#C19BFF]"
                  : level === 1
                    ? "absolute left-[233px] top-[227px] h-[12px] bg-[#CB93F6]"
                    : level === 2
                      ? "absolute left-[233px] top-[227px] h-[12px] bg-[#D58AEC]"
                      : level === 3
                        ? "absolute left-[233px] top-[227px] h-[12px] bg-[#DF82E3]"
                        : level === 4
                          ? "absolute left-[233px] top-[227px] h-[12px] bg-[#E97AE0]"
                          : level === 5
                            ? "absolute left-[233px] top-[227px] h-[12px] bg-[#F075D6]"
                            : level === 6
                              ? "absolute left-[233px] top-[227px] h-[12px] bg-[#F870C9]"
                              : "absolute left-[233px] top-[227px] h-[12px] bg-[#FF66BC]"
              }
              style={{
                width: len,
                translateX: len * 0.5 * (Math.cos(angle * DEG) - 1),
                translateY: len * 0.5 * Math.sin(angle * DEG),
                rotate: angle,
              }}
            />
          );
        }}
      </Index>

      <View
        class="absolute left-[164px] top-[164px] w-[137px] h-[137px] rounded-full bg-[#F8C6E7]"
        style={{ scale: m.fft.scale }}
      >
        <Show when={m.fft.showLabels}>
          <View class="absolute left-0 top-[44px] w-[137px] h-[34px] flex items-center justify-center">
            <Text class="text-2xl font-bold text-[#AE5D92]">{`${m.fft.peakHz}`}</Text>
          </View>
          <View class="absolute left-0 top-[82px] w-[137px] h-[24px] flex items-center justify-center">
            <Text class="text-lg text-[#D586BA]">Hz</Text>
          </View>
        </Show>
      </View>
    </View>
  );
}
