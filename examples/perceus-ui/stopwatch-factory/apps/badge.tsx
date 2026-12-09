/** @jsxImportSource perceus-ui */
/**
 * Badge (`apps/stopwatch-factory/BadgeView.tsx`).
 *
 * Shows the uploaded `badge_slot.png`. Long-press asks to enter edit mode, in
 * which the board opens a Wi-Fi AP and serves an upload page until the user
 * exits.
 */

import { Image, Show, Text, View, tx, type Draft, type Focus } from "perceus-ui";
import { click, readBadgeImage, type BadgeState, type Model } from "../model";
import { hwApSsid, pollDynamicTextures, sendBoardRequest } from "../pak_bridge.plain";
import { goHome } from "../system";
import { FactoryDialog } from "../widgets";

export const enterBadge = tx((b: Draft<BadgeState>) => {
  pollDynamicTextures();
  b.image = readBadgeImage();
  b.mode = "view";
});

export const askEditBadge = tx((m: Draft<Model>) => {
  if (m.badge.mode !== "view") return;
  click(m, "A");
  m.badge.mode = "confirm";
});

export const startEditBadge = tx((m: Draft<Model>) => {
  click(m, "B");
  sendBoardRequest("badge_edit_start");
  m.badge.mode = "editing";
  m.badge.message = `Connect Wi-Fi AP:\n${hwApSsid()}\nhttp://192.168.4.1`;
});

/** Cancels the dialog, or leaves edit mode and picks up the new image. */
export const stopEditBadge = tx((b: Draft<BadgeState>) => {
  if (b.mode === "editing") {
    sendBoardRequest("badge_edit_stop");
    pollDynamicTextures();
    b.image = readBadgeImage();
  }
  b.mode = "view";
});

function BadgeImage(props: { canvas: number }) {
  const half = Math.floor(props.canvas / 2);
  return (
    <View
      class="absolute left-[233px] top-[233px] w-[512px] h-[512px]"
      style={{ translateX: -half, translateY: -half, width: props.canvas, height: props.canvas }}
    >
      <Image class="w-full h-full" src="images/badge_slot.png" />
    </View>
  );
}

function EmptyBadge(props: { onHome: () => void }) {
  return (
    <View class="absolute left-[73px] top-[168px] w-[320px] h-[120px] flex flex-col items-center justify-center gap-4">
      <Text class="text-2xl text-center text-[#D9D9D9]">Tap and hold to change image</Text>
      <View
        class="px-5 py-2 rounded-[20px] bg-[#262626] flex items-center justify-center"
        focusable
        onPress={props.onHome}
      >
        <Text class="text-base text-[#CBD5E1]">Home</Text>
      </View>
    </View>
  );
}

function EditingScreen(props: { message: string; onExit: () => void }) {
  return (
    <View class="absolute left-0 top-0 w-[466px] h-[466px] bg-[#2B2B2B] flex flex-col items-center justify-center gap-6 px-10">
      <Text class="w-[340px] text-xl text-center text-white">{props.message}</Text>
      <View
        class="w-[180px] h-[56px] rounded-[28px] bg-[#EA5858] flex items-center justify-center"
        focusable
        onPress={props.onExit}
      >
        <Text class="text-xl text-white">Exit Edit</Text>
      </View>
    </View>
  );
}

export function BadgePage(props: { m: Focus<Model> }) {
  const { m } = props;
  return (
    <View
      class="absolute left-0 top-0 w-[466px] h-[466px] bg-black overflow-hidden"
      focusable
      debugName="factory-badge"
      onLongPress={() => askEditBadge(m)}
      onSwipe={(dir) => {
        if (dir === "up" && m.badge.mode !== "confirm") goHome(m);
      }}
    >
      {m.badge.mode === "editing" ? (
        <EditingScreen message={m.badge.message} onExit={() => stopEditBadge(m.badge)} />
      ) : (
        <>
          {m.badge.image.present ? (
            <BadgeImage canvas={m.badge.image.canvas} />
          ) : (
            <EmptyBadge onHome={() => goHome(m)} />
          )}
          <Show when={m.badge.mode === "confirm"}>
            <FactoryDialog
              question="Enter badge edit?"
              confirmLabel="Edit"
              tone="confirm"
              onConfirm={() => startEditBadge(m)}
              onCancel={() => stopEditBadge(m.badge)}
            />
          </Show>
        </>
      )}
    </View>
  );
}
