// Zero-closure typed Action descriptors & preallocated ActionQueue (TEA + EffectUI style).
// Encodes `(actionId, arg)` into a single IEEE-754 safe integer (`ActionToken`) so JSX
// `onPress={openWindow(WIN_WIFI)}` allocates ZERO objects or closures at mount or runtime!
//
// Layout inside IEEE-754 53-bit safe integer:
// - `actionId`: unsigned 16-bit integer `1..65535` (`token & 0xffff`, modulo 65536)
// - `arg`: signed 32-bit integer stored as `arg * 65536 + actionId`

export type ActionToken = number;

const ACTION_SCALE: number = 65536;

export function action(actionId: number, arg: number = 0): ActionToken {
  const id = actionId & 0xffff;
  return (arg | 0) * ACTION_SCALE + id;
}

export function decodeActionId(token: ActionToken): number {
  const rem = token % ACTION_SCALE;
  return rem < 0 ? rem + ACTION_SCALE : rem;
}

export function decodeActionArg(token: ActionToken): number {
  const id = decodeActionId(token);
  return ((token - id) / ACTION_SCALE) | 0;
}

export interface ActionCreator {
  (arg?: number): ActionToken;
  readonly id: number;
}

export function defineAction(actionId: number): ActionCreator {
  const fn = function createToken(arg: number = 0): ActionToken {
    return action(actionId, arg);
  } as ActionCreator;
  (fn as unknown as { id: number }).id = actionId & 0xffff;
  return fn;
}

// Preallocated ring/stack queue for zero-allocation action dispatch in standalone/mock hosts.
const ACTION_CAP: number = 64;
const QUEUE_IDS = new Int32Array(ACTION_CAP);
const QUEUE_ARGS = new Int32Array(ACTION_CAP);
let queueHead: number = 0;
let queueTail: number = 0;
let queueCount: number = 0;

export function resetActionQueue(): void {
  queueHead = 0;
  queueTail = 0;
  queueCount = 0;
}

export function dispatchAction(actionId: number, arg: number = 0): void {
  if (actionId === 0 || queueCount >= ACTION_CAP) {
    return;
  }
  QUEUE_IDS[queueTail] = actionId | 0;
  QUEUE_ARGS[queueTail] = arg | 0;
  queueTail = (queueTail + 1) & (ACTION_CAP - 1);
  queueCount = queueCount + 1;
}

export function dispatchToken(token: ActionToken): void {
  const id = decodeActionId(token);
  if (id !== 0) {
    dispatchAction(id, decodeActionArg(token));
  }
}

export function pendingActionCount(): number {
  return queueCount;
}

let lastPoppedArg: number = 0;

export function popDispatchedAction(): number {
  if (queueCount === 0) {
    lastPoppedArg = 0;
    return 0;
  }
  const id = QUEUE_IDS[queueHead];
  lastPoppedArg = QUEUE_ARGS[queueHead];
  queueHead = (queueHead + 1) & (ACTION_CAP - 1);
  queueCount = queueCount - 1;
  return id;
}

export function poppedActionArg(): number {
  return lastPoppedArg;
}
