# Perceus-UI guide for React, Solid, and Svelte developers

Perceus-UI uses standard TypeScript, TSX, and Tailwind utility classes, so your components look immediately familiar. However, its execution model is fundamentally different: **there is no virtual DOM and no runtime signal graph**. Instead, one linear model tree is updated in place via Perceus reference counting, while the compiler statically routes dirty bits to flat typed-array slot caches.

---

## 1. Concept mapping

| Need | React | Solid | Svelte 5 | Perceus-UI |
| --- | --- | --- | --- | --- |
| Persistent app state | `useReducer` / Zustand / Redux | `createStore` | `$state` in module | One root `interface Model` + `tx(...)` transactions |
| Ephemeral UI state (open, draft, scroll) | `useState` | `createSignal` | `$state` in component | `const ui = local({ open: false })` (scalars & strings only) |
| High-rate numeric buffers (FFT, IMU, particles) | `useRef(new Float32Array)` | mutable ref | plain typed array | `export const bins = buffer(Float32Array, 64)` |
| Derived values | `useMemo` | `createMemo` | `$derived` | Plain `const left = count(m.items, ...)` in component body; any value, including the result of an ordinary function |
| Side effects & I/O | `useEffect` | `createEffect` / `createResource` | `$effect` | Typed `port(...)` (`fx.send`, `fx.request`) + `subscriptions(m, sub)` |
| Existing libraries and pure computation | import and call | import and call | import and call | Import and call, from views and transactions; data they must hold lives in a `Shared<T>` field; `share(x)` and `pack<T>(x)` cross between the model's linear tree and ordinary values |
| Timers & listeners | `useEffect` + cleanup | `onCleanup` | `$effect` teardown | Declarative `sub.every`, `sub.after`, `sub.button`, `sub.listen` |
| Conditional rendering | `{cond && <A/>}` / ternary | `<Show>`, `<Switch>` | `{#if}` | `<Show keepAlive?>`, `<Switch><Match>`, `{cond ? <A/> : <B/>}`, early-return `switch` |
| Keyed lists | `{items.map(x => <Row key={x.id}/>)}` | `<For each={items}>` | `{#each items as x (x.id)}` | `<For each={m.items} key={x => x.id} where={...} order={...}>` |
| Fixed-size index lists | `{arr.map((v, i) => ...)}` | `<Index each={arr}>` | `{#each arr as v, i}` | `<Index each={bins}>` |
| Children & render props | `children` / render prop | `children` | `{@render snippet()}` | `Slot` and `Slot<[A, B]>` (inlined at compile time, zero closures) |
| Serialization | `JSON.stringify` | `JSON.stringify` | `JSON.stringify` | Generated borrowing `encode(m)` and `decode<T>(text)` |

---

## 2. Five rewrites to remember

None of these rewrites is needed to get a program running. Rewrites 1, 2 and the `JSON.stringify` part of 4 concern **rules of speed**: without them the code is correct, `qjsc ui dev` runs it on the reference backend and lists it as a finding, and `qjsc ui build`, which is strict, rejects it. Rewrites 3, 5 and the rest of 4 concern **rules of meaning** and are errors in every build.

### Rewrite 1: Replace `items.filter(...).map(...)` with `<For where order>`

A standard array method on a model array is the builtin and is never rewritten by the compiler. It creates extra references to model objects (`PUI310`), disabling Perceus in-place reuse for them. The operations that only borrow are `<For where order>` and the functions `some`, `find`, `count`, `select` and the rest.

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

### Rewrite 4: Replace direct mutations or `Date.now()` with named `tx(...)` and ports

Transactions look like Immer drafts (`d.count += 1`, `d.items.push(...)`), and the compiler lowers them into proven functional-but-in-place (`FBIP`) bytecode. Never call `Date.now()`, `Math.random()`, or `JSON.stringify(d)` inside a `tx`:

```ts
export const addLap = tx((sw: Draft<StopwatchSlice>, nowMs: number, fx: Fx) => {
  sw.laps.push({ id: sw.nextLapId, elapsedMs: nowMs - sw.startedAtMs });
  sw.nextLapId += 1;
  fx.send(Buzzer.beep(1200, 40));
});
```

### Rewrite 5: Eliminate module-level `let`

If you reach for `let isDragging = false` at module top level (`PUI701`):
- If it belongs to one widget's visual interaction, use `const ui = local({ dragging: false })`.
- If it affects business logic, navigation, or subscriptions, put it in `Model`.
- If it is a 64-float audio/sensor buffer, use `export const wave = buffer(Float32Array, 64)`.
- If it wraps a native OS/hardware handle, put it in a `.host.ts` port implementation module.
