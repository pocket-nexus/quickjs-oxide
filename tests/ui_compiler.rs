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
    HostEncoding, RandomUiStep, UiBuildOptions, UiBuildProducts, UiCheckOptions, UiDiagnostic,
    UiRuleClass, UiSeverity, build_ui_entry, build_ui_reference_entry, check_ui_entry,
    diagnostics_to_json, generate_random_ui_case, inspect_ui_products, run_headless_oxc_smoke,
    verify_layer7_self_replay,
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
    props: BTreeMap<i32, i32>,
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

    fn set_prop(&mut self, id: i32, prop_id: i32, val: i32) {
        let n = self
            .nodes
            .get_mut(&id)
            .filter(|n| n.alive)
            .unwrap_or_else(|| panic!("setProp on dead/unknown node {id}"));
        n.props.insert(prop_id, val);
        self.counters.prop_calls += 1;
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

    fn dump_rec(&self, id: i32, depth: usize, out: &mut String) {
        let pad = "  ".repeat(depth);
        let n = &self.nodes[&id];
        out.push_str(&format!(
            "{pad}[type={} style={} props={:?} img={} text={:?}]\n",
            n.node_type, n.style_id, n.props, n.image, n.text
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
                    let val = scope_arg_i32(scope, 2)?;
                    sc.borrow_mut().set_prop(id, pid, val);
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
        let t = self.tick as i32;
        self.tick += 1;

        let flags_val = if let Some(hid) = hit_node {
            let call_js = format!(
                "globalThis.__mounted_pui_app.pre({t}, {buttons}, new Uint32Array([0]), new Int32Array([{hid}]))"
            );
            self.context.eval(&call_js).unwrap()
        } else {
            self.context
                .call(
                    &self.pre_fn,
                    Value::Undefined,
                    &[Value::Int(t), Value::Int(buttons), Value::Null, Value::Null],
                )
                .unwrap()
        };
        let flags = val_i32(&flags_val);

        if (flags & 1) != 0
            && let Err(err) = self.context.step_linear(&self.step_fn, ())
        {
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
    assert!(products.styles_bin.starts_with(b"DCST"));
    assert!(products.build_report.perceus_qualified_functions >= 3);

    // Inspect products (`qjsc ui inspect`)
    let inspect = inspect_ui_products(
        &products.oxc_bytes,
        &products.styles_bin,
        Some(&products.app_manifest_json),
    )
    .expect("inspect_ui_products");
    assert!(inspect.oxc_valid);
    assert!(inspect.dcst_valid);
    assert_eq!(inspect.dcst_version, 2);
    assert_eq!(inspect.transaction_count, 2);
    assert!(inspect.to_json().contains("\"dcstVersion\":2"));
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
}

#[test]
fn diagnostics_pui2xx_transactions() {
    // PUI201: `tx(...)` not at module top-level `const`
    let bad_201 = r#"
import { defineApp, tx, Text, type Draft, type Focus } from "perceus-ui";
interface Model { n: number; }
function init(): Model { return { n: 0 }; }
function makeTx() {
  const inner = tx((d: Draft<Model>) => { d.n += 1; });
  return inner;
}
function V(m: Focus<Model>) { return <Text>{m.n}</Text>; }
export default defineApp({ init, view: V });
"#;
    assert_has_diag_code(&check_virtual_single(bad_201), "PUI201");

    // PUI210: `try` / `catch` inside `tx`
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
    assert_has_diag_code(&check_virtual_single(bad_210), "PUI210");

    // PUI211: `async` transaction
    let bad_211 = r#"
import { defineApp, tx, View, Text, type Draft, type Focus } from "perceus-ui";
interface Model { n: number; }
function init(): Model { return { n: 0 }; }
const bump = tx(async (d: Draft<Model>) => { d.n += 1; });
function V(m: Focus<Model>) { return <View onPress={() => bump(m)}><Text>{m.n}</Text></View>; }
export default defineApp({ init, view: V });
"#;
    assert_has_diag_code(&check_virtual_single(bad_211), "PUI211");

    // PUI212: `Draft` captured by closure inside `tx`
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
    assert_has_diag_code(&check_virtual_single(bad_212), "PUI212");

    // PUI213: native materializing `.map(...)` on draft array
    let bad_213 = r#"
import { defineApp, tx, View, Text, type Draft, type Focus } from "perceus-ui";
interface Model { nums: number[]; }
function init(): Model { return { nums: [1, 2] }; }
const doubleAll = tx((d: Draft<Model>) => {
  d.nums = d.nums.map((x) => x * 2);
});
function V(m: Focus<Model>) { return <View onPress={() => doubleAll(m)}><Text>{m.nums.length}</Text></View>; }
export default defineApp({ init, view: V });
"#;
    assert_has_diag_code(&check_virtual_single(bad_213), "PUI213");

    // PUI214: direct side effect `Date.now()` / `Math.random()` inside `tx`
    let bad_214 = r#"
import { defineApp, tx, View, Text, type Draft, type Focus } from "perceus-ui";
interface Model { t: number; }
function init(): Model { return { t: 0 }; }
const stamp = tx((d: Draft<Model>) => { d.t = Date.now(); });
function V(m: Focus<Model>) { return <View onPress={() => stamp(m)}><Text>{m.t}</Text></View>; }
export default defineApp({ init, view: V });
"#;
    assert_has_diag_code(&check_virtual_single(bad_214), "PUI214");

    // PUI220: nested non-flat object argument to `tx` rejected vs flat record accepted!
    let bad_220 = r#"
import { defineApp, tx, View, Text, type Draft, type Focus } from "perceus-ui";
interface Model { n: number; }
function init(): Model { return { n: 0 }; }
const setNested = tx((d: Draft<Model>, arg: { nested: { v: number } }) => {
  d.n = arg.nested.v;
});
function V(m: Focus<Model>) { return <View onPress={() => setNested(m, { nested: { v: 1 } })}><Text>{m.n}</Text></View>; }
export default defineApp({ init, view: V });
"#;
    assert_has_diag_code(&check_virtual_single(bad_220), "PUI220");

    let good_220 = r#"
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
    let prod_220 = build_virtual_single(good_220).expect("Flat record tx argument must compile");
    let mut host_220 = HeadlessProtocolHost::mount(&prod_220.oxc_bytes, None);
    host_220.press_debug_name("go");
    assert_eq!(host_220.visible_text(), "ok:77");
}

#[test]
fn diagnostics_pui3xx_views_and_pui4xx_handlers() {
    // PUI301: view calls an impure helper (`Math.random()`)
    let bad_301 = r#"
import { defineApp, Text, type Focus } from "perceus-ui";
interface Model { n: number; }
function init(): Model { return { n: 0 }; }
function noisy(): number { return Math.random(); }
function V(m: Focus<Model>) { return <Text>{m.n + noisy()}</Text>; }
export default defineApp({ init, view: V });
"#;
    assert_has_diag_code(&check_virtual_single(bad_301), "PUI301");

    // PUI310: model array `.map(...)` / `.filter(...)` in view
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
    assert_has_diag_code(&check_virtual_single(bad_310), "PUI310");

    // PUI311: model array `.sort()` / `.reverse()` in view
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
    assert_has_diag_code(&check_virtual_single(bad_311), "PUI311");

    // PUI312: JSX `{...props}` spread or storing model object into closure in view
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
    assert_has_diag_code(&check_virtual_single(bad_312), "PUI312");

    // PUI320: non-scalar object/array inside `local({...})`
    let bad_320 = r#"
import { defineApp, local, Text, type Focus } from "perceus-ui";
interface Model { n: number; }
function init(): Model { return { n: 0 }; }
function V(m: Focus<Model>) {
  const ui = local({ list: [1, 2, 3] });
  return <Text>{m.n + ui.list.length}</Text>;
}
export default defineApp({ init, view: V });
"#;
    assert_has_diag_code(&check_virtual_single(bad_320), "PUI320");

    // PUI401: loop inside event handler body
    let bad_401 = r#"
import { defineApp, tx, View, Text, type Draft, type Focus } from "perceus-ui";
interface Model { n: number; }
function init(): Model { return { n: 0 }; }
const inc = tx((d: Draft<Model>) => { d.n += 1; });
function V(m: Focus<Model>) {
  return (
    <View onPress={() => { for (let i = 0; i < 3; i++) inc(m); }}>
      <Text>{m.n}</Text>
    </View>
  );
}
export default defineApp({ init, view: V });
"#;
    assert_has_diag_code(&check_virtual_single(bad_401), "PUI401");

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

    // PUI503: unknown Tailwind class `"flxe"` suggests `"flex"` with machine-applicable fix!
    let bad_503 = r#"
import { defineApp, View, Text, type Focus } from "perceus-ui";
interface Model { n: number; }
function init(): Model { return { n: 0 }; }
function V(m: Focus<Model>) { return <View class="flxe p-2"><Text>{m.n}</Text></View>; }
export default defineApp({ init, view: V });
"#;
    let d503 = assert_has_diag_code(&check_virtual_single(bad_503), "PUI503");
    assert!(
        d503.suggestion.contains("flex"),
        "expected closest suggestion `flex`, got: {}",
        d503.suggestion
    );
    assert!(d503.fix.as_ref().is_some_and(|f| {
        f.replacement == "flex" && &bad_503[f.span.start_byte..f.span.end_byte] == "flxe"
    }));

    // PUI601: `fx.run(...)` rejected in `strict_mode: true`, allowed in `strict_mode: false`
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
    assert_has_diag_code(&check_virtual_single(src_601), "PUI601");
    let mut vf601 = BTreeMap::new();
    vf601.insert(PathBuf::from("/v/a.tsx"), src_601.to_owned());
    let non_strict = UiCheckOptions {
        strict_mode: false,
        virtual_files: Some(vf601),
        ..UiCheckOptions::default()
    };
    assert!(
        check_ui_entry(Path::new("/v/a.tsx"), &non_strict)
            .iter()
            .all(|d| d.severity != UiSeverity::Error)
    );

    // PUI610: `sub.every` inside a loop without `{ key }` rejected vs `{ key: i }` accepted
    let bad_610 = r#"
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
    assert_has_diag_code(&check_virtual_single(bad_610), "PUI610");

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

    // PUI701: module-level mutable `let` rejected in `.tsx`, exempted in `.host.ts`!
    let bad_701 = r#"
import { defineApp, Text, type Focus } from "perceus-ui";
let globalCounter = 0;
interface Model { n: number; }
function init(): Model { return { n: globalCounter }; }
function V(m: Focus<Model>) { return <Text>{m.n}</Text>; }
export default defineApp({ init, view: V });
"#;
    assert_has_diag_code(&check_virtual_single(bad_701), "PUI701");

    let host_ok = build_virtual_files(
        "/app/main.tsx",
        &[
            (
                "/app/fake.host.ts",
                "let hostCalls = 0;\nexport const HOST_TAG = \"dev\";\n",
            ),
            (
                "/app/main.tsx",
                "import { defineApp, Text, type Focus } from \"perceus-ui\";\nimport \"./fake.host\";\ninterface Model { n: number; }\nfunction init(): Model { return { n: 1 }; }\nfunction V(m: Focus<Model>) { return <Text>{m.n}</Text>; }\nexport default defineApp({ init, view: V });\n",
            ),
        ],
        UiBuildOptions::default(),
    );
    assert!(host_ok.is_ok(), ".host.ts must be exempt from PUI701");

    // PUI710: circular import detection
    let cyc = build_virtual_files(
        "/app/a.tsx",
        &[
            (
                "/app/a.tsx",
                "import { bVal } from \"./b\";\nexport const aVal = 1;\n",
            ),
            (
                "/app/b.ts",
                "import { aVal } from \"./a\";\nexport const bVal = aVal;\n",
            ),
        ],
        UiBuildOptions::default(),
    )
    .expect_err("circular import must fail");
    assert_has_diag_code(&cyc, "PUI710");

    // PUI720: dynamic `import(...)` rejected
    let bad_720 = r#"
import { defineApp, Text, type Focus } from "perceus-ui";
interface Model { n: number; }
function init(): Model { const _p = import("./other"); return { n: 0 }; }
function V(m: Focus<Model>) { return <Text>{m.n}</Text>; }
export default defineApp({ init, view: V });
"#;
    assert_has_diag_code(&check_virtual_single(bad_720), "PUI720");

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
    assert_eq!(w810.severity, UiSeverity::Warning);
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
    let insp = inspect_ui_products(&vp.oxc_bytes, &vp.styles_bin, Some(&vp.app_manifest_json))
        .expect("inspect_ui_products should validate .oxc + DCST");
    assert!(insp.oxc_valid && insp.dcst_valid);
    assert!(!insp.to_human_string().is_empty() && !insp.to_json().is_empty());

    let mut vhost = HeadlessProtocolHost::mount(&vp.oxc_bytes, None);
    assert!(vhost.visible_text().contains("r0"));
    assert!(!vhost.visible_text().contains("r19"));
    vhost.press_debug_name("jump");
    assert!(vhost.visible_text().contains("r5"));
    assert!(!vhost.visible_text().contains("r0"));
}

// ============================================================================
// 4. Revised Design Tests (`D17`–`D19`, True Reference Backend, Layer 7 & Examples)
// ============================================================================

#[test]
fn d17_rule_classes_and_permissive_fallback_to_reference_backend() {
    // App with two `Speed` findings:
    // - `PUI310`: calling standard JS `.filter(...)` on a linear array in a view (`D19` — never reinterpreted!)
    // - `PUI320`: non-scalar `local({ tags: ["a", "b"] })`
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

    // 1. Strict build (`strict_mode: true`) rejects speed findings as errors
    let strict_err =
        build_virtual_single(speed_app).expect_err("strict mode must reject PUI310/PUI320");
    let d310 = assert_has_diag_code(&strict_err, "PUI310");
    assert_eq!(d310.rule_class, UiRuleClass::Speed);
    assert_eq!(d310.severity, UiSeverity::Error);
    let d320 = assert_has_diag_code(&strict_err, "PUI320");
    assert_eq!(d320.rule_class, UiRuleClass::Speed);
    assert_eq!(d320.severity, UiSeverity::Error);

    // 2. Permissive build (`strict_mode: false`) downgrades speed findings to warnings and compiles
    //    the entire application onto the True Reference Backend (`Implementation §2.11`)!
    let mut perm_opts = UiBuildOptions::default();
    perm_opts.check.strict_mode = false;
    let perm_prod = build_virtual_files(
        "/app/speed.tsx",
        &[("/app/speed.tsx", speed_app)],
        perm_opts.clone(),
    )
    .expect("permissive mode must compile onto Reference Backend");
    assert_eq!(perm_prod.build_report.backend, "reference");
    assert!(!perm_prod.build_report.strict);
    assert!(perm_prod.build_report.finding_count >= 2);
    assert!(
        perm_prod
            .diagnostics
            .iter()
            .any(|d| d.code == "PUI310" && d.severity == UiSeverity::Warning)
    );
    assert!(
        perm_prod
            .diagnostics
            .iter()
            .any(|d| d.code == "PUI320" && d.severity == UiSeverity::Warning)
    );

    // Verify standard `.filter(...)` executes with exact builtin JS semantics (`D19`)!
    let mut host = HeadlessProtocolHost::mount(&perm_prod.oxc_bytes, None);
    assert!(host.visible_text().contains("kept=2 tags=2"));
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

export default defineApp({ init, view: V });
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

    // Verify Layer 3 differential AND Layer 7 self-replay via `run_headless_oxc_smoke`!
    let smoke = run_headless_oxc_smoke(
        &prod.oxc_bytes,
        Some(&prod.styles_bin),
        Some(&ref_prod.oxc_bytes),
        12,
    )
    .expect("Layer 3 + Layer 7 smoke on D18 outlets");
    assert!(smoke.self_replay_verified);

    // Also test interactive city addition and `encode_model()` parity!
    let mut h_opt = HeadlessProtocolHost::mount(&prod.oxc_bytes, None);
    let mut h_ref = HeadlessProtocolHost::mount(&ref_prod.oxc_bytes, None);
    assert!(h_opt.visible_text().contains("TOKYO"));
    h_opt.press_debug_name("add-city");
    h_ref.press_debug_name("add-city");
    assert!(h_opt.visible_text().contains("KYOTO"));
    assert_eq!(h_opt.encode_model(), h_ref.encode_model());
    assert_eq!(h_opt.scene_checksum(), h_ref.scene_checksum());

    // Negative Layer 7 test: an IMPURE `*.plain.ts` helper with hidden mutable module state
    // passes static compilation (ordinary JS outlet) and MUST be caught by Layer 7 self-replay
    // when its hidden counter diverges on a second fresh runtime replay if non-deterministic,
    // or when replaying against expected per-frame checksums!
    let impure_plain = r#"
export function timeDependentTag(): string {
  return "rand-" + Math.random();
}
"#;
    let impure_app = r#"
import { defineApp, tx, View, Text, type Draft, type Focus, type Sub } from "perceus-ui";
import { timeDependentTag } from "./impure.plain";
interface Model { ticks: number; }
const step = tx((d: Draft<Model>) => { d.ticks += 1; });
export default defineApp({
  init: (): Model => ({ ticks: 0 }),
  view: (m: Focus<Model>) => <View><Text>{`${m.ticks}:${timeDependentTag()}`}</Text></View>,
  subscriptions: (_m: Focus<Model>, sub: Sub) => { sub.every(16, () => step(_m)); },
});
"#;
    let impure_prod = build_virtual_files(
        "/app/impure.tsx",
        &[
            ("/app/impure.plain.ts", impure_plain),
            ("/app/impure.tsx", impure_app),
        ],
        UiBuildOptions::default(),
    )
    .expect("impure *.plain.ts compiles statically via ordinary JS outlet");
    let impure_smoke = run_headless_oxc_smoke(
        &impure_prod.oxc_bytes,
        Some(&impure_prod.styles_bin),
        None,
        4,
    );
    assert!(
        impure_smoke.is_err(),
        "Layer 7 self-replay must reject non-deterministic `*.plain.ts` helper!"
    );
    let _ = verify_layer7_self_replay;
}

#[test]
fn d19_explicit_borrow_array_combinators_and_new_diagnostics_pui111_pui221_pui701_pui810() {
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
    assert_eq!(diag_111.rule_class, UiRuleClass::Speed);

    // `PUI221` / `PUI311`: mutating a `Shared<T>` property through `Focus<Model>` inside a view
    let bad_221 = r#"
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
    let d221 = check_virtual_single(bad_221);
    assert!(
        d221.iter().any(
            |d| matches!(d.code.as_str(), "PUI221" | "PUI311" | "PUI301")
                && d.rule_class == UiRuleClass::Meaning
        ),
        "expected PUI221/PUI311 meaning error, got: {d221:#?}"
    );

    // `PUI701` exempts `*.plain.ts` while rejecting top-level `let` in an `App` module!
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
    .expect("`*.plain.ts` must be exempt from PUI701");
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

        match run_headless_oxc_smoke(
            &prod.oxc_bytes,
            Some(&prod.styles_bin),
            Some(&ref_prod.oxc_bytes),
            6,
        ) {
            Ok(smoke) => {
                assert!(
                    smoke.self_replay_verified,
                    "`{rel}` Layer 7 self-replay must pass"
                );
            }
            Err(err) => {
                failures.push(format!("Layer 3/7 failed for `{rel}`:\n{err}"));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} workspace app(s) failed:\n{}",
        failures.len(),
        failures.join("\n========================================\n")
    );
}
