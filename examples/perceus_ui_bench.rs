//! Standalone host benchmark & Perceus telemetry runner for `packages/perceus-ui`.
//!
//! Usage:
//! ```sh
//! cargo run --release --features perceus-stats --example perceus_ui_bench
//! cargo run --release --features perceus-stats --example perceus_ui_bench -- --tab5-only
//! ```

use oxide_core::bytecode::image::ScriptImage;
use oxide_core::host::{Host as CoreHost, Monotonic};
use oxide_core::{Runtime as CoreRuntime, RuntimeOptions};
use quickjs_oxide::engine::api::core::{EvalOptions, Runtime as ApiRuntime, Value as ApiValue};
use quickjs_oxide::engine::api::image::{DebugInfoMode, compile_script_image_with_ts};
use std::path::PathBuf;
use std::process::Command;
use std::sync::OnceLock;
use std::time::Instant;

fn monotonic_ns() -> u64 {
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    ORIGIN.get_or_init(Instant::now).elapsed().as_nanos() as u64
}

struct BenchClockHost;

impl CoreHost for BenchClockHost {
    fn monotonic(&mut self) -> Monotonic {
        Monotonic::new(monotonic_ns)
    }
}

const EXPECTED_CHECKSUM: i32 = 1681202076;
const FRAMES: u64 = 3000;
const REPEATS: usize = 5;

struct OxcBenchMetrics {
    name: &'static str,
    checksum: i32,
    oxc_bytes: usize,
    load_us: f64,
    median_exec_ms: f64,
    us_per_frame: f64,
    heap_reserved: usize,
    heap_live: usize,
    obj_live: usize,
    obj_cap: usize,
    packed_live: usize,
    packed_cap: usize,
    fn_cap: usize,
    gc_collections: u64,
    gc_freed_bytes: u64,
    gc_pause_ms: f64,
    drop_reg_calls: u64,
    eager_obj_drops: u64,
    eager_pkd_drops: u64,
    reuse_obj_hits: u64,
    reuse_obj_total: u64,
    reuse_spr_hits: u64,
    reuse_spr_total: u64,
    reuse_spr_misses: u64,
    packed_allocs: u64,
    reuse_pkd_hits: u64,
    reuse_pkd_total: u64,
    packed_inflations: u64,
}

fn bundle_with_compiler(entry_rel: &str, strip_types: bool) -> Vec<u8> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let compiler = root.join("packages/perceus-ui/compiler/compile.mjs");
    let entry = root.join(entry_rel);
    let mut cmd = Command::new("node");
    cmd.arg(&compiler).arg(&entry);
    if strip_types {
        cmd.arg("--strip-types");
    }
    let out = cmd.output().expect("failed to invoke `node compile.mjs`");
    if !out.status.success() {
        panic!(
            "compile.mjs failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    out.stdout
}

fn run_oxc_case(
    name: &'static str,
    bundle_bytes: &[u8],
    unit_label: &str,
    typescript: bool,
    low_memory: bool,
) -> OxcBenchMetrics {
    let oxc = compile_script_image_with_ts(
        bundle_bytes,
        unit_label,
        DebugInfoMode::StripDebug,
        typescript,
    )
    .unwrap_or_else(|e| panic!("failed to compile {name}: {e}"));

    let mut exec_samples_ms = Vec::with_capacity(REPEATS);
    let mut load_samples_us = Vec::with_capacity(REPEATS);
    let mut last_metrics = None;

    for _ in 0..REPEATS {
        let opts = if low_memory {
            RuntimeOptions::low_memory()
        } else {
            RuntimeOptions::default()
        };
        let mut rt =
            CoreRuntime::with_host(opts, Box::new(BenchClockHost)).expect("create core runtime");
        rt.heap_mut().gc_mut().record_pauses = true;
        rt.reset_perceus_stats();

        let t0 = Instant::now();
        let img = ScriptImage::decode(&oxc).expect("decode OXBC");
        let exec_unit = img.instantiate(&mut rt).expect("instantiate OXBC");
        let load_us = t0.elapsed().as_secs_f64() * 1e6;

        let t1 = Instant::now();
        let val = rt.run_script(exec_unit).expect("execute OXBC benchmark");
        let exec_ms = t1.elapsed().as_secs_f64() * 1e3;

        let checksum = val
            .as_int32()
            .or_else(|| val.as_f64().map(|n| n as i32))
            .expect("integer checksum completion value");
        assert_eq!(
            checksum, EXPECTED_CHECKSUM,
            "scene checksum mismatch in {name}"
        );

        load_samples_us.push(load_us);
        exec_samples_ms.push(exec_ms);

        let rep = rt.memory_report();
        let ps = rt.perceus_stats();
        last_metrics = Some((checksum, rep, ps));
    }

    exec_samples_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
    load_samples_us.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let median_exec_ms = exec_samples_ms[REPEATS / 2];
    let median_load_us = load_samples_us[REPEATS / 2];
    let (checksum, rep, ps) = last_metrics.unwrap();

    OxcBenchMetrics {
        name,
        checksum,
        oxc_bytes: oxc.len(),
        load_us: median_load_us,
        median_exec_ms,
        us_per_frame: (median_exec_ms * 1000.0) / (FRAMES as f64),
        heap_reserved: rep.reserved_bytes(),
        heap_live: rep.gc.live_bytes,
        obj_live: rep.objects.live,
        obj_cap: rep.objects.capacity,
        packed_live: rep.packed.live,
        packed_cap: rep.packed.capacity,
        fn_cap: rep.functions.capacity,
        gc_collections: rep.gc.collections,
        gc_freed_bytes: rep.gc.freed_bytes,
        gc_pause_ms: rep.gc.total_pause.as_secs_f64() * 1e3,
        drop_reg_calls: ps.drop_reg_calls,
        eager_obj_drops: ps.eager_drops_object,
        eager_pkd_drops: ps.eager_drops_packed,
        reuse_obj_hits: ps.reuse_object_hits,
        reuse_obj_total: ps.reuse_object_hits + ps.reuse_object_misses,
        reuse_spr_hits: ps.reuse_spread_hits,
        reuse_spr_total: ps.reuse_spread_hits + ps.reuse_spread_misses,
        reuse_spr_misses: ps.reuse_spread_misses,
        packed_allocs: ps.packed_allocs,
        reuse_pkd_hits: ps.reuse_packed_hits,
        reuse_pkd_total: ps.reuse_packed_hits + ps.reuse_packed_misses,
        packed_inflations: ps.packed_inflations,
    }
}

fn run_perceus_on_vs_off_ablation(ts_bytes: &[u8]) {
    println!("\n=== Ablation: Perceus ON vs Perceus OFF (eval mode, 3,000 frames) ===");
    for perceus_on in [true, false] {
        let mut samples_ms = Vec::with_capacity(REPEATS);
        let mut final_rep = None;
        for _ in 0..REPEATS {
            let rt = ApiRuntime::with_host(
                quickjs_oxide_host::SystemHost::default(),
                RuntimeOptions::low_memory(),
            );
            rt.set_record_gc_pauses(true).unwrap();
            let ctx = rt.context();
            let opts = EvalOptions::new("bench_perceus_ui.ts").with_perceus(perceus_on);
            let ts_text = std::str::from_utf8(ts_bytes).unwrap();
            let t0 = Instant::now();
            let val = ctx.eval_with_options(ts_text, &opts).unwrap();
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1e3;
            let ApiValue::Int(sum) = val else {
                panic!("expected Int checksum, got {val:?}");
            };
            assert_eq!(sum, EXPECTED_CHECKSUM);
            samples_ms.push(elapsed_ms);
            final_rep = Some(rt.memory_report().unwrap());
        }
        samples_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let med = samples_ms[REPEATS / 2];
        let rep = final_rep.unwrap();
        println!(
            "  perceus={:<5} | median={:>6.2} ms ({:>5.2} us/frame) | heap_res={:>6.1} KiB | gc={} ({:.2} ms, freed {:.1} KiB) | obj={}/{} | pkd={}/{}",
            perceus_on,
            med,
            (med * 1000.0) / (FRAMES as f64),
            rep.reserved_bytes() as f64 / 1024.0,
            rep.gc.collections,
            rep.gc.total_pause.as_secs_f64() * 1e3,
            rep.gc.freed_bytes as f64 / 1024.0,
            rep.objects.live,
            rep.objects.capacity,
            rep.packed.live,
            rep.packed.capacity,
        );
    }
}

fn print_table(title: &str, rows: &[OxcBenchMetrics]) {
    println!("\n=== {title} ({FRAMES} frames, median of {REPEATS} runs) ===");
    println!(
        "| Variant | Checksum | OXBC (B) | Load (us) | Exec (ms) | us/frame | Heap Res (KiB) | GC (count / freed KiB / ms) | Obj (live/cap) | Pkd (live/cap) | Fn cap | reuse_spr | pkd_reuse | pkd_inf |"
    );
    println!(
        "| --- | --- | ---: | ---: | ---: | ---: | ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: |"
    );
    for r in rows {
        println!(
            "| {} | `{}` | {} | {:.1} | {:.2} | {:.2} | {:.1} | {} / {:.1} / {:.2} | {}/{} | {}/{} | {} | {}/{} | {}/{} | {} |",
            r.name,
            r.checksum,
            r.oxc_bytes,
            r.load_us,
            r.median_exec_ms,
            r.us_per_frame,
            r.heap_reserved as f64 / 1024.0,
            r.gc_collections,
            r.gc_freed_bytes as f64 / 1024.0,
            r.gc_pause_ms,
            r.obj_live,
            r.obj_cap,
            r.packed_live,
            r.packed_cap,
            r.fn_cap,
            r.reuse_spr_hits,
            r.reuse_spr_total,
            r.reuse_pkd_hits,
            r.reuse_pkd_total,
            r.packed_inflations,
        );
        println!(
            "  -> perceus detail [{}]: live_after_gc={:.1} KiB, drop_reg={}, eager_obj_drops={}, eager_pkd_drops={}, reuse_obj={}/{}, packed_allocs={}",
            r.name,
            r.heap_live as f64 / 1024.0,
            r.drop_reg_calls,
            r.eager_obj_drops,
            r.eager_pkd_drops,
            r.reuse_obj_hits,
            r.reuse_obj_total,
            r.packed_allocs,
        );
    }
}

fn verify_tab5_factory_bundle() {
    use oxide_core::vm::native::NativeCall;
    use oxide_core::{Handle, NativeCx, ObjectId, PropertyDescriptor, PropertyKey, Throw, Value};
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::rc::Rc;

    let tab5_ts = bundle_with_compiler("packages/perceus-ui/examples/tab5-factory/main.ts", false);
    let oxc = compile_script_image_with_ts(
        &tab5_ts,
        "tab5_perceus_bundle.ts",
        DebugInfoMode::StripDebug,
        true,
    )
    .expect("compile tab5-factory TS bundle");

    let mut rt = CoreRuntime::with_host(RuntimeOptions::low_memory(), Box::new(BenchClockHost))
        .expect("create core runtime");
    rt.heap_mut().gc_mut().record_pauses = true;

    let next_node_id = Rc::new(RefCell::new(2i32));
    let prop_writes = Rc::new(RefCell::new(0u64));
    let text_writes = Rc::new(RefCell::new(0u64));
    let node_by_style: Rc<RefCell<HashMap<i32, i32>>> = Rc::new(RefCell::new(HashMap::new()));

    fn def_prop(cx: &mut NativeCx<'_>, obj: ObjectId, name: &str, val: Value) -> Result<(), Throw> {
        let mark = cx.heap_mut().roots().mark();
        cx.heap_mut().roots().push(Value::object(obj));
        cx.heap_mut().roots().push(val);
        let key = cx.heap_mut().property_key(name).expect("property_key");
        let desc = PropertyDescriptor {
            value: Some(val),
            writable: Some(true),
            enumerable: Some(true),
            configurable: Some(true),
            ..PropertyDescriptor::default()
        };
        let r = cx.define_own_property(obj, key, &desc);
        cx.heap_mut().roots().truncate(mark);
        r.map(|_| ())
    }

    {
        let mut cx = rt.native_cx();
        let cx = &mut cx;
        let global = cx.global_object();
        let ui = cx.new_object().expect("ui obj");
        let textures = cx.new_object().expect("textures obj");
        for (idx, name) in [
            "assets/logo-tab.png",
            "assets/logo-5.png",
            "assets/launcher-bg-0-0.png",
            "assets/launcher-bg-0-1.png",
            "assets/launcher-bg-0-2.png",
            "assets/launcher-bg-1-0.png",
            "assets/launcher-bg-1-1.png",
            "assets/launcher-bg-1-2.png",
            "assets/chg-arrow-up.png",
            "assets/chg-arrow-down.png",
            "assets/sw-chg-on.png",
            "assets/sw-chg-off.png",
            "assets/sw-qc-on.png",
            "assets/sw-qc-off.png",
            "assets/sw-on.png",
            "assets/sw-off.png",
            "assets/sw-rf-h.png",
            "assets/sw-rf-l.png",
            "assets/arrow-state-on.png",
            "assets/internal-i2c-dev-chart.png",
            "assets/porta-i2c-dev-chart.png",
            "assets/porta-i2c-ext5v-on.png",
        ]
        .iter()
        .enumerate()
        {
            def_prop(cx, textures, name, Value::int32(idx as i32)).unwrap();
        }
        def_prop(cx, ui, "__textures", Value::object(textures)).unwrap();

        let nid_c = next_node_id.clone();
        let f_create = cx
            .new_host_function(
                "createNode",
                1,
                false,
                &[],
                Rc::new(move |_cx, _call: NativeCall| {
                    let mut n = nid_c.borrow_mut();
                    let id = *n;
                    *n += 1;
                    Ok(Value::int32(id))
                }),
            )
            .unwrap();
        def_prop(cx, ui, "createNode", Value::object(f_create)).unwrap();

        let style_map_c = node_by_style.clone();
        let f_style = cx
            .new_host_function(
                "setStyle",
                2,
                false,
                &[],
                Rc::new(move |cx, call: NativeCall| {
                    let nid = call.arg(cx, 0).as_int32().unwrap_or(0);
                    let sid = call.arg(cx, 1).as_int32().unwrap_or(-1);
                    if nid > 0 && sid >= 0 {
                        style_map_c.borrow_mut().insert(sid, nid);
                    }
                    Ok(Value::UNDEFINED)
                }),
            )
            .unwrap();
        def_prop(cx, ui, "setStyle", Value::object(f_style)).unwrap();

        for noop_name in [
            "destroyNode",
            "insertBefore",
            "removeChild",
            "setImage",
            "setActive",
        ] {
            let f = cx
                .new_host_function(
                    noop_name,
                    3,
                    false,
                    &[],
                    Rc::new(|_cx, _call| Ok(Value::UNDEFINED)),
                )
                .unwrap();
            def_prop(cx, ui, noop_name, Value::object(f)).unwrap();
        }
        let pw_c = prop_writes.clone();
        let f_prop = cx
            .new_host_function(
                "setProp",
                3,
                false,
                &[],
                Rc::new(move |_cx, _call| {
                    *pw_c.borrow_mut() += 1;
                    Ok(Value::UNDEFINED)
                }),
            )
            .unwrap();
        def_prop(cx, ui, "setProp", Value::object(f_prop)).unwrap();

        let tw_c = text_writes.clone();
        let f_txt = cx
            .new_host_function(
                "replaceText",
                2,
                false,
                &[],
                Rc::new(move |_cx, _call| {
                    *tw_c.borrow_mut() += 1;
                    Ok(Value::UNDEFINED)
                }),
            )
            .unwrap();
        def_prop(cx, ui, "replaceText", Value::object(f_txt)).unwrap();

        let f_mount = cx
            .new_host_function(
                "__mountLinear",
                5,
                false,
                &[],
                Rc::new(|cx, call| {
                    let g = cx.global_object();
                    def_prop(cx, g, "__linearSteps", call.arg(cx, 1))?;
                    def_prop(cx, g, "__linearViews", call.arg(cx, 2))?;
                    def_prop(cx, g, "__linearPre", call.arg(cx, 3))?;
                    def_prop(cx, g, "__linearPost", call.arg(cx, 4))?;
                    cx.set_linear_state_cloned(call.arg(cx, 0)).unwrap();
                    Ok(Value::UNDEFINED)
                }),
            )
            .unwrap();
        def_prop(cx, ui, "__mountLinear", Value::object(f_mount)).unwrap();
        def_prop(cx, global, "ui", Value::object(ui)).unwrap();
    }

    let img = ScriptImage::decode(&oxc).expect("decode tab5 OXBC");
    let exec_unit = img.instantiate(&mut rt).expect("instantiate tab5 OXBC");
    rt.run_script(exec_unit).expect("boot tab5 bundle");

    let (steps, views, pre, post) = {
        let mut cx = rt.native_cx();
        let cx = &mut cx;
        let g = cx.global_object();
        let get_arr = |cx: &mut NativeCx<'_>, name: &str| -> Vec<Handle> {
            let k = cx.heap_mut().property_key(name).unwrap();
            let arr = cx.get(g, k, Value::object(g)).unwrap().as_object().unwrap();
            let lk = cx.heap_mut().property_key("length").unwrap();
            let len = cx
                .get(arr, lk, Value::object(arr))
                .unwrap()
                .as_int32()
                .unwrap_or(0);
            let mut out = Vec::new();
            for i in 0..len {
                let ik = PropertyKey::index(i as u32).unwrap();
                let v = cx.get(arr, ik, Value::object(arr)).unwrap();
                out.push(cx.hold(v));
            }
            out
        };
        let steps = get_arr(cx, "__linearSteps");
        let views = get_arr(cx, "__linearViews");
        let pk = cx.heap_mut().property_key("__linearPre").unwrap();
        let pv = cx.get(g, pk, Value::object(g)).unwrap();
        let pre = cx.hold(pv);
        let qk = cx.heap_mut().property_key("__linearPost").unwrap();
        let qv = cx.get(g, qk, Value::object(g)).unwrap();
        let post = cx.hold(qv);
        (steps, views, pre, post)
    };
    assert_eq!(
        steps.len(),
        3,
        "refactored TAB5_STEPS should have 3 functions"
    );

    let run_tick = |rt: &mut CoreRuntime, touch_state: i32, tx: f64, ty: f64, hit: i32| {
        let pre_fn = rt.held(pre);
        let post_fn = rt.held(post);
        let step_fns: Vec<Value> = steps.iter().map(|&h| rt.held(h)).collect();
        let view_fns: Vec<Value> = views.iter().map(|&h| rt.held(h)).collect();
        let mut cx = rt.native_cx();
        let argv = [
            Value::int32(0),
            Value::int32(touch_state),
            Value::int32(0),
            Value::number(tx),
            Value::number(ty),
            Value::int32(hit),
        ];
        cx.call(pre_fn, Value::UNDEFINED, &argv).unwrap();
        let mut state = cx.take_linear_state();
        for sfn in step_fns {
            state = cx.call_linear(sfn, Value::UNDEFINED, state, &[]).unwrap();
        }
        cx.set_linear_state(state);
        for vfn in view_fns {
            let st = cx.linear_state();
            cx.call_borrow(vfn, Value::UNDEFINED, st).unwrap();
        }
        cx.call(post_fn, Value::UNDEFINED, &[]).unwrap();
    };

    // Warmup 120 frames (Startup -> Launcher transition happens at frame ~65)
    for _ in 0..120 {
        run_tick(&mut rt, 0, 0.0, 0.0, 0);
    }

    // Look up actual mounted button node IDs by style ID (`S_RTC_BTN = 20`, `S_SW_CHG_BTN = 48`,
    // `S_BTN_DUAL_MIC = 62`, `S_BTN_I2C_SCAN = 65`, `S_BTN_GPIO_TEST = 66`, `S_BTN_MUSIC = 67`)!
    let hit_for_style = |sid: i32| -> i32 {
        node_by_style
            .borrow()
            .get(&sid)
            .copied()
            .unwrap_or_else(|| panic!("style {sid} was not mounted on Launcher"))
    };
    let btn_rtc = hit_for_style(20);
    let btn_chg = hit_for_style(48);
    let btn_mic = hit_for_style(62);
    let btn_i2c = hit_for_style(65);
    let btn_gpio = hit_for_style(66);
    let btn_music = hit_for_style(67);

    // 1. Verify pure steady-state zero-GC window first (300 frames, no new list/toast strings)
    rt.reset_perceus_stats();
    let gc_steady_before = rt.memory_report().gc.collections;
    for _ in 0..300 {
        run_tick(&mut rt, 0, 0.0, 0.0, 0);
    }
    let gc_steady_delta = rt.memory_report().gc.collections - gc_steady_before;
    let ps_steady = rt.perceus_stats();
    assert_eq!(
        gc_steady_delta, 0,
        "expected 0 GC in 300 steady-state frames"
    );
    assert_eq!(ps_steady.reuse_spread_misses, 0);
    assert_eq!(ps_steady.packed_inflations, 0);

    // 2. Reset stats and measure 600 full window-interaction frames (`WinBox[]` loop + 31-field `HudState`)!
    rt.reset_perceus_stats();
    let gc_before = rt.memory_report().gc.collections;
    let t0 = Instant::now();
    for f in 0..600 {
        let (ts, hit) = match f {
            50 => (1, btn_rtc),
            51 => (0, 0),
            120 => (1, node_by_style.borrow().get(&9).copied().unwrap_or(0)), // Dismiss backdrop (`S_LAUNCHER = 9`)
            121 => (0, 0),
            180 => (1, btn_mic),
            181 => (0, 0),
            260 => (1, btn_i2c),
            261 => (0, 0),
            340 => (1, btn_gpio),
            341 => (0, 0),
            420 => (1, btn_music),
            421 => (0, 0),
            500 => (1, btn_chg),
            501 => (0, 0),
            _ => (0, 0),
        };
        run_tick(&mut rt, ts, 100.0, 100.0, hit);
    }
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1e3;
    let rep = rt.memory_report();
    let ps = rt.perceus_stats();
    println!(
        "=== Tab5 Factory Host Verification (600 interaction frames + 300 steady frames) ===\n  oxbc={} B | {:.2} ms ({:.1} us/frame) | heap_res={:.1} KiB | steady_gc={} | interact_gc={} | pkd={}/{} | reuse_spr={}/{} | pkd_reuse={}/{} | pkd_inf={} | nodes_created={} | prop_writes={} | text_writes={}",
        oxc.len(),
        elapsed_ms,
        (elapsed_ms * 1000.0) / 600.0,
        rep.reserved_bytes() as f64 / 1024.0,
        gc_steady_delta,
        rep.gc.collections - gc_before,
        rep.packed.live,
        rep.packed.capacity,
        ps.reuse_spread_hits,
        ps.reuse_spread_hits + ps.reuse_spread_misses,
        ps.reuse_packed_hits,
        ps.reuse_packed_hits + ps.reuse_packed_misses,
        ps.packed_inflations,
        *next_node_id.borrow() - 2,
        *prop_writes.borrow(),
        *text_writes.borrow(),
    );
    assert!(
        ps.reuse_spread_hits > 600,
        "expected >600 spread reuse hits across HUD + WinBox[] updates, got {}",
        ps.reuse_spread_hits
    );
    assert_eq!(ps.reuse_spread_misses, 0, "expected 0 spread reuse misses");
    assert_eq!(ps.packed_inflations, 0, "expected 0 packed inflations");
}

fn main() {
    if std::env::args().any(|a| a == "--tab5-only") {
        verify_tab5_factory_bundle();
        return;
    }
    // 1. Verify full correctness suite first
    let test_bundle = bundle_with_compiler("packages/perceus-ui/tests/run_tests.ts", false);
    {
        let rt = ApiRuntime::with_host(
            quickjs_oxide_host::SystemHost::default(),
            RuntimeOptions::default(),
        );
        let ctx = rt.context();
        let opts = EvalOptions::new("run_tests.ts");
        let val = ctx
            .eval_with_options(std::str::from_utf8(&test_bundle).unwrap(), &opts)
            .expect("perceus-ui test suite failed");
        let ApiValue::String(s) = val else {
            panic!("unexpected test suite result: {val:?}");
        };
        assert_eq!(s.to_utf8_lossy(), "ALL_PERCEUS_UI_TESTS_PASSED");
        println!("Correctness suite: {}", s.to_utf8_lossy());
    }

    // 2. Bundle benchmark variants
    let perceus_ts = bundle_with_compiler("packages/perceus-ui/bench/bench_perceus_ui.ts", false);
    let perceus_js = bundle_with_compiler("packages/perceus-ui/bench/bench_perceus_ui.ts", true);
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let reactive_js =
        std::fs::read(root.join("packages/perceus-ui/bench/bench_reactive_solid.js")).unwrap();

    // 3. Run OXBC v4 benchmarks under BOTH low_memory (embedded 128 KiB profile) and default profile
    for (label, low_mem) in [
        (
            "Embedded Low-Memory Profile (128 KiB floor, 0.5 growth)",
            true,
        ),
        ("Desktop Default Profile (1 MiB floor, 2.0 growth)", false),
    ] {
        let ts_row = run_oxc_case(
            "perceus-ui (TS + PackedStruct + Perceus)",
            &perceus_ts,
            "bench_perceus_ui.ts",
            true,
            low_mem,
        );
        assert_eq!(
            ts_row.reuse_spr_misses, 0,
            "expected 100% spread reuse in TS bench"
        );
        assert_eq!(
            ts_row.packed_inflations, 0,
            "expected 0 packed inflations in TS bench"
        );
        if !low_mem {
            assert_eq!(
                ts_row.gc_collections, 0,
                "expected 0 GC collections on default heap profile"
            );
        }
        #[cfg(feature = "perceus-stats")]
        assert!(ts_row.reuse_spr_hits > 25_000);
        let rows = vec![
            ts_row,
            run_oxc_case(
                "perceus-ui (Plain JS + Perceus, no TS types)",
                &perceus_js,
                "bench_perceus_ui.js",
                false,
                low_mem,
            ),
            run_oxc_case(
                "reactive-solid (Signals + Effects + Closures)",
                &reactive_js,
                "bench_reactive_solid.js",
                false,
                low_mem,
            ),
        ];
        print_table(label, &rows);
    }

    // 4. Run Perceus ON vs OFF ablation on the exact same TypeScript source
    run_perceus_on_vs_off_ablation(&perceus_ts);

    // 5. Run refactored Tab5 Factory bundle verification
    println!();
    verify_tab5_factory_bundle();
}
