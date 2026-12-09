//! The realm's handle and the types of its operations (`ops` defines the
//! operations themselves).

use super::RuntimeError;
use super::runtime::Runtime;
use super::value::ObjectRef;
use super::value::Value;

/// Options of `Context::eval_with_options`.
#[cfg(feature = "compiler")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvalOptions {
    pub filename: String,
    /// The code is freed once nothing names it (a REPL's line), instead of
    /// living as long as the runtime.
    pub transient: bool,
    /// Strip TypeScript type syntax directly during single-pass parsing and
    /// specialize lowering using explicit type/interface hints.
    pub typescript: bool,
    /// Enable Perceus ownership reuse, SROA, and `PackedStruct` lowering.
    /// Defaults to `true`; set to `false` for pure-GC differential testing.
    pub perceus: bool,
    /// Emit Perceus / `PackedStruct` fallback warnings (`--perceus-warn`).
    pub perceus_warn: bool,
    /// Emit per-function Perceus / `PackedStruct` summary report (`--perceus-report`).
    pub perceus_report: bool,
    /// Per-function declared parameter-0 ownership contracts (`(function_name, ownership)`).
    pub declared_ownership: Vec<(
        String,
        crate::engine::code::function::metadata::DeclaredOwnership,
    )>,
}

#[cfg(feature = "compiler")]
impl EvalOptions {
    pub fn new(filename: impl Into<String>) -> Self {
        let filename = filename.into();
        let typescript = crate::engine::compiler::is_typescript_filename(&filename);
        EvalOptions {
            filename,
            transient: false,
            typescript,
            perceus: true,
            perceus_warn: false,
            perceus_report: false,
            declared_ownership: Vec::new(),
        }
    }

    /// These options with [`EvalOptions::transient`] set.
    #[must_use]
    pub fn transient(mut self) -> Self {
        self.transient = true;
        self
    }

    /// These options with [`EvalOptions::typescript`] set.
    #[must_use]
    pub fn typescript(mut self) -> Self {
        self.typescript = true;
        self
    }

    /// Explicitly set [`EvalOptions::perceus`].
    #[must_use]
    pub fn with_perceus(mut self, perceus: bool) -> Self {
        self.perceus = perceus;
        self
    }

    /// Enable [`EvalOptions::perceus_warn`].
    #[must_use]
    pub fn perceus_warn(mut self) -> Self {
        self.perceus_warn = true;
        self
    }

    /// Enable [`EvalOptions::perceus_report`].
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
        ownership: crate::engine::code::function::metadata::DeclaredOwnership,
    ) -> Self {
        self.declared_ownership
            .push((function_name.into(), ownership));
        self
    }
}

#[cfg(feature = "compiler")]
impl Default for EvalOptions {
    fn default() -> Self {
        Self::new(crate::engine::compiler::DEFAULT_EVAL_FILENAME)
    }
}

/// A compiled script, run by `Context::execute`.
#[derive(Clone, Debug, PartialEq)]
pub struct FunctionBytecodeRef {
    function: ObjectRef,
    /// The front end's stack code, which the front end's tests inspect.
    #[cfg(all(test, feature = "compiler"))]
    pub(crate) stack: StackCode,
}

/// A function of a compiled script's stack code: the script's unlinked tree
/// and the child-constant path from its root.
#[cfg(all(test, feature = "compiler"))]
#[derive(Clone)]
pub(crate) struct StackCode {
    pub(crate) root: std::rc::Rc<crate::engine::code::function::UnlinkedFunction>,
    pub(crate) path: Vec<usize>,
}

#[cfg(all(test, feature = "compiler"))]
impl StackCode {
    pub(crate) fn function(&self) -> &crate::engine::code::function::UnlinkedFunction {
        self.path.iter().fold(&self.root, |function, index| {
            function.constants()[*index]
                .as_child()
                .expect("a child-function constant")
        })
    }
}

#[cfg(all(test, feature = "compiler"))]
impl std::fmt::Debug for StackCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StackCode")
            .field("path", &self.path)
            .finish()
    }
}

#[cfg(all(test, feature = "compiler"))]
impl PartialEq for StackCode {
    fn eq(&self, other: &Self) -> bool {
        std::rc::Rc::ptr_eq(&self.root, &other.root) && self.path == other.path
    }
}

/// A compiled module, run by `Context::execute_module`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModuleBytecodeRef {
    name: String,
}

impl ModuleBytecodeRef {
    /// The module's name (its filename).
    pub fn name(&self) -> &str {
        &self.name
    }
}

/// qjs's helpers (`Context::install_qjs_helpers`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QjsHelpers {
    /// `load` and `read` (`qjs --std`).
    pub std: bool,
    /// `scriptArgs`, when set.
    pub script_args: Option<Vec<String>>,
}

/// The runtime's one realm.
#[derive(Clone)]
pub struct Context {
    pub(crate) runtime: Runtime,
}

impl FunctionBytecodeRef {
    #[cfg(feature = "compiler")]
    pub(crate) fn new(
        function: ObjectRef,
        #[cfg(test)] source: &[u8],
        #[cfg(test)] filename: &str,
        #[cfg(test)] debug_info: crate::engine::code::debug::DebugInfoMode,
        #[cfg(test)] typescript: bool,
    ) -> Self {
        FunctionBytecodeRef {
            function,
            #[cfg(all(test, feature = "compiler"))]
            stack: StackCode {
                root: std::rc::Rc::new(
                    crate::engine::compiler::compile_unlinked_script_bytes_with_ts(
                        source, filename, debug_info, typescript,
                    )
                    .expect("the script compiled once"),
                ),
                path: Vec::new(),
            },
        }
    }

    pub(crate) fn function(&self) -> &ObjectRef {
        &self.function
    }
}

impl ModuleBytecodeRef {
    #[cfg(feature = "compiler")]
    pub(crate) fn new(name: &str) -> Self {
        ModuleBytecodeRef {
            name: name.to_owned(),
        }
    }
}

/// The handle of the runtime's one realm. Its operations are listed with
/// the [`Js`](super::Js) trait, which a host function's
/// [`Scope`](super::Scope) shares; each is an inherent method and one
/// engine entry.
impl Context {
    /// The runtime's realm (a second call returns the same one).
    pub fn new(runtime: &Runtime) -> Self {
        runtime.context()
    }

    pub fn runtime(&self) -> &Runtime {
        &self.runtime
    }

    /// Makes `exports` the module `name`: an `import` of the name sees each
    /// value under its name (`default` is the default export), as the
    /// module a [`ModuleLoader`](super::ModuleLoader) returns as
    /// `ModuleSource::Synthetic`. A second definition of the name replaces
    /// the first for later imports.
    pub fn define_module(
        &self,
        name: &str,
        exports: Vec<(String, Value)>,
    ) -> Result<(), RuntimeError> {
        let mut entry = self.runtime.enter()?;
        {
            let view = entry.view();
            for (_, value) in &exports {
                if let Value::Object(ObjectRef { slot })
                | Value::Symbol(super::value::SymbolRef { slot }) = value
                {
                    view.own(slot)?;
                }
            }
        }
        entry.inner.core.forget_module(name);
        self.runtime.shared.modules.borrow_mut().insert(
            name.to_owned(),
            super::runtime::Preloaded::Synthetic(exports),
        );
        Ok(())
    }

    /// Loads and runs a precompiled `.oxc` classic-script code image without
    /// invoking the source parser or compiler.
    pub fn eval_image_bytes(&self, bytes: &[u8]) -> Result<Value, RuntimeError> {
        let mut entry = self.runtime.enter()?;
        let outcome = entry
            .inner
            .core
            .run_image(bytes)
            .map_err(|error| match error {
                oxide_core::bytecode::image::LoadError::Heap(
                    oxide_core::HeapError::OutOfMemory,
                ) => RuntimeError::OutOfMemory,
                other => RuntimeError::Internal(other.to_string()),
            })?;
        entry.view().complete(outcome)
    }

    /// Defines the Test262 host object `$262`; returns it.
    #[cfg(feature = "test262-host")]
    pub fn install_test262_host(&mut self) -> Result<ObjectRef, RuntimeError> {
        {
            let mut entry = self.runtime.enter()?;
            entry.inner.core.install_test262_host()?;
        }
        let global = self.global_object()?;
        self.get(&global, "$262")
    }

    /// Installs the native [`oxide_core::ui_host::FlatBufferUiHost`] as `globalThis.ui`
    /// for headless UI benchmarks and Protocol v1 execution (`--ui-flat-host`).
    #[cfg(feature = "ui")]
    pub fn install_flat_buffer_ui_host(
        &mut self,
        styles_bin: Option<&[u8]>,
    ) -> Result<
        oxide_core::ui_host::LinearAppDriver<oxide_core::ui_host::FlatBufferUiHost>,
        RuntimeError,
    > {
        use oxide_core::ui_host::{
            DEFAULT_TICK_HZ, DEFAULT_VIEWPORT_H, DEFAULT_VIEWPORT_W, FlatBufferUiHost,
            LinearAppDriver, UiBackend,
        };
        let mut entry = self.runtime.enter()?;
        let mut host = FlatBufferUiHost::with_capacity(4096, 65536);
        if let Some(dcst) = styles_bin {
            host.load_styles(dcst)
                .map_err(|e| RuntimeError::Internal(e.to_string()))?;
        }
        let mut drv = LinearAppDriver::with_config(
            host,
            (DEFAULT_VIEWPORT_W, DEFAULT_VIEWPORT_H),
            DEFAULT_TICK_HZ,
        );
        drv.set_dev_atomic_mode(false);
        drv.stop_recording();
        drv.install(&mut entry.inner.core)
            .map_err(|e| RuntimeError::Internal(e.to_string()))?;
        Ok(drv)
    }

    /// If a Protocol v1 application registered via `ui.__pui_mount(app)`, mounts it
    /// with its `rc == 1` `Unique` linear root in Rust, drives scheduled frames until
    /// `next_wake() < 0`, tears down cleanly, and returns `Some((checksum, host_ops, frames))`.
    #[cfg(feature = "ui")]
    pub fn drive_and_teardown_flat_buffer_ui_host(
        &mut self,
        drv: &mut oxide_core::ui_host::LinearAppDriver<oxide_core::ui_host::FlatBufferUiHost>,
    ) -> Result<Option<(u64, u64, u64)>, RuntimeError> {
        use oxide_core::ui_host::TickInput;
        let mut entry = self.runtime.enter()?;
        if !drv.is_app_registered() {
            drv.teardown(&mut entry.inner.core);
            return Ok(None);
        }
        if let Err(err) = drv.mount(&mut entry.inner.core) {
            drv.teardown(&mut entry.inner.core);
            return Err(RuntimeError::Internal(format!(
                "Protocol v1 mount failed: {err}"
            )));
        }
        let mut tick = 0u64;
        while drv.next_wake() >= 0 && tick < 1_000_000 {
            let next = (drv.next_wake() as u64).max(tick + 1);
            tick = next;
            if let Err(err) = drv.tick(&mut entry.inner.core, TickInput::idle(tick)) {
                drv.teardown(&mut entry.inner.core);
                return Err(RuntimeError::Internal(format!(
                    "Protocol v1 tick {tick} failed: {err}"
                )));
            }
        }
        let ck = drv.scene_checksum();
        let ops = drv.host_op_count();
        drv.teardown(&mut entry.inner.core);
        Ok(Some((ck, ops, tick)))
    }
}
