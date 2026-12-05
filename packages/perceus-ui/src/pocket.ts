// Native PocketJS (`globalThis.ui` + `globalThis.m5`) adapter for perceus-ui:
// - Maps `RenderHost` 1-to-1 onto `ui.createNode / destroyNode / insertBefore / removeChild /
//   setStyle / setProp / replaceText / setImage / setActive`.
// - Generation-safe 20-bit slot table (`POCKET_SLOT_MASK = 0xfffff` + exact 32-bit handle
//   verification + iterative subtree cleanup on `destroyNode`) for zero-closure hit-testing.
// - Connects `ui.__mountLinear(initialState, stepFns, viewFns, preFrame, postFrame)` on
//   QuickJS-Oxide so `AppState` preserves `rc == 1` (`UniqueTree`) across hardware ticks
//   with 0 GC, with automatic fallback to `globalThis.frame` on non-Oxide hosts.

import {
  ActionToken,
  decodeActionA,
  decodeActionB,
  decodeActionC,
  decodeActionData,
  decodeActionId,
  decodeActionText,
} from "./action";
import { NODE_ANCHOR, RenderHost } from "./host";
import { activeSession, bindSessionPress } from "./view";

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
export const POCKET_PROP_OPACITY: number = 69;
export const POCKET_PROP_TRANSLATE_X: number = 128;
export const POCKET_PROP_TRANSLATE_Y: number = 129;
export const POCKET_PROP_SCALE: number = 130;
export const POCKET_PROP_ROTATE: number = 131;
export const POCKET_PROP_SCALE_X: number = 132;
export const POCKET_PROP_SCALE_Y: number = 133;

// Display enum in PocketJS spec: 0 = Flex, 1 = None
export const POCKET_DISPLAY_FLEX: number = 0;
export const POCKET_DISPLAY_NONE: number = 1;
// Pre-created viewport root node ID in PocketJS (`contracts/spec/spec.ts: ROOT_ID = 1`)
export const POCKET_ROOT_ID: number = 1;

// PocketJS node handles pack 20-bit slot index in low bits and 12-bit generation in high bits.
export const POCKET_SLOT_MASK: number = 0xfffff;

let slotCap: number = 4096;
let NODE_HANDLE = new Int32Array(slotCap);
let PARENT_OF = new Int32Array(slotCap);
let FIRST_CHILD = new Int32Array(slotCap);
let NEXT_SIB = new Int32Array(slotCap);
let PREV_SIB = new Int32Array(slotCap);
let PRESS_ACTION = new Int32Array(slotCap);
let PRESS_ARG = new Int32Array(slotCap);
let PRESS_A_F64 = new Float64Array(0);
let PRESS_B = new Float64Array(0);
let PRESS_C = new Float64Array(0);
let PRESS_TEXT: string[] = [];
let PRESS_DATA: unknown[] = [];
const TEXTURE_MAP = new Map<string, number>();

function ensureSlotCap(slot: number): void {
  if (slot < slotCap) {
    return;
  }
  const nextCap = Math.max(slot + 256, slotCap * 2);
  const grow = (src: Int32Array): Int32Array => {
    const dst = new Int32Array(nextCap);
    dst.set(src);
    return dst;
  };
  const growF64 = (src: Float64Array): Float64Array => {
    const dst = new Float64Array(nextCap);
    dst.set(src);
    return dst;
  };
  NODE_HANDLE = grow(NODE_HANDLE);
  PARENT_OF = grow(PARENT_OF);
  FIRST_CHILD = grow(FIRST_CHILD);
  NEXT_SIB = grow(NEXT_SIB);
  PREV_SIB = grow(PREV_SIB);
  PRESS_ACTION = grow(PRESS_ACTION);
  PRESS_ARG = grow(PRESS_ARG);
  if (PRESS_A_F64.length > 0) {
    PRESS_A_F64 = growF64(PRESS_A_F64);
  }
  if (PRESS_B.length > 0) {
    PRESS_B = growF64(PRESS_B);
  }
  if (PRESS_C.length > 0) {
    PRESS_C = growF64(PRESS_C);
  }
  if (PRESS_TEXT.length > 0) {
    while (PRESS_TEXT.length < nextCap) {
      PRESS_TEXT.push("");
    }
  }
  if (PRESS_DATA.length > 0) {
    while (PRESS_DATA.length < nextCap) {
      PRESS_DATA.push(undefined);
    }
  }
  slotCap = nextCap;
}

function clearPressSlot(slot: number): void {
  PRESS_ACTION[slot] = 0;
  PRESS_ARG[slot] = 0;
  if (slot < PRESS_A_F64.length) {
    PRESS_A_F64[slot] = 0;
  }
  if (slot < PRESS_B.length) {
    PRESS_B[slot] = 0;
  }
  if (slot < PRESS_C.length) {
    PRESS_C[slot] = 0;
  }
  if (slot < PRESS_TEXT.length) {
    PRESS_TEXT[slot] = "";
  }
  if (slot < PRESS_DATA.length) {
    PRESS_DATA[slot] = undefined;
  }
}

function unlinkSlotChild(parentSlot: number, childSlot: number): void {
  if (PARENT_OF[childSlot] === 0) {
    return;
  }
  const prev = PREV_SIB[childSlot];
  const next = NEXT_SIB[childSlot];
  if (prev !== 0) {
    NEXT_SIB[prev] = next;
  } else {
    FIRST_CHILD[parentSlot] = next;
  }
  if (next !== 0) {
    PREV_SIB[next] = prev;
  }
  PREV_SIB[childSlot] = 0;
  NEXT_SIB[childSlot] = 0;
  PARENT_OF[childSlot] = 0;
}

function linkSlotChild(parentId: number, childId: number, anchorId: number): void {
  const pSlot = parentId & POCKET_SLOT_MASK;
  const cSlot = childId & POCKET_SLOT_MASK;
  ensureSlotCap(pSlot > cSlot ? pSlot : cSlot);
  if (NODE_HANDLE[pSlot] === 0) {
    NODE_HANDLE[pSlot] = parentId;
  }
  NODE_HANDLE[cSlot] = childId;
  if (PARENT_OF[cSlot] !== 0) {
    unlinkSlotChild(PARENT_OF[cSlot] & POCKET_SLOT_MASK, cSlot);
  }
  PARENT_OF[cSlot] = parentId;
  if (anchorId !== 0) {
    const aSlot = anchorId & POCKET_SLOT_MASK;
    ensureSlotCap(aSlot);
    if (NODE_HANDLE[aSlot] === anchorId && PARENT_OF[aSlot] === parentId) {
      const prev = PREV_SIB[aSlot];
      PREV_SIB[cSlot] = prev;
      NEXT_SIB[cSlot] = aSlot;
      PREV_SIB[aSlot] = cSlot;
      if (prev !== 0) {
        NEXT_SIB[prev] = cSlot;
      } else {
        FIRST_CHILD[pSlot] = cSlot;
      }
      return;
    }
  }
  // Prepend/link at head when anchorId === 0 (order within slot sibling list only used for cleanup)
  const head = FIRST_CHILD[pSlot];
  PREV_SIB[cSlot] = 0;
  NEXT_SIB[cSlot] = head;
  if (head !== 0) {
    PREV_SIB[head] = cSlot;
  }
  FIRST_CHILD[pSlot] = cSlot;
}

function clearSubtreeSlots(rootId: number): void {
  const rootSlot = rootId & POCKET_SLOT_MASK;
  if (rootSlot >= slotCap || NODE_HANDLE[rootSlot] !== rootId) {
    return;
  }
  const parentId = PARENT_OF[rootSlot];
  if (parentId !== 0) {
    unlinkSlotChild(parentId & POCKET_SLOT_MASK, rootSlot);
  }
  let cur: number = rootSlot;
  while (cur !== 0) {
    const fc = FIRST_CHILD[cur];
    if (fc !== 0) {
      FIRST_CHILD[cur] = NEXT_SIB[fc];
      PARENT_OF[fc] = cur;
      cur = fc;
    } else {
      const back = PARENT_OF[cur];
      NODE_HANDLE[cur] = 0;
      PARENT_OF[cur] = 0;
      NEXT_SIB[cur] = 0;
      PREV_SIB[cur] = 0;
      PRESS_ACTION[cur] = 0;
      clearPressSlot(cur);
      if (cur === rootSlot) {
        break;
      }
      cur = back;
    }
  }
}

interface NativeUiGlobal {
  createNode: (kind: number) => number;
  destroyNode: (id: number) => void;
  insertBefore: (parent: number, child: number, anchor: number) => void;
  removeChild: (parent: number, child: number) => void;
  setStyle: (id: number, styleId: number) => void;
  setProp: (id: number, propId: number, value: number) => void;
  replaceText: (id: number, text: string) => void;
  setImage: (id: number, handle: number) => void;
  setActive?: (id: number, active: number) => void;
  hitTest?: (x: number, y: number) => number;
  hitTestBounds?: (x: number, y: number) => number;
  __textures?: Record<string, number>;
  __mountLinear?: <S>(
    initialState: S,
    stepArg:
      | ((
          state: S,
          buttons: number,
          touchState: number,
          touchId: number,
          touchX: number,
          touchY: number,
          touchHit: number
        ) => S)
      | Array<(state: S) => S>,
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

export function initPocketTextures(): void {
  TEXTURE_MAP.clear();
  if (!hasNativeUi()) {
    return;
  }
  const ui = getNativeUi();
  const baked = ui.__textures;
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

export function setStaticImage(nodeId: number, src: string): void {
  const h = resolvePocketTexture(src);
  if (h >= 0 && hasNativeUi()) {
    getNativeUi().setImage(nodeId, h);
  }
}

let LAST_IMG_CACHE = new Int32Array(256).fill(-999);

export function patchImageHandle(_ctx: number, imgSlot: number, nodeId: number, handle: number): void {
  if (imgSlot >= LAST_IMG_CACHE.length) {
    const grown = new Int32Array(imgSlot * 2);
    grown.fill(-999);
    grown.set(LAST_IMG_CACHE);
    LAST_IMG_CACHE = grown;
  }
  if (LAST_IMG_CACHE[imgSlot] !== handle) {
    LAST_IMG_CACHE[imgSlot] = handle;
    if (hasNativeUi()) {
      getNativeUi().setImage(nodeId, handle);
    }
  }
}

export function patchImage(ctx: number, imgSlot: number, nodeId: number, src: string): void {
  patchImageHandle(ctx, imgSlot, nodeId, resolvePocketTexture(src));
}

export function curPatchImage(imgSlot: number, nodeId: number, src: string): void {
  patchImageHandle(activeSession(), imgSlot, nodeId, resolvePocketTexture(src));
}

export function bindPress(
  nodeId: number,
  actionId: number,
  a: number = 0,
  b: number = 0,
  c: number = 0,
  text: string = "",
  data: unknown = undefined
): void {
  const slot = nodeId & POCKET_SLOT_MASK;
  ensureSlotCap(slot);
  NODE_HANDLE[slot] = nodeId;
  PRESS_ACTION[slot] = actionId | 0;
  PRESS_ARG[slot] = a | 0;
  if ((a | 0) !== a || PRESS_A_F64.length > 0) {
    if (PRESS_A_F64.length === 0) {
      PRESS_A_F64 = new Float64Array(slotCap);
      for (let i = 0; i < slotCap; i = i + 1) {
        PRESS_A_F64[i] = PRESS_ARG[i];
      }
    }
    PRESS_A_F64[slot] = a;
  }
  if (b !== 0 || PRESS_B.length > 0) {
    if (PRESS_B.length === 0) {
      PRESS_B = new Float64Array(slotCap);
    }
    PRESS_B[slot] = b;
  }
  if (c !== 0 || PRESS_C.length > 0) {
    if (PRESS_C.length === 0) {
      PRESS_C = new Float64Array(slotCap);
    }
    PRESS_C[slot] = c;
  }
  if (text !== "" || PRESS_TEXT.length > 0) {
    if (PRESS_TEXT.length === 0) {
      PRESS_TEXT = new Array(slotCap);
      for (let i = 0; i < slotCap; i = i + 1) {
        PRESS_TEXT[i] = "";
      }
    }
    PRESS_TEXT[slot] = text;
  }
  if (data !== undefined || PRESS_DATA.length > 0) {
    if (PRESS_DATA.length === 0) {
      PRESS_DATA = new Array(slotCap);
      for (let i = 0; i < slotCap; i = i + 1) {
        PRESS_DATA[i] = undefined;
      }
    }
    PRESS_DATA[slot] = data;
  }
}

export function bindAction(nodeId: number, token: ActionToken): void {
  bindPress(
    nodeId,
    decodeActionId(token),
    decodeActionA(token),
    decodeActionB(token),
    decodeActionC(token),
    decodeActionText(token),
    decodeActionData(token)
  );
}

export function bindNodeAction(ctx: number, nodeId: number, token: ActionToken): void {
  const actId = decodeActionId(token);
  const a = decodeActionA(token);
  const b = decodeActionB(token);
  const c = decodeActionC(token);
  const text = decodeActionText(token);
  const data = decodeActionData(token);
  bindPress(nodeId, actId, a, b, c, text, data);
  bindSessionPress(ctx, nodeId, actId, a, b, c, text, data);
}

export function bindNodePress(
  ctx: number,
  nodeId: number,
  actionId: number,
  a: number = 0,
  b: number = 0,
  c: number = 0,
  text: string = "",
  data: unknown = undefined
): void {
  bindPress(nodeId, actionId, a, b, c, text, data);
  bindSessionPress(ctx, nodeId, actionId, a, b, c, text, data);
}

export function clearPress(nodeId: number): void {
  const slot = nodeId & POCKET_SLOT_MASK;
  if (slot < slotCap && NODE_HANDLE[slot] === nodeId) {
    clearPressSlot(slot);
  }
}

export function createPocketRenderHost(): RenderHost {
  NODE_HANDLE.fill(0);
  PARENT_OF.fill(0);
  FIRST_CHILD.fill(0);
  NEXT_SIB.fill(0);
  PREV_SIB.fill(0);
  PRESS_ACTION.fill(0);
  PRESS_ARG.fill(0);
  if (PRESS_A_F64.length > 0) {
    PRESS_A_F64.fill(0);
  }
  if (PRESS_B.length > 0) {
    PRESS_B.fill(0);
  }
  if (PRESS_C.length > 0) {
    PRESS_C.fill(0);
  }
  for (let i = 0; i < PRESS_TEXT.length; i = i + 1) {
    PRESS_TEXT[i] = "";
  }
  for (let i = 0; i < PRESS_DATA.length; i = i + 1) {
    PRESS_DATA[i] = undefined;
  }
  LAST_IMG_CACHE.fill(-999);
  NODE_HANDLE[POCKET_ROOT_ID] = POCKET_ROOT_ID;
  initPocketTextures();

  return {
    createNode(kind: number): number {
      const ui = getNativeUi();
      if (kind === NODE_ANCHOR) {
        const anchor = ui.createNode(0);
        ui.setProp(anchor, POCKET_PROP_DISPLAY, POCKET_DISPLAY_NONE);
        const s = anchor & POCKET_SLOT_MASK;
        ensureSlotCap(s);
        NODE_HANDLE[s] = anchor;
        PARENT_OF[s] = 0;
        FIRST_CHILD[s] = 0;
        NEXT_SIB[s] = 0;
        PREV_SIB[s] = 0;
        clearPressSlot(s);
        return anchor;
      }
      const id = ui.createNode(kind);
      const s = id & POCKET_SLOT_MASK;
      ensureSlotCap(s);
      NODE_HANDLE[s] = id;
      PARENT_OF[s] = 0;
      FIRST_CHILD[s] = 0;
      NEXT_SIB[s] = 0;
      PREV_SIB[s] = 0;
      clearPressSlot(s);
      return id;
    },

    destroyNode(nodeId: number): void {
      if (activeTouchNode === nodeId) {
        activeTouchNode = 0;
      }
      clearSubtreeSlots(nodeId);
      getNativeUi().destroyNode(nodeId);
    },

    insertBefore(parentId: number, childId: number, anchorId: number): void {
      const actualParent = parentId === 0 ? POCKET_ROOT_ID : parentId;
      linkSlotChild(actualParent, childId, anchorId);
      getNativeUi().insertBefore(actualParent, childId, anchorId);
    },

    removeNode(parentId: number, childId: number): void {
      const actualParent = parentId === 0 ? POCKET_ROOT_ID : parentId;
      const cSlot = childId & POCKET_SLOT_MASK;
      if (cSlot < slotCap && NODE_HANDLE[cSlot] === childId) {
        unlinkSlotChild(actualParent & POCKET_SLOT_MASK, cSlot);
      }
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

    commit(): void {
      // PocketJS host commits the retained layout/paint tree automatically after `frame()` returns.
    },
  };
}

// ---------------------------------------------------------------------------
// Zero-allocation touch tap, active-state & gesture helpers
// ---------------------------------------------------------------------------

let activeTouchNode: number = 0;
let activeTouchDownX: number = 0;
let activeTouchDownY: number = 0;
let activeTouchLastX: number = 0;
let activeTouchLastY: number = 0;
let activeTouchPanCancelled: boolean = false;
let wasTouchDown: boolean = false;

let pendingActionCode: number = 0;
let pendingActionA: number = 0;
let pendingActionB: number = 0;
let pendingActionC: number = 0;
let pendingActionText: string = "";
let pendingActionData: unknown = undefined;

function resolveFocusableAncestor(startNode: number): number {
  let cur = startNode;
  let guard = 0;
  while (cur > 0 && guard < 64) {
    const slot = cur & POCKET_SLOT_MASK;
    if (slot >= slotCap || NODE_HANDLE[slot] !== cur) {
      return 0;
    }
    if (PRESS_ACTION[slot] !== 0) {
      return cur;
    }
    cur = PARENT_OF[slot];
    guard = guard + 1;
  }
  return 0;
}

function queryHitNode(x: number, y: number, hostHit: number): number {
  if (hostHit > 0) {
    const found = resolveFocusableAncestor(hostHit);
    if (found > 0) {
      return found;
    }
  }
  const ui = getNativeUi();
  if (ui.hitTestBounds) {
    const hb = ui.hitTestBounds(x, y);
    if (hb > 0) {
      const found = resolveFocusableAncestor(hb);
      if (found > 0) {
        return found;
      }
    }
  }
  if (ui.hitTest) {
    const h = ui.hitTest(x, y);
    if (h > 0) {
      return resolveFocusableAncestor(h);
    }
  }
  return 0;
}

function setNodeActiveVisual(nodeId: number, active: number): void {
  if (nodeId > 0 && hasNativeUi()) {
    const ui = getNativeUi();
    if (ui.setActive) {
      ui.setActive(nodeId, active);
    }
  }
}

export function pumpPocketTouch(
  touchState: number,
  touchX: number,
  touchY: number,
  touchHit: number
): void {
  pendingActionCode = 0;
  pendingActionA = 0;
  pendingActionB = 0;
  pendingActionC = 0;
  pendingActionText = "";
  pendingActionData = undefined;

  if (touchState === 2) {
    if (activeTouchNode > 0) {
      setNodeActiveVisual(activeTouchNode, 0);
      activeTouchNode = 0;
    }
    activeTouchPanCancelled = false;
    wasTouchDown = false;
    return;
  }

  if (touchState === 1) {
    if (!wasTouchDown) {
      wasTouchDown = true;
      activeTouchDownX = touchX;
      activeTouchDownY = touchY;
      activeTouchLastX = touchX;
      activeTouchLastY = touchY;
      activeTouchPanCancelled = false;
      const target = queryHitNode(touchX, touchY, touchHit);
      activeTouchNode = target;
      if (target > 0) {
        setNodeActiveVisual(target, 1);
      }
    } else {
      activeTouchLastX = touchX;
      activeTouchLastY = touchY;
      const dx = touchX - activeTouchDownX;
      const dy = touchY - activeTouchDownY;
      if (!activeTouchPanCancelled && dx * dx + dy * dy > 144) {
        activeTouchPanCancelled = true;
        if (activeTouchNode > 0) {
          setNodeActiveVisual(activeTouchNode, 0);
          activeTouchNode = 0;
        }
      }
    }
    return;
  }

  if (wasTouchDown) {
    wasTouchDown = false;
    const prevNode = activeTouchNode;
    activeTouchNode = 0;
    if (prevNode > 0) {
      setNodeActiveVisual(prevNode, 0);
      if (!activeTouchPanCancelled) {
        const slot = prevNode & POCKET_SLOT_MASK;
        if (slot < slotCap && NODE_HANDLE[slot] === prevNode) {
          const act = PRESS_ACTION[slot];
          if (act !== 0) {
            pendingActionCode = act;
            pendingActionA = slot < PRESS_A_F64.length ? PRESS_A_F64[slot] : PRESS_ARG[slot];
            pendingActionB = slot < PRESS_B.length ? PRESS_B[slot] : 0;
            pendingActionC = slot < PRESS_C.length ? PRESS_C[slot] : 0;
            pendingActionText = slot < PRESS_TEXT.length ? PRESS_TEXT[slot] : "";
            pendingActionData = slot < PRESS_DATA.length ? PRESS_DATA[slot] : undefined;
          }
        }
      }
    }
    activeTouchPanCancelled = false;
  }
}

export function takePendingPressAction(): number {
  return pendingActionCode;
}

export function takePendingPressArg(): number {
  return pendingActionA;
}

export function takePendingPressA(): number {
  return pendingActionA;
}

export function takePendingPressB(): number {
  return pendingActionB;
}

export function takePendingPressC(): number {
  return pendingActionC;
}

export function takePendingPressText(): string {
  return pendingActionText;
}

export function takePendingPressData<P = unknown>(): P {
  return pendingActionData as P;
}

export function isPocketTouchDown(): boolean {
  return wasTouchDown;
}

export function pocketTouchX(): number {
  return activeTouchLastX;
}

export function pocketTouchY(): number {
  return activeTouchLastY;
}

// Reusable zero-allocation gesture math helpers for sliders, rollers, and scroll views
export function computeSliderRatio(touchPos: number, trackStart: number, trackLength: number): number {
  if (trackLength <= 0) {
    return 0;
  }
  const raw = (touchPos - trackStart) / trackLength;
  return raw < 0 ? 0 : raw > 1 ? 1 : raw;
}

export function computeRollerValue(
  startVal: number,
  deltaPx: number,
  stepPx: number,
  modulo: number
): number {
  const steps = Math.round(-deltaPx / stepPx);
  return (((startVal + steps) % modulo) + modulo) % modulo;
}

export function clampScrollOffset(startOffset: number, deltaPx: number, minOffset: number): number {
  const next = startOffset + deltaPx;
  return next < minOffset ? minOffset : next > 0 ? 0 : next;
}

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
  if (!touches || touches.length === 0) {
    return;
  }
  for (let i = 0; i < touches.length; i = i + 1) {
    if (surfaces && surfaces[i] !== 0) {
      continue;
    }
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

export function mountPocketLinearApp<S>(
  initialState: S,
  stepLinear: (
    state: S,
    buttons: number,
    touchState: number,
    touchId: number,
    touchX: number,
    touchY: number,
    touchHit: number
  ) => S
): void {
  const ui = getNativeUi();
  if (ui && typeof ui.__mountLinear === "function") {
    ui.__mountLinear(initialState, stepLinear);
    return;
  }

  let fallbackState: S = initialState;
  (globalThis as unknown as Record<string, unknown>).frame = function fallbackFrame(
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
    fallbackState = stepLinear(
      fallbackState,
      buttons,
      FALLBACK_TOUCH[0],
      FALLBACK_TOUCH[1],
      FALLBACK_TOUCH[2],
      FALLBACK_TOUCH[3],
      FALLBACK_TOUCH[4]
    );
  };
}
