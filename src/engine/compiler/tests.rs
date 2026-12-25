use super::*;
use crate::engine::api::core::{
    CompleteOrdinaryPropertyDescriptor, Context, Runtime, RuntimeConfig, RuntimeError, Value,
};
use crate::engine::api::error::ErrorKind;
use crate::engine::compiler::hir::{
    ClassInitializerKind, ClosureSource, ClosureVariable, ClosureVariableKind, ClosureVariableName,
    DebugInfoMode, ExecutionKind, FunctionHirOptions, FunctionKind, FunctionSourceInfo,
    HirConstant, HirFunction, HirOp, HirTree, SuperCapabilities,
};
use crate::engine::compiler::lexer::{LexError, LexErrorKind, Position, Span};
use crate::engine::compiler::model::bindings::{BindingKind, BindingStorage};
use crate::engine::compiler::model::scope::ScopeKind;
use crate::engine::compiler::names::NameTable;
use crate::engine::compiler::parser::context::Parser;
use crate::engine::compiler::parser::diagnostics::lex_error;
use crate::engine::compiler::resolution::{
    ensure_closure_variable, ensure_string_constant, resolve_hir_tree,
};
use crate::engine::value::JsString;
use crate::engine::value::bigint::JsBigInt;
use crate::source::SourceOffset;
use crate::source::text::SourceText;

use super::{
    MAX_BYTECODE_STACK, MAX_CALL_ARGUMENTS, MAX_LOCAL_VARIABLES, compile_module_hir,
    compile_script_hir, validate_source_length,
};

fn test_context() -> (Runtime, Context) {
    let runtime = Runtime::new();
    let context = runtime.new_context().expect("create context");
    (runtime, context)
}

fn streaming_test_context() -> (Runtime, Context) {
    let runtime =
        Runtime::try_with_config(RuntimeConfig::low_memory()).expect("low-memory runtime");
    let context = runtime.new_context().expect("create context");
    (runtime, context)
}

fn into_owned_tree(tree: HirTree<'_>) -> HirTree<'static> {
    HirTree {
        functions: tree.functions,
        names: tree.names,
        filename: tree.filename,
        source: std::borrow::Cow::Owned(tree.source.into_owned()),
        module: tree.module,
        path_scratch: tree.path_scratch,
        pending_unsupported: tree.pending_unsupported,
    }
}

fn compile_script_for_test(source: &str) -> Result<HirTree<'static>, Error> {
    let owned = SourceText::from_utf8(source);
    let tree = compile_script_hir(&owned, DEFAULT_EVAL_FILENAME)?;
    Ok(into_owned_tree(tree))
}

fn compile_raw_script_for_test(raw: &[u8], filename: &str) -> Result<HirTree<'static>, Error> {
    let owned = SourceText::try_from_raw_bytes(raw)?;
    let tree = compile_script_hir(&owned, filename)?;
    Ok(into_owned_tree(tree))
}

fn compile_module_for_test(
    source: &str,
    filename: &str,
) -> Result<(HirTree<'static>, module::ModuleTables), Error> {
    let owned = SourceText::from_utf8(source);
    let (tree, tables) = compile_module_hir(&owned, JsString::try_from_utf8(filename)?)?;
    Ok((into_owned_tree(tree), tables))
}

fn compile_raw_module_for_test(
    raw: &[u8],
    filename: JsString,
) -> Result<(HirTree<'static>, module::ModuleTables), Error> {
    let owned = SourceText::try_from_raw_bytes(raw)?;
    let (tree, tables) = compile_module_hir(&owned, filename)?;
    Ok((into_owned_tree(tree), tables))
}

fn lower_script_unit(
    source: &[u8],
    filename: &str,
    mode: DebugInfoMode,
) -> Result<(oxide_core::Runtime, oxide_core::bytecode::CodeUnitId), Error> {
    let owned = SourceText::try_from_raw_bytes(source)?;
    let tree = compile_script_hir(&owned, filename)?;
    let mut runtime =
        oxide_core::Runtime::new(oxide_core::RuntimeOptions::default()).expect("core runtime");
    let lowered = backend::lower_hir_tree_into(&mut runtime.compiler(), tree, mode)
        .map_err(|e| Error::internal(e.to_string()))?;
    Ok((runtime, lowered.root))
}

fn lower_module_unit(
    source: &[u8],
    filename: &str,
    mode: DebugInfoMode,
) -> Result<(oxide_core::Runtime, oxide_core::bytecode::CodeUnitId), Error> {
    let owned = SourceText::try_from_raw_bytes(source)?;
    let (tree, tables) = compile_module_hir(&owned, JsString::try_from_utf8(filename)?)?;
    let mut runtime =
        oxide_core::Runtime::new(oxide_core::RuntimeOptions::default()).expect("core runtime");
    let (_, root) = backend::lower_hir_module_into(&mut runtime.compiler(), tree, tables, mode)
        .map_err(|e| Error::internal(e.to_string()))?;
    Ok((runtime, root))
}

fn evaluate(source: &str) -> Value {
    Runtime::new()
        .new_context()
        .expect("create context")
        .eval(source)
        .unwrap()
}

fn evaluate_in_context(source: &str) -> Value {
    Runtime::new()
        .new_context()
        .expect("create context")
        .eval(source)
        .unwrap()
}

fn assert_script_true(context: &mut Context, source: &str) {
    assert_eq!(
        context.eval(source).unwrap(),
        Value::Bool(true),
        "script did not evaluate to true: {source}"
    );
}

fn evaluate_error(runtime: &Runtime, context: &mut Context, source: &str) -> (JsString, JsString) {
    let Err(RuntimeError::Exception(Value::Object(error))) = context.eval(source) else {
        panic!("source did not throw an Error object: {source}");
    };
    let name = runtime.intern_property_key("name").unwrap();
    let message = runtime.intern_property_key("message").unwrap();
    let Value::String(name) = context.get_property(&error, &name).unwrap() else {
        panic!("Error.name was not a string: {source}");
    };
    let Value::String(message) = context.get_property(&error, &message).unwrap() else {
        panic!("Error.message was not a string: {source}");
    };
    (name, message)
}

fn evaluate_function_name(source: &str) -> (JsString, bool, bool, bool) {
    let (runtime, context) = test_context();
    let Value::Object(function) = context.eval(source).unwrap() else {
        panic!("source did not evaluate to a function object");
    };
    let name = runtime.intern_property_key("name").unwrap();
    let CompleteOrdinaryPropertyDescriptor::Data {
        value: Value::String(value),
        writable,
        enumerable,
        configurable,
    } = runtime.get_own_property(&function, &name).unwrap().unwrap()
    else {
        panic!("function name did not have the ordinary data descriptor");
    };
    (value, writable, enumerable, configurable)
}

mod async_and_generators;
mod class_diagnostics;
mod closures;
mod debug;
mod eval;
mod hir_tests;
mod limits;
mod literals;
mod modules;
mod parameters;
mod quickjs_diagnostics;
mod raw_source;
mod resolution_reuse;
mod scopes;
mod semantics_and_diagnostics;
mod single_pass_budget;
mod statements;
mod syntax;
