/** @jsxImportSource perceus-ui */
/**
 * Launcher (`apps/stopwatch-factory/LauncherView.tsx`).
 *
 * Carousel of the nine factory apps with their 256x256 icons, indicator arrows,
 * page dots and the pull-down status bar. Swipe or tap the arrows to browse,
 * tap the icon (or KEYB) to open, swipe down / tap the clock for the status bar.
 */

import { Image, Index, Show, Text, View, tx, type Draft, type Focus, type Sub } from "perceus-ui";
import { enterAlarm } from "./alarm";
import { enterBadge } from "./badge";
import { enterFft } from "./fft";
import { enterSetup } from "./setup";
import { enterWheel } from "./wheel";
import { formatClock, wrap } from "../format";
import { FACTORY_APPS, click, type Model } from "../model";
import { hideStatusBar, showStatusBar } from "../system";
import { PageDot, StatusBar, TopClock } from "../widgets";

export const stepLauncher = tx((m: Draft<Model>, delta: number) => {
  click(m, delta < 0 ? "A" : "B");
  m.launcher.index = wrap(m.launcher.index, delta, FACTORY_APPS.length);
});

export function subscribeLauncher(m: Focus<Model>, sub: Sub) {
  sub.button("A", () => stepLauncher(m, 1));
  sub.button("B", () => openSelectedApp(m));
}

export const openSelectedApp = tx((m: Draft<Model>) => {
  click(m, "B");
  const app = FACTORY_APPS[m.launcher.index] ?? FACTORY_APPS[0]!;
  m.launcher.statusVisible = false;
  m.page = app.id;
  switch (app.id) {
    case "alarm":
      enterAlarm(m.alarm);
      break;
    case "badge":
      enterBadge(m.badge);
      break;
    case "fft":
      enterFft(m.fft);
      break;
    case "setup":
      enterSetup(m);
      break;
    case "wheel":
      enterWheel(m.wheel);
      break;
  }
});

export function LauncherPage(props: { m: Focus<Model> }) {
  const { m } = props;
  const selected = m.launcher.index;
  const app = FACTORY_APPS[selected] ?? FACTORY_APPS[0]!;

  return (
    <View
      class="absolute left-0 top-0 w-[466px] h-[466px] bg-black overflow-hidden"
      debugName="factory-launcher"
      onSwipe={(dir) => {
        if (dir === "left") stepLauncher(m, 1);
        else if (dir === "right") stepLauncher(m, -1);
        else if (dir === "down") showStatusBar(m);
        else if (dir === "up") hideStatusBar(m);
      }}
    >
      <View
        class="absolute left-[105px] top-[90px] w-[256px] h-[256px] flex items-center justify-center"
        focusable
        debugName="launcher-center-icon"
        onPress={() => openSelectedApp(m)}
      >
        <Image class="w-[256px] h-[256px]" src={app.icon} />
      </View>

      <View
        class="absolute left-[7px] top-[153px] w-[52px] h-[160px] flex items-center justify-center"
        focusable
        debugName="launcher-prev"
        onPress={() => stepLauncher(m, -1)}
      >
        <Image class="w-[32px] h-[128px]" src="images/icon_indicator_left.png" />
      </View>
      <View
        class="absolute left-[407px] top-[153px] w-[52px] h-[160px] flex items-center justify-center"
        focusable
        debugName="launcher-next"
        onPress={() => stepLauncher(m, 1)}
      >
        <Image class="w-[32px] h-[128px]" src="images/icon_indicator_right.png" />
      </View>

      <View class="absolute left-0 top-[372px] w-[466px] h-[34px] flex items-center justify-center">
        <Text class="text-2xl font-bold text-white">{app.title}</Text>
      </View>

      <Index each={FACTORY_APPS}>
        {(_app, i) => <PageDot x={162 + i * 16} selected={i === selected} />}
      </Index>

      <TopClock
        text={formatClock(m.clock.hour, m.clock.minute)}
        tone="white"
        onTap={() => showStatusBar(m)}
      />

      <Show when={m.launcher.statusVisible}>
        <StatusBar
          level={m.power.batteryPct}
          charging={m.power.charging}
          onTap={() => hideStatusBar(m)}
        />
      </Show>
    </View>
  );
}
