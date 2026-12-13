# Perceus-UI design

This page fixes what Perceus-UI is and is not, the invariants it must keep, and the reason for each main decision together with what was rejected. The language and API a developer sees are in [Programming model](programming-model.md); the compiler, the runtime and the host contract are in [Implementation](implementation.md); tools, tests and release gates are in [Quality and tooling](quality-and-tooling.md); the order of the work is in [Plan](plan.md).

A decision marked **(my call)** is a default the designer chose and the requester can overrule. Everything else comes from the requester's brief and answers, or follows directly from the state of the engine and of PocketJS.

## 1. What it is

Perceus-UI is the application layer of PocketJS on quickjs-oxide. It has four parts:

- **TSX with a fast subset**: standard TypeScript syntax, `interface` for state, function components for the interface, Tailwind class names for style. Ordinary JavaScript is not restricted: it runs wherever it is written. The forms the compiler can keep on the fast path are a subset, and code outside it is reported with what it costs ([section 5.3](#53-errors-findings-and-notes));
- **compiler support inside the engine's own front end**, driven by `qjsc`, which turns the source into flat code that calls the host's `ui.*` operations directly, and into a numbered list of the class names it uses;
- **a small runtime kernel**: a message queue, slot caches, list and branch regions, subscriptions, input recognition;
- **a host contract**: the host holds the single state root and drives each frame in a fixed order.

What this layer produces is a code image (`.oxc`) and that list. Turning class names into a style table, preparing assets and writing the bundle an application ships in are PocketJS's tools' work (D11).

## 2. Why

1. PocketJS's native layer already owns the retained scene tree, layout, damage tracking and rasterization, and exposes only integer-handle `ui.*` operations. What is left of a frame is the JavaScript that decides which operations to call.
2. Existing frameworks were built for the browser DOM and for engines with a JIT and a generational collector. A virtual DOM rebuilds a tree in the JavaScript heap on every update. Run-time signals keep a graph of closures alive. Both are expensive in a bytecode interpreter, and both make the state objects shared, which turns off Perceus's in-place reuse.
3. The Elm architecture — one model, explicit updates, a view that is a pure projection of the model, effects and subscriptions that follow the state — lets three things line up: the model can be a tree with one owner, the view's dependencies can be found at compile time, and the whole state of an application is one value that can be saved and restored.

Section 4 gives the measurements behind point 2 on the first target device.

### 2.1 What it is for

The three points above say why not an existing JavaScript framework. What the framework is for is this:

**Device applications written with the largest ecosystem, in the form most developers already know and the language code-generating models write best — without pauses, safe to distribute, and replaceable under their state.**

| | What that means here |
| --- | --- |
| Libraries | any npm package that needs no DOM (D21) |
| Who can write it | anyone who writes TypeScript, JSX and Tailwind; and models, which write these best |
| Checking before it runs | TypeScript types; diagnostics with a position and an edit |
| The interface | declared; it follows the state, and nobody has to remember what to refresh |
| An update of the interface | the compiler finds what depends on what and emits only the calls that are needed |
| Pauses | periodic updates leave nothing for the collector |
| Other people's code | bytecode checked when it is loaded; it reaches only what the host mounts for it (D23) |
| Updating | the state is one value apart from the code, so the code can be replaced under it (D22) |

Performance has a different role here than the word suggests. It is what makes this combination possible on a small device at all, by bringing the cost of the JavaScript layer down to where the rest can be had. It is not an end in itself, and none of the rows about cost has been measured on the device yet.

## 3. Goals, non-goals and anti-goals

### 3.1 Goals

| | Goal | What it means in practice |
| --- | --- | --- |
| G1 | **Performance** | The cost of an update follows what changed, not the size of the interface. Periodic updates leave no garbage for the collector ([scope](implementation.md#10-memory)). The comparisons in [Release gates](quality-and-tooling.md#8-release-gates) hold. The first measure is the example applications on the StopWatch |
| G2 | **Completeness** | Every row marked required in the [completeness table](#11-completeness) is implemented and documented at 1.0. The StopWatch factory application is written in v1 and **passes a strict build**. PocketJS's cross-framework benchmark applications are ported |
| G3 | **Usability** | The source is standard TSX and type-checks in an editor with the ordinary TypeScript language service. Ordinary JavaScript is not forbidden anywhere: any package that needs no DOM can be imported and called, effects and asynchronous code are written as usual, and a program that is correct but not fast builds and runs during development with its costs listed. Every diagnostic has a code, a position in the original source and a suggested fix. One command goes from `.tsx` to an installable bundle |
| G4 | **Reliability** | The state of a running application can be saved and restored: across a hot reload, an update of the application and a failed transaction. Whether the state is updated in place is established at build time, not left to convention: a strict build proves it, and any other build lists where it is lost |
| G5 | **Portability** | The same source produces the same scene tree, bit for bit, on the device, a desktop host, a headless test host and a web simulator. On the desktop, several windows are several runtimes (C10); one model shared across windows is outside 1.0 |
| G6 | **A compiler that stands alone** | Compiling an application — parsing, analysis, bundling its packages, emitting the image — needs only `qjsc`: no Babel and no JavaScript bundler. Style tables, assets and bundles are made by PocketJS's tools from what `qjsc` emits |
| G7 | **Ecosystem and authorship** | npm packages that need no DOM run, and a code-generating model can write a working application from the single-file reference and the diagnostics. Both are checked: a corpus of real packages, and an authoring trial |

### 3.2 Non-goals

- **A general web framework.** No server rendering, hydration, full DOM or CSS. On the web there is a simulator host for previews and a playground.
- **All of TypeScript on the fast path.** All of it runs; only the forms the compiler can keep in place pass a strict build.
- **A general JavaScript-driven animation system.** The requester set the unsettled two-track animation work aside. 1.0 has style-level transitions and scroll physics only (D14).
- **Loading an application in parts, in 1.0.** An application is compiled as a whole and distributed compiled, and the device has no compiler, so there is no `eval`. Loading compiled parts on demand and replacing one part are not in 1.0; D22 says what is kept open for them.
- **Styles, assets and bundles.** Translating class names into style records, baking fonts and pictures and writing a bundle belong to PocketJS's tools (D11).
- **Determinism and replay.** Nothing is asked of an application so that a run can be recorded and replayed (D20).
- **Source compatibility with React or Solid component libraries**, or with any package that needs a DOM. Packages that compute are in scope (D21).

### 3.3 Anti-goals

Each of these would cancel a core benefit, so none is adopted however convenient:

- a run-time dependency graph, virtual nodes or a shadow node tree;
- a reference into the model's linear tree kept by a view, subscription, closure or cache, without the build saying so;
- a rule that forbids valid JavaScript because it is slow, impure or unusual. Such code runs, and the build says what it costs;
- silent degradation. Whatever costs speed appears in the build report with its position and its cost, and is an error in a strict build. Whatever behaves in a way a developer would not expect — a part of the interface that will not update, a field that will not be saved — is noted at build time;
- giving standard JavaScript another meaning or another implementation: a standard method is the builtin (D19);
- Babel or a JavaScript bundler in the path that compiles application code.

## 4. Evidence and premises

Four levels of evidence are kept apart: **measured**, **configured** (a setting, not a measurement), **asserted** (a pass/fail check in a test), and **premise** (stated in the brief, with no measurement found). Device data comes from the README files and commit messages of the firmware repository `m5stack-firmware` and of PocketJS, on the requester's forks as of 2026-12-07.

### 4.1 The first device

| Fact | Level | Source |
| --- | --- | --- |
| M5Stack StopWatch: ESP32-S3R8 at 240 MHz, 8 MB octal PSRAM at 80 MHz, 16 MB flash | configured | firmware `programs/stopwatch` README and `sdkconfig.defaults` |
| 1.75-inch round AMOLED, 466×466 visible, CO5300 over QSPI, RGB565; CST820 touch; two keys; BMI270 IMU; RX8130CE real-time clock; ES8311 audio; vibration motor | configured | same |
| Panel tearing-effect period 16.88 ms (59.3 Hz); the application ticks at 60 Hz | measured | same |
| The firmware runs an application in one of three modes: JS (QuickJS-NG 0.14.0, the default), AOT (the application compiled to Rust and linked into the firmware, no JavaScript engine, the mode the README recommends), OXIDE (quickjs-oxide, on a feature branch only) | configured | firmware Kconfig and README |

### 4.2 What has been measured on the StopWatch

| Mode | Workload | Result |
| --- | --- | --- |
| JS (Solid on QuickJS-NG) | launcher, still | 23 ms per frame (45 ms before a framework fix) |
| JS | FluidBox | 0.33 s per frame (2.6 s before) |
| JS | memory | the launcher keeps 1.60 MB in the QuickJS heap; the image once froze after a few watch faces or laps because PSRAM ran out; with a smaller collector growth step and texture budget it ran 6.5 minutes without a reset |
| AOT | launcher, still | 59.9 fps, 3.8 ms per tick |
| AOT | classic watch face | 57.9 fps, 10.9 ms |
| AOT | stopwatch, running | 58.9 fps, 13.4 ms |
| AOT | launcher, swiping | 31.0 fps, 21.4 ms |
| AOT | FluidBox | 20.6 fps, 34.0 ms |
| OXIDE | any | **nothing recorded** |

On the Tab5 (ESP32-P4, 32 MiB PSRAM) the same pair reads: JS, 3 to 9 fps on the launcher with a longest frame of 606 ms; AOT, 30 fps with a longest frame of 67.5 ms.

### 4.3 Other facts

| Fact | Level | Source and limits |
| --- | --- | --- |
| A host function call costs about 560 instructions with no arguments | measured | [`docs/embedding.md`](../embedding.md), desktop release build |
| One string comparison in a view makes the whole state tree shared; accepting inspect-only reads brings 36 collections down to 0 | measured | [Tree reads](engine-tree-reads.md), desktop debug build, 200,000 iterations |
| On a PSP (PPSSPP, 333 MHz MIPS) one page costs 15.15 ms with Solid and 90.75 ms with Vue's virtual DOM | measured | PocketJS `README.md`; separate toolchain runs |
| About 30,000 to 50,000 bytecode instructions fit in a frame; a full-heap collection pauses for 50 to 90 ms | premise | from the brief; no measurement found |
| Existing frameworks take 50 to 700 ms to compute an update | consistent with measurements | 23 ms to 330 ms on the StopWatch in JS mode; about 250 ms, at most 606 ms, on the Tab5 |

### 4.4 What follows

1. **The existing JavaScript path does not meet the frame budget on the first device.** A still launcher already costs 23 ms. This is the starting point of the project and needs no further argument.
2. **The performance mark on the device is AOT mode, not Solid on QuickJS-NG.** AOT mode links the application into the firmware and already runs most screens near 60 fps. Perceus-UI sits between the two: it keeps what AOT mode gives up — applications that are sandboxed and delivered over the air as bytecode — and aims to bring the frame cost close to AOT. The release gates therefore compare against both: clearly faster than JS mode, within a bounded distance of AOT mode.
3. **The OXIDE path is wired up but has no numbers.** The requester's PocketJS fork has a quickjs-oxide guest with linear frame hooks, and the firmware fork has an OXIDE mode and a packer. The first device numbers in [Stage A](plan.md#31-stage-a-foundations) therefore need no new infrastructure.
4. **The remaining premises must become measurements**: the per-frame bytecode budget and the collection pause. Every performance threshold is final only after Stage A; until then it is a proposal.

## 5. Invariants

### 5.1 What a program means

The model is a **tree of values, changed by transactions**:

- a transaction takes the current model and the arguments it was called with, and leaves the next model. Inside it, the draft is the model: what is written through the draft is what the model becomes;
- plain data in the model has value semantics. Storing one object in two places stores two values that start out equal, as in any library of immutable updates. Anything that is not plain data — a `Map`, a class instance, a function — is held by reference, and the framework does not look inside it;
- a view describes the interface for a model. It is evaluated again when something it reads has changed in a way the framework can see (I4).

**In-place update is an optimization that cannot be observed.** When the engine can prove that nothing else refers to a value, it reuses the value's memory; when it cannot, it copies. The result is the same either way: the engine's reference counts guarantee that a value with a second referrer is never overwritten. Losing in-place update — "losing linearity" — is therefore never a correctness problem. It costs what an immutable update costs anywhere: a copy along the path that changed and work for the collector, in the subtree where it happened and nowhere else.

This meaning is executable. The **reference backend** implements it in the plainest way — copy-on-write drafts, the whole view run again after every commit — and compiled code must agree with it ([test layer 3](quality-and-tooling.md#5-test-layers), [how it is built](implementation.md#211-the-reference-backend)). It exists to test the compiler; an application does not run on it.

### 5.2 The invariants

These nine statements carry the design. The last column says where a statement holds: **always**, or in a **strict** build, which is one with no finding (5.3).

| | Invariant | Holds |
| --- | --- | --- |
| I1 | **One linear root.** A runtime has exactly one model, held by the host. No JavaScript location that outlives a call — a closure, a module variable, a cache slot, a capture slot, a subscription's dependency — holds a reference to an object of the model's linear tree | strict |
| I2 | **Updates own, reads borrow.** The step function consumes the root and returns it, updated in place. Views, subscription functions and codecs borrow it read-only and let nothing escape | strict |
| I3 | **The model changes in transactions.** A transaction runs in the step phase, when the host has handed the model over. Code that runs at any other time — a handler, a timer callback, the continuation of an `await` — changes the model by calling a transaction | always |
| I4 | **The interface follows tracked state.** A part of the interface is evaluated again when the model, a numeric workspace or a local transient it reads has been written. Nothing else is watched: there is no comparison of trees and no run-time subscription to values | always |
| I5 | **One turn per tick.** Within a frame the order is fixed: input and timers, step, patch, subscription reconcile, commands. Native code never calls JavaScript in the middle of a phase | always |
| I6 | **No graph and no tree at run time.** There is no dependency graph, no virtual node, no tree of node objects. A mounted component instance is a few slots in typed arrays | always |
| I7 | **Dirty bits are conservative; slots are exact.** A dirty bit may be set when nothing changed, never the reverse. Whether the host is called is decided by comparing against a cached scalar. A cache slot never holds an object of the linear tree, and the identity of such an object is never used to detect change | always |
| I8 | **Nothing degrades silently.** A construct that costs speed is listed in the build report with its position and its cost, and is an error in a strict build. A construct that will not behave as its author probably expects is noted at build time | always |
| I9 | **Ordinary JavaScript is not restricted.** No computation is refused for being slow, impure or outside a subset. It runs where it is written, and what it costs is reported | always |

I3 and I4 are the two facts an author has to know, and neither is a rule against anything. I3 is how the engine works: outside the step phase the model is with the host, so there is nothing to write to. I4 is where the speed comes from: the framework does not look for changes, it is told of them by the code it compiled. Every framework has an I4 of its own — a component that does not call `setState`, a value that is not a signal.

The second half of I7 deserves a word. After an in-place update the old value no longer exists: the object's identity is the same and its content is different. "Equal references mean unchanged", which Elm and React use to skip subtrees, is **wrong** here. Change can therefore only be detected on the writing side. The compiler knows which paths each transaction writes and records them as dirty bits; the view uses the bits to decide what to re-evaluate and a cached scalar to decide whether to call the host.

### 5.3 Errors, findings and notes

A diagnostic is one of three things, and what separates them is what the program does afterwards.

| Kind | Means | Permissive build | Strict build |
| --- | --- | --- | --- |
| **Error** | the construct has no meaning: there is nothing the compiler could make it do | fails | fails |
| **Finding** | the program is correct and runs; this place pays in copying, allocation or collection | succeeds and lists it: position, what is lost, what it costs, what to write instead | fails |
| **Note** | the program runs, and something will behave in a way its author may not expect | succeeds and says so | succeeds and says so |

**Errors are few**, and none of them restricts computation:

- a write to the model, or a dispatch, in the body of a view while it is being evaluated;
- a transaction declared `async`, and a draft used after its transaction has ended (I3);
- an interface built as values by ordinary code — `items.map((it) => <Row />)`, elements collected in an array — where the compiler needs `<For>`, `<Show>` or `<Switch>`. The description of the interface is the one place with a fixed vocabulary, because it is compiled to mount and patch code and there is no renderer of element objects at run time (I6);
- a class name or a variant the host does not know;
- an import that cannot be resolved.

**Findings** are what a strict build refuses. They are of four kinds, and all of them concern one thing: whether the model's linear tree is updated in place.

| Finding | Examples | Costs |
| --- | --- | --- |
| part of the linear tree becomes shared | a standard method or `JSON.stringify` on a model array or object; an object of the linear tree handed to code the compiler does not analyse, or kept in a closure, a local transient or a module variable; one object stored in two places | every later update of that part copies |
| a model type has no packed layout | an optional field, more than 64 fields, an index signature, a tuple, a `Map` or a class instance, outside a `Shared<T>` | values of that type are ordinary objects, updated by copying |
| a transaction cannot be kept in place | its body captures the draft in a closure, or uses `try`, or a form outside the catalogue of D2 | the transaction runs on a copy of its slice, which is written back |
| a limit is exceeded | a function too large to split; more than 256 combinations of conditional class names; any other case in which the planner does not grant in-place update | copying, or class names resolved as the program runs |

A strict build does not refuse ordinary JavaScript that leaves the linear tree alone: a call into a package with scalars, strings, a shared island or a copy; any standard method on shared data; a derived value of any type; an effect, a timer, an `async` handler; a module-level variable.

**Notes** say one of two things. *This will not update*: a view reads state the framework does not track — a module-level variable, the clock, something inside a package — so that part of the interface stays as it is until tracked state it also reads changes. *This will not be saved*: a model field holds a value that cannot be encoded, so a restore gives it its initial value.

**Fallback exists in one place.** A transaction the compiler cannot keep in place still runs, on a copy. Everywhere else there is nothing to fall back from: outside transactions ordinary JavaScript is simply ordinary JavaScript, with one way of running. What code outside a transaction can do to speed is make part of the linear tree shared, and that cost is paid later, by the transactions that update that part.

**The switch.** A build is **strict** or **permissive**, and that is the only setting. It is off during development — `qjsc ui check`, `dev` and `test` are permissive by default — and on for a release: `qjsc ui build` and `pack` are strict by default, and `--no-strict` turns it off. Both kinds of build run the same compiled code; a strict build is one in which the list of findings is empty. Applying strictness only to the pages and transactions marked as critical for the frame rate is a possible later refinement.

**Checks while running.** In a development build, an object that leaves the model for ordinary code is frozen, so a stray write to it throws where it happens. A draft used after its transaction throws in every build.

## 6. Kinds of state

A framework that offers only "the model" pushes application authors to keep expansion flags, numeric buffers and device handles in module-level variables, where the interface cannot follow them ([an instance of exactly this](prototype-audit.md#3-the-one-finding-that-matters)). v1 gives each kind of state a home that the framework tracks, and says whether it is saved.

| Kind | Lives in | Changed by | Tracked | Saved | Examples |
| --- | --- | --- | --- | --- | --- |
| **Model** | the linear root | transactions | yes | yes | the to-do list, the current page, alarm settings |
| **Shared island** | a field of the model of type `Shared<T>`: ordinary data managed by the collector, with no packed layout and no in-place update | transactions, by copying along the changed path | yes, as one unit | yes, as far as it is plain data | a parsed document, a response kept as it arrived, a table a library reads |
| **Slice** | a subtree of the model; a component reads it through `Focus<T>` and writes it through transactions | transactions on that slice | yes | yes | one page, one window, one row |
| **Numeric workspace** | a named fixed-length buffer (`Float32Array` and the like) declared at module top level, owned by the runtime and outside the linear tree | transactions, element by element | yes | yes | spectrum, particles, a waveform ring |
| **Local transient** | the session's slot stores, one set per component instance | that component's event handlers | yes | optional | expanded or not, an input draft, a scroll offset |
| **Derived value** | a `const` in a component body, cached with the instance and computed again when a path it reads is dirty; any JavaScript value | — | through what it reads | no | items left, a sorted order, a grouping computed by a library |
| **Anything else** | module-level variables, objects inside a package, the host | any code | no | no | a cache, a device handle, a library's internal state |

Four things follow from the table:

1. **The interface follows the tracked kinds only** (I4). State of the last kind is ordinary JavaScript and is not restricted. A view that reads it gets a note that the interface will not update when it changes; state the interface shows belongs in one of the other rows. A library that changes by itself is connected with a subscription, which calls a transaction when the library reports a change.
2. **A local transient dies with its instance.** Anything that should outlive an unmount belongs to the model.
3. **A derived value may be any JavaScript value and is never part of the model.** It can be computed again from the model, so it is not saved. In a strict build it keeps no object of the linear tree, which would break I1: filtering and sorting a model array produce an index view (an `Int32Array` owned by the runtime), and a value computed by ordinary JavaScript is computed from scalars, from a shared island, or from a copy made with `share`.
4. **Data that ordinary JavaScript must hold as objects goes in a shared island.** Whether memory is shared is a property of data, so it is declared on the data, in the model's type. An island is the part of the model that any code may read and keep; reading it costs nothing extra, and changing it costs a copy along the changed path (D18).

## 7. Architecture

### 7.1 Layers

```
  application source (TSX dialect)        theme and manifest
            │                                    │
            ▼                                    ▼
 ┌────────── qjsc ui: one Rust binary, the engine's own front end ─────────┐
 │ parse (JS, TS, TSX) → resolve names → model layout → transactions       │
 │ → views (dependencies, slots, handlers) → class names numbered          │
 │ → stack code → register code with planned in-place updates → image      │
 └──────────┬─────────────────────┬─────────────────────┬──────────────────┘
        app.oxc             styles.json          positions and manifest
            └─ PocketJS tools: style table, assets, bundle ─┘
                                  │
 ┌────────────────────────────────▼────────────────────────────────────────┐
 │ host: PocketJS Oxide guest / qjs test host / web simulator              │
 │   holds the linear root · drives pre → step → view → post               │
 │   retained scene tree ui.* · input · virtual clock · port implementations│
 └─────────────────────────────────────────────────────────────────────────┘
```

### 7.2 One frame

1. **pre.** The host hands this tick's input (the button mask, the touch contacts, the node each contact hit) to the kernel. The kernel recognizes gestures and runs the handlers and timer callbacks that are due; the transactions they call are written into the queue as messages.
2. **step.** If the queue is not empty, the host passes the root, owned, to the step function. It dispatches each message to its transaction by transaction id and lens, returns the new root, and accumulates dirty bits.
3. **view.** If any bit is dirty, the host lends the root, read-only, to the view. The view walks the component tree from the top, skips unchanged subtrees by their dirty masks, and for each changed binding compares against its slot before calling the host.
4. **subscription reconcile.** The subscription function runs again only when a path it reads is dirty.
5. **post.** This frame's commands run; the host is told the next tick at which it must wake the application.

Promise jobs are run at the frame boundary. With no input, no timer due, no job pending and no per-frame subscription, the host skips the frame on the strength of the last `post` result and runs no bytecode at all.

### 7.3 Who does what

| Matter | Compile time | Runtime kernel | Host |
| --- | --- | --- | --- |
| Memory layout of the model | fixes `PackedStruct` layouts from `interface` declarations | — | holds the root |
| "Which attribute depends on which path" | finds all of it | — | — |
| "Which paths did this change" | the write set of each transaction | accumulates dirty bits | — |
| Creating nodes and writing attributes | emits straight-line code | reconciles regions and lists | executes `ui.*` |
| Which handler an event belongs to | hoists handlers, assigns capture slots | a table from hit node to handler | supplies the hit node |
| Styles | numbers the class-name literals and their combinations | — | loads the style table PocketJS's tool made from them |
| Effects | — | command queue, delivery queue, timers | host APIs and port implementations |
| Time | — | timers | virtual clock |

## 8. Constraints the engine imposes

Each row is a fact about quickjs-oxide on this branch, checked against the source, and what it forces on the design. They explain why many of the dialect's rules are what they are.

| | Fact | Consequence |
| --- | --- | --- |
| C1 | While any unique record exists, every native call marks `this`, the callee and all arguments as shared (`core/src/vm/native.rs`). Shared is permanent | In a strict build an object of the linear tree is never the `this` or an argument of a builtin method, of a host function or of code the compiler does not analyse. `items.map(...)`, `console.log(model)` and `JSON.stringify(model)` each end in-place updates for that subtree for good; each is a finding. The array operations that only borrow are separate functions compiled to loops (D19); data that ordinary code must hold lives in a shared island (D18); dynamic text needs host calls that do not mark their arguments |
| C2 | If a view function does not qualify as a borrow, or is native or bound, the borrow call marks the **root** as shared (`core/src/vm/interp.rs`) | View code is generated entirely by the compiler, and a strict build fails unless the planner grants the borrow |
| C3 | Planner limits: a function whose operand stack spills past the 256-register window gets ordinary semantics throughout; borrow planning covers at most 8,192 stack instructions for a function with a typed struct parameter; only the first eight parameters take part | The compiler splits generated functions to stay inside these limits; a component's flattened props use at most eight register parameters, the rest travel in slots |
| C4 | `step_linear` takes the state and returns early when the step function throws, so the state is lost (`src/engine/api/core/ops.rs`) | The engine must keep or hand back the state; the framework adds checkpoint recovery (D13) |
| C5 | `PackedStruct`: a type with an optional field `?` is not packed at all; at most 64 fields; a literal's keys must match a struct declared in the same file **in the same order**; a union field falls back to a general value slot; a `class` is never packed; layouts come only from TypeScript type declarations | A type with `?` has no packed layout, which is a finding (write `T \| null`); the compiler reorders the keys of model literals; the whole application is one compilation unit with one type environment |
| C6 | `JSON.stringify`, `for…in`, `Proxy`, adding or deleting a property and freezing each inflate a `PackedStruct` into an ordinary object and mark it shared for good | On the linear tree these are findings. Snapshots, persistence and developer tools use codecs the compiler generates from the layout |
| C7 | The only array operation reused in place is `Array.prototype.with` | Growing and shrinking (append, remove, insert, sort) need new linear array operations in the engine; until then they copy the array and count against the allocation budget |
| C8 | Generators and `async` functions take no part in Perceus; a parameter captured by a closure takes no part; a function with `finally`, or with parameter 0 live in a `catch` region, is not reused | In a strict build transactions and views contain no closure that captures the model, transactions contain no `try`, and event handlers are hoisted. A transaction is never `async`: a draft does not outlive its transaction |
| C9 | A code image is one classic script. Its fingerprint covers every source file of the engine core, so any engine change invalidates old images. The engine has no linker for modules | The compiler compiles the whole module graph as one unit (D10); an application is distributed compiled, and an image belongs to one engine build |
| C10 | One linear root per runtime. No timers in the engine. Only the host drains the promise job queue. There is no instruction-count budget, only an interrupt polled about every thousand back-edges | One application per runtime; time and scheduling come from the host's frame, and the kernel provides the timer functions packages expect; a frame budget is enforced by the host's interrupt |
| C11 | A host call costs about 560 instructions, with no fast path for integer arguments and no batching | How host operations are encoded — one call each, a command buffer, a dedicated opcode — is a backend choice settled by measurement (D12) |
| C12 | An image cannot run in place: instructions are decoded into lists on the heap and strings are interned | Code size counts against RAM |
| C13 | The ownership lattice has 11 states in code; the Lean proof covers an earlier 8-state version. With `perceus-stats` on, the fast path for packed structs is skipped | The proof must be brought up to the tree states the view borrow relies on; the counters are for verification builds, not for timing |
| C14 | The Perceus planner matches patterns over stack instructions. On a struct with children it accepts only these reads: number and boolean fields, nested struct fields, and `length` or an index on an array of structs. Reading a string, union or nullable field, or destructuring the parameter, costs the function its tree-borrow or tree-unique grant, and the whole state tree becomes shared (`src/engine/compiler/register/perceus.rs`). Separately, an update that changes only a top-level scalar field is not planned in tree mode when the state has children, and copies every time. Both are confirmed by experiment | The tightest constraint, but it lies in the planner, not in the ownership model: the validator's lattice already allows a value read from a unique tree to be compared, tested for null, branched on and read further. The answer is to extend the planner, with the validator and the proof (D16, [analysis and experiment](engine-tree-reads.md)), not to rewrite model types at compile time. Typed arrays stay out of the linear tree |

## 9. Decisions

### D1. Transactions express Update, not a `Msg` union and one large `update`

**Decision.** A state change is a named transaction: `const toggle = tx((t: Draft<Todo>) => { t.done = !t.done })`. A transaction is a message constructor and its update branch in one. The compiler gives each an integer id and generates the step function that dispatches on it. A change that is used in one place can be written where it is used: `update(item, (d) => { d.done = !d.done })`.

**Why.** Classic Elm's `Msg` union needs wrapping and forwarding at every level of nested components, its most criticized boilerplate. Transactions with lenses keep what matters of it — each kind of change is written in one place, in a form the compiler can analyse — and leave routing to the compiler.

**Rejected.** `update(msg, model)` with a `switch`: longer to write, and one dispatch function easily outgrows the planner limits of C3.

### D2. Draft syntax is compiled to in-place updates in the shapes the planner proves

**Decision.** A transaction body is written against a mutable draft (`d.count += 1`, `d.items.push(x)`). The front end emits, for each write, code in one of a fixed set of shapes that the Perceus planner plans as an in-place update: a spread update, a nested spread, a helper applied to a taken child, `arr.with(i, v)`, and the linear array operations the engine will add. The step and transaction functions declare that parameter 0 is a unique tree; a strict build fails if the planner cannot keep it so, and any other build reports it. What a draft means does not depend on this translation: a draft is copy-on-write (5.1), and the reference backend implements exactly that.

**Why.** Mutation syntax is what developers and code-generating models know best; in-place functional update is what the engine can verify and run. The translation between the two is mechanical, and the front end that does it knows every relevant fact.

**Rejected.** Having developers write the spreads by hand: nested updates are verbose, and the planner recognizes shapes — an experiment showed a semantically equal update, written inline instead of through a helper, falling back to copying ([record](engine-tree-reads.md#4-a-second-gap-found-in-the-same-experiments-shallow-updates-on-a-tree)). Generated code uses only shapes that each have a qualification test.

**An alternative instruction sequence, to be measured.** For a scalar field of the unique root, a direct slot write may cost fewer instructions than a spread with a reuse check. Whether to use it is decided by the comparison in [Stage A](plan.md#31-stage-a-foundations); the source language is the same either way.

### D3. An event handler is an arrow function, hoisted at compile time (my call)

**Decision.** `onPress={() => toggle(item)}`. A handler body is any JavaScript: it dispatches transactions, calls handler props, assigns local transients, and may loop, `await` or call into a package. The compiler hoists it to a module-level function and writes the values it uses into capture slots; the closure never exists at run time.

**Why.** It is what every front-end developer writes without thinking, and the form a code-generating model produces most reliably. A dedicated binding function such as `bindTx(s, tx, arg)` is one more thing to learn and expresses no more.

**Rejected.** Dedicated binding functions. Inline transactions were rejected here once, because a transaction needed a name to be logged and replayed; with D20 that reason is gone and they are allowed, as `update`.

### D4. A component is a function of one props object

**Decision.** `function Row(props: { item: Focus<Todo>; onRemove: () => void })`, used in JSX in the standard way. The compiler flattens props into positional parameters and slots; no props object exists at run time. The root view is a function of the model: `view(m: Focus<Model>)`.

**Why.** TypeScript's own JSX checking then works unchanged (G3): prop names, prop types and required props are checked by the standard language service.

### D5. Dependencies are found at compile time per model path; dirty bits are allocated by read class

**Decision.** For every dynamic expression the compiler finds the set of model paths it reads, and for every transaction the set it writes. Dirty bits go to classes of paths that are read by the same set of bindings; when one word is not enough several are used and summarized at component boundaries; past a configured budget the deepest classes are merged into their parents.

**Why.** One bit per field or per path outgrows a machine word or two on any real model. Read classes need far fewer bits than there are paths; because I7 makes a false positive harmless, merging costs some re-evaluation and no correctness.

**Rejected.** Run-time dependency tracking (signals); re-evaluating everything on every commit (slower as the interface grows).

### D6. Lists: keyed reconcile, a dirty-row buffer, index views

**Decision.** `<For>` reconciles by key. A write to one row records its index in a small dirty-row buffer and the patch touches only those rows; only a structural change (insert, remove, reorder) runs the full keyed reconcile. Filtering and sorting are expressed with `where` and `order`, or with `select`, which produces an index view.

**Why.** The most common update is "change one field of one row", and it should cost O(1). Materializing a filtered array would give each element two referrers and break I1; it is a finding.

### D7. Local transient state lives with the component instance

**Decision.** `const ui = local({ open: false, text: "" })` allocates slots per component instance. A handler may assign `ui.open = !ui.open` directly. Numbers, booleans and strings live in typed slot stores; a field of any other type is kept in an ordinary array.

**Why.** Without it, presentation state has nowhere to go and escapes into module variables. As scalars and strings it raises no ownership question, lives in typed arrays, and is saved as a few numbers. A local transient may hold any other value as well; it may not, in a strict build, hold an object of the linear tree.

**Rejected.** Pure Elm's "everything in the model": expansion flags and input drafts in the model bloat it and its transactions, and authors route around it. A hidden model subtree for local state: instances inside a list would need a parallel array reordered with the keys, which is not worth its complexity.

### D8. Effects are called directly; a port is a typed way to do it

**Decision.** A handler, a transaction or any function may call a host API, start a timer, `await` a promise. Nothing has to be wrapped. A result that arrives later enters the model the way everything does: the callback or the continuation calls a transaction (I3).

A **port** remains as an optional layer over the same host APIs, with three member forms: command, request, stream. It adds three things a direct call does not have. A command sent with `fx.send` runs only if its transaction commits. A stream is tied to a subscription, so the host keeps a sensor running exactly while some state wants it. A port's declaration is typed, and a test can replace its implementation.

**Why.** An earlier version of this design required every effect to be command data on a port. The reason was replay: only data can be logged and suppressed when a run is played again. Replay is no longer a goal (D20), and without it the requirement only stood between an author and the device.

**What stays true.** A view is evaluated whenever something it reads is dirty, so an effect written in the body of a view runs at those times, as it would in any framework that re-renders. Effects belong in handlers, transactions and subscriptions.

### D9. One front end, the existing one

**Decision.** The engine keeps the front end it has on the main line — lexer, parser, linear IR, name resolution, stack code, register lowering with the Perceus planner — and that front end learns TSX and the framework's constructs. There is no separate parser for the dialect and no round trip through generated source text. The syntax-tree, HIR and MIR pipeline on the branch `feat/compiler-design` is not adopted: the project has no need for an optimizing middle end, and that pipeline is more machinery than the task calls for.

**How.** The parser handles JSX, transaction bodies and handler arrows the way it already handles classes, destructuring and TypeScript: as it parses. Three additions carry the rest, and they are the only new structures:

1. **A view description.** When the parser meets JSX in a component it records a small tree: elements, attributes, regions. A dynamic attribute or child keeps its expression as ordinarily compiled code.
2. **Summaries.** For each function the front end records the model paths it reads through each parameter, the paths a transaction writes, and whether it is pure. They are computed after name resolution, on the resolved code of the marked constructs, so scoping is the engine's own.
3. **A link step.** All modules of an application are compiled into one unit with one type environment. Then the global assignments are made — dirty bits, handler ids, style ids — and the mount, patch and step functions are emitted through the same function builder as any other code.

**Why not a separate front end.** An earlier draft of this design had one: its own parser, lowering to annotated TypeScript text that the engine then compiled. Its only justification was to avoid touching the engine's front end. It would have meant two parsers and two implementations of scoping to keep in agreement, positions that need remapping, and a text round trip that discards what the front end knows.

**Why not a general syntax tree.** The analyses the framework needs concern a few specific constructs — which paths an expression reads, which paths a transaction writes, which parts of a JSX tree are static — not arbitrary program transformation. They can be had by marking those constructs during parsing and reading the resolved code afterwards. The internal representation of the three additions is the implementer's choice.

**Ownership.** The Perceus planner stays where it is and is extended there (D16). Generated functions declare how they receive the model — a unique tree for a step, a borrowed tree for a view — and the planner's answer comes back with a source position: an error in a strict build, a finding in the report otherwise.

### D10. The module graph is one compilation unit; images are served by engine fingerprint

**Decision.** The compiler takes the whole module graph of an application, the packages it imports included (D21), and produces one image. An `import()` with a literal specifier is compiled into the same image and resolves at once; nothing is loaded later. An application is distributed compiled: the device has no compiler and receives no source. A device accepts only an image whose engine fingerprint matches its own. How an image built for one engine version stays valid on the next is deferred by the requester's decision, until the design is ready to ship.

**Why.** C9 and C5: an image is one script tied to an engine build, and model literals pack only against layouts in the same unit. The framework's analysis also needs the whole program: transactions and views refer to each other across modules, and a helper's summary is computed along the call graph.

### D11. Class names are numbered here and translated by PocketJS

**Decision.** This layer does the part only the view compiler can do: it collects the class-name literals of every view, enumerates the combinations of conditional class names, gives each an integer id, emits those ids into the generated code, and writes the list as `styles.json`. Translating a class name into a style record, evaluating the theme, writing the style table, baking assets and writing the bundle are done by PocketJS's tools, from that list. `qjsc` has no `pack` command.

**Why.** At run time no string is passed, only an id, so the numbering has to happen where the code is generated. The meaning of `flex p-4 bg-slate-900` is PocketJS's and is already implemented there. An earlier version of this design had `qjsc` implement the same semantics again in Rust and write an identical table, for one reason: a toolchain with no Node.js. That goal no longer holds in that form — packages come from a package manager and assets were always baked by PocketJS's tools — and a second implementation that must stay byte for byte equal to the first is a standing cost with nothing behind it.

**Checking a name.** Whether a class name exists is a question about PocketJS's vocabulary. `styles.json` records every name with its position in the source, so PocketJS's tool reports an unknown name at the place it was written (`PUI503`). To report it earlier, in `qjsc ui check`, `qjsc` reads the vocabulary as a data file that PocketJS publishes (my call); it does not implement the meaning of any name.

### D12. The encoding of host operations is a backend choice

**Decision.** Generated code emits host operations through a thin layer, and the backend picks one of three encodings: a host function call per operation; writes into a typed-array command buffer flushed once per frame; a dedicated host-call opcode. The default is chosen by the Stage A measurement and may differ by target.

**Why.** C11. The relative cost depends on interpreter details and on how the host binds its functions, and there are no numbers yet.

### D13. Error recovery: a checkpoint, plus an atomic mode in development

**Decision.** After a transaction throws, the model may be partly rewritten, even with a field moved out, and cannot be used. The runtime keeps an encoded checkpoint; on failure it decodes a new model from it, repaints everything, and passes the error to the application's handler. In a development build the root is cloned before every step, so a transaction is truly atomic and the failing one is reported precisely. A transaction that runs on a copy (5.3) is atomic by construction: the model it started from is untouched until the copy is written back.

**Why.** In-place update and atomicity cannot both be free, and a developer can write a transaction that throws. C4 shows that today an exception simply loses the state.

### D14. Animation in 1.0 is style-level transitions and scroll physics

**Decision.** `transition-*`, `duration-*` and `animate-*` classes run natively in PocketJS; scroll containers have inertia and overscroll built in. There is no JavaScript-driven spring or timeline API.

**Why.** The requester excluded the two-track animation work from this design. Style-level transitions need no JavaScript per frame and fit the architecture as it is.

### D15. Name and location (my call)

The name stays Perceus-UI and the package `perceus-ui`. The runtime package lives in this repository at `packages/perceus-ui`, because it must change in step with the compiler. The guest and bundle support PocketJS needs exist in early form on the requester's forks ([Implementation, section 8](implementation.md#8-pocketjs-integration)).

### D16. Model types are written as TypeScript writes them; the planner is extended to support them

**Decision.** Unions, nullable types and string fields appear in the model as usual and take their natural layout: each union variant is its own struct, and a nullable field holds a struct or `null`. The Perceus planner is extended to accept reads of such fields and to plan an update of a top-level scalar as an in-place update of the tree (engine items E13 and E14). By the requester's decision the extension is carried all the way, including the validator's rules and the Lean proof.

**Why.** C14's limit comes from the planner's caution, not from the ownership model. The validator's lattice already says that a value read from a unique tree may be compared, tested for null, used in a branch and read further, and may be turned into a freely usable value by an existing instruction. In an experiment, accepting reads that only inspect took about ten lines in the planner; views with a string comparison and a null test then received the tree borrow, 36 collections over 200,000 iterations became none, the output equalled plain JavaScript, and the heap invariants held under frequent collection. The layers, the evidence and the checks each layer needs are on [their own page](engine-tree-reads.md).

**Rejected.** Flattening a union at compile time into one struct with a numeric tag and every variant's fields, and a nullable type into a presence flag: it avoids the limit, but it complicates the compiler considerably, a union then occupies the sum of its variants, and a directly recursive type cannot be expressed. The planner extension also benefits all TypeScript code, not only this framework.

**One compile-time optimization that stays.** A union of string literals may be folded to a small integer, which compares faster and lives in a number slot. Whether to do it is decided by measurement and does not change semantics.

### D17. Errors, findings and notes; a strict build for releases

**Decision.** The compiler refuses a program only where a construct has no meaning. Everything that costs speed is a finding: the program runs, and the build says where and how much. Everything that may surprise is a note. A strict build refuses findings; strict is off during development and on for a release ([5.3](#53-errors-findings-and-notes)). The only fallback is in transactions: one the compiler cannot keep in place runs on a copy.

**Why.** "Loses in-place update" and "is wrong" are different failures. A model object that gains a second referrer is copied at its next update, in that subtree only, and nothing else happens (5.1). Rejecting such code during development makes the first hour with the framework a wall of errors about forms every JavaScript developer writes. A release still gets the full guarantee, because a strict build accepts only programs whose linear tree is known to be updated in place.

**History.** This decision was reached in three steps on 2026-12-08 and 2026-12-09. The first version of this design rejected every loss of linearity. The second separated "rules of meaning", which stayed errors in every build, from "rules of speed", which became findings, and ran an application with findings as a whole on the reference backend. The requester then pointed out that most of the rules of meaning — no module-level state, effects only through ports, no clock or random number in a transaction — existed for the sake of determinism and replay, which the product does not need (D20), and that outside transactions there is nothing to fall back from: ordinary JavaScript there has one way of running. What is left as an error is the short list in 5.3, and an application always runs compiled code.

**Rejected.**

- *Annotating functions as collecting or not collecting* (`@gc`, `@zero_gc`). Whether memory is shared is a property of data, not of functions. Sharing is declared on the data (D18), and allocation is tied to the visible points where a value crosses between the linear tree and ordinary JavaScript.
- *Running an application with findings on the reference backend*, as the second version did. One slow line would slow the whole application, and a development build would say nothing about frame time.
- *A second renderer for interfaces built by ordinary code*, so that `items.map((it) => <Row />)` would run as written. It would put element objects and a comparison of trees back into the application (I6) and make every compiled component meet a generic one at some boundary. The form is an error with a mechanical fix instead.
- *Warnings with no strict mode.* A warning nobody has to fix does not protect a release.

### D18. Three outlets to ordinary JavaScript: derived values, shared islands, direct calls

**Decision.** Application code may use ordinary JavaScript — a library, a helper the compiler cannot analyse — in three ways, none of which is a port.

1. **A derived value may hold anything.** A `const` in a component body can be an array, an object or a library's result. It is cached with the instance, computed again when a path it reads is dirty, and is part of neither the model nor a snapshot.
2. **A shared island in the model.** A model field of type `Shared<T>` holds ordinary immutable data managed by the collector. It has no packed layout and takes no part in in-place update, and any code may read it and keep it. `T` is any type; what is plain data in it is saved with the model (D20). A write inside an island copies along the path, and for dirty tracking the whole field counts as changed.
3. **A direct call.** A view, a handler or a transaction may call any function and use its result. Nothing is asked of the function, and ordinary helper modules are regular `.ts` files with **no special filename suffix** (no `.plain.ts` convention is needed — ownership is a property of the data, not the filename). If a view calls one whose result depends on state the framework does not track, the build notes that the interface will not follow that state (I4).

A value crosses between the two worlds at two named functions. `share(x)` gives the shared form of a value: an ordinary value is adopted as it is, a slice of the linear tree is copied out. `pack<T>(x)` gives the linear form: a new, uniquely owned value of model type `T`, built by copying. These crossings are where allocation happens; they are visible in the source and counted in the build report.

**Why.** JavaScript computation is always there: a date library, a parser, a fuzzy search. The earlier version of this design left it two homes, a pure helper written inside the dialect or a port. A port is asynchronous and makes a round trip through a message for what is a function call, and the dialect cannot express most code that already exists. With neither fitting, developers would go around the architecture. The three outlets keep the one property that matters — the linear tree stays unshared — by keeping ordinary code away from the tree's objects, not away from the application.

**Ports** are optional (D8).

**Rejected.** Lending the linear tree to ordinary code under a borrow. A borrow is safe only if the callee keeps nothing, and that cannot be known of code the compiler does not analyse; the engine marks every argument of such a call shared for exactly this reason (C1). A call that lends without marking is kept for host operations that are leaves — they take numbers and strings and never call back into JavaScript, as `ui.setText` does — and is not extended to builtins that can re-enter, such as `JSON.stringify` or the array iteration methods.

### D19. Standard methods are not reinterpreted

**Decision.** A standard method written on a value that a view reads is the builtin, with its standard meaning and its standard implementation: `m.items.filter(p)` calls `Array.prototype.filter`. The compiler does not turn it into a loop and does not fuse a chain of such calls. The operations that only borrow are functions with names of their own, imported from `perceus-ui`: `some(a, p)`, `count(a, p)`, `select(a, { where, order })`. On an array of the linear tree a standard method is a finding (my call): its suggested fix is the named function, and a strict build refuses it.

A draft is the one place where the compiler chooses an implementation. Draft writes are the framework's notation for an update (D2), and every draft operation that shares its name with a standard method has exactly that method's result.

**Why.** What is written is what runs. A rewritten `filter` that differs from the builtin in any corner — holes, the order of callbacks, an exception half-way — would make compiled code and the reference backend disagree in a way the source does not show. Fusing a chain needs purity and alias analysis across calls, which is the optimizing middle end this project chose not to have (D9). A function with its own name costs one import and makes the cheap form visible at the place it is used.

**Rejected.** An earlier version of the programming model listed `a.some(p)`, `a.find(p)` and `a.reduce(f, init)` as method forms that are "compiled to loops". They are now the functions `some`, `find` and `reduce`.

### D20. Nothing is asked of an application for the sake of determinism

**Decision.** Recording a run and replaying it is not a goal of this framework, and no rule exists to make it possible. An application reads the clock, draws random numbers, keeps state in module variables and calls the device where it likes. Perceus-UI has no tape format, no replay command and no time-travel tool of its own.

**What is kept, and why.** Two things that used to travel with replay stand on their own.

- *Saving and restoring the model.* The codecs the compiler generates from the model's type let an application be reloaded during development, updated without losing its state, persisted, and recovered after a transaction fails (D13). A field that cannot be encoded is not saved, and the build says so.
- *Repeatable tests of the compiler.* The semantic differential runs one program on compiled code and on the reference backend and compares scenes. Both runs have to see the same inputs, which the test host arranges by supplying the clock and the random seed itself; the engine takes both from its host. That is a property of the test host, not of applications.

**Why.** The requester's judgement is that determinism and replay do not matter to the product, and that their real use was to make the framework easier to test. That is correct. The tests keep that use without asking anything of applications, and the rules that existed for replay are withdrawn: effects only through ports (D8), no clock or random number in a transaction, transactions declared by name at top level, messages that carry only plain data, and no module-level mutable state.

### D21. Any package that needs no DOM

**Decision.** An application imports npm packages and calls them from views, handlers and transactions. `qjsc` resolves them itself: `node_modules`, the `exports`, `module` and `main` fields of `package.json`, ES modules and CommonJS, cyclic imports with their standard meaning. A package is ordinary JavaScript and is compiled as such, into the application's image. Installing packages is the job of the developer's package manager; building needs only the files it leaves on disk.

**The boundary is the environment, not a rule.**

- A package that reads `document` or needs the run-time of React, Vue or Solid has nothing to run against. Component libraries written for those are out of reach by the nature of the architecture.
- A package uses the globals it finds. The engine supplies the language's own; the kernel supplies the timer functions, `queueMicrotask` and `console`; anything further (`fetch`, `TextEncoder`, `URL`, `crypto`) exists where the host provides it. The compiler sees every global a package refers to and notes the ones the target does not have.
- A package's code is decoded into RAM and what it allocates is collected. The build report gives the size and the call sites of each one.

**Why.** Computation written in JavaScript already exists, and an author should not have to ask whether a date library or a parser is allowed. Under D18 it only matters what data a package is handed: scalars, a shared island or a copy cost nothing extra; an object of the linear tree becomes shared, and the build says so.

**Connecting a package that changes by itself.** A state machine, a cache or an event emitter changes when it likes, and the interface follows tracked state only (I4). A subscription takes any source that can be subscribed to and unsubscribed from, and calls a transaction when the source reports a change; when the subscription starts and ends is decided by the model, like every subscription. There is no component life-cycle hook: what a component needs while it is shown is a subscription whose condition is the state that shows it, and what it needs once on entry belongs to the transaction that causes the entry.

### D22. An application can be replaced under its state; loading in parts is kept open

**Decision.** Because the whole state of an application is one value apart from its code (D20), the code can be replaced while the application is in use. At a frame boundary the host asks for the encoded model, loads the new image in a fresh runtime, and restores the model there: decoded directly when its structure is unchanged, through `migrate` when it is not, and from `init` when there is no `migrate`. The interface is mounted again from the model, and so are the subscriptions, which are a function of the model. What does not survive is whatever was outside the model: local transient state, timers, and asynchronous work that had not finished.

This is the same mechanism as hot reload during development and as recovery after a failed transaction. For 1.0 it is the one way an application changes: as a whole.

**Kept open.** Loading compiled parts of an application on demand, replacing one part, and a base shared by several applications are not designed here and are not in 1.0. Three choices keep them possible:

1. generated code reaches the kernel through a narrow table of entry points, not through the kernel's internals;
2. the numbers generated code depends on — transactions, handlers, dirty bits — are assigned within a part of the program, not in one sequence across all of it, so that a change in one part does not renumber another;
3. the only data two parts share is a slice of the model, matched by the content of its type. The engine already matches struct layouts this way.

**Why.** Installing and replacing a whole package is something any loadable format gives. Changing the code under a running application without losing where the user was is not, because it needs the state to live apart from the code. Here that follows from the architecture and costs almost nothing, so it is stated as a capability. Loading in parts needs support from the host and the package format as much as from this layer, and waits for a need.

### D23. The loader is a trust boundary

**Decision.** Applications are distributed compiled, and some are written by other people. An image is checked by the engine's validator when it is loaded, and what it may reach is whatever the host mounts for its runtime. The validator therefore has to hold against an image built to defeat it, and an image that passes must not be able to stop the device: it may fail, exhaust its own heap limit or be interrupted, and nothing more ([E15](implementation.md#9-engine-work-items)).

**Why.** Until now the validator was a second line of defence behind this project's own compiler, and was tested as one. "Safe to distribute" is part of what this framework is for (2.1), and it cannot be offered by a loader that accepts bytecode at the trust level of native code.

## 10. Relation to what exists

**PocketJS's framework layer.** `framework/` in PocketJS implements three adapters — Solid, Vue Vapor and Octane — over one mirror tree in JavaScript, and depends on Bun and Babel. The list of what it offers (`Screen`, `Focusable`, `FocusScope`, `FocusGrid`, `For`, `Portal`, `Modal`, `VirtualList`, `TextField`, gestures, scrolling) is the **parity list** for Perceus-UI 1.0. The two coexist: the manifest's `app.framework` gains a value and the host picks the guest.

**The firmware's AOT mode.** PocketJS has a separate route that compiles an application to Rust and links it into the firmware, with no JavaScript engine. This project does not depend on it and shares no code with it. It appears in this design in one role only: it is the mode the StopWatch firmware recommends today, and so a ready performance reference on the device (section 4.2).

**The `feat/compiler-design` branch.** Not used; see D9.

**The prototype branch.** v1 is written from scratch and does not aim at compatibility or parity with the prototype on `feat/perceus-ui-framework`. What that prototype exposed is recorded in [Prototype audit](prototype-audit.md) as background.

## 11. Completeness

The stage column points at the [stage](plan.md#3-stages-and-exit-criteria) that delivers the capability.

| Capability | React | Solid | Svelte 5 | Perceus-UI | Required | Stage |
| --- | --- | --- | --- | --- | --- | --- |
| Components and props | function components | function components | single-file components | function components, props flattened at compile time | yes | C |
| Children and slots | `children` | `children` | snippets | `children` and named slot props, inlined at compile time | yes | C |
| Conditions and branches | expressions | `Show`, `Switch` | `{#if}` | `Show`, `Switch`, `Match`, `keepAlive` | yes | C |
| Lists | `map` with `key` | `For`, `Index` | `{#each}` | `For`, `Index`, dirty-row buffer, index views. A list written as `map` over JSX is an error with a rewrite to `For` | yes | C |
| Long lists | third party | third party | third party | built-in `VirtualList` | yes | F |
| Application state | external library | store | runes | one linear model and transactions | yes | B |
| Component-local state | `useState` | signal | `$state` | `local` (scalars and strings) | yes | C |
| Derived state | `useMemo` | memo | `$derived` | a `const` in the view holding any value, guarded by its dependencies at compile time | yes | C |
| Effects | `useEffect` | effect | `$effect` | direct calls, timers and promises in handlers and transactions; subscriptions for anything with a lifetime; no component life-cycle hook | yes | D |
| Asynchronous data | `use`, Suspense | resource | `await` blocks | `async` handlers that commit through transactions; `AsyncData`, request ports and `task` subscriptions | yes | D |
| Existing JavaScript libraries | any | any | any | any package that needs no DOM, resolved from `node_modules` and called directly; data it must hold lives in a `Shared<T>` island; one that changes by itself is connected with a subscription | yes | C |
| Context | Context | Context | context | compile-time constants and ports; no run-time context object | yes | F |
| Error boundaries | yes | yes | yes | application-level recovery and a view `ErrorBoundary` | yes | D |
| Overlays | Portal | Portal | none built in | `Portal`, `Modal`, an overlay layer | yes | F |
| References and measurement | ref | ref | bind | hit rectangles and layout read-back (needs a host operation) | yes | F |
| Routing | third party | third party | SvelteKit | a navigation slice in the model with `Stack` and `Tabs` | yes | F |
| Forms and text input | controlled components | controlled | bind | `TextInput` on PocketJS's input-method contract | yes | F |
| Focus navigation | browser | browser | browser | `focusable`, `FocusScope`, `FocusGrid` | yes | F |
| Transitions | third party | third party | built in | style-level transition classes, run natively | yes | C |
| General animation | third party | third party | built in | outside 1.0 | no | — |
| Internationalization | third party | third party | third party | compile-time string tables | no | after H |
| Type checking | TS | TS | TS | the standard TS language service plus dialect checks; narrowing follows standard TS | yes | B |
| Hot reload | Fast Refresh | HMR | HMR | whole-application reload that keeps the model | yes | G |
| Updating a running application | reload | reload | reload | the code is replaced under the model, which is restored or migrated | yes | D |
| Developer tools | DevTools | DevTools | DevTools | model inspector, message log, frame-cost panel | yes | G |
| Testing | Testing Library | same | same | headless hosts, transaction tests, scripted input | yes | D |
| Server rendering | yes | yes | yes | a non-goal | no | — |

## 12. Risks

In order of impact; triggers and responses are in the [risk register](plan.md#7-risk-register).

1. **The performance advantage does not show up, or is small.** There are no numbers yet for frameworks compared on the same engine, nor for OXIDE mode on the device. Stage A builds the baseline; the end of Stage C is a checkpoint with a real continue-or-stop decision.
2. **The planner has more gaps than are known.** C1, C4, C7 and C14 all need engine changes, and each runs the repository's full Perceus verification and the performance Sweep. C14's two gaps were confirmed only while this design was reviewed and tested; Stage A includes a systematic qualification survey so that others surface early.
3. **Landing on the device spans repositories.** The guest and the packer exist in early form and the Rust toolchain for the S3 is already used in PocketJS's build, but this path has no measurement, and a failing step loses the state.
4. **The interface has a fixed vocabulary, and findings arrive late.** Computation is free, but the interface is written with `<For>`, `<Show>` and `<Switch>`, and the most common React idiom, a `map` that returns JSX, is an error. The diagnostic carries the rewrite, and whether authors and code-generating models take to it is what the rehearsal at the end of Stage C measures. The other half: an application can be developed permissive and meet its findings only when a release is built. The count is shown at every build, and a strict check belongs in continuous integration.
5. **Front-end changes disturb JavaScript behaviour.** TSX parsing, the view description and the link step are added to a front end that Test262 and the position cases hold to QuickJS's behaviour; the additions must leave ordinary programs exactly as they are.
6. **Images are tied to the engine build.** C9 means every engine upgrade recompiles every distributed application.
7. **The ecosystem claim rests on the engine.** D21 admits any package that needs no DOM, but whether a given package runs depends on the engine's conformance, on the globals the device has, on its RAM and on the interpreter's speed. None of this has been tried with real packages. A set of them is run on the engine in the first stage, before anything is promised.
8. **Third-party images.** D23 makes the loader a trust boundary, which it was not built as. What the validator accepts, and whether a validated image can stop the device, have to be examined with hostile input.
9. **Footprint and breadth.** A JavaScript engine, decoded code and a kernel take memory before an application does anything, and the component kit stays small in 1.0 by the requester's decision. The examples on the StopWatch are what shows whether the footprint is acceptable and what the kit lacks.
