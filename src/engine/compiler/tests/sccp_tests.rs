//! Conditional propagation, including hand-built loops independent of parser order.
use super::*;
use crate::engine::compiler::hir::ssa::control::without;
use crate::engine::compiler::hir::ssa::{SsaBudget, optimize_on_demand};
use crate::engine::compiler::hir::verify::verify_function;
use crate::engine::compiler::hir::{
    BlockId, CmpOp, HirBlock, HirInsn, HirTerminator, RegionId, VReg, VRegRange,
};

fn goto(target: u32) -> HirTerminator {
    HirTerminator::Goto {
        target: BlockId(target),
        args: VRegRange::EMPTY,
    }
}

fn branch(cond: VReg, yes: u32, no: u32) -> HirTerminator {
    HirTerminator::Branch {
        cond,
        then_block: BlockId(yes),
        then_args: VRegRange::EMPTY,
        else_block: BlockId(no),
        else_args: VRegRange::EMPTY,
    }
}

fn block(ops: &[(VReg, HirOp)], term: HirTerminator) -> HirBlock {
    let mut b = HirBlock::new(RegionId::NONE);
    b.ops
        .extend(ops.iter().map(|&(v, op)| HirInsn::new(v, None, op)));
    b.term = term;
    b
}

fn check_loop(blocks: Vec<HirBlock>, test: usize) {
    let mut tree = compile_script_for_test("function f(flag) { var x; }").unwrap();
    let f = tree.func_mut(1);
    assert_eq!(f.locals.len(), 1);
    f.blocks = blocks;
    f.next_vreg = 5;
    verify_function(f).unwrap();
    let stats = optimize_on_demand(f, &[false], SsaBudget::default());
    verify_function(f).unwrap();
    assert!(!stats.hit_budget);
    assert!(
        matches!(f.blocks[test].term, HirTerminator::Branch { .. }),
        "{:?}",
        f.blocks
    );
}

const READ: HirOp = HirOp::GetLocal {
    local: 0,
    check: false,
};
fn write(val: VReg) -> (VReg, HirOp) {
    (
        VReg::NONE,
        HirOp::PutLocal {
            local: 0,
            val,
            check: false,
        },
    )
}

#[test]
fn entry_back_edge_meets_the_initial_state() {
    // Initially x is undefined. The second visit sees 1.
    check_loop(
        vec![
            block(&[(VReg(0), READ)], branch(VReg(0), 2, 1)),
            block(&[(VReg(1), HirOp::ConstInt(1)), write(VReg(1))], goto(0)),
            block(&[], HirTerminator::Return(VReg(0))),
        ],
        0,
    );
}

#[test]
fn changed_dominating_value_reaches_users_even_after_the_local_is_overwritten() {
    // The value saved in v2 changes from 1 to 2 on the second iteration.
    // The local *leaving* block 2 is always 2. Watching local changes alone
    // would leave block 3 with a stale true comparison.
    check_loop(
        vec![
            block(&[(VReg(0), HirOp::ConstInt(1)), write(VReg(0))], goto(1)),
            block(&[(VReg(1), HirOp::GetArg(0))], branch(VReg(1), 2, 4)),
            block(
                &[
                    (VReg(2), READ),
                    (VReg(3), HirOp::ConstInt(2)),
                    write(VReg(3)),
                ],
                goto(3),
            ),
            block(
                &[(
                    VReg(4),
                    HirOp::Compare {
                        op: CmpOp::StrictEq,
                        lhs: VReg(2),
                        rhs: VReg(0),
                    },
                )],
                branch(VReg(4), 1, 4),
            ),
            block(&[], HirTerminator::Return(VReg(1))),
        ],
        3,
    );
}

fn disassemble(source: &str) -> String {
    Runtime::new()
        .disassemble(source.as_bytes(), "sccp.js")
        .unwrap()
}

#[test]
fn streaming_lowering_uses_the_proof_but_keeps_the_call() {
    let source = "function work(flag) { let x; if (flag()) x = 20; else x = 20;
                  if (x === 20) return x + 22; return 9; }";
    let off = without(|| disassemble(source));
    let on = disassemble(source);
    assert!(off.contains("Add") && off.contains("CheckInit"), "{off}");
    assert!(!on.contains("Add") && !on.contains("CheckInit"), "{on}");
    assert!(on.contains("Call") && on.contains("42"), "{on}");
}

#[test]
fn only_live_inputs_contribute_to_local_and_parameter_joins() {
    for (source, fold) in [
        ("function f(p){ var x=2; if(p)x=3; return x+1 }", false),
        ("function f(p){ var x=2; if(p)x=''; return x+1 }", false),
        ("function f(p){ var x=2; if(!x)x=3; return x+1 }", true),
        ("function f(p){ var x=2; return x+(p ? 3 : 3) }", true),
        ("function f(p){ var x=2; return x+(p ? 3 : 4) }", false),
        (
            "function f(p){ var x=2; while(p-- > 0)x=3; return x+1 }",
            false,
        ),
        (
            "function f(p){ var x=2; while(p-- > 0)x=2; return x+1 }",
            true,
        ),
    ] {
        let mut tree = compile_script_for_test(source).unwrap();
        let f = tree.func_mut(1);
        let before = format!("{:?}", f.blocks);
        let stats = optimize_on_demand(f, &[false], SsaBudget::default());
        assert_eq!(stats.folded_constants != 0, fold, "{source}: {stats:?}");
        verify_function(f).unwrap();
        if !fold {
            assert_eq!(before, format!("{:?}", f.blocks), "{source}");
        }
    }
}

#[test]
fn every_work_cutoff_before_convergence_leaves_the_original_hir() {
    let mut tree = compile_script_for_test(
        "function work(n) { let x=1; while(n-->0) x=2; if(x===1) return 3; return x }",
    )
    .unwrap();
    let f = tree.func_mut(1);
    let before = format!("{:?}", f.blocks);
    let budget = SsaBudget::default();
    for smaller in [
        SsaBudget {
            max_blocks: f.blocks.len() - 1,
            ..budget
        },
        SsaBudget {
            max_locals: 0,
            ..budget
        },
    ] {
        assert!(optimize_on_demand(f, &[false], smaller).hit_budget);
        assert_eq!(before, format!("{:?}", f.blocks));
    }
    for steps in 0..=budget.max_work_steps {
        let stats = optimize_on_demand(
            f,
            &[false],
            SsaBudget {
                max_work_steps: steps,
                ..budget
            },
        );
        if !stats.hit_budget {
            assert!(stats.promoted_reads > 0);
            assert_eq!(stats.folded_branches, 0);
            verify_function(f).unwrap();
            return;
        }
        assert_eq!(before, format!("{:?}", f.blocks), "cutoff {steps}");
    }
    panic!("ordinary loop exceeded the default budget");
}

#[test]
fn aliases_and_abrupt_edges_do_not_supply_local_facts() {
    for source in [
        "function f(p){let x=1; function g(){x=2} if(p)g(); return x+1}",
        "function f(p){let x=1; if(p)arguments[0]=2; return x+1}",
        "function f(p){let x=1; if(p)eval('0'); return x+1}",
        "function g(){ eval('0'); return function f(p){let x=1; if(p)x=1; return x+1} }",
        "function f(p){let x=1; try {p();x=2} catch(e){return x+1} return x+1}",
        "function f(p){let x=1; try {return x+1} finally {p(x)}}",
        "function* f(p){let x=1; if(p)yield x; return x+1}",
        "async function f(p){let x=1; if(p)await p; return x+1}",
        "function f(p=0){let x=1; if(p)p(); return x+1}",
    ] {
        assert_eq!(
            without(|| disassemble(source)),
            disassemble(source),
            "{source}"
        );
    }
}

#[test]
fn differential_execution_preserves_effects_and_javascript_numbers() {
    for source in [
        "let n=0; function f(p){let x; if(p()) x=20; else x=20; return x+22}
         f(()=>++n)===42 && f(()=>!++n)===42 && n===2",
        "let log=''; function f(p){let x=1; if(p.t)x=1; return x+2}
         try{ f({get t(){log+='g';throw 7}}) }catch(e){log+=e} log==='g7'",
        "function f(a){let x=1; if(a)x='a'; return x+2} f(true)==='a2' && f(false)===3",
        "function f(n){let x=0; while(n-->0)x++; return x} f(0)===0 && f(5)===5",
        "function f(p){let x=0; if(p)x=0; return [-x,x*(-3),x/x]}
         f(true).every((v,i)=>i===2 ? Number.isNaN(v) : Object.is(v,-0))",
        "function f(p){let x=2147483647; if(p)x=2147483647;return x+1} f(true)===2147483648",
        "function f(p){let x=1; if(p)x=1; let y=x<<-1;
          return [y,-y,y>>-1,y>>33,x<<33,x<<64,y>>>0]}
         f(true).join(',')==='-2147483648,2147483648,-1,-1073741824,2,1,2147483648'",
        "function f(p){let x=1; if(p)x=1;return x+1n}
         let ok=false;try{f(1)}catch(e){ok=e instanceof TypeError} ok",
        "function f(p){let x=null; if(p)x=null;return x?.a ?? 9} f(true)===9 && f(false)===9",
        "function f(p){let x=3; return x + (p ? (x=4) : (x=5))} f(false)===8 && f(true)===7",
        "function f(p){let x=1; if(p)x=1; return [x++,++x,x,x+=x,x]}
         f(true).join(',')==='1,3,3,6,6'",
        "function f(p){let x=1; if(p)x=1; let y=0; while(x < 4) y += x++; return y}
         f(true)===6 && f(false)===6",
        "function f(p){let x=1; if(p)x=1; let a={valueOf(){return x++}};
         return (a+x)+','+x} f(1)==='2,2'",
        "function f(p){let x=1; if(p)x=1; let n=0; let o=new Proxy({}, {get(){n++;return 4}});
         return x + o.v + n} f(true)===6",
        "function f(p){let n=0; for(let i=0;i<2;i++){if(p && i) return x; let x=3; n+=x}
         return n} let ok=false; try{f(1)}catch(e){ok=e instanceof ReferenceError} ok && f(0)===6",
        "function f(p){let n=0; for(let i=0;i<2;i++){if(p && i)x=4; let x=3; n+=x}
         return n} let ok=false; try{f(1)}catch(e){ok=e instanceof ReferenceError} ok && f(0)===6",
        "function f(p){let a=1; if(p)return x+a; let x=3; return x+a}
         let ok=false;try{f(1)}catch(e){ok=e instanceof ReferenceError} ok && f(0)===4",
        "function f(p){let x=1; if(p)arguments[0]=3; return x+p} f(1)===4",
        "function f(p){let x=1; if(p)(()=>x=3)(); return x+1} f(true)===4",
        "function f(p){let x=1; try {x=2;p();x=3} catch(e){return x+1} finally{x=4}}
         f(()=>{throw 1})===3",
    ] {
        let reference = without(|| evaluate(source));
        assert_eq!(reference, Value::Bool(true), "{source}");
        assert_eq!(evaluate(source), reference, "{source}");
    }
}

#[test]
fn folded_arm_preserves_the_throw_site_and_loop_interrupt() {
    let source = "function f(flag){\n let x=1; if(flag)x=1;\n if(x) return missing.foo;\n}
                  let s; try{f(true)}catch(e){s=e.stack} s";
    // The existing emitter inherits the marker on line 2. Compare the
    // entire stack, including columns in both frames.
    let reference = without(|| evaluate(source));
    assert!(
        matches!(&reference, Value::String(s) if s.to_utf8_lossy().contains("at f (<input>:2:19)")),
        "{reference:?}"
    );
    assert_eq!(evaluate(source), reference);
    let (runtime, context) = test_context();
    runtime.interrupt_handle().interrupt();
    assert_eq!(
        context.eval("(function(){let stay=true; while(stay){} })()"),
        Err(RuntimeError::Interrupted)
    );
    runtime.interrupt_handle().clear();
    assert_eq!(context.eval("1+2").unwrap(), Value::Int(3));
}

#[test]
fn pruning_cannot_change_inherited_error_positions() {
    for cond in ["true", "false"] {
        for expr in ["x", "!x", "x===true", "x==null", "x&&flag", "flag||x"] {
            for fail in ["missing.foo", "null.x", "Object.noMethod()", "1n+1"] {
                let source = format!(
                    "function f(flag){{\n let x={cond};\n if({expr}){{\n flag=flag+2;\n }}else{{\n flag=flag+3;\n }}\n return {fail};\n}}\nlet s;try{{f(1)}}catch(e){{s=e.stack}} s"
                );
                let off = without(|| evaluate(&source));
                let on = evaluate(&source);
                assert_eq!(off, on, "{source}");
            }
        }
    }
}

#[test]
fn equal_targets_still_merge_distinct_edge_arguments() {
    check_equal_targets(false);
    check_equal_targets(true);
}

fn check_equal_targets(nullish: bool) {
    let mut tree = compile_script_for_test("function f(p) { var x; }").unwrap();
    let f = tree.func_mut(1);
    f.next_vreg = 5;
    let then_args = f.push_args(&[VReg(1)]);
    let else_args = f.push_args(&[VReg(2)]);
    let mut join = block(&[], branch(VReg(4), 2, 3));
    join.params.push(VReg(4));
    f.blocks = vec![
        block(
            &[
                (VReg(0), HirOp::ConstInt(1)),
                write(VReg(0)),
                (VReg(1), READ),
                (VReg(2), HirOp::False),
                (VReg(3), HirOp::GetArg(0)),
            ],
            if nullish {
                HirTerminator::BranchNullish {
                    val: VReg(3),
                    nullish_block: BlockId(1),
                    nullish_args: then_args,
                    non_nullish_block: BlockId(1),
                    non_nullish_args: else_args,
                }
            } else {
                HirTerminator::Branch {
                    cond: VReg(3),
                    then_block: BlockId(1),
                    then_args,
                    else_block: BlockId(1),
                    else_args,
                }
            },
        ),
        join,
        block(&[], HirTerminator::Return(VReg(1))),
        block(&[], HirTerminator::Return(VReg(2))),
    ];
    verify_function(f).unwrap();
    let stats = optimize_on_demand(f, &[false], SsaBudget::default());
    assert_eq!(stats.folded_branches, 0);
    f.blocks[0].ops[4].op = HirOp::False;
    let stats = optimize_on_demand(f, &[false], SsaBudget::default());
    assert_eq!(stats.folded_branches, 2);
    assert_eq!(
        f.blocks[0].term,
        HirTerminator::Goto {
            target: BlockId(1),
            args: else_args
        }
    );
    assert_eq!(f.blocks[1].term, goto(3));
    verify_function(f).unwrap();
}

#[test]
fn size_limits_apply_even_to_unreachable_instructions() {
    let src = "function f(p){let x=1; if(p)x=1; return x+1}";
    let mut tree = compile_script_for_test(src).unwrap();
    let f = tree.func_mut(1);
    let regs = f.next_vreg;
    f.next_vreg = 513;
    let before = format!("{:?}", f.blocks);
    assert!(optimize_on_demand(f, &[false], SsaBudget::default()).hit_budget);
    assert_eq!(before, format!("{:?}", f.blocks));
    f.next_vreg = regs;
    let dead = f.alloc_block(RegionId::NONE);
    f.blocks[dead.index()]
        .ops
        .resize(769, HirInsn::new(VReg::NONE, None, HirOp::Nop));
    let before = format!("{:?}", f.blocks);
    assert!(optimize_on_demand(f, &[false], SsaBudget::default()).hit_budget);
    assert_eq!(before, format!("{:?}", f.blocks));
    f.blocks[dead.index()].ops.clear();
    assert_eq!(
        optimize_on_demand(f, &[false], SsaBudget::default()).folded_constants,
        1
    );
}

#[test]
fn module_child_with_a_live_import_bypasses_propagation() {
    let source = SourceText::from_utf8(
        "import {live} from 'dep'; export function f(p){let x=1; if(p)x=1; return x+1+live}",
    );
    let lower = || {
        let tree =
            compile_module_outline(&source, JsString::try_from_utf8("m.js").unwrap()).unwrap();
        let mut runtime = oxide_core::Runtime::new(oxide_core::RuntimeOptions::default()).unwrap();
        let (_, root) =
            lower_streaming_module_into(&mut runtime.compiler(), tree, DebugInfoMode::Full)
                .unwrap();
        runtime
            .code()
            .tree(root)
            .into_iter()
            .map(|id| runtime.disassemble(id))
            .find(|s| s.starts_with("f:"))
            .unwrap()
    };
    let off = without(lower);
    assert!(off.contains("CheckInit"), "{off}");
    assert_eq!(off, lower());
}

#[test]
fn eval_ancestor_survives_a_missing_resolution_cache() {
    // Pass 2 can fall back to full resolution. This must not change admission.
    let source = SourceText::from_utf8(
        "function g(){ eval('0'); return function f(p){let x=1; if(p)x=1; return x+1} }",
    );
    let lower = || {
        let mut tree = compile_script_outline(&source, "eval.js").unwrap();
        tree.func_mut(2).resolved_refs = Default::default();
        let mut runtime = oxide_core::Runtime::new(oxide_core::RuntimeOptions::default()).unwrap();
        let lowered =
            lower_streaming_tree_into(&mut runtime.compiler(), tree, DebugInfoMode::Full).unwrap();
        runtime
            .code()
            .tree(lowered.root)
            .into_iter()
            .map(|id| runtime.disassemble(id))
            .find(|s| s.starts_with("f:"))
            .unwrap()
    };
    let off = without(lower);
    assert!(off.contains("Add"));
    assert_eq!(off, lower());
}

#[test]
fn fused_comparison_can_override_a_later_marker() {
    // Synthetic HIR: unlike today's parser, place a second site after the
    // comparison. A fused branch resets the emitter to the comparison site.
    let run = |optimize: bool, tail: bool| {
        let mut tree = compile_script_for_test(
            "function f(){var x=1; if(x===1)return missing.foo; return missing.bar}
             let s;try{f()}catch(e){s=e.stack} s",
        )
        .unwrap();
        let f = tree.func_mut(1);
        for b in &mut f.blocks {
            b.term_site = HirInsn::NO_SITE;
            for i in &mut b.ops {
                i.site = HirInsn::NO_SITE;
            }
        }
        let b = &mut f.blocks[0];
        let test = b.ops.last_mut().unwrap();
        assert!(matches!(test.op, HirOp::Compare { .. }));
        test.site = 18;
        if tail {
            let mut literal = HirInsn::new(VReg(f.next_vreg), None, HirOp::ConstInt(0));
            f.next_vreg += 1;
            literal.site = 23;
            b.ops.push(literal);
        } else {
            b.term_site = 23;
        }
        verify_function(f).unwrap();
        if optimize {
            optimize_on_demand(f, &[false], SsaBudget::default());
            verify_function(f).unwrap();
        }
        let mut runtime = oxide_core::Runtime::new(oxide_core::RuntimeOptions::default()).unwrap();
        let lowered =
            backend::lower_hir_tree_into(&mut runtime.compiler(), tree, DebugInfoMode::Full)
                .unwrap();
        let value = runtime.run_script(lowered.function).unwrap();
        runtime.heap().string_text(value.as_string().unwrap())
    };
    for tail in [false, true] {
        let off = run(false, tail);
        assert!(off.contains("at f (<input>:1:19)"), "{off}");
        assert_eq!(off, run(true, tail), "tail={tail}");
    }
}
