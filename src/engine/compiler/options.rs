//! Source compilation request options.

use crate::engine::compiler::hir::EvalKind;

/// Default filename used by the Rust convenience compile/eval APIs.
pub const DEFAULT_EVAL_FILENAME: &str = "<input>";

/// Named source compilation options.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompileOptions {
    pub filename: String,
    /// Allow collection once no function references the code (a REPL's line).
    /// Trees with deferred bodies are always collectible, even if false.
    pub transient: bool,
}

impl CompileOptions {
    #[must_use]
    pub fn new(filename: impl Into<String>) -> Self {
        Self {
            filename: filename.into(),
            transient: false,
        }
    }

    /// These options with [`CompileOptions::transient`] set.
    #[must_use]
    pub fn transient(mut self) -> Self {
        self.transient = true;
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
/// Per TARGET-DIRECT-EVAL-001, direct `eval` runs as indirect eval in the
/// global scope, so only indirect eval roots are compiled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvalCompileContext {
    pub kind: EvalKind,
}

impl EvalCompileContext {
    pub fn indirect() -> Self {
        Self {
            kind: EvalKind::Indirect,
        }
    }
}
