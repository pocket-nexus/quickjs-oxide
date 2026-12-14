/**
 * Perceus-UI v1 Shared Browser DOM Adapter & Pure Browser JS Runner (`perceus-ui/browser`).
 *
 * Completely decoupled from `kernel/*` AOT bundles:
 * 1. `parseTailwindClassToCss` & `abgrToCssColor`: PocketJS / Tailwind utility mapper.
 * 2. `createBrowserDomHost`: Retained DOM scene host implementing both `PuiHostUi`
 *    (for pure browser JS execution) and `wasmCallbacks` (for Rust `JsCallbackUiBackend`).
 * 3. `BrowserInputController`: Pointer, touch, wheel-to-pan, and hardware button sampler.
 * 4. `mountBrowserApp`: Linear Application Protocol v1 `requestAnimationFrame` runner
 *    with genuine idle-frame skipping, port delivery wakeups, and DevTools telemetry.
 */

import {
  CMD_DESTROY_NODE,
  CMD_INSERT_BEFORE,
  CMD_REMOVE_CHILD,
  CMD_SET_ACTIVE,
  CMD_SET_FOCUS,
  CMD_SET_IMAGE,
  CMD_SET_PROP,
  CMD_SET_STYLE,
  CMD_SET_TEXT,
  NODE_IMAGE,
  NODE_SURFACE,
  NODE_TEXT,
  NODE_VIEW,
  PRE_FLAG_CHECKPOINT,
  PRE_FLAG_STEP,
  PRE_FLAG_VIEW,
  ROOT_NODE_ID,
} from "./kernel/constants";
import {
  type FrameCostMetrics,
  __pui_getFrameCost,
  canonicalizeClassNames,
} from "./kernel/host_ops";
import {
  BTN,
  PROP_ID,
  __pui_enableTreeTracking,
  __pui_getNodeDebugName,
  packTouchWord,
  resolveButtonMask,
} from "./kernel/node_tree";
import { __pui_hasPendingDeliveries, __pui_setPortHooks } from "./kernel/ports";
import { __pui_resetAllKernelState, createMountedProtocolApp } from "./kernel/runtime";
import type {
  AppDefinition,
  HitRect,
  PortImplementation,
  PuiHostUi,
  PuiMountedApp,
} from "./types";

export { BTN, PROP_ID, packTouchWord, resolveButtonMask };

// ---------------------------------------------------------------------------
// Minimal Structural DOM Interfaces (Compatible with Browser DOM & Test Mocks)
// ---------------------------------------------------------------------------

export interface BrowserDomRect {
  readonly left: number;
  readonly top: number;
  readonly width: number;
  readonly height: number;
  readonly right?: number;
  readonly bottom?: number;
}

export interface BrowserDomStyle {
  cssText: string;
  setProperty(name: string, value: string | null): void;
  removeProperty?(name: string): string;
  [prop: string]: any;
}

export interface BrowserDomElement {
  readonly tagName: string;
  readonly dataset: Record<string, string | undefined>;
  readonly style: BrowserDomStyle;
  readonly ownerDocument: BrowserDocumentLike | null;
  readonly parentElement?: BrowserDomElement | null;
  readonly parentNode?: BrowserDomElement | null;
  readonly firstChild?: BrowserDomElement | null;
  textContent: string | null;
  appendChild(child: any): any;
  insertBefore(child: any, anchor: any): any;
  removeChild(child: any): any;
  remove?(): void;
  getBoundingClientRect(): BrowserDomRect;
  addEventListener?(type: string, listener: (ev: any) => void, options?: any): void;
  removeEventListener?(type: string, listener: (ev: any) => void, options?: any): void;
  setPointerCapture?(pointerId: number): void;
  releasePointerCapture?(pointerId: number): void;
}

export interface BrowserDocumentLike {
  createElement(tagName: string): any;
  elementsFromPoint?(x: number, y: number): readonly any[];
}

export interface StylesJsonEntry {
  readonly id: number;
  readonly classes: string;
}

export interface StylesJsonImageEntry {
  readonly id: number;
  readonly path: string;
}

export interface StylesJsonDocument {
  readonly version?: number;
  readonly styles: readonly StylesJsonEntry[];
  readonly images?: readonly StylesJsonImageEntry[];
}

// ---------------------------------------------------------------------------
// 1. PocketJS / Tailwind Utility Class Mapper & ABGR Color Conversion
// ---------------------------------------------------------------------------

export interface ParsedTailwindStyle {
  readonly base: Record<string, string>;
  readonly active: Record<string, string>;
  readonly focus: Record<string, string>;
}

const TAILWIND_PALETTE: Readonly<Record<string, Readonly<Record<string, string>>>> = {
  slate: {
    "50": "#f8fafc",
    "100": "#f1f5f9",
    "200": "#e2e8f0",
    "300": "#cbd5e1",
    "400": "#94a3b8",
    "500": "#64748b",
    "600": "#475569",
    "700": "#334155",
    "800": "#1e293b",
    "900": "#0f172a",
    "950": "#020617",
  },
  gray: {
    "50": "#f9fafb",
    "100": "#f3f4f6",
    "200": "#e5e7eb",
    "300": "#d1d5db",
    "400": "#9ca3af",
    "500": "#6b7280",
    "600": "#4b5563",
    "700": "#374151",
    "800": "#1f2937",
    "900": "#111827",
    "950": "#030712",
  },
  zinc: {
    "50": "#fafafa",
    "100": "#f4f4f5",
    "200": "#e4e4e7",
    "300": "#d4d4d8",
    "400": "#a1a1aa",
    "500": "#71717a",
    "600": "#52525b",
    "700": "#3f3f46",
    "800": "#27272a",
    "900": "#18181b",
    "950": "#09090b",
  },
  neutral: {
    "50": "#fafafa",
    "100": "#f5f5f5",
    "200": "#e5e5e5",
    "300": "#d4d4d4",
    "400": "#a3a3a3",
    "500": "#737373",
    "600": "#525252",
    "700": "#404040",
    "800": "#262626",
    "900": "#171717",
    "950": "#0a0a0a",
  },
  red: {
    "50": "#fef2f2",
    "100": "#fee2e2",
    "200": "#fecaca",
    "300": "#fca5a5",
    "400": "#f87171",
    "500": "#ef4444",
    "600": "#dc2626",
    "700": "#b91c1c",
    "800": "#991b1b",
    "900": "#7f1d1d",
    "950": "#450a0a",
  },
  orange: {
    "50": "#fff7ed",
    "100": "#ffedd5",
    "200": "#fed7aa",
    "300": "#fdba74",
    "400": "#fb923c",
    "500": "#f97316",
    "600": "#ea580c",
    "700": "#c2410c",
    "800": "#9a3412",
    "900": "#7c2d12",
    "950": "#431407",
  },
  amber: {
    "50": "#fffbeb",
    "100": "#fef3c7",
    "200": "#fde68a",
    "300": "#fcd34d",
    "400": "#fbbf24",
    "500": "#f59e0b",
    "600": "#d97706",
    "700": "#b45309",
    "800": "#92400e",
    "900": "#78350f",
    "950": "#451a03",
  },
  yellow: {
    "50": "#fefce8",
    "100": "#fef9c3",
    "200": "#fef08a",
    "300": "#fde047",
    "400": "#facc15",
    "500": "#eab308",
    "600": "#ca8a04",
    "700": "#a16207",
    "800": "#854d0e",
    "900": "#713f12",
    "950": "#422006",
  },
  green: {
    "50": "#f0fdf4",
    "100": "#dcfce7",
    "200": "#bbf7d0",
    "300": "#86efac",
    "400": "#4ade80",
    "500": "#22c55e",
    "600": "#16a34a",
    "700": "#15803d",
    "800": "#166534",
    "900": "#14532d",
    "950": "#052e16",
  },
  emerald: {
    "50": "#ecfdf5",
    "100": "#d1fae5",
    "200": "#a7f3d0",
    "300": "#6ee7b7",
    "400": "#34d399",
    "500": "#10b981",
    "600": "#059669",
    "700": "#047857",
    "800": "#065f46",
    "900": "#064e3b",
    "950": "#022c22",
  },
  teal: {
    "50": "#f0fdfa",
    "100": "#ccfbf1",
    "200": "#99f6e4",
    "300": "#5eead4",
    "400": "#2dd4bf",
    "500": "#14b8a6",
    "600": "#0d9488",
    "700": "#0f766e",
    "800": "#115e59",
    "900": "#134e4a",
    "950": "#042f2e",
  },
  cyan: {
    "50": "#ecfeff",
    "100": "#cffafe",
    "200": "#a5f3fc",
    "300": "#67e8f9",
    "400": "#22d3ee",
    "500": "#06b6d4",
    "600": "#0891b2",
    "700": "#0e7490",
    "800": "#155e75",
    "900": "#164e63",
    "950": "#083344",
  },
  sky: {
    "50": "#f0f9ff",
    "100": "#e0f2fe",
    "200": "#bae6fd",
    "300": "#7dd3fc",
    "400": "#38bdf8",
    "500": "#0ea5e9",
    "600": "#0284c7",
    "700": "#0369a1",
    "800": "#075985",
    "900": "#0c4a6e",
    "950": "#082f49",
  },
  blue: {
    "50": "#eff6ff",
    "100": "#dbeafe",
    "200": "#bfdbfe",
    "300": "#93c5fd",
    "400": "#60a5fa",
    "500": "#3b82f6",
    "600": "#2563eb",
    "700": "#1d4ed8",
    "800": "#1e40af",
    "900": "#1e3a8a",
    "950": "#172554",
  },
  indigo: {
    "50": "#eef2ff",
    "100": "#e0e7ff",
    "200": "#c7d2fe",
    "300": "#a5b4fc",
    "400": "#818cf8",
    "500": "#6366f1",
    "600": "#4f46e5",
    "700": "#4338ca",
    "800": "#3730a3",
    "900": "#312e81",
    "950": "#1e1b4b",
  },
  violet: {
    "50": "#f5f3ff",
    "100": "#ede9fe",
    "200": "#ddd6fe",
    "300": "#c4b5fd",
    "400": "#a78bfa",
    "500": "#8b5cf6",
    "600": "#7c3aed",
    "700": "#6d28d9",
    "800": "#5b21b6",
    "900": "#4c1d95",
    "950": "#2e1065",
  },
  purple: {
    "50": "#faf5ff",
    "100": "#f3e8ff",
    "200": "#e9d5ff",
    "300": "#d8b4fe",
    "400": "#c084fc",
    "500": "#a855f7",
    "600": "#9333ea",
    "700": "#7e22ce",
    "800": "#6b21a8",
    "900": "#581c87",
    "950": "#3b0764",
  },
  pink: {
    "50": "#fdf2f8",
    "100": "#fce7f3",
    "200": "#fbcfe8",
    "300": "#f9a8d4",
    "400": "#f472b6",
    "500": "#ec4899",
    "600": "#db2777",
    "700": "#be185d",
    "800": "#9d174d",
    "900": "#831843",
    "950": "#500724",
  },
  rose: {
    "50": "#fff1f2",
    "100": "#ffe4e6",
    "200": "#fecdd3",
    "300": "#fda4af",
    "400": "#fb7185",
    "500": "#f43f5e",
    "600": "#e11d48",
    "700": "#be123c",
    "800": "#9f1239",
    "900": "#881337",
    "950": "#4c0519",
  },
};

const TEXT_SIZE_TABLE: Readonly<Record<string, readonly [string, string]>> = {
  "2xs": ["10px", "14px"],
  xs: ["12px", "16px"],
  sm: ["14px", "20px"],
  base: ["16px", "24px"],
  lg: ["18px", "28px"],
  xl: ["20px", "28px"],
  "2xl": ["24px", "32px"],
  "3xl": ["30px", "36px"],
  "4xl": ["36px", "40px"],
  "5xl": ["48px", "1"],
  "6xl": ["60px", "1"],
};

const ROUNDED_TABLE: Readonly<Record<string, string>> = {
  rounded: "4px",
  "rounded-none": "0px",
  "rounded-sm": "2px",
  "rounded-md": "6px",
  "rounded-lg": "8px",
  "rounded-xl": "12px",
  "rounded-2xl": "16px",
  "rounded-3xl": "24px",
  "rounded-full": "9999px",
};

const SHADOW_TABLE: Readonly<Record<string, string>> = {
  shadow: "0 1px 3px rgba(0, 0, 0, 0.35), 0 1px 2px rgba(0, 0, 0, 0.25)",
  "shadow-sm": "0 1px 2px rgba(0, 0, 0, 0.25)",
  "shadow-md": "0 4px 6px -1px rgba(0, 0, 0, 0.35), 0 2px 4px -2px rgba(0, 0, 0, 0.25)",
  "shadow-lg": "0 10px 15px -3px rgba(0, 0, 0, 0.4), 0 4px 6px -4px rgba(0, 0, 0, 0.3)",
  "shadow-xl": "0 20px 25px -5px rgba(0, 0, 0, 0.45), 0 8px 10px -6px rgba(0, 0, 0, 0.3)",
  "shadow-2xl": "0 25px 50px -12px rgba(0, 0, 0, 0.55)",
  "shadow-none": "none",
};

const FONT_WEIGHT_TABLE: Readonly<Record<string, string>> = {
  "font-thin": "100",
  "font-extralight": "200",
  "font-light": "300",
  "font-normal": "400",
  "font-medium": "500",
  "font-semibold": "600",
  "font-bold": "700",
  "font-extrabold": "800",
  "font-black": "900",
};

const TRACKING_TABLE: Readonly<Record<string, string>> = {
  "tracking-tighter": "-0.05em",
  "tracking-tight": "-0.025em",
  "tracking-normal": "0em",
  "tracking-wide": "0.025em",
  "tracking-wider": "0.05em",
  "tracking-widest": "0.1em",
};

const LEADING_TABLE: Readonly<Record<string, string>> = {
  "leading-none": "1",
  "leading-tight": "1.25",
  "leading-snug": "1.375",
  "leading-normal": "1.5",
  "leading-relaxed": "1.625",
  "leading-loose": "2",
};

const parsedTailwindCache = new Map<string, ParsedTailwindStyle>();

/**
 * Convert a packed 32-bit PocketJS ABGR color (`0xAABBGGRR`) into a CSS color string.
 */
export function abgrToCssColor(abgr: number): string {
  const u = abgr >>> 0;
  const r = u & 0xff;
  const g = (u >>> 8) & 0xff;
  const b = (u >>> 16) & 0xff;
  const a = (u >>> 24) & 0xff;
  if (a === 255) {
    return `rgb(${r}, ${g}, ${b})`;
  }
  const alpha = Math.round((a / 255) * 1000) / 1000;
  return `rgba(${r}, ${g}, ${b}, ${alpha})`;
}

function hexToRgbTuple(hex: string): [number, number, number, number] | null {
  const raw = hex.startsWith("#") ? hex.slice(1) : hex;
  if (raw.length === 3) {
    const r = parseInt(raw[0]! + raw[0]!, 16);
    const g = parseInt(raw[1]! + raw[1]!, 16);
    const b = parseInt(raw[2]! + raw[2]!, 16);
    if (Number.isNaN(r) || Number.isNaN(g) || Number.isNaN(b)) return null;
    return [r, g, b, 255];
  }
  if (raw.length === 4) {
    const r = parseInt(raw[0]! + raw[0]!, 16);
    const g = parseInt(raw[1]! + raw[1]!, 16);
    const b = parseInt(raw[2]! + raw[2]!, 16);
    const a = parseInt(raw[3]! + raw[3]!, 16);
    if (Number.isNaN(r) || Number.isNaN(g) || Number.isNaN(b) || Number.isNaN(a)) return null;
    return [r, g, b, a];
  }
  if (raw.length === 6) {
    const r = parseInt(raw.slice(0, 2), 16);
    const g = parseInt(raw.slice(2, 4), 16);
    const b = parseInt(raw.slice(4, 6), 16);
    if (Number.isNaN(r) || Number.isNaN(g) || Number.isNaN(b)) return null;
    return [r, g, b, 255];
  }
  if (raw.length === 8) {
    const r = parseInt(raw.slice(0, 2), 16);
    const g = parseInt(raw.slice(2, 4), 16);
    const b = parseInt(raw.slice(4, 6), 16);
    const a = parseInt(raw.slice(6, 8), 16);
    if (Number.isNaN(r) || Number.isNaN(g) || Number.isNaN(b) || Number.isNaN(a)) return null;
    return [r, g, b, a];
  }
  return null;
}

function formatHexColor(hex: string, opacityOverride?: number): string | null {
  const rgba = hexToRgbTuple(hex);
  if (!rgba) return null;
  const [r, g, b, a] = rgba;
  const effectiveAlpha =
    opacityOverride !== undefined ? Math.max(0, Math.min(1, opacityOverride)) : a / 255;
  if (effectiveAlpha >= 0.9995) {
    return `#${r.toString(16).padStart(2, "0")}${g.toString(16).padStart(2, "0")}${b.toString(16).padStart(2, "0")}`;
  }
  const rounded = Math.round(effectiveAlpha * 1000) / 1000;
  return `rgba(${r}, ${g}, ${b}, ${rounded})`;
}

function parseColorValue(rawSpec: string): string | null {
  let colorPart = rawSpec;
  let opacityOverride: number | undefined;
  const slashIdx = rawSpec.lastIndexOf("/");
  if (slashIdx > 0 && !rawSpec.endsWith("]")) {
    const alphaStr = rawSpec.slice(slashIdx + 1);
    const pct = Number(alphaStr);
    if (Number.isFinite(pct) && pct >= 0 && pct <= 100) {
      opacityOverride = pct / 100;
      colorPart = rawSpec.slice(0, slashIdx);
    }
  }

  if (colorPart === "transparent") return "transparent";
  if (colorPart === "black") {
    return opacityOverride !== undefined ? `rgba(0, 0, 0, ${opacityOverride})` : "#000000";
  }
  if (colorPart === "white") {
    return opacityOverride !== undefined ? `rgba(255, 255, 255, ${opacityOverride})` : "#ffffff";
  }

  if (colorPart.startsWith("[") && colorPart.endsWith("]")) {
    const inner = colorPart.slice(1, -1).trim();
    if (inner.startsWith("#")) {
      return formatHexColor(inner, opacityOverride);
    }
    if (inner.length > 0) return inner;
    return null;
  }

  const dashIdx = colorPart.lastIndexOf("-");
  if (dashIdx > 0) {
    const family = colorPart.slice(0, dashIdx);
    const shade = colorPart.slice(dashIdx + 1);
    const paletteHex = TAILWIND_PALETTE[family]?.[shade];
    if (paletteHex) {
      return formatHexColor(paletteHex, opacityOverride);
    }
  }
  return null;
}

function parseScalePx(val: string, allowAuto = false, allowScreen?: "vw" | "vh"): string | null {
  if (allowAuto && val === "auto") return "auto";
  if (val === "full") return "100%";
  if (val === "px") return "1px";
  if (allowScreen && val === "screen") return allowScreen === "vw" ? "100vw" : "100vh";
  if (val.startsWith("[") && val.endsWith("]")) {
    const inner = val.slice(1, -1).trim();
    return inner.length > 0 ? inner : null;
  }
  if (/^\d+(\.\d+)?$/.test(val)) {
    const n = Number(val);
    return `${n * 4}px`;
  }
  const fracMatch = /^(\d+)\/(\d+)$/.exec(val);
  if (fracMatch) {
    const num = Number(fracMatch[1]);
    const den = Number(fracMatch[2]);
    if (den > 0) {
      return `${Math.round((num / den) * 10000) / 100}%`;
    }
  }
  return null;
}

function applySingleTailwindToken(token: string, out: Record<string, string>): void {
  // Handle negative spacing/inset tokens like -mt-2, -top-1
  let negative = false;
  let tok = token;
  if (tok.startsWith("-") && tok.length > 2) {
    negative = true;
    tok = tok.slice(1);
  }

  const signed = (cssVal: string | null): string | null => {
    if (!cssVal) return null;
    if (!negative || cssVal === "auto" || cssVal === "0px") return cssVal;
    return cssVal.startsWith("-") ? cssVal : `-${cssVal}`;
  };

  if (!negative) {
    // Flex & Layout
    switch (tok) {
      case "flex":
        out["display"] = "flex";
        return;
      case "inline-flex":
        out["display"] = "inline-flex";
        return;
      case "block":
        out["display"] = "block";
        return;
      case "inline-block":
        out["display"] = "inline-block";
        return;
      case "hidden":
        out["display"] = "none";
        return;
      case "flex-col":
        out["flex-direction"] = "column";
        return;
      case "flex-row":
        out["flex-direction"] = "row";
        return;
      case "flex-col-reverse":
        out["flex-direction"] = "column-reverse";
        return;
      case "flex-row-reverse":
        out["flex-direction"] = "row-reverse";
        return;
      case "flex-wrap":
        out["flex-wrap"] = "wrap";
        return;
      case "flex-nowrap":
        out["flex-wrap"] = "nowrap";
        return;
      case "flex-1":
        out["flex"] = "1 1 0%";
        return;
      case "flex-auto":
        out["flex"] = "1 1 auto";
        return;
      case "flex-none":
        out["flex"] = "none";
        return;
      case "grow":
        out["flex-grow"] = "1";
        return;
      case "grow-0":
        out["flex-grow"] = "0";
        return;
      case "shrink":
        out["flex-shrink"] = "1";
        return;
      case "shrink-0":
        out["flex-shrink"] = "0";
        return;
      case "items-start":
        out["align-items"] = "flex-start";
        return;
      case "items-center":
        out["align-items"] = "center";
        return;
      case "items-end":
        out["align-items"] = "flex-end";
        return;
      case "items-stretch":
        out["align-items"] = "stretch";
        return;
      case "items-baseline":
        out["align-items"] = "baseline";
        return;
      case "justify-start":
        out["justify-content"] = "flex-start";
        return;
      case "justify-center":
        out["justify-content"] = "center";
        return;
      case "justify-end":
        out["justify-content"] = "flex-end";
        return;
      case "justify-between":
        out["justify-content"] = "space-between";
        return;
      case "justify-around":
        out["justify-content"] = "space-around";
        return;
      case "justify-evenly":
        out["justify-content"] = "space-evenly";
        return;
      case "self-auto":
        out["align-self"] = "auto";
        return;
      case "self-start":
        out["align-self"] = "flex-start";
        return;
      case "self-center":
        out["align-self"] = "center";
        return;
      case "self-end":
        out["align-self"] = "flex-end";
        return;
      case "self-stretch":
        out["align-self"] = "stretch";
        return;
      case "relative":
        out["position"] = "relative";
        return;
      case "absolute":
        out["position"] = "absolute";
        return;
      case "fixed":
        out["position"] = "fixed";
        return;
      case "overflow-hidden":
        out["overflow"] = "hidden";
        return;
      case "overflow-auto":
        out["overflow"] = "auto";
        return;
      case "overflow-visible":
        out["overflow"] = "visible";
        return;
      case "overflow-scroll":
        out["overflow"] = "scroll";
        return;
      case "font-mono":
        out["font-family"] = 'ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace';
        return;
      case "font-sans":
        out["font-family"] = '-apple-system, BlinkMacSystemFont, "Segoe UI", Inter, sans-serif';
        return;
      case "font-serif":
        out["font-family"] = 'ui-serif, Georgia, Cambria, "Times New Roman", serif';
        return;
      case "text-left":
        out["text-align"] = "left";
        return;
      case "text-center":
        out["text-align"] = "center";
        return;
      case "text-right":
        out["text-align"] = "right";
        return;
      case "text-justify":
        out["text-align"] = "justify";
        return;
      case "uppercase":
        out["text-transform"] = "uppercase";
        return;
      case "lowercase":
        out["text-transform"] = "lowercase";
        return;
      case "capitalize":
        out["text-transform"] = "capitalize";
        return;
      case "normal-case":
        out["text-transform"] = "none";
        return;
      case "whitespace-nowrap":
        out["white-space"] = "nowrap";
        return;
      case "whitespace-normal":
        out["white-space"] = "normal";
        return;
      case "whitespace-pre":
        out["white-space"] = "pre";
        return;
      case "whitespace-pre-wrap":
        out["white-space"] = "pre-wrap";
        return;
      case "truncate":
        out["overflow"] = "hidden";
        out["text-overflow"] = "ellipsis";
        out["white-space"] = "nowrap";
        return;
      case "select-none":
        out["user-select"] = "none";
        return;
      case "pointer-events-none":
        out["pointer-events"] = "none";
        return;
      case "pointer-events-auto":
        out["pointer-events"] = "auto";
        return;
      case "cursor-pointer":
        out["cursor"] = "pointer";
        return;
      case "border":
        out["border-width"] = "1px";
        out["border-style"] = "solid";
        return;
      case "border-solid":
        out["border-style"] = "solid";
        return;
      case "border-dashed":
        out["border-style"] = "dashed";
        return;
      case "border-none":
        out["border-style"] = "none";
        return;
    }

    if (ROUNDED_TABLE[tok] !== undefined) {
      out["border-radius"] = ROUNDED_TABLE[tok]!;
      return;
    }
    if (SHADOW_TABLE[tok] !== undefined) {
      out["box-shadow"] = SHADOW_TABLE[tok]!;
      return;
    }
    if (FONT_WEIGHT_TABLE[tok] !== undefined) {
      out["font-weight"] = FONT_WEIGHT_TABLE[tok]!;
      return;
    }
    if (TRACKING_TABLE[tok] !== undefined) {
      out["letter-spacing"] = TRACKING_TABLE[tok]!;
      return;
    }
    if (LEADING_TABLE[tok] !== undefined) {
      out["line-height"] = LEADING_TABLE[tok]!;
      return;
    }
  }

  // Gap
  if (!negative && tok.startsWith("gap-x-")) {
    const v = parseScalePx(tok.slice(6));
    if (v) out["column-gap"] = v;
    return;
  }
  if (!negative && tok.startsWith("gap-y-")) {
    const v = parseScalePx(tok.slice(6));
    if (v) out["row-gap"] = v;
    return;
  }
  if (!negative && tok.startsWith("gap-")) {
    const v = parseScalePx(tok.slice(4));
    if (v) out["gap"] = v;
    return;
  }

  // Sizing
  if (!negative && tok.startsWith("w-")) {
    const v = parseScalePx(tok.slice(2), true, "vw");
    if (v) out["width"] = v;
    return;
  }
  if (!negative && tok.startsWith("h-")) {
    const v = parseScalePx(tok.slice(2), true, "vh");
    if (v) out["height"] = v;
    return;
  }
  if (!negative && tok.startsWith("min-w-")) {
    const v = parseScalePx(tok.slice(6), false, "vw");
    if (v) out["min-width"] = v;
    return;
  }
  if (!negative && tok.startsWith("min-h-")) {
    const v = parseScalePx(tok.slice(6), false, "vh");
    if (v) out["min-height"] = v;
    return;
  }
  if (!negative && tok.startsWith("max-w-")) {
    const rest = tok.slice(6);
    const v = rest === "none" ? "none" : parseScalePx(rest, false, "vw");
    if (v) out["max-width"] = v;
    return;
  }
  if (!negative && tok.startsWith("max-h-")) {
    const rest = tok.slice(6);
    const v = rest === "none" ? "none" : parseScalePx(rest, false, "vh");
    if (v) out["max-height"] = v;
    return;
  }

  // Padding
  if (!negative && tok.startsWith("px-")) {
    const v = parseScalePx(tok.slice(3));
    if (v) {
      out["padding-left"] = v;
      out["padding-right"] = v;
    }
    return;
  }
  if (!negative && tok.startsWith("py-")) {
    const v = parseScalePx(tok.slice(3));
    if (v) {
      out["padding-top"] = v;
      out["padding-bottom"] = v;
    }
    return;
  }
  if (!negative && tok.startsWith("pt-")) {
    const v = parseScalePx(tok.slice(3));
    if (v) out["padding-top"] = v;
    return;
  }
  if (!negative && tok.startsWith("pr-")) {
    const v = parseScalePx(tok.slice(3));
    if (v) out["padding-right"] = v;
    return;
  }
  if (!negative && tok.startsWith("pb-")) {
    const v = parseScalePx(tok.slice(3));
    if (v) out["padding-bottom"] = v;
    return;
  }
  if (!negative && tok.startsWith("pl-")) {
    const v = parseScalePx(tok.slice(3));
    if (v) out["padding-left"] = v;
    return;
  }
  if (!negative && tok.startsWith("p-")) {
    const v = parseScalePx(tok.slice(2));
    if (v) out["padding"] = v;
    return;
  }

  // Margin
  if (tok.startsWith("mx-")) {
    const v = signed(parseScalePx(tok.slice(3), true));
    if (v) {
      out["margin-left"] = v;
      out["margin-right"] = v;
    }
    return;
  }
  if (tok.startsWith("my-")) {
    const v = signed(parseScalePx(tok.slice(3), true));
    if (v) {
      out["margin-top"] = v;
      out["margin-bottom"] = v;
    }
    return;
  }
  if (tok.startsWith("mt-")) {
    const v = signed(parseScalePx(tok.slice(3), true));
    if (v) out["margin-top"] = v;
    return;
  }
  if (tok.startsWith("mr-")) {
    const v = signed(parseScalePx(tok.slice(3), true));
    if (v) out["margin-right"] = v;
    return;
  }
  if (tok.startsWith("mb-")) {
    const v = signed(parseScalePx(tok.slice(3), true));
    if (v) out["margin-bottom"] = v;
    return;
  }
  if (tok.startsWith("ml-")) {
    const v = signed(parseScalePx(tok.slice(3), true));
    if (v) out["margin-left"] = v;
    return;
  }
  if (tok.startsWith("m-")) {
    const v = signed(parseScalePx(tok.slice(2), true));
    if (v) out["margin"] = v;
    return;
  }

  // Position offsets & z-index
  if (tok.startsWith("inset-")) {
    const v = signed(parseScalePx(tok.slice(6), true));
    if (v) {
      out["top"] = v;
      out["right"] = v;
      out["bottom"] = v;
      out["left"] = v;
    }
    return;
  }
  if (tok.startsWith("top-")) {
    const v = signed(parseScalePx(tok.slice(4), true));
    if (v) out["top"] = v;
    return;
  }
  if (tok.startsWith("right-")) {
    const v = signed(parseScalePx(tok.slice(6), true));
    if (v) out["right"] = v;
    return;
  }
  if (tok.startsWith("bottom-")) {
    const v = signed(parseScalePx(tok.slice(7), true));
    if (v) out["bottom"] = v;
    return;
  }
  if (tok.startsWith("left-")) {
    const v = signed(parseScalePx(tok.slice(5), true));
    if (v) out["left"] = v;
    return;
  }
  if (tok.startsWith("z-")) {
    const rest = tok.slice(2);
    if (rest === "auto") {
      out["z-index"] = "auto";
    } else if (rest.startsWith("[") && rest.endsWith("]")) {
      out["z-index"] = rest.slice(1, -1).trim();
    } else if (/^\d+$/.test(rest)) {
      out["z-index"] = negative ? `-${rest}` : rest;
    }
    return;
  }

  if (negative) return;

  // Border radius arbitrary
  if (tok.startsWith("rounded-[") && tok.endsWith("]")) {
    out["border-radius"] = tok.slice(9, -1).trim();
    return;
  }

  // Border width or border color
  if (tok.startsWith("border-")) {
    const rest = tok.slice(7);
    if (/^\d+$/.test(rest)) {
      out["border-width"] = `${rest}px`;
      if (Number(rest) > 0 && !out["border-style"]) {
        out["border-style"] = "solid";
      }
      return;
    }
    if (rest.startsWith("[") && rest.endsWith("]")) {
      const inner = rest.slice(1, -1).trim();
      if (inner.startsWith("#") || inner.startsWith("rgb") || inner.startsWith("hsl")) {
        const c = parseColorValue(rest);
        if (c) out["border-color"] = c;
      } else {
        out["border-width"] = inner;
        if (!out["border-style"]) out["border-style"] = "solid";
      }
      return;
    }
    const c = parseColorValue(rest);
    if (c) {
      out["border-color"] = c;
      return;
    }
  }

  // Background color
  if (tok.startsWith("bg-")) {
    const c = parseColorValue(tok.slice(3));
    if (c) out["background-color"] = c;
    return;
  }

  // Text size or text color
  if (tok.startsWith("text-")) {
    const rest = tok.slice(5);
    const sz = TEXT_SIZE_TABLE[rest];
    if (sz) {
      out["font-size"] = sz[0];
      out["line-height"] = sz[1];
      return;
    }
    if (rest.startsWith("[") && rest.endsWith("]")) {
      const inner = rest.slice(1, -1).trim();
      if (inner.startsWith("#") || inner.startsWith("rgb") || inner.startsWith("hsl")) {
        const c = parseColorValue(rest);
        if (c) out["color"] = c;
      } else {
        out["font-size"] = inner;
      }
      return;
    }
    const c = parseColorValue(rest);
    if (c) {
      out["color"] = c;
      return;
    }
  }

  // Opacity
  if (tok.startsWith("opacity-")) {
    const rest = tok.slice(8);
    if (/^\d+$/.test(rest)) {
      const n = Math.max(0, Math.min(100, Number(rest)));
      out["opacity"] = String(n / 100);
    } else if (rest.startsWith("[") && rest.endsWith("]")) {
      out["opacity"] = rest.slice(1, -1).trim();
    }
    return;
  }

  // Leading numeric / arbitrary
  if (tok.startsWith("leading-")) {
    const rest = tok.slice(8);
    if (/^\d+(\.\d+)?$/.test(rest)) {
      out["line-height"] = `${Number(rest) * 4}px`;
    } else if (rest.startsWith("[") && rest.endsWith("]")) {
      out["line-height"] = rest.slice(1, -1).trim();
    }
    return;
  }

  // Tracking arbitrary
  if (tok.startsWith("tracking-[") && tok.endsWith("]")) {
    out["letter-spacing"] = tok.slice(10, -1).trim();
    return;
  }
}

/**
 * Parse a space-separated PocketJS / Tailwind utility class string into
 * `{ base, active, focus }` CSS declaration records.
 */
export function parseTailwindClassToCss(classString: string): ParsedTailwindStyle {
  const trimmed = classString.trim();
  if (trimmed.length === 0) {
    return { base: {}, active: {}, focus: {} };
  }
  const cached = parsedTailwindCache.get(trimmed);
  if (cached) return cached;

  const base: Record<string, string> = {};
  const active: Record<string, string> = {};
  const focus: Record<string, string> = {};

  const tokens = trimmed.split(/\s+/);
  for (let i = 0; i < tokens.length; i++) {
    const raw = tokens[i]!;
    if (raw.startsWith("active:")) {
      applySingleTailwindToken(raw.slice(7), active);
    } else if (raw.startsWith("focus:")) {
      applySingleTailwindToken(raw.slice(6), focus);
    } else {
      applySingleTailwindToken(raw, base);
    }
  }

  const parsed: ParsedTailwindStyle = { base, active, focus };
  parsedTailwindCache.set(trimmed, parsed);
  return parsed;
}

// ---------------------------------------------------------------------------
// 2. Shared Retained Browser DOM Host (`createBrowserDomHost`)
// ---------------------------------------------------------------------------

export interface BrowserDomHostOptions {
  readonly rootEl: BrowserDomElement;
  readonly document?: BrowserDocumentLike;
  readonly viewport?: { readonly w: number; readonly h: number };
  readonly tickHz?: number;
  readonly ports?: Record<string, PortImplementation>;
  readonly buttons?: Readonly<Record<string, number>>;
  readonly textures?: Record<string, number>;
  readonly stylesJson?: string | StylesJsonDocument;
}

export interface WasmUiBackendCallbacks {
  createNodeWithId(id: number, type: number): void;
  destroyNode(id: number): void;
  insertBefore(parent: number, child: number, anchor: number): void;
  removeChild(parent: number, child: number): void;
  setStyle(id: number, styleId: number): void;
  setProp(id: number, propId: number, value: number): void;
  animate?(
    id: number,
    propId: number,
    to: number,
    durMs: number,
    easing: number,
    delayMs: number,
  ): number;
  cancelAnim?(animId: number): void;
  setText(id: number, text: string): void;
  setImage(id: number, texture: number): void;
  setMesh?(id: number, texture: number, data: ArrayBufferView | ArrayBuffer | null | undefined): void;
  setFocus(id: number): void;
  setActive(id: number, on: number): void;
  setDebugName(id: number, name: string): void;
  hitTest(x: number, y: number): number;
  getNodeBounds(id: number): Float64Array | null;
}

export interface BrowserDomHost {
  readonly ui: PuiHostUi;
  readonly wasmCallbacks: WasmUiBackendCallbacks;
  readonly rootEl: BrowserDomElement;
  readonly viewport: { readonly w: number; readonly h: number };
  loadStylesJson(stylesJson: string | StylesJsonDocument): void;
  getMountedApp<M>(): PuiMountedApp<M> | null;
  getNodeElement(id: number): BrowserDomElement | null;
  setDebugName(id: number, name: string): void;
  syncDebugNames(): void;
  hitTest(x: number, y: number): number;
  getNodeBounds(id: number): HitRect | null;
  collectVisibleText(id?: number): string;
  findNodeId(query: string): number;
  checksumHex(): string;
  liveNodeCount(): number;
  consumeFrameHostOps(): number;
  reset(): void;
}

interface BrowserCanvas2DContext {
  clearRect(x: number, y: number, w: number, h: number): void;
  save(): void;
  restore(): void;
  beginPath(): void;
  moveTo(x: number, y: number): void;
  lineTo(x: number, y: number): void;
  closePath(): void;
  clip(): void;
  transform(a: number, b: number, c: number, d: number, e: number, f: number): void;
  drawImage(image: BrowserImageElement, dx: number, dy: number): void;
}

interface BrowserCanvasElement extends BrowserDomElement {
  width: number;
  height: number;
  getContext(contextId: "2d"): BrowserCanvas2DContext | null;
}

interface BrowserImageElement {
  crossOrigin: string | null;
  src: string;
  readonly complete: boolean;
  readonly naturalWidth: number;
  readonly naturalHeight: number;
  addEventListener(type: string, listener: () => void, options?: { once?: boolean }): void;
}

interface DomNodeRecord {
  readonly id: number;
  readonly type: number;
  readonly el: BrowserDomElement;
  parent: number;
  destroyed: boolean;
  styleId: number;
  text: string;
  imageTexture: number;
  meshTexture: number;
  meshLen: number;
  meshHash: bigint;
  meshCanvas?: BrowserCanvasElement;
  meshPending?: { texture: number; bytes: Uint8Array };
  active: boolean;
  debugName: string | undefined;
  readonly props: Map<number, number>;
  readonly children: number[];
}

const FLEX_DIR_MAP: readonly string[] = ["row", "column", "row-reverse", "column-reverse"];
const JUSTIFY_MAP: readonly string[] = [
  "flex-start",
  "center",
  "flex-end",
  "space-between",
  "space-around",
  "space-evenly",
];
const ALIGN_MAP: readonly string[] = ["flex-start", "center", "flex-end", "stretch"];
const WRAP_MAP: readonly string[] = ["nowrap", "wrap", "wrap-reverse"];
const OVERFLOW_MAP: readonly string[] = ["visible", "hidden", "auto"];
const TEXT_ALIGN_MAP: readonly string[] = ["left", "center", "right"];

const FNV64_OFFSET_BASIS = 0xcbf29ce484222325n;
const FNV64_PRIME = 0x00000100000001b3n;
const FNV64_MASK = 0xffffffffffffffffn;

const f64ConvBuf = new ArrayBuffer(8);
const f64ConvView = new Float64Array(f64ConvBuf);
const u32ConvView = new Uint32Array(f64ConvBuf);

function fnv1a64UpdateStr(h: bigint, s: string): bigint {
  let hash = h;
  for (let i = 0; i < s.length; i++) {
    const c = s.charCodeAt(i);
    if (c < 0x80) {
      hash = ((hash ^ BigInt(c)) * FNV64_PRIME) & FNV64_MASK;
    } else {
      hash = ((hash ^ BigInt(c & 0xff)) * FNV64_PRIME) & FNV64_MASK;
      hash = ((hash ^ BigInt((c >>> 8) & 0xff)) * FNV64_PRIME) & FNV64_MASK;
    }
  }
  return hash;
}

function decodeUtf8FromInt32Words(words: Int32Array, startOffset: number, byteLen: number): string {
  const bytes = new Uint8Array(byteLen);
  let out = 0;
  let wIdx = startOffset;
  while (out < byteLen) {
    const w = words[wIdx++]! | 0;
    if (out < byteLen) bytes[out++] = w & 0xff;
    if (out < byteLen) bytes[out++] = (w >>> 8) & 0xff;
    if (out < byteLen) bytes[out++] = (w >>> 16) & 0xff;
    if (out < byteLen) bytes[out++] = (w >>> 24) & 0xff;
  }
  const TextDecoderCtor = (
    globalThis as { TextDecoder?: new (label?: string) => { decode(input: Uint8Array): string } }
  ).TextDecoder;
  if (typeof TextDecoderCtor === "function") {
    return new TextDecoderCtor("utf-8").decode(bytes);
  }
  let res = "";
  let i = 0;
  while (i < bytes.length) {
    const b0 = bytes[i++]!;
    if (b0 < 0x80) {
      res += String.fromCharCode(b0);
    } else if ((b0 & 0xe0) === 0xc0 && i < bytes.length) {
      const b1 = bytes[i++]!;
      res += String.fromCharCode(((b0 & 0x1f) << 6) | (b1 & 0x3f));
    } else if ((b0 & 0xf0) === 0xe0 && i + 1 < bytes.length) {
      const b1 = bytes[i++]!;
      const b2 = bytes[i++]!;
      res += String.fromCharCode(((b0 & 0x0f) << 12) | ((b1 & 0x3f) << 6) | (b2 & 0x3f));
    } else if ((b0 & 0xf8) === 0xf0 && i + 2 < bytes.length) {
      const b1 = bytes[i++]!;
      const b2 = bytes[i++]!;
      const b3 = bytes[i++]!;
      const cp =
        (((b0 & 0x07) << 18) | ((b1 & 0x3f) << 12) | ((b2 & 0x3f) << 6) | (b3 & 0x3f)) - 0x10000;
      res += String.fromCharCode(0xd800 + (cp >> 10), 0xdc00 + (cp & 0x3ff));
    }
  }
  return res;
}

function deterministicMeasureTextPx(text: string, fontSlot: number): number {
  const fontPx =
    fontSlot === 0
      ? 14
      : fontSlot === 1
        ? 16
        : fontSlot === 2
          ? 20
          : fontSlot === 3
            ? 24
            : fontSlot === 4
              ? 32
              : 14 + Math.min(32, Math.max(0, fontSlot)) * 2;
  let halfEmUnits = 0;
  for (let i = 0; i < text.length; i++) {
    const cp = text.charCodeAt(i);
    if (cp < 0x20 || cp === 0x7f) continue;
    halfEmUnits += cp >= 0x1100 ? 2 : 1;
  }
  return halfEmUnits * (fontPx * 0.5);
}

function resolveFontSlotPx(slot: number): string {
  const s = Math.max(0, Math.round(slot));
  if (s === 0) return "14px";
  if (s === 1) return "16px";
  if (s === 2) return "20px";
  if (s === 3) return "24px";
  if (s === 4) return "32px";
  return `${14 + Math.min(32, s) * 2}px`;
}

function applyCssRecord(el: BrowserDomElement, css: Record<string, string>): void {
  const keys = Object.keys(css);
  for (let i = 0; i < keys.length; i++) {
    const k = keys[i]!;
    el.style.setProperty(k, css[k]!);
  }
}

export function createBrowserDomHost(options: BrowserDomHostOptions): BrowserDomHost {
  const rootEl = options.rootEl;
  const doc: BrowserDocumentLike =
    options.document ?? rootEl.ownerDocument ?? (globalThis as { document?: BrowserDocumentLike }).document!;
  if (!doc || typeof doc.createElement !== "function") {
    throw new Error("Perceus-UI createBrowserDomHost: no document available to create DOM nodes");
  }

  const viewport = {
    w: options.viewport?.w ?? 466,
    h: options.viewport?.h ?? 466,
  };
  const tickHz = options.tickHz ?? 60;

  let nextNodeId = 2;
  let focusedId = 0;
  let frameHostOps = 0;
  let mountedApp: PuiMountedApp<any> | null = null;

  const nodes = new Map<number, DomNodeRecord>();
  const styleToId = new Map<string, number>();
  const idToStyle = new Map<number, string>();
  const textureIdToPath = new Map<number, string>();
  let nextStyleId = 0;

  const styleRootElement = (): void => {
    rootEl.style.cssText = "";
    rootEl.style.setProperty("position", "relative");
    rootEl.style.setProperty("width", `${viewport.w}px`);
    rootEl.style.setProperty("height", `${viewport.h}px`);
    rootEl.style.setProperty("overflow", "hidden");
    rootEl.style.setProperty("display", "flex");
    rootEl.style.setProperty("flex-direction", "column");
    rootEl.style.setProperty("box-sizing", "border-box");
    rootEl.style.setProperty("user-select", "none");
    rootEl.style.setProperty("touch-action", "none");
    rootEl.dataset.puiId = String(ROOT_NODE_ID);
    rootEl.dataset.puiType = "root";
  };

  const initRootRecord = (): void => {
    while (rootEl.firstChild) {
      rootEl.removeChild(rootEl.firstChild);
    }
    styleRootElement();
    nodes.set(ROOT_NODE_ID, {
      id: ROOT_NODE_ID,
      type: NODE_VIEW,
      el: rootEl,
      parent: 0,
      destroyed: false,
      styleId: -1,
      text: "",
      imageTexture: -1,
      meshTexture: -1,
      meshLen: 0,
      meshHash: 0n,
      active: false,
      debugName: undefined,
      props: new Map(),
      children: [],
    });
  };

  const applyNodeStyles = (rec: DomNodeRecord): void => {
    if (rec.id === ROOT_NODE_ID) {
      styleRootElement();
      return;
    }

    const el = rec.el;
    el.style.cssText = "";

    // 1. Default element styles by PocketJS node type
    if (rec.type === NODE_TEXT) {
      el.style.setProperty("display", "inline-block");
      el.style.setProperty("box-sizing", "border-box");
      el.style.setProperty("flex-shrink", "0");
      el.style.setProperty("white-space", "pre-wrap");
      el.style.setProperty("line-height", "1.25");
      el.style.setProperty(
        "font-family",
        '-apple-system, BlinkMacSystemFont, "Segoe UI", Inter, sans-serif',
      );
      el.style.setProperty("pointer-events", "auto");
    } else if (rec.type === NODE_IMAGE) {
      el.style.setProperty("display", "block");
      el.style.setProperty("box-sizing", "border-box");
      el.style.setProperty("flex-shrink", "0");
      el.style.setProperty("position", "relative");
      el.style.setProperty("pointer-events", "auto");
    } else {
      // NODE_VIEW & NODE_SURFACE — match PocketJS Taffy defaults (style.rs: flex-row, shrink: 1)
      el.style.setProperty("display", "flex");
      el.style.setProperty("flex-direction", "row");
      el.style.setProperty("box-sizing", "border-box");
      el.style.setProperty("flex-shrink", "1");
      el.style.setProperty("position", "relative");
      el.style.setProperty("pointer-events", "auto");
    }

    // 2. Compiled/utility class styles (base + active/focus overrides)
    let hasFocusStyleOverride = false;
    let classHasExplicitShrink = false;
    let classHasExplicitHeight = false;
    if (rec.styleId >= 0) {
      const cls = idToStyle.get(rec.styleId);
      if (cls) {
        const parsed = parseTailwindClassToCss(cls);
        applyCssRecord(el, parsed.base);
        classHasExplicitShrink = parsed.base["flex-shrink"] !== undefined || parsed.base["flex"] !== undefined;
        classHasExplicitHeight = parsed.base["height"] !== undefined;
        if (rec.active) {
          applyCssRecord(el, parsed.active);
        }
        if (focusedId === rec.id) {
          applyCssRecord(el, parsed.focus);
          hasFocusStyleOverride =
            parsed.focus["outline"] !== undefined || parsed.focus["box-shadow"] !== undefined;
        }
      }
    }

    if (focusedId === rec.id && !hasFocusStyleOverride) {
      el.style.setProperty("outline", "2px solid rgba(56, 189, 248, 0.75)");
      el.style.setProperty("outline-offset", "-1px");
    }

    // 3. Dynamic `PROP_ID` overrides (never clobbered by class styles)
    let tx = 0;
    let ty = 0;
    let tz = 0;
    let hasTranslate = false;
    let hasScale = false;
    let scaleUniform = 1;
    let scaleX: number | undefined;
    let scaleY: number | undefined;
    let rotateDeg: number | undefined;
    let rotateXDeg: number | undefined;
    let rotateYDeg: number | undefined;
    let skewXDeg: number | undefined;
    let originX: number | undefined;
    let originY: number | undefined;
    const hasExplicitHeightProp = rec.props.has(PROP_ID.height);
    const hasExplicitShrinkProp = rec.props.has(PROP_ID.shrink);

    for (const [propId, value] of rec.props) {
      switch (propId) {
        case PROP_ID.width:
          el.style.setProperty("width", `${value}px`);
          break;
        case PROP_ID.height:
          el.style.setProperty("height", `${value}px`);
          break;
        case PROP_ID.minW:
          el.style.setProperty("min-width", `${value}px`);
          break;
        case PROP_ID.minH:
          el.style.setProperty("min-height", `${value}px`);
          break;
        case PROP_ID.maxW:
          el.style.setProperty("max-width", `${value}px`);
          break;
        case PROP_ID.maxH:
          el.style.setProperty("max-height", `${value}px`);
          break;
        case PROP_ID.paddingT:
          el.style.setProperty("padding-top", `${value}px`);
          break;
        case PROP_ID.paddingR:
          el.style.setProperty("padding-right", `${value}px`);
          break;
        case PROP_ID.paddingB:
          el.style.setProperty("padding-bottom", `${value}px`);
          break;
        case PROP_ID.paddingL:
          el.style.setProperty("padding-left", `${value}px`);
          break;
        case PROP_ID.marginT:
          el.style.setProperty("margin-top", `${value}px`);
          break;
        case PROP_ID.marginR:
          el.style.setProperty("margin-right", `${value}px`);
          break;
        case PROP_ID.marginB:
          el.style.setProperty("margin-bottom", `${value}px`);
          break;
        case PROP_ID.marginL:
          el.style.setProperty("margin-left", `${value}px`);
          break;
        case PROP_ID.gap:
          el.style.setProperty("gap", `${value}px`);
          break;
        case PROP_ID.flexDir:
          el.style.setProperty("flex-direction", FLEX_DIR_MAP[value | 0] ?? "column");
          break;
        case PROP_ID.justify:
          el.style.setProperty("justify-content", JUSTIFY_MAP[value | 0] ?? "flex-start");
          break;
        case PROP_ID.align:
          el.style.setProperty("align-items", ALIGN_MAP[value | 0] ?? "stretch");
          break;
        case PROP_ID.grow:
          el.style.setProperty("flex-grow", String(value));
          break;
        case PROP_ID.shrink:
          el.style.setProperty("flex-shrink", String(value));
          break;
        case PROP_ID.basis:
          el.style.setProperty("flex-basis", `${value}px`);
          break;
        case PROP_ID.flexWrap:
          el.style.setProperty("flex-wrap", WRAP_MAP[value | 0] ?? "nowrap");
          break;
        case PROP_ID.posType:
          el.style.setProperty("position", value === 1 ? "absolute" : "relative");
          break;
        case PROP_ID.insetT:
          el.style.setProperty("top", `${value}px`);
          break;
        case PROP_ID.insetR:
          el.style.setProperty("right", `${value}px`);
          break;
        case PROP_ID.insetB:
          el.style.setProperty("bottom", `${value}px`);
          break;
        case PROP_ID.insetL:
          el.style.setProperty("left", `${value}px`);
          break;
        case PROP_ID.display:
          if (value === 1) {
            el.style.setProperty("display", "none");
          }
          break;
        case PROP_ID.overflow: {
          const ov = OVERFLOW_MAP[value | 0] ?? "visible";
          el.style.setProperty("overflow", ov);
          if ((value === 1 || value === 2) && !rec.props.has(PROP_ID.minH)) {
            el.style.setProperty("min-height", "0px");
            el.style.setProperty("min-width", "0px");
            if (!hasExplicitShrinkProp && !classHasExplicitShrink && !hasExplicitHeightProp && !classHasExplicitHeight) {
              el.style.setProperty("flex-shrink", "1");
            }
          }
          break;
        }
        case PROP_ID.zIndex:
          el.style.setProperty("z-index", String(Math.round(value)));
          break;
        case PROP_ID.hitPass:
          el.style.setProperty("pointer-events", value !== 0 ? "none" : "auto");
          break;
        case PROP_ID.bgColor:
          el.style.setProperty("background-color", abgrToCssColor(value));
          break;
        case PROP_ID.radius:
          el.style.setProperty("border-radius", `${value}px`);
          break;
        case PROP_ID.opacity:
          el.style.setProperty("opacity", String(value));
          break;
        case PROP_ID.borderColor:
          el.style.setProperty("border-color", abgrToCssColor(value));
          break;
        case PROP_ID.borderWidth:
          el.style.setProperty("border-width", `${value}px`);
          if (value > 0) {
            el.style.setProperty("border-style", "solid");
          }
          break;
        case PROP_ID.shadow:
          if (value > 0) {
            el.style.setProperty("box-shadow", SHADOW_TABLE["shadow-md"]!);
          } else {
            el.style.setProperty("box-shadow", "none");
          }
          break;
        case PROP_ID.textColor:
          el.style.setProperty("color", abgrToCssColor(value));
          break;
        case PROP_ID.fontSlot:
          el.style.setProperty("font-size", resolveFontSlotPx(value));
          break;
        case PROP_ID.textAlign:
          el.style.setProperty("text-align", TEXT_ALIGN_MAP[value | 0] ?? "left");
          break;
        case PROP_ID.lineHeight:
          el.style.setProperty("line-height", value > 4 ? `${value}px` : String(value));
          break;
        case PROP_ID.tracking:
          el.style.setProperty("letter-spacing", `${value}px`);
          break;
        case PROP_ID.textWrap:
          el.style.setProperty("white-space", value === 0 ? "nowrap" : "pre-wrap");
          break;
        case PROP_ID.translateX:
          tx = value;
          hasTranslate = true;
          break;
        case PROP_ID.translateY:
          ty = value;
          hasTranslate = true;
          break;
        case PROP_ID.translateZ:
          tz = value;
          hasTranslate = true;
          break;
        case PROP_ID.scale:
          scaleUniform = value;
          hasScale = true;
          break;
        case PROP_ID.scaleX:
          scaleX = value;
          hasScale = true;
          break;
        case PROP_ID.scaleY:
          scaleY = value;
          hasScale = true;
          break;
        case PROP_ID.rotate:
          rotateDeg = value;
          break;
        case PROP_ID.rotateX:
          rotateXDeg = value;
          break;
        case PROP_ID.rotateY:
          rotateYDeg = value;
          break;
        case PROP_ID.skewX:
          skewXDeg = value;
          break;
        case PROP_ID.originX:
          originX = value;
          break;
        case PROP_ID.originY:
          originY = value;
          break;
        case PROP_ID.perspective:
          el.style.setProperty("perspective", `${value}px`);
          break;
      }
    }

    // Compose transform pipeline deterministically
    const transforms: string[] = [];
    if (hasTranslate) {
      if (tz !== 0) {
        transforms.push(`translate3d(${tx}px, ${ty}px, ${tz}px)`);
      } else {
        transforms.push(`translate(${tx}px, ${ty}px)`);
      }
    }
    if (rotateDeg !== undefined) {
      transforms.push(`rotate(${rotateDeg}deg)`);
    }
    if (rotateXDeg !== undefined) {
      transforms.push(`rotateX(${rotateXDeg}deg)`);
    }
    if (rotateYDeg !== undefined) {
      transforms.push(`rotateY(${rotateYDeg}deg)`);
    }
    if (hasScale) {
      const sx = scaleX !== undefined ? scaleUniform * scaleX : scaleUniform;
      const sy = scaleY !== undefined ? scaleUniform * scaleY : scaleUniform;
      if (sx === sy) {
        transforms.push(`scale(${sx})`);
      } else {
        transforms.push(`scale(${sx}, ${sy})`);
      }
    }
    if (skewXDeg !== undefined) {
      transforms.push(`skewX(${skewXDeg}deg)`);
    }
    if (transforms.length > 0) {
      el.style.setProperty("transform", transforms.join(" "));
    }

    if (originX !== undefined || originY !== undefined) {
      const fmtOrigin = (v: number | undefined): string => {
        if (v === undefined) return "50%";
        return v >= 0 && v <= 1 ? `${Math.round(v * 1000) / 10}%` : `${v}px`;
      };
      el.style.setProperty("transform-origin", `${fmtOrigin(originX)} ${fmtOrigin(originY)}`);
    }

    if (rec.type === NODE_IMAGE && rec.imageTexture >= 0) {
      const imgPath = textureIdToPath.get(rec.imageTexture);
      if (imgPath) {
        el.style.setProperty("background-image", `url("${imgPath}")`);
        el.style.setProperty("background-size", "cover");
        el.style.setProperty("background-position", "center");
      }
    }
  };

  const createNodeWithId = (id: number, type: number): void => {
    frameHostOps += 1;
    if (id >= nextNodeId) {
      nextNodeId = id + 1;
    }
    const existing = nodes.get(id);
    if (existing && !existing.destroyed) {
      destroyNode(id);
    }

    const tag = type === NODE_TEXT ? "span" : "div";
    const el: BrowserDomElement = doc.createElement(tag);
    el.dataset.puiId = String(id);
    el.dataset.puiType =
      type === NODE_TEXT
        ? "text"
        : type === NODE_IMAGE
          ? "image"
          : type === NODE_SURFACE
            ? "surface"
            : "view";

    const rec: DomNodeRecord = {
      id,
      type,
      el,
      parent: 0,
      destroyed: false,
      styleId: -1,
      text: "",
      imageTexture: -1,
      meshTexture: -1,
      meshLen: 0,
      meshHash: 0n,
      active: false,
      debugName: undefined,
      props: new Map(),
      children: [],
    };
    nodes.set(id, rec);
    applyNodeStyles(rec);
  };

  const destroySubtree = (id: number): void => {
    const rec = nodes.get(id);
    if (!rec || rec.destroyed) return;
    if (rec.parent > 0) {
      const p = nodes.get(rec.parent);
      if (p) {
        const idx = p.children.indexOf(id);
        if (idx >= 0) p.children.splice(idx, 1);
        if (rec.el.parentNode === p.el || rec.el.parentElement === p.el) {
          p.el.removeChild(rec.el);
        }
      }
      rec.parent = 0;
    } else if (typeof rec.el.remove === "function") {
      rec.el.remove();
    }

    const kids = rec.children.slice();
    rec.children.length = 0;
    for (let i = 0; i < kids.length; i++) {
      destroySubtree(kids[i]!);
    }
    if (focusedId === id) focusedId = 0;
    rec.meshPending = undefined;
    if (rec.meshCanvas) {
      if (rec.meshCanvas.parentNode === rec.el || rec.meshCanvas.parentElement === rec.el) {
        rec.el.removeChild(rec.meshCanvas);
      }
      rec.meshCanvas = undefined;
    }
    rec.destroyed = true;
    nodes.delete(id);
  };

  const destroyNode = (id: number): void => {
    frameHostOps += 1;
    if (id === ROOT_NODE_ID) return;
    destroySubtree(id);
  };

  const insertBefore = (parent: number, child: number, anchor: number): void => {
    frameHostOps += 1;
    const pRec = nodes.get(parent);
    const cRec = nodes.get(child);
    if (!pRec || pRec.destroyed || !cRec || cRec.destroyed || parent === child || child === anchor) {
      return;
    }

    if (cRec.parent > 0) {
      const oldP = nodes.get(cRec.parent);
      if (oldP) {
        const oldIdx = oldP.children.indexOf(child);
        if (oldIdx >= 0) oldP.children.splice(oldIdx, 1);
        if (cRec.el.parentNode === oldP.el || cRec.el.parentElement === oldP.el) {
          oldP.el.removeChild(cRec.el);
        }
      }
    }

    cRec.parent = parent;
    const anchorRec = anchor > 0 ? nodes.get(anchor) : undefined;
    const anchorIdx = anchorRec ? pRec.children.indexOf(anchor) : -1;
    if (anchorRec && anchorIdx >= 0) {
      pRec.children.splice(anchorIdx, 0, child);
      pRec.el.insertBefore(cRec.el, anchorRec.el);
    } else {
      pRec.children.push(child);
      pRec.el.appendChild(cRec.el);
    }
  };

  const removeChild = (parent: number, child: number): void => {
    frameHostOps += 1;
    const pRec = nodes.get(parent);
    const cRec = nodes.get(child);
    if (!pRec || pRec.destroyed || !cRec || cRec.destroyed) return;
    const idx = pRec.children.indexOf(child);
    if (idx >= 0) {
      pRec.children.splice(idx, 1);
      cRec.parent = 0;
      if (cRec.el.parentNode === pRec.el || cRec.el.parentElement === pRec.el) {
        pRec.el.removeChild(cRec.el);
      }
    }
  };

  const setStyle = (id: number, styleId: number): void => {
    frameHostOps += 1;
    const rec = nodes.get(id);
    if (!rec || rec.destroyed) return;
    rec.styleId = styleId;
    applyNodeStyles(rec);
  };

  const setProp = (id: number, propId: number, value: number): void => {
    frameHostOps += 1;
    const rec = nodes.get(id);
    if (!rec || rec.destroyed) return;
    rec.props.set(propId, value);
    applyNodeStyles(rec);
  };

  const animate = (
    id: number,
    propId: number,
    to: number,
    _durMs: number,
    _easing: number,
    _delayMs: number,
  ): number => {
    setProp(id, propId, to);
    return 1;
  };

  const cancelAnim = (_animId: number): void => {};

  const setText = (id: number, text: string): void => {
    frameHostOps += 1;
    const rec = nodes.get(id);
    if (!rec || rec.destroyed) return;
    rec.text = text;
    rec.el.textContent = text;
  };

  const meshImageCache = new Map<number, BrowserImageElement>();

  const getMeshImage = (texture: number, onReady: () => void): BrowserImageElement | null => {
    const existing = meshImageCache.get(texture);
    if (existing) {
      if (!existing.complete) {
        existing.addEventListener("load", onReady, { once: true });
        return null;
      }
      return existing.naturalWidth > 0 ? existing : null;
    }
    const url = textureIdToPath.get(texture);
    const ImageCtor = (globalThis as { Image?: new () => BrowserImageElement }).Image;
    if (!url || typeof ImageCtor !== "function") return null;
    const img = new ImageCtor();
    img.crossOrigin = "anonymous";
    img.addEventListener("load", onReady, { once: true });
    img.src = url;
    meshImageCache.set(texture, img);
    return img.complete && img.naturalWidth > 0 ? img : null;
  };

  const fnv1a64Bytes = (bytes: Uint8Array): bigint => {
    let h = FNV64_OFFSET_BASIS;
    for (let i = 0; i < bytes.length; i++) {
      h = ((h ^ BigInt(bytes[i]!)) * FNV64_PRIME) & FNV64_MASK;
    }
    return h;
  };

  const renderMeshToNode = (rec: DomNodeRecord, texture: number, bytes: Uint8Array): void => {
    if (texture < 0 || bytes.byteLength < 8) {
      rec.meshPending = undefined;
      if (rec.meshCanvas) {
        const ctx = rec.meshCanvas.getContext("2d");
        ctx?.clearRect(0, 0, rec.meshCanvas.width, rec.meshCanvas.height);
        rec.meshCanvas.style.setProperty("display", "none");
      }
      return;
    }
    const dv = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
    const vcount = dv.getUint16(0, true);
    const icount = dv.getUint16(2, true);
    if (vcount === 0 || icount === 0 || icount % 3 !== 0) return;
    const vertBytes = vcount * 16;
    const idxBytes = icount * 2;
    if (bytes.byteLength !== 8 + vertBytes + idxBytes) return;

    const img = getMeshImage(texture, () => {
      if (!rec.destroyed && rec.meshPending && rec.meshPending.texture === texture) {
        renderMeshToNode(rec, rec.meshPending.texture, rec.meshPending.bytes);
      }
    });
    if (!img) {
      rec.meshPending = { texture, bytes: bytes.slice() };
      return;
    }
    rec.meshPending = undefined;

    let canvas = rec.meshCanvas;
    if (!canvas) {
      canvas = doc.createElement("canvas") as unknown as BrowserCanvasElement;
      canvas.style.setProperty("position", "absolute");
      canvas.style.setProperty("left", "0px");
      canvas.style.setProperty("top", "0px");
      canvas.style.setProperty("pointer-events", "none");
      rec.el.appendChild(canvas);
      rec.meshCanvas = canvas;
    }
    const htmlEl = rec.el as BrowserDomElement & { offsetWidth?: number; offsetHeight?: number };
    const w = Math.max(
      1,
      Math.round(htmlEl.offsetWidth || parseFloat(htmlEl.style.getPropertyValue("width")) || viewport.w),
    );
    const h = Math.max(
      1,
      Math.round(htmlEl.offsetHeight || parseFloat(htmlEl.style.getPropertyValue("height")) || viewport.h),
    );
    if (canvas.width !== w || canvas.height !== h) {
      canvas.width = w;
      canvas.height = h;
      canvas.style.setProperty("width", `${w}px`);
      canvas.style.setProperty("height", `${h}px`);
    }
    canvas.style.setProperty("display", "block");
    const ctx = canvas.getContext("2d");
    if (!ctx) return;
    ctx.clearRect(0, 0, w, h);

    const iw = img.naturalWidth;
    const ih = img.naturalHeight;
    const idxBase = 8 + vertBytes;

    for (let t = 0; t < icount; t += 3) {
      const i0 = dv.getUint16(idxBase + t * 2, true);
      const i1 = dv.getUint16(idxBase + (t + 1) * 2, true);
      const i2 = dv.getUint16(idxBase + (t + 2) * 2, true);
      if (i0 >= vcount || i1 >= vcount || i2 >= vcount) continue;
      const o0 = 8 + i0 * 16;
      const o1 = 8 + i1 * 16;
      const o2 = 8 + i2 * 16;
      const x0 = dv.getFloat32(o0, true);
      const y0 = dv.getFloat32(o0 + 4, true);
      const u0 = dv.getFloat32(o0 + 8, true) * iw;
      const v0 = dv.getFloat32(o0 + 12, true) * ih;
      const x1 = dv.getFloat32(o1, true);
      const y1 = dv.getFloat32(o1 + 4, true);
      const u1 = dv.getFloat32(o1 + 8, true) * iw;
      const v1 = dv.getFloat32(o1 + 12, true) * ih;
      const x2 = dv.getFloat32(o2, true);
      const y2 = dv.getFloat32(o2 + 4, true);
      const u2 = dv.getFloat32(o2 + 8, true) * iw;
      const v2 = dv.getFloat32(o2 + 12, true) * ih;

      const du1 = u1 - u0;
      const dv1 = v1 - v0;
      const du2 = u2 - u0;
      const dv2 = v2 - v0;
      const det = du1 * dv2 - du2 * dv1;
      if (Math.abs(det) < 1e-4) continue;
      const invDet = 1 / det;
      const dx1 = x1 - x0;
      const dy1 = y1 - y0;
      const dx2 = x2 - x0;
      const dy2 = y2 - y0;
      const a = (dx1 * dv2 - dx2 * dv1) * invDet;
      const b = (dy1 * dv2 - dy2 * dv1) * invDet;
      const c = (dx2 * du1 - dx1 * du2) * invDet;
      const d = (dy2 * du1 - dy1 * du2) * invDet;
      const e = x0 - a * u0 - c * v0;
      const f = y0 - b * u0 - d * v0;

      // Slight outward centroid expansion eliminates hairline AA seams in Canvas2D.
      const cx = (x0 + x1 + x2) / 3;
      const cy = (y0 + y1 + y2) / 3;
      const expand = (px: number, py: number): [number, number] => {
        const vx = px - cx;
        const vy = py - cy;
        const len = Math.hypot(vx, vy);
        if (len < 1e-4) return [px, py];
        const s = 0.4 / len;
        return [px + vx * s, py + vy * s];
      };
      const [ex0, ey0] = expand(x0, y0);
      const [ex1, ey1] = expand(x1, y1);
      const [ex2, ey2] = expand(x2, y2);

      ctx.save();
      ctx.beginPath();
      ctx.moveTo(ex0, ey0);
      ctx.lineTo(ex1, ey1);
      ctx.lineTo(ex2, ey2);
      ctx.closePath();
      ctx.clip();
      ctx.transform(a, b, c, d, e, f);
      ctx.drawImage(img, 0, 0);
      ctx.restore();
    }
  };

  const setMesh = (
    id: number,
    texture: number,
    data: ArrayBufferView | ArrayBuffer | null | undefined,
  ): void => {
    frameHostOps += 1;
    const rec = nodes.get(id);
    if (!rec || rec.destroyed) return;
    let bytes: Uint8Array;
    if (data == null) {
      bytes = new Uint8Array(0);
    } else if (data instanceof Uint8Array) {
      bytes = data;
    } else if (ArrayBuffer.isView(data)) {
      bytes = new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
    } else {
      bytes = new Uint8Array(data);
    }
    if (texture < 0 || bytes.byteLength === 0) {
      rec.meshTexture = -1;
      rec.meshLen = 0;
      rec.meshHash = 0n;
    } else {
      rec.meshTexture = texture;
      rec.meshLen = bytes.byteLength;
      rec.meshHash = fnv1a64Bytes(bytes);
    }
    renderMeshToNode(rec, texture, bytes);
  };

  const setImage = (id: number, texture: number): void => {
    frameHostOps += 1;
    const rec = nodes.get(id);
    if (!rec || rec.destroyed) return;
    rec.imageTexture = texture;
    rec.el.dataset.puiTexture = String(texture);
    applyNodeStyles(rec);
  };

  const setFocus = (id: number): void => {
    frameHostOps += 1;
    const prev = focusedId;
    focusedId = id > 0 && nodes.has(id) ? id : 0;
    if (prev > 0 && prev !== focusedId) {
      const prevRec = nodes.get(prev);
      if (prevRec && !prevRec.destroyed) {
        delete prevRec.el.dataset.puiFocused;
        applyNodeStyles(prevRec);
      }
    }
    if (focusedId > 0) {
      const nextRec = nodes.get(focusedId);
      if (nextRec && !nextRec.destroyed) {
        nextRec.el.dataset.puiFocused = "1";
        applyNodeStyles(nextRec);
      }
    }
  };

  const setActive = (id: number, on: number): void => {
    frameHostOps += 1;
    const rec = nodes.get(id);
    if (!rec || rec.destroyed) return;
    const isActive = on !== 0;
    if (rec.active !== isActive) {
      rec.active = isActive;
      if (isActive) {
        rec.el.dataset.puiActive = "1";
      } else {
        delete rec.el.dataset.puiActive;
      }
      applyNodeStyles(rec);
    }
  };

  const setDebugName = (id: number, name: string): void => {
    const rec = nodes.get(id);
    if (!rec || rec.destroyed) return;
    rec.debugName = name || undefined;
    if (name) {
      rec.el.dataset.puiDebug = name;
    } else {
      delete rec.el.dataset.puiDebug;
    }
  };

  const syncDebugNames = (): void => {
    for (const rec of nodes.values()) {
      if (rec.destroyed || rec.id === ROOT_NODE_ID) continue;
      const dbg = __pui_getNodeDebugName(rec.id);
      if (dbg !== rec.debugName) {
        setDebugName(rec.id, dbg ?? "");
      }
    }
  };

  const getScale = (): { rootRect: BrowserDomRect; scaleX: number; scaleY: number } => {
    const rootRect = rootEl.getBoundingClientRect();
    const scaleX = rootRect.width > 0 ? rootRect.width / viewport.w : 1;
    const scaleY = rootRect.height > 0 ? rootRect.height / viewport.h : 1;
    return { rootRect, scaleX, scaleY };
  };

  const getNodeBounds = (id: number): HitRect | null => {
    if (id === ROOT_NODE_ID) {
      return { x: 0, y: 0, w: viewport.w, h: viewport.h };
    }
    const rec = nodes.get(id);
    if (!rec || rec.destroyed) return null;
    const { rootRect, scaleX, scaleY } = getScale();
    const r = rec.el.getBoundingClientRect();
    if (r.width > 0 || r.height > 0) {
      return {
        x: (r.left - rootRect.left) / scaleX,
        y: (r.top - rootRect.top) / scaleY,
        w: r.width / scaleX,
        h: r.height / scaleY,
      };
    }
    // Fallback for headless/mock DOMs without layout engine
    const w = rec.props.get(PROP_ID.width) ?? 0;
    const h = rec.props.get(PROP_ID.height) ?? 0;
    const x = (rec.props.get(PROP_ID.insetL) ?? 0) + (rec.props.get(PROP_ID.translateX) ?? 0);
    const y = (rec.props.get(PROP_ID.insetT) ?? 0) + (rec.props.get(PROP_ID.translateY) ?? 0);
    return { x, y, w, h };
  };

  const isNodeHiddenInTree = (id: number): boolean => {
    let cur = id;
    let guard = 0;
    while (cur > 0 && guard < 128) {
      const rec = nodes.get(cur);
      if (!rec || rec.destroyed) return true;
      if (rec.props.get(PROP_ID.display) === 1) return true;
      cur = rec.parent;
      guard += 1;
    }
    return false;
  };

  const hitTest = (x: number, y: number): number => {
    const { rootRect, scaleX, scaleY } = getScale();

    if (
      typeof doc.elementsFromPoint === "function" &&
      rootRect.width > 0 &&
      rootRect.height > 0
    ) {
      const clientX = rootRect.left + x * scaleX;
      const clientY = rootRect.top + y * scaleY;
      const stack = doc.elementsFromPoint(clientX, clientY);
      for (let i = 0; i < stack.length; i++) {
        let cur: BrowserDomElement | null | undefined = stack[i] as BrowserDomElement;
        while (cur && cur !== rootEl) {
          const rawId = cur.dataset?.puiId;
          if (rawId !== undefined) {
            const nid = Number(rawId);
            const rec = nodes.get(nid);
            if (
              rec &&
              !rec.destroyed &&
              nid !== ROOT_NODE_ID &&
              rec.props.get(PROP_ID.hitPass) !== 1 &&
              !isNodeHiddenInTree(nid)
            ) {
              return nid;
            }
            // If this node has hitPass=1, skip it and let elementsFromPoint check underlying elements
            break;
          }
          cur = cur.parentElement ?? cur.parentNode ?? null;
        }
      }
      return 0;
    }

    // Fallback reverse paint-order tree walk (used in headless/unit-test DOMs)
    const walkHit = (id: number): number => {
      const rec = nodes.get(id);
      if (!rec || rec.destroyed || rec.props.get(PROP_ID.display) === 1) return 0;
      for (let i = rec.children.length - 1; i >= 0; i--) {
        const childHit = walkHit(rec.children[i]!);
        if (childHit > 0) return childHit;
      }
      if (id === ROOT_NODE_ID || rec.props.get(PROP_ID.hitPass) === 1) return 0;
      const b = getNodeBounds(id);
      if (b && b.w > 0 && b.h > 0 && x >= b.x && x <= b.x + b.w && y >= b.y && y <= b.y + b.h) {
        return id;
      }
      return 0;
    };
    return walkHit(ROOT_NODE_ID);
  };

  const loadStylesJson = (stylesJson: string | StylesJsonDocument): void => {
    const parsed: StylesJsonDocument =
      typeof stylesJson === "string" ? (JSON.parse(stylesJson) as StylesJsonDocument) : stylesJson;
    if (Array.isArray(parsed.styles)) {
      for (let i = 0; i < parsed.styles.length; i++) {
        const entry = parsed.styles[i]!;
        const canonical = canonicalizeClassNames(entry.classes);
        idToStyle.set(entry.id, canonical);
        if (canonical.length > 0) {
          styleToId.set(canonical, entry.id);
        }
        if (entry.id >= nextStyleId) {
          nextStyleId = entry.id + 1;
        }
      }
    }
    if (Array.isArray(parsed.images)) {
      for (let i = 0; i < parsed.images.length; i++) {
        const img = parsed.images[i]!;
        textureIdToPath.set(img.id, img.path);
      }
    }
    // Re-apply styles to any already-created nodes using newly loaded entries
    for (const rec of nodes.values()) {
      if (!rec.destroyed && rec.id !== ROOT_NODE_ID && rec.styleId >= 0) {
        applyNodeStyles(rec);
      }
    }
  };

  const countAttached = (id: number): number => {
    const rec = nodes.get(id);
    if (!rec || rec.destroyed) return 0;
    let total = 1;
    for (let i = 0; i < rec.children.length; i++) {
      total += countAttached(rec.children[i]!);
    }
    return total;
  };

  const collectTextParts = (id: number, out: string[]): void => {
    const rec = nodes.get(id);
    if (!rec || rec.destroyed || rec.props.get(PROP_ID.display) === 1) return;
    if (rec.text.length > 0) {
      out.push(rec.text);
    }
    for (let i = 0; i < rec.children.length; i++) {
      collectTextParts(rec.children[i]!, out);
    }
  };

  const findNodeId = (query: string): number => {
    let partialMatch = 0;
    const walk = (id: number): number => {
      const rec = nodes.get(id);
      if (!rec || rec.destroyed) return 0;
      const dbg = rec.debugName ?? __pui_getNodeDebugName(id);
      if (dbg === query) return id;
      if (rec.text === query) return id;
      if (partialMatch === 0 && rec.text.length > 0 && rec.text.includes(query)) {
        partialMatch = id;
      }
      for (let i = 0; i < rec.children.length; i++) {
        const hit = walk(rec.children[i]!);
        if (hit > 0) return hit;
      }
      return 0;
    };
    const exact = walk(ROOT_NODE_ID);
    return exact > 0 ? exact : partialMatch;
  };

  const hashSubtree = (id: number, seed: bigint): bigint => {
    const rec = nodes.get(id);
    if (!rec || rec.destroyed) return seed;
    const cls = rec.styleId >= 0 ? (idToStyle.get(rec.styleId) ?? `s:${rec.styleId}`) : "";
    let propStr = "";
    if (rec.props.size > 0) {
      const keys = Array.from(rec.props.keys()).sort((a, b) => a - b);
      for (let i = 0; i < keys.length; i++) {
        const k = keys[i]!;
        const v = rec.props.get(k)!;
        const normV = Object.is(v, -0) ? 0 : Math.round(v * 1000) / 1000;
        propStr += `${k}=${normV};`;
      }
    }
    const meshPart =
      rec.meshTexture >= 0 || rec.meshLen > 0
        ? `|m:${rec.meshTexture}:${rec.meshLen}:${rec.meshHash.toString(16)}`
        : "";
    let h = fnv1a64UpdateStr(
      seed,
      `(${rec.type}|${cls}|${propStr}|${JSON.stringify(rec.text)}|${rec.imageTexture}|${focusedId === rec.id ? 1 : 0}|${rec.active ? 1 : 0}${meshPart}[`,
    );
    for (let i = 0; i < rec.children.length; i++) {
      h = hashSubtree(rec.children[i]!, h);
    }
    return fnv1a64UpdateStr(h, "])");
  };

  const ui: PuiHostUi = {
    __viewport: viewport,
    __tickHz: tickHz,
    __pui_ports: options.ports ?? {},
    __pui_textures: options.textures ?? {},
    __buttons: options.buttons,

    __styleId(classString: string): number {
      const canonical = canonicalizeClassNames(classString);
      if (canonical.length === 0) return -1;
      let id = styleToId.get(canonical);
      if (id === undefined) {
        id = nextStyleId++;
        styleToId.set(canonical, id);
        idToStyle.set(id, canonical);
      }
      return id;
    },

    __pui_mount<M>(app: PuiMountedApp<M>): void {
      if (app.version !== 1) {
        throw new Error(`Unsupported Linear Application Protocol version: ${app.version}`);
      }
      mountedApp = app;
    },

    createNode(type: number): number {
      const id = nextNodeId++;
      createNodeWithId(id, type);
      return id;
    },

    destroyNode,
    insertBefore,
    removeChild,
    setStyle,
    setProp,
    animate,
    cancelAnim,
    setText,
    replaceText: setText,
    setImage,
    setMesh,
    setFocus,
    setActive,
    hitTest,
    hitTestBounds: hitTest,
    measureText(text: string, fontSlot: number): number {
      return deterministicMeasureTextPx(text, fontSlot);
    },
    getNodeBounds,

    flushCommands(words: Int32Array, wordLen?: number): number {
      const len = wordLen ?? words.length;
      let i = 0;
      let executed = 0;
      while (i < len) {
        const op = words[i++]! | 0;
        switch (op) {
          case 0: // CMD_NOP
            break;
          case 1: // CMD_CREATE_NODE
            ui.createNode(words[i++]! | 0);
            executed += 1;
            break;
          case 2: // CMD_CREATE_NODE_WITH_ID
            createNodeWithId(words[i++]! | 0, words[i++]! | 0);
            executed += 1;
            break;
          case 3: // NATIVE_CMD_DESTROY_NODE
            destroyNode(words[i++]! | 0);
            executed += 1;
            break;
          case 4: // NATIVE_CMD_INSERT_BEFORE
            insertBefore(words[i++]! | 0, words[i++]! | 0, words[i++]! | 0);
            executed += 1;
            break;
          case 5: // NATIVE_CMD_REMOVE_CHILD
            removeChild(words[i++]! | 0, words[i++]! | 0);
            executed += 1;
            break;
          case 6: // NATIVE_CMD_SET_STYLE
            setStyle(words[i++]! | 0, words[i++]! | 0);
            executed += 1;
            break;
          case 7: {
            // NATIVE_CMD_SET_PROP_BITS
            const id = words[i++]! | 0;
            const propId = words[i++]! | 0;
            u32ConvView[0] = words[i++]! >>> 0;
            u32ConvView[1] = words[i++]! >>> 0;
            setProp(id, propId, f64ConvView[0]!);
            executed += 1;
            break;
          }
          case 8: {
            // NATIVE_CMD_SET_PROP_INT
            const id = words[i++]! | 0;
            const propId = words[i++]! | 0;
            const val = words[i++]! | 0;
            setProp(id, propId, val);
            executed += 1;
            break;
          }
          case 9: // NATIVE_CMD_SET_IMAGE
            setImage(words[i++]! | 0, words[i++]! | 0);
            executed += 1;
            break;
          case 10: // NATIVE_CMD_SET_FOCUS
            setFocus(words[i++]! | 0);
            executed += 1;
            break;
          case 11: // NATIVE_CMD_SET_ACTIVE
            setActive(words[i++]! | 0, words[i++]! | 0);
            executed += 1;
            break;
          case 12: // NATIVE_CMD_SET_NODE_BOUNDS (no-op in DOM host)
            i += 5;
            executed += 1;
            break;
          case 13: {
            // NATIVE_CMD_SET_TEXT_UTF8
            const id = words[i++]! | 0;
            const byteLen = words[i++]! | 0;
            const wordCount = (byteLen + 3) >> 2;
            const text = decodeUtf8FromInt32Words(words, i, byteLen);
            i += wordCount;
            setText(id, text);
            executed += 1;
            break;
          }
          default:
            throw new Error(`BrowserDomHost.flushCommands: unknown opcode ${op}`);
        }
      }
      return executed;
    },

    flushCommandBuffer(ops: Float64Array, opWords: number, strings: readonly string[]): void {
      let i = 0;
      while (i < opWords) {
        const op = ops[i]!;
        switch (op) {
          case CMD_DESTROY_NODE:
            destroyNode(ops[i + 1]!);
            i += 2;
            break;
          case CMD_INSERT_BEFORE:
            insertBefore(ops[i + 1]!, ops[i + 2]!, ops[i + 3]!);
            i += 4;
            break;
          case CMD_REMOVE_CHILD:
            removeChild(ops[i + 1]!, ops[i + 2]!);
            i += 3;
            break;
          case CMD_SET_STYLE:
            setStyle(ops[i + 1]!, ops[i + 2]!);
            i += 3;
            break;
          case CMD_SET_PROP:
            setProp(ops[i + 1]!, ops[i + 2]!, ops[i + 3]!);
            i += 4;
            break;
          case CMD_SET_TEXT:
            setText(ops[i + 1]!, strings[ops[i + 2]!] ?? "");
            i += 3;
            break;
          case CMD_SET_IMAGE:
            setImage(ops[i + 1]!, ops[i + 2]!);
            i += 3;
            break;
          case CMD_SET_FOCUS:
            setFocus(ops[i + 1]!);
            i += 2;
            break;
          case CMD_SET_ACTIVE:
            setActive(ops[i + 1]!, ops[i + 2]!);
            i += 3;
            break;
          default:
            throw new Error(`BrowserDomHost.flushCommandBuffer: unknown opcode ${op}`);
        }
      }
    },
  };

  const wasmCallbacks: WasmUiBackendCallbacks = {
    createNodeWithId,
    destroyNode,
    insertBefore,
    removeChild,
    setStyle,
    setProp,
    animate,
    cancelAnim,
    setText,
    setImage,
    setMesh,
    setFocus,
    setActive,
    setDebugName,
    hitTest,
    getNodeBounds(id: number): Float64Array | null {
      const b = getNodeBounds(id);
      if (!b) return null;
      return new Float64Array([b.x, b.y, b.w, b.h]);
    },
  };

  initRootRecord();
  if (options.stylesJson !== undefined) {
    loadStylesJson(options.stylesJson);
  }

  return {
    ui,
    wasmCallbacks,
    rootEl,
    viewport,
    loadStylesJson,
    getMountedApp: () => mountedApp,
    getNodeElement(id: number): BrowserDomElement | null {
      const rec = nodes.get(id);
      return rec && !rec.destroyed ? rec.el : null;
    },
    setDebugName,
    syncDebugNames,
    hitTest,
    getNodeBounds,
    collectVisibleText(id = ROOT_NODE_ID): string {
      const parts: string[] = [];
      collectTextParts(id, parts);
      return parts.join(" ");
    },
    findNodeId,
    checksumHex(): string {
      const h = hashSubtree(ROOT_NODE_ID, FNV64_OFFSET_BASIS);
      return h.toString(16).padStart(16, "0");
    },
    liveNodeCount(): number {
      return countAttached(ROOT_NODE_ID);
    },
    consumeFrameHostOps(): number {
      const count = frameHostOps;
      frameHostOps = 0;
      return count;
    },
    reset(): void {
      nodes.clear();
      nextNodeId = 2;
      focusedId = 0;
      frameHostOps = 0;
      mountedApp = null;
      initRootRecord();
    },
  };
}

// ---------------------------------------------------------------------------
// 3. Browser Input Controller (Pointers, Wheel-to-Pan, Hardware Buttons)
// ---------------------------------------------------------------------------

export interface SampledBrowserFrameInput {
  readonly buttons: number;
  readonly touches: Uint32Array | null;
  readonly hits: Int32Array | null;
  readonly hasActivity: boolean;
}

interface ActivePointerContact {
  readonly contactId: number;
  readonly pointerId: number;
  x: number;
  y: number;
  readonly hitNodeId: number;
  cancelled: boolean;
  deliveredDown: boolean;
  pendingRelease: boolean;
}

interface WheelPanGesture {
  readonly contactId: number;
  readonly startX: number;
  readonly startY: number;
  curY: number;
  readonly hitNodeId: number;
  phase: "down" | "move" | "up";
}

interface ActiveButtonPulse {
  readonly mask: number;
  remainingFrames: number;
}

const MAX_BROWSER_CONTACTS = 8;
const WHEEL_CONTACT_ID = 7;

export class BrowserInputController {
  private readonly rootEl: BrowserDomElement;
  private readonly host: BrowserDomHost;
  private readonly customButtons?: Readonly<Record<string, number>>;

  private readonly activePointers = new Map<number, ActivePointerContact>();
  private readonly usedContactIds = new Uint8Array(MAX_BROWSER_CONTACTS);
  private wheelPan: WheelPanGesture | null = null;
  private heldButtonsMask = 0;
  private latchedButtonsMask = 0;
  private readonly pulses: ActiveButtonPulse[] = [];
  private prevSampledButtons = 0;
  private hadTransition = false;
  private disposed = false;

  private readonly onPointerDownBound: (ev: any) => void;
  private readonly onPointerMoveBound: (ev: any) => void;
  private readonly onPointerUpBound: (ev: any) => void;
  private readonly onPointerCancelBound: (ev: any) => void;
  private readonly onWheelBound: (ev: any) => void;

  constructor(
    rootEl: BrowserDomElement,
    host: BrowserDomHost,
    options?: { readonly buttons?: Readonly<Record<string, number>> },
  ) {
    this.rootEl = rootEl;
    this.host = host;
    this.customButtons = options?.buttons;

    this.onPointerDownBound = (ev) => this.handlePointerDown(ev);
    this.onPointerMoveBound = (ev) => this.handlePointerMove(ev);
    this.onPointerUpBound = (ev) => this.handlePointerUp(ev);
    this.onPointerCancelBound = (ev) => this.handlePointerCancel(ev);
    this.onWheelBound = (ev) => this.handleWheel(ev);

    rootEl.addEventListener?.("pointerdown", this.onPointerDownBound);
    rootEl.addEventListener?.("pointermove", this.onPointerMoveBound);
    rootEl.addEventListener?.("pointerup", this.onPointerUpBound);
    rootEl.addEventListener?.("pointercancel", this.onPointerCancelBound);
    rootEl.addEventListener?.("wheel", this.onWheelBound, { passive: false });
  }

  private toLogicalCoords(clientX: number, clientY: number): { x: number; y: number } {
    const rect = this.rootEl.getBoundingClientRect();
    const scaleX = rect.width > 0 ? rect.width / this.host.viewport.w : 1;
    const scaleY = rect.height > 0 ? rect.height / this.host.viewport.h : 1;
    const x = Math.max(0, Math.min(this.host.viewport.w, (clientX - rect.left) / scaleX));
    const y = Math.max(0, Math.min(this.host.viewport.h, (clientY - rect.top) / scaleY));
    return { x, y };
  }

  private allocContactId(): number {
    for (let i = 0; i < MAX_BROWSER_CONTACTS - 1; i++) {
      if (this.usedContactIds[i] === 0) {
        this.usedContactIds[i] = 1;
        return i;
      }
    }
    return -1;
  }

  private releaseContactId(cid: number): void {
    if (cid >= 0 && cid < MAX_BROWSER_CONTACTS) {
      this.usedContactIds[cid] = 0;
    }
  }

  private resolveMask(maskOrName: number | string): number {
    return typeof maskOrName === "number"
      ? maskOrName | 0
      : resolveButtonMask(maskOrName, this.customButtons);
  }

  public handlePointerDown(ev: {
    pointerId?: number;
    clientX: number;
    clientY: number;
    preventDefault?: () => void;
  }): void {
    if (this.disposed) return;
    const pointerId = ev.pointerId ?? 0;
    const { x, y } = this.toLogicalCoords(ev.clientX, ev.clientY);
    const existing = this.activePointers.get(pointerId);
    if (existing) {
      existing.x = x;
      existing.y = y;
      existing.cancelled = false;
      existing.pendingRelease = false;
      this.hadTransition = true;
      return;
    }
    const cid = this.allocContactId();
    if (cid < 0) return;
    const hitNodeId = this.host.hitTest(x, y);
    this.activePointers.set(pointerId, {
      contactId: cid,
      pointerId,
      x,
      y,
      hitNodeId,
      cancelled: false,
      deliveredDown: false,
      pendingRelease: false,
    });
    this.hadTransition = true;
    try {
      this.rootEl.setPointerCapture?.(pointerId);
    } catch {
      // Synthetic events in tests may not support pointer capture
    }
  }

  public handlePointerMove(ev: { pointerId?: number; clientX: number; clientY: number }): void {
    if (this.disposed) return;
    const pointerId = ev.pointerId ?? 0;
    const contact = this.activePointers.get(pointerId);
    if (!contact) return;
    const { x, y } = this.toLogicalCoords(ev.clientX, ev.clientY);
    contact.x = x;
    contact.y = y;
    this.hadTransition = true;
  }

  public handlePointerUp(ev: { pointerId?: number; clientX?: number; clientY?: number }): void {
    if (this.disposed) return;
    const pointerId = ev.pointerId ?? 0;
    const contact = this.activePointers.get(pointerId);
    if (!contact) return;
    if (typeof ev.clientX === "number" && typeof ev.clientY === "number") {
      const { x, y } = this.toLogicalCoords(ev.clientX, ev.clientY);
      contact.x = x;
      contact.y = y;
    }
    if (!contact.deliveredDown) {
      // Preserve a fast tap (down + up within one frame) so the DOWN edge is emitted first
      contact.pendingRelease = true;
    } else {
      this.activePointers.delete(pointerId);
      this.releaseContactId(contact.contactId);
    }
    this.hadTransition = true;
    try {
      this.rootEl.releasePointerCapture?.(pointerId);
    } catch {
      // ignore
    }
  }

  public handlePointerCancel(ev: { pointerId?: number }): void {
    if (this.disposed) return;
    const pointerId = ev.pointerId ?? 0;
    const contact = this.activePointers.get(pointerId);
    if (!contact) return;
    contact.cancelled = true;
    this.hadTransition = true;
  }

  public handleWheel(ev: {
    clientX: number;
    clientY: number;
    deltaY: number;
    preventDefault?: () => void;
  }): void {
    if (this.disposed) return;
    if (!Number.isFinite(ev.deltaY) || ev.deltaY === 0) return;
    ev.preventDefault?.();

    const { x, y } = this.toLogicalCoords(ev.clientX, ev.clientY);
    const rawDelta = Math.max(-120, Math.min(120, ev.deltaY));
    const minPanDelta = 14;
    const effectiveDelta =
      Math.abs(rawDelta) < minPanDelta ? (rawDelta > 0 ? minPanDelta : -minPanDelta) : rawDelta;

    if (this.wheelPan && this.wheelPan.phase !== "up") {
      // Extend active synthetic wheel pan smoothly
      this.wheelPan.curY = Math.max(
        0,
        Math.min(this.host.viewport.h, this.wheelPan.curY - effectiveDelta),
      );
      this.wheelPan.phase = "move";
      this.hadTransition = true;
      return;
    }

    const hitNodeId = this.host.hitTest(x, y);
    if (hitNodeId <= 0) return;

    const startY = Math.max(40, Math.min(this.host.viewport.h - 40, y));
    this.wheelPan = {
      contactId: WHEEL_CONTACT_ID,
      startX: x,
      startY,
      curY: Math.max(0, Math.min(this.host.viewport.h, startY - effectiveDelta)),
      hitNodeId,
      phase: "down",
    };
    this.hadTransition = true;
  }

  public setButton(maskOrName: number | string, down: boolean): void {
    const mask = this.resolveMask(maskOrName);
    if (down) {
      this.heldButtonsMask |= mask;
      this.latchedButtonsMask |= mask;
    } else {
      this.heldButtonsMask &= ~mask;
    }
    this.hadTransition = true;
  }

  public pulseButton(maskOrName: number | string, holdFrames = 2): void {
    const mask = this.resolveMask(maskOrName);
    const frames = Math.max(1, holdFrames | 0);
    this.pulses.push({ mask, remainingFrames: frames });
    this.hadTransition = true;
  }

  public sampleFrame(): SampledBrowserFrameInput {
    // 1. Compute combined button mask (held + latched sub-frame presses + active pulses)
    let buttons = this.heldButtonsMask | this.latchedButtonsMask;
    if (this.latchedButtonsMask !== 0) {
      const releasedAlready = this.latchedButtonsMask & ~this.heldButtonsMask;
      this.latchedButtonsMask = 0;
      if (releasedAlready !== 0) {
        // Ensure next frame observes the button release edge
        this.hadTransition = true;
      }
    }
    if (this.pulses.length > 0) {
      let write = 0;
      for (let i = 0; i < this.pulses.length; i++) {
        const p = this.pulses[i]!;
        buttons |= p.mask;
        p.remainingFrames -= 1;
        if (p.remainingFrames > 0) {
          this.pulses[write++] = p;
        } else {
          // Ensure next frame sees the button release edge
          this.hadTransition = true;
        }
      }
      this.pulses.length = write;
    }

    // 2. Pack active pointers + synthetic wheel gesture
    const touchWords: number[] = [];
    const hitIds: number[] = [];
    const toRemoveAfterEmit: number[] = [];
    let needsFollowupReleaseFrame = false;

    for (const contact of this.activePointers.values()) {
      touchWords.push(packTouchWord(contact.contactId, contact.x, contact.y, contact.cancelled));
      hitIds.push(contact.hitNodeId);
      contact.deliveredDown = true;
      if (contact.cancelled || contact.pendingRelease) {
        toRemoveAfterEmit.push(contact.pointerId);
        if (contact.pendingRelease) {
          needsFollowupReleaseFrame = true;
        }
      }
    }

    for (let i = 0; i < toRemoveAfterEmit.length; i++) {
      const pid = toRemoveAfterEmit[i]!;
      const c = this.activePointers.get(pid);
      if (c) {
        this.activePointers.delete(pid);
        this.releaseContactId(c.contactId);
      }
    }

    if (this.wheelPan) {
      const wp = this.wheelPan;
      if (wp.phase === "down") {
        touchWords.push(packTouchWord(wp.contactId, wp.startX, wp.startY, false));
        hitIds.push(wp.hitNodeId);
        wp.phase = "move";
        this.hadTransition = true;
      } else if (wp.phase === "move") {
        touchWords.push(packTouchWord(wp.contactId, wp.startX, wp.curY, false));
        hitIds.push(wp.hitNodeId);
        wp.phase = "up";
        this.hadTransition = true;
      } else {
        // Release frame: omit wheel contact from touches and clear
        this.wheelPan = null;
        this.hadTransition = true;
      }
    }

    const touches = touchWords.length > 0 ? new Uint32Array(touchWords) : null;
    const hits = hitIds.length > 0 ? new Int32Array(hitIds) : null;

    const hasActivity =
      touches !== null ||
      buttons !== 0 ||
      buttons !== this.prevSampledButtons ||
      this.hadTransition;

    this.prevSampledButtons = buttons;
    // Keep hadTransition=true if a wheel pan, fast tap release, or pulse still needs its next step
    this.hadTransition =
      needsFollowupReleaseFrame || this.wheelPan !== null || this.pulses.length > 0;

    return {
      buttons,
      touches,
      hits,
      hasActivity,
    };
  }

  public dispose(): void {
    if (this.disposed) return;
    this.disposed = true;
    this.rootEl.removeEventListener?.("pointerdown", this.onPointerDownBound);
    this.rootEl.removeEventListener?.("pointermove", this.onPointerMoveBound);
    this.rootEl.removeEventListener?.("pointerup", this.onPointerUpBound);
    this.rootEl.removeEventListener?.("pointercancel", this.onPointerCancelBound);
    this.rootEl.removeEventListener?.("wheel", this.onWheelBound);
    this.activePointers.clear();
    this.usedContactIds.fill(0);
    this.wheelPan = null;
    this.pulses.length = 0;
    this.heldButtonsMask = 0;
  }
}

export function createBrowserInputController(
  rootEl: BrowserDomElement,
  host: BrowserDomHost,
  options?: { readonly buttons?: Readonly<Record<string, number>> },
): BrowserInputController {
  return new BrowserInputController(rootEl, host, options);
}

// ---------------------------------------------------------------------------
// 4. Pure Browser JS App Runner (`mountBrowserApp`)
// ---------------------------------------------------------------------------

export interface BrowserFrameTelemetry {
  readonly tick: number;
  readonly skippedIdle: boolean;
  readonly preFlags: number;
  readonly hostOps: number;
  readonly liveNodes: number;
  readonly nextWake: number;
  readonly frameTimeMs: number;
  readonly frameCost: Readonly<FrameCostMetrics>;
}

export interface MountBrowserAppOptions {
  readonly rootEl: BrowserDomElement;
  readonly document?: BrowserDocumentLike;
  readonly viewport?: { readonly w: number; readonly h: number };
  readonly tickHz?: number;
  readonly ports?: Record<string, PortImplementation>;
  readonly buttons?: Readonly<Record<string, number>>;
  readonly textures?: Record<string, number>;
  readonly stylesJson?: string | StylesJsonDocument;
  readonly initialEncodedModel?: string;
  readonly devtools?: boolean;
  readonly autoStart?: boolean;
  readonly onFrame?: (telemetry: BrowserFrameTelemetry) => void;
  readonly onError?: (error: Error) => void;
}

export interface BrowserAppHandle<M> {
  readonly host: BrowserDomHost;
  readonly input: BrowserInputController;
  unmount(): void;
  setButton(maskOrName: number | string, down: boolean): void;
  pulseButton(maskOrName: number | string, holdFrames?: number): void;
  notifyExternalEvent(): void;
  wakeNow(): void;
  encodeModel(): string;
  getModel(): M;
  getDevtoolsSnapshot(): string;
  getTick(): number;
  getNextWake(): number;
  pause(): void;
  resume(): void;
  isPaused(): boolean;
  stepOnce(forceWake?: boolean): BrowserFrameTelemetry;
}

const ZERO_FRAME_COST: Readonly<FrameCostMetrics> = Object.freeze({
  messages: 0,
  bindingsEvaluated: 0,
  hostOps: 0,
  nodesCreated: 0,
  nodesDestroyed: 0,
  droppedRowMessages: 0,
});

function nowHighResMs(): number {
  const perf = (globalThis as { performance?: { now?: () => number } }).performance;
  return perf && typeof perf.now === "function" ? perf.now() : Date.now();
}

export function mountBrowserApp<M>(
  appDef: AppDefinition<M>,
  options: MountBrowserAppOptions,
): BrowserAppHandle<M> {
  const tickHz = options.tickHz && options.tickHz > 0 ? options.tickHz : 60;
  const stepMs = 1000 / tickHz;

  __pui_resetAllKernelState();
  __pui_enableTreeTracking();

  const host = createBrowserDomHost({
    rootEl: options.rootEl,
    document: options.document,
    viewport: options.viewport,
    tickHz,
    ports: options.ports,
    buttons: options.buttons,
    textures: options.textures,
    stylesJson: options.stylesJson,
  });

  globalThis.ui = host.ui;
  globalThis.__pui_devtools_enabled = Boolean(options.devtools ?? true);

  const input = new BrowserInputController(options.rootEl, host, {
    buttons: options.buttons,
  });

  const app = createMountedProtocolApp(appDef);

  let externalWakePending = false;
  __pui_setPortHooks(
    (err) => {
      appDef.config.onError?.(err, { phase: "port", recovered: true });
      options.onError?.(err);
    },
    () => {
      externalWakePending = true;
    },
    () => {
      externalWakePending = true;
    },
  );

  host.ui.__pui_mount(app);

  // Protocol v1 Mount Sequence: init/decode -> view -> checkpoint -> post
  let model: M =
    options.initialEncodedModel !== undefined
      ? app.decode(options.initialEncodedModel)
      : app.init();
  app.view(model);
  host.syncDebugNames();
  app.checkpoint(model);
  let nextWake = app.post();
  host.consumeFrameHostOps();

  let tick = 0;
  let prevButtons = 0;
  let unmounted = false;
  let paused = false;
  let rafId: number | null = null;
  let lastRafTs = 0;
  let accumulatorMs = 0;

  const stepOnce = (forceWake = false): BrowserFrameTelemetry => {
    if (unmounted) {
      return {
        tick,
        skippedIdle: true,
        preFlags: 0,
        hostOps: 0,
        liveNodes: host.liveNodeCount(),
        nextWake,
        frameTimeMs: 0,
        frameCost: ZERO_FRAME_COST,
      };
    }

    tick += 1;
    const sampled = input.sampleFrame();
    const hasPendingPortWork = externalWakePending || __pui_hasPendingDeliveries();

    const shouldEnter =
      forceWake ||
      sampled.hasActivity ||
      sampled.buttons !== prevButtons ||
      hasPendingPortWork ||
      (nextWake >= 0 && tick >= nextWake);

    if (!shouldEnter) {
      prevButtons = sampled.buttons;
      const idleTelemetry: BrowserFrameTelemetry = {
        tick,
        skippedIdle: true,
        preFlags: 0,
        hostOps: 0,
        liveNodes: host.liveNodeCount(),
        nextWake,
        frameTimeMs: 0,
        frameCost: ZERO_FRAME_COST,
      };
      options.onFrame?.(idleTelemetry);
      return idleTelemetry;
    }

    externalWakePending = false;
    prevButtons = sampled.buttons;
    host.consumeFrameHostOps();

    const t0 = nowHighResMs();
    const flags = app.pre(tick, sampled.buttons, sampled.touches, sampled.hits);

    if ((flags & PRE_FLAG_STEP) !== 0) {
      try {
        model = app.step(model);
      } catch (err) {
        const msg = err instanceof Error ? err.message : String(err);
        model = app.recover(msg);
        app.view(model);
        host.syncDebugNames();
      }
    }

    if ((flags & (PRE_FLAG_STEP | PRE_FLAG_VIEW)) !== 0) {
      app.view(model);
      host.syncDebugNames();
    }

    if ((flags & PRE_FLAG_CHECKPOINT) !== 0) {
      app.checkpoint(model);
    }

    nextWake = app.post();
    const frameTimeMs = Math.max(0, nowHighResMs() - t0);
    const hostOps = host.consumeFrameHostOps();
    const frameCost = __pui_getFrameCost();

    const telemetry: BrowserFrameTelemetry = {
      tick,
      skippedIdle: false,
      preFlags: flags,
      hostOps,
      liveNodes: host.liveNodeCount(),
      nextWake,
      frameTimeMs,
      frameCost,
    };
    options.onFrame?.(telemetry);
    return telemetry;
  };

  const raf = (globalThis as { requestAnimationFrame?: (cb: (ts: number) => void) => number })
    .requestAnimationFrame;
  const caf = (globalThis as { cancelAnimationFrame?: (id: number) => void }).cancelAnimationFrame;

  const scheduleRaf = (): void => {
    if (unmounted || paused || typeof raf !== "function") return;
    rafId = raf((ts: number) => {
      rafId = null;
      if (unmounted || paused) return;
      if (lastRafTs === 0) {
        lastRafTs = ts;
      } else {
        const dt = Math.max(0, Math.min(100, ts - lastRafTs));
        lastRafTs = ts;
        accumulatorMs += dt;
        let stepsThisRaf = 0;
        while (accumulatorMs >= stepMs && stepsThisRaf < 4) {
          accumulatorMs -= stepMs;
          stepOnce(false);
          stepsThisRaf += 1;
        }
      }
      scheduleRaf();
    });
  };

  if (options.autoStart !== false) {
    scheduleRaf();
  }

  return {
    host,
    input,
    unmount(): void {
      if (unmounted) return;
      unmounted = true;
      if (rafId !== null && typeof caf === "function") {
        caf(rafId);
        rafId = null;
      }
      input.dispose();
      __pui_resetAllKernelState();
      host.reset();
      if (globalThis.ui === host.ui) {
        globalThis.ui = undefined;
      }
    },
    setButton(maskOrName: number | string, down: boolean): void {
      input.setButton(maskOrName, down);
    },
    pulseButton(maskOrName: number | string, holdFrames = 2): void {
      input.pulseButton(maskOrName, holdFrames);
    },
    notifyExternalEvent(): void {
      externalWakePending = true;
    },
    wakeNow(): void {
      externalWakePending = true;
    },
    encodeModel(): string {
      return app.encode(model);
    },
    getModel(): M {
      return model;
    },
    getDevtoolsSnapshot(): string {
      return app.__pui_devtoolsSnapshot ? app.__pui_devtoolsSnapshot() : "{}";
    },
    getTick(): number {
      return tick;
    },
    getNextWake(): number {
      return nextWake;
    },
    pause(): void {
      paused = true;
      if (rafId !== null && typeof caf === "function") {
        caf(rafId);
        rafId = null;
      }
    },
    resume(): void {
      if (!paused || unmounted) return;
      paused = false;
      lastRafTs = 0;
      accumulatorMs = 0;
      scheduleRaf();
    },
    isPaused(): boolean {
      return paused;
    },
    stepOnce,
  };
}
