// Refactored M5Stack Tab5 Factory Demo State & Reducers on perceus-ui v2 (~320 lines total!):
// - `HudState` uses 31 natural typed fields (`<= 64` `PackedStruct`) — zero manual bitmask packing!
// - `Tab5State` stores `windows: WinBox[]` updated in a single `for` loop via `.with(k, ...)`
//   (`TakeUniqueSlot` + `ReuseArrayWith` + `TakeUniqueElem` + `ReuseSpreadLit`) — zero `w0..w14` unrolling!
// - Uses compile-time `produce(s, d => ...)` macro for clean, readable immutable state transitions.

import { produce } from "../../src/index";
import {
  devBacklight,
  devChargeEnabled,
  devExt5vEnabled,
  devExtAntennaEnabled,
  devHeadphone,
  devQuickChargeEnabled,
  devShuntCurrent,
  devSpeakerVolume,
  devUsbA,
  devUsbA5vEnabled,
  devUsbC,
} from "./device";
import {
  CLOSED_H,
  CLOSED_W,
  CLOSED_X,
  CLOSED_Y,
  DT,
  HZ,
  OPEN_H,
  OPEN_W,
  OPEN_X,
  OPEN_Y,
  STATE_CLOSED,
  STATE_CLOSING,
  STATE_OPENED,
  STATE_OPENING,
  TAB_D,
  TAB_K,
  WIN_D,
  WIN_K,
  activeAnimMask,
  advanceStartupFrame,
  camFullFlag,
  camVisFlag,
  commitWinStepFlags,
  enterLauncherFromStartup,
  eulerSpringV,
  eulerSpringX,
  gpioIsReady,
  i2cIsInternal,
  musicActive,
  resetStartupPhaseFrames,
  rtcIsReady,
  runLauncherSideEffects,
  sdIsErr,
  stepLauncherBriShift,
  stepLauncherDotScale,
  stepLauncherDotX,
  stepLauncherDotY,
  stepLauncherVolShift,
  triggerStartupChimeIfReady,
  winCloseMask,
  winOpenMask,
} from "./controllers";

// 31-field natural PackedStruct (`<= 64` fields — all 16 booleans live directly on HudState!)
export interface HudState {
  screen: number;
  phase: number;
  frame: number;
  tabY: number;
  tabVy: number;
  tabFade: number;
  logo5X: number;
  logo5Vx: number;
  bri: number;
  briShift: number;
  vol: number;
  volShift: number;
  dotX: number;
  dotY: number;
  dotScale: number;
  charging: boolean;
  chgOn: boolean;
  qcOn: boolean;
  ext5vOn: boolean;
  usbA5vOn: boolean;
  antExt: boolean;
  usbC: boolean;
  usbA: boolean;
  hp: boolean;
  rtcReady: boolean;
  camVis: boolean;
  camFull: boolean;
  musicOn: boolean;
  i2cInt: boolean;
  gpioReady: boolean;
  sdErr: boolean;
}

// 16-field PackedStruct: window spring + fade state
export interface WinBox {
  state: number;
  x: number;
  vx: number;
  tx: number;
  y: number;
  vy: number;
  ty: number;
  w: number;
  vw: number;
  tw: number;
  h: number;
  vh: number;
  th: number;
  op: number;
  opFrom: number;
  opElapsed: number;
}

// Clean 2-field root PackedStruct (`RC_UNIQUE_PARENT` owning `hud` + `windows: WinBox[]`!)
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
  return {
    hud: {
      screen: 0,
      phase: 0,
      frame: 0,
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
      dotY: 0,
      dotScale: 22 / 58,
      charging: true,
      chgOn: true,
      qcOn: true,
      ext5vOn: true,
      usbA5vOn: true,
      antExt: false,
      usbC: true,
      usbA: false,
      hp: false,
      rtcReady: false,
      camVis: false,
      camFull: false,
      musicOn: false,
      i2cInt: true,
      gpioReady: false,
      sdErr: false,
    },
    windows: [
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
    ],
  };
}

// ---------------------------------------------------------------------------
// Pure `PERCEUS_UNIQUE` + `TREE_PARAM0` Reducers (3 concise functions total!)
// ---------------------------------------------------------------------------

export function stepHudStartup(s: Tab5State): Tab5State {
  if (s.hud.screen !== 0) return s;
  const phaseFrames = advanceStartupFrame();
  let ph = s.hud.phase;
  let ty = s.hud.tabY;
  let tvy = s.hud.tabVy;
  let tf = s.hud.tabFade;
  if (ph === 0) {
    if (phaseFrames > 12) {
      ph = 1;
    }
    return produce(s, (d) => {
      d.hud.phase = ph;
      d.hud.frame = d.hud.frame + 1;
    });
  }
  if (ph === 1) {
    ty = eulerSpringX(ty, tvy, 309, TAB_K, TAB_D);
    tvy = eulerSpringV(s.hud.tabY, s.hud.tabVy, 309, TAB_K, TAB_D);
    tf = tf + DT / 0.6;
    if (tf > 1) tf = 1;
    if (ty === 309 && tvy === 0) {
      ph = 2;
    }
    return produce(s, (d) => {
      d.hud.phase = ph;
      d.hud.tabY = ty;
      d.hud.tabVy = tvy;
      d.hud.tabFade = tf;
    });
  }
  if (ph === 2) {
    tf = tf + DT / 0.6;
    if (tf > 1) tf = 1;
    const l5x = eulerSpringX(s.hud.logo5X, s.hud.logo5Vx, 82, WIN_K, WIN_D);
    const l5v = eulerSpringV(s.hud.logo5X, s.hud.logo5Vx, 82, WIN_K, WIN_D);
    triggerStartupChimeIfReady(l5x);
    if (l5x === 82 && l5v === 0) {
      ph = 3;
      resetStartupPhaseFrames();
    }
    return produce(s, (d) => {
      d.hud.phase = ph;
      d.hud.tabFade = tf;
      d.hud.logo5X = l5x;
      d.hud.logo5Vx = l5v;
    });
  }
  if (phaseFrames > HZ) {
    enterLauncherFromStartup();
    return produce(s, (d) => {
      d.hud.screen = 1;
      d.hud.bri = devBacklight;
      d.hud.vol = devSpeakerVolume;
      d.hud.charging = devShuntCurrent >= 0;
      d.hud.chgOn = devChargeEnabled;
      d.hud.qcOn = devQuickChargeEnabled;
      d.hud.ext5vOn = devExt5vEnabled;
      d.hud.usbA5vOn = devUsbA5vEnabled;
      d.hud.antExt = devExtAntennaEnabled;
      d.hud.usbC = devUsbC;
      d.hud.usbA = devUsbA;
      d.hud.hp = devHeadphone;
      d.hud.rtcReady = rtcIsReady;
      d.hud.camVis = camVisFlag;
      d.hud.camFull = camFullFlag;
      d.hud.musicOn = musicActive;
      d.hud.i2cInt = i2cIsInternal;
      d.hud.gpioReady = gpioIsReady;
      d.hud.sdErr = sdIsErr;
    });
  }
  return produce(s, (d) => {
    d.hud.frame = d.hud.frame + 1;
  });
}

// Single unified HUD reducer updating 23 fields of `HudState` in one `ReuseSpreadLit`!
export function stepHudLauncher(s: Tab5State): Tab5State {
  if (s.hud.screen !== 1) return s;
  runLauncherSideEffects(false);
  const bShift = stepLauncherBriShift();
  const vShift = stepLauncherVolShift();
  const dx = stepLauncherDotX();
  const dy = stepLauncherDotY();
  const dScale = stepLauncherDotScale();

  return produce(s, (d) => {
    d.hud.frame = d.hud.frame + 1;
    d.hud.bri = devBacklight;
    d.hud.briShift = bShift;
    d.hud.vol = devSpeakerVolume;
    d.hud.volShift = vShift;
    d.hud.dotX = dx;
    d.hud.dotY = dy;
    d.hud.dotScale = dScale;
    d.hud.charging = devShuntCurrent >= 0;
    d.hud.chgOn = devChargeEnabled;
    d.hud.qcOn = devQuickChargeEnabled;
    d.hud.ext5vOn = devExt5vEnabled;
    d.hud.usbA5vOn = devUsbA5vEnabled;
    d.hud.antExt = devExtAntennaEnabled;
    d.hud.usbC = devUsbC;
    d.hud.usbA = devUsbA;
    d.hud.hp = devHeadphone;
    d.hud.rtcReady = rtcIsReady;
    d.hud.camVis = camVisFlag;
    d.hud.camFull = camFullFlag;
    d.hud.musicOn = musicActive;
    d.hud.i2cInt = i2cIsInternal;
    d.hud.gpioReady = gpioIsReady;
    d.hud.sdErr = sdIsErr;
  });
}

function winNeedsStep(st: number, k: number): boolean {
  const bit = 1 << k;
  return st === STATE_OPENING || st === STATE_CLOSING || ((winOpenMask | winCloseMask) & bit) !== 0;
}

function stepSingleWindow(w: WinBox, k: number): WinBox {
  const bit = 1 << k;
  const o = (winOpenMask & bit) !== 0;
  const c = (winCloseMask & bit) !== 0;

  const x0 = o ? CLOSED_X[k] : w.x;
  const vx0 = o ? 0 : w.vx;
  const tx = o ? OPEN_X[k] : c ? CLOSED_X[k] : w.tx;
  const nx = eulerSpringX(x0, vx0, tx, WIN_K, WIN_D);
  const nvx = eulerSpringV(x0, vx0, tx, WIN_K, WIN_D);

  const y0 = o ? CLOSED_Y[k] : w.y;
  const vy0 = o ? 0 : w.vy;
  const ty = o ? OPEN_Y[k] : c ? CLOSED_Y[k] : w.ty;
  const ny = eulerSpringX(y0, vy0, ty, WIN_K, WIN_D);
  const nvy = eulerSpringV(y0, vy0, ty, WIN_K, WIN_D);

  const w0 = o ? CLOSED_W[k] : w.w;
  const vw0 = o ? 0 : w.vw;
  const tw = o ? OPEN_W[k] : c ? CLOSED_W[k] : w.tw;
  const nw = eulerSpringX(w0, vw0, tw, WIN_K, WIN_D);
  const nvw = eulerSpringV(w0, vw0, tw, WIN_K, WIN_D);

  const h0 = o ? CLOSED_H[k] : w.h;
  const vh0 = o ? 0 : w.vh;
  const th = o ? OPEN_H[k] : c ? CLOSED_H[k] : w.th;
  const nh = eulerSpringX(h0, vh0, th, WIN_K, WIN_D);
  const nvh = eulerSpringV(h0, vh0, th, WIN_K, WIN_D);

  const ofr = c ? w.op : w.opFrom;
  const nel = (c || o ? 0 : w.opElapsed) + DT;
  let nop: number = 0;
  if (o || (w.state === STATE_OPENING && !c)) {
    nop = 1;
  } else if (nel < 0.8) {
    nop = ofr * (1 - nel / 0.8);
  }

  let st = w.state;
  if (o) st = STATE_OPENING;
  else if (c) st = STATE_CLOSING;

  const settled = nx === tx && nvx === 0 && ny === ty && nvy === 0 && nw === tw && nvw === 0 && nh === th && nvh === 0;
  const opDone = st === STATE_OPENING || nel >= 0.8;
  if (settled && opDone) {
    st = st === STATE_OPENING ? STATE_OPENED : STATE_CLOSED;
    commitWinStepFlags(k, st, false);
  } else {
    commitWinStepFlags(k, st, true);
  }

  return {
    ...w,
    state: st,
    x: nx,
    vx: nvx,
    tx: tx,
    y: ny,
    vy: nvy,
    ty: ty,
    w: nw,
    vw: nvw,
    tw: tw,
    h: nh,
    vh: nvh,
    th: th,
    op: nop,
    opFrom: ofr,
    opElapsed: nel,
  };
}

function stepWindowArray(wins: WinBox[]): WinBox[] {
  let acc: WinBox[] = wins;
  for (let k = 0; k < acc.length; k = k + 1) {
    if (winNeedsStep(acc[k].state, k)) {
      acc = acc.with(k, stepSingleWindow(acc[k], k));
    }
  }
  return acc;
}

// Replaces all 60 Python-generated `stepW0A..stepW14D` functions!
export function stepWindows(s: Tab5State): Tab5State {
  if ((winOpenMask | winCloseMask | activeAnimMask) === 0) {
    return s;
  }
  return {
    ...s,
    windows: stepWindowArray(s.windows),
  };
}

export const TAB5_STEPS: Array<(s: Tab5State) => Tab5State> = [
  stepHudStartup,
  stepHudLauncher,
  stepWindows,
];
