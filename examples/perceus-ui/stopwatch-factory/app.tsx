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
 *   - KEYA (left/yellow) and KEYB (right/blue): per app, see each `apps/*.tsx`
 *   - Home: swipe up, long-press, the Home button, or KEYA+KEYB together
 *
 * Layout: `model.ts` declares the state, `system.ts` the app-wide transactions,
 * each file in `apps/` owns one app's transactions, subscriptions, and view,
 * and this file routes pages and global shortcuts.
 */

import { Image, Show, Text, View, defineApp, type Focus, type Sub } from "perceus-ui";
import { AlarmPage } from "./apps/alarm";
import { BadgePage } from "./apps/badge";
import { FftPage, subscribeFft } from "./apps/fft";
import { FluidPage, subscribeFluid } from "./apps/fluid";
import { ImuPage, subscribeImu } from "./apps/imu";
import { LauncherPage, subscribeLauncher } from "./apps/launcher";
import { SetupPage } from "./apps/setup";
import { StopwatchPage, subscribeStopwatch } from "./apps/stopwatch";
import { WatchFacePage, subscribeWatchFace } from "./apps/watchface";
import { WheelPage, subscribeWheel } from "./apps/wheel";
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

  switch (m.page) {
    case "launcher":
      subscribeLauncher(m, sub);
      break;
    case "watch":
      subscribeWatchFace(m, sub);
      break;
    case "stopwatch":
      subscribeStopwatch(m, sub);
      break;
    case "wheel":
      subscribeWheel(m, sub);
      break;
    case "fluid":
      subscribeFluid(m, sub);
      break;
    case "imu":
      subscribeImu(m, sub);
      break;
    case "fft":
      subscribeFft(m, sub);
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
