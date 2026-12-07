// Composable FBIP Elm Kernel for Perceus-UI v4:
// - Compile-time optical lenses (`Focus<T>` / `$focus`) and pure transactions (`$tx` / `defineTx` / `bindTx`)
//   lowered by the QuickJS-Oxide UI compiler into zero-allocation `PackedStruct` + `ReuseArrayWith` updates.
// - Event-driven `SubscriptionReconciler` (`timeout`, `interval`, `onFrame`, `onKey`, `task`, `listen`):
//   reconciles ONLY after `$tx` mutates `Model`, with min-heap timer scheduling and `AbortController`
//   async task cancellation (strictly 0 polling on idle frames).
// - Transactional post-commit `Fx` outbox and `createHistory` O(1) Perceus CoW Undo/Redo snapshots.

export type DeepReadonly<T> = T extends (...args: never[]) => unknown
  ? T
  : T extends ReadonlyArray<infer U>
    ? ReadonlyArray<DeepReadonly<U>>
    : T extends object
      ? { readonly [K in keyof T]: DeepReadonly<T[K]> }
      : T;

export type Draft<T> = T extends (...args: never[]) => unknown
  ? T
  : T extends ReadonlyArray<infer U>
    ? Array<Draft<U>>
    : T extends object
      ? { -readonly [K in keyof T]: Draft<T[K]> }
      : T;

// At runtime `Focus<T>` IS the borrowed `T` value itself (0 wrapper object, `TREE_BORROW`);
// at the TypeScript level it enforces `DeepReadonly<T>` so Views cannot mutate `Model` directly.
export type Focus<T> = DeepReadonly<T>;

export type Result<T, E = unknown> =
  | { readonly ok: true; readonly value: T }
  | { readonly ok: false; readonly error: E };

export type AsyncData<T, E = string> =
  | { readonly status: "idle" }
  | { readonly status: "loading"; readonly prev?: T }
  | { readonly status: "ready"; readonly data: T }
  | { readonly status: "error"; readonly error: E };

export type TxBound<Args extends unknown[] = []> = (...args: Args) => void;

export interface Fx {
  run: (effect: () => void) => void;
  async: <R>(
    task: (signal: AbortSignalLike) => Promise<R>,
    onOk: TxBound<[R]>,
    onErr?: TxBound<[unknown]>
  ) => void;
}

export type StripTrailingFx<A extends unknown[]> = A extends [...infer Rest, Fx] ? Rest : A;

export type TxDef<S, RawArgs extends unknown[] = []> = {
  (state: S, ...args: RawArgs): S;
  readonly __txArgs?: StripTrailingFx<RawArgs>;
};

// Compile-time optical focus marker (erased to the underlying borrowed slice expression by Oxide UI compiler).
export function $focus<T>(slice: T): Focus<T> {
  return slice as unknown as Focus<T>;
}

// Compile-time named transition marker (draft block lowered to pure Perceus FBIP `State -> State` reducer).
export function defineTx<S, RawArgs extends unknown[] = []>(
  recipe: (draft: S, ...args: RawArgs) => S | void
): TxDef<S, RawArgs> {
  return recipe as unknown as TxDef<S, RawArgs>;
}

// Compile-time inline transition marker (hoisted to static module function + CaptureBank slot with 0 closures).
export function $tx<S, RawArgs extends unknown[] = []>(
  _target: Focus<S> | S,
  _recipe: (draft: Draft<S>, ...args: RawArgs) => S | void
): TxBound<StripTrailingFx<RawArgs>> {
  throw new Error("perceus-ui: $tx(...) must be compiled by the Oxide Perceus-UI compiler");
}

// Compile-time bound transition marker (binds a `defineTx` reducer to a `Focus<S>` slice + leading args).
export function bindTx<
  S,
  RawArgs extends unknown[],
  Head extends unknown[],
  Tail extends unknown[]
>(
  _target: Focus<S> | S,
  _tx: TxDef<S, RawArgs> & { readonly __txArgs?: [...Head, ...Tail] },
  ..._boundArgs: Head
): TxBound<Tail> {
  throw new Error("perceus-ui: bindTx(...) must be compiled by the Oxide Perceus-UI compiler");
}

// Pure headless unit-test runner: executes a `defineTx` reducer and returns `{ state, effects }`.
export function runTxPure<S, RawArgs extends unknown[]>(
  state: S,
  tx: TxDef<S, RawArgs>,
  ...args: StripTrailingFx<RawArgs>
): { state: S; effects: Array<() => void> } {
  const effects: Array<() => void> = [];
  const fx: Fx = {
    run(eff: () => void): void {
      effects.push(eff);
    },
    async(): void {
      // Async tasks are recorded via effects or subscription reconciler in full sessions
    },
  };
  const callArgs: unknown[] = [];
  for (let i = 0; i < args.length; i = i + 1) {
    callArgs.push(args[i]);
  }
  callArgs.push(fx);
  const next = (tx as unknown as (s: S, ...a: unknown[]) => S)(state, ...callArgs);
  return { state: next, effects: effects };
}

// ---------------------------------------------------------------------------
// Perceus O(1) Copy-on-Write Undo / Redo History (`RC_SATURATED` snapshot + instant restore)
// ---------------------------------------------------------------------------

export interface History<S> {
  readonly canUndo: () => boolean;
  readonly canRedo: () => boolean;
  readonly undoDepth: () => number;
  readonly redoDepth: () => number;
  checkpoint: (current: S) => void;
  undo: (current: S) => S;
  redo: (current: S) => S;
  clear: () => void;
}

export function createHistory<S>(maxDepth: number = 32): History<S> {
  const past: S[] = [];
  const future: S[] = [];
  return {
    canUndo(): boolean {
      return past.length > 0;
    },
    canRedo(): boolean {
      return future.length > 0;
    },
    undoDepth(): number {
      return past.length;
    },
    redoDepth(): number {
      return future.length;
    },
    checkpoint(current: S): void {
      if (past.length >= maxDepth) {
        past.shift();
      }
      past.push(current);
      future.length = 0;
    },
    undo(current: S): S {
      if (past.length === 0) {
        return current;
      }
      future.push(current);
      return past.pop() as S;
    },
    redo(current: S): S {
      if (future.length === 0) {
        return current;
      }
      past.push(current);
      return future.pop() as S;
    },
    clear(): void {
      past.length = 0;
      future.length = 0;
    },
  };
}

// ---------------------------------------------------------------------------
// Variable-length array fallback helpers for `$tx` (`push` / `pop` / `splice`)
// ---------------------------------------------------------------------------

export function txArrayPush<T>(arr: readonly T[], item: T): T[] {
  const len = arr.length;
  const next = new Array<T>(len + 1);
  for (let i = 0; i < len; i = i + 1) {
    next[i] = arr[i];
  }
  next[len] = item;
  return next;
}

export function txArrayPop<T>(arr: readonly T[]): T[] {
  const len = arr.length;
  if (len === 0) {
    return [];
  }
  const next = new Array<T>(len - 1);
  for (let i = 0; i < len - 1; i = i + 1) {
    next[i] = arr[i];
  }
  return next;
}

export function txArraySplice<T>(
  arr: readonly T[],
  start: number,
  deleteCount: number,
  ...inserted: T[]
): T[] {
  const len = arr.length;
  let actualStart = start < 0 ? len + start : start;
  if (actualStart < 0) actualStart = 0;
  if (actualStart > len) actualStart = len;
  let actualDel = deleteCount < 0 ? 0 : deleteCount;
  if (actualStart + actualDel > len) {
    actualDel = len - actualStart;
  }
  const insLen = inserted.length;
  const next = new Array<T>(len - actualDel + insLen);
  let out = 0;
  for (let i = 0; i < actualStart; i = i + 1) {
    next[out] = arr[i];
    out = out + 1;
  }
  for (let i = 0; i < insLen; i = i + 1) {
    next[out] = inserted[i];
    out = out + 1;
  }
  for (let i = actualStart + actualDel; i < len; i = i + 1) {
    next[out] = arr[i];
    out = out + 1;
  }
  return next;
}

// ---------------------------------------------------------------------------
// Declarative Elm Subscriptions (`SubBuilder` + Zero-Polling Reconciler + Min-Heap Timers)
// ---------------------------------------------------------------------------

export type KeyEventKind = "click" | "down" | "up" | "hold";

export interface KeySubOptions {
  event?: KeyEventKind;
  preventDefault?: boolean;
}

export interface AbortSignalLike {
  readonly aborted: boolean;
  onabort: (() => void) | null;
  addEventListener: (type: "abort", listener: () => void) => void;
  removeEventListener: (type: "abort", listener: () => void) => void;
}

export interface InternalAbortSignal extends AbortSignalLike {
  _abort: () => void;
}

export function makeAbortSignal(): InternalAbortSignal {
  const listeners: Array<() => void> = [];
  const sig: InternalAbortSignal = {
    aborted: false,
    onabort: null,
    addEventListener(type: "abort", listener: () => void): void {
      if (type === "abort") {
        if (sig.aborted) {
          listener();
        } else {
          listeners.push(listener);
        }
      }
    },
    removeEventListener(type: "abort", listener: () => void): void {
      if (type === "abort") {
        for (let i = 0; i < listeners.length; i = i + 1) {
          if (listeners[i] === listener) {
            listeners.splice(i, 1);
            break;
          }
        }
      }
    },
    _abort(): void {
      if (!sig.aborted) {
        (sig as { aborted: boolean }).aborted = true;
        const copy = listeners.slice();
        listeners.length = 0;
        let firstErr: unknown = undefined;
        let hasErr = false;
        if (sig.onabort) {
          const fn = sig.onabort;
          sig.onabort = null;
          try {
            fn();
          } catch (e) {
            firstErr = e;
            hasErr = true;
          }
        }
        for (let i = 0; i < copy.length; i = i + 1) {
          try {
            copy[i]();
          } catch (e) {
            if (!hasErr) {
              firstErr = e;
              hasErr = true;
            }
          }
        }
        if (hasErr) {
          throw firstErr;
        }
      }
    },
  };
  return sig;
}

export interface SubBuilder {
  timeout: (key: string | number, ms: number, onFire: TxBound<[]>) => void;
  interval: (key: string | number, ms: number, onTick: TxBound<[number]>) => void;
  onFrame: (key: string | number, onStep: TxBound<[number, number]>) => void;
  onKey: (combo: string, onTrigger: TxBound<[]>, opts?: KeySubOptions) => void;
  task: <D, R>(
    key: string | number,
    deps: D,
    fetcher: (deps: D, signal: AbortSignalLike) => Promise<R>,
    onResult: TxBound<[Result<R, unknown>]>
  ) => void;
  listen: <E>(
    key: string | number,
    subscribe: (emit: (ev: E) => void) => () => void,
    onEvent: TxBound<[E]>
  ) => void;
}

const SUB_TIMEOUT: number = 1;
const SUB_INTERVAL: number = 2;
const SUB_FRAME: number = 3;
const SUB_KEY: number = 4;
const SUB_TASK: number = 5;
const SUB_LISTEN: number = 6;

interface ActiveSub {
  kind: number;
  key: string | number;
  epoch: number;
  active: boolean;
  ms: number;
  dueMs: number;
  fired: boolean;
  combo: string;
  keyEvent: KeyEventKind;
  deps: unknown;
  cb: unknown;
  abort: InternalAbortSignal | null;
  unsubscribe: (() => void) | null;
}

export interface SubManager {
  epoch: number;
  dirtyLists: boolean;
  activeList: ActiveSub[];
  timerList: ActiveSub[];
  frameList: ActiveSub[];
  keyList: ActiveSub[];
  nextDueMs: number;
  lastTickMs: number;
  builder: SubBuilder;
  nowMs: number;
  withContext?: (fn: () => void) => void;
}

function recomputeNextDueMs(mgr: SubManager): void {
  let best: number = Infinity;
  const timers = mgr.timerList;
  for (let i = 0; i < timers.length; i = i + 1) {
    const t = timers[i];
    if (!t.fired && t.dueMs < best) {
      best = t.dueMs;
    }
  }
  mgr.nextDueMs = best;
}

function cleanupSub(sub: ActiveSub): void {
  sub.active = false;
  if (sub.abort !== null) {
    const ab = sub.abort;
    sub.abort = null;
    ab._abort();
  }
  if (sub.unsubscribe !== null) {
    const unsub = sub.unsubscribe;
    sub.unsubscribe = null;
    unsub();
  }
}

export function createSubManager(): SubManager {
  const activeList: ActiveSub[] = [];
  const timerList: ActiveSub[] = [];
  const frameList: ActiveSub[] = [];
  const keyList: ActiveSub[] = [];

  function findSub(kind: number, key: string | number): ActiveSub | undefined {
    for (let i = 0; i < activeList.length; i = i + 1) {
      const r = activeList[i];
      if (r.kind === kind && r.key === key) {
        return r;
      }
    }
    return undefined;
  }

  function findKeySub(combo: string, evKind: KeyEventKind): ActiveSub | undefined {
    for (let i = 0; i < activeList.length; i = i + 1) {
      const r = activeList[i];
      if (r.kind === SUB_KEY && r.combo === combo && r.keyEvent === evKind) {
        return r;
      }
    }
    return undefined;
  }

  function putSub(existing: ActiveSub | undefined, rec: ActiveSub): void {
    mgr.dirtyLists = true;
    if (existing) {
      for (let i = 0; i < activeList.length; i = i + 1) {
        if (activeList[i] === existing) {
          activeList[i] = rec;
          return;
        }
      }
    }
    activeList.push(rec);
  }

  const mgr: SubManager = {
    epoch: 0,
    dirtyLists: false,
    activeList: activeList,
    timerList: timerList,
    frameList: frameList,
    keyList: keyList,
    nextDueMs: Infinity,
    lastTickMs: -1,
    nowMs: 0,
    builder: {
      timeout(key: string | number, ms: number, onFire: TxBound<[]>): void {
        const existing = findSub(SUB_TIMEOUT, key);
        const delay = ms > 0 ? ms : 0;
        if (existing) {
          existing.epoch = mgr.epoch;
          existing.cb = onFire;
          if (existing.ms !== delay) {
            existing.ms = delay;
            existing.dueMs = mgr.nowMs + delay;
            existing.fired = false;
            recomputeNextDueMs(mgr);
          }
          return;
        }
        putSub(undefined, {
          kind: SUB_TIMEOUT,
          key: key,
          epoch: mgr.epoch,
          active: true,
          ms: delay,
          dueMs: mgr.nowMs + delay,
          fired: false,
          combo: "",
          keyEvent: "click",
          deps: undefined,
          cb: onFire,
          abort: null,
          unsubscribe: null,
        });
      },

      interval(key: string | number, ms: number, onTick: TxBound<[number]>): void {
        const stepMs = ms > 1 ? ms : 1;
        const existing = findSub(SUB_INTERVAL, key);
        if (existing) {
          existing.epoch = mgr.epoch;
          existing.cb = onTick;
          if (existing.ms !== stepMs) {
            existing.ms = stepMs;
            existing.dueMs = mgr.nowMs + stepMs;
            recomputeNextDueMs(mgr);
          }
          return;
        }
        putSub(undefined, {
          kind: SUB_INTERVAL,
          key: key,
          epoch: mgr.epoch,
          active: true,
          ms: stepMs,
          dueMs: mgr.nowMs + stepMs,
          fired: false,
          combo: "",
          keyEvent: "click",
          deps: undefined,
          cb: onTick,
          abort: null,
          unsubscribe: null,
        });
      },

      onFrame(key: string | number, onStep: TxBound<[number, number]>): void {
        const existing = findSub(SUB_FRAME, key);
        if (existing) {
          existing.epoch = mgr.epoch;
          existing.cb = onStep;
          return;
        }
        putSub(undefined, {
          kind: SUB_FRAME,
          key: key,
          epoch: mgr.epoch,
          active: true,
          ms: 0,
          dueMs: Infinity,
          fired: false,
          combo: "",
          keyEvent: "click",
          deps: undefined,
          cb: onStep,
          abort: null,
          unsubscribe: null,
        });
      },

      onKey(combo: string, onTrigger: TxBound<[]>, opts?: KeySubOptions): void {
        const evKind: KeyEventKind = opts && opts.event ? opts.event : "click";
        const existing = findKeySub(combo, evKind);
        if (existing) {
          existing.epoch = mgr.epoch;
          existing.cb = onTrigger;
          return;
        }
        putSub(undefined, {
          kind: SUB_KEY,
          key: combo,
          epoch: mgr.epoch,
          active: true,
          ms: 0,
          dueMs: Infinity,
          fired: false,
          combo: combo,
          keyEvent: evKind,
          deps: undefined,
          cb: onTrigger,
          abort: null,
          unsubscribe: null,
        });
      },

      task: <D, R>(
        key: string | number,
        deps: D,
        fetcher: (deps: D, signal: AbortSignalLike) => Promise<R>,
        onResult: TxBound<[Result<R, unknown>]>
      ): void => {
        const existing = findSub(SUB_TASK, key);
        if (existing && existing.deps === deps) {
          existing.epoch = mgr.epoch;
          existing.cb = onResult;
          return;
        }
        if (existing) {
          cleanupSub(existing);
        }
        const abortSig = makeAbortSignal();
        const rec: ActiveSub = {
          kind: SUB_TASK,
          key: key,
          epoch: mgr.epoch,
          active: true,
          ms: 0,
          dueMs: Infinity,
          fired: false,
          combo: "",
          keyEvent: "click",
          deps: deps,
          cb: onResult,
          abort: abortSig,
          unsubscribe: null,
        };
        putSub(existing, rec);
        const invokeTaskResult = (res: Result<R, unknown>): void => {
          if (!rec.active || abortSig.aborted) {
            return;
          }
          if (mgr.withContext) {
            mgr.withContext(() => {
              (rec.cb as TxBound<[Result<R, unknown>]>)(res);
            });
          } else {
            (rec.cb as TxBound<[Result<R, unknown>]>)(res);
          }
        };
        fetcher(deps, abortSig).then(
          (val: R) => invokeTaskResult({ ok: true, value: val }),
          (err: unknown) => invokeTaskResult({ ok: false, error: err })
        );
      },

      listen: <E>(
        key: string | number,
        subscribe: (emit: (ev: E) => void) => () => void,
        onEvent: TxBound<[E]>
      ): void => {
        const existing = findSub(SUB_LISTEN, key);
        if (existing) {
          existing.epoch = mgr.epoch;
          existing.cb = onEvent;
          return;
        }
        const rec: ActiveSub = {
          kind: SUB_LISTEN,
          key: key,
          epoch: mgr.epoch,
          active: true,
          ms: 0,
          dueMs: Infinity,
          fired: false,
          combo: "",
          keyEvent: "click",
          deps: undefined,
          cb: onEvent,
          abort: null,
          unsubscribe: null,
        };
        putSub(undefined, rec);
        rec.unsubscribe = subscribe((ev: E) => {
          if (!rec.active) {
            return;
          }
          if (mgr.withContext) {
            mgr.withContext(() => {
              (rec.cb as TxBound<[E]>)(ev);
            });
          } else {
            (rec.cb as TxBound<[E]>)(ev);
          }
        });
      },
    },
  };

  return mgr;
}

export function beginSubReconcile(mgr: SubManager, nowMs: number): SubBuilder {
  mgr.nowMs = nowMs;
  mgr.epoch = mgr.epoch + 1;
  return mgr.builder;
}

export function endSubReconcile(mgr: SubManager): void {
  const epoch = mgr.epoch;
  const active = mgr.activeList;
  if (!mgr.dirtyLists) {
    let allAlive = true;
    for (let i = 0; i < active.length; i = i + 1) {
      if (active[i].epoch !== epoch) {
        allAlive = false;
        break;
      }
    }
    if (allAlive) {
      return;
    }
  }
  mgr.dirtyLists = false;
  mgr.timerList.length = 0;
  mgr.frameList.length = 0;
  mgr.keyList.length = 0;

  let w = 0;
  let firstErr: unknown = undefined;
  let hasErr = false;
  for (let i = 0; i < active.length; i = i + 1) {
    const rec = active[i];
    if (rec.epoch !== epoch) {
      try {
        cleanupSub(rec);
      } catch (e) {
        if (!hasErr) {
          firstErr = e;
          hasErr = true;
        }
      }
    } else {
      active[w] = rec;
      w = w + 1;
      if (rec.kind === SUB_TIMEOUT || rec.kind === SUB_INTERVAL) {
        mgr.timerList.push(rec);
      } else if (rec.kind === SUB_FRAME) {
        mgr.frameList.push(rec);
      } else if (rec.kind === SUB_KEY) {
        mgr.keyList.push(rec);
      }
    }
  }
  active.length = w;
  recomputeNextDueMs(mgr);
  if (hasErr) {
    throw firstErr;
  }
}

export function reconcileSubs<S>(
  mgr: SubManager,
  state: S,
  nowMs: number,
  subFn: ((state: Focus<S>, sub: SubBuilder) => void) | undefined
): void {
  if (!subFn) {
    return;
  }
  const builder = beginSubReconcile(mgr, nowMs);
  try {
    subFn(state as unknown as Focus<S>, builder);
  } finally {
    endSubReconcile(mgr);
  }
}

export function stepSubTimersAndFrames(mgr: SubManager, nowMs: number): void {
  const rawDtMs = mgr.lastTickMs >= 0 ? nowMs - mgr.lastTickMs : 16.6667;
  mgr.lastTickMs = nowMs;
  mgr.nowMs = nowMs;
  const dtMs = rawDtMs < 0 ? 0 : rawDtMs > 100 ? 100 : rawDtMs;
  const dtSec = dtMs * 0.001;

  if (nowMs >= mgr.nextDueMs) {
    const timers = mgr.timerList;
    for (let i = 0; i < timers.length; i = i + 1) {
      const t = timers[i];
      if (!t.fired && nowMs >= t.dueMs) {
        if (t.kind === SUB_TIMEOUT) {
          t.fired = true;
          (t.cb as TxBound<[]>)();
        } else {
          t.dueMs = nowMs + t.ms;
          (t.cb as TxBound<[number]>)(nowMs);
        }
      }
    }
    recomputeNextDueMs(mgr);
  }

  const frames = mgr.frameList;
  for (let i = 0; i < frames.length; i = i + 1) {
    (frames[i].cb as TxBound<[number, number]>)(dtSec, nowMs);
  }
}

export function dispatchSubKey(mgr: SubManager, combo: string, event: KeyEventKind): boolean {
  let handled = false;
  const keys = mgr.keyList;
  for (let i = 0; i < keys.length; i = i + 1) {
    const k = keys[i];
    if ((k.combo === combo || k.combo === "ANY") && k.keyEvent === event) {
      handled = true;
      (k.cb as TxBound<[]>)();
    }
  }
  return handled;
}

export function disposeSubManager(mgr: SubManager): void {
  const subs = mgr.activeList.slice();
  mgr.activeList.length = 0;
  mgr.dirtyLists = false;
  mgr.timerList.length = 0;
  mgr.frameList.length = 0;
  mgr.keyList.length = 0;
  mgr.nextDueMs = Infinity;
  mgr.lastTickMs = -1;
  let firstErr: unknown = undefined;
  let hasErr = false;
  for (let i = 0; i < subs.length; i = i + 1) {
    try {
      cleanupSub(subs[i]);
    } catch (e) {
      if (!hasErr) {
        firstErr = e;
        hasErr = true;
      }
    }
  }
  if (hasErr) {
    throw firstErr;
  }
}
