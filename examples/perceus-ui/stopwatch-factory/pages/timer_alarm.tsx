/** @jsxImportSource perceus-ui */
/**
 * M5Stack StopWatch Factory — Page 4: Countdown Timer & Daily Alarms
 *
 * Includes quick countdown presets (`1m`, `3m`, `5m`, `10m`), progress bar,
 * configurable daily alarms with `Toggle` switches, and an add-alarm helper.
 */

import { For, Text, View, type Focus } from "perceus-ui";
import { Badge, Button, Progress, Toggle } from "perceus-ui/kit";
import { Tabs, type TabDefinition } from "perceus-ui/nav";
import {
  addAlarmPreset,
  formatCountdownSec,
  navigateBack,
  pad2,
  removeAlarmById,
  resetCountdown,
  selectCountdownPreset,
  setTimerAlarmTab,
  toggleAlarmItem,
  toggleCountdownRun,
  type StopwatchFactoryModel,
  type TimerAlarmTab,
} from "../model";

const SUB_TABS: readonly TabDefinition<TimerAlarmTab>[] = [
  { id: "countdown", label: "Countdown" },
  { id: "alarms", label: "Alarms" },
];

const PRESET_SECONDS: readonly { readonly label: string; readonly sec: number }[] = [
  { label: "1m", sec: 60 },
  { label: "3m", sec: 180 },
  { label: "5m", sec: 300 },
  { label: "10m", sec: 600 },
];

export function TimerAlarmPage(props: { m: Focus<StopwatchFactoryModel> }) {
  const { m } = props;
  const ta = m.timerAlarm;

  return (
    <View
      class="w-[466px] h-[466px] rounded-full bg-black p-7 flex-col items-center justify-between"
      debugName="page-timer-alarm"
    >
      <View class="flex-row items-center gap-2">
        <Text class="text-sm font-bold text-[#f87171]">TIMER & ALARMS</Text>
        <Badge
          text={`${ta.alarms.length} saved`}
          tone="info"
          debugName="alarms-count-badge"
        />
      </View>

      <Tabs
        tabs={SUB_TABS}
        active={ta.activeSubTab}
        keepAlive
        class="w-80 flex-col items-center gap-3"
        onSelect={(tab) => setTimerAlarmTab(m, tab)}
      >
        {(tab) => {
          if (tab === "countdown") {
            return (
              <View class="flex-col items-center gap-2.5">
                <Text class="text-4xl font-bold text-white" debugName="countdown-readout">
                  {formatCountdownSec(ta.remainingSec)}
                </Text>
                <Progress
                  value={ta.remainingSec}
                  max={Math.max(1, ta.presetSec)}
                  width={220}
                  barClass="h-3 rounded-md bg-[#ef4444]"
                />
                <View class="flex-row gap-1.5">
                  <For each={PRESET_SECONDS} key={(p) => p.label}>
                    {(p) => (
                      <Button
                        label={p.label}
                        variant={ta.presetSec === p.sec ? "primary" : "secondary"}
                        debugName={`preset-${p.label}`}
                        onPress={() => selectCountdownPreset(m, p.sec)}
                      />
                    )}
                  </For>
                </View>
                <View class="flex-row gap-2">
                  <Button
                    label={ta.countdownRunning ? "[A] Pause" : "[A] Start"}
                    variant="primary"
                    debugName="btn-cd-toggle"
                    onPress={() => toggleCountdownRun(m)}
                  />
                  <Button
                    label="[B] Reset"
                    variant="secondary"
                    debugName="btn-cd-reset"
                    onPress={() => resetCountdown(m)}
                  />
                </View>
              </View>
            );
          }

          return (
            <View class="w-80 flex-col gap-2">
              <View class="flex-row justify-between items-center">
                <Text class="text-xs text-[#94a3b8]">Daily Wake Schedule</Text>
                <Button
                  label="+ 08:15"
                  variant="secondary"
                  debugName="btn-add-alarm"
                  onPress={() => addAlarmPreset(m, 8, 15, "Standup")}
                />
              </View>
              <For each={ta.alarms} key={(al) => al.id}>
                {(alarm) => (
                  <View
                    class="px-3 py-1.5 rounded-xl bg-[#0f172a] flex-row items-center justify-between"
                    debugName={`alarm-row-${alarm.id}`}
                  >
                    <View class="flex-col">
                      <Text class="text-base font-bold text-white">
                        {`${pad2(alarm.hour)}:${pad2(alarm.minute)}`}
                      </Text>
                      <Text class="text-xs text-[#94a3b8]">{alarm.label}</Text>
                    </View>
                    <View class="flex-row items-center gap-2">
                      <Toggle
                        checked={alarm.enabled}
                        debugName={`alarm-toggle-${alarm.id}`}
                        onChange={() => toggleAlarmItem(alarm)}
                      />
                      <Button
                        label="Del"
                        variant="ghost"
                        debugName={`alarm-del-${alarm.id}`}
                        onPress={() => removeAlarmById(m, alarm.id)}
                      />
                    </View>
                  </View>
                )}
              </For>
            </View>
          );
        }}
      </Tabs>

      <Button
        label="Home"
        variant="ghost"
        debugName="btn-ta-back"
        onPress={() => navigateBack(m)}
      />
    </View>
  );
}
