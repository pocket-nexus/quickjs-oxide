// Complete M5Stack StopWatch factory hardware bridge for perceus-ui on QuickJS-Oxide.
// Matches `apps/stopwatch-factory/device.ts` 1:1 while avoiding per-frame heap allocations.

interface M5Global {
  sync: (
    onNum: (name: string, val: number) => void,
    onText: (name: string, val: string) => void,
    onArr: (name: string, vals: number[]) => void,
    onEv: (name: string, val: number) => void
  ) => number;
  request: (cmd: string) => boolean;
}

export let devBridged: boolean = false;
export let devUptimeMs: number = 0;

export let devYear: number = 2026;
export let devMonth: number = 1;
export let devDay: number = 1;
export let devWeekday: number = 4;
export let devHour: number = 10;
export let devMinute: number = 8;
export let devSecond: number = 0;

export let devBattery: number = 80;
export let devCharging: boolean = false;

export let devPointerDown: boolean = false;
export let devPointerX: number = 0;
export let devPointerY: number = 0;

export let devKeyA: boolean = false;
export let devKeyB: boolean = false;

export let devAccelX: number = 0;
export let devAccelY: number = -1;
export let devAccelZ: number = 0;
export let devGyroX: number = 0;
export let devGyroY: number = 0;
export let devGyroZ: number = 0;

export const devSpectrum = new Float32Array(20);
export let devPeakHz: number = 0;

export let devBrightness: number = 80;
export let devVolume: number = 80;
export let devButtonSfx: boolean = true;
export let devButtonVibrate: boolean = true;
export let devWifiEnabled: boolean = false;
export let devGuideLaunchCount: number = 5;

export const MAX_ALARMS: number = 16;
export const devAlarmHours = new Int32Array(MAX_ALARMS);
export const devAlarmMinutes = new Int32Array(MAX_ALARMS);
export const devAlarmEnabled = new Int32Array(MAX_ALARMS);
export let devAlarmCount: number = 0;

export const devBadgeSlots = new Int32Array(6);
export let devBadgeActive: number = -1;
export let devBadgeTexture: number = -1;
export let devBadgeCanvas: number = 512;
export let devBadgeClosed: number = 0;
export let devApSsid: string = "M5StopWatch-0000";
export let devApMessage: string = "";

const reqQueue: string[] = [];
let reqCount: number = 0;

export function queueRequest(cmd: string): void {
  if (reqCount < reqQueue.length) {
    reqQueue[reqCount] = cmd;
  } else {
    reqQueue.push(cmd);
  }
  reqCount = reqCount + 1;
}

export function halPlayTone(midi: number, seconds: number): void {
  queueRequest("tone " + midi + " " + seconds);
}

export function halVibrate(ms: number, strength: number): void {
  queueRequest("vibrate " + ms + " " + strength);
}

export function halSetBrightness(value: number, save: boolean): void {
  devBrightness = value | 0;
  queueRequest("brightness " + devBrightness + (save ? " 1" : " 0"));
}

export function halSetVolume(value: number, save: boolean): void {
  devVolume = value | 0;
  queueRequest("volume " + devVolume + (save ? " 1" : " 0"));
}

export function halSetButtonSfx(on: boolean, save: boolean): void {
  devButtonSfx = on;
  queueRequest("button_sfx " + (on ? "1" : "0") + (save ? " 1" : " 0"));
}

export function halSetButtonVibrate(on: boolean, save: boolean): void {
  devButtonVibrate = on;
  queueRequest("button_vibrate " + (on ? "1" : "0") + (save ? " 1" : " 0"));
}

export function halSetWifiEnabled(on: boolean): void {
  devWifiEnabled = on;
  queueRequest(on ? "wifi 1" : "wifi 0");
}

export function halSetRtc(y: number, mo: number, d: number, h: number, mi: number, s: number): void {
  queueRequest("rtc " + y + " " + mo + " " + d + " " + h + " " + mi + " " + s);
  if (!devBridged) {
    devYear = y;
    devMonth = mo;
    devDay = d;
    devHour = h;
    devMinute = mi;
    devSecond = s;
  }
}

export function halCountGuide(): void {
  devGuideLaunchCount = devGuideLaunchCount + 1;
  queueRequest("guide_count");
}

export function halPlayBootSfx(): void {
  queueRequest("boot_sfx");
}

export function halSetAlarmRinging(on: boolean): void {
  queueRequest(on ? "alarm_ring 1" : "alarm_ring 0");
}

export function halSetMic(on: boolean): void {
  queueRequest(on ? "mic 1" : "mic 0");
}

export function halRequestBadge(slot: number): void {
  queueRequest("badge_slot " + slot);
}

export function halSetBadgeEditing(on: boolean): void {
  queueRequest(on ? "badge_edit 1" : "badge_edit 0");
}

function saveAlarms(): void {
  queueRequest("alarm_clear");
  for (let i = 0; i < devAlarmCount; i = i + 1) {
    queueRequest("alarm " + devAlarmHours[i] + " " + devAlarmMinutes[i] + " " + devAlarmEnabled[i]);
  }
  queueRequest("alarm_save");
}

export function halAddAlarm(h: number, m: number): void {
  if (devAlarmCount >= MAX_ALARMS) return;
  devAlarmHours[devAlarmCount] = h | 0;
  devAlarmMinutes[devAlarmCount] = m | 0;
  devAlarmEnabled[devAlarmCount] = 1;
  devAlarmCount = devAlarmCount + 1;
  saveAlarms();
}

export function halRemoveAlarm(index: number): void {
  if (index < 0 || index >= devAlarmCount) return;
  for (let i = index; i < devAlarmCount - 1; i = i + 1) {
    devAlarmHours[i] = devAlarmHours[i + 1];
    devAlarmMinutes[i] = devAlarmMinutes[i + 1];
    devAlarmEnabled[i] = devAlarmEnabled[i + 1];
  }
  devAlarmCount = devAlarmCount - 1;
  saveAlarms();
}

export function halSetAlarmEnabled(index: number, enabled: boolean): void {
  if (index < 0 || index >= devAlarmCount) return;
  devAlarmEnabled[index] = enabled ? 1 : 0;
  saveAlarms();
}

function getM5(): M5Global | null {
  const g = globalThis as unknown as { m5?: M5Global };
  return g && g.m5 && typeof g.m5.sync === "function" ? g.m5 : null;
}

function onBridgeNum(name: string, val: number): void {
  if (name === "uptimeMs") {
    devUptimeMs = val;
    devBridged = true;
  } else if (name === "year") {
    devYear = val | 0;
  } else if (name === "month") {
    devMonth = val | 0;
  } else if (name === "day") {
    devDay = val | 0;
  } else if (name === "weekday") {
    devWeekday = val | 0;
  } else if (name === "hour") {
    devHour = val | 0;
  } else if (name === "minute") {
    devMinute = val | 0;
  } else if (name === "second") {
    devSecond = val | 0;
  } else if (name === "batteryLevel") {
    devBattery = val | 0;
  } else if (name === "charging") {
    devCharging = val !== 0;
  } else if (name === "pointerDown") {
    devPointerDown = val !== 0;
  } else if (name === "pointerX") {
    devPointerX = val | 0;
  } else if (name === "pointerY") {
    devPointerY = val | 0;
  } else if (name === "keyA") {
    devKeyA = val !== 0;
  } else if (name === "keyB") {
    devKeyB = val !== 0;
  } else if (name === "accelX") {
    devAccelX = val;
  } else if (name === "accelY") {
    devAccelY = val;
  } else if (name === "accelZ") {
    devAccelZ = val;
  } else if (name === "gyroX") {
    devGyroX = val;
  } else if (name === "gyroY") {
    devGyroY = val;
  } else if (name === "gyroZ") {
    devGyroZ = val;
  } else if (name === "peakHz") {
    devPeakHz = val;
  } else if (name === "brightness") {
    devBrightness = val | 0;
  } else if (name === "volume") {
    devVolume = val | 0;
  } else if (name === "buttonSfx") {
    devButtonSfx = val !== 0;
  } else if (name === "buttonVibrate") {
    devButtonVibrate = val !== 0;
  } else if (name === "wifiEnabled") {
    devWifiEnabled = val !== 0;
  } else if (name === "guideLaunchCount") {
    devGuideLaunchCount = val | 0;
  } else if (name === "badgeActive") {
    devBadgeActive = val | 0;
  } else if (name === "badgeTexture") {
    devBadgeTexture = val | 0;
  } else if (name === "badgeCanvas") {
    devBadgeCanvas = val | 0;
  }
}

function onBridgeText(name: string, val: string): void {
  if (name === "apSsid") {
    devApSsid = val;
  } else if (name === "apMessage") {
    devApMessage = val;
  }
}

function onBridgeArr(name: string, vals: number[]): void {
  if (name === "spectrum") {
    const n = vals.length < 20 ? vals.length : 20;
    for (let i = 0; i < n; i = i + 1) {
      devSpectrum[i] = vals[i];
    }
  } else if (name === "alarmHours") {
    const n = vals.length < MAX_ALARMS ? vals.length : MAX_ALARMS;
    devAlarmCount = n;
    for (let i = 0; i < n; i = i + 1) {
      devAlarmHours[i] = vals[i] | 0;
    }
  } else if (name === "alarmMinutes") {
    const n = vals.length < MAX_ALARMS ? vals.length : MAX_ALARMS;
    for (let i = 0; i < n; i = i + 1) {
      devAlarmMinutes[i] = vals[i] | 0;
    }
  } else if (name === "alarmEnabled") {
    const n = vals.length < MAX_ALARMS ? vals.length : MAX_ALARMS;
    for (let i = 0; i < n; i = i + 1) {
      devAlarmEnabled[i] = vals[i] !== 0 ? 1 : 0;
    }
  } else if (name === "badgeSlots") {
    const n = vals.length < 6 ? vals.length : 6;
    for (let i = 0; i < n; i = i + 1) {
      devBadgeSlots[i] = vals[i] !== 0 ? 1 : 0;
    }
  }
}

function onBridgeEv(name: string, val: number): void {
  if (name === "badgeClosed") {
    devBadgeClosed = devBadgeClosed + 1;
    return;
  }
  onBridgeNum(name, val);
}

let simMs: number = 0;

export function syncFactoryBridge(
  buttons: number,
  touchState: number,
  touchX: number,
  touchY: number
): void {
  const m5 = getM5();
  if (m5 !== null) {
    m5.sync(onBridgeNum, onBridgeText, onBridgeArr, onBridgeEv);
  }
  if (!devBridged) {
    simMs = simMs + 16.667;
    devUptimeMs = simMs;
    devKeyA = (buttons & 0x0100) !== 0;
    devKeyB = (buttons & 0x0200) !== 0;
    devPointerDown = touchState > 0;
    if (devPointerDown) {
      devPointerX = touchX | 0;
      devPointerY = touchY | 0;
    }
  } else {
    // Also honor scripted/native pointer when bridge hasn't latched yet
    if (touchState > 0 && !devPointerDown) {
      devPointerDown = true;
      devPointerX = touchX | 0;
      devPointerY = touchY | 0;
    }
  }
}

export function flushFactoryRequests(): void {
  if (reqCount === 0) return;
  const m5 = getM5();
  if (m5 !== null) {
    for (let i = 0; i < reqCount; i = i + 1) {
      m5.request(reqQueue[i]);
    }
  }
  reqCount = 0;
}
