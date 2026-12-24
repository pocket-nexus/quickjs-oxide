//! Register-based High-level Intermediate Representation (HIR) operations,
//! operands, terminators, exception/iterator regions, and semantic effects.
//!
//! Computed results are single-assignment virtual registers ([`VReg`]);
//! writable bindings keep explicit identities (`local`, `arg`, `capture`,
//! `global`, `private`, [`IterVar`], [`RetVar`]). Every instruction is `Copy`
//! and compact (`<= 24` bytes), storing variable-arity operand lists in a flat
//! function-owned pool and rare multi-word payloads in cold tables.

use crate::engine::compiler::model::scope::ScopeId;
use crate::engine::compiler::names::NameId;
use crate::source::SourceOffset;

/// Single-assignment virtual register naming one computed result.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(in crate::engine::compiler) struct VReg(pub(in crate::engine::compiler) u32);

impl VReg {
    pub(in crate::engine::compiler) const NONE: Self = Self(u32::MAX);

    #[inline]
    pub(in crate::engine::compiler) const fn is_some(self) -> bool {
        self.0 != u32::MAX
    }

    #[inline]
    pub(in crate::engine::compiler) const fn index(self) -> usize {
        self.0 as usize
    }
}

/// Slice of operands in `HirFunction::arg_pool`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::engine::compiler) struct VRegRange {
    pub(in crate::engine::compiler) start: u32,
    pub(in crate::engine::compiler) len: u32,
}

impl VRegRange {
    pub(in crate::engine::compiler) const EMPTY: Self = Self { start: 0, len: 0 };

    #[inline]
    pub(in crate::engine::compiler) const fn is_empty(self) -> bool {
        self.len == 0
    }
}

/// Basic block identity inside one [`super::HirFunction`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(in crate::engine::compiler) struct BlockId(pub(in crate::engine::compiler) u32);

impl BlockId {
    pub(in crate::engine::compiler) const ENTRY: Self = Self(0);
    pub(in crate::engine::compiler) const NONE: Self = Self(u32::MAX);

    #[inline]
    pub(in crate::engine::compiler) const fn index(self) -> usize {
        self.0 as usize
    }
}

/// Active exception or iterator-close region identity inside one function.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(in crate::engine::compiler) struct RegionId(pub(in crate::engine::compiler) u32);

impl RegionId {
    pub(in crate::engine::compiler) const NONE: Self = Self(u32::MAX);

    #[inline]
    pub(in crate::engine::compiler) const fn is_none(self) -> bool {
        self.0 == u32::MAX
    }

    #[inline]
    pub(in crate::engine::compiler) const fn index(self) -> usize {
        self.0 as usize
    }
}

/// Three-slot internal local holding an iterator record (iterator, `next`, done).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(in crate::engine::compiler) struct IterVar(pub(in crate::engine::compiler) u16);

/// Single-slot internal local holding a `finally` subroutine return PC.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(in crate::engine::compiler) struct RetVar(pub(in crate::engine::compiler) u16);

/// Index into `HirColdOps::spans`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(in crate::engine::compiler) struct SpanId(pub(in crate::engine::compiler) u32);

/// Semantic side-effect classification shared by HIR passes, on-demand SSA,
/// the bytecode backend, and future JIT/AOT tiers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::engine::compiler) struct Effects(u8);

#[allow(dead_code)]
impl Effects {
    pub(in crate::engine::compiler) const NONE: Self = Self(0);
    /// May throw a JavaScript exception (observes the active `RegionId`).
    pub(in crate::engine::compiler) const THROW: Self = Self(1 << 0);
    /// Reads mutable heap or binding state.
    pub(in crate::engine::compiler) const READ: Self = Self(1 << 1);
    /// Writes mutable heap or binding state.
    pub(in crate::engine::compiler) const WRITE: Self = Self(1 << 2);
    /// May allocate on the GC heap (GC safepoint).
    pub(in crate::engine::compiler) const ALLOC: Self = Self(1 << 3);
    /// May invoke arbitrary user/host JS (calls, getters, coercions, proxies).
    pub(in crate::engine::compiler) const CALL: Self = Self(1 << 4);
    /// May suspend the activation (`yield`, `yield*`, `await`).
    pub(in crate::engine::compiler) const SUSPEND: Self = Self(1 << 5);

    pub(in crate::engine::compiler) const ANY: Self = Self(0b01_1111);
    pub(in crate::engine::compiler) const ANY_SUSPEND: Self = Self(0b11_1111);

    #[inline]
    pub(in crate::engine::compiler) const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    #[inline]
    pub(in crate::engine::compiler) const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    #[inline]
    pub(in crate::engine::compiler) const fn is_pure(self) -> bool {
        self.0 == 0
    }

    #[inline]
    pub(in crate::engine::compiler) const fn may_throw(self) -> bool {
        self.contains(Self::THROW)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[allow(dead_code)]
pub(in crate::engine::compiler) enum UnaryOp {
    Neg,
    Plus,
    ToNumeric,
    Inc,
    Dec,
    BitNot,
    Not,
    TypeOf,
    ToPropKey,
    IsUndefinedOrNull,
    ToObject,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(in crate::engine::compiler) enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Pow,
    Shl,
    Sar,
    Shr,
    BitAnd,
    BitOr,
    BitXor,
    InstanceOf,
    In,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(in crate::engine::compiler) enum CmpOp {
    Lt,
    Lte,
    Gt,
    Gte,
    Eq,
    Neq,
    StrictEq,
    StrictNeq,
}

#[allow(dead_code)]
impl CmpOp {
    /// Exchange operands: `k < x` becomes `x > k`.
    #[inline]
    pub(in crate::engine::compiler) const fn mirrored(self) -> Self {
        match self {
            Self::Lt => Self::Gt,
            Self::Lte => Self::Gte,
            Self::Gt => Self::Lt,
            Self::Gte => Self::Lte,
            symmetric => symmetric,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(in crate::engine::compiler) enum DefineMethodKind {
    Method,
    Getter,
    Setter,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(in crate::engine::compiler) enum PrivateSource {
    Local(u16),
    Capture(u16),
}

/// Resolution-time identifier access mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::engine::compiler) enum IdentAccess {
    Get,
    GetOrUndefined,
    Delete,
    Initialize,
    InitializeDerivedThis,
    Put,
    AnnexBPut,
    /// Evaluate a binding reference before an assignment RHS (`GlobalRef` for
    /// globals; elided for statically resolved locals/args/captures).
    PrepareRef,
    /// Write through a previously prepared reference (`PutRef` for globals;
    /// ordinary local/arg/capture write otherwise).
    PutPreparedRef,
}

/// Resolution-time private-field access mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::engine::compiler) enum PrivateAccess {
    Get,
    Put,
    Define,
    In,
}

/// One Register HIR operation. Compact (`<= 16` bytes) and `Copy`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub(in crate::engine::compiler) enum HirOp {
    Nop,

    // ---- constants & implicit frame values ----
    ConstInt(i32),
    /// Index into `HirFunction::constants`.
    Const(u32),
    Undefined,
    Null,
    True,
    False,
    This,
    NewTarget,
    ActiveFunction,
    HomeObject,
    Arguments {
        mapped: bool,
    },
    Rest(u16),
    NewRegExp(u32),
    MakeClosure(u32),
    NewObject(u32),
    NewArray(VRegRange),

    // ---- operators ----
    Unary {
        op: UnaryOp,
        src: VReg,
    },
    Binary {
        op: BinaryOp,
        lhs: VReg,
        rhs: VReg,
    },
    Compare {
        op: CmpOp,
        lhs: VReg,
        rhs: VReg,
    },
    ToPropertyKeyOf {
        obj: VReg,
        raw: VReg,
    },

    // ---- writable bindings (resolved) ----
    GetLocal {
        local: u16,
        check: bool,
    },
    PutLocal {
        local: u16,
        val: VReg,
        check: bool,
    },
    InitLocal {
        local: u16,
        val: VReg,
    },
    InitDerivedLocal {
        local: u16,
        val: VReg,
    },
    ClearLocal(u16),
    CloseLocal(u16),
    GetArg(u16),
    PutArg {
        arg: u16,
        val: VReg,
    },
    GetCapture {
        slot: u16,
        check: bool,
    },
    PutCapture {
        slot: u16,
        val: VReg,
        check: bool,
    },
    InitCapture {
        slot: u16,
        val: VReg,
    },
    InitDerivedCapture {
        slot: u16,
        val: VReg,
    },
    GetGlobal {
        slot: u16,
        or_undef: bool,
    },
    PutGlobal {
        slot: u16,
        val: VReg,
        define: bool,
    },
    DeleteGlobal(u16),
    GlobalRef(u16),
    GetRef {
        env: VReg,
        name: u32,
        or_undef: bool,
    },
    PutRef {
        env: VReg,
        name: u32,
        val: VReg,
    },
    /// Constant assignment error as an instruction (may be replaced by a
    /// terminator or kept in-block when resolved from an identifier write).
    ThrowConstAssign(u32),
    ThrowRedeclaration(u32),
    /// Move `val` into `dst` (used only when an unresolved op folds to an
    /// identity value, e.g., `PrepareRef` on a local or constant folding).
    Copy(VReg),

    // ---- properties & literals ----
    GetField {
        obj: VReg,
        name: u32,
    },
    PutField {
        obj: VReg,
        name: u32,
        val: VReg,
    },
    DefineField {
        obj: VReg,
        name: u32,
        val: VReg,
    },
    DeleteField {
        obj: VReg,
        name: u32,
    },
    GetElem {
        obj: VReg,
        key: VReg,
    },
    PutElem {
        obj: VReg,
        key: VReg,
        val: VReg,
    },
    DefineElem {
        obj: VReg,
        key: VReg,
        val: VReg,
    },
    DeleteElem {
        obj: VReg,
        key: VReg,
    },
    SetProto {
        obj: VReg,
        proto: VReg,
    },
    CopyData {
        dst: VReg,
        src: VReg,
    },
    CopyDataExcluded {
        dst: VReg,
        src: VReg,
        excluded: VReg,
    },
    /// Index into `HirColdOps::method_defs`.
    DefineMethod(u32),
    /// Index into `HirColdOps::method_defs_computed`.
    DefineMethodComputed(u32),
    SetName {
        func: VReg,
        name: u32,
    },
    SetNameComputed {
        func: VReg,
        key: VReg,
    },

    // ---- calls & spread ----
    Call {
        callee: VReg,
        args: VRegRange,
    },
    /// `args[0]` is callee, `args[1..]` are arguments.
    CallMethod {
        recv: VReg,
        args: VRegRange,
    },
    /// `args[0]` is `new.target`, `args[1..]` are arguments.
    Construct {
        callee: VReg,
        args: VRegRange,
    },
    CallSpread {
        callee: VReg,
        recv: VReg,
        args_arr: VReg,
    },
    ConstructSpread {
        callee: VReg,
        new_target: VReg,
        args_arr: VReg,
    },
    /// Direct-eval syntactic call site (runs as indirect eval per TARGET-DIRECT-EVAL-001,
    /// marked for backtrace fidelity).
    EvalCall {
        callee: VReg,
        args: VRegRange,
    },
    EvalCallSpread {
        callee: VReg,
        args_arr: VReg,
    },
    /// Untagged or tagged template call preserving the full u32 count for
    /// QuickJS stack-limit compatibility before lowering.
    /// When `method == true`, `args` is `[recv, callee, ...actuals]`.
    /// When `method == false`, `args` is `[callee, ...actuals]`.
    TemplateCall {
        args: VRegRange,
        method: bool,
    },
    /// Appends `src` elements to `arr` starting at `idx`, producing the new
    /// index in `dst`.
    AppendSpread {
        arr: VReg,
        idx: VReg,
        src: VReg,
    },
    ImportCall {
        spec: VReg,
        opts: VReg,
    },

    // ---- iteration ----
    ForInStart(VReg),
    IterStart {
        iter: IterVar,
        iterable: VReg,
        generic: bool,
    },
    IterStartAsync {
        iter: IterVar,
        iterable: VReg,
    },
    /// Writes value into `dst` and done flag into `done_dst`.
    IterNext {
        iter: IterVar,
        done_dst: VReg,
    },
    /// Writes raw promise into `dst`.
    IterNextRaw {
        iter: IterVar,
    },
    /// Reads settled result, writing value into `dst` and done flag into `done_dst`.
    IterResult {
        iter: IterVar,
        settled: VReg,
        done_dst: VReg,
    },
    IterClose(IterVar),
    /// Reads slot 0 (the iterator object) of `iter` into `dst`.
    IterObject(IterVar),
    IterCallNext {
        iter: IterVar,
        arg: VReg,
    },
    IterCallReturn {
        iter: IterVar,
        arg: VReg,
        missing_dst: VReg,
    },
    IterCallReturnNoArg {
        iter: IterVar,
        arg: VReg,
        missing_dst: VReg,
    },
    IterCallThrow {
        iter: IterVar,
        arg: VReg,
        missing_dst: VReg,
    },
    IterCheckObject(VReg),

    // ---- suspension ----
    InitialYield,
    /// Yields `val`; resumption writes sent value into `dst` and kind into `kind_dst`.
    Yield {
        val: VReg,
        kind_dst: VReg,
    },
    /// `yield*` suspension; resumption writes value into `dst` and kind into `kind_dst`.
    YieldStar {
        val: VReg,
        kind_dst: VReg,
    },
    /// Awaits `val`; resumption writes fulfilled value into `dst`.
    Await(VReg),

    // ---- classes, super & private names ----
    CheckCtor,
    InitDerived,
    /// Index into `HirColdOps::class_defs`. Writes ctor into `dst`, proto into `proto_dst`.
    MakeClass(u32),
    InstallFields {
        ctor: VReg,
        proto: VReg,
        init: VReg,
    },
    InitFields {
        recv: VReg,
        ctor: VReg,
    },
    RunStaticInit {
        ctor: VReg,
        init: VReg,
    },
    CallStaticBlock(VReg),
    GetSuper(VReg),
    GetSuperValue {
        recv: VReg,
        base: VReg,
        key: VReg,
    },
    /// Index into `HirColdOps::super_puts`.
    PutSuperValue(u32),
    InitPrivateName(u16),
    InitPrivateMethod {
        local: u16,
        home: VReg,
        method: VReg,
    },
    GetPrivate {
        obj: VReg,
        source: PrivateSource,
    },
    PutPrivate {
        obj: VReg,
        val: VReg,
        source: PrivateSource,
    },
    DefinePrivate {
        obj: VReg,
        val: VReg,
        source: PrivateSource,
    },
    PrivateIn {
        obj: VReg,
        source: PrivateSource,
    },
    ThrowDeleteSuper,

    // ---- parser/resolution markers (expanded before backend lowering) ----
    EnterScope(ScopeId),
    PrepareCatchScope(ScopeId),
    LeaveScope(ScopeId),
    ParameterInitializationEnd,
    ImportMeta {
        scope: ScopeId,
        span: SpanId,
    },
    /// Index into `HirColdOps::unresolved_idents`.
    UnresolvedIdent(u32),
    /// Index into `HirColdOps::unresolved_privates`.
    UnresolvedPrivate(u32),
}

impl HirOp {
    /// Semantic side effects of this operation.
    pub(in crate::engine::compiler) const fn effects(self) -> Effects {
        use Effects as E;
        match self {
            Self::Nop
            | Self::ConstInt(_)
            | Self::Const(_)
            | Self::Undefined
            | Self::Null
            | Self::True
            | Self::False
            | Self::This
            | Self::NewTarget
            | Self::ActiveFunction
            | Self::HomeObject
            | Self::Copy(_)
            | Self::ParameterInitializationEnd => E::NONE,

            Self::Unary { op, .. } => match op {
                UnaryOp::Not | UnaryOp::TypeOf | UnaryOp::IsUndefinedOrNull => E::NONE,
                UnaryOp::ToObject => E::THROW.union(E::ALLOC),
                _ => E::ANY,
            },
            Self::Binary { .. } => E::ANY,
            Self::Compare { op, .. } => match op {
                CmpOp::StrictEq | CmpOp::StrictNeq => E::NONE,
                _ => E::ANY,
            },
            Self::ToPropertyKeyOf { .. } => E::ANY,

            Self::GetLocal { check, .. } => {
                if check {
                    E::READ.union(E::THROW)
                } else {
                    E::READ
                }
            }
            Self::PutLocal { check, .. } => {
                if check {
                    E::READ.union(E::WRITE).union(E::THROW)
                } else {
                    E::WRITE
                }
            }
            Self::InitLocal { .. } | Self::ClearLocal(_) => E::WRITE,
            Self::InitDerivedLocal { .. } => E::READ.union(E::WRITE).union(E::THROW),
            Self::CloseLocal(_) => E::READ.union(E::WRITE).union(E::ALLOC),
            Self::GetArg(_) => E::READ,
            Self::PutArg { .. } => E::WRITE,
            Self::GetCapture { check, .. } => {
                if check {
                    E::READ.union(E::THROW)
                } else {
                    E::READ
                }
            }
            Self::PutCapture { check, .. } => {
                if check {
                    E::READ.union(E::WRITE).union(E::THROW)
                } else {
                    E::WRITE
                }
            }
            Self::InitCapture { .. } => E::WRITE,
            Self::InitDerivedCapture { .. } => E::READ.union(E::WRITE).union(E::THROW),

            Self::Arguments { .. }
            | Self::Rest(_)
            | Self::NewRegExp(_)
            | Self::MakeClosure(_)
            | Self::NewObject(_)
            | Self::NewArray(_)
            | Self::InitPrivateName(_) => E::ALLOC.union(E::THROW),

            Self::InitialYield | Self::Yield { .. } | Self::YieldStar { .. } | Self::Await(_) => {
                E::ANY_SUSPEND
            }

            Self::ThrowConstAssign(_) | Self::ThrowRedeclaration(_) | Self::ThrowDeleteSuper => {
                E::THROW
            }

            Self::SetName { .. }
            | Self::SetNameComputed { .. }
            | Self::SetProto { .. }
            | Self::InitPrivateMethod { .. } => E::WRITE.union(E::ALLOC).union(E::THROW),

            Self::CheckCtor => E::READ.union(E::THROW),

            // All dynamic property, global, call, class, iteration, and unresolved ops
            // conservatively include CALL/READ/WRITE/ALLOC/THROW.
            _ => E::ANY,
        }
    }

    /// Second output `VReg` defined by this instruction, if any.
    #[inline]
    pub(in crate::engine::compiler) fn extra_dst(&self, cold: &HirColdOps) -> Option<VReg> {
        match *self {
            Self::IterNext { done_dst, .. } | Self::IterResult { done_dst, .. } => Some(done_dst),
            Self::IterCallReturn { missing_dst, .. }
            | Self::IterCallReturnNoArg { missing_dst, .. }
            | Self::IterCallThrow { missing_dst, .. } => Some(missing_dst),
            Self::Yield { kind_dst, .. } | Self::YieldStar { kind_dst, .. } => Some(kind_dst),
            Self::MakeClass(idx) => Some(cold.class_defs[idx as usize].proto_dst),
            _ => None,
        }
    }

    /// Visit every `VReg` read by this instruction.
    pub(in crate::engine::compiler) fn for_each_use(
        &self,
        arg_pool: &[VReg],
        cold: &HirColdOps,
        mut f: impl FnMut(VReg),
    ) {
        match *self {
            Self::Nop
            | Self::ConstInt(_)
            | Self::Const(_)
            | Self::Undefined
            | Self::Null
            | Self::True
            | Self::False
            | Self::This
            | Self::NewTarget
            | Self::ActiveFunction
            | Self::HomeObject
            | Self::Arguments { .. }
            | Self::Rest(_)
            | Self::NewRegExp(_)
            | Self::MakeClosure(_)
            | Self::NewObject(_)
            | Self::GetLocal { .. }
            | Self::ClearLocal(_)
            | Self::CloseLocal(_)
            | Self::GetArg(_)
            | Self::GetCapture { .. }
            | Self::GetGlobal { .. }
            | Self::DeleteGlobal(_)
            | Self::GlobalRef(_)
            | Self::ThrowConstAssign(_)
            | Self::ThrowRedeclaration(_)
            | Self::ThrowDeleteSuper
            | Self::IterNext { .. }
            | Self::IterNextRaw { .. }
            | Self::IterClose(_)
            | Self::IterObject(_)
            | Self::InitialYield
            | Self::CheckCtor
            | Self::InitDerived
            | Self::InitPrivateName(_)
            | Self::EnterScope(_)
            | Self::PrepareCatchScope(_)
            | Self::LeaveScope(_)
            | Self::ParameterInitializationEnd
            | Self::ImportMeta { .. } => {}

            Self::NewArray(r) | Self::TemplateCall { args: r, .. } => {
                for &v in &arg_pool[r.start as usize..(r.start + r.len) as usize] {
                    f(v);
                }
            }
            Self::Unary { src, .. }
            | Self::PutLocal { val: src, .. }
            | Self::InitLocal { val: src, .. }
            | Self::InitDerivedLocal { val: src, .. }
            | Self::PutArg { val: src, .. }
            | Self::PutCapture { val: src, .. }
            | Self::InitCapture { val: src, .. }
            | Self::InitDerivedCapture { val: src, .. }
            | Self::PutGlobal { val: src, .. }
            | Self::GetRef { env: src, .. }
            | Self::Copy(src)
            | Self::GetField { obj: src, .. }
            | Self::DeleteField { obj: src, .. }
            | Self::SetName { func: src, .. }
            | Self::ForInStart(src)
            | Self::IterStart { iterable: src, .. }
            | Self::IterStartAsync { iterable: src, .. }
            | Self::IterResult { settled: src, .. }
            | Self::IterCallNext { arg: src, .. }
            | Self::IterCallReturn { arg: src, .. }
            | Self::IterCallReturnNoArg { arg: src, .. }
            | Self::IterCallThrow { arg: src, .. }
            | Self::IterCheckObject(src)
            | Self::Yield { val: src, .. }
            | Self::YieldStar { val: src, .. }
            | Self::Await(src)
            | Self::CallStaticBlock(src)
            | Self::GetSuper(src)
            | Self::GetPrivate { obj: src, .. }
            | Self::PrivateIn { obj: src, .. } => f(src),

            Self::Binary { lhs: a, rhs: b, .. }
            | Self::Compare { lhs: a, rhs: b, .. }
            | Self::ToPropertyKeyOf { obj: a, raw: b }
            | Self::PutRef { env: a, val: b, .. }
            | Self::PutField { obj: a, val: b, .. }
            | Self::DefineField { obj: a, val: b, .. }
            | Self::GetElem { obj: a, key: b }
            | Self::DeleteElem { obj: a, key: b }
            | Self::SetProto { obj: a, proto: b }
            | Self::CopyData { dst: a, src: b }
            | Self::SetNameComputed { func: a, key: b }
            | Self::EvalCallSpread {
                callee: a,
                args_arr: b,
            }
            | Self::ImportCall { spec: a, opts: b }
            | Self::InitFields { recv: a, ctor: b }
            | Self::RunStaticInit { ctor: a, init: b }
            | Self::InitPrivateMethod {
                home: a, method: b, ..
            }
            | Self::PutPrivate { obj: a, val: b, .. }
            | Self::DefinePrivate { obj: a, val: b, .. } => {
                f(a);
                f(b);
            }

            Self::PutElem {
                obj: a,
                key: b,
                val: c,
            }
            | Self::DefineElem {
                obj: a,
                key: b,
                val: c,
            }
            | Self::CopyDataExcluded {
                dst: a,
                src: b,
                excluded: c,
            }
            | Self::CallSpread {
                callee: a,
                recv: b,
                args_arr: c,
            }
            | Self::ConstructSpread {
                callee: a,
                new_target: b,
                args_arr: c,
            }
            | Self::AppendSpread {
                arr: a,
                idx: b,
                src: c,
            }
            | Self::InstallFields {
                ctor: a,
                proto: b,
                init: c,
            }
            | Self::GetSuperValue {
                recv: a,
                base: b,
                key: c,
            } => {
                f(a);
                f(b);
                f(c);
            }

            Self::Call { callee, args }
            | Self::EvalCall { callee, args }
            | Self::Construct { callee, args } => {
                f(callee);
                for &v in &arg_pool[args.start as usize..(args.start + args.len) as usize] {
                    f(v);
                }
            }
            Self::CallMethod { recv, args } => {
                f(recv);
                for &v in &arg_pool[args.start as usize..(args.start + args.len) as usize] {
                    f(v);
                }
            }

            Self::DefineMethod(idx) => {
                let d = &cold.method_defs[idx as usize];
                f(d.obj);
                f(d.func);
            }
            Self::DefineMethodComputed(idx) => {
                let d = &cold.method_defs_computed[idx as usize];
                f(d.obj);
                f(d.key);
                f(d.func);
            }
            Self::MakeClass(idx) => {
                let d = &cold.class_defs[idx as usize];
                f(d.parent);
                f(d.closure);
            }
            Self::PutSuperValue(idx) => {
                let d = &cold.super_puts[idx as usize];
                f(d.recv);
                f(d.base);
                f(d.key);
                f(d.val);
            }
            Self::UnresolvedIdent(idx) => {
                let d = &cold.unresolved_idents[idx as usize];
                if d.env.is_some() {
                    f(d.env);
                }
                if d.val.is_some() {
                    f(d.val);
                }
            }
            Self::UnresolvedPrivate(idx) => {
                let d = &cold.unresolved_privates[idx as usize];
                f(d.obj);
                if d.val.is_some() {
                    f(d.val);
                }
            }
        }
    }
}

/// One instruction inside a [`super::HirBlock`].
#[derive(Clone, Copy, Debug)]
pub(in crate::engine::compiler) struct HirInsn {
    pub(in crate::engine::compiler) dst: VReg,
    /// Source byte offset; `u32::MAX` inherits the previous marker.
    pub(in crate::engine::compiler) site: u32,
    pub(in crate::engine::compiler) op: HirOp,
}

impl HirInsn {
    pub(in crate::engine::compiler) const NO_SITE: u32 = u32::MAX;

    #[inline]
    pub(in crate::engine::compiler) const fn new(
        dst: VReg,
        site: Option<SourceOffset>,
        op: HirOp,
    ) -> Self {
        Self {
            dst,
            site: match site {
                Some(offset) => offset.get(),
                None => Self::NO_SITE,
            },
            op,
        }
    }

    #[inline]
    pub(in crate::engine::compiler) fn source_offset(&self) -> Option<SourceOffset> {
        if self.site == Self::NO_SITE {
            None
        } else {
            SourceOffset::try_from_usize(self.site as usize).ok()
        }
    }
}

/// Control-flow terminator of a [`super::HirBlock`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub(in crate::engine::compiler) enum HirTerminator {
    Goto {
        target: BlockId,
        args: VRegRange,
    },
    Branch {
        cond: VReg,
        then_block: BlockId,
        then_args: VRegRange,
        else_block: BlockId,
        else_args: VRegRange,
    },
    /// Branch taken on `null` or `undefined` (optional chaining / nullish coalescing).
    BranchNullish {
        val: VReg,
        nullish_block: BlockId,
        nullish_args: VRegRange,
        non_nullish_block: BlockId,
        non_nullish_args: VRegRange,
    },
    /// `for-in` step: jumps to `body_block` passing the next key as its
    /// single block parameter, or falls to `done_block` when exhausted.
    ForInNext {
        iter: VReg,
        body_block: BlockId,
        done_block: BlockId,
    },
    /// Calls `finally` block `target`, recording `ret_block` in `ret_var`.
    Gosub {
        target: BlockId,
        ret_var: RetVar,
        ret_block: BlockId,
    },
    /// Returns from a `finally` block to the PC saved in `ret_var`.
    Ret {
        ret_var: RetVar,
    },
    Return(VReg),
    ReturnDerived {
        val: VReg,
        this_local: u16,
    },
    Throw(VReg),
    ThrowConstAssign(u32),
    ThrowRedeclaration(u32),
    ThrowDeleteSuper,
    ThrowIteratorMissingThrow,
    Unreachable,
}

impl HirTerminator {
    /// Visit every `VReg` read by this terminator (condition/return/throw and edge args).
    pub(in crate::engine::compiler) fn for_each_use(
        &self,
        arg_pool: &[VReg],
        mut f: impl FnMut(VReg),
    ) {
        match *self {
            Self::Goto { args, .. } => {
                for &v in &arg_pool[args.start as usize..(args.start + args.len) as usize] {
                    f(v);
                }
            }
            Self::Branch {
                cond,
                then_args,
                else_args,
                ..
            } => {
                f(cond);
                for &v in
                    &arg_pool[then_args.start as usize..(then_args.start + then_args.len) as usize]
                {
                    f(v);
                }
                for &v in
                    &arg_pool[else_args.start as usize..(else_args.start + else_args.len) as usize]
                {
                    f(v);
                }
            }
            Self::BranchNullish {
                val,
                nullish_args,
                non_nullish_args,
                ..
            } => {
                f(val);
                for &v in &arg_pool
                    [nullish_args.start as usize..(nullish_args.start + nullish_args.len) as usize]
                {
                    f(v);
                }
                for &v in &arg_pool[non_nullish_args.start as usize
                    ..(non_nullish_args.start + non_nullish_args.len) as usize]
                {
                    f(v);
                }
            }
            Self::ForInNext { iter, .. } => f(iter),
            Self::Return(v) | Self::ReturnDerived { val: v, .. } | Self::Throw(v) => f(v),
            Self::Gosub { .. }
            | Self::Ret { .. }
            | Self::ThrowConstAssign(_)
            | Self::ThrowRedeclaration(_)
            | Self::ThrowDeleteSuper
            | Self::ThrowIteratorMissingThrow
            | Self::Unreachable => {}
        }
    }

    /// Visit every successor block mutably (normal control-flow edges).
    pub(in crate::engine::compiler) fn for_each_succ_mut(
        &mut self,
        mut f: impl FnMut(&mut BlockId),
    ) {
        match self {
            Self::Goto { target, .. } => f(target),
            Self::Branch {
                then_block,
                else_block,
                ..
            } => {
                f(then_block);
                f(else_block);
            }
            Self::BranchNullish {
                nullish_block,
                non_nullish_block,
                ..
            } => {
                f(nullish_block);
                f(non_nullish_block);
            }
            Self::ForInNext {
                body_block,
                done_block,
                ..
            } => {
                f(body_block);
                f(done_block);
            }
            Self::Gosub {
                target, ret_block, ..
            } => {
                f(target);
                f(ret_block);
            }
            Self::Ret { .. }
            | Self::Return(_)
            | Self::ReturnDerived { .. }
            | Self::Throw(_)
            | Self::ThrowConstAssign(_)
            | Self::ThrowRedeclaration(_)
            | Self::ThrowDeleteSuper
            | Self::ThrowIteratorMissingThrow
            | Self::Unreachable => {}
        }
    }

    /// Visit every successor block (normal control-flow edges).
    pub(in crate::engine::compiler) fn for_each_succ(&self, mut f: impl FnMut(BlockId)) {
        match *self {
            Self::Goto { target, .. } => f(target),
            Self::Branch {
                then_block,
                else_block,
                ..
            } => {
                f(then_block);
                f(else_block);
            }
            Self::BranchNullish {
                nullish_block,
                non_nullish_block,
                ..
            } => {
                f(nullish_block);
                f(non_nullish_block);
            }
            Self::ForInNext {
                body_block,
                done_block,
                ..
            } => {
                f(body_block);
                f(done_block);
            }
            Self::Gosub {
                target, ret_block, ..
            } => {
                f(target);
                f(ret_block);
            }
            Self::Ret { .. }
            | Self::Return(_)
            | Self::ReturnDerived { .. }
            | Self::Throw(_)
            | Self::ThrowConstAssign(_)
            | Self::ThrowRedeclaration(_)
            | Self::ThrowDeleteSuper
            | Self::ThrowIteratorMissingThrow
            | Self::Unreachable => {}
        }
    }
}

/// Active exception or iterator-close region.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::engine::compiler) enum HirRegionKind {
    /// Exception handler block receiving the thrown value as `params[0]`.
    Catch { handler: BlockId },
    /// Active iterator record closed with `IterCloseThrow` on abrupt throw.
    Iterator { iter: IterVar },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::engine::compiler) struct HirRegion {
    pub(in crate::engine::compiler) parent: RegionId,
    pub(in crate::engine::compiler) kind: HirRegionKind,
    pub(in crate::engine::compiler) opened_site: u32,
}

// ---- Cold side-tables (kept off the hot HirInsn stream) ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::engine::compiler) struct MethodDefOp {
    pub(in crate::engine::compiler) obj: VReg,
    pub(in crate::engine::compiler) key: u32,
    pub(in crate::engine::compiler) func: VReg,
    pub(in crate::engine::compiler) kind: DefineMethodKind,
    pub(in crate::engine::compiler) enumerable: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::engine::compiler) struct MethodDefComputedOp {
    pub(in crate::engine::compiler) obj: VReg,
    pub(in crate::engine::compiler) key: VReg,
    pub(in crate::engine::compiler) func: VReg,
    pub(in crate::engine::compiler) kind: DefineMethodKind,
    pub(in crate::engine::compiler) enumerable: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::engine::compiler) struct ClassDefOp {
    pub(in crate::engine::compiler) parent: VReg,
    pub(in crate::engine::compiler) closure: VReg,
    pub(in crate::engine::compiler) proto_dst: VReg,
    pub(in crate::engine::compiler) name: u32,
    pub(in crate::engine::compiler) has_heritage: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::engine::compiler) struct SuperPutOp {
    pub(in crate::engine::compiler) recv: VReg,
    pub(in crate::engine::compiler) base: VReg,
    pub(in crate::engine::compiler) key: VReg,
    pub(in crate::engine::compiler) val: VReg,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::engine::compiler) struct UnresolvedIdentOp {
    pub(in crate::engine::compiler) name: NameId,
    pub(in crate::engine::compiler) span: SpanId,
    pub(in crate::engine::compiler) scope: ScopeId,
    pub(in crate::engine::compiler) access: IdentAccess,
    pub(in crate::engine::compiler) val: VReg,
    pub(in crate::engine::compiler) env: VReg,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::engine::compiler) struct UnresolvedPrivateOp {
    pub(in crate::engine::compiler) name: NameId,
    pub(in crate::engine::compiler) span: SpanId,
    pub(in crate::engine::compiler) scope: ScopeId,
    pub(in crate::engine::compiler) access: PrivateAccess,
    pub(in crate::engine::compiler) obj: VReg,
    pub(in crate::engine::compiler) val: VReg,
}

#[derive(Debug, Default)]
pub(in crate::engine::compiler) struct HirColdOps {
    pub(in crate::engine::compiler) spans: Vec<crate::engine::compiler::lexer::Span>,
    pub(in crate::engine::compiler) method_defs: Vec<MethodDefOp>,
    pub(in crate::engine::compiler) method_defs_computed: Vec<MethodDefComputedOp>,
    pub(in crate::engine::compiler) class_defs: Vec<ClassDefOp>,
    pub(in crate::engine::compiler) super_puts: Vec<SuperPutOp>,
    pub(in crate::engine::compiler) unresolved_idents: Vec<UnresolvedIdentOp>,
    pub(in crate::engine::compiler) unresolved_privates: Vec<UnresolvedPrivateOp>,
}

impl HirColdOps {
    pub(in crate::engine::compiler) fn add_span(
        &mut self,
        span: crate::engine::compiler::lexer::Span,
    ) -> Result<SpanId, crate::engine::api::error::Error> {
        if self.spans.last() == Some(&span) {
            return Ok(SpanId((self.spans.len() - 1) as u32));
        }
        let id = u32::try_from(self.spans.len()).map_err(|_| {
            crate::engine::api::error::Error::new(
                crate::engine::api::error::ErrorKind::JsInternal,
                "too many compiler operands",
            )
        })?;
        self.spans.push(span);
        Ok(SpanId(id))
    }

    #[inline]
    pub(in crate::engine::compiler) fn span(
        &self,
        id: SpanId,
    ) -> crate::engine::compiler::lexer::Span {
        self.spans[id.0 as usize]
    }

    /// Release parse/resolution-only tables once identifier resolution finishes.
    pub(in crate::engine::compiler) fn release_resolution_tables(&mut self) {
        self.spans = Vec::new();
        self.unresolved_idents = Vec::new();
        self.unresolved_privates = Vec::new();
    }
}

#[cfg(test)]
mod tests {
    use super::{HirInsn, HirOp};

    #[test]
    fn hir_instruction_stays_compact_and_copy() {
        assert!(
            size_of::<HirOp>() <= 16,
            "HirOp size was {}",
            size_of::<HirOp>()
        );
        assert!(
            size_of::<HirInsn>() <= 24,
            "HirInsn size was {}",
            size_of::<HirInsn>()
        );
    }
}
