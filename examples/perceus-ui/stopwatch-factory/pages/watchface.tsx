/** @jsxImportSource perceus-ui */
/**
 * M5Stack StopWatch Factory — Page 2: Classic, Digital & Minimal Watch Face
 *
 * Synced to RX8130CE RTC & 1 Hz virtual clock tick, with theme palettes and
 * dynamic rotated analog hands (`style={{ rotate: ... }}`).
 */

import { Show, Text, View, count, cx, type Focus } from "perceus-ui";
import { Badge, Button } from "perceus-ui/kit";
import {
  WEEKDAY_NAMES,
  cycleWatchFaceMode,
  cycleWatchFacePalette,
  navigateBack,
  pad2,
  type StopwatchFactoryModel,
} from "../model";
import { getPaletteSpec } from "../theme";

export function WatchFacePage(props: { m: Focus<StopwatchFactoryModel> }) {
  const { m } = props;
  const palette = getPaletteSpec(m.settings.palette);
  const weekday = WEEKDAY_NAMES[m.clock.weekday % 7] ?? "MON";
  const dateStr = `${weekday} · ${pad2(m.clock.month)}/${pad2(m.clock.day)}`;
  const timeStr = `${pad2(m.clock.hour)}:${pad2(m.clock.minute)}:${pad2(m.clock.second)}`;
  const hmStr = `${pad2(m.clock.hour)}:${pad2(m.clock.minute)}`;
  const activeAlarms = count(m.timerAlarm.alarms, (a) => a.enabled);

  const hourAngle = ((m.clock.hour % 12) + m.clock.minute / 60) * 30;
  const minAngle = (m.clock.minute + m.clock.second / 60) * 6;
  const secAngle = m.clock.second * 6;

  return (
    <View
      class="w-[466px] h-[466px] rounded-full bg-[#050814] p-7 flex-col items-center justify-between"
      debugName="page-watchface"
      onSwipe={(dir) => {
        if (dir === "left") cycleWatchFaceMode(m, 1);
        else if (dir === "right") cycleWatchFaceMode(m, -1);
        else if (dir === "up") cycleWatchFacePalette(m);
      }}
    >
      {/* Top Dial Header */}
      <View class="flex-row items-center gap-2">
        <Badge text={m.watchFaceMode.toUpperCase()} tone="info" debugName="watchface-mode-badge" />
        <Badge text={palette.label} tone="default" debugName="watchface-palette-badge" />
        <Show when={activeAlarms > 0}>
          <Badge text={`⏰ ${activeAlarms}`} tone="warn" />
        </Show>
      </View>

      {/* Center Dial Variant */}
      {m.watchFaceMode === "classic" ? (
        <View
          class="w-64 h-64 rounded-full bg-[#0f172a] items-center justify-center flex-col gap-2"
          debugName="watchface-classic-dial"
        >
          {/* Analog Hand Indicators with dynamic rotation */}
          <View class="flex-row items-center gap-2">
            <View
              class="w-1.5 h-12 rounded bg-white"
              style={{ rotate: Math.round(hourAngle) }}
              debugName="hand-hour"
            />
            <View
              class={cx("w-1 h-16 rounded", palette.accentBgClass)}
              style={{ rotate: Math.round(minAngle) }}
              debugName="hand-minute"
            />
            <View
              class="w-0.5 h-16 rounded bg-[#ef4444]"
              style={{ rotate: Math.round(secAngle) }}
              debugName="hand-second"
            />
          </View>
          <Text class={cx("text-2xl font-bold", palette.accentTextClass)} debugName="watchface-time">
            {timeStr}
          </Text>
          <View class={cx("px-3 py-0.5 rounded-lg", palette.pillBgClass)}>
            <Text class="text-xs text-white">{dateStr}</Text>
          </View>
        </View>
      ) : m.watchFaceMode === "digital" ? (
        <View class="flex-col items-center gap-2" debugName="watchface-digital-dial">
          <Text class={cx("text-5xl font-bold", palette.accentTextClass)} debugName="watchface-time">
            {hmStr}
          </Text>
          <Text class="text-xl font-bold text-[#94a3b8]">{`:${pad2(m.clock.second)}`}</Text>
          <View class={cx("px-4 py-1 rounded-xl", palette.pillBgClass)}>
            <Text class="text-sm font-bold text-white">{dateStr}</Text>
          </View>
        </View>
      ) : (
        <View class="flex-col items-center gap-3" debugName="watchface-minimal-dial">
          <Text class={cx("text-4xl font-bold", palette.accentTextClass)} debugName="watchface-time">
            {hmStr}
          </Text>
          <Text class="text-xs text-[#64748b]">{`${dateStr} · ${m.power.batteryPct}%`}</Text>
        </View>
      )}

      {/* Bottom Controls (`[A]` Face Mode, `[B]` Theme Palette, Home) */}
      <View class="flex-row items-center gap-2">
        <Button
          label="[A] Mode"
          variant="secondary"
          debugName="btn-face-mode"
          onPress={() => cycleWatchFaceMode(m, 1)}
        />
        <Button
          label="[B] Theme"
          variant="secondary"
          debugName="btn-face-palette"
          onPress={() => cycleWatchFacePalette(m)}
        />
        <Button
          label="Home"
          variant="ghost"
          debugName="btn-face-back"
          onPress={() => navigateBack(m)}
        />
      </View>
    </View>
  );
}
