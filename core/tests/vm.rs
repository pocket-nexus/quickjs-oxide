//! The loop on hand-built units, for the opcodes no compiled program lowers to
//! (the root crate's corpus runs the others), and the runtime's call API.
//! Passes under `--features gc-stress`.

use oxide_core::bytecode::builder::UnitLayout;
use oxide_core::bytecode::{CodeBuilder, CodeUnitId, Handler, Insn, Opcode, SourcePosition, flags};
use oxide_core::heap::gc::HeapLimits;
use oxide_core::{ErrorKind, PropertyKey, Runtime, Value};

fn runtime() -> Runtime {
    let mut runtime = Runtime::new(HeapLimits::default()).unwrap();
    runtime.install_print().unwrap();
    runtime.capture_output();
    runtime
}

fn publish(
    runtime: &mut Runtime,
    layout: UnitLayout,
    build: impl FnOnce(&mut CodeBuilder),
) -> CodeUnitId {
    let mut builder = CodeBuilder::new();
    build(&mut builder);
    runtime.publish(builder.finish(layout)).unwrap()
}

fn layout(registers: u16) -> UnitLayout {
    UnitLayout {
        register_count: registers,
        flags: flags::STRICT,
        ..UnitLayout::default()
    }
}

/// Runs a unit tree with no constants as a script.
fn run(runtime: &mut Runtime, root: CodeUnitId) -> Result<Value, oxide_core::Throw> {
    let tables: Vec<&[Value]> = runtime.units().tree(root).iter().map(|_| &[][..]).collect();
    let function = runtime.instantiate(root, &tables).unwrap();
    let handle = runtime.hold(Value::object(function));
    let result = runtime.run_script(function);
    runtime.release(handle);
    result
}

fn key(runtime: &mut Runtime, name: &str) -> PropertyKey {
    runtime.heap_mut().property_key(name).unwrap()
}

#[test]
fn wide_registers_shuttle_above_the_window() {
    let mut runtime = runtime();
    let root = publish(&mut runtime, layout(300), |b| {
        b.a_int(Opcode::LoadInt, 1, 7);
        b.a_wide(Opcode::StoreWide, 1, 290);
        b.a_int(Opcode::LoadInt, 1, 0);
        b.a_wide(Opcode::LoadWide, 2, 290);
        b.a(Opcode::Return, 2);
    });
    assert_eq!(run(&mut runtime, root), Ok(Value::int32(7)));
}

#[test]
fn return_undefined_and_nop() {
    let mut runtime = runtime();
    let root = publish(&mut runtime, layout(1), |b| {
        b.op(Opcode::Nop);
        b.op(Opcode::ReturnUndefined);
    });
    assert_eq!(run(&mut runtime, root), Ok(Value::UNDEFINED));
}

/// `t3 = t2 + IsUndefined(x) * 1 + IsNull(x) * 2 + …` over one value.
fn tests_of(value: impl Fn(&mut CodeBuilder)) -> i32 {
    let mut runtime = runtime();
    let root = publish(&mut runtime, layout(6), |b| {
        value(b);
        b.a_int(Opcode::LoadInt, 2, 0);
        for (bit, op) in [
            Opcode::IsUndefined,
            Opcode::IsNull,
            Opcode::TypeOfIsUndefined,
            Opcode::TypeOfIsFunction,
        ]
        .into_iter()
        .enumerate()
        {
            b.ab(op, 3, 1);
            let skip = b.a_jump(Opcode::JFalse, 3, 0);
            b.ab_int(Opcode::AddI, 2, 2, 1 << bit);
            let next = b.pc();
            b.patch_target(skip, next);
        }
        let skip = b.a_jump(Opcode::JUndefinedOrNull, 1, 0);
        b.ab_int(Opcode::AddI, 2, 2, 16);
        let next = b.pc();
        b.patch_target(skip, next);
        b.a(Opcode::Return, 2);
    });
    run(&mut runtime, root).unwrap().as_int32().unwrap()
}

#[test]
fn fused_nullish_and_typeof_tests() {
    assert_eq!(
        tests_of(|b| {
            b.a(Opcode::LoadUndefined, 1);
        }),
        0b0101
    );
    assert_eq!(
        tests_of(|b| {
            b.a(Opcode::LoadNull, 1);
        }),
        0b0010
    );
    assert_eq!(
        tests_of(|b| {
            b.a_int(Opcode::LoadInt, 1, 0);
        }),
        0b10000
    );
    assert_eq!(
        tests_of(|b| {
            b.a(Opcode::LoadFunction, 1);
        }),
        0b11000
    );
}

#[test]
fn delete_field_removes_an_own_property() {
    let mut runtime = runtime();
    let x = key(&mut runtime, "x");
    let root = publish(&mut runtime, layout(6), |b| {
        b.a_count(Opcode::NewObject, 1, 1);
        b.a_int(Opcode::LoadInt, 2, 5);
        b.ab_key(Opcode::DefineField, 1, 2, x);
        b.ab_key(Opcode::DeleteField, 3, 1, x);
        b.ab_key(Opcode::GetField, 4, 1, x);
        b.ab(Opcode::IsUndefined, 4, 4);
        b.abc(Opcode::StrictEq, 5, 3, 4);
        b.a(Opcode::Return, 5);
    });
    assert_eq!(run(&mut runtime, root), Ok(Value::TRUE));
}

/// `child(p0) = p0 * 2 + this.k`, called by a method tail call from the
/// root on `{k: 1}`.
#[test]
fn tail_calls_return_the_callee_result() {
    let mut runtime = runtime();
    let k = key(&mut runtime, "k");
    let child = publish(
        &mut runtime,
        UnitLayout {
            register_count: 4,
            parameter_count: 1,
            flags: flags::STRICT,
            ..UnitLayout::default()
        },
        |b| {
            b.ab_int(Opcode::MulI, 2, 1, 2);
            b.ab_key(Opcode::GetField, 3, 0, k);
            b.abc(Opcode::Add, 2, 2, 3);
            b.a(Opcode::Return, 2);
        },
    );
    let mut root_layout = layout(6);
    root_layout.children = vec![child];
    let root = publish(&mut runtime, root_layout, |b| {
        // receiver {k: 1} in t0, callee in t1, argument in t2.
        b.a_count(Opcode::NewObject, 1, 1);
        b.a_int(Opcode::LoadInt, 2, 1);
        b.ab_key(Opcode::DefineField, 1, 2, k);
        b.a_child(Opcode::MakeClosure, 2, 0);
        b.a_int(Opcode::LoadInt, 3, 20);
        b.call(Opcode::TailCallMethod, 0, 1, 1);
    });
    assert_eq!(run(&mut runtime, root), Ok(Value::int32(41)));
}

#[test]
fn tail_call_with_an_undefined_receiver_throws_from_the_callee() {
    let mut runtime = runtime();
    let k = key(&mut runtime, "k");
    let child = publish(
        &mut runtime,
        UnitLayout {
            register_count: 3,
            parameter_count: 1,
            flags: flags::STRICT,
            ..UnitLayout::default()
        },
        |b| {
            b.ab_key(Opcode::GetField, 2, 0, k);
            b.a(Opcode::Return, 2);
        },
    );
    let mut root_layout = layout(4);
    root_layout.children = vec![child];
    let root = publish(&mut runtime, root_layout, |b| {
        b.a_child(Opcode::MakeClosure, 1, 0);
        b.a_int(Opcode::LoadInt, 2, 1);
        b.call(Opcode::TailCall, 0, 1, 1);
    });
    let thrown = run(&mut runtime, root).unwrap_err();
    let text = runtime.display(thrown.0).unwrap();
    assert_eq!(text, "TypeError: cannot read property 'k' of undefined");
    assert_eq!(runtime.vm_stack().depth(), 0);
}

#[test]
fn tail_call_to_a_native() {
    let mut runtime = runtime();
    let print = key(&mut runtime, "print");
    let root = publish(&mut runtime, layout(4), |b| {
        b.a_key(Opcode::GetGlobal, 1, print);
        b.a_int(Opcode::LoadInt, 2, 9);
        b.call(Opcode::TailCall, 0, 1, 1);
    });
    assert_eq!(run(&mut runtime, root), Ok(Value::UNDEFINED));
    assert_eq!(runtime.take_output(), "9\n");
}

#[test]
fn a_native_tail_return_restores_roots_before_writing_a_high_destination() {
    let mut runtime = runtime();
    let math = key(&mut runtime, "Math");
    let abs = key(&mut runtime, "abs");
    let child = publish(
        &mut runtime,
        UnitLayout {
            register_count: 5,
            parameter_count: 1,
            flags: flags::STRICT,
            ..UnitLayout::default()
        },
        |b| {
            // Under gc-stress this collection lowers stale_from while the
            // caller's high temporaries lie above the callee's root range.
            b.a_count(Opcode::NewObject, 2, 1);
            b.a_key(Opcode::GetGlobal, 2, math);
            b.ab_key(Opcode::GetField, 3, 2, abs);
            b.ab(Opcode::Mov, 4, 1);
            b.call(Opcode::TailCallMethod, 0, 2, 1);
        },
    );
    let mut root_layout = layout(64);
    root_layout.children = vec![child];
    let root = publish(&mut runtime, root_layout, |b| {
        b.a_child(Opcode::MakeClosure, 1, 0);
        b.a_int(Opcode::LoadInt, 2, -7);
        b.call(Opcode::Call, 63, 1, 1);
        b.a(Opcode::Return, 63);
    });
    assert_eq!(run(&mut runtime, root), Ok(Value::int32(7)));
    assert_eq!(runtime.vm_stack().depth(), 0);
}

#[test]
fn catching_an_unwind_restores_roots_before_a_high_destination() {
    let mut runtime = runtime();
    let child = publish(&mut runtime, layout(3), |b| {
        b.a_count(Opcode::NewObject, 2, 1);
        b.a_int(Opcode::LoadInt, 1, 37);
        b.a(Opcode::Throw, 1);
    });
    let mut root_layout = layout(64);
    root_layout.children = vec![child];
    let root = publish(&mut runtime, root_layout, |b| {
        b.a_child(Opcode::MakeClosure, 1, 0);
        b.call(Opcode::Call, 2, 1, 0);
        b.a(Opcode::Return, 2);
        b.a(Opcode::Return, 63);
        b.handler(Handler {
            start: 1,
            end: 2,
            target: 3,
            register: 63,
        });
    });
    assert_eq!(run(&mut runtime, root), Ok(Value::int32(37)));
}

#[test]
fn a_method_callee_at_register_256_fits_the_reserved_window() {
    let mut runtime = runtime();
    let child = publish(&mut runtime, layout(2), |b| {
        b.a_int(Opcode::LoadInt, 1, 41);
        b.a(Opcode::Return, 1);
    });
    let mut root_layout = layout(257);
    root_layout.children = vec![child];
    let root = publish(&mut runtime, root_layout, |b| {
        b.a_child(Opcode::MakeClosure, 1, 0);
        b.a_wide(Opcode::StoreWide, 1, 256);
        b.a(Opcode::LoadUndefined, 255);
        b.call(Opcode::CallMethod, 1, 255, 0);
        b.a(Opcode::Return, 1);
    });
    assert_eq!(run(&mut runtime, root), Ok(Value::int32(41)));
}

#[test]
fn a_branch_can_enter_the_second_pc_and_stale_hints_are_harmless() {
    let mut runtime = runtime();
    for (jump, expected) in [(false, 32), (true, 16)] {
        let root = publish(&mut runtime, layout(5), |b| {
            b.a_int(Opcode::LoadInt, 1, 5);
            b.a_int(Opcode::LoadInt, 2, 2);
            b.a(
                if jump {
                    Opcode::LoadTrue
                } else {
                    Opcode::LoadFalse
                },
                3,
            );
            b.a_jump(Opcode::JTrue, 3, 5);
            b.ab_int(Opcode::AddI, 1, 1, 8);
            b.raw(Insn::new(Opcode::BitOrI, 4, 1, 1, 2));
            // The next hint names a different input from the sum.
            b.abc(Opcode::Add, 1, 1, 2);
            b.raw(Insn::new(Opcode::BitOrI, 3, 2, 1, 0));
            b.abc(Opcode::Add, 4, 4, 3);
            b.abc(Opcode::Add, 4, 4, 1);
            b.a(Opcode::Return, 4);
        });
        assert_eq!(run(&mut runtime, root), Ok(Value::int32(expected)));
    }
}

#[test]
fn a_consumed_back_edge_still_polls_at_the_jump_pc() {
    struct Stop;
    impl oxide_core::host::Host for Stop {
        fn interrupt(&mut self) -> bool {
            true
        }
    }
    for hint in [0, 1] {
        let mut runtime = runtime();
        runtime.set_host(Box::new(Stop));
        let mut b = CodeBuilder::new();
        b.a_int(Opcode::LoadInt, 1, 0);
        b.a_short_jump(Opcode::JNltI, 1, 5000, 4);
        b.ab(Opcode::Inc, 1, 1);
        b.raw(Insn::new(Opcode::JmpBack, 0, 0, hint, 1));
        b.a(Opcode::Return, 1);
        let mut unit = b.finish(UnitLayout {
            filename: Some("poll.js".into()),
            ..layout(2)
        });
        unit.metadata_mut().positions = [
            SourcePosition {
                pc: 2,
                line: 6,
                column: 1,
            },
            SourcePosition {
                pc: 3,
                line: 7,
                column: 3,
            },
        ]
        .into();
        let root = runtime.publish(unit).unwrap();
        let thrown = run(&mut runtime, root).unwrap_err();
        let summary = runtime.thrown_summary(thrown.0).unwrap();
        assert_eq!(summary.message.as_deref(), Some("interrupted"));
        let stack = summary.stack.unwrap();
        assert!(stack.contains("poll.js:7:3"), "{stack}");
    }
}

#[test]
fn frameless_calls_still_poll_interrupts_without_loop_backedges() {
    struct Stop;
    impl oxide_core::host::Host for Stop {
        fn interrupt(&mut self) -> bool {
            true
        }
    }
    let mut runtime = runtime();
    runtime.set_host(Box::new(Stop));
    let child = publish(&mut runtime, layout(2), |b| {
        b.a_int(Opcode::LoadInt, 1, 7);
        b.a(Opcode::Return, 1);
    });
    let mut root_layout = layout(4);
    root_layout.children = vec![child];
    let root = publish(&mut runtime, root_layout, |b| {
        b.a_child(Opcode::MakeClosure, 1, 0);
        for _ in 0..1100 {
            b.ab(Opcode::Mov, 2, 1);
            b.call(Opcode::Call, 2, 2, 0);
        }
        b.a(Opcode::Return, 2);
    });
    let thrown = run(&mut runtime, root).unwrap_err();
    assert_eq!(
        runtime.display(thrown.0).unwrap(),
        "InternalError: interrupted"
    );
}

#[test]
fn a_planned_constant_call_keeps_the_stack_limit_check() {
    let mut runtime = runtime();
    runtime.set_stack_limit(4096);
    let child = publish(&mut runtime, layout(5000), |b| {
        b.a_int(Opcode::LoadInt, 1, 7);
        b.a(Opcode::Return, 1);
    });
    let mut root_layout = layout(3);
    root_layout.children = vec![child];
    let root = publish(&mut runtime, root_layout, |b| {
        b.a_child(Opcode::MakeClosure, 1, 0);
        b.call(Opcode::Call, 1, 1, 0);
        b.a(Opcode::Return, 1);
    });
    let thrown = run(&mut runtime, root).unwrap_err();
    assert_eq!(
        runtime.display(thrown.0).unwrap(),
        "InternalError: stack overflow"
    );
}

#[test]
fn a_delegated_read_checks_the_live_callees_stack_capacity() {
    let mut runtime = runtime();
    runtime.set_stack_limit(4096);
    let inner = runtime.heap_mut().property_key_pinned("inner").unwrap();
    let method = runtime.heap_mut().property_key_pinned("method").unwrap();
    let small = publish(&mut runtime, layout(1), |b| {
        b.a(Opcode::Return, 0);
    });
    let large = publish(&mut runtime, layout(5000), |b| {
        b.a(Opcode::Return, 0);
    });
    let forward = publish(&mut runtime, layout(3), |b| {
        b.ab_key(Opcode::GetField, 1, 0, inner);
        b.ab_key(Opcode::GetField, 2, 1, method);
        b.call(Opcode::CallMethod, 1, 1, 0);
        b.a(Opcode::Return, 1);
    });
    let mut root_layout = layout(10);
    root_layout.children = vec![small, large, forward];
    let root = publish(&mut runtime, root_layout, |b| {
        b.a_child(Opcode::MakeClosure, 1, 0);
        b.a_child(Opcode::MakeClosure, 2, 1);
        b.a_child(Opcode::MakeClosure, 3, 2);
        b.a_count(Opcode::NewObject, 4, 0);
        b.a_count(Opcode::NewObject, 5, 0);
        b.ab_key(Opcode::SetField, 4, 1, method);
        b.ab_key(Opcode::SetField, 5, 4, inner);
        // Train the two reads, then complete the small delegate once.
        for _ in 0..2 {
            b.ab(Opcode::Mov, 6, 5);
            b.ab(Opcode::Mov, 7, 3);
            b.call(Opcode::CallMethod, 8, 6, 0);
        }
        // Same slots and shapes, but a new live method with a large window.
        b.ab_key(Opcode::SetField, 4, 2, method);
        b.ab(Opcode::Mov, 6, 5);
        b.ab(Opcode::Mov, 7, 3);
        b.call(Opcode::CallMethod, 8, 6, 0);
        b.a(Opcode::Return, 8);
    });
    let thrown = run(&mut runtime, root).unwrap_err();
    assert_eq!(
        runtime.display(thrown.0).unwrap(),
        "InternalError: stack overflow"
    );
}

#[test]
fn calls_from_rust_pass_this_and_arguments() {
    let mut runtime = runtime();
    let root = publish(
        &mut runtime,
        UnitLayout {
            register_count: 4,
            parameter_count: 2,
            flags: flags::STRICT,
            ..UnitLayout::default()
        },
        |b| {
            b.abc(Opcode::Sub, 3, 1, 2);
            b.a(Opcode::Return, 3);
        },
    );
    let function = runtime.instantiate(root, &[&[]]).unwrap();
    let handle = runtime.hold(Value::object(function));
    let result = runtime.call(
        Value::object(function),
        Value::UNDEFINED,
        &[Value::int32(10), Value::number(0.5)],
    );
    assert_eq!(result, Ok(Value::number(9.5)));
    // Missing arguments are undefined.
    let result = runtime.call(
        Value::object(function),
        Value::UNDEFINED,
        &[Value::int32(1)],
    );
    assert!(result.unwrap().as_f64().unwrap().is_nan());
    runtime.release(handle);
    let thrown = runtime
        .call(Value::int32(3), Value::UNDEFINED, &[])
        .unwrap_err();
    assert_eq!(
        runtime.display(thrown.0).unwrap(),
        "TypeError: not a function"
    );
}

#[test]
fn the_register_limit_is_a_stack_overflow() {
    let mut runtime = runtime();
    runtime.set_stack_limit(4096);
    // f() { return f(); } in a sloppy function looked up as a global.
    let f = key(&mut runtime, "f");
    let child = publish(
        &mut runtime,
        UnitLayout {
            register_count: 2,
            ..UnitLayout::default()
        },
        |b| {
            b.a_key(Opcode::GetGlobal, 1, f);
            b.call(Opcode::Call, 1, 1, 0);
            b.a(Opcode::Return, 1);
        },
    );
    let mut root_layout = layout(3);
    root_layout.children = vec![child];
    let root = publish(&mut runtime, root_layout, |b| {
        b.a_child(Opcode::MakeClosure, 1, 0);
        b.a_key(Opcode::DefineGlobal, 1, f);
        b.call(Opcode::Call, 1, 1, 0);
        b.a(Opcode::Return, 1);
    });
    let thrown = run(&mut runtime, root).unwrap_err();
    assert_eq!(
        runtime.display(thrown.0).unwrap(),
        "InternalError: stack overflow"
    );
    assert_eq!(runtime.vm_stack().depth(), 0);
    assert!(runtime.vm_stack().registers_reserved() <= 4096 + 512);
}

#[test]
fn error_kinds_have_their_prototypes() {
    let mut runtime = runtime();
    // `AggregateError` takes its errors first.
    for kind in ErrorKind::ALL
        .into_iter()
        .filter(|&kind| kind != ErrorKind::Aggregate)
    {
        let name = key(&mut runtime, kind.name());
        let message = key(&mut runtime, "m");
        let root = publish(&mut runtime, layout(4), |b| {
            b.a_key(Opcode::GetGlobal, 1, name);
            b.ab(Opcode::Mov, 2, 1);
            b.a_key(Opcode::GetGlobalOrUndefined, 3, message);
            b.call(Opcode::New, 1, 1, 1);
            b.a(Opcode::Return, 1);
        });
        let error = run(&mut runtime, root).unwrap();
        let handle = runtime.hold(error);
        assert_eq!(runtime.display(error).unwrap(), kind.name());
        runtime.release(handle);
    }
}

/// `ThrowInternal` (a direct `eval` reached at run time) throws
/// `InternalError` with its key's text.
#[test]
fn throw_internal_names_the_construct() {
    let mut runtime = runtime();
    let message = key(&mut runtime, "unsupported: eval");
    let root = publish(&mut runtime, layout(1), |b| {
        b.key(Opcode::ThrowInternal, message);
    });
    let thrown = run(&mut runtime, root).unwrap_err();
    let handle = runtime.hold(thrown.0);
    assert_eq!(
        runtime.display(thrown.0).unwrap(),
        "InternalError: unsupported: eval"
    );
    runtime.release(handle);
}

#[test]
fn consecutive_planned_calls_preserve_poll_interrupts_and_stack_limits() {
    // 1. Consecutive GetField+Mov+CallMethod calls still decrement poll per
    //    call and fire InternalError: interrupted without loop backedges.
    struct Stop;
    impl oxide_core::host::Host for Stop {
        fn interrupt(&mut self) -> bool {
            true
        }
    }
    let mut rt = runtime();
    rt.set_host(Box::new(Stop));
    let m = rt.heap_mut().property_key_pinned("m").unwrap();
    let leaf = publish(&mut rt, layout(2), |b| {
        b.a_int(Opcode::LoadInt, 1, 1);
        b.a(Opcode::Return, 1);
    });
    let mut root_layout = layout(6);
    root_layout.children = vec![leaf];
    let root = publish(&mut rt, root_layout, |b| {
        b.a_count(Opcode::NewObject, 1, 1);
        b.a_child(Opcode::MakeClosure, 2, 0);
        b.ab_key(Opcode::SetField, 1, 2, m);
        // 600 pairs = 1200 consecutive CallMethod calls, exceeding INTERRUPT_INTERVAL (1000).
        for _ in 0..600 {
            b.ab_key(Opcode::GetField, 4, 1, m);
            b.ab(Opcode::Mov, 3, 1);
            b.call(Opcode::CallMethod, 5, 3, 0);
            b.ab_key(Opcode::GetField, 4, 1, m);
            b.ab(Opcode::Mov, 3, 1);
            b.call(Opcode::CallMethod, 5, 3, 0);
        }
        b.a(Opcode::Return, 5);
    });
    let thrown = run(&mut rt, root).unwrap_err();
    assert_eq!(rt.display(thrown.0).unwrap(), "InternalError: interrupted");

    // 2. When the second call in a consecutive CallMethod pair exceeds the
    //    stack limit, Call 1 (a real CallPlan::Update BitXor) must execute
    //    exactly once: skipping leaves x=10, replaying twice flips x back to
    //    10, and only exact single execution leaves observable OBS.x == 11.
    let mut rt = runtime();
    rt.set_stack_limit(4096);
    let x = rt.heap_mut().property_key_pinned("x").unwrap();
    let first_m = rt.heap_mut().property_key_pinned("first").unwrap();
    let second_m = rt.heap_mut().property_key_pinned("second").unwrap();
    let mask_key = rt.heap_mut().property_key_pinned("MASK").unwrap();
    let obs_key = rt.heap_mut().property_key_pinned("OBS").unwrap();
    // Exact 4-instruction CallPlan::Update body: this.x = this.x ^ MASK.
    let toggle_x = publish(&mut rt, layout(3), |b| {
        b.ab_key(Opcode::GetField, 1, 0, x);
        b.a_key(Opcode::GetGlobal, 2, mask_key);
        b.abc(Opcode::BitXor, 1, 1, 2);
        b.ab_key(Opcode::SetField, 0, 1, x);
        b.op(Opcode::ReturnUndefined);
    });
    assert_eq!(
        rt.units()
            .get(toggle_x)
            .instructions()
            .map(|i| i.op)
            .collect::<Vec<_>>(),
        vec![
            Opcode::GetField,
            Opcode::GetGlobal,
            Opcode::BitXor,
            Opcode::SetField,
            Opcode::ReturnUndefined,
        ]
    );
    let huge = publish(&mut rt, layout(5000), |b| {
        b.a_int(Opcode::LoadInt, 1, 7);
        b.a(Opcode::Return, 1);
    });
    let mut root_layout = layout(8);
    root_layout.children = vec![toggle_x, huge];
    let root = publish(&mut rt, root_layout, |b| {
        // MASK = 1
        b.a_int(Opcode::LoadInt, 2, 1);
        b.a_key(Opcode::DefineGlobal, 2, mask_key);
        // OBS = { x: 10, first: toggle_x, second: huge }
        b.a_count(Opcode::NewObject, 1, 3);
        b.a_int(Opcode::LoadInt, 2, 10);
        b.ab_key(Opcode::SetField, 1, 2, x);
        b.a_child(Opcode::MakeClosure, 2, 0);
        b.ab_key(Opcode::SetField, 1, 2, first_m);
        b.a_child(Opcode::MakeClosure, 2, 1);
        b.ab_key(Opcode::SetField, 1, 2, second_m);
        b.a_key(Opcode::DefineGlobal, 1, obs_key);

        // Warmup 1 (fills ICs): 10 ^ 1 = 11.
        b.ab_key(Opcode::GetField, 4, 1, first_m);
        b.ab(Opcode::Mov, 3, 1);
        b.call(Opcode::CallMethod, 5, 3, 0);
        // Warmup 2 (hits CallPlan::Update): 11 ^ 1 = 10.
        b.ab_key(Opcode::GetField, 4, 1, first_m);
        b.ab(Opcode::Mov, 3, 1);
        b.call(Opcode::CallMethod, 5, 3, 0);
        // Tested pair: Call 1 hits CallPlan::Update (10 ^ 1 = 11), Call 2 overflows.
        b.ab_key(Opcode::GetField, 4, 1, first_m);
        b.ab(Opcode::Mov, 3, 1);
        b.call(Opcode::CallMethod, 5, 3, 0);
        b.ab_key(Opcode::GetField, 4, 1, second_m);
        b.ab(Opcode::Mov, 3, 1);
        b.call(Opcode::CallMethod, 5, 3, 0);
        b.a(Opcode::Return, 5);
    });
    let thrown = run(&mut rt, root).unwrap_err();
    assert_eq!(
        rt.display(thrown.0).unwrap(),
        "InternalError: stack overflow"
    );
    // Verify CallPlan::Update actually hit inline ICs during Warmup 2 and Call 1.
    if let Some(stats) = rt.heap().ics().stats() {
        use oxide_core::vm::ic::IcKind;
        assert!(
            stats.mono_hits[IcKind::Get as usize] >= 2,
            "expected CallPlan::Update Get hits, got {:?}",
            stats.mono_hits
        );
        assert!(
            stats.mono_hits[IcKind::Global as usize] >= 2,
            "expected CallPlan::Update Global hits, got {:?}",
            stats.mono_hits
        );
        assert!(
            stats.mono_hits[IcKind::Set as usize] >= 2,
            "expected CallPlan::Update Set hits, got {:?}",
            stats.mono_hits
        );
    }
    // Read back observable OBS.x after stack-overflow unwind: must be 11
    // (10 -> 11 -> 10 -> 11). Both skipping Call 1 and replaying Call 1 twice
    // would produce 10 and fail this assertion.
    let read_obs = publish(&mut rt, layout(4), |b| {
        b.a_key(Opcode::GetGlobal, 1, obs_key);
        b.ab_key(Opcode::GetField, 2, 1, x);
        b.a(Opcode::Return, 2);
    });
    assert_eq!(run(&mut rt, read_obs), Ok(Value::int32(11)));
}
