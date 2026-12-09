# Perceus-UI host integration guide

A Perceus-UI application compiles to a portable `.oxc` bytecode image and a list of class names, from which PocketJS's tool makes the `DCST` style table. Any host — an ESP32-S3 device firmware, a desktop window, a WebAssembly browser simulator, or a headless Rust test runner — drives the application through **Linear Application Protocol, version 1** ([exact specification](protocol.md)).

---

## 1. Using the built-in `no_std` Rust driver (`oxide_core::ui_host`)

`quickjs-oxide-core` provides a ready-made `#![no_std]` + `alloc` protocol driver (`LinearAppDriver<B: UiBackend>`) and two reference headless backends:
- `TreeUiHost`: retained node tree with strict handle/anchor validation, text and `debugName` queries, hit-testing, and 64-bit FNV-1a `scene_checksum()`.
- `FlatBufferUiHost`: zero-allocation parallel-vector host for benchmarks and multi-hour steady-state soak verification.

### Driving an application in Rust

```rust
use oxide_core::ui_host::{LinearAppDriver, TickInput, TreeUiHost};
use oxide_core::{Runtime, RuntimeOptions};

let mut runtime = Runtime::new(RuntimeOptions::low_memory())?;
let host = TreeUiHost::new(466, 466);
let mut driver = LinearAppDriver::new(host, 466, 466, 60);

// 1. Install `globalThis.ui` before evaluating the application image.
driver.install(&mut runtime)?;

// 2. Evaluate the precompiled `.oxc` image (calls `ui.__pui_mount(app)`).
runtime.run_image(&oxc_bytes)??;

// 3. Run the Protocol v1 mount sequence: init -> linear root -> view -> checkpoint -> post.
driver.mount(&mut runtime)?;

// 4. Drive 60 Hz ticks. Idle ticks with `tick < wake` and no input execute 0 JS instructions.
for tick in 1..=600 {
    let outcome = driver.tick(&mut runtime, TickInput::idle(tick))?;
    assert!(outcome.recovered_error.is_none());
}
let checksum = driver.backend().scene_checksum();
```

---

## 2. Implementing a custom native host (`UiBackend` or PocketJS `guest-oxide`)

If you connect Perceus-UI to your own retained scene engine (such as PocketJS's strip rasterizer):

1. **Root node `1`:** Create the root container with integer handle `1` before mounting. All `createNode(type)` calls return positive integers `>= 2`.
2. **Non-retaining host functions (E3):** Register `ui.*` operations (`setText`, `replaceText`, `setStyle`, `setProp`, `insertBefore`, etc.) with the **non-retaining** host flag so passing a borrowed or temporary string from `view(model)` does not saturate Perceus reference counts.
3. **Ownership discipline:**
   - Never retain or expose `model` outside the engine's `Roots::linear` slot.
   - Call `app.step` **only** through an owning linear call (`call_linear` / `step_linear`, or `step_linear_atomic` in development builds).
   - Call `app.view`, `app.checkpoint`, and `app.encode` **only** through a borrowing linear call (`call_borrow` / `borrow_linear`).
4. **Idle wake-skip:** `app.post()` returns the next tick `wake` (`-1` when only external input or port deliveries can wake the app). When `buttons == prev_buttons && touches.is_empty() && pending_deliveries.is_empty() && (wake < 0 || tick < wake)`, do **not** enter JavaScript at all.
5. **Recovering from a throwing `step`:**
   - In production mode, if `step` throws, the partially mutated state is discarded; call `recovered = app.recover(error_message)`, install `recovered` as the new linear root (`set_linear_state_cloned`), and call `app.view(root)` (borrowing) to repaint from the last checkpoint.
   - In development mode, `step_linear_atomic` clones the unique linear tree before stepping and automatically restores the untouched root on throw.
6. **Engine fingerprint check:** Before loading an `.oxc` payload from a `.pkb` `QJBC` envelope, compare the 32-byte fingerprint (`peek_image_fingerprint` vs `image_engine_fingerprint`) and reject mismatched images cleanly.

---

## 3. Passing the host conformance suite

Every new host implementation must pass the host conformance scripts:
1. Mount & initial checkpoint checksum parity against `TreeUiHost`;
2. `keepAlive` branch detachment (`removeChild`) and re-insertion (`insertBefore`) without losing child state;
3. Keyed `<For>` prefix/suffix/LIS reorder move sequence parity;
4. Idle-frame skip verification (`0` JS calls while `tick < wake`);
5. Async port `deliver(request, ok, value)` injection exclusively between ticks;
6. Throwing `step` -> `recover` checkpoint restoration & `ErrorBoundary` view isolation;
7. Direct host calls vs `flushCommands` batched command buffer producing identical frame-by-frame 64-bit scene checksums.
