// M5Stack Tab5 Factory Demo entry point on `perceus-ui` + `quickjs-oxide`:
// Mounts the retained `ui.*` scene and connects `ui.__mountLinear` so `Tab5State`
// (`HudState` 31-field `PackedStruct` + `windows: WinBox[]` 15-element linear array)
// flows across 30 Hz frames with 100% Perceus reuse and 0 steady-state GC!

import { mountPocketLinearPipeline, pumpPocketTouch } from "../../src/index";
import { flushTab5Requests, syncTab5Bridge } from "./device";
import { TAB5_STEPS, createInitialTab5State } from "./model";
import { TAB5_VIEWS, commitTab5Render, initTab5Ui } from "./views";

function preTab5Frame(
  _buttons: number,
  touchState: number,
  _touchId: number,
  touchX: number,
  touchY: number,
  touchHit: number
): void {
  syncTab5Bridge();
  pumpPocketTouch(touchState, touchX, touchY, touchHit);
}

function postTab5Frame(): void {
  commitTab5Render();
  flushTab5Requests();
}

initTab5Ui();
mountPocketLinearPipeline(
  createInitialTab5State(),
  TAB5_STEPS,
  TAB5_VIEWS,
  preTab5Frame,
  postTab5Frame
);
