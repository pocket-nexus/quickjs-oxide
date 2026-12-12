//! The front end and the lowering as the core's compile host:
//! scripts, `eval` code and modules are compiled by the
//! shared front end and lowered to register code in the running runtime.

use oxide_core::vm::compile::{CompileError, CompileKind, CompileRequest, Compiler};
use oxide_core::vm::module::ModuleSource;

use crate::engine::api::error::{Error, ErrorKind};
use crate::engine::code::debug::DebugInfoMode;
use crate::engine::code::function::metadata::DeclaredOwnership;
use crate::engine::compiler::register::{
    LowerError, LoweredScript, lower_owned_script_into_with_perceus,
    lower_owned_script_into_with_reports,
};
use crate::engine::compiler::{
    EvalCompileContext, compile_unlinked_eval_source_with_filename,
    compile_unlinked_module_bytes_with_ts, compile_unlinked_script_bytes_with_ts,
    compile_unlinked_script_source_with_filename, is_typescript_filename,
};
use crate::source::SourceText;

/// The core's error kind for a front-end error.
pub(crate) fn core_error_kind(error: &Error) -> oxide_core::ErrorKind {
    match error.kind() {
        ErrorKind::Syntax => oxide_core::ErrorKind::Syntax,
        ErrorKind::Range => oxide_core::ErrorKind::Range,
        ErrorKind::Reference => oxide_core::ErrorKind::Reference,
        ErrorKind::Type => oxide_core::ErrorKind::Type,
        _ => oxide_core::ErrorKind::Internal,
    }
}

/// The one-based line and column of a syntax error in `source`, as QuickJS
/// reports them; `None` for other errors.
pub(crate) fn syntax_location(error: &Error, source: &[u8]) -> Option<(u32, u32)> {
    if error.kind() != ErrorKind::Syntax {
        return None;
    }
    let span = error.span()?;
    crate::source::coordinates::QuickJsSourceLocator::from_bytes(source)
        .locate_byte_offset(span.start.byte_offset)
        .ok()?
        .one_based()
}

/// A front-end error as the error the core throws, located at its position
/// in `source` (named `filename`).
pub(crate) fn front_compile_error(error: &Error, source: &[u8], filename: &str) -> CompileError {
    let failure = CompileError::new(core_error_kind(error), error.message().to_owned());
    match syntax_location(error, source) {
        Some((line, column)) => failure.at(filename, line, column),
        None => failure,
    }
}

/// A lowering failure as the error the core throws.
pub(crate) fn lower_compile_error(error: LowerError) -> CompileError {
    match error {
        LowerError::Syntax(message) => CompileError::new(oxide_core::ErrorKind::Syntax, message),
        other => CompileError::new(oxide_core::ErrorKind::Internal, other.to_string()),
    }
}

/// Why a script did not compile.
#[derive(Debug)]
pub(crate) enum ScriptCompileError {
    /// The front end's error, with its position.
    Front(Error),
    /// The lowering declined a construct or failed.
    Lower(LowerError),
}

/// Compiles and lowers the script `source` into `compiler`.
pub(crate) fn compile_script_with_ts(
    compiler: &mut Compiler<'_>,
    source: &[u8],
    filename: &str,
    debug_info: DebugInfoMode,
    typescript: bool,
    perceus: bool,
) -> Result<LoweredScript, ScriptCompileError> {
    let (rt_warn, rt_report, rt_collect) = super::runtime::current_perceus_diag_flags();
    let mut lowered = compile_script_with_reports(
        compiler,
        source,
        filename,
        debug_info,
        typescript,
        perceus,
        rt_warn,
        rt_report,
        rt_warn || rt_report || rt_collect,
        &[],
    )?;
    if !lowered.diagnostics.is_empty() {
        super::runtime::record_perceus_diagnostics(std::mem::take(&mut lowered.diagnostics));
    }
    if !lowered.reports.is_empty() {
        super::runtime::record_perceus_reports(std::mem::take(&mut lowered.reports));
    }
    Ok(lowered)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn compile_script_with_reports(
    compiler: &mut Compiler<'_>,
    source: &[u8],
    filename: &str,
    debug_info: DebugInfoMode,
    typescript: bool,
    perceus: bool,
    perceus_warn: bool,
    perceus_report: bool,
    collect_reports: bool,
    declared_ownership: &[(String, DeclaredOwnership)],
) -> Result<LoweredScript, ScriptCompileError> {
    let script = compile_unlinked_script_bytes_with_ts(source, filename, debug_info, typescript)
        .map_err(ScriptCompileError::Front)?;
    lower_owned_script_into_with_reports(
        compiler,
        script,
        perceus,
        perceus_warn,
        perceus_report,
        collect_reports,
        declared_ownership,
    )
    .map_err(ScriptCompileError::Lower)
}

/// The debug-information mode `eval` code compiles with: the running API
/// runtime's, else full.
fn eval_debug_info() -> DebugInfoMode {
    super::runtime::current_debug_info().unwrap_or(DebugInfoMode::Full)
}

/// The core's compile host: `eval` code, the `Function` constructors'
/// source and `$262.evalScript`.
pub(crate) fn compile_for_core(
    compiler: &mut Compiler<'_>,
    request: &CompileRequest<'_>,
) -> Result<oxide_core::ObjectId, CompileError> {
    let source = SourceText::try_from_utf16(request.source.iter().copied())
        .map_err(|error| CompileError::new(oxide_core::ErrorKind::Range, error.to_string()))?;
    let debug_info = eval_debug_info();
    let compiled = match request.kind {
        CompileKind::Script => {
            compile_unlinked_script_source_with_filename(&source, request.filename, debug_info)
        }
        CompileKind::IndirectEval => compile_unlinked_eval_source_with_filename(
            &source,
            request.filename,
            debug_info,
            EvalCompileContext::indirect(),
        ),
    };
    let script = compiled
        .map_err(|error| front_compile_error(&error, source.raw_bytes(), request.filename))?;
    let lowered = lower_owned_script_into_with_perceus(compiler, script, false)
        .map_err(lower_compile_error)?;
    Ok(lowered.function)
}

/// Why a module did not compile: the front end's error, with its position,
/// or the lowering's.
pub(crate) enum ModuleCompileError {
    Front(Error),
    Core(CompileError),
}

/// Compiles and lowers the module `name` from `source`; also returns its
/// root unit.
pub(crate) fn compile_module(
    compiler: &mut Compiler<'_>,
    name: &str,
    source: &[u8],
    debug_info: DebugInfoMode,
) -> Result<(ModuleSource, oxide_core::CodeUnitId), ModuleCompileError> {
    compile_module_with_ts(
        compiler,
        name,
        source,
        debug_info,
        is_typescript_filename(name),
        true,
    )
}

pub(crate) fn compile_module_with_ts(
    compiler: &mut Compiler<'_>,
    name: &str,
    source: &[u8],
    debug_info: DebugInfoMode,
    typescript: bool,
    perceus: bool,
) -> Result<(ModuleSource, oxide_core::CodeUnitId), ModuleCompileError> {
    compile_module_with_diagnostics(
        compiler, name, source, debug_info, typescript, perceus, false, false,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn compile_module_with_diagnostics(
    compiler: &mut Compiler<'_>,
    name: &str,
    source: &[u8],
    debug_info: DebugInfoMode,
    typescript: bool,
    perceus: bool,
    perceus_warn: bool,
    perceus_report: bool,
) -> Result<(ModuleSource, oxide_core::CodeUnitId), ModuleCompileError> {
    compile_module_with_reports(
        compiler,
        name,
        source,
        debug_info,
        typescript,
        perceus,
        perceus_warn,
        perceus_report,
        &[],
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn compile_module_with_reports(
    compiler: &mut Compiler<'_>,
    name: &str,
    source: &[u8],
    debug_info: DebugInfoMode,
    typescript: bool,
    perceus: bool,
    perceus_warn: bool,
    perceus_report: bool,
    declared_ownership: &[(String, DeclaredOwnership)],
) -> Result<(ModuleSource, oxide_core::CodeUnitId), ModuleCompileError> {
    let failure = |kind: oxide_core::ErrorKind, message: String| {
        ModuleCompileError::Core(CompileError::new(kind, message))
    };
    let module_name = crate::engine::value::JsString::try_from_utf8(name)
        .map_err(|error| failure(oxide_core::ErrorKind::Internal, error.to_string()))?;
    let module = compile_unlinked_module_bytes_with_ts(source, module_name, debug_info, typescript)
        .map_err(ModuleCompileError::Front)?;
    let (rt_warn, rt_report, rt_collect) = super::runtime::current_perceus_diag_flags();
    let warn = perceus_warn || rt_warn;
    let report = perceus_report || rt_report;
    let collect_reports = warn || report || rt_collect || !declared_ownership.is_empty();
    let (src, root, diags, reports) =
        crate::engine::compiler::register::lower_module_tree_into_with_reports(
            compiler,
            &module,
            perceus,
            warn,
            report,
            collect_reports,
            declared_ownership,
        )
        .map_err(|error| ModuleCompileError::Core(lower_compile_error(error)))?;
    if !diags.is_empty() {
        super::runtime::record_perceus_diagnostics(diags);
    }
    if !reports.is_empty() {
        super::runtime::record_perceus_reports(reports);
    }
    Ok((src, root))
}

/// `$262.agent.start`'s runner: an agent's script and then its jobs.
#[cfg(feature = "test262-host")]
pub(crate) fn run_agent_script(
    runtime: &mut oxide_core::Runtime,
    source: &str,
) -> Result<(), String> {
    let lowered = compile_script_with_ts(
        &mut runtime.compiler(),
        source.as_bytes(),
        "<agent>",
        DebugInfoMode::Full,
        false,
        true,
    )
    .map_err(|error| match error {
        ScriptCompileError::Front(error) => error.to_string(),
        ScriptCompileError::Lower(error) => error.to_string(),
    })?;
    let function = oxide_core::Value::object(lowered.function);
    let handle = runtime.hold(function);
    let mut result = runtime.run_script(lowered.function);
    runtime.release(handle);
    if result.is_ok() {
        result = runtime.run_jobs().map(|()| oxide_core::Value::UNDEFINED);
    }
    result.map(drop).map_err(|thrown| {
        runtime
            .display(thrown.0)
            .unwrap_or_else(|_| "exception while printing the exception".into())
    })
}
