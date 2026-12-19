//! `Array.prototype.slice` on arrays far past `ArrayCreate`'s up-front
//! reserve of 65,536 element slots. The dense fast path used to write `count`
//! elements into a result with storage for only the reserve: past it the
//! write either panicked (`index out of bounds`) or landed in another
//! object's slots, so a 19,670,425-element slice lost its last element.
//!
//! The sizes straddling the reserve are in the corpus
//! (`core/tests/corpus/array_slice_large.js`); these are too long for a run
//! that collects at every allocation.

use quickjs_oxide::engine::api::core::{Runtime, Value};
use quickjs_oxide_host::SystemHost;

fn eval_string(program: &str) -> String {
    let runtime = Runtime::new_with_host_services(SystemHost::default());
    let context = runtime.new_context().expect("create context");
    match context.eval(program) {
        Ok(Value::String(value)) => value.to_utf8_lossy(),
        Ok(other) => panic!("expected a string completion, got {other:?}"),
        Err(error) => panic!("evaluation failed: {error}"),
    }
}

/// Slices of an `n`-element array of its indices, each checked element by
/// element, plus a filled array, a holey one and one whose tail has no
/// storage.
fn check_size(n: u32) {
    let program = format!(
        r#"
        function same(b, from, count) {{
          if (b.length !== count) return 'length ' + b.length;
          for (var i = 0; i < count; i++) {{
            if (!(i in b) || b[i] !== from + i) return 'at ' + i + ': ' + b[i];
          }}
          return 'ok';
        }}
        var n = {n};
        var a = new Array(n);
        for (var i = 0; i < n; i++) a[i] = i;
        var out = [
          same(a.slice(0), 0, n),
          same(a.slice(1), 1, n - 1),
          same(a.slice(0, 10), 0, 10),
          same(a.slice(n - 70000, n - 1), n - 70000, 69999),
          same(a.slice(-65537), n - 65537, 65537),
        ];
        var f = new Array(n).fill(1).slice(1);
        out.push(f.length, f[f.length - 1], f.includes(undefined));
        var h = new Array(n); h[0] = 'first'; h[n - 1] = 'last';
        var hs = h.slice(0);
        out.push(hs.length, hs[0], hs[n - 1], 1 in hs, (n - 2) in hs);
        var t = new Array(n); t[0] = 'only';
        var ts = t.slice(0);
        out.push(ts.length, ts[0], (n - 1) in ts);
        ts[n - 1] = 'grown';
        out.push(ts[n - 1], ts.length);
        out.join(' ');
        "#
    );
    let m = n - 1;
    assert_eq!(
        eval_string(&program),
        format!("ok ok ok ok ok {m} 1 false {n} first last false false {n} only false grown {n}"),
        "n = {n}"
    );
}

#[test]
#[cfg_attr(
    feature = "gc-stress",
    ignore = "gc-stress collects at every allocation"
)]
fn slice_of_100_000_elements_keeps_every_element() {
    check_size(100_000);
}

#[test]
#[cfg_attr(
    feature = "gc-stress",
    ignore = "gc-stress collects at every allocation"
)]
fn slice_of_1_000_000_elements_keeps_every_element() {
    check_size(1_000_000);
}

/// The size eta's CI met (Windows: "the len is 19670425 but the index is
/// 19670425").
#[test]
#[cfg_attr(
    feature = "gc-stress",
    ignore = "gc-stress collects at every allocation"
)]
fn slice_of_19_670_425_elements_keeps_the_last_element() {
    let result = eval_string(
        r#"
        var n = 19670425;
        var big = new Array(n).fill(1);
        big[0] = 'first'; big[65536] = 'reserve'; big[n - 1] = 'last';
        var cut = big.slice(1);
        var copy = big.slice(0);
        [
          cut.length, cut[0], cut[65535], cut[cut.length - 1],
          cut.includes(undefined), cut.indexOf('last'),
          copy.length, copy[0], copy[n - 1], copy.includes(undefined),
          big.length, big[0], big[n - 1], big.includes(undefined),
        ].join(' ');
        "#,
    );
    assert_eq!(
        result,
        "19670424 1 reserve last false 19670423 \
         19670425 first last false \
         19670425 first last false"
    );
}
