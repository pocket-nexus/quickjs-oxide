//! Defer `NewCellEmpty` to `NewCell` at `InitLocal` for captured lexicals whose
//! initializer dominates all uses without re-entry or enclosing handlers.

use crate::engine::compiler::hir::{
    BlockId, ClosureVariableKind, HirFunction, HirOp, HirRegionKind, HirTerminator,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Eager,
    Unseen,
    Used,
    Deferred,
}

#[derive(Default)]
pub(super) struct DeferredCells(Vec<State>);

impl DeferredCells {
    #[inline]
    pub(super) fn contains(&self, local: u16) -> bool {
        self.0.get(usize::from(local)) == Some(&State::Deferred)
    }

    /// Walk reachable RPO blocks backwards. Every use (including `CloseLocal`
    /// and creating a child closure that captures the local) must follow the
    /// single `InitLocal` with no join point, back-edge, or enclosing handler.
    pub(super) fn plan(
        function: &HirFunction,
        rpo: &[BlockId],
        captured: &[bool],
        child_parent_locals: &[Vec<u16>],
    ) -> Self {
        if !captured.contains(&true) {
            return Self::default();
        }
        let param_env_locals = function.parameter_locals.len();
        let mut state = Vec::new();
        for (i, (info, &boxed)) in function.local_info.iter().zip(captured).enumerate() {
            if boxed
                && info.is_lexical
                && info.kind == ClosureVariableKind::Normal
                && !info.is_parameter_initializer
                && i >= param_env_locals
            {
                if state.is_empty() {
                    state.resize(captured.len(), State::Eager);
                }
                state[i] = State::Unseen;
            }
        }
        if state.is_empty() {
            return Self::default();
        }

        // Map BlockId -> RPO index and count predecessors (join points & catch handlers).
        let nblocks = function.blocks.len();
        let mut rpo_pos = vec![usize::MAX; nblocks];
        for (pos, &bb) in rpo.iter().enumerate() {
            rpo_pos[bb.index()] = pos;
        }
        let mut pred_count = vec![0u32; nblocks];
        let mut is_catch_handler = vec![false; nblocks];
        for reg in &function.regions {
            if let HirRegionKind::Catch { handler } = reg.kind {
                is_catch_handler[handler.index()] = true;
            }
        }
        for &bb in rpo {
            let term = &function.blocks[bb.index()].term;
            if matches!(
                term,
                HirTerminator::Gosub { .. } | HirTerminator::Ret { .. }
            ) {
                return Self::default();
            }
            term.for_each_succ(|t| {
                pred_count[t.index()] = pred_count[t.index()].saturating_add(1);
            });
        }

        let mut used = Vec::new();
        let mut lowest_target = usize::MAX;

        for (pos, &bb) in rpo.iter().enumerate().rev() {
            let block = &function.blocks[bb.index()];
            block.term.for_each_succ(|t| {
                let tpos = rpo_pos[t.index()];
                if tpos < lowest_target {
                    lowest_target = tpos;
                }
            });

            let touch = |local: u16, state: &mut [State], used: &mut Vec<u16>| {
                let slot = &mut state[usize::from(local)];
                match *slot {
                    State::Unseen => {
                        used.push(local);
                        *slot = State::Used;
                    }
                    State::Deferred => *slot = State::Eager,
                    _ => {}
                }
            };

            if let HirTerminator::ReturnDerived { this_local, .. } = block.term {
                touch(this_local, &mut state, &mut used);
            }

            for insn in block.ops.iter().rev() {
                match insn.op {
                    HirOp::EvalCall { .. } | HirOp::EvalCallSpread { .. } => {
                        return Self::default();
                    }
                    HirOp::InitLocal { local, .. } => {
                        let slot = &mut state[usize::from(local)];
                        *slot = if *slot == State::Used
                            && lowest_target > pos
                            && block.region.is_none()
                        {
                            State::Deferred
                        } else {
                            State::Eager
                        };
                    }
                    HirOp::ClearLocal(local) => {
                        let slot = &mut state[usize::from(local)];
                        if *slot != State::Deferred {
                            *slot = State::Eager;
                        }
                    }
                    HirOp::GetLocal { local, .. }
                    | HirOp::PutLocal { local, .. }
                    | HirOp::InitDerivedLocal { local, .. }
                    | HirOp::CloseLocal(local)
                    | HirOp::InitPrivateName(local)
                    | HirOp::InitPrivateMethod { local, .. } => touch(local, &mut state, &mut used),
                    HirOp::GetPrivate { source, .. }
                    | HirOp::PutPrivate { source, .. }
                    | HirOp::DefinePrivate { source, .. }
                    | HirOp::PrivateIn { source, .. } => {
                        if let crate::engine::compiler::hir::PrivateSource::Local(local) = source {
                            touch(local, &mut state, &mut used);
                        }
                    }
                    HirOp::MakeClosure(const_idx) => {
                        if let Some(locals) = child_parent_locals.get(const_idx as usize) {
                            for &local in locals {
                                touch(local, &mut state, &mut used);
                            }
                        } else {
                            return Self::default();
                        }
                    }
                    _ => {}
                }
            }

            if pred_count[bb.index()] > 1 || is_catch_handler[bb.index()] {
                for local in used.drain(..) {
                    let slot = &mut state[usize::from(local)];
                    if *slot == State::Used {
                        *slot = State::Eager;
                    }
                }
            }
        }

        Self(state)
    }
}
