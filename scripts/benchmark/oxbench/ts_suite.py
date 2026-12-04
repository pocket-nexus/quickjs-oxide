"""Generate the 8-workload idiomatic TypeScript V8-v7 benchmark suite (`ts-v8-*`)
and its paired plain-JavaScript (`tsc`-equivalent) baseline, and tabulate results.

Every benchmark mirrors one of the eight classic V8 v7 domains (`richards`,
`deltablue`, `crypto`, `raytrace`, `earley-boyer`, `regexp`, `splay`,
`navier-stokes`) written in idiomatic modern TypeScript (`interface`,
`const enum`, generic classes, typed class fields, and explicit type
annotations). `--edition ts` emits `.ts` sources for direct execution;
`--edition js` emits the paired plain-JS baseline (runtime `const` enum objects
and erased type annotations) with identical iteration counts and deterministic
checksum output so Base JS, Candidate JS, and Candidate Direct TS execute the
exact same guest computation.
"""

from __future__ import annotations

import argparse
import json
import math
import shutil
import statistics
import subprocess
import tempfile
from dataclasses import dataclass
from pathlib import Path

from .common import digest

MARKER = "__oxide_ts_suite_complete__"
PRELUDE = 'if (typeof print === "undefined") globalThis.print = (...a) => console.log(...a);\n'

CASES = (
    "richards",
    "deltablue",
    "crypto",
    "raytrace",
    "earley-boyer",
    "regexp",
    "splay",
    "navier-stokes",
)


@dataclass(frozen=True)
class TsCase:
    item: str
    full_runs: int
    smoke_runs: int
    full_expected: str
    smoke_expected: str
    ts_body: str
    js_body: str
    prefix: str = "ts-v8"

    @property
    def case_name(self) -> str:
        return f"{self.prefix}-{self.item}"


def _build_cases() -> list[TsCase]:
    return [
        # 1. richards: OS packet & task-control-block scheduler
        TsCase(
            item="richards",
            full_runs=260_000,
            smoke_runs=64,
            full_expected="260000:173334:86666:18243041",
            smoke_expected="64:43:21:4296",
            ts_body="""
const enum TaskId {
    Idle = 0,
    Worker = 1,
    HandlerA = 2,
    HandlerB = 3,
    DeviceA = 4,
    DeviceB = 5,
}

const enum TaskFlag {
    Running = 1,
    Waiting = 2,
    Packet = 4,
    Held = 8,
}

interface SchedState {
    ticks: number;
    dispatched: number;
    held: number;
    checksum: number;
}

class TaskSlot {
    public readonly id: TaskId;
    public flags: number;
    public datum: number;
    constructor(id: TaskId, initFlags: number) {
        this.id = id;
        this.flags = initFlags;
        this.datum = id * 17 + 3;
    }
    public toggle(mask: number, payload: number): number {
        this.flags = (this.flags ^ mask) & 15;
        this.datum = (this.datum * 31 + payload + this.id) & 0x3fffff;
        return this.datum;
    }
}

function stepScheduler(s: SchedState, slotDatum: number, mode: number): SchedState {
    const isHold: number = (mode & TaskFlag.Held) !== 0 ? 1 : 0;
    return {
        ticks: s.ticks + 1,
        dispatched: s.dispatched + (1 - isHold),
        held: s.held + isHold,
        checksum: (s.checksum + slotDatum + mode) & 0x7fffffff,
    };
}

function runRichards(totalTicks: number): string {
    const slots: TaskSlot[] = [
        new TaskSlot(TaskId.Idle, TaskFlag.Running),
        new TaskSlot(TaskId.Worker, TaskFlag.Packet | TaskFlag.Waiting),
        new TaskSlot(TaskId.HandlerA, TaskFlag.Waiting),
        new TaskSlot(TaskId.HandlerB, TaskFlag.Waiting),
        new TaskSlot(TaskId.DeviceA, TaskFlag.Held),
        new TaskSlot(TaskId.DeviceB, TaskFlag.Packet),
    ];
    let state: SchedState = { ticks: 0, dispatched: 0, held: 0, checksum: 19 };
    for (let i: number = 0; i < totalTicks; i = i + 1) {
        const idx: number = i % 6;
        const slot: TaskSlot = slots[idx]!;
        const mode: number = (i % 3 === 2)
            ? (TaskFlag.Held | TaskFlag.Waiting)
            : (TaskFlag.Running | TaskFlag.Packet);
        const datum: number = slot.toggle(mode, i & 255);
        state = stepScheduler(state, datum & 127, mode);
    }
    return state.ticks + ":" + state.dispatched + ":" + state.held + ":" + state.checksum;
}
""",
            js_body="""
const TaskId = {
    Idle: 0,
    Worker: 1,
    HandlerA: 2,
    HandlerB: 3,
    DeviceA: 4,
    DeviceB: 5,
};

const TaskFlag = {
    Running: 1,
    Waiting: 2,
    Packet: 4,
    Held: 8,
};

class TaskSlot {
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
    const isHold = (mode & TaskFlag.Held) !== 0 ? 1 : 0;
    return {
        ticks: s.ticks + 1,
        dispatched: s.dispatched + (1 - isHold),
        held: s.held + isHold,
        checksum: (s.checksum + slotDatum + mode) & 0x7fffffff,
    };
}

function runRichards(totalTicks) {
    const slots = [
        new TaskSlot(TaskId.Idle, TaskFlag.Running),
        new TaskSlot(TaskId.Worker, TaskFlag.Packet | TaskFlag.Waiting),
        new TaskSlot(TaskId.HandlerA, TaskFlag.Waiting),
        new TaskSlot(TaskId.HandlerB, TaskFlag.Waiting),
        new TaskSlot(TaskId.DeviceA, TaskFlag.Held),
        new TaskSlot(TaskId.DeviceB, TaskFlag.Packet),
    ];
    let state = { ticks: 0, dispatched: 0, held: 0, checksum: 19 };
    for (let i = 0; i < totalTicks; i = i + 1) {
        const idx = i % 6;
        const slot = slots[idx];
        const mode = (i % 3 === 2)
            ? (TaskFlag.Held | TaskFlag.Waiting)
            : (TaskFlag.Running | TaskFlag.Packet);
        const datum = slot.toggle(mode, i & 255);
        state = stepScheduler(state, datum & 127, mode);
    }
    return state.ticks + ":" + state.dispatched + ":" + state.held + ":" + state.checksum;
}
""",
        ),
        # 2. deltablue: incremental scale/offset constraint planner & propagation
        TsCase(
            item="deltablue",
            full_runs=4_500,
            smoke_runs=4,
            full_expected="4500:288000:81411986",
            smoke_expected="4:256:117955210",
            ts_body="""
const enum Strength {
    Required = 0,
    StrongPreferred = 1,
    Preferred = 2,
    Normal = 3,
    WeakDefault = 4,
    Weakest = 5,
}

interface PlanState {
    solved: number;
    propagated: number;
    value: number;
    digest: number;
}

class ConstraintEdge {
    public readonly scale: number;
    public readonly offset: number;
    public readonly strength: Strength;
    constructor(scale: number, offset: number, strength: Strength) {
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
        const st: Strength = (k % 4 === 0)
            ? Strength.Required
            : (k % 3 === 0 ? Strength.StrongPreferred : Strength.Preferred);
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
            if (edge.strength < Strength.Weakest) {
                state = propagateStep(state, edge.scale, edge.offset, edge.strength);
            }
        }
    }
    return state.solved + ":" + state.propagated + ":" + state.digest;
}
""",
            js_body="""
const Strength = {
    Required: 0,
    StrongPreferred: 1,
    Preferred: 2,
    Normal: 3,
    WeakDefault: 4,
    Weakest: 5,
};

class ConstraintEdge {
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
            ? Strength.Required
            : (k % 3 === 0 ? Strength.StrongPreferred : Strength.Preferred);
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
            if (edge.strength < Strength.Weakest) {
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
            item="crypto",
            full_runs=22_000,
            smoke_runs=16,
            full_expected="22000:true:1071468499",
            smoke_expected="16:true:978736866",
            ts_body="""
const enum CipherSpec {
    Rounds = 12,
    Delta = 1640531527,
    Mask = 1073741823,
    Key0 = 314159265,
    Key1 = 271828182,
}

interface Block4 {
    a: number;
    b: number;
    c: number;
    d: number;
}

function encRound(blk: Block4, sum: number, k0: number): Block4 {
    const na: number = (blk.a + (((blk.b << 4) ^ (blk.b >> 5)) + blk.b ^ (sum + k0))) & CipherSpec.Mask;
    const nb: number = (blk.b + (((na << 4) ^ (na >> 5)) + na ^ (sum + CipherSpec.Key1))) & CipherSpec.Mask;
    return {
        a: na,
        b: nb,
        c: (blk.c ^ na) & CipherSpec.Mask,
        d: (blk.d + nb) & CipherSpec.Mask,
    };
}

function decRound(blk: Block4, sum: number, k0: number): Block4 {
    const pb: number = (blk.b - (((blk.a << 4) ^ (blk.a >> 5)) + blk.a ^ (sum + CipherSpec.Key1))) & CipherSpec.Mask;
    const pa: number = (blk.a - (((pb << 4) ^ (pb >> 5)) + pb ^ (sum + k0))) & CipherSpec.Mask;
    return {
        a: pa,
        b: pb,
        c: (blk.c ^ blk.a) & CipherSpec.Mask,
        d: (blk.d - blk.b) & CipherSpec.Mask,
    };
}

function runCrypto(blocks: number): string {
    let mac: number = 0;
    let verified: boolean = true;
    for (let i: number = 0; i < blocks; i = i + 1) {
        const origA: number = (i * 131 + 17) & CipherSpec.Mask;
        const origB: number = (i * 977 + 29) & CipherSpec.Mask;
        let blk: Block4 = { a: origA, b: origB, c: i & 0xffff, d: (i * 7) & 0xffff };
        let sum: number = 0;
        for (let r: number = 0; r < CipherSpec.Rounds; r = r + 1) {
            sum = (sum + CipherSpec.Delta) & CipherSpec.Mask;
            blk = encRound(blk, sum, CipherSpec.Key0);
        }
        mac = (mac + blk.a ^ blk.d) & CipherSpec.Mask;
        for (let r: number = CipherSpec.Rounds; r > 0; r = r - 1) {
            blk = decRound(blk, sum, CipherSpec.Key0);
            sum = (sum - CipherSpec.Delta) & CipherSpec.Mask;
        }
        if (blk.a !== origA || blk.b !== origB) {
            verified = false;
        }
    }
    return blocks + ":" + verified + ":" + mac;
}
""",
            js_body="""
const CipherSpec = {
    Rounds: 12,
    Delta: 1640531527,
    Mask: 1073741823,
    Key0: 314159265,
    Key1: 271828182,
};

function encRound(blk, sum, k0) {
    const na = (blk.a + (((blk.b << 4) ^ (blk.b >> 5)) + blk.b ^ (sum + k0))) & CipherSpec.Mask;
    const nb = (blk.b + (((na << 4) ^ (na >> 5)) + na ^ (sum + CipherSpec.Key1))) & CipherSpec.Mask;
    return {
        a: na,
        b: nb,
        c: (blk.c ^ na) & CipherSpec.Mask,
        d: (blk.d + nb) & CipherSpec.Mask,
    };
}

function decRound(blk, sum, k0) {
    const pb = (blk.b - (((blk.a << 4) ^ (blk.a >> 5)) + blk.a ^ (sum + CipherSpec.Key1))) & CipherSpec.Mask;
    const pa = (blk.a - (((pb << 4) ^ (pb >> 5)) + pb ^ (sum + k0))) & CipherSpec.Mask;
    return {
        a: pa,
        b: pb,
        c: (blk.c ^ blk.a) & CipherSpec.Mask,
        d: (blk.d - blk.b) & CipherSpec.Mask,
    };
}

function runCrypto(blocks) {
    let mac = 0;
    let verified = true;
    for (let i = 0; i < blocks; i = i + 1) {
        const origA = (i * 131 + 17) & CipherSpec.Mask;
        const origB = (i * 977 + 29) & CipherSpec.Mask;
        let blk = { a: origA, b: origB, c: i & 0xffff, d: (i * 7) & 0xffff };
        let sum = 0;
        for (let r = 0; r < CipherSpec.Rounds; r = r + 1) {
            sum = (sum + CipherSpec.Delta) & CipherSpec.Mask;
            blk = encRound(blk, sum, CipherSpec.Key0);
        }
        mac = (mac + blk.a ^ blk.d) & CipherSpec.Mask;
        for (let r = CipherSpec.Rounds; r > 0; r = r - 1) {
            blk = decRound(blk, sum, CipherSpec.Key0);
            sum = (sum - CipherSpec.Delta) & CipherSpec.Mask;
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
            item="raytrace",
            full_runs=45,
            smoke_runs=1,
            full_expected="45:184320:2105046",
            smoke_expected="1:4096:46901",
            ts_body="""
const enum SurfaceMat {
    Matte = 1,
    Gloss = 2,
    Mirror = 3,
}

interface Vec3 {
    x: number;
    y: number;
    z: number;
}

class Sphere {
    public readonly cx: number;
    public readonly cy: number;
    public readonly cz: number;
    public readonly r2: number;
    public readonly mat: SurfaceMat;
    constructor(cx: number, cy: number, cz: number, r2: number, mat: SurfaceMat) {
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
        new Sphere(0.0, 0.0, 4.0, 1.0, SurfaceMat.Mirror),
        new Sphere(-1.4, 0.4, 5.0, 0.81, SurfaceMat.Gloss),
        new Sphere(1.3, -0.5, 4.5, 0.64, SurfaceMat.Matte),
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
                            const w: number = sp.mat === SurfaceMat.Mirror ? 0.8 : 0.5;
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
const SurfaceMat = {
    Matte: 1,
    Gloss: 2,
    Mirror: 3,
};

class Sphere {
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
        new Sphere(0.0, 0.0, 4.0, 1.0, SurfaceMat.Mirror),
        new Sphere(-1.4, 0.4, 5.0, 0.81, SurfaceMat.Gloss),
        new Sphere(1.3, -0.5, 4.5, 0.64, SurfaceMat.Matte),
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
                            const w = sp.mat === SurfaceMat.Mirror ? 0.8 : 0.5;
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
            item="earley-boyer",
            full_runs=6_500,
            smoke_runs=8,
            full_expected="6500:208000:1576932362",
            smoke_expected="8:256:20342020",
            ts_body="""
const enum TermOp {
    Atom = 0,
    Not = 1,
    Implies = 2,
    If = 3,
}

interface RewriteState {
    op: TermOp;
    left: number;
    right: number;
    rewrites: number;
}

function stepRewrite(term: RewriteState, env: number): RewriteState {
    const nextOp: TermOp = ((term.op + 1) & 3) as TermOp;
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
            op: TermOp.Implies,
            left: p * 19 + 3,
            right: p * 41 + 7,
            rewrites: 0,
        };
        for (let step: number = 0; step < 32; step = step + 1) {
            const bias: number = (step & 1) === 0 ? TermOp.If : TermOp.Not;
            term = stepRewrite(term, step * 5 + bias);
        }
        totalRewrites = totalRewrites + term.rewrites;
        forestHash = (forestHash + term.left + (term.right << 4)) & 0x7fffffff;
    }
    return passes + ":" + totalRewrites + ":" + forestHash;
}
""",
            js_body="""
const TermOp = {
    Atom: 0,
    Not: 1,
    Implies: 2,
    If: 3,
};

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
            op: TermOp.Implies,
            left: p * 19 + 3,
            right: p * 41 + 7,
            rewrites: 0,
        };
        for (let step = 0; step < 32; step = step + 1) {
            const bias = (step & 1) === 0 ? TermOp.If : TermOp.Not;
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
            item="regexp",
            full_runs=14_000,
            smoke_runs=10,
            full_expected="14000:56000:42000:3752000",
            smoke_expected="10:40:30:2680",
            ts_body=r"""
const enum MatchKind {
    Ip = 1,
    Url = 2,
    Email = 3,
}

interface ScanTally {
    ips: number;
    urls: number;
    emails: number;
    spanChars: number;
}

function bumpTally(t: ScanTally, kind: MatchKind, width: number): ScanTally {
    const dIp: number = kind === MatchKind.Ip ? 1 : 0;
    const dUrl: number = kind === MatchKind.Url ? 1 : 0;
    const dMail: number = kind === MatchKind.Email ? 1 : 0;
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
                tally = bumpTally(tally, MatchKind.Ip, mIp[0]!.length);
            }
            const mUrl = urlRe.exec(line);
            if (mUrl !== null) {
                tally = bumpTally(tally, MatchKind.Url, mUrl[0]!.length);
            }
            const mMail = mailRe.exec(line);
            if (mMail !== null) {
                tally = bumpTally(tally, MatchKind.Email, mMail[0]!.length);
            }
        }
    }
    return batches + ":" + tally.ips + ":" + tally.emails + ":" + tally.spanChars;
}
""",
            js_body=r"""
const MatchKind = {
    Ip: 1,
    Url: 2,
    Email: 3,
};

function bumpTally(t, kind, width) {
    const dIp = kind === MatchKind.Ip ? 1 : 0;
    const dUrl = kind === MatchKind.Url ? 1 : 0;
    const dMail = kind === MatchKind.Email ? 1 : 0;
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
                tally = bumpTally(tally, MatchKind.Ip, mIp[0].length);
            }
            const mUrl = urlRe.exec(line);
            if (mUrl !== null) {
                tally = bumpTally(tally, MatchKind.Url, mUrl[0].length);
            }
            const mMail = mailRe.exec(line);
            if (mMail !== null) {
                tally = bumpTally(tally, MatchKind.Email, mMail[0].length);
            }
        }
    }
    return batches + ":" + tally.ips + ":" + tally.emails + ":" + tally.spanChars;
}
""",
        ),
        # 7. splay: generic SplayTree<V> rotations + immutable TreeDigest tracking
        TsCase(
            item="splay",
            full_runs=40_000,
            smoke_runs=8,
            full_expected="40000:512:27785936",
            smoke_expected="8:512:9052",
            ts_body="""
const enum SplayAction {
    Inserted = 1,
    Replaced = 2,
}

interface TreeDigest {
    ops: number;
    rotations: number;
    hash: number;
}

class SplayNode<V> {
    public key: number;
    public value: V;
    public left: SplayNode<V> | null = null;
    public right: SplayNode<V> | null = null;
    constructor(key: number, value: V) {
        this.key = key;
        this.value = value;
    }
}

class SplayTree<V> {
    private root: SplayNode<V> | null = null;
    public size: number = 0;

    public splay(key: number): number {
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

    public upsert(key: number, value: V): SplayAction {
        if (this.root === null) {
            this.root = new SplayNode<V>(key, value);
            this.size = 1;
            return SplayAction.Inserted;
        }
        this.splay(key);
        const r: SplayNode<V> = this.root!;
        if (r.key === key) {
            r.value = value;
            return SplayAction.Replaced;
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
        return SplayAction.Inserted;
    }

    public rootKey(): number {
        return this.root !== null ? this.root.key : -1;
    }
}

function recordSplay(d: TreeDigest, steps: number, key: number, action: SplayAction): TreeDigest {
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
        const act: SplayAction = tree.upsert(key, i);
        digest = recordSplay(digest, steps, tree.rootKey(), act);
    }
    return digest.ops + ":" + tree.size + ":" + digest.hash;
}
""",
            js_body="""
const SplayAction = {
    Inserted: 1,
    Replaced: 2,
};

class SplayNode {
    constructor(key, value) {
        this.key = key;
        this.value = value;
        this.left = null;
        this.right = null;
    }
}

class SplayTree {
    constructor() {
        this.root = null;
        this.size = 0;
    }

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
            return SplayAction.Inserted;
        }
        this.splay(key);
        const r = this.root;
        if (r.key === key) {
            r.value = value;
            return SplayAction.Replaced;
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
        return SplayAction.Inserted;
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
        # 8. navier-stokes: 2D incompressible fluid solver + CellProbe flux reduction
        TsCase(
            item="navier-stokes",
            full_runs=90,
            smoke_runs=2,
            full_expected="90:51840:29881",
            smoke_expected="2:1152:488",
            ts_body="""
const enum GridSpec {
    N = 24,
    Stride = 26,
    Size = 676,
    Relax = 6,
}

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
    for (let k: number = 0; k < GridSpec.Relax; k = k + 1) {
        for (let j: number = 1; j <= GridSpec.N; j = j + 1) {
            const row: number = j * GridSpec.Stride;
            for (let i: number = 1; i <= GridSpec.N; i = i + 1) {
                const idx: number = row + i;
                x[idx] = (x0[idx]! + a * (
                    x[idx - 1]! + x[idx + 1]! +
                    x[idx - GridSpec.Stride]! + x[idx + GridSpec.Stride]!
                )) * c;
            }
        }
    }
}

function runNavierStokes(steps: number): string {
    const u: Float64Array = new Float64Array(GridSpec.Size);
    const v: Float64Array = new Float64Array(GridSpec.Size);
    const u0: Float64Array = new Float64Array(GridSpec.Size);
    const v0: Float64Array = new Float64Array(GridSpec.Size);
    const dens: Float64Array = new Float64Array(GridSpec.Size);
    const dens0: Float64Array = new Float64Array(GridSpec.Size);

    let probe: FluxProbe = { samples: 0, ke: 0.0, mass: 0.0, vort: 0.0 };
    for (let s: number = 0; s < steps; s = s + 1) {
        const emitter: number = 12 * GridSpec.Stride + 12;
        dens0[emitter] = 25.0;
        u0[emitter] = 4.5;
        v0[emitter] = -2.25;
        diffuse(u, u0, 0.02);
        diffuse(v, v0, 0.02);
        diffuse(dens, dens0, 0.01);
        for (let j: number = 1; j <= GridSpec.N; j = j + 1) {
            const row: number = j * GridSpec.Stride;
            for (let i: number = 1; i <= GridSpec.N; i = i + 1) {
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
const GridSpec = {
    N: 24,
    Stride: 26,
    Size: 676,
    Relax: 6,
};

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
    for (let k = 0; k < GridSpec.Relax; k = k + 1) {
        for (let j = 1; j <= GridSpec.N; j = j + 1) {
            const row = j * GridSpec.Stride;
            for (let i = 1; i <= GridSpec.N; i = i + 1) {
                const idx = row + i;
                x[idx] = (x0[idx] + a * (
                    x[idx - 1] + x[idx + 1] +
                    x[idx - GridSpec.Stride] + x[idx + GridSpec.Stride]
                )) * c;
            }
        }
    }
}

function runNavierStokes(steps) {
    const u = new Float64Array(GridSpec.Size);
    const v = new Float64Array(GridSpec.Size);
    const u0 = new Float64Array(GridSpec.Size);
    const v0 = new Float64Array(GridSpec.Size);
    const dens = new Float64Array(GridSpec.Size);
    const dens0 = new Float64Array(GridSpec.Size);

    let probe = { samples: 0, ke: 0.0, mass: 0.0, vort: 0.0 };
    for (let s = 0; s < steps; s = s + 1) {
        const emitter = 12 * GridSpec.Stride + 12;
        dens0[emitter] = 25.0;
        u0[emitter] = 4.5;
        v0[emitter] = -2.25;
        diffuse(u, u0, 0.02);
        diffuse(v, v0, 0.02);
        diffuse(dens, dens0, 0.01);
        for (let j = 1; j <= GridSpec.N; j = j + 1) {
            const row = j * GridSpec.Stride;
            for (let i = 1; i <= GridSpec.N; i = i + 1) {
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


def _build_memory_cases() -> list[TsCase]:
    return [
        # 1. packed-cloud: 300k resident Vec3 + mixed 5-field Entity records
        TsCase(
            item="packed-cloud",
            prefix="ts-mem",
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
        # 2. nested-state: 300k nested immutable state-tree updates + nested field borrows
        TsCase(
            item="nested-state",
            prefix="ts-mem",
            full_runs=300_000,
            smoke_runs=64,
            full_expected="300000:900000:1857363824",
            smoke_expected="64:192:6432",
            ts_body="""
interface User {
    x: number;
    y: number;
    score: number;
}

interface AppState {
    tick: number;
    user: User;
}

function bumpScore(state: AppState): AppState {
    return {
        ...state,
        tick: state.tick + 1,
        user: {
            ...state.user,
            score: (state.user.score + 3) & 0x3fffff,
        },
    };
}

function readScore(state: AppState): number {
    const u = state.user;
    return u.x + u.y + u.score;
}

function runNestedState(n: number): string {
    let state: AppState = { tick: 0, user: { x: 1, y: 2, score: 0 } };
    let total: number = 0;
    for (let i: number = 0; i < n; i = i + 1) {
        state = bumpScore(state);
        total = (total + readScore(state)) & 0x7fffffff;
    }
    return state.tick + ":" + state.user.score + ":" + total;
}
""",
            js_body="""
function bumpScore(state) {
    return {
        ...state,
        tick: state.tick + 1,
        user: {
            ...state.user,
            score: (state.user.score + 3) & 0x3fffff,
        },
    };
}

function readScore(state) {
    const u = state.user;
    return u.x + u.y + u.score;
}

function runNestedState(n) {
    let state = { tick: 0, user: { x: 1, y: 2, score: 0 } };
    let total = 0;
    for (let i = 0; i < n; i = i + 1) {
        state = bumpScore(state);
        total = (total + readScore(state)) & 0x7fffffff;
    }
    return state.tick + ":" + state.user.score + ":" + total;
}
""",
        ),
        # 3. particle-sim: 250k 4-field ReusePackedStruct + SROA delta vectors
        TsCase(
            item="particle-sim",
            prefix="ts-mem",
            full_runs=250_000,
            smoke_runs=64,
            full_expected="250000:750000:1096291128",
            smoke_expected="64:192:1032672",
            ts_body="""
interface Particle {
    x: number;
    y: number;
    vx: number;
    vy: number;
}

function stepParticle(p: Particle, dt: number): Particle {
    const d = { dx: p.vx * dt, dy: p.vy * dt };
    return {
        x: p.x + d.dx,
        y: p.y + d.dy,
        vx: p.vx,
        vy: (p.vy - dt) & 0xffff,
    };
}

function runParticleSim(n: number): string {
    let p: Particle = { x: 0, y: 0, vx: 3, vy: 500 };
    let acc: number = 0;
    for (let i: number = 0; i < n; i = i + 1) {
        p = stepParticle(p, 1);
        acc = (acc + ((p.x + p.y + p.vx + p.vy) | 0)) & 0x7fffffff;
    }
    return n + ":" + (p.x | 0) + ":" + acc;
}
""",
            js_body="""
function stepParticle(p, dt) {
    const d = { dx: p.vx * dt, dy: p.vy * dt };
    return {
        x: p.x + d.dx,
        y: p.y + d.dy,
        vx: p.vx,
        vy: (p.vy - dt) & 0xffff,
    };
}

function runParticleSim(n) {
    let p = { x: 0, y: 0, vx: 3, vy: 500 };
    let acc = 0;
    for (let i = 0; i < n; i = i + 1) {
        p = stepParticle(p, 1);
        acc = (acc + ((p.x + p.y + p.vx + p.vy) | 0)) & 0x7fffffff;
    }
    return n + ":" + (p.x | 0) + ":" + acc;
}
""",
        ),
    ]


ENTRY_FN = {
    "richards": "runRichards",
    "deltablue": "runDeltaBlue",
    "crypto": "runCrypto",
    "raytrace": "runRayTrace",
    "earley-boyer": "runEarleyBoyer",
    "regexp": "runRegExpSuite",
    "splay": "runSplay",
    "navier-stokes": "runNavierStokes",
    "packed-cloud": "runPackedCloud",
    "nested-state": "runNestedState",
    "particle-sim": "runParticleSim",
}


def render_case(case: TsCase, edition: str, smoke: bool) -> tuple[str, str, int]:
    if edition not in ("ts", "js"):
        raise ValueError(f"unsupported edition: {edition}")
    runs = case.smoke_runs if smoke else case.full_runs
    expected_payload = case.smoke_expected if smoke else case.full_expected
    expected = f"{MARKER}:{case.case_name}:{expected_payload}\n"
    body = case.ts_body if edition == "ts" else case.js_body
    fn = ENTRY_FN[case.item]
    driver = (
        f"const __actual = {fn}({runs});\n"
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
    group = getattr(args, "group", "v8")
    selected: list[TsCase] = []
    if group in ("v8", "all"):
        selected.extend(_build_cases())
    if group in ("memory", "all"):
        selected.extend(_build_memory_cases())
    workloads = []
    for case in selected:
        text, expected, runs = render_case(case, args.edition, args.smoke)
        path = output / f"{case.case_name}{ext}"
        path.write_text(text)
        workloads.append({
            "case": case.case_name,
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
            "suite": f"ts-v8 ({args.edition} edition)",
            "edition": args.edition,
            "smoke": args.smoke,
            "generator": "scripts/benchmark/oxbench/ts_suite.py",
            "generator_sha256": digest(__file__),
            "workloads": {"workloads": workloads},
        }
    }
    (output / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")
    print(f"{len(workloads)} {args.edition} workloads in {output}")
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


def table(args: argparse.Namespace) -> int:
    merged: dict[tuple[str, str], dict[str, float]] = {}
    engines: list[str] = []
    cases: list[str] = []
    for res_path in args.results:
        data = json.loads(res_path.read_text())
        for s in data["samples"]:
            if s["case"] not in cases:
                cases.append(s["case"])
            if s["engine"] not in engines:
                engines.append(s["engine"])
        merged.update(_load_medians(res_path))

    ref = args.reference
    if ref not in engines:
        raise ValueError(f"reference engine {ref!r} not in {engines}")
    others = [e for e in engines if e != ref]
    has_instr = any("instr" in m for m in merged.values())
    has_mem = any("footprint_kib" in m for m in merged.values())

    headers = ["Workload"]
    for e in engines:
        headers.append(f"{e} ms")
        if has_instr:
            headers.append(f"{e} M-instr")
        if has_mem:
            headers.append(f"{e} KiB")
    for e in others:
        headers.append(f"{e}/{ref} time")
        if has_instr:
            headers.append(f"{e}/{ref} instr")
        if has_mem:
            headers.append(f"{e}/{ref} mem")

    lines = [
        "| " + " | ".join(headers) + " |",
        "| --- |" + " ---: |" * (len(headers) - 1),
    ]
    ratios: dict[tuple[str, str], list[float]] = {}
    for c in cases:
        row = [c]
        ref_m = merged.get((c, ref))
        for e in engines:
            m = merged.get((c, e))
            if not m:
                row.append("fail")
                if has_instr:
                    row.append("–")
                if has_mem:
                    row.append("–")
            else:
                row.append(f"{m['wall_ms']:.1f}")
                if has_instr:
                    row.append(f"{m['instr'] / 1e6:.2f}" if "instr" in m else "–")
                if has_mem:
                    row.append(f"{m['footprint_kib']:,.0f}" if "footprint_kib" in m else "–")
        for e in others:
            m = merged.get((c, e))
            if not m or not ref_m:
                row.extend(["–"] * (1 + int(has_instr) + int(has_mem)))
                continue
            tr = m["wall_ms"] / ref_m["wall_ms"]
            ratios.setdefault((e, "time"), []).append(tr)
            row.append(f"×{tr:.4f}")
            if has_instr:
                if "instr" in m and "instr" in ref_m:
                    ir = m["instr"] / ref_m["instr"]
                    ratios.setdefault((e, "instr"), []).append(ir)
                    row.append(f"×{ir:.4f}")
                else:
                    row.append("–")
            if has_mem:
                if "footprint_kib" in m and "footprint_kib" in ref_m:
                    mr = m["footprint_kib"] / ref_m["footprint_kib"]
                    ratios.setdefault((e, "mem"), []).append(mr)
                    row.append(f"×{mr:.3f}")
                else:
                    row.append("–")
        lines.append("| " + " | ".join(row) + " |")

    lines.append("")
    for e in others:
        parts = []
        for metric, fmt in (("time", "×{:.4f}"), ("instr", "×{:.4f}"), ("mem", "×{:.3f}")):
            vals = ratios.get((e, metric))
            if vals:
                parts.append(f"{metric} {fmt.format(_geomean(vals))} ({len(vals)} cases)")
        if parts:
            lines.append(f"- `{e} / {ref}` geomean: " + ", ".join(parts))

    text = "\n".join(lines)
    if args.markdown:
        args.markdown.write_text(text + "\n")
    print(text)
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(prog="bench.py ts-suite", description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    b = sub.add_parser("build", help="emit paired ts-v8 / ts-mem workloads (.ts or .js) and manifest.json")
    b.add_argument("--edition", choices=("ts", "js"), default="ts",
                   help="ts: direct TypeScript sources; js: paired transpiled JS baseline")
    b.add_argument("--group", choices=("v8", "memory", "all"), default="v8",
                   help="v8: 8 ts-v8 cases (default); memory: 3 RSS/heap cases; all: all 11")
    b.add_argument("--smoke", action="store_true", help="emit small iteration counts for fast verification")
    b.add_argument("--oracle", help="optional JS/TS engine binary to verify expected outputs at build time")
    b.add_argument("--output", type=Path, required=True, help="new output directory")

    t = sub.add_parser("table", help="tabulate wall time, instructions, and memory across bench.py run results")
    t.add_argument("results", nargs="+", type=Path, help="one or more results.json files from bench.py run")
    t.add_argument("--reference", required=True, help="reference engine name")
    t.add_argument("--markdown", type=Path, help="optional path to write Markdown output")

    args = parser.parse_args(argv)
    return build(args) if args.command == "build" else table(args)
