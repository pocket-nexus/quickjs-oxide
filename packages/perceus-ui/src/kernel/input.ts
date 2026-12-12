/**
 * Input recognition, touch-to-gesture state machine (zero per-move allocation),
 * physical key edge/hold/click tracking, directional focus navigation (`focusable`,
 * `FocusScope`, `FocusGrid`), `<Scroll>` inertia/overscroll physics, and `<TextInput>`
 * / On-Screen Keyboard bridge (`programming-model.md` Section 14).
 */

import type { GestureEvent, GestureThresholds, SwipeDirection } from "../types";
import {
  EVT_BLUR,
  EVT_END_REACHED,
  EVT_FOCUS,
  EVT_INPUT,
  EVT_LONG_PRESS,
  EVT_PAN_END,
  EVT_PAN_MOVE,
  EVT_PAN_START,
  EVT_PRESS,
  EVT_SCROLL,
  EVT_SUBMIT,
  EVT_SWIPE,
  __pui_bootHooks,
  __pui_registerGestureConfigHook,
  __pui_registerKernelResetHook,
} from "./constants";
import { __pui_active, __pui_focus, __pui_prop } from "./host_ops";
import {
  BTN,
  PROP_ID,
  __pui_enableTreeTracking,
  __pui_getFocusableNodes,
  __pui_getNodeFocusMeta,
  __pui_getNodeHitRect,
  __pui_getNodeParent as __pui_resolveParentForScroll,
  __pui_invokeNodeEvent,
  __pui_isNodeFocusable,
  __pui_resolveHitTarget,
  isTouchCancelled,
  unpackTouchId,
  unpackTouchX,
  unpackTouchY,
} from "./node_tree";
import { __pui_fireButtonSubs } from "./timers_subs";

// ---------------------------------------------------------------------------
// Configurable Gesture Thresholds (theme-overridable)
// ---------------------------------------------------------------------------

let slopPx = 8;
let longPressMs = 500;
let swipeMinDistancePx = 36;
let swipeMinVelocity = 0.25; // px / ms

export function __pui_configureGestures(thresholds: GestureThresholds | undefined): void {
  if (!thresholds) return;
  if (thresholds.slopPx !== undefined) slopPx = Math.max(1, thresholds.slopPx);
  if (thresholds.longPressMs !== undefined) longPressMs = Math.max(50, thresholds.longPressMs);
  if (thresholds.swipeMinDistancePx !== undefined) {
    swipeMinDistancePx = Math.max(8, thresholds.swipeMinDistancePx);
  }
  if (thresholds.swipeMinVelocity !== undefined) {
    swipeMinVelocity = Math.max(0.05, thresholds.swipeMinVelocity);
  }
}

// ---------------------------------------------------------------------------
// Zero-Allocation 8-Contact Pooled Gesture State Machine
// ---------------------------------------------------------------------------

const MAX_CONTACTS = 8;
const contactActive = new Uint8Array(MAX_CONTACTS);
const contactSeenThisTick = new Uint8Array(MAX_CONTACTS);
const contactId = new Int32Array(MAX_CONTACTS);
const contactHitNode = new Int32Array(MAX_CONTACTS);
const contactPressTarget = new Int32Array(MAX_CONTACTS);
const contactLongTarget = new Int32Array(MAX_CONTACTS);
const contactPanTarget = new Int32Array(MAX_CONTACTS);
const contactSwipeTarget = new Int32Array(MAX_CONTACTS);
const contactScrollId = new Int32Array(MAX_CONTACTS);
const contactStartX = new Float64Array(MAX_CONTACTS);
const contactStartY = new Float64Array(MAX_CONTACTS);
const contactLastX = new Float64Array(MAX_CONTACTS);
const contactLastY = new Float64Array(MAX_CONTACTS);
const contactVx = new Float64Array(MAX_CONTACTS);
const contactVy = new Float64Array(MAX_CONTACTS);
const contactDownMs = new Float64Array(MAX_CONTACTS);
const contactLastMs = new Float64Array(MAX_CONTACTS);
const contactPanned = new Uint8Array(MAX_CONTACTS);
const contactLongFired = new Uint8Array(MAX_CONTACTS);

// Single pooled `GestureEvent` mutated in place before invoking handlers (`prototype-audit.md` §4)
const pooledGestureEvent: {
  x: number;
  y: number;
  startX: number;
  startY: number;
  dx: number;
  dy: number;
  vx: number;
  vy: number;
  ratioX: number;
  ratioY: number;
} = {
  x: 0,
  y: 0,
  startX: 0,
  startY: 0,
  dx: 0,
  dy: 0,
  vx: 0,
  vy: 0,
  ratioX: 0,
  ratioY: 0,
};

function populateGestureEvent(slot: number, targetNode: number): GestureEvent {
  const x = contactLastX[slot]!;
  const y = contactLastY[slot]!;
  const sx = contactStartX[slot]!;
  const sy = contactStartY[slot]!;

  let rx = 0;
  let ry = 0;
  const rect = __pui_getNodeHitRect(targetNode);
  if (rect && rect.w > 0 && rect.h > 0) {
    rx = Math.max(0, Math.min(1, (x - rect.x) / rect.w));
    ry = Math.max(0, Math.min(1, (y - rect.y) / rect.h));
  } else {
    const vp = globalThis.ui?.__viewport ?? { w: 466, h: 466 };
    rx = vp.w > 0 ? Math.max(0, Math.min(1, x / vp.w)) : 0;
    ry = vp.h > 0 ? Math.max(0, Math.min(1, y / vp.h)) : 0;
  }

  pooledGestureEvent.x = x;
  pooledGestureEvent.y = y;
  pooledGestureEvent.startX = sx;
  pooledGestureEvent.startY = sy;
  pooledGestureEvent.dx = x - sx;
  pooledGestureEvent.dy = y - sy;
  pooledGestureEvent.vx = contactVx[slot]!;
  pooledGestureEvent.vy = contactVy[slot]!;
  pooledGestureEvent.ratioX = rx;
  pooledGestureEvent.ratioY = ry;
  return pooledGestureEvent;
}

function findContactSlot(id: number): number {
  for (let i = 0; i < MAX_CONTACTS; i++) {
    if (contactActive[i] === 1 && contactId[i] === id) return i;
  }
  return -1;
}

function allocContactSlot(): number {
  for (let i = 0; i < MAX_CONTACTS; i++) {
    if (contactActive[i] === 0) return i;
  }
  return -1;
}

// ---------------------------------------------------------------------------
// Focus Management (`focusable`, `FocusScope`, `FocusGrid`) & Active `TextInput`
// ---------------------------------------------------------------------------

let focusedNodeId = 0;
const focusScopeStack: number[] = [];
let nextFocusScopeId = 1;

export interface ActiveTextInputBinding {
  readonly nodeId: number;
  getValue: () => string;
  maxLength?: number;
  disabled?: boolean;
}

const textInputBindings = new Map<number, ActiveTextInputBinding>();
let activeTextInputNodeId = 0;

export function __pui_allocFocusScopeId(): number {
  return nextFocusScopeId++;
}

export function __pui_pushFocusScope(scopeId: number): void {
  if (!focusScopeStack.includes(scopeId)) {
    focusScopeStack.push(scopeId);
  }
}

export function __pui_popFocusScope(scopeId: number): void {
  const idx = focusScopeStack.lastIndexOf(scopeId);
  if (idx >= 0) {
    focusScopeStack.splice(idx, 1);
  }
}

export function __pui_getActiveFocusScope(): number {
  return focusScopeStack.length > 0 ? focusScopeStack[focusScopeStack.length - 1]! : 0;
}

export function __pui_registerTextInput(
  nodeId: number,
  getValue: () => string,
  maxLength?: number,
  disabled?: boolean,
): void {
  textInputBindings.set(nodeId, { nodeId, getValue, maxLength, disabled });
  if (activeTextInputNodeId === 0 && !disabled) {
    activeTextInputNodeId = nodeId;
  }
}

export function __pui_unregisterTextInput(nodeId: number): void {
  textInputBindings.delete(nodeId);
  if (activeTextInputNodeId === nodeId) {
    const first = textInputBindings.keys().next();
    activeTextInputNodeId = first.done ? 0 : first.value;
  }
}

export function __pui_getFocusedNode(): number {
  return focusedNodeId;
}

export function __pui_getActiveTextInputNode(): number {
  if (activeTextInputNodeId > 0 && textInputBindings.has(activeTextInputNodeId)) {
    return activeTextInputNodeId;
  }
  const first = textInputBindings.keys().next();
  return first.done ? 0 : first.value;
}

export function __pui_setFocusedNode(nextId: number): boolean {
  if (nextId === focusedNodeId) return false;
  const prev = focusedNodeId;
  focusedNodeId = nextId;
  if (prev > 0) {
    __pui_invokeNodeEvent(prev, EVT_BLUR);
  }
  __pui_focus(nextId);
  if (nextId > 0) {
    if (textInputBindings.has(nextId)) {
      const binding = textInputBindings.get(nextId)!;
      if (!binding.disabled) {
        activeTextInputNodeId = nextId;
      }
    }
    __pui_invokeNodeEvent(nextId, EVT_FOCUS);
  }
  return true;
}

/**
 * Programmatic / On-Screen Keyboard text editing helpers wired directly to the active `<TextInput>`.
 */
export function __pui_typeIntoActiveInput(appendText: string): boolean {
  const nid = __pui_getActiveTextInputNode();
  if (nid <= 0) return false;
  const binding = textInputBindings.get(nid);
  if (!binding || binding.disabled) return false;
  let next = binding.getValue() + appendText;
  if (binding.maxLength !== undefined && next.length > binding.maxLength) {
    next = next.slice(0, binding.maxLength);
  }
  return __pui_invokeNodeEvent(nid, EVT_INPUT, next);
}

export function __pui_setActiveInputText(fullText: string): boolean {
  const nid = __pui_getActiveTextInputNode();
  if (nid <= 0) return false;
  const binding = textInputBindings.get(nid);
  if (!binding || binding.disabled) return false;
  const next =
    binding.maxLength !== undefined && fullText.length > binding.maxLength
      ? fullText.slice(0, binding.maxLength)
      : fullText;
  return __pui_invokeNodeEvent(nid, EVT_INPUT, next);
}

export function __pui_backspaceActiveInput(): boolean {
  const nid = __pui_getActiveTextInputNode();
  if (nid <= 0) return false;
  const binding = textInputBindings.get(nid);
  if (!binding || binding.disabled) return false;
  const cur = binding.getValue();
  const next = cur.length > 0 ? cur.slice(0, -1) : "";
  return __pui_invokeNodeEvent(nid, EVT_INPUT, next);
}

export function __pui_submitActiveInput(): boolean {
  const nid = __pui_getActiveTextInputNode();
  if (nid <= 0) return false;
  const binding = textInputBindings.get(nid);
  if (!binding || binding.disabled) return false;
  return __pui_invokeNodeEvent(nid, EVT_SUBMIT, binding.getValue());
}

function moveDirectionalFocus(dir: "up" | "down" | "left" | "right"): boolean {
  const scope = __pui_getActiveFocusScope();
  const candidates = __pui_getFocusableNodes(scope);
  if (candidates.length === 0) return false;

  const curIdx = focusedNodeId > 0 ? candidates.indexOf(focusedNodeId) : -1;
  if (curIdx === -1) {
    return __pui_setFocusedNode(candidates[0]!);
  }

  const meta = __pui_getNodeFocusMeta(focusedNodeId);
  let nextIdx = curIdx;
  if (meta.gridCols > 0) {
    const cols = meta.gridCols;
    if (dir === "left") nextIdx = Math.max(0, curIdx - 1);
    else if (dir === "right") nextIdx = Math.min(candidates.length - 1, curIdx + 1);
    else if (dir === "up") nextIdx = curIdx - cols >= 0 ? curIdx - cols : curIdx;
    else if (dir === "down") nextIdx = curIdx + cols < candidates.length ? curIdx + cols : curIdx;
  } else {
    const delta = dir === "up" || dir === "left" ? -1 : 1;
    nextIdx = (curIdx + delta + candidates.length) % candidates.length;
  }

  return __pui_setFocusedNode(candidates[nextIdx]!);
}

// ---------------------------------------------------------------------------
// `<Scroll>` Inertia & Rubber-Band Overscroll Physics
// ---------------------------------------------------------------------------

export interface ScrollContainerRecord {
  readonly id: number;
  containerNode: number;
  contentNode: number;
  horizontal: boolean;
  maxScroll: number;
  endThreshold: number;
  offset: number;
  velocity: number;
  dragStartOffset: number;
  dragging: boolean;
  endReachedFired: boolean;
}

const scrollContainers = new Map<number, ScrollContainerRecord>();
const nodeToScrollId = new Map<number, number>();
let nextScrollId = 1;

export function __pui_registerScrollContainer(
  containerNode: number,
  contentNode: number,
  horizontal: boolean,
  maxScroll: number,
  endThreshold = 24,
  initialOffset = 0,
): number {
  const existingId = nodeToScrollId.get(containerNode);
  if (existingId !== undefined) {
    const rec = scrollContainers.get(existingId)!;
    rec.contentNode = contentNode;
    rec.horizontal = horizontal;
    rec.maxScroll = Math.max(0, maxScroll);
    rec.endThreshold = endThreshold;
    return existingId;
  }
  const id = nextScrollId++;
  const clamped = Math.max(0, Math.min(Math.max(0, maxScroll), initialOffset));
  const rec: ScrollContainerRecord = {
    id,
    containerNode,
    contentNode,
    horizontal,
    maxScroll: Math.max(0, maxScroll),
    endThreshold,
    offset: clamped,
    velocity: 0,
    dragStartOffset: clamped,
    dragging: false,
    endReachedFired: false,
  };
  scrollContainers.set(id, rec);
  nodeToScrollId.set(containerNode, id);
  if (clamped !== 0) {
    __pui_prop(contentNode, horizontal ? PROP_ID.translateX : PROP_ID.translateY, -clamped);
  }
  return id;
}

export function __pui_unregisterScrollContainer(containerNode: number): void {
  const id = nodeToScrollId.get(containerNode);
  if (id !== undefined) {
    nodeToScrollId.delete(containerNode);
    scrollContainers.delete(id);
  }
}

export function __pui_getScrollOffset(containerNode: number): number {
  const id = nodeToScrollId.get(containerNode);
  return id !== undefined ? (scrollContainers.get(id)?.offset ?? 0) : 0;
}

function resolveNearestScrollId(hitNodeId: number): number {
  let cur = hitNodeId;
  let guard = 0;
  while (cur > 0 && guard < 64) {
    const sid = nodeToScrollId.get(cur);
    if (sid !== undefined) return sid;
    const parent = __pui_resolveParentForScroll(cur);
    cur = parent;
    guard += 1;
  }
  return 0;
}

function applyScrollOffset(rec: ScrollContainerRecord, nextOffset: number): void {
  if (Math.abs(nextOffset - rec.offset) < 0.01) return;
  rec.offset = nextOffset;
  __pui_prop(
    rec.contentNode,
    rec.horizontal ? PROP_ID.translateX : PROP_ID.translateY,
    -Math.round(nextOffset * 100) / 100,
  );
  __pui_invokeNodeEvent(rec.containerNode, EVT_SCROLL, rec.offset);

  if (rec.maxScroll > 0 && rec.offset >= rec.maxScroll - rec.endThreshold) {
    if (!rec.endReachedFired) {
      rec.endReachedFired = true;
      __pui_invokeNodeEvent(rec.containerNode, EVT_END_REACHED, rec.offset);
    }
  } else {
    rec.endReachedFired = false;
  }
}

function stepScrollPhysics(dtMs: number): boolean {
  let anyActive = false;
  const stepFactor = dtMs > 0 ? Math.min(3, dtMs / 16.6667) : 1;

  for (const rec of scrollContainers.values()) {
    if (rec.dragging) continue;

    const overLow = rec.offset < 0;
    const overHigh = rec.offset > rec.maxScroll;

    if (overLow || overHigh) {
      const target = overLow ? 0 : rec.maxScroll;
      const diff = target - rec.offset;
      rec.velocity *= Math.pow(0.65, stepFactor);
      const next = rec.offset + diff * Math.min(1, 0.25 * stepFactor) + rec.velocity * dtMs;
      if (Math.abs(target - next) < 0.5 && Math.abs(rec.velocity) < 0.02) {
        rec.velocity = 0;
        applyScrollOffset(rec, target);
      } else {
        applyScrollOffset(rec, next);
        anyActive = true;
      }
    } else if (Math.abs(rec.velocity) >= 0.02) {
      const next = rec.offset + rec.velocity * dtMs;
      rec.velocity *= Math.pow(0.92, stepFactor);
      if (Math.abs(rec.velocity) < 0.02) {
        rec.velocity = 0;
      } else {
        anyActive = true;
      }
      applyScrollOffset(rec, next);
    }
  }
  return anyActive;
}

// ---------------------------------------------------------------------------
// Physical Button Edge / Hold / Click State
// ---------------------------------------------------------------------------

const BUTTON_HOLD_MS = 500;
let prevButtonsMask = 0;
const buttonDownAtMs = new Float64Array(31);
const buttonHoldFired = new Uint8Array(31);
let lastInputClockMs = 0;
let activeContactsMask = 0;

function processButtons(nowMs: number, buttons: number): boolean {
  let viewChanged = false;
  const pressed = buttons & ~prevButtonsMask;
  const released = prevButtonsMask & ~buttons;

  if (pressed !== 0) {
    for (let bit = 0; bit < 30; bit++) {
      if ((pressed & (1 << bit)) !== 0) {
        buttonDownAtMs[bit] = nowMs;
        buttonHoldFired[bit] = 0;
      }
    }
    const consumed = __pui_fireButtonSubs("press", pressed, buttons);
    if (!consumed) {
      // Built-in directional focus & activation fallback when not claimed by `sub.button`
      if ((pressed & BTN.UP) !== 0) viewChanged = moveDirectionalFocus("up") || viewChanged;
      if ((pressed & BTN.DOWN) !== 0) viewChanged = moveDirectionalFocus("down") || viewChanged;
      if ((pressed & BTN.LEFT) !== 0) viewChanged = moveDirectionalFocus("left") || viewChanged;
      if ((pressed & BTN.RIGHT) !== 0) viewChanged = moveDirectionalFocus("right") || viewChanged;
      if ((pressed & BTN.CIRCLE) !== 0 && focusedNodeId > 0) {
        __pui_invokeNodeEvent(focusedNodeId, EVT_PRESS);
      }
    }
  }

  // Check button hold thresholds on currently held keys
  if (buttons !== 0) {
    let newlyHeldMask = 0;
    for (let bit = 0; bit < 30; bit++) {
      const m = 1 << bit;
      if ((buttons & m) !== 0 && buttonHoldFired[bit] === 0) {
        if (nowMs - buttonDownAtMs[bit]! >= BUTTON_HOLD_MS) {
          buttonHoldFired[bit] = 1;
          newlyHeldMask |= m;
        }
      }
    }
    if (newlyHeldMask !== 0) {
      __pui_fireButtonSubs("hold", newlyHeldMask, buttons);
    }
  }

  if (released !== 0) {
    __pui_fireButtonSubs("release", released, buttons);
    let clickMask = 0;
    for (let bit = 0; bit < 30; bit++) {
      const m = 1 << bit;
      if ((released & m) !== 0 && buttonHoldFired[bit] === 0) {
        clickMask |= m;
      }
    }
    if (clickMask !== 0) {
      __pui_fireButtonSubs("click", clickMask, buttons);
    }
  }

  prevButtonsMask = buttons;
  return viewChanged;
}

// ---------------------------------------------------------------------------
// Per-Tick Input Entry (`pre(tick, buttons, touches, hits)`)
// ---------------------------------------------------------------------------

export function __pui_processFrameInput(
  nowMs: number,
  buttons: number,
  touches: Uint32Array | null,
  hits: Int32Array | null,
): boolean {
  const hasTouches = touches !== null && touches !== undefined && touches.length > 0;
  if (
    buttons === 0 &&
    prevButtonsMask === 0 &&
    activeContactsMask === 0 &&
    !hasTouches &&
    scrollContainers.size === 0
  ) {
    lastInputClockMs = nowMs;
    return false;
  }

  const dtMs = Math.max(0, nowMs - lastInputClockMs);
  lastInputClockMs = nowMs;

  let viewDirty =
    buttons !== 0 || prevButtonsMask !== 0 ? processButtons(nowMs, buttons) : false;

  if (activeContactsMask !== 0 || hasTouches) {
    contactSeenThisTick.fill(0);
  }

  if (hasTouches) {
    const count = Math.min(touches!.length, 16);
    for (let i = 0; i < count; i++) {
      const word = touches![i]!;
      const cid = unpackTouchId(word);

      if (isTouchCancelled(word)) {
        const slot = findContactSlot(cid);
        if (slot >= 0) {
          if (contactPressTarget[slot]! > 0) {
            __pui_active(contactPressTarget[slot]!, 0);
          }
          if (contactScrollId[slot]! > 0) {
            const rec = scrollContainers.get(contactScrollId[slot]!);
            if (rec) rec.dragging = false;
          }
          contactActive[slot] = 0;
          activeContactsMask &= ~(1 << slot);
          viewDirty = true;
        }
        continue;
      }

      const x = unpackTouchX(word);
      const y = unpackTouchY(word);
      let slot = findContactSlot(cid);

      if (slot === -1) {
        // Contact DOWN edge
        slot = allocContactSlot();
        if (slot === -1) continue;

        let hitNode = hits && i < hits.length ? hits[i]! : 0;
        if (hitNode <= 0 && globalThis.ui) {
          hitNode =
            globalThis.ui.hitTestBounds?.(x, y) ?? globalThis.ui.hitTest(x, y);
        }

        contactActive[slot] = 1;
        activeContactsMask |= 1 << slot;
        contactSeenThisTick[slot] = 1;
        contactId[slot] = cid;
        contactHitNode[slot] = hitNode;
        contactPressTarget[slot] = __pui_resolveHitTarget(hitNode, EVT_PRESS);
        contactLongTarget[slot] = __pui_resolveHitTarget(hitNode, EVT_LONG_PRESS);
        contactPanTarget[slot] = __pui_resolveHitTarget(
          hitNode,
          EVT_PAN_START | EVT_PAN_MOVE | EVT_PAN_END,
        );
        contactSwipeTarget[slot] = __pui_resolveHitTarget(hitNode, EVT_SWIPE);
        contactScrollId[slot] = resolveNearestScrollId(hitNode);
        contactStartX[slot] = x;
        contactStartY[slot] = y;
        contactLastX[slot] = x;
        contactLastY[slot] = y;
        contactVx[slot] = 0;
        contactVy[slot] = 0;
        contactDownMs[slot] = nowMs;
        contactLastMs[slot] = nowMs;
        contactPanned[slot] = 0;
        contactLongFired[slot] = 0;

        if (contactPressTarget[slot]! > 0) {
          __pui_active(contactPressTarget[slot]!, 1);
          viewDirty = true;
        }
        if (contactScrollId[slot]! > 0) {
          const rec = scrollContainers.get(contactScrollId[slot]!);
          if (rec) {
            rec.velocity = 0;
            rec.dragStartOffset = rec.offset;
          }
        }
      } else {
        // Contact MOVE / HOLD
        contactSeenThisTick[slot] = 1;
        const stepDt = nowMs - contactLastMs[slot]!;
        if (stepDt > 0) {
          contactVx[slot] = (x - contactLastX[slot]!) / stepDt;
          contactVy[slot] = (y - contactLastY[slot]!) / stepDt;
        }
        contactLastX[slot] = x;
        contactLastY[slot] = y;
        contactLastMs[slot] = nowMs;

        const dx = x - contactStartX[slot]!;
        const dy = y - contactStartY[slot]!;
        const distSq = dx * dx + dy * dy;

        if (contactPanned[slot] === 0 && distSq > slopPx * slopPx) {
          contactPanned[slot] = 1;
          if (contactPressTarget[slot]! > 0) {
            __pui_active(contactPressTarget[slot]!, 0);
            viewDirty = true;
          }
          if (contactPanTarget[slot]! > 0) {
            const ev = populateGestureEvent(slot, contactPanTarget[slot]!);
            __pui_invokeNodeEvent(contactPanTarget[slot]!, EVT_PAN_START, ev);
          }
          if (contactScrollId[slot]! > 0) {
            const rec = scrollContainers.get(contactScrollId[slot]!);
            if (rec) rec.dragging = true;
          }
        }

        if (contactPanned[slot] === 1) {
          if (contactPanTarget[slot]! > 0) {
            const ev = populateGestureEvent(slot, contactPanTarget[slot]!);
            __pui_invokeNodeEvent(contactPanTarget[slot]!, EVT_PAN_MOVE, ev);
          }
          if (contactScrollId[slot]! > 0) {
            const rec = scrollContainers.get(contactScrollId[slot]!);
            if (rec && rec.dragging) {
              const delta = rec.horizontal ? -dx : -dy;
              let raw = rec.dragStartOffset + delta;
              // Rubber-band overscroll resistance (0.35x)
              if (raw < 0) raw *= 0.35;
              else if (raw > rec.maxScroll) raw = rec.maxScroll + (raw - rec.maxScroll) * 0.35;
              applyScrollOffset(rec, raw);
              viewDirty = true;
            }
          }
        }
      }
    }
  }

  // Handle long-press checks on active contacts and UP edges on contacts absent from `touches`
  for (let slot = 0; slot < MAX_CONTACTS; slot++) {
    if (contactActive[slot] === 0) continue;

    if (contactSeenThisTick[slot] === 1) {
      if (
        contactPanned[slot] === 0 &&
        contactLongFired[slot] === 0 &&
        contactLongTarget[slot]! > 0 &&
        nowMs - contactDownMs[slot]! >= longPressMs
      ) {
        contactLongFired[slot] = 1;
        if (contactPressTarget[slot]! > 0) {
          __pui_active(contactPressTarget[slot]!, 0);
          viewDirty = true;
        }
        __pui_invokeNodeEvent(contactLongTarget[slot]!, EVT_LONG_PRESS);
      }
    } else {
      // Contact UP edge
      const pressTarget = contactPressTarget[slot]!;
      const panTarget = contactPanTarget[slot]!;
      const swipeTarget = contactSwipeTarget[slot]!;
      const hitNode = contactHitNode[slot]!;

      if (pressTarget > 0) {
        __pui_active(pressTarget, 0);
        viewDirty = true;
      }

      if (contactPanned[slot] === 1) {
        if (panTarget > 0) {
          const ev = populateGestureEvent(slot, panTarget);
          __pui_invokeNodeEvent(panTarget, EVT_PAN_END, ev);
        }
        if (swipeTarget > 0) {
          const dx = contactLastX[slot]! - contactStartX[slot]!;
          const dy = contactLastY[slot]! - contactStartY[slot]!;
          const absX = Math.abs(dx);
          const absY = Math.abs(dy);
          const totalDt = Math.max(1, nowMs - contactDownMs[slot]!);
          const avgV = Math.max(absX, absY) / totalDt;
          const instV = Math.max(Math.abs(contactVx[slot]!), Math.abs(contactVy[slot]!));

          if (
            Math.max(absX, absY) >= swipeMinDistancePx &&
            Math.max(avgV, instV) >= swipeMinVelocity
          ) {
            const dir: SwipeDirection =
              absX >= absY ? (dx > 0 ? "right" : "left") : dy > 0 ? "down" : "up";
            const ev = populateGestureEvent(slot, swipeTarget);
            __pui_invokeNodeEvent(swipeTarget, EVT_SWIPE, dir, ev);
          }
        }
        if (contactScrollId[slot]! > 0) {
          const rec = scrollContainers.get(contactScrollId[slot]!);
          if (rec && rec.dragging) {
            rec.dragging = false;
            rec.velocity = rec.horizontal ? -contactVx[slot]! : -contactVy[slot]!;
            viewDirty = true;
          }
        }
      } else if (contactLongFired[slot] === 0) {
        // Clean tap: update focus if focusable or TextInput, then fire `onPress`
        let focusCandidate = hitNode;
        while (focusCandidate > 0 && !__pui_isNodeFocusable(focusCandidate) && !textInputBindings.has(focusCandidate)) {
          focusCandidate = __pui_resolveParentForScroll(focusCandidate);
        }
        if (focusCandidate > 0) {
          viewDirty = __pui_setFocusedNode(focusCandidate) || viewDirty;
        }
        if (pressTarget > 0) {
          __pui_invokeNodeEvent(pressTarget, EVT_PRESS);
        }
      }

      contactActive[slot] = 0;
      activeContactsMask &= ~(1 << slot);
    }
  }

  if (scrollContainers.size > 0) {
    if (stepScrollPhysics(dtMs)) {
      viewDirty = true;
    }
  }

  return viewDirty;
}

/**
 * Earliest future wake timestamp needed by held long-press contacts, held buttons, or scroll inertia.
 */
export function __pui_nextInputWakeMs(nowMs: number, nextFrameMs: number): number | null {
  if (activeContactsMask !== 0 || prevButtonsMask !== 0) {
    return nextFrameMs;
  }
  if (scrollContainers.size === 0) {
    return null;
  }
  for (const rec of scrollContainers.values()) {
    if (!rec.dragging && (Math.abs(rec.velocity) >= 0.02 || rec.offset < 0 || rec.offset > rec.maxScroll)) {
      return nextFrameMs;
    }
  }
  void nowMs;
  return null;
}

export function __pui_resetInputState(): void {
  contactActive.fill(0);
  activeContactsMask = 0;
  contactSeenThisTick.fill(0);
  focusedNodeId = 0;
  focusScopeStack.length = 0;
  nextFocusScopeId = 1;
  textInputBindings.clear();
  activeTextInputNodeId = 0;
  scrollContainers.clear();
  nodeToScrollId.clear();
  nextScrollId = 1;
  prevButtonsMask = 0;
  buttonDownAtMs.fill(0);
  buttonHoldFired.fill(0);
  lastInputClockMs = 0;
}

__pui_registerGestureConfigHook(__pui_configureGestures);
__pui_registerKernelResetHook(__pui_resetInputState);
__pui_bootHooks.processInput = __pui_processFrameInput;
__pui_bootHooks.nextInputWakeMs = __pui_nextInputWakeMs;
__pui_enableTreeTracking();
