//! Static instructions, image-local keys and runtime-local closure state.
#![cfg(feature = "static-code")]

use std::rc::Rc;

use oxide_core::bytecode::builder::UnitLayout;
use oxide_core::bytecode::{Capture, CodeBuilder, Instructions, ValidateErrorKind, flags};
use oxide_core::{
    CodeUnit, CodeUnitId, Handle, Insn, Opcode::*, PropertyKey, Runtime, RuntimeConfig, StringId,
    Value,
};

fn runtime() -> Runtime {
    Runtime::with_config(RuntimeConfig::low_memory()).unwrap()
}

fn unit(code: &'static [Insn], atoms: &Rc<Vec<StringId>>, sites: u32) -> CodeUnit {
    let mut unit = CodeBuilder::new().finish(UnitLayout {
        register_count: 8,
        flags: flags::STRICT,
        ..UnitLayout::default()
    });
    unit.code = Instructions::from_static(code, Rc::clone(atoms)).unwrap();
    unit.ic_count = sites;
    unit
}

#[test]
fn invalid_keys_are_rejected_before_publication() {
    static OUT_OF_RANGE: &[Insn] = &[
        Insn::new(LoadInt, 1, 0, 0, u32::MAX),
        Insn::new(GetField, 2, 1, 0, 1),
    ];
    static SYMBOL: &[Insn] = &[Insn::new(ThrowReference, 0, 0, 0, 1 << 30)];
    static MISSING: &[Insn] = &[Insn::new(SetGlobal, 1, 0, 0, 0)];
    let mut rt = runtime();
    let atoms = Rc::new(vec![rt.heap_mut().intern_pinned("present").unwrap()]);
    for (code, at) in [(OUT_OF_RANGE, 1), (SYMBOL, 0)] {
        let err = Instructions::from_static(code, Rc::clone(&atoms)).unwrap_err();
        assert_eq!(err.at, Some(at));
        assert_eq!(err.kind, ValidateErrorKind::ImageKey(code[at as usize].imm));
    }
    let err = Instructions::from_static(MISSING, Rc::default()).unwrap_err();
    assert_eq!(err.kind, ValidateErrorKind::ImageKey(0));
    // The regular publication validator still checks register and IC operands.
    static BAD_REGISTER: &[Insn] = &[Insn::new(Return, 8, 0, 0, 0)];
    static BAD_IC: &[Insn] = &[
        Insn::new(GetGlobal, 1, 7, 0, 0),
        Insn::new(Return, 1, 0, 0, 0),
    ];
    assert_eq!(
        rt.publish(unit(BAD_REGISTER, &atoms, 0)).unwrap_err().kind,
        ValidateErrorKind::Register(8)
    );
    assert_eq!(
        rt.publish(unit(BAD_IC, &atoms, 1)).unwrap_err().kind,
        ValidateErrorKind::Site(7)
    );
    assert!(rt.code().is_empty());
    assert_eq!(rt.memory_report().ic_entries, 0);
}

static CHILD: &[Insn] = &[
    Insn::new(GetGlobal, 1, 1, 0, 0),
    Insn::new(GetField, 2, 1, 0, 1),
    Insn::new(LoadCaptured, 3, 0, 0, 0),
    Insn::new(Add, 4, 2, 3, 0),
    Insn::new(Return, 4, 0, 0, 0),
];

static ROOT: &[Insn] = &[
    Insn::new(LoadInt, 1, 0, 0, 40),
    Insn::new(NewCell, 1, 1, 0, 0),
    Insn::new(NewObject, 2, 0, 0, 1),
    Insn::new(LoadInt, 3, 0, 0, 2),
    Insn::new(DefineField, 2, 3, 0, 1),
    Insn::new(DefineGlobal, 2, 0, 0, 0),
    Insn::new(MakeClosure, 4, 0, 0, 0),
    Insn::new(Return, 4, 0, 0, 0),
];

fn install(rt: &mut Runtime) -> (CodeUnitId, Handle) {
    let global = rt.heap_mut().intern_pinned("romGlobal").unwrap();
    // Publish with this last key still weak to test the runtime's pinning.
    let field = rt.heap_mut().intern("romField").unwrap();
    let atoms = Rc::new(vec![global, field]);
    let mut child = unit(CHILD, &atoms, 2);
    child.captures = vec![Capture::Register(1)].into();
    let child = rt.publish(child).unwrap();
    let mut root = unit(ROOT, &atoms, 0);
    root.flags |= flags::SCRIPT;
    root.children = vec![child].into();
    let root = rt.publish(root).unwrap();
    assert_eq!(Rc::strong_count(&atoms), 3);
    rt.run_gc();
    let function = rt.instantiate(root, &[&[], &[]]).unwrap();
    let closure = rt.run_script(function).unwrap();
    (child, rt.hold(closure))
}

fn read(rt: &mut Runtime, closure: Handle) -> Value {
    rt.run_gc();
    rt.call(rt.held(closure), Value::UNDEFINED, &[]).unwrap()
}

#[test]
fn closures_borrow_one_slice_across_distinct_atoms_child_ids_and_caches() {
    let (mut a, mut b) = (runtime(), runtime());
    // Shift all three namespaces in the second runtime.
    let mut previous = CodeBuilder::new();
    previous.a_key(
        GetGlobal,
        1,
        b.heap_mut().property_key_pinned("previous").unwrap(),
    );
    previous.a(Return, 1);
    b.publish(previous.finish(UnitLayout {
        register_count: 2,
        ..UnitLayout::default()
    }))
    .unwrap();

    let (left, first) = install(&mut a);
    let (right, second) = install(&mut b);
    assert_ne!(left, right);
    let (x, y) = (a.code().get(left), b.code().get(right));
    assert_ne!(x.instruction(1), y.instruction(1));
    assert_ne!(x.ic_base().unwrap(), y.ic_base().unwrap());
    for code in [x, y] {
        assert!(std::ptr::eq(&*code.code, CHILD));
        assert_eq!(code.instruction(CHILD.len()), None);
    }
    assert!(a.disassemble(left).contains("romField"));
    assert!(b.disassemble(right).contains("romGlobal"));
    let (x_site, y_site) = (x.ic_base().unwrap() as usize, y.ic_base().unwrap() as usize);
    assert_eq!(read(&mut a, first), Value::int32(42));
    assert!(a.heap().ics().entry(x_site).is_filled());
    assert!(b.heap().ics().entry(y_site).is_empty());
    assert_eq!(read(&mut b, second), Value::int32(42));

    let global = a.global_object();
    let root_key = a.heap_mut().property_key("romGlobal").unwrap();
    let object = a.get(global, root_key, Value::object(global)).unwrap();
    let field = a.heap_mut().property_key("romField").unwrap();
    assert!(
        a.set(object.as_object().unwrap(), field, Value::int32(3), object)
            .unwrap()
    );
    assert_eq!(read(&mut a, first), Value::int32(43));
    assert_eq!(read(&mut b, second), Value::int32(42));
    assert!(std::ptr::eq(
        a.code().get(left).code.borrowed().unwrap(),
        CHILD
    ));
    assert_eq!(CHILD[1].imm, 1);
    a.release(first);
    b.release(second);
}

#[test]
fn references_literals_and_caches_resolve_the_same_keys() {
    static CODE: &[Insn] = &[
        Insn::new(CheckGlobalVar, 0, 0, 0, 0),
        Insn::new(DeclareGlobal, 0, 0, 0, 0),
        Insn::new(LoadInt, 1, 0, 0, 10),
        Insn::new(SetGlobal, 1, 4, 0, 0),
        Insn::new(GlobalRef, 2, 0, 0, 0),
        Insn::new(GetGlobal, 3, 5, 0, 0),
        Insn::new(AddI, 3, 3, 0, 31),
        Insn::new(PutRef, 2, 3, 0, 0),
        Insn::new(GetGlobal, 4, 6, 0, 0),
        Insn::new(NewObjectLit, 5, 0, 0, 1),
        Insn::new(InitField, 5, 4, 0, 1),
        Insn::new(FinishObjectLit, 5, 0, 0, 9),
        Insn::new(GetField, 6, 5, 1, 1),
        Insn::new(AddI, 6, 6, 0, 1),
        Insn::new(SetField, 5, 6, 2, 1),
        Insn::new(GetField, 7, 5, 3, 1),
        Insn::new(DeleteField, 6, 5, 0, 1),
        Insn::new(Return, 7, 0, 0, 0),
    ];
    let mut rt = runtime();
    let atoms = Rc::new(vec![
        rt.heap_mut().intern_pinned("romVar").unwrap(),
        rt.heap_mut().intern_pinned("literalField").unwrap(),
    ]);
    let id = rt.publish(unit(CODE, &atoms, 7)).unwrap();
    let script = rt.instantiate(id, &[&[]]).unwrap();
    let held = rt.hold(Value::object(script));
    for _ in 0..3 {
        assert_eq!(rt.run_script(script), Ok(Value::int32(42)));
        rt.run_gc();
    }
    let global = rt.global_object();
    assert_eq!(
        rt.get(global, PropertyKey::atom(atoms[0]), Value::object(global)),
        Ok(Value::int32(41))
    );
    assert!(std::ptr::eq(&*rt.code().get(id).code, CODE));
    rt.release(held);
}

#[test]
fn local_binding_errors_and_rare_throws_use_runtime_atoms() {
    static UNINITIALIZED: &[Insn] = &[
        Insn::new(LoadEmpty, 1, 0, 0, 0),
        Insn::new(CheckInit, 1, 0, 0, 0),
        Insn::new(ReturnUndefined, 0, 0, 0, 0),
    ];
    static THROW: &[Insn] = &[Insn::new(ThrowReference, 0, 0, 0, 0)];
    let mut rt = runtime();
    for code in [UNINITIALIZED, THROW] {
        let key = rt.heap_mut().intern("runtimeMessage").unwrap();
        let id = rt.publish(unit(code, &Rc::new(vec![key]), 0)).unwrap();
        rt.run_gc();
        let script = rt.instantiate(id, &[&[]]).unwrap();
        let err = rt.run_script(script).unwrap_err();
        let text = rt.display(err.0).unwrap();
        assert!(text.contains("runtimeMessage"), "{text}");
    }
}

#[test]
fn editing_a_clone_resolves_keys_once_and_preserves_index_and_literal_bits() {
    static CODE: &[Insn] = &[
        Insn::new(LoadInt, 1, 0, 0, u32::MAX),
        Insn::new(GetField, 2, 0, 0, 0x8000_0007),
        Insn::new(GetField, 3, 0, 1, 0),
        Insn::new(Return, 1, 0, 0, 0),
    ];
    let mut rt = runtime();
    let atom = rt.heap_mut().intern_pinned("editableClone").unwrap();
    let original = unit(CODE, &Rc::new(vec![atom]), 2);
    let mut edit = original.clone();
    assert_eq!(edit.instruction(0), Some(CODE[0]));
    assert_eq!(
        edit.instruction(1).unwrap().key(),
        PropertyKey::index(7).unwrap()
    );
    assert_eq!(edit.instruction(2).unwrap().key(), PropertyKey::atom(atom));
    edit.code[3].a = 3;
    assert!(edit.code.borrowed().is_none());
    assert_eq!(edit.code[2].key(), PropertyKey::atom(atom));
    assert_eq!(edit.instruction(2), Some(edit.code[2]));
    assert!(std::ptr::eq(&*original.code, CODE));
    assert_eq!(original.code[2].imm, 0);
    assert_eq!(original.code[3].a, 1);
}

#[test]
fn two_images_with_key_zero_use_distinct_megamorphic_entries() {
    use oxide_core::PropertyFlags;
    use oxide_core::vm::ic::POLY;
    static GET: &[Insn] = &[
        Insn::new(GetField, 2, 1, 0, 0),
        Insn::new(Return, 2, 0, 0, 0),
    ];
    let mut rt = runtime();
    let keys = ["fromLeft", "fromRight"].map(|s| rt.heap_mut().intern_pinned(s).unwrap());
    let readers = keys.map(|atom| {
        let mut reader = unit(GET, &Rc::new(vec![atom]), 1);
        reader.parameter_count = 1;
        let id = rt.publish(reader).unwrap();
        let function = rt.instantiate(id, &[&[]]).unwrap();
        rt.hold(Value::object(function))
    });
    assert_eq!(rt.code().borrowed_instruction_bytes(), 2 * size_of_val(GET));
    let mut objects = Vec::new();
    for i in 0..=POLY {
        let object = rt.new_object().unwrap();
        objects.push(rt.hold(Value::object(object)));
        let different_shape = rt.heap_mut().property_key(&format!("shape{i}")).unwrap();
        for (key, v) in [
            (different_shape, 0),
            (PropertyKey::atom(keys[0]), 37),
            (PropertyKey::atom(keys[1]), 59),
        ] {
            rt.heap_mut()
                .add_property(object, key, PropertyFlags::DEFAULT, Value::int32(v))
                .unwrap();
        }
    }
    for round in 0..3 {
        for (i, &obj) in objects.iter().enumerate() {
            for (reader, expected) in readers.into_iter().zip([37, 59]) {
                let v = rt
                    .call(rt.held(reader), Value::UNDEFINED, &[rt.held(obj)])
                    .unwrap();
                assert_eq!(v, Value::int32(expected));
            }
            if round == 0 && i == 1 {
                assert_eq!(rt.heap().ics().site_states().1, 2);
            }
        }
        assert_eq!(rt.heap().ics().site_states().2, 2);
        rt.run_gc();
    }
    if let Some(report) = rt.ic_report(2) {
        assert!(
            report.contains("fromLeft") && report.contains("fromRight"),
            "{report}"
        );
    }
    for handle in objects.into_iter().chain(readers) {
        rt.release(handle);
    }
}

#[test]
fn transient_publication_charges_a_private_copy_and_traces_only_its_key() {
    static GET: &[Insn] = &[
        Insn::new(GetGlobalOrUndefined, 1, 0, 0, 0),
        Insn::new(Return, 1, 0, 0, 0),
    ];
    let mut rt = runtime();
    let (id, atom, other, function) = {
        let mut compiler = rt.transient_compiler();
        let atom = compiler.heap_mut().intern("transientOnly").unwrap();
        let other = compiler.heap_mut().intern("unreferenced").unwrap();
        let table = Rc::new(vec![atom, other]);
        let source = unit(GET, &table, 1);
        let id = compiler.publish(source.clone()).unwrap();
        assert_eq!(Rc::strong_count(&table), 2);
        assert!(std::ptr::eq(&*source.code, GET));
        let function = compiler.instantiate(id, &[&[]]).unwrap();
        (id, atom, other, function)
    };
    let handle = rt.hold(Value::object(function));
    rt.run_gc();
    let loaded = rt.units().get(id);
    assert!(loaded.code.borrowed().is_none());
    assert_eq!(loaded.code[0].key(), PropertyKey::atom(atom));
    assert_eq!(rt.memory_report().code.dynamic_bytes, loaded.bytes());
    drop(loaded);
    assert!(rt.heap().is_live(Value::string(atom)));
    assert!(!rt.heap().is_live(Value::string(other)));
    assert_eq!(rt.run_script(function), Ok(Value::UNDEFINED));
    rt.release(handle);
    rt.run_gc();
    assert!(!rt.heap().is_live(Value::string(atom)));
    assert!(rt.units().lookup(id).is_none());
    assert_eq!(rt.memory_report().code.dynamic_bytes, 0);
}
