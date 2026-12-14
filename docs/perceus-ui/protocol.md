# Linear application protocol, version 1

This page is the exact contract between a Perceus-UI application and its host. [Implementation, section 7](implementation.md#7-the-linear-application-protocol-and-the-host-contract) explains why it has this shape; this page fixes names, arguments and order. The kernel in `packages/perceus-ui` implements the application side; every host implements the host side.

## 1. Host operations

The host installs an object `ui` on the global object before the application script is evaluated. Its operations use PocketJS's names and meanings.

| Operation | Meaning |
| --- | --- |
| `ui.createNode(type)` → id | create a node; `type` is 0 view, 1 text, 2 image, 3 surface. An id is a positive integer; the host creates the root, id 1, itself |
| `ui.destroyNode(id)` | destroy the node and its whole subtree |
| `ui.insertBefore(parent, child, anchor)` | insert or move `child` under `parent` before `anchor`; `anchor` 0 appends |
| `ui.removeChild(parent, child)` | detach `child`; the node stays alive and can be inserted again |
| `ui.setStyle(id, styleId)` | apply a style record; -1 clears |
| `ui.setProp(id, propId, value)` | set one property; `value` is a number, colours and enumerations travel as their integer bits |
| `ui.setText(id, text)`, `ui.replaceText(id, text)` | set the text of a text node |
| `ui.setImage(id, texture)` | bind a texture handle; a negative handle clears |
| `ui.setMesh(id, texture, data)` | attach or update a textured 2D triangle mesh (`data`: `ArrayBuffer`, `TypedArray`, `DataView`, or `null`/`undefined` to clear; binary payload: `u16 vertCount`, `u16 triCount`, `f32[vertCount*4]` interleaved `[x, y, u, v]`, `u16[triCount*3]` indices, little-endian); non-retaining E3 host call |
| `ui.setFocus(id)`, `ui.setActive(id, on)` | switch the native `focus` and `active` style variants; `setFocus(0)` clears |
| `ui.hitTest(x, y)`, `ui.hitTestBounds(x, y)` → id | hit queries; 0 when nothing is hit |
| `ui.measureText(text, fontSlot)` → number | text width |
| `ui.loadStyles(buffer)` | load a `DCST` style table |
| `ui.__viewport` | `{ w, h }` in logical pixels |
| `ui.__tickHz` | ticks per second |

A host used for development and tests also provides `ui.__styleId(classString)` → id, which interns a class string and returns a stable style id. The reference backend uses it where a compiled build uses style ids fixed at compile time.

## 2. Registration

While its script is evaluated, the application calls `ui.__pui_mount(app)` exactly once. `app` is an object with these members:

| Member | Called by the host as | Meaning |
| --- | --- | --- |
| `version` | — | the number 1 |
| `schema` | — | the structure hash of the model, a string |
| `init()` → model | an ordinary call, once | build the initial model |
| `pre(tick, buttons, touches, hits)` → flags | an ordinary call, once per tick | take in this tick's input and the clock; fire timers and handlers; queue messages |
| `step(model)` → model | an **owning** call | drain the queue; return the model |
| `view(model)` | a **borrowing** call | patch the interface; reconcile subscriptions when needed |
| `checkpoint(model)` | a **borrowing** call | encode the model and keep the text inside the kernel |
| `post()` → wake | an ordinary call, once per tick | run this tick's commands; say when to wake next |
| `recover(message)` → model | an ordinary call | build a new model from the last checkpoint after a failed step; report the error to the application |
| `deliver(request, ok, value)` | an ordinary call, between ticks only | hand in the result of a request that a native port completed |
| `encode(model)` → text | a borrowing call | for developer tools and reload |
| `decode(text)` → model | an ordinary call | for reload |

Arguments of `pre`:

- `tick`: the number of this tick, counted from 0. The kernel derives time as `tick * 1000 / ui.__tickHz` milliseconds.
- `buttons`: the button bit mask.
- `touches`: `null`, or a `Uint32Array` with one packed word per contact, in PocketJS's packing (bit 30 marks a cancellation).
- `hits`: `null`, or an `Int32Array` with the node id each contact hit, resolved by the host at the down edge.

The flags `pre` returns: bit 0, a step is needed; bit 1, a view is needed; bit 2, a checkpoint is wanted after this tick's view.

The value `post` returns: the number of the next tick at which the host must call `pre` even without input; -1 when only input needs to wake the application.

## 3. The host's sequence

**Mount.**

1. evaluate the application script; it calls `ui.__pui_mount(app)`;
2. `model = app.init()`; the host makes `model` its linear root;
3. `app.view(root)`, borrowing: the first view mounts the whole interface;
4. `app.checkpoint(root)`, borrowing;
5. `wake = app.post()`.

**Each tick `t`.** If there is no input and `t` is before `wake`, the host does nothing. Otherwise:

1. deliver finished native requests with `app.deliver`;
2. `flags = app.pre(t, buttons, touches, hits)`;
3. if bit 0: `root = app.step(root)`, owning;
4. if bit 0 or bit 1: `app.view(root)`, borrowing;
5. if bit 2: `app.checkpoint(root)`, borrowing;
6. `wake = app.post()`;
7. drain the promise job queue.

The host calls nothing else on the application and enters JavaScript at no other time.

**When `step` throws.** The state it was given is no longer usable. The host calls `root = app.recover(message)`, makes the result its linear root, and calls `app.view(root)`. A development host may instead clone the root before every step and, on a throw, keep the original and pass the error to `app.recover` only for reporting; the application cannot tell the two apart except that no state is lost.

**When `view` throws.** The root is untouched. The host continues with step 5; the kernel has already shown the nearest error boundary's fallback.

## 4. Ports

A port's implementation is a JavaScript object registered under the port's name before the application script is evaluated: `ui.__pui_ports[name] = implementation`. A host module (`.host.ts`) registers the same way from JavaScript; a native host installs an object whose members are host functions.

- A command member `op` is called during `post` as `implementation.op(a, b, …)`, with the command's arguments.
- A request member `op` is called during `post` as `implementation.op(request, a, b, …)`: the request number first, then the arguments. It answers by calling `app.deliver(request, ok, value)` between ticks: a native host does so in step 1 of a later tick, and a JavaScript implementation may call the function the kernel passes it once its promise settles, which the job drain of step 7 runs.
- A stream member is an object with `start(emit)` and `stop()`; the kernel calls them when the first subscription appears and the last disappears. `emit(...scalars)` queues a message and must be called between ticks.

## 5. What a host must not do

- hand the model to any JavaScript code other than through `step`, `view`, `checkpoint` and `encode`;
- call `step` otherwise than as an owning call, or `view`, `checkpoint` and `encode` otherwise than as borrowing calls;
- call into the application in the middle of a tick, or more than one turn per tick.
