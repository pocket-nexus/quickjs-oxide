//! A pure-Rust rewrite of `QuickJS` aiming at semantic feature parity with the
//! pinned upstream release.
//!
//! The front end compiles source to `QuickJS`-shaped stack bytecode, the
//! register lowering turns it into `quickjs-oxide-core`'s register bytecode, and the
//! embedding API runs it on the core.
//!
//! Embedders can import the API directly from the crate root (or through
//! [`engine::api::core`]):
//! ```
//! # #[cfg(feature = "compiler")]
//! # {
//! use quickjs_oxide::{Runtime, Value};
//!
//! let runtime = Runtime::new();
//! let context = runtime.context();
//! assert_eq!(context.eval("40 + 2").unwrap(), Value::Int(42));
//! # }
//! ```
//!
//! Internal engine modules are not embedding interfaces:
//! ```compile_fail
//! use quickjs_oxide::engine::compiler::CompileOptions;
//! ```

pub mod engine;
pub mod source;

pub use crate::engine::api::core::{
    AccessorValue, BigIntError, CallableRef, CompiledModule, CompleteOrdinaryPropertyDescriptor,
    Context, CoreValue, DebugInfoMode, DescriptorField, Error, ErrorKind, FromJs,
    FunctionBytecodeRef, FunctionOptions, GcPolicy, GcStats, HeapLimits, Host, HostFunction,
    InterruptHandle, IntoJs, IntoJsArgs, IntoPropertyKey, Js, JsBigInt, JsResult, JsString,
    JsStringError, MemoryReport, ModuleBytecodeRef, ModuleImportAttribute, ModuleImportAttributes,
    ModuleLoader, ModuleScope, ModuleSource, Monotonic, NativeErrorKind, ObjectRef,
    OrdinaryPropertyDescriptor, PendingJobOutcome, PromiseCapability, PromiseSnapshot,
    PromiseState, PropertyKey, QjsHelpers, Raw, RejectionEvent, Runtime, RuntimeError,
    RuntimeOptions, Scope, SnapshotOptions, Stream, SymbolRef, SystemHost, TypedArrayKind,
    TypedArrayView, Value, WellKnownSymbol, declare_thread_stack, number_to_string,
};
#[cfg(feature = "compiler")]
pub use crate::engine::api::core::{CompileOptions, EvalOptions, quickjs_detect_module_bytes};

/// The version of this quickjs-oxide engine crate.
pub const QUICKJS_OXIDE_VERSION: &str = env!("CARGO_PKG_VERSION");

/// The exact upstream release whose observable behavior is the compatibility
/// baseline for this crate.
pub const QUICKJS_COMPAT_VERSION: &str = "2026-06-04";
