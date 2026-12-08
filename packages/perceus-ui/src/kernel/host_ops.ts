/**
 * Thin host operation layer supporting both Direct Host Calls and Typed-Array Command Buffer
 * encoding (docs/perceus-ui/implementation.md Section 7.3) plus per-frame cost telemetry.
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
  CMD_SET_TEXT,
} from "./constants";
import { __pui_setNodeParent } from "./slots";

export type HostOpEncoding = "direct" | "buffer";

export interface FrameCostMetrics {
  messages: number;
  bindingsEvaluated: number;
  hostOps: number;
  nodesCreated: number;
  nodesDestroyed: number;
  droppedRowMessages: number;
}

let currentEncoding: HostOpEncoding = "direct";

// Command buffer typed-array backing store (grows by doubling, zero steady-state allocations)
let cmdBuf = new Float64Array(256);
let cmdLen = 0;
const cmdStrings: string[] = [];

// Canonical class string -> styleId fallback cache when `ui.__styleId` is omitted
const fallbackStyleIds = new Map<string, number>();
let nextFallbackStyleId = 1;

// Frame cost metrics (Developer Tools Channel 3: Frame cost)
const frameCost: FrameCostMetrics = {
  messages: 0,
  bindingsEvaluated: 0,
  hostOps: 0,
  nodesCreated: 0,
  nodesDestroyed: 0,
  droppedRowMessages: 0,
};

let lastCompletedFrameCost: FrameCostMetrics = { ...frameCost };

export function getHostUi(): PuiHostUi {
  const host = globalThis.ui;
  if (!host) {
    throw new Error("Perceus-UI: globalThis.ui host is not installed");
  }
  return host;
}

export function __pui_setOpEncoding(mode: HostOpEncoding): void {
  if (currentEncoding === "buffer" && mode === "direct" && cmdLen > 0) {
    __pui_flushOps();
  }
  currentEncoding = mode;
}

export function __pui_getOpEncoding(): HostOpEncoding {
  return currentEncoding;
}

export function __pui_resetFrameCost(): void {
  frameCost.messages = 0;
  frameCost.bindingsEvaluated = 0;
  frameCost.hostOps = 0;
  frameCost.nodesCreated = 0;
  frameCost.nodesDestroyed = 0;
  frameCost.droppedRowMessages = 0;
}

export function __pui_commitFrameCost(): void {
  lastCompletedFrameCost = {
    messages: frameCost.messages,
    bindingsEvaluated: frameCost.bindingsEvaluated,
    hostOps: frameCost.hostOps,
    nodesCreated: frameCost.nodesCreated,
    nodesDestroyed: frameCost.nodesDestroyed,
    droppedRowMessages: frameCost.droppedRowMessages,
  };
}

export function __pui_recordBindingEval(count = 1): void {
  frameCost.bindingsEvaluated += count;
}

export function __pui_recordMessages(count: number): void {
  frameCost.messages += count;
}

export function __pui_recordDroppedRowMessage(): void {
  frameCost.droppedRowMessages += 1;
}

export function __pui_getFrameCost(): Readonly<FrameCostMetrics> {
  return lastCompletedFrameCost;
}

function ensureCmdCapacity(extraWords: number): void {
  const needed = cmdLen + extraWords;
  if (needed <= cmdBuf.length) return;
  let cap = cmdBuf.length;
  while (cap < needed) cap *= 2;
  const next = new Float64Array(cap);
  next.set(cmdBuf);
  cmdBuf = next;
}

function pushCmd2(op: number, a: number): void {
  ensureCmdCapacity(2);
  cmdBuf[cmdLen] = op;
  cmdBuf[cmdLen + 1] = a;
  cmdLen += 2;
}

function pushCmd3(op: number, a: number, b: number): void {
  ensureCmdCapacity(3);
  cmdBuf[cmdLen] = op;
  cmdBuf[cmdLen + 1] = a;
  cmdBuf[cmdLen + 2] = b;
  cmdLen += 3;
}

function pushCmd4(op: number, a: number, b: number, c: number): void {
  ensureCmdCapacity(4);
  cmdBuf[cmdLen] = op;
  cmdBuf[cmdLen + 1] = a;
  cmdBuf[cmdLen + 2] = b;
  cmdBuf[cmdLen + 3] = c;
  cmdLen += 4;
}

/**
 * Normalize whitespace and sort class tokens into canonical order (`implementation.md` 2.9:
 * `"a b"` and `"b a"` produce the exact same style record and id).
 */
export function canonicalizeClassNames(raw: string): string {
  const trimmed = raw.trim();
  if (trimmed.length === 0) return "";
  const parts = trimmed.split(/\s+/);
  if (parts.length <= 1) return parts[0]!;
  parts.sort();
  // Deduplicate identical tokens after sorting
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
  const canonical = canonicalizeClassNames(classString);
  if (canonical.length === 0) return -1;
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
  const host = getHostUi();
  frameCost.hostOps += 1;
  frameCost.nodesCreated += 1;
  return host.createNode(type);
}

export function __pui_create(
  type: number,
  parent: number,
  anchor: number,
  styleId: number,
): number {
  const id = __pui_createNodeOnly(type);
  if (styleId >= 0) {
    __pui_style(id, styleId);
  }
  if (parent > 0) {
    __pui_insert(parent, id, anchor);
  }
  return id;
}

export function __pui_destroy(id: number): void {
  if (id <= 0) return;
  frameCost.hostOps += 1;
  frameCost.nodesDestroyed += 1;
  if (currentEncoding === "buffer") {
    pushCmd2(CMD_DESTROY_NODE, id);
    return;
  }
  getHostUi().destroyNode(id);
}

export function __pui_insert(parent: number, child: number, anchor: number): void {
  if (parent <= 0 || child <= 0) return;
  __pui_setNodeParent(child, parent);
  frameCost.hostOps += 1;
  if (currentEncoding === "buffer") {
    pushCmd4(CMD_INSERT_BEFORE, parent, child, anchor);
    return;
  }
  getHostUi().insertBefore(parent, child, anchor);
}

export function __pui_remove(parent: number, child: number): void {
  if (parent <= 0 || child <= 0) return;
  __pui_setNodeParent(child, 0);
  frameCost.hostOps += 1;
  if (currentEncoding === "buffer") {
    pushCmd3(CMD_REMOVE_CHILD, parent, child);
    return;
  }
  getHostUi().removeChild(parent, child);
}

export function __pui_style(id: number, styleId: number): void {
  if (id <= 0) return;
  frameCost.hostOps += 1;
  if (currentEncoding === "buffer") {
    pushCmd3(CMD_SET_STYLE, id, styleId);
    return;
  }
  getHostUi().setStyle(id, styleId);
}

export function __pui_prop(id: number, propId: number, value: number): void {
  if (id <= 0) return;
  frameCost.hostOps += 1;
  if (currentEncoding === "buffer") {
    pushCmd4(CMD_SET_PROP, id, propId, value);
    return;
  }
  getHostUi().setProp(id, propId, value);
}

export function __pui_text(id: number, text: string): void {
  if (id <= 0) return;
  frameCost.hostOps += 1;
  if (currentEncoding === "buffer") {
    const strIdx = cmdStrings.length;
    cmdStrings.push(text);
    pushCmd3(CMD_SET_TEXT, id, strIdx);
    return;
  }
  const host = getHostUi();
  if (host.replaceText) {
    host.replaceText(id, text);
  } else {
    host.setText(id, text);
  }
}

export function __pui_image(id: number, texture: number): void {
  if (id <= 0) return;
  frameCost.hostOps += 1;
  if (currentEncoding === "buffer") {
    pushCmd3(CMD_SET_IMAGE, id, texture);
    return;
  }
  getHostUi().setImage(id, texture);
}

export function __pui_focus(id: number): void {
  frameCost.hostOps += 1;
  if (currentEncoding === "buffer") {
    pushCmd2(CMD_SET_FOCUS, id);
    return;
  }
  getHostUi().setFocus(id);
}

export function __pui_active(id: number, on: number): void {
  if (id <= 0) return;
  frameCost.hostOps += 1;
  if (currentEncoding === "buffer") {
    pushCmd3(CMD_SET_ACTIVE, id, on);
    return;
  }
  getHostUi().setActive(id, on);
}

export function __pui_flushOps(): void {
  if (cmdLen === 0) return;
  const host = getHostUi();
  if (host.flushCommandBuffer) {
    host.flushCommandBuffer(cmdBuf, cmdLen, cmdStrings);
  } else {
    let i = 0;
    while (i < cmdLen) {
      const op = cmdBuf[i]!;
      switch (op) {
        case CMD_DESTROY_NODE:
          host.destroyNode(cmdBuf[i + 1]!);
          i += 2;
          break;
        case CMD_INSERT_BEFORE:
          host.insertBefore(cmdBuf[i + 1]!, cmdBuf[i + 2]!, cmdBuf[i + 3]!);
          i += 4;
          break;
        case CMD_REMOVE_CHILD:
          host.removeChild(cmdBuf[i + 1]!, cmdBuf[i + 2]!);
          i += 3;
          break;
        case CMD_SET_STYLE:
          host.setStyle(cmdBuf[i + 1]!, cmdBuf[i + 2]!);
          i += 3;
          break;
        case CMD_SET_PROP:
          host.setProp(cmdBuf[i + 1]!, cmdBuf[i + 2]!, cmdBuf[i + 3]!);
          i += 4;
          break;
        case CMD_SET_TEXT: {
          const str = cmdStrings[cmdBuf[i + 2]!] ?? "";
          if (host.replaceText) {
            host.replaceText(cmdBuf[i + 1]!, str);
          } else {
            host.setText(cmdBuf[i + 1]!, str);
          }
          i += 3;
          break;
        }
        case CMD_SET_IMAGE:
          host.setImage(cmdBuf[i + 1]!, cmdBuf[i + 2]!);
          i += 3;
          break;
        case CMD_SET_FOCUS:
          host.setFocus(cmdBuf[i + 1]!);
          i += 2;
          break;
        case CMD_SET_ACTIVE:
          host.setActive(cmdBuf[i + 1]!, cmdBuf[i + 2]!);
          i += 3;
          break;
        default:
          throw new Error(`Perceus-UI: unknown buffered command opcode ${op}`);
      }
    }
  }
  cmdLen = 0;
  cmdStrings.length = 0;
}

export function __pui_resetHostOpState(): void {
  cmdLen = 0;
  cmdStrings.length = 0;
  fallbackStyleIds.clear();
  nextFallbackStyleId = 1;
  __pui_resetFrameCost();
  __pui_commitFrameCost();
}
