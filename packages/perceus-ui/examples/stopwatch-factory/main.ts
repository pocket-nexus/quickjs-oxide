// M5Stack StopWatch Factory Application — Perceus-UI v4 Composable FBIP Elm Entry Point.
// Device-specific physical button chord (`A+B` held >= 500ms -> `"HOME"`) lives here in
// application code (`pumpKeys`) rather than inside `perceus-ui` core.

import { KeyEventKind, mountPocketElmApp } from "../../src/index";
import { FactoryApp, stopwatchSubscriptions } from "./app";
import { devKeyA, devKeyB, devUptimeMs, flushFactoryRequests, syncFactoryBridge } from "./device";
import { initFactoryTextures } from "./glyphs";
import { StopwatchAppState, createInitialStopwatchState, playKeyFeedback } from "./state";

let prevKeyA: boolean = false;
let prevKeyB: boolean = false;
let chordSinceMs: number = -1;
let chordConsumed: boolean = false;

function pumpStopWatchKeys(
  buttons: number,
  nowMs: number,
  emitKey: (combo: string, event?: KeyEventKind) => void
): void {
  const curA = devKeyA || (buttons & 0x0100) !== 0;
  const curB = devKeyB || (buttons & 0x0200) !== 0;

  if (curA && !prevKeyA) {
    playKeyFeedback("A");
    emitKey("A", "down");
  }
  if (curB && !prevKeyB) {
    playKeyFeedback("B");
    emitKey("B", "down");
  }

  if (curA && curB) {
    if (chordSinceMs < 0) {
      chordSinceMs = nowMs;
    } else if (!chordConsumed && nowMs - chordSinceMs >= 500) {
      chordConsumed = true;
      emitKey("HOME", "click");
    }
  } else {
    chordSinceMs = -1;
  }

  if (!curA && prevKeyA) {
    emitKey("A", "up");
    if (!chordConsumed) {
      emitKey("A", "click");
    }
  }
  if (!curB && prevKeyB) {
    emitKey("B", "up");
    if (!chordConsumed) {
      emitKey("B", "click");
    }
  }

  if (!curA && !curB) {
    chordConsumed = false;
  }
  prevKeyA = curA;
  prevKeyB = curB;
}

mountPocketElmApp<StopwatchAppState>({
  init: createInitialStopwatchState,
  view: FactoryApp,
  subscriptions: stopwatchSubscriptions,
  initHost: initFactoryTextures,
  sync: syncFactoryBridge,
  flush: flushFactoryRequests,
  nowMs: () => devUptimeMs,
  pumpKeys: pumpStopWatchKeys,
});
