//! Compact Pass-1 -> Pass-2 name-resolution reuse table.
//!
//! During Pass 1 (`resolve_outline_tree`), each function's resolved ordinary
//! identifier decisions are deduplicated by explicit `(ScopeId, NameId)` into a
//! flat compact table (Oxc-style flat reference records + V8-style bit-packed
//! target metadata). Pass 2 (`resolve_single_function_hir`) validates the
//! function's scope/closure fingerprint and materializes `HirOp`s directly using
//! Pass 2's own `VReg`s and `IdentAccess`, falling back to full
//! `resolve_identifier` on any special, parameter-initializer, private, or
//! ambiguous case. The table is taken from the function skeleton before Pass-2
//! resolution and dropped immediately on completion or error.

use std::hash::{Hash, Hasher};

use oxide_core::FxHasher;

use crate::engine::compiler::hir::{
    ClosureSource, FunctionKind, HirFunction, HirOp, IdentAccess, VReg,
};
use crate::engine::compiler::model::bindings::BindingKind;
use crate::engine::compiler::model::scope::{IrScope, ScopeId, ScopeKind};
use crate::engine::compiler::names::NameId;

const EMPTY_SCOPE: ScopeId = ScopeId(u32::MAX);
const NO_IMPORT_META: u16 = u16::MAX;
/// Functions with at most this many unique `(ScopeId, NameId)` pairs store a
/// packed linear slice (`U * 12` bytes, zero empty slots); larger functions use
/// a power-of-2 open-addressed flat hash table (`cap * 12` bytes).
const LINEAR_THRESHOLD: usize = 12;
const INITIAL_HASH_CAP: usize = 32;
/// Retain scratch hash buffer across functions up to this cap so one giant
/// function does not inflate subsequent small-function resets.
const MAX_RETAINED_SCRATCH_CAP: usize = 512;

const SCOPE_COUNT_MASK: u32 = (1 << 29) - 1;
const FLAG_ACTIVE: u32 = 1 << 29;
const FLAG_HAS_DIRECT_EVAL_CHAIN: u32 = 1 << 30;
const FLAG_IS_HASH_TABLE: u32 = 1 << 31;

/// Explicit source kind encoded inside [`ResolvedIdentTarget`].
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TargetSource {
    Arg = 0,
    Local = 1,
    Capture = 2,
    ModuleLocal = 3,
    GlobalDecl = 4,
    Global = 5,
    PseudoLocal = 6,
    PseudoCapture = 7,
}

impl TargetSource {
    #[inline]
    const fn from_bits(bits: u8) -> Self {
        match bits {
            0 => Self::Arg,
            1 => Self::Local,
            2 => Self::Capture,
            3 => Self::ModuleLocal,
            4 => Self::GlobalDecl,
            5 => Self::Global,
            6 => Self::PseudoLocal,
            _ => Self::PseudoCapture,
        }
    }
}

/// Compact binding mutability / TDZ / function-name kind encoded inside
/// [`ResolvedIdentTarget`].
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CompactBindingKind {
    Normal = 0,
    LexicalMut = 1,
    LexicalConst = 2,
    FunctionNameSloppy = 3,
    FunctionNameStrict = 4,
}

impl CompactBindingKind {
    #[inline]
    pub(super) const fn from_binding_kind(kind: BindingKind) -> Option<Self> {
        match kind {
            BindingKind::Normal => Some(Self::Normal),
            BindingKind::Lexical { is_const: false } => Some(Self::LexicalMut),
            BindingKind::Lexical { is_const: true } => Some(Self::LexicalConst),
            BindingKind::FunctionName { is_const: false } => Some(Self::FunctionNameSloppy),
            BindingKind::FunctionName { is_const: true } => Some(Self::FunctionNameStrict),
            BindingKind::PrivateField { .. }
            | BindingKind::PrivateMethod { .. }
            | BindingKind::PrivateGetter { .. }
            | BindingKind::PrivateSetter { .. }
            | BindingKind::PrivateGetterSetter { .. } => None,
        }
    }

    #[inline]
    const fn from_bits(bits: u8) -> Self {
        match bits {
            0 => Self::Normal,
            1 => Self::LexicalMut,
            2 => Self::LexicalConst,
            3 => Self::FunctionNameSloppy,
            _ => Self::FunctionNameStrict,
        }
    }
}

/// 4-byte bit-packed resolution target:
/// - bits `0..16`: `u16` slot / local / argument index
/// - bits `16..19`: [`TargetSource`] (3 bits)
/// - bits `20..23`: [`CompactBindingKind`] (3 bits)
/// - bit  `24`: auxiliary flag (`is_lexical` for `GlobalDecl`, `init_allowed`
///   for `ModuleLocal`, `is_derived_this` for `Pseudo*`)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ResolvedIdentTarget(u32);

impl ResolvedIdentTarget {
    #[inline]
    const fn pack(source: TargetSource, kind: CompactBindingKind, flag: bool, index: u16) -> Self {
        let bits = (index as u32)
            | ((source as u32) << 16)
            | ((kind as u32) << 20)
            | ((flag as u32) << 24);
        Self(bits)
    }

    #[inline]
    pub(super) const fn arg(arg: u16) -> Self {
        Self::pack(TargetSource::Arg, CompactBindingKind::Normal, false, arg)
    }

    #[inline]
    pub(super) const fn local(local: u16, kind: CompactBindingKind) -> Self {
        Self::pack(TargetSource::Local, kind, false, local)
    }

    #[inline]
    pub(super) const fn capture(slot: u16, kind: CompactBindingKind) -> Self {
        Self::pack(TargetSource::Capture, kind, false, slot)
    }

    #[inline]
    pub(super) const fn module_local(
        slot: u16,
        kind: CompactBindingKind,
        init_allowed: bool,
    ) -> Self {
        Self::pack(TargetSource::ModuleLocal, kind, init_allowed, slot)
    }

    #[inline]
    pub(super) const fn global_decl(slot: u16, is_lexical: bool) -> Self {
        Self::pack(
            TargetSource::GlobalDecl,
            CompactBindingKind::Normal,
            is_lexical,
            slot,
        )
    }

    #[inline]
    pub(super) const fn global(slot: u16) -> Self {
        Self::pack(
            TargetSource::Global,
            CompactBindingKind::Normal,
            false,
            slot,
        )
    }

    #[inline]
    pub(super) const fn pseudo_local(local: u16, is_derived_this: bool) -> Self {
        Self::pack(
            TargetSource::PseudoLocal,
            CompactBindingKind::Normal,
            is_derived_this,
            local,
        )
    }

    #[inline]
    pub(super) const fn pseudo_capture(slot: u16, is_derived_this: bool) -> Self {
        Self::pack(
            TargetSource::PseudoCapture,
            CompactBindingKind::Normal,
            is_derived_this,
            slot,
        )
    }

    #[inline]
    pub(super) const fn index(self) -> u16 {
        self.0 as u16
    }

    #[inline]
    pub(super) const fn source(self) -> TargetSource {
        TargetSource::from_bits(((self.0 >> 16) & 0x7) as u8)
    }

    #[inline]
    pub(super) const fn kind(self) -> CompactBindingKind {
        CompactBindingKind::from_bits(((self.0 >> 20) & 0x7) as u8)
    }

    #[inline]
    pub(super) const fn flag(self) -> bool {
        ((self.0 >> 24) & 1) != 0
    }
}

/// One 12-byte flat resolution record keyed by explicit `(ScopeId, NameId)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::engine::compiler) struct ResolvedIdentEntry {
    scope: ScopeId,
    name: NameId,
    target: ResolvedIdentTarget,
}

/// Compact per-function Pass-1 resolution cache stored on a skeleton
/// [`HirFunction`] and consumed/dropped by Pass-2 `resolve_single_function_hir`.
///
/// Packs `scope_count` (29 bits) + flags (3 bits) into one `u32` alongside
/// `closure_count: u16`, `import_meta_slot: u16`, and
/// `entries: Box<[ResolvedIdentEntry]>` (`2 * size_of::<usize>()` bytes) so the
/// entire struct is `2 * size_of::<usize>() + 8` bytes in non-test builds
/// (`24 B` on 64-bit, `16 B` on 32-bit targets such as `wasm32-unknown-unknown`)
/// with zero padding and at most one heap allocation (zero allocation when
/// empty), retaining no `VReg`s or `SummaryRef`s.
#[derive(Debug)]
pub(in crate::engine::compiler) struct ResolvedRefCache {
    entries: Box<[ResolvedIdentEntry]>,
    scope_and_flags: u32,
    closure_count: u16,
    import_meta_slot: u16,
    #[cfg(test)]
    live_guard: stats::CacheLiveGuard,
}

const RESOLVED_REF_CACHE_METADATA_BYTES: usize =
    size_of::<u32>() + size_of::<u16>() + size_of::<u16>();
const EXPECTED_NON_TEST_CACHE_SIZE: usize =
    size_of::<Box<[ResolvedIdentEntry]>>() + RESOLVED_REF_CACHE_METADATA_BYTES;

#[cfg(not(test))]
const _: () = {
    assert!(size_of::<Box<[ResolvedIdentEntry]>>() == 2 * size_of::<usize>());
    assert!(RESOLVED_REF_CACHE_METADATA_BYTES == 8);
    assert!(size_of::<ResolvedRefCache>() == EXPECTED_NON_TEST_CACHE_SIZE);
    #[cfg(target_pointer_width = "64")]
    assert!(size_of::<ResolvedRefCache>() == 24);
    #[cfg(target_pointer_width = "32")]
    assert!(size_of::<ResolvedRefCache>() == 16);
};

impl Default for ResolvedRefCache {
    #[inline]
    fn default() -> Self {
        Self::empty()
    }
}

impl ResolvedRefCache {
    #[inline]
    pub(super) fn empty() -> Self {
        Self {
            entries: Box::default(),
            scope_and_flags: 0,
            closure_count: 0,
            import_meta_slot: NO_IMPORT_META,
            #[cfg(test)]
            live_guard: stats::CacheLiveGuard::default(),
        }
    }

    #[inline]
    pub(in crate::engine::compiler) fn clear(&mut self) {
        self.entries = Box::default();
        self.scope_and_flags = 0;
        self.closure_count = 0;
        self.import_meta_slot = NO_IMPORT_META;
        #[cfg(test)]
        {
            self.live_guard = stats::CacheLiveGuard::default();
        }
    }

    #[inline]
    pub(super) fn is_active(&self) -> bool {
        (self.scope_and_flags & FLAG_ACTIVE) != 0
    }

    #[inline]
    pub(in crate::engine::compiler) fn has_direct_eval_chain(&self) -> bool {
        (self.scope_and_flags & FLAG_HAS_DIRECT_EVAL_CHAIN) != 0
    }

    #[inline]
    pub(super) fn is_hash_table(&self) -> bool {
        (self.scope_and_flags & FLAG_IS_HASH_TABLE) != 0
    }

    #[inline]
    fn scope_count(&self) -> usize {
        (self.scope_and_flags & SCOPE_COUNT_MASK) as usize
    }

    /// Structural guard verifying Pass-2 materialized HIR matches the Pass-1
    /// skeleton's scope and closure table dimensions before trusting cached
    /// targets.
    #[inline]
    pub(super) fn matches_function(&self, function: &HirFunction) -> bool {
        self.is_active()
            && function.scopes.len() == self.scope_count()
            && function.closure_variables.len() == usize::from(self.closure_count)
    }

    /// Heap bytes owned by this cache's flat entry slice.
    #[cfg(test)]
    #[inline]
    pub(super) fn heap_bytes(&self) -> usize {
        self.entries.len() * size_of::<ResolvedIdentEntry>()
    }

    #[inline(always)]
    pub(super) fn lookup_ident(&self, scope: ScopeId, name: NameId) -> Option<ResolvedIdentTarget> {
        let entries = &self.entries;
        if entries.is_empty() {
            return None;
        }
        if !self.is_hash_table() {
            for entry in entries.iter() {
                if entry.scope == scope && entry.name == name {
                    return Some(entry.target);
                }
            }
            return None;
        }
        let mask = entries.len() - 1;
        let mut idx = hash_scope_name(scope, name) & mask;
        loop {
            let entry = entries[idx];
            if entry.scope == EMPTY_SCOPE {
                return None;
            }
            if entry.scope == scope && entry.name == name {
                return Some(entry.target);
            }
            idx = (idx + 1) & mask;
        }
    }

    #[inline]
    pub(super) fn resolve_import_meta_checked(
        &self,
        kind: FunctionKind,
        closure_variables: &[crate::engine::compiler::hir::ClosureVariable],
    ) -> Option<HirOp> {
        if self.import_meta_slot == NO_IMPORT_META {
            return None;
        }
        let slot = self.import_meta_slot;
        let desc = closure_variables.get(usize::from(slot))?;
        let valid_source = if matches!(kind, FunctionKind::Module) {
            desc.source == ClosureSource::ModuleImportMeta
        } else {
            matches!(desc.source, ClosureSource::ParentClosure(_))
        };
        if !valid_source || !desc.is_lexical || !desc.is_const {
            return None;
        }
        Some(HirOp::GetCapture { slot, check: true })
    }
}

/// Reusable per-tree scratch builder used during Pass 1 (`resolve_outline_tree`)
/// to deduplicate `(ScopeId, NameId)` lookups within a function and freeze a
/// compact [`ResolvedRefCache`] without per-function hash-map churn.
pub(super) struct ReuseBuilder {
    linear: Vec<ResolvedIdentEntry>,
    hash_slots: Vec<ResolvedIdentEntry>,
    hash_len: usize,
    hash_count: usize,
    dummy_name: Option<NameId>,
    import_meta_slot: u16,
}

impl ReuseBuilder {
    pub(super) fn new() -> Self {
        Self {
            linear: Vec::with_capacity(LINEAR_THRESHOLD),
            hash_slots: Vec::new(),
            hash_len: 0,
            hash_count: 0,
            dummy_name: None,
            import_meta_slot: NO_IMPORT_META,
        }
    }

    pub(super) fn reset(&mut self) {
        self.linear.clear();
        self.hash_len = 0;
        self.hash_count = 0;
        self.import_meta_slot = NO_IMPORT_META;
        if self.hash_slots.capacity() > MAX_RETAINED_SCRATCH_CAP {
            self.hash_slots = Vec::new();
        }
    }

    #[inline]
    pub(super) fn import_meta_slot(&self) -> Option<u16> {
        (self.import_meta_slot != NO_IMPORT_META).then_some(self.import_meta_slot)
    }

    #[inline]
    pub(super) fn set_import_meta_slot(&mut self, slot: u16) {
        self.import_meta_slot = slot;
    }

    #[inline]
    pub(super) fn lookup(&self, scope: ScopeId, name: NameId) -> Option<ResolvedIdentTarget> {
        if self.hash_len == 0 {
            for entry in &self.linear {
                if entry.scope == scope && entry.name == name {
                    return Some(entry.target);
                }
            }
            return None;
        }
        let mask = self.hash_len - 1;
        let mut idx = hash_scope_name(scope, name) & mask;
        loop {
            let entry = self.hash_slots[idx];
            if entry.scope == EMPTY_SCOPE {
                return None;
            }
            if entry.scope == scope && entry.name == name {
                return Some(entry.target);
            }
            idx = (idx + 1) & mask;
        }
    }

    pub(super) fn insert(&mut self, scope: ScopeId, name: NameId, target: ResolvedIdentTarget) {
        if scope == EMPTY_SCOPE {
            return;
        }
        if self.dummy_name.is_none() {
            self.dummy_name = Some(name);
        }
        if self.hash_len == 0 {
            for entry in &mut self.linear {
                if entry.scope == scope && entry.name == name {
                    entry.target = target;
                    return;
                }
            }
            if self.linear.len() < LINEAR_THRESHOLD {
                self.linear.push(ResolvedIdentEntry {
                    scope,
                    name,
                    target,
                });
                return;
            }
            self.promote_to_hash(INITIAL_HASH_CAP);
        }
        if (self.hash_count + 1) * 3 >= self.hash_len * 2 {
            self.grow_hash();
        }
        self.insert_into_hash(ResolvedIdentEntry {
            scope,
            name,
            target,
        });
    }

    fn empty_entry(&self) -> ResolvedIdentEntry {
        ResolvedIdentEntry {
            scope: EMPTY_SCOPE,
            name: self.dummy_name.expect("dummy_name seeded before hashing"),
            target: ResolvedIdentTarget(0),
        }
    }

    fn promote_to_hash(&mut self, cap: usize) {
        let empty = self.empty_entry();
        if self.hash_slots.len() < cap {
            self.hash_slots.resize(cap, empty);
        }
        self.hash_slots[..cap].fill(empty);
        self.hash_len = cap;
        self.hash_count = 0;
        let linear = std::mem::take(&mut self.linear);
        for entry in linear {
            self.insert_into_hash(entry);
        }
    }

    fn grow_hash(&mut self) {
        let old_len = self.hash_len;
        let new_len = old_len.saturating_mul(2);
        let empty = self.empty_entry();
        let mut next = vec![empty; new_len];
        let mask = new_len - 1;
        for &entry in &self.hash_slots[..old_len] {
            if entry.scope == EMPTY_SCOPE {
                continue;
            }
            let mut idx = hash_scope_name(entry.scope, entry.name) & mask;
            while next[idx].scope != EMPTY_SCOPE {
                idx = (idx + 1) & mask;
            }
            next[idx] = entry;
        }
        self.hash_slots = next;
        self.hash_len = new_len;
    }

    #[inline]
    fn insert_into_hash(&mut self, item: ResolvedIdentEntry) {
        let mask = self.hash_len - 1;
        let mut idx = hash_scope_name(item.scope, item.name) & mask;
        loop {
            let slot = &mut self.hash_slots[idx];
            if slot.scope == EMPTY_SCOPE {
                *slot = item;
                self.hash_count += 1;
                return;
            }
            if slot.scope == item.scope && slot.name == item.name {
                slot.target = item.target;
                return;
            }
            idx = (idx + 1) & mask;
        }
    }

    pub(super) fn finish(
        &mut self,
        scope_count: usize,
        closure_count: usize,
        has_direct_eval_chain: bool,
    ) -> ResolvedRefCache {
        let Ok(scope_count) = u32::try_from(scope_count) else {
            return ResolvedRefCache::empty();
        };
        if scope_count > SCOPE_COUNT_MASK {
            return ResolvedRefCache::empty();
        }
        let Ok(closure_count) = u16::try_from(closure_count) else {
            return ResolvedRefCache::empty();
        };
        let mut scope_and_flags = scope_count | FLAG_ACTIVE;
        if has_direct_eval_chain {
            scope_and_flags |= FLAG_HAS_DIRECT_EVAL_CHAIN;
        }
        let entries: Box<[ResolvedIdentEntry]> = if self.hash_len == 0 {
            if self.linear.is_empty() && self.import_meta_slot == NO_IMPORT_META {
                return ResolvedRefCache::empty();
            }
            self.linear.as_slice().into()
        } else {
            scope_and_flags |= FLAG_IS_HASH_TABLE;
            self.hash_slots[..self.hash_len].into()
        };
        #[cfg(test)]
        let live_guard =
            stats::CacheLiveGuard::new(entries.len() * size_of::<ResolvedIdentEntry>());
        ResolvedRefCache {
            entries,
            scope_and_flags,
            closure_count,
            import_meta_slot: self.import_meta_slot,
            #[cfg(test)]
            live_guard,
        }
    }
}

#[inline]
fn hash_scope_name(scope: ScopeId, name: NameId) -> usize {
    let mut hasher = FxHasher::default();
    scope.0.hash(&mut hasher);
    name.hash(&mut hasher);
    let v = hasher.finish();
    (v ^ (v >> 32)) as usize
}

/// Only cache ordinary lexical/variable access modes. `AnnexBPut` (own-only
/// lookup) and `Delete` (special `delete arguments` without local creation)
/// always fall back to the authoritative full resolver.
#[inline]
pub(super) const fn can_cache_ident_access(access: IdentAccess) -> bool {
    !matches!(access, IdentAccess::AnnexBPut | IdentAccess::Delete)
}

/// Check whether `scope` belongs to a non-simple formal parameter environment,
/// which always falls back to full resolution.
#[inline]
pub(super) fn is_parameter_scope(scopes: &[IrScope], scope: ScopeId) -> bool {
    scopes
        .get(scope.index())
        .is_none_or(|s| s.kind == ScopeKind::Parameter || s.is_parameter_initializer)
}

/// Validate that a cached target's slot/index and storage class are structurally
/// compatible with the materialized Pass-2 `HirFunction`.
#[inline(always)]
pub(super) fn target_valid_for_function(
    target: ResolvedIdentTarget,
    param_len: usize,
    local_len: usize,
    closure_variables: &[crate::engine::compiler::hir::ClosureVariable],
) -> bool {
    let idx = usize::from(target.index());
    match target.source() {
        TargetSource::Arg => idx < param_len,
        TargetSource::Local | TargetSource::PseudoLocal => idx < local_len,
        TargetSource::ModuleLocal => closure_variables.get(idx).is_some_and(|cv| {
            matches!(
                cv.source,
                ClosureSource::ModuleDeclaration
                    | ClosureSource::ModuleImport
                    | ClosureSource::ModuleImportCollision
                    | ClosureSource::ModuleImportMeta
            )
        }),
        TargetSource::Capture
        | TargetSource::GlobalDecl
        | TargetSource::Global
        | TargetSource::PseudoCapture => idx < closure_variables.len(),
    }
}

/// Pure, allocation-free materialization of a Pass-2 `HirOp` from a cached
/// [`ResolvedIdentTarget`] and Pass-2's `access` + `val`.
///
/// Returns `None` for any rare or constant-allocating path (`ThrowConstAssign`,
/// `PutRef` under direct `eval`, `Delete`, `AnnexBPut`, or unexpected
/// access/kind combinations) so the caller falls back to full
/// `resolve_identifier`.
#[inline(always)]
pub(super) fn materialize_ident_op(
    target: ResolvedIdentTarget,
    access: IdentAccess,
    val: VReg,
    has_direct_eval_chain: bool,
) -> Option<HirOp> {
    let idx = target.index();
    match target.source() {
        TargetSource::Arg => match access {
            IdentAccess::Get | IdentAccess::GetOrUndefined => Some(HirOp::GetArg(idx)),
            IdentAccess::Put | IdentAccess::PutPreparedRef => Some(HirOp::PutArg { arg: idx, val }),
            IdentAccess::PrepareRef => Some(HirOp::Undefined),
            _ => None,
        },
        TargetSource::Local => match (target.kind(), access) {
            (
                CompactBindingKind::Normal
                | CompactBindingKind::FunctionNameSloppy
                | CompactBindingKind::FunctionNameStrict,
                IdentAccess::Get | IdentAccess::GetOrUndefined,
            ) => Some(HirOp::GetLocal {
                local: idx,
                check: false,
            }),
            (
                CompactBindingKind::LexicalMut | CompactBindingKind::LexicalConst,
                IdentAccess::Get | IdentAccess::GetOrUndefined,
            ) => Some(HirOp::GetLocal {
                local: idx,
                check: true,
            }),
            (
                CompactBindingKind::LexicalMut | CompactBindingKind::LexicalConst,
                IdentAccess::Initialize,
            ) => Some(HirOp::InitLocal { local: idx, val }),
            (CompactBindingKind::LexicalMut, IdentAccess::InitializeDerivedThis) => {
                Some(HirOp::InitDerivedLocal { local: idx, val })
            }
            (CompactBindingKind::Normal, IdentAccess::Put | IdentAccess::PutPreparedRef) => {
                Some(HirOp::PutLocal {
                    local: idx,
                    val,
                    check: false,
                })
            }
            (CompactBindingKind::LexicalMut, IdentAccess::Put | IdentAccess::PutPreparedRef) => {
                Some(HirOp::PutLocal {
                    local: idx,
                    val,
                    check: true,
                })
            }
            (
                CompactBindingKind::FunctionNameSloppy,
                IdentAccess::Put | IdentAccess::PutPreparedRef,
            ) => Some(HirOp::Nop),
            (_, IdentAccess::PrepareRef) => Some(HirOp::Undefined),
            // `LexicalConst` / `FunctionNameStrict` writes need `ThrowConstAssign(name_const)`,
            // and invalid combinations need exact internal errors -> fallback.
            _ => None,
        },
        TargetSource::Capture => materialize_closure_op(idx, target.kind(), access, val),
        TargetSource::ModuleLocal => {
            if access == IdentAccess::Initialize {
                return target
                    .flag()
                    .then_some(HirOp::InitCapture { slot: idx, val });
            }
            materialize_closure_op(idx, target.kind(), access, val)
        }
        TargetSource::GlobalDecl => match access {
            IdentAccess::Get => Some(HirOp::GetGlobal {
                slot: idx,
                or_undef: false,
            }),
            IdentAccess::GetOrUndefined => Some(HirOp::GetGlobal {
                slot: idx,
                or_undef: true,
            }),
            IdentAccess::Initialize if target.flag() => Some(HirOp::PutGlobal {
                slot: idx,
                val,
                define: true,
            }),
            IdentAccess::Put => Some(HirOp::PutGlobal {
                slot: idx,
                val,
                define: false,
            }),
            IdentAccess::PrepareRef => Some(if has_direct_eval_chain {
                HirOp::GlobalRef(idx)
            } else {
                HirOp::Undefined
            }),
            IdentAccess::PutPreparedRef if !has_direct_eval_chain => Some(HirOp::PutGlobal {
                slot: idx,
                val,
                define: false,
            }),
            _ => None,
        },
        TargetSource::Global => match access {
            IdentAccess::Get => Some(HirOp::GetGlobal {
                slot: idx,
                or_undef: false,
            }),
            IdentAccess::GetOrUndefined => Some(HirOp::GetGlobal {
                slot: idx,
                or_undef: true,
            }),
            IdentAccess::Put => Some(HirOp::PutGlobal {
                slot: idx,
                val,
                define: false,
            }),
            IdentAccess::PrepareRef => Some(if has_direct_eval_chain {
                HirOp::GlobalRef(idx)
            } else {
                HirOp::Undefined
            }),
            IdentAccess::PutPreparedRef if !has_direct_eval_chain => Some(HirOp::PutGlobal {
                slot: idx,
                val,
                define: false,
            }),
            _ => None,
        },
        TargetSource::PseudoLocal => {
            let is_derived = target.flag();
            match access {
                IdentAccess::Get | IdentAccess::GetOrUndefined => Some(HirOp::GetLocal {
                    local: idx,
                    check: is_derived,
                }),
                IdentAccess::InitializeDerivedThis if is_derived => {
                    Some(HirOp::InitDerivedLocal { local: idx, val })
                }
                _ => None,
            }
        }
        TargetSource::PseudoCapture => {
            let is_derived = target.flag();
            match access {
                IdentAccess::Get | IdentAccess::GetOrUndefined => Some(HirOp::GetCapture {
                    slot: idx,
                    check: is_derived,
                }),
                IdentAccess::InitializeDerivedThis if is_derived => {
                    Some(HirOp::InitDerivedCapture { slot: idx, val })
                }
                _ => None,
            }
        }
    }
}

#[inline]
fn materialize_closure_op(
    slot: u16,
    kind: CompactBindingKind,
    access: IdentAccess,
    val: VReg,
) -> Option<HirOp> {
    match (kind, access) {
        (
            CompactBindingKind::Normal
            | CompactBindingKind::FunctionNameSloppy
            | CompactBindingKind::FunctionNameStrict,
            IdentAccess::Get | IdentAccess::GetOrUndefined,
        ) => Some(HirOp::GetCapture { slot, check: false }),
        (
            CompactBindingKind::LexicalMut | CompactBindingKind::LexicalConst,
            IdentAccess::Get | IdentAccess::GetOrUndefined,
        ) => Some(HirOp::GetCapture { slot, check: true }),
        (CompactBindingKind::LexicalMut, IdentAccess::InitializeDerivedThis) => {
            Some(HirOp::InitDerivedCapture { slot, val })
        }
        (CompactBindingKind::Normal, IdentAccess::Put | IdentAccess::PutPreparedRef) => {
            Some(HirOp::PutCapture {
                slot,
                val,
                check: false,
            })
        }
        (CompactBindingKind::LexicalMut, IdentAccess::Put | IdentAccess::PutPreparedRef) => {
            Some(HirOp::PutCapture {
                slot,
                val,
                check: true,
            })
        }
        (
            CompactBindingKind::FunctionNameSloppy,
            IdentAccess::Put | IdentAccess::PutPreparedRef,
        ) => Some(HirOp::Nop),
        (_, IdentAccess::PrepareRef) => Some(HirOp::Undefined),
        _ => None,
    }
}

/// Test-only instrumentation for quantifying Pass-1/Pass-2 lookup counts,
/// reuse hits by category, fallback reasons, and extra table memory bytes, as
/// well as optional bit-for-bit differential verification against full
/// `resolve_identifier`.
#[cfg(test)]
pub(crate) mod stats {
    use super::{ResolvedIdentTarget, TargetSource};
    use crate::engine::compiler::hir::IdentAccess;
    use std::cell::Cell;

    #[derive(Clone, Copy, Debug, Default)]
    pub(crate) struct ReuseStats {
        pub(crate) functions_total: u64,
        pub(crate) functions_with_cache: u64,
        pub(crate) functions_hash_mode: u64,

        pub(crate) pass1_ident_total: u64,
        pub(crate) pass1_ident_reused: u64,
        pub(crate) pass1_ident_full: u64,
        pub(crate) pass1_import_meta_total: u64,
        pub(crate) pass1_import_meta_reused: u64,
        pub(crate) pass1_private_total: u64,

        pub(crate) pass2_ident_total: u64,
        pub(crate) pass2_ident_reused: u64,
        pub(crate) pass2_ident_fallback: u64,
        pub(crate) pass2_import_meta_total: u64,
        pub(crate) pass2_import_meta_reused: u64,
        pub(crate) pass2_import_meta_fallback: u64,
        pub(crate) pass2_private_total: u64,

        // Pass 2 reused hits by target source
        pub(crate) hit_arg: u64,
        pub(crate) hit_local: u64,
        pub(crate) hit_capture: u64,
        pub(crate) hit_module_local: u64,
        pub(crate) hit_global_decl: u64,
        pub(crate) hit_global: u64,
        pub(crate) hit_pseudo_local: u64,
        pub(crate) hit_pseudo_capture: u64,

        // Pass 2 fallback reasons
        pub(crate) fb_annex_b: u64,
        pub(crate) fb_delete: u64,
        pub(crate) fb_parameter_scope: u64,
        pub(crate) fb_const_write: u64,
        pub(crate) fb_eval_put_ref: u64,
        pub(crate) fb_module_unaligned: u64,
        pub(crate) fb_cache_mismatch: u64,
        pub(crate) fb_unseen_in_pass1: u64,
        pub(crate) fb_other_access: u64,

        // Real Drop-tracked live cache count & entry-slice heap bytes
        pub(crate) caches_created: u64,
        pub(crate) caches_consumed_by_pass2: u64,
        pub(crate) caches_dropped: u64,
        pub(crate) live_caches: u64,
        pub(crate) peak_live_caches: u64,
        pub(crate) total_cache_bytes: u64,
        pub(crate) live_cache_bytes: u64,
        pub(crate) peak_live_cache_bytes: u64,
        pub(crate) total_summary_ref_bytes: u64,
        pub(crate) peak_summary_ref_bytes: u64,

        // Differential verification mismatches (must be 0)
        pub(crate) diff_checked: u64,
        pub(crate) diff_mismatches: u64,
        pub(crate) diff_import_meta_checked: u64,
        pub(crate) diff_import_meta_mismatches: u64,
    }

    /// Test-only RAII guard owned by [`super::ResolvedRefCache`] whose `Drop`
    /// impl updates live cache count and live entry-slice bytes on every exit
    /// path (normal consumption, clear, or unwinding / early error).
    #[derive(Debug, Default)]
    pub(super) struct CacheLiveGuard {
        tracked: bool,
        bytes: usize,
    }

    impl CacheLiveGuard {
        pub(super) fn new(bytes: usize) -> Self {
            if ACTIVE.get() {
                update(|s| {
                    s.caches_created += 1;
                    s.live_caches += 1;
                    s.live_cache_bytes += bytes as u64;
                    if s.live_caches > s.peak_live_caches {
                        s.peak_live_caches = s.live_caches;
                    }
                    if s.live_cache_bytes > s.peak_live_cache_bytes {
                        s.peak_live_cache_bytes = s.live_cache_bytes;
                    }
                });
                Self {
                    tracked: true,
                    bytes,
                }
            } else {
                Self {
                    tracked: false,
                    bytes: 0,
                }
            }
        }
    }

    impl Drop for CacheLiveGuard {
        fn drop(&mut self) {
            if self.tracked {
                self.tracked = false;
                let bytes = self.bytes as u64;
                if ACTIVE.get() {
                    update(|s| {
                        s.caches_dropped += 1;
                        s.live_caches = s.live_caches.saturating_sub(1);
                        s.live_cache_bytes = s.live_cache_bytes.saturating_sub(bytes);
                    });
                }
            }
        }
    }

    thread_local! {
        static ACTIVE: Cell<bool> = const { Cell::new(false) };
        static DIFF_VERIFY: Cell<bool> = const { Cell::new(false) };
        static DATA: Cell<ReuseStats> = const { Cell::new(ReuseStats {
            functions_total: 0,
            functions_with_cache: 0,
            functions_hash_mode: 0,
            pass1_ident_total: 0,
            pass1_ident_reused: 0,
            pass1_ident_full: 0,
            pass1_import_meta_total: 0,
            pass1_import_meta_reused: 0,
            pass1_private_total: 0,
            pass2_ident_total: 0,
            pass2_ident_reused: 0,
            pass2_ident_fallback: 0,
            pass2_import_meta_total: 0,
            pass2_import_meta_reused: 0,
            pass2_import_meta_fallback: 0,
            pass2_private_total: 0,
            hit_arg: 0,
            hit_local: 0,
            hit_capture: 0,
            hit_module_local: 0,
            hit_global_decl: 0,
            hit_global: 0,
            hit_pseudo_local: 0,
            hit_pseudo_capture: 0,
            fb_annex_b: 0,
            fb_delete: 0,
            fb_parameter_scope: 0,
            fb_const_write: 0,
            fb_eval_put_ref: 0,
            fb_module_unaligned: 0,
            fb_cache_mismatch: 0,
            fb_unseen_in_pass1: 0,
            fb_other_access: 0,
            caches_created: 0,
            caches_consumed_by_pass2: 0,
            caches_dropped: 0,
            live_caches: 0,
            peak_live_caches: 0,
            total_cache_bytes: 0,
            live_cache_bytes: 0,
            peak_live_cache_bytes: 0,
            total_summary_ref_bytes: 0,
            peak_summary_ref_bytes: 0,
            diff_checked: 0,
            diff_mismatches: 0,
            diff_import_meta_checked: 0,
            diff_import_meta_mismatches: 0,
        }) };
    }

    pub(crate) fn track<R>(diff_verify: bool, f: impl FnOnce() -> R) -> (R, ReuseStats) {
        let prev_active = ACTIVE.replace(true);
        let prev_diff = DIFF_VERIFY.replace(diff_verify);
        let prev_data = DATA.replace(ReuseStats::default());
        struct Restore(bool, bool, ReuseStats);
        impl Drop for Restore {
            fn drop(&mut self) {
                ACTIVE.set(self.0);
                DIFF_VERIFY.set(self.1);
                DATA.set(self.2);
            }
        }
        let guard = Restore(prev_active, prev_diff, prev_data);
        let res = f();
        let snap = DATA.get();
        drop(guard);
        (res, snap)
    }

    #[inline]
    pub(in crate::engine::compiler::resolution) fn is_active() -> bool {
        ACTIVE.get()
    }

    #[inline]
    pub(in crate::engine::compiler::resolution) fn is_diff_verify() -> bool {
        DIFF_VERIFY.get()
    }

    #[inline]
    pub(in crate::engine::compiler::resolution) fn update(f: impl FnOnce(&mut ReuseStats)) {
        if ACTIVE.get() {
            let mut s = DATA.get();
            f(&mut s);
            DATA.set(s);
        }
    }

    #[inline]
    pub(in crate::engine::compiler::resolution) fn record_hit_source(target: ResolvedIdentTarget) {
        update(|s| {
            s.pass2_ident_reused += 1;
            match target.source() {
                TargetSource::Arg => s.hit_arg += 1,
                TargetSource::Local => s.hit_local += 1,
                TargetSource::Capture => s.hit_capture += 1,
                TargetSource::ModuleLocal => s.hit_module_local += 1,
                TargetSource::GlobalDecl => s.hit_global_decl += 1,
                TargetSource::Global => s.hit_global += 1,
                TargetSource::PseudoLocal => s.hit_pseudo_local += 1,
                TargetSource::PseudoCapture => s.hit_pseudo_capture += 1,
            }
        });
    }

    #[inline]
    pub(in crate::engine::compiler::resolution) fn record_fallback_reason(
        cache_valid: bool,
        module_aligned: bool,
        is_param: bool,
        access: IdentAccess,
        target: Option<ResolvedIdentTarget>,
        has_eval: bool,
    ) {
        update(|s| {
            s.pass2_ident_fallback += 1;
            if !module_aligned {
                s.fb_module_unaligned += 1;
            } else if access == IdentAccess::AnnexBPut {
                s.fb_annex_b += 1;
            } else if access == IdentAccess::Delete {
                s.fb_delete += 1;
            } else if is_param {
                s.fb_parameter_scope += 1;
            } else if !cache_valid {
                s.fb_cache_mismatch += 1;
            } else if let Some(t) = target {
                if matches!(access, IdentAccess::Put | IdentAccess::PutPreparedRef)
                    && matches!(
                        t.kind(),
                        super::CompactBindingKind::LexicalConst
                            | super::CompactBindingKind::FunctionNameStrict
                    )
                    && matches!(
                        t.source(),
                        TargetSource::Local | TargetSource::Capture | TargetSource::ModuleLocal
                    )
                {
                    s.fb_const_write += 1;
                } else if access == IdentAccess::PutPreparedRef
                    && has_eval
                    && matches!(t.source(), TargetSource::Global | TargetSource::GlobalDecl)
                {
                    s.fb_eval_put_ref += 1;
                } else {
                    s.fb_other_access += 1;
                }
            } else {
                s.fb_unseen_in_pass1 += 1;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_entry_and_target_sizes() {
        assert_eq!(size_of::<ResolvedIdentTarget>(), 4);
        assert_eq!(size_of::<ResolvedIdentEntry>(), 12);
        assert_eq!(
            size_of::<Box<[ResolvedIdentEntry]>>(),
            2 * size_of::<usize>()
        );
        assert_eq!(RESOLVED_REF_CACHE_METADATA_BYTES, 8);
        // Non-test builds enforce exact `2 * size_of::<usize>() + 8` bytes
        // (24 B on 64-bit, 16 B on 32-bit / wasm32) via compile-time const
        // asserts; test builds add `CacheLiveGuard` for Drop-based release
        // verification.
        assert_eq!(
            size_of::<ResolvedRefCache>() - size_of::<stats::CacheLiveGuard>(),
            EXPECTED_NON_TEST_CACHE_SIZE
        );
        #[cfg(target_pointer_width = "64")]
        assert_eq!(EXPECTED_NON_TEST_CACHE_SIZE, 24);
        #[cfg(target_pointer_width = "32")]
        assert_eq!(EXPECTED_NON_TEST_CACHE_SIZE, 16);
    }

    #[test]
    fn packed_target_roundtrip() {
        let cases = [
            (
                ResolvedIdentTarget::arg(42),
                TargetSource::Arg,
                CompactBindingKind::Normal,
                false,
                42,
            ),
            (
                ResolvedIdentTarget::local(7, CompactBindingKind::LexicalConst),
                TargetSource::Local,
                CompactBindingKind::LexicalConst,
                false,
                7,
            ),
            (
                ResolvedIdentTarget::capture(1234, CompactBindingKind::FunctionNameStrict),
                TargetSource::Capture,
                CompactBindingKind::FunctionNameStrict,
                false,
                1234,
            ),
            (
                ResolvedIdentTarget::module_local(9, CompactBindingKind::Normal, true),
                TargetSource::ModuleLocal,
                CompactBindingKind::Normal,
                true,
                9,
            ),
            (
                ResolvedIdentTarget::global_decl(55, true),
                TargetSource::GlobalDecl,
                CompactBindingKind::Normal,
                true,
                55,
            ),
            (
                ResolvedIdentTarget::global(99),
                TargetSource::Global,
                CompactBindingKind::Normal,
                false,
                99,
            ),
            (
                ResolvedIdentTarget::pseudo_local(3, true),
                TargetSource::PseudoLocal,
                CompactBindingKind::Normal,
                true,
                3,
            ),
            (
                ResolvedIdentTarget::pseudo_capture(4, false),
                TargetSource::PseudoCapture,
                CompactBindingKind::Normal,
                false,
                4,
            ),
        ];
        for (target, src, kind, flag, idx) in cases {
            assert_eq!(target.source(), src);
            assert_eq!(target.kind(), kind);
            assert_eq!(target.flag(), flag);
            assert_eq!(target.index(), idx);
        }
    }
}
