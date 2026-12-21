# Compiling local ownership in Oxide

This is an opt-in experiment in Perceus-style reference counting. The basic
unit of work is the change in the **number of distinct owning locations of
one fresh object**. For a straight-line lifetime every such change is
known at compile time. A count that goes `1 -> 2 -> 1 -> 0` needs just one
consuming action in the VM, with no registration work at allocation and no
counter updates on copies or overwrites.

Keep the original tracing collector for all unproved lifetimes. An
optimization can always be declined at compile time without changing any JS
operation. The only new runtime semantic operation is `Opcode::DropLocal`.

## Alternatives

| Design | Unrelated allocations | Shared local | Last owner | Main cost or limit |
| --- | --- | --- | --- | --- |
| Maintain counts on stores across arbitrary code | Check destinations or maintain tags | Execute increments and decrements | Dynamic zero test | Extra state and work on uninteresting stores. Needed only when multiplicity is genuinely dynamic. |
| Mark a region and run a counting sub-interpreter | Inspect each allocation | Decode and execute each step with a counter | Scan roots before release | Duplicate register semantics and runtime work proportional to the prefix (`#244`–`#247`). |
| **Emit verified ownership actions (`#249`)** | Ordinary allocation | Cancel balanced changes on final registers; fold safe Move/Borrow copies | One `DropLocal` right after last read | Requires a publication validator and code space for explicit drops. |

Allocation elision (virtual identity / scalar replacement) is intentionally
out of scope here so that materialized release costs stay measurable and
allocation-failure / collection points remain unchanged.

## Where facts belong

The [existing lowering](architecture.md#compilation) resolves bindings,
models the operand stack, materializes aliases before an overwrite, and
chooses real registers. Use that work directly instead of duplicating a
separate stack-bytecode value-flow pass.

1. **Source eligibility.** The lowering excludes captured or spilled
   bindings, handlers, `eval`, `arguments`, generators, and async functions.
   No optimization infers privacy from a name or debug location.
2. **Single-source register effects.** `core/src/bytecode/local_rc.rs`
   defines one closed effect table (`effect`) and ownership transition
   (`Fresh::advance`) shared by both the compiler and the publication
   validator. Missing effects decline the proof. JS semantics stay in the
   ordinary VM.
3. **Ownership (P1).** A successful `NewObject` creates one identity with
   exact physical holders. Reads observe the state before destination
   writes. Copying a holder to a nonholder adds one; overwriting a holder
   removes one; self-copy is neutral. Strict equality observes without
   retaining. A failed `CheckInit` never reaches a later release.
4. **Move, Borrow, and last read (P2).** Compute backward register liveness
   per allocation region (from `Return` backwards across disjoint
   allocations):
   - **Move**: fold a contiguous `NewObject [+ DefineField] + Mov*` prefix
     when each source dies at the copy and the target was not read by
     `DefineField`.
   - **Borrow**: in one forward pass, track short-lived aliases of the sole
     `owner` separately from `real_owners` (preventing register reuse from
     being mistaken for a redundant alias copy). Stage read redirects and
     commit them only for copies confirmed dead before `owner` is
     overwritten (or at region end). Leave all remaining shared lifetimes to
     P1.
   - **Last-read release**: emit `DropLocal` immediately after the last
     instruction that keeps any physical holder live (instead of waiting for
     the next allocation or `Return`). Fold an immediately following dead,
     non-throwing constant overwrite of the sole holder into `DropLocal`,
     while always preserving live overwrites (`a = null; return a === null`)
     and potentially throwing operations (`CheckInit`, `DefineField`,
     `GetField`). Never drop before or corrupt a read-write same-slot
     operation (`a = (a === null)`).
   - **Rollback**: if copy folding loses a valid release (e.g. turning
     `a = a.n` into a same-slot `GetField`) or exceeds the insertion budget,
     restore the original region slice and fall back to the unrewritten P1
     release plan (or leave the unit untouched if over budget). Remap source
     positions via `orig_to_new` before updating `unit.code`.
5. **Admission.** `validate` runs `local_rc::verify` once at publication for
   any unit containing `DropLocal`, covering hand-built, transient, decoded,
   and read-only static code. Only the validator authorizes freeing storage.
6. **Execution.** `DropLocal` clears its register. In `Release` it also
   returns the private object record and value slots to the free lists.
   Shared shapes, atoms, prototypes, and outgoing references remain the
   collector's responsibility.

### What is proved once

The validator establishes a single entry, a reachable fresh ordinary
allocation, and an unbroken non-publishing prefix up to the unique last
holder. No branch into a drop, handler, alternate resume point, argument
alias, cell, spill, or callback may enter the proof. A forged stream trying
to drop a parameter, an alias still in use, a published object, a premature
slot before an alias is cleared, or a previously dropped object fails
admission with `ValidateErrorKind::Ownership`.

The induction starts **after** `NewObject` succeeds. Each admitted operation
can create an alias only through its modeled register write. With no
publication, the set of physical holders is the complete root set for this
object, and `DropLocal` takes its cardinality from one to zero. If an
earlier instruction throws, normal unwinding owns the live registers and the
drop never executes.

### Local fields and multi-field initialization (P3)

A fresh ordinary allocation starts at either `NewObject` (any slot capacity)
or `NewObjectLit` (`1 <= imm <= 16`).

- **`NewObjectLit` initialization state:** until `FinishObjectLit` completes,
  the literal may have a pre-filled cached shape whose slots are still empty.
  No read, alias, overwrite, or `DropLocal` of the object is admitted while
  pending; only strictly ordered (`slot == next_slot`), distinct
  `KeyKind::String` `InitField`s that do not store an owner into the object,
  plus non-owner value evaluation, may run before the matching
  `FinishObjectLit`.
- **Own data fields (`FieldSet`):** `Fresh` tracks a fixed-capacity
  (`MAX_TRACKED_FIELDS = 16`) under-approximation of proven own writable,
  enumerable, configurable string data properties (`PropertyFlags::DEFAULT`)
  created by `InitField` or `DefineField` (rejecting self-storage and index
  keys; duplicate `DefineField` is idempotent, and keys past 16 stay
  untracked).
- **Property reads and writes:**
  - `GetField` on an owner is admitted only for a key in `FieldSet` (hits the
    own data slot directly; cannot walk `Object.prototype` or return the
    object itself).
  - `SetField` rejects storing any owner into any receiver (no self-storage
    or heap escape). On an owner receiver it is admitted only for a key in
    `FieldSet` (writes the own writable data slot directly; never consults
    `Object.prototype` setters or read-only inherited properties).
  - `GetField` and `SetField` on non-owner receivers (with non-owner values)
    are admitted because an unescaped private object in an eligible unit
    cannot be observed or returned by external getters/setters (no `eval`,
    mapped `arguments`, captures, spills, or handlers; `Function.prototype`
    `caller`/`arguments` never expose frame registers).
  - `LoadConst` is admitted as a pure constant load.
  - Missing-key `GetField`/`SetField` on an owner, `DeleteField`, index keys,
    computed keys (`*Elem`), accessors, `SetProto`, and `CopyData` decline
    the proof and hand the object back to GC.
- **Rewrites and publication checks:** P2 `Move` retargets `NewObject` /
  `NewObjectLit` initialization prefixes (`DefineField*` / `InitField*` +
  `FinishObjectLit`) only when the destination register is neither read nor
  written inside the prefix; P2 `Borrow` redirects `SetField` receivers;
  emission remaps every `FinishObjectLit.imm` via `orig_to_new`. At
  publication, `local_rc::verify` additionally enforces with two stack
  256-bit bitsets (0 heap allocation) that all non-`FIELD_NO_SITE` field IC
  sites (`NewObjectLit`, `GetField`, `SetField`) are unique and each cached
  `NewObjectLit` site is closed by at most one `FinishObjectLit`, preventing
  forged IC-shape poisoning across cold/warm runs.

### Forward-only control flow, joins, and per-path drops (P4)

P4 extends the same single-pass `local_rc` proof and compiler pass to
forward-only acyclic CFGs (`target > pc` for every jump; loops and back-edges
stay on tracing GC). Straight-line units take the zero-allocation fast path
with no extra scan.

- **Admitted branches:**
  - Pure non-coercing branches (`Jmp`, `JTrue`, `JFalse`, `JUndefinedOrNull`,
    `JStrictEq`/`JStrictNeq`, `JStrictEqI`/`JStrictNeqI`) may read owners
    (`ToBoolean` and strict equality never invoke JS).
  - Coercing compare-jumps (`JLt`..`JNeq` and `*I` variants) are admitted
    only when no operand is an owner (protecting `valueOf` / `toString` /
    `Symbol.toPrimitive`).
  - `Return`, `ReturnUndefined`, and `Throw` may terminate any arm; backward
    jumps (`target <= pc`), `Gosub`/`Ret`, and `ForInNext` decline the unit.
- **Exact join rule (`Fresh::join`):** at a merge target `J`, every CFG
  predecessor must arrive from the same `alloc_pc` with completed literal
  initialization (`lit.is_none()`) and identical physical `owners`; proven own
  fields intersect (`fields1 ∩ fields2`). Otherwise the join drops to `None`
  (allowing later allocations after `J` to start fresh while preventing any
  drop across the mismatch, including jumps bypassing initialization).
- **Dead-alias alignment & per-path drops (strictly forward layout):**
  - Backward liveness runs in one reverse pass over the DAG, including branch
    condition reads (`Effect::demand`).
  - At a join `J`, if every predecessor has the same non-empty live-owner
    subset `kept = owners ∩ live_in[J]`, the compiler clears only genuinely
    dead aliases (`owners \ kept`) on the incoming edge(s). Live aliases are
    never cleared; unused alignment clears with no downstream `DropLocal` are
    pruned.
  - Interior last reads emit `DropLocal` right after the last read (never
    folding a `Replace` across a jump target). When an object dies on only one
    arm of a branch (including critical edges and one-side escape), drops are
    placed strictly forward immediately before the target: fallthrough edges
    emit before `orig_to_new[target]`; jump-edge stubs emit right before
    `target` with a forward skip `Jmp target` after fallthrough predecessors
    and forward bridge `Jmp target` between multiple stubs, keeping every jump
    strictly forward (`jump_pc < stub_pc < target`).
  - Any allocation whose edits would exceed the insertion budget, `MAX_CODE`
    (`4,096`), or `MAX_TARGETS` (`64` distinct forward jump targets) rolls
    back cleanly as a whole; `optimize` also enforces a hard post-emission
    `MAX_CODE`/`MAX_TARGETS` guard before mutating `unit.code`.

## Complexity and scratch bounds

Only eligible units with `N <= 4,096` instructions, at most `MAX_TARGETS = 64`
distinct forward jump targets, and at least one `NewObject` or `NewObjectLit`
enter `ownership::optimize`. All scratch storage uses `try_reserve` /
`try_reserve_exact` (OOM safely skips optimization) and is freed before
returning; runtime retained memory growth is **0 bytes**.

- **Time:**
  - **Publication verification (`local_rc::verify`):** strictly **O(N)** in
    one forward pass (because `target > pc`, topological order equals PC
    order — no worklist or fixpoint loop). Straight-line units allocate
    **0 bytes** on the heap; branching units lazily allocate a descending-PC
    `TargetTable` capped at `64 × 112 B = 7,168 B` (`7.0 KiB`, freed on
    return).
  - **Compiler (`ownership::optimize`):** single reverse scan (collecting
    allocations, forward targets, and predecessor counts inline), one reverse
    DAG liveness pass, disjoint block-local `fold_copies`, `plan_alloc`
    (jumping straight to the earliest pending arrival target whenever
    `active` is `None`, so consecutive allocations never rescan the
    intervening suffix and every basic block body is walked at most once
    across all allocations), and one forward emission + remap pass.
- **Conservative worst-case temporary memory upper bounds (calculated from
  pinned element sizes and actual `Vec` capacities at `N = 4,096`,
  `MAX_TARGETS = 64`, `MAX_INSERTIONS = 64`, `MAX_ARRIVALS = 256`,
  `MAX_ALLOC_EDITS = 256`; not runtime RSS measurements):**
  - Committed equal-length `Replace`s write `DropLocal` directly into `work`
    (no second rollback path), so `planned.edits` stores only length-changing
    `Before`/`JumpStub` records (`<= 64 × 48 B = 3,072 B`).
  - **Peak 1 inside `plan`** (conservative independent sum of every live
    scratch buffer at worst-case capacity):
    - Fixed exact buffers: `work` (`4,096 × 8 B = 32,768 B`), `deleted`
      (`4,096 × 1 B = 4,096 B`), `live_after` (`4,096 × 32 B = 131,072 B`),
      stack `borrow_pc` + `existing_stubs` (`576 B`).
    - Dynamic buffers (`try_reserve(1)` power-of-two caps): `starts`
      (`4,096 × 2 B = 8,192 B`), `redirects` (`8,192 × 6 B = 49,152 B`),
      `edits` (`64 × 48 B = 3,072 B`), `initial_edits` + `folded_edits`
      (`2 × 256 × 48 B = 24,576 B` branching; `2 × 4 × 48 B = 384 B`
      straight-line).
    - Branching-only buffers (`0 B` straight-line): `targets`
      (`64 × 6 B = 384 B`), `target_live_in` (`64 × 32 B = 2,048 B` exact),
      `arrivals` (`256 × 128 B = 32,768 B`).
    - **Conservative Peak 1 upper bound:** **`288,704 B` (`281.9 KiB`)**
      branching / **`229,120 B` (`223.8 KiB`)** straight-line.
  - **Peak 2 during emission + remap** (after `starts`, `targets`,
    `live_after`, `target_live_in`, `redirects`, `arrivals`, `initial_edits`,
    and `folded_edits` drop):
    - `work` (`32,768 B`) + `deleted` (`4,096 B`) + `edits` (`<= 3,072 B`) +
      `out` (`<= 4,160 × 8 B = 33,280 B` exact) + `orig_to_new`
      (`<= 4,097 × 4 B = 16,388 B` exact) + branching-only `stub_targets`
      (`<= 64 × 8 B = 512 B`), `orig_jumps` (`<= 4,096 × 8 B = 32,768 B`),
      `final_targets` (`<= 64 × 2 B = 128 B`).
    - **Conservative Peak 2 upper bound:** **`123,012 B` (`120.1 KiB`)**
      branching / **`89,604 B` (`87.5 KiB`)** straight-line.

## P1/P2 verification evidence and current limits

- **Independent `1 -> 2 -> 1 -> 0` proof:** `p1_overlapping_sharing_has_independent_1_2_1_0_structure_and_drops_after_last_read`
  checks raw emitted opcodes and registers without calling `Fresh`/`effect()`,
  verifies premature `DropLocal` rejection at publication, and
  `p1_1_2_1_0_retires_heap_record_before_gc` checks `memory_report().objects.live`
  under manual GC comparing `Shadow` vs `Release`.
- **P2 Move, Borrow, and counterexamples:** unit and end-to-end tests cover
  producer-retarget Move, single-owner and chained Borrow, register reuse
  (`b = a; t1 = a === b; b = a; a = null; t2 = b === a`), borrow source
  clobber, dead vs live overwrites, read-write same-slot guards
  (`a = (a === null)`, `a = a.n`, `a = b.n`), cross-allocation register
  reuse, budget-overflow rollback, inherited getters, throwing TDZ line
  preservation, `static-code` read-only images, `gc-stress`, and
  `register-stress`.
- **Differential check against unmodified `main` (`d0bd0da8`):** 280
  fixed-seed (`seed=20261221`) programs covering repeated overwrites,
  chained borrows, cross-allocations, returning old aliases, same-slot ops,
  throwing TDZ positions, inherited getters, and random straight-line
  sequences matched `main` 280/280 across `Off`, `Shadow`, and `Release`
  (209/280 cases hit, 309 drops, 309 retired, 0 mismatches).

### Remaining boundaries (after P4)

- Acyclic forward-only control flow (`target > pc`, `<= 64` distinct forward
  jump targets); loops/back-edges, handlers, captures, and spills stay on GC.
- One active `NewObject`/`NewObjectLit` proof along any path; joins require
  matching `alloc_pc` and exact live-owner equality (different allocations or
  live-alias mismatches drop to GC).
- Up to 16 tracked own string data keys per object (`FieldSet`); missing-key
  `GetField`/`SetField`, `DeleteField`, index/computed keys, accessors,
  `SetProto`, `CopyData`, and coercing compare-jumps on owners stay on GC.
- A read-write same-slot overwrite of the sole owner (`a = (a === null)`)
  stays on tracing GC, and `retire_local` does not credit GC allocation debt.

## Running the experiment

The `local-rc` Cargo feature is disabled by default. It adds `DropLocal` to
the core and enables compiler emission. Build image producer and consumer
with matching features; the opcode table participates in the engine
fingerprint.

```sh
cargo run -p quickjs-oxide-qjsc --features local-rc -- -o app.oxc app.js
cargo run -p quickjs-oxide-cli-rt --features local-rc -- --local-rc=release app.oxc
cargo run -p quickjs-oxide-cli --features local-rc-stats -- --local-rc=shadow --local-rc-stats app.js
```

Choose `LocalRcMode` with `Runtime::set_local_rc_mode`.

| Mode | Verified drop | Extra checks |
| --- | --- | --- |
| Off (default) | Clear the register and leave reclamation to GC | None |
| Shadow | Same as Off | Check that active registers no longer contain the object |
| Release | Clear the register and return ordinary object storage | Check representation. Debug and GC stress builds also check active registers |

A representation miss leaves the object with GC. `local-rc-stats` counts
attempted drops in `Shadow` and `Release` and successful retirements in
`Release`. `Off` still executes emitted clears; for a control with no
ownership instructions, build without `local-rc`.

The insertion budget per unit is `min(64, ceil(len / 4))`. There is no
dynamic retain, object tag, frame counter, hidden image section, or
secondary dispatch loop.
