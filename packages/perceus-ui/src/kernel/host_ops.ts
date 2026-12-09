/**
 * Thin Direct Host Call operation layer with optional pluggable Command Buffer hooks
 * (`docs/perceus-ui/implementation.md` Section 7.3) and flat `Int32Array` frame cost telemetry.
 */

import type { PuiHostUi } from "../types";
import {
  CMD_DESTROY_NODE,
  CMD_INSERT_BEFORE,
  CMD_REMOVE_CHILD,
  CMD_SET_ACTIVE,
  CMD_SET_FOCUS,
  CMD_SET_IMAGE,
  CMD_SET_PROP,
  CMD_SET_STYLE,
  __pui_bootHooks,
} from "./constants";

export type HostOpEncoding = "direct" | "buffer";

export interface FrameCostMetrics {
  messages: number;
  bindingsEvaluated: number;
  hostOps: number;
  nodesCreated: number;
  nodesDestroyed: number;
  droppedRowMessages: number;
}

export interface HostCommandBufferHooks {
  push2: (op: number, a: number) => void;
  push3: (op: number, a: number, b: number) => void;
  push4: (op: number, a: number, b: number, c: number) => void;
  pushText: (id: number, text: string) => void;
  flush: () => void;
  reset: () => void;
}

let currentEncoding: HostOpEncoding = "direct";
let bufHooks: HostCommandBufferHooks | null = null;

export function __pui_registerCommandBufferHooks(hooks: HostCommandBufferHooks): void {
  bufHooks = hooks;
}

const fallbackStyleIds = new Map<string, number>();
let nextFallbackStyleId = 0;

/**
 * `0: messages, 1: bindingsEvaluated, 2: hostOps, 3: nodesCreated, 4: nodesDestroyed, 5: droppedRowMessages`
 */
export const __pui_COST = new Int32Array(6);

export function getHostUi(): PuiHostUi {
  const host = globalThis.ui;
  if (!host) {
    throw new Error("Perceus-UI: globalThis.ui host is not installed");
  }
  return host;
}

export function __pui_setOpEncoding(mode: HostOpEncoding): void {
  if (currentEncoding === "buffer" && mode === "direct" && bufHooks !== null) {
    bufHooks.flush();
  }
  currentEncoding = mode;
}

export function __pui_getOpEncoding(): HostOpEncoding {
  return currentEncoding;
}

export function __pui_resetFrameCost(): void {
  __pui_COST[0] = 0;
  __pui_COST[1] = 0;
  __pui_COST[2] = 0;
  __pui_COST[3] = 0;
  __pui_COST[4] = 0;
  __pui_COST[5] = 0;
}

export function __pui_commitFrameCost(): void {
  // `__pui_COST` retains the completed frame's counters until the next `pre()` resets it.
}

export function __pui_recordBindingEval(count = 1): void {
  __pui_COST[1] = (__pui_COST[1]! + count) | 0;
}

export function __pui_recordMessages(count: number): void {
  __pui_COST[0] = (__pui_COST[0]! + count) | 0;
}

export function __pui_recordDroppedRowMessage(): void {
  __pui_COST[5] = (__pui_COST[5]! + 1) | 0;
}

export function __pui_getFrameCost(): Readonly<FrameCostMetrics> {
  return {
    messages: __pui_COST[0]!,
    bindingsEvaluated: __pui_COST[1]!,
    hostOps: __pui_COST[2]!,
    nodesCreated: __pui_COST[3]!,
    nodesDestroyed: __pui_COST[4]!,
    droppedRowMessages: __pui_COST[5]!,
  };
}

export function canonicalizeClassNames(raw: string): string {
  const trimmed = raw.trim();
  if (trimmed.length === 0) return "";
  const parts = trimmed.split(/\s+/);
  if (parts.length <= 1) return parts[0]!;
  parts.sort();
  let out = parts[0]!;
  for (let i = 1; i < parts.length; i++) {
    if (parts[i] !== parts[i - 1]) {
      out += " " + parts[i]!;
    }
  }
  return out;
}

export function __pui_styleId(classString: string | undefined): number {
  if (!classString) return -1;
  const compiledMap = globalThis.__pui_style_map;
  if (compiledMap) {
    const direct = compiledMap[classString];
    if (direct !== undefined) return direct;
  }
  const canonical = canonicalizeClassNames(classString);
  if (canonical.length === 0) return -1;
  if (compiledMap) {
    const mapped = compiledMap[canonical];
    if (mapped !== undefined) return mapped;
  }
  const host = globalThis.ui;
  if (host && typeof host.__styleId === "function") {
    return host.__styleId(canonical);
  }
  let id = fallbackStyleIds.get(canonical);
  if (id === undefined) {
    id = nextFallbackStyleId++;
    fallbackStyleIds.set(canonical, id);
  }
  return id;
}

export function __pui_createNodeOnly(type: number): number {
  const host = globalThis.ui ?? getHostUi();
  __pui_COST[2] = (__pui_COST[2]! + 1) | 0;
  __pui_COST[3] = (__pui_COST[3]! + 1) | 0;
  return host.createNode(type);
}

export function __pui_create(
  type: number,
  parent: number,
  anchor: number,
  styleId: number,
): number {
  if (anchor < 0) {
    const res = __pui_bootHooks.resolveAnchor;
    anchor = res !== undefined ? res(anchor) : 0;
  }
  const host = globalThis.ui ?? getHostUi();
  const id = host.createNode(type);
  let ops = 1;
  const onIns = __pui_bootHooks.onNodeInsert;
  if (bufHooks !== null && currentEncoding === "buffer") {
    if (styleId >= 0) {
      bufHooks.push3(CMD_SET_STYLE, id, styleId);
      ops += 1;
    }
    if (parent > 0) {
      if (onIns !== undefined) onIns(parent, id, anchor);
      bufHooks.push4(CMD_INSERT_BEFORE, parent, id, anchor);
      ops += 1;
    }
  } else {
    if (styleId >= 0) {
      host.setStyle(id, styleId);
      ops += 1;
    }
    if (parent > 0) {
      if (onIns !== undefined) onIns(parent, id, anchor);
      host.insertBefore(parent, id, anchor);
      ops += 1;
    }
  }
  __pui_COST[2] = (__pui_COST[2]! + ops) | 0;
  __pui_COST[3] = (__pui_COST[3]! + 1) | 0;
  return id;
}

export function __pui_destroy(id: number): void {
  if (id <= 0) return;
  const onDest = __pui_bootHooks.onNodeDestroy;
  if (onDest !== undefined) onDest(id);
  __pui_COST[2] = (__pui_COST[2]! + 1) | 0;
  __pui_COST[4] = (__pui_COST[4]! + 1) | 0;
  if (bufHooks !== null && currentEncoding === "buffer") {
    bufHooks.push2(CMD_DESTROY_NODE, id);
    return;
  }
  (globalThis.ui ?? getHostUi()).destroyNode(id);
}

export function __pui_insert(parent: number, child: number, anchor: number): void {
  if (parent <= 0 || child <= 0) return;
  if (anchor < 0) {
    const res = __pui_bootHooks.resolveAnchor;
    anchor = res !== undefined ? res(anchor) : 0;
  }
  const onIns = __pui_bootHooks.onNodeInsert;
  if (onIns !== undefined) onIns(parent, child, anchor);
  __pui_COST[2] = (__pui_COST[2]! + 1) | 0;
  if (bufHooks !== null && currentEncoding === "buffer") {
    bufHooks.push4(CMD_INSERT_BEFORE, parent, child, anchor);
    return;
  }
  (globalThis.ui ?? getHostUi()).insertBefore(parent, child, anchor);
}

export function __pui_remove(parent: number, child: number): void {
  if (parent <= 0 || child <= 0) return;
  const onRem = __pui_bootHooks.onNodeRemove;
  if (onRem !== undefined) onRem(child);
  __pui_COST[2] = (__pui_COST[2]! + 1) | 0;
  if (bufHooks !== null && currentEncoding === "buffer") {
    bufHooks.push3(CMD_REMOVE_CHILD, parent, child);
    return;
  }
  (globalThis.ui ?? getHostUi()).removeChild(parent, child);
}

export function __pui_style(id: number, styleId: number): void {
  if (id <= 0) return;
  __pui_COST[2] = (__pui_COST[2]! + 1) | 0;
  if (bufHooks !== null && currentEncoding === "buffer") {
    bufHooks.push3(CMD_SET_STYLE, id, styleId);
    return;
  }
  (globalThis.ui ?? getHostUi()).setStyle(id, styleId);
}

export function __pui_prop(id: number, propId: number, value: number): void {
  if (id <= 0) return;
  __pui_COST[2] = (__pui_COST[2]! + 1) | 0;
  if (bufHooks !== null && currentEncoding === "buffer") {
    bufHooks.push4(CMD_SET_PROP, id, propId, value);
    return;
  }
  (globalThis.ui ?? getHostUi()).setProp(id, propId, value);
}

export function __pui_text(id: number, text: string): void {
  if (id <= 0) return;
  __pui_COST[2] = (__pui_COST[2]! + 1) | 0;
  if (bufHooks !== null && currentEncoding === "buffer") {
    bufHooks.pushText(id, text);
    return;
  }
  const host = globalThis.ui ?? getHostUi();
  if (host.replaceText) {
    host.replaceText(id, text);
  } else {
    host.setText(id, text);
  }
}

export function __pui_image(id: number, texture: number): void {
  if (id <= 0) return;
  __pui_COST[2] = (__pui_COST[2]! + 1) | 0;
  if (bufHooks !== null && currentEncoding === "buffer") {
    bufHooks.push3(CMD_SET_IMAGE, id, texture);
    return;
  }
  (globalThis.ui ?? getHostUi()).setImage(id, texture);
}

export function __pui_focus(id: number): void {
  __pui_COST[2] = (__pui_COST[2]! + 1) | 0;
  if (bufHooks !== null && currentEncoding === "buffer") {
    bufHooks.push2(CMD_SET_FOCUS, id);
    return;
  }
  (globalThis.ui ?? getHostUi()).setFocus(id);
}

export function __pui_active(id: number, on: number): void {
  if (id <= 0) return;
  __pui_COST[2] = (__pui_COST[2]! + 1) | 0;
  if (bufHooks !== null && currentEncoding === "buffer") {
    bufHooks.push3(CMD_SET_ACTIVE, id, on);
    return;
  }
  (globalThis.ui ?? getHostUi()).setActive(id, on);
}

export function __pui_resetHostOpState(): void {
  bufHooks?.reset();
  if (fallbackStyleIds.size > 0) fallbackStyleIds.clear();
  nextFallbackStyleId = 0;
  __pui_resetFrameCost();
}
