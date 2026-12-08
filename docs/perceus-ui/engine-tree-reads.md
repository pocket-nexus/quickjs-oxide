# Engine extension: reading non-numeric fields of tree state, and shallow updates

This page answers one question: the Perceus planner accepts only number and boolean reads on a struct that has children — can that limit be removed, and how. The answer is **yes**. It expands engine item E13 of [Implementation, section 9](implementation.md#9-engine-work-items) and records a second gap found in the same experiments (E14). By the requester's decision the extension is carried all the way, including the validator's rules and the Lean proof, so all four layers of section 3 are in scope.

Every number here comes from experiments on this branch (`f2bed52d`) on 2026-12-08: a debug build of `qjs`, `--perceus-report` and `--memory-report`, 200,000 iterations per case. Neither the test programs nor the trial change entered the repository; the change was reverted. They are evidence of feasibility, not performance data.

## 1. Today

Before granting a function's struct parameter the tree-borrow or tree-unique status, the planner checks each read of that parameter (`is_tree_safe_get_field_depth` in `src/engine/compiler/register/perceus.rs`). Only these are accepted:

- number and boolean fields;
- nested struct fields, and further reads of the same kinds through them;
- `length` of an array of structs, and `arr[i].field` for a number or boolean field;
- `length` of a plain array.

Everything else is refused, including fields of type `string`, of a union type and of a nullable type. A refusal is not an error. The parameter loses its tree status, the caller marks the whole tree shared when it passes it, and every update afterwards takes the copying path.

Measured, with a `Model` that has a string field `filter`, a nullable field `user` and an array of structs `items`:

| Case | Report | Collections over 200,000 iterations |
| --- | --- | --- |
| an update that reads and writes numbers and changes one array element | `unique=true(tree=true)` | 0, with 0 records freed |
| the same, plus a view function `m.filter === "all"` | view: `borrow=0x01(tree=false)` and the warning "not TREE_BORROW-safe (untyped child access…)" | 36, with 599,860 records freed |
| an update that itself reads `s.filter === "all"` to choose a branch | the whole function falls back to ordinary semantics: `unique=false`, with warnings that the spread and `with` copy | 36, with 599,860 records freed |

One comparison of a string field in a view is enough to end in-place update for the whole application, at three garbage records per iteration.

## 2. Why the limit is in the planner and not in the ownership model

The bytecode validator (`core/src/bytecode/validate.rs`) has the last word on ownership safety: every published unit and every image passes through it. Its lattice **already** says what may be done with a non-primitive value read from a unique tree:

| The validator's rule | Where |
| --- | --- |
| Reading a field or an element from a tree-unique or tree-borrowed receiver gives a value in the tree-borrowed state | the arms for `GetPackedSlot`, `GetField`, `GetElem` |
| A register in a borrowed state may be used by `===` and `!==`, a null test, `typeof`, negation and conditional jumps, and the result is a primitive | the arms for `StrictEq`, `IsUndefinedOrNull`, `TypeOf`, `Not` and the conditional jumps require only "not poisoned" |
| A register in a borrowed state may be read further, by field or by element, and the result stays tree-borrowed | as the first row |
| `EscapeReg` on a register in the local-borrowed or tree-borrowed state is legal, and afterwards the register is safe | the `EscapeReg` arm refuses only a frozen unique value, a borrowed parameter and the poisoned states |

The interpreter implements all of these. `EscapeReg` marks the value and its unique descendants shared (`core/src/vm/interp.rs`, `core/src/heap/gc.rs`). The heap verifier's invariants (`core/src/heap/verify.rs`) allow a unique parent to point at a shared child; only the opposite direction is forbidden.

So the planner's refusal today is **caution**, not **necessity**: it knows one pattern, a typed chain of reads that ends in a primitive slot, while the validator accepts many more programs than that.

## 3. The extension

Four layers. Each can be merged and verified on its own, and each is heavier than the one before. All four are to be done.

### 3.1 Inspect-only reads

**What.** The planner accepts a read of a field or element of any type when the only consumer of the value is `===`, `!==`, a null test, `typeof`, negation or a conditional jump.

**Covers.** `m.filter === "all"`, `m.user !== null`, `r.status === "ready"`, `m.items[i].title === x`. Unions of string literals, null tests on nullable types and tag tests on discriminated unions all fall here.

**Scope of the change.** The planner only. No new opcode, no change to the validator or the interpreter.

**Verified.** A trial change of about ten lines, accepting those consumers in the fallback arm of `is_tree_safe_get_field_depth`:

| Case | Unchanged engine | With the change |
| --- | --- | --- |
| view `m.filter === "all"` | `tree=false` and a warning | `borrow=0x01(tree=true)` |
| view `m.user !== null` | `tree=false` and a warning | `borrow=0x01(tree=true)` |
| view `m.items[i].title === "b"` | `tree=false` and a warning | `borrow=0x01(tree=true)` |
| an update that reads `s.filter === "all"` and then updates the tree | `unique=false(tree=false)` | `unique=true(tree=true)` |
| an update with four views, 200,000 iterations | 36 collections, 599,860 records freed | 0 collections, 0 records freed |
| output compared with the same program stripped of types and run as plain JavaScript | equal | equal |
| a `gc-stress` build that collects and checks the Perceus heap invariants every 16 allocations | — | passes, same output |

The changed units passed the validator; they could not have been published and run otherwise.

### 3.2 Reads used as values

**What.** When the value read is to be used as a value — a string handed to the host's text operation or spliced into a template string, an untyped number taking part in arithmetic — the planner inserts an `EscapeReg` after the read, which takes the register from the borrowed state to the safe state.

**At run time.** Nothing happens for a primitive. For a string a flag is written once, and reading it again costs nothing more. For an object, that subtree is marked shared.

**Cost.**

- A string that has been read as a value is managed by the collector from then on; it is no longer freed at the moment it is replaced. For strings in a model (titles, names) this is acceptable until 3.4 removes it; they change at the pace of user actions.
- Passing a child object out as a value (to a native function, say) ends in-place update for that subtree. Today this happens silently. With the extension the planner warns at every such insertion, and the UI compiler turns the warning into a finding, which is an error in a strict build ([invariant I8](design.md#5-invariants)). One case is expected and is no finding: a field declared `Shared<T>` holds a child that is shared already, and reading it as a value changes nothing about its parent.

**Scope of the change.** The planner, and the place in register lowering where the instruction is scheduled. The validator and the interpreter already support `EscapeReg` on a register in a borrowed state.

**Not verified.** No trial change was made for this layer; it rests on the reading of the code in section 2.

### 3.3 Navigation through untyped children

**What.** A chain of reads may pass through a field of union or nullable type and go on: `r.data[i].title`, where `r` is a discriminated union. The validator keeps the tree-borrowed state along the whole chain; the planner must accept a chain whose middle links have no struct type, provided its end falls under 3.1 or 3.2.

**Cost.** A link with no struct type uses the general property access, not a fixed-offset slot read. Nothing is lost in ownership: the tree stays unique.

**Then.** The planner learns two field types, "a struct or null" and "one of several structs", and restores fixed-offset reads after a null test or a tag test. This part is an optimization, not a condition of correctness; it is in scope all the same.

**Not verified.**

### 3.4 Borrowed strings: a replaced string is freed at once

3.2 lets a string be shown, at the price of handing every shown string to the collector. Removing that price means letting a string in the borrowed state be used **without conversion** by two kinds of operation:

- a host call that does not retain (E3): the host declares that the operation only reads its arguments and keeps none;
- string concatenation: the result is a new string that does not refer to its operands.

A string in the model then stays unique from the moment it is written until it is replaced, and is freed at that moment; text that changes periodically produces no garbage at all.

**Scope of the change.** The validator gains a rule: a value in a borrowed state may be an argument of those two kinds of operation. In the interpreter, concatenation must not be implemented by referring to its operands, or must take a copying path when an operand is borrowed. The Lean proof must cover "a borrowed value as an argument of a non-retaining call".

**Not verified.**

## 4. A second gap found in the same experiments: shallow updates on a tree

An update function that changes only a top-level scalar field is **not** executed in place when the state has children:

| Update function | Report | Collections over 200,000 iterations |
| --- | --- | --- |
| `{ ...s, nextId: s.nextId + 1 }` | `unique=true(tree=false)` | 12, with 199,549 records freed |
| `{ ...s, filter: "done" }` | `unique=true(tree=false)` | 12, with about 200,000 records freed |
| `{ ...s, user: null }` | `unique=true(tree=false)` | 12, with about 200,000 records freed |
| `{ ...s, nextId: s.nextId + 1, items: items.with(0, flip(items[0], 0)) }` | `unique=true(tree=true)` | 0 |

Only a function that also changes a child is planned in tree mode. A purely shallow update is planned in leaf mode, and at run time a unique object with children takes the copying path, leaving one garbage record per iteration. "Change one scalar at the root" is the most common transaction of an interface application, so this item (E14) is a precondition just as E13 is.

The direction of the fix: when the declared type of parameter 0 is a struct with children, plan in tree mode even if the body touches no child. No trial change was made.

One more observation. Whether the planner recognizes an update depends on its shape. In the experiment, replacing `items.with(i, flip(items[i], d))` by the inline `items.with(0, { ...items[0], done: !items[0].done })` made the whole update function fall back to copying. For hand-written code this is a trap. For Perceus-UI it is not: transactions are compiled by the front end, which emits only shapes from a fixed catalogue ([Implementation 2.5](implementation.md#25-transactions)) and has the planner confirm each function at build time.

## 5. Verification each layer needs

These changes are on the Perceus trigger paths of the [agent guide](../../AGENTS.md), so each layer runs the full local verification before it is merged:

| Check | What it means for this extension |
| --- | --- |
| the `gc-stress` suite and the heap invariants | unique trees, shared children and the clearing of borrowed registers under the new patterns must keep the invariants under frequent collection |
| the validator's rejection tests and the deterministic fuzzer | for each pattern newly accepted, a counter-example that looks similar and must be refused: the value read is stored in an array, captured by a closure, returned |
| the Perceus on/off differential tests | a regression case for each new pattern: `===` identity, `WeakMap` keys, iterators, `Proxy`, prototype accessors, exception unwinding |
| the Lean proof | the present proof covers an 8-state lattice and the code has 11; the tree-unique and tree-borrowed states are not in the proof at all. 3.1 and 3.2 rely on exactly those two states, so bringing the proof up to date (E6) belongs with this extension, and 3.4 adds a rule to it |
| the performance Sweep and the compile benchmarks | the planner matches more, so compile time and instruction counts must pass their gates |

## 6. What it means for the design

- **Model types need no rewriting at compile time.** Unions, nullable types and unions of string literals are expressed as TypeScript writes them: each variant is its own struct, and a nullable field holds a struct or `null`.
- **Recursive types can be written directly.** A field such as `next: Node | null` is simply a tree in its natural layout.
- **A shared island rests on what is already there.** A `Shared<T>` field is a general value slot whose content is permanently shared; the heap invariants allow a unique parent to point at a shared child (section 2), and reading that child as a value is layer 3.2. Whether the planner keeps the parent's grant in that case is checked in the qualification survey.
- **A union of string literals may still be folded to a small integer at compile time**, as an optimization: an integer comparison is cheaper than a string comparison and the value sits in a number slot. Measurement decides.
- **All four layers and E14 are to be done.** 3.1 and E14 keep in-place update for an application whose model has string and union fields and whose transactions change scalars; 3.2 lets strings be shown; 3.3 lets union and nullable fields be traversed; 3.4 frees a replaced string at once.

## 7. Order of work

The planner stays where it is, on stack code, and is extended there; nothing in this extension waits for a change of front end.

1. **3.1** first. It is the smallest change, it has feasibility evidence, and Stage A's measurements and qualification survey need it in order to use models with string and union fields at all.
2. **E14** next, with 3.1: together they make "a model with strings and unions, transactions that change scalars" update in place.
3. **3.2**, so that strings can be shown, with the planner's warning for every subtree it marks shared.
4. **The Lean proof brought up to the 11 states** (E6), in parallel with the above: it concerns the lattice as it already is in code and blocks nothing.
5. **3.3**, then the typed nullable and union fields that restore fixed-offset reads.
6. **3.4** last, together with E3: it is the only layer that changes the validator's rules, so it carries the heaviest verification and the addition to the proof.
