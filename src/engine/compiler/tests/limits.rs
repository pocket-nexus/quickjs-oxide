use super::*;

#[test]
fn quickjs_argument_slot_limit_uses_catchable_internal_error() {
    let parameters = std::iter::repeat_n("a", MAX_LOCAL_VARIABLES + 1)
        .collect::<Vec<_>>()
        .join(",");
    let source = format!("(function({parameters}) {{}})");
    let error = compile_script_for_test(&source).map(|_| ()).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::JsInternal);
    assert_eq!(error.message(), "too many arguments");

    let (runtime, context) = test_context();
    let Err(RuntimeError::Exception(Value::Object(error))) = context.compile(&source) else {
        panic!("argument overflow must materialize InternalError");
    };
    let name = runtime.intern_property_key("name").unwrap();
    let message = runtime.intern_property_key("message").unwrap();
    assert_eq!(
        context.get_property(&error, &name).unwrap(),
        Value::String(JsString::from_static("InternalError"))
    );
    assert_eq!(
        context.get_property(&error, &message).unwrap(),
        Value::String(JsString::from_static("too many arguments"))
    );
}

#[test]
fn quickjs_call_argument_boundary_materializes_stack_overflow() {
    let arguments = std::iter::repeat_n("0", MAX_CALL_ARGUMENTS)
        .collect::<Vec<_>>()
        .join(",");
    let source = format!("(function() {{}})({arguments})");
    let error = compile_script_for_test(&source).map(|_| ()).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::JsInternal);
    assert_eq!(error.message(), "stack overflow");

    let (runtime, context) = test_context();
    let Err(RuntimeError::Exception(Value::Object(error))) = context.compile(&source) else {
        panic!("bytecode stack overflow must materialize InternalError");
    };
    let name = runtime.intern_property_key("name").unwrap();
    let message = runtime.intern_property_key("message").unwrap();
    assert_eq!(
        context.get_property(&error, &name).unwrap(),
        Value::String(JsString::from_static("InternalError"))
    );
    assert_eq!(
        context.get_property(&error, &message).unwrap(),
        Value::String(JsString::from_static("stack overflow"))
    );

    let mut too_many = source.clone();
    let closing_parenthesis = too_many
        .rfind(')')
        .expect("generated call expression has a closing parenthesis");
    too_many.insert_str(closing_parenthesis, ",0");
    let error = compile_script_for_test(&too_many).map(|_| ()).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Syntax);
    assert_eq!(error.message(), "Too many call arguments");

    let unreachable = format!("(function(){{ return 1; {source}; }})");
    compile_script_for_test(&unreachable).unwrap();

    let mut fixed_then_spread = source;
    let closing_parenthesis = fixed_then_spread
        .rfind(')')
        .expect("generated call expression has a closing parenthesis");
    fixed_then_spread.insert_str(closing_parenthesis, ",...[]");
    let error = compile_script_for_test(&fixed_then_spread)
        .map(|_| ())
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Syntax);
    assert_eq!(error.message(), "Too many call arguments");
}

#[test]
fn quickjs_template_stack_overflow_is_deferred_until_after_parsing() {
    let largest_valid = "${0}".repeat(MAX_BYTECODE_STACK - 2);
    let tree = compile_script_for_test(&format!("`{largest_valid}`")).unwrap();
    assert_eq!(tree.func(0).max_compat_stack, MAX_BYTECODE_STACK as u16);

    let substitutions = "${0}".repeat(MAX_BYTECODE_STACK - 1);
    let source = format!("`{substitutions}`");
    let error = compile_script_for_test(&source).map(|_| ()).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::JsInternal);
    assert_eq!(error.message(), "stack overflow");

    let later_lexical_error = format!("{source}; \"unterminated");
    let error = compile_script_for_test(&later_lexical_error)
        .map(|_| ())
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Syntax);
    assert_eq!(error.message(), "unexpected end of string");

    let later_parser_error = format!("{source} 0");
    let error = compile_script_for_test(&later_parser_error)
        .map(|_| ())
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Syntax);
    assert_eq!(error.message(), "expecting ';'");

    let unreachable = format!("(function(){{ return 1; {source}; }})");
    compile_script_for_test(&unreachable).unwrap();

    let wrapped_substitutions = "${0}".repeat(usize::from(u16::MAX) + 1);
    let wrapped = format!("`{wrapped_substitutions}`");
    let error = compile_script_for_test(&wrapped).map(|_| ()).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::JsInternal);
    assert_eq!(error.message(), "stack overflow");
    let unreachable = format!("(function(){{ return 1; {wrapped}; }})");
    compile_script_for_test(&unreachable).unwrap();
}

#[test]
fn quickjs_closure_slot_limit_is_65534_and_uses_internal_error() {
    let span = Span::new(Position::new(0, 1, 1), Position::new(0, 1, 1));
    let mut names = NameTable::new();
    let mut function = HirFunction::new(
        None,
        FunctionKind::Ordinary,
        FunctionSourceInfo {
            span,
            definition: SourceOffset::try_from_usize(0).unwrap(),
            range: None,
        },
        FunctionHirOptions {
            function_name: None,
            private_name_binding: false,
            class_constructor: false,
            derived_class_constructor: false,
            parameters: Vec::new(),
            defined_argument_count: 0,
            has_simple_parameter_list: true,
            rest_parameter: None,
            strict: false,
            super_capabilities: SuperCapabilities::NONE,
        },
        &mut names,
    )
    .unwrap();
    function.closure_variables = (0..MAX_LOCAL_VARIABLES - 1)
        .map(|index| ClosureVariable {
            source: ClosureSource::ParentLocal(
                u16::try_from(index).expect("test index is below the QuickJS slot limit"),
            ),
            name: ClosureVariableName::None,
            is_lexical: false,
            is_const: false,
            kind: ClosureVariableKind::Normal,
        })
        .collect();

    assert_eq!(
        ensure_closure_variable(
            &mut function,
            ClosureVariable {
                source: ClosureSource::ParentArgument(0),
                name: ClosureVariableName::None,
                is_lexical: false,
                is_const: false,
                kind: ClosureVariableKind::Normal,
            },
        )
        .unwrap(),
        65_533
    );
    let error = ensure_closure_variable(
        &mut function,
        ClosureVariable {
            source: ClosureSource::ParentArgument(1),
            name: ClosureVariableName::None,
            is_lexical: false,
            is_const: false,
            kind: ClosureVariableKind::Normal,
        },
    )
    .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::JsInternal);
    assert_eq!(error.message(), "too many closure variables");
}

#[test]
fn quickjs_outer_live_values_count_toward_bytecode_stack_limit() {
    let template = |n: usize| format!("`{}`", "${0}".repeat(n));
    let assert_boundary = |make_source: &dyn Fn(usize) -> String, max_ok: usize| {
        let ok_source = make_source(max_ok);
        let tree = compile_script_for_test(&ok_source)
            .unwrap_or_else(|e| panic!("expected ok at n={max_ok}: {e:?}"));
        assert_eq!(
            tree.func(1).max_compat_stack,
            MAX_BYTECODE_STACK as u16,
            "expected exact peak at n={max_ok}"
        );
        let (_, context) = test_context();
        context
            .compile(&ok_source)
            .unwrap_or_else(|e| panic!("public compile failed at n={max_ok}: {e:?}"));

        let overflow_source = make_source(max_ok + 1);
        let error = compile_script_for_test(&overflow_source)
            .map(|_| ())
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::JsInternal);
        assert_eq!(error.message(), "stack overflow");
        let (runtime, context) = test_context();
        let Err(RuntimeError::Exception(Value::Object(exc))) = context.compile(&overflow_source)
        else {
            panic!(
                "public compile must materialize InternalError at n={}",
                max_ok + 1
            );
        };
        let name = runtime.intern_property_key("name").unwrap();
        let message = runtime.intern_property_key("message").unwrap();
        assert_eq!(
            context.get_property(&exc, &name).unwrap(),
            Value::String(JsString::from_static("InternalError"))
        );
        assert_eq!(
            context.get_property(&exc, &message).unwrap(),
            Value::String(JsString::from_static("stack overflow"))
        );
    };

    // f(0, T): callee (1) + arg0 (1) + template (2 + n) = n + 4
    assert_boundary(
        &|n| format!("function test(f) {{ return f(0, {}); }}", template(n)),
        MAX_BYTECODE_STACK - 4,
    );
    // o.m(0, T): recv (1) + callee (1) + arg0 (1) + template (2 + n) = n + 5
    assert_boundary(
        &|n| format!("function test(o) {{ return o.m(0, {}); }}", template(n)),
        MAX_BYTECODE_STACK - 5,
    );
    // new F(0, T): callee (1) + new.target (1) + arg0 (1) + template (2 + n) = n + 5
    assert_boundary(
        &|n| format!("function test(F) {{ return new F(0, {}); }}", template(n)),
        MAX_BYTECODE_STACK - 5,
    );
    // [0, 1, T]: elem0 (1) + elem1 (1) + template (2 + n) = n + 4
    assert_boundary(
        &|n| format!("function test() {{ return [0, 1, {}]; }}", template(n)),
        MAX_BYTECODE_STACK - 4,
    );
    // f(0, g(0, T)): outer (2) + inner (2) + template (2 + n) = n + 6
    assert_boundary(
        &|n| {
            format!(
                "function test(f, g) {{ return f(0, g(0, {})); }}",
                template(n)
            )
        },
        MAX_BYTECODE_STACK - 6,
    );
    // o[T]: obj (1) + template (2 + n) = n + 3
    assert_boundary(
        &|n| format!("function test(o) {{ return o[{}]; }}", template(n)),
        MAX_BYTECODE_STACK - 3,
    );
    // { [0]: T }: obj (1) + key (1) + template (2 + n) = n + 4
    assert_boundary(
        &|n| format!("function test() {{ return {{ [0]: {} }}; }}", template(n)),
        MAX_BYTECODE_STACK - 4,
    );

    // Unreachable nested overflow must still be ignored (matches QuickJS reachability).
    let overflow_t = template(MAX_BYTECODE_STACK - 3);
    let unreachable = format!("function test(f) {{ return 1; f(0, {overflow_t}); }}");
    compile_script_for_test(&unreachable).unwrap();
    let (_, context) = test_context();
    context.compile(&unreachable).unwrap();

    // Subsequent syntax error must still win over deferred stack-limit validation.
    let trailing_syntax = format!("function test(f) {{ return f(0, {overflow_t}); }} function (");
    let error = compile_script_for_test(&trailing_syntax)
        .map(|_| ())
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Syntax);
    assert_eq!(error.message(), "function name expected");
}

#[test]
fn quickjs_class_field_rhs_counts_this_and_computed_key_toward_stack_limit() {
    let template = |n: usize| format!("`{}`", "${0}".repeat(n));
    let assert_class_field_boundary = |make_source: &dyn Fn(usize) -> String, max_ok: usize| {
        let ok_source = make_source(max_ok);
        let tree = compile_script_for_test(&ok_source)
            .unwrap_or_else(|e| panic!("expected ok at n={max_ok}: {e:?}"));
        let init_peak = tree
            .functions
            .iter()
            .flatten()
            .filter(|f| f.class_initializer_kind.is_some())
            .map(|f| f.max_compat_stack)
            .max()
            .expect("expected class initializer function");
        assert_eq!(
            init_peak, MAX_BYTECODE_STACK as u16,
            "expected exact class-initializer peak at n={max_ok}"
        );
        let (_, context) = test_context();
        context
            .compile(&ok_source)
            .unwrap_or_else(|e| panic!("public compile failed at n={max_ok}: {e:?}"));

        let overflow_source = make_source(max_ok + 1);
        let error = compile_script_for_test(&overflow_source)
            .map(|_| ())
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::JsInternal);
        assert_eq!(error.message(), "stack overflow");

        let (runtime, context) = test_context();
        let Err(RuntimeError::Exception(Value::Object(exc))) = context.compile(&overflow_source)
        else {
            panic!(
                "public compile must materialize InternalError at n={}",
                max_ok + 1
            );
        };
        let name = runtime.intern_property_key("name").unwrap();
        let message = runtime.intern_property_key("message").unwrap();
        assert_eq!(
            context.get_property(&exc, &name).unwrap(),
            Value::String(JsString::from_static("InternalError"))
        );
        assert_eq!(
            context.get_property(&exc, &message).unwrap(),
            Value::String(JsString::from_static("stack overflow"))
        );
    };

    // Public fixed & private field initializers hold `this` (1) + template (2 + n) = n + 3 -> max n = 65531.
    assert_class_field_boundary(
        &|n| format!("function w() {{ class C {{ x = {}; }} }}", template(n)),
        MAX_BYTECODE_STACK - 3,
    );
    assert_class_field_boundary(
        &|n| {
            format!(
                "function w() {{ class C {{ static x = {}; }} }}",
                template(n)
            )
        },
        MAX_BYTECODE_STACK - 3,
    );
    assert_class_field_boundary(
        &|n| format!("function w() {{ class C {{ #x = {}; }} }}", template(n)),
        MAX_BYTECODE_STACK - 3,
    );
    assert_class_field_boundary(
        &|n| {
            format!(
                "function w() {{ class C {{ static #x = {}; }} }}",
                template(n)
            )
        },
        MAX_BYTECODE_STACK - 3,
    );

    // Computed field initializers hold `this` (1) + hidden key (1) + template (2 + n) = n + 4 -> max n = 65530.
    assert_class_field_boundary(
        &|n| format!("function w() {{ class C {{ [0] = {}; }} }}", template(n)),
        MAX_BYTECODE_STACK - 4,
    );
    assert_class_field_boundary(
        &|n| {
            format!(
                "function w() {{ class C {{ static [0] = {}; }} }}",
                template(n)
            )
        },
        MAX_BYTECODE_STACK - 4,
    );
}
