/** @jsxImportSource perceus-ui */
/**
 * M5Stack StopWatch Factory — Page 1: Circular 466x466 Launcher Carousel
 *
 * Pure Perceus-UI v1 view component: zero module-level mutable state.
 */

import { For, Text, View, cx, type Focus } from "perceus-ui";
import { Badge, Button } from "perceus-ui/kit";
import {
  LAUNCHER_APPS,
  carouselStep,
  launchFocusedCarouselApp,
  openAppPage,
  pad2,
  selectCarouselIndex,
  toggleStatusDrawer,
  type StopwatchFactoryModel,
} from "../model";

export function LauncherPage(props: { m: Focus<StopwatchFactoryModel> }) {
  const { m } = props;
  const activeApp = LAUNCHER_APPS[m.carouselIndex] ?? LAUNCHER_APPS[0]!;
  const activeAccentClass =
    m.carouselIndex === 1
      ? "bg-[#eab308]"
      : m.carouselIndex === 2
        ? "bg-[#dc2626]"
        : m.carouselIndex === 3
          ? "bg-[#059669]"
          : m.carouselIndex === 4
            ? "bg-[#6366f1]"
            : "bg-[#0284c7]";
  const batText = m.power.charging
    ? `⚡ ${m.power.batteryPct}%`
    : `${m.power.batteryPct}%`;

  return (
    <View
      class="w-[466px] h-[466px] rounded-full bg-black p-7 flex-col items-center justify-between"
      debugName="page-launcher"
      onSwipe={(dir) => {
        if (dir === "left") carouselStep(m, 1);
        else if (dir === "right") carouselStep(m, -1);
        else if (dir === "down") toggleStatusDrawer(m);
      }}
    >
      {/* Top Curved Clock & Battery Pill */}
      <View
        class="px-4 py-1.5 rounded-[16px] bg-[#0f172a] flex-row items-center gap-3"
        focusable
        debugName="launcher-status-pill"
        onPress={() => toggleStatusDrawer(m)}
      >
        <Text class="text-sm font-bold text-[#d8f2ff]" debugName="launcher-clock">
          {`${pad2(m.clock.hour)}:${pad2(m.clock.minute)}`}
        </Text>
        <Badge
          text={batText}
          tone={m.power.batteryPct > 25 ? "success" : "warn"}
          debugName="launcher-battery"
        />
      </View>

      {/* Center Circular App Carousel */}
      <View class="w-full flex-row items-center justify-between px-2">
        <View
          class="w-11 h-11 rounded-[16px] bg-[#1e293b] active:bg-[#334155] items-center justify-center"
          focusable
          debugName="carousel-prev"
          onPress={() => carouselStep(m, -1)}
        >
          <Text class="text-lg font-bold text-white">‹</Text>
        </View>

        <View
          class="flex-col items-center gap-2"
          focusable
          debugName={`launch-center-${activeApp.id}`}
          onPress={() => launchFocusedCarouselApp(m)}
        >
          <View
            class={cx(
              "w-28 h-28 rounded-[24px] items-center justify-center shadow-lg",
              activeAccentClass,
            )}
          >
            <Text class="text-4xl font-bold text-white">{activeApp.glyph}</Text>
          </View>
          <Text class="text-xl font-bold text-white" debugName="carousel-title">
            {activeApp.title}
          </Text>
          <Text class="text-xs text-[#94a3b8]">{activeApp.subtitle}</Text>
        </View>

        <View
          class="w-11 h-11 rounded-[16px] bg-[#1e293b] active:bg-[#334155] items-center justify-center"
          focusable
          debugName="carousel-next"
          onPress={() => carouselStep(m, 1)}
        >
          <Text class="text-lg font-bold text-white">›</Text>
        </View>
      </View>

      {/* Quick Dock Dots & Launch Action */}
      <View class="flex-col items-center gap-2.5">
        <View class="flex-row items-center gap-2" debugName="carousel-dots">
          <For each={LAUNCHER_APPS} key={(item) => item.id}>
            {(item, idx) => (
              <View
                class={cx(
                  "h-2.5 rounded-md",
                  idx === m.carouselIndex
                    ? "w-6 bg-[#38bdf8]"
                    : "w-2.5 bg-[#334155]",
                )}
                focusable
                debugName={`dot-${item.id}`}
                onPress={() => selectCarouselIndex(m, idx)}
              />
            )}
          </For>
        </View>

        <View class="flex-row items-center gap-2">
          <Button
            label={`Open ${activeApp.title}`}
            variant="primary"
            debugName="btn-open-focused-app"
            onPress={() => openAppPage(m, activeApp.id)}
          />
        </View>
      </View>
    </View>
  );
}
