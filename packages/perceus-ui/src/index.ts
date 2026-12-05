export * from "./host";
export * from "./motion";
export * from "./action";
export * from "./effect";
export * from "./produce";
export * from "./view";
export * from "./app";
export * from "./pocket";

// Declarative JSX Intrinsic & Control-Flow Types (compiled away by `compiler/compile.mjs`)
export interface PerceusBaseProps {
  x?: number;
  y?: number;
  w?: number;
  h?: number;
  opacity?: number;
  scaleX?: number;
  scaleY?: number;
  rotation?: number;
  bgColor?: number;
  fgColor?: number;
  borderRadius?: number;
  visible?: number;
  zIndex?: number;
  value?: number;
  style?: number;
  class?: string;
  className?: string;
  onPress?:
    | number
    | [number, number]
    | [number, number, number]
    | [number, number, number, number]
    | [number, number, number, number, string]
    | (() => unknown);
  children?: unknown;
}

export interface PerceusTextProps extends PerceusBaseProps {
  text?: string;
}

export interface PerceusImageProps extends PerceusBaseProps {
  src?: string;
}

export interface ShowProps {
  when: boolean;
  keepAlive?: boolean;
  children?: unknown;
}

export interface ForProps<T> {
  each: T[];
  key: (item: T) => number;
  version?: number;
  maxRows?: number;
  poolNodes?: boolean;
  children: (item: T, index: number) => unknown;
}

export function View(_props: PerceusBaseProps): void {}
export function Text(_props: PerceusTextProps): void {}
export function Image(_props: PerceusImageProps): void {}
export function Show(_props: ShowProps): void {}
export function For<T>(_props: ForProps<T>): void {}
