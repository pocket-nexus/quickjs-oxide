//! End-to-end JS regression tests for invalidatable dictionary property caches (E03).

use quickjs_oxide::engine::api::core::{Runtime, RuntimeConfig, Value};

fn eval_str(src: &str) -> String {
    let rt = Runtime::new();
    match rt.context().eval(src).unwrap() {
        Value::String(s) => s.to_string(),
        other => panic!("expected string, got {other:?}"),
    }
}

fn eval_low_mem_str(src: &str) -> String {
    let rt =
        Runtime::try_with_config(RuntimeConfig::low_memory().with_lazy_builtins(true)).unwrap();
    match rt.context().eval(src).unwrap() {
        Value::String(s) => s.to_string(),
        other => panic!("expected string, got {other:?}"),
    }
}

#[test]
fn dict_own_read_write_and_delete_readd() {
    let res = eval_str(
        r#"
        "use strict";
        function makeDict(seed) {
            const o = {};
            for (let i = 0; i < 70; i++) o["k" + i] = seed + i;
            return o;
        }
        function readHot(o) { return o.k5; }
        function writeHot(o, v) { o.k5 = v; }

        const d1 = makeDict(100);
        const d2 = makeDict(200);
        let sum = 0;
        for (let i = 0; i < 100; i++) {
            sum += readHot(d1) + readHot(d2);
            writeHot(d1, 105 + (i & 3));
        }
        // Delete k5, reuse its slot with another key, then re-add k5
        delete d1.k5;
        d1.reusedSlot = 99999;
        const afterDelete = readHot(d1);
        d1.k5 = 777;
        const afterReadd = readHot(d1);
        writeHot(d1, 888);
        [sum, afterDelete === undefined, afterReadd, d1.k5, d1.reusedSlot, d2.k5].join(",");
        "#,
    );
    let expected_sum: i64 = (0..100)
        .map(|i| (if i == 0 { 105 } else { 105 + ((i - 1) & 3) }) + 205)
        .sum();
    assert_eq!(res, format!("{expected_sum},true,777,888,99999,205"));
}

#[test]
fn dict_descriptor_changes_and_strict_exceptions() {
    let res = eval_str(
        r#"
        "use strict";
        const o = { a: 1, b: 2, drop: 3 };
        delete o.drop;
        function getA(x) { return x.a; }
        function setA(x, v) { x.a = v; }

        // Warm caches
        for (let i = 0; i < 10; i++) {
            setA(o, i);
            if (getA(o) !== i) throw new Error("mismatch");
        }

        // Data -> read-only data
        Object.defineProperty(o, "a", { writable: false });
        let roThrew = false;
        try { setA(o, 123); } catch (e) { roThrew = e instanceof TypeError; }
        const afterRo = getA(o);

        // Read-only data -> Accessor (getter + setter, verify receiver & counts)
        let getCalls = 0, setCalls = 0, getThisOk = true, setThisOk = true, backing = 50;
        Object.defineProperty(o, "a", {
            get() { getCalls++; getThisOk &&= (this === o); return backing; },
            set(v) { setCalls++; setThisOk &&= (this === o); backing = v; },
            configurable: true,
        });
        const g1 = getA(o);
        setA(o, 60);
        const g2 = getA(o);

        // Getter-only accessor throws on strict write
        Object.defineProperty(o, "a", {
            get() { getCalls++; return 77; },
            set: undefined,
            configurable: true,
        });
        let noSetterThrew = false;
        try { setA(o, 88); } catch (e) { noSetterThrew = e instanceof TypeError; }
        const g3 = getA(o);

        // Throwing getter propagates exact error
        Object.defineProperty(o, "a", {
            get() { throw new RangeError("boom-get"); },
            configurable: true,
        });
        let getterErr = "";
        try { getA(o); } catch (e) { getterErr = e.name + ":" + e.message; }

        // Back to writable data
        Object.defineProperty(o, "a", { value: 99, writable: true, configurable: true });
        setA(o, 101);
        const g4 = getA(o);

        [roThrew, afterRo, g1, g2, g3, g4, getCalls, setCalls, getThisOk, setThisOk, noSetterThrew, getterErr].join("|");
        "#,
    );
    assert_eq!(
        res,
        "true|9|50|60|77|101|3|1|true|true|true|RangeError:boom-get"
    );
}

#[test]
fn dict_prototype_chain_changes_and_proxy_traps() {
    let res = eval_str(
        r#"
        "use strict";
        const grand = { m: 10 };
        const proto = Object.create(grand);
        const d = Object.create(proto);
        d.a = 1; d.tmp = 2; delete d.tmp;

        function getM(x) { return x.m; }
        let out = [];
        out.push(getM(d), getM(d));
        grand.m = 11;
        out.push(getM(d));
        proto.m = 20;
        out.push(getM(d), getM(d));
        delete proto.m;
        Object.setPrototypeOf(proto, { m: 30 });
        out.push(getM(d), getM(d));

        let accCalls = 0, accThisOk = true;
        const accProto = { get m() { accCalls++; accThisOk &&= (this === d); return 40; } };
        Object.setPrototypeOf(d, accProto);
        out.push(getM(d), getM(d), accCalls, accThisOk);

        // Strict write against getter-only inherited accessor throws
        let inheritedNoSetter = false;
        try { d.m = 50; } catch (e) { inheritedNoSetter = e instanceof TypeError; }
        out.push(inheritedNoSetter);

        Object.defineProperty(d, "m", { value: 50, writable: true, configurable: true });
        out.push(getM(d), getM(d));
        delete d.m;
        Object.setPrototypeOf(d, null);
        out.push(getM(d) === undefined);

        // Proxy wrapping dictionary target and Proxy as prototype of dictionary
        let getTraps = 0, setTraps = 0, lastRecv = null;
        const target = { p: 1, drop: 0 };
        delete target.drop;
        const proxy = new Proxy(target, {
            get(t, k, r) { getTraps++; lastRecv = r; return t[k] + 100; },
            set(t, k, v, r) { setTraps++; lastRecv = r; t[k] = v; return true; },
        });
        function readP(o) { return o.p; }
        function writeP(o, v) { o.p = v; }
        out.push(readP(target), readP(proxy), readP(proxy));
        writeP(target, 2);
        writeP(proxy, 3);
        writeP(proxy, 4);
        out.push(getTraps, setTraps, lastRecv === proxy, target.p);

        const childOfProxy = Object.create(proxy);
        childOfProxy.q = 1; childOfProxy.drop = 0; delete childOfProxy.drop;
        out.push(readP(childOfProxy), readP(childOfProxy), getTraps, lastRecv === childOfProxy);

        out.join(",");
        "#,
    );
    assert_eq!(
        res,
        "10,10,11,20,20,30,30,40,40,2,true,true,50,50,true,1,101,101,2,2,true,4,104,104,4,true"
    );
}

#[test]
fn dict_call_plan_and_lazy_builtins_and_global_object() {
    // Exercise CallPlan (short getter/setter methods) on dictionary receivers,
    // plus lazy builtins (dictionary prototypes with AUTOINIT methods), plus globalThis.
    let res = eval_low_mem_str(
        r#"
        "use strict";
        function Box() {
            for (let i = 0; i < 70; i++) this["f" + i] = i;
        }
        Box.prototype.getF = function() { return this.f3; };
        Box.prototype.setF = function(v) { this.f3 = v; };
        const b = new Box();
        let s = 0;
        for (let i = 0; i < 50; i++) {
            s += b.getF();
            b.setF(i);
        }
        delete b.f3;
        const afterDel = b.getF();
        // Lazy builtin on dictionary Object.prototype / Array.prototype
        const hasOwn = Array.prototype.push;
        const arr = [1];
        hasOwn.call(arr, 2);
        // Global object field access
        globalThis.__e03_g = 10;
        function rg() { return globalThis.__e03_g; }
        function wg(v) { globalThis.__e03_g = v; }
        const g1 = rg();
        wg(20);
        const g2 = rg();
        delete globalThis.__e03_g;
        const g3 = rg();
        [s, afterDel === undefined, arr.length, g1, g2, g3 === undefined].join(",");
        "#,
    );
    let expected_s: i64 = 3 + (0..49).sum::<i64>();
    assert_eq!(res, format!("{expected_s},true,2,10,20,true"));
}

#[test]
fn dict_ic_stats_counts_hits_on_dictionary_read_and_write() {
    let rt = Runtime::new();
    let out = match rt
        .context()
        .eval(
            r#"
            "use strict";
            const proto = { p: 7 };
            const o = Object.create(proto);
            for (let i = 0; i < 70; i++) o["k" + i] = i;
            let s = 0;
            for (let i = 0; i < 500; i++) {
                s += o.k0 + o.p;
                o.k0 = i;
            }
            String(s);
            "#,
        )
        .unwrap()
    {
        Value::String(s) => s.to_string(),
        other => panic!("expected string, got {other:?}"),
    };
    let expected: i64 = (0..500).map(|i| (if i == 0 { 0 } else { i - 1 }) + 7).sum();
    assert_eq!(out, expected.to_string());
    #[cfg(any(feature = "ic-stats", debug_assertions))]
    {
        let report = rt
            .ic_report(10)
            .expect("ic_report must succeed when ic-stats or debug assertions are enabled")
            .expect("ic_report must return Some when ic-stats or debug assertions are enabled");
        let parse_mono = |kind: &str| -> u64 {
            report
                .lines()
                .find_map(|line| {
                    let parts: Vec<_> = line.split_whitespace().collect();
                    (parts.len() == 6 && parts[0] == kind).then(|| parts[1].parse::<u64>().unwrap())
                })
                .unwrap_or_else(|| panic!("missing '{kind}' row in ic_report:\n{report}"))
        };
        assert!(
            parse_mono("get") >= 998,
            "expected >= 998 Get mono hits in report:\n{report}"
        );
        assert!(
            parse_mono("set") >= 499,
            "expected >= 499 Set mono hits in report:\n{report}"
        );
    }
    #[cfg(not(any(feature = "ic-stats", debug_assertions)))]
    {
        assert_eq!(
            rt.ic_report(10).expect("ic_report must succeed"),
            None,
            "ic_report should be None in release builds without ic-stats"
        );
    }
}

#[test]
fn dict_image_execution_preserves_cache_and_invalidation() {
    use oxide_core::{Runtime as CoreRuntime, RuntimeOptions};
    use quickjs_oxide::engine::api::image::compile_script_image;

    let src = br#"
        "use strict";
        const o = {};
        for (let i = 0; i < 70; i++) o["p" + i] = i;
        let s = 0;
        for (let i = 0; i < 50; i++) {
            s += o.p1;
            o.p1 = i;
        }
        delete o.p1;
        o.other = 999;
        globalThis.res = s + (o.p1 === undefined ? 10000 : -1);
    "#;
    let image = compile_script_image(src, "dict_img.js").unwrap();
    let mut rt = CoreRuntime::new(RuntimeOptions::default()).unwrap();
    let unit = rt.load_image(&image).unwrap();
    rt.run_script(unit).unwrap();
    let global = rt.global_object();
    let key = rt.heap_mut().property_key("res").unwrap();
    let val = rt.heap().get_property(global, key).unwrap();
    let expected: i32 = 1 + (0..49).sum::<i32>() + 10000;
    assert_eq!(val, oxide_core::Value::int32(expected));
}
