// Composable FBIP Elm Model (`StopwatchAppState`), Navigation & Alarm Monitor for StopWatch Factory.

import { Draft, defineTx } from "../../src/index";
import {
  MAX_ALARMS,
  devAlarmCount,
  devAlarmEnabled,
  devAlarmHours,
  devAlarmMinutes,
  devBattery,
  devButtonSfx,
  devButtonVibrate,
  devCharging,
  devDay,
  devGuideLaunchCount,
  devHour,
  devMinute,
  devMonth,
  devSecond,
  devWeekday,
  devYear,
  halCountGuide,
  halPlayBootSfx,
  halPlayTone,
  halSetAlarmRinging,
  halVibrate,
} from "./device";

export type PageId =
  | "boot"
  | "guide"
  | "launcher"
  | "fluid"
  | "alarm"
  | "watch"
  | "stopwatch"
  | "badge"
  | "imu"
  | "fft"
  | "wheel"
  | "setup";

export interface AppMeta {
  title: string;
  target: PageId;
}

export const APPS: AppMeta[] = [
  { title: "FluidBox", target: "fluid" },
  { title: "AlarmClock", target: "alarm" },
  { title: "WatchFace", target: "watch" },
  { title: "Stopwatch", target: "stopwatch" },
  { title: "Badge", target: "badge" },
  { title: "IMU", target: "imu" },
  { title: "Audio.FFT", target: "fft" },
  { title: "LuckyWheel", target: "wheel" },
  { title: "Settings", target: "setup" },
];

export const APP_COUNT: number = APPS.length;
export const WEEKDAYS = ["SUN", "MON", "TUE", "WED", "THU", "FRI", "SAT"];

export const PAD2: string[] = [];
for (let i = 0; i < 100; i = i + 1) {
  PAD2.push(i < 10 ? "0" + i : "" + i);
}

export function clamp(v: number, lo: number, hi: number): number {
  return v < lo ? lo : v > hi ? hi : v;
}

// Root `PackedStruct` Model for Composable FBIP Elm (`<= 16` fields)
export interface StopwatchAppState {
  page: PageId;
  ringingIdx: number;
  ringingHour: number;
  ringingMin: number;
  statusBarBooted: boolean;
  statusBarOpen: boolean;
  statusBarFirstShow: boolean;
  simpleTips: boolean;
  tick: number;
}

export function createInitialStopwatchState(): StopwatchAppState {
  return {
    page: "boot",
    ringingIdx: -1,
    ringingHour: 0,
    ringingMin: 0,
    statusBarBooted: false,
    statusBarOpen: false,
    statusBarFirstShow: true,
    simpleTips: true,
    tick: 0,
  };
}

// Read-only current-page mirror for sub-widgets & port invalidation
export let page: PageId = "boot";
export let ringingIdx: number = -1;
export let ringingHour: number = 0;
export let ringingMin: number = 0;

export function syncMirroredStopwatchGlobals(s: StopwatchAppState): void {
  page = s.page;
  ringingIdx = s.ringingIdx;
  ringingHour = s.ringingHour;
  ringingMin = s.ringingMin;
}

let swInvalidateEmit: ((nextPage: string) => void) | null = null;

export function subscribeSwPort(emit: (nextPage: string) => void): () => void {
  swInvalidateEmit = emit;
  return () => {
    swInvalidateEmit = null;
  };
}

export function notifySwInvalidate(): void {
  if (swInvalidateEmit !== null) {
    swInvalidateEmit("");
  }
}

export function navigateTo(next: PageId): void {
  if (swInvalidateEmit !== null) {
    swInvalidateEmit(next);
  }
}

export function dismissRinging(): void {
  if (swInvalidateEmit !== null) {
    swInvalidateEmit("__dismiss_ring__");
  }
}

export function playKeyFeedback(key: "A" | "B"): void {
  if (devButtonSfx) {
    halPlayTone(key === "A" ? 94 : 96, 0.02);
  }
  if (devButtonVibrate) {
    halVibrate(20, 60);
  }
}

export function fmtDateLine(): string {
  return `${devYear}/${devMonth}/${devDay} ${WEEKDAYS[devWeekday % 7]}`;
}

export function fmtSigned1(v: number): string {
  const neg = v < 0;
  const a = neg ? -v : v;
  const t = Math.round(a * 10);
  return (neg ? "-" : "") + ((t / 10) | 0) + "." + (t % 10);
}

const alarmLastTrigDay = new Int32Array(MAX_ALARMS).fill(-1);
let lastClockSecKey: number = -1;
let lastPowerKey: number = -1;

export function checkRtcAlarms(s: StopwatchAppState): StopwatchAppState {
  const secKey = devHour * 3600 + devMinute * 60 + devSecond;
  const pwrKey = devBattery * 2 + (devCharging ? 1 : 0);
  let changed = false;
  if (secKey !== lastClockSecKey) {
    lastClockSecKey = secKey;
    changed = true;
    if (s.page !== "boot" && s.ringingIdx < 0 && devSecond === 0) {
      const dayKey = devYear * 10000 + devMonth * 100 + devDay;
      for (let i = 0; i < devAlarmCount; i = i + 1) {
        if (
          devAlarmEnabled[i] !== 0 &&
          devAlarmHours[i] === devHour &&
          devAlarmMinutes[i] === devMinute &&
          alarmLastTrigDay[i] !== dayKey
        ) {
          alarmLastTrigDay[i] = dayKey;
          halSetAlarmRinging(true);
          return {
            ...s,
            ringingIdx: i,
            ringingHour: devHour,
            ringingMin: devMinute,
            tick: (s.tick + 1) & 0x3fffffff,
          };
        }
      }
    }
  }
  if (pwrKey !== lastPowerKey) {
    lastPowerKey = pwrKey;
    changed = true;
  }
  if (changed) {
    return { ...s, tick: (s.tick + 1) & 0x3fffffff };
  }
  return s;
}

export const bootHandoffTx = defineTx((d: Draft<StopwatchAppState>) => {
  if (d.page !== "boot") return;
  halPlayBootSfx();
  if (devGuideLaunchCount < 5) {
    halCountGuide();
    d.page = "guide";
  } else {
    d.page = "launcher";
  }
});

export const navigateToTx = defineTx((d: Draft<StopwatchAppState>, next: PageId) => {
  d.page = next;
  if (next === "watch") {
    d.simpleTips = true;
  }
});
