use super::*;
use crate::engine::compiler::{compile_unlinked_script, register::lower_script};
use oxide_core::bytecode::disasm::{disassemble, key_placeholder};
use oxide_core::bytecode::{CodeBuilder, ValidateErrorKind, builder::UnitLayout};
use oxide_core::{CodeStore, HeapLimits, Runtime};

fn compile_fn(source: &str) -> CodeUnit {
    let script = compile_unlinked_script(source).unwrap();
    let mut runtime = Runtime::new(HeapLimits::default()).unwrap();
    let root = lower_script(&mut runtime, &script).unwrap().root;
    let child = runtime.code().get(root).children[0];
    runtime.code().get(child).clone()
}

#[test]
fn p1_overlapping_sharing_has_independent_1_2_1_0_structure_and_drops_after_last_read() {
    let unit = compile_fn(
        "function f(){let a={};let b=a;let t1=a===b;a=null;let t2=b===a;let t3=t1===t2;return t3} f()",
    );
    let text = disassemble(&unit, &mut key_placeholder);
    let new_pc = unit
        .code
        .iter()
        .position(|i| i.op == Opcode::NewObject)
        .unwrap();
    let body = &unit.code[new_pc..];
    // Independent raw-instruction check (does NOT call Fresh or effect()).
    assert_eq!(body.len(), 8, "{text}");
    let ra = body[0].a;
    assert_eq!(body[0].op, Opcode::NewObject, "{text}");
    assert_eq!(body[1].op, Opcode::Mov, "{text}");
    let rb = body[1].a;
    assert_eq!(body[1].b, ra, "{text}");
    assert_ne!(ra, rb, "{text}");
    assert_eq!(body[2].op, Opcode::StrictEq, "{text}");
    assert_eq!((body[2].b, body[2].c), (ra, rb), "{text}");
    assert_eq!(body[3], Insn::new(Opcode::LoadNull, ra, 0, 0, 0), "{text}");
    assert_eq!(body[4].op, Opcode::StrictEq, "{text}");
    assert_eq!((body[4].b, body[4].c), (rb, ra), "{text}");
    assert_eq!(body[5], Insn::new(Opcode::DropLocal, rb, 0, 0, 0), "{text}");
    assert_eq!(body[6].op, Opcode::StrictEq, "{text}");
    assert_eq!(body[7].op, Opcode::Return, "{text}");

    // External check: moving DropLocal earlier (while ra still holds the
    // object) must be rejected at publication.
    let mut premature = unit.clone();
    let mut code = premature.code.to_vec();
    code.swap(new_pc + 4, new_pc + 5);
    code.swap(new_pc + 3, new_pc + 4);
    premature.code = code.into();
    let mut store = CodeStore::default();
    assert_eq!(
        store.publish(premature).unwrap_err().kind,
        ValidateErrorKind::Ownership
    );
}

#[test]
fn p2_move_retargets_producer_without_copy_or_extra_clear() {
    for source in [
        "function f(){let a={};let b=a;return b===null} f()",
        "function f(){let a={};let b=a;let c=b;return c===null} f()",
        "function f(x){let a={n:x};let b=a;return b.n===x} f(7)",
    ] {
        let unit = compile_fn(source);
        let text = disassemble(&unit, &mut key_placeholder);
        assert!(
            !unit.code.iter().any(|i| i.op == Opcode::Mov),
            "Move should eliminate Mov in {source}:\n{text}"
        );
        assert!(
            !unit.code.iter().any(|i| i.op == Opcode::LoadUndefined),
            "Move should need no extra LoadUndefined in {source}:\n{text}"
        );
        assert_eq!(
            unit.code
                .iter()
                .filter(|i| i.op == Opcode::DropLocal)
                .count(),
            1,
            "{source}:\n{text}"
        );
    }

    let unit = compile_fn("function f(x){let a={n:x};let b=a;return b.n===x} f(7)");
    let get_pc = unit
        .code
        .iter()
        .position(|i| i.op == Opcode::GetField)
        .unwrap();
    let drop_pc = unit
        .code
        .iter()
        .position(|i| i.op == Opcode::DropLocal)
        .unwrap();
    assert_eq!(
        drop_pc,
        get_pc + 1,
        "{}",
        disassemble(&unit, &mut key_placeholder)
    );
}

#[test]
fn p2_borrow_redirects_reads_without_copy_or_extra_clear() {
    for source in [
        "function f(){let a={};let b=a;let t=a===b;let u=t===true;return u} f()",
        "function f(x){let a={n:x};let b=a;let t=a===b;let u=b.n===x;return t===u} f(7)",
        "function f(){let b=7;let a={n:b};b=a;return b.n} f()",
        "function f(){let a={};let b=a;let c=b;return a===c} f()",
    ] {
        let unit = compile_fn(source);
        let text = disassemble(&unit, &mut key_placeholder);
        assert!(
            !unit.code.iter().any(|i| i.op == Opcode::Mov),
            "Borrow should eliminate Mov in {source}:\n{text}"
        );
        assert!(
            !unit.code.iter().any(|i| i.op == Opcode::LoadUndefined),
            "Borrow should need no extra LoadUndefined in {source}:\n{text}"
        );
        assert_eq!(
            unit.code
                .iter()
                .filter(|i| i.op == Opcode::DropLocal)
                .count(),
            1,
            "{source}:\n{text}"
        );
    }
}

#[test]
fn dead_overwrite_folds_into_drop_while_live_overwrite_is_preserved() {
    let dead = compile_fn("function f(){let a={};let t=a===a;a=null;return t} f()");
    assert!(!dead.code.iter().any(|i| i.op == Opcode::LoadNull));
    assert_eq!(
        dead.code
            .iter()
            .filter(|i| i.op == Opcode::DropLocal)
            .count(),
        1
    );

    let live = compile_fn("function f(){let a={};let t=a===null;a=null;return a===null} f()");
    let drop_pc = live
        .code
        .iter()
        .position(|i| i.op == Opcode::DropLocal)
        .unwrap();
    let drop_reg = live.code[drop_pc].a;
    assert_eq!(
        live.code[drop_pc + 1],
        Insn::new(Opcode::LoadNull, drop_reg, 0, 0, 0),
        "{}",
        disassemble(&live, &mut key_placeholder)
    );
}

#[test]
fn register_reuse_source_clobber_and_two_allocations_stay_sound() {
    // 1. Register reuse: first `b = a` is borrowed & deleted, second `b = a`
    //    must be kept because `a = null` precedes `b === a`.
    let reuse = compile_fn(
        "function f(){let a={};let b=a;let t1=a===b;b=a;a=null;let t2=b===a;return t1===t2} f()",
    );
    let text = disassemble(&reuse, &mut key_placeholder);
    assert_eq!(
        reuse.code.iter().filter(|i| i.op == Opcode::Mov).count(),
        1,
        "second Mov must remain intact:\n{text}"
    );
    assert_eq!(
        reuse
            .code
            .iter()
            .filter(|i| i.op == Opcode::DropLocal)
            .count(),
        1,
        "{text}"
    );

    // 2. Chained copy + borrow source clobbered (a is read at `a === b` so
    //    Move cannot fire): `b = a` folds into `c = a`, while `c = a` must
    //    stay because `a = null` precedes `c === a`.
    let chained = compile_fn(
        "function f(){let a={};let b=a;let c=b;let t1=a===b;a=null;return t1===(c===a)} f()",
    );
    let text = disassemble(&chained, &mut key_placeholder);
    assert_eq!(
        chained.code.iter().filter(|i| i.op == Opcode::Mov).count(),
        1,
        "{text}"
    );
    assert_eq!(
        chained
            .code
            .iter()
            .filter(|i| i.op == Opcode::DropLocal)
            .count(),
        1,
        "{text}"
    );

    // 3. Across two allocations reusing the same local `a`: both objects
    //    borrow cleanly and retire independently.
    let two = compile_fn(
        "function f(){let a={};let b=a;let t=a===b;a={};let c=a;let u=a===c;return t===u} f()",
    );
    let text = disassemble(&two, &mut key_placeholder);
    assert!(!two.code.iter().any(|i| i.op == Opcode::Mov), "{text}");
    assert_eq!(
        two.code
            .iter()
            .filter(|i| i.op == Opcode::DropLocal)
            .count(),
        2,
        "{text}"
    );
}

#[test]
fn failed_rewrite_and_budget_overflow_leave_original_code_intact() {
    // 1. Sole owner overwritten by a read-write same-slot op: code stays unchanged.
    let mut b = CodeBuilder::new();
    b.raw(Insn::new(Opcode::NewObject, 1, 0, 0, 0));
    b.raw(Insn::new(Opcode::LoadNull, 2, 0, 0, 0));
    b.raw(Insn::new(Opcode::StrictEq, 1, 1, 2, 0));
    b.raw(Insn::new(Opcode::Return, 1, 0, 0, 0));
    let mut same_slot = b.finish(UnitLayout {
        register_count: 4,
        ..Default::default()
    });
    let before = same_slot.code.to_vec();
    optimize(&mut same_slot);
    assert_eq!(&*same_slot.code, &before);

    // 2. Budget overflow: 7-insn unit has budget = ceil(7/4) = 2. Three
    //    live holders pinned by CheckInit (blocking Move and Borrow) need
    //    3 insertions > budget 2, so the unit must roll back untouched.
    let mut b = CodeBuilder::new();
    b.raw(Insn::new(Opcode::NewObject, 1, 0, 0, 0));
    b.raw(Insn::new(Opcode::Mov, 2, 1, 0, 0));
    b.raw(Insn::new(Opcode::Mov, 3, 1, 0, 0));
    b.raw(Insn::new(Opcode::CheckInit, 1, 0, 0, 0));
    b.raw(Insn::new(Opcode::CheckInit, 2, 0, 0, 0));
    b.raw(Insn::new(Opcode::CheckInit, 3, 0, 0, 0));
    b.raw(Insn::new(Opcode::ReturnUndefined, 0, 0, 0, 0));
    let mut over_budget = b.finish(UnitLayout {
        register_count: 5,
        ..Default::default()
    });
    let before_budget = over_budget.code.to_vec();
    optimize(&mut over_budget);
    assert_eq!(&*over_budget.code, &before_budget);

    // 3. When Move would collapse `t0 -> l0` into same-slot `GetField l0, l0`,
    //    the rewrite falls back cleanly to the unrewritten region and still
    //    retires `t0` safely.
    let field_same = compile_fn("function f(x){let a={n:x};a=a.n;return a} f(7)");
    let get = field_same
        .code
        .iter()
        .find(|i| i.op == Opcode::GetField)
        .unwrap();
    let drop = field_same
        .code
        .iter()
        .find(|i| i.op == Opcode::DropLocal)
        .unwrap();
    assert_ne!(
        drop.a,
        get.a,
        "{}",
        disassemble(&field_same, &mut key_placeholder)
    );
}

#[test]
fn borrow_never_creates_read_write_same_slot_clobber() {
    let unit = compile_fn("function f(x){let a={n:x};let b=a;a=b.n;return a} f(7)");
    let text = disassemble(&unit, &mut key_placeholder);
    let get = unit.code.iter().find(|i| i.op == Opcode::GetField).unwrap();
    assert_ne!(
        get.a, get.b,
        "must not fold into same-slot GetField:\n{text}"
    );
    assert_eq!(
        unit.code
            .iter()
            .filter(|i| i.op == Opcode::DropLocal)
            .count(),
        1,
        "{text}"
    );
}

#[test]
fn p3_multi_field_literal_move_borrow_set_field_and_pc_remap() {
    // 1. Multi-field NewObjectLit folds Move into l0, allows own SetField &
    //    GetField, and emits DropLocal immediately after the last GetField.
    let lit = compile_fn(
        "function f(x,y){let a={x:x,y:y,z:\"ok\"};a.x=y;let t=a.x===a.y;return t===(a.z===\"ok\")} f(1,2)",
    );
    let text = disassemble(&lit, &mut key_placeholder);
    let new_pc = lit
        .code
        .iter()
        .position(|i| i.op == Opcode::NewObjectLit)
        .unwrap();
    let finish_pc = lit
        .code
        .iter()
        .position(|i| i.op == Opcode::FinishObjectLit)
        .unwrap();
    assert_eq!(lit.code[finish_pc].imm, new_pc as u32, "{text}");
    assert_eq!(lit.code[finish_pc].a, lit.code[new_pc].a, "{text}");
    assert!(!lit.code.iter().any(|i| i.op == Opcode::Mov), "{text}");
    assert_eq!(
        lit.code
            .iter()
            .filter(|i| i.op == Opcode::DropLocal)
            .count(),
        1,
        "{text}"
    );
    let last_get = lit
        .code
        .iter()
        .rposition(|i| i.op == Opcode::GetField)
        .unwrap();
    let drop_pc = lit
        .code
        .iter()
        .position(|i| i.op == Opcode::DropLocal)
        .unwrap();
    assert_eq!(drop_pc, last_get + 1, "{text}");

    // 2. Borrow redirects SetField & GetField on alias without extra Mov.
    let borrow_set =
        compile_fn("function f(x,y){let a={x:x,y:y};let b=a;b.x=y;return a.x===b.y} f(1,2)");
    let text = disassemble(&borrow_set, &mut key_placeholder);
    assert!(
        !borrow_set.code.iter().any(|i| i.op == Opcode::Mov),
        "{text}"
    );
    assert_eq!(
        borrow_set
            .code
            .iter()
            .filter(|i| i.op == Opcode::DropLocal)
            .count(),
        1,
        "{text}"
    );

    // 3. Overwriting parameter `p = { x: p.x, y: p.y }`: Move must NOT
    //    retarget NewObjectLit into p0 before p.x / p.y are read.
    let param_clobber = compile_fn("function f(p){p={x:p.x,y:p.y};return p.x===p.y} f({x:1,y:1})");
    let text = disassemble(&param_clobber, &mut key_placeholder);
    let lit_pc = param_clobber
        .code
        .iter()
        .position(|i| i.op == Opcode::NewObjectLit)
        .unwrap();
    let lit_reg = param_clobber.code[lit_pc].a;
    assert_ne!(
        lit_reg, 1,
        "must not clobber p0 before reading p.x:\n{text}"
    );
    assert_eq!(
        param_clobber
            .code
            .iter()
            .filter(|i| i.op == Opcode::DropLocal)
            .count(),
        1,
        "{text}"
    );

    // 4. Earlier DropLocal (without offsetting Move deletion) strictly
    //    shifts a later escaping NewObjectLit; FinishObjectLit.imm must
    //    remap to the new creator PC.
    let mut b = CodeBuilder::new();
    b.raw(Insn::new(Opcode::NewObject, 1, 0, 0, 0));
    b.raw(Insn::new(Opcode::NewObjectLit, 2, 0, u8::MAX, 2));
    b.raw(Insn::new(Opcode::InitField, 2, 3, 0, 7));
    b.raw(Insn::new(Opcode::InitField, 2, 4, 1, 8));
    b.raw(Insn::new(Opcode::FinishObjectLit, 2, 0, 0, 1));
    b.raw(Insn::new(Opcode::Return, 2, 0, 0, 0));
    let mut shifted = b.finish(UnitLayout {
        register_count: 5,
        ..Default::default()
    });
    optimize(&mut shifted);
    let text = disassemble(&shifted, &mut key_placeholder);
    let drop_pc = shifted
        .code
        .iter()
        .position(|i| i.op == Opcode::DropLocal)
        .unwrap();
    let lit_pc = shifted
        .code
        .iter()
        .position(|i| i.op == Opcode::NewObjectLit)
        .unwrap();
    let fin_pc = shifted
        .code
        .iter()
        .position(|i| i.op == Opcode::FinishObjectLit)
        .unwrap();
    assert_eq!(drop_pc, 1, "{text}");
    assert_eq!(lit_pc, 2, "NewObjectLit must shift from PC 1 to 2:\n{text}");
    assert_eq!(
        shifted.code[fin_pc].imm, 2,
        "FinishObjectLit.imm must remap 1 -> 2:\n{text}"
    );
    let mut store = CodeStore::default();
    store.publish(shifted).unwrap();

    // 5. Duplicate key literal uses NewObject + multi-DefineField and retires.
    let dup = compile_fn("function f(x,y){let a={x:x,x:y,z:1};a.x=3;return a.x===a.z} f(1,2)");
    let text = disassemble(&dup, &mut key_placeholder);
    assert!(dup.code.iter().any(|i| i.op == Opcode::NewObject), "{text}");
    assert_eq!(
        dup.code
            .iter()
            .filter(|i| i.op == Opcode::DropLocal)
            .count(),
        1,
        "{text}"
    );
}

#[test]
fn p3_counterexamples_fall_back_to_gc_without_drop() {
    for source in [
        // Missing property write (can invoke inherited Object.prototype setter).
        "function f(){let a={};a.x=1;return a.x} f()",
        "function f(){let a={x:1,y:2};a.z=3;return a.x} f()",
        // Missing property read (can invoke inherited Object.prototype getter).
        "function f(){let a={x:1,y:2};return a.z} f()",
        // Self-store and alias self-store.
        "function f(){let a={x:1,y:2};a.x=a;return a.y} f()",
        "function f(){let a={x:1,y:2};let b=a;a.x=b;return a.y} f()",
        // Heap escape into external object.
        "function f(out){let a={x:1,y:2};out.k=a;return a.x} f({})",
        // Prototype setter, __proto__ literal, accessor, index key, computed key, delete.
        "function f(p){let a={x:1,y:2};a.__proto__=p;return a.x} f(null)",
        "function f(p){let a={__proto__:p,x:1};return a.x} f(null)",
        "function f(){let a={get x(){return 1},y:2};return a.x} f()",
        "function f(){let a={0:1,x:2};return a.x} f()",
        "function f(k){let a={[k]:1,x:2};return a.x} f('a')",
        "function f(){let a={x:1,y:2};delete a.x;return a.y} f()",
        // >16 distinct fields reading the 17th untracked field.
        "function f(){let a={f0:0,f1:1,f2:2,f3:3,f4:4,f5:5,f6:6,f7:7,f8:8,f9:9,f10:10,f11:11,f12:12,f13:13,f14:14,f15:15,f16:16};return a.f16} f()",
    ] {
        let unit = compile_fn(source);
        let text = disassemble(&unit, &mut key_placeholder);
        assert!(
            !unit.code.iter().any(|i| i.op == Opcode::DropLocal),
            "counterexample must stay on GC for {source}:\n{text}"
        );
    }
}

#[test]
fn p4_forward_cfg_shared_tail_critical_edges_and_one_side_escape() {
    let assert_all_jumps_forward = |unit: &CodeUnit, label: &str| {
        let text = disassemble(unit, &mut key_placeholder);
        for (pc, &insn) in unit.code.iter().enumerate() {
            if let Some(t) = branch_target(insn) {
                assert!(
                    t > pc,
                    "{label}: jump at {pc} -> {t} must be strictly forward:\n{text}"
                );
            }
        }
    };

    // 1. Shared tail block: both branches update own fields, single DropLocal in tail.
    let shared = compile_fn(
        "function f(c){let a={x:1,y:2};if(c){a.x=2}else{a.y=1}return a.x===a.y} f(true)",
    );
    let text = disassemble(&shared, &mut key_placeholder);
    assert_all_jumps_forward(&shared, "shared_tail");
    assert_eq!(
        shared
            .code
            .iter()
            .filter(|i| i.op == Opcode::DropLocal)
            .count(),
        1,
        "{text}"
    );

    // 2. Dead-alias alignment at join: `b = a` is dead at shared tail, cleared
    //    only on the then-branch so shared tail still retires `a`.
    let join_clear = compile_fn(
        "function f(c){let a={x:1,y:2};let t=0;if(c){let b=a;t=b.x}return a.y===t} f(true)",
    );
    let text = disassemble(&join_clear, &mut key_placeholder);
    assert_all_jumps_forward(&join_clear, "join_clear");
    assert_eq!(
        join_clear
            .code
            .iter()
            .filter(|i| i.op == Opcode::DropLocal)
            .count(),
        1,
        "{text}"
    );

    // 3. Critical edge kind 2 (jump edge into shared tail): `if (c) { res = a.x; } return res;`
    //    emits 2 DropLocals (one in then + skip Jmp, one in forward stub before Return).
    let crit_jump =
        compile_fn("function f(c){let a={x:1,y:2};let res=0;if(c){res=a.x}return res} f(false)");
    let text = disassemble(&crit_jump, &mut key_placeholder);
    assert_all_jumps_forward(&crit_jump, "crit_jump");
    assert_eq!(
        crit_jump
            .code
            .iter()
            .filter(|i| i.op == Opcode::DropLocal)
            .count(),
        2,
        "{text}"
    );

    // 4. Critical edge kind 1 (fallthrough into shared tail also targeted by
    //    an earlier jump before the allocation).
    let mut b = CodeBuilder::new();
    b.raw(Insn::new(Opcode::JTrue, 2, 0, 0, 4)); // pc 0 -> @4 (before alloc!)
    b.raw(Insn::new(Opcode::NewObject, 1, 0, 0, 0)); // pc 1
    b.raw(Insn::new(Opcode::JTrue, 3, 0, 0, 5)); // pc 2 -> @5; fallthrough -> @4
    b.raw(Insn::new(Opcode::LoadInt, 4, 0, 0, 0)); // pc 3 (falls into @4)
    b.raw(Insn::new(Opcode::Return, 4, 0, 0, 0)); // pc 4: shared tail (indegree 2)
    b.raw(Insn::new(Opcode::StrictEq, 4, 1, 1, 0)); // pc 5: uses r1
    b.raw(Insn::new(Opcode::Return, 4, 0, 0, 0)); // pc 6
    let mut crit_ft = b.finish(UnitLayout {
        register_count: 5,
        ..Default::default()
    });
    optimize(&mut crit_ft);
    let text = disassemble(&crit_ft, &mut key_placeholder);
    assert_all_jumps_forward(&crit_ft, "crit_fallthrough");
    assert_eq!(
        crit_ft
            .code
            .iter()
            .filter(|i| i.op == Opcode::DropLocal)
            .count(),
        2,
        "{text}"
    );
    let mut store = CodeStore::default();
    store.publish(crit_ft).unwrap();

    // 5. One-side escape: `if (c) return a; return a.x;` drops only on else path.
    let one_side = compile_fn("function f(c){let a={x:1,y:2};if(c)return a;return a.x} f(false)");
    let text = disassemble(&one_side, &mut key_placeholder);
    assert_all_jumps_forward(&one_side, "one_side_escape");
    assert_eq!(
        one_side
            .code
            .iter()
            .filter(|i| i.op == Opcode::DropLocal)
            .count(),
        1,
        "{text}"
    );

    // 6. Branch-condition liveness: `if (a === null) return 1; return 2;` keeps
    //    `a` live through JStrictEq and drops on both arms.
    let cond_live = compile_fn("function f(){let a={x:1,y:2};if(a===null)return 1;return 2} f()");
    let text = disassemble(&cond_live, &mut key_placeholder);
    assert_all_jumps_forward(&cond_live, "cond_live");
    assert_eq!(
        cond_live
            .code
            .iter()
            .filter(|i| i.op == Opcode::DropLocal)
            .count(),
        2,
        "{text}"
    );
}

#[test]
fn p4_counterexamples_and_budget_rollback_stay_on_gc() {
    for source in [
        // Live alias mismatch at join: `b` is live after `if`.
        "function f(c){let a={x:1,y:2};let b=null;if(c){b=a}return b===a} f(true)",
        // Conditional allocation merged into shared tail with parameter.
        "function f(c,p){let a=p;if(c){a={x:1,y:2}}return a.x} f(true,{x:0})",
        // Coercing compare-jump on owner (`a == 1` invokes valueOf).
        "function f(){let a={x:1,y:2};if(a==1)return 1;return 2} f()",
        // Loop back-edge stays on GC in P4.
        "function f(n){let a={x:1,y:2};while(n>0){n=n-1}return a.x} f(3)",
    ] {
        let unit = compile_fn(source);
        let text = disassemble(&unit, &mut key_placeholder);
        assert!(
            !unit.code.iter().any(|i| i.op == Opcode::DropLocal),
            "P4 counterexample must stay on GC for {source}:\n{text}"
        );
    }

    // Branching budget overflow: 7-insn unit has budget = ceil(7/4) = 2, but
    // critical-edge stub + skip Jmp + then DropLocal would need 3 insertions ->
    // whole allocation rolls back with zero edits.
    let mut b = CodeBuilder::new();
    b.raw(Insn::new(Opcode::NewObject, 1, 0, 0, 0));
    b.raw(Insn::new(Opcode::JFalse, 2, 0, 0, 5));
    b.raw(Insn::new(Opcode::CheckInit, 1, 0, 0, 0));
    b.raw(Insn::new(Opcode::StrictEq, 3, 1, 1, 0));
    b.raw(Insn::new(Opcode::Nop, 0, 0, 0, 0));
    b.raw(Insn::new(Opcode::Return, 3, 0, 0, 0));
    let mut over_budget = b.finish(UnitLayout {
        register_count: 5,
        ..Default::default()
    });
    let before = over_budget.code.to_vec();
    optimize(&mut over_budget);
    assert_eq!(&*over_budget.code, &before);

    // Post-insertion > MAX_CODE (4096) rolls back intact and still publishes.
    let mut b = CodeBuilder::new();
    b.raw(Insn::new(Opcode::NewObject, 1, 0, 0, 0));
    b.raw(Insn::new(Opcode::StrictEq, 2, 1, 1, 0));
    for _ in 0..(MAX_CODE - 3) {
        b.raw(Insn::new(Opcode::Nop, 0, 0, 0, 0));
    }
    b.raw(Insn::new(Opcode::Return, 2, 0, 0, 0));
    let mut over_len = b.finish(UnitLayout {
        register_count: 4,
        ..Default::default()
    });
    assert_eq!(over_len.code.len(), MAX_CODE);
    let before_len = over_len.code.to_vec();
    optimize(&mut over_len);
    assert_eq!(&*over_len.code, &before_len);
    let mut store = CodeStore::default();
    store.publish(over_len).unwrap();

    // Post-insertion > MAX_TARGETS (64 -> 65 via critical-edge jump stub)
    // rolls back intact and still publishes.
    let mut b = CodeBuilder::new();
    b.raw(Insn::new(Opcode::NewObject, 1, 0, 0, 0)); // pc 0
    b.raw(Insn::new(Opcode::JFalse, 2, 0, 0, 4)); // pc 1 -> target #0 (pc 4)
    b.raw(Insn::new(Opcode::StrictEq, 3, 1, 1, 0)); // pc 2 (uses r1, falls to 3)
    b.raw(Insn::new(Opcode::Nop, 0, 0, 0, 0)); // pc 3 (falls to 4)
    // 63 more distinct forward jump targets (targets #1..#63 -> total 64).
    for k in 0..63u32 {
        let jpc = 4 + 2 * k;
        b.raw(Insn::new(Opcode::JFalse, 2, 0, 0, jpc + 2));
        b.raw(Insn::new(Opcode::Nop, 0, 0, 0, 0));
    }
    b.raw(Insn::new(Opcode::Return, 3, 0, 0, 0)); // pc 4 + 126 = 130 (target #63)
    let mut over_targets = b.finish(UnitLayout {
        register_count: 5,
        ..Default::default()
    });
    let before_targets = over_targets.code.to_vec();
    optimize(&mut over_targets);
    assert_eq!(&*over_targets.code, &before_targets);
    let mut store = CodeStore::default();
    store.publish(over_targets).unwrap();

    // Consecutive allocations with a distant shared tail: each allocation hits
    // the next allocation or jumps straight to its pending arrival target
    // without rescanning the suffix, retiring every non-escaping object cleanly.
    let mut b = CodeBuilder::new();
    let tail = 60u32;
    for _ in 0..12u32 {
        b.raw(Insn::new(Opcode::NewObject, 1, 0, 0, 0));
        b.raw(Insn::new(Opcode::JFalse, 2, 0, 0, tail));
        b.raw(Insn::new(Opcode::StrictEq, 3, 1, 1, 0));
        b.raw(Insn::new(Opcode::LoadNull, 1, 0, 0, 0));
        b.raw(Insn::new(Opcode::Nop, 0, 0, 0, 0));
    }
    b.raw(Insn::new(Opcode::Return, 3, 0, 0, 0)); // pc 60: shared tail
    let mut consec = b.finish(UnitLayout {
        register_count: 5,
        ..Default::default()
    });
    optimize(&mut consec);
    assert!(
        consec.code.iter().any(|i| i.op == Opcode::DropLocal),
        "consecutive allocations should retire cleanly:\n{}",
        disassemble(&consec, &mut key_placeholder)
    );
    let mut store = CodeStore::default();
    store.publish(consec).unwrap();

    // > MAX_INSERTIONS (100) equal-length Replaces fold directly into `work`
    // without allocating any entries in `planned.edits`.
    let mut b = CodeBuilder::new();
    for _ in 0..100u32 {
        b.raw(Insn::new(Opcode::NewObject, 1, 0, 0, 0));
        b.raw(Insn::new(Opcode::LoadNull, 1, 0, 0, 0));
    }
    b.raw(Insn::new(Opcode::ReturnUndefined, 0, 0, 0, 0));
    let mut many_replaces = b.finish(UnitLayout {
        register_count: 3,
        ..Default::default()
    });
    let planned = plan(&many_replaces.code).expect("100 Replaces should plan");
    assert!(
        planned.edits.is_empty(),
        "committed Replaces must fold into work without occupying planned.edits"
    );
    optimize(&mut many_replaces);
    assert_eq!(
        many_replaces
            .code
            .iter()
            .filter(|i| i.op == Opcode::DropLocal)
            .count(),
        100
    );
    let mut store = CodeStore::default();
    store.publish(many_replaces).unwrap();

    // Single allocation exceeding MAX_ALLOC_EDITS (256) with only 1 jump target
    // rolls back intact instead of growing `AllocEdits` to O(N).
    let mut b = CodeBuilder::new();
    let jumps = (MAX_ALLOC_EDITS + 1) as u32;
    let tail_pc = 1 + jumps + 1;
    b.raw(Insn::new(Opcode::NewObject, 1, 0, 0, 0));
    for _ in 0..jumps {
        b.raw(Insn::new(Opcode::JFalse, 2, 0, 0, tail_pc));
    }
    b.raw(Insn::new(Opcode::StrictEq, 3, 1, 1, 0)); // keeps r1 live on fallthrough
    b.raw(Insn::new(Opcode::ReturnUndefined, 0, 0, 0, 0)); // tail_pc: r1 dead here
    let mut over_alloc_edits = b.finish(UnitLayout {
        register_count: 4,
        ..Default::default()
    });
    assert!(
        plan(&over_alloc_edits.code).is_none(),
        "exceeding MAX_ALLOC_EDITS must abort planning and fall back to GC"
    );
    let before_alloc_edits = over_alloc_edits.code.to_vec();
    optimize(&mut over_alloc_edits);
    assert_eq!(&*over_alloc_edits.code, &before_alloc_edits);
    let mut store = CodeStore::default();
    store.publish(over_alloc_edits).unwrap();

    // Pin element-size upper bounds used by the documented temporary-memory
    // table (uses `<=` so 32-bit targets with 4-byte `u64` alignment pass).
    assert!(core::mem::size_of::<Insn>() <= 8);
    assert!(core::mem::size_of::<Registers>() <= 32);
    assert!(core::mem::size_of::<TargetInfo>() <= 6);
    assert!(core::mem::size_of::<(u16, u16, u8)>() <= 6);
    assert!(core::mem::size_of::<(u16, u32)>() <= 8);
    assert!(core::mem::size_of::<Edit>() <= 48);
    assert!(core::mem::size_of::<Arrival>() <= 128);
}
