/**
 * Interactive hit-table, node-parent/sibling shadow metadata, PocketJS property/button
 * lookup tables, touch packing, and headless debug driver (`docs/perceus-ui/implementation.md` §6.1).
 *
 * Linked into AOT images only when interactive input/focus/scroll/debug features (or `perceus-ui/test`)
 * are used, keeping non-interactive display/telemetry AOT `.oxc` bundles minimal.
 */

import type { GestureEvent, HitRect, StyleProps, SwipeDirection } from "../types";
import { __pui_bootHooks, __pui_registerKernelResetHook } from "./constants";

// Exact PocketJS `PROP` IDs (matches contracts/spec/spec.ts 1:1)
export const PROP_ID: Readonly<Record<keyof StyleProps, number>> = {
  width: 1,
  height: 2,
  minW: 3,
  minH: 4,
  maxW: 5,
  maxH: 6,
  paddingT: 8,
  paddingR: 9,
  paddingB: 10,
  paddingL: 11,
  marginT: 12,
  marginR: 13,
  marginB: 14,
  marginL: 15,
  gap: 16,
  flexDir: 17,
  justify: 18,
  align: 19,
  grow: 20,
  shrink: 21,
  basis: 22,
  flexWrap: 23,
  posType: 24,
  insetT: 25,
  insetR: 26,
  insetB: 27,
  insetL: 28,
  display: 29,
  overflow: 30,
  zIndex: 31,
  hitPass: 32,
  contain: 33,
  bgColor: 64,
  gradFrom: 65,
  gradTo: 66,
  gradDir: 67,
  radius: 68,
  opacity: 69,
  borderColor: 70,
  borderWidth: 71,
  shadow: 72,
  bevelOuterLight: 77,
  bevelOuterDark: 78,
  bevelInnerLight: 79,
  bevelInnerDark: 80,
  bevelWidth: 81,
  gradVia: 82,
  gradViaPos: 83,
  cursor: 84,
  textColor: 96,
  fontSlot: 97,
  textAlign: 98,
  lineHeight: 99,
  tracking: 100,
  textWrap: 101,
  translateX: 128,
  translateY: 129,
  scale: 130,
  rotate: 131,
  scaleX: 132,
  scaleY: 133,
  originX: 134,
  originY: 135,
  rotateX: 136,
  rotateY: 137,
  translateZ: 138,
  perspective: 139,
  arcStart: 140,
  arcSweep: 141,
  arcWidth: 142,
  skewX: 143,
};

export const BTN = {
  SELECT: 0x0001,
  START: 0x0008,
  UP: 0x0010,
  RIGHT: 0x0020,
  DOWN: 0x0040,
  LEFT: 0x0080,
  LTRIGGER: 0x0100,
  RTRIGGER: 0x0200,
  ZL: 0x0400,
  ZR: 0x0800,
  TRIANGLE: 0x1000,
  CIRCLE: 0x2000,
  CROSS: 0x4000,
  SQUARE: 0x8000,
} as const;

export const DEFAULT_BUTTON_MASKS: Readonly<Record<string, number>> = {
  SELECT: BTN.SELECT,
  Select: BTN.SELECT,
  select: BTN.SELECT,
  START: BTN.START,
  Start: BTN.START,
  start: BTN.START,
  UP: BTN.UP,
  Up: BTN.UP,
  up: BTN.UP,
  ArrowUp: BTN.UP,
  RIGHT: BTN.RIGHT,
  Right: BTN.RIGHT,
  right: BTN.RIGHT,
  ArrowRight: BTN.RIGHT,
  DOWN: BTN.DOWN,
  Down: BTN.DOWN,
  down: BTN.DOWN,
  ArrowDown: BTN.DOWN,
  LEFT: BTN.LEFT,
  Left: BTN.LEFT,
  left: BTN.LEFT,
  ArrowLeft: BTN.LEFT,
  A: BTN.LTRIGGER,
  a: BTN.LTRIGGER,
  KEYA: BTN.LTRIGGER,
  L: BTN.LTRIGGER,
  LTRIGGER: BTN.LTRIGGER,
  LTrigger: BTN.LTRIGGER,
  B: BTN.RTRIGGER,
  b: BTN.RTRIGGER,
  KEYB: BTN.RTRIGGER,
  R: BTN.RTRIGGER,
  RTRIGGER: BTN.RTRIGGER,
  RTrigger: BTN.RTRIGGER,
  "A+B": BTN.LTRIGGER | BTN.RTRIGGER,
  AB: BTN.LTRIGGER | BTN.RTRIGGER,
  Home: BTN.LTRIGGER | BTN.RTRIGGER,
  HOME: BTN.LTRIGGER | BTN.RTRIGGER,
  ZL: BTN.ZL,
  ZR: BTN.ZR,
  TRIANGLE: BTN.TRIANGLE,
  Triangle: BTN.TRIANGLE,
  Action: BTN.TRIANGLE,
  CIRCLE: BTN.CIRCLE,
  Circle: BTN.CIRCLE,
  Confirm: BTN.CIRCLE,
  Enter: BTN.CIRCLE,
  OK: BTN.CIRCLE,
  CROSS: BTN.CROSS,
  Cross: BTN.CROSS,
  Back: BTN.CROSS,
  BACK: BTN.CROSS,
  Escape: BTN.CROSS,
  Cancel: BTN.CROSS,
  SQUARE: BTN.SQUARE,
  Square: BTN.SQUARE,
  Option: BTN.SQUARE,
};

export function resolveButtonMask(name: string, custom?: Readonly<Record<string, number>>): number {
  if (custom && custom[name] !== undefined) {
    return custom[name]!;
  }
  const mask = DEFAULT_BUTTON_MASKS[name];
  if (mask !== undefined) {
    return mask;
  }
  let h = 2166136261 >>> 0;
  for (let i = 0; i < name.length; i++) {
    h ^= name.charCodeAt(i);
    h = Math.imul(h, 16777619) >>> 0;
  }
  return 1 << (16 + (h % 14));
}

export const TOUCH_WIDE_MARKER = 0x80000000;
export const TOUCH_CANCEL_MARKER = 0x40000000;

export function packTouchWord(id: number, x: number, y: number, cancel = false): number {
  const xi = Math.max(0, Math.round(x));
  const yi = Math.max(0, Math.round(y));
  const cBit = cancel ? TOUCH_CANCEL_MARKER : 0;
  if (xi > 511 || yi > 511) {
    return (
      (TOUCH_WIDE_MARKER | cBit | ((id & 0xff) << 20) | ((yi & 0x3ff) << 10) | (xi & 0x3ff)) >>> 0
    );
  }
  return (cBit | ((id & 0xff) << 18) | ((yi & 0x1ff) << 9) | (xi & 0x1ff)) >>> 0;
}

export function isTouchCancelled(word: number): boolean {
  return (word & TOUCH_CANCEL_MARKER) !== 0;
}

export function unpackTouchId(word: number): number {
  const wide = (word & TOUCH_WIDE_MARKER) !== 0;
  return (word >>> (wide ? 20 : 18)) & 0xff;
}

export function unpackTouchX(word: number): number {
  const wide = (word & TOUCH_WIDE_MARKER) !== 0;
  return word & (wide ? 0x3ff : 0x1ff);
}

export function unpackTouchY(word: number): number {
  const wide = (word & TOUCH_WIDE_MARKER) !== 0;
  return (word >>> (wide ? 10 : 9)) & (wide ? 0x3ff : 0x1ff);
}

// ---------------------------------------------------------------------------
// Hit Table & Node Metadata
// ---------------------------------------------------------------------------

export interface BoundNodeHandlers {
  onPress?: () => void;
  onLongPress?: () => void;
  onPanStart?: (e: GestureEvent) => void;
  onPanMove?: (e: GestureEvent) => void;
  onPanEnd?: (e: GestureEvent) => void;
  onSwipe?: (dir: SwipeDirection, e: GestureEvent) => void;
  onFocus?: () => void;
  onBlur?: () => void;
  onInput?: (v: string) => void;
  onSubmit?: (v: string) => void;
  onScroll?: (offset: number) => void;
  onEndReached?: (offset: number) => void;
}

export type AotEventCallback = (
  handlerId: number,
  instId: number,
  eventMask: number,
  arg0?: unknown,
  arg1?: unknown,
) => void;

const NODE_SLOT_MASK = 0xfffff;

let hitCap = 256;
let nodeParentTable = new Int32Array(hitCap);
let nodeFirstChild = new Int32Array(hitCap);
let nodeLastChild = new Int32Array(hitCap);
let nodePrevSib = new Int32Array(hitCap);
let nodeNextSib = new Int32Array(hitCap);
let nodeEventMask = new Int32Array(hitCap);
let nodeAotHandlerId = new Int32Array(hitCap);
let nodeAotInstId = new Int32Array(hitCap);
let nodeFocusableFlag = new Uint8Array(hitCap);
let nodeFocusScopeId = new Int32Array(hitCap);
let nodeFocusGridCols = new Int32Array(hitCap);
let nodeHasHitRect = new Uint8Array(hitCap);
let nodeHitRects = new Float64Array(hitCap * 4);
const nodeJsHandlers = new Map<number, BoundNodeHandlers>();
const nodeDebugNames = new Map<number, string>();
const focusOrderList: number[] = [];

export let __pui_TRACK_TREE = true;
let maxTrackedNodeSlot = 0;
let aotEventDispatcher: AotEventCallback | null = null;

export function __pui_enableTreeTracking(): void {
  __pui_TRACK_TREE = true;
}

export function __pui_setAotEventDispatcher(fn: AotEventCallback | null): void {
  aotEventDispatcher = fn;
}

function nodeSlot(nodeId: number): number {
  return nodeId & NODE_SLOT_MASK;
}

function growI32(arr: Int32Array<ArrayBuffer>, c: number): Int32Array<ArrayBuffer> {
  const n = new Int32Array(c);
  n.set(arr);
  return n;
}

function growU8(arr: Uint8Array<ArrayBuffer>, c: number): Uint8Array<ArrayBuffer> {
  const n = new Uint8Array(c);
  n.set(arr);
  return n;
}

function ensureHitCap(slot: number): void {
  if (slot < hitCap) return;
  let c = hitCap;
  while (c <= slot) c *= 2;
  nodeParentTable = growI32(nodeParentTable, c);
  nodeFirstChild = growI32(nodeFirstChild, c);
  nodeLastChild = growI32(nodeLastChild, c);
  nodePrevSib = growI32(nodePrevSib, c);
  nodeNextSib = growI32(nodeNextSib, c);
  nodeEventMask = growI32(nodeEventMask, c);
  nodeAotHandlerId = growI32(nodeAotHandlerId, c);
  nodeAotInstId = growI32(nodeAotInstId, c);
  nodeFocusableFlag = growU8(nodeFocusableFlag, c);
  nodeFocusScopeId = growI32(nodeFocusScopeId, c);
  nodeFocusGridCols = growI32(nodeFocusGridCols, c);
  nodeHasHitRect = growU8(nodeHasHitRect, c);
  const nhr = new Float64Array(c * 4);
  nhr.set(nodeHitRects);
  nodeHitRects = nhr;
  hitCap = c;
}

function unlinkChildFromParent(childSlot: number): void {
  const oldParent = nodeParentTable[childSlot]!;
  if (oldParent <= 0) return;
  const ps = nodeSlot(oldParent);
  const prev = nodePrevSib[childSlot]!;
  const next = nodeNextSib[childSlot]!;
  if (prev > 0) {
    nodeNextSib[nodeSlot(prev)] = next;
  } else if (ps < hitCap && nodeSlot(nodeFirstChild[ps]!) === childSlot) {
    nodeFirstChild[ps] = next;
  }
  if (next > 0) {
    nodePrevSib[nodeSlot(next)] = prev;
  } else if (ps < hitCap && nodeSlot(nodeLastChild[ps]!) === childSlot) {
    nodeLastChild[ps] = prev;
  }
  nodePrevSib[childSlot] = 0;
  nodeNextSib[childSlot] = 0;
  nodeParentTable[childSlot] = 0;
}

export function __pui_setNodeInserted(
  parentNodeId: number,
  childNodeId: number,
  anchorNodeId: number,
): void {
  if (parentNodeId <= 0 || childNodeId <= 0) return;
  const ps = nodeSlot(parentNodeId);
  const cs = nodeSlot(childNodeId);
  const mx = ps > cs ? ps : cs;
  if (mx > maxTrackedNodeSlot) maxTrackedNodeSlot = mx;
  ensureHitCap(mx);
  unlinkChildFromParent(cs);
  nodeParentTable[cs] = parentNodeId;

  if (anchorNodeId > 0) {
    const as = nodeSlot(anchorNodeId);
    if (as > maxTrackedNodeSlot) maxTrackedNodeSlot = as;
    ensureHitCap(as);
    if (nodeParentTable[as] === parentNodeId) {
      const prev = nodePrevSib[as]!;
      nodePrevSib[cs] = prev;
      nodeNextSib[cs] = anchorNodeId;
      nodePrevSib[as] = childNodeId;
      if (prev > 0) {
        nodeNextSib[nodeSlot(prev)] = childNodeId;
      } else {
        nodeFirstChild[ps] = childNodeId;
      }
      return;
    }
  }

  const last = nodeLastChild[ps]!;
  nodePrevSib[cs] = last;
  nodeNextSib[cs] = 0;
  if (last > 0) {
    nodeNextSib[nodeSlot(last)] = childNodeId;
  } else {
    nodeFirstChild[ps] = childNodeId;
  }
  nodeLastChild[ps] = childNodeId;
}

export function __pui_setNodeRemoved(childNodeId: number): void {
  if (childNodeId <= 0) return;
  const cs = nodeSlot(childNodeId);
  if (cs < hitCap) {
    unlinkChildFromParent(cs);
  }
}

export function __pui_setNodeParent(childNodeId: number, parentNodeId: number): void {
  if (childNodeId <= 0) return;
  if (parentNodeId <= 0) {
    __pui_setNodeRemoved(childNodeId);
    return;
  }
  const s = nodeSlot(childNodeId);
  if (s > maxTrackedNodeSlot) maxTrackedNodeSlot = s;
  ensureHitCap(s);
  if (nodeParentTable[s] !== parentNodeId) {
    __pui_setNodeInserted(parentNodeId, childNodeId, 0);
  }
}

export function __pui_getNodeParent(nodeId: number): number {
  if (nodeId <= 0) return 0;
  const s = nodeSlot(nodeId);
  return s < hitCap ? nodeParentTable[s]! : 0;
}

export function __pui_bindEvent(
  nodeId: number,
  eventMask: number,
  handlerId: number,
  instId: number,
): void {
  if (nodeId <= 0) return;
  const s = nodeSlot(nodeId);
  if (s > maxTrackedNodeSlot) maxTrackedNodeSlot = s;
  ensureHitCap(s);
  nodeEventMask[s] = eventMask;
  nodeAotHandlerId[s] = handlerId;
  nodeAotInstId[s] = instId;
}

export function __pui_bindJsHandlers(
  nodeId: number,
  eventMask: number,
  handlers: BoundNodeHandlers | null,
): void {
  if (nodeId <= 0) return;
  const s = nodeSlot(nodeId);
  if (s > maxTrackedNodeSlot) maxTrackedNodeSlot = s;
  ensureHitCap(s);
  nodeEventMask[s] = eventMask;
  if (handlers && eventMask !== 0) {
    nodeJsHandlers.set(nodeId, handlers);
  } else if (nodeJsHandlers.size > 0) {
    nodeJsHandlers.delete(nodeId);
  }
}

export function __pui_setNodeHitRect(nodeId: number, rect: HitRect | undefined): void {
  if (nodeId <= 0) return;
  const s = nodeSlot(nodeId);
  if (s > maxTrackedNodeSlot) maxTrackedNodeSlot = s;
  ensureHitCap(s);
  if (!rect) {
    nodeHasHitRect[s] = 0;
    return;
  }
  nodeHasHitRect[s] = 1;
  const base = s * 4;
  nodeHitRects[base] = rect.x;
  nodeHitRects[base + 1] = rect.y;
  nodeHitRects[base + 2] = rect.w;
  nodeHitRects[base + 3] = rect.h;
}

export function __pui_getNodeHitRect(nodeId: number): HitRect | null {
  if (nodeId <= 0) return null;
  const s = nodeSlot(nodeId);
  if (s < hitCap && nodeHasHitRect[s] === 1) {
    const base = s * 4;
    return {
      x: nodeHitRects[base]!,
      y: nodeHitRects[base + 1]!,
      w: nodeHitRects[base + 2]!,
      h: nodeHitRects[base + 3]!,
    };
  }
  const host = globalThis.ui;
  if (host && typeof host.getNodeBounds === "function") {
    return host.getNodeBounds(nodeId);
  }
  return null;
}

export function __pui_setNodeDebugName(nodeId: number, debugName: string | undefined): void {
  if (nodeId <= 0) return;
  if (debugName) {
    nodeDebugNames.set(nodeId, debugName);
  } else if (nodeDebugNames.size > 0) {
    nodeDebugNames.delete(nodeId);
  }
}

export function __pui_getNodeDebugName(nodeId: number): string | undefined {
  return nodeDebugNames.get(nodeId);
}

function collectDebugNodesDfs(
  rootId: number,
  name: string,
  out: number[],
  stopFirst: boolean,
): boolean {
  const rs = nodeSlot(rootId);
  if (rs >= hitCap) return false;
  if (nodeDebugNames.get(rootId) === name) {
    out.push(rootId);
    if (stopFirst) return true;
  }
  let child = nodeFirstChild[rs]!;
  while (child > 0) {
    if (collectDebugNodesDfs(child, name, out, stopFirst)) return true;
    const cs = nodeSlot(child);
    child = cs < hitCap ? nodeNextSib[cs]! : 0;
  }
  return false;
}

export function __pui_findNodeByDebugName(name: string): number {
  if (nodeDebugNames.size === 0) return 0;
  const out: number[] = [];
  return collectDebugNodesDfs(1, name, out, true) ? out[0]! : 0;
}

export function __pui_findAllNodesByDebugName(name: string): number[] {
  if (nodeDebugNames.size === 0) return [];
  const out: number[] = [];
  collectDebugNodesDfs(1, name, out, false);
  return out;
}

export function __pui_installHostDriver(withDispatch?: <R>(fn: () => R) => R): void {
  const host = globalThis.ui as
    | (typeof globalThis.ui & {
        __pui_driver?: {
          findNodeByDebugName: (name: string) => number;
          findAllByDebugName: (name: string) => number[];
          fireEvent: (nid: number, code: number, arg0?: unknown, arg1?: unknown) => boolean;
        };
      })
    | undefined;
  if (!host) return;
  host.__pui_driver = {
    findNodeByDebugName: __pui_findNodeByDebugName,
    findAllByDebugName: __pui_findAllNodesByDebugName,
    fireEvent(nid: number, code: number, arg0?: unknown, arg1?: unknown): boolean {
      const s = nodeSlot(nid);
      const mask = s < hitCap ? nodeEventMask[s]! : 0;
      const ordBit = code >= 1 && code <= 16 ? 1 << (code - 1) : 0;
      const bit = (mask & ordBit) !== 0 ? ordBit : code;
      return withDispatch
        ? withDispatch(() => __pui_invokeNodeEvent(nid, bit, arg0, arg1))
        : __pui_invokeNodeEvent(nid, bit, arg0, arg1);
    },
  };
}

export function __pui_setNodeFocusable(
  nodeId: number,
  focusable: boolean,
  scopeId = 0,
  gridCols = 0,
): void {
  if (nodeId <= 0) return;
  const s = nodeSlot(nodeId);
  if (s > maxTrackedNodeSlot) maxTrackedNodeSlot = s;
  ensureHitCap(s);
  const wasFocusable = nodeFocusableFlag[s] === 1;
  nodeFocusableFlag[s] = focusable ? 1 : 0;
  nodeFocusScopeId[s] = scopeId;
  nodeFocusGridCols[s] = gridCols;
  if (focusable && !wasFocusable) {
    focusOrderList.push(nodeId);
  } else if (!focusable && wasFocusable) {
    const idx = focusOrderList.indexOf(nodeId);
    if (idx >= 0) focusOrderList.splice(idx, 1);
  }
}

export function __pui_isNodeFocusable(nodeId: number): boolean {
  if (nodeId <= 0) return false;
  const s = nodeSlot(nodeId);
  return s < hitCap && nodeFocusableFlag[s] === 1;
}

export function __pui_getNodeFocusMeta(nodeId: number): { scopeId: number; gridCols: number } {
  const s = nodeSlot(nodeId);
  if (s >= hitCap) return { scopeId: 0, gridCols: 0 };
  return {
    scopeId: nodeFocusScopeId[s]!,
    gridCols: nodeFocusGridCols[s]!,
  };
}

export function __pui_getFocusableNodes(activeScopeId = 0): readonly number[] {
  if (activeScopeId <= 0) return focusOrderList;
  const out: number[] = [];
  for (let i = 0; i < focusOrderList.length; i++) {
    const nid = focusOrderList[i]!;
    const s = nodeSlot(nid);
    if (s < hitCap && nodeFocusScopeId[s] === activeScopeId) {
      out.push(nid);
    }
  }
  return out;
}

export function __pui_resolveHitTarget(hitNodeId: number, requiredEventMask: number): number {
  let cur = hitNodeId;
  let guard = 0;
  while (cur > 0 && guard < 64) {
    const s = nodeSlot(cur);
    if (s < hitCap && (nodeEventMask[s]! & requiredEventMask) !== 0) {
      return cur;
    }
    cur = s < hitCap ? nodeParentTable[s]! : 0;
    guard += 1;
  }
  return 0;
}

export function __pui_invokeNodeEvent(
  targetNodeId: number,
  eventBit: number,
  arg0?: unknown,
  arg1?: unknown,
): boolean {
  if (targetNodeId <= 0) return false;
  const s = nodeSlot(targetNodeId);
  if (s >= hitCap || (nodeEventMask[s]! & eventBit) === 0) {
    return false;
  }

  const jsH = nodeJsHandlers.get(targetNodeId);
  if (jsH) {
    switch (eventBit) {
      case 1 << 0:
        jsH.onPress?.();
        return true;
      case 1 << 1:
        jsH.onLongPress?.();
        return true;
      case 1 << 2:
        jsH.onPanStart?.(arg0 as GestureEvent);
        return true;
      case 1 << 3:
        jsH.onPanMove?.(arg0 as GestureEvent);
        return true;
      case 1 << 4:
        jsH.onPanEnd?.(arg0 as GestureEvent);
        return true;
      case 1 << 5:
        jsH.onSwipe?.(arg0 as SwipeDirection, arg1 as GestureEvent);
        return true;
      case 1 << 6:
        jsH.onFocus?.();
        return true;
      case 1 << 7:
        jsH.onBlur?.();
        return true;
      case 1 << 8:
        jsH.onInput?.(arg0 as string);
        return true;
      case 1 << 9:
        jsH.onSubmit?.(arg0 as string);
        return true;
      case 1 << 10:
        jsH.onScroll?.(arg0 as number);
        return true;
      case 1 << 11:
        jsH.onEndReached?.(arg0 as number);
        return true;
    }
  }

  if (aotEventDispatcher && nodeAotHandlerId[s]! !== 0) {
    aotEventDispatcher(nodeAotHandlerId[s]!, nodeAotInstId[s]!, eventBit, arg0, arg1);
    return true;
  }
  return false;
}

export function __pui_unbindNode(nodeId: number): void {
  if (nodeId <= 0) return;
  const s = nodeSlot(nodeId);
  if (s < hitCap) {
    if (nodeFocusableFlag[s] === 1) {
      nodeFocusableFlag[s] = 0;
      const idx = focusOrderList.indexOf(nodeId);
      if (idx >= 0) focusOrderList.splice(idx, 1);
    }
    unlinkChildFromParent(s);
    nodeFirstChild[s] = 0;
    nodeLastChild[s] = 0;
    nodeEventMask[s] = 0;
    nodeAotHandlerId[s] = 0;
    nodeAotInstId[s] = 0;
    nodeFocusScopeId[s] = 0;
    nodeFocusGridCols[s] = 0;
    nodeHasHitRect[s] = 0;
  }
  if (nodeJsHandlers.size > 0) nodeJsHandlers.delete(nodeId);
  if (nodeDebugNames.size > 0) nodeDebugNames.delete(nodeId);
}

export function __pui_resetNodeTree(): void {
  if (maxTrackedNodeSlot > 0) {
    const lim = Math.min(hitCap, maxTrackedNodeSlot + 1);
    nodeParentTable.fill(0, 0, lim);
    nodeFirstChild.fill(0, 0, lim);
    nodeLastChild.fill(0, 0, lim);
    nodePrevSib.fill(0, 0, lim);
    nodeNextSib.fill(0, 0, lim);
    nodeEventMask.fill(0, 0, lim);
    nodeAotHandlerId.fill(0, 0, lim);
    nodeAotInstId.fill(0, 0, lim);
    nodeFocusableFlag.fill(0, 0, lim);
    nodeFocusScopeId.fill(0, 0, lim);
    nodeFocusGridCols.fill(0, 0, lim);
    nodeHasHitRect.fill(0, 0, lim);
    maxTrackedNodeSlot = 0;
  }
  if (nodeJsHandlers.size > 0) nodeJsHandlers.clear();
  if (nodeDebugNames.size > 0) nodeDebugNames.clear();
  focusOrderList.length = 0;
}

__pui_bootHooks.onNodeInsert = __pui_setNodeInserted;
__pui_bootHooks.onNodeRemove = __pui_setNodeRemoved;
__pui_bootHooks.onNodeDestroy = __pui_unbindNode;
__pui_bootHooks.setNodeParent = __pui_setNodeParent;
__pui_bootHooks.installHostDriver = __pui_installHostDriver;
__pui_bootHooks.setAotEventDispatcher = __pui_setAotEventDispatcher;
__pui_bootHooks.resolveButtonMask = resolveButtonMask;
__pui_registerKernelResetHook(__pui_resetNodeTree);
