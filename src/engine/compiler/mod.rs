//! Source-to-bytecode compilation via Register HIR.
//!
//! Scripts, modules, `eval`, `Function` constructors, and `qjsc` all take the
//! same pipeline:
//! Source -> Parser -> Register HIR (`hir`) -> Child-First Resolution (`resolution`)
//! -> Direct Core VM Bytecode Backend (`backend`), dropping each function's HIR
//! as soon as its `CodeUnit` is published.

pub mod lexer;
mod options;
pub use options::{CompileOptions, DEFAULT_EVAL_FILENAME, EvalCompileContext};

pub(crate) mod backend;
mod budget;
pub(crate) mod hir;
mod model;
pub(crate) mod module;
mod names;
mod parser;
mod resolution;

mod arrow;
mod class;
mod destructuring;
mod function;
mod generator;
mod object_literal;
mod optional_chain;
mod private_reference;
mod pseudo_binding;
pub(crate) mod stack_guard;
mod template;
#[cfg(test)]
mod tests;

use oxide_core::CodeUnitId;
use oxide_core::vm::compile::Compiler;
use oxide_core::vm::module::ModuleSource;

use crate::engine::api::error::{Error, ErrorKind};
use crate::engine::value::JsString;
use crate::source::text::SourceText;

pub use hir::DebugInfoMode;
pub use module::{ModuleImportAttribute, ModuleImportAttributes};

use backend::{
    LowerError, LoweredScript, lower_full_tree_into, lower_streaming_module_into,
    lower_streaming_tree_into,
};
use hir::HirTree;
use parser::context::Parser;
use resolution::{resolve_hir_tree_for_lowering, resolve_outline_tree};

#[cfg(test)]
use hir::HirOp;
#[cfg(test)]
use resolution::resolve_hir_tree;

/// Why compilation failed (front-end parse/resolution error vs backend lowering error).
#[derive(Debug)]
pub(crate) enum CompileTreeError {
    Front(Error),
    Lower(LowerError),
}

/// Reject source buffers which cannot fit QuickJS's signed debug-source
/// length before any byte-oriented carrier allocation is attempted.
pub fn validate_source_length(source_len: usize) -> Result<(), Error> {
    i32::try_from(source_len).map(|_| ()).map_err(|_| {
        Error::new(
            ErrorKind::JsInternal,
            "source is too large for QuickJS debug metadata",
        )
    })
}

/// Pass 1: parse and resolve cross-function outlines for a script [`SourceText`]
/// with zero materialized `HirBlock`s or `HirInsn`s.
fn compile_script_outline<'a>(
    source: &'a SourceText,
    filename: &str,
) -> Result<HirTree<'a>, Error> {
    let mut tree = Parser::parse_script_outline(source, JsString::try_from_utf8(filename)?)?;
    resolve_outline_tree(&mut tree)?;
    if let Some(error) = tree.pending_unsupported.take() {
        return Err(error);
    }
    Ok(tree)
}

/// Pass 1: parse and resolve cross-function outlines for an indirect eval [`SourceText`].
fn compile_eval_outline<'a>(
    source: &'a SourceText,
    filename: &str,
    context: EvalCompileContext,
) -> Result<HirTree<'a>, Error> {
    let mut tree = Parser::parse_eval_outline(source, JsString::try_from_utf8(filename)?, context)?;
    resolve_outline_tree(&mut tree)?;
    if let Some(error) = tree.pending_unsupported.take() {
        return Err(error);
    }
    Ok(tree)
}

/// Pass 1: parse and resolve cross-function outlines for a module [`SourceText`].
fn compile_module_outline<'a>(
    source: &'a SourceText,
    name: JsString,
) -> Result<HirTree<'a>, Error> {
    let mut tree = Parser::parse_module_outline(source, name)?;
    resolve_outline_tree(&mut tree)?;
    if let Some(error) = tree.pending_unsupported.take() {
        return Err(error);
    }
    Ok(tree)
}

/// Parse and resolve a script [`SourceText`] into a verified [`HirTree`] (test helper).
#[cfg(test)]
pub(crate) fn compile_script_hir<'a>(
    source: &'a SourceText,
    filename: &str,
) -> Result<HirTree<'a>, Error> {
    let mut tree = Parser::parse_script_source(source, JsString::try_from_utf8(filename)?)?;
    resolve_hir_tree(&mut tree)?;
    if let Some(error) = tree.pending_unsupported.take() {
        return Err(error);
    }
    Ok(tree)
}

/// Parse and resolve an eval [`SourceText`] into a verified [`HirTree`] (test helper).
#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn compile_eval_hir<'a>(
    source: &'a SourceText,
    filename: &str,
    context: EvalCompileContext,
) -> Result<HirTree<'a>, Error> {
    let mut tree = Parser::parse_eval_source(source, JsString::try_from_utf8(filename)?, context)?;
    resolve_hir_tree(&mut tree)?;
    if let Some(error) = tree.pending_unsupported.take() {
        return Err(error);
    }
    Ok(tree)
}

/// Parse and resolve a module [`SourceText`] into a verified [`HirTree`] and [`module::ModuleTables`] (test helper).
#[cfg(test)]
pub(crate) fn compile_module_hir<'a>(
    source: &'a SourceText,
    name: JsString,
) -> Result<(HirTree<'a>, module::ModuleTables), Error> {
    let mut tree = Parser::parse_module_source(source, name)?;
    resolve_hir_tree(&mut tree)?;
    if let Some(error) = tree.pending_unsupported.take() {
        return Err(error);
    }
    let ir_module = tree
        .module
        .take()
        .ok_or_else(|| Error::internal("module compiler produced no module record"))?;
    let has_top_level_await = tree
        .func(0)
        .blocks
        .iter()
        .any(|b| b.ops.iter().any(|insn| matches!(insn.op, HirOp::Await(_))));
    let tables = module::finish_module_tables(has_top_level_await, ir_module)?;
    Ok((tree, tables))
}

/// Compile a script byte slice directly through streaming per-function Register HIR into `compiler`.
pub(crate) fn compile_script_bytes_into(
    compiler: &mut Compiler<'_>,
    source: &[u8],
    filename: &str,
    debug_info: DebugInfoMode,
) -> Result<LoweredScript, CompileTreeError> {
    validate_source_length(source.len()).map_err(CompileTreeError::Front)?;
    let source = SourceText::try_from_raw_bytes(source)
        .map_err(|e| CompileTreeError::Front(Error::from(e)))?;
    compile_script_source_into(compiler, &source, filename, debug_info)
}

/// Compile a script [`SourceText`] via budgeted single-pass Full Register HIR
/// when the pre-parse size/density/memory budget passes, else via streaming
/// two-pass per-function Register HIR.
pub(crate) fn compile_script_source_into(
    compiler: &mut Compiler<'_>,
    source: &SourceText,
    filename: &str,
    debug_info: DebugInfoMode,
) -> Result<LoweredScript, CompileTreeError> {
    let decision = budget::decide_script_compile_path(source, compiler.heap());
    #[cfg(test)]
    budget::path_probe::record_decision(decision);
    if decision.use_single_pass {
        compile_script_full_source_into(compiler, source, filename, debug_info)
    } else {
        compile_script_streaming_source_into(compiler, source, filename, debug_info)
    }
}

/// Compile a script [`SourceText`] through single-pass Full Register HIR into `compiler`.
pub(crate) fn compile_script_full_source_into(
    compiler: &mut Compiler<'_>,
    source: &SourceText,
    filename: &str,
    debug_info: DebugInfoMode,
) -> Result<LoweredScript, CompileTreeError> {
    let mut tree = Parser::parse_script_source(
        source,
        JsString::try_from_utf8(filename).map_err(|e| CompileTreeError::Front(Error::from(e)))?,
    )
    .map_err(CompileTreeError::Front)?;
    resolve_hir_tree_for_lowering(&mut tree).map_err(CompileTreeError::Front)?;
    if let Some(error) = tree.pending_unsupported.take() {
        return Err(CompileTreeError::Front(error));
    }
    lower_full_tree_into(compiler, tree, debug_info)
}

/// Compile a script [`SourceText`] through two-pass streaming per-function Register HIR into `compiler`.
pub(crate) fn compile_script_streaming_source_into(
    compiler: &mut Compiler<'_>,
    source: &SourceText,
    filename: &str,
    debug_info: DebugInfoMode,
) -> Result<LoweredScript, CompileTreeError> {
    let tree = compile_script_outline(source, filename).map_err(CompileTreeError::Front)?;
    lower_streaming_tree_into(compiler, tree, debug_info)
}

/// Compile an eval [`SourceText`] directly through streaming per-function Register HIR into `compiler`.
pub(crate) fn compile_eval_source_into(
    compiler: &mut Compiler<'_>,
    source: &SourceText,
    filename: &str,
    debug_info: DebugInfoMode,
    context: EvalCompileContext,
) -> Result<LoweredScript, CompileTreeError> {
    let tree = compile_eval_outline(source, filename, context).map_err(CompileTreeError::Front)?;
    lower_streaming_tree_into(compiler, tree, debug_info)
}

/// Compile a module byte slice directly through streaming per-function Register HIR into `compiler`.
pub(crate) fn compile_module_bytes_into(
    compiler: &mut Compiler<'_>,
    source: &[u8],
    name: JsString,
    debug_info: DebugInfoMode,
) -> Result<(ModuleSource, CodeUnitId), CompileTreeError> {
    validate_source_length(source.len()).map_err(CompileTreeError::Front)?;
    let source = SourceText::try_from_raw_bytes(source)
        .map_err(|e| CompileTreeError::Front(Error::from(e)))?;
    let tree = compile_module_outline(&source, name).map_err(CompileTreeError::Front)?;
    lower_streaming_module_into(compiler, tree, debug_info)
}

// QuickJS 2026-06-04 `JS_MAX_LOCAL_VARS` and `JS_STACK_SIZE_MAX` are both
// 65,534. Call opcodes encode one more argument count value; the resulting
// operand stack is checked against the smaller stack limit during resolution.
const MAX_LOCAL_VARIABLES: usize = 65_534;
const MAX_BYTECODE_STACK: usize = 65_534;
const MAX_CALL_ARGUMENTS: usize = 65_535;
// QuickJS `js_parse_program` allocates `JS_ATOM__ret_` as the first local of
// every script. Source text cannot spell this sentinel as an IdentifierName.
const EVAL_RET_LOCAL_NAME: &str = "<ret>";
// A finally clause in script code preserves the incoming completion value
// when it terminates normally.
const FINALLY_EVAL_RET_LOCAL_NAME: &str = "<finally-ret>";
