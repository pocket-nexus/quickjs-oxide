//! Source compilation request options.

use crate::engine::code::function::metadata::{
    ClosureVariableKind, DeclaredOwnership, EvalCallerProfile, EvalCallerVariableTarget, EvalKind,
    EvalRootBinding, EvalScopeKind,
};
use crate::engine::value::JsString;

/// Default filename used by the Rust convenience compile/eval APIs.
pub const DEFAULT_EVAL_FILENAME: &str = "<input>";

/// Whether `filename` carries a TypeScript source extension (`.ts`, `.mts`, `.cts`).
#[must_use]
pub fn is_typescript_filename(filename: &str) -> bool {
    let bytes = filename.as_bytes();
    let ends_ci = |ext: &[u8]| {
        bytes.len() >= ext.len() && bytes[bytes.len() - ext.len()..].eq_ignore_ascii_case(ext)
    };
    ends_ci(b".ts") || ends_ci(b".mts") || ends_ci(b".cts")
}

/// Named source compilation options.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompileOptions {
    pub filename: String,
    /// The code is freed once nothing names it (a REPL's line), instead of
    /// living as long as the runtime.
    pub transient: bool,
    /// Strip TypeScript type syntax directly during single-pass parsing and
    /// record explicit type/interface hints for Perceus & register lowering.
    pub typescript: bool,
    /// Enable Perceus ownership reuse, SROA, and `PackedStruct` lowering.
    /// Defaults to `true`; set to `false` for pure-GC differential testing.
    pub perceus: bool,
    /// Emit Perceus / `PackedStruct` fallback warnings (`--perceus-warn`).
    pub perceus_warn: bool,
    /// Emit per-function Perceus / `PackedStruct` summary report (`--perceus-report`).
    pub perceus_report: bool,
    /// Per-function declared parameter-0 ownership contracts (`(function_name, ownership)`).
    pub declared_ownership: Vec<(String, DeclaredOwnership)>,
}

impl CompileOptions {
    #[must_use]
    pub fn new(filename: impl Into<String>) -> Self {
        let filename = filename.into();
        let typescript = is_typescript_filename(&filename);
        Self {
            filename,
            transient: false,
            typescript,
            perceus: true,
            perceus_warn: false,
            perceus_report: false,
            declared_ownership: Vec::new(),
        }
    }

    /// These options with [`CompileOptions::transient`] set.
    #[must_use]
    pub fn transient(mut self) -> Self {
        self.transient = true;
        self
    }

    /// These options with [`CompileOptions::typescript`] enabled.
    #[must_use]
    pub fn typescript(mut self) -> Self {
        self.typescript = true;
        self
    }

    /// Explicitly set [`CompileOptions::typescript`].
    #[must_use]
    pub fn with_typescript(mut self, typescript: bool) -> Self {
        self.typescript = typescript;
        self
    }

    /// Explicitly set [`CompileOptions::perceus`].
    #[must_use]
    pub fn with_perceus(mut self, perceus: bool) -> Self {
        self.perceus = perceus;
        self
    }

    /// Enable [`CompileOptions::perceus_warn`].
    #[must_use]
    pub fn perceus_warn(mut self) -> Self {
        self.perceus_warn = true;
        self
    }

    /// Enable [`CompileOptions::perceus_report`].
    #[must_use]
    pub fn perceus_report(mut self) -> Self {
        self.perceus_report = true;
        self
    }

    /// Declare an expected parameter-0 ownership contract for `function_name` (`E1`).
    #[must_use]
    pub fn declare_ownership(
        mut self,
        function_name: impl Into<String>,
        ownership: DeclaredOwnership,
    ) -> Self {
        self.declared_ownership
            .push((function_name.into(), ownership));
        self
    }
}

impl Default for CompileOptions {
    fn default() -> Self {
        Self::new(DEFAULT_EVAL_FILENAME)
    }
}

/// Internal compilation context for one synthetic eval root.
///
/// A direct context compiles against the caller bindings it lists; the front
/// end's tests use it, and the register lowering declines direct eval code (a
/// direct `eval` runs as indirect eval). Indirect eval has no external bindings and resolves against the defining
/// realm's global environment. `caller_strict` is ignored for indirect eval,
/// matching QuickJS's `JS_EVAL_TYPE_INDIRECT` path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvalCompileContext {
    pub kind: EvalKind,
    pub caller_strict: bool,
    pub bindings: Box<[EvalRootBinding<JsString>]>,
    pub caller_profile: EvalCallerProfile,
    pub super_call_allowed: bool,
    pub super_allowed: bool,
    pub arguments_forbidden: bool,
}

impl EvalCompileContext {
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn direct(caller_strict: bool, bindings: Vec<EvalRootBinding<JsString>>) -> Self {
        let scope_count = bindings
            .iter()
            .map(|binding| usize::from(binding.scope) + 1)
            .max()
            .unwrap_or(0);
        let mut scope_kinds = vec![EvalScopeKind::FunctionRoot; scope_count];
        for binding in &bindings {
            if binding.kind == ClosureVariableKind::WithObject {
                scope_kinds[usize::from(binding.scope)] = EvalScopeKind::With;
            } else if binding.is_catch_parameter {
                scope_kinds[usize::from(binding.scope)] = EvalScopeKind::Catch;
            }
        }
        for (scope, scope_kind) in scope_kinds.iter_mut().enumerate() {
            let has_parameter_object = bindings.iter().any(|binding| {
                usize::from(binding.scope) == scope
                    && binding.kind == ClosureVariableKind::ArgEvalVariableObject
            });
            let has_body_object = bindings.iter().any(|binding| {
                usize::from(binding.scope) == scope
                    && binding.kind == ClosureVariableKind::EvalVariableObject
            });
            if has_parameter_object && !has_body_object {
                *scope_kind = EvalScopeKind::Parameter;
            }
        }
        let variable_target = if caller_strict {
            EvalCallerVariableTarget::StrictLocal
        } else {
            bindings
                .iter()
                .position(|binding| {
                    matches!(
                        binding.kind,
                        ClosureVariableKind::EvalVariableObject
                            | ClosureVariableKind::ArgEvalVariableObject
                    )
                })
                .and_then(|index| u16::try_from(index).ok())
                .map_or(
                    EvalCallerVariableTarget::Global,
                    EvalCallerVariableTarget::ExternalBinding,
                )
        };
        Self::direct_with_profile(
            caller_strict,
            bindings,
            EvalCallerProfile {
                scope_kinds: scope_kinds.into_boxed_slice(),
                variable_target,
            },
            false,
            false,
        )
    }

    pub fn direct_with_profile(
        caller_strict: bool,
        bindings: Vec<EvalRootBinding<JsString>>,
        caller_profile: EvalCallerProfile,
        super_call_allowed: bool,
        super_allowed: bool,
    ) -> Self {
        Self {
            kind: EvalKind::Direct,
            caller_strict,
            bindings: bindings.into_boxed_slice(),
            caller_profile,
            super_call_allowed,
            super_allowed,
            arguments_forbidden: false,
        }
    }

    pub fn indirect() -> Self {
        Self {
            kind: EvalKind::Indirect,
            caller_strict: false,
            bindings: Box::new([]),
            caller_profile: EvalCallerProfile {
                scope_kinds: Box::new([]),
                variable_target: EvalCallerVariableTarget::Global,
            },
            super_call_allowed: false,
            super_allowed: false,
            arguments_forbidden: false,
        }
    }
}
