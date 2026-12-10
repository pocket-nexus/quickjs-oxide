# Perceus-UI plan

This page turns [Design](design.md), [Programming model](programming-model.md), [Implementation](implementation.md) and [Quality and tooling](quality-and-tooling.md) into work that can be carried out: the workstreams, their order, what each stage delivers and what ends it, what lies in other repositories, and where the risks are. It is written for whoever takes up an item: after this page and the design section it points to, "what comes first" and "when is it done" should not need asking.

Stages are named by letter and express dependency, not dates. This page gives no effort or schedule estimate.

## 1. Ordering principles

1. **Measure before promising.** No comparison between frameworks on the same engine exists yet, and no device number for OXIDE mode ([evidence](design.md#4-evidence-and-premises)). The whole output of the first stage is measurement and contract, not features.
2. **Build the reference for correctness before optimizing.** The reference backend and the semantic differential ([test layers](quality-and-tooling.md#5-test-layers), layer 3) are in place before the first line of optimized view code.
3. **Start on the device early, with examples.** The first device is the M5Stack StopWatch, and example applications that work well on it come before breadth: the component kit stays small in 1.0. The engine's guest and the firmware's OXIDE mode exist in early form on the requester's forks, so device work starts in Stage A.
4. **The main line works at the end of every stage.** There is no long branch that runs only when everything is finished. v1 is written from scratch; the prototype branch is background, not something to be compatible with.
5. **A stopping point.** The end of Stage C decides, on real numbers, whether to continue, adjust or stop.
6. **Engine changes land one at a time.** Each engine item is its own pull request with all the verification the agent guide requires. Additions to the front end must leave ordinary programs unchanged.

## 2. Workstreams

| Workstream | Scope | Mainly in |
| --- | --- | --- |
| Compiler | front-end additions (TSX, view description, summaries, link step); model layout; transaction and view compilation; dirty bits; diagnostics | `src/engine/compiler/` |
| Styles | numbering of class names and `styles.json`; the style table itself is made by PocketJS's tool | beside the compiler; PocketJS |
| Kernel | queue, scheduler, regions, lists, subscriptions, ports, input, text input, scrolling | `packages/perceus-ui/` |
| Engine | the [engine work items](implementation.md#9-engine-work-items), above all the planner extension | `core/`, `src/engine/` |
| Hosts | the Rust driver of the linear application protocol, headless hosts, the conformance suite, the PocketJS Oxide guest | this repository, and PocketJS and the firmware on the requester's forks |
| Components and applications | `nav`, `kit`, the device acceptance application, the ported applications group | `packages/perceus-ui/` |
| Tools | the `qjsc ui` subcommands, the development loop, developer tools | `apps/cli/` |
| Quality | the test layers, the benchmark commands, CI | `tests/ui/`, `scripts/benchmark/` |
| Documentation | tutorials, specification, diagnostics manual, site, playground | `docs/`, `apps/web/` |

## 3. Stages and exit criteria

### 3.1 Stage A: foundations

**Purpose.** Turn premises into measurements, settle by experiment the backend choices that affect everything later, and fix the contracts.

**Deliverables.**

1. The skeleton of `bench.py ui` and a Rust flat buffer host, with results written to disk.
2. **Control baselines**: Solid, Vue Vapor, Octane, Preact, React and Svelte 5 on one quickjs-oxide build, running the applications group (at least hero, stats and music) and the operations group, recording instructions, allocation, collections, heap and size. Part of the whole-stack baseline on the device already exists — frame times of each screen of the StopWatch in JS mode and in AOT mode ([Design 4.2](design.md#42-what-has-been-measured-on-the-stopwatch)) — and this stage arranges it into a table that matches the device workloads one for one.
3. **First real numbers for the target shape**: one or two applications of the applications group are written by hand as the TypeScript equivalent of their [generated code](implementation.md#5-the-shape-of-generated-code) and measured on the same workloads. The same hand-written code serves the qualification survey below.
4. **Device probes**, on the StopWatch, using the firmware's existing OXIDE mode:
   - compile the existing Solid factory application to bytecode, run it in OXIDE mode, and compare frame times with the same application in JS mode. This gives the gap between the two engines on the target chip and is the first device number for the OXIDE path;
   - run a few fixed programs and record interpretation speed, the collection pause at several live-heap sizes, and the difference between PSRAM and internal RAM;
   - run the hand-written target-shape code (item 3) on the device through the linear frame hooks, for the first frame times of this architecture on real hardware, beside JS mode and AOT mode.
5. **A qualification survey**: the examples of the [programming model](programming-model.md), written as the TypeScript equivalent of their generated code, are compiled with the current engine in Perceus report mode, and every construct the planner refuses is recorded. One of them has a `Shared<T>` field, to confirm that a unique parent with a shared child that is read as a value keeps its grant. To be able to use models with string and union fields at all, the [inspect-only reads](engine-tree-reads.md#31-inspect-only-reads) step is made in the planner first. Output: the list of constructs the planner extension must cover, and the final form of the [engine work items](implementation.md#9-engine-work-items) table.
6. **Three deciding experiments**, each ending in a one-page conclusion:
   - the encoding of host operations: direct calls against a command buffer ([7.3](implementation.md#73-encoding-host-operations));
   - the instruction sequence for a transaction's scalar write: a spread with a reuse check against a direct slot write ([2.5](implementation.md#25-transactions));
   - the garbage produced by dynamic text with and without non-retaining host calls (a minimal form of E3).
7. **The two claims that are not about speed**, tried before anything is promised: a set of real npm packages that need no DOM is built and run on the engine, recording what fails and why (conformance, a missing global, CommonJS interop, size); and a code-generating model writes two small applications from a draft of the single-file reference, recording where it goes wrong.
8. **Contracts fixed**: version 1 of the linear application protocol; this set of design documents approved; the proposed amendment to the agent guide ([Quality and tooling, section 6](quality-and-tooling.md#6-the-repositorys-existing-gates)).

**Exit criteria.**

- every item marked "premise" in the [evidence](design.md#4-evidence-and-premises) tables has a measured value and its method; there is one table of frame times on the StopWatch with JS, AOT and OXIDE modes side by side;
- the performance factors of the [release gates](quality-and-tooling.md#8-release-gates) are final;
- the engine work items table is final;
- there is a list of npm packages that run and of the reasons others do not, and a first account of how a model fares at writing an application;
- a review to continue or adjust, on two numbers:
  - **framework headroom**: on one engine, the instructions of the hand-written target shape against the best control. If it has no advantage and the ablations do not explain why, the premises of the architecture are reviewed;
  - **engine speed ratio**: quickjs-oxide against QuickJS-NG on the target chip. If it is clearly behind, the whole-stack comparison cannot hold at 1.0 and the engine's interpretation speed becomes a prerequisite, planned separately.

That the present path (Solid on QuickJS-NG) does not meet the frame budget on the device is the starting point of the project and not a stopping condition; its measured numbers on the device workloads are still recorded, as the baseline of the whole-stack comparison.

### 3.2 Stage B: language core

**Purpose.** A complete pipeline without an interface: an application made of transactions compiles to an image whose state is known to be updated in place.

**Deliverables, engine side.**

1. Front-end additions (E5): the marks on transactions and model reads, per-function summaries, and the link step that compiles a module graph as one unit with one type environment, with npm packages resolved from `node_modules`, CommonJS interop and cyclic imports. JSX parsing may land here or with Stage C;
2. Planner extension: [inspect-only reads](engine-tree-reads.md#31-inspect-only-reads), [shallow updates on a tree](engine-tree-reads.md#4-a-second-gap-found-in-the-same-experiments-shallow-updates-on-a-tree) (E14), and [reads used as values](engine-tree-reads.md#32-reads-used-as-values);
3. Declared ownership and the structured report (E1);
4. The Lean proof brought up to the 11 states in code (E6), in parallel.

**Deliverables, framework side.**

5. Model layout: struct table, path table, reordering of literal keys, generated codecs, structure hash; shared fields, `share` and `pack`;
6. Transaction compilation: write sets, ownership rules, the catalogue of emitted shapes with a qualification test for each, splitting, step dispatch;
7. The diagnostics infrastructure with its three kinds — error, finding, note — and the strict switch, and `PUI1xx`, `PUI2xx`, `PUI7xx`;
8. `qjsc ui check` and `qjsc ui build`; the `run(tx, model, …)` test entry;
9. The reference implementation of transactions: copy-on-write drafts, revoked when the transaction ends. It comes before the compiled path it is compared with, and it is what a transaction that cannot be kept in place runs on.

**Exit criteria.**

- ordinary programs are unaffected by the front-end additions: the Test262 vector, the position cases and the Sweep pass;
- every construct the qualification survey found refused is now either accepted by the planner or reported as a finding at its source position;
- a representative set of transactions compiles, and each transaction and step function is granted in-place update: the counter, to-do and timer of the tutorials, and several written to the needs of the StopWatch factory application — with string and union fields, with list insertion and removal, changing only a top-level scalar, and the largest one;
- every implemented diagnostic code has an accepted and a rejected example and points at the original source;
- codecs round-trip randomly generated models;
- the transaction corpus produces the same model encoding with Perceus on and off, and on the reference implementation;
- every finding implemented so far has an example that a strict build rejects and that runs in a permissive build with the result of its plain JavaScript reading;
- a small set of npm packages builds and runs, called from a transaction.

### 3.3 Stage C: view compilation

**Purpose.** The core of incremental update: dependencies, dirty bits, slots, handlers, components, regions, lists, styles.

**Deliverables.**

1. **The reference backend and the semantic differential**, with the random application generator. It is finished before the items below;
2. JSX parsing and the view description; view analysis: binding time, read sets, slot allocation, handler hoisting and captures, component calls and prop flattening, slots;
3. The dirty-path system: bit allocation, levels, the two bits of an array and the dirty-row buffer;
4. Regions: `Show`, `Switch`, `For`, `Index`; `local`; derived values of any type and their value slots; the borrow-only array functions (`some`, `count`, `select` and the rest); calls into packages and other code without a summary from views; `For` over a shared or derived array; the error and the rewrite for an interface built as values;
5. The corresponding parts of the kernel: queue, regions, list reconcile, row pool;
6. Class-name numbering and `styles.json`, with PocketJS's tool producing the style table from it;
7. Engine items E4 (linear array operations) and E7 (counters), and [navigation through untyped children](engine-tree-reads.md#33-navigation-through-untyped-children);
8. `PUI3xx`, `PUI4xx`, `PUI5xx`, `PUI8xx`; the build report with its list of findings.

**Exit criteria.**

- three examples pass their assertions on a headless host through the compiler: a counter, a to-do list without text input, and branches with slots. This stage has no input pipeline, so the tests dispatch messages directly;
- the semantic differential passes on the fixed corpus, and random generation has run for the agreed duration with nothing new found;
- the linearity and allocation gates pass on the operations group: no reuse miss, no inflation, no shared mark on the model;
- the examples' class names are numbered, and PocketJS's tool builds their style table from `styles.json`, reporting an unknown name at its source position;
- a rehearsal of the dialect: two pages of the StopWatch factory application are written with what exists so far, first as a permissive build and then brought to a strict one. Whatever is awkward to express is recorded, above all in the fixed vocabulary of the interface, and so is every finding that was hard to remove ([risks R4 and R15](#7-risk-register));
- **the performance checkpoint**: with hero and stats ported, steady-frame instructions are compared with Stage A's framework-comparison baseline. If the final gate is met, continue; if not but the ablations show a clear way to it, adjust and continue; otherwise stop and reassess ([risk R1](#7-risk-register)).

### 3.4 Stage D: kernel and host

**Purpose.** A complete application driven through the host protocol: subscriptions, effects, input, error recovery and testing.

**Deliverables.**

1. The Rust host driver of the linear application protocol; the tree and flat buffer headless hosts in Rust;
2. The whole frame pipeline and the drain policy; skipping idle frames;
3. Subscription management (identity by call site, timers, keys, streams, tasks, sources that are ordinary subscribe functions); the timer functions and promise jobs at the frame boundary, so that `async` handlers and packages that use timers work;
4. Ports: declarations, command queue, requests and deliveries, host modules, test doubles;
5. Input: key edges, touch and gestures, the hit table;
6. Error recovery: checkpoints, the atomic mode of development builds, `ErrorBoundary`, `onError`; replacing a running application under its model, by the same mechanism;
7. Engine items E2 (the state survives a throwing step), E3 (non-retaining host calls) and, with E3, [borrowed strings](engine-tree-reads.md#34-borrowed-strings-a-replaced-string-is-freed-at-once) with their validator rule and proof;
8. `perceus-ui/test` and `qjsc ui test`, with scripted input and a test host that supplies the clock and the random seed;
9. The host conformance suite; the adapter for the PocketJS simulator host;
10. `PUI6xx`.

**Exit criteria.**

- every tutorial that needs neither navigation nor text input, including those with subscriptions and asynchronous requests, runs through the protocol on the Rust headless host and on the PocketJS simulator host with the same scene checksum in every frame;
- the same scripted input gives the same scene in every frame on every host;
- in a 10-minute steady input script with text formatted from numbers, no collection is forced by heap growth and periodic updates add 0 collector-managed bytes;
- every path of error recovery has a test; in development mode a failing transaction leaves the model unchanged;
- an example application is replaced while running, by the same image and by a changed one, and continues from its model;
- the Lean proof checks over the extended set of states and rules, with no `sorry`.

### 3.5 Stage E: device

**Purpose.** An application runs steadily at the target frame rate on the StopWatch. The starting point is the guest and the OXIDE mode already on the forks ([what exists and the gaps](implementation.md#8-pocketjs-integration)), so the work of this stage is to make an early form into an implementation of the contract, not to build from nothing. It runs beside B, C and D from Stage A on.

**Deliverables.**

1. The guest implements version 1 of the linear application protocol, closing each row of the [gap table](implementation.md#82-gaps-between-the-guest-and-the-protocol): no state lost when a step fails, the return values of `pre` and `post`, skipping idle frames, the full input, the image fingerprint check, manual collection;
2. Tests for the guest itself: the same Rust code driven on the desktop against a headless host, as part of the conformance suite;
3. PocketJS's tools build the style table and the bundle from what `qjsc ui build` emits (the image, `styles.json`, the manifest fragment);
4. A one-shot command that pushes a bundle to the device (its integration with `qjsc ui dev` is in Stage G);
5. Collecting performance receipts on the device — frame-time distribution, heap, collections — through the guest's existing statistics interface;
6. The StopWatch's ports: the present device bridge arranged as typed port declarations and host modules.

**Exit criteria.**

- a counter and a timer application that updates every frame run steadily at 60 Hz on the StopWatch;
- device performance receipts are on disk; a one-hour soak shows no heap growth;
- one input script gives the same checksum in every frame on the device and on the desktop headless host;
- a transaction made to throw on purpose is recovered from, with the state kept.

### 3.6 Stage F: a complete application layer

**Purpose.** Cover every required row of the [completeness table](design.md#11-completeness), and prove it with a real application.

**Deliverables.**

1. `perceus-ui/nav`: `Nav`, `Stack`, `Tabs`;
2. The focus system: `focusable`, `FocusScope`, `FocusGrid`;
3. `TextInput` on the input-method contract, and the on-screen keyboard;
4. `Scroll`, `VirtualList`; `Portal`, `Modal`, `Defer`;
5. `perceus-ui/kit`: button, switch, slider, progress, list item, dialog, toast, action bar and the like;
6. **The StopWatch factory application**, written in v1 from scratch, to the standard of a strict build. It is the acceptance application on the first device; its list of pages is agreed with the requester at the start of this stage and covers multi-page navigation, timing, alarms, sensors and visualizations. Visualizations such as a spectrum, a waveform or particles use a numeric workspace with `<Index>`, one node per datum; the upper bound on nodes is whatever the device's frame budget measures, and a page over budget shows fewer data points instead of introducing bitmap drawing. A bulk drawing port that uploads a buffer as a texture comes after 1.0 (my call). A Tab5 application, as the acceptance application of the second device, follows the StopWatch;
7. The whole applications group ported;
8. The host operation needed for layout read-back (to be added in PocketJS, see [section 6](#6-work-in-other-repositories)).

**Exit criteria.**

- every required row except the tooling rows is done; every item of PocketJS's existing framework layer has a counterpart;
- the StopWatch factory application is a strict build with no finding and passes its smoke input scripts on the device;
- the application's largest view function, after automatic splitting, passes the ownership check.

### 3.7 Stage G: tools and documentation

**Purpose.** People who took no part in the development can use it. Runs beside Stage F.

**Deliverables.**

1. `qjsc ui dev`: watching, incremental rebuild, reload that keeps the model; targets are the PocketJS desktop host on the development machine and a connected device;
2. The four channels of the developer tools; engine item E9 (an instruction counter);
3. `qjsc ui inspect`, `new` and the project templates;
4. The content of the documentation site: tutorials, dialect specification, diagnostics manual, API reference, guides for people coming from other frameworks, the host integration guide;
5. The playground; the single-file reference for code-generating tools.

**Exit criteria.**

- the usability trial passes ([release gate 8.4](quality-and-tooling.md#84-usability));
- every tutorial is part of the automated tests;
- every diagnostic code has a documentation page.

### 3.8 Stage H: beta and 1.0

**Deliverables.**

1. The full comparison report: every workload, every control, both engines, every ablation;
2. A 24-hour soak on the device;
3. The loader examined as a trust boundary (engine item E15). (Deferred by the requester's decision: the compatibility of images across engine versions, engine item E10.)
4. The API, the dialect and the protocol frozen; the version policy written;
5. A beta: two or three applications written by people outside the core team, and the corrections their feedback calls for;
6. The release.

**Exit criteria.** All [release gates](quality-and-tooling.md#8-release-gates) hold.

## 4. Dependencies

```
A ──► B ──► C ──► D ──► F ──► H
│           │     │     ▲     ▲
│           │     └─────┤     │
│           └── performance checkpoint
└──► E (device, beside B, C and D) ──┘
                  G (beside F) ───────┘
```

- The critical path is A, B, C, D, F, H. The planner extension is at its head: no model with a string or a union can be updated in place before it.
- E depends only on A's device probes and the fixed protocol; it joins the main line when D is done.
- G's development loop depends on D's protocol driver and the codecs; documentation can begin when C ends.
- Engine items are woven in by the "needed by" column of [their table](implementation.md#9-engine-work-items) and are independent of each other, except where that table says otherwise.

## 5. What can run in parallel

This section says which directions within a stage do not depend on each other and can advance together. It makes no estimate of effort.

| Stage | Directions that can run together |
| --- | --- |
| A foundations | control baselines; device probes; the qualification survey and the three experiments |
| B language core | front-end additions; the planner extension; declared ownership and the report; the Lean proof; model layout and transactions |
| C view compilation | the reference backend and the semantic differential; view analysis and dirty bits; the kernel's regions and lists; class-name numbering; engine items E4 and E7 |
| D kernel and host | the host driver and headless hosts; subscriptions and ports; input; engine items E2 and E3 with borrowed strings |
| E device | as a whole, beside B, C and D |
| F application layer | navigation and focus; text input and scrolling; the component kit; the device application |
| G tools and documentation | the development loop and developer tools; documentation and the playground |

Among the engine items, E2, E3, E4, E6, E13 and E14 touch ownership planning, the validator or the formal proof, and need someone familiar with the Perceus implementation; they are on the critical path. The runtime kernel (ordinary TypeScript modules), the headless hosts, the benchmarks and the device line are not blocked by them.

## 6. Work in other repositories

Work on the PocketJS and firmware side happens on the requester's forks, continuing two existing branches:

| Repository and branch | Work | Stage |
| --- | --- | --- |
| `Eric-Song-Nop/pocketjs`, `feat/guest-oxide-perceus` | the guest implements version 1 of the linear application protocol, closing the [gap table](implementation.md#82-gaps-between-the-guest-and-the-protocol); tests are added | D, E |
| same | operations added to the table: a node's bounding box; setting text from a byte buffer and flushing a general command buffer (the last two depending on Stage A's experiments) | D, F |
| same | the simulator host and the desktop host use the same guest, for the conformance suite and for previews on the development machine | D, G |
| same | its tools build the style table from `styles.json` and write the bundle; its vocabulary of class names is published as a data file | C, E |
| same | the distribution side compiles and caches images by engine fingerprint | H |
| `Eric-Song-Nop/m5stack-firmware`, `feat/oxide-perceus-ui` | the OXIDE mode's build uses `qjsc ui build` and PocketJS's tools for the style table and the bundle; the default application becomes the factory application written in v1 | E, F |
| same | the StopWatch's port implementations and the device bridge | E, F |
| same | collecting device performance receipts and soak results | E, H |
| quickjs-oxide | everything else | — |

The engine version the guest pins moves forward as engine items land, and every move recompiles application images (C9). When to merge into upstream PocketJS and firmware is the requester's decision.

## 7. Risk register

| | Risk | Trigger | Response |
| --- | --- | --- | --- |
| R1 | The performance advantage does not show up, or is small | Stage A's baseline shows the controls already fast enough on this engine; or Stage C's checkpoint misses the gate | ablations locate the cost; the candidate improvements, in order, are the direct slot write, the command buffer, a fused patch instruction, a fast path for host calls. If the gate is still missed after all of them, stop and review the premises of the architecture |
| R2 | An engine item is harder than expected, or causes a performance regression | an item fails the Sweep or the gate on the size of the interpreter loop | each item lands alone; a new opcode goes on the cold path, out of the hot loop; E8 is done only if measurement shows it necessary |
| R3 | Landing on the device is blocked | OXIDE mode does not come up on the StopWatch, or interpretation in PSRAM is clearly too slow | the toolchain and the guest exist in early form; the device probes are at the very front of Stage A, where such problems show |
| R4 | The fixed vocabulary of the interface is not accepted | authors and code-generating models keep writing `items.map((it) => <Row />)`; the usability trial fails on it | computation is unrestricted and only the description of the interface has a vocabulary; the error carries a mechanical rewrite; two pages of the application are rehearsed at the end of Stage C |
| R5 | The front-end additions change the behaviour of ordinary programs, or regress a performance gate | Test262, the position cases or the Sweep fail after an addition | the additions are gated by those checks from the first commit; each addition lands alone; the constructs are recognized only by their resolved import from `perceus-ui`, so a program that does not import it takes none of the new paths |
| R6 | A soundness defect in incremental update (a missed dirty bit, a stale cache, a wrong reconcile) | any failure of the semantic differential | the reference backend comes first; the random generator runs for long periods; a failing case is reduced and joins the fixed corpus |
| R7 | A generated function exceeds the register window or the planner's limits | a large component fails the ownership check or code generation | automatic splitting at region boundaries; verified early with the largest page of the factory application |
| R8 | Images are tied to the engine build and that hinders distribution | a firmware upgrade invalidates every installed application; the guest does not compare the engine identifier today | check the fingerprint before loading; the distribution side caches by fingerprint; E10 narrows the fingerprint |
| R9 | PocketJS's contract moves away from the framework | the operation table or the style table format changes | the conformance suite runs in the CI of both repositories; the style table is made by PocketJS's own tool, so its format is not this repository's concern |
| R10 | Scope creep | a feature outside a stage's exit criteria enters the stage | the [non-goals and anti-goals](design.md#3-goals-non-goals-and-anti-goals) and each stage's exit criteria decide |
| R11 | A Stage A experiment overturns an assumption of the design | the experiment's conclusion | every experiment has an alternative in the design: three encodings of host operations; two instruction sequences for a scalar write; text can go through the byte-buffer operation |
| R12 | The planner has more gaps than are known. C14's two gaps were confirmed only during review and experiment, which shows the list of "the engine as it is" may be incomplete | the qualification survey finds a refused construct that is in no table | the survey is in Stage A; the first choice is to extend the planner to accept what the validator already allows, as the first layer of E13 does; an item that needs a new validator rule or an addition to the proof is planned on its own |
| R13 | On the target chip the engine interprets more slowly than the engine the device uses today | the engine speed ratio from the device probes | the framework comparison still holds, but the whole-stack comparison does not; speeding up the engine is planned separately and is not part of this plan |
| R14 | The ecosystem claim does not hold up | the set of real packages tried in Stage A mostly fails; or a package an application needs expects a global the device lacks, more RAM than it has, or runs too slowly | the trial is in Stage A, before anything is promised; the build notes missing globals and reports each package's size; the kernel provides timers and `queueMicrotask`; further globals are added by demand |
| R16 | A third party's image defeats the loader | fuzzing with hostile images finds an accepted image that stops the host, or a rejected class the validator misses | engine item E15 before any third-party image is accepted; the validator is treated as the boundary, with its own test layer |
| R17 | Footprint or start-up time is not acceptable on the device; the small kit is not enough | on the StopWatch the examples need more memory or start more slowly than is acceptable; the examples keep needing components the kit lacks | the examples on the device come first and give the numbers; running an image in place (E12) is brought forward if memory or start-up time is the problem; the kit grows from what the examples need |
| R15 | Findings pile up until a release is built | the acceptance application reaches Stage F with many findings | the count is shown at every build and tracked weekly; a strict check runs in continuous integration; every finding names the form to write instead |

## 8. Measures to track

Recorded and published every week:

- on each workload, the ratio of instructions to the best control (update, mount);
- on the steady input scripts, bytes allocated per frame and collections;
- image size, and the kernel's share of it;
- the number of diagnostic codes covered by the corpus; how long the semantic differential has run with nothing new found;
- the number of required rows of the completeness table that are done;
- the number of findings left in the acceptance application and in each example application; it reaches zero before a release;
- on the device, the 95th percentile and the worst frame time.

## 9. First steps

1. Set up the `bench.py ui` skeleton and the Rust flat buffer host, and get the first results on disk;
2. Build hero and the operations group for Solid and Preact and get the first comparison table on quickjs-oxide;
3. Bring up OXIDE mode on the StopWatch: first the existing Solid application for a first set of frame times, then the fixed programs for interpretation speed and collection pause;
4. Make the inspect-only reads change in the planner with its full verification, then run the qualification survey and the two experiments on host-operation encoding and the scalar-write sequence;
5. Add JSX parsing and the marks on framework constructs to the front end behind the `ui` feature, with Test262, the position cases and the Sweep unchanged;
6. Draft version 1 of the linear application protocol and the proposed amendment to the agent guide.

## 10. Compiler front-end plan refactoring

To decouple analysis from bytecode emission in `src/engine/compiler/ui/` and eliminate post-hoc IR splicing (`splice_ir_ops_with_relocation`), the compiler migrates to explicit `ViewPlan` and `TxPlan` structures ([Implementation 2.12](implementation.md#212-plans-and-plan-verification)) in eight dependency-ordered steps:

1. **Specification first:** document the `ViewPlan` and `TxPlan` scope, rules, and verifier checks in [Implementation 2.12](implementation.md#212-plans-and-plan-verification).
2. **`ViewPlan` shadow mode:** keep existing view emission intact while recording each unit into `ViewPlan` and running the verifier across all examples and tests; add regression tests proving multi-root `<Show>` residue and anchor/slot/mask defects are caught.
3. **Parser range marks (`ui_mode` only):** emit zero-instruction start/end marks for assignments, compound/logical assignments, update expressions, and calls/method calls only when `ui_mode` is enabled; verify ordinary JS/TS output is unchanged and Test262, position cases, and the Sweep pass.
4. **`TxPlan` shadow mode:** populate the write-site table in `summary.rs` during the same symbolic pass, derive write sets strictly from it, run the `TxPlan` verifier, and cross-check the table against every site matched by `tx.rs`; explain or fix every discrepancy.
5. **View emitter cutover:** remove `StackFnBuilder` handles from the planning pass and cut emission over construct by construct (static nodes/attrs, bindings, branches, lists, components and slots), gated by frame-by-frame differential checks against the reference backend.
6. **Transaction emitter cutover:** replace the in-place `rewrite_*` / `try_rewrite_*` passes in `tx.rs` with a single forward pass consuming `TxPlan`, removing all `splice_ir_ops_with_relocation` calls without regressing the count of in-place planned transactions.
7. **Remove handler mini-language:** compile handler bodies as ordinary functions reading captured values from capture slots, retiring `HandlerStmt`.
8. **Unified diagnostics and reports:** source diagnostics and build reports solely from the verified plans and remove the legacy paths.

All eight steps are landed: `view_planner.rs` builds `ViewPlan` with zero `StackFnBuilder` or `ModuleIrLinker` handles and runs `verify_view_plan` as a pre-emission gate before `view.rs`'s `ViewEmitter` allocates any builder or emits `mount`/`patch`/`unmount` (eliminating slot placeholders and deriving unmount strictly from `derive_expected_cleanups()`); `TxPlan` drives dirty-bit allocation (`dirty.rs`), the single-pass `ForwardIrBuilder` transaction emitter (`tx.rs`) using parser-marked ranges with zero `splice_ir_ops_with_relocation` calls remaining, and transaction build reports; component slot reports derive solely from `ViewPlan`; and event handlers compile directly as ordinary hoisted functions without `HandlerStmt`.
