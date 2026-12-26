# Execution

This page describes how the core (`quickjs-oxide-core`, in [`core/`](../../core/README.md)) runs register bytecode: the loop, its frames and register windows, the inline caches, iteration, suspension and the native ABI. The main files are `core/src/vm/interp.rs` (the loop), `vm/ic.rs` (the caches), `vm/iter.rs`, `vm/suspend.rs`, `vm/native.rs` and `core/src/bytecode/`. The heap, shapes and the collector are in [Heap](../heap.md); the core's design record is [`core/README.md`](../../core/README.md).

## Code

The front end parses and resolves source into register HIR. The backend (`src/engine/compiler/backend`) lowers each function to a core `CodeUnit`. An instruction (`Insn`) is 8 bytes: a typed `Opcode`, three 8-bit operands `a`, `b`, `c` and a 32-bit `imm` (a constant index, an absolute jump target, a property key, a scope slot or an `i32` literal, as the opcode's `Format` says). A unit also holds its exception handlers (`start..end`, the target and the register the thrown value lands in, innermost first), its register, parameter and local counts, its flags (`STRICT`, `CONSTRUCTOR`, `ARGUMENTS`, `GENERATOR`, `ASYNC`, …) and the number of its cache sites.

`Runtime::publish` runs the validator (`bytecode/validate.rs`) once per unit and appends it to the `CodeStore`: every register operand is below `register_count`, every call window and `NewArray` range fits, every target, constant, child and capture index is in range. The loop then indexes without further checks of its own; a validator failure is an internal error of the lowering, never a JavaScript exception. `qjs --disassemble FILE` prints the register code.

OXBC version 7 uses the compacted opcode numbers. The decoder validates tags against `Opcode::ALL` and rejects earlier versions. Prefer appending new opcodes because renumbering can change LLVM's dispatch layout. Check both the instruction counts and the layout after a table change.

## Frames and register windows

The register file (`VmStack::registers`) is one `Vec<Value>`; the frame table (`VmStack::frames`) holds one 32-byte `Frame` per activation:

| Field | Content |
| --- | --- |
| `unit`, `bytecode`, `function` | the running code unit, its `FunctionBytecode` record (constants, children) and the function object (its captured cells) |
| `base` | the absolute index of the frame's register 0 |
| `return_pc`, `return_dst` | where the caller resumes and the absolute register that receives the result |
| `argc` | the actual argument count |
| `flags` | `ENTRY` (entered from Rust: its return leaves the loop), `CONSTRUCT`, `TAIL`, and the `VIA_*` backtrace marks of a rewritten `call` or `apply` |

A frame's window is register 0 (`this`), the parameters, a hidden `new.target` local when the function reads it, the locals, then the operand temporaries. A function with the `ARGUMENTS` flag (`arguments` or a rest parameter) keeps the arguments past its parameters above its registers, where `NewArguments` and `Rest` read them. `Call a, b, c` has the callee in `b` and `c` arguments from `b + 1`, and the callee's window starts at `b`, where the call writes `this`; `CallMethod` and `New` have the receiver or `new.target` in `b` and start the window at `b + 1`. No argument is copied either way.

Entering a frame prepares its window (`prepare_frame`) before publishing the frame: it reserves the window, clears every register past the arguments to `undefined`, coerces a sloppy function's `undefined` or `null` receiver to the global object (a primitive one to its wrapper), then pushes the frame and sets `top` to the window's end. The non-allocating entry admits an already reserved window, a poll counter above one, a receiver that needs no boxing, and no extra arguments to preserve. It writes the receiver once and initializes the window without a whole-context helper call. Misses keep the poll, reserve, extra-argument and boxing order out of line. Extra actual arguments are preserved only when the function reads them. Primitive receiver boxing roots the callee until its frame is published. `registers[..top]` are roots. Registers above a returned frame are dead; when a frame resumes over registers a collection may have freed since they were last below `top` (`stale_from`), `raise_top` clears them before they become roots again.

`VmStack::reserve` keeps `SPAN` (257) values of padding past every frame's end, so the loop takes the running window as a fixed-size `&mut [Value; 257]` and an 8-bit operand (or a call's `b + 1`) needs no bounds check. The register file grows by doubling up to `DEFAULT_STACK_LIMIT` (2^20 values); a call past it throws `InternalError: stack overflow`.

### Past the 256-register window

Register operands address 256 registers (`bytecode::WINDOW`). A function that needs more is laid out by the lowering's `Layout::of`:

- **Locals past the window** live in the slots of a spill scope (`NewSpill`, `LoadSlot`, `StoreSlot`, and `Capture::Slot` for a child that captures one), held in the register after the window's locals, with the temporaries above it. Locals are never placed above the temporaries, where every call's window would overwrite them.
- **Temporaries past the window** live in slots of the same scope after the spilled locals. The window keeps at most a quarter of itself for locals, then the spill register, the temporaries that fit, and eight scratch registers at the top: one carries a value between a slot and a constant or another slot, the other seven take turns as the operands and results of the instruction being built (`LoadSlot` before, `StoreSlot` after). Iterator records, `yield`'s resumption pair and super references are copied into consecutive scratch registers and back. A call of up to seven operands runs on a scratch run; a larger one becomes `CallSpread` or `NewSpread` over an array of its arguments, and an array literal is built by `DefineElem`. `Gosub`, `ForInNext`, catch handlers and close stubs reach spilled depths through stubs after the code.

A function inside the window lowers exactly as it would without this path. The `register-stress` feature of the root crate lowers every function with two register temporaries, so the whole corpus and Test262 exercise it.

## The loop

`vm::interp::run_at` runs the top frame from an instruction until the entry frame returns. It is one `'dispatch: loop` over `match insn.op` with `code`, `base` and `ic_base` in locals and the window in `regs`. It borrows the current instruction at dispatch and copies it locally in operand-heavy arms. The full frame remains in `VmStack::frames`, read when an operation needs it rather than copied across every frame switch.

- **Inline arms** cover moves and constants, `Int32` and double arithmetic and comparisons (an overflow or a non-number takes `ops`), the compare-jumps against registers and against `i16` literals, `GetField`, `SetField` and the global forms' cache hits, dense and typed-array element reads and writes, cells and captures, `NewObject`, calls and returns.
- **Arithmetic dispatch.** Specialized multiply, divide, remainder, shift and bitwise arms pass a constant operation to `arith_fast`. A miss decodes the opcode in the shared out-of-line `arith_slow`; generic coercions and quotient normalization stay out of the dispatch loop.
- **Checked local reads.** A register-local read that needs both a temporal dead zone check and a copy lowers to one `CheckInitMov`. It writes the destination only after the check succeeds. The instruction carries the binding key and the read's original source position.
- **Increment before a back edge.** At the end of one HIR block, `IncBack` can consume the following `JmpBack` on a checked Int32 increment when the interrupt poll is not due. The jump retains its own PC. A slow increment falls through to it, and a due poll runs there with the original fault position. Ordinary increments and arithmetic keep their existing dispatch paths.
- **The window and the heap.** `regs` borrows the register file inside the heap, so an arm that calls into the heap copies its operands out first and takes the window again afterwards (the `set!` and `write!` macros, and the common tail). Cache hits, dense element reads and writes, constant loads, and cell accesses borrow only the arenas they use, disjoint from the register file, and keep the window. Typed-array hits borrow the object and internal-record arenas without borrowing registers or allocating.
- **Slow paths** are `#[inline(never)]` functions in `ops`, `property`, `object` and the other modules, returning `Result<_, Throw>`. Their result falls into the common tail: success retakes the window and dispatches, a throw unwinds.
- **Interrupts.** Calls and every taken backward branch decrement the poll counter, including numeric, truthiness and nullish conditional branches. A due poll runs after any comparison conversion; an interrupt retains the branch's original faulting PC. Successful polls use the common slow-path continuation to retake the register window.
- **The rare-op split.** Opcodes no hot path runs share out-of-line arms: `rare_op` (accessor and method definitions, the spill scope, `arguments`, rest, regular-expression literals, `for-in` setup, spread elements, the error throws, `import()`, `ConcatN`), `iter::iter_op` (iteration), `class::class_op` (classes, private names, super and reference forms) and `suspend_op` (generators and `await`). A new opcode enters `run_at` inline only when a profile of a suite program shows it hot.
- **Unwinding.** A thrown value travels as an unrooted `Throw`. After `error::place_frame` records its faulting position, an out-of-line handler search pops frames until it finds a handler or reaches `ENTRY`. No allocation occurs during that search. A handler returns its PC, destination and thrown value through the same continuation as a call return: the loop restores the handler frame's root range before writing the thrown value. Interrupts bypass handlers and unwind to `ENTRY`.

### Calls and returns

A call or `new` of a bytecode function stays in the loop, with no Rust recursion. Ordinary calls to static bytecode resolve the callee once, prepare its window, build and publish its `Frame`, and continue directly with the already borrowed code unit. The successful path does not reload the published frame or encode and decode a generic call completion. Dynamic calls carry the resolved unit owner into the loop; constructions, spread and tail calls prepare their operands out of line, with construction and tail-call kinds specialized as Rust constants. For `new`, `construct_this` allocates the receiver through the constructor's cache (below) unless the constructor is derived. `Function.prototype.call` and `apply` are natives the call arm rewrites (`rewrite_call`) into a call of their receiver, moving the window onto `thisArg` or spreading the argument list. `CallSpread` and `NewSpread` expand their array into the registers first. Natives and exotic callables (bound functions and proxies, which run through the re-entrant entry points below) go through the out-of-line `call_other`.

Static code publication also derives an eight-byte completion plan beside each unit. A complete constant/parameter return, cached property read or chain, dense indexed read, numeric field comparison, guarded choice between fields, integer bit update, or single cached store can finish without publishing a frame. A bit-test-or-comparison plan reads its second arm only when needed. The plan admits the ordinary poll counter, reserved window, actual-argument and receiver rules first. Missing parameters read as `undefined`; primitive receiver boxing, polling and stack growth fall back to ordinary entry. Reads allocate nothing and call no JS. A store commits only after all its guards pass, with no subsequent miss. A cache or type miss therefore runs the original body once, with its normal exceptions, accessors and backtrace. Successful completion clears the call-clobbered suffix still covered by the caller's root range, writes its receiver, and decrements the entry poll before returning the value directly to the caller. Unrooted temporaries need no initialization. Dynamic units, constructors, spread and rewritten calls retain their owning frame paths.

A read-only method forwarder may also complete its leaf without publishing either frame. The plan reads the live method value, resolves its current static unit and admits only supported read plans; replaced, native, bound, dynamic or accessor methods fall back. A field transfer may resolve two read-only selectors and read the source before its sole cached store. The two- and three-call plans require enough poll count and capacity for every original frame, and clear the caller-rooted suffix through the largest of those windows. Their read helper returns a scalar `Value`, with `EMPTY` as a miss, rather than constructing a tagged aggregate result. Every guard and read precedes a transfer's store, so fallback never repeats an observable effect. The original bytecode and its exception positions remain available on every miss.

`Return` from a frame with none of `ENTRY`, `CONSTRUCT` or `TAIL` set pops it, writes the value into the caller's `return_dst` and resumes the caller in place. The loop passes an already popped uncommon frame directly to `finish_popped_return`; suspension and native tail-call completion enter it through `finish_return`. This applies the constructor's receiver rule (a non-object result yields the receiver), teaches the `New` site its receiver size, returns through the frames a tail call left, or leaves the loop at an entry frame. Calls, returns and suspension share one continuation for a resuming completion, carrying only its value, destination and PC: the loop loads the caller and its unit once, restores its root range, and only then writes the result. Hand-built units can use `TailCall` and `TailCallMethod` for tail returns. Both retain their caller frame. The HIR backend emits ordinary calls.

Rust re-enters JavaScript through `vm::call` and `vm::construct`: the receiver and arguments are written above `top` (rooted from that point), `call_from_rust` pushes an `ENTRY` frame and runs a nested `run_at` on the frames above its own. Each re-entry counts against a native-stack budget (`NATIVE_STACK_BUDGET`, 1 MiB measured from stack addresses, or a depth limit the embedder sets for a host whose stack cannot be measured); past it the call throws `InternalError: stack overflow`.

### The size gate

`run_at` stays under 16,384 bytes, read with `nm --size-sort` on the release `qjs` (symbol `oxide_core::vm::interp::run_at`). Measure each build; size depends on the toolchain and profile. A change that crosses the gate moves code out of line before it merges; see [Execution principles](principles.md).

## Inline caches

Each cache site has one 16-byte `IcEntry` (`w0`–`w3`) in the `IcStore`. The store lives in the `Heap`, beside the register file, rather than in a `CodeUnit`: the loop holds the unit's code borrowed across every heap call, and the collector prunes every entry that names a dead shape, object or cell after each marking, before an index is recycled. Entries are weak.

`CodeBuilder::finish` numbers a unit's sites in instruction order within each group. Named-property and `NewObjectLit` sites come first (0 to 254 in `c`, with the rest sharing the reserved site 255, which is never filled), then the global forms (`b | c << 8`), then `New` (`imm`). `Runtime::publish` reserves the unit's entries. The [image loader](../code-images.md) can defer a range to first entry. After reservation, `CodeUnit::ic_base()` gives the offset for the lifetime of the unit.

| Kind | Opcodes | Entry | Hit |
| --- | --- | --- | --- |
| Get | `GetField` | receiver shape, holder (`NONE` for an own property), slot, validity cell | own: one shape compare and a slot load; prototype or string receiver: also the cell's `valid` flag, then a load from the holder |
| Set | `SetField` | shape before, shape after, slot, validity cell | same shape: a slot store; transition: the shape matches, the slot is within the object's reserved range, the object is extensible and not used as a prototype, and the chain's cell holds; then the new shape and the store |
| Global | `GetGlobal`, `GetGlobalOrUndefined`, `SetGlobal` | global generation, slot, property flags, holder | one compare of the heap's `global_generation` and a load (`SetGlobal` also checks `WRITABLE`) |
| Construct | `New` | constructor shape, `prototype` slot, receiver slots | the constructor's shape matches: its `prototype` slot read live, the receiver allocated with the learned slot count |
| Literal | `NewObjectLit` | final shape, learned by `FinishObjectLit` | allocate a fresh object with known slots; `InitField` writes each value after its evaluation |

Details of the hit paths:

- **Tagged `GetField` entries.** `LENGTH_TAG` reads an array's stored length or a string's unit count with no shape to compare; `STRING_RECEIVER_TAG` caches a property found on `%String.prototype%` or above, guarded by that prototype chain's cell.
- **Polymorphic and megamorphic sites.** A `GetField` or `SetField` site is monomorphic until a second shape arrives, then keeps four shapes in an out-of-line row (`POLY`). Its most recent successful entry also occupies the inline slot. A row hit promotes that entry, retaining all its original guards. A lazy side table links sites to rows. A fifth shape turns the site megamorphic.
- **Shared read cache.** Megamorphic `GetField` sites share a direct-mapped table keyed by receiver shape and property key. Its first cacheable fill reserves 4,096 entries by default or 256 with compact growth. A compact table doubles, up to 4,096 entries, after 64 collisions that a full table could separate. Each growth attempt and each collection resets this count. A collision replaces the old entry if growth would exceed the heap cap or the allocation fails. When even the first reservation fails, the read completes uncached.
- **What is never cached.** Accessors are not cached at `GetField`; a dictionary-mode receiver is never cached, while a prototype hit on a dictionary-mode holder is (any change to a prototype clears its cell). A transition is cached only when no prototype has the key as an accessor or read-only property.
- **Globals.** Every insert, remove or reflag on the global object's dictionary bumps `global_generation`; a value write does not. A wrap of the generation clears every global entry. A miss looks up the global lexical environment first, then the global object's own data property.
- **Construction.** A constructed receiver or empty object literal reserves at least four slots. When a constructor's frame returns to its `New`, `learn_receiver_size` raises the entry's slot count to the receiver shape's width (capped at twice the dictionary threshold), so the next construction reserves what the constructor added.

Element access has no cache: `GetElem` and `SetElem` read and write an array's or ordinary object's dense elements inline for a non-negative `Int32` key, and a typed array's through `typed::fast_get` and `fast_set`. A hole is filled inline only while no object used as a prototype has an index property or is exotic (`Heap::holes_writable`).

The lowering marks an adjacent prefix increment and element read with
`IncGetElem`. It consumes the read only for a non-overflowing `Int32`
increment and a present dense element. Coercion, holes and other receivers
execute the original operations at their original PCs.

Constant array literals of at least two elements use `NewArrayK`: allocate a
fresh array, then copy immutable values from a consecutive pool range. A
straight-line object literal with two to sixteen unique, non-index string
keys uses `NewObjectLit`, `InitField` and `FinishObjectLit`. Its weak literal
cache stores the final shape only after the definitions complete. A miss
defines each property after evaluating its value, preserving allocation and
exception order; a hit initializes known slots. The object allocation still
precedes value evaluation.
Duplicate or computed keys, methods, spreads, prototype definitions and
control-flow joins use the general definition path. Literal initialization
stays outside the hot loop.

With the `ic-stats` feature (and in debug builds) the store counts inline hits (including the latest shape of a polymorphic site), out-of-line row hits, fills and unfilled misses per kind, misses per site and iteration starts; `qjs --ic-stats` prints `Runtime::ic_report` at exit. Release builds without the feature carry no counter.

## Iteration

An iterator record is three consecutive registers. `IterStart a, b` fills them for the iterable in `b`:

- **Pristine array**: an `Array` whose prototype is `%Array.prototype%`, with no own `@@iterator`, while `%Array.prototype%[@@iterator]` is the intrinsic `values` and `%ArrayIteratorPrototype%.next` the intrinsic `next` (`iter::is_pristine_array`: two own-slot lookups, no validity cell). The record is the array, the mark `Value::EMPTY` and the index. No iterator object and no `{value, done}` result is allocated; the length is read live and a hole is read through the property path, so the walk is unobservable.
- **Protocol**: the iterator, its `next` method and a done flag.

`IterNext a, b, c` writes the next value of record `b` to `a` and whether it is done to `c`; `IterClose` and `IterCloseThrow` do nothing for a pristine or finished record. `for-of` takes the pristine form; the front end's other iterator starts set `imm` and always run the protocol. The natives use the same mechanism through `iter::get_iterator`, `step` and `close` (an `Iter::Array` or `Iter::Protocol`): spread, `Array.from`, the typed-array constructors, `Promise` combinators, the collection constructors, `Object.fromEntries` and others. The `IterStart` counters of `ic-stats` report how many starts took each form.

## Suspension

Generators, async functions and async generators copy their frame out of the register file when they suspend and back in when they resume (`vm/suspend.rs`). The activation record is the generator or async-state object itself: internal slot 0 the function, slot 1 the kind's own state (an async function's promise, an async generator's request queue), the saved registers after them, and a `SavedFrame` header (unit, bytecode record, resume `pc`, `argc`, state `START`, `YIELD`, `EXECUTING`, `COMPLETED` or `AWAIT`).

- `InitialYield` creates a generator's record, saves the frame and returns the generator to the caller. `AsyncStart` creates an async function's promise and record, saves the frame and runs the body at once through `resume`.
- `Yield`, `YieldStar` and `Await` save the window `base..frame_end` into the record found on `VmStack::active` and leave the nested loop. `Await` first performs `PromiseResolve` and a reaction whose job resumes the record, so a throw there is catchable at the `await`.
- `suspend::resume` copies the registers back at the current `top`, pushes an `ENTRY` frame from the header, writes the delivered value (and at a `yield`, the resume kind: next, return or throw) into the registers the lowering reserved, and runs `run_at` from the saved `pc`; a throw delivery runs `run_throwing`, which starts at the resume point's handler.

The cost is a copy of the live window per suspension and per resume. A suspended frame is ordinary heap data, so the collector traces it and the stress mode covers it.

## The native ABI

Builtins are natives: one `Native` enum generated with its table of entry points and constructor flags (`builtins::natives!`), indexed from the function record. A native is `fn(&mut Cx, CallSite) -> Result<Value, Throw>`, where `Cx` holds the heap mutably and the code store and realm shared.

`CallSite` names where the native finds its inputs in the register file, by index: `this`, `args` and `argc`, whether `new` called it with which `new.target`, and the function object called (whose data object holds a native closure's slots, read with `data` and `set_data`). `arg(i)` reads an argument or `undefined`; `args` borrows them as a slice. The loop's `call_native` writes `this` into the window's first register and raises `top` over the arguments, which may reach past the caller's registers after an `apply`, so they stay rooted for the call.

`native::call` marks the root stack before the native and truncates it after, so a native roots what it holds across an allocation or a call (`heap.roots().push`) without releasing it. A native calls back into JavaScript as straight-line Rust through `vm::call` and `vm::construct`. While a native runs, `VmStack::natives` records the calling frame and instruction for the backtrace; the natives QuickJS runs without a frame of their own (`Native::frameless`: promise resolving functions and data closures) are not listed.

## Verification

- The loop, frames, calls and suspension: `core/tests/vm.rs` and the corpus in `core/tests/corpus`, also under `cargo test -p quickjs-oxide-core --features gc-stress` and `scripts/checks/check-gc-stress.py`.
- Caches: `core/tests/ic.rs` and `src/engine/compiler/backend/ic_tests.rs`.
- Instruction encoding and validation: `core/tests/bytecode.rs`.
- `src/engine/compiler/backend/run_tests.rs` checks emitted opcodes in both directions using the corpus and an uncalled dynamic import. Run this and `window_tests.rs` in default and `register-stress` builds.
- Language semantics: `cargo test --locked --workspace --all-targets` and the [Test262 guide](../test262.md).
- Cost: [Measurement method](measurement.md) and the gates in [Execution principles](principles.md).

