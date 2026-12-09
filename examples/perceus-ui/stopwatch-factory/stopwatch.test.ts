/**
 * Full M5Stack StopWatch Factory (Perceus-UI v1) Acceptance Suite.
 */

import { describe, expect, test } from "bun:test";
import { mountTest } from "../../../packages/perceus-ui/src/test";
import stopwatchApp from "./app";

describe("M5Stack StopWatch (C152) Factory Application — Full Replica Acceptance Suite", () => {
  test("Launcher, WatchFace (x4), Stopwatch 60Hz + laps, FluidBox, FFT, Alarm, Setup, IMU, Wheel, Badge", () => {
    const h = mountTest(stopwatchApp, { viewport: { w: 466, h: 466 }, tickHz: 60 });

    // Initial screen is Launcher focused on Watch Face (index 2)
    expect(h.model().page).toBe("launcher");
    expect(h.find("factory-launcher")).not.toBeNull();

    // Open Watch Face via KEYB, cycle faces via KEYB/KEYA, return Home via A+B
    h.button("B", "click");
    expect(h.model().page).toBe("watch");
    const face0 = h.model().watchFace;
    h.button("B", "click");
    expect(h.model().watchFace).not.toBe(face0);
    h.button("A", "click");
    expect(h.model().watchFace).toBe(face0);
    h.button("A+B", "click");
    expect(h.model().page).toBe("launcher");

    // Step to Stopwatch and run 60Hz chronograph + record lap
    h.button("A", "click");
    h.button("B", "click");
    expect(h.model().page).toBe("stopwatch");
    h.button("B", "click"); // Start
    expect(h.model().swState).toBe(1);
    h.tick(12);
    expect(h.model().swElapsedMs).toBeGreaterThan(150);
    h.button("A", "click"); // Lap
    expect(h.model().swLaps.length).toBe(1);
    h.button("B", "click"); // Pause
    expect(h.model().swState).toBe(2);
    h.button("A+B", "click");
    expect(h.model().page).toBe("launcher");

    // Tour all remaining apps in the launcher carousel cleanly
    const visited = new Set<string>(["watch", "stopwatch"]);
    for (let i = 0; i < 9; i++) {
      h.button("A", "click");
      h.button("B", "click");
      visited.add(h.model().page);
      h.tick(3);
      h.button("A+B", "click");
      expect(h.model().page).toBe("launcher");
    }
    expect(visited.has("fluid")).toBe(true);
    expect(visited.has("alarm")).toBe(true);
    expect(visited.has("badge")).toBe(true);
    expect(visited.has("imu")).toBe(true);
    expect(visited.has("fft")).toBe(true);
    expect(visited.has("wheel")).toBe(true);
    expect(visited.has("setup")).toBe(true);
  });
});
