# Perceus-UI programming model

This page is everything an application developer sees: how the model is declared, how state changes, how the interface is written, how effects and subscriptions are expressed, and which rules the dialect adds to standard TypeScript. It specifies the target for v1. The reasons behind the rules are in [Design](design.md); what these forms compile to is in [Implementation](implementation.md).

Every dialect rule has a diagnostic code (`PUI` and three digits) and belongs to one of two classes ([Design 5.3](design.md#53-two-classes-of-rule-one-switch)). A **rule of meaning** is an error in every build. A **rule of speed** is a finding in a permissive build, where the program still runs with its ordinary JavaScript meaning, and an error in a strict build, which is what a release is. The tables on this page give the class of each rule, and [section 16](#16-dialect-rules-and-diagnostic-codes) collects them.

A program means what it would mean with an immutable model: a transaction produces the next model from the current one, and a draft is a copy-on-write view of it. Updating in place is how the compiled code achieves that cheaply, and it is never something a program can observe.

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
- **Ordinary modules** are plain TypeScript or JavaScript: a file whose name ends in `.plain.ts` or `.plain.js`, and every module of a package the project lists as a dependency (my call). The dialect's rules do not apply inside them. Their functions are called directly from views and transactions ([section 6.5](#65-calling-ordinary-javascript)) on the promise that they are pure; a module-level cache that never changes a result is theirs to keep.
- **The entry point** is the default export `defineApp({ init, view, subscriptions?, onError?, schema?, migrate? })`.
- Package subpaths: `perceus-ui` (core), `perceus-ui/nav` (navigation), `perceus-ui/kit` (components), `perceus-ui/test` (testing).

**An application module has no module-level mutable binding** (`PUI701`). At top level it may hold types, `const` constants (whose values are literals, constant expressions or frozen literal tables), functions, transactions, port declarations and numeric workspaces.

## 3. The model

### 3.1 Allowed types

The first eight rows are the types of the **linear tree**, the part of the model that is laid out in packed structs and updated in place. The last row is the way out of it.

| Type | Storage | Notes |
| --- | --- | --- |
| `number`, a numeric `const enum` | an 8-byte number slot | |
| `boolean` | 1 byte | |
| `string` | a value slot | strings are immutable and may be referenced from several places |
| a union of string literals | a value slot | compared with string literals as usual; the compiler may fold it to a small integer in a number slot as an optimization |
| a nested `interface` or object type alias | a struct handle in a value slot | at most 64 fields per interface (`PUI102`) |
| `T[]` | a linear array in a value slot | elements of any type in this table |
| a discriminated union | a struct handle in a value slot | each variant is an object type with a literal-typed tag field and has its own layout |
| `T \| null` | a value slot | the only way to write an optional value in the linear tree |
| `Shared<T>` | a value slot holding an ordinary object | a shared island: plain data that any code may read and keep, with no layout and no in-place update inside it (3.6) |

Unions, nullable types and string fields are written and narrowed exactly as in TypeScript. Reading them in views and transactions without ending in-place update depends on an extension of the engine's Perceus planner ([Design D16](design.md#d16-model-types-are-written-as-typescript-writes-them-the-planner-is-extended-to-support-them), [analysis and experiment](engine-tree-reads.md)).

### 3.2 Types that are not allowed

| Form | Diagnostic | Class | Write instead |
| --- | --- | --- | --- |
| a `class` instance, a function, a symbol, `Map`, `Set`, `Date`, `RegExp`, `any`, `unknown` | `PUI103` | meaning | plain data. For a keyed collection, an array sorted by key or a `Shared<Record<string, T>>`; for data of unknown shape, `Shared<Json>` |
| an optional field `x?: T` | `PUI101` | speed | `x: T \| null` |
| more than 64 fields in one interface | `PUI102` | speed | nested interfaces |
| an index signature, a mapped type | `PUI104` | speed | a concrete type, or a `Shared<T>` field |
| a tuple | `PUI105` | speed | an interface with named fields, or a `Shared<T>` field |
| a typed array as a model field | `PUI107` | speed | a numeric workspace (3.5) |

The one rule of meaning says that the model is plain data: it must be possible to encode it, restore it and replay it, and that holds for a shared island too. The rules of speed say that a type has no packed layout, so its values are ordinary objects and every update of them copies. Inside a `Shared<T>` no rule of speed applies; that is what the type is for.

### 3.3 Tree ownership

The linear part of the model is a tree: every object and array in it has exactly one parent. That is what lets it be updated in place, and three rules keep it so.

1. A non-scalar value put into the linear tree is a **new value**: an object literal, an array literal, the result of a helper that returns a new value, or `pack<T>(x)` (3.6).
2. To put an object that is already in the model somewhere else, **move** it: `m.done.push(m.todo.removeAt(i))`. `removeAt`, `pop` and `shift` return the element they remove, and ownership goes with it.
3. To have two, `clone(x)` explicitly.

Breaking one — assigning one object to two places, or storing a value that is not known to be new — is `PUI110`, a rule of speed: the program is correct, the values involved become shared, and each later update of them copies.

Strings and numbers are not restricted.

### 3.4 Initialization, versions and codecs

- `init(): Model` is a pure function that returns a new tree built from literals. The keys of a literal need not follow the order of the interface declaration; the compiler reorders them.
- `encode(x)` and `decode<T>(text)` are codecs the compiler generates from the layout, used for persistence, hot reload, snapshots and developer tools. `JSON.stringify` applied to the linear tree destroys its memory layout and makes it shared for good (`PUI120`, a rule of speed); `encode` is the form that only borrows.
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

### 3.6 Shared data

Some data has to be read as ordinary objects: a document a library walks, a response kept as it arrived, a table handed to a formatter. It goes in the model as a **shared island**.

```ts
import { tx, share, pack, type Draft, type Shared, type Json } from "perceus-ui";
import { parse, outline, type Doc } from "./markdown.plain";

interface Heading { level: number; text: string }

interface Model {
  source: string;
  doc: Shared<Doc>;          // ordinary immutable data; any code may read it and keep it
  settings: Shared<Json>;    // data whose shape is not known in advance
  headings: Heading[];       // linear, as before
}

const edit = tx((m: Draft<Model>, text: string) => {
  m.source = text;
  const doc = parse(text);                          // an ordinary function, called directly
  m.doc = share(doc);                               // its result becomes a shared island
  m.headings = pack<Heading[]>(outline(doc));       // or is copied into the linear tree
});
```

- `Shared<T>` is a property of the data and is written in the model's type. `T` is plain data without cycles: numbers, booleans, strings, `null`, arrays, tuples and objects, with optional fields and index signatures allowed. `Json` is the type of any such value.
- An island reads as a deeply read-only `T`. A view, a helper or an ordinary function may read it, pass it on and keep it, and a standard method on it — `map`, `filter`, `JSON.stringify` — is an ordinary call with no finding.
- Inside a transaction a draft path may go through an island: `m.doc.title = t`, `m.settings.theme = "dark"`. The write copies along the path. For dirty tracking an island is one unit: a write anywhere in it re-evaluates every binding that reads any part of it.
- An island is part of the model. It is encoded, restored and replayed with it.

Two functions carry a value between the linear tree and ordinary JavaScript:

| Function | Gives | Cost |
| --- | --- | --- |
| `share(x)` | the shared form of `x`. An ordinary value is adopted as it is, and frozen in a development build; a slice of the linear tree is copied out | nothing for an ordinary value; one copy for a slice |
| `pack<T>(x)` | the linear form: a new, uniquely owned value of model type `T`, built from `x` by copying | one copy |

`share` of a value that is already shared returns it unchanged. These two calls are where crossing costs memory; they are visible in the source, and the build report counts them.

Which to choose: data that is read far more often than it changes, or that ordinary code must hold, is an island. Data that changes with frames, or whose fields the interface binds one by one, belongs to the linear tree.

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

The forms below are the ones the compiler turns into in-place updates. A body that uses only these passes a strict build.

- Assignment and compound assignment to draft paths: `d.a.b = v`, `d.n += 1`, `d.items[i].done = true`. Paths may be of any depth.
- Replacing a subtree with a new value: `d.results = { status: "idle" }`.
- `if` and `else`, `switch`, `for` and `while` over an index, and `for…of` over a draft array (compiled to an index loop).
- `const` and `let` locals holding scalars and strings.
- **A draft cursor**: after `const it = d.items[i]` one may write `it.done = true`. A cursor is a compile-time alias for a path, not a run-time reference; it cannot be stored or passed to a function that is not a transaction.
- An early `return` with no value.
- A call to a pure helper of an application module, passing scalars, strings or a draft slice it only reads.
- A call to an ordinary function ([section 6.5](#65-calling-ordinary-javascript)), passing scalars, strings and shared values. Its result is used as a scalar or a string, stored in a shared island with `share`, or copied into the linear tree with `pack<T>`.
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

These are the array operations a strict build accepts on a draft. Those that share a name with a standard array method have exactly that method's result; the others are additions of `Draft<T[]>`. Each is compiled to a linear operation that does not go through a native array method. Any other standard array method on a draft — `map`, `filter`, `sort` with a comparator, `slice` — keeps its standard meaning and is `PUI213`. A predicate or key function passed to them is an arrow function written in place; it is expanded at compile time and creates no closure. Until the engine provides the corresponding linear array operations, an operation that changes the length copies the array: the result is the same, the cost is O(n) and one allocation, and the build report lists each such place.

### 4.4 What a body may not contain

| Form | Diagnostic | Class | Reason |
| --- | --- | --- | --- |
| `async`, `await`, generators | `PUI211` | meaning | a transaction completes within one step; a draft does not outlive it |
| a draft used after its transaction has ended: returned, stored outside the body, captured by a callback that runs later | `PUI215` | meaning | the model changes only inside a transaction. Reported at build time where the escape is evident; otherwise the reference backend revokes the draft and the late use throws |
| a direct call to a host capability, reading the clock, taking a random number | `PUI214` | meaning | effects go through `fx`; a replay must give the same model |
| `try`, `catch`, `finally` | `PUI210` | speed | ends in-place reuse |
| a closure that captures the draft; a draft stored in a variable that is not a cursor | `PUI212` | speed | the planner cannot follow the draft |
| a native method on the draft: `JSON.stringify`, `Object.keys`, `for…in`, `delete`, the standard `map`, `filter`, `sort` | `PUI213` | speed | destroys the layout or the ownership |
| one model object assigned to two places; a value stored in the linear tree that is not known to be new | `PUI110` | speed | tree ownership (3.3) |
| a draft slice handed to an ordinary function | `PUI111` | speed | the callee may keep it; pass scalars, a shared value or `share(x)` |

In a permissive build a form of the second class runs with its ordinary JavaScript meaning on a copy-on-write draft: `m.items = m.items.filter((it) => !it.done)` does what it says, by copying.

When a transaction needs the time, a subscription message brings a timestamp as an argument. When it needs randomness, it keeps a seed in the model and advances it with `nextRandom(d)`, or requests entropy through a port.

### 4.5 Identity, arguments and recording

A transaction has a stable id, fixed by its module path and export name and unchanged across builds.

An argument is a number, a boolean, a string, or a **flat record** of those (for example `Result<string>` or `{ ax: number; ay: number }`). A flat record is split into scalars in the message queue and the transaction body reads its fields directly; the object never exists at run time. A nested structure or an array is passed as encoded text and built into a new value inside the body with `decode<T>`; passing it as an object is `PUI220`, a rule of speed, and in a permissive build the object travels in the message as it is. An argument that is not plain data — a function, a class instance, a draft — is `PUI221`, a rule of meaning: a message is data. This rule guarantees that every object entering the model was created by the transaction itself and is uniquely owned: an existing object passed in from outside is already shared, and the subtree that received it could never again be updated in place.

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

A handler body may call transactions (dispatch), call handler props, assign local transients, compute scalars with `const` (calls to helpers and ordinary functions included), and use `if` and `else`. Its expressions may use the event arguments, local transients, and scalars and strings from the view's scope. Anything else is `PUI401`, a rule of speed: the handler cannot be hoisted, and in a permissive build it is an ordinary closure.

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

A prop is a scalar, a string, a `Focus<T>`, a handler or a `Slot`; it may also be a shared value or a derived value of any type, which is not compared and follows the dirty bits of what it was computed from. The parameter may be destructured. A component may be a function declaration or an arrow function. The root view is a function of the model, `(m: Focus<Model>) => Element`.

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

- **A derived value** is a `const` in the body. The compiler finds the model paths it depends on and recomputes it only when one of them is dirty. No annotation is needed. It may be any JavaScript value — a number, a string, an array or an object computed by ordinary code — and is cached with the instance. It is not part of the model, and after a restore it is simply computed again.
- A view is pure: it dispatches no transaction, writes no state and touches no port. A helper called from a view is pure too, and the compiler checks this along the call graph through every application module (`PUI301`, a rule of meaning). An ordinary function is pure by promise (6.5).

### 6.3 Reading the model in a view

In a view the model is a read-only borrow. A view may:

- read properties and indices: `m.a.b`, `m.items[i]`, `m.items.length`;
- pass a model slice to a helper of an application module (at most eight parameters) or to a child component;
- use the functions below on a model array. They are imported from `perceus-ui` and compiled to loops that only borrow; a predicate or key function is an arrow written in place and creates no closure.

| Function | Result |
| --- | --- |
| `some(a, p)`, `every(a, p)`, `includes(a, v)`, `indexOf(a, v)` | a boolean or an index |
| `find(a, p)`, `findIndex(a, p)` | a read-only borrow of an element, or `null`; an index |
| `reduce(a, f, init)` with a scalar or string accumulator | a scalar or a string |
| `count(a, p)`, `sum(a, f)`, `min(a, f)`, `max(a, f)` | a number |
| `select(a, { where?, order? })` | an index view, which can only be given to `<For>` or used again as the input of one of these functions |

**A standard method keeps its standard meaning.** `m.items.filter(p)` in a view is `Array.prototype.filter`; the compiler never turns a standard method into a loop and never fuses a chain of them ([Design D19](design.md#d19-standard-methods-are-not-reinterpreted)). On an array of the linear tree that call makes the array and its elements shared, so it is a rule of speed, and the suggested fix is the function above with the same name. On a shared island (3.6) or on a derived value it is an ordinary call with no finding.

| Form | Diagnostic | Class | Write instead |
| --- | --- | --- | --- |
| a write through a `Focus`: an assignment, `a.sort()`, `a.reverse()`, `a.push(…)` | `PUI311` | meaning | a transaction; for a sorted order, `select(a, { order })` |
| a standard array method on an array of the linear tree: `a.map(…)`, `a.filter(…)`, `a.some(…)`, `a.find(…)`, `a.slice()`, `a.concat()`, spread `[...a]` | `PUI310` | speed | the function of the same name; `<For where order>`, `select`, `count` |
| `JSON.stringify`, `Object.keys` or `for…in` on the linear tree | `PUI120` | speed | `encode`, or name the fields |
| an object of the linear tree handed to an ordinary function | `PUI111` | speed | pass scalars, read from a shared island, or pass `share(x)` |
| an object of the linear tree stored in a local transient or captured in a closure | `PUI312` | speed | store its key or a scalar field |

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

### 6.5 Calling ordinary JavaScript

A view, a helper, a handler and a transaction may call a function of an ordinary module (section 2) directly and use its result at once. No port is involved.

```tsx
import { relativeTime } from "./dates.plain";     // ordinary TypeScript, outside the dialect
import { fuzzy } from "fuzzy-match";               // a package

interface Contact { id: number; name: string }
interface Model { directory: Shared<Contact[]>; lastSyncMs: number; nowMs: number }

function Contacts(props: { m: Focus<Model> }) {
  const { m } = props;
  const ui = local({ query: "" });
  const hits = fuzzy(m.directory, ui.query);       // any value; computed again when either input changes
  return (
    <View>
      <Text>{relativeTime(m.lastSyncMs, m.nowMs)}</Text>
      <TextInput value={ui.query} onInput={(v) => { ui.query = v; }} />
      <For each={hits} key={(c) => c.id}>
        {(c) => <Text onPress={() => openContact(m, c.id)}>{c.name}</Text>}
      </For>
    </View>
  );
}
```

- **Arguments.** Scalars, strings, shared values and derived values pass freely. An object of the linear tree does not pass a strict build (`PUI111`), because the callee could keep it. Either the data is a shared island to begin with, as `directory` is here, or the call site passes a copy: `const names = share(m.contacts)` is made again only when `m.contacts` changes.
- **Results.** Any value. In a view the result is a derived value or goes straight into a binding. In a transaction it is used as a scalar or a string, stored in an island with `share`, or copied into the linear tree with `pack<T>`.
- **Purity is a promise.** The function gives the same result for the same arguments and changes nothing the application can see. The compiler cannot check an ordinary module. It rejects the impure builtins it knows of wherever an application module uses them (`PUI214`, `PUI301`), and the promise itself is checked by replay ([10.3](#103-replay-and-tests)).
- **Cost.** An ordinary call is an ordinary call. What it allocates is managed by the collector. A derived value is computed again only when a path it reads is dirty, so the cost follows changes and not frames; the build report lists every call site and what it depends on. Something that changes every frame should not depend on one.
- **Not a port.** Ports are for input and output. Computation is called.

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
- `each` may also be a shared array or a derived array. A row is then a plain value and not a `Focus<T>`: a handler passes its key to a transaction, and when the array is replaced every row is evaluated again, with the slot comparison still deciding what reaches the host.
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

- A field is a number, a boolean, a string or a union of string literals. Any other type is `PUI320`, a rule of speed: the slot banks hold numbers and strings.
- Every component instance has its own, including each row of a list. It is discarded when the instance unmounts, and kept while a `keepAlive` branch is hidden.
- It is written only in handlers of the same component. A subscription function or a transaction cannot read it.
- The test: if it should survive an unmount, or another component, a subscription or a transaction needs to read it, it belongs to the model.

## 10. Effects: ports and commands

A port is the way to the outside world: input and output, time, randomness, anything that takes time or can fail for reasons outside the program. Computation is not an effect. A pure function of ordinary JavaScript is called directly (6.5).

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

In a replay no port runs: commands are discarded and the recorded deliveries are injected at their original frame numbers. A test host implements ports with doubles and can assert which commands were emitted. The test host also replays every tape it records and compares the model and the scene frame by frame; a difference points at an ordinary function that is not pure, or at an effect that went around a port. `fx.run(() => …)` remains as an escape hatch; it cannot be replayed and is an error in a strict build (`PUI601`).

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
- **Variants.** `focus:` and `active:`, switched natively by the host. `hover:` and any variant not listed are errors (`PUI501`, a rule of meaning).
- **Conditional class names.** A ternary or `cx("base", cond && "extra")`, each branch a complete literal. The compiler enumerates every combination and gives each a style id; more than 256 combinations is `PUI502`, a rule of speed (the reference backend resolves class strings as it runs), and the varying part should then move to `style`.
- **An unknown class name is a compile error** in every build (`PUI503`), with the closest valid name suggested.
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
- When a test ends, `mountTest` replays its own tape and fails if the model or the scene differs in any frame. This is how an ordinary function that is not pure is caught.
- Tests run permissive by default, so a test can be written before its application passes a strict build; `qjsc ui test --strict` runs them as a release would be built.

## 16. Dialect rules and diagnostic codes

Every rule belongs to one of two classes ([Design 5.3](design.md#53-two-classes-of-rule-one-switch)):

- a **rule of meaning** is an error in every build. Breaking one leaves the program without a defined meaning in this architecture, or takes away a guarantee the framework makes;
- a **rule of speed** is a finding. `qjsc ui check` lists it and the build report records it, with its position, what is lost and what to write instead. In a strict build, the default of `qjsc ui build`, it is an error. In a permissive build the program runs with its ordinary JavaScript meaning.

| Range | Scope | Rules of meaning | Rules of speed |
| --- | --- | --- | --- |
| `PUI1xx` | model types and ownership | `103` the model is not plain data | `101` optional field; `102` too many fields; `104` index signature or mapped type; `105` tuple; `107` typed-array field; `110` a value in the linear tree that is in two places or is not known to be new; `111` an object of the linear tree handed to ordinary code; `120` an operation on the linear tree that destroys its layout |
| `PUI2xx` | transactions | `201` not at module top level; `211` `async`; `214` direct effect; `215` a draft used after its transaction; `221` an argument that is not plain data | `210` `try`; `212` a closure captures the draft; `213` native method on a draft; `220` an argument that is not a scalar, string or flat record |
| `PUI3xx` | views | `301` a view or its helper is not pure; `311` a write through a `Focus` | `310` a standard array method on an array of the linear tree; `312` a reference into the linear tree escapes; `320` a local transient that is not a scalar or a string |
| `PUI4xx` | handlers | `402` dispatch in a view body; `403` handler prop called in a view body | `401` a handler body that cannot be hoisted |
| `PUI5xx` | styles | `501` unsupported variant; `503` unknown class name | `502` too many conditional combinations |
| `PUI6xx` | effects and subscriptions | `610` subscription in a loop without a key; `620` undeclared capability | `601` `fx.run` |
| `PUI7xx` | modules | `701` module-level mutable binding; `710` circular import; `720` dynamic import | — |
| `PUI8xx` | ownership and budgets | — | `801` a step cannot be planned as an in-place update, or a view as a read-only borrow; `802` a function exceeds a code-generation limit and cannot be split |

Two entries need a word. `PUI601` is in the second column for a reason of its own: `fx.run` costs the replay of that one effect, not speed. `PUI810`, merged dirty bits, is a note in the report of every build and never an error.

Every diagnostic carries: the code and its class, the file and the line and column range in the original source, one sentence on the cause, a change that can be applied as written, and a link to the relevant section of this page.
