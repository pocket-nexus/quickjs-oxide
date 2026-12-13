# `perceus-ui`

Zero-allocation linear Elm-architecture UI runtime, component kit, navigation slice, browser DOM host adapter, and headless test harness for PocketJS on `quickjs-oxide`.

See the documentation in `docs/perceus-ui/`:
- [Best practices](../../docs/perceus-ui/best-practices.md) — zero-GC patterns, state placement, 60 Hz workspaces, strict checks
- [Programming model](../../docs/perceus-ui/programming-model.md) — full dialect and API specification
- [Tutorials](../../docs/perceus-ui/tutorials.md) — graded walkthroughs (`01`..`08`) and StopWatch Factory
- [Diagnostics manual](../../docs/perceus-ui/diagnostics.md) — `PUI1xx`–`PUI8xx` rules and fixes
- [Host integration](../../docs/perceus-ui/host-integration.md) & [Protocol](../../docs/perceus-ui/protocol.md) — native, Rust, WASM, and browser hosts
- [Single-file LLM reference](../../docs/perceus-ui/llm-reference.md) — concise generation reference

## Package subpaths

| Subpath | Exports |
| --- | --- |
| `perceus-ui` | `defineApp`, `tx`, `update`, `local`, `buffer`, `port`, `command`, `request`, `stream`, `View`, `Text`, `Image`, `TextInput`, `Scroll`, `Sprite`, `Surface`, `Show`, `Switch`, `Match`, `For`, `Index`, `Portal`, `Defer`, `ErrorBoundary`, `encode`, `decode`, `clone`, `share`, `pack`, `nextRandom`, `some`, `every`, `includes`, `indexOf`, `find`, `findIndex`, `reduce`, `count`, `sum`, `min`, `max`, `select`, `cx`, `defineTheme`, types `Focus`, `Draft`, `Slot`, `Shared`, `Json`, `Result`, `AsyncData`, `GestureEvent`, `__pui_*` AOT primitives |
| `perceus-ui/nav` | `Nav<R>`, `createNav`, `push`, `pop`, `replace`, `resetTo`, `top`, `canPop`, `depth`, `<Stack>`, `<Tabs>` |
| `perceus-ui/kit` | `Button`, `Toggle`, `Slider`, `Progress`, `ListItem`, `Card`, `Badge`, `Dialog`, `Modal`, `Toast`, `ActionBar`, `VirtualList`, `FocusScope`, `FocusGrid`, `OnScreenKeyboard` |
| `perceus-ui/browser` | `createBrowserDomHost`, `BrowserInputController`, `mapTailwindClass`, `abgrToCss` (DOM/Canvas2D simulator & WASM callback host with `setMesh` support) |
| `perceus-ui/test` | `run`, `mountTest`, `createHeadlessTreeHost` |
| `perceus-ui/kernel` | Low-level typed-array runtime kernel modules (`slots`, `queue`, `lists`, `timers_subs`, `ports`, `input`, `host_ops`, `codecs`, `runtime`) |
| `perceus-ui/jsx-runtime` | Self-contained JSX factory and strict `JSX` namespace (zero `@types/react` dependency) |
