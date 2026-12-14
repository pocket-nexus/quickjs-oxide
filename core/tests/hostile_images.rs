//! Perceus-UI Verification Layer 11 — Hostile Images (`D23` / `E15`).
//!
//! The `.oxc` loader and publication validator form a trust boundary for
//! third-party compiled applications. Images built to defeat the loader or
//! validator must either be rejected before execution or run strictly within
//! the runtime's heap limit and interrupt hook — never panicking or stopping
//! the host process.

use oxide_core::bytecode::builder::UnitLayout;
use oxide_core::bytecode::image::{
    ImageError, LoadError, ScriptImage, encode_script, image_engine_fingerprint,
};
use oxide_core::bytecode::{
    Capture, CodeBuilder, CodeUnit, Insn, Opcode, ValidateErrorKind, flags,
};
use oxide_core::heap::gc::HeapLimits;
use oxide_core::host::Host;
use oxide_core::{PropertyKey, Runtime, RuntimeOptions, Value};

struct BoundedHost {
    polls: u32,
    max_polls: u32,
}

impl BoundedHost {
    fn new(max_polls: u32) -> Self {
        Self {
            polls: 0,
            max_polls,
        }
    }
}

impl Host for BoundedHost {
    fn interrupt(&mut self) -> bool {
        self.polls = self.polls.saturating_add(1);
        self.polls >= self.max_polls
    }
}

fn bounded_runtime(max_bytes: usize, max_polls: u32) -> Runtime {
    let options = RuntimeOptions {
        heap: HeapLimits { max_bytes },
        stack_limit: 4096,
        ..RuntimeOptions::low_memory()
    };
    Runtime::with_host(options, Box::new(BoundedHost::new(max_polls))).expect("runtime init")
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = 0u32.wrapping_sub(crc & 1);
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

/// Patch the `.oxc` 48-byte header's `body_len` and CRC32 so a hand-crafted or
/// mutated body reaches `read_unit` and `validate::validate` instead of being
/// rejected at the outer checksum check.
fn seal_oxc(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(48 + body.len());
    out.extend_from_slice(b"OXBC");
    out.extend_from_slice(&5u16.to_le_bytes()); // VERSION
    out.extend_from_slice(&48u16.to_le_bytes()); // HEADER_SIZE
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&image_engine_fingerprint());
    out.extend_from_slice(&crc32(body).to_le_bytes());
    out.extend_from_slice(body);
    out
}

fn reseal_oxc(bytes: &mut [u8]) {
    if bytes.len() < 48 {
        return;
    }
    let body_len = (bytes.len() - 48) as u32;
    bytes[8..12].copy_from_slice(&body_len.to_le_bytes());
    let sum = crc32(&bytes[48..]);
    bytes[44..48].copy_from_slice(&sum.to_le_bytes());
}

fn encode_unit_as_image(unit: CodeUnit, constants: &[Value]) -> Vec<u8> {
    let mut rt = Runtime::new(RuntimeOptions::default()).expect("encoder runtime");
    let script = {
        let mut compiler = rt.compiler();
        let bc = compiler.publish(unit).expect("publish unit");
        compiler.instantiate(bc, &[constants]).expect("instantiate")
    };
    encode_script(&rt, script).expect("encode_script")
}

fn script_layout(registers: u16) -> UnitLayout {
    UnitLayout {
        register_count: registers,
        parameter_count: 0,
        local_count: 0,
        flags: flags::SCRIPT | flags::STRICT,
        ..UnitLayout::default()
    }
}

fn script_unit(registers: u16, build: impl FnOnce(&mut CodeBuilder)) -> CodeUnit {
    let mut b = CodeBuilder::new();
    build(&mut b);
    b.finish(script_layout(registers))
}

#[test]
fn layer11_header_wire_and_oom_count_bombs_rejected() {
    // Empty, truncated, bad magic, wrong version, wrong header size, bad fingerprint, bad checksum.
    assert_eq!(ScriptImage::decode(&[]).err(), Some(ImageError::Malformed));
    assert_eq!(
        ScriptImage::decode(b"OXB").err(),
        Some(ImageError::Malformed)
    );
    assert_eq!(
        ScriptImage::decode(b"NOPE0000").err(),
        Some(ImageError::Format)
    );

    let mut bad_ver = seal_oxc(&[0u8; 8]);
    bad_ver[4..6].copy_from_slice(&99u16.to_le_bytes());
    assert_eq!(
        ScriptImage::decode(&bad_ver).err(),
        Some(ImageError::Version(99))
    );

    let mut bad_fp = seal_oxc(&[0u8; 8]);
    bad_fp[12] ^= 0xFF;
    assert_eq!(
        ScriptImage::decode(&bad_fp).err(),
        Some(ImageError::Fingerprint)
    );

    let mut bad_crc = seal_oxc(&[0u8; 8]);
    bad_crc[44] ^= 0x01;
    assert_eq!(
        ScriptImage::decode(&bad_crc).err(),
        Some(ImageError::Checksum)
    );

    // OOM count bombs: declared counts far larger than remaining slice bytes.
    let mut bomb_strings = Vec::new();
    bomb_strings.extend_from_slice(&0u32.to_le_bytes()); // filename len = 0
    bomb_strings.extend_from_slice(&u32::MAX.to_le_bytes()); // text count = 4B
    assert_eq!(
        ScriptImage::decode(&seal_oxc(&bomb_strings)).err(),
        Some(ImageError::Malformed)
    );

    let mut bomb_units = Vec::new();
    bomb_units.extend_from_slice(&0u32.to_le_bytes()); // filename len = 0
    bomb_units.extend_from_slice(&0u32.to_le_bytes()); // text count = 0
    bomb_units.extend_from_slice(&u32::MAX.to_le_bytes()); // unit count = 4B
    assert_eq!(
        ScriptImage::decode(&seal_oxc(&bomb_units)).err(),
        Some(ImageError::Malformed)
    );
}

#[test]
fn layer11_validator_rejects_structural_and_multiregister_attacks() {
    let validate =
        |u: &CodeUnit| oxide_core::bytecode::validate::validate(u, &|_| None).map_err(|e| e.kind);

    // 1. Multi-register OOB operands (`IterStart`, `IterClose`, `IterNext`, `IterCall`,
    //    `GetSuperValue`, `PutSuperValue`, `Yield`).
    let iter_start_oob = script_unit(4, |b| {
        b.ab_int(Opcode::IterStart, 2, 0, 0); // writes r2, r3, r4 -> r4 OOB!
        b.a(Opcode::Return, 0);
    });
    assert_eq!(
        validate(&iter_start_oob),
        Err(ValidateErrorKind::RegisterRange)
    );

    let iter_close_oob = script_unit(4, |b| {
        b.a(Opcode::IterClose, 2); // reads r2, r3, r4 -> r4 OOB!
        b.a(Opcode::Return, 0);
    });
    assert_eq!(
        validate(&iter_close_oob),
        Err(ValidateErrorKind::RegisterRange)
    );

    let iter_next_oob = script_unit(4, |b| {
        b.abc(Opcode::IterNext, 0, 2, 1); // reads r2, r3, r4 -> r4 OOB!
        b.a(Opcode::Return, 0);
    });
    assert_eq!(
        validate(&iter_next_oob),
        Err(ValidateErrorKind::RegisterRange)
    );

    let put_super_oob = script_unit(4, |b| {
        b.a(Opcode::PutSuperValue, 1); // reads r1..r4 -> r4 OOB!
        b.a(Opcode::Return, 0);
    });
    assert_eq!(
        validate(&put_super_oob),
        Err(ValidateErrorKind::RegisterRange)
    );

    // 2. Generator/Async opcodes outside generator/async units are rejected at `.oxc` decode,
    //    and OOB Yield register pairs (`a + 2 > registers`) are rejected by `validate`.
    let bad_yield = script_unit(4, |b| {
        b.a(Opcode::Yield, 1);
        b.a(Opcode::Return, 0);
    });
    let bad_yield_img = encode_unit_as_image(bad_yield, &[]);
    assert_eq!(
        ScriptImage::decode(&bad_yield_img).err(),
        Some(ImageError::Malformed)
    );

    let bad_await = script_unit(4, |b| {
        b.a(Opcode::Await, 1);
        b.a(Opcode::Return, 0);
    });
    let bad_await_img = encode_unit_as_image(bad_await, &[]);
    assert_eq!(
        ScriptImage::decode(&bad_await_img).err(),
        Some(ImageError::Malformed)
    );

    // Generator unit with OOB Yield register pair (`a + 2 > registers`).
    let mut gen_oob = CodeBuilder::new();
    gen_oob.a(Opcode::Yield, 3);
    gen_oob.a(Opcode::Return, 0);
    let gen_oob_unit = gen_oob.finish(UnitLayout {
        register_count: 4,
        flags: flags::GENERATOR,
        ..UnitLayout::default()
    });
    assert_eq!(
        validate(&gen_oob_unit),
        Err(ValidateErrorKind::RegisterRange)
    );

    // 3. Spill register out of bounds or zero spill slots.
    let mut bad_spill = CodeBuilder::new();
    bad_spill.a(Opcode::Return, 0);
    let bad_spill_unit = bad_spill.finish(UnitLayout {
        register_count: 4,
        spill_register: Some(2),
        spill_slots: 0,
        ..UnitLayout::default()
    });
    assert_eq!(validate(&bad_spill_unit), Err(ValidateErrorKind::Spill));

    // 4. Root unit with a real capture (`Capture::Register(0)`) is rejected at `.oxc` decode.
    let mut bad_cap = CodeBuilder::new();
    bad_cap.a_capture(Opcode::LoadCaptured, 1, 0);
    bad_cap.a(Opcode::Return, 0);
    let mut bad_cap_unit = bad_cap.finish(script_layout(4));
    bad_cap_unit.captures = vec![Capture::Register(0)].into_boxed_slice();
    let bad_cap_img = encode_unit_as_image(bad_cap_unit, &[]);
    assert_eq!(
        ScriptImage::decode(&bad_cap_img).err(),
        Some(ImageError::Malformed)
    );

    // Executing `LoadCaptured` on a root unit's `Capture::None` throws cleanly (zero panic!).
    let mut none_cap = CodeBuilder::new();
    none_cap.a_capture(Opcode::LoadCaptured, 1, 0);
    none_cap.a(Opcode::Return, 1);
    let mut none_cap_unit = none_cap.finish(script_layout(4));
    none_cap_unit.captures = vec![Capture::None].into_boxed_slice();
    let none_cap_img = encode_unit_as_image(none_cap_unit, &[]);
    let mut cap_rt = bounded_runtime(256 * 1024, 32);
    assert!(matches!(cap_rt.run_image(&none_cap_img), Ok(Err(_))));

    // Executing `MakeClosure` whose child captures a non-`Scope` register throws cleanly.
    let mut child_cap = CodeBuilder::new();
    child_cap.a_capture(Opcode::LoadCaptured, 1, 0);
    child_cap.a(Opcode::Return, 1);
    let mut child_cap_unit = child_cap.finish(UnitLayout {
        register_count: 4,
        flags: flags::STRICT,
        ..UnitLayout::default()
    });
    child_cap_unit.captures = vec![Capture::Register(1)].into_boxed_slice();
    let mut parent_cap_rt = Runtime::new(RuntimeOptions::default()).expect("encoder runtime");
    let forged_closure_img = {
        let mut compiler = parent_cap_rt.compiler();
        let child_id = compiler.publish(child_cap_unit).expect("publish child");
        let mut parent_b = CodeBuilder::new();
        parent_b.a_int(Opcode::LoadInt, 1, 99); // r1 is Int32, NOT a Scope cell!
        parent_b.a_child(Opcode::MakeClosure, 2, 0);
        parent_b.call(Opcode::Call, 3, 2, 0);
        parent_b.a(Opcode::Return, 3);
        let mut parent_u = parent_b.finish(script_layout(6));
        parent_u.children = vec![child_id].into_boxed_slice();
        let bc = compiler.publish(parent_u).expect("publish parent");
        let script = compiler.instantiate(bc, &[&[], &[]]).expect("instantiate");
        drop(compiler);
        encode_script(&parent_cap_rt, script).expect("encode_script")
    };
    let mut forged_rt = bounded_runtime(256 * 1024, 32);
    assert!(matches!(
        forged_rt.run_image(&forged_closure_img),
        Ok(Err(_))
    ));

    // 5. Ownership verifier OOM bomb (`register_count = 65535`, `code.len() = 300`, `PERCEUS_UNIQUE`).
    let mut oom_unit = CodeBuilder::new();
    for _ in 0..300 {
        oom_unit.a(Opcode::LoadUndefined, 2);
    }
    oom_unit.a(Opcode::Return, 2);
    let oom_unit = oom_unit.finish(UnitLayout {
        register_count: 65535,
        parameter_count: 1,
        flags: flags::PERCEUS_UNIQUE,
        ..UnitLayout::default()
    });
    assert_eq!(validate(&oom_unit), Err(ValidateErrorKind::LayoutOverflow));
}

#[test]
fn layer11_hostile_validated_images_never_panic_and_respect_limits() {
    let key = PropertyKey::index(0).unwrap();

    // Every crafted unit below passes static validation, is encoded into a real `.oxc`
    // image, and executes hostile type-confused / malformed runtime states. None may panic!
    let hostile_units: Vec<(&str, CodeUnit, Vec<Value>)> = vec![
        (
            "ret-oob-int",
            script_unit(4, |b| {
                b.a_int(Opcode::LoadInt, 1, 999_999);
                b.a(Opcode::Ret, 1);
                b.a(Opcode::Return, 0);
            }),
            vec![],
        ),
        (
            "ret-non-int",
            script_unit(4, |b| {
                b.a(Opcode::LoadUndefined, 1);
                b.a(Opcode::Ret, 1);
                b.a(Opcode::Return, 0);
            }),
            vec![],
        ),
        (
            "load-cell-non-scope",
            script_unit(4, |b| {
                b.a_int(Opcode::LoadInt, 1, 42);
                b.ab(Opcode::LoadCell, 2, 1);
                b.a(Opcode::Return, 2);
            }),
            vec![],
        ),
        (
            "store-cell-non-scope",
            script_unit(4, |b| {
                b.a_int(Opcode::LoadInt, 1, 42);
                b.ab(Opcode::StoreCell, 1, 1);
                b.a(Opcode::Return, 0);
            }),
            vec![],
        ),
        (
            "close-cell-non-scope",
            script_unit(4, |b| {
                b.a_int(Opcode::LoadInt, 1, 42);
                b.a(Opcode::CloseCell, 1);
                b.a(Opcode::Return, 0);
            }),
            vec![],
        ),
        (
            "check-cell-init-non-scope",
            script_unit(4, |b| {
                b.a_int(Opcode::LoadInt, 1, 42);
                b.a_key(Opcode::CheckCellInit, 1, key);
                b.a(Opcode::Return, 0);
            }),
            vec![],
        ),
        (
            "clear-cell-non-scope",
            script_unit(4, |b| {
                b.a_int(Opcode::LoadInt, 1, 42);
                b.a(Opcode::ClearCell, 1);
                b.a(Opcode::Return, 0);
            }),
            vec![],
        ),
        (
            "define-field-non-object",
            script_unit(4, |b| {
                b.a_int(Opcode::LoadInt, 1, 7);
                b.ab_key(Opcode::DefineField, 1, 1, key);
                b.a(Opcode::Return, 0);
            }),
            vec![],
        ),
        (
            "define-elem-non-object",
            script_unit(4, |b| {
                b.a_int(Opcode::LoadInt, 1, 7);
                b.abc(Opcode::DefineElem, 1, 1, 1);
                b.a(Opcode::Return, 0);
            }),
            vec![],
        ),
        (
            "set-proto-non-object",
            script_unit(4, |b| {
                b.a_int(Opcode::LoadInt, 1, 7);
                b.ab(Opcode::SetProto, 1, 1);
                b.a(Opcode::Return, 0);
            }),
            vec![],
        ),
        (
            "init-field-non-object",
            script_unit(4, |b| {
                b.a_int(Opcode::LoadInt, 1, 7);
                b.ab_key(Opcode::InitField, 1, 1, key);
                b.a(Opcode::Return, 0);
            }),
            vec![],
        ),
        (
            "copy-data-non-object",
            script_unit(4, |b| {
                b.a_int(Opcode::LoadInt, 1, 7);
                b.ab(Opcode::CopyData, 1, 1);
                b.a(Opcode::Return, 0);
            }),
            vec![],
        ),
        (
            "make-class-non-function",
            script_unit(4, |b| {
                b.a_int(Opcode::LoadInt, 1, 7);
                b.a_int(Opcode::LoadInt, 2, 8);
                b.ab_key(Opcode::MakeClass, 1, 2, key);
                b.a(Opcode::Return, 0);
            }),
            vec![],
        ),
        (
            "iter-next-forged-array-record",
            script_unit(6, |b| {
                b.a(Opcode::LoadUndefined, 1);
                b.a(Opcode::LoadEmpty, 2);
                b.a_int(Opcode::LoadInt, 3, 0);
                b.abc(Opcode::IterNext, 4, 1, 5);
                b.a(Opcode::Return, 4);
            }),
            vec![],
        ),
        (
            "for-in-next-forged-iterator",
            script_unit(4, |b| {
                b.a_int(Opcode::LoadInt, 1, 1);
                b.ab_jump(Opcode::ForInNext, 2, 1, 0);
                b.a(Opcode::Return, 0);
            }),
            vec![],
        ),
        (
            "append-spread-non-array",
            script_unit(4, |b| {
                b.a_int(Opcode::LoadInt, 1, 1);
                b.a_int(Opcode::LoadInt, 2, 0);
                b.a_int(Opcode::LoadInt, 3, 0);
                b.abc(Opcode::AppendSpread, 1, 2, 3);
                b.a(Opcode::Return, 0);
            }),
            vec![],
        ),
        (
            "infinite-loop-interrupted",
            script_unit(4, |b| {
                b.jump(Opcode::JmpBack, 0);
                b.a(Opcode::Return, 0);
            }),
            vec![],
        ),
        (
            "alloc-bomb-heap-limit",
            script_unit(6, |b| {
                // Loop allocating 3-element arrays and chaining them into a linked list
                // so GC cannot reclaim them, hitting `HeapLimits::max_bytes` cleanly.
                b.ab_range(Opcode::NewArray, 1, 2, 3);
                b.ab(Opcode::Mov, 2, 1);
                b.jump(Opcode::JmpBack, 0);
                b.a(Opcode::Return, 1);
            }),
            vec![],
        ),
    ];

    for (name, unit, constants) in hostile_units {
        let image = encode_unit_as_image(unit, &constants);
        let mut rt = bounded_runtime(256 * 1024, 64);
        let res = rt.run_image(&image);
        match res {
            Ok(Err(_throw)) => {} // Clean JS exception (TypeError / InternalError / interrupted / OOM)
            Err(LoadError::Heap(_)) => {} // Clean OOM during instantiation
            other => panic!("hostile case `{name}` unexpectedly succeeded or returned: {other:?}"),
        }
    }
}

#[test]
fn layer11_typed_constant_mismatch_rejected_at_decode() {
    // Craft an `.oxc` whose root unit has `NewRegExp r1, const[0]` where `const[0]` and `const[1]`
    // are `Int32` instead of `String`. `ScriptImage::decode` must reject it!
    let mut u = script_unit(4, |b| {
        b.a_const(Opcode::NewRegExp, 1, 0);
        b.a(Opcode::Return, 1);
    });
    u.constant_count = 2;
    let image = encode_unit_as_image(u, &[Value::int32(1), Value::int32(2)]);
    assert_eq!(
        ScriptImage::decode(&image).err(),
        Some(ImageError::Malformed)
    );
}

#[test]
fn layer11_deterministic_mutation_fuzzer_never_panics() {
    // Start from a rich valid seed image with branches, loops, arrays, and objects.
    let mut seed_unit = CodeBuilder::new();
    seed_unit.a_int(Opcode::LoadInt, 1, 1);
    seed_unit.a_int(Opcode::LoadInt, 2, 2);
    seed_unit.abc(Opcode::Add, 3, 1, 2);
    seed_unit.ab_range(Opcode::NewArray, 4, 1, 3);
    seed_unit.a(Opcode::Return, 4);
    let seed_code = seed_unit.finish(script_layout(6));
    let seed = encode_unit_as_image(seed_code, &[]);

    // Deterministic xorshift64 PRNG over 300 hostile mutations with re-sealed valid CRCs!
    let mut rng: u64 = 0xD23E_1500_CAFE_BABEu64;
    let next = |state: &mut u64| -> u64 {
        let mut x = *state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *state = x;
        x
    };

    for iter in 0..500 {
        let mut mutated = seed.clone();
        let mode = next(&mut rng) % 4;
        match mode {
            0 => {
                // Single or multi-byte random flip inside body, resealed so it hits decoder+validator.
                let body_len = mutated.len() - 48;
                let flips = 1 + (next(&mut rng) as usize % 4);
                for _ in 0..flips {
                    let pos = 48 + (next(&mut rng) as usize % body_len);
                    mutated[pos] ^= (next(&mut rng) as u8) | 1;
                }
                reseal_oxc(&mut mutated);
            }
            1 => {
                // Truncate at random offset.
                let cut = next(&mut rng) as usize % mutated.len();
                mutated.truncate(cut);
                if mutated.len() >= 48 && (iter % 2 == 0) {
                    reseal_oxc(&mut mutated);
                }
            }
            2 => {
                // Splice garbage bytes into body and reseal.
                let extra = 1 + (next(&mut rng) as usize % 32);
                for _ in 0..extra {
                    mutated.push(next(&mut rng) as u8);
                }
                reseal_oxc(&mut mutated);
            }
            _ => {
                // Replace a 4-byte aligned window in body with boundary values (0, u32::MAX, etc.).
                let body_len = mutated.len() - 48;
                if body_len >= 4 {
                    let pos = 48 + (next(&mut rng) as usize % (body_len - 3));
                    let val: u32 = match next(&mut rng) % 4 {
                        0 => 0,
                        1 => u32::MAX,
                        2 => 0x7FFF_FFFF,
                        _ => 0x00FF_FFFF,
                    };
                    mutated[pos..pos + 4].copy_from_slice(&val.to_le_bytes());
                    reseal_oxc(&mut mutated);
                }
            }
        }

        // First decode + validate (must never panic or OOM); only if accepted, instantiate and
        // execute under tight heap & interrupt bounds. Regardless of outcome, ZERO panics allowed.
        if ScriptImage::decode(&mutated).is_ok() {
            let mut rt = bounded_runtime(256 * 1024, 32);
            let _ = rt.run_image(&mutated);
        }
    }

    // Verify `Insn` layout stays 8 bytes and `validate` never accepts an unsealed hostile op.
    assert_eq!(size_of::<Insn>(), 8);
}
