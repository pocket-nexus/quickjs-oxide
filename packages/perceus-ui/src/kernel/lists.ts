/**
 * Keyed list reconciler (`<For>`), positional list reconciler (`<Index>`),
 * branch regions (`<Show>`, `<Switch>`), and fixed-capacity dirty-row buffers
 * (docs/perceus-ui/implementation.md Sections 3.5 & 6.1).
 *
 * Numeric keys use a generation-stamped open-addressing hash table over typed arrays
 * (O(1) clear, zero heap allocations). Moves are minimized via O(k log k) Longest
 * Increasing Subsequence (LIS) over pre-allocated typed-array workspaces.
 */

import { __pui_bootHooks } from "./constants";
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
    const cur = numHashKeys[slot]!;
    if (cur === normKey || (normKey !== normKey && cur !== cur)) {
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
    const cur = numHashKeys[slot]!;
    if (cur === normKey || (normKey !== normKey && cur !== cur)) {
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
  origIndices: Int32Array;
  // Re-entrant zero-closure AOT staging & action plan buffers
  stagedCount: number;
  stagedNumKeys: Float64Array;
  stagedStrKeys: string[];
  stagedOrigIndices: Int32Array;
  planWords: Int32Array;
  planStepCount: number;
  cursorAnchor: number;
  pendingUnmountInst: number;
  pendingUnmountNode: number;
  pendingUnmountBranch: number;
  // Dirty-row fixed-capacity buffer (`implementation.md` Section 3.5)
  readonly dirtyRows: Int32Array;
  dirtyCount: number;
  dirtyOverflow: boolean;
  // Branch state (`Show` / `Switch`) & `<For fallback>`
  activeBranch: number;
  branchInsts: number[];
  branchNodes: number[];
  fallbackNode: number;
}

const DIRTY_ROW_CAPACITY = 256;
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
  const stagedOrig = new Int32Array(cap);
  for (let i = 0; i < cap; i++) stagedOrig[i] = i;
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
    origIndices: new Int32Array(cap),
    stagedCount: 0,
    stagedNumKeys: new Float64Array(cap),
    stagedStrKeys: [],
    stagedOrigIndices: stagedOrig,
    planWords: new Int32Array(cap * 4),
    planStepCount: 0,
    cursorAnchor: endAnchor,
    pendingUnmountInst: 0,
    pendingUnmountNode: 0,
    pendingUnmountBranch: -1,
    dirtyRows: new Int32Array(DIRTY_ROW_CAPACITY),
    dirtyCount: 0,
    dirtyOverflow: false,
    activeBranch: -1,
    branchInsts: [],
    branchNodes: [],
    fallbackNode: 0,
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
  if (!r || r.dirtyOverflow) return;
  if (rowIndex === -1) {
    r.dirtyOverflow = true;
    return;
  }
  if (rowIndex < 0) return;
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
    if (prevNode !== 0 || prevInst > 0) {
      if (keepAlive && prevNode !== 0) {
        removeHandle(r.parentNode, prevNode);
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
    const resolvedEnd = __pui_resolveAnchor(r.endAnchor);
    if (keepAlive && (existingInst > 0 || existingNode !== 0)) {
      if (existingNode !== 0) {
        moveHandleBefore(r.parentNode, existingNode, resolvedEnd);
      }
      patchBranch(branchIndex, existingInst);
    } else {
      const mounted = mountBranch(branchIndex, r.parentNode, resolvedEnd);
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

// ---------------------------------------------------------------------------
// Zero-Closure Re-Entrant AOT Region Plan Machine (`TreeBorrow`-Safe)
// ---------------------------------------------------------------------------

// Plan step opcodes (`4` Int32 words per step: `[op, a, b, c]`):
// 1 = UNMOUNT(a=instId, b=rootNodeId)
// 2 = MOUNT_ANCHOR(a=newPos, b=origIdx, c=anchorNode)
// 3 = MOUNT_CURSOR(a=newPos, b=origIdx) -> mount before `r.cursorAnchor`, update `r.cursorAnchor`
// 4 = MOVE_CURSOR(a=newPos, b=instId, c=origIdx) -> insert before `r.cursorAnchor`, update `r.cursorAnchor`, patch
// 5 = KEEP_CURSOR(a=newPos, b=instId, c=origIdx) -> update `r.cursorAnchor`, patch
// 6 = PATCH(a=newPos, b=instId, c=origIdx) -> patch in place

function growListI32(arr: Int32Array<ArrayBuffer>, c: number): Int32Array<ArrayBuffer> {
  const n = new Int32Array(c);
  n.set(arr);
  return n;
}

function growListF64(arr: Float64Array<ArrayBuffer>, c: number): Float64Array<ArrayBuffer> {
  const n = new Float64Array(c);
  n.set(arr);
  return n;
}

function ensureStagedCap(r: ListRegionState, needed: number): void {
  if (needed <= r.stagedNumKeys.length) return;
  const oldCap = r.stagedOrigIndices.length;
  let c = r.stagedNumKeys.length;
  while (c < needed) c *= 2;
  r.stagedNumKeys = growListF64(r.stagedNumKeys as Float64Array<ArrayBuffer>, c);
  const oi = growListI32(r.stagedOrigIndices as Int32Array<ArrayBuffer>, c);
  for (let i = oldCap; i < c; i++) oi[i] = i;
  r.stagedOrigIndices = oi;
}

function ensureRegionMountedCap(r: ListRegionState, needed: number): void {
  if (needed <= r.instIds.length) return;
  let c = r.instIds.length;
  while (c < needed) c *= 2;
  r.instIds = growListI32(r.instIds as Int32Array<ArrayBuffer>, c);
  r.rootNodes = growListI32(r.rootNodes as Int32Array<ArrayBuffer>, c);
  r.origIndices = growListI32(r.origIndices as Int32Array<ArrayBuffer>, c);
  r.numKeys = growListF64(r.numKeys as Float64Array<ArrayBuffer>, c);
}

function pushPlanStep(r: ListRegionState, op: number, a: number, b: number, c: number): void {
  const base = r.planStepCount * 4;
  if (base + 4 > r.planWords.length) {
    let cap = Math.max(16, r.planWords.length);
    while (cap < base + 4) cap *= 2;
    r.planWords = growListI32(r.planWords as Int32Array<ArrayBuffer>, cap);
  }
  r.planWords[base] = op;
  r.planWords[base + 1] = a;
  r.planWords[base + 2] = b;
  r.planWords[base + 3] = c;
  r.planStepCount += 1;
}

function firstMountedNodeOfHandle(handle: number): number {
  if (handle > 0) return handle;
  if (handle < 0) return firstMountedNodeOfRegion(-handle);
  return 0;
}

function firstMountedNodeOfRegion(regionId: number): number {
  const r = regions[regionId];
  if (!r) return 0;
  if (r.kind === "branch") {
    if (r.activeBranch >= 0) {
      return firstMountedNodeOfHandle(r.branchNodes[r.activeBranch] ?? 0);
    }
    return 0;
  }
  for (let i = 0; i < r.count; i++) {
    const n = firstMountedNodeOfHandle(r.rootNodes[i]!);
    if (n > 0) return n;
  }
  if (r.fallbackNode !== 0) {
    return firstMountedNodeOfHandle(r.fallbackNode);
  }
  return 0;
}

function moveHandleBefore(parentNode: number, handle: number, anchor: number): void {
  if (handle > 0) {
    __pui_insert(parentNode, handle, anchor);
    return;
  }
  if (handle < 0) {
    const r = regions[-handle];
    if (!r) return;
    if (r.kind === "branch") {
      if (r.activeBranch >= 0) {
        moveHandleBefore(parentNode, r.branchNodes[r.activeBranch] ?? 0, anchor);
      }
      return;
    }
    for (let i = 0; i < r.count; i++) {
      moveHandleBefore(parentNode, r.rootNodes[i]!, anchor);
    }
    if (r.count === 0 && r.fallbackNode !== 0) {
      moveHandleBefore(parentNode, r.fallbackNode, anchor);
    }
  }
}

function removeHandle(parentNode: number, handle: number): void {
  if (handle > 0) {
    __pui_remove(parentNode, handle);
    return;
  }
  if (handle < 0) {
    const r = regions[-handle];
    if (!r) return;
    if (r.kind === "branch") {
      if (r.activeBranch >= 0) {
        removeHandle(parentNode, r.branchNodes[r.activeBranch] ?? 0);
      }
      return;
    }
    for (let i = 0; i < r.count; i++) {
      removeHandle(parentNode, r.rootNodes[i]!);
    }
    if (r.count === 0 && r.fallbackNode !== 0) {
      removeHandle(parentNode, r.fallbackNode);
    }
  }
}

function resolveSliceAnchor(
  nodes: Int32Array,
  fromIdx: number,
  len: number,
  fallbackEndAnchor: number,
): number {
  for (let i = fromIdx; i < len; i++) {
    const n = firstMountedNodeOfHandle(nodes[i]!);
    if (n > 0) return n;
  }
  return __pui_resolveAnchor(fallbackEndAnchor);
}

/**
 * Resolve a concrete host anchor (`>= 0`) from a direct node ID (`> 0`), `0` (append),
 * or a negative sibling region chain (`-nextRegionId < 0`).
 */
const TAIL_ANCHOR_BIAS = 0x1000000;

export function __pui_resolveAnchor(anchor: number): number {
  let cur = anchor;
  let guard = 0;
  while (cur < 0 && guard++ < 1024) {
    if (cur <= -TAIL_ANCHOR_BIAS) {
      const regId = -cur - TAIL_ANCHOR_BIAS;
      const r = regions[regId];
      if (!r) return 0;
      cur = r.endAnchor;
    } else {
      const regId = -cur;
      const first = firstMountedNodeOfRegion(regId);
      if (first > 0) return first;
      const r = regions[regId];
      if (!r) return 0;
      cur = r.endAnchor;
    }
  }
  return cur > 0 ? cur : 0;
}

__pui_bootHooks.resolveAnchor = __pui_resolveAnchor;

export function __pui_setRegionAnchor(regionId: number, endAnchor: number): void {
  const r = __pui_getRegion(regionId);
  r.endAnchor = endAnchor;
  r.cursorAnchor = endAnchor;
}

export function __pui_regionSetFallbackNode(regionId: number, nodeId: number): void {
  __pui_getRegion(regionId).fallbackNode = nodeId;
}

export function __pui_regionParent(regionId: number): number {
  return __pui_getRegion(regionId).parentNode;
}

export function __pui_regionAnchor(regionId: number): number {
  return -(regionId + TAIL_ANCHOR_BIAS);
}

export function __pui_regionCount(regionId: number): number {
  return __pui_getRegion(regionId).count;
}

export function __pui_regionInst(regionId: number, idx: number): number {
  return __pui_getRegion(regionId).instIds[idx]!;
}

export function __pui_regionNode(regionId: number, idx: number): number {
  return __pui_getRegion(regionId).rootNodes[idx]!;
}

export function __pui_regionSetCount(regionId: number, len: number): void {
  const r = __pui_getRegion(regionId);
  ensureRegionMountedCap(r, len);
  r.count = len;
}

function syncRowRegionAnchor(rowNode: number, nextAnchor: number): void {
  if (rowNode < 0 && rowNode > -TAIL_ANCHOR_BIAS) {
    const rr = regions[-rowNode];
    if (rr) {
      rr.endAnchor = nextAnchor;
      rr.cursorAnchor = nextAnchor;
    }
  }
}

function syncAllRowRegionAnchors(r: ListRegionState): void {
  const tail = -(r.id + TAIL_ANCHOR_BIAS);
  for (let i = r.count - 1; i >= 0; i--) {
    const h = r.rootNodes[i]!;
    if (h < 0 && h > -TAIL_ANCHOR_BIAS) {
      const next = i + 1 < r.count ? r.rootNodes[i + 1]! : tail;
      syncRowRegionAnchor(h, next !== 0 ? next : tail);
    }
  }
}

export function __pui_regionSetSlot(
  regionId: number,
  idx: number,
  instId: number,
  rootNodeId: number,
): void {
  const r = __pui_getRegion(regionId);
  ensureRegionMountedCap(r, idx + 1);
  r.instIds[idx] = instId;
  r.rootNodes[idx] = rootNodeId;
  r.origIndices[idx] = idx;
  if (instId > 0 && r.kind !== "branch") {
    const tail = -(regionId + TAIL_ANCHOR_BIAS);
    const next = idx + 1 < r.count ? r.rootNodes[idx + 1]! : tail;
    syncRowRegionAnchor(rootNodeId, next !== 0 ? next : tail);
    if (idx > 0 && rootNodeId !== 0) {
      syncRowRegionAnchor(r.rootNodes[idx - 1]!, rootNodeId);
    }
  }
}

export function __pui_forStageReset(regionId: number): void {
  const r = __pui_getRegion(regionId);
  r.stagedCount = 0;
  r.stagedStrKeys.length = 0;
  r.planStepCount = 0;
}

export let __pui_STG_NUM: Float64Array = new Float64Array(64);
export let __pui_STG_STR: string[] = [];
export let __pui_STG_ORIG: Int32Array = new Int32Array(64);
export let __pui_PLAN_WORDS: Int32Array = new Int32Array(64);
export let __pui_REG_INSTS: Int32Array = new Int32Array(64);
export let __pui_REG_NODES: Int32Array = new Int32Array(64);
export let __pui_REG_PARENT = 0;

function publishRegionFastViews(r: ListRegionState): number {
  __pui_PLAN_WORDS = r.planWords;
  __pui_REG_INSTS = r.instIds;
  __pui_REG_NODES = r.rootNodes;
  __pui_REG_PARENT = r.parentNode;
  return r.planStepCount;
}

export function __pui_forStageBegin(regionId: number, maxLen: number): void {
  const r = __pui_getRegion(regionId);
  if (maxLen > 0) {
    ensureStagedCap(r, maxLen);
  }
  r.stagedCount = 0;
  r.stagedStrKeys.length = 0;
  r.planStepCount = 0;
  __pui_STG_NUM = r.stagedNumKeys;
  __pui_STG_STR = r.stagedStrKeys;
  __pui_STG_ORIG = r.stagedOrigIndices;
}

export function __pui_forStageEnd(regionId: number, count: number): void {
  __pui_getRegion(regionId).stagedCount = count;
}

export function __pui_forStageNum(regionId: number, key: number, origIdx: number): void {
  const r = __pui_getRegion(regionId);
  const pos = r.stagedCount;
  ensureStagedCap(r, pos + 1);
  r.stagedNumKeys[pos] = key;
  r.stagedOrigIndices[pos] = origIdx;
  r.stagedCount = pos + 1;
}

export function __pui_forStageStr(regionId: number, key: string, origIdx: number): void {
  const r = __pui_getRegion(regionId);
  const pos = r.stagedCount;
  ensureStagedCap(r, pos + 1);
  r.stagedStrKeys[pos] = key;
  r.stagedOrigIndices[pos] = origIdx;
  r.stagedCount = pos + 1;
}

export function __pui_forBuildPlanNum(regionId: number, patchSurviving = true): number {
  const r = __pui_getRegion(regionId);
  r.kind = "num";
  r.planStepCount = 0;
  const newLen = r.stagedCount;
  const newKeys = r.stagedNumKeys;
  const newOrig = r.stagedOrigIndices;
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
  ensureRegionMountedCap(r, newLen);

  if (oldLen === 0 && newLen === 0) {
    r.dirtyCount = 0;
    r.dirtyOverflow = false;
    return publishRegionFastViews(r);
  }

  if (oldLen === 0) {
    const resolvedEnd = __pui_resolveAnchor(r.endAnchor);
    for (let i = 0; i < newLen; i++) {
      r.numKeys[i] = newKeys[i]!;
      r.origIndices[i] = newOrig[i]!;
      pushPlanStep(r, 2, i, newOrig[i]!, resolvedEnd);
    }
    r.count = newLen;
    r.dirtyCount = 0;
    r.dirtyOverflow = false;
    return publishRegionFastViews(r);
  }

  if (newLen === 0) {
    for (let i = 0; i < oldLen; i++) {
      pushPlanStep(r, 1, oldInsts[i]!, oldNodes[i]!, 0);
    }
    r.count = 0;
    r.dirtyCount = 0;
    r.dirtyOverflow = false;
    return publishRegionFastViews(r);
  }

  let start = 0;
  let oldEnd = oldLen - 1;
  let newEnd = newLen - 1;

  while (start <= oldEnd && start <= newEnd && oldKeys[start]! === newKeys[start]!) {
    const orig = newOrig[start]!;
    r.origIndices[start] = orig;
    if (patchSurviving) {
      pushPlanStep(r, 6, start, oldInsts[start]!, orig);
    }
    start += 1;
  }

  while (oldEnd >= start && newEnd >= start && oldKeys[oldEnd]! === newKeys[newEnd]!) {
    scratchInsts[newEnd] = oldInsts[oldEnd]!;
    scratchNodes[newEnd] = oldNodes[oldEnd]!;
    scratchNumKeys[newEnd] = newKeys[newEnd]!;
    if (patchSurviving) {
      pushPlanStep(r, 6, newEnd, oldInsts[oldEnd]!, newOrig[newEnd]!);
    }
    oldEnd -= 1;
    newEnd -= 1;
  }

  const initialAnchor =
    newEnd + 1 < newLen
      ? resolveSliceAnchor(scratchNodes, newEnd + 1, newLen, r.endAnchor)
      : __pui_resolveAnchor(r.endAnchor);
  r.cursorAnchor = initialAnchor;

  let handledSwap = false;
  if (
    start < oldEnd &&
    oldEnd - start === newEnd - start &&
    oldKeys[start]! === newKeys[newEnd]! &&
    oldKeys[oldEnd]! === newKeys[start]!
  ) {
    let pureSwap = true;
    for (let k = start + 1; k < oldEnd; k++) {
      if (oldKeys[k]! !== newKeys[k]!) {
        pureSwap = false;
        break;
      }
    }
    if (pureSwap) {
      handledSwap = true;
      scratchInsts[start] = oldInsts[oldEnd]!;
      scratchNodes[start] = oldNodes[oldEnd]!;
      scratchNumKeys[start] = newKeys[start]!;
      scratchInsts[newEnd] = oldInsts[start]!;
      scratchNodes[newEnd] = oldNodes[start]!;
      scratchNumKeys[newEnd] = newKeys[newEnd]!;
      for (let k = start + 1; k < oldEnd; k++) {
        scratchInsts[k] = oldInsts[k]!;
        scratchNodes[k] = oldNodes[k]!;
        scratchNumKeys[k] = newKeys[k]!;
      }
      moveHandleBefore(r.parentNode, scratchNodes[newEnd]!, initialAnchor);
      if (newEnd > start + 1) {
        const afterStart = resolveSliceAnchor(scratchNodes, start + 1, newLen, r.endAnchor);
        moveHandleBefore(r.parentNode, scratchNodes[start]!, afterStart);
      }
      if (patchSurviving) {
        for (let k = start; k <= newEnd; k++) {
          pushPlanStep(r, 6, k, scratchInsts[k]!, newOrig[k]!);
        }
      }
    }
  }

  if (handledSwap) {
    // 2-element swap completed in O(N) without hash table or LIS
  } else if (start > oldEnd && start <= newEnd) {
    for (let i = start; i <= newEnd; i++) {
      scratchInsts[i] = 0;
      scratchNodes[i] = 0;
      scratchNumKeys[i] = newKeys[i]!;
      pushPlanStep(r, 2, i, newOrig[i]!, initialAnchor);
    }
  } else if (start > newEnd && start <= oldEnd) {
    for (let i = start; i <= oldEnd; i++) {
      pushPlanStep(r, 1, oldInsts[i]!, oldNodes[i]!, 0);
    }
  } else if (start <= oldEnd && start <= newEnd) {
    const span = newEnd - start + 1;
    ensureNumHashCap(span);
    for (let i = start; i <= newEnd; i++) {
      numHashPut(newKeys[i]!, i);
      scratchNumKeys[i] = newKeys[i]!;
    }
    ensureLisWorkspace(span);
    let hasInsert = false;
    for (let i = 0; i < span; i++) {
      oldIdxForNew[i] = -1;
    }
    let moved = false;
    let maxNewSoFar = -1;
    for (let oldIdx = start; oldIdx <= oldEnd; oldIdx++) {
      const newIdx = numHashGet(oldKeys[oldIdx]!);
      if (newIdx === -1) {
        pushPlanStep(r, 1, oldInsts[oldIdx]!, oldNodes[oldIdx]!, 0);
      } else {
        oldIdxForNew[newIdx - start] = oldIdx;
        scratchInsts[newIdx] = oldInsts[oldIdx]!;
        scratchNodes[newIdx] = oldNodes[oldIdx]!;
        if (newIdx < maxNewSoFar) moved = true;
        else maxNewSoFar = newIdx;
      }
    }
    for (let i = 0; i < span; i++) {
      if (oldIdxForNew[i]! === -1) {
        hasInsert = true;
        break;
      }
    }
    if (moved) {
      markLongestIncreasingSubsequence(span);
    }
    if (!patchSurviving && !hasInsert) {
      // Zero new mounts & zero row patches needed: execute minimal LIS moves in place right now!
      if (moved) {
        for (let rel = span - 1; rel >= 0; rel--) {
          const newIdx = start + rel;
          const rowNode = scratchNodes[newIdx]!;
          if (lisKeepStamp[rel] !== currentLisGen) {
            moveHandleBefore(r.parentNode, rowNode, __pui_resolveAnchor(r.cursorAnchor));
          }
          const n = firstMountedNodeOfHandle(rowNode);
          if (n > 0) r.cursorAnchor = n;
        }
      }
    } else {
      for (let rel = span - 1; rel >= 0; rel--) {
        const newIdx = start + rel;
        const oldIdx = oldIdxForNew[rel]!;
        if (oldIdx === -1) {
          scratchInsts[newIdx] = 0;
          scratchNodes[newIdx] = 0;
          pushPlanStep(r, 3, newIdx, newOrig[newIdx]!, 0);
        } else if (moved && lisKeepStamp[rel] !== currentLisGen) {
          pushPlanStep(r, 4, newIdx, scratchInsts[newIdx]!, newOrig[newIdx]!);
        } else {
          pushPlanStep(r, 5, newIdx, scratchInsts[newIdx]!, newOrig[newIdx]!);
        }
      }
    }
  }

  for (let i = start; i < newLen; i++) {
    r.numKeys[i] = scratchNumKeys[i]!;
    r.instIds[i] = scratchInsts[i]!;
    r.rootNodes[i] = scratchNodes[i]!;
    r.origIndices[i] = newOrig[i]!;
  }
  r.count = newLen;
  syncAllRowRegionAnchors(r);
  r.dirtyCount = 0;
  r.dirtyOverflow = false;
  return publishRegionFastViews(r);
}

export function __pui_forBuildPlanStr(regionId: number, patchSurviving = true): number {
  const r = __pui_getRegion(regionId);
  r.kind = "str";
  r.planStepCount = 0;
  const newLen = r.stagedCount;
  const newKeys = r.stagedStrKeys;
  const newOrig = r.stagedOrigIndices;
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
  ensureRegionMountedCap(r, newLen);

  if (oldLen === 0 && newLen === 0) {
    r.dirtyCount = 0;
    r.dirtyOverflow = false;
    return publishRegionFastViews(r);
  }

  if (oldLen === 0) {
    const resolvedEnd = __pui_resolveAnchor(r.endAnchor);
    r.strKeys.length = newLen;
    for (let i = 0; i < newLen; i++) {
      r.strKeys[i] = newKeys[i]!;
      r.origIndices[i] = newOrig[i]!;
      pushPlanStep(r, 2, i, newOrig[i]!, resolvedEnd);
    }
    r.count = newLen;
    r.dirtyCount = 0;
    r.dirtyOverflow = false;
    return publishRegionFastViews(r);
  }

  if (newLen === 0) {
    for (let i = 0; i < oldLen; i++) {
      pushPlanStep(r, 1, oldInsts[i]!, oldNodes[i]!, 0);
    }
    r.strKeys.length = 0;
    r.count = 0;
    r.dirtyCount = 0;
    r.dirtyOverflow = false;
    return publishRegionFastViews(r);
  }

  let start = 0;
  let oldEnd = oldLen - 1;
  let newEnd = newLen - 1;

  while (start <= oldEnd && start <= newEnd && oldKeys[start] === newKeys[start]) {
    const orig = newOrig[start]!;
    r.origIndices[start] = orig;
    if (patchSurviving) {
      pushPlanStep(r, 6, start, oldInsts[start]!, orig);
    }
    start += 1;
  }

  while (oldEnd >= start && newEnd >= start && oldKeys[oldEnd] === newKeys[newEnd]) {
    scratchInsts[newEnd] = oldInsts[oldEnd]!;
    scratchNodes[newEnd] = oldNodes[oldEnd]!;
    if (patchSurviving) {
      pushPlanStep(r, 6, newEnd, oldInsts[oldEnd]!, newOrig[newEnd]!);
    }
    oldEnd -= 1;
    newEnd -= 1;
  }

  const initialAnchor =
    newEnd + 1 < newLen
      ? resolveSliceAnchor(scratchNodes, newEnd + 1, newLen, r.endAnchor)
      : __pui_resolveAnchor(r.endAnchor);
  r.cursorAnchor = initialAnchor;

  let handledStrSwap = false;
  if (
    start < oldEnd &&
    oldEnd - start === newEnd - start &&
    oldKeys[start] === newKeys[newEnd] &&
    oldKeys[oldEnd] === newKeys[start]
  ) {
    let pureSwap = true;
    for (let k = start + 1; k < oldEnd; k++) {
      if (oldKeys[k] !== newKeys[k]) {
        pureSwap = false;
        break;
      }
    }
    if (pureSwap) {
      handledStrSwap = true;
      scratchInsts[start] = oldInsts[oldEnd]!;
      scratchNodes[start] = oldNodes[oldEnd]!;
      scratchInsts[newEnd] = oldInsts[start]!;
      scratchNodes[newEnd] = oldNodes[start]!;
      for (let k = start + 1; k < oldEnd; k++) {
        scratchInsts[k] = oldInsts[k]!;
        scratchNodes[k] = oldNodes[k]!;
      }
      moveHandleBefore(r.parentNode, scratchNodes[newEnd]!, initialAnchor);
      if (newEnd > start + 1) {
        const afterStart = resolveSliceAnchor(scratchNodes, start + 1, newLen, r.endAnchor);
        moveHandleBefore(r.parentNode, scratchNodes[start]!, afterStart);
      }
      if (patchSurviving) {
        for (let k = start; k <= newEnd; k++) {
          pushPlanStep(r, 6, k, scratchInsts[k]!, newOrig[k]!);
        }
      }
    }
  }

  if (handledStrSwap) {
    // 2-element swap completed in O(N) without Map or LIS
  } else if (start > oldEnd && start <= newEnd) {
    for (let i = start; i <= newEnd; i++) {
      scratchInsts[i] = 0;
      scratchNodes[i] = 0;
      pushPlanStep(r, 2, i, newOrig[i]!, initialAnchor);
    }
  } else if (start > newEnd && start <= oldEnd) {
    for (let i = start; i <= oldEnd; i++) {
      pushPlanStep(r, 1, oldInsts[i]!, oldNodes[i]!, 0);
    }
  } else if (start <= oldEnd && start <= newEnd) {
    const span = newEnd - start + 1;
    strKeyMap.clear();
    for (let i = start; i <= newEnd; i++) {
      strKeyMap.set(newKeys[i]!, i);
    }
    ensureLisWorkspace(span);
    let hasInsert = false;
    for (let i = 0; i < span; i++) {
      oldIdxForNew[i] = -1;
    }
    let moved = false;
    let maxNewSoFar = -1;
    for (let oldIdx = start; oldIdx <= oldEnd; oldIdx++) {
      const newIdx = strKeyMap.get(oldKeys[oldIdx]!);
      if (newIdx === undefined) {
        pushPlanStep(r, 1, oldInsts[oldIdx]!, oldNodes[oldIdx]!, 0);
      } else {
        oldIdxForNew[newIdx - start] = oldIdx;
        scratchInsts[newIdx] = oldInsts[oldIdx]!;
        scratchNodes[newIdx] = oldNodes[oldIdx]!;
        if (newIdx < maxNewSoFar) moved = true;
        else maxNewSoFar = newIdx;
      }
    }
    strKeyMap.clear();
    for (let i = 0; i < span; i++) {
      if (oldIdxForNew[i]! === -1) {
        hasInsert = true;
        break;
      }
    }
    if (moved) {
      markLongestIncreasingSubsequence(span);
    }
    if (!patchSurviving && !hasInsert) {
      if (moved) {
        for (let rel = span - 1; rel >= 0; rel--) {
          const newIdx = start + rel;
          const rowNode = scratchNodes[newIdx]!;
          if (lisKeepStamp[rel] !== currentLisGen) {
            moveHandleBefore(r.parentNode, rowNode, __pui_resolveAnchor(r.cursorAnchor));
          }
          const n = firstMountedNodeOfHandle(rowNode);
          if (n > 0) r.cursorAnchor = n;
        }
      }
    } else {
      for (let rel = span - 1; rel >= 0; rel--) {
        const newIdx = start + rel;
        const oldIdx = oldIdxForNew[rel]!;
        if (oldIdx === -1) {
          scratchInsts[newIdx] = 0;
          scratchNodes[newIdx] = 0;
          pushPlanStep(r, 3, newIdx, newOrig[newIdx]!, 0);
        } else if (moved && lisKeepStamp[rel] !== currentLisGen) {
          pushPlanStep(r, 4, newIdx, scratchInsts[newIdx]!, newOrig[newIdx]!);
        } else {
          pushPlanStep(r, 5, newIdx, scratchInsts[newIdx]!, newOrig[newIdx]!);
        }
      }
    }
  }

  r.strKeys.length = newLen;
  for (let i = start; i < newLen; i++) {
    r.strKeys[i] = newKeys[i]!;
    r.instIds[i] = scratchInsts[i]!;
    r.rootNodes[i] = scratchNodes[i]!;
    r.origIndices[i] = newOrig[i]!;
  }
  r.count = newLen;
  syncAllRowRegionAnchors(r);
  r.dirtyCount = 0;
  r.dirtyOverflow = false;
  return publishRegionFastViews(r);
}

/**
 * Build an O(1) dirty-row patch plan (`FOR_OP_PATCH = 6`) for element-only updates (`ArrayStructure` clear)!
 * If `r.dirtyCount === 0 && !r.dirtyOverflow` (e.g. when dirty rows were not individually indexed or a derived
 * closure captured another dirty field), `patchAllIfEmpty` patches all `r.count` rows.
 */
export function __pui_forBuildDirtyPlan(
  regionId: number,
  patchAllIfEmpty: boolean,
  forceAll = false,
): number {
  const r = __pui_getRegion(regionId);
  r.planStepCount = 0;
  if (forceAll || r.dirtyOverflow || (r.dirtyCount === 0 && patchAllIfEmpty)) {
    for (let pos = 0; pos < r.count; pos++) {
      pushPlanStep(r, 6, pos, r.instIds[pos]!, r.origIndices[pos]!);
    }
  } else {
    for (let k = 0; k < r.dirtyCount; k++) {
      const origIdx = r.dirtyRows[k]!;
      // Fast O(1) direct check at `pos = origIdx` when unfiltered, falling back to scan when filtered
      if (origIdx >= 0 && origIdx < r.count && r.origIndices[origIdx] === origIdx) {
        pushPlanStep(r, 6, origIdx, r.instIds[origIdx]!, origIdx);
      } else {
        for (let pos = 0; pos < r.count; pos++) {
          if (r.origIndices[pos] === origIdx) {
            pushPlanStep(r, 6, pos, r.instIds[pos]!, origIdx);
            break;
          }
        }
      }
    }
  }
  r.dirtyCount = 0;
  r.dirtyOverflow = false;
  return publishRegionFastViews(r);
}

export function __pui_forPlanOp(regionId: number, step: number): number {
  return __pui_getRegion(regionId).planWords[step * 4]!;
}

export function __pui_forPlanA(regionId: number, step: number): number {
  return __pui_getRegion(regionId).planWords[step * 4 + 1]!;
}

export function __pui_forPlanB(regionId: number, step: number): number {
  return __pui_getRegion(regionId).planWords[step * 4 + 2]!;
}

export function __pui_forPlanC(regionId: number, step: number): number {
  return __pui_getRegion(regionId).planWords[step * 4 + 3]!;
}

export function __pui_forCursorAnchor(regionId: number): number {
  const r = __pui_getRegion(regionId);
  if (r.cursorAnchor === r.endAnchor) {
    return -(regionId + TAIL_ANCHOR_BIAS);
  }
  return r.cursorAnchor;
}

export function __pui_forRecordMount(
  regionId: number,
  newPos: number,
  instId: number,
  rootNodeId: number,
): void {
  const r = __pui_getRegion(regionId);
  r.instIds[newPos] = instId;
  r.rootNodes[newPos] = rootNodeId;
  const tail = -(regionId + TAIL_ANCHOR_BIAS);
  const next = newPos + 1 < r.count ? r.rootNodes[newPos + 1]! : tail;
  syncRowRegionAnchor(rootNodeId, next !== 0 ? next : tail);
  if (newPos > 0 && rootNodeId !== 0) {
    syncRowRegionAnchor(r.rootNodes[newPos - 1]!, rootNodeId);
  }
}

export function __pui_forRecordMountCursor(
  regionId: number,
  newPos: number,
  instId: number,
  rootNodeId: number,
): void {
  const r = __pui_getRegion(regionId);
  r.instIds[newPos] = instId;
  r.rootNodes[newPos] = rootNodeId;
  const tail = -(regionId + TAIL_ANCHOR_BIAS);
  const next = newPos + 1 < r.count ? r.rootNodes[newPos + 1]! : tail;
  syncRowRegionAnchor(rootNodeId, next !== 0 ? next : tail);
  if (newPos > 0 && rootNodeId !== 0) {
    syncRowRegionAnchor(r.rootNodes[newPos - 1]!, rootNodeId);
  }
  const n = firstMountedNodeOfHandle(rootNodeId);
  if (n > 0) r.cursorAnchor = n;
}

export function __pui_forApplyMoveCursor(regionId: number, newPos: number): void {
  const r = __pui_getRegion(regionId);
  const rowNode = r.rootNodes[newPos]!;
  moveHandleBefore(r.parentNode, rowNode, __pui_resolveAnchor(r.cursorAnchor));
  const tail = -(regionId + TAIL_ANCHOR_BIAS);
  const next = newPos + 1 < r.count ? r.rootNodes[newPos + 1]! : tail;
  syncRowRegionAnchor(rowNode, next !== 0 ? next : tail);
  const n = firstMountedNodeOfHandle(rowNode);
  if (n > 0) r.cursorAnchor = n;
}

export function __pui_forApplyKeepCursor(regionId: number, newPos: number): void {
  const r = __pui_getRegion(regionId);
  const rowNode = r.rootNodes[newPos]!;
  const tail = -(regionId + TAIL_ANCHOR_BIAS);
  const next = newPos + 1 < r.count ? r.rootNodes[newPos + 1]! : tail;
  syncRowRegionAnchor(rowNode, next !== 0 ? next : tail);
  const n = firstMountedNodeOfHandle(rowNode);
  if (n > 0) r.cursorAnchor = n;
}

/**
 * Zero-closure `<Show>` / `<Switch>` transition state machine:
 * Returns:
 * - `0`: nothing to mount or patch (`nextBranch < 0` and any previous branch already detached/cleared)
 * - `1`: patch active `nextBranch` in place (`__pui_branchInst(regionId, nextBranch)`)
 * - `2`: mount `nextBranch` fresh into `(__pui_regionParent, __pui_regionAnchor)` and call `__pui_branchRecordMount`
 * - `3`: first unmount `(__pui_branchPendingUnmountBranch, __pui_branchPendingUnmountInst, __pui_branchPendingUnmountNode)`,
 *        then if `nextBranch >= 0` mount `nextBranch` (or if `nextBranch < 0`, done!)
 * - `4`: first unmount previous branch, then re-attach & patch kept-alive `nextBranch` (`__pui_branchInst`)
 */
export function __pui_branchBegin(
  regionId: number,
  nextBranch: number,
  keepAlive: boolean,
): number {
  const r = __pui_getRegion(regionId);
  r.kind = "branch";
  r.pendingUnmountBranch = -1;
  r.pendingUnmountInst = 0;
  r.pendingUnmountNode = 0;

  const prev = r.activeBranch;
  if (prev === nextBranch) {
    if (nextBranch >= 0 && (r.branchInsts[nextBranch] ?? 0) > 0) {
      return 1;
    }
    return 0;
  }

  let needCallerUnmount = false;
  if (prev >= 0) {
    const prevInst = r.branchInsts[prev] ?? 0;
    const prevNode = r.branchNodes[prev] ?? 0;
    if (prevInst > 0 || prevNode !== 0) {
      if (keepAlive) {
        if (prevNode !== 0) {
          removeHandle(r.parentNode, prevNode);
        }
      } else {
        r.pendingUnmountBranch = prev;
        r.pendingUnmountInst = prevInst;
        r.pendingUnmountNode = prevNode;
        r.branchInsts[prev] = 0;
        r.branchNodes[prev] = 0;
        needCallerUnmount = true;
      }
    }
  }

  r.activeBranch = nextBranch;

  if (nextBranch < 0) {
    return needCallerUnmount ? 3 : 0;
  }

  const existingInst = r.branchInsts[nextBranch] ?? 0;
  const existingNode = r.branchNodes[nextBranch] ?? 0;
  if (keepAlive && (existingInst > 0 || existingNode !== 0)) {
    if (existingNode !== 0) {
      moveHandleBefore(r.parentNode, existingNode, __pui_resolveAnchor(r.endAnchor));
    }
    // `5` signals a re-attached `keepAlive` branch so AOT `patch` force-syncs any
    // model mutations that occurred while this branch was detached.
    return needCallerUnmount ? 4 : 5;
  }

  return needCallerUnmount ? 3 : 2;
}

export function __pui_branchRecordMount(
  regionId: number,
  branchIdx: number,
  instId: number,
  rootNodeId: number,
): void {
  const r = __pui_getRegion(regionId);
  r.branchInsts[branchIdx] = instId;
  r.branchNodes[branchIdx] = rootNodeId;
}

export function __pui_branchInst(regionId: number, branchIdx: number): number {
  return __pui_getRegion(regionId).branchInsts[branchIdx] ?? 0;
}

export function __pui_branchNode(regionId: number, branchIdx: number): number {
  return __pui_getRegion(regionId).branchNodes[branchIdx] ?? 0;
}

export function __pui_branchMaxCount(regionId: number): number {
  return __pui_getRegion(regionId).branchInsts.length;
}

export function __pui_branchPendingUnmountBranch(regionId: number): number {
  return __pui_getRegion(regionId).pendingUnmountBranch;
}

export function __pui_branchPendingUnmountInst(regionId: number): number {
  return __pui_getRegion(regionId).pendingUnmountInst;
}

export function __pui_branchPendingUnmountNode(regionId: number): number {
  return __pui_getRegion(regionId).pendingUnmountNode;
}
