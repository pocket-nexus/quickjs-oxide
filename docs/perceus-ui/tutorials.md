# Perceus-UI tutorials

This guide walks through the graded tutorials in `examples/perceus-ui/tutorials/` and the complete **M5Stack StopWatch factory application** in `examples/perceus-ui/stopwatch-factory/`. Every example compiles with `qjsc ui build`, passes `qjsc ui check` with zero errors, and runs deterministically on the Rust headless hosts and the StopWatch guest.

---

## 1. Counter (`01-counter.tsx`)

The minimal application: one `Model` interface, three `tx` transactions, and a pure `View` projection.

```tsx
import { defineApp, tx, type Draft, type Focus, View, Text } from "perceus-ui";

interface Model {
  count: number;
}

export const init = (): Model => ({ count: 0 });

export const increment = tx((m: Draft<Model>) => { m.count += 1; });
export const decrement = tx((m: Draft<Model>) => { m.count -= 1; });
export const reset = tx((m: Draft<Model>) => { m.count = 0; });

function App(m: Focus<Model>) {
  return (
    <View class="flex flex-col items-center justify-center w-full h-full bg-slate-950 gap-4">
      <Text class={m.count >= 0 ? "text-4xl font-bold text-emerald-400" : "text-4xl font-bold text-rose-400"}>
        {`${m.count}`}
      </Text>
      <View class="flex flex-row gap-3">
        <View class="px-4 py-2 rounded-lg bg-slate-800 active:bg-slate-700" onPress={() => decrement(m)}>
          <Text class="text-white">-</Text>
        </View>
        <View class="px-4 py-2 rounded-lg bg-slate-800 active:bg-slate-700" onPress={() => reset(m)}>
          <Text class="text-slate-300">Reset</Text>
        </View>
        <View class="px-4 py-2 rounded-lg bg-emerald-600 active:bg-emerald-500" onPress={() => increment(m)}>
          <Text class="text-white">+</Text>
        </View>
      </View>
    </View>
  );
}

export default defineApp({ init, view: App });
```

### What happens under the hood

- `Model` becomes a 1-slot `PackedStruct`.
- `increment` compiles to an in-place reuse update; no heap object is allocated per press.
- Both branches of the conditional `class={m.count >= 0 ? ... : ...}` are numbered at compile time; at run time only an integer `styleId` slot is compared and sent via `ui.setStyle`.
- `{`${m.count}`}` caches `m.count` in a `Float64Array` number slot (`NUMS`), formatting and calling `ui.setText` only when the number actually changes.

---

## 2. To-Do list with local transient draft and persistence port (`02-todo.tsx`)

Introduces four everyday needs:
- **Component-local transient state** (`local({ text: "" })`) for the text box draft before submission;
- **Derived scalar counts** (`count(m.items, (it) => !it.done)`) expanded into a zero-allocation borrowing loop;
- **Keyed lists with non-materializing filtering** (`<For each={m.items} key={(it) => it.id} where={...}>`);
- **Typed command ports** (`Kv.put("todos", encode(m.items))`) using the compiler-generated borrowing `encode` codec instead of `JSON.stringify`.

Toggling a single item dispatches `(TX_TOGGLE, lens=items, rowKey=item.id, rowHint)`. In `step`, `m.items.with(idx, ...)` mutates the unique array and unique `Todo` struct in place and pushes `idx` into the dirty-row buffer; in `view`, only that single row's `patch` function runs!

---

## 3. Tabs, dialogs, and the component kit (`03-tabs-dialog.tsx`)

Demonstrates:
- `Tabs` from `perceus-ui/nav` switching sub-views with `keepAlive` so hidden tabs detach via `ui.removeChild` without destroying native nodes or losing local transient state;
- `Accordion` using per-instance `local({ open: false })`;
- `Modal` / `Portal` mounting an overlay dialog into the top layer with `FocusScope` confining directional navigation;
- `Button`, `Toggle`, and `Slider` from `perceus-ui/kit`.

---

## 4. Virtual clock timers and hardware buttons (`04-timer-subs.tsx`)

Demonstrates declarative subscriptions (`subscriptions(m: Focus<Model>, sub: Sub)`):
- `sub.button("A", () => toggleRun(m))` binds hardware key edges;
- `if (m.running) sub.every(16, (now) => tick(m, now))` activates a 60 Hz timer only while running. When `m.running` becomes `false`, the subscription disappears on reconcile, `post()` returns `wake = -1`, and **the host skips idle frames completely without entering JavaScript**.
- `sub.after(2500, () => clearToast(m), { restartOn: m.toastSeq })` automatically resets a one-shot toast dismissal timer whenever `toastSeq` increments.

---

## 5. Asynchronous requests, discriminated unions, and `ErrorBoundary` (`05-async-ports.tsx`)

Demonstrates:
- Modeling remote or storage queries with `AsyncData<Hit[]>` (`idle` | `loading` | `ready` | `error`);
- `sub.task(Search.query(m.term), (res) => onResults(m, res), { restartOn: m.term })` canceling stale in-flight requests automatically when `m.term` changes;
- Narrowing discriminated unions cleanly with early-return `switch (r.status)` in a component, compiled into a branch region;
- Wrapping untrusted subtrees in `<ErrorBoundary fallback={<Text>Recovered</Text>}>`.

---

## 6. Stack navigation (`06-navigation.tsx`)

Demonstrates `Nav<Route>`, `push`, `pop`, `top`, and `<Stack nav={m.nav} keepAlive={2}>` from `perceus-ui/nav`:
- Navigation history is ordinary data inside `Model`, so checkpoints and hot reload (`qjsc ui dev`) preserve the exact navigation stack with zero extra router state.
- `Slot<[route: Focus<Route>]>` passes a read-only borrow of the active route directly into the page switch without creating a closure at run time.

---

## 7. High-frequency numeric workspaces (`07-spectrum-workspace.tsx`)

Demonstrates `export const spectrum = buffer(Float32Array, 32)` paired with `<Index each={spectrum}>`:
- Large numeric arrays (FFT bins, IMU rings, particle coordinates) stay outside the `PackedStruct` tree in fixed-length typed arrays declared at module top level.
- Transactions update `spectrum[i]` in place and set `spectrum`'s dirty bit; `<Index>` updates each bar's dynamic `style={{ height: val, translateY: 120 - val }}` via `NUMS` slot comparisons with **0 bytes allocated per frame**.

---

## 8. Shared islands and ordinary TypeScript modules (`08-shared-outlets.tsx`)

Demonstrates the three D18 outlets between the linear model tree and ordinary TypeScript (`08-shared-helpers.ts`):
- `Shared<DirectoryEntry[]>` and `Json` fields stay collector-managed outside `PackedStruct`, so `searchDirectory` calls standard `.filter()`, `.map()`, and `.sort()` directly with no special file suffix.
- `share(...)` crosses from plain data into a `Shared<T>` island; `pack<PinnedNote[]>(...)` validates and packs plain data into a linear `Model` array.
- `<For each={matches} key={(m) => m.id}>` renders a derived array returned by an ordinary module alongside linear `<For each={m.notes}>` rows.

---

## 9. Complete acceptance app: M5Stack StopWatch factory (`stopwatch-factory/`)

Located at `examples/perceus-ui/stopwatch-factory/`, built for the 466×466 round AMOLED StopWatch:
- Apps: Launcher with status bar, FluidBox, Alarm Clock, four Watch Faces, 60 Hz Stopwatch with split laps, Badge, IMU, FFT spectrum, Lucky Wheel and Setup.
- `model.ts` declares one slice per concern (`clock`, `settings`, `stopwatch`, `alarm`, ...), with string-literal unions for every finite state and `T | null` for optional values.
- `system.ts` holds the app-wide transactions (going home, the 1 Hz tick, the alarm screen); each file in `apps/` holds one app's transactions, view, and per-page subscriptions; `app.tsx` routes pages with a `switch` and delegates `subscriptions` to each app.
- Particles and spectrum bars live in `buffer(Float32Array, n)` workspaces (`workspaces.ts`) drawn with `<Index>`; hardware is reached through the ordinary TypeScript `pak_bridge.ts` module.
- Build, test, and pack in three commands:
  ```sh
  qjsc ui check examples/perceus-ui/stopwatch-factory/app.tsx
  qjsc ui test examples/perceus-ui/stopwatch-factory
  qjsc ui build examples/perceus-ui/stopwatch-factory/app.tsx -o target/stopwatch-ui
  ```
