//! Publication must be sufficient even for an independent bytecode producer.
#![cfg(feature = "local-rc")]

use oxide_core::bytecode::{CodeBuilder, Handler, ValidateErrorKind, builder::UnitLayout, flags};
use oxide_core::{
    CodeStore, CodeUnit, Insn, LocalRcMode, Opcode::*, Runtime, RuntimeOptions, Value,
};

const NEW: Insn = Insn::new(NewObject, 1, 0, 0, 0);
const DROP: Insn = Insn::new(DropLocal, 1, 0, 0, 0);
const END: Insn = Insn::new(Return, 1, 0, 0, 0);

fn unit(code: &[Insn]) -> CodeUnit {
    let mut b = CodeBuilder::new();
    for &i in code {
        b.raw(i);
    }
    b.finish(UnitLayout {
        register_count: 5,
        ..Default::default()
    })
}

fn reject(code: CodeUnit) {
    let mut store = CodeStore::default();
    assert_eq!(
        store.publish(code).unwrap_err().kind,
        ValidateErrorKind::Ownership
    );
    assert!(store.is_empty());
}

#[test]
fn cannot_bypass_allocation_or_drop_an_alias_twice() {
    let copy = Insn::new(Mov, 2, 1, 0, 0);
    let kill = Insn::new(LoadNull, 1, 0, 0, 0);
    reject(unit(&[DROP, END]));
    reject(unit(&[NEW, DROP, DROP, END]));
    reject(unit(&[NEW, copy, DROP, END]));
    reject(unit(&[NEW, kill, DROP, END]));
    reject(unit(&[NEW, copy, kill, DROP, END]));
    reject(unit(&[NEW, Insn::new(NewObject, 3, 0, 0, 0), DROP, END]));
    reject(unit(&[Insn::new(Jmp, 0, 0, 0, 2), NEW, DROP, END]));
    reject(unit(&[NEW, DROP, Insn::new(JmpBack, 0, 0, 0, 1)]));
    reject(unit(&[NEW, Insn::new(NewArray, 2, 1, 0, 1), DROP, END]));
    reject(unit(&[NEW, Insn::new(Call, 4, 0, 1, 0), DROP, END]));
    for flag in [
        flags::GENERATOR,
        flags::ASYNC,
        flags::ARGUMENTS,
        flags::EVAL,
    ] {
        let mut bad = unit(&[NEW, DROP, END]);
        bad.flags |= flag;
        reject(bad);
    }
    let mut caught = unit(&[NEW, DROP, END]);
    caught.metadata_mut().handlers = vec![Handler {
        start: 0,
        end: 1,
        target: 1,
        register: 2,
    }]
    .into();
    reject(caught);
}

#[test]
fn only_proven_own_fields_allow_reads_and_writes() {
    let define = Insn::new(DefineField, 1, 2, 0, 7);
    let define2 = Insn::new(DefineField, 1, 2, 0, 8);
    let read = Insn::new(GetField, 3, 1, 0, 7);
    let write = Insn::new(SetField, 1, 2, 0, 7);
    let alias = Insn::new(Mov, 2, 1, 0, 0);
    // Missing field read on tracked object or its alias.
    reject(unit(&[NEW, read, DROP, END]));
    reject(unit(&[NEW, define, Insn { imm: 8, ..read }, DROP, END]));
    reject(unit(&[
        NEW,
        define,
        Insn::new(Mov, 4, 1, 0, 0),
        Insn::new(GetField, 3, 4, 0, 8),
        Insn::new(LoadNull, 4, 0, 0, 0),
        DROP,
        END,
    ]));
    // Self-store via DefineField (direct or alias).
    reject(unit(&[NEW, Insn { b: 1, ..define }, DROP, END]));
    reject(unit(&[
        NEW,
        alias,
        define,
        Insn::new(LoadNull, 2, 0, 0, 0),
        DROP,
        END,
    ]));
    // Index key on DefineField.
    reject(unit(&[
        NEW,
        Insn {
            imm: 1 << 31,
            ..define
        },
        DROP,
        END,
    ]));
    // SetField on missing own key (can invoke Object.prototype setter).
    reject(unit(&[NEW, write, DROP, END]));
    reject(unit(&[NEW, define, Insn { imm: 8, ..write }, DROP, END]));
    // Self-store and heap escape via SetField (direct or alias).
    reject(unit(&[NEW, define, Insn { b: 1, ..write }, DROP, END]));
    reject(unit(&[
        NEW,
        define,
        Insn::new(SetField, 3, 1, 0, 7),
        DROP,
        END,
    ]));
    reject(unit(&[
        NEW,
        define,
        Insn::new(Mov, 4, 1, 0, 0),
        Insn::new(SetField, 3, 4, 0, 7),
        Insn::new(LoadNull, 4, 0, 0, 0),
        DROP,
        END,
    ]));
    // DeleteField removes own property / transitions to dictionary.
    reject(unit(&[
        NEW,
        define,
        Insn::new(DeleteField, 3, 1, 0, 7),
        DROP,
        END,
    ]));

    // Valid: multi-field DefineField, read & write own fields, and non-owner
    // GetField / SetField that never observe or store the tracked object.
    let mut store = CodeStore::default();
    store
        .publish(unit(&[
            NEW,
            define,
            define2,
            write,
            read,
            Insn::new(GetField, 3, 2, 0, 9),
            Insn::new(SetField, 2, 3, 0, 9),
            DROP,
            END,
        ]))
        .unwrap();
}

#[test]
fn new_object_lit_requires_ordered_distinct_init_and_finish() {
    let lit = Insn::new(NewObjectLit, 1, 0, u8::MAX, 2);
    let init0 = Insn::new(InitField, 1, 2, 0, 7);
    let init1 = Insn::new(InitField, 1, 3, 1, 8);
    let finish = Insn::new(FinishObjectLit, 1, 0, 0, 0);

    // Incomplete init or missing FinishObjectLit.
    reject(unit(&[lit, DROP, END]));
    reject(unit(&[lit, init0, DROP, END]));
    reject(unit(&[lit, init0, init1, DROP, END]));
    reject(unit(&[lit, init0, finish, DROP, END]));
    // Out-of-order slots or duplicate keys.
    reject(unit(&[
        lit,
        Insn::new(InitField, 1, 2, 1, 8),
        Insn::new(InitField, 1, 3, 0, 7),
        finish,
        DROP,
        END,
    ]));
    reject(unit(&[
        lit,
        init0,
        Insn::new(InitField, 1, 3, 1, 7),
        finish,
        DROP,
        END,
    ]));
    // Self-store or index key inside InitField.
    reject(unit(&[
        lit,
        Insn::new(InitField, 1, 1, 0, 7),
        init1,
        finish,
        DROP,
        END,
    ]));
    reject(unit(&[
        lit,
        Insn::new(InitField, 1, 2, 0, 1 << 31),
        init1,
        finish,
        DROP,
        END,
    ]));
    // Premature read or alias before FinishObjectLit.
    reject(unit(&[
        lit,
        init0,
        Insn::new(GetField, 4, 1, 0, 7),
        init1,
        finish,
        DROP,
        END,
    ]));
    reject(unit(&[
        lit,
        init0,
        Insn::new(Mov, 4, 1, 0, 0),
        init1,
        finish,
        Insn::new(LoadNull, 4, 0, 0, 0),
        DROP,
        END,
    ]));
    // Out-of-range slot count (0 or >16) on NewObjectLit.
    reject(unit(&[
        Insn::new(NewObjectLit, 1, 0, u8::MAX, 0),
        finish,
        DROP,
        END,
    ]));
    reject(unit(&[
        Insn::new(NewObjectLit, 1, 0, u8::MAX, 17),
        DROP,
        END,
    ]));
    // Double FinishObjectLit or post-finish InitField.
    reject(unit(&[lit, init0, init1, finish, finish, DROP, END]));
    reject(unit(&[lit, init0, init1, finish, init0, DROP, END]));

    // Valid: full ordered distinct NewObjectLit + non-owner GetField during
    // init + FinishObjectLit + own SetField / GetField + DropLocal.
    let mut store = CodeStore::default();
    store
        .publish(unit(&[
            lit,
            Insn::new(GetField, 4, 2, 0, 10),
            Insn::new(InitField, 1, 4, 0, 7),
            init1,
            finish,
            Insn::new(SetField, 1, 2, 0, 7),
            Insn::new(GetField, 4, 1, 0, 8),
            DROP,
            END,
        ]))
        .unwrap();
}

#[test]
fn forged_ic_sharing_or_duplicate_finish_cannot_poison_new_object_lit() {
    // Helper that builds a CodeUnit with explicit raw `c` IC sites (bypassing
    // CodeBuilder's automatic site renumbering) to simulate a forged producer.
    let raw_unit = |code: &[Insn], ic_count: u32| {
        let mut u = unit(code);
        u.code = code.to_vec().into();
        u.ic_count = ic_count;
        u
    };

    // 1. Two NewObjectLits sharing IC site 0 with different keys: the first
    //    would poison the second's warm shape and make GetField walk prototype.
    reject(raw_unit(
        &[
            Insn::new(NewObjectLit, 1, 0, 0, 2),
            Insn::new(InitField, 1, 2, 0, 7),
            Insn::new(InitField, 1, 3, 1, 8),
            Insn::new(FinishObjectLit, 1, 0, 0, 0),
            Insn::new(NewObjectLit, 1, 0, 0, 2),
            Insn::new(InitField, 1, 2, 0, 9),
            Insn::new(InitField, 1, 3, 1, 10),
            Insn::new(FinishObjectLit, 1, 0, 0, 4),
            Insn::new(GetField, 4, 1, 1, 9),
            DROP,
            END,
        ],
        2,
    ));

    // 2. GetField sharing IC site 0 with NewObjectLit.
    reject(raw_unit(
        &[
            Insn::new(GetField, 4, 2, 0, 7),
            Insn::new(NewObjectLit, 1, 0, 0, 2),
            Insn::new(InitField, 1, 2, 0, 7),
            Insn::new(InitField, 1, 3, 1, 8),
            Insn::new(FinishObjectLit, 1, 0, 0, 1),
            DROP,
            END,
        ],
        1,
    ));

    // 3. SetField sharing IC site 0 with NewObjectLit.
    reject(raw_unit(
        &[
            Insn::new(NewObjectLit, 1, 0, 0, 2),
            Insn::new(InitField, 1, 2, 0, 7),
            Insn::new(InitField, 1, 3, 1, 8),
            Insn::new(FinishObjectLit, 1, 0, 0, 0),
            Insn::new(SetField, 1, 2, 0, 7),
            DROP,
            END,
        ],
        1,
    ));

    // 4. Duplicate FinishObjectLit after DropLocal poisoning IC site 0 with an
    //    external object's shape for the next warm execution.
    reject(raw_unit(
        &[
            Insn::new(NewObjectLit, 1, 0, 0, 2),
            Insn::new(InitField, 1, 2, 0, 7),
            Insn::new(InitField, 1, 3, 1, 8),
            Insn::new(FinishObjectLit, 1, 0, 0, 0),
            Insn::new(GetField, 4, 1, 1, 7),
            DROP,
            Insn::new(Mov, 1, 2, 0, 0),
            Insn::new(FinishObjectLit, 1, 0, 0, 0),
            Insn::new(Return, 4, 0, 0, 0),
        ],
        2,
    ));

    // 5. Early FinishObjectLit before NewObjectLit poisoning IC site 0.
    reject(raw_unit(
        &[
            Insn::new(FinishObjectLit, 1, 0, 0, 1),
            Insn::new(NewObjectLit, 1, 0, 0, 2),
            Insn::new(InitField, 1, 2, 0, 7),
            Insn::new(InitField, 1, 3, 1, 8),
            Insn::new(FinishObjectLit, 1, 0, 0, 1),
            DROP,
            END,
        ],
        1,
    ));

    // 6. Distinct IC sites for two sequential NewObjectLits pass publication.
    let mut store = CodeStore::default();
    store
        .publish(raw_unit(
            &[
                Insn::new(NewObjectLit, 1, 0, 0, 2),
                Insn::new(InitField, 1, 2, 0, 7),
                Insn::new(InitField, 1, 3, 1, 8),
                Insn::new(FinishObjectLit, 1, 0, 0, 0),
                DROP,
                Insn::new(NewObjectLit, 1, 0, 1, 2),
                Insn::new(InitField, 1, 2, 0, 9),
                Insn::new(InitField, 1, 3, 1, 10),
                Insn::new(FinishObjectLit, 1, 0, 0, 5),
                Insn::new(GetField, 4, 1, 2, 9),
                DROP,
                END,
            ],
            3,
        ))
        .unwrap();
}

#[test]
fn transfer_self_copy_and_high_registers_preserve_the_count() {
    let mut b = CodeBuilder::new();
    b.raw(NEW);
    b.ab(Mov, 1, 1);
    for r in 2..=255 {
        b.ab(Mov, r, 1);
    }
    for r in 1..255 {
        b.a(LoadNull, r);
    }
    b.a(DropLocal, 255);
    b.a(Return, 255);
    let unit = b.finish(UnitLayout {
        register_count: 256,
        ..Default::default()
    });
    use oxide_core::bytecode::disasm::{disassemble, key_placeholder};
    let text = disassemble(&unit, &mut key_placeholder);
    let drop = text
        .lines()
        .find(|line| line.contains("DropLocal"))
        .unwrap();
    assert!(drop.ends_with("t254"), "{drop}");
    for mode in [LocalRcMode::Off, LocalRcMode::Shadow, LocalRcMode::Release] {
        let mut rt = Runtime::new(RuntimeOptions::default()).unwrap();
        rt.set_local_rc_mode(mode);
        let id = rt.publish(unit.clone()).unwrap();
        let script = rt.instantiate(id, &[&[]]).unwrap();
        assert_eq!(rt.run_script(script).unwrap(), Value::UNDEFINED);
        #[cfg(feature = "local-rc-stats")]
        assert_eq!(
            rt.local_rc_stats().retired,
            u64::from(mode == LocalRcMode::Release)
        );
        rt.run_gc();
        rt.heap_mut().verify();
    }
}

#[test]
fn failed_allocation_never_reaches_a_drop() {
    let mut rt = Runtime::new(RuntimeOptions::default()).unwrap();
    rt.set_local_rc_mode(LocalRcMode::Release);
    let id = rt.publish(unit(&[NEW, DROP, END])).unwrap();
    let script = rt.instantiate(id, &[&[]]).unwrap();
    let hold = rt.hold(Value::object(script));
    rt.heap_mut().gc_mut().limits.max_bytes = 0;
    assert!(rt.run_script(script).is_err());
    #[cfg(feature = "local-rc-stats")]
    assert_eq!(rt.local_rc_stats(), Default::default());
    rt.heap_mut().gc_mut().limits.max_bytes = usize::MAX;
    assert_eq!(rt.run_script(script).unwrap(), Value::UNDEFINED);
    rt.release(hold);
    rt.run_gc();
    rt.heap_mut().verify();
}

#[test]
fn early_drop_before_admitted_suffix_passes_while_premature_drop_fails() {
    let copy = Insn::new(Mov, 2, 1, 0, 0);
    let cmp1 = Insn::new(StrictEq, 3, 1, 2, 0);
    let kill1 = Insn::new(LoadNull, 1, 0, 0, 0);
    let cmp2 = Insn::new(StrictEq, 4, 2, 1, 0);
    let drop2 = Insn::new(DropLocal, 2, 0, 0, 0);
    let suffix = Insn::new(StrictEq, 3, 3, 4, 0);
    let ret3 = Insn::new(Return, 3, 0, 0, 0);

    // Dropping r2 while r1 still holds the object (before LoadNull r1) fails.
    reject(unit(&[NEW, copy, cmp1, drop2, kill1, cmp2, suffix, ret3]));
    // Dropping r1 after LoadNull r1 (already cleared) fails.
    reject(unit(&[NEW, copy, cmp1, kill1, DROP, cmp2, suffix, ret3]));

    // Dropping the sole remaining owner r2 right after cmp2, before suffix, passes.
    let mut store = CodeStore::default();
    store
        .publish(unit(&[NEW, copy, cmp1, kill1, cmp2, drop2, suffix, ret3]))
        .unwrap();
}
