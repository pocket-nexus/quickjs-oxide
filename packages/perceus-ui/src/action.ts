// Zero-closure typed Action descriptors & preallocated multi-channel ActionQueue (TEA + EffectUI).
//
// Two-tier representation unified under `ActionToken` (`number`) so JSX `onPress={...}`
// allocates ZERO closures or wrapper objects at mount or runtime:
// 1. Compact scalar token (single 32-bit signed int arg):
//    - Low 16 bits (`token mod 65536` in `1..65535`): `actionId`
//    - High 32 bits: signed `arg` (`(arg | 0) * 65536 + actionId`)
// 2. Rich staged token (multi-scalar, float, string, or structured payload):
//    - Disjoint encoding `slot * 65536` (`slot` in `1..255`, low 16 bits === `0`)
//    - Payload stored in lazily-allocated flat typed arrays (`Float64Array` x3 + `string[]` + `unknown[]`)
//    - Copied into the node press table on `bindNodeAction(...)` or into `ActionQueue` on `dispatchToken(...)`.

export type ActionToken = number;

const ACTION_SCALE: number = 65536;
const RICH_CAP: number = 256;

let RICH_ID = new Int32Array(0);
let RICH_A = new Float64Array(0);
let RICH_B = new Float64Array(0);
let RICH_C = new Float64Array(0);
let RICH_TEXT: string[] = [];
let RICH_DATA: unknown[] = [];
let richCursor: number = 0;

function ensureRichPool(): void {
  if (RICH_ID.length > 0) {
    return;
  }
  RICH_ID = new Int32Array(RICH_CAP);
  RICH_A = new Float64Array(RICH_CAP);
  RICH_B = new Float64Array(RICH_CAP);
  RICH_C = new Float64Array(RICH_CAP);
  RICH_TEXT = new Array(RICH_CAP);
  RICH_DATA = new Array(RICH_CAP);
  for (let i = 0; i < RICH_CAP; i = i + 1) {
    RICH_TEXT[i] = "";
    RICH_DATA[i] = undefined;
  }
}

function isRichToken(token: ActionToken): boolean {
  return token > 0 && token % ACTION_SCALE === 0;
}

function richSlotOf(token: ActionToken): number {
  const slot = (token / ACTION_SCALE) | 0;
  return slot > 0 && slot < RICH_ID.length ? slot : 0;
}

function stageRichAction(
  actionId: number,
  a: number,
  b: number,
  c: number,
  text: string,
  data: unknown
): ActionToken {
  const id = actionId & 0xffff;
  if (id === 0) {
    return 0;
  }
  ensureRichPool();
  richCursor = richCursor + 1;
  if (richCursor >= RICH_CAP) {
    richCursor = 1;
  }
  const slot = richCursor;
  RICH_ID[slot] = id;
  RICH_A[slot] = a;
  RICH_B[slot] = b;
  RICH_C[slot] = c;
  RICH_TEXT[slot] = text;
  RICH_DATA[slot] = data;
  return slot * ACTION_SCALE;
}

export function action(
  actionId: number,
  a: number = 0,
  b: number = 0,
  c: number = 0,
  text: string = "",
  data: unknown = undefined
): ActionToken {
  const id = actionId & 0xffff;
  if (id === 0) {
    return 0;
  }
  if (b === 0 && c === 0 && text === "" && data === undefined && (a | 0) === a) {
    return (a | 0) * ACTION_SCALE + id;
  }
  return stageRichAction(id, a, b, c, text, data);
}

export function textAction(
  actionId: number,
  text: string,
  a: number = 0,
  b: number = 0
): ActionToken {
  return stageRichAction(actionId, a, b, 0, text, undefined);
}

export function payloadAction<P>(
  actionId: number,
  payload: P,
  a: number = 0,
  text: string = ""
): ActionToken {
  return stageRichAction(actionId, a, 0, 0, text, payload);
}

export function decodeActionId(token: ActionToken): number {
  if (token === 0) {
    return 0;
  }
  if (isRichToken(token)) {
    const slot = richSlotOf(token);
    return slot > 0 ? RICH_ID[slot] : 0;
  }
  const rem = token % ACTION_SCALE;
  return rem < 0 ? rem + ACTION_SCALE : rem;
}

export function decodeActionA(token: ActionToken): number {
  if (token === 0) {
    return 0;
  }
  if (isRichToken(token)) {
    const slot = richSlotOf(token);
    return slot > 0 ? RICH_A[slot] : 0;
  }
  const id = decodeActionId(token);
  return ((token - id) / ACTION_SCALE) | 0;
}

export function decodeActionArg(token: ActionToken): number {
  return decodeActionA(token);
}

export function decodeActionB(token: ActionToken): number {
  if (isRichToken(token)) {
    const slot = richSlotOf(token);
    return slot > 0 ? RICH_B[slot] : 0;
  }
  return 0;
}

export function decodeActionC(token: ActionToken): number {
  if (isRichToken(token)) {
    const slot = richSlotOf(token);
    return slot > 0 ? RICH_C[slot] : 0;
  }
  return 0;
}

export function decodeActionText(token: ActionToken): string {
  if (isRichToken(token)) {
    const slot = richSlotOf(token);
    return slot > 0 ? RICH_TEXT[slot] : "";
  }
  return "";
}

export function decodeActionData<P = unknown>(token: ActionToken): P {
  if (isRichToken(token)) {
    const slot = richSlotOf(token);
    return (slot > 0 ? RICH_DATA[slot] : undefined) as P;
  }
  return undefined as P;
}

export interface ActionCreator {
  (arg?: number): ActionToken;
  (a: number, b: number, c?: number, text?: string, data?: unknown): ActionToken;
  (a: number, text: string, data?: unknown): ActionToken;
  (text: string, a?: number, b?: number): ActionToken;
  <P extends object>(payload: P, a?: number, text?: string): ActionToken;
  readonly id: number;
}

export interface TextActionCreator {
  (text: string, a?: number, b?: number): ActionToken;
  readonly id: number;
}

export interface PayloadActionCreator<P> {
  (payload: P, a?: number, text?: string): ActionToken;
  readonly id: number;
}

export function defineAction(actionId: number): ActionCreator {
  const id = actionId & 0xffff;
  const fn = function createToken(
    arg0?: number | string | object,
    arg1?: number | string,
    arg2?: number | unknown,
    arg3?: string,
    arg4?: unknown
  ): ActionToken {
    if (typeof arg0 === "string") {
      const aNum = typeof arg1 === "number" ? arg1 : 0;
      const bNum = typeof arg2 === "number" ? arg2 : 0;
      return stageRichAction(id, aNum, bNum, 0, arg0, undefined);
    }
    if (arg0 !== undefined && arg0 !== null && typeof arg0 === "object") {
      const aNum = typeof arg1 === "number" ? arg1 : 0;
      const txt = typeof arg1 === "string" ? arg1 : typeof arg2 === "string" ? arg2 : "";
      return stageRichAction(id, aNum, 0, 0, txt, arg0);
    }
    const aNum = typeof arg0 === "number" ? arg0 : 0;
    if (typeof arg1 === "string") {
      return stageRichAction(id, aNum, 0, 0, arg1, arg2);
    }
    const bNum = typeof arg1 === "number" ? arg1 : 0;
    const cNum = typeof arg2 === "number" ? arg2 : 0;
    const txt = typeof arg3 === "string" ? arg3 : "";
    return action(id, aNum, bNum, cNum, txt, arg4);
  } as ActionCreator;
  (fn as unknown as { id: number }).id = id;
  return fn;
}

export function defineTextAction(actionId: number): TextActionCreator {
  const id = actionId & 0xffff;
  const fn = function createTextToken(text: string, a: number = 0, b: number = 0): ActionToken {
    return stageRichAction(id, a, b, 0, text, undefined);
  } as TextActionCreator;
  (fn as unknown as { id: number }).id = id;
  return fn;
}

export function definePayloadAction<P>(actionId: number): PayloadActionCreator<P> {
  const id = actionId & 0xffff;
  const fn = function createPayloadToken(
    payload: P,
    a: number = 0,
    text: string = ""
  ): ActionToken {
    return stageRichAction(id, a, 0, 0, text, payload);
  } as PayloadActionCreator<P>;
  (fn as unknown as { id: number }).id = id;
  return fn;
}

// Preallocated ring queue for zero-allocation multi-channel action dispatch.
const ACTION_CAP: number = 64;
const QUEUE_IDS = new Int32Array(ACTION_CAP);
const QUEUE_A = new Float64Array(ACTION_CAP);
let QUEUE_B = new Float64Array(0);
let QUEUE_C = new Float64Array(0);
let QUEUE_TEXT: string[] = [];
let QUEUE_DATA: unknown[] = [];
let queueHead: number = 0;
let queueTail: number = 0;
let queueCount: number = 0;

let lastPoppedA: number = 0;
let lastPoppedB: number = 0;
let lastPoppedC: number = 0;
let lastPoppedText: string = "";
let lastPoppedData: unknown = undefined;

export function resetActionQueue(): void {
  queueHead = 0;
  queueTail = 0;
  queueCount = 0;
  lastPoppedA = 0;
  lastPoppedB = 0;
  lastPoppedC = 0;
  lastPoppedText = "";
  lastPoppedData = undefined;
  richCursor = 0;
  for (let i = 0; i < QUEUE_TEXT.length; i = i + 1) {
    QUEUE_TEXT[i] = "";
  }
  for (let i = 0; i < QUEUE_DATA.length; i = i + 1) {
    QUEUE_DATA[i] = undefined;
  }
  for (let i = 0; i < RICH_ID.length; i = i + 1) {
    RICH_ID[i] = 0;
    RICH_A[i] = 0;
    RICH_B[i] = 0;
    RICH_C[i] = 0;
    RICH_TEXT[i] = "";
    RICH_DATA[i] = undefined;
  }
}

export function dispatchAction(
  actionId: number,
  a: number = 0,
  b: number = 0,
  c: number = 0,
  text: string = "",
  data: unknown = undefined
): void {
  if (actionId === 0 || queueCount >= ACTION_CAP) {
    return;
  }
  QUEUE_IDS[queueTail] = actionId | 0;
  QUEUE_A[queueTail] = a;
  if (b !== 0 || QUEUE_B.length > 0) {
    if (QUEUE_B.length === 0) {
      QUEUE_B = new Float64Array(ACTION_CAP);
    }
    QUEUE_B[queueTail] = b;
  }
  if (c !== 0 || QUEUE_C.length > 0) {
    if (QUEUE_C.length === 0) {
      QUEUE_C = new Float64Array(ACTION_CAP);
    }
    QUEUE_C[queueTail] = c;
  }
  if (text !== "" || QUEUE_TEXT.length > 0) {
    if (QUEUE_TEXT.length === 0) {
      QUEUE_TEXT = new Array(ACTION_CAP);
      for (let i = 0; i < ACTION_CAP; i = i + 1) {
        QUEUE_TEXT[i] = "";
      }
    }
    QUEUE_TEXT[queueTail] = text;
  }
  if (data !== undefined || QUEUE_DATA.length > 0) {
    if (QUEUE_DATA.length === 0) {
      QUEUE_DATA = new Array(ACTION_CAP);
      for (let i = 0; i < ACTION_CAP; i = i + 1) {
        QUEUE_DATA[i] = undefined;
      }
    }
    QUEUE_DATA[queueTail] = data;
  }
  queueTail = (queueTail + 1) & (ACTION_CAP - 1);
  queueCount = queueCount + 1;
}

export function dispatchTextAction(
  actionId: number,
  text: string,
  a: number = 0,
  b: number = 0
): void {
  dispatchAction(actionId, a, b, 0, text, undefined);
}

export function dispatchPayloadAction<P>(
  actionId: number,
  payload: P,
  a: number = 0,
  text: string = ""
): void {
  dispatchAction(actionId, a, 0, 0, text, payload);
}

export function dispatchToken(token: ActionToken): void {
  if (token === 0) {
    return;
  }
  if (isRichToken(token)) {
    const slot = richSlotOf(token);
    if (slot > 0) {
      const id = RICH_ID[slot];
      if (id !== 0) {
        dispatchAction(
          id,
          RICH_A[slot],
          RICH_B[slot],
          RICH_C[slot],
          RICH_TEXT[slot],
          RICH_DATA[slot]
        );
      }
    }
    return;
  }
  const id = decodeActionId(token);
  if (id !== 0) {
    dispatchAction(id, decodeActionA(token), 0, 0, "", undefined);
  }
}

export function pendingActionCount(): number {
  return queueCount;
}

export function popDispatchedAction(): number {
  if (queueCount === 0) {
    lastPoppedA = 0;
    lastPoppedB = 0;
    lastPoppedC = 0;
    lastPoppedText = "";
    lastPoppedData = undefined;
    return 0;
  }
  const id = QUEUE_IDS[queueHead];
  lastPoppedA = QUEUE_A[queueHead];
  lastPoppedB = QUEUE_B.length > 0 ? QUEUE_B[queueHead] : 0;
  lastPoppedC = QUEUE_C.length > 0 ? QUEUE_C[queueHead] : 0;
  if (QUEUE_TEXT.length > 0) {
    lastPoppedText = QUEUE_TEXT[queueHead];
    QUEUE_TEXT[queueHead] = "";
  } else {
    lastPoppedText = "";
  }
  if (QUEUE_DATA.length > 0) {
    lastPoppedData = QUEUE_DATA[queueHead];
    QUEUE_DATA[queueHead] = undefined;
  } else {
    lastPoppedData = undefined;
  }
  queueHead = (queueHead + 1) & (ACTION_CAP - 1);
  queueCount = queueCount - 1;
  return id;
}

export function poppedActionArg(): number {
  return lastPoppedA;
}

export function poppedActionA(): number {
  return lastPoppedA;
}

export function poppedActionB(): number {
  return lastPoppedB;
}

export function poppedActionC(): number {
  return lastPoppedC;
}

export function poppedActionText(): string {
  return lastPoppedText;
}

export function poppedActionData<P = unknown>(): P {
  return lastPoppedData as P;
}

export function drainActions(
  handler: (
    actionId: number,
    a: number,
    b: number,
    c: number,
    text: string,
    data: unknown
  ) => void
): number {
  let count: number = 0;
  while (queueCount > 0) {
    const id = popDispatchedAction();
    handler(id, lastPoppedA, lastPoppedB, lastPoppedC, lastPoppedText, lastPoppedData);
    count = count + 1;
  }
  return count;
}
