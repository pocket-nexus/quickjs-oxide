export * from "./host";
export * from "./kernel";
export * from "./view";
export * from "./kinetics";
export * from "./pocket";

import { Focus, TxBound } from "./kernel";
import { BoxRect, GestureEvent, SwipeDir } from "./pocket";

/**
 * Unboxed single-precision IEEE-754 `f32` register hint for QuickJS-Oxide.
 * Erased at standard TypeScript level (`number`), lowered by QuickJS-Oxide's
 * register compiler to hardware single-precision FPU instructions (`*F32`).
 */
export type f32 = number;

// Compile-time Tailwind dynamic class composition helpers (expanded by QuickJS-Oxide's
// Perceus-UI compiler into static integer `styleId`s with 0 runtime string allocations).
export type TwArg = string | false | null | undefined | 0;

export function tw(...parts: TwArg[]): string {
  let out = "";
  for (let i = 0; i < parts.length; i = i + 1) {
    const p = parts[i];
    if (typeof p === "string" && p.length > 0) {
      out = out.length > 0 ? out + " " + p : p;
    }
  }
  return out;
}

export const cn = tw;

export function twVariants<const T extends readonly string[]>(variants: T): T {
  return variants;
}

export interface PerceusStyleObject {
  x?: number;
  left?: number;
  y?: number;
  top?: number;
  right?: number;
  bottom?: number;
  w?: number;
  width?: number;
  h?: number;
  height?: number;
  opacity?: number;
  scale?: number;
  scaleX?: number;
  scaleY?: number;
  translateX?: number;
  translateY?: number;
  rotation?: number;
  rotate?: number;
  originX?: number;
  originY?: number;
  bg?: number | string;
  bgColor?: number | string;
  backgroundColor?: number | string;
  color?: number | string;
  fgColor?: number | string;
  textColor?: number | string;
  borderColor?: number | string;
  borderWidth?: number;
  borderRadius?: number;
  radius?: number;
  fontSlot?: number;
  textAlign?: number;
  overflow?: number;
  contain?: number;
  display?: number;
  hitPass?: number;
  visible?: number | boolean;
  zIndex?: number;
  value?: number;
}

// Declarative JSX Intrinsic & Control-Flow Types (lowered by QuickJS-Oxide Perceus-UI compiler)
export interface PerceusBaseProps {
  x?: number;
  left?: number;
  y?: number;
  top?: number;
  right?: number;
  bottom?: number;
  w?: number;
  width?: number;
  h?: number;
  height?: number;
  opacity?: number;
  scale?: number;
  scaleX?: number;
  scaleY?: number;
  translateX?: number;
  translateY?: number;
  rotation?: number;
  rotate?: number;
  originX?: number;
  originY?: number;
  bg?: number | string;
  bgColor?: number | string;
  backgroundColor?: number | string;
  color?: number | string;
  fgColor?: number | string;
  textColor?: number | string;
  borderColor?: number | string;
  borderWidth?: number;
  borderRadius?: number;
  radius?: number;
  fontSlot?: number;
  textAlign?: number;
  overflow?: number;
  contain?: number;
  display?: number;
  hitPass?: number;
  visible?: number | boolean;
  zIndex?: number;
  value?: number;
  style?: number | PerceusStyleObject;
  class?: string;
  className?: string;
  /** Explicit logical hit/gesture region (`{ x, y, w, h }`) for sliders/lists on hosts without `layoutOf`. */
  hitRect?: BoxRect;
  onPress?: TxBound<[]> | (() => unknown);
  onLongPress?: TxBound<[]> | (() => void);
  onSwipe?: TxBound<[SwipeDir, GestureEvent]> | ((dir: SwipeDir, ev: GestureEvent) => void);
  onPan?: TxBound<[GestureEvent]> | ((ev: GestureEvent) => void);
  onPanStart?: TxBound<[GestureEvent]> | ((ev: GestureEvent) => void);
  onPanMove?: TxBound<[GestureEvent]> | ((ev: GestureEvent) => void);
  onPanEnd?: TxBound<[GestureEvent]> | ((ev: GestureEvent) => void);
  children?: unknown;
}

export interface PerceusTextProps extends PerceusBaseProps {
  text?: string;
}

export interface PerceusImageProps extends PerceusBaseProps {
  src?: string;
  handle?: number;
}

export interface ShowProps {
  when: boolean;
  fallback?: unknown;
  keepAlive?: boolean;
  children?: unknown;
}

export interface SwitchProps {
  keepAlive?: boolean;
  children?: unknown;
}

export interface MatchProps {
  when?: boolean;
  keepAlive?: boolean;
  children?: unknown;
}

export interface ForProps<T> {
  each: readonly T[] | Focus<readonly T[]>;
  key: (item: T, index: number) => number;
  maxRows?: number;
  poolNodes?: boolean;
  children: (item: Focus<T>, index: number) => unknown;
}

export interface IndexProps<T> {
  each: ArrayLike<T> | Focus<ArrayLike<T>>;
  maxRows?: number;
  poolNodes?: boolean;
  children: (item: Focus<T>, index: number) => unknown;
}

export interface SlotProps {
  name?: string;
}

export type PerceusElement = unknown;

/**
 * Tier-2 component-local transient state slot (`[read, write]`).
 * Lowered by the Perceus-UI compiler to zero-allocation `readTransient` / `writeTransient`
 * calls indexed by the component instance slot bank.
 */
export function useTransient<T>(init: T): [() => T, (next: T) => void] {
  let value: T = init;
  return [
    () => value,
    (next: T) => {
      value = next;
    },
  ];
}

export function View(_props: PerceusBaseProps): PerceusElement { return undefined; }
export function Text(_props: PerceusTextProps): PerceusElement { return undefined; }
export function Image(_props: PerceusImageProps): PerceusElement { return undefined; }
export function Show(_props: ShowProps): PerceusElement { return undefined; }
export function Switch(_props: SwitchProps): PerceusElement { return undefined; }
export function Match(_props: MatchProps): PerceusElement { return undefined; }
export function For<T>(_props: ForProps<T>): PerceusElement { return undefined; }
export function Index<T>(_props: IndexProps<T>): PerceusElement { return undefined; }
export function Slot(_props: SlotProps): PerceusElement { return undefined; }
