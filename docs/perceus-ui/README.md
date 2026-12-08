# Perceus-UI

The Elm-architecture UI framework of PocketJS on quickjs-oxide: the full design and the plan.

**Status: approved on 2026-12-08, and revised the same day** after a discussion with the requester: a program's meaning is that of an immutable model, the rules fall into two classes with one strict switch, and ordinary JavaScript has three outlets ([Design 5](design.md#5-invariants), [D17 to D19](design.md#d17-the-meaning-is-an-immutable-model-rules-come-in-two-classes-with-one-strict-switch)). This directory describes the target for v1, not the present state of the repository; the [plan](plan.md) says in what order it is built. The first device is the M5Stack StopWatch.

## One-page summary

- **What it is.** A restricted TSX dialect, compiler support inside the engine's own front end, a small runtime kernel and a host contract. An application compiles to a code image and a style table, packed in a PocketJS `.pkb` bundle.
- **The core mechanism.** An application has one linear model tree, held by the host. A state change is a transaction, compiled to an in-place update; the view is a read-only projection of the model, and its dependencies on model fields are found at compile time. At run time there is no virtual DOM, no signal graph and no tree of node objects.
- **Correct first, fast by proof.** A program means what it would mean with an immutable model; updating in place is an optimization that cannot be observed, so losing it costs copying and is never wrong. A rule whose breach makes the framework itself wrong is an error in every build. A rule whose breach costs only speed is a finding during development and an error in a release build. A program with findings still runs, on a plain reference backend.
- **Ordinary JavaScript is called, not wrapped.** A view or a transaction calls an ordinary function directly. Data that ordinary code must hold lives in the model as a `Shared<T>` island; a derived value may be anything; values cross between the linear tree and ordinary code at `share` and `pack`. Ports are for input and output only. A standard method is never rewritten: the operations that only borrow are functions with their own names.
- **Why change is detected with dirty bits.** After an in-place update the old value is gone, so "equal references mean unchanged" no longer holds. The compiler knows which paths each transaction writes and records them as dirty bits; the view uses the bits to skip subtrees and a cached scalar to decide whether to call the host.
- **The starting point is measured.** On the StopWatch, today's JavaScript path (Solid on QuickJS-NG) needs 23 ms for a frame of the still launcher and 0.33 s for a heavy page, and once ran out of PSRAM. The mode that compiles the application into the firmware runs most screens near 60 fps. Perceus-UI keeps what that mode gives up — sandboxed applications delivered over the air — and aims to bring the frame cost close to it.
- **More than one kind of state.** Model, shared island, slice, numeric workspace, component-local transient, derived value and the outside world (ports) each have a home, and an application module has no module-level mutable state.
- **One front end, the existing one.** The engine's present front end learns TSX and the framework's constructs. There is no separate parser and no optimizing middle end; the only new structures are a description of each view, per-function summaries, and a link step over the module graph.
- **The engine's tightest limit, and that it can be lifted.** On a struct with children the Perceus planner accepts only number and boolean reads; one string comparison in a view sends the whole state tree back to copying. The limit is in the planner, not in the ownership model: a trial change of about ten lines gave views with a string comparison and a null test their tree borrow, and 36 collections became none. The extension is to be carried all the way, including the validator and the Lean proof ([its own page](engine-tree-reads.md)).
- **The PocketJS and firmware side.** A quickjs-oxide guest, linear frame hooks, an OXIDE mode in the firmware and a packer exist in early form on the requester's forks, with no measurement yet; a failing step loses the state, and styles and packing still depend on Bun and Python scripts. The work there is to make the early form into an implementation of the contract.
- **The plan.** Eight stages ordered by dependency, with no effort estimate. The first stage builds no feature, only measurement, a qualification survey and contracts; the end of view compilation is a checkpoint that decides on real numbers whether to go on.

## Documents

| Document | Answers | For |
| --- | --- | --- |
| [Design](design.md) | what is and is not built; the evidence; the invariants; the reason for each main decision | everyone; read this first |
| [Programming model](programming-model.md) | how an application is written: model, transactions, views, ports, subscriptions, navigation, styles, tests; the dialect's rules and diagnostic codes | application developers, compiler implementers |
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
- the toolchain is one Rust binary with no Node.js dependency;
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

From the discussion of 2026-12-08 that followed the approval:

- losing in-place update is a cost and not an error. Only what makes the framework itself wrong — module-level mutable state, a model changed outside a transaction, an effect that does not go through a port — is always an error;
- everything that costs only speed is reported with its position and its cost, and one strict switch turns those reports into errors: off during development, on for release builds;
- there are no annotations that mark a function as collecting or not. Whether memory is shared is a property of data and is declared on the data;
- views and transactions may call ordinary JavaScript directly, and JavaScript computation has a place in the model and in views. Ports are for real input and output;
- the compiler does not rewrite or fuse standard methods.

## Calls I made

Defaults the designer chose; each can be overruled. The reasons are in the linked sections.

| Call | Where |
| --- | --- |
| An event handler is an arrow function, hoisted at compile time | [D3](design.md#d3-an-event-handler-is-an-arrow-function-hoisted-at-compile-time-my-call) |
| A component takes one props object, so standard TSX type checking works | [D4](design.md#d4-a-component-is-a-function-of-one-props-object) |
| Component-local transient state `local`, scalars and strings only | [D7](design.md#d7-local-transient-state-holds-scalars-and-strings-only) |
| Every effect is command data on a port; `fx.run` is an escape hatch | [D8](design.md#d8-an-effect-is-command-data-on-a-port) |
| How the existing front end is extended: a view description, per-function summaries and a link step, with no general syntax tree | [D9](design.md#d9-one-front-end-the-existing-one) |
| Unions, nullable types and strings enter the model as TypeScript writes them, supported by the planner extension and not by rewriting types at compile time | [D16](design.md#d16-model-types-are-written-as-typescript-writes-them-the-planner-is-extended-to-support-them) |
| The order of the planner extension's layers | [Tree reads, section 7](engine-tree-reads.md#7-order-of-work) |
| A numeric workspace is a named buffer declared at module top level, outside the linear tree | [Programming model 3.5](programming-model.md#35-numeric-workspaces) |
| An application module may have no module-level mutable binding | [Kinds of state](design.md#6-kinds-of-state) |
| After a transaction throws, the model is rebuilt from a checkpoint; in a development build a transaction is atomic | [D13](design.md#d13-error-recovery-a-checkpoint-plus-an-atomic-mode-in-development) |
| Animation in 1.0 is style-level transitions and scroll physics | [D14](design.md#d14-animation-in-10-is-style-level-transitions-and-scroll-physics) |
| A general web framework is a non-goal; on the web there is a simulator preview and a playground | [Non-goals](design.md#32-non-goals) |
| The runtime package is in this repository at `packages/perceus-ui`; the name Perceus-UI stays | [D15](design.md#d15-name-and-location-my-call) |
| The acceptance application is the StopWatch factory application written in v1 from scratch; dense visualizations use one node per datum and no bitmap drawing | [Stage F](plan.md#36-stage-f-a-complete-application-layer) |
| On the device, compare with both JS mode (must be clearly faster) and AOT mode (within a bounded distance); the performance factors are proposals | [Release gates](quality-and-tooling.md#8-release-gates) |
| Fonts and pictures keep being prepared by PocketJS's existing tools; `qjsc` covers code, styles and packing | [Implementation 8.5](implementation.md#85-asset-baking-my-call) |
| Which rule is in which class | [Programming model 16](programming-model.md#16-dialect-rules-and-diagnostic-codes) |
| A permissive build of an application with findings runs the whole application on the reference backend; mixing the two backends is left for later | [Design 5.3](design.md#53-two-classes-of-rule-one-switch) |
| The reference backend freezes the model and revokes drafts, so a rule of meaning that cannot be decided from the source fails where the program runs | [Implementation 2.11](implementation.md#211-the-reference-backend) |
| A `Shared<T>` island holds plain data without cycles, so it stays in snapshots; a write inside it copies, and the whole field counts as changed | [D18](design.md#d18-three-outlets-to-ordinary-javascript-derived-values-shared-islands-direct-calls) |
| Values cross at two functions, `share` and `pack<T>` | [Programming model 3.6](programming-model.md#36-shared-data) |
| An ordinary module is marked by its file name (`.plain.ts`) or comes from a package; its purity is a promise, checked by replaying every tape a test records | [Programming model 6.5](programming-model.md#65-calling-ordinary-javascript) |
| A standard method on an array of the linear tree is a finding and never a rewrite; the operations that only borrow are named functions | [D19](design.md#d19-standard-methods-are-not-reinterpreted) |
| A non-retaining host call is only for leaf operations that never call back into JavaScript | [Implementation 9](implementation.md#9-engine-work-items) |
| Three codes are added: `PUI111`, `PUI215`, `PUI221`; `PUI311` now means a write through a `Focus` | [Programming model 16](programming-model.md#16-dialect-rules-and-diagnostic-codes) |

## Glossary

| Term | Meaning |
| --- | --- |
| model | all persistent state of an application; held by the host alone |
| linear tree | the part of the model laid out in packed structs, in which every object has one parent, and which is updated in place |
| shared island, `Shared<T>` | a field of the model holding ordinary immutable data that any code may read and keep; part of every snapshot, outside in-place update |
| `share`, `pack<T>` | the two functions at which a value crosses between the linear tree and ordinary JavaScript |
| ordinary module | plain TypeScript or JavaScript outside the dialect, called directly from views and transactions |
| rule of meaning, rule of speed | the two classes of dialect rule: an error always, or a finding that a strict build turns into an error |
| finding | a reported breach of a rule of speed: position, what is lost, what to write instead |
| strict build, permissive build | the one switch: rules of speed are errors, or findings. Release builds are strict |
| reference backend | the plain implementation of what a program means; the other side of the semantic differential, and what a permissive build with findings runs |
| slice | a subtree of the model |
| `Focus<T>` | a read-only borrow of a slice; appears in views, subscriptions and handlers |
| `Draft<T>` | the writable view of a slice inside a transaction body |
| transaction | a named state change; one kind of message together with its update branch |
| lens | the path from the model root to a slice, fixed at compile time |
| message | (transaction id, lens, arguments); the only cause of a state change |
| port | a typed capability interface between the application and the outside world |
| local transient | scalar state private to a component instance, discarded on unmount |
| numeric workspace | a fixed-length buffer of numbers declared at module top level; application state that is not in the model tree |
| binding | an attribute or a text of the interface that depends on a dynamic value |
| slot | a position in a typed array that caches a binding's last value, a node handle or a captured value |
| dirty bit | marks that a set of model paths was written in this frame |
| region | a part of the interface that is mounted, hidden or reordered as a whole: a branch, a list, an overlay |
| linear application protocol | the calling convention by which a host drives a frame: `pre`, step, view, `post` |
| in-place update | an update with functional meaning that reuses the memory of the value it replaces |
| tree borrow, tree unique | the planner's two grants for a parameter that is a unique state tree with children: read only, or consumed and returned |
| JS mode, AOT mode, OXIDE mode | the three ways the StopWatch firmware runs an application: interpreted by QuickJS-NG, compiled into the firmware, bytecode interpreted by quickjs-oxide |
