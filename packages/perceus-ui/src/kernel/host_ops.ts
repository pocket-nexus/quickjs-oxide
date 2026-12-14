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
let activeBuf: HostCommandBufferHooks | null = null;

export function __pui_registerCommandBufferHooks(hooks: HostCommandBufferHooks): void {
  bufHooks = hooks;
  activeBuf = currentEncoding === "buffer" ? hooks : null;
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
  activeBuf = mode === "buffer" ? bufHooks : null;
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
  if (activeBuf !== null) {
    if (styleId >= 0) {
      activeBuf.push3(CMD_SET_STYLE, id, styleId);
      ops += 1;
    }
    if (parent > 0) {
      if (onIns !== undefined) onIns(parent, id, anchor);
      activeBuf.push4(CMD_INSERT_BEFORE, parent, id, anchor);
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
  if (activeBuf !== null) {
    activeBuf.push2(CMD_DESTROY_NODE, id);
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
  if (activeBuf !== null) {
    activeBuf.push4(CMD_INSERT_BEFORE, parent, child, anchor);
    return;
  }
  (globalThis.ui ?? getHostUi()).insertBefore(parent, child, anchor);
}

export function __pui_remove(parent: number, child: number): void {
  if (parent <= 0 || child <= 0) return;
  const onRem = __pui_bootHooks.onNodeRemove;
  if (onRem !== undefined) onRem(child);
  __pui_COST[2] = (__pui_COST[2]! + 1) | 0;
  if (activeBuf !== null) {
    activeBuf.push3(CMD_REMOVE_CHILD, parent, child);
    return;
  }
  (globalThis.ui ?? getHostUi()).removeChild(parent, child);
}

export function __pui_style(id: number, styleId: number): void {
  if (id <= 0) return;
  __pui_COST[2] = (__pui_COST[2]! + 1) | 0;
  if (activeBuf !== null) {
    activeBuf.push3(CMD_SET_STYLE, id, styleId);
    return;
  }
  (globalThis.ui ?? getHostUi()).setStyle(id, styleId);
}

export function __pui_prop(id: number, propId: number, value: number): void {
  if (id <= 0) return;
  __pui_COST[2] = (__pui_COST[2]! + 1) | 0;
  if (activeBuf !== null) {
    activeBuf.push4(CMD_SET_PROP, id, propId, value);
    return;
  }
  (globalThis.ui ?? getHostUi()).setProp(id, propId, value);
}

/**
 * PocketJS `ANIMATABLE` bit index (`0..=38`) for `propId`, or `-1` if non-animatable.
 * Matches `contracts/spec/spec.ts::ANIMATABLE` 1:1.
 */
export function propAnimBit(propId: number): number {
  switch (propId) {
    case 1:
      return 0; // width
    case 2:
      return 1; // height
    case 8:
      return 2; // paddingT
    case 9:
      return 3; // paddingR
    case 10:
      return 4; // paddingB
    case 11:
      return 5; // paddingL
    case 12:
      return 6; // marginT
    case 13:
      return 7; // marginR
    case 14:
      return 8; // marginB
    case 15:
      return 9; // marginL
    case 16:
      return 10; // gap
    case 22:
      return 11; // basis
    case 25:
      return 12; // insetT
    case 26:
      return 13; // insetR
    case 27:
      return 14; // insetB
    case 28:
      return 15; // insetL
    case 64:
      return 16; // bgColor
    case 65:
      return 17; // gradFrom
    case 66:
      return 18; // gradTo
    case 68:
      return 19; // radius
    case 69:
      return 20; // opacity
    case 70:
      return 21; // borderColor
    case 71:
      return 22; // borderWidth
    case 96:
      return 23; // textColor
    case 99:
      return 24; // lineHeight
    case 100:
      return 25; // tracking
    case 128:
      return 26; // translateX
    case 129:
      return 27; // translateY
    case 130:
      return 28; // scale
    case 131:
      return 29; // rotate
    case 132:
      return 30; // scaleX
    case 133:
      return 31; // scaleY
    case 136:
      return 32; // rotateX
    case 137:
      return 33; // rotateY
    case 138:
      return 34; // translateZ
    case 140:
      return 35; // arcStart
    case 141:
      return 36; // arcSweep
    case 142:
      return 37; // arcWidth
    case 143:
      return 38; // skewX
    default:
      return -1;
  }
}

const COLOR_MASK_LO = ((1 << 16) | (1 << 17) | (1 << 18) | (1 << 21) | (1 << 23)) >>> 0;
const OPACITY_MASK_LO = (1 << 20) >>> 0;
const TRANSFORM_MASK_LO =
  ((1 << 26) | (1 << 27) | (1 << 28) | (1 << 29) | (1 << 30) | (1 << 31)) >>> 0;
const TRANSFORM_MASK_HI = ((1 << 0) | (1 << 1) | (1 << 2) | (1 << 6)) >>> 0;
const DEFAULT_MASK_LO = (COLOR_MASK_LO | OPACITY_MASK_LO | TRANSFORM_MASK_LO) >>> 0;
const DEFAULT_MASK_HI = TRANSFORM_MASK_HI;
const ALL_MASK_LO = 0xffffffff;
const ALL_MASK_HI = 0x7f;

export function parseClassTransitionForProp(
  classString: string | undefined,
  propId: number,
): { readonly durMs: number; readonly easing: number; readonly delayMs: number } | null {
  if (!classString) return null;
  const bit = propAnimBit(propId);
  if (bit < 0) return null;
  const canonical = canonicalizeClassNames(classString);
  if (canonical.length === 0) return null;
  const tokens = canonical.split(" ");
  let sawMotion = false;
  let hasMask = false;
  let maskLo = ALL_MASK_LO;
  let maskHi = ALL_MASK_HI;
  let durMs = 150;
  let delayMs = 0;
  let easing = 3; // EaseInOut

  for (let i = 0; i < tokens.length; i++) {
    const tok = tokens[i]!;
    const bracket = tok.indexOf("[");
    const colon = tok.indexOf(":");
    if (colon >= 0 && (bracket < 0 || colon < bracket)) {
      continue;
    }
    if (tok === "transition") {
      sawMotion = true;
      hasMask = true;
      maskLo = DEFAULT_MASK_LO;
      maskHi = DEFAULT_MASK_HI;
      continue;
    }
    if (tok === "transition-all") {
      sawMotion = true;
      hasMask = true;
      maskLo = ALL_MASK_LO;
      maskHi = ALL_MASK_HI;
      continue;
    }
    if (tok === "transition-colors") {
      sawMotion = true;
      hasMask = true;
      maskLo = COLOR_MASK_LO;
      maskHi = 0;
      continue;
    }
    if (tok === "transition-opacity") {
      sawMotion = true;
      hasMask = true;
      maskLo = OPACITY_MASK_LO;
      maskHi = 0;
      continue;
    }
    if (tok === "transition-transform") {
      sawMotion = true;
      hasMask = true;
      maskLo = TRANSFORM_MASK_LO;
      maskHi = TRANSFORM_MASK_HI;
      continue;
    }
    const dash = tok.indexOf("-");
    if (dash <= 0) continue;
    const head = tok.slice(0, dash);
    const rest = tok.slice(dash + 1);
    if (head === "duration" || head === "delay") {
      if (/^\d+$/.test(rest)) {
        const v = Number(rest);
        if (v <= 0xffff) {
          sawMotion = true;
          if (head === "duration") durMs = v;
          else delayMs = v;
        }
      }
    } else if (head === "ease") {
      let e = -1;
      if (rest === "linear") e = 0;
      else if (rest === "in") e = 1;
      else if (rest === "out") e = 2;
      else if (rest === "in-out") e = 3;
      else if (rest === "out-back") e = 4;
      else if (rest === "spring") e = 5;
      else if (rest === "spring-bouncy") e = 6;
      if (e >= 0) {
        sawMotion = true;
        easing = e;
      }
    }
  }

  if (!sawMotion || durMs <= 0) return null;
  if (!hasMask) {
    maskLo = ALL_MASK_LO;
    maskHi = ALL_MASK_HI;
  }
  const word = bit < 32 ? maskLo : maskHi;
  const shift = bit < 32 ? bit : bit - 32;
  if (((word >>> shift) & 1) === 0) return null;
  return { durMs, easing, delayMs };
}

export function __pui_animProp(
  id: number,
  propId: number,
  value: number,
  durMs: number,
  easing: number,
  delayMs: number,
): void {
  if (id <= 0) return;
  __pui_COST[2] = (__pui_COST[2]! + 1) | 0;
  if (activeBuf !== null) {
    activeBuf.push4(CMD_SET_PROP, id, propId, value);
    return;
  }
  const host = globalThis.ui ?? getHostUi();
  if (
    typeof host.animate === "function" &&
    durMs > 0 &&
    Number.isFinite(value) &&
    !((propId === 1 || propId === 2) && value < 0)
  ) {
    const animId = host.animate(id, propId, value, durMs, easing, delayMs);
    if (animId >= 0) return;
  }
  host.setProp(id, propId, value);
}

export function __pui_styleProp(
  id: number,
  propId: number,
  value: number,
  styleId: number,
): void {
  if (styleId >= 0) {
    const tbl = globalThis.__pui_style_transitions;
    if (tbl !== undefined) {
      const base = styleId << 2;
      const durAndEase = tbl[base + 2] ?? 0;
      const durMs = durAndEase & 0xffff;
      if (durMs > 0) {
        const bit = propAnimBit(propId);
        if (bit >= 0) {
          const word = bit < 32 ? (tbl[base] ?? 0) : (tbl[base + 1] ?? 0);
          const shift = bit < 32 ? bit : bit - 32;
          if (((word >>> shift) & 1) !== 0) {
            __pui_animProp(
              id,
              propId,
              value,
              durMs,
              (durAndEase >>> 16) & 0xff,
              tbl[base + 3] ?? 0,
            );
            return;
          }
        }
      }
    }
  }
  __pui_prop(id, propId, value);
}

export function __pui_text(id: number, text: string): void {
  if (id <= 0) return;
  __pui_COST[2] = (__pui_COST[2]! + 1) | 0;
  if (activeBuf !== null) {
    activeBuf.pushText(id, text);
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
  if (activeBuf !== null) {
    activeBuf.push3(CMD_SET_IMAGE, id, texture);
    return;
  }
  (globalThis.ui ?? getHostUi()).setImage(id, texture);
}

export function __pui_focus(id: number): void {
  __pui_COST[2] = (__pui_COST[2]! + 1) | 0;
  if (activeBuf !== null) {
    activeBuf.push2(CMD_SET_FOCUS, id);
    return;
  }
  (globalThis.ui ?? getHostUi()).setFocus(id);
}

export function __pui_active(id: number, on: number): void {
  if (id <= 0) return;
  __pui_COST[2] = (__pui_COST[2]! + 1) | 0;
  if (activeBuf !== null) {
    activeBuf.push3(CMD_SET_ACTIVE, id, on);
    return;
  }
  (globalThis.ui ?? getHostUi()).setActive(id, on);
}

export function __pui_resetHostOpState(): void {
  bufHooks?.reset();
  activeBuf = currentEncoding === "buffer" ? bufHooks : null;
  if (fallbackStyleIds.size > 0) fallbackStyleIds.clear();
  nextFallbackStyleId = 0;
  __pui_resetFrameCost();
}
