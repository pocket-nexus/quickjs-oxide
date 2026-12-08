# `perceus-ui`

Zero-allocation linear Elm-architecture UI runtime, component kit, navigation slice, and deterministic headless test harness for PocketJS on `quickjs-oxide`.

See the design and dialect specification in [`docs/perceus-ui/design.md`](../../docs/perceus-ui/design.md), [`docs/perceus-ui/programming-model.md`](../../docs/perceus-ui/programming-model.md), and [`docs/perceus-ui/protocol.md`](../../docs/perceus-ui/protocol.md).

## Package subpaths

| Subpath | Exports |
| --- | --- |
| `perceus-ui` | `defineApp`, `tx`, `local`, `buffer`, `port`, `command`, `request`, `stream`, `View`, `Text`, `Image`, `TextInput`, `Scroll`, `Sprite`, `Surface`, `Show`, `Switch`, `Match`, `For`, `Index`, `Portal`, `Defer`, `ErrorBoundary`, `encode`, `decode`, `clone`, `nextRandom`, `count`, `sum`, `min`, `max`, `select`, `cx`, `defineTheme`, `__pui_*` AOT primitives |
| `perceus-ui/nav` | `Nav<R>`, `createNav`, `push`, `pop`, `replace`, `resetTo`, `top`, `canPop`, `depth`, `<Stack>`, `<Tabs>` |
| `perceus-ui/kit` | `Button`, `Toggle`, `Slider`, `Progress`, `ListItem`, `Card`, `Badge`, `Dialog`, `Modal`, `Toast`, `ActionBar`, `VirtualList`, `FocusScope`, `FocusGrid`, `OnScreenKeyboard` |
| `perceus-ui/test` | `run`, `mountTest`, `replay`, `createHeadlessTreeHost` |
| `perceus-ui/kernel` | Low-level typed-array runtime kernel modules (`slots`, `queue`, `lists`, `timers_subs`, `ports`, `input`, `host_ops`, `codecs`, `runtime`) |
| `perceus-ui/jsx-runtime` | Self-contained JSX factory and strict `JSX` namespace (zero `@types/react` dependency) |
