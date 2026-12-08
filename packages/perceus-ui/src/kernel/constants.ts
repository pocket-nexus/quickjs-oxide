/**
 * Protocol, PocketJS property/button tables, touch packing, and kernel constants.
 */

import type { StyleProps } from "../types";

// Linear Application Protocol v1 `pre` return flags (docs/perceus-ui/protocol.md Section 2)
export const PRE_FLAG_STEP = 1; // bit 0: step(model) is needed
export const PRE_FLAG_VIEW = 2; // bit 1: view(model) is needed
export const PRE_FLAG_CHECKPOINT = 4; // bit 2: checkpoint(model) is wanted after view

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

// Exact PocketJS `PROP` IDs (matches contracts/spec/spec.ts 1:1)
export const PROP_ID: Readonly<Record<keyof StyleProps, number>> = {
  width: 1,
  height: 2,
  minW: 3,
  minH: 4,
  maxW: 5,
  maxH: 6,
  paddingT: 8,
  paddingR: 9,
  paddingB: 10,
  paddingL: 11,
  marginT: 12,
  marginR: 13,
  marginB: 14,
  marginL: 15,
  gap: 16,
  flexDir: 17,
  justify: 18,
  align: 19,
  grow: 20,
  shrink: 21,
  basis: 22,
  flexWrap: 23,
  posType: 24,
  insetT: 25,
  insetR: 26,
  insetB: 27,
  insetL: 28,
  display: 29,
  overflow: 30,
  zIndex: 31,
  hitPass: 32,
  contain: 33,
  bgColor: 64,
  gradFrom: 65,
  gradTo: 66,
  gradDir: 67,
  radius: 68,
  opacity: 69,
  borderColor: 70,
  borderWidth: 71,
  shadow: 72,
  textColor: 96,
  fontSlot: 97,
  textAlign: 98,
  lineHeight: 99,
  tracking: 100,
  textWrap: 101,
  translateX: 128,
  translateY: 129,
  scale: 130,
  rotate: 131,
  scaleX: 132,
  scaleY: 133,
  originX: 134,
  originY: 135,
  rotateX: 136,
  rotateY: 137,
  translateZ: 138,
  perspective: 139,
  arcStart: 140,
  arcSweep: 141,
  arcWidth: 142,
  skewX: 143,
};

// Exact PocketJS `BTN` bitmasks (matches contracts/spec/spec.ts)
export const BTN = {
  SELECT: 0x0001,
  START: 0x0008,
  UP: 0x0010,
  RIGHT: 0x0020,
  DOWN: 0x0040,
  LEFT: 0x0080,
  LTRIGGER: 0x0100, // M5Stack StopWatch KEYA
  RTRIGGER: 0x0200, // M5Stack StopWatch KEYB
  ZL: 0x0400,
  ZR: 0x0800,
  TRIANGLE: 0x1000,
  CIRCLE: 0x2000, // Confirm
  CROSS: 0x4000, // Back
  SQUARE: 0x8000,
} as const;

export const DEFAULT_BUTTON_MASKS: Readonly<Record<string, number>> = {
  SELECT: BTN.SELECT,
  Select: BTN.SELECT,
  select: BTN.SELECT,
  START: BTN.START,
  Start: BTN.START,
  start: BTN.START,
  UP: BTN.UP,
  Up: BTN.UP,
  up: BTN.UP,
  ArrowUp: BTN.UP,
  RIGHT: BTN.RIGHT,
  Right: BTN.RIGHT,
  right: BTN.RIGHT,
  ArrowRight: BTN.RIGHT,
  DOWN: BTN.DOWN,
  Down: BTN.DOWN,
  down: BTN.DOWN,
  ArrowDown: BTN.DOWN,
  LEFT: BTN.LEFT,
  Left: BTN.LEFT,
  left: BTN.LEFT,
  ArrowLeft: BTN.LEFT,
  A: BTN.LTRIGGER,
  a: BTN.LTRIGGER,
  KEYA: BTN.LTRIGGER,
  L: BTN.LTRIGGER,
  LTRIGGER: BTN.LTRIGGER,
  LTrigger: BTN.LTRIGGER,
  B: BTN.RTRIGGER,
  b: BTN.RTRIGGER,
  KEYB: BTN.RTRIGGER,
  R: BTN.RTRIGGER,
  RTRIGGER: BTN.RTRIGGER,
  RTrigger: BTN.RTRIGGER,
  "A+B": BTN.LTRIGGER | BTN.RTRIGGER,
  AB: BTN.LTRIGGER | BTN.RTRIGGER,
  Home: BTN.LTRIGGER | BTN.RTRIGGER,
  HOME: BTN.LTRIGGER | BTN.RTRIGGER,
  ZL: BTN.ZL,
  ZR: BTN.ZR,
  TRIANGLE: BTN.TRIANGLE,
  Triangle: BTN.TRIANGLE,
  Action: BTN.TRIANGLE,
  CIRCLE: BTN.CIRCLE,
  Circle: BTN.CIRCLE,
  Confirm: BTN.CIRCLE,
  Enter: BTN.CIRCLE,
  OK: BTN.CIRCLE,
  CROSS: BTN.CROSS,
  Cross: BTN.CROSS,
  Back: BTN.CROSS,
  BACK: BTN.CROSS,
  Escape: BTN.CROSS,
  Cancel: BTN.CROSS,
  SQUARE: BTN.SQUARE,
  Square: BTN.SQUARE,
  Option: BTN.SQUARE,
};

export function resolveButtonMask(name: string, custom?: Readonly<Record<string, number>>): number {
  if (custom && custom[name] !== undefined) {
    return custom[name]!;
  }
  const mask = DEFAULT_BUTTON_MASKS[name];
  if (mask !== undefined) {
    return mask;
  }
  // Support deterministic custom named keys by hashing to an extended high bit (bits 16..29)
  let h = 2166136261 >>> 0;
  for (let i = 0; i < name.length; i++) {
    h ^= name.charCodeAt(i);
    h = Math.imul(h, 16777619) >>> 0;
  }
  return 1 << (16 + (h % 14));
}

// PocketJS packed touch format (`framework/src/touch.ts`)
export const TOUCH_WIDE_MARKER = 0x80000000;
export const TOUCH_CANCEL_MARKER = 0x40000000;

export function packTouchWord(id: number, x: number, y: number, cancel = false): number {
  const xi = Math.max(0, Math.round(x));
  const yi = Math.max(0, Math.round(y));
  const cBit = cancel ? TOUCH_CANCEL_MARKER : 0;
  if (xi > 511 || yi > 511) {
    return (
      (TOUCH_WIDE_MARKER |
        cBit |
        ((id & 0xff) << 20) |
        ((yi & 0x3ff) << 10) |
        (xi & 0x3ff)) >>>
      0
    );
  }
  return (cBit | ((id & 0xff) << 18) | ((yi & 0x1ff) << 9) | (xi & 0x1ff)) >>> 0;
}

export function isTouchCancelled(word: number): boolean {
  return (word & TOUCH_CANCEL_MARKER) !== 0;
}

export function unpackTouchId(word: number): number {
  const wide = (word & TOUCH_WIDE_MARKER) !== 0;
  return (word >>> (wide ? 20 : 18)) & 0xff;
}

export function unpackTouchX(word: number): number {
  const wide = (word & TOUCH_WIDE_MARKER) !== 0;
  return word & (wide ? 0x3ff : 0x1ff);
}

export function unpackTouchY(word: number): number {
  const wide = (word & TOUCH_WIDE_MARKER) !== 0;
  return (word >>> (wide ? 10 : 9)) & (wide ? 0x3ff : 0x1ff);
}
