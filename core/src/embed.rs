//! The embedder's entries: the object, property, conversion and
//! value-construction operations the root crate's API exposes, each one engine
//! entry over the internal operations the loop uses. They are implemented
//! once, on [`NativeCx`], which a [`Runtime`] lends between entries
//! ([`Runtime::native_cx`]) and the loop lends to a host function while it
//! runs; `Runtime` keeps each as a delegation.
//!
//! Rooting: every `Value` passed in must be rooted by the caller (a handle
//! from [`Runtime::hold`], a fixed root, or a value the caller just received
//! and holds before its next entry). Results are unrooted; hold them before
//! the next call that can allocate.

use alloc::{rc::Rc, string::String, vec::Vec};
use core::any::Any;

use crate::bytecode::CodeStore;
use crate::heap::atom::{KeyKind, PropertyKey};
use crate::heap::object::{InternalData, InternalTag, flags};
pub use crate::heap::report::TelemetrySnapshot;
use crate::heap::string::StringRepr;
use crate::runtime::{Realm, Runtime, WellKnown};
use crate::value::{Kind, ObjectId, Value};
use crate::vm::native::{HostBody, HostFn};
use crate::vm::object::Descriptor;
use crate::vm::{Cx, ErrorKind, Services, Throw, ops};
use crate::{Heap, HeapError, ObjectKind};

/// A property descriptor: absent fields are `None`. An accessor has `get`
/// or `set` and no `value` or `writable`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PropertyDescriptor {
    pub value: Option<Value>,
    pub get: Option<Value>,
    pub set: Option<Value>,
    pub writable: Option<bool>,
    pub enumerable: Option<bool>,
    pub configurable: Option<bool>,
}

impl PropertyDescriptor {
    pub fn is_accessor(&self) -> bool {
        self.get.is_some() || self.set.is_some()
    }

    fn to_internal(self) -> Descriptor {
        Descriptor {
            value: self.value,
            get: self.get,
            set: self.set,
            writable: self.writable,
            enumerable: self.enumerable,
            configurable: self.configurable,
        }
    }

    fn from_internal(descriptor: Descriptor) -> Self {
        PropertyDescriptor {
            value: descriptor.value,
            get: descriptor.get,
            set: descriptor.set,
            writable: descriptor.writable,
            enumerable: descriptor.enumerable,
            configurable: descriptor.configurable,
        }
    }
}

/// What a property key names, read without running JavaScript.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyName {
    Index(u32),
    String(Vec<u16>),
    /// A symbol key: the symbol itself (a fixed or otherwise rooted value
    /// whenever the key came from a rooted object).
    Symbol(Value),
}

/// The embedder's view of a running engine: the heap, the realm, the
/// services and the code store, owned (`Runtime::native_cx`) or borrowed
/// (inside a host function).
pub struct NativeCx<'a> {
    pub(crate) heap: &'a mut Heap,
    code: CodeView<'a>,
    pub(crate) realm: &'a Realm,
    pub(crate) host: &'a mut Services,
}

/// The code store a [`NativeCx`] holds: the runtime's own between entries,
/// or the running loop's, shared, inside a host function.
enum CodeView<'a> {
    Owned(&'a mut CodeStore),
    Shared(&'a CodeStore),
}

impl Runtime {
    /// The embedder's view of the runtime between entries.
    #[inline]
    pub fn native_cx(&mut self) -> NativeCx<'_> {
        NativeCx {
            heap: &mut self.heap,
            code: CodeView::Owned(&mut self.code),
            realm: &self.realm,
            host: &mut self.host,
        }
    }
}

/// [`NativeCx::new_host_function`] over the heap and the realm alone (a
/// module loader's compile-time view makes them too).
#[allow(clippy::too_many_arguments)]
pub(crate) fn host_function_with_options(
    heap: &mut Heap,
    realm: &Realm,
    name: &str,
    length: u32,
    constructor: bool,
    non_retaining: bool,
    data: &[Value],
    body: Rc<HostFn>,
) -> Result<ObjectId, HeapError> {
    if heap.has_unique() {
        for &val in data {
            heap.saturate_value_rc(val);
        }
    }
    let record = heap.alloc_internal(
        ObjectKind::Builtin,
        InternalTag::NativeData,
        None,
        0,
        data,
        InternalData::HostFn(HostBody::new(body, !constructor && non_retaining)),
        0,
    )?;
    let mark = heap.roots().mark();
    heap.roots().push(Value::object(record));
    let result = (|| {
        let native = if constructor {
            crate::builtins::Native::HostConstructor
        } else {
            crate::builtins::Native::HostFunction
        };
        let prototype = realm.intrinsic(crate::Intrinsic::FunctionPrototype);
        let function = heap.alloc_native_closure(Some(prototype), native.index(), Some(record))?;
        heap.roots().push(Value::object(function));
        if constructor {
            heap.set_object_flag(function, flags::CONSTRUCTOR);
        }
        let name = heap.alloc_string(name)?;
        crate::builtins::define_name_length(
            heap,
            &realm.names,
            function,
            Value::string(name),
            length,
        )?;
        Ok(function)
    })();
    heap.roots().truncate(mark);
    result
}

pub(crate) fn host_function(
    heap: &mut Heap,
    realm: &Realm,
    name: &str,
    length: u32,
    constructor: bool,
    data: &[Value],
    body: Rc<HostFn>,
) -> Result<ObjectId, HeapError> {
    host_function_with_options(heap, realm, name, length, constructor, false, data, body)
}

/// [`NativeCx::new_host_object`] over the heap alone.
pub(crate) fn host_object(
    heap: &mut Heap,
    prototype: Option<ObjectId>,
    data: Rc<dyn Any>,
) -> Result<ObjectId, HeapError> {
    heap.alloc_internal(
        ObjectKind::Builtin,
        InternalTag::HostData,
        prototype,
        4,
        &[],
        InternalData::HostData(data),
        0,
    )
}

impl<'a> NativeCx<'a> {
    /// The same view for a shorter borrow.
    pub fn reborrow(&mut self) -> NativeCx<'_> {
        NativeCx {
            heap: self.heap,
            code: match &mut self.code {
                CodeView::Owned(code) => CodeView::Owned(code),
                CodeView::Shared(code) => CodeView::Shared(code),
            },
            realm: self.realm,
            host: self.host,
        }
    }

    /// The view of the loop's context, for a host function.
    pub(crate) fn from_cx<'b>(cx: &'b mut Cx<'_>) -> NativeCx<'b> {
        NativeCx {
            heap: cx.heap,
            code: CodeView::Shared(cx.static_code),
            realm: cx.realm,
            host: cx.host,
        }
    }

    /// The loop's context for one operation.
    #[inline]
    pub(crate) fn cx(&mut self) -> Cx<'_> {
        let static_code: &CodeStore = match &self.code {
            CodeView::Owned(code) => code,
            CodeView::Shared(code) => code,
        };
        Cx {
            heap: self.heap,
            static_code,
            realm: self.realm,
            host: self.host,
        }
    }

    /// The heap, the code store and the realm for a compilation. Its units
    /// go in the code store when the store is owned and `transient` is
    /// false, else in the heap: inside a host function the running loop
    /// borrows the store, so code compiled there is transient whatever
    /// `transient` says.
    pub fn compiler(&mut self, transient: bool) -> crate::vm::compile::Compiler<'_> {
        match &mut self.code {
            CodeView::Owned(code) => {
                if transient {
                    crate::vm::compile::Compiler::new(self.heap, code, self.realm)
                } else {
                    crate::vm::compile::Compiler::owned(self.heap, code, self.realm)
                }
            }
            CodeView::Shared(code) => {
                crate::vm::compile::Compiler::new(self.heap, code, self.realm)
            }
        }
    }

    /// Whether the code store is the runtime's own (between entries), not
    /// the running loop's (inside a host function).
    pub fn owns_code(&self) -> bool {
        matches!(self.code, CodeView::Owned(_))
    }

    #[inline]
    pub fn heap(&self) -> &Heap {
        self.heap
    }

    #[inline]
    pub fn heap_mut(&mut self) -> &mut Heap {
        self.heap
    }

    #[inline]
    pub fn realm(&self) -> &'a Realm {
        self.realm
    }

    /// The flag another thread sets to interrupt the running script.
    pub fn interrupt_flag(&self) -> alloc::sync::Arc<core::sync::atomic::AtomicBool> {
        alloc::sync::Arc::clone(&self.host.interrupt)
    }

    /// Whether an interrupt is unwinding (the last throw was one).
    pub fn is_interrupted(&self) -> bool {
        self.heap.vm.interrupted
    }

    /// Ends an interrupt's unwinding, at the outermost entry: the runtime
    /// runs scripts again.
    pub fn clear_interrupted(&mut self) {
        self.heap.vm.interrupted = false;
        self.heap.vm.poll = crate::vm::INTERRUPT_INTERVAL;
    }

    /// Runs `install` with the atoms it interns pinned, as the builtins'
    /// are.
    pub(crate) fn installing<T>(&mut self, install: impl FnOnce(&mut Cx<'_>) -> T) -> T {
        let mode = self.heap.set_atom_mode(crate::heap::AtomMode::Pin);
        let result = install(&mut self.cx());
        self.heap.set_atom_mode(mode);
        result
    }

    /// [`Runtime::install_std`].
    pub fn install_std(&mut self) -> Result<(), HeapError> {
        self.installing(crate::builtins::install_std)
    }

    /// [`Runtime::install_qjs_helpers`].
    pub fn install_qjs_helpers(&mut self, script_args: Option<&[String]>) -> Result<(), HeapError> {
        self.installing(|cx| crate::builtins::install_qjs_helpers(cx, script_args))
    }

    /// The bytes of host stack nested re-entries into the loop may use.
    pub fn set_native_stack_budget(&mut self, bytes: usize) {
        self.heap.vm.native_budget = bytes;
    }
}

impl<'a> NativeCx<'a> {
    // ---- calls and handles ----

    /// Calls `function`; the result or the thrown value is unrooted. The
    /// caller keeps `function` alive (a handle or a rooted object).
    pub fn call(&mut self, function: Value, this: Value, args: &[Value]) -> Result<Value, Throw> {
        crate::vm::call(&mut self.cx(), function, this, args)
    }

    /// Calls `function(state_arg0, ...rest_args)` transferring linear Perceus
    /// ownership of `state_arg0` without saturating its reference count.
    pub fn call_linear(
        &mut self,
        function: Value,
        this: Value,
        state_arg0: Value,
        rest_args: &[Value],
    ) -> Result<Value, Throw> {
        crate::vm::call_linear(&mut self.cx(), function, this, state_arg0, rest_args)
    }

    /// Calls `function(borrowed_arg0)` borrowing `borrowed_arg0` read-only via
    /// `PERCEUS_BORROW` without saturating or dropping `borrowed_arg0`.
    pub fn call_borrow(
        &mut self,
        function: Value,
        this: Value,
        borrowed_arg0: Value,
    ) -> Result<Value, Throw> {
        crate::vm::call_borrow(&mut self.cx(), function, this, borrowed_arg0, &[])
    }

    /// Calls `function(borrowed_arg0, ...rest_args)` borrowing `borrowed_arg0`
    /// read-only via `PERCEUS_BORROW` and passing `rest_args` as ordinary safe
    /// arguments.
    pub fn call_borrow_with(
        &mut self,
        function: Value,
        this: Value,
        borrowed_arg0: Value,
        rest_args: &[Value],
    ) -> Result<Value, Throw> {
        crate::vm::call_borrow(&mut self.cx(), function, this, borrowed_arg0, rest_args)
    }

    /// Stores `value` in the runtime's single-owner linear state root without
    /// saturating its Perceus reference count (dropping any previous linear root).
    pub fn set_linear_state(&mut self, value: Value) {
        if let Some(old) = self.heap.roots.linear.replace(value) {
            self.heap.drop_perceus_value(old);
        }
    }

    /// Deep-clones any clean `PackedStruct` / plain `Ordinary` object / plain
    /// dense `Array` / non-atom `String` tree in `value` into fresh unaliased
    /// `rc == 1` (`RC_UNIQUE_LEAF` / `RC_UNIQUE_PARENT`) slots and installs the
    /// result as the runtime's single-owner linear state root.
    pub fn set_linear_state_cloned(&mut self, value: Value) -> Result<(), HeapError> {
        let object_proto = self.realm.intrinsic(crate::Intrinsic::ObjectPrototype);
        let array_proto = self.realm.intrinsic(crate::Intrinsic::ArrayPrototype);
        let intrinsics = self.realm.intrinsics_raw();
        let cloned =
            self.heap
                .clone_unique_packed_tree(value, object_proto, array_proto, &intrinsics)?;
        self.set_linear_state(cloned);
        Ok(())
    }

    /// Installs `value` directly as the runtime's single-owner linear state root
    /// when `value` is already unaliased unique (or primitive), or deep-clones
    /// it into an unaliased unique tree if shared (`E2`).
    pub fn set_linear_state_unique(&mut self, value: Value) -> Result<(), HeapError> {
        if !value.is_heap() || self.heap.is_unique_value(value) {
            self.set_linear_state(value);
            Ok(())
        } else {
            self.set_linear_state_cloned(value)
        }
    }

    /// Advances the runtime's linear state root in place via `PERCEUS_CALL`.
    /// If `step` throws, the consumed linear root is cleared (`has_linear_state() == false`)
    /// with zero broken RC invariants so the host can invoke `recover()` (`E2`).
    pub fn step_linear(&mut self, step: Value, rest_args: &[Value]) -> Result<(), Throw> {
        let state = self.take_linear_state();
        let next = self.call_linear(step, Value::UNDEFINED, state, rest_args)?;
        self.set_linear_state(next);
        Ok(())
    }

    /// Atomically advances the runtime's linear state root by deep-cloning the
    /// current linear root into an unaliased unique tree first and running
    /// `step` on the clone (`E2`). If `step` throws, the original linear root
    /// remains completely untouched in `Roots::linear` and `Err(Throw)` is returned.
    pub fn step_linear_atomic(&mut self, step: Value, rest_args: &[Value]) -> Result<(), Throw> {
        let object_proto = self.realm.intrinsic(crate::Intrinsic::ObjectPrototype);
        let array_proto = self.realm.intrinsic(crate::Intrinsic::ArrayPrototype);
        let intrinsics = self.realm.intrinsics_raw();
        let cloned_state = match self.heap.roots.linear {
            Some(orig) => self
                .heap
                .clone_unique_packed_tree_preserving_src(
                    orig,
                    object_proto,
                    array_proto,
                    &intrinsics,
                )
                .map_err(|err| crate::vm::error::heap_error(&self.cx(), err))?,
            None => Value::UNDEFINED,
        };
        let next = self.call_linear(step, Value::UNDEFINED, cloned_state, rest_args)?;
        self.set_linear_state(next);
        Ok(())
    }

    /// Borrows the current linear state root value (`UNDEFINED` if unset).
    pub fn linear_state(&self) -> Value {
        self.heap.roots.linear.unwrap_or(Value::UNDEFINED)
    }

    /// Takes ownership of the runtime's linear state root (leaving it empty).
    pub fn take_linear_state(&mut self) -> Value {
        self.heap.roots.linear.take().unwrap_or(Value::UNDEFINED)
    }

    /// Drops and clears any currently stored linear state root.
    pub fn clear_linear_state(&mut self) {
        if let Some(old) = self.heap.roots.linear.take() {
            self.heap.drop_perceus_value(old);
        }
    }

    /// True when a linear state root is currently stored.
    pub fn has_linear_state(&self) -> bool {
        self.heap.roots.linear.is_some()
    }

    /// Runs a script function with the global object as `this`, rooting
    /// `script` for the duration of the call.
    pub fn run_script(&mut self, script: ObjectId) -> Result<Value, Throw> {
        let global = Value::object(self.realm.global());
        let script_val = Value::object(script);
        let mark = self.heap.roots().mark();
        self.heap.saturate_value_rc(script_val);
        self.heap.roots().push(script_val);
        let result = self.call(script_val, global, &[]);
        self.heap.roots().truncate(mark);
        result
    }

    /// Runs `f` with a lexical [`RootScope`] whose rooted values are
    /// automatically truncated from the root stack on return.
    #[inline]
    pub fn scope<R>(&mut self, f: impl for<'s, 'id> FnOnce(&mut RootScope<'s, 'a, 'id>) -> R) -> R {
        let mark = self.heap.roots().mark();
        let mut scope = RootScope {
            cx: self,
            mark,
            _id: core::marker::PhantomData,
        };
        f(&mut scope)
    }

    /// Holds `value` in a temporary [`crate::Handle`] for `f` and releases it
    /// before returning.
    #[inline]
    pub fn with_held<R>(
        &mut self,
        value: Value,
        f: impl FnOnce(&mut Self, crate::Handle) -> R,
    ) -> R {
        let handle = self.hold(value);
        let out = f(self, handle);
        self.release(handle);
        out
    }

    /// Whether execution is currently inside a [`NativeCx::new_host_function_non_retaining`] call.
    #[inline]
    pub fn is_non_retaining(&self) -> bool {
        self.heap.vm.non_retaining_depth != 0
    }

    /// Holds `value` for the embedder until [`NativeCx::release`].
    pub fn hold(&mut self, value: Value) -> crate::Handle {
        assert_eq!(
            self.heap.vm.non_retaining_depth, 0,
            "non-retaining host function must not retain a Handle"
        );
        self.heap.saturate_value_rc(value);
        self.heap.handles().create(value)
    }

    /// Holds an already-saturated value (such as the host function `callee`)
    /// without mutating any Perceus reference count.
    #[doc(hidden)]
    pub fn hold_saturated(&mut self, value: Value) -> crate::Handle {
        assert!(
            !self.heap.is_unique_value(value),
            "hold_saturated requires an already-saturated value"
        );
        self.heap.handles().create(value)
    }

    pub fn held(&self, handle: crate::Handle) -> Value {
        self.heap.handles_ref().get(handle)
    }

    pub fn release(&mut self, handle: crate::Handle) {
        self.heap.handles().release(handle);
    }

    pub fn global_object(&self) -> ObjectId {
        self.realm.global()
    }

    pub fn intrinsic(&self, intrinsic: crate::Intrinsic) -> ObjectId {
        self.realm.intrinsic(intrinsic)
    }

    /// Materializes `intrinsic`'s lazy builtin group if needed and returns its
    /// object id.
    pub fn ensure_intrinsic(&mut self, intrinsic: crate::Intrinsic) -> Result<ObjectId, HeapError> {
        let mut cx = self.cx();
        if intrinsic == crate::Intrinsic::IteratorPrototype {
            crate::builtins::ensure_lazy_group(
                &mut cx,
                crate::runtime::LazyGroup::IteratorHelpers,
            )?;
        }
        cx.ensure_intrinsic(intrinsic)
    }

    /// An ordinary object inheriting from `%Object.prototype%`.
    pub fn new_object(&mut self) -> Result<ObjectId, HeapError> {
        let prototype = self.intrinsic(crate::Intrinsic::ObjectPrototype);
        self.heap
            .alloc_object(ObjectKind::Ordinary, Some(prototype), 4)
    }

    // ---- host functions and host objects ----

    /// A host function named `name` with `length`, whose body is `body`
    /// and whose captured values are `data` (read through
    /// [`NativeCall::data`](crate::vm::native::NativeCall::data)). A
    /// `constructor` may be called by `new`; it gets no `prototype`
    /// property (the embedder defines one). `data` must be rooted by the
    /// caller.
    pub fn new_host_function(
        &mut self,
        name: &str,
        length: u32,
        constructor: bool,
        data: &[Value],
        body: Rc<HostFn>,
    ) -> Result<ObjectId, HeapError> {
        host_function(self.heap, self.realm, name, length, constructor, data, body)
    }

    /// Like [`NativeCx::new_host_function`], declaring that `body` only reads
    /// its arguments during the call and retains none of them in the heap or
    /// host state. Calling a non-retaining host function does not saturate the
    /// Perceus reference counts of borrowed arguments.
    pub fn new_host_function_non_retaining(
        &mut self,
        name: &str,
        length: u32,
        data: &[Value],
        body: Rc<HostFn>,
    ) -> Result<ObjectId, HeapError> {
        host_function_with_options(self.heap, self.realm, name, length, false, true, data, body)
    }

    /// An object inheriting from `prototype` (`None` for null) that holds
    /// the embedder's `data`, read back by [`NativeCx::host_data`]. The datum
    /// drops when the object is collected.
    pub fn new_host_object(
        &mut self,
        prototype: Option<ObjectId>,
        data: Rc<dyn Any>,
    ) -> Result<ObjectId, HeapError> {
        host_object(self.heap, prototype, data)
    }

    /// The datum of a host object, whatever its type; `None` for any other
    /// object.
    pub fn host_data(&self, object: ObjectId) -> Option<Rc<dyn Any>> {
        if self.heap.internal_tag(object) != InternalTag::HostData {
            return None;
        }
        match &self.heap.internal(object).data {
            InternalData::HostData(data) => Some(Rc::clone(data)),
            _ => None,
        }
    }

    // ---- keys ----

    /// The property key of `name` (an array index when it is one's canonical
    /// form). ASCII keys hit the one-byte fast path with zero temporary
    /// allocation when the atom is already interned.
    pub fn key(&mut self, name: &str) -> Result<PropertyKey, HeapError> {
        if name.is_ascii() {
            self.heap.property_key_latin1(name.as_bytes())
        } else {
            self.heap.property_key(name)
        }
    }

    /// The property key of the Latin-1 string `bytes` (an array index when it
    /// is one's canonical form).
    pub fn key_latin1(&mut self, bytes: &[u8]) -> Result<PropertyKey, HeapError> {
        self.heap.property_key_latin1(bytes)
    }

    /// The property key of the string `units` (an array index when it is
    /// one's canonical form).
    pub fn key_from_units(&mut self, units: &[u16]) -> Result<PropertyKey, HeapError> {
        self.heap.property_key_units(units)
    }

    /// The key of a symbol value; `None` for any other value.
    pub fn key_from_symbol(&self, symbol: Value) -> Option<PropertyKey> {
        symbol.as_symbol().map(PropertyKey::symbol)
    }

    /// `ToPropertyKey(value)`.
    pub fn to_property_key(&mut self, value: Value) -> Result<PropertyKey, Throw> {
        ops::to_property_key(&mut self.cx(), value)
    }

    pub fn key_name(&self, key: PropertyKey) -> KeyName {
        match key.kind() {
            KeyKind::Index(index) => KeyName::Index(index),
            KeyKind::String(id) => KeyName::String(self.heap.string(id).repr().units().collect()),
            KeyKind::Symbol(id) => KeyName::Symbol(Value::symbol(id)),
        }
    }

    // ---- objects ----

    /// `object.[[Get]](key, receiver)`.
    pub fn get(
        &mut self,
        object: ObjectId,
        key: PropertyKey,
        receiver: Value,
    ) -> Result<Value, Throw> {
        crate::vm::object::get(&mut self.cx(), object, key, receiver)
    }

    /// `object.[[Set]](key, value, receiver)`.
    pub fn set(
        &mut self,
        object: ObjectId,
        key: PropertyKey,
        value: Value,
        receiver: Value,
    ) -> Result<bool, Throw> {
        crate::vm::object::set(&mut self.cx(), object, key, value, receiver)
    }

    /// `object.[[GetOwnProperty]](key)`.
    pub fn get_own_property(
        &mut self,
        object: ObjectId,
        key: PropertyKey,
    ) -> Result<Option<PropertyDescriptor>, Throw> {
        Ok(
            crate::vm::object::get_own_property(&mut self.cx(), object, key)?
                .map(PropertyDescriptor::from_internal),
        )
    }

    /// `object.[[DefineOwnProperty]](key, descriptor)`.
    pub fn define_own_property(
        &mut self,
        object: ObjectId,
        key: PropertyKey,
        descriptor: &PropertyDescriptor,
    ) -> Result<bool, Throw> {
        crate::vm::object::define_own_property(
            &mut self.cx(),
            object,
            key,
            &descriptor.to_internal(),
        )
    }

    /// `object.[[Delete]](key)`.
    pub fn delete_property(&mut self, object: ObjectId, key: PropertyKey) -> Result<bool, Throw> {
        crate::vm::object::delete(&mut self.cx(), object, key)
    }

    /// `HasProperty(object, key)`.
    pub fn has_property(&mut self, object: ObjectId, key: PropertyKey) -> Result<bool, Throw> {
        crate::vm::object::has_property(&mut self.cx(), object, key)
    }

    /// `HasOwnProperty(object, key)`.
    pub fn has_own_property(&mut self, object: ObjectId, key: PropertyKey) -> Result<bool, Throw> {
        crate::vm::object::has_own_property(&mut self.cx(), object, key)
    }

    /// `object.[[Get]](key, object)` for a string property name, rooting
    /// `object` and the interned key across safepoints.
    pub fn get_str(&mut self, object: ObjectId, name: &str) -> Result<Value, Throw> {
        let receiver = self.heap.value_of_object(object);
        let mark = self.heap.roots().mark();
        self.heap.saturate_value_rc(receiver);
        self.heap.roots().push(receiver);
        let result = match self.key(name) {
            Ok(key) => {
                if let Some(atom) = key.heap_value() {
                    self.heap.roots().push(atom);
                }
                self.get(object, key, receiver)
            }
            Err(error) => Err(crate::vm::error::heap_error(&self.cx(), error)),
        };
        self.heap.roots().truncate(mark);
        result
    }

    /// `object.[[Set]](key, value, object)` for a string property name,
    /// rooting `object`, `value`, and the interned key across safepoints.
    pub fn set_str(&mut self, object: ObjectId, name: &str, value: Value) -> Result<bool, Throw> {
        let receiver = self.heap.value_of_object(object);
        let mark = self.heap.roots().mark();
        self.heap.saturate_value_rc(receiver);
        self.heap.saturate_value_rc(value);
        self.heap.roots().push(receiver);
        self.heap.roots().push(value);
        let result = match self.key(name) {
            Ok(key) => {
                if let Some(atom) = key.heap_value() {
                    self.heap.roots().push(atom);
                }
                self.set(object, key, value, receiver)
            }
            Err(error) => Err(crate::vm::error::heap_error(&self.cx(), error)),
        };
        self.heap.roots().truncate(mark);
        result
    }

    /// `object.[[DefineOwnProperty]](key, descriptor)` for a string property
    /// name, rooting `object`, descriptor values, and the interned key across
    /// safepoints.
    pub fn define_own_str(
        &mut self,
        object: ObjectId,
        name: &str,
        descriptor: &PropertyDescriptor,
    ) -> Result<bool, Throw> {
        let obj_val = self.heap.value_of_object(object);
        let mark = self.heap.roots().mark();
        self.heap.saturate_value_rc(obj_val);
        self.heap.roots().push(obj_val);
        for candidate in [descriptor.value, descriptor.get, descriptor.set]
            .into_iter()
            .flatten()
        {
            self.heap.saturate_value_rc(candidate);
            self.heap.roots().push(candidate);
        }
        let result = match self.key(name) {
            Ok(key) => {
                if let Some(atom) = key.heap_value() {
                    self.heap.roots().push(atom);
                }
                self.define_own_property(object, key, descriptor)
            }
            Err(error) => Err(crate::vm::error::heap_error(&self.cx(), error)),
        };
        self.heap.roots().truncate(mark);
        result
    }

    /// `HasProperty(object, key)` for a string property name.
    pub fn has_str(&mut self, object: ObjectId, name: &str) -> Result<bool, Throw> {
        let obj_val = self.heap.value_of_object(object);
        let mark = self.heap.roots().mark();
        self.heap.saturate_value_rc(obj_val);
        self.heap.roots().push(obj_val);
        let result = match self.key(name) {
            Ok(key) => {
                if let Some(atom) = key.heap_value() {
                    self.heap.roots().push(atom);
                }
                self.has_property(object, key)
            }
            Err(error) => Err(crate::vm::error::heap_error(&self.cx(), error)),
        };
        self.heap.roots().truncate(mark);
        result
    }

    /// `HasOwnProperty(object, key)` for a string property name.
    pub fn has_own_str(&mut self, object: ObjectId, name: &str) -> Result<bool, Throw> {
        let obj_val = self.heap.value_of_object(object);
        let mark = self.heap.roots().mark();
        self.heap.saturate_value_rc(obj_val);
        self.heap.roots().push(obj_val);
        let result = match self.key(name) {
            Ok(key) => {
                if let Some(atom) = key.heap_value() {
                    self.heap.roots().push(atom);
                }
                self.has_own_property(object, key)
            }
            Err(error) => Err(crate::vm::error::heap_error(&self.cx(), error)),
        };
        self.heap.roots().truncate(mark);
        result
    }

    /// `object.[[Delete]](key)` for a string property name.
    pub fn delete_str(&mut self, object: ObjectId, name: &str) -> Result<bool, Throw> {
        let obj_val = self.heap.value_of_object(object);
        let mark = self.heap.roots().mark();
        self.heap.saturate_value_rc(obj_val);
        self.heap.roots().push(obj_val);
        let result = match self.key(name) {
            Ok(key) => {
                if let Some(atom) = key.heap_value() {
                    self.heap.roots().push(atom);
                }
                self.delete_property(object, key)
            }
            Err(error) => Err(crate::vm::error::heap_error(&self.cx(), error)),
        };
        self.heap.roots().truncate(mark);
        result
    }

    /// `object.[[OwnPropertyKeys]]()`.
    pub fn own_property_keys(&mut self, object: ObjectId) -> Result<Vec<PropertyKey>, Throw> {
        crate::vm::object::own_property_keys(&mut self.cx(), object)
    }

    /// `object.[[GetPrototypeOf]]()`.
    pub fn get_prototype_of(&mut self, object: ObjectId) -> Result<Option<ObjectId>, Throw> {
        let mut cx = self.cx();
        let proto = crate::vm::object::get_prototype_of(&mut cx, object)?;
        crate::vm::object::as_object_or_inflate(&mut cx, proto)
    }

    /// `object.[[SetPrototypeOf]](prototype)`.
    pub fn set_prototype_of(
        &mut self,
        object: ObjectId,
        prototype: Option<ObjectId>,
    ) -> Result<bool, Throw> {
        let prototype = prototype.map_or(Value::NULL, Value::object);
        crate::vm::object::set_prototype_of(&mut self.cx(), object, prototype)
    }

    /// `object.[[PreventExtensions]]()`.
    pub fn prevent_extensions(&mut self, object: ObjectId) -> Result<bool, Throw> {
        crate::vm::object::prevent_extensions(&mut self.cx(), object)
    }

    /// `Construct(function, args, new_target)`; `new_target` is `function`
    /// itself for a plain `new`.
    pub fn construct(
        &mut self,
        function: Value,
        args: &[Value],
        new_target: Value,
    ) -> Result<Value, Throw> {
        crate::vm::construct(&mut self.cx(), function, args, new_target)
    }

    /// `IsCallable(value)`.
    pub fn is_callable(&self, value: Value) -> bool {
        ops::is_callable(self.heap, value)
    }

    /// `IsConstructor(value)`.
    pub fn is_constructor(&self, value: Value) -> bool {
        value
            .as_object()
            .is_some_and(|object| self.heap.header(object).has(flags::CONSTRUCTOR))
    }

    /// `IsArray(value)`: throws for a revoked proxy.
    pub fn is_array(&mut self, value: Value) -> Result<bool, Throw> {
        crate::vm::object::is_array(&mut self.cx(), value)
    }

    /// Whether `value` is an Error instance (has `[[ErrorData]]`).
    pub fn is_error(&self, value: Value) -> bool {
        value
            .as_object()
            .is_some_and(|object| self.heap.header(object).has(flags::ERROR))
    }

    /// Whether `value` is a promise.
    pub fn is_promise(&mut self, value: Value) -> bool {
        crate::vm::jobs::is_promise(&self.cx(), value)
    }

    pub fn object_kind(&self, object: ObjectId) -> ObjectKind {
        self.heap.object_kind(object)
    }

    /// An ordinary object inheriting from `prototype` (`None` for null).
    pub fn new_object_with_prototype(
        &mut self,
        prototype: Option<ObjectId>,
    ) -> Result<ObjectId, HeapError> {
        self.heap.alloc_object(ObjectKind::Ordinary, prototype, 4)
    }

    /// `CreateArrayFromList(values)`.
    pub fn new_array_from(&mut self, values: &[Value]) -> Result<ObjectId, Throw> {
        let mut cx = self.cx();
        let length = u32::try_from(values.len()).unwrap_or(u32::MAX);
        let prototype = cx.realm.intrinsic(crate::Intrinsic::ArrayPrototype);
        let array = cx
            .heap
            .alloc_array(Some(prototype), length)
            .map_err(|error| crate::vm::error::heap_error(&cx, error))?;
        let mark = cx.heap.roots().mark();
        cx.heap.roots().push(Value::object(array));
        let mut result = Ok(array);
        for (index, &value) in values.iter().enumerate() {
            let key = crate::vm::object::index_key(&mut cx, index as u32);
            if let Err(error) = key.and_then(|key| {
                crate::vm::object::create_data_property_or_throw(&mut cx, array, key, value)
            }) {
                result = Err(error);
                break;
            }
        }
        cx.heap.roots().truncate(mark);
        result
    }

    /// A new error object of `kind` with `message`, a `stack` from the
    /// running frames.
    pub fn new_error(&mut self, kind: ErrorKind, message: &str) -> Result<Value, HeapError> {
        let message = self.heap.alloc_string(message)?;
        crate::vm::error::new_error(&mut self.cx(), kind, Value::string(message))
    }

    /// A new error object located at `file:line:column` (a compile error):
    /// `fileName`, `lineNumber` and `columnNumber`, and a `stack` that
    /// starts there, the running frames after it.
    pub fn new_located_error(
        &mut self,
        kind: ErrorKind,
        message: &str,
        file: &str,
        line: u32,
        column: u32,
    ) -> Result<Value, HeapError> {
        let message = self.heap.alloc_string(message)?;
        let location = crate::vm::error::Location { file, line, column };
        crate::vm::error::new_error_at(
            &mut self.cx(),
            kind,
            Value::string(message),
            Some(location),
            0,
        )
    }

    /// `NewPromiseCapability(%Promise%)`: the promise and its resolving
    /// functions, unrooted.
    pub fn new_promise_capability(&mut self) -> Result<(ObjectId, ObjectId, ObjectId), Throw> {
        let mut cx = self.cx();
        let prototype = cx.ensure_intrinsic_throw(crate::Intrinsic::PromisePrototype)?;
        let promise = crate::vm::jobs::new_promise(&mut cx, prototype)?;
        let mark = cx.heap.roots().mark();
        cx.heap.roots().push(Value::object(promise));
        let functions = crate::vm::jobs::resolving_functions(&mut cx, promise);
        cx.heap.roots().truncate(mark);
        let (resolve, reject) = functions?;
        Ok((promise, resolve, reject))
    }

    /// A pending promise of `%Promise.prototype%`.
    pub fn new_promise(&mut self) -> Result<ObjectId, Throw> {
        let mut cx = self.cx();
        let prototype = cx.ensure_intrinsic_throw(crate::Intrinsic::PromisePrototype)?;
        crate::vm::jobs::new_promise(&mut cx, prototype)
    }

    // ---- buffers ----

    /// A new `ArrayBuffer` of `len` zero bytes; a `RangeError` past
    /// [`MAX_BUFFER_LENGTH`](crate::heap::buffer::MAX_BUFFER_LENGTH).
    pub fn new_array_buffer(&mut self, len: usize) -> Result<ObjectId, Throw> {
        let mut cx = self.cx();
        let mark = cx.heap.roots().mark();
        let buffer = crate::builtins::new_array_buffer(&mut cx, len);
        cx.heap.roots().truncate(mark);
        buffer
    }

    /// A new immutable zero-copy `ArrayBuffer` backed by `bytes` (e.g. Flash rodata).
    pub fn new_static_array_buffer(&mut self, bytes: &'static [u8]) -> Result<ObjectId, Throw> {
        let mut cx = self.cx();
        let mark = cx.heap.roots().mark();
        let buffer = crate::builtins::new_static_array_buffer(&mut cx, bytes);
        cx.heap.roots().truncate(mark);
        buffer
    }

    /// The buffer record of an `ArrayBuffer` or `SharedArrayBuffer`.
    fn buffer(&self, object: ObjectId) -> Option<&crate::heap::buffer::Buffer> {
        match self.heap.internal_tag(object) {
            InternalTag::ArrayBuffer | InternalTag::SharedArrayBuffer => {
                Some(crate::vm::typed::buffer(self.heap, object))
            }
            _ => None,
        }
    }

    /// A buffer's length in bytes; `None` when `object` is not a buffer or
    /// is detached.
    pub fn array_buffer_len(&self, object: ObjectId) -> Option<usize> {
        self.buffer(object)
            .filter(|buffer| !buffer.detached)
            .map(crate::heap::buffer::Buffer::len)
    }

    /// Checks that `offset..offset + len` is in an attached buffer: a
    /// `TypeError` for anything else, a `RangeError` past its end.
    fn buffer_range(&mut self, object: ObjectId, offset: usize, len: usize) -> Result<(), Throw> {
        let Some(buffer) = self.buffer(object) else {
            return Err(crate::vm::error::type_error(
                &mut self.cx(),
                "not an ArrayBuffer",
            ));
        };
        if buffer.detached {
            return Err(crate::vm::error::type_error(
                &mut self.cx(),
                "ArrayBuffer is detached",
            ));
        }
        if offset.checked_add(len).is_none_or(|end| end > buffer.len()) {
            return Err(crate::vm::error::range_error(
                &mut self.cx(),
                "out of bound",
            ));
        }
        Ok(())
    }

    /// Copies `out.len()` bytes of the buffer from `offset` (a shared
    /// buffer's byte by byte through its atomics).
    pub fn array_buffer_read(
        &mut self,
        object: ObjectId,
        offset: usize,
        out: &mut [u8],
    ) -> Result<(), Throw> {
        self.buffer_range(object, offset, out.len())?;
        crate::vm::typed::buffer(self.heap, object).read(offset, out);
        Ok(())
    }

    /// Writes `data` into the buffer at `offset`.
    pub fn array_buffer_write(
        &mut self,
        object: ObjectId,
        offset: usize,
        data: &[u8],
    ) -> Result<(), Throw> {
        self.buffer_range(object, offset, data.len())?;
        if crate::vm::typed::buffer(self.heap, object).is_immutable() {
            return Err(crate::vm::error::type_error(
                &mut self.cx(),
                "ArrayBuffer is immutable",
            ));
        }
        crate::vm::typed::buffer_mut(self.heap, object).write(offset, data);
        Ok(())
    }

    /// The bytes of an attached `ArrayBuffer`; `None` for anything else,
    /// a `SharedArrayBuffer` included (its bytes are atomics).
    pub fn array_buffer_bytes(&self, object: ObjectId) -> Option<&[u8]> {
        self.buffer(object)
            .filter(|buffer| !buffer.detached)
            .and_then(crate::heap::buffer::Buffer::owned_slice)
    }

    /// A `DataView`'s backing buffer, byte offset and current byte length
    /// (`None` when out of bounds or detached); `None` for anything but a `DataView`.
    pub fn data_view_view(&self, object: ObjectId) -> Option<(ObjectId, usize, Option<usize>)> {
        if self.heap.internal_tag(object) != InternalTag::DataView {
            return None;
        }
        let (view, buffer) = crate::vm::typed::view(self.heap, object);
        let store = crate::vm::typed::buffer(self.heap, buffer);
        let len = view.current_length(store.len(), store.detached, 1);
        Some((buffer, view.byte_offset(), len))
    }

    /// A typed array's element kind, buffer, byte offset and current
    /// length (`None` when it is out of bounds of its buffer or the buffer
    /// is detached); `None` for anything but a typed array.
    pub fn typed_array_view(
        &self,
        object: ObjectId,
    ) -> Option<(
        crate::heap::buffer::ElementKind,
        ObjectId,
        usize,
        Option<usize>,
    )> {
        if self.heap.internal_tag(object) != InternalTag::TypedArray {
            return None;
        }
        let (view, buffer) = crate::vm::typed::view(self.heap, object);
        Some((
            view.kind,
            buffer,
            view.byte_offset(),
            crate::vm::typed::length(self.heap, object),
        ))
    }

    /// QuickJS's `JS_DetachArrayBuffer`: detaches an ArrayBuffer; anything
    /// else is ignored.
    pub fn detach_array_buffer(&mut self, value: Value) -> Result<(), Throw> {
        let is_buffer = value.as_object().is_some_and(|object| {
            self.heap.internal_tag(object) == crate::heap::object::InternalTag::ArrayBuffer
        });
        if is_buffer {
            crate::builtins::detach_buffer(&mut self.cx(), value)?;
        }
        Ok(())
    }

    // ---- primitives ----

    pub fn new_string(&mut self, text: &str) -> Result<Value, HeapError> {
        self.heap.alloc_string(text).map(Value::string)
    }

    pub fn new_string_units(&mut self, units: &[u16]) -> Result<Value, HeapError> {
        self.heap.alloc_string_units(units).map(Value::string)
    }

    /// A string of `repr`, which the caller made canonical (`OneByte`
    /// whenever every unit fits in a byte).
    pub fn new_string_repr(&mut self, repr: StringRepr) -> Result<Value, HeapError> {
        self.heap.alloc_string_repr(repr).map(Value::string)
    }

    /// A string value's code units, flattened; `None` for any other value.
    pub fn string_repr(&self, value: Value) -> Option<&StringRepr> {
        value.as_string().map(|id| self.heap.string(id).repr())
    }

    /// A string value as Rust text (lone surrogates replaced).
    pub fn string_lossy(&self, value: Value) -> Option<String> {
        value.as_string().map(|id| self.heap.string_text(id))
    }

    /// The BigInt of the decimal text `decimal` (an optional `-`, then
    /// digits); `None` when it does not parse.
    pub fn new_bigint(&mut self, decimal: &str) -> Option<Result<Value, HeapError>> {
        let big = crate::vm::bigint::Big::parse(decimal)?;
        Some(
            self.heap
                .alloc_bigint(big.negative, &big.limbs)
                .map(Value::bigint),
        )
    }

    /// A BigInt value from sign and little-endian 64-bit magnitude limbs
    /// (trailing zero limbs and `-0` are normalized automatically).
    pub fn new_bigint_limbs(&mut self, negative: bool, limbs: &[u64]) -> Result<Value, HeapError> {
        self.heap.alloc_bigint(negative, limbs).map(Value::bigint)
    }

    /// Borrow a BigInt value's `(negative, limbs)` without radix conversion or
    /// allocation; `None` for any other value.
    pub fn bigint_parts(&self, value: Value) -> Option<(bool, &[u64])> {
        let record = self.heap.bigint(value.as_bigint()?);
        Some((record.negative, &record.limbs))
    }

    /// A BigInt value in decimal; `None` for any other value.
    pub fn bigint_decimal(&self, value: Value) -> Option<String> {
        value.as_bigint()?;
        Some(ops::big(self.heap, value).to_string_radix10())
    }

    /// A new symbol with `description` (`Symbol(description)`).
    pub fn new_symbol(&mut self, description: Option<&[u16]>) -> Result<Value, HeapError> {
        let description = match description {
            Some(units) => Some(self.heap.alloc_string_units(units)?),
            None => None,
        };
        self.heap
            .alloc_symbol(description, false)
            .map(Value::symbol)
    }

    /// A symbol's `[[Description]]`; `None` when it is undefined or `value`
    /// is not a symbol.
    pub fn symbol_description(&self, value: Value) -> Option<Vec<u16>> {
        let record = self.heap.symbol(value.as_symbol()?);
        (record.description != crate::heap::object::NONE).then(|| {
            self.heap
                .string(crate::value::StringId(record.description))
                .repr()
                .units()
                .collect()
        })
    }

    /// The well-known symbol `Symbol.<name>` (`"iterator"`, …).
    pub fn well_known_symbol(&self, name: &str) -> Option<Value> {
        self.realm
            .symbols
            .all()
            .into_iter()
            .find(|&(candidate, _)| candidate == name)
            .map(|(_, id)| Value::symbol(id))
    }

    pub fn well_known_symbol_key(&self, name: &str) -> Option<PropertyKey> {
        self.well_known_symbol(name)
            .and_then(|symbol| symbol.as_symbol())
            .map(WellKnown::key)
    }

    // ---- conversions ----

    /// `ToString(value)`.
    pub fn to_string(&mut self, value: Value) -> Result<Value, Throw> {
        ops::to_string(&mut self.cx(), value)
    }

    /// `ToNumber(value)`.
    pub fn to_number(&mut self, value: Value) -> Result<f64, Throw> {
        ops::to_number(&mut self.cx(), value)
    }

    /// `ToBoolean(value)`.
    pub fn to_boolean(&self, value: Value) -> bool {
        ops::to_boolean(self.heap, value)
    }

    /// `ToObject(value)`.
    pub fn to_object(&mut self, value: Value) -> Result<ObjectId, Throw> {
        crate::vm::object::to_object(&mut self.cx(), value)
    }

    /// `IsStrictlyEqual(x, y)`.
    pub fn strict_equals(&self, x: Value, y: Value) -> bool {
        ops::strict_eq(self.heap, x, y)
    }

    /// `IsLooselyEqual(x, y)`.
    pub fn loose_equals(&mut self, x: Value, y: Value) -> Result<bool, Throw> {
        ops::loose_eq(&mut self.cx(), x, y)
    }

    /// `SameValue(x, y)`.
    pub fn same_value(&mut self, x: Value, y: Value) -> bool {
        crate::vm::object::same_value(&self.cx(), x, y)
    }

    /// `SameValueZero(x, y)`.
    pub fn same_value_zero(&self, x: Value, y: Value) -> bool {
        ops::same_value_zero_heap(self.heap, x, y)
    }

    /// `typeof value`.
    pub fn type_of(&mut self, value: Value) -> String {
        let cx = self.cx();
        let text = ops::type_of(&cx, value);
        self.heap
            .string_text(text.as_string().expect("a typeof atom"))
    }

    /// The kind of a value without running JavaScript.
    pub fn kind_of(&self, value: Value) -> Kind {
        value.kind()
    }

    // ---- collection ----

    /// Runs a full collection. Only between entries: the embedder's handles
    /// and the fixed roots are the roots.
    pub fn run_gc(&mut self) {
        self.heap.collect();
    }

    /// Always-on allocation, GC, Perceus, and VM instruction telemetry (`E7`, `E9`).
    pub fn telemetry(&self) -> TelemetrySnapshot {
        self.heap.telemetry()
    }

    /// Resets cumulative allocation, saturation, GC delta, and instruction counters to zero.
    pub fn reset_telemetry(&mut self) {
        self.heap.reset_telemetry();
    }

    /// Cumulative bytecode instructions executed by the VM (`E9`).
    pub fn executed_instructions(&self) -> u64 {
        self.heap.vm.executed_instructions
    }

    /// Resets the cumulative executed bytecode instruction counter to zero and enables
    /// instruction counting (`E9`).
    pub fn reset_executed_instructions(&mut self) {
        self.heap.vm.executed_instructions = 0;
        self.heap.vm.count_instructions = true;
    }

    /// Enables or disables development bytecode instruction counting (`E9`).
    pub fn set_instruction_counting(&mut self, enabled: bool) {
        self.heap.set_instruction_counting(enabled);
    }
}

impl Runtime {
    /// Runs `f` with a lexical [`RootScope`] whose rooted values are
    /// automatically truncated from the root stack on return.
    #[inline]
    pub fn scope<'rt, R>(
        &'rt mut self,
        f: impl for<'s, 'id> FnOnce(&mut RootScope<'s, 'rt, 'id>) -> R,
    ) -> R {
        let mut cx = self.native_cx();
        cx.scope(f)
    }

    /// Holds `value` in a temporary [`crate::Handle`] for `f` and releases it
    /// before returning.
    #[inline]
    pub fn with_held<R>(
        &mut self,
        value: Value,
        f: impl FnOnce(&mut Self, crate::Handle) -> R,
    ) -> R {
        let handle = self.hold(value);
        let out = f(self, handle);
        self.release(handle);
        out
    }

    // ---- keys ----

    /// [`NativeCx::key`].
    pub fn key(&mut self, name: &str) -> Result<PropertyKey, HeapError> {
        self.native_cx().key(name)
    }

    /// [`NativeCx::key_latin1`].
    pub fn key_latin1(&mut self, bytes: &[u8]) -> Result<PropertyKey, HeapError> {
        self.native_cx().key_latin1(bytes)
    }

    /// [`NativeCx::key_from_units`].
    pub fn key_from_units(&mut self, units: &[u16]) -> Result<PropertyKey, HeapError> {
        self.native_cx().key_from_units(units)
    }

    /// The key of a symbol value; `None` for any other value.
    pub fn key_from_symbol(&self, symbol: Value) -> Option<PropertyKey> {
        symbol.as_symbol().map(PropertyKey::symbol)
    }

    /// [`NativeCx::to_property_key`].
    pub fn to_property_key(&mut self, value: Value) -> Result<PropertyKey, Throw> {
        self.native_cx().to_property_key(value)
    }

    pub fn key_name(&self, key: PropertyKey) -> KeyName {
        match key.kind() {
            KeyKind::Index(index) => KeyName::Index(index),
            KeyKind::String(id) => KeyName::String(self.heap.string(id).repr().units().collect()),
            KeyKind::Symbol(id) => KeyName::Symbol(Value::symbol(id)),
        }
    }

    // ---- objects ----

    /// [`NativeCx::get`].
    pub fn get(
        &mut self,
        object: ObjectId,
        key: PropertyKey,
        receiver: Value,
    ) -> Result<Value, Throw> {
        self.native_cx().get(object, key, receiver)
    }

    /// [`NativeCx::set`].
    pub fn set(
        &mut self,
        object: ObjectId,
        key: PropertyKey,
        value: Value,
        receiver: Value,
    ) -> Result<bool, Throw> {
        self.native_cx().set(object, key, value, receiver)
    }

    /// [`NativeCx::get_own_property`].
    pub fn get_own_property(
        &mut self,
        object: ObjectId,
        key: PropertyKey,
    ) -> Result<Option<PropertyDescriptor>, Throw> {
        self.native_cx().get_own_property(object, key)
    }

    /// [`NativeCx::define_own_property`].
    pub fn define_own_property(
        &mut self,
        object: ObjectId,
        key: PropertyKey,
        descriptor: &PropertyDescriptor,
    ) -> Result<bool, Throw> {
        self.native_cx()
            .define_own_property(object, key, descriptor)
    }

    /// [`NativeCx::delete_property`].
    pub fn delete_property(&mut self, object: ObjectId, key: PropertyKey) -> Result<bool, Throw> {
        self.native_cx().delete_property(object, key)
    }

    /// [`NativeCx::has_property`].
    pub fn has_property(&mut self, object: ObjectId, key: PropertyKey) -> Result<bool, Throw> {
        self.native_cx().has_property(object, key)
    }

    /// [`NativeCx::has_own_property`].
    pub fn has_own_property(&mut self, object: ObjectId, key: PropertyKey) -> Result<bool, Throw> {
        self.native_cx().has_own_property(object, key)
    }

    /// [`NativeCx::get_str`].
    pub fn get_str(&mut self, object: ObjectId, name: &str) -> Result<Value, Throw> {
        self.native_cx().get_str(object, name)
    }

    /// [`NativeCx::set_str`].
    pub fn set_str(&mut self, object: ObjectId, name: &str, value: Value) -> Result<bool, Throw> {
        self.native_cx().set_str(object, name, value)
    }

    /// [`NativeCx::define_own_str`].
    pub fn define_own_str(
        &mut self,
        object: ObjectId,
        name: &str,
        descriptor: &PropertyDescriptor,
    ) -> Result<bool, Throw> {
        self.native_cx().define_own_str(object, name, descriptor)
    }

    /// [`NativeCx::has_str`].
    pub fn has_str(&mut self, object: ObjectId, name: &str) -> Result<bool, Throw> {
        self.native_cx().has_str(object, name)
    }

    /// [`NativeCx::has_own_str`].
    pub fn has_own_str(&mut self, object: ObjectId, name: &str) -> Result<bool, Throw> {
        self.native_cx().has_own_str(object, name)
    }

    /// [`NativeCx::delete_str`].
    pub fn delete_str(&mut self, object: ObjectId, name: &str) -> Result<bool, Throw> {
        self.native_cx().delete_str(object, name)
    }

    /// [`NativeCx::own_property_keys`].
    pub fn own_property_keys(&mut self, object: ObjectId) -> Result<Vec<PropertyKey>, Throw> {
        self.native_cx().own_property_keys(object)
    }

    /// [`NativeCx::get_prototype_of`].
    pub fn get_prototype_of(&mut self, object: ObjectId) -> Result<Option<ObjectId>, Throw> {
        self.native_cx().get_prototype_of(object)
    }

    /// [`NativeCx::set_prototype_of`].
    pub fn set_prototype_of(
        &mut self,
        object: ObjectId,
        prototype: Option<ObjectId>,
    ) -> Result<bool, Throw> {
        self.native_cx().set_prototype_of(object, prototype)
    }

    /// [`NativeCx::prevent_extensions`].
    pub fn prevent_extensions(&mut self, object: ObjectId) -> Result<bool, Throw> {
        self.native_cx().prevent_extensions(object)
    }

    /// [`NativeCx::construct`].
    pub fn construct(
        &mut self,
        function: Value,
        args: &[Value],
        new_target: Value,
    ) -> Result<Value, Throw> {
        self.native_cx().construct(function, args, new_target)
    }

    /// `IsCallable(value)`.
    pub fn is_callable(&self, value: Value) -> bool {
        ops::is_callable(&self.heap, value)
    }

    /// `IsConstructor(value)`.
    pub fn is_constructor(&self, value: Value) -> bool {
        value
            .as_object()
            .is_some_and(|object| self.heap.header(object).has(flags::CONSTRUCTOR))
    }

    /// [`NativeCx::is_array`].
    pub fn is_array(&mut self, value: Value) -> Result<bool, Throw> {
        self.native_cx().is_array(value)
    }

    /// Whether `value` is an Error instance (has `[[ErrorData]]`).
    pub fn is_error(&self, value: Value) -> bool {
        value
            .as_object()
            .is_some_and(|object| self.heap.header(object).has(flags::ERROR))
    }

    /// [`NativeCx::is_promise`].
    pub fn is_promise(&mut self, value: Value) -> bool {
        self.native_cx().is_promise(value)
    }

    pub fn object_kind(&self, object: ObjectId) -> ObjectKind {
        self.heap.object_kind(object)
    }

    /// [`NativeCx::new_object_with_prototype`].
    pub fn new_object_with_prototype(
        &mut self,
        prototype: Option<ObjectId>,
    ) -> Result<ObjectId, HeapError> {
        self.native_cx().new_object_with_prototype(prototype)
    }

    /// [`NativeCx::new_host_function`].
    pub fn new_host_function(
        &mut self,
        name: &str,
        length: u32,
        constructor: bool,
        data: &[Value],
        body: Rc<HostFn>,
    ) -> Result<ObjectId, HeapError> {
        self.native_cx()
            .new_host_function(name, length, constructor, data, body)
    }

    /// [`NativeCx::new_host_function_non_retaining`].
    pub fn new_host_function_non_retaining(
        &mut self,
        name: &str,
        length: u32,
        data: &[Value],
        body: Rc<HostFn>,
    ) -> Result<ObjectId, HeapError> {
        self.native_cx()
            .new_host_function_non_retaining(name, length, data, body)
    }

    /// [`NativeCx::new_array_from`].
    pub fn new_array_from(&mut self, values: &[Value]) -> Result<ObjectId, Throw> {
        self.native_cx().new_array_from(values)
    }

    /// [`NativeCx::new_error`].
    pub fn new_error(&mut self, kind: ErrorKind, message: &str) -> Result<Value, HeapError> {
        self.native_cx().new_error(kind, message)
    }

    /// [`NativeCx::new_located_error`].
    pub fn new_located_error(
        &mut self,
        kind: ErrorKind,
        message: &str,
        file: &str,
        line: u32,
        column: u32,
    ) -> Result<Value, HeapError> {
        self.native_cx()
            .new_located_error(kind, message, file, line, column)
    }

    /// [`NativeCx::new_promise`].
    pub fn new_promise(&mut self) -> Result<ObjectId, Throw> {
        self.native_cx().new_promise()
    }

    // ---- buffers ----

    /// [`NativeCx::new_array_buffer`].
    pub fn new_array_buffer(&mut self, len: usize) -> Result<ObjectId, Throw> {
        self.native_cx().new_array_buffer(len)
    }

    /// [`NativeCx::new_static_array_buffer`].
    pub fn new_static_array_buffer(&mut self, bytes: &'static [u8]) -> Result<ObjectId, Throw> {
        self.native_cx().new_static_array_buffer(bytes)
    }

    /// [`NativeCx::array_buffer_len`].
    pub fn array_buffer_len(&self, object: ObjectId) -> Option<usize> {
        match self.heap.internal_tag(object) {
            InternalTag::ArrayBuffer | InternalTag::SharedArrayBuffer => {
                let buf = crate::vm::typed::buffer(&self.heap, object);
                (!buf.detached).then(|| buf.len())
            }
            _ => None,
        }
    }

    /// [`NativeCx::array_buffer_bytes`].
    pub fn array_buffer_bytes(&self, object: ObjectId) -> Option<&[u8]> {
        match self.heap.internal_tag(object) {
            InternalTag::ArrayBuffer | InternalTag::SharedArrayBuffer => {
                let buf = crate::vm::typed::buffer(&self.heap, object);
                (!buf.detached)
                    .then_some(buf)
                    .and_then(crate::heap::buffer::Buffer::owned_slice)
            }
            _ => None,
        }
    }

    /// [`NativeCx::data_view_view`].
    pub fn data_view_view(&self, object: ObjectId) -> Option<(ObjectId, usize, Option<usize>)> {
        if self.heap.internal_tag(object) != InternalTag::DataView {
            return None;
        }
        let (view, buffer) = crate::vm::typed::view(&self.heap, object);
        let store = crate::vm::typed::buffer(&self.heap, buffer);
        let len = view.current_length(store.len(), store.detached, 1);
        Some((buffer, view.byte_offset(), len))
    }

    /// [`NativeCx::typed_array_view`].
    pub fn typed_array_view(
        &self,
        object: ObjectId,
    ) -> Option<(
        crate::heap::buffer::ElementKind,
        ObjectId,
        usize,
        Option<usize>,
    )> {
        if self.heap.internal_tag(object) != InternalTag::TypedArray {
            return None;
        }
        let (view, buffer) = crate::vm::typed::view(&self.heap, object);
        Some((
            view.kind,
            buffer,
            view.byte_offset(),
            crate::vm::typed::length(&self.heap, object),
        ))
    }

    /// [`NativeCx::detach_array_buffer`].
    pub fn detach_array_buffer(&mut self, value: Value) -> Result<(), Throw> {
        self.native_cx().detach_array_buffer(value)
    }

    // ---- primitives ----

    /// [`NativeCx::new_string`].
    pub fn new_string(&mut self, text: &str) -> Result<Value, HeapError> {
        self.native_cx().new_string(text)
    }

    /// [`NativeCx::new_string_units`].
    pub fn new_string_units(&mut self, units: &[u16]) -> Result<Value, HeapError> {
        self.native_cx().new_string_units(units)
    }

    /// [`NativeCx::new_string_repr`].
    pub fn new_string_repr(&mut self, repr: StringRepr) -> Result<Value, HeapError> {
        self.native_cx().new_string_repr(repr)
    }

    /// A string value's code units, flattened; `None` for any other value.
    pub fn string_repr(&self, value: Value) -> Option<&StringRepr> {
        value.as_string().map(|id| self.heap.string(id).repr())
    }

    /// A string value as Rust text (lone surrogates replaced).
    pub fn string_lossy(&self, value: Value) -> Option<String> {
        value.as_string().map(|id| self.heap.string_text(id))
    }

    /// [`NativeCx::new_bigint`].
    pub fn new_bigint(&mut self, decimal: &str) -> Option<Result<Value, HeapError>> {
        self.native_cx().new_bigint(decimal)
    }

    /// [`NativeCx::new_bigint_limbs`].
    pub fn new_bigint_limbs(&mut self, negative: bool, limbs: &[u64]) -> Result<Value, HeapError> {
        self.native_cx().new_bigint_limbs(negative, limbs)
    }

    /// [`NativeCx::bigint_parts`].
    pub fn bigint_parts(&self, value: Value) -> Option<(bool, &[u64])> {
        let record = self.heap.bigint(value.as_bigint()?);
        Some((record.negative, &record.limbs))
    }

    /// A BigInt value in decimal; `None` for any other value.
    pub fn bigint_decimal(&self, value: Value) -> Option<String> {
        value.as_bigint()?;
        Some(ops::big(&self.heap, value).to_string_radix10())
    }

    /// [`NativeCx::new_symbol`].
    pub fn new_symbol(&mut self, description: Option<&[u16]>) -> Result<Value, HeapError> {
        self.native_cx().new_symbol(description)
    }

    /// A symbol's `[[Description]]`; `None` when it is undefined or `value`
    /// is not a symbol.
    pub fn symbol_description(&self, value: Value) -> Option<Vec<u16>> {
        let record = self.heap.symbol(value.as_symbol()?);
        (record.description != crate::heap::object::NONE).then(|| {
            self.heap
                .string(crate::value::StringId(record.description))
                .repr()
                .units()
                .collect()
        })
    }

    /// The well-known symbol `Symbol.<name>` (`"iterator"`, …).
    pub fn well_known_symbol(&self, name: &str) -> Option<Value> {
        self.realm
            .symbols
            .all()
            .into_iter()
            .find(|&(candidate, _)| candidate == name)
            .map(|(_, id)| Value::symbol(id))
    }

    pub fn well_known_symbol_key(&self, name: &str) -> Option<PropertyKey> {
        self.well_known_symbol(name)
            .and_then(|symbol| symbol.as_symbol())
            .map(WellKnown::key)
    }

    // ---- conversions ----

    /// [`NativeCx::to_string`].
    pub fn to_string(&mut self, value: Value) -> Result<Value, Throw> {
        self.native_cx().to_string(value)
    }

    /// [`NativeCx::to_number`].
    pub fn to_number(&mut self, value: Value) -> Result<f64, Throw> {
        self.native_cx().to_number(value)
    }

    /// `ToBoolean(value)`.
    pub fn to_boolean(&self, value: Value) -> bool {
        ops::to_boolean(&self.heap, value)
    }

    /// [`NativeCx::to_object`].
    pub fn to_object(&mut self, value: Value) -> Result<ObjectId, Throw> {
        self.native_cx().to_object(value)
    }

    /// `IsStrictlyEqual(x, y)`.
    pub fn strict_equals(&self, x: Value, y: Value) -> bool {
        ops::strict_eq(&self.heap, x, y)
    }

    /// [`NativeCx::loose_equals`].
    pub fn loose_equals(&mut self, x: Value, y: Value) -> Result<bool, Throw> {
        self.native_cx().loose_equals(x, y)
    }

    /// [`NativeCx::same_value`].
    pub fn same_value(&mut self, x: Value, y: Value) -> bool {
        self.native_cx().same_value(x, y)
    }

    /// `SameValueZero(x, y)`.
    pub fn same_value_zero(&self, x: Value, y: Value) -> bool {
        ops::same_value_zero_heap(&self.heap, x, y)
    }

    /// [`NativeCx::type_of`].
    pub fn type_of(&mut self, value: Value) -> String {
        self.native_cx().type_of(value)
    }

    /// The kind of a value without running JavaScript.
    pub fn kind_of(&self, value: Value) -> Kind {
        value.kind()
    }

    // ---- collection ----

    /// [`NativeCx::run_gc`].
    pub fn run_gc(&mut self) {
        self.native_cx().run_gc()
    }
}

/// A value, object id, or property key rooted in a lexical [`RootScope`].
///
/// Because the heap is non-moving, `Rooted` is `Copy` within its `'id` scope
/// and adds zero runtime indirection while preventing unrooted escapes past the
/// scope boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Rooted<'id, T = Value> {
    value: T,
    _id: core::marker::PhantomData<fn(&'id ()) -> &'id ()>,
}

impl<T: Copy> Rooted<'_, T> {
    #[inline]
    pub const fn get(self) -> T {
        self.value
    }
}

impl<'id> Rooted<'id, ObjectId> {
    #[inline]
    pub const fn as_value(self) -> Rooted<'id, Value> {
        Rooted {
            value: Value::object(self.value),
            _id: core::marker::PhantomData,
        }
    }
}

impl<T> core::ops::Deref for Rooted<'_, T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &T {
        &self.value
    }
}

impl From<Rooted<'_, Value>> for Value {
    #[inline]
    fn from(rooted: Rooted<'_, Value>) -> Value {
        rooted.value
    }
}

impl From<Rooted<'_, ObjectId>> for ObjectId {
    #[inline]
    fn from(rooted: Rooted<'_, ObjectId>) -> ObjectId {
        rooted.value
    }
}

impl From<Rooted<'_, ObjectId>> for Value {
    #[inline]
    fn from(rooted: Rooted<'_, ObjectId>) -> Value {
        Value::object(rooted.value)
    }
}

impl From<Rooted<'_, PropertyKey>> for PropertyKey {
    #[inline]
    fn from(rooted: Rooted<'_, PropertyKey>) -> PropertyKey {
        rooted.value
    }
}

/// Lexical root-stack guard created by [`NativeCx::scope`] or
/// [`Runtime::scope`]. Every value rooted through it stays live across GC
/// safepoints until the scope returns or unwinds.
pub struct RootScope<'cx, 'a, 'id> {
    cx: &'cx mut NativeCx<'a>,
    mark: crate::RootMark,
    _id: core::marker::PhantomData<fn(&'id ()) -> &'id ()>,
}

impl Drop for RootScope<'_, '_, '_> {
    #[inline]
    fn drop(&mut self) {
        self.cx.heap.roots().truncate(self.mark);
    }
}

impl<'a, 'id> RootScope<'_, 'a, 'id> {
    /// Underlying [`NativeCx`] for operations that do not allocate or need a
    /// new root.
    #[inline]
    pub fn cx(&mut self) -> &mut NativeCx<'a> {
        self.cx
    }

    #[inline]
    fn wrap<T>(&self, value: T) -> Rooted<'id, T> {
        Rooted {
            value,
            _id: core::marker::PhantomData,
        }
    }

    /// Pushes `value` onto this scope's root stack segment.
    #[inline]
    pub fn root(&mut self, value: Value) -> Rooted<'id, Value> {
        if value.is_heap() {
            self.cx.heap.saturate_value_rc(value);
            self.cx.heap.roots().push(value);
        }
        self.wrap(value)
    }

    /// Pushes `object` onto this scope's root stack segment.
    #[inline]
    pub fn root_object(&mut self, object: ObjectId) -> Rooted<'id, ObjectId> {
        let val = self.cx.heap.value_of_object(object);
        self.cx.heap.saturate_value_rc(val);
        self.cx.heap.roots().push(val);
        self.wrap(object)
    }

    /// Pushes `key`'s backing atom or symbol (if any) onto this scope's root
    /// stack segment.
    #[inline]
    pub fn root_key(&mut self, key: PropertyKey) -> Rooted<'id, PropertyKey> {
        if let Some(val) = key.heap_value() {
            self.cx.heap.saturate_value_rc(val);
            self.cx.heap.roots().push(val);
        }
        self.wrap(key)
    }

    /// Promotes `value` to an explicit [`crate::Handle`] that outlives this
    /// lexical scope.
    #[inline]
    pub fn hold(&mut self, value: Value) -> crate::Handle {
        self.cx.hold(value)
    }

    #[inline]
    pub fn global_object(&self) -> ObjectId {
        self.cx.global_object()
    }

    pub fn new_object(&mut self) -> Result<Rooted<'id, ObjectId>, HeapError> {
        let obj = self.cx.new_object()?;
        Ok(self.root_object(obj))
    }

    pub fn new_string(&mut self, text: &str) -> Result<Rooted<'id, Value>, HeapError> {
        let s = self.cx.new_string(text)?;
        Ok(self.root(s))
    }

    pub fn new_bigint_limbs(
        &mut self,
        negative: bool,
        limbs: &[u64],
    ) -> Result<Rooted<'id, Value>, HeapError> {
        let b = self.cx.new_bigint_limbs(negative, limbs)?;
        Ok(self.root(b))
    }

    pub fn new_array_from(&mut self, values: &[Value]) -> Result<Rooted<'id, ObjectId>, Throw> {
        let arr = self.cx.new_array_from(values)?;
        Ok(self.root_object(arr))
    }

    pub fn new_array_buffer(&mut self, len: usize) -> Result<Rooted<'id, ObjectId>, Throw> {
        let buf = self.cx.new_array_buffer(len)?;
        Ok(self.root_object(buf))
    }

    pub fn new_static_array_buffer(
        &mut self,
        bytes: &'static [u8],
    ) -> Result<Rooted<'id, ObjectId>, Throw> {
        let buf = self.cx.new_static_array_buffer(bytes)?;
        Ok(self.root_object(buf))
    }

    pub fn key(&mut self, name: &str) -> Result<Rooted<'id, PropertyKey>, HeapError> {
        let k = self.cx.key(name)?;
        Ok(self.root_key(k))
    }

    pub fn call(
        &mut self,
        function: Value,
        this: Value,
        args: &[Value],
    ) -> Result<Rooted<'id, Value>, Throw> {
        let res = self.cx.call(function, this, args)?;
        Ok(self.root(res))
    }

    pub fn get(
        &mut self,
        object: ObjectId,
        key: PropertyKey,
        receiver: Value,
    ) -> Result<Rooted<'id, Value>, Throw> {
        let res = self.cx.get(object, key, receiver)?;
        Ok(self.root(res))
    }

    pub fn get_str(&mut self, object: ObjectId, name: &str) -> Result<Rooted<'id, Value>, Throw> {
        let res = self.cx.get_str(object, name)?;
        Ok(self.root(res))
    }

    pub fn set_str(&mut self, object: ObjectId, name: &str, value: Value) -> Result<bool, Throw> {
        self.cx.set_str(object, name, value)
    }

    pub fn define_own_str(
        &mut self,
        object: ObjectId,
        name: &str,
        descriptor: &PropertyDescriptor,
    ) -> Result<bool, Throw> {
        self.cx.define_own_str(object, name, descriptor)
    }

    pub fn has_str(&mut self, object: ObjectId, name: &str) -> Result<bool, Throw> {
        self.cx.has_str(object, name)
    }

    pub fn has_own_str(&mut self, object: ObjectId, name: &str) -> Result<bool, Throw> {
        self.cx.has_own_str(object, name)
    }

    pub fn delete_str(&mut self, object: ObjectId, name: &str) -> Result<bool, Throw> {
        self.cx.delete_str(object, name)
    }

    pub fn set_linear_state(&mut self, value: Value) {
        self.cx.set_linear_state(value);
    }

    pub fn set_linear_state_cloned(&mut self, value: Value) -> Result<(), HeapError> {
        self.cx.set_linear_state_cloned(value)
    }

    pub fn set_linear_state_unique(&mut self, value: Value) -> Result<(), HeapError> {
        self.cx.set_linear_state_unique(value)
    }

    pub fn step_linear(&mut self, step: Value, rest_args: &[Value]) -> Result<(), Throw> {
        self.cx.step_linear(step, rest_args)
    }

    pub fn step_linear_atomic(&mut self, step: Value, rest_args: &[Value]) -> Result<(), Throw> {
        self.cx.step_linear_atomic(step, rest_args)
    }

    pub fn linear_state(&self) -> Value {
        self.cx.linear_state()
    }

    pub fn take_linear_state(&mut self) -> Value {
        self.cx.take_linear_state()
    }

    pub fn clear_linear_state(&mut self) {
        self.cx.clear_linear_state();
    }

    pub fn has_linear_state(&self) -> bool {
        self.cx.has_linear_state()
    }

    pub fn call_linear(
        &mut self,
        function: Value,
        this: Value,
        state_arg0: Value,
        rest_args: &[Value],
    ) -> Result<Value, Throw> {
        self.cx.call_linear(function, this, state_arg0, rest_args)
    }

    pub fn call_borrow(
        &mut self,
        function: Value,
        this: Value,
        borrowed_arg0: Value,
    ) -> Result<Value, Throw> {
        self.cx.call_borrow(function, this, borrowed_arg0)
    }

    pub fn call_borrow_with(
        &mut self,
        function: Value,
        this: Value,
        borrowed_arg0: Value,
        rest_args: &[Value],
    ) -> Result<Value, Throw> {
        self.cx
            .call_borrow_with(function, this, borrowed_arg0, rest_args)
    }
}
