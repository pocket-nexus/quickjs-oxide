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
  ThemeConfig,
  TypedArrayInstance,
} from "../types";
import { __pui_configureGestures } from "./input";

export const RAW_TARGET_SYMBOL = Symbol.for("perceus-ui.rawTarget");
export const LENS_PATH_SYMBOL = Symbol.for("perceus-ui.lensPath");
export const INDEX_VIEW_SYMBOL = Symbol.for("perceus-ui.indexView");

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
// FNV-1a 32-bit Deterministic Hash
// ---------------------------------------------------------------------------

export function fnv1a32(text: string, seed = 0x811c9dc5): number {
  let h = seed >>> 0;
  for (let i = 0; i < text.length; i++) {
    h ^= text.charCodeAt(i);
    h = Math.imul(h, 0x01000193) >>> 0;
  }
  return h >>> 0;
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

/**
 * Explicitly clone a model value into an independent uniquely owned tree (`Section 3.3`).
 */
export function clone<T>(value: T | Focus<T> | Draft<T>): Owned<T> {
  const raw = unwrapModelValue(value);
  if (raw === null || typeof raw !== "object") {
    return raw as Owned<T>;
  }
  if (Array.isArray(raw)) {
    const copy = new Array(raw.length);
    for (let i = 0; i < raw.length; i++) {
      copy[i] = clone(raw[i]);
    }
    return copy as unknown as Owned<T>;
  }
  const src = raw as Record<string, unknown>;
  const keys = Object.keys(src);
  const dst: Record<string, unknown> = {};
  for (let i = 0; i < keys.length; i++) {
    const k = keys[i]!;
    dst[k] = clone(src[k]);
  }
  return dst as Owned<T>;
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
  __pui_configureGestures(theme.gestures);
  return Object.freeze({ ...theme });
}

export function __pui_getActiveTheme(): ThemeConfig | null {
  return activeTheme;
}
