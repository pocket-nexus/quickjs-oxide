# Perceus-UI diagnostics manual

Every diagnostic of [Programming model](programming-model.md) has a stable code (`PUI` followed by three digits). Diagnostics report the file, 1-based line and column range in the original `.ts` or `.tsx` source, one sentence explaining why the construct violates a Perceus-UI invariant, and a concrete replacement. Run `qjsc ui check --json <entry.tsx>` for machine-readable output with text edits.

Every diagnostic is one of three kinds ([Design 5.3](design.md#53-errors-findings-and-notes)), and each entry below states its kind:

- an **error**: the construct has no meaning, and every build fails;
- a **finding**: the program is correct and runs, and this place costs speed. A permissive build (the default of `check`, `dev` and `test`) lists it; a strict build (the default of `build` and `pack`) fails;
- a **note**: the program runs, and something will behave in a way its author may not expect. Never an error.

Under a finding, **Rejected** shows what a strict build rejects. The same code is correct and runs in a permissive build, with the cost the entry describes. Ordinary JavaScript is not restricted: none of the entries below forbids a computation.

---

## Model types and ownership (`PUI1xx`)

### `PUI101` — Optional field in a model interface

- **Kind:** finding. Listed by a permissive build; a strict build fails.
- **Cause:** `PackedStruct` (`0xFFFF`) requires fixed slot presence; optional `?` properties fall back to ordinary dictionary objects and lose fixed-offset slot reuse.
- **Rejected:**
  ```ts
  interface User { name: string; bio?: string }
  ```
- **Write instead:**
  ```ts
  interface User { name: string; bio: string | null }
  ```

### `PUI102` — Interface exceeds 64 fields

- **Kind:** finding. Listed by a permissive build; a strict build fails.
- **Cause:** A `PackedStruct` layout encodes field masks in a 64-bit word and holds at most 64 fields.
- **Rejected:** An `interface` with 65 or more fields.
- **Write instead:** Group related fields into nested `interface` sub-slices (for example `audio: AudioSettings`, `display: DisplaySettings`).

### `PUI103` — A value that is not plain data, outside a `Shared<T>`

- **Kind:** finding. Listed by a permissive build; a strict build fails.
- **Cause:** `class` instances, functions, `Map`, `Set`, `Date`, `RegExp`, `any` and `unknown` have no packed layout. A field that holds one is an ordinary object in the middle of the linear tree.
- **Rejected:**
  ```ts
  interface Model { lookup: Map<string, number>; createdAt: Date }
  ```
- **Write instead:** Say that the field is ordinary data, `lookup: Shared<Map<string, number>>`, or make it plain data:
  ```ts
  interface Entry { key: string; value: number }
  interface Model { lookup: Entry[]; createdAtMs: number }
  ```

### `PUI104` — Index signature or mapped type in the linear tree

- **Kind:** finding. Listed by a permissive build; a strict build fails.
- **Cause:** The compiler fixes field offsets before execution; a type with an open set of keys has no packed layout, so its values are ordinary objects and every update of them copies. (`any` and `unknown` are `PUI103`.)
- **Rejected:**
  ```ts
  interface Model { meta: Record<string, string> }
  ```
- **Write instead:** Declare an explicit `interface` or discriminated union for the known fields, or say that the field is ordinary data: `meta: Shared<Record<string, string>>`.

### `PUI105` — Tuple type in the model

- **Kind:** finding. Listed by a permissive build; a strict build fails.
- **Cause:** Fixed-length heterogeneous arrays cannot pack into typed `PackedStruct` slots without inflating to untyped `Value` arrays.
- **Rejected:**
  ```ts
  interface Model { point: [number, number] }
  ```
- **Write instead:**
  ```ts
  interface Point { x: number; y: number }
  interface Model { point: Point }
  ```
  A tuple is allowed inside a `Shared<T>` field.

### `PUI107` — Typed array inside the linear model tree

- **Kind:** finding. Listed by a permissive build; a strict build fails.
- **Cause:** `Float32Array`, `Int32Array`, and `Uint8Array` views share backing `ArrayBuffer` objects that sit outside `PackedStruct` tree reuse.
- **Rejected:**
  ```ts
  interface AudioModel { bins: Float32Array; peak: number }
  ```
- **Write instead:** Declare a top-level numeric workspace with `buffer(...)`:
  ```ts
  export const bins = buffer(Float32Array, 64);
  interface AudioModel { peak: number }
  ```

### `PUI110` — A value in the linear tree is in two places, or is not known to be new

- **Kind:** finding. Listed by a permissive build; a strict build fails.
- **Cause:** Invariant I1 requires every struct and array in the linear tree to have a single parent (`rc == 1`). Assigning the same non-scalar reference twice, or storing a value that may have another owner (the result of an ordinary function), saturates its reference count and disables in-place reuse for it.
- **Rejected:**
  ```ts
  const save = tx((m: Draft<Model>) => {
    const item = { id: 1, title: "a", done: false };
    m.primary = item;
    m.backup = item;
  });
  ```
- **Write instead:** Construct a distinct literal or call `clone(item)` explicitly; copy the result of an ordinary function in with `pack<T>(value)`:
  ```ts
  const save = tx((m: Draft<Model>) => {
    const item = { id: 1, title: "a", done: false };
    m.primary = item;
    m.backup = clone(item);
  });
  ```

### `PUI111` — An object of the linear tree handed to ordinary code

- **Kind:** finding. Listed by a permissive build; a strict build fails.
- **Cause:** A function the compiler has no summary of — one from a package, for instance — is taken to keep every argument. A linear object passed to it gains a second referrer and stops being updated in place.
- **Rejected:**
  ```tsx
  const hits = fuzzy(m.contacts, ui.query);   // m.contacts is a linear Contact[]
  ```
- **Write instead:** Pass scalars and strings; or declare the data as an island, `contacts: Shared<Contact[]>`, which any code may read and keep; or pass a copy that is made again only when the slice changes:
  ```tsx
  const names = share(m.contacts);
  const hits = fuzzy(names, ui.query);
  ```

### `PUI120` — Layout-destroying reflection or serialization on the model

- **Kind:** finding. Listed by a permissive build; a strict build fails.
- **Cause:** `JSON.stringify`, `Object.keys`, `Object.entries`, `for...in`, `delete`, `Object.freeze`, and `Proxy` inflate a `PackedStruct` into a heap dictionary and mark it shared permanently. On a `Shared<T>` island these are ordinary calls with no finding.
- **Rejected:**
  ```ts
  const persist = tx((m: Draft<Model>, fx: Fx) => {
    fx.send(Kv.put("state", JSON.stringify(m)));
  });
  ```
- **Write instead:** Use the generated borrowing codec `encode(...)`:
  ```ts
  const persist = tx((m: Draft<Model>, fx: Fx) => {
    fx.send(Kv.put("state", encode(m)));
  });
  ```

### `PUI130` — A value that cannot be saved

- **Kind:** note. Never an error.
- **Cause:** A function, a class instance or another value that has no encoding sits in the model, in the linear tree or inside a `Shared<T>`. The model's codec skips it.
- **Effect:** After a hot reload, an update that keeps state, a restore or a recovery from a failed transaction, the field has the value `init` gives it.
- **If it should survive:** Keep plain data in the model and rebuild the object from it.

---

## Transactions (`PUI2xx`)

### `PUI210` — `try`, `catch`, or `finally` inside a transaction body

- **Kind:** finding. Listed by a permissive build; a strict build fails.
- **Cause:** Exception handlers holding live parameter 0 prevent Perceus in-place reuse.
- **Rejected:** Wrapping draft writes in `try { ... } catch { ... }`.
- **Write instead:** Validate preconditions explicitly with `if` checks before mutating the draft, or handle fallible external work via request ports (`Result<T, E>`).

### `PUI211` — `async`, `await`, or generator syntax in a transaction

- **Kind:** error. Every build fails.
- **Cause:** Transactions execute synchronously within the `step` turn of a single frame; suspended frames would hold references to the linear model across ticks.
- **Rejected:**
  ```ts
  const fetchItems = tx(async (m: Draft<Model>) => { /* ... */ });
  ```
- **Write instead:** Emit a request command on a port and handle the settled `Result` in a second transaction:
  ```ts
  const startFetch = tx((m: Draft<Model>, fx: Fx) => {
    m.status = "loading";
    fx.request(Api.list(), (res) => finishFetch(m, res));
  });
  ```

### `PUI212` — A closure captures the draft

- **Kind:** finding. Listed by a permissive build; a strict build fails.
- **Cause:** A closure that captures `d`, or a draft stored in a variable that is not a cursor, is an alias to the linear root that the planner cannot follow. The code is correct as long as the draft is used only while its transaction runs, and a permissive build runs the transaction on a copy; a draft used later is `PUI215`.
- **Rejected:**
  ```ts
  const bad = tx((m: Draft<Model>) => {
    const fn = () => { m.count += 1; };
    fn();
  });
  ```
- **Write instead:** Mutate the draft directly or compose another top-level `tx`:
  ```ts
  const good = tx((m: Draft<Model>) => {
    m.count += 1;
  });
  ```

### `PUI213` — Standard native method called on a draft

- **Kind:** finding. Listed by a permissive build; a strict build fails.
- **Cause:** Native methods such as `Array.prototype.map`, `filter`, or `sort` pass the model object into the generic native call boundary, saturating its reference count. The method keeps its standard meaning; the compiler does not rewrite it.
- **Rejected:**
  ```ts
  const keepDone = tx((m: Draft<Model>) => {
    m.items = m.items.filter((it) => it.done);
  });
  ```
- **Write instead:** Use `Draft<T[]>` linear array operations:
  ```ts
  const keepDone = tx((m: Draft<Model>) => {
    m.items.removeWhere((it) => !it.done);
  });
  ```

### `PUI215` — A draft used after its transaction has ended

- **Kind:** error. Every build fails.
- **Cause:** The model changes in transactions (I3). Once a transaction has ended the model is back with the host, and a draft that was returned, stored outside the body, or captured by a callback that runs later has nothing to write to.
- **Rejected:**
  ```ts
  const later = tx((m: Draft<Model>, fx: Fx) => {
    fx.run(() => { m.count += 1; });   // runs after the transaction has committed
  });
  ```
- **Write instead:** Dispatch a second transaction from the callback (`fx.request(Api.load(), (r) => loaded(m, r))`).
- **At run time:** Where the escape is not evident in the source, the late use throws.

---

## Views and local state (`PUI3xx`)

### `PUI301` — A view reads state the framework does not track

- **Kind:** note. Never an error.
- **Cause:** The interface is evaluated again when the model, a numeric workspace or a local transient it reads has been written. Nothing else is watched. A view that reads a module-level variable, the clock, or something inside a package is evaluated with whatever value is there at the time, and not again when that value changes.
- **Noted:**
  ```tsx
  let unread = 0;                                   // changed by a callback somewhere
  function Badge() { return <Text>{`${unread}`}</Text>; }
  ```
- **If the interface should follow it:** Keep the value in the model and change it with a transaction; for a package that changes by itself, connect it with `sub.listen((notify) => source.subscribe(notify), () => sync(m, source.value))`.

### `PUI310` — Standard array method on an array of the linear tree in a view

- **Kind:** finding. Listed by a permissive build; a strict build fails.
- **Cause:** A standard array method is the builtin, and the compiler never rewrites it. It receives the array through the native call boundary, which marks the array shared; `map`, `filter`, `slice`, `concat` and `[...a]` also allocate a new array whose elements point into the model, giving every element two referrers. This covers the reading methods too: `some`, `every`, `find`, `findIndex`, `includes`, `indexOf`, `reduce`.
- **Rejected:**
  ```tsx
  <View>{m.items.filter((it) => !it.done).map((it) => <Row item={it} />)}</View>
  ```
- **Write instead:** Use the function of the same name from `perceus-ui` (`some(m.items, p)`, `find(m.items, p)`, `reduce(m.items, f, 0)`), which is compiled to a loop that only borrows; for lists, `<For>` with `where` / `order`, or `select(...)` / `count(...)`:
  ```tsx
  <For each={m.items} key={(it) => it.id} where={(it) => !it.done}>
    {(it) => <Row item={it} />}
  </For>
  ```

### `PUI311` — A write through a `Focus` in a view body

- **Kind:** error. Every build fails.
- **Cause:** The model changes in transactions. While a view is being evaluated the model is lent read-only, so an assignment through a `Focus`, or a method that mutates in place (`sort()`, `reverse()`, `push()`, `splice()`), has nothing it could do.
- **Rejected:** `m.items.sort((a, b) => a.rank - b.rank)` in a view. (A copy first, `m.items.slice().sort(…)`, is not a write; it is `PUI310`.)
- **Write instead:**
  ```tsx
  <For each={m.items} key={(it) => it.id} order={(a, b) => a.rank - b.rank}>
    {(it) => <Row item={it} />}
  </For>
  ```

### `PUI312` — Model reference stored in local transient state or captured by a closure

- **Kind:** finding. Listed by a permissive build; a strict build fails (and impossible runtime `Focus` escapes inside hoisted event closures fail every build).
- **Cause:** No reference into the linear tree outlives the borrowing `view` call (`pre()` holds no `Model` reference when event closures fire). Inside an event handler closure, the compiler automatically hoists any pure, total scalar or string expression over `Focus<T>` that does not depend on the event parameter (such as `m.items.length`, `m.tab === "list"`, `count(m.items, ...)`, or a pure total scalar helper) and evaluates it during `view()`. Non-total expressions (`m.items[0].id`, nullable `m.sel.id` behind a runtime `if`), storing a non-scalar `Focus` slice in a handler variable or `local(...)`, or reading `Focus` after `await` cannot be safely hoisted and trigger `PUI312`.
- **Rejected:**
  ```tsx
  const ui = local({ selectedItem: null }); // storing m.items[0]
  <View onPress={() => { if (m.items.length > 0) pick(m, m.items[0].id); }} />
  ```
- **Write instead:** Store scalar IDs in `local({ selectedId: -1 })`, and compute guarded scalar values in the component body before JSX:
  ```tsx
  const firstId = m.items.length > 0 ? m.items[0].id : -1;
  <View onPress={() => { if (firstId >= 0) pick(m, firstId); }} />
  ```

### `PUI330` — An interface built as values

- **Kind:** error. Every build fails.
- **Cause:** JSX is compiled to code that creates and patches nodes; no renderer of element objects exists at run time. An element is therefore not a value that ordinary code can build, collect and return.
- **Rejected:**
  ```tsx
  <View>{m.items.map((it) => <Row item={it} />)}</View>
  ```
  and likewise elements pushed into an array, kept in a variable for later, or a component called as a function.
- **Write instead:** The diagnostic carries this rewrite when the form is a `map` with a JSX callback:
  ```tsx
  <View><For each={m.items} key={(it) => it.id}>{(it) => <Row item={it} />}</For></View>
  ```
  Conditions are `<Show>`, `<Switch>`, a ternary or `&&`. What goes inside the braces of a binding is unrestricted JavaScript.

---

## Views and dispatch (`PUI4xx`)

### `PUI402` — Transaction dispatched directly in a view body

- **Kind:** error. Every build fails.
- **Cause:** Calling a transaction during view rendering would queue messages every time the view is evaluated, which has no sensible meaning.
- **Rejected:**
  ```tsx
  function Counter(m: Focus<Model>) {
    increment(m);
    return <Text>{`${m.count}`}</Text>;
  }
  ```
- **Write instead:** Bind the dispatch inside an event handler arrow:
  ```tsx
  <View onPress={() => increment(m)}><Text>{`${m.count}`}</Text></View>
  ```

### `PUI403` — Handler prop called directly in a view body

- **Kind:** error. Every build fails.
- **Cause:** Handler props (`onRemove: () => void`) represent user or gesture actions and may only be passed to event attributes, forwarded to child components, or invoked inside another event handler.
- **Rejected:** Calling `props.onRemove()` at the top level of `Row`.
- **Write instead:** `<View onPress={props.onRemove}>` or `<View onPress={() => props.onRemove()}>`.

---

## Styles (`PUI5xx`)

### `PUI501` — Unsupported style variant

- **Kind:** error. Every build fails.
- **Cause:** PocketJS switches `focus:` and `active:` natively on the retained scene node; browser-only or responsive prefixes (`hover:`, `md:`, `dark:`) have no device meaning.
- **Rejected:** `<View class="bg-slate-800 hover:bg-slate-700" />`
- **Write instead:** `<View class="bg-slate-800 focus:bg-slate-700 active:bg-slate-600" />`

### `PUI502` — Conditional class expression exceeds 256 style combinations

- **Kind:** finding. Listed by a permissive build; a strict build fails.
- **Cause:** Conditional `class` expressions are enumerated at compile time into pre-baked `DCST` style IDs so zero strings are parsed at run time. A permissive build resolves the class names as the program runs.
- **Rejected:** Chaining 9+ independent boolean ternaries into a single `class={...}` (512+ combinations).
- **Write instead:** Keep discrete structural classes in `class` and move continuous or high-cardinality numeric properties (`opacity`, `translateX`, `backgroundColor`) to `style={{ ... }}`.

### `PUI503` — Unknown Tailwind utility class

- **Kind:** error. Every build fails.
- **Cause:** A class name the host does not know has no style to stand for.
- **Rejected:** `<View class="flex itms-center p-4" />`
- **Write instead:** Apply the suggested utility name printed in the diagnostic (`items-center`), or use bracketed arbitrary pixel/hex syntax (`w-[120px]`, `bg-[#112233]`).

---

## Effects and subscriptions (`PUI6xx`)

### `PUI610` — Subscriptions in a loop told apart by position

- **Kind:** note. Never an error.
- **Cause:** A subscription's identity is its call site. Several declared from one call site in a loop are told apart by their position in the loop unless each has a `{ key }`, so reordering the list restarts them.
- **Noted:**
  ```ts
  for (let i = 0; i < m.timers.length; i++) {
    sub.every(m.timers[i].ms, (now) => fire(m.timers[i], now));
  }
  ```
- **To keep each one across a reorder:**
  ```ts
  for (let i = 0; i < m.timers.length; i++) {
    const t = m.timers[i];
    sub.every(t.ms, (now) => fire(t, now), { key: t.id });
  }
  ```

### `PUI620` — Undeclared host capability

- **Kind:** error. Every build fails.
- **Cause:** The application uses a port or restricted element (`Sprite`, `Surface`) whose capability name is not declared in the target host profile or application manifest.
- **Rejected:** Using `port("m5.nfc", ...)` against a host manifest that does not provide `m5.nfc`.
- **Write instead:** Add the capability to `capabilities.requires` in the manifest or guard the target behind a profile that provides it.

---

## Modules (`PUI7xx`)

### `PUI705` — Application lifecycle hook (`subscriptions` or `migrate`) not wired into `defineApp`

- **Kind:** finding. Listed by a permissive build; a strict build fails.
- **Cause:** An application module exports (or defines alongside `defineApp`) a `subscriptions` or `migrate` function, yet `defineApp({ ... })` omits it and nothing calls it. Timers, frame loops, and hardware button listeners declared in an unwired `subscriptions` function would otherwise silently never execute.
- **Rejected:**
  ```ts
  // src/App.tsx exports `subscriptions`, while src/main.tsx omits it:
  import { App, init } from "./App";
  export default defineApp({ init, view: App });
  ```
- **Write instead:**
  ```ts
  import { App, init, subscriptions } from "./App";
  export default defineApp({ init, view: App, subscriptions });
  ```

### `PUI710` — An import that cannot be resolved

- **Kind:** error. Every build fails.
- **Cause:** The specifier names no file and no package in `node_modules`, or the package's `exports` do not offer the requested path. Cyclic imports are not an error; they have their standard meaning.
- **Rejected:** `import { x } from "not-installed";`
- **Write instead:** Install the package, or correct the path.

### `PUI720` — `import()` with a specifier that is not a literal

- **Kind:** error. Every build fails.
- **Cause:** An application is compiled as a whole and the device has no compiler or module loader. `import("./settings")` with a literal specifier is compiled into the application and resolves at once; a computed specifier names nothing the compiler could include.
- **Rejected:** `const page = await import("./pages/" + name);`
- **Write instead:** Import each module statically and choose among them with ordinary code.

### `PUI730` — A global the device does not provide

- **Kind:** note. Never an error.
- **Cause:** A module, usually in a package, refers to a global that neither the engine, the kernel nor the target's host profile provides (`document`, `process`, `Buffer`, `fetch` on a host without it), or calls `eval` or the `Function` constructor, which throw on a device without a compiler.
- **Effect:** The reference fails when it is reached. Many packages only test for such a global and carry on without it.
- **If the code path is needed:** Use a package that does not depend on it, or a target whose host provides it.

---

## Ownership and budgets (`PUI8xx`)

### `PUI801` — Perceus ownership declaration could not be granted

- **Kind:** finding. Listed by a permissive build; a strict build fails.
- **Cause:** A generated `step` / transaction function failed to qualify for `tree=true` unique in-place reuse, or a `view` / `encode` / `subscriptions` function failed to qualify for a read-only tree borrow (`tree=true`).
- **Rejected:** Any form the planner cannot keep in place that no earlier rule caught. `PUI801` is the net under the other findings, which name most causes more precisely (`PUI110`, `PUI111`, `PUI213`, `PUI310`).
- **Write instead:** Follow the planner reason and source position attached to `PUI801` so model slices are only read field-by-field or mutated through supported draft patterns.

### `PUI802` — Generated function exceeds register or instruction budget and cannot be split

- **Kind:** finding. Listed by a permissive build; a strict build fails.
- **Cause:** A single indivisible expression or statement exceeds the 256-register window or 8,192-instruction Perceus planner limit (constraint C3).
- **Rejected:** One monolithic expression updating hundreds of fields inline.
- **Write instead:** Break the view into child components/regions or split the transaction into smaller composed sub-transactions.

### `PUI810` — Dirty-bit equivalence classes merged (note)

- **Kind:** note. Never an error.
- **Cause:** The application has more distinct read-equivalence classes than the configured dirty-bit word budget; the deepest low-fanout classes were merged into their parent path's bit.
- **Effect:** Correctness is unaffected (Invariant I7: slot comparisons still suppress redundant host calls); only a few extra scalar bindings are re-evaluated when the parent path changes.
- **Optional action:** Group related model fields that always change together into a sub-struct if the build report shows unnecessary re-evaluations.

---

## Withdrawn codes

These codes were defined by earlier versions of the design and no longer exist. Each restricted ordinary JavaScript for the sake of replay, or of a compilation scheme that has since changed ([Design D17, D20](design.md#d17-errors-findings-and-notes-a-strict-build-for-releases)).

| Code | Was | Now |
| --- | --- | --- |
| `PUI201` | a transaction not declared at module top level | allowed; `update(target, fn)` writes one in place |
| `PUI214` | an effect, the clock or a random number in a transaction | allowed |
| `PUI220`, `PUI221` | the type of a transaction argument | any value; storing an object that arrives from outside in the linear tree is `PUI110` |
| `PUI320` | a local transient that is not a scalar or a string | allowed; kept in an ordinary array |
| `PUI401` | statements a handler body could not contain | a handler body is any JavaScript |
| `PUI601` | `fx.run` in a strict build | allowed |
| `PUI701` | a module-level mutable binding | allowed; a view that reads one gets `PUI301` |
