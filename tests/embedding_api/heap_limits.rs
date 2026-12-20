//! Recovering from the heap limit through the public API and guest code.

use quickjs_oxide::engine::api::core::{Context, Runtime, RuntimeConfig, Value};

const CAP: usize = 256 << 10;

fn capped() -> (Runtime, Context) {
    let mut config = RuntimeConfig::low_memory().with_lazy_builtins(true);
    config.options.heap.max_bytes = CAP;
    let runtime = Runtime::try_with_config(config).unwrap();
    let context = runtime.context();
    (runtime, context)
}

#[test]
fn map_growth_throws_the_same_catchable_oom_and_can_retry_after_gc() {
    let (rt, ctx) = capped();
    let result = ctx.eval(
        r#"
        let held = new ArrayBuffer(64 * 1024);
        let map = new Map(), i = 0, first, caught = 0;
        for (; i < 16384; ++i) {
            try { map.set(i, i + 1); }
            catch (error) { first = error; break; }
        }
        for (let j = 0; j < 100; ++j) {
            try { map.set(i, 42); }
            catch (error) {
                if (first === error && map.size === i && !map.has(i) &&
                    map.get(i - 1) === i) ++caught;
            }
        }
        held = null;
        caught;
    "#,
    );
    assert_eq!(result.unwrap(), Value::Int(100));
    assert!(rt.memory_report().unwrap().reserved_bytes() <= CAP);
    rt.run_gc().unwrap();
    assert_eq!(
        ctx.eval("map.set(i, 42); map.get(i)").unwrap(),
        Value::Int(42)
    );
}

#[test]
fn a_sparse_array_conversion_can_be_retried_after_releasing_memory() {
    let (rt, ctx) = capped();
    let result = ctx.eval(
        r#"
        const prevent = Object.preventExtensions, extensible = Object.isExtensible;
        const items = [];
        for (let i = 0; i < 2048; i++) items[i] = i;
        let held = new ArrayBuffer(72 * 1024);
        let caught = 0;
        for (let j = 0; j < 2; ++j) {
            try { prevent(items); }
            catch (e) {
                if (e.message === "out of memory" && extensible(items)
                    && items[0] === 0 && items[2047] === 2047) ++caught;
            }
        }
        held = null;
        caught;
    "#,
    );
    assert_eq!(result.unwrap(), Value::Int(2));
    assert!(rt.memory_report().unwrap().reserved_bytes() <= CAP);
    rt.run_gc().unwrap();
    let result = ctx.eval("prevent(items); extensible(items) ? -1 : items[512] + items[2047]");
    assert_eq!(result.unwrap(), Value::Int(2559));
    assert!(rt.memory_report().unwrap().reserved_bytes() <= CAP);
}

#[test]
fn a_failed_computed_insertion_keeps_the_callbacks_entry() {
    let (rt, ctx) = capped();
    let result = ctx.eval(
        r#"
        let map = new Map(), inside, count = 0, preserved = 0;
        try {
            map.getOrInsertComputed(-1, key => {
                map.set(key, 41);
                try {
                    for (; count < 16384; ++count) map.set(count, count);
                } catch (e) { inside = e; }
                return 42;
            });
        } catch (e) {
            if (inside === e && map.size === count + 1) preserved = map.get(-1);
        }
        preserved;
    "#,
    );
    assert_eq!(result.unwrap(), Value::Int(41));
    assert!(rt.memory_report().unwrap().reserved_bytes() <= CAP);
}

#[test]
fn long_strings_fail_before_allocation_and_short_joins_still_work() {
    let (rt, ctx) = capped();
    let result = ctx.eval(
        r#"
        let expected, caught = 0;
        try { new ArrayBuffer(1 << 22); } catch (e) { expected = e; }
        try { 'a'.repeat(1 << 20); } catch (e) { if (e === expected) caught++; }
        try { 'x'.padStart(1 << 20, 'λ'); } catch (e) { if (e === expected) caught++; }
        try { 'λ'.padEnd(1 << 20); } catch (e) { if (e === expected) caught++; }
        try { 'x'.padEnd(2 ** 32 + 1); } catch (e) { if (e instanceof RangeError) caught++; }
        if ('é'.padStart(2, 'aλ') === 'aé' && 'é'.padEnd(4, 'aλ') === 'éaλa'
            && 'aλ'.repeat(3) === 'aλaλaλ') caught++;
        caught;
    "#,
    );
    assert_eq!(result.unwrap(), Value::Int(5));
    assert!(rt.memory_report().unwrap().reserved_bytes() <= CAP);
}

#[test]
fn an_indirect_eval_that_cannot_publish_throws_the_real_oom() {
    let (rt, ctx) = capped();
    let result = ctx.eval(
        r#"
        let expected, caught = 0;
        try { new ArrayBuffer(1 << 22); } catch (e) { expected = e; }
        let large = "globalThis.x;".repeat(4096);
        for (let i = 0; i < 3; i++) {
            try { (0, eval)(large); } catch (e) { if (e === expected) caught++; }
        }
        large = null;
        caught;
    "#,
    );
    assert_eq!(result.unwrap(), Value::Int(3));
    assert!(rt.memory_report().unwrap().reserved_bytes() <= CAP);
    rt.run_gc().unwrap();
    assert_eq!(ctx.eval("(0, eval)('40 + 2')").unwrap(), Value::Int(42));
}
