/** @jsxImportSource perceus-ui */
/**
 * Cross-Framework Benchmark Workload: Telemetry Stats & Event Log
 *
 * Combines live numeric telemetry gauges, a 16-bin history bar chart via
 * `buffer(Float32Array, 16)` + `<Index>`, `min` / `max` / `count` aggregates,
 * and a bounded scrolling event log (`<For>` with severity filter).
 */

import {
  For,
  Index,
  Text,
  View,
  buffer,
  count,
  defineApp,
  max,
  min,
  tx,
  type Draft,
  type Focus,
  type Sub,
} from "perceus-ui";
import { Badge, Button, Card } from "perceus-ui/kit";

export const HISTORY_BINS = 16;
export const frameTimeHistory = buffer(Float32Array, HISTORY_BINS);

export type Severity = "info" | "warn";
export type LogLevel = "all" | Severity;

export interface TelemetryEvent {
  id: number;
  level: Severity;
  message: string;
  frameMs: number;
}

export interface StatsModel {
  streaming: boolean;
  filterLevel: LogLevel;
  nextEventId: number;
  latestFrameMs: number;
  gcCollections: number;
  events: TelemetryEvent[];
}

export const init = (): StatsModel => ({
  streaming: true,
  filterLevel: "all",
  nextEventId: 3,
  latestFrameMs: 4.2,
  gcCollections: 0,
  events: [
    { id: 1, level: "info", message: "Booted OXBC v4 image", frameMs: 3.8 },
    { id: 2, level: "info", message: "Mounted retained scene", frameMs: 4.2 },
  ],
});

export const recordTelemetrySample = tx((m: Draft<StatsModel>, frameMs: number) => {
  const rounded = Math.round(frameMs * 10) / 10;
  m.latestFrameMs = rounded;

  // Shift fixed-length numeric workspace left and push new bar
  for (let i = 0; i < frameTimeHistory.length - 1; i++) {
    frameTimeHistory[i] = frameTimeHistory[i + 1]!;
  }
  frameTimeHistory[frameTimeHistory.length - 1] = rounded;

  const isSpike = rounded > 14.0;
  m.events.unshift({
    id: m.nextEventId,
    level: isSpike ? "warn" : "info",
    message: isSpike ? `Frame budget warning (${rounded} ms)` : `Steady tick (${rounded} ms)`,
    frameMs: rounded,
  });
  m.nextEventId += 1;

  // Bound event log to 16 entries in place
  if (m.events.length > 16) {
    m.events.truncate(16);
  }
});

export const setLogFilter = tx((m: Draft<StatsModel>, level: LogLevel) => {
  m.filterLevel = level;
});

export const toggleStreaming = tx((m: Draft<StatsModel>) => {
  m.streaming = !m.streaming;
});

export const clearEvents = tx((m: Draft<StatsModel>) => {
  m.events.clear();
});

function subscriptions(m: Focus<StatsModel>, sub: Sub) {
  if (m.streaming) {
    sub.every(100, (now) => {
      const syntheticMs = 3.6 + ((Math.floor(now / 100) * 19) % 140) / 10;
      recordTelemetrySample(m, syntheticMs);
    });
  }
}

function EventRow(props: { event: Focus<TelemetryEvent> }) {
  const { event } = props;
  return (
    <View class="px-2.5 py-1 rounded bg-[#0f172a] flex-row justify-between">
      <Text
        class={
          event.level === "warn"
            ? "text-xs font-bold text-[#fbbf24]"
            : "text-xs text-[#cbd5e1]"
        }
      >
        {event.message}
      </Text>
      <Text class="text-xs text-[#64748b]">{`#${event.id}`}</Text>
    </View>
  );
}

function StatsBenchView(m: Focus<StatsModel>) {
  const warnCount = count(m.events, (e) => e.level === "warn");
  const minMs = m.events.length > 0 ? min(m.events, (e) => e.frameMs) : 0;
  const maxMs = m.events.length > 0 ? max(m.events, (e) => e.frameMs) : 0;

  return (
    <View class="w-full h-full p-4 bg-[#020617] flex-col gap-3">
      <View class="flex-row items-center justify-between">
        <Text class="text-lg font-bold text-white">Runtime Telemetry</Text>
        <Badge
          text={`GC: ${m.gcCollections} · Warns: ${warnCount}`}
          tone={warnCount > 0 ? "warn" : "success"}
          debugName="stats-badge"
        />
      </View>

      <View class="flex-row gap-2">
        <Card title="Latest Tick" class="grow">
          <Text class="text-xl font-bold text-white" debugName="stats-latest">
            {`${m.latestFrameMs} ms`}
          </Text>
        </Card>
        <Card title="Min / Max" class="grow">
          <Text class="text-sm font-bold text-[#38bdf8]" debugName="stats-range">
            {`${minMs} / ${maxMs} ms`}
          </Text>
        </Card>
      </View>

      <View
        class="h-24 p-2 rounded-xl bg-[#0f172a] flex-row items-end justify-between gap-1"
        debugName="stats-chart"
      >
        <Index each={frameTimeHistory}>
          {(msVal) => {
            const h = Math.max(3, Math.min(72, Math.round(msVal * 4)));
            return (
              <View
                class={msVal > 14 ? "w-3 rounded-sm bg-[#f59e0b]" : "w-3 rounded-sm bg-[#22c55e]"}
                style={{ height: h }}
              />
            );
          }}
        </Index>
      </View>

      <View class="flex-row items-center justify-between">
        <View class="flex-row gap-1.5">
          <Button
            label="All"
            variant={m.filterLevel === "all" ? "primary" : "secondary"}
            debugName="filter-log-all"
            onPress={() => setLogFilter(m, "all")}
          />
          <Button
            label="Warnings"
            variant={m.filterLevel === "warn" ? "primary" : "secondary"}
            debugName="filter-log-warn"
            onPress={() => setLogFilter(m, "warn")}
          />
        </View>
        <View class="flex-row gap-1.5">
          <Button
            label={m.streaming ? "Pause" : "Stream"}
            variant="secondary"
            debugName="btn-toggle-stream"
            onPress={() => toggleStreaming(m)}
          />
          <Button
            label="Clear"
            variant="ghost"
            debugName="btn-clear-events"
            onPress={() => clearEvents(m)}
          />
        </View>
      </View>

      <View class="flex-col gap-1">
        <For
          each={m.events}
          key={(ev) => ev.id}
          where={(ev) => m.filterLevel === "all" || ev.level === m.filterLevel}
        >
          {(ev) => <EventRow event={ev} />}
        </For>
      </View>
    </View>
  );
}

export default defineApp({
  init,
  view: StatsBenchView,
  subscriptions,
});
