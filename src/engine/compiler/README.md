# Compiler

`compiler` is Oxide's JavaScript front end and direct register-bytecode backend.
Scripts, ES modules, `eval`, the `Function` constructor, and `qjsc` (`.oxc` and
`--rust` static images) all follow the same pipeline:

```text
source -> lexer -> Pass 1 outline & capture summary (zero HIR blocks)
       -> Pass 2 now or on first entry -> HIR -> resolution -> backend -> oxide_core::CodeUnit
```

There is no legacy stack-IR representation or stack-to-HIR conversion path.
Changes to syntax, declaration/scoping rules, or early errors start in
`parser/` and `resolution.rs`; changes to Register HIR structure, outlines, or
on-demand SSA live in [`hir/`](hir/mod.rs); changes to pre-lowering
optimizations, register allocation, or emitted VM bytecode live in
[`backend/`](backend/mod.rs).

## Pipeline overview

- `lexer/` and `parser/` (Pass 1, `ParseMode::Summary`): tokenize and parse the
  entire ECMAScript source once to validate syntax and early errors in QuickJS
  order, build scopes, bindings, module tables, and compact per-function
  [`FunctionOutline`](hir/outline.rs) checkpoints without retaining `HirBlock`,
  `HirInsn`, `arg_pool`, `HirRegion`, cold tables, or literal constants.
- `resolution.rs` (cross-function summary pass): seeds global/module
  declarations, resolves module exports, and runs child-first capture,
  pseudo-binding, and private-name resolution over compact `SummaryRef`s, then
  immediately releases `summary_refs`.
- `parser/` + `resolution.rs` + `backend/` (Pass 2, `ParseMode::SingleFunction`):
  walks functions child-first, materializing ONLY one full `HirFunction` at a
  time by seeking to its `LexerCheckpoint` and skipping direct children in O(1),
  resolving its identifiers/hoists/scopes, folding constant branches, checking
  QuickJS-compatible stack-depth limits (`MAX_BYTECODE_STACK`, including outer
  live values held across nested expressions), verifying HIR under
  `#[cfg(test)]`, lowering directly to `oxide_core::CodeUnit`, and immediately
  dropping that `HirFunction` before moving to the next function. Peak
  simultaneous live full `HirFunction`s is 1 for all ordinary functions
  (independent of sibling count).
- `hir/`: defines the Register HIR types (`op.rs`, `mod.rs`), streaming
  outlines and lifecycle tracking (`outline.rs`), budgeted conditional constant
  propagation over SSA values and uncaptured locals ([`ssa.rs`](hir/ssa.rs)), and
  a structural + SSA dominance verifier (`verify.rs`, invoked under
  `#[cfg(test)]`).

## Deferred source functions

Runtime source compilation uses the same grammar in both passes. As in
[V8's lazy parser](https://v8.dev/blog/preparser), the first pass visits
unused bodies and records bindings and captures before any code runs.
Pass 2 starts at the original function checkpoint, restores the lexical
context and skips each direct child using its resume checkpoint. The parent
still needs a child header with its name, length, source range, location,
function kind and exact capture locations. A wide parent computes its
register and spill layout before creating the header.

The entry script, eval or module runs through both passes immediately.
Ordinary functions, methods and arrows with a source range and resume
checkpoint can defer, including async and generator forms. A body spanning
32,767 or more bytes stays eager for the reachable stack-limit check, as
do class constructors and synthetic initializers. Their ordinary children
may still defer. The entire source stays eager in these cases.

- The embedder turned off deferral with `Runtime::set_lazy_parsing(false)`,
  selected stripped debug or source information, or used a heap cap or
  compact growth. Previously created closures retain their policy.
- A `with` statement requires the backend's early error. The engine's
  existing direct eval deviation still applies (TARGET-DIRECT-EVAL-001).
- The source exceeds 8 MiB or 32,768 functions including the root, or
  candidate ranges cover less than one eighth of an input over 64 KiB.
  A script under 512 bytes with just one anonymous function also stays eager.
- Disassembly, source inspection for Test262 and offline image generation
  require complete trees. The image encoder rejects an unresolved header.
  The runtime-only CLI has no parser dependency.

`lazy_parse::materialize` borrows the resolved tree, function ID, carrier,
child checkpoints and captured locals and returns a single boxed HIR
function. A shared source unit owns the carrier, the coordinate index,
interned names, module bindings and lexical skeletons. A failed attempt
may consume optional lookup hints. The existing uncached resolver can
retry because the checkpoints, names and ancestor scopes remain available.
Only after the final fallible step may `on_commit` release the outline
and any scopes without outstanding children. Calling a sibling or returning
through a host callback happens outside the mutable tree borrow.

On this branch the standalone adapter publishes these trees in the
GC-managed code store. The first call stages a complete function using
`Compiler::instantiate`. Successful staging leaves only an infallible swap
of the unit, constants and child tables under the original bytecode ID.
All instances then share the result, keeping their own captured cells.
On failure the callback is restored before the exception escapes.
Ordinary static call plans do not apply to this dynamic store.

One escaping unused function can hold the entire input and remaining
outline arena until it is called or collected. This host allocation is
outside the engine heap budget. Debug copies for `toString` are separate.
See [compile lazy](../../../scripts/benchmark/README.md#compile-lazy) for
the phase counters and the single-survivor experiment.

## Backend lowering

After the compatibility stack check, multi-block functions can reuse the
backend's reachable order for conditional propagation. Admission requires a
read of a non-escaping local with a lexical initializer or only literal
stores. Modules, direct eval chains, mapped arguments, non-simple parameters,
suspension, protected regions and already allocated parents bypass the pass.
Incoming local rows distinguish possibly uninitialized bindings from unknown
initialized values. The solver meets executable edges, including back edges,
and revisits all reachable users after changes. Only a fixed point permits
rewriting primitive operations, branches and redundant TDZ checks. Before
pruning, inherited source markers are pinned in the original emission order.
Branches whose comparison could restore a different source marker during
fusion also bypass the pass. The eval ancestry flag travels with the
streaming traversal even when resolution falls back to an empty cache.

The default limits are 64 blocks, 32 locals, 512 virtual registers, 768
operations, 2,048 lattice cells and 8,192 work units per function. Work covers
admission, cell initialization, per-round block visits, operation visits,
local copies, edge and parameter merges, and room for committing the result.
A miss leaves HIR intact. The single temporary allocation is released before
register planning. Tests can use `ssa::control::without` to run the same
streaming path with propagation disabled.

Each function then goes through four lowering steps.

1. `LoweringPlan` ([`backend/opt.rs`](backend/opt.rs)): fused single-pass def
   and use analysis producing use counts, cross-block flags, deferred pure
   constants and uncaptured local/argument reads, static object literals
   (`NewObjectLit`/`InitField`/`FinishObjectLit`), `ConcatN` chains, dead
   `ToNumeric` bypass before `Inc`/`Dec`, fused compare/nullish branches,
   direct-to-local retargeting, and `IncGetElem` hints.
2. Register allocation and frame layout ([`backend/alloc.rs`](backend/alloc.rs)):
   per-variable backward worklist liveness over CSR predecessor lists for
   cross-block `VReg`s, linear-scan allocation with an O(1) `u64` free-slot
   bitmask, and a 3-tier frame layout respecting `oxide_core`'s 256-register
   overlapping call window (unspilled window, spilled locals with unspilled
   temps, or full spill scope with dedicated scratch registers; `register-stress`
   forces the spilled path for corpus coverage).
3. Cell placement ([`backend/defer_cell.rs`](backend/defer_cell.rs)) and dead
   close elision ([`backend/dead_close.rs`](backend/dead_close.rs)): defers
   `NewCellEmpty` to `NewCell` at `InitLocal` when safe, and replaces dead
   `CloseLocal` with `LoadUndefined` when no later edge can observe the cell.
4. Direct emission ([`backend/mod.rs`](backend/mod.rs)): emits `CodeBuilder`
   instructions, patches jumps with back-edge loop inversion, builds exception
   handler tables and source positions, publishes the `CodeUnit` via
   `CodeStore::publish` (which validates it and computes `CallPlan`), and
   instantiates function objects.

The backend also checks the surface the core runs: a `with` statement is an
early `SyntaxError`, and a direct `eval` runs as indirect `eval` (deviation
ledger, `TARGET-*`). Existing `.oxc` and static images remain compatible.

See [workspace architecture](../../../docs/architecture.md) and
[semantic IR design](../../../docs/semantic-ir.zh-CN.md) for the broader
architecture.

## Front-end contracts

Optimizations preserve exact source bytes, UTF-16 strings, token spans, ASI
and `line_terminator_before`, the lexical goal/context, escaped identifiers
and private-name identity. Name interning does not decide scoping or
shadowing. Lookahead caches preserve each probe's swallow-or-propagate error
policy and never turn a speculative failure into a committed error; cache
identity includes source, offset, goal and context and is never reused across
lexical contexts. Rescans keep the observed line breaks and token starts,
template continuations are never rescanned with the division goal, and
lookahead does not mutate committed state early.

Template cooked/raw values, tagged/untagged invalid-escape behavior and the
first error position are preserved. Escaped identifiers are checked by their
decoded names; private-name identity and length limits that include `#` are
preserved. Lazy text handling still reports malformed bytes and length errors
at scan time. Diagnostic phase, message text, position, first error and
evaluation order follow the existing contracts and oracle.

`stack_guard` bounds parser recursion. Each recursive grammar edge enters
through `parse_recursion` (or `enter_recursion`/`leave_recursion` for headed
statements) and charges a weight calibrated to QuickJS's nesting depths;
every committed token advance also checks the native stack against the
thread's floor. Both report a catchable `SyntaxError: stack overflow`. A new
recursive production enters through `parse_recursion` with the closest frame.
