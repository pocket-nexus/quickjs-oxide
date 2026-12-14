/**
 * Numeric workspaces (`buffer(...)`) for the two 60 Hz visualisations.
 *
 * Particle and spectrum data change every frame, so they live outside the model
 * tree in fixed-length typed arrays: no per-frame object allocation, and the
 * interface still follows them because workspaces are tracked state.
 */

import { buffer } from "perceus-ui";

export const FLUID_PARTICLES = 24;

export const fluidX = buffer(Float32Array, FLUID_PARTICLES);
export const fluidY = buffer(Float32Array, FLUID_PARTICLES);
export const fluidVx = buffer(Float32Array, FLUID_PARTICLES);
export const fluidVy = buffer(Float32Array, FLUID_PARTICLES);
/** Speed bucket `0..3` used to pick the particle colour. */
export const fluidLevel = buffer(Float32Array, FLUID_PARTICLES);

export const FFT_BARS = 40;

const DEG = Math.PI / 180;

/** Static radial bar geometry (constant after init, so kept out of dirty-bit tracking). */
export const fftAngle = new Float32Array(FFT_BARS);
export const fftUnitX = new Float32Array(FFT_BARS);
export const fftUnitY = new Float32Array(FFT_BARS);

export const fftLen = buffer(Float32Array, FFT_BARS);
/** Energy bucket `0..7` used to pick the bar colour. */
export const fftLevel = buffer(Float32Array, FFT_BARS);

/** Lays the particles out on a 6x4 grid with a little initial motion. */
export function resetFluid(): void {
  for (let i = 0; i < FLUID_PARTICLES; i++) {
    fluidX[i] = 130 + (i % 6) * 36;
    fluidY[i] = 150 + Math.floor(i / 6) * 36;
    fluidVx[i] = ((i % 5) - 2) * 0.9;
    fluidVy[i] = ((i % 3) - 1) * 0.8;
    fluidLevel[i] = i % 4;
  }
}

/** Spreads the bars evenly around the circle, starting at 12 o'clock. */
export function resetFft(): void {
  for (let i = 0; i < FFT_BARS; i++) {
    const angle = i * (360 / FFT_BARS) - 90;
    const rad = angle * DEG;
    fftAngle[i] = angle;
    fftUnitX[i] = 0.5 * (Math.cos(rad) - 1);
    fftUnitY[i] = 0.5 * Math.sin(rad);
    fftLen[i] = 76;
    fftLevel[i] = 0;
  }
}
