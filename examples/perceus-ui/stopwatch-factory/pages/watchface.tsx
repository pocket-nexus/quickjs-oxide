/** @jsxImportSource perceus-ui */
/**
 * Factory Watch Face (`apps/stopwatch-factory/WatchFace.tsx` replica).
 *
 * 4 factory faces (swipe left/right or KEYA/KEYB to switch face; tap to cycle mode/theme; long-press or swipe up for Home):
 *   0. Classic: `#1B1B1B` dial + real rotating PNG hands (`classic_hour/minute/second_hand.png`) + weekday & day pill
 *   1. Number Flow: 3 rounded tiles (HH / MM / SS) + date
 *   2. Big Number: bold stacked HH / MM with factory palettes
 *   3. Simple: clean minimalist digital dial + date
 */

import { Image, Show, Text, View, type Focus } from "perceus-ui";
import {
  WEEKDAY_NAMES,
  goHome,
  pad2,
  watchCycleFace,
  watchTapFace,
  type StopwatchFactoryModel,
} from "../model";

export function WatchFacePage(props: { m: Focus<StopwatchFactoryModel> }) {
  const { m } = props;
  const face = m.watchFace;
  const mode = m.watchClassicMode;
  const theme = m.watchTheme;

  const hh = pad2(m.hour);
  const mm = pad2(m.minute);
  const ss = pad2(m.second);
  const weekday = WEEKDAY_NAMES[m.weekday % 7] ?? "WED";
  const dateStr = `${m.year}-${pad2(m.month)}-${pad2(m.day)} ${weekday}`;

  // Hand angles (0 deg = 3 o'clock in PocketJS PNG orientation -> subtract 90 deg for 12 o'clock)
  const secondAngle = m.second * 6 - 90;
  const minuteAngle = (m.minute + m.second / 60) * 6 - 90;
  const hourAngle = ((m.hour % 12) + m.minute / 60) * 30 - 90;
  const deg2rad = Math.PI / 180;
  const hrRad = hourAngle * deg2rad;
  const minRad = minuteAngle * deg2rad;
  const secRad = secondAngle * deg2rad;
  // Exact center-of-rotation offsets (pivot -> PNG center) so hands stay pinned to (233, 233)
  const hrTx = 52 * Math.cos(hrRad) - Math.sin(hrRad);
  const hrTy = 52 * Math.sin(hrRad) + Math.cos(hrRad);
  const minTx = 109 * Math.cos(minRad);
  const minTy = 109 * Math.sin(minRad);
  const secTx = 99 * Math.cos(secRad) - Math.sin(secRad);
  const secTy = 99 * Math.sin(secRad) + Math.cos(secRad);

  const bgClass =
    theme === 1
      ? "bg-[#142038]"
      : theme === 2
        ? "bg-[#112622]"
        : theme === 3
          ? "bg-[#2A1D12]"
          : theme === 4
            ? "bg-[#23142E]"
            : theme === 5
              ? "bg-[#1E1E1E]"
              : "bg-black";

  const panelClass =
    theme === 1
      ? "bg-[#1E3A5F]"
      : theme === 2
        ? "bg-[#1A3F38]"
        : theme === 3
          ? "bg-[#4A321F]"
          : theme === 4
            ? "bg-[#3B2150]"
            : theme === 5
              ? "bg-[#333333]"
              : "bg-[#242424]";

  const accentTextClass =
    theme === 1
      ? "text-[#7AC4F5]"
      : theme === 2
        ? "text-[#4AD78C]"
        : theme === 3
          ? "text-[#F4CA63]"
          : theme === 4
            ? "text-[#D194EA]"
            : theme === 5
              ? "text-[#FF77A0]"
              : "text-white";

  return (
    <View
      class={
        face === 0 || theme === 0
          ? "absolute left-0 top-0 w-[466px] h-[466px] overflow-hidden bg-black"
          : theme === 1
            ? "absolute left-0 top-0 w-[466px] h-[466px] overflow-hidden bg-[#10253A]"
            : theme === 2
              ? "absolute left-0 top-0 w-[466px] h-[466px] overflow-hidden bg-[#112A1C]"
              : theme === 3
                ? "absolute left-0 top-0 w-[466px] h-[466px] overflow-hidden bg-[#2E2009]"
                : theme === 4
                  ? "absolute left-0 top-0 w-[466px] h-[466px] overflow-hidden bg-[#2A1533]"
                  : "absolute left-0 top-0 w-[466px] h-[466px] overflow-hidden bg-[#311321]"
      }
      focusable
      debugName="factory-watchface"
      onPress={() => watchTapFace(m)}
      onLongPress={() => goHome(m)}
      onSwipe={(dir) => {
        if (dir === "left") watchCycleFace(m, 1);
        else if (dir === "right") watchCycleFace(m, -1);
        else if (dir === "up") goHome(m);
      }}
    >
      {/* Face 0: Classic Analog with real factory PNG hands */}
      <Show when={face === 0}>
        <Show when={mode === 0}>
          <View class="absolute left-[54px] top-[54px] w-[358px] h-[358px] rounded-full bg-[#1B1B1B]" />
        </Show>

        {/* 12 / 3 / 6 / 9 Hour Markers */}
        <Show when={mode < 2}>
          <View class="absolute left-[231px] top-[24px] w-[4px] h-[28px] bg-[#6E6E6E]" />
          <View class="absolute left-[231px] top-[414px] w-[4px] h-[28px] bg-[#6E6E6E]" />
          <View class="absolute left-[24px] top-[231px] w-[28px] h-[4px] bg-[#6E6E6E]" />
          <View class="absolute left-[414px] top-[231px] w-[28px] h-[4px] bg-[#6E6E6E]" />
        </Show>

        <Show when={mode === 0}>
          <View class="absolute left-0 top-[318px] w-[466px] h-[34px] flex items-center justify-center">
            <Text class="text-2xl font-bold text-[#BFBFBF]">{`${hh}:${mm}:${ss}`}</Text>
          </View>
          <View class="absolute left-0 top-[356px] w-[466px] h-[28px] flex items-center justify-center">
            <Text class="text-xl text-[#717171]">{weekday}</Text>
          </View>
          <View class="absolute left-[334px] top-[216px] w-[48px] h-[34px] rounded-full bg-[#101010] flex items-center justify-center">
            <Text class="text-xl text-[#8B8B8B]">{pad2(m.day)}</Text>
          </View>
        </Show>

        {/* Real Factory PNG Clock Hands (pinned to center 233,233) */}
        <View
          class="absolute left-[169px] top-[225px] w-[128px] h-[16px]"
          style={{ translateX: hrTx, translateY: hrTy, rotate: hourAngle }}
        >
          <Image class="w-[128px] h-[16px]" src="images/classic_hour_hand.png" />
        </View>
        <View
          class="absolute left-[105px] top-[229px] w-[256px] h-[8px]"
          style={{ translateX: minTx, translateY: minTy, rotate: minuteAngle }}
        >
          <Image class="w-[256px] h-[8px]" src="images/classic_minute_hand.png" />
        </View>
        <View
          class="absolute left-[105px] top-[225px] w-[256px] h-[16px]"
          style={{ translateX: secTx, translateY: secTy, rotate: secondAngle }}
        >
          <Image class="w-[256px] h-[16px]" src="images/classic_second_hand.png" />
        </View>
      </Show>

      {/* Face 1: Number Flow (3 Rounded Tiles) */}
      <Show when={face === 1}>
        <View
          class={
            theme === 1
              ? "absolute left-[66px] top-[145px] w-[100px] h-[132px] rounded-[42px] flex items-center justify-center bg-[#183B5E]"
              : theme === 2
                ? "absolute left-[66px] top-[145px] w-[100px] h-[132px] rounded-[42px] flex items-center justify-center bg-[#1A452C]"
                : theme === 3
                  ? "absolute left-[66px] top-[145px] w-[100px] h-[132px] rounded-[42px] flex items-center justify-center bg-[#4A3310]"
                  : theme === 4
                    ? "absolute left-[66px] top-[145px] w-[100px] h-[132px] rounded-[42px] flex items-center justify-center bg-[#422252]"
                    : theme === 5
                      ? "absolute left-[66px] top-[145px] w-[100px] h-[132px] rounded-[42px] flex items-center justify-center bg-[#511D35]"
                      : "absolute left-[66px] top-[145px] w-[100px] h-[132px] rounded-[42px] flex items-center justify-center bg-[#1C1C1E]"
          }
        >
          <Text
            class={
              theme === 1
                ? "text-4xl text-[#7AC4F5]"
                : theme === 2
                  ? "text-4xl text-[#4AD78C]"
                  : theme === 3
                    ? "text-4xl text-[#F4CA63]"
                    : theme === 4
                      ? "text-4xl text-[#D194EA]"
                      : theme === 5
                        ? "text-4xl text-[#FF77A0]"
                        : "text-4xl text-white"
            }
          >
            {hh}
          </Text>
        </View>
        <View
          class={
            theme === 1
              ? "absolute left-[183px] top-[145px] w-[100px] h-[132px] rounded-[42px] flex items-center justify-center bg-[#183B5E]"
              : theme === 2
                ? "absolute left-[183px] top-[145px] w-[100px] h-[132px] rounded-[42px] flex items-center justify-center bg-[#1A452C]"
                : theme === 3
                  ? "absolute left-[183px] top-[145px] w-[100px] h-[132px] rounded-[42px] flex items-center justify-center bg-[#4A3310]"
                  : theme === 4
                    ? "absolute left-[183px] top-[145px] w-[100px] h-[132px] rounded-[42px] flex items-center justify-center bg-[#422252]"
                    : theme === 5
                      ? "absolute left-[183px] top-[145px] w-[100px] h-[132px] rounded-[42px] flex items-center justify-center bg-[#511D35]"
                      : "absolute left-[183px] top-[145px] w-[100px] h-[132px] rounded-[42px] flex items-center justify-center bg-[#1C1C1E]"
          }
        >
          <Text
            class={
              theme === 1
                ? "text-4xl text-[#7AC4F5]"
                : theme === 2
                  ? "text-4xl text-[#4AD78C]"
                  : theme === 3
                    ? "text-4xl text-[#F4CA63]"
                    : theme === 4
                      ? "text-4xl text-[#D194EA]"
                      : theme === 5
                        ? "text-4xl text-[#FF77A0]"
                        : "text-4xl text-white"
            }
          >
            {mm}
          </Text>
        </View>
        <View
          class={
            theme === 1
              ? "absolute left-[300px] top-[145px] w-[100px] h-[132px] rounded-[42px] flex items-center justify-center bg-[#183B5E]"
              : theme === 2
                ? "absolute left-[300px] top-[145px] w-[100px] h-[132px] rounded-[42px] flex items-center justify-center bg-[#1A452C]"
                : theme === 3
                  ? "absolute left-[300px] top-[145px] w-[100px] h-[132px] rounded-[42px] flex items-center justify-center bg-[#4A3310]"
                  : theme === 4
                    ? "absolute left-[300px] top-[145px] w-[100px] h-[132px] rounded-[42px] flex items-center justify-center bg-[#422252]"
                    : theme === 5
                      ? "absolute left-[300px] top-[145px] w-[100px] h-[132px] rounded-[42px] flex items-center justify-center bg-[#511D35]"
                      : "absolute left-[300px] top-[145px] w-[100px] h-[132px] rounded-[42px] flex items-center justify-center bg-[#1C1C1E]"
          }
        >
          <Text class="text-4xl text-[#94A3B8]">{ss}</Text>
        </View>
        <View class="absolute left-0 top-[300px] w-[466px] h-[30px] flex items-center justify-center">
          <Text class="text-xl text-[#A0A0A0]">{dateStr}</Text>
        </View>
      </Show>

      {/* Face 2: Big Number */}
      <Show when={face === 2}>
        <View class="absolute left-0 top-[105px] w-[466px] h-[110px] flex items-center justify-center">
          <Text
            class={
              theme === 1
                ? "text-4xl text-[#7AC4F5]"
                : theme === 2
                  ? "text-4xl text-[#4AD78C]"
                  : theme === 3
                    ? "text-4xl text-[#F4CA63]"
                    : theme === 4
                      ? "text-4xl text-[#D194EA]"
                      : theme === 5
                        ? "text-4xl text-[#FF77A0]"
                        : "text-4xl text-white"
            }
          >
            {hh}
          </Text>
        </View>
        <View class="absolute left-0 top-[215px] w-[466px] h-[110px] flex items-center justify-center">
          <Text class="text-4xl text-white">{mm}</Text>
        </View>
        <View class="absolute left-0 top-[345px] w-[466px] h-[28px] flex items-center justify-center">
          <Text class="text-lg text-[#94A3B8]">{`${ss}s · ${weekday}`}</Text>
        </View>
      </Show>

      {/* Face 3: Simple Minimalist */}
      <Show when={face === 3}>
        <View class="absolute left-0 top-[168px] w-[466px] h-[80px] flex items-center justify-center">
          <Text
            class={
              theme === 1
                ? "text-4xl text-[#7AC4F5]"
                : theme === 2
                  ? "text-4xl text-[#4AD78C]"
                  : theme === 3
                    ? "text-4xl text-[#F4CA63]"
                    : theme === 4
                      ? "text-4xl text-[#D194EA]"
                      : theme === 5
                        ? "text-4xl text-[#FF77A0]"
                        : "text-4xl text-white"
            }
          >
            {`${hh}:${mm}`}
          </Text>
        </View>
        <View class="absolute left-0 top-[260px] w-[466px] h-[30px] flex items-center justify-center">
          <Text class="text-xl text-[#94A3B8]">{dateStr}</Text>
        </View>
      </Show>
    </View>
  );
}
