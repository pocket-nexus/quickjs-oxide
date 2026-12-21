//! End-to-end tests of the real source compiler and both image paths.
#![cfg(feature = "local-rc-stats")]

use oxide_core::{LocalRcMode, LocalRcStats, Runtime, RuntimeConfig, Value};
use quickjs_oxide::engine::api::image::{
    DebugInfoMode, compile_script_for_runtime, compile_script_image_with_debug,
};

const PRIVATE: &[u8] = b"function f(x){let a={n:x};let b=a;return b.n===x} f(7)";

fn check_one(rt: &mut Runtime, script: oxide_core::ObjectId, mode: LocalRcMode) {
    rt.set_local_rc_mode(mode);
    assert_eq!(rt.run_script(script).unwrap(), Value::TRUE);
    let stats = rt.local_rc_stats();
    if mode == LocalRcMode::Off || cfg!(feature = "register-stress") {
        assert_eq!(stats, LocalRcStats::default());
    } else {
        assert_eq!(stats.drops, 1);
        assert_eq!(stats.retired, u64::from(mode == LocalRcMode::Release));
    }
    rt.run_gc();
    rt.heap_mut().verify();
}

#[test]
fn ordinary_and_stripped_images_work_in_all_three_modes() {
    for debug in [DebugInfoMode::Full, DebugInfoMode::StripDebug] {
        let image = compile_script_image_with_debug(PRIVATE, "drop.js", debug).unwrap();
        for mode in [LocalRcMode::Off, LocalRcMode::Shadow, LocalRcMode::Release] {
            let mut rt = Runtime::with_config(RuntimeConfig::low_memory()).unwrap();
            let script = rt.load_image(&image).unwrap();
            check_one(&mut rt, script, mode);
        }
    }
}

#[cfg(feature = "static-code")]
#[test]
fn borrowed_instructions_run_verified_drops_without_patching() {
    use oxide_core::bytecode::image::{StaticImage, encode_static_script};
    let mut compiler = Runtime::new(oxide_core::RuntimeOptions::default()).unwrap();
    let source = compile_script_for_runtime(&mut compiler, PRIVATE, "static.js").unwrap();
    let data = encode_static_script(&compiler, source).unwrap();
    let image = StaticImage {
        metadata: data.metadata.leak(),
        instructions: data.instructions.leak(),
    };
    let original = image.instructions.to_vec();
    for mode in [LocalRcMode::Release, LocalRcMode::Off] {
        let mut rt = Runtime::with_config(RuntimeConfig::low_memory()).unwrap();
        let script = rt.load_static_image(image).unwrap();
        check_one(&mut rt, script, mode);
        assert_eq!(image.instructions, original);
    }
    #[cfg(not(feature = "register-stress"))]
    {
        let mut forged = original;
        let drop = forged
            .iter_mut()
            .find(|i| i.op == oxide_core::Opcode::DropLocal)
            .unwrap();
        drop.a = 0; // this is a valid register but does not own the fresh object.
        let bad = StaticImage {
            metadata: image.metadata,
            instructions: forged.leak(),
        };
        assert!(bad.decode().is_err());
    }
}

#[test]
fn a_real_record_and_its_slots_return_before_collection() {
    let run = |mode| {
        let mut rt = Runtime::with_config(RuntimeConfig::low_memory()).unwrap();
        let script = compile_script_for_runtime(&mut rt, PRIVATE, "local.js").unwrap();
        rt.heap_mut().set_gc_manual(true);
        rt.set_local_rc_mode(mode);
        assert_eq!(rt.run_script(script).unwrap(), Value::TRUE);
        let report = rt.memory_report();
        rt.run_gc();
        rt.heap_mut().verify();
        (report.objects.live, report.values.used_slots)
    };
    let (objects, slots) = run(LocalRcMode::Shadow);
    let (after, left) = run(LocalRcMode::Release);
    let retired = usize::from(!cfg!(feature = "register-stress"));
    assert_eq!(objects, after + retired);
    assert_eq!(slots, left + retired);
}

#[test]
fn publication_identity_and_throwing_expressions_keep_ordinary_semantics() {
    let js = br#"
        function array(){let s={}; return [s,s={}];}
        function capture(){let a={};return ()=>a;}
        function weak(){let a={};let w=new WeakMap([[a,1]]);let b=a;a={};return !w.has(a)&&w.has(b);}
        let count=0, seen;
        function read(){let a={get m(){seen=this;++count;throw 42}};
            try {a.m()}catch(e){return seen===a&&e===42&&count===1}}
        const pair=array(), get=capture();
        pair[0]!==pair[1] && get()===get() && weak() && read()
    "#;
    let mut rt = Runtime::with_config(RuntimeConfig::low_memory()).unwrap();
    rt.set_local_rc_mode(LocalRcMode::Release);
    let script = compile_script_for_runtime(&mut rt, js, "reject.js").unwrap();
    assert_eq!(rt.run_script(script).unwrap(), Value::TRUE);
    assert_eq!(rt.local_rc_stats(), LocalRcStats::default());
}

#[test]
fn failing_initialization_check_resumes_at_the_fault_and_allows_reentry() {
    let source = b"function fail(){let a={};let r=a===later;a=null;let later=1;return r} fail()";
    let mut traces = Vec::new();
    for mode in [LocalRcMode::Off, LocalRcMode::Shadow, LocalRcMode::Release] {
        let mut rt = Runtime::with_config(RuntimeConfig::low_memory()).unwrap();
        rt.set_local_rc_mode(mode);
        let script = compile_script_for_runtime(&mut rt, source, "fault.js").unwrap();
        let error = rt.run_script(script).unwrap_err();
        let summary = rt.thrown_summary(error.0).unwrap();
        assert_eq!(summary.name.as_deref(), Some("ReferenceError"));
        traces.push(summary);
        let attempts = u64::from(mode != LocalRcMode::Off && !cfg!(feature = "register-stress"));
        assert_eq!(rt.local_rc_stats().drops, 0);
        assert_eq!(rt.local_rc_stats().retired, 0);
        rt.run_gc();
        let good = compile_script_for_runtime(&mut rt, PRIVATE, "again.js").unwrap();
        assert_eq!(rt.run_script(good).unwrap(), Value::TRUE);
        assert_eq!(rt.local_rc_stats().drops, attempts);
    }
    assert!(traces.windows(2).all(|pair| pair[0] == pair[1]));
}

#[test]
fn surrounding_loop_still_polls_and_can_restart_after_an_interrupt() {
    struct Once(bool);
    impl oxide_core::host::Host for Once {
        fn interrupt(&mut self) -> bool {
            std::mem::take(&mut self.0)
        }
    }
    let mut rt = Runtime::with_config(RuntimeConfig::low_memory()).unwrap();
    rt.set_local_rc_mode(LocalRcMode::Release);
    let source = b"function tick(){let x={n:7};return x.n===7} for(let i=0;i<2000;i++) tick()";
    let script = compile_script_for_runtime(&mut rt, source, "loop.js").unwrap();
    rt.set_host(Box::new(Once(true)));
    let thrown = rt.run_script(script).unwrap_err();
    assert_eq!(rt.display(thrown.0).unwrap(), "InternalError: interrupted");
    // At this layer the host acknowledges the completed unwind explicitly.
    rt.native_cx().clear_interrupted();
    let stats = rt.local_rc_stats();
    assert_eq!(stats.drops, stats.retired);
    if !cfg!(feature = "register-stress") {
        assert!((1..2000).contains(&stats.retired));
    }
    rt.run_gc();
    rt.heap_mut().verify();
    let again = compile_script_for_runtime(&mut rt, PRIVATE, "again.js").unwrap();
    assert_eq!(rt.run_script(again).unwrap(), Value::TRUE);
    assert_eq!(
        rt.local_rc_stats().retired,
        stats.retired + u64::from(!cfg!(feature = "register-stress"))
    );
}

#[test]
fn an_inserted_clear_does_not_move_the_following_fault_to_a_different_line() {
    let source = b"function f(){\nlet a={n:7};\nlet t=a.n===7;\nlet b={};\nlet q=b===later;\nb=null;\nlet later=1;\nreturn q;\n}\nf()";
    for mode in [LocalRcMode::Off, LocalRcMode::Shadow, LocalRcMode::Release] {
        let mut rt = Runtime::with_config(RuntimeConfig::low_memory()).unwrap();
        rt.set_local_rc_mode(mode);
        let script = compile_script_for_runtime(&mut rt, source, "line.js").unwrap();
        let thrown = rt.run_script(script).unwrap_err();
        let summary = rt.thrown_summary(thrown.0).unwrap();
        assert_eq!(summary.name.as_deref(), Some("ReferenceError"));
        assert!(
            summary
                .stack
                .as_deref()
                .is_some_and(|stack| stack.contains("line.js:5:")),
            "{summary:?}"
        );
        if mode != LocalRcMode::Off && !cfg!(feature = "register-stress") {
            let stats = rt.local_rc_stats();
            assert_eq!(stats.drops, 1);
        }
    }
}

#[test]
fn field_values_survive_retirement_and_inherited_getters_run_once() {
    let source = br#"
        let observed, calls=0;
        Object.defineProperty(Object.prototype,"miss",{
          get(){observed=this; calls++; return 9}
        });
        function missing(){let a={n:7};return a.miss}
        function own(value){let a={miss:value};return a.miss}
        let value={ok:true}, first=own(value);
        missing()===9 && calls===1 && observed.n===7 &&
          first===value && first.ok && own(observed)===observed
    "#;
    for mode in [LocalRcMode::Off, LocalRcMode::Shadow, LocalRcMode::Release] {
        let mut rt = Runtime::with_config(RuntimeConfig::low_memory()).unwrap();
        let f = compile_script_for_runtime(&mut rt, source, "fields.js").unwrap();
        rt.set_local_rc_mode(mode);
        assert_eq!(rt.run_script(f).unwrap(), Value::TRUE);
        let n = if mode == LocalRcMode::Off || cfg!(feature = "register-stress") {
            0
        } else {
            2
        };
        assert_eq!(rt.local_rc_stats().drops, n);
        rt.run_gc();
        rt.heap_mut().verify();
    }
}

#[test]
fn last_uses_include_saved_operands_other_regions_and_returned_aliases() {
    for (body, answer, drops) in [
        (
            "let a={};let b=a;let t=a===b;b=null;a=null;return t",
            true,
            1,
        ),
        ("let a={};let b=a;return a===b", true, 1),
        ("let a={};let b=a;return b!==b", false, 1),
        ("let a={};let b=a;let t=a===b;a=null;return b===a", false, 1),
        // StrictEq overwrites its final input. There is no earlier safe drop.
        ("let a={};return a===(a=null)", false, 0),
        ("let a={};let b={};return a===b", false, 1),
        (
            "let a={};let t=a===a;let b={};let q=b!==b;return t",
            true,
            2,
        ),
    ] {
        let js = format!("function f(){{{body}}} f()");
        for mode in [LocalRcMode::Off, LocalRcMode::Shadow, LocalRcMode::Release] {
            let mut rt = Runtime::with_config(RuntimeConfig::low_memory()).unwrap();
            let f = compile_script_for_runtime(&mut rt, js.as_bytes(), "aliases.js").unwrap();
            rt.set_local_rc_mode(mode);
            assert_eq!(rt.run_script(f).unwrap(), Value::bool(answer), "{body}");
            let n = if mode == LocalRcMode::Off || cfg!(feature = "register-stress") {
                0
            } else {
                drops
            };
            assert_eq!(rt.local_rc_stats().drops, n, "{body}");
            assert_eq!(
                rt.local_rc_stats().retired,
                n * u64::from(mode == LocalRcMode::Release)
            );
            rt.run_gc();
            rt.heap_mut().verify();
        }
    }
}

#[test]
fn p1_p2_move_borrow_live_overwrite_and_same_slot_semantics() {
    for (body, answer, drops) in [
        // P1 genuine 1 -> 2 -> 1 -> 0 with suffix work after last read.
        (
            "let a={};let b=a;let t1=a===b;a=null;let t2=b===a;let t3=t1===t2;return t3",
            Value::FALSE,
            1,
        ),
        // Live overwrite `b = null` must remain intact so `b === a` sees `null === null`.
        (
            "let a={};let b=a;let t1=a===b;a=null;let t2=b===a;b=null;return b===a",
            Value::TRUE,
            1,
        ),
        // Live overwrite on sole owner: `a = null; return a === null`.
        (
            "let a={};let t=a===null;a=null;return a===null",
            Value::TRUE,
            1,
        ),
        // Move blocked because DefineField reads `b`; Borrow still eliminates `b = a`.
        ("let b=7;let a={n:b};b=a;return b.n", Value::int32(7), 1),
        // Move chains and single-field move.
        ("let a={};let b=a;let c=b;return c===null", Value::FALSE, 1),
        ("let a={n:7};let b=a;return b.n===7", Value::TRUE, 1),
        // Borrow keeps `a = b.n` off same-slot GetField and still retires the object.
        ("let a={n:7};let b=a;a=b.n;return a", Value::int32(7), 1),
        // Read-write same-slot on sole owner: never drop before or corrupt result.
        ("let a={};a=(a===null);return a", Value::FALSE, 0),
        // `a = a.n` falls back to the unrewritten temp owner and retires it after
        // `GetField l0, l0, .n` without corrupting the read.
        ("let a={n:7};a=a.n;return a", Value::int32(7), 1),
        // Register reuse: first `b=a` borrowed, second `b=a` survives `a=null`.
        (
            "let a={};let b=a;let t1=a===b;b=a;a=null;let t2=b===a;return t1===t2",
            Value::FALSE,
            1,
        ),
        (
            "let a={};let b=a;let t1=a===b;b=null;b=a;let t2=a===b;return t1===t2",
            Value::TRUE,
            1,
        ),
        // Chained copy with borrow source clobbered before last read of `c`.
        (
            "let a={};let b=a;let c=b;a=null;return c===a",
            Value::FALSE,
            1,
        ),
        (
            "let a={};let b=a;let c=b;let t1=a===b;a=null;return t1===(c===a)",
            Value::FALSE,
            1,
        ),
        // Across two allocations: O1 survives in `b` while O2 moves into `a` and retires.
        (
            "let a={};let b=a;let c={};a=c;return b===a",
            Value::FALSE,
            1,
        ),
        // Across two allocations reusing `a`: both objects borrow & retire cleanly.
        (
            "let a={};let b=a;let t=a===b;a={};let c=a;let u=a===c;return t===u",
            Value::TRUE,
            2,
        ),
    ] {
        let js = format!("function f(){{{body}}} f()");
        for mode in [LocalRcMode::Off, LocalRcMode::Shadow, LocalRcMode::Release] {
            let mut rt = Runtime::with_config(RuntimeConfig::low_memory()).unwrap();
            let f = compile_script_for_runtime(&mut rt, js.as_bytes(), "p1p2.js").unwrap();
            rt.set_local_rc_mode(mode);
            assert_eq!(rt.run_script(f).unwrap(), answer, "{body} ({mode:?})");
            let n = if mode == LocalRcMode::Off || cfg!(feature = "register-stress") {
                0
            } else {
                drops
            };
            assert_eq!(rt.local_rc_stats().drops, n, "{body} ({mode:?})");
            assert_eq!(
                rt.local_rc_stats().retired,
                n * u64::from(mode == LocalRcMode::Release),
                "{body} ({mode:?})"
            );
            rt.run_gc();
            rt.heap_mut().verify();
        }
    }
}

#[test]
fn p1_1_2_1_0_retires_heap_record_before_gc() {
    const JS: &[u8] =
        b"function f(){let a={};let b=a;let t1=a===b;a=null;let t2=b===a;let t3=t1===t2;return t3} f()";
    let run = |mode| {
        let mut rt = Runtime::with_config(RuntimeConfig::low_memory()).unwrap();
        let script = compile_script_for_runtime(&mut rt, JS, "p1.js").unwrap();
        rt.heap_mut().set_gc_manual(true);
        rt.set_local_rc_mode(mode);
        assert_eq!(rt.run_script(script).unwrap(), Value::FALSE);
        let live = rt.memory_report().objects.live;
        let stats = rt.local_rc_stats();
        rt.run_gc();
        rt.heap_mut().verify();
        (live, stats)
    };
    let (shadow_live, shadow_stats) = run(LocalRcMode::Shadow);
    let (release_live, release_stats) = run(LocalRcMode::Release);
    let retired = usize::from(!cfg!(feature = "register-stress"));
    assert_eq!(shadow_live, release_live + retired);
    assert_eq!(shadow_stats.drops, retired as u64);
    assert_eq!(shadow_stats.retired, 0);
    assert_eq!(release_stats.drops, retired as u64);
    assert_eq!(release_stats.retired, retired as u64);
}

#[test]
fn dead_result_of_throwing_tdz_check_still_throws_at_original_line() {
    let source = b"function f(){\nlet a={};\nlet b=a;\nlet dead=b===later;\nlet later=1;\nreturn 42;\n}\nf()";
    for mode in [LocalRcMode::Off, LocalRcMode::Shadow, LocalRcMode::Release] {
        let mut rt = Runtime::with_config(RuntimeConfig::low_memory()).unwrap();
        rt.set_local_rc_mode(mode);
        let script = compile_script_for_runtime(&mut rt, source, "tdz.js").unwrap();
        let thrown = rt.run_script(script).unwrap_err();
        let summary = rt.thrown_summary(thrown.0).unwrap();
        assert_eq!(summary.name.as_deref(), Some("ReferenceError"));
        assert!(
            summary
                .stack
                .as_deref()
                .is_some_and(|s| s.contains("tdz.js:4:")),
            "{summary:?}"
        );
        assert_eq!(rt.local_rc_stats(), LocalRcStats::default());
        rt.run_gc();
        rt.heap_mut().verify();
    }
}

#[test]
fn p3_multi_field_literals_and_own_property_reads_writes_retire_cold_and_warm() {
    for (body, answer, drops) in [
        // Plain multi-field NewObjectLit with LoadConst string/float values.
        (
            "let a={x:1,y:\"hi\",z:3.5};a.x=2;let t=a.x===2;let u=a.y===\"hi\";return t===u",
            Value::TRUE,
            1,
        ),
        // P1 1 -> 2 -> 1 -> 0 with own SetField and GetField on surviving alias.
        (
            "let a={x:1,y:2};let b=a;a.x=9;a=null;b.y=9;return b.x===b.y",
            Value::TRUE,
            1,
        ),
        // Borrow + SetField redirect.
        (
            "let a={x:1,y:2};let b=a;b.x=2;return a.x===b.y",
            Value::TRUE,
            1,
        ),
        // Field-to-field copy and same-slot `a = a.x` rollback safety.
        ("let a={x:1,y:7};a.x=a.y;return a.x", Value::int32(7), 1),
        ("let a={x:7,y:8};a=a.x;return a", Value::int32(7), 1),
        // Duplicate key literal (NewObject + multi-DefineField).
        (
            "let a={x:1,x:7,y:7};a.x=8;return a.x===a.y",
            Value::FALSE,
            1,
        ),
        // >16 distinct keys reading a tracked field (first 16) retires cleanly.
        (
            "let a={f0:10,f1:1,f2:2,f3:3,f4:4,f5:5,f6:6,f7:7,f8:8,f9:9,f10:10,f11:11,f12:12,f13:13,f14:14,f15:15,f16:16};a.f0=10;return a.f0===a.f10",
            Value::TRUE,
            1,
        ),
        // >16 distinct keys reading the 17th untracked field falls back to GC.
        (
            "let a={f0:0,f1:1,f2:2,f3:3,f4:4,f5:5,f6:6,f7:7,f8:8,f9:9,f10:10,f11:11,f12:12,f13:13,f14:14,f15:15,f16:16};return a.f16",
            Value::int32(16),
            0,
        ),
        // Two sequential multi-field objects where the second escapes: PC remap.
        (
            "let a={x:1,y:2};let t=a.x===1;let b={u:t,v:2};return b.v",
            Value::int32(2),
            2,
        ),
    ] {
        // Call twice so NewObjectLit runs both cold (IC miss) and warm (IC hit).
        let js = format!("function f(){{{body}}} f(); f()");
        for mode in [LocalRcMode::Off, LocalRcMode::Shadow, LocalRcMode::Release] {
            let mut rt = Runtime::with_config(RuntimeConfig::low_memory()).unwrap();
            let script = compile_script_for_runtime(&mut rt, js.as_bytes(), "p3.js").unwrap();
            rt.set_local_rc_mode(mode);
            assert_eq!(rt.run_script(script).unwrap(), answer, "{body} ({mode:?})");
            let expected = if mode == LocalRcMode::Off || cfg!(feature = "register-stress") {
                0
            } else {
                drops * 2
            };
            assert_eq!(rt.local_rc_stats().drops, expected, "{body} ({mode:?})");
            assert_eq!(
                rt.local_rc_stats().retired,
                expected * u64::from(mode == LocalRcMode::Release),
                "{body} ({mode:?})"
            );
            rt.run_gc();
            rt.heap_mut().verify();
        }
    }
}

#[test]
fn p3_multi_field_record_and_all_slots_return_before_gc() {
    const JS: &[u8] = b"function f(x,y,z){let a={x:x,y:y,z:z};a.x=z;return a.x===a.z} f(1,2,3)";
    let run = |mode| {
        let mut rt = Runtime::with_config(RuntimeConfig::low_memory()).unwrap();
        let script = compile_script_for_runtime(&mut rt, JS, "p3-mem.js").unwrap();
        rt.heap_mut().set_gc_manual(true);
        rt.set_local_rc_mode(mode);
        assert_eq!(rt.run_script(script).unwrap(), Value::TRUE);
        let report = rt.memory_report();
        rt.run_gc();
        rt.heap_mut().verify();
        (report.objects.live, report.values.used_slots)
    };
    let (shadow_objs, shadow_slots) = run(LocalRcMode::Shadow);
    let (release_objs, release_slots) = run(LocalRcMode::Release);
    if !cfg!(feature = "register-stress") {
        // One 3-field NewObjectLit retires 1 ordinary object and its 4-slot power-of-two range.
        assert_eq!(shadow_objs, release_objs + 1);
        assert_eq!(shadow_slots, release_slots + 4);
    }
}

#[test]
fn p3_prototype_poisoning_and_escape_counterexamples_stay_sound() {
    let source = br#"
        let leaked_set = null, leaked_get = null, shadow_calls = 0;
        Object.defineProperty(Object.prototype, "trapSet", {
            set(v) { leaked_set = this; }
        });
        Object.defineProperty(Object.prototype, "trapGet", {
            get() { leaked_get = this; return 11; }
        });
        Object.defineProperty(Object.prototype, "shadowed", {
            get() { shadow_calls++; return 999; },
            set(v) { shadow_calls++; }
        });
        const roDesc = { value: 55, writable: false };
        Object.defineProperty(Object.prototype, "ro", roDesc);

        // Positive: own data property shadows both getter and setter on Object.prototype.
        function own_shadows(v) {
            let a = { shadowed: 1, y: 2 };
            a.shadowed = v;
            return a.shadowed === v;
        }
        // Negative: SetField on missing property triggers Object.prototype setter and leaks `this`.
        function miss_set() {
            let a = { x: 1, y: 2 };
            a.trapSet = 9;
            return a.x;
        }
        // Negative: GetField on missing property triggers Object.prototype getter and leaks `this`.
        function miss_get() {
            let a = { x: 3, y: 4 };
            return a.trapGet;
        }
        // Negative: sloppy SetField on inherited read-only property does not create own property.
        function miss_ro() {
            let a = { x: 1, y: 2 };
            a.ro = 77;
            return a.ro;
        }
        // Negative: self-store, alias self-store, heap escape, __proto__, index key, delete.
        function self_store() { let a = { x: 1, y: 2 }; a.x = a; return a.x.y; }
        function alias_self() { let a = { x: 1, y: 2 }; let b = a; a.x = b; return b.x.y; }
        let box = {};
        function escape_out(out) { let a = { x: 6, y: 7 }; out.saved = a; return a.x; }
        function proto_set(p) { let a = { x: 1, y: 2 }; a.__proto__ = p; return a.k; }
        function idx_lit() { let a = { 0: 8, x: 9 }; return a.x; }
        function del_prop() { let a = { x: 1, y: 2 }; delete a.x; return a.x === undefined; }

        let ok1 = own_shadows(42) && own_shadows(43) && shadow_calls === 0;
        let ok2 = miss_set() === 1 && leaked_set !== null && leaked_set.y === 2;
        let ok3 = miss_get() === 11 && leaked_get !== null && leaked_get.y === 4;
        let ok4 = miss_ro() === 55;
        let ok5 = self_store() === 2 && alias_self() === 2;
        let ok6 = escape_out(box) === 6 && box.saved.y === 7;
        let ok7 = proto_set({ k: 88 }) === 88 && idx_lit() === 9 && del_prop();
        ok1 && ok2 && ok3 && ok4 && ok5 && ok6 && ok7
    "#;
    for mode in [LocalRcMode::Off, LocalRcMode::Shadow, LocalRcMode::Release] {
        let mut rt = Runtime::with_config(RuntimeConfig::low_memory()).unwrap();
        let script = compile_script_for_runtime(&mut rt, source, "p3-proto.js").unwrap();
        rt.set_local_rc_mode(mode);
        assert_eq!(rt.run_script(script).unwrap(), Value::TRUE, "{mode:?}");
        // Only the two calls to `own_shadows` should drop/retire!
        let expected = if mode == LocalRcMode::Off || cfg!(feature = "register-stress") {
            0
        } else {
            2
        };
        assert_eq!(rt.local_rc_stats().drops, expected, "{mode:?}");
        assert_eq!(
            rt.local_rc_stats().retired,
            expected * u64::from(mode == LocalRcMode::Release),
            "{mode:?}"
        );
        rt.run_gc();
        rt.heap_mut().verify();
    }
}

#[test]
fn p3_non_owner_getters_reentry_param_overwrite_and_throws_stay_sound() {
    // 1. Non-owner GetField / SetField during NewObjectLit + re-entrancy + param clobber.
    let source = br#"
        let depth = 0, out = {};
        function f(p, sink) {
            let a = { x: p.x, y: p.y };
            a.x = a.y;
            sink.v = a.x;
            return a.y;
        }
        function clobber(p) {
            p = { x: p.x, y: p.y };
            return p.x === p.y;
        }
        let reentrant = {
            get x() {
                if (depth === 0) {
                    depth = 1;
                    f({ x: 10, y: 20 }, out);
                }
                return 3;
            },
            get y() {
                return 5;
            }
        };
        let r1 = f(reentrant, out);
        let r2 = f({ x: 7, y: 8 }, out);
        let r3 = clobber({ x: 9, y: 9 }) && !clobber({ x: 1, y: 2 });
        r1 === 5 && r2 === 8 && out.v === 8 && r3
    "#;
    for mode in [LocalRcMode::Off, LocalRcMode::Shadow, LocalRcMode::Release] {
        let mut rt = Runtime::with_config(RuntimeConfig::low_memory()).unwrap();
        let script = compile_script_for_runtime(&mut rt, source, "p3-reentry.js").unwrap();
        rt.set_local_rc_mode(mode);
        assert_eq!(rt.run_script(script).unwrap(), Value::TRUE, "{mode:?}");
        // 3 calls to f (outer + inner + warm) + 2 calls to clobber = 5 drops.
        let expected = if mode == LocalRcMode::Off || cfg!(feature = "register-stress") {
            0
        } else {
            5
        };
        assert_eq!(rt.local_rc_stats().drops, expected, "{mode:?}");
        assert_eq!(
            rt.local_rc_stats().retired,
            expected * u64::from(mode == LocalRcMode::Release),
            "{mode:?}"
        );
        rt.run_gc();
        rt.heap_mut().verify();
    }

    // 2. Throwing getter mid-NewObjectLit (after warm IC fill) unwinds cleanly
    //    without dropping and preserves the exact fault line.
    let throw_src = b"function f(p){\nlet a={x:p.x,\ny:p.y};\nreturn a.x===a.y;\n}\nf({x:1,y:1});\nf({x:1,get y(){throw new TypeError('boom')}})";
    for mode in [LocalRcMode::Off, LocalRcMode::Shadow, LocalRcMode::Release] {
        let mut rt = Runtime::with_config(RuntimeConfig::low_memory()).unwrap();
        let script = compile_script_for_runtime(&mut rt, throw_src, "p3-throw.js").unwrap();
        rt.set_local_rc_mode(mode);
        let thrown = rt.run_script(script).unwrap_err();
        let summary = rt.thrown_summary(thrown.0).unwrap();
        assert_eq!(summary.name.as_deref(), Some("TypeError"));
        assert!(
            summary
                .stack
                .as_deref()
                .is_some_and(|s| s.contains("p3-throw.js:3:")),
            "{summary:?}"
        );
        // Only the first (successful) call drops; the throwing second call does not.
        let expected = u64::from(mode != LocalRcMode::Off && !cfg!(feature = "register-stress"));
        assert_eq!(rt.local_rc_stats().drops, expected, "{mode:?}");
        assert_eq!(
            rt.local_rc_stats().retired,
            expected * u64::from(mode == LocalRcMode::Release),
            "{mode:?}"
        );
        rt.run_gc();
        rt.heap_mut().verify();
    }
}

#[test]
fn p3_reentry_arguments_captures_and_move_retarget_soundness() {
    // 1. Negative: sloppy mapped `arguments` and inner closures capturing a
    //    local or parameter must all stay on GC (0 drops).
    let neg_src = br#"
        function mapped_arg(p) {
            let a = { x: 1, y: 2 };
            p = a;
            return arguments[0].x;
        }
        function mapped_arg_getter(p) {
            let a = { x: p.x, y: p.y };
            return arguments.length + a.x;
        }
        function cap_local() {
            let a = { x: 3, y: 4 };
            let g = () => a;
            return g().y;
        }
        function cap_param(p) {
            let g = () => p;
            let a = { x: 5, y: 6 };
            p = a;
            return g().x;
        }
        let ok1 = mapped_arg(0) === 1;
        let ok2 = mapped_arg_getter({ x: 7, y: 8 }) === 8;
        let ok3 = cap_local() === 4 && cap_param(0) === 5;
        ok1 && ok2 && ok3
    "#;
    for mode in [LocalRcMode::Off, LocalRcMode::Shadow, LocalRcMode::Release] {
        let mut rt = Runtime::with_config(RuntimeConfig::low_memory()).unwrap();
        let script = compile_script_for_runtime(&mut rt, neg_src, "p3-neg-reentry.js").unwrap();
        rt.set_local_rc_mode(mode);
        assert_eq!(rt.run_script(script).unwrap(), Value::TRUE, "{mode:?}");
        assert_eq!(rt.local_rc_stats(), LocalRcStats::default(), "{mode:?}");
        rt.run_gc();
        rt.heap_mut().verify();
    }

    // 2. Positive: Move retargets `p = { x: q.x, y: q.y }` into `p0` before
    //    external getters on `q` run. Even when `p` and `q` receive the same
    //    object and the getter inspects `f.arguments` / `f.caller` and re-enters
    //    `f`, the private object in `p0` is never observable and retires cleanly
    //    both cold and warm.
    let pos_src = br#"
        let saw_args = "unset", saw_caller = "unset", nested = 0;
        function f(p, q) {
            p = { x: q.x, y: q.y };
            return p.x === p.y;
        }
        let obj = {
            get x() {
                saw_args = f.arguments;
                saw_caller = f.caller;
                if (nested === 0) {
                    nested = 1;
                    const a1 = { x: 1, y: 2 };
                    const a2 = { x: 4, y: 4 };
                    f(a1, a2);
                }
                return 9;
            },
            get y() { return 9; }
        };
        let r1 = f(obj, obj);
        let r2 = f(obj, obj);
        r1 && r2 && saw_args === undefined && saw_caller === undefined
    "#;
    for mode in [LocalRcMode::Off, LocalRcMode::Shadow, LocalRcMode::Release] {
        let mut rt = Runtime::with_config(RuntimeConfig::low_memory()).unwrap();
        let script = compile_script_for_runtime(&mut rt, pos_src, "p3-move-reentry.js").unwrap();
        rt.set_local_rc_mode(mode);
        assert_eq!(rt.run_script(script).unwrap(), Value::TRUE, "{mode:?}");
        // 2 outer calls + 1 recursive inner call = 3 drops.
        let expected = if mode == LocalRcMode::Off || cfg!(feature = "register-stress") {
            0
        } else {
            3
        };
        assert_eq!(rt.local_rc_stats().drops, expected, "{mode:?}");
        assert_eq!(
            rt.local_rc_stats().retired,
            expected * u64::from(mode == LocalRcMode::Release),
            "{mode:?}"
        );
        rt.run_gc();
        rt.heap_mut().verify();
    }
}

#[test]
fn p4_branches_shared_tails_critical_edges_and_one_side_escape() {
    let source = br#"
        // 1. Shared tail block (both arms mutate own fields, join & single drop).
        function shared_tail(c) {
            let a = { x: 1, y: 2 };
            if (c) { a.x = 2; } else { a.y = 1; }
            return a.x === a.y;
        }
        // 2. Dead-alias alignment at join (`b` dead at tail, cleared on then-edge).
        function join_dead_alias(c) {
            let a = { x: 7, y: 7 };
            let t = 7;
            if (c) { let b = a; t = b.x; }
            return a.y === t;
        }
        // 3. Critical edge kind 2 (jump edge into shared Return).
        function crit_jump(c) {
            let a = { x: 9, y: 2 };
            let res = 0;
            if (c) { res = a.x; }
            return res;
        }
        // 4. Critical edge kind 1 (outer jump before alloc shares tail with inner branch).
        function crit_fallthrough(c1, c2) {
            let res = 5;
            if (c1) {
                let a = { x: 8, y: 2 };
                if (c2) { return a.x; }
            }
            return res;
        }
        // 4b. Fallthrough critical edge directly into shared tail (`then` falls through,
        //     `else` returns `a.x`, outer `!c1` jumps to shared tail skipping fallthrough drop).
        function crit_ft_direct(c1, c2) {
            let res = 5;
            if (c1) {
                let a = { x: 8, y: 2 };
                if (c2) { res = 1; } else { return a.x; }
            }
            return res;
        }
        // 5. One-side escape: `c=true` returns object (0 drops), `c=false` retires (1 drop).
        function one_side_ret(c) {
            let a = { x: 11, y: 12 };
            if (c) { a.x = 99; return a; }
            return a.y;
        }
        // 6. One-side heap escape: `c=true` stores into `out`, `c=false` retires.
        let sink = {};
        function one_side_heap(c, out) {
            let a = { x: 3, y: 4 };
            if (c) { out.saved = a; return a.x; }
            return a.y;
        }
        // 7. Branch condition reads owner (`a === null`) + non-owner compare (`x < 5`).
        function cond_reads(x) {
            let a = { x: x, y: 2 };
            if (a === null) return 0;
            if (x < 5) a.x = 2;
            return a.x === a.y;
        }

        let r1 = shared_tail(true) && shared_tail(false);                  // +2 drops
        let r2 = join_dead_alias(true) && join_dead_alias(false);          // +2 drops
        let r3 = crit_jump(true) === 9 && crit_jump(false) === 0;          // +2 drops
        let r4 = crit_fallthrough(false, false) === 5
              && crit_fallthrough(true, true) === 8
              && crit_fallthrough(true, false) === 5;                      // +2 drops
        let r4b = crit_ft_direct(false, false) === 5
               && crit_ft_direct(true, true) === 1
               && crit_ft_direct(true, false) === 8;                       // +2 drops
        let esc = one_side_ret(true);                                      // +0 drops
        let r5 = esc.x === 99 && esc.y === 12 && one_side_ret(false) === 12; // +1 drop
        let r6 = one_side_heap(true, sink) === 3
              && sink.saved.y === 4
              && one_side_heap(false, sink) === 4;                         // +1 drop
        let r7 = cond_reads(1) && !cond_reads(9);                          // +2 drops
        r1 && r2 && r3 && r4 && r4b && r5 && r6 && r7
    "#;
    for mode in [LocalRcMode::Off, LocalRcMode::Shadow, LocalRcMode::Release] {
        let mut rt = Runtime::with_config(RuntimeConfig::low_memory()).unwrap();
        let script = compile_script_for_runtime(&mut rt, source, "p4-cfg.js").unwrap();
        rt.set_local_rc_mode(mode);
        assert_eq!(rt.run_script(script).unwrap(), Value::TRUE, "{mode:?}");
        let expected = if mode == LocalRcMode::Off || cfg!(feature = "register-stress") {
            0
        } else {
            14
        };
        assert_eq!(rt.local_rc_stats().drops, expected, "{mode:?}");
        assert_eq!(
            rt.local_rc_stats().retired,
            expected * u64::from(mode == LocalRcMode::Release),
            "{mode:?}"
        );
        rt.run_gc();
        rt.heap_mut().verify();
    }
}

#[test]
fn p4_counterexamples_live_alias_coercion_and_loops_stay_on_gc() {
    let source = br#"
        let leaked = null;
        Object.prototype.valueOf = function () { leaked = this; return 1; };

        // 1. Live alias mismatch at join (`b` is live at `b === a`).
        function live_alias_join(c) {
            let a = { x: 1, y: 2 };
            let b = null;
            if (c) { b = a; }
            return b === a;
        }
        // 2. Conditional allocation merged with parameter (must not drop `p`).
        function cond_alloc(c, p) {
            let a = p;
            if (c) { a = { x: 7, y: 8 }; }
            return a.x;
        }
        // 3. Coercing compare-jump on owner (`a == 1` invokes valueOf leaking `this`).
        function coercing_branch() {
            let a = { x: 5, y: 6 };
            if (a == 1) return a.x;
            return 0;
        }
        // 4. Loop (backward jump) stays on GC in P4.
        function with_loop(n) {
            let a = { x: 4, y: 5 };
            let i = n;
            while (i > 0) { i = i - 1; }
            return a.x;
        }

        let p = { x: 3 };
        let ok1 = live_alias_join(true) && !live_alias_join(false);
        let ok2 = cond_alloc(true, p) === 7 && cond_alloc(false, p) === 3;
        let ok3 = coercing_branch() === 5 && leaked !== null && leaked.y === 6;
        let ok4 = with_loop(3) === 4;
        ok1 && ok2 && ok3 && ok4
    "#;
    for mode in [LocalRcMode::Off, LocalRcMode::Shadow, LocalRcMode::Release] {
        let mut rt = Runtime::with_config(RuntimeConfig::low_memory()).unwrap();
        let script = compile_script_for_runtime(&mut rt, source, "p4-neg.js").unwrap();
        rt.set_local_rc_mode(mode);
        assert_eq!(rt.run_script(script).unwrap(), Value::TRUE, "{mode:?}");
        assert_eq!(rt.local_rc_stats(), LocalRcStats::default(), "{mode:?}");
        rt.run_gc();
        rt.heap_mut().verify();
    }
}
