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
fn a_name_does_not_require_the_optional_code_tables() {
    use oxide_core::bytecode::{SourcePosition, UnitMetadata};

    let mut builder = CodeBuilder::new();
    builder.op(Opcode::ReturnUndefined);
    let mut code = builder.finish(UnitLayout {
        name: "named".into(),
        ..layout(5)
    });
    let bytes = size_of::<CodeUnit>() + size_of::<Insn>() + "named".len();
    assert_eq!(code.bytes(), bytes);
    assert!(code.handlers().is_empty());
    assert!(code.filename().is_none());
    assert!(code.position(0).is_none());
    assert!(code.source().is_none());
    assert!(code.direct_eval_sites().is_empty());
    assert!(code.atoms().is_empty());
    assert!(code.metadata().is_none());

    code.metadata_mut().positions = Box::new([SourcePosition {
        pc: 0,
        line: 2,
        column: 3,
    }]);
    assert_eq!(code.position(0), Some((2, 3)));
    assert_eq!(
        code.bytes(),
        bytes + size_of::<UnitMetadata>() + size_of::<SourcePosition>()
    );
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
    let unit = builder.finish(UnitLayout {
        register_count: 400,
        parameter_count: 2,
        local_count: 2,
        constant_count: 3,
        children: Vec::new(),
        captures: vec![Capture::None],
        name: "every".into(),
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
             cache sites 7"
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
    assert!(unit.positions().is_empty());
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
    lines.metadata_mut().positions = vec![position(0), position(9)].into();
    assert_eq!(validate(&lines), Err(E::LineTable));
    lines.metadata_mut().positions = vec![position(0), position(0)].into();
    assert_eq!(validate(&lines), Err(E::LineTable));
    lines.metadata_mut().positions = vec![position(0)].into();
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
        unit.metadata_mut().handlers = handlers.into();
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
fn publication_rejects_code_and_sites_before_installing_either() {
    let mut runtime = Runtime::new(HeapLimits::default()).unwrap();
    runtime.run_gc();
    let cap = runtime.heap().bytes();
    let sites = runtime.heap().ics().len();
    let static_count = runtime.code().len();
    runtime.heap_mut().gc_mut().limits.max_bytes = cap;
    let mut cached = unit_returning();
    cached.ic_count = 512;
    let error = runtime.publish(cached.clone()).unwrap_err();
    assert_eq!(error.kind, ValidateErrorKind::OutOfMemory);
    assert_eq!(error.to_string(), "out of memory");
    assert_eq!(runtime.heap().ics().len(), sites);
    assert_eq!(runtime.code().len(), static_count);
    for candidate in [unit_returning(), cached.clone()] {
        let error = runtime.transient_compiler().publish(candidate).unwrap_err();
        assert_eq!(error.kind, ValidateErrorKind::OutOfMemory);
    }
    assert_eq!(runtime.memory_report().code.dynamic_units, 0);
    assert_eq!(runtime.heap().ics().len(), sites);
    assert!(runtime.heap().bytes() <= cap);
    runtime.heap_mut().gc_mut().limits = HeapLimits::default();
    runtime.publish(cached).unwrap();
    assert_eq!(runtime.heap().ics().len(), sites + 512);
}

#[test]
fn dynamic_sites_are_charged_once_and_reused_under_a_cap() {
    let mut rt = Runtime::new(HeapLimits::default()).unwrap();
    rt.run_gc();
    let before = rt.heap().bytes();
    let caches = rt.heap().ics().bytes();
    let mut cached = unit_returning();
    let unit_bytes = cached.bytes();
    cached.ic_count = 512;
    rt.transient_compiler().publish(cached.clone()).unwrap();
    let cap = rt.heap().bytes();
    let code = rt.memory_report().code;
    assert_eq!(code.dynamic_bytes, unit_bytes);
    assert!(code.dynamic_reserved_bytes > unit_bytes);
    assert_eq!(
        cap - before,
        code.dynamic_reserved_bytes + rt.heap().ics().bytes() - caches
    );
    rt.heap_mut().gc_mut().limits.max_bytes = cap;
    for _ in 0..3 {
        rt.transient_compiler().publish(cached.clone()).unwrap();
        assert_eq!(rt.heap().bytes(), cap);
        assert_eq!(rt.memory_report().code.dynamic_units, 1);
    }
    rt.run_gc();
    assert_eq!(rt.heap().bytes(), cap - unit_bytes - 2 * size_of::<usize>());
}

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
    assert_eq!(
        runtime.code().get(first).ic_base().unwrap() as usize,
        before
    );
    assert_eq!(
        runtime.code().get(second).ic_base().unwrap() as usize,
        before + 2
    );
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
fn dynamic_shared_source_is_charged_once_and_freed_with_last_user() {
    use oxide_core::bytecode::{SHARED_SOURCE_OVERHEAD, SharedSource};

    let mut rt = Runtime::new(HeapLimits::default()).unwrap();
    rt.run_gc();
    let baseline = rt.heap().bytes();
    let backing_bytes = vec![b'a'; 32 * 1024].into_boxed_slice();
    let shared = SharedSource::new(backing_bytes);

    let make_unit = |start: u32, end: u32| {
        let mut builder = CodeBuilder::new();
        builder.op(Opcode::ReturnUndefined);
        builder.finish(UnitLayout {
            register_count: 1,
            source: Some(shared.slice(start, end).unwrap()),
            ..UnitLayout::default()
        })
    };

    let mut handles = Vec::new();
    let unit_own_bytes;
    {
        let mut compiler = rt.transient_compiler();
        let u0 = make_unit(0, 32 * 1024);
        unit_own_bytes = u0.bytes();
        let id0 = compiler.publish(u0).unwrap();
        let id1 = compiler.publish(make_unit(100, 120)).unwrap();
        let id2 = compiler.publish(make_unit(200, 220)).unwrap();
        let f0 = compiler.instantiate(id0, &[&[]]).unwrap();
        handles.push(compiler.hold(Value::object(f0)));
        let f1 = compiler.instantiate(id1, &[&[]]).unwrap();
        handles.push(compiler.hold(Value::object(f1)));
        let f2 = compiler.instantiate(id2, &[&[]]).unwrap();
        handles.push(compiler.hold(Value::object(f2)));
    }
    let report = rt.memory_report();
    assert_eq!(report.reserved_bytes(), rt.heap().bytes());
    assert_eq!(report.code.dynamic_units, 3);
    assert_eq!(report.code.source_bytes, 32 * 1024);
    assert_eq!(
        report.code.dynamic_bytes,
        3 * unit_own_bytes + 32 * 1024 + SHARED_SOURCE_OVERHEAD
    );
    rt.heap_mut().verify();

    // Release the big unit: the two surviving 20-byte closures detach into owned
    // copies and release the 32 KiB shared buffer.
    rt.release(handles.remove(0));
    rt.run_gc();
    rt.heap_mut().verify();
    let after_detach = rt.memory_report();
    assert_eq!(after_detach.reserved_bytes(), rt.heap().bytes());
    assert_eq!(after_detach.code.dynamic_units, 2);
    assert_eq!(after_detach.code.source_bytes, 40);
    assert_eq!(after_detach.code.dynamic_bytes, 2 * unit_own_bytes + 40);
    for (id, unit) in rt.units().all() {
        if id.is_dynamic() {
            assert!(unit.shared_source().is_none());
            assert_eq!(unit.source().unwrap().len(), 20);
        }
    }

    // Releasing the remaining users frees everything cleanly back to baseline.
    for handle in handles {
        rt.release(handle);
    }
    rt.run_gc();
    rt.heap_mut().verify();
    let empty = rt.memory_report();
    assert_eq!(empty.code.dynamic_units, 0);
    assert_eq!(empty.code.dynamic_bytes, 0);
    assert_eq!(empty.code.source_bytes, 0);
    assert_eq!(empty.reserved_bytes(), rt.heap().bytes());
    assert!(rt.heap().bytes() <= baseline + 512);
}

#[test]
fn dynamic_shared_source_respects_heap_cap_without_double_charging() {
    use oxide_core::bytecode::{SHARED_SOURCE_OVERHEAD, SharedSource};

    let mut rt = Runtime::new(HeapLimits::default()).unwrap();
    rt.run_gc();
    let baseline = rt.heap().bytes();
    let shared = SharedSource::new(vec![b'x'; 16 * 1024].into_boxed_slice());

    let make_unit = |start: u32, end: u32| {
        let mut builder = CodeBuilder::new();
        builder.op(Opcode::ReturnUndefined);
        builder.finish(UnitLayout {
            register_count: 1,
            source: Some(shared.slice(start, end).unwrap()),
            ..UnitLayout::default()
        })
    };

    // Cap too small for the 16 KiB shared source: first publish must fail with
    // OOM without installing any dynamic unit.
    rt.heap_mut().gc_mut().limits.max_bytes = baseline + 8 * 1024;
    let err = rt
        .transient_compiler()
        .publish(make_unit(0, 16 * 1024))
        .unwrap_err();
    assert_eq!(err.kind, ValidateErrorKind::OutOfMemory);
    assert_eq!(rt.memory_report().code.dynamic_units, 0);
    assert!(rt.heap().bytes() <= baseline + 8 * 1024);

    // Cap big enough for 1x the 16 KiB shared source + 10 small units, but far
    // too small for 10x copies (160 KiB): all 10 units must succeed.
    let cap = baseline + 16 * 1024 + SHARED_SOURCE_OVERHEAD + 16 * 1024;
    rt.heap_mut().gc_mut().limits.max_bytes = cap;
    {
        let mut compiler = rt.transient_compiler();
        for i in 0..10u32 {
            compiler
                .publish(make_unit(i * 100, 16 * 1024 - i * 100))
                .unwrap();
        }
    }
    let report = rt.memory_report();
    assert_eq!(report.code.dynamic_units, 10);
    assert_eq!(report.code.source_bytes, 16 * 1024);
    assert!(rt.heap().bytes() <= cap);
    assert_eq!(report.reserved_bytes(), rt.heap().bytes());

    rt.run_gc();
    rt.heap_mut().verify();
    assert_eq!(rt.memory_report().code.dynamic_units, 0);
    assert_eq!(rt.memory_report().code.source_bytes, 0);
}

#[test]
fn dynamic_overlapping_survivors_trim_to_smaller_shared_source_and_defer_while_running() {
    use oxide_core::bytecode::{SHARED_SOURCE_OVERHEAD, SharedSource};

    let mut rt = Runtime::new(HeapLimits::default()).unwrap();
    rt.run_gc();
    let mut raw = vec![b'a'; 64 * 1024];
    let sub_start = 40_000u32;
    let sub_len = 2_000u32;
    for (i, byte) in raw[sub_start as usize..(sub_start + sub_len) as usize]
        .iter_mut()
        .enumerate()
    {
        *byte = b'b' + (i % 20) as u8;
    }
    let expected_outer = raw[sub_start as usize..(sub_start + sub_len) as usize].to_vec();
    let expected_inner =
        raw[(sub_start + 100) as usize..(sub_start + sub_len - 100) as usize].to_vec();
    let shared = SharedSource::new(raw.into_boxed_slice());

    let make_unit = |start: u32, end: u32| {
        let mut builder = CodeBuilder::new();
        builder.op(Opcode::ReturnUndefined);
        builder.finish(UnitLayout {
            register_count: 1,
            source: Some(shared.slice(start, end).unwrap()),
            ..UnitLayout::default()
        })
    };

    let (h_big, h_outer, h_inner, id_outer);
    {
        let mut compiler = rt.transient_compiler();
        let big = compiler.publish(make_unit(0, 64 * 1024)).unwrap();
        let outer = compiler
            .publish(make_unit(sub_start, sub_start + sub_len))
            .unwrap();
        let inner = compiler
            .publish(make_unit(sub_start + 100, sub_start + sub_len - 100))
            .unwrap();
        id_outer = outer;
        let fb = compiler.instantiate(big, &[&[]]).unwrap();
        h_big = compiler.hold(Value::object(fb));
        let fo = compiler.instantiate(outer, &[&[]]).unwrap();
        h_outer = compiler.hold(Value::object(fo));
        let fi = compiler.instantiate(inner, &[&[]]).unwrap();
        h_inner = compiler.hold(Value::object(fi));
    }

    // Hold a live `Rc<CodeUnit>` (as the interpreter does while running a
    // frame) when `big` is swept: detachment must safely defer rather than
    // panic.
    let running_guard = match rt.units().get(id_outer) {
        oxide_core::bytecode::UnitRef::Dynamic(rc) => rc,
        oxide_core::bytecode::UnitRef::Static(_) => panic!("expected dynamic unit"),
    };
    rt.release(h_big);
    rt.run_gc();
    rt.heap_mut().verify();
    assert_eq!(rt.memory_report().code.source_bytes, 64 * 1024);

    // Once the frame exits (`running_guard` dropped), the next GC trims the two
    // overlapping survivors onto a single 2,000-byte shared buffer instead of
    // copying both (2,000 + 1,800 = 3,800 > 2,000 + overhead).
    drop(running_guard);
    rt.run_gc();
    rt.heap_mut().verify();
    let trimmed = rt.memory_report();
    assert_eq!(trimmed.code.dynamic_units, 2);
    assert_eq!(trimmed.code.source_bytes, sub_len as usize);
    assert_eq!(trimmed.reserved_bytes(), rt.heap().bytes());

    let mut units: Vec<_> = rt
        .units()
        .all()
        .filter(|(id, _)| id.is_dynamic())
        .map(|(_, u)| u)
        .collect();
    assert_eq!(units.len(), 2);
    let s0 = units[0].shared_source().expect("trimmed shared source");
    let s1 = units[1].shared_source().expect("trimmed shared source");
    assert!(s0.ptr_eq(s1));
    assert_eq!(s0.len(), sub_len as usize);
    assert_eq!(
        s0.allocation_bytes(),
        sub_len as usize + SHARED_SOURCE_OVERHEAD
    );
    units.sort_by_key(|u| u.source().unwrap().len());
    assert_eq!(units[0].source().unwrap(), expected_inner.as_slice());
    assert_eq!(units[1].source().unwrap(), expected_outer.as_slice());

    rt.release(h_outer);
    rt.release(h_inner);
    rt.run_gc();
    rt.heap_mut().verify();
    assert_eq!(rt.memory_report().code.dynamic_units, 0);
    assert_eq!(rt.memory_report().code.source_bytes, 0);
}

#[test]
fn weak_ref_defers_single_closure_detach_and_recovers_after_drop() {
    use oxide_core::bytecode::{SHARED_SOURCE_OVERHEAD, SharedSource, UnitRef};
    use std::rc::Rc;

    let mut rt = Runtime::new(HeapLimits::default()).unwrap();
    rt.run_gc();
    let mut raw = vec![b'a'; 32 * 1024];
    raw[100..120].copy_from_slice(b"() => 'kept closure'");
    let shared = SharedSource::new(raw.into_boxed_slice());

    let make_unit = |start: u32, end: u32| {
        let mut builder = CodeBuilder::new();
        builder.op(Opcode::ReturnUndefined);
        builder.finish(UnitLayout {
            register_count: 1,
            source: Some(shared.slice(start, end).unwrap()),
            ..UnitLayout::default()
        })
    };

    let (h_big, h_tiny, id_tiny, unit_own_bytes);
    {
        let mut compiler = rt.transient_compiler();
        let u_big = make_unit(0, 32 * 1024);
        unit_own_bytes = u_big.bytes();
        let id_big = compiler.publish(u_big).unwrap();
        id_tiny = compiler.publish(make_unit(100, 120)).unwrap();
        let f_big = compiler.instantiate(id_big, &[&[]]).unwrap();
        h_big = compiler.hold(Value::object(f_big));
        let f_tiny = compiler.instantiate(id_tiny, &[&[]]).unwrap();
        h_tiny = compiler.hold(Value::object(f_tiny));
    }

    // Downgrade to a Weak and drop the temporary strong Rc: strong_count == 1,
    // weak_count == 1, so Rc::get_mut returns None.
    let weak = match rt.units().get(id_tiny) {
        UnitRef::Dynamic(rc) => Rc::downgrade(&rc),
        UnitRef::Static(_) => panic!("expected dynamic unit"),
    };
    rt.release(h_big);
    rt.run_gc();
    rt.heap_mut().verify();
    let deferred = rt.memory_report();
    assert_eq!(deferred.reserved_bytes(), rt.heap().bytes());
    assert_eq!(deferred.code.dynamic_units, 1);
    assert_eq!(deferred.code.source_bytes, 32 * 1024);
    assert_eq!(
        deferred.code.dynamic_bytes,
        unit_own_bytes + 32 * 1024 + SHARED_SOURCE_OVERHEAD
    );
    assert_eq!(
        rt.units().get(id_tiny).source().unwrap(),
        b"() => 'kept closure'"
    );

    // Dropping Weak makes Rc uniquely mutable; next GC detaches cleanly.
    drop(weak);
    rt.run_gc();
    rt.heap_mut().verify();
    let detached = rt.memory_report();
    assert_eq!(detached.reserved_bytes(), rt.heap().bytes());
    assert_eq!(detached.code.dynamic_units, 1);
    assert_eq!(detached.code.source_bytes, 20);
    assert_eq!(detached.code.dynamic_bytes, unit_own_bytes + 20);
    assert!(rt.units().get(id_tiny).shared_source().is_none());
    assert_eq!(
        rt.units().get(id_tiny).source().unwrap(),
        b"() => 'kept closure'"
    );

    rt.release(h_tiny);
    rt.run_gc();
    rt.heap_mut().verify();
    assert_eq!(rt.memory_report().code.dynamic_units, 0);
}

#[test]
fn weak_ref_on_one_survivor_defers_whole_overlapping_group_without_partial_mutation() {
    use oxide_core::bytecode::{SHARED_SOURCE_OVERHEAD, SharedSource, UnitRef};
    use std::rc::Rc;

    let mut rt = Runtime::new(HeapLimits::default()).unwrap();
    rt.run_gc();
    let mut raw = vec![b'z'; 64 * 1024];
    let sub_start = 40_000u32;
    let sub_len = 2_000u32;
    for (i, byte) in raw[sub_start as usize..(sub_start + sub_len) as usize]
        .iter_mut()
        .enumerate()
    {
        *byte = b'a' + (i % 26) as u8;
    }
    let expected_outer = raw[sub_start as usize..(sub_start + sub_len) as usize].to_vec();
    let expected_inner =
        raw[(sub_start + 100) as usize..(sub_start + sub_len - 100) as usize].to_vec();
    let shared = SharedSource::new(raw.into_boxed_slice());
    let original_id = shared.id();

    let make_unit = |start: u32, end: u32| {
        let mut builder = CodeBuilder::new();
        builder.op(Opcode::ReturnUndefined);
        builder.finish(UnitLayout {
            register_count: 1,
            source: Some(shared.slice(start, end).unwrap()),
            ..UnitLayout::default()
        })
    };

    let (h_big, h_outer, h_inner, id_outer, id_inner, unit_own_bytes);
    {
        let mut compiler = rt.transient_compiler();
        let u_big = make_unit(0, 64 * 1024);
        unit_own_bytes = u_big.bytes();
        let id_big = compiler.publish(u_big).unwrap();
        id_outer = compiler
            .publish(make_unit(sub_start, sub_start + sub_len))
            .unwrap();
        id_inner = compiler
            .publish(make_unit(sub_start + 100, sub_start + sub_len - 100))
            .unwrap();
        let f_big = compiler.instantiate(id_big, &[&[]]).unwrap();
        h_big = compiler.hold(Value::object(f_big));
        let f_outer = compiler.instantiate(id_outer, &[&[]]).unwrap();
        h_outer = compiler.hold(Value::object(f_outer));
        let f_inner = compiler.instantiate(id_inner, &[&[]]).unwrap();
        h_inner = compiler.hold(Value::object(f_inner));
    }

    // Only `inner` has a Weak reference; `outer` is uniquely mutable. The whole
    // group must defer together with zero partial mutation or accounting change.
    let weak_inner = match rt.units().get(id_inner) {
        UnitRef::Dynamic(rc) => Rc::downgrade(&rc),
        UnitRef::Static(_) => panic!("expected dynamic unit"),
    };
    rt.release(h_big);
    rt.run_gc();
    rt.heap_mut().verify();
    let deferred = rt.memory_report();
    assert_eq!(deferred.reserved_bytes(), rt.heap().bytes());
    assert_eq!(deferred.code.source_bytes, 64 * 1024);
    assert_eq!(
        deferred.code.dynamic_bytes,
        2 * unit_own_bytes + 64 * 1024 + SHARED_SOURCE_OVERHEAD
    );
    assert_eq!(
        rt.units().get(id_outer).shared_source().unwrap().id(),
        original_id
    );
    assert_eq!(
        rt.units().get(id_inner).shared_source().unwrap().id(),
        original_id
    );

    // Dropping Weak lets the next GC shrink the whole group onto one 2,000-byte buffer.
    drop(weak_inner);
    rt.run_gc();
    rt.heap_mut().verify();
    let shrunk = rt.memory_report();
    assert_eq!(shrunk.reserved_bytes(), rt.heap().bytes());
    assert_eq!(shrunk.code.dynamic_units, 2);
    assert_eq!(shrunk.code.source_bytes, sub_len as usize);
    assert_eq!(
        shrunk.code.dynamic_bytes,
        2 * unit_own_bytes + sub_len as usize + SHARED_SOURCE_OVERHEAD
    );
    let s_outer = rt.units().get(id_outer).shared_source().unwrap().clone();
    let s_inner = rt.units().get(id_inner).shared_source().unwrap().clone();
    assert!(s_outer.ptr_eq(&s_inner));
    assert_ne!(s_outer.id(), original_id);
    assert_eq!(
        rt.units().get(id_outer).source().unwrap(),
        expected_outer.as_slice()
    );
    assert_eq!(
        rt.units().get(id_inner).source().unwrap(),
        expected_inner.as_slice()
    );

    rt.release(h_outer);
    rt.release(h_inner);
    rt.run_gc();
    rt.heap_mut().verify();
    assert_eq!(rt.memory_report().code.dynamic_units, 0);
}

#[test]
fn full_shared_sources_table_shrinks_overlapping_survivors_without_growing_map() {
    use oxide_core::bytecode::{SHARED_SOURCE_OVERHEAD, SharedSource};

    // 28 groups fills hashbrown's 32-bucket table to exact usable capacity (28),
    // where doubling to 64 buckets costs +1,024 B — more than each group's 624 B
    // shrink savings (1,024 + 32 -> 400 + 32). Replacing keys in place must
    // shrink every group on the first sweep without growing the table or
    // exceeding a zero-headroom heap cap.
    const GROUPS: usize = 28;
    const BACKING: u32 = 1024;
    const OUTER_START: u32 = 400;
    const OUTER_END: u32 = 800;
    const INNER_START: u32 = 450;
    const INNER_END: u32 = 750;

    let mut rt = Runtime::new(HeapLimits::default()).unwrap();
    rt.run_gc();

    let mut big_handles = Vec::with_capacity(GROUPS);
    let mut kept_handles = Vec::with_capacity(GROUPS * 2);
    let mut expected = Vec::with_capacity(GROUPS);
    let mut unit_own_bytes = 0usize;

    for group in 0..GROUPS {
        let mut raw = vec![b'0' + (group % 10) as u8; BACKING as usize];
        for (i, byte) in raw[OUTER_START as usize..OUTER_END as usize]
            .iter_mut()
            .enumerate()
        {
            *byte = b'a' + ((group + i) % 26) as u8;
        }
        let exp_outer = raw[OUTER_START as usize..OUTER_END as usize].to_vec();
        let exp_inner = raw[INNER_START as usize..INNER_END as usize].to_vec();
        let shared = SharedSource::new(raw.into_boxed_slice());

        let make_unit = |start: u32, end: u32| {
            let mut builder = CodeBuilder::new();
            builder.op(Opcode::ReturnUndefined);
            builder.finish(UnitLayout {
                register_count: 1,
                source: Some(shared.slice(start, end).unwrap()),
                ..UnitLayout::default()
            })
        };

        let mut compiler = rt.transient_compiler();
        let u_big = make_unit(0, BACKING);
        unit_own_bytes = u_big.bytes();
        let id_big = compiler.publish(u_big).unwrap();
        let id_outer = compiler.publish(make_unit(OUTER_START, OUTER_END)).unwrap();
        let id_inner = compiler.publish(make_unit(INNER_START, INNER_END)).unwrap();
        let f_big = compiler.instantiate(id_big, &[&[]]).unwrap();
        big_handles.push(compiler.hold(Value::object(f_big)));
        let f_outer = compiler.instantiate(id_outer, &[&[]]).unwrap();
        kept_handles.push(compiler.hold(Value::object(f_outer)));
        let f_inner = compiler.instantiate(id_inner, &[&[]]).unwrap();
        kept_handles.push(compiler.hold(Value::object(f_inner)));
        expected.push((id_outer, exp_outer, id_inner, exp_inner));
    }

    rt.run_gc();
    rt.heap_mut().verify();
    let before = rt.memory_report();
    assert_eq!(before.code.dynamic_units, GROUPS * 3);
    assert_eq!(before.code.source_bytes, GROUPS * BACKING as usize);
    let before_reserved = rt.heap().bytes();
    let before_dyn_reserved = before.code.dynamic_reserved_bytes;

    // Enforce a zero-headroom heap cap before sweeping and shrinking all 28 groups.
    rt.heap_mut().gc_mut().limits.max_bytes = before_reserved;
    for h in big_handles {
        rt.release(h);
    }
    rt.run_gc();
    rt.heap_mut().verify();

    let after = rt.memory_report();
    assert_eq!(after.reserved_bytes(), rt.heap().bytes());
    assert!(
        rt.heap().bytes() < before_reserved,
        "heap bytes should drop after shrinking all {GROUPS} groups: before={before_reserved}, after={}",
        rt.heap().bytes()
    );
    assert_eq!(after.code.dynamic_units, GROUPS * 2);
    let expected_span = (OUTER_END - OUTER_START) as usize;
    assert_eq!(after.code.source_bytes, GROUPS * expected_span);
    assert_eq!(
        after.code.dynamic_bytes,
        GROUPS * (2 * unit_own_bytes + expected_span + SHARED_SOURCE_OVERHEAD)
    );
    // Table capacity must not have expanded for the same number of entries.
    let saved_shared = GROUPS * (BACKING as usize - expected_span);
    let freed_big_units = GROUPS * (unit_own_bytes + 2 * size_of::<usize>());
    assert!(
        after.code.dynamic_reserved_bytes <= before_dyn_reserved - saved_shared - freed_big_units,
        "dynamic_reserved_bytes grew unexpectedly: before={before_dyn_reserved}, after={}",
        after.code.dynamic_reserved_bytes
    );

    for (id_outer, exp_outer, id_inner, exp_inner) in expected {
        let u_outer = rt.units().get(id_outer);
        let u_inner = rt.units().get(id_inner);
        assert!(
            u_outer
                .shared_source()
                .unwrap()
                .ptr_eq(u_inner.shared_source().unwrap())
        );
        assert_eq!(u_outer.source().unwrap(), exp_outer.as_slice());
        assert_eq!(u_inner.source().unwrap(), exp_inner.as_slice());
    }

    for h in kept_handles {
        rt.release(h);
    }
    rt.run_gc();
    rt.heap_mut().verify();
    assert_eq!(rt.memory_report().code.dynamic_units, 0);
    assert_eq!(rt.memory_report().code.source_bytes, 0);
}
