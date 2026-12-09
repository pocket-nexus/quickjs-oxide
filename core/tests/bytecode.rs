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
            b.a(Opcode::Return, 0);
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
            b.a(Opcode::Return, 0);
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
            Format::ABInt if matches!(op, Opcode::NewPackedStruct | Opcode::ReusePackedStruct) => {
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
                let c = u8::from(op.name() == "JCmpF32");
                builder.raw(Insn::new(op, 1, 2, c, 0));
                "p0, p1, @0".into()
            }
            Format::AShortJump => {
                builder.a_short_jump(op, 1, -300, 0);
                "p0, -300, @0".into()
            }
            Format::ABCInt => {
                builder.abc_int(op, 5, 1, 2, 1);
                "t0, p0, p1, 1".into()
            }
        };
        expected.push((op, operands));
    }
    builder.a(Opcode::Return, 0);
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
    assert!(lines.next().unwrap().contains("Return"));
    assert_eq!(lines.next(), Some("  capture c0 <- none"));
    assert_eq!(lines.next(), None);
}

fn unit_returning() -> CodeUnit {
    let mut builder = CodeBuilder::new();
    builder.a(Opcode::Return, 0);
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
        b.a(Opcode::Return, 0);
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
                b.a(Opcode::LoadUndefined, 0);
            }
            b.a(Opcode::Return, 0);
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
        b.a(Opcode::Return, 0);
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
        b.a(Opcode::Return, 0);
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
        b.a(Opcode::Return, 0);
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
        b.a(Opcode::Return, 0);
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
        builder.a(Opcode::Return, 0);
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
    moved.a(Opcode::Return, 0);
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
    bad_mov.a(Opcode::Return, 0);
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
    bad_reuse.a(Opcode::Return, 0);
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
    bad_drop_borrowed.a(Opcode::Return, 0);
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
    good_ctor.a(Opcode::LoadUndefined, 2);
    good_ctor.a(Opcode::Return, 2);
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
    bad_ctor.a(Opcode::Return, 2);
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
    bad_drop_borrowed_param.a(Opcode::Return, 0);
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
    bad_self_alias.a(Opcode::Return, 0);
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
    good_borrow_call.a(Opcode::Return, 0);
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
    bad_destructure.a(Opcode::Return, 0);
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
    bad_flags.a(Opcode::Return, 0);
    let bad_flags_unit = bad_flags.finish(UnitLayout {
        register_count: 2,
        parameter_count: 1,
        flags: flags::PERCEUS_UNIQUE,
        borrow_args: 0b01,
        ..UnitLayout::default()
    });
    assert_eq!(validate(&bad_flags_unit), Err(ValidateErrorKind::Flags));
}

#[test]
fn validator_closes_perceus_packed_and_tree_soundness_gaps() {
    use oxide_core::bytecode::perceus_flags;
    use oxide_core::heap::packed::{PackedFieldType, PackedSchemaDesc};

    let key_a = PropertyKey::index(0).unwrap();
    let key_b = PropertyKey::index(1).unwrap();
    // Build schema using Runtime atoms so PackedSchemaDesc is valid for execution too.
    let mut rt = Runtime::new(HeapLimits::default()).unwrap();
    let atom_a = rt.heap_mut().intern_pinned("a").unwrap();
    let atom_b = rt.heap_mut().intern_pinned("b").unwrap();
    let atom_key_a = PropertyKey::atom(atom_a);
    let atom_key_b = PropertyKey::atom(atom_b);
    let schema = PackedSchemaDesc {
        keys: vec![atom_a].into_boxed_slice(),
        types: vec![PackedFieldType::Any].into_boxed_slice(),
    };

    // 1. Rejects `SetPackedSlot` on `UniqueParent` while a `BorrowedLocal` aliases its child.
    let mut bad_set_packed = CodeBuilder::new();
    bad_set_packed.a_int(Opcode::LoadInt, 3, 1);
    bad_set_packed.raw(Insn::new(Opcode::NewPackedStruct, 2, 3, 1, 0)); // r2 = MaybeUnique leaf
    bad_set_packed.raw(Insn::new(Opcode::NewPackedStruct, 1, 2, 2, 0)); // r1 = UniqueParent
    bad_set_packed.raw(Insn::new(Opcode::GetPackedSlot, 4, 1, 0, atom_key_a.raw())); // r4 = BorrowedLocal
    bad_set_packed.a_int(Opcode::LoadInt, 5, 2);
    bad_set_packed.raw(Insn::new(Opcode::SetPackedSlot, 1, 5, 0, atom_key_a.raw())); // would UAF r4!
    bad_set_packed.a(Opcode::LoadUndefined, 4);
    bad_set_packed.a(Opcode::DropReg, 1);
    bad_set_packed.a(Opcode::Return, 0);
    let bad_set_packed_unit = bad_set_packed.finish(UnitLayout {
        register_count: 6,
        local_count: 2,
        packed_schemas: vec![schema.clone()],
        ..UnitLayout::default()
    });
    assert_eq!(
        validate(&bad_set_packed_unit),
        Err(ValidateErrorKind::UnescapedUnique(4))
    );

    // 2. Rejects `ToObject`/`BorrowReg` on `UniqueParent` followed by `GetField` escaping via `Return`.
    for borrow_op in [Opcode::ToObject, Opcode::BorrowReg] {
        let mut bad_borrow_parent = CodeBuilder::new();
        bad_borrow_parent.raw(Insn::new(Opcode::NewObjectLit, 1, 1, 0, 1)); // r1 = MaybeUnique
        bad_borrow_parent.raw(Insn::new(Opcode::NewObjectLit, 2, 1, 0, 1)); // r2 = MaybeUnique child
        bad_borrow_parent.raw(Insn::new(Opcode::InitField, 1, 2, 0, atom_key_a.raw())); // r1 = UniqueParent, r2 = BorrowedLocal
        bad_borrow_parent.a(Opcode::LoadUndefined, 2);
        bad_borrow_parent.ab(borrow_op, 3, 1); // r3 = BorrowedTree (NOT leaf!)
        bad_borrow_parent.ab_key(Opcode::GetField, 4, 3, atom_key_a); // r4 = BorrowedTree!
        bad_borrow_parent.a(Opcode::Return, 4); // would escape rc==1 child!
        let bad_unit = bad_borrow_parent.finish(UnitLayout {
            register_count: 6,
            local_count: 2,
            ..UnitLayout::default()
        });
        assert_eq!(
            validate(&bad_unit),
            Err(ValidateErrorKind::UnescapedUnique(4))
        );
    }

    // 3. Rejects `GetElem` on `BorrowedParam` (`TREE_BORROW`) or `BorrowedTree` escaping via `Return`.
    let mut bad_get_elem_tree_borrow = CodeBuilder::new();
    bad_get_elem_tree_borrow.a_int(Opcode::LoadInt, 2, 0);
    bad_get_elem_tree_borrow.abc(Opcode::GetElem, 3, 1, 2); // r1 = BorrowedParam(TREE_BORROW) -> r3 = BorrowedTree
    bad_get_elem_tree_borrow.a(Opcode::Return, 3);
    let bad_elem_unit = bad_get_elem_tree_borrow.finish(UnitLayout {
        register_count: 4,
        parameter_count: 1,
        borrow_args: 0b01,
        perceus_flags: perceus_flags::TREE_BORROW,
        ..UnitLayout::default()
    });
    assert_eq!(
        validate(&bad_elem_unit),
        Err(ValidateErrorKind::UnescapedUnique(3))
    );

    // 4. Rejects `BorrowReg r1, r2` / `ToObject r1, r2` overwriting `r1` in `PERCEUS_UNIQUE` + `borrow_args`.
    for borrow_op in [Opcode::BorrowReg, Opcode::ToObject] {
        let mut bad_overwrite_r1 = CodeBuilder::new();
        bad_overwrite_r1.a(Opcode::DropReg, 1);
        bad_overwrite_r1.ab(borrow_op, 1, 2); // r2 = BorrowedParam -> overwriting r1 would drop caller's r2 on return!
        bad_overwrite_r1.a(Opcode::Return, 0);
        let bad_unit = bad_overwrite_r1.finish(UnitLayout {
            register_count: 4,
            parameter_count: 2,
            flags: flags::PERCEUS_UNIQUE,
            borrow_args: 0b10,
            ..UnitLayout::default()
        });
        assert_eq!(
            validate(&bad_unit),
            Err(ValidateErrorKind::UnescapedUnique(1))
        );
    }

    // 5. Rejects depth-2 `UniqueTree` reading `p.a.b` via `GetField` and escaping via `Return`.
    let mut bad_depth2 = CodeBuilder::new();
    bad_depth2.a_int(Opcode::LoadInt, 4, 7);
    bad_depth2.raw(Insn::new(Opcode::NewPackedStruct, 3, 4, 1, 0)); // r3 = MaybeUnique leaf
    bad_depth2.raw(Insn::new(Opcode::NewPackedStruct, 2, 3, 2, 0)); // r2 = UniqueParent (depth 1)
    bad_depth2.raw(Insn::new(Opcode::NewPackedStruct, 1, 2, 2, 0)); // r1 = UniqueTree (depth 2)
    bad_depth2.ab_key(Opcode::GetField, 5, 1, atom_key_a); // r5 = BorrowedTree
    bad_depth2.ab_key(Opcode::GetField, 6, 5, atom_key_b); // r6 = BorrowedTree (NOT Safe!)
    bad_depth2.a(Opcode::Return, 6);
    let bad_depth2_unit = bad_depth2.finish(UnitLayout {
        register_count: 7,
        local_count: 3,
        packed_schemas: vec![schema.clone()],
        ..UnitLayout::default()
    });
    assert_eq!(
        validate(&bad_depth2_unit),
        Err(ValidateErrorKind::UnescapedUnique(6))
    );

    // 6. `IsUniqueFieldSpread` validates cleanly on non-poison input.
    let mut good_field_spread = CodeBuilder::new();
    good_field_spread.raw(Insn::new(
        Opcode::IsUniqueFieldSpread,
        2,
        1,
        0,
        atom_key_a.raw(),
    ));
    good_field_spread.a(Opcode::Return, 2);
    let good_field_spread_unit = good_field_spread.finish(UnitLayout {
        register_count: 3,
        parameter_count: 1,
        flags: flags::PERCEUS_UNIQUE,
        perceus_flags: perceus_flags::TREE_PARAM0,
        ..UnitLayout::default()
    });
    assert_eq!(validate(&good_field_spread_unit), Ok(()));

    // 7. Reading a register inside an overlapping call window (`>= callee`, other than `dst`)
    //    after `CallPerceus` is rejected (`STATE_CLOBBERED`).
    let mut bad_clobber = CodeBuilder::new();
    bad_clobber.a_int(Opcode::LoadInt, 4, 42);
    bad_clobber.raw(Insn::new(Opcode::CallPerceus, 1, 2, 1, 0)); // callee = r2, clobbers r2..r5
    bad_clobber.a(Opcode::Return, 4); // r4 was clobbered by the callee frame!
    let bad_clobber_unit = bad_clobber.finish(UnitLayout {
        register_count: 5,
        local_count: 1,
        ..UnitLayout::default()
    });
    assert_eq!(
        validate(&bad_clobber_unit),
        Err(ValidateErrorKind::UnescapedUnique(4))
    );

    // 8. `ForInNext` only reads `b` (iterator) and writes `a` (key) on the taken branch:
    //    a `STATE_CLOBBERED` `a` is valid on entry, and falling through preserves `a`'s prior state.
    let mut for_in_clobber = CodeBuilder::new();
    for_in_clobber.raw(Insn::new(Opcode::CallPerceus, 1, 3, 0, 0)); // pc 0: clobbers r3..r5
    for_in_clobber.ab(Opcode::ForInStart, 2, 0); // pc 1: r2 = iterator over Safe `this`
    for_in_clobber.ab_jump(Opcode::ForInNext, 4, 2, 4); // pc 2: a=r4 (was clobbered), b=r2 -> pc 4
    for_in_clobber.a(Opcode::Return, 0); // pc 3
    for_in_clobber.a(Opcode::Return, 4); // pc 4: r4 is Safe on the taken branch
    let for_in_unit = for_in_clobber.finish(UnitLayout {
        register_count: 5,
        local_count: 2,
        ..UnitLayout::default()
    });
    assert_eq!(validate(&for_in_unit), Ok(()));
    let _ = (key_a, key_b);
}

/// Deterministic adversarial fuzzer for `validate.rs` + Perceus/PackedStruct VM execution.
///
/// Generates thousands of random short bytecode programs mixing Perceus ownership
/// opcodes, `PackedStruct` opcodes, borrows, `TakeUniqueSlot`, `Reuse*`, `CallPerceus`,
/// branches, and `try/catch` handlers. Every program accepted by `validate()` is
/// executed in a `Runtime` (under `gc-stress`, every allocation safepoint verifies
/// full heap liveness + Perceus RC graph invariants + quarantine-on-free). Any
/// soundness hole in `validate.rs` or runtime RC barriers triggers an immediate panic.
#[test]
fn perceus_verifier_fuzz_under_gc_stress() {
    use oxide_core::bytecode::{REUSE_TREE_FLAG, perceus_call, perceus_flags};
    use oxide_core::heap::packed::{PackedFieldType, PackedSchemaDesc};

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }
        fn range(&mut self, n: usize) -> usize {
            (self.next() as usize) % n
        }
        fn u8(&mut self, n: u8) -> u8 {
            (self.next() as u8) % n
        }
    }

    let mut rt = Runtime::new(HeapLimits::default()).unwrap();
    let atom_a = rt.heap_mut().intern_pinned("a").unwrap();
    let atom_b = rt.heap_mut().intern_pinned("b").unwrap();
    let key_a = PropertyKey::atom(atom_a);
    let key_b = PropertyKey::atom(atom_b);

    let schema_prim = PackedSchemaDesc {
        keys: vec![atom_a].into_boxed_slice(),
        types: vec![PackedFieldType::Number].into_boxed_slice(),
    };
    let schema_any = PackedSchemaDesc {
        keys: vec![atom_a].into_boxed_slice(),
        types: vec![PackedFieldType::Any].into_boxed_slice(),
    };
    let schema_pair = PackedSchemaDesc {
        keys: vec![atom_a, atom_b].into_boxed_slice(),
        types: vec![PackedFieldType::Any, PackedFieldType::Number].into_boxed_slice(),
    };

    // Publish helper callees (`PERCEUS_UNIQUE`, `TREE_PARAM0`, `borrow_args`, `TREE_BORROW`)
    // so the fuzzer also exercises multi-frame `CallPerceus` & unwind paths.
    let mut helper_units = Vec::new();
    // Helper 0: `PERCEUS_UNIQUE` leaf reuse (`ReuseObjectLit`)
    {
        let mut b = CodeBuilder::new();
        b.a_int(Opcode::LoadInt, 2, 7);
        b.ab_int(Opcode::ReuseObjectLit, 2, 1, 1 << 24);
        b.a(Opcode::Return, 2);
        let u = b.finish(UnitLayout {
            register_count: 4,
            parameter_count: 1,
            constant_count: 1,
            flags: flags::PERCEUS_UNIQUE,
            ..UnitLayout::default()
        });
        assert_eq!(validate(&u), Ok(()));
        helper_units.push(u);
    }
    // Helper 1: `TREE_PARAM0` nested `TakeUniqueSlot` + `ReuseSpreadLit`
    {
        let mut b = CodeBuilder::new();
        b.raw(Insn::new(Opcode::TakeUniqueSlot, 2, 1, 0, key_a.raw()));
        b.a_int(Opcode::LoadInt, 3, 9);
        b.ab_int(
            Opcode::ReuseSpreadLit,
            3,
            2,
            ((1u32 << 24) | REUSE_TREE_FLAG) as i32,
        );
        b.ab(Opcode::MoveUnique, 4, 3);
        b.ab_int(
            Opcode::ReuseSpreadLit,
            4,
            1,
            ((1u32 << 24) | REUSE_TREE_FLAG) as i32,
        );
        b.a(Opcode::Return, 4);
        let u = b.finish(UnitLayout {
            register_count: 6,
            parameter_count: 1,
            constant_count: 1,
            flags: flags::PERCEUS_UNIQUE,
            perceus_flags: perceus_flags::TREE_PARAM0,
            ..UnitLayout::default()
        });
        assert_eq!(validate(&u), Ok(()));
        helper_units.push(u);
    }
    // Helper 2: `borrow_args = 0b01`, `TREE_BORROW` read-only helper
    {
        let mut b = CodeBuilder::new();
        b.raw(Insn::new(Opcode::GetPackedSlot, 2, 1, 0x80, key_a.raw()));
        b.a(Opcode::Return, 2);
        let u = b.finish(UnitLayout {
            register_count: 4,
            parameter_count: 1,
            constant_count: 1,
            borrow_args: 0b01,
            perceus_flags: perceus_flags::TREE_BORROW,
            ..UnitLayout::default()
        });
        assert_eq!(validate(&u), Ok(()));
        helper_units.push(u);
    }
    // Helper 3: throws after receiving `PERCEUS_UNIQUE` + `borrow_args` to exercise unwind
    {
        let mut b = CodeBuilder::new();
        b.a_int(Opcode::LoadInt, 3, 1);
        b.a(Opcode::Throw, 3);
        let u = b.finish(UnitLayout {
            register_count: 4,
            parameter_count: 2,
            constant_count: 1,
            flags: flags::PERCEUS_UNIQUE,
            borrow_args: 0b10,
            ..UnitLayout::default()
        });
        assert_eq!(validate(&u), Ok(()));
        helper_units.push(u);
    }

    let helper_ids: Vec<_> = {
        let mut compiler = rt.compiler();
        helper_units
            .into_iter()
            .map(|u| compiler.publish(u).unwrap())
            .collect()
    };
    let helper_consts = [Value::string(atom_a)];
    let mut helper_fns = Vec::new();
    let mut helper_handles = Vec::new();
    for &uid in &helper_ids {
        let f = rt.instantiate(uid, &[&helper_consts]).unwrap();
        let v = Value::object(f);
        helper_handles.push(rt.hold(v));
        helper_fns.push(v);
    }
    // Helper 4: Non-retaining host function (`E3` + `E13.4`) reading string/object args without saturating!
    {
        let nr = rt
            .new_host_function_non_retaining(
                "nrInspect",
                2,
                &[],
                std::rc::Rc::new(|cx, call| {
                    let args = call.args(cx);
                    let mut acc = args.len() as i32;
                    for &arg in args {
                        if let Some(sid) = arg.as_string() {
                            acc += cx.heap().string(sid).len() as i32;
                        } else if let Some(n) = arg.as_int32() {
                            acc = acc.wrapping_add(n);
                        }
                    }
                    Ok(Value::int32(acc))
                }),
            )
            .unwrap();
        let v = Value::object(nr);
        helper_handles.push(rt.hold(v));
        helper_fns.push(v);
    }

    let mut rng = Rng(0x5EED_CAFE_BEEF_1234);
    let mut validated_and_ran = 0usize;
    let mut rejected = 0usize;
    let schemas = vec![schema_prim, schema_any, schema_pair];

    for iter in 0..4000usize {
        let regs: u8 = 7;
        let len = 4 + rng.range(10);
        let mut b = CodeBuilder::new();
        // Seed register 1..=3 with valid producers so a high fraction pass `validate()`
        // and actually exercise non-trivial unique/tree/borrow runtime states!
        let seed_mode = rng.range(4);
        match seed_mode {
            0 => {
                b.raw(Insn::new(Opcode::NewObjectLit, 1, 1, 0, 2));
                b.raw(Insn::new(Opcode::NewObjectLit, 2, 1, 0, 1));
            }
            1 => {
                b.a_int(Opcode::LoadInt, 3, (iter & 0x7f) as i32);
                b.raw(Insn::new(Opcode::NewPackedStruct, 2, 3, 1, 0));
                b.raw(Insn::new(Opcode::NewPackedStruct, 1, 2, 2, 1));
            }
            2 => {
                b.a_int(Opcode::LoadInt, 2, 11);
                b.a_int(Opcode::LoadInt, 3, 22);
                b.raw(Insn::new(Opcode::NewPackedStruct, 1, 2, 1, 2));
            }
            _ => {
                b.raw(Insn::new(Opcode::NewObjectLit, 1, 1, 0, 2));
                b.a_int(Opcode::LoadInt, 2, 5);
                b.raw(Insn::new(Opcode::NewArray, 2, 2, 1, 1));
            }
        }

        let body_start = b.pc();
        for _ in 0..len {
            let a = 1 + rng.u8(regs - 1);
            let rb = 1 + rng.u8(regs - 1);
            let rc = 1 + rng.u8(regs - 1);
            let key = if rng.range(2) == 0 { key_a } else { key_b };
            match rng.range(33) {
                0 => {
                    b.raw(Insn::new(Opcode::NewObjectLit, a, rng.u8(2), 0, 2));
                }
                1 => {
                    // `InitField` requires `a` to be an ordinary literal object created by `NewObjectLit`.
                    if a != rb {
                        b.raw(Insn::new(Opcode::NewObjectLit, a, rng.u8(2), 0, 2));
                        b.raw(Insn::new(Opcode::InitField, a, rb, 0, key.raw()));
                    }
                }
                2 => {
                    let schema_idx = rng.u8(3) as u32;
                    let src = if schema_idx == 2 {
                        1 + rng.u8(regs - 2)
                    } else {
                        rb
                    };
                    b.raw(Insn::new(
                        Opcode::NewPackedStruct,
                        a,
                        src,
                        rng.u8(3),
                        schema_idx,
                    ));
                }
                3 => {
                    let tree = rng.u8(2);
                    let imm = (1u32 << 24) | if tree != 0 { REUSE_TREE_FLAG } else { 0 };
                    if a != rb {
                        b.ab_int(Opcode::ReuseObjectLit, a, rb, imm as i32);
                    }
                }
                4 => {
                    let tree = rng.u8(2);
                    let imm = (1u32 << 24) | if tree != 0 { REUSE_TREE_FLAG } else { 0 };
                    if a != rb {
                        b.ab_int(Opcode::ReuseSpreadLit, a, rb, imm as i32);
                    }
                }
                5 => {
                    let schema_idx = rng.u8(2) as u32; // 1-field schemas
                    let tree = rng.u8(2);
                    if a != rb {
                        b.raw(Insn::new(
                            Opcode::ReusePackedStruct,
                            a,
                            rb,
                            tree,
                            schema_idx,
                        ));
                    }
                }
                6 => {
                    let is_prim = if rng.range(2) == 0 { 0x80 } else { 0 };
                    b.raw(Insn::new(Opcode::GetPackedSlot, a, rb, is_prim, key.raw()));
                }
                7 => {
                    b.raw(Insn::new(Opcode::SetPackedSlot, a, rb, 0, key.raw()));
                }
                8 => {
                    if a != rb {
                        b.raw(Insn::new(Opcode::TakeUniqueSlot, a, rb, 0, key.raw()));
                    }
                }
                9 => {
                    b.ab(Opcode::IsUniqueSpread, a, rb);
                }
                10 | 11 => {
                    b.raw(Insn::new(Opcode::IsUniqueFieldSpread, a, rb, 0, key.raw()));
                }
                12 => {
                    b.ab(Opcode::BorrowReg, a, rb);
                }
                13 => {
                    b.ab(Opcode::ToObject, a, rb);
                }
                14 => {
                    b.ab(Opcode::MoveUnique, a, rb);
                }
                15 => {
                    b.a(Opcode::DropReg, a);
                }
                16 => {
                    b.a(Opcode::EscapeReg, a);
                }
                17 => {
                    b.ab_key(Opcode::GetField, a, rb, key);
                }
                18 => {
                    b.abc(Opcode::GetElem, a, rb, rc);
                }
                19 => {
                    b.ab_key(Opcode::SetField, a, rb, key);
                }
                20 => {
                    b.a_int(Opcode::LoadInt, a, rng.u8(16) as i32);
                }
                21 => {
                    b.a(Opcode::LoadUndefined, a);
                }
                22 => {
                    // Load one of the helper functions (including non-retaining host fn #5) and call via `CallPerceus`!
                    let callee_reg = 1 + rng.u8(regs - 3);
                    let helper_const = 1 + rng.u8(5) as u32;
                    b.a_const(Opcode::LoadConst, callee_reg, helper_const);
                    let argc = 1 + rng.u8(2);
                    if callee_reg + 1 + argc <= regs {
                        let drop_bits = u32::from(rng.u8(4)) << perceus_call::DROP_SHIFT;
                        let mode = match rng.range(6) {
                            0 => 0u32,
                            1 => perceus_call::TREE_RETURN,
                            2 => perceus_call::BORROW_ONLY | 0b01,
                            3 => perceus_call::BORROW_ONLY | 0b11 | drop_bits,
                            4 => {
                                perceus_call::BORROW_ONLY
                                    | perceus_call::UNIQUE_RETURN
                                    | 0b01
                                    | drop_bits
                            }
                            _ => 0b10 | drop_bits,
                        };
                        b.raw(Insn::new(Opcode::CallPerceus, a, callee_reg, argc, mode));
                    }
                }
                23 => {
                    b.raw(Insn::new(Opcode::NewArray, a, rb, rng.u8(3), 1));
                }
                24 => {
                    // Store to global to test escape-checking!
                    b.a_key(Opcode::SetGlobal, a, key);
                }
                25 => {
                    if a != rb && a != rc {
                        b.abc(Opcode::TakeUniqueElem, a, rb, rc);
                    }
                }
                26 => {
                    let method_base = 1 + rng.u8(regs.saturating_sub(4).max(1));
                    if method_base + 2 < regs
                        && a != rb
                        && rb != method_base
                        && rb != method_base + 1
                        && rb != method_base + 2
                    {
                        b.abc(Opcode::ReuseArrayWith, a, rb, method_base);
                    }
                }
                27 => {
                    // O(1) Array.length fast slot (`c = 0xff`)
                    b.raw(Insn::new(Opcode::GetPackedSlot, a, rb, 0xff, key.raw()));
                }
                28 => {
                    // E4: `ReuseArrayOp` across all 6 sub-opcodes (+ invalid sub-opcode 6 to test rejection)
                    let op_kind = rng.u8(7) as u32;
                    if a != rb {
                        b.raw(Insn::new(Opcode::ReuseArrayOp, a, rb, rc, op_kind));
                    }
                }
                29 => {
                    // E13.4: `ConcatN` (`c = 0` safe or `c = 1` unique) over 1..=2 operands
                    let count = 1 + rng.u8(2);
                    if rb + count <= regs {
                        b.raw(Insn::new(
                            Opcode::ConcatN,
                            a,
                            rb,
                            rng.u8(2),
                            u32::from(count),
                        ));
                    }
                }
                30 => {
                    // E13.4: `Add` allowing borrowed string/number registers
                    b.abc(Opcode::Add, a, rb, rc);
                }
                31 => {
                    // E13.4: `AddI` allowing borrowed string/number registers
                    b.raw(Insn::new(Opcode::AddI, a, rb, 0, 1));
                }
                _ => {
                    b.a(Opcode::Throw, a);
                }
            }
        }
        let ret_reg = 1 + rng.u8(regs - 1);
        b.a(Opcode::Return, ret_reg);
        let end_pc = b.pc();

        // Optionally attach a catch handler covering part of the body.
        if rng.range(3) == 0 && end_pc > body_start + 2 {
            let catch_pc = end_pc - 1;
            b.handler(Handler {
                start: body_start,
                end: catch_pc,
                target: catch_pc,
                register: u16::from(ret_reg),
            });
        }

        let unit = b.finish(UnitLayout {
            register_count: u16::from(regs),
            local_count: 2,
            constant_count: 6,
            packed_schemas: schemas.clone(),
            ..UnitLayout::default()
        });

        if validate(&unit).is_err() {
            rejected += 1;
            continue;
        }
        validated_and_ran += 1;

        let mut constants = vec![Value::string(atom_a)];
        constants.extend_from_slice(&helper_fns);
        let (unit_id, func, disasm) = {
            let mut compiler = rt.transient_compiler();
            let uid = compiler.publish(unit).unwrap();
            let f = compiler.instantiate(uid, &[&constants]).unwrap();
            drop(compiler);
            let h = rt.hold(Value::object(f));
            let d = rt.disassemble(uid);
            (h, f, d)
        };
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = rt.call(Value::object(func), Value::UNDEFINED, &[]);
            rt.release(unit_id);
            rt.run_gc();
        }));
        if res.is_err() {
            panic!("FUZZ FAILURE at iter={iter}:\n{disasm}");
        }
        if validated_and_ran.is_multiple_of(32) {
            rt.run_gc();
        }
    }
    rt.run_gc();
    for h in helper_handles {
        rt.release(h);
    }
    assert!(
        validated_and_ran >= 150 && rejected > 0,
        "expected rich fuzz coverage: validated_and_ran={validated_and_ran}, rejected={rejected}"
    );
}

#[test]
fn validator_checks_array_with_64_field_packed_and_reborrow_tree() {
    use oxide_core::HeapLimits;
    use oxide_core::Runtime;
    use oxide_core::bytecode::perceus_flags;
    use oxide_core::heap::packed::{PackedFieldType, PackedSchemaDesc};

    let mut rt = Runtime::new(HeapLimits::default()).unwrap();
    let atoms_65: Vec<_> = (0..65)
        .map(|i| {
            let name = format!("f{i}");
            rt.heap_mut().intern_pinned(&name).unwrap()
        })
        .collect();
    let keys_65: Vec<PropertyKey> = atoms_65.iter().map(|&a| PropertyKey::atom(a)).collect();

    // 1. 64-field PackedSchemaDesc validates and executes under gc-stress!
    let schema_64 = PackedSchemaDesc {
        keys: atoms_65[..64].to_vec().into_boxed_slice(),
        types: vec![PackedFieldType::Number; 64].into_boxed_slice(),
    };
    let mut b64 = CodeBuilder::new();
    for i in 0..64u8 {
        b64.a_int(Opcode::LoadInt, 2 + i, i as i32);
    }
    b64.raw(Insn::new(Opcode::NewPackedStruct, 1, 2, 1, 0));
    b64.raw(Insn::new(
        Opcode::GetPackedSlot,
        2,
        1,
        0x80 | 63,
        keys_65[63].raw(),
    ));
    b64.a(Opcode::DropReg, 1);
    b64.a(Opcode::Return, 2);
    let unit64 = b64.finish(UnitLayout {
        register_count: 68,
        local_count: 1,
        packed_schemas: vec![schema_64],
        ..UnitLayout::default()
    });
    validate(&unit64).expect("64-field PackedStruct unit should validate");
    let uid64 = rt.compiler().publish(unit64).unwrap();
    let fn64 = rt.compiler().instantiate(uid64, &[&[]]).unwrap();
    let h64 = rt.hold(Value::object(fn64));
    let out64 = rt.call(Value::object(fn64), Value::UNDEFINED, &[]).unwrap();
    assert_eq!(out64.as_int32(), Some(63));
    rt.release(h64);

    // 2. 65-field PackedSchemaDesc is rejected by validator.
    let schema_65 = PackedSchemaDesc {
        keys: atoms_65.clone().into_boxed_slice(),
        types: vec![PackedFieldType::Number; 65].into_boxed_slice(),
    };
    let mut b65 = CodeBuilder::new();
    for i in 0..65u8 {
        b65.a_int(Opcode::LoadInt, 2 + i, 0);
    }
    b65.raw(Insn::new(Opcode::NewPackedStruct, 1, 2, 0, 0));
    b65.a(Opcode::Return, 1);
    let unit65 = b65.finish(UnitLayout {
        register_count: 70,
        packed_schemas: vec![schema_65],
        ..UnitLayout::default()
    });
    assert!(
        validate(&unit65).is_err(),
        "65-field PackedStruct must be rejected"
    );

    // 3. NewArray(c = 2) + TakeUniqueElem + ReuseArrayWith positive & negative cases.
    let mut b_aw_ok = CodeBuilder::new();
    b_aw_ok.raw(Insn::new(Opcode::NewObjectLit, 2, 1, 0, 1));
    b_aw_ok.raw(Insn::new(Opcode::NewArray, 1, 2, 2, 1)); // r1 = UniqueTree Array
    b_aw_ok.a(Opcode::LoadUndefined, 3); // method fallback slot
    b_aw_ok.a_int(Opcode::LoadInt, 4, 0); // idx = 0
    b_aw_ok.abc(Opcode::TakeUniqueElem, 6, 1, 4); // r6 = UniqueTree elem
    b_aw_ok.ab(Opcode::MoveUnique, 5, 6); // r5 = val
    b_aw_ok.abc(Opcode::ReuseArrayWith, 2, 1, 3); // in-place update (`dst != donor`)!
    b_aw_ok.a(Opcode::EscapeReg, 2);
    b_aw_ok.a(Opcode::Return, 2);
    let unit_aw_ok = b_aw_ok.finish(UnitLayout {
        register_count: 8,
        local_count: 1,
        ..UnitLayout::default()
    });
    validate(&unit_aw_ok).expect("valid TakeUniqueElem + ReuseArrayWith should pass");

    // Negative: NewArray(c = 3) malformed
    let mut b_bad_arr = CodeBuilder::new();
    b_bad_arr.a_int(Opcode::LoadInt, 2, 1);
    b_bad_arr.raw(Insn::new(Opcode::NewArray, 1, 2, 3, 1));
    b_bad_arr.a(Opcode::Return, 1);
    assert!(
        validate(&b_bad_arr.finish(UnitLayout {
            register_count: 4,
            ..UnitLayout::default()
        }))
        .is_err()
    );

    // Negative: TakeUniqueElem with dst == arr
    let mut b_bad_take = CodeBuilder::new();
    b_bad_take.a_int(Opcode::LoadInt, 2, 1);
    b_bad_take.raw(Insn::new(Opcode::NewArray, 1, 2, 2, 1));
    b_bad_take.a_int(Opcode::LoadInt, 3, 0);
    b_bad_take.abc(Opcode::TakeUniqueElem, 1, 1, 3);
    b_bad_take.a(Opcode::EscapeReg, 1);
    b_bad_take.a(Opcode::Return, 1);
    assert!(
        validate(&b_bad_take.finish(UnitLayout {
            register_count: 5,
            ..UnitLayout::default()
        }))
        .is_err()
    );

    // Negative: ReuseArrayWith on unowned `Safe` donor
    let mut b_bad_reuse = CodeBuilder::new();
    b_bad_reuse.a_int(Opcode::LoadInt, 2, 1);
    b_bad_reuse.raw(Insn::new(Opcode::NewArray, 1, 2, 0, 1)); // c = 0 -> Safe!
    b_bad_reuse.a(Opcode::LoadUndefined, 3);
    b_bad_reuse.a_int(Opcode::LoadInt, 4, 0);
    b_bad_reuse.a_int(Opcode::LoadInt, 5, 2);
    b_bad_reuse.abc(Opcode::ReuseArrayWith, 2, 1, 3);
    b_bad_reuse.a(Opcode::Return, 2);
    assert!(
        validate(&b_bad_reuse.finish(UnitLayout {
            register_count: 7,
            ..UnitLayout::default()
        }))
        .is_err()
    );

    // 4. BorrowReg & EscapeReg on BorrowedTree succeed, while BorrowReg clobbering UniqueParent fails.
    let mut b_reborrow = CodeBuilder::new();
    b_reborrow.raw(Insn::new(Opcode::GetPackedSlot, 2, 1, 0, keys_65[0].raw())); // r2 = BorrowedTree
    b_reborrow.ab(Opcode::BorrowReg, 3, 2); // r3 = BorrowedTree
    b_reborrow.a(Opcode::EscapeReg, 3); // r3 -> Safe
    b_reborrow.a(Opcode::LoadUndefined, 2); // clear BorrowedTree before Return
    b_reborrow.a(Opcode::Return, 3);
    let unit_reborrow = b_reborrow.finish(UnitLayout {
        register_count: 5,
        parameter_count: 1,
        borrow_args: 0b1,
        perceus_flags: perceus_flags::TREE_BORROW,
        ..UnitLayout::default()
    });
    validate(&unit_reborrow).expect("BorrowReg + EscapeReg on BorrowedTree should validate");

    let mut b_clobber_parent = CodeBuilder::new();
    b_clobber_parent.raw(Insn::new(Opcode::NewObjectLit, 3, 1, 0, 1));
    b_clobber_parent.raw(Insn::new(Opcode::NewArray, 2, 3, 2, 1)); // r2 = UniqueTree
    b_clobber_parent.raw(Insn::new(Opcode::GetPackedSlot, 4, 1, 0, keys_65[0].raw())); // r4 = BorrowedTree
    b_clobber_parent.ab(Opcode::BorrowReg, 2, 4); // clobbers UniqueTree r2!
    b_clobber_parent.a(Opcode::LoadUndefined, 2);
    b_clobber_parent.a(Opcode::LoadUndefined, 4);
    b_clobber_parent.a_int(Opcode::LoadInt, 5, 0);
    b_clobber_parent.a(Opcode::Return, 5);
    assert!(
        validate(&b_clobber_parent.finish(UnitLayout {
            register_count: 7,
            parameter_count: 1,
            borrow_args: 0b1,
            perceus_flags: perceus_flags::TREE_BORROW,
            ..UnitLayout::default()
        }))
        .is_err(),
        "BorrowReg clobbering live UniqueTree must fail validation"
    );
}

#[test]
fn validator_checks_perceus_ui_v1_array_ops_borrow_concat_and_poison_unfreeze() {
    use oxide_core::bytecode::{array_op, perceus_call, perceus_flags};

    let mut rt = Runtime::new(HeapLimits::default()).unwrap();
    let atom_a = rt.heap_mut().intern_pinned("a").unwrap();
    let key_a = PropertyKey::atom(atom_a);

    // 1. Borrowed registers (`BorrowedParam` / `BorrowedTree`) are accepted by `Add`, `AddI`,
    //    and `ConcatN`, while unborrowed `MaybeUnique` / `UniqueTree` are REJECTED!
    let mut b_borrow_concat_ok = CodeBuilder::new();
    b_borrow_concat_ok.ab_key(Opcode::GetField, 2, 1, key_a); // r2 = BorrowedTree
    b_borrow_concat_ok.raw(Insn::new(Opcode::AddI, 3, 2, 0, 1)); // r3 = Safe
    b_borrow_concat_ok.abc(Opcode::Add, 4, 2, 3); // r4 = Safe
    b_borrow_concat_ok.raw(Insn::new(Opcode::ConcatN, 5, 2, 1, 2)); // r5 = MaybeUnique (concat r2, r3)
    b_borrow_concat_ok.a(Opcode::DropReg, 5); // drop temporary unique string
    b_borrow_concat_ok.a(Opcode::LoadUndefined, 2);
    b_borrow_concat_ok.a(Opcode::Return, 4);
    let unit_borrow_concat_ok = b_borrow_concat_ok.finish(UnitLayout {
        register_count: 7,
        parameter_count: 1,
        borrow_args: 0b1,
        perceus_flags: perceus_flags::TREE_BORROW,
        ..UnitLayout::default()
    });
    assert_eq!(validate(&unit_borrow_concat_ok), Ok(()));

    // Negative: unborrowed `MaybeUnique` passed directly to `Add` or `ConcatN` is rejected!
    for use_concat in [false, true] {
        let mut b_bad = CodeBuilder::new();
        b_bad.raw(Insn::new(Opcode::NewObjectLit, 1, 1, 0, 1)); // r1 = MaybeUnique
        b_bad.a_int(Opcode::LoadInt, 2, 1);
        if use_concat {
            b_bad.raw(Insn::new(Opcode::ConcatN, 3, 1, 0, 2));
        } else {
            b_bad.abc(Opcode::Add, 3, 1, 2);
        }
        b_bad.a(Opcode::DropReg, 1);
        b_bad.a(Opcode::Return, 3);
        assert_eq!(
            validate(&b_bad.finish(UnitLayout {
                register_count: 5,
                ..UnitLayout::default()
            })),
            Err(ValidateErrorKind::UnescapedUnique(1))
        );
    }

    // 2. E4 `ReuseArrayOp`: positive round-trip execution under `gc-stress` for all 6 ops,
    //    plus negative rejection tests for invalid sub-op, unescaped index, and active borrow!
    let mut b_arr_ops = CodeBuilder::new();
    b_arr_ops.a_int(Opcode::LoadInt, 2, 10);
    b_arr_ops.raw(Insn::new(Opcode::NewArray, 1, 2, 2, 1)); // r1 = [10] (UniqueTree)
    // PUSH 20 -> [10, 20] in r2
    b_arr_ops.a_int(Opcode::LoadInt, 2, 20);
    b_arr_ops.raw(Insn::new(Opcode::ReuseArrayOp, 2, 1, 0, array_op::PUSH));
    // INSERT(1, 15) -> [10, 15, 20] in r1
    b_arr_ops.a_int(Opcode::LoadInt, 3, 1);
    b_arr_ops.a_int(Opcode::LoadInt, 1, 15);
    b_arr_ops.raw(Insn::new(Opcode::ReuseArrayOp, 1, 2, 3, array_op::INSERT));
    // SWAP(0, 2) -> [20, 15, 10] in r2
    b_arr_ops.a_int(Opcode::LoadInt, 3, 0);
    b_arr_ops.a_int(Opcode::LoadInt, 2, 2);
    b_arr_ops.raw(Insn::new(Opcode::ReuseArrayOp, 2, 1, 3, array_op::SWAP));
    // REMOVE_AT(1) -> [20, 10] in r1
    b_arr_ops.a_int(Opcode::LoadInt, 3, 1);
    b_arr_ops.a(Opcode::LoadUndefined, 1);
    b_arr_ops.raw(Insn::new(
        Opcode::ReuseArrayOp,
        1,
        2,
        3,
        array_op::REMOVE_AT,
    ));
    // POP -> [20] in r2
    b_arr_ops.a(Opcode::LoadUndefined, 2);
    b_arr_ops.raw(Insn::new(Opcode::ReuseArrayOp, 2, 1, 0, array_op::POP));
    // PUSH 99 -> [20, 99] in r1, then TRUNCATE(1) -> [20] in r2
    b_arr_ops.a_int(Opcode::LoadInt, 1, 99);
    b_arr_ops.raw(Insn::new(Opcode::ReuseArrayOp, 1, 2, 0, array_op::PUSH));
    b_arr_ops.a_int(Opcode::LoadInt, 3, 1);
    b_arr_ops.a(Opcode::LoadUndefined, 2);
    b_arr_ops.raw(Insn::new(Opcode::ReuseArrayOp, 2, 1, 3, array_op::TRUNCATE));
    // Read elem 0 and drop r2
    b_arr_ops.a_int(Opcode::LoadInt, 3, 0);
    b_arr_ops.abc(Opcode::GetElem, 4, 2, 3); // r4 = BorrowedTree (holds 20)
    b_arr_ops.a(Opcode::EscapeReg, 4);
    b_arr_ops.a(Opcode::DropReg, 2);
    b_arr_ops.a(Opcode::Return, 4);
    let unit_arr_ops = b_arr_ops.finish(UnitLayout {
        register_count: 6,
        ..UnitLayout::default()
    });
    assert_eq!(validate(&unit_arr_ops), Ok(()));
    let uid_arr = rt.compiler().publish(unit_arr_ops).unwrap();
    let fn_arr = rt.compiler().instantiate(uid_arr, &[&[]]).unwrap();
    let h_arr = rt.hold(Value::object(fn_arr));
    let res_arr = rt
        .call(Value::object(fn_arr), Value::UNDEFINED, &[])
        .unwrap();
    assert_eq!(res_arr.as_int32(), Some(20));
    rt.release(h_arr);

    // Negative: invalid `ReuseArrayOp` sub-opcode
    let mut b_bad_subop = CodeBuilder::new();
    b_bad_subop.a_int(Opcode::LoadInt, 2, 1);
    b_bad_subop.raw(Insn::new(Opcode::NewArray, 1, 2, 2, 1));
    b_bad_subop.a(Opcode::LoadUndefined, 2);
    b_bad_subop.raw(Insn::new(Opcode::ReuseArrayOp, 2, 1, 0, 99));
    b_bad_subop.a(Opcode::EscapeReg, 2);
    b_bad_subop.a(Opcode::Return, 2);
    assert_eq!(
        validate(&b_bad_subop.finish(UnitLayout {
            register_count: 4,
            ..UnitLayout::default()
        })),
        Err(ValidateErrorKind::Flags)
    );

    // Negative: `ReuseArrayOp(POP)` on `UniqueTree` while a `BorrowedTree` register is live!
    let mut b_bad_pop_borrow = CodeBuilder::new();
    b_bad_pop_borrow.raw(Insn::new(Opcode::NewObjectLit, 2, 1, 0, 1));
    b_bad_pop_borrow.raw(Insn::new(Opcode::NewArray, 1, 2, 2, 1)); // r1 = UniqueTree
    b_bad_pop_borrow.a_int(Opcode::LoadInt, 3, 0);
    b_bad_pop_borrow.abc(Opcode::GetElem, 4, 1, 3); // r4 = BorrowedTree
    b_bad_pop_borrow.a(Opcode::LoadUndefined, 2);
    b_bad_pop_borrow.raw(Insn::new(Opcode::ReuseArrayOp, 2, 1, 0, array_op::POP)); // UAF hazard on r4!
    b_bad_pop_borrow.a(Opcode::LoadUndefined, 4);
    b_bad_pop_borrow.a(Opcode::DropReg, 2);
    b_bad_pop_borrow.a(Opcode::Return, 0);
    assert_eq!(
        validate(&b_bad_pop_borrow.finish(UnitLayout {
            register_count: 6,
            ..UnitLayout::default()
        })),
        Err(ValidateErrorKind::UnescapedUnique(4))
    );

    // 3. Negative: `CallPerceus(METHOD)` with `b + 1 >= register_count` is rejected!
    let mut b_bad_method = CodeBuilder::new();
    b_bad_method.a(Opcode::LoadUndefined, 2);
    b_bad_method.raw(Insn::new(
        Opcode::CallPerceus,
        1,
        2,
        0,
        perceus_call::BORROW_ONLY | perceus_call::METHOD,
    ));
    b_bad_method.a(Opcode::Return, 1);
    assert!(
        validate(&b_bad_method.finish(UnitLayout {
            register_count: 3,
            ..UnitLayout::default()
        }))
        .is_err()
    );

    // 4. Negative (caught by Lean 4 Theorem 12b!): `STATE_POISON` register joined from
    //    `BorrowedLocal` and `UniqueFrozen` MUST block `maybe_unfreeze` on `UniqueFrozen` `r1`!
    let mut b_poison_unfreeze = CodeBuilder::new();
    b_poison_unfreeze.raw(Insn::new(Opcode::NewObjectLit, 1, 1, 0, 1)); // pc 0: r1 = MaybeUnique
    b_poison_unfreeze.ab(Opcode::BorrowReg, 3, 1); // pc 1: r1 = UniqueFrozen, r3 = BorrowedLocal
    b_poison_unfreeze.a_jump(Opcode::JFalse, 0, 5); // pc 2 -> pc 5
    b_poison_unfreeze.ab(Opcode::BorrowReg, 2, 1); // pc 3: branch A sets r2 = BorrowedLocal (aliasing r1!)
    b_poison_unfreeze.jump(Opcode::Jmp, 7); // pc 4 -> pc 7
    b_poison_unfreeze.raw(Insn::new(Opcode::NewObjectLit, 2, 1, 0, 1)); // pc 5: branch B sets r2 = MaybeUnique
    b_poison_unfreeze.ab(Opcode::BorrowReg, 4, 2); // pc 6: r2 = UniqueFrozen, r4 = BorrowedLocal
    // pc 7 (join): r1 = UniqueFrozen, r2 = join(BorrowedLocal, UniqueFrozen) = POISON,
    //              r3 = BorrowedLocal, r4 = BorrowedLocal!
    b_poison_unfreeze.a(Opcode::LoadUndefined, 3); // pc 7: clears r3
    b_poison_unfreeze.a(Opcode::LoadUndefined, 4); // pc 8: clears r4, but r2 is STILL POISON!
    b_poison_unfreeze.a(Opcode::DropReg, 1); // pc 9: MUST FAIL because r1 is still UniqueFrozen!
    b_poison_unfreeze.a(Opcode::Return, 0);
    assert_eq!(
        validate(&b_poison_unfreeze.finish(UnitLayout {
            register_count: 6,
            ..UnitLayout::default()
        })),
        Err(ValidateErrorKind::UnescapedUnique(1))
    );

    // 5. Negative (caught by Lean 4 Theorem 12a!): under `TREE_BORROW`, joining
    //    `BorrowedParam` (`r1`) with `BorrowedLocal` (`r3`) produces `BorrowedTree`
    //    (NOT `BorrowedLocal`), so `GetField` on the joined register cannot escape via
    //    `SetGlobal` without `EscapeReg` (whereas without `TREE_BORROW`, `r1` is a leaf
    //    borrow so `r4` is `Safe` and `validate` accepts it!).
    let build_param_local_join = |perceus_flags_val: u8| {
        let mut b = CodeBuilder::new();
        b.raw(Insn::new(Opcode::NewObjectLit, 2, 1, 0, 1)); // pc 0: r2 = MaybeUnique
        b.a_jump(Opcode::JFalse, 0, 4); // pc 1 -> pc 4
        b.ab(Opcode::BorrowReg, 3, 1); // pc 2: r3 = BorrowedParam
        b.jump(Opcode::Jmp, 5); // pc 3 -> pc 5
        b.ab(Opcode::BorrowReg, 3, 2); // pc 4: r3 = BorrowedLocal (r2 -> UniqueFrozen)
        b.ab_key(Opcode::GetField, 4, 3, key_a); // pc 5: Safe if leaf, BorrowedTree if TREE_BORROW!
        b.a_key(Opcode::SetGlobal, 4, key_a); // pc 6: requires r4 <= Safe!
        b.a(Opcode::LoadUndefined, 4);
        b.a(Opcode::LoadUndefined, 3);
        b.a(Opcode::DropReg, 2);
        b.a(Opcode::Return, 0);
        b.finish(UnitLayout {
            register_count: 6,
            parameter_count: 1,
            borrow_args: 0b1,
            perceus_flags: perceus_flags_val,
            ..UnitLayout::default()
        })
    };
    assert_eq!(validate(&build_param_local_join(0)), Ok(()));
    assert_eq!(
        validate(&build_param_local_join(perceus_flags::TREE_BORROW)),
        Err(ValidateErrorKind::UnescapedUnique(4))
    );

    // 6. Positive: distinct `Gosub`/`Ret` subroutines do not cross-pollute each other's
    //    return PCs with `STATE_CLOBBERED` temporaries from later `Call` windows.
    let mut b_multi_gosub = CodeBuilder::new();
    b_multi_gosub.a_jump(Opcode::JFalse, 0, 6); // pc 0 -> pc 6
    b_multi_gosub.a(Opcode::LoadUndefined, 3); // pc 1: r3 = Safe
    b_multi_gosub.a_jump(Opcode::Gosub, 4, 5); // pc 2 -> finally_1 at pc 5, returns to pc 3
    b_multi_gosub.a(Opcode::Throw, 3); // pc 3: reads r3 (must not receive clobber from finally_2!)
    b_multi_gosub.jump(Opcode::Jmp, 6); // pc 4 -> pc 6
    b_multi_gosub.a(Opcode::Ret, 4); // pc 5: finally_1 returns via r4
    b_multi_gosub.call(Opcode::Call, 2, 2, 0); // pc 6: clobbers r2..r5 (`r3 = STATE_CLOBBERED`)
    b_multi_gosub.a_jump(Opcode::Gosub, 2, 9); // pc 7 -> finally_2 at pc 9, returns to pc 8
    b_multi_gosub.a(Opcode::Return, 0); // pc 8
    b_multi_gosub.a(Opcode::Ret, 2); // pc 9: finally_2 returns via r2
    assert_eq!(
        validate(&b_multi_gosub.finish(UnitLayout {
            register_count: 6,
            parameter_count: 1,
            borrow_args: 0b1,
            ..UnitLayout::default()
        })),
        Ok(())
    );

    // 7. Negative soundness check: `LoadInt` + `Ret` without `Gosub` cannot bypass `EscapeReg`.
    let mut b_forged_ret = CodeBuilder::new();
    b_forged_ret.raw(Insn::new(Opcode::NewObjectLit, 2, 1, 0, 1)); // pc 0: r2 = MaybeUnique
    b_forged_ret.a_int(Opcode::LoadInt, 3, 4); // pc 1: forge return PC = 4
    b_forged_ret.a(Opcode::Ret, 3); // pc 2: jumps to pc 4, skipping EscapeReg at pc 3!
    b_forged_ret.a(Opcode::EscapeReg, 2); // pc 3
    b_forged_ret.a_key(Opcode::SetGlobal, 2, key_a); // pc 4: MUST reject UnescapedUnique(2)!
    b_forged_ret.a(Opcode::Return, 0); // pc 5
    assert_eq!(
        validate(&b_forged_ret.finish(UnitLayout {
            register_count: 5,
            ..UnitLayout::default()
        })),
        Err(ValidateErrorKind::UnescapedUnique(2))
    );
}
