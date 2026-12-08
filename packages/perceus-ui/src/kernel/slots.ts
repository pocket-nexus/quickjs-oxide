/**
 * Typed-array slot banks, component instance table with per-component-type free-list recycling,
 * and O(1) hit table (docs/perceus-ui/implementation.md Section 4).
 */

import type { GestureEvent, HitRect, SwipeDirection } from "../types";

// ---------------------------------------------------------------------------
// Primary Slot Banks (typed arrays that double on growth; zero model objects!)
// ---------------------------------------------------------------------------

export let __pui_NODES = new Int32Array(256);
export let __pui_NUMS = new Float64Array(256).fill(Number.NaN);
export let __pui_CAP_NUMS = new Float64Array(256);
export let __pui_CAP_STRS: string[] = new Array<string>(128).fill("");
export let __pui_LOC_NUMS = new Float64Array(128);
export let __pui_LOC_STRS: string[] = new Array<string>(64).fill("");
export let __pui_VALS: unknown[] = new Array<unknown>(128).fill(undefined);

let nodeTop = 0;
let numTop = 0;
let capNumTop = 0;
let capStrTop = 0;
let locNumTop = 0;
let locStrTop = 0;
let valTop = 0;

// ---------------------------------------------------------------------------
// Instance Table (parallel integer typed arrays + per-component-type free list)
// ---------------------------------------------------------------------------

let instCap = 128;
let instTop = 1; // 0 = no instance
let instCompType = new Int32Array(instCap);
let instParent = new Int32Array(instCap);
let instNodeBase = new Int32Array(instCap);
let instNodeCount = new Int32Array(instCap);
let instNumBase = new Int32Array(instCap);
let instNumCount = new Int32Array(instCap);
let instCapNumBase = new Int32Array(instCap);
let instCapNumCount = new Int32Array(instCap);
let instCapStrBase = new Int32Array(instCap);
let instCapStrCount = new Int32Array(instCap);
let instLocNumBase = new Int32Array(instCap);
let instLocNumCount = new Int32Array(instCap);
let instLocStrBase = new Int32Array(instCap);
let instLocStrCount = new Int32Array(instCap);
let instValBase = new Int32Array(instCap);
let instValCount = new Int32Array(instCap);
let instLocalDirty = new Int32Array(instCap);
let instLensId = new Int32Array(instCap);
let instNextFree = new Int32Array(instCap);
let instAlive = new Uint8Array(instCap);

// Free-list head per component type id (0 = empty)
let freeListHeads = new Int32Array(128);

let globalLocalDirty = false;
let frameHasLocalDirty = 0;
let activeInstCount = 0;

function growInt32(arr: Int32Array<ArrayBuffer>, newCap: number): Int32Array<ArrayBuffer> {
  const next = new Int32Array(newCap);
  next.set(arr);
  return next;
}

function growUint8(arr: Uint8Array<ArrayBuffer>, newCap: number): Uint8Array<ArrayBuffer> {
  const next = new Uint8Array(newCap);
  next.set(arr);
  return next;
}

function growFloat64(
  arr: Float64Array<ArrayBuffer>,
  newCap: number,
  fillVal: number,
): Float64Array<ArrayBuffer> {
  const next = new Float64Array(newCap);
  if (fillVal !== 0) next.fill(fillVal);
  next.set(arr);
  return next;
}

function growStrings(arr: string[], newCap: number): string[] {
  const oldLen = arr.length;
  arr.length = newCap;
  for (let i = oldLen; i < newCap; i++) arr[i] = "";
  return arr;
}

function growValues(arr: unknown[], newCap: number): unknown[] {
  const oldLen = arr.length;
  arr.length = newCap;
  for (let i = oldLen; i < newCap; i++) arr[i] = undefined;
  return arr;
}

function ensureSlotRanges(
  nodes: number,
  nums: number,
  capNums: number,
  capStrs: number,
  locNums: number,
  locStrs: number,
  vals: number,
): void {
  if (nodeTop + nodes > __pui_NODES.length) {
    let c = __pui_NODES.length;
    while (c < nodeTop + nodes) c *= 2;
    __pui_NODES = growInt32(__pui_NODES, c);
  }
  if (numTop + nums > __pui_NUMS.length) {
    let c = __pui_NUMS.length;
    while (c < numTop + nums) c *= 2;
    __pui_NUMS = growFloat64(__pui_NUMS, c, Number.NaN);
  }
  if (capNumTop + capNums > __pui_CAP_NUMS.length) {
    let c = __pui_CAP_NUMS.length;
    while (c < capNumTop + capNums) c *= 2;
    __pui_CAP_NUMS = growFloat64(__pui_CAP_NUMS, c, 0);
  }
  if (capStrTop + capStrs > __pui_CAP_STRS.length) {
    let c = __pui_CAP_STRS.length;
    while (c < capStrTop + capStrs) c *= 2;
    growStrings(__pui_CAP_STRS, c);
  }
  if (locNumTop + locNums > __pui_LOC_NUMS.length) {
    let c = __pui_LOC_NUMS.length;
    while (c < locNumTop + locNums) c *= 2;
    __pui_LOC_NUMS = growFloat64(__pui_LOC_NUMS, c, 0);
  }
  if (locStrTop + locStrs > __pui_LOC_STRS.length) {
    let c = __pui_LOC_STRS.length;
    while (c < locStrTop + locStrs) c *= 2;
    growStrings(__pui_LOC_STRS, c);
  }
  if (valTop + vals > __pui_VALS.length) {
    let c = __pui_VALS.length;
    while (c < valTop + vals) c *= 2;
    growValues(__pui_VALS, c);
  }
}

function ensureCompTypeHead(compType: number): void {
  if (compType < freeListHeads.length) return;
  let c = freeListHeads.length;
  while (c <= compType) c *= 2;
  freeListHeads = growInt32(freeListHeads, c);
}

function ensureInstCap(id: number): void {
  if (id < instCap) return;
  let c = instCap;
  while (c <= id) c *= 2;
  instCompType = growInt32(instCompType, c);
  instParent = growInt32(instParent, c);
  instNodeBase = growInt32(instNodeBase, c);
  instNodeCount = growInt32(instNodeCount, c);
  instNumBase = growInt32(instNumBase, c);
  instNumCount = growInt32(instNumCount, c);
  instCapNumBase = growInt32(instCapNumBase, c);
  instCapNumCount = growInt32(instCapNumCount, c);
  instCapStrBase = growInt32(instCapStrBase, c);
  instCapStrCount = growInt32(instCapStrCount, c);
  instLocNumBase = growInt32(instLocNumBase, c);
  instLocNumCount = growInt32(instLocNumCount, c);
  instLocStrBase = growInt32(instLocStrBase, c);
  instLocStrCount = growInt32(instLocStrCount, c);
  instValBase = growInt32(instValBase, c);
  instValCount = growInt32(instValCount, c);
  instLocalDirty = growInt32(instLocalDirty, c);
  instLensId = growInt32(instLensId, c);
  instNextFree = growInt32(instNextFree, c);
  instAlive = growUint8(instAlive, c);
  instCap = c;
}

/**
 * Allocate or recycle a component instance and its contiguous typed-array slot ranges.
 * Unmounted instances of the same `compType` and slot shape are recycled in O(1) via free list.
 */
export function __pui_allocInst(
  compType: number,
  parentInst = 0,
  nodeCount = 0,
  numCount = 0,
  capNumCount = 0,
  capStrCount = 0,
  locNumCount = 0,
  locStrCount = 0,
  valCount = 0,
): number {
  ensureCompTypeHead(compType);

  // Search free list for matching slot capacity (almost always the very first head entry!)
  let prev = 0;
  let curr = freeListHeads[compType]!;
  while (curr !== 0) {
    if (
      instNodeCount[curr]! >= nodeCount &&
      instNumCount[curr]! >= numCount &&
      instCapNumCount[curr]! >= capNumCount &&
      instCapStrCount[curr]! >= capStrCount &&
      instLocNumCount[curr]! >= locNumCount &&
      instLocStrCount[curr]! >= locStrCount &&
      instValCount[curr]! >= valCount
    ) {
      const next = instNextFree[curr]!;
      if (prev === 0) {
        freeListHeads[compType] = next;
      } else {
        instNextFree[prev] = next;
      }
      instNextFree[curr] = 0;
      instParent[curr] = parentInst;
      instLocalDirty[curr] = -1;
      instLensId[curr] = 0;
      instAlive[curr] = 1;
      activeInstCount += 1;
      return curr;
    }
    prev = curr;
    curr = instNextFree[curr]!;
  }

  const inst = instTop++;
  ensureInstCap(inst);
  ensureSlotRanges(
    nodeCount,
    numCount,
    capNumCount,
    capStrCount,
    locNumCount,
    locStrCount,
    valCount,
  );

  instCompType[inst] = compType;
  instParent[inst] = parentInst;
  instNodeBase[inst] = nodeTop;
  instNodeCount[inst] = nodeCount;
  instNumBase[inst] = numTop;
  instNumCount[inst] = numCount;
  instCapNumBase[inst] = capNumTop;
  instCapNumCount[inst] = capNumCount;
  instCapStrBase[inst] = capStrTop;
  instCapStrCount[inst] = capStrCount;
  instLocNumBase[inst] = locNumTop;
  instLocNumCount[inst] = locNumCount;
  instLocStrBase[inst] = locStrTop;
  instLocStrCount[inst] = locStrCount;
  instValBase[inst] = valTop;
  instValCount[inst] = valCount;
  instLocalDirty[inst] = -1;
  instLensId[inst] = 0;
  instNextFree[inst] = 0;
  instAlive[inst] = 1;

  // Ensure num slots start at NaN so the initial comparison always triggers host write
  for (let i = 0; i < numCount; i++) {
    __pui_NUMS[numTop + i] = Number.NaN;
  }
  for (let i = 0; i < valCount; i++) {
    __pui_VALS[valTop + i] = undefined;
  }

  nodeTop += nodeCount;
  numTop += numCount;
  capNumTop += capNumCount;
  capStrTop += capStrCount;
  locNumTop += locNumCount;
  locStrTop += locStrCount;
  valTop += valCount;
  activeInstCount += 1;
  return inst;
}

/**
 * Unmount an instance and return all of its slot ranges to its component type's free list.
 */
export function __pui_freeInst(inst: number): void {
  if (inst <= 0 || inst >= instTop || instAlive[inst] === 0) return;

  const nBase = instNodeBase[inst]!;
  const nCount = instNodeCount[inst]!;
  for (let i = 0; i < nCount; i++) {
    const nid = __pui_NODES[nBase + i]!;
    if (nid > 0) {
      __pui_unbindNode(nid);
      __pui_NODES[nBase + i] = 0;
    }
  }

  const qBase = instNumBase[inst]!;
  const qCount = instNumCount[inst]!;
  for (let i = 0; i < qCount; i++) {
    __pui_NUMS[qBase + i] = Number.NaN;
  }

  const cnBase = instCapNumBase[inst]!;
  const cnCount = instCapNumCount[inst]!;
  for (let i = 0; i < cnCount; i++) {
    __pui_CAP_NUMS[cnBase + i] = 0;
  }

  const csBase = instCapStrBase[inst]!;
  const csCount = instCapStrCount[inst]!;
  for (let i = 0; i < csCount; i++) {
    __pui_CAP_STRS[csBase + i] = "";
  }

  const lnBase = instLocNumBase[inst]!;
  const lnCount = instLocNumCount[inst]!;
  for (let i = 0; i < lnCount; i++) {
    __pui_LOC_NUMS[lnBase + i] = 0;
  }

  const lsBase = instLocStrBase[inst]!;
  const lsCount = instLocStrCount[inst]!;
  for (let i = 0; i < lsCount; i++) {
    __pui_LOC_STRS[lsBase + i] = "";
  }

  const vBase = instValBase[inst]!;
  const vCount = instValCount[inst]!;
  for (let i = 0; i < vCount; i++) {
    __pui_VALS[vBase + i] = undefined;
  }

  instAlive[inst] = 0;
  instParent[inst] = 0;
  instLocalDirty[inst] = 0;
  instLensId[inst] = 0;
  activeInstCount -= 1;

  const ct = instCompType[inst]!;
  ensureCompTypeHead(ct);
  instNextFree[inst] = freeListHeads[ct]!;
  freeListHeads[ct] = inst;
}

export function __pui_isInstAlive(inst: number): boolean {
  return inst > 0 && inst < instTop && instAlive[inst] === 1;
}

export function __pui_nodeBase(inst: number): number {
  return instNodeBase[inst]!;
}

export function __pui_numBase(inst: number): number {
  return instNumBase[inst]!;
}

export function __pui_capNumBase(inst: number): number {
  return instCapNumBase[inst]!;
}

export function __pui_capStrBase(inst: number): number {
  return instCapStrBase[inst]!;
}

export function __pui_locNumBase(inst: number): number {
  return instLocNumBase[inst]!;
}

export function __pui_locStrBase(inst: number): number {
  return instLocStrBase[inst]!;
}

export function __pui_valBase(inst: number): number {
  return instValBase[inst]!;
}

export function __pui_markLocalDirty(inst: number, bit = 1): void {
  if (inst > 0 && inst < instTop) {
    instLocalDirty[inst] = instLocalDirty[inst]! | bit;
  }
  globalLocalDirty = true;
  frameHasLocalDirty = 1;
}

export function __pui_consumeInstLocalDirty(inst: number): number {
  if (inst <= 0 || inst >= instTop) return 0;
  const mask = instLocalDirty[inst]!;
  instLocalDirty[inst] = 0;
  return mask;
}

export function __pui_hasFrameLocalDirty(): number {
  return frameHasLocalDirty;
}

export function __pui_clearFrameLocalDirty(): void {
  frameHasLocalDirty = 0;
}

export function __pui_consumeGlobalLocalDirty(): boolean {
  const was = globalLocalDirty;
  globalLocalDirty = false;
  return was;
}

export function __pui_hasGlobalLocalDirty(): boolean {
  return globalLocalDirty;
}

export function __pui_slotStats(): {
  readonly activeInstances: number;
  readonly totalAllocatedInstances: number;
  readonly nodeSlotsUsed: number;
  readonly numSlotsUsed: number;
} {
  return {
    activeInstances: activeInstCount,
    totalAllocatedInstances: instTop - 1,
    nodeSlotsUsed: nodeTop,
    numSlotsUsed: numTop,
  };
}

// ---------------------------------------------------------------------------
// Hit Table & Node Metadata (O(1) touch-to-handler resolution, no JS node tree)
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

let aotEventDispatcher: AotEventCallback | null = null;

export function __pui_setAotEventDispatcher(fn: AotEventCallback | null): void {
  aotEventDispatcher = fn;
}

function nodeSlot(nodeId: number): number {
  return nodeId & NODE_SLOT_MASK;
}

function ensureHitCap(slot: number): void {
  if (slot < hitCap) return;
  let c = hitCap;
  while (c <= slot) c *= 2;
  nodeParentTable = growInt32(nodeParentTable, c);
  nodeFirstChild = growInt32(nodeFirstChild, c);
  nodeLastChild = growInt32(nodeLastChild, c);
  nodePrevSib = growInt32(nodePrevSib, c);
  nodeNextSib = growInt32(nodeNextSib, c);
  nodeEventMask = growInt32(nodeEventMask, c);
  nodeAotHandlerId = growInt32(nodeAotHandlerId, c);
  nodeAotInstId = growInt32(nodeAotInstId, c);
  nodeFocusableFlag = growUint8(nodeFocusableFlag, c);
  nodeFocusScopeId = growInt32(nodeFocusScopeId, c);
  nodeFocusGridCols = growInt32(nodeFocusGridCols, c);
  nodeHasHitRect = growUint8(nodeHasHitRect, c);
  nodeHitRects = growFloat64(nodeHitRects, c * 4, 0);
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
  } else if (ps < hitCap && nodeFirstChild[ps] === (nodeFirstChild[ps]!)) {
    if (nodeSlot(nodeFirstChild[ps]!) === childSlot) {
      nodeFirstChild[ps] = next;
    }
  }
  if (next > 0) {
    nodePrevSib[nodeSlot(next)] = prev;
  } else if (ps < hitCap) {
    if (nodeSlot(nodeLastChild[ps]!) === childSlot) {
      nodeLastChild[ps] = prev;
    }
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
  ensureHitCap(Math.max(ps, cs));
  unlinkChildFromParent(cs);
  nodeParentTable[cs] = parentNodeId;

  if (anchorNodeId > 0) {
    const as = nodeSlot(anchorNodeId);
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

/**
 * Compiled AOT event registration (`__pui_bindEvent`).
 */
export function __pui_bindEvent(
  nodeId: number,
  eventMask: number,
  handlerId: number,
  instId: number,
): void {
  if (nodeId <= 0) return;
  const s = nodeSlot(nodeId);
  ensureHitCap(s);
  nodeEventMask[s] = eventMask;
  nodeAotHandlerId[s] = handlerId;
  nodeAotInstId[s] = instId;
}

/**
 * Reference TS mode handler binding on a host node handle.
 */
export function __pui_bindJsHandlers(
  nodeId: number,
  eventMask: number,
  handlers: BoundNodeHandlers | null,
): void {
  if (nodeId <= 0) return;
  const s = nodeSlot(nodeId);
  ensureHitCap(s);
  nodeEventMask[s] = eventMask;
  if (handlers && eventMask !== 0) {
    nodeJsHandlers.set(nodeId, handlers);
  } else {
    nodeJsHandlers.delete(nodeId);
  }
}

export function __pui_setNodeHitRect(nodeId: number, rect: HitRect | undefined): void {
  if (nodeId <= 0) return;
  const s = nodeSlot(nodeId);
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
  } else {
    nodeDebugNames.delete(nodeId);
  }
}

export function __pui_getNodeDebugName(nodeId: number): string | undefined {
  return nodeDebugNames.get(nodeId);
}

function collectDebugNodesDfs(rootId: number, name: string, out: number[], stopFirst: boolean): boolean {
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
  if (collectDebugNodesDfs(1, name, out, true)) {
    return out[0]!;
  }
  return 0;
}

export function __pui_findAllNodesByDebugName(name: string): number[] {
  if (nodeDebugNames.size === 0) return [];
  const out: number[] = [];
  collectDebugNodesDfs(1, name, out, false);
  return out;
}

export function __pui_installHostDriver(
  withDispatch?: <R>(fn: () => R) => R,
): void {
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

/**
 * Find the nearest node at or above `hitNodeId` in the integer parent table
 * that declares a matching `requiredEventMask` bit. Zero JS tree walk!
 */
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
  if (s >= hitCap || (nodeEventMask[s]! & eventBit) === 0) return false;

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
  nodeJsHandlers.delete(nodeId);
  nodeDebugNames.delete(nodeId);
}

const pendingAotDefers: Array<{ instId: number; locSlot: number }> = [];

export function __pui_deferInit(instId: number, locSlot: number, frames: number): void {
  const f = frames >= 1 ? Math.floor(frames) : 1;
  __pui_LOC_NUMS[instLocNumBase[instId]! + locSlot] = f;
  pendingAotDefers.push({ instId, locSlot });
}

export function __pui_deferAdvanceInPre(): boolean {
  let anyReady = false;
  for (let i = pendingAotDefers.length - 1; i >= 0; i--) {
    const entry = pendingAotDefers[i]!;
    if (entry.instId <= 0 || entry.instId >= instTop || instAlive[entry.instId] === 0) {
      pendingAotDefers.splice(i, 1);
      continue;
    }
    const idx = instLocNumBase[entry.instId]! + entry.locSlot;
    const rem = (__pui_LOC_NUMS[idx]! | 0) - 1;
    __pui_LOC_NUMS[idx] = rem;
    if (rem <= 0) {
      __pui_markLocalDirty(entry.instId);
      pendingAotDefers.splice(i, 1);
      anyReady = true;
    }
  }
  return anyReady;
}

export function __pui_deferHasPending(): boolean {
  return pendingAotDefers.length > 0;
}

export function __pui_resetSlots(): void {
  pendingAotDefers.length = 0;
  __pui_NODES.fill(0);
  __pui_NUMS.fill(Number.NaN);
  __pui_CAP_NUMS.fill(0);
  __pui_CAP_STRS.fill("");
  __pui_LOC_NUMS.fill(0);
  __pui_LOC_STRS.fill("");
  __pui_VALS.fill(undefined);
  nodeTop = 0;
  numTop = 0;
  capNumTop = 0;
  capStrTop = 0;
  locNumTop = 0;
  locStrTop = 0;
  valTop = 0;

  instTop = 1;
  activeInstCount = 0;
  instAlive.fill(0);
  instNextFree.fill(0);
  freeListHeads.fill(0);
  globalLocalDirty = false;
  frameHasLocalDirty = 0;

  nodeParentTable.fill(0);
  nodeFirstChild.fill(0);
  nodeLastChild.fill(0);
  nodePrevSib.fill(0);
  nodeNextSib.fill(0);
  nodeEventMask.fill(0);
  nodeAotHandlerId.fill(0);
  nodeAotInstId.fill(0);
  nodeFocusableFlag.fill(0);
  nodeFocusScopeId.fill(0);
  nodeFocusGridCols.fill(0);
  nodeHasHitRect.fill(0);
  nodeJsHandlers.clear();
  nodeDebugNames.clear();
  focusOrderList.length = 0;
}
