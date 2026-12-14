/**
 * Typed port declarations (`port`, `command`, `request`, `stream`), transactional `Fx` staging,
 * `post()` port execution, stream multiplexing, and between-tick `deliver` queue
 * (docs/perceus-ui/protocol.md Section 4 & programming-model.md Section 10).
 */

import type {
  CommandDescriptor,
  Fx,
  PortCommand,
  PortDef,
  PortImplementation,
  PortRequest,
  PortSchema,
  PortStream,
  RequestDescriptor,
  Result,
  StreamDescriptor,
} from "../types";
import { __pui_bootHooks, __pui_registerKernelResetHook } from "./constants";
import { __pui_registerPortSubHooks } from "./timers_subs";

export interface RecordedPortCommand {
  readonly kind: "command";
  readonly port: string;
  readonly op: string;
  readonly args: readonly unknown[];
}

export interface RecordedPortRequest {
  readonly kind: "request";
  readonly requestId: number;
  readonly port: string;
  readonly op: string;
  readonly args: readonly unknown[];
}

export interface PendingDelivery {
  readonly requestId: number;
  readonly ok: boolean;
  readonly value: unknown;
}

export interface PendingStreamEvent {
  readonly streamKey: string;
  readonly payload: unknown;
}

export type DeliveryTapeHook = (requestId: number, ok: boolean, value: unknown) => void;
export type StreamTapeHook = (port: string, op: string, payload: unknown) => void;

let nextRequestId = 1;
let replaySuppressPorts = false;

// Transactional staging (discarded if a transaction throws — Section 10.2)
const stagedCommands: RecordedPortCommand[] = [];
const stagedRequests: Array<{
  req: RecordedPortRequest;
  onResult: (res: Result<any, any>) => void;
}> = [];
const stagedRunEffects: Array<() => void> = [];

// Frame-committed queues executed in `post()`
const committedCommands: RecordedPortCommand[] = [];
const committedRequests: RecordedPortRequest[] = [];
const committedRunEffects: Array<() => void> = [];

// Historical log for `perceus-ui/test` assertions (`run()` & `app.commands()`)
const emittedCommandHistory: RecordedPortCommand[] = [];
const emittedRequestHistory: RecordedPortRequest[] = [];

// Active request callbacks awaiting `deliver(requestId, ok, value)`
const activeRequestCallbacks = new Map<number, (res: Result<any, any>) => void>();
const cancelledRequests = new Set<number>();

// Deliveries handed in between ticks, drained during `pre()`
const pendingDeliveries: PendingDelivery[] = [];
const pendingStreamEvents: PendingStreamEvent[] = [];

// Multiplexed stream listeners (`"port.op"` -> Map<subSlot, callback>)
interface StreamMultiplexEntry {
  readonly port: string;
  readonly op: string;
  startedOnHost: boolean;
  readonly listeners: Map<number, (ev: any) => void>;
}
const activeStreams = new Map<string, StreamMultiplexEntry>();

let onPortErrorHook: ((err: Error) => void) | null = null;
let deliveryTapeHook: DeliveryTapeHook | null = null;
let streamTapeHook: StreamTapeHook | null = null;

// ---------------------------------------------------------------------------
// Public Port Declaration Builders (`programming-model.md` Section 10.1)
// ---------------------------------------------------------------------------

export function command<Args extends readonly unknown[] = []>(): CommandDescriptor<Args> {
  return { __memberKind: "command" };
}

export function request<
  Args extends readonly unknown[] = [],
  Res = unknown,
  Err = string,
>(): RequestDescriptor<Args, Res, Err> {
  return { __memberKind: "request" };
}

export function stream<Event = unknown>(): StreamDescriptor<Event> {
  return { __memberKind: "stream" };
}

export function port<Name extends string, S extends PortSchema>(
  name: Name,
  schema: S,
): PortDef<Name, S> {
  const out: Record<string, unknown> = {
    __portName: name,
  };

  const keys = Object.keys(schema);
  for (let i = 0; i < keys.length; i++) {
    const op = keys[i]!;
    const desc = schema[op]!;
    if (desc.__memberKind === "command") {
      out[op] = (...args: readonly unknown[]): PortCommand<readonly unknown[]> => ({
        __kind: "command",
        port: name,
        op,
        args,
      });
    } else if (desc.__memberKind === "request") {
      out[op] = (...args: readonly unknown[]): PortRequest<unknown, unknown, readonly unknown[]> => ({
        __kind: "request",
        port: name,
        op,
        args,
      });
    } else if (desc.__memberKind === "stream") {
      const streamObj: PortStream<unknown> = Object.freeze({
        __kind: "stream",
        port: name,
        op,
      });
      out[op] = streamObj;
    }
  }

  return Object.freeze(out) as PortDef<Name, S>;
}

// ---------------------------------------------------------------------------
// Kernel `Fx` & Port Lifecycle Primitives
// ---------------------------------------------------------------------------

export function __pui_setReplaySuppressPorts(suppress: boolean): void {
  replaySuppressPorts = suppress;
}

export function __pui_setPortHooks(
  onError: ((err: Error) => void) | null,
  onDeliveryTape: DeliveryTapeHook | null = null,
  onStreamTape: StreamTapeHook | null = null,
): void {
  onPortErrorHook = onError;
  deliveryTapeHook = onDeliveryTape;
  streamTapeHook = onStreamTape;
}

export function __pui_fxBeginTx(): void {
  stagedCommands.length = 0;
  stagedRequests.length = 0;
  stagedRunEffects.length = 0;
}

export function __pui_fxRollbackTx(): void {
  stagedCommands.length = 0;
  stagedRequests.length = 0;
  stagedRunEffects.length = 0;
}

export function __pui_fxCommitTx(): void {
  for (let i = 0; i < stagedCommands.length; i++) {
    const cmd = stagedCommands[i]!;
    committedCommands.push(cmd);
    emittedCommandHistory.push(cmd);
  }
  for (let i = 0; i < stagedRequests.length; i++) {
    const item = stagedRequests[i]!;
    activeRequestCallbacks.set(item.req.requestId, item.onResult);
    committedRequests.push(item.req);
    emittedRequestHistory.push(item.req);
  }
  for (let i = 0; i < stagedRunEffects.length; i++) {
    committedRunEffects.push(stagedRunEffects[i]!);
  }
  stagedCommands.length = 0;
  stagedRequests.length = 0;
  stagedRunEffects.length = 0;
}

export function __pui_fxSend(portName: string, op: string, args: readonly unknown[]): void {
  stagedCommands.push({
    kind: "command",
    port: portName,
    op,
    args: args.slice(),
  });
}

export function __pui_fxRequest<Res = unknown, Err = string>(
  portName: string,
  op: string,
  args: readonly unknown[],
  onResult: (result: Result<Res, Err>) => void,
): number {
  const requestId = nextRequestId++;
  stagedRequests.push({
    req: {
      kind: "request",
      requestId,
      port: portName,
      op,
      args: args.slice(),
    },
    onResult,
  });
  return requestId;
}

export function __pui_fxRun(effect: () => void): void {
  stagedRunEffects.push(effect);
}

export const kernelFxOutlet: Fx = {
  send(cmd) {
    __pui_fxSend(cmd.port, cmd.op, cmd.args);
  },
  request(req, onResult) {
    __pui_fxRequest(req.port, req.op, req.args, onResult);
  },
  run(effect) {
    __pui_fxRun(effect);
  },
} as Fx;

/**
 * Start a request immediately from `sub.task(...)` during subscription reconcile.
 */
export function __pui_startPortTask<Res, Err>(
  req: PortRequest<Res, Err, readonly unknown[]>,
  onResult: (result: Result<Res, Err>) => void,
): number {
  const requestId = nextRequestId++;
  const rec: RecordedPortRequest = {
    kind: "request",
    requestId,
    port: req.port,
    op: req.op,
    args: req.args.slice(),
  };
  activeRequestCallbacks.set(requestId, onResult);
  committedRequests.push(rec);
  emittedRequestHistory.push(rec);
  return requestId;
}

export function __pui_cancelPortTask(requestId: number): void {
  cancelledRequests.add(requestId);
  activeRequestCallbacks.delete(requestId);
}

function getHostPortImpl(portName: string): PortImplementation | undefined {
  return globalThis.ui?.__pui_ports?.[portName];
}

export function __pui_injectStreamEvent(portName: string, op: string, payload: unknown): void {
  const streamKey = `${portName}.${op}`;
  streamTapeHook?.(portName, op, payload);
  pendingStreamEvents.push({ streamKey, payload });
}

export function __pui_startPortStream<Event>(
  s: PortStream<Event>,
  subSlot: number,
  listener: (ev: Event) => void,
): void {
  const streamKey = `${s.port}.${s.op}`;
  let entry = activeStreams.get(streamKey);
  if (!entry) {
    entry = {
      port: s.port,
      op: s.op,
      startedOnHost: false,
      listeners: new Map(),
    };
    activeStreams.set(streamKey, entry);
  }
  entry.listeners.set(subSlot, listener);

  if (!entry.startedOnHost && !replaySuppressPorts) {
    const impl = getHostPortImpl(s.port);
    const member = impl?.[s.op];
    if (member && typeof member === "object" && typeof member.start === "function") {
      entry.startedOnHost = true;
      try {
        member.start((...rawArgs: unknown[]) => {
          const payload = rawArgs.length <= 1 ? rawArgs[0] : rawArgs;
          __pui_injectStreamEvent(s.port, s.op, payload);
        });
      } catch (err) {
        onPortErrorHook?.(err instanceof Error ? err : new Error(String(err)));
      }
    }
  }
}

export function __pui_stopPortStream(s: PortStream<any>, subSlot: number): void {
  const streamKey = `${s.port}.${s.op}`;
  const entry = activeStreams.get(streamKey);
  if (!entry) return;
  entry.listeners.delete(subSlot);
  if (entry.listeners.size === 0) {
    activeStreams.delete(streamKey);
    if (entry.startedOnHost && !replaySuppressPorts) {
      const impl = getHostPortImpl(s.port);
      const member = impl?.[s.op];
      if (member && typeof member === "object" && typeof member.stop === "function") {
        try {
          member.stop();
        } catch (err) {
          onPortErrorHook?.(err instanceof Error ? err : new Error(String(err)));
        }
      }
    }
  }
}

/**
 * Protocol `app.deliver(request, ok, value)`: buffer finished native/async request result
 * between ticks so it is dispatched at the start of the next `pre()`.
 */
export function __pui_deliverRequest(requestId: number, ok: boolean, value: unknown): void {
  deliveryTapeHook?.(requestId, ok, value);
  pendingDeliveries.push({ requestId, ok, value });
}

export function __pui_hasPendingDeliveries(): boolean {
  return pendingDeliveries.length > 0 || pendingStreamEvents.length > 0;
}

/**
 * Drain all buffered port deliveries and stream events inside `pre()` (in dispatch mode).
 */
export function __pui_drainDeliveriesInPre(): void {
  if (pendingDeliveries.length > 0) {
    const batch = pendingDeliveries.splice(0, pendingDeliveries.length);
    for (let i = 0; i < batch.length; i++) {
      const d = batch[i]!;
      if (cancelledRequests.has(d.requestId)) {
        cancelledRequests.delete(d.requestId);
        continue;
      }
      const cb = activeRequestCallbacks.get(d.requestId);
      if (!cb) continue;
      activeRequestCallbacks.delete(d.requestId);
      const res: Result<unknown, unknown> = d.ok
        ? { ok: true, value: d.value }
        : { ok: false, error: d.value };
      cb(res);
    }
  }

  if (pendingStreamEvents.length > 0) {
    const events = pendingStreamEvents.splice(0, pendingStreamEvents.length);
    for (let i = 0; i < events.length; i++) {
      const ev = events[i]!;
      const entry = activeStreams.get(ev.streamKey);
      if (!entry) continue;
      for (const listener of entry.listeners.values()) {
        listener(ev.payload);
      }
    }
  }
}

/**
 * Execute all committed commands and requests during `post()` (`protocol.md` Section 4).
 */
export function __pui_flushPortsInPost(): void {
  if (
    committedCommands.length === 0 &&
    committedRequests.length === 0 &&
    committedRunEffects.length === 0
  ) {
    return;
  }

  const cmds = committedCommands.splice(0, committedCommands.length);
  const reqs = committedRequests.splice(0, committedRequests.length);
  const runs = committedRunEffects.splice(0, committedRunEffects.length);

  if (replaySuppressPorts) {
    // In replay mode, commands and requests are discarded; recorded deliveries arrive by frame
    return;
  }

  for (let i = 0; i < runs.length; i++) {
    runs[i]!();
  }

  for (let i = 0; i < cmds.length; i++) {
    const cmd = cmds[i]!;
    const impl = getHostPortImpl(cmd.port);
    const fn = impl?.[cmd.op];
    if (typeof fn === "function") {
      try {
        fn(...cmd.args);
      } catch (err) {
        onPortErrorHook?.(err instanceof Error ? err : new Error(String(err)));
      }
    }
  }

  for (let i = 0; i < reqs.length; i++) {
    const req = reqs[i]!;
    if (cancelledRequests.has(req.requestId)) {
      continue;
    }
    const impl = getHostPortImpl(req.port);
    const fn = impl?.[req.op];
    if (typeof fn === "function") {
      let replied = false;
      const reply = (ok: boolean, val: unknown) => {
        if (replied) return;
        replied = true;
        __pui_deliverRequest(req.requestId, ok, val);
      };
      try {
        const ret = fn(req.requestId, ...req.args, reply);
        if (ret !== undefined && ret !== null && typeof (ret as Promise<unknown>).then === "function") {
          (ret as Promise<unknown>).then(
            (val) => reply(true, val),
            (err) => reply(false, err instanceof Error ? err.message : String(err)),
          );
        }
      } catch (err) {
        reply(false, err instanceof Error ? err.message : String(err));
      }
    }
  }
}

export function __pui_getCommandHistory(): readonly RecordedPortCommand[] {
  return emittedCommandHistory;
}

export function __pui_getRequestHistory(): readonly RecordedPortRequest[] {
  return emittedRequestHistory;
}

export function __pui_clearCommandHistory(): void {
  emittedCommandHistory.length = 0;
  emittedRequestHistory.length = 0;
}

export function __pui_resetPorts(): void {
  // Stop any running host streams cleanly before clearing
  for (const entry of activeStreams.values()) {
    if (entry.startedOnHost && !replaySuppressPorts) {
      const impl = getHostPortImpl(entry.port);
      const member = impl?.[entry.op];
      if (member && typeof member === "object" && typeof member.stop === "function") {
        try {
          member.stop();
        } catch {
          // ignore cleanup errors
        }
      }
    }
  }
  activeStreams.clear();
  stagedCommands.length = 0;
  stagedRequests.length = 0;
  stagedRunEffects.length = 0;
  committedCommands.length = 0;
  committedRequests.length = 0;
  committedRunEffects.length = 0;
  emittedCommandHistory.length = 0;
  emittedRequestHistory.length = 0;
  activeRequestCallbacks.clear();
  cancelledRequests.clear();
  pendingDeliveries.length = 0;
  pendingStreamEvents.length = 0;
  nextRequestId = 1;
  replaySuppressPorts = false;
}

__pui_registerPortSubHooks(
  __pui_startPortStream,
  __pui_stopPortStream,
  __pui_startPortTask,
  __pui_cancelPortTask,
);
__pui_registerKernelResetHook(__pui_resetPorts);
__pui_bootHooks.hasPendingDeliveries = __pui_hasPendingDeliveries;
__pui_bootHooks.drainDeliveriesInPre = __pui_drainDeliveriesInPre;
__pui_bootHooks.flushPortsInPost = __pui_flushPortsInPost;
__pui_bootHooks.fxBeginTx = __pui_fxBeginTx;
__pui_bootHooks.fxCommitTx = __pui_fxCommitTx;
__pui_bootHooks.fxRollbackTx = __pui_fxRollbackTx;
__pui_bootHooks.deliverRequest = __pui_deliverRequest;
__pui_bootHooks.setPortHooks = __pui_setPortHooks;
