# Perceus-UI guide for React, Solid, and Svelte developers

Perceus-UI uses standard TypeScript, TSX, and Tailwind utility classes, so your components look immediately familiar. However, its execution model is fundamentally different: **there is no virtual DOM and no runtime signal graph**. Instead, one linear model tree is updated in place via Perceus reference counting, while the compiler statically routes dirty bits to flat typed-array slot caches.

---

## 1. Concept mapping

| Need | React | Solid | Svelte 5 | Perceus-UI |
| --- | --- | --- | --- | --- |
| Persistent app state | `useReducer` / Zustand / Redux | `createStore` | `$state` in module | One root `interface Model` + `tx(...)` transactions |
| Ephemeral UI state (open, draft, scroll) | `useState` | `createSignal` | `$state` in component | `const ui = local({ open: false })` (scalars & strings in typed slots; any non-model value allowed) |
| High-rate numeric buffers (FFT, IMU, particles) | `useRef(new Float32Array)` | mutable ref | plain typed array | `export const bins = buffer(Float32Array, 64)` |
| Derived values | `useMemo` | `createMemo` | `$derived` | Plain `const left = count(m.items, ...)` in component body; any value, including the result of an ordinary function |
| Side effects & I/O | `useEffect` | `createEffect` / `createResource` | `$effect` | Called directly in handlers, callbacks and transactions (`await`, timers, host APIs); typed `port(...)` and `subscriptions(m, sub)` for sources with a lifetime |
| Existing libraries | import and call | import and call | import and call | Import any npm package that needs no DOM and call it, from views and transactions; data it must hold lives in a `Shared<T>` field; `share(x)` and `pack<T>(x)` cross between the model's linear tree and ordinary values; a library that changes by itself is connected with `sub.listen` |
| Timers & listeners | `useEffect` + cleanup | `onCleanup` | `$effect` teardown | Declarative `sub.every`, `sub.after`, `sub.button`, `sub.listen` |
| Conditional rendering | `{cond && <A/>}` / ternary | `<Show>`, `<Switch>` | `{#if}` | `<Show keepAlive?>`, `<Switch><Match>`, `{cond ? <A/> : <B/>}`, early-return `switch` |
| Keyed lists | `{items.map(x => <Row key={x.id}/>)}` | `<For each={items}>` | `{#each items as x (x.id)}` | `<For each={m.items} key={x => x.id} where={...} order={...}>` |
| Fixed-size index lists | `{arr.map((v, i) => ...)}` | `<Index each={arr}>` | `{#each arr as v, i}` | `<Index each={bins}>` |
| Children & render props | `children` / render prop | `children` | `{@render snippet()}` | `Slot` and `Slot<[A, B]>` (inlined at compile time, zero closures) |
| Serialization | `JSON.stringify` | `JSON.stringify` | `JSON.stringify` | Generated borrowing `encode(m)` and `decode<T>(text)` |

---

## 2. Five rewrites to remember

Rewrite 1 is required: an interface built as values is an error (`PUI330`). Rewrite 2 concerns a **finding**: without it the code is correct, `qjsc ui dev` runs it and lists what it costs, and `qjsc ui build`, which is strict, rejects it. Rewrites 3 to 5 are habits that fit the framework, not rules: timers in components, `Date.now()` and module-level variables are all allowed.

### Rewrite 1: Replace `items.filter(...).map(...)` with `<For where order>`

JSX is compiled to code that creates and patches nodes, and no renderer of element objects exists at run time, so a `map` that returns JSX is an error (`PUI330`); the diagnostic carries the rewrite. Separately, a standard array method on a model array is the builtin and is never rewritten by the compiler: it creates extra references to model objects (`PUI310`, a finding), disabling in-place reuse for them. The operations that only borrow are `<For where order>` and the functions `some`, `find`, `count`, `select` and the rest.

```tsx
// React — allocates 2 arrays + N VNodes every render:
{m.items.filter(it => !it.done).map(it => <Row key={it.id} item={it} />)}

// Perceus-UI — 0 allocations; borrows elements in place:
<For each={m.items} key={(it) => it.id} where={(it) => !it.done}>
  {(it) => <Row item={it} />}
</For>
```

### Rewrite 2: Replace optional `?` fields in `Model` with `T | null`

`PackedStruct` requires fixed slot presence (`PUI101`).

```ts
// Standard TS with optional key:
interface Profile { name: string; avatar?: string }

// Perceus-UI:
interface Profile { name: string; avatar: string | null }
```

### Rewrite 3: Replace `useEffect` timers/subscriptions with declarative `subscriptions(m, sub)`

Instead of manually starting and cleaning up timers inside components, state *what the app listens to right now* as a pure function of `Focus<Model>`:

```ts
function subscriptions(m: Focus<Model>, sub: Sub) {
  if (m.stopwatch.running) {
    sub.every(16, (now) => advanceClock(m.stopwatch, now));
  }
  sub.button("A", () => toggleStopwatch(m.stopwatch));
}
```

When `m.stopwatch.running` flips to `false`, the runtime cancels the timer automatically and tells the host it can sleep until the next hardware button press or touch!

### Rewrite 4: Change state in a `tx(...)`

Transactions look like Immer drafts (`d.count += 1`, `d.items.push(...)`), and the compiler lowers them into in-place updates. A transaction is synchronous; asynchronous work is written outside it and calls a transaction with the result. `Date.now()` and `Math.random()` are allowed; for a strict build avoid `JSON.stringify(d)` on the draft and use `encode`:

```ts
export const addLap = tx((sw: Draft<StopwatchSlice>, nowMs: number, fx: Fx) => {
  sw.laps.push({ id: sw.nextLapId, elapsedMs: nowMs - sw.startedAtMs });
  sw.nextLapId += 1;
  fx.send(Buzzer.beep(1200, 40));
});
```

### Rewrite 5: Give state the interface shows a tracked home

A module-level `let isDragging = false` is allowed, but the interface does not follow it: a view that reads it is not evaluated again when it changes (`PUI301`, a note).
- If it belongs to one widget's visual interaction, use `const ui = local({ dragging: false })`.
- If it affects what the application shows, navigation, or subscriptions, put it in `Model`.
- If it is a 64-float audio/sensor buffer, use `export const wave = buffer(Float32Array, 64)`.
- If nothing on screen depends on it — a cache, a device handle, a library instance — a module-level variable is the right place.
