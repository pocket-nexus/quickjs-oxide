//! The embedding API over `quickjs-oxide-core`: one realm per runtime, values as
//! Rust data or handles, the host as one trait, host functions with a
//! [`Scope`], module loaders with a [`ModuleScope`].

#[cfg(feature = "test262-host")]
mod agent;
mod buffer;
#[cfg(feature = "compiler")]
pub(crate) mod compile;
mod context;
mod convert;
mod error;
mod function;
mod host;
mod module;
mod ops;
mod promise;
mod property;
mod runtime;
#[cfg(feature = "test262-host")]
pub mod test262;
pub(crate) mod value;
mod waiter;

pub use buffer::{TypedArrayKind, TypedArrayView};
#[cfg(feature = "compiler")]
pub use context::EvalOptions;
pub use context::{Context, FunctionBytecodeRef, ModuleBytecodeRef, QjsHelpers};
pub use convert::{FromJs, IntoJs, IntoJsArgs};
pub use error::RuntimeError;
pub use function::{FunctionOptions, HostFunction, Raw, Scope};
pub use host::{Host, SystemHost};
pub use module::{CompiledModule, ModuleLoader, ModuleScope, ModuleSource};
pub use ops::{Js, JsResult};
pub use promise::PromiseCapability;
pub use property::{
    AccessorValue, CompleteOrdinaryPropertyDescriptor, DescriptorField, IntoPropertyKey,
    OrdinaryPropertyDescriptor, PropertyKey, WellKnownSymbol,
};
pub use runtime::{
    GcPolicy, GcStats, InterruptHandle, PendingJobOutcome, PromiseSnapshot, PromiseState, Runtime,
    TelemetrySnapshot,
};
pub use value::{CallableRef, ObjectRef, SymbolRef, Value};

pub use crate::engine::api::error::{Error, ErrorKind, NativeErrorKind};
pub use crate::engine::api::{declare_thread_stack, number_to_string};
pub use crate::engine::code::debug::DebugInfoMode;
#[cfg(feature = "compiler")]
pub use crate::engine::code::function::metadata::{
    DeclaredOwnership, PerceusFallbackIssue, PerceusFunctionReport, PerceusIssueKind,
    PerceusReportSpan,
};
pub use crate::engine::code::module::{ModuleImportAttribute, ModuleImportAttributes};
#[cfg(feature = "compiler")]
pub use crate::engine::compiler::CompileOptions;
#[cfg(feature = "compiler")]
pub use crate::engine::compiler::lexer::quickjs_detect_module_bytes;
pub use crate::engine::value::bigint::{BigIntError, JsBigInt};
pub use crate::engine::value::{JsString, JsStringError};
/// The core's value, which [`Host::promise_rejection`] receives.
pub use oxide_core::Value as CoreValue;
pub use oxide_core::host::{Monotonic, RejectionEvent, Stream};
pub use oxide_core::{HeapLimits, MemoryReport, RuntimeOptions, SnapshotOptions};

#[cfg(all(test, feature = "compiler"))]
mod tests;
