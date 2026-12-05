// EffectUI-inspired zero-allocation Effect Outbox (`EffectQueue`).
// Pure FBIP reducers (`(state: S) => S`) stay 100% free of host object/closure allocations
// by pushing integer/scalar/string effect commands into preallocated typed arrays, flushed
// once per frame after the borrowed view commit.

const EFFECT_CAP: number = 64;

const EFF_KIND = new Int32Array(EFFECT_CAP);
const EFF_A = new Float64Array(EFFECT_CAP);
const EFF_B = new Float64Array(EFFECT_CAP);
const EFF_TEXT: string[] = new Array(EFFECT_CAP);
let effCount: number = 0;

for (let i = 0; i < EFFECT_CAP; i = i + 1) {
  EFF_TEXT[i] = "";
}

export function resetEffects(): void {
  effCount = 0;
}

export function pendingEffectCount(): number {
  return effCount;
}

export function emitEffect(kind: number, a: number = 0, b: number = 0): void {
  if (effCount >= EFFECT_CAP) {
    return;
  }
  EFF_KIND[effCount] = kind | 0;
  EFF_A[effCount] = a;
  EFF_B[effCount] = b;
  EFF_TEXT[effCount] = "";
  effCount = effCount + 1;
}

export function emitTextEffect(kind: number, text: string, a: number = 0): void {
  if (effCount >= EFFECT_CAP) {
    return;
  }
  EFF_KIND[effCount] = kind | 0;
  EFF_A[effCount] = a;
  EFF_B[effCount] = 0;
  EFF_TEXT[effCount] = text;
  effCount = effCount + 1;
}

export function drainEffects(
  handler: (kind: number, a: number, b: number, text: string) => void
): number {
  const n = effCount;
  effCount = 0;
  for (let i = 0; i < n; i = i + 1) {
    const txt = EFF_TEXT[i];
    EFF_TEXT[i] = "";
    handler(EFF_KIND[i], EFF_A[i], EFF_B[i], txt);
  }
  return n;
}
