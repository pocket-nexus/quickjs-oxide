//! The instruction format, the builder, the publication validator, the
//! disassembler, and the code-store and bytecode attach path. Every test
//! follows the rooting rule, so the suite also passes under
//! `--features gc-stress`.

use oxide_core::bytecode::builder::UnitLayout;
use oxide_core::bytecode::{
    Capture, CodeBuilder, CodeUnit, Format, Handler, Insn, Opcode, ValidateErrorKind, flags,
};
use oxide_core::heap::gc::HeapLimits;
use oxide_core::{CodeStore, PropertyKey, Runtime, Value};

fn layout(registers: u16) -> UnitLayout {
    UnitLayout {
        register_count: registers,
        parameter_count: 2,
        local_count: 2,
        ..UnitLayout::default()
    }
}

/// `function f(p0, p1) { var l0, l1; return; }` with `t0 ..` above.
fn unit(registers: u16, build: impl FnOnce(&mut CodeBuilder)) -> CodeUnit {
    let mut builder = CodeBuilder::new();
    build(&mut builder);
    builder.finish(layout(registers))
}

fn validate(unit: &CodeUnit) -> Result<(), ValidateErrorKind> {
    oxide_core::bytecode::validate::validate(unit, &|_| None).map_err(|error| error.kind)
}

#[test]
fn instruction_is_eight_bytes() {
    assert_eq!(size_of::<Insn>(), 8);
    assert_eq!(align_of::<Insn>(), 4);
    assert!(Opcode::ALL.len() <= 256);
    for (index, &op) in Opcode::ALL.iter().enumerate() {
        assert_eq!(op as usize, index);
    }
}

#[test]
fn constant_array_ranges_are_validated_without_wrapping() {
    for (first, count) in [(1, 2), (u32::MAX, 2), (0, u16::MAX)] {
        let mut code = unit(8, |b| {
            b.a_const_range(Opcode::NewArrayK, 5, first, count);
            b.op(Opcode::ReturnUndefined);
        });
        code.constant_count = 2;
        assert_eq!(validate(&code), Err(ValidateErrorKind::Constant(first)));
    }
}

#[test]
fn literal_finish_names_its_creator_and_object_register() {
    let make = |register, target| {
        unit(8, |b| {
            b.a_count(Opcode::NewObjectLit, 5, 2);
            b.a_int(Opcode::FinishObjectLit, register, target);
            b.op(Opcode::ReturnUndefined);
        })
    };
    assert_eq!(validate(&make(5, 0)), Ok(()));
    assert_eq!(validate(&make(6, 0)), Err(ValidateErrorKind::Target(0)));
    assert_eq!(validate(&make(5, 999)), Err(ValidateErrorKind::Target(999)));
}

/// Builds every opcode through the builder with format-specific operands,
/// publishes the unit and checks each disassembled line.
#[test]
fn every_opcode_round_trips_through_the_disassembler() {
    let key = PropertyKey::index(7).unwrap();
    let mut builder = CodeBuilder::new();
    let mut expected = Vec::new();
    // The spill opcodes need a spill scope: `spill_scope_accesses_validate`.
    let spill = [
        Opcode::NewSpill,
        Opcode::LoadSlot,
        Opcode::StoreSlot,
        Opcode::FinishObjectLit,
    ];
    for &op in Opcode::ALL.iter().filter(|op| !spill.contains(op)) {
        // Registers: this, p0, p1, l0, l1, t0 = 5, t1 = 6, ...
        let operands = match op.format() {
            Format::None => {
                builder.op(op);
                String::new()
            }
            Format::A => {
                builder.a(op, 5);
                "t0".into()
            }
            Format::AB => {
                builder.ab(op, 3, 1);
                "l0, p0".into()
            }
            Format::ABC => {
                builder.abc(op, 5, 1, 2);
                "t0, p0, p1".into()
            }
            Format::AInt => {
                builder.a_int(op, 3, -5);
                "l0, -5".into()
            }
            Format::ABInt if matches!(op, Opcode::ReuseObjectLit | Opcode::ReuseSpreadLit) => {
                let imm = 2 << 24;
                builder.ab_int(op, 8, 1, imm);
                format!("t3, p0, {imm}")
            }
            Format::ABInt
                if matches!(
                    op,
                    Opcode::NewPackedStruct
                        | Opcode::ReusePackedStruct
                        | Opcode::GuardPackedStruct
                ) =>
            {
                builder.ab_int(op, 8, 1, 0);
                "t3, p0, 0".into()
            }
            Format::ABInt => {
                builder.ab_int(op, 3, 3, 1);
                "l0, l0, 1".into()
            }
            Format::AConst => {
                builder.a_const(op, 6, 1);
                "t1, k1".into()
            }
            Format::AConstRange => {
                builder.a_const_range(op, 5, 1, 2);
                "t0, k1, 2".into()
            }
            Format::Key => {
                builder.key(op, key);
                "[7]".into()
            }
            Format::AKey => {
                builder.a_key(op, 0, key);
                "this, [7]".into()
            }
            Format::ABKey => {
                builder.ab_key(op, 5, 0, key);
                "t0, this, [7]".into()
            }
            Format::ACapture => {
                builder.a_capture(op, 4, 0);
                "l1, c0".into()
            }
            Format::ACount => {
                builder.a_count(op, 5, 2);
                "t0, 2".into()
            }
            Format::ABRange => {
                builder.ab_range(op, 5, 6, 3);
                "t0, [t1..t3]".into()
            }
            Format::AChild => {
                builder.a_child(op, 5, 0);
                "t0, fn0".into()
            }
            Format::Call => {
                builder.call(op, 5, 5, 2);
                "t0, t0, 2".into()
            }
            Format::Jump => {
                builder.jump(op, 0);
                "@0".into()
            }
            Format::AJump => {
                builder.a_jump(op, 1, 0);
                "p0, @0".into()
            }
            Format::ABJump => {
                builder.ab_jump(op, 1, 2, 0);
                "p0, p1, @0".into()
            }
            Format::AShortJump => {
                builder.a_short_jump(op, 1, -300, 0);
                "p0, -300, @0".into()
            }
            Format::AWide => {
                builder.a_wide(op, 5, 300);
                "t0, t295".into()
            }
        };
        expected.push((op, operands));
    }
    builder.op(Opcode::ReturnUndefined);
    let mut tmp_rt = Runtime::new(HeapLimits::default()).unwrap();
    let packed_key = tmp_rt.heap_mut().intern_latin1(b"x").unwrap();
    let unit = builder.finish(UnitLayout {
        register_count: 400,
        parameter_count: 2,
        local_count: 2,
        constant_count: 3,
        children: Vec::new(),
        captures: vec![Capture::None],
        name: "every".into(),
        packed_schemas: vec![oxide_core::PackedSchemaDesc {
            keys: vec![packed_key].into_boxed_slice(),
            types: vec![oxide_core::PackedFieldType::Number].into_boxed_slice(),
        }],
        ..UnitLayout::default()
    });
    // `MakeClosure fn0` needs one child: publish a leaf first.
    let mut store = CodeStore::default();
    let leaf = store.publish(unit_returning()).unwrap();
    let mut unit = unit;
    unit.children = vec![leaf].into();
    let id = store.publish(unit).unwrap();

    let text = oxide_core::bytecode::disassemble(
        store.get(id),
        &mut oxide_core::bytecode::disasm::key_placeholder,
    );
    let mut lines = text.lines();
    assert_eq!(
        lines.next(),
        Some(
            "every: params 2, locals 2, registers 400, constants 3, children 1, this slots 0, \
             cache sites 9"
        )
    );
    for (pc, (op, operands)) in expected.iter().enumerate() {
        let line = lines.next().unwrap();
        let operands = match store.get(id).code[pc].site() {
            Some(site) => format!("{operands}, ic{site}"),
            None => operands.clone(),
        };
        let wanted = format!("  {pc:04}  {:<20}{operands}", op.name());
        assert_eq!(line, wanted.trim_end(), "{}", op.name());
    }
    assert!(lines.next().unwrap().contains("ReturnUndefined"));
    assert_eq!(lines.next(), Some("  capture c0 <- none"));
    assert_eq!(lines.next(), None);
}

fn unit_returning() -> CodeUnit {
    let mut builder = CodeBuilder::new();
    builder.op(Opcode::ReturnUndefined);
    builder.finish(UnitLayout {
        register_count: 1,
        ..UnitLayout::default()
    })
}

#[test]
fn builder_patches_forward_jumps_and_decodes_operands() {
    let mut builder = CodeBuilder::new();
    let exit = builder.a_short_jump(Opcode::JNltI, 3, -2, 0);
    builder.ab_int(Opcode::AddI, 3, 3, i32::MIN);
    builder.a_capture(Opcode::LoadCaptured, 5, 0);
    let end = builder.pc();
    builder.patch_target(exit, end);
    builder.a(Opcode::Return, 3);
    let code = builder.code();
    assert_eq!(code[0].imm, 3);
    assert_eq!(code[0].short(), -2);
    assert_eq!(code[1].int(), i32::MIN);
    assert_eq!(code[2].imm, 0);
    let mut unit = builder.finish(layout(6));
    unit.captures = vec![Capture::None].into();
    assert_eq!(validate(&unit), Ok(()));
    assert_eq!(unit.temp_base(), 5);
    assert!(unit.debug.positions.is_empty());
}

#[test]
#[should_panic(expected = "has no jump target")]
fn patching_a_non_jump_panics() {
    let mut builder = CodeBuilder::new();
    let pc = builder.ab(Opcode::Mov, 1, 2);
    builder.patch_target(pc, 0);
}

#[test]
fn validator_accepts_a_minimal_unit() {
    assert_eq!(validate(&unit_returning()), Ok(()));
}

#[test]
fn validator_rejects_each_malformation() {
    use ValidateErrorKind as E;
    let ret = |b: &mut CodeBuilder| {
        b.op(Opcode::ReturnUndefined);
    };
    let cases: Vec<(&str, CodeUnit, ValidateErrorKind)> = vec![
        ("empty", unit(6, |_| {}), E::EmptyCode),
        (
            "falls off the end",
            unit(6, |b| {
                b.ab(Opcode::Mov, 1, 2);
            }),
            E::FallsOffEnd,
        ),
        (
            "conditional jump last",
            unit(6, |b| {
                b.a_jump(Opcode::JTrue, 1, 0);
            }),
            E::FallsOffEnd,
        ),
        ("layout overflow", unit(4, ret), E::LayoutOverflow),
        (
            "register a",
            unit(6, |b| {
                b.a(Opcode::LoadNull, 6);
                ret(b);
            }),
            E::Register(6),
        ),
        (
            "register b",
            unit(6, |b| {
                b.ab(Opcode::Mov, 1, 200);
                ret(b);
            }),
            E::Register(200),
        ),
        (
            "register c",
            unit(6, |b| {
                b.abc(Opcode::Add, 1, 2, 9);
                ret(b);
            }),
            E::Register(9),
        ),
        (
            "compare-jump register",
            unit(6, |b| {
                b.ab_jump(Opcode::JLt, 1, 7, 0);
                ret(b);
            }),
            E::Register(7),
        ),
        (
            "jump target",
            unit(6, |b| {
                b.jump(Opcode::Jmp, 2);
                ret(b);
            }),
            E::Target(2),
        ),
        (
            "short compare-jump target",
            unit(6, |b| {
                b.a_short_jump(Opcode::JEqI, 1, 0, 99);
                ret(b);
            }),
            E::Target(99),
        ),
        (
            "constant",
            unit(6, |b| {
                b.a_const(Opcode::LoadConst, 1, 0);
                ret(b);
            }),
            E::Constant(0),
        ),
        (
            "child",
            unit(6, |b| {
                b.a_child(Opcode::MakeClosure, 1, 0);
                ret(b);
            }),
            E::Child(0),
        ),
        (
            "call window",
            unit(6, |b| {
                b.call(Opcode::Call, 5, 4, 2);
                ret(b);
            }),
            E::CallWindow,
        ),
        (
            "method call window",
            unit(6, |b| {
                b.call(Opcode::CallMethod, 5, 5, 0);
                ret(b);
            }),
            E::CallWindow,
        ),
        (
            "capture",
            unit(6, |b| {
                b.a_capture(Opcode::LoadCaptured, 5, 0);
                ret(b);
            }),
            E::Capture(0),
        ),
        (
            "array range",
            unit(6, |b| {
                b.ab_range(Opcode::NewArray, 5, 5, 2);
                ret(b);
            }),
            E::RegisterRange,
        ),
        (
            "wide register",
            unit(6, |b| {
                b.a_wide(Opcode::LoadWide, 5, 6);
                ret(b);
            }),
            E::WideRegister(6),
        ),
    ];
    for (name, unit, kind) in cases {
        assert_eq!(validate(&unit), Err(kind), "{name}");
    }

    let mut unpublished = unit_returning();
    unpublished.children = vec![CodeStore::default().publish(unit_returning()).unwrap()].into();
    assert_eq!(
        oxide_core::bytecode::validate::validate(&unpublished, &|_| None).map_err(|e| e.kind),
        Err(E::UnpublishedChild(0))
    );
    assert_eq!(
        {
            let published = [unit_returning()];
            oxide_core::bytecode::validate::validate(&unpublished, &|id: oxide_core::CodeUnitId| {
                published.get(id.index() as usize)
            })
        },
        Ok(())
    );
    let mut capturing = unit_returning();
    capturing.captures = vec![Capture::Register(1)].into();
    assert_eq!(
        {
            let published = [capturing.clone()];
            oxide_core::bytecode::validate::validate(&unpublished, &|id: oxide_core::CodeUnitId| {
                published.get(id.index() as usize)
            })
        }
        .map_err(|e| e.kind),
        Err(E::ChildCapture(1)),
        "the parent has one register"
    );
    capturing.captures = vec![Capture::Outer(0)].into();
    assert_eq!(
        {
            let published = [capturing];
            oxide_core::bytecode::validate::validate(&unpublished, &|id: oxide_core::CodeUnitId| {
                published.get(id.index() as usize)
            })
        }
        .map_err(|e| e.kind),
        Err(E::ChildCapture(0)),
        "the parent has no captures"
    );

    let position = |pc| oxide_core::bytecode::SourcePosition {
        pc,
        line: 1,
        column: 1,
    };
    let mut lines = unit_returning();
    lines.debug.positions = vec![position(0), position(9)].into();
    assert_eq!(validate(&lines), Err(E::LineTable));
    lines.debug.positions = vec![position(0), position(0)].into();
    assert_eq!(validate(&lines), Err(E::LineTable));
    lines.debug.positions = vec![position(0)].into();
    assert_eq!(validate(&lines), Ok(()));

    let mut arrow = unit_returning();
    arrow.flags = flags::ARROW | flags::CONSTRUCTOR;
    assert_eq!(validate(&arrow), Err(E::Flags));
}

#[test]
fn validator_checks_handler_ranges_and_nesting() {
    use ValidateErrorKind as E;
    let with = |handlers: &[Handler]| {
        let mut unit = unit(6, |b| {
            for _ in 0..5 {
                b.op(Opcode::Nop);
            }
            b.op(Opcode::ReturnUndefined);
        });
        unit.handlers = handlers.into();
        validate(&unit)
    };
    let h = |start, end, target, register| Handler {
        start,
        end,
        target,
        register,
    };
    assert_eq!(with(&[h(0, 4, 5, 5)]), Ok(()));
    assert_eq!(with(&[h(1, 2, 5, 5), h(0, 4, 5, 5)]), Ok(()), "inner first");
    assert_eq!(with(&[h(0, 2, 5, 5), h(2, 4, 5, 5)]), Ok(()), "disjoint");
    assert_eq!(with(&[h(2, 2, 5, 5)]), Err(E::HandlerRange));
    assert_eq!(with(&[h(0, 7, 5, 5)]), Err(E::HandlerRange));
    assert_eq!(with(&[h(0, 4, 6, 5)]), Err(E::Target(6)));
    assert_eq!(with(&[h(0, 4, 5, 6)]), Err(E::Register(6)));
    assert_eq!(
        with(&[h(0, 4, 5, 5), h(1, 2, 5, 5)]),
        Err(E::HandlerNesting),
        "outer first"
    );
    assert_eq!(
        with(&[h(0, 3, 5, 5), h(2, 4, 5, 5)]),
        Err(E::HandlerNesting),
        "overlap"
    );
}

#[test]
fn publication_validates_and_the_store_walks_trees_in_pre_order() {
    let mut store = CodeStore::default();
    let a = store.publish(unit_returning()).unwrap();
    let b = store.publish(unit_returning()).unwrap();
    let mut middle = unit_returning();
    middle.children = vec![b].into();
    let middle = store.publish(middle).unwrap();
    let mut root = unit_returning();
    root.children = vec![a, middle].into();
    let root = store.publish(root).unwrap();
    assert_eq!(store.tree(root), [root, a, middle, b]);
    let error = store.publish(unit(6, |_| {})).unwrap_err();
    assert_eq!(error.kind, ValidateErrorKind::EmptyCode);
    assert_eq!(store.len(), 4, "a rejected unit is not appended");
}

/// The attach path: a tree of code units instantiated as a function whose
/// bytecode records hold the constants and child links, traced through
/// collections (every allocation collects under `gc-stress`).
#[test]
fn instantiated_functions_trace_constants_and_children() {
    let mut runtime = Runtime::new(HeapLimits::default()).unwrap();
    let mut leaf = unit_returning();
    leaf.constant_count = 1;
    let leaf = runtime.publish(leaf).unwrap();
    let mut root = unit(6, |b| {
        b.a_const(Opcode::LoadConst, 5, 1);
        b.a_child(Opcode::MakeClosure, 5, 0);
        b.op(Opcode::ReturnUndefined);
    });
    root.constant_count = 2;
    root.children = vec![leaf].into();
    let root = runtime.publish(root).unwrap();

    let heap = runtime.heap_mut();
    let mark = heap.roots().mark();
    let root_text = heap.alloc_string("root constant").unwrap();
    heap.roots().push(Value::string(root_text));
    let leaf_text = heap.alloc_string("leaf constant").unwrap();
    heap.roots().truncate(mark);
    // Both strings are unrooted now; `instantiate` roots them for its call.
    let root_constants = [Value::int32(1), Value::string(root_text)];
    let leaf_constants = [Value::string(leaf_text)];
    let function = runtime
        .instantiate(root, &[&root_constants, &leaf_constants])
        .unwrap();
    let handle = runtime.hold(Value::object(function));
    runtime.heap_mut().collect();

    let heap = runtime.heap();
    let bytecode = heap.function_bytecode(function).unwrap();
    assert_eq!(heap.bytecode_unit(bytecode), root);
    assert_eq!(heap.bytecode_constants(bytecode), &root_constants);
    assert_eq!(
        heap.bytecode_constant(bytecode, 1),
        Value::string(root_text)
    );
    let child = heap.bytecode_child(bytecode, 0);
    assert_eq!(heap.bytecode_unit(child), leaf);
    assert_eq!(heap.bytecode_constants(child), &leaf_constants);
    assert_eq!(heap.live_bytecodes(), 2);

    // MakeClosure: a closure over the child record, reachable through the
    // held parent. The closure itself is unrooted and dies.
    let closure = runtime.heap_mut().alloc_closure(None, None, child).unwrap();
    assert_eq!(runtime.heap().function_bytecode(closure), Some(child));
    let closure_handle = runtime.hold(Value::object(closure));
    runtime.release(handle);
    runtime.heap_mut().collect();
    let heap = runtime.heap();
    assert!(!heap.is_live(Value::object(function)));
    assert!(!heap.is_live(Value::string(root_text)));
    assert!(
        heap.is_live(Value::string(leaf_text)),
        "the closure keeps its unit"
    );
    assert_eq!(heap.live_bytecodes(), 1);

    runtime.release(closure_handle);
    runtime.heap_mut().collect();
    let heap = runtime.heap();
    assert!(!heap.is_live(Value::string(leaf_text)));
    assert_eq!(heap.live_bytecodes(), 0);
    assert_eq!(runtime.code().len(), 2, "code units are not collected");
}

#[test]
fn runtime_disassembly_spells_atom_keys() {
    let mut runtime = Runtime::new(HeapLimits::default()).unwrap();
    let key = runtime.heap_mut().property_key("length").unwrap();
    let mut builder = CodeBuilder::new();
    builder.ab_key(Opcode::GetField, 5, 1, key);
    builder.a(Opcode::Return, 5);
    let id = runtime.publish(builder.finish(layout(6))).unwrap();
    let text = runtime.disassemble(id);
    assert!(
        text.contains("GetField            t0, p0, .length"),
        "{text}"
    );
}

/// Cache-site numbering: field sites first in instruction order, then the
/// global forms, then `new`; one entry per site.
#[test]
fn cache_sites_are_numbered_per_unit() {
    let key = PropertyKey::index(7).unwrap();
    let unit = unit(8, |b| {
        b.call(Opcode::New, 5, 5, 0);
        b.a_key(Opcode::GetGlobal, 5, key);
        b.ab_key(Opcode::GetField, 5, 5, key);
        b.a_key(Opcode::SetGlobal, 5, key);
        b.ab_key(Opcode::SetField, 5, 5, key);
        b.op(Opcode::ReturnUndefined);
    });
    let sites: Vec<Option<u32>> = unit.code.iter().map(|insn| insn.site()).collect();
    assert_eq!(sites, [Some(4), Some(2), Some(0), Some(3), Some(1), None]);
    assert_eq!(unit.ic_count, 5);
    assert_eq!(validate(&unit), Ok(()));

    let mut bad = unit.clone();
    bad.code[2].c = 5;
    assert_eq!(validate(&bad), Err(ValidateErrorKind::Site(5)));
    let mut bad = unit;
    bad.code[0].imm = 9;
    assert_eq!(validate(&bad), Err(ValidateErrorKind::Site(9)));
}

/// Past 255 named-property sites the rest share the reserved site 255.
#[test]
fn field_sites_past_255_share_the_reserved_site() {
    let key = PropertyKey::index(7).unwrap();
    let unit = unit(8, |b| {
        for _ in 0..300 {
            b.ab_key(Opcode::GetField, 5, 5, key);
        }
        b.a_key(Opcode::GetGlobal, 5, key);
        b.op(Opcode::ReturnUndefined);
    });
    assert_eq!(unit.code[254].site(), Some(254));
    assert_eq!(unit.code[255].site(), Some(255));
    assert_eq!(unit.code[299].site(), Some(255));
    assert_eq!(unit.code[300].site(), Some(256));
    assert_eq!(unit.ic_count, 257);
    assert_eq!(validate(&unit), Ok(()));
}

/// Publication gives each unit its own range of the cache store.
#[test]
fn publication_reserves_cache_entries() {
    let key = PropertyKey::index(7).unwrap();
    let mut runtime = Runtime::new(HeapLimits::default()).unwrap();
    let before = runtime.heap().ics().len();
    let two = |b: &mut CodeBuilder| {
        b.ab_key(Opcode::GetField, 5, 5, key);
        b.ab_key(Opcode::GetField, 5, 5, key);
        b.op(Opcode::ReturnUndefined);
    };
    let first = runtime.publish(unit(8, two)).unwrap();
    let second = runtime.publish(unit(8, two)).unwrap();
    assert_eq!(runtime.code().get(first).ic_base as usize, before);
    assert_eq!(runtime.code().get(second).ic_base as usize, before + 2);
    assert_eq!(runtime.heap().ics().len(), before + 4);
    assert_eq!(runtime.heap().ics().filled(), 0);
}

/// A function with more locals than the window keeps the rest in a spill
/// scope: its accesses must name the unit's spill register and a slot.
#[test]
fn spill_scope_accesses_validate() {
    let spilled = |build: &dyn Fn(&mut CodeBuilder)| {
        let mut builder = CodeBuilder::new();
        build(&mut builder);
        builder.op(Opcode::ReturnUndefined);
        builder.finish(UnitLayout {
            register_count: 8,
            parameter_count: 1,
            local_count: 4,
            spill_register: Some(4),
            spill_slots: 2,
            ..UnitLayout::default()
        })
    };
    let unit = spilled(&|b| {
        b.a_count(Opcode::NewSpill, 4, 2);
        b.ab_int(Opcode::StoreSlot, 5, 4, 1);
        b.ab_int(Opcode::LoadSlot, 6, 4, 0);
    });
    assert_eq!(validate(&unit), Ok(()));
    assert_eq!(unit.temp_base(), 5);
    let text = oxide_core::bytecode::disassemble(
        &unit,
        &mut oxide_core::bytecode::disasm::key_placeholder,
    );
    assert!(text.contains("StoreSlot           t0, spill, 1"), "{text}");
    for bad in [
        spilled(&|b| {
            b.ab_int(Opcode::LoadSlot, 6, 4, 2);
        }),
        spilled(&|b| {
            b.ab_int(Opcode::LoadSlot, 6, 5, 0);
        }),
        spilled(&|b| {
            b.a_count(Opcode::NewSpill, 4, 3);
        }),
    ] {
        assert_eq!(validate(&bad), Err(ValidateErrorKind::Spill));
    }
}

#[test]
fn perceus_ownership_verifier_accepts_linear_and_rejects_aliases() {
    use oxide_core::bytecode::builder::UnitLayout;

    // Valid `PERCEUS_UNIQUE` unit: borrows `r1` via `GetField`, reuses `r1` via `ReuseObjectLit`, and returns `t0`.
    let mut good = CodeBuilder::new();
    good.ab_int(Opcode::ReuseObjectLit, 2, 1, 2 << 24);
    good.a(Opcode::Return, 2);
    let good_unit = good.finish(UnitLayout {
        register_count: 5,
        parameter_count: 1,
        constant_count: 2,
        flags: flags::PERCEUS_UNIQUE,
        ..UnitLayout::default()
    });
    assert_eq!(validate(&good_unit), Ok(()));

    // Valid tracked `NewObjectLit` -> `MoveUnique` -> `EscapeReg` -> `Mov` -> `DropReg`.
    let mut moved = CodeBuilder::new();
    moved.raw(Insn::new(Opcode::NewObjectLit, 2, 1, 0, 2));
    moved.ab(Opcode::MoveUnique, 1, 2);
    moved.a(Opcode::EscapeReg, 1);
    moved.ab(Opcode::Mov, 3, 1);
    moved.a(Opcode::DropReg, 1);
    moved.op(Opcode::ReturnUndefined);
    let moved_unit = moved.finish(UnitLayout {
        register_count: 5,
        local_count: 1,
        ..UnitLayout::default()
    });
    assert_eq!(validate(&moved_unit), Ok(()));

    // Rejects untracked `Mov` of a `MaybeUnique` register (`UnescapedUnique(2)`).
    let mut bad_mov = CodeBuilder::new();
    bad_mov.raw(Insn::new(Opcode::NewObjectLit, 2, 1, 0, 2));
    bad_mov.ab(Opcode::Mov, 1, 2);
    bad_mov.op(Opcode::ReturnUndefined);
    let bad_mov_unit = bad_mov.finish(UnitLayout {
        register_count: 5,
        local_count: 1,
        ..UnitLayout::default()
    });
    assert_eq!(
        validate(&bad_mov_unit),
        Err(ValidateErrorKind::UnescapedUnique(2))
    );

    // Rejects returning a `MaybeUnique` register from a non-`PERCEUS_UNIQUE` unit.
    let mut bad_ret = CodeBuilder::new();
    bad_ret.raw(Insn::new(Opcode::NewObjectLit, 2, 1, 0, 2));
    bad_ret.a(Opcode::Return, 2);
    let bad_ret_unit = bad_ret.finish(UnitLayout {
        register_count: 5,
        ..UnitLayout::default()
    });
    assert_eq!(
        validate(&bad_ret_unit),
        Err(ValidateErrorKind::UnescapedUnique(2))
    );

    // Rejects `ReuseObjectLit` whose `donor` (`b`) overlaps `[dst..dst+count)`.
    let mut bad_reuse = CodeBuilder::new();
    bad_reuse.ab_int(Opcode::ReuseObjectLit, 1, 2, 2 << 24);
    bad_reuse.op(Opcode::ReturnUndefined);
    let bad_reuse_unit = bad_reuse.finish(UnitLayout {
        register_count: 5,
        parameter_count: 2,
        constant_count: 2,
        flags: flags::PERCEUS_UNIQUE,
        ..UnitLayout::default()
    });
    assert_eq!(
        validate(&bad_reuse_unit),
        Err(ValidateErrorKind::ReuseRange)
    );

    // Valid `UniqueParent` ownership transfer (`InitField` + `LoadUndefined` + 2-step `GetField` + `DropReg`).
    let key0 = PropertyKey::index(0).unwrap();
    let key1 = PropertyKey::index(1).unwrap();
    let mut nested = CodeBuilder::new();
    nested.raw(Insn::new(Opcode::NewObjectLit, 1, 1, 0, 2)); // r1 = MaybeUnique (parent)
    nested.raw(Insn::new(Opcode::NewObjectLit, 2, 1, 0, 2)); // r2 = MaybeUnique (child)
    nested.raw(Insn::new(Opcode::InitField, 1, 2, 0, key0.raw())); // r1 = UniqueParent, r2 = Borrowed
    nested.a(Opcode::LoadUndefined, 2); // r2 = Primitive
    nested.ab_key(Opcode::GetField, 3, 1, key0); // r3 = Borrowed
    nested.ab_key(Opcode::GetField, 3, 3, key1); // r3 = Safe
    nested.a(Opcode::DropReg, 1); // no Borrowed reg -> ok!
    nested.a(Opcode::Return, 3);
    let nested_unit = nested.finish(UnitLayout {
        register_count: 5,
        local_count: 1,
        ..UnitLayout::default()
    });
    assert_eq!(validate(&nested_unit), Ok(()));

    // Rejects `DropReg` on a `UniqueParent` while another register still holds a `Borrowed` child.
    let mut bad_drop_borrowed = CodeBuilder::new();
    bad_drop_borrowed.raw(Insn::new(Opcode::NewObjectLit, 1, 1, 0, 2));
    bad_drop_borrowed.raw(Insn::new(Opcode::NewObjectLit, 2, 1, 0, 2));
    bad_drop_borrowed.raw(Insn::new(Opcode::InitField, 1, 2, 0, key0.raw()));
    bad_drop_borrowed.a(Opcode::LoadUndefined, 2);
    bad_drop_borrowed.ab_key(Opcode::GetField, 3, 1, key0); // r3 = Borrowed
    bad_drop_borrowed.a(Opcode::DropReg, 1); // UAF hazard: r3 still borrows child!
    bad_drop_borrowed.op(Opcode::ReturnUndefined);
    let bad_drop_unit = bad_drop_borrowed.finish(UnitLayout {
        register_count: 5,
        local_count: 1,
        ..UnitLayout::default()
    });
    assert_eq!(
        validate(&bad_drop_unit),
        Err(ValidateErrorKind::UnescapedUnique(3))
    );

    // Rejects escaping a `Borrowed` register via `Mov` or `Return`.
    let mut bad_ret_borrowed = CodeBuilder::new();
    bad_ret_borrowed.raw(Insn::new(Opcode::NewObjectLit, 1, 1, 0, 2));
    bad_ret_borrowed.raw(Insn::new(Opcode::NewObjectLit, 2, 1, 0, 2));
    bad_ret_borrowed.raw(Insn::new(Opcode::InitField, 1, 2, 0, key0.raw()));
    bad_ret_borrowed.a(Opcode::LoadUndefined, 2);
    bad_ret_borrowed.ab_key(Opcode::GetField, 3, 1, key0); // r3 = Borrowed
    bad_ret_borrowed.a(Opcode::Return, 3);
    let bad_ret_borrowed_unit = bad_ret_borrowed.finish(UnitLayout {
        register_count: 5,
        local_count: 1,
        ..UnitLayout::default()
    });
    assert_eq!(
        validate(&bad_ret_borrowed_unit),
        Err(ValidateErrorKind::UnescapedUnique(3))
    );

    // Valid `PERCEUS_CTOR`: `this` (`r0`) written via `SetField` and returned implicitly.
    let mut good_ctor = CodeBuilder::new();
    good_ctor.ab_key(Opcode::SetField, 0, 1, key0);
    good_ctor.op(Opcode::ReturnUndefined);
    let good_ctor_unit = good_ctor.finish(UnitLayout {
        register_count: 3,
        parameter_count: 1,
        flags: flags::CONSTRUCTOR | flags::PERCEUS_CTOR,
        ..UnitLayout::default()
    });
    assert_eq!(validate(&good_ctor_unit), Ok(()));

    // Rejects `PERCEUS_CTOR` that escapes `this` (`r0`) via `Mov`.
    let mut bad_ctor = CodeBuilder::new();
    bad_ctor.ab(Opcode::Mov, 2, 0);
    bad_ctor.op(Opcode::ReturnUndefined);
    let bad_ctor_unit = bad_ctor.finish(UnitLayout {
        register_count: 3,
        parameter_count: 1,
        flags: flags::CONSTRUCTOR | flags::PERCEUS_CTOR,
        ..UnitLayout::default()
    });
    assert_eq!(
        validate(&bad_ctor_unit),
        Err(ValidateErrorKind::UnescapedUnique(0))
    );

    // Rejects untracked escape of `NewArray(c=1)` and `ConcatN(c=1)`.
    let mut bad_arr = CodeBuilder::new();
    bad_arr.raw(Insn::new(Opcode::NewArray, 1, 1, 1, 0));
    bad_arr.a(Opcode::Return, 1);
    let bad_arr_unit = bad_arr.finish(UnitLayout {
        register_count: 3,
        ..UnitLayout::default()
    });
    assert_eq!(
        validate(&bad_arr_unit),
        Err(ValidateErrorKind::UnescapedUnique(1))
    );

    let mut bad_str = CodeBuilder::new();
    bad_str.a_int(Opcode::LoadInt, 1, 1);
    bad_str.a_int(Opcode::LoadInt, 2, 2);
    bad_str.raw(Insn::new(Opcode::ConcatN, 1, 1, 1, 2));
    bad_str.a(Opcode::Return, 1);
    let bad_str_unit = bad_str.finish(UnitLayout {
        register_count: 4,
        ..UnitLayout::default()
    });
    assert_eq!(
        validate(&bad_str_unit),
        Err(ValidateErrorKind::UnescapedUnique(1))
    );

    // Valid borrowed parameter (`borrow_args = 0b10` on `PERCEUS_UNIQUE`):
    // `r1` is linear owned (`MaybeUnique`), `r2` is `BorrowedParam`, read via `GetField`.
    let mut good_borrow_param = CodeBuilder::new();
    good_borrow_param.ab_key(Opcode::GetField, 3, 2, key0);
    good_borrow_param.ab_key(Opcode::GetField, 4, 1, key1);
    good_borrow_param.ab_int(Opcode::ReuseObjectLit, 3, 1, 2 << 24);
    good_borrow_param.a(Opcode::Return, 3);
    let good_borrow_unit = good_borrow_param.finish(UnitLayout {
        register_count: 6,
        parameter_count: 2,
        constant_count: 2,
        flags: flags::PERCEUS_UNIQUE,
        borrow_args: 0b10,
        ..UnitLayout::default()
    });
    assert_eq!(validate(&good_borrow_unit), Ok(()));

    // Rejects `DropReg` or `Return` on a `BorrowedParam` (`r1` when `borrow_args = 0b01`).
    let mut bad_drop_borrowed_param = CodeBuilder::new();
    bad_drop_borrowed_param.a(Opcode::DropReg, 1);
    bad_drop_borrowed_param.op(Opcode::ReturnUndefined);
    let bad_drop_bp_unit = bad_drop_borrowed_param.finish(UnitLayout {
        register_count: 3,
        parameter_count: 1,
        borrow_args: 0b01,
        ..UnitLayout::default()
    });
    assert_eq!(
        validate(&bad_drop_bp_unit),
        Err(ValidateErrorKind::UnescapedUnique(1))
    );

    let mut bad_ret_borrowed_param = CodeBuilder::new();
    bad_ret_borrowed_param.a(Opcode::Return, 1);
    let bad_ret_bp_unit = bad_ret_borrowed_param.finish(UnitLayout {
        register_count: 3,
        parameter_count: 1,
        borrow_args: 0b01,
        ..UnitLayout::default()
    });
    assert_eq!(
        validate(&bad_ret_bp_unit),
        Err(ValidateErrorKind::UnescapedUnique(1))
    );

    // Rejects self-aliasing `step(s, s)` where `s` is moved to arg0 AND borrowed to arg1!
    let mut bad_self_alias = CodeBuilder::new();
    bad_self_alias.raw(Insn::new(Opcode::NewObjectLit, 1, 1, 0, 2)); // r1 = MaybeUnique
    bad_self_alias.a(Opcode::LoadUndefined, 2); // r2 = callee (Safe/Primitive)
    bad_self_alias.ab(Opcode::MoveUnique, 3, 1); // r3 = MaybeUnique (arg0)
    bad_self_alias.ab(Opcode::BorrowReg, 4, 3); // freezes r3 -> UniqueFrozen, r4 = BorrowedLocal!
    bad_self_alias.raw(Insn::new(Opcode::CallPerceus, 2, 2, 2, 0b10)); // linear arg0 is UniqueFrozen -> REJECT!
    bad_self_alias.a(Opcode::DropReg, 2);
    bad_self_alias.op(Opcode::ReturnUndefined);
    let bad_self_alias_unit = bad_self_alias.finish(UnitLayout {
        register_count: 6,
        local_count: 1,
        ..UnitLayout::default()
    });
    assert_eq!(
        validate(&bad_self_alias_unit),
        Err(ValidateErrorKind::UnescapedUnique(3))
    );

    // Valid `view(c, m)`: `c` (r1) linear moved to arg0, `m` (r2) borrowed to arg1;
    // after `CallPerceus`, `m` (r2) unfreezes back to `MaybeUnique` and can be dropped!
    let mut good_borrow_call = CodeBuilder::new();
    good_borrow_call.raw(Insn::new(Opcode::NewObjectLit, 1, 1, 0, 2)); // c
    good_borrow_call.raw(Insn::new(Opcode::NewObjectLit, 2, 1, 0, 2)); // m
    good_borrow_call.a(Opcode::LoadUndefined, 3); // callee
    good_borrow_call.ab(Opcode::MoveUnique, 4, 1); // arg0 = move c
    good_borrow_call.ab(Opcode::BorrowReg, 5, 2); // arg1 = borrow m (r2 frozen)
    good_borrow_call.raw(Insn::new(Opcode::CallPerceus, 3, 3, 2, 0b10)); // unfreezes r2!
    good_borrow_call.a(Opcode::DropReg, 3);
    good_borrow_call.a(Opcode::DropReg, 2); // r2 is MaybeUnique again -> ok!
    good_borrow_call.op(Opcode::ReturnUndefined);
    let good_borrow_call_unit = good_borrow_call.finish(UnitLayout {
        register_count: 7,
        local_count: 2,
        ..UnitLayout::default()
    });
    assert_eq!(validate(&good_borrow_call_unit), Ok(()));

    // Valid `ToObject` destructuring + `LoadUndefined` unfreeze + `DropReg`.
    let mut good_destructure = CodeBuilder::new();
    good_destructure.raw(Insn::new(Opcode::NewObjectLit, 1, 1, 0, 2)); // r1 = MaybeUnique
    good_destructure.ab(Opcode::ToObject, 2, 1); // r1 = UniqueFrozen, r2 = BorrowedLocal
    good_destructure.ab_key(Opcode::GetField, 3, 2, key0); // r3 = Safe
    good_destructure.a(Opcode::LoadUndefined, 2); // clears BorrowedLocal -> unfreezes r1!
    good_destructure.a(Opcode::DropReg, 1); // r1 is MaybeUnique again -> ok!
    good_destructure.a(Opcode::Return, 3);
    let good_destr_unit = good_destructure.finish(UnitLayout {
        register_count: 5,
        local_count: 1,
        ..UnitLayout::default()
    });
    assert_eq!(validate(&good_destr_unit), Ok(()));

    // Rejects `DropReg` while `ToObject` borrow (`r2`) is still live (`r1` is `UniqueFrozen`).
    let mut bad_destructure = CodeBuilder::new();
    bad_destructure.raw(Insn::new(Opcode::NewObjectLit, 1, 1, 0, 2));
    bad_destructure.ab(Opcode::ToObject, 2, 1);
    bad_destructure.a(Opcode::DropReg, 1); // UAF hazard: r2 still aliases r1!
    bad_destructure.op(Opcode::ReturnUndefined);
    let bad_destr_unit = bad_destructure.finish(UnitLayout {
        register_count: 4,
        local_count: 1,
        ..UnitLayout::default()
    });
    assert_eq!(
        validate(&bad_destr_unit),
        Err(ValidateErrorKind::UnescapedUnique(1))
    );

    // Valid `IsUniqueSpread` + `ReuseSpreadLit` (0 overrides and 1 override).
    let mut good_spread = CodeBuilder::new();
    good_spread.ab(Opcode::IsUniqueSpread, 2, 1);
    good_spread.a_int(Opcode::LoadInt, 2, 42);
    good_spread.ab_int(Opcode::ReuseSpreadLit, 2, 1, 1 << 24);
    good_spread.a(Opcode::Return, 2);
    let good_spread_unit = good_spread.finish(UnitLayout {
        register_count: 4,
        parameter_count: 1,
        constant_count: 1,
        flags: flags::PERCEUS_UNIQUE,
        ..UnitLayout::default()
    });
    assert_eq!(validate(&good_spread_unit), Ok(()));

    // Rejects invalid `borrow_args` bit past `parameter_count` or bit 0 on `PERCEUS_UNIQUE`.
    let mut bad_flags = CodeBuilder::new();
    bad_flags.op(Opcode::ReturnUndefined);
    let bad_flags_unit = bad_flags.finish(UnitLayout {
        register_count: 2,
        parameter_count: 1,
        flags: flags::PERCEUS_UNIQUE,
        borrow_args: 0b01,
        ..UnitLayout::default()
    });
    assert_eq!(validate(&bad_flags_unit), Err(ValidateErrorKind::Flags));
}
