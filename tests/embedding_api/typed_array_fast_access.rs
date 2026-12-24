//! End-to-end tests for TypedArray fast element access and its fallback paths
//! (numeric conversions, bounds, detach, resizable fixed/tracking views,
//! shared/static buffers, BigInt views, NaN canonicalization, and side-effect
//! ordering).

use quickjs_oxide::engine::api::core::{JsString, PropertyKey, Runtime, Value};

fn js_str(s: &'static str) -> Value {
    Value::String(JsString::from_static(s))
}

#[test]
fn numeric_conversions_and_offsets_match_spec_across_all_typed_arrays() {
    let rt = Runtime::new();
    let ctx = rt.context();
    let result = ctx
        .eval(
            r#"(function () {
  "use strict";
  const assertEq = (a, b, msg) => {
    if (!Object.is(a, b)) throw new Error(`${msg}: got ${String(a)}, expected ${String(b)}`);
  };

  // Int8 / Uint8 with nonzero offset and double + int32 writes
  {
    const ab = new ArrayBuffer(10);
    const i8 = new Int8Array(ab, 2, 6);
    const u8 = new Uint8Array(ab, 2, 6);
    const vals = [-1, 128, 256 + 7, 4294967296 + 130.9, -4294967296 - 3.7, NaN];
    const expI = [-1, -128, 7, -126, -3, 0];
    const expU = [255, 128, 7, 130, 253, 0];
    for (let i = 0; i < vals.length; i++) {
      i8[i] = vals[i];
      assertEq(i8[i], expI[i], `i8[${i}]`);
      assertEq(u8[i], expU[i], `u8[${i}]`);
    }
    // OOB write does not touch trailing buffer bytes and does not throw in strict mode
    i8[6] = 77;
    i8[7] = 88;
    const raw = new Uint8Array(ab);
    assertEq(raw[0], 0, "before offset");
    assertEq(raw[1], 0, "before offset 1");
    assertEq(raw[8], 0, "after view 8");
    assertEq(raw[9], 0, "after view 9");
  }

  // Uint8Clamped round-half-to-even + int32 clamp
  {
    const c = new Uint8ClampedArray(10);
    const inputs = [-10, 0, 255, 300, 0.5, 1.5, 2.5, 3.5, 254.5, NaN];
    const expect = [0, 0, 255, 255, 0, 2, 2, 4, 254, 0];
    for (let i = 0; i < inputs.length; i++) {
      c[i] = inputs[i];
      assertEq(c[i], expect[i], `clamped[${i}]`);
    }
  }

  // Int16 / Uint16 with nonzero offset and non-multiple backing buffer length
  {
    const ab = new ArrayBuffer(11);
    const i16 = new Int16Array(ab, 2, 4);
    const u16 = new Uint16Array(ab, 2, 4);
    const vals = [-1, 32768, 65536 + 9, -4294967295.9];
    const expI = [-1, -32768, 9, 1];
    const expU = [65535, 32768, 9, 1];
    for (let i = 0; i < vals.length; i++) {
      u16[i] = vals[i];
      assertEq(i16[i], expI[i], `i16[${i}]`);
      assertEq(u16[i], expU[i], `u16[${i}]`);
    }
    assertEq(u16[4], undefined, "u16 OOB");
  }

  // Int32 / Uint32 including >= 2^31 and large double wrapping
  {
    const ab = new ArrayBuffer(22);
    const i32 = new Int32Array(ab, 4, 4);
    const u32 = new Uint32Array(ab, 4, 4);
    i32[0] = 2147483647;
    i32[1] = -2147483648;
    u32[2] = 4294967295;
    u32[3] = 4294967296 * 3 + 17.8;
    assertEq(i32[0], 2147483647, "i32[0]");
    assertEq(u32[0], 2147483647, "u32[0]");
    assertEq(i32[1], -2147483648, "i32[1]");
    assertEq(u32[1], 2147483648, "u32[1]");
    assertEq(i32[2], -1, "i32[2]");
    assertEq(u32[2], 4294967295, "u32[2]");
    assertEq(u32[3], 17, "u32[3]");
    assertEq(i32[4], undefined, "i32 OOB");
  }

  // Float16 / Float32 / Float64 including int32 writes, -0, Infinity, NaN boxing safety
  {
    const f16 = new Float16Array(4);
    f16[0] = 5;
    f16[1] = 1.5;
    f16[2] = -0;
    f16[3] = 1e9;
    assertEq(f16[0], 5, "f16[0]");
    assertEq(f16[1], 1.5, "f16[1]");
    assertEq(f16[2], -0, "f16[2]");
    assertEq(f16[3], Infinity, "f16[3]");

    const ab32 = new ArrayBuffer(16);
    const f32 = new Float32Array(ab32, 4, 3);
    const u32 = new Uint32Array(ab32, 4, 3);
    f32[0] = -7;
    f32[1] = -0;
    // Quiet negative f32 NaN whose widened f64 hits NaN-boxing tag space (0xFFFC...)
    u32[2] = 0xffe00000;
    assertEq(f32[0], -7, "f32[0]");
    assertEq(f32[1], -0, "f32[1]");
    assertEq(typeof f32[2], "number", "f32 NaN typeof");
    assertEq(Number.isNaN(f32[2]), true, "f32 NaN isNaN");

    const ab64 = new ArrayBuffer(32);
    const f64 = new Float64Array(ab64, 8, 3);
    const dv = new DataView(ab64, 8);
    f64[0] = 42;
    f64[1] = -0;
    // Raw bits matching ObjectId(1) tag (0xFFFB_0000_0000_0001)
    dv.setUint32(16, 0x00000001, true);
    dv.setUint32(20, 0xfffb0000, true);
    assertEq(f64[0], 42, "f64[0]");
    assertEq(f64[1], -0, "f64[1]");
    assertEq(typeof f64[2], "number", "f64 NaN typeof");
    assertEq(Number.isNaN(f64[2]), true, "f64 NaN isNaN");
  }

  return "ok";
})()"#,
        )
        .unwrap();
    assert_eq!(result, js_str("ok"));
}

#[test]
fn oob_detached_prototype_and_side_effect_order_are_preserved() {
    let rt = Runtime::new();
    let ctx = rt.context();
    let result = ctx
        .eval(
            r#"(function () {
  "use strict";
  const assertEq = (a, b, msg) => {
    if (!Object.is(a, b)) throw new Error(`${msg}: got ${String(a)}, expected ${String(b)}`);
  };

  // OOB read on TypedArray must NOT consult prototype getters
  const proto = Object.getPrototypeOf(Int32Array.prototype);
  let getterCalled = 0;
  Object.defineProperty(proto, 5, {
    configurable: true,
    get() { getterCalled++; return 999; },
  });
  try {
    const a = new Int32Array(3);
    assertEq(a[5], undefined, "OOB skips prototype getter");
    assertEq(a[-1], undefined, "negative index skips prototype");
    assertEq(getterCalled, 0, "getter never called");
  } finally {
    delete proto[5];
  }

  // Side-effect order on OOB and detached writes: ToPropertyKey -> ToNumber/ToBigInt
  {
    const log = [];
    const ab = new ArrayBuffer(16);
    const a = new Int32Array(ab);
    a[99] = { valueOf() { log.push("oob-val"); return 123; } };
    a[{ toString() { log.push("key"); return "1"; } }] = {
      valueOf() { log.push("val"); return 45; }
    };
    assertEq(a[1], 45, "converted key/value write");

    // valueOf detaches the buffer before write commits
    a[0] = { valueOf() { log.push("detach-during-conv"); ab.transfer(); return 99; } };
    assertEq(ab.detached, true, "buffer detached");
    assertEq(a[0], undefined, "read after detach");

    // Numeric write after detach is silent no-op, even in strict mode
    a[0] = 77;
    assertEq(a[0], undefined, "read after detached write");

    // User valueOf still runs after detach
    a[0] = { valueOf() { log.push("detached-val"); return 1; } };

    // Symbol and BigInt still throw TypeError on detached numeric TypedArray
    let threwSym = false;
    try { a[0] = Symbol(); } catch (e) { threwSym = e instanceof TypeError; }
    assertEq(threwSym, true, "Symbol throws on detached Int32Array");

    let threwBig = false;
    try { a[0] = 1n; } catch (e) { threwBig = e instanceof TypeError; }
    assertEq(threwBig, true, "BigInt throws on detached Int32Array");

    assertEq(log.join(","), "oob-val,key,val,detach-during-conv,detached-val", "effect order");
  }

  // BigInt64Array / BigUint64Array: number throws even when OOB or detached
  {
    const ab = new ArrayBuffer(16);
    const bi = new BigInt64Array(ab);
    bi[0] = -5n;
    assertEq(bi[0], -5n, "BigInt64 read/write");
    for (const idx of [0, 5]) {
      let threw = false;
      try { bi[idx] = 1; } catch (e) { threw = e instanceof TypeError; }
      assertEq(threw, true, `number into BigInt64Array[${idx}] throws`);
    }
    ab.transfer();
    let threwDetached = false;
    try { bi[0] = 1; } catch (e) { threwDetached = e instanceof TypeError; }
    assertEq(threwDetached, true, "number into detached BigInt64Array throws");
    assertEq(bi[0], undefined, "detached BigInt64Array read");
  }

  return "ok";
})()"#,
        )
        .unwrap();
    assert_eq!(result, js_str("ok"));
}

#[test]
fn resizable_shared_and_static_buffers_keep_existing_semantics() {
    static ASSET: [u8; 16] = [10, 20, 30, 40, 50, 60, 70, 80, 1, 2, 3, 4, 5, 6, 7, 8];
    let rt = Runtime::new();
    let ctx = rt.context();

    // Resizable ArrayBuffer: fixed-length and length-tracking views with zero
    // and nonzero offsets, shrink/grow invalidation & recovery, detach, and
    // conversion side effects.
    let res = ctx
        .eval(
            r#"(function () {
  "use strict";
  const assertEq = (a, b, msg) => {
    if (!Object.is(a, b)) throw new Error(`${msg}: got ${String(a)}, expected ${String(b)}`);
  };

  const ab = new ArrayBuffer(20, { maxByteLength: 32 });
  const fixed = new Int32Array(ab, 0, 4);
  const tracking = new Int32Array(ab);
  const offsetFixed = new Int32Array(ab, 4, 3);
  const offsetTracking = new Int32Array(ab, 8);
  fixed[0] = 111;
  fixed[3] = 444;
  tracking[4] = 555;
  assertEq(tracking[0], 111, "tracking sees fixed write");
  assertEq(offsetFixed[2], 444, "offsetFixed[2]");
  assertEq(offsetTracking[2], 555, "offsetTracking[2]");

  // Shrink below fixed view's end (8 bytes < 16 bytes): ENTIRE fixed views are OOB!
  ab.resize(8);
  assertEq(fixed[0], undefined, "shrunk fixed[0] is undefined");
  assertEq(offsetFixed[0], undefined, "shrunk offsetFixed[0] is undefined");
  fixed[0] = 999; // MUST NOT overwrite byte 0 of ab!
  offsetFixed[0] = 888;
  assertEq(tracking[0], 111, "shrunk fixed write did not mutate backing");
  assertEq(tracking[1], 0, "tracking[1]");
  assertEq(tracking[2], undefined, "tracking shrunk length");
  assertEq(offsetTracking[0], undefined, "offsetTracking shrunk to 0");

  // Shrink below byteOffset=8 (to 4 bytes)
  ab.resize(4);
  assertEq(offsetTracking[0], undefined, "offsetTracking below byteOffset");
  offsetTracking[0] = 777;
  assertEq(tracking[0], 111, "tracking[0] intact after offsetTracking OOB write");
  assertEq(tracking[1], undefined, "tracking shrunk to 1");

  // Grow back: fixed views are in bounds again with original values intact
  ab.resize(24);
  assertEq(fixed[0], 111, "regrown fixed[0]");
  assertEq(offsetFixed[0], 0, "regrown offsetFixed[0]");
  assertEq(tracking[4], 0, "grown tracking[4]");
  tracking[5] = 606;
  assertEq(offsetTracking[3], 606, "grown offsetTracking[3]");

  // Conversion side effects: valueOf shrinks buffer before write commits
  const log = [];
  fixed[0] = { valueOf() { log.push("fixed-shrink"); ab.resize(4); return 888; } };
  assertEq(tracking[0], 111, "shrink during valueOf drops fixed write");
  ab.resize(16);
  offsetTracking[0] = { valueOf() { log.push("track-shrink"); ab.resize(4); return 999; } };
  ab.resize(16);
  assertEq(offsetTracking[0], 0, "shrink during valueOf drops tracking write");
  assertEq(log.join(","), "fixed-shrink,track-shrink", "resizable effect log");

  // Detach resizable buffer: reads undefined, numeric writes dropped, valueOf still runs
  ab.transfer();
  assertEq(fixed[0], undefined, "detached resizable fixed read");
  assertEq(tracking[0], undefined, "detached resizable tracking read");
  fixed[0] = 1;
  tracking[0] = 1;
  let sawDetachedEffect = false;
  tracking[0] = { valueOf() { sawDetachedEffect = true; return 1; } };
  assertEq(sawDetachedEffect, true, "detached resizable valueOf runs");

  // SharedArrayBuffer (fixed and growable)
  const sab = new SharedArrayBuffer(8, { maxByteLength: 16 });
  const sf = new Int32Array(sab, 0, 2);
  const st = new Int32Array(sab);
  sf[0] = 12345;
  assertEq(sf[0], 12345, "shared fixed");
  assertEq(st[0], 12345, "shared tracking");
  sab.grow(16);
  st[3] = 67890;
  assertEq(st[3], 67890, "shared grown");
  sf[2] = 999; // OOB for fixed view even after grow
  assertEq(st[2], 0, "shared fixed OOB did not write");

  return "ok";
})()"#,
        )
        .unwrap();
    assert_eq!(res, js_str("ok"));

    // Static copy-on-write buffer: read without copying, OOB write doesn't copy,
    // first in-bounds write materializes and subsequent fast writes work.
    let buf = ctx.new_static_array_buffer(&ASSET).unwrap();
    let global = ctx.global_object().unwrap();
    let asset_key = PropertyKey::from_js_string(JsString::from_static("asset"));
    ctx.set_property(&global, &asset_key, Value::Object(buf.clone()))
        .unwrap();
    assert!(
        ctx.with_array_buffer_bytes(&buf, |actual| std::ptr::eq(actual, &ASSET[..]))
            .unwrap()
    );

    let static_res = ctx
        .eval(
            r#"(function () {
  "use strict";
  const u8 = new Uint8Array(asset);
  const u16 = new Uint16Array(asset);
  if (u8[0] !== 10 || u8[15] !== 8 || u8[16] !== undefined) return "bad-read";
  if (u16[0] !== (10 | (20 << 8))) return "bad-u16";
  // OOB write must not materialize
  u8[16] = 99;
  return "still-static";
})()"#,
        )
        .unwrap();
    assert_eq!(static_res, js_str("still-static"));
    assert!(
        ctx.with_array_buffer_bytes(&buf, |actual| std::ptr::eq(actual, &ASSET[..]))
            .unwrap(),
        "reads and OOB writes must keep static backing borrowed"
    );

    let cow_res = ctx
        .eval(
            r#"(function () {
  "use strict";
  const u8 = new Uint8Array(asset);
  u8[0] = 99;
  u8[1] = 88;
  return `${u8[0]},${u8[1]},${u8[2]}`;
})()"#,
        )
        .unwrap();
    assert_eq!(cow_res, js_str("99,88,30"));
    assert!(
        !ctx.with_array_buffer_bytes(&buf, |actual| std::ptr::eq(actual, &ASSET[..]))
            .unwrap(),
        "first in-bounds write must materialize owned copy"
    );
}
