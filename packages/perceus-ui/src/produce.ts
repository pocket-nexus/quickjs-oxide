// Immer-inspired compile-time immutable update helper (`produce`).
//
// When bundled with `perceus-ui/compiler/compile.mjs`, calls of the form:
//   `produce(s, (d) => { d.hud.bri = v; d.windows[k].x = nx; })`
// are statically lowered at compile time into pure Perceus-optimal nested spreads
// and `.with(k, ...)` expressions (`0` runtime Proxy overhead, `100%` in-place reuse!).
//
// When executed directly in an uncompiled Node/TS test runner, this function provides
// a clean copy-on-write fallback preserving identical immutable semantics.

function cloneShallow<T>(val: T): T {
  if (Array.isArray(val)) {
    return val.slice() as unknown as T;
  }
  if (val !== null && typeof val === "object") {
    return Object.assign({}, val);
  }
  return val;
}

function makeDraftProxy<T extends object>(base: T): { proxy: T; finalize: () => T } {
  let copy: Record<string | symbol, unknown> | unknown[] | null = null;
  const childDrafts = new Map<string | symbol, { proxy: object; finalize: () => object }>();

  function ensureCopy(): Record<string | symbol, unknown> | unknown[] {
    if (copy === null) {
      copy = cloneShallow(base) as unknown as Record<string | symbol, unknown> | unknown[];
    }
    return copy;
  }

  const proxy = new Proxy(base, {
    get(target, prop): unknown {
      const existing = childDrafts.get(prop);
      if (existing !== undefined) {
        return existing.proxy;
      }
      const src = (copy !== null ? copy : target) as Record<string | symbol, unknown>;
      const val = src[prop];
      if (val !== null && typeof val === "object") {
        const sub = makeDraftProxy(val as object);
        childDrafts.set(prop, sub);
        return sub.proxy;
      }
      return val;
    },
    set(_target, prop, value): boolean {
      const dst = ensureCopy() as Record<string | symbol, unknown>;
      childDrafts.delete(prop);
      dst[prop] = value;
      return true;
    },
  });

  function finalize(): T {
    childDrafts.forEach((sub, key) => {
      const nextChild = sub.finalize();
      const curSrc = (copy !== null ? copy : base) as Record<string | symbol, unknown>;
      if (nextChild !== curSrc[key]) {
        const dst = ensureCopy() as Record<string | symbol, unknown>;
        dst[key] = nextChild;
      }
    });
    return copy !== null ? (copy as unknown as T) : base;
  }

  return { proxy, finalize };
}

export function produce<S>(state: S, recipe: (draft: S) => void): S {
  if (state === null || typeof state !== "object") {
    return state;
  }
  const root = makeDraftProxy(state as unknown as object);
  recipe(root.proxy as unknown as S);
  return root.finalize() as unknown as S;
}
