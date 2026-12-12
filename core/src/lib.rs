//! The quickjs-oxide core: 8-byte NaN-boxed values, typed arenas, a value heap
//! with range allocation and a non-moving mark-sweep collector; register
//! bytecode and the loop that runs it; the builtins, the host boundary and the
//! embedder's entries. See `core/README.md`.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

#[cfg(test)]
extern crate std;

pub mod builtins;
pub mod bytecode;
mod clock;
pub mod embed;
mod float;
pub mod heap;
pub mod host;
pub mod runtime;
pub mod shape;
pub mod snapshot;
pub mod ui_host;
pub mod value;
pub mod vm;

pub use builtins::agent::ScriptRunner;
pub use bytecode::{CodeStore, CodeUnit, CodeUnitId, Insn, Opcode, UnitRef, Units};
pub use embed::{KeyName, NativeCx, PropertyDescriptor, RootScope, Rooted};
pub use heap::atom::{KeyKind, PropertyKey};
pub use heap::gc::{Handle, HeapLimits, RootMark};
pub use heap::hash::{FxHashMap, FxHashSet, FxHasher};
pub use heap::object::ObjectKind;
pub use heap::packed::{PackedFieldType, PackedSchemaDesc};
pub use heap::report::{MemoryReport, PerceusStats, TelemetrySnapshot};
pub use heap::{AtomMode, BytecodeTemplate, Heap, HeapError};
pub use runtime::{Intrinsic, Realm, Runtime, RuntimeOptions, ThrownSummary};
pub use shape::PropertyFlags;
pub use snapshot::{SnapshotError, SnapshotOptions};
pub use value::{
    BigIntId, BytecodeId, Kind, ObjectId, ScopeId, ShapeId, StringId, StructId, SymbolId,
    ValidityCellId, Value,
};
pub use vm::{ErrorKind, Output, Throw};
