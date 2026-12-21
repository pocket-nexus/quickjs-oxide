# OEP 0001 — Precise reference counting for embedded JavaScript

| Field | Value |
| --- | --- |
| Status | Experimental, disabled by default |
| Scope | Runtime memory management in quickjs-oxide-core |
| Baseline | [4f9aa674](https://github.com/pocket-nexus/quickjs-oxide/commit/4f9aa67437cc5bd4bbcdf0a641e6a86c846e000f) |
| Compatibility | Ordinary JavaScript, existing host handles, no_std + alloc, read-only code images |

## Decision

Track exact numbers of strong owners for a bounded set of fresh objects.
On the last release, return eligible storage to the allocator before the
next collection. Keep the [tracer](../heap.md) responsible for reachability,
cycles, weak references and everything outside the counted set. No change
to the default collector or requirement for type annotations.

The motivating case is a short-lived record in an event loop. When one
register copies a reference from another, ownership can go from one to two
and back to one. An escape-only scheme can lose this information permanently.
A free list alone only helps after someone has returned the slots.
[Perceus](https://www.microsoft.com/en-us/research/publication/perceus-garbage-free-reference-counting-with-reuse/)
can avoid some of the copies entirely. Test real sharing separately from
eliminating it.

## Ownership contract

At every instruction boundary, safepoint, transfer of control or host
entry, the count equals the number of **independent strong slots** for
each counted object. Count each physical slot exactly once, even for
overlapping frame windows. Each borrow has a live owner. The tracer still
sees all roots. A Rust copy of a 64-bit Value does not by itself acquire
an owner. A positive count is never a new GC root.

| Operation | Effect |
| --- | --- |
| Init | Publish a fresh, fully initialized object with one owner. |
| Copy | Protect the new value before releasing the overwritten slot. |
| Move | Transfer the source, clear it and release the previous destination. |
| Borrow | No increment. End before invalidation or transfer to unknown code. |
| Drop | Vacate the slot and release its owner once. |
| Escape | Hand the record back to the tracer before an untracked edge can exist. |

A self-copy or self-move does nothing. Moving between two different
owners of the same value removes one owner. An escape invalidates every
old assumption about that object, including on exceptional exits. Never
promote an arbitrary existing object by guessing its aliases.

Use a non-atomic byte for an entry private to a runtime. A bounded inline
entry is sufficient for a single fresh candidate in a straight-line region.
A larger table must account for reserved capacity and growth under the
heap cap. No per-object header expansion is required.

| State | Meaning |
| --- | --- |
| 1 through 254 | Exact owner count, unique only at 1 |
| 255 or absent | Traced, no early release or destructive reuse |
| 0 | Retiring, inaccessible until cleanup completes |

Escape **before** acquiring owner 255. Never decrement an escaped entry.
The earlier [ownership prototype](https://github.com/pocket-nexus/quickjs-oxide/blob/f2bed52d/core/src/heap/arena.rs)
used 0x81 for a unique parent. Here it is 129 owners. Test both sides of
that boundary. The old masked uniqueness check and single-owner proofs
do not apply.

## First admission boundary

Start with fresh ordinary object literals, default prototype, fixed own
data properties, no indexed elements or internal payload, at most eight
slots and immediate field values. Establish freshness through actual
execution from allocation through initialization. A finish instruction
or a matching shape alone cannot prove ownership. Check actual values
without replaying an initializer. Only validated reads and writes within
the current region may preserve a count.

Fall back before any unsupported operation, including storage to a heap
edge, capture, prototype use, weak registration, unknown call, getter,
proxy, eval, suspension or transfer to an unverified control-flow edge.
The fallback preserves the original code and the registers required to
resume it. A thrown value, return value or host argument must survive
frame cleanup under the [existing host contract](../embedding.md).

Releasing a record must not allocate, call user code or leave a stale
index in a register, cache or side table. Preflight free-list capacity or
provide bounded spare storage. If cleanup would need space, leave the
object to the tracer. Preserve stress quarantine. Allocation failure in
optional metadata must leave the original execution path available.

## Independent decisions

| Step | Deliverable | Evidence required before relying on it |
| --- | --- | --- |
| A | Shadow ownership, existing GC reclaims everything | Compare incremental counts to independently enumerated slots at instruction boundaries. |
| B | Early release of local leaves | Observe 1 → 2 → 1 → 0, reuse of freed storage before another GC, and safe escape. |
| C | Last use, moves and borrows | Compare to B, demonstrate eliminated operations and retain the original evaluation order. |
| D | Limited storage reuse | Prove old identity is unobservable and all failing work precedes commit. |
| E | Expand one boundary at a time | Specify every additional incoming edge, failure path, weak relation and memory bound. |

The opt-in feature is `precise-rc`. Disabled builds must not add a dispatch
check or allocate counters. Certification may use an independently checked
local execution region with bounded scratch. Do not trust emitted hints
or mutate read-only instructions. Preserve the image format and reject
invalid bytecode as before.

### Counterexamples for review

```js
let box = { child: { n: 7 } }
function read(p) { box.child = null; return p.n }
read(box.child)                       // 7 even though its old owner disappeared

let s = { x: 1, y: 2 }
s = { ...s, x: (s.y = 100) }         // y is 2, copied before the assignment
const weak = new WeakMap([[s, 1]])
s = { ...s, x: 3 }
weak.has(s)                           // false, even without another strong owner
function fail() { throw 0 }
try { s = { ...s, x: 4, y: fail() } }
catch { /* s.x is still 3 */ }
```

Uniqueness does not license a rewrite. Preserve [CopyDataProperties](https://tc39.es/ecma262/multipage/abstract-operations.html#sec-copydataproperties),
symbol ordering, descriptors, receiver identity and effects. Never replay
user code on a miss. A future extension to object graphs must reconcile
edges from dead cycles to live children during tracing, avoid recursive
destruction, budget work by edges and define queue exhaustion.

## Using the experiment

Enable the `precise-rc` feature on `quickjs-oxide-core`. Choose one policy
when constructing the runtime. The feature alone selects `Off`.

For diagnostics, `precise-rc-stats` enables `precise-rc` and stores 13
64-bit event counters per runtime. Without diagnostics the 104-byte
counter block and its updates compile out, and `precise_rc_stats()`
returns `None`. Shadow still checks counts. In either build the heap
tracks retirement credits so its pressure and allocation reports agree.

```rust
use oxide_core::{PreciseRcMode, PreciseRcStats, Runtime, RuntimeConfig};

fn run_image(image_bytes: &[u8]) -> Option<PreciseRcStats> {
    let config = RuntimeConfig::low_memory().with_precise_rc(PreciseRcMode::Loops);
    let mut rt = Runtime::with_config(config).unwrap();
    let script = rt.load_image(image_bytes).unwrap();
    rt.run_script(script).unwrap();
    rt.precise_rc_stats()
}
```

| Mode | Behavior |
| --- | --- |
| `Off` | Trace normally. Use a separate build without the feature to exclude the cost of diagnostics and dispatch. |
| `Shadow` | Compare every predicted count with a full scan of the current register window. Never retire early. |
| `EscapeOnCopy` | Release unshared leaves and stop on the first independent copy. |
| `Release` | Count independent slots through temporary sharing. Return storage when the count reaches zero and allocator metadata has room. |
| `LastUse` | Also prove moves and own data reads on the actual bytecode. The proof stops after 32 instructions or two pending branch targets. |
| `Reuse` | Also recognize same-layout record replacement with a checked int32 addition. |
| `Loops` | Also retain ownership across unconditional jumps and conditional branches on numbers. |

A fresh allocation must actually execute. The recognizer follows at most
32 initialization instructions and tracks one leaf per dispatch activation.
A single stack entry remembers the last initializer length and two
32-bit masks for known and dead source operands. The immutable code
unit ID and allocation PC identify the entry. Recycled dynamic code IDs
are never cached. Every execution checks the resulting object, operands
and ownership again. No storage scales with the number of sites.

Each verified branch still executes in the interpreter and polls as usual. Each successor is checked dynamically.
The liveness walk checks both successors even when only one is taken.
A spill, unknown call, coercing comparison or other unverified operation
ends tracking before execution. There is no deferred work on frame exit.

For example, `s = { ...s, x: s.x + 1 }` can reuse the old record if it
has one private owner, only default own string properties, an existing
`x` slot and an int32 result. The implementation checks the entire
sequence through reassignment before modifying the record. It also
accepts the single-field form without spread. A failed guard leaves every
operand untouched for the original instructions.

Counters accumulate over a runtime's lifetime. `admitted` counts qualifying
allocations, `recovered_unique` counts transitions back to one owner and
`last_drops` counts exact zeros. In release modes the latter splits into
`released` and `deferred`. The allocator stores the free-list link in the
released range itself, so handing it back requires no allocation and
`deferred` stays zero. `reused` counts replacements that
avoided a new allocation. `escapes` counts admitted records handed back
before zero. None of these counters describes the full traced heap.

The [growth trigger](../heap.md) credits only reusable storage charged in
the current collection interval. The gross nominal allocation report and
the storage credited to the trigger are available separately. Returning
an object does not increase the room available under the heap cap.

## Acceptance and exit

Test normal and exceptional exits, interrupts, aliases, repeated slot use,
counter overflow, OOM recovery, weak keys, host handles, and both decoded
and static code. Exercise immediate reuse as well as GC stress quarantine.
A test that always falls back is insufficient. Use identical programs and
compare observable results to the tracer.

**Only runtime memory counts toward the memory objective.** Compile on the
host in another process. On the target report initialization, image loading,
execution high water and live requests after an explicit GC separately.
Include counters, runtime plans, frame storage and allocation capacity.
Report managed heap, allocator requests, stack and Flash separately. Source
compiler memory and the combined CLI's RSS are not evidence of a runtime
memory gain. The repository's [performance checks](../../AGENTS.md) still
apply to changes in their respective areas.

Compare a feature-free build, feature off, shadow and actual release.
Isolate borrowing and reuse from counting. Record misses, recovered
uniqueness and actual releases. Only consider changing defaults after
independent device evidence on a fixed workload and budgets, including
frame tails, release pauses and the minimum usable heap. Keep a stage
experimental if benefits do not survive its own metadata and workload
costs. Each stage must be independently reversible.
