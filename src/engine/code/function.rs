//! Runtime-independent compilation products.
pub mod metadata;
use crate::engine::code::bytecode::Instruction;
use crate::engine::code::debug::Pc2LineTable;

use crate::engine::value::{JsString, PrimitiveValue};
use oxide_regexp::CompiledRegExp;

use metadata::*;
use std::{error::Error, fmt, rc::Rc};

/// Why a value cannot enter a runtime-independent constant pool draft.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnlinkedConstantError {
    /// A template site must contain one or more aligned cooked/raw segments.
    InvalidTemplateObject,
}

impl fmt::Display for UnlinkedConstantError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidTemplateObject => formatter.write_str(
                "a template object requires equal non-empty cooked and raw segment lists",
            ),
        }
    }
}

impl Error for UnlinkedConstantError {}

/// Private representation keeps runtime independence structural.
///
/// Making the enum itself crate-visible would let any module construct
/// `Primitive(PrimitiveValue::Object(_))` and bypass the checked constructor.
#[derive(Debug)]
enum UnlinkedConstantKind {
    Primitive(PrimitiveValue),
    /// Source String lowered through QuickJS `emit_push_const(..., as_atom=1)`.
    /// The register lowering interns it into the runtime's atom table, as it
    /// does every string constant not spelling an integer index.
    AtomString(PrimitiveValue),
    /// Runtime-independent RegExp literal source and its compile-once matcher
    /// program. Both payloads are reference-counted leaves with no heap or
    /// atom identity, so the draft can be lowered into any runtime.
    RegExp {
        pattern: JsString,
        program: Rc<CompiledRegExp>,
    },
    /// Runtime-independent template-site data. The register lowering replaces
    /// this pair with the runtime's template object: a frozen cooked Array whose
    /// `raw` property points at the corresponding frozen raw Array.
    TemplateObject {
        cooked: Box<[Option<JsString>]>,
        raw: Box<[JsString]>,
    },
    Child(Box<UnlinkedFunction>),
}

/// One constant in a compiler draft, before the register lowering.
///
/// Primitive constants may contain undefined, null, booleans, numbers,
/// BigInts, and strings. RegExp constants own only pure-Rust String/Rc leaves.
/// Symbols are ECMAScript primitives but runtime-owned atom identities, so a
/// draft has no symbol constant.
#[derive(Debug)]
pub struct UnlinkedConstant(UnlinkedConstantKind);

impl UnlinkedConstant {
    /// Construct a runtime-independent primitive constant.
    ///
    /// # Errors
    ///
    /// Rejects object and symbol roots so an unlinked function cannot retain or
    /// combine runtime domains.
    pub fn primitive<T: TryInto<PrimitiveValue>>(value: T) -> Result<Self, UnlinkedConstantError>
    where
        UnlinkedConstantError: From<T::Error>,
    {
        let primitive = value.try_into().map_err(UnlinkedConstantError::from)?;
        Ok(Self(UnlinkedConstantKind::Primitive(primitive)))
    }

    /// Mark one compiler-produced String value for runtime atom
    /// canonicalization. Keeping this distinct from an ordinary primitive
    /// constant preserves QuickJS's non-atom constant-pool paths.
    #[must_use]
    pub fn atom_string(value: crate::engine::value::JsString) -> Self {
        Self(UnlinkedConstantKind::AtomString(PrimitiveValue::String(
            value,
        )))
    }

    /// Store one compile-once RegExp literal payload.
    #[must_use]
    pub fn regexp(pattern: JsString, program: Rc<CompiledRegExp>) -> Self {
        Self(UnlinkedConstantKind::RegExp { pattern, program })
    }

    /// Store one checked runtime-independent template-site payload.
    pub fn template_object(
        cooked: Vec<Option<JsString>>,
        raw: Vec<JsString>,
    ) -> Result<Self, UnlinkedConstantError> {
        if cooked.is_empty() || cooked.len() != raw.len() {
            return Err(UnlinkedConstantError::InvalidTemplateObject);
        }
        Ok(Self(UnlinkedConstantKind::TemplateObject {
            cooked: cooked.into_boxed_slice(),
            raw: raw.into_boxed_slice(),
        }))
    }

    /// Store one recursively compiled child-function draft.
    #[must_use]
    pub fn child(function: UnlinkedFunction) -> Self {
        Self(UnlinkedConstantKind::Child(Box::new(function)))
    }

    /// Borrow the primitive value, or return `None` for another constant kind.
    #[must_use]
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn as_primitive(&self) -> Option<&PrimitiveValue> {
        match &self.0 {
            UnlinkedConstantKind::Primitive(value) | UnlinkedConstantKind::AtomString(value) => {
                Some(value)
            }
            UnlinkedConstantKind::RegExp { .. }
            | UnlinkedConstantKind::TemplateObject { .. }
            | UnlinkedConstantKind::Child(_) => None,
        }
    }

    /// Borrow a RegExp literal payload, or return `None` for other constants.
    #[must_use]
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn as_regexp(&self) -> Option<(&JsString, &Rc<CompiledRegExp>)> {
        match &self.0 {
            UnlinkedConstantKind::RegExp { pattern, program } => Some((pattern, program)),
            UnlinkedConstantKind::Primitive(_)
            | UnlinkedConstantKind::AtomString(_)
            | UnlinkedConstantKind::TemplateObject { .. }
            | UnlinkedConstantKind::Child(_) => None,
        }
    }

    /// Borrow a template-site payload, or return `None` for other constants.
    #[must_use]
    pub fn as_template_object(&self) -> Option<(&[Option<JsString>], &[JsString])> {
        match &self.0 {
            UnlinkedConstantKind::TemplateObject { cooked, raw } => Some((cooked, raw)),
            _ => None,
        }
    }

    /// Borrow the child draft, or return `None` for another constant kind.
    #[must_use]
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn as_child(&self) -> Option<&UnlinkedFunction> {
        match &self.0 {
            UnlinkedConstantKind::Primitive(_)
            | UnlinkedConstantKind::AtomString(_)
            | UnlinkedConstantKind::RegExp { .. }
            | UnlinkedConstantKind::TemplateObject { .. } => None,
            UnlinkedConstantKind::Child(function) => Some(function),
        }
    }

    /// Mutably borrow a child-function draft during multi-module IR linking.
    #[cfg(feature = "ui")]
    pub(crate) fn as_child_mut(&mut self) -> Option<&mut UnlinkedFunction> {
        match &mut self.0 {
            UnlinkedConstantKind::Child(function) => Some(function),
            _ => None,
        }
    }
}

impl TryFrom<PrimitiveValue> for UnlinkedConstant {
    type Error = UnlinkedConstantError;

    fn try_from(value: PrimitiveValue) -> Result<Self, Self::Error> {
        Self::primitive(value)
    }
}

/// Mutable compiler output which has not entered a runtime domain yet.
///
/// The draft owns its vectors, but its fields stay private. The register
/// lowering (`compiler::register`) reads it through the accessors, lowers its
/// child functions first, interns the atoms it needs into the runtime, and
/// publishes each lowered unit into the runtime's code store, which validates
/// it. The lowering checks the stack code's operand-stack flow as it goes.
/// Published code therefore has no mutation path back to this draft.
/// Oversized TypeScript interface entry: `(name, line, col, field_count)`.
pub type TsOversizedEntry = (Box<str>, u32, u32, usize);

#[derive(Debug)]
pub struct UnlinkedFunction {
    code: Vec<Instruction>,
    constants: Vec<UnlinkedConstant>,
    metadata: FunctionMetadata,
    parameter_environment: Option<ParameterEnvironmentLayout>,
    func_name: Option<crate::engine::value::JsString>,
    argument_definitions: Vec<UnlinkedVariableDefinition>,
    local_definitions: Vec<UnlinkedVariableDefinition>,
    closure_variables: Vec<ClosureVariable>,
    eval_environments: Vec<EvalEnvironment<JsString>>,
    debug: Option<UnlinkedFunctionDebug>,
    ts_schemas: Option<std::rc::Rc<[metadata::TsStructSchema]>>,
    ts_oversized: Option<Box<[TsOversizedEntry]>>,
}

/// Runtime-independent form of QuickJS's `JSVarDef`/argument metadata.
///
/// Names remain optional because synthetic locals do not have an observable
/// identifier. The register lowering interns a name where the lowered code
/// needs it as a property key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnlinkedVariableDefinition {
    pub name: Option<crate::engine::value::JsString>,
    pub is_lexical: bool,
    pub is_const: bool,
    /// The lexical binding belongs to a nested scope evaluated wholly before
    /// the formal-parameter/body boundary.  Parameter-environment cells use
    /// their dedicated layout and leave this flag clear.
    pub is_parameter_initializer: bool,
    pub kind: ClosureVariableKind,
    /// Optional TypeScript type annotation hint (`Unknown` in JS mode).
    pub ts_hint: metadata::TsTypeHint,
}

impl UnlinkedVariableDefinition {
    /// Construct an ordinary mutable argument/local definition.
    #[must_use]
    pub const fn ordinary(name: Option<crate::engine::value::JsString>) -> Self {
        Self {
            name,
            is_lexical: false,
            is_const: false,
            is_parameter_initializer: false,
            kind: ClosureVariableKind::Normal,
            ts_hint: metadata::TsTypeHint::Unknown,
        }
    }

    /// Construct a block-scoped mutable or immutable definition.
    #[must_use]
    pub const fn lexical(name: Option<crate::engine::value::JsString>, is_const: bool) -> Self {
        Self {
            name,
            is_lexical: true,
            is_const,
            is_parameter_initializer: false,
            kind: ClosureVariableKind::Normal,
            ts_hint: metadata::TsTypeHint::Unknown,
        }
    }

    /// Attach a TypeScript type hint to this binding.
    #[must_use]
    pub const fn with_ts_hint(mut self, ts_hint: metadata::TsTypeHint) -> Self {
        self.ts_hint = ts_hint;
        self
    }

    /// Retain compiler-authored parameter-initializer scope provenance for the
    /// register lowering.
    #[must_use]
    pub const fn with_parameter_initializer(mut self, value: bool) -> Self {
        self.is_parameter_initializer = value;
        self
    }

    fn function_name(name: Option<crate::engine::value::JsString>, is_const: bool) -> Self {
        Self {
            name,
            is_lexical: false,
            is_const,
            is_parameter_initializer: false,
            kind: ClosureVariableKind::FunctionName,
            ts_hint: metadata::TsTypeHint::Unknown,
        }
    }

    fn arg_eval_variable_object() -> Self {
        Self {
            name: Some(crate::engine::value::JsString::from_static("<arg_var>")),
            is_lexical: false,
            is_const: false,
            is_parameter_initializer: false,
            kind: ClosureVariableKind::ArgEvalVariableObject,
            ts_hint: metadata::TsTypeHint::Unknown,
        }
    }

    pub fn with_object() -> Self {
        Self {
            name: Some(crate::engine::value::JsString::from_static("<with>")),
            is_lexical: false,
            is_const: false,
            is_parameter_initializer: false,
            kind: ClosureVariableKind::WithObject,
            ts_hint: metadata::TsTypeHint::Unknown,
        }
    }
}

/// Runtime-independent debug payload produced by the compiler.
///
/// The register lowering copies the filename into every lowered function.
/// Function source is an independent byte copy so a nested closure does not
/// retain its complete enclosing script.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnlinkedFunctionDebug {
    pub filename: crate::engine::value::JsString,
    pub pc2line: Option<Pc2LineTable>,
    pub source: Option<Box<[u8]>>,
}

impl UnlinkedFunction {
    /// Assemble a compiler draft with producer-authored binding definitions.
    /// The register lowering lays out the function's registers and captures
    /// from them.
    #[must_use]
    pub fn new(
        code: Vec<Instruction>,
        constants: Vec<UnlinkedConstant>,
        metadata: FunctionMetadata,
        argument_definitions: Vec<UnlinkedVariableDefinition>,
        local_definitions: Vec<UnlinkedVariableDefinition>,
        closure_variables: Vec<ClosureVariable>,
    ) -> Self {
        Self {
            code,
            constants,
            metadata,
            parameter_environment: None,
            func_name: None,
            argument_definitions,
            local_definitions,
            closure_variables,
            eval_environments: Vec::new(),
            debug: None,
            ts_schemas: None,
            ts_oversized: None,
        }
    }

    /// Attach the compilation unit's shared TypeScript interface/struct schema table.
    #[must_use]
    pub fn with_ts_schemas(
        mut self,
        ts_schemas: Option<std::rc::Rc<[metadata::TsStructSchema]>>,
    ) -> Self {
        self.ts_schemas = ts_schemas;
        self
    }

    /// Attach oversized TypeScript interface metadata (`(name, line, col, field_count)`) for `--perceus-warn`.
    #[must_use]
    pub fn with_ts_oversized(mut self, ts_oversized: Option<Box<[TsOversizedEntry]>>) -> Self {
        self.ts_oversized = ts_oversized;
        self
    }

    /// Oversized TypeScript interfaces (`> 64` fields) recorded on the root unit.
    #[must_use]
    pub fn ts_oversized(&self) -> &[TsOversizedEntry] {
        self.ts_oversized.as_deref().unwrap_or(&[])
    }

    /// The compilation unit's TypeScript struct schemas (empty slice in JS mode).
    #[must_use]
    pub fn ts_schemas(&self) -> &[metadata::TsStructSchema] {
        self.ts_schemas.as_deref().unwrap_or(&[])
    }

    /// Attach the compiler-produced lexical-environment descriptors used by
    /// syntactic direct-eval instructions in this function.
    #[must_use]
    pub fn with_eval_environments(
        mut self,
        eval_environments: Vec<EvalEnvironment<JsString>>,
    ) -> Self {
        self.eval_environments = eval_environments;
        self
    }

    /// Attach the exact parentless parameter-scope ABI. An empty layout is
    /// retained rather than folded into `None` because environment existence
    /// is observable independently from authored BoundName count.
    #[must_use]
    pub fn with_parameter_environment(
        mut self,
        layout: Option<ParameterEnvironmentLayout>,
    ) -> Self {
        self.parameter_environment = layout;
        if let Some(index) = self
            .parameter_environment
            .as_ref()
            .and_then(|layout| layout.arg_eval_variable_object_local)
            && let Some(definition) = self.local_definitions.get_mut(usize::from(index))
        {
            *definition = UnlinkedVariableDefinition::arg_eval_variable_object();
        }
        self
    }

    /// Attach the source-level intrinsic name of a function expression.
    #[must_use]
    pub fn with_name(mut self, name: Option<crate::engine::value::JsString>) -> Self {
        self.func_name = name.clone();
        if let Some(index) = self.metadata.function_name_local
            && let Some(definition) = self.local_definitions.get_mut(usize::from(index))
        {
            *definition = UnlinkedVariableDefinition::function_name(name, self.metadata.strict);
        }
        self
    }

    /// Attach compiler-produced source metadata before lowering.
    #[must_use]
    pub fn with_debug(mut self, debug: UnlinkedFunctionDebug) -> Self {
        self.debug = Some(debug);
        self
    }

    #[must_use]
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn code(&self) -> &[Instruction] {
        &self.code
    }

    #[must_use]
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn constants(&self) -> &[UnlinkedConstant] {
        &self.constants
    }

    #[must_use]
    #[cfg_attr(not(test), allow(dead_code))]
    pub const fn metadata(&self) -> &FunctionMetadata {
        &self.metadata
    }

    #[must_use]
    #[cfg_attr(not(test), allow(dead_code))]
    pub const fn parameter_environment(&self) -> Option<&ParameterEnvironmentLayout> {
        self.parameter_environment.as_ref()
    }

    #[must_use]
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn func_name(&self) -> Option<&crate::engine::value::JsString> {
        self.func_name.as_ref()
    }

    #[must_use]
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn closure_variables(&self) -> &[ClosureVariable] {
        &self.closure_variables
    }

    #[must_use]
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn argument_definitions(&self) -> &[UnlinkedVariableDefinition] {
        &self.argument_definitions
    }

    #[must_use]
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn local_definitions(&self) -> &[UnlinkedVariableDefinition] {
        &self.local_definitions
    }

    #[must_use]
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn eval_environments(&self) -> &[EvalEnvironment<JsString>] {
        &self.eval_environments
    }

    /// Moves every function's source text out of the tree, children before
    /// their parent: the order the register lowering publishes units in.
    pub(crate) fn take_sources(&mut self, sources: &mut Vec<Option<Box<[u8]>>>) {
        for constant in &mut self.constants {
            if let UnlinkedConstantKind::Child(child) = &mut constant.0 {
                child.take_sources(sources);
            }
        }
        sources.push(self.debug.as_mut().and_then(|debug| debug.source.take()));
    }

    #[cfg_attr(not(test), allow(dead_code))]
    #[must_use]
    pub const fn debug(&self) -> Option<&UnlinkedFunctionDebug> {
        self.debug.as_ref()
    }

    #[cfg(feature = "ui")]
    #[allow(dead_code)]
    pub(crate) fn set_debug_filename(&mut self, filename: crate::engine::value::JsString) {
        if let Some(dbg) = &mut self.debug {
            dbg.filename = filename;
        } else {
            self.debug = Some(UnlinkedFunctionDebug {
                filename,
                pc2line: None,
                source: None,
            });
        }
    }

    #[cfg(feature = "ui")]
    #[allow(dead_code)]
    pub(crate) fn closure_variables_mut(&mut self) -> &mut Vec<ClosureVariable> {
        &mut self.closure_variables
    }

    #[cfg(feature = "ui")]
    #[allow(dead_code)]
    pub(crate) fn constants_mut(&mut self) -> &mut Vec<UnlinkedConstant> {
        &mut self.constants
    }

    #[cfg(feature = "ui")]
    #[allow(dead_code)]
    pub(crate) fn metadata_mut(&mut self) -> &mut FunctionMetadata {
        &mut self.metadata
    }

    #[cfg(feature = "ui")]
    #[allow(dead_code)]
    pub(crate) fn local_definitions_mut(&mut self) -> &mut Vec<UnlinkedVariableDefinition> {
        &mut self.local_definitions
    }

    #[cfg(feature = "ui")]
    #[allow(dead_code)]
    pub(crate) fn argument_definitions_mut(&mut self) -> &mut Vec<UnlinkedVariableDefinition> {
        &mut self.argument_definitions
    }

    #[cfg(feature = "ui")]
    #[allow(clippy::type_complexity)]
    pub(crate) fn into_parts(
        self,
    ) -> (
        Vec<Instruction>,
        Vec<UnlinkedConstant>,
        FunctionMetadata,
        Vec<UnlinkedVariableDefinition>,
        Vec<UnlinkedVariableDefinition>,
        Vec<ClosureVariable>,
    ) {
        (
            self.code,
            self.constants,
            self.metadata,
            self.argument_definitions,
            self.local_definitions,
            self.closure_variables,
        )
    }
}

impl From<std::convert::Infallible> for UnlinkedConstantError {
    fn from(value: std::convert::Infallible) -> Self {
        match value {}
    }
}
