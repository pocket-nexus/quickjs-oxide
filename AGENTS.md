# Agent guide

## Performance checks

Every change that reaches the engine runs the Sweep once before it is
reported as done. [Benchmarking](docs/performance/benchmarking.md) explains
the tiers and how to prepare the two binaries and the suite programs;
`python3 scripts/benchmark/bench.py` lists the tools.

### Which changes run what

**No benchmark** when every changed file is in this list:

- documentation: `*.md`, `docs/`, `apps/web/`, `LICENSES/`, `CHANGELOG.md`;
- tests and conformance data: `tests/`, `core/tests/`, `apps/cli/tests/`,
  `conformance/`, `dev-support/`, `compat/`, Rust files named `*tests.rs`,
  and `#[cfg(test)]` code;
- tooling: `scripts/` (a change to `scripts/benchmark/` runs its unit tests
  instead), `.github/`, `examples/`, `adapters/web/`.

**The Sweep** for every other change, including refactors that are expected
to change nothing:

```sh
python3 scripts/benchmark/bench.py sweep --base $BASE --candidate $CANDIDATE --output /tmp/oxide-sweep
```

It must exit 0: both [gates](docs/performance/principles.md#gates) pass and
every sample succeeds. Explain every fixed probe it lists above 1.02, and
every program whose instructions move by more than 1% in either direction.

**In addition**, by area:

| Changed | Also run |
| --- | --- |
| `src/source/`, `src/engine/compiler/` (source text, parsing, lowering, compilation) | `compile corpus`, `compile probe` for base and candidate, `compile matrix` |
| `src/engine/compiler/ui/`, `packages/perceus-ui/` (Perceus-UI compile stages and runtime kernel) | `bench.py ui sweep --gate release`, plus Perceus-UI verification layers 3–6 (semantic differential, Perceus ON/OFF differential, steady-state zero-GC linearity under `gc-stress`, and host conformance) |
| `core/src/heap/`, `core/src/value.rs`, `core/src/shape.rs`, collector or allocation paths | `memory --engine base=$BASE --engine candidate=$CANDIDATE` |
| `core/src/builtins/collection.rs`, `array.rs`, `typed_array.rs`, `string.rs`, `object.rs`, property storage | `scaling` with the cases for the changed structure |
| `regexp/` | `run` on `v8-v7-regexp` and `octane-regexp` with `--linux-counters` |
| `Cargo.toml` profile or dependencies, `Cargo.lock`, `rust-toolchain.toml` | `run` on all 37 suite programs and `memory`, base against candidate |
| the README's or the site's QuickJS figures | the Publish run; QuickJS is measured only here |
| anything, when the pull request says "faster" or "no slower" | the Claim run: A/A, A/B, `paired --gate net-gain` or `--gate noninferior` |

The command line for each is in
[Benchmarking](docs/performance/benchmarking.md).

### How to run them

- Build both sides with `bench.py build`: the base from its own worktree
  (`git worktree add --detach /tmp/oxide-base <base>`), the candidate from the
  committed change. Same toolchain, same profile.
- Measure serially. Nothing else runs during a measurement: no cargo builds or
  tests, no second benchmark, no parallel agents or background jobs.
- Retired instructions decide; time is reported beside them with its A/A
  range. Callgrind counts and instruction counts are never stated as speed.
- Fix repetitions and order before running; report a missed gate as missed.
- Write results to a new directory under `target/` or outside the repository
  and keep them out of commits.
- A failed sample is a correctness bug until shown otherwise; read its raw
  stdout/stderr in the output directory.

### What to report

The tier, the commands as run, base and candidate commits, the Sweep's
`summary.md` (and any other table or `paired` output), and one line per
explained instruction change.

## Perceus & PackedStruct verification

When reviewing changes to Perceus rules or their Lean proofs, use the
[formal audit skill](.agents/skills/perceus-formal-audit/SKILL.md) and
[claim map](tests/formal/coverage.toml) to trace affected assumptions into
Rust, including fallback and error paths. The opt-in counterexamples run
separately from the required checks below.

Perceus ownership analysis, side-RC tracking, and `PackedStruct` (`0xFFFF`)
are not gated in CI for formal proofs or exhaustive fuzzing; any agent
modifying related code **must** run the full local verification suite below
before reporting done.

### Triggering paths

Run this suite whenever any changed file touches:

- `src/engine/compiler/register/perceus.rs`, `src/engine/compiler/register/mod.rs`
  (Perceus planning, SROA, `PackedStruct` lowering, nested spread reuse);
- `core/src/bytecode/validate.rs`, `core/src/bytecode/opcode.rs`
  (ownership lattice or Perceus/Packed opcodes);
- `core/src/heap/arena.rs`, `core/src/heap/packed.rs`, `core/src/heap/gc.rs`,
  `core/src/heap/verify.rs`, `core/src/value.rs`
  (side-RC tables, eager drops, `PackedStruct` slabs/inflation, NaN-box tags);
- `core/src/vm/packed_op.rs`, `core/src/vm/interp.rs`, `core/src/vm/native.rs`,
  `core/src/vm/property.rs`, `core/src/vm/ops.rs`, `core/src/vm/jobs.rs`,
  `core/src/vm/iter.rs`, `core/src/vm/proxy.rs`, or any `saturate_value_rc` /
  `as_object()` boundary;
- `tests/formal/PerceusMemory.lean`.

### Required checks

1. **`gc-stress` with Perceus RC invariants and quarantine**:
   ```sh
   cargo test -p quickjs-oxide-core --features gc-stress
   cargo test --features gc-stress --lib compiler::register
   cargo test --features gc-stress --test embedding_api
   cargo build -p quickjs-oxide-cli --features gc-stress --bin qjs
   python3 scripts/checks/check-gc-stress.py --qjs target/debug/qjs
   ```
   `Heap::verify` under `gc-stress` must pass all Perceus RC graph invariants
   (`HeapSaturated`, `Leaf`, unique-parent tree/in-degree, exact `unique_count`)
   and quarantine-on-free checks with zero stale-index panics.

2. **Bytecode verifier soundness & deterministic adversarial fuzzing**:
   ```sh
   cargo test -p quickjs-oxide-core --features gc-stress --test bytecode
   ```
   Must pass all negative `validate.rs` rejection tests and the deterministic
   Perceus/Packed bytecode fuzzer executed under `gc-stress`.

3. **JS/TS semantic equivalence (Perceus/Packed ON vs OFF differential tests)**:
   ```sh
   cargo test --test embedding_api perceus
   ```
   Any new Perceus/Packed optimization must add regression coverage for
   observational equivalence (`===` identity, `WeakMap`/`WeakRef`, `async`/`await`
   thenables, iterators, `Proxy`, prototype accessors, exception unwinding, and
   spread evaluation order) verified against Perceus/Packed disabled.

4. **Lean 4 formal proof check (local)**:
   ```sh
   lean tests/formal/PerceusMemory.lean
   ```
   (Use `~/.elan/bin/lean` if `lean` is not on `PATH`.) Must succeed with zero
   `sorry` axioms whenever the ownership lattice, borrow rules, `validate.rs`,
   or side-RC/reuse preconditions change.

5. **Dual-object tag boundary audit**:
   Whenever `Value` tags or `PackedStruct` handling change, audit touched
   `.as_object()` call sites to ensure JS object checks use `is_any_object()` /
   `as_object_or_inflate` and never leak a cold-inflated backing `ObjectId`
   instead of the original `PackedStruct` `Value`.

## Benchmark tooling

`scripts/benchmark/bench.py` is the only entry point; each command lives in
`scripts/benchmark/oxbench/`. A new tool is a new command there with tests in
`scripts/benchmark/tests/` and a section in `scripts/benchmark/README.md`.
Run `python3 -m unittest discover -s scripts/benchmark -p 'test_*.py'` after
changing it.
