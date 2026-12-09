/**
 * Optional Typed-Array Command Buffer encoder & UTF-8 native batch flusher
 * (`docs/perceus-ui/implementation.md` Section 7.3).
 *
 * Linked into AOT images only when `--host-encoding=buffer` (or `perceus-ui/test`) is used,
 * so default Direct Host Call `.oxc` images pay zero bytecode or memory cost for it.
 */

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
  __pui_bootHooks,
} from "./constants";
import { __pui_registerCommandBufferHooks, getHostUi } from "./host_ops";

let cmdBuf = new Float64Array(256);
let cmdLen = 0;
const cmdStrings: string[] = [];

const NATIVE_CMD_DESTROY_NODE = 3;
const NATIVE_CMD_INSERT_BEFORE = 4;
const NATIVE_CMD_REMOVE_CHILD = 5;
const NATIVE_CMD_SET_STYLE = 6;
const NATIVE_CMD_SET_PROP_BITS = 7;
const NATIVE_CMD_SET_PROP_INT = 8;
const NATIVE_CMD_SET_IMAGE = 9;
const NATIVE_CMD_SET_FOCUS = 10;
const NATIVE_CMD_SET_ACTIVE = 11;
const NATIVE_CMD_SET_TEXT_UTF8 = 13;

let nativeInt32Buf = new Int32Array(256);
const f64ConvBuf = new ArrayBuffer(8);
const f64ConvView = new Float64Array(f64ConvBuf);
const u32ConvView = new Int32Array(f64ConvBuf);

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

function pushTextCmd(id: number, text: string): void {
  const strIdx = cmdStrings.length;
  cmdStrings.push(text);
  pushCmd3(CMD_SET_TEXT, id, strIdx);
}

function ensureNativeInt32Cap(needed: number): void {
  if (needed <= nativeInt32Buf.length) return;
  let cap = nativeInt32Buf.length;
  while (cap < needed) cap *= 2;
  const next = new Int32Array(cap);
  next.set(nativeInt32Buf);
  nativeInt32Buf = next;
}

function packUtf8WordsIntoNative(str: string, offset: number): number {
  const bytes: number[] = [];
  for (let i = 0; i < str.length; i++) {
    let cp = str.charCodeAt(i);
    if (cp >= 0xd800 && cp <= 0xdbff && i + 1 < str.length) {
      const lo = str.charCodeAt(i + 1);
      if (lo >= 0xdc00 && lo <= 0xdfff) {
        cp = ((cp - 0xd800) << 10) + (lo - 0xdc00) + 0x10000;
        i += 1;
      }
    }
    if (cp < 0x80) {
      bytes.push(cp);
    } else if (cp < 0x800) {
      bytes.push(0xc0 | (cp >> 6), 0x80 | (cp & 0x3f));
    } else if (cp < 0x10000) {
      bytes.push(0xe0 | (cp >> 12), 0x80 | ((cp >> 6) & 0x3f), 0x80 | (cp & 0x3f));
    } else {
      bytes.push(
        0xf0 | (cp >> 18),
        0x80 | ((cp >> 12) & 0x3f),
        0x80 | ((cp >> 6) & 0x3f),
        0x80 | (cp & 0x3f),
      );
    }
  }
  const byteLen = bytes.length;
  const wordCount = (byteLen + 3) >> 2;
  ensureNativeInt32Cap(offset + 1 + wordCount);
  nativeInt32Buf[offset] = byteLen;
  let bIdx = 0;
  for (let w = 0; w < wordCount; w++) {
    const b0 = bIdx < byteLen ? bytes[bIdx++]! : 0;
    const b1 = bIdx < byteLen ? bytes[bIdx++]! : 0;
    const b2 = bIdx < byteLen ? bytes[bIdx++]! : 0;
    const b3 = bIdx < byteLen ? bytes[bIdx++]! : 0;
    nativeInt32Buf[offset + 1 + w] = b0 | (b1 << 8) | (b2 << 16) | (b3 << 24);
  }
  return offset + 1 + wordCount;
}

export function __pui_flushOps(): void {
  if (cmdLen === 0) return;
  const host = getHostUi();
  if (typeof host.flushCommands === "function") {
    let i = 0;
    let out = 0;
    while (i < cmdLen) {
      const op = cmdBuf[i]!;
      switch (op) {
        case CMD_DESTROY_NODE:
          ensureNativeInt32Cap(out + 2);
          nativeInt32Buf[out++] = NATIVE_CMD_DESTROY_NODE;
          nativeInt32Buf[out++] = cmdBuf[i + 1]! | 0;
          i += 2;
          break;
        case CMD_INSERT_BEFORE:
          ensureNativeInt32Cap(out + 4);
          nativeInt32Buf[out++] = NATIVE_CMD_INSERT_BEFORE;
          nativeInt32Buf[out++] = cmdBuf[i + 1]! | 0;
          nativeInt32Buf[out++] = cmdBuf[i + 2]! | 0;
          nativeInt32Buf[out++] = cmdBuf[i + 3]! | 0;
          i += 4;
          break;
        case CMD_REMOVE_CHILD:
          ensureNativeInt32Cap(out + 3);
          nativeInt32Buf[out++] = NATIVE_CMD_REMOVE_CHILD;
          nativeInt32Buf[out++] = cmdBuf[i + 1]! | 0;
          nativeInt32Buf[out++] = cmdBuf[i + 2]! | 0;
          i += 3;
          break;
        case CMD_SET_STYLE:
          ensureNativeInt32Cap(out + 3);
          nativeInt32Buf[out++] = NATIVE_CMD_SET_STYLE;
          nativeInt32Buf[out++] = cmdBuf[i + 1]! | 0;
          nativeInt32Buf[out++] = cmdBuf[i + 2]! | 0;
          i += 3;
          break;
        case CMD_SET_PROP: {
          const id = cmdBuf[i + 1]! | 0;
          const propId = cmdBuf[i + 2]! | 0;
          const val = cmdBuf[i + 3]!;
          if ((val | 0) === val) {
            ensureNativeInt32Cap(out + 4);
            nativeInt32Buf[out++] = NATIVE_CMD_SET_PROP_INT;
            nativeInt32Buf[out++] = id;
            nativeInt32Buf[out++] = propId;
            nativeInt32Buf[out++] = val | 0;
          } else {
            ensureNativeInt32Cap(out + 5);
            f64ConvView[0] = val;
            nativeInt32Buf[out++] = NATIVE_CMD_SET_PROP_BITS;
            nativeInt32Buf[out++] = id;
            nativeInt32Buf[out++] = propId;
            nativeInt32Buf[out++] = u32ConvView[0]!;
            nativeInt32Buf[out++] = u32ConvView[1]!;
          }
          i += 4;
          break;
        }
        case CMD_SET_TEXT: {
          const str = cmdStrings[cmdBuf[i + 2]!] ?? "";
          ensureNativeInt32Cap(out + 3);
          nativeInt32Buf[out++] = NATIVE_CMD_SET_TEXT_UTF8;
          nativeInt32Buf[out++] = cmdBuf[i + 1]! | 0;
          out = packUtf8WordsIntoNative(str, out);
          i += 3;
          break;
        }
        case CMD_SET_IMAGE:
          ensureNativeInt32Cap(out + 3);
          nativeInt32Buf[out++] = NATIVE_CMD_SET_IMAGE;
          nativeInt32Buf[out++] = cmdBuf[i + 1]! | 0;
          nativeInt32Buf[out++] = cmdBuf[i + 2]! | 0;
          i += 3;
          break;
        case CMD_SET_FOCUS:
          ensureNativeInt32Cap(out + 2);
          nativeInt32Buf[out++] = NATIVE_CMD_SET_FOCUS;
          nativeInt32Buf[out++] = cmdBuf[i + 1]! | 0;
          i += 2;
          break;
        case CMD_SET_ACTIVE:
          ensureNativeInt32Cap(out + 3);
          nativeInt32Buf[out++] = NATIVE_CMD_SET_ACTIVE;
          nativeInt32Buf[out++] = cmdBuf[i + 1]! | 0;
          nativeInt32Buf[out++] = cmdBuf[i + 2]! | 0;
          i += 3;
          break;
        default:
          throw new Error(`Perceus-UI: unknown buffered command opcode ${op}`);
      }
    }
    host.flushCommands(nativeInt32Buf, out);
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

function resetCmdBuffer(): void {
  cmdLen = 0;
  cmdStrings.length = 0;
}

__pui_registerCommandBufferHooks({
  push2: pushCmd2,
  push3: pushCmd3,
  push4: pushCmd4,
  pushText: pushTextCmd,
  flush: __pui_flushOps,
  reset: resetCmdBuffer,
});
__pui_bootHooks.flushOps = __pui_flushOps;
