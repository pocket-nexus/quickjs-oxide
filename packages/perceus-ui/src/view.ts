// Borrowed View Engine & Session-Scoped Elm Runtime for Perceus-UI v4:
// - Every `UiSession` is completely isolated (supports multiple windows & concurrent unit tests).
// - `DirtyPathMask` (`dirtyLo`, `dirtyHi`) allows multi-panel UIs to skip clean subtrees in O(1)
//   without caching any `PackedStruct` references (preserving `rc == 1` `UniqueTree` invariants).
// - `CaptureBank` + static handler table dispatches dynamic/row events with 0 per-frame closures.
// - `<Show>` (with `fallback` & `keepAlive`), `<Switch>/<Match>`, `<For>` (prefix/suffix + LIS + pool),
//   `<Index>`, `<Slot />` (`children` region descriptors), and Tier-2 `useTransient` widget slots.

import { NODE_ANCHOR, ROOT_NODE_ID, RenderHost } from "./host";
import {
  AbortSignalLike,
  Focus,
  Fx,
  InternalAbortSignal,
  KeyEventKind,
  SubBuilder,
  SubManager,
  TxBound,
  createSubManager,
  dispatchSubKey,
  disposeSubManager,
  makeAbortSignal,
  reconcileSubs,
  stepSubTimersAndFrames,
} from "./kernel";

export const ALL_PATHS_DIRTY: number = 0x7fffffff;

const INST_MOUNTED: number = 1;
const INST_SUSPENDED: number = 2;
const INST_DIRTY_TRANSIENT: number = 4;

export interface ShowRegion {
  parentId: number;
  anchorId: number;
  keepAlive: boolean;
  activeBranch: number; // 0 = none, 1 = primary, 2 = fallback
  hasCachedPrimary: boolean;
  primaryRootId: number;
  nodeBase: number;
  nodeCount: number;
  numBase: number;
  numCount: number;
  strBase: number;
  strCount: number;
  hasCachedFallback: boolean;
  fallbackRootId: number;
  fbNodeBase: number;
  fbNodeCount: number;
  fbNumBase: number;
  fbNumCount: number;
  fbStrBase: number;
  fbStrCount: number;
  instId: number;
  shBase: number;
  lsBase: number;
  capBase: number;
  listStart: number;
  listCount: number;
  fbListStart: number;
  fbListCount: number;
}

export interface KeyedListRegion {
  parentId: number;
  anchorId: number;
  poolNodes: boolean;
  nodesPerRow: number;
  numsPerRow: number;
  strsPerRow: number;
  capsPerRow: number;
  showsPerRow: number;
  listsPerRow: number;
  ownerInst: number;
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
  rowCapBase: Int32Array;
  rowShowBase: Int32Array;
  rowListBase: Int32Array;
  freeRows: Int32Array;
  freeTop: number;
  rowHighWater: number;
}

export type SlotMountFn = (
  ctx: number,
  parentId: number,
  anchorId: number,
  ownerInst: number
) => number;

export type SlotPatchFn = (ctx: number, ownerInst: number) => void;

export type StaticEventHandler = (
  ctx: number,
  instId: number,
  elemIdx: number,
  capBase: number,
  evArg0?: unknown,
  evArg1?: unknown
) => void;

export interface UiSession {
  alive: boolean;
  host: RenderHost;
  dirtyLo: number;
  dirtyHi: number;
  hasTransientDirty: boolean;

  // Flat SlotBank
  nodeSlots: Int32Array;
  nodeTop: number;
  numCache: Float64Array;
  numTop: number;
  strCache: unknown[];
  strTop: number;
  captures: unknown[];
  capTop: number;
  transients: unknown[];
  trTop: number;

  // Control-flow regions
  shows: ShowRegion[];
  lists: KeyedListRegion[];

  // Component static-root & multi-instance tables
  compNb: Int32Array;
  compQb: Int32Array;
  compSb: Int32Array;
  compShBase: Int32Array;
  compLsBase: Int32Array;
  compInit: Uint8Array;
  compRootInst: Int32Array;

  instTop: number;
  instParent: Int32Array;
  instFlags: Uint8Array;
  instElemIdx: Int32Array;
  instLensTag: Int32Array;
  instNb: Int32Array;
  instQb: Int32Array;
  instSb: Int32Array;
  instCb: Int32Array;
  instTb: Int32Array;
  instShBase: Int32Array;
  instLsBase: Int32Array;
  instSlotBase: Int32Array;

  // Zero-VNode `<Slot />` (`children`) descriptors
  slotMount: Array<SlotMountFn | undefined>;
  slotPatch: Array<SlotPatchFn | undefined>;
  slotOwnerInst: Int32Array;
  slotTop: number;

  // Zero-closure static press table (indexed by `nodeId & 0xfffff`)
  pressNodeId: Int32Array;
  pressHandlerId: Int32Array;
  pressInstId: Int32Array;
  pressElemIdx: Int32Array;
  pressCapBase: Int32Array;
  pressFallbackFn: Array<(() => void) | undefined>;

  // Queued `$tx` ring (flat integers + args, 0 closures!)
  txCount: number;
  txIds: Int32Array;
  txInsts: Int32Array;
  txElemIdxs: Int32Array;
  txLensTags: Int32Array;
  txArg0: unknown[];
  txArg1: unknown[];
  txArg2: unknown[];

  // Transactional `Fx` outbox + `SubscriptionReconciler`
  pendingFx: Array<() => void>;
  activeAsyncSignals: InternalAbortSignal[];
  fxHandle: Fx;
  subMgr: SubManager;
}

export type ViewMounter = (
  ctx: number,
  parentId?: number,
  anchorId?: number,
  parentSlot?: number,
  parentInst?: number
) => number;

const SESSIONS: UiSession[] = [];
const FREE_SESSION_IDS: number[] = [];
const VIEW_MOUNTERS = new Map<unknown, ViewMounter>();
const STATIC_HANDLERS: StaticEventHandler[] = [];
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

export function registerStaticHandler(fn: StaticEventHandler): number {
  const id = STATIC_HANDLERS.length;
  STATIC_HANDLERS.push(fn);
  return id;
}

export function invokeStaticHandler(
  handlerId: number,
  ctx: number,
  instId: number,
  elemIdx: number,
  capBase: number,
  evArg0?: unknown,
  evArg1?: unknown
): void {
  if (handlerId >= 0 && handlerId < STATIC_HANDLERS.length) {
    STATIC_HANDLERS[handlerId](ctx, instId, elemIdx, capBase, evArg0, evArg1);
  }
}

export function mountView(
  viewFn: unknown,
  ctx: number,
  parentId: number = ROOT_NODE_ID,
  anchorId: number = 0
): number {
  const mounter = VIEW_MOUNTERS.get(viewFn);
  if (!mounter) {
    throw new Error(
      "perceus-ui: view function has no registered mounter (compile with QuickJS-Oxide Perceus-UI compiler)"
    );
  }
  return mounter(ctx, parentId, anchorId, -1, -1);
}

function abortSessionAsyncs(s: UiSession): void {
  const sigs = s.activeAsyncSignals.slice();
  s.activeAsyncSignals.length = 0;
  for (let i = 0; i < sigs.length; i = i + 1) {
    try {
      sigs[i]._abort();
    } catch (_e) {
      // keep aborting remaining in-flight tasks
    }
  }
}

export function resetSessions(): void {
  for (let i = 0; i < SESSIONS.length; i = i + 1) {
    if (SESSIONS[i].alive) {
      SESSIONS[i].alive = false;
      abortSessionAsyncs(SESSIONS[i]);
      try {
        disposeSubManager(SESSIONS[i].subMgr);
      } catch (_e) {
        // continue resetting remaining sessions
      }
    }
  }
  SESSIONS.length = 0;
  FREE_SESSION_IDS.length = 0;
  ACTIVE_CTX = 0;
}

export function disposeUiSession(ctx: number): void {
  if (ctx >= 0 && ctx < SESSIONS.length && SESSIONS[ctx].alive) {
    const s = SESSIONS[ctx];
    s.alive = false;
    s.pendingFx.length = 0;
    clearQueuedTxs(ctx);
    abortSessionAsyncs(s);
    try {
      disposeSubManager(s.subMgr);
    } finally {
      FREE_SESSION_IDS.push(ctx);
    }
  }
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
  const strCache: unknown[] = new Array(maxStrSlots);
  for (let i = 0; i < maxStrSlots; i = i + 1) {
    strCache[i] = undefined;
  }
  const compCap = NEXT_COMP_ID > 8 ? NEXT_COMP_ID : 8;
  const txInitCap = 32;
  const pendingFx: Array<() => void> = [];
  const activeAsyncSignals: InternalAbortSignal[] = [];

  let sessionId: number = 0;
  function untrackAsyncSignal(sig: InternalAbortSignal): void {
    const idx = activeAsyncSignals.indexOf(sig);
    if (idx >= 0) {
      activeAsyncSignals.splice(idx, 1);
    }
  }
  const fxHandle: Fx = {
    run: (eff: () => void): void => {
      pendingFx.push(eff);
    },
    async: <R>(
      task: (signal: AbortSignalLike) => Promise<R>,
      onOk: TxBound<[R]>,
      onErr?: TxBound<[unknown]>
    ): void => {
      pendingFx.push(() => {
        if (!session.alive) {
          return;
        }
        const abortSig = makeAbortSignal();
        activeAsyncSignals.push(abortSig);
        task(abortSig).then(
          (val: R) => {
            untrackAsyncSignal(abortSig);
            if (!session.alive || abortSig.aborted) {
              return;
            }
            const prevCtx = ACTIVE_CTX;
            ACTIVE_CTX = sessionId;
            try {
              onOk(val);
            } finally {
              ACTIVE_CTX = prevCtx;
            }
          },
          (err: unknown) => {
            untrackAsyncSignal(abortSig);
            if (!session.alive || abortSig.aborted) {
              return;
            }
            if (onErr) {
              const prevCtx = ACTIVE_CTX;
              ACTIVE_CTX = sessionId;
              try {
                onErr(err);
              } finally {
                ACTIVE_CTX = prevCtx;
              }
            }
          }
        );
      });
    },
  };

  const subMgr = createSubManager();
  subMgr.withContext = (fn: () => void): void => {
    if (!session.alive) {
      return;
    }
    const prevCtx = ACTIVE_CTX;
    ACTIVE_CTX = sessionId;
    try {
      fn();
    } finally {
      ACTIVE_CTX = prevCtx;
    }
  };

  const session: UiSession = {
    alive: true,
    host: host,
    dirtyLo: ALL_PATHS_DIRTY,
    dirtyHi: ALL_PATHS_DIRTY,
    hasTransientDirty: false,
    nodeSlots: new Int32Array(maxNodeSlots),
    nodeTop: 0,
    numCache: numCache,
    numTop: 0,
    strCache: strCache,
    strTop: 0,
    captures: [],
    capTop: 0,
    transients: [],
    trTop: 0,
    shows: [],
    lists: [],
    compNb: new Int32Array(compCap),
    compQb: new Int32Array(compCap),
    compSb: new Int32Array(compCap),
    compShBase: new Int32Array(compCap),
    compLsBase: new Int32Array(compCap),
    compInit: new Uint8Array(compCap),
    compRootInst: new Int32Array(compCap),
    instTop: 0,
    instParent: new Int32Array(32).fill(-1),
    instFlags: new Uint8Array(32),
    instElemIdx: new Int32Array(32).fill(-1),
    instLensTag: new Int32Array(32),
    instNb: new Int32Array(32),
    instQb: new Int32Array(32),
    instSb: new Int32Array(32),
    instCb: new Int32Array(32),
    instTb: new Int32Array(32),
    instShBase: new Int32Array(32),
    instLsBase: new Int32Array(32),
    instSlotBase: new Int32Array(32).fill(-1),
    slotMount: [],
    slotPatch: [],
    slotOwnerInst: new Int32Array(16).fill(-1),
    slotTop: 0,
    pressNodeId: new Int32Array(64),
    pressHandlerId: new Int32Array(64).fill(-1),
    pressInstId: new Int32Array(64).fill(-1),
    pressElemIdx: new Int32Array(64).fill(-1),
    pressCapBase: new Int32Array(64),
    pressFallbackFn: [],
    txCount: 0,
    txIds: new Int32Array(txInitCap),
    txInsts: new Int32Array(txInitCap),
    txElemIdxs: new Int32Array(txInitCap),
    txLensTags: new Int32Array(txInitCap),
    txArg0: new Array(txInitCap),
    txArg1: new Array(txInitCap),
    txArg2: new Array(txInitCap),
    pendingFx: pendingFx,
    activeAsyncSignals: activeAsyncSignals,
    fxHandle: fxHandle,
    subMgr: subMgr,
  };

  if (FREE_SESSION_IDS.length > 0) {
    sessionId = FREE_SESSION_IDS.pop() as number;
    SESSIONS[sessionId] = session;
  } else {
    sessionId = SESSIONS.length;
    SESSIONS.push(session);
  }
  ACTIVE_CTX = sessionId;
  return sessionId;
}

export function getSession(ctx: number): UiSession {
  return SESSIONS[ctx];
}

export function getSessionHost(ctx: number): RenderHost {
  return SESSIONS[ctx].host;
}

export function commitUiSession(ctx: number): void {
  SESSIONS[ctx].host.commit();
}

// ---------------------------------------------------------------------------
// DirtyPathMask & Queued `$tx` Ring
// ---------------------------------------------------------------------------

export function markDirtyPaths(ctx: number, lo: number, hi: number = 0): void {
  const s = SESSIONS[ctx];
  s.dirtyLo = (s.dirtyLo | lo) & ALL_PATHS_DIRTY;
  s.dirtyHi = (s.dirtyHi | hi) & ALL_PATHS_DIRTY;
}

export function markAllPathsDirty(ctx: number): void {
  const s = SESSIONS[ctx];
  s.dirtyLo = ALL_PATHS_DIRTY;
  s.dirtyHi = ALL_PATHS_DIRTY;
}

export function clearDirtyPaths(ctx: number): void {
  const s = SESSIONS[ctx];
  s.dirtyLo = 0;
  s.dirtyHi = 0;
  if (s.hasTransientDirty) {
    for (let i = 0; i < s.instTop; i = i + 1) {
      s.instFlags[i] = s.instFlags[i] & ~INST_DIRTY_TRANSIENT;
    }
    s.hasTransientDirty = false;
  }
}

export function hasAnyDirtyWork(ctx: number): boolean {
  const s = SESSIONS[ctx];
  return s.dirtyLo !== 0 || s.dirtyHi !== 0 || s.hasTransientDirty;
}

export function shouldSkipSubtree(
  ctx: number,
  instId: number,
  pathLo: number,
  pathHi: number = 0
): boolean {
  const s = SESSIONS[ctx];
  if ((s.dirtyLo & pathLo) !== 0 || (s.dirtyHi & pathHi) !== 0) {
    return false;
  }
  if (instId >= 0 && (s.instFlags[instId] & INST_DIRTY_TRANSIENT) !== 0) {
    return false;
  }
  return true;
}

function growInt32Array(src: Int32Array, nextCap: number, fillVal: number = 0): Int32Array {
  const dst = new Int32Array(nextCap);
  if (fillVal !== 0) dst.fill(fillVal);
  dst.set(src);
  return dst;
}

function growUint8Array(src: Uint8Array, nextCap: number): Uint8Array {
  const dst = new Uint8Array(nextCap);
  dst.set(src);
  return dst;
}

export function enqueueTx(
  ctx: number,
  txId: number,
  instId: number = -1,
  elemIdx: number = -1,
  arg0?: unknown,
  arg1?: unknown,
  arg2?: unknown,
  pathLo: number = ALL_PATHS_DIRTY,
  pathHi: number = ALL_PATHS_DIRTY
): void {
  const s = SESSIONS[ctx];
  const idx = s.txCount;
  if (idx >= s.txIds.length) {
    const nextCap = s.txIds.length * 2;
    s.txIds = growInt32Array(s.txIds, nextCap);
    s.txInsts = growInt32Array(s.txInsts, nextCap);
    s.txElemIdxs = growInt32Array(s.txElemIdxs, nextCap);
    s.txLensTags = growInt32Array(s.txLensTags, nextCap);
    while (s.txArg0.length < nextCap) {
      s.txArg0.push(undefined);
      s.txArg1.push(undefined);
      s.txArg2.push(undefined);
    }
  }
  s.txIds[idx] = txId;
  s.txInsts[idx] = instId;
  s.txElemIdxs[idx] = elemIdx >= 0 ? elemIdx : instId >= 0 ? s.instElemIdx[instId] : -1;
  s.txLensTags[idx] = instId >= 0 ? s.instLensTag[instId] : 0;
  s.txArg0[idx] = arg0;
  s.txArg1[idx] = arg1;
  s.txArg2[idx] = arg2;
  s.txCount = idx + 1;
  s.dirtyLo = (s.dirtyLo | pathLo) & ALL_PATHS_DIRTY;
  s.dirtyHi = (s.dirtyHi | pathHi) & ALL_PATHS_DIRTY;
  if (s.host.requestFrame) {
    s.host.requestFrame();
  }
}

export function queuedTxCount(ctx: number): number {
  return SESSIONS[ctx].txCount;
}

export function queuedTxId(ctx: number, idx: number): number {
  return SESSIONS[ctx].txIds[idx];
}

export function queuedTxElemIdx(ctx: number, idx: number): number {
  return SESSIONS[ctx].txElemIdxs[idx];
}

export function queuedTxLensTag(ctx: number, idx: number): number {
  return SESSIONS[ctx].txLensTags[idx];
}

export function queuedTxArg0(ctx: number, idx: number): unknown {
  return SESSIONS[ctx].txArg0[idx];
}

export function queuedTxArg1(ctx: number, idx: number): unknown {
  return SESSIONS[ctx].txArg1[idx];
}

export function queuedTxArg2(ctx: number, idx: number): unknown {
  return SESSIONS[ctx].txArg2[idx];
}

export function clearQueuedTxs(ctx: number): void {
  const s = SESSIONS[ctx];
  for (let i = 0; i < s.txCount; i = i + 1) {
    s.txArg0[i] = undefined;
    s.txArg1[i] = undefined;
    s.txArg2[i] = undefined;
  }
  s.txCount = 0;
}

export function sessionFx(ctx: number): Fx {
  return SESSIONS[ctx].fxHandle;
}

export function flushSessionFx(ctx: number): void {
  const q = SESSIONS[ctx].pendingFx;
  if (q.length === 0) {
    return;
  }
  const copy = q.slice();
  q.length = 0;
  for (let i = 0; i < copy.length; i = i + 1) {
    copy[i]();
  }
}

// ---------------------------------------------------------------------------
// Component Instance, CaptureBank, `<Slot />` & Tier-2 `useTransient` Tables
// ---------------------------------------------------------------------------

function ensureCompCap(s: UiSession, compId: number): void {
  if (compId < s.compNb.length) {
    return;
  }
  const nextCap = Math.max(compId + 16, s.compNb.length * 2);
  s.compNb = growInt32Array(s.compNb, nextCap);
  s.compQb = growInt32Array(s.compQb, nextCap);
  s.compSb = growInt32Array(s.compSb, nextCap);
  s.compShBase = growInt32Array(s.compShBase, nextCap);
  s.compLsBase = growInt32Array(s.compLsBase, nextCap);
  s.compRootInst = growInt32Array(s.compRootInst, nextCap);
  s.compInit = growUint8Array(s.compInit, nextCap);
}

function ensureInstCap(s: UiSession, instId: number): void {
  if (instId < s.instNb.length) {
    return;
  }
  const nextCap = Math.max(instId + 16, s.instNb.length * 2);
  s.instParent = growInt32Array(s.instParent, nextCap, -1);
  s.instFlags = growUint8Array(s.instFlags, nextCap);
  s.instElemIdx = growInt32Array(s.instElemIdx, nextCap, -1);
  s.instLensTag = growInt32Array(s.instLensTag, nextCap, 0);
  s.instNb = growInt32Array(s.instNb, nextCap);
  s.instQb = growInt32Array(s.instQb, nextCap);
  s.instSb = growInt32Array(s.instSb, nextCap);
  s.instCb = growInt32Array(s.instCb, nextCap);
  s.instTb = growInt32Array(s.instTb, nextCap);
  s.instShBase = growInt32Array(s.instShBase, nextCap);
  s.instLsBase = growInt32Array(s.instLsBase, nextCap);
  s.instSlotBase = growInt32Array(s.instSlotBase, nextCap, -1);
}

function makeEmptyShowRegion(): ShowRegion {
  return {
    parentId: 0,
    anchorId: 0,
    keepAlive: false,
    activeBranch: 0,
    hasCachedPrimary: false,
    primaryRootId: 0,
    nodeBase: -1,
    nodeCount: -1,
    numBase: 0,
    numCount: 0,
    strBase: 0,
    strCount: 0,
    hasCachedFallback: false,
    fallbackRootId: 0,
    fbNodeBase: -1,
    fbNodeCount: 0,
    fbNumBase: 0,
    fbNumCount: 0,
    fbStrBase: 0,
    fbStrCount: 0,
    instId: -1,
    shBase: -1,
    lsBase: -1,
    capBase: -1,
    listStart: 0,
    listCount: 0,
    fbListStart: 0,
    fbListCount: 0,
  };
}

function makeEmptyKeyedListRegion(): KeyedListRegion {
  return {
    parentId: 0,
    anchorId: 0,
    poolNodes: true,
    nodesPerRow: 0,
    numsPerRow: 0,
    strsPerRow: 0,
    capsPerRow: 0,
    showsPerRow: 0,
    listsPerRow: 0,
    ownerInst: -1,
    capacity: 0,
    curLen: 0,
    curKeys: new Int32Array(0),
    curRows: new Int32Array(0),
    nextKeys: new Int32Array(0),
    nextRows: new Int32Array(0),
    matchedOldPos: new Int32Array(0),
    oldConsumed: new Uint8Array(0),
    lisTails: new Int32Array(0),
    lisPred: new Int32Array(0),
    lisKeep: new Uint8Array(0),
    rowRootNode: new Int32Array(0),
    rowNodeBase: new Int32Array(0),
    rowNumBase: new Int32Array(0),
    rowStrBase: new Int32Array(0),
    rowCapBase: new Int32Array(0),
    rowShowBase: new Int32Array(0),
    rowListBase: new Int32Array(0),
    freeRows: new Int32Array(0),
    freeTop: 0,
    rowHighWater: 0,
  };
}

export function allocCaptureSlots(ctx: number, count: number): number {
  const s = SESSIONS[ctx];
  const base = s.capTop;
  const next = base + count;
  while (s.captures.length < next) {
    s.captures.push(undefined);
  }
  s.capTop = next;
  return base;
}

export function setCapture(ctx: number, capSlot: number, val: unknown): void {
  const caps = SESSIONS[ctx].captures;
  while (caps.length <= capSlot) {
    caps.push(undefined);
  }
  caps[capSlot] = val;
}

export function getCapture(ctx: number, capSlot: number): unknown {
  return SESSIONS[ctx].captures[capSlot];
}

export function allocTransientSlots(ctx: number, count: number): number {
  const s = SESSIONS[ctx];
  const base = s.trTop;
  const next = base + count;
  while (s.transients.length < next) {
    s.transients.push(undefined);
  }
  s.trTop = next;
  return base;
}

export function readTransient<T>(ctx: number, instId: number, offset: number, init: T): T {
  const s = SESSIONS[ctx];
  const idx = s.instTb[instId] + offset;
  while (s.transients.length <= idx) {
    s.transients.push(undefined);
  }
  const cur = s.transients[idx];
  if (cur === undefined) {
    s.transients[idx] = init;
    return init;
  }
  return cur as T;
}

export function writeTransient<T>(ctx: number, instId: number, offset: number, next: T): void {
  const s = SESSIONS[ctx];
  const idx = s.instTb[instId] + offset;
  while (s.transients.length <= idx) {
    s.transients.push(undefined);
  }
  if (s.transients[idx] !== next) {
    s.transients[idx] = next;
    s.hasTransientDirty = true;
    let cur = instId;
    while (cur >= 0) {
      s.instFlags[cur] = s.instFlags[cur] | INST_DIRTY_TRANSIENT;
      cur = s.instParent[cur];
    }
    if (s.host.requestFrame) {
      s.host.requestFrame();
    }
  }
}

export function allocSlotDescriptors(ctx: number, count: number): number {
  if (count <= 0) return -1;
  const s = SESSIONS[ctx];
  const base = s.slotTop;
  const next = base + count;
  while (s.slotMount.length < next) {
    s.slotMount.push(undefined);
    s.slotPatch.push(undefined);
  }
  if (next > s.slotOwnerInst.length) {
    const grown = new Int32Array(Math.max(next, s.slotOwnerInst.length * 2)).fill(-1);
    grown.set(s.slotOwnerInst);
    s.slotOwnerInst = grown;
  }
  s.slotTop = next;
  return base;
}

export function bindInstSlot(
  ctx: number,
  instId: number,
  slotOffset: number,
  mountFn: SlotMountFn,
  patchFn: SlotPatchFn,
  ownerInst: number
): void {
  const s = SESSIONS[ctx];
  const idx = s.instSlotBase[instId] + slotOffset;
  if (idx >= 0) {
    s.slotMount[idx] = mountFn;
    s.slotPatch[idx] = patchFn;
    s.slotOwnerInst[idx] = ownerInst;
  }
}

export function mountInstSlot(
  ctx: number,
  instId: number,
  slotOffset: number,
  parentNodeId: number,
  anchorNodeId: number
): number {
  const s = SESSIONS[ctx];
  const idx = s.instSlotBase[instId] + slotOffset;
  if (idx >= 0) {
    const m = s.slotMount[idx];
    if (m) {
      return m(ctx, parentNodeId, anchorNodeId, s.slotOwnerInst[idx]);
    }
  }
  return 0;
}

export function patchInstSlot(ctx: number, instId: number, slotOffset: number): void {
  const s = SESSIONS[ctx];
  const idx = s.instSlotBase[instId] + slotOffset;
  if (idx >= 0) {
    const p = s.slotPatch[idx];
    if (p) {
      p(ctx, s.slotOwnerInst[idx]);
    }
  }
}

export function allocCompInstance(
  ctx: number,
  compId: number,
  parentSlot: number,
  nodeCount: number,
  numCount: number,
  strCount: number,
  showCount: number = 0,
  listCount: number = 0,
  capCount: number = 0,
  transientCount: number = 0,
  slotCount: number = 0,
  parentInst: number = -1
): number {
  const s = SESSIONS[ctx];
  ensureCompCap(s, compId);
  if (parentSlot >= 0) {
    const existingTag = s.nodeSlots[parentSlot];
    if (existingTag > 0) {
      const reused = existingTag - 1;
      s.instParent[reused] = parentInst;
      s.instFlags[reused] = s.instFlags[reused] | INST_DIRTY_TRANSIENT;
      s.hasTransientDirty = true;
      resetSlotCaches(ctx, s.instQb[reused], numCount, s.instSb[reused], strCount);
      return reused;
    }
  } else if (s.compInit[compId] !== 0) {
    const rootInst = s.compRootInst[compId];
    s.instFlags[rootInst] = s.instFlags[rootInst] | INST_DIRTY_TRANSIENT;
    s.hasTransientDirty = true;
    resetSlotCaches(ctx, s.instQb[rootInst], numCount, s.instSb[rootInst], strCount);
    return rootInst;
  }

  const instId = s.instTop;
  s.instTop = instId + 1;
  ensureInstCap(s, instId);
  s.instParent[instId] = parentInst;
  s.instFlags[instId] = INST_MOUNTED | INST_DIRTY_TRANSIENT;
  s.hasTransientDirty = true;
  s.instNb[instId] = allocNodeSlots(ctx, nodeCount);
  s.instQb[instId] = allocNumSlots(ctx, numCount);
  s.instSb[instId] = allocStrSlots(ctx, strCount);
  s.instCb[instId] = capCount > 0 ? allocCaptureSlots(ctx, capCount) : 0;
  s.instTb[instId] = transientCount > 0 ? allocTransientSlots(ctx, transientCount) : 0;
  s.instSlotBase[instId] = slotCount > 0 ? allocSlotDescriptors(ctx, slotCount) : -1;
  s.instShBase[instId] = s.shows.length;
  for (let i = 0; i < showCount; i = i + 1) {
    s.shows.push(makeEmptyShowRegion());
  }
  s.instLsBase[instId] = s.lists.length;
  for (let i = 0; i < listCount; i = i + 1) {
    s.lists.push(makeEmptyKeyedListRegion());
  }

  if (parentSlot >= 0) {
    s.nodeSlots[parentSlot] = instId + 1;
  } else {
    s.compInit[compId] = 1;
    s.compRootInst[compId] = instId;
    s.compNb[compId] = s.instNb[instId];
    s.compQb[compId] = s.instQb[instId];
    s.compSb[compId] = s.instSb[instId];
    s.compShBase[compId] = s.instShBase[instId];
    s.compLsBase[compId] = s.instLsBase[instId];
  }
  return instId;
}

export function setInstFocusMeta(
  ctx: number,
  instId: number,
  lensTag: number,
  elemIdx: number = -1
): void {
  const s = SESSIONS[ctx];
  s.instLensTag[instId] = lensTag;
  s.instElemIdx[instId] = elemIdx;
}

export function rootCompInstance(ctx: number, compId: number): number {
  return SESSIONS[ctx].compRootInst[compId];
}

export function childCompInstance(ctx: number, parentSlot: number): number {
  return SESSIONS[ctx].nodeSlots[parentSlot] - 1;
}

export function instNodeBase(ctx: number, instId: number): number {
  return SESSIONS[ctx].instNb[instId];
}

export function instNumBase(ctx: number, instId: number): number {
  return SESSIONS[ctx].instQb[instId];
}

export function instStrBase(ctx: number, instId: number): number {
  return SESSIONS[ctx].instSb[instId];
}

export function instCapBase(ctx: number, instId: number): number {
  return SESSIONS[ctx].instCb[instId];
}

export function instShowBase(ctx: number, instId: number): number {
  return SESSIONS[ctx].instShBase[instId];
}

export function instListBase(ctx: number, instId: number): number {
  return SESSIONS[ctx].instLsBase[instId];
}

// ---------------------------------------------------------------------------
// Zero-closure static press binding + fallback closure binding
// ---------------------------------------------------------------------------

function ensurePressSlotCap(s: UiSession, slot: number): void {
  if (slot < s.pressNodeId.length) {
    return;
  }
  const nextCap = Math.max(slot + 64, s.pressNodeId.length * 2);
  s.pressNodeId = growInt32Array(s.pressNodeId, nextCap, 0);
  s.pressHandlerId = growInt32Array(s.pressHandlerId, nextCap, -1);
  s.pressInstId = growInt32Array(s.pressInstId, nextCap, -1);
  s.pressElemIdx = growInt32Array(s.pressElemIdx, nextCap, -1);
  s.pressCapBase = growInt32Array(s.pressCapBase, nextCap, 0);
}

export function bindStaticPress(
  ctx: number,
  nodeId: number,
  handlerId: number,
  instId: number = -1,
  elemIdx: number = -1,
  capBase: number = 0
): void {
  const s = SESSIONS[ctx];
  const slot = nodeId & 0xfffff;
  ensurePressSlotCap(s, slot);
  s.pressNodeId[slot] = nodeId;
  s.pressHandlerId[slot] = handlerId;
  s.pressInstId[slot] = instId;
  s.pressElemIdx[slot] = elemIdx;
  s.pressCapBase[slot] = capBase;
  if (slot < s.pressFallbackFn.length) {
    s.pressFallbackFn[slot] = undefined;
  }
}

export function bindSessionPressFn(
  ctx: number,
  nodeId: number,
  fn: (() => void) | undefined
): void {
  const s = SESSIONS[ctx];
  const slot = nodeId & 0xfffff;
  ensurePressSlotCap(s, slot);
  s.pressNodeId[slot] = fn !== undefined ? nodeId : 0;
  s.pressHandlerId[slot] = -1;
  while (s.pressFallbackFn.length <= slot) {
    s.pressFallbackFn.push(undefined);
  }
  s.pressFallbackFn[slot] = fn;
}

export function clearSessionPressSlot(ctx: number, nodeId: number): void {
  const s = SESSIONS[ctx];
  const slot = nodeId & 0xfffff;
  if (slot > 0 && slot < s.pressNodeId.length && s.pressNodeId[slot] === nodeId) {
    s.pressNodeId[slot] = 0;
    s.pressHandlerId[slot] = -1;
    s.pressInstId[slot] = -1;
    s.pressElemIdx[slot] = -1;
    s.pressCapBase[slot] = 0;
    if (slot < s.pressFallbackFn.length) {
      s.pressFallbackFn[slot] = undefined;
    }
  }
}

export function hasSessionPress(ctx: number, nodeId: number): boolean {
  const s = SESSIONS[ctx];
  const slot = nodeId & 0xfffff;
  if (slot <= 0 || slot >= s.pressNodeId.length || s.pressNodeId[slot] !== nodeId) {
    return false;
  }
  return (
    s.pressHandlerId[slot] >= 0 ||
    (slot < s.pressFallbackFn.length && s.pressFallbackFn[slot] !== undefined)
  );
}

export function triggerSessionPress(ctx: number, nodeId: number): boolean {
  const s = SESSIONS[ctx];
  const slot = nodeId & 0xfffff;
  if (slot <= 0 || slot >= s.pressNodeId.length || s.pressNodeId[slot] !== nodeId) {
    return false;
  }
  const hid = s.pressHandlerId[slot];
  if (hid >= 0) {
    STATIC_HANDLERS[hid](
      ctx,
      s.pressInstId[slot],
      s.pressElemIdx[slot],
      s.pressCapBase[slot]
    );
    return true;
  }
  if (slot < s.pressFallbackFn.length) {
    const fn = s.pressFallbackFn[slot];
    if (fn !== undefined) {
      fn();
      return true;
    }
  }
  return false;
}

// ---------------------------------------------------------------------------
// SlotBank Allocators & Dirty-Checked Host Writes
// ---------------------------------------------------------------------------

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

function clearSessionPressRange(s: UiSession, nodeBase: number, nodeCount: number): void {
  if (nodeBase < 0 || nodeCount <= 0) {
    return;
  }
  const end = nodeBase + nodeCount;
  for (let i = nodeBase; i < end && i < s.nodeSlots.length; i = i + 1) {
    const nodeId = s.nodeSlots[i];
    if (nodeId > 0) {
      const slot = nodeId & 0xfffff;
      if (slot > 0 && slot < s.pressNodeId.length && s.pressNodeId[slot] === nodeId) {
        s.pressNodeId[slot] = 0;
        s.pressHandlerId[slot] = -1;
        s.pressInstId[slot] = -1;
        s.pressElemIdx[slot] = -1;
        s.pressCapBase[slot] = 0;
        if (slot < s.pressFallbackFn.length) {
          s.pressFallbackFn[slot] = undefined;
        }
      }
      s.nodeSlots[i] = 0;
    }
  }
}

export function checkNumSlot(ctx: number, numSlot: number, value: number): boolean {
  const s = SESSIONS[ctx];
  const prev = s.numCache[numSlot];
  if (prev !== value && !(prev !== prev && value !== value)) {
    s.numCache[numSlot] = value;
    return true;
  }
  return false;
}

export function checkDepSlot(ctx: number, strSlot: number, dep: unknown): boolean {
  const s = SESSIONS[ctx];
  if (s.strCache[strSlot] !== dep) {
    s.strCache[strSlot] = dep;
    return true;
  }
  return false;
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
  if (prev !== value && !(prev !== prev && value !== value)) {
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
  if (prev !== styleId && !(prev !== prev && styleId !== styleId)) {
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

// ---------------------------------------------------------------------------
// Conditional `<Show>` Region (with optional `fallback` & `keepAlive`)
// ---------------------------------------------------------------------------

export function createShowRegion(
  ctx: number,
  parentId: number,
  beforeAnchorId: number,
  nodeCount: number,
  numCount: number,
  strCount: number,
  keepAlive: boolean,
  fbNodeCount: number = 0,
  fbNumCount: number = 0,
  fbStrCount: number = 0
): number {
  const s = SESSIONS[ctx];
  const showId = s.shows.length;
  return ensureShowRegionAt(
    ctx,
    showId,
    parentId,
    beforeAnchorId,
    nodeCount,
    numCount,
    strCount,
    keepAlive,
    -1,
    fbNodeCount,
    fbNumCount,
    fbStrCount
  );
}

export function ensureShowRegionAt(
  ctx: number,
  showId: number,
  parentId: number,
  beforeAnchorId: number,
  nodeCount: number,
  numCount: number,
  strCount: number,
  keepAlive: boolean,
  instId: number = -1,
  fbNodeCount: number = 0,
  fbNumCount: number = 0,
  fbStrCount: number = 0,
  shBase: number = -1,
  lsBase: number = -1,
  capBase: number = -1,
  listStart: number = 0,
  listCount: number = 0,
  fbListStart: number = 0,
  fbListCount: number = 0
): number {
  const s = SESSIONS[ctx];
  while (s.shows.length <= showId) {
    s.shows.push(makeEmptyShowRegion());
  }
  const anchorId = s.host.createNode(NODE_ANCHOR);
  s.host.insertBefore(parentId, anchorId, beforeAnchorId);
  const existing = s.shows[showId];
  if (
    existing.nodeBase >= 0 &&
    existing.nodeCount === nodeCount &&
    existing.numCount === numCount &&
    existing.strCount === strCount &&
    existing.fbNodeCount === fbNodeCount &&
    existing.fbNumCount === fbNumCount &&
    existing.fbStrCount === fbStrCount
  ) {
    if (existing.primaryRootId !== 0) {
      clearSessionPressRange(s, existing.nodeBase, existing.nodeCount);
      if (existing.activeBranch !== 1 && existing.keepAlive) {
        detachOwnedLists(s, existing, existing.listStart, existing.listCount, true);
        s.host.destroyNode(existing.primaryRootId);
      }
    }
    if (existing.fallbackRootId !== 0) {
      clearSessionPressRange(s, existing.fbNodeBase, existing.fbNodeCount);
      if (existing.activeBranch !== 2 && existing.keepAlive) {
        detachOwnedLists(s, existing, existing.fbListStart, existing.fbListCount, true);
        s.host.destroyNode(existing.fallbackRootId);
      }
    }
    existing.parentId = parentId;
    existing.anchorId = anchorId;
    existing.keepAlive = keepAlive;
    existing.activeBranch = 0;
    existing.hasCachedPrimary = false;
    existing.primaryRootId = 0;
    existing.hasCachedFallback = false;
    existing.fallbackRootId = 0;
    existing.instId = instId;
    existing.shBase = shBase;
    existing.lsBase = lsBase;
    existing.capBase = capBase;
    existing.listStart = listStart;
    existing.listCount = listCount;
    existing.fbListStart = fbListStart;
    existing.fbListCount = fbListCount;
    return showId;
  }
  s.shows[showId] = {
    parentId: parentId,
    anchorId: anchorId,
    keepAlive: keepAlive,
    activeBranch: 0,
    hasCachedPrimary: false,
    primaryRootId: 0,
    nodeBase: allocNodeSlots(ctx, nodeCount),
    nodeCount: nodeCount,
    numBase: allocNumSlots(ctx, numCount),
    numCount: numCount,
    strBase: allocStrSlots(ctx, strCount),
    strCount: strCount,
    hasCachedFallback: false,
    fallbackRootId: 0,
    fbNodeBase: fbNodeCount > 0 ? allocNodeSlots(ctx, fbNodeCount) : -1,
    fbNodeCount: fbNodeCount,
    fbNumBase: fbNumCount > 0 ? allocNumSlots(ctx, fbNumCount) : 0,
    fbNumCount: fbNumCount,
    fbStrBase: fbStrCount > 0 ? allocStrSlots(ctx, fbStrCount) : 0,
    fbStrCount: fbStrCount,
    instId: instId,
    shBase: shBase,
    lsBase: lsBase,
    capBase: capBase,
    listStart: listStart,
    listCount: listCount,
    fbListStart: fbListStart,
    fbListCount: fbListCount,
  };
  return showId;
}

function detachOwnedLists(
  s: UiSession,
  reg: ShowRegion,
  startOff: number,
  count: number,
  forceDestroy: boolean = false
): void {
  if (count <= 0 || reg.lsBase < 0) {
    return;
  }
  for (let i = 0; i < count; i = i + 1) {
    const listId = reg.lsBase + startOff + i;
    if (listId < 0 || listId >= s.lists.length) {
      continue;
    }
    const list = s.lists[listId];
    if (list.capacity <= 0) {
      continue;
    }
    if (reg.keepAlive && !forceDestroy) {
      if (list.parentId === reg.parentId) {
        for (let j = 0; j < list.curLen; j = j + 1) {
          const root = list.rowRootNode[list.curRows[j]];
          if (root !== 0) {
            s.host.removeNode(list.parentId, root);
          }
        }
      }
    } else {
      for (let r = 0; r < list.rowHighWater; r = r + 1) {
        const root = list.rowRootNode[r];
        if (root !== 0) {
          clearSessionPressRange(s, list.rowNodeBase[r], list.nodesPerRow);
          s.host.destroyNode(root);
          list.rowRootNode[r] = 0;
        }
      }
      list.curLen = 0;
      list.freeTop = list.rowHighWater;
      for (let r = 0; r < list.rowHighWater; r = r + 1) {
        list.freeRows[r] = list.rowHighWater - 1 - r;
      }
    }
  }
}

function reattachOwnedLists(s: UiSession, reg: ShowRegion, startOff: number, count: number): void {
  if (count <= 0 || reg.lsBase < 0) {
    return;
  }
  for (let i = 0; i < count; i = i + 1) {
    const listId = reg.lsBase + startOff + i;
    if (listId < 0 || listId >= s.lists.length) {
      continue;
    }
    const list = s.lists[listId];
    if (list.capacity > 0 && list.parentId === reg.parentId) {
      for (let j = 0; j < list.curLen; j = j + 1) {
        const root = list.rowRootNode[list.curRows[j]];
        if (root !== 0) {
          s.host.insertBefore(list.parentId, root, list.anchorId);
        }
      }
    }
  }
}

function detachShowBranch(s: UiSession, reg: ShowRegion, branch: number): void {
  if (branch === 1) {
    detachOwnedLists(s, reg, reg.listStart, reg.listCount);
    if (reg.primaryRootId !== 0) {
      if (reg.keepAlive) {
        s.host.removeNode(reg.parentId, reg.primaryRootId);
      } else {
        clearSessionPressRange(s, reg.nodeBase, reg.nodeCount);
        s.host.destroyNode(reg.primaryRootId);
        reg.primaryRootId = 0;
        reg.hasCachedPrimary = false;
      }
    } else if (!reg.keepAlive) {
      reg.hasCachedPrimary = false;
    }
  } else if (branch === 2) {
    detachOwnedLists(s, reg, reg.fbListStart, reg.fbListCount);
    if (reg.fallbackRootId !== 0) {
      if (reg.keepAlive) {
        s.host.removeNode(reg.parentId, reg.fallbackRootId);
      } else {
        clearSessionPressRange(s, reg.fbNodeBase, reg.fbNodeCount);
        s.host.destroyNode(reg.fallbackRootId);
        reg.fallbackRootId = 0;
        reg.hasCachedFallback = false;
      }
    } else if (!reg.keepAlive) {
      reg.hasCachedFallback = false;
    }
  }
}

export function hideShowRegion(ctx: number, showId: number): void {
  const s = SESSIONS[ctx];
  const reg = s.shows[showId];
  if (reg.activeBranch !== 0) {
    detachShowBranch(s, reg, reg.activeBranch);
    reg.activeBranch = 0;
  }
}

export function syncShowRegion(
  ctx: number,
  showId: number,
  when: boolean,
  mountPrimary: (
    ctx: number,
    parentId: number,
    anchorId: number,
    nodeBase: number,
    numBase: number,
    strBase: number,
    instId: number,
    shBase?: number,
    lsBase?: number,
    capBase?: number
  ) => number,
  mountFallback?: (
    ctx: number,
    parentId: number,
    anchorId: number,
    nodeBase: number,
    numBase: number,
    strBase: number,
    instId: number,
    shBase?: number,
    lsBase?: number,
    capBase?: number
  ) => number
): number {
  const s = SESSIONS[ctx];
  const reg = s.shows[showId];
  if (when) {
    if (reg.activeBranch !== 1) {
      if (reg.activeBranch === 2) {
        detachShowBranch(s, reg, 2);
      }
      if (reg.keepAlive && reg.hasCachedPrimary) {
        if (reg.primaryRootId !== 0) {
          s.host.insertBefore(reg.parentId, reg.primaryRootId, reg.anchorId);
        }
        reattachOwnedLists(s, reg, reg.listStart, reg.listCount);
      } else {
        resetSlotCaches(ctx, reg.numBase, reg.numCount, reg.strBase, reg.strCount);
        reg.primaryRootId = mountPrimary(
          ctx,
          reg.parentId,
          reg.anchorId,
          reg.nodeBase,
          reg.numBase,
          reg.strBase,
          reg.instId,
          reg.shBase,
          reg.lsBase,
          reg.capBase
        );
        reg.hasCachedPrimary = true;
      }
      reg.activeBranch = 1;
    }
    return 1;
  }

  if (mountFallback !== undefined) {
    if (reg.activeBranch !== 2) {
      if (reg.activeBranch === 1) {
        detachShowBranch(s, reg, 1);
      }
      if (reg.keepAlive && reg.hasCachedFallback) {
        if (reg.fallbackRootId !== 0) {
          s.host.insertBefore(reg.parentId, reg.fallbackRootId, reg.anchorId);
        }
        reattachOwnedLists(s, reg, reg.fbListStart, reg.fbListCount);
      } else {
        resetSlotCaches(ctx, reg.fbNumBase, reg.fbNumCount, reg.fbStrBase, reg.fbStrCount);
        reg.fallbackRootId = mountFallback(
          ctx,
          reg.parentId,
          reg.anchorId,
          reg.fbNodeBase,
          reg.fbNumBase,
          reg.fbStrBase,
          reg.instId,
          reg.shBase,
          reg.lsBase,
          reg.capBase
        );
        reg.hasCachedFallback = true;
      }
      reg.activeBranch = 2;
    }
    return 2;
  }

  if (reg.activeBranch !== 0) {
    detachShowBranch(s, reg, reg.activeBranch);
    reg.activeBranch = 0;
  }
  return 0;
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

export function showFallbackNodeBase(ctx: number, showId: number): number {
  return SESSIONS[ctx].shows[showId].fbNodeBase;
}

export function showFallbackNumBase(ctx: number, showId: number): number {
  return SESSIONS[ctx].shows[showId].fbNumBase;
}

export function showFallbackStrBase(ctx: number, showId: number): number {
  return SESSIONS[ctx].shows[showId].fbStrBase;
}

// ---------------------------------------------------------------------------
// Dynamic Keyed `<For>` & Indexed `<Index>` Regions (LIS + Row Pool + Row CaptureBank)
// ---------------------------------------------------------------------------

export function createKeyedListRegion(
  ctx: number,
  parentId: number,
  beforeAnchorId: number,
  maxRows: number,
  nodesPerRow: number,
  numsPerRow: number,
  strsPerRow: number,
  poolNodes: boolean,
  capsPerRow: number = 0,
  showsPerRow: number = 0,
  listsPerRow: number = 0,
  ownerInst: number = -1
): number {
  const s = SESSIONS[ctx];
  const listId = s.lists.length;
  return ensureKeyedListRegionAt(
    ctx,
    listId,
    parentId,
    beforeAnchorId,
    maxRows,
    nodesPerRow,
    numsPerRow,
    strsPerRow,
    poolNodes,
    capsPerRow,
    showsPerRow,
    listsPerRow,
    ownerInst
  );
}

export function ensureKeyedListRegionAt(
  ctx: number,
  listId: number,
  parentId: number,
  beforeAnchorId: number,
  maxRows: number,
  nodesPerRow: number,
  numsPerRow: number,
  strsPerRow: number,
  poolNodes: boolean,
  capsPerRow: number = 0,
  showsPerRow: number = 0,
  listsPerRow: number = 0,
  ownerInst: number = -1
): number {
  const s = SESSIONS[ctx];
  while (s.lists.length <= listId) {
    s.lists.push(makeEmptyKeyedListRegion());
  }
  const anchorId = s.host.createNode(NODE_ANCHOR);
  s.host.insertBefore(parentId, anchorId, beforeAnchorId);
  const existing = s.lists[listId];
  if (
    existing.capacity > 0 &&
    existing.nodesPerRow === nodesPerRow &&
    existing.numsPerRow === numsPerRow &&
    existing.strsPerRow === strsPerRow &&
    existing.capsPerRow === capsPerRow &&
    existing.showsPerRow === showsPerRow &&
    existing.listsPerRow === listsPerRow
  ) {
    existing.parentId = parentId;
    existing.anchorId = anchorId;
    existing.poolNodes = poolNodes;
    existing.ownerInst = ownerInst;
    existing.curLen = 0;
    existing.freeTop = existing.rowHighWater;
    for (let r = 0; r < existing.rowHighWater; r = r + 1) {
      if (existing.rowRootNode[r] !== 0) {
        clearSessionPressRange(s, existing.rowNodeBase[r], existing.nodesPerRow);
        s.host.destroyNode(existing.rowRootNode[r]);
      }
      existing.rowRootNode[r] = 0;
      existing.freeRows[r] = existing.rowHighWater - 1 - r;
    }
    return listId;
  }
  const cap = maxRows > 4 ? maxRows : 4;
  s.lists[listId] = {
    parentId: parentId,
    anchorId: anchorId,
    poolNodes: poolNodes,
    nodesPerRow: nodesPerRow,
    numsPerRow: numsPerRow,
    strsPerRow: strsPerRow,
    capsPerRow: capsPerRow,
    showsPerRow: showsPerRow,
    listsPerRow: listsPerRow,
    ownerInst: ownerInst,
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
    rowCapBase: new Int32Array(cap),
    rowShowBase: new Int32Array(cap),
    rowListBase: new Int32Array(cap),
    freeRows: new Int32Array(cap),
    freeTop: 0,
    rowHighWater: 0,
  };
  return listId;
}

function ensureListCapacity(list: KeyedListRegion, needed: number): void {
  if (needed <= list.capacity) {
    return;
  }
  const nextCap = Math.max(needed, list.capacity * 2);
  list.curKeys = growInt32Array(list.curKeys, nextCap);
  list.curRows = growInt32Array(list.curRows, nextCap);
  list.nextKeys = growInt32Array(list.nextKeys, nextCap);
  list.nextRows = growInt32Array(list.nextRows, nextCap);
  list.matchedOldPos = growInt32Array(list.matchedOldPos, nextCap);
  list.oldConsumed = growUint8Array(list.oldConsumed, nextCap);
  list.lisTails = growInt32Array(list.lisTails, nextCap);
  list.lisPred = growInt32Array(list.lisPred, nextCap);
  list.lisKeep = growUint8Array(list.lisKeep, nextCap);
  list.rowRootNode = growInt32Array(list.rowRootNode, nextCap);
  list.rowNodeBase = growInt32Array(list.rowNodeBase, nextCap);
  list.rowNumBase = growInt32Array(list.rowNumBase, nextCap);
  list.rowStrBase = growInt32Array(list.rowStrBase, nextCap);
  list.rowCapBase = growInt32Array(list.rowCapBase, nextCap);
  list.rowShowBase = growInt32Array(list.rowShowBase, nextCap);
  list.rowListBase = growInt32Array(list.rowListBase, nextCap);
  list.freeRows = growInt32Array(list.freeRows, nextCap);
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
    strBase: number,
    capBase: number,
    shBase?: number,
    lsBase?: number,
    ownerInst?: number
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
      list.rowStrBase[row],
      list.rowCapBase[row],
      list.rowShowBase[row],
      list.rowListBase[row],
      list.ownerInst
    );
    return row;
  }

  ensureListCapacity(list, list.rowHighWater + 1);
  row = list.rowHighWater;
  list.rowHighWater = row + 1;
  const nb = allocNodeSlots(ctx, list.nodesPerRow);
  const qb = allocNumSlots(ctx, list.numsPerRow);
  const sb = allocStrSlots(ctx, list.strsPerRow);
  const cb = list.capsPerRow > 0 ? allocCaptureSlots(ctx, list.capsPerRow) : 0;
  let shb = 0;
  if (list.showsPerRow > 0) {
    shb = s.shows.length;
    for (let k = 0; k < list.showsPerRow; k = k + 1) {
      s.shows.push(makeEmptyShowRegion());
    }
  }
  let lsb = 0;
  if (list.listsPerRow > 0) {
    lsb = s.lists.length;
    for (let k = 0; k < list.listsPerRow; k = k + 1) {
      s.lists.push(makeEmptyKeyedListRegion());
    }
  }
  list.rowNodeBase[row] = nb;
  list.rowNumBase[row] = qb;
  list.rowStrBase[row] = sb;
  list.rowCapBase[row] = cb;
  list.rowShowBase[row] = shb;
  list.rowListBase[row] = lsb;
  list.rowRootNode[row] = mountRow(
    ctx,
    list.parentId,
    anchorId,
    nb,
    qb,
    sb,
    cb,
    shb,
    lsb,
    list.ownerInst
  );
  return row;
}

function releaseRowSlot(ctx: number, list: KeyedListRegion, row: number): void {
  const s = SESSIONS[ctx];
  const root = list.rowRootNode[row];
  if (root !== 0) {
    if (list.poolNodes) {
      s.host.removeNode(list.parentId, root);
    } else {
      clearSessionPressRange(s, list.rowNodeBase[row], list.nodesPerRow);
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
  items: readonly T[],
  getKey: (item: T, index: number) => number,
  mountRow: (
    ctx: number,
    parentId: number,
    anchorId: number,
    nodeBase: number,
    numBase: number,
    strBase: number,
    capBase: number,
    shBase?: number,
    lsBase?: number,
    ownerInst?: number
  ) => number,
  patchRow: (
    item: T,
    ctx: number,
    nodeBase: number,
    numBase: number,
    strBase: number,
    index: number,
    capBase: number,
    shBase?: number,
    lsBase?: number,
    ownerInst?: number
  ) => void
): void {
  const s = SESSIONS[ctx];
  const list = s.lists[listId];
  const oldLen = list.curLen;
  const newLen = items.length;
  ensureListCapacity(list, newLen);

  // Fast path when length and keys match: skip structural diff/LIS and run SlotBank row patches
  // without retaining `items`, keeping Perceus linear arrays at `rc == 1`!
  if (oldLen === newLen) {
    let keysMatch: boolean = true;
    for (let i = 0; i < newLen; i = i + 1) {
      const k = getKey(items[i], i) | 0;
      list.nextKeys[i] = k;
      if (k !== list.curKeys[i]) {
        keysMatch = false;
        for (let j = i + 1; j < newLen; j = j + 1) {
          list.nextKeys[j] = getKey(items[j], j) | 0;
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
          i,
          list.rowCapBase[row],
          list.rowShowBase[row],
          list.rowListBase[row],
          list.ownerInst
        );
      }
      return;
    }
  } else {
    for (let i = 0; i < newLen; i = i + 1) {
      list.nextKeys[i] = getKey(items[i], i) | 0;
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
      i,
      list.rowCapBase[row],
      list.rowShowBase[row],
      list.rowListBase[row],
      list.ownerInst
    );
  }
  list.curLen = newLen;
}

export function reconcileIndexedList<T>(
  ctx: number,
  listId: number,
  items: ArrayLike<T>,
  mountRow: (
    ctx: number,
    parentId: number,
    anchorId: number,
    nodeBase: number,
    numBase: number,
    strBase: number,
    capBase: number,
    shBase?: number,
    lsBase?: number,
    ownerInst?: number
  ) => number,
  patchRow: (
    item: T,
    ctx: number,
    nodeBase: number,
    numBase: number,
    strBase: number,
    index: number,
    capBase: number,
    shBase?: number,
    lsBase?: number,
    ownerInst?: number
  ) => void
): void {
  const s = SESSIONS[ctx];
  const list = s.lists[listId];
  const oldLen = list.curLen;
  const newLen = items.length;
  ensureListCapacity(list, newLen);

  if (newLen > oldLen) {
    for (let i = oldLen; i < newLen; i = i + 1) {
      list.curRows[i] = acquireRowSlot(ctx, list, list.anchorId, mountRow);
    }
  } else if (newLen < oldLen) {
    for (let i = newLen; i < oldLen; i = i + 1) {
      releaseRowSlot(ctx, list, list.curRows[i]);
    }
  }
  list.curLen = newLen;

  for (let i = 0; i < newLen; i = i + 1) {
    const row = list.curRows[i];
    patchRow(
      items[i],
      ctx,
      list.rowNodeBase[row],
      list.rowNumBase[row],
      list.rowStrBase[row],
      i,
      list.rowCapBase[row],
      list.rowShowBase[row],
      list.rowListBase[row],
      list.ownerInst
    );
  }
}

// ---------------------------------------------------------------------------
// Host-Agnostic Composable FBIP Elm Driver (`mountElmApp`)
// ---------------------------------------------------------------------------

export interface ElmAppSpec<S> {
  init: () => S;
  view: (state: Focus<S>, ctx?: number) => void;
  subscriptions?: (state: Focus<S>, sub: SubBuilder) => void;
  step?: (state: S, ctx: number) => S;
  host: RenderHost;
  maxNodes?: number;
  maxNums?: number;
  maxStrs?: number;
}

export interface MountedElmApp<S> {
  readonly ctx: number;
  peekState: () => S;
  replaceState: (next: S) => void;
  tick: (nowMs: number) => boolean;
  press: (nodeId: number) => boolean;
  key: (combo: string, event?: KeyEventKind) => boolean;
  flush: (nowMs?: number) => boolean;
  dispose: () => void;
}

export function mountElmApp<S>(spec: ElmAppSpec<S>): MountedElmApp<S> {
  const ctx = createUiSession(
    spec.host,
    spec.maxNodes ? spec.maxNodes : 256,
    spec.maxNums ? spec.maxNums : 512,
    spec.maxStrs ? spec.maxStrs : 128
  );
  const s = SESSIONS[ctx];
  let current: S = spec.init();
  let lastNowMs: number = 0;

  mountView(spec.view, ctx, ROOT_NODE_ID, 0);
  reconcileSubs(s.subMgr, current, 0, spec.subscriptions);
  markAllPathsDirty(ctx);
  beginRender(ctx);
  spec.view(current as unknown as Focus<S>, ctx);
  clearDirtyPaths(ctx);
  flushSessionFx(ctx);
  commitUiSession(ctx);

  function drainAndRender(nowMs: number): boolean {
    if (!s.alive) {
      return false;
    }
    lastNowMs = nowMs;
    const prevCtx = ACTIVE_CTX;
    ACTIVE_CTX = ctx;
    try {
      let ranTx = false;
      let guard = 0;
      while (s.alive && s.txCount > 0 && guard < 16) {
        if (spec.step) {
          try {
            current = spec.step(current, ctx);
          } catch (e) {
            clearQueuedTxs(ctx);
            throw e;
          }
        } else {
          clearQueuedTxs(ctx);
        }
        ranTx = true;
        if (!s.alive) {
          return true;
        }
        reconcileSubs(s.subMgr, current, nowMs, spec.subscriptions);
        flushSessionFx(ctx);
        guard = guard + 1;
      }
      if (s.alive && (ranTx || hasAnyDirtyWork(ctx))) {
        ACTIVE_CTX = ctx;
        spec.view(current as unknown as Focus<S>, ctx);
        clearDirtyPaths(ctx);
        commitUiSession(ctx);
        return true;
      }
      return false;
    } finally {
      ACTIVE_CTX = prevCtx;
    }
  }

  return {
    ctx: ctx,
    peekState(): S {
      return current;
    },
    replaceState(next: S): void {
      if (!s.alive) {
        return;
      }
      current = next;
      reconcileSubs(s.subMgr, current, lastNowMs, spec.subscriptions);
      markAllPathsDirty(ctx);
      drainAndRender(lastNowMs);
    },
    tick(nowMs: number): boolean {
      if (!s.alive) {
        return false;
      }
      lastNowMs = nowMs;
      const hasTimer = nowMs >= s.subMgr.nextDueMs;
      const hasFrame = s.subMgr.frameList.length > 0;
      if (!hasTimer && !hasFrame && s.txCount === 0 && !hasAnyDirtyWork(ctx)) {
        // 100% Idle: 0 subscription polling, 0 view calls!
        s.subMgr.lastTickMs = nowMs;
        s.subMgr.nowMs = nowMs;
        return false;
      }
      const prevCtx = ACTIVE_CTX;
      ACTIVE_CTX = ctx;
      try {
        if (hasTimer || hasFrame) {
          stepSubTimersAndFrames(s.subMgr, nowMs);
        } else {
          s.subMgr.lastTickMs = nowMs;
          s.subMgr.nowMs = nowMs;
        }
        return drainAndRender(nowMs);
      } finally {
        ACTIVE_CTX = prevCtx;
      }
    },
    press(nodeId: number): boolean {
      if (!s.alive) {
        return false;
      }
      const prevCtx = ACTIVE_CTX;
      ACTIVE_CTX = ctx;
      try {
        const ok = triggerSessionPress(ctx, nodeId);
        if (ok) {
          drainAndRender(lastNowMs);
        }
        return ok;
      } finally {
        ACTIVE_CTX = prevCtx;
      }
    },
    key(combo: string, event: KeyEventKind = "click"): boolean {
      if (!s.alive) {
        return false;
      }
      const prevCtx = ACTIVE_CTX;
      ACTIVE_CTX = ctx;
      try {
        const ok = dispatchSubKey(s.subMgr, combo, event);
        if (ok) {
          drainAndRender(lastNowMs);
        }
        return ok;
      } finally {
        ACTIVE_CTX = prevCtx;
      }
    },
    flush(nowMs: number = lastNowMs): boolean {
      if (!s.alive) {
        return false;
      }
      return drainAndRender(nowMs);
    },
    dispose(): void {
      if (!s.alive) {
        return;
      }
      disposeUiSession(ctx);
    },
  };
}
