/** @jsxImportSource perceus-ui */
/**
 * Factory Alarm Clock View (`apps/stopwatch-factory/AlarmClock.tsx` replica).
 */

import { For, Scroll, Show, Text, View, type Focus } from "perceus-ui";
import {
  alarmAdjustAddHour,
  alarmAdjustAddMinute,
  alarmAskDelete,
  alarmCancelDialog,
  alarmConfirmAdd,
  alarmConfirmDelete,
  alarmOpenAdd,
  alarmToggle,
  goHome,
  pad2,
  type StopwatchFactoryModel,
} from "../model";
import { FactoryDialog, FactoryToggle, OkButton } from "../widgets";

export function AlarmClockPage(props: { m: Focus<StopwatchFactoryModel> }) {
  const { m } = props;

  return (
    <View
      class="absolute left-0 top-0 w-[466px] h-[466px] bg-black overflow-hidden"
      debugName="factory-alarm"
      onSwipe={(dir) => {
        if (dir === "up" && m.alarmScreen === 0 && m.alarmDeleteTargetId < 0) {
          goHome(m);
        }
      }}
    >
      {/* Screen 0: Alarm List */}
      <Show when={m.alarmScreen === 0}>
        <Scroll
          class="absolute left-0 top-0 w-[466px] h-[466px] flex flex-col items-start"
          direction="vertical"
          viewportHeight={466}
          contentHeight={720}
        >
          <View class="w-[466px] h-[720px] shrink-0 flex flex-col items-center pt-[36px] pb-[60px] gap-3">
            <Text class="text-2xl font-bold text-white">Alarms</Text>

            <For each={m.alarms} key={(row) => row.id}>
              {(row) => (
                <View
                  class="w-[374px] h-[110px] shrink-0 rounded-[55px] bg-[#4C4C4C]"
                  focusable
                  onLongPress={() => alarmAskDelete(m, row.id)}
                >
                  <Text class="absolute left-[44px] top-[32px] w-[190px] h-[44px] text-4xl text-white">
                    {`${pad2(row.hour)}:${pad2(row.minute)}`}
                  </Text>
                  <FactoryToggle
                    left={258}
                    top={33}
                    on={row.enabled}
                    onToggle={() => alarmToggle(m, row.id)}
                  />
                </View>
              )}
            </For>

            <View
              class="w-[374px] h-[96px] shrink-0 rounded-[48px] bg-[#4C4C4C] flex items-center justify-center"
              focusable
              onPress={() => alarmOpenAdd(m)}
            >
              <Text class="text-2xl font-bold text-white">+ Add Alarm</Text>
            </View>

            <View
              class="w-[180px] h-[48px] shrink-0 rounded-[24px] bg-[#262626] flex items-center justify-center"
              focusable
              onPress={() => goHome(m)}
            >
              <Text class="text-lg text-[#CBD5E1]">Home</Text>
            </View>
          </View>
        </Scroll>

        <Show when={m.alarmDeleteTargetId >= 0}>
          <FactoryDialog
            question="Delete this alarm?"
            confirm="Delete"
            danger={true}
            onConfirm={() => alarmConfirmDelete(m)}
            onCancel={() => alarmCancelDialog(m)}
          />
        </Show>
      </Show>

      {/* Screen 1: Add Alarm */}
      <Show when={m.alarmScreen === 1}>
        <View class="absolute left-0 top-[64px] w-[466px] h-[34px] flex items-center justify-center">
          <Text class="text-2xl font-bold text-white">Add Alarm</Text>
        </View>

        {/* Hour Selector */}
        <View class="absolute left-[66px] top-[128px] w-[150px] h-[180px] rounded-[40px] bg-[#343434] flex flex-col items-center justify-between py-3">
          <View
            class="w-[110px] h-[44px] rounded-[22px] bg-[#515151] flex items-center justify-center"
            focusable
            onPress={() => alarmAdjustAddHour(m, 1)}
          >
            <Text class="text-2xl font-bold text-white">+</Text>
          </View>
          <Text class="text-4xl text-white">{pad2(m.alarmAddHour)}</Text>
          <View
            class="w-[110px] h-[44px] rounded-[22px] bg-[#515151] flex items-center justify-center"
            focusable
            onPress={() => alarmAdjustAddHour(m, -1)}
          >
            <Text class="text-2xl font-bold text-white">-</Text>
          </View>
        </View>

        {/* Minute Selector */}
        <View class="absolute left-[250px] top-[128px] w-[150px] h-[180px] rounded-[40px] bg-[#343434] flex flex-col items-center justify-between py-3">
          <View
            class="w-[110px] h-[44px] rounded-[22px] bg-[#515151] flex items-center justify-center"
            focusable
            onPress={() => alarmAdjustAddMinute(m, 5)}
          >
            <Text class="text-2xl font-bold text-white">+</Text>
          </View>
          <Text class="text-4xl text-white">{pad2(m.alarmAddMinute)}</Text>
          <View
            class="w-[110px] h-[44px] rounded-[22px] bg-[#515151] flex items-center justify-center"
            focusable
            onPress={() => alarmAdjustAddMinute(m, -5)}
          >
            <Text class="text-2xl font-bold text-white">-</Text>
          </View>
        </View>

        <OkButton label="OK" onPress={() => alarmConfirmAdd(m)} />
      </Show>
    </View>
  );
}
