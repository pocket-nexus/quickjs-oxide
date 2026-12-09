/**
 * Bounded ring message queue with flat-record scalar/string splitting
 * (docs/perceus-ui/implementation.md Section 6.1 & 6.2).
 *
 * The queue holds zero object references: flat-record arguments (such as `Result<T>`
 * or `{ ax, ay, az }`) are decomposed into scalar/string arena slots on entry (`PUI220`).
 */

import {
  LENS_PATH_SYMBOL,
  RAW_TARGET_SYMBOL,
  __pui_assertPlainDataOrBasic,
  __pui_clonePlainOrBasic,
  __pui_freezePlainOrBasic,
} from "./constants";

export type LensSegment =
  | { readonly kind: "field"; readonly prop: string }
  | { readonly kind: "index"; readonly index: number }
  | {
      readonly kind: "key";
      readonly key: number | string;
      readonly indexHint: number;
      readonly keyFn?: (item: any, idx: number) => number | string;
    };

export type LensPath = readonly LensSegment[];

export interface RecordedMessage {
  readonly seq: number;
  readonly tick: number;
  readonly txId: number;
  readonly txName: string;
  readonly lens: LensPath;
  readonly args: readonly unknown[];
  readonly dirtyBits?: string;
}

const ARG_NUMBER = 0;
const ARG_BOOLEAN = 1;
const ARG_STRING = 2;
const ARG_NULL = 3;
const ARG_UNDEFINED = 4;
const ARG_FLAT_RECORD = 5;
const ARG_PLAIN_VALUE = 6;

let maxQueueCapacity = 1024;
let overflowPolicy: "drop-oldest" | "stop" = "drop-oldest";

// Interleaved 5-word ring buffer (`[txId, lensSlot, rowKeyStrIdx, argStart, argCount]` per slot) + `msgRowKeyNum`
let msgCap = 256;
let msgHead = 0;
let msgCount = 0;
let msgWords = new Int32Array(msgCap * 5);
let msgRowKeyNum = new Float64Array(msgCap);

// Lens table (pure path descriptors, zero model object references!)
const lensStore: LensPath[] = [[]];

// Scalar & string argument arena (reset whenever queue empties!)
let argCap = 512;
let argTop = 0;
let argKind = new Uint8Array(argCap);
let argNum = new Float64Array(argCap);
let argStrIdx = new Int32Array(argCap);
const argStrings: string[] = [];
const argValues: unknown[] = [];

// DevTools message log channel (disabled by default in release; enabled by `test.ts` or `__pui_devtools_enabled`)
let messageSeq = 0;
let devLoggingEnabled = false;
const devMessageLog: RecordedMessage[] = [];
const txNameRegistry = new Map<number, string>();
const txDirtyRegistry = new Map<number, string>();

export function __pui_registerTxName(txId: number, name: string): void {
  txNameRegistry.set(txId, name);
}

export function __pui_getTxName(txId: number): string {
  return txNameRegistry.get(txId) ?? `tx#${txId}`;
}

export function __pui_registerTxDirtyBits(txId: number, dirtyHex: string): void {
  txDirtyRegistry.set(txId, dirtyHex);
}

export function __pui_getTxDirtyBits(txId: number): string {
  return txDirtyRegistry.get(txId) ?? "0x0";
}

export function __pui_configureQueue(
  maxSize: number,
  policy: "drop-oldest" | "stop" = "drop-oldest",
): void {
  maxQueueCapacity = Math.max(8, maxSize);
  overflowPolicy = policy;
}

export function __pui_setDevMessageLog(enabled: boolean): void {
  devLoggingEnabled = enabled;
}

export function __pui_getDevMessages(): readonly RecordedMessage[] {
  return devMessageLog;
}

export function __pui_clearDevMessages(): void {
  devMessageLog.length = 0;
}

function growMsgRing(): void {
  const newCap = msgCap * 2;
  const nextWords = new Int32Array(newCap * 5);
  const nextKeyN = new Float64Array(newCap);

  for (let i = 0; i < msgCount; i++) {
    const idx = (msgHead + i) % msgCap;
    const sb = idx * 5;
    const db = i * 5;
    nextWords[db] = msgWords[sb]!;
    nextWords[db + 1] = msgWords[sb + 1]!;
    nextWords[db + 2] = msgWords[sb + 2]!;
    nextWords[db + 3] = msgWords[sb + 3]!;
    nextWords[db + 4] = msgWords[sb + 4]!;
    nextKeyN[i] = msgRowKeyNum[idx]!;
  }

  msgWords = nextWords;
  msgRowKeyNum = nextKeyN;
  msgHead = 0;
  msgCap = newCap;
}

function ensureArgArena(extra: number): void {
  if (argTop + extra <= argCap) return;
  let c = argCap;
  while (c < argTop + extra) c *= 2;
  const nk = new Uint8Array(c);
  nk.set(argKind);
  argKind = nk;
  const nn = new Float64Array(c);
  nn.set(argNum);
  argNum = nn;
  const ns = new Int32Array(c);
  ns.set(argStrIdx);
  argStrIdx = ns;
  argCap = c;
}

function pushStringSlot(s: string): number {
  const idx = argStrings.length;
  argStrings.push(s);
  return idx;
}

function isScalarOrNull(v: unknown): boolean {
  const t = typeof v;
  return t === "number" || t === "boolean" || t === "string" || v === null || v === undefined;
}

function isFlatScalarRecord(v: unknown): boolean {
  if (v === null || typeof v !== "object" || Array.isArray(v)) return false;
  const rec = v as Record<string, unknown>;
  const keys = Object.keys(rec);
  for (let i = 0; i < keys.length; i++) {
    if (!isScalarOrNull(rec[keys[i]!])) return false;
  }
  return true;
}

function assertTxPlainArgument(value: unknown, seen?: Set<object>): void {
  if (value === null || value === undefined) return;
  const t = typeof value;
  if (t === "number" || t === "boolean" || t === "string") return;
  if (t === "function" || t === "symbol" || t === "bigint") {
    throw new TypeError(`PUI221: Transaction argument must be plain data, got ${t}`);
  }
  if (t !== "object") return;
  const obj = value as Record<symbol, unknown>;
  if (obj[RAW_TARGET_SYMBOL] !== undefined || obj[LENS_PATH_SYMBOL] !== undefined) {
    throw new TypeError("PUI221: Transaction argument cannot be a Draft or Focus reference");
  }
  if (Array.isArray(value)) {
    const active = seen ?? new Set<object>();
    if (active.has(value)) {
      throw new TypeError("PUI221: Transaction argument must be acyclic plain data");
    }
    active.add(value);
    for (let i = 0; i < value.length; i++) {
      assertTxPlainArgument(value[i], active);
    }
    active.delete(value);
    return;
  }
  try {
    __pui_assertPlainDataOrBasic(value, "Transaction argument", seen);
  } catch (err) {
    const msg = err instanceof Error ? err.message.replace(/^PUI103:/, "PUI221:") : String(err);
    throw new TypeError(msg);
  }
  const active = seen ?? new Set<object>();
  active.add(value as object);
  const rec = value as Record<string, unknown>;
  const keys = Object.keys(rec);
  for (let i = 0; i < keys.length; i++) {
    assertTxPlainArgument(rec[keys[i]!], active);
  }
  active.delete(value as object);
}

/**
 * Encode one transaction argument into the ring queue arena.
 * - Rejects any non-plain data (`function`, class instance, `Draft`, `Focus`, `Map`, `Set`,
 *   `Date`, `RegExp`, cycles) with `PUI221` (rule of meaning).
 * - Splits scalars, strings, flat scalar records, and `Result<FlatRecord>` into scalar/string
 *   arena slots with zero object allocation.
 * - Preserves nested plain objects and plain arrays (`PUI220` speed finding at compile time)
 *   as plain data in permissive / reference execution (`diagnostics.md` PUI220).
 */
function writeFlatArg(value: unknown, allowResultEnvelope = true): void {
  const t = typeof value;
  if (t === "number") {
    ensureArgArena(1);
    argKind[argTop] = ARG_NUMBER;
    argNum[argTop] = value as number;
    argTop += 1;
    return;
  }
  if (t === "boolean") {
    ensureArgArena(1);
    argKind[argTop] = ARG_BOOLEAN;
    argNum[argTop] = (value as boolean) ? 1 : 0;
    argTop += 1;
    return;
  }
  if (t === "string") {
    ensureArgArena(1);
    argKind[argTop] = ARG_STRING;
    argStrIdx[argTop] = pushStringSlot(value as string);
    argTop += 1;
    return;
  }
  if (value === null) {
    ensureArgArena(1);
    argKind[argTop] = ARG_NULL;
    argTop += 1;
    return;
  }
  if (value === undefined) {
    ensureArgArena(1);
    argKind[argTop] = ARG_UNDEFINED;
    argTop += 1;
    return;
  }
  // `PUI220` / `PUI221` withdrawn (`D20`): transaction arguments may be any value.
  // Scalars, strings, and flat scalar records travel in zero-allocation typed slots;
  // any other value (nested objects, arrays, functions, class instances) travels directly in `argValues`.
  if (t === "object" && !Array.isArray(value)) {
    const rec = value as Record<string, unknown>;
    const proto = Object.getPrototypeOf(rec);
    if (proto === Object.prototype || proto === null) {
      const keys = Object.keys(rec);
      const isResultWrapper =
        allowResultEnvelope &&
        keys.length === 2 &&
        typeof rec.ok === "boolean" &&
        ("value" in rec || "error" in rec);

      let canFlatten = true;
      for (let i = 0; i < keys.length; i++) {
        const k = keys[i]!;
        const fv = rec[k];
        if (!isScalarOrNull(fv)) {
          if (isResultWrapper && (k === "value" || k === "error") && isFlatScalarRecord(fv)) {
            continue;
          }
          canFlatten = false;
          break;
        }
      }
      if (canFlatten) {
        ensureArgArena(1 + keys.length * 2);
        argKind[argTop] = ARG_FLAT_RECORD;
        argNum[argTop] = keys.length;
        argTop += 1;
        for (let i = 0; i < keys.length; i++) {
          const k = keys[i]!;
          ensureArgArena(1);
          argKind[argTop] = ARG_STRING;
          argStrIdx[argTop] = pushStringSlot(k);
          argTop += 1;
          writeFlatArg(rec[k], false);
        }
        return;
      }
    }
  }
  ensureArgArena(1);
  argKind[argTop] = ARG_PLAIN_VALUE;
  const valIdx = argValues.length;
  argValues.push(value);
  argStrIdx[argTop] = valIdx;
  argTop += 1;
}

function readFlatArg(cursor: { pos: number }): unknown {
  const pos = cursor.pos++;
  const kind = argKind[pos]!;
  switch (kind) {
    case ARG_NUMBER:
      return argNum[pos]!;
    case ARG_BOOLEAN:
      return argNum[pos]! !== 0;
    case ARG_STRING:
      return argStrings[argStrIdx[pos]!] ?? "";
    case ARG_NULL:
      return null;
    case ARG_UNDEFINED:
      return undefined;
    case ARG_FLAT_RECORD: {
      const fieldCount = argNum[pos]!;
      const obj: Record<string, unknown> = {};
      for (let i = 0; i < fieldCount; i++) {
        const keyPos = cursor.pos++;
        const key = argStrings[argStrIdx[keyPos]!] ?? "";
        obj[key] = readFlatArg(cursor);
      }
      return obj;
    }
    case ARG_PLAIN_VALUE:
      return __pui_clonePlainOrBasic(argValues[argStrIdx[pos]!]);
    default:
      return undefined;
  }
}

export interface QueueOverflowHandler {
  (policy: "drop-oldest" | "stop", maxCap: number): void;
}

let onOverflowCallback: QueueOverflowHandler | null = null;
let currentTickForLog = 0;

export function __pui_setQueueOverflowHandler(fn: QueueOverflowHandler | null): void {
  onOverflowCallback = fn;
}

export function __pui_setQueueLogTick(tick: number): void {
  currentTickForLog = tick;
}

/**
 * Enqueue a transaction message into the typed-array ring queue.
 */
export function __pui_dispatch(
  txId: number,
  lens: LensPath = [],
  args: readonly unknown[] = [],
): boolean {
  if (msgCount >= maxQueueCapacity) {
    onOverflowCallback?.(overflowPolicy, maxQueueCapacity);
    if (overflowPolicy === "stop") {
      throw new Error(`Perceus-UI: message queue exceeded maximum capacity (${maxQueueCapacity})`);
    }
    // drop-oldest: advance head by 1
    msgHead = (msgHead + 1) % msgCap;
    msgCount -= 1;
  }

  // Validate and flatten arguments before mutating ring metadata so a PUI221 error is atomic
  const startOffset = argTop;
  const startStrLen = argStrings.length;
  const startValLen = argValues.length;
  try {
    for (let i = 0; i < args.length; i++) {
      writeFlatArg(args[i]);
    }
  } catch (err) {
    argTop = startOffset;
    argStrings.length = startStrLen;
    argValues.length = startValLen;
    throw err;
  }

  if (msgCount >= msgCap) {
    growMsgRing();
  }

  const slot = (msgHead + msgCount) % msgCap;
  const lensId = lens.length === 0 ? 0 : lensStore.push(lens) - 1;
  const wb = slot * 5;
  msgWords[wb] = txId;
  msgWords[wb + 1] = lensId;
  msgWords[wb + 2] = -1;
  msgWords[wb + 3] = startOffset;
  msgWords[wb + 4] = args.length;
  msgCount += 1;

  if (devLoggingEnabled || globalThis.__pui_devtools_enabled === true) {
    // Reconstruct scalar snapshot from arena so no input object reference is retained
    const cursor = { pos: startOffset };
    const snapArgs: unknown[] = [];
    for (let i = 0; i < args.length; i++) {
      snapArgs.push(readFlatArg(cursor));
    }
    devMessageLog.push({
      seq: ++messageSeq,
      tick: currentTickForLog,
      txId,
      txName: __pui_getTxName(txId),
      lens,
      args: snapArgs,
      dirtyBits: __pui_getTxDirtyBits(txId),
    });
  }

  return true;
}

export function __pui_queueSize(): number {
  return msgCount;
}

export { msgCount as __pui_Q_COUNT };

/**
 * Fast 0-arg root-lens enqueue (`__pui_enqueue0`): zero `arguments`, zero Symbol lookup,
 * zero devtools unflatten allocation when devtools logging is off.
 */
export function __pui_enqueue0(txId: number): void {
  if (msgCount >= maxQueueCapacity) {
    onOverflowCallback?.(overflowPolicy, maxQueueCapacity);
    if (overflowPolicy === "stop") {
      throw new Error(`Perceus-UI: message queue exceeded maximum capacity (${maxQueueCapacity})`);
    }
    msgHead = (msgHead + 1) % msgCap;
    msgCount -= 1;
  }
  if (msgCount >= msgCap) {
    growMsgRing();
  }
  const slot = (msgHead + msgCount) % msgCap;
  const wb = slot * 5;
  msgWords[wb] = txId;
  msgWords[wb + 1] = 0;
  msgWords[wb + 2] = -1;
  msgWords[wb + 3] = argTop;
  msgWords[wb + 4] = 0;
  msgRowKeyNum[slot] = 0;
  msgCount += 1;
  if (devLoggingEnabled || globalThis.__pui_devtools_enabled === true) {
    devMessageLog.push({
      seq: ++messageSeq,
      tick: currentTickForLog,
      txId,
      txName: __pui_getTxName(txId),
      lens: [],
      args: [],
      dirtyBits: __pui_getTxDirtyBits(txId),
    });
  }
}

/**
 * Single-message 0-arg root-lens fast pop (`__pui_popFastRoot0`):
 * If the queue holds exactly 1 message with `lensId === 0 && argCount === 0`,
 * pops and compacts in O(1) and returns `txId >= 0`; otherwise returns `-1`.
 */
export function __pui_popFastRoot0(): number {
  if (msgCount !== 1) return -1;
  const wb = msgHead * 5;
  if (msgWords[wb + 1]! !== 0 || msgWords[wb + 4]! !== 0) return -1;
  const id = msgWords[wb]!;
  msgHead = 0;
  msgCount = 0;
  argTop = 0;
  return id;
}

export interface DequeuedMessage {
  readonly txId: number;
  readonly lens: LensPath;
  readonly argStart: number;
  readonly argCount: number;
}

export function __pui_popMessage(): DequeuedMessage | null {
  if (msgCount === 0) return null;
  const wb = msgHead * 5;
  msgHead = (msgHead + 1) % msgCap;
  msgCount -= 1;

  return {
    txId: msgWords[wb]!,
    lens: lensStore[msgWords[wb + 1]!] ?? [],
    argStart: msgWords[wb + 3]!,
    argCount: msgWords[wb + 4]!,
  };
}

// ---- Zero-allocation scalar AOT queue entry points (`Implementation §6.2`) ----

export function __pui_beginAotMessage(): number {
  return argTop;
}

export function __pui_pushArgNum(val: number): void {
  ensureArgArena(1);
  argKind[argTop] = ARG_NUMBER;
  argNum[argTop] = val;
  argTop += 1;
}

export function __pui_pushArgBool(val: boolean): void {
  ensureArgArena(1);
  argKind[argTop] = ARG_BOOLEAN;
  argNum[argTop] = val ? 1 : 0;
  argTop += 1;
}

export function __pui_pushArgStr(val: string): void {
  ensureArgArena(1);
  argKind[argTop] = ARG_STRING;
  argStrIdx[argTop] = argStrings.push(val) - 1;
  argTop += 1;
}

export function __pui_commitAotMessage(
  txId: number,
  lensId: number,
  rowKeyNum: number,
  rowKeyStr: string,
  argStart: number,
  argCount: number,
): void {
  if (msgCount >= maxQueueCapacity) {
    onOverflowCallback?.(overflowPolicy, maxQueueCapacity);
    if (overflowPolicy === "stop") {
      throw new Error(`Perceus-UI: message queue exceeded maximum capacity (${maxQueueCapacity})`);
    }
    msgHead = (msgHead + 1) % msgCap;
    msgCount -= 1;
  }
  if (msgCount >= msgCap) {
    growMsgRing();
  }
  const slot = (msgHead + msgCount) % msgCap;
  const wb = slot * 5;
  msgWords[wb] = txId;
  msgWords[wb + 1] = lensId;
  msgWords[wb + 2] = rowKeyStr.length > 0 ? argStrings.push(rowKeyStr) - 1 : -1;
  msgWords[wb + 3] = argStart;
  msgWords[wb + 4] = argCount;
  msgRowKeyNum[slot] = rowKeyNum;
  msgCount += 1;

  if (globalThis.__pui_devtools_enabled === true) {
    const lens: LensPath =
      lensId === 0
        ? []
        : rowKeyStr.length > 0
          ? [{ kind: "key", key: rowKeyStr, indexHint: lensId }]
          : Number.isFinite(rowKeyNum) && rowKeyNum !== 0
            ? [{ kind: "key", key: rowKeyNum, indexHint: lensId }]
            : [{ kind: "index", index: lensId }];
    devMessageLog.push({
      seq: ++messageSeq,
      tick: currentTickForLog,
      txId,
      txName: __pui_getTxName(txId),
      lens,
      args: __pui_unflattenMessageArgs(argStart, argCount),
      dirtyBits: __pui_getTxDirtyBits(txId),
    });
  }
}

/**
 * Direct AOT lens enqueue (`__pui_enqueueAotLens(txId, lensId, ...args)`):
 * used by compiled subscription callbacks dispatching root or slice transactions
 * without allocating a Focus proxy or holding a Model reference.
 */
export function __pui_enqueueAotLens(txId: number, lensId: number): void {
  const start = argTop;
  const argCount = arguments.length - 2;
  if (argCount > 0) {
    const startStrLen = argStrings.length;
    const startValLen = argValues.length;
    try {
      for (let i = 2; i < arguments.length; i++) {
        writeFlatArg(arguments[i]);
      }
    } catch (err) {
      argTop = start;
      argStrings.length = startStrLen;
      argValues.length = startValLen;
      throw err;
    }
  }
  __pui_commitAotMessage(txId, lensId, 0, "", start, argCount);
}

export function __pui_popMessageSlot(): number {
  if (msgCount === 0) return -1;
  const slot = msgHead;
  msgHead = (msgHead + 1) % msgCap;
  msgCount -= 1;
  return slot;
}

export function __pui_slotTxId(slot: number): number {
  return msgWords[slot * 5]!;
}

export function __pui_slotLensId(slot: number): number {
  return msgWords[slot * 5 + 1]!;
}

export function __pui_slotRowKeyNum(slot: number): number {
  return msgRowKeyNum[slot]!;
}

export function __pui_slotRowKeyStr(slot: number): string {
  const sidx = msgWords[slot * 5 + 2]!;
  return sidx >= 0 ? (argStrings[sidx] ?? "") : "";
}

export function __pui_slotArgStart(slot: number): number {
  return msgWords[slot * 5 + 3]!;
}

export function __pui_slotArgCount(slot: number): number {
  return msgWords[slot * 5 + 4]!;
}

export function __pui_readArgNum(argOffset: number): number {
  return argNum[argOffset]!;
}

export function __pui_readArgBool(argOffset: number): boolean {
  return argNum[argOffset]! !== 0;
}

export function __pui_readArgStr(argOffset: number): string {
  return argStrings[argStrIdx[argOffset]!] ?? "";
}

export function __pui_unflattenMessageArgs(argStart: number, argCount: number): unknown[] {
  if (argCount === 0) return [];
  const cursor = { pos: argStart };
  const out = new Array<unknown>(argCount);
  for (let i = 0; i < argCount; i++) {
    out[i] = readFlatArg(cursor);
  }
  return out;
}

/**
 * Reclaim argument arena and lens table storage once all messages in the queue have drained.
 */
export function __pui_compactQueueIfEmpty(): void {
  if (msgCount === 0) {
    msgHead = 0;
    argTop = 0;
    argStrings.length = 0;
    argValues.length = 0;
    lensStore.length = 1;
  }
}

export function __pui_resetQueue(): void {
  msgHead = 0;
  msgCount = 0;
  argTop = 0;
  argStrings.length = 0;
  argValues.length = 0;
  lensStore.length = 1;
  devMessageLog.length = 0;
  messageSeq = 0;
}
