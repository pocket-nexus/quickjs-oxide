// Factory glyph image lookup tables for M5Stack StopWatch (`stopwatch.pkb`).
// Pre-resolves every factory glyph PNG handle from `ui.__textures` once at startup
// so per-frame glyph rendering performs zero string concatenations and zero heap allocations.

import { initPocketTextures, resolvePocketTexture } from "../../src/index";

// Map ASCII codepoint (0..127) -> compact slot index for M28 / M48 / C108
// M28 glyph set: '-' (45), '.' (46), '0'..'9' (48..57), ':' (58), 'A' (65), 'L' (76), 'O' (79), 'P' (80)
const M28_CPS = [45, 46, 48, 49, 50, 51, 52, 53, 54, 55, 56, 57, 58, 65, 76, 79, 80];
const M28_HEX = [
  "2d", "2e", "30", "31", "32", "33", "34", "35", "36", "37", "38", "39", "3a", "41", "4c", "4f", "50",
];
export const M28_L = [1, 5, 1, 2, 2, 1, 1, 1, 1, 1, 1, 1, 5, 1, 3, 1, 2];
export const M28_T = [15, 20, 5, 5, 5, 5, 5, 5, 4, 5, 5, 5, 10, 5, 5, 5, 5];
export const M28_W = [16, 8, 16, 16, 16, 16, 16, 16, 16, 16, 16, 16, 8, 16, 16, 16, 16];
export const M28_H = [4, 8, 32, 32, 32, 32, 32, 32, 32, 32, 32, 32, 16, 32, 32, 32, 32];

export const M28_CP_TO_IDX = new Int32Array(128).fill(-1);
for (let i = 0; i < M28_CPS.length; i = i + 1) {
  M28_CP_TO_IDX[M28_CPS[i]] = i;
}

// 4 M28 palettes: 0=white ('w'), 1=clock blue ('c'), 2=classic dial ('d'), 3=lap ('l')
export const M28_TEX_W = new Int32Array(M28_CPS.length).fill(-1);
export const M28_TEX_C = new Int32Array(M28_CPS.length).fill(-1);
export const M28_TEX_D = new Int32Array(M28_CPS.length).fill(-1);
export const M28_TEX_L = new Int32Array(M28_CPS.length).fill(-1);

// M48 elapsed glyph set: '.' (46), '1'..'9' (49..57), ':' (58), 'O' (79)
const M48_CPS = [46, 49, 50, 51, 52, 53, 54, 55, 56, 57, 58, 79];
const M48_HEX = ["2e", "31", "32", "33", "34", "35", "36", "37", "38", "39", "3a", "4f"];
export const M48_L = [10, 3, 3, 3, 2, 3, 3, 2, 2, 3, 10, 2];
export const M48_T = [34, 8, 8, 8, 8, 8, 6, 8, 8, 8, 17, 8];
export const M48_W = [16, 32, 32, 32, 32, 32, 32, 32, 32, 32, 16, 32];
export const M48_H = [16, 64, 64, 64, 64, 64, 64, 64, 64, 64, 32, 64];

export const M48_CP_TO_IDX = new Int32Array(128).fill(-1);
for (let i = 0; i < M48_CPS.length; i = i + 1) {
  M48_CP_TO_IDX[M48_CPS[i]] = i;
}
export const M48_TEX_L = new Int32Array(M48_CPS.length).fill(-1);

// C108 large Commissioner 108px glyphs: '(' (40), '0'..'9' (48..57), ':' (58)
// Indices: 0='(', 1='0'..10='9', 11=':'
const C108_CPS = [40, 48, 49, 50, 51, 52, 53, 54, 55, 56, 57, 58];
const C108_HEX = ["28", "30", "31", "32", "33", "34", "35", "36", "37", "38", "39", "3a"];
export const C108_ADV = [43, 71, 47, 61, 62, 65, 62, 66, 58, 66, 66, 27];
export const C108_L = [5, 5, 3, 4, 4, 3, 4, 5, 2, 5, 5, 5];
export const C108_T0 = [0, 8, 9, 8, 8, 9, 9, 8, 9, 8, 8, 29];
export const C108_W0 = [64, 64, 64, 64, 64, 64, 64, 64, 64, 64, 64, 32];
export const C108_H0 = [128, 64, 64, 64, 64, 64, 64, 64, 64, 64, 64, 64];
export const C108_T1 = [0, 72, 73, 72, 72, 73, 73, 72, 73, 72, 72, 0];

export const C108_CP_TO_IDX = new Int32Array(128).fill(-1);
for (let i = 0; i < C108_CPS.length; i = i + 1) {
  C108_CP_TO_IDX[C108_CPS[i]] = i;
}
// 10 themes x 12 glyphs (top half + bottom half)
export const C108_TEX0 = new Int32Array(10 * 12).fill(-1);
export const C108_TEX1 = new Int32Array(10 * 12).fill(-1);

// C64 number-flow strip glyphs: 10 themes x 10 digits ('0'..'9')
export const C64_TEX = new Int32Array(10 * 10).fill(-1);
export const C64_DIGIT_L = [7, 12, 9, 9, 7, 9, 9, 9, 9, 9];
export const C64_DIGIT_W = [64, 32, 32, 32, 64, 32, 64, 32, 64, 64];
export const C64_ROW_ORDER = [9, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 0];
export const C64_ROW_TOP = [8, 74, 141, 206, 272, 339, 405, 470, 537, 602, 668, 734];

// BigNumber face: 4 palettes x 4 positions x 10 digits
export const BN_TEX = new Int32Array(4 * 4 * 10).fill(-1);

// Named static factory images
export const LAUNCHER_ICON_TEX = new Int32Array(9).fill(-1);
export let TEX_ARROW_L: number = -1;
export let TEX_ARROW_R: number = -1;
export let TEX_GUIDE_0: number = -1;
export let TEX_GUIDE_1: number = -1;
export let TEX_GUIDE_2: number = -1;
export let TEX_GUIDE_3: number = -1;
export let TEX_HAND_HOUR: number = -1;
export let TEX_HAND_MIN: number = -1;
export let TEX_HAND_SEC: number = -1;
export let TEX_BAT_LIGHTNING: number = -1;
export let TEX_ALARM_ICON: number = -1;
export let TEX_WHEEL_PTR: number = -1;

const LAUNCHER_ICON_FILES = [
  "images/fluidbox_icon.png",
  "images/icon_clock.png",
  "images/icon_watch_face.png",
  "images/icon_stopwatch.png",
  "images/icon_badge.png",
  "images/icon_imu.png",
  "images/icon_fft.png",
  "images/icon_lucky_wheel.png",
  "images/icon_setup.png",
];

export function initFactoryTextures(): void {
  initPocketTextures();

  for (let i = 0; i < 9; i = i + 1) {
    LAUNCHER_ICON_TEX[i] = resolvePocketTexture(LAUNCHER_ICON_FILES[i]);
  }
  TEX_ARROW_L = resolvePocketTexture("images/icon_indicator_left.png");
  TEX_ARROW_R = resolvePocketTexture("images/icon_indicator_right.png");
  TEX_GUIDE_0 = resolvePocketTexture("images/go_home_guide_0.png");
  TEX_GUIDE_1 = resolvePocketTexture("images/go_home_guide_1.png");
  TEX_GUIDE_2 = resolvePocketTexture("images/go_home_guide_2.png");
  TEX_GUIDE_3 = resolvePocketTexture("images/go_home_guide_3.png");
  TEX_HAND_HOUR = resolvePocketTexture("images/classic_hour_hand.png");
  TEX_HAND_MIN = resolvePocketTexture("images/classic_minute_hand.png");
  TEX_HAND_SEC = resolvePocketTexture("images/classic_second_hand.png");
  TEX_BAT_LIGHTNING = resolvePocketTexture("images/icon_bat_lightning.png");
  TEX_ALARM_ICON = resolvePocketTexture("images/alarm_icon.png");
  TEX_WHEEL_PTR = resolvePocketTexture("images/lucky_wheel_pointer.png");

  for (let i = 0; i < M28_HEX.length; i = i + 1) {
    const h = M28_HEX[i];
    M28_TEX_W[i] = resolvePocketTexture("images/gl_m28_w_" + h + ".png");
    M28_TEX_C[i] = resolvePocketTexture("images/gl_m28_c_" + h + ".png");
    M28_TEX_D[i] = resolvePocketTexture("images/gl_m28_d_" + h + ".png");
    M28_TEX_L[i] = resolvePocketTexture("images/gl_m28_l_" + h + ".png");
  }

  for (let i = 0; i < M48_HEX.length; i = i + 1) {
    M48_TEX_L[i] = resolvePocketTexture("images/gl_m48_l_" + M48_HEX[i] + ".png");
  }

  for (let t = 0; t < 10; t = t + 1) {
    for (let g = 0; g < 12; g = g + 1) {
      const h = C108_HEX[g];
      if (g === 0 || g === 11) {
        C108_TEX0[t * 12 + g] = resolvePocketTexture("images/gl_c108_t" + t + "_" + h + ".png");
        C108_TEX1[t * 12 + g] = -1;
      } else {
        C108_TEX0[t * 12 + g] = resolvePocketTexture("images/gl_c108_t" + t + "_" + h + "_0.png");
        C108_TEX1[t * 12 + g] = resolvePocketTexture("images/gl_c108_t" + t + "_" + h + "_1.png");
      }
    }
    for (let d = 0; d < 10; d = d + 1) {
      C64_TEX[t * 10 + d] = resolvePocketTexture("images/gl_c64_t" + t + "_3" + d + ".png");
    }
  }

  const maxDigits = [3, 10, 6, 10];
  for (let p = 0; p < 4; p = p + 1) {
    for (let pos = 0; pos < 4; pos = pos + 1) {
      const lim = maxDigits[pos];
      for (let d = 0; d < lim; d = d + 1) {
        BN_TEX[(p * 4 + pos) * 10 + d] = resolvePocketTexture("images/bn_" + p + pos + "_" + d + ".png");
      }
    }
  }
}

export function resolveBadgeTexture(): number {
  const g = globalThis as unknown as { ui?: { __textures?: Record<string, number> } };
  if (g && g.ui && g.ui.__textures) {
    const h = g.ui.__textures["images/badge_slot.png"];
    if (h !== undefined) return h;
  }
  return resolvePocketTexture("images/badge_slot.png");
}
