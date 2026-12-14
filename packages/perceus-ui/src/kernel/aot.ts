/**
 * Perceus-UI v1 Lightweight AOT Runtime Kernel (`__pui_bootAot`, `__pui_boot`, `__pui_defineAppAot`,
 * `__pui_txAot0`, `__pui_txAot`).
 *
 * Isolates the compiled Protocol v1 driver from the Reference VNode/Proxy runtime (`runtime.ts`)
 * and decouples optional subsystems (`input.ts`, `ports.ts`, `codecs.ts`, `node_tree.ts`, `cmd_buf.ts`)
 * so non-interactive / port-free AOT `.oxc` images pay zero bytecode or cold-start cost for them
 * while preserving `packages/perceus-ui/src/**` as the single TypeScript source of truth (`D15`).
 */

import type {
  AppConfig,
  AppDefinition,
  ErrorInfo,
  Fx,
  PuiMountedApp,
  Tx,
  TxTarget,
  UnwrapDraft,
} from "../types";
import {
  LENS_PATH_SYMBOL,
  NODE_VIEW,
  PRE_FLAG_STEP,
  PRE_FLAG_VIEW,
  ROOT_NODE_ID,
  __pui_assertPlainDataOrBasic,
  __pui_bootHooks,
  __pui_runKernelResetHooks,
  fnv1a32,
} from "./constants";
import {
  __pui_COST,
  __pui_commitFrameCost,
  __pui_createNodeOnly,
  __pui_insert,
  __pui_prop,
  __pui_recordMessages,
  __pui_resetFrameCost,
  __pui_resetHostOpState,
  __pui_setOpEncoding,
} from "./host_ops";
import { __pui_resetRegions, __pui_setDuplicateKeyCheck } from "./lists";
import {
  type LensPath,
  __pui_Q_COUNT,
  __pui_beginAotMessage,
  __pui_clearDevMessages,
  __pui_commitAotMessage,
  __pui_compactQueueIfEmpty,
  __pui_configureQueue,
  __pui_dispatch,
  __pui_enqueue0,
  __pui_getDevMessages,
  __pui_popMessage,
  __pui_pushArgBool,
  __pui_pushArgNum,
  __pui_pushArgStr,
  __pui_queueSize,
  __pui_registerTxName,
  __pui_resetQueue,
  __pui_setDevMessageLog,
  __pui_setQueueLogTick,
  __pui_setQueueOverflowHandler,
} from "./queue";
import {
  __pui_LOCAL_DIRTY_STATE,
  __pui_consumeGlobalLocalDirty,
  __pui_deferHasPending,
  __pui_hasGlobalLocalDirty,
  __pui_resetSlots,
  __pui_runPendingDefersInPre,
} from "./slots";
import {
  __pui_ACTIVE_FRAME_SUBS,
  __pui_TIMER_HEAP_SIZE,
  __pui_fireDueTimersAndFrameSubs,
  __pui_installTimerGlobals,
  __pui_nextSubWakeMs,
  __pui_resetTimersAndSubs,
  __pui_setSubClockMs,
  __pui_subBegin,
  __pui_subEnd,
} from "./timers_subs";

// ---------------------------------------------------------------------------
// Shared Execution Phase, Transaction Registry & Kernel Session State
// ---------------------------------------------------------------------------

export type KernelPhase = "idle" | "dispatch" | "step" | "view" | "subs";

export let currentPhase: KernelPhase = "idle";
let nextTxId = 1;
let kernelNeedsReset = false;
export const __pui_txRegistry = new Map<number, Tx<any, any>>();
let referenceResetHook: (() => void) | null = null;

export function __pui_getPhase(): KernelPhase {
  return currentPhase;
}

export function __pui_setPhase(phase: KernelPhase): KernelPhase {
  const prev = currentPhase;
  currentPhase = phase;
  return prev;
}

export function __pui_allocTxId(): number {
  return nextTxId++;
}

export function __pui_withDispatchPhase<R>(fn: () => R): R {
  const prev = currentPhase;
  currentPhase = "dispatch";
  try {
    return fn();
  } finally {
    currentPhase = prev;
  }
}

export function __pui_registerReferenceResetHook(hook: () => void): void {
  referenceResetHook = hook;
}

export interface KernelSessionBase<M = any> {
  overlayRootNode: number;
  onError?: (error: Error, info: ErrorInfo) => void;
  rollbackFx?: () => void;
  lastCheckpointText: string;
  lastWorkspaceSnap: number[][];
  currentTick: number;
  checkpointRequested: boolean;
  appConfig?: AppConfig<M>;
}

export const __pui_session: KernelSessionBase = {
  overlayRootNode: 0,
  onError: undefined,
  rollbackFx: undefined,
  lastCheckpointText: "",
  lastWorkspaceSnap: [],
  currentTick: 0,
  checkpointRequested: false,
  appConfig: undefined,
};

export function __pui_getOverlayRoot(): number {
  if (__pui_session.overlayRootNode > 0) return __pui_session.overlayRootNode;
  const id = __pui_createNodeOnly(NODE_VIEW);
  // PocketJS PROP IDs: posType=24, insetT=25, insetR=26, insetB=27, insetL=28, zIndex=31, hitPass=32
  __pui_prop(id, 24, 1);
  __pui_prop(id, 25, 0);
  __pui_prop(id, 28, 0);
  __pui_prop(id, 26, 0);
  __pui_prop(id, 27, 0);
  __pui_prop(id, 31, 1000);
  __pui_prop(id, 32, 1);
  __pui_insert(ROOT_NODE_ID, id, 0);
  __pui_bootHooks.setNodeParent?.(id, ROOT_NODE_ID);
  __pui_session.overlayRootNode = id;
  return id;
}

export function __pui_resolveTextureHandle(src: string | number): number {
  if (typeof src === "number") return src;
  if (!src) return -1;
  const custom = globalThis.ui?.__pui_textures?.[src];
  if (custom !== undefined) return custom;
  return (fnv1a32(src) & 0x7fff) + 1;
}

export function __pui_resetAllKernelState(): void {
  kernelNeedsReset = true;
  referenceResetHook?.();
  __pui_session.overlayRootNode = 0;
  __pui_session.lastCheckpointText = "";
  __pui_session.lastWorkspaceSnap = [];
  __pui_session.currentTick = 0;
  __pui_session.checkpointRequested = false;

  __pui_resetQueue();
  __pui_resetTimersAndSubs();
  __pui_runKernelResetHooks();
  __pui_resetRegions();
  __pui_resetSlots();
  const host = globalThis.ui as (typeof globalThis.ui & { __pui_testHarness?: boolean }) | undefined;
  if (host && (host.__pui_testHarness || referenceResetHook !== null || __pui_bootHooks.installHostDriver !== undefined)) {
    __pui_bootHooks.installHostDriver?.(__pui_withDispatchPhase);
  }
  __pui_resetHostOpState();
  currentPhase = "idle";
}

export function __pui_notifyRecoverError(message: string, view?: boolean): void {
  if (!view) __pui_session.rollbackFx?.();
  __pui_session.onError?.(new Error(message), { phase: view ? "view" : "step", recovered: !view });
}

export function __pui_setCompiledTxId(txFn: unknown, id: number, name?: string): void {
  if ((typeof txFn === "function" || (txFn !== null && typeof txFn === "object")) && id >= 0) {
    (txFn as { __puiTxId?: number }).__puiTxId = id;
    if (name) {
      __pui_registerTxName(id, name);
    }
  }
}

export function __pui_getRegisteredTx(txId: number): Tx<any, any> | undefined {
  return __pui_txRegistry.get(txId);
}

function drainDevtoolsJson(): string {
  const raw = __pui_getDevMessages();
  const messages = new Array(raw.length);
  for (let i = 0; i < raw.length; i++) {
    const m = raw[i]!;
    let path = "$";
    for (let j = 0; j < m.lens.length; j++) {
      const s = m.lens[j]!;
      path += s.kind === "field" ? "." + s.prop : s.kind === "index" ? "[" + s.index + "]" : "[key=" + s.key + "]";
    }
    messages[i] = {
      seq: m.seq,
      tick: m.tick,
      tx: m.txName,
      path,
      args: m.args,
      dirtyBits: m.dirtyBits ?? "0x0",
    };
  }
  __pui_clearDevMessages();
  const c = __pui_COST;
  return JSON.stringify({
    frameCost: {
      messages: c[0]!,
      bindingsEvaluated: c[1]!,
      hostOps: c[2]!,
      nodesCreated: c[3]!,
      nodesDestroyed: c[4]!,
      droppedRowMessages: c[5]!,
    },
    messages,
  });
}

// ---------------------------------------------------------------------------
// Lightweight AOT `defineApp` / `tx` / `__pui_bootAot` / `__pui_boot`
// ---------------------------------------------------------------------------

export function __pui_defineAppAot<M>(config: AppConfig<M>): AppDefinition<M> {
  const schemaHash =
    (globalThis as { __pui_compiled_schema?: string }).__pui_compiled_schema ?? "v1";
  const appDef: AppDefinition<M> = {
    __puiApp: true as const,
    config,
    schemaHash,
  };
  __pui_session.appConfig = config as AppConfig<any>;
  return appDef;
}

/**
 * Ultra-lean AOT callable wrapper for 0-extra-argument root transactions (`(m: Draft<M>) => void`).
 * Pulls in zero `writeFlatArg` / `readFlatArg` / `__pui_dispatch` code.
 */
export function __pui_txAot0(body?: { readonly name?: string }): Tx<any, []> {
  let assignedTxId = nextTxId++;
  const txName = body?.name || `tx_${assignedTxId}`;

  const callable = function (): void {
    if (currentPhase === "view" || currentPhase === "subs") {
      throw new Error(
        `PUI402: Transaction "${txName}" cannot be dispatched synchronously inside a view or subscription body`,
      );
    }
    __pui_enqueue0(assignedTxId);
  } as unknown as Tx<any, []>;

  Object.defineProperty(callable, "__puiTxId", {
    get: () => assignedTxId,
    set: (id: number) => {
      assignedTxId = id;
      __pui_txRegistry.set(id, callable);
    },
    enumerable: false,
  });
  __pui_txRegistry.set(assignedTxId, callable);
  return callable;
}

export function __pui_txAot<D, Rest extends unknown[]>(
  body: (draft: D, ...rest: Rest) => void,
): Tx<UnwrapDraft<D>, Rest extends [...infer Init, Fx] ? Init : Rest> {
  type S = UnwrapDraft<D>;
  type CallerArgs = Rest extends [...infer Init, Fx] ? Init : Rest;
  let assignedTxId = nextTxId++;
  const txName = body.name || `tx_${assignedTxId}`;
  __pui_registerTxName(assignedTxId, txName);

  const callable = function (target: TxTarget<S>): void {
    if (currentPhase === "view" || currentPhase === "subs") {
      throw new Error(
        `PUI402: Transaction "${txName}" cannot be dispatched synchronously inside a view or subscription body`,
      );
    }
    const argLen = arguments.length;
    const hasProxyLens =
      target !== null &&
      target !== undefined &&
      typeof target === "object" &&
      Boolean((target as any)[LENS_PATH_SYMBOL]);
    if (!hasProxyLens) {
      if (argLen <= 1) {
        __pui_enqueue0(assignedTxId);
        return;
      }
      let allPrim = true;
      for (let i = 1; i < argLen; i++) {
        const t = typeof arguments[i];
        if (t !== "number" && t !== "boolean" && t !== "string") {
          allPrim = false;
          break;
        }
      }
      if (allPrim) {
        const start = __pui_beginAotMessage();
        for (let i = 1; i < argLen; i++) {
          const v = arguments[i];
          const t = typeof v;
          if (t === "number") __pui_pushArgNum(v);
          else if (t === "boolean") __pui_pushArgBool(v);
          else __pui_pushArgStr(v);
        }
        __pui_commitAotMessage(assignedTxId, 0, 0, "", start, argLen - 1);
        return;
      }
    }
    const args: unknown[] = [];
    for (let i = 1; i < argLen; i++) {
      args.push(arguments[i]);
    }
    const lens: LensPath = hasProxyLens ? ((target as any)[LENS_PATH_SYMBOL] as LensPath) : [];
    __pui_dispatch(assignedTxId, lens, args);
  } as unknown as Tx<S, CallerArgs>;

  Object.defineProperties(callable, {
    __puiTxId: {
      get: () => assignedTxId,
      set: (id: number) => {
        assignedTxId = id;
        __pui_registerTxName(id, txName);
        __pui_txRegistry.set(id, callable);
      },
      enumerable: false,
    },
    __puiTxName: { value: txName, enumerable: false, writable: false },
    __puiHasFx: { value: body.length >= 2, enumerable: false, writable: false },
  });
  __pui_txRegistry.set(assignedTxId, callable);
  return callable;
}

export interface AotCompiledBootSpec<M> {
  readonly schema: string;
  readonly init: () => M;
  readonly compiledStep: (model: M, limit?: number) => M;
  readonly compiledView: (model: M) => void;
  readonly compiledCheckpoint: (model: M) => void;
  readonly onRecover: (message: string) => M;
  readonly encode: (model: M) => string;
  readonly decode: (text: string) => M;
  readonly opEncoding?: "direct" | "buffer";
  readonly flushOps?: () => void;
  readonly queueCapacity?: number;
  readonly eventDispatcher?: (
    handlerId: number,
    instId: number,
    eventMask: number,
    arg0?: unknown,
    arg1?: unknown,
  ) => void;
}

export interface AotBootSpec<M> {
  readonly schema: string;
  readonly init: () => M;
  readonly step?: (
    model: M,
    txId: number,
    lens: LensPath,
    argStart: number,
    argCount: number,
  ) => M;
  readonly compiledStep?: (model: M, limit?: number) => M;
  readonly mount?: (model: M) => void;
  readonly patch?: (model: M) => void;
  readonly compiledView?: (model: M) => void;
  readonly compiledCheckpoint?: (model: M) => void;
  readonly onRecover?: (message: string) => M;
  readonly subscriptions?: (model: M) => void;
  readonly encode?: (model: M) => string;
  readonly decode?: (text: string) => M;
  readonly onError?: (error: Error, info: ErrorInfo) => void;
  readonly opEncoding?: "direct" | "buffer";
  readonly flushOps?: () => void;
  readonly queueCapacity?: number;
  readonly eventDispatcher?: (
    handlerId: number,
    instId: number,
    eventMask: number,
    arg0?: unknown,
    arg1?: unknown,
  ) => void;
  readonly processInput?: (
    nowMs: number,
    buttons: number,
    touches: Uint32Array | null,
    hits: Int32Array | null,
  ) => boolean;
  readonly nextInputWakeMs?: (nowMs: number, nextFrameMs: number) => number | null;
  readonly hasPendingDeliveries?: () => boolean;
  readonly drainDeliveriesInPre?: () => void;
  readonly flushPortsInPost?: () => void;
  readonly fxBeginTx?: () => void;
  readonly fxCommitTx?: () => void;
  readonly fxRollbackTx?: () => void;
  readonly deliverRequest?: (reqId: number, ok: boolean, val: unknown) => void;
  readonly setPortHooks?: (onErr: (err: Error) => void) => void;
  readonly snapshotWorkspaces?: () => number[][];
  readonly restoreWorkspaces?: (snap: number[][]) => void;
  readonly encodePlain?: (val: unknown) => string;
}

export function __pui_callUserInit(): any {
  if (!__pui_session.appConfig) {
    throw new Error("Perceus-UI: defineApp(...) was not called before init()");
  }
  return __pui_session.appConfig.init();
}

/**
 * Fast compiled AOT boot entry (`__pui_bootAot`): zero fallback closures, cached tick Hz,
 * direct live-binding checks in `pre()` and `post()`, and 0-call `post()` on active 60fps apps.
 */
export function __pui_bootAot<M>(spec: AotCompiledBootSpec<M>): PuiMountedApp<M> {
  const savedAppCfg = __pui_session.appConfig;
  const host = globalThis.ui as (typeof globalThis.ui & { __pui_testHarness?: boolean }) | undefined;
  const bh = __pui_bootHooks;
  const flushOpsFn = spec.flushOps;

  if (kernelNeedsReset) {
    referenceResetHook?.();
  } else {
    kernelNeedsReset = true;
    if (host && (host.__pui_testHarness || bh.processInput !== undefined)) {
      bh.installHostDriver?.(__pui_withDispatchPhase);
    }
  }
  __pui_session.appConfig = savedAppCfg;
  const devtoolsOn =
    (globalThis as { __pui_devtools_enabled?: boolean }).__pui_devtools_enabled === true;
  __pui_setDuplicateKeyCheck(devtoolsOn || Boolean(host?.__pui_testHarness));
  if (devtoolsOn) {
    __pui_setDevMessageLog(true);
  }
  const onErrorFn = savedAppCfg?.onError;
  __pui_session.onError = onErrorFn;
  __pui_session.rollbackFx = bh.fxRollbackTx;
  __pui_configureQueue(
    spec.queueCapacity ?? savedAppCfg?.maxQueueSize ?? 1024,
    savedAppCfg?.queueOverflow ?? "drop-oldest",
  );
  if (onErrorFn !== undefined) {
    __pui_setQueueOverflowHandler((policy, maxCap) => {
      onErrorFn(
        new Error(`Message queue exceeded capacity ${maxCap} (policy: ${policy})`),
        { phase: "queue", recovered: policy === "drop-oldest" },
      );
    });
  } else {
    __pui_setQueueOverflowHandler(null);
  }
  if (spec.eventDispatcher) {
    bh.setAotEventDispatcher?.(spec.eventDispatcher);
  }
  if (bh.setPortHooks !== undefined && onErrorFn !== undefined) {
    bh.setPortHooks((err) => {
      onErrorFn(err, { phase: "port", recovered: true });
    });
  }

  let hz = host?.__tickHz !== undefined && host.__tickHz > 0 ? host.__tickHz : 60;

  const protocolApp: PuiMountedApp<M> = {
    version: 1,
    schema: spec.schema,
    devAtomic: savedAppCfg?.devAtomic ?? host?.__pui_devAtomic ?? false,
    init: spec.init,

    pre(tick, buttons, touches, hits): number {
      __pui_COST[0] = 0;
      __pui_COST[1] = 0;
      __pui_COST[2] = 0;
      __pui_COST[3] = 0;
      __pui_COST[4] = 0;
      __pui_COST[5] = 0;
      __pui_session.currentTick = tick;
      if (tick <= 1) {
        const h = globalThis.ui?.__tickHz;
        if (h !== undefined && h > 0 && h !== hz) {
          hz = h;
        }
      }
      if (devtoolsOn) {
        __pui_setQueueLogTick(tick);
      }
      const nowMs = (tick * 1000) / hz;

      if (
        bh.hasPendingDeliveries === undefined &&
        bh.processInput === undefined &&
        __pui_ACTIVE_FRAME_SUBS === 0 &&
        __pui_TIMER_HEAP_SIZE === 0
      ) {
        __pui_setSubClockMs(nowMs);
      } else {
        __pui_setSubClockMs(nowMs);
        currentPhase = "dispatch";
        let inputDirty = false;
        try {
          if (bh.hasPendingDeliveries !== undefined && bh.hasPendingDeliveries()) {
            bh.drainDeliveriesInPre?.();
          }
          if (__pui_ACTIVE_FRAME_SUBS > 0 || __pui_TIMER_HEAP_SIZE > 0) {
            __pui_fireDueTimersAndFrameSubs(nowMs);
          }
          if (bh.processInput !== undefined && bh.processInput(nowMs, buttons, touches, hits)) {
            inputDirty = true;
          }
        } finally {
          currentPhase = "idle";
        }
        if (inputDirty) {
          __pui_LOCAL_DIRTY_STATE[0] = 1;
        }
      }

      if (__pui_LOCAL_DIRTY_STATE[1]! > 0) {
        __pui_runPendingDefersInPre();
      }
      const localDirty = __pui_LOCAL_DIRTY_STATE[0]! !== 0;
      if (localDirty) {
        __pui_LOCAL_DIRTY_STATE[0] = 0;
      }
      if (__pui_Q_COUNT > 0) {
        return PRE_FLAG_STEP | PRE_FLAG_VIEW;
      }
      return localDirty ? PRE_FLAG_VIEW : 0;
    },

    step: spec.compiledStep,
    view: spec.compiledView,
    checkpoint: spec.compiledCheckpoint,

    post(): number {
      const nextTick = __pui_session.currentTick + 1;
      const liveFlush = bh.flushOps ?? flushOpsFn;
      if (liveFlush !== undefined) liveFlush();
      if (bh.flushPortsInPost !== undefined) bh.flushPortsInPost();
      if (
        __pui_ACTIVE_FRAME_SUBS > 0 ||
        __pui_Q_COUNT > 0 ||
        __pui_LOCAL_DIRTY_STATE[0]! !== 0 ||
        __pui_LOCAL_DIRTY_STATE[1]! > 0 ||
        (bh.hasPendingDeliveries !== undefined && bh.hasPendingDeliveries())
      ) {
        return nextTick;
      }
      const nextFrameMs = (nextTick * 1000) / hz;
      const subWake = __pui_TIMER_HEAP_SIZE > 0 ? __pui_nextSubWakeMs(nextFrameMs) : null;
      const inputWake =
        bh.nextInputWakeMs !== undefined
          ? bh.nextInputWakeMs((__pui_session.currentTick * 1000) / hz, nextFrameMs)
          : null;
      let earliestMs = subWake;
      if (inputWake !== null && (earliestMs === null || inputWake < earliestMs)) {
        earliestMs = inputWake;
      }
      return earliestMs === null ? -1 : Math.max(nextTick, Math.ceil((earliestMs * hz) / 1000 - 1e-9));
    },

    recover: spec.onRecover,

    deliver(reqId, ok, val): void {
      bh.deliverRequest?.(reqId, ok, val);
    },

    encode: spec.encode,
    decode: spec.decode,
    __pui_qLen: __pui_queueSize,
  };

  if (bh.snapshotWorkspacesJson) {
    protocolApp.snapshotWorkspaces = bh.snapshotWorkspacesJson;
  }
  if (bh.restoreWorkspacesJson) {
    protocolApp.restoreWorkspaces = bh.restoreWorkspacesJson;
  }
  if (devtoolsOn || Boolean(host?.__pui_testHarness)) {
    protocolApp.__pui_devtoolsSnapshot = drainDevtoolsJson;
  }
  if (onErrorFn !== undefined) {
    protocolApp.__pui_onViewErr = __pui_notifyRecoverError;
  }

  if (host && typeof host.__pui_mount === "function" && !host.__pui_testHarness) {
    host.__pui_mount(protocolApp);
  }
  return protocolApp;
}

export function __pui_boot<M>(spec: AotBootSpec<M>): PuiMountedApp<M> {
  const savedAppCfg = __pui_session.appConfig;
  const host = globalThis.ui as (typeof globalThis.ui & { __pui_testHarness?: boolean }) | undefined;
  const procInputFn = spec.processInput ?? __pui_bootHooks.processInput;
  const nextInputWakeFn = spec.nextInputWakeMs ?? __pui_bootHooks.nextInputWakeMs;
  const hasDelivFn = spec.hasPendingDeliveries ?? __pui_bootHooks.hasPendingDeliveries;
  const drainDelivFn = spec.drainDeliveriesInPre ?? __pui_bootHooks.drainDeliveriesInPre;
  const flushPortsFn = spec.flushPortsInPost ?? __pui_bootHooks.flushPortsInPost;
  const fxBeginFn = spec.fxBeginTx ?? __pui_bootHooks.fxBeginTx;
  const fxCommitFn = spec.fxCommitTx ?? __pui_bootHooks.fxCommitTx;
  const fxRollbackFn = spec.fxRollbackTx ?? __pui_bootHooks.fxRollbackTx;
  const deliverReqFn = spec.deliverRequest ?? __pui_bootHooks.deliverRequest;
  const setPortHooksFn = spec.setPortHooks ?? __pui_bootHooks.setPortHooks;
  const snapWsFn = spec.snapshotWorkspaces ?? __pui_bootHooks.snapshotWorkspaces;
  const restWsFn = spec.restoreWorkspaces ?? __pui_bootHooks.restoreWorkspaces;
  const flushOpsFn = spec.flushOps ?? __pui_bootHooks.flushOps;

  if (kernelNeedsReset) {
    __pui_resetAllKernelState();
  } else {
    kernelNeedsReset = true;
    if (host && (host.__pui_testHarness || procInputFn !== undefined)) {
      __pui_bootHooks.installHostDriver?.(__pui_withDispatchPhase);
    }
  }
  __pui_session.appConfig = savedAppCfg;
  __pui_installTimerGlobals();
  const devtoolsOn =
    (globalThis as { __pui_devtools_enabled?: boolean }).__pui_devtools_enabled === true;
  __pui_setDuplicateKeyCheck(devtoolsOn || Boolean(host?.__pui_testHarness));
  if (devtoolsOn) {
    __pui_setDevMessageLog(true);
  }
  const onErrorFn = spec.onError ?? savedAppCfg?.onError;
  __pui_session.onError = onErrorFn;
  __pui_session.rollbackFx = fxRollbackFn;
  if (spec.opEncoding) {
    __pui_setOpEncoding(spec.opEncoding);
  }
  __pui_configureQueue(
    spec.queueCapacity ?? savedAppCfg?.maxQueueSize ?? 1024,
    savedAppCfg?.queueOverflow ?? "drop-oldest",
  );
  __pui_setQueueOverflowHandler((policy, maxCap) => {
    onErrorFn?.(
      new Error(`Message queue exceeded capacity ${maxCap} (policy: ${policy})`),
      { phase: "queue", recovered: policy === "drop-oldest" },
    );
  });
  if (spec.eventDispatcher) {
    __pui_bootHooks.setAotEventDispatcher?.(spec.eventDispatcher);
  }
  setPortHooksFn?.((err) => {
    onErrorFn?.(err, { phase: "port", recovered: true });
  });

  const encodeFn =
    spec.encode ??
    (__pui_bootHooks.encodePlain
      ? ((m: M) => __pui_bootHooks.encodePlain!(m))
      : ((m: M) => JSON.stringify(m)));
  const decodeFn =
    spec.decode ??
    (__pui_bootHooks.decodePlain
      ? ((t: string) => __pui_bootHooks.decodePlain!(t) as M)
      : ((t: string) => JSON.parse(t) as M));
  let mountedOnce = false;

  const getTickHz = (): number => {
    const hz = globalThis.ui?.__tickHz ?? 60;
    return hz > 0 ? hz : 60;
  };
  const tickToMs = (tick: number): number => (tick * 1000) / getTickHz();
  const msToTickCeil = (ms: number): number => Math.ceil((ms * getTickHz()) / 1000 - 1e-9);

  const protocolApp: PuiMountedApp<M> = {
    version: 1,
    schema: spec.schema,

    init: spec.compiledCheckpoint
      ? spec.init
      : (): M => {
          mountedOnce = false;
          const m = spec.init();
          __pui_session.lastCheckpointText = encodeFn(m);
          if (snapWsFn) {
            __pui_session.lastWorkspaceSnap = snapWsFn();
          }
          return m;
        },

    pre(tick, buttons, touches, hits): number {
      __pui_resetFrameCost();
      __pui_session.currentTick = tick;
      if (devtoolsOn) {
        __pui_setQueueLogTick(tick);
      }
      const nowMs = tickToMs(tick);
      __pui_setSubClockMs(nowMs);

      let viewNeeded = false;
      const prevPhase = currentPhase;
      currentPhase = "dispatch";
      try {
        if (hasDelivFn !== undefined && hasDelivFn()) {
          drainDelivFn?.();
        }
        __pui_fireDueTimersAndFrameSubs(nowMs);
        if (procInputFn !== undefined && procInputFn(nowMs, buttons, touches, hits)) {
          viewNeeded = true;
        }
      } finally {
        currentPhase = prevPhase;
      }

      if (__pui_runPendingDefersInPre()) {
        viewNeeded = true;
      }

      if (__pui_consumeGlobalLocalDirty()) {
        viewNeeded = true;
      }

      let flags = 0;
      if (__pui_queueSize() > 0) {
        flags |= PRE_FLAG_STEP | PRE_FLAG_VIEW;
      } else if (viewNeeded) {
        flags |= PRE_FLAG_VIEW;
      }
      return flags;
    },

    step:
      spec.compiledStep ??
      ((model: M, limit?: number): M => {
        let toDrain = __pui_queueSize();
        if (toDrain === 0) return model;
        if (limit === 1) toDrain = 1;
        __pui_recordMessages(toDrain);

        let cur = model;
        for (let i = 0; i < toDrain; i++) {
          const msg = __pui_popMessage();
          if (!msg) break;
          fxBeginFn?.();
          try {
            cur = spec.step ? spec.step(cur, msg.txId, msg.lens, msg.argStart, msg.argCount) : cur;
            fxCommitFn?.();
          } catch (err) {
            fxRollbackFn?.();
            throw err;
          }
        }
        __pui_compactQueueIfEmpty();
        return cur;
      }),

    view:
      spec.compiledView ??
      ((model: M): void => {
        if (!mountedOnce) {
          mountedOnce = true;
          spec.mount?.(model);
        } else {
          spec.patch?.(model);
        }
        if (spec.subscriptions) {
          __pui_subBegin();
          spec.subscriptions(model);
          __pui_subEnd();
        }
      }),

    checkpoint:
      spec.compiledCheckpoint ??
      ((model: M): void => {
        __pui_session.lastCheckpointText = encodeFn(model);
        if (snapWsFn) {
          __pui_session.lastWorkspaceSnap = snapWsFn();
        }
      }),

    post(): number {
      (__pui_bootHooks.flushOps ?? flushOpsFn)?.();
      flushPortsFn?.();
      __pui_commitFrameCost();

      const nowMs = tickToMs(__pui_session.currentTick);
      const nextTick = __pui_session.currentTick + 1;
      const nextFrameMs = tickToMs(nextTick);

      if (
        __pui_queueSize() > 0 ||
        (hasDelivFn !== undefined && hasDelivFn()) ||
        __pui_hasGlobalLocalDirty() ||
        __pui_deferHasPending()
      ) {
        return nextTick;
      }

      const subWake = __pui_nextSubWakeMs(nextFrameMs);
      const inputWake = nextInputWakeFn ? nextInputWakeFn(nowMs, nextFrameMs) : null;
      let earliestMs = subWake;
      if (inputWake !== null && (earliestMs === null || inputWake < earliestMs)) {
        earliestMs = inputWake;
      }
      return earliestMs === null ? -1 : Math.max(nextTick, msToTickCeil(earliestMs));
    },

    recover:
      spec.onRecover ??
      ((message: string): M => {
        fxRollbackFn?.();
        if (restWsFn) {
          restWsFn(__pui_session.lastWorkspaceSnap);
        }
        mountedOnce = false;
        const restored = decodeFn(__pui_session.lastCheckpointText);
        onErrorFn?.(new Error(message), { phase: "step", recovered: true });
        return restored;
      }),

    deliver(reqId, ok, val): void {
      deliverReqFn?.(reqId, ok, val);
    },

    encode: encodeFn,

    decode: decodeFn,

    devAtomic: savedAppCfg?.devAtomic ?? host?.__pui_devAtomic ?? false,

    ...(snapWsFn
      ? {
          snapshotWorkspaces(): string {
            return JSON.stringify(snapWsFn());
          },
        }
      : {}),

    ...(restWsFn
      ? {
          restoreWorkspaces(rawJson: string): void {
            const parsed = JSON.parse(rawJson);
            if (Array.isArray(parsed)) {
              restWsFn(parsed);
            }
          },
        }
      : {}),

    ...(typeof savedAppCfg?.migrate === "function"
      ? {
          migrate(oldSchema: string, encodedText: string): M {
            const raw = JSON.parse(encodedText);
            const colon = oldSchema.indexOf(":");
            const prefix = colon >= 0 ? oldSchema.slice(0, colon) : oldSchema;
            const oldVer = /^-?\d+$/.test(prefix) ? Number(prefix) : prefix;
            const migrated = savedAppCfg.migrate!(oldVer, raw);
            __pui_assertPlainDataOrBasic(migrated, "Model");
            const plainEnc = spec.encodePlain ?? __pui_bootHooks.encodePlain;
            const encStr = plainEnc
              ? plainEnc(migrated)
              : (encodeFn as (v: unknown) => string)(migrated);
            return decodeFn(encStr);
          },
        }
      : {}),

    ...(devtoolsOn || Boolean(host?.__pui_testHarness)
      ? {
          __pui_devtoolsSnapshot: drainDevtoolsJson,
        }
      : {}),

    __pui_qLen: __pui_queueSize,
    ...(onErrorFn !== undefined ? { __pui_onViewErr: __pui_notifyRecoverError } : {}),
  };

  if (host && typeof host.__pui_mount === "function" && !host.__pui_testHarness) {
    host.__pui_mount(protocolApp);
  }
  return protocolApp;
}
