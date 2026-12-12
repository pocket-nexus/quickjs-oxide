// Opt-in audit probes. The runner copies this into a temporary integration test.
use quickjs_oxide::{
    CompileOptions, EvalOptions, FunctionOptions, ObjectRef, Runtime, RuntimeError, Scope, Value,
};

fn compare_lowering(source: &str, expected: &str, opcode: &str) {
    for enabled in [false, true] {
        let rt = Runtime::new();
        let code = rt
            .disassemble_with_options(
                source.as_bytes(),
                &CompileOptions::new("probe.ts").with_perceus(enabled),
            )
            .unwrap();
        let emitted = code.contains(opcode);
        eprintln!("Perceus={enabled}, emitted {opcode}={emitted}");
        assert!(enabled || !emitted, "unexpected opcode in control:\n{code}");
        let result = rt
            .context()
            .eval_with_options(
                source,
                &EvalOptions::new("probe.ts")
                    .typescript()
                    .with_perceus(enabled),
            )
            .unwrap();
        assert_eq!(
            rt.print_value(&result).unwrap(),
            expected,
            "Perceus={enabled}"
        );
    }
}

#[test]
fn packed_getter_receiver_identity() {
    compare_lowering(
        r#"
        interface Point { x: number; y: number; }
        const make = () => ({ x: 1, y: 2 });
        const p = make();
        Object.defineProperty(p, "x", {enumerable:true, get(){return this;}});
        const m = new WeakMap();
        m.set(p, 123);
        const v = Object.values(p)[0], e = Object.entries(p)[0][1];
        [p.x === p, Reflect.get(p, "x") === p, Object.getPrototypeOf(Object.create(p)) === p,
         v === p, e === p, m.has(v), m.has(e)].join(",")
        "#,
        r#""true,true,true,true,true,true,true""#,
        "NewPackedStruct",
    );
}

fn compare(source: &str, expected: &str) {
    let source = format!("interface Cell {{ k: number }}\n{source}");
    compare_lowering(&source, expected, "ReuseArrayOp");
}

#[test]
fn spread_snapshots_before_callback() {
    compare(
        r#"
        function append(a: Cell[], f: () => Cell): Cell[] { return [...a, f()]; }
        const a: Cell[] = [{k:1}];
        append(a, () => { a[0] = {k:5}; return {k:2}; })[0].k
    "#,
        "1",
    );
}

#[test]
fn iterator_failure_precedes_callback_failure() {
    compare(
        r#"
        function append(a: Cell[], f: () => Cell): Cell[] { return [...a, f()]; }
        const a: Cell[] = [{k:1}];
        a[Symbol.iterator] = () => { throw 11; };
        let error = 0;
        try { append(a, () => { throw 22; }); } catch (e) { error = e; }
        error
    "#,
        "11",
    );
}

#[test]
fn slice_lookup_precedes_arguments() {
    compare(
        r#"
        function cut(a: Cell[], f: () => number): Cell[] { return a.slice(0, f()); }
        const a: Cell[] = [{k:1}];
        cut(a, () => { a.slice = () => []; return 1; }).length
    "#,
        "1",
    );
}

#[test]
fn spliced_lookup_precedes_arguments() {
    compare(
        r#"
        function ins(a: Cell[], f: () => Cell): Cell[] { return a.toSpliced(0,0,f()); }
        const a: Cell[] = [{k:1}];
        ins(a, () => { a.toSpliced = () => []; return {k:2}; }).length
    "#,
        "2",
    );
}

fn swap(body: &str, expected: &str) {
    compare(
        &format!(
            r#"
        function swap(a: Cell[], i: number, j: number): Cell[] {{
            return a.with(i, a[j]).with(j, a[i]);
        }}
        {body}
    "#
        ),
        expected,
    );
}

#[test]
fn distinct_positive_indices() {
    swap("swap([{k:1},{k:2}],0,1)[0].k", "2");
}

#[test]
fn relative_indices_same_target() {
    swap(
        "const r = swap([{k:1},{k:2},{k:3}],0,-3); r[0] === undefined ? -1 : r[0].k",
        "1",
    );
}

#[test]
fn swap_get_order() {
    swap(
        r#"
        const trace: string[] = [];
        const a = new Proxy([{k:1},{k:2}], {get(t,p,r){
            trace.push(String(p)); return Reflect.get(t,p,r);
        }});
        swap(a,0,1);
        trace.join(",")
    "#,
        r#""with,1,length,1,0""#,
    );
}

fn check_rollback(setup: &str, field: &str) {
    let rt = Runtime::new();
    let ctx = rt.context();
    ctx.eval(&format!(
        "function write(s){{ {field}=42; throw 99; }} function read(s){{ return {field}; }}"
    ))
    .unwrap();
    let global = ctx.global_object().unwrap();
    let lookup = |name: &str| {
        let obj: ObjectRef = ctx.get(&global, name).unwrap();
        rt.as_callable(&obj).unwrap().unwrap()
    };
    let install = || {
        let state = ctx.eval(setup).unwrap();
        ctx.set_linear_state_unique(&state).unwrap();
    };
    let read = lookup("read");
    install();
    let before: i32 = ctx.borrow_linear(&read, ()).unwrap();
    assert_eq!(before, 0);
    // An ordinary view can trigger the saturating fallback. Start the trial
    // with a fresh root that has never been passed to an observer.
    install();
    let result = ctx.step_linear_atomic(&lookup("write"), ());
    assert!(
        matches!(result, Err(RuntimeError::Exception(Value::Int(99)))),
        "did not observe the step's throw: {result:?}"
    );
    let after: i32 = ctx.borrow_linear(&read, ()).unwrap();
    assert_eq!(after, before, "rollback of {field} in {setup}");
}

fn dense(len: usize) {
    check_rollback(
        &format!(
            "(()=>{{let items=[]; for(let i=0;i<{len};i++) items.push(0);return {{items}};}})()"
        ),
        "s.items[0]",
    );
}

fn nested(depth: usize) {
    check_rollback(
        &format!("(()=>{{let x={{n:0}}; for(let i=0;i<{depth};i++) x={{x}};return x;}})()"),
        &format!("s{}.n", ".x".repeat(depth)),
    );
}

#[test]
fn dense_4096() {
    dense(4096);
}
#[test]
fn dense_4097() {
    dense(4097);
}
#[test]
fn depth_15() {
    nested(15);
}
#[test]
fn depth_16() {
    nested(16);
}
#[test]
fn sparse_array() {
    check_rollback("({items:[0,,0]})", "s.items[0]");
}

fn inspect(arg: &str) {
    let rt = Runtime::new();
    let ctx = rt.context();
    let f = ctx
        .new_function(
            FunctionOptions::new("len").length(1).non_retaining(true),
            |scope: &mut Scope<'_>| {
                let len = scope
                    .arg(0)
                    .as_js_string()
                    .map(|s| s.to_utf8_lossy().len() as i32);
                Ok(Value::Int(len.unwrap_or(-1)))
            },
        )
        .unwrap();
    ctx.set(&ctx.global_object().unwrap(), "len", &f).unwrap();
    assert_eq!(ctx.eval("len('test')").unwrap(), Value::Int(4));
    let result = ctx.eval(&format!("len({arg})"));
    assert!(
        matches!(result, Ok(Value::Int(-1)) | Err(RuntimeError::Exception(_))),
        "unexpected result for {arg}: {result:?}"
    );
}

#[test]
fn inspect_number() {
    inspect("3");
}
#[test]
fn inspect_object() {
    inspect("{}");
}
#[test]
fn inspect_symbol() {
    inspect("Symbol()");
}
#[test]
fn inspect_large_bigint() {
    inspect("1n << 100n");
}
