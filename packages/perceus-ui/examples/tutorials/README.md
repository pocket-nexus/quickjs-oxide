# Perceus-UI v4 Tutorials

Classic beginner-to-intermediate web app tutorials written in **Perceus-UI v4 (Composable FBIP Elm)**. Every file is self-contained, compiles directly with `qjsc --ui`, and runs end-to-end assertions on `createTreeMockHost`.

| # | Example | Concepts Covered |
| --- | --- | --- |
| 01 | [`01_counter.tsx`](01_counter.tsx) | Immutable `Model`, `Focus<T>`, `defineTx` / `bindTx`, inline `$tx`, `tw()` conditional classes, `mountElmApp` |
| 02 | [`02_todo_app.tsx`](02_todo_app.tsx) | `<For each={$focus(...)} key>`, row-level zero-closure `$tx`, `txArrayPush` / `txArraySplice`, `<Show fallback>`, `createHistory` O(1) Undo/Redo, `runTxPure` unit testing |
| 03 | [`03_tabs_and_modal.tsx`](03_tabs_and_modal.tsx) | Reusable `<Card>` & `<Modal>` with zero-VNode `<Slot />`, `<Switch>` / `<Match>` tabs, `$focus` slices & `DirtyPathMask` O(1) subtree skipping |
| 04 | [`04_pomodoro_timer.tsx`](04_pomodoro_timer.tsx) | Zero-polling `subscriptions(state, sub)`: `sub.interval`, auto-cancelling `sub.timeout`, `sub.onKey`, and post-commit `fx.run` |
| 05 | [`05_async_search.tsx`](05_async_search.tsx) | `AsyncData<T>` 4-state UI (`idle`/`loading`/`ready`/`error`), 300ms `sub.timeout` debounce, and `sub.task` auto-aborting stale requests via `AbortSignal` |

## Compile & Run

Each tutorial compiles straight to `.oxc` bytecode with `qjsc --ui` and executes in `qjs`:

```sh
for f in packages/perceus-ui/examples/tutorials/*.tsx; do
  name=$(basename "$f" .tsx)
  cargo run --release -p quickjs-oxide-cli --bin qjsc -- --ui "$f" -o "/tmp/${name}.oxc"
  cargo run --release -p quickjs-oxide-cli --bin qjs -- "/tmp/${name}.oxc"
done
```
