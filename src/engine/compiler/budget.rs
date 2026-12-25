//! Pre-parse memory budget and eligibility gate for single-pass script HIR
//! compilation.
//!
//! Ordinary scripts (`compile_script_source_into`) may reuse the single-pass
//! full-HIR path (`ParseMode::Full` -> `resolve_hir_tree` -> `lower_full_tree_into`)
//! when they pass all pre-parse bounds below. Every decision is made *before*
//! parsing begins, so over-budget, high-density, memory-constrained, or large
//! inputs enter the streaming two-pass path directly with zero wasted tree
//! construction and zero reparsing.
//!
//! Modules, `eval`, and `Function` constructors do not call this gate and
//! remain on the streaming path.
//!
//! # Guaranteed upper bounds vs. conservative estimates
//!
//! - **Guaranteed hard invariants**:
//!   - `source_bytes <= SINGLE_PASS_MAX_SOURCE_BYTES` (224 KiB = 229,376 B).
//!   - `tree.functions.len() <= max_functions <= SINGLE_PASS_MAX_ESTIMATED_FUNCTIONS`
//!     (2,048). Every `HirFunction` beyond the root requires at least one ASCII
//!     `'{'` byte (functions, methods, getters, setters, constructors, static
//!     blocks, block arrows), one `"=>"` sequence (arrows), or at most two net
//!     extra synthesized functions per `class` keyword (at most 3 synthesized
//!     functions — default constructor, instance fields initializer, static
//!     elements initializer — minus the class body's own `'{'`). None of `'{'`,
//!     `"=>"`, or keyword `class` may be Unicode-escaped in ECMAScript, and ASCII
//!     bytes never appear inside UTF-8 multibyte encodings or `SourceText`
//!     surrogate/invalid-byte markers.
//!   - Low-memory / compact-growth runtimes (`Heap::compact_growth()`) always
//!     select streaming in O(1).
//!   - Eligible scripts parse source text exactly once (`ParseMode::Full`, 0
//!     Pass-2 `materialize_function_hir` calls).
//! - **Conservative estimates (not hard OS RSS caps)**:
//!   - `estimated_hir_bytes` models retained full-tree HIR bytes from
//!     `max_functions`, non-whitespace bytes, and ASCII operator/punctuator
//!     bytes against `effective_budget_bytes` (default 4 MiB, scaled down to
//!     `min(4 MiB, heap_headroom / 2)` when `HeapLimits::max_bytes` is finite).
//!   - Because HIR lives in the Rust global allocator (outside `oxide_core::Heap`),
//!     actual process RSS also reflects allocator slab rounding, `Vec` growth
//!     headroom, literal payloads, and concurrent runtime/bytecode allocations.
//!   - Because the pre-screen intentionally does not lex strings, comments, or
//!     RegExp literals (preventing any under-count or slash-ambiguity bug),
//!     scripts embedding large code-like strings or comments can be
//!     conservatively routed to streaming.

use oxide_core::Heap;

use crate::source::text::SourceText;

/// First-round hard source byte cap for single-pass script compilation (224 KiB).
pub(in crate::engine::compiler) const SINGLE_PASS_MAX_SOURCE_BYTES: usize = 224 * 1024;

/// Guaranteed structural upper bound on simultaneously retained `HirFunction`s
/// (`1 + count('{') + count("=>") + 2 * count("class")`).
pub(in crate::engine::compiler) const SINGLE_PASS_MAX_ESTIMATED_FUNCTIONS: usize = 2_048;

/// Default conservative HIR memory budget in estimated retained HIR bytes (4 MiB).
pub(in crate::engine::compiler) const SINGLE_PASS_HIR_BUDGET_BYTES: usize = 4 * 1024 * 1024;

/// O(1) fast-accept source length when the effective budget is at least
/// [`SINGLE_PASS_FAST_ACCEPT_MIN_BUDGET_BYTES`]: for `L <= 512`, even the
/// mathematical worst case (`max_functions <= 513`, `non_ws <= 512`,
/// `ops <= 512`) stays below `808,448 B < 1 MiB` and `513 <= 2,048`.
pub(in crate::engine::compiler) const SINGLE_PASS_FAST_ACCEPT_SOURCE_BYTES: usize = 512;
pub(in crate::engine::compiler) const SINGLE_PASS_FAST_ACCEPT_MIN_BUDGET_BYTES: usize = 1024 * 1024;

/// Conservative per-function shell allowance (bytes per potential `HirFunction`).
pub(in crate::engine::compiler) const BYTES_PER_ESTIMATED_FUNCTION: usize = 1_536;

/// Conservative per-non-whitespace-byte allowance for HIR CFG, spans, and side tables.
pub(in crate::engine::compiler) const BYTES_PER_NON_WS_BYTE: usize = 8;

/// Conservative per-operator/punctuator-byte allowance for HIR instructions and
/// unresolved references.
pub(in crate::engine::compiler) const BYTES_PER_OPERATOR_BYTE: usize = 32;

/// Why a script was routed to single-pass Full or two-pass Streaming.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::engine::compiler) enum ScriptCompilePathReason {
    /// Accepted in O(1) because `source_bytes <= 512` and budget >= 1 MiB.
    FastAcceptSmallSource,
    /// Accepted after the O(N) byte pre-screen fit within all bounds.
    WithinBudget,
    /// `source_bytes > SINGLE_PASS_MAX_SOURCE_BYTES` (224 KiB).
    SourceExceedsCap,
    /// Runtime requested compact-growth / low-memory mode.
    LowMemoryMode,
    /// Finite `HeapLimits::max_bytes` left insufficient headroom for the
    /// minimum single-pass HIR budget.
    ConstrainedHeapHeadroom,
    /// Guaranteed function-count upper bound exceeded
    /// `SINGLE_PASS_MAX_ESTIMATED_FUNCTIONS` (high function density risk).
    HighFunctionDensity,
    /// Conservative `estimated_hir_bytes` exceeded `budget_bytes`.
    EstimatedHirExceedsBudget,
}

/// Complete pre-parse routing decision for one script compilation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::engine::compiler) struct SinglePassDecision {
    pub(in crate::engine::compiler) use_single_pass: bool,
    pub(in crate::engine::compiler) reason: ScriptCompilePathReason,
    pub(in crate::engine::compiler) source_bytes: usize,
    pub(in crate::engine::compiler) scanned_bytes: usize,
    pub(in crate::engine::compiler) max_functions: usize,
    pub(in crate::engine::compiler) non_ws_bytes: usize,
    pub(in crate::engine::compiler) operator_bytes: usize,
    pub(in crate::engine::compiler) estimated_hir_bytes: usize,
    pub(in crate::engine::compiler) budget_bytes: usize,
}

const FLAG_NON_WS: u8 = 1 << 0;
const FLAG_OP: u8 = 1 << 1;
const FLAG_IDENT: u8 = 1 << 2;

const BYTE_CLASS: [u8; 256] = {
    let mut table = [FLAG_NON_WS; 256];
    // ASCII whitespace (SP, HT, LF, VT, FF, CR).
    table[b' ' as usize] = 0;
    table[b'\t' as usize] = 0;
    table[b'\n' as usize] = 0;
    table[0x0B] = 0;
    table[0x0C] = 0;
    table[b'\r' as usize] = 0;

    // ASCII punctuators / operators that drive HIR ops and control flow.
    let ops = b";,(){}[]=+-*/%&|^!~<>?:.";
    let mut i = 0;
    while i < ops.len() {
        table[ops[i] as usize] |= FLAG_OP;
        i += 1;
    }

    // ASCII identifier-continue characters for conservative `class` boundary checks.
    let mut b = b'a';
    while b <= b'z' {
        table[b as usize] |= FLAG_IDENT;
        b += 1;
    }
    let mut b = b'A';
    while b <= b'Z' {
        table[b as usize] |= FLAG_IDENT;
        b += 1;
    }
    let mut b = b'0';
    while b <= b'9' {
        table[b as usize] |= FLAG_IDENT;
        b += 1;
    }
    table[b'_' as usize] |= FLAG_IDENT;
    table[b'$' as usize] |= FLAG_IDENT;
    table
};

#[inline]
const fn is_ascii_ident(byte: u8) -> bool {
    BYTE_CLASS[byte as usize] & FLAG_IDENT != 0
}

/// Decide before parsing whether an ordinary script should compile via
/// single-pass Full HIR or two-pass Streaming HIR.
pub(in crate::engine::compiler) fn decide_script_compile_path(
    source: &SourceText,
    heap: &Heap,
) -> SinglePassDecision {
    let bytes = source.carrier().as_bytes();
    let source_bytes = bytes.len();

    // 1. O(1) low-memory / compact-growth guard.
    if heap.compact_growth() {
        return SinglePassDecision {
            use_single_pass: false,
            reason: ScriptCompilePathReason::LowMemoryMode,
            source_bytes,
            scanned_bytes: 0,
            max_functions: 0,
            non_ws_bytes: 0,
            operator_bytes: 0,
            estimated_hir_bytes: 0,
            budget_bytes: 0,
        };
    }

    // 2. O(1) first-round source byte cap (224 KiB).
    if source_bytes > SINGLE_PASS_MAX_SOURCE_BYTES {
        return SinglePassDecision {
            use_single_pass: false,
            reason: ScriptCompilePathReason::SourceExceedsCap,
            source_bytes,
            scanned_bytes: 0,
            max_functions: 0,
            non_ws_bytes: 0,
            operator_bytes: 0,
            estimated_hir_bytes: 0,
            budget_bytes: SINGLE_PASS_HIR_BUDGET_BYTES,
        };
    }

    // 3. O(1) effective HIR memory budget (default 4 MiB, tightened under finite HeapLimits).
    let max_heap_bytes = heap.gc().limits.max_bytes;
    let budget_bytes = if max_heap_bytes == usize::MAX {
        SINGLE_PASS_HIR_BUDGET_BYTES
    } else {
        let headroom = max_heap_bytes.saturating_sub(heap.bytes());
        SINGLE_PASS_HIR_BUDGET_BYTES.min(headroom / 2)
    };

    if budget_bytes < BYTES_PER_ESTIMATED_FUNCTION {
        return SinglePassDecision {
            use_single_pass: false,
            reason: ScriptCompilePathReason::ConstrainedHeapHeadroom,
            source_bytes,
            scanned_bytes: 0,
            max_functions: 1,
            non_ws_bytes: 0,
            operator_bytes: 0,
            estimated_hir_bytes: BYTES_PER_ESTIMATED_FUNCTION,
            budget_bytes,
        };
    }

    // 4. O(1) mathematically equivalent fast-accept for tiny scripts under
    //    unconstrained/generous budgets. Report true O(1) conservative upper
    //    bounds (`max_functions = 1 + L`, `non_ws_bytes = L`,
    //    `operator_bytes = L`) plugged into `estimate_hir_bytes` so every
    //    single-pass decision satisfies `actual_functions <= max_functions <= 2048`
    //    and `estimated_hir_bytes == estimate_hir_bytes(...) <= budget_bytes`.
    if source_bytes <= SINGLE_PASS_FAST_ACCEPT_SOURCE_BYTES
        && budget_bytes >= SINGLE_PASS_FAST_ACCEPT_MIN_BUDGET_BYTES
    {
        let max_functions = 1 + source_bytes;
        let non_ws_bytes = source_bytes;
        let operator_bytes = source_bytes;
        let estimated_hir_bytes = estimate_hir_bytes(max_functions, non_ws_bytes, operator_bytes);
        return SinglePassDecision {
            use_single_pass: true,
            reason: ScriptCompilePathReason::FastAcceptSmallSource,
            source_bytes,
            scanned_bytes: 0,
            max_functions,
            non_ws_bytes,
            operator_bytes,
            estimated_hir_bytes,
            budget_bytes,
        };
    }

    // 5. Single O(N) zero-allocation byte scan (N <= 224 KiB) computing both
    //    the guaranteed function-count upper bound and conservative byte estimate.
    let mut lbraces = 0_usize;
    let mut arrows = 0_usize;
    let mut classes = 0_usize;
    let mut non_ws_bytes = 0_usize;
    let mut operator_bytes = 0_usize;

    let mut i = 0_usize;
    while i < source_bytes {
        let b = bytes[i];
        let cls = BYTE_CLASS[b as usize];
        non_ws_bytes += usize::from(cls & FLAG_NON_WS != 0);
        operator_bytes += usize::from(cls & FLAG_OP != 0);

        if b == b'{' {
            lbraces += 1;
            let fn_ub = 1 + lbraces + arrows + classes * 2;
            if fn_ub > SINGLE_PASS_MAX_ESTIMATED_FUNCTIONS {
                let estimated_hir_bytes = estimate_hir_bytes(fn_ub, non_ws_bytes, operator_bytes);
                return SinglePassDecision {
                    use_single_pass: false,
                    reason: ScriptCompilePathReason::HighFunctionDensity,
                    source_bytes,
                    scanned_bytes: i + 1,
                    max_functions: fn_ub,
                    non_ws_bytes,
                    operator_bytes,
                    estimated_hir_bytes,
                    budget_bytes,
                };
            }
        } else if b == b'=' && i + 1 < source_bytes && bytes[i + 1] == b'>' {
            arrows += 1;
            let fn_ub = 1 + lbraces + arrows + classes * 2;
            if fn_ub > SINGLE_PASS_MAX_ESTIMATED_FUNCTIONS {
                let estimated_hir_bytes = estimate_hir_bytes(fn_ub, non_ws_bytes, operator_bytes);
                return SinglePassDecision {
                    use_single_pass: false,
                    reason: ScriptCompilePathReason::HighFunctionDensity,
                    source_bytes,
                    scanned_bytes: i + 2,
                    max_functions: fn_ub,
                    non_ws_bytes,
                    operator_bytes,
                    estimated_hir_bytes,
                    budget_bytes,
                };
            }
        } else if b == b'c'
            && i + 5 <= source_bytes
            && &bytes[i..i + 5] == b"class"
            && (i == 0 || !is_ascii_ident(bytes[i - 1]))
            && (i + 5 == source_bytes || !is_ascii_ident(bytes[i + 5]))
        {
            classes += 1;
            let fn_ub = 1 + lbraces + arrows + classes * 2;
            if fn_ub > SINGLE_PASS_MAX_ESTIMATED_FUNCTIONS {
                let estimated_hir_bytes = estimate_hir_bytes(fn_ub, non_ws_bytes, operator_bytes);
                return SinglePassDecision {
                    use_single_pass: false,
                    reason: ScriptCompilePathReason::HighFunctionDensity,
                    source_bytes,
                    scanned_bytes: i + 5,
                    max_functions: fn_ub,
                    non_ws_bytes,
                    operator_bytes,
                    estimated_hir_bytes,
                    budget_bytes,
                };
            }
        }

        i += 1;
    }

    let max_functions = 1 + lbraces + arrows + classes * 2;
    let estimated_hir_bytes = estimate_hir_bytes(max_functions, non_ws_bytes, operator_bytes);
    if estimated_hir_bytes > budget_bytes {
        let reason = if max_heap_bytes != usize::MAX
            && estimated_hir_bytes <= SINGLE_PASS_HIR_BUDGET_BYTES
        {
            ScriptCompilePathReason::ConstrainedHeapHeadroom
        } else {
            ScriptCompilePathReason::EstimatedHirExceedsBudget
        };
        return SinglePassDecision {
            use_single_pass: false,
            reason,
            source_bytes,
            scanned_bytes: source_bytes,
            max_functions,
            non_ws_bytes,
            operator_bytes,
            estimated_hir_bytes,
            budget_bytes,
        };
    }

    SinglePassDecision {
        use_single_pass: true,
        reason: ScriptCompilePathReason::WithinBudget,
        source_bytes,
        scanned_bytes: source_bytes,
        max_functions,
        non_ws_bytes,
        operator_bytes,
        estimated_hir_bytes,
        budget_bytes,
    }
}

#[inline]
pub(in crate::engine::compiler) const fn estimate_hir_bytes(
    max_functions: usize,
    non_ws_bytes: usize,
    operator_bytes: usize,
) -> usize {
    max_functions
        .saturating_mul(BYTES_PER_ESTIMATED_FUNCTION)
        .saturating_add(non_ws_bytes.saturating_mul(BYTES_PER_NON_WS_BYTE))
        .saturating_add(operator_bytes.saturating_mul(BYTES_PER_OPERATOR_BYTE))
}

const _: () = {
    let worst_fns = 1 + SINGLE_PASS_FAST_ACCEPT_SOURCE_BYTES;
    assert!(worst_fns <= SINGLE_PASS_MAX_ESTIMATED_FUNCTIONS);
    assert!(
        estimate_hir_bytes(
            worst_fns,
            SINGLE_PASS_FAST_ACCEPT_SOURCE_BYTES,
            SINGLE_PASS_FAST_ACCEPT_SOURCE_BYTES,
        ) <= SINGLE_PASS_FAST_ACCEPT_MIN_BUDGET_BYTES
    );
};

/// Test-only instrumentation proving parse counts, lexer token counts, and
/// path-selection decisions with zero overhead in release builds.
#[cfg(test)]
pub(crate) mod path_probe {
    use super::SinglePassDecision;
    use std::cell::Cell;

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub(crate) struct CompilePathStats {
        pub(crate) single_pass_scripts: usize,
        pub(crate) streaming_scripts: usize,
        pub(crate) root_parses_full: usize,
        pub(crate) root_parses_summary: usize,
        pub(crate) materialize_calls: usize,
        pub(crate) tokens_lexed: usize,
        pub(crate) last_decision: Option<SinglePassDecision>,
    }

    thread_local! {
        static ACTIVE: Cell<bool> = const { Cell::new(false) };
        static STATS: Cell<CompilePathStats> = const { Cell::new(CompilePathStats {
            single_pass_scripts: 0,
            streaming_scripts: 0,
            root_parses_full: 0,
            root_parses_summary: 0,
            materialize_calls: 0,
            tokens_lexed: 0,
            last_decision: None,
        }) };
    }

    pub(crate) fn track<R>(f: impl FnOnce() -> R) -> (R, CompilePathStats) {
        let prev_active = ACTIVE.replace(true);
        let prev_stats = STATS.replace(CompilePathStats::default());
        struct Restore(bool, CompilePathStats);
        impl Drop for Restore {
            fn drop(&mut self) {
                ACTIVE.set(self.0);
                STATS.set(self.1);
            }
        }
        let guard = Restore(prev_active, prev_stats);
        let result = f();
        let stats = STATS.get();
        drop(guard);
        (result, stats)
    }

    #[inline]
    pub(in crate::engine::compiler) fn record_decision(decision: SinglePassDecision) {
        if !ACTIVE.get() {
            return;
        }
        let mut s = STATS.get();
        if decision.use_single_pass {
            s.single_pass_scripts += 1;
        } else {
            s.streaming_scripts += 1;
        }
        s.last_decision = Some(decision);
        STATS.set(s);
    }

    #[inline]
    pub(in crate::engine::compiler) fn record_root_parse(is_summary: bool) {
        if !ACTIVE.get() {
            return;
        }
        let mut s = STATS.get();
        if is_summary {
            s.root_parses_summary += 1;
        } else {
            s.root_parses_full += 1;
        }
        STATS.set(s);
    }

    #[inline]
    pub(in crate::engine::compiler) fn record_materialize() {
        if !ACTIVE.get() {
            return;
        }
        let mut s = STATS.get();
        s.materialize_calls += 1;
        STATS.set(s);
    }

    #[inline]
    pub(in crate::engine::compiler) fn record_token_lexed() {
        if !ACTIVE.get() {
            return;
        }
        let mut s = STATS.get();
        s.tokens_lexed += 1;
        STATS.set(s);
    }
}
