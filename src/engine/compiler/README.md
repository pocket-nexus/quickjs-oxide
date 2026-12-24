# Compiler

`compiler` is Oxide's JavaScript front end and direct register-bytecode backend.
Scripts, ES modules, `eval`, the `Function` constructor, and `qjsc` (`.oxc` and
`--rust` static images) all follow the same pipeline:

```text
source -> lexer -> parser -> HirTree (Register HIR) -> resolution -> backend -> oxide_core::CodeUnit
```

There is no legacy stack-IR representation or stack-to-HIR conversion path.
Changes to syntax, declaration/scoping rules, or early errors start in
`parser/` and `resolution.rs`; changes to Register HIR structure or on-demand
SSA live in [`hir/`](hir/mod.rs); changes to pre-lowering optimizations,
register allocation, or emitted VM bytecode live in [`backend/`](backend/mod.rs).

## Pipeline overview

- `lexer/` and `parser/`: tokenize and parse ECMAScript directly into
  `HirFunction` basic blocks (`HirBlock`, `HirInsn`, `HirTerminator`,
  `HirRegion`), using only a parser-private expression stack to connect nested
  subexpressions. Computed values are single-assignment virtual registers
  (`VReg`); writable bindings (`local`, `arg`, `capture`, `global`, `private`,
  `IterVar`, `RetVar`) retain explicit identities.
- `resolution.rs`: resolves identifiers and private names across the `HirTree`,
  installs global/function/module hoists and pseudo-binding prologues, expands
  scopes into per-local `LocalInfo`, checks QuickJS-compatible stack-depth
  limits, folds constant branches, and releases parse/resolution-only tables
  (`HirFunction::release_post_resolution_tables`) before backend lowering.
- `hir/`: defines the Register HIR types (`op.rs`, `mod.rs`), an on-demand
  dominance/SSA construction and cross-block constant propagation module
  (`ssa.rs`, currently exercised by tests and reserved for future optimizer /
  JIT / AOT passes), and a structural + SSA dominance verifier (`verify.rs`,
  invoked under `#[cfg(test)]`).
- `backend/`: lowers each `HirFunction` child-first directly into
  `oxide_core::CodeUnit` and drops each `HirFunction` immediately via
  `HirTree::take_func` once its `CodeUnit` is published.

## Backend lowering

Each function is lowered through four focused steps:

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
