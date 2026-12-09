/**
 * Call-site subscription reconciler and typed-array binary min-heap timer scheduler
 * (docs/perceus-ui/implementation.md Section 6.1 & programming-model.md Section 11).
 */

import type { ButtonTrigger, PortRequest, PortStream, Result } from "../types";
import { __pui_bootHooks } from "./constants";

let portStartStreamHook:
  | (<E>(stream: PortStream<E>, subSlot: number, cb: (ev: E) => void) => void)
  | null = null;
let portStopStreamHook: ((stream: PortStream<any>, subSlot: number) => void) | null = null;
let portStartTaskHook:
  | (<R, E, A extends readonly unknown[]>(
      req: PortRequest<R, E, A>,
      cb: (res: Result<R, E>) => void,
    ) => number)
  | null = null;
let portCancelTaskHook: ((reqId: number) => void) | null = null;

export function __pui_registerPortSubHooks(
  startStream: <E>(stream: PortStream<E>, subSlot: number, cb: (ev: E) => void) => void,
  stopStream: (stream: PortStream<any>, subSlot: number) => void,
  startTask: <R, E, A extends readonly unknown[]>(
    req: PortRequest<R, E, A>,
    cb: (res: Result<R, E>) => void,
  ) => number,
  cancelTask: (reqId: number) => void,
): void {
  portStartStreamHook = startStream;
  portStopStreamHook = stopStream;
  portStartTaskHook = startTask;
  portCancelTaskHook = cancelTask;
}

const SUB_EVERY = 1;
const SUB_AFTER = 2;
const SUB_FRAME = 3;
const SUB_BUTTON = 4;
const SUB_LISTEN = 5;
const SUB_TASK = 6;
const SUB_TIMEOUT = 7;
const SUB_INTERVAL = 8;

// ---------------------------------------------------------------------------
// Typed-Array Binary Min-Heap for Timer Deadlines (dueMs)
// ---------------------------------------------------------------------------

let heapCap = 64;
let heapSize = 0;
let heapDueMs = new Float64Array(heapCap);
let heapSubSlot = new Int32Array(heapCap);

// Subscription table: interleaved 8-word `Int32Array` per slot (`b = slot << 3`):
// `[b+0]=kind, [b+1]=alive, [b+2]=seenGen, [b+3]=heapIdx, [b+4]=buttonMask, [b+5]=reqId, [b+6]=nextFree, [b+7]=keylessIdx`
let subCap = 64;
let subTop = 1; // 0 = unused
let subWords = new Int32Array(subCap * 8);
let subIntervalMs = new Float64Array(subCap);
let freeSubHead = 0;

const subHandlers: Array<((...args: any[]) => void) | null> = [null];
const subRestartKeys: unknown[] = [undefined];
const subStreamRefs: Array<PortStream<any> | null> = [null];
const subUnsubRefs: Array<(() => void) | null> = [null];
const subButtonTriggers: ButtonTrigger[] = ["press"];
const subIdentityToSlot = new Map<string, number>();
const subSlotToIdentity: string[] = [""];
const passKeylessCounts = new Map<string, number>();

// Zero-allocation `Int32Array` lookup table for keyless AOT call sites (`key === undefined && 0 <= siteId < 512`)
const KEYLESS_CAP = 8 * 512;
const keylessToSlotPlusOne = new Int32Array(KEYLESS_CAP);
const keylessSeenGen = new Int32Array(KEYLESS_CAP);

let reconcileGen = 0;
let callSiteAutoCounter = 0;
let activeFrameSubCount = 0;
let activeButtonSlots = new Int32Array(32);
let activeButtonCount = 0;

export { activeFrameSubCount as __pui_ACTIVE_FRAME_SUBS, heapSize as __pui_TIMER_HEAP_SIZE };

let timerHeapFireHook: ((nowMs: number) => void) | null = null;
let timerHeapRemoveHook: ((slot: number) => void) | null = null;
let currentClockMs = 0;
let lastFrameClockMs = 0;

function growSubArrays(): void {
  const c = subCap * 2;
  const nw = new Int32Array(c * 8);
  nw.set(subWords);
  subWords = nw;
  const ni = new Float64Array(c);
  ni.set(subIntervalMs);
  subIntervalMs = ni;
  subCap = c;
}

function ensureHeapCap(): void {
  if (heapSize < heapCap) return;
  const c = heapCap * 2;
  const nd = new Float64Array(c);
  nd.set(heapDueMs);
  heapDueMs = nd;
  const ns = new Int32Array(c);
  ns.set(heapSubSlot);
  heapSubSlot = ns;
  heapCap = c;
}

function heapSwap(i: number, j: number): void {
  const tmpDue = heapDueMs[i]!;
  const tmpSub = heapSubSlot[i]!;
  heapDueMs[i] = heapDueMs[j]!;
  heapSubSlot[i] = heapSubSlot[j]!;
  heapDueMs[j] = tmpDue;
  heapSubSlot[j] = tmpSub;
  subWords[(heapSubSlot[i]! << 3) + 3] = i;
  subWords[(heapSubSlot[j]! << 3) + 3] = j;
}

function heapSiftUp(idx: number): void {
  let i = idx;
  while (i > 0) {
    const parent = (i - 1) >>> 1;
    if (
      heapDueMs[i]! < heapDueMs[parent]! ||
      (heapDueMs[i]! === heapDueMs[parent]! && heapSubSlot[i]! < heapSubSlot[parent]!)
    ) {
      heapSwap(i, parent);
      i = parent;
    } else {
      break;
    }
  }
}

function heapSiftDown(idx: number): void {
  let i = idx;
  while (true) {
    const left = i * 2 + 1;
    const right = left + 1;
    let smallest = i;

    if (
      left < heapSize &&
      (heapDueMs[left]! < heapDueMs[smallest]! ||
        (heapDueMs[left]! === heapDueMs[smallest]! &&
          heapSubSlot[left]! < heapSubSlot[smallest]!))
    ) {
      smallest = left;
    }
    if (
      right < heapSize &&
      (heapDueMs[right]! < heapDueMs[smallest]! ||
        (heapDueMs[right]! === heapDueMs[smallest]! &&
          heapSubSlot[right]! < heapSubSlot[smallest]!))
    ) {
      smallest = right;
    }
    if (smallest !== i) {
      heapSwap(i, smallest);
      i = smallest;
    } else {
      break;
    }
  }
}

function heapSchedule(slot: number, dueMs: number): void {
  const hb = (slot << 3) + 3;
  const existing = subWords[hb]!;
  if (existing >= 0) {
    const oldDue = heapDueMs[existing]!;
    heapDueMs[existing] = dueMs;
    if (dueMs < oldDue) {
      heapSiftUp(existing);
    } else {
      heapSiftDown(existing);
    }
    return;
  }
  ensureHeapCap();
  const pos = heapSize++;
  heapDueMs[pos] = dueMs;
  heapSubSlot[pos] = slot;
  subWords[hb] = pos;
  heapSiftUp(pos);
}

function heapRemove(slot: number): void {
  const hb = (slot << 3) + 3;
  const pos = subWords[hb]!;
  if (pos < 0) return;
  subWords[hb] = -1;
  heapSize -= 1;
  if (pos < heapSize) {
    heapDueMs[pos] = heapDueMs[heapSize]!;
    heapSubSlot[pos] = heapSubSlot[heapSize]!;
    subWords[(heapSubSlot[pos]! << 3) + 3] = pos;
    heapSiftUp(pos);
    heapSiftDown(pos);
  }
}

function allocSubSlot(identity: string, kind: number, keylessIdx = -1): number {
  let slot: number;
  if (freeSubHead !== 0) {
    slot = freeSubHead;
    const sb = slot << 3;
    freeSubHead = subWords[sb + 6]!;
    subWords[sb + 6] = 0;
  } else {
    slot = subTop++;
    if (slot >= subCap) growSubArrays();
  }
  const sb = slot << 3;
  subWords[sb] = kind;
  subWords[sb + 1] = 1;
  subWords[sb + 2] = reconcileGen;
  subWords[sb + 3] = -1;
  subWords[sb + 4] = 0;
  subWords[sb + 5] = 0;
  subWords[sb + 7] = keylessIdx;
  subIntervalMs[slot] = 0;
  subHandlers[slot] = null;
  subRestartKeys[slot] = undefined;
  subStreamRefs[slot] = null;
  subUnsubRefs[slot] = null;
  subButtonTriggers[slot] = "press";
  if (keylessIdx >= 0) {
    subSlotToIdentity[slot] = "";
    keylessToSlotPlusOne[keylessIdx] = slot + 1;
  } else {
    subSlotToIdentity[slot] = identity;
    subIdentityToSlot.set(identity, slot);
  }
  return slot;
}

function cancelSubSlot(slot: number): void {
  const sb = slot << 3;
  if (subWords[sb + 1] === 0) return;
  const kind = subWords[sb]!;
  if (kind === SUB_EVERY || kind === SUB_AFTER || kind === SUB_TIMEOUT || kind === SUB_INTERVAL) {
    timerHeapRemoveHook?.(slot);
  } else if (kind === SUB_FRAME) {
    activeFrameSubCount = Math.max(0, activeFrameSubCount - 1);
  } else if (kind === SUB_LISTEN) {
    const stream = subStreamRefs[slot];
    if (stream) {
      portStopStreamHook?.(stream, slot);
    }
    const unsub = subUnsubRefs[slot];
    if (typeof unsub === "function") {
      try {
        unsub();
      } catch {
        // Ignore teardown errors from external unsubscribe callbacks
      }
    }
  } else if (kind === SUB_TASK) {
    if (subWords[sb + 5]! > 0) {
      portCancelTaskHook?.(subWords[sb + 5]!);
      subWords[sb + 5] = 0;
    }
  }

  const kidx = subWords[sb + 7]!;
  if (kidx >= 0) {
    keylessToSlotPlusOne[kidx] = 0;
    subWords[sb + 7] = -1;
  }
  const ident = subSlotToIdentity[slot];
  if (ident) {
    subIdentityToSlot.delete(ident);
    subSlotToIdentity[slot] = "";
  }
  subHandlers[slot] = null;
  subRestartKeys[slot] = undefined;
  subStreamRefs[slot] = null;
  subUnsubRefs[slot] = null;
  subWords[sb + 1] = 0;
  subWords[sb + 6] = freeSubHead;
  freeSubHead = slot;
}

function makeSubIdentity(kind: number, siteId: number, key?: number | string): string {
  return key !== undefined ? `${kind}:${siteId}:${String(key)}` : `${kind}:${siteId}`;
}

const seenIdentitiesInPass = new Set<string>();

// ---------------------------------------------------------------------------
// Public AOT & Reference Subscription Reconcile Primitives
// ---------------------------------------------------------------------------

export function __pui_setSubClockMs(nowMs: number): void {
  currentClockMs = nowMs;
}

export function __pui_subBegin(): void {
  reconcileGen += 1;
  callSiteAutoCounter = 0;
  activeButtonCount = 0;
  if (seenIdentitiesInPass.size > 0) {
    seenIdentitiesInPass.clear();
  }
  if (passKeylessCounts.size > 0) {
    passKeylessCounts.clear();
  }
}

function fireDueHeapTimers(nowMs: number): void {
  let guard = 0;
  const maxFires = Math.max(64, heapSize * 4);
  while (heapSize > 0 && heapDueMs[0]! <= nowMs + 1e-6 && guard < maxFires) {
    guard += 1;
    const slot = heapSubSlot[0]!;
    const sb = slot << 3;
    const due = heapDueMs[0]!;
    if (subWords[sb + 1] === 0) {
      heapRemove(slot);
      continue;
    }
    const kind = subWords[sb]!;
    if (kind === SUB_AFTER) {
      heapRemove(slot);
      subHandlers[slot]?.();
    } else if (kind === SUB_EVERY) {
      const interval = subIntervalMs[slot]!;
      let nextDue = due + interval;
      if (nextDue <= nowMs) {
        const steps = Math.floor((nowMs - due) / interval) + 1;
        nextDue = due + steps * interval;
      }
      heapSchedule(slot, nextDue);
      subHandlers[slot]?.(nowMs);
    } else if (kind === SUB_TIMEOUT) {
      const fn = subHandlers[slot];
      cancelSubSlot(slot);
      fn?.();
    } else if (kind === SUB_INTERVAL) {
      const interval = subIntervalMs[slot]!;
      let nextDue = due + interval;
      if (nextDue <= nowMs) {
        const steps = Math.floor((nowMs - due) / interval) + 1;
        nextDue = due + steps * interval;
      }
      heapSchedule(slot, nextDue);
      subHandlers[slot]?.();
    } else {
      heapRemove(slot);
    }
  }
}

function enableTimerHeap(): void {
  if (timerHeapFireHook === null) {
    timerHeapFireHook = fireDueHeapTimers;
    timerHeapRemoveHook = heapRemove;
  }
}

/**
 * Reconcile a subscription slot by `(kind, siteId, key)`.
 * Returns `< 0` (`-existingSlot`) when an active slot already exists (updating `subSeenGen`),
 * or `> 0` (`newSlot`) when a fresh slot was allocated.
 *
 * Per revised `PUI610` (note): multiple subscriptions from one call site in a loop without
 * `{ key }` are disambiguated by their position in the loop rather than throwing.
 */
function acquireSubSlot(kind: number, siteId: number, key?: number | string): number {
  if (key === undefined && siteId >= 0 && siteId < 512) {
    const kidx = (kind << 9) | siteId;
    if (keylessSeenGen[kidx] !== reconcileGen) {
      keylessSeenGen[kidx] = reconcileGen;
      const existing = keylessToSlotPlusOne[kidx]! - 1;
      if (existing >= 1 && subWords[(existing << 3) + 1] === 1) {
        subWords[(existing << 3) + 2] = reconcileGen;
        return -existing;
      }
      return allocSubSlot("", kind, kidx);
    }
    // Positional disambiguation for 2nd+ occurrence of the same keyless call site in a loop (`PUI610` note)
    const base = `${kind}:${siteId}`;
    const pos = (passKeylessCounts.get(base) ?? 0) + 1;
    passKeylessCounts.set(base, pos);
    const ident = `${base}:#pos:${pos}`;
    seenIdentitiesInPass.add(ident);
    const existing = subIdentityToSlot.get(ident);
    if (existing !== undefined) {
      subWords[(existing << 3) + 2] = reconcileGen;
      return -existing;
    }
    return allocSubSlot(ident, kind);
  }
  let ident = makeSubIdentity(kind, siteId, key);
  if (seenIdentitiesInPass.has(ident)) {
    const pos = (passKeylessCounts.get(ident) ?? 0) + 1;
    passKeylessCounts.set(ident, pos);
    ident = `${ident}:#pos:${pos}`;
  }
  seenIdentitiesInPass.add(ident);
  const existing = subIdentityToSlot.get(ident);
  if (existing !== undefined) {
    subWords[(existing << 3) + 2] = reconcileGen;
    return -existing;
  }
  return allocSubSlot(ident, kind);
}

export function __pui_subEvery(
  siteId: number,
  ms: number,
  handler: (nowMs: number) => void,
  key?: number | string,
): void {
  enableTimerHeap();
  const interval = Math.max(1, ms);
  const s = acquireSubSlot(SUB_EVERY, siteId, key);
  if (s < 0) {
    const existing = -s;
    subHandlers[existing] = handler;
    if (subIntervalMs[existing] !== interval) {
      subIntervalMs[existing] = interval;
      heapSchedule(existing, currentClockMs + interval);
    }
    return;
  }
  subIntervalMs[s] = interval;
  subHandlers[s] = handler;
  heapSchedule(s, currentClockMs + interval);
}

export function __pui_subAfter(
  siteId: number,
  ms: number,
  handler: () => void,
  restartOn?: number | string | boolean,
  key?: number | string,
): void {
  enableTimerHeap();
  const delay = Math.max(0, ms);
  const s = acquireSubSlot(SUB_AFTER, siteId, key);
  if (s < 0) {
    const existing = -s;
    subHandlers[existing] = handler;
    if (!Object.is(subRestartKeys[existing], restartOn)) {
      subRestartKeys[existing] = restartOn;
      subIntervalMs[existing] = delay;
      heapSchedule(existing, currentClockMs + delay);
    }
    return;
  }
  subIntervalMs[s] = delay;
  subRestartKeys[s] = restartOn;
  subHandlers[s] = handler;
  heapSchedule(s, currentClockMs + delay);
}

export function __pui_subFrame(
  siteId: number,
  handler: (nowMs: number, dtMs: number) => void,
  key?: number | string,
): void {
  const s = acquireSubSlot(SUB_FRAME, siteId, key);
  if (s < 0) {
    subHandlers[-s] = handler;
    return;
  }
  subHandlers[s] = handler;
  activeFrameSubCount += 1;
}

export function __pui_subButton(
  siteId: number,
  name: string,
  handler: () => void,
  on: ButtonTrigger = "press",
  key?: number | string,
): void {
  const mask = __pui_bootHooks.resolveButtonMask
    ? __pui_bootHooks.resolveButtonMask(name, globalThis.ui?.__buttons)
    : (globalThis.ui?.__buttons?.[name] ?? 0);
  const s = acquireSubSlot(
    SUB_BUTTON,
    siteId,
    key !== undefined ? `${name}:${on}:${key}` : `${name}:${on}`,
  );
  const slot = s < 0 ? -s : s;
  subWords[(slot << 3) + 4] = mask;
  subButtonTriggers[slot] = on;
  subHandlers[slot] = handler;
  if (activeButtonCount >= activeButtonSlots.length) {
    const next = new Int32Array(activeButtonSlots.length * 2);
    next.set(activeButtonSlots);
    activeButtonSlots = next;
  }
  activeButtonSlots[activeButtonCount++] = slot;
}

export function __pui_subListen<Event>(
  siteId: number,
  source: PortStream<Event> | ((notify: (event: Event) => void) => (() => void) | void),
  handler: (event: Event) => void,
  key?: number | string,
): void {
  if (typeof source === "function") {
    const s = acquireSubSlot(
      SUB_LISTEN,
      siteId,
      key !== undefined ? `fn:${key}` : undefined,
    );
    if (s < 0) {
      subHandlers[-s] = handler;
      return;
    }
    subStreamRefs[s] = null;
    subHandlers[s] = handler;
    const unsub = source((ev: Event) => {
      if (subWords[(s << 3) + 1] === 1) {
        subHandlers[s]?.(ev);
      }
    });
    subUnsubRefs[s] = typeof unsub === "function" ? unsub : null;
    return;
  }
  const baseKey = `${source.port}.${source.op}`;
  const s = acquireSubSlot(
    SUB_LISTEN,
    siteId,
    key !== undefined ? `${baseKey}:${key}` : baseKey,
  );
  if (s < 0) {
    subHandlers[-s] = handler;
    return;
  }
  subStreamRefs[s] = source;
  subUnsubRefs[s] = null;
  subHandlers[s] = handler;
  portStartStreamHook?.(source, s, (ev: Event) => {
    if (subWords[(s << 3) + 1] === 1) {
      subHandlers[s]?.(ev);
    }
  });
}

export function __pui_subTask<Res, Err = string, Args extends readonly unknown[] = readonly unknown[]>(
  siteId: number,
  req: PortRequest<Res, Err, Args>,
  handler: (result: Result<Res, Err>) => void,
  restartOn?: number | string | boolean,
  key?: number | string,
): void {
  const token = restartOn !== undefined ? restartOn : JSON.stringify([req.port, req.op, req.args]);
  const s = acquireSubSlot(SUB_TASK, siteId, key);
  if (s < 0) {
    const existing = -s;
    const eb = existing << 3;
    subHandlers[existing] = handler;
    if (!Object.is(subRestartKeys[existing], token)) {
      if (subWords[eb + 5]! > 0) {
        portCancelTaskHook?.(subWords[eb + 5]!);
      }
      subRestartKeys[existing] = token;
      subWords[eb + 5] = portStartTaskHook
        ? portStartTaskHook(req, (res) => {
            if (subWords[eb + 1] === 1) {
              subHandlers[existing]?.(res);
            }
          })
        : 0;
    }
    return;
  }
  const sb = s << 3;
  subRestartKeys[s] = token;
  subHandlers[s] = handler;
  subWords[sb + 5] = portStartTaskHook
    ? portStartTaskHook(req, (res) => {
        if (subWords[sb + 1] === 1) {
          subHandlers[s]?.(res);
        }
      })
    : 0;
}

export function __pui_subEnd(): void {
  for (let slot = 1; slot < subTop; slot++) {
    const sb = slot << 3;
    const kind = subWords[sb]!;
    if (
      subWords[sb + 1] === 1 &&
      kind !== SUB_TIMEOUT &&
      kind !== SUB_INTERVAL &&
      subWords[sb + 2] !== reconcileGen
    ) {
      cancelSubSlot(slot);
    }
  }
  if (seenIdentitiesInPass.size > 0) {
    seenIdentitiesInPass.clear();
  }
  if (passKeylessCounts.size > 0) {
    passKeylessCounts.clear();
  }
}

/**
 * Install standard `setTimeout`, `setInterval`, `clearTimeout`, `clearInterval`, and
 * `queueMicrotask` globals backed by the kernel's typed-array binary min-heap (`D21`).
 */
export function __pui_installTimerGlobals(): void {
  const g = globalThis as Record<string, unknown>;
  if (typeof g.setTimeout !== "function") {
    g.setTimeout = (cb: (...args: unknown[]) => void, delayMs = 0, ...args: unknown[]): number => {
      enableTimerHeap();
      const delay = Math.max(0, Number(delayMs) || 0);
      const slot = allocSubSlot("", SUB_TIMEOUT, -1);
      subIntervalMs[slot] = delay;
      subHandlers[slot] = args.length > 0 ? () => cb(...args) : cb;
      heapSchedule(slot, currentClockMs + delay);
      return slot;
    };
  }
  if (typeof g.clearTimeout !== "function") {
    g.clearTimeout = (id: unknown): void => {
      const slot = Number(id) | 0;
      if (slot >= 1 && slot < subTop && subWords[(slot << 3) + 1] === 1 && subWords[slot << 3] === SUB_TIMEOUT) {
        cancelSubSlot(slot);
      }
    };
  }
  if (typeof g.setInterval !== "function") {
    g.setInterval = (cb: (...args: unknown[]) => void, intervalMs = 0, ...args: unknown[]): number => {
      enableTimerHeap();
      const interval = Math.max(1, Number(intervalMs) || 1);
      const slot = allocSubSlot("", SUB_INTERVAL, -1);
      subIntervalMs[slot] = interval;
      subHandlers[slot] = args.length > 0 ? () => cb(...args) : cb;
      heapSchedule(slot, currentClockMs + interval);
      return slot;
    };
  }
  if (typeof g.clearInterval !== "function") {
    g.clearInterval = (id: unknown): void => {
      const slot = Number(id) | 0;
      if (slot >= 1 && slot < subTop && subWords[(slot << 3) + 1] === 1 && subWords[slot << 3] === SUB_INTERVAL) {
        cancelSubSlot(slot);
      }
    };
  }
  if (typeof g.queueMicrotask !== "function") {
    g.queueMicrotask = (cb: () => void): void => {
      Promise.resolve().then(cb);
    };
  }
}

/**
 * Fire all due timers and per-frame subscriptions at `nowMs`.
 */
export function __pui_fireDueTimersAndFrameSubs(nowMs: number): void {
  const dtMs = nowMs > lastFrameClockMs ? nowMs - lastFrameClockMs : 0;
  lastFrameClockMs = nowMs;
  currentClockMs = nowMs;

  if (activeFrameSubCount > 0) {
    for (let slot = 1; slot < subTop; slot++) {
      const sb = slot << 3;
      if (subWords[sb + 1] === 1 && subWords[sb] === SUB_FRAME) {
        subHandlers[slot]?.(nowMs, dtMs);
      }
    }
  }

  if (heapSize > 0 && timerHeapFireHook !== null) {
    timerHeapFireHook(nowMs);
  }
}

/**
 * Dispatch matching physical key subscriptions for button transitions.
 * Returns `true` if at least one subscription matched and handled the transition.
 */
export function __pui_fireButtonSubs(
  trigger: ButtonTrigger,
  changedMask: number,
  currentButtons: number,
): boolean {
  if (changedMask === 0) return false;
  let handled = false;
  for (let i = 0; i < activeButtonCount; i++) {
    const slot = activeButtonSlots[i]!;
    const sb = slot << 3;
    if (subWords[sb + 1] === 1 && subWords[sb] === SUB_BUTTON && subButtonTriggers[slot] === trigger) {
      const targetMask = subWords[sb + 4]!;
      if (targetMask === 0) continue;
      const isChord = (targetMask & (targetMask - 1)) !== 0;
      if (isChord) {
        if (trigger === "press" || trigger === "hold") {
          if ((currentButtons & targetMask) === targetMask && (changedMask & targetMask) !== 0) {
            subHandlers[slot]?.();
            handled = true;
          }
        } else if ((changedMask & targetMask) !== 0) {
          subHandlers[slot]?.();
          handled = true;
        }
      } else if ((changedMask & targetMask) !== 0) {
        subHandlers[slot]?.();
        handled = true;
      }
    }
  }
  return handled;
}

/**
 * Compute the next wake-up timestamp in milliseconds from the min-heap (`null` if idle),
 * or immediate next frame if any `sub.frame` is active.
 */
export function __pui_nextSubWakeMs(nextFrameMs: number): number | null {
  if (activeFrameSubCount > 0) {
    return nextFrameMs;
  }
  if (heapSize > 0) {
    return heapDueMs[0]!;
  }
  return null;
}

export function __pui_resetTimersAndSubs(): void {
  if (subTop === 1 && reconcileGen === 0) {
    currentClockMs = 0;
    lastFrameClockMs = 0;
    return;
  }
  for (let slot = 1; slot < subTop; slot++) {
    if (subWords[(slot << 3) + 1] === 1) {
      cancelSubSlot(slot);
    }
  }
  heapSize = 0;
  subTop = 1;
  freeSubHead = 0;
  reconcileGen = 0;
  callSiteAutoCounter = 0;
  activeFrameSubCount = 0;
  activeButtonCount = 0;
  currentClockMs = 0;
  lastFrameClockMs = 0;
  if (subIdentityToSlot.size > 0) subIdentityToSlot.clear();
  if (seenIdentitiesInPass.size > 0) seenIdentitiesInPass.clear();
  if (passKeylessCounts.size > 0) passKeylessCounts.clear();
  keylessToSlotPlusOne.fill(0);
  keylessSeenGen.fill(0);
}
