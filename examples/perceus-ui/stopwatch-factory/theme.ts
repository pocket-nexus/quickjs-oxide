/**
 * M5Stack StopWatch (C152) 466x466 Round AMOLED Theme & Palette Constants.
 *
 * Pure constant declarations — zero module-level mutable state.
 */

import { defineTheme } from "perceus-ui";

export const WATCH_VIEWPORT = {
  w: 466,
  h: 466,
} as const;

export type WatchPaletteId = "ice" | "cyan" | "amber" | "emerald";

export interface WatchPaletteSpec {
  readonly id: WatchPaletteId;
  readonly label: string;
  readonly accentTextClass: string;
  readonly accentBgClass: string;
  readonly pillBgClass: string;
}

export const WATCH_PALETTES: readonly WatchPaletteSpec[] = [
  {
    id: "ice",
    label: "Ice White",
    accentTextClass: "text-[#d8f2ff]",
    accentBgClass: "bg-[#38bdf8]",
    pillBgClass: "bg-[#1e293b]",
  },
  {
    id: "cyan",
    label: "Cyber Cyan",
    accentTextClass: "text-[#38bdf8]",
    accentBgClass: "bg-[#0284c7]",
    pillBgClass: "bg-[#0c4a6e]",
  },
  {
    id: "amber",
    label: "Solar Amber",
    accentTextClass: "text-[#fbbf24]",
    accentBgClass: "bg-[#d97706]",
    pillBgClass: "bg-[#451a03]",
  },
  {
    id: "emerald",
    label: "Pulse Green",
    accentTextClass: "text-[#34d399]",
    accentBgClass: "bg-[#059669]",
    pillBgClass: "bg-[#064e3b]",
  },
];

export function getPaletteSpec(id: WatchPaletteId): WatchPaletteSpec {
  for (let i = 0; i < WATCH_PALETTES.length; i++) {
    if (WATCH_PALETTES[i]!.id === id) return WATCH_PALETTES[i]!;
  }
  return WATCH_PALETTES[0]!;
}

export const stopwatchTheme = defineTheme({
  colors: {
    amoledBlack: "#000000",
    dialSurface: "#0b1120",
    dialRing: "#1e293b",
    keyAYellow: "#eab308",
    keyBBlue: "#3b82f6",
  },
  spacing: {
    safeInset: 36,
    dialSize: 466,
  },
  gestures: {
    slopPx: 8,
    longPressMs: 500,
    swipeMinDistancePx: 36,
    swipeMinVelocity: 0.25,
  },
});
