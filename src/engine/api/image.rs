//! Host-side compilation of classic script bundles for the core image loader.

pub use crate::engine::code::debug::DebugInfoMode;
#[cfg(feature = "compiler")]
pub use crate::engine::code::function::metadata::{
    DeclaredOwnership, PerceusFallbackIssue, PerceusFunctionReport, PerceusIssueKind,
    PerceusReportSpan,
};
pub use oxide_core::bytecode::image::{
    ImageError, image_engine_fingerprint, peek_image_fingerprint,
};

/// Whether `bytes` begins with the Oxide code image magic header.
#[inline]
pub fn is_script_image(bytes: &[u8]) -> bool {
    oxide_core::bytecode::image::has_magic(bytes)
}

/// Compile a classic script to an Oxide code image. The input is the exact
/// script bytes, without a package's trailing NUL terminator. Compilation
/// does not execute the script or install any application host bindings.
#[cfg(feature = "compiler")]
pub fn compile_script_image(source: &[u8], filename: &str) -> Result<Vec<u8>, String> {
    compile_script_image_with_debug(source, filename, DebugInfoMode::Full)
}

/// Compile an image using the selected source and position retention policy.
#[cfg(feature = "compiler")]
pub fn compile_script_image_with_debug(
    source: &[u8],
    filename: &str,
    debug: DebugInfoMode,
) -> Result<Vec<u8>, String> {
    compile_script_image_with_ts(source, filename, debug, false)
}

/// Compile an image with optional direct TypeScript parsing and type
/// specialization.
#[cfg(feature = "compiler")]
pub fn compile_script_image_with_ts(
    source: &[u8],
    filename: &str,
    debug: DebugInfoMode,
    typescript: bool,
) -> Result<Vec<u8>, String> {
    compile_script_image_with_diagnostics(source, filename, debug, typescript, false, false)
        .map(|(bytes, _)| bytes)
}

/// Compile an image with optional direct TypeScript parsing and Perceus diagnostics.
#[cfg(feature = "compiler")]
pub fn compile_script_image_with_diagnostics(
    source: &[u8],
    filename: &str,
    debug: DebugInfoMode,
    typescript: bool,
    perceus_warn: bool,
    perceus_report: bool,
) -> Result<(Vec<u8>, Vec<String>), String> {
    compile_script_image_with_reports(
        source,
        filename,
        debug,
        typescript,
        perceus_warn,
        perceus_report,
        &[],
    )
    .map(|(bytes, diags, _)| (bytes, diags))
}

/// Compile an image with optional direct TypeScript parsing, Perceus diagnostics,
/// declared parameter-0 ownership contracts, and structured Perceus function reports (`E1`).
/// Compiled `.oxc` script image plus Perceus warnings and structured function reports.
#[cfg(feature = "compiler")]
pub type CompiledScriptImageWithReports = (Vec<u8>, Vec<String>, Vec<PerceusFunctionReport>);

#[cfg(feature = "compiler")]
pub fn compile_script_image_with_reports(
    source: &[u8],
    filename: &str,
    debug: DebugInfoMode,
    typescript: bool,
    perceus_warn: bool,
    perceus_report: bool,
    declared_ownership: &[(String, DeclaredOwnership)],
) -> Result<CompiledScriptImageWithReports, String> {
    use crate::engine::api::core::compile::ScriptCompileError;
    let mut runtime = oxide_core::Runtime::new(oxide_core::RuntimeOptions::default())
        .map_err(|e| e.to_string())?;
    let typescript = typescript || crate::engine::compiler::is_typescript_filename(filename);
    let lowered = crate::engine::api::core::compile::compile_script_with_reports(
        &mut runtime.compiler(),
        source,
        filename,
        debug,
        typescript,
        true,
        perceus_warn,
        perceus_report,
        true,
        declared_ownership,
    )
    .map_err(|error| match error {
        ScriptCompileError::Front(error) => error.to_string(),
        ScriptCompileError::Lower(error) => error.to_string(),
    })?;
    let bytes = oxide_core::bytecode::image::encode_script(&runtime, lowered.function)
        .map_err(|e| e.to_string())?;
    Ok((bytes, lowered.diagnostics, lowered.reports))
}

/// Publish classic script source directly into a core runtime. A host that
/// supports source fallback may call this after rejecting an image.
#[cfg(feature = "compiler")]
pub fn compile_script_for_runtime(
    runtime: &mut oxide_core::Runtime,
    source: &[u8],
    filename: &str,
) -> Result<oxide_core::ObjectId, String> {
    publish_script(runtime, source, filename, DebugInfoMode::Full, false)
}

#[cfg(feature = "compiler")]
fn publish_script(
    runtime: &mut oxide_core::Runtime,
    source: &[u8],
    filename: &str,
    debug: DebugInfoMode,
    typescript: bool,
) -> Result<oxide_core::ObjectId, String> {
    use crate::engine::api::core::compile::ScriptCompileError;
    crate::engine::api::core::compile::compile_script_with_ts(
        &mut runtime.compiler(),
        source,
        filename,
        debug,
        typescript,
        true,
    )
    .map(|script| script.function)
    .map_err(|error| match error {
        ScriptCompileError::Front(error) => error.to_string(),
        ScriptCompileError::Lower(error) => error.to_string(),
    })
}

/// Attach the source compiler used by dynamic JavaScript compilation.
#[cfg(feature = "compiler")]
pub fn install_dynamic_compiler(runtime: &mut oxide_core::Runtime) {
    runtime.set_compiler(crate::engine::api::core::compile::compile_for_core);
}
