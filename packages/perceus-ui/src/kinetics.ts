// Clean PocketJS-Aligned Node Animation & Framework-Neutral Kinetic Scroller (Tier 2).
// - Single-property node animations delegate directly to `RenderHost.animate` (`ui.animate` op 11
//   on PocketJS), ticking natively in Rust at 60Hz with 0 per-frame JS calls.
// - Model-space scrolling & drag-release physics follow PocketJS `kinetics-core.ts`'s deterministic
//   6-state machine (`idle | tracking | fling | spring | chase | tween`) at fixed 1/60s ticks,
//   allocating nothing in steady state and sleeping at 0 ops when `idle`.

import {
  EASING_IN,
  EASING_IN_OUT,
  EASING_LINEAR,
  EASING_OUT,
  EASING_OUT_BACK,
  EASING_SPRING,
  EASING_SPRING_BOUNCY,
  EasingName,
} from "./host";
import { getSessionHost } from "./view";

export interface NodeAnimateOptions {
  dur?: number;
  easing?: EasingName | number;
  delay?: number;
}

export function resolveEasingOrdinal(easing?: EasingName | number): number {
  if (typeof easing === "number") {
    return easing;
  }
  if (easing === "linear") return EASING_LINEAR;
  if (easing === "in") return EASING_IN;
  if (easing === "in-out") return EASING_IN_OUT;
  if (easing === "out-back") return EASING_OUT_BACK;
  if (easing === "spring") return EASING_SPRING;
  if (easing === "spring-bouncy") return EASING_SPRING_BOUNCY;
  return EASING_OUT;
}

export function animateNodeProp(
  ctx: number,
  nodeId: number,
  propId: number,
  to: number,
  opts?: NodeAnimateOptions
): number {
  const host = getSessionHost(ctx);
  const durMs = opts && opts.dur !== undefined ? opts.dur : 200;
  const easing = resolveEasingOrdinal(opts ? opts.easing : undefined);
  const delayMs = opts && opts.delay !== undefined ? opts.delay : 0;
  if (host.animate) {
    return host.animate(nodeId, propId, to, durMs, easing, delayMs);
  }
  host.setProp(nodeId, propId, to);
  return 0;
}

export function cancelNodeAnim(ctx: number, animId: number): void {
  if (animId <= 0) {
    return;
  }
  const host = getSessionHost(ctx);
  if (host.cancelAnim) {
    host.cancelAnim(animId);
  }
}

// ---------------------------------------------------------------------------
// Deterministic 6-state Kinetic Scroller (aligned with PocketJS `kinetics-core.ts`)
// ---------------------------------------------------------------------------

export type KineticState = "idle" | "tracking" | "fling" | "spring" | "chase" | "tween";

export interface KineticScrollerOptions {
  max: () => number;
  extent?: () => number;
  initial?: number;
  overscroll?: number;
  decay?: "normal" | "fast";
  snap?: ((projectedRest: number, velocity: number) => number) | null;
  onSettle?: (offset: number) => void;
}

export interface KineticScroller {
  readonly offset: () => number;
  readonly velocity: () => number;
  readonly state: () => KineticState;
  readonly isMoving: () => boolean;
  beginDrag: () => void;
  drag: (deltaPx: number) => void;
  endDrag: (releaseVelocity: number) => void;
  scrollTo: (to: number, durMs?: number) => void;
  snapTo: (to: number) => void;
  nudge: (delta: number) => void;
  chaseTo: (to: number) => void;
  stop: () => void;
  projectFling: (v: number) => number;
  step: (ticks?: number) => boolean;
}

const DECAY_NORMAL: number = 0.9672;
const DECAY_FAST: number = 0.846;
const FLING_MIN_V: number = 4.0;
const RUBBER_COEFF: number = 0.55;
const DEFAULT_OVERSCROLL: number = 48.0;
const SPRING_K: number = 170.0;
const SPRING_C: number = 26.0;
const SPRING_SETTLE_DIST: number = 0.5;
const SPRING_SETTLE_V: number = 8.0;
const CHASE_RATE: number = 0.3;
const CHASE_SNAP: number = 0.6;
const TICK_DT: number = 1.0 / 60.0;

function rubberBand(over: number, limit: number): number {
  if (limit <= 0) return 0;
  const sign = over < 0 ? -1 : 1;
  const abs = over < 0 ? -over : over;
  return sign * ((limit * abs * RUBBER_COEFF) / (limit + abs * RUBBER_COEFF));
}

function invRubberBand(disp: number, limit: number): number {
  if (limit <= 0) return 0;
  const sign = disp < 0 ? -1 : 1;
  const abs = disp < 0 ? -disp : disp;
  const clamped = abs >= limit * 0.99 ? limit * 0.99 : abs;
  return sign * ((limit * clamped) / (RUBBER_COEFF * (limit - clamped)));
}

export function createKineticScroller(opts: KineticScrollerOptions): KineticScroller {
  let pos: number = opts.initial !== undefined ? opts.initial : 0;
  let rawDrag: number = pos;
  let vel: number = 0;
  let mode: KineticState = "idle";
  let target: number = pos;
  let tweenFrom: number = pos;
  let tweenElapsedMs: number = 0;
  let tweenDurMs: number = 200;
  const overscroll = opts.overscroll !== undefined ? opts.overscroll : DEFAULT_OVERSCROLL;
  const decayRate = opts.decay === "fast" ? DECAY_FAST : DECAY_NORMAL;

  function clampRange(v: number): number {
    const mx = opts.max();
    const hi = mx > 0 ? mx : 0;
    return v < 0 ? 0 : v > hi ? hi : v;
  }

  function enterSpringIfOut(): boolean {
    const mx = opts.max();
    const hi = mx > 0 ? mx : 0;
    if (pos < 0) {
      target = 0;
      mode = "spring";
      return true;
    }
    if (pos > hi) {
      target = hi;
      mode = "spring";
      return true;
    }
    return false;
  }

  function settleAt(finalPos: number): void {
    pos = finalPos;
    vel = 0;
    mode = "idle";
    if (opts.onSettle) {
      opts.onSettle(pos);
    }
  }

  function projectFling(v: number): number {
    // Geometric series sum for `v * TICK_DT * decay / (1 - decay)`
    return pos + (v * TICK_DT * decayRate) / (1.0 - decayRate);
  }

  return {
    offset(): number {
      return pos;
    },
    velocity(): number {
      return vel;
    },
    state(): KineticState {
      return mode;
    },
    isMoving(): boolean {
      return mode !== "idle" && mode !== "tracking";
    },
    beginDrag(): void {
      const mx = opts.max();
      const hi = mx > 0 ? mx : 0;
      if (pos < 0) {
        rawDrag = invRubberBand(pos, overscroll);
      } else if (pos > hi) {
        rawDrag = hi + invRubberBand(pos - hi, overscroll);
      } else {
        rawDrag = pos;
      }
      vel = 0;
      mode = "tracking";
    },
    drag(deltaPx: number): void {
      if (mode !== "tracking") {
        mode = "tracking";
        rawDrag = pos;
      }
      rawDrag = rawDrag + deltaPx;
      const mx = opts.max();
      const hi = mx > 0 ? mx : 0;
      if (rawDrag < 0) {
        pos = rubberBand(rawDrag, overscroll);
      } else if (rawDrag > hi) {
        pos = hi + rubberBand(rawDrag - hi, overscroll);
      } else {
        pos = rawDrag;
      }
    },
    endDrag(releaseVelocity: number): void {
      vel = releaseVelocity;
      if (enterSpringIfOut()) {
        return;
      }
      if (opts.snap) {
        const proj = clampRange(projectFling(releaseVelocity));
        const snapped = clampRange(opts.snap(proj, releaseVelocity));
        tweenFrom = pos;
        target = snapped;
        tweenElapsedMs = 0;
        tweenDurMs = 220;
        mode = "tween";
        return;
      }
      const av = releaseVelocity < 0 ? -releaseVelocity : releaseVelocity;
      if (av >= FLING_MIN_V) {
        mode = "fling";
      } else {
        settleAt(clampRange(pos));
      }
    },
    scrollTo(to: number, durMs: number = 200): void {
      const clamped = clampRange(to);
      if (durMs <= 0 || pos === clamped) {
        pos = clamped;
        vel = 0;
        mode = "idle";
        return;
      }
      tweenFrom = pos;
      target = clamped;
      tweenElapsedMs = 0;
      tweenDurMs = durMs;
      vel = 0;
      mode = "tween";
    },
    snapTo(to: number): void {
      pos = clampRange(to);
      rawDrag = pos;
      target = pos;
      vel = 0;
      mode = "idle";
    },
    nudge(delta: number): void {
      const base = mode === "chase" || mode === "tween" ? target : pos;
      target = clampRange(base + delta);
      mode = "chase";
    },
    chaseTo(to: number): void {
      target = clampRange(to);
      mode = "chase";
    },
    stop(): void {
      vel = 0;
      mode = "idle";
    },
    projectFling: projectFling,
    step(ticks: number = 1): boolean {
      if (mode === "idle" || mode === "tracking") {
        return false;
      }
      const count = ticks > 1 ? ticks : 1;
      if (mode === "chase") {
        const rem = target - pos;
        const abs = rem < 0 ? -rem : rem;
        if (abs < CHASE_SNAP) {
          settleAt(target);
          return true;
        }
        pos = pos + rem * CHASE_RATE;
        return true;
      }
      for (let t = 0; t < count; t = t + 1) {
        if (mode === "tween") {
          tweenElapsedMs = tweenElapsedMs + 16.666666666666668;
          if (tweenElapsedMs >= tweenDurMs) {
            settleAt(target);
            return true;
          }
          const u = 1.0 - tweenElapsedMs / tweenDurMs;
          const ratio = 1.0 - u * u * u;
          pos = tweenFrom + (target - tweenFrom) * ratio;
        } else if (mode === "fling") {
          vel = vel * decayRate;
          pos = pos + vel * TICK_DT;
          const mx = opts.max();
          const hi = mx > 0 ? mx : 0;
          if (pos < -overscroll) {
            pos = -overscroll;
            target = 0;
            mode = "spring";
          } else if (pos > hi + overscroll) {
            pos = hi + overscroll;
            target = hi;
            mode = "spring";
          } else if (pos < 0 || pos > hi) {
            if (overscroll <= 0) {
              settleAt(pos < 0 ? 0 : hi);
              return true;
            }
            const av = vel < 0 ? -vel : vel;
            if (av < FLING_MIN_V * 4) {
              target = pos < 0 ? 0 : hi;
              mode = "spring";
            }
          } else {
            const av = vel < 0 ? -vel : vel;
            if (av < FLING_MIN_V) {
              settleAt(pos);
              return true;
            }
          }
        } else if (mode === "spring") {
          const disp = pos - target;
          const force = -SPRING_K * disp - SPRING_C * vel;
          vel = vel + force * TICK_DT;
          pos = pos + vel * TICK_DT;
          const nextRem = pos - target;
          const ax = nextRem < 0 ? -nextRem : nextRem;
          const av = vel < 0 ? -vel : vel;
          if (ax < SPRING_SETTLE_DIST && av < SPRING_SETTLE_V) {
            settleAt(target);
            return true;
          }
        }
      }
      return true;
    },
  };
}
