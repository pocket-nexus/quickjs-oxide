//! The `SetField`, global and constructor caches and
//! polymorphic sites, on lowered programs. Debug builds count cache hits, so
//! there each test checks that the path it names was taken as well as what
//! the program printed and the entries it left; a release test run (no
//! counters) checks the latter two.

use oxide_core::bytecode::Opcode;
use oxide_core::heap::gc::HeapLimits;
use oxide_core::heap::object::NONE;
use oxide_core::vm::ic::{IcEntry, IcKind, IcStats, MEGA_TAG};
use oxide_core::{Intrinsic, PropertyFlags, Runtime, Value};

use super::lower_script;
use crate::engine::compiler::compile_unlinked_script;

/// A runtime that runs scripts one after another, sharing globals.
struct Session {
    runtime: Runtime,
}

impl Session {
    fn new() -> Session {
        Self::with_limits(HeapLimits::default())
    }

    fn with_limits(limits: HeapLimits) -> Session {
        let mut runtime = Runtime::new(limits).unwrap();
        runtime.install_print().unwrap();
        runtime.capture_output();
        Session { runtime }
    }

    /// Runs `source`; returns what it printed, with an uncaught exception's
    /// text appended.
    fn run(&mut self, source: &str) -> String {
        let script = compile_unlinked_script(source).expect("compiles");
        let lowered =
            lower_script(&mut self.runtime, &script).unwrap_or_else(|error| panic!("{error}"));
        let handle = self.runtime.hold(Value::object(lowered.function));
        let result = self.runtime.run_script(lowered.function);
        self.runtime.release(handle);
        let mut output = self.runtime.take_output();
        if let Err(thrown) = result {
            let text = self.runtime.display(thrown.0).unwrap();
            output.push_str(&format!("uncaught: {text}\n"));
        }
        output
    }

    /// The counters, in a build that keeps them (debug, or `ic-stats`).
    fn stats(&self) -> Option<IcStats> {
        self.runtime.heap().ics().stats().cloned()
    }

    /// The store index of the `nth` instruction `op` of the unit named `unit`
    /// (the most recently published one with that name).
    fn site(&self, unit: &str, op: Opcode, nth: usize) -> usize {
        let code = self.runtime.code();
        let units: Vec<_> = code.units().collect();
        let (_, unit) = units
            .into_iter()
            .rev()
            .find(|(_, candidate)| &*candidate.debug.name == unit)
            .unwrap_or_else(|| panic!("no unit {unit}"));
        let insn = unit
            .code
            .iter()
            .filter(|insn| insn.op == op)
            .nth(nth)
            .unwrap_or_else(|| panic!("no {op:?} #{nth}"));
        (unit.ic_base + insn.site().unwrap()) as usize
    }

    fn entry(&self, site: usize) -> IcEntry {
        self.runtime.heap().ics().entry(site)
    }

    fn global(&mut self, name: &str) -> Value {
        let key = self.runtime.heap_mut().property_key(name).unwrap();
        let global = self.runtime.global_object();
        self.runtime.heap().get_property(global, key).unwrap()
    }

    fn capacity(&mut self, name: &str) -> u32 {
        let object = self.global(name).as_object().unwrap();
        self.runtime.heap().header(object).slots().len
    }
}

fn hits(before: &Option<IcStats>, after: &Option<IcStats>, kind: IcKind) -> Option<u64> {
    let (before, after) = (before.as_ref()?, after.as_ref()?);
    Some(after.mono_hits[kind as usize] - before.mono_hits[kind as usize])
}

fn poly_hits(before: &Option<IcStats>, after: &Option<IcStats>, kind: IcKind) -> Option<u64> {
    let (before, after) = (before.as_ref()?, after.as_ref()?);
    Some(after.poly_hits[kind as usize] - before.poly_hits[kind as usize])
}

fn misses(before: &Option<IcStats>, after: &Option<IcStats>, kind: IcKind) -> Option<u64> {
    let (before, after) = (before.as_ref()?, after.as_ref()?);
    let k = kind as usize;
    Some(after.fills[k] + after.unfilled[k] - before.fills[k] - before.unfilled[k])
}

/// Checks a count where the build keeps the counters.
#[track_caller]
fn counted(count: Option<u64>, holds: impl FnOnce(u64) -> bool) {
    if let Some(count) = count {
        assert!(holds(count), "count {count}");
    }
}

/// `this.a = …; this.b = …` in a constructor with reserved slots are
/// transition hits once filled; a write to an existing property is an
/// in-place hit.
#[test]
fn cached_arguments_keep_mapping_and_strict_accessors_across_gc() {
    let mut session = Session::new();
    assert_eq!(
        session.run(
            "function mapped(a) {
                var args = arguments;
                a = 17;
                return [args, function() { return a; }];
             }
             function strict(a) { 'use strict'; a = 99; return arguments; }
             mapped(0); strict(0);"
        ),
        ""
    );
    session.runtime.heap_mut().collect();
    assert_eq!(
        session.run(
            "var pair = mapped(1, 2, 3), m = pair[0], s = strict(4, 5, 6, 7, 8);
             print(m.length, m[0], m[2], m.callee === mapped);
             m[0] = 42;
             print(pair[1](), s.length, s[0], s[4], s[5]);
             print(m[Symbol.iterator] === Array.prototype.values);
             try { s.callee; } catch(e) { print(e.name); }
             try { s.callee = 1; } catch(e) { print(e.name); }"
        ),
        "3 17 3 true\n42 5 4 8 undefined\ntrue\nTypeError\nTypeError\n"
    );
    session.runtime.heap_mut().collect();
    assert_eq!(
        session.run(
            "delete m[0]; m[0] = 9;
             print(pair[1](), m[0], strict().length, mapped()[0][0], s[2]);"
        ),
        "42 9 0 undefined 6\n"
    );
}

#[test]
fn transitions_and_in_place_writes_hit() {
    let mut session = Session::new();
    let source = "function P(i) { this.a = i; this.b = i + 1; }
                  function work(n) { var p; for (var i = 0; i < n; i++) { p = new P(i); p.a = 7; }
                                     return p; }
                  var p = work(3);";
    assert_eq!(session.run(source), "");
    let a = session.site("P", Opcode::SetField, 0);
    let entry = session.entry(a);
    assert_ne!(entry.w0, entry.w1, "a transition entry");
    let before = session.stats();
    assert_eq!(session.run("p = work(100); print(p.a, p.b);"), "7 100\n");
    let after = session.stats();
    // Two transitions and one in-place write per iteration, all hits.
    counted(hits(&before, &after, IcKind::Set), |count| count == 300);
    counted(misses(&before, &after, IcKind::Set), |count| count == 0);
    let write = session.entry(session.site("work", Opcode::SetField, 0));
    assert_eq!(write.w0, write.w1, "an in-place entry");
}

/// A literal with one property reserves one slot, so a transition on it
/// misses at the full range, still completes the add, and keeps its entry.
#[test]
fn a_full_range_transition_misses_and_completes() {
    let mut session = Session::new();
    let before = session.stats();
    let output = session.run(
        "function f(o, v) { o.x = v; return o; }
         var total = 0;
         for (var i = 0; i < 10; i++) total += f({ y: 0 }, i).x;
         print(total);",
    );
    assert_eq!(output, "45\n");
    let after = session.stats();
    counted(misses(&before, &after, IcKind::Set), |count| count == 10);
    let entry = session.entry(session.site("f", Opcode::SetField, 0));
    assert!(entry.is_filled() && entry.w0 != entry.w1, "{entry:?}");
}

/// Allocate both objects first, so literal feedback cannot reserve a seventh
/// slot. Growth still misses the inline store but can reuse its chain guard.
#[test]
fn a_deferred_add_grows_without_refilling_a_live_transition() {
    let mut session = Session::new();
    assert_eq!(
        session.run(
            "function row() { return {a:1, b:2, c:3, d:4, e:5, f:6}; }
             function append(o, v) { o.g = v; }
             var first = row(), next = row();
             append(first, 7);"
        ),
        ""
    );
    assert_eq!(session.capacity("next"), 6);
    let site = session.site("append", Opcode::SetField, 0);
    let entry = session.entry(site);
    assert!(entry.is_filled() && entry.w0 != entry.w1);
    let before = session.stats();
    assert_eq!(
        session.run("append(next, 42); print(first.g, next.a, next.f, next.g);"),
        "7 1 6 42\n"
    );
    assert_eq!(session.capacity("next"), 8);
    let after = session.stats();
    counted(misses(&before, &after, IcKind::Set), |n| n == 1);
    if let (Some(before), Some(after)) = (before, after) {
        let set = IcKind::Set as usize;
        assert_eq!(after.fills[set], before.fills[set], "redundant refill");
    }
}

#[test]
fn a_deferred_add_respects_a_locked_receiver_and_a_new_setter() {
    let mut session = Session::new();
    assert_eq!(
        session.run(
            "function row() { return {a:1, b:2, c:3}; }
             function append(o, v) { 'use strict'; o.d = v; }
             var first = row(), locked = row(), next = row(), calls = 0;
             append(first, 4);
             Object.preventExtensions(locked);
             try { append(locked, 5); } catch (e) { print(e.name, locked.d); }
             Object.defineProperty(Object.prototype, 'd', {
                 set: function(v) { calls += v; }, configurable: true
             });
             append(next, 6);
             print(first.d, calls, next.d, Object.keys(next).join());"
        ),
        "TypeError undefined\n4 6 undefined a,b,c\n"
    );
    assert_eq!(session.capacity("locked"), 3);
    assert_eq!(session.capacity("next"), 3);
}

/// A setter added to `%Object.prototype%` after a transition entry was
/// filled must run: the entry's chain cell is cleared by the addition.
#[test]
fn a_setter_added_after_fill_runs() {
    let mut session = Session::new();
    let output = session.run(
        "var calls = 0;
         function setter(v) { calls = calls + v; }
         function f(o, v) { o.x = v; return o; }
         for (var i = 0; i < 5; i++) f({ y: 0, z: 0, w: 0, u: 0, v: 0 }, i);
         // Keeps both shapes alive, so a stress collection keeps the entry.
         var keep = f({ y: 0, z: 0, w: 0, u: 0, v: 0 }, 0);",
    );
    assert_eq!(output, "");
    let site = session.site("f", Opcode::SetField, 0);
    assert!(session.entry(site).is_filled());
    // Five properties leave one spare slot for a cached transition.
    let before = session.stats();
    assert_eq!(
        session.run("print(f({ y: 0, z: 0, w: 0, u: 0, v: 0 }, 9).x);"),
        "9\n"
    );
    counted(hits(&before, &session.stats(), IcKind::Set), |count| {
        count == 1
    });
    let setter = session.global("setter");
    let runtime = &mut session.runtime;
    let x = runtime.heap_mut().property_key("x").unwrap();
    let object_prototype = runtime.intrinsic(Intrinsic::ObjectPrototype);
    runtime
        .heap_mut()
        .add_accessor(
            object_prototype,
            x,
            PropertyFlags::accessor(false, true),
            Value::UNDEFINED,
            setter,
        )
        .unwrap();
    let output =
        session.run("var o = f({ y: 0, z: 0, w: 0, u: 0, v: 0 }, 5); print(calls, o.x, 'x' in o);");
    assert_eq!(output, "5 undefined true\n");
}

/// A cached global read or write hits until the global object's dictionary
/// changes shape: `delete` bumps the generation.
#[test]
fn deleting_a_global_bumps_the_generation() {
    let mut session = Session::new();
    let output = session.run(
        "g = 1;
         function read() { return g; }
         function write(v) { g = v; }
         for (var i = 0; i < 5; i++) { write(i); read(); }
         print(read());",
    );
    assert_eq!(output, "4\n");
    let read = session.site("read", Opcode::GetGlobal, 0);
    let filled = session.entry(read);
    assert_eq!(filled.w0, session.runtime.heap().global_generation());
    let before = session.stats();
    assert_eq!(session.run("write(8); print(read());"), "8\n");
    let after = session.stats();
    counted(hits(&before, &after, IcKind::Global), |count| count >= 2);
    let generation = session.runtime.heap().global_generation();
    assert_eq!(
        session.run("print(delete globalThis.g); try { read(); } catch (e) { print(e.name); }"),
        "true\nReferenceError\n"
    );
    assert_ne!(session.runtime.heap().global_generation(), generation);
    assert_eq!(session.run("g = 'back'; print(read());"), "back\n");
    assert_eq!(
        session.entry(read).w0,
        session.runtime.heap().global_generation()
    );
}

/// `call0`'s shape: a function read from a global on every call hits.
#[test]
fn a_global_function_call_hits() {
    let mut session = Session::new();
    session.run(
        "function unit() { return 1; }
         function work(n) { var s = 0; for (var i = 0; i < n; i++) s = s + unit(); return s; }
         work(2);",
    );
    let before = session.stats();
    assert_eq!(session.run("print(work(50));"), "50\n");
    let after = session.stats();
    counted(hits(&before, &after, IcKind::Global), |count| count >= 50);
}

/// A constructor that grows its receiver past the four slots every receiver
/// gets learns the size: the second construction's receiver has room for
/// every property.
#[test]
fn a_chained_constructor_teaches_the_receiver_size() {
    let mut session = Session::new();
    let output = session.run(
        "function init(o) { o.c = 3; o.d = 4; o.e = 5; o.f = 6; o.g = 7; }
         function P() { this.a = 1; init(this); }
         function make() { return new P(); }
         var p = make();
         print(p.a, p.e);",
    );
    assert_eq!(output, "1 5\n");
    let site = session.site("make", Opcode::New, 0);
    let entry = session.entry(site);
    assert_eq!(
        entry.w2, 6,
        "the static count was 1, the receiver grew to 6"
    );
    let before = session.stats();
    assert_eq!(session.run("p = make(); print(p.d);"), "4\n");
    let after = session.stats();
    counted(hits(&before, &after, IcKind::Construct), |count| count == 1);
    // With the room reserved, init's stores are transition hits.
    counted(misses(&before, &after, IcKind::Set), |count| count == 0);
    // A replaced `prototype` is read live.
    assert_eq!(
        session.run("P.prototype = { tag: 't' }; print(make().tag);"),
        "t\n"
    );
}

/// A site that sees a second shape keeps both in a polymorphic row; a fifth
/// marks it megamorphic and it stops recording.
#[test]
fn polymorphic_rows_and_the_megamorphic_mark() {
    let mut session = Session::new();
    session.run(
        "function getX(o) { return o.x; }
         var a = { x: 1 }, b = { p: 0, x: 2 }, c = { p: 0, q: 0, x: 3 },
             d = { p: 0, q: 0, r: 0, x: 4 }, e = { p: 0, q: 0, r: 0, s: 0, x: 5 };
         getX(a); getX(b);",
    );
    let site = session.site("getX", Opcode::GetField, 0);
    assert!(session.runtime.heap().ics().poly_row(site).is_some());
    let before = session.stats();
    assert_eq!(session.run("print(getX(a) + getX(b));"), "3\n");
    let after = session.stats();
    counted(poly_hits(&before, &after, IcKind::Get), |count| count == 2);
    let before = session.stats();
    assert_eq!(session.run("for (var i = 0; i < 100; i++) getX(b);"), "");
    let after = session.stats();
    counted(hits(&before, &after, IcKind::Get), |count| count == 100);
    counted(poly_hits(&before, &after, IcKind::Get), |count| count == 0);
    assert_eq!(session.run("print(getX(c) + getX(d));"), "7\n");
    assert!(session.runtime.heap().ics().poly_row(site).is_some());
    assert_eq!(session.run("print(getX(e), getX(a));"), "5 1\n");
    assert_eq!(session.entry(site).w0, MEGA_TAG);
}

#[test]
fn promoted_polymorphic_entries_keep_prototype_guards() {
    let mut session = Session::new();
    assert_eq!(
        session.run(
            "var proto = { x: 1 };
         var a = Object.create(proto), b = Object.create(proto);
         a.a = 1; b.b = 2;
         function read(o) { return o.x; }
         read(a); read(b); read(b);"
        ),
        ""
    );
    let site = session.site("read", Opcode::GetField, 0);
    assert!(session.runtime.heap().ics().poly_row(site).is_some());
    assert_eq!(
        session.run(
            "Object.defineProperty(proto, 'x', { get: function () { return 7; } });
         print(read(b), read(a));"
        ),
        "7 7\n"
    );
}

#[test]
fn literal_shapes_are_weak_and_refill_after_collection() {
    let mut session = Session::new();
    assert_eq!(
        session.run("function literal() { return { left: 1, right: 2 }; } var keep = literal();"),
        ""
    );
    let site = session.site("literal", Opcode::NewObjectLit, 0);
    assert!(session.entry(site).is_filled());
    let before = session.stats();
    assert_eq!(session.run("keep = literal();"), "");
    counted(hits(&before, &session.stats(), IcKind::Literal), |n| n == 1);
    session.run("keep = undefined;");
    session.runtime.heap_mut().collect();
    assert!(session.entry(site).is_empty());
    assert_eq!(
        session.run("keep = literal(); print(keep.left, keep.right, Object.keys(keep).join());"),
        "1 2 left,right\n"
    );
    assert!(session.entry(site).is_filled());
}

#[test]
fn repeated_literal_growth_hits_both_transitions() {
    let mut session = Session::new();
    assert_eq!(
        session.run(
            "function row() { return {a:1, b:2, c:3, d:4, e:5}; }
             function extend(o) { o.f = 6; o.g = 7; return o; }
             var first = row();"
        ),
        ""
    );
    assert_eq!(session.capacity("first"), 6);
    assert_eq!(session.run("extend(first);"), "");
    let before = session.stats();
    assert_eq!(
        session.run("var second = extend(row()); print(second.e, second.f, second.g);"),
        "5 6 7\n"
    );
    counted(hits(&before, &session.stats(), IcKind::Set), |n| n == 2);
    counted(misses(&before, &session.stats(), IcKind::Set), |n| n == 0);
}

#[test]
fn literal_growth_is_local_bounded_and_follows_actual_use() {
    let mut session = Session::new();
    assert_eq!(
        session.run(
            "function row() { return {a:1, b:2, c:3, d:4, e:5}; }
             function other() { return {a:1, b:2, c:3, d:4, e:5}; }
             var wide = row(); wide.f = 6; wide.g = 7; wide.h = 8; wide.i = 9;
             var next = row(), sibling = other(), narrow = row();"
        ),
        ""
    );
    assert_eq!(session.capacity("wide"), 16);
    assert_eq!(session.capacity("next"), 8, "only the next power of two");
    assert_eq!(
        session.capacity("sibling"),
        6,
        "a separate site with the same shape"
    );
    assert_eq!(
        session.capacity("narrow"),
        6,
        "spare slots alone do not predict growth"
    );
}

#[test]
fn a_collected_literal_cannot_predict_growth_for_its_successor() {
    let mut session = Session::new();
    assert_eq!(
        session.run(
            "function row() { return {a:1, b:2, c:3, d:4, e:5}; }
             var keep = row(), gone = row(); gone.f = 6; gone.g = 7; gone = null;"
        ),
        ""
    );
    let site = session.site("row", Opcode::NewObjectLit, 0);
    session.runtime.heap_mut().collect();
    assert_eq!(session.entry(site).w1, NONE, "no recycled object id");
    assert_eq!(
        session.run("var fresh = row(); print(keep.a, fresh.e);"),
        "1 5\n"
    );
    assert_eq!(session.capacity("fresh"), 6);
}

#[test]
fn a_dictionary_does_not_predict_a_literal_transition() {
    let mut session = Session::new();
    assert_eq!(
        session.run(
            "function row() { return {a:1, b:2, c:3, d:4, e:5}; }
             var prior = row(); prior.f = 6; prior.g = 7; prior.h = 8;
             delete prior.b; var next = row(); print(next.b, prior.h);"
        ),
        "2 8\n"
    );
    assert_eq!(session.capacity("next"), 6);
}

#[test]
fn capped_heaps_do_not_speculate_on_literal_growth() {
    let mut session = Session::with_limits(HeapLimits { max_bytes: 4 << 20 });
    assert_eq!(
        session.run(
            "function row() { return {a:1, b:2, c:3, d:4, e:5}; }
             var wide = row(); wide.f = 6; wide.g = 7; var next = row();"
        ),
        ""
    );
    assert_eq!(session.capacity("next"), 6);
}

#[test]
fn setting_a_cap_after_feedback_disables_speculative_slots() {
    let mut session = Session::new();
    assert_eq!(
        session.run(
            "function row() { return {a:1, b:2, c:3, d:4, e:5}; }
             var wide = row(); wide.f = 6; wide.g = 7;"
        ),
        ""
    );
    session.runtime.heap_mut().gc_mut().limits.max_bytes = 4 << 20;
    assert_eq!(
        session.run("var next = row(); print(next.e, wide.g);"),
        "5 7\n"
    );
    assert_eq!(session.capacity("next"), 6);
}

#[test]
fn an_interrupted_literal_does_not_publish_a_partial_shape() {
    let mut session = Session::new();
    assert_eq!(
        session.run(
            "var log = [];
         function value(fail) { log.push(1); if (fail) throw new Error('stop'); return 3; }
         function literal(fail) { return { left: value(fail), right: (log.push(2), 4) }; }
         try { literal(true); } catch(e) { print(e.message, log.join()); }"
        ),
        "stop 1\n"
    );
    let site = session.site("literal", Opcode::NewObjectLit, 0);
    assert!(session.entry(site).is_empty());
    assert_eq!(
        session.run("var keep = literal(false); print(keep.left, keep.right, log.join());"),
        "3 4 1,1,2\n"
    );
    assert!(session.entry(site).is_filled());
}

/// A closure is a header and a function record until an own-property
/// operation needs its `length`, `name` or `prototype`: neither an arrow nor
/// a `function` takes value slots, and a `function`'s `prototype` object
/// exists only once read.
#[test]
fn untouched_closures_take_no_slots() {
    let mut session = Session::new();
    session.run(
        "var keep = []; var fill = (make) => { for (var i = 0; i < 1000; i++) keep[i] = make(); };",
    );
    let counts = |session: &mut Session| {
        session.runtime.run_gc();
        let report = session.runtime.memory_report();
        (report.objects.live, report.values.used_slots)
    };
    session.run("fill(() => 0);");
    let (objects, slots) = counts(&mut session);
    session.run("fill(() => () => 0);");
    assert_eq!(
        counts(&mut session),
        (objects + 1000, slots),
        "an arrow is pending"
    );
    session.run("fill(() => function () {});");
    assert_eq!(
        counts(&mut session),
        (objects + 1000, slots),
        "a function is pending"
    );
    // Named where it is created, a closure's unit carries the name.
    session.run("fill(() => { const named = (a) => a; return named; });");
    assert_eq!(
        counts(&mut session),
        (objects + 1000, slots),
        "a named arrow is pending"
    );
    // The literal's four slots, and none for its method.
    session.run("fill(() => ({ m() {} }));");
    assert_eq!(
        counts(&mut session),
        (objects + 2000, slots + 4 * 1000),
        "a method is pending"
    );
    assert_eq!(
        session.run("print(keep[0].m.name, keep[0].m.length);"),
        "m 0\n"
    );
    session.run("fill(() => function () {});");
    assert_eq!(session.run("keep.forEach((f) => f.prototype);"), "");
    let touched = counts(&mut session);
    assert_eq!(touched.0, objects + 2000, "one prototype object each");
    assert_eq!(
        touched.1,
        slots + 4 * 1000,
        "each closure takes three slots and its prototype takes one"
    );
}

/// A pending closure answers every own-property operation as a
/// materialized one would.
#[test]
fn pending_closures_keep_their_own_properties() {
    let mut session = Session::new();
    let source = r#"
        function f(a, b) {}
        print(Object.getOwnPropertyNames(f).join(), f.hasOwnProperty('prototype'), 'name' in f);
        print(f.length, f.name, f.prototype === f.prototype, f.prototype.constructor === f);
        const g = function* () {};
        print(Object.getOwnPropertyNames(g.prototype).length,
              Object.getPrototypeOf(g.prototype) === Object.getPrototypeOf(function* () {}).prototype);
        const a = (x) => x;
        print(Object.getOwnPropertyNames(a).join(), a.length, a.name, a.hasOwnProperty('prototype'));
        function h() {} const p = { q: 1 }; h.prototype = p;
        print(h.prototype === p, new h().q, Object.getOwnPropertyNames(h).join());
        function d() {} delete d.length; print(d.length, Object.getOwnPropertyNames(d).join());
        function e() {} Object.defineProperty(e, 'name', { value: 'zz' });
        print(e.name, JSON.stringify(Object.getOwnPropertyDescriptor(e, 'prototype')));
        function b(x, y, z) {} const bound = b.bind(null, 1); print(bound.name, bound.length);
        function C() { this.v = 1; } print(new C().v, new C() instanceof C, {} instanceof function () {});
        function F() {} F.foo = 1; print(Object.getOwnPropertyNames(F).join());
        function G() {} Object.freeze(G); print(Object.isFrozen(G), typeof G.prototype);
        function H() {} Object.setPrototypeOf(H, null); print(Object.getOwnPropertyNames(H).join(), H.length);
        function I() {} const o = Object.create(I); print(o.length, o.name, typeof o.prototype);
        class Base { constructor() { return function () {}; } }
        class Sub extends Base { #x = 1; static has(o) { return #x in o; } }
        print(Sub.has(new Sub()));
        function P() {} P.prototype = 5; print(typeof new P(), P.prototype);
        function Q() {} Reflect.set(Q, 'prototype', 7, {}); print(typeof Q.prototype);
        async function M() {} print(M.hasOwnProperty('prototype'), M.name);
    "#;
    assert_eq!(
        session.run(source),
        "length,name,prototype true true\n\
         2 f true true\n\
         0 true\n\
         length,name 1 a false\n\
         true 1 length,name,prototype\n\
         0 name,prototype\n\
         zz {\"value\":{},\"writable\":true,\"enumerable\":false,\"configurable\":false}\n\
         bound b 2\n\
         1 true false\n\
         length,name,prototype,foo\n\
         true object\n\
         length,name,prototype 0\n\
         0 I object\n\
         true\n\
         object 5\n\
         object\n\
         false M\n"
    );
}

/// A read or a write of a pending property is never cached: a site that
/// meets many pending closures reads and writes each one's own value.
#[test]
fn a_pending_property_is_never_cached() {
    let mut session = Session::new();
    let source = "function get(f) { return f.length; }
                  function set(f, v) { f.prototype = v; }
                  var fs = [function (a) {}, function (a, b) {}, function (a, b, c) {}];
                  print(fs.map(get).join());
                  fs.forEach(set);
                  print(fs.map((f) => f.prototype).join(), fs.map(get).join());";
    assert_eq!(session.run(source), "1,2,3\n0,1,2 1,2,3\n");
}
