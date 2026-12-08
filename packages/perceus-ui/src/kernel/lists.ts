/**
 * Keyed list reconciler (`<For>`), positional list reconciler (`<Index>`),
 * branch regions (`<Show>`, `<Switch>`), and fixed-capacity dirty-row buffers
 * (docs/perceus-ui/implementation.md Sections 3.5 & 6.1).
 *
 * Numeric keys use a generation-stamped open-addressing hash table over typed arrays
 * (O(1) clear, zero heap allocations). Moves are minimized via O(k log k) Longest
 * Increasing Subsequence (LIS) over pre-allocated typed-array workspaces.
 */

import { __pui_insert, __pui_remove } from "./host_ops";

// ---------------------------------------------------------------------------
// Generation-Stamped Typed-Array Open-Addressing Hash Table (Numeric Keys)
// ---------------------------------------------------------------------------

let numHashCap = 256; // always a power of 2
let numHashKeys = new Float64Array(numHashCap);
let numHashVals = new Int32Array(numHashCap);
let numHashGen = new Int32Array(numHashCap);
let currentHashGen = 1;
const f64Scratch = new Float64Array(1);
const u32Scratch = new Uint32Array(f64Scratch.buffer);

function ensureNumHashCap(itemCount: number): void {
  // Keep load factor <= 0.4 for fast linear probing
  let needed = 64;
  while (needed < itemCount * 3) needed *= 2;
  if (needed > numHashCap) {
    numHashCap = needed;
    numHashKeys = new Float64Array(numHashCap);
    numHashVals = new Int32Array(numHashCap);
    numHashGen = new Int32Array(numHashCap);
    currentHashGen = 1;
    return;
  }
  currentHashGen += 1;
  if (currentHashGen >= 0x7ffffff0) {
    numHashGen.fill(0);
    currentHashGen = 1;
  }
}

function hashFloat64(key: number, mask: number): number {
  // Canonicalize -0 to +0
  f64Scratch[0] = key === 0 ? 0 : key;
  let h = (u32Scratch[0]! ^ u32Scratch[1]!) >>> 0;
  h ^= h >>> 16;
  h = Math.imul(h, 0x85ebca6b) >>> 0;
  h ^= h >>> 13;
  return h & mask;
}

/**
 * Insert `(key, value)` into the current generation. Returns existing index if duplicate, else `-1`.
 */
function numHashPut(key: number, val: number): number {
  const normKey = key === 0 ? 0 : key;
  const mask = numHashCap - 1;
  let slot = hashFloat64(normKey, mask);
  while (numHashGen[slot] === currentHashGen) {
    if (Object.is(numHashKeys[slot]!, normKey)) {
      return numHashVals[slot]!;
    }
    slot = (slot + 1) & mask;
  }
  numHashGen[slot] = currentHashGen;
  numHashKeys[slot] = normKey;
  numHashVals[slot] = val;
  return -1;
}

function numHashGet(key: number): number {
  const normKey = key === 0 ? 0 : key;
  const mask = numHashCap - 1;
  let slot = hashFloat64(normKey, mask);
  while (numHashGen[slot] === currentHashGen) {
    if (Object.is(numHashKeys[slot]!, normKey)) {
      return numHashVals[slot]!;
    }
    slot = (slot + 1) & mask;
  }
  return -1;
}

// Reused session Map for string keys
const strKeyMap = new Map<string, number>();

// ---------------------------------------------------------------------------
// Pre-Allocated LIS Typed-Array Workspaces (O(k log k), zero steady-state alloc)
// ---------------------------------------------------------------------------

let lisCap = 128;
let oldIdxForNew = new Int32Array(lisCap);
let lisPilesVal = new Int32Array(lisCap);
let lisPilesPos = new Int32Array(lisCap);
let lisPred = new Int32Array(lisCap);
let lisKeepStamp = new Int32Array(lisCap);
let currentLisGen = 1;

function ensureLisWorkspace(len: number): void {
  if (len > lisCap) {
    let c = lisCap;
    while (c < len) c *= 2;
    oldIdxForNew = new Int32Array(c);
    lisPilesVal = new Int32Array(c);
    lisPilesPos = new Int32Array(c);
    lisPred = new Int32Array(c);
    lisKeepStamp = new Int32Array(c);
    lisCap = c;
    currentLisGen = 1;
    return;
  }
  currentLisGen += 1;
  if (currentLisGen >= 0x7ffffff0) {
    lisKeepStamp.fill(0);
    currentLisGen = 1;
  }
}

/**
 * Stamp `lisKeepStamp[pos] = currentLisGen` for positions belonging to the
 * Longest Increasing Subsequence of non-negative values in `oldIdxForNew[0..len)`.
 */
function markLongestIncreasingSubsequence(len: number): void {
  let pileCount = 0;

  for (let i = 0; i < len; i++) {
    const val = oldIdxForNew[i]!;
    if (val < 0) continue;

    // Binary search smallest pile top >= val
    let lo = 0;
    let hi = pileCount;
    while (lo < hi) {
      const mid = (lo + hi) >>> 1;
      if (lisPilesVal[mid]! < val) {
        lo = mid + 1;
      } else {
        hi = mid;
      }
    }

    lisPilesVal[lo] = val;
    lisPilesPos[lo] = i;
    lisPred[i] = lo > 0 ? lisPilesPos[lo - 1]! : -1;
    if (lo === pileCount) {
      pileCount += 1;
    }
  }

  let k = pileCount > 0 ? lisPilesPos[pileCount - 1]! : -1;
  while (k >= 0) {
    lisKeepStamp[k] = currentLisGen;
    k = lisPred[k]!;
  }
}

// ---------------------------------------------------------------------------
// List Regions, Row Pools & Dirty-Row Buffers
// ---------------------------------------------------------------------------

export interface MountedRowHandle {
  instId: number;
  rootNodeId: number;
}

export interface ListRegionState {
  readonly id: number;
  parentNode: number;
  endAnchor: number;
  kind: "num" | "str" | "index" | "branch";
  count: number;
  numKeys: Float64Array;
  strKeys: string[];
  instIds: Int32Array;
  rootNodes: Int32Array;
  // Dirty-row fixed-capacity buffer (`implementation.md` Section 3.5)
  readonly dirtyRows: Int32Array;
  dirtyCount: number;
  dirtyOverflow: boolean;
  // Branch state (`Show` / `Switch`)
  activeBranch: number;
  branchInsts: number[];
  branchNodes: number[];
}

const DIRTY_ROW_CAPACITY = 64;
const regions: Array<ListRegionState | null> = [null];
const freeRegionIds: number[] = [];
let checkDuplicateKeys = true;

export function __pui_setDuplicateKeyCheck(enabled: boolean): void {
  checkDuplicateKeys = enabled;
}

export function __pui_allocRegion(
  parentNode: number,
  endAnchor = 0,
  initialCap = 16,
): number {
  const cap = Math.max(4, initialCap);
  const reused = freeRegionIds.pop();
  const state: ListRegionState = {
    id: reused ?? regions.length,
    parentNode,
    endAnchor,
    kind: "num",
    count: 0,
    numKeys: new Float64Array(cap),
    strKeys: [],
    instIds: new Int32Array(cap),
    rootNodes: new Int32Array(cap),
    dirtyRows: new Int32Array(DIRTY_ROW_CAPACITY),
    dirtyCount: 0,
    dirtyOverflow: false,
    activeBranch: -1,
    branchInsts: [],
    branchNodes: [],
  };
  if (reused !== undefined) {
    regions[reused] = state;
    return reused;
  }
  regions.push(state);
  return state.id;
}

export function __pui_getRegion(regionId: number): ListRegionState {
  const r = regions[regionId];
  if (!r) {
    throw new Error(`Perceus-UI: invalid region handle ${regionId}`);
  }
  return r;
}

export function __pui_freeRegion(
  regionId: number,
  unmountRow?: (instId: number, rootNodeId: number) => void,
): void {
  const r = regions[regionId];
  if (!r) return;
  if (unmountRow) {
    for (let i = 0; i < r.count; i++) {
      unmountRow(r.instIds[i]!, r.rootNodes[i]!);
    }
    for (let i = 0; i < r.branchInsts.length; i++) {
      if (r.branchInsts[i]! > 0 || r.branchNodes[i]! > 0) {
        unmountRow(r.branchInsts[i]!, r.branchNodes[i]!);
      }
    }
  }
  regions[regionId] = null;
  freeRegionIds.push(regionId);
}

/**
 * Record a single row index in a list region's fixed-capacity dirty-row buffer
 * so element updates cost O(1) without scanning unmodified rows (`implementation.md` 3.5).
 */
export function __pui_markRowDirty(regionId: number, rowIndex: number): void {
  const r = regions[regionId];
  if (!r || rowIndex < 0 || r.dirtyOverflow) return;
  for (let i = 0; i < r.dirtyCount; i++) {
    if (r.dirtyRows[i] === rowIndex) return;
  }
  if (r.dirtyCount >= DIRTY_ROW_CAPACITY) {
    r.dirtyOverflow = true;
    return;
  }
  r.dirtyRows[r.dirtyCount++] = rowIndex;
}

export function __pui_patchDirtyRows(
  regionId: number,
  patchRow: (instId: number, rowIndex: number) => void,
): void {
  const r = __pui_getRegion(regionId);
  if (r.dirtyOverflow) {
    for (let i = 0; i < r.count; i++) {
      patchRow(r.instIds[i]!, i);
    }
  } else {
    for (let i = 0; i < r.dirtyCount; i++) {
      const idx = r.dirtyRows[i]!;
      if (idx >= 0 && idx < r.count) {
        patchRow(r.instIds[idx]!, idx);
      }
    }
  }
  r.dirtyCount = 0;
  r.dirtyOverflow = false;
}

function ensureRegionRowBuffers(r: ListRegionState, needed: number): {
  nextInsts: Int32Array;
  nextNodes: Int32Array;
} {
  let cap = r.instIds.length;
  while (cap < needed) cap *= 2;
  return {
    nextInsts: new Int32Array(cap),
    nextNodes: new Int32Array(cap),
  };
}

// Reusable secondary arrays for double-buffering region state without steady-state alloc
let scratchInsts = new Int32Array(128);
let scratchNodes = new Int32Array(128);
let scratchNumKeys = new Float64Array(128);

function ensureScratch(needed: number): void {
  if (needed <= scratchInsts.length) return;
  let c = scratchInsts.length;
  while (c < needed) c *= 2;
  scratchInsts = new Int32Array(c);
  scratchNodes = new Int32Array(c);
  scratchNumKeys = new Float64Array(c);
}

/**
 * Reconcile a numeric-keyed `<For>` region with prefix/suffix trimming,
 * generation-stamped typed-array open-addressing lookup, and LIS minimal moves.
 */
export function __pui_forReconcileNum(
  regionId: number,
  newKeys: ArrayLike<number>,
  newLen: number,
  mountRow: (newIndex: number, parentNode: number, anchorNode: number) => MountedRowHandle,
  patchRow: ((instId: number, newIndex: number, oldIndex: number) => void) | null,
  unmountRow: (instId: number, rootNodeId: number) => void,
): void {
  const r = __pui_getRegion(regionId);
  r.kind = "num";
  const parent = r.parentNode;
  const oldLen = r.count;
  const oldKeys = r.numKeys;
  const oldInsts = r.instIds;
  const oldNodes = r.rootNodes;

  if (checkDuplicateKeys && newLen > 1) {
    ensureNumHashCap(newLen);
    for (let i = 0; i < newLen; i++) {
      const prev = numHashPut(newKeys[i]!, i);
      if (prev !== -1) {
        throw new Error(
          `Perceus-UI: duplicate numeric key ${newKeys[i]!} in <For> at indices ${prev} and ${i}`,
        );
      }
    }
  }

  ensureScratch(Math.max(newLen, 4));
  if (r.instIds.length < newLen) {
    const grown = ensureRegionRowBuffers(r, newLen);
    const grownKeys = new Float64Array(grown.nextInsts.length);
    grownKeys.set(r.numKeys.subarray(0, oldLen));
    grown.nextInsts.set(r.instIds.subarray(0, oldLen));
    grown.nextNodes.set(r.rootNodes.subarray(0, oldLen));
    r.numKeys = grownKeys;
    r.instIds = grown.nextInsts;
    r.rootNodes = grown.nextNodes;
  }

  // Fast path: empty -> empty
  if (oldLen === 0 && newLen === 0) return;

  // Fast path: mount all into empty region
  if (oldLen === 0) {
    for (let i = 0; i < newLen; i++) {
      const m = mountRow(i, parent, r.endAnchor);
      r.numKeys[i] = newKeys[i]!;
      r.instIds[i] = m.instId;
      r.rootNodes[i] = m.rootNodeId;
    }
    r.count = newLen;
    r.dirtyCount = 0;
    r.dirtyOverflow = false;
    return;
  }

  // Fast path: clear all
  if (newLen === 0) {
    for (let i = 0; i < oldLen; i++) {
      unmountRow(oldInsts[i]!, oldNodes[i]!);
    }
    r.count = 0;
    r.dirtyCount = 0;
    r.dirtyOverflow = false;
    return;
  }

  let start = 0;
  let oldEnd = oldLen - 1;
  let newEnd = newLen - 1;

  // 1. Common prefix
  while (start <= oldEnd && start <= newEnd && Object.is(oldKeys[start]!, newKeys[start]!)) {
    scratchInsts[start] = oldInsts[start]!;
    scratchNodes[start] = oldNodes[start]!;
    scratchNumKeys[start] = newKeys[start]!;
    patchRow?.(oldInsts[start]!, start, start);
    start += 1;
  }

  // 2. Common suffix
  while (oldEnd >= start && newEnd >= start && Object.is(oldKeys[oldEnd]!, newKeys[newEnd]!)) {
    scratchInsts[newEnd] = oldInsts[oldEnd]!;
    scratchNodes[newEnd] = oldNodes[oldEnd]!;
    scratchNumKeys[newEnd] = newKeys[newEnd]!;
    patchRow?.(oldInsts[oldEnd]!, newEnd, oldEnd);
    oldEnd -= 1;
    newEnd -= 1;
  }

  let cursorAnchor = newEnd + 1 < newLen ? scratchNodes[newEnd + 1]! : r.endAnchor;

  if (start > oldEnd && start <= newEnd) {
    // 3. Pure insertion slice
    for (let i = start; i <= newEnd; i++) {
      const m = mountRow(i, parent, cursorAnchor);
      scratchInsts[i] = m.instId;
      scratchNodes[i] = m.rootNodeId;
      scratchNumKeys[i] = newKeys[i]!;
    }
  } else if (start > newEnd && start <= oldEnd) {
    // 4. Pure removal slice
    for (let i = start; i <= oldEnd; i++) {
      unmountRow(oldInsts[i]!, oldNodes[i]!);
    }
  } else if (start <= oldEnd && start <= newEnd) {
    // 5. General keyed reconcile via open-addressing typed-array hash + LIS
    const span = newEnd - start + 1;
    ensureNumHashCap(span);
    for (let i = start; i <= newEnd; i++) {
      numHashPut(newKeys[i]!, i);
      scratchNumKeys[i] = newKeys[i]!;
    }

    ensureLisWorkspace(span);
    for (let i = 0; i < span; i++) {
      oldIdxForNew[i] = -1;
    }

    let moved = false;
    let maxNewSoFar = -1;

    for (let oldIdx = start; oldIdx <= oldEnd; oldIdx++) {
      const newIdx = numHashGet(oldKeys[oldIdx]!);
      if (newIdx === -1) {
        unmountRow(oldInsts[oldIdx]!, oldNodes[oldIdx]!);
      } else {
        oldIdxForNew[newIdx - start] = oldIdx;
        scratchInsts[newIdx] = oldInsts[oldIdx]!;
        scratchNodes[newIdx] = oldNodes[oldIdx]!;
        if (newIdx < maxNewSoFar) {
          moved = true;
        } else {
          maxNewSoFar = newIdx;
        }
      }
    }

    if (moved) {
      markLongestIncreasingSubsequence(span);
    }

    for (let rel = span - 1; rel >= 0; rel--) {
      const newIdx = start + rel;
      const oldIdx = oldIdxForNew[rel]!;
      if (oldIdx === -1) {
        const m = mountRow(newIdx, parent, cursorAnchor);
        scratchInsts[newIdx] = m.instId;
        scratchNodes[newIdx] = m.rootNodeId;
        cursorAnchor = m.rootNodeId;
      } else {
        const rowNode = scratchNodes[newIdx]!;
        if (moved && lisKeepStamp[rel] !== currentLisGen) {
          __pui_insert(parent, rowNode, cursorAnchor);
        }
        patchRow?.(scratchInsts[newIdx]!, newIdx, oldIdx);
        cursorAnchor = rowNode;
      }
    }
  }

  for (let i = 0; i < newLen; i++) {
    r.numKeys[i] = scratchNumKeys[i]!;
    r.instIds[i] = scratchInsts[i]!;
    r.rootNodes[i] = scratchNodes[i]!;
  }
  r.count = newLen;
  r.dirtyCount = 0;
  r.dirtyOverflow = false;
}

/**
 * Reconcile a string-keyed `<For>` region using the session-reused string key map + LIS.
 */
export function __pui_forReconcileStr(
  regionId: number,
  newKeys: readonly string[],
  newLen: number,
  mountRow: (newIndex: number, parentNode: number, anchorNode: number) => MountedRowHandle,
  patchRow: ((instId: number, newIndex: number, oldIndex: number) => void) | null,
  unmountRow: (instId: number, rootNodeId: number) => void,
): void {
  const r = __pui_getRegion(regionId);
  r.kind = "str";
  const parent = r.parentNode;
  const oldLen = r.count;
  const oldKeys = r.strKeys;
  const oldInsts = r.instIds;
  const oldNodes = r.rootNodes;

  if (checkDuplicateKeys && newLen > 1) {
    strKeyMap.clear();
    for (let i = 0; i < newLen; i++) {
      const k = newKeys[i]!;
      const prev = strKeyMap.get(k);
      if (prev !== undefined) {
        strKeyMap.clear();
        throw new Error(
          `Perceus-UI: duplicate string key "${k}" in <For> at indices ${prev} and ${i}`,
        );
      }
      strKeyMap.set(k, i);
    }
    strKeyMap.clear();
  }

  ensureScratch(Math.max(newLen, 4));
  if (r.instIds.length < newLen) {
    const grown = ensureRegionRowBuffers(r, newLen);
    grown.nextInsts.set(r.instIds.subarray(0, oldLen));
    grown.nextNodes.set(r.rootNodes.subarray(0, oldLen));
    r.instIds = grown.nextInsts;
    r.rootNodes = grown.nextNodes;
  }

  if (oldLen === 0 && newLen === 0) return;

  if (oldLen === 0) {
    r.strKeys.length = newLen;
    for (let i = 0; i < newLen; i++) {
      const m = mountRow(i, parent, r.endAnchor);
      r.strKeys[i] = newKeys[i]!;
      r.instIds[i] = m.instId;
      r.rootNodes[i] = m.rootNodeId;
    }
    r.count = newLen;
    r.dirtyCount = 0;
    r.dirtyOverflow = false;
    return;
  }

  if (newLen === 0) {
    for (let i = 0; i < oldLen; i++) {
      unmountRow(oldInsts[i]!, oldNodes[i]!);
    }
    r.strKeys.length = 0;
    r.count = 0;
    r.dirtyCount = 0;
    r.dirtyOverflow = false;
    return;
  }

  let start = 0;
  let oldEnd = oldLen - 1;
  let newEnd = newLen - 1;

  while (start <= oldEnd && start <= newEnd && oldKeys[start] === newKeys[start]) {
    scratchInsts[start] = oldInsts[start]!;
    scratchNodes[start] = oldNodes[start]!;
    patchRow?.(oldInsts[start]!, start, start);
    start += 1;
  }

  while (oldEnd >= start && newEnd >= start && oldKeys[oldEnd] === newKeys[newEnd]) {
    scratchInsts[newEnd] = oldInsts[oldEnd]!;
    scratchNodes[newEnd] = oldNodes[oldEnd]!;
    patchRow?.(oldInsts[oldEnd]!, newEnd, oldEnd);
    oldEnd -= 1;
    newEnd -= 1;
  }

  let cursorAnchor = newEnd + 1 < newLen ? scratchNodes[newEnd + 1]! : r.endAnchor;

  if (start > oldEnd && start <= newEnd) {
    for (let i = start; i <= newEnd; i++) {
      const m = mountRow(i, parent, cursorAnchor);
      scratchInsts[i] = m.instId;
      scratchNodes[i] = m.rootNodeId;
    }
  } else if (start > newEnd && start <= oldEnd) {
    for (let i = start; i <= oldEnd; i++) {
      unmountRow(oldInsts[i]!, oldNodes[i]!);
    }
  } else if (start <= oldEnd && start <= newEnd) {
    const span = newEnd - start + 1;
    strKeyMap.clear();
    for (let i = start; i <= newEnd; i++) {
      strKeyMap.set(newKeys[i]!, i);
    }

    ensureLisWorkspace(span);
    for (let i = 0; i < span; i++) {
      oldIdxForNew[i] = -1;
    }

    let moved = false;
    let maxNewSoFar = -1;

    for (let oldIdx = start; oldIdx <= oldEnd; oldIdx++) {
      const newIdx = strKeyMap.get(oldKeys[oldIdx]!);
      if (newIdx === undefined) {
        unmountRow(oldInsts[oldIdx]!, oldNodes[oldIdx]!);
      } else {
        oldIdxForNew[newIdx - start] = oldIdx;
        scratchInsts[newIdx] = oldInsts[oldIdx]!;
        scratchNodes[newIdx] = oldNodes[oldIdx]!;
        if (newIdx < maxNewSoFar) {
          moved = true;
        } else {
          maxNewSoFar = newIdx;
        }
      }
    }
    strKeyMap.clear();

    if (moved) {
      markLongestIncreasingSubsequence(span);
    }

    for (let rel = span - 1; rel >= 0; rel--) {
      const newIdx = start + rel;
      const oldIdx = oldIdxForNew[rel]!;
      if (oldIdx === -1) {
        const m = mountRow(newIdx, parent, cursorAnchor);
        scratchInsts[newIdx] = m.instId;
        scratchNodes[newIdx] = m.rootNodeId;
        cursorAnchor = m.rootNodeId;
      } else {
        const rowNode = scratchNodes[newIdx]!;
        if (moved && lisKeepStamp[rel] !== currentLisGen) {
          __pui_insert(parent, rowNode, cursorAnchor);
        }
        patchRow?.(scratchInsts[newIdx]!, newIdx, oldIdx);
        cursorAnchor = rowNode;
      }
    }
  }

  r.strKeys.length = newLen;
  for (let i = 0; i < newLen; i++) {
    r.strKeys[i] = newKeys[i]!;
    r.instIds[i] = scratchInsts[i]!;
    r.rootNodes[i] = scratchNodes[i]!;
  }
  r.count = newLen;
  r.dirtyCount = 0;
  r.dirtyOverflow = false;
}

/**
 * Positional `<Index>` reconciler matched strictly by position (zero key overhead,
 * ideal for fixed-length numeric workspaces such as spectrums or particles).
 */
export function __pui_indexSync(
  regionId: number,
  newLen: number,
  mountRow: (index: number, parentNode: number, anchorNode: number) => MountedRowHandle,
  patchRow: (instId: number, index: number) => void,
  unmountRow: (instId: number, rootNodeId: number) => void,
): void {
  const r = __pui_getRegion(regionId);
  r.kind = "index";
  const oldLen = r.count;

  if (r.instIds.length < newLen) {
    const grown = ensureRegionRowBuffers(r, newLen);
    grown.nextInsts.set(r.instIds.subarray(0, oldLen));
    grown.nextNodes.set(r.rootNodes.subarray(0, oldLen));
    r.instIds = grown.nextInsts;
    r.rootNodes = grown.nextNodes;
  }

  const common = Math.min(oldLen, newLen);
  for (let i = 0; i < common; i++) {
    patchRow(r.instIds[i]!, i);
  }

  if (newLen > oldLen) {
    for (let i = oldLen; i < newLen; i++) {
      const m = mountRow(i, r.parentNode, r.endAnchor);
      r.instIds[i] = m.instId;
      r.rootNodes[i] = m.rootNodeId;
    }
  } else if (newLen < oldLen) {
    for (let i = oldLen - 1; i >= newLen; i--) {
      unmountRow(r.instIds[i]!, r.rootNodes[i]!);
      r.instIds[i] = 0;
      r.rootNodes[i] = 0;
    }
  }

  r.count = newLen;
}

/**
 * Branch region reconciler for `<Switch>` (and `<Show>`, which is a 2-branch case: 1=then, 0=fallback).
 * Supports `keepAlive` (detaches hidden branch via `ui.removeChild` without destroying its instance or `local` slots!).
 */
export function __pui_switchUpdate(
  regionId: number,
  branchIndex: number,
  keepAlive: boolean,
  mountBranch: (branchIdx: number, parentNode: number, anchorNode: number) => MountedRowHandle,
  patchBranch: (branchIdx: number, instId: number) => void,
  unmountBranch: (branchIdx: number, instId: number, rootNodeId: number) => void,
): void {
  const r = __pui_getRegion(regionId);
  r.kind = "branch";
  const prev = r.activeBranch;

  if (prev === branchIndex) {
    if (branchIndex >= 0) {
      const inst = r.branchInsts[branchIndex] ?? 0;
      if (inst > 0) patchBranch(branchIndex, inst);
    }
    return;
  }

  // Hide or destroy previous branch
  if (prev >= 0) {
    const prevInst = r.branchInsts[prev] ?? 0;
    const prevNode = r.branchNodes[prev] ?? 0;
    if (prevNode > 0 || prevInst > 0) {
      if (keepAlive && prevNode > 0) {
        __pui_remove(r.parentNode, prevNode);
      } else {
        unmountBranch(prev, prevInst, prevNode);
        r.branchInsts[prev] = 0;
        r.branchNodes[prev] = 0;
      }
    }
  }

  r.activeBranch = branchIndex;

  // Mount or re-attach target branch
  if (branchIndex >= 0) {
    const existingInst = r.branchInsts[branchIndex] ?? 0;
    const existingNode = r.branchNodes[branchIndex] ?? 0;
    if (keepAlive && (existingInst > 0 || existingNode > 0)) {
      if (existingNode > 0) {
        __pui_insert(r.parentNode, existingNode, r.endAnchor);
      }
      patchBranch(branchIndex, existingInst);
    } else {
      const mounted = mountBranch(branchIndex, r.parentNode, r.endAnchor);
      r.branchInsts[branchIndex] = mounted.instId;
      r.branchNodes[branchIndex] = mounted.rootNodeId;
    }
  }
}

/**
 * `<Show>` region helper: `condition ? branch 1 : (hasFallback ? branch 0 : branch -1)`.
 */
export function __pui_showUpdate(
  regionId: number,
  condition: boolean,
  hasFallback: boolean,
  keepAlive: boolean,
  mountBranch: (isThen: boolean, parentNode: number, anchorNode: number) => MountedRowHandle,
  patchBranch: (isThen: boolean, instId: number) => void,
  unmountBranch: (isThen: boolean, instId: number, rootNodeId: number) => void,
): void {
  const branchIdx = condition ? 1 : hasFallback ? 0 : -1;
  __pui_switchUpdate(
    regionId,
    branchIdx,
    keepAlive,
    (idx, p, a) => mountBranch(idx === 1, p, a),
    (idx, inst) => patchBranch(idx === 1, inst),
    (idx, inst, node) => unmountBranch(idx === 1, inst, node),
  );
}

export function __pui_resetRegions(): void {
  regions.length = 1;
  regions[0] = null;
  freeRegionIds.length = 0;
  strKeyMap.clear();
}
