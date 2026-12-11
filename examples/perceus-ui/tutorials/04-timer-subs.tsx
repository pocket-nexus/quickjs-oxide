/** @jsxImportSource perceus-ui */
/**
 * Tutorial 04: Precision Timer & Declarative Subscriptions
 *
 * Demonstrates split subscription helpers (`bindTimerKeys` / `bindTimerClocks`),
 * `sub.every`, `sub.after` with `restartOn` (auto-dismissing banner), and
 * hardware button bindings `sub.button("A", ...)` / `sub.button("B", ...)`.
 */

import {
  For,
  Show,
  Text,
  View,
  defineApp,
  tx,
  type Draft,
  type Focus,
  type Sub,
} from "perceus-ui";
import { Button } from "perceus-ui/kit";

export interface LapEntry {
  index: number;
  elapsedMs: number;
}

export interface TimerModel {
  running: boolean;
  elapsedMs: number;
  lastTickMs: number | null;
  laps: LapEntry[];
  bannerText: string | null;
  bannerSeq: number;
}

export const init = (): TimerModel => ({
  running: false,
  elapsedMs: 0,
  lastTickMs: null,
  laps: [],
  bannerText: null,
  bannerSeq: 0,
});

export const toggleRunning = tx((m: Draft<TimerModel>) => {
  m.running = !m.running;
  m.lastTickMs = null;
  m.bannerText = m.running ? "Timer started" : "Timer paused";
  m.bannerSeq += 1;
});

export const onTimerTick = tx((m: Draft<TimerModel>, nowMs: number) => {
  if (!m.running) return;
  if (m.lastTickMs === null) {
    m.lastTickMs = nowMs;
    m.elapsedMs += 50;
  } else {
    const delta = Math.max(0, nowMs - m.lastTickMs);
    m.elapsedMs += delta > 0 ? delta : 50;
    m.lastTickMs = nowMs;
  }
});

export const recordLapOrReset = tx((m: Draft<TimerModel>) => {
  if (m.running) {
    const idx = m.laps.length + 1;
    m.laps.push({ index: idx, elapsedMs: Math.round(m.elapsedMs) });
    m.bannerText = `Lap ${idx} recorded`;
    m.bannerSeq += 1;
  } else {
    m.elapsedMs = 0;
    m.lastTickMs = null;
    m.laps.clear();
    m.bannerText = "Timer reset";
    m.bannerSeq += 1;
  }
});

export const dismissBanner = tx((m: Draft<TimerModel>) => {
  m.bannerText = null;
});

function formatDurationMs(totalMs: number): string {
  const rounded = Math.max(0, Math.floor(totalMs));
  const mins = Math.floor(rounded / 60000);
  const secs = Math.floor((rounded % 60000) / 1000);
  const centis = Math.floor((rounded % 1000) / 10);
  const mm = String(mins).padStart(2, "0");
  const ss = String(secs).padStart(2, "0");
  const cc = String(centis).padStart(2, "0");
  return `${mm}:${ss}.${cc}`;
}

function bindTimerKeys(m: Focus<TimerModel>, sub: Sub) {
  sub.button("A", () => toggleRunning(m));
  sub.button("B", () => recordLapOrReset(m));
}

function bindTimerClocks(m: Focus<TimerModel>, sub: Sub) {
  if (m.running) {
    sub.every(50, (now) => onTimerTick(m, now));
  }
  if (m.bannerText !== null) {
    sub.after(2000, () => dismissBanner(m), { restartOn: m.bannerSeq });
  }
}

function subscriptions(m: Focus<TimerModel>, sub: Sub) {
  bindTimerKeys(m, sub);
  bindTimerClocks(m, sub);
}

function LapRow(props: { lap: Focus<LapEntry> }) {
  const { lap } = props;
  return (
    <View class="px-3 py-1 rounded bg-[#0f172a] flex-row justify-between">
      <Text class="text-xs text-[#94a3b8]">{`Lap #${lap.index}`}</Text>
      <Text class="text-xs font-bold text-white">{formatDurationMs(lap.elapsedMs)}</Text>
    </View>
  );
}

function TimerView(m: Focus<TimerModel>) {
  return (
    <View class="w-full h-full p-5 bg-[#020617] flex-col items-center gap-3">
      <Text class="text-sm text-[#94a3b8]">Precision Stopwatch</Text>
      <Text class="text-4xl font-bold text-white" debugName="timer-readout">
        {formatDurationMs(m.elapsedMs)}
      </Text>

      <Show when={m.bannerText}>
        {(msg) => (
          <View class="px-3 py-1 rounded-lg bg-[#1e40af]" debugName="timer-banner">
            <Text class="text-xs text-white">{msg}</Text>
          </View>
        )}
      </Show>

      <View class="flex-row gap-3">
        <Button
          label={m.running ? "[A] Pause" : "[A] Start"}
          variant="primary"
          debugName="btn-start-pause"
          onPress={() => toggleRunning(m)}
        />
        <Button
          label={m.running ? "[B] Lap" : "[B] Reset"}
          variant="secondary"
          debugName="btn-lap-reset"
          onPress={() => recordLapOrReset(m)}
        />
      </View>

      <View class="w-full flex-col gap-1">
        <For each={m.laps} key={(lap) => lap.index}>
          {(lap) => <LapRow lap={lap} />}
        </For>
      </View>
    </View>
  );
}

export default defineApp({
  init,
  view: TimerView,
  subscriptions,
});
