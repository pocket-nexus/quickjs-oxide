//! The front end's stack instructions and unlinked function and module records,
//! which the register lowering reads.
#[cfg(feature = "compiler")]
pub mod bytecode;
pub mod debug;
#[cfg(feature = "compiler")]
pub mod function;
#[cfg(feature = "compiler")]
pub(crate) mod instruction;
pub mod module;
