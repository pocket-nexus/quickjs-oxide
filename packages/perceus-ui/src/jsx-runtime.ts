/**
 * Self-contained JSX runtime and JSX namespace for Perceus-UI v1.
 *
 * Requires zero `@types/react` dependency. Under `qjsc ui`, JSX is lowered at
 * compile time to flat `__pui_*` host calls; in Standalone / Reference TS
 * execution mode (`bun test`), `jsx` / `jsxs` construct lightweight descriptors
 * consumed by the kernel's reference reconciler.
 */

import type { PuiElement, PuiNode } from "./types";

export const Fragment = "__pui_fragment";

export function jsx<P>(
  type: (props: P) => PuiNode,
  props: P,
  key?: number | string,
): PuiElement;
export function jsx(
  type: string,
  props: Record<string, unknown> | null,
  key?: number | string,
): PuiElement;
export function jsx(
  type: string | ((props: any) => PuiNode),
  props: any,
  key?: any,
): PuiElement {
  // Note: TypeScript/Bun's `react-jsx` transform extracts JSX `key={...}` (such as
  // `<For each={...} key={(it) => it.id}>`) into the 3rd parameter of `jsx(type, props, key)`.
  // Preserve `props.key` when `key` is provided so `<For>` receives its key selector!
  const resolvedProps =
    key !== undefined ? { ...(props ?? {}), key } : (props ?? {});
  return {
    __puiElement: true,
    type,
    props: resolvedProps,
    key: typeof key === "number" || typeof key === "string" ? key : null,
  };
}

export const jsxs = jsx;
export const jsxDEV = jsx;

export namespace JSX {
  export type Element = PuiElement;
  export type ElementType = (props: any) => PuiNode;

  export interface ElementChildrenAttribute {
    children: {};
  }

  /**
   * Kept free of `key?: number | string` so `<For key={(it) => it.id}>` uses
   * `ForProps<T>["key"]` without intersecting against React's `key` attribute.
   */
  export interface IntrinsicAttributes {}

  /**
   * Intentionally empty: Perceus-UI uses typed PascalCase built-in primitives
   * (`View`, `Text`, `Image`, `TextInput`, `Scroll`, `Sprite`, `Surface`)
   * imported from `"perceus-ui"`, so lowercase HTML tags are rejected by `tsc`.
   */
  export interface IntrinsicElements {}
}
