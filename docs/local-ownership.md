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

## Complexity and scratch bounds

Only eligible straight-line units with `N <= 4,096` instructions and at
least one `NewObject` or `NewObjectLit` enter `ownership::optimize`. All
scratch storage uses `try_reserve` / `try_reserve_exact` (OOM safely skips
optimization) and is freed when compilation of the unit finishes; runtime
retained memory growth is **0 bytes**.

- **Time:** strictly **O(N)** per unit (no restarts and no per-`Mov`
  rescanning; `FieldSet` lookups scan at most 16 `u32` keys = O(1)).
  Publication verification runs one linear **O(N)** pass with **0 bytes** of
  heap allocation (`Fresh` is ~112 B on the stack; IC-site uniqueness uses
  two 32 B stack bitsets). Each compiler region runs 1–2 backward liveness
  passes, at most 1 linear `fold_copies` pass, 1–2 linear `find_release`
  passes, and 1 final emission/position-and-literal-PC remap pass.
- **Worst-case temporary memory (`N = 4,096`, accounting for `Vec` doubling):**
  - `work`: `8N` exact (`<= 32 KiB`); `deleted`: `N` exact (`<= 4 KiB`);
    stack `borrow_pc: [u16; 256]`: `0.5 KiB`.
  - `starts: Vec<u16>`: `<= 8 KiB`; `live_after: Vec<Registers>` (exact
    `32 * max_region`): `<= 128 KiB`; `redirects: Vec<(u16, u16, u8)>` (at
    most `2 * max_region <= 8,190` pushes, next pow2 `8,192 * 6 B`):
    `<= 48 KiB`.
  - `releases: Vec<Release>` (40 B/entry; at most `64` inserts plus
    `<= 2,015` 2-insn replaces = `<= 2,079` entries, next pow2 `4,096 * 40 B`):
    `<= 160 KiB`. Large `releases` and large `max_region` are mutually
    exclusive (`max_region + sites <= N`), so Peak 1 inside `plan` is
    `<= ~213 KiB`.
  - Peak 2 during emission (after `starts`, `live_after`, and `redirects`
    are dropped): `work` (`32 KiB`) + `deleted` (`4 KiB`) + `releases`
    (`<= 160 KiB`) + `out` (`<= 32.5 KiB`) + `orig_to_new` (`<= 16 KiB`)
    `<= ~245 KiB`. Typical small functions use a few KiB.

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

### Remaining boundaries (after P3)

- Straight-line functions only (no branches, loops, handlers, captures, or
  spills); one active `NewObject`/`NewObjectLit` proof per allocation region.
- Up to 16 tracked own string data keys per object (`FieldSet`); missing-key
  `GetField`/`SetField`, `DeleteField`, index/computed keys, accessors,
  `SetProto`, and `CopyData` stay on GC.
- A read-write same-slot overwrite of the sole owner (`a = (a === null)`)
  stays on tracing GC.
- `retire_local` does not credit GC allocation debt. Control flow, branch
  joins, and per-path drops belong to P4.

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
