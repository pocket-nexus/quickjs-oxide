/** @jsxImportSource perceus-ui */
/**
 * Tutorial 01: Counter
 *
 * Minimal linear model, named transactions (`tx`), reusable pure components,
 * conditional classes (`cx`), and typed literal unions (`StepSize`).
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

export type StepSize = 1 | 5 | 10;

export interface CounterModel {
  count: number;
  stepSize: StepSize;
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

export const setStepSize = tx((m: Draft<CounterModel>, nextStep: StepSize) => {
  m.stepSize = nextStep;
});

export const reset = tx((m: Draft<CounterModel>) => {
  m.count = 0;
  m.stepSize = 1;
});

type ActionTone = "primary" | "secondary" | "muted";

function ActionButton(props: {
  label: string;
  tone: ActionTone;
  debugName: string;
  onPress: () => void;
}) {
  return (
    <View
      class={cx(
        "px-4 py-2 rounded-xl",
        props.tone === "primary"
          ? "bg-[#2563eb] active:bg-[#1d4ed8]"
          : props.tone === "muted"
            ? "bg-[#334155] active:bg-[#475569]"
            : "bg-[#1e293b] active:bg-[#334155]",
      )}
      focusable
      debugName={props.debugName}
      onPress={props.onPress}
    >
      <Text class={props.tone === "muted" ? "text-base text-white" : "text-base font-bold text-white"}>
        {props.label}
      </Text>
    </View>
  );
}

function StepButton(props: {
  step: StepSize;
  active: boolean;
  onSelect: () => void;
}) {
  return (
    <View
      class={cx(
        "px-3 py-1 rounded-lg",
        props.active ? "bg-[#2563eb]" : "bg-[#1e293b]",
      )}
      focusable
      debugName={`step-${props.step}`}
      onPress={props.onSelect}
    >
      <Text class="text-xs text-white">{`x${props.step}`}</Text>
    </View>
  );
}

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
      <Text class={toneClass} debugName="counter-value">
        {`Count: ${m.count}`}
      </Text>
      <Text class="text-xs text-[#64748b]">{`Step: ±${m.stepSize}`}</Text>

      <View class="flex-row gap-3">
        <ActionButton label="-" tone="secondary" debugName="btn-dec" onPress={() => decrement(m)} />
        <ActionButton label="+" tone="primary" debugName="btn-inc" onPress={() => increment(m)} />
        <ActionButton label="Reset" tone="muted" debugName="btn-reset" onPress={() => reset(m)} />
      </View>

      <View class="flex-row gap-2">
        <StepButton step={1} active={m.stepSize === 1} onSelect={() => setStepSize(m, 1)} />
        <StepButton step={5} active={m.stepSize === 5} onSelect={() => setStepSize(m, 5)} />
        <StepButton step={10} active={m.stepSize === 10} onSelect={() => setStepSize(m, 10)} />
      </View>
    </View>
  );
}

export default defineApp({
  init,
  view: CounterView,
});
