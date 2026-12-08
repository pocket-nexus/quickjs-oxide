/**
 * Perceus-UI v1 Runtime Kernel:
 * 1. Compiled AOT entry (`__pui_boot`) driving flat typed-array generated functions.
 * 2. Reference / Standalone TS execution engine (`defineApp`, `tx`, `local`, built-in elements,
 *    and control-flow regions) driving `globalThis.ui` via Linear Application Protocol v1
 *    (`docs/perceus-ui/protocol.md`).
 */

import { Fragment } from "../jsx-runtime";
import type {
  AppConfig,
  AppDefinition,
  DeferProps,
  Draft,
  DraftArray,
  ErrorBoundaryProps,
  ErrorInfo,
  Focus,
  FocusArray,
  ForProps,
  Fx,
  ImageProps,
  IndexArrayProps,
  IndexNumericProps,
  LocalRecord,
  LocalScalar,
  MatchProps,
  PortalProps,
  PuiElement,
  PuiMountedApp,
  PuiNode,
  ScrollProps,
  ShowProps,
  SpriteProps,
  StyleProps,
  SurfaceProps,
  SwitchProps,
  TextChild,
  TextInputProps,
  TextProps,
  Tx,
  TxTarget,
  UnwrapDraft,
  ViewProps,
  WidenLocalRecord,
} from "../types";
import {
  LENS_PATH_SYMBOL,
  RAW_TARGET_SYMBOL,
  __pui_resetWorkspacesToInitial,
  __pui_restoreWorkspaces,
  __pui_snapshotWorkspaces,
  assertPlainData,
  clone,
  decode,
  deepFreezePlain,
  encode,
  fnv1a32,
  isIndexView,
  iterateSource,
  unwrapModelValue,
} from "./codecs";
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
  NODE_IMAGE,
  NODE_SURFACE,
  NODE_TEXT,
  NODE_VIEW,
  PRE_FLAG_CHECKPOINT,
  PRE_FLAG_STEP,
  PRE_FLAG_VIEW,
  PROP_ID,
  ROOT_NODE_ID,
  STYLE_NONE,
} from "./constants";
import {
  __pui_commitFrameCost,
  __pui_create,
  __pui_createNodeOnly,
  __pui_destroy,
  __pui_flushOps,
  __pui_getFrameCost,
  __pui_image,
  __pui_insert,
  __pui_prop,
  __pui_recordBindingEval,
  __pui_recordDroppedRowMessage,
  __pui_recordMessages,
  __pui_remove,
  __pui_resetFrameCost,
  __pui_resetHostOpState,
  __pui_setOpEncoding,
  __pui_style,
  __pui_styleId,
  __pui_text,
} from "./host_ops";
import {
  __pui_nextInputWakeMs,
  __pui_popFocusScope,
  __pui_processFrameInput,
  __pui_pushFocusScope,
  __pui_registerScrollContainer,
  __pui_registerTextInput,
  __pui_resetInputState,
  __pui_unregisterScrollContainer,
  __pui_unregisterTextInput,
} from "./input";
import { __pui_resetRegions } from "./lists";
import {
  __pui_deliverRequest,
  __pui_drainDeliveriesInPre,
  __pui_flushPortsInPost,
  __pui_fxBeginTx,
  __pui_fxCommitTx,
  __pui_fxRollbackTx,
  __pui_hasPendingDeliveries,
  __pui_resetPorts,
  __pui_setPortHooks,
  kernelFxOutlet,
} from "./ports";
import {
  type DequeuedMessage,
  type LensPath,
  __pui_clearDevMessages,
  __pui_compactQueueIfEmpty,
  __pui_configureQueue,
  __pui_dispatch,
  __pui_getDevMessages,
  __pui_getTxName,
  __pui_popMessage,
  __pui_queueSize,
  __pui_registerTxName,
  __pui_resetQueue,
  __pui_setQueueLogTick,
  __pui_setQueueOverflowHandler,
  __pui_unflattenMessageArgs,
} from "./queue";
import {
  type BoundNodeHandlers,
  __pui_LOC_NUMS,
  __pui_LOC_STRS,
  __pui_VALS,
  __pui_allocInst,
  __pui_bindJsHandlers,
  __pui_consumeGlobalLocalDirty,
  __pui_deferAdvanceInPre,
  __pui_deferHasPending,
  __pui_freeInst,
  __pui_hasGlobalLocalDirty,
  __pui_installHostDriver,
  __pui_locNumBase,
  __pui_locStrBase,
  __pui_markLocalDirty,
  __pui_resetSlots,
  __pui_setAotEventDispatcher,
  __pui_setNodeDebugName,
  __pui_setNodeFocusable,
  __pui_setNodeHitRect,
  __pui_setNodeParent,
  __pui_unbindNode,
  __pui_valBase,
} from "./slots";
import {
  __pui_fireDueTimersAndFrameSubs,
  __pui_nextSubWakeMs,
  __pui_resetTimersAndSubs,
  __pui_setSubClockMs,
  __pui_subBegin,
  __pui_subEnd,
  referenceSubBuilder,
} from "./timers_subs";

// ---------------------------------------------------------------------------
// Execution Phase & Transaction Registry
// ---------------------------------------------------------------------------

type KernelPhase = "idle" | "dispatch" | "step" | "view" | "subs";

let currentPhase: KernelPhase = "idle";
let nextTxId = 1;
const txRegistry = new Map<number, Tx<any, any>>();

export function __pui_getPhase(): KernelPhase {
  return currentPhase;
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

// ---------------------------------------------------------------------------
// Ephemeral Borrowed `Focus<T>` Proxy (Revoked when `view`/`subs` returns — I1 & I2)
// ---------------------------------------------------------------------------

interface RootCarrier {
  active: boolean;
  value: unknown;
}

const MUTATING_ARRAY_METHODS = new Set<string>([
  "push",
  "pop",
  "shift",
  "unshift",
  "splice",
  "sort",
  "reverse",
  "fill",
  "copyWithin",
]);

function unwrapModelTree<T>(val: T): T {
  if (val === null || val === undefined || typeof val !== "object") {
    return val;
  }
  const direct = unwrapModelValue(val);
  if (Array.isArray(direct)) {
    if (Object.isFrozen(direct)) return direct as T;
    for (let i = 0; i < direct.length; i++) {
      const el = direct[i];
      const unwrappedEl = unwrapModelTree(el);
      if (unwrappedEl !== el) {
        direct[i] = unwrappedEl;
      }
    }
    return direct as T;
  }
  if (ArrayBuffer.isView(direct) || direct instanceof ArrayBuffer) {
    return direct as T;
  }
  if (Object.isFrozen(direct)) {
    return direct as T;
  }
  const rec = direct as Record<string, unknown>;
  const keys = Object.keys(rec);
  for (let i = 0; i < keys.length; i++) {
    const k = keys[i]!;
    const v = rec[k];
    const uv = unwrapModelTree(v);
    if (uv !== v) {
      rec[k] = uv;
    }
  }
  return direct as T;
}

function createFocusArrayProxy<T>(
  rawArr: readonly T[],
  lens: LensPath,
  carrier: RootCarrier,
): FocusArray<T> {
  // Keep `holder` inside a revocable slot so once `carrier.active` is false, zero reference remains!
  let holder: readonly T[] | null = rawArr;

  const ensureFocusActive = (): readonly T[] => {
    if (!carrier.active || !holder) {
      holder = null;
      throw new Error("PUI312: Borrowed Focus<T[]> cannot be read after view/subscription finishes");
    }
    return holder;
  };

  const buildFocusedSnapshot = (arr: readonly T[]): Focus<T>[] => {
    const out = new Array<Focus<T>>(arr.length);
    for (let i = 0; i < arr.length; i++) {
      out[i] = createFocusProxy(arr[i]!, [...lens, { kind: "index", index: i }], carrier);
    }
    return out;
  };

  return new Proxy([] as unknown as FocusArray<T>, {
    get(_target, prop) {
      if (prop === LENS_PATH_SYMBOL) return lens;
      const arr = ensureFocusActive();
      if (prop === RAW_TARGET_SYMBOL) return arr;
      if (prop === "length") return arr.length;
      if (prop === Symbol.iterator) {
        return function* () {
          const live = ensureFocusActive();
          for (let i = 0; i < live.length; i++) {
            yield createFocusProxy(live[i]!, [...lens, { kind: "index", index: i }], carrier);
          }
        };
      }
      if (typeof prop === "string") {
        const idx = Number(prop);
        if (Number.isInteger(idx) && idx >= 0 && idx < arr.length) {
          return createFocusProxy(arr[idx]!, [...lens, { kind: "index", index: idx }], carrier);
        }
        if (MUTATING_ARRAY_METHODS.has(prop)) {
          return () => {
            throw new TypeError(
              `PUI311: Cannot mutate model array in place via .${prop}() through read-only Focus<T[]>`,
            );
          };
        }
        if (prop === "includes") {
          return (search: T, fromIndex = 0) => {
            const live = ensureFocusActive();
            const target = unwrapModelValue(search);
            for (let i = Math.max(0, fromIndex | 0); i < live.length; i++) {
              if (Object.is(live[i], target)) return true;
            }
            return false;
          };
        }
        if (prop === "indexOf") {
          return (search: T, fromIndex = 0) => {
            const live = ensureFocusActive();
            const target = unwrapModelValue(search);
            for (let i = Math.max(0, fromIndex | 0); i < live.length; i++) {
              if (Object.is(live[i], target)) return i;
            }
            return -1;
          };
        }
        if (prop === "lastIndexOf") {
          return (search: T, fromIndex?: number) => {
            const live = ensureFocusActive();
            const target = unwrapModelValue(search);
            const start =
              fromIndex === undefined
                ? live.length - 1
                : Math.min(live.length - 1, fromIndex | 0);
            for (let i = start; i >= 0; i--) {
              if (Object.is(live[i], target)) return i;
            }
            return -1;
          };
        }
        if (prop === "join" || prop === "toString" || prop === "toLocaleString") {
          return (...callArgs: unknown[]) =>
            ((Array.prototype as unknown as Record<string, (...a: unknown[]) => unknown>)[prop]!).apply(
              ensureFocusActive(),
              callArgs,
            );
        }
        const protoFn = (Array.prototype as unknown as Record<string, unknown>)[prop];
        if (typeof protoFn === "function") {
          // Reference Backend (`Implementation §2.11` & `D19`): standard non-mutating
          // Array.prototype methods keep their ordinary JS meaning on permissive builds!
          return (...callArgs: unknown[]) => {
            const live = ensureFocusActive();
            const focusedView = buildFocusedSnapshot(live);
            return (protoFn as (...a: unknown[]) => unknown).apply(focusedView, callArgs);
          };
        }
      }
      return undefined;
    },
    set() {
      throw new TypeError("PUI311: Cannot write through read-only Focus<T[]>");
    },
    deleteProperty() {
      throw new TypeError("PUI311: Cannot delete property through read-only Focus<T[]>");
    },
    defineProperty() {
      throw new TypeError("PUI311: Cannot define property through read-only Focus<T[]>");
    },
  }) as unknown as FocusArray<T>;
}

function createDispatchLensOnlyProxy(lens: LensPath): unknown {
  return new Proxy({} as Record<string, unknown>, {
    get(_t, prop) {
      if (prop === LENS_PATH_SYMBOL) return lens;
      if (currentPhase !== "dispatch") {
        throw new Error("PUI312: Borrowed Focus<T> reference escaped view/subscription scope");
      }
      if (typeof prop === "string") {
        return createDispatchLensOnlyProxy([...lens, { kind: "field", prop }]);
      }
      return undefined;
    },
    set() {
      throw new TypeError("PUI311: Cannot write through read-only Focus<T>");
    },
    deleteProperty() {
      throw new TypeError("PUI311: Cannot delete property through read-only Focus<T>");
    },
    defineProperty() {
      throw new TypeError("PUI311: Cannot define property through read-only Focus<T>");
    },
  });
}

export function createFocusProxy<T>(
  rawVal: T,
  lens: LensPath,
  carrier: RootCarrier,
): Focus<T> {
  if (rawVal === null || rawVal === undefined || typeof rawVal !== "object") {
    return rawVal as Focus<T>;
  }
  // Unwrap if already a proxy
  const unwrapped = unwrapModelValue(rawVal);
  if (Array.isArray(unwrapped)) {
    return createFocusArrayProxy(unwrapped, lens, carrier) as unknown as Focus<T>;
  }

  let holder: Record<string, unknown> | null = unwrapped as Record<string, unknown>;
  // Snapshot own scalar/string primitives into capture slots (mirrors AOT `__pui_CAP_NUMS`/`__pui_CAP_STRS`)
  // while releasing `holder` as soon as `view`/`subs` finishes so zero model objects are retained (I1)!
  const capturedScalars: Record<string, number | boolean | string | null> = {};
  const srcKeys = Object.keys(holder);
  for (let i = 0; i < srcKeys.length; i++) {
    const k = srcKeys[i]!;
    const v = holder[k];
    if (
      typeof v === "number" ||
      typeof v === "boolean" ||
      typeof v === "string" ||
      v === null
    ) {
      capturedScalars[k] = v;
    }
  }

  return new Proxy({} as Record<string, unknown>, {
    get(_target, prop) {
      if (prop === LENS_PATH_SYMBOL) return lens;
      if (!carrier.active) {
        holder = null;
        if (currentPhase === "dispatch" && typeof prop === "string") {
          if (Object.prototype.hasOwnProperty.call(capturedScalars, prop)) {
            return capturedScalars[prop];
          }
          return createDispatchLensOnlyProxy([...lens, { kind: "field", prop }]);
        }
        throw new Error("PUI312: Borrowed Focus<T> reference escaped view/subscription scope");
      }
      if (prop === RAW_TARGET_SYMBOL) return holder;
      if (typeof prop === "string") {
        const val = holder![prop];
        return createFocusProxy(val, [...lens, { kind: "field", prop }], carrier);
      }
      return undefined;
    },
    set() {
      throw new TypeError("PUI311: Cannot write through read-only Focus<T>");
    },
    deleteProperty() {
      throw new TypeError("PUI311: Cannot delete property through read-only Focus<T>");
    },
    defineProperty() {
      throw new TypeError("PUI311: Cannot define property through read-only Focus<T>");
    },
    ownKeys() {
      if (!carrier.active || !holder) return [];
      return Reflect.ownKeys(holder);
    },
    getOwnPropertyDescriptor(_target, prop) {
      if (!carrier.active || !holder) return undefined;
      if (typeof prop === "string" && Object.prototype.hasOwnProperty.call(holder, prop)) {
        return {
          configurable: true,
          enumerable: true,
          writable: false,
          value: createFocusProxy(holder[prop], [...lens, { kind: "field", prop }], carrier),
        };
      }
      return undefined;
    },
  }) as unknown as Focus<T>;
}

// ---------------------------------------------------------------------------
// Copy-on-Write Revocable `Draft<T>` Proxy (`Implementation §2.11` & `PUI215`)
// ---------------------------------------------------------------------------

function createDraftArrayProxy<T>(
  rawArr: T[],
  lens: LensPath,
  carrier: RootCarrier,
): DraftArray<T> {
  let holder: T[] | null = rawArr;

  const ensureActive = (): T[] => {
    if (!carrier.active || !holder) {
      holder = null;
      throw new Error("PUI215: Draft used after its transaction has ended");
    }
    return holder;
  };

  let proxyRef: DraftArray<T>;

  const methods: Record<string, (...args: any[]) => unknown> = {
    push(...vals: Array<T | Draft<T>>) {
      const a = ensureActive();
      const unwrapped = vals.map((v) => unwrapModelTree(v) as T);
      return a.push(...unwrapped);
    },
    pop() {
      return ensureActive().pop();
    },
    insert(index: number, v: T | Draft<T>) {
      const a = ensureActive();
      const clamped = Math.max(0, Math.min(a.length, index | 0));
      a.splice(clamped, 0, unwrapModelTree(v) as T);
    },
    removeAt(index: number) {
      const a = ensureActive();
      if (index < 0 || index >= a.length) {
        throw new RangeError(`Perceus-UI: removeAt(${index}) out of bounds (length ${a.length})`);
      }
      return a.splice(index, 1)[0]!;
    },
    removeWhere(pred: (item: Draft<T>, index: number) => boolean) {
      const a = ensureActive();
      let write = 0;
      const len = a.length;
      for (let read = 0; read < len; read++) {
        const draftElem = createDraftProxy(
          a[read]!,
          [...lens, { kind: "index", index: read }],
          carrier,
        );
        if (!pred(draftElem, read)) {
          if (write !== read) {
            a[write] = a[read]!;
          }
          write += 1;
        }
      }
      const removed = len - write;
      a.length = write;
      return removed;
    },
    swap(i: number, j: number) {
      const a = ensureActive();
      if (i < 0 || i >= a.length || j < 0 || j >= a.length) {
        throw new RangeError(`Perceus-UI: swap(${i}, ${j}) out of bounds (length ${a.length})`);
      }
      if (i === j) return;
      const tmp = a[i]!;
      a[i] = a[j]!;
      a[j] = tmp;
    },
    move(from: number, to: number) {
      const a = ensureActive();
      if (from < 0 || from >= a.length || to < 0 || to >= a.length) {
        throw new RangeError(`Perceus-UI: move(${from}, ${to}) out of bounds (length ${a.length})`);
      }
      if (from === to) return;
      const [item] = a.splice(from, 1);
      a.splice(to, 0, item!);
    },
    clear() {
      ensureActive().length = 0;
    },
    truncate(len: number) {
      const a = ensureActive();
      const target = Math.max(0, len | 0);
      if (target < a.length) {
        a.length = target;
      }
    },
    sortBy(keyFn: (item: Focus<T>) => number | string) {
      const a = ensureActive();
      if (a.length <= 1) return;
      const decorated = a.map((el, idx) => ({
        el,
        idx,
        key: keyFn(createFocusProxy(el, [...lens, { kind: "index", index: idx }], carrier)),
      }));
      decorated.sort((x, y) => {
        if (x.key < y.key) return -1;
        if (x.key > y.key) return 1;
        return x.idx - y.idx;
      });
      for (let i = 0; i < decorated.length; i++) {
        a[i] = decorated[i]!.el;
      }
    },
    shift() {
      return ensureActive().shift();
    },
    unshift(...vals: Array<T | Draft<T>>) {
      const a = ensureActive();
      const unwrapped = vals.map((v) => unwrapModelTree(v) as T);
      return a.unshift(...unwrapped);
    },
    splice(start: number, deleteCount?: number, ...items: Array<T | Draft<T>>) {
      const a = ensureActive();
      if (deleteCount === undefined) {
        return a.splice(start);
      }
      const cleanItems = items.map((it) => unwrapModelTree(it) as T);
      return a.splice(start, deleteCount, ...cleanItems);
    },
    reverse() {
      ensureActive().reverse();
      return proxyRef;
    },
    sort(compareFn?: (x: Draft<T>, y: Draft<T>) => number) {
      const a = ensureActive();
      if (compareFn) {
        a.sort((lhs, rhs) =>
          compareFn(
            createDraftProxy(lhs, lens, carrier),
            createDraftProxy(rhs, lens, carrier),
          ),
        );
      } else {
        a.sort();
      }
      return proxyRef;
    },
    fill(value: T | Draft<T>, start?: number, end?: number) {
      ensureActive().fill(unwrapModelTree(value) as T, start, end);
      return proxyRef;
    },
    copyWithin(target: number, start: number, end?: number) {
      ensureActive().copyWithin(target, start, end);
      return proxyRef;
    },
    includes(search: T, fromIndex = 0) {
      const a = ensureActive();
      const target = unwrapModelValue(search);
      for (let i = Math.max(0, fromIndex | 0); i < a.length; i++) {
        if (Object.is(a[i], target)) return true;
      }
      return false;
    },
    indexOf(search: T, fromIndex = 0) {
      const a = ensureActive();
      const target = unwrapModelValue(search);
      for (let i = Math.max(0, fromIndex | 0); i < a.length; i++) {
        if (Object.is(a[i], target)) return i;
      }
      return -1;
    },
  };

  proxyRef = new Proxy([], {
    get(_target, prop) {
      if (prop === LENS_PATH_SYMBOL) return lens;
      const a = ensureActive();
      if (prop === RAW_TARGET_SYMBOL) return a;
      if (prop === "length") return a.length;
      if (prop === Symbol.iterator) {
        return function* () {
          const live = ensureActive();
          for (let i = 0; i < live.length; i++) {
            yield createDraftProxy(live[i]!, [...lens, { kind: "index", index: i }], carrier);
          }
        };
      }
      if (typeof prop === "string") {
        if (Object.prototype.hasOwnProperty.call(methods, prop)) {
          return methods[prop];
        }
        const idx = Number(prop);
        if (Number.isInteger(idx) && idx >= 0 && idx < a.length) {
          return createDraftProxy(a[idx]!, [...lens, { kind: "index", index: idx }], carrier);
        }
        const protoFn = (Array.prototype as unknown as Record<string, unknown>)[prop];
        if (typeof protoFn === "function") {
          // Reference Backend (`Implementation §2.11`): every standard JS Array.prototype method
          // works on a draft with its ordinary meaning in permissive builds!
          return (...callArgs: unknown[]) => {
            const live = ensureActive();
            if (prop === "join" || prop === "toString" || prop === "toLocaleString") {
              return (protoFn as (...x: unknown[]) => unknown).apply(live, callArgs);
            }
            const draftView = live.map((el, i) =>
              createDraftProxy(el, [...lens, { kind: "index", index: i }], carrier),
            );
            return (protoFn as (...x: unknown[]) => unknown).apply(draftView, callArgs);
          };
        }
      }
      return undefined;
    },
    set(_target, prop, value) {
      const a = ensureActive();
      if (prop === "length") {
        a.length = Number(value);
        return true;
      }
      if (typeof prop === "string") {
        const idx = Number(prop);
        if (Number.isInteger(idx) && idx >= 0) {
          a[idx] = unwrapModelTree(value);
          return true;
        }
      }
      throw new TypeError(`PUI215: Unsupported assignment to Draft<T[]> property "${String(prop)}"`);
    },
    deleteProperty(_target, prop) {
      const a = ensureActive();
      if (typeof prop === "string") {
        const idx = Number(prop);
        if (Number.isInteger(idx) && idx >= 0) {
          delete a[idx];
          return true;
        }
      }
      return false;
    },
  }) as unknown as DraftArray<T>;

  return proxyRef;
}

export function createDraftProxy<T>(
  rawVal: T,
  lens: LensPath,
  carrier: RootCarrier,
): Draft<T> {
  if (rawVal === null || rawVal === undefined || typeof rawVal !== "object") {
    return rawVal as Draft<T>;
  }
  const unwrapped = unwrapModelValue(rawVal);
  if (Array.isArray(unwrapped)) {
    return createDraftArrayProxy(unwrapped, lens, carrier) as unknown as Draft<T>;
  }

  let holder: Record<string, unknown> | null = unwrapped as Record<string, unknown>;
  return new Proxy(
    {},
    {
      get(_target, prop) {
        if (prop === LENS_PATH_SYMBOL) return lens;
        if (!carrier.active || !holder) {
          holder = null;
          throw new Error("PUI215: Draft used after its transaction has ended");
        }
        if (prop === RAW_TARGET_SYMBOL) return holder;
        if (typeof prop === "string") {
          const v = holder[prop];
          return createDraftProxy(v, [...lens, { kind: "field", prop }], carrier);
        }
        return undefined;
      },
      set(_target, prop, newVal) {
        if (!carrier.active || !holder) {
          holder = null;
          throw new Error("PUI215: Draft used after its transaction has ended");
        }
        if (typeof prop !== "string") {
          throw new TypeError("PUI103: Symbol properties are not permitted on model structs");
        }
        holder[prop] = unwrapModelTree(newVal);
        return true;
      },
      deleteProperty(_target, prop) {
        if (!carrier.active || !holder) {
          holder = null;
          throw new Error("PUI215: Draft used after its transaction has ended");
        }
        if (typeof prop === "string") {
          return Reflect.deleteProperty(holder, prop);
        }
        return false;
      },
      ownKeys() {
        if (!carrier.active || !holder) {
          holder = null;
          throw new Error("PUI215: Draft used after its transaction has ended");
        }
        return Reflect.ownKeys(holder);
      },
      getOwnPropertyDescriptor(_target, prop) {
        if (!carrier.active || !holder) {
          holder = null;
          throw new Error("PUI215: Draft used after its transaction has ended");
        }
        if (typeof prop === "string" && Object.prototype.hasOwnProperty.call(holder, prop)) {
          return {
            configurable: true,
            enumerable: true,
            writable: true,
            value: createDraftProxy(holder[prop], [...lens, { kind: "field", prop }], carrier),
          };
        }
        return undefined;
      },
    },
  ) as unknown as Draft<T>;
}

// ---------------------------------------------------------------------------
// Lens Resolution on Live Model Root (`implementation.md` Section 2.5)
// ---------------------------------------------------------------------------

function resolveLensOnModel(
  root: unknown,
  lens: LensPath,
): { found: true; slice: unknown; assign?: (val: unknown) => void } | { found: false } {
  if (lens.length === 0) {
    return { found: true, slice: root };
  }
  let cur: any = root;
  for (let i = 0; i < lens.length; i++) {
    if (cur === null || cur === undefined || typeof cur !== "object") {
      return { found: false };
    }
    const seg = lens[i]!;
    const isLast = i === lens.length - 1;
    if (seg.kind === "field") {
      if (!(seg.prop in cur)) return { found: false };
      if (isLast) {
        const parent = cur;
        return {
          found: true,
          slice: parent[seg.prop],
          assign: (v) => {
            parent[seg.prop] = v;
          },
        };
      }
      cur = cur[seg.prop];
    } else if (seg.kind === "index") {
      if (!Array.isArray(cur) || seg.index < 0 || seg.index >= cur.length) {
        return { found: false };
      }
      if (isLast) {
        const arr = cur;
        const idx = seg.index;
        return {
          found: true,
          slice: arr[idx],
          assign: (v) => {
            arr[idx] = v;
          },
        };
      }
      cur = cur[seg.index];
    } else if (seg.kind === "key") {
      if (!Array.isArray(cur)) return { found: false };
      const arr = cur;
      let matchedIdx = -1;
      // Check index hint first (O(1) fast path!)
      if (seg.indexHint >= 0 && seg.indexHint < arr.length) {
        const candidate = arr[seg.indexHint];
        const k = seg.keyFn
          ? seg.keyFn(candidate, seg.indexHint)
          : (candidate?.id ?? candidate?.key);
        if (Object.is(k, seg.key)) {
          matchedIdx = seg.indexHint;
        }
      }
      // Search by key if row moved
      if (matchedIdx === -1) {
        for (let j = 0; j < arr.length; j++) {
          const candidate = arr[j];
          const k = seg.keyFn ? seg.keyFn(candidate, j) : (candidate?.id ?? candidate?.key);
          if (Object.is(k, seg.key)) {
            matchedIdx = j;
            break;
          }
        }
      }
      if (matchedIdx === -1) {
        // Row was deleted before this queued message ran: drop & count (`Section 5.2`)
        return { found: false };
      }
      if (isLast) {
        return {
          found: true,
          slice: arr[matchedIdx],
          assign: (v) => {
            arr[matchedIdx] = v;
          },
        };
      }
      cur = arr[matchedIdx];
    }
  }
  return { found: true, slice: cur };
}

// ---------------------------------------------------------------------------
// `tx(...)` Transaction Constructor (`programming-model.md` Section 4)
// ---------------------------------------------------------------------------

let activeStepCarrier: RootCarrier | null = null;

export function tx<D, Rest extends unknown[]>(
  body: (draft: D, ...rest: Rest) => void,
): Tx<UnwrapDraft<D>, Rest extends [...infer Init, Fx] ? Init : Rest> {
  type S = UnwrapDraft<D>;
  type CallerArgs = Rest extends [...infer Init, Fx] ? Init : Rest;

  let assignedTxId = nextTxId++;
  const txName = body.name || `tx_${assignedTxId}`;
  __pui_registerTxName(assignedTxId, txName);

  const apply = (draft: Draft<S>, callerArgs: unknown[], fx: Fx) => {
    // Detect optional trailing `fx: Fx` parameter via declared parameter arity
    if (body.length > callerArgs.length + 1) {
      (body as any)(draft, ...callerArgs, fx);
    } else {
      (body as any)(draft, ...callerArgs);
    }
  };

  const callable = ((target: TxTarget<S>, ...args: CallerArgs): void => {
    if (currentPhase === "view" || currentPhase === "subs") {
      throw new Error(
        `PUI402: Transaction "${txName}" cannot be dispatched synchronously inside a view or subscription body`,
      );
    }
    if (currentPhase === "step") {
      // Direct synchronous composition on sub-draft (`Section 4.2`)
      const carrier = activeStepCarrier ?? { active: true, value: target };
      const lens: LensPath =
        target !== null && typeof target === "object" && (target as any)[LENS_PATH_SYMBOL]
          ? ((target as any)[LENS_PATH_SYMBOL] as LensPath)
          : [];
      const subDraft = createDraftProxy(unwrapModelValue(target) as S, lens, carrier);
      apply(subDraft, args, kernelFxOutlet);
      return;
    }

    // Queue dispatch (`handlers`, `subscriptions`, `fx.request` delivery callbacks)
    const lens: LensPath =
      target !== null && typeof target === "object" && (target as any)[LENS_PATH_SYMBOL]
        ? ((target as any)[LENS_PATH_SYMBOL] as LensPath)
        : [];
    __pui_dispatch(assignedTxId, lens, args);
  }) as Tx<S, CallerArgs>;

  Object.defineProperties(callable, {
    __puiTxId: {
      get: () => assignedTxId,
      set: (id: number) => {
        assignedTxId = id;
        __pui_registerTxName(id, txName);
        txRegistry.set(id, callable);
      },
      enumerable: false,
    },
    __puiTxName: { value: txName, enumerable: false, writable: false },
    __puiHasFx: { value: body.length >= 2, enumerable: false, writable: false },
    __puiApply: { value: apply, enumerable: false, writable: false },
  });

  txRegistry.set(assignedTxId, callable);
  return callable;
}

export function __pui_setCompiledTxId(txFn: unknown, id: number, name?: string): void {
  if ((typeof txFn === "function" || (txFn !== null && typeof txFn === "object")) && id > 0) {
    (txFn as { __puiTxId?: number }).__puiTxId = id;
    if (name) {
      __pui_registerTxName(id, name);
    }
  }
}

export function __pui_getRegisteredTx(txId: number): Tx<any, any> | undefined {
  return txRegistry.get(txId);
}

// ---------------------------------------------------------------------------
// Component-Local Transient State (`local(...)`, Section 9)
// ---------------------------------------------------------------------------

interface LocalHookCell {
  readonly instId: number;
  readonly proxy: Record<string, unknown>;
}

interface ComponentExecContext {
  readonly hooks: LocalHookCell[];
  hookCursor: number;
}

let activeComponentCtx: ComponentExecContext | null = null;

export function local<T extends LocalRecord>(initial: T): WidenLocalRecord<T>;
export function local<T extends Record<string, unknown>>(initial: T): WidenLocalRecord<T>;
export function local<T extends Record<string, unknown>>(initial: T): WidenLocalRecord<T> {
  const keys = Object.keys(initial);

  const ctx = activeComponentCtx;
  if (!ctx) {
    // Fallback if called outside a mounted reference component (e.g. direct function unit test)
    return { ...initial } as unknown as WidenLocalRecord<T>;
  }

  const idx = ctx.hookCursor++;
  if (idx < ctx.hooks.length) {
    return ctx.hooks[idx]!.proxy as unknown as WidenLocalRecord<T>;
  }

  // First mount of this `local(...)` hook on this component instance:
  // Scalar fields (`number`, `boolean`, `string`) live in typed/string local slots;
  // non-scalar fields (`PUI320` speed rule) live in per-instance `__pui_VALS` (`Implementation §2.11`).
  const numOffsets = new Map<string, { offset: number; isBool: boolean }>();
  const strOffsets = new Map<string, number>();
  const valOffsets = new Map<string, number>();
  let numCount = 0;
  let strCount = 0;
  let valCount = 0;

  for (let i = 0; i < keys.length; i++) {
    const k = keys[i]!;
    const v = initial[k];
    if (typeof v === "string") {
      strOffsets.set(k, strCount++);
    } else if (typeof v === "number" || typeof v === "boolean") {
      numOffsets.set(k, { offset: numCount++, isBool: typeof v === "boolean" });
    } else {
      valOffsets.set(k, valCount++);
    }
  }

  const instId = __pui_allocInst(
    9000 + keys.length,
    0,
    0,
    0,
    0,
    0,
    numCount,
    strCount,
    valCount,
  );
  const lnBase = __pui_locNumBase(instId);
  const lsBase = __pui_locStrBase(instId);
  const lvBase = __pui_valBase(instId);

  for (let i = 0; i < keys.length; i++) {
    const k = keys[i]!;
    const v = initial[k];
    if (typeof v === "string") {
      __pui_LOC_STRS[lsBase + strOffsets.get(k)!] = v;
    } else if (typeof v === "number" || typeof v === "boolean") {
      const meta = numOffsets.get(k)!;
      __pui_LOC_NUMS[lnBase + meta.offset] = typeof v === "boolean" ? (v ? 1 : 0) : v;
    } else {
      __pui_VALS[lvBase + valOffsets.get(k)!] = v;
    }
  }

  const proxy: Record<string, unknown> = {};
  for (let i = 0; i < keys.length; i++) {
    const k = keys[i]!;
    const strOff = strOffsets.get(k);
    const valOff = valOffsets.get(k);
    if (strOff !== undefined) {
      Object.defineProperty(proxy, k, {
        enumerable: true,
        configurable: false,
        get(): string {
          return __pui_LOC_STRS[lsBase + strOff] ?? "";
        },
        set(next: string) {
          if (currentPhase === "view" || currentPhase === "subs") {
            throw new Error(`PUI301: Cannot write local transient "${k}" inside a view body`);
          }
          const s = String(next);
          if (__pui_LOC_STRS[lsBase + strOff] !== s) {
            __pui_LOC_STRS[lsBase + strOff] = s;
            __pui_markLocalDirty(instId);
          }
        },
      });
    } else if (valOff !== undefined) {
      Object.defineProperty(proxy, k, {
        enumerable: true,
        configurable: false,
        get(): unknown {
          return __pui_VALS[lvBase + valOff];
        },
        set(next: unknown) {
          if (currentPhase === "view" || currentPhase === "subs") {
            throw new Error(`PUI301: Cannot write local transient "${k}" inside a view body`);
          }
          if (!Object.is(__pui_VALS[lvBase + valOff], next)) {
            __pui_VALS[lvBase + valOff] = next;
            __pui_markLocalDirty(instId);
          }
        },
      });
    } else {
      const meta = numOffsets.get(k)!;
      Object.defineProperty(proxy, k, {
        enumerable: true,
        configurable: false,
        get(): number | boolean {
          const raw = __pui_LOC_NUMS[lnBase + meta.offset]!;
          return meta.isBool ? raw !== 0 : raw;
        },
        set(next: number | boolean) {
          if (currentPhase === "view" || currentPhase === "subs") {
            throw new Error(`PUI301: Cannot write local transient "${k}" inside a view body`);
          }
          const num = meta.isBool ? (next ? 1 : 0) : Number(next);
          if (!Object.is(__pui_LOC_NUMS[lnBase + meta.offset]!, num)) {
            __pui_LOC_NUMS[lnBase + meta.offset] = num;
            __pui_markLocalDirty(instId);
          }
        },
      });
    }
  }

  ctx.hooks.push({ instId, proxy });
  return proxy as unknown as WidenLocalRecord<T>;
}

// ---------------------------------------------------------------------------
// Built-In Elements & Region Component Tags (Sections 6.4, 7, 8)
// ---------------------------------------------------------------------------

function makeIntrinsicTag<P>(tag: string): (props: P) => PuiElement {
  const fn = ((props: P) => ({
    __puiElement: true as const,
    type: tag,
    props: (props ?? {}) as Record<string, unknown>,
    key: null,
  })) as ((props: P) => PuiElement) & { readonly __puiIntrinsic: string };
  Object.defineProperty(fn, "__puiIntrinsic", { value: tag, enumerable: false });
  return fn;
}

export const View = makeIntrinsicTag<ViewProps>("__pui_view");
export const Text = makeIntrinsicTag<TextProps>("__pui_text");
export const Image = makeIntrinsicTag<ImageProps>("__pui_image");
export const TextInput = makeIntrinsicTag<TextInputProps>("__pui_text_input");
export const Scroll = makeIntrinsicTag<ScrollProps>("__pui_scroll");
export const Sprite = makeIntrinsicTag<SpriteProps>("__pui_sprite");
export const Surface = makeIntrinsicTag<SurfaceProps>("__pui_surface");

export function Show<T>(props: ShowProps<T>): PuiElement {
  return {
    __puiElement: true,
    type: "__pui_show",
    props: props as unknown as Record<string, unknown>,
    key: null,
  };
}

export function Switch(props: SwitchProps): PuiElement {
  return {
    __puiElement: true,
    type: "__pui_switch",
    props: props as unknown as Record<string, unknown>,
    key: null,
  };
}

export function Match<T>(props: MatchProps<T>): PuiElement {
  return {
    __puiElement: true,
    type: "__pui_match",
    props: props as unknown as Record<string, unknown>,
    key: null,
  };
}

export function For<T>(props: ForProps<T>): PuiElement {
  return {
    __puiElement: true,
    type: "__pui_for",
    props: props as unknown as Record<string, unknown>,
    key: null,
  };
}

export function Index(props: IndexNumericProps): PuiElement;
export function Index<T>(props: IndexArrayProps<T>): PuiElement;
export function Index(props: IndexNumericProps | IndexArrayProps<any>): PuiElement {
  return {
    __puiElement: true,
    type: "__pui_index",
    props: props as unknown as Record<string, unknown>,
    key: null,
  };
}

export function Portal(props: PortalProps): PuiElement {
  return {
    __puiElement: true,
    type: "__pui_portal",
    props: props as unknown as Record<string, unknown>,
    key: null,
  };
}

export function Defer(props: DeferProps): PuiElement {
  return {
    __puiElement: true,
    type: "__pui_defer",
    props: props as unknown as Record<string, unknown>,
    key: null,
  };
}

export function ErrorBoundary(props: ErrorBoundaryProps): PuiElement {
  return {
    __puiElement: true,
    type: "__pui_error_boundary",
    props: props as unknown as Record<string, unknown>,
    key: null,
  };
}

// Internal focus-region wrapper used by `FocusScope` and `FocusGrid` in `perceus-ui/kit`
export interface InternalFocusContextProps {
  readonly scopeId?: number;
  readonly trap?: boolean;
  readonly gridCols?: number;
  readonly children?: PuiNode;
}

export function __pui_FocusRegion(props: InternalFocusContextProps): PuiElement {
  return {
    __puiElement: true,
    type: "__pui_focus_region",
    props: props as unknown as Record<string, unknown>,
    key: null,
  };
}

// ---------------------------------------------------------------------------
// Reference TS Retained Scene Reconciler (over `globalThis.ui`)
// ---------------------------------------------------------------------------

interface FocusInherited {
  readonly scopeId: number;
  readonly gridCols: number;
}

interface VNodeInstance {
  kind:
    | "host"
    | "text_leaf"
    | "component"
    | "fragment"
    | "show"
    | "switch"
    | "for"
    | "index"
    | "portal"
    | "defer"
    | "error_boundary"
    | "focus_region"
    | "empty";
  tag: unknown;
  hostNode: number;
  innerNode: number; // used by `TextInput` (inner text) and `Scroll` (inner content)
  lastStyleId: number;
  lastStyleProps: Record<string, number> | null;
  lastText: string | null;
  lastImageTex: number;
  children: VNodeInstance[];
  compCtx: ComponentExecContext | null;
  // `<Show>` / `<Switch>` branch cache
  activeBranch: number;
  branchMap: Map<number, VNodeInstance> | null;
  // `<For>` keyed map
  keyedRows: Map<number | string, { inst: VNodeInstance; key: number | string }> | null;
  keyedOrder: Array<number | string> | null;
  // `<Defer>` state
  deferRemainingFrames: number;
  deferMounted: boolean;
  // `<FocusScope>` trap cleanup
  trappedScopeId: number;
  // `<TextInput>` current string ref
  textInputVal: string;
}

function createEmptyVInst(kind: VNodeInstance["kind"], tag: unknown = null): VNodeInstance {
  return {
    kind,
    tag,
    hostNode: 0,
    innerNode: 0,
    lastStyleId: -2,
    lastStyleProps: null,
    lastText: null,
    lastImageTex: -999,
    children: [],
    compCtx: null,
    activeBranch: -1,
    branchMap: null,
    keyedRows: null,
    keyedOrder: null,
    deferRemainingFrames: 0,
    deferMounted: false,
    trappedScopeId: 0,
    textInputVal: "",
  };
}

function getFirstHostNode(v: VNodeInstance | undefined): number {
  if (!v) return 0;
  if (v.kind === "portal") return 0; // Portals live in overlay layer, never anchor lexical siblings
  if (v.hostNode > 0) return v.hostNode;
  if (v.keyedOrder && v.keyedRows && v.keyedOrder.length > 0) {
    for (let i = 0; i < v.keyedOrder.length; i++) {
      const entry = v.keyedRows.get(v.keyedOrder[i]!);
      if (entry) {
        const found = getFirstHostNode(entry.inst);
        if (found > 0) return found;
      }
    }
  }
  for (let i = 0; i < v.children.length; i++) {
    const found = getFirstHostNode(v.children[i]);
    if (found > 0) return found;
  }
  return 0;
}

function collectHostNodes(v: VNodeInstance, out: number[]): void {
  if (v.kind === "portal") return;
  if (v.hostNode > 0) {
    out.push(v.hostNode);
    return;
  }
  if (v.keyedOrder && v.keyedRows && v.keyedOrder.length > 0) {
    for (let i = 0; i < v.keyedOrder.length; i++) {
      const entry = v.keyedRows.get(v.keyedOrder[i]!);
      if (entry) {
        collectHostNodes(entry.inst, out);
      }
    }
  }
  for (let i = 0; i < v.children.length; i++) {
    collectHostNodes(v.children[i]!, out);
  }
}

function detachVInstHostNodes(parentNode: number, v: VNodeInstance): void {
  const nodes: number[] = [];
  collectHostNodes(v, nodes);
  for (let i = 0; i < nodes.length; i++) {
    __pui_remove(parentNode, nodes[i]!);
  }
}

function attachVInstHostNodes(parentNode: number, v: VNodeInstance, anchor: number): void {
  const nodes: number[] = [];
  collectHostNodes(v, nodes);
  for (let i = 0; i < nodes.length; i++) {
    __pui_insert(parentNode, nodes[i]!, anchor);
  }
}

interface SessionState<M = any> {
  overlayRootNode: number;
  pendingDefers: VNodeInstance[];
  activeCarrier: RootCarrier | null;
  onError?: (error: Error, info: ErrorInfo) => void;
  rootVInst: VNodeInstance | null;
  rootCompCtx: ComponentExecContext;
  lastCheckpointText: string;
  lastWorkspaceSnap: number[][];
  currentTick: number;
  checkpointRequested: boolean;
  appConfig?: AppConfig<M>;
}

const session: SessionState = {
  overlayRootNode: 0,
  pendingDefers: [],
  activeCarrier: null,
  onError: undefined,
  rootVInst: null,
  rootCompCtx: { hooks: [], hookCursor: 0 },
  lastCheckpointText: "",
  lastWorkspaceSnap: [],
  currentTick: 0,
  checkpointRequested: false,
  appConfig: undefined,
};

export function __pui_getOverlayRoot(): number {
  if (session.overlayRootNode > 0) return session.overlayRootNode;
  const id = __pui_createNodeOnly(NODE_VIEW);
  __pui_prop(id, PROP_ID.posType, 1); // absolute full-screen overlay
  __pui_prop(id, PROP_ID.insetT, 0);
  __pui_prop(id, PROP_ID.insetL, 0);
  __pui_prop(id, PROP_ID.insetR, 0);
  __pui_prop(id, PROP_ID.insetB, 0);
  __pui_prop(id, PROP_ID.zIndex, 1000);
  __pui_prop(id, PROP_ID.hitPass, 1);
  __pui_insert(ROOT_NODE_ID, id, 0);
  __pui_setNodeParent(id, ROOT_NODE_ID);
  session.overlayRootNode = id;
  return id;
}

function destroyVInst(v: VNodeInstance, destroyHostRoot = true): void {
  if (v.trappedScopeId > 0) {
    __pui_popFocusScope(v.trappedScopeId);
    v.trappedScopeId = 0;
  }

  if (v.compCtx) {
    for (let i = 0; i < v.compCtx.hooks.length; i++) {
      __pui_freeInst(v.compCtx.hooks[i]!.instId);
    }
    v.compCtx = null;
  }

  if (v.branchMap) {
    for (const bInst of v.branchMap.values()) {
      // Hidden keepAlive branches are detached from parent, so always destroy their host nodes!
      destroyVInst(bInst, true);
    }
    v.branchMap.clear();
    v.branchMap = null;
  }

  if (v.keyedRows) {
    for (const entry of v.keyedRows.values()) {
      destroyVInst(entry.inst, destroyHostRoot);
    }
    v.keyedRows.clear();
    v.keyedRows = null;
    v.keyedOrder = null;
  }

  if (v.kind === "defer") {
    const idx = session.pendingDefers.indexOf(v);
    if (idx >= 0) session.pendingDefers.splice(idx, 1);
  }

  // Clean up child registrations (hit table, text input, scroll, component hooks)
  const childDestroyHost = v.hostNode > 0 ? false : destroyHostRoot;
  for (let i = 0; i < v.children.length; i++) {
    destroyVInst(v.children[i]!, v.kind === "portal" ? true : childDestroyHost);
  }
  v.children.length = 0;

  if (v.innerNode > 0) {
    __pui_unbindNode(v.innerNode);
    v.innerNode = 0;
  }

  if (v.hostNode > 0) {
    __pui_unregisterTextInput(v.hostNode);
    __pui_unregisterScrollContainer(v.hostNode);
    __pui_unbindNode(v.hostNode);
    if (destroyHostRoot) {
      __pui_destroy(v.hostNode);
    }
    v.hostNode = 0;
  }
}

function flattenTextChildren(node: TextChild | readonly TextChild[] | undefined): string {
  if (node === null || node === undefined || typeof node === "boolean") return "";
  if (typeof node === "string") return node;
  if (typeof node === "number") return String(node);
  if (Array.isArray(node)) {
    let out = "";
    for (let i = 0; i < node.length; i++) {
      out += flattenTextChildren(node[i]);
    }
    return out;
  }
  const el = node as PuiElement;
  if (el && el.__puiElement) {
    return flattenTextChildren(el.props.children as TextChild);
  }
  return "";
}

function flattenChildNodes(raw: PuiNode, out: PuiNode[]): void {
  if (raw === null || raw === undefined || typeof raw === "boolean") return;
  if (Array.isArray(raw)) {
    for (let i = 0; i < raw.length; i++) {
      flattenChildNodes(raw[i], out);
    }
    return;
  }
  if (typeof raw === "object" && (raw as PuiElement).__puiElement && (raw as PuiElement).type === Fragment) {
    flattenChildNodes((raw as PuiElement).props.children as PuiNode, out);
    return;
  }
  out.push(raw);
}

function applyElementCommonProps(
  v: VNodeInstance,
  nodeId: number,
  props: Record<string, unknown>,
  focusCtx: FocusInherited,
  forceFocusable = false,
): void {
  __pui_recordBindingEval();

  // 1. Style class -> integer styleId slot cache
  const cls = props.class as string | undefined;
  const sid = cls ? __pui_styleId(cls) : STYLE_NONE;
  if (v.lastStyleId !== sid) {
    if (!(v.lastStyleId === -2 && sid === STYLE_NONE)) {
      __pui_style(nodeId, sid);
    }
    v.lastStyleId = sid;
  }

  // 2. Dynamic `style={{ ... }}` numeric/color props -> per-key scalar slot cache
  const styleObj = props.style as StyleProps | undefined;
  if (styleObj) {
    if (!v.lastStyleProps) v.lastStyleProps = {};
    const keys = Object.keys(styleObj) as Array<keyof StyleProps>;
    for (let i = 0; i < keys.length; i++) {
      const k = keys[i]!;
      const propId = PROP_ID[k];
      const nextVal = styleObj[k];
      if (propId !== undefined && typeof nextVal === "number") {
        if (!Object.is(v.lastStyleProps[k], nextVal)) {
          v.lastStyleProps[k] = nextVal;
          __pui_prop(nodeId, propId, nextVal);
        }
      }
    }
  }

  // 3. Debug name, HitRect, Focusable
  __pui_setNodeDebugName(nodeId, props.debugName as string | undefined);
  __pui_setNodeHitRect(nodeId, props.hitRect as any);
  const isFocusable = forceFocusable || Boolean(props.focusable);
  __pui_setNodeFocusable(nodeId, isFocusable, focusCtx.scopeId, focusCtx.gridCols);

  // 4. Event handlers wrapped in dispatch phase
  let mask = 0;
  const handlers: BoundNodeHandlers = {};

  if (typeof props.onPress === "function") {
    const fn = props.onPress as () => void;
    mask |= EVT_PRESS;
    handlers.onPress = () => __pui_withDispatchPhase(fn);
  }
  if (typeof props.onLongPress === "function") {
    const fn = props.onLongPress as () => void;
    mask |= EVT_LONG_PRESS;
    handlers.onLongPress = () => __pui_withDispatchPhase(fn);
  }
  if (typeof props.onPanStart === "function") {
    const fn = props.onPanStart as (e: any) => void;
    mask |= EVT_PAN_START;
    handlers.onPanStart = (e) => __pui_withDispatchPhase(() => fn(e));
  }
  if (typeof props.onPanMove === "function") {
    const fn = props.onPanMove as (e: any) => void;
    mask |= EVT_PAN_MOVE;
    handlers.onPanMove = (e) => __pui_withDispatchPhase(() => fn(e));
  }
  if (typeof props.onPanEnd === "function") {
    const fn = props.onPanEnd as (e: any) => void;
    mask |= EVT_PAN_END;
    handlers.onPanEnd = (e) => __pui_withDispatchPhase(() => fn(e));
  }
  if (typeof props.onSwipe === "function") {
    const fn = props.onSwipe as (d: any, e: any) => void;
    mask |= EVT_SWIPE;
    handlers.onSwipe = (d, e) => __pui_withDispatchPhase(() => fn(d, e));
  }
  if (typeof props.onFocus === "function") {
    const fn = props.onFocus as () => void;
    mask |= EVT_FOCUS;
    handlers.onFocus = () => __pui_withDispatchPhase(fn);
  }
  if (typeof props.onBlur === "function") {
    const fn = props.onBlur as () => void;
    mask |= EVT_BLUR;
    handlers.onBlur = () => __pui_withDispatchPhase(fn);
  }
  if (typeof props.onInput === "function") {
    const fn = props.onInput as (val: string) => void;
    mask |= EVT_INPUT;
    handlers.onInput = (val) => __pui_withDispatchPhase(() => fn(val));
  }
  if (typeof props.onSubmit === "function") {
    const fn = props.onSubmit as (val: string) => void;
    mask |= EVT_SUBMIT;
    handlers.onSubmit = (val) => __pui_withDispatchPhase(() => fn(val));
  }
  if (typeof props.onScroll === "function") {
    const fn = props.onScroll as (off: number) => void;
    mask |= EVT_SCROLL;
    handlers.onScroll = (off) => __pui_withDispatchPhase(() => fn(off));
  }
  if (typeof props.onEndReached === "function") {
    const fn = props.onEndReached as (off: number) => void;
    mask |= EVT_END_REACHED;
    handlers.onEndReached = (off) => __pui_withDispatchPhase(() => fn(off));
  }

  __pui_bindJsHandlers(nodeId, mask, mask !== 0 ? handlers : null);
}

export function __pui_resolveTextureHandle(src: string | number): number {
  if (typeof src === "number") return src;
  if (!src) return -1;
  const custom = globalThis.ui?.__pui_textures?.[src];
  if (custom !== undefined) return custom;
  return (fnv1a32(src) & 0x7fff) + 1;
}

function reconcileChildList(
  parentNode: number,
  oldChildren: VNodeInstance[],
  rawChildren: PuiNode,
  endAnchor: number,
  focusCtx: FocusInherited,
): VNodeInstance[] {
  const flat: PuiNode[] = [];
  flattenChildNodes(rawChildren, flat);

  const newLen = flat.length;
  const oldLen = oldChildren.length;

  // Trim excess old children from the end first
  if (oldLen > newLen) {
    for (let i = oldLen - 1; i >= newLen; i--) {
      destroyVInst(oldChildren[i]!, true);
    }
  }

  const next = new Array<VNodeInstance>(newLen);
  // Walk backwards so `cursorAnchor` is always accurate for newly inserted siblings!
  let cursorAnchor = endAnchor;
  for (let i = newLen - 1; i >= 0; i--) {
    const prev = i < oldLen ? oldChildren[i]! : null;
    const updated = reconcileNode(parentNode, prev, flat[i], cursorAnchor, focusCtx);
    next[i] = updated;
    const firstNode = getFirstHostNode(updated);
    if (firstNode > 0) {
      cursorAnchor = firstNode;
    }
  }
  return next;
}

function reconcileKeyedFor<T>(
  parentNode: number,
  v: VNodeInstance,
  props: ForProps<T>,
  endAnchor: number,
  focusCtx: FocusInherited,
): VNodeInstance {
  if (!v.keyedRows) {
    v.keyedRows = new Map();
    v.keyedOrder = [];
  }

  const carrier = session.activeCarrier ?? { active: true, value: null };
  const baseLens: LensPath =
    props.each !== null && typeof props.each === "object" && (props.each as any)[LENS_PATH_SYMBOL]
      ? ((props.each as any)[LENS_PATH_SYMBOL] as LensPath)
      : isIndexView<T>(props.each) &&
          props.each.source !== null &&
          typeof props.each.source === "object" &&
          (props.each.source as any)[LENS_PATH_SYMBOL]
        ? ((props.each.source as any)[LENS_PATH_SYMBOL] as LensPath)
        : [];

  interface CandidateRow {
    item: Focus<T>;
    origIndex: number;
    key: number | string;
  }

  const rows: CandidateRow[] = [];
  iterateSource(props.each, (rawElem, origIdx, viewIdx) => {
    if (props.where && !props.where(rawElem, viewIdx)) {
      return;
    }
    const rawUnwrapped = unwrapModelValue(rawElem);
    const k = props.key(rawElem, viewIdx);
    const keyedFocus =
      rawUnwrapped !== null && typeof rawUnwrapped === "object"
        ? createFocusProxy(
            rawUnwrapped as T,
            [
              ...baseLens,
              {
                kind: "key",
                key: k,
                indexHint: origIdx,
                keyFn: (cand, idx) => props.key(cand, idx),
              },
            ],
            carrier,
          )
        : rawElem;
    rows.push({ item: keyedFocus, origIndex: origIdx, key: k });
  });

  if (props.order && rows.length > 1) {
    rows.sort((a, b) => props.order!(a.item, b.item));
  }

  // Handle fallback when list is empty
  if (rows.length === 0) {
    for (const entry of v.keyedRows.values()) {
      destroyVInst(entry.inst, true);
    }
    v.keyedRows.clear();
    v.keyedOrder!.length = 0;

    if (props.fallback !== undefined) {
      const fb = reconcileNode(
        parentNode,
        v.children[0] ?? null,
        props.fallback,
        endAnchor,
        focusCtx,
      );
      v.children = [fb];
    } else if (v.children.length > 0) {
      for (let i = 0; i < v.children.length; i++) destroyVInst(v.children[i]!, true);
      v.children.length = 0;
    }
    return v;
  }

  // Clear fallback if previously active
  if (v.children.length > 0) {
    for (let i = 0; i < v.children.length; i++) destroyVInst(v.children[i]!, true);
    v.children.length = 0;
  }

  // Check duplicate keys (`programming-model.md` Section 8)
  const seenKeys = new Map<number | string, number>();
  for (let i = 0; i < rows.length; i++) {
    const k = rows[i]!.key;
    const prevIdx = seenKeys.get(k);
    if (prevIdx !== undefined) {
      throw new Error(
        `Perceus-UI: duplicate key "${String(k)}" in <For> at indices ${prevIdx} and ${i}`,
      );
    }
    seenKeys.set(k, i);
  }

  const oldOrder = v.keyedOrder!;
  const rowMap = v.keyedRows;

  // Unmount removed keys
  for (let i = 0; i < oldOrder.length; i++) {
    const oldKey = oldOrder[i]!;
    if (!seenKeys.has(oldKey)) {
      const removed = rowMap.get(oldKey);
      if (removed) {
        destroyVInst(removed.inst, true);
        rowMap.delete(oldKey);
      }
    }
  }

  // Build old-index array for kept keys & compute LIS minimal moves
  const oldKeyToKeptPos = new Map<number | string, number>();
  let keptCounter = 0;
  for (let i = 0; i < oldOrder.length; i++) {
    const ok = oldOrder[i]!;
    if (seenKeys.has(ok)) {
      oldKeyToKeptPos.set(ok, keptCounter++);
    }
  }

  const newLen = rows.length;
  const oldPosForNew = new Int32Array(newLen).fill(-1);
  let moved = false;
  let maxPosSoFar = -1;
  for (let i = 0; i < newLen; i++) {
    const kp = oldKeyToKeptPos.get(rows[i]!.key);
    if (kp !== undefined) {
      oldPosForNew[i] = kp;
      if (kp < maxPosSoFar) moved = true;
      else maxPosSoFar = kp;
    }
  }

  const inLis = new Uint8Array(newLen);
  if (moved) {
    const pilesVal: number[] = [];
    const pilesIdx: number[] = [];
    const pred = new Int32Array(newLen).fill(-1);
    for (let i = 0; i < newLen; i++) {
      const val = oldPosForNew[i]!;
      if (val < 0) continue;
      let lo = 0;
      let hi = pilesVal.length;
      while (lo < hi) {
        const mid = (lo + hi) >>> 1;
        if (pilesVal[mid]! < val) lo = mid + 1;
        else hi = mid;
      }
      pilesVal[lo] = val;
      pilesIdx[lo] = i;
      pred[i] = lo > 0 ? pilesIdx[lo - 1]! : -1;
    }
    let cur = pilesIdx.length > 0 ? pilesIdx[pilesIdx.length - 1]! : -1;
    while (cur >= 0) {
      inLis[cur] = 1;
      cur = pred[cur]!;
    }
  }

  const nextOrder = new Array<number | string>(newLen);
  if (oldOrder.length === 0) {
    for (let i = 0; i < newLen; i++) {
      const row = rows[i]!;
      nextOrder[i] = row.key;
      const rendered = props.children(row.item, i);
      const mounted = reconcileNode(parentNode, null, rendered, endAnchor, focusCtx);
      rowMap.set(row.key, { inst: mounted, key: row.key });
    }
    v.keyedOrder = nextOrder;
    return v;
  }

  let cursorAnchor = endAnchor;

  for (let i = newLen - 1; i >= 0; i--) {
    const row = rows[i]!;
    nextOrder[i] = row.key;
    const rendered = props.children(row.item, i);
    const existing = rowMap.get(row.key);

    if (!existing) {
      const mounted = reconcileNode(parentNode, null, rendered, cursorAnchor, focusCtx);
      rowMap.set(row.key, { inst: mounted, key: row.key });
      const first = getFirstHostNode(mounted);
      if (first > 0) cursorAnchor = first;
    } else {
      const patched = reconcileNode(parentNode, existing.inst, rendered, cursorAnchor, focusCtx);
      existing.inst = patched;
      if (moved && inLis[i] === 0) {
        attachVInstHostNodes(parentNode, patched, cursorAnchor);
      }
      const first = getFirstHostNode(patched);
      if (first > 0) cursorAnchor = first;
    }
  }

  v.keyedOrder = nextOrder;
  return v;
}

function reconcileNode(
  parentNode: number,
  oldV: VNodeInstance | null,
  rawNode: PuiNode,
  anchor: number,
  focusCtx: FocusInherited,
): VNodeInstance {
  // 1. Null / undefined / boolean -> empty placeholder
  if (rawNode === null || rawNode === undefined || typeof rawNode === "boolean") {
    if (oldV) {
      if (oldV.kind === "empty") return oldV;
      destroyVInst(oldV, true);
    }
    return createEmptyVInst("empty");
  }

  // 2. Raw string or number leaf outside `<Text>`
  if (typeof rawNode === "string" || typeof rawNode === "number") {
    const str = String(rawNode);
    if (oldV && oldV.kind === "text_leaf") {
      if (oldV.lastText !== str) {
        __pui_text(oldV.hostNode, str);
        oldV.lastText = str;
      }
      return oldV;
    }
    if (oldV) destroyVInst(oldV, true);
    const inst = createEmptyVInst("text_leaf");
    const nid = __pui_create(NODE_TEXT, parentNode, anchor, STYLE_NONE);
    __pui_setNodeParent(nid, parentNode);
    __pui_text(nid, str);
    inst.hostNode = nid;
    inst.lastText = str;
    return inst;
  }

  // 3. Array fragment
  if (Array.isArray(rawNode)) {
    const inst =
      oldV && oldV.kind === "fragment"
        ? oldV
        : (oldV && destroyVInst(oldV, true), createEmptyVInst("fragment"));
    inst.children = reconcileChildList(parentNode, inst.children, rawNode, anchor, focusCtx);
    return inst;
  }

  const el = rawNode as PuiElement;
  const type = el.type;
  const props = el.props;

  if (type === Fragment) {
    const inst =
      oldV && oldV.kind === "fragment"
        ? oldV
        : (oldV && destroyVInst(oldV, true), createEmptyVInst("fragment"));
    inst.children = reconcileChildList(
      parentNode,
      inst.children,
      props.children as PuiNode,
      anchor,
      focusCtx,
    );
    return inst;
  }

  // Unwrap intrinsic tags when referenced as functions (`<View>` calls `jsx(View, props)`)
  const intrinsicTag =
    typeof type === "string"
      ? type
      : typeof (type as any).__puiIntrinsic === "string"
        ? ((type as any).__puiIntrinsic as string)
        : null;

  // 4. Built-in host elements
  if (
    intrinsicTag === "__pui_view" ||
    intrinsicTag === "__pui_text" ||
    intrinsicTag === "__pui_image" ||
    intrinsicTag === "__pui_text_input" ||
    intrinsicTag === "__pui_scroll" ||
    intrinsicTag === "__pui_sprite" ||
    intrinsicTag === "__pui_surface"
  ) {
    let inst: VNodeInstance;
    if (oldV && oldV.kind === "host" && oldV.tag === intrinsicTag) {
      inst = oldV;
    } else {
      if (oldV) destroyVInst(oldV, true);
      inst = createEmptyVInst("host", intrinsicTag);
      const hostType =
        intrinsicTag === "__pui_text"
          ? NODE_TEXT
          : intrinsicTag === "__pui_image" || intrinsicTag === "__pui_sprite"
            ? NODE_IMAGE
            : intrinsicTag === "__pui_surface"
              ? NODE_SURFACE
              : NODE_VIEW;
      const nid = __pui_create(hostType, parentNode, anchor, STYLE_NONE);
      __pui_setNodeParent(nid, parentNode);
      inst.hostNode = nid;

      if (intrinsicTag === "__pui_text_input") {
        const innerTxt = __pui_create(NODE_TEXT, nid, 0, STYLE_NONE);
        __pui_setNodeParent(innerTxt, nid);
        inst.innerNode = innerTxt;
      } else if (intrinsicTag === "__pui_scroll") {
        __pui_prop(nid, PROP_ID.overflow, 1); // overflow-hidden viewport
        const innerContent = __pui_create(NODE_VIEW, nid, 0, STYLE_NONE);
        __pui_setNodeParent(innerContent, nid);
        inst.innerNode = innerContent;
      }
    }

    const nid = inst.hostNode;
    applyElementCommonProps(
      inst,
      nid,
      props,
      focusCtx,
      intrinsicTag === "__pui_text_input" && !props.disabled,
    );

    if (intrinsicTag === "__pui_text") {
      const txt = flattenTextChildren(props.children as TextChild);
      if (inst.lastText !== txt) {
        __pui_text(nid, txt);
        inst.lastText = txt;
      }
    } else if (intrinsicTag === "__pui_image" || intrinsicTag === "__pui_sprite") {
      const tex = __pui_resolveTextureHandle((props.src as string | number) ?? -1);
      if (inst.lastImageTex !== tex) {
        __pui_image(nid, tex);
        inst.lastImageTex = tex;
      }
      if (typeof props.width === "number") __pui_prop(nid, PROP_ID.width, props.width);
      if (typeof props.height === "number") __pui_prop(nid, PROP_ID.height, props.height);
    } else if (intrinsicTag === "__pui_text_input") {
      const val = typeof props.value === "string" ? props.value : "";
      inst.textInputVal = val;
      const display =
        val.length > 0
          ? props.password
            ? "•".repeat(val.length)
            : val
          : typeof props.placeholder === "string"
            ? props.placeholder
            : "";
      if (inst.lastText !== display) {
        __pui_text(inst.innerNode, display);
        inst.lastText = display;
      }
      __pui_registerTextInput(
        nid,
        () => inst.textInputVal,
        props.maxLength as number | undefined,
        Boolean(props.disabled),
      );
    } else if (intrinsicTag === "__pui_scroll") {
      const dir = (props.direction as string | undefined) ?? "vertical";
      const horizontal = dir === "horizontal";
      const contentSize = horizontal
        ? ((props.contentWidth as number | undefined) ?? 600)
        : ((props.contentHeight as number | undefined) ?? 600);
      const viewportSize = horizontal
        ? ((props.viewportWidth as number | undefined) ??
          (globalThis.ui?.__viewport.w ?? 466))
        : ((props.viewportHeight as number | undefined) ??
          (globalThis.ui?.__viewport.h ?? 466));
      __pui_registerScrollContainer(
        nid,
        inst.innerNode,
        horizontal,
        Math.max(0, contentSize - viewportSize),
        (props.endReachedThreshold as number | undefined) ?? 24,
        (props.initialOffset as number | undefined) ?? 0,
      );
      inst.children = reconcileChildList(
        inst.innerNode,
        inst.children,
        props.children as PuiNode,
        0,
        focusCtx,
      );
    } else {
      // `View` or `Surface`
      if (intrinsicTag === "__pui_surface") {
        if (typeof props.width === "number") __pui_prop(nid, PROP_ID.width, props.width);
        if (typeof props.height === "number") __pui_prop(nid, PROP_ID.height, props.height);
      }
      inst.children = reconcileChildList(
        nid,
        inst.children,
        props.children as PuiNode,
        0,
        focusCtx,
      );
    }

    return inst;
  }

  // 5. Control-flow & region tags
  const regionTag =
    type === Show
      ? "__pui_show"
      : type === Switch
        ? "__pui_switch"
        : type === For
          ? "__pui_for"
          : type === Index
            ? "__pui_index"
            : type === Portal
              ? "__pui_portal"
              : type === Defer
                ? "__pui_defer"
                : type === ErrorBoundary
                  ? "__pui_error_boundary"
                  : type === __pui_FocusRegion
                    ? "__pui_focus_region"
                    : typeof type === "string"
                      ? type
                      : null;

  if (regionTag === "__pui_show") {
    const inst =
      oldV && oldV.kind === "show"
        ? oldV
        : (oldV && destroyVInst(oldV, true), createEmptyVInst("show"));
    const whenVal = props.when;
    const cond = Boolean(whenVal);
    const keepAlive = Boolean(props.keepAlive);
    const targetBranch = cond ? 1 : props.fallback !== undefined ? 0 : -1;

    const renderBranch = (b: number): PuiNode => {
      if (b === 1) {
        const ch = props.children;
        return typeof ch === "function" ? (ch as (v: any) => PuiNode)(whenVal) : (ch as PuiNode);
      }
      return (props.fallback as PuiNode) ?? null;
    };

    if (keepAlive) {
      if (!inst.branchMap) inst.branchMap = new Map();
      if (inst.activeBranch !== targetBranch) {
        if (inst.activeBranch >= 0) {
          const prevB = inst.branchMap.get(inst.activeBranch);
          if (prevB) detachVInstHostNodes(parentNode, prevB);
        }
        inst.activeBranch = targetBranch;
        if (targetBranch >= 0) {
          const cached = inst.branchMap.get(targetBranch) ?? null;
          if (cached) {
            attachVInstHostNodes(parentNode, cached, anchor);
          }
          const updated = reconcileNode(
            parentNode,
            cached,
            renderBranch(targetBranch),
            anchor,
            focusCtx,
          );
          inst.branchMap.set(targetBranch, updated);
          inst.children = [updated];
        } else {
          inst.children = [];
        }
      } else if (targetBranch >= 0) {
        const cached = inst.branchMap.get(targetBranch) ?? null;
        const updated = reconcileNode(
          parentNode,
          cached,
          renderBranch(targetBranch),
          anchor,
          focusCtx,
        );
        inst.branchMap.set(targetBranch, updated);
        inst.children = [updated];
      }
      return inst;
    }

    if (inst.activeBranch !== targetBranch) {
      if (inst.children.length > 0) {
        destroyVInst(inst.children[0]!, true);
        inst.children = [];
      }
      inst.activeBranch = targetBranch;
    }
    if (targetBranch >= 0) {
      const updated = reconcileNode(
        parentNode,
        inst.children[0] ?? null,
        renderBranch(targetBranch),
        anchor,
        focusCtx,
      );
      inst.children = [updated];
    }
    return inst;
  }

  if (regionTag === "__pui_switch") {
    const inst =
      oldV && oldV.kind === "switch"
        ? oldV
        : (oldV && destroyVInst(oldV, true), createEmptyVInst("switch"));
    const flatMatches: PuiNode[] = [];
    flattenChildNodes(props.children as PuiNode, flatMatches);

    let chosenIdx = -1;
    let chosenContent: PuiNode = null;
    let keepAlive = false;

    for (let i = 0; i < flatMatches.length; i++) {
      const m = flatMatches[i] as PuiElement;
      if (m && m.__puiElement && (m.type === Match || m.type === "__pui_match")) {
        if (m.props.keepAlive) keepAlive = true;
        if (Boolean(m.props.when)) {
          chosenIdx = i;
          const ch = m.props.children;
          chosenContent =
            typeof ch === "function" ? (ch as (v: any) => PuiNode)(m.props.when) : (ch as PuiNode);
          break;
        }
      }
    }

    if (chosenIdx === -1 && props.fallback !== undefined) {
      chosenIdx = 999999;
      chosenContent = props.fallback as PuiNode;
    }

    if (keepAlive) {
      if (!inst.branchMap) inst.branchMap = new Map();
      if (inst.activeBranch !== chosenIdx) {
        if (inst.activeBranch >= 0) {
          const prevB = inst.branchMap.get(inst.activeBranch);
          if (prevB) detachVInstHostNodes(parentNode, prevB);
        }
        inst.activeBranch = chosenIdx;
        if (chosenIdx >= 0) {
          const cached = inst.branchMap.get(chosenIdx) ?? null;
          if (cached) attachVInstHostNodes(parentNode, cached, anchor);
          const updated = reconcileNode(parentNode, cached, chosenContent, anchor, focusCtx);
          inst.branchMap.set(chosenIdx, updated);
          inst.children = [updated];
        } else {
          inst.children = [];
        }
      } else if (chosenIdx >= 0) {
        const cached = inst.branchMap.get(chosenIdx) ?? null;
        const updated = reconcileNode(parentNode, cached, chosenContent, anchor, focusCtx);
        inst.branchMap.set(chosenIdx, updated);
        inst.children = [updated];
      }
      return inst;
    }

    if (inst.activeBranch !== chosenIdx) {
      if (inst.children.length > 0) {
        destroyVInst(inst.children[0]!, true);
        inst.children = [];
      }
      inst.activeBranch = chosenIdx;
    }
    if (chosenIdx >= 0) {
      const updated = reconcileNode(
        parentNode,
        inst.children[0] ?? null,
        chosenContent,
        anchor,
        focusCtx,
      );
      inst.children = [updated];
    }
    return inst;
  }

  if (regionTag === "__pui_for") {
    const inst =
      oldV && oldV.kind === "for"
        ? oldV
        : (oldV && destroyVInst(oldV, true), createEmptyVInst("for"));
    return reconcileKeyedFor(parentNode, inst, props as unknown as ForProps<any>, anchor, focusCtx);
  }

  if (regionTag === "__pui_index") {
    const inst =
      oldV && oldV.kind === "index"
        ? oldV
        : (oldV && destroyVInst(oldV, true), createEmptyVInst("index"));
    const source = props.each;
    const renderFn = props.children as (item: any, index: number) => PuiNode;

    const items: any[] = [];
    if (ArrayBuffer.isView(source)) {
      const ta = source as unknown as ArrayLike<number>;
      for (let i = 0; i < ta.length; i++) items.push(ta[i]!);
    } else if (isIndexView(source)) {
      iterateSource(source, (it) => items.push(it));
    } else if (source && typeof (source as any).length === "number") {
      const arr = source as ArrayLike<any>;
      for (let i = 0; i < arr.length; i++) items.push(arr[i]);
    }

    if (items.length === 0) {
      for (let i = 0; i < inst.children.length; i++) destroyVInst(inst.children[i]!, true);
      inst.children = [];
      if (props.fallback !== undefined) {
        inst.children = [reconcileNode(parentNode, null, props.fallback as PuiNode, anchor, focusCtx)];
      }
      return inst;
    }

    if (inst.children.length > items.length) {
      for (let i = inst.children.length - 1; i >= items.length; i--) {
        destroyVInst(inst.children[i]!, true);
      }
      inst.children.length = items.length;
    }

    let cursorAnchor = anchor;
    const next = new Array<VNodeInstance>(items.length);
    for (let i = items.length - 1; i >= 0; i--) {
      const prev = i < inst.children.length ? inst.children[i]! : null;
      const updated = reconcileNode(
        parentNode,
        prev,
        renderFn(items[i], i),
        cursorAnchor,
        focusCtx,
      );
      next[i] = updated;
      const first = getFirstHostNode(updated);
      if (first > 0) cursorAnchor = first;
    }
    inst.children = next;
    return inst;
  }

  if (regionTag === "__pui_portal") {
    const inst =
      oldV && oldV.kind === "portal"
        ? oldV
        : (oldV && destroyVInst(oldV, true), createEmptyVInst("portal"));
    const overlay = __pui_getOverlayRoot();
    inst.children = reconcileChildList(
      overlay,
      inst.children,
      props.children as PuiNode,
      0,
      focusCtx,
    );
    return inst;
  }

  if (regionTag === "__pui_defer") {
    let inst: VNodeInstance;
    if (oldV && oldV.kind === "defer") {
      inst = oldV;
    } else {
      if (oldV) destroyVInst(oldV, true);
      inst = createEmptyVInst("defer");
      const delay = Math.max(1, (props.delayFrames as number | undefined) ?? 1);
      inst.deferRemainingFrames = delay;
      inst.deferMounted = false;
      session.pendingDefers.push(inst);
    }

    if (!inst.deferMounted) {
      if (props.fallback !== undefined) {
        inst.children = [
          reconcileNode(
            parentNode,
            inst.children[0] ?? null,
            props.fallback as PuiNode,
            anchor,
            focusCtx,
          ),
        ];
      }
      return inst;
    }

    inst.children = reconcileChildList(
      parentNode,
      inst.children,
      props.children as PuiNode,
      anchor,
      focusCtx,
    );
    return inst;
  }

  if (regionTag === "__pui_error_boundary") {
    const inst =
      oldV && oldV.kind === "error_boundary"
        ? oldV
        : (oldV && destroyVInst(oldV, true), createEmptyVInst("error_boundary"));
    try {
      inst.children = reconcileChildList(
        parentNode,
        inst.children,
        props.children as PuiNode,
        anchor,
        focusCtx,
      );
    } catch (err) {
      const errorObj = err instanceof Error ? err : new Error(String(err));
      for (let i = 0; i < inst.children.length; i++) {
        destroyVInst(inst.children[i]!, true);
      }
      inst.children = [];
      session.onError?.(errorObj, { phase: "view", recovered: true });
      const fb = props.fallback;
      const fbNode =
        typeof fb === "function" ? (fb as (msg: string) => PuiNode)(errorObj.message) : (fb as PuiNode);
      inst.children = [reconcileNode(parentNode, null, fbNode, anchor, focusCtx)];
    }
    return inst;
  }

  if (regionTag === "__pui_focus_region") {
    let inst: VNodeInstance;
    const scopeId = (props.scopeId as number | undefined) ?? focusCtx.scopeId;
    const trap = Boolean(props.trap);
    const gridCols = (props.gridCols as number | undefined) ?? focusCtx.gridCols;

    if (oldV && oldV.kind === "focus_region") {
      inst = oldV;
    } else {
      if (oldV) destroyVInst(oldV, true);
      inst = createEmptyVInst("focus_region");
      if (trap && scopeId > 0) {
        __pui_pushFocusScope(scopeId);
        inst.trappedScopeId = scopeId;
      }
    }
    inst.children = reconcileChildList(parentNode, inst.children, props.children as PuiNode, anchor, {
      scopeId,
      gridCols,
    });
    return inst;
  }

  // 6. User Function Component (`function Row(props) { ... }`)
  if (typeof type === "function") {
    let inst: VNodeInstance;
    if (oldV && oldV.kind === "component" && oldV.tag === type) {
      inst = oldV;
    } else {
      if (oldV) destroyVInst(oldV, true);
      inst = createEmptyVInst("component", type);
      inst.compCtx = { hooks: [], hookCursor: 0 };
    }

    const prevCtx = activeComponentCtx;
    inst.compCtx!.hookCursor = 0;
    activeComponentCtx = inst.compCtx;
    let rendered: PuiNode;
    try {
      rendered = type(props);
    } finally {
      activeComponentCtx = prevCtx;
    }

    const child = reconcileNode(parentNode, inst.children[0] ?? null, rendered, anchor, focusCtx);
    inst.children = [child];
    return inst;
  }

  throw new Error(`Perceus-UI: unsupported JSX element type "${String(type)}"`);
}

function advancePendingDefers(): boolean {
  if (session.pendingDefers.length === 0) return false;
  // Budget up to 4 deferred regions per frame (`implementation.md` Section 6.3)
  let mountedThisFrame = 0;
  const remaining: VNodeInstance[] = [];

  for (let i = 0; i < session.pendingDefers.length; i++) {
    const d = session.pendingDefers[i]!;
    d.deferRemainingFrames -= 1;
    if (d.deferRemainingFrames <= 0 && mountedThisFrame < 4) {
      d.deferMounted = true;
      // Clear fallback before mounting real deferred children
      for (let j = 0; j < d.children.length; j++) {
        destroyVInst(d.children[j]!, true);
      }
      d.children = [];
      mountedThisFrame += 1;
    } else {
      remaining.push(d);
    }
  }

  session.pendingDefers = remaining;
  return mountedThisFrame > 0;
}

// ---------------------------------------------------------------------------
// Protocol v1 Application Driver (`defineApp` & `__pui_boot`)
// ---------------------------------------------------------------------------

export function __pui_resetAllKernelState(): void {
  if (session.rootVInst) {
    destroyVInst(session.rootVInst, false);
    session.rootVInst = null;
  }
  session.rootCompCtx = { hooks: [], hookCursor: 0 };
  session.overlayRootNode = 0;
  session.pendingDefers.length = 0;
  session.activeCarrier = null;
  session.lastCheckpointText = "";
  session.lastWorkspaceSnap = [];
  session.currentTick = 0;
  session.checkpointRequested = false;

  __pui_resetQueue();
  __pui_resetTimersAndSubs();
  __pui_resetPorts();
  __pui_resetInputState();
  __pui_resetRegions();
  __pui_resetSlots();
  __pui_installHostDriver(__pui_withDispatchPhase);
  __pui_resetHostOpState();
  __pui_resetWorkspacesToInitial();
  currentPhase = "idle";
}

export function createMountedProtocolApp<M>(appDef: AppDefinition<M>): PuiMountedApp<M> {
  __pui_installHostDriver(__pui_withDispatchPhase);
  const cfg = appDef.config;
  session.onError = cfg.onError;
  session.appConfig = cfg;

  __pui_configureQueue(cfg.maxQueueSize ?? 1024, cfg.queueOverflow ?? "drop-oldest");
  __pui_setQueueOverflowHandler((policy, maxCap) => {
    cfg.onError?.(
      new Error(`Message queue exceeded capacity ${maxCap} (policy: ${policy})`),
      { phase: "queue", recovered: policy === "drop-oldest" },
    );
  });
  __pui_setPortHooks((err) => {
    cfg.onError?.(err, { phase: "port", recovered: true });
  });

  const getTickHz = (): number => {
    const hz = globalThis.ui?.__tickHz ?? 60;
    return hz > 0 ? hz : 60;
  };

  const tickToMs = (tick: number): number => (tick * 1000) / getTickHz();

  const msToTickCeil = (ms: number): number => Math.ceil((ms * getTickHz()) / 1000 - 1e-9);

  let lastFailingTxName: string | undefined;
  let lastFailingTxArgs: readonly unknown[] | undefined;

  const mounted: PuiMountedApp<M> = {
    version: 1,
    schema: appDef.schemaHash,

    init(): M {
      const initialRaw = cfg.init();
      assertPlainData(initialRaw, "Model");
      const initial = deepFreezePlain(clone(initialRaw)) as M;
      session.lastCheckpointText = encode(initial);
      session.lastWorkspaceSnap = __pui_snapshotWorkspaces();
      return initial;
    },

    pre(
      tick: number,
      buttons: number,
      touches: Uint32Array | null,
      hits: Int32Array | null,
    ): number {
      __pui_resetFrameCost();
      session.currentTick = tick;
      __pui_setQueueLogTick(tick);
      const nowMs = tickToMs(tick);
      __pui_setSubClockMs(nowMs);

      let viewNeeded = false;

      __pui_withDispatchPhase(() => {
        if (__pui_hasPendingDeliveries()) {
          __pui_drainDeliveriesInPre();
        }
        __pui_fireDueTimersAndFrameSubs(nowMs);
        const inputDirtiedView = __pui_processFrameInput(nowMs, buttons, touches, hits);
        if (inputDirtiedView) viewNeeded = true;
      });

      if (advancePendingDefers()) {
        viewNeeded = true;
      }

      if (__pui_deferAdvanceInPre()) {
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
      if (session.checkpointRequested) {
        flags |= PRE_FLAG_CHECKPOINT;
        session.checkpointRequested = false;
      }
      return flags;
    },

    step(model: M): M {
      // Bounded drain policy (`implementation.md` Section 6.2): process only messages queued before `step` began
      const toDrain = __pui_queueSize();
      if (toDrain === 0) return model;

      __pui_recordMessages(toDrain);
      const devAtomic = cfg.devAtomic !== false;
      const prevPhase = currentPhase;
      currentPhase = "step";
      let curModel: M = model;

      try {
        for (let i = 0; i < toDrain; i++) {
          const msg: DequeuedMessage | null = __pui_popMessage();
          if (!msg) break;

          const txObj = txRegistry.get(msg.txId);
          if (!txObj) {
            throw new Error(`Perceus-UI: unknown transaction id ${msg.txId}`);
          }

          const args = __pui_unflattenMessageArgs(msg.argStart, msg.argCount);
          const checkResolved = resolveLensOnModel(curModel, msg.lens);
          if (!checkResolved.found) {
            __pui_recordDroppedRowMessage();
            continue;
          }

          // Copy-on-write per transaction (`Implementation §2.11`):
          // Every transaction runs on a private mutable clone of `curModel` so `curModel`
          // stays deeply frozen and a throwing transaction leaves `curModel` untouched!
          const workingRoot = clone(curModel) as M;
          const atomicWorkspaceBackup = __pui_snapshotWorkspaces();
          const resolvedWorking = resolveLensOnModel(workingRoot, msg.lens);
          if (!resolvedWorking.found) {
            __pui_recordDroppedRowMessage();
            continue;
          }

          const txCarrier: RootCarrier = { active: true, value: workingRoot };
          activeStepCarrier = txCarrier;
          __pui_fxBeginTx();
          try {
            const draft = createDraftProxy(resolvedWorking.slice, msg.lens, txCarrier);
            txObj.__puiApply(draft, args, kernelFxOutlet);
            assertPlainData(workingRoot, "Model");
            __pui_fxCommitTx();
            curModel = deepFreezePlain(workingRoot);
          } catch (txErr) {
            __pui_fxRollbackTx();
            __pui_restoreWorkspaces(atomicWorkspaceBackup);
            lastFailingTxName = __pui_getTxName(msg.txId);
            lastFailingTxArgs = args;
            if (devAtomic) {
              session.lastCheckpointText = encode(curModel);
              session.lastWorkspaceSnap = atomicWorkspaceBackup;
            }
            throw txErr;
          } finally {
            txCarrier.active = false;
            txCarrier.value = null;
            activeStepCarrier = null;
          }
        }

        __pui_compactQueueIfEmpty();
        return curModel;
      } finally {
        activeStepCarrier = null;
        currentPhase = prevPhase;
      }
    },

    view(model: M): void {
      const carrier: RootCarrier = { active: true, value: model };
      session.activeCarrier = carrier;
      const prevPhase = currentPhase;
      currentPhase = "view";

      try {
        const focusRoot = createFocusProxy(model, [], carrier);
        const prevCompCtx = activeComponentCtx;
        session.rootCompCtx.hookCursor = 0;
        activeComponentCtx = session.rootCompCtx;
        let rendered: PuiNode;
        try {
          rendered = cfg.view(focusRoot);
        } finally {
          activeComponentCtx = prevCompCtx;
        }
        session.rootVInst = reconcileNode(
          ROOT_NODE_ID,
          session.rootVInst,
          rendered,
          0,
          { scopeId: 0, gridCols: 0 },
        );

        // Reconcile declarative subscriptions (`Section 11`)
        if (cfg.subscriptions) {
          currentPhase = "subs";
          __pui_subBegin();
          cfg.subscriptions(focusRoot, referenceSubBuilder);
          __pui_subEnd();
        } else {
          __pui_subBegin();
          __pui_subEnd();
        }
      } catch (viewErr) {
        const err = viewErr instanceof Error ? viewErr : new Error(String(viewErr));
        cfg.onError?.(err, { phase: "view", recovered: false });
        if (!cfg.onError && /^PUI\d{3}:/.test(err.message)) {
          throw err;
        }
        // Show application-level error screen if no ErrorBoundary caught it (`implementation.md` 6.4)
        if (session.rootVInst) {
          destroyVInst(session.rootVInst, true);
          session.rootVInst = null;
        }
        const errNode = __pui_create(NODE_VIEW, ROOT_NODE_ID, 0, STYLE_NONE);
        const errTxt = __pui_create(NODE_TEXT, errNode, 0, STYLE_NONE);
        __pui_text(errTxt, `Error: ${err.message}`);
        const fallbackInst = createEmptyVInst("host", "__pui_view");
        fallbackInst.hostNode = errNode;
        session.rootVInst = fallbackInst;
      } finally {
        carrier.active = false;
        carrier.value = null;
        session.activeCarrier = null;
        currentPhase = prevPhase;
      }
    },

    checkpoint(model: M): void {
      session.lastCheckpointText = encode(model);
      session.lastWorkspaceSnap = __pui_snapshotWorkspaces();
    },

    post(): number {
      __pui_flushOps();
      __pui_flushPortsInPost();
      __pui_commitFrameCost();

      const nowMs = tickToMs(session.currentTick);
      const nextTick = session.currentTick + 1;
      const nextFrameMs = tickToMs(nextTick);

      if (
        __pui_queueSize() > 0 ||
        __pui_hasPendingDeliveries() ||
        __pui_hasGlobalLocalDirty() ||
        session.pendingDefers.length > 0
      ) {
        return nextTick;
      }

      const subWake = __pui_nextSubWakeMs(nextFrameMs);
      const inputWake = __pui_nextInputWakeMs(nowMs, nextFrameMs);

      let earliestMs: number | null = subWake;
      if (inputWake !== null && (earliestMs === null || inputWake < earliestMs)) {
        earliestMs = inputWake;
      }

      if (earliestMs === null) {
        return -1;
      }
      return Math.max(nextTick, msToTickCeil(earliestMs));
    },

    recover(message: string): M {
      __pui_restoreWorkspaces(session.lastWorkspaceSnap);
      const restoredRaw =
        session.lastCheckpointText.length > 0
          ? (decode<M>(session.lastCheckpointText) as M)
          : cfg.init();
      const restored = deepFreezePlain(restoredRaw);

      // Force full clean repaint on recovery (`implementation.md` Section 6.4)
      if (session.rootVInst) {
        destroyVInst(session.rootVInst, true);
        session.rootVInst = null;
      }
      for (let i = 0; i < session.rootCompCtx.hooks.length; i++) {
        __pui_freeInst(session.rootCompCtx.hooks[i]!.instId);
      }
      session.rootCompCtx = { hooks: [], hookCursor: 0 };

      cfg.onError?.(new Error(message), {
        phase: "step",
        transaction: lastFailingTxName,
        args: lastFailingTxArgs,
        recovered: true,
      });
      lastFailingTxName = undefined;
      lastFailingTxArgs = undefined;
      return restored;
    },

    deliver(request: number, ok: boolean, value: unknown): void {
      __pui_deliverRequest(request, ok, value);
    },

    encode(model: M): string {
      return encode(model);
    },

    decode(text: string): M {
      return deepFreezePlain(decode<M>(text) as M);
    },

    ...(typeof cfg.migrate === "function"
      ? {
          migrate(oldSchema: string, encodedText: string): M {
            const raw = JSON.parse(encodedText);
            const migrated = cfg.migrate!(parseOldVersionFromSchema(oldSchema), raw);
            assertPlainData(migrated, "Model");
            return deepFreezePlain(migrated);
          },
        }
      : {}),

    __pui_devtoolsSnapshot(): string {
      return buildDevtoolsSnapshotJson();
    },
  };

  return mounted;
}

function parseOldVersionFromSchema(oldSchema: string): number | string {
  const colon = oldSchema.indexOf(":");
  const prefix = colon >= 0 ? oldSchema.slice(0, colon) : oldSchema;
  if (/^-?\d+$/.test(prefix)) {
    return Number(prefix);
  }
  return prefix;
}

function formatLensPath(lens: LensPath): string {
  if (lens.length === 0) return "$";
  let out = "$";
  for (let i = 0; i < lens.length; i++) {
    const seg = lens[i]!;
    if (seg.kind === "field") {
      out += `.${seg.prop}`;
    } else if (seg.kind === "index") {
      out += `[${seg.index}]`;
    } else {
      out += `[key=${String(seg.key)}]`;
    }
  }
  return out;
}

function buildDevtoolsSnapshotJson(): string {
  const fc = __pui_getFrameCost();
  const rawMsgs = __pui_getDevMessages();
  const messages = new Array(rawMsgs.length);
  for (let i = 0; i < rawMsgs.length; i++) {
    const m = rawMsgs[i]!;
    messages[i] = {
      seq: m.seq,
      tick: m.tick,
      tx: m.txName,
      path: formatLensPath(m.lens),
      args: m.args,
      dirtyBits: m.dirtyBits ?? "0x0",
    };
  }
  __pui_clearDevMessages();
  return JSON.stringify({
    frameCost: {
      messages: fc.messages,
      bindingsEvaluated: fc.bindingsEvaluated,
      hostOps: fc.hostOps,
      nodesCreated: fc.nodesCreated,
      nodesDestroyed: fc.nodesDestroyed,
      droppedRowMessages: fc.droppedRowMessages,
    },
    messages,
  });
}

/**
 * Define a Perceus-UI v1 application (`programming-model.md` Section 2).
 * When evaluated under a live host (`globalThis.ui`), automatically registers via
 * `ui.__pui_mount(app)` unless deferred by `perceus-ui/test`.
 */
export function defineApp<M>(config: AppConfig<M>): AppDefinition<M> {
  const rawSchema = config.schema !== undefined ? String(config.schema) : "v1";
  const compiledSchema = (globalThis as { __pui_compiled_schema?: string }).__pui_compiled_schema;
  const schemaHash =
    typeof compiledSchema === "string" && compiledSchema.length > 0
      ? compiledSchema
      : `${rawSchema}:${fnv1a32(rawSchema).toString(16).padStart(8, "0")}`;

  const appDef: AppDefinition<M> = Object.freeze({
    __puiApp: true as const,
    config,
    schemaHash,
  });
  session.appConfig = config as AppConfig<any>;

  const host = globalThis.ui as (typeof globalThis.ui & { __pui_testHarness?: boolean }) | undefined;
  if (
    host &&
    typeof host.__pui_mount === "function" &&
    !host.__pui_testHarness &&
    !globalThis.__pui_aot_compiled
  ) {
    __pui_resetAllKernelState();
    host.__pui_mount(createMountedProtocolApp(appDef));
  }

  return appDef;
}

// ---------------------------------------------------------------------------
// Compiled AOT Mode Kernel Entry (`__pui_boot`)
// ---------------------------------------------------------------------------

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
  readonly compiledStep?: (model: M) => M;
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
  readonly queueCapacity?: number;
  readonly eventDispatcher?: (
    groupId: number,
    armIndex: number,
    instId: number,
    arg0?: unknown,
    arg1?: unknown,
  ) => void;
}

export function __pui_callUserInit(): any {
  if (!session.appConfig) {
    throw new Error("Perceus-UI: defineApp(...) was not called before init()");
  }
  return session.appConfig.init();
}

/**
 * Boot an AOT-compiled Perceus-UI image directly over the flat typed-array kernel
 * and Linear Application Protocol v1 (`ui.__pui_mount(app)`).
 */
export function __pui_boot<M>(spec: AotBootSpec<M>): PuiMountedApp<M> {
  const savedAppCfg = session.appConfig;
  __pui_resetAllKernelState();
  session.appConfig = savedAppCfg;
  const onErrorFn = spec.onError ?? savedAppCfg?.onError;
  session.onError = onErrorFn;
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
    __pui_setAotEventDispatcher(spec.eventDispatcher);
  }
  __pui_setPortHooks((err) => {
    onErrorFn?.(err, { phase: "port", recovered: true });
  });

  const encodeFn = spec.encode ?? ((m: M) => encode(m));
  const decodeFn = spec.decode ?? ((t: string) => decode<M>(t) as M);
  let mountedOnce = false;

  const getTickHz = (): number => {
    const hz = globalThis.ui?.__tickHz ?? 60;
    return hz > 0 ? hz : 60;
  };
  const tickToMs = (tick: number): number => (tick * 1000) / getTickHz();
  const msToTickCeil = (ms: number): number => Math.ceil((ms * getTickHz()) / 1000 - 1e-9);

  const fallbackStep = (model: M): M => {
    const toDrain = __pui_queueSize();
    if (toDrain === 0) return model;
    __pui_recordMessages(toDrain);

    let cur = model;
    for (let i = 0; i < toDrain; i++) {
      const msg = __pui_popMessage();
      if (!msg) break;
      __pui_fxBeginTx();
      try {
        cur = spec.step ? spec.step(cur, msg.txId, msg.lens, msg.argStart, msg.argCount) : cur;
        __pui_fxCommitTx();
      } catch (err) {
        __pui_fxRollbackTx();
        throw err;
      }
    }
    __pui_compactQueueIfEmpty();
    return cur;
  };

  const fallbackView = (model: M): void => {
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
  };

  const fallbackCheckpoint = (model: M): void => {
    session.lastCheckpointText = encodeFn(model);
    session.lastWorkspaceSnap = __pui_snapshotWorkspaces();
  };

  const protocolApp: PuiMountedApp<M> = {
    version: 1,
    schema: spec.schema,

    init(): M {
      mountedOnce = false;
      const m = spec.init();
      if (!spec.compiledCheckpoint) {
        session.lastCheckpointText = encodeFn(m);
        session.lastWorkspaceSnap = __pui_snapshotWorkspaces();
      }
      return m;
    },

    pre(tick, buttons, touches, hits): number {
      __pui_resetFrameCost();
      session.currentTick = tick;
      __pui_setQueueLogTick(tick);
      const nowMs = tickToMs(tick);
      __pui_setSubClockMs(nowMs);

      let viewNeeded = false;
      __pui_withDispatchPhase(() => {
        if (__pui_hasPendingDeliveries()) {
          __pui_drainDeliveriesInPre();
        }
        __pui_fireDueTimersAndFrameSubs(nowMs);
        if (__pui_processFrameInput(nowMs, buttons, touches, hits)) {
          viewNeeded = true;
        }
      });

      if (__pui_deferAdvanceInPre()) {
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

    step: spec.compiledStep ?? fallbackStep,

    view: spec.compiledView ?? fallbackView,

    checkpoint: spec.compiledCheckpoint ?? fallbackCheckpoint,

    post(): number {
      __pui_flushOps();
      __pui_flushPortsInPost();
      __pui_commitFrameCost();

      const nowMs = tickToMs(session.currentTick);
      const nextTick = session.currentTick + 1;
      const nextFrameMs = tickToMs(nextTick);

      if (
        __pui_queueSize() > 0 ||
        __pui_hasPendingDeliveries() ||
        __pui_hasGlobalLocalDirty() ||
        __pui_deferHasPending()
      ) {
        return nextTick;
      }

      const subWake = __pui_nextSubWakeMs(nextFrameMs);
      const inputWake = __pui_nextInputWakeMs(nowMs, nextFrameMs);
      let earliestMs = subWake;
      if (inputWake !== null && (earliestMs === null || inputWake < earliestMs)) {
        earliestMs = inputWake;
      }
      return earliestMs === null ? -1 : Math.max(nextTick, msToTickCeil(earliestMs));
    },

    recover(message: string): M {
      __pui_fxRollbackTx();
      let restored: M;
      if (spec.onRecover) {
        restored = spec.onRecover(message);
      } else {
        __pui_restoreWorkspaces(session.lastWorkspaceSnap);
        mountedOnce = false;
        restored = decodeFn(session.lastCheckpointText);
      }
      onErrorFn?.(new Error(message), { phase: "step", recovered: true });
      return restored;
    },

    deliver(reqId, ok, val): void {
      __pui_deliverRequest(reqId, ok, val);
    },

    encode: encodeFn,

    decode: decodeFn,

    ...(typeof savedAppCfg?.migrate === "function"
      ? {
          migrate(oldSchema: string, encodedText: string): M {
            const raw = JSON.parse(encodedText);
            const migrated = savedAppCfg.migrate!(parseOldVersionFromSchema(oldSchema), raw);
            assertPlainData(migrated, "Model");
            return decodeFn(encode(migrated));
          },
        }
      : {}),

    __pui_devtoolsSnapshot(): string {
      return buildDevtoolsSnapshotJson();
    },
  };

  const host = globalThis.ui as (typeof globalThis.ui & { __pui_testHarness?: boolean }) | undefined;
  if (host && typeof host.__pui_mount === "function" && !host.__pui_testHarness) {
    host.__pui_mount(protocolApp);
  }
  return protocolApp;
}
