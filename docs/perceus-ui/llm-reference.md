# Perceus-UI single-file reference (LLM & code-generator guide)

Use this single document when generating, refactoring, or fixing Perceus-UI v1 applications. Pair generation with `qjsc ui check --strict --json <entry.tsx>`: every diagnostic returns a `PUIxxx` code, its kind, exact line/column span, and a concrete fix.

**Three kinds of diagnostic.** An *error* means the construct has no meaning. A *finding* means the code runs and costs speed; `qjsc ui build` is strict by default and refuses findings. A *note* means the code runs and may surprise. **Generate code that passes a strict build.** Ordinary JavaScript is not restricted: any npm package that needs no DOM, `async`, timers, `Date.now()`, module-level variables are all allowed.

---

## 1. Core architecture

1. **One `Model`, changed by transactions.** Persistent state lives in one root `interface Model`. The part built from plain data (`number`, `boolean`, `string`, string-literal unions, nested `interface`s with `<= 64` fields, `T[]`, discriminated object unions, `T | null`) is the *linear tree*, updated in place. A field of type `Shared<T>` holds any ordinary data that other code may read and keep.
   - For a strict build, keep these out of the linear tree or wrap them in `Shared<T>`: optional `?` fields (`PUI101`, write `T | null`), `class`/`Map`/`Set`/`Date`/`any` (`PUI103`), index signatures (`PUI104`), tuples (`PUI105`); typed arrays go in `buffer(...)` (`PUI107`).
   - Do not call `JSON.stringify`, `Object.keys`, `for...in` or `delete` on the linear tree (`PUI120`): use `encode(slice)` / `decode<T>(str)`.
   - Do not put one object in two places of the model, and copy a value that came from elsewhere into the linear tree with `pack<T>(x)` (`PUI110`).
   - Do not pass an object of the linear tree to a package or keep it in a closure, a `local` or a module variable (`PUI111`, `PUI312`): pass scalars, a `Shared<T>` value, or `share(x)`.
2. **Two facts, no bans.**
   - *The model changes in synchronous transactions.* Code that runs at another time (a handler, a timer callback, after an `await`) changes it by calling a transaction.
   - *The interface follows tracked state only*: the model, `buffer(...)` workspaces and `local(...)`. A view that reads a module-level variable or the clock is not evaluated again when it changes (`PUI301`, a note).
3. **Transactions.**
   ```ts
   export const add = tx((m: Draft<Model>, title: string, fx: Fx) => { ... });
   onPress={() => update(item, (d) => { d.done = !d.done; })}   // inline form
   ```
   - Never `async` (`PUI211`, error); never use the draft after the transaction returned (`PUI215`, error).
   - For a strict build: no `try`/`catch` (`PUI210`), no closure capturing the draft (`PUI212`), no standard `map`/`filter`/`sort` on draft arrays (`PUI213`). In a permissive build such a transaction runs on a copy.
   - Effects are allowed: host APIs, `Date.now()`, `Math.random()`, timers. `fx.send(Port.cmd(...))` defers a command until the transaction commits.
   - Arguments are any values; scalars, strings and flat records travel without allocation.
   - Draft array methods (`Draft<T[]>`): `push(v)`, `pop()`, `insert(i, v)`, `removeAt(i)`, `removeWhere((it) => ...)`, `swap(i, j)`, `move(from, to)`, `clear()`, `truncate(n)`, `sortBy((it) => it.key)`, `shift()`, `unshift(v)`, `splice(...)`, `reverse()`.
4. **Views are compiled, and elements are not values.**
   - Root view: `function App(m: Focus<Model>) { return <View>...</View>; }`. Child component: `function Row(props: { item: Focus<Todo>; onRemove: () => void }) { ... }`.
   - Component body order: `local(...)` declarations -> `const` derived values (any JavaScript value) -> `if`/`switch` early returns or `return <JSX/>`.
   - **NEVER** build the interface with ordinary code: no `items.map((it) => <Row />)`, no elements in arrays or variables, no component called as a function (`PUI330`, error). Use `<For>`, `<Index>`, `<Show>`, `<Switch>`/`<Match>`, a ternary or `&&`.
   - **NEVER** write through a `Focus` or dispatch in a view body (`PUI311`, `PUI402`, `PUI403`, errors).
   - For a strict build, do not call a standard array method on a `Focus<T[]>` of the linear tree (`PUI310`); a standard method is always the builtin and is never rewritten. Use the borrow-only functions from `perceus-ui`: `some(a, p)`, `every(a, p)`, `includes(a, v)`, `indexOf(a, v)`, `find(a, p)`, `findIndex(a, p)`, `reduce(a, f, scalarInit)`, `count(a, p)`, `sum(a, f)`, `min(a, f)`, `max(a, f)`, `select(a, { where?, order? })`. On a `Shared<T>` array or a derived array standard methods are fine.
   - Inside the braces of a binding any JavaScript is allowed, including calls into packages.
5. **Event handlers** are inline arrows (`onPress={() => toggle(item)}`), hoisted at compile time so `pre()` runs with zero live `Model` reference. The body is any JavaScript, including `async`/`await`:
   - Any pure, total scalar/string expression over `Focus<T>` that does not depend on the event parameter `e` (e.g. `m.items.length`, `m.tab === "list"`, `count(m.items, ...)`, or a pure total scalar helper) is automatically hoisted and evaluated during `view()`.
   - Non-total `Focus` reads inside a handler (`m.items[0].id`, nullable `m.sel.id`, storing a non-scalar `Focus` object/array in a handler local, or reading `Focus` after `await`) trigger `PUI312`: compute guarded scalar values in the component preamble (`const firstId = m.items.length > 0 ? m.items[0].id : -1;`) and read `firstId` inside the handler.
6. **Subscriptions** state what the application listens to in the current state: `sub.every`, `sub.after`, `sub.frame`, `sub.button`, `sub.task`, and `sub.listen(source, handler)` where `source` is a port stream or any `(notify) => unsubscribe`. Always wire `subscriptions` (and `migrate`, if defined) into `defineApp({ init, view, subscriptions })` — leaving an exported `subscriptions` function unwired triggers `PUI705`. There is no component life-cycle hook.

---

## 2. Public API signatures

### `"perceus-ui"`
```ts
export type Focus<T>;
export type Draft<T>;
export type Slot<Args extends unknown[] = []>;
export type Shared<T>;   // a shared island: deeply read-only plain data, ordinary objects
export type Json = null | number | boolean | string | Json[] | { [key: string]: Json };
export type Result<T, E = string> = { ok: true; value: T } | { ok: false; error: E };
export type AsyncData<T, E = string> =
  | { status: "idle" }
  | { status: "loading" }
  | { status: "ready"; data: T }
  | { status: "error"; error: E };

export interface GestureEvent {
  x: number; y: number;
  dx: number; dy: number;
  vx: number; vy: number;
  ratioX: number; ratioY: number;
}

export function defineApp<M>(cfg: {
  init: () => M;
  view: (m: Focus<M>) => JSX.Element;
  subscriptions?: (m: Focus<M>, sub: Sub) => void;
  onError?: (error: string, info: string) => void;
  schema?: number;
  migrate?: (oldSchema: number, raw: string) => M;
}): AppDefinition<M>;

export function tx<S, A extends unknown[]>(fn: (draft: Draft<S>, ...args: A) => void): Transaction<S, A>;
export function update<S>(target: Focus<S>, fn: (draft: Draft<S>) => void): void;   // an inline transaction, dispatched at once
export function local<T extends Record<string, unknown>>(init: T): T;   // numbers, booleans and strings live in typed slots
export function buffer<A extends Float32ArrayConstructor | Float64ArrayConstructor | Int32ArrayConstructor | Uint8ArrayConstructor>(ctor: A, length: number): InstanceType<A>;

export function port<Spec extends Record<string, PortMember>>(capability: string, spec: Spec): Port<Spec>;
export function command<Args extends unknown[] = []>(): CommandMember<Args>;
export function request<Args extends unknown[], Res, Err = string>(): RequestMember<Args, Res, Err>;
export function stream<Event>(): StreamMember<Event>;

export function encode<T>(slice: Focus<T> | Draft<T>): string;
export function decode<T>(text: string): T;
export function clone<T>(slice: Focus<T> | Draft<T>): T;
export function share<T>(value: T | Focus<T> | Draft<T>): Shared<T>;   // adopt an ordinary value, or copy a linear slice out
export function pack<T>(value: unknown): T;                            // copy into a new, uniquely owned linear value
export function nextRandom(seedHolder: { seed: number }): number;       // optional seeded PRNG; ordinary `Math.random()` is also allowed (D20)
export function cx(...parts: Array<string | false | null | undefined>): string;
export function defineTheme(theme: ThemeSpec): ThemeSpec;

// Borrow-only array functions (a standard method such as a.some(p) is the builtin and is PUI310 on the linear tree)
export function some<T>(arr: Focus<T[]>, pred: (item: Focus<T>) => boolean): boolean;
export function every<T>(arr: Focus<T[]>, pred: (item: Focus<T>) => boolean): boolean;
export function includes<T>(arr: Focus<T[]>, value: T): boolean;
export function indexOf<T>(arr: Focus<T[]>, value: T): number;
export function find<T>(arr: Focus<T[]>, pred: (item: Focus<T>) => boolean): Focus<T> | null;
export function findIndex<T>(arr: Focus<T[]>, pred: (item: Focus<T>) => boolean): number;
export function reduce<T, A extends number | boolean | string>(arr: Focus<T[]>, fn: (acc: A, item: Focus<T>) => A, init: A): A;
export function count<T>(arr: Focus<T[]>, pred?: (item: Focus<T>) => boolean): number;
export function sum<T>(arr: Focus<T[]>, fn: (item: Focus<T>) => number): number;
export function min<T>(arr: Focus<T[]>, fn: (item: Focus<T>) => number): number;
export function max<T>(arr: Focus<T[]>, fn: (item: Focus<T>) => number): number;
export function select<T>(arr: Focus<T[]>, opts: {
  where?: (item: Focus<T>) => boolean;
  order?: (a: Focus<T>, b: Focus<T>) => number;
}): IndexView<T>;

// Built-in elements & regions (JSX Fragment `<>...</>` is also supported for multi-root child components)
export function View(props: ViewProps): JSX.Element;
export function Text(props: TextProps): JSX.Element;
export function Image(props: ImageProps): JSX.Element;
export function TextInput(props: TextInputProps): JSX.Element;
export function Scroll(props: ScrollProps): JSX.Element;
export function Show<T>(props: { when: T | boolean | null; fallback?: JSX.Element; keepAlive?: boolean; children: JSX.Element | ((val: NonNullable<T>) => JSX.Element) }): JSX.Element;
export function Switch(props: { keepAlive?: boolean; children: JSX.Element }): JSX.Element;
export function Match(props: { when: boolean; children: JSX.Element }): JSX.Element;
export function For<T>(props: { each: Focus<T[]> | IndexView<T>; key: (item: Focus<T>) => number | string; where?: (item: Focus<T>) => boolean; order?: (a: Focus<T>, b: Focus<T>) => number; children: (item: Focus<T>, index: number) => JSX.Element }): JSX.Element;
export function Index<T>(props: { each: ArrayLike<T>; children: (value: T, index: number) => JSX.Element }): JSX.Element;
export function Portal(props: { children: JSX.Element }): JSX.Element;
export function Defer(props: { fallback?: JSX.Element; children: JSX.Element }): JSX.Element;
export function ErrorBoundary(props: { fallback: JSX.Element; children: JSX.Element }): JSX.Element;
```

### `"perceus-ui/nav"`
```ts
export interface Nav<R> { stack: R[]; activeIndex: number }
export function createNav<R>(initial: R): Nav<R>;
export function push<R>(nav: Draft<Nav<R>>, route: R): void;
export function pop<R>(nav: Draft<Nav<R>>): void;
export function replace<R>(nav: Draft<Nav<R>>, route: R): void;
export function top<R>(nav: Focus<Nav<R>> | Draft<Nav<R>>): Focus<R>;
export function canPop<R>(nav: Focus<Nav<R>>): boolean;
export function Stack<R>(props: { nav: Focus<Nav<R>>; keepAlive?: number; children: Slot<[route: Focus<R>]> }): JSX.Element;
export function Tabs<K extends string>(props: { active: K; keepAlive?: boolean; children: JSX.Element }): JSX.Element;
```

### `"perceus-ui/kit"`
`Button`, `Toggle`, `Slider`, `Progress`, `ListItem`, `Card`, `Badge`, `Dialog`, `Modal`, `Toast`, `ActionBar`, `VirtualList`, `FocusScope`, `FocusGrid`, `OnScreenKeyboard`.

### `"perceus-ui/browser"`
`createBrowserDomHost`, `BrowserInputController`, `mapTailwindClass`, `abgrToCss` (DOM/Canvas2D simulator & WASM callback adapter, including `ui.setMesh`).

### `"perceus-ui/test"`
`run(tx, model, ...args)`, `mountTest(app, { ports?, viewport?, tickHz? })`.

---

## 3. Styles, best practices & CLI quick reference

- **Best practices checklist** (full guide: [best-practices.md](best-practices.md)):
  - Write ordinary TS helper modules as regular `.ts` files — do **not** use legacy `.plain.ts` suffixes (ownership lives on data via `Shared<T>`, not on filenames).
  - Narrow `Draft<Slice>` / `Draft<Item>` tx params; mutate scalar fields in place on 60 Hz ticks instead of allocating replacement sub-structs.
  - Keep 60 Hz numeric arrays in `buffer(Float32Array, N)` + `<Index>`; keep immutable trig/geometry LUTs in plain `const Float32Array` so they do not spend dirty-bit budget (`PUI810`).
  - Give every `<For>` array a monotonic `nextId` counter; do not call `pack<T>` on primitive strings/numbers.
  - Guard `sub.every` / `sub.frame` behind `if (m.running)` so idle frames sleep with `wake = -1` (0 JS instructions).
  - Always include `flex` alongside `items-center` / `justify-center` in every branch of conditional `class` strings. Static `const` theme token objects (`export const THEME = { btn: "..." } as const`) work directly in `class={THEME.btn}` and `cx(THEME.btn, cond && "...")`.
  - Group multi-element child components with `<>...</>` (`Fragment`) rather than wrapping positioned siblings in a full-screen `<View class="absolute">` container (which intercepts touch hit-testing over underlying siblings). For modal overlays, render a full-screen backdrop `<View>` immediately before the modal card (`onPress={() => closeModal(m)}` for tap-to-dismiss modals, or `onPress={() => {}}` for strict confirm/cancel-only modals to block bleed-through taps).
  - For deformed 2D textured meshes, use `ui.setMesh(nodeId, texture, buffer)` instead of hundreds of `<View>` nodes.
- **Tailwind subset:** flex (`flex`, `flex-row`, `flex-col`, `items-*`, `justify-*`, `gap-*`, `grow`, `shrink`), position (`relative`, `absolute`, `inset-*`, `top-*`..), sizing (`w-*`, `h-*`, `w-full`, `h-full`, `w-[120px]`), spacing (`p-*`, `px-*`, `py-*`, `m-*`), colors (`bg-slate-900`, `text-emerald-400`, `bg-[#112233]`, `/50` alpha), borders & radius (`border`, `rounded-lg`, `rounded-full` when `w` and `h` are pinned), typography (`text-2xs`..`text-5xl`, `font-bold`, `font-mono`, `text-center`), transitions (`transition`, `transition-all`, `transition-transform`, `transition-colors`, `transition-opacity`, `duration-150`, `ease-out`, `ease-spring`), animations (`animate-pulse`, `animate-spin`), variants (`focus:*`, `active:*` ONLY — never `hover:*`, `PUI501`).
- **Dynamic numeric styles & native transitions:** `style={{ translateX: m.x, translateY: m.y, opacity: ui.alpha, width: barW }}`. When a node's active `class` includes `transition-*` (`dur > 0`), initial mount sets properties immediately via `ui.setProp`, while subsequent patches animate smoothly on the host via `ui.animate` with 0 JS per-frame cost. During live finger drags (`onPanMove`), disable transitions conditionally (`m.dragging ? "" : "transition-transform duration-200"` or `m.dragging ? "duration-0" : "duration-200"`) so drag tracks 1:1 and release animates smoothly.
- **CLI workflow:**
  ```sh
  qjsc ui check --strict --json app.tsx   # structured diagnostics + edits; --strict makes findings errors
  qjsc ui build app.tsx -o dist/          # strict by default: app.oxc, styles.json, build-report.txt
  qjsc ui test tests/                     # run pure + headless scene tests
  ```
