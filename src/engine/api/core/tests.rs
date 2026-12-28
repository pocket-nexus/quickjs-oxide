//! The corpus (`core/tests/corpus`) through `Context::eval` prints what the
//! lowering's driver prints.

use std::cell::RefCell;
use std::rc::Rc;

use super::{EvalOptions, QjsHelpers, Runtime, RuntimeError, RuntimeOptions, Value};
use crate::engine::compiler::CompileOptions;
use crate::engine::compiler::backend::run_tests::{corpus, run_on_core};

#[derive(Default)]
struct Capture(Rc<RefCell<String>>);

impl super::Host for Capture {
    fn write(&mut self, _: oxide_core::host::Stream, text: &[u8]) {
        self.0.borrow_mut().push_str(&String::from_utf8_lossy(text));
    }
}

/// `source` through the API: `print` captured, the jobs drained, an
/// uncaught exception reported as `uncaught: <ToString>`.
fn run_api(source: &str) -> String {
    let output = Rc::default();
    let runtime = Runtime::with_host(Capture(Rc::clone(&output)), RuntimeOptions::default());
    let context = runtime.context();
    context.install_qjs_helpers(&QjsHelpers::default()).unwrap();
    let mut result = context.eval(source).map(drop);
    if result.is_ok() {
        result = runtime.run_jobs();
    }
    let mut text = output.borrow().clone();
    if let Err(error) = result {
        let RuntimeError::Exception(exception) = error else {
            panic!("not an exception: {error}");
        };
        let shown = context
            .to_js_string(&exception)
            .map_or_else(|_| "<unprintable>".to_owned(), |text| text.to_utf8_lossy());
        text.push_str(&format!("uncaught: {shown}\n"));
    }
    text
}

#[test]
fn the_corpus_prints_through_the_api_what_the_driver_prints() {
    let programs = corpus();
    assert_eq!(programs.len(), 50);
    let mut failures = Vec::new();
    for (name, source) in programs {
        let expected = run_on_core(&source);
        let actual = run_api(&source);
        if expected != actual {
            failures.push(format!(
                "==== {name}\n-- driver\n{expected}-- API\n{actual}"
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn transient_code_is_freed_once_nothing_names_it() {
    let runtime = Runtime::new();
    let context = runtime.context();
    runtime.run_gc().unwrap();
    let before = runtime.memory_report().unwrap().code;
    let transient = EvalOptions::default().transient();
    for i in 0..20 {
        let source = format!("(function () {{ return {{ k{i}: {i} }}; }})().k{i}");
        assert_eq!(
            context.eval_with_options(&source, &transient).unwrap(),
            Value::Int(i)
        );
    }
    let kept = context
        .compile_with_options(
            "(function () { return 'kept'; })()",
            &CompileOptions::default().transient(),
        )
        .unwrap();
    runtime.run_gc().unwrap();
    let after = runtime.memory_report().unwrap().code;
    assert_eq!(after.static_units, before.static_units);
    // Only the compiled script the embedder holds is left: its two units.
    assert_eq!(after.dynamic_units, before.dynamic_units + 2);
    let result = context.execute(&kept).unwrap();
    assert_eq!(
        context.to_js_string(&result).unwrap().to_utf8_lossy(),
        "kept"
    );
    drop(kept);
    runtime.run_gc().unwrap();
    assert_eq!(
        runtime.memory_report().unwrap().code.dynamic_units,
        before.dynamic_units
    );
    // Code compiled without the option lives as long as the runtime.
    context.eval("(function () { return 1; })()").unwrap();
    runtime.run_gc().unwrap();
    assert_eq!(
        runtime.memory_report().unwrap().code.static_units,
        before.static_units + 2
    );
}

#[test]
fn call_entry_keeps_static_and_dynamic_units_through_rewrites_and_construction() {
    let runtime = Runtime::new();
    if Runtime::GC_STRESS_AVAILABLE {
        runtime.set_gc_stress(Some(1)).unwrap();
    }
    let context = runtime.context();
    context
        .eval(
            "function staticStep(next, n) { return n ? next(staticStep, n - 1) + 1 : 1; }
             function StaticCtor(x) { this.x = x; this.target = new.target; }
             function sloppy() { return typeof this + ':' + this.valueOf(); }
             function strict() { 'use strict'; return this; }",
        )
        .unwrap();
    let transient = EvalOptions::default().transient();
    let result = context
        .eval_with_options(
            "(function () {
                function dynamicStep(next, n) { return n ? next(dynamicStep, n - 1) + 1 : 1; }
                function DynamicCtor(x) { this.x = x; this.target = new.target; }
                function collect(a, ...rest) { return a + rest.length + arguments.length; }
                class Derived extends StaticCtor {}
                var a = new StaticCtor(11);
                var b = new DynamicCtor(...[13]);
                var c = new Derived(...[17]);
                return staticStep(dynamicStep, 20) === 21
                    && dynamicStep(staticStep, 21) === 22
                    && sloppy.call(7) === 'object:7'
                    && (function temporary() { return temporary; }).call(7).name === 'temporary'
                    && strict.apply(null, []) === null
                    && Function.prototype.call.call(collect, null, 3, 4, 5) === 8
                    && collect(...[5, 6, 7, 8]) === 12
                    && a.x === 11 && a.target === StaticCtor
                    && b.x === 13 && b.target === DynamicCtor
                    && c.x === 17 && c.target === Derived;
             })()",
            &transient,
        )
        .unwrap();
    assert_eq!(result, Value::Bool(true));
}

#[test]
fn failed_call_entry_keeps_the_callers_handlers_and_code() {
    let runtime = Runtime::new();
    if Runtime::GC_STRESS_AVAILABLE {
        runtime.set_gc_stress(Some(1)).unwrap();
    }
    let context = runtime.context();
    context
        .eval("var notConstructor = () => 1; function staticThrow() { throw 23; }")
        .unwrap();
    let result = context
        .eval_with_options(
            "(function () {
                var caught = 0;
                try { staticThrow(); } catch (e) { caught += e; }
                try { new notConstructor(); } catch (e) { caught += e instanceof TypeError; }
                try { new notConstructor(...[]); } catch (e) { caught += e instanceof TypeError; }
                try { (0)(...[]); } catch (e) { caught += e instanceof TypeError; }
                return caught;
             })()",
            &EvalOptions::default().transient(),
        )
        .unwrap();
    assert_eq!(result, Value::Int(26));
}

#[test]
fn call_returns_restore_callers_after_native_calls_and_suspension() {
    assert_eq!(
        run_api(
            "function tailNative(n) { return Math.abs(n); }
             function tailConstruct(n) { return new Number(n); }
             function actual(a, b) { return [a, b, arguments.length].join(':'); }
             function* values(n) { yield n; return n + 1; }
             async function ready(n) { return n + 2; }
             function caller() {
                 var keep = { value: 19 };
                 var a = tailNative(-7);
                 var b = tailConstruct(11);
                 var c = actual(3, 5, 8, 13);
                 var it = values(17);
                 var d = it.next().value + it.next().value;
                 ready(23).then(function (e) { print(keep.value, a, b.valueOf(), c, d, e); });
             }
             caller();"
        ),
        "19 7 11 3:5:4 35 25\n"
    );
}

#[test]
fn element_hits_and_reentrant_misses_preserve_the_register_window() {
    assert_eq!(
        run_api(
            "function grow(n) { return n ? grow(n - 1) + 1 : 1; }
             var bump = (function () { var n = 0; return function () { return ++n; }; })();
             var written = 0;
             Object.defineProperty(Array.prototype, '1', {
                 configurable: true,
                 get: function () { bump(); return grow(600); },
                 set: function (v) { bump(); written = v + grow(400); }
             });
             var a = [2, , 4];
             a[1] = 5;
             var total = a[0] + a[1] + a[2];
             delete Array.prototype[1];
             var t = new Int16Array(2);
             t[0] = 7;
             t[1] = { valueOf: function () { return grow(700); } };
             function mapped(x) { arguments[0] = 3; return x; }
             print(total, written, t[0], t[1], mapped(9), bump());"
        ),
        "607 406 7 701 3 3\n"
    );
}

#[test]
fn short_calls_publish_at_the_first_unexecuted_operation() {
    let runtime = Runtime::new();
    if Runtime::GC_STRESS_AVAILABLE {
        runtime.set_gc_stress(Some(1)).unwrap();
    }
    let result = runtime
        .context()
        .eval(
            "function grow(n) { return n ? grow(n - 1) + 1 : 1; }
         function read(o) { return o.x; }
         function step(o) { o.n++; return o.x; }
         function store(o, x) { o.n++; o.x = x; }
         function add(o, x) { o.n++; return x + 1; }
         function callback(o, f) { o.n++; return f(); }
         var o = { n: 0, x: 3 }, ok = true;
         for (var i = 0; i < 20; ++i) {
             ok = ok && read(o) === i + 3 && step(o) === i + 3;
             store(o, i + 4);
             ok = ok && add(o, i) === i + 1;
         }
         var seen = 0;
         Object.defineProperty(o, 'x', {
             configurable: true,
             get: function () { ++seen; return grow(400); },
             set: function (v) { seen += v + grow(300); }
         });
         ok = ok && step(o) === 401 && seen === 1;
         store(o, 7);
         ok = ok && seen === 309;
         ok = ok && add(o, { valueOf: function () { return grow(200); } }) === 202;
         ok = ok && callback(o, function () { return grow(100); }) === 101;
         Object.defineProperty(o, 'x', { get: function () { throw 17; } });
         try { step(o); } catch (e) { ok = ok && e === 17; }
         ok && o.n === 65;",
        )
        .unwrap();
    assert_eq!(result, Value::Bool(true));
}

#[test]
fn short_calls_keep_numeric_identity_and_receiver_semantics() {
    assert_eq!(
        run_api(
            "function id(x) { return x; }
             function sum(x, y) { return x + y; }
             function sub(x, y) { return x - y; }
             function lt(x, y) { return x < y; }
             function eq(x, y) { return x === y; }
             function choose(x, y) { return x ? x : y; }
             function receiver() { 'use strict'; return this; }
             function self() { return self; }
             var a = {}, b = {};
             print(1 / id(-0), sum(2147483647, 1), sub(-2147483648, 1),
                 sum('a', 2), lt(NaN, 1), eq(a, a), eq(a, b),
                 eq('ab', ['a', 'b'].join('')), eq(1n, BigInt('1')),
                 choose('', 7), choose(NaN, 9), receiver.call(null), self() === self);"
        ),
        "-Infinity 2147483648 -2147483649 a2 false true false true true 7 9 null true\n"
    );
}

#[test]
fn calls_follow_replaced_collected_and_dynamic_functions() {
    let runtime = Runtime::new();
    if Runtime::GC_STRESS_AVAILABLE {
        runtime.set_gc_stress(Some(1)).unwrap();
    }
    let context = runtime.context();
    let result = context
        .eval(
            "function apply(f, x) { return f(x); }
         function method(o, x) { return o.f(x); }
         function make(n) { return function (x) { return n + x; }; }
         var o = { f: make(0) }, ok = true;
         for (var n = 0; n < 60; ++n) {
             var f = make(n); o.f = f;
             for (var i = 0; i < 4; ++i) {
                 ok = ok && apply(f, i) === n + i && method(o, i) === n + i;
             }
             o.f = Math.abs;
             ok = ok && apply(Math.abs, -n) === n && method(o, -n) === n;
             o.f = Function('x', 'return x + 2');
             ok = ok && method(o, n) === n + 2;
             try { apply({}, n); ok = false; } catch (e) { ok = ok && e instanceof TypeError; }
         }
         ok;",
        )
        .unwrap();
    assert_eq!(result, Value::Bool(true));
}

#[test]
fn planned_reads_and_writes_miss_before_observable_callbacks() {
    let runtime = Runtime::new();
    if Runtime::GC_STRESS_AVAILABLE {
        runtime.set_gc_stress(Some(1)).unwrap();
    }
    let result = runtime.context().eval(
        "var Mode = { none: 0 };
         function active(o) { return o.x !== Mode.none; }
         function clear(o) { o.x = Mode.none; }
         function mark(o) { o.x = false; }
         function set(o, v) { o.x = v; }
         function at(o, i) { return o.a[i]; }
         var o = { x: 1, a: [3, 5] }, ok = true, seen = 0;
         for (var i = 0; i < 20; ++i) {
             set(o, 1); ok = ok && active(o) && at(o, 1) === 5;
             clear(o); ok = ok && !active(o);
             mark(o); ok = ok && o.x === false;
         }
         Mode.none = 2; clear(o); ok = ok && o.x === 2;
         Object.defineProperty(o, 'x', { set: function (v) { ++seen; }, configurable: true });
         set(o, 7); clear(o); mark(o);
         ok = ok && seen === 3;
         Object.defineProperty(Mode, 'none', { get: function () { ++seen; return 9; } });
         clear(o); ok = ok && seen === 5;
         Object.defineProperty(Array.prototype, '1', { get: function () { ++seen; return 11; }, configurable: true });
         delete o.a[1]; ok = ok && at(o, 1) === 11 && seen === 6;
         delete Array.prototype[1]; o.a.length = 1;
         ok && at(o, 1) === undefined;"
    ).unwrap();
    assert_eq!(result, Value::Bool(true));
}

#[test]
fn planned_field_choices_read_only_the_selected_branch() {
    let runtime = Runtime::new();
    if Runtime::GC_STRESS_AVAILABLE {
        runtime.set_gc_stress(Some(1)).unwrap();
    }
    let result = runtime
        .context()
        .eval(
            "var Mode = { value: 1 }, o = { k: 0, a: 3, b: 5 }, seen = 0, ok = true;
         function pick(o) { return o.k == Mode.value ? o.a : o.b; }
         for (var i = 0; i < 20; ++i) {
             o.k = 0; ok = ok && pick(o) === 5;
             o.k = 1; ok = ok && pick(o) === 3;
         }
         Object.defineProperty(o, 'a', { get: function () { ++seen; return 17; } });
         o.k = 0; ok = ok && pick(o) === 5 && seen === 0;
         o.k = 1; ok = ok && pick(o) === 17 && seen === 1;
         Mode.value = { valueOf: function () { ++seen; return 1; } };
         ok = ok && pick(o) === 17 && seen === 3;
         Object.defineProperty(Mode, 'value', { get: function () { ++seen; return 0; } });
         ok && pick(o) === 5 && seen === 4;",
        )
        .unwrap();
    assert_eq!(result, Value::Bool(true));
}

#[test]
fn conditional_backedges_poll_numeric_and_truthiness_loops() {
    struct Stop;
    impl super::Host for Stop {
        fn interrupt(&mut self) -> bool {
            true
        }
    }
    for source in [
        "function f(n) { for(var i=0;i<n;i++) {} return i; } f(3000)",
        "function f(n,s) { for(var i=0;i<n;i+=s) {} return i; } f(3000,1)",
        "function f(n) { for(var i=0;i<n;i+=1) {} return i; } f(3000)",
        "function f(n) { var x; for(var i=0;i<n;) { i++; x=i*i; } return x; } f(3000)",
        "function f(n) { while(n) --n; return n; } f(3000)",
        "function f(n) { var i=0,done=false; while(!done) { i++; done=i>=n; } return i; } f(3000)",
    ] {
        let runtime = Runtime::with_host(Stop, RuntimeOptions::default());
        assert_eq!(
            runtime.context().eval(source),
            Err(RuntimeError::Interrupted),
            "{source}"
        );
    }
}

#[test]
fn planned_bit_tests_keep_short_circuit_reads_and_coercions() {
    let runtime = Runtime::new();
    if Runtime::GC_STRESS_AVAILABLE {
        runtime.set_gc_stress(Some(1)).unwrap();
    }
    let result = runtime
        .context()
        .eval(
            "globalThis.BITS_MASK=4; globalThis.BITS_TARGET=2;
         var reads=0, conversions=0;
         function ready() { return (this.bits & BITS_MASK)!==0 || this.other===BITS_TARGET; }
         var o={bits:0,other:2,ready:ready},ok=true;
         for(var i=0;i<30;i++) {
             o.bits=i&7;o.other=i&3;
             ok=ok&&o.ready()===(((i&7)&4)!==0||(i&3)===2);
         }
         Object.defineProperty(o,'other',{get:function(){ ++reads; return 2; }});
         Object.defineProperty(globalThis,'BITS_TARGET',{get:function(){ ++reads; return 2; }});
         o.bits=4; ok=ok&&o.ready()&&reads===0;
         o.bits=0; ok=ok&&o.ready()&&reads===2;
         BITS_MASK={valueOf:function(){ ++conversions; return 4; }};
         o.bits=4; ok=ok&&o.ready()&&conversions===1&&reads===2;
         o.bits=0; ok&&o.ready()&&conversions===2&&reads===4;",
        )
        .unwrap();
    assert_eq!(result, Value::Bool(true));
}

#[test]
fn planned_bit_updates_fall_back_before_any_observable_write() {
    let runtime = Runtime::new();
    if Runtime::GC_STRESS_AVAILABLE {
        runtime.set_gc_stress(Some(1)).unwrap();
    }
    let result = runtime.context().eval(
        "globalThis.BITS_MASK=4;
         var reads=0,writes=0,conversions=0,stored=0;
         function update() { 'use strict'; this.bits=this.bits|BITS_MASK; }
         function grow(n) { return n?grow(n-1)+1:1; }
         var o={bits:0,update:update},ok=true;
         for(var i=0;i<30;i++) { o.bits=i; o.update(); ok=ok&&o.bits===(i|4); }
         Object.defineProperty(o,'bits',{get:function(){ ++reads; return stored; },set:function(v){ ++writes; stored=v; },configurable:true});
         o.update(); ok=ok&&reads===1&&writes===1&&stored===4;
         BITS_MASK={valueOf:function(){ ++conversions; grow(400); return 8; }};
         o.update(); ok=ok&&reads===2&&writes===2&&conversions===1&&stored===12;
         Object.defineProperty(o,'bits',{value:1,writable:false});
         var threw=false;
         try { o.update(); } catch(e) { threw=e instanceof TypeError; }
         ok&&threw&&conversions===2&&writes===2&&o.bits===1;"
    ).unwrap();
    assert_eq!(result, Value::Bool(true));
}

#[test]
fn planned_bit_updates_preserve_unsigned_results_and_shift_counts() {
    let runtime = Runtime::new();
    let result = runtime
        .context()
        .eval(
            "globalThis.BITS_SHIFT=1;
         function shl() { this.bits=this.bits<<BITS_SHIFT; }
         function sar() { this.bits=this.bits>>BITS_SHIFT; }
         function shr() { this.bits=this.bits>>>BITS_SHIFT; }
         function xor() { this.bits=this.bits^BITS_SHIFT; }
         var o={bits:0,shl:shl,sar:sar,shr:shr,xor:xor},ok=true;
         for(var i=0;i<30;i++) {
             o.bits=-1; o.shr(); ok=ok&&o.bits===2147483647;
             o.bits=-2; o.sar(); ok=ok&&o.bits===-1;
             o.bits=1073741824; o.shl(); ok=ok&&o.bits===-2147483648;
             o.bits=7; o.xor(); ok=ok&&o.bits===6;
         }
         BITS_SHIFT=0; o.bits=-1; o.shr(); ok=ok&&o.bits===4294967295;
         BITS_SHIFT=33; o.shr(); ok=ok&&o.bits===2147483647;
         BITS_SHIFT=-1; o.bits=1; o.shl(); ok&&o.bits===-2147483648;",
        )
        .unwrap();
    assert_eq!(result, Value::Bool(true));
}

#[test]
fn delegated_read_plans_follow_live_methods_and_fall_back_before_callbacks() {
    let runtime = Runtime::new();
    if Runtime::GC_STRESS_AVAILABLE {
        runtime.set_gc_stress(Some(1)).unwrap();
    }
    let result = runtime.context().eval(
        "function size(){return this.a.length;}
         function at(i){return this.a[i];}
         function forwardSize(){return this.inner.size();}
         function forwardAt(i){return this.inner.at(i);}
         function grow(n){return n?grow(n-1)+1:1;}
         var leaf={a:[11,17],size:size,at:at},p={inner:leaf,size:forwardSize,at:forwardAt},ok=true,seen=0;
         for(var i=0;i<30;i++) { ok=ok&&p.size()===2&&p.at(1)===17&&p.at()===undefined; }
         Object.defineProperty(leaf,'a',{get:function(){++seen;grow(400);return [19,23];},configurable:true});
         ok=ok&&p.at(1)===23&&seen===1&&p.size()===2&&seen===2;
         Object.defineProperty(leaf,'a',{value:[29,31],writable:true});
         leaf.at=Function('i','return this.a[i]+1');
         ok=ok&&p.at(1)===32;
         leaf.at=Array.prototype.at; leaf[0]=37; leaf.length=1;
         ok=ok&&p.at(0)===37;
         leaf.at=at.bind({a:[41]}); ok=ok&&p.at(0)===41;
         leaf.at=at;
         var other={a:[43],at:at,size:size};
         Object.defineProperty(leaf,'at',{get:function(){++seen;grow(400);p.inner=other;return at;}});
         ok=ok&&p.at(0)===29&&seen===3&&p.at(0)===43;
         delete other.a[0];
         Object.defineProperty(Array.prototype,'0',{get:function(){++seen;return 47;},configurable:true});
         var hole=p.at(0);delete Array.prototype[0];
         ok&&hole===47&&seen===4;"
    ).unwrap();
    assert_eq!(result, Value::Bool(true));
}

#[test]
fn delegated_read_calls_poll_without_loop_backedges() {
    struct Stop;
    impl super::Host for Stop {
        fn interrupt(&mut self) -> bool {
            true
        }
    }
    let runtime = Runtime::with_host(Stop, RuntimeOptions::default());
    let source = "var leaf={a:[3],at:function(i){return this.a[i];}};
                  var p={inner:leaf,at:function(i){return this.inner.at(i);}};"
        .to_owned()
        + &"p.at(0);".repeat(2000);
    assert_eq!(
        runtime.context().eval(&source),
        Err(RuntimeError::Interrupted)
    );
}

#[test]
fn planned_transfers_commit_once_after_selector_and_property_guards() {
    let runtime = Runtime::new();
    if Runtime::GC_STRESS_AVAILABLE {
        runtime.set_gc_stress(Some(1)).unwrap();
    }
    let result = runtime.context().eval(
        "var Mode={forward:1},reads=0,writes=0,coercions=0,stored;
         function output(){return this.direction==Mode.forward?this.out:this.inputObject;}
         function input(){return this.direction==Mode.forward?this.inputObject:this.out;}
         function execute(){'use strict';this.output().value=this.input().value;}
         function grow(n){return n?grow(n-1)+1:1;}
         var x={tag:7},a={value:x},b={value:x};
         var p={direction:1,inputObject:a,out:b,input:input,output:output,execute:execute},ok=true;
         for(var i=0;i<30;i++) {
             p.direction=i&1;
             if(p.direction){a.value=i;b.value=-1;}else{b.value=i;a.value=-1;}
             p.execute();ok=ok&&a.value===i&&b.value===i;
         }
         p.direction=1;a.value=x;b.value=null;p.execute();ok=ok&&b.value===x;
         Object.defineProperty(a,'value',{get:function(){++reads;grow(300);return x;},configurable:true});
         Object.defineProperty(b,'value',{set:function(v){++writes;stored=v;},configurable:true});
         p.execute();ok=ok&&reads===1&&writes===1&&stored===x;
         Mode.forward={valueOf:function(){++coercions;grow(300);return 1;}};
         p.execute();ok=ok&&reads===2&&writes===2&&coercions===2;
         Object.defineProperty(b,'value',{value:0,writable:false});
         var threw=false;try{p.execute();}catch(e){threw=e instanceof TypeError;}
         ok&&threw&&reads===3&&writes===2&&coercions===4&&b.value===0;"
    ).unwrap();
    assert_eq!(result, Value::Bool(true));
}

#[test]
fn planned_transfers_preserve_method_lookup_order_and_live_replacements() {
    let runtime = Runtime::new();
    if Runtime::GC_STRESS_AVAILABLE {
        runtime.set_gc_stress(Some(1)).unwrap();
    }
    let result = runtime.context().eval(
        "var Mode={forward:1},seen=0;
         function output(){return this.direction==Mode.forward?this.out:this.inputObject;}
         function input(){return this.direction==Mode.forward?this.inputObject:this.out;}
         function execute(){this.output().value=this.input().value;}
         var a={value:13},b={value:7};
         var p={direction:1,inputObject:a,out:b,input:input,output:output,execute:execute},ok=true;
         for(var i=0;i<30;i++){p.execute();ok=ok&&b.value===13;}
         b.value=7;
         Object.defineProperty(p,'input',{get:function(){++seen;p.direction=0;return input;},configurable:true});
         p.execute();ok=ok&&seen===1&&b.value===7&&a.value===13;
         Object.defineProperty(p,'input',{value:Function('return this.inputObject'),writable:true});
         p.direction=1;p.execute();ok=ok&&b.value===13;
         p.input=input.bind({direction:1,inputObject:{value:17},out:b});
         p.execute();ok&&b.value===17;"
    ).unwrap();
    assert_eq!(result, Value::Bool(true));
}

#[test]
fn arithmetic_comparisons_complete_each_conversion_once() {
    let runtime = Runtime::new();
    if Runtime::GC_STRESS_AVAILABLE {
        runtime.set_gc_stress(Some(1)).unwrap();
    }
    let result = runtime
        .context()
        .eval(
            "function grow(n) { return n ? grow(n-1)+1 : 1; }
         function inc(n) { for(var i=0;i<n;i++) {} return i; }
         function add(n,s) { for(var i=0;i<n;i+=s) {} return i; }
         function imm(n) { for(var i=2147483646;i<n;i+=1) {} return i; }
         function text() { for(var i='';i<3;i+=1) {} return i; }
         function big() { for(var i=0n;i<3n;i++) {} return i; }
         var reads=0;
         var bound={valueOf:function(){ ++reads; grow(600); return 3; }};
         var step={valueOf:function(){ ++reads; grow(400); return 1; }};
         inc(bound)===3 && reads===4 && add(3,step)===3 && reads===7
             && imm(2147483650)===2147483650 && text()==='11' && big()===3n;",
        )
        .unwrap();
    assert_eq!(result, Value::Bool(true));
}

#[test]
fn read_only_call_plans_fall_back_on_accessor_invalidation_and_coercion() {
    let runtime = Runtime::new();
    if Runtime::GC_STRESS_AVAILABLE {
        runtime.set_gc_stress(Some(1)).unwrap();
    }
    let result = runtime
        .context()
        .eval(
            "function read(o) { return o.x; }
         function chain(o) { return o.x.y; }
         function less(a, b) { return a.x < b.x; }
         var proto = { x: 3 }, a = Object.create(proto), b = { x: 7 }, c = { x: { y: 11 } };
         var ok = true, reads = 0, conversions = 0;
         for (var i = 0; i < 20; ++i) { ok = ok && read(a) === 3 && chain(c) === 11 && less(a, b); }
         Object.defineProperty(proto, 'x', { get: function () { ++reads; return 5; } });
         ok = ok && read(a) === 5 && less(a, b) && reads === 2;
         b.x = { valueOf: function () { ++conversions; return 9; } };
         ok = ok && less(a, b) && reads === 3 && conversions === 1;
         Object.defineProperty(c.x, 'y', { get: function () { ++reads; throw 23; } });
         try { chain(c); ok = false; } catch (e) { ok = ok && e === 23; }
         ok && reads === 4;",
        )
        .unwrap();
    assert_eq!(result, Value::Bool(true));
}

fn assert_named_unit_opcodes(
    runtime: &Runtime,
    name: &str,
    expected: &[oxide_core::bytecode::Opcode],
) {
    // `register-stress` deliberately inserts `NewSpill`/`LoadSlot`/`StoreSlot`
    // into every function, which changes exact opcode sequences.
    #[cfg(feature = "register-stress")]
    {
        let _ = (runtime, name, expected);
    }
    #[cfg(not(feature = "register-stress"))]
    {
        let inner = runtime.shared.inner.borrow();
        let matches: Vec<Vec<oxide_core::bytecode::Opcode>> = inner
            .core
            .code()
            .units()
            .filter(|(_, unit)| unit.debug_name.as_ref() == name)
            .map(|(_, unit)| unit.instructions().map(|i| i.op).collect())
            .collect();
        assert!(
            matches.iter().any(|ops| ops.as_slice() == expected),
            "expected static unit `{name}` with opcodes {expected:?}, found {matches:?}"
        );
    }
}

fn ic_mono_and_fills(runtime: &Runtime) -> Option<([u64; 5], [u64; 5])> {
    let inner = runtime.shared.inner.borrow();
    let stats = inner.core.heap().ics().stats()?;
    Some((stats.mono_hits, stats.fills))
}

fn line_of(source: &str, needle: &str) -> usize {
    let matches: Vec<usize> = source
        .lines()
        .enumerate()
        .filter_map(|(idx, line)| line.contains(needle).then_some(idx + 1))
        .collect();
    assert_eq!(
        matches.len(),
        1,
        "expected exactly one line matching `{needle}`, found {matches:?}"
    );
    matches[0]
}

#[test]
fn call_plan_miss_fallback_recovers_after_method_replacement_and_isolates_sites() {
    use oxide_core::bytecode::Opcode::*;
    let runtime = Runtime::new();
    runtime.set_lazy_parsing(false); // Static units exercise the call-plan fast path.
    if Runtime::GC_STRESS_AVAILABLE {
        runtime.set_gc_stress(Some(1)).unwrap();
    }
    let result = runtime
        .context()
        .eval(
            "function Boxed(arr) { this.elms = arr; }
             Boxed.prototype.take = function take() { return this.elms.pop(); };
             function Plannable(v) { this.v = v; }
             Plannable.prototype.pop = function popField() { return this.v; };
             function siteA(b) { return b.take(); }
             function siteB(b) { return b.take(); }
             var failing = new Boxed([]);
             var working = new Boxed(new Plannable(7));
             var sum = 0;
             // Drive siteA through repeated misses on native Array.prototype.pop
             // while siteB calls the same Delegate callee with a plannable JS method.
             for (var i = 0; i < 600; ++i) {
               failing.elms.push(i & 3);
               sum += siteA(failing) + siteB(working);
             }
             // Swap failing.elms to a plannable object and verify siteA recovers.
             failing.elms = new Plannable(11);
             var recovered = 0;
             for (var j = 0; j < 400; ++j) {
               recovered += siteA(failing);
             }
             // Also verify target-switching between accessor and plain receivers.
             var getterCalls = 0;
             var acc = { get x() { ++getterCalls; return 5; } };
             var plain = { x: 2 };
             function readX(o) { return o.x; }
             var accSum = 0;
             for (var k = 0; k < 320; ++k) {
               accSum += readX(k < 200 ? acc : plain);
             }
             sum === (600 / 4) * (0 + 1 + 2 + 3) + 600 * 7
               && recovered === 400 * 11
               && getterCalls === 200
               && accSum === 200 * 5 + 120 * 2;",
        )
        .unwrap();
    assert_eq!(result, Value::Bool(true));
    assert_named_unit_opcodes(&runtime, "take", &[GetField, GetField, CallMethod, Return]);
    assert_named_unit_opcodes(&runtime, "popField", &[GetField, Return]);
    assert_named_unit_opcodes(&runtime, "readX", &[GetField, Return]);
}

#[test]
fn call_plan_merged_guards_preserve_replacement_accessors_proxies_and_write_once() {
    use oxide_core::bytecode::Opcode::*;
    use oxide_core::vm::ic::IcKind;
    let runtime = Runtime::new();
    runtime.set_lazy_parsing(false); // Static units exercise the call-plan fast path.
    if Runtime::GC_STRESS_AVAILABLE {
        runtime.set_gc_stress(Some(1)).unwrap();
    }
    let opts = EvalOptions::new("call-plan-guards.js");
    let setup = "\
var Dir = { FORWARD: 1, BACKWARD: -1 };
function Constraint(v1, v2, dir) {
  this.v1 = v1; this.v2 = v2; this.direction = dir;
}
Constraint.prototype.input = function selectInput() {
  return this.direction == Dir.FORWARD ? this.v1 : this.v2;
};
Constraint.prototype.output = function selectOutput() {
  return this.direction == Dir.FORWARD ? this.v2 : this.v1;
};
Constraint.prototype.execute = function execute() {
  this.output().value = this.input().value;
};
function callTwoExecutes(c1, c2) {
  c1.execute();
  c2.execute();
}
var MASK = 2;
function runChain(o) {
  o.step1();
  return o.step2();
}
var H = 4, S = 2, NOT_H = ~H;
function bitTest(o) {
  return (o.a & H) != 0 || o.b == S;
}
function Flag(s) { this.state = s; }
Flag.prototype.clear = function flagClear() {
  this.state = this.state & NOT_H;
};
var a = { value: 10 }, b = { value: 0 };
var c = new Constraint(a, b, Dir.FORWARD);
var bt = { a: 0, b: 2 };
var f = new Flag(7);
var chainObj = {
  state: 1,
  step1: function step1Xor() { this.state = this.state ^ MASK; },
  step2: function step2Read() { return this.state; }
};
// Warm all ICs once before measuring hot CallPlan hits.
function runTransferLoop() {
  for (var i = 0; i < 20; ++i) { a.value = i; c.execute(); }
  return b.value === 19;
}
function runUpdateLoop() {
  var okU = true;
  for (var i = 0; i < 20; ++i) { f.state = 7; f.clear(); okU = okU && f.state === 3; }
  return okU;
}
function runBitTestLoop() {
  var okB = true;
  for (var i = 0; i < 20; ++i) { okB = okB && bitTest(bt) === true; }
  return okB;
}
runTransferLoop();
runUpdateLoop();
runBitTestLoop();
runChain(chainObj);
";
    let exec_line = line_of(setup, "this.output().value = this.input().value;");
    let c1_line = line_of(setup, "c1.execute();");
    let c2_line = line_of(setup, "c2.execute();");
    let step1_line = line_of(setup, "o.step1();");
    let step2_line = line_of(setup, "return o.step2();");
    assert_eq!(c2_line, c1_line + 1);
    assert_eq!(step2_line, step1_line + 1);

    let ctx = runtime.context();
    ctx.eval_with_options(setup, &opts).unwrap();

    // Verify every optimized function compiled to the exact recognized CallPlan pattern
    // (in particular `flagClear` uses `NOT_H` so it matches the 4-instruction Update pattern
    // rather than emitting `BitNot`).
    assert_named_unit_opcodes(
        &runtime,
        "execute",
        &[
            GetField,
            Mov,
            CallMethod,
            GetField,
            Mov,
            CallMethod,
            GetField,
            SetField,
            ReturnUndefined,
        ],
    );
    assert_named_unit_opcodes(
        &runtime,
        "selectInput",
        &[
            GetField, GetGlobal, GetField, JNeq, GetField, Jmp, GetField, Return,
        ],
    );
    assert_named_unit_opcodes(
        &runtime,
        "selectOutput",
        &[
            GetField, GetGlobal, GetField, JNeq, GetField, Jmp, GetField, Return,
        ],
    );
    assert_named_unit_opcodes(
        &runtime,
        "bitTest",
        &[
            GetField, GetGlobal, BitAnd, LoadInt, Neq, JTrue, GetField, GetGlobal, Eq, Return,
        ],
    );
    assert_named_unit_opcodes(
        &runtime,
        "flagClear",
        &[GetField, GetGlobal, BitAnd, SetField, ReturnUndefined],
    );
    assert_named_unit_opcodes(
        &runtime,
        "step1Xor",
        &[GetField, GetGlobal, BitXor, SetField, ReturnUndefined],
    );

    // Measure hot CallPlan IC hits with zero new fills to prove the optimized paths ran.
    let before_transfer = ic_mono_and_fills(&runtime);
    assert_eq!(ctx.eval("runTransferLoop()").unwrap(), Value::Bool(true));
    if let (Some((m0, f0)), Some((m1, f1))) = (before_transfer, ic_mono_and_fills(&runtime)) {
        // Each Transfer(Select, Select) hit records 9 Get, 2 Global, 1 Set mono hits.
        assert!(m1[IcKind::Get as usize] - m0[IcKind::Get as usize] >= 20 * 9);
        assert!(m1[IcKind::Global as usize] - m0[IcKind::Global as usize] >= 20 * 2);
        assert!(m1[IcKind::Set as usize] - m0[IcKind::Set as usize] >= 20);
        assert_eq!(f1[IcKind::Get as usize], f0[IcKind::Get as usize]);
        assert_eq!(f1[IcKind::Set as usize], f0[IcKind::Set as usize]);
    }

    let before_update = ic_mono_and_fills(&runtime);
    assert_eq!(ctx.eval("runUpdateLoop()").unwrap(), Value::Bool(true));
    if let (Some((m0, f0)), Some((m1, f1))) = (before_update, ic_mono_and_fills(&runtime)) {
        assert!(m1[IcKind::Get as usize] - m0[IcKind::Get as usize] >= 20);
        assert!(m1[IcKind::Global as usize] - m0[IcKind::Global as usize] >= 20);
        assert!(m1[IcKind::Set as usize] - m0[IcKind::Set as usize] >= 20);
        assert_eq!(f1[IcKind::Get as usize], f0[IcKind::Get as usize]);
        assert_eq!(f1[IcKind::Set as usize], f0[IcKind::Set as usize]);
    }

    let before_bt = ic_mono_and_fills(&runtime);
    assert_eq!(ctx.eval("runBitTestLoop()").unwrap(), Value::Bool(true));
    if let (Some((m0, f0)), Some((m1, f1))) = (before_bt, ic_mono_and_fills(&runtime)) {
        assert!(m1[IcKind::Get as usize] - m0[IcKind::Get as usize] >= 20 * 2);
        assert!(m1[IcKind::Global as usize] - m0[IcKind::Global as usize] >= 20 * 2);
        assert_eq!(f1[IcKind::Get as usize], f0[IcKind::Get as usize]);
    }

    // 1. Replace input() on the prototype and output() on the instance.
    let checks = format!(
        "var ok = true;
         var altCalls = 0;
         var alt = {{ value: 77 }};
         Constraint.prototype.input = function () {{ ++altCalls; return alt; }};
         c.execute();
         ok = ok && b.value === 77 && altCalls === 1;

         Constraint.prototype.input = function selectInput2() {{
           return this.direction == Dir.FORWARD ? this.v1 : this.v2;
         }};
         for (var i = 0; i < 10; ++i) {{ a.value = 100 + i; c.execute(); }}
         ok = ok && b.value === 109;
         var otherOut = {{ value: 0 }};
         c.output = function () {{ return otherOut; }};
         a.value = 123;
         c.execute();
         ok = ok && otherOut.value === 123 && b.value === 109;
         delete c.output;

         // 2. Setter on output().value throws on second call in callTwoExecutes:
         //    verify Call 1 commits once, Call 2 setter runs once, and stack reports
         //    exact file+line of execute ({exec_line}) and callTwoExecutes's second
         //    line ({c2_line}), NOT its first line ({c1_line}).
         var setCalls = 0;
         var throwingOut = {{}};
         Object.defineProperty(throwingOut, 'value', {{
           set: function (v) {{ ++setCalls; throw new RangeError('boom:' + v); }}
         }});
         var c2 = new Constraint({{ value: 55 }}, throwingOut, Dir.FORWARD);
         a.value = 88;
         try {{ callTwoExecutes(c, c2); ok = false; }} catch (e) {{
           var st = String(e.stack);
           ok = ok
             && e instanceof RangeError
             && e.message === 'boom:55'
             && setCalls === 1
             && b.value === 88
             && st.indexOf('at execute (call-plan-guards.js:{exec_line}:') !== -1
             && st.indexOf('at callTwoExecutes (call-plan-guards.js:{c2_line}:') !== -1
             && st.indexOf('call-plan-guards.js:{c1_line}:') === -1;
         }}

         // 3. Proxy receiver on delegated/transfer calls observes get traps.
         var trapLog = [];
         var target = new Constraint({{ value: 33 }}, {{ value: 0 }}, Dir.FORWARD);
         var proxy = new Proxy(target, {{
           get: function (t, prop, r) {{
             trapLog.push(String(prop));
             return Reflect.get(t, prop, t);
           }}
         }});
         proxy.execute();
         ok = ok && target.v2.value === 33 && trapLog.indexOf('execute') !== -1;

         // 4. Consecutive CallMethod calls in runChain:
         //    (a) Call 1 commits once, Call 2 throws at exact line {step2_line} (not {step1_line}).
         for (var i = 0; i < 10; ++i) {{
           chainObj.state = 1;
           ok = ok && runChain(chainObj) === 3;
         }}
         var origStep1 = chainObj.step1;
         var writeLog = 0;
         chainObj.state = 0;
         chainObj.step1 = function () {{ ++writeLog; this.state = 9; }};
         chainObj.step2 = function () {{ throw new Error('second-failed'); }};
         try {{ runChain(chainObj); ok = false; }} catch (e) {{
           var st2 = String(e.stack);
           ok = ok
             && e.message === 'second-failed'
             && writeLog === 1
             && chainObj.state === 9
             && st2.indexOf('at runChain (call-plan-guards.js:{step2_line}:') !== -1
             && st2.indexOf('call-plan-guards.js:{step1_line}:') === -1;
         }}
         //    (b) Call 1 = planned Update BitXor (`1 ^ 2 = 3`), Call 2 getter throws:
         //        skipping or replaying Call 1 twice both leave state === 1; only exact
         //        single execution leaves state === 3, and stack reports line {step2_line}.
         chainObj.state = 1;
         chainObj.step1 = origStep1;
         var step2Calls = 0;
         Object.defineProperty(chainObj, 'step2', {{
           get: function () {{ ++step2Calls; throw new TypeError('getter-step2'); }}
         }});
         try {{ runChain(chainObj); ok = false; }} catch (e) {{
           var st3 = String(e.stack);
           ok = ok
             && e instanceof TypeError
             && e.message === 'getter-step2'
             && step2Calls === 1
             && chainObj.state === 3
             && st3.indexOf('at runChain (call-plan-guards.js:{step2_line}:') !== -1
             && st3.indexOf('call-plan-guards.js:{step1_line}:') === -1;
         }}

         // 5. BitTestOrCompare dual-field transitions + Flag.clear Update accessor invalidation.
         bt.b = 3;
         ok = ok && bitTest(bt) === false;
         bt.a = 4;
         ok = ok && bitTest(bt) === true;

         var updateWrites = 0;
         Object.defineProperty(f, 'state', {{
           get: function () {{ return 7; }},
           set: function (v) {{ ++updateWrites; if (v !== 3) throw new Error('bad:' + v); }}
         }});
         f.clear();
         ok = ok && updateWrites === 1;
         ok;"
    );
    assert_eq!(ctx.eval(&checks).unwrap(), Value::Bool(true));

    // Also verify uncaught structured exception stack via RuntimeError::Exception + thrown_summary.
    let err = ctx.eval("callTwoExecutes(c, c2);").unwrap_err();
    let RuntimeError::Exception(exc) = err else {
        panic!("expected RangeError exception, got {err:?}");
    };
    let stack_key =
        super::PropertyKey::from_js_string(crate::engine::value::JsString::from_static("stack"));
    let stack = ctx
        .get_property(exc.as_object().unwrap(), &stack_key)
        .unwrap();
    let stack_text = ctx.to_js_string(&stack).unwrap().to_utf8_lossy();
    assert!(
        stack_text.contains(&format!("at execute (call-plan-guards.js:{exec_line}:")),
        "missing execute frame at line {exec_line} in stack:\n{stack_text}"
    );
    assert!(
        stack_text.contains(&format!(
            "at callTwoExecutes (call-plan-guards.js:{c2_line}:"
        )),
        "missing callTwoExecutes frame at line {c2_line} in stack:\n{stack_text}"
    );
    assert!(
        !stack_text.contains(&format!("call-plan-guards.js:{c1_line}:")),
        "unexpected first-call line {c1_line} in stack:\n{stack_text}"
    );
}

#[test]
fn call_plan_recursion_overflow_recovery_and_reentrancy() {
    use oxide_core::bytecode::Opcode::*;
    let mut config = super::RuntimeConfig::default();
    config.options.stack_limit = 4096;
    let runtime = Runtime::try_with_config(config).unwrap();
    runtime.set_lazy_parsing(false); // Static units exercise the call-plan fast path.
    if Runtime::GC_STRESS_AVAILABLE {
        runtime.set_gc_stress(Some(1)).unwrap();
    }
    let result = runtime
        .context()
        .eval(
            "function leaf(o) { return o.x; }
             function Wrap(inner) { this.inner = inner; }
             Wrap.prototype.get = function wrapGet() { return this.inner.get(); };
             function Inner(x) { this.x = x; }
             Inner.prototype.get = function innerGet() { return this.x; };

             var w = new Wrap(new Inner(42));
             var ok = true;
             for (var i = 0; i < 20; ++i) { ok = ok && w.get() === 42 && leaf(w.inner) === 42; }

             // 1. Deep recursion triggers stack overflow, catches it, and recovers.
             function dive(n) {
               var v = w.get();
               if (n <= 0) return v;
               return dive(n - 1) + 0;
             }
             var overflowed = false;
             try { dive(2000); } catch (e) {
               overflowed = e.name === 'InternalError' && /stack overflow/.test(e.message);
             }
             if (!overflowed) throw new Error('expected stack overflow');
             if (w.get() !== 42 || leaf(w.inner) !== 42) throw new Error('post-overflow recovery');

             // 2. Reentrancy: getter re-enters the exact same planned function with
             //    a different valid receiver, preserving outer arguments and roots.
             var reentered = 0;
             var plain = { x: 9 };
             var reentrant = {
               get x() {
                 ++reentered;
                 var nested = leaf(plain);
                 return nested + 1;
               }
             };
             function both(a, b) {
               return leaf(a) + leaf(b);
             }
             for (var i = 0; i < 10; ++i) { ok = ok && both(plain, plain) === 18; }
             ok = ok && both(reentrant, plain) === 19 && reentered === 1;
             ok = ok && both(plain, reentrant) === 19 && reentered === 2;

             // 3. Reentrancy during consecutive CallMethod calls.
             var objA = {
               x: 5,
               m1: function () { return this.x; },
               m2: function () { return this.x; }
             };
             function pair(o) {
               var a = o.m1();
               var b = o.m2();
               return a * 10 + b;
             }
             for (var i = 0; i < 10; ++i) { ok = ok && pair(objA) === 55; }
             var reenterCount = 0;
             var objB = {
               x: 3,
               m1: function () { return this.x; },
               get m2() {
                 ++reenterCount;
                 var r = pair(objA);
                 return function () { return r + this.x; };
               }
             };
             ok = ok && pair(objB) === 3 * 10 + (55 + 3) && reenterCount === 1;
             ok;",
        )
        .unwrap();
    assert_eq!(result, Value::Bool(true));
    assert_named_unit_opcodes(&runtime, "leaf", &[GetField, Return]);
    assert_named_unit_opcodes(
        &runtime,
        "wrapGet",
        &[GetField, GetField, CallMethod, Return],
    );
    assert_named_unit_opcodes(&runtime, "innerGet", &[GetField, Return]);
}

/// Defines a core host function as the global `name`, as the API's host
/// functions will be.
fn define_core_host(
    runtime: &Runtime,
    name: &str,
    constructor: bool,
    body: impl Fn(
        &mut oxide_core::NativeCx<'_>,
        oxide_core::vm::native::NativeCall,
    ) -> Result<oxide_core::Value, oxide_core::Throw>
    + 'static,
) {
    let mut inner = runtime.shared.inner.borrow_mut();
    let core = &mut inner.core;
    let body: Rc<oxide_core::vm::native::HostFn> = Rc::new(body);
    let function = core
        .native_cx()
        .new_host_function(name, 0, constructor, &[], body)
        .unwrap();
    let handle = core.hold(oxide_core::Value::object(function));
    let units: Vec<u16> = name.encode_utf16().collect();
    let key = core.key_from_units(&units).unwrap();
    let global = core.global_object();
    let value = oxide_core::Value::object(function);
    core.set(global, key, value, oxide_core::Value::object(global))
        .unwrap();
    core.release(handle);
}

#[test]
fn a_script_calls_a_host_function_and_catches_its_throw() {
    let runtime = Runtime::new();
    let context = runtime.context();
    define_core_host(&runtime, "twice", false, |cx, call| {
        let n = cx.to_number(call.arg(cx, 0))?;
        Ok(oxide_core::Value::number(n * 2.0))
    });
    define_core_host(&runtime, "fail", false, |cx, _| {
        let error = cx
            .new_error(oxide_core::ErrorKind::Type, "x is required")
            .unwrap();
        Err(oxide_core::Throw(error))
    });
    assert_eq!(context.eval("twice(21) === 42").unwrap(), Value::Bool(true));
    assert_eq!(
        context
            .eval("try { fail(); } catch (e) { e instanceof TypeError && e.message }")
            .unwrap(),
        Value::String(crate::engine::value::JsString::from_static("x is required"))
    );
    assert_eq!(
        context
            .eval("typeof twice + twice.name + twice.length")
            .unwrap(),
        Value::String(crate::engine::value::JsString::from_static(
            "functiontwice0"
        ))
    );
    assert!(matches!(
        context.eval("new twice()"),
        Err(RuntimeError::Exception(_))
    ));
}

#[test]
fn a_host_function_is_listed_in_a_backtrace() {
    let runtime = Runtime::new();
    let context = runtime.context();
    define_core_host(&runtime, "h", false, |cx, call| {
        cx.call(call.arg(cx, 0), oxide_core::Value::UNDEFINED, &[])
    });
    let stack = context
        .eval("try { h(function inner() { throw new Error('x'); }); } catch (e) { e.stack }")
        .unwrap();
    let Value::String(stack) = stack else {
        panic!("no stack");
    };
    let stack = stack.to_utf8_lossy();
    let lines: Vec<&str> = stack.lines().collect();
    assert!(lines[0].contains("at inner (<input>"), "{stack}");
    assert_eq!(lines[1].trim(), "at h (native)", "{stack}");
    assert!(lines[2].contains("at <eval> (<input>"), "{stack}");
}

#[test]
fn a_host_object_prints_as_an_object() {
    let runtime = Runtime::new();
    let context = runtime.context();
    define_core_host(&runtime, "make", false, |cx, _| {
        let prototype = cx.intrinsic(oxide_core::Intrinsic::ObjectPrototype);
        let object = cx.new_host_object(Some(prototype), Rc::new(7_u8)).unwrap();
        Ok(oxide_core::Value::object(object))
    });
    assert_eq!(
        context
            .eval("var o = make(); o.x = 1; typeof o + Object.prototype.toString.call(o) + o.x")
            .unwrap(),
        Value::String(crate::engine::value::JsString::from_static(
            "object[object Object]1"
        ))
    );
    let o = context.eval("o").unwrap();
    // The printer names the class `Object`, as it names every internal
    // record without a class of its own.
    assert_eq!(runtime.print_value(&o).unwrap(), "Object { x: 1 }");
}

#[test]
fn handles_a_host_function_drops_are_released_after_each_call() {
    use super::Scope;
    let runtime = Runtime::new();
    let context = runtime.context();
    let highest = Rc::new(std::cell::Cell::new(0usize));
    let seen = Rc::clone(&highest);
    let global = context.global_object().unwrap();
    context
        .define_function(&global, "touch", 1, move |scope: &mut Scope<'_>| {
            let argument = scope.arg(0);
            let live = scope.core.heap().handles_ref().live_count();
            seen.set(seen.get().max(live));
            drop(argument);
            Ok(Value::Undefined)
        })
        .unwrap();
    drop(global);
    context
        .eval("var o = {}; for (var i = 0; i < 10000000; i++) touch(o);")
        .unwrap();
    assert!(highest.get() < 16, "{} live handles", highest.get());
}
