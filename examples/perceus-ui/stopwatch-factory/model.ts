/**
 * M5Stack StopWatch Factory Application — Linear Model, Numeric Workspace & Transactions.
 *
 * Strict Perceus-UI v1 compliance:
 * - ZERO module-level mutable bindings (`let` / `var` = 0)
 * - ZERO `fx.run`
 * - ZERO optional `?` fields in model interfaces (uses `T | null`)
 * - All peripheral side effects travel as data commands through `Fx`
 */

import {
  buffer,
  decode,
  encode,
  tx,
  type Draft,
  type Fx,
  type Result,
} from "perceus-ui";
import {
  createNav,
  pop,
  push,
  resetTo,
  type Nav,
} from "perceus-ui/nav";
import {
  BuzzerPort,
  PowerPort,
  RtcPort,
  StoragePort,
  VibePort,
  type ImuSample,
  type PowerSnapshot,
  type RtcTimeSnapshot,
} from "./ports";
import type { WatchPaletteId } from "./theme";

// ---------------------------------------------------------------------------
// Fixed-Length 24-Bin Motion/Audio Spectrum Workspace (`Section 3.5`)
// ---------------------------------------------------------------------------

export const SPECTRUM_BINS = 24;
export const imuSpectrum = buffer(Float32Array, SPECTRUM_BINS);

// ---------------------------------------------------------------------------
// Routes & Linear Model Schema
// ---------------------------------------------------------------------------

export type AppPageId =
  | "watchface"
  | "stopwatch"
  | "timer_alarm"
  | "sensors"
  | "settings";

export type WatchRoute =
  | { page: "launcher" }
  | { page: "watchface" }
  | { page: "stopwatch" }
  | { page: "timer_alarm" }
  | { page: "sensors" }
  | { page: "settings" };

export interface LauncherAppMeta {
  readonly id: AppPageId;
  readonly title: string;
  readonly subtitle: string;
  readonly glyph: string;
  readonly accentClass: string;
}

export const LAUNCHER_APPS: readonly LauncherAppMeta[] = [
  {
    id: "watchface",
    title: "Watch Face",
    subtitle: "Classic & Digital Dial",
    glyph: "⌚",
    accentClass: "bg-[#0284c7]",
  },
  {
    id: "stopwatch",
    title: "Stopwatch",
    subtitle: "60Hz Split Chronograph",
    glyph: "⏱",
    accentClass: "bg-[#eab308]",
  },
  {
    id: "timer_alarm",
    title: "Timer & Alarms",
    subtitle: "Countdown & Daily Wake",
    glyph: "⏰",
    accentClass: "bg-[#dc2626]",
  },
  {
    id: "sensors",
    title: "IMU & Spectrum",
    subtitle: "BMI270 Tilt & 24-Band FFT",
    glyph: "🧭",
    accentClass: "bg-[#059669]",
  },
  {
    id: "settings",
    title: "Settings",
    subtitle: "Display, Audio & Haptics",
    glyph: "⚙",
    accentClass: "bg-[#6366f1]",
  },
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

export type WatchFaceMode = "classic" | "digital" | "minimal";

export interface ClockState {
  hour: number;
  minute: number;
  second: number;
  day: number;
  month: number;
  weekday: number;
  syncedFromRtc: boolean;
}

export interface PowerState {
  batteryPct: number;
  charging: boolean;
  voltageMv: number;
}

export interface StopwatchLap {
  lapNumber: number;
  splitMs: number;
  totalMs: number;
}

export interface StopwatchSlice {
  running: boolean;
  elapsedMs: number;
  lastFrameMs: number | null;
  lastLapAtMs: number;
  laps: StopwatchLap[];
}

export interface AlarmItem {
  id: number;
  hour: number;
  minute: number;
  label: string;
  enabled: boolean;
  lastTriggeredDay: number;
}

export type TimerAlarmTab = "countdown" | "alarms";

export interface TimerAlarmSlice {
  activeSubTab: TimerAlarmTab;
  countdownRunning: boolean;
  presetSec: number;
  remainingSec: number;
  nextAlarmId: number;
  alarms: AlarmItem[];
  ringingTitle: string | null;
}

export interface SensorSlice {
  frozen: boolean;
  ax: number;
  ay: number;
  az: number;
  zeroAx: number;
  zeroAy: number;
  pitchDeg: number;
  rollDeg: number;
  peakG: number;
  sampleCount: number;
}

export interface PersistedSettingsData {
  brightness: number;
  volume: number;
  haptics: boolean;
  buttonSfx: boolean;
  palette: WatchPaletteId;
}

export interface SettingsSlice {
  brightness: number;
  volume: number;
  haptics: boolean;
  buttonSfx: boolean;
  palette: WatchPaletteId;
  versionTaps: number;
  diagnosticsUnlocked: boolean;
}

export interface StopwatchFactoryModel {
  nav: Nav<WatchRoute>;
  carouselIndex: number;
  statusDrawerOpen: boolean;
  watchFaceMode: WatchFaceMode;
  clock: ClockState;
  power: PowerState;
  stopwatch: StopwatchSlice;
  timerAlarm: TimerAlarmSlice;
  sensors: SensorSlice;
  settings: SettingsSlice;
}

export const SETTINGS_FILE_PATH = "/spiflash/settings.json";

export const init = (): StopwatchFactoryModel => ({
  nav: createNav<WatchRoute>({ page: "launcher" }),
  carouselIndex: 0,
  statusDrawerOpen: false,
  watchFaceMode: "classic",
  clock: {
    hour: 10,
    minute: 8,
    second: 0,
    day: 8,
    month: 12,
    weekday: 2,
    syncedFromRtc: false,
  },
  power: {
    batteryPct: 96,
    charging: false,
    voltageMv: 4150,
  },
  stopwatch: {
    running: false,
    elapsedMs: 0,
    lastFrameMs: null,
    lastLapAtMs: 0,
    laps: [],
  },
  timerAlarm: {
    activeSubTab: "countdown",
    countdownRunning: false,
    presetSec: 180,
    remainingSec: 180,
    nextAlarmId: 3,
    alarms: [
      { id: 1, hour: 7, minute: 0, label: "Morning Wake", enabled: true, lastTriggeredDay: -1 },
      { id: 2, hour: 12, minute: 30, label: "Workout Split", enabled: false, lastTriggeredDay: -1 },
    ],
    ringingTitle: null,
  },
  sensors: {
    frozen: false,
    ax: 0,
    ay: 0,
    az: 1.0,
    zeroAx: 0,
    zeroAy: 0,
    pitchDeg: 0,
    rollDeg: 0,
    peakG: 1.0,
    sampleCount: 0,
  },
  settings: {
    brightness: 80,
    volume: 70,
    haptics: true,
    buttonSfx: true,
    palette: "ice",
    versionTaps: 0,
    diagnosticsUnlocked: false,
  },
});

// ---------------------------------------------------------------------------
// Pure Formatting & Feedback Helpers
// ---------------------------------------------------------------------------

export function pad2(n: number): string {
  return String(Math.max(0, Math.floor(n))).padStart(2, "0");
}

export function formatChronoMs(ms: number): string {
  const clamped = Math.max(0, Math.floor(ms));
  const mins = Math.floor(clamped / 60000);
  const secs = Math.floor((clamped % 60000) / 1000);
  const centis = Math.floor((clamped % 1000) / 10);
  return `${pad2(mins)}:${pad2(secs)}.${pad2(centis)}`;
}

export function formatCountdownSec(totalSec: number): string {
  const s = Math.max(0, Math.floor(totalSec));
  return `${pad2(Math.floor(s / 60))}:${pad2(s % 60)}`;
}

function emitKeyFeedback(settings: Draft<SettingsSlice>, fx: Fx, hz = 1320, ms = 25): void {
  if (settings.buttonSfx && settings.volume > 0) {
    fx.send(BuzzerPort.beep(hz, ms));
  }
  if (settings.haptics) {
    fx.send(VibePort.pulse(65, 18));
  }
}

function persistSettings(s: Draft<SettingsSlice>, fx: Fx): void {
  const payload: PersistedSettingsData = {
    brightness: s.brightness,
    volume: s.volume,
    haptics: s.haptics,
    buttonSfx: s.buttonSfx,
    palette: s.palette,
  };
  fx.send(StoragePort.writeText(SETTINGS_FILE_PATH, encode(payload)));
}

// ---------------------------------------------------------------------------
// Boot Hydration, Clock & Power Transactions
// ---------------------------------------------------------------------------

export const applyRtcSnapshot = tx(
  (m: Draft<StopwatchFactoryModel>, r: Result<RtcTimeSnapshot>) => {
    if (!r.ok) return;
    m.clock.hour = r.value.hour;
    m.clock.minute = r.value.minute;
    m.clock.second = r.value.second;
    m.clock.day = r.value.day;
    m.clock.month = r.value.month;
    m.clock.weekday = r.value.weekday;
    m.clock.syncedFromRtc = true;
  },
);

export const applyLoadedSettings = tx(
  (m: Draft<StopwatchFactoryModel>, r: Result<string | null>, fx: Fx) => {
    if (!r.ok || r.value === null) return;
    const data = decode<PersistedSettingsData>(r.value);
    m.settings.brightness = data.brightness;
    m.settings.volume = data.volume;
    m.settings.haptics = data.haptics;
    m.settings.buttonSfx = data.buttonSfx;
    m.settings.palette = data.palette;
    fx.send(PowerPort.setBrightness(data.brightness));
    fx.send(PowerPort.setVolume(data.volume));
  },
);

export const syncHardwareState = tx((m: Draft<StopwatchFactoryModel>, fx: Fx) => {
  fx.request(RtcPort.read(), (r) => applyRtcSnapshot(m, r));
  fx.request(StoragePort.readText(SETTINGS_FILE_PATH), (r) => applyLoadedSettings(m, r));
});

export const onPowerUpdate = tx(
  (m: Draft<StopwatchFactoryModel>, snap: PowerSnapshot) => {
    m.power.batteryPct = Math.max(0, Math.min(100, snap.batteryPct));
    m.power.charging = snap.charging;
    m.power.voltageMv = snap.voltageMv;
  },
);

export const onWallClockSecond = tx((m: Draft<StopwatchFactoryModel>, fx: Fx) => {
  // 1. Advance wall clock by 1 second
  let sec = m.clock.second + 1;
  let min = m.clock.minute;
  let hr = m.clock.hour;
  if (sec >= 60) {
    sec = 0;
    min += 1;
    if (min >= 60) {
      min = 0;
      hr = (hr + 1) % 24;
    }
  }
  m.clock.second = sec;
  m.clock.minute = min;
  m.clock.hour = hr;

  // 2. Advance countdown timer if active
  if (m.timerAlarm.countdownRunning) {
    if (m.timerAlarm.remainingSec <= 1) {
      m.timerAlarm.remainingSec = 0;
      m.timerAlarm.countdownRunning = false;
      m.timerAlarm.ringingTitle = "Countdown Finished!";
      fx.send(BuzzerPort.alarmTone(1));
      if (m.settings.haptics) {
        fx.send(VibePort.pulse(100, 350));
      }
    } else {
      m.timerAlarm.remainingSec -= 1;
    }
  }

  // 3. Check daily alarms at second === 0 (once per day)
  if (sec === 0) {
    const todayStamp = m.clock.month * 100 + m.clock.day;
    for (let i = 0; i < m.timerAlarm.alarms.length; i++) {
      const al = m.timerAlarm.alarms[i]!;
      if (
        al.enabled &&
        al.hour === hr &&
        al.minute === min &&
        al.lastTriggeredDay !== todayStamp
      ) {
        al.lastTriggeredDay = todayStamp;
        m.timerAlarm.ringingTitle = `Alarm ${pad2(al.hour)}:${pad2(al.minute)} · ${al.label}`;
        fx.send(BuzzerPort.alarmTone(2));
        if (m.settings.haptics) {
          fx.send(VibePort.pulse(100, 400));
        }
      }
    }
  }
});

// ---------------------------------------------------------------------------
// Launcher & Navigation Transactions
// ---------------------------------------------------------------------------

export const carouselStep = tx(
  (m: Draft<StopwatchFactoryModel>, delta: number, fx: Fx) => {
    const count = LAUNCHER_APPS.length;
    m.carouselIndex = (m.carouselIndex + delta + count) % count;
    emitKeyFeedback(m.settings, fx, 980, 15);
  },
);

export const selectCarouselIndex = tx(
  (m: Draft<StopwatchFactoryModel>, index: number) => {
    const count = LAUNCHER_APPS.length;
    if (index >= 0 && index < count) {
      m.carouselIndex = index;
    }
  },
);

export const openAppPage = tx(
  (m: Draft<StopwatchFactoryModel>, page: AppPageId, fx: Fx) => {
    m.statusDrawerOpen = false;
    for (let i = 0; i < LAUNCHER_APPS.length; i++) {
      if (LAUNCHER_APPS[i]!.id === page) {
        m.carouselIndex = i;
        break;
      }
    }
    push(m.nav, { page });
    emitKeyFeedback(m.settings, fx, 1560, 25);
  },
);

export const launchFocusedCarouselApp = tx(
  (m: Draft<StopwatchFactoryModel>, fx: Fx) => {
    const target = LAUNCHER_APPS[m.carouselIndex] ?? LAUNCHER_APPS[0]!;
    m.statusDrawerOpen = false;
    push(m.nav, { page: target.id });
    emitKeyFeedback(m.settings, fx, 1560, 25);
  },
);

export const navigateBack = tx((m: Draft<StopwatchFactoryModel>, fx: Fx) => {
  if (m.statusDrawerOpen) {
    m.statusDrawerOpen = false;
    return;
  }
  if (pop(m.nav)) {
    emitKeyFeedback(m.settings, fx, 880, 20);
  }
});

export const navigateHome = tx((m: Draft<StopwatchFactoryModel>, fx: Fx) => {
  m.statusDrawerOpen = false;
  resetTo(m.nav, { page: "launcher" });
  emitKeyFeedback(m.settings, fx, 1040, 30);
});

export const toggleStatusDrawer = tx((m: Draft<StopwatchFactoryModel>) => {
  m.statusDrawerOpen = !m.statusDrawerOpen;
});

// ---------------------------------------------------------------------------
// Watch Face Transactions
// ---------------------------------------------------------------------------

const FACE_MODES: readonly WatchFaceMode[] = ["classic", "digital", "minimal"];
const PALETTE_ORDER: readonly WatchPaletteId[] = ["ice", "cyan", "amber", "emerald"];

export const cycleWatchFaceMode = tx(
  (m: Draft<StopwatchFactoryModel>, dir: number, fx: Fx) => {
    const idx = FACE_MODES.indexOf(m.watchFaceMode);
    const nextIdx = (idx + dir + FACE_MODES.length) % FACE_MODES.length;
    m.watchFaceMode = FACE_MODES[nextIdx]!;
    emitKeyFeedback(m.settings, fx, 1200, 15);
  },
);

export const cycleWatchFacePalette = tx(
  (m: Draft<StopwatchFactoryModel>, fx: Fx) => {
    const idx = PALETTE_ORDER.indexOf(m.settings.palette);
    const next = PALETTE_ORDER[(idx + 1) % PALETTE_ORDER.length]!;
    m.settings.palette = next;
    persistSettings(m.settings, fx);
    emitKeyFeedback(m.settings, fx, 1400, 15);
  },
);

// ---------------------------------------------------------------------------
// Stopwatch Transactions (60 Hz Running Chronograph + Split Laps)
// ---------------------------------------------------------------------------

export const swToggleRun = tx((m: Draft<StopwatchFactoryModel>, fx: Fx) => {
  m.stopwatch.running = !m.stopwatch.running;
  m.stopwatch.lastFrameMs = null;
  emitKeyFeedback(m.settings, fx, m.stopwatch.running ? 1760 : 1100, 35);
});

export const swStepFrame = tx((m: Draft<StopwatchFactoryModel>, nowMs: number) => {
  if (!m.stopwatch.running) return;
  if (m.stopwatch.lastFrameMs === null) {
    m.stopwatch.lastFrameMs = nowMs;
    m.stopwatch.elapsedMs += 16.6667;
    return;
  }
  const dt = Math.max(0, nowMs - m.stopwatch.lastFrameMs);
  m.stopwatch.elapsedMs += dt > 0 ? dt : 16.6667;
  m.stopwatch.lastFrameMs = nowMs;
});

export const swLapOrReset = tx((m: Draft<StopwatchFactoryModel>, fx: Fx) => {
  if (m.stopwatch.running) {
    const total = Math.round(m.stopwatch.elapsedMs);
    const split = Math.max(1, total - m.stopwatch.lastLapAtMs);
    const lapNo = m.stopwatch.laps.length + 1;
    // Newest lap first (matches factory firmware order)
    m.stopwatch.laps.unshift({
      lapNumber: lapNo,
      splitMs: split,
      totalMs: total,
    });
    m.stopwatch.lastLapAtMs = total;
    emitKeyFeedback(m.settings, fx, 1480, 25);
  } else if (m.stopwatch.elapsedMs > 0 || m.stopwatch.laps.length > 0) {
    m.stopwatch.elapsedMs = 0;
    m.stopwatch.lastFrameMs = null;
    m.stopwatch.lastLapAtMs = 0;
    m.stopwatch.laps.clear();
    emitKeyFeedback(m.settings, fx, 740, 30);
  }
});

// ---------------------------------------------------------------------------
// Countdown & Alarms Transactions
// ---------------------------------------------------------------------------

export const setTimerAlarmTab = tx(
  (m: Draft<StopwatchFactoryModel>, tab: TimerAlarmTab) => {
    m.timerAlarm.activeSubTab = tab;
  },
);

export const selectCountdownPreset = tx(
  (m: Draft<StopwatchFactoryModel>, seconds: number, fx: Fx) => {
    m.timerAlarm.countdownRunning = false;
    m.timerAlarm.presetSec = seconds;
    m.timerAlarm.remainingSec = seconds;
    emitKeyFeedback(m.settings, fx, 1180, 15);
  },
);

export const toggleCountdownRun = tx(
  (m: Draft<StopwatchFactoryModel>, fx: Fx) => {
    if (m.timerAlarm.remainingSec <= 0) {
      m.timerAlarm.remainingSec = m.timerAlarm.presetSec;
    }
    m.timerAlarm.countdownRunning = !m.timerAlarm.countdownRunning;
    emitKeyFeedback(m.settings, fx, m.timerAlarm.countdownRunning ? 1680 : 980, 25);
  },
);

export const resetCountdown = tx((m: Draft<StopwatchFactoryModel>, fx: Fx) => {
  m.timerAlarm.countdownRunning = false;
  m.timerAlarm.remainingSec = m.timerAlarm.presetSec;
  emitKeyFeedback(m.settings, fx, 820, 20);
});

export const toggleAlarmItem = tx((alarm: Draft<AlarmItem>) => {
  alarm.enabled = !alarm.enabled;
});

export const addAlarmPreset = tx(
  (m: Draft<StopwatchFactoryModel>, hour: number, minute: number, label: string, fx: Fx) => {
    m.timerAlarm.alarms.push({
      id: m.timerAlarm.nextAlarmId,
      hour,
      minute,
      label,
      enabled: true,
      lastTriggeredDay: -1,
    });
    m.timerAlarm.nextAlarmId += 1;
    emitKeyFeedback(m.settings, fx, 1420, 20);
  },
);

export const removeAlarmById = tx((m: Draft<StopwatchFactoryModel>, id: number) => {
  m.timerAlarm.alarms.removeWhere((a) => a.id === id);
});

export const dismissRingingAlert = tx((m: Draft<StopwatchFactoryModel>) => {
  m.timerAlarm.ringingTitle = null;
});

// ---------------------------------------------------------------------------
// IMU & 24-Bar Motion/Audio Spectrum Transactions (`buffer(Float32Array, 24)`)
// ---------------------------------------------------------------------------

export const onImuSample = tx(
  (m: Draft<StopwatchFactoryModel>, sample: ImuSample) => {
    if (m.sensors.frozen) return;
    const s = m.sensors;
    const adjAx = Math.round((sample.ax - s.zeroAx) * 100) / 100;
    const adjAy = Math.round((sample.ay - s.zeroAy) * 100) / 100;
    const adjAz = Math.round(sample.az * 100) / 100;

    s.ax = adjAx;
    s.ay = adjAy;
    s.az = adjAz;
    s.sampleCount += 1;

    const mag =
      Math.round(Math.sqrt(adjAx * adjAx + adjAy * adjAy + adjAz * adjAz) * 100) / 100;
    if (mag > s.peakG) {
      s.peakG = mag;
    }

    s.rollDeg = Math.round((Math.atan2(adjAx, Math.max(0.01, Math.abs(adjAz))) * 180) / Math.PI);
    s.pitchDeg = Math.round((Math.atan2(adjAy, Math.max(0.01, Math.abs(adjAz))) * 180) / Math.PI);

    // Update 24-bin spectrum workspace in place with zero heap allocation!
    const energy = Math.min(1.5, Math.abs(adjAx) + Math.abs(adjAy) + Math.abs(sample.gz) * 0.01 + 0.25);
    const phase = s.sampleCount * 0.35;
    for (let i = 0; i < imuSpectrum.length; i++) {
      const harmonic =
        Math.abs(Math.sin(phase + i * 0.42)) * 0.65 +
        Math.abs(Math.cos(phase * 1.4 - i * 0.27)) * 0.35;
      const target = Math.max(4, Math.min(72, Math.round(harmonic * energy * 56)));
      imuSpectrum[i] = Math.round(imuSpectrum[i]! * 0.55 + target * 0.45);
    }
  },
);

export const toggleSensorFreeze = tx((m: Draft<StopwatchFactoryModel>, fx: Fx) => {
  m.sensors.frozen = !m.sensors.frozen;
  emitKeyFeedback(m.settings, fx, 1250, 20);
});

export const calibrateImuZero = tx((m: Draft<StopwatchFactoryModel>, fx: Fx) => {
  m.sensors.zeroAx += m.sensors.ax;
  m.sensors.zeroAy += m.sensors.ay;
  m.sensors.ax = 0;
  m.sensors.ay = 0;
  m.sensors.pitchDeg = 0;
  m.sensors.rollDeg = 0;
  m.sensors.peakG = 1.0;
  emitKeyFeedback(m.settings, fx, 1600, 30);
});

// ---------------------------------------------------------------------------
// Settings Transactions
// ---------------------------------------------------------------------------

export const setWatchBrightness = tx(
  (m: Draft<StopwatchFactoryModel>, level: number, fx: Fx) => {
    const clamped = Math.max(10, Math.min(100, level));
    m.settings.brightness = clamped;
    fx.send(PowerPort.setBrightness(clamped));
    persistSettings(m.settings, fx);
  },
);

export const setWatchVolume = tx(
  (m: Draft<StopwatchFactoryModel>, level: number, fx: Fx) => {
    const clamped = Math.max(0, Math.min(100, level));
    m.settings.volume = clamped;
    fx.send(PowerPort.setVolume(clamped));
    persistSettings(m.settings, fx);
  },
);

export const setWatchHaptics = tx(
  (m: Draft<StopwatchFactoryModel>, enabled: boolean, fx: Fx) => {
    m.settings.haptics = enabled;
    persistSettings(m.settings, fx);
    if (enabled) {
      fx.send(VibePort.pulse(75, 25));
    }
  },
);

export const setWatchButtonSfx = tx(
  (m: Draft<StopwatchFactoryModel>, enabled: boolean, fx: Fx) => {
    m.settings.buttonSfx = enabled;
    persistSettings(m.settings, fx);
    if (enabled && m.settings.volume > 0) {
      fx.send(BuzzerPort.beep(1320, 25));
    }
  },
);

export const setWatchPalette = tx(
  (m: Draft<StopwatchFactoryModel>, palette: WatchPaletteId, fx: Fx) => {
    m.settings.palette = palette;
    persistSettings(m.settings, fx);
  },
);

export const setManualClockHour = tx(
  (m: Draft<StopwatchFactoryModel>, delta: number, fx: Fx) => {
    m.clock.hour = (m.clock.hour + delta + 24) % 24;
    fx.send(RtcPort.write(m.clock.hour, m.clock.minute, m.clock.second));
  },
);

export const tapFirmwareVersion = tx((m: Draft<StopwatchFactoryModel>, fx: Fx) => {
  m.settings.versionTaps += 1;
  if (m.settings.versionTaps >= 5) {
    m.settings.diagnosticsUnlocked = true;
    emitKeyFeedback(m.settings, fx, 1980, 40);
  }
});
