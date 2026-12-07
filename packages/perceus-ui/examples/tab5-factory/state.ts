// Composable FBIP Elm State, Pure `PackedStruct` + `WinBox[]` Reducers, and Subscriptions
// for M5Stack Tab5 Factory (Perceus-UI v4):
// - `HudState` (31-field `PackedStruct`) + `windows: WinBox[]` (15-element `WinBox` `PackedStruct`
//   linear array updated in place via `.with(k, ...)` with 0 `packed_inflations`).
// - Declarative `tab5Subscriptions` (`sub.onFrame`, `sub.interval`, `sub.listen`) with 0 polling
//   and 0 GC on steady-state launcher frames.

import {
  Draft,
  Focus,
  Fx,
  GestureEvent,
  SubBuilder,
  bindTx,
  defineTx,
  f32,
} from "../../src/index";
import {
  TAB5_MONTH_NAMES,
  devAccelX,
  devAccelY,
  devAccelZ,
  devBacklight,
  devBusVoltage,
  devCameraCapturing,
  devChargeEnabled,
  devCpuTemp,
  devExt5vEnabled,
  devExtAntennaEnabled,
  devGyroX,
  devGyroY,
  devGyroZ,
  devHeadphone,
  devI2cAddrs,
  devI2cAddrsLen,
  devI2cScans,
  devMusicPlaying,
  devPanelIc,
  devQuickChargeEnabled,
  devRecordState,
  devRs485Chunks,
  devRs485Text,
  devRtcDay,
  devRtcHour,
  devRtcMinute,
  devRtcMonth,
  devRtcSecond,
  devRtcYear,
  devSdDirs,
  devSdDirsLen,
  devSdList,
  devSdScans,
  devShuntCurrent,
  devSpeakerVolume,
  devUsbA,
  devUsbA5vEnabled,
  devUsbC,
  fillMonthGrid,
  formatFixed1,
  formatFixed2,
  getDaysInMonth,
  halPlayNote,
  halPlayPlugSound,
  halPlayStartupSound,
  halRequestPower,
  halRequestSdScan,
  halSendRs485,
  halSetAudioCapture,
  halSetBacklight,
  halSetCameraWanted,
  halSetCharge,
  halSetExt5v,
  halSetExtAntenna,
  halSetGpioLevel,
  halSetGpioTest,
  halSetI2cScanBus,
  halSetMusicWanted,
  halSetQuickCharge,
  halSetRs485Open,
  halSetRtc,
  halSetUsbA5v,
  halSetVolume,
  halStartRecordTest,
  padTwo,
} from "./device";

// ---------------------------------------------------------------------------
// 1. Window Identifiers & Keyframes (1280x720 factory space -> 640x360 logical)
// ---------------------------------------------------------------------------

export const WINDOW_COUNT: number = 15;
export const WIN_RTC: number = 0;
export const WIN_POWER_OFF: number = 1;
export const WIN_SLEEP_TOUCH: number = 2;
export const WIN_SLEEP_SHAKE: number = 3;
export const WIN_SLEEP_RTC: number = 4;
export const WIN_CAMERA: number = 5;
export const WIN_MIC: number = 6;
export const WIN_HEADPHONE: number = 7;
export const WIN_SD: number = 8;
export const WIN_I2C: number = 9;
export const WIN_EXT_PORT: number = 10;
export const WIN_MBUS: number = 11;
export const WIN_MUSIC: number = 12;
export const WIN_COM: number = 13;
export const WIN_WIFI: number = 14;

export const STATE_CLOSED: number = 0;
export const STATE_OPENING: number = 1;
export const STATE_OPENED: number = 2;
export const STATE_CLOSING: number = 3;

const CLOSED_X = [436, 562, 562, 562, 562, 598, -154, -310, -46, -505, 413, 413, 225, 497, -309];
const CLOSED_Y = [-219, -319, -245, -172, -98, 0, -318, 301, 300, 229, -115, -115, 279, 5, -187];
const CLOSED_W = [75, 146, 146, 146, 146, 74, 75, 75, 75, 75, 75, 75, 75, 75, 60];
const CLOSED_H = [75, 70, 70, 70, 70, 74, 75, 75, 75, 75, 75, 75, 75, 75, 60];

const OPEN_X = [214, 123, 123, 123, 123, 141, -215, -289, -40, -356, -438, 183, 236, 60, 34];
const OPEN_Y = [85, -200, -200, -163, -116, 0, -217, 130, 43, -12, 68, -15, 116, 0, -70];
const OPEN_W = [800, 703, 703, 703, 703, 800, 670, 403, 566, 512, 273, 520, 413, 643, 602];
const OPEN_H = [480, 291, 291, 291, 291, 480, 171, 208, 411, 356, 380, 547, 204, 435, 332];

// 16-field `PackedStruct` (`0xFFFF` slab — zero `ReactiveSpring` heap objects!)
export interface WinBox {
  state: number;
  x: f32;
  vx: f32;
  tx: f32;
  y: f32;
  vy: f32;
  ty: f32;
  w: f32;
  vw: f32;
  tw: f32;
  h: f32;
  vh: f32;
  th: f32;
  op: f32;
  opFrom: f32;
  opElapsed: f32;
}

// 31-field `PackedStruct` (`<= 64` fields)
export interface HudState {
  screen: number;
  startupPhase: number;
  startupElapsedMs: number;
  tabY: f32;
  tabVy: f32;
  tabFade: f32;
  logo5X: f32;
  logo5Vx: f32;
  bri: number;
  briShift: f32;
  vol: number;
  volShift: f32;
  dotX: f32;
  dotTx: f32;
  dotY: f32;
  dotTy: f32;
  dotSize: f32;
  dotTSize: f32;
  charging: boolean;
  chgOn: boolean;
  qcOn: boolean;
  ext5vOn: boolean;
  usbA5vOn: boolean;
  antExt: boolean;
  usbC: boolean;
  usbA: boolean;
  hp: boolean;
  activeWinMask: number;
  openWinMask: number;
  visibleWinMask: number;
  tick: number;
}

export interface Tab5State {
  hud: HudState;
  windows: WinBox[];
}

function makeClosedWin(k: number): WinBox {
  return {
    state: STATE_CLOSED,
    x: CLOSED_X[k],
    vx: 0,
    tx: CLOSED_X[k],
    y: CLOSED_Y[k],
    vy: 0,
    ty: CLOSED_Y[k],
    w: CLOSED_W[k],
    vw: 0,
    tw: CLOSED_W[k],
    h: CLOSED_H[k],
    vh: 0,
    th: CLOSED_H[k],
    op: 0,
    opFrom: 0,
    opElapsed: 1,
  };
}

export function createInitialTab5State(): Tab5State {
  const wins: WinBox[] = [
    makeClosedWin(0),
    makeClosedWin(1),
    makeClosedWin(2),
    makeClosedWin(3),
    makeClosedWin(4),
    makeClosedWin(5),
    makeClosedWin(6),
    makeClosedWin(7),
    makeClosedWin(8),
    makeClosedWin(9),
    makeClosedWin(10),
    makeClosedWin(11),
    makeClosedWin(12),
    makeClosedWin(13),
    makeClosedWin(14),
  ];
  bindViewWindowsSnapshot(wins);
  return {
    hud: {
      screen: 0,
      startupPhase: 0,
      startupElapsedMs: 0,
      tabY: 785,
      tabVy: 0,
      tabFade: 0,
      logo5X: 700,
      logo5Vx: 0,
      bri: 100,
      briShift: 0,
      vol: 60,
      volShift: 0,
      dotX: 0,
      dotTx: 0,
      dotY: 0,
      dotTy: 0,
      dotSize: 22,
      dotTSize: 22,
      charging: true,
      chgOn: true,
      qcOn: true,
      ext5vOn: true,
      usbA5vOn: true,
      antExt: false,
      usbC: true,
      usbA: false,
      hp: false,
      activeWinMask: 0,
      openWinMask: 0,
      visibleWinMask: 0,
      tick: 0,
    },
    windows: wins,
  };
}

// Scalar TypedArray window snapshot (avoids storing `WinBox[]` in a global and saturating Perceus RC)
const WIN_SNAP_STATE = new Int32Array(15);
const WIN_SNAP_X = new Float32Array(15);
const WIN_SNAP_Y = new Float32Array(15);
const WIN_SNAP_W = new Float32Array(15);
const WIN_SNAP_H = new Float32Array(15);
const WIN_SNAP_OP = new Float32Array(15);

export function bindViewWindowsSnapshot(wins: readonly WinBox[]): void {
  for (let i = 0; i < 15; i = i + 1) {
    const w = wins[i];
    WIN_SNAP_STATE[i] = w.state;
    WIN_SNAP_X[i] = w.x;
    WIN_SNAP_Y[i] = w.y;
    WIN_SNAP_W[i] = w.w;
    WIN_SNAP_H[i] = w.h;
    WIN_SNAP_OP[i] = w.op;
  }
}

export function winState(kind: number): number {
  return WIN_SNAP_STATE[kind];
}

export function winVisible(kind: number): boolean {
  return WIN_SNAP_STATE[kind] !== STATE_CLOSED;
}

export function winOpen(kind: number): boolean {
  const st = WIN_SNAP_STATE[kind];
  return st === STATE_OPENING || st === STATE_OPENED;
}

export function winWidth(kind: number): f32 {
  const raw: f32 = WIN_SNAP_W[kind];
  return (raw > 0 ? raw : 0) * 0.5;
}

export function winHeight(kind: number): f32 {
  const raw: f32 = WIN_SNAP_H[kind];
  return (raw > 0 ? raw : 0) * 0.5;
}

export function winLeft(kind: number): f32 {
  const rawW: f32 = WIN_SNAP_W[kind];
  const wClamped: f32 = rawW > 0 ? rawW : 0;
  const x: f32 = WIN_SNAP_X[kind];
  return (640 + x - wClamped * 0.5) * 0.5;
}

export function winTop(kind: number): f32 {
  const rawH: f32 = WIN_SNAP_H[kind];
  const hClamped: f32 = rawH > 0 ? rawH : 0;
  const y: f32 = WIN_SNAP_Y[kind];
  return (360 + y - hClamped * 0.5) * 0.5;
}

export function winOpacity(kind: number): f32 {
  const op: f32 = WIN_SNAP_OP[kind];
  return op < 0 ? 0 : op > 1 ? 1 : op;
}

export function formatPctStep(v: number): string {
  if (v === 100) return "100";
  if (v === 80) return "80";
  if (v === 60) return "60";
  if (v === 40) return "40";
  if (v === 20) return "20";
  if (v === 0) return "0";
  return "" + v;
}

// ---------------------------------------------------------------------------
// 2. Spring Math, Tone Feedback, and Elm Port Emitter
// ---------------------------------------------------------------------------

function springStepPos(x: f32, v: f32, target: f32, k: f32, d: f32, dt: f32): f32 {
  const disp: f32 = x - target;
  const absDisp: f32 = disp < 0 ? -disp : disp;
  const absV: f32 = v < 0 ? -v : v;
  if (absDisp < 0.5 && absV < 2.0) {
    return target;
  }
  const force: f32 = -k * disp - d * v;
  const nv: f32 = v + force * dt;
  return x + nv * dt;
}

function springStepVel(x: f32, v: f32, target: f32, k: f32, d: f32, dt: f32): f32 {
  const disp: f32 = x - target;
  const absDisp: f32 = disp < 0 ? -disp : disp;
  const absV: f32 = v < 0 ? -v : v;
  if (absDisp < 0.5 && absV < 2.0) {
    return 0;
  }
  const force: f32 = -k * disp - d * v;
  return v + force * dt;
}

function approachTween(cur: f32, target: f32, step: f32): f32 {
  const diff: f32 = target - cur;
  const absDiff: f32 = diff < 0 ? -diff : diff;
  if (absDiff <= step) {
    return target;
  }
  return diff > 0 ? cur + step : cur - step;
}

const PROGRESSION = [60, 67, 69, 64, 65, 60, 65, 67];
const SCALE = [60, 62, 64, 65, 67, 69, 71];
let progressionCalls: number = 0;
let randomSeed: number = 2025;

export function nextTone(): void {
  halPlayNote(PROGRESSION[progressionCalls % 8] + 24);
  progressionCalls = progressionCalls + 1;
}

export function randomTone(): void {
  randomSeed = (randomSeed * 1103 + 12345) & 0xffff;
  halPlayNote(SCALE[((randomSeed >> 4) | 0) % 7] + 24);
}

let panelEmitter: ((v: number) => void) | null = null;
function emitPanelInvalidate(): void {
  if (panelEmitter !== null) {
    panelEmitter(1);
  }
}

function subscribePanelInvalidate(emit: (v: number) => void): () => void {
  panelEmitter = emit;
  return () => {
    panelEmitter = null;
  };
}

// ---------------------------------------------------------------------------
// 3. Stacked Spring Toasts
// ---------------------------------------------------------------------------

export interface ToastItem {
  id: number;
  text: string;
  state: number;
  depth: number;
  y: f32;
  vy: f32;
  ty: f32;
  w: f32;
  vw: f32;
  tw: f32;
  shownMs: number;
}

export let activeToasts: ToastItem[] = [];
const toastQueue: string[] = [];
let nextToastId: number = 1;

export function popToast(text: string): void {
  if (toastQueue.length < 5) {
    toastQueue.push(text);
    emitPanelInvalidate();
  }
}

export function dismissToast(id: number): void {
  let changed = false;
  const next: ToastItem[] = [];
  for (let i = 0; i < activeToasts.length; i = i + 1) {
    const t = activeToasts[i];
    if (t.id === id && t.state !== STATE_CLOSING) {
      next.push({ ...t, state: STATE_CLOSING, ty: -100, tw: 320 });
      changed = true;
    } else {
      next.push(t);
    }
  }
  if (changed) {
    activeToasts = next;
    emitPanelInvalidate();
  }
}

export function toastLeft(t: Focus<ToastItem>): f32 {
  return (364 - t.w * 0.5) * 0.5;
}

export function toastTop(t: Focus<ToastItem>): f32 {
  return t.y * 0.5;
}

export function toastWidth(t: Focus<ToastItem>): f32 {
  return t.w * 0.5;
}

function stepToasts(dtSec: f32): void {
  if (toastQueue.length === 0 && activeToasts.length === 0) {
    return;
  }
  let working: ToastItem[] = activeToasts.slice();
  if (toastQueue.length > 0) {
    const text = toastQueue.shift()!;
    for (let i = 0; i < working.length; i = i + 1) {
      const open = working[i];
      if (open.state === STATE_OPENING || open.state === STATE_OPENED) {
        const depth = open.depth + 1;
        working[i] = {
          ...open,
          depth: depth,
          ty: 16 + depth * (12 - depth * 2),
          tw: 640 - depth * 40,
        };
      }
    }
    if (working.length >= 3) {
      working = working.slice(1);
    }
    working.push({
      id: nextToastId,
      text: text,
      state: STATE_OPENING,
      depth: 0,
      y: -100,
      vy: 0,
      ty: 16,
      w: 320,
      vw: 0,
      tw: 640,
      shownMs: 0,
    });
    nextToastId = nextToastId + 1;
  }

  const dtMs = dtSec * 1000;
  const kept: ToastItem[] = [];
  for (let i = 0; i < working.length; i = i + 1) {
    const t = working[i];
    const ny = springStepPos(t.y, t.vy, t.ty, 180, 20, dtSec);
    const nvy = springStepVel(t.y, t.vy, t.ty, 180, 20, dtSec);
    const nw = springStepPos(t.w, t.vw, t.tw, 180, 20, dtSec);
    const nvw = springStepVel(t.w, t.vw, t.tw, 180, 20, dtSec);
    let st = t.state;
    let shown = t.shownMs;
    let ty = t.ty;
    let tw = t.tw;
    if (ny === ty && nvy === 0 && nw === tw && nvw === 0) {
      if (st === STATE_OPENING) st = STATE_OPENED;
      else if (st === STATE_CLOSING) st = STATE_CLOSED;
    }
    if (st === STATE_CLOSED) {
      continue;
    }
    if (st === STATE_OPENED) {
      shown = shown + dtMs;
      if (shown >= 1600) {
        st = STATE_CLOSING;
        ty = -100;
        tw = 320;
      }
    }
    kept.push({ ...t, state: st, y: ny, vy: nvy, ty: ty, w: nw, vw: nvw, tw: tw, shownMs: shown });
  }
  activeToasts = kept;
}

// ---------------------------------------------------------------------------
// 4. Launcher Formatted Text Caches & Window Open/Close Reducers
// ---------------------------------------------------------------------------

export let timeText: string = "..";
export let dateText: string = "..";
export let voltageText: string = "..";
export let currentText: string = "..";
export let cpuText: string = "..";
export let accelXText: string = "..";
export let accelYText: string = "..";
export let accelZText: string = "..";
export let panelName: string = "LCD IC: ST7123";

let startupSoundPlayed: boolean = false;
let lastUsbA: boolean = false;
let lastHeadphone: boolean = false;
let lastClockKey: number = -1;
let lastDateKey: number = -1;
let lastCpuTemp: number = -9999;
let lastVoltageCents: number = -999999;
let lastCurrentCents: number = -999999;
let lastAxTenths: number = -999999;
let lastAyTenths: number = -999999;
let lastAzTenths: number = -999999;

function clampNum(v: number, lo: number, hi: number): number {
  return v < lo ? lo : v > hi ? hi : v;
}

function refreshClockAndCpuText(): void {
  const clockKey = devRtcHour * 3600 + devRtcMinute * 60 + devRtcSecond;
  if (clockKey !== lastClockKey) {
    lastClockKey = clockKey;
    timeText = `${devRtcHour}:${padTwo(devRtcMinute)}:${padTwo(devRtcSecond)}`;
  }
  const dateKey = devRtcYear * 10000 + devRtcMonth * 100 + devRtcDay;
  if (dateKey !== lastDateKey) {
    lastDateKey = dateKey;
    dateText = `${devRtcYear}/${devRtcMonth}/${devRtcDay}`;
  }
  if (devCpuTemp !== lastCpuTemp) {
    lastCpuTemp = devCpuTemp;
    cpuText = `${devCpuTemp}`;
  }
}

function refreshPowerAndImuTargets(h: HudState): HudState {
  let textChanged = false;
  const vCents = Math.round(devBusVoltage * 100);
  if (vCents !== lastVoltageCents) {
    lastVoltageCents = vCents;
    voltageText = `${formatFixed2(devBusVoltage)}V`;
    textChanged = true;
  }
  const cCents = Math.round(devShuntCurrent * 100);
  if (cCents !== lastCurrentCents) {
    lastCurrentCents = cCents;
    currentText = `${formatFixed2(devShuntCurrent)}A`;
    textChanged = true;
  }
  const axTenths = Math.round(devAccelX * 10);
  if (axTenths !== lastAxTenths) {
    lastAxTenths = axTenths;
    accelXText = `X:${formatFixed1(devAccelX)}`;
    textChanged = true;
  }
  const ayTenths = Math.round(devAccelY * 10);
  if (ayTenths !== lastAyTenths) {
    lastAyTenths = ayTenths;
    accelYText = `Y:${formatFixed1(devAccelY)}`;
    textChanged = true;
  }
  const azTenths = Math.round(devAccelZ * 10);
  if (azTenths !== lastAzTenths) {
    lastAzTenths = azTenths;
    accelZText = `Z:${formatFixed1(devAccelZ)}`;
    textChanged = true;
  }

  const ax: f32 = devAccelX;
  const ay: f32 = devAccelY;
  const az: f32 = devAccelZ;
  const gx: f32 = devGyroX;
  const gy: f32 = devGyroY;
  const gz: f32 = devGyroZ;
  const txRaw: f32 = Math.round(ax * 50.0);
  const tyRaw: f32 = Math.round(ay * 50.0);
  const tx: f32 = txRaw < -50 ? -50 : txRaw > 50 ? 50 : txRaw;
  const ty: f32 = tyRaw < -50 ? -50 : tyRaw > 50 ? 50 : tyRaw;

  const absGx: f32 = gx < 0 ? -gx : gx;
  const absGy: f32 = gy < 0 ? -gy : gy;
  const absGz: f32 = gz < 0 ? -gz : gz;
  const absAx: f32 = ax < 0 ? -ax : ax;
  const absAy: f32 = ay < 0 ? -ay : ay;
  const absAz: f32 = az < 0 ? -az : az;
  const maxG: f32 = Math.max(Math.max(absGx, absGy), absGz);
  const maxA: f32 = Math.max(Math.max(absAx, absAy), absAz);
  const score: f32 = Math.max(maxG, maxA) * 10.0;
  let tSize: f32 = 22.0;
  if (score >= 20.0) {
    tSize = 58.0;
  } else if (score > 10.0) {
    tSize = 22.0 + ((score - 10.0) * 36.0) / 10.0;
  }

  const chg = devShuntCurrent >= 0;
  if (
    !textChanged &&
    h.charging === chg &&
    h.dotTx === tx &&
    h.dotTy === ty &&
    h.dotTSize === tSize
  ) {
    return h;
  }

  return {
    ...h,
    charging: chg,
    dotTx: tx,
    dotTy: ty,
    dotTSize: tSize,
  };
}

function syncSwitchesIntoHud(h: HudState): HudState {
  let pluggedChanged = false;
  if (lastUsbA !== devUsbA) {
    lastUsbA = devUsbA;
    popToast(devUsbA ? "USB-A connected" : "USB-A disconnected");
    halPlayPlugSound(devUsbA);
    pluggedChanged = true;
  }
  if (lastHeadphone !== devHeadphone) {
    lastHeadphone = devHeadphone;
    popToast(devHeadphone ? "Headphone connected" : "Headphone disconnected");
    halPlayPlugSound(devHeadphone);
    pluggedChanged = true;
  }
  if (
    !pluggedChanged &&
    h.chgOn === devChargeEnabled &&
    h.qcOn === devQuickChargeEnabled &&
    h.ext5vOn === devExt5vEnabled &&
    h.usbA5vOn === devUsbA5vEnabled &&
    h.antExt === devExtAntennaEnabled &&
    h.usbC === devUsbC &&
    h.usbA === devUsbA &&
    h.hp === devHeadphone
  ) {
    return h;
  }
  return {
    ...h,
    chgOn: devChargeEnabled,
    qcOn: devQuickChargeEnabled,
    ext5vOn: devExt5vEnabled,
    usbA5vOn: devUsbA5vEnabled,
    antExt: devExtAntennaEnabled,
    usbC: devUsbC,
    usbA: devUsbA,
    hp: devHeadphone,
  };
}

function enterLauncherHud(h: HudState): HudState {
  lastUsbA = devUsbA;
  lastHeadphone = devHeadphone;
  panelName = `LCD IC: ${devPanelIc}`;
  refreshClockAndCpuText();
  const h1 = refreshPowerAndImuTargets({
    ...h,
    screen: 1,
    bri: devBacklight,
    vol: devSpeakerVolume,
  });
  return syncSwitchesIntoHud(h1);
}

function computeWinMasks(wins: readonly WinBox[], h: HudState): HudState {
  let active = 0;
  let open = 0;
  let vis = 0;
  for (let k = 0; k < wins.length; k = k + 1) {
    const st = wins[k].state;
    const bit = 1 << k;
    if (st === STATE_OPENING || st === STATE_CLOSING) active = active | bit;
    if (st === STATE_OPENING || st === STATE_OPENED) open = open | bit;
    if (st !== STATE_CLOSED) vis = vis | bit;
  }
  return { ...h, activeWinMask: active, openWinMask: open, visibleWinMask: vis };
}

function openSingleWin(wins: WinBox[], kind: number): WinBox[] {
  const cur = wins[kind];
  const next: WinBox = {
    ...cur,
    state: STATE_OPENING,
    x: CLOSED_X[kind],
    vx: 0,
    tx: OPEN_X[kind],
    y: CLOSED_Y[kind],
    vy: 0,
    ty: OPEN_Y[kind],
    w: CLOSED_W[kind],
    vw: 0,
    tw: OPEN_W[kind],
    h: CLOSED_H[kind],
    vh: 0,
    th: OPEN_H[kind],
    op: 1,
    opFrom: 1,
    opElapsed: 0,
  };
  return wins.with(kind, next);
}

function closeSingleWin(wins: WinBox[], kind: number): WinBox[] {
  const cur = wins[kind];
  if (cur.state === STATE_CLOSED || cur.state === STATE_CLOSING) {
    return wins;
  }
  const next: WinBox = {
    ...cur,
    state: STATE_CLOSING,
    tx: CLOSED_X[kind],
    ty: CLOSED_Y[kind],
    tw: CLOSED_W[kind],
    th: CLOSED_H[kind],
    opFrom: cur.op,
    opElapsed: 0,
  };
  return wins.with(kind, next);
}

function stepSingleWinBox(w: WinBox, dt: f32): WinBox {
  if (w.state !== STATE_OPENING && w.state !== STATE_CLOSING) {
    return w;
  }
  const nx = springStepPos(w.x, w.vx, w.tx, 160, 22, dt);
  const nvx = springStepVel(w.x, w.vx, w.tx, 160, 22, dt);
  const ny = springStepPos(w.y, w.vy, w.ty, 160, 22, dt);
  const nvy = springStepVel(w.y, w.vy, w.ty, 160, 22, dt);
  const nw = springStepPos(w.w, w.vw, w.tw, 160, 22, dt);
  const nvw = springStepVel(w.w, w.vw, w.tw, 160, 22, dt);
  const nh = springStepPos(w.h, w.vh, w.th, 160, 22, dt);
  const nvh = springStepVel(w.h, w.vh, w.th, 160, 22, dt);

  const nel: f32 = w.opElapsed + dt;
  let nop: f32 = w.op;
  if (w.state === STATE_OPENING) {
    nop = 1;
  } else {
    nop = nel < 0.8 ? w.opFrom * (1 - nel / 0.8) : 0;
  }

  let st = w.state;
  const settled =
    nx === w.tx && nvx === 0 && ny === w.ty && nvy === 0 && nw === w.tw && nvw === 0 && nh === w.th && nvh === 0;
  const opDone = st === STATE_OPENING || nel >= 0.8;
  if (settled && opDone) {
    st = st === STATE_OPENING ? STATE_OPENED : STATE_CLOSED;
    if (st === STATE_OPENED) {
      onWindowFinishedOpening(w);
    }
  }

  return {
    ...w,
    state: st,
    x: nx,
    vx: nvx,
    y: ny,
    vy: nvy,
    w: nw,
    vw: nvw,
    h: nh,
    vh: nvh,
    op: nop,
    opElapsed: nel,
  };
}

function onWindowFinishedOpening(_w: WinBox): void {
  // Checked per-window in `stepMotionPure` below
}

// ---------------------------------------------------------------------------
// 5. Pure Composable FBIP Elm Transitions (`defineTx`)
// ---------------------------------------------------------------------------

export const skipStartupTx = defineTx((d: Draft<Tab5State>) => {
  if (d.hud.screen !== 0) return d as Tab5State;
  return { ...d, hud: enterLauncherHud(d.hud) } as Tab5State;
});

function stepStartupPure(s: Tab5State, dtSec: number): Tab5State {
  const h = s.hud;
  if (h.screen !== 0) return s;
  const dt: f32 = dtSec > 0 ? dtSec : 0.0333333;
  const elapsed = h.startupElapsedMs + dt * 1000;
  if (h.startupPhase === 0) {
    if (elapsed >= 400) {
      return { ...s, hud: { ...h, startupPhase: 1, startupElapsedMs: elapsed } };
    }
    return { ...s, hud: { ...h, startupElapsedMs: elapsed } };
  }
  if (h.startupPhase === 1) {
    const ny = springStepPos(h.tabY, h.tabVy, 309, 180, 24, dt);
    const nvy = springStepVel(h.tabY, h.tabVy, 309, 180, 24, dt);
    const nf = approachTween(h.tabFade, 1, dt / 0.6);
    const nextPh = ny === 309 && nvy === 0 ? 2 : 1;
    return {
      ...s,
      hud: { ...h, startupPhase: nextPh, startupElapsedMs: elapsed, tabY: ny, tabVy: nvy, tabFade: nf },
    };
  }
  if (h.startupPhase === 2) {
    const nx = springStepPos(h.logo5X, h.logo5Vx, 82, 220, 26, dt);
    const nvx = springStepVel(h.logo5X, h.logo5Vx, 82, 220, 26, dt);
    if (!startupSoundPlayed && nx < 90) {
      halSetVolume(80);
      halPlayStartupSound();
      startupSoundPlayed = true;
    }
    const done = nx === 82 && nvx === 0;
    return {
      ...s,
      hud: {
        ...h,
        startupPhase: done ? 3 : 2,
        startupElapsedMs: done ? 0 : elapsed,
        logo5X: nx,
        logo5Vx: nvx,
      },
    };
  }
  if (elapsed >= 1000) {
    halSetVolume(60);
    return { ...s, hud: enterLauncherHud(h) };
  }
  return { ...s, hud: { ...h, startupElapsedMs: elapsed } };
}

export const stepStartupTx = defineTx((d: Draft<Tab5State>, dtSec: number) => {
  return stepStartupPure(d as Tab5State, dtSec);
});

function stepMotionPure(s: Tab5State, dtSec: number): Tab5State {
  const dt: f32 = dtSec > 0 ? dtSec : 0.0333333;
  let wins: WinBox[] = s.windows;
  const prevRtc = wins[WIN_RTC].state;
  const prevCam = wins[WIN_CAMERA].state;
  const prevExt = wins[WIN_EXT_PORT].state;

  if (s.hud.activeWinMask !== 0) {
    for (let k = 0; k < wins.length; k = k + 1) {
      if ((s.hud.activeWinMask & (1 << k)) !== 0) {
        wins = wins.with(k, stepSingleWinBox(wins[k], dt));
      }
    }
  }
  bindViewWindowsSnapshot(wins);

  if (prevRtc !== STATE_OPENED && wins[WIN_RTC].state === STATE_OPENED) {
    yearBase = devRtcYear + 10;
    syncCalendarMonth(devRtcYear, devRtcMonth);
    selectedYear = devRtcYear;
    selectedMonth = devRtcMonth;
    selectedDay = devRtcDay;
    rollerHour = devRtcHour;
    rollerMinute = devRtcMinute;
    rollerSecond = devRtcSecond;
    rtcReady = true;
  }
  if (prevCam !== STATE_OPENED && wins[WIN_CAMERA].state === STATE_OPENED && !cameraClosing && !cameraStarted) {
    halSetCameraWanted(true);
    cameraStarted = true;
    cameraVisible = true;
  }
  if (prevExt !== STATE_OPENED && wins[WIN_EXT_PORT].state === STATE_OPENED) {
    halSetGpioTest(true);
    extPortHigh.fill(0);
    mbusHigh.fill(0);
    gpioReady = true;
  }
  if (cameraClosing && !devCameraCapturing) {
    cameraClosing = false;
    cameraStarted = false;
    cameraMessage = "Camera Closed";
    wins = closeSingleWin(wins, WIN_CAMERA);
    bindViewWindowsSnapshot(wins);
  }

  stepToasts(dt);

  const h = s.hud;
  const nbShift = approachTween(h.briShift, 0, dt * 40);
  const nvShift = approachTween(h.volShift, 0, dt * 40);
  const ndx = approachTween(h.dotX, h.dotTx, dt * 400);
  const ndy = approachTween(h.dotY, h.dotTy, dt * 400);
  const nds = approachTween(h.dotSize, h.dotTSize, dt * 120);
  const nextHud = computeWinMasks(wins, {
    ...h,
    briShift: nbShift,
    volShift: nvShift,
    dotX: ndx,
    dotY: ndy,
    dotSize: nds,
    tick: (h.tick + 1) & 0x3fffffff,
  });
  return { ...s, hud: nextHud, windows: wins };
}

export const stepTab5MotionTx = defineTx((d: Draft<Tab5State>, dtSec: number) => {
  return stepMotionPure(d as Tab5State, dtSec);
});

export const syncClockAndCpuTx = defineTx((d: Draft<Tab5State>, _now: number) => {
  const prevTime = timeText;
  const prevDate = dateText;
  const prevCpu = cpuText;
  refreshClockAndCpuText();
  if (timeText !== prevTime || dateText !== prevDate || cpuText !== prevCpu) {
    d.hud.tick = (d.hud.tick + 1) & 0x3fffffff;
  }
});

export const syncPowerAndImuTx = defineTx((d: Draft<Tab5State>, _now: number) => {
  const s = d as Tab5State;
  const nextHud = refreshPowerAndImuTargets(s.hud);
  if (nextHud === s.hud) return s;
  return { ...s, hud: nextHud };
});

export const syncSwitchesTx = defineTx((d: Draft<Tab5State>, _now: number) => {
  const s = d as Tab5State;
  const nextHud = syncSwitchesIntoHud(s.hud);
  if (nextHud === s.hud) return s;
  return { ...s, hud: nextHud };
});

export const bumpUiTickTx = defineTx((d: Draft<Tab5State>, _v: number) => {
  d.hud.tick = (d.hud.tick + 1) & 0x3fffffff;
});

export const brightnessUpTx = defineTx((d: Draft<Tab5State>, fx: Fx) => {
  d.hud.briShift = -8;
  if (d.hud.bri >= 100) {
    fx.run(() => halPlayNote(96));
    return;
  }
  const next = clampNum(d.hud.bri + 20, 0, 100);
  d.hud.bri = next;
  fx.run(() => {
    halPlayNote(88);
    halSetBacklight(next);
  });
});

export const brightnessDownTx = defineTx((d: Draft<Tab5State>, fx: Fx) => {
  d.hud.briShift = 8;
  if (d.hud.bri <= 20) {
    fx.run(() => halPlayNote(76));
    return;
  }
  const next = clampNum(d.hud.bri - 20, 20, 100);
  d.hud.bri = next;
  fx.run(() => {
    halPlayNote(84);
    halSetBacklight(next);
  });
});

export const volumeUpTx = defineTx((d: Draft<Tab5State>, fx: Fx) => {
  d.hud.volShift = -8;
  if (d.hud.vol >= 100) {
    fx.run(() => halPlayNote(96));
    return;
  }
  const next = clampNum(d.hud.vol + 20, 0, 100);
  d.hud.vol = next;
  fx.run(() => {
    halSetVolume(next);
    halPlayNote(88);
  });
});

export const volumeDownTx = defineTx((d: Draft<Tab5State>, fx: Fx) => {
  d.hud.volShift = 8;
  if (d.hud.vol <= 0) {
    return;
  }
  const next = clampNum(d.hud.vol - 20, 0, 100);
  d.hud.vol = next;
  fx.run(() => {
    halPlayNote(84);
    halSetVolume(next);
  });
});

export const toggleChargeTx = defineTx((d: Draft<Tab5State>) => {
  randomTone();
  halSetCharge(!devChargeEnabled);
  popToast(devChargeEnabled ? "Battery charging enabled" : "Battery charging disabled");
  const s = d as Tab5State;
  return { ...s, hud: syncSwitchesIntoHud(s.hud) };
});

export const toggleQuickChargeTx = defineTx((d: Draft<Tab5State>) => {
  randomTone();
  halSetQuickCharge(!devQuickChargeEnabled);
  popToast(devQuickChargeEnabled ? "QC charging enabled" : "QC charging disabled");
  const s = d as Tab5State;
  return { ...s, hud: syncSwitchesIntoHud(s.hud) };
});

export const toggleExt5vTx = defineTx((d: Draft<Tab5State>) => {
  randomTone();
  halSetExt5v(!devExt5vEnabled);
  popToast(devExt5vEnabled ? " EXT 5V enabled" : "EXT 5V disabled");
  const s = d as Tab5State;
  return { ...s, hud: syncSwitchesIntoHud(s.hud) };
});

export const toggleUsbA5vTx = defineTx((d: Draft<Tab5State>) => {
  randomTone();
  halSetUsbA5v(!devUsbA5vEnabled);
  popToast(devUsbA5vEnabled ? "USB-A 5V enabled" : "USB-A 5V disabled");
  const s = d as Tab5State;
  return { ...s, hud: syncSwitchesIntoHud(s.hud) };
});

export const toggleAntennaTx = defineTx((d: Draft<Tab5State>) => {
  randomTone();
  halSetExtAntenna(!devExtAntennaEnabled);
  popToast(devExtAntennaEnabled ? "Switched to external antenna" : "Switched to internal antenna");
  const s = d as Tab5State;
  let wins = s.windows;
  if (wins[WIN_WIFI].state === STATE_CLOSED) {
    wins = openSingleWin(wins, WIN_WIFI);
    bindViewWindowsSnapshot(wins);
  }
  const nextHud = computeWinMasks(wins, syncSwitchesIntoHud(s.hud));
  return { ...s, hud: nextHud, windows: wins };
});

export const showWifiInfoTx = defineTx((d: Draft<Tab5State>) => {
  randomTone();
  const s = d as Tab5State;
  if (s.windows[WIN_WIFI].state !== STATE_CLOSED) return s;
  const wins = openSingleWin(s.windows, WIN_WIFI);
  bindViewWindowsSnapshot(wins);
  return { ...s, hud: computeWinMasks(wins, s.hud), windows: wins };
});

export const openPanelTx = defineTx((d: Draft<Tab5State>, kind: number) => {
  nextTone();
  onWindowOpeningSideEffect(kind);
  const s = d as Tab5State;
  let wins = openSingleWin(s.windows, kind);
  if (kind === WIN_EXT_PORT) {
    wins = openSingleWin(wins, WIN_MBUS);
  }
  bindViewWindowsSnapshot(wins);
  return { ...s, hud: computeWinMasks(wins, s.hud), windows: wins };
});

export const dismissWindowTx = defineTx((d: Draft<Tab5State>, kind: number) => {
  const s = d as Tab5State;
  const st = s.windows[kind].state;
  if (st !== STATE_OPENING && st !== STATE_OPENED) {
    return s;
  }
  if (kind === WIN_CAMERA && cameraStarted) {
    if (!cameraClosing) {
      cameraClosing = true;
      cameraVisible = false;
      cameraMessage = "Closing Camera ...";
      halSetCameraWanted(false);
    }
    return { ...s, hud: { ...s.hud, tick: (s.hud.tick + 1) & 0x3fffffff } };
  }
  onWindowClosingSideEffect(kind);
  let wins = closeSingleWin(s.windows, kind);
  if (kind === WIN_EXT_PORT) {
    wins = closeSingleWin(wins, WIN_MBUS);
  }
  bindViewWindowsSnapshot(wins);
  return { ...s, hud: computeWinMasks(wins, s.hud), windows: wins };
});

export const sleepTouchTx = defineTx((d: Draft<Tab5State>) => {
  halRequestPower(2);
  const s = d as Tab5State;
  const wins = closeSingleWin(s.windows, WIN_SLEEP_TOUCH);
  bindViewWindowsSnapshot(wins);
  return { ...s, hud: computeWinMasks(wins, s.hud), windows: wins };
});

export const stepPowerCountdownTx = defineTx((d: Draft<Tab5State>, _now: number) => {
  countdown = countdown - 1;
  if (countdown < 0) {
    halRequestPower(1);
  }
  d.hud.tick = (d.hud.tick + 1) & 0x3fffffff;
});

export const stepWindowPeripheralsTx = defineTx((d: Draft<Tab5State>, _dt: number) => {
  pollWindowPeripherals();
  d.hud.tick = (d.hud.tick + 1) & 0x3fffffff;
});

// ---------------------------------------------------------------------------
// 6. Declarative Subscriptions (`tab5Subscriptions`) — Zero Idle Polling!
// ---------------------------------------------------------------------------

export function tab5Subscriptions(s: Focus<Tab5State>, sub: SubBuilder): void {
  sub.listen<number>("panel-ui", subscribePanelInvalidate, bindTx(s, bumpUiTickTx));

  if (s.hud.screen === 0) {
    sub.onFrame("startup", bindTx(s, stepStartupTx));
    return;
  }

  sub.interval("clock", 1000, bindTx(s, syncClockAndCpuTx));
  sub.interval("power", 100, bindTx(s, syncPowerAndImuTx));
  sub.interval("switches", 200, bindTx(s, syncSwitchesTx));

  const needsMotion =
    s.hud.activeWinMask !== 0 ||
    cameraClosing ||
    toastQueue.length > 0 ||
    activeToasts.length > 0 ||
    s.hud.briShift !== 0 ||
    s.hud.volShift !== 0 ||
    s.hud.dotX !== s.hud.dotTx ||
    s.hud.dotY !== s.hud.dotTy ||
    s.hud.dotSize !== s.hud.dotTSize;
  if (needsMotion) {
    sub.onFrame("motion", bindTx(s, stepTab5MotionTx));
  }

  if ((s.hud.openWinMask & (1 << WIN_POWER_OFF)) !== 0) {
    sub.interval("pwr-cd", 1000, bindTx(s, stepPowerCountdownTx));
  }

  const periphMask =
    (1 << WIN_MIC) | (1 << WIN_HEADPHONE) | (1 << WIN_MUSIC) | (1 << WIN_SD) | (1 << WIN_I2C) | (1 << WIN_COM);
  if ((s.hud.visibleWinMask & periphMask) !== 0) {
    sub.onFrame("periph", bindTx(s, stepWindowPeripheralsTx));
  }
}

// ---------------------------------------------------------------------------
// 7. Panel Sub-Window Buffers & Event Helpers
// ---------------------------------------------------------------------------

export const CALENDAR_INDICES: number[] = [];
for (let i = 0; i < 42; i = i + 1) CALENDAR_INDICES.push(i);

export const YEAR_INDICES: number[] = [];
for (let i = 0; i < 26; i = i + 1) YEAR_INDICES.push(i);

export const MONTH_INDICES: number[] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];

export const calendarDays = new Int32Array(42);
export const calendarCurrent = new Int32Array(42);
export let rtcReady: boolean = false;
export let calendarYear: number = 2025;
export let calendarMonth: number = 6;
export let monthName: string = "June";
export let yearBase: number = 2035;
export let selectedYear: number = 2025;
export let selectedMonth: number = 6;
export let selectedDay: number = 18;
export let rollerHour: number = 9;
export let rollerMinute: number = 41;
export let rollerSecond: number = 0;
export let dropdown: number = 0;
let rollerDragStartVal: number = 0;

function syncCalendarMonth(year: number, month: number): void {
  calendarYear = year;
  calendarMonth = month;
  monthName = TAB5_MONTH_NAMES[month - 1];
  fillMonthGrid(year, month, calendarDays, calendarCurrent);
}

export function pickDay(cellIdx: number): void {
  if (cellIdx < 0 || cellIdx >= 42) return;
  const day = calendarDays[cellIdx];
  let year = calendarYear;
  let month = calendarMonth;
  if (calendarCurrent[cellIdx] === 0) {
    month = cellIdx < 7 ? month - 1 : month + 1;
    if (month < 1) {
      month = 12;
      year = year - 1;
    } else if (month > 12) {
      month = 1;
      year = year + 1;
    }
    syncCalendarMonth(year, month);
  }
  selectedYear = year;
  selectedMonth = month;
  selectedDay = day;
  emitPanelInvalidate();
}

export function toggleDropdown(which: number): void {
  dropdown = dropdown === which ? 0 : which;
  emitPanelInvalidate();
}

export function pickYearAt(idx: number): void {
  dropdown = 0;
  syncCalendarMonth(yearBase - idx, calendarMonth);
  emitPanelInvalidate();
}

export function pickMonthAt(idx: number): void {
  dropdown = 0;
  syncCalendarMonth(calendarYear, idx + 1);
  emitPanelInvalidate();
}

export function panHourRoller(ev: GestureEvent): void {
  if (ev.phase === "start") {
    rollerDragStartVal = rollerHour;
  } else {
    const steps = Math.round(-ev.dy / 22);
    rollerHour = (((rollerDragStartVal + steps) % 24) + 24) % 24;
    emitPanelInvalidate();
  }
}

export function panMinuteRoller(ev: GestureEvent): void {
  if (ev.phase === "start") {
    rollerDragStartVal = rollerMinute;
  } else {
    const steps = Math.round(-ev.dy / 22);
    rollerMinute = (((rollerDragStartVal + steps) % 60) + 60) % 60;
    emitPanelInvalidate();
  }
}

export function panSecondRoller(ev: GestureEvent): void {
  if (ev.phase === "start") {
    rollerDragStartVal = rollerSecond;
  } else {
    const steps = Math.round(-ev.dy / 22);
    rollerSecond = (((rollerDragStartVal + steps) % 60) + 60) % 60;
    emitPanelInvalidate();
  }
}

export function stepHourRoller(): void {
  rollerHour = (rollerHour + 1) % 24;
  emitPanelInvalidate();
}

export function stepMinuteRoller(): void {
  rollerMinute = (rollerMinute + 1) % 60;
  emitPanelInvalidate();
}

export function stepSecondRoller(): void {
  rollerSecond = (rollerSecond + 1) % 60;
  emitPanelInvalidate();
}

export function applyRtc(): void {
  const maxD = getDaysInMonth(selectedYear, selectedMonth);
  const day = clampNum(selectedDay, 1, maxD);
  popToast(
    `Set RTC time to ${selectedYear}/${selectedMonth}/${day} ${rollerHour}:${padTwo(rollerMinute)}:${padTwo(rollerSecond)}`
  );
  halSetRtc(selectedYear, selectedMonth, day, rollerHour, rollerMinute, rollerSecond);
}

export let countdown: number = 15;

export function powerOff(): void {
  halRequestPower(1);
}

export function sleepShake(): void {
  halRequestPower(3);
}

export function sleepRtc(): void {
  halRequestPower(4);
}

export let cameraMessage: string = "Opening Camera ...";
export let cameraVisible: boolean = false;
export let cameraFullscreen: boolean = false;
let cameraStarted: boolean = false;
let cameraClosing: boolean = false;

export function toggleCameraSize(): void {
  cameraFullscreen = !cameraFullscreen;
  emitPanelInvalidate();
}

export const CHART_INDICES: number[] = [];
for (let i = 0; i < 60; i = i + 1) CHART_INDICES.push(i);

export let recordState: number = 0;
export let musicOn: boolean = false;
export let audioTick: number = 0;

export function sampleBarHeight(samples: Int32Array, count: number, idx: number): f32 {
  const srcIdx = count - 60 + idx;
  const raw = srcIdx >= 0 && srcIdx < count ? samples[srcIdx] : 0;
  const clamped = raw < 1 ? 1 : raw > 100 ? 100 : raw;
  const h: f32 = clamped;
  return h * 0.6;
}

export function startDualMicTest(): void {
  if (recordState === 0) {
    halStartRecordTest(1);
    recordState = 1;
    emitPanelInvalidate();
  }
}

export function startHeadphoneTest(): void {
  if (recordState === 0) {
    halStartRecordTest(2);
    recordState = 1;
    emitPanelInvalidate();
  }
}

export function toggleMusic(): void {
  musicOn = !musicOn;
  halSetMusicWanted(musicOn);
  emitPanelInvalidate();
}

export interface SdEntry {
  id: number;
  name: string;
  directory: boolean;
}

export let sdMessage: string = "";
export let sdError: boolean = false;
export let sdEntries: SdEntry[] = [];
let sdScanned: boolean = false;
let sdSeen: number = 0;

export interface I2cLabel {
  address: number;
  text: string;
  left: number;
  top: number;
}

const HEX_CHARS = ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9", "A", "B", "C", "D", "E", "F"];
export let i2cInternal: boolean = true;
export let i2cFound: I2cLabel[] = [];
let i2cSeen: number = 0;

export function scanPortA(): void {
  i2cInternal = false;
  halPlayNote(84);
  i2cFound = [];
  halSetI2cScanBus(devExt5vEnabled ? 2 : 0);
  emitPanelInvalidate();
}

export function scanInternal(): void {
  i2cInternal = true;
  halPlayNote(87);
  i2cFound = [];
  halSetI2cScanBus(1);
  emitPanelInvalidate();
}

export function togglePortAPower(): void {
  halSetExt5v(!devExt5vEnabled);
  halPlayNote(devExt5vEnabled ? 87 : 84);
  popToast(devExt5vEnabled ? " EXT 5V enabled" : "EXT 5V disabled");
  if (!i2cInternal) {
    halSetI2cScanBus(devExt5vEnabled ? 2 : 0);
    i2cFound = [];
  }
  emitPanelInvalidate();
}

export const EXT_PORT_PINS = [49, 50, 0, 1, 54, 53];
export const EXT_PORT_INDICES = [0, 1, 2, 3, 4, 5];
export const MBUS_PINS = [18, 19, 5, 38, 7, 3, 2, 47, 16, 17, 45, 52, 37, 6, 4, 48, 35, 51];
export const MBUS_INDICES = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 15 > 0 ? 10 : 0, 11, 12, 13, 14, 15, 16, 17].slice(0, 18);
for (let i = 0; i < 18; i = i + 1) MBUS_INDICES[i] = i;

export const extPortHigh = new Int32Array(6);
export const mbusHigh = new Int32Array(18);
export let gpioReady: boolean = false;
export let extPortScroll: number = 0;
export let mbusScroll: number = 0;
let scrollStartOffset: number = 0;

export function toggleExtPortAt(idx: number): void {
  const next = extPortHigh[idx] === 0 ? 1 : 0;
  extPortHigh[idx] = next;
  halPlayNote(next !== 0 ? 87 : 84);
  halSetGpioLevel(EXT_PORT_PINS[idx], next !== 0);
  emitPanelInvalidate();
}

export function toggleMbusAt(idx: number): void {
  const next = mbusHigh[idx] === 0 ? 1 : 0;
  mbusHigh[idx] = next;
  halPlayNote(next !== 0 ? 87 : 84);
  halSetGpioLevel(MBUS_PINS[idx], next !== 0);
  emitPanelInvalidate();
}

export function panExtPortScroll(ev: GestureEvent): void {
  if (ev.phase === "start") {
    scrollStartOffset = extPortScroll;
  } else {
    extPortScroll = clampNum(scrollStartOffset + ev.dy, -83, 0);
    emitPanelInvalidate();
  }
}

export function panMbusScroll(ev: GestureEvent): void {
  if (ev.phase === "start") {
    scrollStartOffset = mbusScroll;
  } else {
    mbusScroll = clampNum(scrollStartOffset + ev.dy, -121, 0);
    emitPanelInvalidate();
  }
}

export interface ComLine {
  id: number;
  text: string;
}

export let comLines: ComLine[] = [];
let rs485Seen: number = 0;
let rs485Log: string = "";
let comLineId: number = 0;

function appendComLine(text: string): void {
  const next = comLines.length >= 15 ? comLines.slice(comLines.length - 14) : comLines.slice();
  next.push({ id: comLineId, text: text });
  comLineId = comLineId + 1;
  comLines = next;
}

export function sendHello(): void {
  nextTone();
  appendComLine("<<< Hello M5Stack!");
  halSendRs485("Hello M5Stack!");
  emitPanelInvalidate();
}

function pollWindowPeripherals(): void {
  if (winVisible(WIN_MIC) || winVisible(WIN_HEADPHONE) || winVisible(WIN_MUSIC)) {
    audioTick = (audioTick + 1) & 0x3fffffff;
    recordState = devRecordState;
    musicOn = devMusicPlaying;
  }
  if (winState(WIN_SD) === STATE_OPENED && sdMessage !== "") {
    if (!sdScanned) {
      sdScanned = true;
      sdSeen = devSdScans;
      halRequestSdScan();
    } else if (sdSeen !== devSdScans) {
      sdSeen = devSdScans;
      const parts = devSdList.split("/");
      const parsed: SdEntry[] = [];
      for (let i = 0; i < parts.length && parsed.length < 8; i = i + 1) {
        const name = parts[i];
        if (name.length > 0) {
          const idx = parsed.length;
          parsed.push({
            id: idx,
            name: name,
            directory: idx < devSdDirsLen && devSdDirs[idx] !== 0,
          });
        }
      }
      if (parsed.length === 0) {
        sdMessage = "No files found on SD Card.";
      } else {
        sdEntries = parsed;
        sdMessage = "";
      }
    }
  }
  if (winOpen(WIN_I2C) && i2cSeen !== devI2cScans) {
    i2cSeen = devI2cScans;
    if (!i2cInternal && !devExt5vEnabled) {
      i2cFound = [];
    } else {
      const labels: I2cLabel[] = [];
      for (let i = 0; i < devI2cAddrsLen; i = i + 1) {
        const addr = devI2cAddrs[i] & 0x7f;
        const row = (addr >> 4) & 0x0f;
        const col = addr & 0x0f;
        labels.push({
          address: addr,
          text: `${HEX_CHARS[row]}${HEX_CHARS[col]}`,
          left: (78 + col * 27) * 0.5 - 7,
          top: (136 + row * 27) * 0.5 - 6,
        });
      }
      i2cFound = labels;
    }
  }
  if (winState(WIN_COM) === STATE_OPENED && rs485Seen !== devRs485Chunks) {
    rs485Seen = devRs485Chunks;
    if (devRs485Text !== rs485Log) {
      rs485Log = devRs485Text;
      appendComLine(devRs485Text);
    }
  }
}

function onWindowOpeningSideEffect(kind: number): void {
  if (kind === WIN_RTC) {
    rtcReady = false;
    dropdown = 0;
  } else if (kind === WIN_POWER_OFF) {
    countdown = 15;
  } else if (kind === WIN_CAMERA) {
    cameraStarted = false;
    cameraClosing = false;
    cameraMessage = "Opening Camera ...";
    cameraVisible = false;
    cameraFullscreen = false;
  } else if (kind === WIN_MIC) {
    halSetAudioCapture(1);
  } else if (kind === WIN_HEADPHONE) {
    halSetAudioCapture(2);
  } else if (kind === WIN_MUSIC) {
    halSetAudioCapture(3);
  } else if (kind === WIN_SD) {
    sdScanned = false;
    sdMessage = "Scanning SD Card ...";
    sdError = false;
    sdEntries = [];
  } else if (kind === WIN_I2C) {
    i2cInternal = true;
    i2cFound = [];
    i2cSeen = devI2cScans;
    halSetI2cScanBus(1);
  } else if (kind === WIN_EXT_PORT) {
    gpioReady = false;
    extPortScroll = 0;
    mbusScroll = 0;
  } else if (kind === WIN_COM) {
    halSetRs485Open(true);
    rs485Seen = devRs485Chunks;
    rs485Log = "";
    comLines = [];
  }
}

function onWindowClosingSideEffect(kind: number): void {
  if (kind === WIN_RTC) {
    nextTone();
    dropdown = 0;
  } else if (kind === WIN_POWER_OFF || kind === WIN_SLEEP_TOUCH || kind === WIN_SLEEP_SHAKE) {
    nextTone();
  } else if (kind === WIN_MIC || kind === WIN_HEADPHONE) {
    nextTone();
    halSetAudioCapture(0);
  } else if (kind === WIN_MUSIC) {
    musicOn = false;
    halSetMusicWanted(false);
    halSetAudioCapture(0);
  } else if (kind === WIN_I2C) {
    nextTone();
    halSetI2cScanBus(0);
  } else if (kind === WIN_EXT_PORT) {
    nextTone();
    gpioReady = false;
    halSetGpioTest(false);
  } else if (kind === WIN_COM) {
    nextTone();
    halSetRs485Open(false);
  } else if (kind === WIN_CAMERA || kind === WIN_SD) {
    nextTone();
  }
}
