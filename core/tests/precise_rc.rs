#![cfg(feature = "precise-rc")]

use oxide_core::bytecode::{CodeBuilder, Opcode::*, builder::UnitLayout, flags};
use oxide_core::{PreciseRcMode, PreciseRcStats, Runtime, RuntimeConfig, Value};

fn aliases(mode: PreciseRcMode, count: u8) -> PreciseRcStats {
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
    rt.precise_rc_stats()
}

#[test]
fn off_does_no_tracking() {
    assert_eq!(aliases(PreciseRcMode::Off, 2), PreciseRcStats::default());
}

#[test]
fn shadow_counts_slots_even_across_the_old_parent_tag() {
    for count in [1, 2, 3, 127, 128, 129, 130, 254] {
        let stats = aliases(PreciseRcMode::Shadow, count);
        assert_eq!(stats.admitted, 1);
        assert_eq!(stats.copies, u64::from(count - 1));
        assert_eq!(stats.recovered_unique, u64::from(count > 1));
        assert_eq!(stats.last_drops, 1);
        assert_eq!(stats.escapes, 0);
        assert!(stats.shadow_checks > stats.copies);
    }
}

#[test]
fn escape_before_overflow_is_sticky() {
    let stats = aliases(PreciseRcMode::Shadow, 255);
    assert_eq!(stats.copies, 253);
    assert_eq!(stats.overflows, 1);
    assert_eq!(stats.escapes, 1);
    assert_eq!(stats.last_drops, 0);
    assert_eq!(stats.recovered_unique, 0);
}
