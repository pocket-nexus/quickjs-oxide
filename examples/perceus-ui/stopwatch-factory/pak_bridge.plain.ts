/**
 * Plain JS hardware bridge & DCPK .pak texture loader (D18 Outlet #3).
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
  spec0: number;
  spec1: number;
  spec2: number;
  spec3: number;
  spec4: number;
  spec5: number;
  spec6: number;
  spec7: number;
  spec8: number;
  spec9: number;
  spec10: number;
  spec11: number;
  spec12: number;
  spec13: number;
  spec14: number;
  spec15: number;
  spec16: number;
  spec17: number;
  spec18: number;
  spec19: number;
}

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
  spec0: 0,
  spec1: 0,
  spec2: 0,
  spec3: 0,
  spec4: 0,
  spec5: 0,
  spec6: 0,
  spec7: 0,
  spec8: 0,
  spec9: 0,
  spec10: 0,
  spec11: 0,
  spec12: 0,
  spec13: 0,
  spec14: 0,
  spec15: 0,
  spec16: 0,
  spec17: 0,
  spec18: 0,
  spec19: 0,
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
    hwState.spec0 = Number(a[0] ?? 0);
    hwState.spec1 = Number(a[1] ?? 0);
    hwState.spec2 = Number(a[2] ?? 0);
    hwState.spec3 = Number(a[3] ?? 0);
    hwState.spec4 = Number(a[4] ?? 0);
    hwState.spec5 = Number(a[5] ?? 0);
    hwState.spec6 = Number(a[6] ?? 0);
    hwState.spec7 = Number(a[7] ?? 0);
    hwState.spec8 = Number(a[8] ?? 0);
    hwState.spec9 = Number(a[9] ?? 0);
    hwState.spec10 = Number(a[10] ?? 0);
    hwState.spec11 = Number(a[11] ?? 0);
    hwState.spec12 = Number(a[12] ?? 0);
    hwState.spec13 = Number(a[13] ?? 0);
    hwState.spec14 = Number(a[14] ?? 0);
    hwState.spec15 = Number(a[15] ?? 0);
    hwState.spec16 = Number(a[16] ?? 0);
    hwState.spec17 = Number(a[17] ?? 0);
    hwState.spec18 = Number(a[18] ?? 0);
    hwState.spec19 = Number(a[19] ?? 0);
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
  switch (idx) {
    case 0: return hwState.spec0;
    case 1: return hwState.spec1;
    case 2: return hwState.spec2;
    case 3: return hwState.spec3;
    case 4: return hwState.spec4;
    case 5: return hwState.spec5;
    case 6: return hwState.spec6;
    case 7: return hwState.spec7;
    case 8: return hwState.spec8;
    case 9: return hwState.spec9;
    case 10: return hwState.spec10;
    case 11: return hwState.spec11;
    case 12: return hwState.spec12;
    case 13: return hwState.spec13;
    case 14: return hwState.spec14;
    case 15: return hwState.spec15;
    case 16: return hwState.spec16;
    case 17: return hwState.spec17;
    case 18: return hwState.spec18;
    case 19: return hwState.spec19;
    default: return 0;
  }
}
