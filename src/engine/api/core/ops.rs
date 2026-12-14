//! The operations `Context` and a host function's `Scope` share, written
//! once on [`View`] and listed once in [`js_ops!`], which makes each an
//! inherent method of both handles and a method of the [`Js`] trait.

use std::any::Any;
use std::rc::Rc;

use oxide_core::heap::string::StringRepr;
use oxide_core::{Intrinsic, NativeCx, RootMark};

use super::RuntimeError;
use super::buffer::{TypedArrayKind, TypedArrayView};
#[cfg(feature = "compiler")]
use super::compile::{ScriptCompileError, syntax_location};
#[cfg(feature = "compiler")]
use super::context::EvalOptions;
use super::context::{Context, FunctionBytecodeRef, ModuleBytecodeRef, QjsHelpers};
use super::convert::{FromJs, IntoJs, IntoJsArgs};
use super::function::{FunctionOptions, HostFunction, Raw, Scope, host_body};
use super::promise::PromiseCapability;
use super::property::key_sealed::Sealed as _;
use super::property::{
    AccessorValue, CachedKey, CompleteOrdinaryPropertyDescriptor, DescriptorField, IntoPropertyKey,
    Key, OrdinaryPropertyDescriptor, PropertyKey, WellKnownSymbol,
};
#[cfg(feature = "compiler")]
use super::runtime::Preloaded;
use super::runtime::{PromiseSnapshot, PromiseState, Shared, slot};
use super::value::{CallableRef, ObjectRef, Slot, SymbolRef, Value};
#[cfg(feature = "compiler")]
use crate::engine::api::error::Error;
use crate::engine::api::error::NativeErrorKind;
#[cfg(feature = "compiler")]
use crate::engine::compiler::CompileOptions;
use crate::engine::value::JsString;
use crate::engine::value::bigint::JsBigInt;

/// What every operation returns.
pub type JsResult<T> = Result<T, RuntimeError>;

/// The engine borrowed for operations: the core's view, the runtime it
/// belongs to, and the root-stack mark its temporaries are cut back to when
/// it drops.
pub(crate) struct View<'a> {
    pub(crate) core: NativeCx<'a>,
    pub(crate) shared: &'a Rc<Shared>,
    mark: RootMark,
}

impl Drop for View<'_> {
    fn drop(&mut self) {
        self.core.heap_mut().roots().truncate(self.mark);
    }
}

impl<'a> View<'a> {
    pub(crate) fn new(mut core: NativeCx<'a>, shared: &'a Rc<Shared>) -> Self {
        let mark = core.heap_mut().roots().mark();
        View { core, shared, mark }
    }
}

impl View<'_> {
    // ---- values ----

    /// Copies a core value out: primitives as data, objects and symbols as
    /// new handles. `value` must still be live (just returned or rooted).
    pub(crate) fn lift(&mut self, value: oxide_core::Value) -> JsResult<Value> {
        use oxide_core::value::Kind;
        Ok(match value.kind() {
            Kind::Undefined => Value::Undefined,
            Kind::Null => Value::Null,
            Kind::Bool => Value::Bool(value.as_bool().unwrap_or(false)),
            Kind::Int32 => Value::Int(value.as_int32().unwrap_or(0)),
            Kind::Number => Value::Float(value.as_f64().unwrap_or(f64::NAN)),
            Kind::String => Value::String({
                let len = self
                    .core
                    .string_repr(value)
                    .map(|repr| match repr.as_slice() {
                        oxide_core::heap::string::StringSlice::OneByte(units) => units.len(),
                        oxide_core::heap::string::StringSlice::TwoByte(units) => units.len(),
                    });
                match len {
                    Some(len) => {
                        let core_slot = (len > oxide_core::heap::string::INLINE_ONE_BYTE_MAX
                            && !self.core.is_non_retaining()
                            && !self.core.heap().is_unique_value(value))
                        .then(|| slot(self.shared, self.core.hold(value), value));
                        let slice = self.core.string_repr(value).expect("a string").as_slice();
                        JsString::from_core_slice(slice, core_slot)?
                    }
                    None => JsString::from_static(""),
                }
            }),
            Kind::BigInt => {
                let (negative, short) = match self.core.bigint_parts(value) {
                    Some((neg, limbs)) => (neg, JsBigInt::short_i64_from_parts(neg, limbs)),
                    None => return Ok(Value::BigInt(JsBigInt::zero())),
                };
                if let Some(short) = short {
                    Value::BigInt(JsBigInt::from_short_i64(short))
                } else {
                    let core_slot = (!self.core.is_non_retaining())
                        .then(|| slot(self.shared, self.core.hold(value), value));
                    let (_, limbs) = self.core.bigint_parts(value).expect("a BigInt");
                    Value::BigInt(JsBigInt::from_core_parts(negative, limbs, core_slot))
                }
            }
            Kind::Symbol => {
                if self.core.is_non_retaining() {
                    return Err(RuntimeError::Invariant(
                        "non-retaining host function cannot retain a Symbol handle",
                    ));
                }
                Value::Symbol(SymbolRef {
                    slot: slot(self.shared, self.core.hold(value), value),
                })
            }
            Kind::Object | Kind::Struct => {
                if self.core.is_non_retaining() {
                    return Err(RuntimeError::Invariant(
                        "non-retaining host function cannot retain an Object handle",
                    ));
                }
                Value::Object(ObjectRef {
                    slot: slot(self.shared, self.core.hold(value), value),
                })
            }
            _ => Value::Undefined,
        })
    }

    pub(crate) fn lift_object(&mut self, object: oxide_core::ObjectId) -> JsResult<ObjectRef> {
        if self.core.is_non_retaining() {
            return Err(RuntimeError::Invariant(
                "non-retaining host function cannot retain an Object handle",
            ));
        }
        let value = oxide_core::Value::object(object);
        Ok(ObjectRef {
            slot: slot(self.shared, self.core.hold(value), value),
        })
    }

    pub(crate) fn lift_saturated_object(&mut self, object: oxide_core::ObjectId) -> ObjectRef {
        let value = oxide_core::Value::object(object);
        ObjectRef {
            slot: slot(self.shared, self.core.hold_saturated(value), value),
        }
    }

    pub(crate) fn lower_js_string(&mut self, text: &JsString) -> JsResult<oxide_core::Value> {
        if let Some(cached) = text.core_slot()
            && cached.of(self.shared)
        {
            return Ok(cached.value);
        }
        let value = match (text.flat_latin1(), text.flat_utf16()) {
            (Some(units), _) => self.core.new_string_repr(StringRepr::from_one_byte(units)),
            (_, Some(units)) => self.core.new_string_units(units),
            _ => self
                .core
                .new_string_units(&text.utf16_units().collect::<Vec<_>>()),
        }?;
        self.temp(value);
        Ok(value)
    }

    pub(crate) fn lower_bigint(&mut self, big: &JsBigInt) -> JsResult<oxide_core::Value> {
        if let Some(cached) = big.core_slot()
            && cached.of(self.shared)
        {
            return Ok(cached.value);
        }
        let value =
            big.with_limbs(|negative, limbs| self.core.new_bigint_limbs(negative, limbs))?;
        self.temp(value);
        Ok(value)
    }

    /// The core value of `value`, rooted until the view drops.
    pub(crate) fn lower(&mut self, value: &Value) -> JsResult<oxide_core::Value> {
        let lowered = match value {
            Value::Undefined => oxide_core::Value::UNDEFINED,
            Value::Null => oxide_core::Value::NULL,
            Value::Bool(value) => oxide_core::Value::bool(*value),
            Value::Int(value) => oxide_core::Value::int32(*value),
            Value::Float(value) => oxide_core::Value::number(*value),
            Value::String(text) => self.lower_js_string(text)?,
            Value::BigInt(big) => self.lower_bigint(big)?,
            Value::Symbol(symbol) => self.own(symbol.slot.as_ref())?,
            Value::Object(object) => self.own(object.slot.as_ref())?,
        };
        Ok(lowered)
    }

    pub(crate) fn lower_all(&mut self, values: &[Value]) -> JsResult<Vec<oxide_core::Value>> {
        values.iter().map(|value| self.lower(value)).collect()
    }

    /// The value a handle of this runtime holds.
    pub(crate) fn own(&self, slot: &Slot) -> JsResult<oxide_core::Value> {
        if slot.of(self.shared) {
            Ok(slot.value)
        } else if slot.shared.strong_count() == 0 {
            Err(RuntimeError::Invariant("a value of a dropped runtime"))
        } else {
            Err(RuntimeError::Invariant("a value of another runtime"))
        }
    }

    pub(crate) fn object(&mut self, object: &ObjectRef) -> JsResult<oxide_core::ObjectId> {
        let val = self.own(&object.slot)?;
        if let Some(id) = val.as_object() {
            Ok(id)
        } else if let Some(sid) = val.as_struct() {
            self.core
                .heap_mut()
                .inflate_struct(sid)
                .map_err(|_| RuntimeError::OutOfMemory)
        } else {
            Err(RuntimeError::Invariant("an object reference"))
        }
    }

    fn function(&mut self, callable: &CallableRef) -> JsResult<oxide_core::Value> {
        Ok(oxide_core::Value::object(
            self.object(callable.as_object())?,
        ))
    }

    pub(crate) fn temp(&mut self, value: oxide_core::Value) {
        if value.is_heap() {
            self.core.heap_mut().saturate_value_rc(value);
            self.core.heap_mut().roots().push(value);
        }
    }

    pub(crate) fn key_str(&mut self, text: &str) -> JsResult<oxide_core::PropertyKey> {
        let key = self.core.key(text)?;
        if let Some(value) = key.heap_value() {
            self.temp(value);
        }
        Ok(key)
    }

    pub(crate) fn key_latin1(&mut self, bytes: &[u8]) -> JsResult<oxide_core::PropertyKey> {
        let key = self.core.key_latin1(bytes)?;
        if let Some(value) = key.heap_value() {
            self.temp(value);
        }
        Ok(key)
    }

    pub(crate) fn key_js_string(&mut self, text: &JsString) -> JsResult<oxide_core::PropertyKey> {
        let key = match (text.flat_latin1(), text.flat_utf16()) {
            (Some(bytes), _) => self.core.key_latin1(bytes)?,
            (_, Some(units)) => self.core.key_from_units(units)?,
            _ => {
                let units: Vec<u16> = text.utf16_units().collect();
                self.core.key_from_units(&units)?
            }
        };
        if let Some(value) = key.heap_value() {
            self.temp(value);
        }
        Ok(key)
    }

    /// The core key of `key`, rooted until the view drops.
    pub(crate) fn key(&mut self, prop_key: &PropertyKey) -> JsResult<oxide_core::PropertyKey> {
        if let Some(cached) = prop_key.cached.get()
            && cached.slot.of(self.shared)
        {
            return Ok(cached.key);
        }
        match &prop_key.key {
            Key::Index(index) => (*index).into_core_key(self),
            Key::String(text) => {
                let core_key = self.key_js_string(text)?;
                if !self.core.is_non_retaining()
                    && prop_key.cached.get().is_none()
                    && let Some(atom_val) = core_key.heap_value()
                {
                    let handle_slot = slot(self.shared, self.core.hold(atom_val), atom_val);
                    let _ = prop_key.cached.set(CachedKey {
                        key: core_key,
                        slot: handle_slot,
                    });
                }
                Ok(core_key)
            }
            Key::Symbol(symbol) => symbol.into_core_key(self),
        }
    }

    /// The API key of a core key.
    pub(crate) fn lift_key(&mut self, key: oxide_core::PropertyKey) -> JsResult<PropertyKey> {
        use oxide_core::KeyKind;
        Ok(match key.kind() {
            KeyKind::Index(index) => PropertyKey::uncached(Key::Index(index)),
            KeyKind::String(id) => {
                let atom_val = oxide_core::Value::string(id);
                let slice = self.core.heap().string(id).repr().as_slice();
                let text = JsString::from_core_slice(slice, None)?;
                if self.core.is_non_retaining() {
                    PropertyKey::uncached(Key::String(text))
                } else {
                    let handle_slot = slot(self.shared, self.core.hold(atom_val), atom_val);
                    PropertyKey::with_cache(
                        Key::String(text),
                        CachedKey {
                            key,
                            slot: handle_slot,
                        },
                    )
                }
            }
            KeyKind::Symbol(id) => match self.lift(oxide_core::Value::symbol(id))? {
                Value::Symbol(symbol) => PropertyKey::uncached(Key::Symbol(symbol)),
                _ => return Err(RuntimeError::Invariant("a symbol key")),
            },
        })
    }

    /// The error a throw returns: the thrown value, lifted. An interrupt is
    /// `Interrupted`, and the outermost entry ends its unwinding.
    pub(crate) fn thrown(&mut self, thrown: oxide_core::Throw) -> RuntimeError {
        if self.core.is_interrupted() {
            if self.core.owns_code() {
                self.core.clear_interrupted();
            }
            return RuntimeError::Interrupted;
        }
        let out_of_memory = self.core.intrinsic(Intrinsic::OutOfMemoryError);
        if thrown.0.as_object() == Some(out_of_memory) {
            return RuntimeError::OutOfMemory;
        }
        match self.lift(thrown.0) {
            Ok(value) => RuntimeError::Exception(value),
            Err(error) => error,
        }
    }

    /// Converts a core result, lifting a throw.
    pub(crate) fn complete(
        &mut self,
        result: Result<oxide_core::Value, oxide_core::Throw>,
    ) -> JsResult<Value> {
        match result {
            Ok(value) => self.lift(value),
            Err(thrown) => Err(self.thrown(thrown)),
        }
    }

    pub(crate) fn complete_with<T>(&mut self, result: Result<T, oxide_core::Throw>) -> JsResult<T> {
        result.map_err(|thrown| self.thrown(thrown))
    }

    /// A descriptor in the core's form, its values rooted until the view
    /// drops. Accessor fields that are not callable were rejected by the
    /// type already.
    fn lower_descriptor(
        &mut self,
        descriptor: &OrdinaryPropertyDescriptor,
    ) -> JsResult<oxide_core::PropertyDescriptor> {
        let accessor = |view: &mut Self, field: &DescriptorField<AccessorValue>| match field {
            DescriptorField::Absent => Ok(None),
            DescriptorField::Present(AccessorValue::Undefined) => {
                Ok(Some(oxide_core::Value::UNDEFINED))
            }
            DescriptorField::Present(AccessorValue::Callable(function)) => {
                view.own(&function.0.slot).map(Some)
            }
        };
        Ok(oxide_core::PropertyDescriptor {
            value: match &descriptor.value {
                DescriptorField::Absent => None,
                DescriptorField::Present(value) => Some(self.lower(value)?),
            },
            get: accessor(self, &descriptor.get)?,
            set: accessor(self, &descriptor.set)?,
            writable: descriptor.writable.into_option(),
            enumerable: descriptor.enumerable.into_option(),
            configurable: descriptor.configurable.into_option(),
        })
    }

    fn lift_descriptor(
        &mut self,
        descriptor: oxide_core::PropertyDescriptor,
    ) -> JsResult<CompleteOrdinaryPropertyDescriptor> {
        if descriptor.is_accessor() {
            let callable = |view: &mut Self, value: Option<oxide_core::Value>| {
                Ok::<_, RuntimeError>(match value {
                    Some(value) if !value.is_undefined() => match view.lift(value)? {
                        Value::Object(object) => Some(CallableRef(object)),
                        _ => None,
                    },
                    _ => None,
                })
            };
            Ok(CompleteOrdinaryPropertyDescriptor::Accessor {
                get: callable(self, descriptor.get)?,
                set: callable(self, descriptor.set)?,
                enumerable: descriptor.enumerable.unwrap_or(false),
                configurable: descriptor.configurable.unwrap_or(false),
            })
        } else {
            let value = descriptor.value.unwrap_or(oxide_core::Value::UNDEFINED);
            Ok(CompleteOrdinaryPropertyDescriptor::Data {
                value: self.lift(value)?,
                writable: descriptor.writable.unwrap_or(false),
                enumerable: descriptor.enumerable.unwrap_or(false),
                configurable: descriptor.configurable.unwrap_or(false),
            })
        }
    }

    /// The error for an operation a host function cannot run, because the
    /// running loop borrows what it needs.
    fn modules_supported(&mut self) -> JsResult<()> {
        if self.core.owns_code() {
            Ok(())
        } else {
            Err(RuntimeError::Unsupported("modules inside a host function"))
        }
    }

    // ---- scripts ----

    #[cfg(feature = "compiler")]
    pub(crate) fn eval(&mut self, source: &str) -> JsResult<Value> {
        self.eval_bytes(source.as_bytes())
    }

    #[cfg(feature = "compiler")]
    pub(crate) fn eval_as<T: FromJs>(&mut self, source: &str) -> JsResult<T> {
        let script = self.compile_bytes(source.as_bytes())?;
        let function = self.object(script.function())?;
        let result = self.core.run_script(function);
        let raw = self.complete_with(result)?;
        T::from_core_js(self, raw)
    }

    #[cfg(feature = "compiler")]
    pub(crate) fn eval_bytes(&mut self, source: &[u8]) -> JsResult<Value> {
        self.eval_bytes_with_filename(source, crate::engine::compiler::DEFAULT_EVAL_FILENAME)
    }

    #[cfg(feature = "compiler")]
    pub(crate) fn eval_with_filename(&mut self, source: &str, filename: &str) -> JsResult<Value> {
        self.eval_bytes_with_filename(source.as_bytes(), filename)
    }

    #[cfg(feature = "compiler")]
    pub(crate) fn eval_with_options(
        &mut self,
        source: &str,
        options: &EvalOptions,
    ) -> JsResult<Value> {
        self.eval_bytes_with_options(source.as_bytes(), options)
    }

    #[cfg(feature = "compiler")]
    pub(crate) fn eval_bytes_with_options(
        &mut self,
        source: &[u8],
        options: &EvalOptions,
    ) -> JsResult<Value> {
        let script = self.compile_script_bytes_with_diag(
            source,
            &options.filename,
            options.transient,
            options.typescript
                || crate::engine::compiler::is_typescript_filename(&options.filename),
            options.perceus,
            options.perceus_warn,
            options.perceus_report,
            &options.declared_ownership,
        )?;
        self.execute(&script)
    }

    #[cfg(feature = "compiler")]
    pub(crate) fn eval_bytes_with_filename(
        &mut self,
        source: &[u8],
        filename: &str,
    ) -> JsResult<Value> {
        let script = self.compile_bytes_with_filename(source, filename)?;
        self.execute(&script)
    }

    #[cfg(feature = "compiler")]
    pub(crate) fn compile(&mut self, source: &str) -> JsResult<FunctionBytecodeRef> {
        self.compile_bytes(source.as_bytes())
    }

    #[cfg(feature = "compiler")]
    pub(crate) fn compile_bytes(&mut self, source: &[u8]) -> JsResult<FunctionBytecodeRef> {
        self.compile_bytes_with_filename(source, crate::engine::compiler::DEFAULT_EVAL_FILENAME)
    }

    #[cfg(feature = "compiler")]
    pub(crate) fn compile_with_filename(
        &mut self,
        source: &str,
        filename: &str,
    ) -> JsResult<FunctionBytecodeRef> {
        self.compile_bytes_with_filename(source.as_bytes(), filename)
    }

    #[cfg(feature = "compiler")]
    pub(crate) fn compile_with_options(
        &mut self,
        source: &str,
        options: &CompileOptions,
    ) -> JsResult<FunctionBytecodeRef> {
        self.compile_bytes_with_options(source.as_bytes(), options)
    }

    #[cfg(feature = "compiler")]
    pub(crate) fn compile_bytes_with_options(
        &mut self,
        source: &[u8],
        options: &CompileOptions,
    ) -> JsResult<FunctionBytecodeRef> {
        self.compile_script_bytes_with_diag(
            source,
            &options.filename,
            options.transient,
            options.typescript
                || crate::engine::compiler::is_typescript_filename(&options.filename),
            options.perceus,
            options.perceus_warn,
            options.perceus_report,
            &options.declared_ownership,
        )
    }

    #[cfg(feature = "compiler")]
    pub(crate) fn compile_bytes_with_filename(
        &mut self,
        source: &[u8],
        filename: &str,
    ) -> JsResult<FunctionBytecodeRef> {
        self.compile_script_bytes_with_diag(
            source,
            filename,
            false,
            crate::engine::compiler::is_typescript_filename(filename),
            true,
            false,
            false,
            &[],
        )
    }

    /// Compiles `source` as a script named `filename`; `transient` code goes
    /// in the heap, which frees it once no function names it. Inside a host
    /// function all code is transient.
    #[cfg(feature = "compiler")]
    #[allow(clippy::too_many_arguments)]
    fn compile_script_bytes_with_diag(
        &mut self,
        source: &[u8],
        filename: &str,
        transient: bool,
        typescript: bool,
        perceus: bool,
        perceus_warn: bool,
        perceus_report: bool,
        declared_ownership: &[(
            String,
            crate::engine::code::function::metadata::DeclaredOwnership,
        )],
    ) -> JsResult<FunctionBytecodeRef> {
        let debug_info = self.shared.debug_info.get();
        let warn = perceus_warn || self.shared.perceus_warn.get();
        let report = perceus_report || self.shared.perceus_report.get();
        let collect_reports = warn
            || report
            || self.shared.perceus_collect_reports.get()
            || !declared_ownership.is_empty();
        let lowered = {
            let mut compiler = self.core.compiler(transient);
            super::compile::compile_script_with_reports(
                &mut compiler,
                source,
                filename,
                debug_info,
                typescript,
                perceus,
                warn,
                report,
                collect_reports,
                declared_ownership,
            )
        };
        match lowered {
            Ok(mut lowered) => {
                if !lowered.diagnostics.is_empty() {
                    self.shared
                        .perceus_diagnostics
                        .borrow_mut()
                        .extend(std::mem::take(&mut lowered.diagnostics));
                }
                if !lowered.reports.is_empty() {
                    self.shared
                        .perceus_reports
                        .borrow_mut()
                        .extend(std::mem::take(&mut lowered.reports));
                }
                Ok(FunctionBytecodeRef::new(
                    self.lift_object(lowered.function)?,
                    #[cfg(test)]
                    source,
                    #[cfg(test)]
                    filename,
                    #[cfg(test)]
                    debug_info,
                    #[cfg(test)]
                    typescript,
                ))
            }
            Err(ScriptCompileError::Front(error)) => {
                Err(self.throw_compile_error(&error, source, filename))
            }
            Err(ScriptCompileError::Lower(error)) => match error {
                crate::engine::compiler::register::LowerError::Syntax(message) => {
                    let error = Error::new(crate::engine::api::error::ErrorKind::Syntax, message);
                    Err(self.throw_compile_error(&error, source, filename))
                }
                other => Err(RuntimeError::Internal(other.to_string())),
            },
        }
    }

    /// A front-end error thrown as QuickJS's `JS_Eval` throws it: an error
    /// object of its kind whose `stack` is its location.
    #[cfg(feature = "compiler")]
    fn throw_compile_error(
        &mut self,
        error: &Error,
        source: &[u8],
        filename: &str,
    ) -> RuntimeError {
        use crate::engine::api::error::ErrorKind;
        let kind = match error.kind() {
            ErrorKind::Syntax => oxide_core::ErrorKind::Syntax,
            ErrorKind::Type => oxide_core::ErrorKind::Type,
            ErrorKind::Reference => oxide_core::ErrorKind::Reference,
            ErrorKind::Range => oxide_core::ErrorKind::Range,
            ErrorKind::JsInternal => oxide_core::ErrorKind::Internal,
            ErrorKind::Unsupported => {
                return RuntimeError::Unsupported("constructs of this source");
            }
            ErrorKind::Internal | ErrorKind::Io => return RuntimeError::Compile(error.clone()),
        };
        let created = match syntax_location(error, source) {
            Some((line, column)) => {
                self.core
                    .new_located_error(kind, error.message(), filename, line, column)
            }
            None => self.core.new_error(kind, error.message()),
        };
        match created {
            Ok(thrown) => self.thrown(oxide_core::Throw(thrown)),
            Err(error) => error.into(),
        }
    }

    pub(crate) fn execute(&mut self, script: &FunctionBytecodeRef) -> JsResult<Value> {
        let function = self.object(script.function())?;
        let result = self.core.run_script(function);
        self.complete(result)
    }

    // ---- modules ----

    #[cfg(feature = "compiler")]
    pub(crate) fn compile_module(&mut self, source: &str) -> JsResult<ModuleBytecodeRef> {
        self.compile_module_bytes(source.as_bytes())
    }

    #[cfg(feature = "compiler")]
    pub(crate) fn compile_module_bytes(&mut self, source: &[u8]) -> JsResult<ModuleBytecodeRef> {
        self.compile_module_bytes_with_filename(
            source,
            crate::engine::compiler::DEFAULT_EVAL_FILENAME,
        )
    }

    #[cfg(feature = "compiler")]
    pub(crate) fn compile_module_with_filename(
        &mut self,
        source: &str,
        filename: &str,
    ) -> JsResult<ModuleBytecodeRef> {
        self.compile_module_bytes_with_filename(source.as_bytes(), filename)
    }

    #[cfg(feature = "compiler")]
    pub(crate) fn compile_module_bytes_with_options(
        &mut self,
        source: &[u8],
        options: &CompileOptions,
    ) -> JsResult<ModuleBytecodeRef> {
        self.compile_module_bytes_with_import_meta_and_diag(
            source,
            &options.filename,
            Vec::new(),
            options.typescript
                || crate::engine::compiler::is_typescript_filename(&options.filename),
            options.perceus,
            options.perceus_warn,
            options.perceus_report,
            &options.declared_ownership,
        )
    }

    #[cfg(feature = "compiler")]
    pub(crate) fn compile_module_bytes_with_filename(
        &mut self,
        source: &[u8],
        filename: &str,
    ) -> JsResult<ModuleBytecodeRef> {
        self.compile_module_bytes_with_import_meta(source, filename, Vec::new())
    }

    #[cfg(feature = "compiler")]
    pub(crate) fn compile_module_bytes_with_import_meta(
        &mut self,
        source: &[u8],
        filename: &str,
        import_meta: Vec<(String, Value)>,
    ) -> JsResult<ModuleBytecodeRef> {
        self.compile_module_bytes_with_import_meta_and_ts(
            source,
            filename,
            import_meta,
            crate::engine::compiler::is_typescript_filename(filename),
            true,
        )
    }

    #[cfg(feature = "compiler")]
    pub(crate) fn compile_module_bytes_with_import_meta_and_ts(
        &mut self,
        source: &[u8],
        filename: &str,
        import_meta: Vec<(String, Value)>,
        typescript: bool,
        perceus: bool,
    ) -> JsResult<ModuleBytecodeRef> {
        self.compile_module_bytes_with_import_meta_and_diag(
            source,
            filename,
            import_meta,
            typescript,
            perceus,
            false,
            false,
            &[],
        )
    }

    #[cfg(feature = "compiler")]
    #[allow(clippy::too_many_arguments)]
    fn compile_module_bytes_with_import_meta_and_diag(
        &mut self,
        source: &[u8],
        filename: &str,
        import_meta: Vec<(String, Value)>,
        typescript: bool,
        perceus: bool,
        perceus_warn: bool,
        perceus_report: bool,
        declared_ownership: &[(
            String,
            crate::engine::code::function::metadata::DeclaredOwnership,
        )],
    ) -> JsResult<ModuleBytecodeRef> {
        self.modules_supported()?;
        let debug_info = self.shared.debug_info.get();
        let warn = perceus_warn || self.shared.perceus_warn.get();
        let report = perceus_report || self.shared.perceus_report.get();
        let compiled = {
            let mut compiler = self.core.compiler(false);
            super::compile::compile_module_with_reports(
                &mut compiler,
                filename,
                source,
                debug_info,
                typescript,
                perceus,
                warn,
                report,
                declared_ownership,
            )
        };
        match compiled {
            Ok((
                oxide_core::vm::module::ModuleSource::Compiled {
                    function, tables, ..
                },
                _,
            )) => {
                let function = self.lift_object(function)?;
                // A second module of the same name replaces the first for
                // later imports, as a fresh `JS_Eval` does.
                self.core.forget_module(filename);
                self.shared.modules.borrow_mut().insert(
                    filename.to_owned(),
                    Preloaded::Compiled {
                        function,
                        tables,
                        import_meta,
                    },
                );
                Ok(ModuleBytecodeRef::new(filename))
            }
            Ok(_) => Err(RuntimeError::Invariant("a compiled module")),
            Err(super::compile::ModuleCompileError::Front(error)) => {
                Err(self.throw_compile_error(&error, source, filename))
            }
            Err(super::compile::ModuleCompileError::Core(failure)) => {
                let thrown = self.core.new_error(failure.kind, &failure.message)?;
                Err(self.thrown(oxide_core::Throw(thrown)))
            }
        }
    }

    pub(crate) fn execute_module(&mut self, module: &ModuleBytecodeRef) -> JsResult<Value> {
        self.modules_supported()?;
        let result = self.core.run_module(module.name());
        self.complete(result)
    }

    // ---- calls ----

    pub(crate) fn call(
        &mut self,
        callable: &CallableRef,
        this_value: Value,
        arguments: &[Value],
    ) -> JsResult<Value> {
        let function = self.function(callable)?;
        let this = self.lower(&this_value)?;
        let args = self.lower_all(arguments)?;
        let result = self.core.call(function, this, &args);
        self.complete(result)
    }

    pub(crate) fn call_as<R: FromJs, This: IntoJs, Args: IntoJsArgs>(
        &mut self,
        callable: &CallableRef,
        this_value: This,
        arguments: Args,
    ) -> JsResult<R> {
        let function = self.function(callable)?;
        let this = this_value.into_core_js(self)?;
        let args = arguments.into_core_args(self)?;
        let result = self.core.call(function, this, &args);
        let raw = self.complete_with(result)?;
        R::from_core_js(self, raw)
    }

    pub(crate) fn call_method<R: FromJs, K: IntoPropertyKey, Args: IntoJsArgs>(
        &mut self,
        object: &ObjectRef,
        method: K,
        arguments: Args,
    ) -> JsResult<R> {
        let id = self.object(object)?;
        let receiver = self.own(&object.slot)?;
        let key = method.into_core_key(self)?;
        let got = self.core.get(id, key, receiver);
        let function = self.complete_with(got)?;
        if !self.core.is_callable(function) {
            return Err(self.throw_error(NativeErrorKind::Type, "not a function"));
        }
        self.temp(function);
        let args = arguments.into_core_args(self)?;
        let result = self.core.call(function, receiver, &args);
        let raw = self.complete_with(result)?;
        R::from_core_js(self, raw)
    }

    pub(crate) fn set_linear_state_cloned(&mut self, value: &Value) -> JsResult<()> {
        let raw = self.lower(value)?;
        self.core
            .set_linear_state_cloned(raw)
            .map_err(|_| RuntimeError::OutOfMemory)
    }

    pub(crate) fn set_linear_state_unique(&mut self, value: &Value) -> JsResult<()> {
        let raw = self.lower(value)?;
        self.core
            .set_linear_state_unique(raw)
            .map_err(|_| RuntimeError::OutOfMemory)
    }

    pub(crate) fn clear_linear_state(&mut self) -> JsResult<()> {
        self.core.clear_linear_state();
        Ok(())
    }

    pub(crate) fn has_linear_state(&mut self) -> JsResult<bool> {
        Ok(self.core.has_linear_state())
    }

    pub(crate) fn step_linear<Args: IntoJsArgs>(
        &mut self,
        step: &CallableRef,
        arguments: Args,
    ) -> JsResult<()> {
        let function = self.function(step)?;
        let args = arguments.into_core_args(self)?;
        let result = self.core.step_linear(function, &args);
        self.complete_with(result)
    }

    pub(crate) fn step_linear_atomic<Args: IntoJsArgs>(
        &mut self,
        step: &CallableRef,
        arguments: Args,
    ) -> JsResult<()> {
        let function = self.function(step)?;
        let args = arguments.into_core_args(self)?;
        let result = self.core.step_linear_atomic(function, &args);
        self.complete_with(result)
    }

    pub(crate) fn borrow_linear<R: FromJs, Args: IntoJsArgs>(
        &mut self,
        view: &CallableRef,
        arguments: Args,
    ) -> JsResult<R> {
        let function = self.function(view)?;
        let args = arguments.into_core_args(self)?;
        let state = self.core.linear_state();
        let result =
            self.core
                .call_borrow_with(function, oxide_core::Value::UNDEFINED, state, &args);
        let raw = self.complete_with(result)?;
        R::from_core_js(self, raw)
    }

    pub(crate) fn construct(
        &mut self,
        constructor: &CallableRef,
        arguments: &[Value],
    ) -> JsResult<Value> {
        self.construct_with_new_target(constructor, constructor, arguments)
    }

    pub(crate) fn construct_with_new_target(
        &mut self,
        constructor: &CallableRef,
        new_target: &CallableRef,
        arguments: &[Value],
    ) -> JsResult<Value> {
        let function = self.function(constructor)?;
        let target = self.function(new_target)?;
        let args = self.lower_all(arguments)?;
        if !self.core.is_constructor(function) {
            let error = self
                .core
                .new_error(oxide_core::ErrorKind::Type, "not a constructor")?;
            return Err(self.thrown(oxide_core::Throw(error)));
        }
        let result = self.core.construct(function, &args, target);
        self.complete(result)
    }

    // ---- objects ----

    pub(crate) fn new_object(&mut self) -> JsResult<ObjectRef> {
        let object = self.core.new_object()?;
        self.lift_object(object)
    }

    pub(crate) fn new_object_with_prototype(
        &mut self,
        prototype: Option<&ObjectRef>,
    ) -> JsResult<ObjectRef> {
        let prototype = prototype.map(|p| self.object(p)).transpose()?;
        let object = self.core.new_object_with_prototype(prototype)?;
        self.lift_object(object)
    }

    pub(crate) fn new_array(&mut self) -> JsResult<ObjectRef> {
        self.new_array_from_values(Vec::new())
    }

    pub(crate) fn new_array_from_values(&mut self, values: Vec<Value>) -> JsResult<ObjectRef> {
        let values = self.lower_all(&values)?;
        let result = self.core.new_array_from(&values);
        let array = self.complete_with(result)?;
        self.lift_object(array)
    }

    pub(crate) fn get_own_property<K: IntoPropertyKey>(
        &mut self,
        object: &ObjectRef,
        key: K,
    ) -> JsResult<Option<CompleteOrdinaryPropertyDescriptor>> {
        let id = self.object(object)?;
        let key = key.into_core_key(self)?;
        let result = self.core.get_own_property(id, key);
        match self.complete_with(result)? {
            Some(descriptor) => self.lift_descriptor(descriptor).map(Some),
            None => Ok(None),
        }
    }

    pub(crate) fn define_own_property<K: IntoPropertyKey>(
        &mut self,
        object: &ObjectRef,
        key: K,
        descriptor: &OrdinaryPropertyDescriptor,
    ) -> JsResult<bool> {
        let id = self.object(object)?;
        let key = key.into_core_key(self)?;
        let descriptor = self.lower_descriptor(descriptor)?;
        let result = self.core.define_own_property(id, key, &descriptor);
        self.complete_with(result)
    }

    pub(crate) fn get<T: FromJs, K: IntoPropertyKey>(
        &mut self,
        object: &ObjectRef,
        key: K,
    ) -> JsResult<T> {
        let id = self.object(object)?;
        let receiver = self.own(&object.slot)?;
        let key = key.into_core_key(self)?;
        let result = self.core.get(id, key, receiver);
        let raw = self.complete_with(result)?;
        T::from_core_js(self, raw)
    }

    pub(crate) fn set<K: IntoPropertyKey, V: IntoJs>(
        &mut self,
        object: &ObjectRef,
        key: K,
        value: V,
    ) -> JsResult<bool> {
        self.set_property(object, key, value)
    }

    pub(crate) fn get_property<K: IntoPropertyKey>(
        &mut self,
        object: &ObjectRef,
        key: K,
    ) -> JsResult<Value> {
        let id = self.object(object)?;
        let receiver = self.own(&object.slot)?;
        let key = key.into_core_key(self)?;
        let result = self.core.get(id, key, receiver);
        self.complete(result)
    }

    pub(crate) fn get_property_with_receiver<K: IntoPropertyKey>(
        &mut self,
        object: &ObjectRef,
        key: K,
        receiver: Value,
    ) -> JsResult<Value> {
        let id = self.object(object)?;
        let key = key.into_core_key(self)?;
        let receiver = self.lower(&receiver)?;
        let result = self.core.get(id, key, receiver);
        self.complete(result)
    }

    pub(crate) fn set_property<K: IntoPropertyKey, V: IntoJs>(
        &mut self,
        object: &ObjectRef,
        key: K,
        value: V,
    ) -> JsResult<bool> {
        let id = self.object(object)?;
        let receiver = self.own(&object.slot)?;
        let key = key.into_core_key(self)?;
        let value = value.into_core_js(self)?;
        let result = self.core.set(id, key, value, receiver);
        self.complete_with(result)
    }

    pub(crate) fn set_property_with_receiver<K: IntoPropertyKey, V: IntoJs>(
        &mut self,
        object: &ObjectRef,
        key: K,
        value: V,
        receiver: Value,
    ) -> JsResult<bool> {
        let id = self.object(object)?;
        let key = key.into_core_key(self)?;
        let value = value.into_core_js(self)?;
        let receiver = self.lower(&receiver)?;
        let result = self.core.set(id, key, value, receiver);
        self.complete_with(result)
    }

    pub(crate) fn delete_property<K: IntoPropertyKey>(
        &mut self,
        object: &ObjectRef,
        key: K,
    ) -> JsResult<bool> {
        let id = self.object(object)?;
        let key = key.into_core_key(self)?;
        let result = self.core.delete_property(id, key);
        self.complete_with(result)
    }

    pub(crate) fn has_property<K: IntoPropertyKey>(
        &mut self,
        object: &ObjectRef,
        key: K,
    ) -> JsResult<bool> {
        let id = self.object(object)?;
        let key = key.into_core_key(self)?;
        let result = self.core.has_property(id, key);
        self.complete_with(result)
    }

    pub(crate) fn has_own_property<K: IntoPropertyKey>(
        &mut self,
        object: &ObjectRef,
        key: K,
    ) -> JsResult<bool> {
        let id = self.object(object)?;
        let key = key.into_core_key(self)?;
        let result = self.core.has_own_property(id, key);
        self.complete_with(result)
    }

    pub(crate) fn own_property_keys(&mut self, object: &ObjectRef) -> JsResult<Vec<PropertyKey>> {
        let id = self.object(object)?;
        let result = self.core.own_property_keys(id);
        let keys = self.complete_with(result)?;
        keys.into_iter().map(|key| self.lift_key(key)).collect()
    }

    pub(crate) fn get_prototype_of(&mut self, object: &ObjectRef) -> JsResult<Option<ObjectRef>> {
        let id = self.object(object)?;
        let result = self.core.get_prototype_of(id);
        let prototype = self.complete_with(result)?;
        prototype
            .map(|prototype| self.lift_object(prototype))
            .transpose()
    }

    pub(crate) fn set_prototype_of(
        &mut self,
        object: &ObjectRef,
        prototype: Option<&ObjectRef>,
    ) -> JsResult<bool> {
        let id = self.object(object)?;
        let prototype = prototype.map(|p| self.object(p)).transpose()?;
        let result = self.core.set_prototype_of(id, prototype);
        self.complete_with(result)
    }

    pub(crate) fn as_callable(&mut self, object: &ObjectRef) -> JsResult<Option<CallableRef>> {
        let value = self.own(&object.slot)?;
        Ok(self
            .core
            .is_callable(value)
            .then(|| CallableRef(object.clone())))
    }

    pub(crate) fn is_constructor(&mut self, object: &ObjectRef) -> JsResult<bool> {
        let value = self.own(&object.slot)?;
        Ok(self.core.is_constructor(value))
    }

    pub(crate) fn is_array_object(&mut self, object: &ObjectRef) -> JsResult<bool> {
        let value = self.own(&object.slot)?;
        let result = self.core.is_array(value);
        self.complete_with(result)
    }

    pub(crate) fn is_error_object(&mut self, object: &ObjectRef) -> JsResult<bool> {
        let value = self.own(&object.slot)?;
        Ok(self.core.is_error(value))
    }

    // ---- conversions and printing ----

    #[allow(clippy::wrong_self_convention)]
    pub(crate) fn to_js_string(&mut self, value: &Value) -> JsResult<JsString> {
        let value = self.lower(value)?;
        let result = self.core.to_string(value);
        match self.complete(result)? {
            Value::String(text) => Ok(text),
            _ => Err(RuntimeError::Invariant("ToString returned a string")),
        }
    }

    #[allow(clippy::wrong_self_convention)]
    pub(crate) fn to_number(&mut self, value: &Value) -> JsResult<f64> {
        let value = self.lower(value)?;
        let result = self.core.to_number(value);
        self.complete_with(result)
    }

    pub(crate) fn detach_array_buffer(&mut self, value: &Value) -> JsResult<()> {
        let value = self.lower(value)?;
        let result = self.core.detach_array_buffer(value);
        self.complete_with(result)
    }

    pub(crate) fn type_of(&mut self, value: &Value) -> JsResult<String> {
        let value = self.lower(value)?;
        Ok(self.core.type_of(value))
    }

    pub(crate) fn print_value(&mut self, value: &Value) -> JsResult<String> {
        let value = self.lower(value)?;
        Ok(self.core.print_value(value))
    }

    pub(crate) fn qjs_print_value_bytes(&mut self, value: &Value) -> JsResult<Vec<u8>> {
        let value = self.lower(value)?;
        Ok(self.core.print_value_bytes(value))
    }

    // ---- symbols ----

    pub(crate) fn new_symbol(&mut self, description: Option<JsString>) -> JsResult<SymbolRef> {
        let units: Option<Vec<u16>> = description.map(|text| text.utf16_units().collect());
        let symbol = self.core.new_symbol(units.as_deref())?;
        match self.lift(symbol)? {
            Value::Symbol(symbol) => Ok(symbol),
            _ => Err(RuntimeError::Invariant("a new symbol")),
        }
    }

    pub(crate) fn symbol_description(&mut self, symbol: &SymbolRef) -> JsResult<Option<JsString>> {
        let value = self.own(&symbol.slot)?;
        self.core
            .symbol_description(value)
            .map(JsString::try_from_utf16)
            .transpose()
            .map_err(RuntimeError::from)
    }

    pub(crate) fn well_known_symbol(&mut self, symbol: WellKnownSymbol) -> JsResult<SymbolRef> {
        let value = self
            .core
            .well_known_symbol(symbol.name())
            .ok_or(RuntimeError::Invariant("a well-known symbol"))?;
        match self.lift(value)? {
            Value::Symbol(symbol) => Ok(symbol),
            _ => Err(RuntimeError::Invariant("a well-known symbol")),
        }
    }

    // ---- promises ----

    pub(crate) fn promise_snapshot(
        &mut self,
        promise: &ObjectRef,
    ) -> JsResult<Option<PromiseSnapshot>> {
        let value = oxide_core::Value::object(self.object(promise)?);
        let Some((state, result)) = self.core.promise_state(value) else {
            return Ok(None);
        };
        let state = match state {
            1 => PromiseState::Fulfilled,
            2 => PromiseState::Rejected,
            _ => PromiseState::Pending,
        };
        let result = if state == PromiseState::Pending {
            Value::Undefined
        } else {
            self.lift(result)?
        };
        Ok(Some(PromiseSnapshot::new(state, result)))
    }

    pub(crate) fn new_promise(&mut self) -> JsResult<PromiseCapability> {
        let result = self.core.new_promise_capability();
        let (promise, resolve, reject) = self.complete_with(result)?;
        Ok(PromiseCapability {
            promise: self.lift_object(promise)?,
            resolve: CallableRef(self.lift_object(resolve)?),
            reject: CallableRef(self.lift_object(reject)?),
        })
    }

    pub(crate) fn promise_then(
        &mut self,
        promise: &ObjectRef,
        on_fulfilled: impl HostFunction<Raw>,
        on_rejected: impl HostFunction<Raw>,
    ) -> JsResult<ObjectRef> {
        let fulfilled = self.new_function(FunctionOptions::new("").length(1), on_fulfilled)?;
        let rejected = self.new_function(FunctionOptions::new("").length(1), on_rejected)?;
        let then = match self.get_property(promise, "then")? {
            Value::Object(then) => self.as_callable(&then)?,
            _ => None,
        };
        let Some(then) = then else {
            return Err(self.throw_error(NativeErrorKind::Type, "not a function"));
        };
        let result = self.call(
            &then,
            Value::Object(promise.clone()),
            &[Value::from(fulfilled), Value::from(rejected)],
        )?;
        match result {
            Value::Object(promise) => Ok(promise),
            _ => Err(RuntimeError::Invariant("then returned a promise")),
        }
    }

    // ---- buffers ----

    pub(crate) fn new_array_buffer(&mut self, bytes: &[u8]) -> JsResult<ObjectRef> {
        let result = self.core.new_array_buffer(bytes.len());
        let id = self.complete_with(result)?;
        let buffer = self.lift_object(id)?;
        let result = self.core.array_buffer_write(id, 0, bytes);
        self.complete_with(result)?;
        Ok(buffer)
    }

    pub(crate) fn array_buffer_len(&mut self, buffer: &ObjectRef) -> JsResult<Option<usize>> {
        let id = self.object(buffer)?;
        Ok(self.core.array_buffer_len(id))
    }

    pub(crate) fn array_buffer_to_vec(&mut self, buffer: &ObjectRef) -> JsResult<Vec<u8>> {
        let id = self.object(buffer)?;
        let mut bytes = vec![0; self.core.array_buffer_len(id).unwrap_or(0)];
        let result = self.core.array_buffer_read(id, 0, &mut bytes);
        self.complete_with(result)?;
        Ok(bytes)
    }

    pub(crate) fn with_array_buffer_bytes<R>(
        &mut self,
        buffer: &ObjectRef,
        f: impl FnOnce(&[u8]) -> R,
    ) -> JsResult<R> {
        let id = self.object(buffer)?;
        if let Some(bytes) = self.core.array_buffer_bytes(id) {
            return Ok(f(bytes));
        }
        // A shared buffer's bytes are atomics: they are copied first. A
        // detached buffer or another object throws.
        let bytes = self.array_buffer_to_vec(buffer)?;
        Ok(f(&bytes))
    }

    pub(crate) fn write_array_buffer(
        &mut self,
        buffer: &ObjectRef,
        offset: usize,
        data: &[u8],
    ) -> JsResult<()> {
        let id = self.object(buffer)?;
        let result = self.core.array_buffer_write(id, offset, data);
        self.complete_with(result)
    }

    pub(crate) fn typed_array_view(
        &mut self,
        array: &ObjectRef,
    ) -> JsResult<Option<TypedArrayView>> {
        let id = self.object(array)?;
        let Some((kind, buffer, byte_offset, length)) = self.core.typed_array_view(id) else {
            return Ok(None);
        };
        Ok(Some(TypedArrayView {
            kind,
            buffer: self.lift_object(buffer)?,
            byte_offset,
            length,
        }))
    }

    pub(crate) fn new_typed_array(
        &mut self,
        kind: TypedArrayKind,
        buffer: &ObjectRef,
        byte_offset: usize,
        length: Option<usize>,
    ) -> JsResult<ObjectRef> {
        let constructor = CallableRef(self.intrinsic(typed_array_constructor(kind))?);
        let mut arguments = vec![
            Value::Object(buffer.clone()),
            Value::number(byte_offset as f64),
        ];
        if let Some(length) = length {
            arguments.push(Value::number(length as f64));
        }
        match self.construct(&constructor, &arguments)? {
            Value::Object(array) => Ok(array),
            _ => Err(RuntimeError::Invariant("a typed array")),
        }
    }

    // ---- intrinsics ----

    fn intrinsic(&mut self, intrinsic: Intrinsic) -> JsResult<ObjectRef> {
        let object = self.core.ensure_intrinsic(intrinsic)?;
        self.lift_object(object)
    }

    pub(crate) fn global_object(&mut self) -> JsResult<ObjectRef> {
        let object = self.core.global_object();
        self.lift_object(object)
    }

    pub(crate) fn object_prototype(&mut self) -> JsResult<ObjectRef> {
        self.intrinsic(Intrinsic::ObjectPrototype)
    }

    pub(crate) fn array_prototype(&mut self) -> JsResult<ObjectRef> {
        self.intrinsic(Intrinsic::ArrayPrototype)
    }

    pub(crate) fn function_prototype(&mut self) -> JsResult<ObjectRef> {
        self.intrinsic(Intrinsic::FunctionPrototype)
    }

    pub(crate) fn iterator_prototype(&mut self) -> JsResult<ObjectRef> {
        self.intrinsic(Intrinsic::IteratorPrototype)
    }

    pub(crate) fn string_iterator_prototype(&mut self) -> JsResult<ObjectRef> {
        self.intrinsic(Intrinsic::StringIteratorPrototype)
    }

    pub(crate) fn number_prototype(&mut self) -> JsResult<ObjectRef> {
        self.intrinsic(Intrinsic::NumberPrototype)
    }

    pub(crate) fn boolean_prototype(&mut self) -> JsResult<ObjectRef> {
        self.intrinsic(Intrinsic::BooleanPrototype)
    }

    pub(crate) fn string_prototype(&mut self) -> JsResult<ObjectRef> {
        self.intrinsic(Intrinsic::StringPrototype)
    }

    pub(crate) fn symbol_prototype(&mut self) -> JsResult<ObjectRef> {
        self.intrinsic(Intrinsic::SymbolPrototype)
    }

    pub(crate) fn bigint_prototype(&mut self) -> JsResult<ObjectRef> {
        self.intrinsic(Intrinsic::BigIntPrototype)
    }

    pub(crate) fn function_constructor(&mut self) -> JsResult<CallableRef> {
        self.intrinsic(Intrinsic::Function).map(CallableRef)
    }

    // ---- errors ----

    pub(crate) fn new_native_error(
        &mut self,
        kind: NativeErrorKind,
        message: &str,
    ) -> JsResult<Value> {
        let error = self.core.new_error(native_kind(kind), message)?;
        self.lift(error)
    }

    pub(crate) fn throw_error(&mut self, kind: NativeErrorKind, message: &str) -> RuntimeError {
        match self.new_native_error(kind, message) {
            Ok(error) => RuntimeError::Exception(error),
            Err(error) => error,
        }
    }

    // ---- hosts ----

    pub(crate) fn install_qjs_helpers(&mut self, helpers: &QjsHelpers) -> JsResult<()> {
        self.core
            .install_qjs_helpers(helpers.script_args.as_deref())?;
        if helpers.std {
            self.core.install_std()?;
        }
        Ok(())
    }

    // ---- host functions and host objects ----

    pub(crate) fn new_function<Args>(
        &mut self,
        options: FunctionOptions,
        function: impl HostFunction<Args>,
    ) -> JsResult<CallableRef> {
        let data = self.lower_all(&options.data)?;
        let body = host_body(self.shared, function);
        let object = if options.non_retaining && !options.constructor {
            self.core
                .new_host_function_non_retaining(&options.name, options.length, &data, body)?
        } else {
            self.core.new_host_function(
                &options.name,
                options.length,
                options.constructor,
                &data,
                body,
            )?
        };
        Ok(CallableRef(self.lift_object(object)?))
    }

    pub(crate) fn define_function<Args>(
        &mut self,
        target: &ObjectRef,
        name: &str,
        length: u32,
        function: impl HostFunction<Args>,
    ) -> JsResult<CallableRef> {
        let function = self.new_function(FunctionOptions::new(name).length(length), function)?;
        let descriptor = OrdinaryPropertyDescriptor::data(
            Value::Object(function.as_object().clone()),
            true,
            false,
            true,
        );
        if !self.define_own_property(target, name, &descriptor)? {
            let error = self.throw_error(NativeErrorKind::Type, "property is not configurable");
            return Err(error);
        }
        Ok(function)
    }

    pub(crate) fn new_host_object<T: 'static>(
        &mut self,
        value: T,
        prototype: Option<&ObjectRef>,
    ) -> JsResult<ObjectRef> {
        let prototype = prototype.map(|p| self.object(p)).transpose()?;
        let object = self.core.new_host_object(prototype, Rc::new(value))?;
        self.lift_object(object)
    }

    pub(crate) fn host_data<T: 'static>(&mut self, object: &ObjectRef) -> JsResult<Option<Rc<T>>> {
        let id = self.object(object)?;
        Ok(self
            .core
            .host_data(id)
            .and_then(|data: Rc<dyn Any>| data.downcast::<T>().ok()))
    }
}

fn typed_array_constructor(kind: TypedArrayKind) -> Intrinsic {
    match kind {
        TypedArrayKind::Int8 => Intrinsic::Int8Array,
        TypedArrayKind::Uint8 => Intrinsic::Uint8Array,
        TypedArrayKind::Uint8Clamped => Intrinsic::Uint8ClampedArray,
        TypedArrayKind::Int16 => Intrinsic::Int16Array,
        TypedArrayKind::Uint16 => Intrinsic::Uint16Array,
        TypedArrayKind::Int32 => Intrinsic::Int32Array,
        TypedArrayKind::Uint32 => Intrinsic::Uint32Array,
        TypedArrayKind::Float16 => Intrinsic::Float16Array,
        TypedArrayKind::Float32 => Intrinsic::Float32Array,
        TypedArrayKind::Float64 => Intrinsic::Float64Array,
        TypedArrayKind::BigInt64 => Intrinsic::BigInt64Array,
        TypedArrayKind::BigUint64 => Intrinsic::BigUint64Array,
    }
}

pub(crate) fn native_kind(kind: NativeErrorKind) -> oxide_core::ErrorKind {
    match kind {
        NativeErrorKind::Eval => oxide_core::ErrorKind::Eval,
        NativeErrorKind::Range => oxide_core::ErrorKind::Range,
        NativeErrorKind::Reference => oxide_core::ErrorKind::Reference,
        NativeErrorKind::Syntax => oxide_core::ErrorKind::Syntax,
        NativeErrorKind::Type => oxide_core::ErrorKind::Type,
        NativeErrorKind::Uri => oxide_core::ErrorKind::Uri,
        NativeErrorKind::Internal => oxide_core::ErrorKind::Internal,
        NativeErrorKind::Aggregate => oxide_core::ErrorKind::Aggregate,
    }
}

mod sealed {
    pub trait Sealed {}
    impl Sealed for super::Context {}
    impl Sealed for super::Scope<'_> {}
    impl Sealed for super::View<'_> {}
}

/// Lists every shared operation once, with its documentation, and emits it
/// as an inherent method of `Context` (one entry each, `Reentered` inside a
/// host function), an inherent method of `Scope` (on the host function's
/// view) and a method of [`Js`]. `Context` takes `&self`: its state is the
/// runtime's, behind the `Rc`.
macro_rules! js_ops {
    ($(
        $(#[doc = $doc:expr])*
        $(#[cfg($cfg:meta)])*
        fn $name:ident $([$($generic:tt)*])? (&mut self $(, $arg:ident: $ty:ty)* $(,)?) -> $ret:ty;
    )*) => {
        impl Context {
            $(
                $(#[doc = $doc])*
                $(#[cfg($cfg)])*
                pub fn $name $(<$($generic)*>)? (&self $(, $arg: $ty)*) -> $ret {
                    let mut entry = self.runtime.enter()?;
                    entry.view().$name($($arg),*)
                }
            )*
        }

        impl Scope<'_> {
            $(
                $(#[doc = $doc])*
                $(#[cfg($cfg)])*
                pub fn $name $(<$($generic)*>)? (&mut self $(, $arg: $ty)*) -> $ret {
                    self.view().$name($($arg),*)
                }
            )*
        }

        /// The operations [`Context`] and a host function's [`Scope`]
        /// share, for code generic over where it runs. Sealed; both types
        /// also have each as an inherent method, so calling one needs no
        /// import.
        pub trait Js: sealed::Sealed {
            $(
                $(#[doc = $doc])*
                $(#[cfg($cfg)])*
                fn $name $(<$($generic)*>)? (&mut self $(, $arg: $ty)*) -> $ret;
            )*

            /// An error object of `kind` with `message` and a `stack` from
            /// the running frames, as the error to return:
            /// `return Err(js.throw_error(NativeErrorKind::Type, "x is required"))`.
            fn throw_error(&mut self, kind: NativeErrorKind, message: &str) -> RuntimeError;
        }

        impl Js for Context {
            $(
                $(#[cfg($cfg)])*
                fn $name $(<$($generic)*>)? (&mut self $(, $arg: $ty)*) -> $ret {
                    Context::$name(self $(, $arg)*)
                }
            )*

            fn throw_error(&mut self, kind: NativeErrorKind, message: &str) -> RuntimeError {
                Context::throw_error(self, kind, message)
            }
        }

        impl Js for Scope<'_> {
            $(
                $(#[cfg($cfg)])*
                fn $name $(<$($generic)*>)? (&mut self $(, $arg: $ty)*) -> $ret {
                    Scope::$name(self $(, $arg)*)
                }
            )*

            fn throw_error(&mut self, kind: NativeErrorKind, message: &str) -> RuntimeError {
                Scope::throw_error(self, kind, message)
            }
        }

        impl Js for View<'_> {
            $(
                $(#[cfg($cfg)])*
                fn $name $(<$($generic)*>)? (&mut self $(, $arg: $ty)*) -> $ret {
                    View::$name(self $(, $arg)*)
                }
            )*

            fn throw_error(&mut self, kind: NativeErrorKind, message: &str) -> RuntimeError {
                View::throw_error(self, kind, message)
            }
        }
    };
}

impl Context {
    /// [`Js::throw_error`].
    pub fn throw_error(&self, kind: NativeErrorKind, message: &str) -> RuntimeError {
        match self.runtime.enter() {
            Ok(mut entry) => entry.view().throw_error(kind, message),
            Err(error) => error,
        }
    }
}

impl Scope<'_> {
    /// [`Js::throw_error`].
    pub fn throw_error(&mut self, kind: NativeErrorKind, message: &str) -> RuntimeError {
        self.view().throw_error(kind, message)
    }
}

js_ops! {
    // ---- scripts ----

    /// Compiles and runs `source` as a script; the completion value.
    #[cfg(feature = "compiler")]
    fn eval(&mut self, source: &str) -> JsResult<Value>;
    /// Compiles and runs `source` as a script, converting the completion value
    /// via [`FromJs`].
    #[cfg(feature = "compiler")]
    fn eval_as[T: FromJs](&mut self, source: &str) -> JsResult<T>;
    #[cfg(feature = "compiler")]
    fn eval_bytes(&mut self, source: &[u8]) -> JsResult<Value>;
    #[cfg(feature = "compiler")]
    fn eval_with_filename(&mut self, source: &str, filename: &str) -> JsResult<Value>;
    #[cfg(feature = "compiler")]
    fn eval_with_options(&mut self, source: &str, options: &EvalOptions) -> JsResult<Value>;
    #[cfg(feature = "compiler")]
    fn eval_bytes_with_options(&mut self, source: &[u8], options: &EvalOptions) -> JsResult<Value>;
    /// Compiles and runs `source` as a script named `filename`; the
    /// completion value. A syntax error is thrown (`RuntimeError::Exception`
    /// with a `SyntaxError`), as QuickJS's `JS_Eval` does.
    #[cfg(feature = "compiler")]
    fn eval_bytes_with_filename(&mut self, source: &[u8], filename: &str) -> JsResult<Value>;
    #[cfg(feature = "compiler")]
    fn compile(&mut self, source: &str) -> JsResult<FunctionBytecodeRef>;
    #[cfg(feature = "compiler")]
    fn compile_bytes(&mut self, source: &[u8]) -> JsResult<FunctionBytecodeRef>;
    #[cfg(feature = "compiler")]
    fn compile_with_filename(&mut self, source: &str, filename: &str) -> JsResult<FunctionBytecodeRef>;
    #[cfg(feature = "compiler")]
    fn compile_with_options(&mut self, source: &str, options: &CompileOptions) -> JsResult<FunctionBytecodeRef>;
    #[cfg(feature = "compiler")]
    fn compile_bytes_with_options(&mut self, source: &[u8], options: &CompileOptions) -> JsResult<FunctionBytecodeRef>;
    /// Compiles `source` as a script named `filename`. A syntax error is
    /// thrown (`RuntimeError::Exception` with a `SyntaxError`). Inside a
    /// host function the code is transient whatever the options say.
    #[cfg(feature = "compiler")]
    fn compile_bytes_with_filename(&mut self, source: &[u8], filename: &str) -> JsResult<FunctionBytecodeRef>;
    /// Runs a compiled script with the global object as `this`.
    fn execute(&mut self, script: &FunctionBytecodeRef) -> JsResult<Value>;

    // ---- modules (`Unsupported` inside a host function) ----

    #[cfg(feature = "compiler")]
    fn compile_module(&mut self, source: &str) -> JsResult<ModuleBytecodeRef>;
    #[cfg(feature = "compiler")]
    fn compile_module_bytes(&mut self, source: &[u8]) -> JsResult<ModuleBytecodeRef>;
    #[cfg(feature = "compiler")]
    fn compile_module_with_filename(&mut self, source: &str, filename: &str) -> JsResult<ModuleBytecodeRef>;
    #[cfg(feature = "compiler")]
    fn compile_module_bytes_with_options(&mut self, source: &[u8], options: &CompileOptions) -> JsResult<ModuleBytecodeRef>;
    #[cfg(feature = "compiler")]
    fn compile_module_bytes_with_filename(&mut self, source: &[u8], filename: &str) -> JsResult<ModuleBytecodeRef>;
    /// Compiles `source` as the module `filename`, whose `import.meta`
    /// starts with `import_meta` (qjs's `url` and `main`). A syntax error is
    /// thrown.
    #[cfg(feature = "compiler")]
    fn compile_module_bytes_with_import_meta(&mut self, source: &[u8], filename: &str, import_meta: Vec<(String, Value)>) -> JsResult<ModuleBytecodeRef>;
    /// Links and evaluates a compiled module and what it imports; the
    /// promise of its evaluation.
    fn execute_module(&mut self, module: &ModuleBytecodeRef) -> JsResult<Value>;

    // ---- calls ----

    fn call(&mut self, callable: &CallableRef, this_value: Value, arguments: &[Value]) -> JsResult<Value>;
    /// Calls `callable` with `this_value` and `arguments` converted via
    /// [`IntoJs`] / [`IntoJsArgs`], converting the return value via [`FromJs`].
    fn call_as[R: FromJs, This: IntoJs, Args: IntoJsArgs](&mut self, callable: &CallableRef, this_value: This, arguments: Args) -> JsResult<R>;
    /// Looks up `method` on `object`, invokes it with `object` as `this` and
    /// `arguments` converted via [`IntoJsArgs`], and converts the return value
    /// via [`FromJs`].
    fn call_method[R: FromJs, K: IntoPropertyKey, Args: IntoJsArgs](&mut self, object: &ObjectRef, method: K, arguments: Args) -> JsResult<R>;
    fn construct(&mut self, constructor: &CallableRef, arguments: &[Value]) -> JsResult<Value>;
    fn construct_with_new_target(&mut self, constructor: &CallableRef, new_target: &CallableRef, arguments: &[Value]) -> JsResult<Value>;

    // ---- objects ----

    fn new_object(&mut self) -> JsResult<ObjectRef>;
    fn new_object_with_prototype(&mut self, prototype: Option<&ObjectRef>) -> JsResult<ObjectRef>;
    fn new_array(&mut self) -> JsResult<ObjectRef>;
    fn new_array_from_values(&mut self, values: Vec<Value>) -> JsResult<ObjectRef>;
    /// Reads `object[key]` and converts the value via [`FromJs`].
    fn get[T: FromJs, K: IntoPropertyKey](&mut self, object: &ObjectRef, key: K) -> JsResult<T>;
    /// Sets `object[key] = value` with `value` converted via [`IntoJs`].
    fn set[K: IntoPropertyKey, V: IntoJs](&mut self, object: &ObjectRef, key: K, value: V) -> JsResult<bool>;
    fn get_own_property[K: IntoPropertyKey](&mut self, object: &ObjectRef, key: K) -> JsResult<Option<CompleteOrdinaryPropertyDescriptor>>;
    fn define_own_property[K: IntoPropertyKey](&mut self, object: &ObjectRef, key: K, descriptor: &OrdinaryPropertyDescriptor) -> JsResult<bool>;
    fn get_property[K: IntoPropertyKey](&mut self, object: &ObjectRef, key: K) -> JsResult<Value>;
    fn get_property_with_receiver[K: IntoPropertyKey](&mut self, object: &ObjectRef, key: K, receiver: Value) -> JsResult<Value>;
    fn set_property[K: IntoPropertyKey, V: IntoJs](&mut self, object: &ObjectRef, key: K, value: V) -> JsResult<bool>;
    fn set_property_with_receiver[K: IntoPropertyKey, V: IntoJs](&mut self, object: &ObjectRef, key: K, value: V, receiver: Value) -> JsResult<bool>;
    fn delete_property[K: IntoPropertyKey](&mut self, object: &ObjectRef, key: K) -> JsResult<bool>;
    fn has_property[K: IntoPropertyKey](&mut self, object: &ObjectRef, key: K) -> JsResult<bool>;
    fn has_own_property[K: IntoPropertyKey](&mut self, object: &ObjectRef, key: K) -> JsResult<bool>;
    fn own_property_keys(&mut self, object: &ObjectRef) -> JsResult<Vec<PropertyKey>>;
    fn get_prototype_of(&mut self, object: &ObjectRef) -> JsResult<Option<ObjectRef>>;
    fn set_prototype_of(&mut self, object: &ObjectRef, prototype: Option<&ObjectRef>) -> JsResult<bool>;
    /// The object as a callable reference; `None` when it is not callable.
    fn as_callable(&mut self, object: &ObjectRef) -> JsResult<Option<CallableRef>>;
    fn is_constructor(&mut self, object: &ObjectRef) -> JsResult<bool>;
    /// `IsArray`.
    fn is_array_object(&mut self, object: &ObjectRef) -> JsResult<bool>;
    fn is_error_object(&mut self, object: &ObjectRef) -> JsResult<bool>;

    // ---- conversions and printing ----

    /// `ToString(value)`.
    fn to_js_string(&mut self, value: &Value) -> JsResult<JsString>;
    /// `ToNumber(value)`.
    fn to_number(&mut self, value: &Value) -> JsResult<f64>;
    /// QuickJS's `JS_DetachArrayBuffer`: detaches an ArrayBuffer; anything
    /// else is ignored.
    fn detach_array_buffer(&mut self, value: &Value) -> JsResult<()>;
    /// `typeof value`.
    fn type_of(&mut self, value: &Value) -> JsResult<String>;
    /// QuickJS's `JS_PrintValue`: what `print` and an uncaught-exception dump
    /// show. Runs no JavaScript (no accessor, trap or coercion).
    fn print_value(&mut self, value: &Value) -> JsResult<String>;
    /// `print_value` as the bytes QuickJS writes: a lone surrogate of a raw
    /// name, message or stack as its own three bytes (WTF-8) instead of
    /// U+FFFD.
    fn qjs_print_value_bytes(&mut self, value: &Value) -> JsResult<Vec<u8>>;

    // ---- symbols ----

    fn new_symbol(&mut self, description: Option<JsString>) -> JsResult<SymbolRef>;
    fn symbol_description(&mut self, symbol: &SymbolRef) -> JsResult<Option<JsString>>;
    fn well_known_symbol(&mut self, symbol: WellKnownSymbol) -> JsResult<SymbolRef>;

    // ---- promises ----

    /// A promise's state and result; `None` when `promise` is not one.
    fn promise_snapshot(&mut self, promise: &ObjectRef) -> JsResult<Option<PromiseSnapshot>>;
    /// `NewPromiseCapability(%Promise%)`: a pending promise and its
    /// resolving functions.
    fn new_promise(&mut self) -> JsResult<PromiseCapability>;
    /// `promise.then(on_fulfilled, on_rejected)` with host functions; the
    /// promise `then` returns.
    fn promise_then(&mut self, promise: &ObjectRef, on_fulfilled: impl HostFunction<Raw>, on_rejected: impl HostFunction<Raw>) -> JsResult<ObjectRef>;

    // ---- buffers ----

    /// A new `ArrayBuffer` holding a copy of `bytes`.
    fn new_array_buffer(&mut self, bytes: &[u8]) -> JsResult<ObjectRef>;
    /// A buffer's length in bytes; `None` for a detached buffer or another
    /// object.
    fn array_buffer_len(&mut self, buffer: &ObjectRef) -> JsResult<Option<usize>>;
    /// A copy of a buffer's bytes (`ArrayBuffer` or `SharedArrayBuffer`);
    /// a detached buffer or another object throws a `TypeError`.
    fn array_buffer_to_vec(&mut self, buffer: &ObjectRef) -> JsResult<Vec<u8>>;
    /// Calls `f` with a buffer's bytes, borrowed in place for an
    /// `ArrayBuffer` and copied first for a `SharedArrayBuffer`. `f` runs
    /// inside the engine's borrow, so it cannot call the engine.
    fn with_array_buffer_bytes[R](&mut self, buffer: &ObjectRef, f: impl FnOnce(&[u8]) -> R) -> JsResult<R>;
    /// Writes `data` into a buffer at `offset`: a `TypeError` for a
    /// detached buffer or another object, a `RangeError` past its end.
    fn write_array_buffer(&mut self, buffer: &ObjectRef, offset: usize, data: &[u8]) -> JsResult<()>;
    /// A typed array's kind, buffer, byte offset and current length; `None`
    /// for anything but a typed array (a `DataView` included).
    fn typed_array_view(&mut self, array: &ObjectRef) -> JsResult<Option<TypedArrayView>>;
    /// `new <Kind>Array(buffer, byte_offset, length)`; without `length` the
    /// view tracks a resizable buffer's length.
    fn new_typed_array(&mut self, kind: TypedArrayKind, buffer: &ObjectRef, byte_offset: usize, length: Option<usize>) -> JsResult<ObjectRef>;

    // ---- intrinsics ----

    fn global_object(&mut self) -> JsResult<ObjectRef>;
    fn object_prototype(&mut self) -> JsResult<ObjectRef>;
    fn array_prototype(&mut self) -> JsResult<ObjectRef>;
    fn function_prototype(&mut self) -> JsResult<ObjectRef>;
    fn iterator_prototype(&mut self) -> JsResult<ObjectRef>;
    fn string_iterator_prototype(&mut self) -> JsResult<ObjectRef>;
    fn number_prototype(&mut self) -> JsResult<ObjectRef>;
    fn boolean_prototype(&mut self) -> JsResult<ObjectRef>;
    fn string_prototype(&mut self) -> JsResult<ObjectRef>;
    fn symbol_prototype(&mut self) -> JsResult<ObjectRef>;
    fn bigint_prototype(&mut self) -> JsResult<ObjectRef>;
    fn function_constructor(&mut self) -> JsResult<CallableRef>;

    // ---- errors ----

    /// A new native error object (not thrown).
    fn new_native_error(&mut self, kind: NativeErrorKind, message: &str) -> JsResult<Value>;

    // ---- hosts ----

    /// qjs's `print` and `console.log`, `scriptArgs`, and under `std` its
    /// `load` and `read`.
    fn install_qjs_helpers(&mut self, helpers: &QjsHelpers) -> JsResult<()>;

    // ---- host functions and host objects ----

    /// A function whose body is `function`: a closure over a [`Scope`]
    /// (`|scope: &mut Scope<'_>| …`), named and shaped by `options`.
    fn new_function[Args](&mut self, options: FunctionOptions, function: impl HostFunction<Args>) -> JsResult<CallableRef>;
    /// [`Js::new_function`] defined on `target` as `name`, writable and
    /// configurable, not enumerable, as QuickJS's
    /// `JS_SetPropertyFunctionList` defines a method.
    fn define_function[Args](&mut self, target: &ObjectRef, name: &str, length: u32, function: impl HostFunction<Args>) -> JsResult<CallableRef>;
    /// An object inheriting from `prototype` (`None` for null) holding
    /// `value`, which drops when the object is collected.
    fn new_host_object[T: 'static](&mut self, value: T, prototype: Option<&ObjectRef>) -> JsResult<ObjectRef>;
    /// The value a host object holds; `None` for an ordinary object or a
    /// value of another type.
    fn host_data[T: 'static](&mut self, object: &ObjectRef) -> JsResult<Option<Rc<T>>>;

    // ---- cross-turn Perceus linear state ----

    /// Deep-clones `value`'s `PackedStruct` / plain dense `Array` tree into
    /// unaliased `rc == 1` slots and installs it as the runtime's single-owner
    /// linear state root.
    fn set_linear_state_cloned(&mut self, value: &Value) -> JsResult<()>;
    /// Installs `value` as the runtime's single-owner linear state root,
    /// preserving uniqueness directly if unaliased or deep-cloning if shared (`E2`).
    fn set_linear_state_unique(&mut self, value: &Value) -> JsResult<()>;
    /// Drops and clears the runtime's single-owner linear state root.
    fn clear_linear_state(&mut self) -> JsResult<()>;
    /// Whether a single-owner linear state root is currently installed.
    fn has_linear_state(&mut self) -> JsResult<bool>;
    /// Advances the runtime's linear state root in place by calling
    /// `step(linear_state, ...arguments)` via `PERCEUS_CALL` without RC saturation.
    /// If `step` throws, `has_linear_state()` becomes `false` cleanly (`E2`).
    fn step_linear[Args: IntoJsArgs](&mut self, step: &CallableRef, arguments: Args) -> JsResult<()>;
    /// Atomically advances the runtime's linear state root by cloning the linear
    /// tree first and stepping the clone (`E2`); if `step` throws, the original
    /// linear state root remains untouched.
    fn step_linear_atomic[Args: IntoJsArgs](&mut self, step: &CallableRef, arguments: Args) -> JsResult<()>;
    /// Invokes `view(linear_state, ...arguments)` borrowing the linear state
    /// root read-only via `PERCEUS_BORROW` without saturating or dropping it.
    fn borrow_linear[R: FromJs, Args: IntoJsArgs](&mut self, view: &CallableRef, arguments: Args) -> JsResult<R>;
}
