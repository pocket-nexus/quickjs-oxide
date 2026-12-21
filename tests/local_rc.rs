//! End-to-end tests of the real source compiler and both image paths.
#![cfg(feature = "local-rc-stats")]

use oxide_core::{LocalRcMode, LocalRcStats, Runtime, RuntimeConfig, Value};
use quickjs_oxide::engine::api::image::{
    DebugInfoMode, compile_script_for_runtime, compile_script_image_with_debug,
};

const SHARING: &[u8] = b"function f(){let a={};let b=a;let t=a===b;b=null;a=null;return t} f()";

fn check_one(rt: &mut Runtime, script: oxide_core::ObjectId, mode: LocalRcMode) {
    rt.set_local_rc_mode(mode);
    assert_eq!(rt.run_script(script).unwrap(), Value::TRUE);
    let stats = rt.local_rc_stats();
    if mode == LocalRcMode::Off || cfg!(feature = "register-stress") {
        assert_eq!(stats, LocalRcStats::default());
    } else {
        assert_eq!((stats.started, stats.zeros, stats.abandoned), (1, 1, 0));
        assert_eq!(stats.retired, u64::from(mode == LocalRcMode::Release));
        assert_eq!(stats.releases, stats.retains + 1);
    }
    rt.run_gc();
    rt.heap_mut().verify();
}

#[test]
fn ordinary_and_stripped_images_work_in_all_three_modes() {
    for debug in [DebugInfoMode::Full, DebugInfoMode::StripDebug] {
        let image = compile_script_image_with_debug(SHARING, "interval.js", debug).unwrap();
        for mode in [LocalRcMode::Off, LocalRcMode::Shadow, LocalRcMode::Release] {
            let mut rt = Runtime::with_config(RuntimeConfig::low_memory()).unwrap();
            let script = rt.load_image(&image).unwrap();
            check_one(&mut rt, script, mode);
        }
    }
}

#[cfg(feature = "static-code")]
#[test]
fn borrowed_instructions_keep_their_hint_without_patching() {
    use oxide_core::bytecode::image::{StaticImage, encode_static_script};
    let mut compiler = Runtime::new(oxide_core::RuntimeOptions::default()).unwrap();
    let source = compile_script_for_runtime(&mut compiler, SHARING, "static.js").unwrap();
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
}

#[test]
fn a_real_record_and_its_slots_return_before_collection() {
    let run = |mode| {
        let mut rt = Runtime::with_config(RuntimeConfig::low_memory()).unwrap();
        let script = compile_script_for_runtime(&mut rt, SHARING, "local.js").unwrap();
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
    assert_eq!(slots, left + 4 * retired);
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
        assert_eq!(rt.local_rc_stats().abandoned, attempts);
        assert_eq!(rt.local_rc_stats().retired, 0);
        rt.run_gc();
        let good = compile_script_for_runtime(&mut rt, SHARING, "again.js").unwrap();
        assert_eq!(rt.run_script(good).unwrap(), Value::TRUE);
        assert_eq!(rt.local_rc_stats().zeros, attempts);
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
    let source = b"function tick(){let x={};x=null;return true} for(let i=0;i<2000;i++) tick()";
    let script = compile_script_for_runtime(&mut rt, source, "loop.js").unwrap();
    rt.set_host(Box::new(Once(true)));
    let thrown = rt.run_script(script).unwrap_err();
    assert_eq!(rt.display(thrown.0).unwrap(), "InternalError: interrupted");
    // At this layer the host acknowledges the completed unwind explicitly.
    rt.native_cx().clear_interrupted();
    let stats = rt.local_rc_stats();
    assert_eq!(stats.started, stats.retired);
    if !cfg!(feature = "register-stress") {
        assert!((1..2000).contains(&stats.retired));
    }
    rt.run_gc();
    rt.heap_mut().verify();
    let again = compile_script_for_runtime(&mut rt, SHARING, "again.js").unwrap();
    assert_eq!(rt.run_script(again).unwrap(), Value::TRUE);
    assert_eq!(
        rt.local_rc_stats().retired,
        stats.retired + u64::from(!cfg!(feature = "register-stress"))
    );
}

#[cfg(feature = "local-rc-last-use")]
#[test]
fn last_demand_releases_uncleared_locals_and_elides_duplicate_owners() {
    // Number of independent intervals, number of physical retains.
    for (source, expected, intervals, retains) in [
        ("let a={};let b=a;return a===b", true, 1, 0),
        ("let a={};let b=a;return b!==b", false, 1, 0),
        ("let a={};let b=a;let t=a!==b;return a===b", true, 1, 0),
        (
            "let a={};let b=a;let t=a===b;a=null;return b===a",
            false,
            1,
            1,
        ),
        ("let a={};return a===(a=null)", false, 1, 1),
        ("let a={};let b={};return a===b", false, 1, 0),
        (
            "let a={};let t=a===a;let b={};let q=b!==b;return t",
            true,
            2,
            0,
        ),
    ] {
        let source = format!("function f(){{{source}}} f()");
        let image =
            compile_script_image_with_debug(source.as_bytes(), "last.js", DebugInfoMode::Full)
                .unwrap();
        for mode in [LocalRcMode::Off, LocalRcMode::Shadow, LocalRcMode::Release] {
            let mut rt = Runtime::with_config(RuntimeConfig::low_memory()).unwrap();
            rt.set_local_rc_mode(mode);
            let root = rt.load_image(&image).unwrap();
            assert_eq!(
                rt.run_script(root).unwrap(),
                Value::bool(expected),
                "{source}"
            );
            let stats = rt.local_rc_stats();
            if mode == LocalRcMode::Off || cfg!(feature = "register-stress") {
                assert_eq!(stats, LocalRcStats::default());
            } else {
                assert_eq!(stats.zeros, intervals, "{source} {stats:?}");
                assert_eq!(stats.started, stats.zeros);
                assert_eq!(stats.retains, retains, "{source}");
                assert_eq!(stats.releases, intervals + retains);
                assert_eq!(
                    stats.retired,
                    intervals * u64::from(mode == LocalRcMode::Release)
                );
            }
            rt.run_gc();
            rt.heap_mut().verify();
        }
    }
}

#[cfg(feature = "local-rc-last-use")]
#[test]
fn an_inserted_clear_does_not_move_the_following_fault_to_a_different_line() {
    let source = b"function f(){\nlet a={};\nlet t=a===a;\nlet b={};\nlet q=b===later;\nb=null;\nlet later=1;\nreturn q;\n}\nf()";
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
            assert_eq!((stats.zeros, stats.abandoned), (1, 1));
        }
    }
}
