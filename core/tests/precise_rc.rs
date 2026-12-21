#![cfg(feature = "precise-rc")]

use oxide_core::bytecode::{CodeBuilder, Opcode::*, builder::UnitLayout, flags};
use oxide_core::{PreciseRcMode, PreciseRcStats, Runtime, RuntimeConfig, Value};

fn aliases(mode: PreciseRcMode, count: u8) -> Option<PreciseRcStats> {
    let mut rt = Runtime::with_config(RuntimeConfig::default().with_precise_rc(mode)).unwrap();
    let x = rt.heap_mut().property_key("x").unwrap();
    let mut b = CodeBuilder::new();
    b.a_count(NewObject, 1, 1);
    b.a_int(LoadInt, 2, 42);
    b.ab_key(DefineField, 1, 2, x);
    b.ab(Mov, 1, 1);
    for r in 2..=count {
        b.ab(Mov, r, 1);
        b.ab(Mov, r, 1);
    }
    b.ab(Swap, 1, count);
    for r in 2..=count {
        b.a(LoadUndefined, r);
    }
    b.ab_key(GetField, 1, 1, x);
    b.a(Return, 1);
    let code = b.finish(UnitLayout {
        register_count: (u16::from(count) + 1).max(3),
        flags: flags::STRICT,
        ..UnitLayout::default()
    });
    let unit = rt.publish(code).unwrap();
    let script = rt.instantiate(unit, &[&[]]).unwrap();
    assert_eq!(rt.run_script(script), Ok(Value::int32(42)));
    let stats = rt.precise_rc_stats();
    assert_eq!(stats.is_some(), cfg!(feature = "precise-rc-stats"));
    stats
}

#[test]
fn off_does_no_tracking() {
    let expected = cfg!(feature = "precise-rc-stats").then(PreciseRcStats::default);
    assert_eq!(aliases(PreciseRcMode::Off, 2), expected);
}

#[test]
fn shadow_counts_slots_even_across_the_old_parent_tag() {
    for count in [1, 2, 3, 127, 128, 129, 130, 254] {
        let stats = aliases(PreciseRcMode::Shadow, count);
        if let Some(stats) = stats {
            assert_eq!(stats.admitted, 1);
            assert_eq!(stats.copies, u64::from(count - 1));
            assert_eq!(stats.recovered_unique, u64::from(count > 1));
            assert_eq!(stats.last_drops, 1);
            assert_eq!(stats.escapes, 0);
            assert!(stats.shadow_checks > stats.copies);
        }
    }
}

#[test]
fn escape_before_overflow_is_sticky() {
    let stats = aliases(PreciseRcMode::Shadow, 255);
    if let Some(stats) = stats {
        assert_eq!(stats.copies, 253);
        assert_eq!(stats.overflows, 1);
        assert_eq!(stats.escapes, 1);
        assert_eq!(stats.last_drops, 0);
        assert_eq!(stats.recovered_unique, 0);
    }
}

#[test]
fn only_an_exact_zero_can_retire() {
    for count in [1, 2, 129, 254, 255] {
        let stats = aliases(PreciseRcMode::Release, count);
        if let Some(stats) = stats {
            assert_eq!(stats.released, u64::from(count < 255));
            assert_eq!(stats.overflows, u64::from(count == 255));
        }
    }
}

#[cfg(not(feature = "gc-stress"))]
#[test]
fn both_header_and_slots_are_reusable_before_collection() {
    let mut rt =
        Runtime::with_config(RuntimeConfig::default().with_precise_rc(PreciseRcMode::Release))
            .unwrap();
    let x = rt.heap_mut().property_key("x").unwrap();
    let mut b = CodeBuilder::new();
    for i in 0..500 {
        b.a_count(NewObject, 1, 1);
        b.a_int(LoadInt, 2, i);
        b.ab_key(DefineField, 1, 2, x);
        b.ab_key(GetField, 1, 1, x);
    }
    b.a(Return, 1);
    let unit = rt
        .publish(b.finish(UnitLayout {
            register_count: 3,
            flags: flags::STRICT,
            ..UnitLayout::default()
        }))
        .unwrap();
    let script = rt.instantiate(unit, &[&[]]).unwrap();
    let root = rt.hold(Value::object(script));
    rt.heap_mut().set_gc_manual(true);
    assert_eq!(rt.run_script(script), Ok(Value::int32(499)));
    let before = rt.memory_report();
    assert_eq!(rt.run_script(script), Ok(Value::int32(499)));
    let after = rt.memory_report();
    if let Some(stats) = rt.precise_rc_stats() {
        assert_eq!(stats.released, 1000);
    }
    assert_eq!(before.objects.live, after.objects.live);
    assert_eq!(before.objects.capacity, after.objects.capacity);
    assert_eq!(before.values.used_slots, after.values.used_slots);
    assert_eq!(before.values.capacity_slots, after.values.capacity_slots);
    assert_eq!(before.gc.collections, after.gc.collections);
    rt.release(root);
}

fn early_drop_script(rt: &mut Runtime, loop_at_end: bool) -> oxide_core::ObjectId {
    let x = rt.heap_mut().property_key("x").unwrap();
    let mut b = CodeBuilder::new();
    b.a_count(NewObject, 1, 1);
    b.a_int(LoadInt, 2, 42);
    b.ab_key(DefineField, 1, 2, x);
    b.ab_key(GetField, 1, 1, x);
    if loop_at_end {
        b.jump(JmpBack, b.pc());
    }
    b.a(Return, 1);
    let unit = rt
        .publish(b.finish(UnitLayout {
            register_count: 3,
            flags: flags::STRICT,
            ..UnitLayout::default()
        }))
        .unwrap();
    rt.instantiate(unit, &[&[]]).unwrap()
}

#[test]
fn failed_allocation_and_interrupt_leave_the_next_entry_clean() {
    use oxide_core::{Intrinsic, Throw};
    use std::sync::atomic::Ordering;

    let mut rt =
        Runtime::with_config(RuntimeConfig::default().with_precise_rc(PreciseRcMode::Release))
            .unwrap();
    let script = early_drop_script(&mut rt, false);
    let root = rt.hold(Value::object(script));
    let oom = Throw(Value::object(rt.intrinsic(Intrinsic::OutOfMemoryError)));
    let limit = rt.heap_mut().gc_mut().limits.max_bytes;
    rt.heap_mut().gc_mut().limits.max_bytes = 1;
    assert_eq!(rt.run_script(script), Err(oom));
    rt.heap_mut().gc_mut().limits.max_bytes = limit;
    rt.run_gc();
    if let Some(stats) = rt.precise_rc_stats() {
        assert_eq!(stats.admitted, 0);
    }
    assert_eq!(rt.run_script(script), Ok(Value::int32(42)));

    let looping = early_drop_script(&mut rt, true);
    let flag = rt.native_cx().interrupt_flag();
    flag.store(true, Ordering::Relaxed);
    let error = rt.run_script(looping).unwrap_err();
    assert_eq!(rt.display(error.0).unwrap(), "InternalError: interrupted");
    flag.store(false, Ordering::Relaxed);
    rt.native_cx().clear_interrupted();
    rt.run_gc();
    assert_eq!(rt.run_script(script), Ok(Value::int32(42)));
    if let Some(stats) = rt.precise_rc_stats() {
        assert_eq!(stats.last_drops, 3);
    }
    rt.release(root);
}

#[test]
fn moving_over_an_alias_leaves_one_owner() {
    let mut rt =
        Runtime::with_config(RuntimeConfig::default().with_precise_rc(PreciseRcMode::LastUse))
            .unwrap();
    let x = rt.heap_mut().property_key("x").unwrap();
    let mut b = CodeBuilder::new();
    b.a_count(NewObject, 1, 1);
    b.a_int(LoadInt, 2, 42);
    b.ab_key(DefineField, 1, 2, x);
    b.ab(Mov, 2, 1);
    b.a_key(CheckInit, 1, x);
    b.ab(Mov, 2, 1);
    b.ab_key(GetField, 1, 2, x);
    b.a(Return, 1);
    let unit = rt
        .publish(b.finish(UnitLayout {
            register_count: 3,
            flags: flags::STRICT,
            ..UnitLayout::default()
        }))
        .unwrap();
    let script = rt.instantiate(unit, &[&[]]).unwrap();
    assert_eq!(rt.run_script(script), Ok(Value::int32(42)));
    if let Some(stats) = rt.precise_rc_stats() {
        assert_eq!(stats.copies, 1);
        assert_eq!(stats.moves, 1);
        assert_eq!(stats.recovered_unique, 1);
        assert_eq!(stats.last_drops, 1);
    }
}

#[cfg(not(feature = "gc-stress"))]
#[test]
fn early_retirement_relieves_pressure_without_erasing_gross_allocations() {
    fn churn(mode: PreciseRcMode) -> (u64, usize) {
        let mut rt =
            Runtime::with_config(RuntimeConfig::low_memory().with_precise_rc(mode)).unwrap();
        let x = rt.heap_mut().property_key("x").unwrap();
        let mut b = CodeBuilder::new();
        b.a_int(LoadInt, 3, 10_000);
        let start = b.pc();
        b.a_count(NewObject, 1, 1);
        b.a_int(LoadInt, 2, 42);
        b.ab_key(DefineField, 1, 2, x);
        b.ab_key(GetField, 1, 1, x);
        b.ab(Dec, 3, 3);
        b.a_jump(JTrue, 3, start);
        b.a(Return, 1);
        let unit = rt
            .publish(b.finish(UnitLayout {
                register_count: 4,
                flags: flags::STRICT,
                ..UnitLayout::default()
            }))
            .unwrap();
        let entry = rt.instantiate(unit, &[&[]]).unwrap();
        let root = rt.hold(Value::object(entry));
        rt.run_gc();
        let before = rt.memory_report();
        assert_eq!(rt.run_script(entry), Ok(Value::int32(42)));
        let after = rt.memory_report();
        if mode == PreciseRcMode::Release {
            assert!(after.retired_since_gc >= 10_000 * size_of::<Value>());
            assert!(after.allocated_since_gc >= after.retired_since_gc);
        } else {
            assert_eq!(after.retired_since_gc, 0);
        }
        rt.run_gc();
        let reset = rt.memory_report();
        assert_eq!(reset.allocated_since_gc, 0);
        assert_eq!(reset.retired_since_gc, 0);
        rt.release(root);
        (
            after.gc.collections - before.gc.collections,
            after.allocated_since_gc,
        )
    }
    let (traced, _) = churn(PreciseRcMode::Off);
    let (counted, gross) = churn(PreciseRcMode::Release);
    assert!(traced > 0);
    assert_eq!(counted, 0);
    assert!(gross >= 10_000 * size_of::<Value>());
}

#[test]
fn consecutive_transfers_resume_at_each_ordinary_instruction_once() {
    for mode in [
        PreciseRcMode::Off,
        PreciseRcMode::Shadow,
        PreciseRcMode::Loops,
    ] {
        let mut rt =
            Runtime::with_config(RuntimeConfig::low_memory().with_precise_rc(mode)).unwrap();
        let x = rt.heap_mut().property_key("x").unwrap();
        let mut b = CodeBuilder::new();
        b.a_int(LoadInt, 3, 0);
        b.a_count(NewObject, 1, 1);
        b.a_int(LoadInt, 2, 40);
        b.ab_key(DefineField, 1, 2, x);
        for _ in 0..2 {
            // Pass the 32-instruction cache boundary. Every source dies
            // before the next read, even on either side of the increment.
            for _ in 0..32 {
                b.ab(Mov, 2, 1);
                b.ab(Mov, 1, 2);
            }
            b.ab(Inc, 3, 3);
        }
        b.ab_key(GetField, 4, 1, x);
        b.abc(Add, 5, 4, 3);
        b.a(Return, 5);
        let code = b.finish(UnitLayout {
            register_count: 6,
            flags: flags::STRICT,
            ..UnitLayout::default()
        });
        let unit = rt.publish(code).unwrap();
        let script = rt.instantiate(unit, &[&[]]).unwrap();
        assert_eq!(rt.run_script(script), Ok(Value::int32(42)));
        if mode == PreciseRcMode::Loops
            && let Some(stats) = rt.precise_rc_stats()
        {
            assert_eq!(stats.moves, 128);
            assert_eq!(stats.last_reads, 1);
            assert_eq!(stats.released, 1);
        }
    }
}
