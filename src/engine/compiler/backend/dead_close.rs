//! Decide when a `CloseLocal` never needs a fresh cell (`CloseCell`) and can
//! simply drop the frame's reference (`LoadUndefined`).

use crate::engine::compiler::hir::{
    BlockId, ClosureVariableKind, ExecutionKind, HirFunction, HirOp, HirRegionKind, HirTerminator,
    PrivateSource,
};
use oxide_core::FxHashSet;

/// Returns the set of `(BlockId, op_index)` pairs whose `CloseLocal` is dead.
pub(super) fn find(
    function: &HirFunction,
    rpo: &[BlockId],
    child_parent_locals: &[Vec<u16>],
) -> FxHashSet<(BlockId, usize)> {
    let mut dead = FxHashSet::default();
    if function.execution_kind != ExecutionKind::Normal {
        return dead;
    }
    if function
        .regions
        .iter()
        .any(|r| matches!(r.kind, HirRegionKind::Catch { .. }))
    {
        return dead;
    }

    let nblocks = function.blocks.len();
    let mut rpo_pos = vec![usize::MAX; nblocks];
    for (pos, &bb) in rpo.iter().enumerate() {
        rpo_pos[bb.index()] = pos;
    }

    let mut used = vec![false; function.locals.len()];
    let mut children_seen = vec![false; function.constants.len()];
    let mut earliest_target = usize::MAX;

    for (pos, &bb) in rpo.iter().enumerate().rev() {
        let block = &function.blocks[bb.index()];
        match block.term {
            HirTerminator::Gosub { .. } | HirTerminator::Ret { .. } => {
                dead.clear();
                return dead;
            }
            HirTerminator::ReturnDerived { this_local, .. } => {
                used[usize::from(this_local)] = true;
            }
            _ => {}
        }
        block.term.for_each_succ(|t| {
            let tpos = rpo_pos[t.index()];
            if tpos < earliest_target {
                earliest_target = tpos;
            }
        });

        for (ii, insn) in block.ops.iter().enumerate().rev() {
            match insn.op {
                HirOp::EvalCall { .. } | HirOp::EvalCallSpread { .. } => {
                    dead.clear();
                    return dead;
                }
                HirOp::MakeClosure(const_idx) => {
                    let idx = const_idx as usize;
                    if idx >= children_seen.len() {
                        dead.clear();
                        return dead;
                    }
                    if !children_seen[idx] {
                        children_seen[idx] = true;
                        for &local in &child_parent_locals[idx] {
                            used[usize::from(local)] = true;
                        }
                    }
                }
                HirOp::CloseLocal(local) => {
                    let idx = usize::from(local);
                    if !used[idx]
                        && pos < earliest_target
                        && function.local_info[idx].is_lexical
                        && function.local_info[idx].kind == ClosureVariableKind::Normal
                    {
                        dead.insert((bb, ii));
                    }
                    used[idx] = true;
                }
                HirOp::GetLocal { local, .. }
                | HirOp::PutLocal { local, .. }
                | HirOp::InitLocal { local, .. }
                | HirOp::InitDerivedLocal { local, .. }
                | HirOp::ClearLocal(local)
                | HirOp::InitPrivateName(local)
                | HirOp::InitPrivateMethod { local, .. } => {
                    used[usize::from(local)] = true;
                }
                HirOp::GetPrivate { source, .. }
                | HirOp::PutPrivate { source, .. }
                | HirOp::DefinePrivate { source, .. }
                | HirOp::PrivateIn { source, .. } => {
                    if let PrivateSource::Local(local) = source {
                        used[usize::from(local)] = true;
                    }
                }
                _ => {}
            }
        }
    }

    dead
}
