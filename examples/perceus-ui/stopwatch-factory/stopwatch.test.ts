/**
 * M5Stack StopWatch Factory acceptance suite.
 */

import { describe, expect, test } from "bun:test";
import { mountTest, run } from "../../../packages/perceus-ui/src/test";
import stopwatchApp from "./app";
import { adjustDraft, askDeleteAlarm, confirmAddAlarm, confirmDeleteAlarm } from "./apps/alarm";
import { adjustDateDraft } from "./apps/setup";
import { lapOrReset, toggleRunning } from "./apps/stopwatch";
import { init, type Model } from "./model";

function withStopwatch(base: Model, patch: Partial<Model["stopwatch"]>): Model {
  return { ...base, stopwatch: { ...base.stopwatch, ...patch } };
}

describe("StopWatch Factory transactions", () => {
  test("stopwatch: start, lap with split, pause, reset", () => {
    const started = run(toggleRunning, init()).model;
    expect(started.stopwatch.status).toBe("running");

    const at1500 = withStopwatch(started, { elapsedMs: 1500 });
    const lap1 = run(lapOrReset, at1500).model;
    const lap2 = run(lapOrReset, withStopwatch(lap1, { elapsedMs: 4000 })).model;
    expect(lap2.stopwatch.laps.map((l) => [l.index, l.splitMs, l.totalMs])).toEqual([
      [2, 2500, 4000],
      [1, 1500, 1500],
    ]);

    const paused = run(toggleRunning, lap2).model;
    expect(paused.stopwatch.status).toBe("paused");
    const reset = run(lapOrReset, paused).model;
    expect(reset.stopwatch.status).toBe("idle");
    expect(reset.stopwatch.elapsedMs).toBe(0);
    expect(reset.stopwatch.laps).toEqual([]);
  });

  test("alarm: add uses fresh ids, delete goes through the pending id", () => {
    const m0 = init();
    const draft = { ...m0, alarm: run(adjustDraft, m0.alarm, -1, 5).model };
    expect(draft.alarm.draft).toEqual({ hour: 6, minute: 35 });

    const added = run(confirmAddAlarm, draft).model;
    const ids = added.alarm.items.map((a) => a.id);
    expect(new Set(ids).size).toBe(ids.length);
    const newest = added.alarm.items[added.alarm.items.length - 1]!;
    expect([newest.hour, newest.minute, newest.enabled]).toEqual([6, 35, true]);

    const asked = run(askDeleteAlarm, added.alarm, 1).model;
    expect(asked.pendingDeleteId).toBe(1);
    const deleted = run(confirmDeleteAlarm, asked).model;
    expect(deleted.pendingDeleteId).toBeNull();
    expect(deleted.items.some((a) => a.id === 1)).toBe(false);
  });

  test("setup: month and day wrap within their ranges", () => {
    const { setup } = init();
    const atDec31 = { ...setup, draft: { ...setup.draft, month: 12, day: 31 } };
    const next = run(adjustDateDraft, atDec31, 1, 1).model.draft;
    expect([next.month, next.day]).toEqual([1, 1]);
    const back = run(adjustDateDraft, atDec31, -12, -31).model.draft;
    expect([back.month, back.day]).toEqual([12, 31]);
  });
});

describe("StopWatch Factory on a headless host", () => {
  test("launcher, watch faces, 60 Hz stopwatch with laps, and a tour of every app", () => {
    const h = mountTest(stopwatchApp, { viewport: { w: 466, h: 466 }, tickHz: 60 });

    // The launcher starts on the Watch Face icon.
    expect(h.model().page).toBe("launcher");
    expect(h.find("factory-launcher")).not.toBeNull();

    // KEYB opens Watch Face; KEYB / KEYA cycle faces; KEYA+KEYB goes home.
    h.button("B", "click");
    expect(h.model().page).toBe("watch");
    expect(h.model().watch.face).toBe("classic");
    h.button("B", "click");
    expect(h.model().watch.face).toBe("flow");
    h.button("A", "click");
    expect(h.model().watch.face).toBe("classic");
    h.button("A+B", "click");
    expect(h.model().page).toBe("launcher");

    // Stopwatch: start, run 12 frames, lap, pause.
    h.button("A", "click");
    h.button("B", "click");
    expect(h.model().page).toBe("stopwatch");
    h.button("B", "click");
    expect(h.model().stopwatch.status).toBe("running");
    h.tick(12);
    expect(h.model().stopwatch.elapsedMs).toBeGreaterThan(150);
    h.button("A", "click");
    expect(h.model().stopwatch.laps.length).toBe(1);
    h.button("B", "click");
    expect(h.model().stopwatch.status).toBe("paused");
    h.button("A+B", "click");
    expect(h.model().page).toBe("launcher");

    // Visit every remaining app through the carousel and come back each time.
    const visited = new Set<string>(["watch", "stopwatch"]);
    for (let i = 0; i < 9; i++) {
      h.button("A", "click");
      h.button("B", "click");
      visited.add(h.model().page);
      h.tick(3);
      h.button("A+B", "click");
      expect(h.model().page).toBe("launcher");
    }
    for (const page of ["fluid", "alarm", "badge", "imu", "fft", "wheel", "setup"]) {
      expect(visited.has(page)).toBe(true);
    }
  });
});
