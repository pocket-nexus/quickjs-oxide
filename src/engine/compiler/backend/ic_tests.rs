//! The `SetField`, global and constructor caches and
//! polymorphic sites, on lowered programs. Debug builds count cache hits, so
//! there each test checks that the path it names was taken as well as what
//! the program printed and the entries it left; a release test run (no
//! counters) checks the latter two.

use oxide_core::bytecode::Opcode;
use oxide_core::heap::gc::HeapLimits;
use oxide_core::vm::ic::{IcEntry, IcKind, IcStats, MEGA_TAG};
use oxide_core::{Intrinsic, PropertyFlags, Runtime, Value};

use super::lower_script;

/// A runtime that runs scripts one after another, sharing globals.
struct Session {
    runtime: Runtime,
}

impl Session {
    fn new() -> Session {
        let mut runtime = Runtime::new(HeapLimits::default()).unwrap();
        runtime.install_print().unwrap();
        runtime.capture_output();
        Session { runtime }
    }

    /// Runs `source`; returns what it printed, with an uncaught exception's
    /// text appended.
    fn run(&mut self, source: &str) -> String {
        let lowered =
            lower_script(&mut self.runtime, source).unwrap_or_else(|error| panic!("{error}"));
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
            .find(|(_, candidate)| &*candidate.debug_name == unit)
            .unwrap_or_else(|| panic!("no unit {unit}"));
        let insn = unit
            .code
            .iter()
            .filter(|insn| insn.op == op)
            .nth(nth)
            .unwrap_or_else(|| panic!("no {op:?} #{nth}"));
        (unit.ic_base().unwrap() + insn.site().unwrap()) as usize
    }

    fn entry(&self, site: usize) -> IcEntry {
        self.runtime.heap().ics().entry(site)
    }

    fn global(&mut self, name: &str) -> Value {
        let key = self.runtime.heap_mut().property_key(name).unwrap();
        let global = self.runtime.global_object();
        self.runtime.heap().get_property(global, key).unwrap()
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

/// A setter added to `%Object.prototype%` after a transition entry was
/// filled must run: the entry's chain cell is cleared by the addition.
#[test]
fn a_setter_added_after_fill_runs() {
    let mut session = Session::new();
    let output = session.run(
        "var calls = 0;
         function setter(v) { calls = calls + v; }
         function f(o, v) { o.x = v; return o; }
         for (var i = 0; i < 5; i++) f({ y: 0, z: 0, w: 0 }, i);
         // Keeps both shapes alive, so a stress collection keeps the entry.
         var keep = f({ y: 0, z: 0, w: 0 }, 0);",
    );
    assert_eq!(output, "");
    let site = session.site("f", Opcode::SetField, 0);
    assert!(session.entry(site).is_filled());
    // Three properties reserve four slots: the add is a transition hit.
    let before = session.stats();
    assert_eq!(session.run("print(f({ y: 0, z: 0, w: 0 }, 9).x);"), "9\n");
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
    let output = session.run("var o = f({ y: 0, z: 0, w: 0 }, 5); print(calls, o.x, 'x' in o);");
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
        entry.construct_slots(),
        6,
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
    assert!(
        touched.1 >= slots + 5 * 1000,
        "the closures' and prototypes' slots"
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

/// Sites past 255 in one function share `FIELD_NO_SITE` (255), which stays
/// uncached; each instruction still accounts for its own misses in `ic_report`.
#[test]
fn shared_field_site_attributes_misses_per_instruction() {
    use oxide_core::vm::ic::FIELD_NO_SITE;

    let mut body = String::from("function f(o) {\n  var s = 0;\n");
    for _ in 0..255 {
        body.push_str("  s += o.p;\n");
    }
    body.push_str("  s += o.hot;\n  s += o.once;\n  s += o.end;\n  return s;\n}\n");
    body.push_str("var o = { p: 1, hot: 2, once: 3, end: 4 };\nprint(f(o));\n");

    let mut session = Session::new();
    assert_eq!(session.run(&body), "264\n");

    let shared_site = session.site("f", Opcode::GetField, 255);
    assert!(
        session.entry(shared_site).is_empty(),
        "FIELD_NO_SITE stays uncached"
    );

    if let Some(report) = session.runtime.ic_report(300) {
        for name in ["hot", "once", "end"] {
            let line = report
                .lines()
                .find(|line| line.ends_with(&format!(" GetField {name}")))
                .unwrap_or_else(|| panic!("missing {name} in:\n{report}"));
            assert!(
                line.contains("         1 misses  f @"),
                "expected 1 miss for {name}, got `{line}` in:\n{report}"
            );
        }
        assert!(
            !report.contains("3 misses"),
            "shared ic255 misses must not be duplicated:\n{report}"
        );
    }

    // Now verify hotspot ranking and an unexecuted site sharing ic255.
    let mut ranked = String::from("function g(o, runEnd) {\n  var s = 0;\n");
    for _ in 0..255 {
        ranked.push_str("  s += o.p;\n");
    }
    ranked.push_str(
        "  for (var i = 0; i < 5; i++) s += o.hot;\n\
           s += o.once;\n\
           if (runEnd) s += o.end;\n\
           return s;\n\
         }\n\
         print(g({ p: 1, hot: 2, once: 3, end: 4 }, false));\n",
    );

    let mut session = Session::new();
    assert_eq!(session.run(&ranked), "268\n");

    let code = session.runtime.code();
    let (_, unit) = code
        .units()
        .find(|(_, u)| &*u.debug_name == "g")
        .expect("unit g");
    let shared_pcs: Vec<_> = unit
        .code
        .iter()
        .enumerate()
        .filter(|(_, insn)| insn.site() == Some(u32::from(FIELD_NO_SITE)))
        .map(|(pc, _)| pc)
        .collect();
    assert_eq!(shared_pcs.len(), 3);

    if let Some(report) = session.runtime.ic_report(300) {
        let hot_line = report
            .lines()
            .find(|line| line.ends_with(" GetField hot"))
            .unwrap_or_else(|| panic!("missing hot in:\n{report}"));
        let once_line = report
            .lines()
            .find(|line| line.ends_with(" GetField once"))
            .unwrap_or_else(|| panic!("missing once in:\n{report}"));
        assert!(hot_line.contains("5 misses"), "got `{hot_line}`");
        assert!(once_line.contains("1 misses"), "got `{once_line}`");
        assert!(
            report.find(hot_line).unwrap() < report.find(once_line).unwrap(),
            "hot must rank ahead of once:\n{report}"
        );
        assert!(
            !report.contains("GetField end"),
            "unexecuted ic255 site must not appear:\n{report}"
        );
    }
}

/// `GetField`, `SetField` and `NewObjectLit` sharing `FIELD_NO_SITE` each keep
/// their own miss counts and increment their own `IcKind` unfilled counter.
#[test]
fn shared_field_site_separates_get_set_and_literal_kinds() {
    let mut source = String::from("function mixed(o) {\n  var s = 0;\n");
    for _ in 0..255 {
        source.push_str("  s += o.p;\n");
    }
    source.push_str(
        "  for (var i = 0; i < 3; i++) s += o.hot;\n\
           for (var j = 0; j < 2; j++) o.written = j;\n\
           var lit = { a: 1, b: 2 };\n\
           return s + o.written + lit.a;\n\
         }\n\
         var target = { p: 1, hot: 2, written: 0 };\n\
         print(mixed(target));\n",
    );

    let mut session = Session::new();
    let before = session.stats();
    assert_eq!(session.run(&source), "263\n");
    let after = session.stats();

    if let (Some(before), Some(after)) = (before.as_ref(), after.as_ref()) {
        // `o.hot` x3 plus `o.written` x1 plus `lit.a` x1 = 5 unfilled GetField misses;
        // `o.written = j` x2 = 2 unfilled SetField misses;
        // `{ a: 1, b: 2 }` x1 = 1 unfilled NewObjectLit miss.
        assert_eq!(
            after.unfilled[IcKind::Get as usize] - before.unfilled[IcKind::Get as usize],
            5
        );
        assert_eq!(
            after.unfilled[IcKind::Set as usize] - before.unfilled[IcKind::Set as usize],
            2
        );
        assert_eq!(
            after.unfilled[IcKind::Literal as usize] - before.unfilled[IcKind::Literal as usize],
            1
        );
    }

    if let Some(report) = session.runtime.ic_report(300) {
        let hot = report
            .lines()
            .find(|line| line.contains("mixed @") && line.ends_with(" GetField hot"))
            .unwrap_or_else(|| panic!("missing GetField hot:\n{report}"));
        let written = report
            .lines()
            .find(|line| line.contains("mixed @") && line.ends_with(" SetField written"))
            .unwrap_or_else(|| panic!("missing SetField written:\n{report}"));
        let lit = report
            .lines()
            .find(|line| line.contains("mixed @") && line.contains(" NewObjectLit"))
            .unwrap_or_else(|| panic!("missing NewObjectLit:\n{report}"));
        assert!(hot.contains("3 misses"), "got `{hot}`");
        assert!(written.contains("2 misses"), "got `{written}`");
        assert!(lit.contains("1 misses"), "got `{lit}`");
    }
}

/// Sweeping a dynamic unit clears its recorded per-instruction misses so a
/// later dynamic unit reusing the same `CodeUnitId` slot starts clean.
#[test]
fn swept_dynamic_unit_clears_its_ic_report_misses() {
    let mut session = Session::new();
    session
        .runtime
        .set_compiler(crate::engine::api::core::compile::compile_for_core);
    let mut dynamic_body = String::from("var s = 0; ");
    for _ in 0..255 {
        dynamic_body.push_str("s += o.p; ");
    }
    dynamic_body.push_str("for (var i = 0; i < 7; i++) s += o.stale_hot; return s;");

    let first_script = format!(
        "var fn1 = new Function('o', {dynamic_body:?});\n\
         print(fn1({{ p: 1, stale_hot: 2 }}));\n\
         fn1 = null;\n"
    );
    assert_eq!(session.run(&first_script), "269\n");

    if let Some(report) = session.runtime.ic_report(10) {
        assert!(
            report.contains("7 misses") && report.contains("stale_hot"),
            "expected dynamic unit misses before GC:\n{report}"
        );
    }

    session.runtime.run_gc();

    let second_script = "var fn2 = new Function('o', 'return o.fresh;');\n\
                         print(fn2({ fresh: 42 }));\n";
    assert_eq!(session.run(second_script), "42\n");

    if let Some(report) = session.runtime.ic_report(20) {
        assert!(
            !report.contains("stale_hot") && !report.contains("7 misses"),
            "swept dynamic unit's misses leaked after GC:\n{report}"
        );
        let fresh = report
            .lines()
            .find(|line| line.ends_with(" GetField fresh"))
            .unwrap_or_else(|| panic!("missing fresh in:\n{report}"));
        assert!(fresh.contains("1 misses"), "got `{fresh}`");
    }
}

fn global_slots_len(session: &mut Session, name: &str) -> u32 {
    let obj = session.global(name).as_object().expect("global object");
    session.runtime.heap().header(obj).slots().len
}

/// Stable 0-, 1-, and 2-field constructors shrink below `MIN_OPEN_SLOTS` (4)
/// after warmup to exact power-of-two slot ranges (0, 1, 2).
#[test]
fn f02_shrinks_stable_small_constructors_and_empty_ctor() {
    let mut session = Session::new();
    assert_eq!(
        session.run(
            "function Empty() {}
             function One(x) { this.x = x; }
             function Pair(a, b) { this.a = a; this.b = b; }
             function makeEmpty() { return new Empty(); }
             function makeOne(x) { return new One(x); }
             function makePair(a, b) { return new Pair(a, b); }
             var e, o, p;
             for (var i = 0; i < 12; i++) {
               e = makeEmpty();
               o = makeOne(i);
               p = makePair(i, i + 1);
             }
             print(o.x, p.a, p.b);"
        ),
        "11 11 12\n"
    );
    assert_eq!(global_slots_len(&mut session, "e"), 0);
    assert_eq!(global_slots_len(&mut session, "o"), 1);
    assert_eq!(global_slots_len(&mut session, "p"), 2);
    assert_eq!(
        session
            .entry(session.site("makeEmpty", Opcode::New, 0))
            .construct_slots(),
        0
    );
    assert_eq!(
        session
            .entry(session.site("makeOne", Opcode::New, 0))
            .construct_slots(),
        1
    );
    assert_eq!(
        session
            .entry(session.site("makePair", Opcode::New, 0))
            .construct_slots(),
        2
    );
}

/// Post-constructor property additions:
/// - Splay-like (`ctor=2`, post `left`/`right` -> 4) stays at 4 with 0 SetField misses.
/// - UnionFind-like (`ctor=0`, post 4 fields -> 4) stays at 4.
/// - SimpleLoop-like (`ctor=8`, linear post 9th field -> 9) upgrades to 16 slots.
/// - Delayed phase-2 post-ctor addition upgrades a shrunk 1-slot site cleanly.
#[test]
fn f02_preserves_post_constructor_slots_and_learns_linear_extension() {
    let mut session = Session::new();
    assert_eq!(
        session.run(
            "function Node(k, v) { this.key = k; this.value = v; }
             function makeNode(k, v) {
               var n = new Node(k, v);
               if ((k & 1) === 0) { n.left = null; n.right = null; }
               else { n.right = null; n.left = null; }
               return n;
             }
             function UF() {}
             function makeUF(i) {
               var u = new UF();
               u.p = u; u.bb = i; u.dfs = i; u.loop = null;
               return u;
             }
             function Loop8(x) {
               this.a = x; this.b = x; this.c = x; this.d = x;
               this.e = x; this.f = x; this.g = x; this.h = x;
             }
             function makeLoop(x) {
               var l = new Loop8(x);
               l.counter = x;
               return l;
             }
             function Phased(x) { this.x = x; }
             function makePhased(x) { return new Phased(x); }
             var n, nEven, u, l, ph;
             for (var i = 0; i < 16; i++) {
               n = makeNode(i, i);
               if ((i & 1) === 0) nEven = n;
               u = makeUF(i);
               l = makeLoop(i);
               ph = makePhased(i);
             }
             print(n.key, u.dfs, l.counter, ph.x);"
        ),
        "15 15 15 15\n"
    );
    assert_eq!(global_slots_len(&mut session, "n"), 4);
    assert_eq!(global_slots_len(&mut session, "u"), 4);
    assert_eq!(global_slots_len(&mut session, "l"), 16);
    assert_eq!(global_slots_len(&mut session, "ph"), 1);

    // Steady-state calls on Node and Loop8 must incur zero SetField misses.
    let before = session.stats();
    assert_eq!(
        session.run("n = makeNode(100, 1); l = makeLoop(100); print(n.key, l.counter);"),
        "100 100\n"
    );
    let after = session.stats();
    counted(misses(&before, &after, IcKind::Set), |count| count == 0);

    // Phase-2 post-ctor addition on a shrunk 1-slot site upgrades the next call to 2 slots.
    assert_eq!(
        session.run(
            "ph.extra = 99; var ph2 = makePhased(200); ph2.extra = 100; print(ph2.x, ph2.extra);"
        ),
        "200 100\n"
    );
    assert_eq!(global_slots_len(&mut session, "ph2"), 2);
}

/// Polymorphic same-shape constructors, one-time constructor replacement, and
/// alternating shapes inside one constructor all converge or fall back safely.
#[test]
fn f02_handles_polymorphic_same_shape_replacement_and_alternating_shapes() {
    let mut session = Session::new();
    assert_eq!(
        session.run(
            "function SmallA() { this.x = 1; }
             function BigB() { this.a=1; this.b=2; this.c=3; this.d=4; this.e=5; this.f=6; this.g=7; this.h=8; }
             function Alt(big) {
               this.a = 1;
               if (big) { this.b=2; this.c=3; this.d=4; this.e=5; this.f=6; }
             }
             function poly(C) { return new C(); }
             function replace(C) { return new C(); }
             function makeAlt(b) { return new Alt(b); }
             var pa, pb, ra, rb, altSmall, altBig;
             for (var i = 0; i < 20; i++) {
               pa = poly(SmallA);
               pb = poly(BigB);
               altSmall = makeAlt(false);
               altBig = makeAlt(true);
             }
             for (var j = 0; j < 12; j++) ra = replace(SmallA);
             var raCap = 0;
             for (var k = 0; k < 12; k++) rb = replace(BigB);
             print(pa.x, pb.h, ra.x, rb.h, altSmall.a, altBig.f);"
        ),
        "1 8 1 8 1 6\n"
    );
    // Polymorphic same-shape site must not leak BigB's 8 slots onto SmallA.
    assert_eq!(global_slots_len(&mut session, "pa"), 4);
    assert_eq!(global_slots_len(&mut session, "pb"), 8);
    // One-time replacement re-learned BigB's 8 slots cleanly.
    assert_eq!(global_slots_len(&mut session, "rb"), 8);
    // Alternating constructor holds the safe max (8) without thrashing.
    assert_eq!(global_slots_len(&mut session, "altSmall"), 8);
    assert_eq!(global_slots_len(&mut session, "altBig"), 8);
}

/// Covers `super()` / `new.target`, inheritance (`Derived1` vs `Derived3`),
/// `Object.setPrototypeOf` on subclass and `this`, `C.prototype` replacement,
/// `Reflect.construct`, and revoked-proxy `new.target`.
#[test]
fn f02_covers_super_new_target_inheritance_and_prototype_mutation() {
    let mut session = Session::new();
    assert_eq!(
        session.run(
            "class Base1 { constructor(v) { this.v = v; } }
             class BaseBig { constructor(v) { this.v=v; this.b=2; this.c=3; this.d=4; this.e=5; this.f=6; } }
             class Sub1 extends Base1 { constructor(v) { super(v); } }
             class Sub3 extends Base1 { constructor(v) { super(v); this.w = v + 1; this.z = v + 2; } }
             var s1, s3;
             for (var i = 0; i < 16; i++) {
               s1 = new Sub1(i);
               s3 = new Sub3(i);
             }
             // Mutate subclass prototype chain to a wider parent constructor.
             Object.setPrototypeOf(Sub1, BaseBig);
             var s1Wide = new Sub1(42);
             // Mutate C.prototype live after steady convergence.
             function MutProto(x) { this.x = x; }
             function makeMut(x) { return new MutProto(x); }
             var m1;
             for (var j = 0; j < 12; j++) m1 = makeMut(j);
             MutProto.prototype = { tag: 'v2' };
             var m2;
             for (var k = 0; k < 12; k++) m2 = makeMut(k);
             // Mutate `this` prototype inside constructor.
             var altProto = { mark: 7 };
             function SetThisProto(x) { this.x = x; Object.setPrototypeOf(this, altProto); }
             function makeSetThis(x) { return new SetThisProto(x); }
             var st;
             for (var n = 0; n < 12; n++) st = makeSetThis(n);
             // Reflect.construct + revoked proxy bound new.target.
             var rc = Reflect.construct(Base1, [9], Sub3);
             var rev = Proxy.revocable(function(){}, {});
             var boundRev = rev.proxy.bind();
             rev.revoke();
             var threwRevoked = false;
             try { Reflect.construct(Sub3, [1], boundRev); } catch (e) { threwRevoked = e instanceof TypeError; }
             print(s1.v, s3.z, s1Wide.f, m2.tag, st.mark, rc instanceof Sub3, threwRevoked);"
        ),
        "15 17 6 v2 7 true true\n"
    );
    assert_eq!(global_slots_len(&mut session, "s1"), 1);
    assert_eq!(global_slots_len(&mut session, "s3"), 4);
    assert_eq!(global_slots_len(&mut session, "s1Wide"), 8);
    assert_eq!(global_slots_len(&mut session, "m1"), 1);
    assert_eq!(global_slots_len(&mut session, "m2"), 1);
    assert_eq!(global_slots_len(&mut session, "st"), 4);
}

/// Covers alternative return objects, throwing constructors, Proxy and
/// reentrant nested `new`, and dictionary conversion (preserving E03).
#[test]
fn f02_covers_alt_return_throw_proxy_reentrancy_and_dictionary() {
    let mut session = Session::new();
    assert_eq!(
        session.run(
            "var altObj = { k: 99 };
             function AltRet(flag) {
               if (flag) return altObj;
               this.a = 1; this.b = 2; this.c = 3; this.d = 4; this.e = 5;
             }
             function makeAltRet(f) { return new AltRet(f); }
             for (var i = 0; i < 10; i++) makeAltRet(true);
             var realAlt = makeAltRet(false);

             function MaybeThrow(boom) {
               this.a = 1;
               if (boom) throw new Error('boom');
               this.b = 2; this.c = 3; this.d = 4;
             }
             function makeThrow(b) { return new MaybeThrow(b); }
             var caught = 0;
             for (var j = 0; j < 10; j++) {
               try { makeThrow(true); } catch (e) { caught++; }
             }
             var okThrow = makeThrow(false);

             // Reentrant nested `new` overwriting the same call site.
             var depth = 0, keepInner = null;
             function Outer() {
               this.a = 1;
               if (depth === 0) {
                 depth = 1;
                 var inner = invokeSite(InnerBig);
                 keepInner = inner;
                 this.innerH = inner.h;
                 depth = 0;
               }
             }
             function InnerBig() { this.a=1; this.b=2; this.c=3; this.d=4; this.e=5; this.f=6; this.g=7; this.h=8; }
             function invokeSite(C) { return new C(); }
             var re = invokeSite(Outer);

             // Proxy constructor.
             var P = new Proxy(function(x) { this.x = x; }, {
               construct(target, args, nt) { return Reflect.construct(target, args, nt); }
             });
             var px = new P(7);

             // Dictionary conversion inside constructor (delete) + E03 cached reads/writes.
             function DictCtor(x) { this.a = x; this.b = x + 1; delete this.a; this.c = x + 2; }
             function makeDict(x) { return new DictCtor(x); }
             var d, dsum = 0;
             for (var m = 0; m < 20; m++) {
               d = makeDict(m);
               dsum += d.b + d.c;
               d.b = m + 10;
               dsum += d.b;
             }
             print(realAlt.e, caught, okThrow.d, re.innerH, px.x, dsum);"
        ),
        "5 10 4 8 7 830\n"
    );
    assert_eq!(global_slots_len(&mut session, "okThrow"), 4);
    let d_obj = session.global("d").as_object().unwrap();
    assert!(session.runtime.heap().is_dictionary(d_obj));

    use oxide_core::vm::ic::{CONSTRUCT_UNSTABLE, CONSTRUCT_WARMUP};
    let alt_entry = session.entry(session.site("makeAltRet", Opcode::New, 0));
    assert_eq!(alt_entry.construct_state(), CONSTRUCT_UNSTABLE);
    let throw_entry = session.entry(session.site("makeThrow", Opcode::New, 0));
    assert_eq!(throw_entry.construct_state(), CONSTRUCT_WARMUP);
    assert_eq!(throw_entry.construct_resets(), 0);
    let dict_entry = session.entry(session.site("makeDict", Opcode::New, 0));
    assert_eq!(dict_entry.construct_state(), CONSTRUCT_UNSTABLE);
    let re_entry = session.entry(session.site("invokeSite", Opcode::New, 0));
    assert!(re_entry.is_filled());
    assert_eq!(re_entry.construct_state(), CONSTRUCT_WARMUP);
    assert_eq!(re_entry.construct_slots(), 8);

    // E03 dictionary property-read IC still hits on dictionary receivers created by DictCtor.
    assert_eq!(
        session.run(
            "function readDict(o) { return o.b + o.c; }
             var rs = 0;
             for (var r = 0; r < 10; r++) rs += readDict(d);
             print(rs);"
        ),
        "500\n"
    );
    let before = session.stats();
    assert_eq!(session.run("print(readDict(d));"), "50\n");
    let after = session.stats();
    counted(hits(&before, &after, IcKind::Get), |count| count >= 2);
}

/// Covers `super()` reentrancy across distinct `new.target`s and fixed
/// third-party `new.target` with `Object.setPrototypeOf` base swap (Finding 1).
#[test]
fn f02_guards_super_reentrancy_and_base_swap_identity() {
    use oxide_core::vm::ic::{CONSTRUCT_STEADY, CONSTRUCT_UNSTABLE};

    let mut session = Session::new();
    assert_eq!(
        session.run(
            "function X() {}
             function Y() {}
             class Base {
               constructor(reenter) {
                 this.a = 1;
                 if (reenter) {
                   this.nested = Reflect.construct(D, [0], Y);
                 }
               }
             }
             class BaseWide {
               constructor(reenter) {
                 this.a = 1; this.b = 2; this.c = 3; this.d = 4; this.e = 5; this.f = 6;
               }
             }
             class D extends Base {
               constructor(reenter) { super(reenter); }
             }
             class D2 extends Base {
               constructor(reenter) { super(reenter); }
             }
             // Reenter D's super() with distinct third-party new.target X -> Y.
             var rx = Reflect.construct(D, [1], X);
             // Also reenter D's super() with subclass new.target D2 -> D.
             class BaseSubRe {
               constructor(flag) {
                 this.x = 1;
                 if (flag) this.inner = new DSub(0);
               }
             }
             class DSub extends BaseSubRe {
               constructor(flag) { super(flag); }
             }
             class DSub2 extends BaseSubRe {
               constructor(flag) { super(flag); }
             }
             var rSub = Reflect.construct(DSub, [1], DSub2);
             var dSubStable;
             for (var i = 0; i < 12; i++) dSubStable = new DSub(0);
             // Converge normal `new D(0)` to 1 slot.
             var dNormal;
             for (var j = 0; j < 12; j++) dNormal = new D(0);
             // Fixed third-party new.target X after swapping D's base class.
             Object.setPrototypeOf(D, BaseWide);
             var rSwap = Reflect.construct(D, [0], X);
             print(rx instanceof X, rx.nested instanceof Y, rSub instanceof DSub2, rSub.inner instanceof DSub, dNormal.a, dSubStable.x, rSwap instanceof X, rSwap.f);"
        ),
        "true true true true 1 1 true 6\n"
    );
    assert_eq!(global_slots_len(&mut session, "dNormal"), 1);
    assert_eq!(global_slots_len(&mut session, "dSubStable"), 1);
    let dsub_entry = session.entry(session.site("DSub", Opcode::New, 0));
    assert_eq!(dsub_entry.construct_state(), CONSTRUCT_STEADY);
    assert_ne!(dsub_entry.construct_state(), CONSTRUCT_UNSTABLE);
    assert_eq!(dsub_entry.construct_slots(), 1);
}

/// Reproduces and verifies the `super()` `true -> false` reentrancy case:
/// outer `new D(true)` calls `super` (`target=D, ctor=B, is_super=true`),
/// which re-enters `Reflect.construct(D, [false], B)` at the same `D` `New`
/// site (`target=B, ctor=B, is_super=false`). Outer return must abandon
/// writeback instead of locking the inner `B` feedback into `UNSTABLE`, and
/// normal `new` inside a derived constructor must continue learning.
#[test]
fn f02_super_reentry_true_to_false_does_not_lock_inner_feedback() {
    use oxide_core::vm::ic::{CONSTRUCT_STEADY, CONSTRUCT_UNSTABLE, CONSTRUCT_WARMUP};

    let mut session = Session::new();
    assert_eq!(
        session.run(
            "class B {
               constructor(x) {
                 this.p = 1;
                 if (x) Reflect.construct(D, [false], B);
               }
             }
             class D extends B {
               constructor(x) { super(x); }
             }
             var BRef = B;
             var outer = new D(true);
             print(outer instanceof D, outer.p);"
        ),
        "true 1\n"
    );
    let d_site = session.site("D", Opcode::New, 0);
    let after_reentry = session.entry(d_site);
    let b_id = session.global("BRef").as_object().unwrap().index();
    assert_eq!(after_reentry.w2, b_id);
    assert_eq!(after_reentry.w1 >> 31, 0);
    assert_eq!(after_reentry.construct_state(), CONSTRUCT_WARMUP);
    assert_eq!(after_reentry.construct_resets(), 1);
    assert_ne!(after_reentry.w3, u32::MAX);

    // Repeating with `new.target = B` alone must converge cleanly to STEADY (1 slot).
    assert_eq!(
        session.run(
            "var bOnly;
             for (var i = 0; i < 16; i++) bOnly = Reflect.construct(D, [false], B);
             print(bOnly instanceof B, bOnly instanceof D, bOnly.p);"
        ),
        "true false 1\n"
    );
    let after_repeat = session.entry(d_site);
    assert_eq!(after_repeat.w2, b_id);
    assert_eq!(after_repeat.construct_state(), CONSTRUCT_STEADY);
    assert_eq!(after_repeat.construct_slots(), 1);
    assert_eq!(global_slots_len(&mut session, "bOnly"), 1);

    // Reverse `false -> true` reentrancy: outer `Reflect.construct(DR, [true], BR)`
    // (`is_super=false`) re-enters `new DR(false)` (`is_super=true`); outer return
    // must abandon writeback so inner `DR` converges to 1 slot.
    assert_eq!(
        session.run(
            "class BR {
               constructor(x) {
                 this.p = 1;
                 if (x) new DR(false);
               }
             }
             class DR extends BR {
               constructor(x) { super(x); }
             }
             var revOuter = Reflect.construct(DR, [true], BR);
             var drOnly;
             for (var r = 0; r < 16; r++) drOnly = new DR(false);
             print(revOuter instanceof BR, drOnly instanceof DR, drOnly.p);"
        ),
        "true true 1\n"
    );
    let dr_entry = session.entry(session.site("DR", Opcode::New, 0));
    assert_eq!(dr_entry.construct_state(), CONSTRUCT_STEADY);
    assert_ne!(dr_entry.construct_state(), CONSTRUCT_UNSTABLE);
    assert_eq!(dr_entry.construct_slots(), 1);
    assert_eq!(global_slots_len(&mut session, "drOnly"), 1);

    // Normal `new` inside a derived constructor must still converge to 1 slot.
    assert_eq!(
        session.run(
            "function Helper(v) { this.v = v; }
             class BaseN { constructor() { this.a = 1; } }
             class DerivedN extends BaseN {
               constructor(v) { super(); this.h = new Helper(v); }
             }
             var dn;
             for (var j = 0; j < 16; j++) dn = new DerivedN(j);
             print(dn.a, dn.h.v);"
        ),
        "1 15\n"
    );
    let dn_helper_site = session.site("DerivedN", Opcode::New, 1);
    let dn_helper_entry = session.entry(dn_helper_site);
    assert_eq!(dn_helper_entry.construct_state(), CONSTRUCT_STEADY);
    assert_eq!(dn_helper_entry.construct_slots(), 1);
}

/// Verifies O(1) receiver-only growth wake-up: growing or dictionary-converting
/// unrelated plain objects across 120 recursive frames (both outside and inside
/// an active constructor) never wakes or pollutes the constructor IC, while a
/// 120-frame helper growing the actual receiver still wakes and upgrades it,
/// and an escaped receiver from a thrown constructor clears its tag cleanly.
#[test]
fn f02_non_receiver_growth_at_deep_recursion_does_not_scan_or_pollute_construct() {
    use oxide_core::vm::ic::CONSTRUCT_STEADY;

    let mut session = Session::new();
    assert_eq!(
        session.run(
            "function growUnrelated(depth) {
               var o = {};
               o.a = 1; o.b = 2; o.c = 3; o.d = 4; o.e = 5;
               var d = { k: 1 };
               delete d.k;
               d.m = depth;
               return depth > 0 ? growUnrelated(depth - 1) + d.m : o.e;
             }
             // Deep non-receiver growth with no active constructor frame.
             var noCtorSum = growUnrelated(120);

             // Active steady 1-slot constructor calling 120-deep non-receiver growth.
             function SteadyOne(doDeep) {
               this.x = 1;
               if (doDeep) growUnrelated(120);
             }
             function makeSteadyOne(f) { return new SteadyOne(f); }
             var s1;
             for (var i = 0; i < 12; i++) s1 = makeSteadyOne(false);
             var sAfterUnrelated = makeSteadyOne(true);

             // 120-deep helper mutating the *actual* receiver must still wake and upgrade.
             function growReal(recv, depth) {
               if (depth > 0) return growReal(recv, depth - 1);
               recv.b = 2; recv.c = 3; recv.d = 4; recv.e = 5; recv.f = 6;
             }
             function DeepReal(expand) {
               this.a = 1;
               if (expand) growReal(this, 120);
             }
             function makeDeepReal(e) { return new DeepReal(e); }
             var drSmall;
             for (var j = 0; j < 12; j++) drSmall = makeDeepReal(false);
             var drWide1 = makeDeepReal(true);
             var drWide2 = makeDeepReal(true);

             // Escaped receiver from a throwing constructor must not wake a later
             // unrelated constructor at the same frame depth.
             var escaped = null;
             function ThrowEsc() { escaped = this; this.a = 1; throw new Error('esc'); }
             function runThrowEsc() { try { new ThrowEsc(); } catch (e) {} }
             runThrowEsc();
             function CleanAtSameDepth(growEsc) {
               this.x = 1;
               if (growEsc) {
                 escaped.b = 2; escaped.c = 3; escaped.d = 4; escaped.e = 5;
               }
             }
             function runClean(g) { return new CleanAtSameDepth(g); }
             for (var k = 0; k < 12; k++) runClean(false);
             var cleanObj = runClean(true);
             print(noCtorSum, sAfterUnrelated.x, drWide2.f, cleanObj.x);"
        ),
        "7265 1 6 1\n"
    );
    let steady_entry = session.entry(session.site("makeSteadyOne", Opcode::New, 0));
    assert_eq!(steady_entry.construct_state(), CONSTRUCT_STEADY);
    assert_eq!(steady_entry.construct_resets(), 0);
    assert_eq!(steady_entry.construct_slots(), 1);
    assert_eq!(global_slots_len(&mut session, "sAfterUnrelated"), 1);

    assert_eq!(global_slots_len(&mut session, "drSmall"), 1);
    assert_eq!(global_slots_len(&mut session, "drWide2"), 8);

    let clean_entry = session.entry(session.site("runClean", Opcode::New, 0));
    assert_eq!(clean_entry.construct_state(), CONSTRUCT_STEADY);
    assert_eq!(clean_entry.construct_resets(), 0);
    assert_eq!(clean_entry.construct_slots(), 1);
}

/// Documents and asserts the shared `Shape::subtree_meta` cross-site boundary:
/// a pure 8-field site sharing `end_shape` with an 8->9 site upgrades to 16
/// slots, continues allocating 16 while its IC and 8-field `end_shape` stay
/// live across GC (even after the 9-field child shape is collected), and drops
/// back to 8 slots once its own `end_shape` is collected and the IC is pruned.
#[test]
fn f02_shared_8_vs_8to9_end_shape_pre_and_post_gc_capacity() {
    let mut session = Session::new();
    assert_eq!(
        session.run(
            "function Loop8(x) {
               this.a = x; this.b = 1; this.c = 2; this.d = 3;
               this.e = 4; this.f = 5; this.g = 6; this.h = 7;
             }
             function makePure8(x) { return new Loop8(x); }
             function makeExt9(x) { var o = new Loop8(x); o.extra = x; return o; }
             var p8;
             for (var i = 0; i < 12; i++) p8 = makePure8(i);
             print(p8.h);"
        ),
        "7\n"
    );
    // Before any 8->9 transition exists, the pure 8-field site allocates 8 slots.
    assert_eq!(global_slots_len(&mut session, "p8"), 8);

    // Site B creates the 9th-field transition on the shared end_shape.
    assert_eq!(
        session.run(
            "var e9;
             for (var i = 0; i < 12; i++) e9 = makeExt9(i);
             var p16 = makePure8(99);
             print(e9.extra, p16.a);"
        ),
        "11 99\n"
    );
    assert_eq!(global_slots_len(&mut session, "e9"), 16);
    assert_eq!(global_slots_len(&mut session, "p16"), 16);

    // Drop all 9-field instances (keeping 8-field `p8`/`p16` alive) and collect:
    // the 9-field child dies and `end_shape.subtree_meta` resets to 8, but
    // `makePure8`'s surviving IC keeps `slots=9` (16 cap) because `sub_width <= slots`.
    assert_eq!(session.run("e9 = null; print('gc1');"), "gc1\n");
    session.runtime.run_gc();
    let pure8_site = session.site("makePure8", Opcode::New, 0);
    assert!(session.entry(pure8_site).is_filled());
    assert_eq!(session.entry(pure8_site).construct_slots(), 9);
    assert_eq!(
        session.run("var pAfterChildGc = makePure8(100); print(pAfterChildGc.a);"),
        "100\n"
    );
    assert_eq!(global_slots_len(&mut session, "pAfterChildGc"), 16);

    // Once all 8-field instances die too, GC collects `end_shape` and prunes
    // `makePure8`'s IC; re-warming converges back to 8 slots.
    assert_eq!(
        session.run("p8 = null; p16 = null; pAfterChildGc = null; print('gc2');"),
        "gc2\n"
    );
    session.runtime.run_gc();
    assert!(session.entry(pure8_site).is_empty());
    assert_eq!(
        session.run(
            "var pRecovered;
             for (var i = 0; i < 12; i++) pRecovered = makePure8(i);
             print(pRecovered.h);"
        ),
        "7\n"
    );
    assert_eq!(global_slots_len(&mut session, "pRecovered"), 8);
}

/// Covers recursive `new` at the same site (27 levels deep) so outer warmup
/// frames returning after inner convergence never reset the steady IC (Finding 2).
#[test]
fn f02_recursive_new_does_not_mistake_warmup_for_growth() {
    use oxide_core::vm::ic::CONSTRUCT_STEADY;

    let mut session = Session::new();
    assert_eq!(
        session.run(
            "function Rec(n) {
               this.x = n;
               if (n > 0) makeRec(n - 1);
             }
             function makeRec(n) { return new Rec(n); }
             var top = makeRec(27);
             var steady = makeRec(0);
             print(top.x, steady.x);"
        ),
        "27 0\n"
    );
    let entry = session.entry(session.site("makeRec", Opcode::New, 0));
    assert_eq!(entry.construct_state(), CONSTRUCT_STEADY);
    assert_eq!(entry.construct_resets(), 0);
    assert_eq!(entry.construct_slots(), 1);
    assert_eq!(global_slots_len(&mut session, "steady"), 1);
}

/// Covers deep helper chains (>4 frames), dictionary conversion inside a steady
/// constructor, upward slot raise while `CONSTRUCT_UNSTABLE`, and unclamped
/// `NewSpread` static hints > 128 (Finding 4).
#[test]
fn f02_wakes_deep_helpers_dictionary_unstable_raise_and_wide_spread() {
    use oxide_core::vm::ic::CONSTRUCT_UNSTABLE;

    let mut wide_fields = String::new();
    for i in 0..129 {
        wide_fields.push_str(&format!("this.p{i} = {i}; "));
    }
    let script = format!(
        "function h6(o) {{ o.b=2; o.c=3; o.d=4; o.e=5; o.f=6; }}
         function h5(o) {{ h6(o); }}
         function h4(o) {{ h5(o); }}
         function h3(o) {{ h4(o); }}
         function h2(o) {{ h3(o); }}
         function h1(o) {{ h2(o); }}
         function Deep(expand) {{
           this.a = 1;
           if (expand) h1(this);
         }}
         function makeDeep(e) {{ return new Deep(e); }}
         var dSmall;
         for (var i = 0; i < 12; i++) dSmall = makeDeep(false);
         var dWide = makeDeep(true);
         var dWide2 = makeDeep(true);

         // Steady 1-slot constructor later converts receiver to dictionary (delete).
         function LateDict(doDel) {{
           this.a = 1;
           if (doDel) {{ delete this.a; this.b = 2; }}
         }}
         function makeLateDict(d) {{ return new LateDict(d); }}
         for (var j = 0; j < 12; j++) makeLateDict(false);
         var ld = makeLateDict(true);

         // Already-UNSTABLE constructor later grows to 8 fields via helper.
         function addEight(o) {{ o.b=2; o.c=3; o.d=4; o.e=5; o.f=6; o.g=7; o.h=8; }}
         function UnstableGrow(mode) {{
           this.a = 1;
           if (mode === 1) this.b = 2;
           else if (mode === 2) addEight(this);
         }}
         function makeUnstable(m) {{ return new UnstableGrow(m); }}
         makeUnstable(0);
         makeUnstable(1);
         var uGrow1 = makeUnstable(2);
         var uGrow2 = makeUnstable(2);

         // No-feedback NewSpread with 129 direct `this` fields must keep >128 hint.
         function Wide129() {{ {wide_fields} }}
         var spreadArgs = [];
         var w129 = new Wide129(...spreadArgs);
         print(dSmall.a, dWide2.f, ld.b, uGrow2.h, w129.p128);"
    );

    let mut session = Session::new();
    assert_eq!(session.run(&script), "1 6 2 8 128\n");
    assert_eq!(global_slots_len(&mut session, "dSmall"), 1);
    assert_eq!(global_slots_len(&mut session, "dWide2"), 8);
    let late_dict_entry = session.entry(session.site("makeLateDict", Opcode::New, 0));
    assert_eq!(late_dict_entry.construct_state(), CONSTRUCT_UNSTABLE);
    let unstable_entry = session.entry(session.site("makeUnstable", Opcode::New, 0));
    assert_eq!(unstable_entry.construct_state(), CONSTRUCT_UNSTABLE);
    assert_eq!(unstable_entry.construct_slots(), 8);
    assert_eq!(global_slots_len(&mut session, "uGrow2"), 8);
    assert!(global_slots_len(&mut session, "w129") >= 129);
}

/// Covers post-GC actual ID reuse (verifying pruning before exact ObjectId /
/// ShapeId reuse), direct constructor-allocation OOM, and `low_memory()`.
#[test]
fn f02_handles_gc_id_reuse_oom_and_low_memory_mode() {
    use oxide_core::vm::ic::CONSTRUCT_STEADY;

    // 1. Exact numeric ObjectId & ShapeId reuse after GC pruning.
    let mut session = Session::new();
    session
        .runtime
        .set_compiler(crate::engine::api::core::compile::compile_for_core);
    assert_eq!(
        session.run(
            "function callCtor(C, x) { return new C(x); }
             var deadCtor = new Function('x', 'this.x = x;');
             var tmp;
             for (var i = 0; i < 12; i++) tmp = callCtor(deadCtor, i);
             print(tmp.x);"
        ),
        "11\n"
    );
    let site = session.site("callCtor", Opcode::New, 0);
    let before_entry = session.entry(site);
    assert_eq!(before_entry.construct_state(), CONSTRUCT_STEADY);
    let old_ctor_id = before_entry.w2;
    let old_end_shape_id = before_entry.w3;

    // Drop constructor and all instances, then GC: prune() must clear the IC.
    assert_eq!(
        session.run("deadCtor = null; tmp = null; print('ok');"),
        "ok\n"
    );
    session.runtime.run_gc();
    assert!(
        session.entry(site).is_empty(),
        "Construct IC must be pruned once its weak target/end_shape dies"
    );

    // Allocate plain objects + fresh functions so the freed ObjectId is
    // actually recycled by the arena freelist, then verify callCtor learns
    // the new 6-field constructor without stale-ID aliasing.
    assert_eq!(
        session.run(
            "var fresh = [];
             for (var k = 0; k < 256; k++) fresh.push({ k: k });
             var newCtor = new Function('x', 'this.a=x;this.b=2;this.c=3;this.d=4;this.e=5;this.f=6;');
             var reused = null;
             for (var k = 0; k < 16; k++) {
               reused = callCtor(newCtor, k);
               if (reused.f !== 6) throw new Error('corrupt');
             }
             print(reused.f);"
        ),
        "6\n"
    );
    // Confirm the arena actually handed back the freed ObjectId to a new object.
    let fresh_obj = session.global("fresh").as_object().unwrap();
    let new_ctor_obj = session.global("newCtor").as_object().unwrap();
    let mut reused_obj_id = new_ctor_obj.index() == old_ctor_id;
    for idx in 0..256u32 {
        if let Some(obj) = session
            .runtime
            .heap()
            .get_element(fresh_obj, idx)
            .as_object()
            && obj.index() == old_ctor_id
        {
            reused_obj_id = true;
            break;
        }
    }
    assert!(
        reused_obj_id,
        "expected GC to recycle freed ObjectId {old_ctor_id} into fresh allocations"
    );
    assert_eq!(global_slots_len(&mut session, "reused"), 8);
    let after_entry = session.entry(site);
    assert_eq!(after_entry.construct_state(), CONSTRUCT_STEADY);
    assert_eq!(after_entry.construct_slots(), 6);

    // 1b. Exact numeric ShapeId reuse after GC pruning: keep constructor alive,
    //     drop only its instances so leaf `end_shape` dies, verify `prune()`
    //     clears the IC, force the freed `ShapeId` to be recycled onto an
    //     unrelated object, and verify the site re-warms cleanly with no aliasing.
    assert_eq!(
        session.run(
            "function LiveCtor(x) { this.p1 = x; this.p2 = x + 1; }
             function makeLive(x) { return new LiveCtor(x); }
             var liveInst;
             for (var i = 0; i < 12; i++) liveInst = makeLive(i);
             print(liveInst.p2);"
        ),
        "12\n"
    );
    let live_site = session.site("makeLive", Opcode::New, 0);
    let live_before = session.entry(live_site);
    assert_eq!(live_before.construct_state(), CONSTRUCT_STEADY);
    let recycled_shape_target = live_before.w3;
    assert_eq!(session.run("liveInst = null; print('drop');"), "drop\n");
    session.runtime.run_gc();
    assert!(
        session.entry(live_site).is_empty(),
        "Construct IC must be pruned once its weak end_shape dies even if ctor stays live"
    );
    assert_eq!(
        session.run(
            "var shapeHolders = [];
             for (var s = 0; s < 128; s++) {
               var o = {};
               o['fresh_shape_' + s] = s;
               shapeHolders.push(o);
             }
             var afterShapeReuse;
             for (var i = 0; i < 12; i++) afterShapeReuse = makeLive(i);
             print(afterShapeReuse.p2);"
        ),
        "12\n"
    );
    let holders_obj = session.global("shapeHolders").as_object().unwrap();
    let mut reused_shape_id = false;
    for idx in 0..128u32 {
        if let Some(obj) = session
            .runtime
            .heap()
            .get_element(holders_obj, idx)
            .as_object()
            && session.runtime.heap().shape_of(obj).index() == recycled_shape_target
        {
            reused_shape_id = true;
            break;
        }
    }
    assert!(
        reused_shape_id,
        "expected GC to recycle freed ShapeId {recycled_shape_target} into fresh shapes"
    );
    assert_eq!(global_slots_len(&mut session, "afterShapeReuse"), 2);
    let live_after = session.entry(live_site);
    assert_eq!(live_after.construct_state(), CONSTRUCT_STEADY);
    assert_eq!(live_after.construct_slots(), 2);
    assert_ne!(old_end_shape_id, 0);

    // 2. Direct constructor-allocation OOM (no Array.push) under tight heap cap
    //    in low_memory() mode leaves the construct site intact and catchable.
    let mut capped = Runtime::with_config(oxide_core::RuntimeConfig::low_memory()).unwrap();
    capped.install_print().unwrap();
    capped.capture_output();
    let baseline_bytes = capped.heap().bytes();
    capped.heap_mut().gc_mut().limits.max_bytes = baseline_bytes + 48 * 1024;
    let lowered = lower_script(
        &mut capped,
        "function Node(next, x) { this.next = next; this.x = x; }
         function make(next, x) { return new Node(next, x); }
         var head = null, oom = false;
         try {
           for (var i = 0; i < 100000; i++) head = make(head, i);
         } catch (e) {
           oom = e instanceof InternalError;
         }
         head = null;
         var after = make(null, 77);
         print(oom, after.x);",
    )
    .unwrap();
    let handle = capped.hold(Value::object(lowered.function));
    capped.run_script(lowered.function).unwrap();
    capped.release(handle);
    assert_eq!(capped.take_output(), "true 77\n");
}
