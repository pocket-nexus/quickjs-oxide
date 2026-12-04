// Imperative hardware peripheral, RTC calendar, Toast stack, and touch-drag controllers
// for M5Stack Tab5 Factory Demo. Kept separate from `model.ts` so the pure FBIP Perceus
// state schema (`Tab5State` + `HudState` + `WinBox[]`) and `TAB5_STEPS` stay concise (~300 lines).

import {
  clampScrollOffset,
  computeRollerValue,
  isPocketTouchDown,
  pocketTouchX,
  pocketTouchY,
  takePendingPressAction,
  takePendingPressArg,
} from "../../src/index";
import {
  ACT_BRI_DOWN,
  ACT_BRI_UP,
  ACT_CAM_SIZE,
  ACT_COM_SEND,
  ACT_DISMISS_TOAST,
  ACT_DISMISS_WIN,
  ACT_GPIO_EXT,
  ACT_GPIO_MBUS,
  ACT_I2C_BUS,
  ACT_I2C_EXT5V,
  ACT_MIC_REC,
  ACT_MUSIC_TOGGLE,
  ACT_OPEN_PANEL,
  ACT_POWER_EXEC,
  ACT_RTC_APPLY,
  ACT_RTC_DROPDOWN,
  ACT_RTC_PICK_DAY,
  ACT_RTC_PICK_MON,
  ACT_RTC_PICK_YEAR,
  ACT_SHOW_WIFI,
  ACT_TOGGLE_ANT,
  ACT_TOGGLE_CHG,
  ACT_TOGGLE_EXT5V,
  ACT_TOGGLE_QC,
  ACT_TOGGLE_USBA,
  ACT_VOL_DOWN,
  ACT_VOL_UP,
} from "./styles";
import {
  TAB5_MONTH_NAMES,
  devAccelX,
  devAccelY,
  devAccelZ,
  devBacklight,
  devBusVoltage,
  devCameraCapturing,
  devCapLeftLen,
  devChargeEnabled,
  devCpuTemp,
  devExt5vEnabled,
  devExtAntennaEnabled,
  devGyroX,
  devGyroY,
  devGyroZ,
  devHeadphone,
  devHostAttached,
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
  formatFixed1,
  formatFixed2,
  getDaysInMonth,
  getWeekday,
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
  simulateTab5Frame,
  simulateTab5Second,
} from "./device";

export const HZ: number = 30;
export const DT: number = 0.033333335;
export const HALF: number = 0.5;
export const WIN_COUNT: number = 15;

// Window indices 0..14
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

// Keyframes on the 1280x720 raster (halved to 640x360 in views)
export const CLOSED_X = [436, 562, 562, 562, 562, 598, -154, -310, -46, -505, 413, 413, 225, 497, -309];
export const CLOSED_Y = [-219, -319, -245, -172, -98, 0, -318, 301, 300, 229, -115, -115, 279, 5, -187];
export const CLOSED_W = [75, 146, 146, 146, 146, 74, 75, 75, 75, 75, 75, 75, 75, 75, 60];
export const CLOSED_H = [75, 70, 70, 70, 70, 74, 75, 75, 75, 75, 75, 75, 75, 75, 60];
export const OPEN_X = [214, 123, 123, 123, 123, 141, -215, -289, -40, -356, -438, 183, 236, 60, 34];
export const OPEN_Y = [85, -200, -200, -163, -116, 0, -217, 130, 43, -12, 68, -15, 116, 0, -70];
export const OPEN_W = [800, 703, 703, 703, 703, 800, 670, 403, 566, 512, 273, 520, 413, 643, 602];
export const OPEN_H = [480, 291, 291, 291, 291, 480, 171, 208, 411, 356, 380, 547, 204, 435, 332];

// Exact Motion spring constants
export const WIN_K: number = 171.3473;
export const WIN_D: number = 20.94395;
export const TAB_K: number = 76.15435;
export const TAB_D: number = 13.96263;
export const TOAST_K: number = 171.3473;
export const TOAST_D: number = 18.32596;

// Dirty-guarded text & panel caches (zero steady-state string/array churn)
export let lblTime: string = "..";
export let lblDate: string = "..";
export let lblVolt: string = "..";
export let lblCurr: string = "..";
export let lblCpu: string = "..";
export let lblAx: string = "..";
export let lblAy: string = "..";
export let lblAz: string = "..";
export let lblPanelIc: string = "LCD IC: ST7123";
export let lblBri: string = "100";
export let lblVol: string = "60";

let lastSecKey: number = -1;
let lastDayKey: number = -1;
let lastVoltCents: number = -999999;
let lastCurrCents: number = -999999;
let lastCpuVal: number = -9999;
let lastAxTenths: number = -99999;
let lastAyTenths: number = -99999;
let lastAzTenths: number = -99999;
let lastPanelRaw: string = "";
let lastUsbAConn: boolean = false;
let lastHpConn: boolean = false;

let briBumpFrom: number = 0;
let briBumpElapsed: number = 1;
let volBumpFrom: number = 0;
let volBumpElapsed: number = 1;
let dotFromX: number = 0;
let dotTargetX: number = 0;
let dotElapsedX: number = 1;
let dotFromY: number = 0;
let dotTargetY: number = 0;
let dotElapsedY: number = 1;
let dotFromSz: number = 22;
let dotTargetSz: number = 22;
let dotElapsedSz: number = 1;

let startupPhaseFrames: number = 0;
let startupSoundSent: boolean = false;
let launcherTicks: number = 0;
let simTotalFrames: number = 0;

export let winOpenMask: number = 0;
export let winCloseMask: number = 0;
export let activeAnimMask: number = 0;
export const latchedWinState = new Int32Array(WIN_COUNT);

export function advanceStartupFrame(): number {
  if (!devHostAttached) {
    simTotalFrames = simTotalFrames + 1;
    simulateTab5Frame(HZ);
    if (simTotalFrames % HZ === 0) simulateTab5Second();
  }
  startupPhaseFrames = startupPhaseFrames + 1;
  return startupPhaseFrames;
}

export function resetStartupPhaseFrames(): void {
  startupPhaseFrames = 0;
}

export function triggerStartupChimeIfReady(logo5X: number): void {
  if (!startupSoundSent && logo5X < 90) {
    halSetVolume(80);
    halPlayStartupSound();
    startupSoundSent = true;
  }
}

export function enterLauncherFromStartup(): void {
  halSetVolume(60);
  runLauncherSideEffects(true);
}

export function stepLauncherBriShift(): number {
  if (briBumpElapsed < 0.2) {
    briBumpElapsed = briBumpElapsed + DT;
    if (briBumpElapsed < 0.2) {
      return briBumpFrom * (1 - briBumpElapsed / 0.2) * HALF;
    }
  }
  return 0;
}

export function stepLauncherVolShift(): number {
  if (volBumpElapsed < 0.2) {
    volBumpElapsed = volBumpElapsed + DT;
    if (volBumpElapsed < 0.2) {
      return volBumpFrom * (1 - volBumpElapsed / 0.2) * HALF;
    }
  }
  return 0;
}

export function stepLauncherDotX(): number {
  let dx = dotTargetX;
  if (dotElapsedX < 0.1) {
    dotElapsedX = dotElapsedX + DT;
    if (dotElapsedX < 0.1) {
      dx = dotFromX + (dotTargetX - dotFromX) * (dotElapsedX / 0.1);
    }
  }
  return dx * HALF;
}

export function stepLauncherDotY(): number {
  let dy = dotTargetY;
  if (dotElapsedY < 0.1) {
    dotElapsedY = dotElapsedY + DT;
    if (dotElapsedY < 0.1) {
      dy = dotFromY + (dotTargetY - dotFromY) * (dotElapsedY / 0.1);
    }
  }
  return dy * HALF;
}

export function stepLauncherDotScale(): number {
  let dsz = dotTargetSz;
  if (dotElapsedSz < 0.3) {
    dotElapsedSz = dotElapsedSz + DT;
    if (dotElapsedSz < 0.3) {
      dsz = dotFromSz + (dotTargetSz - dotFromSz) * (dotElapsedSz / 0.3);
    }
  }
  return dsz / 58;
}

export function commitWinStepFlags(k: number, st: number, active: boolean): void {
  const bit = 1 << k;
  if (active) {
    activeAnimMask = activeAnimMask | bit;
  } else {
    activeAnimMask = activeAnimMask & ~bit;
  }
  latchedWinState[k] = st;
  winOpenMask = winOpenMask & ~bit;
  winCloseMask = winCloseMask & ~bit;
}

const PROGRESSION = [60, 67, 69, 64, 65, 60, 65, 67];
const SCALE = [60, 62, 64, 65, 67, 69, 71];
let progressionIdx: number = 0;
let rngToneSeed: number = 2025;

function playNextTone(): void {
  halPlayNote(PROGRESSION[progressionIdx & 7] + 24);
  progressionIdx = progressionIdx + 1;
}

function playRandomTone(): void {
  rngToneSeed = (rngToneSeed * 1103 + 12345) & 0xffff;
  halPlayNote(SCALE[(rngToneSeed >> 4) % 7] + 24);
}

// Preallocated Toast slots (up to 3 concurrent animated toasts)
const toastQueue: string[] = [];
let toastQueueLen: number = 0;
let nextToastSeq: number = 1;

export const toastState = new Int32Array(3);
export const toastId = new Int32Array(3);
export const toastDepth = new Int32Array(3);
export const toastShown = new Int32Array(3);
export const toastY = new Float64Array(3);
export const toastVy = new Float64Array(3);
export const toastTy = new Float64Array(3);
export const toastW = new Float64Array(3);
export const toastVw = new Float64Array(3);
export const toastTw = new Float64Array(3);
export const toastText: string[] = ["", "", ""];

export function pushToast(msg: string): void {
  if (toastQueueLen < 5) {
    if (toastQueueLen < toastQueue.length) {
      toastQueue[toastQueueLen] = msg;
    } else {
      toastQueue.push(msg);
    }
    toastQueueLen = toastQueueLen + 1;
  }
}

export let powerCountdown: number = 15;
export let lblCountdown: string = "Shut down automatically in 15 seconds.";
let powerFrames: number = 0;

export let camMessage: string = "Opening Camera ...";
let camStarted: boolean = false;
let camClosing: boolean = false;
export let camVisFlag: boolean = false;
export let camFullFlag: boolean = false;

export let audioRecState: number = 0;
export let musicActive: boolean = false;
let audioPollFrames: number = 0;
export let chartVersion: number = 0;

export interface SdItem {
  id: number;
  name: string;
  dir: boolean;
}
export let sdMsg: string = "";
export let sdIsErr: boolean = false;
export let sdItems: SdItem[] = [];
export let sdListVer: number = 0;
let sdScanned: boolean = false;
let sdSeenScans: number = 0;

export interface I2cCell {
  addr: number;
  text: string;
  left: number;
  top: number;
}
export let i2cIsInternal: boolean = true;
export let i2cCells: I2cCell[] = [];
export let i2cListVer: number = 0;
let i2cSeenScans: number = 0;
const HEX_CHARS = ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9", "A", "B", "C", "D", "E", "F"];

export const EXT_PINS = [49, 50, 0, 1, 54, 53];
export const MBUS_PINS = [18, 19, 5, 38, 7, 3, 2, 47, 16, 17, 45, 52, 37, 6, 4, 48, 35, 51];
export const extPinHigh = new Int32Array(6);
export const mbusPinHigh = new Int32Array(18);
export let gpioIsReady: boolean = false;
export let extScrollY: number = 0;
export let mbusScrollY: number = 0;

export interface ComEntry {
  id: number;
  text: string;
}
export let comEntries: ComEntry[] = [];
export let comListVer: number = 0;
let comNextId: number = 1;
let rs485Seen: number = 0;
let rs485LastLog: string = "";

export let rtcIsReady: boolean = false;
export let rtcCalYear: number = 2025;
export let rtcCalMonth: number = 6;
export let rtcMonthLabel: string = "June";
export let rtcSelYear: number = 2025;
export let rtcSelMonth: number = 6;
export let rtcSelDay: number = 18;
export let rtcRolHour: number = 9;
export let rtcRolMin: number = 41;
export let rtcRolSec: number = 0;
export let rtcRolHourStr: string = "09";
export let rtcRolMinStr: string = "41";
export let rtcRolSecStr: string = "00";
export let rtcDropdown: number = 0;
export let rtcYearBase: number = 2035;
export const rtcCellDay = new Int32Array(42);
export const rtcCellCur = new Int32Array(42);

let dragKind: number = 0;
let dragStartY: number = 0;
let dragStartVal: number = 0;
let wasDownPrev: boolean = false;

function refreshRtcGrid(year: number, month: number): void {
  rtcCalYear = year;
  rtcCalMonth = month;
  rtcMonthLabel = TAB5_MONTH_NAMES[month - 1];
  const first = getWeekday(year, month, 1);
  const days = getDaysInMonth(year, month);
  const prevMonth = month === 1 ? 12 : month - 1;
  const prevYear = month === 1 ? year - 1 : year;
  const prevDays = getDaysInMonth(prevYear, prevMonth);
  for (let i = 0; i < 42; i = i + 1) {
    const d = i - first + 1;
    if (d < 1) {
      rtcCellDay[i] = prevDays + d;
      rtcCellCur[i] = 0;
    } else if (d > days) {
      rtcCellDay[i] = d - days;
      rtcCellCur[i] = 0;
    } else {
      rtcCellDay[i] = d;
      rtcCellCur[i] = 1;
    }
  }
}

function setRolHour(h: number): void {
  if (rtcRolHour !== h) {
    rtcRolHour = h;
    rtcRolHourStr = padTwo(h);
  }
}
function setRolMin(m: number): void {
  if (rtcRolMin !== m) {
    rtcRolMin = m;
    rtcRolMinStr = padTwo(m);
  }
}
function setRolSec(sec: number): void {
  if (rtcRolSec !== sec) {
    rtcRolSec = sec;
    rtcRolSecStr = padTwo(sec);
  }
}

export function requestOpenWin(kind: number): void {
  const bit = 1 << kind;
  winOpenMask = winOpenMask | bit;
  winCloseMask = winCloseMask & ~bit;
  activeAnimMask = activeAnimMask | bit;
  latchedWinState[kind] = STATE_OPENING;
  if (kind === WIN_RTC) {
    rtcIsReady = false;
    rtcDropdown = 0;
  } else if (kind === WIN_POWER_OFF) {
    powerCountdown = 15;
    powerFrames = 0;
    lblCountdown = "Shut down automatically in 15 seconds.";
  } else if (kind === WIN_CAMERA) {
    camStarted = false;
    camClosing = false;
    camVisFlag = false;
    camFullFlag = false;
    camMessage = "Opening Camera ...";
  } else if (kind === WIN_MIC) {
    halSetAudioCapture(1);
    audioPollFrames = 0;
  } else if (kind === WIN_HEADPHONE) {
    halSetAudioCapture(2);
    audioPollFrames = 0;
  } else if (kind === WIN_SD) {
    sdScanned = false;
    sdMsg = "Scanning SD Card ...";
    sdIsErr = false;
    sdItems = [];
    sdListVer = sdListVer + 1;
  } else if (kind === WIN_I2C) {
    i2cIsInternal = true;
    halSetI2cScanBus(1);
    i2cCells = [];
    i2cListVer = i2cListVer + 1;
    i2cSeenScans = devI2cScans;
  } else if (kind === WIN_EXT_PORT) {
    gpioIsReady = false;
    extScrollY = 0;
    mbusScrollY = 0;
    const mbBit = 1 << WIN_MBUS;
    winOpenMask = winOpenMask | mbBit;
    winCloseMask = winCloseMask & ~mbBit;
    activeAnimMask = activeAnimMask | mbBit;
    latchedWinState[WIN_MBUS] = STATE_OPENING;
  } else if (kind === WIN_MUSIC) {
    halSetAudioCapture(3);
  } else if (kind === WIN_COM) {
    halSetRs485Open(true);
    rs485Seen = devRs485Chunks;
    rs485LastLog = "";
    comEntries = [];
    comListVer = comListVer + 1;
  }
}

export function requestCloseWin(kind: number): void {
  const cur = latchedWinState[kind];
  if (cur === STATE_CLOSED || cur === STATE_CLOSING) return;
  if (kind === WIN_CAMERA && camStarted) {
    if (!camClosing) {
      camClosing = true;
      camVisFlag = false;
      camMessage = "Closing Camera ...";
      halSetCameraWanted(false);
    }
    return;
  }
  const bit = 1 << kind;
  winCloseMask = winCloseMask | bit;
  winOpenMask = winOpenMask & ~bit;
  activeAnimMask = activeAnimMask | bit;
  latchedWinState[kind] = STATE_CLOSING;
  if (kind === WIN_RTC) {
    playNextTone();
    rtcDropdown = 0;
  } else if (kind === WIN_POWER_OFF || kind === WIN_SLEEP_TOUCH || kind === WIN_SLEEP_SHAKE) {
    playNextTone();
  } else if (kind === WIN_CAMERA || kind === WIN_SD || kind === WIN_HEADPHONE || kind === WIN_MIC) {
    playNextTone();
    if (kind === WIN_MIC || kind === WIN_HEADPHONE) {
      halSetAudioCapture(0);
    }
  } else if (kind === WIN_I2C) {
    playNextTone();
    halSetI2cScanBus(0);
  } else if (kind === WIN_EXT_PORT) {
    playNextTone();
    gpioIsReady = false;
    halSetGpioTest(false);
    if (latchedWinState[WIN_MBUS] !== STATE_CLOSED && latchedWinState[WIN_MBUS] !== STATE_CLOSING) {
      const mbBit = 1 << WIN_MBUS;
      winCloseMask = winCloseMask | mbBit;
      activeAnimMask = activeAnimMask | mbBit;
      latchedWinState[WIN_MBUS] = STATE_CLOSING;
    }
  } else if (kind === WIN_MUSIC) {
    halSetMusicWanted(false);
    musicActive = false;
    halSetAudioCapture(0);
  } else if (kind === WIN_COM) {
    playNextTone();
    halSetRs485Open(false);
  }
}

function appendComLine(text: string): void {
  const next = comEntries.slice();
  next.push({ id: comNextId, text });
  comNextId = comNextId + 1;
  if (next.length > 15) {
    next.shift();
  }
  comEntries = next;
  comListVer = comListVer + 1;
}

export function handleTab5Action(act: number, arg: number): void {
  if (act === 0) return;
  if (act === ACT_OPEN_PANEL) {
    playNextTone();
    requestOpenWin(arg);
  } else if (act === ACT_DISMISS_WIN) {
    requestCloseWin(arg);
  } else if (act === ACT_BRI_UP) {
    briBumpFrom = -8;
    briBumpElapsed = 0;
    if (devBacklight >= 100) {
      halPlayNote(96);
    } else {
      halPlayNote(88);
      const next = devBacklight + 20 > 100 ? 100 : devBacklight + 20;
      halSetBacklight(next);
      lblBri = "" + next;
    }
  } else if (act === ACT_BRI_DOWN) {
    briBumpFrom = 8;
    briBumpElapsed = 0;
    if (devBacklight <= 20) {
      halPlayNote(76);
    } else {
      halPlayNote(84);
      const next = devBacklight - 20 < 20 ? 20 : devBacklight - 20;
      halSetBacklight(next);
      lblBri = "" + next;
    }
  } else if (act === ACT_VOL_UP) {
    volBumpFrom = -8;
    volBumpElapsed = 0;
    if (devSpeakerVolume >= 100) {
      halPlayNote(96);
    } else {
      const next = devSpeakerVolume + 20 > 100 ? 100 : devSpeakerVolume + 20;
      halSetVolume(next);
      lblVol = "" + next;
      halPlayNote(88);
    }
  } else if (act === ACT_VOL_DOWN) {
    volBumpFrom = 8;
    volBumpElapsed = 0;
    if (devSpeakerVolume > 0) {
      halPlayNote(84);
      const next = devSpeakerVolume - 20 < 0 ? 0 : devSpeakerVolume - 20;
      halSetVolume(next);
      lblVol = "" + next;
    }
  } else if (act === ACT_TOGGLE_CHG) {
    playRandomTone();
    halSetCharge(!devChargeEnabled);
    pushToast(devChargeEnabled ? "Battery charging enabled" : "Battery charging disabled");
  } else if (act === ACT_TOGGLE_QC) {
    playRandomTone();
    halSetQuickCharge(!devQuickChargeEnabled);
    pushToast(devQuickChargeEnabled ? "QC charging enabled" : "QC charging disabled");
  } else if (act === ACT_TOGGLE_EXT5V) {
    playRandomTone();
    halSetExt5v(!devExt5vEnabled);
    pushToast(devExt5vEnabled ? " EXT 5V enabled" : "EXT 5V disabled");
  } else if (act === ACT_TOGGLE_USBA) {
    playRandomTone();
    halSetUsbA5v(!devUsbA5vEnabled);
    pushToast(devUsbA5vEnabled ? "USB-A 5V enabled" : "USB-A 5V disabled");
  } else if (act === ACT_TOGGLE_ANT) {
    playRandomTone();
    halSetExtAntenna(!devExtAntennaEnabled);
    pushToast(devExtAntennaEnabled ? "Switched to external antenna" : "Switched to internal antenna");
    if (latchedWinState[WIN_WIFI] === STATE_CLOSED) {
      requestOpenWin(WIN_WIFI);
    }
  } else if (act === ACT_SHOW_WIFI) {
    playRandomTone();
    if (latchedWinState[WIN_WIFI] === STATE_CLOSED) {
      requestOpenWin(WIN_WIFI);
    }
  } else if (act === ACT_POWER_EXEC) {
    halRequestPower(arg);
    if (arg === 2) {
      requestCloseWin(WIN_SLEEP_TOUCH);
    }
  } else if (act === ACT_CAM_SIZE) {
    camFullFlag = !camFullFlag;
  } else if (act === ACT_MIC_REC) {
    if (audioRecState === 0) {
      halStartRecordTest(arg);
      audioRecState = 1;
    }
  } else if (act === ACT_MUSIC_TOGGLE) {
    musicActive = !musicActive;
    halSetMusicWanted(musicActive);
  } else if (act === ACT_I2C_BUS) {
    if (arg === 1) {
      i2cIsInternal = true;
      halPlayNote(87);
      i2cCells = [];
      i2cListVer = i2cListVer + 1;
      halSetI2cScanBus(1);
    } else {
      i2cIsInternal = false;
      halPlayNote(84);
      i2cCells = [];
      i2cListVer = i2cListVer + 1;
      halSetI2cScanBus(devExt5vEnabled ? 2 : 0);
    }
  } else if (act === ACT_I2C_EXT5V) {
    halSetExt5v(!devExt5vEnabled);
    halPlayNote(devExt5vEnabled ? 87 : 84);
    pushToast(devExt5vEnabled ? " EXT 5V enabled" : "EXT 5V disabled");
    if (!i2cIsInternal) {
      halSetI2cScanBus(devExt5vEnabled ? 2 : 0);
      i2cCells = [];
      i2cListVer = i2cListVer + 1;
    }
  } else if (act === ACT_GPIO_EXT) {
    const nextHigh = extPinHigh[arg] === 0 ? 1 : 0;
    extPinHigh[arg] = nextHigh;
    halPlayNote(nextHigh !== 0 ? 87 : 84);
    halSetGpioLevel(EXT_PINS[arg], nextHigh !== 0);
  } else if (act === ACT_GPIO_MBUS) {
    const nextHigh = mbusPinHigh[arg] === 0 ? 1 : 0;
    mbusPinHigh[arg] = nextHigh;
    halPlayNote(nextHigh !== 0 ? 87 : 84);
    halSetGpioLevel(MBUS_PINS[arg], nextHigh !== 0);
  } else if (act === ACT_COM_SEND) {
    playNextTone();
    appendComLine("<<< Hello M5Stack!");
    halSendRs485("Hello M5Stack!");
  } else if (act === ACT_RTC_DROPDOWN) {
    rtcDropdown = rtcDropdown === arg ? 0 : arg;
  } else if (act === ACT_RTC_PICK_DAY) {
    if (arg >= 0 && arg < 42) {
      let y = rtcCalYear;
      let m = rtcCalMonth;
      if (rtcCellCur[arg] === 0) {
        m = arg < 7 ? m - 1 : m + 1;
        if (m < 1) {
          m = 12;
          y = y - 1;
        } else if (m > 12) {
          m = 1;
          y = y + 1;
        }
      }
      rtcSelYear = y;
      rtcSelMonth = m;
      rtcSelDay = rtcCellDay[arg];
    }
  } else if (act === ACT_RTC_PICK_YEAR) {
    rtcDropdown = 0;
    refreshRtcGrid(arg, rtcCalMonth);
  } else if (act === ACT_RTC_PICK_MON) {
    rtcDropdown = 0;
    refreshRtcGrid(rtcCalYear, arg);
  } else if (act === ACT_RTC_APPLY) {
    const maxD = getDaysInMonth(rtcSelYear, rtcSelMonth);
    const d = rtcSelDay < 1 ? 1 : rtcSelDay > maxD ? maxD : rtcSelDay;
    pushToast(
      "Set RTC time to " +
        rtcSelYear +
        "/" +
        rtcSelMonth +
        "/" +
        d +
        " " +
        rtcRolHour +
        ":" +
        padTwo(rtcRolMin) +
        ":" +
        padTwo(rtcRolSec)
    );
    halSetRtc(rtcSelYear, rtcSelMonth, d, rtcRolHour, rtcRolMin, rtcRolSec);
  } else if (act === ACT_DISMISS_TOAST) {
    if (arg >= 0 && arg < 3 && toastState[arg] !== STATE_CLOSED && toastState[arg] !== STATE_CLOSING) {
      toastState[arg] = STATE_CLOSING;
      toastTy[arg] = -100;
      toastTw[arg] = 320;
    }
  }
}

function updateClockAndCpuLabels(force: boolean): void {
  const secKey = devRtcHour * 3600 + devRtcMinute * 60 + devRtcSecond;
  if (force || secKey !== lastSecKey) {
    lastSecKey = secKey;
    lblTime = devRtcHour + ":" + padTwo(devRtcMinute) + ":" + padTwo(devRtcSecond);
  }
  const dayKey = devRtcYear * 512 + devRtcMonth * 32 + devRtcDay;
  if (force || dayKey !== lastDayKey) {
    lastDayKey = dayKey;
    lblDate = devRtcYear + "/" + devRtcMonth + "/" + devRtcDay;
  }
  if (force || devCpuTemp !== lastCpuVal) {
    lastCpuVal = devCpuTemp;
    lblCpu = "" + devCpuTemp;
  }
  if (force || devPanelIc !== lastPanelRaw) {
    lastPanelRaw = devPanelIc;
    lblPanelIc = "LCD IC: " + devPanelIc;
  }
}

function updatePowerAndImuLabels(force: boolean): void {
  const vCents = Math.round(devBusVoltage * 100);
  if (force || vCents !== lastVoltCents) {
    lastVoltCents = vCents;
    lblVolt = formatFixed2(devBusVoltage) + "V";
  }
  const cCents = Math.round(devShuntCurrent * 100);
  if (force || cCents !== lastCurrCents) {
    lastCurrCents = cCents;
    lblCurr = formatFixed2(devShuntCurrent) + "A";
  }
  const axT = Math.round(devAccelX * 10);
  if (force || axT !== lastAxTenths) {
    lastAxTenths = axT;
    lblAx = "X:" + formatFixed1(devAccelX);
  }
  const ayT = Math.round(devAccelY * 10);
  if (force || ayT !== lastAyTenths) {
    lastAyTenths = ayT;
    lblAy = "Y:" + formatFixed1(devAccelY);
  }
  const azT = Math.round(devAccelZ * 10);
  if (force || azT !== lastAzTenths) {
    lastAzTenths = azT;
    lblAz = "Z:" + formatFixed1(devAccelZ);
  }

  let tx = Math.round(devAccelX * 50);
  if (tx < -50) tx = -50;
  else if (tx > 50) tx = 50;
  let ty = Math.round(devAccelY * 50);
  if (ty < -50) ty = -50;
  else if (ty > 50) ty = 50;
  if (tx !== dotTargetX) {
    dotFromX = dotTargetX;
    dotTargetX = tx;
    dotElapsedX = 0;
  }
  if (ty !== dotTargetY) {
    dotFromY = dotTargetY;
    dotTargetY = ty;
    dotElapsedY = 0;
  }
  const gMax = Math.max(Math.abs(devGyroX), Math.abs(devGyroY), Math.abs(devGyroZ));
  const aMax = Math.max(Math.abs(devAccelX), Math.abs(devAccelY), Math.abs(devAccelZ));
  const score = (gMax > aMax ? gMax : aMax) * 10;
  let sz = 22;
  if (score >= 20) sz = 58;
  else if (score > 10) sz = 22 + ((score - 10) * 36) / 10;
  if (Math.abs(sz - dotTargetSz) > 0.25) {
    dotFromSz = dotTargetSz;
    dotTargetSz = sz;
    dotElapsedSz = 0;
  }
}

export function eulerSpringX(val: number, vel: number, target: number, k: number, d: number): number {
  let x = val;
  let v = vel;
  const h = DT * 0.125;
  for (let i = 0; i < 8; i = i + 1) {
    v = v + (k * (target - x) - d * v) * h;
    x = x + v * h;
  }
  return Math.abs(target - x) < 0.5 && Math.abs(v) < 10 ? target : x;
}

export function eulerSpringV(val: number, vel: number, target: number, k: number, d: number): number {
  let x = val;
  let v = vel;
  const h = DT * 0.125;
  for (let i = 0; i < 8; i = i + 1) {
    v = v + (k * (target - x) - d * v) * h;
    x = x + v * h;
  }
  return Math.abs(target - x) < 0.5 && Math.abs(v) < 10 ? 0 : v;
}

function stepToastSlots(): void {
  if (toastQueueLen > 0) {
    const text = toastQueue[0];
    for (let q = 1; q < toastQueueLen; q = q + 1) {
      toastQueue[q - 1] = toastQueue[q];
    }
    toastQueueLen = toastQueueLen - 1;

    let freeSlot = -1;
    for (let s = 0; s < 3; s = s + 1) {
      if (toastState[s] === STATE_OPENING || toastState[s] === STATE_OPENED) {
        const d = toastDepth[s] + 1;
        toastDepth[s] = d;
        toastTy[s] = 16 + d * (12 - d * 2);
        toastTw[s] = 640 - d * 40;
      } else if (toastState[s] === STATE_CLOSED && freeSlot < 0) {
        freeSlot = s;
      }
    }
    if (freeSlot < 0) {
      let oldestSlot = 0;
      let oldestId = toastId[0];
      for (let s = 1; s < 3; s = s + 1) {
        if (toastId[s] < oldestId) {
          oldestId = toastId[s];
          oldestSlot = s;
        }
      }
      freeSlot = oldestSlot;
    }
    toastId[freeSlot] = nextToastSeq;
    nextToastSeq = nextToastSeq + 1;
    toastText[freeSlot] = text;
    toastState[freeSlot] = STATE_OPENING;
    toastDepth[freeSlot] = 0;
    toastShown[freeSlot] = 0;
    toastY[freeSlot] = -100;
    toastVy[freeSlot] = 0;
    toastTy[freeSlot] = 16;
    toastW[freeSlot] = 320;
    toastVw[freeSlot] = 0;
    toastTw[freeSlot] = 640;
  }

  for (let s = 0; s < 3; s = s + 1) {
    const st = toastState[s];
    if (st === STATE_CLOSED) continue;
    const ny = eulerSpringX(toastY[s], toastVy[s], toastTy[s], TOAST_K, TOAST_D);
    const nvy = eulerSpringV(toastY[s], toastVy[s], toastTy[s], TOAST_K, TOAST_D);
    const nw = eulerSpringX(toastW[s], toastVw[s], toastTw[s], TOAST_K, TOAST_D);
    const nvw = eulerSpringV(toastW[s], toastVw[s], toastTw[s], TOAST_K, TOAST_D);
    toastY[s] = ny;
    toastVy[s] = nvy;
    toastW[s] = nw;
    toastVw[s] = nvw;
    if (ny === toastTy[s] && nvy === 0 && nw === toastTw[s] && nvw === 0) {
      if (st === STATE_OPENING) {
        toastState[s] = STATE_OPENED;
      } else if (st === STATE_CLOSING) {
        toastState[s] = STATE_CLOSED;
        continue;
      }
    }
    if (toastState[s] === STATE_OPENED) {
      toastShown[s] = toastShown[s] + 1;
      if (toastShown[s] > 48) {
        toastState[s] = STATE_CLOSING;
        toastTy[s] = -100;
        toastTw[s] = 320;
      }
    }
  }
}

function winLeftPx(kind: number): number {
  return (640 + OPEN_X[kind] - ((OPEN_W[kind] / 2) | 0)) * HALF;
}
function winTopPx(kind: number): number {
  return (360 + OPEN_Y[kind] - ((OPEN_H[kind] / 2) | 0)) * HALF;
}
function ptInside(x: number, y: number, l: number, t: number, w: number, h: number): boolean {
  return x >= l && x < l + w && y >= t && y < t + h;
}

function stepTouchDrag(): void {
  const down = isPocketTouchDown();
  const px = pocketTouchX();
  const py = pocketTouchY();
  if (down && !wasDownPrev) {
    dragKind = 0;
    dragStartY = py;
    if (latchedWinState[WIN_RTC] === STATE_OPENED && rtcIsReady) {
      const top = winTopPx(WIN_RTC) + (240 + 185 - 22) * HALF;
      const left = winLeftPx(WIN_RTC);
      if (ptInside(px, py, left + (400 - 290 - 75) * HALF, top, 75, 22)) {
        dragKind = 1;
        dragStartVal = rtcRolHour;
      } else if (ptInside(px, py, left + (400 - 110 - 75) * HALF, top, 75, 22)) {
        dragKind = 2;
        dragStartVal = rtcRolMin;
      } else if (ptInside(px, py, left + (400 + 70 - 75) * HALF, top, 75, 22)) {
        dragKind = 3;
        dragStartVal = rtcRolSec;
      }
    }
    if (latchedWinState[WIN_MBUS] === STATE_OPENED && ptInside(px, py, winLeftPx(WIN_MBUS), winTopPx(WIN_MBUS), 260, 273.5)) {
      dragKind = 5;
      dragStartVal = mbusScrollY;
    } else if (latchedWinState[WIN_EXT_PORT] === STATE_OPENED && ptInside(px, py, winLeftPx(WIN_EXT_PORT), winTopPx(WIN_EXT_PORT), 136.5, 190)) {
      dragKind = 4;
      dragStartVal = extScrollY;
    }
  } else if (down && dragKind !== 0) {
    const dy = py - dragStartY;
    if (dragKind === 1) {
      setRolHour(computeRollerValue(dragStartVal, dy, 22, 24));
    } else if (dragKind === 2) {
      setRolMin(computeRollerValue(dragStartVal, dy, 22, 60));
    } else if (dragKind === 3) {
      setRolSec(computeRollerValue(dragStartVal, dy, 22, 60));
    } else if (dragKind === 4) {
      extScrollY = clampScrollOffset(dragStartVal, dy, -83);
    } else if (dragKind === 5) {
      mbusScrollY = clampScrollOffset(dragStartVal, dy, -121);
    }
  } else if (!down) {
    dragKind = 0;
  }
  wasDownPrev = down;
}

export function runLauncherSideEffects(justEntered: boolean): void {
  if (!devHostAttached) {
    simTotalFrames = simTotalFrames + 1;
    simulateTab5Frame(HZ);
    if (simTotalFrames % HZ === 0) {
      simulateTab5Second();
    }
  }
  handleTab5Action(takePendingPressAction(), takePendingPressArg());

  if (justEntered) {
    launcherTicks = 0;
    lastUsbAConn = devUsbA;
    lastHpConn = devHeadphone;
    lblBri = "" + devBacklight;
    lblVol = "" + devSpeakerVolume;
    updateClockAndCpuLabels(true);
    updatePowerAndImuLabels(true);
  }

  launcherTicks = launcherTicks + 1;
  if (launcherTicks % HZ === 0) {
    updateClockAndCpuLabels(false);
  }
  if (launcherTicks % 3 === 0) {
    updatePowerAndImuLabels(false);
  }
  if (launcherTicks % 6 === 0) {
    if (lastUsbAConn !== devUsbA) {
      lastUsbAConn = devUsbA;
      pushToast(devUsbA ? "USB-A connected" : "USB-A disconnected");
      halPlayPlugSound(devUsbA);
    }
    if (lastHpConn !== devHeadphone) {
      lastHpConn = devHeadphone;
      pushToast(devHeadphone ? "Headphone connected" : "Headphone disconnected");
      halPlayPlugSound(devHeadphone);
    }
  }

  stepToastSlots();

  if (latchedWinState[WIN_RTC] === STATE_OPENED && !rtcIsReady) {
    refreshRtcGrid(devRtcYear, devRtcMonth);
    rtcSelYear = devRtcYear;
    rtcSelMonth = devRtcMonth;
    rtcSelDay = devRtcDay;
    rtcRolHour = devRtcHour;
    rtcRolMin = devRtcMinute;
    rtcRolSec = devRtcSecond;
    rtcRolHourStr = padTwo(devRtcHour);
    rtcRolMinStr = padTwo(devRtcMinute);
    rtcRolSecStr = padTwo(devRtcSecond);
    rtcYearBase = devRtcYear + 10;
    rtcIsReady = true;
  }

  if (latchedWinState[WIN_POWER_OFF] === STATE_OPENING || latchedWinState[WIN_POWER_OFF] === STATE_OPENED) {
    powerFrames = powerFrames + 1;
    if (powerFrames >= HZ) {
      powerFrames = 0;
      powerCountdown = powerCountdown - 1;
      if (powerCountdown < 0) {
        halRequestPower(1);
      }
      lblCountdown = "Shut down automatically in " + powerCountdown + " seconds.";
    }
  }

  if (latchedWinState[WIN_EXT_PORT] === STATE_OPENED && !gpioIsReady) {
    halSetGpioTest(true);
    extPinHigh.fill(0);
    mbusPinHigh.fill(0);
    gpioIsReady = true;
  }

  if (camClosing) {
    if (!devCameraCapturing) {
      camClosing = false;
      camStarted = false;
      camMessage = "Camera Closed";
      const cBit = 1 << WIN_CAMERA;
      winCloseMask = winCloseMask | cBit;
      activeAnimMask = activeAnimMask | cBit;
      latchedWinState[WIN_CAMERA] = STATE_CLOSING;
      playNextTone();
    }
  } else if (latchedWinState[WIN_CAMERA] === STATE_OPENED && !camStarted) {
    halSetCameraWanted(true);
    camStarted = true;
    camVisFlag = true;
  }

  if (
    latchedWinState[WIN_MIC] !== STATE_CLOSED ||
    latchedWinState[WIN_HEADPHONE] !== STATE_CLOSED ||
    latchedWinState[WIN_MUSIC] !== STATE_CLOSED
  ) {
    if (devCapLeftLen > 0) {
      chartVersion = chartVersion + 1;
    }
    audioPollFrames = audioPollFrames + 1;
    if (audioPollFrames >= 6) {
      audioPollFrames = 0;
      audioRecState = devRecordState;
      musicActive = devMusicPlaying;
    }
  }

  if (latchedWinState[WIN_SD] === STATE_OPENED) {
    if (!sdScanned) {
      sdScanned = true;
      sdSeenScans = devSdScans;
      halRequestSdScan();
    } else if (sdSeenScans !== devSdScans && sdMsg !== "") {
      sdSeenScans = devSdScans;
      const parsed: SdItem[] = [];
      const parts = devSdList.split("/");
      for (let i = 0; i < parts.length && parsed.length < 8; i = i + 1) {
        const nm = parts[i];
        if (nm.length > 0) {
          const idx = parsed.length;
          parsed.push({
            id: idx,
            name: nm,
            dir: idx < devSdDirsLen && devSdDirs[idx] !== 0,
          });
        }
      }
      if (parsed.length === 0) {
        sdMsg = "No files found on SD Card.";
      } else {
        sdItems = parsed;
        sdListVer = sdListVer + 1;
        sdMsg = "";
      }
    }
  }

  if (latchedWinState[WIN_I2C] !== STATE_CLOSED && latchedWinState[WIN_I2C] !== STATE_CLOSING) {
    if (i2cSeenScans !== devI2cScans) {
      i2cSeenScans = devI2cScans;
      if (!i2cIsInternal && !devExt5vEnabled) {
        i2cCells = [];
        i2cListVer = i2cListVer + 1;
      } else {
        const cells: I2cCell[] = [];
        for (let i = 0; i < devI2cAddrsLen; i = i + 1) {
          const addr = devI2cAddrs[i];
          const row = (addr >> 4) & 0x0f;
          const col = addr & 0x0f;
          cells.push({
            addr,
            text: HEX_CHARS[row] + HEX_CHARS[col],
            left: (78 + col * 27) * HALF - 7,
            top: (136 + row * 27) * HALF - 6,
          });
        }
        i2cCells = cells;
        i2cListVer = i2cListVer + 1;
      }
    }
  }

  if (latchedWinState[WIN_COM] === STATE_OPENED && rs485Seen !== devRs485Chunks) {
    rs485Seen = devRs485Chunks;
    if (devRs485Text !== rs485LastLog) {
      rs485LastLog = devRs485Text;
      appendComLine(devRs485Text);
    }
  }

  stepTouchDrag();
}
