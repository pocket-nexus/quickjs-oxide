//! Deliberately independent of the source compiler. A host can construct
//! every one of these hints, including incorrect ones.
#![cfg(feature = "local-rc-stats")]

use oxide_core::bytecode::{CodeBuilder, builder::UnitLayout, local_rc};
use oxide_core::{Insn, LocalRcMode, LocalRcStats, Opcode::*, Runtime, RuntimeOptions, Value};

fn run(mode: LocalRcMode, body: &[Insn]) -> (Runtime, Value, LocalRcStats) {
    let mut b = CodeBuilder::new();
    for &i in body {
        b.raw(i);
    }
    let unit = b.finish(UnitLayout {
        register_count: 5,
        ..UnitLayout::default()
    });
    let mut rt = Runtime::new(RuntimeOptions::default()).unwrap();
    rt.set_local_rc_mode(mode);
    let root = rt.publish(unit).unwrap();
    let script = rt.instantiate(root, &[&[]]).unwrap();
    let result = rt.run_script(script).unwrap();
    let stats = rt.local_rc_stats();
    (rt, result, stats)
}

fn allocation(steps: usize) -> Insn {
    let mut i = Insn::new(NewObject, 1, 0, 0, 0);
    local_rc::mark(&mut i, steps);
    i
}

#[test]
fn copy_swap_and_overwrite_count_distinct_locations() {
    let code = [
        allocation(7),
        Insn::new(Mov, 2, 1, 0, 0),
        Insn::new(Mov, 1, 1, 0, 0),
        Insn::new(Mov, 2, 1, 0, 0),
        Insn::new(Swap, 2, 3, 0, 0),
        Insn::new(StrictEq, 4, 1, 3, 0),
        Insn::new(LoadUndefined, 3, 0, 0, 0),
        Insn::new(LoadTrue, 1, 0, 0, 0),
        Insn::new(Return, 4, 0, 0, 0),
    ];
    for mode in [LocalRcMode::Shadow, LocalRcMode::Release] {
        let (mut runtime, result, stats) = run(mode, &code);
        assert_eq!(result, Value::TRUE);
        assert_eq!(
            stats,
            LocalRcStats {
                started: 1,
                retains: 1,
                releases: 2,
                zeros: 1,
                retired: u64::from(mode == LocalRcMode::Release),
                abandoned: 0
            }
        );
        runtime.run_gc();
    }
}

#[test]
fn lying_interval_cannot_run_past_a_publication_or_replay_its_prefix() {
    let (mut rt, result, stats) = run(
        LocalRcMode::Release,
        &[
            allocation(3),
            Insn::new(Swap, 2, 1, 0, 0),
            Insn::new(NewArray, 3, 2, 0, 1),
            Insn::new(LoadNull, 2, 0, 0, 0),
            Insn::new(Return, 3, 0, 0, 0),
        ],
    );
    assert_eq!(stats.abandoned, 1);
    assert_eq!(stats.retired, 0);
    let hold = rt.hold(result);
    rt.run_gc();
    let item = rt
        .native_cx()
        .get(
            result.as_object().unwrap(),
            oxide_core::PropertyKey::index(0).unwrap(),
            result,
        )
        .unwrap();
    assert!(item.as_object().is_some() && rt.heap().is_live(item));
    rt.release(hold);
}

#[test]
fn short_overlong_or_bypassed_hints_grant_nothing() {
    for length in [1, 64] {
        let (rt, result, stats) = run(
            LocalRcMode::Release,
            &[
                allocation(length),
                Insn::new(Mov, 2, 1, 0, 0),
                Insn::new(Return, 2, 0, 0, 0),
            ],
        );
        assert!(result.as_object().is_some() && rt.heap().is_live(result));
        assert_eq!(stats.retired, 0);
        assert_eq!(stats.started, u64::from(length == 1));
    }
    let (_, result, stats) = run(
        LocalRcMode::Release,
        &[
            Insn::new(Jmp, 0, 0, 0, 2),
            allocation(1),
            Insn::new(LoadTrue, 1, 0, 0, 0),
            Insn::new(Return, 1, 0, 0, 0),
        ],
    );
    assert_eq!(result, Value::TRUE);
    assert_eq!(stats, LocalRcStats::default());
}

#[test]
fn failed_allocation_never_starts_an_interval() {
    let mut b = CodeBuilder::new();
    b.raw(allocation(1));
    b.a(LoadNull, 1);
    b.a(Return, 1);
    let mut rt = Runtime::new(RuntimeOptions::default()).unwrap();
    rt.set_local_rc_mode(LocalRcMode::Release);
    let id = rt
        .publish(b.finish(UnitLayout {
            register_count: 2,
            ..Default::default()
        }))
        .unwrap();
    let script = rt.instantiate(id, &[&[]]).unwrap();
    let hold = rt.hold(Value::object(script));
    rt.heap_mut().gc_mut().limits.max_bytes = 0;
    assert!(rt.run_script(script).is_err());
    assert_eq!(rt.local_rc_stats(), LocalRcStats::default());
    rt.heap_mut().gc_mut().limits.max_bytes = usize::MAX;
    assert_eq!(rt.run_script(script).unwrap(), Value::NULL);
    assert_eq!(rt.local_rc_stats().retired, 1);
    rt.release(hold);
    rt.run_gc();
    rt.heap_mut().verify();
}

#[test]
fn the_longest_interval_counts_every_distinct_register() {
    let mut b = CodeBuilder::new();
    b.raw(allocation(local_rc::MAX_STEPS));
    for i in 2..=32 {
        b.ab(Mov, i, 1);
    }
    b.ab(Swap, 1, 32);
    for i in 1..=32 {
        b.a(LoadNull, i);
    }
    b.a(Return, 1);
    let mut rt = Runtime::new(RuntimeOptions::default()).unwrap();
    rt.set_local_rc_mode(LocalRcMode::Release);
    let id = rt
        .publish(b.finish(UnitLayout {
            register_count: 33,
            ..Default::default()
        }))
        .unwrap();
    let script = rt.instantiate(id, &[&[]]).unwrap();
    assert_eq!(rt.run_script(script).unwrap(), Value::NULL);
    let stats = rt.local_rc_stats();
    assert_eq!((stats.retains, stats.releases, stats.retired), (31, 32, 1));
    rt.run_gc();
    rt.heap_mut().verify();
}
