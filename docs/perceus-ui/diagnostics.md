# Perceus-UI diagnostics manual

Every dialect rule of [Programming model](programming-model.md) has a stable code (`PUI` followed by three digits). Diagnostics report the file, 1-based line and column range in the original `.ts` or `.tsx` source, one sentence explaining why the construct violates a Perceus-UI invariant, and a concrete replacement. Run `qjsc ui check --json <entry.tsx>` for machine-readable output with text edits.

Every rule belongs to one of two classes ([Design 5.3](design.md#53-two-classes-of-rule-one-switch)), and each entry below states its class:

- a **rule of meaning** is an error in every build;
- a **rule of speed** is a finding in a permissive build (the default of `check`, `dev` and `test`) and an error in a strict build (the default of `build` and `pack`).

Under a rule of speed, **Rejected** shows what a strict build rejects. The same code is correct: a permissive build runs it with its ordinary JavaScript meaning, on the reference backend, and reports what it costs.

---

## Model types and ownership (`PUI1xx`)

### `PUI101` — Optional field in a model interface

- **Class:** rule of speed. A finding in a permissive build, an error in a strict build.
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

- **Class:** rule of speed. A finding in a permissive build, an error in a strict build.
- **Cause:** A `PackedStruct` layout encodes field masks in a 64-bit word and holds at most 64 fields.
- **Rejected:** An `interface` with 65 or more fields.
- **Write instead:** Group related fields into nested `interface` sub-slices (for example `audio: AudioSettings`, `display: DisplaySettings`).

### `PUI103` — The model is not plain data

- **Class:** rule of meaning. An error in every build.
- **Cause:** `class` instances, functions, symbols, `Map`, `Set`, `Date`, `RegExp`, `any` and `unknown` cannot be encoded by generated codecs, so a model that holds one cannot be saved, restored or replayed. The rule holds inside a `Shared<T>` island as well.
- **Rejected:**
  ```ts
  interface Model { lookup: Map<string, number>; createdAt: Date }
  ```
- **Write instead:**
  ```ts
  interface Entry { key: string; value: number }
  interface Model { lookup: Entry[]; createdAtMs: number }
  ```
  For a keyed collection that ordinary code reads, `Shared<Record<string, number>>`; for data of unknown shape, `Shared<Json>`.

### `PUI104` — Index signature or mapped type in the linear tree

- **Class:** rule of speed. A finding in a permissive build, an error in a strict build.
- **Cause:** The compiler fixes field offsets before execution; a type with an open set of keys has no packed layout, so its values are ordinary objects and every update of them copies. (`any` and `unknown` are `PUI103`.)
- **Rejected:**
  ```ts
  interface Model { meta: Record<string, string> }
  ```
- **Write instead:** Declare an explicit `interface` or discriminated union for the known fields, or say that the field is ordinary data: `meta: Shared<Record<string, string>>`.

### `PUI105` — Tuple type in the model

- **Class:** rule of speed. A finding in a permissive build, an error in a strict build.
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

- **Class:** rule of speed. A finding in a permissive build, an error in a strict build.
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

- **Class:** rule of speed. A finding in a permissive build, an error in a strict build.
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

- **Class:** rule of speed. A finding in a permissive build, an error in a strict build.
- **Cause:** A function of an ordinary module (`*.plain.ts`, a package) is not analysed, so a call to it is taken to keep every argument. A linear object passed to it gains a second referrer and stops being updated in place.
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

- **Class:** rule of speed. A finding in a permissive build, an error in a strict build.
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

---

## Transactions (`PUI2xx`)

### `PUI201` — Transaction not declared at module top level with `const`

- **Class:** rule of meaning. An error in every build.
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

- **Class:** rule of speed. A finding in a permissive build, an error in a strict build.
- **Cause:** Exception handlers holding live parameter 0 prevent Perceus in-place reuse.
- **Rejected:** Wrapping draft writes in `try { ... } catch { ... }`.
- **Write instead:** Validate preconditions explicitly with `if` checks before mutating the draft, or handle fallible external work via request ports (`Result<T, E>`).

### `PUI211` — `async`, `await`, or generator syntax in a transaction

- **Class:** rule of meaning. An error in every build.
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

- **Class:** rule of speed. A finding in a permissive build, an error in a strict build.
- **Cause:** A closure that captures `d`, or a draft stored in a variable that is not a cursor, is an alias to the linear root that the planner cannot follow. The code is correct as long as the draft is used only while its transaction runs; a draft used later is `PUI215`.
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

- **Class:** rule of speed. A finding in a permissive build, an error in a strict build.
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

### `PUI214` — Direct host effect, wall clock, or non-deterministic call in a transaction

- **Class:** rule of meaning. An error in every build.
- **Cause:** Invariants I4 and I9 require `state[n+1] = F(state[n], input[n], deliveries[n])`. Calling `Date.now()`, `Math.random()`, `console.log(m)`, or `ui.*` inside a transaction breaks deterministic replay.
- **Rejected:**
  ```ts
  const stamp = tx((m: Draft<Model>) => { m.updatedAt = Date.now(); });
  ```
- **Write instead:** Pass the virtual clock timestamp from a subscription (`sub.every(100, (now) => stamp(m, now))`), advance a deterministic seed with `nextRandom(m)`, and send device side effects through `fx.send(...)`.

### `PUI215` — A draft used after its transaction has ended

- **Class:** rule of meaning. An error in every build.
- **Cause:** The model changes only inside a transaction (I3). A draft that is returned, stored outside the body, or captured by a callback that runs later would change it afterwards.
- **Rejected:**
  ```ts
  const later = tx((m: Draft<Model>, fx: Fx) => {
    fx.run(() => { m.count += 1; });   // runs after the transaction has committed
  });
  ```
- **Write instead:** Dispatch a second transaction from the callback (`fx.request(Api.load(), (r) => loaded(m, r))`).
- **At run time:** Where the escape is not evident in the source, the reference backend revokes every draft when its transaction ends and the late use throws.

### `PUI220` — Non-flat object or array passed as a transaction argument

- **Class:** rule of speed. A finding in a permissive build, an error in a strict build.
- **Cause:** Messages live in scalar/string ring buffers, and an object that arrives from outside is already shared when it enters the model tree. In a permissive build the object travels in the message as it is.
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

### `PUI221` — A transaction argument that is not plain data

- **Class:** rule of meaning. An error in every build.
- **Cause:** A message is data (I3): it is logged, serialized and replayed. A function, a class instance, a draft or a `Focus` cannot be.
- **Rejected:** `apply(m, (x) => x + 1)`, passing a callback to a transaction.
- **Write instead:** Pass the scalar the callback would compute, or a tag that the transaction body branches on.

---

## Views and local state (`PUI3xx`)

### `PUI301` — View or view helper is not pure

- **Class:** rule of meaning. An error in every build.
- **Cause:** A view is a pure function of the model. Writing state, touching `fx` or ports, or calling impure globals inside a view or any function of an application module reachable from a view breaks that. Functions of ordinary modules are not analysed; their purity is a promise, checked by replay.
- **Rejected:** Mutating an object or calling a host port while rendering JSX.
- **Write instead:** Compute derived scalars with pure expressions and trigger state changes from event handlers or subscriptions.

### `PUI310` — Standard array method on an array of the linear tree in a view

- **Class:** rule of speed. A finding in a permissive build, an error in a strict build.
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

### `PUI311` — A write through a `Focus`

- **Class:** rule of meaning. An error in every build.
- **Cause:** The model changes only inside a transaction. An assignment through a `Focus`, or a method that mutates in place (`sort()`, `reverse()`, `push()`, `splice()`), would change it from a view. On the reference backend the model is frozen and the write throws.
- **Rejected:** `m.items.sort((a, b) => a.rank - b.rank)` in a view. (A copy first, `m.items.slice().sort(…)`, is not a write; it is `PUI310`.)
- **Write instead:**
  ```tsx
  <For each={m.items} key={(it) => it.id} order={(a, b) => a.rank - b.rank}>
    {(it) => <Row item={it} />}
  </For>
  ```

### `PUI312` — Model reference stored in local transient state or captured by a closure

- **Class:** rule of speed. A finding in a permissive build, an error in a strict build.
- **Cause:** In a strict build no reference into the linear tree outlives the borrowing `view` call. A reference that does is a reference to an immutable value — out of date at worst — and makes that object shared.
- **Rejected:**
  ```tsx
  const ui = local({ selectedItem: null }); // storing m.items[0]
  ```
- **Write instead:** Store the item's scalar key or ID (`selectedId: -1`) and look it up during view evaluation with `find(m.items, (it) => it.id === ui.selectedId)`.

### `PUI320` — Invalid `local(...)` transient state field type

- **Class:** rule of speed. A finding in a permissive build, an error in a strict build.
- **Cause:** Component-local transient state lives in typed scalar/string slot banks per instance, which cannot hold objects or arrays. On the reference backend a local transient may hold any value.
- **Rejected:**
  ```tsx
  const ui = local({ open: false, history: [1, 2, 3] });
  ```
- **Write instead:** Keep only `number`, `boolean`, `string`, or string-literal unions in `local(...)`; move structured or persistent lists into `Model`.

---

## Event handlers (`PUI4xx`)

### `PUI401` — Unsupported statement or capture in an event handler

- **Class:** rule of speed. A finding in a permissive build, an error in a strict build.
- **Cause:** Event handlers are hoisted to static functions with scalar/string capture slots and lens IDs; a handler with loops, `try`, `async`, or arbitrary object allocations cannot be hoisted. In a permissive build it is an ordinary closure.
- **Rejected:** Loops or `async` work directly inside `onPress={() => { ... }}`.
- **Write instead:** Dispatch a named `tx(...)` from the handler (`onPress={() => clearCompleted(m)}`) and place the loop inside the transaction body.

### `PUI402` — Transaction dispatched directly in a view body

- **Class:** rule of meaning. An error in every build.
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

- **Class:** rule of meaning. An error in every build.
- **Cause:** Handler props (`onRemove: () => void`) represent user or gesture actions and may only be passed to event attributes, forwarded to child components, or invoked inside another event handler.
- **Rejected:** Calling `props.onRemove()` at the top level of `Row`.
- **Write instead:** `<View onPress={props.onRemove}>` or `<View onPress={() => props.onRemove()}>`.

---

## Styles (`PUI5xx`)

### `PUI501` — Unsupported style variant

- **Class:** rule of meaning. An error in every build.
- **Cause:** PocketJS switches `focus:` and `active:` natively on the retained scene node; browser-only or responsive prefixes (`hover:`, `md:`, `dark:`) have no device meaning.
- **Rejected:** `<View class="bg-slate-800 hover:bg-slate-700" />`
- **Write instead:** `<View class="bg-slate-800 focus:bg-slate-700 active:bg-slate-600" />`

### `PUI502` — Conditional class expression exceeds 256 style combinations

- **Class:** rule of speed. A finding in a permissive build, an error in a strict build.
- **Cause:** Conditional `class` expressions are enumerated at compile time into pre-baked `DCST` style IDs so zero strings are parsed at run time. The reference backend resolves class strings as the program runs, so the limit does not apply there.
- **Rejected:** Chaining 9+ independent boolean ternaries into a single `class={...}` (512+ combinations).
- **Write instead:** Keep discrete structural classes in `class` and move continuous or high-cardinality numeric properties (`opacity`, `translateX`, `backgroundColor`) to `style={{ ... }}`.

### `PUI503` — Unknown Tailwind utility class

- **Class:** rule of meaning. An error in every build.
- **Cause:** Silent fallback on a mistyped class name violates Invariant I8 (no silent degradation).
- **Rejected:** `<View class="flex itms-center p-4" />`
- **Write instead:** Apply the suggested utility name printed in the diagnostic (`items-center`), or use bracketed arbitrary pixel/hex syntax (`w-[120px]`, `bg-[#112233]`).

---

## Effects and subscriptions (`PUI6xx`)

### `PUI601` — `fx.run(...)`

- **Class:** rule of speed. A finding in a permissive build, an error in a strict build.
- **Cause:** An arbitrary closure effect cannot be serialized into a tape, inspected, or suppressed during deterministic replay.
- **Rejected:** `fx.run(() => customSideEffect())` in a strict build. Its class is "speed" by the way it is handled, a finding that a strict build turns into an error; what it costs is the replay of that one effect.
- **Write instead:** Declare a typed `port("domain.cap", { op: command<[...]>() })` and emit command data via `fx.send(MyPort.op(...))`.

### `PUI610` — Subscription declared inside a loop without `{ key }`

- **Class:** rule of meaning. An error in every build.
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

- **Class:** rule of meaning. An error in every build.
- **Cause:** The application uses a port or restricted element (`Sprite`, `Surface`) whose capability name is not declared in the target host profile or application manifest.
- **Rejected:** Using `port("m5.nfc", ...)` against a host manifest that does not provide `m5.nfc`.
- **Write instead:** Add the capability to `capabilities.requires` in the manifest or guard the target behind a profile that provides it.

---

## Modules (`PUI7xx`)

### `PUI701` — Module-level mutable binding in an application module

- **Class:** rule of meaning. An error in every build.
- **Cause:** Module-level `let`, `var`, or mutable top-level containers bypass the linear model, break snapshot/replay determinism, and leak shared references (see [Prototype audit](prototype-audit.md)).
- **Rejected:**
  ```ts
  let cachedCount = 0;
  var lastTab = "home";
  ```
- **Write instead:** Move persistent state into `Model`, presentation state into `local(...)`, fixed numeric arrays into `buffer(Float32Array, N)`, or host-side state into a `.host.ts` port module. The rule does not apply inside an ordinary module (`*.plain.ts`, a package), whose functions promise to be pure.

### `PUI710` — Circular module import

- **Class:** rule of meaning. An error in every build.
- **Cause:** The linker orders modules topologically into one classic-script bytecode image with deterministic initialization order.
- **Rejected:** `a.tsx` imports `b.tsx` while `b.tsx` imports `a.tsx`.
- **Write instead:** Extract shared `interface` types, constants, or transactions into a leaf module `model.ts` imported by both.

### `PUI720` — Dynamic `import()`, `require()`, or `eval()`

- **Class:** rule of meaning. An error in every build.
- **Cause:** Device runtimes execute precompiled `.oxc` bytecode images with no on-device JavaScript parser or dynamic module loader.
- **Rejected:** `const page = await import("./settings.tsx");`
- **Write instead:** Use static `import` statements and `<Defer>` or `<Stack>` to spread mount work across frames.

---

## Ownership and budgets (`PUI8xx`)

### `PUI801` — Perceus ownership declaration could not be granted

- **Class:** rule of speed. A finding in a permissive build, an error in a strict build.
- **Cause:** A generated `step` / transaction function failed to qualify for `tree=true` unique in-place reuse, or a `view` / `encode` / `subscriptions` function failed to qualify for a read-only tree borrow (`tree=true`).
- **Rejected:** Any form the planner cannot keep in place that no earlier rule caught. `PUI801` is the net under the other rules of speed, which name most causes more precisely (`PUI110`, `PUI111`, `PUI213`, `PUI310`).
- **Write instead:** Follow the planner reason and source position attached to `PUI801` so model slices are only read field-by-field or mutated through supported draft patterns.

### `PUI802` — Generated function exceeds register or instruction budget and cannot be split

- **Class:** rule of speed. A finding in a permissive build, an error in a strict build.
- **Cause:** A single indivisible expression or statement exceeds the 256-register window or 8,192-instruction Perceus planner limit (constraint C3).
- **Rejected:** One monolithic expression updating hundreds of fields inline.
- **Write instead:** Break the view into child components/regions or split the transaction into smaller composed sub-transactions.

### `PUI810` — Dirty-bit equivalence classes merged (note)

- **Class:** neither. A note in the report of every build, never an error.
- **Cause:** The application has more distinct read-equivalence classes than the configured dirty-bit word budget; the deepest low-fanout classes were merged into their parent path's bit.
- **Effect:** Correctness is unaffected (Invariant I7: slot comparisons still suppress redundant host calls); only a few extra scalar bindings are re-evaluated when the parent path changes.
- **Optional action:** Group related model fields that always change together into a sub-struct if the build report shows unnecessary re-evaluations.
