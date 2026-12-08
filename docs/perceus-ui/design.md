# Perceus-UI design

This page fixes what Perceus-UI is and is not, the invariants it must keep, and the reason for each main decision together with what was rejected. The language and API a developer sees are in [Programming model](programming-model.md); the compiler, the runtime and the host contract are in [Implementation](implementation.md); tools, tests and release gates are in [Quality and tooling](quality-and-tooling.md); the order of the work is in [Plan](plan.md).

A decision marked **(my call)** is a default the designer chose and the requester can overrule. Everything else comes from the requester's brief and answers, or follows directly from the state of the engine and of PocketJS.

## 1. What it is

Perceus-UI is the application layer of PocketJS on quickjs-oxide. It has four parts:

- **a restricted TSX dialect**: standard TypeScript syntax, `interface` for state, function components for the interface, Tailwind class names for style;
- **compiler support inside the engine's own front end**, driven by `qjsc`, which turns the dialect into flat code that calls the host's `ui.*` operations directly, and into a style table;
- **a small runtime kernel**: a message queue, slot caches, list and branch regions, subscriptions, input recognition;
- **a host contract**: the host holds the single state root and drives each frame in a fixed order.

An application ships as a code image (`.oxc`) and a style table inside a PocketJS `.pkb` bundle.

## 2. Why

1. PocketJS's native layer already owns the retained scene tree, layout, damage tracking and rasterization, and exposes only integer-handle `ui.*` operations. What is left of a frame is the JavaScript that decides which operations to call.
2. Existing frameworks were built for the browser DOM and for engines with a JIT and a generational collector. A virtual DOM rebuilds a tree in the JavaScript heap on every update. Run-time signals keep a graph of closures alive. Both are expensive in a bytecode interpreter, and both make the state objects shared, which turns off Perceus's in-place reuse.
3. The Elm architecture — one model, explicit updates, a view that is a pure projection of the model, effects and subscriptions that follow the state — lets three things line up: the model can be a tree with one owner, the view's dependencies can be found at compile time, and every state change can be recorded and replayed.

Section 4 gives the measurements behind point 2 on the first target device.

## 3. Goals, non-goals and anti-goals

### 3.1 Goals

| | Goal | What it means in practice |
| --- | --- | --- |
| G1 | **Performance** | The cost of an update follows what changed, not the size of the interface. Periodic updates leave no garbage for the collector ([scope](implementation.md#10-memory)). The comparisons in [Release gates](quality-and-tooling.md#8-release-gates) hold |
| G2 | **Completeness** | Every row marked required in the [completeness table](#11-completeness) is implemented and documented at 1.0. The StopWatch factory application is written in v1 with **no module-level mutable state**. PocketJS's cross-framework benchmark applications are ported |
| G3 | **Usability** | The source is standard TSX and type-checks in an editor with the ordinary TypeScript language service. Every compile error has a code, a position in the original source and a suggested fix. One command goes from `.tsx` to an installable bundle |
| G4 | **Reliability** | Any state of a running application can be exported as a model snapshot plus an input tape and replayed frame by frame on a headless desktop host. In-place ownership of the state is checked at build time, not left to convention |
| G5 | **Portability** | The same source produces the same scene tree, bit for bit, on the device, a desktop host, a headless test host and a web simulator. On the desktop, several windows are several runtimes (C10); one model shared across windows is outside 1.0 |
| G6 | **A self-contained toolchain** | Building, checking, testing and packing application code need no Node.js, Babel or JavaScript bundler |

### 3.2 Non-goals

- **A general web framework.** No server rendering, hydration, full DOM or CSS. On the web there is a simulator host for previews and a playground.
- **All of TypeScript.** This is a dialect with static rules; valid TypeScript is not always valid Perceus-UI.
- **A general JavaScript-driven animation system.** The requester set the unsettled two-track animation work aside. 1.0 has style-level transitions and scroll physics only (D14).
- **Loading component code at run time.** No `eval`, no dynamic `import()` of source.
- **Source compatibility with React or Solid libraries.**

### 3.3 Anti-goals

Each of these would cancel a core benefit, so none is adopted however convenient:

- a run-time dependency graph, virtual nodes or a shadow node tree;
- a view, subscription, closure or cache that holds a reference to a model object;
- module-level mutable state in application code;
- silent degradation: a function that falls back from in-place update, an unknown class name, a transaction that cannot be routed — each is a build error. A trade that costs only speed (merged dirty bits, an array operation done by copying) must appear in the build report;
- a Node.js dependency in the build path of application code.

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

These nine statements carry the design. Every language rule and every compiler check traces back to one of them.

| | Invariant |
| --- | --- |
| I1 | **One linear root.** A runtime has exactly one model root, held by the host. No JavaScript location that outlives a call — a closure, a module variable, a cache slot, a capture slot, a subscription's dependency — holds a reference to the model or to any object inside it |
| I2 | **Updates own, reads borrow.** The step function consumes the root and returns it. Views, subscription functions and codecs borrow it read-only and let nothing escape |
| I3 | **A message is data.** State changes only because of a message. A message is (transaction id, lens, arguments); it can be serialized, logged and replayed |
| I4 | **Effects go through ports.** A transaction body calls no host capability. An effect is command data the transaction emits; a port runs it after the commit, and a result comes back as a message at a frame boundary |
| I5 | **One turn per tick.** Within a frame the order is fixed: input, messages, step, patch, subscription reconcile, commands. Native code never calls JavaScript in the middle of a frame |
| I6 | **No graph and no tree at run time.** There is no dependency graph, no virtual node, no tree of node objects. A mounted component instance is a few slots in typed arrays |
| I7 | **Dirty bits are conservative; slots are exact.** A dirty bit may be set when nothing changed, never the reverse. Whether the host is called is decided by comparing against a cached scalar. A cache slot holds numbers, never a model object, and object identity is never used to detect change |
| I8 | **No silent degradation.** Code that breaks I1 or I2 is a compile error reported at its place in the source. When the engine cannot plan a step as an in-place update or a view as a read-only borrow, the build fails |
| I9 | **Determinism.** `state[n+1] = F(state[n], input[n], deliveries[n])`. Time is the host's virtual clock; randomness and outside results enter through ports |

The second half of I7 deserves a word. After an in-place update the old value no longer exists: the object's identity is the same and its content is different. "Equal references mean unchanged", which Elm and React use to skip subtrees, is **wrong** here. Change can therefore only be detected on the writing side. The compiler knows which paths each transaction writes and records them as dirty bits; the view uses the bits to decide what to re-evaluate and a cached scalar to decide whether to call the host.

I5 and I9 restate PocketJS's own determinism rule (`docs/DETERMINISM.md`, `docs/RUNTIMES.md`); they add nothing new.

## 6. Kinds of state

A framework that offers only "the model" pushes application authors to keep expansion flags, numeric buffers and device calls in module-level variables, and the guarantees of the architecture go with them ([an instance of exactly this](prototype-audit.md#3-the-one-finding-that-matters)). v1 names six kinds of state and says where each lives, who may change it and whether it is part of a snapshot.

| Kind | Lives in | Changed by | In a snapshot | Examples |
| --- | --- | --- | --- | --- |
| **Model** | the linear root | transactions | yes | the to-do list, the current page, alarm settings |
| **Slice** | a subtree of the model; a component reads it through `Focus<T>` and writes it through transactions | transactions on that slice | yes | one page, one window, one row |
| **Numeric workspace** | a named fixed-length buffer (`Float32Array` and the like) declared at module top level, owned by the runtime and outside the linear tree | transactions, element by element | yes | spectrum, particles, a waveform ring |
| **Local transient** | the session's slot banks, one set per component instance; numbers, booleans and strings only | that component's event handlers | optional | expanded or not, an input draft, a scroll offset |
| **Derived value** | nowhere; a `const` in a view, or an index view produced by `select` | — | no | items left, a sorted order |
| **The outside world** | behind ports | the host | no | clock, sensors, files, network |

Three rules go with the table:

1. **An application module has no module-level mutable binding.** `let`, `var` and a reassigned module-level object are compile errors; constants, types, transactions and port declarations are free. The one exception is a numeric workspace declared with `buffer(...)`: it holds only numbers, so it raises no ownership question, it is written only inside transactions, and it is part of every snapshot. A port's host implementation lives in a separately marked host module.
2. **A local transient dies with its instance.** Anything that should outlive an unmount belongs to the model.
3. **A derived value is never an array of model objects.** Filtering and sorting produce an index view (an `Int32Array` owned by the runtime), not a new array that references model elements, which would break I1.

## 7. Architecture

### 7.1 Layers

```
  application source (TSX dialect)        theme and manifest
            │                                    │
            ▼                                    ▼
 ┌────────── qjsc ui: one Rust binary, the engine's own front end ─────────┐
 │ parse (JS, TS, TSX) → resolve names → model layout → transactions       │
 │ → views (dependencies, slots, handlers) → styles (Tailwind subset)      │
 │ → stack code → register code with planned in-place updates → image      │
 └──────────┬─────────────────────┬─────────────────────┬──────────────────┘
        app.oxc              styles.bin          positions and manifest
            └──────────────── .pkb bundle ───────────────┘
                                  │
 ┌────────────────────────────────▼────────────────────────────────────────┐
 │ host: PocketJS Oxide guest / qjs test host / web simulator              │
 │   holds the linear root · drives pre → step → view → post               │
 │   retained scene tree ui.* · input · virtual clock · port implementations│
 └─────────────────────────────────────────────────────────────────────────┘
```

### 7.2 One frame

1. **pre.** The host hands this tick's input (the button mask, the touch contacts, the node each contact hit) to the kernel. The kernel recognizes gestures, advances timers, accepts port deliveries, and writes the outcome into the queue as messages.
2. **step.** If the queue is not empty, the host passes the root, owned, to the step function. It dispatches each message to its transaction by transaction id and lens, returns the new root, and accumulates dirty bits.
3. **view.** If any bit is dirty, the host lends the root, read-only, to the view. The view walks the component tree from the top, skips unchanged subtrees by their dirty masks, and for each changed binding compares against its slot before calling the host.
4. **subscription reconcile.** The subscription function runs again only when a path it reads is dirty.
5. **post.** This frame's commands run; the host is told the next tick at which it must wake the application.

With no input, no timer due and no per-frame subscription, the host skips the frame on the strength of the last `post` result and runs no bytecode at all.

### 7.3 Who does what

| Matter | Compile time | Runtime kernel | Host |
| --- | --- | --- | --- |
| Memory layout of the model | fixes `PackedStruct` layouts from `interface` declarations | — | holds the root |
| "Which attribute depends on which path" | finds all of it | — | — |
| "Which paths did this change" | the write set of each transaction | accumulates dirty bits | — |
| Creating nodes and writing attributes | emits straight-line code | reconciles regions and lists | executes `ui.*` |
| Which handler an event belongs to | hoists handlers, assigns capture slots | a table from hit node to handler | supplies the hit node |
| Styles | turns class names into style records and integer ids | — | loads the style table |
| Effects | checks that transaction bodies are pure | command queue, delivery queue | port implementations |
| Time | — | timers | virtual clock |

## 8. Constraints the engine imposes

Each row is a fact about quickjs-oxide on this branch, checked against the source, and what it forces on the design. They explain why many of the dialect's rules are what they are.

| | Fact | Consequence |
| --- | --- | --- |
| C1 | While any unique record exists, every native call marks `this`, the callee and all arguments as shared (`core/src/vm/native.rs`). Shared is permanent | A model object is never the `this` or an argument of a builtin method or a host function. `items.map(...)`, `console.log(model)` and `JSON.stringify(model)` each end in-place updates for that subtree for good. Array combinators are compiled to loops; dynamic text needs host calls that do not mark their arguments |
| C2 | If a view function does not qualify as a borrow, or is native or bound, the borrow call marks the **root** as shared (`core/src/vm/interp.rs`) | View code is generated entirely by the compiler, and the build fails unless the planner grants the borrow |
| C3 | Planner limits: a function whose operand stack spills past the 256-register window gets ordinary semantics throughout; borrow planning covers at most 8,192 stack instructions for a function with a typed struct parameter; only the first eight parameters take part | The compiler splits generated functions to stay inside these limits; a component's flattened props use at most eight register parameters, the rest travel in slots |
| C4 | `step_linear` takes the state and returns early when the step function throws, so the state is lost (`src/engine/api/core/ops.rs`) | The engine must keep or hand back the state; the framework adds checkpoint recovery (D13) |
| C5 | `PackedStruct`: a type with an optional field `?` is not packed at all; at most 64 fields; a literal's keys must match a struct declared in the same file **in the same order**; a union field falls back to a general value slot; a `class` is never packed; layouts come only from TypeScript type declarations | The model rules forbid `?` (write `T \| null`); the compiler reorders the keys of model literals; the whole application is one compilation unit with one type environment |
| C6 | `JSON.stringify`, `for…in`, `Proxy`, adding or deleting a property and freezing each inflate a `PackedStruct` into an ordinary object and mark it shared for good | These are compile errors on the model. Snapshots, persistence and developer tools use codecs the compiler generates from the layout |
| C7 | The only array operation reused in place is `Array.prototype.with` | Growing and shrinking (append, remove, insert, sort) need new linear array operations in the engine; until then they copy the array and count against the allocation budget |
| C8 | Generators and `async` functions take no part in Perceus; a parameter captured by a closure takes no part; a function with `finally`, or with parameter 0 live in a `catch` region, is not reused | Transactions and views are not `async`, contain no closure that captures the model, and transactions contain no `try`. Event handlers are hoisted |
| C9 | A code image is one classic script. Its fingerprint covers every source file of the engine core, so any engine change invalidates old images. The engine has no linker for modules | The compiler compiles the whole module graph as one unit (D10); the distribution side serves images by the device's engine fingerprint |
| C10 | One linear root per runtime. No timers in the engine. Only the host drains the promise job queue. There is no instruction-count budget, only an interrupt polled about every thousand back-edges | One application per runtime; time and scheduling come from the host's frame; a frame budget is enforced by the host's interrupt |
| C11 | A host call costs about 560 instructions, with no fast path for integer arguments and no batching | How host operations are encoded — one call each, a command buffer, a dedicated opcode — is a backend choice settled by measurement (D12) |
| C12 | An image cannot run in place: instructions are decoded into lists on the heap and strings are interned | Code size counts against RAM |
| C13 | The ownership lattice has 11 states in code; the Lean proof covers an earlier 8-state version. With `perceus-stats` on, the fast path for packed structs is skipped | The proof must be brought up to the tree states the view borrow relies on; the counters are for verification builds, not for timing |
| C14 | The Perceus planner matches patterns over stack instructions. On a struct with children it accepts only these reads: number and boolean fields, nested struct fields, and `length` or an index on an array of structs. Reading a string, union or nullable field, or destructuring the parameter, costs the function its tree-borrow or tree-unique grant, and the whole state tree becomes shared (`src/engine/compiler/register/perceus.rs`). Separately, an update that changes only a top-level scalar field is not planned in tree mode when the state has children, and copies every time. Both are confirmed by experiment | The tightest constraint, but it lies in the planner, not in the ownership model: the validator's lattice already allows a value read from a unique tree to be compared, tested for null, branched on and read further. The answer is to extend the planner, with the validator and the proof (D16, [analysis and experiment](engine-tree-reads.md)), not to rewrite model types at compile time. Typed arrays stay out of the linear tree |

## 9. Decisions

### D1. Transactions express Update, not a `Msg` union and one large `update`

**Decision.** A state change is a named transaction: `const toggle = tx((t: Draft<Todo>) => { t.done = !t.done })`. A transaction is a message constructor and its update branch in one. The compiler gives each a stable integer id and generates the step function that dispatches on it.

**Why.** Classic Elm's `Msg` union needs wrapping and forwarding at every level of nested components, its most criticized boilerplate. Transactions with lenses keep every Elm property — a message is data, an update is a pure function, everything replays — and leave routing to the compiler.

**Rejected.** `update(msg, model)` with a `switch`: longer to write, and one dispatch function easily outgrows the planner limits of C3.

### D2. Draft syntax is compiled to in-place updates in the shapes the planner proves

**Decision.** A transaction body is written against a mutable draft (`d.count += 1`, `d.items.push(x)`). The front end emits, for each write, code in one of a fixed set of shapes that the Perceus planner plans as an in-place update: a spread update, a nested spread, a helper applied to a taken child, `arr.with(i, v)`, and the linear array operations the engine will add. The step and transaction functions declare that parameter 0 is a unique tree, and the build fails if the planner cannot keep it so.

**Why.** Mutation syntax is what developers and code-generating models know best; in-place functional update is what the engine can verify and run. The translation between the two is mechanical, and the front end that does it knows every relevant fact.

**Rejected.** Having developers write the spreads by hand: nested updates are verbose, and the planner recognizes shapes — an experiment showed a semantically equal update, written inline instead of through a helper, falling back to copying ([record](engine-tree-reads.md#4-a-second-gap-found-in-the-same-experiments-shallow-updates-on-a-tree)). Generated code uses only shapes that each have a qualification test.

**An alternative instruction sequence, to be measured.** For a scalar field of the unique root, a direct slot write may cost fewer instructions than a spread with a reuse check. Whether to use it is decided by the comparison in [Stage A](plan.md#31-stage-a-foundations); the source language is the same either way.

### D3. An event handler is an arrow function, hoisted at compile time (my call)

**Decision.** `onPress={() => toggle(item)}`. A handler body may dispatch transactions, call handler props, assign local transients, compute scalars and branch on them. The compiler hoists it to a module-level function and writes the values it uses into capture slots; the closure never exists at run time.

**Why.** It is what every front-end developer writes without thinking, and the form a code-generating model produces most reliably. A dedicated binding function such as `bindTx(s, tx, arg)` is one more thing to learn and expresses no more.

**Rejected.** Dedicated binding functions; inline anonymous transactions (a transaction needs a name to be logged and replayed).

### D4. A component is a function of one props object

**Decision.** `function Row(props: { item: Focus<Todo>; onRemove: () => void })`, used in JSX in the standard way. The compiler flattens props into positional parameters and slots; no props object exists at run time. The root view is a function of the model: `view(m: Focus<Model>)`.

**Why.** TypeScript's own JSX checking then works unchanged (G3): prop names, prop types and required props are checked by the standard language service.

### D5. Dependencies are found at compile time per model path; dirty bits are allocated by read class

**Decision.** For every dynamic expression the compiler finds the set of model paths it reads, and for every transaction the set it writes. Dirty bits go to classes of paths that are read by the same set of bindings; when one word is not enough several are used and summarized at component boundaries; past a configured budget the deepest classes are merged into their parents.

**Why.** One bit per field or per path outgrows a machine word or two on any real model. Read classes need far fewer bits than there are paths; because I7 makes a false positive harmless, merging costs some re-evaluation and no correctness.

**Rejected.** Run-time dependency tracking (signals); re-evaluating everything on every commit (slower as the interface grows).

### D6. Lists: keyed reconcile, a dirty-row buffer, index views

**Decision.** `<For>` reconciles by key. A write to one row records its index in a small dirty-row buffer and the patch touches only those rows; only a structural change (insert, remove, reorder) runs the full keyed reconcile. Filtering and sorting are expressed with `where` and `order`, or with `select`, which produces an index view.

**Why.** The most common update is "change one field of one row", and it should cost O(1). Materializing a filtered array would give each element two referrers and break I1.

### D7. Local transient state holds scalars and strings only

**Decision.** `const ui = local({ open: false, text: "" })` allocates slots per component instance. A handler may assign `ui.open = !ui.open` directly.

**Why.** Without it, presentation state has nowhere to go and escapes into module variables. Restricted to scalars and strings it raises no ownership question, lives in typed arrays, and snapshots as a few numbers.

**Rejected.** Pure Elm's "everything in the model": expansion flags and input drafts in the model bloat it and its transactions, and authors route around it. A hidden model subtree for local state: instances inside a list would need a parallel array reordered with the keys, which is not worth its complexity.

### D8. An effect is command data on a port

**Decision.** An application declares typed ports with three member forms: command (send only), request (one result), stream (a subscription source). A transaction emits commands through `fx`; a result arrives as a message at the boundary of a later frame.

**Why.** Only data can be logged, replaced by a test double and suppressed in a replay. A port is also the capability boundary, matching `engine.capabilities.requires` in the PocketJS manifest. A device call written directly in a transaction would fire again on every replay.

**Rejected.** `fx.run(closure)` as the main mechanism. It stays as an escape hatch and is an error in strict mode.

### D9. One front end, the existing one

**Decision.** The engine keeps the front end it has on the main line — lexer, parser, linear IR, name resolution, stack code, register lowering with the Perceus planner — and that front end learns TSX and the framework's constructs. There is no separate parser for the dialect and no round trip through generated source text. The syntax-tree, HIR and MIR pipeline on the branch `feat/compiler-design` is not adopted: the project has no need for an optimizing middle end, and that pipeline is more machinery than the task calls for.

**How.** The parser handles JSX, transaction bodies and handler arrows the way it already handles classes, destructuring and TypeScript: as it parses. Three additions carry the rest, and they are the only new structures:

1. **A view description.** When the parser meets JSX in a component it records a small tree: elements, attributes, regions. A dynamic attribute or child keeps its expression as ordinarily compiled code.
2. **Summaries.** For each function the front end records the model paths it reads through each parameter, the paths a transaction writes, and whether it is pure. They are computed after name resolution, on the resolved code of the marked constructs, so scoping is the engine's own.
3. **A link step.** All modules of an application are compiled into one unit with one type environment. Then the global assignments are made — dirty bits, handler ids, style ids — and the mount, patch and step functions are emitted through the same function builder as any other code.

**Why not a separate front end.** An earlier draft of this design had one: its own parser, lowering to annotated TypeScript text that the engine then compiled. Its only justification was to avoid touching the engine's front end. It would have meant two parsers and two implementations of scoping to keep in agreement, positions that need remapping, and a text round trip that discards what the front end knows.

**Why not a general syntax tree.** The analyses the framework needs concern a few specific constructs — which paths an expression reads, which paths a transaction writes, which parts of a JSX tree are static — not arbitrary program transformation. They can be had by marking those constructs during parsing and reading the resolved code afterwards. The internal representation of the three additions is the implementer's choice.

**Ownership.** The Perceus planner stays where it is and is extended there (D16). Generated functions declare how they receive the model — a unique tree for a step, a borrowed tree for a view — and the build fails with a source position if the planner cannot grant it.

### D10. The module graph is one compilation unit; images are served by engine fingerprint

**Decision.** The compiler takes the whole module graph of an application and produces one image. On the distribution side an application exists as its source and a cache of images keyed by engine fingerprint; a device accepts only an image whose fingerprint matches.

**Why.** C9 and C5: an image is one script tied to an engine build, and model literals pack only against layouts in the same unit. The framework's analysis also needs the whole program: transactions and views refer to each other across modules, and the purity of a helper is checked along the call graph.

### D11. The Tailwind subset is interpreted in Rust and written as PocketJS's `DCST` style table

**Decision.** The semantics of PocketJS's `framework/compiler/tailwind.ts` subset are implemented in `qjsc`, producing a `styles.bin` identical byte for byte.

**Why.** G6. Today the OXIDE path's style table comes from a Bun script that calls PocketJS's TypeScript implementation. That implementation can serve as the reference in a differential test without being a build dependency.

### D12. The encoding of host operations is a backend choice

**Decision.** Generated code emits host operations through a thin layer, and the backend picks one of three encodings: a host function call per operation; writes into a typed-array command buffer flushed once per frame; a dedicated host-call opcode. The default is chosen by the Stage A measurement and may differ by target.

**Why.** C11. The relative cost depends on interpreter details and on how the host binds its functions, and there are no numbers yet.

### D13. Error recovery: a checkpoint, plus an atomic mode in development

**Decision.** After a transaction throws, the model may be partly rewritten, even with a field moved out, and cannot be used. The runtime keeps an encoded checkpoint; on failure it decodes a new model from it, repaints everything, and passes the error to the application's handler. In a development build the root is cloned before every step, so a transaction is truly atomic and the failing one is reported precisely.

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
| Lists | `map` with `key` | `For`, `Index` | `{#each}` | `For`, `Index`, dirty-row buffer, index views | yes | C |
| Long lists | third party | third party | third party | built-in `VirtualList` | yes | F |
| Application state | external library | store | runes | one linear model and transactions | yes | B |
| Component-local state | `useState` | signal | `$state` | `local` (scalars and strings) | yes | C |
| Derived state | `useMemo` | memo | `$derived` | a `const` in the view, guarded by its dependencies at compile time | yes | C |
| Effects | `useEffect` | effect | `$effect` | port commands and subscriptions; no general effect | yes | D |
| Asynchronous data | `use`, Suspense | resource | `await` blocks | `AsyncData` with request ports and `task` subscriptions | yes | D |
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
| Developer tools | DevTools | DevTools | DevTools | model inspector, message log, time travel, frame-cost panel | yes | G |
| Testing | Testing Library | same | same | headless hosts, pure transaction tests, record and replay | yes | D |
| Server rendering | yes | yes | yes | a non-goal | no | — |

## 12. Risks

In order of impact; triggers and responses are in the [risk register](plan.md#7-risk-register).

1. **The performance advantage does not show up, or is small.** There are no numbers yet for frameworks compared on the same engine, nor for OXIDE mode on the device. Stage A builds the baseline; the end of Stage C is a checkpoint with a real continue-or-stop decision.
2. **The planner has more gaps than are known.** C1, C4, C7 and C14 all need engine changes, and each runs the repository's full Perceus verification and the performance Sweep. C14's two gaps were confirmed only while this design was reviewed and tested; Stage A includes a systematic qualification survey so that others surface early.
3. **Landing on the device spans repositories.** The guest and the packer exist in early form and the Rust toolchain for the S3 is already used in PocketJS's build, but this path has no measurement, a failing step loses the state, and styles and packing still depend on Bun and Python scripts.
4. **The dialect's rules are too strict to live with.** If "no array methods" and "no module variables" only produce errors and no alternative, developers give up. Every rule comes with a rewrite the compiler performs or a diagnostic that says what to write instead.
5. **Front-end changes disturb JavaScript behaviour.** TSX parsing, the view description and the link step are added to a front end that Test262 and the position cases hold to QuickJS's behaviour; the additions must leave ordinary programs exactly as they are.
6. **Images are tied to the engine build.** C9 means every engine upgrade recompiles every distributed application.
