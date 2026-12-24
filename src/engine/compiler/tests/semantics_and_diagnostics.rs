use super::*;
use crate::engine::api::core::{
    AccessorValue, DescriptorField, OrdinaryPropertyDescriptor, PropertyKey, WellKnownSymbol,
};

#[test]
fn dynamic_import_keyword_edges_preserve_quickjs_diagnostics_and_spans() {
    for (source, message, line, column) in [
        (
            r#"im\u0070ort("module")"#,
            "'import' is a reserved identifier",
            1,
            1,
        ),
        ("typeof import;", "expecting '('", 1, 14),
        (
            "'use strict'; import(\"module\", yield);",
            "unexpected 'yield' keyword",
            1,
            32,
        ),
    ] {
        let error = compile_script_for_test(source).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Syntax, "{source:?}: {error}");
        assert_eq!(error.message(), message, "{source:?}");
        let span = error
            .span()
            .unwrap_or_else(|| panic!("missing syntax span for {source:?}"));
        assert_eq!(
            (span.start.line, span.start.column),
            (line, column),
            "{source:?}",
        );
    }

    for source in [
        "import(\"module\", yield);",
        "function* load(){ import(\"module\", yield); }",
    ] {
        compile_script_for_test(source).unwrap_or_else(|error| {
            panic!("valid Yield-context ImportCall {source:?} failed: {error}")
        });
    }
}

#[test]
fn catch_binding_pattern_diagnostics_follow_quickjs() {
    for source in [
        "try {} catch ([value, value]) {}",
        "try {} catch ({first: value, second: value}) {}",
    ] {
        let error = compile_script_for_test(source).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Syntax, "{source}");
        assert_eq!(
            error.message(),
            "invalid redefinition of lexical identifier",
            "{source}"
        );
    }

    for source in [
        "\"use strict\"; try {} catch ({eval}) {}",
        "\"use strict\"; try {} catch ([arguments]) {}",
    ] {
        let error = compile_script_for_test(source).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Syntax, "{source}");
        assert_eq!(error.message(), "invalid destructuring target", "{source}");
    }
}

#[test]
fn script_completion_obeys_semicolons_and_asi() {
    assert_eq!(evaluate("1;\n2"), Value::Int(2));
    assert_eq!(evaluate("0\u{2028}1"), Value::Int(1));
    assert_eq!(evaluate("0\u{2029}1"), Value::Int(1));
    assert_eq!(evaluate("0\u{00a0}+1"), Value::Int(1));
    assert!(compile_script_for_test("1 2").is_err());
}

#[test]
fn classic_for_lexicals_match_tdz_const_shadow_and_conflict_rules() {
    assert_eq!(
        evaluate_in_context(
            "(function(){let value=9,result;for(let value=0;value<1;value++)result=value;return value*10+result;})()"
        ),
        Value::Int(90)
    );
    assert_eq!(
        evaluate_in_context(
            "(function(){var total=0;for(let left=0,right=3;left<right;left++,right--)total+=left+right;return total;})()"
        ),
        Value::Int(6)
    );
    let (runtime, mut context) = test_context();
    for (source, name) in [
        ("(function(){for(let value=value;false;);})()", "value"),
        (
            "(function(){for(let first=second,second=1;false;);})()",
            "second",
        ),
    ] {
        assert_eq!(
            evaluate_error(&runtime, &mut context, source),
            (
                JsString::from_static("ReferenceError"),
                JsString::try_from_utf8(&format!("{name} is not initialized")).unwrap()
            ),
            "{source}"
        );
    }
    for (source, message) in [
        (
            "(function(){for(let value=0;value<1;value++){var value;}})",
            "invalid redefinition of lexical identifier",
        ),
        (
            "(function(){for(let value=0,value=1;false;);})",
            "invalid redefinition of lexical identifier",
        ),
        (
            "(function(){for(const value;false;);})",
            "missing initializer for const variable",
        ),
    ] {
        assert_eq!(
            compile_script_for_test(source).unwrap_err().message(),
            message,
            "{source}"
        );
    }
    for source in [
        "(function(value){for(let value=0;false;);return value;})(7)",
        "(function(){var value=7;for(let value=0;false;);return value;})()",
        "(function(){for(let value=0;false;);var value=7;return value;})()",
    ] {
        assert_eq!(evaluate_in_context(source), Value::Int(7), "{source}");
    }
}

#[test]
fn ordinary_function_body_lexicals_execute_local_capture_and_constructor_paths() {
    assert_eq!(
        evaluate_in_context(
            "(function(){let x=1,y=x+1,z;return x*10+y+(typeof z==='undefined'?0:100)})()"
        ),
        Value::Int(12)
    );
    assert_eq!(
        evaluate_in_context("(function(){let arguments=3;let eval=4;return arguments+eval})()"),
        Value::Int(7)
    );
    assert_eq!(
        evaluate_in_context("(function(){var read=function(){return x};let x=7;return read()})()"),
        Value::Int(7)
    );
    assert_eq!(
        evaluate_in_context(
            "(function(){let x=function(){return x};return x()===x&&x.name==='x'})()"
        ),
        Value::Bool(true)
    );
    assert_eq!(
        evaluate_in_context(
            "(function(){let x=1;var next=function(){x+=1;return x};return next()*10+next()})()"
        ),
        Value::Int(23)
    );
    assert_eq!(
        evaluate_in_context("(function(){const x=4;return function(){return x}()})()"),
        Value::Int(4)
    );
    assert_eq!(
        evaluate_in_context("Function('let x=1;const y=2;return x+y')()"),
        Value::Int(3)
    );
    assert_eq!(
        evaluate_in_context("(function(){var result=delete x;let x=1;return result})()"),
        Value::Bool(false)
    );
    assert_eq!(
        evaluate_in_context("(function(){const x=0;return x&&=missing})()"),
        Value::Int(0)
    );
}

#[test]
fn nested_lexical_cleanup_shadowing_and_quickjs_var_quirks_execute() {
    assert_eq!(
        evaluate_in_context(
            "(function(){var first,second,index=0;while(index<2){{let value=index++;if(index===1){first=function(){return ++value};continue;}second=function(){return ++value};}}return first()*100+second()*10+first()+second();})()"
        ),
        Value::Int(125)
    );
    assert_eq!(
        evaluate_in_context(
            "(function(){var first,second,index=0;outer:while(index<2){switch(0){case 0:let value=index++;if(index===1){first=function(){return ++value};continue outer;}second=function(){return ++value};break outer;}}return first()*100+second()*10+first()+second();})()"
        ),
        Value::Int(125)
    );
    assert_eq!(
        evaluate_in_context(
            "(function self(parameter){var outer='O',result;{let parameter='P',outer='B',self='S';result=parameter+outer+self;}return result+'|'+parameter+'|'+outer+'|'+typeof self;})('p')"
        ),
        Value::String(JsString::from_static("PBS|p|O|function"))
    );
    for source in [
        "(function(){var value;{var value;let value;}return 1})()",
        "(function(value){{var value;let value;}return 1})(0)",
    ] {
        assert_eq!(evaluate_in_context(source), Value::Int(1), "{source}");
    }
    for (source, message) in [
        (
            "(function(){var value;{let value;var value;}})",
            "invalid redefinition of lexical identifier",
        ),
        (
            "(function(){{var value;}let value;})",
            "invalid redefinition of a variable",
        ),
        (
            "(function(){let value;{var value;}})",
            "invalid redefinition of lexical identifier",
        ),
        (
            "(function(){switch(0){case 0:let value;case 1:const value=1;}})",
            "invalid redefinition of lexical identifier",
        ),
    ] {
        assert_eq!(
            compile_script_for_test(source).unwrap_err().message(),
            message,
            "{source}"
        );
    }
}

#[test]
fn lexical_tdz_and_readonly_errors_follow_checked_local_and_capture_order() {
    let (runtime, mut context) = test_context();
    for source in [
        "(function(){return x;let x=1})()",
        "(function(){return typeof x;let x=1})()",
        "(function(){x=1;let x})()",
        "(function(){return function(){return x};let x=1})()()",
        "(function(){var set=function(){x=1};set();let x})()",
        "(function(){var add=function(){x+=missing};add();const x=1})()",
    ] {
        assert_eq!(
            evaluate_error(&runtime, &mut context, source),
            (
                JsString::from_static("ReferenceError"),
                JsString::from_static("x is not initialized")
            ),
            "{source}"
        );
    }
    for source in [
        "(function(){const x=1;x=2})()",
        "(function(){const x=1;return function(){x=2}})()()",
        "(function(){var set=function(){x=1};set();const x=2})()",
    ] {
        assert_eq!(
            evaluate_error(&runtime, &mut context, source),
            (
                JsString::from_static("TypeError"),
                JsString::from_static("'x' is read-only")
            ),
            "{source}"
        );
    }
}

#[test]
fn lexical_parser_matches_redefinition_priority_contextual_let_and_boundaries() {
    let syntax_cases = [
        (
            "(function(){\nlet x;\nlet x;\n})",
            "invalid redefinition of lexical identifier",
            3,
            6,
        ),
        (
            "(function(){\nvar x;\nlet x;\n})",
            "invalid redefinition of a variable",
            3,
            6,
        ),
        (
            "(function(){\nlet x;\nvar x;\n})",
            "invalid redefinition of lexical identifier",
            3,
            6,
        ),
        (
            "(function(x){\nlet x;\n})",
            "invalid redefinition of parameter name",
            2,
            6,
        ),
        (
            "(function(){\nconst x;\n})",
            "missing initializer for const variable",
            2,
            8,
        ),
    ];
    for (source, message, line, column) in syntax_cases {
        let error = compile_script_for_test(source).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Syntax, "{source}");
        assert_eq!(error.message(), message, "{source}");
        let span = error.span().expect("syntax error lost its source span");
        assert_eq!(
            (span.start.line, span.start.column),
            (line, column),
            "{source}"
        );
    }
    for (source, message) in [
        (
            "(function(){let let=1})",
            "'let' is not a valid lexical identifier",
        ),
        (
            "(function(){'use strict';let eval=1})",
            "invalid variable name in strict mode",
        ),
        (
            "(function(){if(true) let x=1})",
            "lexical declarations can't appear in single-statement context",
        ),
    ] {
        assert_eq!(
            compile_script_for_test(source).unwrap_err().message(),
            message
        );
    }

    assert_eq!(
        evaluate_in_context("(function(){var let=0;let=2;return let})()"),
        Value::Int(2)
    );
    assert_eq!(
        evaluate_in_context("(function(){var x=0;if(false) let\nx=1;return x})()"),
        Value::Int(1)
    );
    assert_eq!(
        evaluate_in_context("(function named(){let named=3;return named})()"),
        Value::Int(3)
    );

    assert_eq!(
        evaluate_in_context("(function(){let [[item]]=[[1]];return item})()"),
        Value::Int(1)
    );
    assert_eq!(
        evaluate_in_context("(function(){{let [[item]=[2]]=[];return item}})()"),
        Value::Int(2)
    );
    assert_eq!(
        evaluate_in_context(
            "(function(){switch(0){case 0:let [...[first,second]]=[3,4];return first+second}})()"
        ),
        Value::Int(7)
    );
    assert_eq!(
        evaluate_in_context("(function(){{let nested=1;return nested}})()"),
        Value::Int(1)
    );
    assert_eq!(
        evaluate_in_context("(function(){switch(0){case 0:let inCase=1;return inCase}})()"),
        Value::Int(1)
    );
}

#[test]
fn global_cell_execution_observes_updates_and_property_fallback_once() {
    let (_runtime, mut context) = test_context();
    assert_eq!(
        context
            .eval("var changingCell=1; function readChanging(){return changingCell} readChanging()")
            .unwrap(),
        Value::Int(1)
    );
    assert_eq!(
        context.eval("changingCell=2; readChanging()").unwrap(),
        Value::Int(2)
    );
    assert_eq!(
        context
            .eval("changingCell={x:3}; readChanging().x")
            .unwrap(),
        Value::Int(3)
    );
    assert_eq!(context.eval("var reads=0; Object.defineProperty(globalThis,'propertyOnly',{configurable:true,get:function(){reads++;return 17}}); function readProperty(){return propertyOnly} readProperty()+reads").unwrap(), Value::Int(18));
    assert_eq!(
        context
            .eval("delete globalThis.propertyOnly; typeof propertyOnly")
            .unwrap(),
        Value::String(JsString::from_static("undefined"))
    );
    assert_eq!(context.eval("Object.defineProperty(Object.getPrototypeOf(globalThis),'propertyOnly',{configurable:true,get:function(){reads++;return 23}}); readProperty()+reads").unwrap(), Value::Int(25));
    assert_script_true(
        &mut context,
        "delete Object.getPrototypeOf(globalThis).propertyOnly; try { readProperty(); } catch(e) { e instanceof ReferenceError }",
    );
    assert_script_true(
        &mut context,
        "try { eval('typeof tdzCell; let tdzCell=1'); } catch(e) { e instanceof ReferenceError }",
    );
}

#[test]
fn global_put_matches_strict_sloppy_readonly_and_setter_semantics() {
    let (runtime, context) = test_context();
    let global = context.global_object().unwrap();
    let descriptor = |value, writable| OrdinaryPropertyDescriptor {
        value: DescriptorField::Present(value),
        writable: DescriptorField::Present(writable),
        enumerable: DescriptorField::Present(true),
        configurable: DescriptorField::Present(true),
        ..OrdinaryPropertyDescriptor::new()
    };

    assert_eq!(context.eval("created = 7").unwrap(), Value::Int(7));
    assert_eq!(context.eval("created").unwrap(), Value::Int(7));

    let readonly = runtime.intern_property_key("readonly").unwrap();
    assert!(
        context
            .define_own_property(&global, &readonly, &descriptor(Value::Int(1), false))
            .unwrap()
    );
    assert_eq!(context.eval("readonly = 2").unwrap(), Value::Int(2));
    assert_eq!(context.eval("readonly").unwrap(), Value::Int(1));
    let Err(RuntimeError::Exception(Value::Object(exception))) =
        context.eval("'use strict'; readonly = 2")
    else {
        panic!("strict read-only global assignment did not throw an object");
    };
    let message = runtime.intern_property_key("message").unwrap();
    assert_eq!(
        context.get_property(&exception, &message).unwrap(),
        Value::String(JsString::from_static("'readonly' is read-only"))
    );
    assert_eq!(context.eval("readonly += 2").unwrap(), Value::Int(3));
    assert_eq!(context.eval("readonly").unwrap(), Value::Int(1));
    assert_eq!(
        context.eval("'use strict'; readonly ||= 9").unwrap(),
        Value::Int(1)
    );
    assert!(matches!(
        context.eval("'use strict'; readonly += 2"),
        Err(RuntimeError::Exception(_))
    ));
    assert!(matches!(
        context.eval("'use strict'; readonly &&= 2"),
        Err(RuntimeError::Exception(_))
    ));

    let inherited = runtime.intern_property_key("inheritedReadOnly").unwrap();
    assert!(
        context
            .define_own_property(
                &context.object_prototype().unwrap(),
                &inherited,
                &descriptor(Value::Int(5), false),
            )
            .unwrap()
    );
    assert_eq!(
        context.eval("inheritedReadOnly = 6").unwrap(),
        Value::Int(6)
    );
    assert_eq!(context.eval("inheritedReadOnly").unwrap(), Value::Int(5));
    let Err(RuntimeError::Exception(Value::Object(exception))) =
        context.eval("'use strict'; inheritedReadOnly = 6")
    else {
        panic!("strict inherited read-only assignment did not throw an object");
    };
    assert_eq!(
        context.get_property(&exception, &message).unwrap(),
        Value::String(JsString::from_static("'inheritedReadOnly' is read-only"))
    );

    let no_setter = runtime.intern_property_key("noSetter").unwrap();
    assert!(
        context
            .define_own_property(
                &global,
                &no_setter,
                &OrdinaryPropertyDescriptor {
                    get: DescriptorField::Present(AccessorValue::Undefined),
                    set: DescriptorField::Present(AccessorValue::Undefined),
                    enumerable: DescriptorField::Present(true),
                    configurable: DescriptorField::Present(true),
                    ..OrdinaryPropertyDescriptor::new()
                },
            )
            .unwrap()
    );
    assert_eq!(context.eval("noSetter = 8").unwrap(), Value::Int(8));
    let Err(RuntimeError::Exception(Value::Object(exception))) =
        context.eval("'use strict'; noSetter = 8")
    else {
        panic!("strict setter-less assignment did not throw an object");
    };
    assert_eq!(
        context.get_property(&exception, &message).unwrap(),
        Value::String(JsString::from_static("no setter for property"))
    );
    assert_eq!(context.eval("noSetter ||= 8").unwrap(), Value::Int(8));
    assert!(matches!(
        context.eval("'use strict'; noSetter ||= 8"),
        Err(RuntimeError::Exception(_))
    ));
    assert_eq!(
        context.eval("'use strict'; noSetter &&= 8").unwrap(),
        Value::Undefined
    );

    assert!(matches!(
        context.eval("'use strict'; trulyMissing = 1"),
        Err(RuntimeError::Exception(_))
    ));
    let truly_missing = runtime.intern_property_key("trulyMissing").unwrap();
    assert!(!runtime.has_own_property(&global, &truly_missing).unwrap());

    let sink = runtime.intern_property_key("sink").unwrap();
    assert!(
        context
            .define_own_property(&global, &sink, &descriptor(Value::Int(0), true))
            .unwrap()
    );
    let Value::Object(setter) = context
        .eval("(function(v) { sink = v; return 99; })")
        .unwrap()
    else {
        panic!("setter source did not produce a function");
    };
    let setter = runtime.as_callable(&setter).unwrap().unwrap();
    let target = runtime.intern_property_key("setterTarget").unwrap();
    assert!(
        context
            .define_own_property(
                &global,
                &target,
                &OrdinaryPropertyDescriptor {
                    get: DescriptorField::Present(AccessorValue::Undefined),
                    set: DescriptorField::Present(AccessorValue::Callable(setter)),
                    enumerable: DescriptorField::Present(true),
                    configurable: DescriptorField::Present(true),
                    ..OrdinaryPropertyDescriptor::new()
                },
            )
            .unwrap()
    );
    assert_eq!(context.eval("setterTarget = 42").unwrap(), Value::Int(42));
    assert_eq!(context.eval("sink").unwrap(), Value::Int(42));
    assert_eq!(context.eval("setterTarget ||= 17").unwrap(), Value::Int(17));
    assert_eq!(context.eval("sink").unwrap(), Value::Int(17));

    let Value::Object(getter) = context.eval("(function() { return this; })").unwrap() else {
        panic!("getter source did not produce a function");
    };
    let getter = runtime.as_callable(&getter).unwrap().unwrap();
    let getter_target = runtime.intern_property_key("getterTarget").unwrap();
    assert!(
        context
            .define_own_property(
                &global,
                &getter_target,
                &OrdinaryPropertyDescriptor {
                    get: DescriptorField::Present(AccessorValue::Callable(getter)),
                    set: DescriptorField::Present(AccessorValue::Undefined),
                    enumerable: DescriptorField::Present(true),
                    configurable: DescriptorField::Present(true),
                    ..OrdinaryPropertyDescriptor::new()
                },
            )
            .unwrap()
    );
    assert_eq!(
        context.eval("getterTarget").unwrap(),
        Value::Object(global.try_clone().expect("duplicate root"))
    );
    assert_eq!(
        context.eval("typeof getterTarget").unwrap(),
        Value::String(JsString::from_static("object"))
    );

    let Value::Object(throwing_getter) = context.eval("(function() { throw 17; })").unwrap() else {
        panic!("throwing getter source did not produce a function");
    };
    let throwing_getter = runtime.as_callable(&throwing_getter).unwrap().unwrap();
    let throwing_target = runtime.intern_property_key("throwingGetter").unwrap();
    assert!(
        context
            .define_own_property(
                &global,
                &throwing_target,
                &OrdinaryPropertyDescriptor {
                    get: DescriptorField::Present(AccessorValue::Callable(throwing_getter)),
                    set: DescriptorField::Present(AccessorValue::Undefined),
                    enumerable: DescriptorField::Present(true),
                    configurable: DescriptorField::Present(true),
                    ..OrdinaryPropertyDescriptor::new()
                },
            )
            .unwrap()
    );
    assert_eq!(
        context.eval("typeof throwingGetter").err(),
        Some(RuntimeError::Exception(Value::Int(17)))
    );

    assert_eq!(context.eval("compoundSide = 0").unwrap(), Value::Int(0));
    assert!(matches!(
        context.eval("missingCompound += (compoundSide = 1)"),
        Err(RuntimeError::Exception(_))
    ));
    assert_eq!(context.eval("compoundSide").unwrap(), Value::Int(0));
    assert!(matches!(
        context.eval("missingLogical ||= (compoundSide = 2)"),
        Err(RuntimeError::Exception(_))
    ));
    assert_eq!(context.eval("compoundSide").unwrap(), Value::Int(0));
}

#[test]
fn late_global_property_delete_reconnect_and_cross_realm_use_the_defining_realm() {
    let runtime = Runtime::new();
    let defining = runtime.new_context().expect("create context");
    let caller = runtime.new_context().expect("create context");
    let Value::Object(reader) = defining
        .eval("(function() { return lateRealmValue; })")
        .unwrap()
    else {
        panic!("late global reader source did not produce a function");
    };
    let reader = runtime.as_callable(&reader).unwrap().unwrap();
    let key = runtime.intern_property_key("lateRealmValue").unwrap();
    let descriptor = |value| OrdinaryPropertyDescriptor {
        value: DescriptorField::Present(Value::Int(value)),
        writable: DescriptorField::Present(true),
        enumerable: DescriptorField::Present(true),
        configurable: DescriptorField::Present(true),
        ..OrdinaryPropertyDescriptor::new()
    };
    assert!(
        caller
            .define_own_property(&caller.global_object().unwrap(), &key, &descriptor(9),)
            .unwrap()
    );
    let defining_global = defining.global_object().unwrap();
    assert!(
        defining
            .define_own_property(&defining_global, &key, &descriptor(1))
            .unwrap()
    );
    runtime.run_gc().unwrap();
    assert_eq!(
        caller.call(&reader, Value::Undefined, &[]).unwrap(),
        Value::Int(1)
    );

    assert!(runtime.delete_property(&defining_global, &key).unwrap());
    runtime.run_gc().unwrap();
    let Err(RuntimeError::Exception(Value::Object(exception))) =
        caller.call(&reader, Value::Undefined, &[])
    else {
        panic!("missing defining-realm global did not throw an object");
    };
    let reference_error = runtime.intern_property_key("ReferenceError").unwrap();
    let prototype = runtime.intern_property_key("prototype").unwrap();
    let Value::Object(reference_error) = defining
        .get_property(&defining_global, &reference_error)
        .unwrap()
    else {
        panic!("defining realm ReferenceError was not an object");
    };
    let Value::Object(reference_error_prototype) =
        defining.get_property(&reference_error, &prototype).unwrap()
    else {
        panic!("defining realm ReferenceError.prototype was not an object");
    };
    assert_eq!(
        runtime.get_prototype_of(&exception).unwrap(),
        Some(reference_error_prototype)
    );
    assert!(
        defining
            .define_own_property(&defining_global, &key, &descriptor(2))
            .unwrap()
    );
    runtime.run_gc().unwrap();
    assert_eq!(
        caller.call(&reader, Value::Undefined, &[]).unwrap(),
        Value::Int(2)
    );
}

#[test]
fn direct_function_body_declaration_conflicts_match_quickjs_order() {
    for (source, message) in [
        (
            "(function(){function conflict(){};let conflict})",
            "invalid redefinition of a variable",
        ),
        (
            "(function(){let conflict;function conflict(){}})",
            "invalid redefinition of lexical identifier",
        ),
        (
            "(function(conflict){function conflict(){};let conflict})",
            "invalid redefinition of parameter name",
        ),
        (
            "(function(){'use strict';function eval(){}})",
            "invalid function name in strict code",
        ),
    ] {
        assert_eq!(
            compile_script_for_test(source).unwrap_err().message(),
            message,
            "{source}"
        );
    }
}

#[test]
fn scoped_function_conflicts_and_global_annex_order_match_quickjs() {
    for (source, message) in [
        (
            "(function(){{let conflict;function conflict(}})",
            "invalid redefinition of lexical identifier",
        ),
        (
            "(function(){'use strict';{function duplicate(){}function duplicate(}})",
            "invalid redefinition of lexical identifier",
        ),
        (
            "(function(){{var conflict;function conflict(){}}})",
            "invalid redefinition of a variable",
        ),
        (
            "(function(){{function conflict(){}var conflict;}})",
            "invalid redefinition of lexical identifier",
        ),
    ] {
        assert_eq!(
            compile_script_for_test(source).unwrap_err().message(),
            message,
            "{source}"
        );
    }

    let (runtime, context) = test_context();
    let Err(RuntimeError::Exception(Value::Object(error))) =
        context.eval("{function lateGlobalLexical(){}}let lateGlobalLexical;")
    else {
        panic!("Annex B global lexical collision did not throw an Error object");
    };
    let message = runtime.intern_property_key("message").unwrap();
    assert_eq!(
        context.get_property(&error, &message).unwrap(),
        Value::String(JsString::from_static(
            "lateGlobalLexical is not initialized"
        ))
    );

    assert_eq!(
        context
            .eval(
                "let priorGlobalLexical=7;{function priorGlobalLexical(){return 8}}\
                 typeof globalThis.priorGlobalLexical+'|'+priorGlobalLexical"
            )
            .unwrap(),
        Value::String(JsString::from_static("undefined|7"))
    );
}

#[test]
fn program_function_then_lexical_remains_a_source_ordered_syntax_error() {
    let error = compile_script_for_test("function clash(){};let clash").unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Syntax);
    assert_eq!(error.message(), "invalid redefinition of global identifier");
    assert!(compile_script_for_test("let clash;function clash(){}").is_ok());
}

#[test]
fn program_vars_instantiate_persist_and_preserve_existing_properties() {
    let (runtime, mut context) = test_context();
    assert_eq!(
        context
            .eval("var value;var value=2;if(false){var dormant=3}for(var loop=0;loop<2;loop++){};value+'|'+typeof dormant+'|'+loop")
            .unwrap(),
        Value::String(JsString::from_static("2|undefined|2"))
    );
    let global = context.global_object().unwrap();
    for (name, value) in [
        ("value", Value::Int(2)),
        ("dormant", Value::Undefined),
        ("loop", Value::Int(2)),
    ] {
        let key = runtime.intern_property_key(name).unwrap();
        assert_eq!(
            context.get_own_property(&global, &key).unwrap(),
            Some(CompleteOrdinaryPropertyDescriptor::Data {
                value,
                writable: true,
                enumerable: true,
                configurable: false,
            })
        );
    }
    assert_eq!(context.eval("var value;value").unwrap(), Value::Int(2));
    assert_eq!(
        context
            .eval("var captured=1,read=function(){return captured};captured=4;read()")
            .unwrap(),
        Value::Int(4)
    );
    assert_eq!(context.eval("delete value").unwrap(), Value::Bool(false));

    assert_eq!(context.eval("hostValue=7").unwrap(), Value::Int(7));
    let host = runtime.intern_property_key("hostValue").unwrap();
    assert_eq!(
        context.eval("var hostValue;hostValue").unwrap(),
        Value::Int(7)
    );
    assert_eq!(
        context.get_own_property(&global, &host).unwrap(),
        Some(CompleteOrdinaryPropertyDescriptor::Data {
            value: Value::Int(7),
            writable: true,
            enumerable: true,
            configurable: true,
        })
    );
    assert_script_true(
        &mut context,
        "Function.hostRead=function(){return hostValue};var hostValue=8;delete hostValue",
    );
    assert!(matches!(
        context.eval("Function.hostRead()"),
        Err(RuntimeError::Exception(_))
    ));
    assert_eq!(
        context.eval("var hostValue;hostValue").unwrap(),
        Value::Undefined
    );
    assert_eq!(
        context.eval("Function.hostRead()").unwrap(),
        Value::Undefined
    );
    assert_eq!(
        context.get_own_property(&global, &host).unwrap(),
        Some(CompleteOrdinaryPropertyDescriptor::Data {
            value: Value::Undefined,
            writable: true,
            enumerable: true,
            configurable: false,
        })
    );

    let fixed = runtime.intern_property_key("fixedVar").unwrap();
    assert!(
        context
            .define_own_property(
                &global,
                &fixed,
                &OrdinaryPropertyDescriptor {
                    value: DescriptorField::Present(Value::Int(1)),
                    writable: DescriptorField::Present(false),
                    enumerable: DescriptorField::Present(false),
                    configurable: DescriptorField::Present(true),
                    ..OrdinaryPropertyDescriptor::new()
                },
            )
            .unwrap()
    );
    assert_eq!(
        context.eval("var fixedVar;fixedVar").unwrap(),
        Value::Int(1)
    );
    assert_eq!(
        context.eval("var fixedVar=2;fixedVar").unwrap(),
        Value::Int(1)
    );
    assert!(matches!(
        context.eval("'use strict';var fixedVar=2"),
        Err(RuntimeError::Exception(_))
    ));
    assert_eq!(
        context.get_own_property(&global, &fixed).unwrap(),
        Some(CompleteOrdinaryPropertyDescriptor::Data {
            value: Value::Int(1),
            writable: false,
            enumerable: false,
            configurable: true,
        })
    );

    assert_eq!(
        context.eval("Function.varSetterHits=0").unwrap(),
        Value::Int(0)
    );
    let Value::Object(setter) = context
        .eval("(function(value){Function.varSetterHits=value})")
        .unwrap()
    else {
        panic!("global var accessor probe did not create a setter");
    };
    let setter = runtime.as_callable(&setter).unwrap().unwrap();
    let accessor = runtime.intern_property_key("accessorVar").unwrap();
    assert!(
        context
            .define_own_property(
                &global,
                &accessor,
                &OrdinaryPropertyDescriptor {
                    get: DescriptorField::Present(AccessorValue::Undefined),
                    set: DescriptorField::Present(AccessorValue::Callable(
                        setter.try_clone().expect("duplicate root")
                    )),
                    enumerable: DescriptorField::Present(false),
                    configurable: DescriptorField::Present(true),
                    ..OrdinaryPropertyDescriptor::new()
                },
            )
            .unwrap()
    );
    assert_eq!(
        context
            .eval("var accessorVar;Function.varSetterHits")
            .unwrap(),
        Value::Int(0),
        "a var without initializer must not invoke an existing setter"
    );
    assert_eq!(
        context
            .eval("var accessorVar=9;Function.varSetterHits")
            .unwrap(),
        Value::Int(9)
    );
    assert_eq!(
        context.get_own_property(&global, &accessor).unwrap(),
        Some(CompleteOrdinaryPropertyDescriptor::Accessor {
            get: None,
            set: Some(setter),
            enumerable: false,
            configurable: true,
        })
    );

    let inherited = runtime.new_context().expect("create context");
    let inherited_key = runtime.intern_property_key("inheritedVar").unwrap();
    let prototype = inherited.object_prototype().unwrap();
    assert!(
        inherited
            .define_own_property(
                &prototype,
                &inherited_key,
                &OrdinaryPropertyDescriptor {
                    value: DescriptorField::Present(Value::Int(5)),
                    writable: DescriptorField::Present(true),
                    enumerable: DescriptorField::Present(true),
                    configurable: DescriptorField::Present(true),
                    ..OrdinaryPropertyDescriptor::new()
                },
            )
            .unwrap()
    );
    assert_eq!(
        inherited.eval("var inheritedVar;inheritedVar").unwrap(),
        Value::Undefined
    );
    let inherited_global = inherited.global_object().unwrap();
    assert_eq!(
        inherited
            .get_own_property(&inherited_global, &inherited_key)
            .unwrap(),
        Some(CompleteOrdinaryPropertyDescriptor::Data {
            value: Value::Undefined,
            writable: true,
            enumerable: true,
            configurable: false,
        })
    );

    let auto_init = runtime.new_context().expect("create context");
    assert_eq!(
        auto_init.eval("var Number;typeof Number").unwrap(),
        Value::String(JsString::from_static("function"))
    );
    assert_eq!(
        auto_init.eval("var Number=9;Number").unwrap(),
        Value::Int(9)
    );
    let number = runtime.intern_property_key("Number").unwrap();
    let auto_init_global = auto_init.global_object().unwrap();
    assert_eq!(
        auto_init
            .get_own_property(&auto_init_global, &number)
            .unwrap(),
        Some(CompleteOrdinaryPropertyDescriptor::Data {
            value: Value::Int(9),
            writable: true,
            enumerable: false,
            configurable: true,
        })
    );
}

#[test]
fn program_var_preflight_conflicts_and_parser_scope() {
    let (runtime, context) = test_context();
    assert_eq!(
        context.eval("let existingLexical=1").unwrap(),
        Value::Undefined
    );
    let Err(RuntimeError::Exception(Value::Object(error))) = context.eval("var existingLexical")
    else {
        panic!("global var/lexical conflict did not throw an Error object");
    };
    let name = runtime.intern_property_key("name").unwrap();
    let message = runtime.intern_property_key("message").unwrap();
    assert_eq!(
        context.get_property(&error, &name).unwrap(),
        Value::String(JsString::from_static("SyntaxError"))
    );
    assert_eq!(
        context.get_property(&error, &message).unwrap(),
        Value::String(JsString::from_static("redeclaration of 'existingLexical'"))
    );
    assert_eq!(
        context.eval("globalThis.varMarker=0").unwrap(),
        Value::Int(0)
    );
    assert!(matches!(
        context.eval("varMarker=1;var freshBefore=(varMarker=2),existingLexical=(varMarker=3),freshAfter=(varMarker=4)"),
        Err(RuntimeError::Exception(_))
    ));
    assert_eq!(context.eval("varMarker").unwrap(), Value::Int(0));
    assert_eq!(
        context
            .eval("typeof freshBefore+'|'+typeof freshAfter")
            .unwrap(),
        Value::String(JsString::from_static("undefined|undefined"))
    );

    let sealed_runtime = Runtime::new();
    let sealed = sealed_runtime.new_context().expect("create context");
    assert_eq!(
        sealed.eval("let sealedLexical=1").unwrap(),
        Value::Undefined
    );
    sealed.eval("Object.preventExtensions(globalThis)").unwrap();
    let Err(RuntimeError::Exception(Value::Object(error))) = sealed.eval("var sealedLexical")
    else {
        panic!("sealed global var declaration did not throw an Error object");
    };
    // 16.1.7 step 4: a var name with a lexical declaration is a
    // SyntaxError before the global object's definability is checked.
    assert_eq!(
        sealed.get_property(&error, &name).unwrap(),
        Value::String(JsString::from_static("SyntaxError"))
    );
    assert_eq!(
        sealed.get_property(&error, &message).unwrap(),
        Value::String(JsString::from_static("redeclaration of 'sealedLexical'"))
    );

    let atomic_runtime = Runtime::new();
    let atomic = atomic_runtime.new_context().expect("create context");
    assert_eq!(
        atomic
            .eval("globalThis.atomicExisting=5;globalThis.atomicMarker=0")
            .unwrap(),
        Value::Int(0)
    );
    atomic.eval("Object.preventExtensions(globalThis)").unwrap();
    assert!(matches!(
        atomic.eval("atomicMarker=1;var atomicExisting=6,atomicMissing=7"),
        Err(RuntimeError::Exception(_))
    ));
    assert_eq!(atomic.eval("atomicMarker").unwrap(), Value::Int(0));
    assert_eq!(atomic.eval("atomicExisting").unwrap(), Value::Int(5));
    assert_eq!(
        atomic.eval("typeof atomicMissing").unwrap(),
        Value::String(JsString::from_static("undefined"))
    );

    for (source, expected) in [
        (
            "let conflict;var conflict",
            "invalid redefinition of lexical identifier",
        ),
        (
            "var conflict;let conflict",
            "invalid redefinition of global identifier",
        ),
        (
            "{var conflict;var conflict;let conflict}",
            "invalid redefinition of global identifier",
        ),
        (
            "{let conflict;var conflict}",
            "invalid redefinition of lexical identifier",
        ),
    ] {
        assert_eq!(
            compile_script_for_test(source).unwrap_err().message(),
            expected,
            "{source}"
        );
    }
    for source in [
        "var allowed;{var allowed;let allowed}",
        "{var sibling}{var sibling;let sibling}",
        "{let shadow}var shadow",
    ] {
        compile_script_for_test(source).unwrap();
    }
}

#[test]
fn program_global_lexical_preflight_and_failed_initializers() {
    let (runtime, context) = test_context();
    let name = runtime.intern_property_key("name").unwrap();
    let message = runtime.intern_property_key("message").unwrap();

    let delayed = context
        .compile("let delayedGlobal=7;delayedGlobal")
        .unwrap();
    assert_eq!(
        context.eval("typeof delayedGlobal").unwrap(),
        Value::String(JsString::from_static("undefined"))
    );
    assert_eq!(context.execute(&delayed).unwrap(), Value::Int(7));
    assert!(matches!(
        context.execute(&delayed),
        Err(RuntimeError::Exception(_))
    ));

    let atomic = context
        .compile("let untouched=function(){return Infinity},NaN=1,Infinity=2")
        .unwrap();
    let Err(RuntimeError::Exception(Value::Object(error))) = context.execute(&atomic) else {
        panic!("global declaration preflight did not throw an Error object");
    };
    assert_eq!(
        context.get_property(&error, &message).unwrap(),
        Value::String(JsString::from_static("redeclaration of 'NaN'"))
    );
    assert_eq!(
        context.eval("typeof untouched").unwrap(),
        Value::String(JsString::from_static("undefined"))
    );
    assert_eq!(
        context.eval("let untouched=4;untouched").unwrap(),
        Value::Int(4)
    );

    assert_eq!(
        context
            .eval(
                "Function.saved=function(){return captured};let captured=(function(){throw 17})()"
            )
            .err(),
        Some(RuntimeError::Exception(Value::Int(17)))
    );
    let Err(RuntimeError::Exception(Value::Object(error))) = context.eval("Function.saved()")
    else {
        panic!("declaring-script capture did not preserve the global lexical TDZ");
    };
    assert_eq!(
        context.get_property(&error, &message).unwrap(),
        Value::String(JsString::from_static("captured is not initialized"))
    );
    let Err(RuntimeError::Exception(exception)) = context.eval("captured") else {
        panic!("expected a JavaScript exception");
    };
    // The binding stays uninitialized: every reference to it is in its TDZ
    // (9.1.1.4.6 GetBindingValue), `typeof` too.
    let Value::Object(error) = exception else {
        panic!("later eval did not throw the global lexical's TDZ error");
    };
    assert_eq!(
        context.get_property(&error, &name).unwrap(),
        Value::String(JsString::from_static("ReferenceError"))
    );
    assert_eq!(
        context.get_property(&error, &message).unwrap(),
        Value::String(JsString::from_static("captured is not initialized"))
    );
    assert!(matches!(
        context.eval("typeof captured"),
        Err(RuntimeError::Exception(_))
    ));
    assert_eq!(context.eval("delete captured").unwrap(), Value::Bool(false));
    assert!(matches!(
        context.eval("let captured=1"),
        Err(RuntimeError::Exception(_))
    ));
}

#[test]
fn runtime_executes_call_method_and_construct_spread() {
    assert_eq!(
        evaluate_in_context(
            r#"
            function list() { return Array.prototype.join.call(arguments, ","); }
            var object = { value: 7, add: function (amount) { return this.value + amount; } };
            function C(a, b) { this.value = a + b; }
            [
                list(0, ...[1, 2], 3, ...[], 4,),
                object.add(...[5]),
                new C(...[20, 22]).value
            ].join("|")
            "#,
        ),
        Value::String(JsString::from_static("0,1,2,3,4|12|42"))
    );
}

#[test]
fn runtime_append_reads_the_iterator_method_once() {
    // ArgumentListEvaluation's GetIterator: one `@@iterator` read
    // (QuickJS reads it twice, QUICKJS-SPEC-014).
    assert_eq!(
        evaluate_in_context(
            r#"
            (function () {
                var reads = 0;
                var source = [1, 2];
                Object.defineProperty(source, Symbol.iterator, {
                    get: function () {
                        reads++;
                        if (reads === 1) return Array.prototype.values;
                        return function () { return [9].values(); };
                    }
                });
                function list() { return Array.prototype.join.call(arguments, ","); }
                var copied = list(...source);
                return copied + "|" + reads;
            })()
            "#,
        ),
        Value::String(JsString::from_static("1,2|1"))
    );
}

#[test]
fn var_initializer_named_evaluation_follows_quickjs_set_name_marker() {
    for source in [
        "(function() { var f = function() {}; return f; })()",
        "(function() { var f = (((function() {}))); return f; })()",
        "(function() { var \\u0066 = function() {}; return f; })()",
        "(function() { var f; f = function() {}; return f; })()",
    ] {
        assert_eq!(
            evaluate_function_name(source),
            (JsString::from_static("f"), false, false, true),
            "direct anonymous initializer should inherit the binding name: {source}"
        );
    }

    for source in [
        "(function() { return function() {}; })()",
        "(function() { var f = (0, function() {}); return f; })()",
        "(function() { var f = true ? function() {} : function() {}; return f; })()",
        "(function() { var f = 0 || function() {}; return f; })()",
    ] {
        assert_eq!(
            evaluate_function_name(source),
            (JsString::from_static(""), false, false, true),
            "non-AnonymousFunctionDefinition expression must keep an empty name: {source}"
        );
    }
}

#[test]
fn new_and_new_target_follow_quickjs_base_constructor_semantics() {
    assert_eq!(
        evaluate_in_context(
            "(function(){ var F = function(){ return this; }; return typeof new F(); })()"
        ),
        Value::String(JsString::from_static("object"))
    );
    assert_eq!(
        evaluate_in_context(
            "(function(){ var F = function(){ return new.target; }; return new F() === F; })()"
        ),
        Value::Bool(true)
    );
    assert_eq!(
        evaluate_in_context(
            "(function(){ var marker = function(){}; var F = function(a){ return a; }; return new F(marker) === marker; })()"
        ),
        Value::Bool(true)
    );
    assert_eq!(
        evaluate_in_context(
            "(function(){ var F = function(){ return 1; }; return typeof new F; })()"
        ),
        Value::String(JsString::from_static("object"))
    );
    assert_eq!(
        evaluate_in_context("(function(){ return new.target; })()"),
        Value::Undefined
    );

    let error = compile_script_for_test("new.target").unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Syntax);
    assert_eq!(error.message(), "new.target only allowed within functions");

    for source in [
        r"(function(){ return new.\u0074arget; })()",
        r"(function(){ return new.t\u0061rget; })()",
    ] {
        let error = compile_script_for_test(source).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Syntax);
        assert_eq!(error.message(), "expecting target");
    }
}

#[test]
fn source_members_preserve_quickjs_reads_keys_references_and_method_receivers() {
    let (runtime, mut context) = test_context();
    let global = context.global_object().unwrap();
    let data = |value| OrdinaryPropertyDescriptor {
        value: DescriptorField::Present(value),
        writable: DescriptorField::Present(true),
        enumerable: DescriptorField::Present(true),
        configurable: DescriptorField::Present(true),
        ..OrdinaryPropertyDescriptor::new()
    };

    let base = context.new_object().unwrap();
    for (name, value) in [("x", Value::Int(7)), ("default", Value::Int(8))] {
        let key = runtime.intern_property_key(name).unwrap();
        assert!(
            context
                .define_own_property(&base, &key, &data(value))
                .unwrap()
        );
    }
    let base_name = runtime.intern_property_key("base").unwrap();
    assert!(
        context
            .define_own_property(
                &global,
                &base_name,
                &data(Value::Object(base.try_clone().expect("duplicate root")))
            )
            .unwrap()
    );

    let Value::Object(method) = context
        .eval("(function(){ return this === base; })")
        .unwrap()
    else {
        panic!("method source did not produce a function");
    };
    let method_key = runtime.intern_property_key("m").unwrap();
    assert!(
        context
            .define_own_property(&base, &method_key, &data(Value::Object(method)))
            .unwrap()
    );

    let Value::Object(getter) = context.eval("(function(){ return this; })").unwrap() else {
        panic!("getter source did not produce a function");
    };
    let getter = runtime.as_callable(&getter).unwrap().unwrap();
    let getter_key = runtime.intern_property_key("receiver").unwrap();
    assert!(
        context
            .define_own_property(
                &base,
                &getter_key,
                &OrdinaryPropertyDescriptor {
                    get: DescriptorField::Present(AccessorValue::Callable(getter)),
                    set: DescriptorField::Present(AccessorValue::Undefined),
                    enumerable: DescriptorField::Present(true),
                    configurable: DescriptorField::Present(true),
                    ..OrdinaryPropertyDescriptor::new()
                },
            )
            .unwrap()
    );

    assert_eq!(context.eval("base.x").unwrap(), Value::Int(7));
    assert_eq!(context.eval("base['x']").unwrap(), Value::Int(7));
    assert_eq!(context.eval("base.default").unwrap(), Value::Int(8));
    assert_eq!(context.eval("base\n.x").unwrap(), Value::Int(7));
    assert_eq!(context.eval("base\n['x']").unwrap(), Value::Int(7));
    assert_script_true(&mut context, "base.receiver === base");
    assert_script_true(&mut context, "base.m()");
    assert_script_true(&mut context, "base['m']()");
    assert_script_true(&mut context, "((base.m))()");
    assert_eq!(context.eval("(0, base.m)()").unwrap(), Value::Bool(false));
    assert_eq!(
        context.eval("(true ? base.m : base.m)()").unwrap(),
        Value::Bool(false)
    );
    assert_eq!(
        context.eval("(true && base.m)()").unwrap(),
        Value::Bool(false)
    );

    let hint = runtime.intern_property_key("keyHint").unwrap();
    assert!(
        context
            .define_own_property(
                &global,
                &hint,
                &data(Value::String(JsString::from_static("none"))),
            )
            .unwrap()
    );
    let Value::Object(to_key) = context
        .eval("(function(hint){ keyHint = hint; return 'x'; })")
        .unwrap()
    else {
        panic!("ToPropertyKey source did not produce a function");
    };
    let key_object = context.new_object().unwrap();
    let to_primitive = PropertyKey::from(
        runtime
            .well_known_symbol(WellKnownSymbol::ToPrimitive)
            .expect("well-known symbol"),
    );
    assert!(
        context
            .define_own_property(&key_object, &to_primitive, &data(Value::Object(to_key)))
            .unwrap()
    );
    let key_name = runtime.intern_property_key("keyObject").unwrap();
    assert!(
        context
            .define_own_property(&global, &key_name, &data(Value::Object(key_object)),)
            .unwrap()
    );
    assert_eq!(context.eval("base[keyObject]").unwrap(), Value::Int(7));
    assert_eq!(
        context.eval("keyHint").unwrap(),
        Value::String(JsString::from_static("string"))
    );
    assert_eq!(
        context.eval("keyHint = 'none'").unwrap(),
        Value::String(JsString::from_static("none"))
    );
    assert!(matches!(
        context.eval("null[keyObject]"),
        Err(RuntimeError::Exception(_))
    ));
    assert_eq!(
        context.eval("keyHint").unwrap(),
        Value::String(JsString::from_static("none"))
    );

    assert_eq!(context.eval("'abc'.length").unwrap(), Value::Int(3));
    assert_eq!(
        context.eval("'abc'[1]").unwrap(),
        Value::String(JsString::from_static("b"))
    );
    assert!(matches!(
        context.eval("Function().toString()"),
        Ok(Value::String(_))
    ));
}

#[test]
fn discarded_binding_assignments_keep_their_semantics() {
    let (_, context) = test_context();
    let source = r#"
        (function () {
            var out = [];
            var o = {}, s, t;
            for (var i = 0; i < 3; i++) { s = o; t = s; }
            out.push(s === o && t === o);
            // Sloppy mapped arguments observe a discarded argument write.
            out.push((function (a) { a = 2; return arguments[0]; })(1));
            out.push((function (a) { 'use strict'; a = 2; return arguments[0]; })(1));
            out.push((function (a) { arguments[0] = 3; a = 4; return arguments[0] + a; })(1));
            // Captured locals and closure variables.
            var c, read = function () { return c; };
            c = o;
            out.push(read() === o);
            var write = function (v) { c = v; };
            write(5);
            out.push(c);
            // TDZ, const and immutable function-name writes still throw.
            try { (function () { x = 1; let x; })(); out.push('no'); }
            catch (e) { out.push(e.constructor.name); }
            try { (function () { const k = 1; k = 2; })(); out.push('no'); }
            catch (e) { out.push(e.constructor.name); }
            try { (function f() { 'use strict'; f = 1; })(); out.push('no'); }
            catch (e) { out.push(e.constructor.name); }
            out.push((function f() { f = 1; return typeof f; })());
            // An exception in the right-hand side leaves the old value.
            var kept = 'old';
            try { kept = (function () { throw 1; })(); } catch (e) {}
            out.push(kept);
            // Conditional right-hand sides join on the store.
            var r;
            for (var j = 0; j < 2; j++) { r = j ? 'b' : 'a'; }
            out.push(r);
            // Completion values of eval code.
            out.push(eval('let q; q = 7;'));
            out.push(eval('var e1 = 1; e1 = 8;'));
            return out.join(',');
        })()
    "#;
    assert_eq!(
        context.eval(source).unwrap(),
        Value::String(JsString::from_static(
            "true,2,1,8,true,5,ReferenceError,TypeError,TypeError,function,old,b,7,8"
        ))
    );
}

#[test]
fn compiles_precedence_directly_to_stack_bytecode() {
    assert_eq!(evaluate("1 + 2 * 3"), Value::Int(7));
    assert_eq!(evaluate("(1 + 2) * 3"), Value::Int(9));
}

#[test]
fn bitwise_operators_follow_quickjs_precedence_and_numeric_semantics() {
    assert_eq!(evaluate("~0"), Value::Int(-1));
    assert_eq!(evaluate("~4294967296"), Value::Int(-1));
    assert_eq!(evaluate("-1.9 & 3.7"), Value::Int(3));
    assert_eq!(evaluate("'7' ^ true"), Value::Int(6));
    assert_eq!(evaluate("1 | 2 ^ 3 & 4"), Value::Int(3));
    assert_eq!(evaluate("1 | 2 === 3"), Value::Int(1));
    assert_eq!(evaluate("null ?? 1 | 2"), Value::Int(3));
    assert_eq!(evaluate("0 || 1 | 2"), Value::Int(3));

    assert_eq!(evaluate("~0n"), Value::BigInt(JsBigInt::from(-1)));
    assert_eq!(evaluate("-1n ^ 255n"), Value::BigInt(JsBigInt::from(-256)));
    assert_eq!(
        evaluate("123456789012345678901234567890n & -1n"),
        Value::BigInt(JsBigInt::parse_js_string("123456789012345678901234567890").unwrap())
    );
}

#[test]
fn shift_operators_follow_quickjs_precedence_and_numeric_semantics() {
    assert_eq!(evaluate("1 << 3"), Value::Int(8));
    assert_eq!(evaluate("-8 >> 2"), Value::Int(-2));
    assert_eq!(evaluate("-1 >>> 0"), Value::Float(4_294_967_295.0));
    assert_eq!(evaluate("1 << 33"), Value::Int(2));
    assert_eq!(evaluate("1 << -1"), Value::Int(i32::MIN));
    assert_eq!(evaluate("4294967295 >> 0"), Value::Int(-1));
    assert_eq!(evaluate("1 + 2 << 3"), Value::Int(24));
    assert_eq!(evaluate("16 >> 1 + 1"), Value::Int(4));
    assert_eq!(evaluate("1 << 2 < 5"), Value::Bool(true));
    assert_eq!(evaluate("8 >> 1 & 3"), Value::Int(0));
    assert_eq!(evaluate("64 >> 2 >> 1"), Value::Int(8));
    assert_eq!(evaluate("1 ?? 2 << 3"), Value::Int(1));

    assert_eq!(
        evaluate("1n << 65n"),
        Value::BigInt(JsBigInt::parse_js_string("36893488147419103232").unwrap())
    );
    assert_eq!(evaluate("-8n >> 2n"), Value::BigInt(JsBigInt::from(-2)));
    assert_eq!(evaluate("8n << -1n"), Value::BigInt(JsBigInt::from(4)));
    assert_eq!(evaluate("8n >> -2n"), Value::BigInt(JsBigInt::from(32)));
}

#[test]
fn exponentiation_follows_quickjs_precedence_associativity_and_unary_rules() {
    assert_eq!(evaluate("2 ** 3 ** 2"), Value::Int(512));
    assert_eq!(evaluate("2 * 3 ** 2"), Value::Int(18));
    assert_eq!(evaluate("2 ** 3 * 4"), Value::Int(32));
    assert_eq!(evaluate("2 ** -2"), Value::Float(0.25));
    assert_eq!(evaluate("(-2) ** 2"), Value::Int(4));
    assert!(evaluate("(typeof 2) ** 2").as_number().unwrap().is_nan());

    assert_eq!(evaluate("0n ** 0n"), Value::BigInt(JsBigInt::one()));
    assert_eq!(evaluate("(-2n) ** 3n"), Value::BigInt(JsBigInt::from(-8)));
    assert_eq!(
        evaluate("2n ** 100n"),
        Value::BigInt(JsBigInt::parse_js_string("1267650600228229401496703205376").unwrap())
    );

    for source in [
        "-2 ** 2",
        "+2 ** 2",
        "!2 ** 2",
        "~2 ** 2",
        "typeof 2 ** 2",
        "void 2 ** 2",
        "delete Function ** 2",
        "2 ** -2 ** 3",
    ] {
        let error = compile_script_for_test(source).unwrap_err();
        assert_eq!(
            error.message(),
            "unparenthesized unary expression can't appear on the left-hand side of '**'",
            "source {source:?}"
        );
    }
}

#[test]
fn compiles_primitive_coercion_and_equality() {
    assert_eq!(
        evaluate("'answer: ' + 42"),
        Value::String(JsString::from_static("answer: 42"))
    );
    assert_eq!(evaluate("'42' == 42"), Value::Bool(true));
    assert_eq!(evaluate("'42' === 42"), Value::Bool(false));
}

#[test]
fn compiles_short_circuit_and_conditional_control_flow() {
    assert_eq!(evaluate("false && 42"), Value::Bool(false));
    assert_eq!(
        evaluate("'left' || 'right'"),
        Value::String(JsString::from_static("left"))
    );
    assert_eq!(evaluate("false ? 1 : 2"), Value::Int(2));
    assert!(compile_script_for_test("true ? 1, 2 : 3").is_err());
    assert_eq!(evaluate("true ? 1 : 2, 3"), Value::Int(3));
}

#[test]
fn relational_membership_uses_runtime_object_protocols() {
    assert_eq!(
        evaluate_in_context("'prototype' in Function"),
        Value::Bool(true)
    );
    assert_eq!(
        evaluate_in_context("'missingMembershipKey' in Function"),
        Value::Bool(false)
    );
    assert_eq!(
        evaluate_in_context("'toString' in Function"),
        Value::Bool(true)
    );
    assert_eq!(
        evaluate_in_context("Function instanceof Function"),
        Value::Bool(true)
    );
    assert_eq!(
        evaluate_in_context("(function(){}) instanceof Function"),
        Value::Bool(true)
    );
    assert_eq!(
        evaluate_in_context("1 instanceof Function"),
        Value::Bool(false)
    );
    assert_eq!(
        evaluate_in_context("(function(){}).bind(null) instanceof Function"),
        Value::Bool(true)
    );
    assert_eq!(
        evaluate_in_context(
            "(function(){ var target=function DeepTarget(){}; var bound=target; for(var i=0;i<512;i++) bound=bound.bind(null); return 1 instanceof bound; })()"
        ),
        Value::Bool(false)
    );
    assert_eq!(
        evaluate_in_context(
            "(function(){ var result=false; for((result='prototype' in Function);false;); return result; })()"
        ),
        Value::Bool(true)
    );
    assert_eq!(
        evaluate_in_context(
            "(function(){ var result=false; for(result=Function instanceof Function;false;); return result; })()"
        ),
        Value::Bool(true)
    );

    let (_, mut context) = test_context();
    drop(context
        .eval(
            "Function.membershipTrace=''; Function[Symbol.toPrimitive]=function(hint){ Function.membershipTrace+=hint; return 'prototype'; };",
        )
        .unwrap());
    assert!(matches!(
        context.eval("Function in (Function.membershipTrace+='R',1)"),
        Err(RuntimeError::Exception(_))
    ));
    assert_eq!(
        context.eval("Function.membershipTrace").unwrap(),
        Value::String(JsString::from_static("R"))
    );
    assert_script_true(&mut context, "Function in Function");
    assert_eq!(
        context.eval("Function.membershipTrace").unwrap(),
        Value::String(JsString::from_static("Rstring"))
    );
}

#[test]
fn object_literal_grammar_is_fail_closed_at_remaining_method_frontiers() {
    for source in [
        "({})",
        "({a:1,})",
        "({a})",
        "({let})",
        "({['x']:2})",
        "({...null})",
        "({__proto__:null,a:1})",
        "({a(){}})",
        "({a(...rest){return rest}})",
        "({a(value=1){}})",
        "({a({value}){}})",
        "({get(){}})",
        "({set(value){}})",
        "({[1](){}})",
        "({get a(){}})",
        "({set a(value){}})",
        "({set a(value=1){}})",
        "({set a({value}){}})",
        "({get ['a'](){}})",
        "({set [1](value,){}})",
        "({get get(){}})",
        "({set set(value){}})",
        "({*a(){}})",
        "({async a(){}})",
        "({async *a(){yield 1}})",
        "({get\nlineBreak(){},set\nlineBreak(value){}})",
        "({g\\u0065t(){},s\\u0065t(value){}})",
    ] {
        compile_script_for_test(source)
            .unwrap_or_else(|error| panic!("valid Object literal {source:?}: {error}"));
    }

    for source in [
        "({get a(value){}})",
        "({get a(value=1){}})",
        "({get a({value}){}})",
        "({get a(...rest){}})",
        "({set a(){}})",
        "({set a(...rest){}})",
        "({set a(left,right){}})",
        "({set a(left=1,right){}})",
        "({set a({left},right){}})",
        "({set a([left],right){}})",
        "({set a(value,value){}})",
    ] {
        assert_eq!(
            compile_script_for_test(source).unwrap_err().message(),
            "invalid number of arguments for getter or setter",
            "accessor arity did not match QuickJS for {source}"
        );
    }
    for source in ["({get a(1){}})", "({set a(1,2){}})"] {
        assert_eq!(
            compile_script_for_test(source).unwrap_err().message(),
            "missing formal parameter",
            "malformed parameters must fail before the accessor arity check for {source}"
        );
    }
    for source in [
        "({get a(){'use strict';public=42}})",
        "'use strict';({set a(value){public=42}})",
    ] {
        assert_eq!(
            compile_script_for_test(source).unwrap_err().message(),
            "unexpected token in expression: 'public'",
            "strict future-reserved references must remain SyntaxError for {source}"
        );
    }
    assert_eq!(
        compile_script_for_test("({a(value,value){}})")
            .unwrap_err()
            .message(),
        "duplicate argument names not allowed in this context"
    );
    assert_eq!(
        compile_script_for_test("({__proto__:null,__proto__:{}})")
            .unwrap_err()
            .message(),
        "duplicate __proto__ property name"
    );
    assert_eq!(
        compile_script_for_test("({get=1})").unwrap_err().message(),
        "expecting '}'"
    );
    assert_eq!(
        compile_script_for_test("({#private:1})")
            .unwrap_err()
            .message(),
        "invalid property name"
    );

    for (source, column) in [
        ("({#private: 1})", 3),
        ("({#private() {}})", 3),
        ("({*#private() {}})", 4),
        ("({get #private() {}})", 7),
        ("({set #private(value) {}})", 7),
        ("({async #private() {}})", 9),
        ("({async *#private() {}})", 10),
    ] {
        let error = compile_script_for_test(source).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Syntax, "{source:?}");
        assert_eq!(error.message(), "invalid property name", "{source:?}");
        let start = error
            .span()
            .expect("object-literal error lost its span")
            .start;
        assert_eq!((start.line, start.column), (1, column), "{source:?}");
    }
}

#[test]
fn object_literal_runtime_preserves_descriptors_proto_names_and_spread() {
    assert_eq!(
        evaluate_in_context(
            "(function(){var x=3;var o={2:'two',a:1,x,a:4};var d=Object.getOwnPropertyDescriptor(o,'a');return o[2]+'|'+o.x+'|'+o.a+'|'+d.writable+'|'+d.enumerable+'|'+d.configurable})()"
        ),
        Value::String(JsString::from_static("two|3|4|true|true|true"))
    );
    assert_eq!(
        evaluate_in_context(
            "(function(){var p={marker:7};var a={__proto__:p};var b={__proto__:1};var c={['__proto__']:9};return a.marker+'|'+Object.hasOwn(a,'__proto__')+'|'+(Object.getPrototypeOf(b)===Object.prototype)+'|'+c.__proto__})()"
        ),
        Value::String(JsString::from_static("7|false|true|9"))
    );
    assert_eq!(
        evaluate_in_context(
            "(function(){var s=Symbol('key');var a={[s]:function(){},plain:function(){}};return a[s].name+'|'+a.plain.name+'|'+Object.hasOwn({...\"ab\"},'0')})()"
        ),
        // CopyDataProperties converts a primitive source: `{..."ab"}` has
        // `0` and `1` (QUICKJS-SPEC-037).
        Value::String(JsString::from_static("[key]|plain|true"))
    );
}

#[test]
fn object_binding_declarations_cover_direct_and_loop_surfaces() {
    for (source, expected) in [
        (
            "(function(){var {fixed}={fixed:'v'};let {['computed']:computed}={computed:'l'};const {nested:{value}}={nested:{value:'c'}};return fixed+computed+value})()",
            "vlc",
        ),
        (
            "(function(){var result='';for(var {fixed}={fixed:'v'};;){result+=fixed;break}for(let {['computed']:computed}={computed:'l'};;){result+=computed;break}for(const {nested:{value}}={nested:{value:'c'}};;){result+=value;break}return result})()",
            "vlc",
        ),
        (
            "(function(){var result='';for(var {0:first} in {ab:1})result+=first;for(let {[1]:second} in {ab:1})result+=second;for(const {constructor:{name}} in {ab:1})result+=name;return result})()",
            "abString",
        ),
        (
            "(function(){var result='';for(var {fixed} of [{fixed:'v'}])result+=fixed;for(let {['computed']:computed} of [{computed:'l'}])result+=computed;for(const {nested:{value}} of [{nested:{value:'c'}}])result+=value;return result})()",
            "vlc",
        ),
    ] {
        assert_eq!(
            evaluate_in_context(source),
            Value::String(JsString::from_static(expected)),
            "{source}"
        );
    }
}

#[test]
fn throw_enforces_no_line_terminator_and_terminates() {
    compile_script_for_test("throw 9").unwrap();
    let err = compile_script_for_test("throw\n9").unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Syntax);
}

#[test]
fn catch_binding_conflicts_and_var_initializer_follow_quickjs() {
    for (source, keyword) in [("catch (e) {}", "catch"), ("finally {}", "finally")] {
        let error = compile_script_for_test(source).unwrap_err();
        assert_eq!(
            error.message(),
            format!("unexpected token in expression: '{keyword}'"),
            "{source}"
        );
    }
    let extra_catch = compile_script_for_test("try {} finally {} catch (e) {}").unwrap_err();
    assert_eq!(
        extra_catch.message(),
        "unexpected token in expression: 'catch'"
    );

    for source in [
        "try {} catch (e) { let e; }",
        "try {} catch (e) { function e(){} }",
    ] {
        let error = compile_script_for_test(source).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Syntax, "{source}");
        assert_eq!(
            error.message(),
            "invalid redefinition of lexical identifier",
            "{source}"
        );
    }
    compile_script_for_test("try {} catch (e) { { let e = 1; e; } }").unwrap();

    let source = "try { throw 1; } catch (e) { var e = e + 1; e; }";
    assert_eq!(evaluate_in_context(source), Value::Int(2));

    let strict_source = "\"use strict\"; try {} catch (eval) {}";
    let strict_error = compile_script_for_test(strict_source).unwrap_err();
    assert_eq!(
        strict_error.message(),
        "invalid variable name in strict mode"
    );
    assert_eq!(
        strict_error.span().unwrap().start.column,
        u32::try_from(strict_source.find(')').unwrap() + 1).unwrap()
    );
}

#[test]
fn script_finally_saves_and_normally_restores_eval_completion() {
    assert_eq!(
        evaluate_in_context("1; try { 2; } finally { 3; }"),
        Value::Int(2)
    );
    assert_eq!(
        evaluate_in_context("try { throw 1; } catch { 4; } finally { 5; }"),
        Value::Int(4)
    );
    assert_eq!(
        evaluate_in_context(
            "(function() { var x = 0; try { try { x = 1; return x + 2; } finally { x = 10; } } finally { x = 20; } })()"
        ),
        Value::Int(3)
    );
}

#[test]
fn with_statement_reports_inner_early_syntax_errors_before_backend_rejection() {
    // Strict mode still rejects `with` at the keyword itself.
    let strict_err = compile_script_for_test("\"use strict\"; with ({}) {}").unwrap_err();
    assert_eq!(strict_err.kind(), ErrorKind::Syntax);
    assert_eq!(strict_err.message(), "invalid keyword: with");

    // Sloppy mode must parse the header expression and body first so nested
    // syntax errors keep QuickJS's message and exact column before backend
    // lowering rejects unsupported `with` statements.
    for (source, expected_msg, expected_col) in [
        (
            "with (import()) {}",
            "unexpected token in expression: ')'",
            14,
        ),
        (
            "with ({}) new import('x');",
            "invalid use of 'import()'",
            22,
        ),
        (
            "with ({}) import(...a);",
            "unexpected token in expression: '...'",
            18,
        ),
        ("with ({}) import('a', 'b', 'c');", "expecting ')'", 28),
        ("with ({}) typeof import;", "expecting '('", 24),
    ] {
        let err = compile_script_for_test(source).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Syntax, "{source}");
        assert_eq!(err.message(), expected_msg, "{source}");
        assert_eq!(
            err.span().expect("error span").start.column,
            expected_col,
            "{source}"
        );
    }

    // Valid sloppy `with` (top-level or nested inside a function) parses cleanly
    // and is rejected by backend lowering with the standard SyntaxError.
    let (_runtime, context) = test_context();
    for source in [
        "with ({}) {}",
        "with ({}) { let x = 1; }",
        "function f() { with ({}) {} }",
    ] {
        let err = context.eval(source).unwrap_err();
        let RuntimeError::Exception(Value::Object(_)) = err else {
            panic!("expected SyntaxError exception for {source}, got {err:?}");
        };
        let compiled = compile_script_for_test(source);
        assert!(
            compiled.is_ok(),
            "parser should accept valid sloppy {source}"
        );
    }
}
