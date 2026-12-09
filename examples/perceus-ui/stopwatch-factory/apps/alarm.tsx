/** @jsxImportSource perceus-ui */
/**
 * Alarm Clock (`apps/stopwatch-factory/AlarmClock.tsx`).
 *
 * Scrollable alarm list with per-alarm toggles, long-press to delete (with a
 * confirmation dialog) and an add screen with hour / minute steppers. Ringing
 * itself is detected by the 1 Hz supervisor in `system.ts`.
 */

import { For, Scroll, Show, Text, View, tx, type Draft, type Focus } from "perceus-ui";
import { formatClock, pad2, wrap } from "../format";
import { click, type AlarmState, type Model } from "../model";
import { goHome } from "../system";
import { FactoryDialog, FactoryToggle, OkButton, ScreenTitle, Stepper } from "../widgets";

const MAX_ALARMS = 16;

export const enterAlarm = tx((a: Draft<AlarmState>) => {
  a.screen = "list";
  a.pendingDeleteId = null;
});

export const toggleAlarm = tx((m: Draft<Model>, id: number) => {
  click(m, "A");
  for (let i = 0; i < m.alarm.items.length; i++) {
    const alarm = m.alarm.items[i]!;
    if (alarm.id === id) {
      alarm.enabled = !alarm.enabled;
      break;
    }
  }
});

export const openAddAlarm = tx((m: Draft<Model>) => {
  click(m, "B");
  m.alarm.draft = { hour: m.clock.hour, minute: (m.clock.minute + 5) % 60 };
  m.alarm.screen = "add";
});

export const adjustDraft = tx((a: Draft<AlarmState>, dHour: number, dMinute: number) => {
  a.draft.hour = wrap(a.draft.hour, dHour, 24);
  a.draft.minute = wrap(a.draft.minute, dMinute, 60);
});

export const confirmAddAlarm = tx((m: Draft<Model>) => {
  click(m, "B");
  const a = m.alarm;
  if (a.items.length < MAX_ALARMS) {
    a.items.push({ id: a.nextId, hour: a.draft.hour, minute: a.draft.minute, enabled: true });
    a.nextId += 1;
  }
  a.screen = "list";
});

export const askDeleteAlarm = tx((a: Draft<AlarmState>, id: number) => {
  a.pendingDeleteId = id;
});

export const confirmDeleteAlarm = tx((a: Draft<AlarmState>) => {
  const target = a.pendingDeleteId;
  a.pendingDeleteId = null;
  a.items.removeWhere((it) => it.id === target);
});

export const cancelAlarmDialog = tx((a: Draft<AlarmState>) => {
  a.pendingDeleteId = null;
  a.screen = "list";
});

function AlarmList(props: { m: Focus<Model> }) {
  const { m } = props;
  return (
    <>
      <Scroll
        class="absolute left-0 top-0 w-[466px] h-[466px] flex flex-col items-start"
        direction="vertical"
        viewportHeight={466}
        contentHeight={720}
      >
        <View class="w-[466px] h-[720px] shrink-0 flex flex-col items-center pt-[36px] pb-[60px] gap-3">
          <Text class="text-2xl font-bold text-white">Alarms</Text>

          <For each={m.alarm.items} key={(alarm) => alarm.id}>
            {(alarm) => (
              <View
                class="w-[374px] h-[110px] shrink-0 rounded-[55px] bg-[#4C4C4C]"
                focusable
                onLongPress={() => askDeleteAlarm(m.alarm, alarm.id)}
              >
                <Text class="absolute left-[44px] top-[32px] w-[190px] h-[44px] text-4xl text-white">
                  {formatClock(alarm.hour, alarm.minute)}
                </Text>
                <FactoryToggle
                  left={258}
                  top={33}
                  on={alarm.enabled}
                  onToggle={() => toggleAlarm(m, alarm.id)}
                />
              </View>
            )}
          </For>

          <View
            class="w-[374px] h-[96px] shrink-0 rounded-[48px] bg-[#4C4C4C] flex items-center justify-center"
            focusable
            onPress={() => openAddAlarm(m)}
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

      <Show when={m.alarm.pendingDeleteId !== null}>
        <FactoryDialog
          question="Delete this alarm?"
          confirmLabel="Delete"
          tone="danger"
          onConfirm={() => confirmDeleteAlarm(m.alarm)}
          onCancel={() => cancelAlarmDialog(m.alarm)}
        />
      </Show>
    </>
  );
}

function AddAlarm(props: { m: Focus<Model> }) {
  const { m } = props;
  return (
    <>
      <ScreenTitle top={64} text="Add Alarm" />
      <Stepper
        column="left"
        value={pad2(m.alarm.draft.hour)}
        onIncrement={() => adjustDraft(m.alarm, 1, 0)}
        onDecrement={() => adjustDraft(m.alarm, -1, 0)}
      />
      <Stepper
        column="right"
        value={pad2(m.alarm.draft.minute)}
        onIncrement={() => adjustDraft(m.alarm, 0, 5)}
        onDecrement={() => adjustDraft(m.alarm, 0, -5)}
      />
      <OkButton onPress={() => confirmAddAlarm(m)} />
    </>
  );
}

export function AlarmPage(props: { m: Focus<Model> }) {
  const { m } = props;
  return (
    <View
      class="absolute left-0 top-0 w-[466px] h-[466px] bg-black overflow-hidden"
      debugName="factory-alarm"
      onSwipe={(dir) => {
        if (dir === "up" && m.alarm.screen === "list" && m.alarm.pendingDeleteId === null) {
          goHome(m);
        }
      }}
    >
      {m.alarm.screen === "list" ? <AlarmList m={m} /> : <AddAlarm m={m} />}
    </View>
  );
}
