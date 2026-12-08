# Perceus-UI quality and tooling

This page fixes the toolchain, the layers of testing, the benchmark method and the release gates: what "ready to release" means, and what evidence shows the framework to be faster than the ones it is compared with. The language is specified in [Programming model](programming-model.md), the implementation in [Implementation](implementation.md), the order of the work in [Plan](plan.md).

## 1. Command line

Everything is in the one binary `qjsc`, under the subcommand group `qjsc ui`. Compiling application code needs no Node.js, Bun, Babel or bundler.

| Command | Does | Main output |
| --- | --- | --- |
| `qjsc ui check <entry>` | parsing and all static analysis, no image. Permissive by default: rules of speed are listed as findings; `--strict` makes them errors. `--json` prints structured diagnostics | diagnostics |
| `qjsc ui build <entry> -o <dir>` | a full build. Strict by default; `--no-strict` makes a development build | code image, a position table for debugging, style table, manifest fragment, build report |
| `qjsc ui dev <entry>` | watches the source, rebuilds incrementally, pushes the new image to a simulator or a connected device and keeps the model. Permissive; shows the count of findings and the backend in use at every rebuild | a running application |
| `qjsc ui test [dir]` | runs test files on the Rust headless host and replays every tape a test records. Permissive by default; `--strict` builds as a release does | results; a tape on failure |
| `qjsc ui replay <tape>` | replays a tape, printing a checksum per frame, or stops at a given frame and exports the model | checksums, model text |
| `qjsc ui inspect <image or dir>` | size breakdown, each generated function against its limits, dirty-bit allocation, style-table statistics | a report |
| `qjsc ui pack <dir> --pak <assets>` | merges the code products with the assets and writes a `.pkb` bundle. Takes a strict build; a permissive one is packed only with `--dev`, as a development bundle | `.pkb` |
| `qjsc ui new <name>` | creates a project from a template | a project skeleton |

`build` can print the intermediate forms of a compilation — the view description, the summaries, the generated functions' code — for investigation and for snapshot tests.

**Strict and permissive.** There is one switch ([Design 5.3](design.md#53-two-classes-of-rule-one-switch)). A rule of meaning is an error whatever its position. A rule of speed is a finding in a permissive build and an error in a strict one. The defaults put the switch off while developing and on for a release: `check`, `dev` and `test` are permissive, `build` and `pack` are strict, and `--strict` or `--no-strict` overrides either. A permissive build of an application with no finding is the same compiled code a strict build gives; with findings, the application runs on the [reference backend](implementation.md#211-the-reference-backend), and its frame times mean nothing.

**The build report** is a fixed product of `build`. It names the backend the build runs on and lists every finding with its position, what is lost and what to write instead. It also lists each transaction's write set and emitted shapes, array operations done by copying, crossings through `share` and `pack`, calls to ordinary functions, split functions, the allocation and merging of dirty bits, each component's slot counts, and the bytes of each part of the image. It answers questions like "why does my application still produce garbage" and "what stands between this build and a release" without anyone reading generated code.

## 2. Diagnostics

The shape of a diagnostic is in [Implementation](implementation.md#210-diagnostics) and the list of codes in [Programming model](programming-model.md#16-dialect-rules-and-diagnostic-codes). The requirements on quality:

- every rule has at least one rejected and one accepted example in the test corpus. For a rule of speed, "rejected" means rejected by a strict build, and the same example must also run on the reference backend with the result its plain JavaScript reading gives;
- every diagnostic points at a line and column range of the **original source**;
- wherever the dialect is stricter than standard TypeScript, the diagnostic says what to write instead, and offers an edit that can be applied when the rewrite is mechanical;
- engine-side errors (the stack of a run-time exception, an ownership diagnostic) use the same position information as the framework's own diagnostics and point straight at the `.tsx`.

Type checking has two layers. Type errors in an editor come from the standard TypeScript language service reading the type declarations of the `perceus-ui` package; that is the developer's own editor, not a build dependency. Dialect rules come from `qjsc ui check`. When a type annotation does not match the actual value, the consequence is a degraded layout or a run-time exception, not undefined behaviour: the engine has no `unsafe`, and the worst outcome of a wrong image is a panic.

## 3. The development loop

One iteration of `qjsc ui dev`:

1. a source change is seen; the affected modules are re-analysed and the image rebuilt. The findings are shown with the reload: how many, where, and whether the application is running compiled or on the reference backend;
2. the running application encodes its model to text with its codec;
3. the new image is loaded in a new runtime;
4. if the structure hash is the same the model is decoded and restored; if not, `migrate` is called, and without `migrate` the application starts from `init` with a notice;
5. the whole interface is mounted again.

Because the interface is a pure projection of the model, "keep the model, reload everything" is correct for any change and needs none of the special cases of component-level hot replacement. Local transient state is discarded on reload.

There are two targets: the PocketJS desktop host on the development machine, and a device connected through PocketJS's device push channel.

## 4. Developer tools

On top of PocketJS's existing developer tools (node highlighting, pause, single step, input recording, a JSON-lines transport), four channels are added:

| Channel | Content |
| --- | --- |
| Model | the current model's encoded text, shown expanded by structure |
| Messages | the messages of each frame: transaction name, the path it applied to, arguments, the dirty bits it set |
| Frame cost | per frame: messages, bindings evaluated, host operations, bytes allocated, collections; in development builds also instructions |
| Time travel | replay from a checkpoint and the input tape to any frame |

Time travel keeps no reference to past models. It is "the latest checkpoint plus a replay of the tape", the same mechanism that reproduces a field failure.

## 5. Test layers

| Layer | Checks | Method | Runs |
| --- | --- | --- | --- |
| 1 Compiler snapshots | every stage's output is stable and as expected | snapshots of view descriptions, summaries, generated code and diagnostics; an accepted and a rejected example for every diagnostic code | every commit |
| 2 Front end unchanged | the additions to the front end leave ordinary programs alone | the Test262 vector, the position cases and the engine's own front-end tests, as today | every commit |
| 3 Semantic differential | optimized incremental update equals "render everything from scratch each time" | comparison with a reference backend, below | every commit (fixed corpus); nightly (random generation) |
| 4 Perceus on/off differential | in-place update changes no observable behaviour | the same tape with Perceus off produces the same scenes and the same model encoding | every commit |
| 5 Linearity and allocation gates | the state really is updated in place, and periodic updates really leave no garbage | on each example application's steady-state tape, built strict: no reuse miss, no inflation, no shared mark on the linear tree, no collection forced by heap growth, and new collector-managed bytes within budget ([what is promised](implementation.md#10-memory)); also run under `gc-stress` | every commit |
| 6 Host conformance | every host and every encoding backend produces the same scene | the [conformance suite](implementation.md#76-host-conformance-suite) | every commit |
| 7 Replay determinism | a tape reproduces frame by frame, on the host that recorded it and on any other | every test that records a tape replays it and compares the model and the scene per frame; record on one host, replay on another, compare checksums per frame; a chaos mode with reordered and delayed deliveries | every commit (a test's own tape); nightly (across hosts, chaos) |
| 8 Device | correct and stable on the device | smoke tapes; a 24-hour soak (the heap does not grow, no frame overruns); performance receipts | before a release and weekly |
| 9 Formal | the ownership rules themselves hold | the Lean proof ([E6](implementation.md#9-engine-work-items)) | when the ownership rules change |

**Layer 3 is the most important defence of this architecture.** All the risk of incremental update sits in three places: a missed dirty bit, a slot cache out of step with the host's state, and a wrong list reconcile. The reference backend is deliberately naive: after every commit it runs the whole view from the start and builds the complete scene on a new headless host. The optimized backend is compared with it after every message, scene tree against scene tree. Input comes from two sources: the hand-written example applications and their tapes; and a random generator that produces random model types, random transactions, random views (with nested `Show`, `For`, components and slots) and random message sequences. A mismatch is reduced automatically to a minimal reproduction and added to the fixed corpus.

The reference backend is more than a test device. It is the executable form of what a program means ([Design 5.1](design.md#51-what-a-program-means)) and what a permissive build runs when an application has findings. The random generator therefore also produces programs that break rules of speed — a standard method on a model array, a closure over a draft, a model object handed to an ordinary function — and checks two things about each: a strict build rejects it with the expected code, and the reference backend gives the result of its plain JavaScript reading.

**The replay check of layer 7 is what stands behind "pure by promise".** An ordinary function called from a view or a transaction is not analysed. If it reads a clock, keeps a counter or depends on anything but its arguments, the replay of the tape that exercised it differs, and the test fails naming the first frame and the first model path or scene node that differs.

Layers 4 and 5 are the [agent guide](../../AGENTS.md)'s existing requirements for changes to Perceus and `PackedStruct`, extended to the level of the framework.

## 6. The repository's existing gates

The [agent guide](../../AGENTS.md) says what to run by the path a change touches. The parts of Perceus-UI fall as follows:

| Change | Rule today | Note |
| --- | --- | --- |
| `docs/perceus-ui/` | no benchmark | documentation |
| the front-end additions and the framework's compile stages | the Sweep, and `compile corpus`, `compile probe`, `compile matrix` | they are source parsing, lowering and compilation |
| [engine items](implementation.md#9-engine-work-items) E2, E3, E4, E6, E8, E13, E14 | the Sweep, and the full local verification for Perceus and `PackedStruct` | they touch `core/src/vm/`, `core/src/heap/`, `core/src/bytecode/`, `src/engine/compiler/register/` |
| `packages/perceus-ui/` | read literally, the Sweep | see the proposed amendment below |
| new commands under `scripts/benchmark/` | that directory's unit tests | a new tool comes with tests and a README section |

**A proposed amendment to the agent guide**, one of Stage A's deliverables: add a row saying that changes to `packages/perceus-ui/` and to the framework's compile stages run `bench.py ui sweep`, and name layers 3, 4, 5 and 6 of section 5 as required checks for those paths. The Sweep measures the engine's 37 suite programs and cannot tell one version of the runtime package from another.

## 7. Benchmarks and comparisons

"Faster than React, Solid and Svelte" is a claim that needs evidence, and this section says how the evidence is taken. What exists today is the frame time of JS mode and AOT mode on the StopWatch ([Design, section 4](design.md#4-evidence-and-premises)); there is nothing yet comparing frameworks on the same engine, and nothing at all for OXIDE mode.

### 7.1 Workloads

| Group | Content | Question it answers |
| --- | --- | --- |
| Applications | the applications of PocketJS's cross-framework benchmark (hero, cards, stats, settings, music and others), ported to Perceus-UI | directly comparable with PocketJS's existing data for Solid, Vue Vapor and Octane |
| Operations | modelled on the common framework benchmark and scaled to the device: create 100 and 1,000 rows, replace all, change every tenth row, select a row, swap two rows, remove a row, append, clear | the unit cost of each kind of update |
| Device | the StopWatch factory application first, the Tab5 application later; each with scripted tapes (steady state, page change, list scrolling) | whole-frame behaviour of a real application |
| Cold start | from loading the image to committing the first frame | start-up cost |

### 7.2 Controls

Solid (the universal renderer PocketJS uses), Vue Vapor, Octane, Preact, React and Svelte 5. The principles:

- each framework is connected to the same host interface by its **idiomatic** non-DOM rendering path; one with no such path (Svelte, for instance) is connected through a minimal DOM shim, and the report says so;
- a control's bundle is built with its own toolchain at a fixed version. This is preparation of the benchmark, not part of the product toolchain;
- every control and Perceus-UI run on **the same quickjs-oxide build**. This is the **framework comparison**; it answers "does this architecture cost less than the other frameworks";
- the controls also run in the firmware's JS mode (QuickJS-NG). "Perceus-UI on quickjs-oxide" against "the best control on QuickJS-NG" is the **whole-stack comparison**; it answers "is an application really faster on the device after the change". It also reflects the engine's interpretation speed: if quickjs-oxide interprets more slowly than QuickJS-NG on the target chip, the difference shows here;
- the StopWatch firmware's AOT mode, which compiles the application to Rust with no JavaScript engine, is the **upper reference** on the device: the same device workloads are reported in all three modes side by side, and the distance between Perceus-UI and AOT mode must be bounded and written in the report;
- all of these are reported, and all enter the release gates.

### 7.3 Metrics

| Metric | Standing |
| --- | --- |
| retired instructions | **the deciding metric**, as in the repository's measurement principles |
| wall-clock time | reported beside the instructions, with the range of repeated runs of one version |
| host operations | a sanity check: not more than a control's |
| bytes allocated, new collector-managed bytes, collections, longest pause | the evidence that periodic updates leave no garbage |
| peak and live heap | from the memory report |
| shipped size | the image's bytes; for a control, both its minified source and its size as an image compiled by the same engine |
| load time | the cold-start group |

Instruction counts are not stated as speed. On the device the distribution of whole-frame time is measured as well.

### 7.4 Ablations

To know where an advantage comes from, each group also runs with: Perceus off; dirty bits off (everything dirty); each of the three encodings of host operations; each of the two instruction sequences for a transaction's scalar write.

### 7.5 Where it lives

- The commands are under `scripts/benchmark/oxbench/`, called as `python3 scripts/benchmark/bench.py ui …`, with unit tests and a README section.
- Measurements run serially; results go to a new directory under `target/` or outside the repository and are kept out of commits.
- A report gives: the tier, the commands as run, the base and candidate commits, the summary table, and one line of explanation for each instruction change.

## 8. Release gates

1.0 is released when all of the following hold. The factors in the performance table are **proposals**, made final once [Stage A](plan.md#31-stage-a-foundations) has the baseline; making them final may change a number, not remove a row.

### 8.1 Performance

| Dimension | Proposed gate |
| --- | --- |
| Update, framework comparison (partial updates of the operations group, steady frames of the applications group) | instructions at most 0.5 times the best control's |
| Mount, framework comparison (create rows, first frame of a page) | instructions at most 0.7 times the best control's |
| Whole stack (device group, whole-frame time on the StopWatch) | clearly faster than JS mode (Solid on QuickJS-NG); within a bounded distance of AOT mode, the bound set once Stage A has the baseline |
| Steady-state garbage | periodic updates (numbers, text formatted from numbers, fields of a row) add 0 collector-managed bytes; no collection forced by heap growth in a 10-minute steady tape |
| Peak heap | at most 0.5 times the best control's |
| Shipped size | at most 0.5 times the smallest control's, compared as images of the same engine |
| Device frames | on the device tapes, the 95th percentile within one frame's budget and the worst frame within two |
| Soak | 24 hours with no heap growth and no overrunning frame |

### 8.2 Correctness

- all nine layers of section 5 pass; the random semantic differential has run for the agreed duration with nothing new found;
- everything released is a strict build with no finding: the StopWatch factory application, the applications group and every tutorial;
- no known defect makes the interface disagree with the model;
- the StopWatch factory application passes every smoke tape on the device.

### 8.3 Completeness

- every row marked required in the [completeness table](design.md#11-completeness) has an implementation, tests and documentation;
- the StopWatch factory application is written in v1, with no module-level mutable state in application modules and no `fx.run`;
- the whole applications group is ported;
- every item of PocketJS's existing framework layer has a counterpart.

### 8.4 Usability

- every diagnostic code has a documentation page; the suggested fixes are verified on the corpus;
- the documents and templates of section 9 are complete;
- a trial by someone who took no part in the development, or by a code-generating model: an application with a list, navigation, text input and one port, built from the documentation alone.

### 8.5 Stability

- the public API, the dialect's rules and the linear application protocol are frozen and their version policy is written down;
- the distribution and fingerprint policy for images is decided and implemented.

## 9. Documentation and learning material

| Material | Content |
| --- | --- |
| Tutorials | a graded set: counter, to-do (with text input), tabs and a dialog, a timer and subscriptions, an asynchronous request and ports, navigation, testing and replay. Each file compiles on its own, carries its own assertions, and is part of the automated tests |
| Dialect specification | the [programming model](programming-model.md) in full, with an accepted and a rejected example for every rule |
| Diagnostics manual | one page per code: meaning, cause, how to change the source |
| API reference | generated from the package's type declarations |
| Guides for people coming from elsewhere | "if you know React, Solid or Svelte": a table of corresponding concepts and how common forms are rewritten |
| Host integration guide | the linear application protocol, the host operations, the conformance suite |
| Example applications | the StopWatch factory application; the applications group |
| Playground | editing and running in a browser: the engine's WebAssembly build with the simulator host |
| A single-file reference for code-generating tools | one file with every dialect rule, API signature and idiom; with the structured diagnostics of `check --json` it closes the loop of generate, check, fix |
| Project templates | blank; a round-screen device of the StopWatch kind |
