import { describe, expect, test } from "bun:test";
import { encode } from "perceus-ui";
import { mountTest, replay, run } from "perceus-ui/test";

import counterApp, {
  decrement,
  increment,
  init as initCounter,
} from "../../../examples/perceus-ui/tutorials/01-counter";
import todoApp, {
  add as addTodo,
  init as initTodo,
} from "../../../examples/perceus-ui/tutorials/02-todo";
import tabsDialogApp from "../../../examples/perceus-ui/tutorials/03-tabs-dialog";
import timerSubsApp from "../../../examples/perceus-ui/tutorials/04-timer-subs";
import asyncPortsApp, {
  type SearchHit,
} from "../../../examples/perceus-ui/tutorials/05-async-ports";
import navTutorialApp from "../../../examples/perceus-ui/tutorials/06-navigation";
import spectrumApp, {
  spectrum,
} from "../../../examples/perceus-ui/tutorials/07-spectrum-workspace";
import sharedOutletsApp from "../../../examples/perceus-ui/tutorials/08-shared-outlets";

import operationsBenchApp from "../../../examples/perceus-ui/benchmarks/operations";
import heroBenchApp from "../../../examples/perceus-ui/benchmarks/hero";
import statsBenchApp, {
  frameTimeHistory,
} from "../../../examples/perceus-ui/benchmarks/stats";
import musicBenchApp, {
  eqBars,
} from "../../../examples/perceus-ui/benchmarks/music";

describe("Graded Tutorials (01..07)", () => {
  test("01-counter: pure tx run, conditional styles, step multiplier, and deterministic replay", () => {
    const pure = run(increment, initCounter());
    expect(pure.model.count).toBe(1);
    const pure2 = run(decrement, pure.model);
    expect(pure2.model.count).toBe(0);

    const app = mountTest(counterApp);
    expect(app.text()).toContain("Count: 0");
    app.press("btn-inc").press("step-5").press("btn-inc").press("btn-dec");
    expect(app.model().count).toBe(1);
    app.press("btn-inc");
    expect(app.text()).toContain("Count: 6");

    const tape = app.tape();
    const rep = replay(counterApp, tape);
    expect(rep.matchedAllFrames).toBe(true);
    expect(rep.finalModel.count).toBe(6);
  });

  test("02-todo: TextInput draft, For key/where filters, Kv port put/get, and tape replay", () => {
    // Pure transaction check (`programming-model.md` Section 15)
    const pure = run(addTodo, initTodo(), "buy milk");
    expect(pure.model.items.length).toBe(1);
    expect(pure.commands.length).toBe(1);
    expect(pure.commands[0]!.port).toBe("data.kv");

    const kvStore = new Map<string, string>();
    const app = mountTest(todoApp, {
      ports: {
        "data.kv": {
          put(key: string, val: string) {
            kvStore.set(key, val);
          },
          get(_reqId: number, key: string, reply: (ok: boolean, val: string | null) => void) {
            reply(true, kvStore.get(key) ?? null);
          },
        },
      },
    });

    expect(app.text()).toContain("Nothing yet");
    app.type("buy milk").submit();
    app.type("ship perceus-ui").submit();
    expect(app.text()).toContain("2 left");

    // Toggle "buy milk" done
    app.press("todo-row-1");
    expect(app.text()).toContain("1 left");

    // Filter active vs done
    app.press("filter-active");
    expect(app.text()).not.toContain("buy milk");
    expect(app.text()).toContain("ship perceus-ui");

    app.press("filter-all");
    app.press("btn-clear-done");
    expect(app.model().items.length).toBe(1);
    expect(kvStore.has("todos")).toBe(true);

    // Replay suppresses live Kv port and reproduces exact scene checksums
    const tape = app.tape();
    const rep = replay(todoApp, tape);
    expect(rep.matchedAllFrames).toBe(true);
  });

  test("03-tabs-dialog: Tabs keepAlive preserves Accordion local state & Modal Portal overlay", () => {
    const app = mountTest(tabsDialogApp);
    app.press("slider-brightness-inc");
    expect(app.model().brightness).toBe(80);

    // Switch to FAQ tab and open Accordion (local transient state)
    app.press("tab-faq");
    expect(app.text()).not.toContain("zero virtual DOM");
    app.press("acc-why");
    expect(app.text()).toContain("zero virtual DOM");

    // Switch away to About tab and back to FAQ: keepAlive preserves Accordion open state!
    app.press("tab-about");
    expect(app.text()).not.toContain("zero virtual DOM");
    app.press("tab-faq");
    expect(app.text()).toContain("zero virtual DOM");

    // Return to Controls, open Modal in Portal, and confirm reset
    app.press("tab-controls");
    app.press("btn-open-reset");
    expect(app.text()).toContain("Confirm Reset");
    app.press("btn-confirm-reset");
    expect(app.model().brightness).toBe(50);
    expect(app.model().haptics).toBe(false);
    expect(app.model().resetCount).toBe(1);
  });

  test("04-timer-subs: hardware buttons A/B, sub.every timer, and sub.after restartOn banner", () => {
    const app = mountTest(timerSubsApp);
    expect(app.text()).toContain("00:00.00");

    // Press physical button A to start timer
    app.button("A");
    expect(app.text()).toContain("Timer started");
    app.advance(250);
    expect(app.model().elapsedMs).toBeGreaterThanOrEqual(200);

    // Press physical button B while running to record lap (restarts 2000ms banner timer)
    app.button("B");
    expect(app.model().laps.length).toBe(1);
    expect(app.text()).toContain("Lap 1 recorded");

    // Pause via A, wait 2100ms so banner auto-dismisses
    app.button("A");
    app.advance(2200);
    expect(app.model().bannerText).toBeNull();

    // Reset via B while paused
    app.button("B");
    expect(app.model().elapsedMs).toBe(0);
    expect(app.model().laps.length).toBe(0);

    const rep = replay(timerSubsApp, app.tape());
    expect(rep.matchedAllFrames).toBe(true);
  });

  test("05-async-ports: sub.task cancels stale requests on query change & ErrorBoundary recovers", () => {
    const pendingReplies: Array<{
      reqId: number;
      term: string;
      reply: (ok: boolean, val: string) => void;
    }> = [];

    const app = mountTest(asyncPortsApp, {
      ports: {
        "net.search": {
          query(reqId: number, term: string, reply: (ok: boolean, val: string) => void) {
            pendingReplies.push({ reqId, term, reply });
          },
        },
      },
    });

    // Type "ox" -> starts task #1; then type "ide" -> cancels task #1 and starts task #2!
    app.type("ox");
    app.type("ide");
    expect(pendingReplies.length).toBe(2);
    expect(pendingReplies[0]!.term).toBe("ox");
    expect(pendingReplies[1]!.term).toBe("oxide");

    // Deliver stale task #1 AFTER task #2 was started -> MUST BE IGNORED!
    const staleHits: SearchHit[] = [{ id: 99, title: "Stale Hit", score: 1 }];
    pendingReplies[0]!.reply(true, encode(staleHits));
    app.tick(1);
    expect(app.text()).toContain("Searching...");
    expect(app.text()).not.toContain("Stale Hit");

    // Deliver current task #2 -> updates AsyncData to "ready"
    const freshHits: SearchHit[] = [{ id: 1, title: "quickjs-oxide", score: 100 }];
    pendingReplies[1]!.reply(true, encode(freshHits));
    app.tick(1);
    expect(app.text()).toContain("quickjs-oxide");
    expect(app.text()).toContain("1 hits");

    // Replay deterministic tape
    const rep = replay(asyncPortsApp, app.tape());
    expect(rep.matchedAllFrames).toBe(true);
  });

  test("06-navigation: Stack keepAlive={2} preserves Home local filter across Detail push/pop & Back key", () => {
    const app = mountTest(navTutorialApp);
    expect(app.text()).toContain("Interval Trainer");

    // Toggle local `showStarredOnly` filter on Home page
    app.press("btn-toggle-filter");
    expect(app.text()).not.toContain("Interval Trainer");
    expect(app.text()).toContain("Chronograph Dial");

    // Push Detail page -> Home page detaches from scene tree
    app.press("catalog-item-1");
    expect(app.text()).toContain("Category: Watchface");
    expect(app.text()).not.toContain("App Catalog");

    // Press physical Back button -> pops Detail and restores Home WITH local filter intact!
    app.button("Back");
    expect(app.text()).toContain("App Catalog");
    expect(app.text()).not.toContain("Interval Trainer");
  });

  test("07-spectrum-workspace: 60Hz Float32Array workspace updates & replays deterministically", () => {
    const app = mountTest(spectrumApp);
    app.advance(100);
    expect(app.model().frameCount).toBeGreaterThanOrEqual(5);
    expect(spectrum[0]).toBeGreaterThan(0);

    app.press("btn-impulse");
    expect(app.model().peakDb).toBe(120);

    const tape = app.tape();
    const rep = replay(spectrumApp, tape);
    expect(rep.matchedAllFrames).toBe(true);
  });

  test("08-shared-outlets: Shared<T> & Json islands, *.plain.ts helper, share/pack crossings, derived <For>, and Layer 7 self-replay", () => {
    const app = mountTest(sharedOutletsApp);
    expect(app.text()).toContain("3 matches");
    expect(app.text()).toContain("Selected: Ada Lovelace [ir, perceus]");
    expect(app.text()).toContain("ALL PINNED");

    // Filter via ordinary `searchDirectory` in `08-shared-helpers.plain.ts`
    app.press("dir-search-input").type("grace");
    expect(app.text()).toContain("1 matches");
    app.press("dir-hit-2");
    expect(app.text()).toContain("Selected: Grace Hopper [esp32, linker]");

    // Clear filter, add member via `share(...)`, and import notes via `pack<PinnedNote[]>(...)`
    app.type("", { replace: true });
    app.press("btn-add-alan").press("btn-import-batch");
    expect(app.model().directory.length).toBe(4);
    expect(app.model().notes.length).toBe(3);
    expect(app.text()).toContain("SOME PINNED");

    // Verify deterministic Layer 7 tape self-replay
    const rep = app.verifyReplay();
    expect(rep.matchedAllFrames).toBe(true);
    expect(rep.finalModel.directory.length).toBe(4);
  });
});

describe("Cross-Framework Benchmark Workloads (operations, hero, stats, music)", () => {
  test("operations benchmark: create 100/1000, partial 10th update, select, swap, remove, append, clear", () => {
    const app = mountTest(operationsBenchApp);
    app.press("op-create-100");
    expect(app.model().rows.length).toBe(100);

    app.press("op-update-10th");
    expect(app.model().rows[0]!.label.endsWith("!!!")).toBe(true);
    expect(app.model().rows[1]!.label.endsWith("!!!")).toBe(false);
    expect(app.model().rows[10]!.label.endsWith("!!!")).toBe(true);

    const secondIdBefore = app.model().rows[1]!.id;
    const nearEndIdBefore = app.model().rows[98]!.id;
    app.press("op-swap");
    expect(app.model().rows[1]!.id).toBe(nearEndIdBefore);
    expect(app.model().rows[98]!.id).toBe(secondIdBefore);

    app.press("bench-row-1");
    expect(app.model().selectedId).toBe(1);

    app.press("bench-del-1");
    expect(app.model().rows.length).toBe(99);
    expect(app.model().selectedId).toBe(0);

    app.press("op-append-100");
    expect(app.model().rows.length).toBe(199);

    app.press("op-create-1000");
    expect(app.model().rows.length).toBe(1000);

    app.press("op-clear");
    expect(app.model().rows.length).toBe(0);
  });

  test("hero benchmark: live telemetry pulse, theme toggle, power profile, and service toggles", () => {
    const app = mountTest(heroBenchApp);
    app.advance(550);
    expect(app.model().ticks).toBeGreaterThanOrEqual(2);

    app.press("mode-turbo").press("hero-theme-btn").press("service-row-4");
    expect(app.model().powerMode).toBe("turbo");
    expect(app.model().highContrast).toBe(true);
    expect(app.model().services[3]!.online).toBe(true);

    const rep = replay(heroBenchApp, app.tape());
    expect(rep.matchedAllFrames).toBe(true);
  });

  test("stats benchmark: numeric workspace bar chart, ring event truncation, and severity filter", () => {
    const app = mountTest(statsBenchApp);
    app.advance(1850);
    // Bounded to at most 16 log entries
    expect(app.model().events.length).toBeLessThanOrEqual(16);
    expect(frameTimeHistory[frameTimeHistory.length - 1]).toBeGreaterThan(0);

    app.press("filter-log-warn");
    expect(app.model().filterLevel).toBe("warn");
    app.press("btn-clear-events");
    expect(app.model().events.length).toBe(0);
  });

  test("music benchmark: transport, shuffle PRNG, equalizer workspace, and track like sub-tx", () => {
    const app = mountTest(musicBenchApp);
    app.advance(2100);
    expect(app.model().positionSec).toBeGreaterThanOrEqual(44);
    expect(eqBars[0]).toBeGreaterThan(0);

    app.press("track-like-2");
    expect(app.model().queue[1]!.liked).toBe(true);

    app.press("music-shuffle").press("music-next");
    expect(app.model().positionSec).toBe(0);

    const rep = replay(musicBenchApp, app.tape());
    expect(rep.matchedAllFrames).toBe(true);
  });
});
