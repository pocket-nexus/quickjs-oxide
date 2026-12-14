//! Host functions and host objects: the embedder's Rust code as JavaScript
//! functions, its values attached to JavaScript objects. Passes under
//! `--features gc-stress`.

use std::any::Any;
use std::cell::Cell;
use std::rc::Rc;

use oxide_core::heap::gc::HeapLimits;
use oxide_core::vm::native::{HostFn, NativeCall};
use oxide_core::{ErrorKind, NativeCx, Runtime, Throw, Value};

fn runtime() -> Runtime {
    Runtime::new(HeapLimits::default()).unwrap()
}

/// A host function held by a handle.
fn host_function(
    runtime: &mut Runtime,
    name: &str,
    length: u32,
    constructor: bool,
    data: &[Value],
    body: impl Fn(&mut NativeCx<'_>, NativeCall) -> Result<Value, Throw> + 'static,
) -> Value {
    let body: Rc<HostFn> = Rc::new(body);
    let function = runtime
        .native_cx()
        .new_host_function(name, length, constructor, data, body)
        .unwrap();
    let function = Value::object(function);
    runtime.hold(function);
    function
}

fn throw_type_error(cx: &mut NativeCx<'_>, message: &str) -> Throw {
    Throw(cx.new_error(ErrorKind::Type, message).unwrap())
}

fn message(runtime: &mut Runtime, thrown: Value) -> String {
    let summary = runtime.thrown_summary(thrown).unwrap();
    format!(
        "{}: {}",
        summary.name.unwrap_or_default(),
        summary.message.unwrap_or_default()
    )
}

#[test]
fn a_host_function_reads_its_receiver_and_arguments() {
    let mut runtime = runtime();
    let add = host_function(&mut runtime, "add", 2, false, &[], |cx, call| {
        assert_eq!(call.argc(), 3);
        assert!(!call.is_construct());
        assert_eq!(call.new_target(), Value::UNDEFINED);
        assert_eq!(call.arg(cx, 7), Value::UNDEFINED);
        let this = call.this(cx).as_int32().unwrap();
        let sum: i32 = call.args(cx).iter().map(|v| v.as_int32().unwrap()).sum();
        Ok(Value::int32(this * 100 + sum))
    });
    let args = [Value::int32(1), Value::int32(2), Value::int32(3)];
    assert_eq!(
        runtime.call(add, Value::int32(4), &args),
        Ok(Value::int32(406))
    );
    // `name` and `length` are the embedder's.
    let name = runtime.key_from_units(&"name".encode_utf16().collect::<Vec<_>>());
    let length = runtime.key_from_units(&"length".encode_utf16().collect::<Vec<_>>());
    let object = add.as_object().unwrap();
    let name = runtime.get(object, name.unwrap(), add).unwrap();
    assert_eq!(runtime.string_lossy(name).as_deref(), Some("add"));
    assert_eq!(
        runtime.get(object, length.unwrap(), add),
        Ok(Value::int32(2))
    );
    assert_eq!(runtime.type_of(add), "function");
}

#[test]
fn new_calls_a_host_constructor_and_rejects_a_host_function() {
    let mut runtime = runtime();
    let point = host_function(&mut runtime, "Point", 0, true, &[], |cx, call| {
        assert!(call.is_construct());
        assert_eq!(call.new_target(), call.callee());
        let object = cx.new_object().map_err(|_| throw_type_error(cx, "oom"))?;
        Ok(Value::object(object))
    });
    assert!(runtime.is_constructor(point));
    let made = runtime.construct(point, &[], point).unwrap();
    assert!(made.as_object().is_some());

    let plain = host_function(&mut runtime, "plain", 0, false, &[], |_, _| {
        Ok(Value::UNDEFINED)
    });
    assert!(!runtime.is_constructor(plain));
    let Err(Throw(thrown)) = runtime.construct(plain, &[], plain) else {
        panic!("a host function was constructed");
    };
    assert_eq!(
        message(&mut runtime, thrown),
        "TypeError: plain is not a constructor"
    );
}

#[test]
fn captured_values_are_read_and_written_across_calls() {
    let mut runtime = runtime();
    let counter = host_function(
        &mut runtime,
        "counter",
        0,
        false,
        &[Value::int32(10)],
        |cx, call| {
            assert_eq!(call.data_len(cx), 1);
            let next = call.data(cx, 0).as_int32().unwrap() + 1;
            call.set_data(cx, 0, Value::int32(next));
            Ok(Value::int32(next))
        },
    );
    for expected in 11..14 {
        runtime.run_gc();
        assert_eq!(
            runtime.call(counter, Value::UNDEFINED, &[]),
            Ok(Value::int32(expected))
        );
    }
}

#[test]
fn a_thrown_value_propagates_to_the_caller() {
    let mut runtime = runtime();
    let fail = host_function(&mut runtime, "fail", 0, false, &[], |cx, _| {
        Err(throw_type_error(cx, "x is required"))
    });
    let Err(Throw(thrown)) = runtime.call(fail, Value::UNDEFINED, &[]) else {
        panic!("the body's throw was lost");
    };
    assert_eq!(message(&mut runtime, thrown), "TypeError: x is required");
}

#[test]
fn a_body_reenters_its_own_function() {
    let mut runtime = runtime();
    let depth = host_function(&mut runtime, "depth", 1, false, &[], |cx, call| {
        let n = call.arg(cx, 0).as_int32().unwrap();
        if n == 0 {
            return Ok(Value::int32(0));
        }
        let inner = cx.call(call.callee(), Value::UNDEFINED, &[Value::int32(n - 1)])?;
        Ok(Value::int32(inner.as_int32().unwrap() + 1))
    });
    assert_eq!(
        runtime.call(depth, Value::UNDEFINED, &[Value::int32(100)]),
        Ok(Value::int32(100))
    );
}

#[test]
fn unbounded_recursion_is_a_stack_overflow() {
    let mut runtime = runtime();
    let deepest = Rc::new(Cell::new(0u32));
    let seen = Rc::clone(&deepest);
    let recurse = host_function(&mut runtime, "recurse", 1, false, &[], move |cx, call| {
        let n = call.arg(cx, 0).as_int32().unwrap();
        seen.set(seen.get().max(n as u32));
        cx.call(call.callee(), Value::UNDEFINED, &[Value::int32(n + 1)])
    });
    let Err(Throw(thrown)) = runtime.call(recurse, Value::UNDEFINED, &[Value::int32(0)]) else {
        panic!("unbounded recursion returned");
    };
    assert_eq!(
        message(&mut runtime, thrown),
        "InternalError: stack overflow"
    );
    assert!(deepest.get() > 100);
    // The runtime runs normally after the overflow.
    let one = host_function(&mut runtime, "one", 0, false, &[], |_, _| {
        Ok(Value::int32(1))
    });
    assert_eq!(
        runtime.call(one, Value::UNDEFINED, &[]),
        Ok(Value::int32(1))
    );
}

#[test]
fn dropped_host_functions_free_their_records_and_bodies() {
    let mut runtime = runtime();
    runtime.run_gc();
    let before = runtime.memory_report().internals.live;
    let body_count = Rc::new(());
    for _ in 0..10_000 {
        let captured = Rc::clone(&body_count);
        let body: Rc<HostFn> = Rc::new(move |_, _| {
            let _ = &captured;
            Ok(Value::UNDEFINED)
        });
        runtime
            .native_cx()
            .new_host_function("f", 0, false, &[], body)
            .unwrap();
    }
    runtime.run_gc();
    assert_eq!(runtime.memory_report().internals.live, before);
    assert_eq!(Rc::strong_count(&body_count), 1);
}

#[test]
fn a_body_that_allocates_keeps_its_arguments() {
    let mut runtime = runtime();
    let concat = host_function(&mut runtime, "concat", 2, false, &[], |cx, call| {
        let first = cx.string_lossy(call.arg(cx, 0)).unwrap();
        // Allocations between the reads collect under `gc-stress`.
        for _ in 0..8 {
            cx.new_object().map_err(|_| throw_type_error(cx, "oom"))?;
        }
        let second = cx.string_lossy(call.arg(cx, 1)).unwrap();
        cx.new_string(&format!("{first}{second}"))
            .map_err(|_| throw_type_error(cx, "oom"))
    });
    let a = runtime.new_string("ab").unwrap();
    let a_handle = runtime.hold(a);
    let b = runtime.new_string("cd").unwrap();
    let b_handle = runtime.hold(b);
    let result = runtime.call(concat, Value::UNDEFINED, &[a, b]).unwrap();
    assert_eq!(runtime.string_lossy(result).as_deref(), Some("abcd"));
    runtime.release(a_handle);
    runtime.release(b_handle);
}

/// A datum whose drop the test observes through the `Rc`'s count.
struct Watched(#[allow(dead_code)] Rc<()>);

#[test]
fn a_host_object_holds_the_embedders_value() {
    let mut runtime = runtime();
    let prototype = runtime.new_object().unwrap();
    runtime.hold(Value::object(prototype));
    let object = runtime
        .native_cx()
        .new_host_object(Some(prototype), Rc::new(41_u32) as Rc<dyn Any>)
        .unwrap();
    runtime.hold(Value::object(object));
    let datum = runtime.native_cx().host_data(object).unwrap();
    assert_eq!(datum.downcast_ref::<u32>(), Some(&41));
    assert!(datum.downcast_ref::<String>().is_none());
    assert_eq!(runtime.get_prototype_of(object), Ok(Some(prototype)));
    assert_eq!(runtime.type_of(Value::object(object)), "object");
    // An ordinary object has no datum.
    assert!(runtime.native_cx().host_data(prototype).is_none());
}

#[test]
fn a_collected_host_object_drops_its_datum() {
    let mut runtime = runtime();
    let watch = Rc::new(());
    let kept = runtime
        .native_cx()
        .new_host_object(None, Rc::new(Watched(Rc::clone(&watch))))
        .unwrap();
    let handle = runtime.hold(Value::object(kept));
    runtime
        .native_cx()
        .new_host_object(None, Rc::new(Watched(Rc::clone(&watch))))
        .unwrap();
    runtime.run_gc();
    assert_eq!(
        Rc::strong_count(&watch),
        2,
        "only the unreachable datum drops"
    );
    runtime.release(handle);
    runtime.run_gc();
    assert_eq!(Rc::strong_count(&watch), 1);
}

#[test]
fn many_host_objects_survive_while_rooted() {
    let mut runtime = runtime();
    let array = runtime.new_array(0).unwrap();
    runtime.hold(Value::object(array));
    for index in 0..1_000u32 {
        let object = runtime
            .native_cx()
            .new_host_object(None, Rc::new(index))
            .unwrap();
        runtime
            .heap_mut()
            .set_element(array, index, Value::object(object))
            .unwrap();
    }
    runtime.run_gc();
    for index in [0u32, 499, 999] {
        let object = runtime
            .heap()
            .get_element(array, index)
            .as_object()
            .unwrap();
        let datum = runtime.native_cx().host_data(object).unwrap();
        assert_eq!(datum.downcast_ref::<u32>(), Some(&index));
    }
}

#[test]
fn root_scope_and_str_helpers_keep_values_live_and_truncate_on_exit() {
    let mut runtime = runtime();
    let baseline_roots = runtime.heap_mut().roots().len();

    let promoted = runtime.scope(|s| {
        let obj = s.new_object().unwrap();
        let greeting = s.new_string(&"hello-".repeat(16)).unwrap();
        assert!(s.set_str(*obj, "greeting", *greeting).unwrap());
        assert!(s.has_str(*obj, "greeting").unwrap());
        assert!(s.has_own_str(*obj, "greeting").unwrap());

        // Nested scope and early-error truncation.
        let nested_err: Result<(), oxide_core::HeapError> = s.cx().scope(|inner| {
            let _temp = inner.new_string("temporary-nested-root")?;
            Err(oxide_core::HeapError::OutOfMemory)
        });
        assert_eq!(nested_err, Err(oxide_core::HeapError::OutOfMemory));

        let desc = oxide_core::PropertyDescriptor {
            value: Some(Value::int32(42)),
            writable: Some(false),
            enumerable: Some(true),
            configurable: Some(true),
            get: None,
            set: None,
        };
        assert!(s.define_own_str(*obj, "answer", &desc).unwrap());

        let big = s
            .new_bigint_limbs(true, &[0x1234_5678_9abc_def0, 0xfeed_face_cafe_babe, 0])
            .unwrap();
        assert!(s.set_str(*obj, "big", *big).unwrap());

        // Force a full GC while values are held only by `RootScope`.
        s.cx().run_gc();

        let got_greeting = s.get_str(*obj, "greeting").unwrap();
        assert_eq!(
            s.cx().string_lossy(*got_greeting).as_deref(),
            Some("hello-".repeat(16).as_str())
        );
        assert_eq!(s.get_str(*obj, "answer").unwrap().get(), Value::int32(42));
        assert!(s.delete_str(*obj, "answer").unwrap());
        assert!(!s.has_own_str(*obj, "answer").unwrap());

        s.hold(Value::from(obj))
    });

    assert_eq!(
        runtime.heap_mut().roots().len(),
        baseline_roots,
        "RootScope must truncate all temporary roots on exit"
    );

    runtime.run_gc();
    let held_obj = runtime.held(promoted).as_object().unwrap();
    let big_val = runtime.get_str(held_obj, "big").unwrap();
    assert_eq!(
        runtime.bigint_parts(big_val),
        Some((true, &[0x1234_5678_9abc_def0, 0xfeed_face_cafe_babe][..]))
    );
    runtime.release(promoted);

    // `with_held` releases its handle automatically on return.
    let handles_before = runtime.heap().handles_ref().live_count();
    let str_val = runtime.new_string("scoped-handle").unwrap();
    let text = runtime.with_held(str_val, |rt, h| {
        rt.run_gc();
        rt.string_lossy(rt.held(h)).unwrap()
    });
    assert_eq!(text, "scoped-handle");
    assert_eq!(runtime.heap().handles_ref().live_count(), handles_before);
}

#[test]
fn static_array_buffer_typed_array_cache_reads_and_ignores_writes() {
    static BYTES: [u8; 8] = [
        0x00, 0x00, 0x80, 0x3f, // 1.0f32
        0x00, 0x00, 0x20, 0x40, // 2.5f32
    ];
    let mut runtime = runtime();
    let static_buf = runtime.native_cx().new_static_array_buffer(&BYTES).unwrap();
    let buf_handle = runtime.hold(Value::object(static_buf));
    let global = runtime.global_object();

    let f32_ctor = runtime.get_str(global, "Float32Array").unwrap();
    let f32_view = runtime
        .construct(f32_ctor, &[Value::object(static_buf)], f32_ctor)
        .unwrap();
    let f32_handle = runtime.hold(f32_view);

    let u8_ctor = runtime.get_str(global, "Uint8Array").unwrap();
    let u8_view = runtime
        .construct(u8_ctor, &[Value::object(static_buf)], u8_ctor)
        .unwrap();
    let u8_handle = runtime.hold(u8_view);

    let f32_obj = runtime.held(f32_handle).as_object().unwrap();
    let u8_obj = runtime.held(u8_handle).as_object().unwrap();
    assert_eq!(runtime.get_str(f32_obj, "0").unwrap(), Value::number(1.0));
    assert_eq!(runtime.get_str(f32_obj, "1").unwrap(), Value::number(2.5));
    assert_eq!(runtime.get_str(u8_obj, "2").unwrap(), Value::int32(0x80));

    // Attempting to write to a Store::Static buffer must not panic or corrupt the static slice.
    let _ = runtime.set_str(f32_obj, "0", Value::number(99.0));
    let _ = runtime.set_str(u8_obj, "2", Value::int32(0x11));
    assert_eq!(runtime.get_str(f32_obj, "0").unwrap(), Value::number(1.0));
    assert_eq!(runtime.get_str(u8_obj, "2").unwrap(), Value::int32(0x80));
    assert_eq!(BYTES[2], 0x80);

    runtime.release(u8_handle);
    runtime.release(f32_handle);
    runtime.release(buf_handle);
}
