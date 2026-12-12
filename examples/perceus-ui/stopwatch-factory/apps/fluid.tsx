/** @jsxImportSource perceus-ui */
/**
 * FluidBox (`apps/stopwatch-factory/FluidView.tsx`).
 *
 * 24 particles fall towards the BMI270 gravity vector inside the round dial
 * and push each other apart so they slosh like a liquid. All particle state
 * lives in the `fluid*` workspaces; nothing is allocated per frame.
 */

import { Index, View, tx, type Draft, type Focus, type Sub } from "perceus-ui";
import type { Model } from "../model";
import { hwAx, hwAy, hwBridged, pollBoardBridge } from "../pak_bridge";
import { goHome } from "../system";
import {
  FLUID_PARTICLES,
  fluidLevel,
  fluidVx,
  fluidVy,
  fluidX,
  fluidY,
} from "../workspaces";

const CENTER = 222;
const MAX_RADIUS = 200;
const MIN_DISTANCE = 23;

export const stepFluid = tx((_m: Draft<Model>) => {
  pollBoardBridge();
  const gx = hwBridged() ? -hwAx() * 1.4 : 0.12;
  const gy = hwBridged() ? -hwAy() * 1.4 : 0.65;

  // Integrate, then bounce off the dial's rim.
  for (let i = 0; i < FLUID_PARTICLES; i++) {
    let vx = (fluidVx[i]! + gx) * 0.985;
    let vy = (fluidVy[i]! + gy) * 0.985;
    let nx = fluidX[i]! + vx;
    let ny = fluidY[i]! + vy;

    const dx = nx - CENTER;
    const dy = ny - CENTER;
    const distSq = dx * dx + dy * dy;
    if (distSq > MAX_RADIUS * MAX_RADIUS) {
      const dist = Math.sqrt(distSq);
      const ux = dx / dist;
      const uy = dy / dist;
      nx = CENTER + ux * MAX_RADIUS;
      ny = CENTER + uy * MAX_RADIUS;
      const dot = vx * ux + vy * uy;
      if (dot > 0) {
        vx = (vx - 1.65 * dot * ux) * 0.85;
        vy = (vy - 1.65 * dot * uy) * 0.85;
      }
    }

    fluidX[i] = nx;
    fluidY[i] = ny;
    fluidVx[i] = vx;
    fluidVy[i] = vy;
  }

  // Pairwise separation so particles slosh instead of stacking; then bucket speeds for colour.
  for (let i = 0; i < FLUID_PARTICLES; i++) {
    for (let j = i + 1; j < FLUID_PARTICLES; j++) {
      const dx = fluidX[j]! - fluidX[i]!;
      const dy = fluidY[j]! - fluidY[i]!;
      const d2 = dx * dx + dy * dy;
      if (d2 > 0.01 && d2 < MIN_DISTANCE * MIN_DISTANCE) {
        const d = Math.sqrt(d2);
        const push = (MIN_DISTANCE - d) * 0.45;
        const nx = dx / d;
        const ny = dy / d;
        fluidX[i] = fluidX[i]! - nx * push;
        fluidY[i] = fluidY[i]! - ny * push;
        fluidX[j] = fluidX[j]! + nx * push;
        fluidY[j] = fluidY[j]! + ny * push;
        fluidVx[i] = fluidVx[i]! - nx * push * 0.25;
        fluidVy[i] = fluidVy[i]! - ny * push * 0.25;
        fluidVx[j] = fluidVx[j]! + nx * push * 0.25;
        fluidVy[j] = fluidVy[j]! + ny * push * 0.25;
      }
    }
    const vx = fluidVx[i]!;
    const vy = fluidVy[i]!;
    const speedSq = vx * vx + vy * vy;
    fluidLevel[i] = speedSq > 36 ? 3 : speedSq > 14 ? 2 : speedSq > 3 ? 1 : 0;
  }
});

export function subscribeFluid(m: Focus<Model>, sub: Sub) {
  sub.button("A", () => goHome(m));
  sub.button("B", () => goHome(m));
  sub.frame(() => stepFluid(m));
}

export function FluidPage(props: { m: Focus<Model> }) {
  const { m } = props;
  return (
    <View
      class="absolute left-0 top-0 w-[466px] h-[466px] bg-black overflow-hidden"
      focusable
      debugName="factory-fluid"
      onLongPress={() => goHome(m)}
      onSwipe={(dir) => {
        if (dir === "up") goHome(m);
      }}
    >
      <Index each={fluidX}>
        {(x, i) => {
          const level = fluidLevel[i]!;
          return (
            <View
              class={
                level === 0
                  ? "absolute left-0 top-0 w-[22px] h-[22px] rounded-full bg-[#0A2DA5]"
                  : level === 1
                    ? "absolute left-0 top-0 w-[22px] h-[22px] rounded-full bg-[#287DEB]"
                    : level === 2
                      ? "absolute left-0 top-0 w-[22px] h-[22px] rounded-full bg-[#96CDFA]"
                      : "absolute left-0 top-0 w-[22px] h-[22px] rounded-full bg-white"
              }
              style={{ translateX: x, translateY: fluidY[i]! }}
            />
          );
        }}
      </Index>
    </View>
  );
}
