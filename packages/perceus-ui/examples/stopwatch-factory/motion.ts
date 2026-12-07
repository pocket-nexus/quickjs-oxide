// StopWatch-factory local motion helpers (`lvOut` LVGL curve + app-local tween/spring).
// Kept strictly inside `examples/stopwatch-factory/` so `perceus-ui` core remains free of
// application-specific LVGL easing curves and module-global JS animation loops.

export type StopWatchEase = "linear" | "outCubic" | "lvOut";

export interface LocalSpring {
  value: number;
  velocity: number;
  target: number;
  moving: boolean;
  snap: (v: number) => void;
  to: (v: number) => void;
}

export interface LocalTween {
  value: number;
  from: number;
  target: number;
  elapsedMs: number;
  durationMs: number;
  ease: StopWatchEase;
  moving: boolean;
  snap: (v: number) => void;
  to: (v: number, opts?: { duration?: number; ease?: StopWatchEase }) => void;
}

const SPRINGS: Array<{ s: LocalSpring; k: number; d: number }> = [];
const TWEENS: LocalTween[] = [];

// LVGL `lv_anim_path_ease_out` cubic-bezier LUT approximation used by M5Stack StopWatch UI
export function evalLvOut(t: number): number {
  if (t <= 0) return 0;
  if (t >= 1) return 1;
  const inv = 1 - t;
  return 1 - inv * inv * inv;
}

function evalEase(ease: StopWatchEase, t: number): number {
  if (t <= 0) return 0;
  if (t >= 1) return 1;
  if (ease === "linear") return t;
  return evalLvOut(t);
}

export function localSpring(
  initial: number,
  opts?: { duration?: number; bounce?: number }
): LocalSpring {
  const dur = opts && opts.duration ? opts.duration : 0.35;
  const bounce = opts && opts.bounce !== undefined ? opts.bounce : 0.1;
  const omega = (2 * Math.PI) / (dur > 0.05 ? dur : 0.05);
  const k = omega * omega;
  const zeta = 1 - (bounce > 0.9 ? 0.9 : bounce < 0 ? 0 : bounce);
  const d = 2 * zeta * omega;

  const s: LocalSpring = {
    value: initial,
    velocity: 0,
    target: initial,
    moving: false,
    snap(v: number): void {
      s.value = v;
      s.target = v;
      s.velocity = 0;
      s.moving = false;
    },
    to(v: number): void {
      s.target = v;
      if (s.value !== v || s.velocity !== 0) {
        s.moving = true;
      }
    },
  };
  SPRINGS.push({ s: s, k: k, d: d });
  return s;
}

export function localTween(
  initial: number,
  durationMs: number = 250,
  ease: StopWatchEase = "outCubic"
): LocalTween {
  const tw: LocalTween = {
    value: initial,
    from: initial,
    target: initial,
    elapsedMs: durationMs,
    durationMs: durationMs > 1 ? durationMs : 1,
    ease: ease,
    moving: false,
    snap(v: number): void {
      tw.value = v;
      tw.from = v;
      tw.target = v;
      tw.elapsedMs = tw.durationMs;
      tw.moving = false;
    },
    to(v: number, opts?: { duration?: number; ease?: StopWatchEase }): void {
      if (opts && opts.duration !== undefined) {
        tw.durationMs = opts.duration > 1 ? opts.duration : 1;
      }
      if (opts && opts.ease !== undefined) {
        tw.ease = opts.ease;
      }
      if (tw.target === v && !tw.moving) {
        return;
      }
      tw.from = tw.value;
      tw.target = v;
      tw.elapsedMs = 0;
      tw.moving = true;
    },
  };
  TWEENS.push(tw);
  return tw;
}

export function hasStopWatchMotion(): boolean {
  for (let i = 0; i < SPRINGS.length; i = i + 1) {
    if (SPRINGS[i].s.moving) return true;
  }
  for (let i = 0; i < TWEENS.length; i = i + 1) {
    if (TWEENS[i].moving) return true;
  }
  return false;
}

export function stepStopWatchMotion(dtSec: number): boolean {
  const dt = dtSec <= 0 ? 0.016667 : dtSec > 0.05 ? 0.05 : dtSec;
  const dtMs = dt * 1000;
  let moved = false;

  for (let i = 0; i < SPRINGS.length; i = i + 1) {
    const entry = SPRINGS[i];
    const s = entry.s;
    if (!s.moving) continue;
    moved = true;
    // Two half-steps for crisp high-stiffness stability
    const hdt = dt * 0.5;
    for (let sub = 0; sub < 2; sub = sub + 1) {
      const disp = s.value - s.target;
      const f = -entry.k * disp - entry.d * s.velocity;
      s.velocity = s.velocity + f * hdt;
      s.value = s.value + s.velocity * hdt;
    }
    const ad = Math.abs(s.value - s.target);
    const av = Math.abs(s.velocity);
    if (ad < 0.05 && av < 0.5) {
      s.value = s.target;
      s.velocity = 0;
      s.moving = false;
    }
  }

  for (let i = 0; i < TWEENS.length; i = i + 1) {
    const tw = TWEENS[i];
    if (!tw.moving) continue;
    moved = true;
    tw.elapsedMs = tw.elapsedMs + dtMs;
    if (tw.elapsedMs >= tw.durationMs) {
      tw.value = tw.target;
      tw.elapsedMs = tw.durationMs;
      tw.moving = false;
    } else {
      const p = evalEase(tw.ease, tw.elapsedMs / tw.durationMs);
      tw.value = tw.from + (tw.target - tw.from) * p;
    }
  }

  return moved;
}
