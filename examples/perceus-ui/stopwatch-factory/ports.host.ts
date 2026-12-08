/**
 * Simulated Host Module (`.host.ts`) for M5Stack StopWatch Peripherals.
 *
 * Used by desktop simulator previews and `perceus-ui/test` smoke tapes.
 * Host modules (`.host.ts`) sit outside the linear application bundle and own
 * the simulated hardware state (`docs/perceus-ui/programming-model.md` Section 2).
 */

import type { PortImplementation } from "perceus-ui";
import type { ImuSample, PowerSnapshot, RtcTimeSnapshot } from "./ports";

export interface SimulatedWatchHardware {
  readonly ports: Record<string, PortImplementation>;
  readonly files: Map<string, string>;
  readonly tonesPlayed: Array<{ readonly hz: number; readonly ms: number }>;
  readonly alarmPatterns: number[];
  readonly vibesPlayed: Array<{ readonly dutyPct: number; readonly ms: number }>;
  brightness: number;
  volume: number;
  rtc: RtcTimeSnapshot;
  imuStreamActive(): boolean;
  powerStreamActive(): boolean;
  emitImu(sample: ImuSample): void;
  emitPower(status: PowerSnapshot): void;
}

export function createStopwatchHostPorts(options?: {
  readonly initialRtc?: RtcTimeSnapshot;
  readonly initialFiles?: Readonly<Record<string, string>>;
}): SimulatedWatchHardware {
  const files = new Map<string, string>();
  if (options?.initialFiles) {
    for (const [k, v] of Object.entries(options.initialFiles)) {
      files.set(k, v);
    }
  }

  const tonesPlayed: Array<{ readonly hz: number; readonly ms: number }> = [];
  const alarmPatterns: number[] = [];
  const vibesPlayed: Array<{ readonly dutyPct: number; readonly ms: number }> = [];

  let imuEmitter: ((sample: ImuSample) => void) | null = null;
  let powerEmitter: ((status: PowerSnapshot) => void) | null = null;

  const hw: SimulatedWatchHardware = {
    files,
    tonesPlayed,
    alarmPatterns,
    vibesPlayed,
    brightness: 80,
    volume: 70,
    rtc: options?.initialRtc ?? {
      hour: 10,
      minute: 8,
      second: 30,
      day: 8,
      month: 12,
      weekday: 2,
    },
    imuStreamActive: () => imuEmitter !== null,
    powerStreamActive: () => powerEmitter !== null,
    emitImu(sample: ImuSample) {
      imuEmitter?.(sample);
    },
    emitPower(status: PowerSnapshot) {
      powerEmitter?.(status);
    },
    ports: {
      "m5.buzzer": {
        beep(hz: number, ms: number) {
          tonesPlayed.push({ hz, ms });
        },
        alarmTone(patternId: number) {
          alarmPatterns.push(patternId);
        },
      },
      "m5.vibe": {
        pulse(dutyPct: number, ms: number) {
          vibesPlayed.push({ dutyPct, ms });
        },
      },
      "m5.imu": {
        samples: {
          start(emit) {
            imuEmitter = emit;
          },
          stop() {
            imuEmitter = null;
          },
        },
      },
      "m5.rtc": {
        read(_reqId: number, reply: (ok: boolean, val: RtcTimeSnapshot) => void) {
          reply(true, { ...hw.rtc });
        },
        write(hour: number, minute: number, second: number) {
          hw.rtc = { ...hw.rtc, hour, minute, second };
        },
      },
      "m5.power": {
        status: {
          start(emit) {
            powerEmitter = emit;
          },
          stop() {
            powerEmitter = null;
          },
        },
        setBrightness(pct: number) {
          hw.brightness = pct;
        },
        setVolume(pct: number) {
          hw.volume = pct;
        },
      },
      "data.fs": {
        readText(_reqId: number, path: string, reply: (ok: boolean, val: string | null) => void) {
          reply(true, files.has(path) ? files.get(path)! : null);
        },
        writeText(path: string, content: string) {
          files.set(path, content);
        },
      },
    },
  };

  return hw;
}
