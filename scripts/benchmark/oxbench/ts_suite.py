"""Orthogonal TypeScript vs type-erased JavaScript benchmark suite (`ts-suite`).

Every workload is authored in erasable TypeScript (`--edition ts`) paired with
its exact 1:1 type-erased JavaScript baseline (`--edition js`):

- Both editions use identical lexical scalar constants (`const MASK = ...`) and
  identical ES2022 class field declarations/initializers. Neither edition uses
  `const enum` vs runtime-object asymmetry, external bundler constant folding,
  or synthetic `Math.fround` handicaps.
- Both editions run unmodified on `node` (Node 23.6+ native type stripping for
  `.ts` and standard JS for `.js`) as well as `qjs`, producing identical
  deterministic checksum lines.

Workloads are partitioned into four orthogonal groups (`--group`):

1. `zero-tax` (`ts-zero-*`, 7 cases): Compute, OOP, string/RegExp, and
   `Float64Array` workloads where untyped JS already achieves inline-cache and
   flat Perceus reuse. Measures the pure cost of running `.ts` directly: `.ts`
   should not regress past `1.02x` instructions vs stripped `.js`.
2. `structural` (`ts-struct-*`, 4 cases): Workloads where TypeScript `interface`
   schemas unlock `PackedSlab` memory density, nested immutable state-tree
   Perceus reuse (`TREE_PARAM0` / `TREE_BORROW`), `ReuseArrayWith`, or SROA
   that untyped JS static analysis cannot prove.
3. `polymorphic` (`ts-poly-*`, 4 cases): Guardrail workloads where a single
   `interface` meets mixed `class` + literal receivers, structural width
   subtypes, nullable recursive tree links (`T | null`), or shared (`rc > 1`)
   copy-on-write escapes. Ensures type hints never cause deopt cliffs below JS.
4. `f32` (`ts-f32-*`, 3 cases): Opt-in `--features f32` single-precision
   `Float32Array` + `: f32` register kernels, excluded from `--group all` (15
   cases) and included via `--group f32` or `--group all-f32` (18 cases).
"""

from __future__ import annotations

import argparse
import json
import math
import shutil
import statistics
import subprocess
from dataclasses import dataclass
from pathlib import Path

from .common import digest

MARKER = "__oxide_ts_suite_complete__"
PRELUDE = 'if (typeof print === "undefined") globalThis.print = (...a) => console.log(...a);\n'

GROUP_ORDER = ("zero-tax", "structural", "polymorphic", "f32")
GROUP_CHOICES = ("all", "zero-tax", "structural", "polymorphic", "f32", "all-f32")
PREFIX_TO_GROUP = {
    "ts-zero": "zero-tax",
    "ts-struct": "structural",
    "ts-poly": "polymorphic",
    "ts-f32": "f32",
}


@dataclass(frozen=True)
class TsCase:
    group: str
    prefix: str
    item: str
    entry_fn: str
    full_runs: int
    smoke_runs: int
    full_expected: str
    smoke_expected: str
    ts_body: str
    js_body: str

    @property
    def case_name(self) -> str:
        return f"{self.prefix}-{self.item}"


def _build_zero_tax_cases() -> list[TsCase]:
    return [
        # 1. richards: OS packet & task-control-block scheduler
        TsCase(
            group="zero-tax",
            prefix="ts-zero",
            item="richards",
            entry_fn="runRichards",
            full_runs=260_000,
            smoke_runs=64,
            full_expected="260000:173334:86666:18243041",
            smoke_expected="64:43:21:4296",
            ts_body="""
const TASK_IDLE: number = 0;
const TASK_WORKER: number = 1;
const TASK_HANDLER_A: number = 2;
const TASK_HANDLER_B: number = 3;
const TASK_DEVICE_A: number = 4;
const TASK_DEVICE_B: number = 5;

const FLAG_RUNNING: number = 1;
const FLAG_WAITING: number = 2;
const FLAG_PACKET: number = 4;
const FLAG_HELD: number = 8;

interface SchedState {
    ticks: number;
    dispatched: number;
    held: number;
    checksum: number;
}

class TaskSlot {
    readonly id: number;
    flags: number;
    datum: number;
    constructor(id: number, initFlags: number) {
        this.id = id;
        this.flags = initFlags;
        this.datum = id * 17 + 3;
    }
    toggle(mask: number, payload: number): number {
        this.flags = (this.flags ^ mask) & 15;
        this.datum = (this.datum * 31 + payload + this.id) & 0x3fffff;
        return this.datum;
    }
}

function stepScheduler(s: SchedState, slotDatum: number, mode: number): SchedState {
    const isHold: number = (mode & FLAG_HELD) !== 0 ? 1 : 0;
    return {
        ticks: s.ticks + 1,
        dispatched: s.dispatched + (1 - isHold),
        held: s.held + isHold,
        checksum: (s.checksum + slotDatum + mode) & 0x7fffffff,
    };
}

function runRichards(totalTicks: number): string {
    const slots: TaskSlot[] = [
        new TaskSlot(TASK_IDLE, FLAG_RUNNING),
        new TaskSlot(TASK_WORKER, FLAG_PACKET | FLAG_WAITING),
        new TaskSlot(TASK_HANDLER_A, FLAG_WAITING),
        new TaskSlot(TASK_HANDLER_B, FLAG_WAITING),
        new TaskSlot(TASK_DEVICE_A, FLAG_HELD),
        new TaskSlot(TASK_DEVICE_B, FLAG_PACKET),
    ];
    let state: SchedState = { ticks: 0, dispatched: 0, held: 0, checksum: 19 };
    for (let i: number = 0; i < totalTicks; i = i + 1) {
        const idx: number = i % 6;
        const slot: TaskSlot = slots[idx]!;
        const mode: number = (i % 3 === 2)
            ? (FLAG_HELD | FLAG_WAITING)
            : (FLAG_RUNNING | FLAG_PACKET);
        const datum: number = slot.toggle(mode, i & 255);
        state = stepScheduler(state, datum & 127, mode);
    }
    return state.ticks + ":" + state.dispatched + ":" + state.held + ":" + state.checksum;
}
""",
            js_body="""
const TASK_IDLE = 0;
const TASK_WORKER = 1;
const TASK_HANDLER_A = 2;
const TASK_HANDLER_B = 3;
const TASK_DEVICE_A = 4;
const TASK_DEVICE_B = 5;

const FLAG_RUNNING = 1;
const FLAG_WAITING = 2;
const FLAG_PACKET = 4;
const FLAG_HELD = 8;

class TaskSlot {
    id;
    flags;
    datum;
    constructor(id, initFlags) {
        this.id = id;
        this.flags = initFlags;
        this.datum = id * 17 + 3;
    }
    toggle(mask, payload) {
        this.flags = (this.flags ^ mask) & 15;
        this.datum = (this.datum * 31 + payload + this.id) & 0x3fffff;
        return this.datum;
    }
}

function stepScheduler(s, slotDatum, mode) {
    const isHold = (mode & FLAG_HELD) !== 0 ? 1 : 0;
    return {
        ticks: s.ticks + 1,
        dispatched: s.dispatched + (1 - isHold),
        held: s.held + isHold,
        checksum: (s.checksum + slotDatum + mode) & 0x7fffffff,
    };
}

function runRichards(totalTicks) {
    const slots = [
        new TaskSlot(TASK_IDLE, FLAG_RUNNING),
        new TaskSlot(TASK_WORKER, FLAG_PACKET | FLAG_WAITING),
        new TaskSlot(TASK_HANDLER_A, FLAG_WAITING),
        new TaskSlot(TASK_HANDLER_B, FLAG_WAITING),
        new TaskSlot(TASK_DEVICE_A, FLAG_HELD),
        new TaskSlot(TASK_DEVICE_B, FLAG_PACKET),
    ];
    let state = { ticks: 0, dispatched: 0, held: 0, checksum: 19 };
    for (let i = 0; i < totalTicks; i = i + 1) {
        const idx = i % 6;
        const slot = slots[idx];
        const mode = (i % 3 === 2)
            ? (FLAG_HELD | FLAG_WAITING)
            : (FLAG_RUNNING | FLAG_PACKET);
        const datum = slot.toggle(mode, i & 255);
        state = stepScheduler(state, datum & 127, mode);
    }
    return state.ticks + ":" + state.dispatched + ":" + state.held + ":" + state.checksum;
}
""",
        ),
        # 2. deltablue: incremental scale/offset constraint planner & propagation
        TsCase(
            group="zero-tax",
            prefix="ts-zero",
            item="deltablue",
            entry_fn="runDeltaBlue",
            full_runs=4_500,
            smoke_runs=4,
            full_expected="4500:288000:81411986",
            smoke_expected="4:256:117955210",
            ts_body="""
const STRENGTH_REQUIRED: number = 0;
const STRENGTH_STRONG: number = 1;
const STRENGTH_PREFERRED: number = 2;
const STRENGTH_WEAKEST: number = 5;

interface PlanState {
    solved: number;
    propagated: number;
    value: number;
    digest: number;
}

class ConstraintEdge {
    readonly scale: number;
    readonly offset: number;
    readonly strength: number;
    constructor(scale: number, offset: number, strength: number) {
        this.scale = scale;
        this.offset = offset;
        this.strength = strength;
    }
}

function beginPlan(p: PlanState, iter: number): PlanState {
    return {
        solved: p.solved + 1,
        propagated: p.propagated,
        value: (iter * 13 + 7) & 0xfff,
        digest: p.digest,
    };
}

function propagateStep(p: PlanState, scale: number, offset: number, strength: number): PlanState {
    const nextVal: number = (p.value * scale + offset + strength) & 0xfffff;
    return {
        solved: p.solved,
        propagated: p.propagated + 1,
        value: nextVal,
        digest: (p.digest + nextVal ^ (strength << 3)) & 0x7fffffff,
    };
}

function buildChain(): ConstraintEdge[] {
    const chain: ConstraintEdge[] = [];
    for (let k: number = 0; k < 64; k = k + 1) {
        const st: number = (k % 4 === 0)
            ? STRENGTH_REQUIRED
            : (k % 3 === 0 ? STRENGTH_STRONG : STRENGTH_PREFERRED);
        chain.push(new ConstraintEdge((k & 3) + 1, k * 7 + 5, st));
    }
    return chain;
}

function runDeltaBlue(plans: number): string {
    const chain: ConstraintEdge[] = buildChain();
    let state: PlanState = { solved: 0, propagated: 0, value: 11, digest: 0 };
    for (let iter: number = 0; iter < plans; iter = iter + 1) {
        state = beginPlan(state, iter);
        for (let c: number = 0; c < 64; c = c + 1) {
            const edge: ConstraintEdge = chain[c]!;
            if (edge.strength < STRENGTH_WEAKEST) {
                state = propagateStep(state, edge.scale, edge.offset, edge.strength);
            }
        }
    }
    return state.solved + ":" + state.propagated + ":" + state.digest;
}
""",
            js_body="""
const STRENGTH_REQUIRED = 0;
const STRENGTH_STRONG = 1;
const STRENGTH_PREFERRED = 2;
const STRENGTH_WEAKEST = 5;

class ConstraintEdge {
    scale;
    offset;
    strength;
    constructor(scale, offset, strength) {
        this.scale = scale;
        this.offset = offset;
        this.strength = strength;
    }
}

function beginPlan(p, iter) {
    return {
        solved: p.solved + 1,
        propagated: p.propagated,
        value: (iter * 13 + 7) & 0xfff,
        digest: p.digest,
    };
}

function propagateStep(p, scale, offset, strength) {
    const nextVal = (p.value * scale + offset + strength) & 0xfffff;
    return {
        solved: p.solved,
        propagated: p.propagated + 1,
        value: nextVal,
        digest: (p.digest + nextVal ^ (strength << 3)) & 0x7fffffff,
    };
}

function buildChain() {
    const chain = [];
    for (let k = 0; k < 64; k = k + 1) {
        const st = (k % 4 === 0)
            ? STRENGTH_REQUIRED
            : (k % 3 === 0 ? STRENGTH_STRONG : STRENGTH_PREFERRED);
        chain.push(new ConstraintEdge((k & 3) + 1, k * 7 + 5, st));
    }
    return chain;
}

function runDeltaBlue(plans) {
    const chain = buildChain();
    let state = { solved: 0, propagated: 0, value: 11, digest: 0 };
    for (let iter = 0; iter < plans; iter = iter + 1) {
        state = beginPlan(state, iter);
        for (let c = 0; c < 64; c = c + 1) {
            const edge = chain[c];
            if (edge.strength < STRENGTH_WEAKEST) {
                state = propagateStep(state, edge.scale, edge.offset, edge.strength);
            }
        }
    }
    return state.solved + ":" + state.propagated + ":" + state.digest;
}
""",
        ),
        # 3. crypto: reversible ARX/Feistel 128-bit block cipher + MAC verification
        TsCase(
            group="zero-tax",
            prefix="ts-zero",
            item="crypto",
            entry_fn="runCrypto",
            full_runs=22_000,
            smoke_runs=16,
            full_expected="22000:true:1071468499",
            smoke_expected="16:true:978736866",
            ts_body="""
const CIPHER_ROUNDS: number = 12;
const CIPHER_DELTA: number = 1640531527;
const CIPHER_MASK: number = 1073741823;
const CIPHER_KEY0: number = 314159265;
const CIPHER_KEY1: number = 271828182;

interface Block4 {
    a: number;
    b: number;
    c: number;
    d: number;
}

function encRound(blk: Block4, sum: number, k0: number): Block4 {
    const na: number = (blk.a + (((blk.b << 4) ^ (blk.b >> 5)) + blk.b ^ (sum + k0))) & CIPHER_MASK;
    const nb: number = (blk.b + (((na << 4) ^ (na >> 5)) + na ^ (sum + CIPHER_KEY1))) & CIPHER_MASK;
    return {
        a: na,
        b: nb,
        c: (blk.c ^ na) & CIPHER_MASK,
        d: (blk.d + nb) & CIPHER_MASK,
    };
}

function decRound(blk: Block4, sum: number, k0: number): Block4 {
    const pb: number = (blk.b - (((blk.a << 4) ^ (blk.a >> 5)) + blk.a ^ (sum + CIPHER_KEY1))) & CIPHER_MASK;
    const pa: number = (blk.a - (((pb << 4) ^ (pb >> 5)) + pb ^ (sum + k0))) & CIPHER_MASK;
    return {
        a: pa,
        b: pb,
        c: (blk.c ^ blk.a) & CIPHER_MASK,
        d: (blk.d - blk.b) & CIPHER_MASK,
    };
}

function runCrypto(blocks: number): string {
    let mac: number = 0;
    let verified: boolean = true;
    for (let i: number = 0; i < blocks; i = i + 1) {
        const origA: number = (i * 131 + 17) & CIPHER_MASK;
        const origB: number = (i * 977 + 29) & CIPHER_MASK;
        let blk: Block4 = { a: origA, b: origB, c: i & 0xffff, d: (i * 7) & 0xffff };
        let sum: number = 0;
        for (let r: number = 0; r < CIPHER_ROUNDS; r = r + 1) {
            sum = (sum + CIPHER_DELTA) & CIPHER_MASK;
            blk = encRound(blk, sum, CIPHER_KEY0);
        }
        mac = (mac + blk.a ^ blk.d) & CIPHER_MASK;
        for (let r: number = CIPHER_ROUNDS; r > 0; r = r - 1) {
            blk = decRound(blk, sum, CIPHER_KEY0);
            sum = (sum - CIPHER_DELTA) & CIPHER_MASK;
        }
        if (blk.a !== origA || blk.b !== origB) {
            verified = false;
        }
    }
    return blocks + ":" + verified + ":" + mac;
}
""",
            js_body="""
const CIPHER_ROUNDS = 12;
const CIPHER_DELTA = 1640531527;
const CIPHER_MASK = 1073741823;
const CIPHER_KEY0 = 314159265;
const CIPHER_KEY1 = 271828182;

function encRound(blk, sum, k0) {
    const na = (blk.a + (((blk.b << 4) ^ (blk.b >> 5)) + blk.b ^ (sum + k0))) & CIPHER_MASK;
    const nb = (blk.b + (((na << 4) ^ (na >> 5)) + na ^ (sum + CIPHER_KEY1))) & CIPHER_MASK;
    return {
        a: na,
        b: nb,
        c: (blk.c ^ na) & CIPHER_MASK,
        d: (blk.d + nb) & CIPHER_MASK,
    };
}

function decRound(blk, sum, k0) {
    const pb = (blk.b - (((blk.a << 4) ^ (blk.a >> 5)) + blk.a ^ (sum + CIPHER_KEY1))) & CIPHER_MASK;
    const pa = (blk.a - (((pb << 4) ^ (pb >> 5)) + pb ^ (sum + k0))) & CIPHER_MASK;
    return {
        a: pa,
        b: pb,
        c: (blk.c ^ blk.a) & CIPHER_MASK,
        d: (blk.d - blk.b) & CIPHER_MASK,
    };
}

function runCrypto(blocks) {
    let mac = 0;
    let verified = true;
    for (let i = 0; i < blocks; i = i + 1) {
        const origA = (i * 131 + 17) & CIPHER_MASK;
        const origB = (i * 977 + 29) & CIPHER_MASK;
        let blk = { a: origA, b: origB, c: i & 0xffff, d: (i * 7) & 0xffff };
        let sum = 0;
        for (let r = 0; r < CIPHER_ROUNDS; r = r + 1) {
            sum = (sum + CIPHER_DELTA) & CIPHER_MASK;
            blk = encRound(blk, sum, CIPHER_KEY0);
        }
        mac = (mac + blk.a ^ blk.d) & CIPHER_MASK;
        for (let r = CIPHER_ROUNDS; r > 0; r = r - 1) {
            blk = decRound(blk, sum, CIPHER_KEY0);
            sum = (sum - CIPHER_DELTA) & CIPHER_MASK;
        }
        if (blk.a !== origA || blk.b !== origB) {
            verified = false;
        }
    }
    return blocks + ":" + verified + ":" + mac;
}
""",
        ),
        # 4. raytrace: 3D sphere raytracer with Lambertian + mirror bounce accumulation
        TsCase(
            group="zero-tax",
            prefix="ts-zero",
            item="raytrace",
            entry_fn="runRayTrace",
            full_runs=45,
            smoke_runs=1,
            full_expected="45:184320:2105046",
            smoke_expected="1:4096:46901",
            ts_body="""
const MAT_MATTE: number = 1;
const MAT_GLOSS: number = 2;
const MAT_MIRROR: number = 3;

interface Vec3 {
    x: number;
    y: number;
    z: number;
}

class Sphere {
    readonly cx: number;
    readonly cy: number;
    readonly cz: number;
    readonly r2: number;
    readonly mat: number;
    constructor(cx: number, cy: number, cz: number, r2: number, mat: number) {
        this.cx = cx;
        this.cy = cy;
        this.cz = cz;
        this.r2 = r2;
        this.mat = mat;
    }
}

function accumulateRadiance(acc: Vec3, diff: number, weight: number): Vec3 {
    return {
        x: acc.x + diff * 0.9,
        y: acc.y + diff * 0.7 + weight * 0.1,
        z: acc.z + diff * 0.5 + weight * 0.2,
    };
}

function runRayTrace(frames: number): string {
    const scene: Sphere[] = [
        new Sphere(0.0, 0.0, 4.0, 1.0, MAT_MIRROR),
        new Sphere(-1.4, 0.4, 5.0, 0.81, MAT_GLOSS),
        new Sphere(1.3, -0.5, 4.5, 0.64, MAT_MATTE),
    ];
    let pixels: number = 0;
    let lumaSum: number = 0;
    for (let f: number = 0; f < frames; f = f + 1) {
        const shift: number = (f % 5) * 0.02;
        for (let py: number = 0; py < 64; py = py + 1) {
            const dy: number = (py - 32.0) * 0.025;
            for (let px: number = 0; px < 64; px = px + 1) {
                const dx: number = (px - 32.0) * 0.025 + shift;
                const invLen: number = 1.0 / Math.sqrt(dx * dx + dy * dy + 1.0);
                const rdx: number = dx * invLen;
                const rdy: number = dy * invLen;
                const rdz: number = invLen;
                let color: Vec3 = { x: 0.05, y: 0.08, z: 0.12 };
                for (let s: number = 0; s < 3; s = s + 1) {
                    const sp: Sphere = scene[s]!;
                    const b: number = sp.cx * rdx + sp.cy * rdy + sp.cz * rdz;
                    const c: number = sp.cx * sp.cx + sp.cy * sp.cy + sp.cz * sp.cz - sp.r2;
                    const disc: number = b * b - c;
                    if (disc > 0.0) {
                        const t: number = b - Math.sqrt(disc);
                        if (t > 0.1) {
                            const hx: number = rdx * t - sp.cx;
                            const hy: number = rdy * t - sp.cy;
                            const hz: number = rdz * t - sp.cz;
                            const w: number = sp.mat === MAT_MIRROR ? 0.8 : 0.5;
                            const ldot: number = hx * 0.577 + hy * 0.577 - hz * 0.577;
                            const diff: number = ldot > 0 ? ldot * w : 0.05 * w;
                            color = accumulateRadiance(color, diff, w);
                        }
                    }
                }
                pixels = pixels + 1;
                lumaSum = lumaSum + ((color.x * 50 + color.y * 30 + color.z * 20) | 0);
            }
        }
    }
    return frames + ":" + pixels + ":" + lumaSum;
}
""",
            js_body="""
const MAT_MATTE = 1;
const MAT_GLOSS = 2;
const MAT_MIRROR = 3;

class Sphere {
    cx;
    cy;
    cz;
    r2;
    mat;
    constructor(cx, cy, cz, r2, mat) {
        this.cx = cx;
        this.cy = cy;
        this.cz = cz;
        this.r2 = r2;
        this.mat = mat;
    }
}

function accumulateRadiance(acc, diff, weight) {
    return {
        x: acc.x + diff * 0.9,
        y: acc.y + diff * 0.7 + weight * 0.1,
        z: acc.z + diff * 0.5 + weight * 0.2,
    };
}

function runRayTrace(frames) {
    const scene = [
        new Sphere(0.0, 0.0, 4.0, 1.0, MAT_MIRROR),
        new Sphere(-1.4, 0.4, 5.0, 0.81, MAT_GLOSS),
        new Sphere(1.3, -0.5, 4.5, 0.64, MAT_MATTE),
    ];
    let pixels = 0;
    let lumaSum = 0;
    for (let f = 0; f < frames; f = f + 1) {
        const shift = (f % 5) * 0.02;
        for (let py = 0; py < 64; py = py + 1) {
            const dy = (py - 32.0) * 0.025;
            for (let px = 0; px < 64; px = px + 1) {
                const dx = (px - 32.0) * 0.025 + shift;
                const invLen = 1.0 / Math.sqrt(dx * dx + dy * dy + 1.0);
                const rdx = dx * invLen;
                const rdy = dy * invLen;
                const rdz = invLen;
                let color = { x: 0.05, y: 0.08, z: 0.12 };
                for (let s = 0; s < 3; s = s + 1) {
                    const sp = scene[s];
                    const b = sp.cx * rdx + sp.cy * rdy + sp.cz * rdz;
                    const c = sp.cx * sp.cx + sp.cy * sp.cy + sp.cz * sp.cz - sp.r2;
                    const disc = b * b - c;
                    if (disc > 0.0) {
                        const t = b - Math.sqrt(disc);
                        if (t > 0.1) {
                            const hx = rdx * t - sp.cx;
                            const hy = rdy * t - sp.cy;
                            const hz = rdz * t - sp.cz;
                            const w = sp.mat === MAT_MIRROR ? 0.8 : 0.5;
                            const ldot = hx * 0.577 + hy * 0.577 - hz * 0.577;
                            const diff = ldot > 0 ? ldot * w : 0.05 * w;
                            color = accumulateRadiance(color, diff, w);
                        }
                    }
                }
                pixels = pixels + 1;
                lumaSum = lumaSum + ((color.x * 50 + color.y * 30 + color.z * 20) | 0);
            }
        }
    }
    return frames + ":" + pixels + ":" + lumaSum;
}
""",
        ),
        # 5. earley-boyer: symbolic term rewriting & chart state transitions
        TsCase(
            group="zero-tax",
            prefix="ts-zero",
            item="earley-boyer",
            entry_fn="runEarleyBoyer",
            full_runs=6_500,
            smoke_runs=8,
            full_expected="6500:208000:1576932362",
            smoke_expected="8:256:20342020",
            ts_body="""
const TERM_NOT: number = 1;
const TERM_IMPLIES: number = 2;
const TERM_IF: number = 3;

interface RewriteState {
    op: number;
    left: number;
    right: number;
    rewrites: number;
}

function stepRewrite(term: RewriteState, env: number): RewriteState {
    const nextOp: number = (term.op + 1) & 3;
    const nl: number = (term.left * 33 + env + term.op) & 0x3ffff;
    const nr: number = (term.right ^ nl ^ (env << 2)) & 0x3ffff;
    return {
        op: nextOp,
        left: nr,
        right: nl,
        rewrites: term.rewrites + 1,
    };
}

function runEarleyBoyer(passes: number): string {
    let totalRewrites: number = 0;
    let forestHash: number = 0;
    for (let p: number = 0; p < passes; p = p + 1) {
        let term: RewriteState = {
            op: TERM_IMPLIES,
            left: p * 19 + 3,
            right: p * 41 + 7,
            rewrites: 0,
        };
        for (let step: number = 0; step < 32; step = step + 1) {
            const bias: number = (step & 1) === 0 ? TERM_IF : TERM_NOT;
            term = stepRewrite(term, step * 5 + bias);
        }
        totalRewrites = totalRewrites + term.rewrites;
        forestHash = (forestHash + term.left + (term.right << 4)) & 0x7fffffff;
    }
    return passes + ":" + totalRewrites + ":" + forestHash;
}
""",
            js_body="""
const TERM_NOT = 1;
const TERM_IMPLIES = 2;
const TERM_IF = 3;

function stepRewrite(term, env) {
    const nextOp = (term.op + 1) & 3;
    const nl = (term.left * 33 + env + term.op) & 0x3ffff;
    const nr = (term.right ^ nl ^ (env << 2)) & 0x3ffff;
    return {
        op: nextOp,
        left: nr,
        right: nl,
        rewrites: term.rewrites + 1,
    };
}

function runEarleyBoyer(passes) {
    let totalRewrites = 0;
    let forestHash = 0;
    for (let p = 0; p < passes; p = p + 1) {
        let term = {
            op: TERM_IMPLIES,
            left: p * 19 + 3,
            right: p * 41 + 7,
            rewrites: 0,
        };
        for (let step = 0; step < 32; step = step + 1) {
            const bias = (step & 1) === 0 ? TERM_IF : TERM_NOT;
            term = stepRewrite(term, step * 5 + bias);
        }
        totalRewrites = totalRewrites + term.rewrites;
        forestHash = (forestHash + term.left + (term.right << 4)) & 0x7fffffff;
    }
    return passes + ":" + totalRewrites + ":" + forestHash;
}
""",
        ),
        # 6. regexp: structured HTTP access-log, URI & email RegExp scanner
        TsCase(
            group="zero-tax",
            prefix="ts-zero",
            item="regexp",
            entry_fn="runRegExpSuite",
            full_runs=14_000,
            smoke_runs=10,
            full_expected="14000:56000:42000:3752000",
            smoke_expected="10:40:30:2680",
            ts_body=r"""
const MATCH_IP: number = 1;
const MATCH_URL: number = 2;
const MATCH_EMAIL: number = 3;

interface ScanTally {
    ips: number;
    urls: number;
    emails: number;
    spanChars: number;
}

function bumpTally(t: ScanTally, kind: number, width: number): ScanTally {
    const dIp: number = kind === MATCH_IP ? 1 : 0;
    const dUrl: number = kind === MATCH_URL ? 1 : 0;
    const dMail: number = kind === MATCH_EMAIL ? 1 : 0;
    return {
        ips: t.ips + dIp,
        urls: t.urls + dUrl,
        emails: t.emails + dMail,
        spanChars: t.spanChars + width,
    };
}

function runRegExpSuite(batches: number): string {
    const ipRe: RegExp = /(\d{1,3}(?:\.\d{1,3}){3})/;
    const urlRe: RegExp = /https?:\/\/([a-z0-9.-]+)(\/[a-z0-9_\/-]*)?(?:\?([a-z0-9=&_-]+))?/i;
    const mailRe: RegExp = /([a-z0-9._+-]+)@([a-z0-9.-]+\.[a-z]{2,})/i;
    const lines: string[] = [
        "192.168.10.42 GET https://api.oxide.dev/v2/items?limit=20&page=3 ops@oxide.dev",
        "10.0.4.19 POST http://edge.internal.local/upload/chunk user.name+tag@sub.example.org",
        "172.16.88.7 GET https://cdn.oxide.dev/assets/app-bundle?rev=904a8 none",
        "127.0.0.1 HEAD https://status.oxide.dev/healthz admin@localhost.io",
    ];
    let tally: ScanTally = { ips: 0, urls: 0, emails: 0, spanChars: 0 };
    for (let b: number = 0; b < batches; b = b + 1) {
        for (let i: number = 0; i < 4; i = i + 1) {
            const line: string = lines[i]!;
            const mIp = ipRe.exec(line);
            if (mIp !== null) {
                tally = bumpTally(tally, MATCH_IP, mIp[0]!.length);
            }
            const mUrl = urlRe.exec(line);
            if (mUrl !== null) {
                tally = bumpTally(tally, MATCH_URL, mUrl[0]!.length);
            }
            const mMail = mailRe.exec(line);
            if (mMail !== null) {
                tally = bumpTally(tally, MATCH_EMAIL, mMail[0]!.length);
            }
        }
    }
    return batches + ":" + tally.ips + ":" + tally.emails + ":" + tally.spanChars;
}
""",
            js_body=r"""
const MATCH_IP = 1;
const MATCH_URL = 2;
const MATCH_EMAIL = 3;

function bumpTally(t, kind, width) {
    const dIp = kind === MATCH_IP ? 1 : 0;
    const dUrl = kind === MATCH_URL ? 1 : 0;
    const dMail = kind === MATCH_EMAIL ? 1 : 0;
    return {
        ips: t.ips + dIp,
        urls: t.urls + dUrl,
        emails: t.emails + dMail,
        spanChars: t.spanChars + width,
    };
}

function runRegExpSuite(batches) {
    const ipRe = /(\d{1,3}(?:\.\d{1,3}){3})/;
    const urlRe = /https?:\/\/([a-z0-9.-]+)(\/[a-z0-9_\/-]*)?(?:\?([a-z0-9=&_-]+))?/i;
    const mailRe = /([a-z0-9._+-]+)@([a-z0-9.-]+\.[a-z]{2,})/i;
    const lines = [
        "192.168.10.42 GET https://api.oxide.dev/v2/items?limit=20&page=3 ops@oxide.dev",
        "10.0.4.19 POST http://edge.internal.local/upload/chunk user.name+tag@sub.example.org",
        "172.16.88.7 GET https://cdn.oxide.dev/assets/app-bundle?rev=904a8 none",
        "127.0.0.1 HEAD https://status.oxide.dev/healthz admin@localhost.io",
    ];
    let tally = { ips: 0, urls: 0, emails: 0, spanChars: 0 };
    for (let b = 0; b < batches; b = b + 1) {
        for (let i = 0; i < 4; i = i + 1) {
            const line = lines[i];
            const mIp = ipRe.exec(line);
            if (mIp !== null) {
                tally = bumpTally(tally, MATCH_IP, mIp[0].length);
            }
            const mUrl = urlRe.exec(line);
            if (mUrl !== null) {
                tally = bumpTally(tally, MATCH_URL, mUrl[0].length);
            }
            const mMail = mailRe.exec(line);
            if (mMail !== null) {
                tally = bumpTally(tally, MATCH_EMAIL, mMail[0].length);
            }
        }
    }
    return batches + ":" + tally.ips + ":" + tally.emails + ":" + tally.spanChars;
}
""",
        ),
        # 7. navier-stokes: 2D incompressible fluid solver + FluxProbe reduction
        TsCase(
            group="zero-tax",
            prefix="ts-zero",
            item="navier-stokes",
            entry_fn="runNavierStokes",
            full_runs=90,
            smoke_runs=2,
            full_expected="90:51840:29881",
            smoke_expected="2:1152:488",
            ts_body="""
const GRID_N: number = 24;
const GRID_STRIDE: number = 26;
const GRID_SIZE: number = 676;
const GRID_RELAX: number = 6;

interface FluxProbe {
    samples: number;
    ke: number;
    mass: number;
    vort: number;
}

function integrateProbe(p: FluxProbe, u: number, v: number, d: number): FluxProbe {
    return {
        samples: p.samples + 1,
        ke: p.ke + (u * u + v * v),
        mass: p.mass + d,
        vort: p.vort + (u - v),
    };
}

function diffuse(x: Float64Array, x0: Float64Array, a: number): void {
    const c: number = 1.0 / (1.0 + 4.0 * a);
    for (let k: number = 0; k < GRID_RELAX; k = k + 1) {
        for (let j: number = 1; j <= GRID_N; j = j + 1) {
            const row: number = j * GRID_STRIDE;
            for (let i: number = 1; i <= GRID_N; i = i + 1) {
                const idx: number = row + i;
                x[idx] = (x0[idx]! + a * (
                    x[idx - 1]! + x[idx + 1]! +
                    x[idx - GRID_STRIDE]! + x[idx + GRID_STRIDE]!
                )) * c;
            }
        }
    }
}

function runNavierStokes(steps: number): string {
    const u: Float64Array = new Float64Array(GRID_SIZE);
    const v: Float64Array = new Float64Array(GRID_SIZE);
    const u0: Float64Array = new Float64Array(GRID_SIZE);
    const v0: Float64Array = new Float64Array(GRID_SIZE);
    const dens: Float64Array = new Float64Array(GRID_SIZE);
    const dens0: Float64Array = new Float64Array(GRID_SIZE);

    let probe: FluxProbe = { samples: 0, ke: 0.0, mass: 0.0, vort: 0.0 };
    for (let s: number = 0; s < steps; s = s + 1) {
        const emitter: number = 12 * GRID_STRIDE + 12;
        dens0[emitter] = 25.0;
        u0[emitter] = 4.5;
        v0[emitter] = -2.25;
        diffuse(u, u0, 0.02);
        diffuse(v, v0, 0.02);
        diffuse(dens, dens0, 0.01);
        for (let j: number = 1; j <= GRID_N; j = j + 1) {
            const row: number = j * GRID_STRIDE;
            for (let i: number = 1; i <= GRID_N; i = i + 1) {
                const idx: number = row + i;
                u0[idx] = u[idx]! * 0.98;
                v0[idx] = v[idx]! * 0.98;
                dens0[idx] = dens[idx]! * 0.99;
                probe = integrateProbe(probe, u[idx]!, v[idx]!, dens[idx]!);
            }
        }
    }
    const metric: number = ((probe.ke * 10.0 + probe.mass) | 0);
    return steps + ":" + probe.samples + ":" + metric;
}
""",
            js_body="""
const GRID_N = 24;
const GRID_STRIDE = 26;
const GRID_SIZE = 676;
const GRID_RELAX = 6;

function integrateProbe(p, u, v, d) {
    return {
        samples: p.samples + 1,
        ke: p.ke + (u * u + v * v),
        mass: p.mass + d,
        vort: p.vort + (u - v),
    };
}

function diffuse(x, x0, a) {
    const c = 1.0 / (1.0 + 4.0 * a);
    for (let k = 0; k < GRID_RELAX; k = k + 1) {
        for (let j = 1; j <= GRID_N; j = j + 1) {
            const row = j * GRID_STRIDE;
            for (let i = 1; i <= GRID_N; i = i + 1) {
                const idx = row + i;
                x[idx] = (x0[idx] + a * (
                    x[idx - 1] + x[idx + 1] +
                    x[idx - GRID_STRIDE] + x[idx + GRID_STRIDE]
                )) * c;
            }
        }
    }
}

function runNavierStokes(steps) {
    const u = new Float64Array(GRID_SIZE);
    const v = new Float64Array(GRID_SIZE);
    const u0 = new Float64Array(GRID_SIZE);
    const v0 = new Float64Array(GRID_SIZE);
    const dens = new Float64Array(GRID_SIZE);
    const dens0 = new Float64Array(GRID_SIZE);

    let probe = { samples: 0, ke: 0.0, mass: 0.0, vort: 0.0 };
    for (let s = 0; s < steps; s = s + 1) {
        const emitter = 12 * GRID_STRIDE + 12;
        dens0[emitter] = 25.0;
        u0[emitter] = 4.5;
        v0[emitter] = -2.25;
        diffuse(u, u0, 0.02);
        diffuse(v, v0, 0.02);
        diffuse(dens, dens0, 0.01);
        for (let j = 1; j <= GRID_N; j = j + 1) {
            const row = j * GRID_STRIDE;
            for (let i = 1; i <= GRID_N; i = i + 1) {
                const idx = row + i;
                u0[idx] = u[idx] * 0.98;
                v0[idx] = v[idx] * 0.98;
                dens0[idx] = dens[idx] * 0.99;
                probe = integrateProbe(probe, u[idx], v[idx], dens[idx]);
            }
        }
    }
    const metric = ((probe.ke * 10.0 + probe.mass) | 0);
    return steps + ":" + probe.samples + ":" + metric;
}
""",
        ),
    ]


def _build_structural_cases() -> list[TsCase]:
    return [
        # 1. packed-cloud: 300k resident Vec3 + 5-field Entity records in arrays
        TsCase(
            group="structural",
            prefix="ts-struct",
            item="packed-cloud",
            entry_fn="runPackedCloud",
            full_runs=150_000,
            smoke_runs=64,
            full_expected="150000:150000:150000:994817696",
            smoke_expected="64:64:64:40320",
            ts_body="""
interface Vec3 {
    x: number;
    y: number;
    z: number;
}

interface Entity {
    id: number;
    x: number;
    y: number;
    active: boolean;
    tag: number;
}

function runPackedCloud(n: number): string {
    const vecs: Vec3[] = [];
    const ents: Entity[] = [];
    for (let i: number = 0; i < n; i = i + 1) {
        vecs.push({ x: i, y: (i * 2) & 0xffff, z: (i * 3) & 0xffff });
        ents.push({ id: i, x: i + 0.5, y: i - 0.5, active: (i & 1) === 0, tag: (i * 7) & 0xfff });
    }
    let sum: number = 0;
    for (let pass: number = 0; pass < 2; pass = pass + 1) {
        for (let i: number = 0; i < n; i = i + 1) {
            const v: Vec3 = vecs[i]!;
            const e: Entity = ents[i]!;
            v.x = v.x + 1;
            sum = (sum + ((v.x + v.y + v.z) | 0) + (e.active ? e.tag : e.id & 0xff)) & 0x7fffffff;
        }
    }
    return n + ":" + vecs.length + ":" + ents.length + ":" + sum;
}
""",
            js_body="""
function runPackedCloud(n) {
    const vecs = [];
    const ents = [];
    for (let i = 0; i < n; i = i + 1) {
        vecs.push({ x: i, y: (i * 2) & 0xffff, z: (i * 3) & 0xffff });
        ents.push({ id: i, x: i + 0.5, y: i - 0.5, active: (i & 1) === 0, tag: (i * 7) & 0xfff });
    }
    let sum = 0;
    for (let pass = 0; pass < 2; pass = pass + 1) {
        for (let i = 0; i < n; i = i + 1) {
            const v = vecs[i];
            const e = ents[i];
            v.x = v.x + 1;
            sum = (sum + ((v.x + v.y + v.z) | 0) + (e.active ? e.tag : e.id & 0xff)) & 0x7fffffff;
        }
    }
    return n + ":" + vecs.length + ":" + ents.length + ":" + sum;
}
""",
        ),
        # 2. nested-state: 250k nested immutable state-tree updates + nested borrows
        TsCase(
            group="structural",
            prefix="ts-struct",
            item="nested-state",
            entry_fn="runNestedState",
            full_runs=250_000,
            smoke_runs=64,
            full_expected="250000:750000:1461711544",
            smoke_expected="64:192:30176",
            ts_body="""
interface UserProfile {
    x: number;
    y: number;
    score: number;
}

interface Viewport {
    zoom: number;
    panX: number;
}

interface AppState {
    tick: number;
    user: UserProfile;
    view: Viewport;
}

function advanceState(state: AppState, step: number): AppState {
    return {
        ...state,
        tick: state.tick + 1,
        user: {
            ...state.user,
            x: (state.user.x + step) & 0xffff,
            score: (state.user.score + 3) & 0x3fffff,
        },
        view: {
            ...state.view,
            panX: (state.view.panX + (step & 7)) & 0xfff,
        },
    };
}

function readSummary(state: AppState): number {
    const u: UserProfile = state.user;
    const v: Viewport = state.view;
    return u.x + u.y + u.score + v.zoom + v.panX;
}

function runNestedState(n: number): string {
    let state: AppState = {
        tick: 0,
        user: { x: 1, y: 2, score: 0 },
        view: { zoom: 4, panX: 0 },
    };
    let total: number = 0;
    for (let i: number = 0; i < n; i = i + 1) {
        state = advanceState(state, (i & 15) + 1);
        total = (total + readSummary(state)) & 0x7fffffff;
    }
    return state.tick + ":" + state.user.score + ":" + total;
}
""",
            js_body="""
function advanceState(state, step) {
    return {
        ...state,
        tick: state.tick + 1,
        user: {
            ...state.user,
            x: (state.user.x + step) & 0xffff,
            score: (state.user.score + 3) & 0x3fffff,
        },
        view: {
            ...state.view,
            panX: (state.view.panX + (step & 7)) & 0xfff,
        },
    };
}

function readSummary(state) {
    const u = state.user;
    const v = state.view;
    return u.x + u.y + u.score + v.zoom + v.panX;
}

function runNestedState(n) {
    let state = {
        tick: 0,
        user: { x: 1, y: 2, score: 0 },
        view: { zoom: 4, panX: 0 },
    };
    let total = 0;
    for (let i = 0; i < n; i = i + 1) {
        state = advanceState(state, (i & 15) + 1);
        total = (total + readSummary(state)) & 0x7fffffff;
    }
    return state.tick + ":" + state.user.score + ":" + total;
}
""",
        ),
        # 3. array-with: immutable table updates via `.with(idx, { ...row })`
        TsCase(
            group="structural",
            prefix="ts-struct",
            item="array-with",
            entry_fn="runArrayWith",
            full_runs=80_000,
            smoke_runs=32,
            full_expected="80000:130010:161589056",
            smoke_expected="32:62:2672",
            ts_body="""
interface RowItem {
    id: number;
    score: number;
    flags: number;
}

interface TableState {
    rev: number;
    rows: RowItem[];
}

function updateRow(state: TableState, idx: number, delta: number): TableState {
    const cur: RowItem = state.rows[idx]!;
    return {
        ...state,
        rev: state.rev + 1,
        rows: state.rows.with(idx, {
            ...cur,
            score: (cur.score + delta) & 0x3fffff,
        }),
    };
}

function readRowDigest(state: TableState, idx: number): number {
    const row: RowItem = state.rows[idx]!;
    return row.id + row.score + row.flags;
}

function runArrayWith(n: number): string {
    const initRows: RowItem[] = [
        { id: 0, score: 10, flags: 1 },
        { id: 1, score: 20, flags: 2 },
        { id: 2, score: 30, flags: 4 },
        { id: 3, score: 40, flags: 8 },
        { id: 4, score: 50, flags: 1 },
        { id: 5, score: 60, flags: 2 },
        { id: 6, score: 70, flags: 4 },
        { id: 7, score: 80, flags: 8 },
    ];
    let state: TableState = { rev: 0, rows: initRows };
    let acc: number = 0;
    for (let i: number = 0; i < n; i = i + 1) {
        const idx: number = i & 7;
        state = updateRow(state, idx, (i & 31) + 1);
        acc = (acc + readRowDigest(state, idx)) & 0x7fffffff;
    }
    return state.rev + ":" + state.rows[0]!.score + ":" + acc;
}
""",
            js_body="""
function updateRow(state, idx, delta) {
    const cur = state.rows[idx];
    return {
        ...state,
        rev: state.rev + 1,
        rows: state.rows.with(idx, {
            ...cur,
            score: (cur.score + delta) & 0x3fffff,
        }),
    };
}

function readRowDigest(state, idx) {
    const row = state.rows[idx];
    return row.id + row.score + row.flags;
}

function runArrayWith(n) {
    const initRows = [
        { id: 0, score: 10, flags: 1 },
        { id: 1, score: 20, flags: 2 },
        { id: 2, score: 30, flags: 4 },
        { id: 3, score: 40, flags: 8 },
        { id: 4, score: 50, flags: 1 },
        { id: 5, score: 60, flags: 2 },
        { id: 6, score: 70, flags: 4 },
        { id: 7, score: 80, flags: 8 },
    ];
    let state = { rev: 0, rows: initRows };
    let acc = 0;
    for (let i = 0; i < n; i = i + 1) {
        const idx = i & 7;
        state = updateRow(state, idx, (i & 31) + 1);
        acc = (acc + readRowDigest(state, idx)) & 0x7fffffff;
    }
    return state.rev + ":" + state.rows[0].score + ":" + acc;
}
""",
        ),
        # 4. sroa-pipeline: short-lived Impulse SROA + Body2D[] batch update
        TsCase(
            group="structural",
            prefix="ts-struct",
            item="sroa-pipeline",
            entry_fn="runSroaPipeline",
            full_runs=120_000,
            smoke_runs=64,
            full_expected="1875:31891:1514572608",
            smoke_expected="1:0:36736",
            ts_body="""
interface Body2D {
    x: number;
    y: number;
    vx: number;
    vy: number;
}

interface Impulse {
    dx: number;
    dy: number;
    dvx: number;
    dvy: number;
}

function stepBodies(bodies: Body2D[], count: number, phase: number): number {
    let sum: number = 0;
    for (let i: number = 0; i < count; i = i + 1) {
        const b: Body2D = bodies[i]!;
        const imp: Impulse = {
            dx: b.vx + (phase & 3),
            dy: b.vy - (phase & 1),
            dvx: ((i + phase) & 7) - 3,
            dvy: ((i * 3 + phase) & 7) - 3,
        };
        b.x = (b.x + imp.dx) & 0xffff;
        b.y = (b.y + imp.dy) & 0xffff;
        b.vx = (b.vx + imp.dvx) & 31;
        b.vy = (b.vy + imp.dvy) & 31;
        sum = (sum + b.x + b.y) & 0x7fffffff;
    }
    return sum;
}

function runSroaPipeline(totalSteps: number): string {
    const count: number = 64;
    const bodies: Body2D[] = [];
    for (let i: number = 0; i < count; i = i + 1) {
        bodies.push({ x: i * 11, y: i * 7, vx: i & 7, vy: (i * 3) & 7 });
    }
    const rounds: number = (totalSteps / count) | 0;
    let checksum: number = 0;
    for (let r: number = 0; r < rounds; r = r + 1) {
        checksum = (checksum + stepBodies(bodies, count, r)) & 0x7fffffff;
    }
    return rounds + ":" + bodies[0]!.x + ":" + checksum;
}
""",
            js_body="""
function stepBodies(bodies, count, phase) {
    let sum = 0;
    for (let i = 0; i < count; i = i + 1) {
        const b = bodies[i];
        const imp = {
            dx: b.vx + (phase & 3),
            dy: b.vy - (phase & 1),
            dvx: ((i + phase) & 7) - 3,
            dvy: ((i * 3 + phase) & 7) - 3,
        };
        b.x = (b.x + imp.dx) & 0xffff;
        b.y = (b.y + imp.dy) & 0xffff;
        b.vx = (b.vx + imp.dvx) & 31;
        b.vy = (b.vy + imp.dvy) & 31;
        sum = (sum + b.x + b.y) & 0x7fffffff;
    }
    return sum;
}

function runSroaPipeline(totalSteps) {
    const count = 64;
    const bodies = [];
    for (let i = 0; i < count; i = i + 1) {
        bodies.push({ x: i * 11, y: i * 7, vx: i & 7, vy: (i * 3) & 7 });
    }
    const rounds = (totalSteps / count) | 0;
    let checksum = 0;
    for (let r = 0; r < rounds; r = r + 1) {
        checksum = (checksum + stepBodies(bodies, count, r)) & 0x7fffffff;
    }
    return rounds + ":" + bodies[0].x + ":" + checksum;
}
""",
        ),
    ]


def _build_polymorphic_cases() -> list[TsCase]:
    return [
        # 1. mixed-receivers: interface met by both class instances and plain literals
        TsCase(
            group="polymorphic",
            prefix="ts-poly",
            item="mixed-receivers",
            entry_fn="runMixedReceivers",
            full_runs=180_000,
            smoke_runs=64,
            full_expected="180000:48:53640000",
            smoke_expected="64:48:16792",
            ts_body="""
interface Shape2D {
    x: number;
    y: number;
    w: number;
    h: number;
}

class Rect2D {
    x: number;
    y: number;
    w: number;
    h: number;
    constructor(x: number, y: number, w: number, h: number) {
        this.x = x;
        this.y = y;
        this.w = w;
        this.h = h;
    }
}

class PaddedBox2D {
    x: number;
    y: number;
    w: number;
    h: number;
    pad: number;
    constructor(x: number, y: number, w: number, h: number, pad: number) {
        this.x = x;
        this.y = y;
        this.w = w;
        this.h = h;
        this.pad = pad;
    }
}

function measureShape(s: Shape2D, bias: number): number {
    return ((s.x + bias) * s.w + (s.y + bias) * s.h) & 0x7fffffff;
}

function runMixedReceivers(n: number): string {
    const items: Shape2D[] = [];
    for (let i: number = 0; i < 48; i = i + 1) {
        const m: number = i % 3;
        if (m === 0) {
            items.push({ x: i, y: i + 1, w: (i & 7) + 2, h: (i & 3) + 3 });
        } else if (m === 1) {
            items.push(new Rect2D(i, i + 2, (i & 7) + 1, (i & 3) + 2));
        } else {
            items.push(new PaddedBox2D(i, i + 3, (i & 7) + 3, (i & 3) + 1, i));
        }
    }
    let acc: number = 0;
    for (let i: number = 0; i < n; i = i + 1) {
        const s: Shape2D = items[i % 48]!;
        acc = (acc + measureShape(s, i & 15)) & 0x7fffffff;
    }
    return n + ":" + items.length + ":" + acc;
}
""",
            js_body="""
class Rect2D {
    x;
    y;
    w;
    h;
    constructor(x, y, w, h) {
        this.x = x;
        this.y = y;
        this.w = w;
        this.h = h;
    }
}

class PaddedBox2D {
    x;
    y;
    w;
    h;
    pad;
    constructor(x, y, w, h, pad) {
        this.x = x;
        this.y = y;
        this.w = w;
        this.h = h;
        this.pad = pad;
    }
}

function measureShape(s, bias) {
    return ((s.x + bias) * s.w + (s.y + bias) * s.h) & 0x7fffffff;
}

function runMixedReceivers(n) {
    const items = [];
    for (let i = 0; i < 48; i = i + 1) {
        const m = i % 3;
        if (m === 0) {
            items.push({ x: i, y: i + 1, w: (i & 7) + 2, h: (i & 3) + 3 });
        } else if (m === 1) {
            items.push(new Rect2D(i, i + 2, (i & 7) + 1, (i & 3) + 2));
        } else {
            items.push(new PaddedBox2D(i, i + 3, (i & 7) + 3, (i & 3) + 1, i));
        }
    }
    let acc = 0;
    for (let i = 0; i < n; i = i + 1) {
        const s = items[i % 48];
        acc = (acc + measureShape(s, i & 15)) & 0x7fffffff;
    }
    return n + ":" + items.length + ":" + acc;
}
""",
        ),
        # 2. width-subtypes: structural width subtyping across 2-, 3-, and 4-field records
        TsCase(
            group="polymorphic",
            prefix="ts-poly",
            item="width-subtypes",
            entry_fn="runWidthSubtypes",
            full_runs=200_000,
            smoke_runs=64,
            full_expected="200000:3:173516628",
            smoke_expected="64:3:38890",
            ts_body="""
interface Point2D {
    x: number;
    y: number;
}

interface Point3D {
    x: number;
    y: number;
    z: number;
}

interface TaggedPoint {
    x: number;
    y: number;
    z: number;
    tag: number;
}

function dot2D(p: Point2D, wx: number, wy: number): number {
    return (p.x * wx + p.y * wy) & 0x7fffffff;
}

function runWidthSubtypes(n: number): string {
    const p2: Point2D = { x: 13, y: 29 };
    const p3: Point3D = { x: 17, y: 31, z: 43 };
    const p4: TaggedPoint = { x: 19, y: 37, z: 47, tag: 7 };
    const pool: Point2D[] = [p2, p3, p4];
    let acc: number = 0;
    for (let i: number = 0; i < n; i = i + 1) {
        const pt: Point2D = pool[i % 3]!;
        acc = (acc + dot2D(pt, (i & 31) + 1, ((i >> 2) & 31) + 3)) & 0x7fffffff;
    }
    return n + ":3:" + acc;
}
""",
            js_body="""
function dot2D(p, wx, wy) {
    return (p.x * wx + p.y * wy) & 0x7fffffff;
}

function runWidthSubtypes(n) {
    const p2 = { x: 13, y: 29 };
    const p3 = { x: 17, y: 31, z: 43 };
    const p4 = { x: 19, y: 37, z: 47, tag: 7 };
    const pool = [p2, p3, p4];
    let acc = 0;
    for (let i = 0; i < n; i = i + 1) {
        const pt = pool[i % 3];
        acc = (acc + dot2D(pt, (i & 31) + 1, ((i >> 2) & 31) + 3)) & 0x7fffffff;
    }
    return n + ":3:" + acc;
}
""",
        ),
        # 3. splay-nullable: generic SplayTree<V> with symmetric ES2022 nullable fields
        TsCase(
            group="polymorphic",
            prefix="ts-poly",
            item="splay-nullable",
            entry_fn="runSplay",
            full_runs=40_000,
            smoke_runs=8,
            full_expected="40000:512:27785936",
            smoke_expected="8:512:9052",
            ts_body="""
const SPLAY_INSERTED: number = 1;
const SPLAY_REPLACED: number = 2;

interface TreeDigest {
    ops: number;
    rotations: number;
    hash: number;
}

class SplayNode<V> {
    key: number;
    value: V;
    left: SplayNode<V> | null = null;
    right: SplayNode<V> | null = null;
    constructor(key: number, value: V) {
        this.key = key;
        this.value = value;
    }
}

class SplayTree<V> {
    root: SplayNode<V> | null = null;
    size: number = 0;

    splay(key: number): number {
        if (this.root === null) {
            return 0;
        }
        const dummy: SplayNode<V> = new SplayNode<V>(0, this.root.value);
        let left: SplayNode<V> = dummy;
        let right: SplayNode<V> = dummy;
        let current: SplayNode<V> = this.root;
        let steps: number = 0;
        while (true) {
            if (key < current.key) {
                if (current.left === null) break;
                if (key < current.left.key) {
                    const y: SplayNode<V> = current.left;
                    current.left = y.right;
                    y.right = current;
                    current = y;
                    steps = steps + 1;
                    if (current.left === null) break;
                }
                right.left = current;
                right = current;
                current = current.left!;
                steps = steps + 1;
            } else if (key > current.key) {
                if (current.right === null) break;
                if (key > current.right.key) {
                    const y: SplayNode<V> = current.right;
                    current.right = y.left;
                    y.left = current;
                    current = y;
                    steps = steps + 1;
                    if (current.right === null) break;
                }
                left.right = current;
                left = current;
                current = current.right!;
                steps = steps + 1;
            } else {
                break;
            }
        }
        left.right = current.left;
        right.left = current.right;
        current.left = dummy.right;
        current.right = dummy.left;
        this.root = current;
        return steps;
    }

    upsert(key: number, value: V): number {
        if (this.root === null) {
            this.root = new SplayNode<V>(key, value);
            this.size = 1;
            return SPLAY_INSERTED;
        }
        this.splay(key);
        const r: SplayNode<V> = this.root!;
        if (r.key === key) {
            r.value = value;
            return SPLAY_REPLACED;
        }
        const node: SplayNode<V> = new SplayNode<V>(key, value);
        if (key < r.key) {
            node.left = r.left;
            node.right = r;
            r.left = null;
        } else {
            node.right = r.right;
            node.left = r;
            r.right = null;
        }
        this.root = node;
        this.size = this.size + 1;
        return SPLAY_INSERTED;
    }

    rootKey(): number {
        return this.root !== null ? this.root.key : -1;
    }
}

function recordSplay(d: TreeDigest, steps: number, key: number, action: number): TreeDigest {
    return {
        ops: d.ops + 1,
        rotations: d.rotations + steps,
        hash: (d.hash + key * action + steps * 17) & 0x7fffffff,
    };
}

function seedTree(): SplayTree<number> {
    const tree: SplayTree<number> = new SplayTree<number>();
    for (let k: number = 0; k < 512; k = k + 1) {
        tree.upsert((k * 73) & 511, k);
    }
    return tree;
}

function runSplay(rounds: number): string {
    const tree: SplayTree<number> = seedTree();
    let digest: TreeDigest = { ops: 0, rotations: 0, hash: 0 };
    for (let i: number = 0; i < rounds; i = i + 1) {
        const key: number = (i * 197 + 31) & 511;
        const steps: number = tree.splay(key);
        const act: number = tree.upsert(key, i);
        digest = recordSplay(digest, steps, tree.rootKey(), act);
    }
    return digest.ops + ":" + tree.size + ":" + digest.hash;
}
""",
            js_body="""
const SPLAY_INSERTED = 1;
const SPLAY_REPLACED = 2;

class SplayNode {
    key;
    value;
    left = null;
    right = null;
    constructor(key, value) {
        this.key = key;
        this.value = value;
    }
}

class SplayTree {
    root = null;
    size = 0;

    splay(key) {
        if (this.root === null) {
            return 0;
        }
        const dummy = new SplayNode(0, this.root.value);
        let left = dummy;
        let right = dummy;
        let current = this.root;
        let steps = 0;
        while (true) {
            if (key < current.key) {
                if (current.left === null) break;
                if (key < current.left.key) {
                    const y = current.left;
                    current.left = y.right;
                    y.right = current;
                    current = y;
                    steps = steps + 1;
                    if (current.left === null) break;
                }
                right.left = current;
                right = current;
                current = current.left;
                steps = steps + 1;
            } else if (key > current.key) {
                if (current.right === null) break;
                if (key > current.right.key) {
                    const y = current.right;
                    current.right = y.left;
                    y.left = current;
                    current = y;
                    steps = steps + 1;
                    if (current.right === null) break;
                }
                left.right = current;
                left = current;
                current = current.right;
                steps = steps + 1;
            } else {
                break;
            }
        }
        left.right = current.left;
        right.left = current.right;
        current.left = dummy.right;
        current.right = dummy.left;
        this.root = current;
        return steps;
    }

    upsert(key, value) {
        if (this.root === null) {
            this.root = new SplayNode(key, value);
            this.size = 1;
            return SPLAY_INSERTED;
        }
        this.splay(key);
        const r = this.root;
        if (r.key === key) {
            r.value = value;
            return SPLAY_REPLACED;
        }
        const node = new SplayNode(key, value);
        if (key < r.key) {
            node.left = r.left;
            node.right = r;
            r.left = null;
        } else {
            node.right = r.right;
            node.left = r;
            r.right = null;
        }
        this.root = node;
        this.size = this.size + 1;
        return SPLAY_INSERTED;
    }

    rootKey() {
        return this.root !== null ? this.root.key : -1;
    }
}

function recordSplay(d, steps, key, action) {
    return {
        ops: d.ops + 1,
        rotations: d.rotations + steps,
        hash: (d.hash + key * action + steps * 17) & 0x7fffffff,
    };
}

function seedTree() {
    const tree = new SplayTree();
    for (let k = 0; k < 512; k = k + 1) {
        tree.upsert((k * 73) & 511, k);
    }
    return tree;
}

function runSplay(rounds) {
    const tree = seedTree();
    let digest = { ops: 0, rotations: 0, hash: 0 };
    for (let i = 0; i < rounds; i = i + 1) {
        const key = (i * 197 + 31) & 511;
        const steps = tree.splay(key);
        const act = tree.upsert(key, i);
        digest = recordSplay(digest, steps, tree.rootKey(), act);
    }
    return digest.ops + ":" + tree.size + ":" + digest.hash;
}
""",
        ),
        # 4. shared-escape: shared ring-buffer aliases + copy-on-write spread fallback
        TsCase(
            group="polymorphic",
            prefix="ts-poly",
            item="shared-escape",
            entry_fn="runSharedEscape",
            full_runs=160_000,
            smoke_runs=64,
            full_expected="160000:160000:1792778992",
            smoke_expected="64:64:476",
            ts_body="""
interface CacheEntry {
    key: number;
    val: number;
    hits: number;
    ver: number;
}

function touchEntry(e: CacheEntry, delta: number): CacheEntry {
    return {
        ...e,
        val: (e.val + delta) & 0xfffff,
        hits: e.hits + 1,
        ver: e.ver + 1,
    };
}

function runSharedEscape(n: number): string {
    const ring: CacheEntry[] = [];
    for (let i: number = 0; i < 32; i = i + 1) {
        ring.push({ key: i, val: i * 17, hits: 0, ver: 1 });
    }
    let cur: CacheEntry = { key: 99, val: 7, hits: 0, ver: 1 };
    let snapshotSum: number = 0;
    for (let i: number = 0; i < n; i = i + 1) {
        cur = touchEntry(cur, (i & 15) + 1);
        if ((i & 7) === 0) {
            const slot: number = (i >> 3) & 31;
            const old: CacheEntry = ring[slot]!;
            snapshotSum = (snapshotSum + old.val + old.hits) & 0x7fffffff;
            ring[slot] = cur;
        }
    }
    return n + ":" + cur.hits + ":" + snapshotSum;
}
""",
            js_body="""
function touchEntry(e, delta) {
    return {
        ...e,
        val: (e.val + delta) & 0xfffff,
        hits: e.hits + 1,
        ver: e.ver + 1,
    };
}

function runSharedEscape(n) {
    const ring = [];
    for (let i = 0; i < 32; i = i + 1) {
        ring.push({ key: i, val: i * 17, hits: 0, ver: 1 });
    }
    let cur = { key: 99, val: 7, hits: 0, ver: 1 };
    let snapshotSum = 0;
    for (let i = 0; i < n; i = i + 1) {
        cur = touchEntry(cur, (i & 15) + 1);
        if ((i & 7) === 0) {
            const slot = (i >> 3) & 31;
            const old = ring[slot];
            snapshotSum = (snapshotSum + old.val + old.hits) & 0x7fffffff;
            ring[slot] = cur;
        }
    }
    return n + ":" + cur.hits + ":" + snapshotSum;
}
""",
        ),
    ]


def _build_f32_cases() -> list[TsCase]:
    return [
        # 1. heat-stencil: 2D Float32Array Jacobi heat-diffusion stencil
        TsCase(
            group="f32",
            prefix="ts-f32",
            item="heat-stencil",
            entry_fn="runHeatStencil",
            full_runs=160,
            smoke_runs=4,
            full_expected="160:10287:1148",
            smoke_expected="4:12288:43264",
            ts_body="""
type f32 = number;

const GRID_N: number = 30;
const GRID_STRIDE: number = 32;
const GRID_SIZE: number = 1024;

function stepHeat(dst: Float32Array, src: Float32Array): void {
    const quarter: f32 = 0.25;
    const half: f32 = 0.5;
    for (let j: number = 1; j <= GRID_N; j = j + 1) {
        const row: number = j * GRID_STRIDE;
        for (let i: number = 1; i <= GRID_N; i = i + 1) {
            const idx: number = row + i;
            const c: f32 = src[idx]!;
            const nbr: f32 = (src[idx - 1]! + src[idx + 1]! + src[idx - GRID_STRIDE]! + src[idx + GRID_STRIDE]!) * quarter;
            dst[idx] = c * half + nbr * half;
        }
    }
}

function runHeatStencil(steps: number): string {
    const a: Float32Array = new Float32Array(GRID_SIZE);
    const b: Float32Array = new Float32Array(GRID_SIZE);
    a[16 * GRID_STRIDE + 16] = 1024.0;
    a[8 * GRID_STRIDE + 8] = 512.0;
    for (let s: number = 0; s < steps; s = s + 1) {
        if ((s & 1) === 0) {
            stepHeat(b, a);
        } else {
            stepHeat(a, b);
        }
    }
    const out: Float32Array = (steps & 1) === 0 ? a : b;
    let sum: f32 = 0.0;
    for (let k: number = 0; k < GRID_SIZE; k = k + 1) {
        sum = sum + out[k]!;
    }
    return steps + ":" + Math.round(sum * 8.0) + ":" + Math.round(out[16 * GRID_STRIDE + 16]! * 256.0);
}
""",
            js_body="""
const GRID_N = 30;
const GRID_STRIDE = 32;
const GRID_SIZE = 1024;

function stepHeat(dst, src) {
    const quarter = 0.25;
    const half = 0.5;
    for (let j = 1; j <= GRID_N; j = j + 1) {
        const row = j * GRID_STRIDE;
        for (let i = 1; i <= GRID_N; i = i + 1) {
            const idx = row + i;
            const c = src[idx];
            const nbr = (src[idx - 1] + src[idx + 1] + src[idx - GRID_STRIDE] + src[idx + GRID_STRIDE]) * quarter;
            dst[idx] = c * half + nbr * half;
        }
    }
}

function runHeatStencil(steps) {
    const a = new Float32Array(GRID_SIZE);
    const b = new Float32Array(GRID_SIZE);
    a[16 * GRID_STRIDE + 16] = 1024.0;
    a[8 * GRID_STRIDE + 8] = 512.0;
    for (let s = 0; s < steps; s = s + 1) {
        if ((s & 1) === 0) {
            stepHeat(b, a);
        } else {
            stepHeat(a, b);
        }
    }
    const out = (steps & 1) === 0 ? a : b;
    let sum = 0.0;
    for (let k = 0; k < GRID_SIZE; k = k + 1) {
        sum = sum + out[k];
    }
    return steps + ":" + Math.round(sum * 8.0) + ":" + Math.round(out[16 * GRID_STRIDE + 16] * 256.0);
}
""",
        ),
        # 2. fir-filter: 4-tap Float32Array FIR filter with unboxed : f32 state registers
        TsCase(
            group="f32",
            prefix="ts-f32",
            item="fir-filter",
            entry_fn="runFirFilter",
            full_runs=320,
            smoke_runs=4,
            full_expected="320:2048:453",
            smoke_expected="4:2048:2434",
            ts_body="""
type f32 = number;

function filterPass(dst: Float32Array, src: Float32Array, len: number): f32 {
    let z1: f32 = 0.0;
    let z2: f32 = 0.0;
    let z3: f32 = 0.0;
    let energy: f32 = 0.0;
    const c0: f32 = 0.5;
    const c1: f32 = 0.25;
    const c2: f32 = 0.125;
    for (let i: number = 0; i < len; i = i + 1) {
        const x: f32 = src[i]!;
        const y: f32 = x * c0 + z1 * c1 + z2 * c2 + z3 * c2;
        dst[i] = y;
        z3 = z2;
        z2 = z1;
        z1 = x;
        energy = energy + (y >= 0.0 ? y : -y);
    }
    return energy;
}

function runFirFilter(passes: number): string {
    const len: number = 2048;
    const bufA: Float32Array = new Float32Array(len);
    const bufB: Float32Array = new Float32Array(len);
    for (let i: number = 0; i < len; i = i + 1) {
        bufA[i] = ((i & 15) - 8) * 0.5;
    }
    let lastEnergy: f32 = 0.0;
    for (let p: number = 0; p < passes; p = p + 1) {
        if ((p & 1) === 0) {
            lastEnergy = filterPass(bufB, bufA, len);
        } else {
            lastEnergy = filterPass(bufA, bufB, len);
        }
    }
    return passes + ":" + len + ":" + Math.round(lastEnergy);
}
""",
            js_body="""
function filterPass(dst, src, len) {
    let z1 = 0.0;
    let z2 = 0.0;
    let z3 = 0.0;
    let energy = 0.0;
    const c0 = 0.5;
    const c1 = 0.25;
    const c2 = 0.125;
    for (let i = 0; i < len; i = i + 1) {
        const x = src[i];
        const y = x * c0 + z1 * c1 + z2 * c2 + z3 * c2;
        dst[i] = y;
        z3 = z2;
        z2 = z1;
        z1 = x;
        energy = energy + (y >= 0.0 ? y : -y);
    }
    return energy;
}

function runFirFilter(passes) {
    const len = 2048;
    const bufA = new Float32Array(len);
    const bufB = new Float32Array(len);
    for (let i = 0; i < len; i = i + 1) {
        bufA[i] = ((i & 15) - 8) * 0.5;
    }
    let lastEnergy = 0.0;
    for (let p = 0; p < passes; p = p + 1) {
        if ((p & 1) === 0) {
            lastEnergy = filterPass(bufB, bufA, len);
        } else {
            lastEnergy = filterPass(bufA, bufB, len);
        }
    }
    return passes + ":" + len + ":" + Math.round(lastEnergy);
}
""",
        ),
        # 3. spring-soa: Structure-of-Arrays Float32Array coupled oscillator step
        TsCase(
            group="f32",
            prefix="ts-f32",
            item="spring-soa",
            entry_fn="runSpringSoa",
            full_runs=600,
            smoke_runs=6,
            full_expected="600:1024:1242",
            smoke_expected="6:1024:2026",
            ts_body="""
type f32 = number;

function stepSprings(px: Float32Array, vx: Float32Array, count: number): f32 {
    const dt: f32 = 0.0625;
    const damp: f32 = 0.875;
    let totalAbs: f32 = 0.0;
    for (let i: number = 1; i < count - 1; i = i + 1) {
        const x: f32 = px[i]!;
        const force: f32 = (px[i - 1]! + px[i + 1]!) * 0.5 - x;
        const nv: f32 = (vx[i]! + force * dt) * damp;
        const nx: f32 = x + nv * dt;
        vx[i] = nv;
        px[i] = nx;
        totalAbs = totalAbs + (nx >= 0.0 ? nx : -nx);
    }
    return totalAbs;
}

function runSpringSoa(steps: number): string {
    const count: number = 1024;
    const px: Float32Array = new Float32Array(count);
    const vx: Float32Array = new Float32Array(count);
    for (let i: number = 0; i < count; i = i + 1) {
        px[i] = ((i & 31) - 16) * 0.25;
    }
    let metric: f32 = 0.0;
    for (let s: number = 0; s < steps; s = s + 1) {
        metric = stepSprings(px, vx, count);
    }
    return steps + ":" + count + ":" + Math.round(metric);
}
""",
            js_body="""
function stepSprings(px, vx, count) {
    const dt = 0.0625;
    const damp = 0.875;
    let totalAbs = 0.0;
    for (let i = 1; i < count - 1; i = i + 1) {
        const x = px[i];
        const force = (px[i - 1] + px[i + 1]) * 0.5 - x;
        const nv = (vx[i] + force * dt) * damp;
        const nx = x + nv * dt;
        vx[i] = nv;
        px[i] = nx;
        totalAbs = totalAbs + (nx >= 0.0 ? nx : -nx);
    }
    return totalAbs;
}

function runSpringSoa(steps) {
    const count = 1024;
    const px = new Float32Array(count);
    const vx = new Float32Array(count);
    for (let i = 0; i < count; i = i + 1) {
        px[i] = ((i & 31) - 16) * 0.25;
    }
    let metric = 0.0;
    for (let s = 0; s < steps; s = s + 1) {
        metric = stepSprings(px, vx, count);
    }
    return steps + ":" + count + ":" + Math.round(metric);
}
""",
        ),
    ]


def select_cases(group: str) -> list[TsCase]:
    selected: list[TsCase] = []
    if group in ("zero-tax", "all", "all-f32"):
        selected.extend(_build_zero_tax_cases())
    if group in ("structural", "all", "all-f32"):
        selected.extend(_build_structural_cases())
    if group in ("polymorphic", "all", "all-f32"):
        selected.extend(_build_polymorphic_cases())
    if group in ("f32", "all-f32"):
        selected.extend(_build_f32_cases())
    if not selected:
        raise ValueError(f"unknown group: {group!r}")
    return selected


def infer_group(case_name: str) -> str:
    for prefix, grp in PREFIX_TO_GROUP.items():
        if case_name.startswith(prefix + "-"):
            return grp
    return "other"


def render_case(case: TsCase, edition: str, smoke: bool) -> tuple[str, str, int]:
    if edition not in ("ts", "js"):
        raise ValueError(f"unsupported edition: {edition}")
    runs = case.smoke_runs if smoke else case.full_runs
    expected_payload = case.smoke_expected if smoke else case.full_expected
    expected = f"{MARKER}:{case.case_name}:{expected_payload}\n"
    body = case.ts_body if edition == "ts" else case.js_body
    driver = (
        f"const __actual = {case.entry_fn}({runs});\n"
        f"if (__actual !== {json.dumps(expected_payload)}) {{\n"
        f"    throw new Error('checksum mismatch: got ' + __actual + ', expected ' + {json.dumps(expected_payload)});\n"
        f"}}\n"
        f"print({json.dumps(expected[:-1])});\n"
    )
    return PRELUDE + body.strip() + "\n\n" + driver, expected, runs


def build(args: argparse.Namespace) -> int:
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=False)
    ext = ".ts" if args.edition == "ts" else ".js"
    selected = select_cases(args.group)
    workloads = []
    for case in selected:
        text, expected, runs = render_case(case, args.edition, args.smoke)
        path = output / f"{case.case_name}{ext}"
        path.write_text(text)
        workloads.append({
            "case": case.case_name,
            "group": case.group,
            "size": runs,
            "path": str(path),
            "sha256": digest(path),
            "expected": expected,
            "edition": args.edition,
        })
    if args.oracle:
        oracle = shutil.which(args.oracle) or args.oracle
        for w in workloads:
            res = subprocess.run([oracle, w["path"]], capture_output=True, text=True, timeout=120)
            if res.returncode != 0 or res.stdout != w["expected"]:
                raise RuntimeError(
                    f"oracle {args.oracle} failed on {w['case']}: status={res.returncode}, "
                    f"stdout={res.stdout!r}, stderr={res.stderr!r}"
                )
    manifest = {
        "metadata": {
            "suite": f"ts-suite ({args.group}, {args.edition} edition)",
            "group": args.group,
            "edition": args.edition,
            "smoke": args.smoke,
            "generator": "scripts/benchmark/oxbench/ts_suite.py",
            "generator_sha256": digest(__file__),
            "workloads": {"workloads": workloads},
        }
    }
    (output / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")
    print(f"{len(workloads)} {args.edition} workloads ({args.group}) in {output}")
    return 0


def _geomean(values: list[float]) -> float:
    return math.exp(sum(math.log(v) for v in values) / len(values))


def _load_medians(path: Path) -> dict[tuple[str, str], dict[str, float]]:
    data = json.loads(path.read_text())
    groups: dict[tuple[str, str], list[dict]] = {}
    for sample in data["samples"]:
        groups.setdefault((sample["case"], sample["engine"]), []).append(sample)
    out: dict[tuple[str, str], dict[str, float]] = {}
    for key, samples in groups.items():
        if any(s["status"] != "ok" for s in samples):
            continue
        entry: dict[str, float] = {
            "wall_ms": statistics.median(s["process_wall_ns"] for s in samples) / 1e6,
        }
        hw = samples[0].get("hardware_counters")
        if hw and "values" in hw:
            vals = hw["values"]
            if "instructions" in vals:
                entry["instr"] = float(statistics.median(s["hardware_counters"]["values"]["instructions"] for s in samples))
            elif "instructions_retired" in vals:
                entry["instr"] = float(statistics.median(s["hardware_counters"]["values"]["instructions_retired"] for s in samples))
            if "peak_memory_footprint" in vals:
                entry["footprint_kib"] = statistics.median(s["hardware_counters"]["values"]["peak_memory_footprint"] for s in samples) / 1024.0
            elif "maximum_resident_set_size" in vals:
                entry["footprint_kib"] = statistics.median(s["hardware_counters"]["values"]["maximum_resident_set_size"] for s in samples) / 1024.0
        out[key] = entry
    return out


def _merge_memory_results(
    merged: dict[tuple[str, str], dict[str, float]],
    mem_paths: list[Path],
) -> None:
    for mem_path in mem_paths:
        data = json.loads(mem_path.read_text())
        for row in data.get("rows", []):
            case = row["program"]
            for eng, rss_kib in row.get("kib", {}).items():
                target = merged.get((case, eng))
                if target is None:
                    continue
                target["footprint_kib"] = float(rss_kib)
                rep = row.get("reports", {}).get(eng)
                if rep:
                    if rep.get("reserved_kib") is not None:
                        target["reserved_kib"] = float(rep["reserved_kib"])
                    if rep.get("collections") is not None:
                        target["collections"] = float(rep["collections"])


def table(args: argparse.Namespace) -> int:
    merged: dict[tuple[str, str], dict[str, float]] = {}
    seen_pairs: set[tuple[str, str]] = set()
    engines: list[str] = []
    cases: list[str] = []
    for res_path in args.results:
        data = json.loads(res_path.read_text())
        for s in data["samples"]:
            if s["case"] not in cases:
                cases.append(s["case"])
            if s["engine"] not in engines:
                engines.append(s["engine"])
            seen_pairs.add((s["case"], s["engine"]))
        merged.update(_load_medians(res_path))

    if args.memory_results:
        _merge_memory_results(merged, args.memory_results)

    ref = args.reference
    if ref not in engines:
        raise ValueError(f"reference engine {ref!r} not in {engines}")
    others = [e for e in engines if e != ref]
    has_instr = any("instr" in m for m in merged.values())
    has_mem = any("footprint_kib" in m for m in merged.values())
    has_gc = any("collections" in m for m in merged.values())

    headers = ["Workload", "Group"]
    for e in engines:
        headers.append(f"{e} ms")
        if has_instr:
            headers.append(f"{e} M-instr")
        if has_mem:
            headers.append(f"{e} KiB")
        if has_gc:
            headers.append(f"{e} GC")
    for e in others:
        headers.append(f"{e}/{ref} time")
        if has_instr:
            headers.append(f"{e}/{ref} instr")
        if has_mem:
            headers.append(f"{e}/{ref} mem")

    lines = [
        "| " + " | ".join(headers) + " |",
        "| --- | --- |" + " ---: |" * (len(headers) - 2),
    ]
    group_ratios: dict[tuple[str, str, str], list[float]] = {}
    gate_failures: list[str] = []

    for c in cases:
        grp = infer_group(c)
        row = [c, grp]
        ref_m = merged.get((c, ref))
        for e in engines:
            m = merged.get((c, e))
            if not m:
                row.append("fail" if (c, e) in seen_pairs else "–")
                if has_instr:
                    row.append("–")
                if has_mem:
                    row.append("–")
                if has_gc:
                    row.append("–")
            else:
                row.append(f"{m['wall_ms']:.1f}")
                if has_instr:
                    row.append(f"{m['instr'] / 1e6:.2f}" if "instr" in m else "–")
                if has_mem:
                    row.append(f"{m['footprint_kib']:,.0f}" if "footprint_kib" in m else "–")
                if has_gc:
                    row.append(f"{int(m['collections'])}" if "collections" in m else "–")
        for e in others:
            m = merged.get((c, e))
            if not m or not ref_m:
                row.extend(["–"] * (1 + int(has_instr) + int(has_mem)))
                if args.gate == "zero-tax" and grp in ("zero-tax", "polymorphic"):
                    gate_failures.append(f"{c} ({e}): missing or failed sample")
                continue
            tr = m["wall_ms"] / ref_m["wall_ms"]
            group_ratios.setdefault((grp, e, "time"), []).append(tr)
            row.append(f"×{tr:.4f}")
            if has_instr:
                if "instr" in m and "instr" in ref_m:
                    ir = m["instr"] / ref_m["instr"]
                    group_ratios.setdefault((grp, e, "instr"), []).append(ir)
                    row.append(f"×{ir:.4f}")
                    if args.gate == "zero-tax" and grp in ("zero-tax", "polymorphic") and ir > args.max_instr_ratio:
                        gate_failures.append(
                            f"{c} ({e}/{ref}): instructions ×{ir:.4f} > ×{args.max_instr_ratio:.4f}"
                        )
                else:
                    row.append("–")
                    if args.gate == "zero-tax" and grp in ("zero-tax", "polymorphic"):
                        gate_failures.append(f"{c} ({e}): missing instruction counter")
            elif args.gate == "zero-tax" and grp in ("zero-tax", "polymorphic") and tr > args.max_instr_ratio:
                gate_failures.append(
                    f"{c} ({e}/{ref}): time ×{tr:.4f} > ×{args.max_instr_ratio:.4f}"
                )
            if has_mem:
                if "footprint_kib" in m and "footprint_kib" in ref_m and ref_m["footprint_kib"] > 0:
                    mr = m["footprint_kib"] / ref_m["footprint_kib"]
                    group_ratios.setdefault((grp, e, "mem"), []).append(mr)
                    row.append(f"×{mr:.3f}")
                else:
                    row.append("–")
        lines.append("| " + " | ".join(row) + " |")

    lines.append("")
    present_groups = [g for g in (*GROUP_ORDER, "other") if any(infer_group(c) == g for c in cases)]
    for grp in present_groups:
        for e in others:
            parts = []
            for metric, fmt in (("time", "×{:.4f}"), ("instr", "×{:.4f}"), ("mem", "×{:.3f}")):
                vals = group_ratios.get((grp, e, metric))
                if vals:
                    parts.append(f"{metric} {fmt.format(_geomean(vals))} ({len(vals)} cases)")
            if parts:
                lines.append(f"- `[{grp}] {e} / {ref}` geomean: " + ", ".join(parts))

    if args.gate == "zero-tax":
        lines.append("")
        if gate_failures:
            lines.append(f"- Gate `zero-tax` (at most ×{args.max_instr_ratio:.4f}): **fail**")
            for item in gate_failures:
                lines.append(f"  - {item}")
        else:
            lines.append(f"- Gate `zero-tax` (at most ×{args.max_instr_ratio:.4f}): **pass**")

    text = "\n".join(lines)
    if args.markdown:
        args.markdown.write_text(text + "\n")
    print(text)
    return 1 if (args.gate == "zero-tax" and gate_failures) else 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(prog="bench.py ts-suite", description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    b = sub.add_parser("build", help="emit paired erasable-.ts or type-erased-.js workloads and manifest.json")
    b.add_argument("--edition", choices=("ts", "js"), default="ts",
                   help="ts: direct erasable TypeScript sources; js: exact 1:1 type-erased JS baseline")
    b.add_argument("--group", choices=GROUP_CHOICES, default="all",
                   help="zero-tax (7), structural (4), polymorphic (4), all (15, default), f32 (3), or all-f32 (18)")
    b.add_argument("--smoke", action="store_true", help="emit small iteration counts for fast verification")
    b.add_argument("--oracle", help="optional JS/TS engine binary (e.g. node or qjs) to verify outputs at build time")
    b.add_argument("--output", type=Path, required=True, help="new output directory")

    t = sub.add_parser("table", help="tabulate per-group wall time, instructions, and memory across run/memory results")
    t.add_argument("results", nargs="+", type=Path, help="one or more results.json files from bench.py run")
    t.add_argument("--memory-results", nargs="+", type=Path,
                   help="optional JSON output(s) from bench.py memory --output to merge RSS and GC figures")
    t.add_argument("--reference", required=True, help="reference engine name")
    t.add_argument("--gate", choices=("zero-tax",),
                   help="optional gate: fail if any zero-tax or polymorphic case exceeds --max-instr-ratio")
    t.add_argument("--max-instr-ratio", type=float, default=1.02,
                   help="upper bound for --gate zero-tax (default: 1.02)")
    t.add_argument("--markdown", type=Path, help="optional path to write Markdown output")

    args = parser.parse_args(argv)
    return build(args) if args.command == "build" else table(args)
