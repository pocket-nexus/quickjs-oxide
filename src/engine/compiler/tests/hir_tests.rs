//! Register HIR verifier, on-demand SSA optimizer, per-function release, and
//! behavioral parity tests (nested calls, closures, exception cleanup,
//! suspension/resume, modules, eval, and Function constructor).

use super::*;
use crate::engine::compiler::hir::ssa::{SsaBudget, optimize_on_demand};
use crate::engine::compiler::hir::verify::verify_function;
use crate::engine::compiler::hir::{BlockId, HirInsn, HirTerminator, VReg, VRegRange};

#[test]
fn hir_verifier_accepts_every_corpus_program() {
    for (name, source) in backend::run_tests::corpus() {
        let tree = compile_script_for_test(&source)
            .unwrap_or_else(|e| panic!("corpus {name} failed to compile to HIR: {e}"));
        for id in 0..tree.functions.len() {
            verify_function(tree.func(id))
                .unwrap_or_else(|e| panic!("corpus {name} function {id} failed HIR verify: {e}"));
        }
    }
}

#[test]
fn hir_verifier_rejects_out_of_range_vreg_and_unresolved_op() {
    let mut tree = compile_script_for_test("function f(a) { return a + 1; }").unwrap();
    let f = tree.func_mut(1);
    assert!(verify_function(f).is_ok());

    // Inject an out-of-range VReg use and verify the verifier catches it.
    let bad_vreg = VReg(f.next_vreg + 5);
    f.blocks[0].term = HirTerminator::Return(bad_vreg);
    let err = verify_function(f).unwrap_err();
    assert!(
        err.message.contains("invalid VReg") || err.message.contains("defined"),
        "unexpected verify error: {err}"
    );
}

#[test]
fn hir_verifier_rejects_mismatched_edge_arg_arity() {
    let mut tree = compile_script_for_test("function f(a) { return a ? 1 : 2; }").unwrap();
    let f = tree.func_mut(1);
    assert!(verify_function(f).is_ok());

    // Find a Goto with args and corrupt its arg count to 0 while target has a param.
    let mut corrupted = false;
    for b in &mut f.blocks {
        if let HirTerminator::Goto { args, .. } = &mut b.term
            && !args.is_empty()
        {
            *args = VRegRange::EMPTY;
            corrupted = true;
            break;
        }
    }
    assert!(corrupted, "ternary should emit a parameterized join edge");
    assert!(verify_function(f).is_err());
}

#[test]
fn on_demand_ssa_folds_constants_across_blocks_and_respects_budget() {
    let mut tree = compile_script_for_test(
        "(function f(flag) { var x = 10; if (flag) { x = 20; } else { x = 20; } return x + 22; })",
    )
    .unwrap();
    let f = tree.func_mut(1);
    let captured = vec![false; f.locals.len()];
    verify_function(f).unwrap();

    // Budget = 0 hits budget cleanly without modifying HIR.
    let skipped = optimize_on_demand(
        f,
        &captured,
        SsaBudget {
            max_blocks: 0,
            max_locals: 0,
            max_work_steps: 0,
        },
    );
    assert!(skipped.hit_budget);
    verify_function(f).unwrap();

    // Default budget constructs SSA, promotes `x`, folds `20 + 22 = 42`, and stays valid.
    let stats = optimize_on_demand(f, &captured, SsaBudget::default());
    assert!(!stats.hit_budget);
    verify_function(f).unwrap();
    assert!(
        stats.promoted_reads > 0 || stats.folded_constants > 0 || stats.folded_branches > 0,
        "expected SSA optimization to make progress: {stats:?}"
    );

    // Lower the SSA-optimized tree and verify runtime behavior is unchanged!
    let mut runtime = oxide_core::Runtime::new(oxide_core::RuntimeOptions::default()).unwrap();
    let lowered =
        backend::lower_hir_tree_into(&mut runtime.compiler(), tree, DebugInfoMode::Full).unwrap();
    let f_val = runtime.run_script(lowered.function).unwrap();
    assert_eq!(
        runtime
            .call(
                f_val,
                oxide_core::Value::UNDEFINED,
                &[oxide_core::Value::TRUE]
            )
            .unwrap()
            .as_int32(),
        Some(42)
    );
    assert_eq!(
        runtime
            .call(
                f_val,
                oxide_core::Value::UNDEFINED,
                &[oxide_core::Value::FALSE]
            )
            .unwrap()
            .as_int32(),
        Some(42)
    );
}

#[test]
fn on_demand_ssa_folds_constant_branch_condition() {
    let mut tree = compile_script_for_test(
        "function g() { var c = 1; var k = c + 1; if (k === 2) { return 7; } else { return 9; } }",
    )
    .unwrap();
    let f = tree.func_mut(1);
    let captured = vec![false; f.locals.len()];
    let stats = optimize_on_demand(f, &captured, SsaBudget::default());
    assert!(!stats.hit_budget);
    assert!(
        stats.folded_branches >= 1,
        "expected folded branch: {stats:?}"
    );
    verify_function(f).unwrap();
}

#[test]
fn nested_calls_closures_exceptions_and_suspension_behave_identically() {
    // Nested calls keeping receivers, callees, and outer temporaries live across inner calls.
    assert_eq!(
        evaluate_in_context(
            r#"(function() {
                var log = [];
                function make(tag, base) {
                    return {
                        tag: tag,
                        add(a, b) { log.push(this.tag + ':' + a + ',' + b); return base + a + b; }
                    };
                }
                var x = make('X', 10), y = make('Y', 100);
                var r = x.add(y.add(1, 2), x.add(3, y.add(4, 5)));
                return r + '|' + log.join(';');
            })()"#
        ),
        Value::String(JsString::from_static("235|Y:1,2;Y:4,5;X:3,109;X:103,122"))
    );

    // Nested try/finally preserving thrown exception across side-effecting finally body.
    assert_eq!(
        evaluate_in_context(
            r#"(function() {
                var log = [];
                try {
                    try {
                        throw 'boom';
                    } finally {
                        log.push('inner-fin');
                    }
                } catch (e) {
                    log.push('caught:' + e);
                } finally {
                    log.push('outer-fin');
                }
                return log.join('|');
            })()"#
        ),
        Value::String(JsString::from_static("inner-fin|caught:boom|outer-fin"))
    );

    // Closures in per-iteration loops + generator suspension/resume with try/finally + eval + Function.
    assert_eq!(
        evaluate_in_context(
            r#"(function() {
                var fns = [];
                for (let i = 0; i < 4; i++) {
                    fns.push(() => i * 10);
                }
                function* gen(start) {
                    var acc = start;
                    try {
                        acc += yield acc + 1;
                        acc += yield acc + 2;
                    } finally {
                        fns.push(() => acc);
                    }
                }
                var g = gen(5);
                var a = g.next().value;
                var b = g.next(10).value;
                g.return(99);
                var dyn = new Function('x', 'return x + eval("7")')(3);
                return [fns[0](), fns[3](), fns[4](), a, b, dyn].join(',');
            })()"#
        ),
        Value::String(JsString::from_static("0,30,15,6,17,10"))
    );
}

#[test]
fn module_early_errors_preserve_quickjs_diagnostics() {
    for (source, expected) in [
        (
            "const a = 1, b = 2; export { a as value }; export { b as value };",
            "duplicate exported name 'value'",
        ),
        (
            "export const a = 1; export const a = 2;",
            "invalid redefinition of global identifier",
        ),
        (
            "export { missing };",
            "exported variable 'missing' does not exist",
        ),
        (
            "let a = 1; let a = 2;",
            "invalid redefinition of global identifier",
        ),
        (
            "var a = 1; function a() {}",
            "invalid redefinition of global identifier in module code",
        ),
    ] {
        let err = compile_module_for_test(source, "mod.mjs")
            .map(|_| ())
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Syntax, "{source}");
        assert!(
            err.message().contains(expected),
            "{source}: expected {:?}, got {:?}",
            expected,
            err.message()
        );
    }
}

#[test]
fn per_function_take_func_drops_children_before_parent() {
    let mut tree =
        compile_script_for_test("function a() { function b() { return 1; } return b(); } a();")
            .unwrap();
    assert_eq!(tree.functions.len(), 3);
    let b = tree.take_func(2);
    assert!(tree.functions[2].is_none());
    drop(b);
    let a = tree.take_func(1);
    assert!(tree.functions[1].is_none());
    drop(a);
    let root = tree.take_func(0);
    assert!(tree.functions[0].is_none());
    drop(root);
    // Keep unused BlockId / HirInsn imports exercised if needed.
    let _ = (BlockId::ENTRY, HirInsn::NO_SITE);
}
