# `perceus-ui`

FBIP (*Functional-But-In-Place*) UI framework and zero-dependency TypeScript/TSX compiler co-designed with `quickjs-oxide`'s Perceus reference-counting planner and `PackedStruct` (`0xFFFF`) slab allocator.

## Architecture (`Model -> Update -> Borrowed View`)

Instead of reactive signal graphs (`Owner <-> Computation <-> Signal`) that immediately saturate reference counts, `perceus-ui` pairs pure immutable TypeScript state trees with borrowed, slot-cached views:

1. **State (`PackedStruct` + Linear Arrays)**:
   - Plain TypeScript `interface` state records up to **64 fields** compile directly to `NewPackedStruct` / `ReusePackedStruct` / `ReuseSpreadLit` with zero `ObjectHeader` overhead.
   - Homogeneous `PackedStruct[]` arrays (such as `windows: WinBox[]`) update in place inside standard `for` loops via `.with(i, ...)` (`TakeUniqueElem` + `ReuseArrayWith`).
   - Immer-style `produce(state, draft => { ... })` blocks lower at compile time into pure nested spreads and `.with(i, ...)` calls with zero runtime `Proxy` overhead.
2. **Actions & Side Effects (TEA + EffectUI)**:
   - `defineAction(id)` / `defineTextAction(id)` / `definePayloadAction<P>(id)` unify compact 53-bit integer `ActionToken`s (single `i32` fast path) and preallocated multi-channel staged tokens (`Float64` x3 + `string` + structured `data`) so JSX `onPress={...}` (static or dynamic per-row inside `<For>`) registers press actions with **zero closures and zero wrapper allocations**.
   - `emitEffect` / `drainEffects` provide a preallocated typed-array outbox decoupling pure reducers from host I/O.
3. **Borrowed Views (`TREE_BORROW` + `SlotBank`)**:
   - View functions accept `(state: S, ctx: number)` and are proven `TREE_BORROW` across primitive parameters without saturating `state` or any child `PackedStruct`.
   - `compiler/compile.mjs` automatically includes runtime helpers, registers component mounters for `mountView(MyView, ctx)` / `mountApp({ init, update, view })`, and compiles `<View>`, `<Text>`, `<Image>`, `<Show>`, `<For>` (no mandatory `version` or `maxRows`), `onPress={...}`, and `class="..."` into static mount functions plus dirty-checked `SlotBank` writes—eliminating manual slot offset bookkeeping and compiler boilerplate from application code.
4. **Dual Verification & Embedded Hosts**:
   - `createTreeMockHost` + `checksumScene`: structural scene tree assertions and deterministic 32-bit FNV-1a scene digests.
   - `createFastBufferHost` + `checksumFastHost`: zero-allocation typed-array host for engine benchmarking (bit-for-bit identical scene checksums).
   - `createPocketRenderHost` + `mountPocketLinearPipeline`: native PocketJS (`globalThis.ui` + `ui.__mountLinear`) hardware adapter with 20-bit generation-safe node slot tracking.

## Quick Commands

Bundle a TSX entry point:

```sh
node packages/perceus-ui/compiler/compile.mjs packages/perceus-ui/examples/desktop_demo.tsx --out /tmp/desktop_demo.bundle.ts
```

Run the full test suite, 3,000-frame benchmark (`EXPECTED_CHECKSUM = 1681202076`), and `tab5-factory` host verification:

```sh
cargo run --release --features perceus-stats --example perceus_ui_bench
cargo run --release --features perceus-stats --example perceus_ui_bench -- --tab5-only
```
