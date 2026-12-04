// Perceus-friendly motion, spring, tween, and SROA geometry primitives.
// QuickJS-Oxide lowers these structs to:
// - NewPackedStruct (40-byte pure-primitive slab slots, zero ObjectHeader, O(1) GC)
// - ReusePackedStruct / ReuseSpreadLit (100% in-place overwrite when uniquely owned)
// - SROA (local BoxRect temporaries scalar-replaced into registers with 0 heap allocs)

export interface Spring {
  value: number;
  velocity: number;
  target: number;
  stiffness: number;
  damping: number;
}

export interface Tween {
  value: number;
  from: number;
  to: number;
  elapsed: number;
  duration: number;
}

export interface BoxRect {
  x: number;
  y: number;
  w: number;
  h: number;
}

export function makeSpring(initial: number, stiffness: number, damping: number): Spring {
  return {
    value: initial,
    velocity: 0,
    target: initial,
    stiffness: stiffness,
    damping: damping,
  };
}

export function retargetSpring(s: Spring, target: number): Spring {
  return {
    ...s,
    target: target,
  };
}

export function snapSpring(s: Spring, value: number): Spring {
  return {
    ...s,
    value: value,
    velocity: 0,
    target: value,
  };
}

// Semi-implicit Euler spring integrator. With quickjs-oxide's generalized literal/ternary
// Perceus planner, inline ternaries inside object literals compile directly to ReusePackedStruct!
export function stepSpring(s: Spring, dt: number): Spring {
  const disp = s.value - s.target;
  const force = -s.stiffness * disp - s.damping * s.velocity;
  const rawVel = s.velocity + force * dt;
  const rawVal = s.value + rawVel * dt;
  const rem = rawVal - s.target;
  const absRem = rem < 0 ? -rem : rem;
  const absVel = rawVel < 0 ? -rawVel : rawVel;
  const settled = absRem < 0.05 && absVel < 0.05;
  return {
    value: settled ? s.target : rawVal,
    velocity: settled ? 0 : rawVel,
    target: s.target,
    stiffness: s.stiffness,
    damping: s.damping,
  };
}

export function isSpringSettled(s: Spring): boolean {
  const rem = s.value - s.target;
  const absRem = rem < 0 ? -rem : rem;
  const absVel = s.velocity < 0 ? -s.velocity : s.velocity;
  return absRem < 0.05 && absVel < 0.05;
}

export function makeTween(initial: number, duration: number): Tween {
  return {
    value: initial,
    from: initial,
    to: initial,
    elapsed: duration,
    duration: duration,
  };
}

export function startTween(t: Tween, from: number, to: number, duration: number): Tween {
  return {
    value: from,
    from: from,
    to: to,
    elapsed: 0,
    duration: duration,
  };
}

export function stepTween(t: Tween, dt: number): Tween {
  const rawElapsed = t.elapsed + dt;
  const clamped = rawElapsed >= t.duration ? t.duration : rawElapsed;
  const u = t.duration > 0 ? clamped / t.duration : 1;
  const inv = 1 - u;
  const eased = 1 - inv * inv * inv;
  return {
    value: t.from + (t.to - t.from) * eased,
    from: t.from,
    to: t.to,
    elapsed: clamped,
    duration: t.duration,
  };
}
