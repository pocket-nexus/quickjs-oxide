//! A source-capable embedder uses the same optional tables as the core.

use quickjs_oxide::engine::api::core::{Runtime, RuntimeConfig, Value};

fn runtime(lazy: bool) -> Runtime {
    Runtime::try_with_config(RuntimeConfig::low_memory().with_lazy_builtins(lazy)).unwrap()
}

#[test]
fn builtin_keys_in_order_descriptors_and_aliases_match_the_eager_realm() {
    // Check every member, including offsets after constructors, accessors
    // and symbol keys. Reading the full descriptor must expose a data value.
    let script = r#"
        const objects = [Math, Reflect, JSON, Object, Object.prototype, Function.prototype,
          Array, Array.prototype, String, String.prototype, Date, Date.prototype,
          Map.prototype, Set.prototype, WeakMap.prototype, WeakSet.prototype,
          Number, Number.prototype, Boolean.prototype, BigInt, BigInt.prototype,
          Symbol, Symbol.prototype, Promise, Promise.prototype, RegExp.prototype,
          ArrayBuffer.prototype, DataView.prototype, Uint8Array, Uint8Array.prototype,
          Object.getPrototypeOf(Uint8Array.prototype), Iterator, Iterator.prototype, Atomics,
          Object.getPrototypeOf(Object.getPrototypeOf((function* () {})())),
          Object.getPrototypeOf(Object.getPrototypeOf((async function* () {})()))];
        const result = objects.map(obj => Reflect.ownKeys(obj).map(key => {
          const d = Object.getOwnPropertyDescriptor(obj, key);
          const f = d.value;
          return [String(key), d.configurable, d.enumerable, d.writable,
            typeof f, typeof d.get, typeof d.set,
            typeof f === 'function' ? [f.name, f.length, obj[key] === f] : null];
        }));
        JSON.stringify(result)
    "#;
    let eager = runtime(false);
    let lazy = runtime(true);
    let expected = eager.context().eval(script).unwrap();
    assert_eq!(lazy.context().eval(script).unwrap(), expected);
    let aliases = r#"
        Array.prototype.values === Array.prototype[Symbol.iterator] &&
        Uint8Array.prototype.values === Uint8Array.prototype[Symbol.iterator] &&
        Uint8Array.prototype.toString === Array.prototype.toString &&
        String.prototype.trimEnd === String.prototype.trimRight &&
        String.prototype.trimStart === String.prototype.trimLeft &&
        Set.prototype.keys === Set.prototype.values &&
        Set.prototype.values === Set.prototype[Symbol.iterator] &&
        Map.prototype.entries === Map.prototype[Symbol.iterator] &&
        Number.parseInt === parseInt &&
        Date.prototype.toGMTString === Date.prototype.toUTCString
    "#;
    assert_eq!(lazy.context().eval(aliases).unwrap(), Value::Bool(true));
}

#[test]
fn changing_a_builtin_does_not_change_other_runtimes_or_stale_a_cache() {
    let first = runtime(true);
    let second = runtime(true);
    let context = first.context();
    let script = r#"
        const a = [21];
        const original = a.map;
        function read(x) { return x.map }
        for (let i = 0; i < 12; ++i) if (read(a) !== original) throw i;
        Array.prototype.map = 3;
        const replaced = read(a) === 3;
        delete Array.prototype.map;
        const removed = read(a) === undefined;
        Object.defineProperty(Array.prototype, 'map', { get() { return this[0] * 2 } });
        replaced && removed && read(a) === 42 && original.call(a, x => x * 2)[0] === 42
    "#;
    assert_eq!(context.eval(script).unwrap(), Value::Bool(true));
    first.run_gc().unwrap();
    assert_eq!(context.eval("read(a)").unwrap(), Value::Int(42));
    assert_eq!(
        second.context().eval("[21].map(x => x * 2)[0]").unwrap(),
        Value::Int(42)
    );
}

#[test]
fn writes_compaction_and_freezing_preserve_unread_neighbors() {
    let runtime = runtime(true);
    let script = r#"
        Math.ceil = 7;
        Object.defineProperty(Math, 'min', {get() { return this.ceil + 1 }});
        Object.defineProperty(Math, 'floor', {writable: false});
        const forwarded = new Proxy(Math, {});
        const child = Object.create(Math);
        child.exp = 2;
        const ok = forwarded.min === 8 && !Reflect.set(child, 'floor', 1) &&
          child.floor(4.5) === 4 && child.exp === 2 && forwarded.exp(0) === 1;
        // Compact the dictionary, recycle free slots and resolve a method
        // near the tail of its original list.
        for (const key of Object.getOwnPropertyNames(Math).slice(0, 26)) delete Math[key];
        Math.min = 11;
        Math.ceil = 12;
        Object.setPrototypeOf(Math, null);
        Object.preventExtensions(Math);
        const untouched = Math.imul(6, 7) === 42;
        Object.freeze(Math);
        ok && untouched && Object.isFrozen(Math) && Math.min === 11 &&
          Math.ceil === 12 && Math.clz32(1) === 31 && !Reflect.deleteProperty(Math, 'clz32')
    "#;
    assert_eq!(runtime.context().eval(script).unwrap(), Value::Bool(true));
}
