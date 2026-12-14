# Prototype audit

**This page is background.** v1 is written from scratch and does not aim at compatibility or parity with the prototype; the requester's own assessment is that the prototype is of poor quality and should not be leaned on. The audit is kept because the problems it records explain where several decisions in [Design](design.md) come from.

It records a read-only audit, made on 2026-12-07, of the prototype branch `origin/feat/perceus-ui-framework` (commit `adb7fa0e`). The prototype's code is not on this branch, so paths below refer to that branch and are given in code font without links. The code was read, not built or run; an item marked "inferred" follows from the structure of the code, not from running it.

## 1. What the prototype consists of

| Part | Path | Role |
| --- | --- | --- |
| UI compiler | `src/engine/compiler/ui/` | rewrites several `.ts` and `.tsx` modules into one piece of TypeScript text and hands it to the engine's compiler |
| Runtime package | `packages/perceus-ui/src/` | transaction queue, slot caches, `<Show>` and `<For>` regions, subscription manager, host adapters |
| Tests and benchmark | `packages/perceus-ui/tests/`, `examples/perceus_ui_bench.rs` | ten groups of runtime tests, a 3,000-frame benchmark, a Perceus on/off ablation |
| Examples | `packages/perceus-ui/examples/` | five tutorials, a 12-page StopWatch application, a 15-window Tab5 application |

## 2. What it did not establish

| Claim | What is actually there |
| --- | --- |
| How much faster than Solid or React | No timing or instruction count is recorded anywhere. The benchmark prints and saves nothing; its control is a hand-written signal kernel in the style of Solid, not Solid, and there is no React or Preact control |
| Behaviour on a device | No device measurement in OXIDE mode exists. The firmware's JS mode uses QuickJS-NG and the recommended AOT mode has no JavaScript engine; the quickjs-oxide guest and the OXIDE mode are on the requester's fork branches, with no numbers recorded |
| That the tutorials' state is updated in place | Not verified, and probably false (inferred, not run). The planner accepts only number and boolean reads on a struct with children, and the to-do tutorial reads the string field `filter` in its view. The only applications asserted to run without collection are the two device examples, whose models are mostly numeric |
| That Tailwind is interpreted at compile time | It is not. A class string is whitespace-normalized and mapped to an integer; the meaning is left to the host. `"a b"` and `"b a"` get different ids, and an unknown class name is not an error |
| That views track dependencies per model path | They do not. There are two mechanisms: skipping the whole subtree of a component whose single parameter is a slice, and memoizing a template string with one or two scalar interpolations. Every other expression is re-evaluated on every patch |

## 3. The one finding that matters

The two largest examples are the test of whether the architecture holds, and neither kept to a single source of truth.

- **The StopWatch application's** model has nine fields. Almost all page state is module-level `let`; pages are components with no props. Event handlers are ordinary closures that change globals and then call an invalidate function (23 times in one file), which travels through a subscription into a transaction that only increments a `tick` counter, to force a repaint. Model values are mirrored back into globals **from inside the view function**. A hardware call (the boot sound) is written directly in a reducer. Navigation is a hand-written hook function and a `switch`.
- **The Tab5 application's** state module has 63 module-level `let`s, the same invalidate port, and a `<For>` that iterates a module global. It contains an explicit workaround comment: a typed-array snapshot of scalars, to avoid storing an array of structs in a global and marking it shared.

In the StopWatch application the prototype's own state primitives (`$tx`, `$focus`, `useTransient`, `<Slot>`) are not used once.

The authors met four needs the API had no answer for, and went around the architecture:

1. **presentation state that is local to a component and short-lived** (expanded, pressed, scroll offset, animation phase);
2. **high-frequency numeric workspaces** (FFT, fluid particles, a waveform ring) — the typed-array workaround above is the forerunner of v1's numeric workspace;
3. **device commands and peripheral events** (hardware calls, sensor streams);
4. **entering and leaving a page** (routing).

v1's [kinds of state](design.md#6-kinds-of-state), ports and navigation answer these four directly. *(Note: the initial draft required zero module-level mutable state; the 2026-12-09 revision in [D20](design.md#d20-nothing-is-asked-of-an-application-for-the-sake-of-determinism) relaxed that rule so untracked caches and hardware bridges such as `pak_bridge.ts` may live in ordinary `.ts` modules, while all UI-driving state still lives in `Model`, `local`, or `buffer`.)*

## 4. Other structural problems

**Analysis on text.** The compiler works on token streams and byte scans, because the engine's front end produces no tree. Renaming, capture analysis and the extraction of local names ignore scope; statements are split by a home-made heuristic; framework constructs are found by matching bytes. Only a top-level `function` with `return <` at brace depth 0 is a component. Injected names share scope with user code. All modules are concatenated into one global script, so top-level names can collide. There are no source maps.

**Unsafe forms accepted silently.** A statement in a draft body that the rewriter does not recognize (`switch`, `try`, `for…of`, an indexed assignment, an aliased assignment, `sort`, `delete`) is left as written, mutates the live state and is **not counted as dirty**. A transaction that cannot be routed is dropped without a diagnostic. View purity is not checked. Dirty bits are allocated per field **name** across the whole bundle, modulo 62.

**The runtime breaks its own linearity.** On the generic path the mount function keeps the model in a closure variable and hands it out; the history helper keeps old states and relies on sharing to force copy-on-write. Dependencies are compared by identity, which can miss a change once the model is updated in place (inferred).

**Allocation in steady state.** A bound transaction in a subscription or a prop creates a new closure on every reconcile; a concatenated subscription key allocates a string each time; a gesture event is cloned on every move; the array helpers copy the whole array.

**Hard limits.** Three arguments per transaction; integer keys only; 62 dirty bits; a drain loop that gives up silently after 16 rounds; 256 states for conditional classes.

## 5. What v1 takes from it

Nothing of the prototype's code, API, example applications or benchmark is carried over. Two things are:

**Ideas it tried that v1 keeps:**

- the host holds the model alone, the compiler generates the update function, and the runtime only queues;
- an interface update is "evaluate, compare with a cached scalar, call the host only if different", with no node tree in the JavaScript heap;
- subscriptions are managed by "declare again at every reconcile; whatever is not declared is cancelled";
- a keyed list uses a longest increasing subsequence for the fewest moves, and row nodes can be pooled.

**Problems it exposed that v1 must solve head on:**

- analysis must be done on the engine's own resolved code, not on text (section 4);
- accepting unsafe forms silently amounts to having no guarantee (section 4);
- with only one kind of state, real applications escape the model (section 3);
- without recorded measurements, performance cannot be discussed (section 2).
