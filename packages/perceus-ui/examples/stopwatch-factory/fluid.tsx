// FluidBox 48-particle Clavet double-density SPH simulation + declarative Tailwind TSX view.

import { View, f32, tw, twVariants } from "../../src/index";
import { devAccelX, devAccelY, halVibrate } from "./device";
import { clamp, notifySwInvalidate } from "./state";

const FLUID_COUNT: number = 48;

const FLUID_LEVEL_CLS = twVariants([
  "bg-[#0a2da5]",
  "bg-[#287deb]",
  "bg-[#96cdfa]",
  "bg-[#ffffff]",
]);

const fluidPx = new Float32Array(FLUID_COUNT);
const fluidPy = new Float32Array(FLUID_COUNT);
const fluidVx = new Float32Array(FLUID_COUNT);
const fluidVy = new Float32Array(FLUID_COUNT);
const fluidOx = new Float32Array(FLUID_COUNT);
const fluidOy = new Float32Array(FLUID_COUNT);
const fluidDens = new Float32Array(FLUID_COUNT);
const fluidNear = new Float32Array(FLUID_COUNT);
const fluidLevel = new Int32Array(FLUID_COUNT);

let lastAx: number = 0;
let lastAy: number = 0;

function resetFluid(): void {
  for (let i = 0; i < FLUID_COUNT; i = i + 1) {
    const col = i & 7;
    const r = i >> 3;
    fluidPx[i] = 233.0 + (col - 3.5) * 26.0 + (r & 1) * 6.0;
    fluidPy[i] = 400.0 - r * 26.0;
    fluidVx[i] = 0;
    fluidVy[i] = 0;
    fluidOx[i] = fluidPx[i];
    fluidOy[i] = fluidPy[i];
    fluidDens[i] = 0;
    fluidNear[i] = 0;
    fluidLevel[i] = 0;
  }
}

function stepFluidSub(dt: f32, gx: f32, gy: f32): void {
  const h2: f32 = 2116.0;
  const invH: f32 = 0.02173913;
  const rest2: f32 = 8.0;
  const stiff: f32 = 0.004;
  const nearK: f32 = 0.01;
  const radius: f32 = 215.0;
  const r2Max: f32 = 46225.0;
  const invSpd: f32 = 0.006666667;

  for (let i = 0; i < FLUID_COUNT; i = i + 1) {
    const nvx: f32 = fluidVx[i] + gx * dt;
    const nvy: f32 = fluidVy[i] + gy * dt;
    fluidVx[i] = nvx;
    fluidVy[i] = nvy;
    const ox: f32 = fluidPx[i];
    const oy: f32 = fluidPy[i];
    fluidOx[i] = ox;
    fluidOy[i] = oy;
    fluidPx[i] = ox + nvx * dt;
    fluidPy[i] = oy + nvy * dt;
    fluidDens[i] = 0;
    fluidNear[i] = 0;
  }
  for (let i = 0; i < FLUID_COUNT; i = i + 1) {
    const xi: f32 = fluidPx[i];
    const yi: f32 = fluidPy[i];
    let di: f32 = fluidDens[i];
    let ni: f32 = fluidNear[i];
    for (let j = i + 1; j < FLUID_COUNT; j = j + 1) {
      const dx: f32 = fluidPx[j] - xi;
      const dy: f32 = fluidPy[j] - yi;
      const d2: f32 = dx * dx + dy * dy;
      if (d2 < h2) {
        const q: f32 = 1.0 - Math.sqrt(d2) * invH;
        const q2: f32 = q * q;
        const q3: f32 = q2 * q;
        di = di + q2;
        fluidDens[j] = fluidDens[j] + q2;
        ni = ni + q3;
        fluidNear[j] = fluidNear[j] + q3;
      }
    }
    fluidDens[i] = di;
    fluidNear[i] = ni;
  }
  for (let i = 0; i < FLUID_COUNT; i = i + 1) {
    let xi: f32 = fluidPx[i];
    let yi: f32 = fluidPy[i];
    const di: f32 = fluidDens[i];
    const ni: f32 = fluidNear[i];
    for (let j = i + 1; j < FLUID_COUNT; j = j + 1) {
      const dx: f32 = fluidPx[j] - xi;
      const dy: f32 = fluidPy[j] - yi;
      const d2: f32 = dx * dx + dy * dy;
      if (d2 < h2 && d2 > 0.0001) {
        const d: f32 = Math.sqrt(d2);
        const q: f32 = 1.0 - d * invH;
        const press: f32 = stiff * (di + fluidDens[j] - rest2) + nearK * (ni + fluidNear[j]);
        let s: f32 = press * q * 40.0;
        if (s < -3.5) s = -3.5;
        else if (s > 3.5) s = 3.5;
        const shove: f32 = s / d;
        const sx: f32 = dx * shove;
        const sy: f32 = dy * shove;
        xi = xi - sx;
        yi = yi - sy;
        fluidPx[j] = fluidPx[j] + sx;
        fluidPy[j] = fluidPy[j] + sy;
      }
    }
    fluidPx[i] = xi;
    fluidPy[i] = yi;
  }
  const settle: f32 = 0.985 / dt;
  for (let i = 0; i < FLUID_COUNT; i = i + 1) {
    const dx: f32 = fluidPx[i] - 233.0;
    const dy: f32 = fluidPy[i] - 233.0;
    const d2: f32 = dx * dx + dy * dy;
    if (d2 > r2Max) {
      const sc: f32 = radius / Math.sqrt(d2);
      fluidPx[i] = 233.0 + dx * sc;
      fluidPy[i] = 233.0 + dy * sc;
    }
    const nvx: f32 = (fluidPx[i] - fluidOx[i]) * settle;
    const nvy: f32 = (fluidPy[i] - fluidOy[i]) * settle;
    fluidVx[i] = nvx;
    fluidVy[i] = nvy;
    const spd: f32 = Math.sqrt(nvx * nvx + nvy * nvy);
    let lv: number = Math.round(spd * invSpd) | 0;
    if (lv < 0) lv = 0;
    else if (lv > 3) lv = 3;
    fluidLevel[i] = lv;
  }
}

function fluidImpulse(x: f32, y: f32): void {
  const invR: f32 = 1.0 / 142.0;
  let moved = false;
  for (let i = 0; i < FLUID_COUNT; i = i + 1) {
    const dx: f32 = fluidPx[i] - x;
    const dy: f32 = fluidPy[i] - y;
    const d: f32 = Math.sqrt(dx * dx + dy * dy);
    if (d < 142.0 && d > 0.5) {
      const k: f32 = 1.0 - d * invR;
      const str: f32 = (900.0 * k * k) / d;
      fluidVx[i] = fluidVx[i] + dx * str;
      fluidVy[i] = fluidVy[i] + dy * str;
      moved = true;
    }
  }
  if (moved) {
    halVibrate(45, 70);
    notifySwInvalidate();
  }
}

export function enterFluidPage(): void {
  resetFluid();
}

export function resetFluidByKey(): void {
  resetFluid();
}

export function stepFluidFrame(dt: number): void {
  const subDt: f32 = clamp(dt, 0, 0.05) * 0.5;
  if (subDt > 0) {
    const ax: f32 = -devAccelX;
    const ay: f32 = -devAccelY;
    const prevAx: f32 = lastAx;
    const prevAy: f32 = lastAy;
    const gx: f32 = ax * 900.0 + (ax - prevAx) * 4000.0;
    const gy: f32 = ay * 900.0 + (ay - prevAy) * 4000.0;
    stepFluidSub(subDt, gx, gy);
    stepFluidSub(subDt, gx, gy);
    lastAx = ax;
    lastAy = ay;
  }
}

export function FluidPage() {
  return (
    <View
      class="absolute inset-0 w-[466] h-[466] bg-[#000000] contain-strict"
      onPanStart={(ev) => fluidImpulse(ev.x, ev.y)}
    >
      {fluidLevel.map((lvl, i) => (
        <View
          class={tw("absolute left-0 top-0 w-[22] h-[22] rounded-full", FLUID_LEVEL_CLS[lvl])}
          style={{
            translateX: ((fluidPx[i] + 0.5) | 0) - 11,
            translateY: ((fluidPy[i] + 0.5) | 0) - 11,
          }}
          hitPass={1}
        />
      ))}
    </View>
  );
}
