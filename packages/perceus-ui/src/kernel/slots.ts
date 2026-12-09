/**
 * Typed-array component instance & slot allocator with O(1) free-list recycling
 * and `<Defer>` frame countdown queue (`docs/perceus-ui/implementation.md` Section 6.1).
 */

import { __pui_bootHooks } from "./constants";

export let __pui_NODES: Int32Array = new Int32Array(256);
export let __pui_NUMS: Float64Array = new Float64Array(256).fill(Number.NaN);
export let __pui_CAP_NUMS: Float64Array = new Float64Array(128);
export const __pui_CAP_STRS: string[] = [];
export let __pui_LOC_NUMS: Float64Array = new Float64Array(128);
export const __pui_LOC_STRS: string[] = [];
export const __pui_VALS: unknown[] = [];

let nodeTop = 0;
let numTop = 0;
let capNumTop = 0;
let capStrTop = 0;
let locNumTop = 0;
let locStrTop = 0;
let valTop = 0;

let instCap = 128;
let instTop = 1;
let instCompType = new Int32Array(instCap);
let instNodeBase = new Int32Array(instCap);
let instNumBase = new Int32Array(instCap);
let instCapNumBase = new Int32Array(instCap);
let instCapStrBase = new Int32Array(instCap);
let instLocNumBase = new Int32Array(instCap);
let instLocStrBase = new Int32Array(instCap);
let instValBase = new Int32Array(instCap);
// Interleaved 7-tuple per instance: `[nodeC, numC, capNumC, capStrC, locNumC, locStrC, valC]`
let instCounts = new Int32Array(instCap * 7);
let instLocalDirty = new Int32Array(instCap);
let instNextFree = new Int32Array(instCap);
let instAlive = new Uint8Array(instCap);
let freeListHeads = new Int32Array(64);

let frameHasLocalDirty = 0;
let activeInstCount = 0;

/** `[0] = globalLocalDirty (0|1)`, `[1] = pendingAotDefers.length` */
export const __pui_LOCAL_DIRTY_STATE = new Int32Array(2);

export {
  instNodeBase as __pui_INST_NB,
  instNumBase as __pui_INST_QB,
  instValBase as __pui_INST_VB,
  instCapNumBase as __pui_INST_CNB,
  instCapStrBase as __pui_INST_CSB,
  instLocNumBase as __pui_INST_LNB,
  instLocStrBase as __pui_INST_LSB,
  frameHasLocalDirty as __pui_FRAME_LOCAL_DIRTY,
};

function growI32(arr: Int32Array<ArrayBuffer>, c: number): Int32Array<ArrayBuffer> {
  const n = new Int32Array(c);
  n.set(arr);
  return n;
}

function growF64(
  arr: Float64Array<ArrayBuffer>,
  c: number,
  fill: number,
): Float64Array<ArrayBuffer> {
  const n = new Float64Array(c);
  if (fill !== 0) n.fill(fill);
  n.set(arr);
  return n;
}

function ensureCompTypeHead(ct: number): void {
  if (ct < freeListHeads.length) return;
  let c = freeListHeads.length;
  while (c <= ct) c *= 2;
  freeListHeads = growI32(freeListHeads, c);
}

function ensureInstCap(id: number): void {
  if (id < instCap) return;
  let c = instCap;
  while (c <= id) c *= 2;
  instCompType = growI32(instCompType, c);
  instNodeBase = growI32(instNodeBase, c);
  instNumBase = growI32(instNumBase, c);
  instCapNumBase = growI32(instCapNumBase, c);
  instCapStrBase = growI32(instCapStrBase, c);
  instLocNumBase = growI32(instLocNumBase, c);
  instLocStrBase = growI32(instLocStrBase, c);
  instValBase = growI32(instValBase, c);
  instCounts = growI32(instCounts, c * 7);
  instLocalDirty = growI32(instLocalDirty, c);
  instNextFree = growI32(instNextFree, c);
  const na = new Uint8Array(c);
  na.set(instAlive);
  instAlive = na;
  instCap = c;
}

export function __pui_allocInst(
  compType: number,
  _parentInst = 0,
  nodeCount = 0,
  numCount = 0,
  capNumCount = 0,
  capStrCount = 0,
  locNumCount = 0,
  locStrCount = 0,
  valCount = 0,
): number {
  if (compType >= freeListHeads.length) ensureCompTypeHead(compType);

  let prev = 0;
  let curr = freeListHeads[compType]!;
  while (curr !== 0) {
    const cb = curr * 7;
    if (
      instCounts[cb]! >= nodeCount &&
      instCounts[cb + 1]! >= numCount &&
      instCounts[cb + 2]! >= capNumCount &&
      instCounts[cb + 3]! >= capStrCount &&
      instCounts[cb + 4]! >= locNumCount &&
      instCounts[cb + 5]! >= locStrCount &&
      instCounts[cb + 6]! >= valCount
    ) {
      const next = instNextFree[curr]!;
      if (prev === 0) freeListHeads[compType] = next;
      else instNextFree[prev] = next;
      instNextFree[curr] = 0;
      instLocalDirty[curr] = -1;
      instAlive[curr] = 1;
      activeInstCount += 1;
      return curr;
    }
    prev = curr;
    curr = instNextFree[curr]!;
  }

  const inst = instTop++;
  if (inst >= instCap) ensureInstCap(inst);
  if (nodeTop + nodeCount > __pui_NODES.length) {
    let c = __pui_NODES.length;
    while (c < nodeTop + nodeCount) c *= 2;
    __pui_NODES = growI32(__pui_NODES as Int32Array<ArrayBuffer>, c);
  }
  if (numTop + numCount > __pui_NUMS.length) {
    let c = __pui_NUMS.length;
    while (c < numTop + numCount) c *= 2;
    __pui_NUMS = growF64(__pui_NUMS as Float64Array<ArrayBuffer>, c, Number.NaN);
  }
  if (capNumTop + capNumCount > __pui_CAP_NUMS.length) {
    let c = __pui_CAP_NUMS.length;
    while (c < capNumTop + capNumCount) c *= 2;
    __pui_CAP_NUMS = growF64(__pui_CAP_NUMS as Float64Array<ArrayBuffer>, c, 0);
  }
  if (locNumTop + locNumCount > __pui_LOC_NUMS.length) {
    let c = __pui_LOC_NUMS.length;
    while (c < locNumTop + locNumCount) c *= 2;
    __pui_LOC_NUMS = growF64(__pui_LOC_NUMS as Float64Array<ArrayBuffer>, c, 0);
  }

  instCompType[inst] = compType;
  instNodeBase[inst] = nodeTop;
  instNumBase[inst] = numTop;
  instCapNumBase[inst] = capNumTop;
  instCapStrBase[inst] = capStrTop;
  instLocNumBase[inst] = locNumTop;
  instLocStrBase[inst] = locStrTop;
  instValBase[inst] = valTop;
  const cb = inst * 7;
  instCounts[cb] = nodeCount;
  instCounts[cb + 1] = numCount;
  instCounts[cb + 2] = capNumCount;
  instCounts[cb + 3] = capStrCount;
  instCounts[cb + 4] = locNumCount;
  instCounts[cb + 5] = locStrCount;
  instCounts[cb + 6] = valCount;
  instLocalDirty[inst] = -1;
  instNextFree[inst] = 0;
  instAlive[inst] = 1;

  if (numCount > 0) __pui_NUMS.fill(Number.NaN, numTop, numTop + numCount);
  for (let i = 0; i < capStrCount; i++) __pui_CAP_STRS[capStrTop + i] = "";
  for (let i = 0; i < locStrCount; i++) __pui_LOC_STRS[locStrTop + i] = "";
  for (let i = 0; i < valCount; i++) __pui_VALS[valTop + i] = undefined;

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

export function __pui_freeInst(inst: number): void {
  if (inst <= 0 || inst >= instTop || instAlive[inst] === 0) return;

  const cb = inst * 7;
  const nBase = instNodeBase[inst]!;
  const nCount = instCounts[cb]!;
  const onDestroy = __pui_bootHooks.onNodeDestroy;
  for (let i = 0; i < nCount; i++) {
    const nid = __pui_NODES[nBase + i]!;
    if (nid > 0) {
      if (onDestroy !== undefined) onDestroy(nid);
      __pui_NODES[nBase + i] = 0;
    }
  }

  const qCount = instCounts[cb + 1]!;
  if (qCount > 0) {
    const qBase = instNumBase[inst]!;
    __pui_NUMS.fill(Number.NaN, qBase, qBase + qCount);
  }
  const cnCount = instCounts[cb + 2]!;
  if (cnCount > 0) {
    const cnBase = instCapNumBase[inst]!;
    __pui_CAP_NUMS.fill(0, cnBase, cnBase + cnCount);
  }
  const csCount = instCounts[cb + 3]!;
  if (csCount > 0) {
    const csBase = instCapStrBase[inst]!;
    for (let i = 0; i < csCount; i++) __pui_CAP_STRS[csBase + i] = "";
  }
  const lnCount = instCounts[cb + 4]!;
  if (lnCount > 0) {
    const lnBase = instLocNumBase[inst]!;
    __pui_LOC_NUMS.fill(0, lnBase, lnBase + lnCount);
  }
  const lsCount = instCounts[cb + 5]!;
  if (lsCount > 0) {
    const lsBase = instLocStrBase[inst]!;
    for (let i = 0; i < lsCount; i++) __pui_LOC_STRS[lsBase + i] = "";
  }
  const vCount = instCounts[cb + 6]!;
  if (vCount > 0) {
    const vBase = instValBase[inst]!;
    for (let i = 0; i < vCount; i++) __pui_VALS[vBase + i] = undefined;
  }

  instAlive[inst] = 0;
  instLocalDirty[inst] = 0;
  activeInstCount -= 1;

  const ct = instCompType[inst]!;
  if (ct >= freeListHeads.length) ensureCompTypeHead(ct);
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
  __pui_LOCAL_DIRTY_STATE[0] = 1;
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
  const was = __pui_LOCAL_DIRTY_STATE[0]! !== 0;
  __pui_LOCAL_DIRTY_STATE[0] = 0;
  return was;
}

export function __pui_hasGlobalLocalDirty(): boolean {
  return __pui_LOCAL_DIRTY_STATE[0]! !== 0;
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

const pendingDefersInst: number[] = [];
const pendingDefersSlot: number[] = [];
let deferAdvanceHook: (() => boolean) | null = null;

export function __pui_deferInit(instId: number, locSlot: number, frames: number): void {
  deferAdvanceHook = __pui_deferAdvanceInPre;
  const f = frames >= 1 ? Math.floor(frames) : 1;
  __pui_LOC_NUMS[instLocNumBase[instId]! + locSlot] = f;
  pendingDefersInst.push(instId);
  pendingDefersSlot.push(locSlot);
  __pui_LOCAL_DIRTY_STATE[1] = pendingDefersInst.length;
}

export function __pui_runPendingDefersInPre(): boolean {
  return deferAdvanceHook !== null ? deferAdvanceHook() : false;
}

export function __pui_deferAdvanceInPre(): boolean {
  let anyReady = false;
  for (let i = pendingDefersInst.length - 1; i >= 0; i--) {
    const instId = pendingDefersInst[i]!;
    if (instId <= 0 || instId >= instTop || instAlive[instId] === 0) {
      pendingDefersInst.splice(i, 1);
      pendingDefersSlot.splice(i, 1);
      continue;
    }
    const idx = instLocNumBase[instId]! + pendingDefersSlot[i]!;
    const rem = (__pui_LOC_NUMS[idx]! | 0) - 1;
    __pui_LOC_NUMS[idx] = rem;
    if (rem <= 0) {
      __pui_markLocalDirty(instId);
      pendingDefersInst.splice(i, 1);
      pendingDefersSlot.splice(i, 1);
      anyReady = true;
    }
  }
  __pui_LOCAL_DIRTY_STATE[1] = pendingDefersInst.length;
  return anyReady;
}

export function __pui_deferHasPending(): boolean {
  return __pui_LOCAL_DIRTY_STATE[1]! > 0;
}

export function __pui_resetSlots(): void {
  pendingDefersInst.length = 0;
  pendingDefersSlot.length = 0;
  if (nodeTop > 0) __pui_NODES.fill(0, 0, nodeTop);
  if (numTop > 0) __pui_NUMS.fill(Number.NaN, 0, numTop);
  if (capNumTop > 0) __pui_CAP_NUMS.fill(0, 0, capNumTop);
  if (capStrTop > 0) __pui_CAP_STRS.length = 0;
  if (locNumTop > 0) __pui_LOC_NUMS.fill(0, 0, locNumTop);
  if (locStrTop > 0) __pui_LOC_STRS.length = 0;
  if (valTop > 0) __pui_VALS.length = 0;
  nodeTop = 0;
  numTop = 0;
  capNumTop = 0;
  capStrTop = 0;
  locNumTop = 0;
  locStrTop = 0;
  valTop = 0;

  if (instTop > 1) {
    instAlive.fill(0, 0, instTop);
    instNextFree.fill(0, 0, instTop);
    freeListHeads.fill(0);
  }
  instTop = 1;
  activeInstCount = 0;
  __pui_LOCAL_DIRTY_STATE[0] = 0;
  __pui_LOCAL_DIRTY_STATE[1] = 0;
  frameHasLocalDirty = 0;
}
