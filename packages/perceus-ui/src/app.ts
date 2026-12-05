// TEA / Elm Application Kernel (`Model -> Update -> Borrowed View`).
// Keeps pure `(state: S, event: UiEvent) => S` and `(state: S, ctx: number) => void`
// signatures decoupled from whether frames are driven by:
// 1. A JS-owned linear loop (`let state = init(); state = update(state, ev); render(state, ctx);`)
//    preserving Perceus `rc == 1` (`UniqueTree`) across frames with zero GC,
// 2. Host-managed `Roots::linear` (`step_linear` + `borrow_linear` / `ui.__mountLinear`), or
// 3. A standalone callback driver (`createCallbackDriver`) for unit tests.

import {
  popDispatchedAction,
  poppedActionA,
  poppedActionB,
  poppedActionC,
  poppedActionData,
  poppedActionText,
} from "./action";
import { ROOT_NODE_ID, RenderHost } from "./host";
import { commitUiSession, createUiSession, mountView } from "./view";

export const EVT_TICK: number = 0;
export const EVT_POINTER_DOWN: number = 1;
export const EVT_POINTER_MOVE: number = 2;
export const EVT_POINTER_UP: number = 3;
export const EVT_ACTION: number = 4;

export interface UiEvent {
  kind: number;
  a: number;
  b: number;
  c: number;
  d?: number;
  text?: string;
  data?: unknown;
}

export function makeEvent(
  kind: number,
  a: number = 0,
  b: number = 0,
  c: number = 0,
  d: number = 0,
  text: string = "",
  data: unknown = undefined
): UiEvent {
  return { kind: kind, a: a, b: b, c: c, d: d, text: text, data: data };
}

export interface AppSpec<S> {
  init: () => S;
  update: (state: S, ev: UiEvent) => S;
  mount?: (ctx: number, rootId: number) => number;
  view: (state: S, ctx: number) => void;
}

export function defineApp<S>(spec: AppSpec<S>): AppSpec<S> {
  return spec;
}

export interface MountedApp<S> {
  ctx: number;
  dispatch: (ev: UiEvent) => void;
  tick: (dtMs: number) => void;
  peekState: () => S;
}

export function mountApp<S>(
  host: RenderHost,
  spec: AppSpec<S>,
  maxNodes: number = 256,
  maxNums: number = 512,
  maxStrs: number = 128
): MountedApp<S> {
  const ctx = createUiSession(host, maxNodes, maxNums, maxStrs);
  if (spec.mount) {
    spec.mount(ctx, ROOT_NODE_ID);
  } else {
    mountView(spec.view, ctx, ROOT_NODE_ID);
  }
  const driver = createCallbackDriver(ctx, spec.init(), spec.update, spec.view);
  return {
    ctx: ctx,
    dispatch: driver.dispatch,
    tick(dtMs: number): void {
      while (true) {
        const actId = popDispatchedAction();
        if (actId === 0) {
          break;
        }
        driver.dispatch({
          kind: EVT_ACTION,
          a: actId,
          b: poppedActionA(),
          c: poppedActionB(),
          d: poppedActionC(),
          text: poppedActionText(),
          data: poppedActionData(),
        });
      }
      driver.tick(dtMs);
    },
    peekState: driver.peekState,
  };
}

export interface CallbackDriver<S> {
  dispatch: (ev: UiEvent) => void;
  tick: (dtMs: number) => void;
  peekState: () => S;
}

export function createCallbackDriver<S>(
  ctx: number,
  initial: S,
  update: (state: S, ev: UiEvent) => S,
  render: (state: S, ctx: number) => void
): CallbackDriver<S> {
  let current: S = initial;
  render(current, ctx);
  commitUiSession(ctx);

  return {
    dispatch(ev: UiEvent): void {
      current = update(current, ev);
    },
    tick(dtMs: number): void {
      current = update(current, { kind: EVT_TICK, a: dtMs, b: 0, c: 0 });
      render(current, ctx);
      commitUiSession(ctx);
    },
    peekState(): S {
      return current;
    },
  };
}
