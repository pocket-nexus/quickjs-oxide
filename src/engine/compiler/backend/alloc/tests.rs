//! Unit, differential, and end-to-end tests for event-driven register allocation.

use super::NO_LOC;
use super::events::{ActiveSlots, EndMinHeap, LiveSet, NarrowLiveSet, WideLiveSet, assign_slots};
use crate::engine::compiler::backend::run_tests::run_on_core;

/// Reference implementation matching the original linear-scan slot assignment.
fn reference_assign_slots(
    intervals: &[(u32, u32, u32)],
    is_method_callee: &[bool],
    nv: usize,
) -> (Vec<u32>, u32) {
    let mut vreg_slot = vec![NO_LOC; nv];
    let mut active: Vec<(u32, u32)> = Vec::new();
    let mut free_mask: u64 = 0;
    let mut free_overflow: Vec<u32> = Vec::new();
    let mut num_temps = 0u32;

    for &(start, end, v_u32) in intervals {
        let v = v_u32 as usize;
        let mut i = 0;
        while i < active.len() {
            if active[i].0 <= start {
                let (_, slot) = active.swap_remove(i);
                if slot < 64 {
                    free_mask |= 1u64 << slot;
                } else {
                    free_overflow.push(slot);
                }
            } else {
                i += 1;
            }
        }
        let min_slot = if !is_method_callee.is_empty() && is_method_callee[v] {
            let active_top = active.iter().map(|&(_, s)| s + 1).max().unwrap_or(0);
            active_top + 1
        } else {
            0
        };
        let slot = if min_slot < 64 && (free_mask & (!0u64 << min_slot)) != 0 {
            let avail = free_mask & (!0u64 << min_slot);
            let s = avail.trailing_zeros();
            free_mask &= !(1u64 << s);
            s
        } else if let Some((pos_i, _)) = free_overflow
            .iter()
            .enumerate()
            .filter(|&(_, &s)| s >= min_slot)
            .min_by_key(|&(_, &s)| s)
        {
            free_overflow.swap_remove(pos_i)
        } else {
            while num_temps < min_slot {
                if num_temps < 64 {
                    free_mask |= 1u64 << num_temps;
                } else {
                    free_overflow.push(num_temps);
                }
                num_temps += 1;
            }
            let s = num_temps;
            num_temps += 1;
            s
        };
        vreg_slot[v] = slot;
        active.push((end, slot));
    }

    (vreg_slot, num_temps)
}

/// Reference implementation of the op-window sweep over positions `0..num_pos`.
fn reference_sweep(
    intervals: &[(u32, u32, u32)],
    vreg_slot: &[u32],
    exclusions: &[(u32, u32)],
) -> (Vec<u32>, Vec<u32>) {
    let n_pos = exclusions.len();
    let mut op_live_top = vec![0u32; n_pos];
    let mut op_scratch_base = vec![0u32; n_pos];
    let mut live_after: Vec<(u32, u32)> = Vec::new();
    let mut iv_cursor = 0usize;

    for (p_idx, &(dst_slot, extra_slot)) in exclusions.iter().enumerate() {
        let p = p_idx as u32;
        let before_top = live_after.iter().map(|&(_, s)| s + 1).max().unwrap_or(0);
        live_after.retain(|&(e, _)| e > p);
        while iv_cursor < intervals.len() && intervals[iv_cursor].0 <= p {
            let (_, e, v) = intervals[iv_cursor];
            iv_cursor += 1;
            if e > p {
                live_after.push((e, vreg_slot[v as usize]));
            }
        }
        let mut top = 0u32;
        for &(_, slot) in &live_after {
            if slot != dst_slot && slot != extra_slot {
                top = top.max(slot + 1);
            }
        }
        op_live_top[p_idx] = top;
        op_scratch_base[p_idx] = top.max(before_top);
    }

    (op_live_top, op_scratch_base)
}

/// Event-driven sweep helper matching `alloc::sweep_live_tops` for differential testing.
fn event_sweep<L: LiveSet>(
    intervals: &[(u32, u32, u32)],
    vreg_slot: &[u32],
    exclusions: &[(u32, u32)],
    ends: &mut EndMinHeap,
    live: &mut L,
) -> (Vec<u32>, Vec<u32>) {
    let n_pos = exclusions.len();
    let mut op_live_top = vec![0u32; n_pos];
    let mut op_scratch_base = vec![0u32; n_pos];
    let mut iv_cursor = 0usize;

    for (p_idx, &(dst_slot, extra_slot)) in exclusions.iter().enumerate() {
        let p = p_idx as u32;
        let before_top = live.top();
        while let Some(expired_slot) = ends.pop_if_le(p) {
            live.remove(expired_slot);
        }
        while iv_cursor < intervals.len() && intervals[iv_cursor].0 <= p {
            let (_, e, v) = intervals[iv_cursor];
            iv_cursor += 1;
            if e > p {
                let slot = vreg_slot[v as usize];
                live.insert(slot);
                ends.push(e, slot);
            }
        }
        let top = live.top_excluding(dst_slot, extra_slot);
        op_live_top[p_idx] = top;
        op_scratch_base[p_idx] = top.max(before_top);
    }

    (op_live_top, op_scratch_base)
}

/// Minimal deterministic PRNG (xorshift64*) so differential tests need no extra crates.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn range(&mut self, upper: u32) -> u32 {
        (self.next_u64() % u64::from(upper)) as u32
    }
}

fn check_case(
    intervals: &[(u32, u32, u32)],
    is_method_callee: &[bool],
    nv: usize,
    num_pos: usize,
    rng: &mut Rng,
) {
    let (ref_slots, ref_temps) = reference_assign_slots(intervals, is_method_callee, nv);

    let mut got_slots = vec![NO_LOC; nv];
    let mut ends = EndMinHeap::new();
    let got_temps = assign_slots(intervals, is_method_callee, &mut got_slots, &mut ends);

    assert_eq!(got_temps, ref_temps, "num_temps mismatch");
    assert_eq!(got_slots, ref_slots, "vreg_slot mismatch");

    // Build per-position (dst_slot, extra_slot) exclusions:
    // include both actual defs at `p` and random/edge exclusions (equal, NO_LOC, arbitrary live).
    let mut exclusions = vec![(NO_LOC, NO_LOC); num_pos];
    let mut cursor = 0usize;
    let allocated: Vec<u32> = got_slots.iter().copied().filter(|&s| s != NO_LOC).collect();
    for (p, excl) in exclusions.iter_mut().enumerate() {
        let mut defs = [NO_LOC; 2];
        let mut count = 0usize;
        while cursor < intervals.len() && intervals[cursor].0 == p as u32 {
            if count < 2 {
                defs[count] = got_slots[intervals[cursor].2 as usize];
                count += 1;
            }
            cursor += 1;
        }
        *excl = if !allocated.is_empty() && rng.range(5) == 0 {
            let a = if rng.range(4) == 0 {
                NO_LOC
            } else {
                allocated[rng.range(allocated.len() as u32) as usize]
            };
            let b = match rng.range(4) {
                0 => NO_LOC,
                1 => a, // explicit dst == extra case
                _ => allocated[rng.range(allocated.len() as u32) as usize],
            };
            (a, b)
        } else {
            (defs[0], defs[1])
        };
    }

    let (ref_top, ref_scratch) = reference_sweep(intervals, &ref_slots, &exclusions);

    ends.clear();
    let (got_top, got_scratch) = if got_temps <= 64 {
        let mut live = NarrowLiveSet::new();
        event_sweep(intervals, &got_slots, &exclusions, &mut ends, &mut live)
    } else {
        let mut live = WideLiveSet::new(got_temps);
        event_sweep(intervals, &got_slots, &exclusions, &mut ends, &mut live)
    };
    assert_eq!(got_top, ref_top, "op_live_top mismatch");
    assert_eq!(got_scratch, ref_scratch, "op_scratch_base mismatch");

    // Also cross-check WideLiveSet directly even when num_temps <= 64.
    if got_temps > 0 && got_temps <= 64 {
        ends.clear();
        let mut live = WideLiveSet::new(got_temps);
        let (wide_top, wide_scratch) =
            event_sweep(intervals, &got_slots, &exclusions, &mut ends, &mut live);
        assert_eq!(
            wide_top, ref_top,
            "wide op_live_top mismatch on narrow case"
        );
        assert_eq!(
            wide_scratch, ref_scratch,
            "wide op_scratch_base mismatch on narrow case"
        );
    }
}

#[test]
fn end_min_heap_inline_spill_and_reuse() {
    let mut heap = EndMinHeap::new();
    // Push 200 items in reverse end order to exercise Inline -> Heap promotion and sift_up.
    for i in (0..200u32).rev() {
        heap.push(i / 3, i);
    }
    let mut popped = Vec::new();
    for pos in 0..70u32 {
        while let Some(slot) = heap.pop_if_le(pos) {
            assert!(slot / 3 <= pos);
            popped.push(slot);
        }
    }
    popped.sort_unstable();
    assert_eq!(popped, (0..200u32).collect::<Vec<_>>());
    assert_eq!(heap.pop_if_le(u32::MAX), None);

    // Clear and reuse allocated heap buffer.
    heap.clear();
    heap.push(10, 1);
    heap.push(5, 2);
    heap.push(5, 3);
    assert_eq!(heap.pop_if_le(4), None);
    let mut at_5 = Vec::new();
    while let Some(s) = heap.pop_if_le(5) {
        at_5.push(s);
    }
    at_5.sort_unstable();
    assert_eq!(at_5, vec![2, 3]);
    assert_eq!(heap.pop_if_le(10), Some(1));
}

#[test]
fn active_slots_l0_l1_l2_boundaries() {
    let mut set = ActiveSlots::new();
    assert_eq!(set.top(), 0);
    assert_eq!(set.first_free(), 0);

    // Fill through L0 (64) and L1 (4096) boundaries + 5 extra slots.
    let count = 4101u32;
    for s in 0..count {
        assert_eq!(set.first_free(), s);
        set.insert(s);
        assert_eq!(set.top(), s + 1);
    }
    assert_eq!(set.first_free(), count);

    // Free slots across word and L1 boundaries and verify lowest-first reuse.
    for &s in &[4096, 4095, 64, 63, 0] {
        set.remove(s);
    }
    for &expected in &[0, 63, 64, 4095, 4096] {
        assert_eq!(set.first_free(), expected);
        set.insert(expected);
    }
    assert_eq!(set.first_free(), count);
    assert_eq!(set.top(), count);

    // Jump across the L2 boundary (262,144) to test multi-word L2 summaries.
    let far = 262_144u32 + 7;
    set.insert(far);
    assert_eq!(set.top(), far + 1);
    assert_eq!(set.first_free(), count);
    set.remove(far);
    assert_eq!(set.top(), count);

    // Drain everything in reverse order.
    for s in (0..count).rev() {
        set.remove(s);
        assert_eq!(set.top(), s);
    }
    assert_eq!(set.first_free(), 0);
}

#[test]
fn wide_live_set_l2_boundary_and_exclusions() {
    let far = 262_144u32 + 3;
    let mut live = WideLiveSet::new(far + 1);
    assert_eq!(live.top(), 0);

    live.insert(63);
    live.insert(64);
    live.insert(4096);
    live.insert(far);
    assert_eq!(live.top(), far + 1);
    assert_eq!(live.top_excluding(far, NO_LOC), 4097);
    assert_eq!(live.top_excluding(far, far), 4097);
    assert_eq!(live.top_excluding(far, 4096), 65);
    // Ensure exclusions did not mutate live state.
    assert_eq!(live.top(), far + 1);

    // Excluding slots that are not currently live is a no-op.
    assert_eq!(live.top_excluding(0, 4095), far + 1);
    live.remove(far);
    assert_eq!(live.top(), 4097);
    live.remove(4096);
    assert_eq!(live.top(), 65);
    live.remove(64);
    assert_eq!(live.top(), 64);
    live.remove(63);
    assert_eq!(live.top(), 0);
}

#[test]
fn differential_boundaries_and_same_start_cases() {
    let mut rng = Rng::new(258);

    // Boundary widths matching & extending interval_model.py, including 4096/4097 L1 boundary.
    for &n in &[
        0usize, 1, 15, 16, 17, 63, 64, 65, 246, 247, 254, 255, 256, 512, 1024, 4096, 4097,
    ] {
        for long_end in [false, true] {
            let mut iv = Vec::with_capacity(n);
            let mut method = vec![false; n];
            for (i, is_method) in method.iter_mut().enumerate() {
                let s = i as u32;
                let e = if long_end {
                    (n + 1) as u32
                } else {
                    (i + 1) as u32
                };
                iv.push((s, e, i as u32));
                if i % 31 == 0 {
                    *is_method = true;
                }
            }
            check_case(&iv, &method, n, n + 2, &mut rng);
        }
    }

    // Same-start intervals with zero-length (end == start), method callees, and reused slots.
    let iv = vec![
        (0, 0, 0),
        (0, 0, 1),
        (0, 3, 2),
        (0, 5, 3),
        (1, 1, 4),
        (1, 1, 5),
        (1, 4, 6),
        (3, 3, 7),
        (3, 6, 8),
        (4, 4, 9),
    ];
    let method = vec![
        false, true, false, true, true, false, false, true, false, false,
    ];
    check_case(&iv, &method, iv.len(), 8, &mut rng);
}

#[test]
fn differential_random_narrow_and_wide() {
    let mut rng = Rng::new(0x0258_cafe_babe_1337);

    // 4,096 random cases across narrow and >64-slot widths.
    for case in 0..4096 {
        let wide = case % 32 == 0;
        let num_pos = if wide {
            64 + rng.range(160) as usize
        } else {
            1 + rng.range(80) as usize
        };
        let n_iv = if wide {
            80 + rng.range(180) as usize
        } else {
            rng.range(158) as usize
        };
        let mut iv = Vec::with_capacity(n_iv);
        let mut method = vec![false; n_iv];
        for (v, is_method) in method.iter_mut().enumerate() {
            let s = rng.range(num_pos as u32);
            let e = s + rng.range((num_pos as u32 + 1) - s);
            iv.push((s, e, v as u32));
            if rng.range(8) == 0 {
                *is_method = true;
            }
        }
        iv.sort_unstable_by_key(|&(s, e, v)| (s, e, v));
        check_case(&iv, &method, n_iv, num_pos, &mut rng);
    }
}

fn run_deep(source: String) -> String {
    std::thread::Builder::new()
        .stack_size(256 << 20)
        .spawn(move || {
            crate::engine::compiler::stack_guard::declare_thread_stack(256 << 20);
            run_on_core(&source)
        })
        .unwrap()
        .join()
        .unwrap()
}

#[test]
fn wide_property_calls_preserve_getter_order_and_method_this() {
    let n = if cfg!(feature = "gc-stress") {
        300
    } else {
        1024
    };
    let args = vec!["x.y"; n].join(",");
    let expected_sum: usize = (1..=n).sum();
    let expected_method_sum: usize = (n + 1..=2 * n).sum();
    let source = format!(
        "var tick = 0;\n\
         var x = {{ get y() {{ return ++tick; }} }};\n\
         function g() {{ var s = 0; for (var i = 0; i < arguments.length; i++) s += arguments[i]; \
           return arguments.length + ':' + arguments[0] + ':' + arguments[arguments.length - 1] + ':' + s; }}\n\
         var o = {{ tag: 'recv', m: function() {{ var s = 0; for (var i = 0; i < arguments.length; i++) s += arguments[i]; \
           return this.tag + ':' + arguments.length + ':' + arguments[0] + ':' + arguments[arguments.length - 1] + ':' + s; }} }};\n\
         print(g({args}));\n\
         print(o.m({args}));"
    );
    assert_eq!(
        run_deep(source),
        format!(
            "{n}:1:{n}:{expected_sum}\nrecv:{n}:{}:{}:{expected_method_sum}\n",
            n + 1,
            2 * n
        )
    );
}

#[test]
fn wide_template_interpolation_preserves_getter_order() {
    let n = if cfg!(feature = "gc-stress") {
        300
    } else {
        1024
    };
    let body = "${x.y},".repeat(n);
    let source = format!(
        "var tick = 0;\n\
         var x = {{ get y() {{ return ++tick; }} }};\n\
         var s = `{body}`;\n\
         var parts = s.split(',');\n\
         print(parts.length - 1, parts[0], parts[{last}], tick);",
        last = n - 1
    );
    assert_eq!(run_deep(source), format!("{n} 1 {n} {n}\n"));
}

#[test]
fn wide_nested_calls_and_exception_unwind_preserve_values() {
    let depth = 300usize;
    let open = "add(x.y,".repeat(depth);
    let close = ")".repeat(depth);
    let expected_sum: usize = (1..=depth).sum();
    let source = format!(
        "var tick = 0;\n\
         var x = {{ get y() {{ return ++tick; }} }};\n\
         function add(a, b) {{ return a + b; }}\n\
         print({open}0{close}, tick);\n\
         var failTick = 0;\n\
         var z = {{ get y() {{ failTick++; if (failTick === 200) throw 'boom:' + failTick; return failTick; }} }};\n\
         var wideArgs = 'ok';\n\
         try {{ add({}); }} catch (e) {{ wideArgs = e; }}\n\
         print(wideArgs, failTick);",
        vec!["z.y"; 320].join(",")
    );
    assert_eq!(
        run_deep(source),
        format!("{expected_sum} {depth}\nboom:200 200\n")
    );
}

#[test]
fn wide_add_chain_and_compile_limit_errors_preserved() {
    use crate::engine::compiler::backend::lower_script;
    use oxide_core::Runtime;
    use oxide_core::heap::gc::HeapLimits;

    // Wide `x + 1` call args (7.4B instructions before fix at 16384; test execution at 512).
    let n = 512usize;
    let args = vec!["x + 1"; n].join(",");
    let source = format!(
        "function f(x) {{ return (function() {{ var s = 0; for (var i = 0; i < arguments.length; i++) s += arguments[i]; return s; }})({args}); }}\n\
         print(f(2));"
    );
    assert_eq!(run_deep(source), format!("{}\n", n * 3));

    // Functions exceeding 256 register window for fixed params still return a clean error.
    let params = (0..260)
        .map(|i| format!("p{i}"))
        .collect::<Vec<_>>()
        .join(",");
    let too_many_params = format!("function f({params}) {{ return p0; }}");
    let mut rt = Runtime::new(HeapLimits::default()).unwrap();
    let Err(err) = lower_script(&mut rt, &too_many_params) else {
        panic!("expected register-limit compile error");
    };
    assert!(
        err.to_string().contains("256"),
        "expected register-limit compile error, got: {err}"
    );
}
