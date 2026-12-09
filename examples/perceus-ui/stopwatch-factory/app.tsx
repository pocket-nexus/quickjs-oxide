/** @jsxImportSource perceus-ui */
/**
 * M5Stack StopWatch Factory — Perceus-UI entry.
 *
 * Replica of the nine factory apps (`apps/stopwatch-factory/`): the launcher
 * and status bar, FluidBox, Alarm Clock, Watch Face (x4), Stopwatch, Badge,
 * IMU, FFT, Lucky Wheel and Setup (with the V0.5 BSOD Easter egg).
 *
 * Controls:
 *   - Touch: tap and swipe on the 466x466 round AMOLED
 *   - KEYA (left/yellow) and KEYB (right/blue): per app, see `subscriptions`
 *   - Home: swipe up, long-press, the Home button, or KEYA+KEYB together
 *
 * Layout: `model.ts` declares the state, `system.ts` the app-wide transactions,
 * each file in `apps/` owns one app's transactions and view, and this file
 * routes pages and keys.
 */

import { Image, Show, Text, View, defineApp, type Focus, type Sub } from "perceus-ui";
import { AlarmPage } from "./apps/alarm";
import { BadgePage } from "./apps/badge";
import { FftPage, sampleSpectrum } from "./apps/fft";
import { FluidPage, stepFluid } from "./apps/fluid";
import { ImuPage, sampleImu } from "./apps/imu";
import { LauncherPage, openSelectedApp, stepLauncher } from "./apps/launcher";
import { SetupPage } from "./apps/setup";
import { StopwatchPage, advanceStopwatch, lapOrReset, toggleRunning } from "./apps/stopwatch";
import { WatchFacePage, cycleFace } from "./apps/watchface";
import { WheelPage, spinWheel, stepWheel } from "./apps/wheel";
import { formatClock } from "./format";
import { init, type Model } from "./model";
import { dismissAlarm, goHome, onSecondTick } from "./system";

function subscriptions(m: Focus<Model>, sub: Sub) {
  sub.every(1000, () => onSecondTick(m));
  sub.button("A+B", () => goHome(m));

  // A ringing alarm takes over both keys.
  if (m.alarm.ringing !== null) {
    sub.button("A", () => dismissAlarm(m));
    sub.button("B", () => dismissAlarm(m));
    return;
  }

  // Per-page keys, and frame steps only while a page animates.
  switch (m.page) {
    case "launcher":
      sub.button("A", () => stepLauncher(m, 1));
      sub.button("B", () => openSelectedApp(m));
      break;
    case "watch":
      sub.button("A", () => cycleFace(m, -1));
      sub.button("B", () => cycleFace(m, 1));
      break;
    case "stopwatch":
      sub.button("A", () => lapOrReset(m));
      sub.button("B", () => toggleRunning(m));
      if (m.stopwatch.status === "running") {
        sub.frame((_now, dt) => advanceStopwatch(m, dt));
      }
      break;
    case "wheel":
      sub.button("A", () => goHome(m));
      sub.button("B", () => spinWheel(m));
      if (m.wheel.velocity > 0) {
        sub.frame(() => stepWheel(m));
      }
      break;
    case "fluid":
      sub.button("A", () => goHome(m));
      sub.button("B", () => goHome(m));
      sub.frame(() => stepFluid(m));
      break;
    case "imu":
      sub.button("A", () => goHome(m));
      sub.button("B", () => goHome(m));
      sub.frame(() => sampleImu(m));
      break;
    case "fft":
      sub.button("A", () => goHome(m));
      sub.button("B", () => goHome(m));
      sub.frame(() => sampleSpectrum(m));
      break;
    case "alarm":
    case "badge":
    case "setup":
      sub.button("A", () => goHome(m));
      break;
  }
}

function CurrentPage(props: { m: Focus<Model> }) {
  const { m } = props;
  switch (m.page) {
    case "launcher":
      return <LauncherPage m={m} />;
    case "fluid":
      return <FluidPage m={m} />;
    case "alarm":
      return <AlarmPage m={m} />;
    case "watch":
      return <WatchFacePage m={m} />;
    case "stopwatch":
      return <StopwatchPage m={m} />;
    case "badge":
      return <BadgePage m={m} />;
    case "imu":
      return <ImuPage m={m} />;
    case "fft":
      return <FftPage m={m} />;
    case "wheel":
      return <WheelPage m={m} />;
    case "setup":
      return <SetupPage m={m} />;
  }
}

function AlarmRinging(props: { label: string; onDismiss: () => void }) {
  return (
    <View
      class="absolute left-0 top-0 w-[466px] h-[466px] bg-[#1E1B4B] flex flex-col items-center justify-center gap-5"
      focusable
      onPress={props.onDismiss}
    >
      <Image class="w-[96px] h-[96px]" src="images/alarm_icon.png" />
      <Text class="text-4xl text-white">{props.label}</Text>
      <View class="w-[220px] h-[64px] rounded-[32px] bg-[#EA5858] flex items-center justify-center">
        <Text class="text-2xl font-bold text-white">Dismiss</Text>
      </View>
    </View>
  );
}

function StopwatchFactory(m: Focus<Model>) {
  return (
    <View class="w-[466px] h-[466px] bg-black overflow-hidden">
      <CurrentPage m={m} />
      <Show when={m.alarm.ringing}>
        {(alarm) => (
          <AlarmRinging
            label={formatClock(alarm.hour, alarm.minute)}
            onDismiss={() => dismissAlarm(m)}
          />
        )}
      </Show>
    </View>
  );
}

export default defineApp({
  schema: 2,
  init,
  view: StopwatchFactory,
  subscriptions,
});
