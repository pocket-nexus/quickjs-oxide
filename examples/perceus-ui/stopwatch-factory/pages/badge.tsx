/** @jsxImportSource perceus-ui */
/**
 * Factory Badge View (`apps/stopwatch-factory/BadgeView.tsx` replica).
 */

import { Image, Show, Text, View, type Focus } from "perceus-ui";
import {
  badgeAskEdit,
  badgeCancelEdit,
  badgeConfirmEdit,
  goHome,
  type StopwatchFactoryModel,
} from "../model";
import { FactoryDialog } from "../widgets";

export function BadgePage(props: { m: Focus<StopwatchFactoryModel> }) {
  const { m } = props;
  const half = Math.floor(m.badgeCanvas / 2);

  return (
    <View
      class="absolute left-0 top-0 w-[466px] h-[466px] bg-black overflow-hidden"
      focusable
      debugName="factory-badge"
      onLongPress={() => {
        if (!m.badgeEditing && !m.badgeDialog) badgeAskEdit(m);
      }}
      onSwipe={(dir) => {
        if (dir === "up" && !m.badgeDialog) goHome(m);
      }}
    >
      <Show when={!m.badgeEditing}>
        <Show when={m.badgeHasImage}>
          <View
            class="absolute left-[233px] top-[233px] w-[512px] h-[512px]"
            style={{
              translateX: -half,
              translateY: -half,
              width: m.badgeCanvas,
              height: m.badgeCanvas,
            }}
          >
            <Image class="w-full h-full" src="images/badge_slot.png" />
          </View>
        </Show>

        <Show when={!m.badgeHasImage}>
          <View class="absolute left-[73px] top-[168px] w-[320px] h-[120px] flex flex-col items-center justify-center gap-4">
            <Text class="text-2xl text-center text-[#D9D9D9]">
              Tap and hold to change image
            </Text>
            <View
              class="px-5 py-2 rounded-[20px] bg-[#262626] flex items-center justify-center"
              focusable
              onPress={() => goHome(m)}
            >
              <Text class="text-base text-[#CBD5E1]">Home</Text>
            </View>
          </View>
        </Show>

        <Show when={m.badgeDialog}>
          <FactoryDialog
            question="Enter badge edit?"
            confirm="Edit"
            danger={false}
            onConfirm={() => badgeConfirmEdit(m)}
            onCancel={() => badgeCancelEdit(m)}
          />
        </Show>
      </Show>

      <Show when={m.badgeEditing}>
        <View class="absolute left-0 top-0 w-[466px] h-[466px] bg-[#2B2B2B] flex flex-col items-center justify-center gap-6 px-10">
          <Text class="w-[340px] text-xl text-center text-white">
            {m.badgeMessage}
          </Text>
          <View
            class="w-[180px] h-[56px] rounded-[28px] bg-[#EA5858] flex items-center justify-center"
            focusable
            onPress={() => badgeCancelEdit(m)}
          >
            <Text class="text-xl text-white">Exit Edit</Text>
          </View>
        </View>
      </Show>
    </View>
  );
}
