//! The front end, the register lowering and the embedding API over `quickjs-oxide-core`.
pub mod api;
pub(crate) mod code;
#[cfg(feature = "compiler")]
pub(crate) mod compiler;
pub(crate) mod value;

#[cfg(all(test, feature = "compiler"))]
pub(crate) mod test_support;
