// Root Shell, Declarative Router & Composable FBIP Elm Subscriptions (`FactoryApp`).

import {
  Draft,
  Focus,
  Match,
  Show,
  SubBuilder,
  Switch,
  View,
  bindTx,
  defineTx,
} from "../../src/index";
import {
  AlarmPage,
  BadgePage,
  BootPage,
  GuidePage,
  RingingOverlay,
  SetupPage,
  WheelPage,
  closeAlarmSubScreen,
  closeSetupSubScreen,
  enterAlarmPage,
  enterSetupPage,
  enterWheelPage,
  spinWheelByKey,
  stepBadgePageFrame,
  stepBadgeSlot,
  subscribeBadgeSession,
} from "./apps";
import { TopClock } from "./components";
import { halSetAlarmRinging } from "./device";
import { FluidPage, enterFluidPage, resetFluidByKey, stepFluidFrame } from "./fluid";
import {
  LauncherPage,
  consumeStatusBarRequests,
  resetLauncherBarMotion,
  scrollLauncherBy,
  statusBarY,
} from "./launcher";
import { hasStopWatchMotion, stepStopWatchMotion } from "./motion";
import { FftPage, ImuPage, enterImuPage, stepFftFrame, stepImuFrame, subscribeFftMic } from "./sensors";
import {
  PageId,
  StopwatchAppState,
  bootHandoffTx,
  checkRtcAlarms,
  navigateToTx,
  subscribeSwPort,
  syncMirroredStopwatchGlobals,
} from "./state";
import {
  StopwatchPage,
  enterStopwatchPage,
  isStopwatchRunning,
  resetStopwatch,
  stepStopwatchTimerFrame,
  stopwatchKeyADown,
  stopwatchKeyAUp,
  stopwatchKeyBDown,
  stopwatchKeyBUp,
} from "./stopwatch";
import {
  WatchPage,
  enterWatchPage,
  hideWatchSimpleTips,
  isWatchSimpleTipsActive,
  stepWatchPageFrame,
  switchWatchFace,
} from "./watch";

function applyPageEnterHooks(prev: PageId, next: PageId): void {
  if (prev === next) return;
  if (prev === "launcher") {
    resetLauncherBarMotion();
  }
  if (next === "fluid") enterFluidPage();
  else if (next === "alarm") enterAlarmPage();
  else if (next === "watch") enterWatchPage();
  else if (next === "stopwatch") enterStopwatchPage();
  else if (next === "imu") enterImuPage();
  else if (next === "wheel") enterWheelPage();
  else if (next === "setup") enterSetupPage();
}

export const handleSwPortEventTx = defineTx((d: Draft<StopwatchAppState>, cmd: string) => {
  const s = d as StopwatchAppState;
  if (cmd === "__dismiss_ring__") {
    if (s.ringingIdx >= 0) {
      halSetAlarmRinging(false);
      return { ...s, ringingIdx: -1, tick: (s.tick + 1) & 0x3fffffff };
    }
    return s;
  }
  if (cmd !== "") {
    const target = cmd as PageId;
    applyPageEnterHooks(s.page, target);
    return {
      ...s,
      page: target,
      statusBarOpen: target === "launcher" ? s.statusBarOpen : false,
      simpleTips: target === "watch" ? true : s.simpleTips,
      tick: (s.tick + 1) & 0x3fffffff,
    };
  }
  const req = consumeStatusBarRequests();
  let sbOpen = s.statusBarOpen;
  if (req.tapClose) {
    sbOpen = false;
    statusBarY.to(-85);
  } else if ((req.pullOpen || req.chargerPlugged) && s.page === "launcher" && s.statusBarBooted) {
    sbOpen = true;
    statusBarY.to(-17);
  }
  return { ...s, statusBarOpen: sbOpen, tick: (s.tick + 1) & 0x3fffffff };
});

export const onHomeKeyTx = defineTx((d: Draft<StopwatchAppState>) => {
  const s = d as StopwatchAppState;
  if (s.page === "boot" || s.page === "launcher") return s;
  if (s.page === "alarm" && closeAlarmSubScreen()) {
    return { ...s, tick: (s.tick + 1) & 0x3fffffff };
  }
  if (s.page === "setup" && closeSetupSubScreen()) {
    return { ...s, tick: (s.tick + 1) & 0x3fffffff };
  }
  if (s.page === "stopwatch") {
    resetStopwatch();
  }
  applyPageEnterHooks(s.page, "launcher");
  return { ...s, page: "launcher", tick: (s.tick + 1) & 0x3fffffff };
});

export const statusBarInitialPeekTx = defineTx((d: Draft<StopwatchAppState>) => {
  d.statusBarBooted = true;
  d.statusBarFirstShow = true;
  d.statusBarOpen = true;
  statusBarY.to(-17);
});

export const statusBarAutoHideTx = defineTx((d: Draft<StopwatchAppState>) => {
  d.statusBarFirstShow = false;
  d.statusBarOpen = false;
  statusBarY.to(-85);
});

export const launcherStepKeyTx = defineTx((d: Draft<StopwatchAppState>, dir: number) => {
  scrollLauncherBy(dir);
  d.tick = (d.tick + 1) & 0x3fffffff;
});

export const fluidResetKeyTx = defineTx((d: Draft<StopwatchAppState>) => {
  resetFluidByKey();
  d.tick = (d.tick + 1) & 0x3fffffff;
});

export const swKeyADownTx = defineTx((d: Draft<StopwatchAppState>) => {
  stopwatchKeyADown();
  d.tick = (d.tick + 1) & 0x3fffffff;
});

export const swKeyAUpTx = defineTx((d: Draft<StopwatchAppState>) => {
  stopwatchKeyAUp();
  d.tick = (d.tick + 1) & 0x3fffffff;
});

export const swKeyBDownTx = defineTx((d: Draft<StopwatchAppState>) => {
  stopwatchKeyBDown();
  d.tick = (d.tick + 1) & 0x3fffffff;
});

export const swKeyBUpTx = defineTx((d: Draft<StopwatchAppState>) => {
  stopwatchKeyBUp();
  d.tick = (d.tick + 1) & 0x3fffffff;
});

export const watchStepKeyTx = defineTx((d: Draft<StopwatchAppState>, dir: number) => {
  switchWatchFace(dir);
  d.tick = (d.tick + 1) & 0x3fffffff;
});

export const watchHideTipsTx = defineTx((d: Draft<StopwatchAppState>) => {
  hideWatchSimpleTips();
  d.simpleTips = false;
  d.tick = (d.tick + 1) & 0x3fffffff;
});

export const badgeStepKeyTx = defineTx((d: Draft<StopwatchAppState>, dir: number) => {
  stepBadgeSlot(dir);
  d.tick = (d.tick + 1) & 0x3fffffff;
});

export const wheelSpinKeyTx = defineTx((d: Draft<StopwatchAppState>, dir: number) => {
  spinWheelByKey(dir);
  d.tick = (d.tick + 1) & 0x3fffffff;
});

export const noopNumTx = defineTx((d: Draft<StopwatchAppState>, _v: number) => {
  d.tick = (d.tick + 1) & 0x3fffffff;
});

export const pollRtcAndBatteryTx = defineTx((d: Draft<StopwatchAppState>, _now: number) => {
  let next = checkRtcAlarms(d as StopwatchAppState);
  const req = consumeStatusBarRequests();
  if (req.chargerPlugged && next.page === "launcher" && next.statusBarBooted && !next.statusBarOpen) {
    statusBarY.to(-17);
    next = { ...next, statusBarOpen: true, tick: (next.tick + 1) & 0x3fffffff };
  }
  if (next.page === "badge") {
    stepBadgePageFrame();
  }
  return next;
});

export const stepActivePageFrameTx = defineTx((d: Draft<StopwatchAppState>, dtSec: number) => {
  const s = d as StopwatchAppState;
  stepStopWatchMotion(dtSec);
  if (s.page === "fluid" && s.ringingIdx < 0) {
    stepFluidFrame(dtSec);
  } else if (s.page === "imu") {
    stepImuFrame(dtSec);
  } else if (s.page === "fft") {
    stepFftFrame();
  } else if (s.page === "stopwatch") {
    stepStopwatchTimerFrame();
  } else if (s.page === "watch") {
    stepWatchPageFrame();
  }
  return { ...s, tick: (s.tick + 1) & 0x3fffffff };
});

export const stepMotionOnlyTx = defineTx((d: Draft<StopwatchAppState>, dtSec: number) => {
  stepStopWatchMotion(dtSec);
  d.tick = (d.tick + 1) & 0x3fffffff;
});

export function stopwatchSubscriptions(s: Focus<StopwatchAppState>, sub: SubBuilder): void {
  sub.listen<string>("sw-port", subscribeSwPort, bindTx(s, handleSwPortEventTx));

  if (s.page === "boot") {
    sub.timeout("boot", 1, bindTx(s, bootHandoffTx));
    return;
  }

  sub.interval("rtc-check", 250, bindTx(s, pollRtcAndBatteryTx));

  if (s.page === "guide") {
    sub.onKey("A", bindTx(s, navigateToTx, "launcher"));
    sub.onKey("B", bindTx(s, navigateToTx, "launcher"));
    return;
  }

  if (s.ringingIdx < 0 && s.page !== "launcher") {
    sub.onKey("HOME", bindTx(s, onHomeKeyTx));
  }

  if (s.page === "launcher") {
    if (!s.statusBarBooted) {
      sub.timeout("sb-peek", 800, bindTx(s, statusBarInitialPeekTx));
    }
    if (s.statusBarOpen) {
      sub.timeout("sb-hide", s.statusBarFirstShow ? 1800 : 6000, bindTx(s, statusBarAutoHideTx));
    }
    if (s.ringingIdx < 0) {
      sub.onKey("A", bindTx(s, launcherStepKeyTx, -1));
      sub.onKey("B", bindTx(s, launcherStepKeyTx, 1));
    }
    if (hasStopWatchMotion()) {
      sub.onFrame("motion", bindTx(s, stepMotionOnlyTx));
    }
    return;
  }

  if (s.page === "fluid") {
    if (s.ringingIdx < 0) {
      sub.onKey("B", bindTx(s, fluidResetKeyTx));
      sub.onFrame("page", bindTx(s, stepActivePageFrameTx));
    }
    return;
  }

  if (s.page === "imu") {
    sub.onFrame("page", bindTx(s, stepActivePageFrameTx));
    return;
  }

  if (s.page === "fft") {
    sub.listen<number>("fft-mic", () => subscribeFftMic(), bindTx(s, noopNumTx));
    sub.onFrame("page", bindTx(s, stepActivePageFrameTx));
    return;
  }

  if (s.page === "stopwatch") {
    if (s.ringingIdx < 0) {
      sub.onKey("A", bindTx(s, swKeyADownTx), { event: "down" });
      sub.onKey("A", bindTx(s, swKeyAUpTx), { event: "up" });
      sub.onKey("B", bindTx(s, swKeyBDownTx), { event: "down" });
      sub.onKey("B", bindTx(s, swKeyBUpTx), { event: "up" });
    }
    if (isStopwatchRunning() || hasStopWatchMotion()) {
      sub.onFrame("page", bindTx(s, stepActivePageFrameTx));
    }
    return;
  }

  if (s.page === "watch") {
    if (s.ringingIdx < 0) {
      sub.onKey("A", bindTx(s, watchStepKeyTx, -1));
      sub.onKey("B", bindTx(s, watchStepKeyTx, 1));
    }
    if (isWatchSimpleTipsActive()) {
      sub.timeout("watch-tips", 3000, bindTx(s, watchHideTipsTx));
    }
    sub.onFrame("page", bindTx(s, stepActivePageFrameTx));
    return;
  }

  if (s.page === "badge") {
    sub.listen<number>("badge-edit", () => subscribeBadgeSession(), bindTx(s, noopNumTx));
    if (s.ringingIdx < 0) {
      sub.onKey("A", bindTx(s, badgeStepKeyTx, -1));
      sub.onKey("B", bindTx(s, badgeStepKeyTx, 1));
    }
    return;
  }

  if (s.page === "wheel" && s.ringingIdx < 0) {
    sub.onKey("A", bindTx(s, wheelSpinKeyTx, -1));
    sub.onKey("B", bindTx(s, wheelSpinKeyTx, 1));
  }

  if (hasStopWatchMotion()) {
    sub.onFrame("motion", bindTx(s, stepMotionOnlyTx));
  }
}

export function FactoryApp(s: Focus<StopwatchAppState>) {
  syncMirroredStopwatchGlobals(s as StopwatchAppState);
  return (
    <View class="absolute inset-0 w-[466] h-[466] bg-[#000000] overflow-hidden contain-strict">
      <Switch keepAlive={true}>
        <Match when={s.page === "boot"} keepAlive={false}>
          <BootPage />
        </Match>
        <Match when={s.page === "guide"} keepAlive={false}>
          <GuidePage />
        </Match>
        <Match when={s.page === "launcher"}>
          <LauncherPage s={s} />
        </Match>
        <Match when={s.page === "fluid"}>
          <FluidPage />
        </Match>
        <Match when={s.page === "alarm"}>
          <AlarmPage />
        </Match>
        <Match when={s.page === "watch"}>
          <WatchPage />
        </Match>
        <Match when={s.page === "stopwatch"}>
          <StopwatchPage />
        </Match>
        <Match when={s.page === "badge"}>
          <BadgePage />
        </Match>
        <Match when={s.page === "imu"}>
          <ImuPage />
        </Match>
        <Match when={s.page === "fft"}>
          <FftPage />
        </Match>
        <Match when={s.page === "wheel"}>
          <WheelPage />
        </Match>
        <Match>
          <SetupPage />
        </Match>
      </Switch>

      <Show when={s.page === "launcher" || s.page === "stopwatch"} keepAlive={true}>
        <TopClock />
      </Show>

      <Show when={s.ringingIdx >= 0} keepAlive={true}>
        <RingingOverlay />
      </Show>
    </View>
  );
}
