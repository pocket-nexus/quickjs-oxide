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
