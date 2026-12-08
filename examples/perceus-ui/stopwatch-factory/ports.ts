/**
 * Typed Hardware Capability Ports for the M5Stack StopWatch (C152).
 *
 * Maps the board's peripherals (ES8311 audio/buzzer, M5IOE1 vibration PWM,
 * BMI270 6-axis IMU, RX8130CE RTC, M5PM1 PMIC, and SPIFFS/FAT storage) to
 * declarative Perceus-UI v1 ports (`docs/perceus-ui/implementation.md` Section 8.6).
 */

import { command, port, request, stream } from "perceus-ui";

export interface ImuSample {
  readonly ax: number;
  readonly ay: number;
  readonly az: number;
  readonly gx: number;
  readonly gy: number;
  readonly gz: number;
}

export interface RtcTimeSnapshot {
  readonly hour: number;
  readonly minute: number;
  readonly second: number;
  readonly day: number;
  readonly month: number;
  readonly weekday: number;
}

export interface PowerSnapshot {
  readonly batteryPct: number;
  readonly charging: boolean;
  readonly voltageMv: number;
}

export const BuzzerPort = port("m5.buzzer", {
  beep: command<[hz: number, ms: number]>(),
  alarmTone: command<[patternId: number]>(),
});

export const VibePort = port("m5.vibe", {
  pulse: command<[dutyPct: number, ms: number]>(),
});

export const ImuPort = port("m5.imu", {
  samples: stream<ImuSample>(),
});

export const RtcPort = port("m5.rtc", {
  read: request<[], RtcTimeSnapshot>(),
  write: command<[hour: number, minute: number, second: number]>(),
});

export const PowerPort = port("m5.power", {
  status: stream<PowerSnapshot>(),
  setBrightness: command<[pct: number]>(),
  setVolume: command<[pct: number]>(),
});

export const StoragePort = port("data.fs", {
  readText: request<[path: string], string | null>(),
  writeText: command<[path: string, content: string]>(),
});
