# Perceus-UI single-file reference (LLM & code-generator guide)

Use this single document when generating, refactoring, or fixing Perceus-UI v1 applications. Pair generation with `qjsc ui check --strict --json <entry.tsx>`: every violation returns a `PUIxxx` code, its class, exact line/column span, and a concrete fix.

**Two classes of rule.** A rule of *meaning* is an error in every build. A rule of *speed* is a finding in a permissive build — the code runs, with its ordinary JavaScript meaning, on a slow reference backend — and an error in a strict build, which is what `qjsc ui build` makes and what a release is. **Generate code that passes a strict build.** Below, "(meaning)" marks the rules that are always errors; every other `NEVER` is a rule of speed.

---

## 1. Core architecture & golden rules

1. **Single `Model`, mostly a linear tree:** Persistent state lives in one root `interface Model` built from plain data (`number`, `boolean`, `string`, string-literal unions, nested `interface`s with `<= 64` fields, `T[]`, discriminated object unions, and `T | null`). A field of type `Shared<T>` is a shared island: ordinary immutable plain data that any code may read and keep, outside in-place update.
   - **NEVER** use optional `?` fields in model interfaces (`PUI101`) — always write `field: T | null`.
   - **NEVER** put `class`, functions, `Map`, `Set`, `Date`, `RegExp`, `any` or `unknown` in `Model`, not even inside `Shared<T>` (`PUI103`, meaning). Index signatures and mapped types (`PUI104`), tuples (`PUI105`) and optional fields are allowed only inside `Shared<T>`; typed arrays (`PUI107`) go in `buffer(...)`. For data of unknown shape use `Shared<Json>`.
   - **NEVER** call `JSON.stringify`, `Object.keys`, `for...in`, or `delete` on the linear tree (`PUI120`) — use `encode(slice)` and `decode<T>(str)`. On a `Shared<T>` value they are ordinary calls.
   - **NEVER** assign the same non-scalar object to two model fields without `clone(x)`, or store the result of an ordinary function in the linear tree without `pack<T>(x)` (`PUI110`).
   - **NEVER** pass an object of the linear tree to a function of an ordinary module (`PUI111`) — pass scalars, a `Shared<T>` value, or `share(x)`.
2. **Zero module-level mutable bindings (`PUI701`, meaning):**
   - Application `.ts`/`.tsx` files may ONLY declare `interface`, `type`, `const` literals/frozen tables, pure functions/components, `tx(...)`, `port(...)`, `buffer(TypedArray, len)`, and `export default defineApp(...)`.
   - No `let` or `var` at module top level!
3. **Seven homes for state:**
   - **Persistent state:** `Model` / `Focus<T>` / `Draft<T>`
   - **Persistent data that ordinary JavaScript reads as objects:** a `Shared<T>` field of `Model`, written with `share(value)` or through a draft path (copies)
   - **Widget-local ephemeral scalar/string state:** `const ui = local({ open: false, draft: "" })` (`PUI320` if object/array)
   - **High-rate fixed numeric arrays (FFT, IMU, particles):** `export const bins = buffer(Float32Array, 32)` (mutated in `tx`, rendered via `<Index each={bins}>`)
   - **Derived values:** `const left = count(m.items, (it) => !it.done)` inside a component body; may be any JavaScript value, including the result of an ordinary function
   - **External world / hardware:** `port("cap.name", { ... })` + `.host.ts` host modules
4. **Transactions (`tx`) are the ONLY state mutations:**
   - Declared with `const` at module top level (`PUI201`):
     ```ts
     export const add = tx((m: Draft<Model>, title: string, fx: Fx) => { ... });
     ```
   - Synchronous & pure: NO `async`/`await` (`PUI211`, meaning), NO `Date.now()`/`Math.random()`/direct host calls (`PUI214`, meaning), NO draft used after the transaction returns (`PUI215`, meaning); NO `try`/`catch` (`PUI210`), NO closures capturing the draft (`PUI212`), NO standard `map`/`filter`/`sort` on draft arrays (`PUI213`).
   - May call a function of an ordinary module (`*.plain.ts`, a package) directly with scalars, strings and shared values; store its result with `share(...)` in a `Shared<T>` field or with `pack<T>(...)` in the linear tree.
   - Arguments must be `number`, `boolean`, `string`, or flat scalar/string records (`PUI220`); pass nested data as `string` and call `decode<T>(raw)` inside `tx`. Never pass a function, a class instance or a draft (`PUI221`, meaning).
   - Draft array methods (`Draft<T[]>`): `push(v)`, `pop()`, `insert(i, v)`, `removeAt(i)`, `removeWhere((it) => ...)`, `swap(i, j)`, `move(from, to)`, `clear()`, `truncate(n)`, `sortBy((it) => it.key)`, `shift()`, `unshift(v)`, `splice(...)`, `reverse()`.
5. **Views are pure read-only borrows (`Focus<T>`):**
   - Root view: `function App(m: Focus<Model>) { return <View>...</View>; }`
   - Child component: `function Row(props: { item: Focus<Todo>; onRemove: () => void }) { ... }` (single `props` object, flattened at compile time).
   - Component body order: `local(...)` declarations -> `const` derived values -> `if`/`switch` early returns or `return <JSX/>`.
   - **NEVER** write through a `Focus`: no assignment, no `.sort()`, `.reverse()`, `.push()` on `Focus<T[]>` (`PUI311`, meaning).
   - **NEVER** call a standard array method on a `Focus<T[]>` of the linear tree in a view — `.map()`, `.filter()`, `.some()`, `.find()`, `.reduce()`, `.slice()`, `.concat()`, `[...arr]` (`PUI310`). A standard method is always the builtin; the compiler never rewrites it. On a `Shared<T>` array or a derived array standard methods are fine.
   - Borrow-only array functions, imported from `perceus-ui`: `some(a, p)`, `every(a, p)`, `includes(a, v)`, `indexOf(a, v)`, `find(a, p)`, `findIndex(a, p)`, `reduce(a, f, scalarInit)`, `count(a, p)`, `sum(a, f)`, `min(a, f)`, `max(a, f)`, `select(a, { where?, order? })`.
   - A view may call a function of an ordinary module directly; its result is a derived value. It must be pure (same arguments, same result); the test host checks this by replaying every tape.
6. **Event handlers:**
   - Written as inline arrows (`onPress={() => toggle(item)}`). Hoisted at compile time; zero closures at run time.
   - Body may ONLY dispatch `tx(...)`, call handler props, assign `local` fields (`ui.open = !ui.open`), bind `const` scalars, and branch with `if`/`else` (`PUI401`). Never dispatch `tx` or call handler props in a view body (`PUI402`, `PUI403`, both meaning).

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
export function local<T extends Record<string, number | boolean | string>>(init: T): T;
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
export function nextRandom(seedHolder: { seed: number }): number;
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
  qjsc ui check --strict --json app.tsx   # structured diagnostics + edits; --strict makes rules of speed errors
  qjsc ui build app.tsx -o dist/          # strict by default: app.oxc, styles.bin, report.json
  qjsc ui test tests/                     # run pure + headless scene tests
  qjsc ui pack dist/ --pak base.pak -o app.pkb
  ```
