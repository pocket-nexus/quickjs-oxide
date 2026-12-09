/** @jsxImportSource perceus-ui */
/**
 * M5Stack StopWatch Factory — Complete Perceus-UI v1 Entry (`apps/stopwatch-perceus/app.tsx`)
 *
 * Faithful replica of all 9 factory apps (`apps/stopwatch-factory/`):
 *   Launcher + StatusBar -> FluidBox, Alarm Clock, Watch Face (x4), Stopwatch,
 *   Badge, IMU, FFT, Lucky Wheel, Setup (+ V0.5 BSOD Easter egg).
 *
 * Controls:
 *   - Touch: tap/swipe directly on the 466x466 round AMOLED
 *   - KEYA (left/yellow) & KEYB (right/blue): contextual per app
 *   - Go Home: swipe up / long-press / tap Home / press KEYA+KEYB
 */

import { Image, Show, Text, View, defineApp, type Focus, type Sub } from "perceus-ui";
import {
  alarmDismissRinging,
  goHome,
  init,
  launcherOpenCurrent,
  launcherStep,
  onSecondTick,
  stepFftFrame,
  stepFluidFrame,
  stepImuFrame,
  stepStopwatchFrame,
  stepWheelFrame,
  stopwatchLeftAction,
  stopwatchRightAction,
  watchCycleFace,
  wheelSpin,
  type StopwatchFactoryModel,
} from "./model";
import { AlarmClockPage } from "./pages/alarm";
import { BadgePage } from "./pages/badge";
import { FftPage } from "./pages/fft";
import { FluidPage } from "./pages/fluid";
import { ImuPage } from "./pages/imu";
import { LauncherPage } from "./pages/launcher";
import { SetupPage } from "./pages/setup";
import { StopwatchPage } from "./pages/stopwatch";
import { WatchFacePage } from "./pages/watchface";
import { WheelPage } from "./pages/wheel";

function subscriptions(m: Focus<StopwatchFactoryModel>, sub: Sub) {
  // 1. Always-on 1 Hz RTC, PMIC battery, StatusBar auto-hide & alarm supervisor
  sub.every(1000, () => onSecondTick(m));

  // 2. Global Go Home chord (`KEYA + KEYB`)
  sub.button("A+B", () => goHome(m));

  // 3. Alarm ringing intercepts both physical keys
  if (m.alarmRinging) {
    sub.button("A", () => alarmDismissRinging(m));
    sub.button("B", () => alarmDismissRinging(m));
    return;
  }

  // 4. Contextual KEYA (left) & KEYB (right) + on-demand 60 Hz frame subscriptions
  switch (m.page) {
    case "launcher":
      sub.button("A", () => launcherStep(m, 1));
      sub.button("B", () => launcherOpenCurrent(m));
      break;
    case "watch":
      sub.button("A", () => watchCycleFace(m, -1));
      sub.button("B", () => watchCycleFace(m, 1));
      break;
    case "stopwatch":
      sub.button("A", () => stopwatchLeftAction(m));
      sub.button("B", () => stopwatchRightAction(m));
      if (m.swState === 1) {
        sub.frame(() => stepStopwatchFrame(m));
      }
      break;
    case "fluid":
      sub.button("A", () => goHome(m));
      sub.button("B", () => goHome(m));
      sub.frame(() => stepFluidFrame(m));
      break;
    case "imu":
      sub.button("A", () => goHome(m));
      sub.button("B", () => goHome(m));
      sub.frame(() => stepImuFrame(m));
      break;
    case "fft":
      sub.button("A", () => goHome(m));
      sub.button("B", () => goHome(m));
      sub.frame(() => stepFftFrame(m));
      break;
    case "wheel":
      sub.button("A", () => goHome(m));
      sub.button("B", () => wheelSpin(m));
      if (m.wheelVel > 0) {
        sub.frame(() => stepWheelFrame(m));
      }
      break;
    case "alarm":
    case "badge":
    case "setup":
      sub.button("A", () => goHome(m));
      break;
  }
}

function StopwatchFactoryView(m: Focus<StopwatchFactoryModel>) {
  return (
    <View class="w-[466px] h-[466px] bg-black overflow-hidden">
      <Show when={m.page === "launcher"}>
        <LauncherPage m={m} />
      </Show>
      <Show when={m.page === "fluid"}>
        <FluidPage m={m} />
      </Show>
      <Show when={m.page === "alarm"}>
        <AlarmClockPage m={m} />
      </Show>
      <Show when={m.page === "watch"}>
        <WatchFacePage m={m} />
      </Show>
      <Show when={m.page === "stopwatch"}>
        <StopwatchPage m={m} />
      </Show>
      <Show when={m.page === "badge"}>
        <BadgePage m={m} />
      </Show>
      <Show when={m.page === "imu"}>
        <ImuPage m={m} />
      </Show>
      <Show when={m.page === "fft"}>
        <FftPage m={m} />
      </Show>
      <Show when={m.page === "wheel"}>
        <WheelPage m={m} />
      </Show>
      <Show when={m.page === "setup"}>
        <SetupPage m={m} />
      </Show>

      {/* Global Factory Alarm Ringing Screen */}
      <Show when={m.alarmRinging}>
        <View
          class="absolute left-0 top-0 w-[466px] h-[466px] bg-[#1E1B4B] flex flex-col items-center justify-center gap-5"
          focusable
          onPress={() => alarmDismissRinging(m)}
        >
          <Image class="w-[96px] h-[96px]" src="images/alarm_icon.png" />
          <Text class="text-4xl text-white">{m.alarmRingingLabel}</Text>
          <View class="w-[220px] h-[64px] rounded-[32px] bg-[#EA5858] flex items-center justify-center">
            <Text class="text-2xl font-bold text-white">Dismiss</Text>
          </View>
        </View>
      </Show>
    </View>
  );
}

export default defineApp({
  schema: 1,
  init,
  view: StopwatchFactoryView,
  subscriptions,
});
