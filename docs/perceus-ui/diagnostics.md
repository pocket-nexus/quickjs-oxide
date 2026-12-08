# Perceus-UI diagnostics manual

Every dialect rule of [Programming model](programming-model.md) has a stable code (`PUI` followed by three digits). Diagnostics report the file, 1-based line and column range in the original `.ts` or `.tsx` source, one sentence explaining why the construct violates a Perceus-UI invariant, and a concrete replacement. Run `qjsc ui check --json <entry.tsx>` for machine-readable output with text edits.

---

## Model types and ownership (`PUI1xx`)

### `PUI101` — Optional field in a model interface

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

- **Cause:** A `PackedStruct` layout encodes field masks in a 64-bit word and holds at most 64 fields.
- **Rejected:** An `interface` with 65 or more fields.
- **Write instead:** Group related fields into nested `interface` sub-slices (for example `audio: AudioSettings`, `display: DisplaySettings`).

### `PUI103` — Unsupported runtime class or built-in container in the model

- **Cause:** `class` instances, functions, `Map`, `Set`, `Date`, and `RegExp` are not linear `PackedStruct` trees and cannot be updated in place or encoded by generated borrowing codecs.
- **Rejected:**
  ```ts
  interface Model { lookup: Map<string, number>; createdAt: Date }
  ```
- **Write instead:**
  ```ts
  interface Entry { key: string; value: number }
  interface Model { lookup: Entry[]; createdAtMs: number }
  ```

### `PUI104` — Open or dynamic type in the model (`any`, `unknown`, index signature, mapped type)

- **Cause:** The compiler fixes field offsets and generates static codecs before execution; open types have no static layout.
- **Rejected:**
  ```ts
  interface Model { meta: Record<string, unknown>; payload: any }
  ```
- **Write instead:** Declare an explicit `interface` or discriminated union for the known fields.

### `PUI105` — Tuple type in the model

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

### `PUI107` — Typed array inside the linear model tree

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

### `PUI110` — Model object assigned to two locations (aliasing violation)

- **Cause:** Invariant I1 requires every struct and array in the model tree to have a single parent (`rc == 1`). Assigning the same non-scalar reference twice saturates its reference count and disables in-place reuse.
- **Rejected:**
  ```ts
  const save = tx((m: Draft<Model>) => {
    const item = { id: 1, title: "a", done: false };
    m.primary = item;
    m.backup = item;
  });
  ```
- **Write instead:** Construct a distinct literal or call `clone(item)` explicitly:
  ```ts
  const save = tx((m: Draft<Model>) => {
    const item = { id: 1, title: "a", done: false };
    m.primary = item;
    m.backup = clone(item);
  });
  ```

### `PUI120` — Layout-destroying reflection or serialization on the model

- **Cause:** `JSON.stringify`, `Object.keys`, `Object.entries`, `for...in`, `delete`, `Object.freeze`, and `Proxy` inflate a `PackedStruct` into a heap dictionary and mark it shared permanently.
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

---

## Transactions (`PUI2xx`)

### `PUI201` — Transaction not declared at module top level with `const`

- **Cause:** Each transaction receives a deterministic compile-time ID derived from its module path and top-level binding name for message queuing and tape replay.
- **Rejected:**
  ```ts
  function makeAdder(step: number) {
    return tx((m: Draft<Model>) => { m.count += step; });
  }
  ```
- **Write instead:** Declare the transaction at module top level and pass `step` as a message argument:
  ```ts
  export const addBy = tx((m: Draft<Model>, step: number) => { m.count += step; });
  ```

### `PUI210` — `try`, `catch`, or `finally` inside a transaction body

- **Cause:** Exception handlers holding live parameter 0 prevent Perceus in-place reuse and violate atomic/checkpoint recovery boundaries.
- **Rejected:** Wrapping draft writes in `try { ... } catch { ... }`.
- **Write instead:** Validate preconditions explicitly with `if` checks before mutating the draft, or handle fallible external work via request ports (`Result<T, E>`).

### `PUI211` — `async`, `await`, or generator syntax in a transaction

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

### `PUI212` — Draft reference or draft cursor escapes

- **Cause:** Storing `d` or `const row = d.items[i]` in an outer container, returning it, or capturing it inside a runtime closure creates an alias to the linear root.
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

### `PUI213` — Native mutating or materializing method called on a draft

- **Cause:** Native methods such as `Array.prototype.map`, `filter`, or `sort` pass the model object into the generic native call boundary, saturating its reference count.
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

### `PUI214` — Direct host effect, wall clock, or non-deterministic call in a transaction

- **Cause:** Invariants I4 and I9 require `state[n+1] = F(state[n], input[n], deliveries[n])`. Calling `Date.now()`, `Math.random()`, `console.log(m)`, or `ui.*` inside a transaction breaks deterministic replay.
- **Rejected:**
  ```ts
  const stamp = tx((m: Draft<Model>) => { m.updatedAt = Date.now(); });
  ```
- **Write instead:** Pass the virtual clock timestamp from a subscription (`sub.every(100, (now) => stamp(m, now))`), advance a deterministic seed with `nextRandom(m)`, and send device side effects through `fx.send(...)`.

### `PUI220` — Non-flat object or array passed as a transaction argument

- **Cause:** Messages live in scalar/string ring buffers and must not introduce externally shared heap objects into the model tree.
- **Rejected:**
  ```ts
  const importAll = tx((m: Draft<Model>, items: Todo[]) => { /* ... */ });
  ```
- **Write instead:** Pass scalars, strings, or flat scalar/string records; pass structured payloads as encoded text and reconstruct uniquely owned values inside the transaction with `decode<Todo[]>(raw)`:
  ```ts
  const importAll = tx((m: Draft<Model>, raw: string) => {
    const incoming = decode<Todo[]>(raw);
    for (let i = 0; i < incoming.length; i++) m.items.push(incoming[i]);
  });
  ```

---

## Views and local state (`PUI3xx`)

### `PUI301` — View or view helper is not pure

- **Cause:** Views borrow the model read-only (`Focus<T>`). Writing state, touching `fx` or ports, or calling impure globals inside a view or any function reachable from a view breaks Invariant I2.
- **Rejected:** Mutating an object or calling a host port while rendering JSX.
- **Write instead:** Compute derived scalars with pure expressions and trigger state changes from event handlers or subscriptions.

### `PUI310` — Materializing a model array in a view (`map`, `filter`, `slice`, `concat`, `[...a]`)

- **Cause:** Allocating a new JavaScript array whose elements point into the linear model gives every element two referrers and permanently disables in-place updates on those elements.
- **Rejected:**
  ```tsx
  <View>{m.items.filter((it) => !it.done).map((it) => <Row item={it} />)}</View>
  ```
- **Write instead:** Use `<For>` with `where` / `order`, or `select(...)` / `count(...)`:
  ```tsx
  <For each={m.items} key={(it) => it.id} where={(it) => !it.done}>
    {(it) => <Row item={it} />}
  </For>
  ```

### `PUI311` — In-place or copying `sort()` / `reverse()` on a model array in a view

- **Cause:** `sort()` and `reverse()` either mutate the borrowed array or materialize a shared array copy.
- **Rejected:** `m.items.slice().sort((a, b) => a.rank - b.rank)`
- **Write instead:**
  ```tsx
  <For each={m.items} key={(it) => it.id} order={(a, b) => a.rank - b.rank}>
    {(it) => <Row item={it} />}
  </For>
  ```

### `PUI312` — Model reference stored in local transient state or captured by a closure

- **Cause:** No reference to the model or any slice of it may outlive the borrowing `view` call.
- **Rejected:**
  ```tsx
  const ui = local({ selectedItem: null }); // storing m.items[0]
  ```
- **Write instead:** Store the item's scalar key or ID (`selectedId: -1`) and look it up during view evaluation with `m.items.find((it) => it.id === ui.selectedId)`.

### `PUI320` — Invalid `local(...)` transient state field type

- **Cause:** Component-local transient state lives in typed scalar/string slot banks per instance and must never hold objects or arrays.
- **Rejected:**
  ```tsx
  const ui = local({ open: false, history: [1, 2, 3] });
  ```
- **Write instead:** Keep only `number`, `boolean`, `string`, or string-literal unions in `local(...)`; move structured or persistent lists into `Model`.

---

## Event handlers (`PUI4xx`)

### `PUI401` — Unsupported statement or capture in an event handler

- **Cause:** Event handlers are hoisted to static functions with scalar/string capture slots and lens IDs; loops, `try`, `async`, or arbitrary object allocations inside a handler are not permitted.
- **Rejected:** Loops or `async` work directly inside `onPress={() => { ... }}`.
- **Write instead:** Dispatch a named `tx(...)` from the handler (`onPress={() => clearCompleted(m)}`) and place the loop inside the transaction body.

### `PUI402` — Transaction dispatched directly in a view body

- **Cause:** Calling a transaction during view rendering would queue messages on every paint and violate view purity.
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

- **Cause:** Handler props (`onRemove: () => void`) represent user or gesture actions and may only be passed to event attributes, forwarded to child components, or invoked inside another event handler.
- **Rejected:** Calling `props.onRemove()` at the top level of `Row`.
- **Write instead:** `<View onPress={props.onRemove}>` or `<View onPress={() => props.onRemove()}>`.

---

## Styles (`PUI5xx`)

### `PUI501` — Unsupported style variant

- **Cause:** PocketJS switches `focus:` and `active:` natively on the retained scene node; browser-only or responsive prefixes (`hover:`, `md:`, `dark:`) have no device meaning.
- **Rejected:** `<View class="bg-slate-800 hover:bg-slate-700" />`
- **Write instead:** `<View class="bg-slate-800 focus:bg-slate-700 active:bg-slate-600" />`

### `PUI502` — Conditional class expression exceeds 256 style combinations

- **Cause:** Conditional `class` expressions are enumerated at compile time into pre-baked `DCST` style IDs so zero strings are parsed at run time.
- **Rejected:** Chaining 9+ independent boolean ternaries into a single `class={...}` (512+ combinations).
- **Write instead:** Keep discrete structural classes in `class` and move continuous or high-cardinality numeric properties (`opacity`, `translateX`, `backgroundColor`) to `style={{ ... }}`.

### `PUI503` — Unknown Tailwind utility class

- **Cause:** Silent fallback on a mistyped class name violates Invariant I8 (no silent degradation).
- **Rejected:** `<View class="flex itms-center p-4" />`
- **Write instead:** Apply the suggested utility name printed in the diagnostic (`items-center`), or use bracketed arbitrary pixel/hex syntax (`w-[120px]`, `bg-[#112233]`).

---

## Effects and subscriptions (`PUI6xx`)

### `PUI601` — `fx.run(...)` used in strict mode

- **Cause:** An arbitrary closure effect cannot be serialized into a tape, inspected, or suppressed during deterministic replay.
- **Rejected:** `fx.run(() => customSideEffect())` under `--strict` (and in acceptance builds).
- **Write instead:** Declare a typed `port("domain.cap", { op: command<[...]>() })` and emit command data via `fx.send(MyPort.op(...))`.

### `PUI610` — Subscription declared inside a loop without `{ key }`

- **Cause:** Subscriptions are reconciled by their static call-site ID; multiple dynamic subscriptions from the same call site collide unless disambiguated by a scalar `{ key }`.
- **Rejected:**
  ```ts
  for (let i = 0; i < m.timers.length; i++) {
    sub.every(m.timers[i].ms, (now) => fire(m.timers[i], now));
  }
  ```
- **Write instead:**
  ```ts
  for (let i = 0; i < m.timers.length; i++) {
    const t = m.timers[i];
    sub.every(t.ms, (now) => fire(t, now), { key: t.id });
  }
  ```

### `PUI620` — Undeclared host capability

- **Cause:** The application uses a port or restricted element (`Sprite`, `Surface`) whose capability name is not declared in the target host profile or application manifest.
- **Rejected:** Using `port("m5.nfc", ...)` against a host manifest that does not provide `m5.nfc`.
- **Write instead:** Add the capability to `capabilities.requires` in the manifest or guard the target behind a profile that provides it.

---

## Modules (`PUI7xx`)

### `PUI701` — Module-level mutable binding in an application module

- **Cause:** Module-level `let`, `var`, or mutable top-level containers bypass the linear model, break snapshot/replay determinism, and leak shared references (see [Prototype audit](prototype-audit.md)).
- **Rejected:**
  ```ts
  let cachedCount = 0;
  var lastTab = "home";
  ```
- **Write instead:** Move persistent state into `Model`, presentation state into `local(...)`, fixed numeric arrays into `buffer(Float32Array, N)`, or host-side state into a `.host.ts` port module.

### `PUI710` — Circular module import

- **Cause:** The linker orders modules topologically into one classic-script bytecode image with deterministic initialization order.
- **Rejected:** `a.tsx` imports `b.tsx` while `b.tsx` imports `a.tsx`.
- **Write instead:** Extract shared `interface` types, constants, or transactions into a leaf module `model.ts` imported by both.

### `PUI720` — Dynamic `import()`, `require()`, or `eval()`

- **Cause:** Device runtimes execute precompiled `.oxc` bytecode images with no on-device JavaScript parser or dynamic module loader.
- **Rejected:** `const page = await import("./settings.tsx");`
- **Write instead:** Use static `import` statements and `<Defer>` or `<Stack>` to spread mount work across frames.

---

## Ownership and budgets (`PUI8xx`)

### `PUI801` — Perceus ownership declaration could not be granted

- **Cause:** A generated `step` / transaction function failed to qualify for `tree=true` unique in-place reuse, or a `view` / `encode` / `subscriptions` function failed to qualify for a read-only tree borrow (`tree=true`).
- **Rejected:** Passing a model sub-object to an untyped external helper that retains or escapes it.
- **Write instead:** Follow the planner reason and source position attached to `PUI801` so model slices are only read field-by-field or mutated through supported draft patterns.

### `PUI802` — Generated function exceeds register or instruction budget and cannot be split

- **Cause:** A single indivisible expression or statement exceeds the 256-register window or 8,192-instruction Perceus planner limit (constraint C3).
- **Rejected:** One monolithic expression updating hundreds of fields inline.
- **Write instead:** Break the view into child components/regions or split the transaction into smaller composed sub-transactions.

### `PUI810` — Dirty-bit equivalence classes merged (warning)

- **Cause:** The application has more distinct read-equivalence classes than the configured dirty-bit word budget; the deepest low-fanout classes were merged into their parent path's bit.
- **Effect:** Correctness is unaffected (Invariant I7: slot comparisons still suppress redundant host calls); only a few extra scalar bindings are re-evaluated when the parent path changes.
- **Optional action:** Group related model fields that always change together into a sub-struct if the build report shows unnecessary re-evaluations.
