# Local ownership and precise reference counting

Design for an opt-in experiment in the [existing compiler](architecture.md#the-loop).
Each stage starts with JavaScript source and ends with executable register
code, a tracing-GC control, and a check that the intended path was taken.

The first question is whether a temporary object can give its storage back
before the next allocation. A second question is how much of that benefit
comes from shortening register lifetimes alone. Keep those measurements
separate. A free arena record can save a subsequent growth step without
reducing reserved bytes or RSS at the moment of release.

## Contracts

| Producer | Input and result | Limit of the guarantee |
| --- | --- | --- |
| Value flow | Resolved stack code and binding classes give definitions, copies, uses, and kills. | A value can occupy many logical places. A site can create many dynamic instances. |
| Effects | A stack operation describes each operand's role, its results and possible observations, retention, mutation, re-entry and abrupt completion. | A pure operation can observe identity. Allocation alone can publish an input to a container. |
| Ownership | A fresh value's sources, effects and remaining uses yield a request tied to an allocation and a range of stack PCs. | No register number, heap ID, or permission to free. |
| Register lowering | Actual emitted operands and writes establish the locations left after fusion, retargeting and alias materialization. | A dead source binding can still have a live temporary. |
| Core | Execution of the allocation establishes freshness. Only audited operations keep the count valid. | Losing the proof leaves regular roots under tracing GC. |

The optional analysis borrows the final stack instructions after resolution,
late throws, constant folding and required stack checks. Run it once per
function when the lowering knows about captures and mapped arguments.
Reuse the existing depth and region information. No AST reconstruction,
second executable IR, debug names, heap pointers or runtime atom IDs.

Maintain an operand stack of value identities and a current value for each
eligible local. A successful local assignment replaces the binding version.
The expression form also keeps its value on the stack. Forwarding preserves
identity. A comparison consumes both inputs and produces a primitive.
A prepared reference, receiver, or earlier argument is a use even when its
source binding has been overwritten. A check of an uninitialized binding
must precede the write. Its failure never commits the write.

Use the existing instruction table for basic stack, control and potential
effects. Add only the operand roles and transfer rules needed by the
consumer. Unknown effects may retain an input. In particular, do not infer
a borrow from the absence of a call. Do not infer the absence of getters
from a request for unique ownership. Initial eligibility is a positive
list. A missing rule, conflicting depth, exceeded limit or failed optional
reservation discards the plan. Required compilation errors still propagate.

### What the analysis has to distinguish

* In `[s, s = {}]` the first element still needs the old object after the
  store. Array construction retains it.
* In `s.m()` a member load can run a getter. The call also requires the
  original receiver. A getter can publish that receiver and then throw.
* In `a === b` the result observes identity but the comparison keeps no
  reference. A later overwrite can end the last obligation.
* A weak key can be observed even when there is only one strong reference.
  An object that reached unknown code never re-enters the local proof.

## P1. From stack values to a checked interval

Start with straight-line ordinary functions and fresh empty object literals.
Exclude captures, mapped arguments, dynamic bindings, parameter environments,
spills, handlers, jumps, resumptions and unknown operations. A function
with several disjoint lifetimes can supply several independent requests.
Keep one symbol per logical place and compact per-allocation facts. Cap
function size, scratch space and the length of a single candidate. Never
retain a full per-PC copy of local state.

**1. Request.** Track the number of logical places containing each candidate
and its use sites. A copy can temporarily increase sharing. A discard or
overwrite ends one place. Returning the object transfers it out. P1 requests
an interval only when the last logical place ends locally. Implicit frame
teardown gives P1 no early release.

**2. Projection.** Check the final register unit before publication. Use the
lowerer's register-PC to stack-PC origins to locate the allocation. An origin
alone proves nothing about the destination. GetLocal and Drop can emit no
code, a duplicate can alias a register, and a store can rewrite an earlier
producer. Start a set of physical locations with the actual allocation
destination. Apply each supported register operation to the set, reading
sources before writing destinations. Stop at the first empty set. Reject
if no such point is reachable within the permitted interval. No proof
crosses a second allocation or a control transfer.

**3. Encoding.** Keep the 8-byte instruction and the existing image format.
An empty `NewObject` retains `a` as its destination and `imm = 0` as its
slot request. Use its otherwise unused `b` for the number of following
instructions (1 through 64) and `c` for the version tag 0xC1. Unmarked code,
unknown tags, invalid lengths and builds without support retain their old
meaning. No IC operand is repurposed. Owned code, ordinary images and static
instruction slices use the same bytes. No plan table survives compilation.
The hint can request an attempt only. It never tells the VM to clear a
register or trust a count.

For example, a source that creates an object, copies it, compares the two
aliases and overwrites both can produce this interval. Register names are
illustrative.

| PC | Ordinary instruction | Physical owners after execution | Count |
| --- | --- | --- | --- |
| 0 | NewObject r1, 0 with length 4 | r1 | 1 |
| 1 | Mov r2, r1 | r1, r2 | 2 |
| 2 | StrictEq r3, r1, r2 | r1, r2 | 2 |
| 3 | LoadNull r2 | r1 | 1 |
| 4 | LoadNull r1 | none | 0 |
| 5 | Return r3 | outside interval | — |

**4. Execution.** The only entry is immediately after the ordinary allocation
succeeds and its result is placed in the destination. A branch into the
middle executes ordinary code. No proof or counter survives a call, frame
switch, exception, interrupt, suspension, allocation or pointer reuse.
Keep a local count in the bounded helper, with no allocation or per-frame
table. Decode the actual operations independently of compiler intent.
A full window has at most 256 distinct registers, so a 16-bit count is
sufficient. The bound is independent of object IDs and tagged values.

| Operation | Rule |
| --- | --- |
| Copy | Read the source and prior destination. Add one for a new owner and subtract one for an overwritten owner. Self-copy and overwriting another alias are neutral. |
| Swap | Exchange both locations simultaneously. Count stays unchanged. |
| Primitive write or strict comparison | Finish the reads first. The primitive result replaces one destination. |
| Initialization check | A successful check keeps all places. A failing check returns control at the check itself. |
| Unknown, effectful or out-of-interval operation | Stop before executing it. Resume the interpreter at the first unexecuted PC. |

Keep the audited list small. Only non-allocating, non-reentrant operations
that cannot expose the object are admissible. Use the normal strict equality
semantics. Prefix writes are real writes and are never replayed. A forged
hint covering a call or a store cannot extend the audited list. A short
interval ending with aliases leaves them in their normal roots. Publication
and image validation remain mandatory.

**5. Zero.** In shadow mode independently count references in the active
registers after each transition and leave reclamation to GC. In release
mode require zero and a final check for remaining register roots before
returning storage. The stronger proof is induction from fresh allocation
through a sequence that cannot publish a reference. A register scan alone
cannot establish that fact. Only the just-created plain object and its
private value ranges can be freed. Never reclaim its shared root shape or
prototype. Use the existing arena and value free lists without allocating.
Keep the collector's allocation trigger conservative and reserved-capacity
accounting intact. The collector owns all untracked objects and cycles.

### Running P1

The `local-rc` feature enables compilation and the runtime switch.
Choose `LocalRcMode::Off` (default), `Shadow` or `Release` on the runtime
with `set_local_rc_mode`. The optional `local-rc-stats` feature includes
that support and exposes cumulative counters via `local_rc_stats`.

```sh
cargo run --locked -p quickjs-oxide-cli --bin qjs --features local-rc-stats -- \
  --local-rc=release --local-rc-stats \
  -e 'function f(){let a={};let b=a;let t=a===b;b=null;a=null;return t} print(f())'
```

With P1 this prints true and records one start, one retain, two releases,
one zero and one retirement. The initial owner comes from the allocation.
Shadow reaches the same zero without retirement. An abandoned attempt
stops before reaching zero. A zero alone never guarantees retirement.
Use a build without the diagnostic feature for cost comparisons.

## P2. Last use, move and borrow

A final read can precede the last overwrite by many instructions. Compute
remaining uses of the logical value, including aliases on the operand stack.
Reject a return of the value and any unknown use. A request now also has
a last demand before the next allocation or return. It can succeed even
when the source never explicitly clears the local.

Use backward register liveness on the accepted straight-line program.
For each instruction remove its written registers from the successor set
and then add its inputs, including both inputs of comparisons and swaps.
At a proposed end every remaining holder must be dead. Check the whole
suffix, including the return. Restrict rewrites to ordinary registers,
preserve checks and forbid alternate entries. A failure discards the
dependent edits together.

* **Transfer.** If the source of a copy dies there, an exchange can move
  the value into a destination known to contain a primitive. This leaves
  no second holder. An unknown destination cannot justify this exchange.
* **Borrow.** If a source remains stable through the last read of a copy,
  use that source directly for the audited reads. Preserve the destination's
  prior kill. Reject intervening clobbers, unmodeled reads, and uses that
  outlive the source. No counter update is needed for a read in place.
* **End.** Clear any proven dead holder still present before the next
  allocation or return with ordinary `LoadUndefined`. Natural overwrites
  need no extra clear. Do not clear a value read by a later temporary.
  Recompute the physical interval and stamp only a confirmed zero.

These are compiler transformations with ordinary bytecode semantics.
They must work in a runtime with RC off. The VM gives no authority to an
untrusted assertion about future liveness. Inserting instructions requires
a consistent source-position map. Reject units with unhandled PC operands,
handlers, jumps, direct-eval sites or resumptions. Limit scratch space and
growth, update the code and positions together, and fall back to P1 on a
miss. Compare the original program, P1, P2 with tracing alone and P2 with
immediate release. Report the extra instructions and image bytes too.

### Running P2

Add the compiler feature `local-rc-last-use` to enable these rewrites.
It implies `local-rc` and leaves the execution policy off by default.
Rebuild without `local-rc-last-use` to remove the rewrites. Selecting
`Off` at runtime leaves ordinary compiled swaps, reads and clears in
place. To remove the entire experiment, omit all three features.

```sh
cargo run --locked -p quickjs-oxide-cli --bin qjs \
  --features local-rc-last-use,local-rc-stats -- \
  --local-rc=release --local-rc-stats \
  -e 'function f(){let a={};let b=a;return a===b} print(f())'
```

In P1 the return ends this function with two local owners still present.
In P2 the following two bodies both reach zero with no retain.

| Source after allocation | Before P2 | With P2 |
| --- | --- | --- |
| `let b=a;return a===b` | Mov b,a · StrictEq t,a,b · Return t | LoadUndefined b · StrictEq t,a,a · LoadUndefined a · Return t |
| `let b=a;return b===b` | Mov b,a · StrictEq t,b,b · Return t | Swap b,a · StrictEq t,b,b · LoadUndefined b · Return t |

The initial pass shortens at most one copy immediately after each eligible
allocation. Later copies keep their exact accounting. A backward scan starts
at the return and retains only a 256-bit live set at each allocation boundary.
Even a dead source cannot justify exchanging with an unknown destination.
A borrow can redirect multiple strict comparisons, ending at the first
write to either place. If the source changes first, the copy must be dead
at that boundary. Every read by an initialization check still occurs.

The experiment bounds both stack and register code at 4,096 instructions
per function and every span at 64 steps. Inserted clears are limited to
one quarter of the original instruction count rounded up, at most 64 per
function. Each added instruction costs eight bytes in the decoded unit.
One private code buffer holds trial edits. Failed intervals keep the P1
sequence, with no partial redirections or clears. The commit adjusts the
PC of each later source position by the cumulative number of insertions.
No branch target, handler or direct-eval site needs relocation in this
subset.

## Further stages and their admission tests

These stages are separate proposals. Each adds positive cases and a
counterexample before extending the executable subset.

| Stage | Analysis and lowering | Runtime boundary and test |
| --- | --- | --- |
| P3. Fields | Track initialization completion and field values. Distinguish define from assignment. Specialize a read only with an own data-property proof covering the exact key and receiver. | Check shape and descriptor before access. Getter, inherited property, Proxy, computed-key conversion and shape change run the normal path once. |
| P4. Branches | Use block parameters for live locals and stack positions. Substitute the actual incoming values before merging backward demand. Union possible aliases and intersect guarantees. Place compensating drops only on the proven edge. | Authenticate entry on every path. A branch entering mid-region has no ownership. Test one live successor, short-circuiting, and stores that throw before commit. |
| P5. Loops and reuse | Solve finite facts to convergence with a work budget. Separate the carried instance from the next allocation at the same site. Prove the last demand for the old identity. | Preserve back-edge polls. Before any destructive write verify exclusivity, key order, descriptors, prototype, weak visibility, reads and failure ordering. Reject a spread with a getter or a throwing initializer. |
| P6. Containers | Track owner edges to ordinary child objects or elements. Model overwrite, aliasing, holes, length and delete. | Acquire before releasing on replacement. Bound cascades. Hand uncertain edges, weak relationships and cycles to tracing GC. Test shared children, self-reference and repeated replacement. |
| P7. Calls | Summarize each parameter's possible retention, return aliases, throws and re-entry. Unknown or recursive unproved summaries grant nothing. | Guard the actual callable, overlapping window and normal and exceptional exits. Test a returned argument, a substituted callee, a native callback and suspension. |

### How to extend the proof

**P3, completed literals.** Extend the value-flow facts with an ordered
list of initialized own data keys and an optional primitive value fact
per key. Keep the object in a building state through each definition.
The builder consumes its value, including a possible reference to the
object under construction. Reject self-reference and outgoing heap edges
in the first version. Only normal completion of the final definition
establishes the initial shape. Leave computed keys, accessors,
`__proto__`, spread and assignment on their existing paths. Keep ordinary
field operations in the unit. At a read, check the actual receiver and
own descriptor before producing a borrowed field. An IC hit alone grants
no lifetime. At a miss resume before lookup, even if a previous definition
already succeeded. Test key ordering, missing keys with a prototype getter,
a mutated prototype, an initializer throwing on its second field and an
allocation failure after the first field.

**P4, joins.** Split at entry, targets, fallthroughs and handler boundaries.
Represent an incoming binding or operand by a block parameter only when
predecessors disagree. Each edge maps parameters back to actual argument
values. Solve remaining demand backwards, subtracting committed writes
and including the reads on each edge. A possible throw has its own edge
carrying the state at the throw point. No store kill is visible there
until the store commits. Keep an ownership fact across a join only if
every incoming instance and physical holder set is compatible. For a last
use on just one edge, split the edge and insert an ordinary clear there.
Rebuild targets, handlers, back-edge flags and positions and rerun validation.
The first implementation should keep execution intervals inside basic
blocks. Crossing a branch needs a separately reviewed runtime protocol
for matching the active instance, PC and successor, including exits through
an interrupt. A hint reached without a matching entry falls back to GC.

**P5, loop-carried state.** First solve the P4 equations for loop headers
with a bounded work list. A fresh definition inside a loop can yield
different concrete objects on successive visits. Name the old and new
values separately at the back-edge. If widening loses their distinction,
disable reuse for that loop. For an eligible update, compute all reads
of the old object and replacement field values in evaluation order. Keep
the old object and pending results rooted through the last fallible step.
Initially accept only operations with no user calls, stores or observable
partial effects. Require unique physical ownership after those reads,
identical key order and attributes, no identity publication and sufficient
existing storage. Commit in one non-throwing sequence with no poll in the
middle. A failed guard returns to the first replacement instruction, so
speculative evaluation must be effect-free. Preserve the original loop
poll and its exception position.

**P6, outgoing edges.** Extend counts only to a closed set of tracked
parent slots. The count equation becomes register owners plus incoming
strong tracked edges. A field read can create a register owner. A successful
write acquires the new edge before releasing the old one, including a
self-assignment. Keep the existing write barrier and tracing visibility.
Holes, indexed setters, length truncation and deletes require distinct
successful-write rules. If a container can escape, abandon the entire
dependent group before publication. Never decrement across an untracked
boundary. Keep a bounded work list for zero-count children. Exhaustion
hands remaining objects to GC. Compare the shadow result with an independent
walk over admitted parents as well as register roots.

**P7, call summaries.** Compute a summary per formal and receiver with
possible publication, result aliases, re-entry and exceptional exits.
Begin with known non-recursive leaf functions with no suspension, arguments
object, eval or indirect calls. Reject absent or unstable summaries.
Validate the actual callee and entry before treating an argument as a
borrow. A shared physical location in overlapping windows counts once.
The caller must retain an owner until all exits return control. Invalidate
the proof before a callback, tail transfer, suspension or unverified unwind.
Test normal return, returned arguments, bound and replaced callees,
recursive entry, a caught throw and a native retaining a handle.

Keep the original bytecode as the fallback in each stage. A new interval
protocol must get its own tag if an older consumer could otherwise mistake
a new rule for a V1 rule. Introduce runtime state only when a positive case
cannot be expressed through ordinary code and the existing boundary. Each
extension must show a new hit and a corresponding rejection with the same
observable output in the tracing control.

## Evidence and review

* Pin a real compiled example with temporary sharing, and inspect the
  final instruction operands. Verify shadow transitions and actual release
  independently. A suite in which every candidate is refused is insufficient.
* Compare observable results, errors, mutation counts and identity in off,
  shadow and release modes, including synthetic code with altered hints.
  Check debug and stripped code, image round trips, read-only instructions,
  register pressure, GC stress, failure and re-entry.
* The baseline has no feature. The compiler and the runtime can each opt in.
  Keep diagnostic counters out of non-diagnostic measurements. Measure
  compiler costs separately from runtime-only precompiled workloads.
  Report requested or reserved bytes precisely and account for code size,
  retired instructions and aborted attempts. Follow [benchmarking](performance/benchmarking.md).
* New syntax needs tests for evaluation order. A new stack operation
  needs an explicit transfer rule to gain eligibility. A new physical
  operation must satisfy the register and heap contract before admission.
  Any new VM callback or hidden root invalidates affected proofs.
