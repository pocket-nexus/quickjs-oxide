use super::*;

#[test]
fn async_class_method_contextual_boundaries_match_quickjs() {
    for source in [
        "class C { async method(){ return await 1; } }",
        "class C { static async ['computed'](){ return await 1; } }",
        "class C { async *generator(){ yield 1; } }",
        "class C { static async *['computed'](){ yield 1; } }",
        "class C { async/*\u{2028}*/*generator(){ yield 1; } }",
        "class C { async/*\u{2029}*/*generator(){ yield 1; } }",
        "class C { async await(){ return 1; } static async constructor(){ return 2; } }",
        "class C { async/*\u{2028}*/method(){ return 1; } }",
        "class C { async/*\u{2029}*/method(){ return 1; } }",
        "class C { async(){} static async(){} }",
        "class C { async #private(){} }",
        "class C { static async #private(){} }",
        "class C { async *#private(){ yield 1; } }",
        "class C { static async *#private(){ yield 1; } }",
        "class C { async\nmethod(){} }",
        "class C { async/*\n*/method(){} }",
        "class C { async\u{2028}method(){} }",
        "class C { async\u{2029}method(){} }",
    ] {
        compile_script_for_test(source)
            .unwrap_or_else(|error| panic!("async class source rejected {source:?}: {error}"));
    }

    for source in [
        "class C { async constructor(){} }",
        "class C { static async prototype(){} }",
        "class C { async get method(){} }",
        "class C { async method(value = await 1){} }",
        r"class C { async method(\u0061wait){} }",
        r"class C { \u0061sync method(){} }",
        r"class C { \u0061sync *method(){} }",
        "class C { async *constructor(){} }",
        "class C { static async *prototype(){} }",
        "class C { async *method(value = await 1){} }",
        "class C { async *method(value = yield 1){} }",
        "class C { async; }",
    ] {
        assert_eq!(
            compile_script_for_test(source).unwrap_err().kind(),
            ErrorKind::Syntax,
            "{source:?}"
        );
    }
    for source in [
        "class C { async *constructor(value = await 1) { yield* source; } }",
        "class C { static async *prototype(value = yield 1) { super(); } }",
    ] {
        let error = compile_script_for_test(source).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Syntax, "{source:?}");
        assert_eq!(error.message(), "invalid method name", "{source:?}");
    }
}

#[test]
fn async_object_method_contextual_boundaries_match_quickjs() {
    for source in [
        "({ async method(){ return await 1; } });",
        "({ async ['computed'](value = (nested = (await) => await) => nested){ return await value; } });",
        "({ async await(){ return 1; }, async yield(){ return 2; } });",
        "({ async/*\u{2028}*/method(){ return 1; } });",
        "({ async/*\u{2029}*/method(){ return 1; } });",
        "({ async(){} });",
        "({ async\n: 1 });",
        "({ async *generator(){ yield 1; } });",
        "({ async *['computed'](){ yield 1; } });",
    ] {
        compile_script_for_test(source).unwrap_or_else(|error| {
            panic!("async object method source rejected {source:?}: {error}")
        });
    }

    for source in [
        "({ async method(value = await 1){} });",
        r"({ async method(\u0061wait){} });",
        "({ async method(value, value){} });",
        r"({ \u0061sync method(){} });",
        "({ async\nmethod(){} });",
        "({ async/*\n*/method(){} });",
        "({ async\u{2028}method(){} });",
        "({ async\u{2029}method(){} });",
        "({ async get method(){} });",
    ] {
        assert_eq!(
            compile_script_for_test(source).unwrap_err().kind(),
            ErrorKind::Syntax,
            "{source:?}"
        );
    }
}

#[test]
fn async_arrow_lexical_context_matches_quickjs_token_timing() {
    for source in [
        "const arrow = async value => await value;",
        "const arrow = async await => 42;",
        "'use strict'; const arrow = async await => 42;",
        r"const arrow = async \u0061wait => 42;",
        "const arrow = async yield => 42;",
        "const arrow = async () => { function nested(){ var await=1; return await; } return await 42; }; var await=1;",
        "function* outer(){ return async (value) => await value; }",
        "function* outer(){ return async () => yield; }",
        "function* outer(){ return async (value = (yield) => yield) => value; }",
        "function* outer(){ return async (value = (nested = (yield) => yield) => nested) => value; }",
        "async function outer(){ return (value = (await) => await) => value; }",
        "async function outer(){ return async (value = (nested = (await) => await) => nested) => value; }",
        "class C { static { (value = (await) => await) => value; } }",
        "class C { static { async (value = (nested = (await) => await) => nested) => value; } }",
        "function* outer(){ return (value = (nested = async yield => 1) => nested) => value; }",
        "async function outer(){ return (value = (nested = async await => 1) => nested) => value; }",
        "class C { static { (value = (nested = async await => 1) => nested) => value; } }",
        "async\nvalue => value",
    ] {
        compile_script_for_test(source)
            .unwrap_or_else(|error| panic!("async arrow source rejected {source:?}: {error}"));
    }

    let newline_tree = Parser::parse(
        "async\nvalue => value",
        JsString::from_static("<async-arrow-newline-test>"),
    )
    .unwrap();
    let newline_arrow = newline_tree
        .functions
        .iter()
        .flatten()
        .find(|function| function.kind == FunctionKind::Arrow)
        .expect("newline-separated ordinary arrow");
    assert_eq!(newline_arrow.execution_kind, ExecutionKind::Normal);
    assert_eq!(newline_arrow.source.span.start.byte_offset, "async\n".len());

    for (source, message) in [
        (
            "const arrow = async (await) => 42;",
            "missing formal parameter",
        ),
        (
            "const arrow = async (value = await 1) => value;",
            "await in default expression",
        ),
        (
            r"const arrow = async (\u0061wait) => 42;",
            "'await' is a reserved identifier",
        ),
        (
            "function* outer(){ return async (yield) => 42; }",
            "missing formal parameter",
        ),
        (
            "function* outer(){ return async yield => 0; }",
            "expecting ';'",
        ),
        (
            "function* outer(){ return (value = async yield => 1) => value; }",
            "expecting ','",
        ),
        (
            "function outer(){ 'use strict'; return async yield => 0; }",
            "expecting ';'",
        ),
        (
            "async function outer(){ return async await => 42; }",
            "expecting ';'",
        ),
        (
            "async function outer(){ return (value = async await => 1) => value; }",
            "expecting ','",
        ),
        (
            "class C { static { (value = async await => 1) => value; } }",
            "expecting ','",
        ),
    ] {
        let error = compile_script_for_test(source).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Syntax, "{source:?}");
        assert_eq!(error.message(), message, "{source:?}");
    }
}

#[test]
fn async_function_lexical_context_and_async_generator_frontiers_match_quickjs() {
    for source in [
        "async function await(){}",
        "async function outer(){ function inner(){ var await=1; return await; } return await inner(); }",
        "async\nfunction ordinary(){}",
        "(async function(){ return await -1; })",
        "(async function(){ return (await 2) ** 3; })",
    ] {
        compile_script_for_test(source)
            .unwrap_or_else(|error| panic!("async source rejected {source:?}: {error}"));
    }

    for (source, message) in [
        (
            "(async function await(){})",
            "'await' is a reserved identifier",
        ),
        (
            "async function f(value = await 1){}",
            "await in default expression",
        ),
        (
            "async function f(){ return await value ** 2; }",
            "unparenthesized unary expression can't appear on the left-hand side of '**'",
        ),
    ] {
        let error = compile_script_for_test(source).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Syntax, "{source:?}");
        assert_eq!(error.message(), message, "{source:?}");
    }

    for source in ["async function* generator(){}", "(async function*(){})"] {
        compile_script_for_test(source)
            .unwrap_or_else(|error| panic!("async-generator source rejected {source:?}: {error}"));
    }

    compile_script_for_test("async function* generator(){ yield* source; }")
        .expect("async-generator delegation should use the typed async iterator protocol");

    for source in [
        "async function* generator(){ for (let value of source) { yield value; } }",
        "async function* generator(){ for (let value of source) { return value; } }",
    ] {
        compile_script_for_test(source).unwrap_or_else(|error| {
            panic!("async-generator active iterator source rejected {source:?}: {error}")
        });
    }
}

#[test]
fn function_expression_await_name_preserves_quickjs_parent_token_asymmetry() {
    for source in [
        "async function outer(){ return function await(){}; }",
        "async function outer(){ return function* await(){}; }",
        "async function outer(){ return async function await(){}; }",
        "async function outer(value = function await(){}) { return value; }",
        "async function outer(){ 'use strict'; return async function await(){}; }",
        "async function await(){}",
    ] {
        compile_script_for_test(source)
            .unwrap_or_else(|error| panic!("contextual await name rejected {source:?}: {error}"));
    }

    for source in [
        "(async function await(){})",
        "async function outer(){ function await(){} }",
        "async function outer(){ function* await(){} }",
        "async function outer(){ async function await(){} }",
    ] {
        assert_eq!(
            compile_script_for_test(source).unwrap_err().kind(),
            ErrorKind::Syntax,
            "{source:?}"
        );
    }
}

#[test]
fn for_await_requires_the_contextual_keyword_and_an_of_head() {
    for source in [
        "for await (var value of values) {}",
        "function ordinary(){ for await (var value of values) {} }",
        "function* generator(){ for await (var value of values) {} }",
        r"async function escaped(){ for aw\u0061it (var value of values) {} }",
    ] {
        let error = compile_script_for_test(source)
            .expect_err("non-keyword/non-async for-await source unexpectedly compiled");
        assert_eq!(error.kind(), ErrorKind::Syntax, "{source:?}: {error}");
        assert_ne!(
            error.kind(),
            ErrorKind::Unsupported,
            "{source:?} retained the old unsupported frontier"
        );
    }

    for source in [
        "async function ordinary(values){ for await (var value of values) {} }",
        "async function* generator(values){ for await (var value of values) {} }",
    ] {
        compile_script_for_test(source)
            .unwrap_or_else(|error| panic!("valid async for-await source rejected: {error}"));
    }

    let for_in =
        compile_script_for_test("async function f(){ for await (var value in values) {} }")
            .expect_err("for-await-in unexpectedly compiled");
    assert_eq!(for_in.kind(), ErrorKind::Syntax);
    assert_eq!(
        for_in.message(),
        "'for await' loop should be used with 'of'"
    );

    for source in [
        "async function f(){ for await (var value = 1 of values) {} }",
        "async function f(){ for await (;;) {} }",
    ] {
        assert_eq!(
            compile_script_for_test(source).unwrap_err().kind(),
            ErrorKind::Syntax,
            "{source:?}"
        );
    }

    // QuickJS's ordinary for-of ambiguity guard is deliberately disabled for
    // for-await, where `async` is a valid assignment target.
    compile_script_for_test(
        "async function f(values){ var async; for await (async of values) {} }",
    )
    .expect("for-await should accept an `async` assignment target");
    for source in [
        "function f(values){ var async; for (async of values) {} }",
        "function f(values){ var async; for (async /* comment */ of values) {} }",
        "function f(values){ var async; for (async\n of values) {} }",
        "function f(values){ var async; for (async // comment\n of values) {} }",
    ] {
        assert_eq!(
            compile_script_for_test(source).unwrap_err().message(),
            "'for of' expression cannot start with 'async'",
            "{source:?}"
        );
    }
    for source in [
        "function f(values){ var async; for ((async) of values) {} }",
        r"function f(values){ var \u0061sync; for (\u0061sync of values) {} }",
        "function f(values){ var async={}; for (async.value of values) {} }",
        "function f(values,key){ var async={}; for (async[key] of values) {} }",
        "function f(values){ var async={of:0}; for (async.of of values) {} }",
        "function f(){ var async=0; for (async <!-- comment\n of [1]) {} }",
        "function f(){ var async=0; for (async\n --> comment\n of [2]) {} }",
    ] {
        compile_script_for_test(source).unwrap_or_else(|error| {
            panic!("valid async member target rejected {source:?}: {error}")
        });
    }
    for source in [
        "function f(values){ for (async() of values) {} }",
        "function f(values){ for (async?.value of values) {} }",
    ] {
        assert_eq!(
            compile_script_for_test(source).unwrap_err().kind(),
            ErrorKind::Syntax,
            "invalid async target unexpectedly compiled: {source:?}"
        );
    }
    assert_eq!(
        compile_script_for_test(r"for (async of\u0061 of [1]) {}")
            .unwrap_err()
            .message(),
        "'for of' expression cannot start with 'async'"
    );
}

#[test]
fn generator_lexical_context_matches_nested_function_and_arrow_boundaries() {
    for source in [
        "function* yield(){ yield 1; }",
        "function* await(){ yield 1; }",
        "(function* await(){ yield 1; })",
        "function* outer(){ function ordinary(){ var yield=1; return yield; } (()=>yield); yield 2; }",
        "function* outer(){ (function yield(){}); yield 1; }",
        "function* outer(){ (function* yield(){}); yield 1; }",
    ] {
        compile_script_for_test(source).unwrap_or_else(|error| {
            panic!("generator lexical context rejected {source:?}: {error}")
        });
    }

    for source in [
        "function* g(value = yield 1){}",
        "function* g(){ (yield)=>0; }",
        "function* g(){ void yield; }",
        "function* g(){ yield 3 + yield 4; }",
        "function* g(){ function yield(){} }",
        "function* g(){ 'use strict'; (function* yield(){}); }",
        "function* g(){ for ({ yield } in [{}]); }",
        "'use strict'; for ({ yield } in [{}]);",
    ] {
        assert_eq!(
            compile_script_for_test(source).unwrap_err().kind(),
            ErrorKind::Syntax,
            "{source:?}"
        );
    }

    let strict_declaration = compile_script_for_test("'use strict'; function* yield(){}")
        .expect_err("strict outer context must reserve a generator declaration named yield");
    assert_eq!(strict_declaration.kind(), ErrorKind::Syntax);
    assert_eq!(strict_declaration.message(), "function name expected");

    for source in ["(function* yield(){})", "(function* \\u0079ield(){})"] {
        let error = compile_script_for_test(source)
            .expect_err("named generator expression must reserve a yield self binding");
        assert_eq!(error.kind(), ErrorKind::Syntax, "{source}");
        assert_eq!(
            error.message(),
            "'yield' is a reserved identifier",
            "{source}"
        );
    }
}

#[test]
fn scoped_generator_declarations_do_not_receive_annex_b_duplicate_exceptions() {
    for source in [
        "{ function f(){} function* f(){} }",
        "{ function* f(){} function f(){} }",
        "{ function* f(){} function* f(){} }",
        "switch(0){case 0:function f(){} default:function* f(){}}",
        "switch(0){case 0:function* f(){} default:function f(){}}",
        "switch(0){case 0:function* f(){} default:function* f(){}}",
    ] {
        let error = compile_script_for_test(source)
            .expect_err("generator declaration duplicate must be an early error");
        assert_eq!(error.kind(), ErrorKind::Syntax, "{source}");
        assert_eq!(
            error.message(),
            "invalid redefinition of lexical identifier",
            "{source}"
        );
    }

    compile_script_for_test("{ function f(){} function f(){} }")
        .expect("sloppy ordinary block functions retain the Annex B exception");
    compile_script_for_test("switch(0){case 0:function f(){} default:function f(){}}")
        .expect("sloppy ordinary switch functions retain the Annex B exception");
}

#[test]
fn generator_yield_in_array_destructuring_unwinds_transient_iterators() {
    let source = r#"
        (function(){
            var log="";
            function make(name,first){
                var step=0;
                return {
                    [Symbol.iterator]:function(){log+="I"+name;return this},
                    next:function(){
                        log+="N"+name;
                        if(step++===0)return{value:first,done:false};
                        return{done:true}
                    },
                    return:function(){log+="R"+name;return{done:true}}
                }
            }

            function* binding(){
                var[a=yield 1]=make("b",undefined);
                return a
            }
            var b=binding(),b0=b.next(),b1=b.return(40);

            function* assignment(){
                var a;
                [a=yield 2]=make("a",undefined);
                return a
            }
            var a=assignment(),a0=a.next(),a1=a.return(41);

            function* nested(){
                var[[x=yield 3]]=make("o",make("n",undefined));
                return x
            }
            var n=nested(),n0=n.next(),n1=n.return(42);

            function* thrown(){
                var[x=yield 4]=make("t",undefined)
            }
            var t=thrown(),t0=t.next(),caught;
            try{t.throw("x")}catch(e){caught=e}

            function* normal(){
                var[x=yield 5]=make("c",undefined);
                return x
            }
            var c=normal(),c0=c.next(),c1=c.next(43);

            return [
                b0.value,b0.done,b1.value,b1.done,
                a0.value,a1.value,n0.value,n1.value,
                t0.value,caught,c0.value,c1.value,c1.done,log
            ].join("|")
        })()
    "#;
    assert_eq!(
        evaluate_in_context(source),
        Value::String(JsString::from_static(
            "1|false|40|true|2|41|3|42|4|x|5|43|true|\
             IbNbRbIaNaRaIoNoInNnRnRoItNtRtIcNcRc"
        )),
    );
}

#[test]
fn generator_destructuring_return_orders_iterator_finally_and_yield_star() {
    let source = r#"
        (function(){
            var log="";
            function source(name){
                var step=0;
                return {
                    [Symbol.iterator]:function(){log+="I"+name+"|";return this},
                    next:function(){
                        log+="N"+name+"|";
                        if(step++===0)return{value:undefined,done:false};
                        return{done:true}
                    },
                    return:function(){log+="R"+name+"|";return{done:true}}
                }
            }

            function* withFinally(){
                try{
                    var[x=yield 1]=source("outer")
                }finally{
                    log+="F|"
                }
            }
            var a=withFinally(),a0=a.next(),a1=a.return(40);

            var delegate={
                [Symbol.iterator]:function(){log+="Id|";return this},
                next:function(){log+="Nd|";return{value:2,done:false}},
                return:function(value){
                    log+="Rd:"+value+"|";
                    return{value:value,done:true}
                }
            };
            function* delegated(){
                var[x=yield* delegate]=source("host")
            }
            var b=delegated(),b0=b.next(),b1=b.return(41);

            return [
                a0.value,a1.value,a1.done,
                b0.value,b1.value,b1.done,log
            ].join("|")
        })()
    "#;
    assert_eq!(
        evaluate_in_context(source),
        Value::String(JsString::from_static(
            "1|40|true|2|41|true|Iouter|Nouter|Router|F|\
             Ihost|Nhost|Id|Nd|Rd:41|Rhost|"
        )),
    );
}

#[test]
fn generator_for_of_head_return_drops_outer_iterator_like_quickjs() {
    let source = r#"
        (function(){
            var log="",out=[],holder={};
            function make(name,values){
                var index=0;
                return {
                    [Symbol.iterator]:function(){log+="I"+name;return this},
                    next:function(){
                        log+="N"+name;
                        return index<values.length
                            ? {value:values[index++],done:false}
                            : {done:true}
                    },
                    return:function(){log+="R"+name;return{done:true}}
                }
            }
            function take(name,run){
                log="";
                out.push(name+":"+run()+":"+log)
            }

            take("binding",function(){
                function* g(){
                    for(var[x=yield 1]of make("o",[make("i",[undefined])])){}
                }
                var iterator=g(),first=iterator.next(),last=iterator.return(40);
                return[first.value,first.done,last.value,last.done].join(",")
            });
            take("assignment",function(){
                var x;
                function* g(){
                    for([x=yield 2]of make("o",[make("i",[undefined])])){}
                }
                var iterator=g(),first=iterator.next(),last=iterator.return(41);
                return[first.value,last.value,last.done].join(",")
            });
            take("computed-return",function(){
                function* g(){for(holder[yield 3]of make("o",[9])){}}
                var iterator=g(),first=iterator.next(),last=iterator.return(42);
                return[first.value,last.value,last.done].join(",")
            });
            take("computed-next",function(){
                function* g(){
                    for(holder[yield 4]of make("o",[9])){log+="B"+holder.k}
                }
                var iterator=g(),first=iterator.next(),last=iterator.next("k");
                return[first.value,last.value,last.done,holder.k].join(",")
            });
            take("nested",function(){
                function* g(){
                    for(var[[x=yield 5]]of
                        make("o",[make("m",[make("i",[undefined])])])){}
                }
                var iterator=g(),first=iterator.next(),last=iterator.return(43);
                return[first.value,last.value,last.done].join(",")
            });
            take("yield-star",function(){
                var delegate={
                    [Symbol.iterator]:function(){log+="Id";return this},
                    next:function(){log+="Nd";return{value:6,done:false}},
                    return:function(value){
                        log+="Rd"+value;
                        return{value:value,done:true}
                    }
                };
                function* g(){
                    for(var[x=yield* delegate]of
                        make("o",[make("i",[undefined])])){}
                }
                var iterator=g(),first=iterator.next(),last=iterator.return(44);
                return[first.value,last.value,last.done].join(",")
            });
            take("body",function(){
                function* g(){for(var x of make("o",[9]))yield 7}
                var iterator=g(),first=iterator.next(),last=iterator.return(45);
                return[first.value,last.value,last.done].join(",")
            });
            take("rhs",function(){
                function* g(){
                    for(var x of(log+="Q",yield 8,make("o",[9]))){}
                }
                var iterator=g(),first=iterator.next(),last=iterator.return(46);
                return[first.value,last.value,last.done].join(",")
            });
            take("for-in-assignment",function(){
                function* g(){for(holder[yield 9]in{a:1}){}}
                var iterator=g(),first=iterator.next(),last=iterator.return(47);
                return[first.value,last.value,last.done].join(",")
            });
            take("for-in-binding",function(){
                function* g(){for(var{[yield 10]:x}in{a:1}){}}
                var iterator=g(),first=iterator.next(),last=iterator.return(48);
                return[first.value,last.value,last.done].join(",")
            });
            return out.join("|")
        })()
    "#;
    assert_eq!(
        evaluate_in_context(source),
        Value::String(JsString::from_static(
            "binding:1,false,40,true:IoNoIiNiRi|\
             assignment:2,41,true:IoNoIiNiRi|\
             computed-return:3,42,true:IoNo|\
             computed-next:4,,true,9:IoNoB9No|\
             nested:5,43,true:IoNoImNmIiNiRiRm|\
             yield-star:6,44,true:IoNoIiNiIdNdRd44Ri|\
             body:7,45,true:IoNoRo|\
             rhs:8,46,true:Q|\
             for-in-assignment:9,47,true:|\
             for-in-binding:10,48,true:"
        )),
    );
}

#[test]
fn generator_for_of_head_inner_close_throw_pending_closes_outer() {
    let source = r#"
        (function(){
            var log="",out=[];
            function make(name,values,throwValue){
                var index=0;
                return {
                    [Symbol.iterator]:function(){log+="I"+name;return this},
                    next:function(){
                        log+="N"+name;
                        return index<values.length
                            ? {value:values[index++],done:false}
                            : {done:true}
                    },
                    return:function(){
                        log+="R"+name;
                        if(throwValue!==undefined)throw throwValue;
                        return{done:true}
                    }
                }
            }
            function run(name,outerThrow,throwResume){
                log="";
                function* g(){
                    for(var[x=yield 1]of
                        make("o",[make("i",[undefined],"inner")],outerThrow)){}
                }
                var iterator=g(),caught;
                iterator.next();
                try{
                    if(throwResume)iterator.throw("pending");
                    else iterator.return(42)
                }catch(error){
                    caught=error
                }
                out.push(name+":"+caught+":"+log)
            }
            run("outer-normal",undefined,false);
            run("outer-throw","outer",false);
            run("resume-throw","outer",true);
            return out.join("|")
        })()
    "#;
    assert_eq!(
        evaluate_in_context(source),
        Value::String(JsString::from_static(
            "outer-normal:inner:IoNoIiNiRiRo|\
             outer-throw:inner:IoNoIiNiRiRo|\
             resume-throw:pending:IoNoIiNiRiRo"
        )),
    );
}

#[test]
fn generator_method_frontiers_keep_async_delegation_explicit() {
    for source in [
        "class C { *constructor(){} }",
        "class C { static *prototype(){} }",
    ] {
        assert_eq!(
            compile_script_for_test(source).unwrap_err().kind(),
            ErrorKind::Syntax,
            "{source:?}"
        );
    }
    let generator_named_async = compile_script_for_test("class C { *async foo(){} }")
        .expect_err("generator property name must not trigger the contextual async-method path");
    assert_eq!(generator_named_async.kind(), ErrorKind::Syntax);
    assert_eq!(generator_named_async.message(), "invalid property name");
    assert_eq!(
        compile_script_for_test("({ *async foo(){} })")
            .unwrap_err()
            .message(),
        "invalid property name"
    );
    let yield_reference = compile_script_for_test("class C { *#gen() { void yield; } }")
        .expect_err("yield must not parse as an IdentifierReference in a generator method");
    assert_eq!(yield_reference.kind(), ErrorKind::Syntax);
    assert_eq!(
        yield_reference.message(),
        "unexpected token in expression: 'yield'"
    );
    assert_eq!(yield_reference.span().unwrap().start.column, 26);

    compile_script_for_test("class C { async *method(){ yield 1; } }")
        .expect("public class async-generator method should use the independent async driver");
    compile_script_for_test("class C { async *#method(){ yield 1; } }")
        .expect("private class async-generator method should use the independent async driver");
    compile_script_for_test("({ async *method(){ yield 1; } })")
        .expect("object async-generator method should use the independent async driver");
    for source in [
        "({ async *method(){ yield* source; } })",
        "class C { async *method(){ yield* source; } }",
    ] {
        compile_script_for_test(source)
            .unwrap_or_else(|error| panic!("async delegation source rejected {source:?}: {error}"));
    }
    for source in [
        "({ async *method(){ for await (var value of values) yield value; } })",
        "({ async *method(values){ for (var value of values) yield value; } })",
        "class C { async *method(){ for await (var value of values) yield value; } }",
        "class C { async *method(values){ for (var value of values) yield value; } }",
    ] {
        compile_script_for_test(source)
            .unwrap_or_else(|error| panic!("async iteration source rejected {source:?}: {error}"));
    }
}
