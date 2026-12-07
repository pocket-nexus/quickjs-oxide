// Tutorial 01: Counter
// Concepts covered:
// - Immutable `Model` interface & read-only `Focus<T>` view input
// - Named pure transactions (`defineTx` + `bindTx`) and inline `$tx(...)`
// - Compile-time `tw(...)` conditional styling
// - Mounting & running with `mountElmApp`

import {
  $tx,
  Draft,
  Focus,
  Text,
  View,
  bindTx,
  createTreeMockHost,
  defineTx,
  mountElmApp,
  tw,
} from "../../src/index";
import { assertEq, hasText, pressText } from "./_harness";

export interface CounterState {
  count: number;
  step: number;
}

// Named pure transitions: easy to reuse and unit-test without any UI host.
export const adjustCountTx = defineTx((d: Draft<CounterState>, sign: number) => {
  d.count += d.step * sign;
});

export const setStepTx = defineTx((d: Draft<CounterState>, nextStep: number) => {
  d.step = nextStep;
});

export function CounterApp(s: Focus<CounterState>) {
  const isPositive = s.count > 0;
  const isNegative = s.count < 0;

  return (
    <View class="w-[320] h-[220] bg-[#0f172a] p-4 flex-col gap-3">
      <Text class="text-sm text-[#94a3b8]">Perceus-UI Tutorial 01 · Counter</Text>

      <View
        class={tw(
          "h-[64] rounded-[10] flex items-center justify-center",
          isPositive ? "bg-[#064e3b]" : isNegative ? "bg-[#7f1d1d]" : "bg-[#1e293b]"
        )}
      >
        <Text class="text-2xl text-[#f8fafc]">{`Count: ${s.count}`}</Text>
      </View>

      {/* Primary controls: bindTx passes static arguments with 0 runtime closures */}
      <View class="flex-row gap-2">
        <View
          class="w-[88] h-[36] rounded-[8] bg-[#334155] flex items-center justify-center"
          onPress={bindTx(s, adjustCountTx, -1)}
        >
          <Text class="text-sm text-[#f8fafc]">{`-${s.step}`}</Text>
        </View>

        <View
          class="w-[88] h-[36] rounded-[8] bg-[#2563eb] flex items-center justify-center"
          onPress={bindTx(s, adjustCountTx, 1)}
        >
          <Text class="text-sm text-[#ffffff]">{`+${s.step}`}</Text>
        </View>

        {/* Inline $tx for simple one-off state updates */}
        <View
          class="w-[88] h-[36] rounded-[8] bg-[#475569] flex items-center justify-center"
          onPress={$tx(s, (d) => {
            d.count = 0;
          })}
        >
          <Text class="text-sm text-[#f8fafc]">Reset</Text>
        </View>
      </View>

      {/* Step selector */}
      <View class="flex-row gap-2 items-center">
        <Text class="text-xs text-[#94a3b8]">Step:</Text>
        <View
          class={tw(
            "w-[48] h-[28] rounded-[6] flex items-center justify-center",
            s.step === 1 ? "bg-[#0ea5e9]" : "bg-[#1e293b]"
          )}
          onPress={bindTx(s, setStepTx, 1)}
        >
          <Text class="text-xs text-[#ffffff]">1</Text>
        </View>
        <View
          class={tw(
            "w-[48] h-[28] rounded-[6] flex items-center justify-center",
            s.step === 5 ? "bg-[#0ea5e9]" : "bg-[#1e293b]"
          )}
          onPress={bindTx(s, setStepTx, 5)}
        >
          <Text class="text-xs text-[#ffffff]">5</Text>
        </View>
      </View>
    </View>
  );
}

// ---------------------------------------------------------------------------
// Headless CLI demo run (`qjsc --ui ... -o /tmp/t1.oxc && qjs /tmp/t1.oxc`)
// ---------------------------------------------------------------------------

export function runCounterDemo(): string {
  const host = createTreeMockHost(false);
  const app = mountElmApp<CounterState>({
    init: () => ({ count: 0, step: 1 }),
    view: CounterApp,
    host,
  });

  pressText(app, host, "+1");
  pressText(app, host, "+1");
  assertEq(app.peekState().count, 2, "increment by step=1");
  assertEq(hasText(host, "Count: 2"), true, "rendered Count: 2");

  pressText(app, host, "5");
  pressText(app, host, "+5");
  assertEq(app.peekState().count, 7, "increment by step=5");

  pressText(app, host, "-5");
  assertEq(app.peekState().count, 2, "decrement by step=5");

  pressText(app, host, "Reset");
  assertEq(app.peekState().count, 0, "inline $tx reset");
  assertEq(hasText(host, "Count: 0"), true, "rendered Count: 0");

  // Idle frame does 0 commits
  const commitsBefore = host.stats.commits;
  assertEq(app.tick(16), false, "idle frame skipped");
  assertEq(host.stats.commits, commitsBefore, "no host commit on idle frame");

  app.dispose();
  return "01_COUNTER_OK";
}

const out = runCounterDemo();
if (typeof print === "function") print(out);
out;
