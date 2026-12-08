import { describe, expect, test } from "bun:test";
import { readdirSync, readFileSync, statSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { mountTest, replay } from "perceus-ui/test";
import stopwatchApp from "./app";
import { SETTINGS_FILE_PATH, imuSpectrum } from "./model";
import { createStopwatchHostPorts } from "./ports.host";
import { WATCH_VIEWPORT } from "./theme";

const APP_DIR = dirname(fileURLToPath(import.meta.url));

function collectAppSourceFiles(dir: string, out: string[] = []): string[] {
  for (const entry of readdirSync(dir)) {
    const full = join(dir, entry);
    const st = statSync(full);
    if (st.isDirectory()) {
      collectAppSourceFiles(full, out);
    } else if (
      (entry.endsWith(".ts") || entry.endsWith(".tsx")) &&
      !entry.endsWith(".host.ts") &&
      !entry.endsWith(".test.ts")
    ) {
      out.push(full);
    }
  }
  return out;
}

describe("M5Stack StopWatch (C152) Factory Application — Acceptance Suite", () => {
  test("Dialect Audit: ZERO module-level mutable bindings (let/var) and ZERO fx.run across all app modules", () => {
    const files = collectAppSourceFiles(APP_DIR);
    expect(files.length).toBeGreaterThanOrEqual(9);

    for (const file of files) {
      const src = readFileSync(file, "utf8");
      expect(/\bfx\.run\s*\(/.test(src)).toBe(false);

      // Track brace depth outside strings/comments to verify 0 top-level `let` or `var`
      let braceDepth = 0;
      const lines = src.split("\n");
      for (let lineNo = 0; lineNo < lines.length; lineNo++) {
        const trimmed = lines[lineNo]!.trim();
        if (
          trimmed.startsWith("//") ||
          trimmed.startsWith("/*") ||
          trimmed.startsWith("*")
        ) {
          continue;
        }
        if (braceDepth === 0) {
          const hasTopLevelMutable = /^(export\s+)?(let|var)\s+/.test(trimmed);
          if (hasTopLevelMutable) {
            throw new Error(
              `PUI701 violation in ${file}:${lineNo + 1}: module-level mutable binding "${trimmed}"`,
            );
          }
        }
        for (let c = 0; c < trimmed.length; c++) {
          const ch = trimmed[c];
          if (ch === "{") braceDepth += 1;
          else if (ch === "}") braceDepth = Math.max(0, braceDepth - 1);
        }
      }
    }
  });

  test("Launcher & PMIC Status Bar: 466x466 carousel swipes, KEYA/KEYB navigation, battery stream & RTC sync", () => {
    const hw = createStopwatchHostPorts({
      initialRtc: {
        hour: 14,
        minute: 35,
        second: 10,
        day: 8,
        month: 12,
        weekday: 2,
      },
    });

    const app = mountTest(stopwatchApp, {
      viewport: WATCH_VIEWPORT,
      ports: hw.ports,
    });

    expect(app.text()).toContain("Watch Face");
    expect(hw.powerStreamActive()).toBe(true);
    expect(hw.imuStreamActive()).toBe(false);

    // Emit live PMIC USB charging event
    hw.emitPower({ batteryPct: 88, charging: true, voltageMv: 4195 });
    app.tick(1);
    expect(app.text()).toContain("⚡ 88%");

    // Open pull-down status drawer and sync RTC hardware clock
    app.press("launcher-status-pill");
    expect(app.text()).toContain("USB Charging");
    app.press("btn-sync-hw");
    app.tick(1);
    expect(app.model().clock.hour).toBe(14);
    expect(app.model().clock.minute).toBe(35);
    app.press("btn-close-drawer");

    // Rotate carousel with physical KEYA & swipe, then launch Stopwatch via KEYB
    app.button("A");
    expect(app.text()).toContain("Stopwatch");
    expect(hw.tonesPlayed.length).toBeGreaterThanOrEqual(1);
    expect(hw.vibesPlayed.length).toBeGreaterThanOrEqual(1);

    app.swipe("page-launcher", "left", 110);
    expect(app.text()).toContain("Timer & Alarms");
    app.swipe("page-launcher", "right", 110);
    expect(app.text()).toContain("Stopwatch");

    app.button("B");
    expect(app.text()).toContain("CHRONOGRAPH");
  });

  test("Watch Face: classic/digital/minimal modes, theme palettes, and 1 Hz clock tick", () => {
    const hw = createStopwatchHostPorts();
    const app = mountTest(stopwatchApp, {
      viewport: WATCH_VIEWPORT,
      ports: hw.ports,
    });

    // Launch Watch Face (carousel index 0)
    app.button("B");
    expect(app.text()).toContain("CLASSIC");
    expect(app.text()).toContain("10:08:00");

    // Advance 3 seconds -> 10:08:03
    app.advance(3050);
    expect(app.text()).toContain("10:08:03");

    // KEYA switches mode: classic -> digital -> minimal
    app.button("A");
    expect(app.text()).toContain("DIGITAL");
    app.button("A");
    expect(app.text()).toContain("MINIMAL");

    // KEYB cycles theme palette and persists to `/spiflash/settings.json`
    app.button("B");
    expect(app.text()).toContain("Cyber Cyan");
    expect(hw.files.has(SETTINGS_FILE_PATH)).toBe(true);
  });

  test("Stopwatch: 60Hz running chronograph, split laps, and fastest/slowest lap highlighting", () => {
    const hw = createStopwatchHostPorts();
    const app = mountTest(stopwatchApp, {
      viewport: WATCH_VIEWPORT,
      ports: hw.ports,
    });

    app.press("dot-stopwatch").press("btn-open-focused-app");
    expect(app.text()).toContain("STOPPED");

    // KEYA starts 60 Hz timer
    app.button("A");
    expect(app.text()).toContain("60Hz RUN");

    // Lap 1 (~300ms), Lap 2 (~150ms -> FAST), Lap 3 (~500ms -> SLOW)
    app.advance(300).button("B");
    app.advance(150).button("B");
    app.advance(500).button("B");

    expect(app.model().stopwatch.laps.length).toBe(3);
    expect(app.text()).toContain("L2 FAST");
    expect(app.text()).toContain("L3 SLOW");

    // Stop via KEYA, then Reset via KEYB
    app.button("A");
    expect(app.text()).toContain("STOPPED");
    app.button("B");
    expect(app.model().stopwatch.elapsedMs).toBe(0);
    expect(app.model().stopwatch.laps.length).toBe(0);
  });

  test("Countdown & Alarms: preset countdown alert modal, buzzer alarm pattern, and daily alarm schedule", () => {
    const hw = createStopwatchHostPorts();
    const app = mountTest(stopwatchApp, {
      viewport: WATCH_VIEWPORT,
      ports: hw.ports,
    });

    app.press("dot-timer_alarm").press("btn-open-focused-app");
    expect(app.text()).toContain("TIMER & ALARMS");

    // Select 1m (60s) preset, start via KEYA, and advance 60s to trigger alert Modal!
    app.press("preset-1m");
    expect(app.text()).toContain("01:00");
    app.button("A");
    app.advance(60500);

    expect(app.model().timerAlarm.ringingTitle).toBe("Countdown Finished!");
    expect(app.text()).toContain("Watch Alert");
    expect(app.text()).toContain("Countdown Finished!");
    expect(hw.alarmPatterns).toContain(1);

    // Dismiss alert Modal with physical KEYA
    app.button("A");
    expect(app.model().timerAlarm.ringingTitle).toBeNull();

    // Switch to Alarms sub-tab, add 08:15 Standup alarm, toggle alarm 1
    app.press("tab-alarms");
    app.press("btn-add-alarm");
    expect(app.model().timerAlarm.alarms.length).toBe(3);
    app.press("alarm-toggle-1");
    expect(app.model().timerAlarm.alarms[0]!.enabled).toBe(false);
  });

  test("IMU & 24-Bar Spectrum: page-scoped BMI270 stream lifecycle, Float32Array spectrum, freeze & zero", () => {
    const hw = createStopwatchHostPorts();
    const app = mountTest(stopwatchApp, {
      viewport: WATCH_VIEWPORT,
      ports: hw.ports,
    });

    // Stream must be OFF on Launcher
    expect(hw.imuStreamActive()).toBe(false);

    // Navigate to IMU & Spectrum page -> stream starts automatically!
    app.press("dot-sensors").press("btn-open-focused-app");
    expect(hw.imuStreamActive()).toBe(true);

    // Feed 3-axis accelerometer + gyro samples
    hw.emitImu({ ax: 0.45, ay: -0.3, az: 0.85, gx: 2, gy: -1, gz: 18 });
    hw.emitImu({ ax: 0.52, ay: -0.25, az: 0.82, gx: 3, gy: 0, gz: 24 });
    app.tick(1);

    expect(app.model().sensors.sampleCount).toBe(2);
    expect(app.model().sensors.rollDeg).not.toBe(0);
    expect(imuSpectrum[0]).toBeGreaterThan(0);
    expect(imuSpectrum[12]).toBeGreaterThan(0);

    // Freeze via KEYA -> incoming sample does not increment sampleCount
    app.button("A");
    expect(app.text()).toContain("FROZEN");
    hw.emitImu({ ax: 0.9, ay: 0.9, az: 0.1, gx: 0, gy: 0, gz: 0 });
    app.tick(1);
    expect(app.model().sensors.sampleCount).toBe(2);

    // Unfreeze via KEYA, Zero-calibrate via KEYB
    app.button("A").button("B");
    expect(app.model().sensors.pitchDeg).toBe(0);
    expect(app.model().sensors.rollDeg).toBe(0);

    // Leave page -> BMI270 stream stops automatically!
    app.press("btn-imu-back");
    expect(hw.imuStreamActive()).toBe(false);
  });

  test("Settings & Full 6-Page Tour Deterministic Replay (`replay(stopwatchApp, tape)`)", () => {
    const hw = createStopwatchHostPorts();
    const app = mountTest(stopwatchApp, {
      viewport: WATCH_VIEWPORT,
      ports: hw.ports,
    });

    // 1. Settings page: sliders, toggles, theme, RTC +1h, 5-tap diagnostics badge
    app.press("dot-settings").press("btn-open-focused-app");
    app.press("settings-brightness-inc");
    expect(hw.brightness).toBe(90);
    app.press("settings-volume-dec");
    expect(hw.volume).toBe(65);
    app.press("palette-amber");
    expect(app.model().settings.palette).toBe("amber");
    app.press("rtc-hour-inc");
    expect(hw.rtc.hour).toBe(11);

    for (let i = 0; i < 5; i++) {
      app.press("settings-version-card");
    }
    expect(app.text()).toContain("Perceus Diagnostics Ready");

    // 2. Return home with A+B hardware chord!
    app.button("A+B");
    expect(app.text()).toContain("Open Settings");

    // 3. Visit Sensors & Stopwatch in same tour
    app.press("dot-sensors").press("btn-open-focused-app");
    hw.emitImu({ ax: 0.25, ay: 0.15, az: 0.95, gx: 1, gy: 1, gz: 8 });
    app.tick(1);
    app.button("A+B");

    app.press("dot-stopwatch").press("btn-open-focused-app");
    app.button("A").advance(120).button("B").button("A");

    // 4. Export complete multi-page hardware tape & replay frame-for-frame with zero live ports!
    const tourTape = app.tape();
    const replayed = replay(stopwatchApp, tourTape);
    expect(replayed.matchedAllFrames).toBe(true);
    expect(replayed.finalChecksum).toBe(app.scene().checksum());
    expect(replayed.finalModel).toEqual(app.model());
  });
});
