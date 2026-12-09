/** @jsxImportSource perceus-ui */
/**
 * Factory Launcher View (`apps/stopwatch-factory/LauncherView.tsx` replica).
 *
 * - Real 256x256 PNG icons from `stopwatch-factory.pak` (`images/icon_*.png`)
 * - Real left/right indicator arrows (`images/icon_indicator_left/right.png`)
 * - 9 PageDots at top=426, title at top=372
 * - Swipe left/right to browse, tap center icon to open, swipe down / tap top clock for StatusBar
 */

import { Image, Show, Text, View, type Focus } from "perceus-ui";
import {
  FACTORY_APPS,
  hideStatusBar,
  launcherOpenCurrent,
  launcherStep,
  pad2,
  showStatusBar,
  type StopwatchFactoryModel,
} from "../model";
import { PageDot, StatusBar, TopClock } from "../widgets";

export function LauncherPage(props: { m: Focus<StopwatchFactoryModel> }) {
  const { m } = props;
  const idx = m.launcherIndex;
  const active = FACTORY_APPS[idx] ?? FACTORY_APPS[0]!;
  const clockStr = `${pad2(m.hour)}:${pad2(m.minute)}`;

  return (
    <View
      class="absolute left-0 top-0 w-[466px] h-[466px] bg-black overflow-hidden"
      debugName="factory-launcher"
      onSwipe={(dir) => {
        if (dir === "left") launcherStep(m, 1);
        else if (dir === "right") launcherStep(m, -1);
        else if (dir === "down") showStatusBar(m);
        else if (dir === "up") hideStatusBar(m);
      }}
    >
      {/* Center 256x256 Factory App Icon */}
      <View
        class="absolute left-[105px] top-[90px] w-[256px] h-[256px] flex items-center justify-center"
        focusable
        debugName="launcher-center-icon"
        onPress={() => launcherOpenCurrent(m)}
      >
        <Image class="w-[256px] h-[256px]" src={active.icon} />
      </View>

      {/* Left / Right Factory Indicator Arrows */}
      <View
        class="absolute left-[7px] top-[153px] w-[52px] h-[160px] flex items-center justify-center"
        focusable
        debugName="launcher-prev"
        onPress={() => launcherStep(m, -1)}
      >
        <Image class="w-[32px] h-[128px]" src="images/icon_indicator_left.png" />
      </View>

      <View
        class="absolute left-[407px] top-[153px] w-[52px] h-[160px] flex items-center justify-center"
        focusable
        debugName="launcher-next"
        onPress={() => launcherStep(m, 1)}
      >
        <Image class="w-[32px] h-[128px]" src="images/icon_indicator_right.png" />
      </View>

      {/* App Title */}
      <View class="absolute left-0 top-[372px] w-[466px] h-[34px] flex items-center justify-center">
        <Text class="text-2xl font-bold text-white">{active.title}</Text>
      </View>

      {/* 9 Factory Page Dots */}
      <PageDot x={162} selected={idx === 0} />
      <PageDot x={178} selected={idx === 1} />
      <PageDot x={194} selected={idx === 2} />
      <PageDot x={210} selected={idx === 3} />
      <PageDot x={226} selected={idx === 4} />
      <PageDot x={242} selected={idx === 5} />
      <PageDot x={258} selected={idx === 6} />
      <PageDot x={274} selected={idx === 7} />
      <PageDot x={290} selected={idx === 8} />

      {/* Top Clock (tap to pull down StatusBar) */}
      <TopClock
        timeText={clockStr}
        tintBlue={false}
        onTap={() => showStatusBar(m)}
      />

      {/* Factory Pull-Down StatusBar Pill (#EDF4FF, tap to dismiss immediately) */}
      <Show when={m.statusVisible}>
        <StatusBar
          level={m.batteryPct}
          charging={m.charging}
          onTap={() => hideStatusBar(m)}
        />
      </Show>
    </View>
  );
}
