/** @jsxImportSource perceus-ui */
/**
 * M5Stack StopWatch (C152) Factory Application — Root Entry (`app.tsx`)
 *
 * Written 100% from scratch in pure Perceus-UI v1:
 * - ZERO module-level mutable state (`let` / `var` = 0 across all app modules)
 * - ZERO `fx.run`
 * - Multi-page `<Stack keepAlive={3}>` navigation + physical KEYA / KEYB / A+B
 * - Global alarm/countdown ringing `<Modal>` (`<Portal>` + `<FocusScope>`)
 * - Pull-down battery & PMIC status drawer `<Portal>`
 */

import {
  Portal,
  Show,
  Text,
  View,
  defineApp,
  type Focus,
  type Sub,
} from "perceus-ui";
import { Badge, Button, Modal } from "perceus-ui/kit";
import { Stack, canPop, top } from "perceus-ui/nav";
import {
  calibrateImuZero,
  carouselStep,
  cycleWatchFaceMode,
  cycleWatchFacePalette,
  dismissRingingAlert,
  init,
  launchFocusedCarouselApp,
  navigateBack,
  navigateHome,
  onImuSample,
  onPowerUpdate,
  onWallClockSecond,
  pad2,
  resetCountdown,
  swLapOrReset,
  swStepFrame,
  swToggleRun,
  syncHardwareState,
  toggleCountdownRun,
  toggleSensorFreeze,
  toggleStatusDrawer,
  type StopwatchFactoryModel,
  type WatchRoute,
} from "./model";
import { LauncherPage } from "./pages/launcher";
import { SensorsPage } from "./pages/sensors";
import { SettingsPage } from "./pages/settings";
import { StopwatchPage } from "./pages/stopwatch";
import { TimerAlarmPage } from "./pages/timer_alarm";
import { WatchFacePage } from "./pages/watchface";
import { ImuPort, PowerPort } from "./ports";
import "./theme";

function subscriptions(m: Focus<StopwatchFactoryModel>, sub: Sub) {
  // 1. Always-on 1 Hz wall clock & countdown/alarm supervisor + PMIC battery stream
  sub.every(1000, () => onWallClockSecond(m));
  sub.listen(PowerPort.status, (snap) => onPowerUpdate(m, snap));

  // 2. Global hardware navigation chords (`A+B` hold or `Back` button)
  sub.button("A+B", () => navigateHome(m));
  if (canPop(m.nav) || m.statusDrawerOpen) {
    sub.button("Back", () => navigateBack(m));
  }

  // 3. When alarm/countdown modal is ringing, KEYA or KEYB silences the alert first
  if (m.timerAlarm.ringingTitle !== null) {
    sub.button("A", () => dismissRingingAlert(m));
    sub.button("B", () => dismissRingingAlert(m));
    return;
  }

  // 4. Contextual physical KEYA (yellow) / KEYB (blue) & sensor lifetimes by active page
  const activeRoute = top(m.nav);
  switch (activeRoute.page) {
    case "launcher":
      sub.button("A", () => carouselStep(m, 1));
      sub.button("B", () => launchFocusedCarouselApp(m));
      break;
    case "watchface":
      sub.button("A", () => cycleWatchFaceMode(m, 1));
      sub.button("B", () => cycleWatchFacePalette(m));
      break;
    case "stopwatch":
      sub.button("A", () => swToggleRun(m));
      sub.button("B", () => swLapOrReset(m));
      break;
    case "timer_alarm":
      sub.button("A", () => toggleCountdownRun(m));
      sub.button("B", () => resetCountdown(m));
      break;
    case "sensors":
      sub.button("A", () => toggleSensorFreeze(m));
      sub.button("B", () => calibrateImuZero(m));
      // BMI270 6-axis stream runs ONLY while on the IMU & Spectrum page (`Section 11`)
      sub.listen(ImuPort.samples, (s) => onImuSample(m, s));
      break;
    case "settings":
      sub.button("B", () => navigateBack(m));
      break;
  }

  // 5. 60 Hz frame subscription runs ONLY while the stopwatch chronograph is running
  if (m.stopwatch.running) {
    sub.frame((now) => swStepFrame(m, now));
  }
}

function WatchRouteView(props: {
  m: Focus<StopwatchFactoryModel>;
  route: Focus<WatchRoute>;
}) {
  const { m, route } = props;
  switch (route.page) {
    case "launcher":
      return <LauncherPage m={m} />;
    case "watchface":
      return <WatchFacePage m={m} />;
    case "stopwatch":
      return <StopwatchPage m={m} />;
    case "timer_alarm":
      return <TimerAlarmPage m={m} />;
    case "sensors":
      return <SensorsPage m={m} />;
    case "settings":
      return <SettingsPage m={m} />;
  }
}

function StopwatchFactoryView(m: Focus<StopwatchFactoryModel>) {
  return (
    <View class="w-[466px] h-[466px] bg-black items-center justify-center">
      <Stack nav={m.nav} keepAlive={3} class="w-[466px] h-[466px]">
        {(route) => <WatchRouteView m={m} route={route} />}
      </Stack>

      {/* Pull-Down PMIC Status Drawer Overlay */}
      <Show when={m.statusDrawerOpen}>
        <Portal>
          <View
            class="w-[466px] p-5 rounded-[24px] bg-[#0f172aee] flex-col items-center gap-2"
            debugName="status-drawer"
          >
            <Text class="text-sm font-bold text-white">
              {`M5Stack StopWatch · ${pad2(m.clock.hour)}:${pad2(m.clock.minute)}:${pad2(m.clock.second)}`}
            </Text>
            <View class="flex-row items-center gap-2">
              <Badge
                text={`${m.power.batteryPct}% (${m.power.voltageMv} mV)`}
                tone="success"
              />
              <Badge
                text={m.power.charging ? "USB Charging" : "On Battery"}
                tone={m.power.charging ? "info" : "default"}
              />
            </View>
            <View class="flex-row gap-2">
              <Button
                label="Sync Hardware"
                variant="secondary"
                debugName="btn-sync-hw"
                onPress={() => syncHardwareState(m)}
              />
              <Button
                label="Close"
                variant="ghost"
                debugName="btn-close-drawer"
                onPress={() => toggleStatusDrawer(m)}
              />
            </View>
          </View>
        </Portal>
      </Show>

      {/* Global Ringing Alarm / Countdown Alert Modal (`<Portal>` + `<FocusScope>`) */}
      <Modal
        open={m.timerAlarm.ringingTitle !== null}
        title="⏰ Watch Alert"
        debugName="alarm-ringing-modal"
        onClose={() => dismissRingingAlert(m)}
      >
        <Text class="text-base font-bold text-[#fbbf24]" debugName="alarm-ringing-text">
          {m.timerAlarm.ringingTitle ?? ""}
        </Text>
        <Button
          label="[A/B] Dismiss Alarm"
          variant="danger"
          debugName="btn-dismiss-alarm"
          onPress={() => dismissRingingAlert(m)}
        />
      </Modal>
    </View>
  );
}

export default defineApp({
  schema: 1,
  init,
  view: StopwatchFactoryView,
  subscriptions,
});
