# Perceus-UI single-file reference (LLM & code-generator guide)

Use this single document when generating, refactoring, or fixing Perceus-UI v1 applications. Pair generation with `qjsc ui check --json <entry.tsx>`: every violation returns a `PUIxxx` code, exact line/column span, and a concrete fix.

---

## 1. Core architecture & golden rules

1. **Single linear `Model` tree:** Persistent state lives in one root `interface Model` built from plain data (`number`, `boolean`, `string`, string-literal unions, nested `interface`s with `<= 64` fields, `T[]`, discriminated object unions, and `T | null`).
   - **NEVER** use optional `?` fields in model interfaces (`PUI101`) — always write `field: T | null`.
   - **NEVER** put `class`, `Map`, `Set`, `Date`, `RegExp` (`PUI103`), `any`/`unknown`/index signatures (`PUI104`), tuples (`PUI105`), or typed arrays (`PUI107`) inside `Model`.
   - **NEVER** call `JSON.stringify`, `Object.keys`, `for...in`, or `delete` on `Model` (`PUI120`) — use `encode(slice)` and `decode<T>(str)`.
   - **NEVER** assign the same non-scalar object to two model fields without `clone(x)` (`PUI110`).
2. **Zero module-level mutable bindings (`PUI701`):**
   - Application `.ts`/`.tsx` files may ONLY declare `interface`, `type`, `const` literals/frozen tables, pure functions/components, `tx(...)`, `port(...)`, `buffer(TypedArray, len)`, and `export default defineApp(...)`.
   - No `let` or `var` at module top level!
3. **Six homes for state:**
   - **Persistent state:** `Model` / `Focus<T>` / `Draft<T>`
   - **Widget-local ephemeral scalar/string state:** `const ui = local({ open: false, draft: "" })` (`PUI320` if object/array)
   - **High-rate fixed numeric arrays (FFT, IMU, particles):** `export const bins = buffer(Float32Array, 32)` (mutated in `tx`, rendered via `<Index each={bins}>`)
   - **Derived values:** `const left = count(m.items, (it) => !it.done)` inside a component body
   - **External world / hardware:** `port("cap.name", { ... })` + `.host.ts` host modules
4. **Transactions (`tx`) are the ONLY state mutations:**
   - Declared with `const` at module top level (`PUI201`):
     ```ts
     export const add = tx((m: Draft<Model>, title: string, fx: Fx) => { ... });
     ```
   - Synchronous & pure: NO `try`/`catch` (`PUI210`), NO `async`/`await` (`PUI211`), NO closures capturing draft (`PUI212`), NO `map`/`filter`/`sort` on draft arrays (`PUI213`), NO `Date.now()`/`Math.random()`/direct host calls (`PUI214`).
   - Arguments must be `number`, `boolean`, `string`, or flat scalar/string records (`PUI220`); pass nested data as `string` and call `decode<T>(raw)` inside `tx`.
   - Draft array methods (`Draft<T[]>`): `push(v)`, `pop()`, `insert(i, v)`, `removeAt(i)`, `removeWhere((it) => ...)`, `swap(i, j)`, `move(from, to)`, `clear()`, `truncate(n)`, `sortBy((it) => it.key)`, `shift()`, `unshift(v)`, `splice(...)`, `reverse()`.
5. **Views are pure read-only borrows (`Focus<T>`):**
   - Root view: `function App(m: Focus<Model>) { return <View>...</View>; }`
   - Child component: `function Row(props: { item: Focus<Todo>; onRemove: () => void }) { ... }` (single `props` object, flattened at compile time).
   - Component body order: `local(...)` declarations -> `const` derived values -> `if`/`switch` early returns or `return <JSX/>`.
   - **NEVER** call `.map()`, `.filter()`, `.slice()`, `.concat()`, `[...arr]`, `.sort()`, or `.reverse()` on `Focus<T[]>` in a view (`PUI310`, `PUI311`).
   - Allowed borrow-only array combinators in views: `a.some(p)`, `a.every(p)`, `a.includes(v)`, `a.indexOf(v)`, `a.find(p)`, `a.findIndex(p)`, `a.reduce(f, scalarInit)`, `count(a, p)`, `sum(a, f)`, `min(a, f)`, `max(a, f)`, `select(a, { where?, order? })`.
6. **Event handlers:**
   - Written as inline arrows (`onPress={() => toggle(item)}`). Hoisted at compile time; zero closures at run time.
   - Body may ONLY dispatch `tx(...)`, call handler props, assign `local` fields (`ui.open = !ui.open`), bind `const` scalars, and branch with `if`/`else` (`PUI401`). Never dispatch `tx` or call handler props in a view body (`PUI402`, `PUI403`).

---

## 2. Public API signatures

### `"perceus-ui"`
```ts
export type Focus<T>;
export type Draft<T>;
export type Slot<Args extends unknown[] = []>;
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
export function local<T extends Record<string, number | boolean | string>>(init: T): T;
export function buffer<A extends Float32ArrayConstructor | Float64ArrayConstructor | Int32ArrayConstructor | Uint8ArrayConstructor>(ctor: A, length: number): InstanceType<A>;

export function port<Spec extends Record<string, PortMember>>(capability: string, spec: Spec): Port<Spec>;
export function command<Args extends unknown[] = []>(): CommandMember<Args>;
export function request<Args extends unknown[], Res, Err = string>(): RequestMember<Args, Res, Err>;
export function stream<Event>(): StreamMember<Event>;

export function encode<T>(slice: Focus<T> | Draft<T>): string;
export function decode<T>(text: string): T;
export function clone<T>(slice: Focus<T> | Draft<T>): T;
export function nextRandom(seedHolder: { seed: number }): number;
export function cx(...parts: Array<string | false | null | undefined>): string;
export function defineTheme(theme: ThemeSpec): ThemeSpec;

// Borrow-only view combinators
export function count<T>(arr: Focus<T[]>, pred?: (item: Focus<T>) => boolean): number;
export function sum<T>(arr: Focus<T[]>, fn: (item: Focus<T>) => number): number;
export function min<T>(arr: Focus<T[]>, fn: (item: Focus<T>) => number): number;
export function max<T>(arr: Focus<T[]>, fn: (item: Focus<T>) => number): number;
export function select<T>(arr: Focus<T[]>, opts: {
  where?: (item: Focus<T>) => boolean;
  order?: (a: Focus<T>, b: Focus<T>) => number;
}): IndexView<T>;

// Built-in elements & regions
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

### `"perceus-ui/test"`
`run(tx, model, ...args)`, `mountTest(app, { ports?, viewport?, tickHz? })`, `replay(app, tape)`.

---

## 3. Styles & CLI quick reference

- **Tailwind subset:** flex (`flex`, `flex-row`, `flex-col`, `items-*`, `justify-*`, `gap-*`, `grow`, `shrink`), position (`relative`, `absolute`, `inset-*`, `top-*`..), sizing (`w-*`, `h-*`, `w-full`, `h-full`, `w-[120px]`), spacing (`p-*`, `px-*`, `py-*`, `m-*`), colors (`bg-slate-900`, `text-emerald-400`, `bg-[#112233]`, `/50` alpha), borders & radius (`border`, `rounded-lg`, `rounded-full` when `w` and `h` are pinned), typography (`text-2xs`..`text-5xl`, `font-bold`, `font-mono`, `text-center`), transitions (`transition-all`, `duration-150`), animations (`animate-pulse`, `animate-spin`), variants (`focus:*`, `active:*` ONLY — never `hover:*`, `PUI501`).
- **Dynamic numeric styles:** `style={{ translateX: m.x, translateY: m.y, opacity: ui.alpha, width: barW }}`.
- **CLI workflow:**
  ```sh
  qjsc ui check --json app.tsx            # structured diagnostics + edits
  qjsc ui build app.tsx -o dist/          # app.oxc, styles.bin, report.json
  qjsc ui test tests/                     # run pure + headless scene tests
  qjsc ui pack dist/ --pak base.pak -o app.pkb
  ```
