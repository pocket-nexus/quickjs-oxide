/**
 * Ordinary TypeScript hardware bridge & DCPK .pak texture loader.
 *
 * Runs synchronously at boot (`init`) and during hardware-sync ticks:
 *   1. Parses `globalThis.__pak` (DCPK v1 zero-copy Flash ArrayBuffer) and
 *      uploads every `ui:img.*` PNG texture via `ui.uploadTexture`, storing
 *      handles into `globalThis.ui.__pui_textures[name]`.
 *   2. Hooks `globalThis.m5.textures` for dynamic runtime textures (e.g.
 *      `images/badge_slot.png` decoded by the ESP32-S3 badge service).
 *   3. Polls `globalThis.m5.sync` for RTC, PMIC battery, BMI270 IMU, ES8311
 *      mic FFT spectrum, persistent settings, and badge state.
 */

const PAK_MAGIC = 0x4b504344; // 'DCPK' LE
const PAK_VERSION = 1;
const PAK_HEADER_SIZE = 32;
const PAK_ENTRY_SIZE = 24;
const IMG_PREFIX = "ui:img.";

interface HostUiApi {
  uploadTexture?: (buf: Uint8Array, w: number, h: number, psm: number) => number;
  uploadImgEntry?: (buf: Uint8Array) => number;
  __pui_textures?: Record<string, number>;
}

interface HostM5Api {
  sync?: (
    setValue: (name: string, val: unknown) => void,
    onEvent?: (name: string, val: unknown) => void,
    onArray?: (name: string, val: unknown) => void,
  ) => void;
  request?: (cmd: string) => void;
  textures?: (bind: (name: string, handle: number) => void) => void;
}

export interface HardwareSnapshot {
  bridged: boolean;
  year: number;
  month: number;
  day: number;
  weekday: number;
  hour: number;
  minute: number;
  second: number;
  batteryPct: number;
  charging: boolean;
  ax: number;
  ay: number;
  az: number;
  peakHz: number;
  brightness: number;
  volume: number;
  buttonSfx: boolean;
  buttonVibrate: boolean;
  wifiOn: boolean;
  badgeImage: boolean;
  badgeCanvas: number;
  apSsid: string;
  apMessage: string;
}

const SPEC_BANDS = 20;
const hwSpectrum = new Float32Array(SPEC_BANDS);

const hwState: HardwareSnapshot = {
  bridged: false,
  year: 2026,
  month: 12,
  day: 9,
  weekday: 3,
  hour: 10,
  minute: 8,
  second: 0,
  batteryPct: 85,
  charging: false,
  ax: 0,
  ay: 0,
  az: 1,
  peakHz: 0,
  brightness: 80,
  volume: 80,
  buttonSfx: true,
  buttonVibrate: true,
  wifiOn: false,
  badgeImage: false,
  badgeCanvas: 512,
  apSsid: "M5StopWatch",
  apMessage: "Connect to Wi-Fi AP to upload badge image.",
};

let texturesBooted = false;

function readAscii(u8: Uint8Array, off: number, len: number): string {
  let out = "";
  for (let i = 0; i < len; i++) {
    out += String.fromCharCode(u8[off + i]!);
  }
  return out;
}

function getUi(): HostUiApi | undefined {
  return (globalThis as { ui?: HostUiApi }).ui;
}

function getM5(): HostM5Api | undefined {
  return (globalThis as { m5?: HostM5Api }).m5;
}

/**
 * Upload all baked `ui:img.*` textures from `globalThis.__pak` into PocketJS
 * and register their handles in `globalThis.ui.__pui_textures`.
 */
export function bootPakTextures(): number {
  const ui = getUi();
  if (!ui) return 0;
  if (!ui.__pui_textures) {
    ui.__pui_textures = {};
  }
  const texMap = ui.__pui_textures;
  let uploaded = 0;

  if (!texturesBooted) {
    texturesBooted = true;
    const ab = (globalThis as { __pak?: ArrayBuffer }).__pak;
    if (ab && ab.byteLength >= PAK_HEADER_SIZE) {
      const dv = new DataView(ab);
      if (dv.getUint32(0, true) === PAK_MAGIC && dv.getUint16(4, true) === PAK_VERSION) {
        const entryCount = dv.getUint32(8, true);
        const dirOff = dv.getUint32(12, true);
        const namesOff = dv.getUint32(16, true);
        const u8 = new Uint8Array(ab);
        for (let i = 0; i < entryCount; i++) {
          const e = dirOff + i * PAK_ENTRY_SIZE;
          const nameOff = dv.getUint32(e + 12, true);
          const nameLen = dv.getUint16(e + 16, true);
          if (nameLen <= IMG_PREFIX.length) continue;
          const key = readAscii(u8, namesOff + nameOff, nameLen);
          if (!key.startsWith(IMG_PREFIX)) continue;
          const imgName = key.slice(IMG_PREFIX.length);
          // Skip font glyph PNGs (`images/gl_*`, `images/bn_*`) to save PSRAM & boot time;
          // upload all UI icons, watch hands, arrows, pointer, badge & guide textures!
          if (imgName.startsWith("images/gl_") || imgName.startsWith("images/bn_")) {
            continue;
          }
          const blobOff = dv.getUint32(e + 4, true);
          const byteLen = dv.getUint32(e + 8, true);
          if (byteLen <= 8 || blobOff + byteLen > ab.byteLength) continue;
          const blob = new Uint8Array(ab, blobOff, byteLen);
          let handle = -1;
          if (typeof ui.uploadImgEntry === "function") {
            handle = ui.uploadImgEntry(blob);
          } else if (typeof ui.uploadTexture === "function") {
            const w = dv.getUint16(blobOff, true);
            const h = dv.getUint16(blobOff + 2, true);
            const psm = u8[blobOff + 4]!;
            handle = ui.uploadTexture(blob.subarray(8), w, h, psm);
          }
          if (handle >= 0) {
            texMap[imgName] = handle;
            uploaded += 1;
          }
        }
      }
    }
  }

  pollDynamicTextures();
  pollBoardBridge();
  return uploaded;
}

export function pollDynamicTextures(): void {
  const ui = getUi();
  const m5 = getM5();
  if (!ui || !m5 || typeof m5.textures !== "function") return;
  if (!ui.__pui_textures) ui.__pui_textures = {};
  const texMap = ui.__pui_textures;
  m5.textures((name: string, handle: number) => {
    if (handle >= 0) {
      texMap[name] = handle;
      if (name === "images/badge_slot.png") {
        hwState.badgeImage = true;
      }
    }
  });
}

function applyBridgeValue(name: string, val: unknown): void {
  if (typeof val === "number") {
    switch (name) {
      case "uptimeMs":
        hwState.bridged = true;
        break;
      case "year":
        hwState.year = val | 0;
        break;
      case "month":
        hwState.month = val | 0;
        break;
      case "day":
        hwState.day = val | 0;
        break;
      case "weekday":
        hwState.weekday = val | 0;
        break;
      case "hour":
        hwState.hour = val | 0;
        break;
      case "minute":
        hwState.minute = val | 0;
        break;
      case "second":
        hwState.second = val | 0;
        break;
      case "batteryLevel":
        hwState.batteryPct = Math.max(0, Math.min(100, val | 0));
        break;
      case "charging":
        hwState.charging = val !== 0;
        break;
      case "accelX":
        hwState.ax = val;
        break;
      case "accelY":
        hwState.ay = val;
        break;
      case "accelZ":
        hwState.az = val;
        break;
      case "peakHz":
        hwState.peakHz = val;
        break;
      case "brightness":
        hwState.brightness = Math.max(10, Math.min(100, val | 0));
        break;
      case "volume":
        hwState.volume = Math.max(0, Math.min(100, val | 0));
        break;
      case "buttonSfx":
        hwState.buttonSfx = val !== 0;
        break;
      case "buttonVibrate":
        hwState.buttonVibrate = val !== 0;
        break;
      case "wifiEnabled":
        hwState.wifiOn = val !== 0;
        break;
      case "badgeActive":
        hwState.badgeImage = (val | 0) >= 0;
        break;
      case "badgeCanvas":
        hwState.badgeCanvas = val > 0 ? (val | 0) : 512;
        break;
    }
  } else if (typeof val === "string") {
    if (name === "apSsid") hwState.apSsid = val;
    else if (name === "apMessage") hwState.apMessage = val;
  } else if (Array.isArray(val) && name === "spectrum") {
    const a = val as number[];
    for (let i = 0; i < SPEC_BANDS; i++) {
      hwSpectrum[i] = Number(a[i] ?? 0);
    }
  }
}

export function pollBoardBridge(): void {
  const m5 = getM5();
  if (!m5 || typeof m5.sync !== "function") return;
  m5.sync(applyBridgeValue, applyBridgeValue, applyBridgeValue);
}

export function sendBoardRequest(cmd: string): void {
  const m5 = getM5();
  if (m5 && typeof m5.request === "function") {
    m5.request(cmd);
  }
}

export function triggerKeyFeedback(sfx: boolean, vib: boolean, isA: boolean): void {
  if (sfx) {
    sendBoardRequest(isA ? "tone 94 0.02" : "tone 96 0.02");
  }
  if (vib) {
    sendBoardRequest("vibrate 20 60");
  }
}

export function hwHour(): number {
  return hwState.hour;
}
export function hwMinute(): number {
  return hwState.minute;
}
export function hwSecond(): number {
  return hwState.second;
}
export function hwYear(): number {
  return hwState.year;
}
export function hwMonth(): number {
  return hwState.month;
}
export function hwDay(): number {
  return hwState.day;
}
export function hwWeekday(): number {
  return hwState.weekday;
}
export function hwBatteryPct(): number {
  return hwState.batteryPct;
}
export function hwCharging(): boolean {
  return hwState.charging;
}
export function hwBridged(): boolean {
  return hwState.bridged;
}
export function hwAx(): number {
  return hwState.ax;
}
export function hwAy(): number {
  return hwState.ay;
}
export function hwAz(): number {
  return hwState.az;
}
export function hwPeakHz(): number {
  return hwState.peakHz;
}
export function hwBrightness(): number {
  return hwState.brightness;
}
export function hwVolume(): number {
  return hwState.volume;
}
export function hwButtonSfx(): boolean {
  return hwState.buttonSfx;
}
export function hwButtonVibrate(): boolean {
  return hwState.buttonVibrate;
}
export function hwWifiOn(): boolean {
  return hwState.wifiOn;
}
export function hwBadgeImage(): boolean {
  return hwState.badgeImage;
}
export function hwBadgeCanvas(): number {
  return hwState.badgeCanvas;
}
export function hwApSsid(): string {
  return hwState.apSsid;
}
export function hwApMessage(): string {
  return hwState.apMessage;
}

export function hwSpecBand(idx: number): number {
  return idx >= 0 && idx < SPEC_BANDS ? hwSpectrum[idx]! : 0;
}
