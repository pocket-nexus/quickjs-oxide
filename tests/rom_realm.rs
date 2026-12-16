//! End-to-end JavaScript tests for the ROM-resident Realm (`rom-realm` feature):
//! Copy-on-Write semantics on builtins/prototypes/globals, inline cache
//! invalidation across ROM->RAM transitions, GC reachability through CoW'd ROM
//! objects, multi-runtime isolation, and parity with cold `Runtime::new()`.

#![cfg(feature = "rom-realm")]

use quickjs_oxide::engine::api::core::{HeapLimits, JsString, Runtime, RuntimeOptions, Value};

fn str_val(s: &'static str) -> Value {
    Value::String(JsString::from_static(s))
}

fn eval_rom(source: &str) -> Value {
    let runtime = Runtime::from_rom();
    let context = runtime.context();
    context.eval(source).expect(source)
}

fn eval_both_equal(source: &str) -> Value {
    let cold_rt = Runtime::new();
    let cold_ctx = cold_rt.context();
    let cold = cold_ctx.eval(source).expect("cold eval failed");

    let rom_rt = Runtime::from_rom();
    let rom_ctx = rom_rt.context();
    let rom = rom_ctx.eval(source).expect("rom eval failed");

    assert_eq!(cold, rom, "cold vs ROM mismatch for:\n{source}");
    rom
}

#[test]
fn rom_realm_saves_massive_heap_ram_on_pure_computation() {
    let cold_rt = Runtime::new();
    let rom_rt = Runtime::from_rom();

    let script = r#"
        (function() {
            const arr = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10];
            return arr.map(x => x * x).reduce((a, b) => a + b, 0);
        })()
    "#;
    let cold_val = cold_rt.context().eval(script).unwrap();
    let rom_val = rom_rt.context().eval(script).unwrap();
    assert_eq!(cold_val, Value::Int(385));
    assert_eq!(rom_val, Value::Int(385));

    let cold_report = cold_rt.memory_report().unwrap();
    let rom_report = rom_rt.memory_report().unwrap();
    assert!(
        cold_report.reserved_bytes() > 180 * 1024,
        "expected cold init > 180 KiB, got {}",
        cold_report.reserved_bytes()
    );
    assert!(
        rom_report.reserved_bytes() < 16 * 1024,
        "expected ROM runtime < 16 KiB RAM, got {}",
        rom_report.reserved_bytes()
    );
    assert_eq!(
        rom_report.rom_cow_objects, 0,
        "pure computation must not CoW any ROM objects"
    );
    assert!(rom_report.rom_bytes > 0);
}

#[test]
fn cow_global_object_and_lexical_semantics() {
    let result = eval_both_equal(
        r#"
        // Warm global IC reads before any mutation.
        let s = 0;
        for (let i = 0; i < 10; i++) s += Math.abs(-i);

        // Lexical declarations (CoW GlobalLexical only).
        let lexA = 10;
        const lexB = 20;
        for (let i = 0; i < 5; i++) lexA += 1;

        // Global var and property mutations (CoW globalThis).
        var gVar = 100;
        for (let i = 0; i < 5; i++) gVar += 2;
        globalThis.added = 7;

        // Overwrite an existing writable ROM global (tests SetGlobal fast-path CoW!).
        const origJSON = JSON;
        for (let i = 0; i < 5; i++) {
            JSON = i;
        }
        const jsonAfter = JSON;
        JSON = origJSON;

        // Delete a configurable ROM global and define an accessor.
        const deleted = delete globalThis.escape;
        Object.defineProperty(globalThis, "computed", {
            get() { return lexA + lexB + gVar; },
            configurable: true,
        });

        [s, lexA, lexB, gVar, globalThis.added, jsonAfter, deleted, globalThis.computed, typeof escape].join(",")
        "#,
    );
    assert_eq!(result, str_val("45,15,20,110,7,4,true,145,undefined"));
}

#[test]
fn cow_object_prototype_and_ic_invalidation() {
    let result = eval_both_equal(
        r#"
        function readTag(o) { return o.myTag; }
        function writeProp(o, v) { o.x = v; }

        const a = { x: 1 };
        const b = { x: 2 };
        // Warm ICs while Object.prototype is still in ROM.
        let r1 = "";
        for (let i = 0; i < 10; i++) {
            r1 = String(readTag(a)) + ":" + String(readTag(b));
        }

        // Mutate Object.prototype -> CoW + validity cell invalidation!
        Object.prototype.myTag = "from-proto";
        let r2 = "";
        for (let i = 0; i < 10; i++) {
            r2 = readTag(a) + ":" + readTag(b);
        }

        // Overwrite existing ROM property on Object.prototype (SetField CoW!).
        const origToString = Object.prototype.toString;
        for (let i = 0; i < 5; i++) {
            Object.prototype.toString = function() { return "patched:" + i; };
        }
        const r3 = ({}).toString();

        // Delete ROM property from Object.prototype (enter_dictionary from ROM shape!).
        const delOk = delete Object.prototype.toString;
        const r4 = typeof ({}).toString;
        Object.prototype.toString = origToString;

        // Overwrite via SetField on a ROM object itself.
        for (let i = 0; i < 5; i++) {
            writeProp(Object.prototype, i * 10);
        }
        const r5 = Object.prototype.x;

        [r1, r2, r3, delOk, r4, r5].join("|")
        "#,
    );
    assert_eq!(
        result,
        str_val("undefined:undefined|from-proto:from-proto|patched:4|true|undefined|40")
    );
}

#[test]
fn cow_array_prototype_elements_and_holes_writable() {
    let result = eval_both_equal(
        r#"
        // Mutate Array.prototype as an array (elements CoW + length CoW + holes_writable).
        Array.prototype.push(10, 20, 30);
        Array.prototype.reverse();
        const shifted = Array.prototype.shift();
        const protoSnapshot = Array.prototype[0] + "," + Array.prototype[1] + "," + Array.prototype.length;

        // Inherited setter on Array.prototype[1] must intercept hole write on dense array!
        let setterCalls = 0;
        Array.prototype.length = 0;
        Object.defineProperty(Array.prototype, 1, {
            set(v) { setterCalls += v; },
            get() { return -1; },
            configurable: true,
        });
        const dense = [1, , 3];
        dense[1] = 42;
        delete Array.prototype[1];

        [shifted, protoSnapshot, setterCalls, String(dense[1])].join("|")
        "#,
    );
    assert_eq!(result, str_val("30|20,10,2|42|undefined"));
}

#[test]
fn cow_non_prototype_rom_object_becomes_prototype_and_invalidates() {
    let result = eval_both_equal(
        r#"
        // Math is a ROM object not initially used as a prototype.
        const child = Object.create(Math);
        function getSin(o) { return o.sin; }
        let before = 0;
        for (let i = 0; i < 10; i++) {
            before = getSin(child)(0);
        }
        Math.sin = () => 12345;
        let after = 0;
        for (let i = 0; i < 10; i++) {
            after = getSin(child)(0);
        }
        before + ":" + after
        "#,
    );
    assert_eq!(result, str_val("0:12345"));
}

#[test]
fn cow_freeze_seal_and_prototype_reparenting() {
    let result = eval_both_equal(
        r#"
        "use strict";
        Object.freeze(Math);
        let freezeThrew = false;
        try { Math.PI = 3; } catch (e) { freezeThrew = e instanceof TypeError; }

        Object.seal(JSON);
        let sealThrew = false;
        try { JSON.extra = 1; } catch (e) { sealThrew = e instanceof TypeError; }

        // Reparent ROM prototypes in opposite direction and mutate -> must not hang.
        Object.setPrototypeOf(RangeError.prototype, null);
        Object.setPrototypeOf(Error.prototype, RangeError.prototype);
        RangeError.prototype.tag = "re";
        const inherited = (new Error("x")).tag;

        [freezeThrew, sealThrew, Object.isFrozen(Math), Object.isSealed(JSON), inherited].join(",")
        "#,
    );
    assert_eq!(result, str_val("true,true,true,true,re"));
}

#[test]
fn cow_regexp_flags_and_wrapper_prototypes() {
    let result = eval_both_equal(
        r#"
        const r = /abc/gi;
        const f1 = r.flags;
        Object.defineProperty(RegExp.prototype, "global", {
            get() { return false; },
            configurable: true,
        });
        const f2 = r.flags;
        const numProtoVal = Number.prototype.valueOf();
        const boolProtoVal = Boolean.prototype.valueOf();
        [f1, f2, numProtoVal, boolProtoVal].join(",")
        "#,
    );
    assert_eq!(result, str_val("gi,i,0,false"));
}

#[test]
fn gc_traces_ram_graphs_held_by_mutated_rom_objects_and_weakmaps() {
    let runtime = Runtime::from_rom();
    let context = runtime.context();
    context
        .eval(
            r#"
            globalThis.holder = { payload: [10, 20, 30], label: "keep-" + "alive" };
            Object.prototype.extraBox = { nested: { v: 777 } };
            globalThis.wm = new WeakMap();
            globalThis.wm.set(Object.prototype, { secret: "wm-obj" });
            globalThis.wm.set(Symbol.iterator, { secret: "wm-sym" });
            globalThis.wr = new WeakRef(Math);
            "#,
        )
        .unwrap();

    // Force multiple GC cycles!
    for _ in 0..5 {
        runtime.run_gc().unwrap();
    }

    let check = context
        .eval(
            r#"
            [
                globalThis.holder.payload.join(":"),
                globalThis.holder.label,
                ({}).extraBox.nested.v,
                globalThis.wm.get(Object.prototype).secret,
                globalThis.wm.get(Symbol.iterator).secret,
                globalThis.wr.deref() === Math,
            ].join("|")
            "#,
        )
        .unwrap();
    assert_eq!(check, str_val("10:20:30|keep-alive|777|wm-obj|wm-sym|true"));

    // Clear references and verify GC collects the RAM objects cleanly.
    context
        .eval(
            r#"
            delete globalThis.holder;
            delete Object.prototype.extraBox;
            delete globalThis.wm;
            delete globalThis.wr;
            "#,
        )
        .unwrap();
    runtime.run_gc().unwrap();
}

#[test]
fn multiple_rom_runtimes_are_isolated() {
    let rt_a = Runtime::from_rom();
    let rt_b = Runtime::from_rom();

    rt_a.context()
        .eval(
            r#"
            Object.prototype.origin = "A";
            globalThis.shared = 111;
            Array.prototype.push("only-in-A");
            "#,
        )
        .unwrap();

    let b_val = rt_b
        .context()
        .eval(
            r#"
            [typeof ({}).origin, typeof globalThis.shared, Array.prototype.length].join(",")
            "#,
        )
        .unwrap();
    assert_eq!(b_val, str_val("undefined,undefined,0"));

    let a_val = rt_a
        .context()
        .eval(
            r#"
            [({}).origin, globalThis.shared, Array.prototype[0]].join(",")
            "#,
        )
        .unwrap();
    assert_eq!(a_val, str_val("A,111,only-in-A"));
}

#[test]
fn rom_realm_feature_parity_across_language_builtins() {
    let result = eval_both_equal(
        r#"
        // Classes, closures, Map, Set, Proxy, JSON, RegExp, TypedArray, BigInt, Generators, eval.
        class Point {
            #x;
            constructor(x, y) { this.#x = x; this.y = y; }
            sum() { return this.#x + this.y; }
        }
        const p = new Point(3, 4);
        const m = new Map([["a", 1], ["b", 2]]);
        const s = new Set([1, 2, 2, 3]);
        const proxy = new Proxy({ n: 5 }, { get(t, k) { return t[k] * 2; } });
        const json = JSON.stringify({ p: p.sum(), m: m.get("b"), s: s.size, px: proxy.n });
        const re = "foo123bar".replace(/(\d+)/, "[$1]");
        const ta = new Int32Array([10, 20, 30]);
        const big = (1n << 64n) + 5n;
        function* gen() { yield 1; yield 2; yield 3; }
        const gsum = [...gen()].reduce((a, b) => a + b, 0);
        const ev = eval("6 * 7");
        [json, re, ta[1], big.toString(), gsum, ev].join("|")
        "#,
    );
    assert_eq!(
        result,
        str_val(r#"{"p":7,"m":2,"s":3,"px":10}|foo[123]bar|20|18446744073709551621|6|42"#)
    );
}

#[test]
fn rom_realm_works_with_tight_options_and_gc_stress() {
    let runtime = Runtime::with_options_from_rom(RuntimeOptions {
        min_heap: 64 * 1024,
        ..RuntimeOptions::default()
    });
    let context = runtime.context();
    let val = context
        .eval(
            r#"
            let total = 0;
            for (let i = 0; i < 200; i++) {
                const obj = { k: "v" + i, n: i };
                total += obj.n;
            }
            Object.prototype.sentinel = total;
            ({}).sentinel
            "#,
        )
        .unwrap();
    assert_eq!(val, Value::Int(19900));
    assert_eq!(eval_rom("Math.max(1, 2, 3)"), Value::Int(3));
}

#[test]
fn cow_global_write_respects_max_bytes_limit() {
    let runtime = Runtime::with_options_from_rom(RuntimeOptions {
        heap: HeapLimits { max_bytes: 1024 },
        min_heap: 512,
        ..RuntimeOptions::default()
    });
    let context = runtime.context();
    let result = context.eval("JSON = 7");
    assert!(
        result.is_err(),
        "expected OOM when CoW of globalThis exceeds max_bytes=1024, got {result:?}"
    );
    let report = runtime.memory_report().unwrap();
    assert!(
        report.reserved_bytes() <= 1024,
        "reserved bytes {} exceeded cap 1024",
        report.reserved_bytes()
    );
    assert_eq!(report.rom_cow_objects, 0);
}

#[test]
fn deleted_cow_rom_builtin_collects_ram_payload_and_weakref() {
    let check = |runtime: Runtime, label: &str| {
        let context = runtime.context();
        runtime
            .with_execution_turn(|| {
                context.eval(
                    r#"
                    Math.abs.payload = new Array(5000).fill(7);
                    globalThis.weak = new WeakRef(Math.abs.payload);
                    globalThis.weakFn = new WeakRef(Math.abs);
                    delete Math.abs;
                    "#,
                )
            })
            .unwrap();
        for _ in 0..3 {
            runtime.run_gc().unwrap();
        }
        let result = context
            .eval(r#"String(weak.deref()?.length) + "|" + String(weakFn.deref())"#)
            .unwrap();
        assert_eq!(
            result,
            str_val("undefined|undefined"),
            "unreachable builtin payload or WeakRef leaked in {label} runtime"
        );
    };

    check(Runtime::new(), "cold");
    check(Runtime::from_rom(), "ROM");
}
