/**
 * Model-resident declarative navigation for Perceus-UI v1 (`perceus-ui/nav`).
 *
 * Matches docs/perceus-ui/programming-model.md Section 12.
 * Navigation state is an ordinary linear model slice (`Nav<R>`), enabling
 * deterministic snapshots, time travel, deep links, and tape replay with zero
 * module-level state.
 */

import { jsx, jsxs } from "./jsx-runtime";
import { For, Show, Text, View } from "./kernel/runtime";
import { cx, unwrapModelValue } from "./kernel/codecs";
import type { Draft, DraftArray, Focus, PuiElement, PuiNode, Slot } from "./types";

export interface NavEntry<R> {
  key: number;
  route: R;
}

export interface Nav<R> {
  nextKey: number;
  entries: NavEntry<R>[];
}

/**
 * Create an initial navigation stack containing `initialRoute` (`init()`).
 */
export function createNav<R>(initialRoute: R): Nav<R> {
  return {
    nextKey: 2,
    entries: [{ key: 1, route: initialRoute }],
  };
}

/**
 * Push a new route onto the navigation stack inside a transaction.
 */
export function push<R>(nav: Draft<Nav<R>> | Nav<R>, route: R): void {
  const key = nav.nextKey;
  nav.nextKey = key + 1;
  (nav.entries as DraftArray<NavEntry<R>>).push({
    key,
    route: unwrapModelValue(route) as R,
  });
}

/**
 * Pop the top route if `entries.length > 1`. Never empties the stack below 1 entry.
 * Returns `true` if a route was popped.
 */
export function pop<R>(nav: Draft<Nav<R>> | Nav<R>): boolean {
  if (nav.entries.length <= 1) {
    return false;
  }
  (nav.entries as DraftArray<NavEntry<R>>).pop();
  return true;
}

/**
 * Replace the current top route in place with a new route and key.
 */
export function replace<R>(nav: Draft<Nav<R>> | Nav<R>, route: R): void {
  const key = nav.nextKey;
  nav.nextKey = key + 1;
  const idx = Math.max(0, nav.entries.length - 1);
  if (nav.entries.length === 0) {
    (nav.entries as DraftArray<NavEntry<R>>).push({
      key,
      route: unwrapModelValue(route) as R,
    });
  } else {
    (nav.entries as unknown as NavEntry<R>[])[idx] = {
      key,
      route: unwrapModelValue(route) as R,
    };
  }
}

/**
 * Clear the entire stack and set `route` as the sole root entry.
 */
export function resetTo<R>(nav: Draft<Nav<R>> | Nav<R>, route: R): void {
  const key = nav.nextKey;
  nav.nextKey = key + 1;
  const arr = nav.entries as DraftArray<NavEntry<R>>;
  if (typeof arr.clear === "function") {
    arr.clear();
  } else {
    (nav.entries as NavEntry<R>[]).length = 0;
  }
  arr.push({
    key,
    route: unwrapModelValue(route) as R,
  });
}

/**
 * Borrow the current top route (`Focus<R>`) in a view or subscription (`Section 11 & 12`).
 */
export function top<R>(nav: Focus<Nav<R>>): Focus<R>;
export function top<R>(nav: Draft<Nav<R>>): Draft<R>;
export function top<R>(nav: Nav<R>): R;
export function top<R>(nav: Focus<Nav<R>> | Draft<Nav<R>> | Nav<R>): Focus<R> | Draft<R> | R {
  const len = nav.entries.length;
  if (len === 0) {
    throw new Error("Perceus-UI nav: navigation stack is unexpectedly empty");
  }
  return nav.entries[len - 1]!.route as Focus<R>;
}

/**
 * Return `true` when `pop(nav)` can go back at least one route.
 */
export function canPop<R>(nav: Focus<Nav<R>> | Draft<Nav<R>> | Nav<R>): boolean {
  return nav.entries.length > 1;
}

/**
 * Return current stack depth (`>= 1`).
 */
export function depth<R>(nav: Focus<Nav<R>> | Draft<Nav<R>> | Nav<R>): number {
  return nav.entries.length;
}

// ---------------------------------------------------------------------------
// `<Stack>` Component (`programming-model.md` Section 12)
// ---------------------------------------------------------------------------

export interface StackProps<R> {
  readonly nav: Focus<Nav<R>>;
  readonly keepAlive?: number;
  readonly class?: string;
  readonly debugName?: string;
  readonly children: Slot<[route: Focus<R>]>;
}

/**
 * Render the top route of `nav` while preserving up to `keepAlive` recent route
 * instances detached in memory so their `local(...)` transient states survive `pop()`.
 */
export function Stack<R>(props: StackProps<R>): PuiElement {
  const len = props.nav.entries.length;
  const keepCount = Math.max(1, props.keepAlive ?? 1);
  const minKeepIdx = Math.max(0, len - keepCount);
  const topEntry = props.nav.entries[len - 1]!;
  const topKey = topEntry.key;

  return jsx(View, {
    class: props.class ?? "w-full h-full flex-col",
    debugName: props.debugName ?? "nav-stack",
    children: jsx(For<NavEntry<R>>, {
      each: props.nav.entries,
      key: (entry) => entry.key,
      where: (_entry, index) => index >= minKeepIdx,
      children: (entry) =>
        jsx(Show, {
          when: entry.key === topKey,
          keepAlive: keepCount > 1,
          children: () => props.children(entry.route),
        }),
    }),
  });
}

// ---------------------------------------------------------------------------
// `<Tabs>` Component (`programming-model.md` Section 12)
// ---------------------------------------------------------------------------

export interface TabDefinition<Id extends string = string> {
  readonly id: Id;
  readonly label: string;
  readonly badge?: string | number;
}

export interface TabsProps<Id extends string = string> {
  readonly tabs: readonly TabDefinition<Id>[];
  readonly active: Id;
  readonly onSelect: (id: Id) => void;
  readonly keepAlive?: boolean;
  readonly class?: string;
  readonly barClass?: string;
  readonly tabClass?: string;
  readonly activeTabClass?: string;
  readonly contentClass?: string;
  readonly debugName?: string;
  readonly children: Slot<[tabId: Id]>;
}

/**
 * Tab bar + branch container supporting `keepAlive` preservation across tab switches.
 */
export function Tabs<Id extends string = string>(props: TabsProps<Id>): PuiElement {
  const keepAlive = Boolean(props.keepAlive);

  const barButtons: PuiNode[] = props.tabs.map((t) => {
    const isActive = t.id === props.active;
    const labelText =
      t.badge !== undefined && t.badge !== "" ? `${t.label} (${t.badge})` : t.label;
    return jsx(
      View,
      {
        class: cx(
          props.tabClass ?? "px-3 py-2 rounded-lg items-center justify-center",
          isActive
            ? (props.activeTabClass ?? "bg-[#2563eb]")
            : "bg-[#1e293b]",
        ),
        focusable: true,
        debugName: `tab-${t.id}`,
        onPress: () => props.onSelect(t.id),
        children: jsx(Text, {
          class: isActive ? "text-sm font-bold text-white" : "text-sm text-[#94a3b8]",
          children: labelText,
        }),
      },
      t.id,
    );
  });

  const contentNode: PuiNode = keepAlive
    ? props.tabs.map((t) =>
        jsx(
          Show,
          {
            when: t.id === props.active,
            keepAlive: true,
            children: () => props.children(t.id),
          },
          `panel-${t.id}`,
        ),
      )
    : props.children(props.active);

  return jsxs(View, {
    class: props.class ?? "w-full flex-col gap-2",
    debugName: props.debugName ?? "nav-tabs",
    children: [
      jsx(View, {
        class: props.barClass ?? "flex-row gap-2",
        debugName: "tabs-bar",
        children: barButtons,
      }),
      jsx(View, {
        class: props.contentClass ?? "flex-col",
        debugName: "tabs-content",
        children: contentNode,
      }),
    ],
  });
}
