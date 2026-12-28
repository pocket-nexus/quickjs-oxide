use super::*;

fn collected_code(runtime: &Runtime) -> (usize, usize, usize) {
    runtime.run_gc().unwrap();
    let report = runtime.memory_report().unwrap();
    (
        report.code.dynamic_units,
        report.ic_entries - report.ic_free,
        report.atoms,
    )
}

#[test]
fn binding_pattern_initializers_can_read_and_capture_parameter_arguments() {
    assert_eq!(
        evaluate_in_context(
            "(function({x=arguments[0].answer}={},a=eval('0')){return x})({x:undefined,answer:42})",
        ),
        Value::Int(42)
    );
    assert_eq!(
        evaluate_in_context(
            "(function({x=()=>arguments[0].answer}={},a=eval('0')){return x()})({x:undefined,answer:42})",
        ),
        Value::Int(42)
    );
}

#[test]
fn sloppy_direct_eval_initializes_novel_destructured_var_bindings() {
    assert_eq!(
        evaluate_in_context("(function(){eval('var {x=41}={}');return x})()"),
        Value::Int(41)
    );
    assert_eq!(
        evaluate_in_context("(function(){eval('var [x=42]=[]');return x})()"),
        Value::Int(42)
    );
}

#[test]
fn code_compiled_at_run_time_is_freed_with_its_last_function() {
    let (runtime, mut context) = test_context();
    assert_script_true(
        &mut context,
        r#"
        function round() {
            for (var i = 0; i < 2000; i++) {
                var f = new Function("o", "return o.k" + i + " + " + i);
                if (f({}) === f({}) || f({ ["k" + i]: 1 }) !== i + 1) throw new Error("" + i);
                eval("var e = { p" + i + ": " + i + " }; e.p" + i);
            }
            return true;
        }
        true
        "#,
    );
    // The named global round itself can have a dynamic unit. Its calls
    // (each a static script) must leave no additional dynamic units behind.
    let live = collected_code(&runtime).0;
    let rounds: Vec<_> = (0..3)
        .map(|_| {
            assert_script_true(&mut context, "round()");
            collected_code(&runtime)
        })
        .collect();
    assert!(rounds.iter().all(|r| r.0 == live), "{rounds:?}");
    assert_script_true(&mut context, "round = null; true");
    assert_eq!(collected_code(&runtime).0, 0, "no dynamic unit survives");
    assert_eq!(rounds[1].1 - rounds[0].1, rounds[2].1 - rounds[1].1);
    assert!(rounds[2].1 - rounds[1].1 <= 2, "{rounds:?}");
    assert_eq!(rounds[0].2, rounds[2].2, "atoms");
}

#[test]
fn a_kept_function_keeps_exactly_its_unit() {
    let (runtime, mut context) = test_context();
    let (before, _, _) = collected_code(&runtime);
    assert_script_true(
        &mut context,
        r#"
        var kept = [];
        for (var i = 0; i < 300; i++) {
            var f = new Function("return 'r" + i + "'");
            if (i % 10 === 0) kept.push(f);
        }
        f = null;
        true
        "#,
    );
    let (units, _, _) = collected_code(&runtime);
    assert_eq!(units - before, 30);
    assert_script_true(
        &mut context,
        r#"
        kept.every(function (f, n) {
            return f() === "r" + n * 10 && f.name === "anonymous" &&
                f.toString().indexOf("return 'r" + n * 10 + "'") > 0;
        })
        "#,
    );
}

#[test]
fn eval_code_survives_collections_while_it_runs_or_waits() {
    let (runtime, mut context) = test_context();
    assert_script_true(
        &mut context,
        r#"
        var g = eval("(function* gen(n) { var a = yield n; yield a + n; })")(1);
        var e = eval("\n\n(function named() { return new Error('at three'); })");
        true
        "#,
    );
    // Fresh code around them, then a collection: the generator's and the
    // function's units stay.
    assert_script_true(
        &mut context,
        r#"
        for (var i = 0; i < 200; i++) eval("(function () { return " + i + "; })")();
        true
        "#,
    );
    runtime.run_gc().unwrap();
    assert_script_true(
        &mut context,
        r#"
        var first = g.next().value;
        for (var i = 0; i < 200; i++) eval("(function () { return " + i + "; })")();
        var second = g.next(10).value;
        var error = e();
        first === 1 && second === 11 && e.name === "named" &&
            error.stack.indexOf(":3:") > 0
        "#,
    );
    runtime.run_gc().unwrap();
    assert_script_true(&mut context, "g.next().done && e().message === 'at three'");
}

#[test]
fn atoms_of_collected_code_leave_the_table() {
    let (runtime, mut context) = test_context();
    let source = r#"
        for (var i = 0; i < 20000; i++) {
            var o = eval("({k" + i + ": 1, ['c' + " + i + "]: 2})");
            o["x" + i] = 3;
        }
        true
    "#;
    assert_script_true(&mut context, source);
    let (_, _, first) = collected_code(&runtime);
    assert_script_true(&mut context, source);
    let (_, _, second) = collected_code(&runtime);
    assert_eq!(first, second);
    assert_script_true(&mut context, "o.k19999 + o.c19999 + o.x19999 === 6");
}
