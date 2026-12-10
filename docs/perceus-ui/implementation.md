# Perceus-UI implementation

This page says how the forms of the [Programming model](programming-model.md) are compiled and run: the compiler's stages, the dirty-path system, slot layout, the runtime kernel, the host contract, the integration with PocketJS, and the changes needed in quickjs-oxide. The constraints come from [Design, section 8](design.md#8-constraints-the-engine-imposes); their numbers (C1 to C14) are used here directly.

A code fragment marked as an illustration shows a shape, not literal output. Where something is "the implementer's choice", the design states only the property it must have.

## 1. Code layout

| Place | Content |
| --- | --- |
| The engine's front end, `src/engine/compiler/` | TSX parsing, the view description, per-function summaries and the link step are added here ([Design D9](design.md#d9-one-front-end-the-existing-one)). Model layout, transaction and view compilation, dirty-bit allocation, class-name numbering and the diagnostics sit beside them behind a new feature `ui` of the root crate. File layout is the implementer's choice and must pass `scripts/checks/check-source-layout.py` |
| `apps/cli/src/qjsc.rs` | the `qjsc ui` subcommands |
| `packages/perceus-ui/` | the runtime kernel, the type declarations, `nav`, `kit`, `test`; all written in the dialect itself or in its host-module subset |
| The reference backend | the plain implementation of what a program means ([2.11](#211-the-reference-backend)): copy-on-write drafts and a view rendered whole. It is the other side of the semantic differential, and its draft is what a transaction that cannot be kept in place runs on. Where its parts live is the implementer's choice |
| Host driver | Rust code that implements the [linear application protocol](#7-the-linear-application-protocol-and-the-host-contract). It depends only on `quickjs-oxide-core` (`no_std` with `alloc`) so that an embedded host uses it directly |
| `tests/ui/`, `packages/perceus-ui/tests/` | snapshot and differential tests of the compiler; runtime tests |
| `scripts/benchmark/oxbench/` | the commands of `bench.py ui` |

## 2. Compiler

### 2.1 Stages

A Perceus-UI application goes through the same pipeline as any program. The stages in bold are what the framework adds; the rest exist today. A diagnostic's code decides its kind — error, finding or note — and a finding is an error in a strict build (2.8); the stages are the same in either case.

| Stage | Input | Output | Diagnostics |
| --- | --- | --- | --- |
| Parse | source files | linear IR per function; **a view description for each component; marks on transactions, handlers and model reads** | syntax errors |
| Resolve | linear IR | names bound to declarations | undefined names and the like |
| **Link** | all modules of the application | one unit with one type environment; imports bound to exports | `PUI7xx` |
| **Model layout** | type declarations | struct table, path table, codecs, structure hash | `PUI1xx` |
| **Summaries** | resolved code of the marked constructs | per function: paths read through each parameter, paths written, whether it keeps an argument, and transaction write-site tables (`TxPlan`) | `PUI2xx`, `PUI3xx` |
| **Dirty-bit allocation** | read sets and write sets | bit assignment per mask domain; a mask constant per transaction and per binding | `PUI810` |
| **Class-name numbering** | class-name literals | integer ids in the generated code; `styles.json` | `PUI5xx` |
| **Plans and verification** | view descriptions, summaries, masks | verified `ViewPlan` and `TxPlan` (2.12) | internal consistency checks |
| **Emission of generated functions** | verified plans, masks | mount, patch, unmount and step functions, written through the ordinary function builder | `PUI4xx`, `PUI6xx` |
| Stack code and register lowering | all functions | register code, with in-place updates planned by Perceus | `PUI801`: a declared ownership could not be granted; `PUI802` |
| Validation | the image | accepted or rejected | the bytecode validator, the last line of defence |

### 2.2 The front end

There is one front end, the engine's. The framework adds to it; it does not sit beside it.

**Parsing.** The parser learns JSX. It also recognizes the framework's constructs by their resolved import: a call to `tx`, a component (a function whose body returns JSX), a handler arrow in an event attribute, `defineApp`. It parses their bodies with the ordinary statement and expression parser, in a mode (`ui_mode`) that emits zero-instruction range marks for what the later stages need: JSX expression boundaries, statement boundaries, assignments, compound/logical assignments, update expressions (`++`/`--`), and call/method-call boundaries. When `ui_mode` is off, none of these marks are emitted.

**The view description.** For a component the parser does not emit code for the JSX directly. It records a small tree — elements, attributes, children, regions — in which every dynamic attribute or child holds its expression as ordinarily compiled code. This is the only tree the framework introduces, and it describes views, not programs.

**After resolution.** Summaries are computed on the resolved code of the marked ranges, so the answer to "what does this name refer to" is the engine's own: hoisting, shadowing and imports are not reimplemented. Source positions stay on the code as they do for any construct, so run-time errors, ownership diagnostics and the disassembly point at the user's `.tsx` with no remapping.

**Summaries, and code without one.** Every function is compiled as any TypeScript function is. For a function that a view or a transaction calls, the front end also tries to compute a summary: the model paths it reads through each parameter, the paths it writes, and whether it keeps an argument. When it succeeds the function is an **analysed helper**, and a model slice can be lent to it. When it cannot — the function is in a package, or uses forms the summary does not cover — the function has no summary, and a call to it is taken to read the whole of every argument and to keep every argument. That one assumption is why an object of the linear tree handed to it is a finding (`PUI111`), and why nothing else about it needs checking.

**Behaviour of existing programs.** None of this may change how a JavaScript or TypeScript program without these constructs compiles. Test262, the position cases and the Sweep gate the additions.

### 2.3 The module graph

- The compiler receives every module reachable from the entry point, packages included. A bare specifier is resolved from `node_modules` through the `exports`, `module` and `main` fields of `package.json`; a CommonJS module is wrapped and its `require` calls are bound at link time; cyclic imports have their standard meaning. An import that cannot be resolved is an error (`PUI710`), and so is an `import()` whose specifier is not a literal (`PUI720`); one with a literal specifier is bound like a static import and resolves at once.
- The link step compiles them into one unit: each module's top-level bindings keep their own scope, and an import refers to the exporting binding directly.
- One type environment spans the unit, so a model literal in one module packs against a layout declared in another (C5).
- **Reachability**: a top-level declaration not referenced from the entry point is left out of the image. The same holds for the runtime kernel, so a capability the application does not use (virtual lists, text input, a kind of gesture) takes no space.
- A host module is compiled as usual and marked as not requiring in-place update.
- **Globals.** The link step collects the free global names of every module. A name that neither the engine, the kernel nor the target's host profile provides is noted (`PUI730`), as are `eval` and the `Function` constructor, which throw on a device without a compiler.

### 2.4 Model layout

- **Struct table.** For every model struct, the order of its fields and the storage class of each. A generic model type is expanded per type argument into a concrete declaration; each variant of a union is its own struct. A literal's keys are reordered to declaration order so that the engine recognizes it as a `PackedStruct`. A union of string literals may be folded to a small integer in a number slot, as an optional optimization.
- **Path table.** One number for each static path from the root through struct fields. An array is one path node; its element type starts a separate **mask domain** whose paths are relative to the element.
- **Codecs.** An encode and a decode function for every type that appears in an `encode` or `decode` call, in checkpoints or in developer tools. An encode function borrows the model read-only; it reads fields and concatenates strings, and calls no native function that would mark its arguments (C1, C6). The wire format is compact text of the implementer's choice, provided it carries the structure hash, can be decoded as a stream, and is deterministic for a given model.
- **Shared fields.** A field of type `Shared<T>` is one general value slot in its parent's layout and one node in the path table. Nothing below it has a layout, a path or a mask domain. The value in the slot is an ordinary object, permanently marked shared; a unique parent may point at a shared child ([Tree reads, section 2](engine-tree-reads.md#2-why-the-limit-is-in-the-planner-and-not-in-the-ownership-model)), so an island does not disturb the planning of the tree around it. Its codec is generated from `T` when `T` is plain data, and is the general codec otherwise: it encodes the plain data it finds and skips what cannot be encoded (`PUI130`), which a restore replaces with the value `init` gives.
- **Crossing functions.** `share` and `pack<T>` are generated per type, as the codecs are. `pack<T>` reads an ordinary value field by field and builds packed literals; `share` of a linear slice builds ordinary objects from a borrow; `share` of an ordinary value returns it, and in a development build checks that it is plain data and freezes it. None of them calls a native function on a linear object.
- **Structure hash.** A hash of the normalized description of the model type, written into the manifest and used by hot reload and persistence to decide whether `migrate` is needed.

### 2.5 Transactions

**Analysis.** For each transaction:

- **the write set** W: the paths written, with unconditional writes kept apart from writes inside a branch; for an array path, "an element changed" is kept apart from "the structure changed";
- **ownership rules**: every non-scalar right-hand side stored in the linear tree is a new value, a moved value or the result of `clone` or `pack` (`PUI110`); a draft cursor does not escape (`PUI212`, `PUI215`); a draft slice is not an argument of a function without a summary (`PUI111`);
- **writes through a shared field**: emitted in the same spread shapes, expected to copy and not to be planned in place, and recorded as a write of the field as a whole;
- **commands**: the uses of `fx`. `fx.send(P.op(a, b))` becomes a write of (port number, operation number, arguments) to the command queue, with no command object; the callback of `fx.request` is hoisted as a handler.

**Emission.** A draft write is emitted as code in one of a fixed set of shapes, each of which the Perceus planner plans as an in-place update. The table gives the meaning of each in source terms:

| Source | Emitted as |
| --- | --- |
| `d.k = v` | `{ ...d, k: v }` |
| `d.a.b = v` | `{ ...d, a: { ...d.a, b: v } }` |
| `d.items[i].f = v` | `{ ...d, items: d.items.with(i, helper(d.items[i], v)) }`, with the element update in a helper |
| several fields | merged along the path tree, each node taken and put back once |
| branches and loops | the draft threaded through control flow as a linear variable |
| a call to a sub-transaction | `{ ...d, k: sub(d.k, args) }` |
| a linear array operation | the engine's linear array operation; until it exists, a copying implementation in the kernel |

The planner recognizes shapes, and a semantically equal form written differently may fall back to copying ([record](engine-tree-reads.md#4-a-second-gap-found-in-the-same-experiments-shallow-updates-on-a-tree)). The catalogue of emitted shapes is therefore exact, each shape has a qualification test in the engine, and a shape is added only after the planner and the validator support it. Because the front end emits code, not text, the shapes are reproduced exactly every time.

**A transaction that cannot be kept in place.** When a body captures the draft in a closure, hands it to a function without a summary, or uses a form outside the catalogue, the compiler does not lower it. The step makes an ordinary copy of the transaction's slice (`share`), runs the body as written on a copy-on-write draft over it — the reference backend's draft — and writes the result back (`pack`), setting the dirty bits of the paths the draft recorded as written. This is a finding, and the only fallback in the system: everything else an application contains is compiled one way.

**Declared ownership.** A step function and every transaction function declare that parameter 0 enters as a unique tree and leaves as one. The planner takes the declaration as its starting state and must keep it; if it cannot, that is `PUI801` (2.8).

**Splitting.** A transaction that would exceed a limit of C3 is split at statement boundaries into a chain of functions that pass the state along linearly; if it cannot be split the error is `PUI802`.

**Step dispatch.** The compiler generates one step function. It dispatches densely on a message's transaction number, follows the lens to the target slice, calls the transaction function and puts the result back. Lens kinds are known at compile time. A message for a list row carries an index hint and the key; the step checks the key at that index first, searches by key if it differs, and drops and counts the message if the row is gone.

**An instruction sequence still to be chosen.** For a scalar field of the unique root, a direct slot write may replace a spread with a reuse check. It may be clearly cheaper, but the validator must then accept a direct slot write to a tree-unique value. Stage A counts both sequences on the same transactions before deciding; the source language is unaffected.

### 2.6 Views

**Binding time.** Each expression in a view is static (it depends only on constants) or dynamic (it depends on props, a `Focus`, a local transient or a derived value). The decision comes from the summary of the expression's resolved code, not from naming conventions. A static attribute goes into the mount code and is written once; a dynamic one becomes a binding.

**Read sets.** For each binding, the set R of paths it reads. A helper's result depends on the read sets of all its arguments, and what it reads is followed along the call graph. A call to a function without a summary reads the whole of each argument. A read of any part of a shared field reads the field. A derived value's read set is that of its initializer, and a binding that uses it inherits it.

**Slot allocation.** A numeric binding gets a number slot; a text binding gets a number slot for each number it depends on and caches no string (section 4); a node gets a node slot; each captured value of each handler gets a capture slot; each `local` field gets a local slot, or a value slot when it is not a number, a boolean or a string; a derived value that is not a number gets a value slot. The slot counts of a component are compile-time constants and form its **instance layout**.

**Handlers.** A handler arrow is hoisted to a module-level function and given a handler number. Its body is compiled as ordinary code, whatever it contains; an `async` handler is an `async` function. The scalars and strings it uses are written to capture slots at patch time, and only when their read set is dirty; a `Focus` it uses is encoded as a lens number, with the row instance if it is inside a list.

**Component calls.** A use of a child component is compiled to **static** calls of its mount and patch functions. A generic component is generated once per type argument. Props are flattened: a `Focus` prop and the first scalar props are register parameters, within the limit of C3, and the rest travel in slots at the call site. The call site compares dynamic props with their last values and passes "props changed" as a flag, which the child combines with its own dirty bits to decide whether to skip.

**Slots.** Slot content is compiled at the use site into a mount function and a patch function; the receiver calls them through a number fixed at compile time. When a component is used in several places with different content the call dispatches on that number to static calls. A slot with parameters passes its arguments to the pair of functions, a `Focus` argument as a borrow. The row function of `For` uses the same mechanism.

**Elements are not values.** JSX is accepted where the view description can place it: as the result of a component, as a child, as slot content, in the branches of a ternary or of `&&`. JSX produced by ordinary code — the callback of a `map`, an element pushed into an array, a component called as a function — has no place in the description and is an error (`PUI330`); when the form is a `map` over an array with a JSX callback, the diagnostic carries the rewrite to `<For>`.

**Regions.** `Show`, `Switch`, `For`, `Index`, `VirtualList`, `Portal`, `Defer` and `ErrorBoundary` each become a region with an anchor node and its own range of instances. A region's content is compiled to separate functions, which is also the natural place to split for function size.

**The subscription function** is analysed by the same rules: it borrows the model read-only, its read set decides when it must be reconciled again, and each `sub.*` call site gets a number that is the subscription's identity.

### 2.7 Code generation and backends

Generated functions go through the same stack code and register lowering as everything else. They satisfy:

- every function that receives the model or a slice of it is planned by Perceus as an in-place update or as a read-only borrow, as it declares (C2);
- the register count stays inside the window of C3 and the stack-instruction count inside the planner's limit, by splitting at region or statement boundaries;
- no closure captures the model and no native method is called on it (C1, C8);
- host operations are emitted through a thin layer whose form is set by the [encoding backend](#73-encoding-host-operations).

**A later optimization**, admitted only on measured benefit and not required for 1.0: a fused instruction for the hot path of a patch, for example "compare with the slot, and if different store and emit the host operation" in one step.

### 2.8 Ownership check

Each step, transaction, view, subscription and codec function declares how it receives the model, and the planner reports, per function, whether it granted the declaration. A refusal is `PUI801`. The diagnostic points at the source construct responsible and gives the planner's reason: where a value escapes, which read created an alias, which call keeps an argument.

`PUI801` is the last of the findings and the net under the others. The summaries catch most causes earlier and name them better (`PUI110`, `PUI111`, `PUI213`, `PUI310`); what they miss, the planner still refuses.

**One path for every diagnostic.** The pipeline has one setting, strict or permissive ([Design 5.3](design.md#53-errors-findings-and-notes)). It changes whether a finding fails the build. It changes nothing else: both kinds of build compute the same diagnostics and emit the same code.

| | Permissive build | Strict build |
| --- | --- | --- |
| an error | fails | fails |
| a finding | listed, severity warning | fails |
| a note | listed | listed |
| what runs | compiled code; a transaction with a finding runs on a copy (2.5) | compiled code |

**The build report** lists every finding with its position, what is lost — which subtree stops being updated in place, which transaction runs on a copy — and the form to write instead, and every note. It also lists what is not a finding and still costs: array operations done by copying, crossings through `share` and `pack`, calls to functions without a summary with the paths they depend on, the size of each package, merged dirty bits, split functions. It is a build product, for people and tools.

The manifest fragment records whether the build was strict, so that the tool that writes a release bundle can refuse one that was not.

This turns I8 from a convention into a mechanism: once an application passes a strict build, its state is known to be updated in place, and until then the report says exactly where it is not. The bytecode validator checks again when the image is loaded, as a second line of defence independent of the compiler.

### 2.9 Styles

This layer numbers class names; it does not interpret them ([Design D11](design.md#d11-class-names-are-numbered-here-and-translated-by-pocketjs)).

- Every `class` literal is split into names, which are put in a canonical order, so `"a b"` and `"b a"` are one entry. Each distinct entry gets an integer id.
- Conditional class names are enumerated at compile time into a finite set of entries; the binding's value is an id, and no string appears at run time. Past 256 combinations (`PUI502`) a permissive build resolves the class string as the program runs, through `ui.__styleId`.
- `styles.json` lists every entry with its id and the source position of each place it was written.
- PocketJS's tool reads `styles.json` and the theme and writes the style table: the meaning of each name, the `focus` and `active` variants, transitions and keyframes, colours. It reports a name it does not know at the position `styles.json` gives (`PUI503`), and an unsupported variant likewise (`PUI501`).
- For `qjsc ui check` to report an unknown name without that tool, `qjsc` reads PocketJS's vocabulary as a data file, when one is given. It checks membership and nothing else.

### 2.10 Diagnostics

A diagnostic is a structured value: a code, a kind (error, finding or note), a severity that follows from the kind and the strict switch, a main range, related ranges, a cause, and a suggested change as text edits a machine can apply. The compiler does not stop at the first error; each module collects its own. `qjsc ui check --json` prints the machine-readable form for editor integration and for code-generating tools.

### 2.11 The reference backend

The reference backend is the meaning of [Design 5.1](design.md#51-what-a-program-means) made executable. Its use is to test the compiler: it is the other side of the semantic differential ([test layer 3](quality-and-tooling.md#5-test-layers)). An application does not run on it. One piece of it does ship: its draft, on which a transaction that cannot be kept in place runs (2.5). It has to be correct and plain. Its speed is not a goal.

- **The model** is an ordinary JavaScript value with no packed layout.
- **A draft** is copy-on-write. A transaction receives a draft of its slice; a write copies the objects on the path from the root to the written field, once per transaction, and leaves the model it started from untouched. Every standard JavaScript form works on a draft with its ordinary meaning: `try`, closures, native methods. When the transaction returns, the draft becomes the next model and is revoked, and a later use throws (`PUI215`). When it throws, the draft is dropped, so the transaction is atomic. Whether copy-on-write is done with a proxy or with a private copy of the slice is the implementer's choice.
- **A view** runs from the start after every commit and produces a complete description of the scene. There are no dirty bits, no slots and no hoisting. This part exists only on the test host.
- **The kernel contract is the same.** Messages, the queue, subscriptions, ports, timers, checkpoints and the frame pipeline are those of section 6, and the host sees the same protocol.
- **The front end is the same.** The reference backend takes the same parsed program, with the same errors.

Agreement between the two is required for every program without an error, findings or not, and is what layer 3 tests. The test host supplies the clock and the random seed to both runs, so a program that reads them is compared on equal terms ([Design D20](design.md#d20-nothing-is-asked-of-an-application-for-the-sake-of-determinism)).

### 2.12 Plans and plan verification

Between front-end analysis and bytecode emission sit two thin, single-use **plans**: `ViewPlan` and `TxPlan`. They separate *what* the UI compiler decided from *how* register bytecode is emitted, so analysis, emission, diagnostics and build reports share one source of truth.

**`ViewPlan` (a tree of view units).** Each unit — a component root, a branch of `Show` or `Switch`, or a row of `For` or `Index` — records:

- its created nodes (each with parent, anchor, and slot) and its explicit top-level root node list;
- its bindings: target node and property/style/text/image kind, compiled expression instruction range (not an AST), read set, dirty mask, and cache slots;
- its hoisted handlers: handler id, captured values, and capture slots;
- its dynamic child regions (`Show`, `Switch`, `For`, `Index`, `VirtualList`, `Portal`, `Defer`, `ErrorBoundary`) with their parent container, anchor node, and child units;
- its side-effect registrations (scroll containers, text inputs, focus scopes).

Unmount, detach and reattach sequences are **not** stored as a separate ad-hoc list: they are derived directly from the unit's root nodes, regions, child units and registrations, so mount/unmount symmetry holds by construction.

**`TxPlan` (a write-site table plus summary, not a second representation of the body).** A transaction body is arbitrary JavaScript whose control flow stays in the engine's linear IR. Each transaction's `TxPlan` holds:

- a **write-site table**: each entry carries its parser-marked instruction range, resolved model path (or array domain path), write kind (field write, nested write, array index write, linear array method, sub-transaction call, nav helper, or mutating helper call), and whether it executes inside a branch;
- the write set and dirty mask, **derived strictly from the write-site table** (never computed independently);
- the execution mode decided during planning: `InPlace` or `CopyFallback` (with the reason recorded once);
- per-helper summaries extended with a `may_write_unknown` flag.

**Rules and guardrails.**

- Plans are built once and consumed once. No optimization passes run on a plan, and a plan never represents ordinary statements, control flow, or general expressions.
- **Allowed:** copying a self-contained compiled expression instruction range into a generated function (with jump relocation).
- **Forbidden:** pattern-matching already-emitted instructions to discover mutation sites and splicing edits back into an existing function's instruction stream. Mutation sites come only from parser marks emitted in `ui_mode`, and transaction emission is a single forward pass over the original instructions that copies unchanged ops and emits the planned shape at each write site into a fresh instruction stream.

**Plan verifier.** Before emission (and during shadow migration, alongside the existing emitter), a lightweight verifier checks internal self-consistency of both plans:

1. **Regions and slots:** every dynamic region has a valid anchor in its parent container; slot indices within each store (`NODES`, `NUMS`, `VALS`, `CAP_NUMS`, `CAP_STRS`, `LOC_NUMS`, `LOC_STRS`) are non-overlapping and within the unit's declared counts; every root node, child unit, region and registration has an exact 1-to-1 cleanup entry.
2. **Binding and subtree masks:** every binding's dirty mask covers the dirty bits of its read set; each unit's subtree mask equals the union of its own bindings and its child units.
3. **Dirty-bit soundness (Section 3.2):** for every write site in `TxPlan` and every reader site whose path is related, the transaction's dirty mask intersects the reader's mask.
4. **Exhaustive draft classification:** every use of a draft value in a transaction is classified as a read, a recognized write site, or an argument to a summarized helper; any unclassified use forces `CopyFallback` rather than being silently ignored.
5. **Conservative helper fallback:** if a helper has `may_write_unknown`, the entire slice passed to it is marked dirty.

The verifier checks plan self-consistency; it does not prove that a plan matches source semantics or that an emitter faithfully lowered a plan. Those remain verified by frame-by-frame differential testing against the reference backend ([test layer 3](quality-and-tooling.md#5-test-layers)).

## 3. Dirty paths

### 3.1 Definitions

- A **path** is a sequence of fields from the root of a mask domain. Two paths are **related** when one is a prefix of the other, equality included.
- The **write set** W(t) of a transaction t and the **read set** R(b) of a binding b are sets of paths.
- Each mask domain has some dirty bits. The allocation maps every path that is read or written to a non-empty set of bits.

### 3.2 The correctness condition

For any transaction t and binding b: if some p in W(t) and q in R(b) are related, the bits t sets and the bits b tests intersect.

In words: any write that may affect a binding causes that binding to be re-evaluated. The converse is not required. After re-evaluation, the slot comparison decides whether the host is called, so a spurious bit costs the instructions of an evaluation, never a spurious host operation, and never an error.

### 3.3 Allocation

1. Only paths **read by some binding, derived value or subscription** get bits. A path that is written and never read needs none.
2. Paths read by exactly the same set of bindings form a class; a class gets one bit.
3. The bits a path tests are the bit of its own class and the bits of the classes of all its ancestors and descendants. Writes likewise.
4. A 32-bit word offers 31 bits. With at most 31 bits the dirty word is one local variable of the patch function; with at most 62, two; beyond that the words live in an integer array of the session and each component reads the words it uses.
5. Past the configured budget, the deepest classes with the fewest readers are merged into the class of their parent path, and `PUI810` reports it.

### 3.4 Levels

- **The root domain**: paths of the model root.
- **Element domains**: one per array element type. A row's dirty bits are relative to the row and stored with the row instance.
- **Instances**: each component instance has a local word that records changes of its `local` fields and its "props changed" flag.

A component's **subtree mask** is the union of the bits tested by its own bindings and all its descendants', computed at compile time. The first statement of a patch function uses it to skip the whole subtree.

### 3.5 Arrays

An array path has two bits: **structure** (length or order changed) and **elements** (something inside some elements changed).

- Only the elements bit set: the list region reads the **dirty-row buffer**, a fixed-capacity table of row indices, and patches those rows alone. If the buffer overflowed, all rows are patched.
- The structure bit set: a keyed reconcile runs, then newly mounted and dirty rows are patched.

### 3.6 The writing side

A transaction's unconditional writes are merged into one constant, set once when the transaction is dispatched; a write inside a branch sets its bits in the branch. A transaction on a row writes the row index into the dirty-row buffer.

## 4. Slots and instance layout

A session owns the following stores. All are typed arrays or ordinary arrays held only by the runtime, and none contains an object of the linear tree.

| Store | Element | Content |
| --- | --- | --- |
| node slots | 32-bit integers | host node handles |
| number slots | 64-bit floats | the last value of a numeric binding; a style id; a number a text binding depends on. Initialized to NaN so that the first comparison differs |
| capture slots | one set of numbers, one of strings | values a handler uses |
| local slots | one set of numbers, one of strings | `local` fields |
| value slots | an ordinary array | a derived value or a local transient that is not a number, a boolean or a string: an index view, or an ordinary value computed from scalars, shared islands or copies |

**A text binding caches no string.** Storing a string in any container that is not unique marks it shared, after which only a full collection frees it. So: for text formatted from numbers the cache holds those numbers, and only when one changes is the text rebuilt and handed to the host, the temporary string being dropped after use; text that shows a string field of the model is not compared at all and follows its dirty bit. In the second case a spurious bit sends one extra text operation to the host, a deliberate trade.

The remaining stores:

| Store | Element | Content |
| --- | --- | --- |
| instance table | several parallel integer arrays | component number, parent instance, base of each kind of slot, local dirty word, lens |
| region table | several parallel integer arrays | anchor, current branch, row range, last keys, dirty-row buffer |
| hit table | 32-bit integers | node slot to handler number and instance, for assigning a touch |

- Each store grows by doubling. When an instance or a row unmounts, its slot ranges return to a free list per component type and serve the next instance of that type; a store does not grow without bound under repeated mounting.
- At mount time each node writes "itself, or the nearest ancestor with a handler" into the hit table, so assigning a touch is one lookup.
- Destroying a session destroys its root nodes one by one and clears every table.

## 5. The shape of generated code

Take `Row` and `toggle` from [the example in the programming model](programming-model.md#1-a-complete-example). The compiler emits code through its function builder, not source text; the TypeScript below states the same logic, as an illustration.

```ts
// Mount: straight-line code, run once when the row is created
function __pui_Row_mount(inst: number, parent: number, anchor: number): void {
  const n = __pui_nodeBase(inst);
  const root  = __pui_create(VIEW, parent, anchor, STYLE_ROW);
  const title = __pui_create(TEXT, root, 0, STYLE_ROW_TITLE);
  const del   = __pui_create(VIEW, root, 0, STYLE_ROW_DEL);
  const label = __pui_create(TEXT, del, 0, -1);
  __pui_text(label, "Delete");
  NODES[n] = root; NODES[n + 1] = title; NODES[n + 2] = del;
  __pui_bindPress(root, H_ROW_TOGGLE, inst);
}

// Patch: item is a read-only borrow, d holds this row's dirty bits
function __pui_Row_patch(item: Todo, inst: number, d: number, removeH: number, removeC: number): void {
  const n = __pui_nodeBase(inst), q = __pui_numBase(inst);
  if (d & D_TODO_DONE) {
    const v = item.done ? STYLE_ROW_DONE : STYLE_ROW;
    if (NUMS[q] !== v) { NUMS[q] = v; __pui_style(NODES[n], v); }
  }
  if (d & D_TODO_TITLE) {
    __pui_text(NODES[n + 1], item.title);        // no string is cached; the dirty bit decides
  }
  __pui_bindPressHandler(NODES[n + 2], removeH, removeC);
}

// Transaction: unique in, unique out
function __pui_tx_toggle(t: Todo): Todo {
  return { ...t, done: !t.done };
}

// The branch of the step dispatch for this message:
//   m = { ...m, items: m.items.with(i, __pui_tx_toggle(m.items[i])) };
```

Points to note: the patch function allocates no object, creates no closure and calls no native method on `item`; `item` is only read field by field. Reading the string field `item.title` without ending in-place update depends on engine item E13. The whole cost of "toggle one row" is one queued message, one dispatch, one in-place reuse three levels deep, one dirty-row index, two bit tests and one slot comparison in that row's patch, and one host operation.

## 6. Runtime kernel

### 6.1 Modules

| Module | Responsibility |
| --- | --- |
| Queue | a ring of messages: integer arrays hold transaction number, lens, row key and index hint, argument position; number arguments and string arguments each have a parallel store. A flat-record argument is split into scalars on entry, so the queue holds no object. A string argument is managed by the collector once queued; such arguments come with user input or port deliveries, not with frames |
| Scheduler | the frame pipeline, the drain policy, the next wake-up time |
| Regions | mounting, hiding and `keepAlive` for `Show`, `Switch`, `Portal`, `Defer`, `ErrorBoundary` |
| Lists | keyed reconcile (trim common prefix and suffix, match keys, longest increasing subsequence), dirty-row buffer, row pool, index views, the window of a virtual list. Number keys are matched with open addressing over typed arrays; string keys with a map owned by the session, cleared and reused |
| Subscriptions and timers | reconcile by call-site number; sources that are ports' streams or ordinary subscribe functions; timers in a min-heap over typed arrays, which also backs `setTimeout`, `setInterval` and their `clear` functions |
| Ports | command queue, request numbers, delivery queue, starting and stopping streams |
| Input | key edges, touch to gesture, focus navigation |
| Text input and scrolling | the client of the input-method contract; inertia and overscroll |
| Checkpoint | calls the codecs to save and restore |
| Development hooks | message log, counters; present only in development builds |

The kernel is written in the host-module subset of the dialect and is compiled and tree-shaken with the application. It never holds the model: the model passes through JavaScript only while the host is calling the step or the view.

### 6.2 The frame pipeline

The host enters JavaScript at most four times per tick:

1. `pre(input)`: advance the virtual clock; detect key edges and fire key subscriptions; feed the contacts to gesture recognition and fire handlers; fire due timers; accept port deliveries. Handlers and callbacks are ordinary code and run here; the transactions they call become messages in the queue. It returns a bit set: whether a step is needed, whether a view is needed.
2. If a step is needed, the host calls the step function with the root, owned. The step drains the queue, accumulates dirty bits and puts commands in the command queue.
3. If a view is needed, the host calls the view entry with the root, borrowed. It patches the interface; if the subscription function's read set intersects the dirty bits it reconciles subscriptions; it clears the dirty bits.
4. `post()`: run the command queue; return the next tick at which the application must be woken, or "none".

**Drain policy.** The step phase handles the messages that were in the queue when the phase began; messages produced during step and view wait for the next frame. The work of a frame is therefore bounded. When the queue exceeds its configured length, `onError` is called and, by configuration, the oldest messages are dropped or the application is stopped; never silently.

**Idle.** The return values of `pre` and `post` let the host stay out of JavaScript entirely when there is no input, no timer due and no per-frame subscription.

### 6.3 First mount

The host calls `init` and makes the result the linear root, then calls the view entry once with everything dirty. A `Defer` region creates only its anchor in this frame; its content is mounted in later frames within a budget.

### 6.4 Errors and recovery

Three kinds of error, three treatments:

| Error | Treatment |
| --- | --- |
| **A transaction throws** | The model cannot be used any more (C4). A new model is decoded from the checkpoint and made the root, the numeric workspaces are restored, everything is repainted, and `onError` is called. The checkpoint is refreshed after the first mount, after every navigation, and in idle frames at a configured interval |
| **A view function throws** | The model is untouched. The nearest `ErrorBoundary` shows its `fallback`; with none, the application-level error screen is shown. `onError` is called |
| **A port implementation throws** | It becomes the error of the request's `Result`, or an error event on the stream |

**The atomic mode of development builds**: before each step the host clones the root. If a transaction throws, the rewritten copy is discarded and the original kept, so the model is exactly as before the failure and `onError` receives the transaction's name, arguments and source position. The clone costs in proportion to the model's size, so it is used only in development builds and in the test host.

This requires the engine to change what `step_linear` does on an exception from "lose the state" to something recoverable ([E2](#9-engine-work-items)).

### 6.5 Size

The kernel is part of the application image and subject to tree-shaking. Its size has a budget and is one of the [release gates](quality-and-tooling.md#8-release-gates): in an application that uses only what a counter needs, the kernel's share of the image should be far smaller than the runtime of any framework it is compared with.

## 7. The linear application protocol and the host contract

### 7.1 Protocol

When the application script is evaluated it registers one application description with the host: `init`, the step function, the view entry, `pre`, `post`, the encode and decode functions, the protocol version, the structure hash and the capabilities it needs. The host's obligations:

1. hold the model root and hand it to no JavaScript code except through the calls below;
2. enter the step function only through an owning call (the engine's `step_linear`), and the view entry and the encode function only through a borrowing call (`borrow_linear`);
3. drive each tick in the order of 6.2, at most one turn per tick;
4. drain the promise job queue at the frame boundary;
5. supply input to `pre`, implementations to ports, and the virtual clock.

The protocol has a version number. The guest on the PocketJS fork already implements an early form, `ui.__mountLinear(init, steps, views, pre, post)`; how it differs from this section is listed in [8.2](#82-gaps-between-the-guest-and-the-protocol).

### 7.2 Host operations

The kernel and generated code use a subset of PocketJS's operation table:

| Operations | Use |
| --- | --- |
| `createNode`, `destroyNode`, `insertBefore`, `removeChild` | tree structure |
| `setStyle`, `setProp` | a style id; a single property |
| `setText` / `replaceText`, `setImage` | content |
| `setFocus`, `setActive` | switch the native `focus` and `active` variants |
| `hitTest`, `hitTestBounds` | a fallback for hit queries |
| `measureText`, `wrapText` | text measurement |
| `animate`, `cancelAnim` | only for scroll physics and style transitions |
| `loadStyles` | load the style table |

**Operations proposed for PocketJS to add.** The operation table only grows, and these are additions:

| Operation | Reason |
| --- | --- |
| query a node's bounding box | sliders and drags need "the ratio within the hit node"; today an application can only hard-code a `hitRect` |
| set text from a byte buffer | lets "digits in a fixed format" reach the screen without a JavaScript string; see [section 10](#10-memory). Not needed once E3 exists |
| flush a general command buffer | one call for a frame's host operations; see 7.3 |

### 7.3 Encoding host operations

Generated code emits host operations through thin functions such as `__pui_create`, `__pui_style`, `__pui_prop` and `__pui_text`. The backend decides what they are:

| Encoding | How | Expected trade |
| --- | --- | --- |
| direct call | one host function call per operation | simplest; about 560 instructions each (C11) |
| command buffer | write the operation code and arguments into a typed array, flush with one call in `post` | one call per frame; each operation becomes a few array writes; text still needs separate handling |
| dedicated opcode | the engine adds an instruction that calls a host function by index with arguments straight from registers | lowest cost; needs an engine change |

The default is chosen by the Stage A measurement. The headless test host always supports all three, to verify that they produce the same scene.

### 7.4 Input

The input of `pre` is what PocketJS's `frame` function receives today: a 16-bit button mask, the analog stick, one packed word per touch contact (with a cancel flag), and the node each contact hit, resolved by the host at the down edge. The kernel does not need the host to recognize gestures. A host that implements the input extension may deliver semantic events directly, and the kernel then skips its own recognition.

### 7.5 Hosts

| Host | Use |
| --- | --- |
| Tree headless host | a full node tree with properties and text; strict checking of handles and anchors; for tests and developer tools |
| Flat buffer host | typed arrays, no allocation; for benchmarks and long steady-state tests |
| PocketJS simulator host | PocketJS's wasm core with scripted input; a framebuffer hash per frame |
| PocketJS desktop host | a preview in a window on the development machine, the default target of `qjsc ui dev`; one runtime per window |
| PocketJS Oxide guest | the device; exists in early form, see section 8 |

The first two are written in Rust, for `qjsc ui test` and for the benchmarks, so that the host's own cost does not enter a measurement.

### 7.6 Host conformance suite

A set of applications and input scripts run on every host and with every encoding backend, comparing the checksum of the scene tree frame by frame. A new host is accepted when it passes this suite.

## 8. PocketJS integration

Work on the PocketJS and firmware side happens on the requester's forks: branch `feat/guest-oxide-perceus` of `Eric-Song-Nop/pocketjs`, and branch `feat/oxide-perceus-ui` of `Eric-Song-Nop/m5stack-firmware`. "Today" below means those two branches as of 2026-12-07.

### 8.1 What exists

| Part | Where | Today |
| --- | --- | --- |
| Oxide guest | PocketJS `engine/guest-oxide` | runs on `quickjs-oxide-core` and accepts only precompiled bytecode. Each of 28 `ui` operations is bound as a Rust host closure that calls the UI core directly, with no C table. Pinned to engine commit `9406dfd9` |
| C interface | PocketJS `platforms/esp-idf/pocket_runtime` | create, attach, statistics (29 fields: heap, collections, Perceus reuse counters and more), fetch the error, destroy; and a device bridge, `m5.sync` and `m5.request` |
| Linear frame hooks | the same guest | `ui.__mountLinear(init, steps, views, pre, post)` and `ui.__setLinearMask(mask)`. Each frame: `pre(input)`, then an owning call of each step whose mask bit is set, then a borrowing call of each view, then `post()`, then the job queue is drained |
| The firmware's OXIDE mode | firmware `platforms/esp-idf/m5_pocket_app` | a Kconfig choice, the boot path in `app_oxide.c`, statistics logged every 5 seconds. The StopWatch and the Tab5 each have an `sdkconfig.oxide` |
| Packing | firmware `tools/pack_oxide_pkb.py` | compiles with a host `qjs` or `qjsc --ui` and writes the image into the bytecode section of the `.pkb` |
| Styles | firmware `tools/compile_oxide_styles.ts` | reads a map from class string to id, calls PocketJS's TypeScript Tailwind implementation to produce the style table, and replaces `ui:styles` in the pak. Needs Bun or Node |
| Memory settings | guest defaults | 128 KiB minimum heap, growth 0.5, compaction above 25% fragmentation; on the StopWatch the limits of JS mode are reused (a 6 MiB guest heap) |

What does not exist: any device measurement in OXIDE mode; tests; timers (the kernel provides them from the virtual clock and needs none from the host); a Perceus-UI application in the firmware repository.

### 8.2 Gaps between the guest and the protocol

| Matter | Today | Target (section 7) |
| --- | --- | --- |
| A step throws | the state has been taken; after the early return the root is empty and the application's state is lost | keep or hand back the state and go through [recovery](#64-errors-and-recovery) (E2) |
| How steps are organized | several step functions and a 64-bit mask; the two-argument form of the mask expands "window bits" into four step bits, a shape made for one application | one step function generated by the compiler; the message queue is in the kernel and the host knows nothing of the application's structure |
| Whether to step and to view | a non-zero mask means step; every view is called every frame | `pre` returns a bit set and the host decides from it |
| Idle frames | JavaScript is entered every frame | `post` returns the next wake-up tick; an idle frame runs no JavaScript |
| Input | only the first contact: buttons, touch state, contact id, coordinates, hit node | the full input of PocketJS's `frame` |
| Image check | the envelope is parsed but its engine identifier is not compared; only the image magic is checked. The engine's own decoder has a separate fingerprint check | compare the engine fingerprint before loading; refuse and report on a mismatch |
| Host calls | ordinary host closures; a call marks its arguments shared | host calls that do not mark their arguments (E3); a choice of encoding (7.3) |
| Collection | triggered automatically by heap growth | manual, in idle frames and at page changes |

All of these converge in the guest's Rust code and do not touch PocketJS's three existing framework adapters.

### 8.3 Bundle format

The current application bundle is `.pkb` (magic `PKBD`, version 1): a 64-byte header, a section table of 16-byte entries, payloads aligned to 16 bytes, an FNV checksum. Section kinds include identity, plan, JS, pak, icon, bytecode and host inputs. The bytecode section holds an envelope with an engine identifier; in OXIDE mode the envelope contains an OXBC image. The style table is in the pak section under the key `ui:styles`; textures and font atlases come from PocketJS's asset pipeline.

Writing the bundle stays with PocketJS's tools. `qjsc ui build` emits what they need: the image, `styles.json` and a manifest fragment. The style table comes from PocketJS's own Tailwind implementation, as it does today in `compile_oxide_styles.ts`.

### 8.4 Distribution and the engine fingerprint

An image belongs to one engine build (C9). The distribution side keeps each application's **source** and compiles and caches an image per engine fingerprint reported by a device. A device refuses an image whose fingerprint does not match. After a firmware upgrade the first request for an application triggers one recompilation. This part belongs to the PocketJS platform.

### 8.5 Styles, assets and bundles

Turning class names into a style table, fonts into atlases and pictures into textures, and writing the bundle, are done by PocketJS's own tools. This design leaves all of it there: `qjsc` compiles the application's code and emits the list of class names, and those tools produce everything else ([Design D11](design.md#d11-class-names-are-numbered-here-and-translated-by-pocketjs)).

### 8.6 Device ports

The StopWatch's peripherals — buzzer and audio, IMU, real-time clock, vibration, power — reach JavaScript today through the `m5.sync` and `m5.request` bridge. In v1 they become typed [ports](programming-model.md#10-effects-ports-and-commands): the bridge's implementation stays in the firmware, and the port declarations and host modules are maintained with the application.

## 9. Engine work items

These are the changes Perceus-UI needs in quickjs-oxide. Each falls on a path the [agent guide](../../AGENTS.md) names, so each runs the performance Sweep; those marked "full suite" also run the complete local verification for Perceus and `PackedStruct`.

| | Change | Solves | Verification | Needed by | Required for 1.0 |
| --- | --- | --- | --- | --- | --- |
| E5 | **Front end**: JSX parsing; the view description; per-function summaries; the link step that compiles a module graph as one unit with one type environment | [D9](design.md#d9-one-front-end-the-existing-one), C5, C9 | Test262 vector, position cases, Sweep, compile benchmarks: ordinary programs must be unaffected | Stage B | yes |
| E13 | **Reads of non-numeric fields on tree state**, carried all the way: inspect-only reads; reads used as values; navigation through union and nullable fields; borrowed strings passed directly to non-retaining calls and to concatenation, so that a replaced string is freed at once ([analysis and experiment](engine-tree-reads.md#3-the-extension)) | C14 | full suite; validator rules and the Lean proof extended in step | Stage B onward, layer by layer | yes |
| E14 | An update that changes only a top-level scalar field is planned in place when the state has children | the second half of C14: today the most common transaction copies every time | full suite | Stage B | yes |
| E1 | Declared ownership and a structured report: a function can declare "parameter 0 is a unique tree in and out" or "is a borrowed tree"; the planner reports its conclusion and its reason with source positions; a build can require the grant | the ownership check (2.8) | Sweep, compile benchmarks | Stage B | yes |
| E2 | `step_linear` keeps or hands back the state when the step function throws; an entry that clones before stepping | recovery (6.4), C4 | full suite | Stage D | yes |
| E3 | Host calls that do not retain: a host can declare that a native function keeps none of its arguments, and calling it does not mark them shared. The declaration is accepted only for a leaf operation, one that takes numbers, booleans and strings and never calls back into JavaScript. It is not offered for builtins that can re-enter, such as `JSON.stringify` and the array iteration methods | no garbage from dynamic text, C1 | full suite | Stage D | yes |
| E4 | Linear array operations: append, pop, insert, remove, swap, truncate, in place when the array is unique | C7 | full suite, and `scaling` | Stage C | yes |
| E6 | The Lean proof of the ownership lattice brought from 8 states to the 11 in code, with the step and borrow protocol of the linear root and the rules E13 adds | C13: the tree states the view borrow relies on have no machine-checked proof today | Lean check | with E13 | yes |
| E7 | Perceus and allocation counters readable through the root API and `qjs` without disturbing the fast path | the test gates for "no garbage, no fallback to copying" | Sweep | Stage C | yes |
| E9 | An instruction counter available in development builds | the frame-cost panel and budget warnings | Sweep | Stage G | yes |
| E10 | An image compatibility policy: narrow the fingerprint from "every source file of the core" to "what affects an image's meaning", or give images an explicit format version | C9 | Sweep | deferred by the requester's decision until the design is ready to ship | no |
| E15 | The loader as a trust boundary: the validator holds against images built to defeat it, and a validated image cannot stop the device — it may throw, reach its heap limit or be interrupted | [D23](design.md#d23-the-loader-is-a-trust-boundary) | full suite; fuzzing with hostile images | before any image from a third party is accepted | yes |
| E8 | A fast path or a dedicated opcode for host calls | C11; only if Stage A shows direct calls to be the bottleneck | full suite | by measurement | by measurement |
| E11 | Optional fields and more compact number storage classes for `PackedStruct` | usability and memory of model types | full suite, `memory` | after 1.0 | no |
| E12 | Running an image in place | C12 | full suite | after 1.0 | no |

Notes:

- **E13 and E14 block everything, and they are planner work.** The limit comes from the planner's caution; the validator's lattice already allows these reads. The first layer of E13 (inspect-only reads) has a trial change of about ten lines as evidence of feasibility: the tree borrow was granted, 36 collections became none, and the heap invariants held under frequent collection. The other layers and E14 have not been tried.
- **E3 and E4 set the reach of "steady state leaves no garbage".** Without E3, every formatted text handed to the host leaves a string that only a full collection frees; without E4, every list insertion or removal copies the whole array.
- **This table may be incomplete.** C14's two gaps were confirmed only while this design was reviewed and tested. [Stage A](plan.md#31-stage-a-foundations) includes a qualification survey: the examples of the [programming model](programming-model.md), written as the TypeScript equivalent of their generated code, are compiled with the current engine and every construct the planner refuses is recorded.
- **Shared islands need no engine item of their own, as far as is known.** A `Shared<T>` field is a general value slot whose content is permanently shared. The heap invariants already allow a unique parent to point at a shared child, and reading such a child as a value is the second layer of E13. The qualification survey of Stage A confirms this with a model that has a shared field, and adds an item if it does not hold.
- A new opcode must stay out of the interpreter's hot loop: the repository gates the size of `run_at`, and little room is left.

## 10. Memory

**What is promised.** The promise is made for a strict build. "Steady state leaves no garbage" means: updates that recur with frames or timers — changing number and boolean fields, text formatted from numbers, changing a field of a list row — produce no object that needs a full collection to be freed. Things that happen with user actions — typing text, adding or removing a list item, changing page, receiving the result of a request — may produce a small number of objects managed by the collector.

**When collection runs.** The collection policy is manual (8.2); the kernel triggers it in idle frames and at page changes. In tests and release gates, "no collection" means that during the input script no collection was forced by heap growth.

| Operation | Frequency | Leaves garbage | Notes |
| --- | --- | --- | --- |
| change a number or boolean field and update the interface | per frame | no | a slot is written in place; the host operation's arguments are numbers |
| text formatted from numbers changes | per frame | no (needs E3) | the temporary string is freed as soon as the non-retaining host call returns; without E3 each change leaves one string. Setting text from a byte buffer avoids the string altogether |
| change a field of a list row | per frame | no | the dirty-row buffer and the row patch work on typed arrays |
| dispatch a message, fire a timer, reconcile subscriptions | per frame | no | the queue and the subscription table are typed arrays; with number arguments no object is involved |
| change a string field of the model | with actions | the old string | freed at once if nothing else ever referred to it (E13's last layer), otherwise left to the collector |
| text input, a message with a string argument | with actions | yes | a string that enters a local slot or the queue is managed by the collector |
| append to or remove from a list | with actions | no with E4; otherwise the old array | |
| reorder a list | with actions | no | the reconcile works in typed arrays owned by the session |
| mount a page or a row | with actions | no in the JavaScript heap; the host creates nodes | slots come from a free list or from growing a store |
| emit a command, receive a request result | with actions | strings in the result | |
| read a shared island; call into a package or other code without a summary | when a path it depends on changes | whatever the function allocates | ordinary values, managed by the collector; a derived value is computed again only when dirty |
| `share` of a linear slice; `pack<T>` | with actions | one copy; for `pack`, the ordinary value it was built from | counted in the build report |
| write inside a shared island | with actions | the old objects along the changed path | an immutable update in the ordinary sense |
| checkpoint | rare | one encoded text | |

Resident memory has six parts: the decoded code (C12), the model's struct slabs, the shared islands and cached derived values (ordinary objects), the numeric workspaces, the session's slot stores, and the kernel's queues and tables. Each is visible in `MemoryReport` and appears in the memory column of the [benchmarks](quality-and-tooling.md#7-benchmarks-and-comparisons).

## 11. Safety and resource limits

- **Code.** An image passes the engine's publication validator unit by unit when loaded; an image contains no `eval`, and the runtime contains no compiler. For an image from a third party this check is the trust boundary, not a second line of defence ([Design D23](design.md#d23-the-loader-is-a-trust-boundary), E15).
- **Capabilities.** An application reaches the outside world only through what the host provides to its runtime. Capabilities are declared in the manifest, and an installation is refused if the host lacks one.
- **Memory.** The host sets the heap limit; exceeding it gives a catchable out-of-memory error, which follows the recovery path of 6.4.
- **Time.** The host's interrupt ends the current call when a frame overruns; the message queue is bounded.
- **Isolation.** One application per runtime (C10); applications share no heap.

## 12. Versions and compatibility

| Version | Governs | Rule of change |
| --- | --- | --- |
| the semantic version of the `perceus-ui` package | the public API and the dialect's rules | after 1.0, breaking changes only in a major version |
| the linear application protocol version | the calling convention between application and host | a host declares the range it supports |
| the PocketJS operation table | host operations | additions only |
| the OXBC version and the engine fingerprint | images | see 8.4 and E10 |
| the model's `schema` | an application's own state structure | the application provides `migrate` |

## 13. Replacing a running application

[Design D22](design.md#d22-an-application-can-be-replaced-under-its-state-loading-in-parts-is-kept-open) states the capability. What this layer provides for it is already in the protocol: the encode and decode functions an application registers, the structure hash, and `migrate`.

1. At a frame boundary the host calls the encode function with the root borrowed, and keeps the text and the numeric workspaces.
2. It drops the runtime and creates another with the new image.
3. It compares structure hashes. Equal: the decode function builds the model. Different: `migrate(oldVersion, data)` builds it, and without `migrate` the application starts from `init`, with a notice.
4. The first frame mounts the whole interface and reconciles subscriptions from the model.

The same four steps are hot reload in the development loop and, with the checkpoint in place of a fresh encoding, recovery after a failed transaction (6.4). Local transient state, pending timers and unfinished asynchronous work belong to the dropped runtime and are gone.

**Kept open for loading in parts.** Nothing here is built for it, but three properties are held so that it can be:

- generated code calls the kernel through a fixed table of entry points (`__pui_create`, `__pui_text`, the queue and slot accessors), which is the whole interface between the two;
- transaction numbers, handler numbers and dirty-bit domains are assigned per module and combined at the link step, not handed out from one global sequence;
- two modules share data only through slices of the model, and the engine matches struct layouts by content when an image is loaded, so two images that describe the same type agree without coordination.
