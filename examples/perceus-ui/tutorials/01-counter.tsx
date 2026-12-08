/** @jsxImportSource perceus-ui */
/**
 * Tutorial 01: Counter
 *
 * Minimal linear model, named transactions (`tx`), conditional styles (`cx`),
 * and dynamic numeric properties (`style={{ scale: ... }}`).
 */

import {
  Text,
  View,
  cx,
  defineApp,
  tx,
  type Draft,
  type Focus,
} from "perceus-ui";

export interface CounterModel {
  count: number;
  stepSize: number;
}

export const init = (): CounterModel => ({
  count: 0,
  stepSize: 1,
});

export const increment = tx((m: Draft<CounterModel>) => {
  m.count += m.stepSize;
});

export const decrement = tx((m: Draft<CounterModel>) => {
  m.count -= m.stepSize;
});

export const setStepSize = tx((m: Draft<CounterModel>, nextStep: number) => {
  m.stepSize = nextStep;
});

export const reset = tx((m: Draft<CounterModel>) => {
  m.count = 0;
  m.stepSize = 1;
});

function CounterView(m: Focus<CounterModel>) {
  const toneClass =
    m.count > 0
      ? "text-4xl font-bold text-[#22c55e]"
      : m.count < 0
        ? "text-4xl font-bold text-[#ef4444]"
        : "text-4xl font-bold text-white";

  return (
    <View class="w-full h-full p-6 bg-[#020617] flex-col items-center justify-center gap-4">
      <Text class="text-sm text-[#94a3b8]">Perceus-UI Counter</Text>
      <Text class={toneClass} debugName="counter-value">{`Count: ${m.count}`}</Text>
      <Text class="text-xs text-[#64748b]">{`Step: ±${m.stepSize}`}</Text>

      <View class="flex-row gap-3">
        <View
          class="px-4 py-2 rounded-xl bg-[#1e293b] active:bg-[#334155]"
          focusable
          debugName="btn-dec"
          onPress={() => decrement(m)}
        >
          <Text class="text-base font-bold text-white">-</Text>
        </View>
        <View
          class="px-4 py-2 rounded-xl bg-[#2563eb] active:bg-[#1d4ed8]"
          focusable
          debugName="btn-inc"
          onPress={() => increment(m)}
        >
          <Text class="text-base font-bold text-white">+</Text>
        </View>
        <View
          class="px-4 py-2 rounded-xl bg-[#334155] active:bg-[#475569]"
          focusable
          debugName="btn-reset"
          onPress={() => reset(m)}
        >
          <Text class="text-base text-white">Reset</Text>
        </View>
      </View>

      <View class="flex-row gap-2">
        <View
          class={cx(
            "px-3 py-1 rounded-lg",
            m.stepSize === 1 ? "bg-[#2563eb]" : "bg-[#1e293b]",
          )}
          focusable
          debugName="step-1"
          onPress={() => setStepSize(m, 1)}
        >
          <Text class="text-xs text-white">x1</Text>
        </View>
        <View
          class={cx(
            "px-3 py-1 rounded-lg",
            m.stepSize === 5 ? "bg-[#2563eb]" : "bg-[#1e293b]",
          )}
          focusable
          debugName="step-5"
          onPress={() => setStepSize(m, 5)}
        >
          <Text class="text-xs text-white">x5</Text>
        </View>
        <View
          class={cx(
            "px-3 py-1 rounded-lg",
            m.stepSize === 10 ? "bg-[#2563eb]" : "bg-[#1e293b]",
          )}
          focusable
          debugName="step-10"
          onPress={() => setStepSize(m, 10)}
        >
          <Text class="text-xs text-white">x10</Text>
        </View>
      </View>
    </View>
  );
}

export default defineApp({
  init,
  view: CounterView,
});
