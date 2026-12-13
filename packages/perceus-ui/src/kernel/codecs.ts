/**
 * Deterministic model & workspace codecs (`encode`, `decode`, `clone`), numeric workspaces
 * (`buffer`), deterministic PRNG (`nextRandom`), borrow-only array combinators
 * (`count`, `sum`, `min`, `max`, `select`), `cx`, `defineTheme`, and FNV-1a 32-bit hashing.
 */

import type {
  ArraySource,
  Draft,
  Focus,
  IndexView,
  NumericWorkspace,
  NumericWorkspaceConstructor,
  Owned,
  SelectOptions,
  Shared,
  ThemeConfig,
  TypedArrayInstance,
  WidenLocalValue,
} from "../types";
import {
  INDEX_VIEW_SYMBOL,
  LENS_PATH_SYMBOL,
  RAW_TARGET_SYMBOL,
  __pui_bootHooks,
  __pui_invokeConfigureGestures,
  __pui_registerKernelResetHook,
  __pui_registerPlainDataHooks,
  fnv1a32,
} from "./constants";

export { INDEX_VIEW_SYMBOL, LENS_PATH_SYMBOL, RAW_TARGET_SYMBOL, fnv1a32 };

export function unwrapModelValue<T>(val: T): T {
  if (val !== null && typeof val === "object") {
    const raw = (val as any)[RAW_TARGET_SYMBOL];
    if (raw !== undefined) {
      return raw as T;
    }
  }
  return val;
}

// ---------------------------------------------------------------------------
// Deterministic Canonical Codecs (`encode`, `decode`, `clone`)
// ---------------------------------------------------------------------------

function encodeValue(raw: unknown): string {
  const v = unwrapModelValue(raw);
  if (v === null || v === undefined) return "null";
  const t = typeof v;
  if (t === "boolean") return (v as boolean) ? "true" : "false";
  if (t === "number") {
    const n = v as number;
    if (!Number.isFinite(n)) return "null";
    if (Object.is(n, -0)) return "0";
    return String(n);
  }
  if (t === "string") {
    return JSON.stringify(v);
  }
  if (Array.isArray(v)) {
    let out = "[";
    for (let i = 0; i < v.length; i++) {
      if (i > 0) out += ",";
      out += encodeValue(v[i]);
    }
    out += "]";
    return out;
  }
  if (ArrayBuffer.isView(v)) {
    const arr = v as unknown as ArrayLike<number>;
    let out = "[";
    for (let i = 0; i < arr.length; i++) {
      if (i > 0) out += ",";
      out += encodeValue(arr[i]);
    }
    out += "]";
    return out;
  }
  if (v instanceof Date) {
    return JSON.stringify(v);
  }
  if (v instanceof Map || v instanceof Set || v instanceof RegExp) {
    return "{}";
  }
  if (t === "object") {
    const rec = v as Record<string, unknown>;
    const keys = Object.keys(rec).sort();
    let out = "{";
    let written = 0;
    for (let i = 0; i < keys.length; i++) {
      const k = keys[i]!;
      const fv = rec[k];
      if (fv === undefined || typeof fv === "function" || typeof fv === "symbol") continue;
      if (written > 0) out += ",";
      out += JSON.stringify(k) + ":" + encodeValue(fv);
      written += 1;
    }
    out += "}";
    return out;
  }
  return "null";
}

/**
 * Borrow-only deterministic encoder (`programming-model.md` Section 3.4).
 * Never invokes `JSON.stringify` on a model object so `PackedStruct` layout and
 * Perceus uniqueness are preserved (`C1`, `C6`, `PUI120`).
 */
export function encode<T>(value: T): string {
  return encodeValue(value);
}

/**
 * Decode compact canonical text back into a freshly owned model tree (`Section 3.4`).
 */
export function decode<T>(text: string): Owned<T> {
  return JSON.parse(text) as Owned<T>;
}

const sharedIslandValues = new WeakSet<object>();

/**
 * Explicitly clone a model value into an independent uniquely owned tree (`Section 3.3`).
 */
export function clone<T>(value: T | Focus<T> | Draft<T>): Owned<T> {
  const raw = unwrapModelValue(value);
  if (raw === null || typeof raw !== "object") {
    return raw as Owned<T>;
  }
  const isShared = sharedIslandValues.has(raw as object);
  if (raw instanceof Map) {
    const copy = new Map<unknown, unknown>();
    raw.forEach((v, k) => {
      copy.set(clone(k), clone(v));
    });
    if (isShared) sharedIslandValues.add(copy);
    return copy as unknown as Owned<T>;
  }
  if (raw instanceof Set) {
    const copy = new Set<unknown>();
    raw.forEach((v) => {
      copy.add(clone(v));
    });
    if (isShared) sharedIslandValues.add(copy);
    return copy as unknown as Owned<T>;
  }
  if (raw instanceof Date) {
    const copy = new Date(raw.getTime());
    if (isShared) sharedIslandValues.add(copy);
    return copy as unknown as Owned<T>;
  }
  if (raw instanceof RegExp) {
    const copy = new RegExp(raw.source, raw.flags);
    copy.lastIndex = raw.lastIndex;
    if (isShared) sharedIslandValues.add(copy);
    return copy as unknown as Owned<T>;
  }
  if (Array.isArray(raw)) {
    const copy = new Array(raw.length);
    for (let i = 0; i < raw.length; i++) {
      copy[i] = clone(raw[i]);
    }
    if (isShared) sharedIslandValues.add(copy);
    return copy as unknown as Owned<T>;
  }
  const proto = Object.getPrototypeOf(raw);
  if (proto !== null && proto !== Object.prototype) {
    // Non-plain class instance inside a `Shared<T>` island: preserve reference.
    if (isShared) sharedIslandValues.add(raw as object);
    return raw as unknown as Owned<T>;
  }
  const src = raw as Record<string, unknown>;
  const keys = Object.keys(src);
  const dst: Record<string, unknown> = proto === null ? Object.create(null) : {};
  for (let i = 0; i < keys.length; i++) {
    const k = keys[i]!;
    dst[k] = clone(src[k]);
  }
  if (isShared) sharedIslandValues.add(dst);
  return dst as Owned<T>;
}

// ---------------------------------------------------------------------------
// Plain-Data Validation, Deep Freeze, and `share` / `pack` Crossings (`D18`)
// ---------------------------------------------------------------------------

export function assertPlainData(value: unknown, context: string, seen?: Set<object>): void {
  const raw = unwrapModelValue(value);
  if (raw === null || raw === undefined) return;
  const t = typeof raw;
  if (t === "number" || t === "boolean" || t === "string") return;
  if (t === "function" || t === "symbol" || t === "bigint") {
    throw new TypeError(`PUI103: ${context} must be plain data, got ${t}`);
  }
  if (t !== "object") return;
  const obj = raw as object;
  if (sharedIslandValues.has(obj)) {
    return;
  }
  if (
    obj instanceof Map ||
    obj instanceof Set ||
    obj instanceof Date ||
    obj instanceof RegExp ||
    obj instanceof WeakMap ||
    obj instanceof WeakSet ||
    obj instanceof Promise ||
    ArrayBuffer.isView(obj) ||
    obj instanceof ArrayBuffer
  ) {
    const ctorName = obj.constructor?.name ?? "non-plain object";
    throw new TypeError(`PUI103: ${context} must be plain data without ${ctorName}`);
  }
  const active = seen ?? new Set<object>();
  if (active.has(obj)) {
    throw new TypeError(`PUI103: ${context} must be acyclic plain data (cycle detected)`);
  }
  active.add(obj);
  if (Array.isArray(obj)) {
    for (let i = 0; i < obj.length; i++) {
      assertPlainData(obj[i], context, active);
    }
  } else {
    const proto = Object.getPrototypeOf(obj);
    if (proto !== null && proto !== Object.prototype) {
      const ctorName = (obj as { constructor?: { name?: string } }).constructor?.name ?? "class";
      throw new TypeError(`PUI103: ${context} must be plain data, got ${ctorName} instance`);
    }
    const rec = obj as Record<string, unknown>;
    if (Object.getOwnPropertySymbols(rec).length > 0) {
      throw new TypeError(`PUI103: ${context} cannot contain symbol properties`);
    }
    const keys = Object.keys(rec);
    for (let i = 0; i < keys.length; i++) {
      assertPlainData(rec[keys[i]!], context, active);
    }
  }
  active.delete(obj);
}

export function deepFreezePlain<T>(value: T): T {
  if (value === null || value === undefined || typeof value !== "object") {
    return value;
  }
  if (
    ArrayBuffer.isView(value) ||
    value instanceof ArrayBuffer ||
    value instanceof Map ||
    value instanceof Set ||
    value instanceof Date ||
    value instanceof RegExp
  ) {
    return value;
  }
  if (Array.isArray(value)) {
    for (let i = 0; i < value.length; i++) {
      deepFreezePlain(value[i]);
    }
    return Object.freeze(value);
  }
  const proto = Object.getPrototypeOf(value);
  if (proto !== null && proto !== Object.prototype) {
    return value;
  }
  const rec = value as Record<string, unknown>;
  const keys = Object.keys(rec);
  for (let i = 0; i < keys.length; i++) {
    const k = keys[i]!;
    deepFreezePlain(rec[k]);
  }
  return Object.freeze(value);
}

export function share<T>(value: T | Focus<T> | Draft<T>): Shared<T> {
  if (value === null || value === undefined || typeof value !== "object") {
    return value as Shared<T>;
  }
  const cloned = clone<T>(value as T);
  const frozen = deepFreezePlain(cloned);
  if (frozen !== null && typeof frozen === "object") {
    sharedIslandValues.add(frozen as object);
  }
  return frozen as Shared<T>;
}

/**
 * Cross from ordinary JS data into a newly owned linear tree value (`D18`, `Section 2.4`):
 * validates acyclic plain data (`PUI103`) and copies field by field into a fresh tree.
 */
export function pack<T>(value: unknown): Owned<T> {
  assertPlainData(value, "pack() value");
  return clone(value as T);
}

// ---------------------------------------------------------------------------
// Numeric Workspaces (`buffer`, Section 3.5)
// ---------------------------------------------------------------------------

interface RegisteredWorkspace {
  readonly id: number;
  readonly array: TypedArrayInstance;
  readonly initialCopy: Float64Array;
}

const registeredWorkspaces: RegisteredWorkspace[] = [];

/**
 * Declare a fixed-length numeric workspace at module top level (`Section 3.5`).
 * Part of application state: saved and restored by checkpoints, recovery, and replays.
 */
export function buffer<T extends TypedArrayInstance>(
  ctor: NumericWorkspaceConstructor<T>,
  length: number,
): NumericWorkspace<T> {
  if (!Number.isInteger(length) || length < 0) {
    throw new Error(`Perceus-UI: buffer() length must be a non-negative integer, got ${length}`);
  }
  const instance = new ctor(length);
  const id = registeredWorkspaces.length + 1;
  Object.defineProperty(instance, "__puiWorkspaceId", {
    value: id,
    enumerable: false,
    writable: false,
    configurable: false,
  });
  const initialCopy = new Float64Array(length);
  for (let i = 0; i < length; i++) {
    initialCopy[i] = (instance as unknown as ArrayLike<number>)[i]!;
  }
  registeredWorkspaces.push({ id, array: instance, initialCopy });
  return instance as NumericWorkspace<T>;
}

export function __pui_snapshotWorkspaces(): number[][] {
  const snap: number[][] = [];
  for (let i = 0; i < registeredWorkspaces.length; i++) {
    const arr = registeredWorkspaces[i]!.array as unknown as ArrayLike<number>;
    const row = new Array<number>(arr.length);
    for (let j = 0; j < arr.length; j++) {
      row[j] = arr[j]!;
    }
    snap.push(row);
  }
  return snap;
}

export function __pui_restoreWorkspaces(snap: readonly (readonly number[])[]): void {
  const count = Math.min(snap.length, registeredWorkspaces.length);
  for (let i = 0; i < count; i++) {
    const target = registeredWorkspaces[i]!.array as unknown as {
      length: number;
      [idx: number]: number;
    };
    const src = snap[i]!;
    const len = Math.min(target.length, src.length);
    for (let j = 0; j < len; j++) {
      target[j] = src[j]!;
    }
  }
}

export function __pui_resetWorkspacesToInitial(): void {
  for (let i = 0; i < registeredWorkspaces.length; i++) {
    const entry = registeredWorkspaces[i]!;
    const target = entry.array as unknown as { length: number; [idx: number]: number };
    for (let j = 0; j < entry.initialCopy.length; j++) {
      target[j] = entry.initialCopy[j]!;
    }
  }
}

// ---------------------------------------------------------------------------
// Deterministic Seeded PRNG (`nextRandom`, Section 4.4)
// ---------------------------------------------------------------------------

/**
 * Advance a deterministic 32-bit PRNG state stored on a draft `{ seed: number }`
 * and return a uniform float in `[0, 1)`. Zero host entropy call (`PUI214`).
 */
export function nextRandom(draftWithSeed: { seed: number }): number;
export function nextRandom(seed: number): { readonly seed: number; readonly value: number };
export function nextRandom(
  arg: { seed: number } | number,
): number | { readonly seed: number; readonly value: number } {
  if (typeof arg === "number") {
    let s = (arg | 0) + 0x6d2b79f5;
    let t = Math.imul(s ^ (s >>> 15), 1 | s);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    const value = ((t ^ (t >>> 14)) >>> 0) / 4294967296;
    return { seed: s | 0, value };
  }
  let s = ((arg.seed | 0) + 0x6d2b79f5) | 0;
  if (s === 0) s = 1;
  arg.seed = s;
  let t = Math.imul(s ^ (s >>> 15), 1 | s);
  t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
  return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
}

// ---------------------------------------------------------------------------
// Borrow-Only Array Combinators (`count`, `sum`, `min`, `max`, `select`, Section 6.3)
// ---------------------------------------------------------------------------

export function isIndexView<T>(source: unknown): source is IndexView<T> {
  return (
    source !== null &&
    typeof source === "object" &&
    (source as any)[INDEX_VIEW_SYMBOL] === true
  );
}

export function iterateSource<T>(
  source: ArraySource<T>,
  visitor: (item: Focus<T>, originalIndex: number, viewIndex: number) => void,
): void {
  if (isIndexView<T>(source)) {
    const backing = source.source as ArrayLike<Focus<T>>;
    const idxs = source.indices;
    for (let i = 0; i < source.count; i++) {
      const orig = idxs[i]!;
      visitor(backing[orig]!, orig, i);
    }
    return;
  }
  const arr = source as unknown as ArrayLike<Focus<T>>;
  const len = arr.length;
  for (let i = 0; i < len; i++) {
    visitor(arr[i]!, i, i);
  }
}

export function some<T>(
  source: ArraySource<T>,
  predicate: (item: Focus<T>, index: number) => boolean,
): boolean {
  if (isIndexView<T>(source)) {
    const backing = source.source as ArrayLike<Focus<T>>;
    for (let i = 0; i < source.count; i++) {
      if (predicate(backing[source.indices[i]!]!, i)) return true;
    }
    return false;
  }
  const arr = source as unknown as ArrayLike<Focus<T>>;
  for (let i = 0; i < arr.length; i++) {
    if (predicate(arr[i]!, i)) return true;
  }
  return false;
}

export function every<T>(
  source: ArraySource<T>,
  predicate: (item: Focus<T>, index: number) => boolean,
): boolean {
  if (isIndexView<T>(source)) {
    const backing = source.source as ArrayLike<Focus<T>>;
    for (let i = 0; i < source.count; i++) {
      if (!predicate(backing[source.indices[i]!]!, i)) return false;
    }
    return true;
  }
  const arr = source as unknown as ArrayLike<Focus<T>>;
  for (let i = 0; i < arr.length; i++) {
    if (!predicate(arr[i]!, i)) return false;
  }
  return true;
}

export function indexOf<T>(
  source: ArraySource<T>,
  searchElement: T,
  fromIndex = 0,
): number {
  const target = unwrapModelValue(searchElement);
  const start = Math.max(0, fromIndex | 0);
  if (isIndexView<T>(source)) {
    const backing = source.source as ArrayLike<unknown>;
    for (let i = start; i < source.count; i++) {
      if (Object.is(unwrapModelValue(backing[source.indices[i]!]), target)) return i;
    }
    return -1;
  }
  const arr = source as unknown as ArrayLike<unknown>;
  for (let i = start; i < arr.length; i++) {
    if (Object.is(unwrapModelValue(arr[i]), target)) return i;
  }
  return -1;
}

export function includes<T>(
  source: ArraySource<T>,
  searchElement: T,
  fromIndex = 0,
): boolean {
  return indexOf(source, searchElement, fromIndex) !== -1;
}

export function find<T>(
  source: ArraySource<T>,
  predicate: (item: Focus<T>, index: number) => boolean,
): Focus<T> | null {
  if (isIndexView<T>(source)) {
    const backing = source.source as ArrayLike<Focus<T>>;
    for (let i = 0; i < source.count; i++) {
      const el = backing[source.indices[i]!]!;
      if (predicate(el, i)) return el;
    }
    return null;
  }
  const arr = source as unknown as ArrayLike<Focus<T>>;
  for (let i = 0; i < arr.length; i++) {
    const el = arr[i]!;
    if (predicate(el, i)) return el;
  }
  return null;
}

export function findIndex<T>(
  source: ArraySource<T>,
  predicate: (item: Focus<T>, index: number) => boolean,
): number {
  if (isIndexView<T>(source)) {
    const backing = source.source as ArrayLike<Focus<T>>;
    for (let i = 0; i < source.count; i++) {
      if (predicate(backing[source.indices[i]!]!, i)) return i;
    }
    return -1;
  }
  const arr = source as unknown as ArrayLike<Focus<T>>;
  for (let i = 0; i < arr.length; i++) {
    if (predicate(arr[i]!, i)) return i;
  }
  return -1;
}

export function reduce<T, Acc>(
  source: ArraySource<T>,
  callbackfn: (acc: WidenLocalValue<Acc>, item: Focus<T>, index: number) => WidenLocalValue<Acc>,
  initialValue: Acc,
): WidenLocalValue<Acc> {
  let acc = initialValue as unknown as WidenLocalValue<Acc>;
  iterateSource(source, (item, _origIdx, viewIdx) => {
    acc = callbackfn(acc, item, viewIdx);
  });
  return acc;
}

export function count<T>(
  source: ArraySource<T>,
  predicate?: (item: Focus<T>, index: number) => boolean,
): number {
  if (!predicate) {
    return isIndexView<T>(source)
      ? source.count
      : (source as unknown as ArrayLike<unknown>).length;
  }
  let total = 0;
  iterateSource(source, (item, _origIdx, viewIdx) => {
    if (predicate(item, viewIdx)) total += 1;
  });
  return total;
}

export function sum<T>(
  source: ArraySource<T>,
  selector: (item: Focus<T>, index: number) => number,
): number {
  let acc = 0;
  iterateSource(source, (item, _origIdx, viewIdx) => {
    acc += selector(item, viewIdx);
  });
  return acc;
}

export function min<T>(
  source: ArraySource<T>,
  selector: (item: Focus<T>, index: number) => number,
): number {
  let best = Number.POSITIVE_INFINITY;
  iterateSource(source, (item, _origIdx, viewIdx) => {
    const v = selector(item, viewIdx);
    if (v < best) best = v;
  });
  return best;
}

export function max<T>(
  source: ArraySource<T>,
  selector: (item: Focus<T>, index: number) => number,
): number {
  let best = Number.NEGATIVE_INFINITY;
  iterateSource(source, (item, _origIdx, viewIdx) => {
    const v = selector(item, viewIdx);
    if (v > best) best = v;
  });
  return best;
}

/**
 * Build a non-materializing `IndexView<T>` backed by an `Int32Array` of element indices
 * (`Design` Section 6 Rule 3 & `Programming model` Section 6.3).
 * Never stores model object references in an auxiliary JavaScript array (I1).
 */
export function select<T>(source: ArraySource<T>, options: SelectOptions<T> = {}): IndexView<T> {
  const { where, order } = options;

  if (isIndexView<T>(source)) {
    const backing = source.source as ArrayLike<Focus<T>>;
    const temp: number[] = [];
    for (let i = 0; i < source.count; i++) {
      const origIdx = source.indices[i]!;
      const item = backing[origIdx]!;
      if (!where || where(item, i)) {
        temp.push(origIdx);
      }
    }
    if (order) {
      temp.sort((ia, ib) => order(backing[ia]!, backing[ib]!));
    }
    const indices = new Int32Array(temp);
    return {
      [INDEX_VIEW_SYMBOL]: true,
      source: backing,
      indices,
      count: indices.length,
    } as unknown as IndexView<T>;
  }

  const arr = source as unknown as ArrayLike<Focus<T>>;
  const len = arr.length;
  const temp: number[] = [];
  for (let i = 0; i < len; i++) {
    if (!where || where(arr[i]!, i)) {
      temp.push(i);
    }
  }
  if (order) {
    temp.sort((ia, ib) => order(arr[ia]!, arr[ib]!));
  }
  const indices = new Int32Array(temp);
  return {
    [INDEX_VIEW_SYMBOL]: true,
    source: arr,
    indices,
    count: indices.length,
  } as unknown as IndexView<T>;
}

// ---------------------------------------------------------------------------
// Style & Theme Helpers (`cx`, `defineTheme`, Section 13)
// ---------------------------------------------------------------------------

export function cx(
  ...parts: ReadonlyArray<string | false | null | undefined | 0 | "">
): string {
  let out = "";
  for (let i = 0; i < parts.length; i++) {
    const p = parts[i];
    if (typeof p === "string" && p.length > 0) {
      out = out.length > 0 ? out + " " + p : p;
    }
  }
  return out;
}

let activeTheme: ThemeConfig | null = null;

export function defineTheme<T extends ThemeConfig>(theme: T): Readonly<T> {
  activeTheme = theme;
  __pui_invokeConfigureGestures(theme.gestures);
  return Object.freeze({ ...theme });
}

export function __pui_getActiveTheme(): ThemeConfig | null {
  return activeTheme;
}

__pui_registerPlainDataHooks(assertPlainData, clone as <T>(val: T) => T, deepFreezePlain);
__pui_registerKernelResetHook(__pui_resetWorkspacesToInitial);
__pui_bootHooks.snapshotWorkspaces = __pui_snapshotWorkspaces;
__pui_bootHooks.restoreWorkspaces = __pui_restoreWorkspaces;
__pui_bootHooks.snapshotWorkspacesJson = (): string => JSON.stringify(__pui_snapshotWorkspaces());
__pui_bootHooks.restoreWorkspacesJson = (rawJson: string): void => {
  const parsed = JSON.parse(rawJson);
  if (Array.isArray(parsed)) {
    __pui_restoreWorkspaces(parsed);
  }
};
__pui_bootHooks.encodePlain = encode;
__pui_bootHooks.decodePlain = decode;
