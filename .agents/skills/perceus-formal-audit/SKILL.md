---
name: perceus-formal-audit
description: Audit quickjs-oxide Perceus and PackedStruct changes for divergence between Lean claims and Rust behavior. Use for proof coverage, premise checks, ownership reviews and counterexample searches, including Lean 与实现一致性审计.
---

# Perceus formal audit

Work from the quickjs-oxide repository root. In an audit, keep the implementation
and theorems unchanged. Put logs and new experiments in a fresh directory under
`target/` or a temporary checkout. Follow the user's scope for any subsequent fixes.

## Choose the claims

Record the revision, local changes, requested diff and features. Read
`tests/formal/coverage.toml` and run `python3 scripts/checks/audit-perceus.py`
to locate declarations. The map is a starting index. Search both directions
for new opcodes, changed callers, fallbacks and invariants missing from the
map. Report stale anchors and unmapped behavior. For a focused diff, follow
the affected claims through unchanged code as well.

## Try to break each claim

1. Read the Lean statement and its definitions in `tests/formal/PerceusMemory.lean`.
   Write down the actual conclusion and every relevant premise. Check for
   unused state, reflexive conclusions, postconditions assumed as inputs,
   or a weaker invariant than the Rust checker enforces. Distinguish the
   three-, eight- and eleven-state models when tracing calls and borrows.
2. Follow the Rust operation from the producer through validation and VM dispatch
   to its heap or host effects. Identify where each premise becomes true and
   what could invalidate it before use. Check normal, shared, exceptional and
   fallback paths separately. Include aliasing across slots, registers and roots.
3. Compare observable results independently of memory safety. For fused
   expressions, preserve getter, iterator, argument and throw order. An ON/OFF
   comparison can miss a shared lowering mistake. Use a direct expected trace
   or an independent reference and confirm the optimization was exercised.
4. Construct the smallest falsifier and a nearby positive control. Prefer a Lean
   witness for an invalid state admitted by a model, a real public API reproducer
   for runtime behavior, and exhaustive comparison for a small finite rule.
   A model witness alone establishes no reachability in Rust. If blocked,
   record the missing evidence and keep the claim open.

## Reproduce evidence

Use Python 3.11+, the repository Rust toolchain and Lean 4 (tested with 4.36.0).
The optional probes use a temporary directory. Cargo probes need cached dependencies.

- `python3 scripts/checks/audit-perceus.py --join` compares state encodings and
  the two tree-borrow modes against the actual private Rust join function.
- `python3 scripts/checks/audit-perceus.py --witnesses` checks model counterexamples.
  Successful elaboration means Lean admits the witness. Investigate failures
  before concluding a property was strengthened.
- `python3 scripts/checks/audit-perceus.py --runtime` runs opt-in behavioral
  checks. Add `--gc-stress` for the stress build. Read failing assertions and
  separate compile or infrastructure failures from observed behavior.

Keep the commands independent when one fails. For other claims, add targeted
experiments in scratch space and use `#print axioms` on the relevant theorems.
Do not infer end-to-end correctness from probe counts or proof compilation.

## Report

Lead with reproducible behavior and its impact. For each obligation give its id,
Lean and Rust locations, premise or missing observation, evidence, and limits.
Distinguish a reproduced runtime deviation, a model gap, an unverified premise,
and agreement within a specified domain. Include commands, exit status, minimal
inputs, expected and observed results, positive controls, and skipped areas.
Keep possible repairs separate from verified findings.
