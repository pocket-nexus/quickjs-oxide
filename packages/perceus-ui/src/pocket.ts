// Native PocketJS (`globalThis.ui`) Hardware Adapter for Perceus-UI v4:
// - Maps `RenderHost` 1-to-1 onto `ui.createNode / destroyNode / insertBefore / removeChild /
//   setStyle / setProp / replaceText / setImage / animate / cancelAnim / setActive`.
// - Generation-safe 20-bit node handle table + PocketJS-aligned gesture recognizer (explicit
//   `hitRect` region bounds without relying on non-IDF `ui.layoutOf`, preallocated `Int16Array`
//   velocity ring, UIKit pan-slop press preemption, 0 shadow DOM).
// - Connects Composable FBIP Elm apps directly to `ui.__mountLinear` + `ui.__setLinearMask`
//   so `AppState` remains `rc == 1` (`UniqueTree`) in `Roots::linear` with 0 steady-state GC.

import {
  EASING_OUT,
  NODE_ANCHOR,
  RenderHost,
} from "./host";
import {
  Focus,
  KeyEventKind,
  SubBuilder,
  beginSubReconcile,
  dispatchSubKey,
  endSubReconcile,
  reconcileSubs,
  stepSubTimersAndFrames,
} from "./kernel";
import {
  activeSession,
  beginRender,
  bindSessionPressFn,
  bindStaticPress,
  checkNumSlot,
  clearDirtyPaths,
  clearQueuedTxs,
  createUiSession,
  flushSessionFx,
  getSession,
  hasAnyDirtyWork,
  hasSessionPress,
  invokeStaticHandler,
  markAllPathsDirty,
  mountView,
  queuedTxCount,
  triggerSessionPress,
} from "./view";

export interface BoxRect {
  x: number;
  y: number;
  w: number;
  h: number;
}

export type SwipeDir = "left" | "right" | "up" | "down";
export type PanPhase = "start" | "move" | "end";

export interface GestureEvent {
  phase: PanPhase;
  x: number;
  y: number;
  startX: number;
  startY: number;
  dx: number;
  dy: number;
  fdx: number;
  fdy: number;
  stepX: number;
  stepY: number;
  vx: number;
  vy: number;
  localX: number;
  localY: number;
  rx: number;
  ry: number;
  boxW: number;
  boxH: number;
}

// Exact PocketJS `contracts/spec/spec.ts` property IDs
export const POCKET_PROP_WIDTH: number = 1;
export const POCKET_PROP_HEIGHT: number = 2;
export const POCKET_PROP_INSET_T: number = 25;
export const POCKET_PROP_INSET_R: number = 26;
export const POCKET_PROP_INSET_B: number = 27;
export const POCKET_PROP_INSET_L: number = 28;
export const POCKET_PROP_DISPLAY: number = 29;
export const POCKET_PROP_OVERFLOW: number = 30;
export const POCKET_PROP_Z_INDEX: number = 31;
export const POCKET_PROP_HIT_PASS: number = 32;
export const POCKET_PROP_CONTAIN: number = 33;
export const POCKET_PROP_BG_COLOR: number = 64;
export const POCKET_PROP_RADIUS: number = 68;
export const POCKET_PROP_OPACITY: number = 69;
export const POCKET_PROP_BORDER_COLOR: number = 70;
export const POCKET_PROP_BORDER_WIDTH: number = 71;
export const POCKET_PROP_TEXT_COLOR: number = 96;
export const POCKET_PROP_FONT_SLOT: number = 97;
export const POCKET_PROP_TEXT_ALIGN: number = 98;
export const POCKET_PROP_TRANSLATE_X: number = 128;
export const POCKET_PROP_TRANSLATE_Y: number = 129;
export const POCKET_PROP_SCALE: number = 130;
export const POCKET_PROP_ROTATE: number = 131;
export const POCKET_PROP_SCALE_X: number = 132;
export const POCKET_PROP_SCALE_Y: number = 133;
export const POCKET_PROP_ORIGIN_X: number = 134;
export const POCKET_PROP_ORIGIN_Y: number = 135;

// PocketJS `ENUMS.Display`
export const POCKET_DISPLAY_FLEX: number = 0;
export const POCKET_DISPLAY_NONE: number = 1;
export const POCKET_ROOT_ID: number = 1;
export const POCKET_SLOT_MASK: number = 0xfffff;

// Standard PocketJS `BTN` bitmasks (`contracts/spec/spec.ts`)
export const POCKET_BTN_SELECT: number = 0x0001;
export const POCKET_BTN_START: number = 0x0008;
export const POCKET_BTN_UP: number = 0x0010;
export const POCKET_BTN_RIGHT: number = 0x0020;
export const POCKET_BTN_DOWN: number = 0x0040;
export const POCKET_BTN_LEFT: number = 0x0080;
export const POCKET_BTN_L: number = 0x0100;
export const POCKET_BTN_R: number = 0x0200;
export const POCKET_BTN_ZL: number = 0x0400;
export const POCKET_BTN_ZR: number = 0x0800;
export const POCKET_BTN_TRIANGLE: number = 0x1000;
export const POCKET_BTN_CIRCLE: number = 0x2000;
export const POCKET_BTN_CROSS: number = 0x4000;
export const POCKET_BTN_SQUARE: number = 0x8000;
export const POCKET_BTN_CONFIRM: number = POCKET_BTN_CROSS;
export const POCKET_BTN_BACK: number = POCKET_BTN_CIRCLE;

interface NativeUiGlobal {
  createNode: (kind: number) => number;
  destroyNode: (id: number) => void;
  insertBefore: (parent: number, child: number, anchor: number) => void;
  removeChild: (parent: number, child: number) => void;
  setStyle: (id: number, styleId: number) => void;
  setProp: (id: number, propId: number, value: number) => void;
  replaceText: (id: number, text: string) => void;
  setImage: (id: number, handle: number) => void;
  animate?: (
    id: number,
    propId: number,
    to: number,
    durMs: number,
    easing: number,
    delayMs: number
  ) => number;
  cancelAnim?: (animId: number) => void;
  setActive?: (id: number, active: number) => void;
  hitTest?: (x: number, y: number) => number;
  hitTestBounds?: (x: number, y: number) => number;
  __setLinearMask?: (mask: number) => void;
  __textures?: Record<string, number>;
  __mountLinear?: <S>(
    initialState: S,
    stepArg: Array<(state: S) => S>,
    viewArg?: Array<(state: S) => void>,
    preFn?: (
      buttons: number,
      touchState: number,
      touchId: number,
      touchX: number,
      touchY: number,
      touchHit: number
    ) => void,
    postFn?: () => void
  ) => void;
}

function getNativeUi(): NativeUiGlobal {
  return (globalThis as unknown as { ui: NativeUiGlobal }).ui;
}

function hasNativeUi(): boolean {
  return Boolean((globalThis as unknown as { ui?: NativeUiGlobal }).ui);
}

// ---------------------------------------------------------------------------
// Texture registry & dirty-checked image helpers
// ---------------------------------------------------------------------------

const TEXTURE_MAP = new Map<string, number>();

export function initPocketTextures(): void {
  TEXTURE_MAP.clear();
  if (!hasNativeUi()) {
    return;
  }
  const baked = getNativeUi().__textures;
  if (baked) {
    const keys = Object.keys(baked);
    for (let i = 0; i < keys.length; i = i + 1) {
      const k = keys[i];
      TEXTURE_MAP.set(k, baked[k]);
    }
  }
}

export function registerPocketTexture(name: string, handle: number): void {
  TEXTURE_MAP.set(name, handle);
}

export function resolvePocketTexture(name: string): number {
  const h = TEXTURE_MAP.get(name);
  return h !== undefined ? h : -1;
}

export function setStaticImage(ctx: number, nodeId: number, src: string): void {
  setStaticImageHandle(ctx, nodeId, resolvePocketTexture(src));
}

export function setStaticImageHandle(ctx: number, nodeId: number, handle: number): void {
  if (handle < 0) return;
  const host = getSession(ctx).host;
  if (host.setImage) {
    host.setImage(nodeId, handle);
  } else if (hasNativeUi()) {
    getNativeUi().setImage(nodeId, handle);
  }
}

export function patchSessionImageHandle(
  ctx: number,
  numSlot: number,
  nodeId: number,
  handle: number
): void {
  if (handle < 0) return;
  if (checkNumSlot(ctx, numSlot, handle)) {
    const host = getSession(ctx).host;
    if (host.setImage) {
      host.setImage(nodeId, handle);
    } else if (hasNativeUi()) {
      getNativeUi().setImage(nodeId, handle);
    }
  }
}

export function patchSessionImage(
  ctx: number,
  numSlot: number,
  nodeId: number,
  src: string
): void {
  patchSessionImageHandle(ctx, numSlot, nodeId, resolvePocketTexture(src));
}

// ---------------------------------------------------------------------------
// Generation-safe 20-bit Gesture Table (Zero Shadow DOM, Zero `ui.layoutOf`)
// ---------------------------------------------------------------------------

let slotCap: number = 1024;
let NODE_HANDLE: Int32Array = new Int32Array(slotCap);
let NODE_CTX: Int32Array = new Int32Array(slotCap).fill(-1);
let RECT_X: Float32Array = new Float32Array(slotCap);
let RECT_Y: Float32Array = new Float32Array(slotCap);
let RECT_W: Float32Array = new Float32Array(slotCap);
let RECT_H: Float32Array = new Float32Array(slotCap);
let HAS_RECT: Uint8Array = new Uint8Array(slotCap);
const RECT_SLOTS: number[] = [];

// Static handler IDs (`-1` = none) + per-gesture-kind CaptureBank base + fallback closures per 20-bit node slot
let LONG_HID: Int32Array = new Int32Array(slotCap).fill(-1);
let SWIPE_HID: Int32Array = new Int32Array(slotCap).fill(-1);
let PAN_HID: Int32Array = new Int32Array(slotCap).fill(-1);
let PAN_START_HID: Int32Array = new Int32Array(slotCap).fill(-1);
let PAN_MOVE_HID: Int32Array = new Int32Array(slotCap).fill(-1);
let PAN_END_HID: Int32Array = new Int32Array(slotCap).fill(-1);
let GESTURE_INST: Int32Array = new Int32Array(slotCap).fill(-1);
let GESTURE_ELEM: Int32Array = new Int32Array(slotCap).fill(-1);
let LONG_CAP: Int32Array = new Int32Array(slotCap);
let SWIPE_CAP: Int32Array = new Int32Array(slotCap);
let PAN_CAP: Int32Array = new Int32Array(slotCap);
let PAN_START_CAP: Int32Array = new Int32Array(slotCap);
let PAN_MOVE_CAP: Int32Array = new Int32Array(slotCap);
let PAN_END_CAP: Int32Array = new Int32Array(slotCap);

let LONG_FN: Array<(() => void) | undefined> = [];
let SWIPE_FN: Array<((dir: SwipeDir, ev: GestureEvent) => void) | undefined> = [];
let PAN_FN: Array<((ev: GestureEvent) => void) | undefined> = [];
let PAN_START_FN: Array<((ev: GestureEvent) => void) | undefined> = [];
let PAN_MOVE_FN: Array<((ev: GestureEvent) => void) | undefined> = [];
let PAN_END_FN: Array<((ev: GestureEvent) => void) | undefined> = [];

function growPocketI32(src: Int32Array, nextCap: number, fillVal: number = 0): Int32Array {
  const dst = new Int32Array(nextCap);
  if (fillVal !== 0) dst.fill(fillVal);
  dst.set(src);
  return dst;
}

function growPocketF32(src: Float32Array, nextCap: number): Float32Array {
  const dst = new Float32Array(nextCap);
  dst.set(src);
  return dst;
}

function ensurePocketSlotCap(slot: number): void {
  if (slot < slotCap) return;
  const nextCap = Math.max(slot + 256, slotCap * 2);
  NODE_HANDLE = growPocketI32(NODE_HANDLE, nextCap, 0);
  NODE_CTX = growPocketI32(NODE_CTX, nextCap, -1);
  RECT_X = growPocketF32(RECT_X, nextCap);
  RECT_Y = growPocketF32(RECT_Y, nextCap);
  RECT_W = growPocketF32(RECT_W, nextCap);
  RECT_H = growPocketF32(RECT_H, nextCap);
  const nextHas = new Uint8Array(nextCap);
  nextHas.set(HAS_RECT);
  HAS_RECT = nextHas;
  LONG_HID = growPocketI32(LONG_HID, nextCap, -1);
  SWIPE_HID = growPocketI32(SWIPE_HID, nextCap, -1);
  PAN_HID = growPocketI32(PAN_HID, nextCap, -1);
  PAN_START_HID = growPocketI32(PAN_START_HID, nextCap, -1);
  PAN_MOVE_HID = growPocketI32(PAN_MOVE_HID, nextCap, -1);
  PAN_END_HID = growPocketI32(PAN_END_HID, nextCap, -1);
  GESTURE_INST = growPocketI32(GESTURE_INST, nextCap, -1);
  GESTURE_ELEM = growPocketI32(GESTURE_ELEM, nextCap, -1);
  LONG_CAP = growPocketI32(LONG_CAP, nextCap, 0);
  SWIPE_CAP = growPocketI32(SWIPE_CAP, nextCap, 0);
  PAN_CAP = growPocketI32(PAN_CAP, nextCap, 0);
  PAN_START_CAP = growPocketI32(PAN_START_CAP, nextCap, 0);
  PAN_MOVE_CAP = growPocketI32(PAN_MOVE_CAP, nextCap, 0);
  PAN_END_CAP = growPocketI32(PAN_END_CAP, nextCap, 0);
  slotCap = nextCap;
}

function clearNodeGestureSlot(slot: number): void {
  NODE_HANDLE[slot] = 0;
  NODE_CTX[slot] = -1;
  if (HAS_RECT[slot] !== 0) {
    HAS_RECT[slot] = 0;
    const idx = RECT_SLOTS.indexOf(slot);
    if (idx >= 0) RECT_SLOTS.splice(idx, 1);
  }
  LONG_HID[slot] = -1;
  SWIPE_HID[slot] = -1;
  PAN_HID[slot] = -1;
  PAN_START_HID[slot] = -1;
  PAN_MOVE_HID[slot] = -1;
  PAN_END_HID[slot] = -1;
  GESTURE_INST[slot] = -1;
  GESTURE_ELEM[slot] = -1;
  LONG_CAP[slot] = 0;
  SWIPE_CAP[slot] = 0;
  PAN_CAP[slot] = 0;
  PAN_START_CAP[slot] = 0;
  PAN_MOVE_CAP[slot] = 0;
  PAN_END_CAP[slot] = 0;
  if (slot < LONG_FN.length) LONG_FN[slot] = undefined;
  if (slot < SWIPE_FN.length) SWIPE_FN[slot] = undefined;
  if (slot < PAN_FN.length) PAN_FN[slot] = undefined;
  if (slot < PAN_START_FN.length) PAN_START_FN[slot] = undefined;
  if (slot < PAN_MOVE_FN.length) PAN_MOVE_FN[slot] = undefined;
  if (slot < PAN_END_FN.length) PAN_END_FN[slot] = undefined;
}

export function setNodeHitRect(
  ctx: number,
  nodeId: number,
  x: number,
  y: number,
  w: number,
  h: number
): void {
  const slot = nodeId & POCKET_SLOT_MASK;
  ensurePocketSlotCap(slot);
  NODE_HANDLE[slot] = nodeId;
  NODE_CTX[slot] = ctx;
  RECT_X[slot] = x;
  RECT_Y[slot] = y;
  RECT_W[slot] = w > 0 ? w : 1;
  RECT_H[slot] = h > 0 ? h : 1;
  if (HAS_RECT[slot] === 0) {
    HAS_RECT[slot] = 1;
    RECT_SLOTS.push(slot);
  }
}

export function bindNodePressStatic(
  ctx: number,
  nodeId: number,
  handlerId: number,
  instId: number = -1,
  elemIdx: number = -1,
  capBase: number = 0
): void {
  const slot = nodeId & POCKET_SLOT_MASK;
  ensurePocketSlotCap(slot);
  NODE_HANDLE[slot] = nodeId;
  NODE_CTX[slot] = ctx;
  bindStaticPress(ctx, nodeId, handlerId, instId, elemIdx, capBase);
}

export function bindNodePressFn(
  ctx: number,
  nodeId: number,
  fn: (() => void) | undefined
): void {
  const slot = nodeId & POCKET_SLOT_MASK;
  ensurePocketSlotCap(slot);
  NODE_HANDLE[slot] = nodeId;
  NODE_CTX[slot] = ctx;
  bindSessionPressFn(ctx, nodeId, fn);
}

export function bindNodeGestureStatic(
  ctx: number,
  nodeId: number,
  kind: number, // 0=long, 1=swipe, 2=pan, 3=panStart, 4=panMove, 5=panEnd
  handlerId: number,
  instId: number = -1,
  elemIdx: number = -1,
  capBase: number = 0
): void {
  const slot = nodeId & POCKET_SLOT_MASK;
  ensurePocketSlotCap(slot);
  NODE_HANDLE[slot] = nodeId;
  NODE_CTX[slot] = ctx;
  GESTURE_INST[slot] = instId;
  GESTURE_ELEM[slot] = elemIdx;
  if (kind === 0) {
    LONG_HID[slot] = handlerId;
    LONG_CAP[slot] = capBase;
  } else if (kind === 1) {
    SWIPE_HID[slot] = handlerId;
    SWIPE_CAP[slot] = capBase;
  } else if (kind === 2) {
    PAN_HID[slot] = handlerId;
    PAN_CAP[slot] = capBase;
  } else if (kind === 3) {
    PAN_START_HID[slot] = handlerId;
    PAN_START_CAP[slot] = capBase;
  } else if (kind === 4) {
    PAN_MOVE_HID[slot] = handlerId;
    PAN_MOVE_CAP[slot] = capBase;
  } else if (kind === 5) {
    PAN_END_HID[slot] = handlerId;
    PAN_END_CAP[slot] = capBase;
  }
}

function setOptFn<F>(arr: Array<F | undefined>, slot: number, fn: F | undefined): void {
  if (fn === undefined && arr.length === 0) return;
  while (arr.length <= slot) arr.push(undefined);
  arr[slot] = fn;
}

export function bindNodeLongPress(ctx: number, nodeId: number, fn: (() => void) | undefined): void {
  const slot = nodeId & POCKET_SLOT_MASK;
  ensurePocketSlotCap(slot);
  NODE_HANDLE[slot] = nodeId;
  NODE_CTX[slot] = ctx;
  LONG_HID[slot] = -1;
  setOptFn(LONG_FN, slot, fn);
}

export function bindNodeSwipe(
  ctx: number,
  nodeId: number,
  fn: ((dir: SwipeDir, ev: GestureEvent) => void) | undefined
): void {
  const slot = nodeId & POCKET_SLOT_MASK;
  ensurePocketSlotCap(slot);
  NODE_HANDLE[slot] = nodeId;
  NODE_CTX[slot] = ctx;
  SWIPE_HID[slot] = -1;
  setOptFn(SWIPE_FN, slot, fn);
}

export function bindNodePan(
  ctx: number,
  nodeId: number,
  fn: ((ev: GestureEvent) => void) | undefined
): void {
  const slot = nodeId & POCKET_SLOT_MASK;
  ensurePocketSlotCap(slot);
  NODE_HANDLE[slot] = nodeId;
  NODE_CTX[slot] = ctx;
  PAN_HID[slot] = -1;
  setOptFn(PAN_FN, slot, fn);
}

export function bindNodePanStart(
  ctx: number,
  nodeId: number,
  fn: ((ev: GestureEvent) => void) | undefined
): void {
  const slot = nodeId & POCKET_SLOT_MASK;
  ensurePocketSlotCap(slot);
  NODE_HANDLE[slot] = nodeId;
  NODE_CTX[slot] = ctx;
  PAN_START_HID[slot] = -1;
  setOptFn(PAN_START_FN, slot, fn);
}

export function bindNodePanMove(
  ctx: number,
  nodeId: number,
  fn: ((ev: GestureEvent) => void) | undefined
): void {
  const slot = nodeId & POCKET_SLOT_MASK;
  ensurePocketSlotCap(slot);
  NODE_HANDLE[slot] = nodeId;
  NODE_CTX[slot] = ctx;
  PAN_MOVE_HID[slot] = -1;
  setOptFn(PAN_MOVE_FN, slot, fn);
}

export function bindNodePanEnd(
  ctx: number,
  nodeId: number,
  fn: ((ev: GestureEvent) => void) | undefined
): void {
  const slot = nodeId & POCKET_SLOT_MASK;
  ensurePocketSlotCap(slot);
  NODE_HANDLE[slot] = nodeId;
  NODE_CTX[slot] = ctx;
  PAN_END_HID[slot] = -1;
  setOptFn(PAN_END_FN, slot, fn);
}

export function createPocketRenderHost(): RenderHost {
  NODE_HANDLE.fill(0);
  NODE_CTX.fill(-1);
  HAS_RECT.fill(0);
  RECT_SLOTS.length = 0;
  LONG_HID.fill(-1);
  SWIPE_HID.fill(-1);
  PAN_HID.fill(-1);
  PAN_START_HID.fill(-1);
  PAN_MOVE_HID.fill(-1);
  PAN_END_HID.fill(-1);
  GESTURE_INST.fill(-1);
  GESTURE_ELEM.fill(-1);
  LONG_CAP.fill(0);
  SWIPE_CAP.fill(0);
  PAN_CAP.fill(0);
  PAN_START_CAP.fill(0);
  PAN_MOVE_CAP.fill(0);
  PAN_END_CAP.fill(0);
  LONG_FN.length = 0;
  SWIPE_FN.length = 0;
  PAN_FN.length = 0;
  PAN_START_FN.length = 0;
  PAN_MOVE_FN.length = 0;
  PAN_END_FN.length = 0;
  resetPocketTouchState();
  initPocketTextures();

  return {
    createNode(kind: number): number {
      const ui = getNativeUi();
      if (kind === NODE_ANCHOR) {
        const anchor = ui.createNode(0);
        ui.setProp(anchor, POCKET_PROP_DISPLAY, POCKET_DISPLAY_NONE);
        const s = anchor & POCKET_SLOT_MASK;
        ensurePocketSlotCap(s);
        clearNodeGestureSlot(s);
        NODE_HANDLE[s] = anchor;
        return anchor;
      }
      const id = ui.createNode(kind);
      const s = id & POCKET_SLOT_MASK;
      ensurePocketSlotCap(s);
      clearNodeGestureSlot(s);
      NODE_HANDLE[s] = id;
      return id;
    },

    destroyNode(nodeId: number): void {
      if (activePressNode === nodeId) activePressNode = 0;
      if (activeLongNode === nodeId) activeLongNode = 0;
      if (activeSwipeNode === nodeId) activeSwipeNode = 0;
      if (activePanNode === nodeId) activePanNode = 0;
      const s = nodeId & POCKET_SLOT_MASK;
      if (s < slotCap && NODE_HANDLE[s] === nodeId) {
        clearNodeGestureSlot(s);
      }
      getNativeUi().destroyNode(nodeId);
    },

    insertBefore(parentId: number, childId: number, anchorId: number): void {
      const actualParent = parentId === 0 ? POCKET_ROOT_ID : parentId;
      getNativeUi().insertBefore(actualParent, childId, anchorId);
    },

    removeNode(parentId: number, childId: number): void {
      const actualParent = parentId === 0 ? POCKET_ROOT_ID : parentId;
      getNativeUi().removeChild(actualParent, childId);
    },

    setStyle(nodeId: number, styleId: number): void {
      getNativeUi().setStyle(nodeId, styleId);
    },

    setProp(nodeId: number, propId: number, value: number): void {
      getNativeUi().setProp(nodeId, propId, value);
    },

    setText(nodeId: number, text: string): void {
      getNativeUi().replaceText(nodeId, text);
    },

    setImage(nodeId: number, handle: number): void {
      getNativeUi().setImage(nodeId, handle);
    },

    animate(
      nodeId: number,
      propId: number,
      to: number,
      durMs: number,
      easing: number,
      delayMs: number
    ): number {
      const ui = getNativeUi();
      if (ui.animate) {
        return ui.animate(nodeId, propId, to, durMs, easing, delayMs);
      }
      ui.setProp(nodeId, propId, to);
      return 0;
    },

    cancelAnim(animId: number): void {
      const ui = getNativeUi();
      if (ui.cancelAnim) {
        ui.cancelAnim(animId);
      }
    },

    setActive(nodeId: number, active: number): void {
      const ui = getNativeUi();
      if (ui.setActive) {
        ui.setActive(nodeId, active);
      }
    },

    commit(): void {
      // PocketJS commits the retained layout/paint scene automatically at frame end.
    },
  };
}

// ---------------------------------------------------------------------------
// Zero-allocation Gesture Recognizer (PocketJS `gesture-core.ts` contract)
// ---------------------------------------------------------------------------

const HIST_LEN: number = 4;
const HIST_X = new Int16Array(HIST_LEN);
const HIST_Y = new Int16Array(HIST_LEN);
let histCount: number = 0;
let histHead: number = 0;

let activePressNode: number = 0;
let activeLongNode: number = 0;
let activeSwipeNode: number = 0;
let activePanNode: number = 0;
let touchDownX: number = 0;
let touchDownY: number = 0;
let touchDownMs: number = 0;
let touchLastX: number = 0;
let touchLastY: number = 0;
let touchVx: number = 0;
let touchVy: number = 0;
let panClaimed: boolean = false;
let longFired: boolean = false;
let wasDown: boolean = false;
let fallbackMs: number = 0;

const SHARED_GESTURE_EVENT: GestureEvent = {
  phase: "start",
  x: 0,
  y: 0,
  startX: 0,
  startY: 0,
  dx: 0,
  dy: 0,
  fdx: 0,
  fdy: 0,
  stepX: 0,
  stepY: 0,
  vx: 0,
  vy: 0,
  localX: 0,
  localY: 0,
  rx: 0,
  ry: 0,
  boxW: 1,
  boxH: 1,
};

export function resetPocketTouchState(): void {
  activePressNode = 0;
  activeLongNode = 0;
  activeSwipeNode = 0;
  activePanNode = 0;
  panClaimed = false;
  longFired = false;
  wasDown = false;
  histCount = 0;
  histHead = 0;
}

export function resetPocketAdapter(): void {
  resetPocketTouchState();
  NODE_HANDLE.fill(0);
  NODE_CTX.fill(-1);
  HAS_RECT.fill(0);
  RECT_SLOTS.length = 0;
  LONG_HID.fill(-1);
  SWIPE_HID.fill(-1);
  PAN_HID.fill(-1);
  PAN_START_HID.fill(-1);
  PAN_MOVE_HID.fill(-1);
  PAN_END_HID.fill(-1);
  GESTURE_INST.fill(-1);
  GESTURE_ELEM.fill(-1);
  LONG_CAP.fill(0);
  SWIPE_CAP.fill(0);
  PAN_CAP.fill(0);
  PAN_START_CAP.fill(0);
  PAN_MOVE_CAP.fill(0);
  PAN_END_CAP.fill(0);
  LONG_FN.length = 0;
  SWIPE_FN.length = 0;
  PAN_FN.length = 0;
  PAN_START_FN.length = 0;
  PAN_MOVE_FN.length = 0;
  PAN_END_FN.length = 0;
}

function hasLongAt(slot: number): boolean {
  return LONG_HID[slot] >= 0 || (slot < LONG_FN.length && LONG_FN[slot] !== undefined);
}

function hasSwipeAt(slot: number): boolean {
  return SWIPE_HID[slot] >= 0 || (slot < SWIPE_FN.length && SWIPE_FN[slot] !== undefined);
}

function hasPanAt(slot: number): boolean {
  return (
    PAN_HID[slot] >= 0 ||
    PAN_START_HID[slot] >= 0 ||
    PAN_MOVE_HID[slot] >= 0 ||
    PAN_END_HID[slot] >= 0 ||
    (slot < PAN_FN.length && PAN_FN[slot] !== undefined) ||
    (slot < PAN_START_FN.length && PAN_START_FN[slot] !== undefined) ||
    (slot < PAN_MOVE_FN.length && PAN_MOVE_FN[slot] !== undefined) ||
    (slot < PAN_END_FN.length && PAN_END_FN[slot] !== undefined)
  );
}

function hasPressOnSlot(slot: number, nodeId: number): boolean {
  const ctx = NODE_CTX[slot];
  return ctx >= 0 && hasSessionPress(ctx, nodeId);
}

function slotHasAnyHandler(slot: number, nodeId: number): boolean {
  return (
    hasPressOnSlot(slot, nodeId) ||
    hasLongAt(slot) ||
    hasSwipeAt(slot) ||
    hasPanAt(slot)
  );
}

function resolveDirectHitNode(x: number, y: number, hostHit: number): number {
  if (hostHit > 0) {
    const s = hostHit & POCKET_SLOT_MASK;
    if (s < slotCap && NODE_HANDLE[s] === hostHit && slotHasAnyHandler(s, hostHit)) {
      return hostHit;
    }
  }
  if (hasNativeUi()) {
    const ui = getNativeUi();
    if (ui.hitTestBounds) {
      const hb = ui.hitTestBounds(x, y);
      if (hb > 0) {
        const sb = hb & POCKET_SLOT_MASK;
        if (sb < slotCap && NODE_HANDLE[sb] === hb && slotHasAnyHandler(sb, hb)) {
          return hb;
        }
      }
    }
    if (ui.hitTest) {
      const h = ui.hitTest(x, y);
      if (h > 0) {
        const sh = h & POCKET_SLOT_MASK;
        if (sh < slotCap && NODE_HANDLE[sh] === h && slotHasAnyHandler(sh, h)) {
          return h;
        }
      }
    }
  }
  return 0;
}

function resolveGestureOwners(x: number, y: number, hostHit: number): void {
  activePressNode = 0;
  activeLongNode = 0;
  activeSwipeNode = 0;
  activePanNode = 0;

  // 1. Direct node hit (via `hitPass={1}` on inner labels, native `hitTestBounds` returns the button/container directly!)
  const direct = resolveDirectHitNode(x, y, hostHit);
  if (direct > 0) {
    const s = direct & POCKET_SLOT_MASK;
    if (hasPressOnSlot(s, direct)) activePressNode = direct;
    if (hasLongAt(s)) activeLongNode = direct;
    if (hasSwipeAt(s)) activeSwipeNode = direct;
    if (hasPanAt(s)) activePanNode = direct;
  }

  // 2. Explicit `hitRect` owners (last-registered wins, matching PocketJS `gesture-core.ts` UIKit priority;
  //    allows a list/slider container to own pan/swipe over gaps or row buttons without a shadow DOM!).
  for (let i = RECT_SLOTS.length - 1; i >= 0; i = i - 1) {
    const rs = RECT_SLOTS[i];
    const nid = NODE_HANDLE[rs];
    if (nid <= 0 || HAS_RECT[rs] === 0) continue;
    const rx = RECT_X[rs];
    const ry = RECT_Y[rs];
    const rw = RECT_W[rs];
    const rh = RECT_H[rs];
    if (x >= rx && x <= rx + rw && y >= ry && y <= ry + rh) {
      if (activePressNode === 0 && hasPressOnSlot(rs, nid)) activePressNode = nid;
      if (activeLongNode === 0 && hasLongAt(rs)) activeLongNode = nid;
      if (activeSwipeNode === 0 && hasSwipeAt(rs)) activeSwipeNode = nid;
      if (activePanNode === 0 && hasPanAt(rs)) activePanNode = nid;
    }
  }
}

function setNodeActiveVisual(nodeId: number, active: number): void {
  if (nodeId > 0 && hasNativeUi()) {
    const ui = getNativeUi();
    if (ui.setActive) {
      ui.setActive(nodeId, active);
    }
  }
}

function pushTouchHistory(x: number, y: number): void {
  HIST_X[histHead] = x | 0;
  HIST_Y[histHead] = y | 0;
  histHead = (histHead + 1) & (HIST_LEN - 1);
  if (histCount < HIST_LEN) {
    histCount = histCount + 1;
  }
  if (histCount >= 2) {
    const oldestIdx = (histHead - histCount + HIST_LEN) & (HIST_LEN - 1);
    const frames = histCount - 1;
    // Velocity in logical px per virtual second (60Hz ticks, matching `gesture-core.ts`)
    touchVx = ((x - HIST_X[oldestIdx]) * 60.0) / frames;
    touchVy = ((y - HIST_Y[oldestIdx]) * 60.0) / frames;
  } else {
    touchVx = 0;
    touchVy = 0;
  }
}

function fillGestureEvent(nodeId: number, phase: PanPhase, x: number, y: number, fdx: number, fdy: number): void {
  const ev = SHARED_GESTURE_EVENT;
  ev.phase = phase;
  ev.x = x;
  ev.y = y;
  ev.startX = touchDownX;
  ev.startY = touchDownY;
  ev.dx = x - touchDownX;
  ev.dy = y - touchDownY;
  ev.fdx = fdx;
  ev.fdy = fdy;
  ev.stepX = fdx;
  ev.stepY = fdy;
  ev.vx = touchVx;
  ev.vy = touchVy;

  const slot = nodeId & POCKET_SLOT_MASK;
  if (nodeId > 0 && slot < slotCap && NODE_HANDLE[slot] === nodeId && HAS_RECT[slot] !== 0) {
    const bx = RECT_X[slot];
    const by = RECT_Y[slot];
    const bw = RECT_W[slot];
    const bh = RECT_H[slot];
    const lx = x - bx;
    const ly = y - by;
    const rawRx = lx / bw;
    const rawRy = ly / bh;
    ev.localX = lx;
    ev.localY = ly;
    ev.rx = rawRx < 0 ? 0 : rawRx > 1 ? 1 : rawRx;
    ev.ry = rawRy < 0 ? 0 : rawRy > 1 ? 1 : rawRy;
    ev.boxW = bw;
    ev.boxH = bh;
  } else {
    ev.localX = x;
    ev.localY = y;
    ev.rx = 0;
    ev.ry = 0;
    ev.boxW = 1;
    ev.boxH = 1;
  }
}

function cloneGestureEvent(): GestureEvent {
  const e = SHARED_GESTURE_EVENT;
  return {
    phase: e.phase,
    x: e.x,
    y: e.y,
    startX: e.startX,
    startY: e.startY,
    dx: e.dx,
    dy: e.dy,
    fdx: e.fdx,
    fdy: e.fdy,
    stepX: e.stepX,
    stepY: e.stepY,
    vx: e.vx,
    vy: e.vy,
    localX: e.localX,
    localY: e.localY,
    rx: e.rx,
    ry: e.ry,
    boxW: e.boxW,
    boxH: e.boxH,
  };
}

function firePanCallbacks(nodeId: number, phase: PanPhase): void {
  if (nodeId <= 0) return;
  const slot = nodeId & POCKET_SLOT_MASK;
  if (slot >= slotCap || NODE_HANDLE[slot] !== nodeId) return;
  const ctx = NODE_CTX[slot];
  const inst = GESTURE_INST[slot];
  const elem = GESTURE_ELEM[slot];

  if (phase === "start") {
    if (PAN_START_HID[slot] >= 0) {
      invokeStaticHandler(PAN_START_HID[slot], ctx, inst, elem, PAN_START_CAP[slot], cloneGestureEvent());
    } else if (slot < PAN_START_FN.length && PAN_START_FN[slot] !== undefined) {
      (PAN_START_FN[slot] as (ev: GestureEvent) => void)(SHARED_GESTURE_EVENT);
    }
  } else if (phase === "move") {
    if (PAN_MOVE_HID[slot] >= 0) {
      invokeStaticHandler(PAN_MOVE_HID[slot], ctx, inst, elem, PAN_MOVE_CAP[slot], cloneGestureEvent());
    } else if (slot < PAN_MOVE_FN.length && PAN_MOVE_FN[slot] !== undefined) {
      (PAN_MOVE_FN[slot] as (ev: GestureEvent) => void)(SHARED_GESTURE_EVENT);
    }
  } else if (phase === "end") {
    if (PAN_END_HID[slot] >= 0) {
      invokeStaticHandler(PAN_END_HID[slot], ctx, inst, elem, PAN_END_CAP[slot], cloneGestureEvent());
    } else if (slot < PAN_END_FN.length && PAN_END_FN[slot] !== undefined) {
      (PAN_END_FN[slot] as (ev: GestureEvent) => void)(SHARED_GESTURE_EVENT);
    }
  }

  if (PAN_HID[slot] >= 0) {
    invokeStaticHandler(PAN_HID[slot], ctx, inst, elem, PAN_CAP[slot], cloneGestureEvent());
  } else if (slot < PAN_FN.length && PAN_FN[slot] !== undefined) {
    (PAN_FN[slot] as (ev: GestureEvent) => void)(SHARED_GESTURE_EVENT);
  }
}

export function pumpPocketTouch(
  touchState: number,
  touchX: number,
  touchY: number,
  touchHit: number,
  nowMs: number = -1
): void {
  let curMs = nowMs;
  if (curMs < 0) {
    fallbackMs = fallbackMs + 16.6667;
    curMs = fallbackMs;
  }

  if (touchState === 2) {
    if (activePanNode > 0) {
      const cancelPan = activePanNode;
      activePanNode = 0;
      fillGestureEvent(cancelPan, "end", touchLastX, touchLastY, 0, 0);
      firePanCallbacks(cancelPan, "end");
    }
    if (activePressNode > 0) {
      setNodeActiveVisual(activePressNode, 0);
    }
    resetPocketTouchState();
    return;
  }

  if (touchState === 1) {
    if (!wasDown) {
      wasDown = true;
      touchDownX = touchX;
      touchDownY = touchY;
      touchDownMs = curMs;
      touchLastX = touchX;
      touchLastY = touchY;
      panClaimed = false;
      longFired = false;
      histCount = 0;
      histHead = 0;
      pushTouchHistory(touchX, touchY);

      resolveGestureOwners(touchX, touchY, touchHit);
      if (activePressNode > 0) {
        setNodeActiveVisual(activePressNode, 1);
      }
      if (activePanNode > 0) {
        fillGestureEvent(activePanNode, "start", touchX, touchY, 0, 0);
        firePanCallbacks(activePanNode, "start");
      }
    } else {
      const fdx = touchX - touchLastX;
      const fdy = touchY - touchLastY;
      touchLastX = touchX;
      touchLastY = touchY;
      pushTouchHistory(touchX, touchY);

      const dx = touchX - touchDownX;
      const dy = touchY - touchDownY;
      if (!panClaimed && dx * dx + dy * dy > 144) {
        panClaimed = true;
        if (activePressNode > 0) {
          setNodeActiveVisual(activePressNode, 0);
          activePressNode = 0;
        }
        activeLongNode = 0;
      }

      if (!panClaimed && !longFired && activeLongNode > 0 && curMs - touchDownMs >= 400) {
        longFired = true;
        const ls = activeLongNode & POCKET_SLOT_MASK;
        if (ls < slotCap && NODE_HANDLE[ls] === activeLongNode) {
          if (LONG_HID[ls] >= 0) {
            invokeStaticHandler(
              LONG_HID[ls],
              NODE_CTX[ls],
              GESTURE_INST[ls],
              GESTURE_ELEM[ls],
              LONG_CAP[ls]
            );
          } else if (ls < LONG_FN.length && LONG_FN[ls] !== undefined) {
            (LONG_FN[ls] as () => void)();
          }
        }
        if (activePressNode > 0) {
          setNodeActiveVisual(activePressNode, 0);
          activePressNode = 0;
        }
      }

      if (activePanNode > 0 && (fdx !== 0 || fdy !== 0)) {
        fillGestureEvent(activePanNode, "move", touchX, touchY, fdx, fdy);
        firePanCallbacks(activePanNode, "move");
      }
    }
    return;
  }

  if (wasDown) {
    wasDown = false;
    const prevPress = activePressNode;
    const prevSwipe = activeSwipeNode;
    const prevPan = activePanNode;
    activePressNode = 0;
    activeLongNode = 0;
    activeSwipeNode = 0;
    activePanNode = 0;

    if (prevPan > 0) {
      fillGestureEvent(prevPan, "end", touchLastX, touchLastY, 0, 0);
      firePanCallbacks(prevPan, "end");
    }

    let swipeHandled = false;
    if (!longFired && prevSwipe > 0) {
      fillGestureEvent(prevSwipe, "end", touchLastX, touchLastY, 0, 0);
      const adx = SHARED_GESTURE_EVENT.dx < 0 ? -SHARED_GESTURE_EVENT.dx : SHARED_GESTURE_EVENT.dx;
      const ady = SHARED_GESTURE_EVENT.dy < 0 ? -SHARED_GESTURE_EVENT.dy : SHARED_GESTURE_EVENT.dy;
      if (adx >= 50 || ady >= 50) {
        const swSlot = prevSwipe & POCKET_SLOT_MASK;
        if (swSlot < slotCap && NODE_HANDLE[swSlot] === prevSwipe) {
          const dir: SwipeDir =
            adx >= ady
              ? SHARED_GESTURE_EVENT.dx < 0
                ? "left"
                : "right"
              : SHARED_GESTURE_EVENT.dy < 0
                ? "up"
                : "down";
          if (SWIPE_HID[swSlot] >= 0) {
            swipeHandled = true;
            invokeStaticHandler(
              SWIPE_HID[swSlot],
              NODE_CTX[swSlot],
              GESTURE_INST[swSlot],
              GESTURE_ELEM[swSlot],
              SWIPE_CAP[swSlot],
              dir,
              cloneGestureEvent()
            );
          } else if (swSlot < SWIPE_FN.length && SWIPE_FN[swSlot] !== undefined) {
            swipeHandled = true;
            (SWIPE_FN[swSlot] as (d: SwipeDir, e: GestureEvent) => void)(dir, SHARED_GESTURE_EVENT);
          }
        }
      }
    }

    if (prevPress > 0) {
      setNodeActiveVisual(prevPress, 0);
      if (!panClaimed && !longFired && !swipeHandled) {
        const pSlot = prevPress & POCKET_SLOT_MASK;
        if (pSlot < slotCap && NODE_HANDLE[pSlot] === prevPress) {
          const ctx = NODE_CTX[pSlot];
          if (ctx >= 0) {
            triggerSessionPress(ctx, prevPress);
          }
        }
      }
    }
    panClaimed = false;
    longFired = false;
  }
}

export function isPocketTouchDown(): boolean {
  return wasDown;
}

export function pocketTouchX(): number {
  return touchLastX;
}

export function pocketTouchY(): number {
  return touchLastY;
}

// ---------------------------------------------------------------------------
// Standard PocketJS Button Bitmask Pump & `ui.__mountLinear` Elm Pipeline
// ---------------------------------------------------------------------------

function decodeFallbackTouch(
  touches: number[] | undefined,
  hits: number[] | undefined,
  surfaces: number[] | undefined,
  positions: number[] | undefined,
  out: Float64Array
): void {
  out[0] = 0;
  out[1] = 0;
  out[2] = 0;
  out[3] = 0;
  out[4] = 0;
  if (!touches || touches.length === 0) return;
  for (let i = 0; i < touches.length; i = i + 1) {
    if (surfaces && surfaces[i] !== 0) continue;
    const w = touches[i];
    const wide = (w & 0x80000000) !== 0;
    const bits = wide ? 10 : 9;
    const mask = (1 << bits) - 1;
    out[1] = (w >>> (bits * 2)) & 0xff;
    if ((w & 0x40000000) !== 0) {
      out[0] = 2;
      return;
    }
    out[0] = 1;
    if (positions && positions.length >= (i + 1) * 2) {
      out[2] = positions[i * 2];
      out[3] = positions[i * 2 + 1];
    } else {
      out[2] = w & mask;
      out[3] = (w >>> bits) & mask;
    }
    out[4] = hits && i < hits.length ? hits[i] : 0;
    return;
  }
}

const FALLBACK_TOUCH = new Float64Array(5);

export function mountPocketLinearPipeline<S>(
  initialState: S,
  stepFns: Array<(state: S) => S>,
  viewFns: Array<(state: S) => void>,
  preFrame: (
    buttons: number,
    touchState: number,
    touchId: number,
    touchX: number,
    touchY: number,
    touchHit: number
  ) => void,
  postFrame: () => void
): void {
  const ui = getNativeUi();
  if (ui && typeof ui.__mountLinear === "function") {
    ui.__mountLinear(initialState, stepFns, viewFns, preFrame, postFrame);
    return;
  }

  let fallbackState: S = initialState;
  (globalThis as unknown as Record<string, unknown>).frame = function fallbackPipelineFrame(
    buttons: number,
    _analog: number,
    touches?: number[],
    hits?: number[],
    surfaces?: number[],
    _rightAnalog?: number,
    _deltas?: unknown,
    _motion?: unknown,
    _text?: unknown,
    _pointer?: unknown,
    positions?: number[]
  ): void {
    decodeFallbackTouch(touches, hits, surfaces, positions, FALLBACK_TOUCH);
    preFrame(
      buttons,
      FALLBACK_TOUCH[0],
      FALLBACK_TOUCH[1],
      FALLBACK_TOUCH[2],
      FALLBACK_TOUCH[3],
      FALLBACK_TOUCH[4]
    );
    let s = fallbackState;
    for (let i = 0; i < stepFns.length; i = i + 1) {
      s = stepFns[i](s);
    }
    fallbackState = s;
    for (let i = 0; i < viewFns.length; i = i + 1) {
      viewFns[i](s);
    }
    postFrame();
  };
}

export interface PocketButtonBinding {
  mask: number;
  combo: string;
}

const DEFAULT_POCKET_BUTTONS: PocketButtonBinding[] = [
  { mask: POCKET_BTN_UP, combo: "ArrowUp" },
  { mask: POCKET_BTN_DOWN, combo: "ArrowDown" },
  { mask: POCKET_BTN_LEFT, combo: "ArrowLeft" },
  { mask: POCKET_BTN_RIGHT, combo: "ArrowRight" },
  { mask: POCKET_BTN_CONFIRM, combo: "Enter" },
  { mask: POCKET_BTN_BACK, combo: "Escape" },
  { mask: POCKET_BTN_L, combo: "L" },
  { mask: POCKET_BTN_R, combo: "R" },
];

export interface PocketElmAppSpec<S> {
  init: () => S;
  view: (state: Focus<S>, ctx?: number) => void;
  subscriptions?: (state: Focus<S>, sub: SubBuilder) => void;
  step?: (state: S, ctx: number) => S;
  pocketStep?: (state: S) => S;
  pocketView?: (state: S) => void;
  initHost?: () => void;
  sync?: (buttons: number, touchState: number, touchX: number, touchY: number) => void;
  flush?: () => void;
  nowMs?: () => number;
  /** Optional device-specific physical button decoder (keeps custom hardware combos in app code). */
  pumpKeys?: (
    buttons: number,
    nowMs: number,
    emitKey: (combo: string, event?: KeyEventKind) => void
  ) => void;
  buttonBindings?: PocketButtonBinding[];
  maxNodes?: number;
  maxNums?: number;
  maxStrs?: number;
}

export function mountPocketElmApp<S>(spec: PocketElmAppSpec<S>): number {
  if (spec.initHost) {
    spec.initHost();
  }
  const host = createPocketRenderHost();
  const ctx = createUiSession(
    host,
    spec.maxNodes ? spec.maxNodes : 1024,
    spec.maxNums ? spec.maxNums : 2048,
    spec.maxStrs ? spec.maxStrs : 256
  );
  const session = getSession(ctx);
  const initState = spec.init();

  mountView(spec.view, ctx, POCKET_ROOT_ID, 0);
  reconcileSubs(session.subMgr, initState, 0, spec.subscriptions);
  markAllPathsDirty(ctx);
  beginRender(ctx);
  spec.view(initState as unknown as Focus<S>, ctx);
  clearDirtyPaths(ctx);
  flushSessionFx(ctx);

  let autoClockMs: number = 0;
  let frameNowMs: number = 0;
  let prevButtons: number = 0;
  const bindings = spec.buttonBindings ? spec.buttonBindings : DEFAULT_POCKET_BUTTONS;

  pocketFrameNowMs = 0;
  pocketStepRanFlag = false;

  const emitKey = (combo: string, event: KeyEventKind = "click"): void => {
    dispatchSubKey(session.subMgr, combo, event);
  };

  function preFrame(
    buttons: number,
    touchState: number,
    _touchId: number,
    touchX: number,
    touchY: number,
    touchHit: number
  ): void {
    beginRender(ctx);
    pocketStepRanFlag = false;
    if (spec.sync) {
      spec.sync(buttons, touchState, touchX, touchY);
    }
    if (spec.nowMs) {
      frameNowMs = spec.nowMs();
    } else {
      autoClockMs = autoClockMs + 16.6667;
      frameNowMs = autoClockMs;
    }
    pocketFrameNowMs = frameNowMs;

    if (spec.pumpKeys) {
      spec.pumpKeys(buttons, frameNowMs, emitKey);
    } else if (buttons !== prevButtons) {
      const pressed = buttons & ~prevButtons;
      const released = ~buttons & prevButtons;
      for (let i = 0; i < bindings.length; i = i + 1) {
        const b = bindings[i];
        if ((pressed & b.mask) !== 0) {
          emitKey(b.combo, "down");
        }
        if ((released & b.mask) !== 0) {
          emitKey(b.combo, "up");
          emitKey(b.combo, "click");
        }
      }
      prevButtons = buttons;
    }

    pumpPocketTouch(touchState, touchX, touchY, touchHit, frameNowMs);

    const hasTimer = frameNowMs >= session.subMgr.nextDueMs;
    const hasFrame = session.subMgr.frameList.length > 0;
    if (hasTimer || hasFrame) {
      stepSubTimersAndFrames(session.subMgr, frameNowMs);
    } else {
      session.subMgr.lastTickMs = frameNowMs;
      session.subMgr.nowMs = frameNowMs;
    }

    const pending = queuedTxCount(ctx) > 0;
    if (hasNativeUi()) {
      const ui = getNativeUi();
      if (ui.__setLinearMask) {
        ui.__setLinearMask(pending ? 1 : 0);
      }
    }
  }

  function linearStep(state: S): S {
    if (queuedTxCount(ctx) === 0) {
      return state;
    }
    pocketStepRanFlag = true;
    if (spec.step) {
      return spec.step(state, ctx);
    }
    clearQueuedTxs(ctx);
    return state;
  }

  function linearView(state: S): void {
    if (pocketStepRanFlag) {
      pocketStepRanFlag = false;
      reconcileSubs(session.subMgr, state, frameNowMs, spec.subscriptions);
      flushSessionFx(ctx);
    }
    if (hasAnyDirtyWork(ctx)) {
      beginRender(ctx);
      spec.view(state as unknown as Focus<S>, ctx);
      clearDirtyPaths(ctx);
    }
  }

  function postFrame(): void {
    flushSessionFx(ctx);
    if (spec.flush) {
      spec.flush();
    }
  }

  const stepFn = spec.pocketStep ? spec.pocketStep : linearStep;
  const viewFn = spec.pocketView ? spec.pocketView : linearView;
  mountPocketLinearPipeline(initState, [stepFn], [viewFn], preFrame, postFrame);
  return ctx;
}

let pocketFrameNowMs: number = 0;
let pocketStepRanFlag: boolean = false;

export function notePocketStepRan(): void {
  pocketStepRanFlag = true;
}

export function consumePocketStepRan(): boolean {
  if (pocketStepRanFlag) {
    pocketStepRanFlag = false;
    return true;
  }
  return false;
}

export function beginPocketSubReconcile(ctx: number): SubBuilder {
  return beginSubReconcile(getSession(ctx).subMgr, pocketFrameNowMs);
}

export function endPocketSubReconcile(ctx: number): void {
  endSubReconcile(getSession(ctx).subMgr);
  flushSessionFx(ctx);
}

export function activePocketContext(): number {
  return activeSession();
}

export { EASING_OUT };
