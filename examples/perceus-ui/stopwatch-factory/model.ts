/**
 * M5Stack StopWatch Factory — Complete Perceus-UI v1 Linear Model & Transactions
 *
 * Faithful replica of all 9 factory apps from `apps/stopwatch-factory/`:
 *   0. FluidBox    (BMI270 gravity 2D particles)
 *   1. Alarm Clock (list, toggle, add, delete dialog, ringing screen)
 *   2. Watch Face  (Classic analog hands, Number Flow, Big Number, Simple)
 *   3. Stopwatch   (60 Hz split chronograph with lap list)
 *   4. Badge       (512x512 badge_slot.png viewer + edit AP dialog)
 *   5. IMU         (BMI270 tilt ball, crosshair, orbit dot, XYZ g-force)
 *   6. FFT         (40 mirrored radial spectrum bars + pulsing Hz disc)
 *   7. Lucky Wheel (2-8 options selector + spinning pointer wheel)
 *   8. Setup       (Brightness, Volume, Button SFX/Vib, Wi-Fi, Time/Date, V0.5 BSOD)
 */

import { buffer, type Draft, pack, tx } from "perceus-ui";
import {
  bootPakTextures,
  hwApMessage,
  hwApSsid,
  hwAx,
  hwAy,
  hwAz,
  hwBadgeCanvas,
  hwBadgeImage,
  hwBatteryPct,
  hwBridged,
  hwBrightness,
  hwButtonSfx,
  hwButtonVibrate,
  hwCharging,
  hwDay,
  hwHour,
  hwMinute,
  hwMonth,
  hwPeakHz,
  hwSecond,
  hwSpecBand,
  hwVolume,
  hwWeekday,
  hwWifiOn,
  hwYear,
  pollBoardBridge,
  pollDynamicTextures,
  sendBoardRequest,
  triggerKeyFeedback,
} from "./pak_bridge.plain";

export type PageId =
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

export interface FactoryAppMeta {
  readonly id: PageId;
  readonly title: string;
  readonly icon: string;
}

export const FACTORY_APPS: readonly FactoryAppMeta[] = [
  { id: "fluid", title: "FluidBox", icon: "images/fluidbox_icon.png" },
  { id: "alarm", title: "Alarm Clock", icon: "images/icon_clock.png" },
  { id: "watch", title: "Watch Face", icon: "images/icon_watch_face.png" },
  { id: "stopwatch", title: "Stopwatch", icon: "images/icon_stopwatch.png" },
  { id: "badge", title: "Badge", icon: "images/icon_badge.png" },
  { id: "imu", title: "IMU", icon: "images/icon_imu.png" },
  { id: "fft", title: "FFT", icon: "images/icon_fft.png" },
  { id: "wheel", title: "Lucky Wheel", icon: "images/icon_lucky_wheel.png" },
  { id: "setup", title: "Setup", icon: "images/icon_setup.png" },
];

export const WEEKDAY_NAMES: readonly string[] = [
  "SUN",
  "MON",
  "TUE",
  "WED",
  "THU",
  "FRI",
  "SAT",
];

export interface FluidDot {
  id: number;
  x: number;
  y: number;
  vx: number;
  vy: number;
  level: number;
}

export interface AlarmItem {
  id: number;
  hour: number;
  minute: number;
  enabled: boolean;
}

export interface LapRow {
  id: number;
  index: number;
  splitMs: number;
  totalMs: number;
}

export interface FftBar {
  id: number;
  angle: number;
  length: number;
  level: number;
}

export interface StopwatchFactoryModel {
  page: PageId;
  launcherIndex: number;
  statusVisible: boolean;
  statusCountdownSec: number;

  // RTC & Power
  year: number;
  month: number;
  day: number;
  weekday: number;
  hour: number;
  minute: number;
  second: number;
  batteryPct: number;
  charging: boolean;

  // Watch Face (0=Classic, 1=NumberFlow, 2=BigNumber, 3=Simple)
  watchFace: number;
  watchClassicMode: number;
  watchTheme: number;

  // Stopwatch (0=Idle, 1=Running, 2=Paused)
  swState: number;
  swElapsedMs: number;
  swNextLapId: number;
  swLaps: LapRow[];

  // Alarm Clock
  alarmScreen: number; // 0=list, 1=add
  alarmAddHour: number;
  alarmAddMinute: number;
  alarmDeleteTargetId: number; // -1 = dialog closed
  alarmRinging: boolean;
  alarmRingingLabel: string;
  alarms: AlarmItem[];

  // FluidBox (backed by Float32Array workspaces — zero per-frame object alloc)
  fluidTick: number;

  // IMU
  imuAx: number;
  imuAy: number;
  imuAz: number;
  imuBallX: number;
  imuBallY: number;
  imuBallSize: number;
  imuOrbitX: number;
  imuOrbitY: number;
  imuShowLabels: boolean;

  // FFT (backed by Float32Array workspaces — zero per-frame object alloc)
  fftTick: number;
  fftPeakHz: number;
  fftScale: number;
  fftShowLabels: boolean;

  // Lucky Wheel
  wheelScreen: number; // 0=select count, 1=wheel
  wheelCount: number; // 2..8
  wheelAngle: number;
  wheelVel: number;
  wheelWinner: number;

  // Badge
  badgeHasImage: boolean;
  badgeCanvas: number;
  badgeDialog: boolean;
  badgeEditing: boolean;
  badgeMessage: string;

  // Setup
  setupScreen: number; // 0=menu, 1=brightness, 2=volume, 3=button, 4=wifi, 5=time, 6=date, 7=bsod
  setupBrightness: number;
  setupVolume: number;
  setupSfx: boolean;
  setupVibrate: boolean;
  setupWifi: boolean;
  setupEditHour: number;
  setupEditMinute: number;
  setupEditMonth: number;
  setupEditDay: number;
  setupBsodPct: number;
}

export function pad2(n: number): string {
  const v = Math.floor(Math.abs(n)) % 100;
  return v < 10 ? `0${v}` : `${v}`;
}

export function formatStopwatchMs(ms: number): string {
  const totalCs = Math.floor(Math.max(0, ms) / 10);
  const cs = totalCs % 100;
  const totalSec = Math.floor(totalCs / 100);
  const sec = totalSec % 60;
  const min = Math.floor(totalSec / 60);
  return `${pad2(min)}:${pad2(sec)}.${pad2(cs)}`;
}

export function formatSignedG(v: number): string {
  const sign = v < 0 ? "-" : "+";
  const scaled = Math.round(Math.abs(v) * 100);
  const whole = Math.floor(scaled / 100);
  const frac = scaled % 100;
  return `${sign}${whole}.${frac < 10 ? `0${frac}` : `${frac}`}g`;
}

export const fluidX = buffer(Float32Array, 24);
export const fluidY = buffer(Float32Array, 24);
export const fluidVx = buffer(Float32Array, 24);
export const fluidVy = buffer(Float32Array, 24);
export const fluidLevel = buffer(Float32Array, 24);

export const fftAngle = buffer(Float32Array, 40);
export const fftLen = buffer(Float32Array, 40);
export const fftLevel = buffer(Float32Array, 40);

function initFluidWorkspaces(): void {
  for (let i = 0; i < 24; i++) {
    const col = i % 6;
    const row = Math.floor(i / 6);
    fluidX[i] = 130 + col * 36;
    fluidY[i] = 150 + row * 36;
    fluidVx[i] = ((i % 5) - 2) * 0.9;
    fluidVy[i] = ((i % 3) - 1) * 0.8;
    fluidLevel[i] = i % 4;
  }
}

function initFftWorkspaces(): void {
  for (let i = 0; i < 40; i++) {
    fftAngle[i] = i * 9 - 90;
    fftLen[i] = 76;
    fftLevel[i] = 0;
  }
}

export const init = (): StopwatchFactoryModel => {
  bootPakTextures();
  initFluidWorkspaces();
  initFftWorkspaces();
  return {
    page: "launcher",
    launcherIndex: 2, // Start focused on Watch Face icon (classic factory feel)
    statusVisible: true,
    statusCountdownSec: 2, // Auto-hide after 2 s on first boot like factory

    year: pack(hwYear()),
    month: pack(hwMonth()),
    day: pack(hwDay()),
    weekday: pack(hwWeekday()),
    hour: pack(hwHour()),
    minute: pack(hwMinute()),
    second: pack(hwSecond()),
    batteryPct: pack(hwBatteryPct()),
    charging: pack(hwCharging()),

    watchFace: 0,
    watchClassicMode: 0,
    watchTheme: 0,

    swState: 0,
    swElapsedMs: 0,
    swNextLapId: 1,
    swLaps: [],

    alarmScreen: 0,
    alarmAddHour: 7,
    alarmAddMinute: 30,
    alarmDeleteTargetId: -1,
    alarmRinging: false,
    alarmRingingLabel: "",
    alarms: [
      { id: 1, hour: 7, minute: 0, enabled: true },
      { id: 2, hour: 8, minute: 30, enabled: false },
    ],

    fluidTick: 0,

    imuAx: pack(hwAx()),
    imuAy: pack(hwAy()),
    imuAz: pack(hwAz()),
    imuBallX: 193,
    imuBallY: 193,
    imuBallSize: 80,
    imuOrbitX: 0,
    imuOrbitY: -214,
    imuShowLabels: true,

    fftTick: 0,
    fftPeakHz: 0,
    fftScale: 1.0,
    fftShowLabels: true,

    wheelScreen: 0,
    wheelCount: 5,
    wheelAngle: 0,
    wheelVel: 0,
    wheelWinner: -1,

    badgeHasImage: pack(hwBadgeImage()),
    badgeCanvas: pack(hwBadgeCanvas()),
    badgeDialog: false,
    badgeEditing: false,
    badgeMessage: pack(hwApMessage()),

    setupScreen: 0,
    setupBrightness: pack(hwBrightness()),
    setupVolume: pack(hwVolume()),
    setupSfx: pack(hwButtonSfx()),
    setupVibrate: pack(hwButtonVibrate()),
    setupWifi: pack(hwWifiOn()),
    setupEditHour: pack(hwHour()),
    setupEditMinute: pack(hwMinute()),
    setupEditMonth: pack(hwMonth()),
    setupEditDay: pack(hwDay()),
    setupBsodPct: 0,
  };
};

// ---------------------------------------------------------------------------
// Global Navigation & Status Bar
// ---------------------------------------------------------------------------

export const goHome = tx((m: Draft<StopwatchFactoryModel>) => {
  triggerKeyFeedback(m.setupSfx, m.setupVibrate, true);
  if (m.page === "badge" && m.badgeEditing) {
    sendBoardRequest("badge_edit_stop");
    m.badgeEditing = false;
  } else if (m.page === "fft") {
    sendBoardRequest("mic 0");
  }
  m.alarmRinging = false;
  m.alarmDeleteTargetId = -1;
  m.badgeDialog = false;
  m.alarmScreen = 0;
  m.setupScreen = 0;
  m.wheelScreen = 0;
  m.wheelVel = 0;
  m.page = "launcher";
});

export const showStatusBar = tx((m: Draft<StopwatchFactoryModel>) => {
  pollBoardBridge();
  m.batteryPct = pack(hwBatteryPct());
  m.charging = pack(hwCharging());
  m.statusVisible = true;
  m.statusCountdownSec = 6;
});

export const hideStatusBar = tx((m: Draft<StopwatchFactoryModel>) => {
  m.statusVisible = false;
  m.statusCountdownSec = 0;
});

export const launcherStep = tx((m: Draft<StopwatchFactoryModel>, delta: number) => {
  triggerKeyFeedback(m.setupSfx, m.setupVibrate, delta < 0);
  const count = FACTORY_APPS.length;
  m.launcherIndex = (m.launcherIndex + delta + count) % count;
});

export const launcherSelect = tx((m: Draft<StopwatchFactoryModel>, index: number) => {
  triggerKeyFeedback(m.setupSfx, m.setupVibrate, true);
  if (index >= 0 && index < FACTORY_APPS.length) {
    m.launcherIndex = index;
  }
});

export const launcherOpenCurrent = tx((m: Draft<StopwatchFactoryModel>) => {
  triggerKeyFeedback(m.setupSfx, m.setupVibrate, false);
  const app = FACTORY_APPS[m.launcherIndex] ?? FACTORY_APPS[0]!;
  m.statusVisible = false;
  m.page = app.id;
  if (app.id === "badge") {
    pollDynamicTextures();
    m.badgeHasImage = pack(hwBadgeImage());
    m.badgeCanvas = pack(hwBadgeCanvas());
    m.badgeDialog = false;
    m.badgeEditing = false;
  } else if (app.id === "setup") {
    m.setupScreen = 0;
    m.setupEditHour = m.hour;
    m.setupEditMinute = m.minute;
    m.setupEditMonth = m.month;
    m.setupEditDay = m.day;
  } else if (app.id === "alarm") {
    m.alarmScreen = 0;
    m.alarmDeleteTargetId = -1;
  } else if (app.id === "wheel") {
    m.wheelScreen = 0;
    m.wheelVel = 0;
  } else if (app.id === "fft") {
    sendBoardRequest("mic 1");
  }
});

// ---------------------------------------------------------------------------
// 1 Hz Wall Clock, Battery & Alarm Supervisor
// ---------------------------------------------------------------------------

export const onSecondTick = tx((m: Draft<StopwatchFactoryModel>) => {
  pollBoardBridge();
  if (hwBridged()) {
    m.year = pack(hwYear());
    m.month = pack(hwMonth());
    m.day = pack(hwDay());
    m.weekday = pack(hwWeekday());
    m.hour = pack(hwHour());
    m.minute = pack(hwMinute());
    m.second = pack(hwSecond());
    m.batteryPct = pack(hwBatteryPct());
    m.charging = pack(hwCharging());
  } else {
    let sec = m.second + 1;
    let min = m.minute;
    let hr = m.hour;
    if (sec >= 60) {
      sec = 0;
      min += 1;
      if (min >= 60) {
        min = 0;
        hr = (hr + 1) % 24;
      }
    }
    m.second = sec;
    m.minute = min;
    m.hour = hr;
  }

  // Auto-hide StatusBar after countdown expires
  if (m.statusVisible && m.statusCountdownSec > 0) {
    m.statusCountdownSec = m.statusCountdownSec - 1;
    if (m.statusCountdownSec <= 0) {
      m.statusVisible = false;
    }
  }

  // Check enabled alarms at second === 0
  if (m.second === 0 && !m.alarmRinging) {
    for (let i = 0; i < m.alarms.length; i++) {
      const a = m.alarms[i]!;
      if (a.enabled && a.hour === m.hour && a.minute === m.minute) {
        m.alarmRinging = true;
        m.alarmRingingLabel = `${pad2(a.hour)}:${pad2(a.minute)}`;
        sendBoardRequest("tone 88 0.25");
        sendBoardRequest("vibrate 120 90");
        break;
      }
    }
  } else if (m.alarmRinging) {
    sendBoardRequest("tone 88 0.15");
    sendBoardRequest("vibrate 80 80");
  }

  // Advance BSOD Easter egg progress
  if (m.page === "setup" && m.setupScreen === 7) {
    if (m.setupBsodPct < 100) {
      m.setupBsodPct = Math.min(100, m.setupBsodPct + 20);
    } else {
      m.setupScreen = 0;
      m.setupBsodPct = 0;
    }
  }
});

// ---------------------------------------------------------------------------
// App 0: FluidBox (BMI270 Gravity Particles)
// ---------------------------------------------------------------------------

export const stepFluidFrame = tx((m: Draft<StopwatchFactoryModel>) => {
  pollBoardBridge();
  const gx = hwBridged() ? -hwAx() * 1.4 : 0.12;
  const gy = hwBridged() ? -hwAy() * 1.4 : 0.65;
  const cx = 222;
  const cy = 222;
  const maxR = 200;
  const minDist = 23;
  const minDistSq = minDist * minDist;

  for (let i = 0; i < 24; i++) {
    let vx = (fluidVx[i]! + gx) * 0.985;
    let vy = (fluidVy[i]! + gy) * 0.985;
    let nx = fluidX[i]! + vx;
    let ny = fluidY[i]! + vy;

    const dx = nx - cx;
    const dy = ny - cy;
    const distSq = dx * dx + dy * dy;
    if (distSq > maxR * maxR) {
      const dist = Math.sqrt(distSq);
      const ux = dx / dist;
      const uy = dy / dist;
      nx = cx + ux * maxR;
      ny = cy + uy * maxR;
      const dot = vx * ux + vy * uy;
      if (dot > 0) {
        vx = (vx - 1.65 * dot * ux) * 0.85;
        vy = (vy - 1.65 * dot * uy) * 0.85;
      }
    }

    fluidX[i] = nx;
    fluidY[i] = ny;
    fluidVx[i] = vx;
    fluidVy[i] = vy;
  }

  // Pairwise elastic separation so balls slosh like fluid instead of stacking
  for (let i = 0; i < 24; i++) {
    for (let j = i + 1; j < 24; j++) {
      const dx = fluidX[j]! - fluidX[i]!;
      const dy = fluidY[j]! - fluidY[i]!;
      const d2 = dx * dx + dy * dy;
      if (d2 > 0.01 && d2 < minDistSq) {
        const d = Math.sqrt(d2);
        const push = (minDist - d) * 0.45;
        const nx = dx / d;
        const ny = dy / d;
        fluidX[i] = fluidX[i]! - nx * push;
        fluidY[i] = fluidY[i]! - ny * push;
        fluidX[j] = fluidX[j]! + nx * push;
        fluidY[j] = fluidY[j]! + ny * push;
        fluidVx[i] = fluidVx[i]! - nx * push * 0.25;
        fluidVy[i] = fluidVy[i]! - ny * push * 0.25;
        fluidVx[j] = fluidVx[j]! + nx * push * 0.25;
        fluidVy[j] = fluidVy[j]! + ny * push * 0.25;
      }
    }
    const vx = fluidVx[i]!;
    const vy = fluidVy[i]!;
    const speedSq = vx * vx + vy * vy;
    fluidLevel[i] = speedSq > 36.0 ? 3 : speedSq > 14.0 ? 2 : speedSq > 3.0 ? 1 : 0;
  }
  m.fluidTick = (m.fluidTick + 1) & 0xffff;
});

// ---------------------------------------------------------------------------
// App 1: Alarm Clock
// ---------------------------------------------------------------------------

export const alarmToggle = tx((m: Draft<StopwatchFactoryModel>, id: number) => {
  triggerKeyFeedback(m.setupSfx, m.setupVibrate, true);
  for (let i = 0; i < m.alarms.length; i++) {
    if (m.alarms[i]!.id === id) {
      m.alarms[i]!.enabled = !m.alarms[i]!.enabled;
      break;
    }
  }
});

export const alarmOpenAdd = tx((m: Draft<StopwatchFactoryModel>) => {
  triggerKeyFeedback(m.setupSfx, m.setupVibrate, false);
  m.alarmAddHour = m.hour;
  m.alarmAddMinute = (m.minute + 5) % 60;
  m.alarmScreen = 1;
});

export const alarmAdjustAddHour = tx((m: Draft<StopwatchFactoryModel>, delta: number) => {
  m.alarmAddHour = (m.alarmAddHour + delta + 24) % 24;
});

export const alarmAdjustAddMinute = tx((m: Draft<StopwatchFactoryModel>, delta: number) => {
  m.alarmAddMinute = (m.alarmAddMinute + delta + 60) % 60;
});

export const alarmConfirmAdd = tx((m: Draft<StopwatchFactoryModel>) => {
  triggerKeyFeedback(m.setupSfx, m.setupVibrate, false);
  if (m.alarms.length < 16) {
    const id = m.alarms.length + 10;
    m.alarms.push({
      id,
      hour: m.alarmAddHour,
      minute: m.alarmAddMinute,
      enabled: true,
    });
  }
  m.alarmScreen = 0;
});

export const alarmAskDelete = tx((m: Draft<StopwatchFactoryModel>, id: number) => {
  m.alarmDeleteTargetId = id;
});

export const alarmConfirmDelete = tx((m: Draft<StopwatchFactoryModel>) => {
  const target = m.alarmDeleteTargetId;
  m.alarmDeleteTargetId = -1;
  for (let i = 0; i < m.alarms.length; i++) {
    if (m.alarms[i]!.id === target) {
      m.alarms.splice(i, 1);
      break;
    }
  }
});

export const alarmCancelDialog = tx((m: Draft<StopwatchFactoryModel>) => {
  m.alarmDeleteTargetId = -1;
  m.alarmScreen = 0;
});

export const alarmDismissRinging = tx((m: Draft<StopwatchFactoryModel>) => {
  triggerKeyFeedback(m.setupSfx, m.setupVibrate, true);
  m.alarmRinging = false;
});

// ---------------------------------------------------------------------------
// App 2: Watch Face (4 Factory Faces + Modes/Themes)
// ---------------------------------------------------------------------------

export const watchCycleFace = tx((m: Draft<StopwatchFactoryModel>, delta: number) => {
  triggerKeyFeedback(m.setupSfx, m.setupVibrate, delta < 0);
  m.watchFace = (m.watchFace + delta + 4) % 4;
});

export const watchTapFace = tx((m: Draft<StopwatchFactoryModel>) => {
  triggerKeyFeedback(m.setupSfx, m.setupVibrate, true);
  if (m.watchFace === 0) {
    m.watchClassicMode = (m.watchClassicMode + 1) % 3;
  } else {
    m.watchTheme = (m.watchTheme + 1) % 6;
  }
});

// ---------------------------------------------------------------------------
// App 3: Stopwatch (60 Hz Split Chronograph)
// ---------------------------------------------------------------------------

export const stopwatchRightAction = tx((m: Draft<StopwatchFactoryModel>) => {
  triggerKeyFeedback(m.setupSfx, m.setupVibrate, false);
  if (m.swState === 1) {
    m.swState = 2; // Running -> Paused
  } else {
    m.swState = 1; // Idle/Paused -> Running
  }
});

export const stopwatchLeftAction = tx((m: Draft<StopwatchFactoryModel>) => {
  triggerKeyFeedback(m.setupSfx, m.setupVibrate, true);
  if (m.swState === 2) {
    // Reset
    m.swState = 0;
    m.swElapsedMs = 0;
    m.swLaps.splice(0, m.swLaps.length);
  } else if (m.swState === 1) {
    // Lap
    const totalMs = m.swElapsedMs;
    const prevTotal = m.swLaps.length > 0 ? m.swLaps[0]!.totalMs : 0;
    const splitMs = Math.max(0, totalMs - prevTotal);
    const id = m.swNextLapId;
    m.swNextLapId = id + 1;
    const nextIdx = m.swLaps.length + 1;
    m.swLaps.unshift({ id, index: nextIdx, splitMs, totalMs });
    if (m.swLaps.length > 20) {
      m.swLaps.pop();
    }
  }
});

export const stepStopwatchFrame = tx((m: Draft<StopwatchFactoryModel>) => {
  if (m.swState === 1) {
    m.swElapsedMs = m.swElapsedMs + 16.6667;
  }
});

// ---------------------------------------------------------------------------
// App 4: Badge
// ---------------------------------------------------------------------------

export const badgeAskEdit = tx((m: Draft<StopwatchFactoryModel>) => {
  triggerKeyFeedback(m.setupSfx, m.setupVibrate, true);
  m.badgeDialog = true;
});

export const badgeConfirmEdit = tx((m: Draft<StopwatchFactoryModel>) => {
  triggerKeyFeedback(m.setupSfx, m.setupVibrate, false);
  m.badgeDialog = false;
  m.badgeEditing = true;
  sendBoardRequest("badge_edit_start");
  const ssid = pack(hwApSsid());
  m.badgeMessage = `Connect Wi-Fi AP:\n${ssid}\nhttp://192.168.4.1`;
});

export const badgeCancelEdit = tx((m: Draft<StopwatchFactoryModel>) => {
  m.badgeDialog = false;
  if (m.badgeEditing) {
    m.badgeEditing = false;
    sendBoardRequest("badge_edit_stop");
    pollDynamicTextures();
    m.badgeHasImage = pack(hwBadgeImage());
  }
});

// ---------------------------------------------------------------------------
// App 5: IMU
// ---------------------------------------------------------------------------

export const imuToggleLabels = tx((m: Draft<StopwatchFactoryModel>) => {
  triggerKeyFeedback(m.setupSfx, m.setupVibrate, true);
  m.imuShowLabels = !m.imuShowLabels;
});

export const stepImuFrame = tx((m: Draft<StopwatchFactoryModel>) => {
  pollBoardBridge();
  const ax = pack(hwAx());
  const ay = pack(hwAy());
  const az = pack(hwAz());
  m.imuAx = ax;
  m.imuAy = ay;
  m.imuAz = az;

  const size = Math.round(Math.max(46, Math.min(120, 80 + (az - 1.0) * 32)));
  const half = Math.floor(size / 2);
  const bx = Math.round(233 - half + Math.max(-140, Math.min(140, ax * 140)));
  const by = Math.round(233 - half + Math.max(-140, Math.min(140, -ay * 140)));
  m.imuBallSize = size;
  m.imuBallX = bx;
  m.imuBallY = by;

  const mag = Math.sqrt(ax * ax + ay * ay);
  if (mag > 0.04) {
    m.imuOrbitX = Math.round((ax / mag) * 214);
    m.imuOrbitY = Math.round((-ay / mag) * 214);
  }
});

// ---------------------------------------------------------------------------
// App 6: FFT Spectrum
// ---------------------------------------------------------------------------

export const fftToggleLabels = tx((m: Draft<StopwatchFactoryModel>) => {
  triggerKeyFeedback(m.setupSfx, m.setupVibrate, true);
  m.fftShowLabels = !m.fftShowLabels;
});

export const stepFftFrame = tx((m: Draft<StopwatchFactoryModel>) => {
  pollBoardBridge();
  const peak = Math.round(hwPeakHz());
  m.fftPeakHz = peak;
  let energySum = 0;
  for (let i = 0; i < 20; i++) {
    const raw = Math.max(0, Math.min(1, hwSpecBand(i)));
    energySum += raw;
    const lenPx = Math.round(74 + raw * 148);
    const level = Math.min(7, Math.floor(raw * 8));
    // Mirror across 40 radial bars (i and 39 - i) in Float32Array workspaces
    fftLen[i] = lenPx;
    fftLevel[i] = level;
    const mirrorIdx = 39 - i;
    fftLen[mirrorIdx] = lenPx;
    fftLevel[mirrorIdx] = level;
  }
  const avg = energySum / 20;
  m.fftScale = 0.96 + Math.min(0.28, avg * 0.45);
  m.fftTick = (m.fftTick + 1) & 0xffff;
});

// ---------------------------------------------------------------------------
// App 7: Lucky Wheel
// ---------------------------------------------------------------------------

export const wheelAdjustCount = tx((m: Draft<StopwatchFactoryModel>, delta: number) => {
  triggerKeyFeedback(m.setupSfx, m.setupVibrate, delta < 0);
  m.wheelCount = Math.max(2, Math.min(8, m.wheelCount + delta));
});

export const wheelEnter = tx((m: Draft<StopwatchFactoryModel>) => {
  triggerKeyFeedback(m.setupSfx, m.setupVibrate, false);
  m.wheelScreen = 1;
  m.wheelAngle = 0;
  m.wheelVel = 0;
  m.wheelWinner = -1;
});

export const wheelSpin = tx((m: Draft<StopwatchFactoryModel>) => {
  triggerKeyFeedback(m.setupSfx, m.setupVibrate, false);
  if (m.wheelVel < 4) {
    // Deterministic pseudo-random kick seeded from clock + angle
    const seed = (m.second * 37 + m.launcherIndex * 13 + Math.round(m.wheelAngle)) % 17;
    m.wheelVel = 22 + seed * 0.85;
    m.wheelWinner = -1;
  }
});

export const stepWheelFrame = tx((m: Draft<StopwatchFactoryModel>) => {
  if (m.wheelVel > 0.15) {
    m.wheelAngle = (m.wheelAngle + m.wheelVel) % 360;
    m.wheelVel = m.wheelVel * 0.975;
    if (m.wheelVel <= 0.15) {
      m.wheelVel = 0;
      const sectorDeg = 360 / m.wheelCount;
      m.wheelWinner = Math.floor(((m.wheelAngle % 360) + 360) % 360 / sectorDeg) + 1;
      if (m.setupSfx) sendBoardRequest("tone 100 0.08");
      if (m.setupVibrate) sendBoardRequest("vibrate 40 80");
    }
  }
});

// ---------------------------------------------------------------------------
// App 8: Setup
// ---------------------------------------------------------------------------

export const setupOpenScreen = tx((m: Draft<StopwatchFactoryModel>, screen: number) => {
  triggerKeyFeedback(m.setupSfx, m.setupVibrate, false);
  m.setupScreen = screen;
  if (screen === 7) {
    m.setupBsodPct = 0;
  }
});

export const setupBackToMenu = tx((m: Draft<StopwatchFactoryModel>) => {
  triggerKeyFeedback(m.setupSfx, m.setupVibrate, true);
  m.setupScreen = 0;
});

export const setupAdjustBrightness = tx((m: Draft<StopwatchFactoryModel>, delta: number) => {
  const next = Math.max(10, Math.min(100, m.setupBrightness + delta));
  m.setupBrightness = next;
  sendBoardRequest(`brightness ${next}`);
});

export const setupAdjustVolume = tx((m: Draft<StopwatchFactoryModel>, delta: number) => {
  const next = Math.max(0, Math.min(100, m.setupVolume + delta));
  m.setupVolume = next;
  sendBoardRequest(`volume ${next}`);
});

export const setupToggleSfx = tx((m: Draft<StopwatchFactoryModel>) => {
  const next = !m.setupSfx;
  m.setupSfx = next;
  sendBoardRequest(`button_sfx ${next ? 1 : 0}`);
});

export const setupToggleVibrate = tx((m: Draft<StopwatchFactoryModel>) => {
  const next = !m.setupVibrate;
  m.setupVibrate = next;
  sendBoardRequest(`button_vibrate ${next ? 1 : 0}`);
});

export const setupToggleWifi = tx((m: Draft<StopwatchFactoryModel>) => {
  const next = !m.setupWifi;
  m.setupWifi = next;
  sendBoardRequest(`wifi ${next ? 1 : 0}`);
});

export const setupAdjustTime = tx(
  (m: Draft<StopwatchFactoryModel>, dHour: number, dMin: number) => {
    m.setupEditHour = (m.setupEditHour + dHour + 24) % 24;
    m.setupEditMinute = (m.setupEditMinute + dMin + 60) % 60;
  },
);

export const setupApplyTime = tx((m: Draft<StopwatchFactoryModel>) => {
  triggerKeyFeedback(m.setupSfx, m.setupVibrate, false);
  m.hour = m.setupEditHour;
  m.minute = m.setupEditMinute;
  m.second = 0;
  sendBoardRequest(`set_time ${m.hour} ${m.minute} 0`);
  m.setupScreen = 0;
});

export const setupAdjustDate = tx(
  (m: Draft<StopwatchFactoryModel>, dMonth: number, dDay: number) => {
    m.setupEditMonth = ((m.setupEditMonth - 1 + dMonth + 12) % 12) + 1;
    m.setupEditDay = ((m.setupEditDay - 1 + dDay + 31) % 31) + 1;
  },
);

export const setupApplyDate = tx((m: Draft<StopwatchFactoryModel>) => {
  triggerKeyFeedback(m.setupSfx, m.setupVibrate, false);
  m.month = m.setupEditMonth;
  m.day = m.setupEditDay;
  sendBoardRequest(`set_date ${m.year} ${m.month} ${m.day}`);
  m.setupScreen = 0;
});
