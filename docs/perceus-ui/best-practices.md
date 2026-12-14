# Perceus-UI best practices

This guide collects the practical patterns that keep Perceus-UI applications **zero-GC in steady state**, clean under `qjsc ui check --strict` and `qjsc ui build`, and fast on constrained embedded hosts (such as the M5Stack StopWatch) as well as desktop and browser simulators.

Every pattern below is verified against the graded tutorials in `examples/perceus-ui/tutorials/`, the cross-framework benchmark workloads in `examples/perceus-ui/benchmarks/`, and the complete 9-app `examples/perceus-ui/stopwatch-factory/` acceptance application.

For the full language specification see [Programming model](programming-model.md); for diagnostic codes see [Diagnostics manual](diagnostics.md).

---

## 1. Choose the right home for each kind of state

Perceus-UI intentionally gives different kinds of state different storage instead of forcing everything into one reactive graph. Picking the right home up front avoids almost all findings and unnecessary allocations.

| State kind | API | Tracked by view? | Saved in checkpoints / reload? | Best for |
| --- | --- | --- | --- | --- |
| **Linear model slice** | Fields of `interface Model` | Yes (per-path dirty bits) | Yes (`encode`/`decode`) | Persistent application state, navigation stack, bounded lists, finite modes |
| **Shared island** | `Shared<T>`, `Shared<Json>` | Yes (whole-field dirty bit) | Plain data yes (`PUI130` for classes/fns) | Parsed documents, external npm data, tables passed to ordinary `.filter`/`.map`/`.sort` |
| **Numeric workspace** | `const buf = buffer(Float32Array, N)` | Yes (per-buffer dirty bit) | Yes | 60 Hz physics particles, FFT spectra, waveforms, chart histories |
| **Component-local transient** | `const ui = local({ ... })` | Yes (per-instance slots) | No (reset on unmount; kept across `keepAlive`) | Unsubmitted text drafts, accordion open/closed flags, local UI toggles |
| **Derived value** | `const x = ...` in component body | Follows source dirty bits | No (recomputed when inputs dirty) | Counts, formatted labels, filtered search matches from `Shared<T>` |
| **Static lookup table** | Module-level `const` / `const lut = new Float32Array(N)` | No (never mutates) | No (rebuilt at boot) | Precomputed trig tables, app catalogs, constant themes |
| **Module-level mutable cache** | Module-level `let` / host bridge | No (`PUI301` if read in view) | No | Hardware bridge mirrors (`pak_bridge.ts`), texture handles, external library instances |

### Rules of thumb

- **Write ordinary helper modules as regular `.ts` files — do not use `.plain.ts`.** Under D18–D21, ordinary TypeScript (`Map`, `RegExp`, `.filter`/`.map`/`.sort`, hardware bridge caches) lives in standard `.ts` files (see `examples/perceus-ui/tutorials/08-shared-helpers.ts` and `examples/perceus-ui/stopwatch-factory/pak_bridge.ts`). The legacy `.plain.ts` filename suffix is deprecated and unnecessary because ownership is declared on the data (`Shared<T>` vs linear tree), not on filenames.
- **If it mutates at 60 Hz and has N numeric elements**, put it in a top-level `buffer(Float32Array, N)` workspace — never inside `Model` (`PUI107`).
- **If it is a read-only constant table** (such as precomputed radial bar angles/unit vectors in `stopwatch-factory/workspaces.ts`), use a plain `const Float32Array` rather than `buffer(...)` so it does not consume dirty-bit budget (`PUI810`) or checkpoint bytes.
- **If an npm package or ordinary TS helper needs to walk or retain a collection**, declare that field `Shared<T>` instead of calling `share(...)` on a linear slice every frame.
- **Never store a linear model reference in `local(...)` or a closure** (`PUI312`). Store its scalar ID (`selectedId: number | null`) and look it up during view evaluation with `find(m.items, (it) => it.id === ui.selectedId)`.

---

## 2. Design clean, zero-GC `Model` slices

### Keep the linear tree strictly packed

- Replace optional properties (`bio?: string`, `PUI101`) with explicit nullable types (`bio: string | null`).
- Use **string-literal unions** (`type Status = "idle" | "running" | "paused"`) and **discriminated unions** (`AsyncData<T>`, `Route`) instead of magic numbers or `-1` sentinels.
- Keep each `interface` well under the 64-field `PackedStruct` limit (`PUI102`) by grouping fields into domain slices (`clock`, `power`, `settings`, `stopwatch`, `alarm`).
- Never place `Map`, `Set`, `Date`, `RegExp`, class instances, tuples, or index signatures directly in the linear tree (`PUI103`–`PUI105`); store epoch timestamps as `number`, named structs for pairs, or wrap arbitrary external structures in `Shared<T>`.

### Give every `<For>` list a monotonic ID counter

Always store a `nextId: number` counter next to mutable arrays (`items: Todo[]`, `laps: Lap[]`, `notes: PinnedNote[]`) and assign fresh keys on every push or batch import:

```ts
export const importNotesBatch = tx((m: Draft<SharedOutletsModel>, rawLine: string) => {
  const parsed = pack<PinnedNote[]>(parseBatchLines(rawLine));
  for (const note of parsed) {
    m.notes.push({
      id: m.nextNoteId,
      text: note.text,
      pinned: note.pinned,
    });
    m.nextNoteId += 1;
  }
});
```

This guarantees two things at once:
1. `<For key={(n) => n.id}>` never encounters duplicate keys across repeated imports or deletions.
2. Each pushed object is a fresh literal, preserving single-parent tree ownership (`I1`, no `PUI110`).

### Respect dirty-bit isolation (`PUI810`)

The compiler allocates dirty bits per field equivalence class (default budget: 62 classes per root domain). In large multi-app models (like `stopwatch-factory`), unrelated cold fields may be merged into parent classes (`note[PUI810]`, always safe under invariant `I7`). To keep hot 60 Hz pages fast:

- Isolate hot per-frame fields in their own sub-slice (`stopwatch`, `imu`, `fft`, `wheel`) or `buffer(...)` workspace.
- Avoid putting unrelated static config fields in the same sub-slice as 60 Hz counters.
- Prefer slicing transactions to the narrowest sub-slice they need (next section).

---

## 3. Write zero-allocation transactions (`tx` and `update`)

### Target the narrowest `Draft<S>` slice

When a transaction only updates one item or one sub-slice, take `Draft<Item>` or `Draft<Slice>` instead of `Draft<Model>`:

```ts
// Good: only marks the single Todo row dirty and patches that row alone
export const toggle = tx((t: Draft<Todo>) => {
  t.done = !t.done;
});

// Good: 60 Hz tick only touches StopwatchState
export const advanceStopwatch = tx((sw: Draft<StopwatchState>, dtMs: number) => {
  if (sw.status === "running") {
    sw.elapsedMs += dtMs;
  }
});
```

Row-targeted dispatches (`onPress={() => toggle(item)}`) also carry the row's key in the message queue: if the row was deleted earlier in the same tick, the stale message is safely dropped.

### Mutate scalar fields in place on hot ticks

In 60 Hz or 1 Hz transactions, update scalar fields of nested structs directly instead of replacing the entire nested struct with a freshly allocated object literal:

```ts
// Prefer in-place scalar writes on hot ticks (0 object allocations):
export const sampleImu = tx((m: Draft<Model>) => {
  pollBoardBridge();
  const imu = m.imu;
  const x = hwAx();
  const y = hwAy();
  const z = hwAz();
  imu.accel.x = x;
  imu.accel.y = y;
  imu.accel.z = z;
  // ...
});

// Avoid allocating `{ x, y, z }` 60 times per second:
// imu.accel = readAccel();
```

Replacing a whole subtree (`m.results = { status: "ready", data }`) is completely idiomatic for low-frequency transitions (state-machine switches, dialog opens, search responses), where readability and discriminated-union transitions matter most.

### Use linear `Draft<T[]>` operations

Never call standard mutating/copying JS array methods (`filter`, `map`, `slice`, `sort`) on a `Draft<T[]>` (`PUI213`). Use the linear operations compiled directly to in-place VM ops:

- Append / remove: `push(v)`, `pop()`, `unshift(v)`, `shift()`, `insert(i, v)`, `removeAt(i)`, `removeWhere((it) => ...)`
- Reorder / bound: `swap(i, j)`, `move(from, to)`, `sortBy((it) => it.key)`, `truncate(maxLen)`, `clear()`
- Move between lists without cloning: `m.done.push(m.todo.removeAt(i))`
- Duplicate explicitly only when needed: `clone(item)`
- Bound ring logs/lap lists in place with `truncate(MAX_ITEMS)` (see `benchmarks/stats.tsx` and `stopwatch-factory/apps/stopwatch.tsx`).

### Cross boundaries cleanly (`encode`, `decode`, `share`, `pack`)

- **Persistence**: Always use `encode(slice)` and `decode<T>(text)` — never `JSON.stringify(m)` (`PUI120`), which inflates `PackedStruct` instances into dictionary objects permanently.
- **Scalars and strings do not need `pack`**: `string`, `number`, and `boolean` are already immutable/scalar values; reserve `pack<T>(x)` for structured objects or arrays coming from ordinary JavaScript (`parseBatchLines`, npm libraries) into the linear tree.
- **Keep `tx` synchronous and exception-free**: Never use `async`/`await` (`PUI211`) or `try`/`catch` (`PUI210`) inside `tx`. Validate preconditions with `if`, move fallible async I/O into `fx.request` or `sub.task`, and model outcomes with `Result<T, E>` and `AsyncData<T>`. `Date.now()` and `Math.random()` are allowed directly (D20); `nextRandom` is purely optional when you want a deterministic seeded sequence for benchmarks or tests.

---

## 4. Build 60 Hz visualizations with workspaces, `<Index>`, and `ui.setMesh`

### Numeric workspaces + `<Index>`

For bar charts, spectra, particle fields, and waveforms:

1. Declare fixed-length typed arrays at module top level: `export const spectrum = buffer(Float32Array, 32)`.
2. Update elements in place inside a transaction (`spectrum[i] = blended`).
3. Render with `<Index each={spectrum}>` and drive per-frame geometry through dynamic numeric `style={{ height, translateX, translateY, rotate, scale, opacity }}`.

The runtime caches each numeric prop in a typed `NUMS` slot and only calls `ui.setProp` when the number actually changes, keeping steady-state frames at **0 bytes allocated and 0 GC collections**.

### Precompute invariant geometry outside the frame loop

Do not repeat constant trigonometry or lookup math for every element inside a 60 Hz `<Index>` render body. Precompute unit vectors once at boot into module-level `const Float32Array` tables (as in `stopwatch-factory/workspaces.ts` + `apps/fft.tsx`):

```ts
// workspaces.ts — constant lookup tables, initialized once
export const fftAngle = new Float32Array(FFT_BARS);
export const fftUnitX = new Float32Array(FFT_BARS);
export const fftUnitY = new Float32Array(FFT_BARS);

// apps/fft.tsx — zero trig calls during 60 Hz view patch
style={{
  width: len,
  translateX: len * fftUnitX[i]!,
  translateY: len * fftUnitY[i]!,
  rotate: angle,
}}
```

### Take advantage of `TypedArray` fast paths and `ui.setMesh`

- `quickjs-oxide` caches `TypedArray` views inline against `Heap::buffer_epoch` and inlines hot element loads/stores for `Float32Array`, `Float64Array`, `Int32Array`, and `Uint8Array` (as well as `a[i++]` loops). Prefer fixed-length `Float32Array`/`Uint8Array` buffers over nested JS object arrays for vertex warps, audio DSP, and physics loops.
- When rendering deformed 2D textured meshes (such as Live2D sprites or custom deformable quads), submit vertex/UV/index buffers directly via `ui.setMesh(nodeId, textureHandle, meshBytes)` on a single node instead of spawning hundreds of `<View>` elements. See [Protocol](protocol.md#1-host-operations) and [Host integration](host-integration.md) for the binary mesh payload format.

---

## 5. Write idiomatic views, lists, and styles

### Follow the component body structure

Keep every component in the standard 3-part order:
1. `local(...)` transient declarations
2. `const` derived values
3. `if`/`switch` early returns (preferred for discriminated unions so TypeScript narrows each branch) or `return <JSX />`

### Never build JSX as ordinary JS values

- Never write `m.items.map((it) => <Row item={it} />)` (`PUI330`, error). Always use `<For each={...} key={...}>` for keyed lists and `<Index each={...}>` for fixed-length numeric/positional arrays.
- Use `<For>`'s built-in `where` and `order` props (or `select(arr, { where, order })`) instead of `.filter()` / `.sort()` in views (`PUI310`, `PUI311`).
- For scalar aggregates over linear arrays, import the borrow-only combinators from `perceus-ui`: `count`, `sum`, `min`, `max`, `some`, `every`, `includes`, `indexOf`, `find`, `findIndex`, `reduce`. (On `Shared<T>` arrays or derived ordinary arrays, standard `.filter`/`.map`/`.find` are completely fine.)

### Use `keepAlive` deliberately

- Use `<Tabs keepAlive>`, `<Stack nav={m.nav} keepAlive={2}>`, or `<Show keepAlive>` when switching back and forth between screens whose `local(...)` transient state (filter toggles, open accordions, scroll positions) should survive detachment without destroying native scene nodes.
- Omit `keepAlive` for infrequent modal dialogs or heavy one-off views so their native nodes are reclaimed on unmount.

### Keep Tailwind classes finite and static; put continuous numbers in `style`

- Every static `class="..."`, ternary branch, or `cx(...)` combination is numbered at compile time into `styles.json`. Never interpolate unbounded numbers into `class` strings (`w-[${x}px]`); put continuous numeric properties in `style={{ width: x, translateX: dx }}`.
- Always include `flex` on containers that use `items-center` / `justify-center` (especially inside conditional `class={cond ? "..." : "..."}` branches) so flexbox alignment is identical across native PocketJS hosts and `perceus-ui/browser`.
- Never use `hover:*` (`PUI501`); devices use `active:*` and `focus:*` variants.
- Add stable `debugName="..."` attributes to interactive elements and key readouts so `mountTest` and headless conformance tests can target them without brittle coordinates.
- Wrap fallible or data-dependent panels in `<ErrorBoundary fallback={(msg) => ...}>`.

---

## 6. Subscriptions, idle-frame skipping, and ports

### Gate periodic timers so idle devices sleep at 0% JS CPU

The host calls `post()` at the end of every tick and skips entering JavaScript completely while `tick < wake` and no input arrives. Whenever a timer or animation is only needed in a specific state, **guard it with `if`**:

```ts
function subscriptions(m: Focus<Model>, sub: Sub) {
  sub.button("A", () => toggleRunning(m));
  if (m.running) {
    sub.every(16, (now) => tick(m, now));
  }
  if (m.bannerText !== null) {
    sub.after(2000, () => dismissBanner(m), { restartOn: m.bannerSeq });
  }
}
```

When `m.running` is `false` and `m.bannerText === null`, both subscriptions disappear, `post()` returns `wake = -1`, and idle frames execute **0 JS instructions**.

### Use `restartOn` for debouncing and stale-request cancellation

- `sub.after(delayMs, handler, { restartOn: m.seq })`: automatically resets a toast or auto-hide timer whenever `m.seq` changes.
- `sub.task(Port.query(trimmed), (res) => receiveResults(m, res), { restartOn: trimmed })`: automatically cancels stale in-flight requests when the query changes, guaranteeing out-of-order replies are ignored.

### Split subscriptions by active page

In multi-screen apps, delegate from root `subscriptions(m, sub)` via `switch (m.page)` to per-page helpers (`subscribeLauncher`, `subscribeStopwatch`, `subscribeFluid`, ...), so 60 Hz `sub.frame` loops only run while that page is on screen.

### Ports vs direct host bridges

- Use typed **`port(...)`** (`command`, `request`, `stream`) whenever an effect is asynchronous, cancelable, or needs clean test doubles in `mountTest(app, { ports: { ... } })` (see `02-todo.tsx` and `05-async-ports.tsx`).
- Use an ordinary TypeScript bridge module (like `stopwatch-factory/pak_bridge.ts`) when wrapping synchronous firmware globals (`globalThis.m5`, `globalThis.__pak`) with zero boilerplate.

---

## 7. Verification, build reports, and testing checklist

### Test at two layers

1. **Pure transaction tests** with `run(tx, model, ...args)` from `perceus-ui/test`: fast unit tests verifying state transitions and emitted `fx` commands without mounting a scene tree.
2. **Headless scene tests** with `mountTest(app, { ports, viewport, tickHz })`: verify rendered text, button/touch/gesture flows, `keepAlive` state preservation, `sub.task` cancellation, and idle frame skipping.

### Pre-release checklist

Run before shipping or merging any Perceus-UI application:

```sh
# 1. Fail on any finding (speed loss / copy fallback)
qjsc ui check --strict path/to/app.tsx

# 2. Build strict release image + styles + report
qjsc ui build path/to/app.tsx -o dist/

# 3. Run unit & headless scene tests
qjsc ui test path/to/app-dir
```

Inspect `dist/build-report.txt` and verify:
- `mode=strict, backend=optimized, findings=0`
- Zero unexpected `share`/`pack` crossings on hot paths
- Zero unexpected copying array ops in 60 Hz transactions
- Any `note[PUI810]` (merged dirty classes) only merges cold fields, not hot 60 Hz workspaces
- Steady-state ticks under `FlatBufferUiHost` report `0` GC collections and `0 B` freed garbage.
