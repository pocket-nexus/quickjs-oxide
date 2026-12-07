# `perceus-ui`

Composable FBIP Elm TypeScript/TSX UI framework co-designed with `quickjs-oxide`'s native Rust UI compiler (`qjsc --ui` / `quickjs_oxide::engine::api::ui`), Perceus reference-counting planner, `PackedStruct` (`0xFFFF`) slab allocator, and unboxed `: f32` / `Float32Array` register opcodes.

## Architecture (Composable FBIP Elm v4)

Instead of runtime Signal/Fiber graphs (`Owner <-> Computation <-> Signal`), Virtual DOM allocation, or `Proxy`-wrapped mutable stores, `perceus-ui` unifies Elm's single immutable `Model` guarantees with Functional-But-In-Place (FBIP) hardware-speed updates:

1. **Optical `Focus<T>` Lenses & Pure `$tx` / `defineTx` / `bindTx` Transitions (`kernel.ts` + `compiler/ui/elm.rs`)**:
   - Sub-components receive read-only `Focus<SubState>` (`DeepReadonly<SubState>` at the TypeScript level, erased at compile time to borrowed `SubState` registers with `TREE_BORROW` — zero wrapper objects).
   - Developers write concise imperative draft blocks (`defineTx((d: Draft<Slice>, delta: number, fx: Fx) => { d.count += delta; })` or inline `onPress={$tx(s, d => { d.open = !d.open; })}`), which the Rust compiler lowers into single-spread Perceus-FBIP functional reducers (`ReuseSpreadLit`, `ReusePackedStruct`, `ReuseArrayWith`) and a typed linear `__step_elm_app_N` dispatcher (`rc == 1`, zero steady-state heap allocation).
   - Variable-length array mutations (`push` / `pop` / `splice`) cleanly degrade to immutable copy helpers (`txArrayPush` / `txArrayPop` / `txArraySplice`), and `createHistory<S>()` provides O(1) Perceus CoW Undo/Redo snapshots.
   - Functions annotated with `: f32` and `Float32Array` compile directly to unboxed IEEE-754 binary32 VM register instructions (`*F32`, `GetF32Elem`, `SetF32Elem`).
2. **Event-Driven Subscriptions (`SubBuilder` / `SubManager`)**:
   - `subscriptions(state: Focus<AppState>, sub: SubBuilder)` reconciles **only** when a `$tx` commits (strictly zero polling on idle frames).
   - Built-in declarative `sub.timeout` (auto-cancels on early state exit), `sub.interval`, `sub.onFrame`, `sub.onKey`, `sub.task` (automatic `AbortSignal` cancellation on dependency change), and `sub.listen` (external stream/hardware setup & teardown).
3. **Native Rust Slot-Cached TSX Compiler (`src/engine/compiler/ui/` + `view.ts`)**:
   - Compiles `<View>`, `<Text>`, `<Image>`, `<Show fallback keepAlive>`, `<Switch>/<Match>`, `<For each={$focus(...)} key>` (LIS minimal-move keyed diffing + row pooling), `<Index>`, `<Slot />` (zero-VNode `children` descriptors), and multi-instance `<SubComponent />` calls directly inside `quickjs-oxide` / `qjsc` — zero Node.js build scripts.
   - Emits 62-bit `DirtyPathMask` O(1) `shouldSkipSubtree` guards on focused slice components and hoists JSX `$tx` handlers into zero-closure `CaptureBank` tables (`registerStaticHandler`).
   - Expands `class="..."`, `tw(...)`, `cn(...)`, and `twVariants([...])` into static integer `styleId`s (`--emit-styles styles.json`) and `#hex` colors into ABGR `u32` constants at compile time.
4. **Isolated Sessions, Extensible `RenderHost`, & Clean PocketJS Adapter (`host.ts`, `kinetics.ts`, `pocket.ts`)**:
   - `UiSession` is strictly session-scoped (`mountElmApp`) with extensible `RenderHost` capabilities (`input?`, `layout?`, `clipboard?`, `requestFrame?`) ready for multi-window Web/Desktop hosts alongside `createTreeMockHost` and `createFastBufferHost`.
   - `mountPocketElmApp` maps 1-to-1 onto PocketJS `globalThis.ui` (`__mountLinear`, `__setLinearMask`, native `ui.animate` / `ui.cancelAnim`, `ui.setActive`), PocketJS-aligned 6-state `createKineticScroller`, and 20-bit generation-safe gesture dispatch using explicit `hitRect` region bounds (zero JS shadow DOM, zero unsupported `ui.layoutOf` dependence, and zero app-specific `lvOut` or button-chord policy in core).

## Examples

- [`examples/tutorials/`](examples/tutorials/README.md): Progressive classic web-app tutorials (`01_counter`, `02_todo_app`, `03_tabs_and_modal`, `04_pomodoro_timer`, `05_async_search`) runnable out-of-the-box with `qjsc --ui` + `qjs`.
- [`examples/desktop_demo.tsx`](examples/desktop_demo.tsx): Multi-window Composable FBIP Elm desktop showcase verified bit-for-bit across `TreeMockHost` and `FastBufferHost`.
- [`examples/stopwatch-factory/`](examples/stopwatch-factory/main.ts): 12-page M5Stack StopWatch application (466x466 circular AMOLED, `: f32` SPH fluid solver, `: f32` radix-2 Audio FFT, analog/digital watch, stopwatch, alarms, wheel, `hitRect` sliders, and app-local `A+B -> HOME` button decoder).
- [`examples/tab5-factory/`](examples/tab5-factory/main.ts): 15-window M5Stack Tab5 factory dashboard (`HudState` 31-field `PackedStruct` + `WinBox[]` 15-element linear array, 640x360 MIPI-DSI, IMU telemetry, RTC calendar & rollers, dual-mic/headphone waveform charts, I2C/SD/GPIO/RS485 panels, stacked spring toasts).

## Quick Commands

Compile TSX bundles into `.oxc` bytecode images with `qjsc`:

```sh
cargo run -p quickjs-oxide-cli --bin qjsc -- --ui packages/perceus-ui/examples/desktop_demo.tsx -o /tmp/desktop.oxc
cargo run -p quickjs-oxide-cli --bin qjsc -- --ui --ui-target pocket --style-base 0 \
  packages/perceus-ui/examples/tab5-factory/main.ts \
  --emit-styles /tmp/tab5-styles.json -o /tmp/tab5.oxc
```

Run the full v4 correctness suite, 3,000-frame OXBC benchmark, Perceus ON/OFF ablation, and `tab5-factory` + `stopwatch-factory` low-memory host verifications:

```sh
cargo run --release --features perceus-stats --example perceus_ui_bench
cargo run --release --features perceus-stats --example perceus_ui_bench -- --examples-only
```
