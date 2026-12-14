//! WebAssembly Perceus-UI Simulator bindings (`UiSession` and `JsCallbackUiBackend`).
//!
//! Bridges `oxide_core::ui_host::LinearAppDriver` to a browser DOM host object
//! and JS hardware-port dispatcher while keeping `TreeUiHost` as the canonical
//! handle allocator, validator, and scene-checksum oracle.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;

use js_sys::{Array, Float64Array, Function, JSON, Object, Reflect};
use oxide_core::ui_host::{
    DeliveryValue, LinearAppDriver, TickInput, TreeUiHost, UiBackend, UiHostError,
};
use oxide_core::{NativeCx, Runtime, RuntimeOptions, Value};
use quickjs_oxide::engine::api::core::Host as _;
use quickjs_oxide::engine::api::image::compile_script_for_runtime;
use quickjs_oxide::engine::api::ui::{UiBuildOptions, build_ui_entry, diagnostics_to_json};
use quickjs_oxide_web_host::WebHost;
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;

const WASM_BRIDGE_SCRIPT: &str = r#"
globalThis.__pui_devtools_enabled = true;
globalThis.__pui_wasm_streams = Object.create(null);
globalThis.__pui_wasm_replies = Object.create(null);
globalThis.__pui_wasm_register_port = function(portName, commands, requests, streams) {
  var cmds = typeof commands === "string" ? JSON.parse(commands) : commands;
  var reqs = typeof requests === "string" ? JSON.parse(requests) : requests;
  var strms = typeof streams === "string" ? JSON.parse(streams) : streams;
  var impl = Object.create(null);
  for (var i = 0; i < cmds.length; i++) {
    (function(op) {
      impl[op] = function() {
        var args = [];
        for (var a = 0; a < arguments.length; a++) {
          args.push(arguments[a]);
        }
        globalThis.__pui_wasm_port_dispatch("command", portName, op, 0, JSON.stringify(args));
      };
    })(cmds[i]);
  }
  for (var i = 0; i < reqs.length; i++) {
    (function(op) {
      impl[op] = function(reqId) {
        var rest = [];
        for (var a = 1; a < arguments.length; a++) {
          rest.push(arguments[a]);
        }
        var reply = rest.pop();
        globalThis.__pui_wasm_replies[reqId] = reply;
        globalThis.__pui_wasm_port_dispatch("request", portName, op, reqId, JSON.stringify(rest));
      };
    })(reqs[i]);
  }
  for (var i = 0; i < strms.length; i++) {
    (function(op) {
      impl[op] = {
        start: function(emit) {
          globalThis.__pui_wasm_streams[portName + "." + op] = emit;
          globalThis.__pui_wasm_port_dispatch("stream_start", portName, op, 0, "[]");
        },
        stop: function() {
          delete globalThis.__pui_wasm_streams[portName + "." + op];
          globalThis.__pui_wasm_port_dispatch("stream_stop", portName, op, 0, "[]");
        }
      };
    })(strms[i]);
  }
  globalThis.ui.__pui_ports[portName] = impl;
};
globalThis.__pui_wasm_emit_stream = function(portName, op, payloadJson) {
  var fn = globalThis.__pui_wasm_streams[portName + "." + op];
  if (fn) {
    var payload = (payloadJson === "" || payloadJson === "undefined")
      ? undefined
      : JSON.parse(payloadJson);
    fn(payload);
  }
};
globalThis.__pui_wasm_deliver = function(reqId, ok, payloadJson) {
  var fn = globalThis.__pui_wasm_replies[reqId];
  if (fn) {
    delete globalThis.__pui_wasm_replies[reqId];
    var payload = (payloadJson === "" || payloadJson === "undefined")
      ? undefined
      : JSON.parse(payloadJson);
    fn(!!ok, payload);
  }
};
"#;

fn call_js_method(target: &JsValue, name: &str, args: &[JsValue]) -> Option<JsValue> {
    if target.is_null() || target.is_undefined() || !target.is_object() {
        return None;
    }
    let prop = Reflect::get(target, &JsValue::from_str(name)).ok()?;
    let func = prop.dyn_into::<Function>().ok()?;
    let js_args = Array::new_with_length(args.len() as u32);
    for (idx, arg) in args.iter().enumerate() {
        js_args.set(idx as u32, arg.clone());
    }
    func.apply(target, &js_args).ok()
}

/// Browser callback backend wrapping [`TreeUiHost`].
///
/// Every scene mutation validates and updates the inner `TreeUiHost` first so
/// handle allocation, validation, `scene_checksum()`, `live_node_count()`, and
/// `debug_dump()` match native Rust `TreeUiHost` identically, then mirrors the
/// mutation onto the JavaScript DOM host object.
struct JsCallbackUiBackend {
    inner: TreeUiHost,
    js_host: JsValue,
    host_ops: u64,
}

impl JsCallbackUiBackend {
    fn new(js_host: JsValue, viewport_w: i32, viewport_h: i32) -> Self {
        Self {
            inner: TreeUiHost::with_viewport(viewport_w, viewport_h),
            js_host,
            host_ops: 0,
        }
    }

    fn live_node_count(&self) -> u32 {
        self.inner.live_node_count() as u32
    }

    #[allow(dead_code)]
    fn debug_dump(&self) -> String {
        self.inner.debug_dump()
    }
}

impl UiBackend for JsCallbackUiBackend {
    fn create_node(&mut self, node_type: u8) -> u32 {
        let id = self.inner.create_node(node_type);
        let _ = call_js_method(
            &self.js_host,
            "createNodeWithId",
            &[JsValue::from(id), JsValue::from(node_type)],
        );
        self.host_ops += 1;
        id
    }

    fn create_node_with_id(&mut self, id: u32, node_type: u8) -> Result<(), UiHostError> {
        self.inner.create_node_with_id(id, node_type)?;
        let _ = call_js_method(
            &self.js_host,
            "createNodeWithId",
            &[JsValue::from(id), JsValue::from(node_type)],
        );
        self.host_ops += 1;
        Ok(())
    }

    fn destroy_node(&mut self, id: u32) -> Result<(), UiHostError> {
        self.inner.destroy_node(id)?;
        let _ = call_js_method(&self.js_host, "destroyNode", &[JsValue::from(id)]);
        self.host_ops += 1;
        Ok(())
    }

    fn insert_before(&mut self, parent: u32, child: u32, anchor: u32) -> Result<(), UiHostError> {
        self.inner.insert_before(parent, child, anchor)?;
        let _ = call_js_method(
            &self.js_host,
            "insertBefore",
            &[
                JsValue::from(parent),
                JsValue::from(child),
                JsValue::from(anchor),
            ],
        );
        self.host_ops += 1;
        Ok(())
    }

    fn remove_child(&mut self, parent: u32, child: u32) -> Result<(), UiHostError> {
        self.inner.remove_child(parent, child)?;
        let _ = call_js_method(
            &self.js_host,
            "removeChild",
            &[JsValue::from(parent), JsValue::from(child)],
        );
        self.host_ops += 1;
        Ok(())
    }

    fn set_style(&mut self, id: u32, style_id: i32) -> Result<(), UiHostError> {
        self.inner.set_style(id, style_id)?;
        let _ = call_js_method(
            &self.js_host,
            "setStyle",
            &[JsValue::from(id), JsValue::from(style_id)],
        );
        self.host_ops += 1;
        Ok(())
    }

    fn set_prop(&mut self, id: u32, prop_id: u16, value: f64) -> Result<(), UiHostError> {
        self.inner.set_prop(id, prop_id, value)?;
        let _ = call_js_method(
            &self.js_host,
            "setProp",
            &[
                JsValue::from(id),
                JsValue::from(prop_id),
                JsValue::from_f64(value),
            ],
        );
        self.host_ops += 1;
        Ok(())
    }

    fn animate(
        &mut self,
        id: u32,
        prop_id: u16,
        to: f64,
        dur_ms: u32,
        easing: u8,
        delay_ms: u32,
    ) -> Result<i32, UiHostError> {
        self.inner.set_prop(id, prop_id, to)?;
        self.host_ops += 1;
        if let Some(val) = call_js_method(
            &self.js_host,
            "animate",
            &[
                JsValue::from(id),
                JsValue::from(prop_id),
                JsValue::from_f64(to),
                JsValue::from(dur_ms),
                JsValue::from(easing),
                JsValue::from(delay_ms),
            ],
        ) {
            if let Some(anim_id) = val.as_f64()
                && anim_id.is_finite()
            {
                return Ok(anim_id as i32);
            }
            return Ok(1);
        }
        let _ = call_js_method(
            &self.js_host,
            "setProp",
            &[
                JsValue::from(id),
                JsValue::from(prop_id),
                JsValue::from_f64(to),
            ],
        );
        Ok(1)
    }

    fn cancel_anim(&mut self, anim_id: i32) -> Result<(), UiHostError> {
        let _ = call_js_method(&self.js_host, "cancelAnim", &[JsValue::from(anim_id)]);
        Ok(())
    }

    fn set_text(&mut self, id: u32, text: &str) -> Result<(), UiHostError> {
        self.inner.set_text(id, text)?;
        let _ = call_js_method(
            &self.js_host,
            "setText",
            &[JsValue::from(id), JsValue::from_str(text)],
        );
        self.host_ops += 1;
        Ok(())
    }

    fn set_image(&mut self, id: u32, texture: i32) -> Result<(), UiHostError> {
        self.inner.set_image(id, texture)?;
        let _ = call_js_method(
            &self.js_host,
            "setImage",
            &[JsValue::from(id), JsValue::from(texture)],
        );
        self.host_ops += 1;
        Ok(())
    }

    fn set_mesh(&mut self, id: u32, texture: i32, data: &[u8]) -> Result<(), UiHostError> {
        self.inner.set_mesh(id, texture, data)?;
        let arr = js_sys::Uint8Array::from(data);
        let _ = call_js_method(
            &self.js_host,
            "setMesh",
            &[JsValue::from(id), JsValue::from(texture), arr.into()],
        );
        self.host_ops += 1;
        Ok(())
    }

    fn set_focus(&mut self, id: u32) -> Result<(), UiHostError> {
        self.inner.set_focus(id)?;
        let _ = call_js_method(&self.js_host, "setFocus", &[JsValue::from(id)]);
        self.host_ops += 1;
        Ok(())
    }

    fn set_active(&mut self, id: u32, on: bool) -> Result<(), UiHostError> {
        self.inner.set_active(id, on)?;
        let _ = call_js_method(
            &self.js_host,
            "setActive",
            &[JsValue::from(id), JsValue::from_bool(on)],
        );
        self.host_ops += 1;
        Ok(())
    }

    fn set_debug_name(&mut self, id: u32, name: &str) -> Result<(), UiHostError> {
        self.inner.set_debug_name(id, name)?;
        let _ = call_js_method(
            &self.js_host,
            "setDebugName",
            &[JsValue::from(id), JsValue::from_str(name)],
        );
        Ok(())
    }

    fn set_node_bounds(&mut self, id: u32, x: i32, y: i32, w: i32, h: i32) {
        self.inner.set_node_bounds(id, x, y, w, h);
    }

    fn get_node_bounds(&self, id: u32) -> Option<(i32, i32, i32, i32)> {
        if let Some(val) = call_js_method(&self.js_host, "getNodeBounds", &[JsValue::from(id)]) {
            if let Some(arr) = val.dyn_ref::<Float64Array>()
                && arr.length() >= 4
            {
                let mut buf = [0.0f64; 4];
                arr.subarray(0, 4).copy_to(&mut buf);
                if buf.iter().all(|v| v.is_finite()) {
                    return Some((buf[0] as i32, buf[1] as i32, buf[2] as i32, buf[3] as i32));
                }
            } else if Array::is_array(&val) {
                let arr = Array::from(&val);
                if arr.length() >= 4
                    && let (Some(x), Some(y), Some(w), Some(h)) = (
                        arr.get(0).as_f64(),
                        arr.get(1).as_f64(),
                        arr.get(2).as_f64(),
                        arr.get(3).as_f64(),
                    )
                    && x.is_finite()
                    && y.is_finite()
                    && w.is_finite()
                    && h.is_finite()
                {
                    return Some((x as i32, y as i32, w as i32, h as i32));
                }
            }
        }
        self.inner.get_node_bounds(id)
    }

    fn hit_test(&self, x: i32, y: i32) -> u32 {
        if let Some(val) = call_js_method(
            &self.js_host,
            "hitTest",
            &[JsValue::from(x), JsValue::from(y)],
        ) && let Some(hit) = val.as_f64()
            && hit.is_finite()
            && hit >= 0.0
        {
            return hit as u32;
        }
        self.inner.hit_test(x, y)
    }

    fn hit_test_bounds(&self, x: i32, y: i32) -> u32 {
        if let Some(val) = call_js_method(
            &self.js_host,
            "hitTestBounds",
            &[JsValue::from(x), JsValue::from(y)],
        )
        .or_else(|| {
            call_js_method(
                &self.js_host,
                "hitTest",
                &[JsValue::from(x), JsValue::from(y)],
            )
        }) && let Some(hit) = val.as_f64()
            && hit.is_finite()
            && hit >= 0.0
        {
            return hit as u32;
        }
        self.inner.hit_test_bounds(x, y)
    }

    fn measure_text(&self, text: &str, font_slot: u16) -> f64 {
        if let Some(val) = call_js_method(
            &self.js_host,
            "measureText",
            &[JsValue::from_str(text), JsValue::from(font_slot)],
        ) && let Some(w) = val.as_f64()
            && w.is_finite()
            && w >= 0.0
        {
            return w;
        }
        self.inner.measure_text(text, font_slot)
    }

    fn load_styles(&mut self, dcst_bytes: &[u8]) -> Result<(), UiHostError> {
        self.inner.load_styles(dcst_bytes)?;
        self.host_ops += 1;
        Ok(())
    }

    fn intern_style_class(&mut self, class_str: &str) -> i32 {
        self.inner.intern_style_class(class_str)
    }

    fn set_viewport(&mut self, w: i32, h: i32) {
        self.inner.set_viewport(w, h);
    }

    fn scene_checksum(&self) -> u64 {
        self.inner.scene_checksum()
    }

    fn host_op_count(&self) -> u64 {
        self.host_ops
    }

    fn reset_host_op_count(&mut self) {
        self.host_ops = 0;
        self.inner.reset_host_op_count();
    }

    fn reset_scene(&mut self) {
        self.inner.reset_scene();
        self.host_ops = 0;
        let _ = call_js_method(&self.js_host, "reset", &[]);
    }
}

enum PendingExternalEvent {
    Stream {
        port: String,
        op: String,
        payload_json: String,
    },
    Deliver {
        req_id: u32,
        ok: bool,
        payload_json: String,
    },
}

struct UiSessionInner {
    runtime: Runtime,
    driver: LinearAppDriver<JsCallbackUiBackend>,
    #[allow(dead_code)]
    port_handler: Function,
    devtools_enabled: bool,
}

/// WebAssembly session driving a compiled Perceus-UI application (`.oxc` or
/// in-browser compiled `.tsx`) through `oxide_core::ui_host::LinearAppDriver`.
///
/// Uses interior mutability with a separate external-event inbox so JavaScript
/// port handlers can synchronously call `deliverRequestJson` or
/// `emitStreamEvent` while `mount` or `tick` is running without triggering a
/// `wasm-bindgen` recursive-borrow trap.
#[wasm_bindgen]
pub struct UiSession {
    state: RefCell<UiSessionInner>,
    inbox: RefCell<Vec<PendingExternalEvent>>,
}

#[wasm_bindgen]
impl UiSession {
    #[wasm_bindgen(constructor)]
    pub fn new(
        js_host: JsValue,
        port_handler: Function,
        viewport_w: i32,
        viewport_h: i32,
        tick_hz: u32,
    ) -> Result<UiSession, JsValue> {
        let options = RuntimeOptions {
            native_depth_limit: crate::WEB_NATIVE_DEPTH_LIMIT,
            native_stack_budget: crate::WEB_NATIVE_STACK_BUDGET,
            ..RuntimeOptions::default()
        };
        let mut runtime = Runtime::with_host(options, Box::new(WebHost.into_core()))
            .map_err(|e| JsValue::from_str(&format!("failed to create core runtime: {e}")))?;
        runtime.set_can_block(crate::WEB_CAN_BLOCK);

        let backend = JsCallbackUiBackend::new(js_host, viewport_w, viewport_h);
        let mut driver = LinearAppDriver::with_config(backend, (viewport_w, viewport_h), tick_hz);
        driver
            .install(&mut runtime)
            .map_err(|e| JsValue::from_str(&format!("failed to install globalThis.ui: {e}")))?;

        let dispatch_handler = port_handler.clone();
        runtime
            .scope(|scope| -> Result<(), String> {
                let global = scope.global_object();
                let func = scope
                    .cx()
                    .new_host_function(
                        "__pui_wasm_port_dispatch",
                        5,
                        false,
                        &[],
                        Rc::new(move |cx, call| {
                            let kind = arg_to_rust_string(cx, call.arg(cx, 0))?;
                            let port = arg_to_rust_string(cx, call.arg(cx, 1))?;
                            let op = arg_to_rust_string(cx, call.arg(cx, 2))?;
                            let req_id_num = cx.to_number(call.arg(cx, 3))?;
                            let req_id = if req_id_num.is_finite() {
                                req_id_num
                            } else {
                                0.0
                            };
                            let args_json = arg_to_rust_string(cx, call.arg(cx, 4))?;
                            let _ = dispatch_handler.call5(
                                &JsValue::NULL,
                                &JsValue::from_str(&kind),
                                &JsValue::from_str(&port),
                                &JsValue::from_str(&op),
                                &JsValue::from_f64(req_id),
                                &JsValue::from_str(&args_json),
                            );
                            Ok(Value::UNDEFINED)
                        }),
                    )
                    .map_err(|e| format!("failed to create port dispatch host fn: {e}"))?;
                let rooted_fn = scope.root_object(func);
                scope
                    .set_str(
                        global,
                        "__pui_wasm_port_dispatch",
                        rooted_fn.as_value().get(),
                    )
                    .map_err(|t| format_throw_cx(scope.cx(), t.0))?;
                Ok(())
            })
            .map_err(|e| JsValue::from_str(&e))?;

        let bridge_script = compile_script_for_runtime(
            &mut runtime,
            WASM_BRIDGE_SCRIPT.as_bytes(),
            "__pui_wasm_bridge.js",
        )
        .map_err(|e| JsValue::from_str(&format!("failed to compile wasm bridge helper: {e}")))?;
        if let Err(throw) = runtime.run_script(bridge_script) {
            let msg = format_throw_runtime(&mut runtime, throw.0);
            return Err(JsValue::from_str(&format!(
                "wasm bridge helper threw: {msg}"
            )));
        }

        Ok(UiSession {
            state: RefCell::new(UiSessionInner {
                runtime,
                driver,
                port_handler,
                devtools_enabled: true,
            }),
            inbox: RefCell::new(Vec::new()),
        })
    }

    #[wasm_bindgen(js_name = "registerPortSchema")]
    pub fn register_port_schema(
        &self,
        port_name: &str,
        commands_json: &str,
        requests_json: &str,
        streams_json: &str,
    ) -> Result<(), JsValue> {
        let mut state = self.borrow_state_mut()?;
        state
            .runtime
            .scope(|scope| -> Result<(), String> {
                let global = scope.global_object();
                let func = scope
                    .get_str(global, "__pui_wasm_register_port")
                    .map_err(|t| format_throw_cx(scope.cx(), t.0))?;
                let a0 = scope.new_string(port_name).map_err(|e| e.to_string())?;
                let a1 = scope.new_string(commands_json).map_err(|e| e.to_string())?;
                let a2 = scope.new_string(requests_json).map_err(|e| e.to_string())?;
                let a3 = scope.new_string(streams_json).map_err(|e| e.to_string())?;
                scope
                    .call(
                        func.get(),
                        Value::UNDEFINED,
                        &[a0.get(), a1.get(), a2.get(), a3.get()],
                    )
                    .map_err(|t| format_throw_cx(scope.cx(), t.0))?;
                Ok(())
            })
            .map_err(|e| JsValue::from_str(&e))
    }

    #[wasm_bindgen(js_name = "loadOxc")]
    pub fn load_oxc(&self, oxc_bytes: &[u8]) -> Result<(), JsValue> {
        let mut state = self.borrow_state_mut()?;
        load_oxc_into(&mut state.runtime, oxc_bytes)
    }

    #[wasm_bindgen(js_name = "compileAndLoadTsx")]
    pub fn compile_and_load_tsx(
        &self,
        entry_path: &str,
        files_json: &str,
    ) -> Result<JsValue, JsValue> {
        let parsed = JSON::parse(files_json)?;
        if parsed.is_null() || !parsed.is_object() {
            return Err(JsValue::from_str(
                "files_json must be a JSON object mapping file paths to source strings",
            ));
        }
        let obj: Object = parsed
            .dyn_into()
            .map_err(|_| JsValue::from_str("files_json must be a JSON object"))?;
        let entries = Object::entries(&obj);
        let mut virtual_files = BTreeMap::new();
        for entry in entries.iter() {
            let pair = Array::from(&entry);
            let raw_path = pair
                .get(0)
                .as_string()
                .ok_or_else(|| JsValue::from_str("virtual file key must be a string"))?;
            let source = pair
                .get(1)
                .as_string()
                .ok_or_else(|| JsValue::from_str("virtual file value must be a string"))?;
            let norm = normalize_virtual_path(Path::new(&raw_path));
            virtual_files.insert(norm, source);
        }

        let mut options = UiBuildOptions::default();
        options.check.virtual_files = Some(virtual_files);
        let entry = normalize_virtual_path(Path::new(entry_path));
        let products = build_ui_entry(&entry, &options)
            .map_err(|diags| JsValue::from_str(&diagnostics_to_json(&diags)))?;

        let mut state = self.borrow_state_mut()?;
        load_oxc_into(&mut state.runtime, &products.oxc_bytes)?;

        let result = Object::new();
        crate::set_result_field(
            &result,
            "stylesJson",
            &JsValue::from_str(&products.styles_json),
        );
        crate::set_result_field(
            &result,
            "manifestJson",
            &JsValue::from_str(&products.app_manifest_json),
        );
        crate::set_result_field(
            &result,
            "schema",
            &JsValue::from_str(&products.build_report.schema_hash),
        );
        crate::set_result_field(
            &result,
            "oxcBytes",
            &JsValue::from_f64(products.oxc_bytes.len() as f64),
        );
        crate::set_result_field(
            &result,
            "perceusFns",
            &JsValue::from_f64(products.build_report.perceus_qualified_functions as f64),
        );
        Ok(result.into())
    }

    #[wasm_bindgen(js_name = "mount")]
    pub fn mount(&self) -> Result<JsValue, JsValue> {
        let mut state = self.borrow_state_mut()?;
        let UiSessionInner {
            runtime,
            driver,
            devtools_enabled,
            ..
        } = &mut *state;
        driver
            .mount(runtime)
            .map_err(|e| JsValue::from_str(&format!("mount failed: {e}")))?;
        Ok(build_mount_result(runtime, driver, *devtools_enabled))
    }

    #[wasm_bindgen(js_name = "mountWithEncodedModel")]
    pub fn mount_with_encoded_model(&self, encoded: &str) -> Result<JsValue, JsValue> {
        let mut state = self.borrow_state_mut()?;
        let UiSessionInner {
            runtime,
            driver,
            devtools_enabled,
            ..
        } = &mut *state;
        driver
            .mount_with_encoded_model(runtime, encoded)
            .map_err(|e| JsValue::from_str(&format!("mountWithEncodedModel failed: {e}")))?;
        Ok(build_mount_result(runtime, driver, *devtools_enabled))
    }

    #[wasm_bindgen(js_name = "tick")]
    pub fn tick(
        &self,
        tick: u32,
        buttons: u32,
        touches: &[u32],
        hits: &[i32],
    ) -> Result<JsValue, JsValue> {
        let mut state = self.borrow_state_mut()?;
        let drained = {
            let mut inbox = self.inbox.borrow_mut();
            std::mem::take(&mut *inbox)
        };
        let UiSessionInner {
            runtime,
            driver,
            devtools_enabled,
            ..
        } = &mut *state;

        if !drained.is_empty() {
            for event in drained {
                match event {
                    PendingExternalEvent::Stream {
                        port,
                        op,
                        payload_json,
                    } => {
                        call_emit_stream(runtime, &port, &op, &payload_json)
                            .map_err(|e| JsValue::from_str(&e))?;
                    }
                    PendingExternalEvent::Deliver {
                        req_id,
                        ok,
                        payload_json,
                    } => {
                        call_deliver(runtime, req_id, ok, &payload_json)
                            .map_err(|e| JsValue::from_str(&e))?;
                    }
                }
            }
            // Request ID 0 is reserved (Perceus-UI allocates IDs starting at 1)
            // and safely ignored by `drainDeliveriesInPre`, while ensuring
            // `LinearAppDriver::tick` does not short-circuit on `skipped_idle`.
            driver.queue_delivery(0, true, DeliveryValue::Undefined);
        }

        let input =
            TickInput::with_touches(u64::from(tick), buttons, touches.to_vec(), hits.to_vec());
        runtime.set_instruction_counting(true);

        let tel_before = runtime.telemetry();
        let insns_before = runtime.executed_instructions();
        let host_ops_before = driver.host_op_count();

        let outcome = driver
            .tick(runtime, input)
            .map_err(|e| JsValue::from_str(&format!("tick {tick} failed: {e}")))?;

        let tel_after = runtime.telemetry();
        let insns_after = runtime.executed_instructions();
        let host_ops_after = driver.host_op_count();

        let host_ops_delta = host_ops_after.saturating_sub(host_ops_before);
        let insns_delta = insns_after.saturating_sub(insns_before);
        let alloc_bytes_delta = tel_after.alloc_bytes.saturating_sub(tel_before.alloc_bytes);
        let gc_delta = tel_after
            .gc_collections
            .saturating_sub(tel_before.gc_collections);
        let checksum_hex = format!("0x{:016x}", driver.scene_checksum());
        let live_nodes = driver.backend().live_node_count();

        let devtools_val = if *devtools_enabled && !outcome.skipped_idle {
            match driver.devtools_snapshot(runtime) {
                Ok(Some(snap)) => JsValue::from_str(&snap),
                _ => JsValue::NULL,
            }
        } else {
            JsValue::NULL
        };

        let result = Object::new();
        crate::set_result_field(&result, "tick", &JsValue::from_f64(outcome.tick as f64));
        crate::set_result_field(
            &result,
            "skippedIdle",
            &JsValue::from_bool(outcome.skipped_idle),
        );
        crate::set_result_field(&result, "flags", &JsValue::from(outcome.flags));
        crate::set_result_field(&result, "didStep", &JsValue::from_bool(outcome.did_step));
        crate::set_result_field(&result, "didView", &JsValue::from_bool(outcome.did_view));
        crate::set_result_field(
            &result,
            "didCheckpoint",
            &JsValue::from_bool(outcome.did_checkpoint),
        );
        crate::set_result_field(
            &result,
            "nextWake",
            &JsValue::from_f64(outcome.next_wake as f64),
        );
        crate::set_result_field(&result, "sceneChecksum", &JsValue::from_str(&checksum_hex));
        crate::set_result_field(
            &result,
            "hostOps",
            &JsValue::from_f64(host_ops_delta as f64),
        );
        crate::set_result_field(
            &result,
            "instructions",
            &JsValue::from_f64(insns_delta as f64),
        );
        crate::set_result_field(
            &result,
            "allocBytes",
            &JsValue::from_f64(alloc_bytes_delta as f64),
        );
        crate::set_result_field(
            &result,
            "gcCollections",
            &JsValue::from_f64(gc_delta as f64),
        );
        crate::set_result_field(&result, "liveNodes", &JsValue::from(live_nodes));
        crate::set_result_field(&result, "devtoolsSnapshot", &devtools_val);
        Ok(result.into())
    }

    #[wasm_bindgen(js_name = "emitStreamEvent")]
    pub fn emit_stream_event(
        &self,
        port: &str,
        op: &str,
        payload_json: &str,
    ) -> Result<(), JsValue> {
        self.inbox.borrow_mut().push(PendingExternalEvent::Stream {
            port: port.to_owned(),
            op: op.to_owned(),
            payload_json: payload_json.to_owned(),
        });
        Ok(())
    }

    #[wasm_bindgen(js_name = "deliverRequestJson")]
    pub fn deliver_request_json(
        &self,
        req_id: u32,
        ok: bool,
        payload_json: &str,
    ) -> Result<(), JsValue> {
        self.inbox.borrow_mut().push(PendingExternalEvent::Deliver {
            req_id,
            ok,
            payload_json: payload_json.to_owned(),
        });
        Ok(())
    }

    #[wasm_bindgen(js_name = "encodeModel")]
    pub fn encode_model(&self) -> Result<String, JsValue> {
        let mut state = self.borrow_state_mut()?;
        let UiSessionInner {
            runtime, driver, ..
        } = &mut *state;
        driver
            .encode_model(runtime)
            .map_err(|e| JsValue::from_str(&format!("encodeModel failed: {e}")))
    }

    #[wasm_bindgen(js_name = "devtoolsSnapshot")]
    pub fn devtools_snapshot(&self) -> Result<String, JsValue> {
        let mut state = self.borrow_state_mut()?;
        let UiSessionInner {
            runtime, driver, ..
        } = &mut *state;
        match driver.devtools_snapshot(runtime) {
            Ok(Some(snap)) => Ok(snap),
            Ok(None) => Ok(String::new()),
            Err(e) => Err(JsValue::from_str(&format!("devtoolsSnapshot failed: {e}"))),
        }
    }

    #[wasm_bindgen(js_name = "sceneChecksum")]
    pub fn scene_checksum(&self) -> String {
        match self.state.try_borrow() {
            Ok(state) => format!("0x{:016x}", state.driver.scene_checksum()),
            Err(_) => String::from("0x0000000000000000"),
        }
    }

    #[wasm_bindgen(js_name = "liveNodeCount")]
    pub fn live_node_count(&self) -> u32 {
        match self.state.try_borrow() {
            Ok(state) => state.driver.backend().live_node_count(),
            Err(_) => 0,
        }
    }

    #[wasm_bindgen(js_name = "schema")]
    pub fn schema(&self) -> String {
        match self.state.try_borrow() {
            Ok(state) => state.driver.schema().to_owned(),
            Err(_) => String::new(),
        }
    }

    #[wasm_bindgen(js_name = "setDevtoolsEnabled")]
    pub fn set_devtools_enabled(&self, enabled: bool) -> Result<(), JsValue> {
        let mut state = self.borrow_state_mut()?;
        state.devtools_enabled = enabled;
        state
            .runtime
            .scope(|scope| {
                let global = scope.global_object();
                scope
                    .set_str(global, "__pui_devtools_enabled", Value::bool(enabled))
                    .map(|_| ())
                    .map_err(|t| format_throw_cx(scope.cx(), t.0))
            })
            .map_err(|e| JsValue::from_str(&e))
    }

    #[wasm_bindgen(js_name = "teardown")]
    pub fn teardown(&self) {
        self.inbox.borrow_mut().clear();
        if let Ok(mut state) = self.state.try_borrow_mut() {
            let UiSessionInner {
                runtime, driver, ..
            } = &mut *state;
            driver.teardown(runtime);
        }
    }
}

impl UiSession {
    fn borrow_state_mut(&self) -> Result<std::cell::RefMut<'_, UiSessionInner>, JsValue> {
        self.state.try_borrow_mut().map_err(|_| {
            JsValue::from_str("UiSession is busy (re-entrant call into session runtime)")
        })
    }
}

fn load_oxc_into(runtime: &mut Runtime, oxc_bytes: &[u8]) -> Result<(), JsValue> {
    match runtime.run_image(oxc_bytes) {
        Ok(Ok(_)) => {}
        Ok(Err(throw)) => {
            let msg = format_throw_runtime(runtime, throw.0);
            return Err(JsValue::from_str(&format!(
                "uncaught exception evaluating .oxc image: {msg}"
            )));
        }
        Err(err) => {
            return Err(JsValue::from_str(&format!(
                "failed to decode .oxc image: {err}"
            )));
        }
    }
    if let Err(throw) = runtime.run_jobs() {
        let msg = format_throw_runtime(runtime, throw.0);
        return Err(JsValue::from_str(&format!(
            "promise job failed after evaluating .oxc image: {msg}"
        )));
    }
    Ok(())
}

fn build_mount_result(
    runtime: &mut Runtime,
    driver: &mut LinearAppDriver<JsCallbackUiBackend>,
    devtools_enabled: bool,
) -> JsValue {
    let checksum_hex = format!("0x{:016x}", driver.scene_checksum());
    let live_nodes = driver.backend().live_node_count();
    let devtools_val = if devtools_enabled {
        match driver.devtools_snapshot(runtime) {
            Ok(Some(snap)) => JsValue::from_str(&snap),
            _ => JsValue::NULL,
        }
    } else {
        JsValue::NULL
    };
    let result = Object::new();
    crate::set_result_field(&result, "schema", &JsValue::from_str(driver.schema()));
    crate::set_result_field(
        &result,
        "nextWake",
        &JsValue::from_f64(driver.next_wake() as f64),
    );
    crate::set_result_field(&result, "sceneChecksum", &JsValue::from_str(&checksum_hex));
    crate::set_result_field(
        &result,
        "hostOps",
        &JsValue::from_f64(driver.host_op_count() as f64),
    );
    crate::set_result_field(&result, "liveNodes", &JsValue::from(live_nodes));
    crate::set_result_field(&result, "devtoolsSnapshot", &devtools_val);
    result.into()
}

fn call_emit_stream(
    runtime: &mut Runtime,
    port: &str,
    op: &str,
    payload_json: &str,
) -> Result<(), String> {
    runtime.scope(|scope| {
        let global = scope.global_object();
        let func = scope
            .get_str(global, "__pui_wasm_emit_stream")
            .map_err(|t| format_throw_cx(scope.cx(), t.0))?;
        let a0 = scope.new_string(port).map_err(|e| e.to_string())?;
        let a1 = scope.new_string(op).map_err(|e| e.to_string())?;
        let a2 = scope.new_string(payload_json).map_err(|e| e.to_string())?;
        scope
            .call(
                func.get(),
                Value::UNDEFINED,
                &[a0.get(), a1.get(), a2.get()],
            )
            .map_err(|t| format_throw_cx(scope.cx(), t.0))?;
        Ok(())
    })
}

fn call_deliver(
    runtime: &mut Runtime,
    req_id: u32,
    ok: bool,
    payload_json: &str,
) -> Result<(), String> {
    runtime.scope(|scope| {
        let global = scope.global_object();
        let func = scope
            .get_str(global, "__pui_wasm_deliver")
            .map_err(|t| format_throw_cx(scope.cx(), t.0))?;
        let a0 = Value::number(f64::from(req_id));
        let a1 = Value::bool(ok);
        let a2 = scope.new_string(payload_json).map_err(|e| e.to_string())?;
        scope
            .call(func.get(), Value::UNDEFINED, &[a0, a1, a2.get()])
            .map_err(|t| format_throw_cx(scope.cx(), t.0))?;
        Ok(())
    })
}

fn arg_to_rust_string(cx: &mut NativeCx<'_>, val: Value) -> Result<String, oxide_core::Throw> {
    if let Some(text) = cx.string_lossy(val) {
        return Ok(text);
    }
    let s = cx.to_string(val)?;
    Ok(cx.string_lossy(s).unwrap_or_default())
}

fn format_throw_runtime(runtime: &mut Runtime, val: Value) -> String {
    if let Some(summary) = runtime.thrown_summary(val) {
        match (summary.name, summary.message) {
            (Some(name), Some(msg)) => return format!("{name}: {msg}"),
            (Some(name), None) => return name,
            (None, Some(msg)) => return msg,
            (None, None) => {}
        }
    }
    runtime
        .display(val)
        .unwrap_or_else(|_| String::from("<uncaught exception>"))
}

fn format_throw_cx(cx: &mut NativeCx<'_>, val: Value) -> String {
    if let Some(s) = cx.string_lossy(val) {
        return s;
    }
    cx.to_string(val)
        .ok()
        .and_then(|s| cx.string_lossy(s))
        .unwrap_or_else(|| String::from("<uncaught exception>"))
}

fn normalize_virtual_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}
