//! Standalone host benchmark & Perceus telemetry runner for `packages/perceus-ui`.
//!
//! Usage:
//! ```sh
//! cargo run --release --features perceus-stats --example perceus_ui_bench
//! cargo run --release --features perceus-stats --example perceus_ui_bench -- --examples-only
//! ```

use oxide_core::bytecode::image::ScriptImage;
use oxide_core::host::{Host as CoreHost, Monotonic};
use oxide_core::{Runtime as CoreRuntime, RuntimeOptions};
use quickjs_oxide::engine::api::core::{EvalOptions, Runtime as ApiRuntime, Value as ApiValue};
use quickjs_oxide::engine::api::image::{DebugInfoMode, compile_script_image_with_ts};
use quickjs_oxide::engine::api::ui::{UiBundleOptions, UiTarget, bundle_perceus_ui_file};
use std::path::PathBuf;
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

const EXPECTED_CHECKSUM: i32 = -495523140;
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

fn bundle_with_compiler(
    entry_rel: &str,
    strip_types: bool,
    pocket_target: bool,
    styles_out: Option<&std::path::Path>,
) -> Vec<u8> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let entry = root.join(entry_rel);
    let opts = UiBundleOptions {
        target: if pocket_target {
            UiTarget::Pocket
        } else {
            UiTarget::Generic
        },
        style_base: if pocket_target { 0 } else { 100 },
        strip_types,
        runtime_entry: Some(root.join("packages/perceus-ui/src/index.ts")),
    };
    let out = bundle_perceus_ui_file(&entry, &opts)
        .unwrap_or_else(|e| panic!("Perceus-UI compiler failed for {entry_rel}:\n{e}"));
    if let Some(sp) = styles_out {
        std::fs::write(sp, &out.styles_json).expect("write styles.json");
    }
    out.code.into_bytes()
}

fn lookup_emitted_style_id(styles_json: &str, class_literal: &str) -> i32 {
    let needle = format!("\"{class_literal}\":");
    let idx = styles_json
        .find(&needle)
        .unwrap_or_else(|| panic!("style class not found in emitted styles.json: {class_literal}"));
    let rest = styles_json[idx + needle.len()..].trim_start();
    let digits: String = rest
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '-')
        .collect();
    digits
        .parse::<i32>()
        .unwrap_or_else(|_| panic!("invalid style id for {class_literal}: {digits}"))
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

struct PocketMockTelemetry {
    next_node_id: std::rc::Rc<std::cell::RefCell<i32>>,
    prop_writes: std::rc::Rc<std::cell::RefCell<u64>>,
    text_writes: std::rc::Rc<std::cell::RefCell<u64>>,
    step_mask: std::rc::Rc<std::cell::Cell<u64>>,
    node_by_style: std::rc::Rc<std::cell::RefCell<std::collections::HashMap<i32, Vec<i32>>>>,
}

struct PocketLinearHandles {
    pre: oxide_core::Handle,
    steps: Vec<oxide_core::Handle>,
    views: Vec<oxide_core::Handle>,
    post: oxide_core::Handle,
    step_mask: std::rc::Rc<std::cell::Cell<u64>>,
}

impl PocketLinearHandles {
    fn capture(rt: &mut CoreRuntime, step_mask: std::rc::Rc<std::cell::Cell<u64>>) -> Self {
        use oxide_core::Value;
        let mut cx = rt.native_cx();
        let g = cx.global_object();

        let get_global = |cx: &mut oxide_core::NativeCx<'_>, name: &str| -> Value {
            let k = cx.heap_mut().property_key(name).unwrap();
            cx.get(g, k, Value::object(g)).unwrap()
        };
        let collect_array =
            |cx: &mut oxide_core::NativeCx<'_>, arr_val: Value| -> Vec<oxide_core::Handle> {
                let Some(arr_obj) = arr_val.as_object() else {
                    return Vec::new();
                };
                let len_k = cx.heap_mut().property_key("length").unwrap();
                let len = cx
                    .get(arr_obj, len_k, arr_val)
                    .unwrap()
                    .as_int32()
                    .unwrap_or(0);
                let mut out = Vec::new();
                for idx in 0..len {
                    let ik = cx.heap_mut().property_key(&idx.to_string()).unwrap();
                    let elem = cx.get(arr_obj, ik, arr_val).unwrap();
                    out.push(cx.hold(elem));
                }
                out
            };

        let pre_val = get_global(&mut cx, "__linearPre");
        let pre = cx.hold(pre_val);
        let step_arr = get_global(&mut cx, "__linearSteps");
        let steps = collect_array(&mut cx, step_arr);
        let view_arr = get_global(&mut cx, "__linearViews");
        let views = collect_array(&mut cx, view_arr);
        let post_val = get_global(&mut cx, "__linearPost");
        let post = cx.hold(post_val);
        Self {
            pre,
            steps,
            views,
            post,
            step_mask,
        }
    }

    fn run_tick(
        &self,
        rt: &mut CoreRuntime,
        buttons: i32,
        touch_state: i32,
        tx: f64,
        ty: f64,
        hit: i32,
    ) {
        use oxide_core::Value;
        let pre_fn = rt.held(self.pre);
        let step_fns: Vec<Value> = self.steps.iter().map(|&h| rt.held(h)).collect();
        let view_fns: Vec<Value> = self.views.iter().map(|&h| rt.held(h)).collect();
        let post_fn = rt.held(self.post);

        fn panic_js(cx: &mut oxide_core::NativeCx<'_>, exc: oxide_core::Value, phase: &str) -> ! {
            let s = cx
                .to_string(exc)
                .ok()
                .and_then(|v| v.as_string())
                .map(|sid| cx.heap().string(sid).repr().to_rust_string())
                .unwrap_or_else(|| format!("{exc:?}"));
            let stack = exc
                .as_object()
                .and_then(|obj| {
                    let k = cx.heap_mut().property_key("stack").ok()?;
                    let v = cx.get(obj, k, exc).ok()?;
                    let sv = cx.to_string(v).ok()?;
                    let sid = sv.as_string()?;
                    Some(cx.heap().string(sid).repr().to_rust_string())
                })
                .unwrap_or_default();
            panic!("JS exception in {phase}: {s}\n{stack}");
        }

        let mut cx = rt.native_cx();
        let argv = [
            Value::int32(buttons),
            Value::int32(touch_state),
            Value::int32(0),
            Value::number(tx),
            Value::number(ty),
            Value::int32(hit),
        ];
        if let Err(oxide_core::Throw(exc)) = cx.call(pre_fn, Value::UNDEFINED, &argv) {
            panic_js(&mut cx, exc, "preFrame");
        }

        if !step_fns.is_empty() {
            let mut state = cx.take_linear_state();
            let mask = self.step_mask.get();
            for (idx, &sfn) in step_fns.iter().enumerate() {
                if idx < 64 && (mask & (1u64 << idx)) == 0 {
                    continue;
                }
                match cx.call_linear(sfn, Value::UNDEFINED, state, &[]) {
                    Ok(next) => state = next,
                    Err(oxide_core::Throw(exc)) => panic_js(&mut cx, exc, "stepFn"),
                }
            }
            cx.set_linear_state(state);
        }

        for &vfn in &view_fns {
            let state = cx.linear_state();
            if let Err(oxide_core::Throw(exc)) = cx.call_borrow(vfn, Value::UNDEFINED, state) {
                panic_js(&mut cx, exc, "viewFn");
            }
        }

        if let Err(oxide_core::Throw(exc)) = cx.call(post_fn, Value::UNDEFINED, &[]) {
            panic_js(&mut cx, exc, "postFrame");
        }
    }
}

fn install_pocket_mock_ui(rt: &mut CoreRuntime, texture_names: &[&str]) -> PocketMockTelemetry {
    use oxide_core::vm::native::NativeCall;
    use oxide_core::{NativeCx, ObjectId, PropertyDescriptor, Throw, Value};
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::rc::Rc;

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

    let next_node_id = Rc::new(RefCell::new(2i32));
    let prop_writes = Rc::new(RefCell::new(0u64));
    let text_writes = Rc::new(RefCell::new(0u64));
    let step_mask = Rc::new(std::cell::Cell::new(u64::MAX));
    let node_by_style: Rc<RefCell<HashMap<i32, Vec<i32>>>> = Rc::new(RefCell::new(HashMap::new()));

    {
        let mut cx = rt.native_cx();
        let cx = &mut cx;
        let global = cx.global_object();
        let ui = cx.new_object().expect("ui obj");
        let textures = cx.new_object().expect("textures obj");
        for (idx, name) in texture_names.iter().enumerate() {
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
                        style_map_c.borrow_mut().entry(sid).or_default().push(nid);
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
            "cancelAnim",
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

        let pw_anim = prop_writes.clone();
        let f_anim = cx
            .new_host_function(
                "animate",
                5,
                false,
                &[],
                Rc::new(move |_cx, _call| {
                    *pw_anim.borrow_mut() += 1;
                    Ok(Value::UNDEFINED)
                }),
            )
            .unwrap();
        def_prop(cx, ui, "animate", Value::object(f_anim)).unwrap();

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
                    cx.set_linear_state_cloned(call.arg(cx, 0))
                        .expect("set_linear_state_cloned");
                    Ok(Value::UNDEFINED)
                }),
            )
            .unwrap();
        def_prop(cx, ui, "__mountLinear", Value::object(f_mount)).unwrap();

        let mask_c = step_mask.clone();
        let f_mask = cx
            .new_host_function(
                "__setLinearMask",
                2,
                false,
                &[],
                Rc::new(move |cx, call| {
                    let raw = call.arg(cx, 0).as_int32().unwrap_or(-1) as u32;
                    mask_c.set(u64::from(raw));
                    Ok(Value::UNDEFINED)
                }),
            )
            .unwrap();
        def_prop(cx, ui, "__setLinearMask", Value::object(f_mask)).unwrap();
        def_prop(cx, global, "ui", Value::object(ui)).unwrap();
    }

    PocketMockTelemetry {
        next_node_id,
        prop_writes,
        text_writes,
        step_mask,
        node_by_style,
    }
}

fn verify_tab5_factory_bundle() {
    let styles_path =
        std::env::temp_dir().join(format!("perceus_tab5_styles_{}.json", std::process::id()));
    let tab5_ts = bundle_with_compiler(
        "packages/perceus-ui/examples/tab5-factory/main.ts",
        false,
        true,
        Some(&styles_path),
    );
    let styles_json = std::fs::read_to_string(&styles_path).expect("read tab5 styles.json");
    let _ = std::fs::remove_file(&styles_path);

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

    let PocketMockTelemetry {
        next_node_id,
        prop_writes,
        text_writes,
        step_mask,
        node_by_style,
    } = install_pocket_mock_ui(
        &mut rt,
        &[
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
        ],
    );

    let img = ScriptImage::decode(&oxc).expect("decode tab5 OXBC");
    let exec_unit = img.instantiate(&mut rt).expect("instantiate tab5 OXBC");
    rt.run_script(exec_unit).expect("boot tab5 bundle");

    let handles = PocketLinearHandles::capture(&mut rt, step_mask);

    // Warmup 130 frames (`StartupScreen` -> `LauncherHud`)
    for _ in 0..130 {
        handles.run_tick(&mut rt, 0, 0, 0.0, 0.0, 0);
    }

    let hit_for_class = |cls: &str| -> i32 {
        let sid = lookup_emitted_style_id(&styles_json, cls);
        node_by_style
            .borrow()
            .get(&sid)
            .and_then(|v| v.last().copied())
            .unwrap_or_else(|| panic!("style {sid} ({cls}) was not mounted on Launcher"))
    };
    let btn_rtc = hit_for_class("absolute left-[505.25] top-[42.25] w-[51.5] h-[47.5]");
    let btn_chg = hit_for_class("absolute left-[430] top-[124.75] w-[65] h-[37.5]");
    let btn_mic = hit_for_class("absolute left-[217.25] top-[0.75] w-[51.5] h-[47.5]");
    let btn_i2c = hit_for_class("absolute left-[42.5] top-[269.5] w-[50] h-[50]");
    let btn_gpio = hit_for_class("absolute left-[501.5] top-[97.5] w-[50] h-[50]");
    let btn_music = hit_for_class("absolute left-[407.5] top-[294.5] w-[50] h-[50]");

    // 1. Steady-state launcher frames (`0` GC collections, < 1 KiB total across 180 frames / 6s)
    rt.run_gc();
    rt.reset_perceus_stats();
    let gc_steady_before = rt.memory_report().gc.collections;
    for _ in 0..180 {
        handles.run_tick(&mut rt, 0, 0, 0.0, 0.0, 0);
    }
    let rep_steady = rt.memory_report();
    let gc_steady_delta = rep_steady.gc.collections - gc_steady_before;
    assert_eq!(
        gc_steady_delta, 0,
        "expected 0 GC in steady-state Tab5 launcher frames"
    );
    assert!(
        rep_steady.allocated_since_gc < 8192,
        "expected < 8 KiB allocated across 180 steady-state frames, got {} B",
        rep_steady.allocated_since_gc
    );
    assert_eq!(rt.perceus_stats().packed_inflations, 0);

    // 2. 600 full window-interaction frames across RTC, Mic, I2C, GPIO+MBUS, Music, and Switches
    let backdrop_sid =
        lookup_emitted_style_id(&styles_json, "absolute left-0 top-0 w-[640] h-[360]");
    let props_before = *prop_writes.borrow();
    rt.reset_perceus_stats();
    let gc_before = rt.memory_report().gc.collections;
    let t0 = Instant::now();
    for f in 0..600 {
        let backdrop_hit = node_by_style
            .borrow()
            .get(&backdrop_sid)
            .and_then(|v| v.last().copied())
            .unwrap_or(0);
        let (ts, hit) = match f {
            40 => (1, btn_rtc),
            41 => (0, btn_rtc),
            90 => (1, backdrop_hit),
            91 => (0, backdrop_hit),
            140 => (1, btn_mic),
            141 => (0, btn_mic),
            190 => (1, backdrop_hit),
            191 => (0, backdrop_hit),
            240 => (1, btn_i2c),
            241 => (0, btn_i2c),
            290 => (1, backdrop_hit),
            291 => (0, backdrop_hit),
            340 => (1, btn_gpio),
            341 => (0, btn_gpio),
            390 => (1, backdrop_hit),
            391 => (0, backdrop_hit),
            440 => (1, btn_music),
            441 => (0, btn_music),
            490 => (1, backdrop_hit),
            491 => (0, backdrop_hit),
            540 => (1, btn_chg),
            541 => (0, btn_chg),
            _ => (0, 0),
        };
        handles.run_tick(&mut rt, 0, ts, 100.0, 100.0, hit);
    }
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1e3;
    let rep = rt.memory_report();
    let ps = rt.perceus_stats();
    assert!(
        *prop_writes.borrow() > props_before + 500,
        "expected window animations to emit >500 prop writes"
    );
    assert_eq!(ps.packed_inflations, 0, "expected 0 packed inflations");
    println!(
        "=== Tab5 Factory v4 Host Verification (600 interaction frames + 180 steady frames) ===\n  oxbc={} B | {:.2} ms ({:.1} us/frame) | heap_res={:.1} KiB | steady_gc={} | interact_gc={} | pkd_inf={} | nodes_created={} | prop_writes={} | text_writes={}",
        oxc.len(),
        elapsed_ms,
        (elapsed_ms * 1000.0) / 600.0,
        rep.reserved_bytes() as f64 / 1024.0,
        gc_steady_delta,
        rep.gc.collections - gc_before,
        ps.packed_inflations,
        *next_node_id.borrow() - 2,
        *prop_writes.borrow(),
        *text_writes.borrow(),
    );
}

fn verify_stopwatch_factory_bundle() {
    let styles_path = std::env::temp_dir().join(format!(
        "perceus_stopwatch_styles_{}.json",
        std::process::id()
    ));
    let sw_ts = bundle_with_compiler(
        "packages/perceus-ui/examples/stopwatch-factory/main.ts",
        false,
        true,
        Some(&styles_path),
    );
    let styles_json = std::fs::read_to_string(&styles_path).expect("read stopwatch styles.json");
    let _ = std::fs::remove_file(&styles_path);

    let oxc = compile_script_image_with_ts(
        &sw_ts,
        "stopwatch_perceus_bundle.ts",
        DebugInfoMode::StripDebug,
        true,
    )
    .expect("compile stopwatch-factory TS bundle");

    let mut rt = CoreRuntime::with_host(RuntimeOptions::low_memory(), Box::new(BenchClockHost))
        .expect("create core runtime");
    rt.heap_mut().gc_mut().record_pauses = true;

    let PocketMockTelemetry {
        next_node_id,
        prop_writes,
        text_writes,
        step_mask,
        node_by_style,
    } = install_pocket_mock_ui(&mut rt, &[]);

    let img = ScriptImage::decode(&oxc).expect("decode stopwatch OXBC");
    let exec_unit = img
        .instantiate(&mut rt)
        .expect("instantiate stopwatch OXBC");
    rt.run_script(exec_unit).expect("boot stopwatch bundle");

    let handles = PocketLinearHandles::capture(&mut rt, step_mask);

    // Boot -> Guide -> click Key A (`0x0100` down then up) to enter Launcher
    handles.run_tick(&mut rt, 0, 0, 233.0, 233.0, 0);
    handles.run_tick(&mut rt, 0x0100, 0, 233.0, 233.0, 0);
    handles.run_tick(&mut rt, 0, 0, 233.0, 233.0, 0);
    for _ in 0..30 {
        handles.run_tick(&mut rt, 0, 0, 233.0, 233.0, 0);
    }

    // Tap first launcher icon (`FluidBox` `: f32` SPH solver!) and seventh (`Audio.FFT` `: f32` FFT!)
    let icon_sid =
        lookup_emitted_style_id(&styles_json, "absolute left-[105] top-[90] w-[256] h-[256]");
    let (fluid_icon, fft_icon) = {
        let map = node_by_style.borrow();
        let icons = map.get(&icon_sid).expect("launcher icons mounted");
        (icons[0], icons[6])
    };

    let props_before = *prop_writes.borrow();
    rt.reset_perceus_stats();
    let t0 = Instant::now();

    // Enter FluidBox and simulate 90 `: f32` SPH particle physics frames, then hold A+B (`0x0300`) >= 500ms for HOME!
    handles.run_tick(&mut rt, 0, 1, 233.0, 233.0, fluid_icon);
    handles.run_tick(&mut rt, 0, 0, 233.0, 233.0, fluid_icon);
    for _ in 0..90 {
        handles.run_tick(&mut rt, 0, 0, 233.0, 233.0, 0);
    }
    for _ in 0..32 {
        handles.run_tick(&mut rt, 0x0300, 0, 233.0, 233.0, 0);
    }
    handles.run_tick(&mut rt, 0, 0, 233.0, 233.0, 0);

    // Enter Audio.FFT and simulate 60 `: f32` radix-2 FFT frames, then hold A+B (`0x0300`) >= 500ms for HOME!
    handles.run_tick(&mut rt, 0, 1, 233.0, 233.0, fft_icon);
    handles.run_tick(&mut rt, 0, 0, 233.0, 233.0, fft_icon);
    for _ in 0..60 {
        handles.run_tick(&mut rt, 0, 0, 233.0, 233.0, 0);
    }
    for _ in 0..32 {
        handles.run_tick(&mut rt, 0x0300, 0, 233.0, 233.0, 0);
    }
    handles.run_tick(&mut rt, 0, 0, 233.0, 233.0, 0);

    let elapsed_ms = t0.elapsed().as_secs_f64() * 1e3;
    let rep = rt.memory_report();
    let ps = rt.perceus_stats();
    assert!(
        *prop_writes.borrow() > props_before + 2_000,
        "expected FluidBox + Audio.FFT `: f32` frames to update particle/spectrum positions"
    );
    assert_eq!(ps.packed_inflations, 0, "expected 0 packed inflations");
    println!(
        "=== StopWatch Factory v4 Host Verification (90 FluidBox + 60 Audio.FFT `: f32` frames) ===\n  oxbc={} B | {:.2} ms ({:.1} us/frame) | heap_res={:.1} KiB | gc={} | pkd_inf={} | nodes_created={} | prop_writes={} | text_writes={}",
        oxc.len(),
        elapsed_ms,
        (elapsed_ms * 1000.0) / 150.0,
        rep.reserved_bytes() as f64 / 1024.0,
        rep.gc.collections,
        ps.packed_inflations,
        *next_node_id.borrow() - 2,
        *prop_writes.borrow(),
        *text_writes.borrow(),
    );
}

fn main() {
    if std::env::args().any(|a| a == "--examples-only" || a == "--tab5-only") {
        verify_tab5_factory_bundle();
        verify_stopwatch_factory_bundle();
        return;
    }
    // 1. Verify full correctness suite first
    let test_bundle =
        bundle_with_compiler("packages/perceus-ui/tests/run_tests.ts", false, false, None);
    {
        let rt = ApiRuntime::with_host(
            quickjs_oxide_host::SystemHost::default(),
            RuntimeOptions::default(),
        );
        let ctx = rt.context();
        let opts = EvalOptions::new("run_tests.ts");
        let val = ctx
            .eval_with_options(std::str::from_utf8(&test_bundle).unwrap(), &opts)
            .unwrap_or_else(|err| match err {
                quickjs_oxide::engine::api::core::RuntimeError::Exception(exc) => {
                    panic!(
                        "perceus-ui test suite failed: {}",
                        rt.print_value(&exc).unwrap_or_default()
                    );
                }
                other => panic!("perceus-ui test suite failed: {other:?}"),
            });
        let ApiValue::String(s) = val else {
            panic!("unexpected test suite result: {val:?}");
        };
        assert_eq!(s.to_utf8_lossy(), "ALL_PERCEUS_UI_TESTS_PASSED");
        println!("Correctness suite: {}", s.to_utf8_lossy());
    }

    // 2. Bundle benchmark variants
    let perceus_ts = bundle_with_compiler(
        "packages/perceus-ui/bench/bench_perceus_ui.ts",
        false,
        false,
        None,
    );
    let perceus_js = bundle_with_compiler(
        "packages/perceus-ui/bench/bench_perceus_ui.ts",
        true,
        false,
        None,
    );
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
        assert!(
            ts_row.reuse_spr_hits > 25_000,
            "expected >25k spread reuse hits, got {}",
            ts_row.reuse_spr_hits
        );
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

    // 5. Run PocketJS v3 hardware application verifications (Tab5 + StopWatch)
    println!();
    verify_tab5_factory_bundle();
    println!();
    verify_stopwatch_factory_bundle();
}
