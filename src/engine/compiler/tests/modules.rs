use super::*;
use crate::engine::compiler::module::{
    ModuleExportTarget, ModuleImportAttributes, ModuleImportName,
};

#[test]
fn module_export_duplicate_and_missing_binding_are_early_errors() {
    let duplicate = compile_module_for_test(
        "const a=1, b=2; export {a as value}; export {b as value};",
        "duplicate.mjs",
    )
    .unwrap_err();
    assert_eq!(duplicate.kind(), ErrorKind::Syntax);
    assert!(duplicate.message().contains("duplicate exported name"));

    let missing = compile_module_for_test("export { missing };", "missing.mjs").unwrap_err();
    assert_eq!(missing.kind(), ErrorKind::Syntax);
    assert!(missing.message().contains("does not exist"));
}

#[test]
fn module_normal_bindings_follow_quickjs_lexical_scope_overlap() {
    for source in [
        "var value; { let value; }",
        "for (var value; false;) {} for (let value; false;) {}",
        "for await (var value of []) {} for await (let value of []) {}",
        "function value() {} { let value; }",
        "export var value; { const value = 1; }",
        // QuickJS keeps the first module-global record's declaration scope.
        "var value; { var value; let value; }",
        "import value from './dependency.js'; var value; { let value; }",
    ] {
        compile_module_for_test(source, "module-inner-lexical-shadow.mjs")
            .unwrap_or_else(|error| panic!("QuickJS accepts {source:?}: {error}"));
    }

    for source in [
        "var value; let value;",
        "{ var value; let value; }",
        "{ { var value; } let value; }",
        "let value; var value;",
        "export var value; export let value;",
        "var value; { let value; let value; }",
    ] {
        let error = compile_module_for_test(source, "module-overlapping-lexical.mjs")
            .expect_err("overlapping module var and lexical declarations must conflict");
        assert_eq!(error.kind(), ErrorKind::Syntax, "{source}");
    }
}

#[test]
fn module_inner_lexical_shadow_keeps_the_exported_module_cell() {
    let (tree, tables) = compile_module_for_test(
        "for (var value of [1]) {} export { value }; for (let value of [42]) { void value; }",
        "module-export-inner-shadow.mjs",
    )
    .unwrap();

    let [export] = &*tables.exports else {
        panic!("module var export table changed: {:?}", (&*tables.exports));
    };
    assert_eq!(export.export_name.to_utf8_lossy(), "value");
    let ModuleExportTarget::Local { closure_index } = export.target else {
        panic!("module var export stopped targeting its local cell");
    };
    let function = tree.func(0);
    assert_eq!(function.closure_variables.as_slice().len(), 1);
    let descriptor = function.closure_variables.as_slice()[usize::from(closure_index)];
    assert_eq!(descriptor.source, ClosureSource::ModuleDeclaration);
    assert!(!descriptor.is_lexical);
    assert!(!descriptor.is_const);
    assert!(matches!(
        &*tables.link_initializers,
        [crate::engine::compiler::module::ModuleLinkInitializer {
            closure_index: actual,
            value: crate::engine::compiler::module::ModuleLinkInitializerValue::Undefined,
        }] if *actual == closure_index
    ));
    assert!(function.local_info.iter().any(|definition| {
        definition.name.map(|n| tree.names.name(n)) == Some("value") && definition.is_lexical
    }));
}

#[test]
fn module_string_export_names_reject_unpaired_surrogates_like_quickjs() {
    for source in [
        r#"const value = 42; export { value as "\ud800" };"#,
        r#"import { "\udfff" as value } from "dependency.js"; void value;"#,
    ] {
        let error = compile_module_for_test(source, "unpaired-module-name.mjs").unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Syntax);
        assert_eq!(error.message(), "contains unpaired surrogate");
    }
}

#[test]
fn module_function_redeclarations_follow_quickjs_source_order() {
    // QuickJS 2026-06-04 retains the function initializer when a later `var`
    // reuses its module cell.
    let (_tree, tables) = compile_module_for_test(
        "function value(){ return 42; } var value;",
        "function-then-var.mjs",
    )
    .unwrap();
    assert_eq!(tables.link_initializers.len(), 1);
    assert!(matches!(
        tables.link_initializers[0].value,
        crate::engine::compiler::module::ModuleLinkInitializerValue::Function { .. }
    ));

    for source in [
        "var value; function value(){}",
        "function value(){} function value(){}",
        "import value from './dependency.js'; var value; function value(){}",
        "var value; import value from './dependency.js'; function value(){}",
    ] {
        let error =
            compile_module_for_test(source, "invalid-function-redeclaration.mjs").unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Syntax, "{source}");
        assert!(
            error
                .message()
                .contains("invalid redefinition of global identifier in module code"),
            "{source}: {}",
            error.message()
        );
    }

    // Preserve QuickJS's first-global-entry scope quirk. A var first seen in
    // a nested statement still uses the module cell, but does not make a
    // later Program-level function declaration an early error.
    for source in [
        "{ var value; } function value(){ return 42; }",
        "if (false) { var value; } function value(){ return 42; }",
        "for (;;) { var value; break; } function value(){ return 42; }",
        "{ var value; } var value; function value(){ return 42; }",
        "{ var value; } function value(){ return 1; } function value(){ return 42; }",
        "import value from './dependency.js'; { var value; } function value(){ return 42; }",
        "{ var value; } import value from './dependency.js'; function value(){ return 42; }",
    ] {
        let (_tree, tables) = compile_module_for_test(source, "nested-var-then-function.mjs")
            .unwrap_or_else(|error| panic!("{source}: {error:?}"));
        assert!(matches!(
            tables.link_initializers[0].value,
            crate::engine::compiler::module::ModuleLinkInitializerValue::Function { .. }
        ));
    }

    let first_program_var_wins_the_check = compile_module_for_test(
        "var value; { var value; } function value(){}",
        "program-var-first.mjs",
    )
    .unwrap_err();
    assert_eq!(first_program_var_wins_the_check.kind(), ErrorKind::Syntax);

    for source in [
        "function value(){} function value( {",
        "function value(){} function value(){ @ }",
        "function value(){} function value",
    ] {
        let error = compile_module_for_test(source, "redefinition-precedes-tail.mjs").unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Syntax, "{source}");
        assert!(
            error
                .message()
                .contains("invalid redefinition of global identifier in module code"),
            "{source}: {}",
            error.message()
        );
    }
}

#[test]
fn module_function_redeclaration_diagnostics_match_quickjs_header_position() {
    for (source, expected_column) in [
        ("var value; function value(){}", 26),
        ("var value; function* value(){}", 27),
        ("var value; async function value(){}", 32),
        ("var value; async function* value(){}", 33),
    ] {
        let error =
            compile_module_for_test(source, "function-redeclaration-diagnostic.mjs").unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Syntax, "{source}");
        assert_eq!(
            error.message(),
            "invalid redefinition of global identifier in module code",
            "{source}"
        );
        let start = error.span().expect("syntax error lost its span").start;
        assert_eq!((start.line, start.column), (1, expected_column), "{source}");
    }
}

#[test]
fn module_root_rejects_html_comments_and_strict_with_before_execution() {
    for source in ["<!-- hidden\nexport {};", "with ({}) {}"] {
        let error = compile_module_for_test(source, "strict.mjs").unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Syntax, "{source}");
    }
}

#[test]
fn module_import_attributes_preserve_authored_state_order_and_decoded_strings() {
    let (_tree, tables) = compile_module_for_test(
        r#"
        import "./absent.js";
        import "./empty.js" with {};
        import value from "./binding.js"
        with { if: "keyword", "double\u002dkey": '\u0078', 'single': "", };
        export { value as renamed } from "./indirect.js" with { first: "1" };
        export * from "./star.js" with { second: '2' };
        "#,
        "attributes.mjs",
    )
    .unwrap();

    let requests = &*tables.requested_modules;
    assert_eq!(requests.len(), 5);
    assert!(matches!(
        requests[0].attributes,
        ModuleImportAttributes::Absent
    ));
    assert_eq!(requests[0].attributes.syntactic(), None);
    assert_eq!(requests[0].attributes.effective(), None);

    let ModuleImportAttributes::Present(empty) = &requests[1].attributes else {
        panic!("empty with clause was not retained");
    };
    assert!(empty.is_empty());
    assert!(requests[1].attributes.syntactic().unwrap().is_empty());
    assert_eq!(requests[1].attributes.effective(), None);

    let binding = requests[2]
        .attributes
        .effective()
        .expect("binding import attributes");
    assert_eq!(
        binding
            .iter()
            .map(|attribute| (
                attribute.key.to_utf8_lossy(),
                attribute.value.to_utf8_lossy()
            ))
            .collect::<Vec<_>>(),
        [
            ("if".to_owned(), "keyword".to_owned()),
            ("double-key".to_owned(), "x".to_owned()),
            ("single".to_owned(), String::new()),
        ]
    );
    assert_eq!(
        requests[3].attributes.effective().unwrap()[0]
            .key
            .to_utf8_lossy(),
        "first"
    );
    assert_eq!(
        requests[4].attributes.effective().unwrap()[0]
            .value
            .to_utf8_lossy(),
        "2"
    );
}

#[test]
fn module_import_attribute_early_errors_match_pinned_quickjs() {
    for source in [
        r#"import "x" with { type: "json", "typ\u0065": "" };"#,
        r#"import value from "x" with { type: "json", 'typ\u0065': "" };"#,
        r#"export * from "x" with { type: "json", typ\u0065: "" };"#,
    ] {
        let error = compile_module_for_test(source, "duplicate-attribute.mjs").unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Syntax, "{source}");
        assert_eq!(error.message(), "duplicate with key", "{source}");
        assert_eq!(
            error.span().unwrap().start.byte_offset,
            source.rfind("\"\"").unwrap(),
            "{source}"
        );
    }

    let invalid_key = r#"import "x" with { 0: "json" };"#;
    let error = compile_module_for_test(invalid_key, "invalid-key.mjs").unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Syntax);
    assert_eq!(error.message(), "identifier expected");
    assert_eq!(
        error.span().unwrap().start.byte_offset,
        invalid_key.find('0').unwrap()
    );

    let invalid_value = r#"import "x" with { type: json };"#;
    let error = compile_module_for_test(invalid_value, "invalid-value.mjs").unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Syntax);
    assert_eq!(error.message(), "string expected");
    assert_eq!(
        error.span().unwrap().start.byte_offset,
        invalid_value.find("type").unwrap()
    );
}

#[test]
fn module_named_imports_publish_requests_live_cells_and_local_reexports() {
    let (tree, tables) = compile_module_for_test(
        r#"
        import "./side-effect.js";
        import { value, "external-name" as alias } from "./dependency.js";
        export { value as live };
        globalThis.imported = value + alias;
        "#,
        "file:///entry.mjs",
    )
    .unwrap();

    assert_eq!(tables.requested_modules.len(), 2);
    assert_eq!(
        tables.requested_modules[0].specifier.to_utf8_lossy(),
        "./side-effect.js"
    );
    assert_eq!(
        tables.requested_modules[1].specifier.to_utf8_lossy(),
        "./dependency.js"
    );
    assert_eq!(tables.imports.len(), 2);
    assert_eq!(tables.imports[0].request.0, 1);
    assert!(matches!(
        &tables.imports[0].import_name,
        ModuleImportName::Name(name) if name.to_utf8_lossy() == "value"
    ));
    assert_eq!(tables.imports[0].closure_index, 0);
    assert!(matches!(
        &tables.imports[1].import_name,
        ModuleImportName::Name(name) if name.to_utf8_lossy() == "external-name"
    ));
    assert_eq!(tables.imports[1].closure_index, 1);
    let import_descriptors = tree
        .func(0)
        .closure_variables
        .as_slice()
        .iter()
        .filter(|descriptor| descriptor.source == ClosureSource::ModuleImport)
        .collect::<Vec<_>>();
    assert_eq!(import_descriptors.len(), 2);
    assert!(
        import_descriptors
            .iter()
            .all(|descriptor| descriptor.is_lexical
                && descriptor.is_const
                && descriptor.kind == ClosureVariableKind::ModuleImportView)
    );
    assert_eq!(
        tables.exports[0].target,
        ModuleExportTarget::Local { closure_index: 0 }
    );
}

#[test]
fn module_default_import_clauses_lower_to_named_default_cells_in_source_order() {
    let (tree, tables) = compile_module_for_test(
        r#"
        import onlyDefault from "./default.js";
        import defaultWithNamed, { value as renamed } from "./named.js";
        import defaultWithNamespace, * as namespace from "./namespace.js";
        void onlyDefault;
        void defaultWithNamed;
        void renamed;
        void defaultWithNamespace;
        void namespace;
        "#,
        "default-imports.mjs",
    )
    .unwrap();

    assert_eq!(
        tables
            .requested_modules
            .iter()
            .map(|request| request.specifier.to_utf8_lossy())
            .collect::<Vec<_>>(),
        ["./default.js", "./named.js", "./namespace.js"]
    );
    assert_eq!(tables.imports.len(), 5);

    for (index, request) in [0, 1, 1, 2, 2].into_iter().enumerate() {
        assert_eq!(tables.imports[index].request.0, request);
        assert_eq!(tables.imports[index].closure_index, index as u16);
    }
    for index in [0, 1, 3] {
        assert!(matches!(
            &tables.imports[index].import_name,
            ModuleImportName::Name(name) if name.to_utf8_lossy() == "default"
        ));
    }
    assert!(matches!(
        &tables.imports[2].import_name,
        ModuleImportName::Name(name) if name.to_utf8_lossy() == "value"
    ));
    assert!(matches!(
        &tables.imports[4].import_name,
        ModuleImportName::Namespace
    ));

    let import_descriptors = tree
        .func(0)
        .closure_variables
        .as_slice()
        .iter()
        .enumerate()
        .filter(|(_, descriptor)| descriptor.source == ClosureSource::ModuleImport)
        .collect::<Vec<_>>();
    assert_eq!(
        import_descriptors
            .iter()
            .map(|(index, _)| *index)
            .collect::<Vec<_>>(),
        [0, 1, 2, 3]
    );
    assert!(import_descriptors.iter().all(|(_, descriptor)| {
        descriptor.is_lexical
            && descriptor.is_const
            && descriptor.kind == ClosureVariableKind::ModuleImportView
    }));
}

#[test]
fn module_indirect_and_star_exports_preserve_request_and_table_order() {
    let (_tree, tables) = compile_module_for_test(
        r#"
        export { value as renamed, default as fallback } from "./named.js";
        export * from "./star.js";
        export * as namespace from "./namespace.js";
        "#,
        "reexports.mjs",
    )
    .unwrap();

    assert_eq!(
        tables
            .requested_modules
            .iter()
            .map(|request| request.specifier.to_utf8_lossy())
            .collect::<Vec<_>>(),
        ["./named.js", "./star.js", "./namespace.js"]
    );
    assert_eq!(tables.exports.len(), 3);
    assert_eq!(tables.exports[0].export_name.to_utf8_lossy(), "renamed");
    assert!(matches!(
        &tables.exports[0].target,
        ModuleExportTarget::Indirect {
            request,
            import_name: ModuleImportName::Name(name),
        } if request.0 == 0 && name.to_utf8_lossy() == "value"
    ));
    assert_eq!(tables.exports[1].export_name.to_utf8_lossy(), "fallback");
    assert!(matches!(
        &tables.exports[1].target,
        ModuleExportTarget::Indirect {
            request,
            import_name: ModuleImportName::Name(name),
        } if request.0 == 0 && name.to_utf8_lossy() == "default"
    ));
    assert_eq!(tables.star_exports.len(), 1);
    assert_eq!(tables.star_exports[0].request.0, 1);
    assert_eq!(tables.exports[2].export_name.to_utf8_lossy(), "namespace");
    assert!(matches!(
        &tables.exports[2].target,
        ModuleExportTarget::Indirect {
            request,
            import_name: ModuleImportName::Namespace,
        } if request.0 == 2
    ));
}

#[test]
fn module_new_export_forms_share_the_duplicate_export_table() {
    for source in [
        "const value=1; export {value as name}; export {other as name} from './a.js';",
        "export {value as name} from './a.js'; export * as name from './b.js';",
        "const value=1; export default 0; export {value as default};",
        "export {a as name, b as name} from './a.js';",
    ] {
        let error = compile_module_for_test(source, "duplicate-reexport.mjs").unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Syntax, "{source}");
        assert!(
            error.message().contains("duplicate exported name"),
            "{source}"
        );
    }
}

#[test]
fn module_default_export_context_does_not_escape_into_nested_class_declarations() {
    for source in [
        "export default class { static { class {} } }",
        "export default class { method() { class {} } }",
        "export default class { field = (() => { class {} })(); }",
    ] {
        let error = compile_module_for_test(source, "nested-anonymous-class.mjs").unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Syntax, "{source}");
        assert!(
            error
                .to_string()
                .contains("class statement requires a name"),
            "{source}: {error}"
        );
    }

    let (_tree, tables) = compile_module_for_test(
        "export default class { static { class Nested {} } }",
        "nested-named-class.mjs",
    )
    .unwrap();
    assert!(matches!(
        &*tables.exports,
        [export] if export.export_name.to_utf8_lossy() == "default"
    ));
}

#[test]
fn module_default_declarations_do_not_require_expression_terminators() {
    for source in [
        "export default function () {} export const answer = 42;",
        "export default class {} export const answer = 42;",
    ] {
        let (_tree, tables) = compile_module_for_test(source, "default-declaration-terminator.mjs")
            .unwrap_or_else(|error| panic!("{source}: {error}"));
        assert_eq!(
            tables
                .exports
                .iter()
                .map(|export| export.export_name.to_utf8_lossy())
                .collect::<Vec<_>>(),
            ["default", "answer"]
        );
    }
}

#[test]
fn module_import_attributes_and_invalid_clauses_preserve_binding_errors() {
    for source in [
        "import value from './dependency.js' with { type: 'json' };",
        "import value, { named } from './dependency.js' with { type: 'json' };",
        "import value, * as namespace from './dependency.js' with { type: 'json' };",
        "import { value } from './dependency.js' with { type: 'json' };",
    ] {
        let (_tree, tables) = compile_module_for_test(source, "attribute-import.mjs")
            .unwrap_or_else(|error| panic!("{source}: {error}"));
        let [attribute] = tables.requested_modules[0]
            .attributes
            .effective()
            .expect("non-empty attributes")
        else {
            panic!("{source}: expected one attribute");
        };
        assert_eq!(attribute.key.to_utf8_lossy(), "type", "{source}");
        assert_eq!(attribute.value.to_utf8_lossy(), "json", "{source}");
    }

    for source in [
        "import value, from './dependency.js';",
        "import value from './dependency.js' globalThis.answer = value;",
    ] {
        let error = compile_module_for_test(source, "invalid-import.mjs").unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Syntax, "{source}");
    }

    for source in [
        "import value from './a.js'; import value from './b.js';",
        "import value, { other as value } from './a.js';",
        "import value, * as value from './a.js';",
        "import { value } from './a.js'; import { value } from './b.js';",
    ] {
        let error = compile_module_for_test(source, "duplicate-import.mjs").unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Syntax, "{source}");
    }
}

#[test]
fn module_import_eval_and_arguments_follow_quickjs_binding_diagnostics() {
    for (source, expected_column) in [
        ("import { eval } from './dependency.js';", 15),
        ("import { arguments } from './dependency.js';", 20),
        ("import { value as eval } from './dependency.js';", 24),
        ("import { value as arguments } from './dependency.js';", 29),
    ] {
        let error = compile_module_for_test(source, "invalid-import-binding.mjs").unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Syntax, "{source}");
        assert_eq!(error.message(), "invalid import binding", "{source}");
        let start = error.span().expect("syntax error lost its span").start;
        assert_eq!((start.line, start.column), (1, expected_column), "{source}");
    }
}

#[test]
fn module_import_collisions_do_not_mask_declaration_redefinitions() {
    for source in [
        "var value; let value;",
        "function value() {} const value = 1;",
        "import value from './a.js'; var value; let value;",
        "var value; import value from './a.js'; class value {}",
        "import value from './a.js'; { var value; } function value() {} const value = 1;",
        "let value; import value from './a.js'; var value;",
        "import value from './a.js'; let value; function value() {}",
    ] {
        let error =
            compile_module_for_test(source, "import-declaration-redefinition.mjs").unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Syntax, "{source}");
    }
}

#[test]
fn module_parse_negative_diagnostics_precede_unsupported_frontiers_like_quickjs() {
    for (source, message, column) in [
        (
            "export default var x = null; export default var x = null;",
            "unexpected token in expression: 'var'",
            16,
        ),
        (
            "export default const x = null;",
            "unexpected token in expression: 'const'",
            16,
        ),
        (
            "export default var x;",
            "unexpected token in expression: 'var'",
            16,
        ),
        ("await: 1;", "unexpected token in expression: ':'", 6),
        (r"\u0061wait: 1;", "'await' is a reserved identifier", 1),
    ] {
        let error =
            compile_module_for_test(source, "module-parse-negative-precedence.mjs").unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Syntax, "{source}");
        assert_eq!(error.message(), message, "{source}");
        assert_eq!(
            (
                error.span().unwrap().start.line,
                error.span().unwrap().start.column
            ),
            (1, column),
            "{source}"
        );
    }
}

#[test]
fn stripped_module_tree_retains_linker_binding_names() {
    let (tree, _tables) = compile_module_for_test(
        "const local=1; export function read(){ return local; }",
        "stripped-module.mjs",
    )
    .unwrap();
    assert!(matches!(
        tree.func(0).closure_variables.as_slice()[0].name,
        ClosureVariableName::Constant(_)
    ));
    let child = tree
        .func(0)
        .constants
        .as_slice()
        .iter()
        .find_map(|constant| match *constant {
            HirConstant::Child(id) => Some(tree.func(id)),
            _ => None,
        })
        .expect("module function declaration has child bytecode");
    assert!(matches!(
        child.closure_variables.as_slice(),
        [descriptor]
            if descriptor.source == ClosureSource::ParentClosure(0)
                && matches!(descriptor.name, ClosureVariableName::Constant(_))
    ));
}
