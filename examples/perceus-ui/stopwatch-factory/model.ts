/**
 * M5Stack StopWatch Factory — model.
 *
 * One root `Model` made of one slice per concern. Every finite state is a
 * string-literal union and every "maybe" is `T | null`, so views and
 * transactions narrow with ordinary TypeScript instead of comparing magic
 * numbers or `-1` sentinels.
 */

import { pack, type Draft } from "perceus-ui";
import {
  bootPakTextures,
  hwApMessage,
  hwAx,
  hwAy,
  hwAz,
  hwBadgeCanvas,
  hwBadgeImage,
  hwBatteryPct,
  hwBrightness,
  hwButtonSfx,
  hwButtonVibrate,
  hwCharging,
  hwDay,
  hwHour,
  hwMinute,
  hwMonth,
  hwSecond,
  hwVolume,
  hwWeekday,
  hwWifiOn,
  hwYear,
  triggerKeyFeedback,
} from "./pak_bridge.plain";
import { resetFft, resetFluid } from "./workspaces";

// ---------------------------------------------------------------------------
// Navigation
// ---------------------------------------------------------------------------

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

export type AppId = Exclude<PageId, "launcher">;

export interface FactoryApp {
  readonly id: AppId;
  readonly title: string;
  readonly icon: string;
}

/** Launcher carousel order. */
export const FACTORY_APPS: readonly FactoryApp[] = [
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

export interface LauncherState {
  /** Index into `FACTORY_APPS`. */
  index: number;
  statusVisible: boolean;
  /** Seconds until the status bar hides itself. */
  statusCountdownSec: number;
}

// ---------------------------------------------------------------------------
// Device: RTC, PMIC, persistent settings
// ---------------------------------------------------------------------------

export interface Clock {
  year: number;
  month: number;
  day: number;
  /** `0` = Sunday. */
  weekday: number;
  hour: number;
  minute: number;
  second: number;
}

export interface Power {
  batteryPct: number;
  charging: boolean;
}

export interface Settings {
  brightness: number;
  volume: number;
  buttonSfx: boolean;
  buttonVibrate: boolean;
  wifi: boolean;
}

export const WEEKDAY_NAMES: readonly string[] = ["SUN", "MON", "TUE", "WED", "THU", "FRI", "SAT"];

// ---------------------------------------------------------------------------
// Apps
// ---------------------------------------------------------------------------

export type WatchFaceKind = "classic" | "flow" | "big" | "simple";

export const WATCH_FACES: readonly WatchFaceKind[] = ["classic", "flow", "big", "simple"];

/** What the classic analog face draws besides the hands. */
export type ClassicDetail = "dial" | "markers" | "hands";

export const CLASSIC_DETAILS: readonly ClassicDetail[] = ["dial", "markers", "hands"];

/** Number of colour themes of the digital faces (`0` = monochrome). */
export const WATCH_THEME_COUNT = 6;

export interface WatchState {
  face: WatchFaceKind;
  classicDetail: ClassicDetail;
  theme: number;
}

export type StopwatchStatus = "idle" | "running" | "paused";

export interface Lap {
  id: number;
  /** 1-based lap number. */
  index: number;
  splitMs: number;
  totalMs: number;
}

export interface StopwatchState {
  status: StopwatchStatus;
  elapsedMs: number;
  nextLapId: number;
  /** Newest lap first. */
  laps: Lap[];
}

export interface AlarmTime {
  hour: number;
  minute: number;
}

export interface Alarm {
  id: number;
  hour: number;
  minute: number;
  enabled: boolean;
}

export interface AlarmState {
  screen: "list" | "add";
  /** Time being edited on the add screen. */
  draft: AlarmTime;
  /** Alarm awaiting delete confirmation. */
  pendingDeleteId: number | null;
  /** The alarm currently ringing. */
  ringing: AlarmTime | null;
  nextId: number;
  items: Alarm[];
}

/** Acceleration in g along the board's axes. */
export interface Accel {
  x: number;
  y: number;
  z: number;
}

export interface ImuState {
  accel: Accel;
  /** Last tilt direction on the orbit ring, kept while the device lies flat. */
  orbitX: number;
  orbitY: number;
  showLabels: boolean;
}

export interface FftState {
  peakHz: number;
  /** Pulse of the centre disc, driven by average band energy. */
  scale: number;
  showLabels: boolean;
}

export interface WheelState {
  screen: "options" | "spin";
  /** Number of options on the wheel, `2..8`. */
  options: number;
  angle: number;
  velocity: number;
  /** 1-based winning option once the wheel has stopped. */
  winner: number | null;
}

export type BadgeMode = "view" | "confirm" | "editing";

export interface BadgeImage {
  /** Whether `images/badge_slot.png` has been uploaded. */
  present: boolean;
  /** Edge length of the square badge canvas in pixels. */
  canvas: number;
}

export interface BadgeState {
  image: BadgeImage;
  mode: BadgeMode;
  message: string;
}

export type SetupScreen =
  | "menu"
  | "brightness"
  | "volume"
  | "buttons"
  | "wifi"
  | "time"
  | "date"
  | "bsod";

export interface DateTimeDraft {
  hour: number;
  minute: number;
  month: number;
  day: number;
}

export interface SetupState {
  screen: SetupScreen;
  draft: DateTimeDraft;
  bsodPct: number;
}

// ---------------------------------------------------------------------------
// Root
// ---------------------------------------------------------------------------

export interface Model {
  page: PageId;
  launcher: LauncherState;
  clock: Clock;
  power: Power;
  settings: Settings;
  watch: WatchState;
  stopwatch: StopwatchState;
  alarm: AlarmState;
  imu: ImuState;
  fft: FftState;
  wheel: WheelState;
  badge: BadgeState;
  setup: SetupState;
}

// Hardware readers. The bridge is an ordinary module, so each reading enters
// the model as a fresh literal built here.

/** Reads the board RTC into a fresh `Clock`. */
export function readClock(): Clock {
  return {
    year: hwYear(),
    month: hwMonth(),
    day: hwDay(),
    weekday: hwWeekday(),
    hour: hwHour(),
    minute: hwMinute(),
    second: hwSecond(),
  };
}

/** Reads the PMIC into a fresh `Power`. */
export function readPower(): Power {
  return { batteryPct: hwBatteryPct(), charging: hwCharging() };
}

export function readDateTimeDraft(): DateTimeDraft {
  return { hour: hwHour(), minute: hwMinute(), month: hwMonth(), day: hwDay() };
}

export function readSettings(): Settings {
  return {
    brightness: hwBrightness(),
    volume: hwVolume(),
    buttonSfx: hwButtonSfx(),
    buttonVibrate: hwButtonVibrate(),
    wifi: hwWifiOn(),
  };
}

export function readAccel(): Accel {
  return { x: hwAx(), y: hwAy(), z: hwAz() };
}

export function readBadgeImage(): BadgeImage {
  return { present: hwBadgeImage(), canvas: hwBadgeCanvas() };
}

export function init(): Model {
  bootPakTextures();
  resetFluid();
  resetFft();
  return {
    page: "launcher",
    // Start on the Watch Face icon and show the status bar for two seconds, like the factory firmware.
    launcher: { index: 2, statusVisible: true, statusCountdownSec: 2 },
    clock: readClock(),
    power: readPower(),
    settings: readSettings(),
    watch: { face: "classic", classicDetail: "dial", theme: 0 },
    stopwatch: { status: "idle", elapsedMs: 0, nextLapId: 1, laps: [] },
    alarm: {
      screen: "list",
      draft: { hour: 7, minute: 30 },
      pendingDeleteId: null,
      ringing: null,
      nextId: 3,
      items: [
        { id: 1, hour: 7, minute: 0, enabled: true },
        { id: 2, hour: 8, minute: 30, enabled: false },
      ],
    },
    imu: { accel: readAccel(), orbitX: 0, orbitY: -214, showLabels: true },
    fft: { peakHz: 0, scale: 1, showLabels: true },
    wheel: { screen: "options", options: 5, angle: 0, velocity: 0, winner: null },
    badge: { image: readBadgeImage(), mode: "view", message: pack<string>(hwApMessage()) },
    setup: { screen: "menu", draft: readDateTimeDraft(), bsodPct: 0 },
  };
}

// ---------------------------------------------------------------------------
// Shared transaction helpers
// ---------------------------------------------------------------------------

/** Physical keys: `A` is the left/yellow key, `B` the right/blue one. */
export type Key = "A" | "B";

/** Key-click tone and haptic, honouring the user's Button settings. */
export function click(m: Draft<Model>, key: Key): void {
  triggerKeyFeedback(m.settings.buttonSfx, m.settings.buttonVibrate, key === "A");
}
