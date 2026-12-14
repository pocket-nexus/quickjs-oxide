#![cfg(feature = "ui")]
//! Comprehensive Layer 1-5 tests for the Perceus-UI v1 TSX front end, dialect checker
//! (`PUI1xx`..`PUI8xx`), Optimized Incremental Backend, Naive Reference Backend,
//! Protocol v1 headless execution, and frame-by-frame semantic differential verification.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use quickjs_oxide::engine::api::core::{Js, JsString, PendingJobOutcome, Scope};
use quickjs_oxide::engine::api::ui::{
    HostEncoding, RandomUiStep, StyleVocabulary, UiBuildOptions, UiBuildProducts, UiCheckOptions,
    UiDiagnostic, UiDiagnosticKind, UiSeverity, build_ui_entry, build_ui_reference_entry,
    check_ui_entry, diagnostics_to_json, generate_random_ui_case, inspect_ui_products,
    run_headless_oxc_smoke,
};
use quickjs_oxide::{CallableRef, Context, ObjectRef, Runtime, Value};

fn val_i32(v: &Value) -> i32 {
    match v {
        Value::Int(n) => *n,
        Value::Float(f) => *f as i32,
        _ => 0,
    }
}

fn scope_arg_i32(
    scope: &mut Scope<'_>,
    idx: usize,
) -> quickjs_oxide::engine::api::core::JsResult<i32> {
    let a = scope.arg(idx);
    match a {
        Value::Int(n) => Ok(n),
        Value::Float(f) => Ok(f as i32),
        Value::Undefined | Value::Null => Ok(0),
        other => Ok(scope.to_number(&other)? as i32),
    }
}

fn scope_arg_f64(
    scope: &mut Scope<'_>,
    idx: usize,
) -> quickjs_oxide::engine::api::core::JsResult<f64> {
    let a = scope.arg(idx);
    match a {
        Value::Int(n) => Ok(f64::from(n)),
        Value::Float(f) => Ok(f),
        Value::Undefined | Value::Null => Ok(0.0),
        other => scope.to_number(&other),
    }
}

fn scope_arg_str(scope: &mut Scope<'_>, idx: usize) -> String {
    match scope.arg(idx) {
        Value::String(s) => s.to_utf8_lossy(),
        Value::Int(n) => n.to_string(),
        Value::Float(f) => f.to_string(),
        _ => String::new(),
    }
}

// ============================================================================
// Pure-Rust Protocol v1 Retained Scene Tree & Headless Host
// ============================================================================

#[derive(Clone, Debug)]
struct SceneNode {
    node_type: i32,
    parent: i32,
    style_id: i32,
    props: BTreeMap<i32, u64>,
    text: String,
    image: i32,
    active: i32,
    children: Vec<i32>,
    alive: bool,
}

#[derive(Clone, Debug, Default)]
struct HostCounters {
    nodes_created: usize,
    nodes_destroyed: usize,
    inserts: usize,
    removes: usize,
    style_calls: usize,
    prop_calls: usize,
    text_calls: usize,
}

#[derive(Debug)]
struct RetainedSceneState {
    next_id: i32,
    nodes: BTreeMap<i32, SceneNode>,
    focused_node: i32,
    interned_styles: Vec<String>,
    style_to_id: BTreeMap<String, i32>,
    counters: HostCounters,
    anim_log: Vec<String>,
    prop_log: Vec<String>,
}

impl RetainedSceneState {
    fn new() -> Self {
        let mut nodes = BTreeMap::new();
        // Root node id `1` is pre-created by the host (`protocol.md` Section 1)
        nodes.insert(
            1,
            SceneNode {
                node_type: 0,
                parent: 0,
                style_id: -1,
                props: BTreeMap::new(),
                text: String::new(),
                image: -1,
                active: 0,
                children: Vec::new(),
                alive: true,
            },
        );
        Self {
            next_id: 2,
            nodes,
            focused_node: 0,
            interned_styles: Vec::new(),
            style_to_id: BTreeMap::new(),
            counters: HostCounters::default(),
            anim_log: Vec::new(),
            prop_log: Vec::new(),
        }
    }

    fn create_node(&mut self, node_type: i32) -> i32 {
        let id = self.next_id;
        self.next_id += 1;
        self.counters.nodes_created += 1;
        self.nodes.insert(
            id,
            SceneNode {
                node_type,
                parent: 0,
                style_id: -1,
                props: BTreeMap::new(),
                text: String::new(),
                image: -1,
                active: 0,
                children: Vec::new(),
                alive: true,
            },
        );
        id
    }

    fn destroy_node(&mut self, id: i32) {
        assert!(id > 1, "cannot destroy root node 1 (got {id})");
        let Some(node) = self.nodes.get(&id).cloned() else {
            panic!("destroyNode on unknown handle {id}");
        };
        assert!(node.alive, "double destroyNode on handle {id}");
        if node.parent > 0
            && let Some(p) = self.nodes.get_mut(&node.parent)
        {
            p.children.retain(|&c| c != id);
        }
        self.mark_subtree_dead(id);
    }

    fn mark_subtree_dead(&mut self, id: i32) {
        let children = if let Some(n) = self.nodes.get_mut(&id) {
            if !n.alive {
                return;
            }
            n.alive = false;
            n.parent = 0;
            self.counters.nodes_destroyed += 1;
            std::mem::take(&mut n.children)
        } else {
            return;
        };
        for ch in children {
            self.mark_subtree_dead(ch);
        }
    }

    fn insert_before(&mut self, parent: i32, child: i32, anchor: i32) {
        assert!(child > 1, "cannot insert root/invalid child {child}");
        assert!(
            self.nodes.get(&parent).is_some_and(|n| n.alive),
            "insertBefore into dead/unknown parent {parent}"
        );
        let old_parent = self
            .nodes
            .get(&child)
            .filter(|n| n.alive)
            .unwrap_or_else(|| panic!("insertBefore with dead/unknown child {child}"))
            .parent;
        if old_parent > 0
            && let Some(op) = self.nodes.get_mut(&old_parent)
        {
            op.children.retain(|&c| c != child);
        }
        if let Some(cn) = self.nodes.get_mut(&child) {
            cn.parent = parent;
        }
        let p = self.nodes.get_mut(&parent).expect("parent checked alive");
        if anchor == 0 {
            p.children.push(child);
        } else {
            let pos = p
                .children
                .iter()
                .position(|&c| c == anchor)
                .unwrap_or_else(|| {
                    panic!("insertBefore anchor {anchor} is not a child of parent {parent}")
                });
            p.children.insert(pos, child);
        }
        self.counters.inserts += 1;
    }

    fn remove_child(&mut self, parent: i32, child: i32) {
        if let Some(p) = self.nodes.get_mut(&parent) {
            p.children.retain(|&c| c != child);
        }
        if let Some(c) = self.nodes.get_mut(&child)
            && c.parent == parent
        {
            c.parent = 0;
        }
        self.counters.removes += 1;
    }

    fn set_style(&mut self, id: i32, style_id: i32) {
        let n = self
            .nodes
            .get_mut(&id)
            .filter(|n| n.alive)
            .unwrap_or_else(|| panic!("setStyle on dead/unknown node {id}"));
        n.style_id = style_id;
        self.counters.style_calls += 1;
    }

    fn set_prop(&mut self, id: i32, prop_id: i32, val: f64) {
        let n = self
            .nodes
            .get_mut(&id)
            .filter(|n| n.alive)
            .unwrap_or_else(|| panic!("setProp on dead/unknown node {id}"));
        let bits = quickjs_oxide::engine::api::ui::ui_host::canonical_f64_bits(val);
        n.props.insert(prop_id, bits);
        self.counters.prop_calls += 1;
        self.prop_log.push(format!("{prop_id}:{val}"));
    }

    fn animate(&mut self, id: i32, prop_id: i32, to: f64, dur_ms: i32, easing: i32, delay_ms: i32) {
        let n = self
            .nodes
            .get_mut(&id)
            .filter(|n| n.alive)
            .unwrap_or_else(|| panic!("animate on dead/unknown node {id}"));
        let bits = quickjs_oxide::engine::api::ui::ui_host::canonical_f64_bits(to);
        n.props.insert(prop_id, bits);
        self.counters.prop_calls += 1;
        self.anim_log
            .push(format!("{prop_id}:{to}:{dur_ms}:{easing}:{delay_ms}"));
    }

    fn set_text(&mut self, id: i32, text: String) {
        let n = self
            .nodes
            .get_mut(&id)
            .filter(|n| n.alive)
            .unwrap_or_else(|| panic!("setText on dead/unknown node {id}"));
        n.text = text;
        self.counters.text_calls += 1;
    }

    fn set_image(&mut self, id: i32, tex: i32) {
        let n = self
            .nodes
            .get_mut(&id)
            .filter(|n| n.alive)
            .unwrap_or_else(|| panic!("setImage on dead/unknown node {id}"));
        n.image = tex;
    }

    fn intern_style(&mut self, cls: &str) -> i32 {
        if cls.is_empty() {
            return -1;
        }
        if let Some(&id) = self.style_to_id.get(cls) {
            return id;
        }
        let id = self.interned_styles.len() as i32;
        self.interned_styles.push(cls.to_owned());
        self.style_to_id.insert(cls.to_owned(), id);
        id
    }

    /// Deterministic FNV-1a 64-bit structural checksum of the retained scene tree rooted at node `1`
    /// (independent of raw node ID counters so Optimized vs Reference full-teardown can be compared!).
    fn scene_checksum(&self) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        self.hash_node_rec(1, &mut h);
        h
    }

    fn hash_node_rec(&self, id: i32, h: &mut u64) {
        let fnv = |h: &mut u64, bytes: &[u8]| {
            for &b in bytes {
                *h ^= u64::from(b);
                *h = h.wrapping_mul(0x0100_0000_01b3);
            }
        };
        let n = &self.nodes[&id];
        assert!(n.alive, "dead node {id} reachable from root 1");
        fnv(h, b"N:");
        fnv(h, &n.node_type.to_le_bytes());
        fnv(h, &n.style_id.to_le_bytes());
        fnv(h, &n.image.to_le_bytes());
        fnv(h, &(n.props.len() as u32).to_le_bytes());
        for (&pk, &pv) in &n.props {
            fnv(h, &pk.to_le_bytes());
            fnv(h, &pv.to_le_bytes());
        }
        fnv(h, &(n.text.len() as u32).to_le_bytes());
        fnv(h, n.text.as_bytes());
        fnv(h, &(n.children.len() as u32).to_le_bytes());
        for &ch in &n.children {
            self.hash_node_rec(ch, h);
        }
        fnv(h, b";");
    }

    fn dump_tree(&self) -> String {
        let mut out = String::new();
        self.dump_rec(1, 0, &mut out);
        out
    }

    fn live_node_count(&self) -> usize {
        self.nodes.values().filter(|n| n.alive).count()
    }

    fn detached_live_node_count(&self) -> usize {
        self.nodes
            .iter()
            .filter(|&(&id, n)| id > 1 && n.alive && n.parent == 0)
            .count()
    }

    fn dump_rec(&self, id: i32, depth: usize, out: &mut String) {
        let pad = "  ".repeat(depth);
        let n = &self.nodes[&id];
        let props_f64: BTreeMap<i32, f64> = n
            .props
            .iter()
            .map(|(&k, &bits)| (k, f64::from_bits(bits)))
            .collect();
        out.push_str(&format!(
            "{pad}[type={} style={} props={:?} img={} text={:?}]\n",
            n.node_type, n.style_id, props_f64, n.image, n.text
        ));
        for &ch in &n.children {
            self.dump_rec(ch, depth + 1, out);
        }
    }

    fn collect_visible_text(&self) -> String {
        let mut parts = Vec::new();
        self.collect_text_rec(1, &mut parts);
        parts.join(" | ")
    }

    fn collect_text_rec(&self, id: i32, out: &mut Vec<String>) {
        let n = &self.nodes[&id];
        if !n.text.is_empty() {
            out.push(n.text.clone());
        }
        for &ch in &n.children {
            self.collect_text_rec(ch, out);
        }
    }
}

/// Complete Protocol v1 Headless Host driving a compiled `.oxc` application on `quickjs_oxide`.
struct HeadlessProtocolHost {
    runtime: Runtime,
    context: Context,
    scene: Rc<RefCell<RetainedSceneState>>,
    pre_fn: CallableRef,
    step_fn: CallableRef,
    view_fn: CallableRef,
    checkpoint_fn: CallableRef,
    post_fn: CallableRef,
    recover_fn: CallableRef,
    deliver_fn: CallableRef,
    encode_fn: CallableRef,
    tick: u32,
    next_wake: i32,
    last_step_error: Option<String>,
}

impl HeadlessProtocolHost {
    fn mount(oxc_bytes: &[u8], port_setup_js: Option<&str>) -> Self {
        let runtime = Runtime::new();
        let mut context = runtime.context();
        let scene = Rc::new(RefCell::new(RetainedSceneState::new()));

        let global = context.global_object().unwrap();
        let ui_obj = context.new_object().unwrap();

        {
            let sc = Rc::clone(&scene);
            context
                .define_function(&ui_obj, "createNode", 1, move |scope: &mut Scope<'_>| {
                    let t = scope_arg_i32(scope, 0)?;
                    Ok(Value::Int(sc.borrow_mut().create_node(t)))
                })
                .unwrap();
        }
        {
            let sc = Rc::clone(&scene);
            context
                .define_function(&ui_obj, "destroyNode", 1, move |scope: &mut Scope<'_>| {
                    let id = scope_arg_i32(scope, 0)?;
                    sc.borrow_mut().destroy_node(id);
                    Ok(Value::Undefined)
                })
                .unwrap();
        }
        {
            let sc = Rc::clone(&scene);
            context
                .define_function(&ui_obj, "insertBefore", 3, move |scope: &mut Scope<'_>| {
                    let parent = scope_arg_i32(scope, 0)?;
                    let child = scope_arg_i32(scope, 1)?;
                    let anchor = scope_arg_i32(scope, 2)?;
                    sc.borrow_mut().insert_before(parent, child, anchor);
                    Ok(Value::Undefined)
                })
                .unwrap();
        }
        {
            let sc = Rc::clone(&scene);
            context
                .define_function(&ui_obj, "removeChild", 2, move |scope: &mut Scope<'_>| {
                    let parent = scope_arg_i32(scope, 0)?;
                    let child = scope_arg_i32(scope, 1)?;
                    sc.borrow_mut().remove_child(parent, child);
                    Ok(Value::Undefined)
                })
                .unwrap();
        }
        {
            let sc = Rc::clone(&scene);
            context
                .define_function(&ui_obj, "setStyle", 2, move |scope: &mut Scope<'_>| {
                    let id = scope_arg_i32(scope, 0)?;
                    let sid = scope_arg_i32(scope, 1)?;
                    sc.borrow_mut().set_style(id, sid);
                    Ok(Value::Undefined)
                })
                .unwrap();
        }
        {
            let sc = Rc::clone(&scene);
            context
                .define_function(&ui_obj, "setProp", 3, move |scope: &mut Scope<'_>| {
                    let id = scope_arg_i32(scope, 0)?;
                    let pid = scope_arg_i32(scope, 1)?;
                    let val = scope_arg_f64(scope, 2)?;
                    sc.borrow_mut().set_prop(id, pid, val);
                    Ok(Value::Undefined)
                })
                .unwrap();
        }
        {
            let sc = Rc::clone(&scene);
            context
                .define_function(&ui_obj, "animate", 6, move |scope: &mut Scope<'_>| {
                    let id = scope_arg_i32(scope, 0)?;
                    let pid = scope_arg_i32(scope, 1)?;
                    let to = scope_arg_f64(scope, 2)?;
                    let dur_ms = scope_arg_i32(scope, 3)?;
                    let easing = scope_arg_i32(scope, 4)?;
                    let delay_ms = scope_arg_i32(scope, 5)?;
                    sc.borrow_mut()
                        .animate(id, pid, to, dur_ms, easing, delay_ms);
                    Ok(Value::Int(1))
                })
                .unwrap();
        }
        {
            context
                .define_function(&ui_obj, "cancelAnim", 1, move |_scope: &mut Scope<'_>| {
                    Ok(Value::Undefined)
                })
                .unwrap();
        }
        {
            let sc = Rc::clone(&scene);
            context
                .define_function(&ui_obj, "setText", 2, move |scope: &mut Scope<'_>| {
                    let id = scope_arg_i32(scope, 0)?;
                    let txt = scope_arg_str(scope, 1);
                    sc.borrow_mut().set_text(id, txt);
                    Ok(Value::Undefined)
                })
                .unwrap();
        }
        {
            let sc = Rc::clone(&scene);
            context
                .define_function(&ui_obj, "replaceText", 2, move |scope: &mut Scope<'_>| {
                    let id = scope_arg_i32(scope, 0)?;
                    let txt = scope_arg_str(scope, 1);
                    sc.borrow_mut().set_text(id, txt);
                    Ok(Value::Undefined)
                })
                .unwrap();
        }
        {
            let sc = Rc::clone(&scene);
            context
                .define_function(&ui_obj, "setImage", 2, move |scope: &mut Scope<'_>| {
                    let id = scope_arg_i32(scope, 0)?;
                    let tex = scope_arg_i32(scope, 1)?;
                    sc.borrow_mut().set_image(id, tex);
                    Ok(Value::Undefined)
                })
                .unwrap();
        }
        {
            let sc = Rc::clone(&scene);
            context
                .define_function(&ui_obj, "setFocus", 1, move |scope: &mut Scope<'_>| {
                    sc.borrow_mut().focused_node = scope_arg_i32(scope, 0)?;
                    Ok(Value::Undefined)
                })
                .unwrap();
        }
        {
            let sc = Rc::clone(&scene);
            context
                .define_function(&ui_obj, "setActive", 2, move |scope: &mut Scope<'_>| {
                    let id = scope_arg_i32(scope, 0)?;
                    let on = scope_arg_i32(scope, 1)?;
                    if let Some(n) = sc.borrow_mut().nodes.get_mut(&id) {
                        n.active = on;
                    }
                    Ok(Value::Undefined)
                })
                .unwrap();
        }
        {
            let sc = Rc::clone(&scene);
            context
                .define_function(&ui_obj, "__styleId", 1, move |scope: &mut Scope<'_>| {
                    let cls = scope_arg_str(scope, 0);
                    Ok(Value::Int(sc.borrow_mut().intern_style(&cls)))
                })
                .unwrap();
        }

        context.set(&ui_obj, "__tickHz", 60i32).unwrap();
        let vp = context.new_object().unwrap();
        context.set(&vp, "w", 320i32).unwrap();
        context.set(&vp, "h", 240i32).unwrap();
        context.set(&ui_obj, "__viewport", vp).unwrap();
        let ports_obj = context.new_object().unwrap();
        context.set(&ui_obj, "__pui_ports", ports_obj).unwrap();
        context.set(&global, "ui", ui_obj).unwrap();

        context
            .eval(
                "globalThis.ui.__pui_mount = function(app) { globalThis.__mounted_pui_app = app; };",
            )
            .unwrap();

        if let Some(setup) = port_setup_js {
            context.eval(setup).unwrap();
        }

        // 1. Evaluate precompiled `.oxc` application script (`protocol.md` Section 3 Mount step 1)
        context
            .eval_image_bytes(oxc_bytes)
            .expect("evaluate precompiled .oxc image");

        let app_obj: ObjectRef = context
            .get(&global, "__mounted_pui_app")
            .expect("ui.__pui_mount(app) must be called once");
        let version: i32 = context.get(&app_obj, "version").unwrap();
        assert_eq!(version, 1);

        let get_fn = |ctx: &mut Context, field: &str| -> CallableRef {
            let obj: ObjectRef = ctx.get(&app_obj, field).unwrap();
            runtime.as_callable(&obj).unwrap().unwrap()
        };
        let init_fn = get_fn(&mut context, "init");
        let pre_fn = get_fn(&mut context, "pre");
        let step_fn = get_fn(&mut context, "step");
        let view_fn = get_fn(&mut context, "view");
        let checkpoint_fn = get_fn(&mut context, "checkpoint");
        let post_fn = get_fn(&mut context, "post");
        let recover_fn = get_fn(&mut context, "recover");
        let deliver_fn = get_fn(&mut context, "deliver");
        let encode_fn = get_fn(&mut context, "encode");

        // 2. `model = app.init()`; host makes `model` its linear root (`set_linear_state_cloned`)
        let init_model = context.call(&init_fn, Value::Undefined, &[]).unwrap();
        context.set_linear_state_cloned(&init_model).unwrap();
        drop(init_model);

        // 3. `app.view(root)` borrowing: first view mounts whole interface
        let _: Value = context.borrow_linear(&view_fn, ()).unwrap_or_else(|e| {
            let extra = match &e {
                quickjs_oxide::RuntimeError::Exception(Value::Object(o)) => {
                    let msg: Option<String> = context.get(o, "message").ok();
                    let stk: Option<String> = context.get(o, "stack").ok();
                    format!("msg={msg:?} stack={stk:?}")
                }
                _ => String::new(),
            };
            panic!("initial view_fn threw on mount: {e} {extra}");
        });
        // 4. `app.checkpoint(root)` borrowing
        let _: Value = context.borrow_linear(&checkpoint_fn, ()).unwrap();
        // 5. `wake = app.post()`
        let wake_val = context.call(&post_fn, Value::Undefined, &[]).unwrap();
        let next_wake = val_i32(&wake_val);

        Self {
            runtime,
            context,
            scene,
            pre_fn,
            step_fn,
            view_fn,
            checkpoint_fn,
            post_fn,
            recover_fn,
            deliver_fn,
            encode_fn,
            tick: 1,
            next_wake,
            last_step_error: None,
        }
    }

    fn reset_counters(&self) {
        self.scene.borrow_mut().counters = HostCounters::default();
    }

    fn counters(&self) -> HostCounters {
        self.scene.borrow().counters.clone()
    }

    fn scene_checksum(&self) -> u64 {
        self.scene.borrow().scene_checksum()
    }

    fn live_node_count(&self) -> usize {
        self.scene.borrow().live_node_count()
    }

    fn detached_live_node_count(&self) -> usize {
        self.scene.borrow().detached_live_node_count()
    }

    fn dump_tree(&self) -> String {
        self.scene.borrow().dump_tree()
    }

    fn visible_text(&self) -> String {
        self.scene.borrow().collect_visible_text()
    }

    fn encode_model(&mut self) -> String {
        self.context
            .borrow_linear::<String, _>(&self.encode_fn, ())
            .expect("borrow_linear(encode)")
    }

    fn drain_jobs(&self) {
        while self.runtime.run_pending_job().unwrap() == PendingJobOutcome::Executed {}
    }

    /// Run one Protocol v1 frame tick (`protocol.md` Section 3), including automatic `recover` if `step` throws!
    fn run_tick(&mut self, buttons: i32, hit_node: Option<i32>) {
        self.run_touch_tick(buttons, hit_node.map(|hid| (0u32, hid)));
    }

    fn run_touch_tick(&mut self, buttons: i32, touch: Option<(u32, i32)>) {
        let t = self.tick as i32;
        self.tick += 1;

        let flags_val = if let Some((word, hid)) = touch {
            let call_js = format!(
                "globalThis.__mounted_pui_app.pre({t}, {buttons}, new Uint32Array([{word}]), new Int32Array([{hid}]))"
            );
            self.context.eval(&call_js).unwrap()
        } else {
            self.context
                .call(
                    &self.pre_fn,
                    Value::Undefined,
                    &[Value::Int(t), Value::Int(buttons), Value::Null, Value::Null],
                )
                .unwrap_or_else(|e| {
                    let extra = match &e {
                        quickjs_oxide::RuntimeError::Exception(Value::Object(o)) => {
                            let msg: Option<String> = self.context.get(o, "message").ok();
                            let stk: Option<String> = self.context.get(o, "stack").ok();
                            format!("msg={msg:?} stack={stk:?}")
                        }
                        _ => String::new(),
                    };
                    panic!("pre_fn threw at tick {t}: {e} {extra}");
                })
        };
        let flags = val_i32(&flags_val);

        if (flags & 1) != 0
            && let Err(err) = self.context.step_linear(&self.step_fn, ())
        {
            let err_detail = match &err {
                quickjs_oxide::RuntimeError::Exception(Value::Object(o)) => {
                    let msg: Option<String> = self.context.get(o, "message").ok();
                    let stk: Option<String> = self.context.get(o, "stack").ok();
                    format!("{err} msg={msg:?} stack={stk:?}")
                }
                _ => err.to_string(),
            };
            self.last_step_error = Some(err_detail);
            // `step` threw: call `root = app.recover(message)`, set linear root, call `app.view(root)`!
            let msg_val = Value::String(JsString::try_from_utf8(&err.to_string()).unwrap());
            let recovered = self
                .context
                .call(&self.recover_fn, Value::Undefined, &[msg_val])
                .expect("app.recover(msg)");
            self.context.set_linear_state_cloned(&recovered).unwrap();
            drop(recovered);
            let _: Value = self.context.borrow_linear(&self.view_fn, ()).unwrap();
            let w = self
                .context
                .call(&self.post_fn, Value::Undefined, &[])
                .unwrap();
            self.next_wake = val_i32(&w);
            self.drain_jobs();
            return;
        }
        if (flags & 3) != 0 {
            let _: Value = self
                .context
                .borrow_linear(&self.view_fn, ())
                .unwrap_or_else(|e| {
                    let extra = match &e {
                        quickjs_oxide::RuntimeError::Exception(Value::Object(o)) => {
                            let msg: Option<String> = self.context.get(o, "message").ok();
                            let stk: Option<String> = self.context.get(o, "stack").ok();
                            format!("msg={msg:?} stack={stk:?}")
                        }
                        _ => String::new(),
                    };
                    panic!("view_fn threw at tick {t} (flags={flags}): {e} {extra}");
                });
        }
        if (flags & 4) != 0 {
            let _: Value = self.context.borrow_linear(&self.checkpoint_fn, ()).unwrap();
        }
        let w = self
            .context
            .call(&self.post_fn, Value::Undefined, &[])
            .unwrap();
        self.next_wake = val_i32(&w);
        self.drain_jobs();
    }

    fn find_debug_node(&self, debug_name: &str) -> i32 {
        let script = format!("globalThis.ui.__pui_driver.findNodeByDebugName({debug_name:?})");
        val_i32(&self.context.eval(&script).unwrap())
    }

    fn press_debug_name(&mut self, debug_name: &str) {
        let nid = self.find_debug_node(debug_name);
        assert!(
            nid > 0,
            "debugName {debug_name:?} not found in mounted scene"
        );
        self.run_tick(0, Some(nid));
        self.run_tick(0, None);
    }

    fn pan_debug_name(
        &mut self,
        debug_name: &str,
        contact_id: u32,
        (x0, y0): (u32, u32),
        (x1, y1): (u32, u32),
        steps: usize,
    ) {
        let nid = self.find_debug_node(debug_name);
        assert!(
            nid > 0,
            "pan debugName {debug_name:?} not found in mounted scene"
        );
        let pack = |id: u32, x: u32, y: u32| -> u32 {
            ((id & 0xff) << 18) | ((y & 0x1ff) << 9) | (x & 0x1ff)
        };
        let n = steps.max(2);
        for i in 0..=n {
            let x = (x0 as f64 + (x1 as f64 - x0 as f64) * (i as f64 / n as f64)).round() as u32;
            let y = (y0 as f64 + (y1 as f64 - y0 as f64) * (i as f64 / n as f64)).round() as u32;
            self.run_touch_tick(0, Some((pack(contact_id, x, y), nid)));
        }
        self.run_touch_tick(0, None);
    }

    fn press_nth_debug_name(&mut self, debug_name: &str, idx: usize) -> bool {
        let script = format!(
            "(() => {{ const a = globalThis.ui.__pui_driver.findAllByDebugName({debug_name:?}); return a.length > {idx} ? a[{idx}] : 0; }})()"
        );
        let nid = val_i32(&self.context.eval(&script).unwrap());
        if nid > 0 {
            self.run_tick(0, Some(nid));
            self.run_tick(0, None);
            true
        } else {
            self.run_tick(0, None);
            false
        }
    }

    fn input_text(&mut self, debug_name: &str, text: &str) {
        let nid = self.find_debug_node(debug_name);
        assert!(nid > 0, "TextInput debugName {debug_name:?} not found");
        let script = format!("globalThis.ui.__pui_driver.fireEvent({nid}, 9, {text:?}, 0)");
        self.context.eval(&script).unwrap();
        self.run_tick(0, None);
    }

    fn deliver(&mut self, req_id: i32, ok: bool, val_js_lit: &str) {
        let script = format!("globalThis.__mounted_pui_app.deliver({req_id}, {ok}, {val_js_lit})");
        self.context.eval(&script).unwrap();
        let _ = (&self.deliver_fn, self.next_wake);
    }
}

// ============================================================================
// Virtual File Compilation Helpers
// ============================================================================

fn build_virtual_single(src: &str) -> Result<UiBuildProducts, Vec<UiDiagnostic>> {
    let mut files = BTreeMap::new();
    let entry = PathBuf::from("/virtual/app.tsx");
    files.insert(entry.clone(), src.to_owned());
    let mut opts = UiBuildOptions::default();
    opts.check.virtual_files = Some(files);
    build_ui_entry(&entry, &opts)
}

fn build_virtual_files(
    entry_rel: &str,
    entries: &[(&str, &str)],
    mut opts: UiBuildOptions,
) -> Result<UiBuildProducts, Vec<UiDiagnostic>> {
    let mut files = BTreeMap::new();
    for (p, content) in entries {
        files.insert(PathBuf::from(p), (*content).to_owned());
    }
    opts.check.virtual_files = Some(files);
    build_ui_entry(Path::new(entry_rel), &opts)
}

fn build_virtual_reference_single(src: &str) -> Result<UiBuildProducts, Vec<UiDiagnostic>> {
    let mut files = BTreeMap::new();
    let entry = PathBuf::from("/virtual/app.tsx");
    files.insert(entry.clone(), src.to_owned());
    let mut opts = UiBuildOptions::default();
    opts.check.virtual_files = Some(files);
    build_ui_reference_entry(&entry, &opts)
}

fn check_virtual_single(src: &str) -> Vec<UiDiagnostic> {
    let mut files = BTreeMap::new();
    let entry = PathBuf::from("/virtual/app.tsx");
    files.insert(entry.clone(), src.to_owned());
    let opts = UiCheckOptions {
        virtual_files: Some(files),
        ..UiCheckOptions::default()
    };
    check_ui_entry(&entry, &opts)
}

fn assert_has_diag_code(diags: &[UiDiagnostic], code: &str) -> UiDiagnostic {
    diags
        .iter()
        .find(|d| d.code == code)
        .cloned()
        .unwrap_or_else(|| {
            panic!("Expected diagnostic `{code}`, but got: {diags:#?}");
        })
}

fn assert_clean_check(src: &str) {
    let diags = check_virtual_single(src);
    let errors: Vec<_> = diags
        .iter()
        .filter(|d| d.severity == UiSeverity::Error)
        .collect();
    assert!(
        errors.is_empty(),
        "Expected clean check with zero errors, got: {errors:#?}"
    );
}

// ============================================================================
// 1. End-to-End Application, Protocol v1, Incremental O(1) Patch & Report Tests
// ============================================================================

#[test]
fn counter_app_builds_mounts_and_patches_with_zero_steady_state_node_allocations() {
    let src = r#"
import { defineApp, tx, View, Text, type Draft, type Focus } from "perceus-ui";

interface Model {
  count: number;
  stepSize: number;
}

function init(): Model {
  return { stepSize: 2, count: 10 };
}

const increment = tx((d: Draft<Model>) => {
  d.count = d.count + d.stepSize;
});

const reset = tx((d: Draft<Model>) => {
  d.count = 0;
});

function CounterView(m: Focus<Model>) {
  return (
    <View class="flex flex-col items-center p-4 gap-2 bg-slate-900">
      <Text class="text-2xl font-bold text-white">{`Count: ${m.count}`}</Text>
      <View class="flex flex-row gap-2">
        <View class="px-4 py-2 rounded bg-blue-600 focus:border-2 active:opacity-80" focusable debugName="inc" onPress={() => increment(m)}>
          <Text class="text-white">+</Text>
        </View>
        <View class="px-4 py-2 rounded bg-slate-700" debugName="rst" onPress={() => reset(m)}>
          <Text class="text-white">Reset</Text>
        </View>
      </View>
    </View>
  );
}

export default defineApp({ init, view: CounterView });
"#;

    let products = build_virtual_single(src).expect("Counter app should compile cleanly");
    assert!(!products.oxc_bytes.is_empty());
    assert!(products.styles_json.contains("\"version\":1"));
    assert!(products.build_report.perceus_qualified_functions >= 3);

    // Inspect products (`qjsc ui inspect`)
    let inspect = inspect_ui_products(
        &products.oxc_bytes,
        Some(&products.styles_json),
        Some(&products.app_manifest_json),
    )
    .expect("inspect_ui_products");
    assert!(inspect.oxc_valid);
    assert!(inspect.styles_json_valid);
    assert_eq!(inspect.styles_json_version, 1);
    assert_eq!(inspect.transaction_count, 2);
    assert!(inspect.to_json().contains("\"stylesJsonVersion\":1"));
    assert!(products.build_report.to_json().contains("\"transactions\""));
    assert!(
        products
            .build_report
            .to_human_string()
            .contains("Perceus-UI Build Report")
    );

    // Mount and drive via Protocol v1 headless host
    let mut host = HeadlessProtocolHost::mount(&products.oxc_bytes, None);
    assert_eq!(host.visible_text(), "Count: 10 | + | Reset");
    // Notice `init()` wrote `{ stepSize: 2, count: 10 }` out of interface order, and compiler
    // reordered keys to `{ count: 10, stepSize: 2 }` to match `interface Model` for `PackedStruct`!
    assert_eq!(host.encode_model(), r#"{"count":10,"stepSize":2}"#);

    host.reset_counters();
    host.press_debug_name("inc");
    assert_eq!(host.visible_text(), "Count: 12 | + | Reset");
    assert_eq!(host.encode_model(), r#"{"count":12,"stepSize":2}"#);
    let c = host.counters();
    assert_eq!(
        c.nodes_created, 0,
        "steady-state increment must create 0 nodes"
    );
    assert_eq!(c.nodes_destroyed, 0);
    assert_eq!(c.text_calls, 1, "only the count Text node may be updated");

    host.press_debug_name("rst");
    assert_eq!(host.visible_text(), "Count: 0 | + | Reset");
    assert_eq!(host.encode_model(), r#"{"count":0,"stepSize":2}"#);
}

#[test]
fn multi_module_todo_app_with_ports_local_state_and_o1_dirty_row_patching() {
    let ports_ts = r#"
import { port, command, request } from "perceus-ui";

export const Kv = port("data.kv", {
  put: command<[key: string, value: string]>(),
  get: request<[key: string], string | null>(),
});
"#;

    let model_ts = r#"
export interface Todo {
  id: number;
  title: string;
  done: boolean;
}

export interface Model {
  items: Todo[];
  nextId: number;
}
"#;

    let app_tsx = r#"
import {
  defineApp, tx, local, count, encode, decode,
  View, Text, TextInput, Show, For,
  type Draft, type Focus, type Fx, type Result
} from "perceus-ui";
import { Kv } from "./ports";
import { type Todo, type Model } from "./model";

function init(): Model {
  return {
    items: [
      { id: 1, title: "buy milk", done: false },
      { id: 2, title: "write compiler", done: false },
      { id: 3, title: "ship v1", done: false },
    ],
    nextId: 4,
  };
}

const toggle = tx((t: Draft<Todo>) => {
  t.done = !t.done;
});

const add = tx((m: Draft<Model>, title: string, fx: Fx) => {
  const s = title.trim();
  if (s.length === 0) return;
  m.items.push({ id: m.nextId, title: s, done: false });
  m.nextId += 1;
  fx.send(Kv.put("todos", encode(m.items)));
});

const remove = tx((m: Draft<Model>, id: number) => {
  for (let i = 0; i < m.items.length; i++) {
    if (m.items[i].id === id) {
      m.items.splice(i, 1);
      return;
    }
  }
});

const loadSaved = tx((m: Draft<Model>, fx: Fx) => {
  fx.request(Kv.get("todos"), (r) => onLoaded(m, r));
});

const onLoaded = tx((m: Draft<Model>, r: Result<string | null>) => {
  if (r.ok && r.value !== null) {
    m.items = decode<Todo[]>(r.value);
  }
});

function Row(props: { item: Focus<Todo>; onRemove: () => void }) {
  return (
    <View
      debugName="todo-row"
      class={props.item.done ? "flex flex-row p-2 bg-emerald-800" : "flex flex-row p-2 bg-slate-800"}
      onPress={() => toggle(props.item)}
    >
      <Text class="text-sm text-white">{props.item.title}</Text>
      <View class="p-1 bg-red-700" debugName="todo-del" onPress={props.onRemove}>
        <Text class="text-xs text-white">Delete</Text>
      </View>
    </View>
  );
}

function TodoView(m: Focus<Model>) {
  const ui = local({ draft: "" });
  const left = count(m.items, (t) => !t.done);
  return (
    <View class="flex flex-col p-4 gap-2 bg-slate-950">
      <Text class="text-xl font-bold text-white">{`To do · ${left} left`}</Text>
      <TextInput
        class="p-2 border rounded bg-slate-900 text-white"
        debugName="todo-input"
        value={ui.draft}
        onInput={(s) => { ui.draft = s; }}
      />
      <View
        class="p-2 rounded bg-blue-600"
        debugName="todo-submit"
        onPress={() => { add(m, ui.draft); ui.draft = ""; }}
      >
        <Text class="text-white">Add</Text>
      </View>
      <View class="p-2 rounded bg-indigo-600" debugName="todo-load" onPress={() => loadSaved(m)}>
        <Text class="text-white">Load</Text>
      </View>
      <Show when={m.items.length > 0} fallback={<Text class="text-slate-500">Nothing yet</Text>}>
        <For each={m.items} key={(t) => t.id}>
          {(item) => <Row item={item} onRemove={() => remove(m, item.id)} />}
        </For>
      </Show>
    </View>
  );
}

export default defineApp({ init, view: TodoView });
"#;

    let products = build_virtual_files(
        "/app/todo.tsx",
        &[
            ("/app/ports.ts", ports_ts),
            ("/app/model.ts", model_ts),
            ("/app/todo.tsx", app_tsx),
        ],
        UiBuildOptions::default(),
    )
    .expect("Multi-module Todo app must compile cleanly");

    assert_eq!(products.build_report.required_capabilities, vec!["data.kv"]);

    let port_setup = r#"
globalThis.__kv_puts = [];
globalThis.__kv_reqs = [];
globalThis.ui.__pui_ports["data.kv"] = {
  put(key, val) { globalThis.__kv_puts.push([key, val]); },
  get(reqId, key) { globalThis.__kv_reqs.push([reqId, key]); },
};
"#;
    let mut host = HeadlessProtocolHost::mount(&products.oxc_bytes, Some(port_setup));
    assert!(host.visible_text().contains("To do · 3 left"));
    assert!(host.visible_text().contains("buy milk"));

    // 1. Toggle row 1 ("write compiler"): verify O(1) dirty-row patch!
    host.reset_counters();
    assert!(host.press_nth_debug_name("todo-row", 1));
    assert!(host.visible_text().contains("To do · 2 left"));
    let c_toggle = host.counters();
    assert_eq!(
        c_toggle.nodes_created, 0,
        "toggling one row must allocate 0 nodes"
    );
    assert_eq!(c_toggle.nodes_destroyed, 0);
    assert_eq!(
        c_toggle.style_calls, 1,
        "only the single dirty row's style should change"
    );

    // 2. Type into `local({ draft })` TextInput and submit `add(m, ui.draft)` -> emits `Kv.put` command!
    host.input_text("todo-input", "  test perceus  ");
    host.press_debug_name("todo-submit");
    assert!(host.visible_text().contains("To do · 3 left"));
    assert!(
        host.visible_text().contains("test perceus"),
        "expected 'test perceus' in visible_text, got: {:?}, model: {}",
        host.visible_text(),
        host.encode_model()
    );
    let put_count = val_i32(&host.context.eval("globalThis.__kv_puts.length").unwrap());
    assert_eq!(
        put_count, 1,
        "add transaction must emit one Kv.put command in post()"
    );

    // 3. Test `fx.request(Kv.get("todos"), ...)` + `app.deliver(reqId, true, json)`!
    host.press_debug_name("todo-load");
    let req_id = val_i32(&host.context.eval("globalThis.__kv_reqs[0][0]").unwrap());
    host.deliver(
        req_id,
        true,
        r#""[{\"id\":99,\"title\":\"from-kv\",\"done\":false}]""#,
    );
    host.run_tick(0, None);
    assert!(host.visible_text().contains("To do · 1 left"));
    assert!(host.visible_text().contains("from-kv"));
}

#[test]
fn navigation_stack_discriminated_union_keep_alive_workspace_buffer_subs_and_checkpoint_recovery() {
    let src = r#"
import {
  defineApp, tx, local, buffer,
  View, Text, Show, Portal, Defer, ErrorBoundary, Index,
  type Draft, type Focus, type Sub
} from "perceus-ui";
import { type Nav, createNav, push, pop, depth, Stack } from "perceus-ui/nav";

type Route =
  | { page: "home" }
  | { page: "detail"; itemId: number };

const spectrum = buffer(Float32Array, 4);

interface Model {
  nav: Nav<Route>;
  ticks: number;
  running: boolean;
  modalOpen: boolean;
  explodeStep: boolean;
}

function init(): Model {
  return {
    nav: createNav<Route>({ page: "home" }),
    ticks: 0,
    running: true,
    modalOpen: false,
    explodeStep: false,
  };
}

const openDetail = tx((m: Draft<Model>, id: number) => {
  push(m.nav, { page: "detail", itemId: id });
});

const goHome = tx((m: Draft<Model>) => {
  pop(m.nav);
});

const onTimerTick = tx((m: Draft<Model>) => {
  m.ticks += 1;
  spectrum[0] = m.ticks * 10;
});

const toggleModal = tx((m: Draft<Model>) => {
  m.modalOpen = !m.modalOpen;
});

const faultyStep = tx((m: Draft<Model>) => {
  m.ticks = 9999;
  spectrum[0] = 9999;
  throw new Error("simulated step crash");
});

function KeepAliveCounter() {
  const ui = local({ hits: 0 });
  return (
    <View debugName="ka-btn" onPress={() => { ui.hits = ui.hits + 1; }}>
      <Text>{`ka=${ui.hits}`}</Text>
    </View>
  );
}

function PageView(props: { m: Focus<Model>; route: Focus<Route> }) {
  const { m, route } = props;
  switch (route.page) {
    case "home":
      return (
        <View class="flex flex-col p-2">
          <Text>{`home ticks=${m.ticks}`}</Text>
          <View debugName="go-detail" onPress={() => openDetail(m, 42)}><Text>Open42</Text></View>
        </View>
      );
    case "detail":
      return (
        <View class="flex flex-col p-2">
          <Text>{`detail id=${route.itemId}`}</Text>
          <View debugName="go-home" onPress={() => goHome(m)}><Text>Back</Text></View>
        </View>
      );
  }
}

function AppView(m: Focus<Model>) {
  return (
    <View class="flex flex-col p-2">
      <Stack nav={m.nav}>
        {(route) => <PageView m={m} route={route} />}
      </Stack>
      <Show when={depth(m.nav) === 1} keepAlive>
        <KeepAliveCounter />
      </Show>
      <Index each={spectrum}>
        {(val, i) => <Text>{`b${i}=${val}`}</Text>}
      </Index>
      <Defer>
        <Text>deferred-ready</Text>
      </Defer>
      <Show when={m.modalOpen}>
        <Portal>
          <Text>portal-overlay</Text>
        </Portal>
      </Show>
      <ErrorBoundary fallback={<Text>eb-fallback</Text>}>
        <Text>eb-ok</Text>
      </ErrorBoundary>
      <View debugName="btn-modal" onPress={() => toggleModal(m)}><Text>Modal</Text></View>
      <View debugName="btn-crash" onPress={() => faultyStep(m)}><Text>Crash</Text></View>
    </View>
  );
}

function subscriptions(m: Focus<Model>, sub: Sub) {
  sub.button("A", () => toggleModal(m));
  if (m.running) {
    sub.every(50, () => onTimerTick(m));
  }
}

export default defineApp({ init, view: AppView, subscriptions });
"#;

    let products =
        build_virtual_single(src).expect("Navigation + subscriptions app should compile");
    let mut host = HeadlessProtocolHost::mount(&products.oxc_bytes, None);

    // Frame 0: `<Defer>` has not mounted its child yet; `<Stack>` renders `"home"`
    assert!(host.visible_text().contains("home ticks=0"));
    assert!(host.visible_text().contains("ka=0"));
    assert!(!host.visible_text().contains("deferred-ready"));

    // Frame 1: `<Defer>` mounts on tick 1!
    host.run_tick(0, None);
    assert!(host.visible_text().contains("deferred-ready"));

    // Mutate `KeepAliveCounter` local state (`ka=0 -> ka=1`), navigate to `"detail"` (detaching `keepAlive` branch),
    // then navigate back to `"home"` and verify `ka=1` survived!
    host.press_debug_name("ka-btn");
    assert!(host.visible_text().contains("ka=1"));
    host.press_debug_name("go-detail");
    assert!(host.visible_text().contains("detail id=42"));
    assert!(
        !host.visible_text().contains("ka=1"),
        "detached keepAlive branch must not be in active scene tree"
    );
    host.press_debug_name("go-home");
    assert!(
        host.visible_text().contains("ka=1"),
        "reattached keepAlive branch must preserve its local state"
    );

    // Advance virtual clock past 50ms (`tick = 6` at 60Hz -> 100ms): `sub.every(50, ...)` fires `onTimerTick`
    // and updates both `m.ticks` AND `spectrum[0]` in `<Index>`!
    while host.tick <= 8 {
        host.run_tick(0, None);
    }
    assert!(
        host.visible_text().contains("home ticks=1")
            || host.visible_text().contains("home ticks=2")
    );
    assert!(host.visible_text().contains("b0=10") || host.visible_text().contains("b0=20"));

    // Physical button `"A"` (`BTN.LTRIGGER = 0x0100`) triggers `sub.button("A", () => toggleModal(m))` -> mounts `<Portal>`!
    host.run_tick(0x0100, None);
    assert!(host.visible_text().contains("portal-overlay"));

    // Refresh checkpoint, then trigger `faultyStep` which mutates `m.ticks = 9999`, `spectrum[0] = 9999`, and throws!
    // Verify `app.recover` restores BOTH the model AND `spectrum` numeric workspace buffer from the checkpoint!
    let _: Value = host.context.borrow_linear(&host.checkpoint_fn, ()).unwrap();
    let saved_json = host.encode_model();
    host.press_debug_name("btn-crash");
    assert_eq!(
        host.encode_model(),
        saved_json,
        "failed transaction must roll back model to last checkpoint"
    );
    assert!(
        !host.visible_text().contains("9999"),
        "failed transaction must roll back numeric workspace buffer from checkpoint"
    );
}

#[test]
fn host_encoding_direct_and_command_buffer_produce_identical_scenes() {
    let case = generate_random_ui_case(7);
    let mut files = BTreeMap::new();
    let entry = PathBuf::from("/virtual/app.tsx");
    files.insert(entry.clone(), case.source_tsx);

    let mut direct_opts = UiBuildOptions::default();
    direct_opts.check.virtual_files = Some(files.clone());
    direct_opts.host_encoding = HostEncoding::Direct;
    let direct_prod = build_ui_entry(&entry, &direct_opts).expect("Direct build");

    let mut cmd_opts = UiBuildOptions::default();
    cmd_opts.check.virtual_files = Some(files);
    cmd_opts.host_encoding = HostEncoding::CommandBuffer;
    let cmd_prod = build_ui_entry(&entry, &cmd_opts).expect("CommandBuffer build");

    let mut h_direct = HeadlessProtocolHost::mount(&direct_prod.oxc_bytes, None);
    let mut h_cmd = HeadlessProtocolHost::mount(&cmd_prod.oxc_bytes, None);
    assert_eq!(h_direct.scene_checksum(), h_cmd.scene_checksum());

    for step in &case.steps {
        match step {
            RandomUiStep::PressDebugName(name) => {
                h_direct.press_debug_name(name);
                h_cmd.press_debug_name(name);
            }
            RandomUiStep::PressRowSlot(idx) => {
                h_direct.press_nth_debug_name("row-item", *idx);
                h_cmd.press_nth_debug_name("row-item", *idx);
            }
            RandomUiStep::AdvanceTicks(n) => {
                for _ in 0..*n {
                    h_direct.run_tick(0, None);
                    h_cmd.run_tick(0, None);
                }
            }
        }
        assert_eq!(
            h_direct.scene_checksum(),
            h_cmd.scene_checksum(),
            "Direct vs CommandBuffer scene mismatch"
        );
    }
}

// ============================================================================
// 2. Exhaustive Accepted & Rejected Tests for Every Diagnostic (`PUI1xx`..`PUI8xx`)
// ============================================================================

#[test]
fn diagnostics_pui1xx_model_types_and_ownership() {
    // PUI101: optional field `x?: number` rejected with fix `x: number | null`; nullable accepted
    let bad_101 = r#"
import { defineApp, Text, type Focus } from "perceus-ui";
interface Model { name?: string; }
function init(): Model { return { name: "a" }; }
function V(m: Focus<Model>) { return <Text>{m.name}</Text>; }
export default defineApp({ init, view: V });
"#;
    let d101 = assert_has_diag_code(&check_virtual_single(bad_101), "PUI101");
    assert_eq!(d101.span.start_line, 3);
    assert!(
        d101.fix
            .as_ref()
            .is_some_and(|f| f.replacement.contains("| null"))
    );
    assert!(d101.format_human(Some(bad_101)).contains("error[PUI101]"));
    assert!(diagnostics_to_json(&[d101]).contains("\"code\":\"PUI101\""));

    let good_101 = r#"
import { defineApp, Text, type Focus } from "perceus-ui";
interface Model { name: string | null; }
function init(): Model { return { name: null }; }
function V(m: Focus<Model>) { return <Text>{m.name === null ? "none" : m.name}</Text>; }
export default defineApp({ init, view: V });
"#;
    assert_clean_check(good_101);

    // PUI102: > 64 fields in an interface
    let mut fields65 = String::new();
    let mut init65 = String::new();
    for i in 0..65 {
        fields65.push_str(&format!("f{i}: number; "));
        if i > 0 {
            init65.push_str(", ");
        }
        init65.push_str(&format!("f{i}: 0"));
    }
    let bad_102 = format!(
        "import {{ defineApp, Text, type Focus }} from \"perceus-ui\";\ninterface Model {{ {fields65} }}\nfunction init(): Model {{ return {{ {init65} }}; }}\nfunction V(m: Focus<Model>) {{ return <Text>{{m.f0}}</Text>; }}\nexport default defineApp({{ init, view: V }});"
    );
    assert_has_diag_code(&check_virtual_single(&bad_102), "PUI102");

    // PUI103: `Map` / `Set` / `Date` / `RegExp` / function in model
    let bad_103 = r#"
import { defineApp, Text, type Focus } from "perceus-ui";
interface Model { cache: Map<string, number>; }
function init(): Model { return { cache: new Map() }; }
function V(_m: Focus<Model>) { return <Text>x</Text>; }
export default defineApp({ init, view: V });
"#;
    assert_has_diag_code(&check_virtual_single(bad_103), "PUI103");

    // PUI104: index signature / `any` / `unknown` in model
    let bad_104 = r#"
import { defineApp, Text, type Focus } from "perceus-ui";
interface Model { [key: string]: number; }
function init(): Model { return {}; }
function V(_m: Focus<Model>) { return <Text>x</Text>; }
export default defineApp({ init, view: V });
"#;
    assert_has_diag_code(&check_virtual_single(bad_104), "PUI104");

    // PUI105: tuple in model -> suggest named interface
    let bad_105 = r#"
import { defineApp, Text, type Focus } from "perceus-ui";
interface Model { coords: [number, number]; }
function init(): Model { return { coords: [1, 2] }; }
function V(_m: Focus<Model>) { return <Text>x</Text>; }
export default defineApp({ init, view: V });
"#;
    assert_has_diag_code(&check_virtual_single(bad_105), "PUI105");

    // PUI107: typed array in model -> suggest top-level `buffer(...)`
    let bad_107 = r#"
import { defineApp, Text, type Focus } from "perceus-ui";
interface Model { samples: Float32Array; }
function init(): Model { return { samples: new Float32Array(8) }; }
function V(_m: Focus<Model>) { return <Text>x</Text>; }
export default defineApp({ init, view: V });
"#;
    assert_has_diag_code(&check_virtual_single(bad_107), "PUI107");

    let good_107 = r#"
import { defineApp, buffer, Text, type Focus } from "perceus-ui";
const samples = buffer(Float32Array, 8);
interface Model { count: number; }
function init(): Model { return { count: 0 }; }
function V(m: Focus<Model>) { return <Text>{`${m.count}:${samples[0]}`}</Text>; }
export default defineApp({ init, view: V });
"#;
    assert_clean_check(good_107);

    // PUI110: non-scalar object assigned to two places without `clone(...)`
    let bad_110 = r#"
import { defineApp, Text, type Focus } from "perceus-ui";
interface Box { v: number; }
interface Model { a: Box; b: Box; }
function init(): Model {
  const shared: Box = { v: 1 };
  return { a: shared, b: shared };
}
function V(m: Focus<Model>) { return <Text>{m.a.v + m.b.v}</Text>; }
export default defineApp({ init, view: V });
"#;
    assert_has_diag_code(&check_virtual_single(bad_110), "PUI110");

    let good_110 = r#"
import { defineApp, clone, Text, type Focus } from "perceus-ui";
interface Box { v: number; }
interface Model { a: Box; b: Box; }
function init(): Model {
  const shared: Box = { v: 1 };
  return { a: shared, b: clone(shared) };
}
function V(m: Focus<Model>) { return <Text>{m.a.v + m.b.v}</Text>; }
export default defineApp({ init, view: V });
"#;
    assert_clean_check(good_110);

    // PUI120: `JSON.stringify`, `Object.keys`, `for..in`, `delete` on model
    let bad_120 = r#"
import { defineApp, Text, type Focus } from "perceus-ui";
interface Model { v: number; }
function init(): Model { return { v: 1 }; }
function V(m: Focus<Model>) { return <Text>{JSON.stringify(m)}</Text>; }
export default defineApp({ init, view: V });
"#;
    assert_has_diag_code(&check_virtual_single(bad_120), "PUI120");

    let good_120 = r#"
import { defineApp, encode, Text, type Focus } from "perceus-ui";
interface Model { v: number; }
function init(): Model { return { v: 1 }; }
function V(m: Focus<Model>) { return <Text>{encode(m)}</Text>; }
export default defineApp({ init, view: V });
"#;
    assert_clean_check(good_120);
    // PUI130 Note: unsaveable value (`Map`) inside `Shared<T>` produces a Note (never fails strict).
    let note_130 = r#"
import { defineApp, share, Text, type Focus, type Shared } from "perceus-ui";
interface Model { cache: Shared<Map<string, number>>; }
function init(): Model { return { cache: share(new Map()) }; }
function V(_m: Focus<Model>) { return <Text>x</Text>; }
export default defineApp({ init, view: V });
"#;
    let d130 = assert_has_diag_code(&check_virtual_single(note_130), "PUI130");
    assert_eq!(d130.kind, UiDiagnosticKind::Note);
    assert_eq!(d130.severity, UiSeverity::Note);
}

#[test]
fn diagnostics_pui2xx_transactions() {
    // Revised D17/D20: PUI201 (inline `tx`), PUI214 (`Date.now()`), and PUI220 (nested args) are withdrawn.
    let allowed_2xx = r#"
import { defineApp, tx, View, Text, type Draft, type Focus } from "perceus-ui";
interface Model { n: number; t: number; }
function init(): Model { return { n: 0, t: 0 }; }
const setNested = tx((d: Draft<Model>, arg: { nested: { v: number } }) => {
  d.n = arg.nested.v;
  d.t = Date.now();
});
function V(m: Focus<Model>) {
  return <View debugName="go" onPress={() => setNested(m, { nested: { v: 7 } })}><Text>{m.n}</Text></View>;
}
export default defineApp({ init, view: V });
"#;
    let diags_2xx = check_virtual_single(allowed_2xx);
    assert!(
        !diags_2xx
            .iter()
            .any(|d| matches!(d.code.as_str(), "PUI201" | "PUI214" | "PUI220" | "PUI221")),
        "withdrawn codes must not fire: {diags_2xx:#?}"
    );

    // PUI210: `try` / `catch` inside `tx` (Finding)
    let bad_210 = r#"
import { defineApp, tx, View, Text, type Draft, type Focus } from "perceus-ui";
interface Model { n: number; }
function init(): Model { return { n: 0 }; }
const bump = tx((d: Draft<Model>) => {
  try { d.n += 1; } catch (_e) { d.n = 0; }
});
function V(m: Focus<Model>) { return <View onPress={() => bump(m)}><Text>{m.n}</Text></View>; }
export default defineApp({ init, view: V });
"#;
    let d210 = assert_has_diag_code(&check_virtual_single(bad_210), "PUI210");
    assert_eq!(d210.kind, UiDiagnosticKind::Finding);

    // PUI211: `async` transaction (Error)
    let bad_211 = r#"
import { defineApp, tx, View, Text, type Draft, type Focus } from "perceus-ui";
interface Model { n: number; }
function init(): Model { return { n: 0 }; }
const bump = tx(async (d: Draft<Model>) => { d.n += 1; });
function V(m: Focus<Model>) { return <View onPress={() => bump(m)}><Text>{m.n}</Text></View>; }
export default defineApp({ init, view: V });
"#;
    let d211 = assert_has_diag_code(&check_virtual_single(bad_211), "PUI211");
    assert_eq!(d211.kind, UiDiagnosticKind::Error);

    // PUI212: `Draft` captured by closure inside `tx` (Finding)
    let bad_212 = r#"
import { defineApp, tx, View, Text, type Draft, type Focus } from "perceus-ui";
interface Model { n: number; }
function init(): Model { return { n: 0 }; }
const bump = tx((d: Draft<Model>) => {
  const f = () => { d.n += 1; };
  f();
});
function V(m: Focus<Model>) { return <View onPress={() => bump(m)}><Text>{m.n}</Text></View>; }
export default defineApp({ init, view: V });
"#;
    let d212 = assert_has_diag_code(&check_virtual_single(bad_212), "PUI212");
    assert_eq!(d212.kind, UiDiagnosticKind::Finding);

    // PUI213: native materializing `.map(...)` on draft array (Finding; runs via copy-fallback in permissive mode!)
    let bad_213 = r#"
import { defineApp, tx, View, Text, type Draft, type Focus } from "perceus-ui";
interface Model { nums: number[]; }
function init(): Model { return { nums: [1, 2] }; }
const doubleAll = tx((d: Draft<Model>) => {
  d.nums = d.nums.map((x) => x * 2);
});
function V(m: Focus<Model>) { return <View debugName="dbl" onPress={() => doubleAll(m)}><Text>{`${m.nums[0]},${m.nums[1]}`}</Text></View>; }
export default defineApp({ init, view: V });
"#;
    let d213 = assert_has_diag_code(&check_virtual_single(bad_213), "PUI213");
    assert_eq!(d213.kind, UiDiagnosticKind::Finding);
    let mut perm_213 = UiBuildOptions::default();
    perm_213.check.strict_mode = false;
    let built_213 = build_virtual_files("/app/a.tsx", &[("/app/a.tsx", bad_213)], perm_213)
        .expect("permissive build must compile PUI213 via per-tx copy fallback");
    assert_eq!(built_213.build_report.backend, "optimized");
    assert!(
        built_213
            .build_report
            .transactions
            .iter()
            .any(|t| t.shapes_emitted.iter().any(|s| s == "copy-fallback")),
        "expected copy-fallback tx status: {:#?}",
        built_213.build_report.transactions
    );
    let mut h_213 = HeadlessProtocolHost::mount(&built_213.oxc_bytes, None);
    assert_eq!(h_213.visible_text(), "1,2");
    h_213.press_debug_name("dbl");
    assert_eq!(h_213.visible_text(), "2,4");

    let good_flat = r#"
import { defineApp, tx, View, Text, type Draft, type Focus } from "perceus-ui";
interface Model { n: number; tag: string; }
function init(): Model { return { n: 0, tag: "init" }; }
const setFlat = tx((d: Draft<Model>, payload: { amount: number; label: string }) => {
  d.n = payload.amount;
  d.tag = payload.label;
});
function V(m: Focus<Model>) {
  return <View debugName="go" onPress={() => setFlat(m, { amount: 77, label: "ok" })}><Text>{`${m.tag}:${m.n}`}</Text></View>;
}
export default defineApp({ init, view: V });
"#;
    let prod_flat = build_virtual_single(good_flat).expect("Flat record tx argument must compile");
    let mut host_flat = HeadlessProtocolHost::mount(&prod_flat.oxc_bytes, None);
    host_flat.press_debug_name("go");
    assert_eq!(host_flat.visible_text(), "ok:77");
}

#[test]
fn diagnostics_pui3xx_views_and_pui4xx_handlers() {
    // PUI301 (Note): view reads untracked state (mutable module `let` or `Math.random()`)
    let note_301 = r#"
import { defineApp, Text, type Focus } from "perceus-ui";
let untracked = 1;
interface Model { n: number; }
function init(): Model { return { n: 0 }; }
function V(m: Focus<Model>) { return <Text>{m.n + untracked}</Text>; }
export default defineApp({ init, view: V });
"#;
    let d301 = assert_has_diag_code(&check_virtual_single(note_301), "PUI301");
    assert_eq!(d301.kind, UiDiagnosticKind::Note);
    assert_eq!(d301.severity, UiSeverity::Note);

    // PUI310 (Finding): model array `.filter(...)` in view
    let bad_310 = r#"
import { defineApp, View, Text, type Focus } from "perceus-ui";
interface Item { id: number; name: string; }
interface Model { items: Item[]; }
function init(): Model { return { items: [] }; }
function V(m: Focus<Model>) {
  const sub = m.items.filter((x) => x.id > 0);
  return <View><Text>{sub.length}</Text></View>;
}
export default defineApp({ init, view: V });
"#;
    let d310 = assert_has_diag_code(&check_virtual_single(bad_310), "PUI310");
    assert_eq!(d310.kind, UiDiagnosticKind::Finding);

    // PUI311 (Error): model array `.sort()` / `.reverse()` in view
    let bad_311 = r#"
import { defineApp, View, Text, type Focus } from "perceus-ui";
interface Item { id: number; }
interface Model { items: Item[]; }
function init(): Model { return { items: [] }; }
function V(m: Focus<Model>) {
  const s = m.items.sort();
  return <View><Text>{s.length}</Text></View>;
}
export default defineApp({ init, view: V });
"#;
    let d311 = assert_has_diag_code(&check_virtual_single(bad_311), "PUI311");
    assert_eq!(d311.kind, UiDiagnosticKind::Error);

    // PUI312 (Finding): JSX `{...props}` spread in view
    let bad_312 = r#"
import { defineApp, View, Text, type Focus } from "perceus-ui";
interface Model { n: number; }
function init(): Model { return { n: 0 }; }
function V(m: Focus<Model>) {
  const extra = { class: "p-2" };
  return <View {...extra}><Text>{m.n}</Text></View>;
}
export default defineApp({ init, view: V });
"#;
    let d312 = assert_has_diag_code(&check_virtual_single(bad_312), "PUI312");
    assert_eq!(d312.kind, UiDiagnosticKind::Finding);

    // PUI330 (Error): interface built as values (`items.map((it) => <Text>...</Text>)`) with `<For>` rewrite!
    let bad_330 = r#"
import { defineApp, View, Text, type Focus } from "perceus-ui";
interface Item { id: number; name: string; }
interface Model { items: Item[]; }
function init(): Model { return { items: [{ id: 1, name: "a" }] }; }
function V(m: Focus<Model>) {
  return <View>{m.items.map((it) => <Text>{it.name}</Text>)}</View>;
}
export default defineApp({ init, view: V });
"#;
    let d330 = assert_has_diag_code(&check_virtual_single(bad_330), "PUI330");
    assert_eq!(d330.kind, UiDiagnosticKind::Error);
    assert!(
        d330.fix
            .as_ref()
            .is_some_and(|f| f.replacement.contains("<For each={m.items}")),
        "expected mechanical <For> rewrite in PUI330 fix: {d330:#?}"
    );

    // Revised D20: PUI320 (non-scalar `local({...})`) and PUI401 (loop in handler) are WITHDRAWN!
    let allowed_320_401 = r#"
import { defineApp, local, tx, View, Text, type Draft, type Focus } from "perceus-ui";
interface Model { n: number; }
function init(): Model { return { n: 0 }; }
const inc = tx((d: Draft<Model>) => { d.n += 1; });
function V(m: Focus<Model>) {
  const ui = local({ list: [1, 2, 3] });
  return (
    <View onPress={() => { for (let i = 0; i < 3; i++) inc(m); }}>
      <Text>{m.n + ui.list.length}</Text>
    </View>
  );
}
export default defineApp({ init, view: V });
"#;
    let diags_320_401 = check_virtual_single(allowed_320_401);
    assert!(
        !diags_320_401
            .iter()
            .any(|d| matches!(d.code.as_str(), "PUI320" | "PUI401")),
        "withdrawn PUI320/PUI401 must not fire: {diags_320_401:#?}"
    );

    // PUI402: transaction dispatched directly inside view body
    let bad_402 = r#"
import { defineApp, tx, Text, type Draft, type Focus } from "perceus-ui";
interface Model { n: number; }
function init(): Model { return { n: 0 }; }
const inc = tx((d: Draft<Model>) => { d.n += 1; });
function V(m: Focus<Model>) {
  inc(m);
  return <Text>{m.n}</Text>;
}
export default defineApp({ init, view: V });
"#;
    assert_has_diag_code(&check_virtual_single(bad_402), "PUI402");

    // PUI403: handler prop invoked directly inside view body
    let bad_403 = r#"
import { defineApp, tx, View, Text, type Draft, type Focus } from "perceus-ui";
interface Model { n: number; }
function init(): Model { return { n: 0 }; }
const inc = tx((d: Draft<Model>) => { d.n += 1; });
function Child(props: { n: number; onAction: () => void }) {
  props.onAction();
  return <Text>{props.n}</Text>;
}
function V(m: Focus<Model>) {
  return <View><Child n={m.n} onAction={() => inc(m)} /></View>;
}
export default defineApp({ init, view: V });
"#;
    assert_has_diag_code(&check_virtual_single(bad_403), "PUI403");
}

#[test]
fn diagnostics_pui5xx_styles_pui6xx_effects_pui7xx_modules_and_pui8xx_budgets() {
    // PUI501: unsupported Tailwind variant `hover:`
    let bad_501 = r#"
import { defineApp, View, Text, type Focus } from "perceus-ui";
interface Model { n: number; }
function init(): Model { return { n: 0 }; }
function V(m: Focus<Model>) { return <View class="p-2 hover:bg-blue-500"><Text>{m.n}</Text></View>; }
export default defineApp({ init, view: V });
"#;
    assert_has_diag_code(&check_virtual_single(bad_501), "PUI501");

    // PUI502: unbounded dynamic template class AND > 256 `cx(...)` combinations
    let bad_502_tpl = r#"
import { defineApp, View, Text, type Focus } from "perceus-ui";
interface Model { n: number; }
function init(): Model { return { n: 2 }; }
function V(m: Focus<Model>) { return <View class={`p-${m.n}`}><Text>{m.n}</Text></View>; }
export default defineApp({ init, view: V });
"#;
    assert_has_diag_code(&check_virtual_single(bad_502_tpl), "PUI502");

    let bad_502_comb = r#"
import { defineApp, cx, View, Text, type Focus } from "perceus-ui";
interface Model { b: boolean; }
function init(): Model { return { b: true }; }
function V(m: Focus<Model>) {
  return (
    <View class={cx(
      m.b ? "p-1" : "p-2", m.b ? "m-1" : "m-2", m.b ? "gap-1" : "gap-2",
      m.b ? "w-1" : "w-2", m.b ? "h-1" : "h-2", m.b ? "top-1" : "top-2",
      m.b ? "left-1" : "left-2", m.b ? "right-1" : "right-2", m.b ? "bottom-1" : "bottom-2"
    )}>
      <Text>too-many</Text>
    </View>
  );
}
export default defineApp({ init, view: V });
"#;
    assert_has_diag_code(&check_virtual_single(bad_502_comb), "PUI502");

    // PUI503 (Error): unknown class checked against optional PocketJS vocabulary file suggests `"flex"`!
    let bad_503 = r#"
import { defineApp, View, Text, type Focus } from "perceus-ui";
interface Model { n: number; }
function init(): Model { return { n: 0 }; }
function V(m: Focus<Model>) { return <View class="flxe p-2"><Text>{m.n}</Text></View>; }
export default defineApp({ init, view: V });
"#;
    let mut vf503 = BTreeMap::new();
    vf503.insert(PathBuf::from("/v/a.tsx"), bad_503.to_owned());
    let vocab_opts = UiCheckOptions {
        virtual_files: Some(vf503),
        style_vocabulary: Some(StyleVocabulary::parse("flex\np-2\n").unwrap()),
        ..UiCheckOptions::default()
    };
    let d503 = assert_has_diag_code(
        &check_ui_entry(Path::new("/v/a.tsx"), &vocab_opts),
        "PUI503",
    );
    assert_eq!(d503.kind, UiDiagnosticKind::Error);
    assert!(
        d503.suggestion.contains("flex"),
        "expected closest suggestion `flex`, got: {}",
        d503.suggestion
    );
    assert!(d503.fix.as_ref().is_some_and(|f| {
        f.replacement == "flex" && &bad_503[f.span.start_byte..f.span.end_byte] == "flxe"
    }));

    // Revised D20: PUI601 (`fx.run(...)`) is WITHDRAWN (allowed even in strict mode)!
    let src_601 = r#"
import { defineApp, tx, View, Text, type Draft, type Focus, type Fx } from "perceus-ui";
interface Model { n: number; }
function init(): Model { return { n: 0 }; }
const go = tx((d: Draft<Model>, fx: Fx) => {
  d.n += 1;
  fx.run(() => {});
});
function V(m: Focus<Model>) { return <View onPress={() => go(m)}><Text>{m.n}</Text></View>; }
export default defineApp({ init, view: V });
"#;
    assert_clean_check(src_601);

    // PUI610 (Note): `sub.every` inside a loop without `{ key }` produces a Note (positional key),
    // while `{ key: i }` emits no note.
    let note_610 = r#"
import { defineApp, tx, Text, type Draft, type Focus, type Sub } from "perceus-ui";
interface Model { count: number; timers: number; }
function init(): Model { return { count: 0, timers: 2 }; }
const tick = tx((d: Draft<Model>) => { d.count += 1; });
function subs(m: Focus<Model>, sub: Sub) {
  for (let i = 0; i < m.timers; i++) {
    sub.every(100, () => tick(m));
  }
}
function V(m: Focus<Model>) { return <Text>{m.count}</Text>; }
export default defineApp({ init, view: V, subscriptions: subs });
"#;
    let d610 = assert_has_diag_code(&check_virtual_single(note_610), "PUI610");
    assert_eq!(d610.kind, UiDiagnosticKind::Note);
    assert_eq!(d610.severity, UiSeverity::Note);

    let good_610 = r#"
import { defineApp, tx, Text, type Draft, type Focus, type Sub } from "perceus-ui";
interface Model { count: number; timers: number; }
function init(): Model { return { count: 0, timers: 2 }; }
const tick = tx((d: Draft<Model>) => { d.count += 1; });
function subs(m: Focus<Model>, sub: Sub) {
  for (let i = 0; i < m.timers; i++) {
    sub.every(100, () => tick(m), { key: i });
  }
}
function V(m: Focus<Model>) { return <Text>{m.count}</Text>; }
export default defineApp({ init, view: V, subscriptions: subs });
"#;
    assert_clean_check(good_610);

    // PUI620: undeclared capability (`<Sprite />` or `port("m5.buzzer", ...)` when target doesn't allow it)
    let src_620 = r#"
import { defineApp, Sprite, type Focus } from "perceus-ui";
interface Model { tex: number; }
function init(): Model { return { tex: 0 }; }
function V(m: Focus<Model>) { return <Sprite src={m.tex} />; }
export default defineApp({ init, view: V });
"#;
    let mut vf620 = BTreeMap::new();
    vf620.insert(PathBuf::from("/v/s.tsx"), src_620.to_owned());
    let mut cap_opts = UiCheckOptions {
        allowed_capabilities: Some(BTreeSet::from(["data.kv".to_owned()])),
        virtual_files: Some(vf620.clone()),
        ..UiCheckOptions::default()
    };
    assert_has_diag_code(&check_ui_entry(Path::new("/v/s.tsx"), &cap_opts), "PUI620");

    cap_opts.allowed_capabilities = Some(BTreeSet::from(["ui.sprite".to_owned()]));
    cap_opts.virtual_files = Some(vf620);
    assert!(
        check_ui_entry(Path::new("/v/s.tsx"), &cap_opts)
            .iter()
            .all(|d| d.severity != UiSeverity::Error)
    );

    // Revised D20/D21: PUI701 is WITHDRAWN (module-level `let` allowed), cyclic imports are allowed,
    // PUI710 is unresolved import, PUI720 is non-literal `import(expr)`, PUI730 is missing device global Note!
    let unresolved_710 = r#"
import { defineApp, Text, type Focus } from "perceus-ui";
import { nope } from "./does-not-exist";
interface Model { n: number; }
function init(): Model { return { n: nope }; }
function V(m: Focus<Model>) { return <Text>{m.n}</Text>; }
export default defineApp({ init, view: V });
"#;
    let d710 = assert_has_diag_code(&check_virtual_single(unresolved_710), "PUI710");
    assert_eq!(d710.kind, UiDiagnosticKind::Error);

    // PUI720: computed dynamic `import(expr)` rejected (literal `import("./other")` is statically resolved)
    let bad_720 = r#"
import { defineApp, Text, type Focus } from "perceus-ui";
interface Model { n: number; }
function init(): Model { const modName = "./other"; const _p = import(modName); return { n: 0 }; }
function V(m: Focus<Model>) { return <Text>{m.n}</Text>; }
export default defineApp({ init, view: V });
"#;
    let d720 = assert_has_diag_code(&check_virtual_single(bad_720), "PUI720");
    assert_eq!(d720.kind, UiDiagnosticKind::Error);

    // PUI730 (Note): global not provided by the device (`document` / `eval`)
    let note_730 = r#"
import { defineApp, Text, type Focus } from "perceus-ui";
interface Model { n: number; }
function init(): Model { const _x = typeof document; return { n: _x.length }; }
function V(m: Focus<Model>) { return <Text>{m.n}</Text>; }
export default defineApp({ init, view: V });
"#;
    let d730 = assert_has_diag_code(&check_virtual_single(note_730), "PUI730");
    assert_eq!(d730.kind, UiDiagnosticKind::Note);
    assert_eq!(d730.severity, UiSeverity::Note);

    // PUI802: oversized >40-statement transaction auto-splits cleanly, while unsplittable >600-node single expr emits PUI802!
    let mut stmts45 = String::new();
    for _ in 0..45 {
        stmts45.push_str("  d.n = d.n + 1;\n");
    }
    let split_ok_src = format!(
        "import {{ defineApp, tx, View, Text, type Draft, type Focus }} from \"perceus-ui\";\ninterface Model {{ n: number; }}\nfunction init(): Model {{ return {{ n: 0 }}; }}\nconst bigTx = tx((d: Draft<Model>) => {{\n{stmts45}}});\nfunction V(m: Focus<Model>) {{ return <View debugName=\"big\" onPress={{() => bigTx(m)}}><Text>{{m.n}}</Text></View>; }}\nexport default defineApp({{ init, view: V }});"
    );
    let split_prod = build_virtual_single(&split_ok_src).expect("45-stmt tx should auto-split");
    assert_eq!(split_prod.build_report.split_functions.len(), 1);
    assert_eq!(split_prod.build_report.split_functions[0].part_count, 2);
    let mut h_split = HeadlessProtocolHost::mount(&split_prod.oxc_bytes, None);
    h_split.press_debug_name("big");
    assert_eq!(h_split.visible_text(), "45");

    let mut huge_expr = "0".to_owned();
    for _ in 0..620 {
        huge_expr = format!("{huge_expr} + 1");
    }
    let bad_802 = format!(
        "import {{ defineApp, tx, View, Text, type Draft, type Focus }} from \"perceus-ui\";\ninterface Model {{ n: number; }}\nfunction init(): Model {{ return {{ n: 0 }}; }}\nconst unsplit = tx((d: Draft<Model>) => {{ d.n = {huge_expr}; }});\nfunction V(m: Focus<Model>) {{ return <View onPress={{() => unsplit(m)}}><Text>{{m.n}}</Text></View>; }}\nexport default defineApp({{ init, view: V }});"
    );
    assert_has_diag_code(&check_virtual_single(&bad_802), "PUI802");

    // PUI810: dirty-bit budget merge warning (`dirty_bit_budget: 2` on 4 independent readers)
    let src_810 = r#"
import { defineApp, tx, View, Text, type Draft, type Focus } from "perceus-ui";
interface Model { a: number; b: number; c: number; d: number; }
function init(): Model { return { a: 1, b: 2, c: 3, d: 4 }; }
const bumpC = tx((m: Draft<Model>) => { m.c += 10; });
function A(p: { m: Focus<Model> }) { return <Text>{p.m.a}</Text>; }
function B(p: { m: Focus<Model> }) { return <Text>{p.m.b}</Text>; }
function C(p: { m: Focus<Model> }) { return <Text>{p.m.c}</Text>; }
function D(p: { m: Focus<Model> }) { return <Text>{p.m.d}</Text>; }
function V(m: Focus<Model>) {
  return (
    <View debugName="bump" onPress={() => bumpC(m)}>
      <A m={m} /><B m={m} /><C m={m} /><D m={m} />
    </View>
  );
}
export default defineApp({ init, view: V });
"#;
    let mut opts_810 = UiBuildOptions::default();
    opts_810.check.dirty_bit_budget = 2;
    let prod_810 = build_virtual_files("/v/m.tsx", &[("/v/m.tsx", src_810)], opts_810)
        .expect("PUI810 is a warning; build must still succeed soundly (I7)");
    let w810 = assert_has_diag_code(&prod_810.diagnostics, "PUI810");
    assert_eq!(w810.severity, UiSeverity::Note);
    assert!(!prod_810.build_report.merged_dirty_classes.is_empty());
    let mut h810 = HeadlessProtocolHost::mount(&prod_810.oxc_bytes, None);
    h810.press_debug_name("bump");
    assert_eq!(h810.visible_text(), "1 | 2 | 13 | 4");
}

#[test]
fn pui801_ownership_gate_detects_non_qualified_escape_in_helper() {
    // Escaping a draft/model reference through an untyped helper triggers `PUI801` (or `PUI110`/`PUI212`/`PUI312`)
    // ensuring no non-linear step or non-borrowing view ever reaches `.oxc`!
    let bad_801 = r#"
import { defineApp, tx, View, Text, type Draft, type Focus } from "perceus-ui";
interface Box { x: number; }
interface Model { a: Box; b: Box; }
function init(): Model { return { a: { x: 1 }, b: { x: 2 } }; }
function identityBox(b: Box): Box { return b; }
const aliasBoth = tx((d: Draft<Model>) => {
  const keep = identityBox(d.a);
  d.b = keep;
});
function V(m: Focus<Model>) {
  return <View onPress={() => aliasBoth(m)}><Text>{m.a.x + m.b.x}</Text></View>;
}
export default defineApp({ init, view: V });
"#;
    let diags = check_virtual_single(bad_801);
    assert!(
        diags.iter().any(|d| d.severity == UiSeverity::Error
            && matches!(d.code.as_str(), "PUI801" | "PUI110" | "PUI212")),
        "expected ownership rejection (`PUI801` / `PUI110` / `PUI212`), got: {diags:#?}"
    );
}

// ============================================================================
// 3. Layer 3 Semantic Differential Verification (`Optimized` == `Reference`)
// ============================================================================

#[test]
fn semantic_differential_30_random_apps_match_reference_backend_every_frame() {
    for seed in 0..30u64 {
        let case = generate_random_ui_case(seed);
        let opt = build_virtual_single(&case.source_tsx).unwrap_or_else(|e| {
            panic!(
                "seed {seed} Optimized build failed: {e:#?}\n{}",
                case.source_tsx
            )
        });
        let reference = build_virtual_reference_single(&case.source_tsx).unwrap_or_else(|e| {
            panic!(
                "seed {seed} Reference build failed: {e:#?}\n{}",
                case.source_tsx
            )
        });

        let mut h_opt = HeadlessProtocolHost::mount(&opt.oxc_bytes, None);
        let mut h_ref = HeadlessProtocolHost::mount(&reference.oxc_bytes, None);

        assert_eq!(
            h_opt.scene_checksum(),
            h_ref.scene_checksum(),
            "seed {seed} initial mount scene mismatch!\nOPT:\n{}\nREF:\n{}",
            h_opt.dump_tree(),
            h_ref.dump_tree()
        );
        assert_eq!(
            h_opt.live_node_count(),
            h_ref.live_node_count(),
            "seed {seed} initial live node count mismatch (opt={} vs ref={})",
            h_opt.live_node_count(),
            h_ref.live_node_count()
        );
        assert_eq!(h_opt.encode_model(), h_ref.encode_model());

        for (step_idx, step) in case.steps.iter().enumerate() {
            match step {
                RandomUiStep::PressDebugName(name) => {
                    h_opt.press_debug_name(name);
                    h_ref.press_debug_name(name);
                }
                RandomUiStep::PressRowSlot(row_k) => {
                    let a = h_opt.press_nth_debug_name("row-item", *row_k);
                    let b = h_ref.press_nth_debug_name("row-item", *row_k);
                    assert_eq!(a, b, "seed {seed} step {step_idx} row presence mismatch");
                }
                RandomUiStep::AdvanceTicks(n) => {
                    for _ in 0..*n {
                        h_opt.run_tick(0, None);
                        h_ref.run_tick(0, None);
                    }
                }
            }
            assert_eq!(
                h_opt.encode_model(),
                h_ref.encode_model(),
                "seed {seed} step {step_idx} ({step:?}) model divergence!"
            );
            assert_eq!(
                h_opt.scene_checksum(),
                h_ref.scene_checksum(),
                "seed {seed} step {step_idx} ({step:?}) scene tree divergence!\nOPT:\n{}\nREF:\n{}",
                h_opt.dump_tree(),
                h_ref.dump_tree()
            );
            assert_eq!(
                h_opt.live_node_count(),
                h_ref.live_node_count(),
                "seed {seed} step {step_idx} ({step:?}) live node leak/divergence (opt={} vs ref={})!\nOPT:\n{}\nREF:\n{}",
                h_opt.live_node_count(),
                h_ref.live_node_count(),
                h_opt.dump_tree(),
                h_ref.dump_tree()
            );
            assert_eq!(
                h_opt.detached_live_node_count(),
                h_ref.detached_live_node_count(),
                "seed {seed} step {step_idx} ({step:?}) detached node divergence (opt={} vs ref={})!",
                h_opt.detached_live_node_count(),
                h_ref.detached_live_node_count()
            );
        }
    }
}

#[test]
fn non_tsx_js_and_ts_front_end_semantics_remain_100_percent_unchanged() {
    let rt = Runtime::new();
    let ctx = rt.context();

    // `.ts` generic arrow `<T>(x: T) => x`, `as` assertion, and `<` / `>` relational comparisons MUST remain 100% unchanged (and JSX `<View />` must NOT be active in `.ts`)!
    let ts_mod = ctx
        .compile_module_with_filename(
            r#"
            const id = <T>(x: T): T => x;
            const idExt = <T extends number>(x: T): T => x;
            const raw: any = 41;
            const casted = (raw as number) + 1;
            const cmp = id<number>(1) < 2 && 5 > 3 ? casted : 0;
            (globalThis as any).__plain_ts_result = idExt(cmp);
            "#,
            "plain_typescript.ts",
        )
        .expect("plain .ts must keep <T>(x: T) => x and comparisons unchanged");
    let _ = ctx.execute_module(&ts_mod).unwrap();
    let res = val_i32(&ctx.eval("globalThis.__plain_ts_result").unwrap());
    assert_eq!(res, 42);
    assert!(
        ctx.compile_module_with_filename("export const v = <View />;", "not_tsx.ts")
            .is_err(),
        "JSX syntax must NOT be active in plain `.ts` files"
    );

    // `.tsx` parses generic JSX component `<Box<number> val={7} />` AND `<T,>(x: T) => x`!
    let tsx_src = r#"
import { defineApp, Text, type Focus } from "perceus-ui";
interface Model { n: number; }
function init(): Model {
  const id = <T,>(x: T): T => x;
  return { n: id(99) };
}
function Box<T>(props: { val: T }) {
  return <Text>{`${props.val}`}</Text>;
}
function V(m: Focus<Model>) {
  return <Box<number> val={m.n} />;
}
export default defineApp({ init, view: V });
"#;
    let prod =
        build_virtual_single(tsx_src).expect("generic JSX `<Box<number> .../>` must compile");
    let mut host = HeadlessProtocolHost::mount(&prod.oxc_bytes, None);
    let _ = host.encode_model();
    assert_eq!(host.visible_text(), "99");
}

#[test]
fn layer4_perceus_on_vs_off_and_virtual_list_differential_equivalence() {
    // 1. Layer 4 differential verification: Perceus/PackedStruct ON vs OFF across 10 random apps
    for seed in 0..10u64 {
        let case = generate_random_ui_case(seed + 100);
        let on_prod = build_virtual_files(
            "/virtual/app.tsx",
            &[("/virtual/app.tsx", &case.source_tsx)],
            UiBuildOptions::default(),
        )
        .expect("Perceus ON build");
        let off_prod = build_virtual_files(
            "/virtual/app.tsx",
            &[("/virtual/app.tsx", &case.source_tsx)],
            UiBuildOptions {
                perceus_enabled: false,
                verify_perceus_ownership: false,
                ..UiBuildOptions::default()
            },
        )
        .expect("Perceus OFF build");

        let mut h_on = HeadlessProtocolHost::mount(&on_prod.oxc_bytes, None);
        let mut h_off = HeadlessProtocolHost::mount(&off_prod.oxc_bytes, None);
        assert_eq!(h_on.encode_model(), h_off.encode_model());
        assert_eq!(h_on.scene_checksum(), h_off.scene_checksum());

        for step in &case.steps {
            match step {
                RandomUiStep::PressDebugName(name) => {
                    h_on.press_debug_name(name);
                    h_off.press_debug_name(name);
                }
                RandomUiStep::PressRowSlot(row_k) => {
                    assert_eq!(
                        h_on.press_nth_debug_name("row-item", *row_k),
                        h_off.press_nth_debug_name("row-item", *row_k)
                    );
                }
                RandomUiStep::AdvanceTicks(n) => {
                    for _ in 0..*n {
                        h_on.run_tick(0, None);
                        h_off.run_tick(0, None);
                    }
                }
            }
            assert_eq!(h_on.encode_model(), h_off.encode_model());
            assert_eq!(h_on.scene_checksum(), h_off.scene_checksum());
        }
    }

    // 2. `<VirtualList>` windowing + `inspect_ui_products` verification
    let vlist_src = r#"
import { defineApp, tx, View, Text, type Draft, type Focus } from "perceus-ui";
import { VirtualList } from "perceus-ui/kit";

interface Row { id: number; name: string; }
interface Model { rows: Row[]; offset: number; }

function init(): Model {
  const rows: Row[] = [];
  for (let i = 0; i < 20; i++) rows.push({ id: i, name: "r" + i });
  return { rows, offset: 0 };
}

const scrollTo = tx((d: Draft<Model>, off: number) => {
  d.offset = off;
});

function V(m: Focus<Model>) {
  return (
    <View class="flex flex-col">
      <View debugName="jump" onPress={() => scrollTo(m, 100)}><Text>Jump</Text></View>
      <VirtualList each={m.rows} key={(r) => r.id} itemHeight={20} viewportHeight={60} scrollTop={m.offset} overscan={1}>
        {(r) => <Text>{r.name}</Text>}
      </VirtualList>
    </View>
  );
}

export default defineApp({ init, view: V });
"#;
    let vp = build_virtual_single(vlist_src).expect("VirtualList app should compile");
    let insp = inspect_ui_products(
        &vp.oxc_bytes,
        Some(&vp.styles_json),
        Some(&vp.app_manifest_json),
    )
    .expect("inspect_ui_products should validate .oxc + styles.json");
    assert!(insp.oxc_valid && insp.styles_json_valid);
    assert!(!insp.to_human_string().is_empty() && !insp.to_json().is_empty());

    let mut vhost = HeadlessProtocolHost::mount(&vp.oxc_bytes, None);
    assert!(vhost.visible_text().contains("r0"));
    assert!(!vhost.visible_text().contains("r19"));
    vhost.press_debug_name("jump");
    assert!(vhost.visible_text().contains("r5"));
    assert!(!vhost.visible_text().contains("r0"));
}

// ============================================================================
// 4. Revised Design Tests (`D17`–`D20`, Single Compiled Backend & Workspace Apps)
// ============================================================================

#[test]
fn d17_diagnostic_kinds_and_single_compiled_backend() {
    // App with one `Finding` (`PUI310`: calling standard JS `.filter(...)` on a linear array in a view, `D19`)
    // plus non-scalar `local({ tags: ["x", "y"] })` (allowed without finding under revised D20!).
    let speed_app = r#"
import { defineApp, tx, local, View, Text, For, type Draft, type Focus } from "perceus-ui";

interface Item { id: number; name: string; keep: boolean; }
interface Model { items: Item[]; }

function init(): Model {
  return {
    items: [
      { id: 1, name: "alpha", keep: true },
      { id: 2, name: "beta", keep: false },
      { id: 3, name: "gamma", keep: true },
    ],
  };
}

const flipSecond = tx((m: Draft<Model>) => {
  m.items[1].keep = !m.items[1].keep;
});

function AppView(m: Focus<Model>) {
  const ui = local({ tags: ["x", "y"] });
  const kept = m.items.filter((it) => it.keep);
  return (
    <View class="flex flex-col p-2">
      <Text>{`kept=${kept.length} tags=${ui.tags.length}`}</Text>
      <For each={kept} key={(it) => it.id}>
        {(it) => <Text>{it.name}</Text>}
      </For>
      <View debugName="flip" onPress={() => flipSecond(m)}><Text>Flip</Text></View>
    </View>
  );
}

export default defineApp({ init, view: AppView });
"#;

    // 1. Strict build (`strict_mode: true`) rejects findings as errors
    let strict_err =
        build_virtual_single(speed_app).expect_err("strict mode must reject PUI310 finding");
    let d310 = assert_has_diag_code(&strict_err, "PUI310");
    assert_eq!(d310.kind, UiDiagnosticKind::Finding);
    assert_eq!(d310.severity, UiSeverity::Error);

    // 2. Permissive build (`strict_mode: false`) downgrades findings to warnings and STILL compiles
    //    through the SINGLE compiled backend (`backend == "optimized"`, no second renderer!).
    let mut perm_opts = UiBuildOptions::default();
    perm_opts.check.strict_mode = false;
    let perm_prod = build_virtual_files(
        "/app/speed.tsx",
        &[("/app/speed.tsx", speed_app)],
        perm_opts.clone(),
    )
    .expect("permissive mode must compile through single compiled backend");
    assert_eq!(perm_prod.build_report.backend, "optimized");
    assert!(!perm_prod.build_report.strict);
    assert!(perm_prod.build_report.finding_count >= 1);
    assert!(
        perm_prod
            .diagnostics
            .iter()
            .any(|d| d.code == "PUI310" && d.severity == UiSeverity::Warning)
    );

    // Verify standard `.filter(...)` executes with exact builtin JS semantics (`D19`)!
    let mut host = HeadlessProtocolHost::mount(&perm_prod.oxc_bytes, None);
    let txt0 = host.visible_text();
    assert!(txt0.contains("kept=2 tags=2"), "got txt0={txt0:?}");
    assert!(host.visible_text().contains("alpha"));
    assert!(!host.visible_text().contains("beta"));
    host.press_debug_name("flip");
    assert!(host.visible_text().contains("kept=3 tags=2"));
    assert!(host.visible_text().contains("beta"));

    // 3. Permissive build with `0` speed findings compiles onto the **Optimized Backend**!
    let clean_app = r#"
import { defineApp, Text, type Focus } from "perceus-ui";
interface Model { n: number; }
export default defineApp({
  init: (): Model => ({ n: 7 }),
  view: (m: Focus<Model>) => <Text>{`n=${m.n}`}</Text>,
});
"#;
    let clean_perm = build_virtual_files(
        "/app/clean.tsx",
        &[("/app/clean.tsx", clean_app)],
        perm_opts,
    )
    .expect("permissive clean build");
    assert_eq!(clean_perm.build_report.backend, "optimized");
    assert_eq!(clean_perm.build_report.finding_count, 0);
}

#[test]
fn reference_backend_deep_freeze_pui311_and_revocable_cow_draft_pui215() {
    // 1. Mutating a `Focus` slice in a view via an ordinary helper must throw `PUI311` on Reference Backend
    let helper_plain = r#"
export function sneakMutate(obj: any): number {
  obj.count = 999;
  return obj.count;
}
"#;
    let freeze_app = r#"
import { defineApp, Text, type Focus } from "perceus-ui";
import { sneakMutate } from "./sneak.plain";
interface Model { count: number; }
export default defineApp({
  init: (): Model => ({ count: 1 }),
  view: (m: Focus<Model>) => <Text>{`${sneakMutate(m)}`}</Text>,
});
"#;
    let mut ref_opts = UiBuildOptions::default();
    ref_opts.check.strict_mode = false;
    let mut vfiles = BTreeMap::new();
    vfiles.insert(
        PathBuf::from("/app/sneak.plain.ts"),
        helper_plain.to_owned(),
    );
    vfiles.insert(PathBuf::from("/app/app.tsx"), freeze_app.to_owned());
    ref_opts.check.virtual_files = Some(vfiles);
    let freeze_prod = build_ui_reference_entry(Path::new("/app/app.tsx"), &ref_opts)
        .expect("Reference build of sneakMutate");

    // Mounting must catch/throw `PUI311`!
    let res = std::panic::catch_unwind(|| {
        let _ = HeadlessProtocolHost::mount(&freeze_prod.oxc_bytes, None);
    });
    assert!(
        res.is_err(),
        "Focus mutation in view must throw PUI311 on Reference Backend"
    );

    // 2. Revocable COW draft (`PUI215` after tx ends + atomic rollback when tx throws!)
    let stash_plain = r#"
let stashedDraft: any = null;
export function stash(d: any): void { stashedDraft = d; }
export function readStashed(): string {
  try {
    return "leaked:" + stashedDraft.count;
  } catch (e: any) {
    return String(e?.message ?? e);
  }
}
"#;
    let cow_app = r#"
import { defineApp, tx, View, Text, type Draft, type Focus } from "perceus-ui";
import { stash, readStashed } from "./stash.plain";

interface Model { count: number; items: number[]; probe: string; }

function init(): Model {
  return { count: 10, items: [1, 2], probe: "init" };
}

const okAndStash = tx((d: Draft<Model>) => {
  d.count += 5;
  stash(d);
});

const checkRevoked = tx((d: Draft<Model>) => {
  d.probe = readStashed();
});

const atomicAbort = tx((d: Draft<Model>) => {
  d.count = 7777;
  d.items.push(99);
  throw new Error("boom");
});

function V(m: Focus<Model>) {
  return (
    <View class="flex flex-col">
      <Text>{`c=${m.count} len=${m.items.length} p=${m.probe}`}</Text>
      <View debugName="b-stash" onPress={() => okAndStash(m)}><Text>S</Text></View>
      <View debugName="b-probe" onPress={() => checkRevoked(m)}><Text>P</Text></View>
      <View debugName="b-abort" onPress={() => atomicAbort(m)}><Text>A</Text></View>
    </View>
  );
}

export default defineApp({ init, view: V, devAtomic: true });
"#;
    let mut cow_files = BTreeMap::new();
    cow_files.insert(PathBuf::from("/app/stash.plain.ts"), stash_plain.to_owned());
    cow_files.insert(PathBuf::from("/app/app.tsx"), cow_app.to_owned());
    let mut cow_opts = UiBuildOptions::default();
    cow_opts.check.strict_mode = false;
    cow_opts.check.virtual_files = Some(cow_files);
    let cow_prod = build_ui_reference_entry(Path::new("/app/app.tsx"), &cow_opts)
        .expect("Reference build of COW draft app");

    let mut host = HeadlessProtocolHost::mount(&cow_prod.oxc_bytes, None);
    host.press_debug_name("b-stash");
    assert!(host.visible_text().contains("c=15 len=2 p=init"));
    host.press_debug_name("b-probe");
    assert!(
        host.visible_text().contains("PUI215"),
        "post-transaction Draft access must throw PUI215, got: {}",
        host.visible_text()
    );
    let model_before_abort = host.encode_model();
    host.press_debug_name("b-abort");
    assert_eq!(
        host.encode_model(),
        model_before_abort,
        "throwing transaction on Reference Backend must roll back COW draft atomically"
    );
}

#[test]
fn d18_three_outlets_shared_islands_plain_modules_derived_vals_and_layer7_self_replay() {
    let plain_ts = r#"
export interface GeoPoint { id: number; label: string; }
export function formatPlainPoints(raw: unknown): GeoPoint[] {
  const arr = Array.isArray(raw) ? raw : [];
  return arr.map((x: any, i: number) => ({
    id: Number(x?.id ?? i + 1),
    label: String(x?.name ?? "pt").toUpperCase(),
  }));
}
"#;
    let app_tsx = r#"
import {
  defineApp, tx, share, pack,
  View, Text, For,
  type Draft, type Focus, type Shared, type Json
} from "perceus-ui";
import { formatPlainPoints } from "./geo.plain";

interface Stats { hits: number; }
interface Model {
  linearCount: number;
  stats: Stats;
  payload: Shared<{ items: { id: number; name: string }[] }>;
  meta: Json;
}

function init(): Model {
  return {
    linearCount: 1,
    stats: { hits: 10 },
    payload: share({ items: [{ id: 1, name: "tokyo" }, { id: 2, name: "osaka" }] }),
    meta: { ver: 1 },
  };
}

const addCity = tx((d: Draft<Model>, city: string) => {
  d.linearCount += 1;
  d.stats = pack<Stats>({ hits: d.stats.hits + 1 });
  d.payload = share({
    items: [...d.payload.items, { id: d.linearCount + 1, name: city }],
  });
});

function AppView(m: Focus<Model>) {
  const points = formatPlainPoints(m.payload.items);
  return (
    <View class="flex flex-col p-2">
      <Text>{`lc=${m.linearCount} hits=${m.stats.hits} pts=${points.length}`}</Text>
      <For each={points} key={(p) => p.id}>
        {(p) => <Text>{p.label}</Text>}
      </For>
      <View debugName="add-city" onPress={() => addCity(m, "kyoto")}><Text>Add</Text></View>
    </View>
  );
}

export default defineApp({ init, view: AppView });
"#;

    let prod = build_virtual_files(
        "/app/outlets.tsx",
        &[
            ("/app/geo.plain.ts", plain_ts),
            ("/app/outlets.tsx", app_tsx),
        ],
        UiBuildOptions::default(),
    )
    .expect("D18 three outlets must compile cleanly in strict mode on Optimized Backend");

    assert_eq!(prod.build_report.backend, "optimized");
    assert!(!prod.build_report.share_pack_crossings.is_empty());
    assert!(!prod.build_report.ordinary_calls.is_empty());

    let mut ref_opts = UiBuildOptions::default();
    let mut rfiles = BTreeMap::new();
    rfiles.insert(PathBuf::from("/app/geo.plain.ts"), plain_ts.to_owned());
    rfiles.insert(PathBuf::from("/app/outlets.tsx"), app_tsx.to_owned());
    ref_opts.check.virtual_files = Some(rfiles);
    let ref_prod = build_ui_reference_entry(Path::new("/app/outlets.tsx"), &ref_opts)
        .expect("Reference build of D18 outlets");

    // Verify Layer 3 semantic differential via `run_headless_oxc_smoke`!
    let _smoke = run_headless_oxc_smoke(&prod.oxc_bytes, None, Some(&ref_prod.oxc_bytes), 12)
        .expect("Layer 3 differential smoke on D18 outlets");

    // Also test interactive city addition and `encode_model()` parity!
    let mut h_opt = HeadlessProtocolHost::mount(&prod.oxc_bytes, None);
    let mut h_ref = HeadlessProtocolHost::mount(&ref_prod.oxc_bytes, None);
    assert!(h_opt.visible_text().contains("TOKYO"));
    h_opt.press_debug_name("add-city");
    h_ref.press_debug_name("add-city");
    assert!(h_opt.visible_text().contains("KYOTO"));
    assert_eq!(h_opt.encode_model(), h_ref.encode_model());
    assert_eq!(h_opt.scene_checksum(), h_ref.scene_checksum());
}

#[test]
fn d19_explicit_borrow_array_combinators_and_revised_diagnostics() {
    let combinators_app = r#"
import {
  defineApp, tx,
  count, sum, some, every, includes, indexOf, find, findIndex, reduce, min, max, select,
  View, Text, For,
  type Draft, type Focus
} from "perceus-ui";

interface Entry { id: number; val: number; tag: string; }
interface Model { list: Entry[]; nums: number[]; }

function init(): Model {
  return {
    list: [
      { id: 1, val: 10, tag: "a" },
      { id: 2, val: 25, tag: "b" },
      { id: 3, val: 5, tag: "a" },
    ],
    nums: [4, 8, 15],
  };
}

const bump = tx((d: Draft<Model>) => {
  d.list[0].val += 20;
  d.nums.push(2);
});

function V(m: Focus<Model>) {
  const c = count(m.list, (e) => e.tag === "a");
  const s = sum(m.list, (e) => e.val);
  const hasBig = some(m.list, (e) => e.val > 20);
  const allPos = every(m.list, (e) => e.val > 0);
  const has8 = includes(m.nums, 8);
  const idx15 = indexOf(m.nums, 15);
  const fIdx = findIndex(m.list, (e) => e.tag === "b");
  const foundB = find(m.list, (e) => e.tag === "b");
  const foundVal = foundB ? foundB.val : -1;
  const prod = reduce(m.list, (acc, e) => acc * e.id, 1);
  const lo = min(m.list, (e) => e.val);
  const hi = max(m.list, (e) => e.val);
  return (
    <View class="flex flex-col">
      <Text>{`c=${c} s=${s} big=${hasBig} pos=${allPos} h8=${has8} i15=${idx15} fi=${fIdx} fv=${foundVal} p=${prod} lo=${lo} hi=${hi}`}</Text>
      <For each={select(m.list, { where: (e) => e.val >= 10 })} key={(e) => e.id}>
        {(e) => <Text>{`${e.tag}:${e.val}`}</Text>}
      </For>
      <View debugName="bump" onPress={() => bump(m)}><Text>Bump</Text></View>
    </View>
  );
}

export default defineApp({ init, view: V });
"#;

    let opt = build_virtual_single(combinators_app)
        .expect("All D19 borrow array combinators must compile in strict mode");
    let rf = build_virtual_reference_single(combinators_app)
        .expect("Reference build of D19 borrow combinators");

    let mut h_opt = HeadlessProtocolHost::mount(&opt.oxc_bytes, None);
    let mut h_ref = HeadlessProtocolHost::mount(&rf.oxc_bytes, None);
    assert_eq!(h_opt.visible_text(), h_ref.visible_text());
    assert!(
        h_opt
            .visible_text()
            .contains("c=2 s=40 big=true pos=true h8=true i15=2 fi=1 fv=25 p=6 lo=5 hi=25")
    );
    h_opt.press_debug_name("bump");
    h_ref.press_debug_name("bump");
    assert_eq!(h_opt.visible_text(), h_ref.visible_text());
    assert_eq!(h_opt.scene_checksum(), h_ref.scene_checksum());

    // `PUI111` (rule of speed): handing a linear `Focus` / `Draft` object directly to an
    // ordinary `*.plain.ts` function without `share(...)` (`diagnostics.md` PUI111)!
    let inspect_plain =
        "export function inspectPlain(obj: any): number { return Number(obj?.x ?? 0); }\n";
    let bad_111 = r#"
import { defineApp, Text, type Focus } from "perceus-ui";
import { inspectPlain } from "./inspect.plain";
interface Inner { x: number; }
interface Model { inner: Inner; }
export default defineApp({
  init: (): Model => ({ inner: { x: 1 } }),
  view: (m: Focus<Model>) => <Text>{`${inspectPlain(m.inner)}`}</Text>,
});
"#;
    let err_111 = build_virtual_files(
        "/app/bad111.tsx",
        &[
            ("/app/inspect.plain.ts", inspect_plain),
            ("/app/bad111.tsx", bad_111),
        ],
        UiBuildOptions::default(),
    )
    .expect_err("passing linear slice directly to ordinary module must emit PUI111 in strict mode");
    let diag_111 = assert_has_diag_code(&err_111, "PUI111");
    assert_eq!(diag_111.kind, UiDiagnosticKind::Finding);

    // `PUI311` (Error): mutating a `Shared<T>` property through `Focus<Model>` inside a view
    let bad_311_shared = r#"
import { defineApp, share, View, Text, type Focus, type Shared } from "perceus-ui";
interface Model { island: Shared<{ count: number }>; }
function V(m: Focus<Model>) {
  m.island.count = 42;
  return <View><Text>{`${m.island.count}`}</Text></View>;
}
export default defineApp({
  init: (): Model => ({ island: share({ count: 0 }) }),
  view: V,
});
"#;
    let d311_shared = check_virtual_single(bad_311_shared);
    assert!(
        d311_shared
            .iter()
            .any(|d| d.code == "PUI311" && d.kind == UiDiagnosticKind::Error),
        "expected PUI311 error, got: {d311_shared:#?}"
    );

    // Plain modules with module-level `let` compile cleanly without `PUI701`.
    let plain_with_const_table = "let memoHits = 0;\nexport function pureAdd(a: number, b: number): number { void memoHits; return a + b; }\n";
    let app_using_plain = r#"
import { defineApp, Text, type Focus } from "perceus-ui";
import { pureAdd } from "./calc.plain";
interface Model { a: number; b: number; }
export default defineApp({
  init: (): Model => ({ a: 3, b: 4 }),
  view: (m: Focus<Model>) => <Text>{`${pureAdd(m.a, m.b)}`}</Text>,
});
"#;
    let ok_plain = build_virtual_files(
        "/app/main.tsx",
        &[
            ("/app/calc.plain.ts", plain_with_const_table),
            ("/app/main.tsx", app_using_plain),
        ],
        UiBuildOptions::default(),
    )
    .expect("plain module must compile cleanly");
    assert!(!ok_plain.diagnostics.iter().any(|d| d.code == "PUI701"));
    let _ = diagnostics_to_json(&ok_plain.diagnostics);
}

#[test]
fn all_workspace_tutorials_benchmarks_and_stopwatch_factory_compile_and_execute_strict() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let packages_root = manifest_dir.join("packages");
    let mut opts = UiBuildOptions::default();
    opts.check.packages_root = Some(packages_root.clone());
    opts.check.strict_mode = true;

    let entries = [
        "examples/perceus-ui/tutorials/01-counter.tsx",
        "examples/perceus-ui/tutorials/02-todo.tsx",
        "examples/perceus-ui/tutorials/03-tabs-dialog.tsx",
        "examples/perceus-ui/tutorials/04-timer-subs.tsx",
        "examples/perceus-ui/tutorials/05-async-ports.tsx",
        "examples/perceus-ui/tutorials/06-navigation.tsx",
        "examples/perceus-ui/tutorials/07-spectrum-workspace.tsx",
        "examples/perceus-ui/tutorials/08-shared-outlets.tsx",
        "examples/perceus-ui/benchmarks/hero.tsx",
        "examples/perceus-ui/benchmarks/music.tsx",
        "examples/perceus-ui/benchmarks/operations.tsx",
        "examples/perceus-ui/benchmarks/stats.tsx",
        "examples/perceus-ui/stopwatch-factory/app.tsx",
    ];

    let mut failures = Vec::new();
    for rel in entries {
        let entry = manifest_dir.join(rel);
        let prod = match build_ui_entry(&entry, &opts) {
            Ok(p) => p,
            Err(diags) => {
                failures.push(format!(
                    "strict Optimized build failed for `{rel}`:\n{diags:#?}"
                ));
                continue;
            }
        };
        assert_eq!(
            prod.build_report.backend, "optimized",
            "`{rel}` must compile onto the Optimized Backend with 0 speed findings"
        );
        assert_eq!(prod.build_report.finding_count, 0);

        let ref_prod = match build_ui_reference_entry(&entry, &opts) {
            Ok(r) => r,
            Err(diags) => {
                failures.push(format!("Reference build failed for `{rel}`:\n{diags:#?}"));
                continue;
            }
        };

        if let Err(err) =
            run_headless_oxc_smoke(&prod.oxc_bytes, None, Some(&ref_prod.oxc_bytes), 6)
        {
            failures.push(format!("Layer 3 differential failed for `{rel}`:\n{err}"));
        }
    }
    assert!(
        failures.is_empty(),
        "{} workspace app(s) failed:\n{}",
        failures.len(),
        failures.join("\n========================================\n")
    );
}

#[test]
fn jsx_structural_matrix_unmount_keepalive_portal_template_class_and_origin_differential() {
    // Exhaustive deterministic structural matrix covering every real-world UI compiler edge case:
    // - Multi-child `<Show>` (3 children + nested multi-child `<Show>`) + multi-child Fragment `fallback`
    // - Multi-child `<Show keepAlive>` & `<Switch keepAlive>` + parent unmount cleanup
    // - Multi-child `<Match>` arms inside `<Switch>`
    // - Multi-root `<Fragment>` (`<>...</>`) returned by child component AND `<For>` row renderer
    // - `<Portal>` inside `<Show>` AND inside `<View>` inside `<Show>` (zero overlay residue on close)
    // - `originX` / `originY` / `rotate` / `arcStart` / `arcSweep` / `arcWidth` / `skewX` (`f64` precision)
    // - Enumerable template-literal `` class={`flex ... ${cond ? "a" : "b"}`} `` & `` class={`bg-${cond ? "emerald" : "red"}-700`} ``
    // - Enter subpage -> mutate -> return to home with EXACT `scene_checksum()` & `live_node_count()` restoration!
    let src = r#"
import {
  defineApp, tx, View, Text, Show, Switch, Match, For, Portal,
  type Draft, type Focus,
} from "perceus-ui";

interface Row { id: number; name: string; on: boolean; }
interface Model {
  page: "home" | "sub";
  showMulti: boolean;
  showKeep: boolean;
  nested: boolean;
  tab: "a" | "b" | "c";
  portalA: boolean;
  portalB: boolean;
  angle: number;
  rows: Row[];
  nextId: number;
}

function init(): Model {
  return {
    page: "home",
    showMulti: false,
    showKeep: true,
    nested: false,
    tab: "a",
    portalA: false,
    portalB: false,
    angle: 30,
    rows: [
      { id: 1, name: "r1", on: true },
      { id: 2, name: "r2", on: false },
      { id: 3, name: "r3", on: true },
    ],
    nextId: 4,
  };
}

const togglePage = tx((d: Draft<Model>) => { d.page = d.page === "home" ? "sub" : "home"; });
const toggleShowMulti = tx((d: Draft<Model>) => { d.showMulti = !d.showMulti; });
const toggleShowKeep = tx((d: Draft<Model>) => { d.showKeep = !d.showKeep; });
const toggleNested = tx((d: Draft<Model>) => { d.nested = !d.nested; });
const cycleTab = tx((d: Draft<Model>) => {
  d.tab = d.tab === "a" ? "b" : d.tab === "b" ? "c" : "a";
});
const togglePortalA = tx((d: Draft<Model>) => { d.portalA = !d.portalA; });
const togglePortalB = tx((d: Draft<Model>) => { d.portalB = !d.portalB; });
const bumpAngle = tx((d: Draft<Model>) => { d.angle = (d.angle + 45) % 360; });
const reverseRows = tx((d: Draft<Model>) => {
  const n = d.rows.length;
  for (let i = 0; i < (n >> 1); i++) d.rows.swap(i, n - 1 - i);
});
const addRow = tx((d: Draft<Model>) => {
  const id = d.nextId;
  d.rows.push({ id, name: "r" + id, on: (id % 2) === 0 });
  d.nextId = id + 1;
});
const popRow = tx((d: Draft<Model>) => {
  if (d.rows.length > 0) d.rows.pop();
});
const toggleRow = tx((r: Draft<Row>) => { r.on = !r.on; });

function MultiBadge(props: { tag: string; active: boolean }) {
  return (
    <>
      <View
        class={`p-1 rounded ${props.active ? "bg-emerald-700" : "bg-slate-700"}`}
        style={{ originX: -0.5, originY: 0.5, skewX: props.active ? 8 : 0 }}
      >
        <Text class="text-xs text-white">{props.tag}</Text>
      </View>
      <Text class={`bg-${props.active ? "emerald" : "red"}-700 text-xs text-white`}>
        {props.active ? "ON" : "OFF"}
      </Text>
    </>
  );
}

function ModalBody(props: { label: string }) {
  return (
    <View class="p-2 bg-slate-950 rounded">
      <Text class="text-sm text-amber-300">{props.label}</Text>
    </View>
  );
}

function AppView(m: Focus<Model>) {
  return (
    <View class="flex flex-col p-2 gap-2 bg-slate-900">
      <View class="flex flex-row gap-1">
        <View debugName="btn-page" onPress={() => togglePage(m)}><Text>page</Text></View>
        <View debugName="btn-multi" onPress={() => toggleShowMulti(m)}><Text>multi</Text></View>
        <View debugName="btn-keep" onPress={() => toggleShowKeep(m)}><Text>keep</Text></View>
        <View debugName="btn-nested" onPress={() => toggleNested(m)}><Text>nested</Text></View>
        <View debugName="btn-tab" onPress={() => cycleTab(m)}><Text>tab</Text></View>
        <View debugName="btn-pa" onPress={() => togglePortalA(m)}><Text>pa</Text></View>
        <View debugName="btn-pb" onPress={() => togglePortalB(m)}><Text>pb</Text></View>
        <View debugName="btn-angle" onPress={() => bumpAngle(m)}><Text>angle</Text></View>
        <View debugName="btn-rev" onPress={() => reverseRows(m)}><Text>rev</Text></View>
        <View debugName="btn-add" onPress={() => addRow(m)}><Text>add</Text></View>
        <View debugName="btn-pop" onPress={() => popRow(m)}><Text>pop</Text></View>
      </View>

      <Show when={m.page === "home"} fallback={
        <>
          <View class="p-2 bg-indigo-900" debugName="sub-header">
            <Text class="text-base text-white">SubPage</Text>
            <MultiBadge tag="sub" active={m.nested} />
          </View>
          <View
            class="w-4 h-12 bg-cyan-400"
            debugName="sub-hand"
            style={{
              rotate: m.angle,
              originX: 0,
              originY: 0.5,
              arcStart: 0,
              arcSweep: m.angle,
              arcWidth: 4,
            }}
          />
          <Show when={m.showKeep} keepAlive fallback={<><Text>sub-keep-off-1</Text><Text>sub-keep-off-2</Text></>}>
            <View class="p-1 bg-slate-800"><Text>sub-keep-on-1</Text></View>
            <MultiBadge tag="kept" active={m.showMulti} />
          </Show>
          <View debugName="btn-sub-back" onPress={() => togglePage(m)}><Text>back</Text></View>
        </>
      }>
        <Show
          when={m.showMulti}
          fallback={
            <>
              <Text class="text-xs text-slate-400">fb-1</Text>
              <Text class="text-xs text-slate-500">fb-2</Text>
            </>
          }
        >
          <View class="p-1 bg-slate-800"><Text>multi-1</Text></View>
          <Text class="text-xs text-cyan-300">multi-2</Text>
          <Show when={m.nested}>
            <Text class="text-xs text-amber-300">nested-1</Text>
            <View class="p-1 bg-amber-900"><Text>nested-2</Text></View>
          </Show>
        </Show>

        <Switch keepAlive>
          <Match when={m.tab === "a"}>
            <Text class="text-xs text-cyan-300">TAB-A1</Text>
            <Text class="text-xs text-cyan-200">TAB-A2</Text>
          </Match>
          <Match when={m.tab === "b"}>
            <View class="p-1 bg-purple-800"><Text>TAB-B1</Text></View>
            <MultiBadge tag="tab-b" active={m.showMulti} />
          </Match>
          <Match when={m.tab === "c"}>
            <Text class="text-xs text-amber-300">TAB-C1</Text>
            <Text class="text-xs text-amber-200">TAB-C2</Text>
            <Text class="text-xs text-amber-100">TAB-C3</Text>
          </Match>
        </Switch>

        <For each={m.rows} key={(r) => r.id} fallback={<Text>no-rows</Text>}>
          {(row, idx) => (
            <>
              <View
                debugName="row-item"
                class={`flex flex-row p-1 ${row.on ? "bg-emerald-700" : "bg-slate-700"}`}
                style={{ originX: -0.5, originY: -0.5, translateX: idx * 4 }}
                onPress={() => toggleRow(row)}
              >
                <Text>{row.name}</Text>
              </View>
              <Text class="text-xs text-slate-500">{`tail-${row.id}`}</Text>
            </>
          )}
        </For>
      </Show>

      <Show when={m.portalA}>
        <Portal>
          <View class="p-2 bg-slate-950" debugName="portal-a-1"><Text>PA1</Text></View>
          <View class="p-2 bg-slate-900" debugName="portal-a-2"><Text>PA2</Text></View>
        </Portal>
      </Show>

      <Show when={m.portalB}>
        <View class="p-1 bg-slate-800">
          <Text>portal-wrapper</Text>
          <Portal>
            <ModalBody label="PB-Component" />
          </Portal>
        </View>
      </Show>
    </View>
  );
}

export default defineApp({ init, view: AppView });
"#;

    let opt = build_virtual_single(src).expect("structural matrix Optimized build must succeed");
    let reference = build_virtual_reference_single(src)
        .expect("structural matrix Reference build must succeed");

    // Verify template-literal classes produced numbered entries in `styles.json`!
    assert!(
        opt.styles_json.contains("bg-emerald-700") && opt.styles_json.contains("bg-red-700"),
        "enumerable template-literal classes must be entered into styles.json:\n{}",
        opt.styles_json
    );

    let mut h_opt = HeadlessProtocolHost::mount(&opt.oxc_bytes, None);
    let mut h_ref = HeadlessProtocolHost::mount(&reference.oxc_bytes, None);

    let assert_sync = |label: &str, a: &mut HeadlessProtocolHost, b: &mut HeadlessProtocolHost| {
        assert_eq!(
            a.encode_model(),
            b.encode_model(),
            "{label}: model mismatch"
        );
        assert_eq!(
            a.scene_checksum(),
            b.scene_checksum(),
            "{label}: scene checksum mismatch!\nOPT:\n{}\nREF:\n{}",
            a.dump_tree(),
            b.dump_tree()
        );
        assert_eq!(
            a.live_node_count(),
            b.live_node_count(),
            "{label}: live node count mismatch (opt={} vs ref={})!\nOPT:\n{}\nREF:\n{}",
            a.live_node_count(),
            b.live_node_count(),
            a.dump_tree(),
            b.dump_tree()
        );
        assert_eq!(
            a.detached_live_node_count(),
            b.detached_live_node_count(),
            "{label}: detached live node count mismatch (opt={} vs ref={})",
            a.detached_live_node_count(),
            b.detached_live_node_count()
        );
    };

    assert_sync("initial", &mut h_opt, &mut h_ref);
    let initial_home_checksum = h_opt.scene_checksum();
    let initial_home_live = h_opt.live_node_count();
    assert_eq!(h_opt.detached_live_node_count(), 0);

    // 1. Multi-child `<Show>` toggle ON -> nested ON -> nested OFF -> multi OFF -> exact initial restore!
    for btn in ["btn-multi", "btn-nested", "btn-nested", "btn-multi"] {
        h_opt.press_debug_name(btn);
        h_ref.press_debug_name(btn);
        assert_sync(&format!("show-multi:{btn}"), &mut h_opt, &mut h_ref);
    }
    assert_eq!(
        h_opt.scene_checksum(),
        initial_home_checksum,
        "multi-child <Show> toggle round-trip must restore exact checksum!"
    );
    assert_eq!(
        h_opt.live_node_count(),
        initial_home_live,
        "multi-child <Show> toggle round-trip must leak zero nodes!"
    );

    // 2. `<Portal>` open & close (both direct multi-child Portal AND Portal-inside-View wrapping a component)
    for btn in ["btn-pa", "btn-pb", "btn-pa", "btn-pb"] {
        h_opt.press_debug_name(btn);
        h_ref.press_debug_name(btn);
        assert_sync(&format!("portal:{btn}"), &mut h_opt, &mut h_ref);
    }
    assert_eq!(
        h_opt.live_node_count(),
        initial_home_live + 1, // lazy overlay_root itself persists on root, but ZERO portal children remain!
        "closing both Portals must leave zero overlay child nodes!"
    );
    let post_portal_checksum = h_opt.scene_checksum();
    let post_portal_live = h_opt.live_node_count();

    // 3. Enter SubPage (with multi-child keepAlive Show + originX/originY/arc hand), toggle keepAlive & angle, then return!
    for btn in [
        "btn-page",
        "btn-keep",
        "btn-angle",
        "btn-keep",
        "btn-sub-back",
    ] {
        h_opt.press_debug_name(btn);
        h_ref.press_debug_name(btn);
        assert_sync(&format!("subpage-roundtrip:{btn}"), &mut h_opt, &mut h_ref);
    }
    assert_eq!(
        h_opt.scene_checksum(),
        post_portal_checksum,
        "returning from SubPage must restore exact Home checksum (zero leaked nodes)!"
    );
    assert_eq!(
        h_opt.live_node_count(),
        post_portal_live,
        "returning from SubPage (including unmounting its keepAlive Show) must leak zero nodes!"
    );
    assert_eq!(h_opt.detached_live_node_count(), 0);

    // 4. Multi-child `<Switch keepAlive>` cycle through A -> B -> C -> A, plus multi-root `<For>` reorder/add/pop/toggle!
    for btn in [
        "btn-tab", "btn-tab", "btn-tab", "btn-rev", "btn-add", "btn-rev", "btn-pop", "btn-pop",
        "btn-pop", "btn-pop", "btn-add",
    ] {
        h_opt.press_debug_name(btn);
        h_ref.press_debug_name(btn);
        assert_sync(&format!("switch-for:{btn}"), &mut h_opt, &mut h_ref);
    }
    assert!(h_opt.press_nth_debug_name("row-item", 0));
    assert!(h_ref.press_nth_debug_name("row-item", 0));
    assert_sync("row-toggle-after-reorder", &mut h_opt, &mut h_ref);

    // 5. Enter SubPage and come back after `<Switch keepAlive>` had cached branches B & C -> verify ZERO detached leaks!
    h_opt.press_debug_name("btn-page");
    h_ref.press_debug_name("btn-page");
    assert_sync("unmount-home-with-keepalive-tabs", &mut h_opt, &mut h_ref);
    assert_eq!(
        h_opt.detached_live_node_count(),
        0,
        "unmounting Home must destroy ALL detached keepAlive Switch branches!"
    );
    h_opt.press_debug_name("btn-sub-back");
    h_ref.press_debug_name("btn-sub-back");
    assert_sync("return-to-home-final", &mut h_opt, &mut h_ref);
}

#[test]
fn stopwatch_factory_full_navigation_roundtrip_differential() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let entry = manifest_dir.join("examples/perceus-ui/stopwatch-factory/app.tsx");
    let mut opts = UiBuildOptions::default();
    opts.check.packages_root = Some(manifest_dir.join("packages"));
    opts.check.strict_mode = true;

    let opt = build_ui_entry(&entry, &opts).expect("StopWatch Optimized build");
    let reference = build_ui_reference_entry(&entry, &opts).expect("StopWatch Reference build");

    let mut h_opt = HeadlessProtocolHost::mount(&opt.oxc_bytes, None);
    let mut h_ref = HeadlessProtocolHost::mount(&reference.oxc_bytes, None);

    let assert_match = |step: &str, a: &mut HeadlessProtocolHost, b: &mut HeadlessProtocolHost| {
        assert_eq!(a.encode_model(), b.encode_model(), "{step}: model mismatch");
        assert_eq!(
            a.scene_checksum(),
            b.scene_checksum(),
            "{step}: scene checksum mismatch!\nOPT:\n{}\nREF:\n{}",
            a.dump_tree(),
            b.dump_tree()
        );
        assert_eq!(
            a.live_node_count(),
            b.live_node_count(),
            "{step}: live node count mismatch (opt={} vs ref={})!",
            a.live_node_count(),
            b.live_node_count()
        );
    };

    let press_both = |name: &str, a: &mut HeadlessProtocolHost, b: &mut HeadlessProtocolHost| {
        a.press_debug_name(name);
        b.press_debug_name(name);
        assert_match(&format!("press({name})"), a, b);
    };

    assert_match("initial-launcher", &mut h_opt, &mut h_ref);

    let pulse_buttons =
        |mask: i32, step: &str, a: &mut HeadlessProtocolHost, b: &mut HeadlessProtocolHost| {
            a.run_tick(mask, None);
            b.run_tick(mask, None);
            assert_match(&format!("{step}-down"), a, b);
            a.run_tick(0, None);
            b.run_tick(0, None);
            assert_match(&format!("{step}-up"), a, b);
        };
    const BTN_A: i32 = 0x0100;
    const BTN_B: i32 = 0x0200;
    const BTN_AB: i32 = 0x0300;

    // Dismiss initial auto-shown StatusBar if visible so round-trip compares steady Launcher state
    press_both("factory-status-bar", &mut h_opt, &mut h_ref);

    // 1. Clean read-only WatchFace round-trip: entering & returning via A+B MUST restore exact checksum & node count!
    let pre_wf_checksum = h_opt.scene_checksum();
    let pre_wf_live = h_opt.live_node_count();
    press_both("launcher-center-icon", &mut h_opt, &mut h_ref);
    pulse_buttons(BTN_AB, "watchface-home", &mut h_opt, &mut h_ref);
    assert_eq!(
        h_opt.scene_checksum(),
        pre_wf_checksum,
        "Launcher -> WatchFace -> Home must restore exact scene checksum!"
    );
    assert_eq!(
        h_opt.live_node_count(),
        pre_wf_live,
        "Launcher -> WatchFace -> Home must leak zero nodes!"
    );

    // 2. WatchFace interactive mutations (cycle 4 faces via BTN_B / BTN_A + ticks) -> Home
    press_both("launcher-center-icon", &mut h_opt, &mut h_ref);
    for step in ["wf-next-1", "wf-next-2", "wf-next-3", "wf-prev-1"] {
        let mask = if step.contains("prev") { BTN_A } else { BTN_B };
        pulse_buttons(mask, step, &mut h_opt, &mut h_ref);
    }
    for _ in 0..3 {
        h_opt.run_tick(0, None);
        h_ref.run_tick(0, None);
        assert_match("watchface-tick", &mut h_opt, &mut h_ref);
    }
    pulse_buttons(BTN_AB, "watchface-home-2", &mut h_opt, &mut h_ref);

    // 3. StopWatch page: start -> tick -> lap -> pause -> reset -> Home
    press_both("launcher-next", &mut h_opt, &mut h_ref);
    press_both("launcher-center-icon", &mut h_opt, &mut h_ref);
    press_both("sw-btn-right", &mut h_opt, &mut h_ref);
    for _ in 0..3 {
        h_opt.run_tick(0, None);
        h_ref.run_tick(0, None);
        assert_match("stopwatch-tick", &mut h_opt, &mut h_ref);
    }
    press_both("sw-btn-left", &mut h_opt, &mut h_ref);
    press_both("sw-btn-right", &mut h_opt, &mut h_ref);
    press_both("sw-btn-left", &mut h_opt, &mut h_ref);
    pulse_buttons(BTN_AB, "stopwatch-home", &mut h_opt, &mut h_ref);

    // 4. Tour remaining factory apps (Badge, IMU, FFT, Wheel, Setup, FluidBox, Alarm) with zero leaks
    for i in 0..7 {
        press_both("launcher-next", &mut h_opt, &mut h_ref);
        let pre_cs = h_opt.scene_checksum();
        let pre_n = h_opt.live_node_count();
        press_both("launcher-center-icon", &mut h_opt, &mut h_ref);
        for _ in 0..2 {
            h_opt.run_tick(0, None);
            h_ref.run_tick(0, None);
            assert_match(&format!("app-{i}-tick"), &mut h_opt, &mut h_ref);
        }
        pulse_buttons(BTN_AB, &format!("app-{i}-home"), &mut h_opt, &mut h_ref);
        assert_eq!(
            h_opt.scene_checksum(),
            pre_cs,
            "app-{i} round-trip checksum mismatch"
        );
        assert_eq!(
            h_opt.live_node_count(),
            pre_n,
            "app-{i} round-trip node leak"
        );
    }
}

#[test]
fn multi_child_show_nested_watchface_pattern_unmount_zero_residue_differential() {
    // Directly targets the exact real-device WatchFace multi-child `<Show>` unmount bug:
    // - 4 sibling `<Show when={face === 0..3}>` with NO fallback
    // - `face === 0` has 6 direct roots: 3 nested multi-child `<Show>`s (1, 4, and 3 `<View>` children)
    //   + 3 `<View><Image/></View>` clock hands
    // - Render-prop `<Show when={m.banner}>{(txt) => <><View/><Text/></>}</Show>`
    // Asserts:
    //   1. Optimized == Reference (`encode_model`, `scene_checksum`, `live_node_count`, `detached_live_node_count`)
    //   2. Turning `<Show>` OFF leaves ZERO sibling residue (`live_node_count` drops by ALL N siblings!)
    //   3. Cycling `mode` (0->1->2->0), `face` (0->1->2->3->0), and `page` (launcher->watch->launcher)
    //      restores BIT-FOR-BIT IDENTICAL `scene_checksum()` and `live_node_count()`!
    let src = r#"
import {
  defineApp, tx, Image, Show, Text, View,
  type Draft, type Focus,
} from "perceus-ui";

interface Model {
  page: "launcher" | "watch";
  face: number;
  mode: number;
  angle: number;
  banner: string;
}

function init(): Model {
  return {
    page: "launcher",
    face: 0,
    mode: 0,
    angle: 0,
    banner: "",
  };
}

const openWatch = tx((d: Draft<Model>) => { d.page = "watch"; });
const goHome = tx((d: Draft<Model>) => { d.page = "launcher"; });
const nextFace = tx((d: Draft<Model>) => { d.face = (d.face + 1) % 4; });
const nextMode = tx((d: Draft<Model>) => { d.mode = (d.mode + 1) % 3; });
const toggleBanner = tx((d: Draft<Model>) => { d.banner = d.banner === "" ? "SYNC" : ""; });

function WatchFaceSim(props: { m: Focus<Model> }) {
  const { m } = props;
  return (
    <View class="w-[466px] h-[466px] bg-black overflow-hidden" debugName="wf-root">
      <View debugName="btn-face" onPress={() => nextFace(m)}><Text>face</Text></View>
      <View debugName="btn-mode" onPress={() => nextMode(m)}><Text>mode</Text></View>
      <View debugName="btn-banner" onPress={() => toggleBanner(m)}><Text>banner</Text></View>
      <View debugName="btn-home" onPress={() => goHome(m)}><Text>home</Text></View>

      <Show when={m.face === 0}>
        <Show when={m.mode === 0}>
          <View class="w-[358px] h-[358px] rounded-full bg-[#1B1B1B]" />
        </Show>

        <Show when={m.mode < 2}>
          <View class="w-[4px] h-[28px] bg-[#6E6E6E]" />
          <View class="w-[4px] h-[28px] bg-[#6E6E6E]" />
          <View class="w-[28px] h-[4px] bg-[#6E6E6E]" />
          <View class="w-[28px] h-[4px] bg-[#6E6E6E]" />
        </Show>

        <Show when={m.mode === 0}>
          <View class="w-[466px] h-[34px]"><Text class="text-2xl text-white">12:00:00</Text></View>
          <View class="w-[466px] h-[28px]"><Text class="text-xl text-[#717171]">WED</Text></View>
          <View class="w-[48px] h-[34px]"><Text class="text-xl text-[#8B8B8B]">09</Text></View>
        </Show>

        <View style={{ rotate: m.angle, originX: -0.5, originY: 0 }}>
          <Image src="images/hour.png" />
        </View>
        <View style={{ rotate: m.angle * 2, originX: -0.5, originY: 0 }}>
          <Image src="images/min.png" />
        </View>
        <View style={{ rotate: m.angle * 3, originX: -0.5, originY: 0 }}>
          <Image src="images/sec.png" />
        </View>
      </Show>

      <Show when={m.face === 1}>
        <View class="w-[100px] h-[132px]"><Text>12</Text></View>
        <View class="w-[100px] h-[132px]"><Text>00</Text></View>
        <View class="w-[100px] h-[132px]"><Text>00</Text></View>
        <Text class="text-xs text-white">2026-12-09</Text>
      </Show>

      <Show when={m.face === 2}>
        <Text class="text-5xl text-white">12</Text>
        <Text class="text-5xl text-cyan-400">00</Text>
      </Show>

      <Show when={m.face === 3}>
        <Text class="text-4xl text-white">SIMPLE</Text>
      </Show>

      <Show when={m.banner}>
        {(txt) => (
          <>
            <View class="p-1 bg-slate-800"><Text>{txt}</Text></View>
            <Text class="text-xs text-cyan-300">badge-2</Text>
            <Text class="text-xs text-cyan-200">badge-3</Text>
          </>
        )}
      </Show>
    </View>
  );
}

function App(m: Focus<Model>) {
  return (
    <View class="w-[466px] h-[466px] bg-black">
      <Show when={m.page === "launcher"}>
        <View class="flex flex-col items-center gap-2" debugName="launcher-page">
          <Text class="text-xl text-white">Launcher</Text>
          <View debugName="btn-open-watch" onPress={() => openWatch(m)}><Text>Watch</Text></View>
        </View>
      </Show>
      <Show when={m.page === "watch"}>
        <WatchFaceSim m={m} />
      </Show>
    </View>
  );
}

export default defineApp({ init, view: App });
"#;

    let opt = build_virtual_single(src).expect("watchface pattern Optimized build");
    let reference = build_virtual_reference_single(src).expect("watchface pattern Reference build");

    let mut h_opt = HeadlessProtocolHost::mount(&opt.oxc_bytes, None);
    let mut h_ref = HeadlessProtocolHost::mount(&reference.oxc_bytes, None);

    let assert_sync = |step: &str, a: &mut HeadlessProtocolHost, b: &mut HeadlessProtocolHost| {
        assert_eq!(a.encode_model(), b.encode_model(), "{step}: model mismatch");
        assert_eq!(
            a.scene_checksum(),
            b.scene_checksum(),
            "{step}: scene checksum mismatch!\nOPT:\n{}\nREF:\n{}",
            a.dump_tree(),
            b.dump_tree()
        );
        assert_eq!(
            a.live_node_count(),
            b.live_node_count(),
            "{step}: live node count mismatch (opt={} vs ref={})!\nOPT:\n{}\nREF:\n{}",
            a.live_node_count(),
            b.live_node_count(),
            a.dump_tree(),
            b.dump_tree()
        );
        assert_eq!(
            a.detached_live_node_count(),
            0,
            "{step}: unexpected detached live nodes!"
        );
    };

    assert_sync("init-launcher", &mut h_opt, &mut h_ref);
    let launcher_checksum = h_opt.scene_checksum();
    let launcher_live = h_opt.live_node_count();

    // Enter WatchFace (face=0, mode=0: 1 dial + 4 markers + 3*(View+Text) + 3*(View+Image) = 17 face-0 nodes!)
    h_opt.press_debug_name("btn-open-watch");
    h_ref.press_debug_name("btn-open-watch");
    assert_sync("enter-watch-face0-mode0", &mut h_opt, &mut h_ref);
    let face0_mode0_checksum = h_opt.scene_checksum();
    let face0_mode0_live = h_opt.live_node_count();

    // Toggle render-prop multi-child `<Show>` (adds 4 nodes, then MUST destroy ALL 4!)
    h_opt.press_debug_name("btn-banner");
    h_ref.press_debug_name("btn-banner");
    assert_sync("banner-on", &mut h_opt, &mut h_ref);
    assert_eq!(h_opt.live_node_count(), face0_mode0_live + 4);
    h_opt.press_debug_name("btn-banner");
    h_ref.press_debug_name("btn-banner");
    assert_sync("banner-off", &mut h_opt, &mut h_ref);
    assert_eq!(h_opt.scene_checksum(), face0_mode0_checksum);
    assert_eq!(h_opt.live_node_count(), face0_mode0_live);

    // Cycle `mode` 0 -> 1 -> 2 -> 0: unmounts 3-child `<Show>` + 1-child `<Show>`, then 4-child `<Show>`, then restores all!
    for step in ["mode-1", "mode-2", "mode-0"] {
        h_opt.press_debug_name("btn-mode");
        h_ref.press_debug_name("btn-mode");
        assert_sync(step, &mut h_opt, &mut h_ref);
        if step == "mode-2" {
            // Only the 3 hand (View+Image) pairs remain from face=0: 11 fewer nodes than mode=0!
            assert_eq!(
                h_opt.live_node_count(),
                face0_mode0_live - 11,
                "mode=2 must destroy ALL 11 dial/marker/label nodes with zero residue!"
            );
        }
    }
    assert_eq!(h_opt.scene_checksum(), face0_mode0_checksum);
    assert_eq!(h_opt.live_node_count(), face0_mode0_live);

    // Cycle `face` 0 -> 1 -> 2 -> 3 -> 0: each transition MUST destroy EVERY sibling of the previous face!
    for step in ["face-1", "face-2", "face-3", "face-0"] {
        h_opt.press_debug_name("btn-face");
        h_ref.press_debug_name("btn-face");
        assert_sync(step, &mut h_opt, &mut h_ref);
        if step == "face-3" {
            // face=3 has only 1 Text node (vs 17 nodes in face=0): MUST be 16 fewer nodes!
            assert_eq!(
                h_opt.live_node_count(),
                face0_mode0_live - 16,
                "switching face 0->1->2->3 must leave ZERO sibling nodes from earlier faces!"
            );
        }
    }
    assert_eq!(h_opt.scene_checksum(), face0_mode0_checksum);
    assert_eq!(h_opt.live_node_count(), face0_mode0_live);

    // Return to Launcher: MUST destroy entire WatchFace (all 17+ nodes) and restore exact initial Launcher!
    h_opt.press_debug_name("btn-home");
    h_ref.press_debug_name("btn-home");
    assert_sync("return-launcher", &mut h_opt, &mut h_ref);
    assert_eq!(
        h_opt.scene_checksum(),
        launcher_checksum,
        "WatchFace -> Home must restore exact initial Launcher checksum!"
    );
    assert_eq!(
        h_opt.live_node_count(),
        launcher_live,
        "WatchFace -> Home must leak zero nodes!"
    );
}

#[test]
fn real_hardware_stopwatch_perceus_full_9page_differential() {
    let entry =
        PathBuf::from("/Users/eric/projects/m5stack-firmware/apps/stopwatch-perceus/app.tsx");
    if !entry.exists() {
        return;
    }
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mut opts = UiBuildOptions::default();
    opts.check.packages_root = Some(manifest_dir.join("packages"));
    opts.check.strict_mode = false;

    let opt = build_ui_entry(&entry, &opts)
        .unwrap_or_else(|e| panic!("real StopWatch Optimized build failed:\n{e:#?}"));
    let reference = build_ui_reference_entry(&entry, &opts)
        .unwrap_or_else(|e| panic!("real StopWatch Reference build failed:\n{e:#?}"));

    // Deterministic mock `globalThis.m5` bridge delivering realistic clock, battery, IMU, and FFT data
    let mock_m5_js = r#"
        (function() {
            var tick = 0;
            globalThis.m5 = {
                mode: "js",
                sync: function(onNum, onText, onArr) {
                    tick++;
                    onNum("year", 2026);
                    onNum("month", 12);
                    onNum("day", 9);
                    onNum("weekday", 3);
                    onNum("hour", 10);
                    onNum("minute", 8);
                    onNum("second", (tick >> 2) % 60);
                    onNum("battery", 87);
                    onNum("charging", 0);
                    onNum("ax", 0.12);
                    onNum("ay", -0.08);
                    onNum("az", 0.99);
                    onArr("fft", [10, 20, 30, 40, 50, 60, 70, 80, 70, 60, 50, 40, 30, 20, 10, 5]);
                    return 12;
                },
                request: function() { return true; },
                textures: function() { return 0; }
            };
        })();
    "#;

    let mut h_opt = HeadlessProtocolHost::mount(&opt.oxc_bytes, Some(mock_m5_js));
    let mut h_ref = HeadlessProtocolHost::mount(&reference.oxc_bytes, Some(mock_m5_js));

    const BTN_A: i32 = 0x0100; // LTRIGGER
    const BTN_B: i32 = 0x0200; // RTRIGGER
    const BTN_AB: i32 = BTN_A | BTN_B;

    let assert_sync = |step: &str, a: &mut HeadlessProtocolHost, b: &mut HeadlessProtocolHost| {
        assert_eq!(a.encode_model(), b.encode_model(), "{step}: model mismatch");
        assert_eq!(
            a.scene_checksum(),
            b.scene_checksum(),
            "{step}: scene checksum mismatch!\nOPT:\n{}\nREF:\n{}",
            a.dump_tree(),
            b.dump_tree()
        );
        assert_eq!(
            a.live_node_count(),
            b.live_node_count(),
            "{step}: live node count mismatch (opt={} vs ref={})!\nOPT:\n{}\nREF:\n{}",
            a.live_node_count(),
            b.live_node_count(),
            a.dump_tree(),
            b.dump_tree()
        );
        assert_eq!(
            a.detached_live_node_count(),
            b.detached_live_node_count(),
            "{step}: detached live node mismatch (opt={} vs ref={})!",
            a.detached_live_node_count(),
            b.detached_live_node_count()
        );
    };

    let press_btn =
        |label: &str, btn: i32, a: &mut HeadlessProtocolHost, b: &mut HeadlessProtocolHost| {
            a.run_tick(btn, None);
            b.run_tick(btn, None);
            assert_sync(&format!("{label}:down"), a, b);
            a.run_tick(0, None);
            b.run_tick(0, None);
            assert_sync(&format!("{label}:up"), a, b);
        };

    assert_sync("initial-launcher", &mut h_opt, &mut h_ref);
    assert!(
        h_opt.encode_model().contains("\"page\":\"launcher\""),
        "real StopWatch starts on launcher"
    );
    // Let StatusBar 2s auto-hide settle OR record stable launcher node count (dismiss StatusBar by advancing 3s = 180 ticks? Even faster: just verify live node count matches statusVisible state!)
    let launcher_live_visible = h_opt.live_node_count();

    // Cycle through ALL 9 factory apps on Launcher: open -> exercise frames/keys -> return Home (A+B)!
    for app_idx in 0..9 {
        assert!(
            h_opt.encode_model().contains("\"page\":\"launcher\""),
            "expected launcher before app{app_idx}, got: {}",
            h_opt.encode_model()
        );
        let pre_enter_live = h_opt.live_node_count();
        let pre_enter_checksum = h_opt.scene_checksum();
        let pre_enter_status_visible = h_opt.encode_model().contains("\"statusVisible\":true");

        // Open focused app via center icon tap (or BTN_B)
        press_btn(&format!("app{app_idx}-open"), BTN_B, &mut h_opt, &mut h_ref);
        assert!(
            !h_opt.encode_model().contains("\"page\":\"launcher\""),
            "app{app_idx} failed to leave launcher: {}",
            h_opt.encode_model()
        );

        // Exercise interactive keys & frames inside each page (e.g. WatchFace 4 faces + ticks, Stopwatch, IMU, FFT, Fluid, Wheel, Alarm, Badge, Setup)
        for k in 0..4 {
            press_btn(
                &format!("app{app_idx}-keyB-{k}"),
                BTN_B,
                &mut h_opt,
                &mut h_ref,
            );
            h_opt.run_tick(0, None);
            h_ref.run_tick(0, None);
            assert_sync(&format!("app{app_idx}-tick-{k}"), &mut h_opt, &mut h_ref);
        }

        // Return Home via A+B chord (`goHome(m)` sets `page = "launcher"` and `statusVisible = false`)
        if !h_opt.encode_model().contains("\"page\":\"launcher\"") {
            press_btn(
                &format!("app{app_idx}-home"),
                BTN_AB,
                &mut h_opt,
                &mut h_ref,
            );
        }
        assert!(
            h_opt.encode_model().contains("\"page\":\"launcher\""),
            "app{app_idx} failed to return to launcher: {}",
            h_opt.encode_model()
        );
        let post_status_visible = h_opt.encode_model().contains("\"statusVisible\":true");
        if pre_enter_status_visible == post_status_visible {
            assert_eq!(
                h_opt.live_node_count(),
                pre_enter_live,
                "app{app_idx} leaked nodes after returning to Launcher (before={pre_enter_live}, after={})!",
                h_opt.live_node_count()
            );
            assert_eq!(
                h_opt.scene_checksum(),
                pre_enter_checksum,
                "app{app_idx} altered Launcher scene checksum after round-trip!\nOPT:\n{}",
                h_opt.dump_tree()
            );
        } else {
            assert!(
                h_opt.live_node_count() < launcher_live_visible,
                "app{app_idx}: dismissing StatusBar must reduce live node count!"
            );
        }

        // Advance Launcher carousel to the next app
        press_btn(&format!("app{app_idx}-next"), BTN_A, &mut h_opt, &mut h_ref);
    }
}

/// Helper: compiles `src` with BOTH Optimized AOT and Reference VDOM backends, runs `actions`,
/// and checks exact model/scene/live-node equivalence on every step. Returns a list of divergence messages.
enum DiffAction {
    Press(&'static str),
    Pan(&'static str, u32, (u32, u32), (u32, u32), usize),
    Tick(usize),
}

fn run_aot_vs_ref_differential(
    label: &str,
    src: &str,
    actions: &[DiffAction],
    strict_perceus_gate: bool,
) -> Result<(), String> {
    let mut files = BTreeMap::new();
    let entry = PathBuf::from("/virtual/app.tsx");
    files.insert(entry.clone(), src.to_owned());
    let mut opts = UiBuildOptions::default();
    opts.check.virtual_files = Some(files);
    opts.verify_perceus_ownership = strict_perceus_gate;
    let opt = build_ui_entry(&entry, &opts)
        .map_err(|e| format!("[{label}] Optimized build failed: {e:#?}"))?;
    let reference = build_virtual_reference_single(src)
        .map_err(|e| format!("[{label}] Reference build failed: {e:#?}"))?;

    let mut h_opt = HeadlessProtocolHost::mount(&opt.oxc_bytes, None);
    let mut h_ref = HeadlessProtocolHost::mount(&reference.oxc_bytes, None);

    let check = |tag: &str,
                 a: &mut HeadlessProtocolHost,
                 b: &mut HeadlessProtocolHost|
     -> Result<(), String> {
        let ma = a.encode_model();
        let mb = b.encode_model();
        if ma != mb {
            return Err(format!(
                "[{label} @ {tag}] model divergence:\nOPT={ma}\nREF={mb}\nOPT_ERR={:?}\nREF_ERR={:?}",
                a.last_step_error, b.last_step_error
            ));
        }
        if a.scene_checksum() != b.scene_checksum() {
            return Err(format!(
                "[{label} @ {tag}] scene checksum divergence!\nMODEL={ma}\nOPT:\n{}\nREF:\n{}",
                a.dump_tree(),
                b.dump_tree()
            ));
        }
        if a.live_node_count() != b.live_node_count() {
            return Err(format!(
                "[{label} @ {tag}] live_node_count divergence: opt={} ref={}",
                a.live_node_count(),
                b.live_node_count()
            ));
        }
        if a.detached_live_node_count() != b.detached_live_node_count() {
            return Err(format!(
                "[{label} @ {tag}] detached_live_node_count divergence: opt={} ref={}",
                a.detached_live_node_count(),
                b.detached_live_node_count()
            ));
        }
        Ok(())
    };

    check("mount", &mut h_opt, &mut h_ref)?;
    for (idx, act) in actions.iter().enumerate() {
        match act {
            DiffAction::Press(name) => {
                h_opt.press_debug_name(name);
                h_ref.press_debug_name(name);
                check(&format!("step{idx}:press({name})"), &mut h_opt, &mut h_ref)?;
            }
            DiffAction::Pan(name, cid, start, end, steps) => {
                h_opt.pan_debug_name(name, *cid, *start, *end, *steps);
                h_ref.pan_debug_name(name, *cid, *start, *end, *steps);
                check(&format!("step{idx}:pan({name})"), &mut h_opt, &mut h_ref)?;
            }
            DiffAction::Tick(n) => {
                for _ in 0..*n {
                    h_opt.run_tick(0, None);
                    h_ref.run_tick(0, None);
                }
                check(&format!("step{idx}:tick({n})"), &mut h_opt, &mut h_ref)?;
            }
        }
    }
    Ok(())
}

#[test]
fn dirty_bit_soundness_adversarial_matrix_differential() {
    let mut failures: Vec<String> = Vec::new();

    // Case 1: Exact Linear scrolling pattern — tx directly writes non-view fields (`scrollTop`, `dragBase`)
    // and mutates view-read fields (`scrollFrac`, `rows[i].code`) inside a plain helper `rebuild(m)`.
    // Driven via real `onPanStart`/`onPanMove`/`onPanEnd` gesture!
    let case1 = r#"
import { defineApp, View, Text, For, tx, type Focus, type Draft } from "perceus-ui";
interface Row { slot: number; code: string; }
interface Model {
  scrollTop: number;
  dragBase: number;
  dragLast: number;
  dragging: boolean;
  scrollFrac: number;
  rows: Row[];
}
function rebuild(m: Draft<Model>): void {
  const start = Math.floor(m.scrollTop / 20);
  m.scrollFrac = m.scrollTop - start * 20;
  for (let s = 0; s < m.rows.length; s++) {
    m.rows[s]!.code = "ITEM-" + (start + s + 1);
  }
}
const dragStart = tx<Model, [number]>((m, dy) => {
  m.dragging = true;
  m.dragBase = m.scrollTop;
  m.dragLast = dy;
});
const dragMove = tx<Model, [number]>((m, dy) => {
  if (!m.dragging) return;
  const step = dy - m.dragLast;
  m.dragLast = dy;
  let next = m.dragBase - step;
  if (next < 0) next = 0;
  if (next > 200) next = 200;
  m.dragBase = next;
  m.scrollTop = next;
  rebuild(m);
});
const dragEnd = tx<Model>((m) => { m.dragging = false; });
function init(): Model {
  return {
    scrollTop: 0, dragBase: 0, dragLast: 0, dragging: false, scrollFrac: 0,
    rows: [
      { slot: 0, code: "ITEM-1" },
      { slot: 1, code: "ITEM-2" },
      { slot: 2, code: "ITEM-3" },
    ],
  };
}
function App(m: Focus<Model>) {
  return (
    <View
      debugName="list"
      style={{ translateY: -m.scrollFrac }}
      onPanStart={(e) => dragStart(m, e.dy)}
      onPanMove={(e) => dragMove(m, e.dy)}
      onPanEnd={() => dragEnd(m)}
    >
      <For each={m.rows} key={(r) => r.slot}>
        {(r) => <Text>{r.code}</Text>}
      </For>
    </View>
  );
}
export default defineApp({ init, view: App });
"#;
    if let Err(e) = run_aot_vs_ref_differential(
        "case1_helper_rebuild_pan_scroll",
        case1,
        &[
            DiffAction::Pan("list", 1, (100, 180), (100, 60), 10),
            DiffAction::Pan("list", 2, (100, 60), (100, 110), 6),
        ],
        true,
    ) {
        failures.push(e);
    }

    // Case 2: Multi-hop helper chain (`tx -> helperA -> helperB -> helperC(m.sub)`) + conditional helper call
    // + helper mutating array (`push`/`swap`/`removeAt`).
    let case2 = r#"
import { defineApp, View, Text, For, tx, type Focus, type Draft } from "perceus-ui";
interface Sub { label: string; count: number; }
interface Item { id: number; name: string; }
interface Model {
  internalSeq: number;
  gate: boolean;
  sub: Sub;
  items: Item[];
}
function helperC(s: Draft<Sub>, tag: string): void {
  s.label = tag;
  s.count += 1;
}
function helperB(m: Draft<Model>, tag: string): void {
  helperC(m.sub, tag);
  if (m.items.length >= 2) {
    m.items.swap(0, 1);
  }
}
function helperA(m: Draft<Model>, tag: string): void {
  helperB(m, tag);
}
function helperPush(arr: Draft<Item[]>, id: number): void {
  arr.push({ id, name: "N" + id });
}
const runChain = tx<Model>((m) => {
  m.internalSeq += 1;
  helperA(m, "v" + m.internalSeq);
});
const condRun = tx<Model>((m) => {
  m.internalSeq += 1;
  if (m.gate) {
    helperPush(m.items, 10 + m.internalSeq);
  }
  m.gate = !m.gate;
});
function init(): Model {
  return {
    internalSeq: 0,
    gate: false,
    sub: { label: "init", count: 0 },
    items: [{ id: 1, name: "A" }, { id: 2, name: "B" }],
  };
}
function App(m: Focus<Model>) {
  return (
    <View>
      <View debugName="btn-chain" onPress={() => runChain(m)}><Text>{m.sub.label + ":" + m.sub.count}</Text></View>
      <View debugName="btn-cond" onPress={() => condRun(m)}><Text>cond</Text></View>
      <Text>{m.items.length > 0 ? m.items[0]!.name : "empty"}</Text>
      <For each={m.items} key={(it) => it.id}>
        {(it) => <Text>{it.name}</Text>}
      </For>
    </View>
  );
}
export default defineApp({ init, view: App });
"#;
    if let Err(e) = run_aot_vs_ref_differential(
        "case2_multihop_helper_and_array_swap_push",
        case2,
        &[
            DiffAction::Press("btn-chain"),
            DiffAction::Press("btn-cond"),
            DiffAction::Press("btn-cond"),
            DiffAction::Press("btn-chain"),
        ],
        false,
    ) {
        failures.push(e);
    }

    // Case 3: Transitive view helper reads (`viewReadA(m)` reads `m.a` directly AND calls `viewReadB(m)`
    // reading `m.sub.deep + m.b`) AND subscription helper reads (`checkArmedOuter(m)` reads `m.a` AND calls
    // `checkArmedInner(m)` reading `m.armed`)!
    let case3 = r#"
import { defineApp, View, Text, tx, type Focus, type Sub } from "perceus-ui";
interface SubData { deep: number; }
interface Model { a: number; b: number; armed: boolean; ticks: number; sub: SubData; }
function readDeepB(m: Focus<Model>): number { return m.sub.deep + m.b; }
function readDeepA(m: Focus<Model>): string { return m.a + ":" + readDeepB(m); }
function checkArmedInner(m: Focus<Model>): boolean { return m.armed; }
function checkArmedOuter(m: Focus<Model>): boolean { return m.a >= 0 && checkArmedInner(m); }
const bumpB = tx<Model>((m) => { m.b += 1; });
const bumpDeep = tx<Model>((m) => { m.sub.deep += 10; });
const toggleArm = tx<Model>((m) => { m.armed = !m.armed; });
const onTick = tx<Model>((m) => { m.ticks += 1; });
function init(): Model { return { a: 0, b: 1, armed: false, ticks: 0, sub: { deep: 5 } }; }
function subscriptions(m: Focus<Model>, sub: Sub) {
  if (checkArmedOuter(m)) {
    sub.frame(() => onTick(m));
  }
}
function App(m: Focus<Model>) {
  return (
    <View>
      <Text>{readDeepA(m)}</Text>
      <Text>{"ticks=" + m.ticks}</Text>
      <View debugName="btn-b" onPress={() => bumpB(m)}><Text>b</Text></View>
      <View debugName="btn-deep" onPress={() => bumpDeep(m)}><Text>deep</Text></View>
      <View debugName="btn-arm" onPress={() => toggleArm(m)}><Text>arm</Text></View>
    </View>
  );
}
export default defineApp({ init, view: App, subscriptions });
"#;
    if let Err(e) = run_aot_vs_ref_differential(
        "case3_transitive_view_and_sub_helper_reads",
        case3,
        &[
            DiffAction::Press("btn-b"),
            DiffAction::Press("btn-deep"),
            DiffAction::Press("btn-arm"),
            DiffAction::Tick(3),
            DiffAction::Press("btn-arm"),
            DiffAction::Tick(2),
        ],
        true,
    ) {
        failures.push(e);
    }

    // Case 4: Local-variable aliasing + CFG branch-merged aliasing + nullable reset inside `tx`!
    let case4 = r#"
import { defineApp, View, Text, For, tx, type Focus } from "perceus-ui";
interface Box { val: number; tag: string; }
interface Row { id: number; score: number; }
interface Model {
  internal: number;
  pickB: boolean;
  skip: boolean;
  boxA: Box;
  boxB: Box;
  rows: Row[];
}
const branchAlias = tx<Model>((m) => {
  m.internal += 1;
  let target = m.boxA;
  if (m.pickB) {
    target = m.boxB;
  }
  target.val += 1;
  target.tag = "t" + m.internal;
  m.pickB = !m.pickB;
});
const nullableResetAlias = tx<Model>((m) => {
  m.internal += 1;
  let target: Box | null = m.boxA;
  if (m.skip) {
    target = null;
  }
  if (target !== null) {
    target.val += 10;
  }
  m.skip = !m.skip;
});
const rowAlias = tx<Model>((m) => {
  m.internal += 1;
  const r = m.rows[1]!;
  r.score += 5;
});
function init(): Model {
  return {
    internal: 0,
    pickB: false,
    skip: false,
    boxA: { val: 1, tag: "a0" },
    boxB: { val: 2, tag: "b0" },
    rows: [{ id: 1, score: 10 }, { id: 2, score: 20 }],
  };
}
function App(m: Focus<Model>) {
  return (
    <View>
      <Text>{"A=" + m.boxA.val + ":" + m.boxA.tag}</Text>
      <Text>{"B=" + m.boxB.val + ":" + m.boxB.tag}</Text>
      <For each={m.rows} key={(r) => r.id}>
        {(r) => <Text>{"R" + r.id + "=" + r.score}</Text>}
      </For>
      <View debugName="btn-branch" onPress={() => branchAlias(m)}><Text>br</Text></View>
      <View debugName="btn-null" onPress={() => nullableResetAlias(m)}><Text>nl</Text></View>
      <View debugName="btn-row" onPress={() => rowAlias(m)}><Text>rw</Text></View>
    </View>
  );
}
export default defineApp({ init, view: App });
"#;
    if let Err(e) = run_aot_vs_ref_differential(
        "case4_local_and_cfg_branch_alias_writes",
        case4,
        &[
            DiffAction::Press("btn-branch"),
            DiffAction::Press("btn-branch"),
            DiffAction::Press("btn-null"),
            DiffAction::Press("btn-null"),
            DiffAction::Press("btn-row"),
        ],
        false,
    ) {
        failures.push(e);
    }

    // Case 5: Nested struct inside array element (`rows[i].meta.badge = ...`) + 2D array
    // (`groups[0].items[0].title = ...`) + `ArrayStructure` ops (`swap`, `push`, `pop`, `removeAt`)
    // read by `for..of`, direct index `rows[0]`, `count()`, AND `<For>`!
    let case5 = r#"
import { defineApp, View, Text, For, tx, count, type Focus } from "perceus-ui";
interface Meta { badge: string; level: number; }
interface Row { id: number; title: string; meta: Meta; }
interface Group { id: number; items: Row[]; }
interface Model {
  internal: number;
  rows: Row[];
  groups: Group[];
}
function summarizeForOf(m: Focus<Model>): string {
  let out = "";
  for (const r of m.rows) {
    out += r.title + "(" + r.meta.badge + "),";
  }
  return out;
}
const mutateNestedMeta = tx<Model>((m) => {
  m.internal += 1;
  m.rows[0]!.meta.badge = "B" + m.internal;
  m.rows[0]!.meta.level += 1;
});
const mutate2D = tx<Model>((m) => {
  m.internal += 1;
  m.groups[0]!.items[0]!.title = "G" + m.internal;
});
const swapRows = tx<Model>((m) => {
  m.internal += 1;
  m.rows.swap(0, 1);
});
const pushRow = tx<Model>((m) => {
  m.internal += 1;
  m.rows.push({ id: 10 + m.internal, title: "P" + m.internal, meta: { badge: "new", level: 1 } });
});
const removeFirst = tx<Model>((m) => {
  m.internal += 1;
  if (m.rows.length > 1) m.rows.removeAt(0);
});
function init(): Model {
  return {
    internal: 0,
    rows: [
      { id: 1, title: "First", meta: { badge: "ok", level: 1 } },
      { id: 2, title: "Second", meta: { badge: "hi", level: 2 } },
    ],
    groups: [
      { id: 100, items: [{ id: 101, title: "G0", meta: { badge: "g", level: 0 } }] },
    ],
  };
}
function App(m: Focus<Model>) {
  return (
    <View>
      <Text>{summarizeForOf(m)}</Text>
      <Text>{"head=" + m.rows[0]!.title + ":" + m.rows[0]!.meta.badge}</Text>
      <Text>{"hiCount=" + count(m.rows, (r) => r.meta.level > 1)}</Text>
      <For each={m.rows} key={(r) => r.id}>
        {(r) => <Text>{r.title + "[" + r.meta.badge + ":" + r.meta.level + "]"}</Text>}
      </For>
      <For each={m.groups} key={(g) => g.id}>
        {(g) => (
          <For each={g.items} key={(it) => it.id}>
            {(it) => <Text>{it.title}</Text>}
          </For>
        )}
      </For>
      <View debugName="btn-meta" onPress={() => mutateNestedMeta(m)}><Text>meta</Text></View>
      <View debugName="btn-2d" onPress={() => mutate2D(m)}><Text>2d</Text></View>
      <View debugName="btn-swap" onPress={() => swapRows(m)}><Text>swap</Text></View>
      <View debugName="btn-push" onPress={() => pushRow(m)}><Text>push</Text></View>
      <View debugName="btn-rem" onPress={() => removeFirst(m)}><Text>rem</Text></View>
    </View>
  );
}
export default defineApp({ init, view: App });
"#;
    if let Err(e) = run_aot_vs_ref_differential(
        "case5_nested_elem_meta_2d_and_array_struct_vs_elems",
        case5,
        &[
            DiffAction::Press("btn-meta"),
            DiffAction::Press("btn-2d"),
            DiffAction::Press("btn-swap"),
            DiffAction::Press("btn-push"),
            DiffAction::Press("btn-rem"),
        ],
        false,
    ) {
        failures.push(e);
    }

    // Case 6: Sub-tx composition (`rowTx(m.rows[i])`, conditional `subTx(m.sub)`, helper -> `subTx(m.sub)`)
    // AND framework `nav.push` mixed with direct non-view write!
    let case6 = r#"
import { defineApp, View, Text, For, tx, type Focus, type Draft } from "perceus-ui";
import { createNav, push, pop, top, type Nav } from "perceus-ui/nav";
interface Route { name: string; }
interface Sub { msg: string; }
interface Row { id: number; done: boolean; }
interface Model {
  internal: number;
  flag: boolean;
  sub: Sub;
  rows: Row[];
  nav: Nav<Route>;
}
const toggleRow = tx<Row>((r) => { r.done = !r.done; });
const setSub = tx<Sub, [string]>((s, v) => { s.msg = v; });
function viaHelper(m: Draft<Model>, v: string): void {
  setSub(m.sub, v);
}
const flipRow0 = tx<Model>((m) => {
  m.internal += 1;
  toggleRow(m.rows[0]!);
});
const condSub = tx<Model>((m) => {
  m.internal += 1;
  if (m.flag) {
    viaHelper(m, "h" + m.internal);
  }
  m.flag = !m.flag;
});
const pushNav = tx<Model>((m) => {
  m.internal += 1;
  push(m.nav, { name: "page" + m.internal });
});
const popNav = tx<Model>((m) => {
  m.internal += 1;
  pop(m.nav);
});
function init(): Model {
  return {
    internal: 0,
    flag: true,
    sub: { msg: "s0" },
    rows: [{ id: 1, done: false }, { id: 2, done: true }],
    nav: createNav<Route>({ name: "home" }),
  };
}
function App(m: Focus<Model>) {
  return (
    <View>
      <Text>{"sub=" + m.sub.msg}</Text>
      <Text>{"route=" + top(m.nav).name}</Text>
      <For each={m.rows} key={(r) => r.id}>
        {(r) => <Text>{r.id + ":" + (r.done ? "Y" : "N")}</Text>}
      </For>
      <View debugName="btn-row0" onPress={() => flipRow0(m)}><Text>r0</Text></View>
      <View debugName="btn-sub" onPress={() => condSub(m)}><Text>sub</Text></View>
      <View debugName="btn-push" onPress={() => pushNav(m)}><Text>push</Text></View>
      <View debugName="btn-pop" onPress={() => popNav(m)}><Text>pop</Text></View>
    </View>
  );
}
export default defineApp({ init, view: App });
"#;
    if let Err(e) = run_aot_vs_ref_differential(
        "case6_subtx_elem_helper_and_nav_push",
        case6,
        &[
            DiffAction::Press("btn-row0"),
            DiffAction::Press("btn-sub"),
            DiffAction::Press("btn-sub"),
            DiffAction::Press("btn-push"),
            DiffAction::Press("btn-pop"),
        ],
        false,
    ) {
        failures.push(e);
    }

    // Case 7: Mixed direct indexed row mutation + helper row mutation in the SAME tx!
    // Direct `m.rows[0].label = ...` records `dirtyCount = 1`, while `mutateOtherRows(m)` mutates
    // rows 1 and 2 — without `rowIndex === -1` -> `dirtyOverflow = true`, `<For>` skips rows 1 & 2!
    let case7 = r#"
import { defineApp, View, Text, For, tx, type Focus, type Draft } from "perceus-ui";
interface Row { id: number; label: string; score: number; }
interface Model { tick: number; rows: Row[]; }
function mutateOtherRows(m: Draft<Model>): void {
  m.rows[1]!.label = "H1-" + m.tick;
  m.rows[2]!.score += 7;
}
const mixMut = tx<Model>((m) => {
  m.tick += 1;
  m.rows[0]!.label = "D0-" + m.tick;
  mutateOtherRows(m);
});
function init(): Model {
  return {
    tick: 0,
    rows: [
      { id: 10, label: "r0", score: 1 },
      { id: 20, label: "r1", score: 2 },
      { id: 30, label: "r2", score: 3 },
    ],
  };
}
function App(m: Focus<Model>) {
  return (
    <View>
      <View debugName="btn-mix" onPress={() => mixMut(m)}><Text>mix</Text></View>
      <For each={m.rows} key={(r) => r.id}>
        {(r) => <Text>{r.id + ":" + r.label + ":" + r.score}</Text>}
      </For>
    </View>
  );
}
export default defineApp({ init, view: App });
"#;
    if let Err(e) = run_aot_vs_ref_differential(
        "case7_mixed_direct_and_helper_row_mutation",
        case7,
        &[DiffAction::Press("btn-mix"), DiffAction::Press("btn-mix")],
        false,
    ) {
        failures.push(e);
    }

    // Case 8: Indirect callee (`const fn = m.flag ? mutA : mutB; fn(m);`), ternary alias,
    // whole-array replacement keeping IDENTICAL `<For>` keys with changed row fields,
    // whole-sub-struct replacement containing an array, AND all `DraftArray` methods inside helpers
    // (`insert`, `removeAt`, `removeWhere`, `move`, `truncate`, `clear`, `set`)!
    let case8 = r#"
import { defineApp, View, Text, For, tx, type Focus, type Draft } from "perceus-ui";
interface Box { val: number; }
interface Row { id: number; label: string; keep: boolean; }
interface Section { title: string; rows: Row[]; }
interface Model {
  flag: boolean;
  seq: number;
  boxA: Box;
  boxB: Box;
  rows: Row[];
  section: Section;
}
function mutA(m: Draft<Model>): void { m.boxA.val += 11; }
function mutB(m: Draft<Model>): void { m.boxB.val += 22; }
function helperArrayOps(m: Draft<Model>): void {
  m.rows.insert(1, { id: 90 + m.seq, label: "INS" + m.seq, keep: true });
  if (m.rows.length >= 3) {
    m.rows.move(0, 2);
  }
  m.rows.removeWhere((r) => !r.keep);
  if (m.rows.length > 3) {
    m.rows.truncate(3);
  }
}
function helperClearAndSet(m: Draft<Model>): void {
  m.rows.clear();
  m.rows.push({ id: 2, label: "C2", keep: true });
  m.rows.push({ id: 1, label: "C1", keep: true });
  m.rows.sortBy((r) => r.id);
  m.rows[0] = { id: 1, label: "SET1-" + m.seq, keep: true };
  m.rows.removeAt(1);
}
const doIndirectAndTernary = tx<Model>((m) => {
  m.seq += 1;
  const fn = m.flag ? mutA : mutB;
  fn(m);
  const b = m.flag ? m.boxB : m.boxA;
  b.val += 3;
  (m.flag ? m.boxA : m.boxB).val += 5;
  m.flag = !m.flag;
});
const doWholeReplaceSameKeys = tx<Model>((m) => {
  m.seq += 1;
  m.rows = [
    { id: 1, label: "REPL1-" + m.seq, keep: true },
    { id: 2, label: "REPL2-" + m.seq, keep: false },
  ];
  m.section = {
    title: "SEC-" + m.seq,
    rows: [{ id: 100, label: "SROW-" + m.seq, keep: true }],
  };
});
const doHelperArrayOps = tx<Model>((m) => {
  m.seq += 1;
  helperArrayOps(m);
});
const doHelperClearSet = tx<Model>((m) => {
  m.seq += 1;
  helperClearAndSet(m);
});
function init(): Model {
  return {
    flag: true,
    seq: 0,
    boxA: { val: 1 },
    boxB: { val: 2 },
    rows: [
      { id: 1, label: "A", keep: true },
      { id: 2, label: "B", keep: false },
    ],
    section: {
      title: "SEC-0",
      rows: [{ id: 100, label: "SROW-0", keep: true }],
    },
  };
}
function App(m: Focus<Model>) {
  return (
    <View>
      <Text>{"A=" + m.boxA.val + " B=" + m.boxB.val}</Text>
      <Text>{m.section.title}</Text>
      <For each={m.rows} key={(r) => r.id}>
        {(r) => <Text>{r.id + ":" + r.label}</Text>}
      </For>
      <For each={m.section.rows} key={(r) => r.id}>
        {(r) => <Text>{"s:" + r.id + ":" + r.label}</Text>}
      </For>
      <View debugName="btn-ind" onPress={() => doIndirectAndTernary(m)}><Text>ind</Text></View>
      <View debugName="btn-rep" onPress={() => doWholeReplaceSameKeys(m)}><Text>rep</Text></View>
      <View debugName="btn-arr" onPress={() => doHelperArrayOps(m)}><Text>arr</Text></View>
      <View debugName="btn-clr" onPress={() => doHelperClearSet(m)}><Text>clr</Text></View>
    </View>
  );
}
export default defineApp({ init, view: App });
"#;
    if let Err(e) = run_aot_vs_ref_differential(
        "case8_indirect_ternary_wholereplace_and_all_draft_array_methods",
        case8,
        &[
            DiffAction::Press("btn-ind"),
            DiffAction::Press("btn-ind"),
            DiffAction::Press("btn-rep"),
            DiffAction::Press("btn-arr"),
            DiffAction::Press("btn-clr"),
            DiffAction::Press("btn-rep"),
        ],
        false,
    ) {
        failures.push(e);
    }

    // Case 9: `for (const r of m.rows)` inside BOTH a view helper (`sumScores`) AND a `tx` helper
    // (`bumpAllRows`), PLUS early-return multi-return `tx`, PLUS multi-parameter helper (`arg[1]`, `arg[2]`),
    // PLUS mutually recursive helpers (`ping` <-> `pong`), PLUS `subTx(m.rows[i], v)` inside a helper!
    let case9 = r#"
import { defineApp, View, Text, For, tx, type Focus, type Draft } from "perceus-ui";
interface Row { id: number; score: number; }
interface Sub { tag: string; }
interface Model { flag: boolean; seq: number; sub: Sub; rows: Row[]; }
function sumScores(m: Focus<Model>): number {
  let s = 0;
  for (const r of m.rows) {
    s += r.score;
  }
  return s;
}
function bumpAllRows(m: Draft<Model>): void {
  for (const r of m.rows) {
    r.score += 2;
  }
}
function applyMultiParam(prefix: string, m: Draft<Model>, sub: Draft<Sub>): void {
  sub.tag = prefix + ":" + m.seq;
  m.rows[0]!.score += 5;
}
function pong(m: Draft<Model>, n: number): void {
  if (n <= 0) return;
  m.rows[0]!.score += 1;
  ping(m, n - 1);
}
function ping(m: Draft<Model>, n: number): void {
  if (n <= 0) return;
  m.sub.tag = "p" + n;
  pong(m, n - 1);
}
const setRowScore = tx<Row, [number]>((r, v) => {
  r.score = v;
});
function setRowViaHelper(m: Draft<Model>, idx: number, v: number): void {
  setRowScore(m.rows[idx]!, v);
}
const doForOf = tx<Model>((m) => {
  m.seq += 1;
  bumpAllRows(m);
});
const doPush = tx<Model>((m) => {
  m.seq += 1;
  m.rows.push({ id: 10 + m.seq, score: 100 });
});
const doEarlyReturn = tx<Model>((m) => {
  m.seq += 1;
  if (m.flag) {
    m.flag = false;
    applyMultiParam("EARLY", m, m.sub);
    return;
  }
  m.flag = true;
  ping(m, 3);
});
const doSubTxElem = tx<Model>((m) => {
  m.seq += 1;
  setRowViaHelper(m, 1, 500 + m.seq);
});
function init(): Model {
  return {
    flag: true,
    seq: 0,
    sub: { tag: "t0" },
    rows: [{ id: 1, score: 10 }, { id: 2, score: 20 }],
  };
}
function App(m: Focus<Model>) {
  return (
    <View>
      <Text>{"sum=" + sumScores(m) + " tag=" + m.sub.tag}</Text>
      <For each={m.rows} key={(r) => r.id}>
        {(r) => <Text>{r.id + "=" + r.score}</Text>}
      </For>
      <View debugName="btn-forof" onPress={() => doForOf(m)}><Text>forof</Text></View>
      <View debugName="btn-push" onPress={() => doPush(m)}><Text>push</Text></View>
      <View debugName="btn-early" onPress={() => doEarlyReturn(m)}><Text>early</Text></View>
      <View debugName="btn-subelem" onPress={() => doSubTxElem(m)}><Text>subelem</Text></View>
    </View>
  );
}
export default defineApp({ init, view: App });
"#;
    if let Err(e) = run_aot_vs_ref_differential(
        "case9_forof_multiparam_earlyreturn_mutualrec_and_subtx_elem",
        case9,
        &[
            DiffAction::Press("btn-forof"),
            DiffAction::Press("btn-push"),
            DiffAction::Press("btn-early"),
            DiffAction::Press("btn-early"),
            DiffAction::Press("btn-subelem"),
        ],
        false,
    ) {
        failures.push(e);
    }

    assert!(
        failures.is_empty(),
        "dirty_bit_soundness_adversarial_matrix_differential had {} failure(s):\n\n{}",
        failures.len(),
        failures.join("\n\n---\n\n")
    );
}

#[test]
fn dirty_bit_interprocedural_and_aliasing_fuzz_differential() {
    let mut failures: Vec<String> = Vec::new();
    for seed in 0..48u64 {
        let mut s = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let mut next = || -> u64 {
            s = s
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            s >> 33
        };

        let hop_depth = (next() % 5) + 1; // 1..=5 helper styles (multi-hop, for..of, subTx-in-helper, DraftArray-in-helper)
        let helper_call_mode = next() % 4; // 0: direct, 1: cond, 2: mixed direct row0 + helper, 3: indirect fn
        let alias_mode = next() % 5; // 0: branch alias, 1: nullable alias, 2: ternary alias, 3: ternary LHS, 4: row alias
        let arr_mode = next() % 5; // 0: swap, 1: nested meta, 2: push/removeAt, 3: sortBy/move, 4: whole-array replace same keys
        let use_view_helper = (next() % 2) == 0;
        let init_rows = ((next() % 3) + 2) as usize; // 2..=4 rows

        let mut rows_init = String::new();
        for i in 0..init_rows {
            rows_init.push_str(&format!(
                "{{ id: {}, title: \"R{}\", score: {}, meta: {{ tag: \"t{}\" }} }},",
                i + 1,
                i + 1,
                (i + 1) * 10,
                i
            ));
        }

        let helper_chain = match hop_depth {
            1 => r#"
function h1(m: Draft<Model>, delta: number): void {
  m.scrollFrac = (m.scrollFrac + delta) % 40;
  m.subA.val += delta;
  if (m.rows.length > 0) {
    m.rows[0]!.title = "H1-" + m.internal;
    m.rows[0]!.meta.tag = "m" + m.internal;
  }
}
"#
            .to_owned(),
            2 => r#"
function h2(sub: Draft<Sub>, rows: Draft<Row[]>, seq: number): void {
  sub.val += 2;
  sub.label = "L" + seq;
  if (rows.length > 0) {
    rows[rows.length - 1]!.score += 3;
    rows[0]!.meta.tag = "m2-" + seq;
  }
}
function h1(m: Draft<Model>, delta: number): void {
  m.scrollFrac = (m.scrollFrac + delta) % 40;
  h2(m.subA, m.rows, m.internal);
}
"#
            .to_owned(),
            3 => r#"
function h3(meta: Draft<Meta>, seq: number): void {
  meta.tag = "m3-" + seq;
}
function h2(m: Draft<Model>, seq: number): void {
  m.subB.val += 3;
  if (m.rows.length > 0) {
    h3(m.rows[0]!.meta, seq);
    m.rows[0]!.title = "H3-" + seq;
  }
}
function h1(m: Draft<Model>, delta: number): void {
  m.scrollFrac = (m.scrollFrac + delta) % 40;
  h2(m, m.internal);
}
"#
            .to_owned(),
            4 => r#"
function h1(m: Draft<Model>, delta: number): void {
  m.scrollFrac = (m.scrollFrac + delta) % 40;
  for (const r of m.rows) {
    r.score += 1;
    r.meta.tag = "fo" + m.internal;
  }
  if (m.rows.length >= 2) {
    m.rows.swap(0, m.rows.length - 1);
  }
}
"#
            .to_owned(),
            _ => r#"
const subBump = tx<Sub, [number]>((sub, d) => {
  sub.val += d;
  sub.label = "ST" + sub.val;
});
function h1(m: Draft<Model>, delta: number): void {
  m.scrollFrac = (m.scrollFrac + delta) % 40;
  subBump(m.subA, delta);
  if (m.rows.length >= 2) {
    m.rows.sortBy((r) => -r.score);
    m.rows[1]!.title = "HS-" + m.internal;
  }
}
"#
            .to_owned(),
        };

        let tx_helper_body = match helper_call_mode {
            0 => "m.internal += 1; h1(m, 5);",
            1 => "m.internal += 1; if (m.flag) { h1(m, 7); } m.flag = !m.flag;",
            2 => {
                "m.internal += 1; if (m.rows.length > 0) { m.rows[0]!.title = \"DIR-\" + m.internal; } h1(m, 3);"
            }
            _ => "m.internal += 1; const fn = m.flag ? h1 : hAlt; fn(m, 4); m.flag = !m.flag;",
        };

        let tx_alias_body = match alias_mode {
            0 => {
                "m.internal += 1; let b = m.subA; if (m.pickB) { b = m.subB; } b.val += 4; b.label = \"B\" + m.internal; m.pickB = !m.pickB;"
            }
            1 => {
                "m.internal += 1; let b: Sub | null = m.subB; if (m.pickB) { b = null; } if (b !== null) { b.val += 6; b.label = \"N\" + m.internal; } m.pickB = !m.pickB;"
            }
            2 => {
                "m.internal += 1; const b = m.pickB ? m.subB : m.subA; b.val += 5; b.label = \"T\" + m.internal; m.pickB = !m.pickB;"
            }
            3 => "m.internal += 1; (m.pickB ? m.subB : m.subA).val += 8; m.pickB = !m.pickB;",
            _ => "m.internal += 1; const r = m.rows[0]!; r.score += 7;",
        };

        let tx_arr_body = match arr_mode {
            0 => "m.internal += 1; if (m.rows.length >= 2) { m.rows.swap(0, 1); }",
            1 => "m.internal += 1; m.rows[0]!.meta.tag = \"D\" + m.internal;",
            2 => {
                "m.internal += 1; if (m.rows.length < 5) { m.rows.push({ id: 50 + m.internal, title: \"P\" + m.internal, score: m.internal, meta: { tag: \"p\" } }); } else { m.rows.removeAt(0); }"
            }
            3 => {
                "m.internal += 1; if (m.rows.length >= 2) { m.rows.move(0, m.rows.length - 1); m.rows.sortBy((r) => r.id); }"
            }
            _ => {
                "m.internal += 1; m.rows = [{ id: 1, title: \"WR1-\" + m.internal, score: 10 + m.internal, meta: { tag: \"w1\" } }, { id: 2, title: \"WR2-\" + m.internal, score: 20 + m.internal, meta: { tag: \"w2\" } }];"
            }
        };

        let view_header = if use_view_helper {
            r#"
function readInner(m: Focus<Model>): string {
  let acc = m.subA.label + ":" + m.subB.val + "|";
  for (const r of m.rows) { acc += r.title + ":" + r.meta.tag + ";"; }
  return acc;
}
function readOuter(m: Focus<Model>): string { return readInner(m); }
"#
        } else {
            ""
        };
        let header_expr = if use_view_helper {
            "readOuter(m)"
        } else {
            "m.subA.label + ':' + m.subB.val + '|' + m.rows[0]!.title + ':' + m.rows[0]!.meta.tag"
        };

        let src = format!(
            r#"
import {{ defineApp, View, Text, For, Show, tx, count, type Focus, type Draft }} from "perceus-ui";
interface Meta {{ tag: string; }}
interface Row {{ id: number; title: string; score: number; meta: Meta; }}
interface Sub {{ val: number; label: string; }}
interface Model {{
  internal: number;
  flag: boolean;
  pickB: boolean;
  scrollFrac: number;
  subA: Sub;
  subB: Sub;
  rows: Row[];
}}
function hAlt(m: Draft<Model>, delta: number): void {{
  m.subB.val += delta;
  m.subB.label = "ALT" + m.internal;
}}
{helper_chain}
{view_header}
const actHelper = tx<Model>((m) => {{ {tx_helper_body} }});
const actAlias = tx<Model>((m) => {{ {tx_alias_body} }});
const actArr = tx<Model>((m) => {{ {tx_arr_body} }});
const actPan = tx<Model, [number]>((m, dy) => {{
  m.internal += 1;
  h1(m, Math.round(Math.abs(dy)));
}});
function init(): Model {{
  return {{
    internal: 0,
    flag: true,
    pickB: false,
    scrollFrac: 0,
    subA: {{ val: 1, label: "a" }},
    subB: {{ val: 2, label: "b" }},
    rows: [{rows_init}],
  }};
}}
function App(m: Focus<Model>) {{
  return (
    <View>
      <Text>{{{header_expr}}}</Text>
      <Text>{{"A=" + m.subA.val + " B=" + m.subB.val + " C=" + count(m.rows, (r) => r.score > 15)}}</Text>
      <Show when={{m.subA.val > 3}}>
        <Text>{{"BIG:" + m.subA.label}}</Text>
      </Show>
      <View debugName="pan-box" style={{{{ translateY: -m.scrollFrac }}}} onPanMove={{(e) => actPan(m, e.dy)}}>
        <For each={{m.rows}} key={{(r) => r.id}}>
          {{(r) => <Text>{{r.title + "/" + r.score + "/" + r.meta.tag}}</Text>}}
        </For>
      </View>
      <View debugName="b-helper" onPress={{() => actHelper(m)}}><Text>h</Text></View>
      <View debugName="b-alias" onPress={{() => actAlias(m)}}><Text>a</Text></View>
      <View debugName="b-arr" onPress={{() => actArr(m)}}><Text>r</Text></View>
    </View>
  );
}}
export default defineApp({{ init, view: App }});
"#
        );

        let mut actions = Vec::new();
        for step in 0..8 {
            match next() % 4 {
                0 => actions.push(DiffAction::Press("b-helper")),
                1 => actions.push(DiffAction::Press("b-alias")),
                2 => actions.push(DiffAction::Press("b-arr")),
                _ => actions.push(DiffAction::Pan(
                    "pan-box",
                    (step as u32) + 1,
                    (50, 120),
                    (50, 70),
                    5,
                )),
            }
        }

        if let Err(e) =
            run_aot_vs_ref_differential(&format!("fuzz_seed_{seed}"), &src, &actions, false)
        {
            failures.push(e);
            if failures.len() >= 6 {
                break;
            }
        }
    }

    assert!(
        failures.is_empty(),
        "dirty_bit_interprocedural_and_aliasing_fuzz_differential found {} failure(s):\n\n{}",
        failures.len(),
        failures.join("\n\n---\n\n")
    );
}

/// Regression tests for bugs caught by `TxPlan` shadow cross-checking (`Implementation §2.12`):
/// 1. `split_balanced_arg_slices` `argc == 1` shortcut previously matched inner 1-arg calls like
///    `Math.round(m.elapsedMs)` inside `m.laps.push({ index: idx, elapsedMs: Math.round(m.elapsedMs) })`.
/// 2. `join_sym_val` previously degraded `SymVal::Workspace` and `SymVal::SliceMethod` to `Unknown`
///    across ternary joins (`ws[i] = cond ? a : b`, `m.laps.push(cond ? x : y)`), dropping dirty bits.
#[test]
fn tx_plan_shadow_regression_nested_one_arg_push_and_ternary_buffer_write() {
    let src = r#"
import { defineApp, View, Text, For, Index, buffer, tx, type Draft, type Focus } from "perceus-ui";

interface Lap { id: number; ms: number; tag: string; }
interface Model {
  flag: boolean;
  elapsed: number;
  laps: Lap[];
}

const levels = buffer(Float32Array, 2);

const pushNestedCall = tx((d: Draft<Model>) => {
  d.elapsed += 12.6;
  const idx = d.laps.length + 1;
  d.laps.push({ id: idx, ms: Math.round(d.elapsed), tag: "lap" });
});

const pushTernaryAndBuffer = tx((d: Draft<Model>) => {
  d.flag = !d.flag;
  const nextId = d.laps.length + 100;
  d.laps.push(
    d.flag
      ? { id: nextId, ms: 1, tag: "yes" }
      : { id: nextId, ms: 0, tag: "no" },
  );
  levels[0] = d.flag ? 3 : 1;
  levels[1] = d.elapsed > 20 ? 9 : d.elapsed > 10 ? 5 : 2;
});

function App(m: Focus<Model>) {
  return (
    <View>
      <Text>{`elapsed=${Math.round(m.elapsed)} count=${m.laps.length}`}</Text>
      <For each={m.laps} key={(it) => it.id}>
        {(it) => <Text>{`${it.id}:${it.ms}:${it.tag}`}</Text>}
      </For>
      <Index each={levels}>
        {(v, i) => <Text>{`lvl[${i}]=${v}`}</Text>}
      </Index>
      <View debugName="btn-lap" onPress={() => pushNestedCall(m)}><Text>lap</Text></View>
      <View debugName="btn-tern" onPress={() => pushTernaryAndBuffer(m)}><Text>tern</Text></View>
    </View>
  );
}

export default defineApp({
  init: (): Model => ({ flag: false, elapsed: 0, laps: [] }),
  view: App,
});
"#;
    run_aot_vs_ref_differential(
        "tx_plan_shadow_regression_nested_one_arg_push_and_ternary_buffer_write",
        src,
        &[
            DiffAction::Press("btn-lap"),
            DiffAction::Press("btn-tern"),
            DiffAction::Press("btn-lap"),
            DiffAction::Press("btn-tern"),
        ],
        true,
    )
    .expect("nested 1-arg push and ternary buffer/array write must match reference backend");
}

/// Phase 2 verification (`Implementation §2.6, §2.12`):
/// 1. Event handlers compile as ordinary hoisted functions (no `HandlerStmt` mini-language),
///    supporting arbitrary JS control flow (`if`/`else`, local variables, conditional `tx` dispatch,
///    and mixed `local` state + `tx` updates in one handler).
/// 2. `UiBuildReport` derives component slots from `ViewPlan` and transaction write sets from `TxPlan`.
#[test]
fn phase2_handler_control_flow_and_plan_driven_reports_differential() {
    let src = r#"
import { defineApp, View, Text, Show, local, tx, type Draft, type Focus } from "perceus-ui";

interface Model {
  count: number;
  resetCount: number;
  showExtra: boolean;
}

const setCount = tx((d: Draft<Model>, next: number) => {
  d.count = next;
});

const resetAll = tx((d: Draft<Model>) => {
  d.count = 0;
  d.resetCount += 1;
  d.showExtra = !d.showExtra;
});

function App(m: Focus<Model>) {
  const ui = local({ clicks: 0 });
  return (
    <View>
      <Text>{`count=${m.count} resets=${m.resetCount} clicks=${ui.clicks}`}</Text>
      <Show when={m.showExtra}>
        <Text>extra-a</Text>
        <Text>extra-b</Text>
      </Show>
      <View
        debugName="btn-branch"
        onPress={() => {
          ui.clicks += 1;
          const next = m.count + 2;
          if (next >= 6) {
            resetAll(m);
          } else {
            setCount(m, next);
          }
        }}
      >
        <Text>step</Text>
      </View>
    </View>
  );
}

export default defineApp({
  init: (): Model => ({ count: 0, resetCount: 0, showExtra: false }),
  view: App,
});
"#;
    run_aot_vs_ref_differential(
        "phase2_handler_control_flow_and_plan_driven_reports_differential",
        src,
        &[
            DiffAction::Press("btn-branch"),
            DiffAction::Press("btn-branch"),
            DiffAction::Press("btn-branch"),
            DiffAction::Press("btn-branch"),
            DiffAction::Press("btn-branch"),
            DiffAction::Press("btn-branch"),
        ],
        true,
    )
    .expect("arbitrary JS control flow inside hoisted event handler must match reference backend");

    let opt = build_virtual_single(src).expect("strict build must succeed");
    assert_eq!(opt.build_report.components.len(), 1);
    assert_eq!(opt.build_report.components[0].name, "App");
    assert!(opt.build_report.components[0].loc_num_slots >= 1);
    assert_eq!(opt.build_report.transactions.len(), 2);
    assert!(
        opt.build_report
            .transactions
            .iter()
            .any(|t| t.name == "resetAll"
                && t.write_paths.contains(&"count".to_owned())
                && t.write_paths.contains(&"resetCount".to_owned())
                && t.write_paths.contains(&"showExtra".to_owned())),
        "TxPlan-driven build report must list exact write paths: {:?}",
        opt.build_report.transactions
    );
}

// Regression test for AX333 `PUI801` fixes (`string.length` / char indexing, 2A generalized
// multi-hop & field-indexed draft slice aliases, 2D nested `DraftArray` methods/element writes,
// value-returning `removeAt`/`pop` linear clone, and 2B read-only `SubLocal` borrow intervals
// inside `TreeUniqueInOut` transactions).
#[test]
fn ax_pui801_string_length_2d_nested_arrays_aliases_and_remove_move_differential() {
    let src = r##"
import { defineApp, View, Text, For, tx, type Draft, type Focus } from "perceus-ui";

interface TodoItem {
  id: number;
  text: string;
  done: boolean;
  votes: number;
}

interface TodoList {
  id: number;
  title: string;
  todos: TodoItem[];
}

interface Model {
  activeListIndex: number;
  nextTodoId: number;
  draftText: string;
  totalVotes: number;
  tags: string[];
  lists: TodoList[];
  archive: TodoItem[];
}

// 1. `string.length`, `string[i]`, and `string` method borrow in `tx` (`0` `SubtreeEscape`)
const appendKey = tx((m: Draft<Model>, ch: string) => {
  if (m.draftText.length >= 24) return;
  const prefix = m.draftText.length > 0 ? m.draftText[0] : "";
  m.draftText = m.draftText + ch;
  if (prefix === "#" && m.draftText.length >= 3) {
    m.tags.push(m.draftText.slice(1));
  }
});

// 2. 2A: Field-indexed alias (`m.lists[m.activeListIndex]`) + chained alias (`list.todos`)
//    + JS evaluation-order preservation when `m.activeListIndex` mutates mid-transaction!
const commitDraftToActiveAndAdvance = tx((m: Draft<Model>) => {
  if (m.lists.length === 0 || m.draftText.length === 0) return;
  const list = m.lists[m.activeListIndex];
  const todos = list.todos;
  const id = m.nextTodoId;
  m.nextTodoId = id + 1;
  // Mutate `m.activeListIndex` BEFORE writing through `todos` / `list`: hoisted index temp
  // must still target the list that was active when `const list = ...` executed!
  m.activeListIndex = (m.activeListIndex + 1) % m.lists.length;
  todos.push({ id, text: m.draftText, done: false, votes: 1 });
  list.title = list.title + "!";
  m.draftText = "";
});

// 3. 2A: 3-level chained alias + 2D nested array element field direct/compound/postfix writes
//    + 2D nested `removeWhere` inline predicate!
const toggleVoteAndPrune = tx((m: Draft<Model>, listIdx: number) => {
  if (listIdx < 0 || listIdx >= m.lists.length) return;
  const list = m.lists[listIdx];
  const todos = list.todos;
  if (todos.length > 0) {
    const first = todos[0];
    first.done = !first.done;
    first.votes += 2;
    first.votes++;
  }
  todos.removeWhere((t) => t.done && t.votes > 5);
});

// 4. 2A + 2B: Value-returning `removeAt` / `pop` (`bringToFront` & cross-array archive move)
//    + loop read-only `SubLocal` borrow scan before mutating `m.totalVotes`!
const rotateListAndArchiveLast = tx((m: Draft<Model>) => {
  if (m.lists.length > 1) {
    const front = m.lists.removeAt(0);
    m.lists.push(front);
  }
  if (m.lists.length > 0 && m.lists[0].todos.length > 0) {
    const popped = m.lists[0].todos.pop();
    if (popped) {
      m.archive.push(popped);
    }
  }
  // 2B: Read-only `SubLocal` inside a loop (`const a = i === 0 ? ... : ...` cannot be statically
  // path-inlined by 2A, so Perceus 2B borrows `a` across the read interval and clears before write!)
  let sum = 0;
  for (let i = 0; i < m.archive.length; i++) {
    const a = i >= 0 ? m.archive[i] : m.archive[0];
    sum += a.votes + a.text.length;
  }
  m.totalVotes = sum;
});

function init(): Model {
  return {
    activeListIndex: 0,
    nextTodoId: 10,
    draftText: "#hi",
    totalVotes: 0,
    tags: ["boot"],
    lists: [
      {
        id: 1,
        title: "Work",
        todos: [
          { id: 1, text: "Ship PUI", done: false, votes: 1 },
          { id: 2, text: "Test Tab5", done: false, votes: 2 },
        ],
      },
      {
        id: 2,
        title: "Home",
        todos: [{ id: 3, text: "Coffee", done: false, votes: 4 }],
      },
    ],
    archive: [],
  };
}

function App(m: Focus<Model>) {
  const tag0Len = m.tags.length > 0 ? m.tags[0].length : 0;
  return (
    <View>
      <Text>{`draft=${m.draftText}(${m.draftText.length}) active=${m.activeListIndex} votes=${m.totalVotes} t0=${tag0Len} arch=${m.archive.length}`}</Text>
      <For each={m.lists} key={(l) => l.id}>
        {(l) => (
          <View>
            <Text>{`${l.title}:${l.todos.length}`}</Text>
            <For each={l.todos} key={(t) => t.id}>
              {(t) => <Text>{`${t.id}=${t.text}(${t.text.length})/${t.done ? "Y" : "N"}/${t.votes}`}</Text>}
            </For>
          </View>
        )}
      </For>
      <View debugName="b-key" onPress={() => appendKey(m, "x")}><Text>k</Text></View>
      <View debugName="b-commit" onPress={() => commitDraftToActiveAndAdvance(m)}><Text>c</Text></View>
      <View debugName="b-vote0" onPress={() => toggleVoteAndPrune(m, 0)}><Text>v</Text></View>
      <View debugName="b-rot" onPress={() => rotateListAndArchiveLast(m)}><Text>r</Text></View>
    </View>
  );
}

export default defineApp({ init, view: App });
"##;

    run_aot_vs_ref_differential(
        "ax_pui801_string_length_2d_nested_arrays_aliases_and_remove_move_differential",
        src,
        &[
            DiffAction::Press("b-key"),
            DiffAction::Press("b-commit"),
            DiffAction::Press("b-vote0"),
            DiffAction::Press("b-vote0"),
            DiffAction::Press("b-rot"),
            DiffAction::Press("b-key"),
            DiffAction::Press("b-commit"),
            DiffAction::Press("b-rot"),
        ],
        true,
    )
    .expect("strict AOT build and differential execution must succeed with 0 PUI801 diagnostics");
}

/// Regression test for 1A (large single-component view & subscriptions exceeding the old 16,384-word
/// liveness cap without spilling the 256-register window) and 1C (human-readable unit/tx names,
/// inner statement line spans, and soundness rejection when a non-inlinable `SubLocal` genuinely
/// lives across a destructive array mutation).
#[test]
fn ax_pui801_large_view_liveness_1a_and_precise_diagnostics_1c() {
    // 1. 1A: Build a single large component with 140 derived local bindings and 90 conditional/text
    //    bindings (> 20,000 liveness bitset words, previously failing `$M1` with `liveness table exceeded limit`).
    let mut derived = String::new();
    let mut jsx_rows = String::new();
    for i in 0..140 {
        derived.push_str(&format!(
            "  const d{i} = (m.count + {i}) * 2 + m.title.length;\n"
        ));
    }
    for i in 0..90 {
        jsx_rows.push_str(&format!(
            "      <Show when={{m.count >= 0}}><Text>{{`r{i}=${{d{i}}}+${{d{}}}`}}</Text></Show>\n",
            (i + 50) % 140
        ));
    }
    let large_view_src = format!(
        r#"
import {{ defineApp, View, Text, Show, tx, type Draft, type Focus, type Sub }} from "perceus-ui";
interface Item {{ id: number; label: string; }}
interface Model {{ count: number; title: string; items: Item[]; }}
const inc = tx((m: Draft<Model>) => {{ m.count += 1; }});
function subscriptions(m: Focus<Model>, sub: Sub): void {{
  if (m.count > 1000) {{
    sub.after(500, () => inc(m), {{ restartOn: m.count }});
  }}
}}
function MegaDashboard(m: Focus<Model>) {{
{derived}
  return (
    <View debugName="mega-inc" onPress={{() => inc(m)}}>
{jsx_rows}
    </View>
  );
}}
export default defineApp({{
  init: (): Model => ({{ count: 1, title: "linear", items: [{{ id: 1, label: "a" }}] }}),
  view: MegaDashboard,
  subscriptions,
}});
"#
    );
    let large_built = build_virtual_single(&large_view_src)
        .expect("1A: large single-component view (>16,384 liveness words) must pass strict Perceus qualification");
    let mut host = HeadlessProtocolHost::mount(&large_built.oxc_bytes, None);
    host.press_debug_name("mega-inc");
    assert!(
        host.visible_text().contains("r0=10+110"),
        "unexpected rendered text after patch: {}",
        host.visible_text()
    );

    // 2. 1C + 2B Soundness: Holding a non-inlinable `SubLocal` (`cond ? m.items[0] : m.items[1]`)
    //    LIVE across `m.items.clear()` MUST still be rejected in strict mode with `PUI801`,
    //    naming transaction `holdAcrossClear` and pointing to the inner escape line (not line 1)!
    let unsafe_across_clear = r#"
import { defineApp, View, Text, tx, type Draft, type Focus } from "perceus-ui";
interface Item { id: number; score: number; }
interface Model { flag: boolean; saved: number; items: Item[]; }
const holdAcrossClear = tx((m: Draft<Model>) => {
  const n = m.items.length;
  if (n < 2) return;
  const victim = m.flag ? m.items[0] : m.items[1];
  m.items.clear();
  m.saved = victim.score;
});
function App(m: Focus<Model>) {
  return <View onPress={() => holdAcrossClear(m)}><Text>{m.saved}</Text></View>;
}
export default defineApp({
  init: (): Model => ({ flag: true, saved: 0, items: [{ id: 1, score: 7 }, { id: 2, score: 9 }] }),
  view: App,
});
"#;
    let diags = check_virtual_single(unsafe_across_clear);
    let p801 = assert_has_diag_code(&diags, "PUI801");
    assert!(
        p801.message.contains("`holdAcrossClear`"),
        "1C: PUI801 must display human-readable transaction name `holdAcrossClear`, got: {}",
        p801.message
    );
    assert!(
        p801.span.start_line >= 7 && p801.span.start_line <= 9,
        "1C: PUI801 span must point directly to the inner escaping read line (8), got line {}: {:?}",
        p801.span.start_line,
        p801.span
    );
}

#[test]
fn ax333_v2_theme_consts_large_local_closures_many_args_tx_and_fragment() {
    // 1. Multi-module static theme object resolution (`WIN98.*` & nested `WIN98.button.primary`),
    //    `local({...})` with 30 fields mutated inside named preamble closures (`const settle = () => ...`),
    //    sub-`tx` composition with >8 arguments (`argc = 11`), and multi-root `<>...</>` Fragment child components!
    let theme_ts = r#"
export const BASE_ROW = "flex flex-row items-center";
export const WIN98 = {
  desktop: "bg-[#008080] relative overflow-hidden",
  panel: "bg-[#c0c0c0] bevel-[#ffffff,#404040,#dfdfdf,#808080]",
  btn: `${BASE_ROW} justify-center bg-[#c0c0c0] bevel-[#ffffff,#404040,#dfdfdf,#808080]`,
  btnPressed: `${BASE_ROW} justify-center bg-[#b5b5b5] bevel-[#404040,#ffffff,#808080,#dfdfdf]`,
  nested: {
    badge: "px-2 py-1 bg-[#000080]",
  },
} as const;
"#;

    let app_tsx = r#"
import { defineApp, View, Text, Show, tx, local, cx, type Draft, type Focus } from "perceus-ui";
import { WIN98 } from "./theme";

interface Row {
  id: number;
  status: number;
  prio: number;
  sum: number;
}

interface Model {
  active: boolean;
  total: number;
  rows: Row[];
}

const applyManyArgs = tx((
  m: Draft<Model>,
  rowIdx: number,
  a1: number,
  a2: number,
  a3: number,
  a4: number,
  a5: number,
  a6: number,
  a7: number,
  a8: number,
  a9: number,
) => {
  const s = a1 + a2 + a3 + a4 + a5 + a6 + a7 + a8 + a9;
  m.total = s;
  if (rowIdx >= 0 && rowIdx < m.rows.length) {
    m.rows[rowIdx].status = a1;
    m.rows[rowIdx].prio = a2;
    m.rows[rowIdx].sum = s;
  }
});

const commitAll = tx((m: Draft<Model>, base: number) => {
  applyManyArgs(m, 0, base + 1, base + 2, 3, 4, 5, 6, 7, 8, 9);
  m.active = !m.active;
});

function ChromeBtn(props: { debugName?: string; label: string; active: boolean; class?: string; onTap: () => void }) {
  return (
    <View
      debugName={props.debugName}
      class={cx(props.active ? WIN98.btnPressed : WIN98.btn, props.class)}
      onPress={props.onTap}
    >
      <Text class="text-xs text-black">{props.label}</Text>
    </View>
  );
}

function MultiPaneFragment(props: { total: number; active: boolean; onCommit: () => void }) {
  return (
    <>
      <View class={cx(WIN98.panel, "absolute flex flex-col")} style={{ insetL: 8, insetT: 8, width: 120, height: 40 }}>
        <Text class="text-xs text-black">{"total=" + props.total}</Text>
      </View>
      <View class="absolute" style={{ insetL: 140, insetT: 8, width: 90, height: 32 }}>
        <ChromeBtn
          debugName="btn-frag-commit"
          label="Commit10"
          active={props.active}
          class={WIN98.nested.badge}
          onTap={props.onCommit}
        />
      </View>
    </>
  );
}

function App(m: Focus<Model>) {
  const ui = local({
    a1: 0, a2: 0, a3: 0, a4: 0, a5: 0, a6: 0, a7: 0, a8: 0, a9: 0, a10: 0,
    a11: 0, a12: 0, a13: 0, a14: 0, a15: 0, a16: 0, a17: 0, a18: 0, a19: 0, a20: 0,
    a21: 0, a22: 0, a23: 0, a24: 0, a25: 0, a26: 0, a27: 0, a28: 0, a29: 0, a30: 0,
  });

  const settle = () => {
    ui.a1 = ui.a1 + 10;
    ui.a12 = 2;
    ui.a30 = 5;
    commitAll(m, ui.a1);
  };

  return (
    <View class={cx(WIN98.desktop, "w-[480px] h-[272px]")}>
      <MultiPaneFragment total={m.total + ui.a30} active={m.active} onCommit={() => { settle(); }} />
      <Show when={m.active}>
        <View debugName="btn-direct-settle" class={WIN98.btn} onPress={settle}>
          <Text>{"row0=" + m.rows[0].sum + "/" + ui.a12}</Text>
        </View>
      </Show>
    </View>
  );
}

export default defineApp({
  init: (): Model => ({
    active: false,
    total: 0,
    rows: [{ id: 1, status: 0, prio: 0, sum: 0 }],
  }),
  view: App,
});
"#;

    let mut strict_opts = UiBuildOptions::default();
    strict_opts.check.strict_mode = true;
    let built = build_virtual_files(
        "/virtual/app.tsx",
        &[("/virtual/theme.ts", theme_ts), ("/virtual/app.tsx", app_tsx)],
        strict_opts,
    )
    .expect("strict multi-module build with WIN98 const theme, 30-field local closure, 10-arg sub-tx, and Fragment must succeed");

    // Verify `styles.json` actually contains the resolved WIN98 bevel & desktop tokens!
    assert!(
        built.styles_json.contains("bg-[#008080]")
            && built
                .styles_json
                .contains("bevel-[#ffffff,#404040,#dfdfdf,#808080]"),
        "styles.json must include statically resolved WIN98 theme tokens! got:\n{}",
        built.styles_json
    );
    assert!(
        built.styles_json.contains("bg-[#000080]"),
        "styles.json must include nested WIN98.nested.badge forwarded via props.class! got:\n{}",
        built.styles_json
    );

    // Execute in HeadlessProtocolHost and verify Fragment children + 30-field local + 10-arg sub-tx!
    let mut host = HeadlessProtocolHost::mount(&built.oxc_bytes, None);
    assert!(
        host.visible_text().contains("total=0"),
        "initial render mismatch: {}",
        host.visible_text()
    );
    host.press_debug_name("btn-frag-commit");
    // base = 10 -> s = 11 + 12 + 3 + 4 + 5 + 6 + 7 + 8 + 9 = 65; total + ui.a30 (5) = 70
    assert!(
        host.visible_text().contains("total=70") && host.visible_text().contains("row0=65/2"),
        "after press_debug_name(btn-frag-commit): {}",
        host.visible_text()
    );
    host.press_debug_name("btn-direct-settle");
    // base = 20 -> s = 21 + 22 + 3 + 4 + 5 + 6 + 7 + 8 + 9 = 85; total + ui.a30 (5) = 90
    assert!(
        host.visible_text().contains("total=90"),
        "after press_debug_name(btn-direct-settle): {}",
        host.visible_text()
    );

    // 2. Soundness: Mutable `let` object or runtime variable in `cx(...)` inside a child component
    //    MUST NOT slip through `is_allowed_prop_class_forward` — it MUST emit `PUI502`!
    let illegal_dynamic_class_src = r#"
import { defineApp, View, Text, cx, type Focus } from "perceus-ui";
interface Model { n: number; }
let MUTABLE_THEME = { btn: "bg-[#ff0000]" };
function Child(props: { label: string }) {
  return <View class={cx(MUTABLE_THEME.btn, "flex")}><Text>{props.label}</Text></View>;
}
function App(m: Focus<Model>) {
  return <View><Child label={"" + m.n} /></View>;
}
export default defineApp({ init: (): Model => ({ n: 1 }), view: App });
"#;
    let dyn_diags = check_virtual_single(illegal_dynamic_class_src);
    assert_has_diag_code(&dyn_diags, "PUI502");

    // 3. Handler nested closure regression (`eff(m, () => {})`): must compile without bytecode stack underflow!
    let handler_closure_src = r#"
import { defineApp, View, Text, tx, type Draft, type Focus } from "perceus-ui";
interface PM { n: number; }
const eff = tx((m: Draft<PM>, _tag: number) => { m.n = m.n + 2; });
function App(m: Focus<PM>) {
  return (
    <View debugName="btn-clos" onPress={() => {
      const pick = [1, 3, 5].find((x) => x > 2) ?? 0;
      eff(m, pick);
    }}>
      <Text>{"n=" + m.n}</Text>
    </View>
  );
}
export default defineApp({ init: (): PM => ({ n: 0 }), view: App });
"#;
    let clos_built = build_virtual_single(handler_closure_src)
        .expect("inline closure inside event handler must compile with balanced bytecode stack");
    let mut clos_host = HeadlessProtocolHost::mount(&clos_built.oxc_bytes, None);
    clos_host.press_debug_name("btn-clos");
    assert!(
        clos_host.visible_text().contains("n=2"),
        "expected n=2 after handler closure press, got: {}",
        clos_host.visible_text()
    );
}

#[test]
fn monotonic_strictness_pure_total_handler_hoist_3way_differential_and_pui312_rejections() {
    // 1. 3-way lockstep differential verification:
    //    (a) Optimized AOT `.oxc` (Perceus ON + Dirty Bits ON + Pure-Total Handler Scalar Hoisting)
    //    (b) Optimized AOT `.oxc` (Perceus ON + Dirty Bits OFF — catches any missing handler read-set dirty bits!)
    //    (c) Pure Standard JS Lexical Closure Oracle (`build_ui_reference_entry`, zero fake capture proxy!)
    //
    //    Specifically includes `undoStack: number[]` which is NEVER rendered anywhere in JSX —
    //    ONLY read inside event handlers (`m.undoStack.length > 0`, `Math.max(0, m.undoStack.length - 1)`)!
    let app_src = r#"
import {
  defineApp, View, Text, For, tx, count, includes, indexOf, find,
  type Draft, type Focus
} from "perceus-ui";

interface NodeBox {
  id: number;
  title: string;
  locked: boolean;
}

interface Selection {
  id: number;
}

interface Model {
  count: number;
  title: string;
  tags: string[];
  nodes: NodeBox[];
  undoStack: number[];
  selected: Selection | null;
  lastSummary: string;
}

function init(): Model {
  return {
    count: 2,
    title: "  affine-board  ",
    tags: ["grid", "snap"],
    nodes: [
      { id: 1, title: "A", locked: false },
      { id: 2, title: "B", locked: true },
      { id: 3, title: "CC", locked: false },
    ],
    undoStack: [],
    selected: null,
    lastSummary: "boot",
  };
}

function calcStep(m: Focus<Model>, mult: number): number {
  return Math.max(1, (m.nodes.length + m.title.trim().length) * mult - m.undoStack.length);
}

const canUndoReady = (m: Focus<Model>) =>
  m.undoStack.length > 0 && m.title.trim().startsWith("affine");

const formatDigest = (m: Focus<Model>): string =>
  m.title.trim().toUpperCase().slice(0, 6) + "/" + m.undoStack.length;

function joinUnlockedTitles(m: Focus<Model>): string {
  let out = "";
  for (let i = 0; i < m.nodes.length; i++) {
    if (!m.nodes[i]!.locked) {
      out = out === "" ? m.nodes[i]!.title : out + "," + m.nodes[i]!.title;
    }
  }
  return out;
}

const deferredCbs: Array<(mult: number) => void> = [];
function enqueueDeferred(cb: (mult: number) => void): void {
  deferredCbs.push(cb);
}
function drainDeferred(mult: number): void {
  const batch = deferredCbs.splice(0, deferredCbs.length);
  for (let i = 0; i < batch.length; i++) {
    batch[i]!(mult);
  }
}

const pushAction = tx((d: Draft<Model>, delta: number, summary: string) => {
  d.undoStack.push(d.count);
  d.count = d.count + delta;
  d.lastSummary = summary;
});

const popUndo = tx((d: Draft<Model>, remainingAfter: number) => {
  const prev = d.undoStack.pop();
  if (prev !== undefined) {
    d.count = prev;
    d.lastSummary = "undo-rem-" + remainingAfter;
  }
});

const toggleTag = tx((d: Draft<Model>, hasUrgent: boolean, snapIdx: number) => {
  if (hasUrgent) {
    d.tags.removeWhere((t) => t === "urgent");
  } else {
    d.tags.push("urgent");
  }
  d.lastSummary = "tag-" + snapIdx;
});

const toggleSelect = tx((d: Draft<Model>, wasNull: boolean, unlockedCnt: number) => {
  d.selected = wasNull ? { id: unlockedCnt } : null;
});

const renameTitle = tx((d: Draft<Model>, next: string) => {
  d.title = next;
});

function App(m: Focus<Model>) {
  const firstUnlocked = find(m.nodes, (n) => !n.locked);
  const hasUnlocked = firstUnlocked !== null;
  const firstTitle = firstUnlocked === null ? "?" : firstUnlocked.title;
  const csv = joinUnlockedTitles(m);

  const quickUndo = () => {
    if (canUndoReady(m)) {
      popUndo(m, Math.max(0, m.undoStack.length - 1));
    }
  };

  const scheduleBatch = (prefix: string) => {
    if (!hasUnlocked || csv === "") return;
    const snapHead = m.title.trim();
    // Mutate `m.title` immediately BEFORE deferred callbacks fire on a later tick,
    // verifying render-time cap slots (`firstTitle`, `m.undoStack.length`) are snapshotted
    // at closure-creation time and `for`-loop `const part` bindings close per iteration!
    renameTitle(m, "  mutated-after-click  ");
    const parts = csv.split(",");
    for (let i = 0; i < parts.length; i++) {
      const part = parts[i]!;
      enqueueDeferred((mult) => {
        pushAction(
          m,
          part.length * mult + m.undoStack.length,
          `${prefix}:${part}:${firstTitle}:${snapHead}`,
        );
      });
    }
  };

  // Forward-referenced sibling preamble helper + later `const` (mirrors `ConflictModal` `useServer -> txAdoptServerLocal`)!
  const forwardUseServer = () => {
    if (firstTitle === "none") return;
    forwardAdopt();
  };
  const forwardLabel = `fwd:${firstTitle}`;
  const forwardAdopt = () => {
    pushAction(m, 1, forwardLabel);
  };

  return (
    <View class="flex flex-col p-2">
      <Text>{`c=${m.count}|sum=${m.lastSummary}|tags=${m.tags.length}|sel=${m.selected === null ? "none" : "yes"}`}</Text>
      <View
        debugName="btn-push"
        onPress={() => {
          const delta = 3 + calcStep(m, 2);
          const digest = `${formatDigest(m)}:${m.title.trim().length}`;
          pushAction(m, delta, digest);
        }}
      >
        <Text>push</Text>
      </View>
      <View debugName="btn-undo-direct" onPress={quickUndo}>
        <Text>undo1</Text>
      </View>
      <View
        debugName="btn-undo-inline"
        onPress={() => {
          if (m.undoStack.length > 0 && m.title.includes("board")) {
            popUndo(m, m.undoStack.length - 1);
          }
        }}
      >
        <Text>undo2</Text>
      </View>
      <View
        debugName="btn-tag"
        onPress={() => {
          toggleTag(m, includes(m.tags, "urgent"), indexOf(m.tags, "snap"));
        }}
      >
        <Text>tag</Text>
      </View>
      <View
        debugName="btn-sel"
        onPress={() => {
          toggleSelect(m, m.selected === null, count(m.nodes, (n) => !n.locked));
        }}
      >
        <Text>sel</Text>
      </View>
      <View
        debugName="btn-rename"
        onPress={() => {
          renameTitle(m, m.title.trim() === "affine-board" ? "  other-doc  " : "  affine-board  ");
        }}
      >
        <Text>ren</Text>
      </View>
      <View debugName="btn-batch" onPress={() => scheduleBatch("B")}>
        <Text>batch</Text>
      </View>
      <View debugName="btn-drain" onPress={() => drainDeferred(2)}>
        <Text>drain</Text>
      </View>
      <View debugName="btn-forward" onPress={() => forwardUseServer()}>
        <Text>fwd</Text>
      </View>
      <For each={m.nodes} key={(n) => n.id}>
        {(node) => (
          <View
            debugName="row-node"
            onPress={() => {
              if (!node.locked && m.undoStack.length >= 0) {
                pushAction(m, node.title.length + m.undoStack.length, "node-" + node.title);
              }
            }}
          >
            <Text>{node.title}</Text>
          </View>
        )}
      </For>
    </View>
  );
}

export default defineApp({ init, view: App });
"#;

    let entry = PathBuf::from("/virtual/app.tsx");
    let mut files = BTreeMap::new();
    files.insert(entry.clone(), app_src.to_owned());

    let mut opt_on_cfg = UiBuildOptions::default();
    opt_on_cfg.check.virtual_files = Some(files.clone());
    opt_on_cfg.dirty_bits_enabled = true;
    let opt_on = build_ui_entry(&entry, &opt_on_cfg).expect("strict build (dirty bits ON)");

    let mut opt_off_cfg = UiBuildOptions::default();
    opt_off_cfg.check.virtual_files = Some(files.clone());
    opt_off_cfg.dirty_bits_enabled = false;
    let opt_off = build_ui_entry(&entry, &opt_off_cfg).expect("strict build (dirty bits OFF)");

    let ref_oracle =
        build_virtual_reference_single(app_src).expect("pure JS lexical reference oracle build");

    let mut h_on = HeadlessProtocolHost::mount(&opt_on.oxc_bytes, None);
    let mut h_off = HeadlessProtocolHost::mount(&opt_off.oxc_bytes, None);
    let mut h_ref = HeadlessProtocolHost::mount(&ref_oracle.oxc_bytes, None);

    let assert_3way = |step_label: &str,
                       a: &mut HeadlessProtocolHost,
                       b: &mut HeadlessProtocolHost,
                       r: &mut HeadlessProtocolHost| {
        let ma = a.encode_model();
        let mb = b.encode_model();
        let mr = r.encode_model();
        assert_eq!(
            ma, mr,
            "[{step_label}] Dirty-ON vs Pure-JS Oracle model mismatch"
        );
        assert_eq!(
            mb, mr,
            "[{step_label}] Dirty-OFF vs Pure-JS Oracle model mismatch"
        );
        assert_eq!(
            a.scene_checksum(),
            r.scene_checksum(),
            "[{step_label}] Dirty-ON vs Pure-JS Oracle scene mismatch:\nON:\n{}\nJS:\n{}",
            a.dump_tree(),
            r.dump_tree()
        );
        assert_eq!(
            b.scene_checksum(),
            r.scene_checksum(),
            "[{step_label}] Dirty-OFF vs Pure-JS Oracle scene mismatch"
        );
    };

    assert_3way("mount", &mut h_on, &mut h_off, &mut h_ref);

    let tape = [
        "btn-undo-direct", // undo on empty stack -> no-op!
        "btn-undo-inline", // undo on empty stack -> no-op!
        "btn-push",        // undoStack becomes [2], count updated!
        "btn-push",        // undoStack becomes [2, ...], digest uses updated undoStack.length!
        "btn-tag",         // adds "urgent"
        "btn-tag",         // removes "urgent"
        "btn-sel",         // null -> { id: 1 }
        "btn-sel",         // { id: 1 } -> null
        "btn-undo-inline", // pops 1 undo entry (tests handler-only `undoStack` dirty bit!)
        "btn-rename",      // changes title so `startsWith("affine")` becomes false
        "btn-undo-direct", // blocked by `startsWith("affine")` == false!
        "btn-rename",      // restores `"  affine-board  "`
        "btn-undo-direct", // now succeeds and pops remaining undo entry to empty!
        "btn-undo-direct", // empty again -> no-op!
        "btn-batch", // enqueues 2 per-iteration deferred closures & mutates title immediately!
        "btn-drain", // fires deferred closures on later tick with snapshotted lexical captures!
        "btn-rename", // `"  mutated-after-click  "` -> `"  affine-board  "` so quickUndo is enabled
        "btn-undo-direct", // pops 2nd batch action
        "btn-undo-direct", // pops 1st batch action back to count=2!
        "btn-forward", // forward-referenced sibling preamble helper (`forwardUseServer -> forwardAdopt`)!
        "btn-undo-direct", // pops forward action back to count=2!
    ];
    for (i, btn) in tape.iter().enumerate() {
        h_on.press_debug_name(btn);
        h_off.press_debug_name(btn);
        h_ref.press_debug_name(btn);
        assert_3way(
            &format!("step-{i}:{btn}"),
            &mut h_on,
            &mut h_off,
            &mut h_ref,
        );
    }
    assert!(
        h_on.visible_text().contains("c=2|"),
        "expected full undo back to initial count=2, got: {}",
        h_on.visible_text()
    );

    // 2. Monotonic-Strictness Compile-Time Rejections (`PUI312` in `--strict`, never silent behavioral drift!):
    // (2a) Non-total array indexing `m.items[0].id` inside event handler
    let bad_index_in_handler = r#"
import { defineApp, View, Text, tx, type Draft, type Focus } from "perceus-ui";
interface Item { id: number; }
interface Model { items: Item[]; picked: number; }
const pick = tx((d: Draft<Model>, id: number) => { d.picked = id; });
function App(m: Focus<Model>) {
  return (
    <View onPress={() => { if (m.items.length > 0) pick(m, m.items[0].id); }}>
      <Text>{"" + m.picked}</Text>
    </View>
  );
}
export default defineApp({ init: (): Model => ({ items: [], picked: 0 }), view: App });
"#;
    assert_has_diag_code(&check_virtual_single(bad_index_in_handler), "PUI312");

    // (2b) Non-total nullable dereference `m.sel.id` inside event handler
    let bad_nullable_in_handler = r#"
import { defineApp, View, Text, tx, type Draft, type Focus } from "perceus-ui";
interface Sel { id: number; }
interface Model { sel: Sel | null; picked: number; }
const pick = tx((d: Draft<Model>, id: number) => { d.picked = id; });
function App(m: Focus<Model>) {
  return (
    <View onPress={() => { if (m.sel !== null) pick(m, m.sel.id); }}>
      <Text>{"" + m.picked}</Text>
    </View>
  );
}
export default defineApp({ init: (): Model => ({ sel: null, picked: 0 }), view: App });
"#;
    assert_has_diag_code(&check_virtual_single(bad_nullable_in_handler), "PUI312");

    // (2c) Storing non-scalar `Focus` array/object into a handler local variable (`const arr = m.items`)
    let bad_local_capture_in_handler = r#"
import { defineApp, View, Text, tx, type Draft, type Focus } from "perceus-ui";
interface Model { items: number[]; n: number; }
const bump = tx((d: Draft<Model>) => { d.n += 1; });
function App(m: Focus<Model>) {
  return (
    <View onPress={() => { const arr = m.items; if (arr.length > 0) bump(m); }}>
      <Text>{"" + m.n}</Text>
    </View>
  );
}
export default defineApp({ init: (): Model => ({ items: [1], n: 0 }), view: App });
"#;
    assert_has_diag_code(
        &check_virtual_single(bad_local_capture_in_handler),
        "PUI312",
    );

    // (2d) Reading `Focus` after `await` in an `async` event handler
    let bad_async_await_focus = r#"
import { defineApp, View, Text, tx, type Draft, type Focus } from "perceus-ui";
interface Model { count: number; }
const inc = tx((d: Draft<Model>, dlt: number) => { d.count += dlt; });
function App(m: Focus<Model>) {
  return (
    <View onPress={async () => { await Promise.resolve(); if (m.count > 0) inc(m, 1); }}>
      <Text>{"" + m.count}</Text>
    </View>
  );
}
export default defineApp({ init: (): Model => ({ count: 1 }), view: App });
"#;
    assert_has_diag_code(&check_virtual_single(bad_async_await_focus), "PUI312");

    // (2e) Calling a non-total helper (containing `m.items[0].id`) on `Focus` inside an event handler
    let bad_nontotal_helper_in_handler = r#"
import { defineApp, View, Text, tx, type Draft, type Focus } from "perceus-ui";
interface Item { id: number; }
interface Model { items: Item[]; picked: number; }
function firstIdUnsafe(m: Focus<Model>): number { return m.items[0].id; }
const pick = tx((d: Draft<Model>, id: number) => { d.picked = id; });
function App(m: Focus<Model>) {
  return (
    <View onPress={() => { if (m.items.length > 0) pick(m, firstIdUnsafe(m)); }}>
      <Text>{"" + m.picked}</Text>
    </View>
  );
}
export default defineApp({ init: (): Model => ({ items: [], picked: 0 }), view: App });
"#;
    assert_has_diag_code(
        &check_virtual_single(bad_nontotal_helper_in_handler),
        "PUI312",
    );

    // (2f) Because `pre()` holds no `Model` reference in the single compiled backend (`D17`),
    //      impossible handler `Focus` escapes (`bad_index_in_handler`) are hard errors even in
    //      `--permissive` mode, whereas real permissive speed findings (`[...d.items]` in `tx` +
    //      pure-total handler hoisting) still compile and run cleanly under `--permissive`!
    let mut bad_perm_files = BTreeMap::new();
    let bad_perm_entry = PathBuf::from("/virtual/bad_perm.tsx");
    bad_perm_files.insert(bad_perm_entry.clone(), bad_index_in_handler.to_owned());
    let mut bad_perm_opts = UiBuildOptions::default();
    bad_perm_opts.check.strict_mode = false;
    bad_perm_opts.check.virtual_files = Some(bad_perm_files);
    assert!(
        build_ui_entry(&bad_perm_entry, &bad_perm_opts).is_err(),
        "non-total handler Focus indexing must fail even in permissive mode rather than emitting broken bytecode"
    );

    let valid_permissive_app = r#"
import { defineApp, View, Text, tx, type Draft, type Focus } from "perceus-ui";
interface Model { items: number[]; count: number; }
const copyPush = tx((d: Draft<Model>, v: number) => {
  d.items = [...d.items, v];
  d.count = d.items.length;
});
function App(m: Focus<Model>) {
  return (
    <View debugName="btn-perm" onPress={() => { if (m.items.length < 5) copyPush(m, m.items.length + 1); }}>
      <Text>{`cnt=${m.count}`}</Text>
    </View>
  );
}
export default defineApp({ init: (): Model => ({ items: [1], count: 1 }), view: App });
"#;
    let mut perm_files = BTreeMap::new();
    let perm_entry = PathBuf::from("/virtual/perm.tsx");
    perm_files.insert(perm_entry.clone(), valid_permissive_app.to_owned());
    let mut perm_opts = UiBuildOptions::default();
    perm_opts.check.strict_mode = false;
    perm_opts.check.virtual_files = Some(perm_files);
    let perm_built =
        build_ui_entry(&perm_entry, &perm_opts).expect("permissive speed finding must still build");
    assert!(perm_built.build_report.finding_count >= 1);
    let mut perm_host = HeadlessProtocolHost::mount(&perm_built.oxc_bytes, None);
    perm_host.press_debug_name("btn-perm");
    assert_eq!(perm_host.visible_text().trim(), "cnt=2");
}

#[test]
fn native_style_transitions_animate_on_patch_and_snap_during_drag() {
    let src = r#"
/** @jsxImportSource perceus-ui */
import { defineApp, View, Text, tx, type Draft, type Focus } from "perceus-ui";

interface Model {
  x: number;
  y: number;
  z: number;
  dragging: boolean;
}

const moveStatic = tx((d: Draft<Model>) => {
  d.x += 120;
  d.z += 1;
});

const dragStep = tx((d: Draft<Model>) => {
  d.dragging = true;
  d.y = 88;
});

const releaseSnap = tx((d: Draft<Model>) => {
  d.dragging = false;
  d.y = 0;
});

function App(m: Focus<Model>) {
  return (
    <View class="flex flex-col w-full h-full">
      <View
        debugName="btn-static"
        class="w-20 h-10 transition-all duration-200 ease-out"
        style={{ translateX: m.x, zIndex: m.z }}
        onPress={() => moveStatic(m)}
      >
        <Text>{`x=${m.x},z=${m.z}`}</Text>
      </View>
      <View
        debugName="btn-drag"
        class={m.dragging ? "w-20 h-10" : "w-20 h-10 transition-transform duration-150 ease-spring"}
        style={{ translateY: m.y }}
        onPress={() => dragStep(m)}
      />
      <View
        debugName="btn-release"
        class="w-20 h-10"
        onPress={() => releaseSnap(m)}
      />
    </View>
  );
}

export default defineApp({
  init: (): Model => ({ x: 10, y: 0, z: 1, dragging: false }),
  view: App,
});
"#;

    let entry = PathBuf::from("/virtual/transitions.tsx");
    let mut files = BTreeMap::new();
    files.insert(entry.clone(), src.to_owned());

    let mut opts_on = UiBuildOptions::default();
    opts_on.check.strict_mode = true;
    opts_on.check.virtual_files = Some(files.clone());
    let art_on = build_ui_entry(&entry, &opts_on).expect("transition app should compile cleanly");

    let mut opts_off = opts_on.clone();
    opts_off.dirty_bits_enabled = false;
    let art_off =
        build_ui_entry(&entry, &opts_off).expect("transition app dirty-off should compile");

    let ref_oracle =
        build_virtual_reference_single(src).expect("transition app reference oracle should build");

    let mut h_on = HeadlessProtocolHost::mount(&art_on.oxc_bytes, None);
    let mut h_off = HeadlessProtocolHost::mount(&art_off.oxc_bytes, None);
    let mut h_ref = HeadlessProtocolHost::mount(&ref_oracle.oxc_bytes, None);

    // Initial mount MUST use `setProp` (`anim_log` empty) so nodes never animate from (0,0) on first paint!
    assert!(h_on.scene.borrow().anim_log.is_empty());
    assert!(h_off.scene.borrow().anim_log.is_empty());
    assert!(h_ref.scene.borrow().anim_log.is_empty());
    assert_eq!(h_on.scene_checksum(), h_off.scene_checksum());
    assert_eq!(h_on.scene_checksum(), h_ref.scene_checksum());

    // Step 1: Patch static `transition-all duration-200 ease-out`:
    // `translateX` (128) MUST call `ui.animate(..., 200, 2, 0)`, while non-animatable `zIndex` (31) MUST snap via `setProp`!
    for h in [&mut h_on, &mut h_off, &mut h_ref] {
        h.press_debug_name("btn-static");
    }
    assert_eq!(h_on.scene.borrow().anim_log, vec!["128:130:200:2:0"]);
    assert_eq!(h_off.scene.borrow().anim_log, vec!["128:130:200:2:0"]);
    assert_eq!(h_ref.scene.borrow().anim_log, vec!["128:130:200:2:0"]);
    assert!(
        h_on.scene.borrow().prop_log.iter().any(|e| e == "31:2"),
        "non-animatable zIndex should snap via setProp"
    );
    assert_eq!(h_on.scene_checksum(), h_off.scene_checksum());
    assert_eq!(h_on.scene_checksum(), h_ref.scene_checksum());

    // Step 2: Live drag (`m.dragging = true`) strips `transition-transform`, so `translateY` (129) snaps 1:1 via `setProp`!
    for h in [&mut h_on, &mut h_off, &mut h_ref] {
        h.press_debug_name("btn-drag");
    }
    assert_eq!(
        h_on.scene.borrow().anim_log,
        vec!["128:130:200:2:0"],
        "live drag without transition-* must NOT spawn animate()"
    );
    assert_eq!(h_off.scene.borrow().anim_log, vec!["128:130:200:2:0"]);
    assert_eq!(h_ref.scene.borrow().anim_log, vec!["128:130:200:2:0"]);
    assert!(
        h_on.scene.borrow().prop_log.iter().any(|e| e == "129:88"),
        "live drag must update translateY via setProp"
    );
    assert_eq!(h_on.scene_checksum(), h_off.scene_checksum());
    assert_eq!(h_on.scene_checksum(), h_ref.scene_checksum());

    // Step 3: Release (`m.dragging = false; m.y = 0` on the same frame!) restores `transition-transform duration-150 ease-spring` (easing=5)
    // and animates `translateY` back to 0 via `ui.animate`!
    for h in [&mut h_on, &mut h_off, &mut h_ref] {
        h.press_debug_name("btn-release");
    }
    let expected_anims = vec!["128:130:200:2:0", "129:0:150:5:0"];
    assert_eq!(h_on.scene.borrow().anim_log, expected_anims);
    assert_eq!(h_off.scene.borrow().anim_log, expected_anims);
    assert_eq!(h_ref.scene.borrow().anim_log, expected_anims);
    assert_eq!(h_on.scene_checksum(), h_off.scene_checksum());
    assert_eq!(h_on.scene_checksum(), h_ref.scene_checksum());
}

#[test]
fn pui705_rejects_unwired_subscriptions_and_migrate_in_strict_mode() {
    let app_tsx = r#"
/** @jsxImportSource perceus-ui */
import { View, Text, tx, type Draft, type Focus, type Sub } from "perceus-ui";

export interface Model { ticks: number; }
export const init = (): Model => ({ ticks: 0 });
const step = tx((d: Draft<Model>) => { d.ticks += 1; });

export function subscriptions(m: Focus<Model>, sub: Sub): void {
  sub.button("CIRCLE", () => step(m));
}

export function App(m: Focus<Model>) {
  return <View><Text>{"" + m.ticks}</Text></View>;
}
"#;
    let unwired_main = r#"
import { defineApp } from "perceus-ui";
import { App, init } from "./App";
export default defineApp({ init, view: App });
"#;
    let wired_main = r#"
import { defineApp } from "perceus-ui";
import { App, init, subscriptions } from "./App";
export default defineApp({ init, view: App, subscriptions });
"#;

    let entry = PathBuf::from("/virtual/main.tsx");
    let app_path = PathBuf::from("/virtual/App.tsx");

    // 1. Strict check fails with `PUI705` and attaches related span pointing at `App.tsx`
    let mut unwired_files = BTreeMap::new();
    unwired_files.insert(entry.clone(), unwired_main.to_owned());
    unwired_files.insert(app_path.clone(), app_tsx.to_owned());

    let strict_opts = UiCheckOptions {
        strict_mode: true,
        virtual_files: Some(unwired_files.clone()),
        ..UiCheckOptions::default()
    };
    let strict_diags = check_ui_entry(&entry, &strict_opts);
    assert_has_diag_code(&strict_diags, "PUI705");
    let p705 = strict_diags
        .iter()
        .find(|d| d.code == "PUI705")
        .expect("PUI705 present");
    assert_eq!(
        p705.severity,
        quickjs_oxide::engine::api::ui::UiSeverity::Error
    );
    assert!(
        p705.related
            .iter()
            .any(|r| r.span.file.ends_with("App.tsx")),
        "expected related span pointing at App.tsx, got: {:?}",
        p705.related
    );

    // 2. Permissive check reports `PUI705` as a Warning (Finding)
    let perm_opts = UiCheckOptions {
        strict_mode: false,
        virtual_files: Some(unwired_files),
        ..UiCheckOptions::default()
    };
    let perm_diags = check_ui_entry(&entry, &perm_opts);
    let p705_perm = perm_diags
        .iter()
        .find(|d| d.code == "PUI705")
        .expect("PUI705 present in permissive check");
    assert_eq!(
        p705_perm.severity,
        quickjs_oxide::engine::api::ui::UiSeverity::Warning
    );

    // 3. Once wired into `defineApp({ init, view: App, subscriptions })`, zero diagnostics!
    let mut wired_files = BTreeMap::new();
    wired_files.insert(entry.clone(), wired_main.to_owned());
    wired_files.insert(app_path, app_tsx.to_owned());
    let wired_opts = UiCheckOptions {
        strict_mode: true,
        virtual_files: Some(wired_files),
        ..UiCheckOptions::default()
    };
    let wired_diags = check_ui_entry(&entry, &wired_opts);
    assert!(
        wired_diags.is_empty(),
        "expected zero diagnostics once subscriptions is wired, got: {wired_diags:?}"
    );
}

#[test]
fn pui801_rejects_escaping_call_in_tree_borrow_and_accepts_forward_multi_hop_helpers() {
    // 1. Passing `m: Focus<Model>` to an escaping helper in `view` must fail `PUI801` in strict mode
    // (closing the `NonEscapeUse::BorrowCall` hole on `TreeBorrow`).
    let bad_escape_call = r#"
import { defineApp, View, Text, type Focus } from "perceus-ui";
interface SubBox { v: number; }
interface Model { sub: SubBox; count: number; }
let leaked: unknown = null;
function stashModel(x: Focus<Model>): number {
  leaked = x;
  return 1;
}
function init(): Model { return { sub: { v: 7 }, count: 0 }; }
function App(m: Focus<Model>) {
  return <View><Text>{"" + stashModel(m) + ":" + (leaked !== null ? 1 : 0)}</Text></View>;
}
export default defineApp({ init, view: App });
"#;
    let bad_diags = check_virtual_single(bad_escape_call);
    assert_has_diag_code(&bad_diags, "PUI801");

    // 2. Forward-declared multi-hop `Focus<Model>` helpers (`outer -> inner` with `Math.max` & local
    // accumulator `return acc;`), top-level arrow `Focus<Model>` helper, scalar-projecting child
    // closures (`find(m.nums, ...)` / curried predicate `(n) => n === m.sub.v`), and `encode(m)` must pass!
    let good_multi_hop = r#"
import { defineApp, encode, find, View, Text, type Focus } from "perceus-ui";
interface SubBox { v: number; }
interface Model { sub: SubBox; nums: number[]; }
function makeTargetPred(m: Focus<Model>): (n: number) => boolean {
  return (n) => n === m.sub.v && m.nums.length > 0;
}
function lastNum(m: Focus<Model>): number | null {
  return find(m.nums, (_n, i) => i === m.nums.length - 1);
}
function outerRead(m: Focus<Model>): number {
  const pred = makeTargetPred(m);
  const last = lastNum(m);
  return innerRead(m) + sumRead(m) + (last !== null && pred(last) ? 10 : 0);
}
function innerRead(m: Focus<Model>): number {
  return Math.max(1, m.sub.v);
}
function sumRead(m: Focus<Model>): number {
  let acc = 0;
  for (let i = 0; i < m.nums.length; i++) {
    acc += m.nums[i]!;
  }
  return acc;
}
const arrowCheck = (m: Focus<Model>): boolean => outerRead(m) > 0;
function init(): Model { return { sub: { v: 3 }, nums: [2, 3] }; }
function App(m: Focus<Model>) {
  return <View><Text>{(arrowCheck(m) ? outerRead(m) : 0) + ":" + encode(m)}</Text></View>;
}
export default defineApp({ init, view: App });
"#;
    assert_clean_check(good_multi_hop);

    // 3. A `Focus<Model>` helper whose child closure captures a linear subtree (`m.sub`) must still fail `PUI801`!
    let bad_subtree_closure = r#"
import { defineApp, View, Text, type Focus } from "perceus-ui";
interface SubBox { v: number; }
interface Model { sub: SubBox; }
function leakSubClosure(m: Focus<Model>): () => SubBox {
  return () => m.sub;
}
function init(): Model { return { sub: { v: 7 } }; }
function App(m: Focus<Model>) {
  const f = leakSubClosure(m);
  return <View><Text>{"" + f().v}</Text></View>;
}
export default defineApp({ init, view: App });
"#;
    assert_has_diag_code(&check_virtual_single(bad_subtree_closure), "PUI801");
}
