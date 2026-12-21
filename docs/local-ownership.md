# Compiling local ownership in Oxide

This is an opt-in experiment in Perceus-style reference counting. The basic
unit of work is the change in the **number of distinct owning locations of
one fresh object**. For a straight-line lifetime every such change is
known at compile time. A count that goes 1, 2, 1, 0 needs just one action
in the VM. A temporary whose only observation is identity can sometimes
disappear entirely.

Two questions determine the implementation. Can we remove the allocation
and every ownership action? If storage must exist, can we put its last
release in the ordinary instruction stream with no registration work at
allocation or at each copy?

## Alternatives

| Design | Unrelated allocations | Shared local | Last owner | Main cost or limit |
| --- | --- | --- | --- | --- |
| Maintain counts on stores, including aliases across branches | Check destinations or maintain tags | Execute increments and decrements | Dynamic zero test | Extra state and work even for uninteresting stores. Useful for unknown multiplicities. |
| Mark a region and run a counting interpreter over it | Inspect each allocation | Decode and execute each step with a counter | Check roots before release | No new opcode, but two implementations of register operations and work proportional to the prefix on every execution. |
| Emit verified ownership actions | Ordinary allocation | Compute multiplicity on final registers, cancel balanced changes | One consuming instruction | Requires a validator and code space. Extends to values that must materialize. |
| Eliminate a private allocation | Ordinary allocation | Propagate identity, discard dead copies | Nothing to release | Only when all observations can be replaced. Removing an allocation also removes its resource failure point. |

Use the last two together. Measure the materialized path separately so
that savings from eliminating an allocation cannot hide the cost of a
release. Keep the original tracing collector for all unproved lifetimes.
An optimization can be declined at compile time without changing any JS
operation. The only new runtime semantic operation is a final drop.

## Where facts belong

The [existing lowering](architecture.md#compilation) resolves bindings,
models the operand stack, materializes aliases before an overwrite, and
chooses real registers. Use that work directly. An AST binding can have many
versions. A stack duplicate may never become a physical owner. A retargeted
producer may never have written its original temporary. An earlier operand
can still be live after assignment to its source binding.

1. **Source eligibility.** The lowering excludes captured or spilled
   bindings and special environments. No optimization may infer privacy
   from a name, a debug location or the absence of an explicit call.
2. **Register effects.** Use a closed set of operations on the final
   register code. Describe reads, destination kills, possible publication
   and normal completion. A missing effect declines the proof. Keep the
   interpretation of each JS operation in the ordinary VM.
3. **Ownership.** A successful allocation creates one identity. Its set
   of holders is exact. Read operands before removing an old destination.
   Copying a holder to a nonholder adds one. Replacing a holder by a
   nonholder removes one. Self-copy and copying between holders do neither.
   A strict comparison observes but cannot retain either input. A failed
   initialization check never reaches a later release.
4. **Last demand.** Walk the suffix backwards, subtracting writes before
   adding reads. The return operand counts. Keep the live set at allocation
   boundaries. Do not clear a register containing an earlier result still
   needed across the next allocation. A proof never assumes that the last
   mention of a source binding is the last read of its value.
5. **Emission.** For an admitted lifetime, end outstanding aliases with
   ordinary kills and consume the final one with `DropLocal a`. If an
   ordinary overwrite kills the last holder, the drop may precede it only
   when no input of that instruction still needs it. Keep original
   evaluation order and every possibly throwing operation. Stage edits in
   private storage. On a failed proof, budget or reservation keep the
   original sequence. Remap source positions before publishing the unit.
6. **Admission.** Validate the actual emitted instructions for each unit
   at publication. This covers hand-built, transient, decoded and read-only
   code. Only the validator can authorize an instruction that frees storage.
   It does not need compiler annotations or the source text.
7. **Execution.** A drop clears its register. In Release it also returns
   the private record and value storage. There are no ownership hooks on
   ordinary allocations, reads, moves or writes. No suspended owner state
   exists. Shared shapes, atoms, prototypes and outgoing references remain
   the collector's responsibility.

### What is proved once

The validator must establish a single entry, a reachable fresh ordinary
allocation and an unbroken non-publishing prefix up to the unique last
holder. No branch into a drop, handler, alternate resume point, argument
alias, cell, spill or callback may enter the proof. A forged stream that
tries to drop a parameter, an alias still in use, a published object or
a previously dropped object fails admission. Invalid code is rejected
before execution. The compiler can always omit an optimization.

This is deliberately a smaller obligation than compiler correctness.
For example, the compiler must prove that a kill preserves the JS result.
The validator must prove that executing the resulting register program
cannot leave a dangling reference, even if it computes the wrong result.
A last-use hint, an image checksum and a scan of the register file cannot
individually establish non-publication.

The induction starts **after** the allocating instruction has succeeded.
Before that point no live value can refer to the new allocation. Each
admitted operation can make a new alias only through its modeled register
write. With no publication, the set of holders is the set of roots for
this object. A consuming drop takes its cardinality from one to zero.
If execution throws first, normal unwinding owns the live registers and
the drop is never executed. A later reuse of the object ID begins a new
lifetime. No token keyed by object ID survives.

### A local field

A materialized test case is `let p = {n: value}; return p.n`. A direct
definition on a fresh ordinary object creates an own data property. Its
successful completion dominates the read. The key, receiver and operation
kind have to match. Reject storing the receiver as the value. A field
read without that proof can call an inherited getter, publish the receiver
and then throw. Computed keys, spread, accessors, arbitrary assignment,
shape-cache guesses and reads of missing properties grant no permission.
Run admitted definitions and reads through their existing implementations.
In particular a throwing definition does not commit a release.

### Virtual identity

For `let a = {}; let b = a; return a === b`, the only observable result is
true. Every alias has the same identity. A value already live on entry
cannot be this new object. For `a === (a = null)`, the saved operand still
holds the old identity when the comparison reads it. Replacing that
comparison by false is valid only after analyzing those physical reads.
A returned alias, store to a container, capture or call ends this
opportunity. A virtual value must have no remaining use that expects an
object. Keep TDZ checks and their original error positions.

Separating allocation removal from early release matters for embedders.
A build retaining the allocation keeps its failure point and the normal
allocation poll. Elision may change the number of collections, the
resource limit at which a program fails and weak collection timing.
The runtime switch cannot restore a removed allocation. Use the original
compiler as the semantic control and a materializing compiler for the
allocation-failure control.

## Extending the analysis

Each extension needs a positive example, a counterexample, a publication
rule, a tracing control and a cost comparison. Do not add a dynamic count
until an example actually needs one.

* **More fields.** Track ordered, successfully defined data keys and their
  sources. Forward an own read only when the stored value is still
  available. Preserve evaluation of initializers even when the receiver
  disappears. Check duplicate keys, integer keys, `__proto__`, a throwing
  initializer, key conversion and a getter publishing its receiver.
* **Joins.** Use block parameters for differing values. Map successor
  demand back to incoming arguments on each edge. Intersect guarantees
  and union possible aliases. Emit a compensating drop on just the edge
  that loses the final owner. Include throw edges before committing any
  write. A verifier must reject a predecessor that bypasses allocation.
* **Loops and reuse.** Keep old and next instances of a site distinct.
  Bound the fixed-point iteration. If widening loses identity, keep the
  original allocation. Before reuse, finish all reads and fallible work,
  exclude weak observation and publication, and prove the same key order,
  descriptors and capacity. Commit once with no callbacks or polls in the
  middle. Preserve every original back-edge interrupt.
* **Containers.** A retained edge has an owner. Acquire the replacement
  before dropping the prior edge, including self-assignment. If the
  incoming multiplicity genuinely depends on runtime data, emit explicit
  retain and release operations only for that group. Verify balance on
  all exits, bound overflow and cascading work, and hand the whole group
  back to GC before an untracked publication. Test shared children,
  deletes, holes, self-reference, weak keys and cycles.
* **Calls.** Infer per-argument and receiver summaries for retention,
  result aliases, re-entry and throws. Guard the actual callee. Retain the
  caller's owner across normal and exceptional returns. Count overlapping
  register windows only once. An unknown callback, recursive summary,
  suspension, or substituted callee invalidates the borrow.

## Decision checks

Compare the ordinary compiler, the region counter, materialized actions
and virtual identities on the same inputs. Separate engine build cost,
image bytes, compiler work, allocation pressure and hardware instruction
counts. Use precompiled inputs for execution costs. Check an escaping
object and a missing property alongside successful cases. Include a deep
caller and a shared alias that survives a clobber. Verify actual events,
heap state before collection and a second collection. Run the full
semantic comparison with the feature enabled and report real program
coverage independently. A default-build [Sweep](performance/benchmarking.md)
alone cannot answer any of these questions.

## Running the experiment

The `local-rc` Cargo feature is disabled by default. It adds a consuming
opcode to the core and enables emission in the compiler. Build the image
producer and consumer with matching features. The opcode table participates
in the engine fingerprint, even when the program contains no drops.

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

A representation miss leaves the object with GC. The heap never spends
memory on reclamation and takes no credit against allocation debt. The
separate `local-rc-stats` feature counts attempted drops in Shadow and
Release and successful retirements in Release. Counters are per runtime.
Off still executes emitted clears. For a control without any ownership
instructions, build both sides without the feature.

The compiler accepts straight-line units with at most 4,096 instructions
and an unspilled register window. The insertion budget per unit is the
smaller of 64 instructions and a quarter of the original length rounded
up. The compiler only inserts clears at disjoint, proved lifetime ends.
It may optimize the second of two allocations while leaving the first
under tracing if an alias survives across that boundary. There is no
dynamic retain, object tag, frame counter, hidden image section or
secondary dispatch loop.
