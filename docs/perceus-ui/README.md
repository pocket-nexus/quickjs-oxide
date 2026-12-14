# Perceus-UI

The Elm-architecture UI framework of PocketJS on quickjs-oxide: the full design and the plan.

**Status: v1 implemented and verified on this repository** (originally approved on 2026-12-08; revised on 2026-12-08 and 2026-12-09 after discussions with the requester). The second revision withdrew determinism and replay as goals and, with them, most of the rules that restricted ordinary JavaScript ([Design 5.3](design.md#53-errors-findings-and-notes), [D17](design.md#d17-errors-findings-and-notes-a-strict-build-for-releases), [D20](design.md#d20-nothing-is-asked-of-an-application-for-the-sake-of-determinism), [D21](design.md#d21-any-package-that-needs-no-dom)). Compiler stages live in `src/engine/compiler/ui/`, the runtime kernel and browser/test hosts in `packages/perceus-ui/`, the Rust `no_std` protocol driver in `core/src/ui_host.rs`, and the tutorials, benchmarks and M5Stack StopWatch factory application in `examples/perceus-ui/`.

## One-page summary

- **What it is.** TSX with a fast subset, compiler support inside the engine's own front end, a small runtime kernel and a host contract. This layer produces a code image and a numbered list of class names; PocketJS's tools make the style table and the bundle.
- **What it is for.** Device applications written with the largest ecosystem, in the form most developers already know and the language models write best — without pauses, safe to distribute, and replaceable under their state. Performance is what makes that combination possible on a device, not where the framework is expected to win ([Design 2.1](design.md#21-what-it-is-for)).
- **The core mechanism.** An application has one linear model tree, held by the host. A state change is a transaction, compiled to an in-place update; the view is a read-only projection of the model, and its dependencies on model fields are found at compile time. At run time there is no virtual DOM, no signal graph and no tree of node objects.
- **Ordinary JavaScript is not restricted.** Any package that needs no DOM is imported and called; effects, timers and `async` code are written where they are needed; module-level variables are allowed. Two facts replace the old rules: the model changes in synchronous transactions, and the interface follows only the state the framework tracks. The one place with a fixed vocabulary is the description of the interface: lists and branches are written with `<For>`, `<Show>` and `<Switch>`.
- **Costs are reported, and a release refuses them.** Updating in place is an optimization that cannot be observed, so losing it costs copying and is never wrong. A diagnostic is an error (no meaning), a finding (runs, costs speed) or a note (runs, may surprise). A strict build, the default for a release, refuses findings; development builds list them. An application always runs compiled code, and the only fallback is a transaction that runs on a copy.
- **Data ordinary code must hold has a home.** A `Shared<T>` field of the model is ordinary data any code may read and keep; a derived value may be anything; values cross between the linear tree and ordinary code at `share` and `pack`. A standard method is never rewritten: the operations that only borrow are functions with their own names.
- **Why change is detected with dirty bits.** After an in-place update the old value is gone, so "equal references mean unchanged" no longer holds. The compiler knows which paths each transaction writes and records them as dirty bits; the view uses the bits to skip subtrees and a cached scalar to decide whether to call the host.
- **The starting point is measured.** On the StopWatch, today's JavaScript path (Solid on QuickJS-NG) needs 23 ms for a frame of the still launcher and 0.33 s for a heavy page, and once ran out of PSRAM. The mode that compiles the application into the firmware runs most screens near 60 fps. Perceus-UI keeps what that mode gives up — sandboxed applications delivered over the air — and aims to bring the frame cost close to it.
- **More than one kind of state.** Model, shared island, slice, numeric workspace, component-local transient, derived value and the outside world (ports) each have a home; module-level variables are allowed as ordinary untracked JavaScript (`PUI301` if read in a view).
- **One front end, the existing one.** The engine's present front end learns TSX and the framework's constructs. There is no separate parser and no optimizing middle end; the only new structures are a description of each view, per-function summaries, and a link step over the module graph.
- **The engine's tightest limit, and that it can be lifted.** On a struct with children the Perceus planner accepts only number and boolean reads; one string comparison in a view sends the whole state tree back to copying. The limit is in the planner, not in the ownership model: a trial change of about ten lines gave views with a string comparison and a null test their tree borrow, and 36 collections became none. The extension is to be carried all the way, including the validator and the Lean proof ([its own page](engine-tree-reads.md)).
- **The PocketJS and firmware side.** A quickjs-oxide guest, linear frame hooks, an OXIDE mode in the firmware and a packer exist in early form on the requester's forks, with no measurement yet; a failing step loses the state. The work there is to make the early form into an implementation of the contract.
- **The plan.** Eight stages ordered by dependency, with no effort estimate. The first stage builds no feature, only measurement, a qualification survey and contracts; the end of view compilation is a checkpoint that decides on real numbers whether to go on.

## Documents

| Document | Answers | For |
| --- | --- | --- |
| [Design](design.md) | what is and is not built; the evidence; the invariants; the reason for each main decision | everyone; read this first |
| [Programming model](programming-model.md) | how an application is written: model, transactions, views, ports, subscriptions, navigation, styles, tests; the dialect's rules and diagnostic codes | application developers, compiler implementers |
| [Best practices](best-practices.md) | practical patterns for zero-GC models, narrow transactions, 60 Hz workspaces, idle-frame skipping, `keepAlive`, `ui.setMesh`, and release checks | application developers |
| [Implementation](implementation.md) | how it is compiled and run: compiler stages, dirty paths, the kernel, the host protocol, PocketJS integration, engine work items | implementers |
| [Protocol](protocol.md) | the exact contract between an application and its host: operations, registration, the order of calls | host and kernel implementers |
| [Engine extension: tree reads and shallow updates](engine-tree-reads.md) | what the planner's limit is, why it can be removed, in which layers; the record of the experiments | engine implementers |
| [Quality and tooling](quality-and-tooling.md) | the toolchain, test layers, benchmark and comparison method, release gates | implementers, reviewers |
| [Tutorials](tutorials.md) | graded walkthroughs from a counter to numeric workspaces and the StopWatch factory application | application developers |
| [Diagnostics manual](diagnostics.md) | every `PUI1xx`–`PUI8xx` rule, cause, rejected example and replacement | application developers, tools |
| [Migration guide](migration-guide.md) | concept mapping and idiomatic rewrites from React, Solid and Svelte 5 | application developers |
| [Host integration](host-integration.md) | driving an application from `oxide_core::ui_host` or a native host | embedders |
| [Single-file LLM reference](llm-reference.md) | one-file dialect, API and CLI specification for code-generating models | tools, AI agents |
| [Plan](plan.md) | workstreams, stages and exit criteria, dependencies, work in other repositories, risks | whoever carries out the work |
| [Prototype audit](prototype-audit.md) | what the prototype branch exposed. Background only | anyone curious where a decision comes from |

## Levels of evidence

Numbers in these documents are of four kinds: **measured** (a recorded measurement), **configured** (a device or build setting, not measured), **asserted** (a pass/fail check in a test), and **premise** (from the brief, with no measurement found). The tables are in [Design, section 4](design.md#4-evidence-and-premises). Every performance threshold becomes final only after the measurements of [Stage A](plan.md#31-stage-a-foundations).

## What is settled

From the brief:

- the Elm architecture: one model, explicit updates, the view as a pure projection, subscriptions and effects that follow the state;
- no virtual DOM and no signal dependency graph at run time;
- the host holds the model as its single owner, updates are in place, and views borrow read-only;
- the surface is TypeScript, TSX and Tailwind class names;
- the toolchain is one Rust binary with no Node.js dependency (narrowed on 2026-12-09: it is the compiler that stands alone; styles, assets and bundles are PocketJS's tools');
- one source runs on the device, the desktop, a headless test host and a web simulator;
- the unsettled two-track animation work is outside this design.

From the requester's answers of 2026-12-08:

- the first device is the M5Stack StopWatch;
- today's Solid on QuickJS-NG cannot meet the need on the device; that is the starting point, not a stopping condition;
- work on the PocketJS and firmware side happens on the requester's forks (`Eric-Song-Nop/pocketjs`, `Eric-Song-Nop/m5stack-firmware`);
- the planner extension is carried as far as it can go, including validator rules and the Lean proof;
- there is one front end. It is the engine's existing one: no separate front end for the dialect, and not the syntax-tree, HIR and MIR pipeline of the `feat/compiler-design` branch, which is more than the project needs;
- the shape of the public API is the designer's to decide: it is the one in [Programming model](programming-model.md);
- the project has no dependency on PocketJS's compile-to-firmware route; that route appears only as a performance reference on the device;
- the prototype is of poor quality, and v1 does not take it as a reference;
- the plan carries no effort or schedule estimate;
- these documents are in English.

From the discussions of 2026-12-08 and 2026-12-09 that followed the approval:

- losing in-place update is a cost and not an error; whatever costs only speed is reported with its position and its cost;
- one strict switch turns those reports into errors: off during development, on for release builds;
- there are no annotations that mark a function as collecting or not. Whether memory is shared is a property of data and is declared on the data;
- the compiler does not rewrite or fuse standard methods;
- determinism and replay do not matter to the product. Nothing is asked of an application for their sake, and the framework has no tape, replay or time-travel feature;
- there are no bans on ordinary JavaScript: module-level state, direct effects, the clock and random numbers, and any npm package that computes are all allowed. Ports are optional;
- outside transactions there is no fallback: ordinary JavaScript has one way of running. A transaction that cannot be kept in place runs on a copy;
- an application is compiled as a whole and distributed compiled; compatibility of images across engine versions is not needed now;
- translating class names into styles and writing bundles do not belong in this layer: they go back to PocketJS's tools;
- the measure for now is example applications that work well on the StopWatch. The component kit is not widened and build output need not be byte-stable.

## Calls I made

Defaults the designer chose; each can be overruled. The reasons are in the linked sections.

| Call | Where |
| --- | --- |
| An event handler is an arrow function, hoisted at compile time | [D3](design.md#d3-an-event-handler-is-an-arrow-function-hoisted-at-compile-time-my-call) |
| A component takes one props object, so standard TSX type checking works | [D4](design.md#d4-a-component-is-a-function-of-one-props-object) |
| Component-local transient state `local`: typed slots for scalars and strings, an ordinary array for anything else | [D7](design.md#d7-local-transient-state-lives-with-the-component-instance) |
| Effects are called directly; a port is an optional typed layer with deferred commands, streams tied to subscriptions and test doubles | [D8](design.md#d8-effects-are-called-directly-a-port-is-a-typed-way-to-do-it) |
| How the existing front end is extended: a view description, per-function summaries and a link step, with no general syntax tree | [D9](design.md#d9-one-front-end-the-existing-one) |
| Unions, nullable types and strings enter the model as TypeScript writes them, supported by the planner extension and not by rewriting types at compile time | [D16](design.md#d16-model-types-are-written-as-typescript-writes-them-the-planner-is-extended-to-support-them) |
| The order of the planner extension's layers | [Tree reads, section 7](engine-tree-reads.md#7-order-of-work) |
| A numeric workspace is a named buffer declared at module top level, outside the linear tree | [Programming model 3.5](programming-model.md#35-numeric-workspaces) |
| Module-level variables are allowed and untracked; a view that reads one gets a note | [Kinds of state](design.md#6-kinds-of-state) |
| After a transaction throws, the model is rebuilt from a checkpoint; in a development build a transaction is atomic | [D13](design.md#d13-error-recovery-a-checkpoint-plus-an-atomic-mode-in-development) |
| Animation in 1.0 is style-level transitions and scroll physics | [D14](design.md#d14-animation-in-10-is-style-level-transitions-and-scroll-physics) |
| A general web framework is a non-goal; on the web there is a simulator preview and a playground | [Non-goals](design.md#32-non-goals) |
| The runtime package is in this repository at `packages/perceus-ui`; the name Perceus-UI stays | [D15](design.md#d15-name-and-location-my-call) |
| The acceptance application is the StopWatch factory application written in v1 from scratch; dense visualizations use one node per datum and no bitmap drawing | [Stage F](plan.md#36-stage-f-a-complete-application-layer) |
| On the device, compare with both JS mode (must be clearly faster) and AOT mode (within a bounded distance); the performance factors are proposals | [Release gates](quality-and-tooling.md#8-release-gates) |
| What this framework is for, stated as one sentence and the properties behind it | [Design 2.1](design.md#21-what-it-is-for) |
| Replacing a running application under its model is a stated capability; three properties are held so that loading in parts stays possible | [D22](design.md#d22-an-application-can-be-replaced-under-its-state-loading-in-parts-is-kept-open) |
| The loader is treated as a trust boundary, with an engine item and a test layer | [D23](design.md#d23-the-loader-is-a-trust-boundary) |
| `qjsc` may read PocketJS's vocabulary of class names as a data file, to report an unknown name at check time | [D11](design.md#d11-class-names-are-numbered-here-and-translated-by-pocketjs) |
| Which diagnostic is an error, a finding or a note; in particular, that an interface built as values (`items.map((it) => <Row />)`) is an error with a rewrite, and that no second renderer exists | [Programming model 16](programming-model.md#16-diagnostic-codes) |
| A transaction that cannot be kept in place runs on a copy of its slice, using the reference backend's draft; the reference backend otherwise exists only to test the compiler | [Implementation 2.5](implementation.md#25-transactions) |
| A subscription accepts any source that can be subscribed to, which is how a package that changes by itself is connected; there is no component life-cycle hook | [D21](design.md#d21-any-package-that-needs-no-dom) |
| A `Shared<T>` island holds any type; what is plain data in it is saved, a write inside it copies, and the whole field counts as changed | [D18](design.md#d18-three-outlets-to-ordinary-javascript-derived-values-shared-islands-direct-calls) |
| Values cross at two functions, `share` and `pack<T>` | [Programming model 3.6](programming-model.md#36-shared-data) |
| `qjsc` resolves npm packages itself; the globals a device lacks are noted, not refused | [D21](design.md#d21-any-package-that-needs-no-dom) |
| A standard method on an array of the linear tree is a finding and never a rewrite; the operations that only borrow are named functions | [D19](design.md#d19-standard-methods-are-not-reinterpreted) |
| A non-retaining host call is only for leaf operations that never call back into JavaScript | [Implementation 9](implementation.md#9-engine-work-items) |
| Inline transactions, `update(target, fn)`; handler bodies are any JavaScript | [D1](design.md#d1-transactions-express-update-not-a-msg-union-and-one-large-update), [D3](design.md#d3-an-event-handler-is-an-arrow-function-hoisted-at-compile-time-my-call) |

## Glossary

| Term | Meaning |
| --- | --- |
| model | all persistent state of an application; held by the host alone |
| linear tree | the part of the model laid out in packed structs, in which every object has one parent, and which is updated in place |
| shared island, `Shared<T>` | a field of the model holding ordinary immutable data that any code may read and keep; part of every snapshot, outside in-place update |
| `share`, `pack<T>` | the two functions at which a value crosses between the linear tree and ordinary JavaScript |
| summary | what the compiler knows of a function: the model paths it reads and writes and whether it keeps an argument. Code without one, such as a package, is called freely but is assumed to keep what it is given |
| error, finding, note | the three kinds of diagnostic: no meaning; runs and costs speed; runs and may surprise |
| finding | a reported place that costs speed: position, what is lost, what to write instead. A strict build refuses it |
| strict build, permissive build | the one switch: findings fail the build, or are listed. Release builds are strict. Both run the same compiled code |
| reference backend | the plain implementation of what a program means, used to test the compiler; its draft is what a transaction that cannot be kept in place runs on |
| slice | a subtree of the model |
| `Focus<T>` | a read-only borrow of a slice; appears in views, subscriptions and handlers |
| `Draft<T>` | the writable view of a slice inside a transaction body |
| transaction | a named state change; one kind of message together with its update branch |
| lens | the path from the model root to a slice, fixed at compile time |
| message | a queued call of a transaction: (transaction id, lens, arguments) |
| port | an optional typed interface to a host capability: commands, requests, streams |
| local transient | state private to a component instance, usually scalars and strings; discarded on unmount |
| numeric workspace | a fixed-length buffer of numbers declared at module top level; application state that is not in the model tree |
| binding | an attribute or a text of the interface that depends on a dynamic value |
| slot | a position in a typed array that caches a binding's last value, a node handle or a captured value |
| dirty bit | marks that a set of model paths was written in this frame |
| region | a part of the interface that is mounted, hidden or reordered as a whole: a branch, a list, an overlay |
| linear application protocol | the calling convention by which a host drives a frame: `pre`, step, view, `post` |
| in-place update | an update with functional meaning that reuses the memory of the value it replaces |
| tree borrow, tree unique | the planner's two grants for a parameter that is a unique state tree with children: read only, or consumed and returned |
| JS mode, AOT mode, OXIDE mode | the three ways the StopWatch firmware runs an application: interpreted by QuickJS-NG, compiled into the firmware, bytecode interpreted by quickjs-oxide |
