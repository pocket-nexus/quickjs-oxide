//! Perceus-style backward liveness analysis and disjoint live-range slot
//! coalescing over stack bytecode.
//!
//! Computes `live_in` and `live_out` bitsets for all authored locals and
//! formal parameters across normal control flow, enclosing `Catch` handler
//! edges, and `Gosub`/`Ret` finally subroutines. Two uncaptured locals whose
//! live ranges never overlap (and whose prologue initialization mode agrees)
//! share the same physical frame register, shrinking `CodeUnit::local_count`,
//! `CodeUnit::register_count`, and suspended generator/async frame records.

use super::analysis::Analysis;
use crate::engine::code::bytecode::{
    DynamicEnvironmentSource, EvalVariableSource, Instruction, PrivateNameSource, WithObjectSource,
};
use crate::engine::code::function::UnlinkedFunction;

/// Compact bitset backed by inline `u64` words inside a shared flat buffer.
#[derive(Default)]
pub(super) struct Liveness {
    locals: usize,
    arguments: usize,
    words: usize,
    /// `code.len() * words`: bits `0..locals` are locals, `locals..locals + arguments` are args.
    live_in: Vec<u64>,
    live_out: Vec<u64>,
    /// Union of `live_in[handler.target]` for all non-iterator catch regions enclosing `pc`.
    catch_live: Vec<u64>,
    /// Variables that are written at least once before `pc` (or parameters), for dead-slot clearing.
    ever_written: Vec<u64>,
}

/// Reusable scratch buffers for [`compute_into`].
#[derive(Default)]
pub(super) struct LivenessScratch {
    gosub_returns: Vec<usize>,
    catch_targets: Vec<Vec<usize>>,
    gen_bits: Vec<u64>,
    kill_bits: Vec<u64>,
    temp: Vec<u64>,
}

/// Physical slot assignment for a function's locals after Perceus live-range coalescing.
#[derive(Clone, Debug)]
pub(super) struct CoalescedLocals {
    /// Physical local count (`<= metadata.local_count`).
    pub(super) physical_count: u16,
    /// Maps each authored `local: u16` to its physical slot `0..physical_count`.
    pub(super) slot_of: Box<[u16]>,
    /// For each physical slot `0..physical_count`: `(captured, lexical_prologue_empty, is_f32, sample_local)`.
    pub(super) slots: Box<[(bool, bool, bool, u16)]>,
}

#[inline]
fn set_bit(slice: &mut [u64], index: usize) {
    slice[index / 64] |= 1u64 << (index % 64);
}

#[inline]
fn clear_bit(slice: &mut [u64], index: usize) {
    slice[index / 64] &= !(1u64 << (index % 64));
}

#[inline]
fn get_bit(slice: &[u64], index: usize) -> bool {
    slice
        .get(index / 64)
        .is_some_and(|&word| word & (1u64 << (index % 64)) != 0)
}

#[inline]
fn or_into(dst: &mut [u64], src: &[u64]) -> bool {
    let mut changed = false;
    for (d, &s) in dst.iter_mut().zip(src) {
        let next = *d | s;
        if next != *d {
            *d = next;
            changed = true;
        }
    }
    changed
}

/// Maximum bitset buffer size (`len * words`, ~2 MiB per reused scratch bitset vector on the
/// host compiler) for exact per-PC liveness; only extreme mega-scripts fall back in `O(L)`.
const MAX_EXACT_LIVENESS_WORDS: usize = 262_144;

impl Liveness {
    #[inline]
    pub(super) fn is_empty(&self) -> bool {
        self.words == 0
    }

    #[inline]
    pub(super) fn is_local_live_in(&self, pc: usize, local: u16) -> bool {
        if self.words == 0 {
            return false;
        }
        let base = pc * self.words;
        get_bit(&self.live_in[base..base + self.words], usize::from(local))
    }

    #[inline]
    pub(super) fn is_local_live_out(&self, pc: usize, local: u16) -> bool {
        if self.words == 0 {
            return false;
        }
        let base = pc * self.words;
        get_bit(&self.live_out[base..base + self.words], usize::from(local))
    }

    #[inline]
    pub(super) fn is_arg_live_out(&self, pc: usize, arg: u16) -> bool {
        if self.words == 0 {
            return false;
        }
        let base = pc * self.words;
        get_bit(
            &self.live_out[base..base + self.words],
            self.locals + usize::from(arg),
        )
    }

    #[inline]
    pub(super) fn is_local_catch_live(&self, pc: usize, local: u16) -> bool {
        if self.words == 0 {
            return false;
        }
        let base = pc * self.words;
        get_bit(
            &self.catch_live[base..base + self.words],
            usize::from(local),
        )
    }

    #[inline]
    pub(super) fn is_arg_catch_live(&self, pc: usize, arg: u16) -> bool {
        if self.words == 0 {
            return false;
        }
        let base = pc * self.words;
        get_bit(
            &self.catch_live[base..base + self.words],
            self.locals + usize::from(arg),
        )
    }

    /// Physical uncaptured local slots (`0..coalesced.physical_count`) that may
    /// hold a value before a suspension (`Yield`, `Await`) at `pc` and have NO
    /// live authored local on any normal or exception path leaving `pc`.
    pub(super) fn dead_physical_slots_at<'a>(
        &'a self,
        pc: usize,
        coalesced: &'a CoalescedLocals,
    ) -> impl Iterator<Item = u16> + 'a {
        let words = self.words;
        (0..usize::from(coalesced.physical_count)).filter_map(move |slot| {
            let &(captured, _, _, _) = coalesced.slots.get(slot)?;
            if captured || words == 0 {
                return None;
            }
            let base = pc * words;
            let written_slice = &self.ever_written[base..base + words];
            let out_slice = &self.live_out[base..base + words];
            let mut any_written = false;
            for (local, &mapped) in coalesced.slot_of.iter().enumerate() {
                if usize::from(mapped) == slot {
                    if get_bit(out_slice, local) {
                        return None;
                    }
                    if get_bit(written_slice, local) {
                        any_written = true;
                    }
                }
            }
            any_written.then_some(slot as u16)
        })
    }

    /// Coalesces uncaptured locals with disjoint live ranges into shared physical slots.
    pub(super) fn coalesce_locals(
        &self,
        function: &UnlinkedFunction,
        captured_locals: &[bool],
    ) -> CoalescedLocals {
        let total = usize::from(function.metadata().local_count);
        if total == 0 {
            return CoalescedLocals {
                physical_count: 0,
                slot_of: Box::new([]),
                slots: Box::new([]),
            };
        }
        // Async functions check their frame capacity after promise creation
        // (stack preflight), so preserve 1-to-1 local slot count on async
        // frames while still emitting Perceus `DropReg` before every `Await`.
        // Giant mega-scripts whose bitset table was skipped (`self.words == 0`)
        // also preserve 1-to-1 slots in `O(L)`.
        if self.words == 0
            || matches!(
                function.metadata().function_kind,
                crate::engine::code::function::metadata::FunctionKind::Async
                    | crate::engine::code::function::metadata::FunctionKind::AsyncGenerator
            )
        {
            let defs = function.local_definitions();
            let slot_of: Vec<u16> = (0..total as u16).collect();
            let slots: Vec<(bool, bool, bool, u16)> = (0..total)
                .map(|local| {
                    let cap = captured_locals.get(local).copied().unwrap_or(false);
                    let lex = defs.get(local).is_some_and(|d| d.is_lexical);
                    let f32_hint = defs.get(local).is_some_and(|d| {
                        d.ts_hint == crate::engine::code::function::metadata::TsTypeHint::Float32
                    });
                    (cap, lex, f32_hint, local as u16)
                })
                .collect();
            return CoalescedLocals {
                physical_count: total as u16,
                slot_of: slot_of.into_boxed_slice(),
                slots: slots.into_boxed_slice(),
            };
        }
        let fn_name_local = function.metadata().function_name_local.map(usize::from);
        let defs = function.local_definitions();
        let code_len = self.live_in.len().checked_div(self.words).unwrap_or(0);

        // Precompute per-local interference bitset over `0..total` using
        // Chaitin's definition-point rule + bit-scanning (`trailing_zeros()`).
        let local_words = total.div_ceil(64);
        let mut interferes = vec![0u64; total * local_words];
        let mut add_edge = |u: usize, v: usize| {
            if u != v {
                set_bit(&mut interferes[u * local_words..(u + 1) * local_words], v);
                set_bit(&mut interferes[v * local_words..(v + 1) * local_words], u);
            }
        };

        // Locals simultaneously live on entry (`live_in[0]`) interfere with each other.
        if code_len > 0 {
            let entry_slice = &self.live_in[0..self.words.min(local_words)];
            for (wi, &w0) in entry_slice.iter().enumerate() {
                let mut w = w0;
                while w != 0 {
                    let b = w.trailing_zeros() as usize;
                    w &= w - 1;
                    let u = wi * 64 + b;
                    if u >= total {
                        break;
                    }
                    for (wj, &w1) in entry_slice.iter().enumerate().skip(wi) {
                        let mut v_word = if wj == wi { w } else { w1 };
                        while v_word != 0 {
                            let vb = v_word.trailing_zeros() as usize;
                            v_word &= v_word - 1;
                            let v = wj * 64 + vb;
                            if v < total {
                                add_edge(u, v);
                            }
                        }
                    }
                }
            }
        }

        // At every instruction defining/modifying local `d`, `d` interferes with
        // every local `v` live across `pc` (`live_out[pc]`).
        let code = function.code();
        for (pc, insn) in code.iter().enumerate().take(code_len) {
            if let Some(def_local) = defined_local(insn) {
                let d = usize::from(def_local);
                if d < total {
                    let base = pc * self.words;
                    let out_slice = &self.live_out[base..base + self.words.min(local_words)];
                    for (wj, &out_w) in out_slice.iter().enumerate() {
                        let mut v_word = out_w;
                        while v_word != 0 {
                            let vb = v_word.trailing_zeros() as usize;
                            v_word &= v_word - 1;
                            let v = wj * 64 + vb;
                            if v < total {
                                add_edge(d, v);
                            }
                        }
                    }
                }
            }
        }

        let mut slot_of = vec![u16::MAX; total];
        // Each physical slot tracks: (captured, is_lexical, is_f32, representative_local).
        let mut slot_meta: Vec<(bool, bool, bool, u16)> = Vec::with_capacity(total);
        let mut slot_conflict: Vec<u64> = Vec::with_capacity(total * local_words);

        for local in 0..total {
            let pinned = captured_locals.get(local).copied().unwrap_or(false)
                || fn_name_local == Some(local)
                || !defs.get(local).is_some_and(|d| {
                    d.kind == crate::engine::code::function::metadata::ClosureVariableKind::Normal
                });
            let is_lexical = defs.get(local).is_some_and(|d| d.is_lexical);
            let is_f32 = defs.get(local).is_some_and(|d| {
                d.ts_hint == crate::engine::code::function::metadata::TsTypeHint::Float32
            });
            let my_conflicts = &interferes[local * local_words..(local + 1) * local_words];

            if !pinned {
                // Find the lowest existing unpinned physical slot with matching `(is_lexical, is_f32)`
                // that has no interference with `local`.
                if let Some(found) =
                    slot_meta
                        .iter()
                        .enumerate()
                        .find_map(|(slot_idx, &(cap, lex, f32_slot, _))| {
                            if cap || lex != is_lexical || f32_slot != is_f32 {
                                return None;
                            }
                            let conflicts = &slot_conflict
                                [slot_idx * local_words..(slot_idx + 1) * local_words];
                            (!get_bit(conflicts, local)).then_some(slot_idx)
                        })
                {
                    slot_of[local] = found as u16;
                    or_into(
                        &mut slot_conflict[found * local_words..(found + 1) * local_words],
                        my_conflicts,
                    );
                    set_bit(
                        &mut slot_conflict[found * local_words..(found + 1) * local_words],
                        local,
                    );
                    continue;
                }
            }

            let new_slot = slot_meta.len() as u16;
            slot_of[local] = new_slot;
            slot_meta.push((
                captured_locals.get(local).copied().unwrap_or(false),
                is_lexical,
                is_f32,
                local as u16,
            ));
            let start = slot_conflict.len();
            slot_conflict.extend_from_slice(my_conflicts);
            if pinned {
                // Mark as conflicting with everything so nothing else shares a pinned slot.
                for w in &mut slot_conflict[start..start + local_words] {
                    *w = u64::MAX;
                }
            } else {
                set_bit(&mut slot_conflict[start..start + local_words], local);
            }
        }

        // Only emit `LoadEmpty` in prologue for a lexical physical slot if at least one
        // lexical local mapped to it is live at PC 0 (can reach a CheckInit before write)
        // or if the function has a single straight path; keeping `is_lexical` is always
        // safe because all locals sharing the slot have the same `is_lexical`!
        CoalescedLocals {
            physical_count: slot_meta.len() as u16,
            slot_of: slot_of.into_boxed_slice(),
            slots: slot_meta.into_boxed_slice(),
        }
    }
}

/// Returns the local index if `instruction` writes to or closes a local.
fn defined_local(instruction: &Instruction) -> Option<u16> {
    use Instruction as I;
    match *instruction {
        I::PutLocal(l)
        | I::InitializeLocal(l)
        | I::SetLocal(l)
        | I::PutLocalCheck(l)
        | I::SetLocalCheck(l)
        | I::SetLocalUninitialized(l)
        | I::CloseLocal(l)
        | I::InitializeDerivedLocal(l)
        | I::InitializePrivateName(l)
        | I::InitializePrivateMethod(l)
        | I::InitializePrivateAccessor(l) => Some(l),
        _ => None,
    }
}

/// Computes backward liveness and (when suspendable) forward may-have-been-written sets.
pub(super) fn compute_into(
    function: &UnlinkedFunction,
    analysis: &Analysis,
    liveness: &mut Liveness,
    scratch: &mut LivenessScratch,
) {
    let metadata = function.metadata();
    let locals = usize::from(metadata.local_count);
    let arguments = usize::from(metadata.argument_count);
    let total_vars = locals + arguments;
    let words = total_vars.div_ceil(64);
    let code = function.code();
    let len = code.len();

    liveness.locals = locals;
    liveness.arguments = arguments;
    liveness.live_in.clear();
    liveness.live_out.clear();
    liveness.catch_live.clear();
    liveness.ever_written.clear();

    let Some(total_words) = len.checked_mul(words) else {
        liveness.words = 0;
        return;
    };
    let max_words = if function.ts_schemas().is_empty() {
        MAX_EXACT_LIVENESS_WORDS
    } else {
        MAX_EXACT_LIVENESS_WORDS * 4
    };
    if words == 0 || len == 0 || total_words > max_words {
        liveness.words = 0;
        return;
    }
    liveness.words = words;

    let has_suspend = code.iter().any(|i| {
        matches!(
            i,
            Instruction::Yield
                | Instruction::YieldStar
                | Instruction::AsyncYieldStar
                | Instruction::Await
        )
    });

    liveness.live_in.resize(total_words, 0);
    liveness.live_out.resize(total_words, 0);
    liveness.catch_live.resize(total_words, 0);
    if has_suspend {
        liveness.ever_written.resize(total_words, 0);
    }

    scratch.gen_bits.clear();
    scratch.gen_bits.resize(total_words, 0);
    scratch.kill_bits.clear();
    scratch.kill_bits.resize(total_words, 0);
    scratch.gosub_returns.clear();
    scratch.catch_targets.clear();
    scratch.catch_targets.resize_with(len, Vec::new);
    for list in &mut scratch.catch_targets {
        list.clear();
    }

    for (pc, insn) in code.iter().enumerate() {
        if analysis.depth[pc].is_none() {
            continue;
        }
        if matches!(insn, Instruction::Gosub(_)) && pc + 1 < len {
            scratch.gosub_returns.push(pc + 1);
        }
        for (_, region) in analysis.chain(pc) {
            if !region.iterator && region.target < len {
                scratch.catch_targets[pc].push(region.target);
            }
        }

        let base = pc * words;
        let gen_set = &mut scratch.gen_bits[base..base + words];
        let kill = &mut scratch.kill_bits[base..base + words];

        use Instruction as I;
        match *insn {
            I::GetLocal(l) | I::GetLocalCheck(l) | I::ReturnDerived(l) => {
                if usize::from(l) < locals {
                    set_bit(gen_set, usize::from(l));
                }
            }
            I::PutLocal(l)
            | I::InitializeLocal(l)
            | I::SetLocal(l)
            | I::SetLocalUninitialized(l)
            | I::InitializePrivateName(l)
            | I::InitializePrivateMethod(l)
            | I::InitializePrivateAccessor(l) => {
                if usize::from(l) < locals {
                    set_bit(kill, usize::from(l));
                }
            }
            // Check-before-write forms read the slot's TDZ state before overwriting it.
            I::PutLocalCheck(l) | I::SetLocalCheck(l) | I::InitializeDerivedLocal(l) => {
                if usize::from(l) < locals {
                    set_bit(gen_set, usize::from(l));
                    set_bit(kill, usize::from(l));
                }
            }
            I::CloseLocal(l) => {
                if usize::from(l) < locals {
                    set_bit(gen_set, usize::from(l));
                    set_bit(kill, usize::from(l));
                }
            }
            I::GetPrivateField(PrivateNameSource::Local(l))
            | I::GetPrivateField2(PrivateNameSource::Local(l))
            | I::PutPrivateField(PrivateNameSource::Local(l))
            | I::DefinePrivateField(PrivateNameSource::Local(l))
            | I::PrivateIn(PrivateNameSource::Local(l)) => {
                if usize::from(l) < locals {
                    set_bit(gen_set, usize::from(l));
                }
            }
            I::DefineEvalVariable {
                source: EvalVariableSource::Local(l),
                ..
            } => {
                if usize::from(l) < locals {
                    set_bit(gen_set, usize::from(l));
                }
            }
            I::HasDynamicBinding { source, .. }
            | I::GetDynamicBinding { source, .. }
            | I::PutDynamicBinding { source, .. }
            | I::DeleteDynamicBinding { source, .. }
            | I::DynamicEnvironmentObject(source) => match source {
                DynamicEnvironmentSource::Eval(EvalVariableSource::Local(l))
                | DynamicEnvironmentSource::With(WithObjectSource::Local(l)) => {
                    if usize::from(l) < locals {
                        set_bit(gen_set, usize::from(l));
                    }
                }
                _ => {}
            },
            I::GetArg(a) => {
                if usize::from(a) < arguments {
                    set_bit(gen_set, locals + usize::from(a));
                }
            }
            I::PutArg(a) | I::SetArg(a) => {
                if usize::from(a) < arguments {
                    set_bit(kill, locals + usize::from(a));
                }
            }
            I::Arguments(_) | I::Rest(_) => {
                for a in 0..arguments {
                    set_bit(gen_set, locals + a);
                }
            }
            _ => {}
        }
    }

    // Backward dataflow fixpoint (iterated in reverse PC order for rapid convergence).
    scratch.temp.clear();
    scratch.temp.resize(words, 0);
    let mut changed = true;
    while changed {
        changed = false;
        for pc in (0..len).rev() {
            if analysis.depth[pc].is_none() {
                continue;
            }
            let base = pc * words;
            scratch.temp.fill(0);

            let add_succ = |temp: &mut [u64], succ: usize| {
                if succ < len && analysis.depth[succ].is_some() {
                    let sbase = succ * words;
                    for (t, &inp) in temp.iter_mut().zip(&liveness.live_in[sbase..sbase + words]) {
                        *t |= inp;
                    }
                }
            };

            // Enclosing catch handlers can be reached on abrupt completion.
            for &catch_target in &scratch.catch_targets[pc] {
                add_succ(&mut scratch.temp, catch_target);
            }
            // Record the catch-only portion before adding normal control-flow successors.
            liveness.catch_live[base..base + words].copy_from_slice(&scratch.temp);

            match code[pc] {
                Instruction::Return
                | Instruction::ReturnDerived(_)
                | Instruction::Throw
                | Instruction::ThrowReadOnly(_)
                | Instruction::ThrowRedeclaration(_)
                | Instruction::ThrowDeleteSuper
                | Instruction::ThrowIteratorMissingThrow => {}
                Instruction::Ret => {
                    for &ret_pc in &scratch.gosub_returns {
                        add_succ(&mut scratch.temp, ret_pc);
                    }
                }
                Instruction::Goto(t) => add_succ(&mut scratch.temp, t as usize),
                Instruction::IfFalse(t) | Instruction::IfTrue(t) | Instruction::Catch(t) => {
                    add_succ(&mut scratch.temp, t as usize);
                    add_succ(&mut scratch.temp, pc + 1);
                }
                Instruction::Gosub(t) => {
                    add_succ(&mut scratch.temp, t as usize);
                    add_succ(&mut scratch.temp, pc + 1);
                }
                _ => add_succ(&mut scratch.temp, pc + 1),
            }

            let out_slice = &mut liveness.live_out[base..base + words];
            if out_slice != scratch.temp.as_slice() {
                out_slice.copy_from_slice(&scratch.temp);
                changed = true;
            }

            let gen_set = &scratch.gen_bits[base..base + words];
            let kill = &scratch.kill_bits[base..base + words];
            let in_slice = &mut liveness.live_in[base..base + words];
            for i in 0..words {
                let next_in = gen_set[i] | (out_slice[i] & !kill[i]);
                if in_slice[i] != next_in {
                    in_slice[i] = next_in;
                    changed = true;
                }
            }
        }
    }

    // Forward may-be-written analysis (only needed when suspension opcodes exist).
    if !has_suspend {
        return;
    }
    let mut fwd_changed = true;
    while fwd_changed {
        fwd_changed = false;
        for (pc, insn) in code.iter().enumerate().take(len) {
            if analysis.depth[pc].is_none() {
                continue;
            }
            let base = pc * words;
            scratch
                .temp
                .copy_from_slice(&liveness.ever_written[base..base + words]);
            if let Some(def) = defined_local(insn) {
                let d = usize::from(def);
                if d < locals {
                    set_bit(&mut scratch.temp, d);
                }
            }
            if let Instruction::SetLocalUninitialized(l) = *insn {
                let d = usize::from(l);
                if d < locals {
                    clear_bit(&mut scratch.temp, d);
                }
            }

            let mut prop_succ = |succ: usize| {
                if succ < len && analysis.depth[succ].is_some() {
                    let sbase = succ * words;
                    if or_into(
                        &mut liveness.ever_written[sbase..sbase + words],
                        &scratch.temp,
                    ) {
                        fwd_changed = true;
                    }
                }
            };
            for &catch_target in &scratch.catch_targets[pc] {
                prop_succ(catch_target);
            }
            match code[pc] {
                Instruction::Return
                | Instruction::ReturnDerived(_)
                | Instruction::Throw
                | Instruction::ThrowReadOnly(_)
                | Instruction::ThrowRedeclaration(_)
                | Instruction::ThrowDeleteSuper
                | Instruction::ThrowIteratorMissingThrow => {}
                Instruction::Ret => {
                    for &ret_pc in &scratch.gosub_returns {
                        prop_succ(ret_pc);
                    }
                }
                Instruction::Goto(t) => prop_succ(t as usize),
                Instruction::IfFalse(t) | Instruction::IfTrue(t) | Instruction::Catch(t) => {
                    prop_succ(t as usize);
                    prop_succ(pc + 1);
                }
                Instruction::Gosub(t) => {
                    prop_succ(t as usize);
                    prop_succ(pc + 1);
                }
                _ => prop_succ(pc + 1),
            }
        }
    }
}
