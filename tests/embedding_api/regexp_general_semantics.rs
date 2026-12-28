//! Regression tests for general RegExp execution, fast-path builtins,
//! inline short Latin-1 strings, cached shapes, and protocol delegation.

use quickjs_oxide::engine::api::core::{Runtime, Value};
use quickjs_oxide_host::SystemHost;

fn eval_str(script: &str) -> String {
    let runtime = Runtime::new_with_host_services(SystemHost::default());
    let context = runtime.new_context().expect("create context");
    match context.eval(script) {
        Ok(Value::String(s)) => s.to_utf8_lossy(),
        Ok(other) => panic!("expected string result, got {other:?}"),
        Err(err) => panic!("script failed: {err}\nscript:\n{script}"),
    }
}

#[test]
fn regexp_replace_covers_one_byte_two_byte_substitutions_and_edge_cases() {
    let out = eval_str(
        r#"
        (() => {
            const out = [];
            // One-byte literal & no-match (zero-change fast path)
            out.push("hello world".replace(/xyz/g, "X"));
            out.push("  trim me  ".replace(/^\s+|\s+$/g, ""));
            // One-byte $-substitutions: $$, $&, $`, $', $1..$12, unmatched capture, unknown $x
            out.push("a1b2c".replace(/([a-z])(\d)/g, "[$2-$1:$$:$&:$`:$':$9:$0:$x]"));
            out.push("abc".replace(/(a)(b)?(c)/, "$1|$2|$3|$01|$10"));
            out.push("ac".replace(/(a)(b)?(c)/, "$1|$2|$3|$01|$10"));
            // 12 captures testing two-digit $10-$12 vs single-digit fallback
            out.push("abcdefghijkl".replace(
                /(a)(b)(c)(d)(e)(f)(g)(h)(i)(j)(k)(l)/,
                "$12-$11-$10-$13-$01-$99"
            ));
            // Empty matches with global & Unicode surrogate pairs
            out.push("a😀b".replace(/(?:)/gu, "|"));
            out.push(
                Array.from("a😀b".replace(/(?:)/g, "|"), ch => ch.charCodeAt(0).toString(16))
                    .join(",")
            );
            // Sticky replace updates lastIndex properly
            const sy = /a+/y;
            sy.lastIndex = 2;
            out.push("xxaaayy".replace(sy, "Z") + "@" + sy.lastIndex);
            sy.lastIndex = 1;
            out.push("xxaaayy".replace(sy, "Z") + "@" + sy.lastIndex);
            // Mixed OneByte / TwoByte haystack & replacement
            out.push("foo bar".replace(/foo/g, "😀"));
            out.push("😀 foo 😀".replace(/foo/g, "bar"));
            out.push("😀 foo 😀".replace(/(foo)/g, "[$1:$&]"));
            // Named groups & functional replacement
            out.push("2026-12-28".replace(/(?<y>\d{4})-(?<m>\d{2})-(?<d>\d{2})/, "$<d>/$<m>/$<y>"));
            out.push("a1 b2".replace(/([a-z])(\d)/g, (m, a, d, idx, s) => `${a}${+d*10}@${idx}`));
            // Adversarial lastIndex.valueOf recompiling a non-global RegExp into global
            const adv = /a/;
            adv.lastIndex = { valueOf() { adv.compile("b", "g"); return 1; } };
            out.push("ababa".replace(adv, "X") + "@" + adv.lastIndex);
            return out.join("\n");
        })()
        "#,
    );
    let expected = [
        "hello world",
        "trim me",
        "[1-a:$:a1::b2c:$9:$0:$x][2-b:$:b2:a1:c:$9:$0:$x]c",
        "a|b|c|a|a0",
        "a||c|a|a0",
        "l-k-j-a3-a-i9",
        "|a|😀|b|",
        "7c,61,7c,d83d,7c,de00,7c,62,7c",
        "xxZyy@5",
        "xxaaayy@0",
        "😀 bar",
        "😀 bar 😀",
        "😀 [foo:foo] 😀",
        "28/12/2026",
        "a10@0 b20@3",
        "aXaba@2",
    ]
    .join("\n");
    assert_eq!(out, expected);
}

#[test]
fn regexp_split_match_search_exec_test_and_cached_shapes() {
    let out = eval_str(
        r#"
        (() => {
            const out = [];
            // split: pristine non-sticky, captures, undefined capture, limits, empty, unicode
            out.push(JSON.stringify("a,b,,c".split(/,/)));
            out.push(JSON.stringify("a,b,,c".split(/,/, 2)));
            out.push(JSON.stringify("a,b,,c".split(/,/, 0)));
            out.push(JSON.stringify("a,b,,c".split(/,/, -1)));
            out.push(JSON.stringify("a1b2c".split(/(\d)|(z)/)));
            out.push(JSON.stringify("".split(/a/)));
            out.push(JSON.stringify("".split(/(?:)/)));
            out.push(JSON.stringify("a😀b".split(/(?:)/u)));
            // match: global, non-global, no-match, empty matches
            out.push(JSON.stringify("a1 b22 c333".match(/\d+/g)));
            out.push(JSON.stringify("abc".match(/\d+/g)));
            out.push(JSON.stringify("ab".match(/(?:)/g)));
            const m = "hello 42 world".match(/(\d+)/);
            out.push(`${m[0]}|${m[1]}|${m.index}|${m.input}|${m.groups}`);
            // search preserves lastIndex including -0, NaN, and object without calling valueOf
            let called = false;
            const sr = /world/g;
            sr.lastIndex = -0;
            out.push(`${"hello world".search(sr)}|${Object.is(sr.lastIndex, -0)}`);
            sr.lastIndex = { valueOf() { called = true; return 0; } };
            out.push(`${"hello world".search(sr)}|${called}|${typeof sr.lastIndex}`);
            // exec with cached shape, named groups, and /d indices, plus inline string lengths (0,1,2,22,23)
            const lengths = [0, 1, 2, 22, 23].map(n => {
                const s = "x".repeat(n);
                const r = new RegExp(`^(${"x".repeat(n)})$`).exec(s);
                return `${r[0].length}:${r[1].length}:${r.index}:${r.input.length}:${r.groups}`;
            });
            out.push(lengths.join(","));
            const md = /(?<word>[a-z]+)-(\d+)/d.exec("pre foo-99 post");
            out.push(JSON.stringify({
                m: [md[0], md[1], md[2]],
                i: md.index,
                g: md.groups,
                idx: md.indices.slice(),
                ig: md.indices.groups,
            }));
            // test with global & sticky lastIndex
            const tg = /ab/g;
            out.push([tg.test("abab"), tg.lastIndex, tg.test("abab"), tg.lastIndex, tg.test("abab"), tg.lastIndex].join(","));
            // Backreferences & lookarounds
            out.push(JSON.stringify("aa ab bb ba".match(/([a-z])\1/g)));
            out.push(JSON.stringify("foo1 bar2 foo3".match(/(?<=foo)\d/g)));
            // Prototype override bypasses pristine fast path
            const custom = /a/;
            custom[Symbol.replace] = () => "OVERRIDDEN";
            out.push("aaa".replace(custom, "b"));
            return out.join("\n");
        })()
        "#,
    );
    let expected = [
        r#"["a","b","","c"]"#,
        r#"["a","b"]"#,
        r#"[]"#,
        r#"["a","b","","c"]"#,
        r#"["a","1",null,"b","2",null,"c"]"#,
        r#"[""]"#,
        r#"[]"#,
        r#"["a","😀","b"]"#,
        r#"["1","22","333"]"#,
        r#"null"#,
        r#"["","",""]"#,
        "42|42|6|hello 42 world|undefined",
        "6|true",
        "6|false|object",
        "0:0:0:0:undefined,1:1:0:1:undefined,2:2:0:2:undefined,22:22:0:22:undefined,23:23:0:23:undefined",
        r#"{"m":["foo-99","foo","99"],"i":4,"g":{"word":"foo"},"idx":[[4,10],[4,7],[8,10]],"ig":{"word":[4,7]}}"#,
        "true,2,true,4,false,0",
        r#"["aa","bb"]"#,
        r#"["1","3"]"#,
        "OVERRIDDEN",
    ]
    .join("\n");
    assert_eq!(out, expected);
}

#[test]
fn regexp_proto_watch_invalidation_and_onepass_word_bounds() {
    let out = eval_str(
        r#"
        (() => {
            const out = [];
            const emit = (v) => out.push(String(v));
            // 1. OnePassDfa captures & edge cases
            emit(JSON.stringify(/(\d*)(\D*)/.exec("123abc")));
            emit(JSON.stringify(/(\d*)(\D*)/.exec("")));
            emit(JSON.stringify(/(-[a-z])/i.exec("foo-Bar")));
            emit(JSON.stringify(/(^|\s)foo(\s|$)/.exec("foo")));
            emit(JSON.stringify(/(^|\s)foo(\s|$)/.exec("x foo")));
            emit(JSON.stringify(/((a)(b))?/.exec("ac")));
            emit(JSON.stringify(/(a*)?/.exec("")));
            emit(JSON.stringify(/a(($)|())/.exec("a")));
            emit(JSON.stringify(/a(($)|())/.exec("ab")));
            emit(JSON.stringify(/^(\d{4})-(\d{2})-(\d{2})$/.exec("2026-12-28")));

            // 2. WordBoundedLiteral (case-sensitive, ignoreCase, global)
            emit("a word aword wordb word!".replace(/\bword\b/g, "W"));
            emit("WORD myWORD my WORD!".replace(/\bword\b/gi, "W"));
            emit("a-b --- -".replace(/\b-\b/g, "+"));

            // 3. Batch match-array allocation: non-ASCII 1-char Latin-1, >22B heap, >16 captures
            var mLatin = /(é)(.{25})(x)/.exec("é" + "a".repeat(25) + "x");
            emit(mLatin[1] + ":" + mLatin[2].length + ":" + mLatin[3] + ":" + mLatin.index);
            var mMany = /(a)(b)(c)(d)(e)(f)(g)(h)(i)(j)(k)(l)(m)(n)(o)(p)(q)(r)/.exec("abcdefghijklmnopqr");
            emit(mMany.length + ":" + mMany[1] + ":" + mMany[18]);

            // 4. Long (>4096 B) direct literal replace with empty & non-empty replacement and $&
            var big = ("hello_world_".repeat(500));
            emit(big.replace(/hello_/g, "").length);
            emit(big.replace(/hello_/g, "[$&]").slice(0, 20));

            // 5. Prototype watch invalidation via SetField (exec)
            var origExec = RegExp.prototype.exec;
            var re = /abc/;
            RegExp.prototype.exec = function(s) { return { 0: "z", index: 0, length: 1 }; };
            emit("zzz".replace(re, "X"));
            emit(re.test("zzz"));
            RegExp.prototype.exec = origExec;
            emit("abc".replace(re, "X"));

            // 6. Prototype watch invalidation via Symbol.replace override
            var origRep = RegExp.prototype[Symbol.replace];
            RegExp.prototype[Symbol.replace] = function() { return "CUSTOM_SYM_REPLACE"; };
            emit("abc".replace(/abc/, "X"));
            RegExp.prototype[Symbol.replace] = origRep;

            // 7. Prototype watch invalidation via Object.defineProperty on flag getter
            // Returning `false` for `global` on `/a/g` must make replace replace only once.
            var origDesc = Object.getOwnPropertyDescriptor(RegExp.prototype, "global");
            var getterCalled = 0;
            Object.defineProperty(RegExp.prototype, "global", {
                get: function() { getterCalled++; return false; },
                configurable: true
            });
            emit("aaa".replace(/a/g, "b") + ":" + (getterCalled > 0));
            Object.defineProperty(RegExp.prototype, "global", origDesc);
            // 8. SWAR cross-lane borrow regression (Test262 15.5.4.14_A1_T17 + ASCII-i + UTF-16)
            Number.prototype.split = String.prototype.split;
            emit(JSON.stringify((6776767677.006771122677555).split(/\u0037\u0037/g)));
            emit(JSON.stringify("676767676767677.".split(/77/g)));
            emit(JSON.stringify("bababababababaa.".split(/aa/gi)));
            emit(JSON.stringify("\u0106\u0107\u0106\u0107\u0106\u0107\u0107\u0106\u0107\u0107.".split(/\u0107\u0107/g)));
            delete Number.prototype.split;
            return out.join("\n");
        })()
        "#,
    );
    let expected = [
        r#"["123abc","123","abc"]"#,
        r#"["","",""]"#,
        r#"["-B","-B"]"#,
        r#"["foo","",""]"#,
        r#"[" foo"," ",""]"#,
        r#"["",null,null,null]"#,
        r#"["",null]"#,
        r#"["a","","",null]"#,
        r#"["a","",null,""]"#,
        r#"["2026-12-28","2026","12","28"]"#,
        "a W aword wordb W!",
        "W myWORD my W!",
        "a+b --- -",
        "é:25:x:0",
        "19:a:r",
        "3000",
        "[hello_]world_[hello",
        "Xzz",
        "true",
        "X",
        "CUSTOM_SYM_REPLACE",
        "baa:true",
        r#"["6","67676",".006","1"]"#,
        r#"["6767676767676","."]"#,
        r#"["babababababab","."]"#,
        r#"["ĆćĆćĆ","Ć","."]"#,
    ]
    .join("\n");
    assert_eq!(out, expected);
}

#[test]
fn regexp_symbol_split_reentrant_limit_and_splitter_isolation() {
    let out = eval_str(
        r#"
        (() => {
            const out = [];
            const emit = (v) => out.push(String(v));

            // 1. Overriding RegExp.prototype.exec inside limit.valueOf() must be observed.
            {
                const original = RegExp.prototype.exec;
                let calls = 0, result;
                try {
                    result = "a,b".split(/,/, {
                        valueOf() {
                            ++calls;
                            RegExp.prototype.exec = function () { throw 42; };
                            return 3;
                        }
                    });
                } catch (e) { result = e; }
                finally { RegExp.prototype.exec = original; }
                emit(`T1:${calls}:${result}`);
            }

            // 2. Recompiling the original RegExp inside limit.valueOf() must NOT change the
            //    independent splitter constructed before ToUint32(limit).
            {
                const r = /,/;
                let calls = 0;
                const res = "a,b;c".split(r, {
                    valueOf() {
                        ++calls;
                        r.compile(";");
                        return 3;
                    }
                });
                emit(`T2:${calls}:${JSON.stringify(res)}:${r.source}`);
            }

            // 3. Custom exec installed during limit.valueOf() must see `this !== r`
            //    and must leave `r.lastIndex` untouched.
            {
                const original = RegExp.prototype.exec;
                const r = /,/g;
                r.lastIndex = 7;
                let execCalls = 0, sawOriginal = false;
                try {
                    const res = "a,b".split(r, {
                        valueOf() {
                            RegExp.prototype.exec = function (s) {
                                ++execCalls;
                                if (this === r) sawOriginal = true;
                                return original.call(this, s);
                            };
                            return 3;
                        }
                    });
                    emit(`T3:${JSON.stringify(res)}:${execCalls}:${sawOriginal}:${r.lastIndex}`);
                } finally { RegExp.prototype.exec = original; }
            }

            // 4. Empty string must still invoke custom exec on the independent splitter.
            {
                const original = RegExp.prototype.exec;
                const r = /,/;
                let called = 0, sawOriginal = false;
                try {
                    const res = "".split(r, {
                        valueOf() {
                            RegExp.prototype.exec = function () {
                                ++called;
                                if (this === r) sawOriginal = true;
                                return null;
                            };
                            return 3;
                        }
                    });
                    emit(`T4:${JSON.stringify(res)}:${called}:${sawOriginal}`);
                } finally { RegExp.prototype.exec = original; }
            }

            // 5. Direct RegExp.prototype[Symbol.split] call, @@toPrimitive, limit=0,
            //    throwing conversion, single coercion, and primitive numeric fast paths.
            {
                const r = /,/;
                let calls = 0;
                const res = RegExp.prototype[Symbol.split].call(r, "a,b;c", {
                    [Symbol.toPrimitive]() {
                        ++calls;
                        r.compile(";");
                        return 2;
                    }
                });
                emit(`T5a:${calls}:${JSON.stringify(res)}`);

                const r0 = /,/;
                let calls0 = 0;
                const res0 = RegExp.prototype[Symbol.split].call(r0, "a,b", {
                    valueOf() {
                        ++calls0;
                        r0.compile(";");
                        return 0;
                    }
                });
                emit(`T5b:${calls0}:${JSON.stringify(res0)}`);

                let threw = "";
                try {
                    "a,b".split(/,/, { valueOf() { throw "LIMIT_ERR"; } });
                } catch (e) { threw = String(e); }
                emit(`T5c:${threw}`);

                // Primitive fast paths: undefined, int32, float, NaN, bool, null, string.
                emit(`T5d:${JSON.stringify("a,b,c".split(/,/, undefined))}`);
                emit(`T5e:${JSON.stringify("a,b,c".split(/,/, 2.9))}`);
                emit(`T5f:${JSON.stringify("a,b,c".split(/,/, NaN))}`);
                emit(`T5g:${JSON.stringify("a,b,c".split(/,/, true))}`);
                emit(`T5h:${JSON.stringify("a,b,c".split(/,/, null))}`);
                emit(`T5i:${JSON.stringify("a,b,c".split(/,/, "2"))}`);
            }

            return out.join("\n");
        })()
        "#,
    );
    let expected = [
        "T1:1:42",
        r#"T2:1:["a","b;c"]:;"#,
        r#"T3:["a","b"]:3:false:7"#,
        r#"T4:[""]:1:false"#,
        r#"T5a:1:["a","b;c"]"#,
        r#"T5b:1:[]"#,
        "T5c:LIMIT_ERR",
        r#"T5d:["a","b","c"]"#,
        r#"T5e:["a","b"]"#,
        r#"T5f:[]"#,
        r#"T5g:["a"]"#,
        r#"T5h:[]"#,
        r#"T5i:["a","b"]"#,
    ]
    .join("\n");
    assert_eq!(out, expected);
}

#[test]
fn regexp_fast_paths_poll_interrupts_on_long_scans_and_many_short_matches() {
    use quickjs_oxide::engine::api::core::{RuntimeError, Scope};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let run_case = |script: &str| -> (Result<Value, RuntimeError>, usize) {
        let runtime = Runtime::new_with_host_services(SystemHost::default());
        let handle = runtime.interrupt_handle();
        let context = runtime.new_context().expect("create context");
        let global = context.global_object().expect("global");
        let callback_hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&callback_hits);
        context
            .define_function(&global, "arm", 0, move |_scope: &mut Scope<'_>| {
                handle.interrupt();
                Ok(Value::Undefined)
            })
            .expect("define arm");
        context
            .define_function(&global, "hit", 0, move |_scope: &mut Scope<'_>| {
                hits_clone.fetch_add(1, Ordering::Relaxed);
                Ok(Value::Undefined)
            })
            .expect("define hit");
        let res = context.eval(script);
        runtime.interrupt_handle().clear();
        (res, callback_hits.load(Ordering::Relaxed))
    };

    // Control: arming inside `toString()` on a tiny input (< 4096 bytes, < 64 matches)
    // does NOT interrupt on return to the top-level script, proving that the cases below
    // are genuinely interrupted INSIDE the RegExp fast paths themselves.
    let (ctrl, _) = run_case(
        r#"
        const s = { toString() { arm(); return "short"; } };
        RegExp.prototype[Symbol.match].call(/zzz/g, s)
        "#,
    );
    assert_eq!(ctrl.expect("control should complete"), Value::Null);

    // Every newly added long-scan and many-short-match path must observe the interrupt.
    let interrupt_cases = [
        // 1. Long non-matching scans (> 4096 code units)
        (
            "match_pristine_long_latin1",
            r#"const big = "a".repeat(20000); RegExp.prototype[Symbol.match].call(/zzz/g, { toString() { arm(); return big; } })"#,
        ),
        (
            "match_pristine_long_utf16",
            r#"const big = "😀".repeat(6000); RegExp.prototype[Symbol.match].call(/zzz/g, { toString() { arm(); return big; } })"#,
        ),
        (
            "split_pristine_long_latin1_nocap",
            r#"const big = "a".repeat(20000); RegExp.prototype[Symbol.split].call(/zzz/, { toString() { arm(); return big; } })"#,
        ),
        (
            "split_pristine_long_latin1_cap",
            r#"const big = "a".repeat(20000); RegExp.prototype[Symbol.split].call(/(zzz)/, { toString() { arm(); return big; } })"#,
        ),
        (
            "split_pristine_long_utf16_nocap",
            r#"const big = "😀".repeat(6000); RegExp.prototype[Symbol.split].call(/zzz/, { toString() { arm(); return big; } })"#,
        ),
        (
            "replace_literal_long_latin1",
            r#"const big = "a".repeat(20000); RegExp.prototype[Symbol.replace].call(/zzz/g, { toString() { arm(); return big; } }, "x")"#,
        ),
        (
            "replace_general_long_latin1",
            r#"const big = "a".repeat(20000); RegExp.prototype[Symbol.replace].call(/z+|q+/g, { toString() { arm(); return big; } }, "x")"#,
        ),
        (
            "replace_captures_long_latin1",
            r#"const big = "a".repeat(20000); RegExp.prototype[Symbol.replace].call(/(zzz)/g, { toString() { arm(); return big; } }, "[$1]")"#,
        ),
        (
            "replace_long_utf16",
            r#"const big = "😀".repeat(6000); RegExp.prototype[Symbol.replace].call(/zzz/g, { toString() { arm(); return big; } }, "x")"#,
        ),
        (
            "replace_functional_long_latin1",
            r#"const big = "a".repeat(20000); RegExp.prototype[Symbol.replace].call(/zzz/g, { toString() { arm(); return big; } }, () => { hit(); return "x"; })"#,
        ),
        (
            "replace_functional_long_utf16",
            r#"const big = "😀".repeat(6000); RegExp.prototype[Symbol.replace].call(/zzz/g, { toString() { arm(); return big; } }, () => { hit(); return "x"; })"#,
        ),
        (
            "run_captures_long_latin1_via_sticky_split",
            r#"const big = "a".repeat(20000); RegExp.prototype[Symbol.split].call(/a+z/y, { toString() { arm(); return big; } })"#,
        ),
        (
            "sticky_split_outer_loop_many_misses",
            r#"const big = "a".repeat(20000); RegExp.prototype[Symbol.split].call(/z+/y, { toString() { arm(); return big; } })"#,
        ),
        // 2. Many short matches (outer loop polling, <= 4096 per step or tiny match spans)
        (
            "match_pristine_many_short_latin1",
            r#"const big = "a".repeat(2000); RegExp.prototype[Symbol.match].call(/a/g, { toString() { arm(); return big; } })"#,
        ),
        (
            "match_pristine_many_short_utf16",
            r#"const big = "😀".repeat(500); RegExp.prototype[Symbol.match].call(/😀/g, { toString() { arm(); return big; } })"#,
        ),
        (
            "split_pristine_many_short_latin1",
            r#"const big = "a".repeat(2000); RegExp.prototype[Symbol.split].call(/a/, { toString() { arm(); return big; } })"#,
        ),
        (
            "split_pristine_many_empty_latin1",
            r#"const big = "a".repeat(2000); RegExp.prototype[Symbol.split].call(/(?:)/, { toString() { arm(); return big; } })"#,
        ),
        (
            "split_pristine_many_short_utf16",
            r#"const big = "😀".repeat(500); RegExp.prototype[Symbol.split].call(/😀/, { toString() { arm(); return big; } })"#,
        ),
        (
            "replace_literal_many_short_latin1",
            r#"const big = "a".repeat(2000); RegExp.prototype[Symbol.replace].call(/a/g, { toString() { arm(); return big; } }, "b")"#,
        ),
        (
            "replace_general_many_short_latin1",
            r#"const big = "a".repeat(2000); RegExp.prototype[Symbol.replace].call(/[ab]/g, { toString() { arm(); return big; } }, "b")"#,
        ),
        (
            "replace_captures_many_short_latin1",
            r#"const big = "a".repeat(2000); RegExp.prototype[Symbol.replace].call(/(a)/g, { toString() { arm(); return big; } }, "[$1]")"#,
        ),
        (
            "replace_many_short_utf16",
            r#"const big = "😀".repeat(500); RegExp.prototype[Symbol.replace].call(/😀/g, { toString() { arm(); return big; } }, "x")"#,
        ),
        (
            "replace_functional_many_short_latin1",
            r#"const big = "a".repeat(2000); RegExp.prototype[Symbol.replace].call(/a/g, { toString() { arm(); return big; } }, () => { hit(); return "b"; })"#,
        ),
        (
            "replace_functional_many_short_utf16",
            r#"const big = "😀".repeat(500); RegExp.prototype[Symbol.replace].call(/😀/g, { toString() { arm(); return big; } }, () => { hit(); return "b"; })"#,
        ),
    ];

    for (name, script) in interrupt_cases {
        let (res, hits) = run_case(script);
        assert!(
            matches!(res, Err(RuntimeError::Interrupted)),
            "expected RuntimeError::Interrupted for {name}, got {res:?} (callback hits={hits})"
        );
        assert_eq!(
            hits, 0,
            "functional replace callback should not run after interrupt in {name}"
        );
    }
}

#[test]
fn regexp_flags_getter_inplace_redefinition_side_effects_and_dictionary_mode() {
    use quickjs_oxide::engine::api::core::RuntimeConfig;

    let script = r#"
    (() => {
        const out = [];
        const proto = RegExp.prototype;
        const origFlags = Object.getOwnPropertyDescriptor(proto, "flags");

        function checkThrow42(name, fn) {
            let calls = 0, res;
            try {
                Object.defineProperty(proto, "flags", {
                    configurable: true,
                    enumerable: false,
                    get() { ++calls; throw 42; }
                });
                res = fn();
            } catch (e) {
                res = e;
            } finally {
                Object.defineProperty(proto, "flags", origFlags);
            }
            out.push(`${name}:${calls}:${JSON.stringify(res)}`);
        }

        checkThrow42("split_lim", () => "a,b".split(/,/, 3));
        checkThrow42("split_nolim", () => "a,b".split(/,/));
        checkThrow42("sym_split", () => RegExp.prototype[Symbol.split].call(/,/, "a,b", 3));
        checkThrow42("match_nonglob", () => "a,b".match(/,/));
        checkThrow42("sym_match_nonglob", () => RegExp.prototype[Symbol.match].call(/,/, "a,b"));
        checkThrow42("match_glob", () => "a,b".match(/,/g));
        checkThrow42("sym_match_glob", () => RegExp.prototype[Symbol.match].call(/,/g, "a,b"));
        checkThrow42("replace_nonglob", () => "a,b".replace(/,/, ";"));
        checkThrow42("replace_glob", () => "a,b".replace(/,/g, ";"));
        checkThrow42("sym_replace", () => RegExp.prototype[Symbol.replace].call(/,/, "a,b", ";"));
        checkThrow42("matchAll", () => Array.from("a,b".matchAll(/,/g)).length);
        // search MUST NOT read flags
        checkThrow42("search", () => "a,b".search(/,/));
        checkThrow42("sym_search", () => RegExp.prototype[Symbol.search].call(/,/, "a,b"));

        // Side-effecting flags + limit order & count, returning different flags
        {
            const log = [];
            let res;
            try {
                Object.defineProperty(proto, "flags", {
                    configurable: true,
                    enumerable: false,
                    get() { log.push("flags"); return "i"; }
                });
                res = "aXbXc".split(/x/, { valueOf() { log.push("limit"); return 2; } });
            } finally {
                Object.defineProperty(proto, "flags", origFlags);
            }
            out.push(`order_i:${JSON.stringify(log)}:${JSON.stringify(res)}`);
        }
        {
            const log = [];
            let res;
            try {
                Object.defineProperty(proto, "flags", {
                    configurable: true,
                    enumerable: false,
                    get() { log.push("flags"); return "i"; }
                });
                res = "aXbXc".split(/x/, 2);
            } finally {
                Object.defineProperty(proto, "flags", origFlags);
            }
            out.push(`int_lim_i:${JSON.stringify(log)}:${JSON.stringify(res)}`);
        }
        {
            const log = [];
            let res;
            try {
                Object.defineProperty(proto, "flags", {
                    configurable: true,
                    enumerable: false,
                    get() { log.push("flags"); return "u"; }
                });
                res = "\uD83D\uDE00".split(/(?:)/);
            } finally {
                Object.defineProperty(proto, "flags", origFlags);
            }
            out.push(`split_u:${JSON.stringify(log)}:${res.length}`);
        }
        {
            const log = [];
            let res;
            try {
                Object.defineProperty(proto, "flags", {
                    configurable: true,
                    enumerable: false,
                    get() { log.push("flags"); return "g"; }
                });
                res = "a,b,c".match(/z/);
            } finally {
                Object.defineProperty(proto, "flags", origFlags);
            }
            out.push(`match_g:${JSON.stringify(log)}:${JSON.stringify(res)}`);
        }
        {
            const log = [];
            let res;
            try {
                Object.defineProperty(proto, "flags", {
                    configurable: true,
                    enumerable: false,
                    get() { log.push("flags"); return ""; }
                });
                res = "a,b,c".match(/,/g);
            } finally {
                Object.defineProperty(proto, "flags", origFlags);
            }
            out.push(`match_empty:${JSON.stringify(log)}:${JSON.stringify(res)}`);
        }

        // Self-restoring flags getter: restores original descriptor inside get()
        // and returns "i" — split must still use the read "i" flag!
        for (const [label, fn] of [
            ["restore_i_lim", () => "aXbXc".split(/x/, 2)],
            ["restore_i_nolim", () => "aXbXc".split(/x/)],
            ["restore_i_sym", () => RegExp.prototype[Symbol.split].call(/x/, "aXbXc", 2)],
            ["restore_i_named", () => "aXbXc".split(/(?<c>x)/, 3)],
        ]) {
            let calls = 0;
            let res;
            try {
                Object.defineProperty(proto, "flags", {
                    configurable: true,
                    enumerable: false,
                    get() {
                        ++calls;
                        Object.defineProperty(proto, "flags", origFlags);
                        return "i";
                    }
                });
                res = fn();
            } finally {
                Object.defineProperty(proto, "flags", origFlags);
            }
            out.push(`${label}:${calls}:${JSON.stringify(res)}`);
        }

        // Dictionary-mode / data-property / deleted-symbol mutations must not hijack slots
        {
            const origSplit = Object.getOwnPropertyDescriptor(proto, Symbol.split);
            let res;
            try {
                delete proto[Symbol.split];
                proto.dummyProp = () => "HIJACKED_FROM_DUMMY";
                res = "a,b".split(/,/);
            } finally {
                delete proto.dummyProp;
                Object.defineProperty(proto, Symbol.split, origSplit);
            }
            out.push(`del_split_dummy:${JSON.stringify(res)}`);
        }
        {
            let res;
            try {
                Object.defineProperty(proto, "flags", {
                    configurable: true,
                    enumerable: false,
                    writable: true,
                    value: "i"
                });
                res = "aXbXc".split(/x/, 2);
            } finally {
                Object.defineProperty(proto, "flags", origFlags);
            }
            out.push(`data_flags_i:${JSON.stringify(res)}`);
        }
        {
            const origReplace = Object.getOwnPropertyDescriptor(proto, Symbol.replace);
            let calls = 0, res;
            try {
                Object.defineProperty(proto, Symbol.replace, {
                    configurable: true,
                    get() { ++calls; throw 99; }
                });
                proto.dummyProp2 = () => "HIJACKED_REPLACE";
                res = "a,b".replace(/,/, ";");
            } catch (e) {
                res = e;
            } finally {
                delete proto.dummyProp2;
                Object.defineProperty(proto, Symbol.replace, origReplace);
            }
            out.push(`accessor_replace:${calls}:${JSON.stringify(res)}`);
        }

        return out.join("\n");
    })()
    "#;

    let expected = [
        "split_lim:1:42",
        "split_nolim:1:42",
        "sym_split:1:42",
        "match_nonglob:1:42",
        "sym_match_nonglob:1:42",
        "match_glob:1:42",
        "sym_match_glob:1:42",
        "replace_nonglob:1:42",
        "replace_glob:1:42",
        "sym_replace:1:42",
        "matchAll:1:42",
        "search:0:1",
        "sym_search:0:1",
        r#"order_i:["flags","limit"]:["a","b"]"#,
        r#"int_lim_i:["flags"]:["a","b"]"#,
        r#"split_u:["flags"]:1"#,
        r#"match_g:["flags"]:null"#,
        r#"match_empty:["flags"]:[","]"#,
        r#"restore_i_lim:1:["a","b"]"#,
        r#"restore_i_nolim:1:["a","b","c"]"#,
        r#"restore_i_sym:1:["a","b"]"#,
        r#"restore_i_named:1:["a","X","b"]"#,
        r#"del_split_dummy:["a,b"]"#,
        r#"data_flags_i:["a","b"]"#,
        "accessor_replace:1:99",
    ]
    .join("\n");

    let configs = [
        ("default", RuntimeConfig::default()),
        ("low_memory", RuntimeConfig::low_memory()),
        (
            "low_memory_eager",
            RuntimeConfig::low_memory().with_lazy_builtins(false),
        ),
    ];
    for (name, config) in configs {
        let runtime = Runtime::try_with_config(config).expect("create runtime");
        let context = runtime.new_context().expect("create context");
        let got = match context.eval(script) {
            Ok(Value::String(s)) => s.to_utf8_lossy(),
            Ok(other) => panic!("{name}: expected string, got {other:?}"),
            Err(err) => panic!("{name}: script failed: {err}"),
        };
        assert_eq!(got, expected, "mismatch under config={name}");
    }
}

#[test]
fn regexp_replaced_protocol_and_accessors_never_collide_after_gc() {
    // Under gc-stress every allocation triggers GC; in normal mode 30_000
    // closure allocations cross the GC threshold (historically colliding at
    // iter 3943..24341 before fixed roots were added).
    #[cfg(feature = "gc-stress")]
    let iters = 200usize;
    #[cfg(not(feature = "gc-stress"))]
    let iters = 30_000usize;

    let cases = [
        (
            "Symbol.replace",
            r#"
            RegExp.prototype[Symbol.replace] = null;
            for (let i = 0; i < ITERS; i++) {
                let hit = 0;
                RegExp.prototype[Symbol.replace] = function() { hit++; return "CUSTOM"; };
                const res = "a,b".replace(/,/, ";");
                if (hit !== 1 || res !== "CUSTOM") throw new Error("replace collision at " + i);
            }
            "ok"
            "#,
        ),
        (
            "Symbol.split",
            r#"
            RegExp.prototype[Symbol.split] = null;
            for (let i = 0; i < ITERS; i++) {
                let hit = 0;
                RegExp.prototype[Symbol.split] = function() { hit++; return "CUSTOM"; };
                const res = "a,b".split(/,/);
                if (hit !== 1 || res !== "CUSTOM") throw new Error("split collision at " + i);
            }
            "ok"
            "#,
        ),
        (
            "Symbol.match",
            r#"
            RegExp.prototype[Symbol.match] = null;
            for (let i = 0; i < ITERS; i++) {
                let hit = 0;
                RegExp.prototype[Symbol.match] = function() { hit++; return "CUSTOM"; };
                const res = "a,b".match(/,/);
                if (hit !== 1 || res !== "CUSTOM") throw new Error("match collision at " + i);
            }
            "ok"
            "#,
        ),
        (
            "Symbol.search",
            r#"
            RegExp.prototype[Symbol.search] = null;
            for (let i = 0; i < ITERS; i++) {
                let hit = 0;
                RegExp.prototype[Symbol.search] = function() { hit++; return "CUSTOM"; };
                const res = "a,b".search(/,/);
                if (hit !== 1 || res !== "CUSTOM") throw new Error("search collision at " + i);
            }
            "ok"
            "#,
        ),
        (
            "exec",
            r#"
            RegExp.prototype.exec = null;
            for (let i = 0; i < ITERS; i++) {
                let hit = 0;
                RegExp.prototype.exec = function() { hit++; return null; };
                const res = /a/.test("a");
                if (hit !== 1 || res !== false) throw new Error("exec collision at " + i);
            }
            "ok"
            "#,
        ),
        (
            "flags",
            r#"
            const proto = RegExp.prototype;
            Object.defineProperty(proto, "flags", { configurable: true, enumerable: false, get: undefined });
            const desc = { configurable: true, enumerable: false, get: undefined };
            for (let i = 0; i < ITERS; i++) {
                let hit = 0;
                desc.get = function() { hit++; return "i"; };
                Object.defineProperty(proto, "flags", desc);
                const res = "aXb".split(/x/, 2);
                if (hit !== 1 || res.length !== 2 || res[0] !== "a" || res[1] !== "b") {
                    throw new Error("flags collision at " + i);
                }
            }
            "ok"
            "#,
        ),
        (
            "global",
            r#"
            const proto = RegExp.prototype;
            Object.defineProperty(proto, "global", { configurable: true, enumerable: false, get: undefined });
            const desc = { configurable: true, enumerable: false, get: undefined };
            for (let i = 0; i < ITERS; i++) {
                let hit = 0;
                desc.get = function() { hit++; return false; };
                Object.defineProperty(proto, "global", desc);
                const res = /a/g.flags;
                if (hit !== 1 || res !== "") throw new Error("global collision at " + i);
            }
            "ok"
            "#,
        ),
    ];

    for (name, template) in cases {
        let script = template.replace("ITERS", &iters.to_string());
        assert_eq!(eval_str(&script), "ok", "failed for {name}");
    }
}
