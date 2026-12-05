// Borrowed View Engine for perceus-ui:
// - Primitive session handles (`ctx: number`) allow multi-parameter view functions
//   `(state: S, ctx: number) => void` to be proven `TREE_BORROW` by quickjs-oxide
//   with zero RC saturation and zero global implicit render state.
// - Preallocated typed-array `SlotBank` elides redundant host writes with zero allocations.
// - `Show` conditional regions and `For` LIS keyed list reconciliation run entirely on
//   flat typed arrays without per-frame closures or VNode trees.

import {
  ActionToken,
  decodeActionA,
  decodeActionB,
  decodeActionC,
  decodeActionData,
  decodeActionId,
  decodeActionText,
  dispatchAction,
} from "./action";
import { NODE_ANCHOR, ROOT_NODE_ID, RenderHost } from "./host";

export interface ShowRegion {
  parentId: number;
  anchorId: number;
  keepAlive: boolean;
  mounted: boolean;
  hasCachedRoot: boolean;
  rootNodeId: number;
  nodeBase: number;
  nodeCount: number;
  numBase: number;
  numCount: number;
  strBase: number;
  strCount: number;
}

export interface KeyedListRegion {
  parentId: number;
  anchorId: number;
  poolNodes: boolean;
  lastVersion: number;
  nodesPerRow: number;
  numsPerRow: number;
  strsPerRow: number;
  capacity: number;
  curLen: number;
  curKeys: Int32Array;
  curRows: Int32Array;
  nextKeys: Int32Array;
  nextRows: Int32Array;
  matchedOldPos: Int32Array;
  oldConsumed: Uint8Array;
  lisTails: Int32Array;
  lisPred: Int32Array;
  lisKeep: Uint8Array;
  rowRootNode: Int32Array;
  rowNodeBase: Int32Array;
  rowNumBase: Int32Array;
  rowStrBase: Int32Array;
  freeRows: Int32Array;
  freeTop: number;
  rowHighWater: number;
}

export interface UiSession {
  host: RenderHost;
  nodeSlots: Int32Array;
  nodeTop: number;
  numCache: Float64Array;
  numTop: number;
  strCache: (string | undefined)[];
  strTop: number;
  shows: ShowRegion[];
  lists: KeyedListRegion[];
  compNb: Int32Array;
  compQb: Int32Array;
  compSb: Int32Array;
  compShBase: Int32Array;
  compLsBase: Int32Array;
  pressAct: Int32Array;
  pressA: Float64Array;
  pressB: Float64Array;
  pressC: Float64Array;
  pressText: string[];
  pressData: unknown[];
}

export type ViewMounter = (ctx: number, parentId?: number, anchorId?: number) => number;

const SESSIONS: UiSession[] = [];
const VIEW_MOUNTERS = new Map<unknown, ViewMounter>();
let ACTIVE_CTX: number = 0;
let NEXT_COMP_ID: number = 0;

export function registerCompiledComponent(): number {
  const id = NEXT_COMP_ID;
  NEXT_COMP_ID = id + 1;
  return id;
}

export function registerViewMounter(viewFn: unknown, mountFn: ViewMounter): void {
  VIEW_MOUNTERS.set(viewFn, mountFn);
}

export function mountView(
  viewFn: unknown,
  ctx: number,
  parentId: number = ROOT_NODE_ID,
  anchorId: number = 0
): number {
  const mounter = VIEW_MOUNTERS.get(viewFn);
  if (!mounter) {
    throw new Error("perceus-ui: view function has no registered mounter (did you compile it with compile.mjs?)");
  }
  return mounter(ctx, parentId, anchorId);
}

export function resetSessions(): void {
  SESSIONS.length = 0;
  ACTIVE_CTX = 0;
}

export function beginRender(ctx: number): void {
  ACTIVE_CTX = ctx;
}

export function activeSession(): number {
  return ACTIVE_CTX;
}

export function createUiSession(
  host: RenderHost,
  maxNodeSlots: number = 256,
  maxNumSlots: number = 512,
  maxStrSlots: number = 128
): number {
  const numCache = new Float64Array(maxNumSlots);
  numCache.fill(NaN);
  const strCache: (string | undefined)[] = new Array(maxStrSlots);
  for (let i = 0; i < maxStrSlots; i = i + 1) {
    strCache[i] = undefined;
  }
  const compCap = NEXT_COMP_ID;
  const session: UiSession = {
    host: host,
    nodeSlots: new Int32Array(maxNodeSlots),
    nodeTop: 0,
    numCache: numCache,
    numTop: 0,
    strCache: strCache,
    strTop: 0,
    shows: [],
    lists: [],
    compNb: new Int32Array(compCap),
    compQb: new Int32Array(compCap),
    compSb: new Int32Array(compCap),
    compShBase: new Int32Array(compCap),
    compLsBase: new Int32Array(compCap),
    pressAct: new Int32Array(0),
    pressA: new Float64Array(0),
    pressB: new Float64Array(0),
    pressC: new Float64Array(0),
    pressText: [],
    pressData: [],
  };
  const id = SESSIONS.length;
  SESSIONS.push(session);
  return id;
}

export function getSessionHost(ctx: number): RenderHost {
  return SESSIONS[ctx].host;
}

export function commitUiSession(ctx: number): void {
  SESSIONS[ctx].host.commit();
}

function ensureCompCap(s: UiSession, compId: number): void {
  if (compId < s.compNb.length) {
    return;
  }
  const nextCap = Math.max(compId + 16, s.compNb.length * 2);
  const grow = (src: Int32Array): Int32Array => {
    const dst = new Int32Array(nextCap);
    dst.set(src);
    return dst;
  };
  s.compNb = grow(s.compNb);
  s.compQb = grow(s.compQb);
  s.compSb = grow(s.compSb);
  s.compShBase = grow(s.compShBase);
  s.compLsBase = grow(s.compLsBase);
}

export function initCompSlots(
  ctx: number,
  compId: number,
  nodeCount: number,
  numCount: number,
  strCount: number
): void {
  const s = SESSIONS[ctx];
  ensureCompCap(s, compId);
  s.compNb[compId] = allocNodeSlots(ctx, nodeCount);
  s.compQb[compId] = allocNumSlots(ctx, numCount);
  s.compSb[compId] = allocStrSlots(ctx, strCount);
  s.compShBase[compId] = s.shows.length;
  s.compLsBase[compId] = s.lists.length;
}

export function compNodeBase(ctx: number, compId: number): number {
  return SESSIONS[ctx].compNb[compId];
}

export function compNumBase(ctx: number, compId: number): number {
  return SESSIONS[ctx].compQb[compId];
}

export function compStrBase(ctx: number, compId: number): number {
  return SESSIONS[ctx].compSb[compId];
}

export function compShowBase(ctx: number, compId: number): number {
  return SESSIONS[ctx].compShBase[compId];
}

export function compListBase(ctx: number, compId: number): number {
  return SESSIONS[ctx].compLsBase[compId];
}

// Host-agnostic node press binding for mock/test sessions (PocketJS also hooks native hit-test).
export function bindSessionPress(
  ctx: number,
  nodeId: number,
  actionId: number,
  a: number = 0,
  b: number = 0,
  c: number = 0,
  text: string = "",
  data: unknown = undefined
): void {
  const s = SESSIONS[ctx];
  if (nodeId >= s.pressAct.length) {
    const nextCap = Math.max(nodeId + 64, s.pressAct.length * 2);
    const na = new Int32Array(nextCap);
    const npa = new Float64Array(nextCap);
    na.set(s.pressAct);
    npa.set(s.pressA);
    s.pressAct = na;
    s.pressA = npa;
    if (s.pressB.length > 0) {
      const npb = new Float64Array(nextCap);
      npb.set(s.pressB);
      s.pressB = npb;
    }
    if (s.pressC.length > 0) {
      const npc = new Float64Array(nextCap);
      npc.set(s.pressC);
      s.pressC = npc;
    }
    if (s.pressText.length > 0) {
      while (s.pressText.length < nextCap) {
        s.pressText.push("");
      }
    }
    if (s.pressData.length > 0) {
      while (s.pressData.length < nextCap) {
        s.pressData.push(undefined);
      }
    }
  }
  s.pressAct[nodeId] = actionId | 0;
  s.pressA[nodeId] = a;
  if (b !== 0 || s.pressB.length > 0) {
    if (s.pressB.length === 0) {
      s.pressB = new Float64Array(s.pressAct.length);
    }
    s.pressB[nodeId] = b;
  }
  if (c !== 0 || s.pressC.length > 0) {
    if (s.pressC.length === 0) {
      s.pressC = new Float64Array(s.pressAct.length);
    }
    s.pressC[nodeId] = c;
  }
  if (text !== "" || s.pressText.length > 0) {
    if (s.pressText.length === 0) {
      s.pressText = new Array(s.pressAct.length);
      for (let i = 0; i < s.pressAct.length; i = i + 1) {
        s.pressText[i] = "";
      }
    }
    s.pressText[nodeId] = text;
  }
  if (data !== undefined || s.pressData.length > 0) {
    if (s.pressData.length === 0) {
      s.pressData = new Array(s.pressAct.length);
      for (let i = 0; i < s.pressAct.length; i = i + 1) {
        s.pressData[i] = undefined;
      }
    }
    s.pressData[nodeId] = data;
  }
}

export function bindSessionAction(ctx: number, nodeId: number, token: ActionToken): void {
  bindSessionPress(
    ctx,
    nodeId,
    decodeActionId(token),
    decodeActionA(token),
    decodeActionB(token),
    decodeActionC(token),
    decodeActionText(token),
    decodeActionData(token)
  );
}

export function triggerSessionPress(ctx: number, nodeId: number): boolean {
  const s = SESSIONS[ctx];
  if (nodeId > 0 && nodeId < s.pressAct.length) {
    const act = s.pressAct[nodeId];
    if (act !== 0) {
      dispatchAction(
        act,
        s.pressA[nodeId],
        nodeId < s.pressB.length ? s.pressB[nodeId] : 0,
        nodeId < s.pressC.length ? s.pressC[nodeId] : 0,
        nodeId < s.pressText.length ? s.pressText[nodeId] : "",
        nodeId < s.pressData.length ? s.pressData[nodeId] : undefined
      );
      return true;
    }
  }
  return false;
}

export function allocNodeSlots(ctx: number, count: number): number {
  const s = SESSIONS[ctx];
  const base = s.nodeTop;
  const next = base + count;
  if (next > s.nodeSlots.length) {
    const grown = new Int32Array(Math.max(next, s.nodeSlots.length * 2));
    grown.set(s.nodeSlots);
    s.nodeSlots = grown;
  }
  s.nodeTop = next;
  return base;
}

export function allocNumSlots(ctx: number, count: number): number {
  const s = SESSIONS[ctx];
  const base = s.numTop;
  const next = base + count;
  if (next > s.numCache.length) {
    const grown = new Float64Array(Math.max(next, s.numCache.length * 2));
    grown.fill(NaN);
    grown.set(s.numCache);
    s.numCache = grown;
  }
  s.numTop = next;
  return base;
}

export function allocStrSlots(ctx: number, count: number): number {
  const s = SESSIONS[ctx];
  const base = s.strTop;
  const next = base + count;
  while (s.strCache.length < next) {
    s.strCache.push(undefined);
  }
  s.strTop = next;
  return base;
}

export function allocTextSlots(ctx: number, count: number): number {
  return allocStrSlots(ctx, count);
}

export function resetSlotCaches(
  ctx: number,
  numBase: number,
  numCount: number,
  strBase: number,
  strCount: number
): void {
  const s = SESSIONS[ctx];
  for (let i = 0; i < numCount; i = i + 1) {
    s.numCache[numBase + i] = NaN;
  }
  for (let i = 0; i < strCount; i = i + 1) {
    s.strCache[strBase + i] = undefined;
  }
}

export function mountNode(
  ctx: number,
  nodeSlot: number,
  kind: number,
  parentId: number,
  anchorId: number,
  styleId: number
): number {
  const s = SESSIONS[ctx];
  const id = s.host.createNode(kind);
  s.nodeSlots[nodeSlot] = id;
  if (styleId >= 0) {
    s.host.setStyle(id, styleId);
  }
  if (parentId !== 0) {
    s.host.insertBefore(parentId, id, anchorId);
  }
  return id;
}

export function slotNode(ctx: number, nodeSlot: number): number {
  return SESSIONS[ctx].nodeSlots[nodeSlot];
}

export function setStaticProp(ctx: number, nodeId: number, propId: number, value: number): void {
  SESSIONS[ctx].host.setProp(nodeId, propId, value);
}

export function setStaticText(ctx: number, nodeId: number, text: string): void {
  SESSIONS[ctx].host.setText(nodeId, text);
}

export function patchProp(
  ctx: number,
  numSlot: number,
  nodeId: number,
  propId: number,
  value: number
): void {
  const s = SESSIONS[ctx];
  const prev = s.numCache[numSlot];
  if (prev !== value) {
    s.numCache[numSlot] = value;
    s.host.setProp(nodeId, propId, value);
  }
}

export function patchStyle(
  ctx: number,
  numSlot: number,
  nodeId: number,
  styleId: number
): void {
  const s = SESSIONS[ctx];
  const prev = s.numCache[numSlot];
  if (prev !== styleId) {
    s.numCache[numSlot] = styleId;
    s.host.setStyle(nodeId, styleId);
  }
}

export function patchText(
  ctx: number,
  strSlot: number,
  nodeId: number,
  text: string
): void {
  const s = SESSIONS[ctx];
  if (s.strCache[strSlot] !== text) {
    s.strCache[strSlot] = text;
    s.host.setText(nodeId, text);
  }
}

// Backward-compatible active-session helpers for single-parameter `(state: S) => void` views.
export function curNode(nodeSlot: number): number {
  return SESSIONS[ACTIVE_CTX].nodeSlots[nodeSlot];
}

export function curPatchProp(numSlot: number, nodeId: number, propId: number, value: number): void {
  const s = SESSIONS[ACTIVE_CTX];
  const prev = s.numCache[numSlot];
  if (prev !== value) {
    s.numCache[numSlot] = value;
    s.host.setProp(nodeId, propId, value);
  }
}

export function curPatchStyle(numSlot: number, nodeId: number, styleId: number): void {
  const s = SESSIONS[ACTIVE_CTX];
  const prev = s.numCache[numSlot];
  if (prev !== styleId) {
    s.numCache[numSlot] = styleId;
    s.host.setStyle(nodeId, styleId);
  }
}

export function curPatchText(strSlot: number, nodeId: number, text: string): void {
  const s = SESSIONS[ACTIVE_CTX];
  if (s.strCache[strSlot] !== text) {
    s.strCache[strSlot] = text;
    s.host.setText(nodeId, text);
  }
}

// ---------------------------------------------------------------------------
// Conditional <Show> region
// ---------------------------------------------------------------------------

export function createShowRegion(
  ctx: number,
  parentId: number,
  beforeAnchorId: number,
  nodeCount: number,
  numCount: number,
  strCount: number,
  keepAlive: boolean
): number {
  const s = SESSIONS[ctx];
  const anchorId = s.host.createNode(NODE_ANCHOR);
  s.host.insertBefore(parentId, anchorId, beforeAnchorId);
  const region: ShowRegion = {
    parentId: parentId,
    anchorId: anchorId,
    keepAlive: keepAlive,
    mounted: false,
    hasCachedRoot: false,
    rootNodeId: 0,
    nodeBase: allocNodeSlots(ctx, nodeCount),
    nodeCount: nodeCount,
    numBase: allocNumSlots(ctx, numCount),
    numCount: numCount,
    strBase: allocStrSlots(ctx, strCount),
    strCount: strCount,
  };
  const showId = s.shows.length;
  s.shows.push(region);
  return showId;
}

export function syncShowRegion(
  ctx: number,
  showId: number,
  when: boolean,
  mountBranch: (
    ctx: number,
    parentId: number,
    anchorId: number,
    nodeBase: number,
    numBase: number,
    strBase: number
  ) => number
): boolean {
  const s = SESSIONS[ctx];
  const reg = s.shows[showId];
  if (when) {
    if (!reg.mounted) {
      if (reg.keepAlive && reg.hasCachedRoot) {
        s.host.insertBefore(reg.parentId, reg.rootNodeId, reg.anchorId);
      } else {
        resetSlotCaches(ctx, reg.numBase, reg.numCount, reg.strBase, reg.strCount);
        reg.rootNodeId = mountBranch(
          ctx,
          reg.parentId,
          reg.anchorId,
          reg.nodeBase,
          reg.numBase,
          reg.strBase
        );
        reg.hasCachedRoot = true;
      }
      reg.mounted = true;
    }
    return true;
  }
  if (reg.mounted) {
    if (reg.keepAlive) {
      s.host.removeNode(reg.parentId, reg.rootNodeId);
    } else {
      s.host.destroyNode(reg.rootNodeId);
      reg.rootNodeId = 0;
      reg.hasCachedRoot = false;
    }
    reg.mounted = false;
  }
  return false;
}

export function showNodeBase(ctx: number, showId: number): number {
  return SESSIONS[ctx].shows[showId].nodeBase;
}

export function showNumBase(ctx: number, showId: number): number {
  return SESSIONS[ctx].shows[showId].numBase;
}

export function showStrBase(ctx: number, showId: number): number {
  return SESSIONS[ctx].shows[showId].strBase;
}

export function showTextBase(ctx: number, showId: number): number {
  return SESSIONS[ctx].shows[showId].strBase;
}

// ---------------------------------------------------------------------------
// Dynamic Keyed <For> region (prefix/suffix trim + LIS minimal moves + row pool)
// ---------------------------------------------------------------------------

export function createKeyedListRegion(
  ctx: number,
  parentId: number,
  beforeAnchorId: number,
  maxRows: number,
  nodesPerRow: number,
  numsPerRow: number,
  strsPerRow: number,
  poolNodes: boolean
): number {
  const s = SESSIONS[ctx];
  const anchorId = s.host.createNode(NODE_ANCHOR);
  s.host.insertBefore(parentId, anchorId, beforeAnchorId);
  const cap = maxRows > 4 ? maxRows : 4;
  const list: KeyedListRegion = {
    parentId: parentId,
    anchorId: anchorId,
    poolNodes: poolNodes,
    lastVersion: -1,
    nodesPerRow: nodesPerRow,
    numsPerRow: numsPerRow,
    strsPerRow: strsPerRow,
    capacity: cap,
    curLen: 0,
    curKeys: new Int32Array(cap),
    curRows: new Int32Array(cap),
    nextKeys: new Int32Array(cap),
    nextRows: new Int32Array(cap),
    matchedOldPos: new Int32Array(cap),
    oldConsumed: new Uint8Array(cap),
    lisTails: new Int32Array(cap),
    lisPred: new Int32Array(cap),
    lisKeep: new Uint8Array(cap),
    rowRootNode: new Int32Array(cap),
    rowNodeBase: new Int32Array(cap),
    rowNumBase: new Int32Array(cap),
    rowStrBase: new Int32Array(cap),
    freeRows: new Int32Array(cap),
    freeTop: 0,
    rowHighWater: 0,
  };
  const listId = s.lists.length;
  s.lists.push(list);
  return listId;
}

function ensureListCapacity(list: KeyedListRegion, needed: number): void {
  if (needed <= list.capacity) {
    return;
  }
  const nextCap = Math.max(needed, list.capacity * 2);
  const growI32 = (src: Int32Array): Int32Array => {
    const dst = new Int32Array(nextCap);
    dst.set(src);
    return dst;
  };
  const growU8 = (src: Uint8Array): Uint8Array => {
    const dst = new Uint8Array(nextCap);
    dst.set(src);
    return dst;
  };
  list.curKeys = growI32(list.curKeys);
  list.curRows = growI32(list.curRows);
  list.nextKeys = growI32(list.nextKeys);
  list.nextRows = growI32(list.nextRows);
  list.matchedOldPos = growI32(list.matchedOldPos);
  list.oldConsumed = growU8(list.oldConsumed);
  list.lisTails = growI32(list.lisTails);
  list.lisPred = growI32(list.lisPred);
  list.lisKeep = growU8(list.lisKeep);
  list.rowRootNode = growI32(list.rowRootNode);
  list.rowNodeBase = growI32(list.rowNodeBase);
  list.rowNumBase = growI32(list.rowNumBase);
  list.rowStrBase = growI32(list.rowStrBase);
  list.freeRows = growI32(list.freeRows);
  list.capacity = nextCap;
}

function acquireRowSlot(
  ctx: number,
  list: KeyedListRegion,
  anchorId: number,
  mountRow: (
    ctx: number,
    parentId: number,
    anchorId: number,
    nodeBase: number,
    numBase: number,
    strBase: number
  ) => number
): number {
  const s = SESSIONS[ctx];
  let row: number = 0;
  if (list.freeTop > 0) {
    list.freeTop = list.freeTop - 1;
    row = list.freeRows[list.freeTop];
    if (list.poolNodes && list.rowRootNode[row] !== 0) {
      s.host.insertBefore(list.parentId, list.rowRootNode[row], anchorId);
      return row;
    }
    resetSlotCaches(
      ctx,
      list.rowNumBase[row],
      list.numsPerRow,
      list.rowStrBase[row],
      list.strsPerRow
    );
    list.rowRootNode[row] = mountRow(
      ctx,
      list.parentId,
      anchorId,
      list.rowNodeBase[row],
      list.rowNumBase[row],
      list.rowStrBase[row]
    );
    return row;
  }

  ensureListCapacity(list, list.rowHighWater + 1);
  row = list.rowHighWater;
  list.rowHighWater = row + 1;
  const nb = allocNodeSlots(ctx, list.nodesPerRow);
  const qb = allocNumSlots(ctx, list.numsPerRow);
  const sb = allocStrSlots(ctx, list.strsPerRow);
  list.rowNodeBase[row] = nb;
  list.rowNumBase[row] = qb;
  list.rowStrBase[row] = sb;
  list.rowRootNode[row] = mountRow(ctx, list.parentId, anchorId, nb, qb, sb);
  return row;
}

function releaseRowSlot(ctx: number, list: KeyedListRegion, row: number): void {
  const s = SESSIONS[ctx];
  const root = list.rowRootNode[row];
  if (root !== 0) {
    if (list.poolNodes) {
      s.host.removeNode(list.parentId, root);
    } else {
      s.host.destroyNode(root);
      list.rowRootNode[row] = 0;
    }
  }
  list.freeRows[list.freeTop] = row;
  list.freeTop = list.freeTop + 1;
}

export function reconcileKeyedList<T>(
  ctx: number,
  listId: number,
  version: number,
  items: T[],
  getKey: (item: T) => number,
  mountRow: (
    ctx: number,
    parentId: number,
    anchorId: number,
    nodeBase: number,
    numBase: number,
    strBase: number
  ) => number,
  patchRow: (
    item: T,
    ctx: number,
    nodeBase: number,
    numBase: number,
    strBase: number,
    index: number
  ) => void
): void {
  const s = SESSIONS[ctx];
  const list = s.lists[listId];
  if (version >= 0 && version === list.lastVersion) {
    return;
  }
  list.lastVersion = version;

  const oldLen = list.curLen;
  const newLen = items.length;
  ensureListCapacity(list, newLen);

  // Fast path when length matches and keys are unchanged: skip structural diff/LIS and
  // only run SlotBank dirty-checked row patches (never retains `items` so Perceus linear
  // arrays stay `rc == 1` and in-place `.with(i, ...)` item edits still propagate!).
  if (oldLen === newLen) {
    let keysMatch: boolean = true;
    for (let i = 0; i < newLen; i = i + 1) {
      const k = getKey(items[i]);
      list.nextKeys[i] = k;
      if (k !== list.curKeys[i]) {
        keysMatch = false;
        for (let j = i + 1; j < newLen; j = j + 1) {
          list.nextKeys[j] = getKey(items[j]);
        }
        break;
      }
    }
    if (keysMatch) {
      for (let i = 0; i < newLen; i = i + 1) {
        const row = list.curRows[i];
        patchRow(
          items[i],
          ctx,
          list.rowNodeBase[row],
          list.rowNumBase[row],
          list.rowStrBase[row],
          i
        );
      }
      return;
    }
  } else {
    for (let i = 0; i < newLen; i = i + 1) {
      list.nextKeys[i] = getKey(items[i]);
    }
  }

  let start: number = 0;
  while (start < oldLen && start < newLen && list.curKeys[start] === list.nextKeys[start]) {
    list.nextRows[start] = list.curRows[start];
    start = start + 1;
  }

  let oldEnd: number = oldLen - 1;
  let newEnd: number = newLen - 1;
  while (oldEnd >= start && newEnd >= start && list.curKeys[oldEnd] === list.nextKeys[newEnd]) {
    list.nextRows[newEnd] = list.curRows[oldEnd];
    oldEnd = oldEnd - 1;
    newEnd = newEnd - 1;
  }

  if (start > oldEnd) {
    if (start <= newEnd) {
      const anchor = newEnd + 1 < newLen ? list.rowRootNode[list.nextRows[newEnd + 1]] : list.anchorId;
      for (let i = start; i <= newEnd; i = i + 1) {
        list.nextRows[i] = acquireRowSlot(ctx, list, anchor, mountRow);
      }
    }
  } else if (start > newEnd) {
    for (let i = start; i <= oldEnd; i = i + 1) {
      releaseRowSlot(ctx, list, list.curRows[i]);
    }
  } else {
    for (let i = start; i <= oldEnd; i = i + 1) {
      list.oldConsumed[i] = 0;
    }

    const midCount = newEnd - start + 1;
    let moved: boolean = false;
    let maxOldSeen: number = -1;

    for (let j = 0; j < midCount; j = j + 1) {
      const newIdx = start + j;
      const targetKey = list.nextKeys[newIdx];
      let foundOld: number = -1;
      for (let k = start; k <= oldEnd; k = k + 1) {
        if (list.oldConsumed[k] === 0 && list.curKeys[k] === targetKey) {
          foundOld = k;
          break;
        }
      }
      if (foundOld >= 0) {
        list.oldConsumed[foundOld] = 1;
        list.matchedOldPos[j] = foundOld;
        list.nextRows[newIdx] = list.curRows[foundOld];
        if (foundOld < maxOldSeen) {
          moved = true;
        } else {
          maxOldSeen = foundOld;
        }
      } else {
        list.matchedOldPos[j] = -1;
        list.nextRows[newIdx] = -1;
      }
    }

    for (let k = start; k <= oldEnd; k = k + 1) {
      if (list.oldConsumed[k] === 0) {
        releaseRowSlot(ctx, list, list.curRows[k]);
      }
    }

    for (let j = 0; j < midCount; j = j + 1) {
      list.lisKeep[j] = 0;
    }
    if (moved) {
      let lisLen: number = 0;
      for (let j = 0; j < midCount; j = j + 1) {
        const val = list.matchedOldPos[j];
        if (val < 0) {
          continue;
        }
        let lo: number = 0;
        let hi: number = lisLen;
        while (lo < hi) {
          const mid = (lo + hi) >> 1;
          if (list.matchedOldPos[list.lisTails[mid]] < val) {
            lo = mid + 1;
          } else {
            hi = mid;
          }
        }
        list.lisPred[j] = lo > 0 ? list.lisTails[lo - 1] : -1;
        list.lisTails[lo] = j;
        if (lo === lisLen) {
          lisLen = lisLen + 1;
        }
      }
      let curLisIdx = lisLen > 0 ? list.lisTails[lisLen - 1] : -1;
      while (curLisIdx >= 0) {
        list.lisKeep[curLisIdx] = 1;
        curLisIdx = list.lisPred[curLisIdx];
      }
    } else {
      for (let j = 0; j < midCount; j = j + 1) {
        if (list.matchedOldPos[j] >= 0) {
          list.lisKeep[j] = 1;
        }
      }
    }

    let nextAnchor =
      newEnd + 1 < newLen ? list.rowRootNode[list.nextRows[newEnd + 1]] : list.anchorId;
    for (let j = midCount - 1; j >= 0; j = j - 1) {
      const newIdx = start + j;
      if (list.matchedOldPos[j] < 0) {
        const row = acquireRowSlot(ctx, list, nextAnchor, mountRow);
        list.nextRows[newIdx] = row;
        nextAnchor = list.rowRootNode[row];
      } else {
        const row = list.nextRows[newIdx];
        const root = list.rowRootNode[row];
        if (list.lisKeep[j] === 0) {
          s.host.insertBefore(list.parentId, root, nextAnchor);
        }
        nextAnchor = root;
      }
    }
  }

  for (let i = 0; i < newLen; i = i + 1) {
    const row = list.nextRows[i];
    list.curKeys[i] = list.nextKeys[i];
    list.curRows[i] = row;
    patchRow(
      items[i],
      ctx,
      list.rowNodeBase[row],
      list.rowNumBase[row],
      list.rowStrBase[row],
      i
    );
  }
  list.curLen = newLen;
}
