// Hardware Bridge (`globalThis.m5`), Standalone Simulator & Calendar Helpers for M5Stack Tab5 Factory.

import { initPocketTextures, registerPocketTexture } from "../../src/index";

interface M5Global {
  sync: (
    onNum: (name: string, val: number) => void,
    onText: (name: string, val: string) => void,
    onArr: (name: string, vals: number[]) => void,
    onEv: (name: string, val: number) => void
  ) => number;
  request: (cmd: string) => boolean;
  textures: (bind: (name: string, handle: number) => void) => number;
}

export let devHostAttached: boolean = false;
export let devUptimeMs: number = 0;

export let devRtcYear: number = 2025;
export let devRtcMonth: number = 6;
export let devRtcDay: number = 18;
export let devRtcHour: number = 9;
export let devRtcMinute: number = 41;
export let devRtcSecond: number = 0;

export let devBusVoltage: number = 7.72;
export let devShuntCurrent: number = 0.24;
export let devCpuTemp: number = 41;

export let devAccelX: number = 0;
export let devAccelY: number = 0;
export let devAccelZ: number = -1;
export let devGyroX: number = 0;
export let devGyroY: number = 0;
export let devGyroZ: number = 0;

export let devUsbC: boolean = true;
export let devUsbA: boolean = false;
export let devHeadphone: boolean = false;
export let devPanelIc: string = "ST7123";

export let devSdList: string = "";
export const devSdDirs = new Int32Array(64);
export let devSdDirsLen: number = 0;
export let devSdScans: number = 0;

export const devI2cAddrs = new Int32Array(128);
export let devI2cAddrsLen: number = 0;
export let devI2cScans: number = 0;

// Pre-allocated 60-sample waveform ring buffers (0 heap allocations on incoming audio arrays)
export const devCapLeft = new Int32Array(60);
export let devCapLeftLen: number = 0;
export const devCapRight = new Int32Array(60);
export let devCapRightLen: number = 0;

export let devRecordState: number = 0;
export let devMusicPlaying: boolean = false;
export let devCameraCapturing: boolean = false;

export let devRs485Text: string = "";
export let devRs485Chunks: number = 0;

export let devBacklight: number = 100;
export let devSpeakerVolume: number = 60;
export let devChargeEnabled: boolean = true;
export let devQuickChargeEnabled: boolean = true;
export let devExt5vEnabled: boolean = true;
export let devUsbA5vEnabled: boolean = true;
export let devExtAntennaEnabled: boolean = false;

export let devI2cScanBus: number = 0;
export let devAudioCapture: number = 0;
export let devMusicWanted: boolean = false;
export let devCameraWanted: boolean = false;

let rtcSetY: number = 0;
let rtcSetM: number = 0;
let rtcSetD: number = 0;
let rtcSetH: number = 0;
let rtcSetMin: number = 0;
let rtcSetS: number = 0;
let rtcSetPending: boolean = false;
let recordTestPending: boolean = false;
let sdScanPending: boolean = false;

const pendingRequests: string[] = [];
let pendingReqCount: number = 0;

export function queueHalRequest(cmd: string): void {
  if (pendingReqCount < pendingRequests.length) {
    pendingRequests[pendingReqCount] = cmd;
  } else {
    pendingRequests.push(cmd);
  }
  pendingReqCount = pendingReqCount + 1;
}

export function halSetBacklight(pct: number): void {
  devBacklight = pct;
  queueHalRequest("backlight " + pct);
}

export function halSetVolume(pct: number): void {
  devSpeakerVolume = pct;
  queueHalRequest("volume " + pct);
}

export function halSetCharge(on: boolean): void {
  devChargeEnabled = on;
  queueHalRequest(on ? "switch charge 1" : "switch charge 0");
}

export function halSetQuickCharge(on: boolean): void {
  devQuickChargeEnabled = on;
  queueHalRequest(on ? "switch quickCharge 1" : "switch quickCharge 0");
}

export function halSetExt5v(on: boolean): void {
  devExt5vEnabled = on;
  queueHalRequest(on ? "switch ext5v 1" : "switch ext5v 0");
}

export function halSetUsbA5v(on: boolean): void {
  devUsbA5vEnabled = on;
  queueHalRequest(on ? "switch usbA5v 1" : "switch usbA5v 0");
}

export function halSetExtAntenna(on: boolean): void {
  devExtAntennaEnabled = on;
  queueHalRequest(on ? "switch extAntenna 1" : "switch extAntenna 0");
}

export function halPlayNote(note: number): void {
  if (devSpeakerVolume > 0) {
    queueHalRequest("tone 100 " + note);
  }
}

export function halPlayPlugSound(plugged: boolean): void {
  if (devSpeakerVolume > 0) {
    queueHalRequest(plugged ? "tone 100 84 88" : "tone 100 88 84");
  }
}

export function halPlayStartupSound(): void {
  queueHalRequest("sound startup");
}

export function halSetRtc(y: number, m: number, d: number, h: number, min: number, s: number): void {
  rtcSetY = y;
  rtcSetM = m;
  rtcSetD = d;
  rtcSetH = h;
  rtcSetMin = min;
  rtcSetS = s;
  rtcSetPending = true;
  queueHalRequest("rtc " + y + " " + m + " " + d + " " + h + " " + min + " " + s);
}

export function halRequestPower(action: number): void {
  queueHalRequest("power " + action);
}

export function halSetI2cScanBus(bus: number): void {
  devI2cScanBus = bus;
  queueHalRequest("i2cScan " + bus);
}

export function halSetGpioTest(active: boolean): void {
  queueHalRequest(active ? "gpioTest 1" : "gpioTest 0");
}

export function halSetGpioLevel(pin: number, high: boolean): void {
  queueHalRequest("gpio " + pin + (high ? " 1" : " 0"));
}

export function halSetAudioCapture(src: number): void {
  devAudioCapture = src;
  queueHalRequest("capture " + src);
}

export function halStartRecordTest(src: number): void {
  recordTestPending = true;
  queueHalRequest("recordTest " + src);
}

export function halSetMusicWanted(on: boolean): void {
  devMusicWanted = on;
  queueHalRequest(on ? "music 1" : "music 0");
}

export function halSetRs485Open(open: boolean): void {
  queueHalRequest(open ? "rs485 1" : "rs485 0");
}

export function halSendRs485(text: string): void {
  queueHalRequest("rs485Send " + text);
}

export function halSetCameraWanted(on: boolean): void {
  devCameraWanted = on;
  queueHalRequest(on ? "camera 1" : "camera 0");
}

export function halRequestSdScan(): void {
  sdScanPending = true;
  queueHalRequest("sdScan");
}

function onHostNumber(name: string, value: number): void {
  devHostAttached = true;
  if (name === "uptimeMs") devUptimeMs = value;
  else if (name === "rtcSecond") devRtcSecond = value | 0;
  else if (name === "rtcMinute") devRtcMinute = value | 0;
  else if (name === "rtcHour") devRtcHour = value | 0;
  else if (name === "rtcDay") devRtcDay = value | 0;
  else if (name === "rtcMonth") devRtcMonth = value | 0;
  else if (name === "rtcYear") devRtcYear = value | 0;
  else if (name === "busVoltage") devBusVoltage = value;
  else if (name === "shuntCurrent") devShuntCurrent = value;
  else if (name === "cpuTemperature") devCpuTemp = value | 0;
  else if (name === "accelX") devAccelX = value;
  else if (name === "accelY") devAccelY = value;
  else if (name === "accelZ") devAccelZ = value;
  else if (name === "gyroX") devGyroX = value;
  else if (name === "gyroY") devGyroY = value;
  else if (name === "gyroZ") devGyroZ = value;
  else if (name === "usbCConnected") devUsbC = value !== 0;
  else if (name === "usbAConnected") devUsbA = value !== 0;
  else if (name === "headphoneConnected") devHeadphone = value !== 0;
  else if (name === "recordTestState") devRecordState = value | 0;
  else if (name === "musicPlaying") devMusicPlaying = value !== 0;
  else if (name === "cameraCapturing") devCameraCapturing = value !== 0;
  else if (name === "hostAttached") devHostAttached = value !== 0;
}

function onHostText(name: string, value: string): void {
  devHostAttached = true;
  if (name === "panelIc") devPanelIc = value;
  else if (name === "sdList") devSdList = value;
  else if (name === "rs485Text") devRs485Text = value;
}

function copyIntoI32(dst: Int32Array, src: number[], maxLen: number): number {
  const n = src.length;
  if (n <= maxLen) {
    for (let i = 0; i < n; i = i + 1) {
      dst[i] = src[i] | 0;
    }
    return n;
  }
  const start = n - maxLen;
  for (let i = 0; i < maxLen; i = i + 1) {
    dst[i] = src[start + i] | 0;
  }
  return maxLen;
}

function onHostArray(name: string, values: number[]): void {
  devHostAttached = true;
  if (name === "captureLeft") {
    devCapLeftLen = copyIntoI32(devCapLeft, values, 60);
  } else if (name === "captureRight") {
    devCapRightLen = copyIntoI32(devCapRight, values, 60);
  } else if (name === "i2cAddresses") {
    devI2cAddrsLen = copyIntoI32(devI2cAddrs, values, 128);
  } else if (name === "sdDirectories") {
    devSdDirsLen = copyIntoI32(devSdDirs, values, 64);
  }
}

function onHostEvent(name: string, value: number): void {
  devHostAttached = true;
  if (name === "sdScan") devSdScans = devSdScans + 1;
  else if (name === "i2cScan") devI2cScans = devI2cScans + 1;
  else if (name === "rs485") devRs485Chunks = devRs485Chunks + (value | 0);
}

let simSeed: number = 12345;
let simRecFrames: number = 0;
let simI2cFrames: number = 0;
let simTickCount: number = 0;

function simNoise(range: number): number {
  simSeed = (simSeed * 1103 + 12345) & 0xffff;
  return (((simSeed / 7) | 0) % range);
}

export function simulateTab5Second(): void {
  devRtcSecond = devRtcSecond + 1;
  if (devRtcSecond < 60) return;
  devRtcSecond = 0;
  devRtcMinute = devRtcMinute + 1;
  if (devRtcMinute < 60) return;
  devRtcMinute = 0;
  devRtcHour = (devRtcHour + 1) % 24;
}

export function simulateTab5Frame(hz: number): void {
  pendingReqCount = 0;
  if (rtcSetPending) {
    rtcSetPending = false;
    devRtcYear = rtcSetY;
    devRtcMonth = rtcSetM;
    devRtcDay = rtcSetD;
    devRtcHour = rtcSetH;
    devRtcMinute = rtcSetMin;
    devRtcSecond = rtcSetS;
  }
  if (recordTestPending) {
    recordTestPending = false;
    simRecFrames = 6 * hz;
  }
  if (simRecFrames > 0) {
    simRecFrames = simRecFrames - 1;
    devRecordState = simRecFrames > 3 * hz ? 1 : simRecFrames > 0 ? 2 : 0;
  }
  devMusicPlaying = devMusicWanted;
  devCameraCapturing = devCameraWanted;
  if (sdScanPending) {
    sdScanPending = false;
    devSdList = "System Volume Information/factory_log.txt/readme.md";
    devSdDirs[0] = 1;
    devSdDirs[1] = 0;
    devSdDirs[2] = 0;
    devSdDirsLen = 3;
    devSdScans = devSdScans + 1;
  }
  if (devI2cScanBus !== 0) {
    simI2cFrames = simI2cFrames + 1;
    if (simI2cFrames >= (((hz * 3) / 10) | 0)) {
      simI2cFrames = 0;
      if (devI2cScanBus === 1) {
        devI2cAddrs[0] = 0x10;
        devI2cAddrs[1] = 0x32;
        devI2cAddrs[2] = 0x40;
        devI2cAddrs[3] = 0x41;
        devI2cAddrs[4] = 0x43;
        devI2cAddrs[5] = 0x44;
        devI2cAddrs[6] = 0x55;
        devI2cAddrs[7] = 0x68;
        devI2cAddrsLen = 8;
      } else {
        devI2cAddrsLen = 0;
      }
      devI2cScans = devI2cScans + 1;
    }
  }
  if (devAudioCapture !== 0) {
    const level = devMusicPlaying || devRecordState === 2 ? 45 : 6;
    if (devCapLeftLen < 60) {
      devCapLeft[devCapLeftLen] = simNoise(level) + 1;
      devCapLeftLen = devCapLeftLen + 1;
    } else {
      devCapLeft.copyWithin(0, 1, 60);
      devCapLeft[59] = simNoise(level) + 1;
    }
    if (devCapRightLen < 60) {
      devCapRight[devCapRightLen] = simNoise(level) + 1;
      devCapRightLen = devCapRightLen + 1;
    } else {
      devCapRight.copyWithin(0, 1, 60);
      devCapRight[59] = simNoise(level) + 1;
    }
  }
}

export function initTab5Textures(): void {
  initPocketTextures();
  const m5 = (globalThis as unknown as { m5?: M5Global }).m5;
  if (m5) {
    m5.textures(registerPocketTexture);
  }
}

export function syncTab5Bridge(): void {
  const m5 = (globalThis as unknown as { m5?: M5Global }).m5;
  if (m5) {
    const prevUptime = devUptimeMs;
    m5.textures(registerPocketTexture);
    m5.sync(onHostNumber, onHostText, onHostArray, onHostEvent);
    if (devUptimeMs === prevUptime) {
      devUptimeMs = devUptimeMs + 33.3333;
    }
    return;
  }
  devUptimeMs = devUptimeMs + 33.3333;
  simTickCount = simTickCount + 1;
  simulateTab5Frame(30);
  if (simTickCount % 30 === 0) {
    simulateTab5Second();
  }
}

export function flushTab5Requests(): void {
  const m5 = (globalThis as unknown as { m5?: M5Global }).m5;
  if (m5) {
    for (let i = 0; i < pendingReqCount; i = i + 1) {
      m5.request(pendingRequests[i]);
    }
  }
  pendingReqCount = 0;
}

// ---------------------------------------------------------------------------
// Calendar & Formatting Helpers (Sakamoto's method, 0-alloc TypedArray grid)
// ---------------------------------------------------------------------------

const SAKAMOTO_OFFSETS = [0, 3, 2, 5, 0, 3, 5, 1, 4, 6, 2, 4];

export const TAB5_MONTH_NAMES = [
  "January",
  "February",
  "March",
  "April",
  "May",
  "June",
  "July",
  "August",
  "September",
  "October",
  "November",
  "December",
];

export function isLeapYear(year: number): boolean {
  return (year % 4 === 0 && year % 100 !== 0) || year % 400 === 0;
}

export function getDaysInMonth(year: number, month: number): number {
  if (month === 2) return isLeapYear(year) ? 29 : 28;
  if (month === 4 || month === 6 || month === 9 || month === 11) return 30;
  return 31;
}

export function getWeekday(year: number, month: number, day: number): number {
  const y = month < 3 ? year - 1 : year;
  const sum = y + ((y / 4) | 0) - ((y / 100) | 0) + ((y / 400) | 0) + SAKAMOTO_OFFSETS[month - 1] + day;
  return ((sum % 7) + 7) % 7;
}

export function fillMonthGrid(year: number, month: number, outDays: Int32Array, outCurrent: Int32Array): void {
  const first = getWeekday(year, month, 1);
  const days = getDaysInMonth(year, month);
  const prevMonth = month === 1 ? 12 : month - 1;
  const prevYear = month === 1 ? year - 1 : year;
  const prevDays = getDaysInMonth(prevYear, prevMonth);
  for (let i = 0; i < 42; i = i + 1) {
    const d = i - first + 1;
    if (d < 1) {
      outDays[i] = prevDays + d;
      outCurrent[i] = 0;
    } else if (d > days) {
      outDays[i] = d - days;
      outCurrent[i] = 0;
    } else {
      outDays[i] = d;
      outCurrent[i] = 1;
    }
  }
}

export function padTwo(v: number): string {
  const iv = v | 0;
  return iv < 10 ? "0" + iv : "" + iv;
}

export function formatFixed1(v: number): string {
  const neg = v < 0;
  const absTenths = Math.round(Math.abs(v) * 10);
  const whole = (absTenths / 10) | 0;
  const frac = absTenths % 10;
  return (neg && absTenths > 0 ? "-" : "") + whole + "." + frac;
}

export function formatFixed2(v: number): string {
  const neg = v < 0;
  const absCents = Math.round(Math.abs(v) * 100);
  const whole = (absCents / 100) | 0;
  const frac = absCents % 100;
  return (neg && absCents > 0 ? "-" : "") + whole + "." + (frac < 10 ? "0" + frac : "" + frac);
}
