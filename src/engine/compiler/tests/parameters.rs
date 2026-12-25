use super::*;
use crate::engine::compiler::destructuring::ParenthesizedParameterScan;
use crate::engine::compiler::lexer::Lexer;
use crate::engine::compiler::parser::builder::FunctionBuilder;
use crate::engine::compiler::parser::context::{InMode, ModuleDeclarationExport};

#[test]
fn parameter_binding_patterns_execute_across_sync_function_forms() {
    assert_eq!(
        evaluate_in_context(
            r#"(function(){
                var out=[];
                function declaration([a],{b}){return a+b}
                out.push(declaration([40],{b:2}));
                out.push((function([a]){return a+2})([40]));
                out.push((([a])=>a+2)([40]));
                out.push(({base:40,method([a]){return this.base+a}}).method([2]));
                out.push(Function('[a]','return a+2')([40]));
                var assigned;
                var setter={set value([a]){assigned=a}};
                setter.value=[42];
                out.push(assigned);
                return out.join('|');
            })()"#,
        ),
        Value::String(JsString::from_static("42|42|42|42|42|42"))
    );

    assert_eq!(
        evaluate_in_context(
            r#"(function([a,,[b,...tail]],{x:y,[String('z')]:z,...rest}){
                return a+'|'+b+'|'+tail.join(',')+'|'+y+'|'+z+'|'+rest.extra;
            })([1,0,[2,3,4]],{x:5,z:6,extra:7})"#,
        ),
        Value::String(JsString::from_static("1|2|3,4|5|6|7"))
    );

    assert_eq!(
        evaluate_in_context(
            r#"(function(...[a,b]){
                return a+b+'|'+arguments.length+'|'+(function(...[]){}).length+'|'+
                    (function(...{}){}).length+'|'+(function(...[[]]){}).length+'|'+
                    (function(...[,]){}).length+'|'+(function(...[x]){}).length+'|'+
                    (function(...{x}){}).length+'|'+(function(...[]){var x}).length+'|'+
                    (function(...[]){return arguments}).length+'|'+
                    (function(...[]){return this}).length+'|'+
                    (function(...[]){return new.target}).length+'|'+
                    (function(...[]){return function(){return this}}).length+'|'+
                    (function(...[]){return ()=>this}).length+'|'+
                    (function named(...[]){return named}).length+'|'+
                    (function(x,...[]){}).length+'|'+(function(x,...[y]){}).length+'|'+
                    (function mixed([x],...rest){return x+rest[0]+'|'+mixed.length})([40],2);
            })(40,2)"#,
        ),
        Value::String(JsString::from_static(
            "42|2|0|0|0|0|1|1|1|1|1|1|0|1|1|2|2|42|1"
        ))
    );
}

#[test]
fn parameter_binding_patterns_follow_quickjs_scope_arguments_and_hoist_order() {
    assert_eq!(
        evaluate_in_context(
            r#"(function(){
                var results=[];
                results.push((function([a]){
                    arguments[0]=[9];
                    a=7;
                    return a+'|'+arguments[0][0];
                })([1]));
                results.push((function([a]){var a;return a})([42]));
                results.push((function([a]){
                    function a(){return 42}
                    return typeof a+'|'+a();
                })([1]));
                var key='outer';
                results.push((function({[String(key)]:value}){
                    var key='body';
                    return value;
                })({undefined:42,outer:1}));
                var lexical='outer';
                results.push((function({[lexical]:value}){
                    let lexical='body';
                    return value;
                })({outer:42}));
                results.push((function({[eval('"key"')]:value}){
                    return value;
                })({key:42}));
                results.push((function({[arguments]:arguments}){
                    return arguments;
                })({undefined:1,"[object Arguments]":42}));
                results.push((function({[(()=>eval('typeof key'))()]:value}){
                    var key='body';
                    return value;
                })({undefined:42}));
                results.push((function(){
                    return (([a])=>a+arguments[1])([40]);
                })(0,2));
                return results.join(';');
            })()"#,
        ),
        Value::String(JsString::from_static(
            "7|9;42;function|42;42;42;42;42;42;42"
        ))
    );

    assert_eq!(
        evaluate_in_context(
            r#"(function(){
                var saved;
                function capture(fn){saved=fn;return 'undefined'}
                return (function({[capture(()=>key)]:value}){
                    var key='body';
                    return value+'|'+saved();
                })({undefined:42});
            })()"#,
        ),
        Value::String(JsString::from_static("42|body"))
    );
}

#[test]
fn parameter_assignment_prescan_retains_quickjs_bits_at_the_depth_bound() {
    let source = format!(
        "(a={}class Nested{{}}{},b=1)",
        "(".repeat(260),
        ")".repeat(260)
    );
    let mut lexer = Lexer::new(&source);
    let first = lexer.next_token().unwrap();
    let source_span = first.span;
    let mut names = NameTable::new();
    let root = FunctionBuilder::new(
        None,
        FunctionKind::Script,
        FunctionSourceInfo {
            span: source_span,
            definition: SourceOffset::try_from_usize(0).unwrap(),
            range: None,
        },
        FunctionHirOptions {
            function_name: Some(names.intern("<scan-test>")),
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
    let parser = Parser {
        token_context: (
            lexer.context(),
            crate::engine::compiler::lexer::LexicalGoal::Div,
        ),
        lexer,
        token: first,
        previous_end: None,
        current_function: 0,
        in_mode: InMode::Allow,
        functions: vec![root],
        names,
        module: None,
        in_module: false,
        parse_mode: crate::engine::compiler::parser::context::ParseMode::Full,
        single_skip: None,
        module_declaration_export: ModuleDeclarationExport::None,
        module_declaration_export_target: None,
        anonymous_function_definition: None,
        pending_unsupported: None,
        lookahead: Default::default(),
        stack_guard: crate::engine::compiler::stack_guard::ParserStackGuard::new(),
    };

    assert_eq!(
        parser.parenthesized_parameter_scan(),
        Some(ParenthesizedParameterScan {
            has_assignment: true,
            bound_name_count: Some(2),
        })
    );
}

fn lookahead_test_parser(source: &str) -> Parser<'_> {
    let mut lexer = Lexer::new(source);
    let first = lexer.next_token().unwrap();
    let source_span = first.span;
    let mut names = NameTable::new();
    let root = FunctionBuilder::new(
        None,
        FunctionKind::Script,
        FunctionSourceInfo {
            span: source_span,
            definition: SourceOffset::try_from_usize(0).unwrap(),
            range: None,
        },
        FunctionHirOptions {
            function_name: Some(names.intern("<lookahead-test>")),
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
    Parser {
        token_context: (
            lexer.context(),
            crate::engine::compiler::lexer::LexicalGoal::Div,
        ),
        lexer,
        token: first,
        previous_end: None,
        current_function: 0,
        in_mode: InMode::Allow,
        functions: vec![root],
        names,
        module: None,
        in_module: false,
        parse_mode: crate::engine::compiler::parser::context::ParseMode::Full,
        single_skip: None,
        module_declaration_export: ModuleDeclarationExport::None,
        module_declaration_export_target: None,
        anonymous_function_definition: None,
        pending_unsupported: None,
        lookahead: Default::default(),
        stack_guard: crate::engine::compiler::stack_guard::ParserStackGuard::new(),
    }
}

#[test]
fn lookahead_probe_cache_reuses_parameter_scans() {
    let parser = lookahead_test_parser("(a = 1, b = 2)");
    let first = parser.parenthesized_parameter_scan();
    let entries = parser.lookahead_entry_count();
    assert!(entries > 0);
    assert_eq!(first, parser.parenthesized_parameter_scan());
    assert_eq!(parser.lookahead_entry_count(), entries);
}

#[test]
fn lookahead_probe_cache_drops_the_invalidated_context_window() {
    use crate::engine::compiler::lexer::LexContext;

    let mut parser = lookahead_test_parser("(a = 1, b = 2)");
    assert!(parser.parenthesized_parameter_scan().is_some());
    let entries = parser.lookahead_entry_count();
    assert!(entries > 1);
    parser.set_future_lex_context(LexContext {
        async_function: true,
        ..LexContext::default()
    });
    assert!(parser.lookahead_entry_count() < entries);
}

#[test]
fn lookahead_cache_serves_the_commit_path() {
    use crate::engine::compiler::lexer::LexContext;
    use crate::engine::compiler::lexer::LexicalGoal;
    use crate::engine::compiler::lexer::Token;
    use crate::engine::compiler::lexer::TokenKind;

    let mut parser = lookahead_test_parser("alpha beta");
    let sentinel = Token {
        kind: TokenKind::RawAscii(b'@'),
        span: parser.current().span,
        line_terminator_before: false,
    };
    let start = parser.current().span.end.byte_offset;
    parser.lookahead_insert(start, LexicalGoal::Div, LexContext::default(), sentinel);
    parser.advance_with_goal(LexicalGoal::Div).unwrap();
    assert_eq!(parser.current().kind, TokenKind::RawAscii(b'@'));
}

#[test]
fn committed_lookahead_selects_the_exact_goal_and_context_at_one_offset() {
    use crate::engine::compiler::lexer::{LexContext, LexicalGoal, Token, TokenKind};

    let mut parser = lookahead_test_parser("alpha /x/g tail");
    let strict = LexContext {
        strict: true,
        ..LexContext::default()
    };
    parser.set_future_lex_context(strict);
    let start = parser.current().span.end.byte_offset;
    let regexp = parser
        .lexer
        .clone()
        .next_token_with_goal(LexicalGoal::RegExp)
        .unwrap();
    let wrong = Token {
        kind: TokenKind::RawAscii(b'@'),
        ..regexp
    };
    parser.lookahead_insert(start, LexicalGoal::Div, strict, wrong);
    parser.lookahead_insert(start, LexicalGoal::RegExp, LexContext::default(), wrong);
    parser.lookahead_insert(start, LexicalGoal::RegExp, strict, regexp);
    parser.advance_with_goal(LexicalGoal::RegExp).unwrap();
    assert_eq!(*parser.current(), regexp);
    parser.advance().unwrap();
    assert!(matches!(
        parser.current().kind,
        TokenKind::Identifier(identifier) if identifier.raw == "tail"
    ));
}

#[test]
fn current_token_context_is_distinct_from_future_scan_context() {
    use crate::engine::compiler::lexer::{Keyword, LexContext, TokenKind};
    let mut parser = lookahead_test_parser("yield yield");
    let generator = LexContext {
        generator: true,
        ..LexContext::default()
    };
    parser.set_future_lex_context(generator);
    assert!(matches!(parser.current().kind, TokenKind::Identifier(_)));
    parser.relex_current_with_context(generator).unwrap();
    assert!(matches!(
        parser.current().kind,
        TokenKind::Keyword(Keyword::Yield)
    ));
    parser
        .relex_current_with_context(LexContext::default())
        .unwrap();
    assert!(matches!(parser.current().kind, TokenKind::Identifier(_)));
    parser.set_future_lex_context(generator);
    parser.advance().unwrap();
    assert!(matches!(
        parser.current().kind,
        TokenKind::Keyword(Keyword::Yield)
    ));
}

#[test]
fn nested_arrow_probe_summaries_respect_regexp_newlines_context_and_depth() {
    use crate::engine::compiler::arrow::ArrowHead;
    use crate::engine::compiler::lexer::LexContext;
    let source = "(x, (a = /\\)/) => a, (b)\n=> b)";
    let mut parser = lookahead_test_parser(source);
    let inner = source.find("(a").unwrap();
    assert_eq!(parser.arrow_head_ahead(), None);
    assert_eq!(parser.cached_parenthesized_arrow(inner), Some(true));
    assert_eq!(
        parser.cached_parenthesized_arrow(source.find("(b)").unwrap()),
        Some(false)
    );
    for _ in 0..3 {
        parser.advance().unwrap();
    }
    assert_eq!(parser.arrow_head_ahead(), Some(ArrowHead::Parenthesized));
    parser.set_future_lex_context(LexContext {
        generator: true,
        ..LexContext::default()
    });
    assert_eq!(parser.cached_parenthesized_arrow(inner), None);

    let deep = format!("{}0{}", "(x, ".repeat(256), ")".repeat(256));
    let parser = lookahead_test_parser(&deep);
    assert_eq!(parser.arrow_head_ahead(), None);
    assert_eq!(parser.cached_parenthesized_arrow(0), None);
}

#[test]
fn arrow_probe_declines_at_a_first_token_no_parameter_list_starts_with() {
    for source in [
        "(function () { x => x; (y) => y })",
        "(0, f)()",
        "(`t`)",
        "(!a)",
        "(this)",
    ] {
        let parser = lookahead_test_parser(source);
        assert_eq!(parser.arrow_head_ahead(), None, "{source}");
        assert_eq!(parser.cached_parenthesized_arrow(0), None, "{source}");
        assert!(
            parser.lookahead.borrow().declined_arrow.is_some(),
            "{source}"
        );
    }
    for source in [
        "(a) => a",
        "([a]) => a",
        "({a}) => a",
        "(...a) => a",
        "() => 0",
    ] {
        let parser = lookahead_test_parser(source);
        assert!(parser.arrow_head_ahead().is_some(), "{source}");
        assert!(
            parser.lookahead.borrow().declined_arrow.is_none(),
            "{source}"
        );
    }
}

#[test]
fn ascii_arrow_rejection_defers_comments_and_unicode_to_the_lexer() {
    use crate::engine::compiler::arrow::ArrowHead;
    for (trivia, expected) in [
        ("", true),
        (" \t\u{b}\u{c}", true),
        ("\n", false),
        ("/* ordinary */", true),
        ("/*\u{2028}*/", false),
        ("\u{a0}", true),
        ("\u{2029}", false),
        ("<!-- comment\n", false),
    ] {
        let source = format!("name{trivia}=> name");
        let parser = lookahead_test_parser(&source);
        assert_eq!(
            parser.arrow_head_ahead(),
            expected.then_some(ArrowHead::Identifier),
            "{source:?}"
        );
    }
    for source in [
        "name.member",
        "name()",
        "name == value",
        "name /= 2",
        "name --",
        "name / 2",
    ] {
        assert_eq!(
            lookahead_test_parser(source).arrow_head_ahead(),
            None,
            "{source}"
        );
    }
}

#[test]
fn parameter_expression_binding_patterns_match_quickjs_scope_copy_and_length_quirks() {
    assert_eq!(
        evaluate_in_context(
            "(function(){var key='outer';return (function({[String(key)]:value},[x=1]){var key='body';return value})({outer:42,undefined:1},[])})()",
        ),
        Value::Int(42)
    );
    assert_eq!(
        evaluate_in_context("(function([a],b=(a=5)){return a})([1])"),
        Value::Int(5)
    );
    assert_eq!(
        evaluate_in_context(
            "(function(){var saved;var body=(function([a],f=(saved=()=>a)){var read=()=>a;a=2;return read})([1]);return body()+'|'+saved()})()",
        ),
        Value::String(JsString::from_static("2|1"))
    );
    assert_eq!(
        evaluate_in_context(
            "[(function([a=1],b){}).length,(function([a]=[1],b){}).length,(function(a,[b=1],c){}).length,(function(a,[b]=[1],c){}).length,(function(a,...[b=1]){}).length,(function(a=1,...[b]){}).length].join('|')",
        ),
        Value::String(JsString::from_static("2|0|3|1|2|0"))
    );
    assert_eq!(
        evaluate_in_context(
            "(function(){var source={};return (function({}=source){var source=null;return 42})()})()",
        ),
        Value::Int(42)
    );
    assert_eq!(
        evaluate_in_context(
            "(function(){return (function(...[a]=[99]){return String(a)} )()+'|'+(function(...[a]=[99]){return a})(42)+'|'+(function(...[a]=[99]){}).length})()",
        ),
        Value::String(JsString::from_static("undefined|42|0"))
    );
    assert_eq!(
        evaluate_in_context(
            "(function(){var out;({set value([a]=[42]){out=a}}).value=undefined;return out})()",
        ),
        Value::Int(42)
    );
}

#[test]
fn parameter_expression_binding_patterns_compose_identifier_rest_across_surfaces() {
    assert_eq!(
        evaluate_in_context(
            r#"(function(){
                function ordinary([a=1],...rest){return a+'|'+rest.join(',')}
                var arrow=([a=1],...rest)=>a+'|'+rest.join(',');
                var object={method([a=1],...rest){return a+'|'+rest.join(',')}};
                return ordinary([],2,3)+';'+arrow([],2,3)+';'+object.method([],2,3);
            })()"#,
        ),
        Value::String(JsString::from_static("1|2,3;1|2,3;1|2,3"))
    );
    assert_eq!(
        evaluate_in_context(
            r#"(function(){
                function ordinary([a]=[1],...rest){return a+'|'+rest.join(',')}
                var arrow=([a]=[1],...rest)=>a+'|'+rest.join(',');
                var object={method([a]=[1],...rest){return a+'|'+rest.join(',')}};
                return ordinary(undefined,2,3)+';'+arrow(undefined,2,3)+';'+
                    object.method(undefined,2,3);
            })()"#,
        ),
        Value::String(JsString::from_static("1|2,3;1|2,3;1|2,3"))
    );
    assert_eq!(
        evaluate_in_context(
            r#"(function(){
                function later([a],b=1,...rest){return a+'|'+b+'|'+rest.join(',')}
                function earlier(a=0,[b],...rest){return a+'|'+b+'|'+rest.join(',')}
                function empty({},b=1,...rest){return b+'|'+rest.join(',')}
                return later([40],undefined,2,3)+';'+earlier(undefined,[40],2,3)+';'+
                    empty({},undefined,2,3);
            })()"#,
        ),
        Value::String(JsString::from_static("40|1|2,3;0|40|2,3;1|2,3"))
    );
}

#[test]
fn parameter_expression_binding_cells_and_body_copies_survive_gc_independently() {
    let (runtime, context) = test_context();
    drop(context
        .eval(
            "var initializerRead,bodyRead;bodyRead=(function([a],f=(initializerRead=()=>a)){var read=()=>a;a=2;return read})([1])",
        )
        .unwrap());
    runtime.run_gc().unwrap();
    assert_eq!(
        context.eval("bodyRead()+'|'+initializerRead()").unwrap(),
        Value::String(JsString::from_static("2|1"))
    );
}

#[test]
fn identifier_rest_parameters_execute_across_sync_function_forms() {
    assert_eq!(
        evaluate_in_context(
            r#"(function(){
                function ordinary(left,...rest){
                    return left+'|'+rest.length+'|'+rest[0]+'|'+rest[1]+'|'+Array.isArray(rest);
                }
                var arrow=(left,...rest)=>left+'|'+rest.length+'|'+rest[0]+'|'+rest[1];
                var object={base:40,method(left,...rest){
                    return this.base+'|'+left+'|'+rest.length+'|'+rest[0]+'|'+rest[1];
                }};
                var dynamic=Function('left','...rest','return left+rest[0]+rest[1]');
                return ordinary(40,1,2)+';'+arrow(40,1,2)+';'+object.method(1,1,2)+';'+
                    dynamic(40,1,1)+';'+ordinary.length+'|'+arrow.length+'|'+
                    object.method.length+'|'+dynamic.length;
            })()"#,
        ),
        Value::String(JsString::from_static(
            "40|2|1|2|true;40|2|1|2;40|1|2|1|2;42;1|1|1|1"
        ))
    );

    assert_eq!(
        evaluate_in_context(
            r#"(function(left,...rest){
                arguments[0]=7;
                arguments[1]=8;
                var first=left+'|'+rest[0];
                left=9;
                rest[0]=10;
                return first+'|'+left+'|'+rest[0]+'|'+arguments[0]+'|'+arguments[1];
            })(1,2)"#,
        ),
        Value::String(JsString::from_static("1|2|9|10|7|8"))
    );

    assert_eq!(
        evaluate_in_context(
            r#"(function(){
                var retained=(function(...rest){var rest;return Array.isArray(rest)+'|'+rest.length})();
                var hoisted=(function(...rest){function rest(){return 42}return typeof rest+'|'+rest()})();
                var capture=(function(...rest){return function(){return rest[0]+rest[1]}})(40,2);
                return retained+';'+hoisted+';'+capture();
            })()"#,
        ),
        Value::String(JsString::from_static("true|0;function|42;42"))
    );
}

#[test]
fn identifier_default_parameters_execute_across_sync_function_forms() {
    assert_eq!(
        evaluate_in_context(
            r#"(function(){
                function ordinary(a=40,b=a+2){return b}
                var arrow=(a=40,b=a+2)=>b;
                var object={base:40,method(a=this.base,b=a+2){return b}};
                var dynamic=Function('a=40','b=a+2','return b');
                return ordinary()+'|'+arrow()+'|'+object.method()+'|'+dynamic()+'|'+
                    ordinary.length+'|'+arrow.length+'|'+object.method.length+'|'+dynamic.length;
            })()"#,
        ),
        Value::String(JsString::from_static("42|42|42|42|0|0|0|0"))
    );
}

#[test]
fn identifier_default_parameter_environment_matches_quickjs_tdz_and_body_split() {
    let (runtime, mut context) = test_context();
    for source in [
        "(function(a=b,b=2){return a})()",
        "(function(a=a){return a})()",
        "((a=b,b=2)=>a)()",
        "({method(a=a){return a}}).method()",
    ] {
        let (name, _) = evaluate_error(&runtime, &mut context, source);
        assert_eq!(name, JsString::from_static("ReferenceError"), "{source}");
    }

    assert_eq!(
        evaluate_in_context(
            r#"(function(){
                var read;
                function f(a=1,b=(read=function(){return a},0)){
                    a=2;
                    return a+'|'+read();
                }
                return f();
            })()"#,
        ),
        // Pinned QuickJS keeps body reads on the raw argument slot while the
        // initializer closure retains the lexical parameter cell.
        Value::String(JsString::from_static("2|1"))
    );
}

#[test]
fn identifier_default_parameter_uses_private_function_name_before_body_shadowing() {
    assert_eq!(
        evaluate_in_context(
            r#"(function(){
                var read=(function f(a=f){var f;return typeof a+'|'+(a===undefined)+'|'+typeof f})();
                var closure=(function f(a=()=>f){var f=1;return typeof a()+'|'+(a()===f)})();
                var write=(function f(a=(f=1)){var f;return typeof f+'|'+(f===1)})();
                return read+';'+closure+';'+write;
            })()"#,
        ),
        Value::String(JsString::from_static(
            "function|false|undefined;function|false;undefined|false"
        ))
    );

    let (runtime, mut context) = test_context();
    let (name, message) = evaluate_error(
        &runtime,
        &mut context,
        "(function(){'use strict';return (function f(a=(f=1)){var f;return typeof f})()})()",
    );
    assert_eq!(name, JsString::from_static("TypeError"));
    assert_eq!(message, JsString::from_static("'f' is read-only"));
}

#[test]
fn identifier_default_parameters_run_before_body_hoists_and_use_unmapped_arguments() {
    assert_eq!(
        evaluate_in_context(
            r#"(function(){
                var outer=40;
                function f(a=outer,b=arguments[0]){
                    var outer=1;
                    function a(){return 42}
                    arguments[0]=7;
                    return a()+'|'+b+'|'+arguments.length;
                }
                return f(undefined);
            })()"#,
        ),
        Value::String(JsString::from_static("42|undefined|1"))
    );
}

#[test]
fn identifier_rest_array_is_allocated_in_the_callee_realm() {
    let runtime = Runtime::new();
    let defining = runtime.new_context().expect("create context");
    let caller = runtime.new_context().expect("create context");
    let Value::Object(function) = defining
        .eval("(function(...rest){return Object.getPrototypeOf(rest)===Array.prototype})")
        .unwrap()
    else {
        panic!("rest source did not produce a function");
    };
    let function = runtime.as_callable(&function).unwrap().unwrap();
    assert_eq!(
        caller
            .call(
                &function,
                Value::Undefined,
                &[Value::Int(40), Value::Int(2)]
            )
            .unwrap(),
        Value::Bool(true)
    );
}

#[test]
fn identifier_rest_parameter_early_errors_match_quickjs_policy() {
    for source in [
        "function f(...rest,next){}",
        "function f(...rest,){}",
        "function f(...rest=[]){}",
        "function f(value,...value,){}",
        "(...rest,next)=>0",
        "(...rest,)=>0",
        "(...rest=[])=>0",
        "(value,...value,)=>0",
        "({method(value,...value,){}})",
    ] {
        let error = compile_script_for_test(source).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Syntax, "{source}");
        assert_eq!(error.message(), "expecting ')'", "{source}");
    }

    for source in [
        "function f(value,value,...rest){}",
        "(value,value,...rest)=>0",
        "({method(value,value,...rest){}})",
    ] {
        let error = compile_script_for_test(source).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Syntax, "{source}");
        assert_eq!(
            error.message(),
            "duplicate argument names not allowed in this context",
            "{source}"
        );
    }

    for source in [
        "function f(...rest){'use strict';}",
        "function f(value,...value){'use strict';}",
        "(...rest)=>{'use strict';}",
        "(value,...value)=>{'use strict';}",
        "({method(value,...value){'use strict';}})",
    ] {
        let error = compile_script_for_test(source).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Syntax, "{source}");
        assert_eq!(
            error.message(),
            "\"use strict\" not allowed in function with default or destructuring parameter",
            "{source}"
        );
    }

    for source in ["({get value(...rest){}})", "({set value(...rest){}})"] {
        let error = compile_script_for_test(source).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Syntax, "{source}");
        assert_eq!(
            error.message(),
            "invalid number of arguments for getter or setter",
            "{source}"
        );
    }

    compile_script_for_test("function f(value,value){}")
        .expect("a sloppy ordinary simple parameter list may contain duplicates");
    compile_script_for_test("'use strict';function f(...rest){}")
        .expect("inherited strictness does not make a rest parameter directive invalid");
}
