/**
 * Call-site subscription reconciler and typed-array binary min-heap timer scheduler
 * (docs/perceus-ui/implementation.md Section 6.1 & programming-model.md Section 11).
 */

import type { ButtonTrigger, PortRequest, PortStream, Result, Sub } from "../types";
import { resolveButtonMask } from "./constants";
import {
  __pui_cancelPortTask,
  __pui_startPortStream,
  __pui_startPortTask,
  __pui_stopPortStream,
} from "./ports";

const SUB_EVERY = 1;
const SUB_AFTER = 2;
const SUB_FRAME = 3;
const SUB_BUTTON = 4;
const SUB_LISTEN = 5;
const SUB_TASK = 6;

// ---------------------------------------------------------------------------
// Typed-Array Binary Min-Heap for Timer Deadlines (dueMs)
// ---------------------------------------------------------------------------

let heapCap = 64;
let heapSize = 0;
let heapDueMs = new Float64Array(heapCap);
let heapSubSlot = new Int32Array(heapCap);

// Subscription table (parallel arrays + handler/key metadata)
let subCap = 64;
let subTop = 1; // 0 = unused
let subKind = new Uint8Array(subCap);
let subAlive = new Uint8Array(subCap);
let subSeenGen = new Int32Array(subCap);
let subHeapIdx = new Int32Array(subCap).fill(-1);
let subIntervalMs = new Float64Array(subCap);
let subButtonMask = new Int32Array(subCap);
let subReqId = new Int32Array(subCap);
let subFiredOnce = new Uint8Array(subCap);
let subNextFree = new Int32Array(subCap);
let freeSubHead = 0;

const subHandlers: Array<((...args: any[]) => void) | null> = [null];
const subRestartKeys: unknown[] = [undefined];
const subStreamRefs: Array<PortStream<any> | null> = [null];
const subButtonTriggers: ButtonTrigger[] = ["press"];
const subIdentityToSlot = new Map<string, number>();
const subSlotToIdentity: string[] = [""];

let reconcileGen = 0;
let callSiteAutoCounter = 0;
let activeFrameSubCount = 0;
let currentClockMs = 0;
let lastFrameClockMs = 0;

function growSubArrays(): void {
  const c = subCap * 2;
  const growU8 = (a: Uint8Array) => {
    const n = new Uint8Array(c);
    n.set(a);
    return n;
  };
  const growI32 = (a: Int32Array, fill = 0) => {
    const n = new Int32Array(c);
    if (fill !== 0) n.fill(fill);
    n.set(a);
    return n;
  };
  const growF64 = (a: Float64Array) => {
    const n = new Float64Array(c);
    n.set(a);
    return n;
  };

  subKind = growU8(subKind);
  subAlive = growU8(subAlive);
  subSeenGen = growI32(subSeenGen);
  subHeapIdx = growI32(subHeapIdx, -1);
  subIntervalMs = growF64(subIntervalMs);
  subButtonMask = growI32(subButtonMask);
  subReqId = growI32(subReqId);
  subFiredOnce = growU8(subFiredOnce);
  subNextFree = growI32(subNextFree);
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
  subHeapIdx[heapSubSlot[i]!] = i;
  subHeapIdx[heapSubSlot[j]!] = j;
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
  const existing = subHeapIdx[slot]!;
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
  subHeapIdx[slot] = pos;
  heapSiftUp(pos);
}

function heapRemove(slot: number): void {
  const pos = subHeapIdx[slot]!;
  if (pos < 0) return;
  subHeapIdx[slot] = -1;
  heapSize -= 1;
  if (pos < heapSize) {
    heapDueMs[pos] = heapDueMs[heapSize]!;
    heapSubSlot[pos] = heapSubSlot[heapSize]!;
    subHeapIdx[heapSubSlot[pos]!] = pos;
    heapSiftUp(pos);
    heapSiftDown(pos);
  }
}

function allocSubSlot(identity: string, kind: number): number {
  let slot: number;
  if (freeSubHead !== 0) {
    slot = freeSubHead;
    freeSubHead = subNextFree[slot]!;
    subNextFree[slot] = 0;
  } else {
    slot = subTop++;
    if (slot >= subCap) growSubArrays();
  }
  subKind[slot] = kind;
  subAlive[slot] = 1;
  subSeenGen[slot] = reconcileGen;
  subHeapIdx[slot] = -1;
  subIntervalMs[slot] = 0;
  subButtonMask[slot] = 0;
  subReqId[slot] = 0;
  subFiredOnce[slot] = 0;
  subHandlers[slot] = null;
  subRestartKeys[slot] = undefined;
  subStreamRefs[slot] = null;
  subButtonTriggers[slot] = "press";
  subSlotToIdentity[slot] = identity;
  subIdentityToSlot.set(identity, slot);
  return slot;
}

function cancelSubSlot(slot: number): void {
  if (subAlive[slot] === 0) return;
  const kind = subKind[slot]!;
  if (kind === SUB_EVERY || kind === SUB_AFTER) {
    heapRemove(slot);
  } else if (kind === SUB_FRAME) {
    activeFrameSubCount = Math.max(0, activeFrameSubCount - 1);
  } else if (kind === SUB_LISTEN) {
    const stream = subStreamRefs[slot];
    if (stream) {
      __pui_stopPortStream(stream, slot);
    }
  } else if (kind === SUB_TASK) {
    if (subReqId[slot]! > 0) {
      __pui_cancelPortTask(subReqId[slot]!);
      subReqId[slot] = 0;
    }
  }

  const ident = subSlotToIdentity[slot];
  if (ident !== undefined) {
    subIdentityToSlot.delete(ident);
    subSlotToIdentity[slot] = "";
  }
  subHandlers[slot] = null;
  subRestartKeys[slot] = undefined;
  subStreamRefs[slot] = null;
  subAlive[slot] = 0;
  subNextFree[slot] = freeSubHead;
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
  seenIdentitiesInPass.clear();
}

export function __pui_subEvery(
  siteId: number,
  ms: number,
  handler: (nowMs: number) => void,
  key?: number | string,
): void {
  const interval = Math.max(1, ms);
  const ident = makeSubIdentity(SUB_EVERY, siteId, key);
  if (seenIdentitiesInPass.has(ident)) {
    throw new Error(
      "PUI610: Multiple subscriptions declared at the same call site in a loop require a unique `{ key }` option",
    );
  }
  seenIdentitiesInPass.add(ident);

  const existing = subIdentityToSlot.get(ident);
  if (existing !== undefined) {
    subSeenGen[existing] = reconcileGen;
    subHandlers[existing] = handler;
    if (subIntervalMs[existing] !== interval) {
      subIntervalMs[existing] = interval;
      heapSchedule(existing, currentClockMs + interval);
    }
    return;
  }

  const slot = allocSubSlot(ident, SUB_EVERY);
  subIntervalMs[slot] = interval;
  subHandlers[slot] = handler;
  heapSchedule(slot, currentClockMs + interval);
}

export function __pui_subAfter(
  siteId: number,
  ms: number,
  handler: () => void,
  restartOn?: number | string | boolean,
  key?: number | string,
): void {
  const delay = Math.max(0, ms);
  const ident = makeSubIdentity(SUB_AFTER, siteId, key);
  if (seenIdentitiesInPass.has(ident)) {
    throw new Error(
      "PUI610: Multiple subscriptions declared at the same call site in a loop require a unique `{ key }` option",
    );
  }
  seenIdentitiesInPass.add(ident);

  const existing = subIdentityToSlot.get(ident);
  if (existing !== undefined) {
    subSeenGen[existing] = reconcileGen;
    subHandlers[existing] = handler;
    if (!Object.is(subRestartKeys[existing], restartOn)) {
      subRestartKeys[existing] = restartOn;
      subIntervalMs[existing] = delay;
      subFiredOnce[existing] = 0;
      heapSchedule(existing, currentClockMs + delay);
    }
    return;
  }

  const slot = allocSubSlot(ident, SUB_AFTER);
  subIntervalMs[slot] = delay;
  subRestartKeys[slot] = restartOn;
  subHandlers[slot] = handler;
  heapSchedule(slot, currentClockMs + delay);
}

export function __pui_subFrame(
  siteId: number,
  handler: (nowMs: number, dtMs: number) => void,
  key?: number | string,
): void {
  const ident = makeSubIdentity(SUB_FRAME, siteId, key);
  if (seenIdentitiesInPass.has(ident)) {
    throw new Error(
      "PUI610: Multiple subscriptions declared at the same call site in a loop require a unique `{ key }` option",
    );
  }
  seenIdentitiesInPass.add(ident);

  const existing = subIdentityToSlot.get(ident);
  if (existing !== undefined) {
    subSeenGen[existing] = reconcileGen;
    subHandlers[existing] = handler;
    return;
  }

  const slot = allocSubSlot(ident, SUB_FRAME);
  subHandlers[slot] = handler;
  activeFrameSubCount += 1;
}

export function __pui_subButton(
  siteId: number,
  name: string,
  handler: () => void,
  on: ButtonTrigger = "press",
  key?: number | string,
): void {
  const ident = makeSubIdentity(SUB_BUTTON, siteId, key !== undefined ? `${name}:${on}:${key}` : `${name}:${on}`);
  if (seenIdentitiesInPass.has(ident)) {
    throw new Error(
      "PUI610: Multiple subscriptions declared at the same call site in a loop require a unique `{ key }` option",
    );
  }
  seenIdentitiesInPass.add(ident);

  const mask = resolveButtonMask(name, globalThis.ui?.__buttons);
  const existing = subIdentityToSlot.get(ident);
  if (existing !== undefined) {
    subSeenGen[existing] = reconcileGen;
    subButtonMask[existing] = mask;
    subButtonTriggers[existing] = on;
    subHandlers[existing] = handler;
    return;
  }

  const slot = allocSubSlot(ident, SUB_BUTTON);
  subButtonMask[slot] = mask;
  subButtonTriggers[slot] = on;
  subHandlers[slot] = handler;
}

export function __pui_subListen<Event>(
  siteId: number,
  stream: PortStream<Event>,
  handler: (event: Event) => void,
  key?: number | string,
): void {
  const baseKey = `${stream.port}.${stream.op}`;
  const ident = makeSubIdentity(SUB_LISTEN, siteId, key !== undefined ? `${baseKey}:${key}` : baseKey);
  if (seenIdentitiesInPass.has(ident)) {
    throw new Error(
      "PUI610: Multiple subscriptions declared at the same call site in a loop require a unique `{ key }` option",
    );
  }
  seenIdentitiesInPass.add(ident);

  const existing = subIdentityToSlot.get(ident);
  if (existing !== undefined) {
    subSeenGen[existing] = reconcileGen;
    subHandlers[existing] = handler;
    return;
  }

  const slot = allocSubSlot(ident, SUB_LISTEN);
  subStreamRefs[slot] = stream;
  subHandlers[slot] = handler;
  __pui_startPortStream(stream, slot, (ev: Event) => {
    if (subAlive[slot] === 1) {
      subHandlers[slot]?.(ev);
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
  const ident = makeSubIdentity(SUB_TASK, siteId, key);
  if (seenIdentitiesInPass.has(ident)) {
    throw new Error(
      "PUI610: Multiple subscriptions declared at the same call site in a loop require a unique `{ key }` option",
    );
  }
  seenIdentitiesInPass.add(ident);

  const token = restartOn !== undefined ? restartOn : JSON.stringify([req.port, req.op, req.args]);
  const existing = subIdentityToSlot.get(ident);
  if (existing !== undefined) {
    subSeenGen[existing] = reconcileGen;
    subHandlers[existing] = handler;
    if (!Object.is(subRestartKeys[existing], token)) {
      if (subReqId[existing]! > 0) {
        __pui_cancelPortTask(subReqId[existing]!);
      }
      subRestartKeys[existing] = token;
      subReqId[existing] = __pui_startPortTask(req, (res) => {
        if (subAlive[existing] === 1) {
          subHandlers[existing]?.(res);
        }
      });
    }
    return;
  }

  const slot = allocSubSlot(ident, SUB_TASK);
  subRestartKeys[slot] = token;
  subHandlers[slot] = handler;
  subReqId[slot] = __pui_startPortTask(req, (res) => {
    if (subAlive[slot] === 1) {
      subHandlers[slot]?.(res);
    }
  });
}

export function __pui_subEnd(): void {
  for (let slot = 1; slot < subTop; slot++) {
    if (subAlive[slot] === 1 && subSeenGen[slot] !== reconcileGen) {
      cancelSubSlot(slot);
    }
  }
  seenIdentitiesInPass.clear();
}

const callSiteStrToId = new Map<string, number>();
let nextCallSiteId = 10000;

function resolveReferenceCallSiteId(): number {
  const stack = new Error().stack;
  if (stack) {
    const lines = stack.split("\n");
    // lines[0] = "Error", lines[1] = resolveReferenceCallSiteId, lines[2] = referenceSubBuilder.*, lines[3] = user call site!
    const caller = lines[3]?.trim();
    if (caller) {
      let id = callSiteStrToId.get(caller);
      if (id === undefined) {
        id = nextCallSiteId++;
        callSiteStrToId.set(caller, id);
      }
      return id;
    }
  }
  return ++callSiteAutoCounter;
}

/**
 * Reference TS `Sub` builder object passed to `subscriptions(m, sub)`.
 */
export const referenceSubBuilder: Sub = {
  every(ms, handler, options) {
    __pui_subEvery(resolveReferenceCallSiteId(), ms, handler, options?.key);
  },
  after(ms, handler, options) {
    __pui_subAfter(resolveReferenceCallSiteId(), ms, handler, options?.restartOn, options?.key);
  },
  frame(handler, options) {
    __pui_subFrame(resolveReferenceCallSiteId(), handler, options?.key);
  },
  button(name, handler, options) {
    __pui_subButton(resolveReferenceCallSiteId(), name, handler, options?.on ?? "press", options?.key);
  },
  listen(stream, handler, options) {
    __pui_subListen(resolveReferenceCallSiteId(), stream, handler, options?.key);
  },
  task(req, handler, options) {
    __pui_subTask(resolveReferenceCallSiteId(), req, handler, options?.restartOn, options?.key);
  },
};

/**
 * Fire all due timers and per-frame subscriptions at `nowMs`.
 */
export function __pui_fireDueTimersAndFrameSubs(nowMs: number): void {
  const dtMs = Math.max(0, nowMs - lastFrameClockMs);
  lastFrameClockMs = nowMs;
  currentClockMs = nowMs;

  // Fire per-frame subscriptions first in deterministic registration order
  if (activeFrameSubCount > 0) {
    for (let slot = 1; slot < subTop; slot++) {
      if (subAlive[slot] === 1 && subKind[slot] === SUB_FRAME) {
        subHandlers[slot]?.(nowMs, dtMs);
      }
    }
  }

  // Drain min-heap of all timers due at or before `nowMs` (bounded per tick to avoid infinite 0ms loops)
  let guard = 0;
  const maxFires = Math.max(64, heapSize * 4);
  while (heapSize > 0 && heapDueMs[0]! <= nowMs + 1e-6 && guard < maxFires) {
    guard += 1;
    const slot = heapSubSlot[0]!;
    const due = heapDueMs[0]!;
    if (subAlive[slot] === 0) {
      heapRemove(slot);
      continue;
    }
    const kind = subKind[slot]!;
    if (kind === SUB_AFTER) {
      heapRemove(slot);
      subFiredOnce[slot] = 1;
      subHandlers[slot]?.();
    } else if (kind === SUB_EVERY) {
      const interval = subIntervalMs[slot]!;
      // Advance next deadline deterministically without drift; skip missed intervals if clock jumped far ahead
      let nextDue = due + interval;
      if (nextDue <= nowMs) {
        const steps = Math.floor((nowMs - due) / interval) + 1;
        nextDue = due + steps * interval;
      }
      heapSchedule(slot, nextDue);
      subHandlers[slot]?.(nowMs);
    } else {
      heapRemove(slot);
    }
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
  for (let slot = 1; slot < subTop; slot++) {
    if (subAlive[slot] === 1 && subKind[slot] === SUB_BUTTON && subButtonTriggers[slot] === trigger) {
      const targetMask = subButtonMask[slot]!;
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
  for (let slot = 1; slot < subTop; slot++) {
    if (subAlive[slot] === 1) {
      cancelSubSlot(slot);
    }
  }
  heapSize = 0;
  subTop = 1;
  freeSubHead = 0;
  reconcileGen = 0;
  callSiteAutoCounter = 0;
  activeFrameSubCount = 0;
  currentClockMs = 0;
  lastFrameClockMs = 0;
  subIdentityToSlot.clear();
  seenIdentitiesInPass.clear();
}
