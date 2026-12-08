# Perceus-UI programming model

This page is everything an application developer sees: how the model is declared, how state changes, how the interface is written, how effects and subscriptions are expressed, and which rules the dialect adds to standard TypeScript. It specifies the target for v1. The reasons behind the rules are in [Design](design.md); what these forms compile to is in [Implementation](implementation.md).

Every dialect rule has a diagnostic code (`PUI` and three digits); they are collected in [section 16](#16-dialect-rules-and-diagnostic-codes).

## 1. A complete example

```tsx
// todo.tsx
import {
  defineApp, tx, local, count, encode,
  type Focus, type Draft, type Fx,
  View, Text, TextInput, For, Show,
} from "perceus-ui";
import { Kv } from "./ports";   // a key-value storage port this application declares; see section 10.1

type Filter = "all" | "active" | "done";

interface Todo { id: number; title: string; done: boolean }

interface Model {
  nextId: number;
  filter: Filter;
  items: Todo[];
}

export const init = (): Model => ({ nextId: 1, filter: "all", items: [] });

// Transactions: the only way state changes
export const add = tx((m: Draft<Model>, title: string, fx: Fx) => {
  const t = title.trim();
  if (t.length === 0) return;
  m.items.push({ id: m.nextId, title: t, done: false });
  m.nextId += 1;
  fx.send(Kv.put("todos", encode(m.items)));
});

const toggle = tx((t: Draft<Todo>) => { t.done = !t.done; });

const remove = tx((m: Draft<Model>, id: number) => {
  m.items.removeWhere((it) => it.id === id);
});

const setFilter = tx((m: Draft<Model>, f: Filter) => { m.filter = f; });

// Views: a pure projection of the model
function Row(props: { item: Focus<Todo>; onRemove: () => void }) {
  const { item } = props;
  return (
    <View class={item.done ? "row row-done" : "row"} onPress={() => toggle(item)}>
      <Text class="row-title">{item.title}</Text>
      <View class="row-del" onPress={props.onRemove}><Text>Delete</Text></View>
    </View>
  );
}

function App(m: Focus<Model>) {
  const draft = local({ text: "" });
  const left = count(m.items, (it) => !it.done);

  return (
    <View class="screen">
      <Text class="h1">{`To do · ${left} left`}</Text>
      <TextInput
        class="input"
        value={draft.text}
        onInput={(v) => { draft.text = v; }}
        onSubmit={() => { add(m, draft.text); draft.text = ""; }}
      />
      <Show when={m.items.length > 0} fallback={<Text class="empty">Nothing yet</Text>}>
        <For
          each={m.items}
          key={(it) => it.id}
          where={(it) => m.filter === "all" || (m.filter === "done") === it.done}
        >
          {(item) => <Row item={item} onRemove={() => remove(m, item.id)} />}
        </For>
      </Show>
    </View>
  );
}

export default defineApp({ init, view: App });
```

No closure in this code exists at run time and no object is allocated in a steady-state frame: `toggle(item)` is an integer message put in a queue, `m.items.push` is compiled to a linear array append, the row function of `<For>` is inlined into the row's patch function, and `count(...)` is expanded into a loop that only borrows.

## 2. Modules and the entry point

- **Application modules** (`.ts`, `.tsx`) follow every rule on this page. They use static ESM `import` and `export` only, including `import type`, default exports and namespace imports. Dynamic `import()`, `eval` and `require` are not supported.
- **Host modules** (file names ending in `.host.ts`) implement ports. The dialect's rules do not apply to them and in-place update is not required of them. An application module may import a host module's port declarations, never its mutable state.
- **The entry point** is the default export `defineApp({ init, view, subscriptions?, onError?, schema?, migrate? })`.
- Package subpaths: `perceus-ui` (core), `perceus-ui/nav` (navigation), `perceus-ui/kit` (components), `perceus-ui/test` (testing).

**An application module has no module-level mutable binding** (`PUI701`). At top level it may hold types, `const` constants (whose values are literals, constant expressions or frozen literal tables), functions, transactions, port declarations and numeric workspaces.

## 3. The model

### 3.1 Allowed types

| Type | Storage | Notes |
| --- | --- | --- |
| `number`, a numeric `const enum` | an 8-byte number slot | |
| `boolean` | 1 byte | |
| `string` | a value slot | strings are immutable and may be referenced from several places |
| a union of string literals | a value slot | compared with string literals as usual; the compiler may fold it to a small integer in a number slot as an optimization |
| a nested `interface` or object type alias | a struct handle in a value slot | at most 64 fields per interface (`PUI102`) |
| `T[]` | a linear array in a value slot | elements of any type in this table |
| a discriminated union | a struct handle in a value slot | each variant is an object type with a literal-typed tag field and has its own layout |
| `T \| null` | a value slot | the only way to write an optional value |

Unions, nullable types and string fields are written and narrowed exactly as in TypeScript. Reading them in views and transactions without ending in-place update depends on an extension of the engine's Perceus planner ([Design D16](design.md#d16-model-types-are-written-as-typescript-writes-them-the-planner-is-extended-to-support-them), [analysis and experiment](engine-tree-reads.md)).

### 3.2 Types that are not allowed

| Form | Diagnostic | Write instead |
| --- | --- | --- |
| an optional field `x?: T` | `PUI101` | `x: T \| null` |
| a `class` instance, a function, `Map`, `Set`, `Date`, `RegExp` | `PUI103` | plain data; for a keyed collection, an array sorted by key |
| an index signature, a mapped type, `any`, `unknown` | `PUI104` | a concrete type |
| a tuple | `PUI105` | an interface with named fields |
| a typed array as a model field | `PUI107` | a numeric workspace (3.5) |

### 3.3 Tree ownership

The model is a tree: every object and array has exactly one parent. Three rules follow.

1. A non-scalar value put into the model is a **new value**: an object literal, an array literal, or the result of a helper that returns a new value.
2. To put an object that is already in the model somewhere else, **move** it: `m.done.push(m.todo.removeAt(i))`. `removeAt`, `pop` and `shift` return the element they remove, and ownership goes with it.
3. To have two, `clone(x)` explicitly. Assigning one object to two places is a compile error (`PUI110`).

Strings and numbers are not restricted.

### 3.4 Initialization, versions and codecs

- `init(): Model` is a pure function that returns a new tree built from literals. The keys of a literal need not follow the order of the interface declaration; the compiler reorders them.
- `encode(x)` and `decode<T>(text)` are codecs the compiler generates from the layout, used for persistence, hot reload, snapshots and developer tools. **`JSON.stringify` may not be applied to the model** (`PUI120`); it would destroy the model's memory layout.
- `schema` is the version number of the model's structure; `migrate(oldVersion, data)` turns the decoded form of an older version into the current one. Hot reload and restoring persisted state both go through it.

### 3.5 Numeric workspaces

Large blocks of numbers — a spectrum, particles, a waveform — do not go in the model tree. They are declared as named fixed-length buffers:

```ts
export const spectrum = buffer(Float32Array, 64);

const analyse = tx((m: Draft<Audio>, peak: number) => {
  for (let i = 0; i < spectrum.length; i++) spectrum[i] = spectrum[i] * 0.9;
  m.peak = peak;
});
```

- `buffer(type, length)` appears only at module top level and is the one exception to "no module-level mutable state".
- Elements are written only inside a transaction body; views and subscriptions only read. The compiler records a write to a buffer as that buffer's dirty bit.
- A buffer is application state: it is part of checkpoints, snapshots and replay.
- On screen it is shown element by element with `<Index each={spectrum}>`.

## 4. Transactions

```ts
const tick = tx((m: Draft<Clock>, nowMs: number, fx: Fx) => {
  if (!m.running) return;
  m.elapsedMs = nowMs - m.startedAt;
  if (m.elapsedMs >= m.limitMs) {
    m.running = false;
    fx.send(Buzzer.beep(880, 200));
  }
});
```

### 4.1 Shape

`tx((draft: Draft<S>, ...args, fx?: Fx) => { … })`. The first parameter is a draft of some model type and decides which kind of slice the transaction applies to; a last parameter of type `Fx` is the command outlet. A transaction is declared with `const` at module top level (`PUI201`) and may be exported.

### 4.2 What a body may contain

- Assignment and compound assignment to draft paths: `d.a.b = v`, `d.n += 1`, `d.items[i].done = true`. Paths may be of any depth.
- Replacing a subtree with a new value: `d.results = { status: "idle" }`.
- `if` and `else`, `switch`, `for` and `while` over an index, and `for…of` over a draft array (compiled to an index loop).
- `const` and `let` locals holding scalars and strings.
- **A draft cursor**: after `const it = d.items[i]` one may write `it.done = true`. A cursor is a compile-time alias for a path, not a run-time reference; it cannot be stored or passed to a function that is not a transaction.
- An early `return` with no value.
- A call to a pure helper, passing scalars, strings or a draft slice it only reads.
- A call to another transaction with a sub-draft: `toggle(d.items[i])`. This is direct, synchronous composition.
- The linear array operations of the next table.

### 4.3 Linear array operations

| Operation | Meaning | Cost |
| --- | --- | --- |
| `a[i] = v`, `a[i].f = v` | change an element | O(1) |
| `a.push(v)`, `a.pop()` | add or remove at the end; `pop` returns the removed element | O(1) amortized |
| `a.insert(i, v)`, `a.removeAt(i)` | add or remove in the middle; `removeAt` returns the element | O(n) |
| `a.removeWhere(pred)` | remove every element that satisfies the predicate | O(n) |
| `a.swap(i, j)`, `a.move(from, to)` | exchange, relocate | O(1), O(n) |
| `a.clear()`, `a.truncate(n)` | empty, cut | O(n) |
| `a.sortBy(keyFn)` | stable sort by a number or string key | O(n log n) |
| `a.shift()`, `a.unshift(v)`, `a.splice(…)`, `a.reverse()` | standard meaning | O(n) |

The type `Draft<T[]>` exposes exactly these methods. Each is compiled to a linear operation that does not go through a native array method. A predicate or key function passed to them is an arrow function written in place; it is expanded at compile time and creates no closure. Until the engine provides the corresponding linear array operations, an operation that changes the length copies the array: the result is the same, the cost is O(n) and one allocation, and the build report lists each such place.

### 4.4 What a body may not contain

| Form | Diagnostic | Reason |
| --- | --- | --- |
| `try`, `catch`, `finally` | `PUI210` | ends in-place reuse |
| `async`, `await`, generators | `PUI211` | same |
| a closure that captures the draft; a draft stored in a variable and passed out | `PUI212` | the draft reference escapes |
| a native method on the draft: `JSON.stringify`, `Object.keys`, `for…in`, `delete`, the standard `map`, `filter`, `sort` | `PUI213` | destroys the layout or the ownership |
| a direct call to a host capability, reading the clock, taking a random number | `PUI214` | effects go through `fx` |
| one model object assigned to two places | `PUI110` | tree ownership |

When a transaction needs the time, a subscription message brings a timestamp as an argument. When it needs randomness, it keeps a seed in the model and advances it with `nextRandom(d)`, or requests entropy through a port.

### 4.5 Identity, arguments and recording

A transaction has a stable id, fixed by its module path and export name and unchanged across builds.

An argument is a number, a boolean, a string, or a **flat record** of those (for example `Result<string>` or `{ ax: number; ay: number }`). A flat record is split into scalars in the message queue and the transaction body reads its fields directly; the object never exists at run time (`PUI220`). A nested structure or an array is passed as encoded text and built into a new value inside the body with `decode<T>`. This rule guarantees that every object entering the model was created by the transaction itself and is uniquely owned: an existing object passed in from outside is already shared, and the subtree that received it could never again be updated in place.

There is no fixed limit on the number of arguments. A message can therefore be written as one line of text; development builds and the test host record every message by default.

### 4.6 Failure

When a transaction body throws, the model may already be partly rewritten and cannot be used. The runtime rebuilds the model from the latest checkpoint, repaints everything, and calls `onError(error, info)` from `defineApp`. In a development build a transaction is atomic: a failing one leaves no trace, and `info` names the transaction, the message arguments and the source position. Both modes are described in [Implementation](implementation.md#64-errors-and-recovery).

## 5. Event handlers and dispatch

### 5.1 Form

An event handler is an arrow function:

```tsx
<View onPress={() => toggle(item)} />
<View onPress={() => { ui.open = false; submit(m, ui.text); }} />
<Slider onChange={(v) => setVolume(m.audio, v)} />
```

A handler body may call transactions (dispatch), call handler props, assign local transients, compute scalars with `const`, and use `if` and `else`. Its expressions may use the event arguments, local transients, and scalars and strings from the view's scope. Nothing else is allowed (`PUI401`).

A handler is **not a closure**. The compiler hoists it to a static function; the view values it uses are written into capture slots at patch time, and a `Focus` value such as `item` or `m` is recorded as a lens, not as an object reference.

### 5.2 What dispatch means

Calling a transaction in a handler, a subscription callback or a request-result callback is a **dispatch**: a message joins the queue and the step phase of this frame runs the queue first in, first out. Calling a transaction inside a transaction body is **direct composition**. Calling a transaction in the body of a view is an error (`PUI402`).

A message dispatched from a row carries the row's key. If the row has been removed by the time the message runs, the message is dropped and counted; it never applies to another row.

### 5.3 Handlers as props

A handler may be passed to a child component as a prop, typed as an ordinary function type whose parameters are scalars and strings. The child may give it to an event attribute, pass it on, or call it from its own handler with a computed value:

```tsx
function Slider(props: { min: number; max: number; onChange: (v: number) => void }) {
  return (
    <View class="slider"
          onPanMove={(e) => props.onChange(props.min + e.ratioX * (props.max - props.min))} />
  );
}
```

A handler prop may not be called in the body of a view (`PUI403`).

### 5.4 Events

| Event | Arguments | On |
| --- | --- | --- |
| `onPress`, `onLongPress` | none | any element |
| `onPanStart`, `onPanMove`, `onPanEnd` | `GestureEvent` (position, displacement, velocity, ratio within the hit region) | any element |
| `onSwipe` | direction, `GestureEvent` | any element |
| `onFocus`, `onBlur` | none | a focusable element |
| `onInput`, `onSubmit` | text | `TextInput` |
| `onScroll`, `onEndReached` | offset | `Scroll`, `VirtualList` |

An event argument is valid until the handler returns; only its scalars may be passed to a transaction.

## 6. Components and views

### 6.1 Components

A component is a function of one props object that returns a JSX element:

```tsx
function Card(props: { title: string; tone: "info" | "warn"; children: Slot }) {
  return (
    <View class={props.tone === "warn" ? "card card-warn" : "card"}>
      <Text class="card-title">{props.title}</Text>
      {props.children}
    </View>
  );
}
```

A prop is a scalar, a string, a `Focus<T>`, a handler or a `Slot`. The parameter may be destructured. A component may be a function declaration or an arrow function. The root view is a function of the model, `(m: Focus<Model>) => Element`.

A named slot is a prop of type `Slot`: `<Dialog header={<Text>Title</Text>}>body</Dialog>`.

**A slot with parameters** is written `Slot<[A, B]>`; a parameter is a scalar, a string or a `Focus<T>`. At the use site it is a function child, and inside the component it is used like a function:

```tsx
function Stack<R>(props: { nav: Focus<Nav<R>>; children: Slot<[route: Focus<R>]> }) {
  /* … */
  return <View class="stack">{props.children(top(props.nav))}</View>;
}

<Stack nav={m.nav}>{(route) => <Page m={m} route={route} />}</Stack>
```

Slot content is compiled at the use site and inlined; it creates no element object and no closure at run time. The row function of `For` is the built-in case of a slot with parameters.

### 6.2 The body of a component

A component body has three parts in a fixed order: local transient declarations, `const` derived values, and the returned JSX. The return may be written as `if` or `switch` with `return` in each branch. That form is compiled to a branch region, and it is the recommended way to **split on a discriminated union**, because TypeScript narrows the type in each branch:

```tsx
function Results(props: { r: Focus<AsyncData<Hit[]>> }) {
  const { r } = props;
  switch (r.status) {
    case "loading": return <Spinner />;
    case "ready":   return <HitList rows={r.data} />;
    case "error":   return <ErrorNote text={r.error} />;
    default:        return <Hint />;
  }
}
```

- **A derived value** is a `const` in the body. The compiler finds the model paths it depends on and recomputes it only when one of them is dirty. No annotation is needed.
- A view is pure: it dispatches no transaction, writes no state and touches no port. A helper called from a view is pure too, and the compiler checks this along the call graph (`PUI301`).

### 6.3 Reading the model in a view

In a view the model is a read-only borrow. A view may:

- read properties and indices: `m.a.b`, `m.items[i]`, `m.items.length`;
- pass a model slice to a pure helper (at most eight parameters) or to a child component;
- use the combinators below on a model array. They look like standard methods or like prelude functions of the same name; they are compiled to loops that only borrow.

| Form | Result |
| --- | --- |
| `a.some(p)`, `a.every(p)`, `a.includes(v)`, `a.indexOf(v)` | a boolean or an index |
| `a.find(p)`, `a.findIndex(p)` | a read-only borrow of an element, or an index |
| `a.reduce(f, init)` with a scalar or string accumulator | a scalar or a string |
| `count(a, p)`, `sum(a, f)`, `min(a, f)`, `max(a, f)` | a number |
| `select(a, { where?, order? })` | an index view, which can only be given to `<For>` or used again as the input of a combinator |

A view may not:

| Form | Diagnostic | Write instead |
| --- | --- | --- |
| `a.map(…)`, `a.filter(…)`, `a.slice()`, `a.concat()`, spread `[...a]` | `PUI310` | `<For where order>`, `select`, `count` |
| `a.sort()`, `a.reverse()` | `PUI311` | `select(a, { order })` |
| `JSON.stringify`, `Object.keys` or `for…in` on the model | `PUI120` | `encode`, or name the fields |
| store a model object in a local transient, or capture it in any closure | `PUI312` | store its key or a scalar field |

Strings are not restricted: template strings and string methods are available.

### 6.4 Built-in elements

| Element | Use |
| --- | --- |
| `View` | a container, laid out with flex or absolutely |
| `Text` | text; its children are strings or template strings and may include inline `Text` |
| `Image` | an image; `src` is a resource name |
| `TextInput` | text input, on the host's input method and on-screen keyboard |
| `Scroll` | a scrolling container |
| `Sprite`, `Surface` | PocketJS's sprite and compositor surface, available only on targets that declare the capability. Props and semantics are those of the components of the same name in PocketJS's framework layer |

Element attributes fall into four groups: `class`; `style` (section 13); events; and behaviour attributes such as `focusable`, `debugName` and `hitRect`. Every attribute has a precise TypeScript type, and an unknown attribute is a type error.

## 7. Control flow

```tsx
<Show when={m.items.length > 0} fallback={<Empty />} keepAlive>
  <List items={m.items} />
</Show>

{/* when narrowing is needed: a ternary, or a function child that receives the narrowed value */}
{m.user !== null ? <Home user={m.user} /> : <Login />}
<Show when={m.user} fallback={<Login />}>{(user) => <Home user={user} />}</Show>

<Switch>
  <Match when={m.tab === "clock"}><Clock c={m.clock} /></Match>
  <Match when={m.tab === "alarm"}><Alarms a={m.alarms} /></Match>
</Switch>
```

- `Show` mounts its children when `when` is true and `fallback` otherwise. With `keepAlive` a hidden branch is detached from the tree, not destroyed, and is not mounted again when shown. When `when` has type `T | null`, a function child receives the non-null `T`.
- `Switch` and `Match`: the first true branch is shown.
- `{cond && <X />}` and `{cond ? <A /> : <B />}` are shorthand for `Show`.
- **Type narrowing** follows standard TypeScript. A ternary, and `if` or `switch` with `return` (6.2), narrow. A `when` attribute does not narrow its element children, so where narrowing is needed use a ternary or a function child.
- `Portal` mounts its children in the application's overlay layer, for dialogs, toasts and menus.
- `Defer` mounts its children after the first frame, to spread the mounting cost of a large page over several frames.
- `ErrorBoundary` shows `fallback` when the view function of its children throws, and reports to `onError`.

## 8. Lists

```tsx
<For each={m.items} key={(it) => it.id} order={(a, b) => a.priority - b.priority}>
  {(item, index) => <Row item={item} rank={index} />}
</For>
```

- `key` returns a number or a string, unique within the list. A duplicate key is a run-time error in a development build, naming both indices.
- `where` and `order` filter and sort without changing the model. They are recomputed only when a path they depend on is dirty.
- The `item` of the row function is a `Focus<T>` and can be given to a transaction directly: `onPress={() => toggle(item)}`.
- `Index` is a list matched by position, with no key. It suits a fixed-length numeric workspace (3.5), for example the bars of a spectrum.
- `VirtualList` mounts only the rows in the visible range and needs `rowHeight` (fixed) or `estimateHeight`. It is the only recommended form for a long list.

Cost of an update: changing a field of one row patches that row alone; appending a row mounts one row; a reorder runs one keyed reconcile and moves the fewest nodes possible.

## 9. Local transient state

```tsx
function Accordion(props: { title: string; children: Slot }) {
  const ui = local({ open: false });
  return (
    <View>
      <View class="acc-head" onPress={() => { ui.open = !ui.open; }}>
        <Text>{props.title}</Text>
      </View>
      <Show when={ui.open}>{props.children}</Show>
    </View>
  );
}
```

- A field is a number, a boolean, a string or a union of string literals (`PUI320`).
- Every component instance has its own, including each row of a list. It is discarded when the instance unmounts, and kept while a `keepAlive` branch is hidden.
- It is written only in handlers of the same component. A subscription function or a transaction cannot read it.
- The test: if it should survive an unmount, or another component, a subscription or a transaction needs to read it, it belongs to the model.

## 10. Effects: ports and commands

### 10.1 Declaring a port

```ts
// ports.ts
import { port, command, request, stream } from "perceus-ui";

export const Buzzer = port("m5.buzzer", {
  beep: command<[hz: number, ms: number]>(),
});

export const Kv = port("data.kv", {
  put: command<[key: string, value: string]>(),
  get: request<[key: string], string | null>(),
});

export const Imu = port("m5.imu", {
  samples: stream<{ ax: number; ay: number; az: number }>(),
});
```

These three ports are examples that an application declares for itself; none is built into the framework. `Kv` stands for persistent key-value storage, and its capability name `data.kv` is made up for the example: the storage capabilities PocketJS provides today are a file system (`data.fs`) and SQLite (`data.sqlite`), so a real application would declare its port over one of those.

A port's name is also a capability name and is written into the application manifest; an installation is refused if the host does not provide a capability. The parameter, result and event types of a port member follow the same rule as transaction arguments: scalars, strings or flat records, with structured data travelling as encoded text. The three member forms:

| Form | Direction | Used with |
| --- | --- | --- |
| `command` | application to host, no result | `fx.send` |
| `request` | application to host, one result | `fx.request`, `sub.task` |
| `stream` | host to application, many events | `sub.listen` |

### 10.2 Emitting commands in a transaction

```ts
const load = tx((m: Draft<Model>, fx: Fx) => {
  m.todos = { status: "loading" };
  fx.request(Kv.get("todos"), (r) => loaded(m, r));
});

const loaded = tx((m: Draft<Model>, r: Result<string | null>) => {
  m.todos = r.ok && r.value !== null
    ? { status: "ready", data: decode<Todo[]>(r.value) }
    : { status: "idle" };
});
```

- A command runs after the transaction commits and before the frame ends. A failed transaction emits no command.
- The callback of `fx.request` is a hoisted handler like any other; `m` in it means "the slice the current transaction applies to".
- The result is delivered as a message at the start of a later frame. Its type is `Result<T, E>`.
- `AsyncData<T, E>` (`idle`, `loading`, `ready`, `error`) is the recommended type for the state of a request.

### 10.3 Replay and tests

In a replay no port runs: commands are discarded and the recorded deliveries are injected at their original frame numbers. A test host implements ports with doubles and can assert which commands were emitted. `fx.run(() => …)` remains as an escape hatch; it cannot be replayed and is an error in strict mode (`PUI601`).

## 11. Subscriptions

```ts
function subscriptions(m: Focus<Model>, sub: Sub) {
  sub.button("A", () => toggleRun(m.clock));

  if (m.clock.running) {
    sub.every(100, (now) => tick(m.clock, now));
  }
  if (m.toast !== null) {
    sub.after(3000, () => dismissToast(m), { restartOn: m.toast.seq });
  }
  if (top(m.nav).page === "sensors") {
    sub.listen(Imu.samples, (s) => imuSample(m.sensors, s.ax, s.ay, s.az));
  }
}
```

The subscription function states what the application wants to hear in the current state. It runs again whenever a model path it reads becomes dirty; a subscription declared last time and not this time is cancelled.

| Form | Meaning |
| --- | --- |
| `sub.every(ms, h)` | a periodic timer; the callback receives a timestamp from the virtual clock |
| `sub.after(ms, h, { restartOn })` | a one-shot timer, restarted when the value of `restartOn` changes |
| `sub.frame(h)` | once per frame |
| `sub.button(name, h, { on })` | a physical key; `on` is `press`, `release`, `hold` or `click` |
| `sub.listen(stream, h)` | a port's stream; the host keeps the source running while the subscription lasts |
| `sub.task(request, h, { restartOn })` | a request; when `restartOn` changes the old request is cancelled and a new one starts |

- A subscription's identity is its **call site** in the source; no key is written by hand. Several subscriptions of one kind declared in a loop are told apart with `{ key }` (`PUI610`).
- The subscription function borrows the model read-only and follows the same reading rules as a view. It may call other functions to organize itself by page: `sensorsSubs(m.sensors, sub)`.
- **Entering and leaving a page** is the lifetime of a subscription: one declared only on a certain page starts on entry and stops on leaving. A one-off action on entry is written in the transaction that navigates.

## 12. Navigation

```ts
import { type Nav, push, pop, top } from "perceus-ui/nav";

type Route =
  | { page: "home" }
  | { page: "detail"; id: number }
  | { page: "settings" };

interface Model { nav: Nav<Route>; /* … */ }

const openDetail = tx((m: Draft<Model>, id: number) => {
  push(m.nav, { page: "detail", id });
});
```

```tsx
function Page(props: { m: Focus<Model>; route: Focus<Route> }) {
  const { m, route } = props;
  switch (route.page) {
    case "home":     return <Home m={m} />;
    case "detail":   return <Detail m={m} id={route.id} />;
    case "settings": return <Settings s={m.settings} />;
  }
}

<Stack nav={m.nav} keepAlive={2}>{(route) => <Page m={m} route={route} />}</Stack>
```

Navigation state is an ordinary slice of the model and a route is a discriminated union. `Stack` and `Tabs` are ordinary components written in the dialect (a slot with parameters and a list region), not compiler built-ins. `Stack` renders the top of the stack and keeps the nodes of the most recent pages according to `keepAlive`; `Tabs` does likewise. The back key is handled by `sub.button("Back", () => back(m))`. Transitions between pages are expressed with style classes. Because navigation is in the model, replay, deep links and restoring a session need no extra mechanism.

## 13. Styles

- **Class names.** `class` takes a literal of class names from the Tailwind subset PocketJS supports today: flex layout, absolute positioning and insets, sizes, padding and margin, colours including arbitrary values such as `bg-[#112233]`, gradients, radius, opacity, shadows, borders, text size and alignment, 2D and 3D transforms, `transition-*`, `duration-*`, `ease-*`, `delay-*`, and `animate-*` from the theme.
- **Variants.** `focus:` and `active:`, switched natively by the host. `hover:` and any variant not listed are errors (`PUI501`).
- **Conditional class names.** A ternary or `cx("base", cond && "extra")`, each branch a complete literal. The compiler enumerates every combination and gives each a style id; more than 256 combinations is an error (`PUI502`), and the varying part should then move to `style`.
- **An unknown class name is a compile error** (`PUI503`), with the closest valid name suggested.
- **Dynamic numbers.** `style={{ translateX: m.x, opacity: ui.alpha }}`. The keys of `style` are names from the host's property table and the values are numbers or colours; each key is compared and updated on its own.
- **Themes.** `theme.ts` declares colours, spacing, font slots and keyframes with `defineTheme`. It is evaluated at compile time and folded into the style table.

## 14. Input, focus, scrolling and text input

- **Touch and gestures.** Press, long press, pan and swipe are recognized by the kernel, with thresholds that the theme can adjust. A touch belongs to the nearest element at or above the hit node that declares a matching handler; this is fixed at mount time, and no tree is walked when the touch arrives.
- **Focus.** `focusable` puts an element in directional navigation, in document order by default. `FocusScope` confines focus to a subtree (a dialog); `FocusGrid` gives two-dimensional navigation. The look of focus and press is expressed with the `focus:` and `active:` variants.
- **Keys.** The names of physical keys come from the target device's configuration; an application subscribes with `sub.button`.
- **Scrolling.** `Scroll` provides inertia and overscroll. The scroll offset is its local transient state and is not in the model unless the application saves it through `onScroll`.
- **Text input.** `TextInput` is a controlled component: `value` and `onInput`. It uses the host's input-method contract, and the built-in on-screen keyboard on a device with no system input method.

## 15. Testing

```ts
import { mountTest, run } from "perceus-ui/test";
import todoApp, { add, init } from "./todo";

// A pure transaction test: no host needed
const next = run(add, init(), "buy milk");
assert(next.model.items.length === 1);
assert(next.commands.length === 1);

// An interface test on a headless host (todoApp is the default export of todo.tsx)
const app = mountTest(todoApp, { ports: { "data.kv": fakeKv } });
app.type("buy milk").submit();
app.press("buy milk");
app.advance(3000);
assert(app.text().includes("0 left"));
assert(app.scene().checksum() === 0x5a17c3e2);
const tape = app.tape();   // can be saved and replayed later with replay(tape)
```

- `run(tx, model, ...args)` runs a transaction on a copy of the model and returns the new model and the commands emitted.
- `mountTest` mounts an application on a headless host and offers: finding nodes by text or `debugName`, simulating input, advancing the virtual clock, reading the scene tree and its checksum, and exporting and replaying a tape.
- `app.model()` returns a decoded copy of the model and never hands out the live one.

## 16. Dialect rules and diagnostic codes

| Range | Scope | Examples |
| --- | --- | --- |
| `PUI1xx` | model types and ownership | `101` optional field; `102` too many fields; `107` typed-array field; `110` object assigned to two places; `120` an operation on the model that destroys its layout |
| `PUI2xx` | transactions | `201` not at module top level; `210` `try`; `211` `async`; `212` draft escapes; `213` native method; `214` direct effect; `220` argument is not a scalar, string or flat record |
| `PUI3xx` | views | `301` a view or its helper is not pure; `310` a model array is materialized; `312` a model reference escapes; `320` invalid local transient type |
| `PUI4xx` | handlers | `401` unsupported statement in a handler body; `402` dispatch in a view body; `403` handler prop called in a view body |
| `PUI5xx` | styles | `501` unsupported variant; `502` too many conditional combinations; `503` unknown class name |
| `PUI6xx` | effects and subscriptions | `601` `fx.run` in strict mode; `610` subscription in a loop without a key; `620` undeclared capability |
| `PUI7xx` | modules | `701` module-level mutable binding; `710` circular import; `720` dynamic import |
| `PUI8xx` | ownership and budgets | `801` a step cannot be planned as an in-place update, or a view as a read-only borrow; `802` a function exceeds a code-generation limit and cannot be split; `810` dirty bits were merged (warning) |

Every diagnostic carries: the code, the file and the line and column range in the original source, one sentence on the cause, a change that can be applied as written, and a link to the relevant section of this page.
