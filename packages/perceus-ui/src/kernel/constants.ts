/**
 * Core protocol flags, node/event/command integer constants, well-known symbols,
 * FNV-1a 32-bit hash, and zero-dependency subsystem hook registries.
 */

// Linear Application Protocol v1 `pre` return flags (docs/perceus-ui/protocol.md Section 2)
export const PRE_FLAG_STEP = 1;
export const PRE_FLAG_VIEW = 2;
export const PRE_FLAG_CHECKPOINT = 4;

// PocketJS node types (`ui.createNode(type)`)
export const NODE_VIEW = 0;
export const NODE_TEXT = 1;
export const NODE_IMAGE = 2;
export const NODE_SURFACE = 3;

export const ROOT_NODE_ID = 1;
export const STYLE_NONE = -1;

// Event handler mask bits in the kernel hit table
export const EVT_PRESS = 1 << 0;
export const EVT_LONG_PRESS = 1 << 1;
export const EVT_PAN_START = 1 << 2;
export const EVT_PAN_MOVE = 1 << 3;
export const EVT_PAN_END = 1 << 4;
export const EVT_SWIPE = 1 << 5;
export const EVT_FOCUS = 1 << 6;
export const EVT_BLUR = 1 << 7;
export const EVT_INPUT = 1 << 8;
export const EVT_SUBMIT = 1 << 9;
export const EVT_SCROLL = 1 << 10;
export const EVT_END_REACHED = 1 << 11;

// Command buffer opcodes (`implementation.md` Section 7.3)
export const CMD_DESTROY_NODE = 1;
export const CMD_INSERT_BEFORE = 2;
export const CMD_REMOVE_CHILD = 3;
export const CMD_SET_STYLE = 4;
export const CMD_SET_PROP = 5;
export const CMD_SET_TEXT = 6;
export const CMD_SET_IMAGE = 7;
export const CMD_SET_FOCUS = 8;
export const CMD_SET_ACTIVE = 9;

// Shared well-known symbols & deterministic FNV-1a 32-bit hash
export const RAW_TARGET_SYMBOL = Symbol.for("perceus-ui.rawTarget");
export const LENS_PATH_SYMBOL = Symbol.for("perceus-ui.lensPath");
export const INDEX_VIEW_SYMBOL = Symbol.for("perceus-ui.indexView");

export function fnv1a32(text: string, seed = 0x811c9dc5): number {
  let h = seed >>> 0;
  for (let i = 0; i < text.length; i++) {
    h ^= text.charCodeAt(i);
    h = Math.imul(h, 0x01000193) >>> 0;
  }
  return h >>> 0;
}

// Decoupled hooks so core AOT images do not statically pull in `codecs.ts` / `input.ts` / `node_tree.ts`
let gestureConfigHook: ((gestures: any) => void) | null = null;
let assertPlainHook: ((val: unknown, ctx: string, seen?: Set<object>) => void) | null = null;
let clonePlainHook: (<T>(val: T) => T) | null = null;
let freezePlainHook: (<T>(val: T) => T) | null = null;

export function __pui_registerGestureConfigHook(fn: (gestures: any) => void): void {
  gestureConfigHook = fn;
}

export function __pui_invokeConfigureGestures(gestures: any): void {
  gestureConfigHook?.(gestures);
}

export function __pui_registerPlainDataHooks(
  assertFn: (val: unknown, ctx: string, seen?: Set<object>) => void,
  cloneFn: <T>(val: T) => T,
  freezeFn: <T>(val: T) => T,
): void {
  assertPlainHook = assertFn;
  clonePlainHook = cloneFn;
  freezePlainHook = freezeFn;
}

export function __pui_assertPlainDataOrBasic(
  value: unknown,
  context: string,
  seen?: Set<object>,
): void {
  if (assertPlainHook) {
    assertPlainHook(value, context, seen);
    return;
  }
  if (value === null || typeof value !== "object") return;
  const proto = Object.getPrototypeOf(value);
  if (proto !== null && proto !== Object.prototype && !Array.isArray(value)) {
    throw new TypeError(`PUI103: ${context} must be a plain object or array`);
  }
}

export function __pui_clonePlainOrBasic<T>(value: T): T {
  if (clonePlainHook) {
    return clonePlainHook(value);
  }
  if (value === null || typeof value !== "object") return value;
  if (Array.isArray(value)) {
    const out = new Array(value.length);
    for (let i = 0; i < value.length; i++) out[i] = __pui_clonePlainOrBasic(value[i]);
    return out as unknown as T;
  }
  const src = value as Record<string, unknown>;
  const keys = Object.keys(src);
  const dst: Record<string, unknown> = {};
  for (let i = 0; i < keys.length; i++) {
    const k = keys[i]!;
    dst[k] = __pui_clonePlainOrBasic(src[k]);
  }
  return dst as T;
}

export function __pui_freezePlainOrBasic<T>(value: T): T {
  if (freezePlainHook) {
    return freezePlainHook(value);
  }
  return value !== null && typeof value === "object" ? Object.freeze(value) : value;
}

const kernelResetHooks: Array<() => void> = [];

export function __pui_registerKernelResetHook(fn: () => void): void {
  kernelResetHooks.push(fn);
}

export function __pui_runKernelResetHooks(): void {
  for (let i = 0; i < kernelResetHooks.length; i++) {
    kernelResetHooks[i]!();
  }
}

export interface PuiOptionalBootHooks {
  flushOps?: () => void;
  processInput?: (
    nowMs: number,
    buttons: number,
    touches: Uint32Array | null,
    hits: Int32Array | null,
  ) => boolean;
  nextInputWakeMs?: (nowMs: number, nextFrameMs: number) => number | null;
  hasPendingDeliveries?: () => boolean;
  drainDeliveriesInPre?: () => void;
  flushPortsInPost?: () => void;
  fxBeginTx?: () => void;
  fxCommitTx?: () => void;
  fxRollbackTx?: () => void;
  deliverRequest?: (reqId: number, ok: boolean, val: unknown) => void;
  setPortHooks?: (onErr: (err: Error) => void) => void;
  snapshotWorkspaces?: () => number[][];
  restoreWorkspaces?: (snap: number[][]) => void;
  snapshotWorkspacesJson?: () => string;
  restoreWorkspacesJson?: (rawJson: string) => void;
  encodePlain?: (val: unknown) => string;
  decodePlain?: (text: string) => any;
  onNodeInsert?: (parent: number, child: number, anchor: number) => void;
  onNodeRemove?: (child: number) => void;
  onNodeDestroy?: (id: number) => void;
  resolveAnchor?: (anchor: number) => number;
  setNodeParent?: (child: number, parent: number) => void;
  installHostDriver?: (withDispatch?: <R>(fn: () => R) => R) => void;
  setAotEventDispatcher?: (
    fn:
      | ((
          handlerId: number,
          instId: number,
          eventMask: number,
          arg0?: unknown,
          arg1?: unknown,
        ) => void)
      | null,
  ) => void;
  resolveButtonMask?: (name: string, custom?: Readonly<Record<string, number>>) => number;
}

export const __pui_bootHooks: PuiOptionalBootHooks = {};
