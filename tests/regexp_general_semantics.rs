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
