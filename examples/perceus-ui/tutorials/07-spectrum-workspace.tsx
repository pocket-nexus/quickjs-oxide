/** @jsxImportSource perceus-ui */
/**
 * Tutorial 07: High-Frequency Numeric Workspace (`buffer` + `<Index>`)
 *
 * Demonstrates `buffer(Float32Array, 32)` updated in place at 60 Hz inside a
 * transaction and rendered with `<Index each={spectrum}>` and dynamic
 * `style={{ height, translateY }}` with zero per-frame object allocation.
 */

import {
  Index,
  Text,
  View,
  buffer,
  defineApp,
  tx,
  type Draft,
  type Focus,
  type Sub,
} from "perceus-ui";
import { Badge, Button, Slider } from "perceus-ui/kit";

export const BIN_COUNT = 32;
export const spectrum = buffer(Float32Array, BIN_COUNT);

export interface SpectrumModel {
  running: boolean;
  frameCount: number;
  phase: number;
  damping: number;
  peakDb: number;
}

export const init = (): SpectrumModel => ({
  running: true,
  frameCount: 0,
  phase: 0,
  damping: 85,
  peakDb: 0,
});

export const stepSpectrum = tx((m: Draft<SpectrumModel>, dtMs: number) => {
  const decay = m.damping / 100;
  const stepRad = (Math.max(8, dtMs) / 1000) * 6.283185;
  m.phase += stepRad;
  m.frameCount += 1;

  let peak = 0;
  for (let i = 0; i < spectrum.length; i++) {
    const wave =
      Math.sin(m.phase + i * 0.32) * 0.5 +
      Math.cos(m.phase * 1.7 - i * 0.19) * 0.35 +
      0.5;
    const target = Math.max(4, Math.min(120, wave * 96));
    const blended = spectrum[i]! * decay + target * (1 - decay);
    spectrum[i] = blended;
    if (blended > peak) peak = blended;
  }
  m.peakDb = Math.round(peak);
});

export const injectImpulse = tx((m: Draft<SpectrumModel>) => {
  for (let i = 0; i < spectrum.length; i++) {
    const centerDist = Math.abs(i - BIN_COUNT / 2);
    const boost = Math.max(12, 120 - centerDist * 6);
    spectrum[i] = boost;
  }
  m.peakDb = 120;
});

export const toggleSpectrumRun = tx((m: Draft<SpectrumModel>) => {
  m.running = !m.running;
});

export const setDamping = tx((m: Draft<SpectrumModel>, pct: number) => {
  m.damping = pct;
});

function subscriptions(m: Focus<SpectrumModel>, sub: Sub) {
  if (m.running) {
    sub.frame((_now, dt) => stepSpectrum(m, dt));
  }
}

function SpectrumWorkspaceView(m: Focus<SpectrumModel>) {
  return (
    <View class="w-full h-full p-4 bg-[#020617] flex-col gap-3">
      <View class="flex-row items-center justify-between">
        <Text class="text-lg font-bold text-white">32-Band Spectrum</Text>
        <Badge
          text={`Peak ${m.peakDb} dB · #${m.frameCount}`}
          tone="info"
          debugName="spectrum-peak"
        />
      </View>

      <View
        class="h-36 p-2 rounded-xl bg-[#0f172a] flex-row items-end justify-between gap-0.5"
        debugName="spectrum-bars"
      >
        <Index each={spectrum}>
          {(val, idx) => {
            const barH = Math.max(2, Math.round(val));
            return (
              <View
                class={idx % 2 === 0 ? "w-2 rounded-sm bg-[#38bdf8]" : "w-2 rounded-sm bg-[#818cf8]"}
                style={{
                  height: barH,
                  translateY: 120 - barH,
                }}
              />
            );
          }}
        </Index>
      </View>

      <Slider
        label="Smoothing (%)"
        value={m.damping}
        min={50}
        max={95}
        step={5}
        showValue
        debugName="slider-damping"
        onChange={(v) => setDamping(m, v)}
      />

      <View class="flex-row gap-2">
        <Button
          label={m.running ? "Pause 60Hz" : "Resume 60Hz"}
          debugName="btn-toggle-run"
          onPress={() => toggleSpectrumRun(m)}
        />
        <Button
          label="Impulse"
          variant="secondary"
          debugName="btn-impulse"
          onPress={() => injectImpulse(m)}
        />
      </View>
    </View>
  );
}

export default defineApp({
  init,
  view: SpectrumWorkspaceView,
  subscriptions,
});
