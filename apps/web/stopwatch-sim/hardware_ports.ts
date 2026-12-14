/**
 * Browser Hardware Peripheral Controller for the M5Stack StopWatch (C152) Simulator.
 *
 * Implements all six StopWatch Factory hardware ports (`m5.buzzer`, `m5.vibe`,
 * `m5.imu`, `m5.rtc`, `m5.power`, `data.fs`) identically for BOTH:
 * - Route 1: Pure Browser JS (`perceus-ui/browser` `mountBrowserApp` via `jsPorts`)
 * - Route 2: WASM Simulator (`.oxc` running in `quickjs-oxide` via `handleWasmPortCall`)
 */

import type { PortImplementation } from "perceus-ui";

export interface ImuSample {
  readonly ax: number;
  readonly ay: number;
  readonly az: number;
  readonly gx: number;
  readonly gy: number;
  readonly gz: number;
}

export interface PowerSnapshot {
  readonly level: number;
  readonly charging: boolean;
  readonly mv: number;
}

export interface RtcTimeSnapshot {
  readonly year: number;
  readonly month: number;
  readonly day: number;
  readonly hour: number;
  readonly minute: number;
  readonly second: number;
}

export const BUTTON_MASKS = {
  KEY_A: 0x0100, // BTN.LTRIGGER
  KEY_B: 0x0200, // BTN.RTRIGGER
  HOME: 0x0300, // A + B chord
  BACK: 0x4000, // BTN.CROSS
} as const;

export const PORT_SCHEMAS: ReadonlyArray<{
  readonly name: string;
  readonly commands: readonly string[];
  readonly requests: readonly string[];
  readonly streams: readonly string[];
}> = [
  { name: "m5.buzzer", commands: ["beep", "alarmTone"], requests: [], streams: [] },
  { name: "m5.vibe", commands: ["pulse"], requests: [], streams: [] },
  { name: "m5.imu", commands: [], requests: [], streams: ["samples"] },
  { name: "m5.rtc", commands: ["write"], requests: ["read"], streams: [] },
  {
    name: "m5.power",
    commands: ["setBrightness", "setVolume"],
    requests: [],
    streams: ["status"],
  },
  { name: "data.fs", commands: ["writeText"], requests: ["readText"], streams: [] },
];

export type SimRuntimeMode = "js" | "wasm";

export type PortCallKind =
  | "command"
  | "request"
  | "stream_start"
  | "stream_stop"
  | "stream_emit";

export interface PortLogEntry {
  readonly id: number;
  readonly timeStr: string;
  readonly mode: SimRuntimeMode;
  readonly kind: PortCallKind;
  readonly port: string;
  readonly op: string;
  readonly summary: string;
}

export interface WasmPortBridge {
  emitStreamEvent(port: string, op: string, payloadJson: string): void;
  deliverRequestJson(reqId: number, ok: boolean, payloadJson: string): void;
}

export interface HardwareUiCallbacks {
  onStateChange?: () => void;
  onBuzzerFlash?: (summary: string, durationMs: number) => void;
  onVibeFlash?: (summary: string, durationMs: number) => void;
  onPortLog?: (entry: PortLogEntry) => void;
}

const STORAGE_PREFIX = "pui-stopwatch-fs:";
const MAX_PORT_LOGS = 120;

function readBrowserRtcSnapshot(): RtcTimeSnapshot {
  const now = new Date();
  return {
    hour: now.getHours(),
    minute: now.getMinutes(),
    second: now.getSeconds(),
    day: now.getDate(),
    month: now.getMonth() + 1,
    weekday: now.getDay(),
  };
}

function formatClockStamp(): string {
  const d = new Date();
  const hh = String(d.getHours()).padStart(2, "0");
  const mm = String(d.getMinutes()).padStart(2, "0");
  const ss = String(d.getSeconds()).padStart(2, "0");
  const ms = String(d.getMilliseconds()).padStart(3, "0");
  return `${hh}:${mm}:${ss}.${ms}`;
}

function clamp(v: number, lo: number, hi: number): number {
  return Math.max(lo, Math.min(hi, v));
}

function computeVoltageMv(batteryPct: number, charging: boolean): number {
  const pct = clamp(Math.round(batteryPct), 0, 100);
  if (charging) {
    return Math.round(4050 + (pct / 100) * 165);
  }
  return Math.round(3380 + (pct / 100) * 810);
}

function parseArgsJson(argsJson: string): unknown[] {
  if (!argsJson) return [];
  try {
    const parsed: unknown = JSON.parse(argsJson);
    return Array.isArray(parsed) ? parsed : [parsed];
  } catch {
    return [];
  }
}

export class BrowserWatchHardware {
  private readonly memoryFiles = new Map<string, string>();
  private readonly portLogs: PortLogEntry[] = [];
  private nextLogId = 1;

  // Hardware state
  public brightness = 80;
  public volume = 70;
  public batteryPct = 96;
  public charging = false;
  public audioEnabled = false;

  // IMU controls
  public tiltX = 0;
  public tiltY = 0;
  public autoWave = true;
  private tiltDirty = false;
  public imuSamplesEmitted = 0;
  public lastImuSample: ImuSample = { ax: 0, ay: 0, az: 1, gx: 0, gy: 0, gz: 0 };

  // RTC offset relative to browser wall clock (milliseconds)
  private rtcOffsetMs = 0;

  // Active runtime mode & stream bindings
  private mode: SimRuntimeMode = "js";
  private jsImuEmitter: ((sample: ImuSample) => void) | null = null;
  private jsPowerEmitter: ((status: PowerSnapshot) => void) | null = null;
  private wasmImuActive = false;
  private wasmPowerActive = false;
  private wasmBridge: WasmPortBridge | null = null;
  private pendingWasmPowerEmit = false;
  private externalEventNotifier: (() => void) | null = null;

  // WebAudio context (lazily initialized on user gesture when enabled)
  private audioCtx: AudioContext | null = null;

  // Visual telemetry
  public lastBuzzerSummary = "Idle";
  public lastVibeSummary = "Idle";

  private readonly callbacks: HardwareUiCallbacks;
  public readonly jsPorts: Record<string, PortImplementation>;

  constructor(callbacks: HardwareUiCallbacks = {}) {
    this.callbacks = callbacks;
    this.jsPorts = this.buildJsPorts();
  }

  public setMode(mode: SimRuntimeMode, wasmBridge: WasmPortBridge | null = null): void {
    this.mode = mode;
    this.wasmBridge = wasmBridge;
    this.jsImuEmitter = null;
    this.jsPowerEmitter = null;
    this.wasmImuActive = false;
    this.wasmPowerActive = false;
    this.pendingWasmPowerEmit = false;
    this.tiltDirty = true;
    this.callbacks.onStateChange?.();
  }

  public setExternalEventNotifier(fn: (() => void) | null): void {
    this.externalEventNotifier = fn;
  }

  public getRtcSnapshot(): RtcTimeSnapshot {
    const d = new Date(Date.now() + this.rtcOffsetMs);
    return {
      hour: d.getHours(),
      minute: d.getMinutes(),
      second: d.getSeconds(),
      day: d.getDate(),
      month: d.getMonth() + 1,
      weekday: d.getDay(),
    };
  }

  public getPowerSnapshot(): PowerSnapshot {
    return {
      batteryPct: this.batteryPct,
      charging: this.charging,
      voltageMv: computeVoltageMv(this.batteryPct, this.charging),
    };
  }

  public imuStreamActive(): boolean {
    return this.mode === "js" ? this.jsImuEmitter !== null : this.wasmImuActive;
  }

  public powerStreamActive(): boolean {
    return this.mode === "js" ? this.jsPowerEmitter !== null : this.wasmPowerActive;
  }

  public getPortLogs(): readonly PortLogEntry[] {
    return this.portLogs;
  }

  public clearPortLogs(): void {
    this.portLogs.length = 0;
    this.callbacks.onStateChange?.();
  }

  public setBatteryPct(pct: number): void {
    this.batteryPct = clamp(Math.round(pct), 5, 100);
    this.emitPowerStatusNow();
    this.callbacks.onStateChange?.();
  }

  public setCharging(charging: boolean): void {
    this.charging = charging;
    this.emitPowerStatusNow();
    this.callbacks.onStateChange?.();
  }

  public setTilt(x: number, y: number): void {
    this.tiltX = clamp(Math.round(x * 100) / 100, -1, 1);
    this.tiltY = clamp(Math.round(y * 100) / 100, -1, 1);
    this.tiltDirty = true;
    if (this.imuStreamActive() && !this.autoWave) {
      this.pumpImuFrame(performance.now() * 0.001, true);
    }
    this.callbacks.onStateChange?.();
  }

  public setAutoWave(enabled: boolean): void {
    this.autoWave = enabled;
    this.tiltDirty = true;
    this.callbacks.onStateChange?.();
  }

  public setAudioEnabled(enabled: boolean): void {
    this.audioEnabled = enabled;
    if (enabled) {
      this.ensureAudioContext();
    }
    this.callbacks.onStateChange?.();
  }

  /**
   * Emits a power status update to whichever runtime stream is currently subscribed.
   */
  public emitPowerStatusNow(): void {
    const snap = this.getPowerSnapshot();
    if (this.mode === "js") {
      if (this.jsPowerEmitter) {
        this.jsPowerEmitter(snap);
        this.recordLog(
          "stream_emit",
          "m5.power",
          "status",
          `${snap.batteryPct}% · ${snap.voltageMv}mV${snap.charging ? " · USB" : ""}`,
        );
        this.externalEventNotifier?.();
      }
    } else if (this.wasmPowerActive && this.wasmBridge) {
      this.wasmBridge.emitStreamEvent("m5.power", "status", JSON.stringify(snap));
      this.recordLog(
        "stream_emit",
        "m5.power",
        "status",
        `${snap.batteryPct}% · ${snap.voltageMv}mV${snap.charging ? " · USB" : ""}`,
      );
    } else if (this.wasmPowerActive) {
      this.pendingWasmPowerEmit = true;
    }
  }

  /**
   * Flushes any deferred WASM power status update (e.g. triggered right on stream_start).
   */
  public flushPendingWasmStreams(): void {
    if (this.mode !== "wasm" || !this.wasmBridge) return;
    if (this.pendingWasmPowerEmit && this.wasmPowerActive) {
      this.pendingWasmPowerEmit = false;
      this.emitPowerStatusNow();
    }
  }

  /**
   * Pumps one 60 Hz IMU sample into the active runtime if `m5.imu.samples` is subscribed.
   * Returns true if a sample was emitted.
   */
  public pumpImuFrame(timeSec: number, force = false): boolean {
    if (!this.imuStreamActive()) return false;
    if (!this.autoWave && !this.tiltDirty && !force) return false;
    this.tiltDirty = false;

    let ax: number;
    let ay: number;
    let gx: number;
    let gy: number;
    let gz: number;

    if (this.autoWave) {
      const waveX = Math.sin(timeSec * 1.75) * 0.52 + Math.cos(timeSec * 0.67) * 0.22;
      const waveY = Math.cos(timeSec * 1.32) * 0.48 + Math.sin(timeSec * 2.15) * 0.16;
      ax = clamp(this.tiltX + waveX, -1.15, 1.15);
      ay = clamp(this.tiltY + waveY, -1.15, 1.15);
      gx = Math.cos(timeSec * 1.75) * 35;
      gy = -Math.sin(timeSec * 1.32) * 32;
      gz = Math.sin(timeSec * 2.4) * 48 + Math.cos(timeSec * 0.9) * 24;
    } else {
      ax = this.tiltX;
      ay = this.tiltY;
      gx = 0;
      gy = 0;
      gz = 0;
    }

    const horizSq = Math.min(0.96, ax * ax * 0.45 + ay * ay * 0.45);
    const az = Math.sqrt(Math.max(0.04, 1.0 - horizSq));

    const sample: ImuSample = {
      ax: Math.round(ax * 1000) / 1000,
      ay: Math.round(ay * 1000) / 1000,
      az: Math.round(az * 1000) / 1000,
      gx: Math.round(gx * 10) / 10,
      gy: Math.round(gy * 10) / 10,
      gz: Math.round(gz * 10) / 10,
    };

    this.lastImuSample = sample;
    this.imuSamplesEmitted += 1;

    if (this.mode === "js") {
      this.jsImuEmitter?.(sample);
      this.externalEventNotifier?.();
    } else if (this.wasmBridge) {
      this.wasmBridge.emitStreamEvent("m5.imu", "samples", JSON.stringify(sample));
    }
    return true;
  }

  /**
   * Handles port callbacks coming out of `quickjs-oxide-web` `UiSession`.
   */
  public handleWasmPortCall(
    kind: "command" | "request" | "stream_start" | "stream_stop",
    port: string,
    op: string,
    reqId: number,
    argsJson: string,
  ): void {
    const args = parseArgsJson(argsJson);

    if (kind === "command") {
      this.executeCommand(port, op, args);
      return;
    }

    if (kind === "request") {
      if (port === "m5.rtc" && op === "read") {
        const snap = this.getRtcSnapshot();
        this.recordLog(
          "request",
          port,
          op,
          `#${reqId} -> ${String(snap.hour).padStart(2, "0")}:${String(snap.minute).padStart(2, "0")}:${String(snap.second).padStart(2, "0")}`,
        );
        this.wasmBridge?.deliverRequestJson(reqId, true, JSON.stringify(snap));
        return;
      }

      if (port === "data.fs" && op === "readText") {
        const filePath = String(args[0] ?? "");
        const content = this.readFileText(filePath);
        this.recordLog(
          "request",
          port,
          op,
          `#${reqId} ${filePath} -> ${content === null ? "null" : `${content.length}B`}`,
        );
        this.wasmBridge?.deliverRequestJson(reqId, true, JSON.stringify(content));
        return;
      }

      this.recordLog("request", port, op, `#${reqId} (unhandled)`);
      this.wasmBridge?.deliverRequestJson(reqId, false, JSON.stringify("unhandled request"));
      return;
    }

    if (kind === "stream_start") {
      this.recordLog("stream_start", port, op, "subscribed");
      if (port === "m5.imu" && op === "samples") {
        this.wasmImuActive = true;
        this.tiltDirty = true;
      } else if (port === "m5.power" && op === "status") {
        this.wasmPowerActive = true;
        this.pendingWasmPowerEmit = true;
      }
      this.callbacks.onStateChange?.();
      return;
    }

    if (kind === "stream_stop") {
      this.recordLog("stream_stop", port, op, "unsubscribed");
      if (port === "m5.imu" && op === "samples") {
        this.wasmImuActive = false;
      } else if (port === "m5.power" && op === "status") {
        this.wasmPowerActive = false;
        this.pendingWasmPowerEmit = false;
      }
      this.callbacks.onStateChange?.();
    }
  }

  // -------------------------------------------------------------------------
  // Shared Peripheral Command Implementations
  // -------------------------------------------------------------------------

  private executeCommand(port: string, op: string, args: unknown[]): void {
    if (port === "m5.buzzer" && op === "beep") {
      const hz = Number(args[0] ?? 1320);
      const ms = Number(args[1] ?? 25);
      const summary = `${Math.round(hz)} Hz · ${Math.round(ms)} ms`;
      this.lastBuzzerSummary = summary;
      this.recordLog("command", port, op, summary);
      this.playTone(hz, ms);
      this.callbacks.onBuzzerFlash?.(summary, Math.max(120, ms + 80));
      this.callbacks.onStateChange?.();
      return;
    }

    if (port === "m5.buzzer" && op === "alarmTone") {
      const patternId = Number(args[0] ?? 1);
      const summary = `Alarm Pattern #${patternId}`;
      this.lastBuzzerSummary = summary;
      this.recordLog("command", port, op, summary);
      this.playAlarmPattern(patternId);
      this.callbacks.onBuzzerFlash?.(summary, 520);
      this.callbacks.onStateChange?.();
      return;
    }

    if (port === "m5.vibe" && op === "pulse") {
      const dutyPct = Number(args[0] ?? 65);
      const ms = Number(args[1] ?? 20);
      const summary = `${Math.round(dutyPct)}% · ${Math.round(ms)} ms`;
      this.lastVibeSummary = summary;
      this.recordLog("command", port, op, summary);
      this.callbacks.onVibeFlash?.(summary, Math.max(140, ms + 90));
      this.callbacks.onStateChange?.();
      return;
    }

    if (port === "m5.rtc" && op === "write") {
      const hour = clamp(Math.floor(Number(args[0] ?? 0)), 0, 23);
      const minute = clamp(Math.floor(Number(args[1] ?? 0)), 0, 59);
      const second = clamp(Math.floor(Number(args[2] ?? 0)), 0, 59);
      const real = readBrowserRtcSnapshot();
      const targetSec = hour * 3600 + minute * 60 + second;
      const realSec = real.hour * 3600 + real.minute * 60 + real.second;
      this.rtcOffsetMs = (targetSec - realSec) * 1000;
      this.recordLog(
        "command",
        port,
        op,
        `${String(hour).padStart(2, "0")}:${String(minute).padStart(2, "0")}:${String(second).padStart(2, "0")}`,
      );
      this.callbacks.onStateChange?.();
      return;
    }

    if (port === "m5.power" && op === "setBrightness") {
      const pct = clamp(Math.round(Number(args[0] ?? 80)), 10, 100);
      this.brightness = pct;
      this.recordLog("command", port, op, `${pct}%`);
      this.callbacks.onStateChange?.();
      return;
    }

    if (port === "m5.power" && op === "setVolume") {
      const pct = clamp(Math.round(Number(args[0] ?? 70)), 0, 100);
      this.volume = pct;
      this.recordLog("command", port, op, `${pct}%`);
      this.callbacks.onStateChange?.();
      return;
    }

    if (port === "data.fs" && op === "writeText") {
      const filePath = String(args[0] ?? "");
      const content = String(args[1] ?? "");
      this.writeFileText(filePath, content);
      this.recordLog("command", port, op, `${filePath} (${content.length}B)`);
      this.callbacks.onStateChange?.();
      return;
    }

    this.recordLog("command", port, op, JSON.stringify(args));
  }

  private buildJsPorts(): Record<string, PortImplementation> {
    return {
      "m5.buzzer": {
        beep: (hz: number, ms: number) => {
          this.executeCommand("m5.buzzer", "beep", [hz, ms]);
        },
        alarmTone: (patternId: number) => {
          this.executeCommand("m5.buzzer", "alarmTone", [patternId]);
        },
      },
      "m5.vibe": {
        pulse: (dutyPct: number, ms: number) => {
          this.executeCommand("m5.vibe", "pulse", [dutyPct, ms]);
        },
      },
      "m5.imu": {
        samples: {
          start: (emit: (sample: ImuSample) => void) => {
            this.jsImuEmitter = emit;
            this.tiltDirty = true;
            this.recordLog("stream_start", "m5.imu", "samples", "subscribed");
            this.callbacks.onStateChange?.();
          },
          stop: () => {
            this.jsImuEmitter = null;
            this.recordLog("stream_stop", "m5.imu", "samples", "unsubscribed");
            this.callbacks.onStateChange?.();
          },
        },
      },
      "m5.rtc": {
        read: (reqId: number, reply: (ok: boolean, val: RtcTimeSnapshot) => void) => {
          const snap = this.getRtcSnapshot();
          this.recordLog(
            "request",
            "m5.rtc",
            "read",
            `#${reqId} -> ${String(snap.hour).padStart(2, "0")}:${String(snap.minute).padStart(2, "0")}:${String(snap.second).padStart(2, "0")}`,
          );
          reply(true, snap);
        },
        write: (hour: number, minute: number, second: number) => {
          this.executeCommand("m5.rtc", "write", [hour, minute, second]);
        },
      },
      "m5.power": {
        status: {
          start: (emit: (status: PowerSnapshot) => void) => {
            this.jsPowerEmitter = emit;
            this.recordLog("stream_start", "m5.power", "status", "subscribed");
            queueMicrotask(() => {
              if (this.jsPowerEmitter === emit) {
                this.emitPowerStatusNow();
              }
            });
            this.callbacks.onStateChange?.();
          },
          stop: () => {
            this.jsPowerEmitter = null;
            this.recordLog("stream_stop", "m5.power", "status", "unsubscribed");
            this.callbacks.onStateChange?.();
          },
        },
        setBrightness: (pct: number) => {
          this.executeCommand("m5.power", "setBrightness", [pct]);
        },
        setVolume: (pct: number) => {
          this.executeCommand("m5.power", "setVolume", [pct]);
        },
      },
      "data.fs": {
        readText: (
          reqId: number,
          path: string,
          reply: (ok: boolean, val: string | null) => void,
        ) => {
          const content = this.readFileText(path);
          this.recordLog(
            "request",
            "data.fs",
            "readText",
            `#${reqId} ${path} -> ${content === null ? "null" : `${content.length}B`}`,
          );
          reply(true, content);
        },
        writeText: (path: string, content: string) => {
          this.executeCommand("data.fs", "writeText", [path, content]);
        },
      },
    };
  }

  private readFileText(path: string): string | null {
    try {
      const fromLs = window.localStorage.getItem(STORAGE_PREFIX + path);
      if (fromLs !== null) {
        this.memoryFiles.set(path, fromLs);
        return fromLs;
      }
    } catch {
      // Fall back to in-memory map if localStorage is blocked
    }
    return this.memoryFiles.has(path) ? this.memoryFiles.get(path)! : null;
  }

  private writeFileText(path: string, content: string): void {
    this.memoryFiles.set(path, content);
    try {
      window.localStorage.setItem(STORAGE_PREFIX + path, content);
    } catch {
      // Ignore quota / privacy errors; memory map remains authoritative
    }
  }

  private ensureAudioContext(): AudioContext | null {
    if (typeof window === "undefined") return null;
    if (!this.audioCtx) {
      const Ctor =
        window.AudioContext ||
        (window as unknown as { webkitAudioContext?: typeof AudioContext }).webkitAudioContext;
      if (!Ctor) return null;
      this.audioCtx = new Ctor();
    }
    if (this.audioCtx.state === "suspended") {
      void this.audioCtx.resume().catch(() => {});
    }
    return this.audioCtx;
  }

  private playTone(hz: number, ms: number): void {
    if (!this.audioEnabled || this.volume <= 0) return;
    const ctx = this.ensureAudioContext();
    if (!ctx) return;

    const now = ctx.currentTime;
    const durationSec = clamp(ms / 1000, 0.012, 0.6);
    const gainLevel = clamp((this.volume / 100) * 0.06, 0.005, 0.08);

    const osc = ctx.createOscillator();
    const gain = ctx.createGain();
    osc.type = "triangle";
    osc.frequency.setValueAtTime(clamp(hz, 180, 4800), now);

    gain.gain.setValueAtTime(0.0001, now);
    gain.gain.linearRampToValueAtTime(gainLevel, now + 0.005);
    gain.gain.exponentialRampToValueAtTime(0.0001, now + durationSec);

    osc.connect(gain);
    gain.connect(ctx.destination);
    osc.start(now);
    osc.stop(now + durationSec + 0.01);
  }

  private playAlarmPattern(patternId: number): void {
    if (!this.audioEnabled || this.volume <= 0) return;
    const notes =
      patternId === 2 ? [1568, 1975, 1568, 2093] : [1318, 1760, 2093];
    notes.forEach((hz, idx) => {
      window.setTimeout(() => this.playTone(hz, 90), idx * 120);
    });
  }

  private recordLog(
    kind: PortCallKind,
    port: string,
    op: string,
    summary: string,
  ): void {
    const entry: PortLogEntry = {
      id: this.nextLogId++,
      timeStr: formatClockStamp(),
      mode: this.mode,
      kind,
      port,
      op,
      summary,
    };
    this.portLogs.unshift(entry);
    if (this.portLogs.length > MAX_PORT_LOGS) {
      this.portLogs.length = MAX_PORT_LOGS;
    }
    this.callbacks.onPortLog?.(entry);
  }
}
